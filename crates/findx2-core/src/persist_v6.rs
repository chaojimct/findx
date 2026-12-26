//! v6 增量持久化：分段文件 + 原子 manifest。
//!
//! ## 为什么需要 v6
//! v5 `index.bin` 是单个 500MB+ 快照，每次落盘全量重写（`save_index_bin`），
//! 且序列化期间持 `index_store()` 读锁 5-15 秒——期间所有 USN 写锁被饿死，
//! 任务管理器里就是周期性的 `0% CPU + 100MB/s 磁盘`。
//!
//! ## v6 布局（`<index>.v6/` 目录）
//! - `manifest.json`：版本/代数/各段长度/游标，原子 tmp+rename 提交（commit 点）。
//! - `entries.dat`：`N×32B` 定长记录，原地 pwrite + 尾部追加。
//! - `frns.dat`：`N×8B`，同上。
//! - `dirs.dat`：`D×24B`，同上（实践中只追加）。
//! - `ranges.dat`：`D×8B`，同上（恒 `(0,0)` 追加）。
//! - `names.dat`：变长名池，只追加（改名追加新串，旧串泄漏，下次全量回收）。
//! - `dirpaths.dat`：通常为空；增量期间不可变（变了就走全量）。
//! - `ext_filter` / `deleted` 位图**不在盘上**：纯派生数据，load 时从
//!   `entries.attrs` + 名字重建（与内存状态恒一致，因为每次变更双写）。
//!
//! ## 崩溃一致性（commit 协议）
//! 1. 读 manifest（M），各文件截到 M 长度（丢弃上次崩溃的 torn tail）。
//! 2. 回放本批 Mutation：原地 pwrite / 尾部 append，逐个校验偏移（对不上 → NeedFull）。
//! 3. `sync_all` 全部数据文件。
//! 4. 原子 rename 新 manifest（代数+1，长度=内存快照长度，游标=内存当前游标）。
//!
//! - 崩溃在 4 之前：manifest 还是旧的，文件多余 tail 下次被截掉；游标也是旧的，
//!   重启从旧游标回放 USN，幂等重做（`upsert`/`delete` 均幂等，names 泄漏无害）。
//! - 崩溃在 4 之后：全部 durable。
//! - 原地 patch（16/32B）小于扇区，NTFS 上原子。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use roaring::RoaringBitmap;

use crate::index::{DirEntry, FileEntry, FrnIdxMap, IndexStore, Mutation, VolumeState};
use crate::persist::{
    dir_entry_from_bytes, file_entry_from_disk_bytes_v7, load_exclude_sidecar,
    mount_trigram_sidecars, FILE_ENTRY_V7_DISK_SIZE,
};
use crate::Result;

/// 分段目录的布局版本。
///
/// - v6：`entries.dat` 32B/条，无 `allocated`；
/// - v7：`FileEntry` 加了 `allocated`，`entries.dat` 40B/条；
/// - **v8**：`allocated` 外移到独立列 `allocated.dat`（8B/条），`entries.dat` 回到 32B/条
///   （与内存 `FileEntry` 逐字节一致，整段 memcpy 可读）；加载时 `allocated.dat` 走 mmap
///   按需缺页，稳态 RSS 近零。
/// - **v8 布局 + 分块 zstd 压缩快照（manifest version 9，W3）**：全量快照把 entries/frns/
///   dirs/ranges/names/dirpaths 写成带块索引/校验的 `.zst` 容器（`persist_zst.rs`），
///   `allocated.dat` 仍为独立原始列（mmap）；加载时按块并行解压。v8 原始段保持可读；
///   在压缩代际上做增量提交时先解压为原始 v8 代际再原位打补丁（见 `persist_tx`），
///   下一次全量快照重新压缩。v6/v7 老库仍可读，首次增量提交自动触发一次全量快照。
pub const V6_VERSION: u32 = 9;
/// 未压缩 v8 原始段代际（增量提交产物；仍可读）。
pub(crate) const V8_RAW_VERSION: u32 = 8;
/// v6 段目录的 `entries.dat` 条目尺寸（`allocated` 缺失，加载时落 0）。
pub(crate) const ENTRY_SIZE_V6: usize = 32;
/// v8 `entries.dat` 条目尺寸（= 内存 `FileEntry` 32B）。
pub(crate) const ENTRY_SIZE: usize = crate::persist::FILE_ENTRY_V5_DISK_SIZE; // 32
/// v7 `entries.dat` 条目尺寸（`allocated` 内联）。
pub(crate) const ENTRY_SIZE_V7: usize = FILE_ENTRY_V7_DISK_SIZE; // 40
/// v8 `allocated.dat` 每条目字节数（u64 LE）。
pub(crate) const ALLOC_SIZE: usize = 8;
pub(crate) const FRN_SIZE: usize = 8;
pub(crate) const DIR_SIZE: usize = 24;
pub(crate) const RANGE_SIZE: usize = 8;

