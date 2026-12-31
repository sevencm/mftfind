//! 搜索核心：在 mmap 的小写名字区上用 C 级 memmem 扫描，大索引再按块并行。
//!
//! 关键点在于「不逐条比较」——整块名字区是一段连续内存，扫描速度接近内存带宽；
//! 命中位置通过名字偏移表二分换算成记录下标，多关键词取交集。

use memchr::memmem;
use rayon::prelude::*;

use crate::format::Index;

/// 单块并行阈值：超过 4 MiB 的名字区分块并行扫描
const CHUNK: usize = 4 << 20;

/// 把查询串切成小写 token（多关键词空格分隔）
pub fn tokenize(query: &str) -> Vec<Vec<u8>> {
    query
        .split_whitespace()
        .map(|t| {
            t.as_bytes()
                .iter()
                .map(|b| if b.is_ascii_uppercase() { b + 32 } else { *b })
                .collect::<Vec<u8>>()
        })
        .filter(|t: &Vec<u8>| !t.is_empty())
        .collect()
}

/// 结果排序方式。变体与结果表的四列一一对应（点列头排序）。
///
/// 比较器只实现每个变体的「默认方向」：名称/路径升序，时间/大小降序。
/// 反向不用写第二套比较器，调用方把排好的序列整体反转即可。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortBy {
    /// 名称，升序（不区分大小写）
    Name,
    /// 完整路径，升序（不区分大小写）
    Path,
    /// 修改时间，默认降序（新 → 旧）
    Modified,
    /// 大小，默认降序（大 → 小，未知尺寸排最后）
    Size,
}

/// 带卷号的命中项
#[derive(Clone, Copy)]
pub struct Hit {
    pub vol: usize,
    pub idx: u32,
}

/// 跨卷排序：比较时按卷号取对应索引。
pub fn sort_hits_multi(indexes: &[Index], hits: &mut [Hit], by: SortBy) {
    if by == SortBy::Path {
        sort_by_path(indexes, hits);
        return;
    }
    hits.sort_unstable_by(|a, b| {
        let ia = &indexes[a.vol];
        let ib = &indexes[b.vol];
        match by {
            SortBy::Name => ia.lower_name(a.idx).cmp(ib.lower_name(b.idx)),
            SortBy::Modified => ib.mtime(b.idx).cmp(&ia.mtime(a.idx)),
            SortBy::Size => {
                let sa = ia.size(a.idx).unwrap_or(u64::MAX);
                let sb = ib.size(b.idx).unwrap_or(u64::MAX);
                sb.cmp(&sa)
            }
            SortBy::Path => unreachable!("path sort is handled before the comparator"),
        }
    });
}

/// 按完整路径排序（跨卷版）。
///
/// 名字能直接从索引取现成的小写串来比，路径不行——完整路径要沿父链现场拼。
/// 放进比较函数里就是 O(n log n) 次重复拼路径，所以先把 key 一次性算出来再排。
/// 结果集上限是每卷 2 万条，全部拼一遍在几十毫秒量级，只在按路径排序时发生。
fn sort_by_path(indexes: &[Index], hits: &mut [Hit]) {
    let mut pairs: Vec<(Box<str>, Hit)> = hits
        .iter()
        .map(|h| {
            let mut p = indexes[h.vol].full_path(h.idx);
            p.make_ascii_lowercase();
            (p.into_boxed_str(), *h)
        })
        .collect();
    pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (slot, (_, h)) in hits.iter_mut().zip(pairs) {
        *slot = h;
    }
}

/// 在单个卷索引上搜索
pub fn search(index: &Index, tokens: &[Vec<u8>], limit: usize) -> Vec<u32> {
    if tokens.is_empty() {
        return Vec::new();
    }
    let blob = index.search_blob();
    let mut sets: Vec<Vec<u32>> = tokens
        .par_iter()
        .map(|t| {
            if has_wildcard(t) {
                scan_wildcard_name(index, blob, t)
            } else {
                scan_literal_name(index, blob, t)
            }
        })
        .collect();

    // 取最小的结果集做基准，逐个与其他集合求交
    sets.sort_by_key(|s| s.len());
    let mut result = sets[0].clone();
    result.sort_unstable();
    result.dedup();
    for other in &sets[1..] {
        if result.is_empty() {
            break;
        }
        let mut o = other.clone();
        o.sort_unstable();
        o.dedup();
        result.retain(|r| o.binary_search(r).is_ok());
    }
    if limit > 0 && result.len() > limit {
        result.truncate(limit);
    }
    result
}

