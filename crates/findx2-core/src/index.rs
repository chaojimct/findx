//! `IndexStore` and `IndexBuilder`: compact indexed namespace.
/// Volume-qualified mutation targets resolved by the engine runtime, never by a global FRN alias.
#[derive(Clone, Copy, Debug)]
pub struct ResolvedMutation {
    pub entry: Option<u32>,
    pub parent: u32,
    pub directory: Option<u32>,
}

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hasher;
use std::io::Write;

use fxhash::FxHashMap;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::sync::Arc;

use crate::platform::{ChangeEvent, RawEntry};

/// `FRN -> entry/dir 下标` 的紧凑映射。
///
/// 历史：v1 是 `FxHashMap<u64,u32>`；hashbrown 实测在 8.5M 条目下吃掉 ~200 MB
/// （12 B 净数据 + ~12 B/entry 控制位 + 50% 装填率冗余 + 容量 ×2 的预分配）。
/// Everything 同规模 RSS 700 MB 的关键差距正出在这里。
///
/// 当前实现：双层结构
/// - `sorted: Vec<(u64, u32)>`：净 12 B/项，无哈希开销，构建期一次性 sort（O(N log N)）。
///   8.5M 条目 ≈ 100 MB，对照 hashbrown 节省 ~100 MB，且加载时 cache friendly。
/// - `overlay: FxHashMap<u64, u32>`：USN 增量场景（Create / Rename）下的覆盖表，
///   永远很小（~MB 级）。查询时先查 overlay（覆盖语义），未命中再二分 sorted。
///
/// `get` 的成本：
/// - cold path = 二分 23 次比较（log2 8.5M），实测 < 100 ns，比哈希慢可忽略；
/// - 搜索热路径根本不用 `frn_to_entry`，所以这点开销不进 P50。
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct ScopedIdentity {
    frn: u64,
    idx: u32,
    volume_slot: u32,
}
// SAFETY: 全零位是合法值（u64/u32），Copy，无 Drop。
unsafe impl crate::spill::SpillElem for ScopedIdentity {}

#[derive(Debug, Default, Clone)]
pub struct FrnIdxMap {
    sorted: crate::spill::SpillVec<ScopedIdentity>,
    /// USN 增量过来的 ((frn, volume_slot) -> idx) 覆盖。
    overlay: FxHashMap<(u64, u32), u32>,
}

impl FrnIdxMap {
    /// Read-only backing-capacity diagnostic; hash table allocator overhead is not exact.
    pub fn memory_capacity_stats(&self) -> serde_json::Value {
        serde_json::json!({"sorted_len":self.sorted.len(),"sorted_capacity":self.sorted.capacity(),"sorted_element_bytes":std::mem::size_of::<ScopedIdentity>(),"sorted_capacity_bytes":self.sorted.capacity()*std::mem::size_of::<ScopedIdentity>(),"overlay_len":self.overlay.len(),"overlay_capacity":self.overlay.capacity(),"overlay_allocation_bytes":"not measured"})
    }
    pub fn new() -> Self {
        Self::default()
    }

    /// 仅为 sorted 段预分配，overlay 走默认 0 容量；与 hashbrown 相比少了 2x 系数。
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            sorted: crate::spill::SpillVec::with_capacity(cap),
            overlay: FxHashMap::default(),
        }
    }

    /// 兼容旧 `FxHashMap::with_capacity_and_hasher` 调用签名（hasher 参数被忽略）。
    pub fn with_capacity_and_hasher<H>(cap: usize, _hasher: H) -> Self {
        Self::with_capacity(cap)
    }

    /// 构建期：批量 push 后调用一次 sort_dedup_keep_last，把 sorted 段建成紧凑形态。
    /// 同 frn 多次 push 时保留最后一次（与 HashMap insert 语义一致）。
    pub fn finalize_build(&mut self) {
        // rayon 并行排序：加载路径 8.5M 条目时省 ~1.5s（单线程 unstable sort 是启动大头之一）；
        // 小数据（<4096）rayon 自动退化为串行，无额外开销。
        self.sorted.par_sort_unstable_by_key(|s| (s.frn, s.volume_slot));
        // 仅对同一 (frn, volume_slot) 去重并保留最后一次，两卷相同 FRN 同时保留。
        if self.sorted.len() > 1 {
            let mut write = 0usize;
            for read in 0..self.sorted.len() {
                if read + 1 < self.sorted.len()
                    && self.sorted[read].frn == self.sorted[read + 1].frn
                    && self.sorted[read].volume_slot == self.sorted[read + 1].volume_slot
                {
                    continue;
                }
                if write != read {
                    self.sorted[write] = self.sorted[read];
                }
                write += 1;
            }
            self.sorted.truncate(write);
        }
        self.sorted.shrink_to_fit();
    }

    /// 构建期 push（不去重、不排序），结束后请调用 `finalize_build`。
    pub fn push_unsorted(&mut self, frn: u64, idx: u32) {
        self.push_unsorted_on(frn, idx, 0);
    }
    pub fn push_unsorted_on(&mut self, frn: u64, idx: u32, volume_slot: u32) {
        self.sorted.push(ScopedIdentity { frn, idx, volume_slot });
    }

    /// 增量场景：写入覆盖表（与 HashMap 的 insert 语义一致：返回旧值 / None）。
    /// 不直接改 sorted 段，避免 O(N) shift。
    pub fn insert(&mut self, frn: u64, idx: u32) -> Option<u32> {
        self.insert_scoped(frn, idx, 0)
    }
    pub fn insert_scoped(&mut self, frn: u64, idx: u32, volume_slot: u32) -> Option<u32> {
        if let Some(prev) = self.overlay.insert((frn, volume_slot), idx) {
            return Some(prev);
        }
        self.get_scoped(frn, volume_slot)
    }

    /// 与 `HashMap::get` 同名同形：返回 `Option<&u32>`。
    /// overlay 命中时直接借出 overlay 内的 u32 引用；sorted 命中时借 sorted 段内的 u32 引用。
    /// 二者借用都来自 &self，借用期 ≤ &self，符合 Rust 别名规则。
    pub fn get(&self, frn: &u64) -> Option<&u32> {
        let mut found: Option<&u32> = None;
        for ((f, _), v) in &self.overlay {
            if f == frn {
                if let Some(prev) = found {
                    if prev != v { return None; }
                } else { found = Some(v); }
            }
        }
        let i = self.sorted.partition_point(|s| s.frn < *frn);
        let mut j = i;
        while j < self.sorted.len() && self.sorted[j].frn == *frn {
            if self.overlay.contains_key(&(*frn, self.sorted[j].volume_slot)) {
                j += 1;
                continue;
            }
            let v = &self.sorted[j].idx;
            if let Some(prev) = found {
                if *prev != *v { return None; }
            } else { found = Some(v); }
            j += 1;
        }
        found
    }
    pub fn get_scoped(&self, frn: u64, volume_slot: u32) -> Option<u32> {
        if let Some(&v) = self.overlay.get(&(frn, volume_slot)) {
            return Some(v);
        }
        self.sorted
            .binary_search_by_key(&(frn, volume_slot), |s| (s.frn, s.volume_slot))
            .ok()
            .map(|i| self.sorted[i].idx)
    }

    /// 批量 `(frn, volume_slot)` → `entry_idx`：对已排序的 `sorted` 做一次顺序归并。
    ///
    /// 逐条 `get_scoped` 每条都是一次跨越数百万元素的二分，冷页时实测 ≈10µs；
    /// 一次 `content:` 查询动辄几万命中就是几百毫秒。归并扫描是顺序访存，
    /// 同规模可降到几毫秒。返回值不保证顺序、可能有重复（调用方按集合用）。
    pub fn lookup_scoped_batch(&self, keys: &mut [(u64, u32)]) -> Vec<u32> {
        if keys.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<u32> = Vec::with_capacity(keys.len());
        let mut need: Vec<(u64, u32)> = Vec::with_capacity(keys.len());
        for &(frn, slot) in keys.iter() {
            match self.overlay.get(&(frn, slot)) {
                Some(&idx) => out.push(idx),
                None => need.push((frn, slot)),
            }
        }
        if need.is_empty() || self.sorted.is_empty() {
            return out;
        }
        need.sort_unstable();
        need.dedup();
        let sorted = &self.sorted[..];
        // 小批量（页级命中、几十到几百条）用二分：归并要从下标 0 顺序扫到每个键所在位置，
        // 1400 万条 `sorted` ≈ 280MB，扫一遍就是 40ms 级——这就是纯 `content:` 查询在
        // 内容索引只要 5ms 的情况下仍然悬着 50ms 的原因。少量键二分只有 ~24 次比较/键。
        // 大批量（几万命中）仍走归并：一遍顺序扫完所有键，比几万次随机二分更快。
        const BATCH_BINARY_MAX: usize = 4096;
        if need.len() <= BATCH_BINARY_MAX {
            for key in &need {
                if let Ok(pos) = sorted.binary_search_by(|s| (s.frn, s.volume_slot).cmp(key)) {
                    out.push(sorted[pos].idx);
                }
            }
            return out;
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < need.len() && j < sorted.len() {
            let s = &sorted[j];
            match (s.frn, s.volume_slot).cmp(&need[i]) {
                std::cmp::Ordering::Less => j += 1,
                std::cmp::Ordering::Greater => i += 1,
                std::cmp::Ordering::Equal => {
                    out.push(s.idx);
                    i += 1;
                    j += 1;
                }
            }
        }
        out
    }

    /// 值版本，省去 `*x.get(...).unwrap_or(&0)` 写法。
    pub fn get_idx(&self, frn: u64) -> Option<u32> {
        self.get(&frn).copied()
    }

    pub fn contains_key(&self, frn: &u64) -> bool {
        self.get_idx(*frn).is_some()
    }

    pub fn len(&self) -> usize {
        // 上界估计：overlay 与 sorted 可能 frn 重叠；精确去重代价高，调用方仅用于诊断。
        self.sorted.len() + self.overlay.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sorted.is_empty() && self.overlay.is_empty()
    }

    /// 合并相邻 store 时使用：把 (k, v) 序列耗尽地拷贝出来（包含 overlay）。
    /// 调用方必须自行 finalize_build。
    pub fn drain(&mut self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.drain_scoped().map(|(frn, idx, _slot)| (frn, idx))
    }
    pub fn drain_scoped(&mut self) -> impl Iterator<Item = (u64, u32, u32)> + '_ {
        let sorted_iter = self.sorted.drain(..).map(|s| (s.frn, s.idx, s.volume_slot));
        let overlay_iter = self.overlay.drain().map(|((frn, slot), idx)| (frn, idx, slot));
        sorted_iter.chain(overlay_iter)
    }
    pub fn clone_overlay(&self) -> FxHashMap<(u64, u32), u32> { self.overlay.clone() }
    pub fn restore_overlay(&mut self, overlay: FxHashMap<(u64, u32), u32>) { self.overlay = overlay; }

    /// 内存占用估算（用于诊断 / progress 日志）。
    pub fn approx_bytes(&self) -> usize {
        self.sorted.capacity() * std::mem::size_of::<ScopedIdentity>()
            + self.overlay.capacity() * (std::mem::size_of::<((u64, u32), u32)>() + 8)
    }
}

/// 每卷增量游标 / 持久化元数据（跨平台）。
///
/// Windows：`volume_letter` + `volume_serial` + USN journal；`root_prefix` 为 `C:\`。
/// Unix：`volume_letter == 0`，`volume_id` 为 APFS UUID / `st_dev`，`root_prefix` 为挂载点。
/// `usn_journal_id` / `last_usn` 在非 NTFS 上分别表示 watch 世代与事件游标。
#[derive(Debug, Clone)]
pub struct VolumeState {
    pub volume_letter: u8,
    pub volume_serial: u32,
    pub usn_journal_id: u64,
    pub last_usn: u64,
    /// 该卷在全局 `entries` 中的起始下标
    pub first_entry_idx: u32,
    /// 显示与排除规则用的根前缀：`C:\` 或 `/System/Volumes/Data`
    pub root_prefix: String,
    /// 稳定卷身份：盘符 / APFS UUID / `st_dev` 十进制
    pub volume_id: String,
}

impl VolumeState {
    pub fn windows(
        letter: u8,
        serial: u32,
        journal_id: u64,
        last_usn: u64,
        first_entry_idx: u32,
    ) -> Self {
        let c = letter as char;
        Self {
            volume_letter: letter,
            volume_serial: serial,
            usn_journal_id: journal_id,
            last_usn,
            first_entry_idx,
            root_prefix: format!("{}:\\", c),
            volume_id: format!("{}", c.to_ascii_uppercase()),
        }
    }

    pub fn unix(
        volume_id: impl Into<String>,
        root_prefix: impl Into<String>,
        watch_gen: u64,
        watch_cursor: u64,
        first_entry_idx: u32,
    ) -> Self {
        Self {
            volume_letter: 0,
            volume_serial: 0,
            usn_journal_id: watch_gen,
            last_usn: watch_cursor,
            first_entry_idx,
            root_prefix: root_prefix.into(),
            volume_id: volume_id.into(),
        }
    }

    /// v5 盘符记录补全 `root_prefix` / `volume_id`。
    pub fn infer_legacy_windows_identity(&mut self) {
        if !self.root_prefix.is_empty() {
            return;
        }
        if self.volume_letter != 0 && (self.volume_letter as char).is_ascii_alphabetic() {
            let c = self.volume_letter as char;
            self.root_prefix = format!("{}:\\", c);
            if self.volume_id.is_empty() {
                self.volume_id = format!("{}", c.to_ascii_uppercase());
            }
        }
    }

    pub fn is_unix(&self) -> bool {
        self.root_prefix.starts_with('/')
            || (self.volume_letter == 0 && self.root_prefix.contains('/'))
    }

    pub fn path_sep_byte(&self) -> u8 {
        if self.is_unix() {
            b'/'
        } else {
            b'\\'
        }
    }
}

/// 卷前缀 + 目录物化路径（内部目录段仍可能用 `\`）。
pub(crate) fn compose_volume_dir_path(vol: &VolumeState, dir_path: &[u8]) -> String {
    let dir = String::from_utf8_lossy(dir_path);
    if vol.is_unix() {
        let rel = dir.replace('\\', "/");
        join_unix_prefix(&vol.root_prefix, &rel)
    } else {
        // WSL 等伪卷的 root_prefix 是 UNC（\\wsl.localhost\\Ubuntu），不是盘符：
        // 直接拼 root_prefix，绝不能落到 "Ä:\" 这种伪盘符路径上。
        let prefix = vol.root_prefix.trim_end_matches('\\');
        let drive_like = vol.root_prefix.len() == 3
            && vol.root_prefix.as_bytes()[1] == b':'
            && vol.root_prefix.as_bytes()[0].is_ascii_alphabetic();
        if !prefix.is_empty() && !drive_like {
            let rel = dir.trim_matches('\\');
            if rel.is_empty() {
                prefix.to_string()
            } else {
                format!("{prefix}\\{rel}")
            }
        } else {
            let letter = if vol.volume_letter == 0 {
                'C'
            } else {
                (vol.volume_letter as char).to_ascii_uppercase()
            };
            compose_windows_dir_path(letter, &dir)
        }
    }
}

// Legacy merged-volume roots are self-parented, not necessarily index zero.
// Older cached materializations can contain redundant root separators. Normalize
// only the read-side drive/directory join; do not rewrite any persisted cache.
fn compose_windows_dir_path(letter: char, dir: &str) -> String {
    format!("{letter}:\\{}", dir.trim_matches('\\'))
}

pub(crate) fn join_unix_prefix(root_prefix: &str, rel: &str) -> String {
    let rel = rel.trim_start_matches(['/', '\\']);
    let prefix = root_prefix.trim_end_matches('/');
    if rel.is_empty() {
        if prefix.is_empty() {
            "/".into()
        } else {
            prefix.to_string()
        }
    } else if prefix.is_empty() {
        format!("/{rel}")
    } else {
        format!("{prefix}/{rel}")
    }
}

pub(crate) fn paths_excluded(full: &str, ex: &str, sep: u8) -> bool {
    let full = full.to_ascii_lowercase();
    let ex = ex.trim_end_matches(['\\', '/']).to_ascii_lowercase();
    if full == ex {
        return true;
    }
    let sep = sep as char;
    full.starts_with(&format!("{ex}{sep}"))
}

/// 目录项（路径重建）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntry {
    pub frn: u64,
    pub parent_idx: u32,
    /// 目录名在 `names_buf` 中的偏移与长度（与 FileEntry 命名一致）
    pub name_offset: u32,
    pub name_len: u16,
}
// SAFETY: 全部字段为整数，全零位合法，Copy，无 Drop。
unsafe impl crate::spill::SpillElem for DirEntry {}

/// 单文件元数据，32 字节（v8 内存/落盘布局；与 v5 磁盘布局逐字节一致）。
///
/// 历史：v4 是 40B（mtime/ctime 都 u64 FILETIME 100ns，浪费）；
/// v5 改用 u32 秒数并压到 32B（8.5M 条目省 68 MB）；
/// v7 加回 8 字节 `allocated`，回到 40B；
/// **v8 把 `allocated` 外移到独立列 [`crate::AllocCol`]**（落盘 `allocated.dat` 8B/条，
/// 加载时 mmap 按需缺页），热表回到 32B —— 扫描热路径不再为不读的 8 字节付 cacheline。
///
/// 字段顺序按 8 字节对齐手排，编译器零 padding，sizeof = 32：
/// ```text
///   0..8   size       u64   逻辑大小
///   8..12  mtime      u32   秒，1970-；0 = 未知
///  12..16  ctime      u32   秒，1970-；0 = 未知
///  16..20  name_offset u32
///  20..24  dir_idx    u32
///  24..28  attrs      u32  (低 8 位 = 类型标志，bits[8..15] = ext_hash_u8)
///  28..30  n_len      u16
///  30..32  _pad       u16
/// ```
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileEntry {
    pub size: u64,
    /// 秒，自 1970-01-01 UTC；0 表示「未知」（mft 首遍未回填或老索引）。
    pub mtime: u32,
    /// 秒，自 1970-01-01 UTC；0 表示「未知」。
    pub ctime: u32,
    pub name_offset: u32,
    pub dir_idx: u32,
    pub attrs: u32,
    pub n_len: u16,
    /// bit0：这条已入库文件的 size/mtime 不得再当成已验证。全局 `metadata_ready`
    /// 翻回 true 也不会把它恢复成已知；只有新的元数据提交会清掉这一位。
    pub _pad: u16,
}
// SAFETY: 全部字段为整数，全零位合法，Copy，无 Drop。
unsafe impl crate::spill::SpillElem for FileEntry {}

/// FILETIME（100ns 自 1601-01-01 UTC）→ Unix 秒（自 1970-01-01 UTC）。
/// 0 → 0（保留「未知」）。
#[inline]
pub fn filetime_to_unix_secs(ft: u64) -> u32 {
    if ft == 0 {
        return 0;
    }
    // 1601 → 1970 共 11644473600 秒 = 116444736000000000 / 10^7。
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    if ft <= EPOCH_DIFF_100NS {
        return 0;
    }
    let secs = (ft - EPOCH_DIFF_100NS) / 10_000_000;
    if secs > u32::MAX as u64 {
        u32::MAX
    } else {
        secs as u32
    }
}

/// Unix 秒 → FILETIME（100ns 自 1601）。0 → 0。
#[inline]
pub fn unix_secs_to_filetime(secs: u32) -> u64 {
    if secs == 0 {
        return 0;
    }
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    EPOCH_DIFF_100NS + (secs as u64) * 10_000_000
}

impl FileEntry {
    pub const ATTR_IS_DIR: u32 = 1 << 0;
    pub const ATTR_HIDDEN: u32 = 1 << 1;
    pub const ATTR_SYSTEM: u32 = 1 << 2;
    pub const ATTR_READONLY: u32 = 1 << 3;
    pub const ATTR_ARCHIVE: u32 = 1 << 4;
    pub const ATTR_DELETED: u32 = 1 << 5;
    /// 墓碑由“排除规则”造成，而不是文件真的被删除。规则放行时可安全复活。
    /// 重解析点（junction/symlink）。只能占一个不参与扩展名哈希（bits 8..15）
    /// 的独立位：早期占用页直接拿 Windows 的 0x400 去测 `attrs`，而目录条目的
    /// `attrs` 低 8 位里塞的是扩展名哈希，结果约一半目录被随机当成 reparse，
    /// 占用页把它们的子树挂到祖父/根上，根下出现深层 node_modules 名字。
    pub const ATTR_REPARSE: u32 = 1 << 30;
    pub const ATTR_POLICY_EXCLUDED: u32 = 1 << 31;
    pub const META_UNVERIFIED: u16 = 1;
    /// bits[8..15] ext_hash_u8
    pub fn ext_hash_u8(self) -> u8 {
        ((self.attrs >> 8) & 0xff) as u8
    }

    pub fn is_deleted(self) -> bool {
        self.attrs & Self::ATTR_DELETED != 0
    }

    #[inline]
    pub fn is_dir_entry(self) -> bool {
        self.attrs & Self::ATTR_IS_DIR != 0
    }

    pub fn metadata_unverified(self) -> bool {
        self._pad & Self::META_UNVERIFIED != 0
    }

    pub fn set_metadata_unverified(&mut self, unverified: bool) {
        if unverified {
            self._pad |= Self::META_UNVERIFIED;
        } else {
            self._pad &= !Self::META_UNVERIFIED;
        }
    }

    /// 从 USN/MFT 的 Windows `FileAttributes` 低 8 位装入「文件」条目的 attrs 低字节。
    /// - `FILE_ATTRIBUTE_READONLY`(0x01) 与 `ATTR_IS_DIR` 同位 → 清 bit0。
    /// - `FILE_ATTRIBUTE_ARCHIVE`(0x20) 与 `ATTR_DELETED`(1<<5) 同位 → 清 bit5；
    ///   否则几乎所有带存档位的普通文件会在 `is_deleted()` 里被当成已删除，搜索全只剩目录。
    #[inline]
    pub fn pack_attrs_from_windows_file(win_attrs: u32) -> u32 {
        let mut a = (win_attrs & 0xff) & !Self::ATTR_IS_DIR;
        a &= !Self::ATTR_DELETED;
        a
    }
}

pub struct NamespaceCheckpoint {
    names_len: usize,
    entries_len: usize,
    dirs_len: usize,
    frns_len: usize,
    ranges_len: usize,
    paths_len: usize,
    log_len: Option<usize>,
    frn_overlay: FxHashMap<(u64, u32), Option<u32>>,
    dir_overlay: FxHashMap<(u64, u32), Option<u32>>,
    saved: FxHashMap<u32, SlotSnap>,
}
struct SlotSnap {
    idx: u32,
    entry: FileEntry,
    allocated: u64,
    frn: u64,
    deleted: bool,
    tri: bool,
    cjk: bool,
    dir: Option<(u32, DirEntry, (u32, u32))>,
}

/// 主索引（P0-2 单卷重建需要整体克隆：读锁下 memcpy，搜索不阻塞）。
#[derive(Clone)]
pub struct IndexStore {
    /// 大列统一走 [`crate::spill::SpillVec`]：小索引留在私有堆，大列自动映射到临时文件，
    /// 让服务常驻私有工作集不再被 1.3GB+ 的列容量绑住（对齐 WinShun 的热/冷分层）。
    pub names_buf: crate::spill::SpillVec<u8>,
    /// W2 唯一名字表：`names_buf` 中每个 NUL 结尾名字段的起始字节偏移（升序），下标 = name_id。
    /// 构建 / 加载 / 多卷 merge 后由 [`scan_name_tables`] 整表生成；`append_name` 追加、
    /// checkpoint 回滚 `truncate_name_tables` 同步维护，始终与 `names_buf` 对齐。
    pub name_starts: crate::spill::SpillVec<u32>,
    /// 与 `name_starts` 一一对齐的名字特征字节，见 [`name_trait_byte`]。
    pub name_traits: crate::spill::SpillVec<u8>,
    pub entries: crate::spill::SpillVec<FileEntry>,
    /// v8：与 `entries` 对齐的物理占用列（簇对齐磁盘成本，0 = 未知）。
    /// 名字搜索扫描热路径不读它；占用页 / 磁盘清理 / 排序才 `get(idx)`。
    pub allocated: crate::AllocCol,
    pub dirs: crate::spill::SpillVec<DirEntry>,
    pub dir_index: FrnIdxMap,
    /// 目录完整路径池（小写 UTF-8，如 `\users\alice\`，不含盘符与末尾文件名）。
    /// 可为空：新索引与 Everything 一致仅存父链 + 短名，路径由 [`IndexStore::resolve_dir_path_lower`] 按需拼。
    pub dir_paths_buf: crate::spill::SpillVec<u8>,
    /// 每个 `DirEntry` 在 `dir_paths_buf` 中的 [offset, len)；全 0 表示未物化，走按需解析。
    pub dir_path_ranges: crate::spill::SpillVec<(u32, u32)>,
    pub volumes: Vec<VolumeState>,
    pub ext_filter: [Option<RoaringBitmap>; 256],
    pub deleted: RoaringBitmap,
    /// 「被排除策略隐藏」的条目位图 —— 与 `deleted` **语义正交**。
    ///
    /// 区别是这条架构线的关键：
    /// - `deleted`：文件真的没了（USN 删除事件）。搜索排除、占用**不计**。
    /// - `policy_excluded`：文件还在磁盘上，只是用户/默认策略不想在**搜索**里看到它
    ///   （`\Windows`、`node_modules`、`target/debug` 等）。搜索排除，但**占用必须算**——
    ///   否则磁盘占用统计会漏掉这些目录，用户看到的「已用空间」远小于真实值
    ///   （本机实测：索引只覆盖 193 GB / 磁盘实占 890 GB，78% 不可见）。
    ///
    /// 运行期字段：加载时从 `entries[].attrs & ATTR_POLICY_EXCLUDED` 重建，
    /// **不进 `index.bin`**，所以不涉及索引格式版本变更。
    pub policy_excluded: RoaringBitmap,
    /// 与 `entries[i]` 对齐的文件引用号（Windows FRN），用于 USN 增量删除 / 改名
    pub frns: crate::spill::SpillVec<u64>,
    pub frn_to_entry: FrnIdxMap,
    /// `false` 表示首遍快速建库尚未回填 size/mtime；时间/大小过滤与排序将降级（见 [`SearchEngine`]）。
    pub metadata_ready: bool,
    /// `false` 表示这一份索引的 `FileEntry::allocated` 尚未采集过（v5/v6 老库）。
    ///
    /// 与 `metadata_ready` 正交：老库的 size/mtime 是可信的，只是没有「簇对齐的磁盘成本」
    /// 这一列。置 `false` 时服务端应触发一次 MFT 重读，**只补 `allocated`**，不动 size/mtime
    /// —— 否则升级后磁盘清理建议会对所有文件报「未知」，功能等于失效。
    /// 新库（v7 起）一律 `true`；全部文件都拿到物理占用后落盘为 `true`。
    pub allocated_ready: bool,
    /// 三字节倒排索引（`<index>.tri` 边车 mmap）；`None` = 边车缺失 / 损坏 → 子串查询回退全表扫描。
    /// 只读；USN 增量不原地改写，全部进 `tri_pending`，超阈值后由上层重建边车。
    pub trigram: Option<Arc<crate::trigram::TrigramIndex>>,
    /// trigram 快照之后发生名字新增 / 改名的条目 idx；查询时并入候选集（必要条件超集，验证链兜底）。
    /// 由 [`IndexStore::note_name_change`] 维护；持久化走 `<index>.tri.pending` 边车。
    pub tri_pending: RoaringBitmap,
    /// 名字含「拼音可命中字符」的条目位图（运行时字段，加载 / 建库后重建，USN 增量同步维护）。
    ///
    /// 拼音匹配（lita 正则）的候选超集 = `trigram(needle) ∪ cjk_names`：
    /// 名字要么含 needle 字面（→ trigram 命中），要么含拼音字符（→ 本位图命中），二者必居其一。
    /// 「拼音可命中字符」按 UTF-8 字节近似：任何字节 ≥ 0xE2（码点 ≥ U+2000 量级），
    /// 覆盖 ib-matcher 拼音表全部区间（U+3400–U+9FED、U+20000–U+2D016、U+3007、PUA 等）且略宽，
    /// 只会多扫不会漏扫。
    pub cjk_names: RoaringBitmap,
    /// 用户配置的排除目录（小写、统一反斜杠，**含盘符**，例如 `c:\windows\winsxs`）。
    /// 仅运行时字段，不进 `index.bin`；由 `<index>.exclude.json` sidecar 与 service CLI `--exclude-dir` 注入。
    /// 命中规则：`apply_change_event` 在 USN 增量进库前用前缀匹配丢弃落入排除目录的新条目，
    /// 防止设置中"排除 C:\Windows"后 Windows Update 仍持续灌入新文件。
    /// 历史已入库的条目不会被回溯清理（用户应在改了排除目录后手动重建索引）。
    pub excluded_dirs: Vec<String>,
    /// 统一索引策略（文件 / 全文 / 压缩包共用）。运行时字段，不进 `index.bin`，
    /// 由 `<index>.policy.json` 边车加载/迁移。
    pub policy: findx2_policy::IndexPolicy,
    /// 编译后的策略；`None` 则回退到旧的 `excluded_dirs` 前缀行为。
    pub matcher: Option<Arc<findx2_policy::CompiledPolicy>>,
    /// v6 增量持久化的变更日志。`None` = 不记录（建库期 / v5 只读场景零开销）；
    /// `Some(vec)` = service 常驻期间记录每次变更，commit 时回放进分段文件后由调用方 drain。
    /// `ext_filter` / `deleted` 位图不进日志——v6 从 `entries.attrs` + 名字重建，二者是纯派生数据。
    pub mutation_log: Option<Vec<Mutation>>,
    /// 2.4.x 及更早的**多卷**库没有自父卷根：顶层目录 `parent_idx==0` 哨兵（0 同时是
    /// `dirs[0]` 的真实下标，无法区分），卷根是建库条目而不在 `dirs` 表；历史卷重建还会让
    /// `first_entry_idx` 扫描段与目录表错位——scope 无法从拓扑 / 段落可靠推导。
    /// [`IndexStore::rebuild_scoped_identity_maps`] 检测到这种库时置位本标志：身份表保持
    /// 加载器建好的 slot-0 全局表（与既有「compatibility imports 用 slot 0」约定一致），
    /// `entry_on_volume` / `dir_on_volume` 走 slot-0 直通并跳过依赖脏扫描段的所属卷校验，
    /// USN 增量解析复刻 2.4.x 全局表语义。运行时临时字段，**不持久化**，每次加载重判。
    pub legacy_global_scope: bool,
}

/// 策略复核的并行中间结果：只收「有变化的条目下标」，不含每条的判定细节，
/// 所以合并/落位几乎零成本（大库 1420 万条目实测只产出几万到几十万个 u32）。
#[derive(Default)]
struct PolicyScan {
    file_excluded: Vec<u32>,
    file_included: Vec<u32>,
    content_excluded: Vec<u32>,
    content_included: Vec<u32>,
    archive_excluded: Vec<u32>,
    archive_included: Vec<u32>,
}