pub(crate) const F_MANIFEST: &str = "manifest.json";
pub(crate) const F_ENTRIES: &str = "entries.dat";
pub(crate) const F_ALLOCATED: &str = "allocated.dat";
pub(crate) const F_FRNS: &str = "frns.dat";
pub(crate) const F_DIRS: &str = "dirs.dat";
pub(crate) const F_RANGES: &str = "ranges.dat";
pub(crate) const F_NAMES: &str = "names.dat";
pub(crate) const F_DIRPATHS: &str = "dirpaths.dat";

/// v9 压缩快照的段文件名（分块 zstd 容器）。
pub(crate) const F_ENTRIES_ZST: &str = "entries.zst";
pub(crate) const F_FRNS_ZST: &str = "frns.zst";
pub(crate) const F_DIRS_ZST: &str = "dirs.zst";
pub(crate) const F_RANGES_ZST: &str = "ranges.zst";
pub(crate) const F_NAMES_ZST: &str = "names.zst";
pub(crate) const F_DIRPATHS_ZST: &str = "dirpaths.zst";

/// manifest 里记录的单个压缩段块信息（块索引/校验摘要）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct V6SegmentBlock {
    /// 解压后的原始字节数。
    pub raw_len: u64,
    /// 解压后原始字节的 crc32（整段）。
    pub crc32: u32,
    /// 容器内的块数。
    pub chunk_count: u32,
}

/// 某代际版本下快照由哪些文件承载（含 `allocated.dat`；v6 无该列）。
pub(crate) fn segment_file_names(version: u32) -> Vec<&'static str> {
    if version >= 9 {
        vec![
            F_ENTRIES_ZST, F_ALLOCATED, F_FRNS_ZST, F_DIRS_ZST, F_RANGES_ZST, F_NAMES_ZST,
            F_DIRPATHS_ZST,
        ]
    } else if version >= 7 {
        vec![F_ENTRIES, F_ALLOCATED, F_FRNS, F_DIRS, F_RANGES, F_NAMES, F_DIRPATHS]
    } else {
        vec![F_ENTRIES, F_FRNS, F_DIRS, F_RANGES, F_NAMES, F_DIRPATHS]
    }
}

/// v6 存储目录定位。`index.bin` → `index.bin.v6/`。
#[derive(Debug, Clone)]
pub struct V6Layout {
    pub dir: PathBuf,
    pub index_bin: PathBuf,
}

impl V6Layout {
    pub fn for_index(index_bin: &Path) -> Self {
        let mut dir = index_bin.as_os_str().to_owned();
        dir.push(".v6");
        Self {
            dir: PathBuf::from(dir),
            index_bin: index_bin.to_owned(),
        }
    }

