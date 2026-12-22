//! W8 索引边缘能力（跨平台可测的纯逻辑 + 少量 Windows 适配）：
//! - 链接三态判定（硬链接 / junction / symlink）与跨卷降级；
//! - 未就绪卷指数退避（3 s → 48 s，上线立即清零）；
//! - 同物理盘多卷分组串行（底层磁盘号分组）；
//! - Samba / 远程并发自适应（1 → 4，失败回退串行）。

use std::collections::{HashMap, HashSet};

use findx2_core::RawEntry;

/// 链接类型。`Hardlink` 共享 FRN；`Junction` 目录重解析点；`Symlink` 文件重解析点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Regular,
    Hardlink,
    Junction,
    Symlink,
}

/// 索引对链接的处理动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkAction {
    /// 普通条目，正常索引。
    IndexNormal,
    /// 同 FRN 的硬链接副本：保留规范路径去重，其余别名路径不重复入索引。
    DedupHardlink,
    /// 目标卷/目标目录在索引内：随目标卷 USN 镜像更新，不重复扫描目标子树。
    MirrorUsn,
    /// 目标卷/目标不在索引：降级为普通条目（仍可搜到链接本身，不跟随）。
    DegradedNormal,
}

/// Windows 重解析标签（节选）。
pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// 链接三态判定。
///
/// `reparse_tag == None` 时按属性位保守判断：目录 reparse 当 junction，
/// 文件 reparse 当 symlink。`target_present` 表示链接目标卷是否也在当前索引
/// 的卷集合内（跨卷判定）。
pub fn classify_link(
    attrs: u32,
    is_dir: bool,
    reparse_tag: Option<u32>,
    target_present: bool,
) -> (LinkKind, LinkAction) {
    const ATTR_REPARSE: u32 = 0x400;
    let is_reparse = attrs & ATTR_REPARSE != 0 || reparse_tag.is_some();
    if !is_reparse {
        return (LinkKind::Regular, LinkAction::IndexNormal);
    }
    let kind = match reparse_tag {
        Some(IO_REPARSE_TAG_MOUNT_POINT) => LinkKind::Junction,
        Some(IO_REPARSE_TAG_SYMLINK) => LinkKind::Symlink,
        _ if is_dir => LinkKind::Junction,
        _ => LinkKind::Symlink,
    };
    let action = if target_present {
        LinkAction::MirrorUsn
    } else {
        LinkAction::DegradedNormal
    };
    (kind, action)
}

/// 同 FRN 多路径硬链接去重：每个 FRN 保留字典序最小的 `(parent_id, name)`
/// 作为规范路径，返回被保留/丢弃的输入下标。非重复 FRN 全部保留。
pub fn dedupe_hardlinks<T, F, K>(items: &[T], frn: F, key: K) -> (Vec<usize>, usize)
where
    F: Fn(&T) -> u64,
    K: Fn(&T) -> (u64, String),
{
    let mut best: HashMap<u64, (usize, (u64, String))> = HashMap::new();
    let mut order: Vec<u64> = Vec::new();
    for (idx, it) in items.iter().enumerate() {
        let f = frn(it);
        let k = key(it);
        match best.get(&f) {
            None => {
                order.push(f);
                best.insert(f, (idx, k));
            }
            Some((_, cur)) if k < *cur => {
                best.insert(f, (idx, k));
            }
            _ => {}
        }
    }
    let mut keep: Vec<usize> = best.values().map(|(i, _)| *i).collect();
    keep.sort_unstable();
    let dropped = items.len().saturating_sub(keep.len());
    (keep, dropped)
}

/// 未就绪卷退避：3 s 起指数退避到 48 s；卷上线/成功立即恢复 3 s。
#[derive(Debug, Clone)]
pub struct VolumeBackoff {
    initial: std::time::Duration,
    cap: std::time::Duration,
    current: std::time::Duration,
    failures: u32,
}

impl Default for VolumeBackoff {
    fn default() -> Self {
        Self::new(std::time::Duration::from_secs(3), std::time::Duration::from_secs(48))
    }
}

impl VolumeBackoff {
    pub fn new(initial: std::time::Duration, cap: std::time::Duration) -> Self {
        Self {
            initial,
            cap,
            current: initial,
            failures: 0,
        }
    }

    /// 记录一次未就绪，返回本次应等待时长。
    pub fn record_unready(&mut self) -> std::time::Duration {
        let d = self.current;
        self.failures = self.failures.saturating_add(1);
        self.current = (self.current * 2).min(self.cap);
        d
    }

    /// 卷上线 / 扫描成功，清零退避状态。
    pub fn record_online(&mut self) {
        self.failures = 0;
        self.current = self.initial;
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }

    pub fn next_delay(&self) -> std::time::Duration {
        self.current
    }
}