impl PolicyScan {
    fn merge(mut self, mut other: Self) -> Self {
        self.file_excluded.append(&mut other.file_excluded);
        self.file_included.append(&mut other.file_included);
        self.content_excluded.append(&mut other.content_excluded);
        self.content_included.append(&mut other.content_included);
        self.archive_excluded.append(&mut other.archive_excluded);
        self.archive_included.append(&mut other.archive_included);
        self
    }

    fn sort_all(&mut self) {
        self.file_excluded.sort_unstable();
        self.file_included.sort_unstable();
        self.content_excluded.sort_unstable();
        self.content_included.sort_unstable();
        self.archive_excluded.sort_unstable();
        self.archive_included.sort_unstable();
    }
}

/// `apply_policy` 的每线程「目录前缀」缓存：同一个父目录下的连续条目只解析一次目录，
/// 命中时文件路径 = `prefix + '\' + name`，与 `entry_display_path` 输出一致。
struct PolicyPathCache {
    key: u32,
    hit: bool,
    valid: bool,
    prefix: String,
}

impl Default for PolicyPathCache {
    fn default() -> Self {
        Self {
            key: u32::MAX,
            hit: false,
            valid: false,
            prefix: String::new(),
        }
    }
}

/// 新策略里有、旧策略里没有的**有效**规则（规则集合是纯 OR，所以只有差集能改变判定）。
fn added_rules(
    old: &findx2_policy::IndexPolicy,
    new: &findx2_policy::IndexPolicy,
) -> Vec<findx2_policy::ExcludeRule> {
    let old_enabled: Vec<findx2_policy::ExcludeRule> =
        old.rules.iter().filter(|r| r.enabled).cloned().collect();
    new.rules
        .iter()
        .filter(|r| r.enabled && !old_enabled.contains(r))
        .cloned()
        .collect()
}

/// 旧策略里有、新策略里已经没有的有效规则。
fn removed_rules(
    old: &findx2_policy::IndexPolicy,
    new: &findx2_policy::IndexPolicy,
) -> Vec<findx2_policy::ExcludeRule> {
    let new_enabled: Vec<findx2_policy::ExcludeRule> =
        new.rules.iter().filter(|r| r.enabled).cloned().collect();
    old.rules
        .iter()
        .filter(|r| r.enabled && !new_enabled.contains(r))
        .cloned()
        .collect()
}

/// 目录层查表里表示「该目录取不到前缀快路径」的哨兵值（与 0..=7 的 3-bit 结论不冲突）。
const POLICY_DIR_SCOPE_UNKNOWN: u8 = 0xFF;

/// 「目录子树」型规则：文件路径 = 父目录前缀 `S` + `'\'` + 名字（名字里不含分隔符），
/// 而这类规则的 needle 一定**以分隔符收尾**，所以 needle 的出现位置不可能跨进名字 ——
/// 命中判定完全落在 `S` 上。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NeedleAnchor {
    /// 绝对 `DirPrefix`：`S` 必须以整条绝对前缀开头。
    AbsoluteStart,
    /// 全卷 `DirPrefix`（`\Windows` 这类）：`S` 从卷根起必须以 needle 开头。
    VolumeRootStart,
    /// glob `**\lit\**`：`S` 含 `\lit\` 即可（任意深度）。
    Anywhere,
}

/// 一条规则的「目录层 needle」：把「这条规则会不会命中某目录下的任意文件」变成
/// 一次纯字符串判定，从而可以在目录层（本机约 210 万）算一遍，
/// 让 1400 万条目按 `FileEntry.dir_idx`（dirs 下标）查表，彻底不再拼路径。
#[derive(Debug, Clone)]
struct DirNeedle {
    /// 小写、以 `'\'` 收尾的 needle。
    needle: String,
    /// needle 中间部分的最后一段（名字兜底用：名为 `node_modules` 的文件本身也算命中）。
    last_comp: String,
    anchor: NeedleAnchor,
    /// (file_index, content, archive)
    scopes: (bool, bool, bool),
}

impl DirNeedle {
    /// needle 是否命中这个「目录前缀 + 结尾分隔符」。
    #[inline]
    fn hits_dir_prefix(&self, s: &str) -> bool {
        match self.anchor {
            NeedleAnchor::AbsoluteStart => s.starts_with(self.needle.as_str()),
            NeedleAnchor::VolumeRootStart => {
                s.len() > 2 && s.as_bytes()[1] == b':' && s[2..].starts_with(self.needle.as_str())
            }
            NeedleAnchor::Anywhere => s.contains(self.needle.as_str()),
        }
    }

    /// 名字本身能否让规则命中（此时父目录前缀不含 needle，却仍然要排除）。
    ///
    /// 只有三种情况：`**\lit\**` 的 stem 形式 `**\lit`（名字是 `lit` 最后一段的后缀）、
    /// `DirPrefix` 的等号形式（文件路径恰好等于前缀）。两者的判据都是
    /// 「名字是 needle 最后一段的后缀」—— 这是超集，宁可多走一次精确判定。
    #[inline]
    fn name_may_hit(&self, name_lower: &[u8]) -> bool {
        let last = self.last_comp.as_bytes();
        !name_lower.is_empty()
            && name_lower.len() <= last.len()
            && last[last.len() - name_lower.len()..].eq_ignore_ascii_case(name_lower)
    }
}

/// glob needle 里不允许出现任何通配符/字符类，只允许纯字面量（分隔符允许）。
#[inline]
fn is_glob_metachar(c: char) -> bool {
    matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '!')
}

/// 把一组规则翻译成「目录层 needle」。返回 `None` 表示其中有规则**无法**只靠父目录前缀
/// 判定（`*`/`?`/字符类、按单卷限定的规则、正则等），此时调用方必须退回逐条目精确判定。
fn dir_needles(rules: &[findx2_policy::ExcludeRule]) -> Option<Vec<DirNeedle>> {
    let mut out = Vec::with_capacity(rules.len());
    for r in rules {
        if !r.enabled {
            continue;
        }
        let scopes = (
            r.scopes.file_index,
            r.scopes.content,
            r.scopes.archive,
        );
        let needle = match &r.pattern {
            findx2_policy::RulePattern::DirPrefix { base, path } => {
                let mut p = path.replace('/', "\\").to_ascii_lowercase();
                while p.ends_with('\\') && p.len() > 3 {
                    p.pop();
                }
                match base {
                    findx2_policy::Base::Absolute => {
                        if !p.contains('\\') || p.is_empty() {
                            return None;
                        }
                        DirNeedle {
                            needle: format!("{p}\\"),
                            last_comp: p
                                .rsplit('\\')
                                .find(|c| !c.is_empty())
                                .unwrap_or(p.as_str())
                                .to_string(),
                            anchor: NeedleAnchor::AbsoluteStart,
                            scopes,
                        }
                    }
                    findx2_policy::Base::AllVolumes => {
                        let rel = p.trim_start_matches('\\');
                        if rel.is_empty() || rel.contains(['*', '?', '[', ']']) {
                            return None;
                        }
                        DirNeedle {
                            needle: format!("\\{rel}\\"),
                            last_comp: rel
                                .rsplit('\\')
                                .find(|c| !c.is_empty())
                                .unwrap_or(rel)
                                .to_string(),
                            anchor: NeedleAnchor::VolumeRootStart,
                            scopes,
                        }
                    }
                    // 单卷限定：needle 本身不含卷信息，无法只靠目录前缀判定。
                    findx2_policy::Base::Volume(_) => return None,
                }
            }
            findx2_policy::RulePattern::Glob { base, pattern } => {
                if matches!(base, findx2_policy::Base::Volume(_)) {
                    return None;
                }
                let pat = pattern.replace('/', "\\").to_ascii_lowercase();
                let mid = pat
                    .strip_prefix("**\\")
                    .and_then(|s| s.strip_suffix("\\**"))?;
                // 中间段必须是纯字面量：出现任何通配符就只能逐条目判定。
                if mid.is_empty() || mid.contains(is_glob_metachar) {
                    return None;
                }
                let last_comp = mid
                    .rsplit('\\')
                    .find(|c| !c.is_empty())
                    .unwrap_or(mid)
                    .to_string();
                DirNeedle {
                    needle: format!("\\{mid}\\"),
                    last_comp,
                    anchor: NeedleAnchor::Anywhere,
                    scopes,
                }
            }
            findx2_policy::RulePattern::Regex { .. } => return None,
        };
        out.push(needle);
    }
    Some(out)
}

/// 一次策略应用对各索引产生变化的条目下标。
#[derive(Debug, Default, Clone)]
pub struct PolicyDelta {
    pub file_excluded: Vec<u32>,
    pub file_included: Vec<u32>,
    pub content_excluded: Vec<u32>,
    pub content_included: Vec<u32>,
    pub archive_excluded: Vec<u32>,
    pub archive_included: Vec<u32>,
}

impl PolicyDelta {
    pub fn is_empty(&self) -> bool {
        self.file_excluded.is_empty()
            && self.file_included.is_empty()
            && self.content_excluded.is_empty()
            && self.content_included.is_empty()
            && self.archive_excluded.is_empty()
            && self.archive_included.is_empty()
    }
}

/// v6 增量持久化的单条变更记录。
///
/// 设计约束：
/// - 只记录**定长段 + names 追加**所需的数据；`ext_filter`/`deleted` 不记（load 时重建）。
/// - 记录携带回放所需的全部字节（名字拷贝），commit 时无需再读内存 store。
/// - `FullResync` 是逃生舱：任何批量/非常规变更（overlay flush、排除目录墓碑）只记这一条，
///   commit 见到它就走全量分段重写（仍远少于 v5 的单文件全量 + 原子 rename 开销，且低频）。
#[derive(Debug, Clone)]
pub enum Mutation {
    /// Coalesced checkpoint: 24 bytes of size/allocated/mtime/ctime plus the 2-byte trust pad.
    /// The pad is written at entry offset 38, not appended onto the first 24 bytes.
    MetadataBatch(Vec<(u32, [u8; 26])>),
    /// `DataOrMeta` / 单条元数据 patch：只改 `entries[idx]` 的 size/allocated/mtime/ctime
    /// （24B 原地 pwrite）。
    Meta {
        idx: u32,
        size: u64,
        allocated: u64,
        mtime: u32,
        ctime: u32,
    },
    /// 整条 `entries[idx]` 原地替换（删除墓碑 / 复活 / 改名已存在条目）。
    PatchEntry { idx: u32, entry: FileEntry },
    /// 整条 `dirs[di]` 原地替换（目录改名）。
    PatchDir { di: u32, dir: DirEntry },
    /// 新文件：names 追加 + entries/frns 各追加一条。
    PushFile {
        entry: FileEntry,
        frn: u64,
        name: Vec<u8>,
    },
    /// 新目录：names 追加 + entries/frns/dirs/ranges 各追加一条。
    PushDir {
        entry: FileEntry,
        frn: u64,
        dir: DirEntry,
        name: Vec<u8>,
    },
    /// 已存在文件改名/移动：names 追加 + `entries[idx]` 原地替换。
    RepathFile {
        idx: u32,
        entry: FileEntry,
        name: Vec<u8>,
    },
    /// 已存在目录改名/移动：names 追加 + `entries[idx]` 与 `dirs[di]` 原地替换。
    RepathDir {
        idx: u32,
        di: u32,
        entry: FileEntry,
        dir: DirEntry,
        name: Vec<u8>,
    },
    /// 批量变更标记：commit 时放弃增量、走全量分段重写。
    FullResync,
}

/// 名字是否含「拼音可命中」字节（任何 UTF-8 字节 ≥ 0xE2，即码点 ≥ U+2000 量级）。
/// 是 ib-matcher 拼音表的保守超集：只多扫不漏扫。
#[inline]
pub fn name_has_pinyin_capable_byte(name: &[u8]) -> bool {
    name.iter().any(|&b| b >= 0xE2)
}

/// 名字特征字节（与 [`IndexStore::name_starts`] 一一对齐，每唯一名字 1 B）。
///
/// bit0：含非 ASCII 字节（≥ 0x80）—— 纯 ASCII needle 的大小写不敏感匹配可据此直接剪枝；
/// bit1：含拼音可命中字节（≥ 0xE2，与 [`name_has_pinyin_capable_byte`] / `cjk_names` 判定一致）；
/// 高 4 位：扩展名长度（最后一个 `.` 之后的字节数，0 = 无扩展名，>15 封顶为 15）。
pub const NAME_TRAIT_HAS_NON_ASCII: u8 = 1 << 0;
pub const NAME_TRAIT_HAS_PINYIN_CAPABLE: u8 = 1 << 1;
pub const NAME_TRAIT_EXT_LEN_SHIFT: u8 = 4;
pub const NAME_TRAIT_EXT_LEN_MASK: u8 = 0x0F;

/// 计算单个名字的特征字节（构建 / 加载 / 增量追加共用）。
#[inline]
pub fn name_trait_byte(name: &[u8]) -> u8 {
    let mut t = 0u8;
    if name.iter().any(|&b| b >= 0x80) {
        t |= NAME_TRAIT_HAS_NON_ASCII;
    }
    if name.iter().any(|&b| b >= 0xE2) {
        t |= NAME_TRAIT_HAS_PINYIN_CAPABLE;
    }
    let ext_len = match name.iter().rposition(|&b| b == b'.') {
        Some(dot) if dot + 1 < name.len() => (name.len() - dot - 1).min(15) as u8,
        _ => 0,
    };
    t |= ext_len << NAME_TRAIT_EXT_LEN_SHIFT;
    t
}

/// 从 `names_buf` 扫描出唯一名字起点表与对齐的特征字节表。
/// 布局约定：每个名字段以 NUL 结尾；末尾无 NUL 的残段也按一个名字收尾（容错）。
pub fn scan_name_tables(names: &[u8]) -> (Vec<u32>, Vec<u8>) {
    let mut starts: Vec<u32> = Vec::new();
    let mut traits: Vec<u8> = Vec::new();
    let n = names.len();
    let mut i = 0usize;
    while i < n {
        let rel = names[i..].iter().position(|&b| b == 0);
        let end = match rel {
            Some(r) => i + r,
            None => n,
        };
        starts.push(i as u32);
        traits.push(name_trait_byte(&names[i..end]));
        if rel.is_none() {
            break;
        }
        i = end + 1;
    }
    (starts, traits)
}

/// 把用户输入的目录路径规范化为「**小写 + 反斜杠 + 末尾不带 `\`**」的前缀串，
/// 以便在 USN 路径与已物化 dir_path 上做 `starts_with` 比较。
/// 空串、纯 `\` 与纯盘符都视为无效（避免误把整盘排除掉）。
pub fn normalize_excluded_dir(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('/') {
        let mut s = trimmed.to_ascii_lowercase();
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        return Some(s);
    }
    let mut s: String = trimmed
        .chars()
        .map(|c| if c == '/' { '\\' } else { c })
        .collect::<String>()
        .to_ascii_lowercase();
    while s.ends_with('\\') {
        s.pop();
    }
    if s.is_empty() {
        return None;
    }
    // 至少要有一段路径（盘符 + 子目录），否则 `c:` 这种会把整个 C 盘排掉。
    if s.len() <= 2 && s.chars().nth(1) == Some(':') {
        return None;
    }
    Some(s)
}

/// [`IndexStore::plan_compact`] 的保留集。只在压缩路径内部使用。
struct CompactPlan {
    keep_entries: Vec<u32>,
    dir_alive: Vec<bool>,
    /// old dir idx → new dir idx；被丢弃的目录为 `u32::MAX`。
    dir_map: Vec<u32>,
}

impl IndexStore {
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// 给主列留出约 3% 的增量余量。
    ///
    /// 快照加载时 `entries/frns/names_buf/...` 的容量恰好等于长度；之后 WAL 回放或
    /// USN 增量只要 push 几万条，Rust `Vec` 的 2 倍扩容就会让上亿字节的列直接翻倍
    /// （实测 17.4M 条目只追加 6 万条，entries/frns/names 常驻从 ~1.52GB 涨到 ~2.6GB）。
    /// 启动加载后一次性多留 3% 余量，避免「加一条就翻倍」。
    pub fn ensure_growth_headroom(&mut self) {
        fn pad<T: crate::spill::SpillElem>(v: &mut crate::spill::SpillVec<T>, min_extra: usize) {
            if v.is_empty() {
                return;
            }
            let extra = (v.len() / 32).max(min_extra.min(v.len()));
            let target = v.len().saturating_add(extra);
            if v.capacity() < target {
                let _ = v.try_reserve_exact(target - v.len());
            }
        }
        pad(&mut self.entries, 4096);
        pad(&mut self.frns, 4096);
        pad(&mut self.names_buf, 64 * 1024);
        pad(&mut self.name_starts, 4096);
        pad(&mut self.name_traits, 4096);
        pad(&mut self.dirs, 512);
        pad(&mut self.dir_path_ranges, 512);
        pad(&mut self.dir_paths_buf, 4096);
        if let crate::AllocCol::Mem(v) = &mut self.allocated {
            if v.is_empty() {
                return;
            }
            let target = v.len().saturating_add((v.len() / 32).max(4096.min(v.len())));
            if v.capacity() < target {
                let _ = v.try_reserve(target - v.len());
            }
        }
    }

    /// 回收明显超过「长度 + 约 3% 余量」的膨胀容量（例如 WAL 大规模回放触发过
    /// `Vec` 翻倍），把容量重建到紧凑值后仍保留增量余量；无膨胀时为 O(1) 空操作。
    ///
    /// 注意：已落到文件映射的列（`SpillVec` 映射态）不参与回收——它们不占进程私有工作集，
    /// 未触及的映射页也不会读入物理内存；整列重映射只会平白多一次 1GB 级拷贝。
    pub fn reclaim_excess_capacity(&mut self) {
        fn trim<T: crate::spill::SpillElem>(v: &mut crate::spill::SpillVec<T>, min_extra: usize) {
            if v.is_empty() || v.is_mapped() {
                return;
            }
            let slack = (v.len() / 32).max(min_extra.min(v.len()));
            let target = v.len().saturating_add(slack);
            // 仅当容量超过目标 4 倍余量（即膨胀 > 12%）才值得整列拷贝一次。
            if v.capacity() > target.saturating_add(slack.saturating_mul(3)) {
                let mut next = crate::spill::SpillVec::with_capacity(target);
                next.extend_from_slice(v.as_slice());
                *v = next;
            }
        }
        trim(&mut self.entries, 4096);
        trim(&mut self.frns, 4096);
        trim(&mut self.names_buf, 64 * 1024);
        trim(&mut self.name_starts, 4096);
        trim(&mut self.name_traits, 4096);
        trim(&mut self.dirs, 512);
        trim(&mut self.dir_path_ranges, 512);
        trim(&mut self.dir_paths_buf, 4096);
        if let crate::AllocCol::Mem(v) = &mut self.allocated {
            if v.is_empty() {
                return;
            }
            let slack = (v.len() / 32).max(4096.min(v.len()));
            let target = v.len().saturating_add(slack);
            if v.capacity() > target.saturating_add(slack.saturating_mul(3)) {
                let mut next = Vec::with_capacity(target);
                next.extend_from_slice(v);
                *v = next;
            }
        }
    }

    /// trigram 剪枝的名字变更登记：新条目 / 改名条目调用。
    /// 纯元数据更新（size/mtime）不需要 —— posting 与名字内容无关。
    #[inline]
    pub fn note_name_change(&mut self, idx: u32) {
        self.tri_pending.insert(idx);
        // cjk 位图同步：调用点在 entry 名字已更新之后，按当前名字重算。
        // 墓碑条目的残留位无害（扫描前有 is_deleted 过滤），不必清。
        // 优先读名字特征字节（O(log 唯一名字)），偏移不在名字表（极端损坏）时回退扫字节。
        let has_py = self
            .entries
            .get(idx as usize)
            .map(|e| match self.name_trait_at_offset(e.name_offset) {
                Some(t) => t & NAME_TRAIT_HAS_PINYIN_CAPABLE != 0,
                None => name_has_pinyin_capable_byte(self.name_bytes(e)),
            })
            .unwrap_or(false);
        if has_py {
            self.cjk_names.insert(idx);
        } else {
            self.cjk_names.remove(idx);
        }
    }

    /// 全量重建 cjk_names（加载 / 建库收尾调用一次；之后由 [`Self::note_name_change`] 增量维护）。
    pub fn rebuild_cjk_bitmap(&mut self) {
        // 先用名字特征字节生成「拼音可命中名字」的偏移位图（O(唯一名字)），
        // 条目遍只做 O(1) 位测试，不再对每条扫名字字节。
        let words = self.name_offset_bits_with_trait(NAME_TRAIT_HAS_PINYIN_CAPABLE);
        let chunks: Vec<Vec<u32>> = {
            let n = self.entries.len();
            let chunk = (n / rayon::current_num_threads().max(1)).max(1);
            let starts: Vec<usize> = (0..n).step_by(chunk).collect();
            let names_buf_len = self.names_buf.len();
            let entries = &self.entries;
            starts
                .into_par_iter()
                .map(|start| {
                    let end = (start + chunk).min(n);
                    let mut local = Vec::new();
                    for idx in start..end {
                        let e = &entries[idx];
                        if e.is_deleted() {
                            continue;
                        }
                        let o = e.name_offset as usize;
                        let hit = if o < names_buf_len {
                            let w = words.get(o >> 6).copied().unwrap_or(0);
                            (w >> (o & 63)) & 1 != 0
                        } else {
                            false
                        };
                        // 偏移不在名字表（撕裂读 / 损坏条目）时与 name_bytes 空串语义一致：不含拼音。
                        if hit {
                            local.push(idx as u32);
                        }
                    }
                    local
                })
                .collect()
        };
        let mut bm = RoaringBitmap::new();
        for c in chunks {
            bm.extend(c);
        }
        self.cjk_names = bm;
    }

    /// trigram 增量是否已超阈值，建议重建 `<index>.tri` 边车。
    pub fn tri_pending_overflow(&self) -> bool {
        let threshold = (self.entries.len() / 32).max(65_536);
        self.tri_pending.len() as usize > threshold
    }

    /// 开关 v6 变更记录。service 加载/转换完成后调 `set_track_mutations(true)`；
    /// 建库期保持关闭零开销。
    pub fn set_track_mutations(&mut self, on: bool) {
        if on {
            if self.mutation_log.is_none() {
                self.mutation_log = Some(Vec::new());
            }
        } else {
            self.mutation_log = None;
        }
    }

    /// 取出并清空已记录的变更（commit 时调用）。未开启记录时返回空 vec。
    pub fn take_mutations(&mut self) -> Vec<Mutation> {
        self.mutation_log
            .as_mut()
            .map(|v| std::mem::take(v))
            .unwrap_or_default()
    }

    /// 是否有未提交的变更。
    pub fn has_pending_mutations(&self) -> bool {
        self.mutation_log
            .as_ref()
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    }

    /// WAL 心跳用：未 drain、不清空，克隆 `[from..]` 段。
    pub fn clone_mutations_from(&self, from: usize) -> Vec<Mutation> {
        self.mutation_log
            .as_ref()
            .map(|v| v.get(from..).unwrap_or(&[]).to_vec())
            .unwrap_or_default()
    }

    /// WAL 心跳用：当前日志长度（内存值，与落盘 seq 无关）。
    pub fn pending_mutation_count(&self) -> usize {
        self.mutation_log.as_ref().map(|v| v.len()).unwrap_or(0)
    }

    fn log_mut(&mut self, m: Mutation) {
        if let Some(log) = self.mutation_log.as_mut() {
            // FullResync 已在列时，后续增量无需再记（全量覆盖一切）。
            if !matches!(log.last(), Some(Mutation::FullResync)) {
                log.push(m);
            }
        }
    }

    /// WAL recovery: apply one journaled mutation to a freshly loaded store.
    ///
    /// Mirrors the live application primitives field-for-field (including
    /// `deleted` bitmap sync, ext buckets, frn maps, trigram pending) but
    /// never logs: the caller replays with tracking off. Name-pool order is
    /// deterministic under sequential replay, so every append asserts the
    /// recorded offset instead of trusting it blindly.
    ///
    /// `FullResync` is rejected here: it cannot be replayed, and the
    /// orchestrator must stop and resume watchers from generation cursors.
    pub(crate) fn replay_mutation(&mut self, m: &Mutation) -> Result<(), String> {
        match m {
            Mutation::MetadataBatch(items) => {
                for (idx, b) in items {
                    let alloc = u64::from_le_bytes(b[8..16].try_into().map_err(|_| "wal replay: bad meta bytes".to_string())?);
                    let e = self.entries.get_mut(*idx as usize).ok_or_else(|| format!("wal replay: meta idx {idx} OOB"))?;
                    e.size = u64::from_le_bytes(b[..8].try_into().map_err(|_| "wal replay: bad meta bytes".to_string())?);
                    e.mtime = u32::from_le_bytes(b[16..20].try_into().map_err(|_| "wal replay: bad meta bytes".to_string())?);
                    e.ctime = u32::from_le_bytes(b[20..24].try_into().map_err(|_| "wal replay: bad meta bytes".to_string())?);
                    e._pad = u16::from_le_bytes(b[24..26].try_into().map_err(|_| "wal replay: bad meta bytes".to_string())?);
                    self.allocated.set(*idx as usize, alloc);
                }
                Ok(())
            }
            Mutation::Meta { idx, size, allocated, mtime, ctime } => {
                let e = self.entries.get_mut(*idx as usize).ok_or_else(|| format!("wal replay: meta idx {idx} OOB"))?;
                e.size = *size;
                e.mtime = *mtime;
                e.ctime = *ctime;
                e.set_metadata_unverified(false);
                self.allocated.set(*idx as usize, *allocated);
                Ok(())
            }
            Mutation::PatchEntry { idx, entry } => {
                if (*idx as usize) >= self.entries.len() {
                    return Err(format!("wal replay: patch idx {idx} OOB"));
                }
                // Rename-via-replace also moves the ext bucket (live parity).
                let old_eh = self.entries[*idx as usize].ext_hash_u8();
                let new_eh = entry.ext_hash_u8();
                if old_eh != new_eh {
                    self.ext_remove_idx(*idx, old_eh);
                    self.ext_insert_idx(*idx, new_eh);
                }
                self.entries[*idx as usize] = *entry;
                self.sync_deleted(*idx, entry.is_deleted());
                Ok(())
            }
            Mutation::PatchDir { di, dir } => {
                let d = self.dirs.get_mut(*di as usize).ok_or_else(|| format!("wal replay: patch di {di} OOB"))?;
                *d = dir.clone();
                Ok(())
            }
            Mutation::PushFile { entry, frn, name } => {
                let off = self.append_name(name, true);
                if off != entry.name_offset {
                    return Err(format!("wal replay: push order violated (off {off} != {})", entry.name_offset));
                }
                let new_idx = self.entries.len() as u32;
                self.entries.push(*entry);
                self.allocated.push(0);
                self.ext_insert_idx(new_idx, entry.ext_hash_u8());
                self.frns.push(*frn);
                let slot = self.volume_slot_of(self.volume_letter_u8_for_dir(entry.dir_idx).unwrap_or(0)).unwrap_or(0);
                self.frn_to_entry.insert_scoped(*frn, new_idx, slot);
                self.note_name_change(new_idx);
                Ok(())
            }
            Mutation::PushDir { entry, frn, dir, name } => {
                let off = self.append_name(name, true);
                if off != entry.name_offset || off != dir.name_offset {
                    return Err("wal replay: push-dir order violated".into());
                }
                let di = self.dirs.len() as u32;
                self.dirs.push(dir.clone());
                self.dir_path_ranges.push((0, 0));
                let slot = self.volume_slot_of(self.volume_letter_u8_for_dir(entry.dir_idx).unwrap_or(0)).unwrap_or(0);
                self.dir_index.insert_scoped(*frn, di, slot);
                let new_idx = self.entries.len() as u32;
                self.entries.push(*entry);
                self.allocated.push(0);
                self.ext_insert_idx(new_idx, entry.ext_hash_u8());
                self.frns.push(*frn);
                self.frn_to_entry.insert_scoped(*frn, new_idx, slot);
                self.note_name_change(new_idx);
                Ok(())
            }
            Mutation::RepathFile { idx, entry, name } => {
                if (*idx as usize) >= self.entries.len() {
                    return Err(format!("wal replay: repath idx {idx} OOB"));
                }
                let off = self.append_name(name, true);
                if off != entry.name_offset {
                    return Err("wal replay: repath order violated".into());
                }
                let old_eh = self.entries[*idx as usize].ext_hash_u8();
                self.ext_remove_idx(*idx, old_eh);
                self.ext_insert_idx(*idx, entry.ext_hash_u8());
                self.entries[*idx as usize] = *entry;
                self.sync_deleted(*idx, entry.is_deleted());
                self.note_name_change(*idx);
                Ok(())
            }
            Mutation::RepathDir { idx, di, entry, dir, name } => {
                if (*idx as usize) >= self.entries.len() || (*di as usize) >= self.dirs.len() {
                    return Err(format!("wal replay: repath dir {idx}/{di} OOB"));
                }
                let off = self.append_name(name, true);
                if off != entry.name_offset || off != dir.name_offset {
                    return Err("wal replay: repath-dir order violated".into());
                }
                let old_eh = self.entries[*idx as usize].ext_hash_u8();
                self.ext_remove_idx(*idx, old_eh);
                self.ext_insert_idx(*idx, entry.ext_hash_u8());
                self.entries[*idx as usize] = *entry;
                self.sync_deleted(*idx, entry.is_deleted());
                self.dirs[*di as usize] = dir.clone();
                self.note_name_change(*idx);
                Ok(())
            }
            Mutation::FullResync => Err("wal replay: FullResync is not replayable".into()),
        }
    }

    fn sync_deleted(&mut self, idx: u32, deleted: bool) {
        if deleted {
            self.deleted.insert(idx);
        } else {
            self.deleted.remove(idx);
        }
    }

    /// 标记"下次 commit 走全量分段重写"。批量路径（overlay flush、排除目录墓碑）用它，
    /// 避免产生百万条增量记录。
    pub fn mark_full_resync(&mut self) {
        if let Some(log) = self.mutation_log.as_mut() {
            log.clear();
            log.push(Mutation::FullResync);
        }
    }

    /// 批量变更包装：闭包内关闭记录，结束后记一条 `FullResync`。
    /// 用于 overlay flush 等"一次改几十万条"的场景。
    pub fn bulk_apply(&mut self, f: impl FnOnce(&mut IndexStore)) {
        let tracking = self.mutation_log.take();
        f(self);
        if tracking.is_some() {
            self.mutation_log = Some(vec![Mutation::FullResync]);
        }
    }