    pub fn manifest_exists(&self) -> bool {
        self.dir.join(crate::persist_tx::F_PUBLISHED).is_file() || self.dir.join(F_MANIFEST).is_file()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct V6Volume {
    pub letter: u8,
    pub serial: u32,
    pub journal_id: u64,
    pub last_usn: u64,
    pub first_entry_idx: u32,
    /// 旧代（2.7.1 及更早的某些构建）没有这两个字段：缺省时按盘符补全，
    /// 否则新 CLI 读旧 v6 会 "missing field root_prefix" 直接回退 v5。
    #[serde(default)]
    pub root_prefix: String,
    #[serde(default)]
    pub volume_id: String,
}

impl From<&VolumeState> for V6Volume {
    fn from(v: &VolumeState) -> Self {
        Self {
            letter: v.volume_letter,
            serial: v.volume_serial,
            journal_id: v.usn_journal_id,
            last_usn: v.last_usn,
            first_entry_idx: v.first_entry_idx,
            root_prefix: v.root_prefix.clone(),
            volume_id: v.volume_id.clone(),
        }
    }
}

impl From<&V6Volume> for VolumeState {
    fn from(v: &V6Volume) -> Self {
        let mut out = Self {
            volume_letter: v.letter,
            volume_serial: v.serial,
            usn_journal_id: v.journal_id,
            last_usn: v.last_usn,
            first_entry_idx: v.first_entry_idx,
            root_prefix: v.root_prefix.clone(),
            volume_id: v.volume_id.clone(),
        };
        // 旧 manifest 缺正文字段：按盘符补 root_prefix/volume_id。
        out.infer_legacy_windows_identity();
        out
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct V6Manifest {
    pub version: u32,
    pub generation: u64,
    pub entry_count: usize,
    pub dir_count: usize,
    pub names_len: usize,
    pub dir_paths_len: usize,
    pub metadata_ready: bool,
    pub volumes: Vec<V6Volume>,
    /// Last WAL frame folded into this generation (0 = pre-WAL / unknown:
    /// recovery replays everything found).
    #[serde(default)]
    pub wal_seq: u64,
    /// v9 压缩快照：各 `.zst` 段的块数/原始长度/整段 crc32；老版本为空。
    #[serde(default)]
    pub segments: BTreeMap<String, V6SegmentBlock>,
}

/// commit 时调用方（持有 store 锁）一次性快照的提交批。
/// 内存快照 + drain 出来的日志，文件 IO 时不再碰 store。
/// `tri_pending` 随主数据一起快照、随 manifest 一起落盘（`.tri.pending` 边车），
/// 否则重启后改名条目会从剪枝候选里漏掉（v5 同理，见 `save_trigram_sidecars`）。
#[derive(Debug)]
pub struct CommitBatch {
    pub mutations: Vec<Mutation>,
    pub entry_count: usize,
    pub dir_count: usize,
    pub names_len: usize,
    pub dir_paths_len: usize,
    pub metadata_ready: bool,
    pub volumes: Vec<VolumeState>,
    pub tri_pending: RoaringBitmap,
    /// `trigram.snapshot_entry_count()`，无边车时为 0（此时不写 pending 边车）。
    pub tri_snap: u32,
    pub has_trigram: bool,
    /// WAL seq assigned at append time (0 = not yet journaled). Published
    /// into the generation manifest so recovery knows what is folded.
    pub wal_seq: u64,
}

impl CommitBatch {
    pub fn is_empty(&self) -> bool {
        self.mutations.is_empty()
    }
}

#[derive(Debug)]
pub enum CommitOutcome {
    Delta {
        applied: usize,
        bytes: u64,
        generation: u64,
    },
    /// 调用方应降级走全量分段重写（`v6_save_full`）。
    NeedFull { reason: String },
}

pub(crate) fn read_legacy_manifest(layout: &V6Layout) -> Result<V6Manifest> {
    let p = layout.file(F_MANIFEST);
    let bytes = std::fs::read(&p)
        .map_err(|e| crate::Error::Persist(format!("v6 读 manifest 失败 {}: {e}", p.display())))?;
    let m: V6Manifest = serde_json::from_slice(&bytes)
        .map_err(|e| crate::Error::Persist(format!("v6 manifest 解析失败: {e}")))?;
    if m.version < 6 || m.version > V6_VERSION {
        return Err(crate::Error::Persist(format!(
            "v6 manifest 版本 {} 不受支持（期望 6..={V6_VERSION}）",
            m.version
        )));
    }
    Ok(m)
}

/// 按 manifest 版本决定 `entries.dat` 的条目尺寸：v7 为 40B（内联 allocated），
/// v6 与 v8 都是 32B。
fn entry_size_for(version: u32) -> usize {
    if version == 7 { ENTRY_SIZE_V7 } else { ENTRY_SIZE }
}

pub fn v6_save_full(layout: &V6Layout, store: &IndexStore) -> Result<u64> {
    crate::persist_tx::save_full_generation(layout, store, crate::wal::wal_current_tip(&layout.dir))
}

/// Full snapshot with an explicit WAL coverage point. Use when the caller
/// knows exactly what is folded (fold path passes the take tip); the
/// default above claims the live tip, which is only sound for standalone
/// snapshots that fold the whole RAM store (boot conversion, CLI rebuilds).
pub fn v6_save_full_at(layout: &V6Layout, store: &IndexStore, wal_seq: u64) -> Result<u64> {
    crate::persist_tx::save_full_generation(layout, store, wal_seq)
}

/// 解析 `entries.dat`。返回 `(条目, allocated 列)`：
/// - v8：32B 紧凑布局 → `allocated` 列由调用方从 `allocated.dat` mmap 挂载（返回空 Vec 占位）；
/// - v7：40B 内联布局 → 拆出 `allocated` 列（内存列）；
/// - v6：32B 无 `allocated` → 全 0（未知）。
fn parse_entries(buf: &[u8], version: u32) -> Result<(Vec<FileEntry>, Vec<u64>)> {
    let entry_size = entry_size_for(version);
    if buf.len() % entry_size != 0 {
        return Err(crate::Error::Persist(format!(
            "v6 entries 长度 {} 非条目尺寸 {entry_size} 的整数倍",
            buf.len()
        )));
    }
    if version >= 8 {
        let mut out = Vec::with_capacity(buf.len() / ENTRY_SIZE);
        crate::persist::bulk_copy_or_parse_v5(buf, &mut out);
        return Ok((out, Vec::new()));
    }
    if version == 7 {
        let n = buf.len() / ENTRY_SIZE_V7;
        let mut out = Vec::with_capacity(n);
        let mut allocs = Vec::with_capacity(n);
        for chunk in buf.chunks_exact(ENTRY_SIZE_V7) {
            let mut a = [0u8; ENTRY_SIZE_V7];
            a.copy_from_slice(chunk);
            let (e, al) = file_entry_from_disk_bytes_v7(&a);
            out.push(e);
            allocs.push(al);
        }
        return Ok((out, allocs));
    }
    // v6（32 字节）没有 `allocated` → 列全 0（未知）。
    let mut out = Vec::with_capacity(buf.len() / ENTRY_SIZE_V6);
    crate::persist::bulk_copy_or_parse_v5(buf, &mut out);
    let allocs = vec![0u64; out.len()];
    Ok((out, allocs))
}

fn parse_frns(buf: &[u8]) -> Result<Vec<u64>> {
    if buf.len() % FRN_SIZE != 0 {
        return Err(crate::Error::Persist("v6 frns 长度非 8 整数倍".into()));
    }
    let n = buf.len() / FRN_SIZE;
    let mut out = vec![0u64; n];
    // LE 假设：x86_64 Windows 小端，磁盘即 LE，直接转写即可。
    out.as_mut_slice()
        .copy_from_slice(unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u64, n) });
    Ok(out)
}

fn parse_dirs(buf: &[u8]) -> Result<Vec<DirEntry>> {
    if buf.len() % DIR_SIZE != 0 {
        return Err(crate::Error::Persist("v6 dirs 长度非 24 整数倍".into()));
    }
    let mut out = Vec::with_capacity(buf.len() / DIR_SIZE);
    for chunk in buf.chunks_exact(DIR_SIZE) {
        let mut a = [0u8; DIR_SIZE];
        a.copy_from_slice(chunk);
        out.push(dir_entry_from_bytes(&a));
    }
    Ok(out)
}

fn parse_ranges(buf: &[u8], n: usize) -> Result<Vec<(u32, u32)>> {
    if buf.len() != n * RANGE_SIZE {
        return Err(crate::Error::Persist("v6 ranges 长度与目录数不一致".into()));
    }
    let mut out = Vec::with_capacity(n);
    for chunk in buf.chunks_exact(RANGE_SIZE) {
        let a = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
        let b = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
        out.push((a, b));
    }
    Ok(out)
}

/// 从 entries 重建 `ext_filter`（两遍计数 + `from_sorted_iter`，与建库同速）。
fn rebuild_ext(entries: &[FileEntry]) -> [Option<RoaringBitmap>; 256] {
    use rayon::prelude::*;
    let mut counts = [0usize; 256];
    for e in entries.iter() {
        counts[e.ext_hash_u8() as usize] += 1;
    }
    let mut buckets: Vec<Vec<u32>> = counts.iter().map(|&c| Vec::with_capacity(c)).collect();
    for (i, e) in entries.iter().enumerate() {
        buckets[e.ext_hash_u8() as usize].push(i as u32);
    }
    let vec: Vec<Option<RoaringBitmap>> = buckets
        .into_par_iter()
        .map(|ids| {
            if ids.is_empty() {
                None
            } else {
                Some(RoaringBitmap::from_sorted_iter(ids.into_iter()).expect("v6 ext sorted"))
            }
        })
        .collect();
    vec.try_into().expect("256 ext buckets")
}

fn rebuild_deleted(entries: &[FileEntry]) -> RoaringBitmap {
    let ids: Vec<u32> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.is_deleted())
        .map(|(i, _)| i as u32)
        .collect();
    if ids.is_empty() {
        RoaringBitmap::new()
    } else {
        RoaringBitmap::from_sorted_iter(ids.into_iter()).expect("v6 deleted sorted")
    }
}

pub fn v6_load(layout: &V6Layout) -> Result<IndexStore> {
    crate::persist_tx::load_current(layout)
}

pub(crate) fn load_legacy_flat(layout: &V6Layout) -> Result<IndexStore> {
    let m = read_legacy_manifest(layout)?;
    load_from_dir(&layout.dir, &layout.index_bin, &m, None, None, true)
}

pub(crate) fn load_from_dir(
    dir: &std::path::Path,
    index_bin: &Path,
    m: &V6Manifest,
    tri: Option<std::path::PathBuf>,
    pending: Option<std::path::PathBuf>,
    use_classic_trigram: bool,
) -> Result<IndexStore> {
    let layout_index = index_bin;
    let entry_count = m.entry_count;
    let dir_count = m.dir_count;

    let esz = entry_size_for(m.version);
    // S3：各段独立文件，冷加载时并行 read_exact 把顺序读变成一次并行 I/O；
    // v8 起 `allocated.dat` 不读进内存，而是 mmap 按需缺页（在 assemble 前挂载）。
    // v9：各段为分块 zstd 容器，六个段各起一线程并发读取+按块并行解压。
    let (entries_raw, frns_raw, dirs_raw, ranges_raw, names_raw, dir_paths_raw) = if m.version >= 9 {
        let r = read_all_raw_segments(dir, m)?;
        (r.entries, r.frns, r.dirs, r.ranges, r.names, r.dirpaths)
    } else {
        std::thread::scope(|sc| -> Result<_> {
            let h_entries = sc.spawn(|| read_section_in(dir, F_ENTRIES, entry_count * esz));
            let h_frns = sc.spawn(|| read_section_in(dir, F_FRNS, entry_count * FRN_SIZE));
            let h_dirs = sc.spawn(|| read_section_in(dir, F_DIRS, dir_count * DIR_SIZE));
            let h_ranges = sc.spawn(|| read_section_in(dir, F_RANGES, dir_count * RANGE_SIZE));
            let h_names = sc.spawn(|| read_section_in(dir, F_NAMES, m.names_len));
            let h_dirpaths = sc.spawn(|| read_section_in(dir, F_DIRPATHS, m.dir_paths_len));
            let join = |h: std::thread::ScopedJoinHandle<'_, Result<Vec<u8>>>| -> Result<Vec<u8>> {
                h.join().map_err(|_| crate::Error::Persist("v6 段读取线程 panic".into()))?
            };
            Ok((join(h_entries)?, join(h_frns)?, join(h_dirs)?, join(h_ranges)?, join(h_names)?, join(h_dirpaths)?))
        })?
    };
    let (entries, allocations) = parse_entries(&entries_raw, m.version)?;
    let allocated = if m.version >= 8 {
        // v8：allocated.dat 直接 mmap（按需缺页，稳态 RSS 近零）。
        crate::AllocCol::map_file(&dir.join(F_ALLOCATED), entry_count)?
    } else {
        crate::AllocCol::from_vec(allocations)
    };
    let frns = parse_frns(&frns_raw)?;
    if frns.len() != entries.len() {
        return Err(crate::Error::Persist("v6 frns 与 entries 不等长".into()));
    }
    let dirs = parse_dirs(&dirs_raw)?;
    let ranges = parse_ranges(&ranges_raw, dir_count)?;
    let names_buf = names_raw;
    let dir_paths_buf = dir_paths_raw;

