//! 文件名命中与压缩包条目命中的合并分页。
//!
//! 条目命中使用压缩包外层文件的同一套 id。两边都出现的 id 只保留一次，
//! 位置跟文件名命中；仅条目命中的 id 按出现顺序接在末尾，再按 offset/limit 切页。
//! 这样后面的页也能取到仅条目命中，而不是只并进第一页。

use std::collections::HashSet;

/// 去重合并：先按 `file_ids` 的相对顺序，再把不在其中的 `archive_ids` 按出现顺序追加到末尾。
fn merge_ids(file_ids: &[u64], archive_ids: &[u64]) -> Vec<u64> {
    let mut seen = HashSet::with_capacity(file_ids.len().saturating_add(archive_ids.len()));
    let mut merged = Vec::with_capacity(seen.capacity());
    for id in file_ids.iter().chain(archive_ids.iter()).copied() {
        if seen.insert(id) {
            merged.push(id);
        }
    }
    merged
}

/// 合并后按 `offset`/`limit` 切出一页。`limit == 0` 或 `offset` 越过合并长度时为空。
pub(crate) fn merged_page(
    file_ids: &[u64],
    archive_ids: &[u64],
    offset: usize,
    limit: usize,
) -> Vec<u64> {
    if limit == 0 {
        return Vec::new();
    }
    let merged = merge_ids(file_ids, archive_ids);
    if offset >= merged.len() {
        return Vec::new();
    }
    merged[offset..].iter().copied().take(limit).collect()
}

/// 去重合并后的命中总数。
pub(crate) fn merged_total(file_ids: &[u64], archive_ids: &[u64]) -> usize {
    merge_ids(file_ids, archive_ids).len()
}

#[cfg(test)]
mod tests {
    use super::{merged_page, merged_total};

    /// 文件名命中 1、2、3；条目命中重叠 2，另有仅条目的 30、10。
    fn sample() -> (&'static [u64], &'static [u64]) {
        (&[1, 2, 3], &[2, 30, 10, 30])
    }

    #[test]
    fn first_page_has_file_hits_and_archive_only_hits() {
        let (files, archives) = sample();
        // 合并序列 [1, 2, 3, 30, 10]；第一页同时裁到文件命中和仅条目命中。
        assert_eq!(merged_page(files, archives, 0, 4), vec![1, 2, 3, 30]);
    }

    #[test]
    fn second_page_still_returns_archive_only_hits() {
        let (files, archives) = sample();
        assert_eq!(merged_page(files, archives, 4, 4), vec![10]);
    }

    #[test]
    fn overlapping_id_appears_once() {
        let (files, archives) = sample();
        assert_eq!(merged_page(files, archives, 0, 10), vec![1, 2, 3, 30, 10]);
        assert_eq!(merged_total(files, archives), 5);
        // 重叠 id 留在文件名命中的位置，不跟着条目命中挪到末尾。
        assert_eq!(merged_page(&[10, 20], &[20, 30], 0, 10), vec![10, 20, 30]);
        assert_eq!(merged_total(&[10, 20], &[20, 30]), 3);
    }

    #[test]
    fn offset_past_end_is_empty() {
        let (files, archives) = sample();
        assert!(merged_page(files, archives, 5, 10).is_empty());
        assert!(merged_page(files, archives, 100, 1).is_empty());
        assert!(merged_page(files, archives, 0, 0).is_empty());
        assert_eq!(merged_total(&[], &[]), 0);
    }
}