    pub fn name_bytes(&self, e: &FileEntry) -> &[u8] {
        let o = e.name_offset as usize;
        let n = e.n_len as usize;
        // v6 撕裂读防护：service 常驻写库时，另一个进程（CLI status / 安装器 Verify）可能
        // 读到「分段文件已应用新一批 pwrite、manifest 仍是旧代」的组合——改名是 names 追加 +
        // 原地替换条目记录，被替换条目的 name_offset 会指到按旧 manifest 截断之后的位置。
        // 越界按损坏条目降级为空名（实测 3/8.9M 量级，下次加载/提交自愈），
        // 不能让一次只读校验把整个进程炸掉。
        self.names_buf.get(o..o + n).unwrap_or(&[])
    }

    /// case-insensitive 名字匹配的栈缓冲：
    /// - 把 `name_bytes(e)` 拷到 `out` 并就地 ASCII lower，返回切片。
    /// - 短名走栈（无堆分配）；超长名兜底走 heap，全索引大约只有不到 0.1% 的文件名 > 256 B。
    ///
    /// 删除了原 `names_lower_buf` 字段：8.5M 文件 ≈ 14 B/名 ≈ 120 MB RAM，靠这个 inline 函数取代。
    #[inline]
    pub fn name_lower_into<'a>(&self, e: &FileEntry, out: &'a mut [u8; 256]) -> NameLowerCow<'a> {
        let o = e.name_offset as usize;
        // 撕裂读防护同 name_bytes：以实际可取的字节数为准（损坏条目退化为空/截断名）。
        let src = self.names_buf.get(o..o + e.n_len as usize).unwrap_or(&[]);
        let n = src.len();
        if n <= out.len() {
            for (dst, &b) in out[..n].iter_mut().zip(src.iter()) {
                *dst = b.to_ascii_lowercase();
            }
            NameLowerCow::Borrowed(&out[..n])
        } else {
            NameLowerCow::Owned(src.iter().map(|b| b.to_ascii_lowercase()).collect())
        }
    }

    pub fn name_str(&self, e: &FileEntry) -> crate::Result<&str> {
        Ok(std::str::from_utf8(self.name_bytes(e))?)
    }

    /// 按字节偏移查唯一名字 id（`name_starts` 升序二分）。
    #[inline]
    pub fn name_id_of_offset(&self, off: u32) -> Option<u32> {
        self.name_starts.binary_search(&off).ok().map(|i| i as u32)
    }

    /// 名字特征字节（找不到偏移时返回 `None`，调用方应回退直接扫字节）。
    #[inline]
    pub fn name_trait_at_offset(&self, off: u32) -> Option<u8> {
        let id = self.name_id_of_offset(off)? as usize;
        self.name_traits.get(id).copied()
    }

    /// 全量重建唯一名字表与特征字节表（加载 / 建库 / merge 收尾）。
    pub fn rebuild_name_tables(&mut self) {
        let (starts, traits) = scan_name_tables(&self.names_buf);
        self.name_starts = starts.into();
        self.name_traits = traits.into();
    }

    /// checkpoint 回滚：删掉起点 ≥ `names_len` 的名字表项（与 `names_buf.truncate` 配套）。
    fn truncate_name_tables(&mut self, names_len: usize) {
        let keep = self.name_starts.partition_point(|&o| (o as usize) < names_len);
        self.name_starts.truncate(keep);
        self.name_traits.truncate(keep);
    }

    /// 以特征字节构建「拼音可命中名字」的偏移位图，供 `cjk_names` 重建 / 单条更新复用。
    pub(crate) fn name_offset_bits_with_trait(&self, mask: u8) -> Vec<u64> {
        let mut words = vec![0u64; (self.names_buf.len() + 63) / 64];
        for (&off, &tr) in self.name_starts.iter().zip(self.name_traits.iter()) {
            if tr & mask == mask {
                let o = off as usize;
                if let Some(w) = words.get_mut(o >> 6) {
                    *w |= 1u64 << (o & 63);
                }
            }
        }
        words
    }

    /// 同步 push 一段文件名 / 目录名进 `names_buf`。
    /// 增量路径（USN）专用：不携带去重表，纯追加；`tail_null` 统一传 true，
    /// 与构建期 interner 的「所有名字 null 终止」布局保持一致。
    fn append_name(&mut self, bytes: &[u8], tail_null: bool) -> u32 {
        let off = self.names_buf.len() as u32;
        self.names_buf.extend_from_slice(bytes);
        if tail_null {
            self.names_buf.push(0);
        }
        // 名字表增量维护：只追加新段，旧名字的位图/特征不重算。
        self.name_starts.push(off);
        self.name_traits.push(name_trait_byte(bytes));
        off
    }

    /// 条目所在目录的完整前缀路径（小写、不含盘符）：优先已物化的 `dir_paths_buf`，否则沿 `dirs` 父链拼接。
    #[inline]
    pub fn dir_path_bytes(&self, e: &FileEntry) -> Cow<'_, [u8]> {
        self.resolve_dir_path_lower(e.dir_idx)
    }

    /// 按需解析目录路径（与物化进 `dir_paths_buf` 的字节语义一致）。
    pub(crate) fn resolve_dir_path_lower(&self, dir_idx: u32) -> Cow<'_, [u8]> {
        let d = dir_idx as usize;
        if self.dirs.get(d).is_some_and(|entry| entry.name_len == 0) { return Cow::Borrowed(&[]); }
        let root=self.dir_root_idx(dir_idx);
        if self.dirs.get(root as usize).is_some_and(|entry| entry.name_len==0 && entry.parent_idx!=root) { return Cow::Owned(self.build_dir_path_lower_owned(dir_idx)); }
        if d < self.dir_path_ranges.len() {
            let (o, len) = self.dir_path_ranges[d];
            if len > 0 {
                let o = o as usize;
                let end = o + len as usize;
                if let Some(s) = self.dir_paths_buf.get(o..end) {
                    if !s.is_empty() {
                        return Cow::Borrowed(s);
                    }
                }
            }
        }
        Cow::Owned(self.build_dir_path_lower_owned(dir_idx))
    }

    /// 目录前缀快路径（供 `apply_policy` 全表复核用）：返回「盘符/卷前缀 + 目录路径」且
    /// **不带结尾分隔符**，文件路径 = 前缀 + `'\\'` + 文件名，与 [`Self::entry_display_path`]
    /// 对普通文件的输出逐字节一致。
    ///
    /// 为什么需要它：`entry_display_path` 每条目都要做一次 `volume_for_dir_idx`（祖先链回溯到
    /// 根）再拼路径；全表 1400 万条里同目录文件往往连续，一次解析可复用成百上千次。
    /// 返回 `None` 表示该目录走不了快路（unix 卷、或卷归属需按条目区间兜底），调用方退回原路径。
    pub(crate) fn dir_prefix_for_policy(&self, dir_idx: u32) -> Option<String> {
        let vol = self.volume_for_dir_idx(dir_idx)?;
        if vol.is_unix() {
            return None;
        }
        let pbytes = self.resolve_dir_path_lower(dir_idx);
        let mut prefix = compose_volume_dir_path(vol, pbytes.as_ref());
        // 根目录会得到 `D:\`，去掉结尾分隔符统一成 `前缀 + '\' + 名字`。
        if prefix.ends_with('\\') {
            prefix.pop();
        }
        Some(prefix)
    }

    /// 目录层查表：给每个目录（dirs 下标）算出「这组规则是否命中其下任意文件」的三作用域位。
    ///
    /// 纯字符串判定，不调策略匹配器、不拼文件路径：210 万目录量级只需几十到几百毫秒，
    /// 换来 1400 万条目只需按 `FileEntry.dir_idx` 查一次表（见 [`DirNeedle`] 的正确性论证）。
    fn policy_dir_needle_bits(&self, needles: &[DirNeedle]) -> Vec<u8> {
        let n = self.dirs.len();
        if needles.is_empty() {
            return vec![0u8; n];
        }
        (0..n)
            .into_par_iter()
            .map(|d| match self.dir_prefix_for_policy(d as u32) {
                Some(mut s) => {
                    s.push('\\');
                    // 全卷 DirPrefix 的 needle 按「卷根之后」对齐判定，只对 `X:\` 形式的卷成立；
                    // UNC / 挂载点等非盘符卷下无法安全对齐，一律标 UNKNOWN 退回逐条目。
                    let drive_root = s.len() >= 3 && s.as_bytes()[1] == b':';
                    if !drive_root
                        && needles
                            .iter()
                            .any(|nd| nd.anchor == NeedleAnchor::VolumeRootStart)
                    {
                        return POLICY_DIR_SCOPE_UNKNOWN;
                    }
                    let mut bits = 0u8;
                    for nd in needles {
                        if nd.hits_dir_prefix(&s) {
                            bits |= (nd.scopes.0 as u8)
                                | ((nd.scopes.1 as u8) << 1)
                                | ((nd.scopes.2 as u8) << 2);
                        }
                    }
                    bits
                }
                None => POLICY_DIR_SCOPE_UNKNOWN,
            })
            .collect()
    }

    /// 沿 `parent_idx` 自底向上拼 `\a\b`（小写），不含盘符；与旧版物化逻辑一致。
    fn build_dir_path_lower_owned(&self, dir_idx: u32) -> Vec<u8> {
        let mut cur = dir_idx as usize;
        if cur >= self.dirs.len() {
            return Vec::new();
        }
        let mut parts: Vec<String> = Vec::new();
        let mut safety = self.dirs.len().saturating_add(1);
        while safety > 0 {
            safety -= 1;
            let d = &self.dirs[cur];
            if d.name_len == 0 { break; } // Empty native root is not a child of an earlier detached metadata record.
            let end = d.name_offset as usize + d.name_len as usize;
            let name_bs = self
                .names_buf
                .get(d.name_offset as usize..end)
                .unwrap_or(&[]);
            let name_lc = String::from_utf8_lossy(name_bs).to_ascii_lowercase();
            parts.push(name_lc);
            if d.parent_idx == 0 || d.parent_idx as usize == cur {
                break;
            }
            cur = d.parent_idx as usize;
            if cur >= self.dirs.len() {
                break;
            }
        }
        parts.reverse();
        let mut out = Vec::new();
        for (i, seg) in parts.iter().enumerate() {
            if i == 0 {
                if !seg.is_empty() {
                    out.push(b'\\');
                    out.extend_from_slice(seg.as_bytes());
                }
            } else {
                out.push(b'\\');
                out.extend_from_slice(seg.as_bytes());
            }
        }
        out
    }

    /// 沿 `parent_idx` 自底向上拼目录路径（**保留原始大小写**），不含盘符。
    /// Unix 平台使用此方法构建显示路径，确保 Path::new(path).exists() 在大小写敏感的文件系统上返回 true。
    fn build_dir_path_original_case(&self, dir_idx: u32) -> Vec<u8> {
        let mut cur = dir_idx as usize;
        if cur >= self.dirs.len() {
            return Vec::new();
        }
        let mut parts: Vec<Vec<u8>> = Vec::new();
        let mut safety = self.dirs.len().saturating_add(1);
        while safety > 0 {
            safety -= 1;
            let d = &self.dirs[cur];
            if d.name_len == 0 { break; } // Empty native root is not a child of an earlier detached metadata record.
            let end = d.name_offset as usize + d.name_len as usize;
            let name_bs = self
                .names_buf
                .get(d.name_offset as usize..end)
                .unwrap_or(&[]);
            parts.push(name_bs.to_vec());
            if d.parent_idx == 0 || d.parent_idx as usize == cur {
                break;
            }
            cur = d.parent_idx as usize;
            if cur >= self.dirs.len() {
                break;
            }
        }
        parts.reverse();
        let mut out = Vec::new();
        for (i, seg) in parts.iter().enumerate() {
            if i == 0 {
                if !seg.is_empty() {
                    out.push(b'/'); // Unix 使用 /
                    out.extend_from_slice(seg);
                }
            } else {
                out.push(b'/');
                out.extend_from_slice(seg);
            }
        }
        out
    }

    /// 从目录拓扑物化 `dir_paths_buf`（旧版索引迁移、或需反复路径过滤时可调用；日常与 Everything 一致可不物化）
    pub fn rebuild_dir_paths(&mut self) {
        self.dir_paths_buf.clear();
        self.dir_path_ranges = vec![(0, 0); self.dirs.len()].into();
        if self.dirs.is_empty() {
            return;
        }
        let mut tmp: Vec<String> = vec![String::new(); self.dirs.len()];
        for i in 0..self.dirs.len() {
            let d = &self.dirs[i];
            let name_bs = self
                .names_buf
                .get(d.name_offset as usize..d.name_offset as usize + d.name_len as usize)
                .unwrap_or(&[]);
            let name_lc = String::from_utf8_lossy(name_bs).to_ascii_lowercase();
            let path_str = if d.parent_idx == 0 || d.parent_idx as usize == i {
                if name_lc.is_empty() {
                    String::new()
                } else {
                    format!("\\{}", name_lc)
                }
            } else {
                let parent = d.parent_idx as usize;
                if parent < tmp.len() {
                    let p = &tmp[parent];
                    if p.is_empty() {
                        format!("\\{}", name_lc)
                    } else {
                        format!("{}\\{}", p, name_lc)
                    }
                } else {
                    format!("\\{}", name_lc)
                }
            };
            tmp[i] = path_str;
            let off = self.dir_paths_buf.len() as u32;
            self.dir_paths_buf.extend_from_slice(tmp[i].as_bytes());
            let len = (self.dir_paths_buf.len() as u32).saturating_sub(off);
            self.dir_path_ranges[i] = (off, len);
        }
    }

    /// 增量删除（USN `FILE_DELETE`）：墓碑 + 属性位
    pub fn delete_entry(&mut self, idx: u32) {
        self.deleted.insert(idx);
        if let Some(e) = self.entries.get_mut(idx as usize) {
            e.attrs |= FileEntry::ATTR_DELETED;
            // 真实删除后不再归“策略排除”管，避免规则放行时复活已删除文件。
            e.attrs &= !FileEntry::ATTR_POLICY_EXCLUDED;
            let entry = *e;
            self.log_mut(Mutation::PatchEntry { idx, entry });
        }
    }

    /// 按用户配置的排除目录前缀，把所有命中的 entries 打成「已删除」（不真实压缩）。
    ///
    /// 工程取舍：物理删除 entries 会牵动 frns / ext_filter / dir_index / dir_path_ranges 全套下标，
    /// 重建成本高且容易破坏其它子系统的不变量；而 `delete_entry` 走 `deleted` Roaring 位图 + ATTR_DELETED，
    /// 搜索热路径的 `fused_scan` 已天然过滤这些条目。
    /// 索引体积没省（user 想节省体积时还是走「重建索引」按钮 + sidecar 把目录直接挡在 USN 增量层），
    /// 但搜索结果不会再返回排除目录里的文件——满足用户预期。
    ///
    /// 返回被打标的条目数。
    pub fn mark_excluded_entries(&mut self, excluded: &[String]) -> usize {
        if excluded.is_empty() || self.entries.is_empty() {
            return 0;
        }
        let normalized: Vec<String> = excluded
            .iter()
            .filter_map(|s| normalize_excluded_dir(s))
            .collect();
        if normalized.is_empty() {
            return 0;
        }
        let mut marked: u32 = 0;
        for idx in 0..self.entries.len() {
            if self.entries[idx].is_deleted() {
                continue;
            }
            let vol = self.volume_for_entry(idx);
            let full = self.entry_full_path_lower(idx);
            let sep = vol.map(|v| v.path_sep_byte()).unwrap_or(b'\\');
            for ex in &normalized {
                if paths_excluded(&full, ex, sep) {
                    self.policy_excluded.insert(idx as u32);
                    self.entries[idx].attrs |=
                        FileEntry::ATTR_POLICY_EXCLUDED;
                    marked += 1;
                    break;
                }
            }
        }
        // v6：批量墓碑不逐条记日志，下次 commit 全量重写分段文件。
        if marked > 0 {
            self.mark_full_resync();
        }
        marked as usize
    }

    /// 按统一策略的某个作用域，把命中条目打成“策略墓碑”。
    ///
    /// 首建实测：4.7M 条 × 16 条规则串行跑 82 s（占首建 135 s 的 61%）。匹配只读，改为
    /// rayon 并行求命中集（索引序保持稳定），再串行落位图/属性，语义与串行逐条一致。
    pub fn mark_excluded_entries_for_scope(&mut self, scope: findx2_policy::Scope) -> usize {
        let Some(matcher) = self.matcher.clone() else {
            return 0;
        };
        let hits: Vec<u32> = (0..self.entries.len())
            .into_par_iter()
            .filter_map(|idx| {
                let e = &self.entries[idx];
                if e.is_deleted() {
                    return None;
                }
                let is_dir = e.is_dir_entry();
                let Ok(path) = self.entry_display_path(idx) else {
                    return None;
                };
                if matcher.is_excluded_with_kind(&path, is_dir, scope) {
                    Some(idx as u32)
                } else {
                    None
                }
            })
            .collect();
        let mut marked = 0usize;
        for idx in hits {
            self.policy_excluded.insert(idx);
            self.entries[idx as usize].attrs |= FileEntry::ATTR_POLICY_EXCLUDED;
            marked += 1;
        }
        if marked > 0 {
            self.mark_full_resync();
        }
        marked
    }

    /// 只复活由排除规则造成的墓碑；真实删除的条目保持墓碑。
    pub fn revive_policy_entry(&mut self, idx: u32) -> bool {
        let Some(e) = self.entries.get_mut(idx as usize) else {
            return false;
        };
        if e.attrs & FileEntry::ATTR_POLICY_EXCLUDED == 0 {
            return false;
        }
        e.attrs &= !FileEntry::ATTR_POLICY_EXCLUDED;
        self.policy_excluded.remove(idx);
        true
    }

    /// 只编译给定规则子集（用于「改动规则差集」的增量判定），不扫 `.gitignore` 候选。
    fn compile_rules_subset(
        &self,
        rules: Vec<findx2_policy::ExcludeRule>,
    ) -> std::result::Result<findx2_policy::CompiledPolicy, String> {
        let roots: Vec<String> = self
            .volumes
            .iter()
            .map(|v| v.root_prefix.clone())
            .collect();
        let policy = findx2_policy::IndexPolicy {
            rules,
            ..self.policy.clone()
        };
        let gitignore = findx2_policy::GitIgnoreSet::discover(&policy.gitignore, Vec::new());
        findx2_policy::CompiledPolicy::compile(&policy, &roots, gitignore)
    }

    /// 编译当前策略。`.gitignore` 候选从现有 `.gitignore` 条目发现。
    pub fn compile_policy(&self) -> std::result::Result<findx2_policy::CompiledPolicy, String> {
        let roots: Vec<String> = self
            .volumes
            .iter()
            .map(|v| v.root_prefix.clone())
            .collect();
        let candidates: Vec<String> = (0..self.entries.len())
            .into_par_iter()
            .filter_map(|idx| {
                let e = &self.entries[idx];
                if e.is_deleted() || e.is_dir_entry() {
                    return None;
                }
                let name = self.name_str(e).ok()?;
                if name.eq_ignore_ascii_case(".gitignore") {
                    self.entry_display_path(idx).ok()
                } else {
                    None
                }
            })
            .collect();
        let gitignore = findx2_policy::GitIgnoreSet::discover(&self.policy.gitignore, candidates);
        findx2_policy::CompiledPolicy::compile(&self.policy, &roots, gitignore)
    }

    /// 替换策略并编译；编译失败保持旧策略。
    pub fn set_policy(
        &mut self,
        policy: findx2_policy::IndexPolicy,
    ) -> std::result::Result<(), String> {
        let old_policy = self.policy.clone();
        let old_matcher = self.matcher.clone();
        // 策略完全没变（启动重复套用同一份策略、或只改了不影响判定的字段）：判定函数与旧的一致，
        // 任何条目的三作用域结论都不可能变，直接返回空 delta，不必扫全表（1425 万条约 36s）。
        if old_policy == policy {
            return Ok(());
        }
        self.policy = policy;
        match self.compile_policy() {
            Ok(m) => {
                self.matcher = Some(Arc::new(m));
                Ok(())
            }
            Err(e) => {
                self.policy = old_policy;
                self.matcher = old_matcher;
                Err(e)
            }
        }
    }

    /// 应用新策略并对现有条目做增量增删，返回各派生索引需要处理的条目下标。
    pub fn apply_policy(
        &mut self,
        policy: findx2_policy::IndexPolicy,
    ) -> std::result::Result<PolicyDelta, String> {
        let old_policy = self.policy.clone();
        let old_matcher = self.matcher.clone();
        // 策略完全没变（启动重复套用同一份策略、或只改了不影响判定的字段）：判定函数与旧的一致，
        // 任何条目的三作用域结论都不可能变，直接返回空 delta，不必扫全表（1425 万条约 36s）。
        if old_policy == policy {
            return Ok(PolicyDelta::default());
        }
        self.policy = policy;
        let new_matcher = match self.compile_policy() {
            Ok(m) => Arc::new(m),
            Err(e) => {
                self.policy = old_policy;
                return Err(e);
            }
        };
        let mut delta = PolicyDelta::default();
        // 判定函数是「规则集合的纯 OR」：old = U ∪ R（R=被删规则），new = U ∪ A（A=新增规则）。
        // 于是只要 A 与 R 在某个条目上的结论一致，U 怎么算都消掉，三种作用域都不可能有 delta ——
        // 可以只拿 A/R 这两个小 matcher 判一次就跳过全量 22–44 条规则的匹配。
        let added_rules = added_rules(&old_policy, &self.policy);
        let removed_rules = removed_rules(&old_policy, &self.policy);
        // 差集为空（例如只改了 revision / note，或规则顺序变化）⇒ 判定函数没变，结论不可能变。
        if added_rules.is_empty() && removed_rules.is_empty() {
            return Ok(PolicyDelta::default());
        }
        // 差集规则少时编两个小匹配器，逐条目先比对它们（命中相同即整条跳过）；
        // 差集很大时不编，省得在兜底路径上多付两次全规则匹配。
        let delta_matchers: Option<(
            Arc<findx2_policy::CompiledPolicy>,
            Arc<findx2_policy::CompiledPolicy>,
        )> = if added_rules.len() + removed_rules.len() <= 6 {
            match (
                self.compile_rules_subset(added_rules.clone()),
                self.compile_rules_subset(removed_rules.clone()),
            ) {
                (Ok(a), Ok(r)) => Some((Arc::new(a), Arc::new(r))),
                _ => None,
            }
        } else {
            None
        };
        // 目录层预判：把差集规则翻译成「目录 needle」（纯字面量判定），给每个目录算出
        // 「新增规则」与「删除规则」在该目录子树下的三作用域结论各一个 3-bit 字节。
        // 文件条目直接按 dir_idx（dirs 下标）查表比对：字节相同即判定相同 ⇒ 无 delta，
        // 连路径拼接都省掉。相对上一版（只支持绝对 DirPrefix）这里覆盖了生产策略里
        // 最常见的 `**\node_modules\**`、`**\AppData\Local\**` 这类 glob 规则。
        // 名字本身能让规则命中的情况（如名为 node_modules 的文件、路径恰好等于
        // DirPrefix 的文件）由 DirNeedle::name_may_hit 兜底回退到逐条目精确判定。
        let dir_needle_tables: Option<((Vec<u8>, Vec<DirNeedle>), (Vec<u8>, Vec<DirNeedle>))> =
            match (dir_needles(&added_rules), dir_needles(&removed_rules)) {
                (Some(add_nd), Some(rem_nd)) => {
                    let add_bits = self.policy_dir_needle_bits(&add_nd);
                    let rem_bits = self.policy_dir_needle_bits(&rem_nd);
                    Some(((add_bits, add_nd), (rem_bits, rem_nd)))
                }
                _ => None,
            };
        // 全表复核要逐条解析路径（实测 1420 万条目 ≈ 60–80s 单线程），是「改排除策略
        // 后首启 2–3 分钟不可用」的主因。这里只并行化**判定**，落位仍顺序做：
        // 判定是只读 + 纯 CPU，落位要改 attrs / policy_excluded（不能并行）。
        let scan = (0..self.entries.len())
            .into_par_iter()
            .fold(
                || (PolicyScan::default(), PolicyPathCache::default()),
                |(mut acc, mut cache), idx| {
                let e = &self.entries[idx];
                let is_dir = e.is_dir_entry();
                let was_deleted = e.is_deleted();
                let was_policy = e.attrs & FileEntry::ATTR_POLICY_EXCLUDED != 0;
                // 目录层查表：前缀型差集规则下，文件条目「是否命中差集规则」只由父目录前缀决定，
                // 直接比 3-bit 字节，相同即跳过（连同路径拼接一起省掉）。名字本身可能命中的
                // 少数情况（名为 node_modules 的文件等）不下结论，留给下面的精确判定。
                if !is_dir {
                    if let Some(((add_bits, add_nd), (rem_bits, rem_nd))) =
                        dir_needle_tables.as_ref()
                    {
                        let d = e.dir_idx as usize;
                        if let (Some(a), Some(r)) = (add_bits.get(d), rem_bits.get(d)) {
                            if *a != POLICY_DIR_SCOPE_UNKNOWN && a == r {
                                let name = self.name_bytes(e);
                                let risky = add_nd
                                    .iter()
                                    .chain(rem_nd.iter())
                                    .any(|nd| nd.name_may_hit(name));
                                if !risky {
                                    return (acc, cache);
                                }
                            }
                        }
                    }
                }
                // 同目录的普通文件共用一次目录解析（卷归属 + 目录路径），
                // 避免 1400 万次祖先链回溯 —— 这是本函数剩余耗时的主项。
                if !is_dir && (cache.key != e.dir_idx || !cache.hit) {
                    cache.key = e.dir_idx;
                    cache.hit = true;
                    match self.dir_prefix_for_policy(e.dir_idx) {
                        Some(p) => {
                            cache.prefix = p;
                            cache.valid = true;
                        }
                        None => cache.valid = false,
                    }
                }
                let path = if !is_dir && cache.hit && cache.valid {
                    match self.name_str(e) {
                        Ok(name) => {
                            let mut s = String::with_capacity(cache.prefix.len() + name.len() + 1);
                            s.push_str(&cache.prefix);
                            s.push('\\');
                            s.push_str(name);
                            s
                        }
                        Err(_) => return (acc, cache),
                    }
                } else {
                    let Ok(p) = self.entry_display_path(idx) else {
                        return (acc, cache);
                    };
                    p
                };
                let path = path.as_str();
                // 新增规则与删除规则在这个路径上判定相同 ⇒ 未改动的那批规则怎么判都会相消，
                // 任何作用域都不产生 delta，直接跳过（等价于全表复核结果）。
                if let Some((add_m, rem_m)) = delta_matchers.as_ref() {
                    if add_m.excluded_scopes(path, is_dir) == rem_m.excluded_scopes(path, is_dir) {
                        return (acc, cache);
                    }
                }
                let (old_f, old_c, old_a) = old_matcher
                    .as_ref()
                    .map(|m| m.excluded_scopes(path, is_dir))
                    .unwrap_or((false, false, false));
                let (new_f, new_c, new_a) = new_matcher.excluded_scopes(path, is_dir);
                // 文件索引排除意味着全文/压缩包也不应保留。
                if !is_dir {
                    let old_content = old_f || old_c;
                    let new_content = new_f || new_c;
                    let old_archive = old_f || old_a;
                    let new_archive = new_f || new_a;
                    if old_content != new_content {
                        if new_content {
                            acc.content_excluded.push(idx as u32);
                        } else {
                            acc.content_included.push(idx as u32);
                        }
                    }
                    if old_archive != new_archive {
                        if new_archive {
                            acc.archive_excluded.push(idx as u32);
                        } else {
                            acc.archive_included.push(idx as u32);
                        }
                    }
                }

                if !was_deleted && !was_policy && new_f {
                    acc.file_excluded.push(idx as u32);
                } else if was_policy && !new_f {
                    acc.file_included.push(idx as u32);
                }
                (acc, cache)
                },
            )
            .map(|(acc, _cache)| acc)
            .reduce(PolicyScan::default, PolicyScan::merge);
        let mut scan = scan;
        // 并行 fold 的合并顺序不定；恢复成下标升序，保持与旧实现一致的确定性。
        scan.sort_all();

        for idx in scan.file_excluded {
            self.policy_excluded.insert(idx);
            self.entries[idx as usize].attrs |= FileEntry::ATTR_POLICY_EXCLUDED;
            delta.file_excluded.push(idx);
        }
        for idx in scan.file_included {
            if self.revive_policy_entry(idx) {
                delta.file_included.push(idx);
            }
        }
        delta.content_excluded = scan.content_excluded;
        delta.content_included = scan.content_included;
        delta.archive_excluded = scan.archive_excluded;
        delta.archive_included = scan.archive_included;
        self.matcher = Some(new_matcher);
        if !delta.file_excluded.is_empty() || !delta.file_included.is_empty() {
            self.mark_full_resync();
        }
        Ok(delta)
    }

    /// 增量追加文件条目（假定父目录已在 `dirs` / `dir_index` 中）
    pub fn append_file_entry(&mut self, raw: &RawEntry) -> u32 {
        self.append_file_entry_at(raw, None)
    }
    fn append_file_entry_at(&mut self, raw: &RawEntry, parent: Option<u32>) -> u32 {
        debug_assert!(!raw.is_dir);
        let di = self.dirs.len() as u32;
        let name_off = self.append_name(raw.name.as_bytes(), true);
        let dir_idx = parent.unwrap_or_else(|| *self.dir_index.get(&raw.parent_id).unwrap_or(&0));
        let eh = hash_ext8(&raw.name);
        let mut attrs = FileEntry::pack_attrs_from_windows_file(raw.attrs);
        if raw.attrs & 0x400 != 0 {
            attrs |= FileEntry::ATTR_REPARSE;
        }
        attrs |= (eh as u32) << 8;
        let new_idx = self.entries.len() as u32;
        let entry = FileEntry {
            size: raw.size,
            mtime: filetime_to_unix_secs(raw.mtime),
            ctime: filetime_to_unix_secs(raw.ctime),
            name_offset: name_off,
            dir_idx,
            attrs,
            n_len: raw.name.len() as u16,
            _pad: 0,
        };
        self.entries.push(entry);
        self.allocated.push(0);
        let h = eh as usize;
        self.ext_filter[h]
            .get_or_insert_with(RoaringBitmap::new)
            .insert(new_idx);
        self.frns.push(raw.file_id);
        let slot = self.volume_slot_of(self.volume_letter_u8_for_dir(dir_idx).unwrap_or(0)).unwrap_or(0);
        self.frn_to_entry.insert_scoped(raw.file_id, new_idx, slot);
        self.note_name_change(new_idx);
        self.log_mut(Mutation::PushFile {
            entry,
            frn: raw.file_id,
            name: raw.name.as_bytes().to_vec(),
        });
        new_idx
    }

    /// 墓碑数 / 条目数，用于决定是否建议全量重建或后台压缩
    pub fn tombstone_ratio(&self) -> f64 {
        let n = self.entries.len();
        if n == 0 {
            0.0
        } else {
            self.deleted.len() as f64 / n as f64
        }
    }

    /// 墓碑比是否已超过建议压缩的健康度阈值。
    ///
    /// 墓碑是 USN 删除 / 排除目录 / 卷重建留下的「只标记不删除」条目；它们占满
    /// `entries`（32 B/条）以及与之对齐的 `frns`（8 B/条），并且搜索热路径要逐条
    /// 判 `is_deleted()`。超过 15% 就是纯负担（v6 快照本来就会丢掉墓碑）；
    /// 超过 50% 已经该压缩了。
    ///
    /// 小库不报警：几百条的墓碑不值得为它跑一次全量压缩。
    pub fn should_compact(&self) -> bool {
        const MIN_ENTRIES: usize = 100_000;
        const RATIO: f64 = 0.15;
        self.entries.len() >= MIN_ENTRIES && self.tombstone_ratio() > RATIO
    }

    /// 压缩后应保留的条目数，口径与 [`Self::compact_tombstones`] 相同。
    ///
    /// 不只是 `entry_count - deleted.len()`：父目录本身已是墓碑时，挂在下面、
    /// 尚未单独打标的条目也会被连带丢弃（否则 `dir_idx` 会指向已消失的目录）。
    /// 启动 / CLI 的灾难守卫必须用这个数，而不是「总数 − 墓碑数」，否则这种
    /// 正常连带删除会被误判成整库损坏并拒绝启动。
    ///
    /// 没有任何墓碑、或位图与 `ATTR_DELETED` 对不上以至于压缩会空操作时，返回当前条目数。
    pub fn compact_survivor_count(&self) -> usize {
        match self.plan_compact() {
            Some(plan) => plan.keep_entries.len(),
            None => self.entries.len(),
        }
    }

    /// 压缩保留计划。`None` = 这次是空操作（调用方应保持索引原样）。
    fn plan_compact(&self) -> Option<CompactPlan> {
        if self.deleted.is_empty() {
            return None;
        }
        let n_old = self.entries.len();

        // —— 1. 条目保留判据 ——
        // 不用 `deleted` 位图单独判断：`is_deleted()` 同时覆盖 ATTR_DELETED 位，
        // 与搜索热路径 `fused_scan` 的过滤口径保持一致，避免「压缩后反而多出条目」。
        let mut keep_entries: Vec<u32> =
            Vec::with_capacity(n_old.saturating_sub(self.deleted.len() as usize));
        for (i, e) in self.entries.iter().enumerate() {
            if e.is_deleted() {
                continue;
            }
            keep_entries.push(i as u32);
        }
        if keep_entries.len() == n_old {
            return None; // 位图非空但没有任何条目真的带删除标记，无需动
        }

        // —— 2. 目录保留判据：目录自身不是墓碑，且父链能一路走到根 ——
        let (dir_alive, dir_map) = self.directory_retention();

        // —— 3. 条目二次过滤：父目录已被丢弃的条目也丢掉 ——
        // 目录区一般远小于条目区，这一步实际很少命中；
        // 但做了才能保证 `dir_idx` 永远指向存活目录。
        let keep_entries: Vec<u32> = keep_entries
            .into_iter()
            .filter(|&i| {
                let d = self.entries[i as usize].dir_idx as usize;
                d == 0 || (d < dir_map.len() && dir_map[d] != u32::MAX)
            })
            .collect();
        if keep_entries.len() == n_old {
            return None;
        }
        Some(CompactPlan {
            keep_entries,
            dir_alive,
            dir_map,
        })
    }

    /// 哪些目录压缩后还在，以及 old dir idx → new dir idx（丢弃的为 `u32::MAX`）。
    ///
    /// 父目录被打掉的目录必须连带丢弃，否则 `dir_idx` 会指向一个已不存在的目录，
    /// 路径解析会退化成空串（比丢弃更糟：搜索结果路径丢失且难排查）。
    ///
    /// 旧实现每轮全表扫描 2.3M 目录并用二分查 `frn_to_entry`，父下标落在子之后时
    /// 要反复扫最多 64 轮；映射后备下每轮都是随机缺页，实压缩数分钟。这里改成
    /// 只查一次自身墓碑位，再用迭代记忆化沿父链求可达性（O(dirs + dirs·log entries)）。
    fn directory_retention(&self) -> (Vec<bool>, Vec<u32>) {
        let n = self.dirs.len();
        // `FrnIdxMap::get(&frn)` 为兼顾同 FRN 跨卷冲突，每次都要线性扫整个 overlay；
        // 2.3M 目录 × overlay 规模是分钟级。这里先把 overlay 按 FRN 聚合一次，
        // sorted 段仍走二分并跳过被 overlay 覆盖的卷槽，语义与 `get` 完全一致。
        let mut overlay_by_frn: FxHashMap<u64, Option<u32>> = FxHashMap::default();
        for (&(frn, _slot), &idx) in &self.frn_to_entry.overlay {
            let slot = overlay_by_frn.entry(frn).or_insert(Some(idx));
            if let Some(prev) = *slot {
                if prev != idx {
                    *slot = None;
                }
            }
        }
        let lookup = |frn: u64| -> Option<u32> {
            let mut found: Option<u32> = None;
            if let Some(v) = overlay_by_frn.get(&frn) {
                match *v {
                    None => return None,
                    Some(x) => found = Some(x),
                }
            }
            let sorted = &self.frn_to_entry.sorted;
            let i = sorted.partition_point(|s| s.frn < frn);
            let mut j = i;
            while j < sorted.len() && sorted[j].frn == frn {
                let s = &sorted[j];
                if self.frn_to_entry.overlay.contains_key(&(frn, s.volume_slot)) {
                    j += 1;
                    continue;
                }
                if let Some(prev) = found {
                    if prev != s.idx {
                        return None;
                    }
                } else {
                    found = Some(s.idx);
                }
                j += 1;
            }
            found
        };
        let mut self_ok = vec![false; n];
        for (i, d) in self.dirs.iter().enumerate() {
            self_ok[i] = match lookup(d.frn) {
                Some(ei) => self.entries.get(ei as usize).is_some_and(|e| !e.is_deleted()),
                None => {
                    // 历史 v2/v3 布局的目录没有条目，保持存活（原语义）。
                    // 例外：自父且有真名的目录是 2.4.x 首扫描期的下标巧合根
                    // （dirs[0] 的 parent_idx==0 恰等于自身下标，实测无条目）——
                    // 它没有卷归属，全卷摘除杀不掉，一路幸存让最终库
                    // roots=4≠volumes=3、usage 永远挂不上。视为可摘除。
                    !(d.parent_idx as usize == i && d.name_len != 0)
                }
            };
        }
        // state: 0 未访问，1 当前路径中，2 保留，3 丢弃。
        let mut state = vec![0u8; n];
        let mut path: Vec<usize> = Vec::new();
        for start in 0..n {
            if state[start] != 0 {
                continue;
            }
            path.clear();
            let mut cur = start;
            let alive = loop {
                match state[cur] {
                    2 => break true,
                    3 => break false,
                    1 => break false, // 父链成环且无自父根：环上全部丢弃
                    _ => {}
                }
                if !self_ok[cur] {
                    state[cur] = 3;
                    break false;
                }
                let d = &self.dirs[cur];
                let parent = d.parent_idx as usize;
                if parent >= n {
                    state[cur] = 3;
                    break false;
                }
                if d.parent_idx == 0 || parent == cur {
                    state[cur] = 2;
                    break true;
                }
                state[cur] = 1;
                path.push(cur);
                cur = parent;
            };
            if alive {
                for &p in &path {
                    state[p] = 2;
                }
            } else {
                for &p in &path {
                    if state[p] == 1 {
                        state[p] = 3;
                    }
                }
            }
        }
        let mut dir_map: Vec<u32> = vec![u32::MAX; n];
        let mut dir_alive: Vec<bool> = vec![false; n];
        let mut n_dirs_kept = 0u32;
        for i in 0..n {
            if state[i] == 2 {
                dir_alive[i] = true;
                dir_map[i] = n_dirs_kept;
                n_dirs_kept += 1;
            }
        }
        (dir_alive, dir_map)
    }

    /// 物理压缩：把墓碑条目从索引里真正删掉，并重建所有与之耦合的下标。
    ///
    /// ## 为什么要做
    ///
    /// 删除（USN `FILE_DELETE`、排除目录、卷重建）只调 `delete_entry` 打标记，
    /// 条目仍占 `entries` 的 32 B 与 `frns` 的 8 B。全卷重建会对整卷旧条目打墓碑，
    /// 于是条目数 **只增不减** —— 实测某库 3.09 亿条目里 98.75% 是墓碑，
    /// 17.7 GB 文件里约 16.5 GB 是废数据，加载要 80 s、内存下界 21.9 GB。
    ///
    /// `names_buf` 是**共享的**（名字 intern 后多条目录复用同一段字节），所以这里
    /// 不做逐字节日志式回收 —— 那需要给每个名字引用计数，收益不抵复杂度。
    /// 只释放「墓碑条目所独占的那部分」就已经把大头（entries + frns）拿回来了。
    ///
    /// ## 做法
    ///
    /// 「先算保留集、再整体重写」，而不是逐个 `remove`（后者是 O(n²) 且极易把
    /// 某个下标漏改）。一趟建立 `old→new` 映射，然后所有下标按同一张表搬运：
    ///
    /// | 下标 | 处理 |
    /// | --- | --- |
    /// | `entries` / `frns` | 按保留集重写；**条目区与 FRN 区一起缩** |
    /// | `dirs` | 墓碑目录连带移除（否则父链会指向已消失的目录） |
    /// | `entries[].dir_idx` | 查目录映射表重映射；**父目录被删的条目一并丢弃** |
    /// | `dirs[].parent_idx` | 同上 |
    /// | `dir_index` / `frn_to_entry` | 按新下标重建 |
    /// | `ext_filter` | 按新下标重建（每桶本来就要求有序，重建更稳） |
    /// | `dir_path_ranges` | 按目录映射表搬运（`dir_paths_buf` 保留原偏移，不重排） |
    /// | `volumes[].first_entry_idx` | 按条目映射表重定位；卷空了就摘掉 |
    /// | `deleted` | 清空（墓碑已物理消失） |
    /// | `tri_pending` / `cjk_names` | 按新下标重映射（trigram 边车靠上层重建） |
    ///
    /// `names_buf` 与 `dir_paths_buf` 原样保留 —— 偏移不变，所以所有
    /// `name_offset` / `name_len` 都不需要改。
    ///
    /// 返回**被移除的条目数**（墓碑，加上父目录已被丢弃的连带条目）；没有墓碑时返回 0 且不做任何分配。
    pub fn compact_tombstones(&mut self) -> usize {
        let n_old = self.entries.len();
        let Some(plan) = self.plan_compact() else {
            return 0;
        };
        // v6：压缩是整批发替换（下标全变），增量日志无法表达 → 记 FullResync，
        // 下次 commit 走全量分段重写。启动期 tracking 未开时此调用无影响。
        self.mark_full_resync();
        let CompactPlan {
            keep_entries,
            dir_alive,
            dir_map,
        } = plan;

        // 最终 old→new 映射。不在保留集里的下标保持 u32::MAX。
        let mut entry_map: Vec<u32> = vec![u32::MAX; n_old];
        for (new_i, &old_i) in keep_entries.iter().enumerate() {
            entry_map[old_i as usize] = new_i as u32;
        }

        // —— 4. 重写 entries / frns / allocated ——
        let n_new = keep_entries.len();
        let mut new_entries: Vec<FileEntry> = Vec::with_capacity(n_new);
        let mut new_frns: Vec<u64> = Vec::with_capacity(n_new);
        let mut new_allocated: Vec<u64> = if self.allocated.is_empty() {
            Vec::new()
        } else {
            Vec::with_capacity(n_new)
        };
        for &old_i in &keep_entries {
            let oi = old_i as usize;
            let mut e = self.entries[oi];
            if e.dir_idx != 0 {
                e.dir_idx = dir_map[e.dir_idx as usize];
            }
            new_entries.push(e);
            new_frns.push(self.frns.get(oi).copied().unwrap_or(0));
        }
        // allocated 列与 entries 按下标对齐，压缩重排必须同步搬运，否则压缩后
        // 物理占用会错位到别的文件（占用页/磁盘清理/大小排序全部算错）。
        if !self.allocated.is_empty() {
            for &old_i in &keep_entries {
                new_allocated.push(self.allocated.get(old_i as usize));
            }
        }

        // —— 5. 重写 dirs ——
        let n_dirs_kept = dir_alive.iter().filter(|&&alive| alive).count();
        let mut new_dirs: Vec<DirEntry> = Vec::with_capacity(n_dirs_kept);
        let mut new_dir_path_ranges: Vec<(u32, u32)> = Vec::with_capacity(n_dirs_kept);
        for (i, d) in self.dirs.iter().enumerate() {
            if !dir_alive[i] {
                continue;
            }
            let mut d = d.clone();
            if d.parent_idx != 0 {
                d.parent_idx = dir_map[d.parent_idx as usize];
            }
            new_dirs.push(d);
            // dir_paths_buf 原样保留，偏移不变，所以 range 直接搬（缺失则补 (0,0)）
            new_dir_path_ranges.push(self.dir_path_ranges.get(i).copied().unwrap_or((0, 0)));
        }

        // —— 6. 重建两个映射表 ——
        let mut dir_index: FrnIdxMap = FrnIdxMap::with_capacity(new_dirs.len());
        for (i, d) in new_dirs.iter().enumerate() {
            dir_index.push_unsorted(d.frn, i as u32);
        }
        dir_index.finalize_build();

        let mut frn_to_entry: FrnIdxMap = FrnIdxMap::with_capacity(new_frns.len());
        for (i, fr) in new_frns.iter().enumerate() {
            if *fr != 0 {
                frn_to_entry.push_unsorted(*fr, i as u32);
            }
        }
        frn_to_entry.finalize_build();

        // —— 7. 重建 ext_filter（每桶要求升序，重建比搬运更不易出错）——
        let mut ext_counts = [0usize; 256];
        for e in new_entries.iter() {
            ext_counts[e.ext_hash_u8() as usize] += 1;
        }
        let mut ext_buckets: Vec<Vec<u32>> =
            ext_counts.iter().map(|&c| Vec::with_capacity(c)).collect();
        for (i, e) in new_entries.iter().enumerate() {
            ext_buckets[e.ext_hash_u8() as usize].push(i as u32);
        }
        let ext_vec: Vec<Option<RoaringBitmap>> = ext_buckets
            .into_par_iter()
            .map(|ids| {
                if ids.is_empty() {
                    None
                } else {
                    Some(
                        RoaringBitmap::from_sorted_iter(ids.into_iter())
                            .expect("ext bucket already sorted by construction"),
                    )
                }
            })
            .collect();
        let ext_filter: [Option<RoaringBitmap>; 256] = ext_vec
            .try_into()
            .unwrap_or_else(|_| std::array::from_fn(|_| None));

        // —— 8. 位图重映射 ——
        let remap = |bm: &RoaringBitmap| -> RoaringBitmap {
            let mut out = RoaringBitmap::new();
            out.extend(
                bm.iter()
                    .filter(|i| (*i as usize) < entry_map.len())
                    .map(|i| entry_map[i as usize])
                    .filter(|m| *m != u32::MAX),
            );
            out
        };
        let new_tri_pending = remap(&self.tri_pending);
        let new_cjk = remap(&self.cjk_names);

        // —— 9. volumes.first_entry_idx 重定位 ——
        let mut new_volumes: Vec<VolumeState> = Vec::with_capacity(self.volumes.len());
        for v in self.volumes.iter() {
            let first = v.first_entry_idx as usize;
            let new_first = if first >= entry_map.len() {
                n_new as u32
            } else if entry_map[first] != u32::MAX {
                entry_map[first]
            } else {
                // 该卷首个条目是墓碑：往后找最近一个存活条目作为新区间起点。
                match (first..entry_map.len()).find(|&i| entry_map[i] != u32::MAX) {
                    Some(i) => entry_map[i],
                    None => n_new as u32, // 整卷都是墓碑：区间为空，起点贴着末尾
                }
            };
            let mut v = v.clone();
            v.first_entry_idx = new_first;
            new_volumes.push(v);
        }

        // —— 10. 落到 self ——
        self.entries = new_entries.into();
        self.frns = new_frns.into();
        if !new_allocated.is_empty() {
            self.allocated = crate::AllocCol::from_vec(new_allocated);
        } else if !self.allocated.is_empty() {
            self.allocated = crate::AllocCol::new();
        }
        self.dirs = new_dirs.into();
        self.dir_path_ranges = new_dir_path_ranges.into();
        self.dir_index = dir_index;
        self.frn_to_entry = frn_to_entry;
        self.ext_filter = ext_filter;
        self.deleted = RoaringBitmap::new();
        // 压缩重排了 idx：策略排除位图必须按新下标重建（它是运行期字段，不入盘）。
        self.policy_excluded = {
            let mut bm = RoaringBitmap::new();
            for (i, e) in self.entries.iter().enumerate() {
                if e.attrs & FileEntry::ATTR_POLICY_EXCLUDED != 0 { bm.insert(i as u32); }
            }
            bm
        };
        self.tri_pending = new_tri_pending;
        self.cjk_names = new_cjk;
        self.volumes = new_volumes;

        // trigram 边车的 posting 用的是**旧下标**，压缩后全部失效 —— 整体禁用，
        // 由上层重建（`build_trigram_sidecar`），期间搜索回退全表扫描（正确性不受影响）。
        self.trigram = None;

        // 上面两个映射表是按 `push_unsorted` 重建的，即全部落在 slot 0。多卷库若不
        // 立刻按拓扑重新分配每卷 scope，后续 `volume_for_dir_idx` 会把所有条目算成
        // 第一卷：实测 legacy 逐卷升级时，摘完 D: 的压缩把 E: 的根也压进 slot 0，
        // 接着摘 C: 就把 E:/D: 的新数据一起删了。这里按扫描段投票重建 scoped 表。
        let _ = self.rebuild_scoped_identity_maps();

        n_old - n_new
    }

    fn ext_remove_idx(&mut self, idx: u32, ext8: u8) {
        let h = ext8 as usize;
        if let Some(bm) = self.ext_filter[h].as_mut() {
            bm.remove(idx);
        }
    }

    /// 摘下某个卷的全部条目与目录，**并物理丢弃**（不像 [`Self::delete_entry`] 只打墓碑）。
    ///
    /// 专供「全卷重建」用：旧卷数据整个会被重新扫描出来的新结果替换，
    /// 打墓碑只会把它留成永不回收的垃圾（这正是索引被撑到 3 亿条目的根因）。
    /// 这里把该卷区间从 `entries` / `frns` 里剔掉，再走 [`Self::compact_tombstones`]
    /// 的统一重映射，保证 `dir_idx` / `first_entry_idx` / 位图全部自洽。
    ///
    /// ## 区间推算法的硬约束（真实事故）
    ///
    /// 卷区间靠 `volumes[].first_entry_idx` 排序后取「本卷起点 → 下一卷起点」推断。
    /// 当索引只有一个卷、且它的 `first_entry_idx == 0` 时，这个区间会退化成
    /// `0..entry_count`，即**覆盖整库**。此时「摘掉该卷」在语义上等于「清空索引」——
    /// 绝不能照做，否则一次重建就把全库数据抹光。所以区间覆盖整库时**直接拒绝**，
    /// 返回 0 且不做任何改动；调用方（`merge_rebuilt_volume`）会退化为纯追加合并。
    ///
    /// `letter`：卷盘符（大小写不敏感）。返回移除的条目数；卷不存在或拒绝时返回 0。
    pub fn remove_volume_entries(&mut self, letter: char) -> usize {
        let up = letter.to_ascii_uppercase();
        // 非 legacy 多卷库：按条目真实所属卷删除，而不是按 first_entry_idx 区间。
        // 单卷重建/合并后 first_entry_idx 会重叠（fresh 卷从 0 开始），区间推断
        // 会把 D/C 的旧数据留下，合并后出现重复卷状态（5 卷对 3 个盘符），
        // 进而让占用树根目录和 metadata_ready 全部错乱。
        if !self.legacy_global_scope {
            let target = up as u8;
            let mut remove = vec![false; self.entries.len()];
            let mut removed = 0usize;
            for i in 0..self.entries.len() {
                if self.entry_belongs_to_volume(i as u32, target) {
                    remove[i] = true;
                    removed += 1;
                }
            }
            if removed == 0 {
                return 0;
            }
            for i in (0..remove.len()).rev() {
                if remove[i] {
                    self.delete_entry(i as u32);
                }
            }
            self.volumes.retain(|v| v.volume_letter != target);
            self.compact_tombstones();
            return removed;
        }
        let mut ranges: Vec<(char, u32)> = self
            .volumes
            .iter()
            .map(|v| {
                (
                    (v.volume_letter as char).to_ascii_uppercase(),
                    v.first_entry_idx,
                )
            })
            .collect();
        ranges.sort_by_key(|(_, idx)| *idx);
        let (start, end) = match ranges.iter().position(|(l, _)| *l == up) {
            Some(p) => {
                let s = ranges[p].1 as usize;
                let e = if p + 1 < ranges.len() {
                    ranges[p + 1].1 as usize
                } else {
                    self.entries.len()
                };
                (s, e.min(self.entries.len()))
            }
            None => return 0,
        };
        if start >= end {
            return 0;
        }
        // 区间覆盖整库 → 拒绝。见上方「区间推算法的硬约束」。
        if start == 0 && end >= self.entries.len() {
            debug_assert!(
                self.volumes.len() <= 1 || self.volumes.iter().all(|v| v.first_entry_idx == 0),
                "区间覆盖整库通常意味着只有单卷；异常卷表也不该被摘空"
            );
            return 0;
        }

        // 该卷的条目与目录一并打墓碑（目录条目也在 entries 区间内，`delete_entry` 已覆盖）；
        // 父链已断的目录与其挂靠条目由 `compact_tombstones` 的可达性裁决统一丢弃。
        for i in start..end {
            self.delete_entry(i as u32);
        }
        let removed = end - start;
        // 摘掉该卷的 VolumeState，避免压缩后残留一个空区间。
        self.volumes
            .retain(|v| (v.volume_letter as char).to_ascii_uppercase() != up);
        // 统一重映射。
        self.compact_tombstones();
        removed
    }

    fn ext_insert_idx(&mut self, idx: u32, ext8: u8) {
        let h = ext8 as usize;
        self.ext_filter[h]
            .get_or_insert_with(RoaringBitmap::new)
            .insert(idx);
    }

    /// 新目录（父须在 `dir_index` 中）
    pub fn append_dir_from_raw(&mut self, raw: &RawEntry) -> crate::Result<()> {
        self.append_dir_from_raw_at(raw, None)
    }
    fn append_dir_from_raw_at(
        &mut self,
        raw: &RawEntry,
        scope: Option<&ResolvedMutation>,
    ) -> crate::Result<()> {
        debug_assert!(raw.is_dir);
        if scope.map_or_else(
            || self.dir_index.contains_key(&raw.file_id),
            |s| s.directory.is_some(),
        ) {
            return Ok(());
        }
        // parent_id==0 是“卷根”哨兵：所有顶层条目（根目录及其子项）都用 0。
        // 必须在 dirs[0] 放卷根伪目录，让 0 指向它；不能把每个顶层目录都设成
        // 自父（会产生一堆假卷根，C:\ 子项变成随机深层名字）。
        let parent_idx = if let Some(scope) = scope {
            scope.parent
        } else if raw.parent_id == 0 {
            0u32
        } else {
            *self
                .dir_index
                .get(&raw.parent_id)
                .ok_or_else(|| crate::Error::Platform("父目录尚未出现在索引中".into()))?
        };
        let name_off = self.append_name(raw.name.as_bytes(), true);
        let di = self.dirs.len() as u32;
        self.dirs.push(DirEntry {
            frn: raw.file_id,
            parent_idx,
            name_offset: name_off,
            name_len: raw.name.len() as u16,
        });
        self.dir_path_ranges.push((0, 0));
        let slot = self.volume_slot_of(self.volume_letter_u8_for_dir(parent_idx).unwrap_or(0)).unwrap_or(0);
        self.dir_index.insert_scoped(raw.file_id, di, slot);

        let eh = hash_ext8(&raw.name);
        let mut attrs = FileEntry::ATTR_IS_DIR | ((eh as u32) << 8);
        if raw.attrs & 0x400 != 0 {
            attrs |= FileEntry::ATTR_REPARSE;
        }
        let new_idx = self.entries.len() as u32;
        let entry = FileEntry {
            size: 0,
            mtime: filetime_to_unix_secs(raw.mtime),
            ctime: filetime_to_unix_secs(raw.ctime),
            name_offset: name_off,
            dir_idx: parent_idx,
            attrs,
            n_len: raw.name.len() as u16,
            _pad: 0,
        };
        let dir = DirEntry {
            frn: raw.file_id,
            parent_idx,
            name_offset: name_off,
            name_len: raw.name.len() as u16,
        };
        self.entries.push(entry);
        self.allocated.push(0);
        self.ext_insert_idx(new_idx, eh);
        self.frns.push(raw.file_id);
        self.frn_to_entry.insert_scoped(raw.file_id, new_idx, slot);
        self.note_name_change(new_idx);
        self.log_mut(Mutation::PushDir {
            entry,
            frn: raw.file_id,
            dir,
            name: raw.name.as_bytes().to_vec(),
        });
        Ok(())
    }

    /// 已有 FRN 时由 Create（如 `RENAME_NEW_NAME`）回填元数据与路径
    fn upsert_raw_entry(
        &mut self,
        raw: &RawEntry,
        scope: Option<&ResolvedMutation>,
    ) -> crate::Result<()> {
        let Some(idx) =
            scope.map_or_else(|| self.frn_to_entry.get(&raw.file_id).copied(), |s| s.entry)
        else {
            if raw.is_dir {
                self.append_dir_from_raw_at(raw, scope)?;
            } else {
                let _ = self.append_file_entry_at(raw, scope.map(|s| s.parent));
            }
            return Ok(());
        };
        if self.deleted.contains(idx) {
            self.deleted.remove(idx);
            if let Some(e) = self.entries.get_mut(idx as usize) {
                e.attrs &= !FileEntry::ATTR_DELETED;
            }
            // v6 日志：复活先记一条，后续分支会再记最终态（幂等回放，多一条 32B pwrite，可接受）。
            if let Some(e) = self.entries.get(idx as usize).copied() {
                self.log_mut(Mutation::PatchEntry { idx, entry: e });
            }
        }

        if raw.is_dir {
            if let Some(di) = scope
                .map_or_else(
                    || self.dir_index.get(&raw.file_id).copied(),
                    |s| s.directory,
                )
                .map(|i| i as usize)
            {
                let name_off = self.append_name(raw.name.as_bytes(), true);
                let parent_idx = if let Some(s) = scope {
                    s.parent
                } else if raw.parent_id == 0 {
                    0u32
                } else {
                    *self.dir_index.get(&raw.parent_id).unwrap_or(&0)
                };
                let old_eh = self.entries[idx as usize].ext_hash_u8();
                self.ext_remove_idx(idx, old_eh);
                let eh = hash_ext8(&raw.name);
                if let Some(d) = self.dirs.get_mut(di) {
                    d.parent_idx = parent_idx;
                    d.name_offset = name_off;
                    d.name_len = raw.name.len() as u16;
                }
                if let Some(e) = self.entries.get_mut(idx as usize) {
                    e.name_offset = name_off;
                    e.n_len = raw.name.len() as u16;
                    e.dir_idx = parent_idx;
                    e.attrs = FileEntry::ATTR_IS_DIR | ((eh as u32) << 8);
                    // 改名等 upsert 若带上非 0 时间则更新；raw 为 0 时不覆盖（避免把已有 USN 时间抹掉）
                    if raw.mtime != 0 {
                        e.mtime = filetime_to_unix_secs(raw.mtime);
                    }
                    if raw.ctime != 0 {
                        e.ctime = filetime_to_unix_secs(raw.ctime);
                    }
                }
                self.ext_insert_idx(idx, eh);
                // v6 日志：目录改名/移动 = names 追加 + 两条原地替换。
                if let (Some(entry), Some(dir)) = (
                    self.entries.get(idx as usize).copied(),
                    self.dirs.get(di).cloned(),
                ) {
                    self.log_mut(Mutation::RepathDir {
                        idx,
                        di: di as u32,
                        entry,
                        dir,
                        name: raw.name.as_bytes().to_vec(),
                    });
                }
            }
            self.note_name_change(idx);
            return Ok(());
        }

        let old = self.entries[idx as usize];
        let name_off = self.append_name(raw.name.as_bytes(), true);
        let dir_idx = scope.map_or_else(
            || *self.dir_index.get(&raw.parent_id).unwrap_or(&0),
            |s| s.parent,
        );
        let eh = hash_ext8(&raw.name);
        self.ext_remove_idx(idx, old.ext_hash_u8());
        if let Some(e) = self.entries.get_mut(idx as usize) {
            e.name_offset = name_off;
            e.n_len = raw.name.len() as u16;
            e.dir_idx = dir_idx;
            e.size = raw.size;
            e.mtime = filetime_to_unix_secs(raw.mtime);
            e.ctime = filetime_to_unix_secs(raw.ctime);
            e.attrs = FileEntry::pack_attrs_from_windows_file(raw.attrs) | ((eh as u32) << 8);
        }
        self.ext_insert_idx(idx, eh);
        let _ = old;
        self.note_name_change(idx);
        // v6 日志：文件改名/回填 = names 追加 + 整条替换。
        if let Some(entry) = self.entries.get(idx as usize).copied() {
            self.log_mut(Mutation::RepathFile {
                idx,
                entry,
                name: raw.name.as_bytes().to_vec(),
            });
        }
        Ok(())
    }

    fn apply_rename_mapped(
        &mut self,
        file_id: u64,
        new_parent_id: u64,
        new_name: &str,
        scope: Option<&ResolvedMutation>,
    ) -> crate::Result<()> {
        let Some(idx) = scope.map_or_else(|| self.frn_to_entry.get(&file_id).copied(), |s| s.entry)
        else {
            return Ok(());
        };
        if self.deleted.contains(idx) {
            return Ok(());
        }
        let is_dir = self.entries[idx as usize].is_dir_entry();
        let mut raw = RawEntry {
            file_id,
            file_id_128: None,
            parent_id: new_parent_id,
            name: new_name.to_string(),
            size: self.entries[idx as usize].size,
allocated: 0,
            mtime: unix_secs_to_filetime(self.entries[idx as usize].mtime),
            ctime: unix_secs_to_filetime(self.entries[idx as usize].ctime),
            attrs: (self.entries[idx as usize].attrs & 0xff) as u32,
            is_dir,
        };
        if is_dir {
            raw.attrs |= 0x10;
        }
        self.upsert_raw_entry(&raw, scope)?;
        Ok(())
    }

    /// 给定 RawEntry 的父目录 + 名字，按 `excluded_dirs` 做前缀过滤。
    /// 返回 true → 应当忽略本事件（不入库 / 不改名 / 不更新元数据）。
    ///
    /// 命中策略与 sidecar 规范一致：把 `<父目录完整路径>\<name>` 拼成小写带盘符的串，
    /// 匹配任一前缀即视为排除。父目录路径来自 dir_index → DirEntry → resolve_dir_path_lower。
    /// 父目录尚未在 dirs 中（USN 出现新顶层目录的极少数瞬时态）则不做过滤——下次扫到子项再判。
    /// 把一条条目标成「策略排除」：索引照留（占用要算），搜索侧隐藏。
    ///
    /// 与 `delete_entry` 的区别是本轮架构线的核心：排除不是删除。
    /// USN 增量也不能再把排除目录里的新文件**丢弃** —— 丢了占用统计就永远
    /// 缺这块（Windows Update 之类会持续往里写）。
    fn mark_policy_excluded_idx(&mut self, idx: u32) {
        if let Some(e) = self.entries.get_mut(idx as usize) {
            e.attrs |= FileEntry::ATTR_POLICY_EXCLUDED;
        }
        self.policy_excluded.insert(idx);
    }

    fn excluded_for_raw(&self, raw_parent_id: u64, raw_name: &str) -> bool {
        if self.matcher.is_none() && self.excluded_dirs.is_empty() {
            return false;
        }
        let Some(&parent_dir_idx) = self.dir_index.get(&raw_parent_id) else {
            return false;
        };
        let parent_path = self.resolve_dir_path_lower(parent_dir_idx);
        // 多卷时按目录所属卷取根前缀/分隔符；找不到时回退第一卷。
        let vol = self
            .volume_for_dir_idx(parent_dir_idx)
            .cloned()
            .or_else(|| self.volumes.first().cloned())
            .unwrap_or_else(|| VolumeState::windows(b'C', 0, 0, 0, 0));
        let mut full = compose_volume_dir_path(&vol, parent_path.as_ref());
        let sep = vol.path_sep_byte() as char;
        if !full.ends_with(sep) && !full.is_empty() {
            full.push(sep);
        }
        for c in raw_name.chars() {
            full.push(c.to_ascii_lowercase());
        }
        if let Some(matcher) = &self.matcher {
            if matcher.is_excluded(&full, findx2_policy::Scope::FileIndex) {
                return true;
            }
        }
        for ex in &self.excluded_dirs {
            if paths_excluded(&full, ex, vol.path_sep_byte()) {
                return true;
            }
        }
        false
    }

    /// 通过 dir_idx 反查所属卷盘符；多卷场景里用 first_entry_idx 段判定不准（dirs 没有这个段标），
    /// 这里走回退策略：dir 的 frn 可能在某卷的 dir 树里，找不到时回退到第一卷。
    #[allow(dead_code)]
    fn volume_letter_for_dir_idx(&self, _dir_idx: u32) -> char {
        // 当前 dirs 与 entries 是同卷线性段，这里没有显式的 dir 段表；
        // 简化：沿用「第一卷」盘符（实际多卷下 USN watch 是按卷各自跑，不会跨卷投递事件，
        // 真要精确需要拉 cross-store dir-volume 映射，超出本次需求范围）。
        self.volumes
            .first()
            .map(|v| (v.volume_letter as char).to_ascii_uppercase())
            .unwrap_or('C')
    }

    pub fn volume_slot_of(&self, letter: u8) -> Option<u32> {
        self.volumes.iter().position(|v| v.volume_letter == letter).map(|i| i as u32)
    }
    pub fn dir_root_idx(&self, mut di: u32) -> u32 {
        let mut guard = 0usize;
        while (di as usize) < self.dirs.len() {
            let p = self.dirs[di as usize].parent_idx;
            if p == di || self.dirs[di as usize].name_len == 0 { return di; }
            di = p;
            guard += 1;
            if guard > self.dirs.len() { break; }
        }
        di
    }
    pub fn volume_letter_u8_for_dir(&self, dir_idx:u32)->Option<u8>{
        self.volume_for_dir_idx(dir_idx).map(|v|v.volume_letter)
    }
    pub fn entry_on_volume(&self, letter: u8, frn: u64) -> Option<u32> {
        let slot = self.volume_slot_of(letter)?;
        if let Some(idx) = self.frn_to_entry.get_scoped(frn, slot) {
            return Some(idx);
        }
        // 2.4.x 多卷旧库：身份全在 slot 0 全局表，跳过所属卷校验（旧库扫描段因历史卷重建
        // 错位，belongs 校验会误拒；2.4.x 本就是无校验的全局表语义）。
        if self.legacy_global_scope {
            return self.frn_to_entry.get_scoped(frn, 0);
        }
        // Compatibility imports used slot 0 for unscoped identities. Do not
        // call get(): it linearly scans the entire incremental overlay on every
        // scoped miss (including every new FRN while holding the store writer).
        let idx = self.frn_to_entry.get_scoped(frn, 0)?;
        if self.entry_belongs_to_volume(idx, letter) { Some(idx) } else { None }
    }
    pub fn dir_on_volume(&self, letter: u8, frn: u64) -> Option<u32> {
        let slot = self.volume_slot_of(letter)?;
        if let Some(idx) = self.dir_index.get_scoped(frn, slot) {
            return Some(idx);
        }
        // 2.4.x 多卷旧库：同 entry_on_volume 的 slot-0 直通（volume_letter_u8_for_dir
        // 在 legacy_global_scope 下恒 None，若不直通这里会全数误拒）。
        if self.legacy_global_scope {
            return self.dir_index.get_scoped(frn, 0);
        }
        // A file FRN is normally absent from the directory map; this miss is
        // hot in every watch event. Legacy fallback must also be a keyed lookup.
        let idx = self.dir_index.get_scoped(frn, 0)?;
        if self.volume_letter_u8_for_dir(idx) == Some(letter) { Some(idx) } else { None }
    }
    fn entry_belongs_to_volume(&self, idx: u32, letter: u8) -> bool {
        self.volume_for_entry_by_parent(idx as usize)
            .or_else(|| self.volume_for_entry(idx as usize))
            .map(|v| v.volume_letter == letter)
            .unwrap_or(false)
    }
    pub fn excluded_under(&self, letter: u8, parent_dir: u32, name: &str) -> bool {
        if self.excluded_dirs.is_empty() { return false; }
        let Some(vol) = self.volumes.iter().find(|v| v.volume_letter == letter) else { return false; };
        let parent_path = self.resolve_dir_path_lower(parent_dir);
        let mut full = compose_volume_dir_path(vol, parent_path.as_ref());
        let sep = vol.path_sep_byte() as char;
        if !full.ends_with(sep) && !full.is_empty() { full.push(sep); }
        for c in name.chars() { full.push(c.to_ascii_lowercase()); }
        self.excluded_dirs.iter().any(|ex| paths_excluded(&full, ex, vol.path_sep_byte()))
    }
    pub fn namespace_checkpoint(&self) -> NamespaceCheckpoint {
        NamespaceCheckpoint {
            names_len: self.names_buf.len(),
            entries_len: self.entries.len(),
            dirs_len: self.dirs.len(),
            frns_len: self.frns.len(),
            ranges_len: self.dir_path_ranges.len(),
            paths_len: self.dir_paths_buf.len(),
            log_len: self.mutation_log.as_ref().map(|l| l.len()),
            frn_overlay: FxHashMap::default(),
            dir_overlay: FxHashMap::default(),
            saved: FxHashMap::default(),
        }
    }
    pub fn reserve_namespace_checkpoint(&mut self, ck: &mut NamespaceCheckpoint, count: usize) -> Result<(), String> {
        ck.saved.try_reserve(count).map_err(|_| "namespace before-image allocation failed")?;
        ck.frn_overlay.try_reserve(count).map_err(|_| "namespace FRN undo allocation failed")?;
        ck.dir_overlay.try_reserve(count).map_err(|_| "namespace directory undo allocation failed")?;
        Ok(())
    }
    pub fn checkpoint_identity(&self, ck: &mut NamespaceCheckpoint, volume: u8, frn: u64) {
        let slot=self.volume_slot_of(volume).unwrap_or(0);
        let key=(frn,slot);
        ck.frn_overlay.entry(key).or_insert_with(|| self.frn_to_entry.overlay.get(&key).copied());
        ck.dir_overlay.entry(key).or_insert_with(|| self.dir_index.overlay.get(&key).copied());
    }
    pub fn checkpoint_touch(&self, ck: &mut NamespaceCheckpoint, idx: u32) {
        if ck.saved.contains_key(&idx) || idx as usize >= ck.entries_len { return; }
        let Some(entry) = self.entries.get(idx as usize).copied() else { return; };
        let frn = self.frns.get(idx as usize).copied().unwrap_or(0);
        let dir = if entry.is_dir_entry() {
            self.dir_on_volume(self.volume_letter_u8_for_dir(entry.dir_idx).unwrap_or(0), frn)
                .or_else(|| self.dir_index.get(&frn).copied())
                .and_then(|di| {
                    let d = self.dirs.get(di as usize)?.clone();
                    let range = self.dir_path_ranges.get(di as usize).copied().unwrap_or((0, 0));
                    Some((di, d, range))
                })
        } else { None };
        ck.saved.insert(idx, SlotSnap {
            idx,
            entry,
            allocated: self.allocated.get(idx as usize),
            frn,
            deleted: self.deleted.contains(idx),
            tri: self.tri_pending.contains(idx),
            cjk: self.cjk_names.contains(idx),
            dir,
        });
    }
    pub fn rollback_namespace(&mut self, ck: NamespaceCheckpoint) {
        let appended = ck.entries_len as u32..=u32::MAX;
        self.deleted.remove_range(appended.clone());
        self.tri_pending.remove_range(appended.clone());
        self.cjk_names.remove_range(appended.clone());
        for bucket in self.ext_filter.iter_mut().flatten() { bucket.remove_range(appended.clone()); }
        if self.entries.len() > ck.entries_len {
            self.entries.truncate(ck.entries_len);
        }
        if self.allocated.len() > ck.entries_len {
            self.allocated.truncate(ck.entries_len);
        }
        if self.frns.len() > ck.frns_len { self.frns.truncate(ck.frns_len); }
        if self.dirs.len() > ck.dirs_len { self.dirs.truncate(ck.dirs_len); }
        if self.dir_path_ranges.len() > ck.ranges_len { self.dir_path_ranges.truncate(ck.ranges_len); }
        if self.names_buf.len() > ck.names_len {
            self.names_buf.truncate(ck.names_len);
            self.truncate_name_tables(ck.names_len);
        }
        if self.dir_paths_buf.len() > ck.paths_len { self.dir_paths_buf.truncate(ck.paths_len); }
        if let (Some(log), Some(len)) = (self.mutation_log.as_mut(), ck.log_len) {
            log.truncate(len);
        }
        for (_, s) in ck.saved {
            if (s.idx as usize) < self.entries.len() {
                let old_eh = self.entries[s.idx as usize].ext_hash_u8();
                self.ext_remove_idx(s.idx, old_eh);
                self.entries[s.idx as usize] = s.entry;
                self.allocated.set(s.idx as usize, s.allocated);
                if (s.idx as usize) < self.frns.len() { self.frns[s.idx as usize] = s.frn; }
                self.ext_insert_idx(s.idx, s.entry.ext_hash_u8());
                if s.deleted { self.deleted.insert(s.idx); } else { self.deleted.remove(s.idx); }
                if s.entry.attrs & FileEntry::ATTR_POLICY_EXCLUDED != 0 { self.policy_excluded.insert(s.idx); } else { self.policy_excluded.remove(s.idx); }
                if s.tri { self.tri_pending.insert(s.idx); } else { self.tri_pending.remove(s.idx); }
                if s.cjk { self.cjk_names.insert(s.idx); } else { self.cjk_names.remove(s.idx); }
            }
            if let Some((di, dir, range)) = s.dir {
                if (di as usize) < self.dirs.len() {
                    self.dirs[di as usize] = dir;
                    if (di as usize) < self.dir_path_ranges.len() {
                        self.dir_path_ranges[di as usize] = range;
                    }
                }
            }
        }
        for (key, value) in ck.frn_overlay {
            if let Some(v) = value { self.frn_to_entry.overlay.insert(key, v); }
            else { self.frn_to_entry.overlay.remove(&key); }
        }
        for (key, value) in ck.dir_overlay {
            if let Some(v) = value { self.dir_index.overlay.insert(key, v); }
            else { self.dir_index.overlay.remove(&key); }
        }
    }

    /// USN / 外部增量：Rename、目录 Create、`DataOrMeta` 重排排序向量、扩展名桶
    /// Fallible preflight for the growing contiguous namespace/log storage.
    pub fn try_reserve_namespace_change(
        &mut self,
        name_bytes: usize,
        new_entry: bool,
        new_dir: bool,
    ) -> std::result::Result<(), String> {
        if name_bytes > 0 {
            self.names_buf
                .try_reserve(name_bytes.saturating_add(1))
                .map_err(|_| "index name buffer allocation failed")?;
        }
        if new_entry {
            self.frn_to_entry.overlay.try_reserve(1).map_err(|_| "namespace FRN overlay allocation failed")?;
            self.entries
                .try_reserve(1)
                .map_err(|_| "index entry allocation failed")?;
            self.frns
                .try_reserve(1)
                .map_err(|_| "index identity allocation failed")?;
        }
        if new_dir {
            self.dir_index.overlay.try_reserve(1).map_err(|_| "namespace directory overlay allocation failed")?;
            self.dirs
                .try_reserve(1)
                .map_err(|_| "index directory allocation failed")?;
            self.dir_path_ranges
                .try_reserve(1)
                .map_err(|_| "index directory range allocation failed")?;
        }
        if let Some(log) = self.mutation_log.as_mut() {
            log.try_reserve(8)
                .map_err(|_| "index mutation log allocation failed")?;
        }
        Ok(())
    }
    pub fn apply_change_event(&mut self, ev: &ChangeEvent) -> crate::Result<()> {
        self.apply_change_event_resolved(ev, None)
    }
    pub fn apply_change_event_resolved(
        &mut self,
        ev: &ChangeEvent,
        scope: Option<&ResolvedMutation>,
    ) -> crate::Result<()> {
        match ev {
            ChangeEvent::Delete { file_id } => {
                if let Some(idx) =
                    scope.map_or_else(|| self.frn_to_entry.get(file_id).copied(), |s| s.entry)
                {
                    self.delete_entry(idx);
                }
                Ok(())
            }
            ChangeEvent::Create { entry } => {
                // 排除目录里的新文件照样入库，只打「策略排除」位：
                // 丢弃会让占用统计永远缺这块（Windows Update 等会持续往里写）。
                let policy_excluded =
                    scope.is_none() && self.excluded_for_raw(entry.parent_id, &entry.name);
                self.upsert_raw_entry(entry, scope)?;
                if policy_excluded {
                    if let Some(idx) = self.frn_to_entry.get(&entry.file_id) {
                        self.mark_policy_excluded_idx(*idx);
                    }
                }
                Ok(())
            }
            ChangeEvent::CreatePending {
                file_id,
                file_id_128,
                parent_id,
                name,
                attrs,
                is_dir,
            } => {
                // 排除目录里的新文件照样入库（占用要算），末尾打策略排除位。
                let policy_excluded_cp =
                    scope.is_none() && self.excluded_for_raw(*parent_id, name);
                if scope.map_or_else(
                    || self.frn_to_entry.contains_key(file_id),
                    |s| s.entry.is_some(),
                ) {
                    // Linux 上 delete+recreate 常复用同一 inode：墓碑条目必须复活，
                    // 否则 apply_rename_mapped 对 deleted 直接 return，文件会永久搜不到。
                    if let Some(idx) =
                        scope.map_or_else(|| self.frn_to_entry.get(file_id).copied(), |s| s.entry)
                    {
                        if self.deleted.contains(idx) {
                            let raw = RawEntry {
                                file_id: *file_id,
                                file_id_128: *file_id_128,
                                parent_id: *parent_id,
                                name: name.clone(),
                                size: 0,
allocated: 0,
                                mtime: 0,
                                ctime: 0,
                                attrs: *attrs,
                                is_dir: *is_dir,
                            };
                            self.upsert_raw_entry(&raw, scope)?;
                            return Ok(());
                        }
                    }
                    // 已有存活条目（迟到的 RENAME_NEW_NAME / 重复 CREATE）：只搬名字/父链，
                    // 保留已有 size/mtime/ctime，再把 attrs 同步到最新。
                    // 追赶扫描 / 重复 Create 时若父链与名字未变，跳过 rename，避免 names 膨胀。
                    let skip_rename = if let Some(idx) =
                        scope.map_or_else(|| self.frn_to_entry.get(file_id).copied(), |s| s.entry)
                    {
                        let e = &self.entries[idx as usize];
                        let parent_dir = scope.map_or_else(
                            || self.dir_index.get(parent_id).copied().unwrap_or(0),
                            |s| s.parent,
                        );
                        let same_parent = e.dir_idx == parent_dir;
                        let same_name = self.name_bytes(e) == name.as_bytes();
                        same_parent && same_name
                    } else {
                        false
                    };
                    if !skip_rename {
                        self.apply_rename_mapped(*file_id, *parent_id, name, scope)?;
                    }
                    if let Some(idx) =
                        scope.map_or_else(|| self.frn_to_entry.get(file_id).copied(), |s| s.entry)
                    {
                        if !self.deleted.contains(idx) {
                            if let Some(e) = self.entries.get_mut(idx as usize) {
                                let eh = e.ext_hash_u8();
                                e.attrs = FileEntry::pack_attrs_from_windows_file(*attrs)
                                    | ((eh as u32) << 8);
                                if *is_dir {
                                    e.attrs |= FileEntry::ATTR_IS_DIR;
                                }
                            }
                        }
                    }
                } else {
                    // 全新条目：先以 0 元数据入库保证名字立即可搜，
                    // 真实 size/mtime 由后台 stat worker 经 DataOrMeta 补上。
                    let raw = RawEntry {
                        file_id: *file_id,
                        file_id_128: *file_id_128,
                        parent_id: *parent_id,
                        name: name.clone(),
                        size: 0,
allocated: 0,
                        mtime: 0,
                        ctime: 0,
                        attrs: *attrs,
                        is_dir: *is_dir,
                    };
                    self.upsert_raw_entry(&raw, scope)?;
                }
                if policy_excluded_cp {
                    if let Some(idx) =
                        scope.map_or_else(|| self.frn_to_entry.get(file_id).copied(), |s| s.entry)
                    {
                        self.mark_policy_excluded_idx(idx);
                    }
                }
                Ok(())
            }
            ChangeEvent::Rename {
                file_id,
                new_parent_id,
                new_name,
            } => {
                // 改名进入排除目录：**不删除**，照常改名后打策略排除位。
                // 删除会让占用统计丢掉这条文件（它还在磁盘上）。
                let policy_excluded_rn = scope.is_none()
                    && self.excluded_for_raw(*new_parent_id, new_name);
                self.apply_rename_mapped(*file_id, *new_parent_id, new_name, scope)?;
                if policy_excluded_rn {
                    if let Some(idx) =
                        scope.map_or_else(|| self.frn_to_entry.get(file_id).copied(), |s| s.entry)
                    {
                        self.mark_policy_excluded_idx(idx);
                    }
                }
                Ok(())
            }
            ChangeEvent::DataOrMeta {
                file_id,
                size,
                mtime,
                ctime,
                create_if_missing,
            } => {
                let missing_or_tomb = match scope
                    .map_or_else(|| self.frn_to_entry.get(file_id).copied(), |s| s.entry)
                {
                    None => true,
                    Some(idx) => self.deleted.contains(idx),
                };
                if missing_or_tomb {
                    if let Some(c) = create_if_missing {
                        // 排除目录里的新文件照样入库并打策略排除位：
                        // 丢弃会让占用统计永远缺这块。
                        let cp_excluded = self.excluded_for_raw(c.parent_id, &c.name);
                        let raw = RawEntry {
                            file_id: *file_id,
                            file_id_128: None,
                            parent_id: c.parent_id,
                            name: c.name.clone(),
                            size: size.unwrap_or(0),
                            allocated: 0,
                            mtime: mtime.unwrap_or(0),
                            ctime: ctime.unwrap_or(0),
                            attrs: c.attrs,
                            is_dir: c.is_dir,
                        };
                        self.upsert_raw_entry(&raw, scope)?;
                        if cp_excluded && scope.is_none() {
                            if let Some(idx) = self.frn_to_entry.get(file_id) {
                                self.mark_policy_excluded_idx(*idx);
                            }
                        }
                    }
                    // 无回填信息或被排除：保持旧语义（静默忽略未知/墓碑 inode）。
                    let still_bad = match scope
                        .map_or_else(|| self.frn_to_entry.get(file_id).copied(), |s| s.entry)
                    {
                        None => true,
                        Some(idx) => self.deleted.contains(idx),
                    };
                    if still_bad {
                        return Ok(());
                    }
                }
                if let Some(idx) =
                    scope.map_or_else(|| self.frn_to_entry.get(file_id).copied(), |s| s.entry)
                {
                    if self.deleted.contains(idx) {
                        return Ok(());
                    }
                    if let Some(e) = self.entries.get_mut(idx as usize) {
                        if let Some(s) = size {
                            e.size = *s;
                        }
                        if let Some(m) = mtime {
                            e.mtime = filetime_to_unix_secs(*m);
                        }
                        if let Some(c) = ctime {
                            e.ctime = filetime_to_unix_secs(*c);
                        }
                        // v6/v8 日志：24B 原地 patch（日常 mtime 抖动的主路径）。
                        let (size, mtime, ctime) = (e.size, e.mtime, e.ctime);
                        let allocated = self.allocated.get(idx as usize);
                        self.log_mut(Mutation::Meta {
                            idx,
                            size,
                            allocated,
                            mtime,
                            ctime,
                        });
                    }
                }
                Ok(())
            }
        }
    }

    /// 按 `VolumeState.first_entry_idx` 段选择卷（多卷合并索引）。
    ///
    /// **注意：** 对于增量追加的条目，此方法可能不准确（会选到最后一个卷）。
    /// 如需精确解析，请使用 `volume_for_entry_by_parent`。
    pub fn volume_for_entry(&self, idx: usize) -> Option<&VolumeState> {
        if self.volumes.is_empty() {
            return None;
        }
        let idx = idx as u32;
        let mut chosen = 0usize;
        for (i, v) in self.volumes.iter().enumerate() {
            if idx >= v.first_entry_idx {
                chosen = i;
            }
        }
        self.volumes.get(chosen)
    }

    /// 条目在卷内的 File Reference Number（NTFS FRN）；越界或未记录时为 0。
    ///
    /// 与 `volume_serial` 组成稳定身份键 `volume_serial|frn`：重命名、移动目录都不会变，
    /// 因此适合做标签/收藏这类「跟着文件走」的外部数据主键（见 `findx2-actions`）。
    #[inline]
    pub fn frn_for_entry(&self, idx: usize) -> u64 {
        self.frns.get(idx).copied().unwrap_or(0)
    }

    /// 条目所属卷的序列号；无法确定时为 0。
    ///
    /// 优先用父目录解析（对 USN 增量追加的条目也准），失败再退回区间推断。
    #[inline]
    pub fn volume_serial_for_entry(&self, idx: usize) -> u32 {
        self.volume_for_entry_by_parent(idx)
            .or_else(|| self.volume_for_entry(idx))
            .map(|v| v.volume_serial)
            .unwrap_or(0)
    }

    /// 从父目录查找条目所属的卷（适用于增量追加的条目）。
    ///
    /// 增量 Create/CreatePending 追加的条目会超出原始 first_entry_idx 范围，
    /// `volume_for_entry` 会错误地选择最后一个卷。此方法通过父目录的所属卷来推导。
    pub(crate) fn directory_for_display(&self, frn:u64, parent:u32)->Option<u32>{
        let volume=self.volume_for_dir_idx(parent)?;
        let slot=self.volume_slot_of(volume.volume_letter)?;
        self.dir_index.get_scoped(frn,slot)
    }

    pub(crate) fn volume_for_entry_by_parent(&self, idx: usize) -> Option<&VolumeState> {
        let e = self.entries.get(idx)?;

        // 对于目录条目，从 frn 查找 dir_idx
        if e.is_dir_entry() {
            let fr = self.frns.get(idx).copied().unwrap_or(0);
            if let Some(di) = self.directory_for_display(fr, e.dir_idx) {
                // 递归查找该目录的祖先，直到找到根目录
                return self.volume_for_dir_idx(di);
            }
        }

        // 对于文件条目，从 dir_idx 查找父目录
        self.volume_for_dir_idx(e.dir_idx)
    }

    /// 从目录 idx 查找所属的卷（递归向上直到找到根目录或匹配的卷）
    fn volume_for_dir_idx(&self, dir_idx:u32)->Option<&VolumeState>{
        // 2.4.x 多卷旧库的父链会坍缩到 dirs[0]（parent_idx==0 恰等于自身下标的巧合自父），
        // 有真名而非合成根；在此返回 None 让调用方（volume_for_entry_by_parent 等）退回
        // segment 兜底，保持与 2.4.x 相同的卷判定行为，避免把 D:/C: 条目全判成第一卷。
        if self.legacy_global_scope{return None;}
        let root=self.dir_root_idx(dir_idx);
        let d=self.dirs.get(root as usize)?;
        if d.parent_idx!=root && d.name_len!=0{return None;}
        if self.volumes.len()==1{return self.volumes.first();}
        self.volumes.iter().enumerate().find_map(|(slot,v)|{
            (self.dir_index.get_scoped(d.frn,slot as u32)==Some(root)).then_some(v)
        })
    }

    /// 按「条目扫描段」为每个卷推导它的根目录（不依赖 dir_index 的 scoped 映射）。
    /// 返回与 `self.volumes` 同序的根下标。
    fn roots_by_entry_segment(&self) -> Vec<Option<u32>> {
        let d = self.dirs.len();
        let mut out = vec![None; self.volumes.len()];
        let mut order: Vec<usize> = (0..self.volumes.len()).collect();
        order.sort_by_key(|&i| self.volumes[i].first_entry_idx);
        for (pos, &vi) in order.iter().enumerate() {
            let start = self.volumes[vi].first_entry_idx as usize;
            let end = order
                .get(pos + 1)
                .map(|&ni| self.volumes[ni].first_entry_idx as usize)
                .unwrap_or(self.entries.len());
            if start >= end || start >= self.entries.len() {
                continue;
            }
            let mut votes: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
            for idx in start..end.min(start.saturating_add(4096)) {
                let e = &self.entries[idx];
                if (e.dir_idx as usize) >= d {
                    continue;
                }
                let r = self.dir_root_idx(e.dir_idx);
                *votes.entry(r).or_default() += 1;
            }
            if let Some((root, _)) = votes.into_iter().max_by_key(|(_, n)| *n) {
                out[vi] = Some(root);
            }
        }
        out
    }

    /// scoped 身份表是否仍满足「每个卷的根→自己的盘符」。
    /// 伪卷（WSL）增量 apply 曾经把这张表写乱，占用页就会出现盘符错位。
    pub fn scoped_maps_consistent(&self) -> bool {
        if self.legacy_global_scope {
            return true;
        }
        let roots = self.roots_by_entry_segment();
        roots.iter().enumerate().all(|(i, r)| {
            r.is_some_and(|r| {
                self.volume_letter_u8_for_dir(r) == Some(self.volumes[i].volume_letter)
            })
        })
    }

    /// 用拓扑重新推导并重建 scoped 身份表（与加载时同一套逻辑）。
    pub fn repair_scoped_maps(&mut self) {
        self.dir_index = FrnIdxMap::with_capacity(self.dirs.len());
        self.frn_to_entry = FrnIdxMap::with_capacity(self.frns.len());
        let _ = self.rebuild_scoped_identity_maps();
    }

    /// Rebuild ephemeral identity maps, never persisted bytes. FRNs are only
    /// unique inside a volume; parent topology (not a global FRN hit) owns scope.
    pub(crate) fn rebuild_scoped_identity_maps(&mut self)->crate::Result<()> {
        if self.volumes.len()<=1{return Ok(());}
        let d=self.dirs.len();
        let roots:Vec<_>=self.dirs.iter().enumerate().filter(|(i,d)|d.parent_idx as usize==*i).map(|(i,_)|i).collect();
        // 根目录数量不能作为“是否 legacy”的唯一判据：单卷重建后旧卷根可能仍
        // 留在 dirs 里，与新根并存（数量变多），但拓扑本身已经是逐卷 scoped。
        // 只要每个卷都能找到一个根，就按新格式处理；重复/孤儿根分配给对应卷即可。
        // 卷根盘符判定必须由「条目扫描段」推导，不能依赖 dir_index 的 scoped
        // 映射：每个卷的合成根 FRN 都是 0x0005_0000_0000_0005（NTFS 根目录 FRN
        // 相同），scoped 表在加载/重建时只能看到同 key 的多个 slot，一旦 slot
        // 与卷顺序错位，D:/E: 的根就会互换——占用页把 D: 的目录挂到 E: 下，
        // 还会顺着错误的 dir_on_volume 把目录重新挂到别的父目录（根下出现
        // video.js/.transforms 这类深层名字）。这里改为：每个卷的条目扫描段
        // [first_entry_idx, next_first_entry_idx) 任取若干条，沿父链走到自父根，
        // 得到的根就是该卷的根。
        let mut root_slots: Vec<(usize,u32)> = Vec::new();
        let mut covered = vec![false; self.volumes.len()];
        let mut vol_order: Vec<usize> = (0..self.volumes.len()).collect();
        vol_order.sort_by_key(|&i| self.volumes[i].first_entry_idx);
        let mut used_roots: std::collections::HashSet<usize> = std::collections::HashSet::new();
        for (pos, &vi) in vol_order.iter().enumerate() {
            let start = self.volumes[vi].first_entry_idx as usize;
            let end = vol_order
                .get(pos + 1)
                .map(|&ni| self.volumes[ni].first_entry_idx as usize)
                .unwrap_or(self.entries.len());
            if start >= end || start >= self.entries.len() {
                continue;
            }
            // 采样而不是全扫：段内条目都属于同一卷，前 4096 条足够投票。
            let mut votes: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
            for idx in start..end.min(start.saturating_add(4096)) {
                let e = &self.entries[idx];
                if (e.dir_idx as usize) >= d { continue; }
                let r = self.dir_root_idx(e.dir_idx) as usize;
                *votes.entry(r).or_default() += 1;
            }
            let Some((root, _)) = votes.into_iter().max_by_key(|(_, n)| *n) else { continue; };
            if used_roots.contains(&root) || !roots.contains(&root) { continue; }
            used_roots.insert(root);
            covered[vi] = true;
            root_slots.push((root, vi as u32));
        }
        if !covered.iter().all(|c| *c) {
            // dir_index 的 scoped 映射可能漏掉某个 fresh 卷根；按“未使用的根”
            // 兜底分配（从后往前，merge 时 fresh 卷根在后面）。只要根数量够，
            // 就不再判成 legacy，避免每次启动都重跑全量升级。
            let mut used: std::collections::HashSet<usize> =
                root_slots.iter().map(|(r, _)| *r).collect();
            let mut missing: Vec<usize> = covered
                .iter()
                .enumerate()
                .filter(|(_, c)| !**c)
                .map(|(i, _)| i)
                .collect();
            for &root in roots.iter().rev() {
                if missing.is_empty() {
                    break;
                }
                if used.contains(&root) {
                    continue;
                }
                let slot = missing.remove(0) as u32;
                root_slots.push((root, slot));
                covered[slot as usize] = true;
                used.insert(root);
            }
        }
        if !covered.iter().all(|c| *c) {
            // 2.4.x 及更早的多卷库没有自父卷根：顶层目录 parent_idx==0 哨兵（0 同时是 dirs[0]
            // 的真实下标，无法与「dirs[0] 的子目录」区分），卷根是建库条目而不在 dirs 表；且
            // 历史卷重建（remove_volume_entries + 追加合并）会让 first_entry_idx 扫描段与目录表
            // 错位——本机实测 131 万目录的 2.4.10 库：唯一「自父根」是 dirs[0] 的下标巧合，
            // 跨段共享目录 3.8 万、父链走不到任何根的目录 67 万，拓扑 / 段落推导均不可靠。
            // 此时退回 2.4.x 全局表语义：加载器已按 slot 0 建好 dir_index / frn_to_entry
            // （push_unsorted 即 slot 0，与「compatibility imports」同一约定），保持原样并置
            // legacy_global_scope，让 entry_on_volume / dir_on_volume 直通 slot 0、跳过依赖
            // 脏扫描段的所属卷校验。跨卷 FRN 撞号与 2.4.x 同概率（实测可用多年）；
            // scope 本就是加载期临时数据，新引擎写出的库（merge +dir_base 产生自父根）仍走
            // 下方严格路径，互不影响。
            self.legacy_global_scope=true;
            crate::progress!("多卷旧版索引：身份表按 2.4.x 全局模式挂载（slot 0，无逐卷 scope）");
            return Ok(());
        }
        self.legacy_global_scope=false;
        let mut scopes=vec![u32::MAX;self.dirs.len()];
        for &(root,slot) in &root_slots { scopes[root]=slot; }
        // 重复/孤儿根没有 scoped 映射时归到 slot 0，避免后续祖先传播越界。
        for &root in &roots { if scopes[root]==u32::MAX { scopes[root]=0; } }
        for start in 0..self.dirs.len(){
            let mut at=start;let mut trail=Vec::new();
            while scopes.get(at).copied()==Some(u32::MAX){
                if trail.len()>=self.dirs.len(){return Err(crate::Error::Persist("cyclic multi-volume parent identity".into()));}
                trail.push(at);at=self.dirs[at].parent_idx as usize;
            }
            let slot=*scopes.get(at).ok_or_else(||crate::Error::Persist("multi-volume parent outside directory table".into()))?;
            for i in trail{scopes[i]=slot;}
        }
        let mut dirs=FrnIdxMap::with_capacity(self.dirs.len());
        for(i,d)in self.dirs.iter().enumerate(){dirs.push_unsorted_on(d.frn,i as u32,scopes[i]);}
        dirs.finalize_build();
        let mut entries=FrnIdxMap::with_capacity(self.frns.len());
        for(i,&frn)in self.frns.iter().enumerate(){if frn==0{continue;}
            let e=self.entries.get(i).ok_or_else(||crate::Error::Persist("FRN outside entry table".into()))?;
            let slot=*scopes.get(e.dir_idx as usize).ok_or_else(||crate::Error::Persist("entry parent outside directory table".into()))?;
            entries.push_unsorted_on(frn,i as u32,slot);
        }
        entries.finalize_build();self.dir_index=dirs;self.frn_to_entry=entries;Ok(())
    }

    /// 仅当 `entry_idx` 落在某卷的扫描段 `[first, next_first)` 时返回该卷。
    /// 最后一卷没有 next_first：不在这里匹配（避免把增量条目误判进最后一卷），
    /// 由调用方继续沿父链走到卷根再用 [`Self::volume_for_entry`]。
    fn volume_for_entry_in_scan_segment(&self, entry_idx: u32) -> Option<&VolumeState> {
        if self.volumes.is_empty() {
            return None;
        }
        let mut order: Vec<usize> = (0..self.volumes.len()).collect();
        order.sort_by_key(|&i| self.volumes[i].first_entry_idx);
        for (pos, &vi) in order.iter().enumerate() {
            let start = self.volumes[vi].first_entry_idx;
            let end = order
                .get(pos + 1)
                .map(|&ni| self.volumes[ni].first_entry_idx);
            match end {
                Some(end) if entry_idx >= start && entry_idx < end => {
                    return self.volumes.get(vi);
                }
                // 最后一段：跳过，迫使向上走到卷根
                None => return None,
                _ => {}
            }
        }
        None
    }

    /// 按 `VolumeState.first_entry_idx` 段选择盘符（多卷合并索引）。
    pub fn volume_letter_for_entry(&self, idx: usize) -> char {
        self.volume_for_entry(idx)
            .map(|v| {
                if v.volume_letter == 0 {
                    'C'
                } else {
                    (v.volume_letter as char).to_ascii_uppercase()
                }
            })
            .unwrap_or('C')
    }

    /// 条目完整小写路径（含卷前缀），供排除规则与 `path:` 过滤。
    pub fn entry_full_path_lower(&self, idx: usize) -> String {
        // 对于增量追加的条目，使用基于父目录的卷查找
        let Some(vol) = self
            .volume_for_entry_by_parent(idx)
            .or_else(|| self.volume_for_entry(idx))
        else {
            return String::new();
        };
        let Some(e) = self.entries.get(idx) else {
            return String::new();
        };
        let name_lc = std::str::from_utf8(self.name_bytes(e))
            .unwrap_or("")
            .to_ascii_lowercase();
        if e.is_dir_entry() {
            let fr = self.frns.get(idx).copied().unwrap_or(0);
            if let Some(di) = self.directory_for_display(fr, e.dir_idx) {
                let dir = self.resolve_dir_path_lower(di);
                return compose_volume_dir_path(vol, dir.as_ref()).to_ascii_lowercase();
            }
        }
        let dir = self.resolve_dir_path_lower(e.dir_idx);
        let mut full = compose_volume_dir_path(vol, dir.as_ref());
        let sep = vol.path_sep_byte() as char;
        if !full.ends_with(sep) && !full.is_empty() {
            full.push(sep);
        }
        full.push_str(&name_lc);
        full.to_ascii_lowercase()
    }

    /// 重建 `C:\path\file` 或 Unix `/prefix/path/file` 显示路径
    pub fn entry_display_path(&self, idx: usize) -> crate::Result<String> {
        // 对于增量追加的条目，使用基于父目录的卷查找
        let vol = self
            .volume_for_entry_by_parent(idx)
            .or_else(|| self.volume_for_entry(idx));
        let unix = vol.map(|v| v.is_unix()).unwrap_or(false);
        let letter = vol
            .map(|v| {
                if v.volume_letter == 0 {
                    'C'
                } else {
                    (v.volume_letter as char).to_ascii_uppercase()
                }
            })
            .unwrap_or('C');
        let e = self
            .entries
            .get(idx)
            .ok_or_else(|| crate::Error::Platform("条目下标越界".into()))?;
        let name = self.name_str(e)?.to_string();
        if unix {
            let prefix = vol.map(|v| v.root_prefix.as_str()).unwrap_or("/");
            if e.is_dir_entry() {
                let fr = self.frns.get(idx).copied().unwrap_or(0);
                if let Some(di) = self.directory_for_display(fr, e.dir_idx) {
                    // Unix 使用保留原始大小写的路径
                    let pbytes = self.build_dir_path_original_case(di);
                    if !pbytes.is_empty() {
                        let p = std::str::from_utf8(&pbytes)
                            .unwrap_or("")
                            .replace('\\', "/");
                        return Ok(join_unix_prefix(prefix, &p));
                    }
                }
                return Ok(join_unix_prefix(prefix, &name));
            }
            // Unix 文件：使用保留原始大小写的目录路径
            let pbytes = self.build_dir_path_original_case(e.dir_idx);
            let dir = if pbytes.is_empty() {
                join_unix_prefix(prefix, "")
            } else {
                join_unix_prefix(prefix, std::str::from_utf8(&pbytes).unwrap_or(""))
            };
            if dir.ends_with('/') {
                Ok(format!("{dir}{name}"))
            } else {
                Ok(format!("{dir}/{name}"))
            }
        } else if e.is_dir_entry() {
            // 关键热路径修复：原先 self.dirs.iter().position(...) 是 O(D) 线性扫描，
            // 1000 个目录 hits × 100 万 dirs ≈ 10 亿次比较 ≈ 600ms（实测「android」就被这个挡住）。
            // dir_index 已是 FRN→dirs 下标的 FxHashMap，直接 O(1) 查询即可。
            let fr = self.frns.get(idx).copied().unwrap_or(0);
            if let Some(di) = self.directory_for_display(fr, e.dir_idx) {
                let pbytes = self.resolve_dir_path_lower(di);
                if !pbytes.is_empty() {
                    // 必须走 compose_volume_dir_path：WSL 伪卷的 root_prefix 是
                    // \\wsl.localhost\\Ubuntu，不能拼成 "À:\\"。
                    return Ok(match vol {
                        Some(v) => compose_volume_dir_path(v, pbytes.as_ref()),
                        None => compose_windows_dir_path(letter, std::str::from_utf8(pbytes.as_ref())?),
                    });
                }
            }
            Ok(match vol {
                Some(v) => compose_volume_dir_path(v, name.as_bytes()),
                None => format!("{}:\\{}", letter, name),
            })
        } else {
            let pbytes = self.resolve_dir_path_lower(e.dir_idx);
            let mut full = match vol {
                Some(v) => compose_volume_dir_path(v, pbytes.as_ref()),
                None => compose_windows_dir_path(letter, std::str::from_utf8(pbytes.as_ref())?),
            };
            if !full.ends_with('\\') {
                full.push('\\');
            }
            full.push_str(&name);
            Ok(full)
        }
    }

    /// 回填元数据：更新 `size` / `mtime` / `ctime`；排序键在搜索收尾时按命中集现算，不再维护全局有序排列。
    /// 注意：调用方若处于大批量场景（overlay flush），应包在 [`IndexStore::bulk_apply`] 里，
    /// 否则每条都会进 v6 日志（几十万条记录）。
    pub fn patch_entry_metadata(
        &mut self,
        idx: usize,
        size: u64,
        mtime: u64,
        ctime: u64,
    ) -> crate::Result<()> {
        let Some(e) = self.entries.get_mut(idx) else {
            return Err(crate::Error::Platform("条目下标越界".into()));
        };
        e.size = size;
        e.mtime = filetime_to_unix_secs(mtime);
        e.ctime = filetime_to_unix_secs(ctime);
        // 回填只补 size/mtime/ctime；`allocated` 由建库扫描一次带进来，
        // 这里保留原值（0 = 仍未知），不因回填而清零。
        let (size, mtime, ctime) = (e.size, e.mtime, e.ctime);
        let allocated = self.allocated.get(idx);
        self.log_mut(Mutation::Meta {
            idx: idx as u32,
            size,
            allocated,
            mtime,
            ctime,
        });
        Ok(())
    }
}