    let mut store = assemble_v6_store(entries, allocated, frns, dirs, ranges, names_buf, dir_paths_buf, m, layout_index)?;
    if tri.is_some() || pending.is_some() {
        let (trigram, tri_pending) = mount_generation_trigram(tri, pending, store.entries.len());
        store.trigram = trigram;
        store.tri_pending = tri_pending;
    } else if use_classic_trigram {
        let (trigram, tri_pending) = mount_trigram_sidecars(index_bin, store.entries.len());
        store.trigram = trigram;
        store.tri_pending = tri_pending;
    }
    Ok(store)
}

fn mount_generation_trigram(
    tri: Option<std::path::PathBuf>,
    pending: Option<std::path::PathBuf>,
    entry_count: usize,
) -> (Option<std::sync::Arc<crate::trigram::TrigramIndex>>, roaring::RoaringBitmap) {
    let trigram = match tri {
        Some(p) => crate::trigram::TrigramIndex::load(&p).ok().flatten().map(std::sync::Arc::new),
        None => None,
    };
    let mut tri_pending = roaring::RoaringBitmap::new();
    if let (Some(t), Some(p)) = (trigram.as_ref(), pending) {
        if let Some((bm, snap)) = crate::trigram::load_pending_from_path(&p) {
            if snap == t.snapshot_entry_count() {
                tri_pending = bm;
                for i in t.snapshot_entry_count()..entry_count as u32 { tri_pending.insert(i); }
            } else {
                crate::progress!("trigram：generation pending snap mismatch; pruning disabled this load");
                return (None, roaring::RoaringBitmap::new());
            }
        }
    }
    (trigram, tri_pending)
}