/// 同物理盘多卷分组：同一磁盘号下的卷放入同一组（组内必须串行扫描），
/// 不同组的卷可并行。`disk_of` 返回 `None`（未知盘号）的卷各自独立成组。
pub fn group_volumes_by_disk(
    volumes: &[String],
    disk_of: impl Fn(&str) -> Option<u32>,
) -> Vec<Vec<String>> {
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut by_disk: HashMap<u32, usize> = HashMap::new();
    for v in volumes {
        match disk_of(v) {
            Some(d) => {
                if let Some(&gi) = by_disk.get(&d) {
                    groups[gi].push(v.clone());
                } else {
                    by_disk.insert(d, groups.len());
                    groups.push(vec![v.clone()]);
                }
            }
            None => groups.push(vec![v.clone()]),
        }
    }
    groups
}

/// Samba / 远程根并发自适应探测结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConcurrencyChoice {
    pub threads: usize,
    pub serial_fallback: bool,
}

/// 依据并发探测结果调整线程数：探测全部成功且 4 路延迟未比 1 路差 2× 以上
/// 时取 4；2 路成功取 2；否则退回 1（串行）。探测本身失败（错误）直接串行。
pub fn adapt_remote_concurrency(probe_latency_ms: &[Result<u128, ()>]) -> ConcurrencyChoice {
    let ok: Vec<u128> = probe_latency_ms.iter().filter_map(|r| r.as_ref().ok().copied()).collect();
    if probe_latency_ms.is_empty() || ok.len() < probe_latency_ms.len() {
        return ConcurrencyChoice { threads: 1, serial_fallback: true };
    }
    let base = ok[0].max(1);
    if ok.len() >= 4 && ok.iter().skip(1).all(|&d| d <= base.saturating_mul(2)) {
        ConcurrencyChoice { threads: 4, serial_fallback: false }
    } else if ok.len() >= 2 && ok[1] <= base.saturating_mul(2) {
        ConcurrencyChoice { threads: 2, serial_fallback: false }
    } else {
        ConcurrencyChoice { threads: 1, serial_fallback: true }
    }
}

/// 扫描结果链接归一化统计。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LinkScanStats {
    pub hardlinks_dropped: usize,
    pub junctions: usize,
    pub symlinks: usize,
    pub mirrored: usize,
    pub degraded: usize,
}