/// 「即时小写化」结果：搜索热路径调用 [`IndexStore::name_lower_into`] 返回。
/// 短名走借用栈缓冲；超长名兜底走堆分配（极少见）。
pub enum NameLowerCow<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
}

impl<'a> std::ops::Deref for NameLowerCow<'a> {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            NameLowerCow::Borrowed(s) => s,
            NameLowerCow::Owned(v) => v.as_slice(),
        }
    }
}

/// 扩展名 8-bit 哈希（与 `ext_filter` 下标对齐）
pub fn hash_ext8(name: &str) -> u8 {
    let lower = name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    let mut h: u32 = 2166136261;
    for b in lower.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16777619);
    }
    (h & 0xff) as u8
}

/// 构建期名字 interning：重复文件名/目录名复用 `names_buf` 中同一段字节。
///
/// Windows 全盘重名率很高（node_modules 的 package.json/index.js、.git/objects、
/// winsxs 的同名组件、遍布各处的 desktop.ini/thumbs.db），8.5M 条目 × ~15B
/// （名字 + null 终止）的 `names_buf` 中相当比例是同一批名字的重复拷贝。
/// 构建时用 `名字 FxHash(u64) -> 起始 offset` 把重复名字映射回首份字节，
/// 结束后整表 drop——常驻 RSS 与 `index.bin` 体积同步缩小，运行时零开销。
///
/// 取舍：
/// - 键只存哈希不存字节，命中后回读 `names_buf` 逐字节校验；哈希碰撞
///   只会退化成重复存储（校验失败→新 offset 覆盖同 key），绝不错误共享。
/// - USN 增量路径不持有此表，新名字纯追加：增量条目量小，不值得为它
///   常驻一张哈希表。
/// - 所有名字统一 null 终止（含目录名）：同一名字无论先作为目录名还是
///   文件名写入，字节段完全一致才可共享；读取方一律按 `[offset, offset+len)`
///   切片，无代码依赖「目录名后无 null」。
struct NameInterner {
    map: FxHashMap<u64, u32>,
}