fn assemble_v6_store(
    entries: Vec<crate::index::FileEntry>,
    allocated: crate::AllocCol,
    frns: Vec<u64>,
    dirs: Vec<crate::index::DirEntry>,
    ranges: Vec<(u32, u32)>,
    names_buf: Vec<u8>,
    dir_paths_buf: Vec<u8>,
    m: &V6Manifest,
    index_bin: &Path,
) -> Result<IndexStore> {
    let mut dir_index = FrnIdxMap::with_capacity(dirs.len());
    for (i, d) in dirs.iter().enumerate() {
        dir_index.push_unsorted(d.frn, i as u32);
    }
    dir_index.finalize_build();

    let mut frn_to_entry = FrnIdxMap::with_capacity(frns.len());
    for (i, fr) in frns.iter().enumerate() {
        if *fr != 0 {
            frn_to_entry.push_unsorted(*fr, i as u32);
        }
    }
    frn_to_entry.finalize_build();

    let ext_filter = rebuild_ext(&entries);
    let deleted = rebuild_deleted(&entries);
    let volumes: Vec<VolumeState> = m.volumes.iter().map(VolumeState::from).collect();
    let excluded_dirs = load_exclude_sidecar(index_bin);
    crate::progress!(
        "v6 加载：{} 条目 / {} 目录（generation {}）",
        entries.len(),
        dirs.len(),
        m.generation,
    );
    // 策略排除位图是运行期字段：从 attrs 重建（不进 index.bin，无格式变更）。
 let policy_excluded: RoaringBitmap = {
        let mut bm = RoaringBitmap::new();
        for (i, e) in entries.iter().enumerate() {
            if e.attrs & FileEntry::ATTR_POLICY_EXCLUDED != 0 { bm.insert(i as u32); }
        }
        bm
    };
    let (name_starts, name_traits) = crate::index::scan_name_tables(&names_buf);
    let mut store = IndexStore {
        names_buf: names_buf.into(),
        name_starts: name_starts.into(),
        name_traits: name_traits.into(),
        entries: entries.into(),
        allocated,
        dirs: dirs.into(),
        dir_index,
        dir_paths_buf: dir_paths_buf.into(),
        dir_path_ranges: ranges.into(),
        volumes,
        ext_filter,
        deleted,
        policy_excluded,
        frns: frns.into(),
        frn_to_entry,
        metadata_ready: m.metadata_ready,
        trigram: None,
        tri_pending: RoaringBitmap::new(),
        cjk_names: RoaringBitmap::new(),
        excluded_dirs,
        policy: findx2_policy::IndexPolicy::default(),
        matcher: None,
        mutation_log: None,
        legacy_global_scope: false,
        // 段目录 v6 的 `entries.dat` 是 32 字节/条、没有 `allocated`；
        // v7 起才有（v8 起在独立列 `allocated.dat`）。老库置 false 让服务端补采一次物理占用。
        allocated_ready: m.version >= 7,
    };
    store.rebuild_scoped_identity_maps()?;
    store.rebuild_cjk_bitmap();
    store.ensure_growth_headroom();
    Ok(store)
}