/// 查询 token 是否带通配符。
///
/// Windows 文件名本身不允许 `*` 和 `?`，所以把它们当通配符解释不会和字面搜索冲突，
/// 也就不需要转义语法。
pub fn has_wildcard(token: &[u8]) -> bool {
    token.iter().any(|&b| b == b'*' || b == b'?')
}

/// 在 blob 中查找 needle 的全部命中位置（blob 内偏移）。
///
/// 名字区/路径区都是把每条记录首尾相接拼成的一整块，所以命中位置可能跨过两条记录的
/// 边界——调用方必须再用记录的名字范围校验一次，否则会冒出「拼接出来的假命中」。
fn find_positions(blob: &[u8], needle: &[u8]) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }
    let collect = |start: usize, end: usize| -> Vec<usize> {
        memmem::find_iter(&blob[start..end], needle)
            .map(|pos| start + pos)
            .collect()
    };

    if blob.len() <= CHUNK || needle.len() > 128 {
        let mut v = collect(0, blob.len());
        v.sort_unstable();
        v.dedup();
        return v;
    }

    // 分块并行：块间留 needle_len-1 的重叠，避免切断跨块命中
    let overlap = needle.len() - 1;
    let ranges: Vec<(usize, usize)> = (0..blob.len())
        .step_by(CHUNK)
        .map(|s| (s, (s + CHUNK + overlap).min(blob.len())))
        .collect();
    let mut v: Vec<usize> = ranges
        .par_iter()
        .flat_map_iter(|&(s, e)| collect(s, e))
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// 字面 token 扫描（无通配符）：memmem 直接扫，命中跨记录边界的丢掉
fn scan_literal_name(index: &Index, blob: &[u8], token: &[u8]) -> Vec<u32> {
    let mut v: Vec<u32> = find_positions(blob, token)
        .into_iter()
        .filter_map(|pos| {
            let r = index.record_at_offset(pos);
            let start = index.name_off(r) as usize;
            let end = start + index.name_len(r) as usize;
            // 整个 token 必须落在这条记录自己的名字里
            (pos >= start && pos + token.len() <= end).then_some(r)
        })
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// 取模式里最长的纯字面片段（不含 `*` / `?`）。
/// 能匹配该模式的任何名字都必然包含这个片段，所以可以拿它做 memmem 粗筛，
/// 只对候选记录跑通配符校验——`boss.*.sql*` 因此只校验名字含 `boss.` 的记录。
fn longest_literal(pat: &[u8]) -> &[u8] {
    let mut best = &pat[0..0];
    let mut start = 0usize;
    for i in 0..=pat.len() {
        if i == pat.len() || pat[i] == b'*' || pat[i] == b'?' {
            if i - start > best.len() {
                best = &pat[start..i];
            }
            start = i + 1;
        }
    }
    best
}

/// 通配符 token 扫描（名字区）：粗筛出候选记录，再逐条做 glob 校验
fn scan_wildcard_name(index: &Index, blob: &[u8], pat: &[u8]) -> Vec<u32> {
    let lit = longest_literal(pat);
    let cands: Vec<u32> = if lit.is_empty() {
        if pat.iter().all(|&b| b == b'*') {
            // 纯 `*`：每条记录都匹配，不必再逐条校验
            return (0..index.count).collect();
        }
        (0..index.count).collect()
    } else {
        let mut v: Vec<u32> = find_positions(blob, lit)
            .into_iter()
            .map(|pos| index.record_at_offset(pos))
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    // 校验必须看记录自己的名字，不能看拼接的 blob——`*` 不该跨文件名匹配
    cands
        .into_par_iter()
        .filter(|&r| glob_match(pat, index.lower_name(r)))
        .collect()
}

/// 通配符匹配（**子串语义**：等价于模式首尾各隐式加一个 `*`）。
///
/// 这是非通配符 token「子串包含」语义的自然推广：`sql` 与 `*sql*` 等价，
/// `boss.*.sql*` 匹配任何名字里出现 `boss.` 之后又出现 `.sql` 的文件。
/// `*` 匹配任意字节序列（可为空），`?` 匹配单个 UTF-8 字符。
/// 大小写已由调用方统一成小写（ASCII）。
pub fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let mut p = 0usize;
    let mut t = 0usize;
    // 隐式前导 `*`：从文本任意位置开始尝试匹配
    let mut star: Option<(usize, usize)> = Some((0, 0));

    while t < text.len() {
        if p == pat.len() {
            // 模式已用完，文本还有剩余：隐式尾随 `*` 吞掉它们，命中
            return true;
        }
        if pat[p] == b'*' {
            // 记录最近一个 `*` 的位置，供失配时回溯（最后一个 `*` 吞得最多）
            star = Some((p + 1, t));
            p += 1;
        } else if pat[p] == b'?' {
            p += 1;
            t += char_len(text[t]);
        } else if pat[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some((sp, st)) = star {
            // 回溯：让上一个 `*` 多吞一个字符，从它后面重新尝试
            let nt = st + char_len(text[st]);
            star = Some((sp, nt));
            p = sp;
            t = nt;
        } else {
            return false;
        }
    }
    // 文本用完，模式剩余部分必须全是 `*`
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

/// UTF-8 首字节 → 该字符的字节数（非法字节按 1 处理，避免死循环）
fn char_len(b: u8) -> usize {
    match b {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

/// 完整路径索引（路径搜索时才惰性构建）
pub struct PathSearch {
    blob: Vec<u8>,
    offsets: Vec<u32>,
}

/// 路径区缓存：键为各索引 (count, build_time) 的组合，重建索引后自动失效
static PATH_BLOBS: std::sync::Mutex<Option<(u64, Vec<PathSearch>)>> = std::sync::Mutex::new(None);

fn index_signature(indexes: &[Index]) -> u64 {
    indexes.iter().fold(0u64, |acc, ix| {
        acc.wrapping_mul(31)
            .wrapping_add(ix.count as u64 ^ ((ix.build_time as u64) << 20))
    })
}

/// 为一批索引惰性构建路径区（首次调用约 0.2~0.5 秒/百万条）
pub fn ensure_path_blobs(indexes: &[Index]) {
    let sig = index_signature(indexes);
    let mut guard = PATH_BLOBS.lock().unwrap();
    if let Some((cached, _)) = guard.as_ref() {
        if *cached == sig {
            return;
        }
    }
    let built: Vec<PathSearch> = indexes
        .iter()
        .map(|idx| {
            let mut blob = Vec::with_capacity(idx.count as usize * 48);
            let mut offsets = Vec::with_capacity(idx.count as usize);
            for r in 0..idx.count {
                offsets.push(blob.len() as u32);
                let p = idx.full_path(r);
                blob.extend(p.as_bytes().iter().map(|b| {
                    if b.is_ascii_uppercase() {
                        b + 32
                    } else {
                        *b
                    }
                }));
            }
            PathSearch { blob, offsets }
        })
        .collect();
    *guard = Some((sig, built));
}

/// 路径区里第 r 条记录的小写完整路径（路径区同样是首尾相接的，按偏移切）
fn path_of(ps: &PathSearch, r: usize) -> &[u8] {
    let s = ps.offsets[r] as usize;
    let e = ps
        .offsets
        .get(r + 1)
        .map(|&x| x as usize)
        .unwrap_or(ps.blob.len());
    &ps.blob[s..e]
}

/// 路径区字面 token 扫描：命中必须落在同一条记录的路径里
fn scan_literal_path(ps: &PathSearch, token: &[u8]) -> Vec<u32> {
    let mut v: Vec<u32> = find_positions(&ps.blob, token)
        .into_iter()
        .filter_map(|pos| {
            let pos = pos as u32;
            let r = match ps.offsets.binary_search(&pos) {
                Ok(i) => i,
                Err(i) => i.saturating_sub(1),
            };
            let end = ps
                .offsets
                .get(r + 1)
                .map(|&x| x)
                .unwrap_or(ps.blob.len() as u32);
            (pos + token.len() as u32 <= end).then_some(r as u32)
        })
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// 路径区通配符 token 扫描：最长字面片段粗筛 → 对候选的完整路径做 glob 校验
fn scan_wildcard_path(ps: &PathSearch, pat: &[u8]) -> Vec<u32> {
    let lit = longest_literal(pat);
    let n = ps.offsets.len() as u32;
    let cands: Vec<u32> = if lit.is_empty() {
        if pat.iter().all(|&b| b == b'*') {
            return (0..n).collect();
        }
        (0..n).collect()
    } else {
        let mut v: Vec<u32> = memmem::find_iter(&ps.blob, lit)
            .map(|pos| {
                let pos = pos as u32;
                match ps.offsets.binary_search(&pos) {
                    Ok(i) => i as u32,
                    Err(i) => i.saturating_sub(1) as u32,
                }
            })
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    cands
        .into_par_iter()
        .filter(|&r| glob_match(pat, path_of(ps, r as usize)))
        .collect()
}

/// 在路径区中搜索（用于带路径的查询）
pub fn search_paths(indexes: &[Index], vol: usize, tokens: &[Vec<u8>], limit: usize) -> Vec<u32> {
    ensure_path_blobs(indexes);
    let guard = PATH_BLOBS.lock().unwrap();
    let ps = match guard.as_ref().and_then(|(_, v)| v.get(vol)) {
        Some(ps) => ps,
        None => return Vec::new(),
    };
    let mut sets: Vec<Vec<u32>> = tokens
        .par_iter()
        .map(|t| {
            if has_wildcard(t) {
                scan_wildcard_path(ps, t)
            } else {
                scan_literal_path(ps, t)
            }
        })
        .collect();
    if sets.is_empty() {
        return Vec::new();
    }
    sets.sort_by_key(|s| s.len());
    let pivot = sets.remove(0);
    let mut result: Vec<u32> = if sets.is_empty() {
        pivot
    } else {
        let rest = sets;
        pivot
            .into_par_iter()
            .filter(|r| rest.iter().all(|s| s.binary_search(r).is_ok()))
            .collect()
    };
    result.sort_unstable();
    if limit > 0 && result.len() > limit {
        result.truncate(limit);
    }
    result
}

/// 按要求排序命中的记录下标
pub fn sort_hits(index: &Index, hits: &mut [u32], by: SortBy) {
    if by == SortBy::Path {
        // 与 sort_by_path 同理：先拼 key 再排，别把路径拼接塞进比较器
        let mut pairs: Vec<(Box<str>, u32)> = hits
            .iter()
            .map(|&i| {
                let mut p = index.full_path(i);
                p.make_ascii_lowercase();
                (p.into_boxed_str(), i)
            })
            .collect();
        pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (slot, (_, i)) in hits.iter_mut().zip(pairs) {
            *slot = i;
        }
        return;
    }
    match by {
        SortBy::Name => hits.sort_unstable_by(|&a, &b| index.lower_name(a).cmp(index.lower_name(b))),
        SortBy::Modified => hits.sort_unstable_by(|&a, &b| index.mtime(b).cmp(&index.mtime(a))),
        SortBy::Size => hits.sort_unstable_by(|&a, &b| {
            let sa = index.size(a).unwrap_or(u64::MAX);
            let sb = index.size(b).unwrap_or(u64::MAX);
            sb.cmp(&sa)
        }),
        SortBy::Path => unreachable!("path sort is handled above"),
    }
}

/// 解析查询：返回 (是否需要路径匹配, token 列表)
pub fn parse_query(query: &str) -> (bool, Vec<Vec<u8>>) {
    let path_mode = query.contains('\\') || query.contains('/');
    (path_mode, tokenize(query))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{write_index, Entry, NO_PARENT};
    use std::sync::atomic::{AtomicI64, Ordering};

    /// 每个测试用不同的 build_time，避免 PATH_BLOBS 的全局缓存串台
    static NEXT_BUILD: AtomicI64 = AtomicI64::new(1_700_000_000);

    fn make_index(entries: &[Entry]) -> Index {
        let bt = NEXT_BUILD.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mftfind-search-test-{bt}"));
        let path = dir.join("C.fst");
        write_index(&path, entries, bt).unwrap();
        Index::open(&path).unwrap()
    }

    /// 建一个只有根 + 若干顶层文件的索引
    fn flat_index(names: &[&str]) -> Index {
        let mut entries = vec![Entry {
            name: "C:\\".into(),
            parent: NO_PARENT,
            size: u64::MAX,
            mtime: 0,
            is_dir: true,
            is_reparse: false,
        }];
        for n in names {
            entries.push(Entry::new(*n, 0));
        }
        make_index(&entries)
    }

    fn names(index: &Index, hits: &[u32]) -> Vec<String> {
        hits.iter().map(|&i| index.name(i).to_string()).collect()
    }

    fn run(index: &Index, q: &str) -> Vec<String> {
        let (_, tokens) = parse_query(q);
        names(index, &search(index, &tokens, 0))
    }

    #[test]
    fn glob_match_substring_semantics() {
        // 无通配符的模式等价于子串包含
        assert!(glob_match(b"sql", b"boss.1.sql"));
        assert!(!glob_match(b"sql", b"boss.1.txt"));
        // `*` 任意长度（可为空）
        assert!(glob_match(b"boss.*.sql*", b"boss.2024.sql"));
        assert!(glob_match(b"boss.*.sql*", b"boss..sql"));
        assert!(glob_match(b"boss.*.sql*", b"boss.1.sql.bak"));
        assert!(!glob_match(b"boss.*.sql*", b"boss.sql"));
        // 子串语义：模式不必从名字开头匹配
        assert!(glob_match(b"boss.*.sql*", b"my_boss.1.sql"));
        // `?` 匹配单个字符
        assert!(glob_match(b"a?c", b"abc"));
        assert!(!glob_match(b"a?c", b"ac"));
        // `?` 按 UTF-8 字符算，不是按字节
        assert!(glob_match("?".as_bytes(), "文".as_bytes()));
        assert!(glob_match("文?".as_bytes(), "文字.txt".as_bytes()));
        assert!(!glob_match("文?".as_bytes(), "文".as_bytes()));
        // 纯 `*` 匹配一切
        assert!(glob_match(b"*", b""));
        assert!(glob_match(b"*", b"anything"));
    }

    #[test]
    fn wildcard_search_in_names() {
        let ix = flat_index(&[
            "boss.2024.sql",
            "boss.sql",
            "my_boss.1.sql.bak",
            "boss.1.sqlx",
            "other.txt",
        ]);
        let mut got = run(&ix, "boss.*.sql*");
        got.sort();
        assert_eq!(
            got,
            vec!["boss.1.sqlx", "boss.2024.sql", "my_boss.1.sql.bak"]
        );
    }

    #[test]
    fn literal_token_does_not_match_across_records() {
        // 名字区是首尾相接拼起来的：abc + def 会拼出 "abcdef"，
        // 搜索 cde 不能命中任何一条记录
        let ix = flat_index(&["abc", "def"]);
        assert!(run(&ix, "cde").is_empty());
        assert_eq!(run(&ix, "bcd").len(), 0);
        // 真实命中仍然保留
        assert_eq!(run(&ix, "abc"), vec!["abc"]);
    }

    #[test]
    fn wildcard_star_does_not_cross_name_boundary() {
        let ix = flat_index(&["bos", "s.txt"]);
        // 拼接后的 blob 里存在 "boss.txt"，但 * 不能跨文件匹配
        assert!(run(&ix, "boss*").is_empty());
    }

    #[test]
    fn wildcard_search_in_paths() {
        let root = Entry {
            name: "C:\\".into(),
            parent: NO_PARENT,
            size: u64::MAX,
            mtime: 0,
            is_dir: true,
            is_reparse: false,
        };
        let mut docs = Entry::new("docs", 0);
        docs.is_dir = true;
        let mut entries = vec![root, docs, Entry::new("a.sql", 1), Entry::new("b.txt", 1)];
        entries.push(Entry::new("deep", 1));
        entries.push(Entry::new("boss.1.sql", 4));
        let ix = make_index(&entries);
        let indexes = vec![ix];
        let (path_mode, tokens) = parse_query("docs\\*.sql");
        assert!(path_mode);
        let mut got: Vec<String> = search_paths(&indexes, 0, &tokens, 0)
            .into_iter()
            .map(|i| indexes[0].full_path(i))
            .collect();
        got.sort();
        assert_eq!(got, vec!["C:\\docs\\a.sql", "C:\\docs\\deep\\boss.1.sql"]);
    }
}