impl NameInterner {
    fn with_expected(total_names: usize) -> Self {
        let mut map = FxHashMap::default();
        map.reserve(total_names / 2 + 16);
        Self { map }
    }

    /// 把 `name`（UTF-8 字节）写入 `buf` 并 null 终止，返回起始 offset；
    /// 已存在的同字节名字直接返回首份 offset，不重复写。
    fn intern(&mut self, buf: &mut Vec<u8>, name: &[u8]) -> u32 {
        let mut h = fxhash::FxHasher::default();
        h.write(name);
        let hash = h.finish();
        if let Some(&off) = self.map.get(&hash) {
            let end = off as usize + name.len();
            if buf.get(off as usize..end) == Some(name) {
                return off;
            }
        }
        let off = buf.len() as u32;
        buf.extend_from_slice(name);
        buf.push(0);
        self.map.insert(hash, off);
        off
    }
}

pub struct IndexBuilder {
    volume_letter: u8,
    volume_serial: u32,
    usn_journal_id: u64,
    last_usn: u64,
    root_prefix: String,
    volume_id: String,
}

impl IndexBuilder {
    pub fn new(volume_letter: u8, volume_serial: u32, usn_journal_id: u64, last_usn: u64) -> Self {
        let c = volume_letter as char;
        Self {
            volume_letter,
            volume_serial,
            usn_journal_id,
            last_usn,
            root_prefix: if volume_letter != 0 {
                format!("{}:\\", c)
            } else {
                String::new()
            },
            volume_id: if volume_letter != 0 {
                format!("{}", c.to_ascii_uppercase())
            } else {
                String::new()
            },
        }
    }