fn read_section_in(dir: &std::path::Path, name: &str, expect_len: usize) -> Result<Vec<u8>> {
    let p = dir.join(name);
    let f = File::open(&p)
        .map_err(|e| crate::Error::Persist(format!("v6 缺段 {}: {e}", p.display())))?;
    let meta = f
        .metadata()
        .map_err(|e| crate::Error::Persist(format!("v6 stat 失败: {e}")))?;
    if (meta.len() as usize) < expect_len {
        return Err(crate::Error::Persist(format!(
            "v6 段 {} 长度 {} 小于 manifest 期望 {}（文件损坏，走全量重建）",
            p.display(),
            meta.len(),
            expect_len
        )));
    }
    let mut f = f;
    let mut buf = vec![0u8; expect_len];
    if expect_len > 0 {
        f.read_exact(&mut buf)
            .map_err(|e| crate::Error::Persist(format!("v6 读段失败: {e}")))?;
    }
    Ok(buf)
}

/// v9 压缩代际解压后的六段原始字节（用于加载与增量提交时的解压重基）。
pub(crate) struct RawSegments {
    pub entries: Vec<u8>,
    pub frns: Vec<u8>,
    pub dirs: Vec<u8>,
    pub ranges: Vec<u8>,
    pub names: Vec<u8>,
    pub dirpaths: Vec<u8>,
}