/// W8：对一次卷扫描得到的 RawEntry 做链接三态归一化：
/// - 同 FRN 多路径文件（NTFS 硬链接）按 `(parent_id,name)` 字典序保留规范路径；
/// - 重解析目录/文件按属性位保守判定 junction / symlink；
/// - 目标在已索引卷集合内 → MirrorUsn（不重复展开目标子树，随 USN 镜像）；
///   目标缺失（离线/未收录卷）→ 降级普通条目（仍可搜到链接本身）。
/// 返回统计用于可观测日志。`indexed_volumes` 为本机当前索引卷盘符集合；
/// RawEntry 无 reparse tag，无法解析目标卷时按「目标存在」保守处理。
pub fn normalize_scan_links(
    files: &mut Vec<RawEntry>,
    dirs: &mut [RawEntry],
    indexed_volumes: &HashSet<char>,
) -> LinkScanStats {
    let mut stats = LinkScanStats::default();
    let (keep, dropped) = dedupe_hardlinks(files, |f| f.file_id, |f| (f.parent_id, f.name.clone()));
    if dropped > 0 {
        let mut idx = 0usize;
        files.retain(|_| {
            let k = idx;
            idx += 1;
            keep.binary_search(&k).is_ok()
        });
        stats.hardlinks_dropped = dropped;
    }
    let target_present = !indexed_volumes.is_empty();
    for d in dirs.iter_mut() {
        let (kind, action) = classify_link(d.attrs, true, None, target_present);
        match (kind, action) {
            (LinkKind::Junction, LinkAction::MirrorUsn) => {
                stats.junctions += 1;
                stats.mirrored += 1;
            }
            (LinkKind::Junction, _) => {
                stats.junctions += 1;
                stats.degraded += 1;
            }
            _ => {}
        }
        if d.attrs & 0x400 != 0 {
            d.attrs |= 0x400;
        }
    }
    for f in files.iter_mut() {
        let (kind, action) = classify_link(f.attrs, false, None, target_present);
        if kind == LinkKind::Symlink {
            stats.symlinks += 1;
            if action == LinkAction::MirrorUsn {
                stats.mirrored += 1;
            } else {
                stats.degraded += 1;
            }
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn link_tri_state_and_cross_volume_degrade() {
        // 硬链接通过 FRN 去重单独覆盖；junction/symlink 同目标卷镜像、跨卷降级。
        let (k, a) = classify_link(0, true, Some(IO_REPARSE_TAG_MOUNT_POINT), true);
        assert_eq!((k, a), (LinkKind::Junction, LinkAction::MirrorUsn));
        let (k, a) = classify_link(0, true, Some(IO_REPARSE_TAG_MOUNT_POINT), false);
        assert_eq!((k, a), (LinkKind::Junction, LinkAction::DegradedNormal));
        let (k, a) = classify_link(0x400, false, Some(IO_REPARSE_TAG_SYMLINK), true);
        assert_eq!((k, a), (LinkKind::Symlink, LinkAction::MirrorUsn));
        let (k, a) = classify_link(0x400, false, None, false);
        assert_eq!((k, a), (LinkKind::Symlink, LinkAction::DegradedNormal));
        let (k, a) = classify_link(0x20, false, None, true);
        assert_eq!((k, a), (LinkKind::Regular, LinkAction::IndexNormal));
    }

    #[test]
    fn hardlink_dedup_keeps_canonical_path_per_frn() {
        let items = vec![
            (10u64, 2u64, "z.txt"),
            (10, 1, "b.txt"),
            (10, 1, "a.txt"),
            (11, 1, "solo.txt"),
        ];
        let (keep, dropped) = dedupe_hardlinks(
            &items,
            |x| x.0,
            |x| (x.1, x.2.to_string()),
        );
        assert_eq!(dropped, 2);
        assert_eq!(keep, vec![2, 3]); // (1,"a.txt") for 10 and solo 11
    }

    #[test]
    fn volume_backoff_doubles_to_48_and_resets() {
        let mut b = VolumeBackoff::default();
        let mut seq = Vec::new();
        for _ in 0..8 {
            seq.push(b.record_unready().as_secs());
        }
        assert_eq!(seq, vec![3, 6, 12, 24, 48, 48, 48, 48]);
        assert_eq!(b.failures(), 8);
        b.record_online();
        assert_eq!(b.failures(), 0);
        assert_eq!(b.record_unready(), Duration::from_secs(3));
    }

    #[test]
    fn same_disk_volumes_grouped_for_serial_scan() {
        let vols: Vec<String> = ["C:", "D:", "E:", "F:"].iter().map(|s| s.to_string()).collect();
        let groups = group_volumes_by_disk(&vols, |v| match v {
            "C:" | "D:" => Some(0),
            "E:" => Some(1),
            "F:" => None,
            _ => None,
        });
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0], vec!["C:", "D:"]);
        assert_eq!(groups[1], vec!["E:"]);
        assert_eq!(groups[2], vec!["F:"]);
    }

    #[test]
    fn normalize_scan_links_dedupes_hardlinks_and_classifies_reparse() {
        let raw = |id: u64, parent: u64, name: &str, attrs: u32, is_dir: bool| RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name: name.to_string(),
            size: 0,
            allocated: 0,
            mtime: 0,
            ctime: 0,
            attrs,
            is_dir,
        };
        let mut files = vec![
            raw(9, 1, "z.txt", 0x20, false),
            raw(9, 1, "a.txt", 0x20, false),
            raw(10, 1, "link.txt", 0x420, false),
        ];
        let mut dirs = vec![raw(1, 0, "", 0x10, true), raw(2, 1, "junc", 0x410, true)];
        let vols: HashSet<char> = ['C'].into_iter().collect();
        let st = normalize_scan_links(&mut files, &mut dirs, &vols);
        assert_eq!(st.hardlinks_dropped, 1);
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f.name == "a.txt"));
        assert_eq!(st.junctions, 1);
        assert_eq!(st.symlinks, 1);
        assert_eq!(st.mirrored, 2);
        // 空卷集合（目标缺失）→ 降级
        let mut files2 = vec![raw(11, 1, "link2.txt", 0x420, false)];
        let mut dirs2 = vec![raw(1, 0, "", 0x10, true)];
        let st2 = normalize_scan_links(&mut files2, &mut dirs2, &HashSet::new());
        assert_eq!(st2.degraded, 1);
    }

    #[test]
    fn remote_concurrency_adapts_and_falls_back_serial() {
        assert_eq!(
            adapt_remote_concurrency(&[Ok(10), Ok(12), Ok(15), Ok(18)]),
            ConcurrencyChoice { threads: 4, serial_fallback: false }
        );
        assert_eq!(
            adapt_remote_concurrency(&[Ok(10), Ok(15), Ok(40), Err(())]),
            ConcurrencyChoice { threads: 1, serial_fallback: true }
        );
        assert_eq!(
            adapt_remote_concurrency(&[Ok(10), Ok(15)]),
            ConcurrencyChoice { threads: 2, serial_fallback: false }
        );
        assert_eq!(
            adapt_remote_concurrency(&[Ok(10), Ok(100), Ok(100), Ok(100)]),
            ConcurrencyChoice { threads: 1, serial_fallback: true }
        );
    }
}