    pub fn with_unix_volume(
        mut self,
        volume_id: impl Into<String>,
        root_prefix: impl Into<String>,
    ) -> Self {
        self.volume_letter = 0;
        self.volume_id = volume_id.into();
        self.root_prefix = root_prefix.into();
        self
    }

    pub fn with_watch_cursor(mut self, watch_gen: u64, watch_cursor: u64) -> Self {
        self.usn_journal_id = watch_gen;
        self.last_usn = watch_cursor;
        self
    }

    /// 从 `RawEntry` 列表构建索引（单卷简化版：假定 `parent_id` 已能解析为目录 FRN）
    ///
    /// `metadata_ready`：快速建库传 `false`（条目中 size/mtime 可能为占位）；全量扫描传 `true`。
    pub fn build_from_raw(
        &self,
        files: Vec<RawEntry>,
        dirs: Vec<RawEntry>,
        metadata_ready: bool,
    ) -> crate::Result<IndexStore> {
        // `scan_volume` 已将目录放入 `dirs`，`files` 中均为文件；勿再 filter 全表计数，否则百万级会先卡数秒且无日志。
        let dir_count = dirs.len();
        let file_count = files.len();
        crate::progress!(
            "索引：目录 {}、文件 {}，拓扑与父链 …（路径不物化，与 Everything 一致）",
            dir_count,
            file_count
        );
        let _ = std::io::stderr().flush();

        let mut names_buf: Vec<u8> = Vec::new();
        // 名字 interning：重复名字共享同段字节，构建结束整表 drop（见 `NameInterner` 注释）。
        let mut interner = NameInterner::with_expected(dir_count + file_count);
        let mut dir_entries: Vec<DirEntry> = Vec::new();
        // BFS 阶段需要按 frn 反查父 idx：临时用 hashbrown，BFS 结束后立刻转换为
        // 紧凑的 sorted FrnIdxMap 释放内存。1.25M 目录 × 24B ≈ 30MB 是临时峰值，可接受。
        let mut dir_index_build: FxHashMap<u64, u32> = FxHashMap::default();
        dir_index_build.reserve(dir_count.saturating_mul(2).max(16));

        // 目录：父目录晚到等候表（W8）。乱序 MFT 中父 FRN 晚到时先挂起，父到达后
        // 重链；末尾缺失父 / 环按最小 FRN 断环挂根，绝不因个别坏条目让整卷失败。
        // 重解析点集合：DirEntry 本身不存属性（固定布局要落盘），这里先摘出来，
        // 组装目录条目时给 FileEntry 打 ATTR_REPARSE。junction 数量很少。
        // 只有「没有子目录的 reparse 目录」才当 junction：MFT 枚举不会跨 junction，
        // 真 junction 在索引里是空目录；而 OneDrive/云占位目录同样带 reparse 位，
        // 但它们的子项就在下面，绝不能被当成 junction 从占用里剔除（否则整棵
        // OneDrive 的几十 GB 会凭空消失）。
        let reparse_candidates: HashSet<u64> = dirs
            .iter()
            .filter(|d| d.attrs & 0x400 != 0)
            .map(|d| d.file_id)
            .collect();
        let reparse_dirs: HashSet<u64> = {
            let parents: HashSet<u64> = dirs
                .iter()
                .filter(|d| d.parent_id != 0)
                .map(|d| d.parent_id)
                .collect();
            reparse_candidates
                .iter()
                .copied()
                .filter(|frn| !parents.contains(frn))
                .collect()
        };
        let mut wait = crate::parent_wait::ParentWaitTable::with_capacity(dirs.len());
        for d in &dirs {
            wait.insert(d.file_id, d.parent_id);
        }
        let topo = wait.resolve();
        if topo.stats.orphans > 0 || topo.stats.cycle_breaks > 0 || topo.stats.reattached > 0 {
            crate::progress!(
                "索引：父链等候表重链 {} 条 / 孤儿挂根 {} 条 / 断环 {} 条 / 重复 FRN {} 条",
                topo.stats.reattached,
                topo.stats.orphans,
                topo.stats.cycle_breaks,
                topo.stats.duplicates
            );
        }
        let mut dirs_by_idx: Vec<Option<RawEntry>> = dirs.into_iter().map(Some).collect();
        let mut orig_to_pos: Vec<u32> = vec![u32::MAX; dirs_by_idx.len()];
        let mut topo_done: u64 = 0;
        for (pos, &orig) in topo.order.iter().enumerate() {
            topo_done += 1;
            if topo_done % 100_000 == 0 {
                crate::progress!("索引：目录拓扑 {}/{} …", topo_done, dir_count);
                let _ = std::io::stderr().flush();
            }
            let Some(d) = dirs_by_idx[orig].take() else {
                continue;
            };
            let parent_idx = match topo.parent[pos] {
                Some(parent_orig) => {
                    let p = orig_to_pos[parent_orig];
                    if p == u32::MAX {
                        return Err(crate::Error::Platform(
                            "目录拓扑：父目录应在子目录之前（内部错误）".into(),
                        ));
                    }
                    p
                }
                None => 0u32,
            };
            let name_off = interner.intern(&mut names_buf, d.name.as_bytes());
            let idx = dir_entries.len() as u32;
            orig_to_pos[orig] = idx;
            dir_index_build.insert(d.file_id, idx);
            dir_entries.push(DirEntry {
                frn: d.file_id,
                parent_idx,
                name_offset: name_off,
                name_len: d.name.len() as u16,
            });
        }
        if dir_entries.len() != dir_count {
            return Err(crate::Error::Platform(
                "目录拓扑未覆盖全部条目（内部错误）".into(),
            ));
        }

        // 不物化整卷目录路径（与 Everything：仅存 FRN/父链 + 短名；path 过滤在查询时按需解析，见 `resolve_dir_path_lower`）。
        let dir_paths_buf: Vec<u8> = Vec::new();
        let dir_path_ranges: Vec<(u32, u32)> = vec![(0, 0); dir_entries.len()];

        let first_entry_idx = 0u32;
        let mut entries: Vec<FileEntry> = Vec::new();
        let mut frns: Vec<u64> = Vec::new();
        // v8：物理占用独立成列（与 entries 对齐；落盘 allocated.dat）。
        let mut allocations: Vec<u64> = Vec::new();

        crate::progress!("索引：组装文件与目录条目 …");
        let _ = std::io::stderr().flush();

        let mut assembled_files: u64 = 0;
        for f in files {
            if f.is_dir {
                continue;
            }
            assembled_files += 1;
            if assembled_files % 300_000 == 0 {
                crate::progress!("索引：组装文件 {} / {} …", assembled_files, file_count);
                let _ = std::io::stderr().flush();
            }
            let name_off = interner.intern(&mut names_buf, f.name.as_bytes());
            let dir_idx = dir_index_build.get(&f.parent_id).copied().unwrap_or(0);
            let eh = hash_ext8(&f.name);
            // 文件 attrs：`pack_attrs_from_windows_file` 处理 READONLY/ARCHIVE 与内部位冲突，见 `FileEntry` 上注释。
            let mut attrs = FileEntry::pack_attrs_from_windows_file(f.attrs);
            if f.attrs & 0x400 != 0 {
                attrs |= FileEntry::ATTR_REPARSE;
            }
            attrs |= (eh as u32) << 8;
            entries.push(FileEntry {
                size: f.size,
                mtime: filetime_to_unix_secs(f.mtime),
                ctime: filetime_to_unix_secs(f.ctime),
                name_offset: name_off,
                dir_idx,
                attrs,
                n_len: f.name.len() as u16,
                _pad: 0,
            });
            // 物理占用从扫描层一路带进来（`mft_extents` 读 `$DATA` +0x28 /
            // `nt_dir_query` 读 `AllocationSize`）。v8 起它进独立列 —— 曾写成 0
            // 导致建库产物物理占用恒空、磁盘清理整条链路失效，这里必须原样传递。
            allocations.push(f.allocated);
            frns.push(f.file_id);
        }

        // 目录名也可检索（`folder:` / 与 Everything 行为对齐）
        for d in &dir_entries {
            let name_len = d.name_len as usize;
            let eh = hash_ext8(
                std::str::from_utf8(
                    &names_buf[d.name_offset as usize..d.name_offset as usize + name_len],
                )
                .unwrap_or(""),
            );
            let mut attrs = FileEntry::ATTR_IS_DIR | ((eh as u32) << 8);
            if reparse_dirs.contains(&d.frn) {
                attrs |= FileEntry::ATTR_REPARSE;
            }
            entries.push(FileEntry {
                size: 0,
                mtime: 0,
                ctime: 0,
                name_offset: d.name_offset,
                dir_idx: d.parent_idx,
                attrs,
                n_len: d.name_len,
                _pad: 0,
            });
            allocations.push(0);
            frns.push(d.frn);
        }

        // 去重统计 + 释放：去重表只活在构建期，此后常驻 RSS 不含任何哈希开销。
        let total_name_writes = dir_count + assembled_files as usize;
        let unique_names = interner.map.len();
        drop(interner);
        crate::progress!(
            "索引：名字去重 {} → {} 段（names_buf {:.1} MB）…",
            total_name_writes,
            unique_names,
            names_buf.len() as f64 / 1048576.0
        );
        let _ = std::io::stderr().flush();

        crate::progress!("索引：FRN→条目映射（{} 条）…", frns.len());
        let _ = std::io::stderr().flush();

        // 紧凑 sorted Vec：O(N log N) 一次排序代替 N 次 hash insert，
        // 内存从 ~24B/项（hashbrown 控制位 + 50% 装填冗余 + 2x 预分配）降到 12B/项。
        // 8.5M 条目实测能省 ~100 MB 常驻 RSS。
        let mut frn_to_entry: FrnIdxMap = FrnIdxMap::with_capacity(frns.len());
        let n_frn = frns.len();
        for (i, frn) in frns.iter().enumerate() {
            if i > 0 && i % 1_000_000 == 0 {
                crate::progress!("索引：FRN→条目映射 push {}/{} …", i, n_frn);
                let _ = std::io::stderr().flush();
            }
            frn_to_entry.push_unsorted(*frn, i as u32);
        }
        crate::progress!("索引：FRN→条目映射 排序去重（{} 条）…", n_frn);
        let _ = std::io::stderr().flush();
        frn_to_entry.finalize_build();

        crate::progress!("索引：扩展名桶 …");
        let _ = std::io::stderr().flush();

        let n_entries = entries.len();
        // 先按哈希分桶（两遍：计数预分配 + 填入），再并行 sort + from_sorted_iter，比逐条 insert 进 Roaring 更快。
        let mut ext_counts = [0usize; 256];
        for e in entries.iter() {
            ext_counts[e.ext_hash_u8() as usize] += 1;
        }
        let mut ext_buckets: Vec<Vec<u32>> =
            ext_counts.iter().map(|&c| Vec::with_capacity(c)).collect();
        for (i, e) in entries.iter().enumerate() {
            if i > 0 && i % 500_000 == 0 {
                crate::progress!("索引：扩展名桶 {}/{} …", i, n_entries);
                let _ = std::io::stderr().flush();
            }
            let h = e.ext_hash_u8() as usize;
            ext_buckets[h].push(i as u32);
        }
        let ext_vec: Vec<Option<RoaringBitmap>> = ext_buckets
            .into_par_iter()
            .map(|mut ids| {
                if ids.is_empty() {
                    None
                } else {
                    ids.sort_unstable();
                    Some(
                        RoaringBitmap::from_sorted_iter(ids.into_iter())
                            .expect("ext bucket sorted unique indices"),
                    )
                }
            })
            .collect();
        let ext_filter: [Option<RoaringBitmap>; 256] = ext_vec
            .try_into()
            .map_err(|_| crate::Error::Platform("扩展名桶数量异常".into()))?;

        // size/mtime/ctime 排序键由 `SearchEngine::finalize_hits` 对命中集现算；不再维护全局有序排列。
        crate::progress!(
            "索引：已跳过全量预排序（{} 条），排序在查询时按命中集计算",
            entries.len()
        );
        let _ = std::io::stderr().flush();

        let volumes = vec![VolumeState {
            volume_letter: self.volume_letter,
            volume_serial: self.volume_serial,
            usn_journal_id: self.usn_journal_id,
            last_usn: self.last_usn,
            first_entry_idx,
            root_prefix: self.root_prefix.clone(),
            volume_id: self.volume_id.clone(),
        }];

        // BFS 临时表 → 紧凑 sorted FrnIdxMap；hashbrown 在这里立刻释放。
        let mut dir_index = FrnIdxMap::with_capacity(dir_index_build.len());
        for (k, v) in dir_index_build.drain() {
            dir_index.push_unsorted(k, v);
        }
        dir_index.finalize_build();
        drop(dir_index_build);

        let (name_starts, name_traits) = scan_name_tables(&names_buf);
        let mut store = IndexStore {
            names_buf: names_buf.into(),
            name_starts: name_starts.into(),
            name_traits: name_traits.into(),
            entries: entries.into(),
            allocated: crate::AllocCol::from_vec(allocations),
            dirs: dir_entries.into(),
            dir_index,
            dir_paths_buf: dir_paths_buf.into(),
            dir_path_ranges: dir_path_ranges.into(),
            volumes,
            ext_filter,
            deleted: RoaringBitmap::new(),
            policy_excluded: RoaringBitmap::new(),
            frns: frns.into(),
            frn_to_entry,
            metadata_ready,
            trigram: None,
            tri_pending: RoaringBitmap::new(),
            cjk_names: RoaringBitmap::new(),
            excluded_dirs: Vec::new(),
            policy: findx2_policy::IndexPolicy::default(),
            matcher: None,
            mutation_log: None,
            legacy_global_scope: false,
             allocated_ready: true,
        };
        store.rebuild_cjk_bitmap();
        Ok(store)
    }
}