/// manifest 推导某压缩段的期望原始长度。
fn compressed_segment_raw_len(m: &V6Manifest, name: &str) -> usize {
    match name {
        F_ENTRIES_ZST => m.entry_count * entry_size_for(m.version),
        F_FRNS_ZST => m.entry_count * FRN_SIZE,
        F_DIRS_ZST => m.dir_count * DIR_SIZE,
        F_RANGES_ZST => m.dir_count * RANGE_SIZE,
        F_NAMES_ZST => m.names_len,
        F_DIRPATHS_ZST => m.dir_paths_len,
        _ => 0,
    }
}

/// 读取并校验一个分块 zstd 段文件，返回解压后的原始字节。
/// manifest 的 `segments` 记录（若存在）提供整段 crc 与块数双重校验。
pub(crate) fn read_compressed_section(
    dir: &std::path::Path,
    name: &str,
    expected_raw_len: usize,
    meta: Option<&V6SegmentBlock>,
) -> Result<Vec<u8>> {
    let p = dir.join(name);
    let file = std::fs::read(&p)
        .map_err(|e| crate::Error::Persist(format!("v9 缺压缩段 {}: {e}", p.display())))?;
    if let Some(b) = meta {
        if b.raw_len != expected_raw_len as u64 {
            return Err(crate::Error::Persist(format!(
                "v9 压缩段 {name} manifest raw_len {} 与推导长度 {expected_raw_len} 不一致",
                b.raw_len
            )));
        }
    }
    crate::persist_zst::decode_chunked(
        &file,
        expected_raw_len,
        meta.map(|b| b.crc32),
        meta.map(|b| b.chunk_count),
    )
    .map_err(|e| crate::Error::Persist(format!("{e}（段 {name}）")))
}