/// 将多卷各自构建的 [`IndexStore`] 合并为单库（`volumes` 保留多段；`first_entry_idx` 重算）。
pub fn merge_index_stores(stores: Vec<IndexStore>) -> crate::Result<IndexStore> {
    if stores.is_empty() {
        return Err(crate::Error::Platform(
            "merge_index_stores: 至少需要一卷".into(),
        ));
    }
    if stores.len() == 1 {
        return Ok(stores.into_iter().next().expect("len checked"));
    }

    // 是否还有 2.4.x 旧拓扑参与：drain 之前取，用于决定合并后是否继续置 legacy。
    let stores_had_legacy = stores.iter().any(|s| s.legacy_global_scope);
    let metadata_ready = stores.iter().all(|s| s.metadata_ready);
    // 物理占用就绪位同样取 AND：任一卷没有 allocated 就不能说整库有。
    let allocated_ready = stores.iter().all(|s| s.allocated_ready);

    let mut merged_names: Vec<u8> = Vec::new();
    let mut merged_name_starts: Vec<u32> = Vec::new();
    let mut merged_name_traits: Vec<u8> = Vec::new();
    let mut merged_dirs: Vec<DirEntry> = Vec::new();
    let mut merged_entries: Vec<FileEntry> = Vec::new();
    let mut merged_allocations: Vec<u64> = Vec::new();
    let mut merged_frns: Vec<u64> = Vec::new();
    let mut merged_dir_paths_buf: Vec<u8> = Vec::new();
    let mut merged_dir_path_ranges: Vec<(u32, u32)> = Vec::new();
    let mut merged_volumes: Vec<VolumeState> = Vec::new();
    let mut merged_deleted: RoaringBitmap = RoaringBitmap::new();
    let mut merged_policy_excluded: RoaringBitmap = RoaringBitmap::new();
    let mut dir_index: FrnIdxMap = FrnIdxMap::default();
    let mut frn_to_entry: FrnIdxMap = FrnIdxMap::default();

    let mut entry_base: u32 = 0;
    let mut dir_base: u32 = 0;

    for mut store in stores {
        let names_shift = merged_names.len() as u32;
        let n_dirs = store.dirs.len();
        let n_entries = store.entries.len();

        let dp_shift = merged_dir_paths_buf.len() as u32;
        merged_dir_paths_buf.extend(store.dir_paths_buf.drain(..));
        // 名字表对齐性兜底：万一某卷表缺失 / 长度不符，先按其 names_buf 整表重建（此时 names_buf 尚未 drain）。
        if store.name_starts.len() != store.name_traits.len()
            || (store.name_starts.is_empty() && !store.names_buf.is_empty())
        {
            store.rebuild_name_tables();
        }
        merged_names.extend(store.names_buf.drain(..));
        merged_name_starts.extend(
            store.name_starts.drain(..).map(|o| o.saturating_add(names_shift)),
        );
        merged_name_traits.extend(store.name_traits.drain(..));

        if store.dir_path_ranges.len() != store.dirs.len() {
            return Err(crate::Error::Platform(
                "合并失败：dir_path_ranges 与 dirs 长度不一致".into(),
            ));
        }
        for (mut d, (a, b)) in store.dirs.drain(..).zip(store.dir_path_ranges.drain(..)) {
            d.name_offset = d.name_offset.saturating_add(names_shift);
            // Root 0 and children of root 0 are indexes too, not cross-volume sentinels.
            d.parent_idx = d.parent_idx.saturating_add(dir_base);
            merged_dirs.push(d);
            merged_dir_path_ranges.push(if b > 0 {
                (a.saturating_add(dp_shift), b)
            } else {
                (0, 0)
            });
        }

        for mut e in store.entries.drain(..) {
            e.name_offset = e.name_offset.saturating_add(names_shift);
            e.dir_idx = e.dir_idx.saturating_add(dir_base);
            merged_entries.push(e);
        }
        // 物理占用列随条目一起拼接（长度必须与 entries 对齐）。
        let col = std::mem::replace(&mut store.allocated, crate::AllocCol::new()).into_vec();
        merged_allocations.extend(col);
        if merged_allocations.len() < merged_entries.len() {
            merged_allocations.resize(merged_entries.len(), 0);
        }

        merged_frns.extend(store.frns.drain(..));

        let vol_start = merged_volumes.len() as u32;
        for (k, v, slot) in store.dir_index.drain_scoped() {
            dir_index.push_unsorted_on(k, v.saturating_add(dir_base), vol_start.saturating_add(slot));
        }

        for (k, v, slot) in store.frn_to_entry.drain_scoped() {
            frn_to_entry.push_unsorted_on(k, v.saturating_add(entry_base), vol_start.saturating_add(slot));
        }

        for idx in store.deleted.into_iter() {
            merged_deleted.insert(idx.saturating_add(entry_base));
        }
        for idx in store.policy_excluded.into_iter() {
            merged_policy_excluded.insert(idx.saturating_add(entry_base));
        }

        for mut v in store.volumes.drain(..) {
            v.first_entry_idx = v.first_entry_idx.saturating_add(entry_base);
            merged_volumes.push(v);
        }

        dir_base = dir_base.saturating_add(n_dirs as u32);
        entry_base = entry_base.saturating_add(n_entries as u32);
    }

    debug_assert_eq!(merged_frns.len(), merged_entries.len());

    let n_entries = merged_entries.len();
    let mut ext_counts = [0usize; 256];
    for e in merged_entries.iter() {
        ext_counts[e.ext_hash_u8() as usize] += 1;
    }
    let mut ext_buckets: Vec<Vec<u32>> =
        ext_counts.iter().map(|&c| Vec::with_capacity(c)).collect();
    for (i, e) in merged_entries.iter().enumerate() {
        ext_buckets[e.ext_hash_u8() as usize].push(i as u32);
    }
    let ext_vec: Vec<Option<RoaringBitmap>> = ext_buckets
        .into_par_iter()
        .map(|mut ids| {
            if ids.is_empty() {
                None
            } else {
                ids.sort_unstable();
                Some(
                    RoaringBitmap::from_sorted_iter(ids.into_iter())
                        .expect("merge ext bucket sorted"),
                )
            }
        })
        .collect();
    let ext_filter: [Option<RoaringBitmap>; 256] = ext_vec
        .try_into()
        .map_err(|_| crate::Error::Platform("扩展名桶数量异常".into()))?;

    let _ = n_entries;

    // 各 store 的 sorted 段已被 push_unsorted 拼接，这里整体 sort+dedup 一次。
    dir_index.finalize_build();
    frn_to_entry.finalize_build();

    // 新格式每卷恰好一个自父根；根数少于卷数说明还有 legacy 目录坍缩在
    // dirs[0] 的「下标巧合根」下。此时必须继续置 legacy_global_scope，否则
    // remove_volume_entries 走父链判卷——旧卷条目全坍缩到同一个根，摘 D: 时
    // 会把 C: 的旧数据一起删光（实测：三卷 legacy 库逐卷升级，第二卷摘空第三卷）。
    let self_parent_roots = merged_dirs
        .iter()
        .enumerate()
        .filter(|(i, d)| d.parent_idx as usize == *i)
        .count();
    let legacy_global_scope = stores_had_legacy && self_parent_roots < merged_volumes.len();

    let mut store = IndexStore {
        names_buf: merged_names.into(),
        name_starts: merged_name_starts.into(),
        name_traits: merged_name_traits.into(),
        entries: merged_entries.into(),
        allocated: crate::AllocCol::from_vec(merged_allocations),
        dirs: merged_dirs.into(),
        dir_index,
        dir_paths_buf: merged_dir_paths_buf.into(),
        dir_path_ranges: merged_dir_path_ranges.into(),
        volumes: merged_volumes,
        ext_filter,
        deleted: merged_deleted,
        policy_excluded: merged_policy_excluded,
        frns: merged_frns.into(),
        frn_to_entry,
        metadata_ready,
        trigram: None,
        tri_pending: RoaringBitmap::new(),
        cjk_names: RoaringBitmap::new(),
        excluded_dirs: Vec::new(),
        policy: findx2_policy::IndexPolicy::default(),
        matcher: None,
        mutation_log: None,
        legacy_global_scope,
         allocated_ready,
    };
    store.rebuild_cjk_bitmap();
    Ok(store)
}

#[cfg(test)]
#[cfg(test)]
mod allocated_propagation_tests {
    use super::*;

    fn raw(id: u64, parent: u64, name: &str, size: u64, allocated: u64) -> RawEntry {
        RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name: name.into(),
            size,
            allocated,
            mtime: 0,
            ctime: 0,
            attrs: 0,
            is_dir: false,
        }
    }

    fn dir_raw(id: u64, parent: u64, name: &str) -> RawEntry {
        RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name: name.into(),
            size: 0,
            allocated: 0,
            mtime: 0,
            ctime: 0,
            attrs: 0x10,
            is_dir: true,
        }
    }

    /// **物理占用必须从扫描层一路带到索引里。**
    ///
    /// 这条守着本轮最隐蔽的缺陷：`build_from_raw` 里曾经写成 `allocated: 0`
    /// （批量补字段时只求编译通过），导致扫描层辛苦采到的 AllocatedSize
    /// 在最后一步被整条丢弃 —— 建库产物里 `allocated` 恒为 0，
    /// 磁盘清理建议整条链路失效，而且任何上层测试都发现不了。
    #[test]
    fn build_from_raw_carries_allocated_from_scan_layer() {
        let dirs = vec![dir_raw(100, 0, "root")];
        // 稀疏文件：逻辑 10 GB，物理只占 1 MB
        let files = vec![raw(1, 100, "sparse.iso", 10 * 1024 * 1024 * 1024, 1024 * 1024)];
        let store = IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files, dirs, true)
            .unwrap();
        let (idx, e) = store
            .entries
            .iter()
            .enumerate()
            .find(|(_, e)| !e.is_dir_entry())
            .expect("file entry");
        assert_eq!(e.size, 10 * 1024 * 1024 * 1024, "逻辑大小");
        assert_eq!(
            store.allocated.get(idx),
            1024 * 1024,
            "物理占用必须原样进索引；为 0 说明 build_from_raw 又丢字段了"
        );
    }

    /// 目录条目没有独立 `$DATA` 簇，`allocated` 应为 0（不是把目录大小当占用）。
    #[test]
    fn directory_entries_have_no_allocated() {
        let dirs = vec![dir_raw(100, 0, "root")];
        let files = vec![raw(1, 100, "a.txt", 100, 4096)];
        let store = IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files, dirs, true)
            .unwrap();
        for (i, e) in store.entries.iter().enumerate().filter(|(_, e)| e.is_dir_entry()) {
            let _ = e;
            assert_eq!(store.allocated.get(i), 0, "目录不该有物理占用");
        }
    }

    /// 簇对齐语义：小于 1 簇的文件，物理占用按 1 簇算（由扫描层给出），
    /// 索引只是原样承载，不做二次换算。
    #[test]
    fn sub_cluster_file_keeps_scan_layer_allocation() {
        let dirs = vec![dir_raw(100, 0, "root")];
        let files = vec![raw(1, 100, "tiny.txt", 2560, 4096)];
        let store = IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files, dirs, true)
            .unwrap();
        let (idx, e) = store.entries.iter().enumerate().find(|(_, e)| !e.is_dir_entry()).unwrap();
        assert_eq!(e.size, 2560);
        assert_eq!(store.allocated.get(idx), 4096, "索引原样承载扫描层的簇对齐结果");
    }

    /// 压缩重排条目下标时，`allocated` 列必须跟着同一次重排走，否则物理占用
    /// 会挪到别的文件上（占用页/磁盘清理/排序全部失真）。
    #[test]
    fn compaction_remaps_allocated_column_with_entries() {
        let dirs = vec![dir_raw(100, 0, "root")];
        let files = vec![
            raw(1, 100, "dead.txt", 10, 4096),
            raw(2, 100, "keep-a.txt", 20, 8192),
            raw(3, 100, "keep-b.txt", 30, 12288),
        ];
        let mut store = IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files, dirs, true)
            .unwrap();
        let find = |s: &IndexStore, name: &[u8]| {
            s.entries
                .iter()
                .enumerate()
                .find(|(_, e)| s.name_bytes(e) == name)
                .map(|(i, _)| i)
        };
        let dead = find(&store, b"dead.txt").expect("dead file entry");
        store.delete_entry(dead as u32);
        let removed = store.compact_tombstones();
        assert_eq!(removed, 1);
        assert_eq!(store.allocated.len(), store.entries.len(), "allocated 与 entries 必须等长");
        for (name, size, allocated) in [
            (&b"keep-a.txt"[..], 20u64, 8192u64),
            (&b"keep-b.txt"[..], 30u64, 12288u64),
        ] {
            let idx = find(&store, name).expect("surviving entry");
            assert_eq!(store.entries[idx].size, size);
            assert_eq!(store.allocated.get(idx), allocated, "物理占用跟随原条目重排");
        }
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    fn raw(id: u64, parent: u64, name: &str, dir: bool) -> RawEntry {
        RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name: name.into(),
            size: if dir { 0 } else { 10 },
allocated: 0,
            mtime: 0,
            ctime: 0,
            attrs: if dir { 0x10 } else { 0 },
            is_dir: dir,
        }
    }

    fn fixture() -> IndexStore {
        IndexBuilder::new(b'C', 1, 7, 10)
            .build_from_raw(
                vec![raw(20, 4, "a.txt", false)],
                vec![
                    raw(1, 0, "root", true),
                    raw(2, 1, "projects", true),
                    raw(3, 2, "target", true),
                    raw(4, 3, "debug", true),
                ],
                true,
            )
            .unwrap()
    }

    #[test]
    fn apply_policy_marks_and_revives_only_policy_tombstones() {
        let mut store = fixture();
        let idx = *store.frn_to_entry.get(&20).unwrap();
        let policy = findx2_policy::IndexPolicy {
            rules: vec![findx2_policy::ExcludeRule {
                id: "test".into(),
                pattern: findx2_policy::RulePattern::Glob {
                    base: findx2_policy::Base::AllVolumes,
                    pattern: r"**\target\debug\**".into(),
                },
                scopes: findx2_policy::Scopes::ALL,
                source: findx2_policy::RuleSource::User,
                enabled: true,
                note: String::new(),
            }],
            ..findx2_policy::IndexPolicy::default()
        };
        store.set_policy(policy).unwrap();
        // `dir/**` also matches the directory entry itself, so `debug` + `a.txt`.
        assert_eq!(
            store.mark_excluded_entries_for_scope(findx2_policy::Scope::FileIndex),
            2
        );
        // 新语义：策略排除**不是**删除。文件还在磁盘上，只是搜索时隐藏。
        // 这条区分是占用统计能覆盖全盘的前提 —— 打成 deleted 会让
        // Windows、node_modules 等整片目录从占用里消失
        //（本机实测：索引只覆盖 193 GB / 磁盘实占 890 GB）。
        assert!(
            !store.entries[idx as usize].is_deleted(),
            "策略排除不能置 ATTR_DELETED，否则占用统计会漏掉整片目录"
        );
        assert_eq!(
            store.entries[idx as usize].attrs & FileEntry::ATTR_POLICY_EXCLUDED,
            FileEntry::ATTR_POLICY_EXCLUDED
        );
        assert!(
            store.policy_excluded.contains(idx),
            "搜索侧靠这个位图过滤，必须同步维护"
        );
        assert!(
            !store.deleted.contains(idx),
            "deleted 位图只记真删除，策略排除不得混入"
        );

        store
            .apply_policy(findx2_policy::IndexPolicy::default())
            .unwrap();
        assert!(!store.entries[idx as usize].is_deleted());
        assert!(
            !store.policy_excluded.contains(idx),
            "策略放行后必须从排除位图移除，否则搜索仍看不到"
        );
        assert_eq!(
            store.entries[idx as usize].attrs & FileEntry::ATTR_POLICY_EXCLUDED,
            0
        );
    }

    #[test]
    fn content_only_rule_keeps_file_index_but_reports_content_delta() {
        let mut store = fixture();
        let idx = *store.frn_to_entry.get(&20).unwrap();
        let policy = findx2_policy::IndexPolicy {
            rules: vec![findx2_policy::ExcludeRule {
                id: "content-only".into(),
                pattern: findx2_policy::RulePattern::Glob {
                    base: findx2_policy::Base::AllVolumes,
                    pattern: r"**\projects\**".into(),
                },
                scopes: findx2_policy::Scopes::CONTENT_ARCHIVE,
                source: findx2_policy::RuleSource::User,
                enabled: true,
                note: String::new(),
            }],
            ..findx2_policy::IndexPolicy::default()
        };
        let delta = store.apply_policy(policy).unwrap();
        assert!(delta.file_excluded.is_empty());
        assert!(delta.content_excluded.contains(&idx));
        assert!(!store.entries[idx as usize].is_deleted());
    }

    /// 并行复核（rayon fold/reduce）必须与旧串行实现等价：增量下标升序、
    /// 同一策略重复应用无 delta（否则每次启动/每次保存策略都会重复触发内容索引搬迁）。
    #[test]
    fn apply_policy_deltas_are_ascending_and_second_pass_is_noop() {
        let mut store = fixture();
        let policy = findx2_policy::IndexPolicy {
            rules: vec![findx2_policy::ExcludeRule {
                id: "test-parallel".into(),
                pattern: findx2_policy::RulePattern::Glob {
                    base: findx2_policy::Base::AllVolumes,
                    pattern: r"**\target\debug\**".into(),
                },
                scopes: findx2_policy::Scopes::ALL,
                source: findx2_policy::RuleSource::User,
                enabled: true,
                note: String::new(),
            }],
            ..findx2_policy::IndexPolicy::default()
        };
        let first = store.apply_policy(policy.clone()).unwrap();
        assert!(!first.file_excluded.is_empty(), "首次应用应打上策略墓碑");
        for (name, list) in [
            ("file_excluded", &first.file_excluded),
            ("content_excluded", &first.content_excluded),
            ("archive_excluded", &first.archive_excluded),
        ] {
            let mut sorted = list.clone();
            sorted.sort_unstable();
            assert_eq!(list, &sorted, "{name} 必须升序（并行合并后要排序）");
        }
        let second = store.apply_policy(policy).unwrap();
        assert!(
            second.is_empty(),
            "同一策略重复应用必须无 delta，实际 {second:?}"
        );
    }

    /// 全表复核的「目录前缀快路径」必须与 `entry_display_path` 逐字节一致；
    /// 拼错一个分隔符就会让策略判定漏判/错判（例如把目录名当文件名的一部分）。
    #[test]
    fn policy_dir_prefix_fast_path_matches_display_path() {
        let store = fixture();
        let mut checked = 0;
        for idx in 0..store.entries.len() {
            let e = &store.entries[idx];
            if e.is_dir_entry() {
                continue;
            }
            let Some(prefix) = store.dir_prefix_for_policy(e.dir_idx) else {
                continue;
            };
            let name = store.name_str(e).unwrap();
            let fast = format!("{prefix}\\{name}");
            let full = store.entry_display_path(idx).unwrap();
            assert_eq!(fast, full, "条目 {idx} 快路径与前缀路径不一致");
            checked += 1;
        }
        assert!(checked > 0, "fixture 里应有可走快路径的文件条目");
    }

    /// 「只算规则差集」的跳过必须与全表复核等价：同样一组规则，一路走增量（加一条规则），
    /// 一路走全量（一次性套 8 条 → 超过 6 条阈值走全表），两者产生的 delta 与最终标记必须一致。
    #[test]
    fn policy_rule_diff_skip_matches_full_scan() {
        let mut noisy = Vec::new();
        for i in 0..7 {
            noisy.push(findx2_policy::ExcludeRule {
                id: format!("noise-{i}"),
                pattern: findx2_policy::RulePattern::Glob {
                    base: findx2_policy::Base::AllVolumes,
                    pattern: format!("**\\__never_match_{i}__\\**"),
                },
                scopes: findx2_policy::Scopes::ALL,
                source: findx2_policy::RuleSource::User,
                enabled: true,
                note: String::new(),
            });
        }
        let empty = findx2_policy::IndexPolicy {
            rules: Vec::new(),
            ..Default::default()
        };

        // 参照组：一次性套 8 条规则（>6 ⇒ 走全表复核）
        let mut full = fixture();
        full.apply_policy(empty.clone()).unwrap();
        let mut all_rules = noisy.clone();
        all_rules.push(findx2_policy::ExcludeRule {
            id: "real-prefix".into(),
            pattern: findx2_policy::RulePattern::DirPrefix {
                base: findx2_policy::Base::Absolute,
                path: r"C:\projects\target\debug".into(),
            },
            scopes: findx2_policy::Scopes::ALL,
            source: findx2_policy::RuleSource::User,
            enabled: true,
            note: String::new(),
        });
        let full_delta = full
            .apply_policy(findx2_policy::IndexPolicy {
                rules: all_rules.clone(),
                ..Default::default()
            })
            .unwrap();

        // 增量组：先 7 条噪规则（全表），再加那 1 条真规则（走差集跳过）
        let mut incr = fixture();
        incr.apply_policy(empty).unwrap();
        incr.apply_policy(findx2_policy::IndexPolicy {
            rules: noisy,
            ..Default::default()
        })
        .unwrap();
        let incr_delta = incr
            .apply_policy(findx2_policy::IndexPolicy {
                rules: all_rules,
                ..Default::default()
            })
            .unwrap();

                assert_eq!(incr_delta.file_excluded, full_delta.file_excluded, "file_excluded 必须一致");
        assert_eq!(incr_delta.file_included, full_delta.file_included, "file_included 必须一致");
        assert_eq!(incr_delta.content_excluded, full_delta.content_excluded, "content_excluded 必须一致");
        assert_eq!(incr_delta.content_included, full_delta.content_included, "content_included 必须一致");
        assert_eq!(incr_delta.archive_excluded, full_delta.archive_excluded, "archive_excluded 必须一致");
        assert_eq!(incr_delta.archive_included, full_delta.archive_included, "archive_included 必须一致");
        for idx in 0..full.entries.len() {
            assert_eq!(
                full.entries[idx].attrs & FileEntry::ATTR_POLICY_EXCLUDED,
                incr.entries[idx].attrs & FileEntry::ATTR_POLICY_EXCLUDED,
                "条目 {idx} 的排除标记必须一致"
            );
        }
    }

    /// 目录层查表路径（绝对 DirPrefix 差集）必须与「全表复核」结果完全一致。
    #[test]
    fn policy_dir_prefix_diff_table_matches_full_scan() {
        let noise: Vec<findx2_policy::ExcludeRule> = (0..7)
            .map(|i| findx2_policy::ExcludeRule {
                id: format!("noise-{i}"),
                pattern: findx2_policy::RulePattern::Glob {
                    base: findx2_policy::Base::AllVolumes,
                    pattern: format!("**\\__never_match_{i}__\\**"),
                },
                scopes: findx2_policy::Scopes::ALL,
                source: findx2_policy::RuleSource::User,
                enabled: true,
                note: String::new(),
            })
            .collect();
        let real = findx2_policy::ExcludeRule {
            id: "real-prefix".into(),
            pattern: findx2_policy::RulePattern::DirPrefix {
                base: findx2_policy::Base::Absolute,
                path: r"C:\projects\target\debug".into(),
            },
            scopes: findx2_policy::Scopes::ALL,
            source: findx2_policy::RuleSource::User,
            enabled: true,
            note: String::new(),
        };
        let empty = findx2_policy::IndexPolicy {
            rules: Vec::new(),
            ..Default::default()
        };

        // 参照：一次性套 8 条（>6 ⇒ 全表复核）
        let mut full = fixture();
        full.apply_policy(empty.clone()).unwrap();
        let mut all = noise.clone();
        all.push(real.clone());
        let full_delta = full
            .apply_policy(findx2_policy::IndexPolicy {
                rules: all.clone(),
                ..Default::default()
            })
            .unwrap();

        // 增量：先 7 条噪规则，再加 1 条绝对 DirPrefix ⇒ 走目录层查表
        let mut incr = fixture();
        incr.apply_policy(empty).unwrap();
        incr.apply_policy(findx2_policy::IndexPolicy {
            rules: noise,
            ..Default::default()
        })
        .unwrap();
        let incr_delta = incr
            .apply_policy(findx2_policy::IndexPolicy {
                rules: all,
                ..Default::default()
            })
            .unwrap();

        assert!(
            !full_delta.file_excluded.is_empty(),
            "参照组必须真的产生排除，否则本单测没有验证力"
        );
        assert_eq!(incr_delta.file_excluded, full_delta.file_excluded);
        assert_eq!(incr_delta.file_included, full_delta.file_included);
        assert_eq!(incr_delta.content_excluded, full_delta.content_excluded);
        assert_eq!(incr_delta.content_included, full_delta.content_included);
        assert_eq!(incr_delta.archive_excluded, full_delta.archive_excluded);
        assert_eq!(incr_delta.archive_included, full_delta.archive_included);
        for idx in 0..full.entries.len() {
            assert_eq!(
                full.entries[idx].attrs & FileEntry::ATTR_POLICY_EXCLUDED,
                incr.entries[idx].attrs & FileEntry::ATTR_POLICY_EXCLUDED,
                "条目 {idx} 的排除标记必须一致"
            );
        }
    }
    /// 目录层 needle 查表（glob `**\lit\**` + DirPrefix 绝对/全卷）必须与逐条目精确判定
    /// **完全一致**：delta 六个列表、每条目的 `ATTR_POLICY_EXCLUDED`、最终 `policy_excluded`
    /// 位图都要对上。参照值由测试内独立 oracle（直接调 `CompiledPolicy::excluded_scopes`
    /// 逐条目复核）算出，不依赖被测代码里的任何快路径。
    ///
    /// 特意覆盖三类「名字本身就能命中」的兜底场景，否则它们会被错跳过（= 该删的内容文档没删）：
    /// 1) 文件本身名叫 `node_modules`；2) 文件路径恰好等于 DirPrefix；
    /// 3) 名字是 needle 最后一段的后缀（`node_modules.txt`）。
    #[test]
    fn policy_needle_diff_table_matches_full_scan() {
        use findx2_policy::{Base, ExcludeRule, RulePattern, Scopes};
        fn tree() -> IndexStore {
            IndexBuilder::new(b'C', 1, 7, 10)
                .build_from_raw(
                    vec![
                        raw(100, 4, "index.js", false),
                        raw(101, 3, "stray.txt", false),
                        raw(102, 6, "out.bin", false),
                        raw(103, 7, "out.bin", false),
                        raw(104, 8, "a.txt", false),
                        raw(105, 9, "a.txt", false),
                        raw(106, 11, "tmp.log", false),
                        raw(107, 12, "node_modules", false),
                        raw(108, 13, "node_modules.txt", false),
                        raw(109, 13, "a.txt", false),
                        raw(110, 1, "findx", false),
                        raw(111, 1, "node_modules", false),
                    ],
                    vec![
                        raw(1, 0, "root", true),
                        raw(2, 1, "projects", true),
                        raw(3, 2, "node_modules", true),
                        raw(4, 3, "pkg", true),
                        raw(5, 2, "target", true),
                        raw(6, 5, "debug", true),
                        raw(7, 5, "release", true),
                        raw(8, 2, "xnode_modules", true),
                        raw(9, 2, "node_modules2", true),
                        raw(10, 1, "AppData", true),
                        raw(11, 10, "Local", true),
                        raw(12, 1, "weird", true),
                        raw(13, 1, "src", true),
                    ],
                    true,
                )
                .unwrap()
        }
        let mk = |id: &str, pattern: RulePattern, scopes: Scopes| ExcludeRule {
            id: id.into(),
            pattern,
            scopes,
            source: findx2_policy::RuleSource::User,
            enabled: true,
            note: String::new(),
        };
        let glob = |id: &str, pat: &str, scopes: Scopes| {
            mk(
                id,
                RulePattern::Glob {
                    base: Base::AllVolumes,
                    pattern: pat.into(),
                },
                scopes,
            )
        };
        let all = Scopes::ALL;
        // 头 5 条规则
        let r1 = glob("nm", r"**\node_modules\**", all);
        let r2 = glob("dbg", r"**\target\debug\**", all);
        let r3 = glob("local", r"**\AppData\Local\**", Scopes::CONTENT_ARCHIVE);
        let r4 = mk(
            "abs-findx",
            RulePattern::DirPrefix {
                base: Base::Absolute,
                path: r"C:\root\findx".into(),
            },
            all,
        );
        let r5 = mk(
            "vol-target",
            RulePattern::DirPrefix {
                base: Base::AllVolumes,
                path: r"\root\projects\target".into(),
            },
            all,
        );
        // 后加 4 条：R7 的 needle 最后一段正好等于文件 107 的名字，
        // R9 只排除内容作用域（验证 scope 位按规则本身传播）。
        let r6 = glob("xnm", r"**\xnode_modules\**", all);
        let r7 = mk(
            "weird-nm",
            RulePattern::DirPrefix {
                base: Base::Absolute,
                path: r"C:\root\weird\node_modules".into(),
            },
            all,
        );
        let r8 = glob(
            "nm2",
            r"**\node_modules2\**",
            Scopes {
                file_index: true,
                content: false,
                archive: false,
            },
        );
        let r9 = glob(
            "src-content",
            r"**\src\**",
            Scopes {
                file_index: false,
                content: true,
                archive: false,
            },
        );
        let first5 = vec![r1.clone(), r2.clone(), r3.clone(), r4.clone(), r5.clone()];
        let all9 = vec![r1, r2, r3, r4, r5, r6, r7, r8, r9];
        // 本用例必须真的走目录层查表（否则退回逐条目判定，测出来的等价性没有意义）。
        assert!(
            dir_needles(&all9[5..]).is_some() && dir_needles(&first5).is_some(),
            "差集规则必须都能翻译成目录层 needle"
        );

        /// 独立 oracle：直接逐条目调策略匹配器复核（不经过任何快路径），
        /// 得到与 `apply_policy` 同语义的六个 delta 列表。
        fn oracle(
            store: &IndexStore,
            old_rules: &[ExcludeRule],
            new_rules: &[ExcludeRule],
        ) -> (Vec<u32>, Vec<u32>, Vec<u32>, Vec<u32>, Vec<u32>, Vec<u32>) {
            let roots = vec![r"c:\".to_string()];
            let compile = |rules: &[ExcludeRule]| {
                let pol = findx2_policy::IndexPolicy {
                    rules: rules.to_vec(),
                    ..Default::default()
                };
                findx2_policy::CompiledPolicy::compile(&pol, &roots, None).unwrap()
            };
            let om = compile(old_rules);
            let nm = compile(new_rules);
            let (mut fe, mut fi, mut ce, mut ci, mut ae, mut ai) =
                (vec![], vec![], vec![], vec![], vec![], vec![]);
            for idx in 0..store.entries.len() {
                let e = &store.entries[idx];
                let is_dir = e.is_dir_entry();
                let path = store.entry_display_path(idx).unwrap();
                let (of, oc, oa) = om.excluded_scopes(&path, is_dir);
                let (nf, nc, na) = nm.excluded_scopes(&path, is_dir);
                let was_deleted = e.is_deleted();
                let was_policy = e.attrs & FileEntry::ATTR_POLICY_EXCLUDED != 0;
                if !is_dir {
                    let old_content = of || oc;
                    let new_content = nf || nc;
                    let old_archive = of || oa;
                    let new_archive = nf || na;
                    if old_content != new_content {
                        if new_content {
                            ce.push(idx as u32);
                        } else {
                            ci.push(idx as u32);
                        }
                    }
                    if old_archive != new_archive {
                        if new_archive {
                            ae.push(idx as u32);
                        } else {
                            ai.push(idx as u32);
                        }
                    }
                }
                if !was_deleted && !was_policy && nf {
                    fe.push(idx as u32);
                } else if was_policy && !nf {
                    fi.push(idx as u32);
                }
            }
            (fe, fi, ce, ci, ae, ai)
        }
        let expect_delta = |store: &mut IndexStore,
                            before: &[ExcludeRule],
                            after: Vec<ExcludeRule>|
         -> (Vec<u32>, Vec<u32>, Vec<u32>, Vec<u32>, Vec<u32>, Vec<u32>) {
            let want = oracle(store, before, &after);
            let got = store
                .apply_policy(findx2_policy::IndexPolicy {
                    rules: after,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(got.file_excluded, want.0, "file_excluded");
            assert_eq!(got.file_included, want.1, "file_included");
            assert_eq!(got.content_excluded, want.2, "content_excluded");
            assert_eq!(got.content_included, want.3, "content_included");
            assert_eq!(got.archive_excluded, want.4, "archive_excluded");
            assert_eq!(got.archive_included, want.5, "archive_included");
            want
        };
        let assert_state = |store: &IndexStore, rules: &[ExcludeRule]| {
            let roots = vec![r"c:\".to_string()];
            let pol = findx2_policy::IndexPolicy {
                rules: rules.to_vec(),
                ..Default::default()
            };
            let m = findx2_policy::CompiledPolicy::compile(&pol, &roots, None).unwrap();
            for idx in 0..store.entries.len() {
                let e = &store.entries[idx];
                let path = store.entry_display_path(idx).unwrap();
                let (f, _, _) = m.excluded_scopes(&path, e.is_dir_entry());
                let flagged = e.attrs & FileEntry::ATTR_POLICY_EXCLUDED != 0;
                assert_eq!(flagged, f, "条目 {idx}（{path}）的排除标记与逐条目复核不一致");
                assert_eq!(
                    store.policy_excluded.contains(idx as u32),
                    f,
                    "条目 {idx}（{path}）的 policy_excluded 位图与逐条目复核不一致"
                );
            }
        };

        let mut store = tree();
        store.apply_policy(Default::default()).unwrap();
        store
            .apply_policy(findx2_policy::IndexPolicy {
                rules: first5.clone(),
                ..Default::default()
            })
            .unwrap();
        assert_state(&store, &first5);
        // 加 4 条规则（差集全是 needle 支持的形状 ⇒ 走目录层查表）
        let want = expect_delta(&mut store, &first5, all9.clone());
        assert!(
            !want.0.is_empty() && !want.2.is_empty(),
            "参照必须真的产生文件与内容两层排除，否则本单测没有验证力"
        );
        // 关键兜底：文件 107（名为 node_modules）必须被 R7 排除，不能被目录表错跳过
        let weird_file = *store.frn_to_entry.get(&107).unwrap() as usize;
        assert!(
            store.policy_excluded.contains(weird_file as u32),
            "文件本身名为 node_modules、路径恰好等于 DirPrefix，必须仍然排除"
        );
        assert_state(&store, &all9);
        // 反向：删回 5 条（验证「删规则」方向的等价性）
        let want_back = expect_delta(&mut store, &all9, first5.clone());
        assert!(!want_back.1.is_empty(), "删规则必须真的放行条目");
        assert_state(&store, &first5);
    }

    /// needle 判定必须与策略匹配器逐路径一致 —— 这是「目录层查表」能替代逐条目判定的前提。
    /// 覆盖生产策略里 16 条 glob 规则的形状（`**\lit\**`）与 DirPrefix 的两种基准。
    #[test]
    fn dir_needle_predicate_matches_policy_matcher() {
        use findx2_policy::{Base, ExcludeRule, RulePattern, Scopes};
        let mk = |id: &str, pattern: RulePattern| ExcludeRule {
            id: id.into(),
            pattern,
            scopes: Scopes::ALL,
            source: findx2_policy::RuleSource::User,
            enabled: true,
            note: String::new(),
        };
        let rules = vec![
            mk(
                "nm",
                RulePattern::Glob {
                    base: Base::AllVolumes,
                    pattern: r"**\node_modules\**".into(),
                },
            ),
            mk(
                "td",
                RulePattern::Glob {
                    base: Base::AllVolumes,
                    pattern: r"**\target\debug\**".into(),
                },
            ),
            mk(
                "local",
                RulePattern::Glob {
                    base: Base::AllVolumes,
                    pattern: r"**\AppData\Local\**".into(),
                },
            ),
            mk(
                "abs-findx",
                RulePattern::DirPrefix {
                    base: Base::Absolute,
                    path: r"C:\root\findx".into(),
                },
            ),
            mk(
                "vol-windows",
                RulePattern::DirPrefix {
                    base: Base::AllVolumes,
                    path: r"\Windows".into(),
                },
            ),
        ];
        let roots = vec![r"c:\".to_string()];
        let pol = findx2_policy::IndexPolicy {
            rules: rules.clone(),
            ..Default::default()
        };
        let m = findx2_policy::CompiledPolicy::compile(&pol, &roots, None).unwrap();
        let needles = dir_needles(&rules).expect("这 5 条规则都应支持目录层 needle");
        // 探针目录前缀（小写、不带结尾分隔符，与 dir_prefix_for_policy 输出同形）。
        let dirs = [
            r"c:",
            r"c:\root",
            r"c:\root\src",
            r"c:\root\node_modules",
            r"c:\root\node_modules\pkg",
            r"c:\root\xnode_modules",
            r"c:\root\node_modules_backup\deep",
            r"c:\root\target\debug",
            r"c:\root\target\debug\obj",
            r"c:\root\target\release",
            r"c:\users\mact\appdata\local",
            r"c:\users\mact\appdata\local\temp",
            r"c:\users\mact\appdata\roaming",
            r"c:\root\findx",
            r"c:\root\findx\content",
            r"c:\root\fix",
            r"c:\windows",
            r"c:\windows\system32",
            r"c:\root\windows",
            r"c:\program files\app",
        ];
        // 探针文件名刻意避开 needle 最后一段（那是另一类需要逐条目兜底的情况）。
        for name in ["probe.txt", "x.bin"] {
            for dir in dirs {
                let mut s = dir.to_string();
                s.push('\\');
                let mut bits = 0u8;
                for nd in &needles {
                    if nd.hits_dir_prefix(&s) {
                        bits |= (nd.scopes.0 as u8)
                            | ((nd.scopes.1 as u8) << 1)
                            | ((nd.scopes.2 as u8) << 2);
                    }
                }
                let path = format!("{dir}\\{name}");
                let (f, c, a) = m.excluded_scopes(&path, false);
                let expect = (f as u8) | ((c as u8) << 1) | ((a as u8) << 2);
                assert_eq!(
                    bits, expect,
                    "目录层 needle 与匹配器不一致：dir={dir} name={name}"
                );
            }
        }
    }

    /// 目录层 needle 的「目录规模」基准（手动跑）：模拟生产形态（210 万目录 / 1425 万条目，
    /// 每目录约 7 个文件），比较「新增一条生产常见 glob 规则（走目录层查表）」与
    /// 「新增一条无法表达成 needle 的规则（强制逐条目全表复核）」。
    /// 用法：`cargo test -p findx2-core --release --lib -- --ignored --nocapture bench_policy_dir_needle_scale`
    #[test]
    #[ignore]
    fn bench_policy_dir_needle_scale() {
        let parents: usize = std::env::var("BENCH_PARENTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1_000);
        let children: usize = std::env::var("BENCH_CHILDREN")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(200);
        let files_per_dir: usize = std::env::var("BENCH_FILES_PER_DIR")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10);
        let mk_dir = |id: u64, parent: u64, name: String| RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name,
            size: 0,
            allocated: 0,
            mtime: 0,
            ctime: 0,
            attrs: 0,
            is_dir: true,
        };
        let mk_file = |id: u64, parent: u64, name: String| RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name,
            size: 128,
            allocated: 128,
            mtime: 0,
            ctime: 0,
            attrs: 0,
            is_dir: false,
        };
        let mut dirs = vec![mk_dir(1, 0, "root".to_string())];
        let mut files = Vec::with_capacity(parents * children * files_per_dir);
        let mut next_id: u64 = 10;
        let mut leaf_ids: Vec<u64> = Vec::with_capacity(parents * children);
        for p in 0..parents {
            let dp = next_id;
            next_id += 1;
            dirs.push(mk_dir(dp, 1, format!("proj{p:05}")));
            for c in 0..children {
                let dc = next_id;
                next_id += 1;
                dirs.push(mk_dir(dc, dp, format!("child{c:05}")));
                leaf_ids.push(dc);
            }
        }
        for (i, parent) in leaf_ids.iter().enumerate() {
            for k in 0..files_per_dir {
                let id = next_id;
                next_id += 1;
                files.push(mk_file(id, *parent, format!("doc{i:07}_{k}.txt")));
            }
        }
        let mut store = IndexBuilder::new(b'C', 1, 7, 3)
            .build_from_raw(files, dirs, true)
            .unwrap();
        let rule = |id: String, pat: findx2_policy::RulePattern| findx2_policy::ExcludeRule {
            id,
            pattern: pat,
            scopes: findx2_policy::Scopes::ALL,
            source: findx2_policy::RuleSource::User,
            enabled: true,
            note: String::new(),
        };
        let glob = |i: usize| {
            rule(
                format!("nm{i}"),
                findx2_policy::RulePattern::Glob {
                    base: findx2_policy::Base::AllVolumes,
                    pattern: format!("**\\__nm_{i}__\\**"),
                },
            )
        };
        let pol = |rules: Vec<findx2_policy::ExcludeRule>| findx2_policy::IndexPolicy {
            rules,
            ..findx2_policy::IndexPolicy::default()
        };
        let base: Vec<_> = (0..22).map(glob).collect();
        store.apply_policy(pol(base.clone())).unwrap();
        // A：新增一条 `**\child00007\**`（生产最常见形状 ⇒ 目录层 needle 查表）
        let mut with_needle = base.clone();
        with_needle.push(rule(
            "needle".into(),
            findx2_policy::RulePattern::Glob {
                base: findx2_policy::Base::AllVolumes,
                pattern: r"**\child00007\**".into(),
            },
        ));
        let t = std::time::Instant::now();
        let d_needle = store.apply_policy(pol(with_needle.clone())).unwrap();
        let needle_ms = t.elapsed().as_millis();
        // B：新增一条 `**\*.dat`（无法表达成 needle ⇒ 逐条目全表复核）
        let mut with_full = base.clone();
        with_full.push(rule(
            "unsupported".into(),
            findx2_policy::RulePattern::Glob {
                base: findx2_policy::Base::AllVolumes,
                pattern: r"**\*.dat".into(),
            },
        ));
        let t = std::time::Instant::now();
        let d_full = store.apply_policy(pol(with_full)).unwrap();
        let full_ms = t.elapsed().as_millis();
        // C：改造前的真实基线 —— 每条目拼一条完整路径 + 旧/新两套完整 23 条规则各判一次。
        // 这是生产 35s 那一档的开销来源（不是 delta matcher 那一档），必须单独量。
        let roots: Vec<String> = store.volumes.iter().map(|v| v.root_prefix.clone()).collect();
        let base_pol = pol(base.clone());
        let new_pol = pol(with_needle.clone());
        let om = findx2_policy::CompiledPolicy::compile(&base_pol, &roots, None).unwrap();
        let nm = findx2_policy::CompiledPolicy::compile(&new_pol, &roots, None).unwrap();
        let t = std::time::Instant::now();
        let changed: usize = (0..store.entries.len())
            .into_par_iter()
            .map(|idx| {
                let e = &store.entries[idx];
                let is_dir = e.is_dir_entry();
                let Ok(path) = store.entry_display_path(idx) else {
                    return 0;
                };
                if om.excluded_scopes(&path, is_dir) != nm.excluded_scopes(&path, is_dir) {
                    1
                } else {
                    0
                }
            })
            .sum();
        let legacy_ms = t.elapsed().as_millis();
        println!(
            "BENCH_NEEDLE_SCALE entries={} dirs={} threads={} needle={}ms(排除 {}) delta_matcher={}ms(排除 {}) legacy_full_scan={}ms(变化 {})",
            store.entries.len(),
            store.dirs.len(),
            rayon::current_num_threads(),
            needle_ms,
            d_needle.file_excluded.len(),
            full_ms,
            d_full.file_excluded.len(),
            legacy_ms,
            changed
        );
    }

    /// 手动跑的规模基准（`--ignored`）：测量 `apply_policy` 全表复核在真实路径深度下的
    /// 吞吐，用来对比并行化前后/不同 RAYON_NUM_THREADS 的开销。
    /// 用法：`RAYON_NUM_THREADS=1 cargo test -p findx2-core --release --lib -- --ignored --nocapture bench_apply_policy`
    #[test]
    #[ignore]
    fn bench_apply_policy_full_scan() {
        let n_files: usize = std::env::var("BENCH_FILES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(200_000);
        let mk_dir = |id: u64, parent: u64, name: String| RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name,
            size: 0,
            allocated: 0,
            mtime: 0,
            ctime: 0,
            attrs: 0,
            is_dir: true,
        };
        let mk_file = |id: u64, parent: u64, name: String, size: u64| RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name,
            size,
            allocated: size,
            mtime: 0,
            ctime: 0,
            attrs: 0,
            is_dir: false,
        };
        let mut dirs = vec![mk_dir(1, 0, "root".to_string())];
        let mut files = Vec::with_capacity(n_files);
        let mut next_id: u64 = 10;
        // 4 层目录：20 × 10 × 10 = 2000 个目录，模拟真实盘的深度与扇出。
        for a in 0..20u64 {
            let da = next_id;
            next_id += 1;
            dirs.push(mk_dir(da, 1, format!("proj{a:02}")));
            for b in 0..10u64 {
                let db = next_id;
                next_id += 1;
                dirs.push(mk_dir(db, da, format!("src{b:02}")));
                for c in 0..10u64 {
                    let dc = next_id;
                    next_id += 1;
                    dirs.push(mk_dir(dc, db, format!("mod{c:02}")));
                }
            }
        }
        let leaf_dirs: Vec<u64> = dirs
            .iter()
            .filter(|d| d.name.starts_with("mod"))
            .map(|d| d.file_id)
            .collect();
        for i in 0..n_files {
            let parent = leaf_dirs[i % leaf_dirs.len()];
            let id = next_id;
            next_id += 1;
            files.push(mk_file(
                id,
                parent,
                format!("file{i:07}.txt"),
                (i % 4096) as u64 * 3,
            ));
        }
        let mut store = IndexBuilder::new(b'C', 1, 7, 3)
            .build_from_raw(files, dirs, true)
            .unwrap();
        let mk = |pat: &str| findx2_policy::IndexPolicy {
            rules: vec![findx2_policy::ExcludeRule {
                id: "bench".into(),
                pattern: findx2_policy::RulePattern::Glob {
                    base: findx2_policy::Base::AllVolumes,
                    pattern: pat.into(),
                },
                scopes: findx2_policy::Scopes::ALL,
                source: findx2_policy::RuleSource::User,
                enabled: true,
                note: String::new(),
            }],
            ..findx2_policy::IndexPolicy::default()
        };
        let threads = rayon::current_num_threads();
        let t0 = std::time::Instant::now();
        let d1 = store.apply_policy(mk(r"**\proj03\**")).unwrap();
        let pass1 = t0.elapsed();
        let t1 = std::time::Instant::now();
        let d2 = store.apply_policy(mk(r"**\proj07\**")).unwrap();
        let pass2 = t1.elapsed();
        println!(
            "BENCH entries={} threads={} pass1={}ms(排除 {}) pass2={}ms(+{} -{})",
            store.entries.len(),
            threads,
            pass1.as_millis(),
            d1.file_excluded.len(),
            pass2.as_millis(),
            d2.file_included.len(),
            d2.file_excluded.len()
        );
        assert!(!d1.file_excluded.is_empty());
    }

    /// 目录层查表 vs 全表复核的规模对比（手动跑）：
    /// `BENCH_FILES=200000 cargo test -p findx2-core --release --lib -- --ignored --nocapture bench_policy_dir_prefix`
    #[test]
    #[ignore]
    fn bench_policy_dir_prefix_diff() {
        let n_files: usize = std::env::var("BENCH_FILES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(200_000);
        let mk_dir = |id: u64, parent: u64, name: String| RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name,
            size: 0,
            allocated: 0,
            mtime: 0,
            ctime: 0,
            attrs: 0,
            is_dir: true,
        };
        let mk_file = |id: u64, parent: u64, name: String, size: u64| RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name,
            size,
            allocated: size,
            mtime: 0,
            ctime: 0,
            attrs: 0,
            is_dir: false,
        };
        let mut dirs = vec![mk_dir(1, 0, "proj00".to_string())];
        let mut files = Vec::with_capacity(n_files);
        let mut next_id: u64 = 10;
        for a in 0..20u64 {
            let da = next_id;
            next_id += 1;
            dirs.push(mk_dir(da, 1, format!("proj{a:02}")));
            for b in 0..10u64 {
                let db = next_id;
                next_id += 1;
                dirs.push(mk_dir(db, da, format!("src{b:02}")));
                for c in 0..10u64 {
                    let dc = next_id;
                    next_id += 1;
                    dirs.push(mk_dir(dc, db, format!("mod{c:02}")));
                }
            }
        }
        let leaf_dirs: Vec<u64> = dirs
            .iter()
            .filter(|d| d.name.starts_with("mod"))
            .map(|d| d.file_id)
            .collect();
        for i in 0..n_files {
            let parent = leaf_dirs[i % leaf_dirs.len()];
            let id = next_id;
            next_id += 1;
            files.push(mk_file(
                id,
                parent,
                format!("file{i:07}.txt"),
                (i % 4096) as u64 * 3,
            ));
        }
        let mut store = IndexBuilder::new(b'C', 1, 7, 3)
            .build_from_raw(files, dirs, true)
            .unwrap();
        let rule = |id: String, pat: findx2_policy::RulePattern| findx2_policy::ExcludeRule {
            id,
            pattern: pat,
            scopes: findx2_policy::Scopes::ALL,
            source: findx2_policy::RuleSource::User,
            enabled: true,
            note: String::new(),
        };
        let glob = |i: usize| {
            rule(
                format!("nm{i}"),
                findx2_policy::RulePattern::Glob {
                    base: findx2_policy::Base::AllVolumes,
                    pattern: format!("**\\__nm_{i}__\\**"),
                },
            )
        };
        // 与生产同规模：22 条规则。
        let base: Vec<_> = (0..22).map(glob).collect();
        let pol = |rules: Vec<findx2_policy::ExcludeRule>| findx2_policy::IndexPolicy {
            rules,
            ..findx2_policy::IndexPolicy::default()
        };
        store.apply_policy(pol(base.clone())).unwrap();
        // A：新增一条绝对 DirPrefix（差集 1 条 ⇒ 目录层查表）
        let mut with_prefix = base.clone();
        with_prefix.push(rule(
            "dir-prefix".into(),
            findx2_policy::RulePattern::DirPrefix {
                base: findx2_policy::Base::Absolute,
                path: r"C:\proj00\src03".into(),
            },
        ));
        let t = std::time::Instant::now();
        let d_dir = store.apply_policy(pol(with_prefix)).unwrap();
        let dir_ms = t.elapsed().as_millis();
        // A2：新增一条生产最常见的 glob 形状 `**\mod07\**`（同样走目录层 needle 查表）
        let mut with_glob = base.clone();
        with_glob.push(rule(
            "glob-needle".into(),
            findx2_policy::RulePattern::Glob {
                base: findx2_policy::Base::AllVolumes,
                pattern: r"**\mod07\**".into(),
            },
        ));
        let t = std::time::Instant::now();
        let d_glob = store.apply_policy(pol(with_glob)).unwrap();
        let glob_ms = t.elapsed().as_millis();
        // B：换成另一套规则（差集 45 条，且含一条无法用目录 needle 表达的 `**\*.dat`
        // ⇒ 强制退回逐条目全表复核基线）
        let mut swapped: Vec<_> = (100..122).map(glob).collect();
        swapped.push(rule(
            "unsupported".into(),
            findx2_policy::RulePattern::Glob {
                base: findx2_policy::Base::AllVolumes,
                pattern: r"**\*.dat".into(),
            },
        ));
        let t = std::time::Instant::now();
        let _ = store.apply_policy(pol(swapped)).unwrap();
        let full_ms = t.elapsed().as_millis();
        println!(
            "BENCH_DIR_PREFIX entries={} dirs={} threads={} dir_prefix={}ms(排除 {}) glob_needle={}ms(排除 {}) full_scan={}ms",
            store.entries.len(),
            store.dirs.len(),
            rayon::current_num_threads(),
            dir_ms,
            d_dir.file_excluded.len(),
            glob_ms,
            d_glob.file_excluded.len(),
            full_ms
        );
    }

    // -----------------------------------------------------------------------
    // 真实生产库上的等价性 / 耗时实测（手动跑，绝不改生产）
    // -----------------------------------------------------------------------

    /// 用生产索引的**副本**验证「差集增量 == 全表复核」并打印真实耗时。
    ///
    /// 用法（先拷副本，绝不动生产库）：
    /// ```text
    /// Copy-Item C:\ProgramData\FindX\index.bin D:\build\p2-real-store\index.bin
    /// Copy-Item C:\ProgramData\FindX\index.bin.policy.json D:\build\p2-real-store\index.bin.policy.json
    /// $env:FINDX_P2_REAL_INDEX='D:\build\p2-real-store\index.bin'
    /// cargo test -p findx2-core --release --lib -- --ignored --nocapture verify_policy_real_store_equivalence
    /// ```
    /// 只在内存里 apply，函数返回即丢弃，不写任何文件。
    #[test]
    #[ignore]
    fn verify_policy_real_store_equivalence() {
        let Ok(raw) = std::env::var("FINDX_P2_REAL_INDEX") else {
            eprintln!("未设置 FINDX_P2_REAL_INDEX，跳过真实库实测");
            return;
        };
        let path = std::path::PathBuf::from(raw);
        let policy_old = crate::policy_io::load(&path).expect("读策略边车 index.bin.policy.json");
        let t = std::time::Instant::now();
        let mut store = crate::persist::load_index_bin(&path).expect("加载真实索引副本");
        let load_ms = t.elapsed().as_millis();
        let entries = store.entries.len();
        let dirs = store.dirs.len();
        // 真实快照里**没有**带 ATTR_POLICY_EXCLUDED 的条目（load 后 policy_excluded=0），
        // 即持久化时并不落策略排除位；生产的做法是启动时用边车策略 apply 一遍。所以这里
        // 先做同样的一件事，把状态带到「旧策略已生效」，再测增量 —— 否则 oracle 会把
        // 现有 22 条规则命中的 400 万条目全算成「新增排除」，得出的对比没有意义。
        let t = std::time::Instant::now();
        let warm = store
            .apply_policy(policy_old.clone())
            .expect("首次应用基线策略");
        let warm_ms = t.elapsed().as_millis();
        let base_excl = store.policy_excluded.len();
        println!(
            "REAL entries={entries} dirs={dirs} rules={} load_ms={load_ms} baseline_apply_ms={warm_ms} \
             baseline_file_excl={} policy_excluded={base_excl}",
            policy_old.rules.len(),
            warm.file_excluded.len()
        );

        // 从「旧策略已生效」出发，按真实用法走三步：
        // 先加 1 条（走 needle + 差集 matcher 档），再加 6 条（>6 条关掉差集 matcher，纯 needle），
        // 最后把 7 条一起删掉（反向、走 removed 侧），并核对排除集精确回到基线。
        let n_rules = policy_old.rules.len();
        let add = |ids: &[&str]| -> Vec<findx2_policy::ExcludeRule> {
            ids.iter()
                .map(|id| {
                    let name = id.trim_start_matches("probe:");
                    findx2_policy::ExcludeRule {
                        id: (*id).to_string(),
                        pattern: findx2_policy::RulePattern::Glob {
                            base: findx2_policy::Base::AllVolumes,
                            pattern: format!("**\\{name}\\**"),
                        },
                        scopes: findx2_policy::Scopes::ALL,
                        source: findx2_policy::RuleSource::User,
                        enabled: true,
                        note: "P2 真实库等价性实测".into(),
                    }
                })
                .collect()
        };

        // T1 的规则名不硬编码：真实库里不一定有 obj/dist 这些目录，先挑一个在真机上确实能
        // 命中的目录名（命中判据用独立 oracle 全表复核算，不依赖被测快路径），避免跑出空 delta 的假绿。
        let candidates = [
            "obj", "dist", "logs", ".idea", "venv", ".venv", "build", "out", "cache", ".gradle", "tmp",
        ];
        let mut chosen = None;
        for c in candidates {
            let id = format!("probe:{c}");
            let mut probe = policy_old.clone();
            probe.rules.extend(add(&[id.as_str()]));
            let (d, _) = oracle_only(&mut store, &policy_old, &probe);
            if !d.is_empty() {
                println!("REAL 选中候选目录名 `{c}`（oracle 非空）");
                chosen = Some(c);
                break;
            }
        }
        let chosen = chosen.expect("真实库里这些候选目录名都没命中，无法构造非空 delta");

        let mut policy_1 = policy_old.clone();
        policy_1.rules.extend(add(&[format!("probe:{chosen}").as_str()]));
        policy_1.revision = policy_old.revision + 1;
        assert_eq!(policy_1.rules.len(), n_rules + 1);
        assert_real_store_transition(&mut store, &policy_old, &policy_1, "T1 加 1 条 glob 规则");

        let mut policy_2 = policy_1.clone();
        policy_2.rules.extend(add(&[
            "probe:dist",
            "probe:.venv",
            "probe:venv",
            "probe:.idea",
            "probe:logs",
            "probe:.gradle",
        ]));
        policy_2.revision = policy_old.revision + 2;
        assert_eq!(policy_2.rules.len(), n_rules + 7);
        assert_real_store_transition(&mut store, &policy_1, &policy_2, "T2 再加 6 条（>6 关闭差集 matcher）");

        assert_real_store_transition(&mut store, &policy_2, &policy_old, "T3 全部删回原策略");
        assert_eq!(
            store.policy_excluded.len(),
            base_excl,
            "加规则再全部删掉后，排除集没回到基线（{} != {base_excl}）",
            store.policy_excluded.len()
        );
        println!("REAL round_trip policy_excluded={base_excl} 已精确还原");
    }

    /// 在真实库上跑一次「oracle 全表复核 → apply_policy 增量」，断言两者逐项相等并打印耗时。
    fn assert_real_store_transition(
        store: &mut IndexStore,
        old_policy: &findx2_policy::IndexPolicy,
        new_policy: &findx2_policy::IndexPolicy,
        tag: &str,
    ) {
        let old_m = matcher_for_policy(store, old_policy);
        let new_m = matcher_for_policy(store, new_policy);
        let t = std::time::Instant::now();
        let oracle = real_store_full_scan(store, &old_m, &new_m);
        let oracle_ms = t.elapsed().as_millis();
        let t = std::time::Instant::now();
        let fast = store.apply_policy(new_policy.clone()).expect("apply_policy");
        let fast_ms = t.elapsed().as_millis();
        println!(
            "REAL [{tag}] entries={} oracle_full_scan={oracle_ms}ms delta_apply={fast_ms}ms \
             file_excl={} file_incl={} content_excl={} content_incl={} archive_excl={} archive_incl={}",
            store.entries.len(),
            fast.file_excluded.len(),
            fast.file_included.len(),
            fast.content_excluded.len(),
            fast.content_included.len(),
            fast.archive_excluded.len(),
            fast.archive_included.len()
        );
        assert!(
            !fast.is_empty(),
            "[{tag}] 增量结果为空（规则没带来任何变化），这条实测没有意义"
        );
        assert_delta_equal(store, tag, oracle, fast);
    }

    /// 只算 oracle，不 apply（用于挑一个在真实库里确实命中的候选规则）。
    fn oracle_only(
        store: &mut IndexStore,
        old_policy: &findx2_policy::IndexPolicy,
        new_policy: &findx2_policy::IndexPolicy,
    ) -> (PolicyDelta, u128) {
        let old_m = matcher_for_policy(store, old_policy);
        let new_m = matcher_for_policy(store, new_policy);
        let t = std::time::Instant::now();
        let d = real_store_full_scan(store, &old_m, &new_m);
        (d, t.elapsed().as_millis())
    }

    fn matcher_for_policy(
        store: &mut IndexStore,
        policy: &findx2_policy::IndexPolicy,
    ) -> std::sync::Arc<findx2_policy::CompiledPolicy> {
        let saved = store.policy.clone();
        store.policy = policy.clone();
        let m = store.compile_policy().expect("编译策略");
        store.policy = saved;
        std::sync::Arc::new(m)
    }

    /// 与全表复核完全同语义的参照实现（不经过差集/目录层/名字兜底任何一条快路径）。
    fn real_store_full_scan(
        store: &IndexStore,
        old_m: &findx2_policy::CompiledPolicy,
        new_m: &findx2_policy::CompiledPolicy,
    ) -> PolicyDelta {
        // 每条目一行结论，顺序回收后再拼 delta（并行只读，落位仍顺序）。
        let rows: Vec<(u8, u8, u8)> = (0..store.entries.len())
            .into_par_iter()
            .map(|idx| {
                let e = &store.entries[idx];
                let is_dir = e.is_dir_entry();
                let Ok(path) = store.entry_display_path(idx) else {
                    return (0u8, 0u8, 0u8);
                };
                let (old_f, old_c, old_a) = old_m.excluded_scopes(&path, is_dir);
                let (new_f, new_c, new_a) = new_m.excluded_scopes(&path, is_dir);
                let (mut c, mut a) = (0u8, 0u8);
                let mut f = 0u8;
                if !is_dir {
                    if (old_f || old_c) != (new_f || new_c) {
                        c = if new_f || new_c { 1 } else { 2 };
                    }
                    if (old_f || old_a) != (new_f || new_a) {
                        a = if new_f || new_a { 1 } else { 2 };
                    }
                }
                let was_deleted = e.is_deleted();
                let was_policy = e.attrs & FileEntry::ATTR_POLICY_EXCLUDED != 0;
                if !was_deleted && !was_policy && new_f {
                    f = 1;
                } else if was_policy && !new_f {
                    f = 2;
                }
                (f, c, a)
            })
            .collect();
        let mut delta = PolicyDelta::default();
        for (idx, (f, c, a)) in rows.into_iter().enumerate() {
            let idx = idx as u32;
            match f {
                1 => delta.file_excluded.push(idx),
                2 => delta.file_included.push(idx),
                _ => {}
            }
            match c {
                1 => delta.content_excluded.push(idx),
                2 => delta.content_included.push(idx),
                _ => {}
            }
            match a {
                1 => delta.archive_excluded.push(idx),
                2 => delta.archive_included.push(idx),
                _ => {}
            }
        }
        delta
    }

    fn assert_delta_equal(
        store: &IndexStore,
        tag: &str,
        mut oracle: PolicyDelta,
        mut fast: PolicyDelta,
    ) {
        let sort_all = |d: &mut PolicyDelta| {
            d.file_excluded.sort_unstable();
            d.file_included.sort_unstable();
            d.content_excluded.sort_unstable();
            d.content_included.sort_unstable();
            d.archive_excluded.sort_unstable();
            d.archive_included.sort_unstable();
        };
        sort_all(&mut oracle);
        sort_all(&mut fast);
        for (name, a, b) in [
            ("file_excluded", &oracle.file_excluded, &fast.file_excluded),
            ("file_included", &oracle.file_included, &fast.file_included),
            ("content_excluded", &oracle.content_excluded, &fast.content_excluded),
            ("content_included", &oracle.content_included, &fast.content_included),
            ("archive_excluded", &oracle.archive_excluded, &fast.archive_excluded),
            ("archive_included", &oracle.archive_included, &fast.archive_included),
        ] {
            if a == b {
                continue;
            }
            // 只打差异摘要与几条样本路径，别把几万个下标刷进日志。
            let sa: std::collections::BTreeSet<u32> = a.iter().copied().collect();
            let sb: std::collections::BTreeSet<u32> = b.iter().copied().collect();
            let only_oracle: Vec<u32> = sa.difference(&sb).copied().take(5).collect();
            let only_fast: Vec<u32> = sb.difference(&sa).copied().take(5).collect();
            println!(
                "REAL [{tag}] {name} 不一致：oracle={} fast={} 仅oracle有={} 仅fast有={}",
                a.len(),
                b.len(),
                sa.difference(&sb).count(),
                sb.difference(&sa).count()
            );
            for (label, list) in [("仅oracle", &only_oracle), ("仅fast", &only_fast)] {
                for idx in list {
                    let p = store
                        .entry_display_path(*idx as usize)
                        .unwrap_or_else(|e| format!("<路径解析失败 {e}>"));
                    println!("  {label}: {idx} {p}");
                }
            }
            panic!("[{tag}] {name} 不一致");
        }
    }
}