fn read_all_raw_segments(dir: &std::path::Path, m: &V6Manifest) -> Result<RawSegments> {
    let spec = |name: &'static str| (name, compressed_segment_raw_len(m, name), m.segments.get(name));
    std::thread::scope(|sc| -> Result<RawSegments> {
        let (n_e, l_e, b_e) = spec(F_ENTRIES_ZST);
        let (n_f, l_f, b_f) = spec(F_FRNS_ZST);
        let (n_d, l_d, b_d) = spec(F_DIRS_ZST);
        let (n_r, l_r, b_r) = spec(F_RANGES_ZST);
        let (n_n, l_n, b_n) = spec(F_NAMES_ZST);
        let (n_dp, l_dp, b_dp) = spec(F_DIRPATHS_ZST);
        let h_entries = sc.spawn(move || read_compressed_section(dir, n_e, l_e, b_e));
        let h_frns = sc.spawn(move || read_compressed_section(dir, n_f, l_f, b_f));
        let h_dirs = sc.spawn(move || read_compressed_section(dir, n_d, l_d, b_d));
        let h_ranges = sc.spawn(move || read_compressed_section(dir, n_r, l_r, b_r));
        let h_names = sc.spawn(move || read_compressed_section(dir, n_n, l_n, b_n));
        let h_dirpaths = sc.spawn(move || read_compressed_section(dir, n_dp, l_dp, b_dp));
        let join = |h: std::thread::ScopedJoinHandle<'_, Result<Vec<u8>>>| -> Result<Vec<u8>> {
            h.join()
                .map_err(|_| crate::Error::Persist("v9 段解压线程 panic".into()))?
        };
        Ok(RawSegments {
            entries: join(h_entries)?,
            frns: join(h_frns)?,
            dirs: join(h_dirs)?,
            ranges: join(h_ranges)?,
            names: join(h_names)?,
            dirpaths: join(h_dirpaths)?,
        })
    })
}

/// 增量提交遇到压缩代际（v9）时：解压六段原始字节，供调用方写出原始 v8 代际后在原位打补丁。
pub(crate) fn decompress_generation_segments(
    dir: &std::path::Path,
    m: &V6Manifest,
) -> Result<RawSegments> {
    read_all_raw_segments(dir, m)
}

/// 优先 published 代际 / 旧扁平 v6，回退 v5。
/// 已发布代际完整性失败时不与扁平遗留段混装；若仍有 v5 单文件则回退该只读副本。
pub fn load_store_auto(index_bin: &Path) -> Result<IndexStore> {
    let layout = V6Layout::for_index(index_bin);
    if crate::persist_tx::has_published(&layout) || layout.dir.join(F_MANIFEST).is_file() {
        match v6_load(&layout) {
            Ok(s) => return Ok(s),
            Err(e) => {
                crate::progress!("v6 加载失败（{e:#}），回退 v5");
                if index_bin.is_file() {
                    return crate::persist::load_index_bin(index_bin);
                }
                return Err(e);
            }
        }
    }
    crate::persist::load_index_bin(index_bin)
}

pub fn v6_try_commit(layout: &V6Layout, batch: &CommitBatch) -> Result<CommitOutcome> {
    crate::persist_tx::try_commit_generation(layout, batch)
}
