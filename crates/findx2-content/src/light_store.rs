//! P2 轻量内容索引存储：多段 + 原子 manifest + 墓碑 + 真实 `ContentIndex` 接口。
//!
//! 磁盘布局（目录内）：
//! - `light_manifest.json`：原子切换的清单（generation / segments / tombstones / live_docs）。
//! - `seg-<id>.fxlight`：不可变倒排段（见 `light` 模块：gram 倒排 + 96-bit 指纹去重 + mmap + 压缩文本）。
//! - `seg-<id>.fxmeta`：与段文档一一对应的元数据（path/flags/tags，mmap + key 有序表）。
//! - `tombstones-<gen>.bin`：删除键（key, hide_before_segment_id）；upsert 由新段 id 优先覆盖，不写墓碑。
//! - `meta.json` / `schema_version.json`：兼容现有服务/CLI 的存在性与 schema 检查。
//!
//! 查询语义由轻量引擎自己实现（CJK 单字/相邻字对、ASCII 3-gram、短词/前缀 token），
//! 元数据过滤、匹配模式（Exact/All/Any）、摘要/高亮/全窗/全文、拼音辅库查询均与旧
//! Tantivy 路径保持同一公开接口；旧 Tantivy 目录仍由旧引擎打开，实现可回退。

use crate::index::{
    doc_key, ContentDocFlags, ContentHit, DocMeta, MatchMode, SNIPPET_LIST_BUDGET_MS,
    SNIPPET_LIST_MAX_BYTES,
};
use crate::light::{
    analyze_query_grams, bloom_may_contain_all, prefix_query_grams, LightIndex, LightIndexBuilder,
};
use crate::{Error, Result};
use memmap2::{Mmap, MmapOptions};
use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

const MANIFEST_FILE: &str = "light_manifest.json";
const META_MARKER_FILE: &str = "meta.json";
const SCHEMA_VERSION_FILE: &str = "schema_version.json";
const SM_MAGIC: &[u8; 8] = b"FXLMDOC1";
const SM_VERSION: u32 = 1;
const SM_HEADER_LEN: usize = 64;
const TOMB_MAGIC: &[u8; 8] = b"FXTOMB01";
const TOMB_HEADER_LEN: usize = 24;
const LIGHT_SCHEMA_VERSION: u32 = crate::index::SCHEMA_VERSION;

fn io_err(path: &Path, e: std::io::Error) -> Error {
    Error::Io(path.display().to_string(), e)
}

fn index_err(msg: impl Into<String>) -> Error {
    Error::Index(msg.into())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DocMetaRecord {
    pub frn: u64,
    pub volume_id: String,
    pub path: String,
    pub mtime: u64,
    pub size: u64,
    /// 位标志：0 macros / 1 external_links / 2 signed / 3 encrypted / 4 old_format /
    /// 5 partial / 6 comments / 7 revisions / 8 hidden_text / 9 embedded / 10 headers / 11 ocr。
    pub flags: u64,
    pub tags: Vec<String>,
}

impl DocMetaRecord {
    pub fn from_doc_meta(meta: &DocMeta) -> Self {
        let m = &meta.meta;
        let mut flags = 0u64;
        let mut set = |bit: u32, on: bool| {
            if on {
                flags |= 1u64 << bit;
            }
        };
        set(0, m.facts.macros);
        set(1, m.facts.external_links > 0);
        set(2, m.facts.signatures > 0);
        set(3, m.facts.encrypted || m.facts.rights_managed);
        set(4, m.facts.old_format);
        set(5, m.flags.partial);
        set(6, m.flags.has_comments);
        set(7, m.flags.has_revisions);
        set(8, m.flags.has_hidden_text);
        set(9, m.flags.has_embedded);
        set(10, m.flags.has_headers);
        set(11, m.ocr_images > 0);
        let mut tags: Vec<String> = meta
            .tags
            .iter()
            .map(|t| crate::index::tag_term_value(t))
            .filter(|t| !t.is_empty())
            .collect();
        tags.sort();
        tags.dedup();
        Self {
            frn: meta.frn,
            volume_id: meta.volume_id.clone(),
            path: meta.path.clone(),
            mtime: meta.mtime,
            size: meta.size,
            flags,
            tags,
        }
    }

    pub fn has(&self, bit: u32) -> bool {
        self.flags & (1u64 << bit) != 0
    }

    pub fn to_doc_meta(&self) -> DocMeta {
        DocMeta {
            frn: self.frn,
            volume_id: self.volume_id.clone(),
            path: self.path.clone(),
            mtime: self.mtime,
            size: self.size,
            meta: crate::extract::ExtractMeta {
                facts: crate::facts::DocFacts {
                    old_format: self.has(4),
                    macros: self.has(0),
                    external_links: u32::from(self.has(1)),
                    signatures: u32::from(self.has(2)),
                    encrypted: self.has(3),
                    rights_managed: false,
                },
                props: crate::facts::DocProps::default(),
                flags: crate::facts::ContentFlags {
                    has_comments: self.has(6),
                    has_revisions: self.has(7),
                    has_hidden_text: self.has(8),
                    has_embedded: self.has(9),
                    has_headers: self.has(10),
                    partial: self.has(5),
                    partial_reasons: Vec::new(),
                },
                ocr_images: u32::from(self.has(11)),
                ocr_chars: 0,
            },
            tags: self.tags.clone(),
            fingerprint: None,
        }
    }

    pub fn content_flags(&self) -> ContentDocFlags {
        ContentDocFlags {
            has_macros: self.has(0),
            encrypted: self.has(3),
            partial: self.has(5),
        }
    }
}

// ---------------------------------------------------------------------------
// Segment metadata file
// ---------------------------------------------------------------------------

fn read_u32(bytes: &[u8], off: usize) -> Result<u32> {
    let raw = bytes
        .get(off..off + 4)
        .ok_or_else(|| index_err("light meta: u32 out of bounds"))?;
    Ok(u32::from_le_bytes(raw.try_into().unwrap()))
}

fn read_u64(bytes: &[u8], off: usize) -> Result<u64> {
    let raw = bytes
        .get(off..off + 8)
        .ok_or_else(|| index_err("light meta: u64 out of bounds"))?;
    Ok(u64::from_le_bytes(raw.try_into().unwrap()))
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub struct SegmentMetaBuilder {
    docs: Vec<DocMetaRecord>,
}

impl Default for SegmentMetaBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl SegmentMetaBuilder {
    pub fn new() -> Self {
        Self { docs: Vec::new() }
    }

    pub fn push(&mut self, meta: DocMetaRecord) -> u32 {
        let id = self.docs.len() as u32;
        self.docs.push(meta);
        id
    }

    pub fn finish(self, path: &Path) -> Result<()> {
        let doc_count = self.docs.len() as u32;
        let mut records = Vec::new();
        let mut offsets = Vec::with_capacity(self.docs.len() + 1);
        let off_keys = SM_HEADER_LEN as u64;
        let off_offsets = off_keys + 16 * doc_count as u64;
        let off_records = off_offsets + 8 * (doc_count as u64 + 1);
        offsets.push(off_records);
        let mut cursor = off_records;
        for meta in &self.docs {
            let blob = serde_json::to_vec(meta)
                .map_err(|e| index_err(format!("light meta 序列化失败: {e}")))?;
            records.extend_from_slice(&blob);
            cursor += blob.len() as u64;
            offsets.push(cursor);
        }

        let mut key_pairs: Vec<(u64, u32)> = self
            .docs
            .iter()
            .enumerate()
            .map(|(i, m)| (doc_key(&m.volume_id, m.frn), i as u32))
            .collect();
        key_pairs.sort_unstable_by_key(|(k, _)| *k);

        let total_len = cursor;
        let mut out = Vec::with_capacity(total_len as usize);
        out.extend_from_slice(SM_MAGIC);
        push_u32(&mut out, SM_VERSION);
        push_u32(&mut out, doc_count);
        push_u64(&mut out, off_keys);
        push_u64(&mut out, off_offsets);
        push_u64(&mut out, off_records);
        push_u64(&mut out, total_len);
        push_u64(&mut out, 0);
        push_u64(&mut out, 0);
        debug_assert_eq!(out.len(), SM_HEADER_LEN);
        for (key, doc_id) in key_pairs {
            push_u64(&mut out, key);
            push_u32(&mut out, doc_id);
            push_u32(&mut out, 0);
        }
        for off in &offsets {
            push_u64(&mut out, *off);
        }
        out.extend_from_slice(&records);
        debug_assert_eq!(out.len() as u64, total_len);

        let tmp = tmp_sibling(path);
        {
            let mut f = File::create(&tmp).map_err(|e| io_err(&tmp, e))?;
            f.write_all(&out).map_err(|e| io_err(&tmp, e))?;
        }
        fs::rename(&tmp, path).map_err(|e| io_err(path, e))?;
        Ok(())
    }
}

struct SegmentMeta {
    mmap: Mmap,
    doc_count: u32,
    off_keys: u64,
    off_offsets: u64,
    off_records: u64,
}

impl SegmentMeta {
    fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| io_err(path, e))?;
        let len = file.metadata().map_err(|e| io_err(path, e))?.len();
        if len < SM_HEADER_LEN as u64 {
            return Err(index_err(format!("light meta 过短: {}", path.display())));
        }
        let mmap = unsafe { MmapOptions::new().map(&file) }.map_err(|e| io_err(path, e))?;
        let b: &[u8] = &mmap;
        if &b[..8] != SM_MAGIC {
            return Err(index_err(format!(
                "light meta magic 错误: {}",
                path.display()
            )));
        }
        if read_u32(b, 8)? != SM_VERSION {
            return Err(index_err("light meta 版本不支持"));
        }
        let doc_count = read_u32(b, 12)?;
        let off_keys = read_u64(b, 16)?;
        let off_offsets = read_u64(b, 24)?;
        let off_records = read_u64(b, 32)?;
        let total_len = read_u64(b, 40)?;
        if total_len != len {
            return Err(index_err("light meta 文件长度不匹配"));
        }
        let end_offsets = off_offsets
            .checked_add(8 * (doc_count as u64 + 1))
            .ok_or_else(|| index_err("light meta 偏移溢出"))?;
        if off_keys != SM_HEADER_LEN as u64
            || off_offsets != off_keys + 16 * doc_count as u64
            || off_records != end_offsets
            || off_records > len
        {
            return Err(index_err("light meta 段布局不合法"));
        }
        let m = Self {
            mmap,
            doc_count,
            off_keys,
            off_offsets,
            off_records,
        };
        // 快速校验闭合与 key 有序。
        if m.doc_count > 0 {
            let first = m.record_offset(0)?;
            let last = m.record_offset(m.doc_count as u64)?;
            if first != m.off_records || last != len {
                return Err(index_err("light meta 记录偏移未闭合"));
            }
        }
        let mut prev = None;
        for i in 0..m.doc_count as u64 {
            let k = m.key_at_sorted(i)?;
            if prev.is_some_and(|p| p > k) {
                return Err(index_err("light meta key 表无序"));
            }
            prev = Some(k);
        }
        Ok(m)
    }

    fn bytes(&self, off: u64, len: usize) -> Result<&[u8]> {
        let end = off
            .checked_add(len as u64)
            .ok_or_else(|| index_err("light meta 读取溢出"))?;
        if end > self.mmap.len() as u64 {
            return Err(index_err("light meta 读取越界"));
        }
        Ok(&self.mmap[off as usize..end as usize])
    }

    fn key_at_sorted(&self, pos: u64) -> Result<u64> {
        read_u64(&self.mmap, (self.off_keys + 16 * pos) as usize)
    }

    fn doc_at_sorted(&self, pos: u64) -> Result<u32> {
        read_u32(&self.mmap, (self.off_keys + 16 * pos + 8) as usize)
    }

    fn record_offset(&self, doc_id: u64) -> Result<u64> {
        if doc_id > self.doc_count as u64 {
            return Err(index_err("light meta doc_id 越界"));
        }
        read_u64(&self.mmap, (self.off_offsets + 8 * doc_id) as usize)
    }

    fn record(&self, doc_id: u32) -> Result<DocMetaRecord> {
        if doc_id >= self.doc_count {
            return Err(index_err("light meta doc_id 越界"));
        }
        let start = self.record_offset(doc_id as u64)?;
        let end = self.record_offset(doc_id as u64 + 1)?;
        if start > end || end > self.mmap.len() as u64 {
            return Err(index_err("light meta 记录区间非法"));
        }
        let raw = self.bytes(start, (end - start) as usize)?;
        serde_json::from_slice(raw).map_err(|e| index_err(format!("light meta 记录解析失败: {e}")))
    }

    /// key 有序表二分：返回 doc_id。
    fn lookup_key(&self, key: u64) -> Result<Option<u32>> {
        let mut lo = 0u64;
        let mut hi = self.doc_count as u64;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let k = self.key_at_sorted(mid)?;
            match k.cmp(&key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(Some(self.doc_at_sorted(mid)?)),
            }
        }
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Tombstones file
// ---------------------------------------------------------------------------

fn write_tombstone_file(path: &Path, tombstones: &HashMap<u64, u64>) -> Result<()> {
    let mut pairs: Vec<(u64, u64)> = tombstones.iter().map(|(k, v)| (*k, *v)).collect();
    pairs.sort_unstable_by_key(|(k, _)| *k);
    let mut out = Vec::with_capacity(TOMB_HEADER_LEN + 16 * pairs.len());
    out.extend_from_slice(TOMB_MAGIC);
    push_u32(&mut out, 1);
    push_u32(&mut out, 0);
    push_u64(&mut out, pairs.len() as u64);
    for (k, v) in pairs {
        push_u64(&mut out, k);
        push_u64(&mut out, v);
    }
    let tmp = tmp_sibling(path);
    {
        let mut f = File::create(&tmp).map_err(|e| io_err(&tmp, e))?;
        f.write_all(&out).map_err(|e| io_err(&tmp, e))?;
        f.sync_all().map_err(|e| io_err(&tmp, e))?;
    }
    fs::rename(&tmp, path).map_err(|e| io_err(path, e))?;
    Ok(())
}

fn load_tombstone_file(path: &Path) -> Result<HashMap<u64, u64>> {
    let bytes = fs::read(path).map_err(|e| io_err(path, e))?;
    if bytes.len() < TOMB_HEADER_LEN || &bytes[..8] != TOMB_MAGIC {
        return Err(index_err(format!("tombstone 文件非法: {}", path.display())));
    }
    let count = read_u64(&bytes, 16)? as usize;
    if bytes.len() != TOMB_HEADER_LEN + 16 * count {
        return Err(index_err("tombstone 文件长度不匹配"));
    }
    let mut out = HashMap::with_capacity(count);
    for i in 0..count {
        let off = TOMB_HEADER_LEN + 16 * i;
        out.insert(read_u64(&bytes, off)?, read_u64(&bytes, off + 8)?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Manifest
// ---------------------------------------------------------------------------

/// 小库整库合并上限：不超过这个有效文档数时一次性并成单段（原行为）。
const FULL_MERGE_MAX_DOCS: u64 = 100_000;
/// 分层合并单轮最多吃进来的文档数（控制峰值内存，与整库合并上限同量级）。
const TIERED_MERGE_BATCH_DOCS: u64 = 100_000;
/// 分层合并单轮最多搬动的正文字节数。
///
/// 只按「篇数」限批是不够的：本机 118 万篇里正文长度差三个数量级（扫描版 PDF 抽出来
/// 几十万字符，短 note 只有几十字符），同样是 10 万篇，正文可能差十几倍。合并期峰值
/// 内存近似正比于「这一轮要重排的 gram-postings 总条数」，而 postings 条数近似正比于
/// 正文字节数——2026-12-29 实测首轮全量重建收尾峰值 30.4 GB（整机 31.8 GB，free 1.0 GB）
/// 就是 10 万篇 × 长正文堆出来的。改成「篇数 + 字节」双预算后，峰值由字节预算兜住，
/// 段多时多跑几轮即可（每轮都是纯 IO，不再有炸机风险）。
const TIERED_MERGE_BATCH_BYTES: u64 = 256 << 20;

/// 读一个可选的 u64 环境变量（空串/非法值一律当未设置）。
///
/// 合并限批预算做成可覆盖：真实库调参不应该每次重编 + 重新部署，运维时设一个
/// `FINDX_LIGHT_MERGE_BYTES` 就能现场验证「峰值内存 vs 合并轮数」的取舍。
fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}
/// 分层合并的收敛目标：段数降到这个值以下就停。
const TIERED_MERGE_TARGET_SEGMENTS: usize = 16;
/// 单轮最多合并多少个源段（避免一轮里挑太多小段、进度不可见）。
const TIERED_MERGE_MAX_SOURCE_SEGMENTS: usize = 32;
/// 分层合并最多跑多少轮（防御性上限，正常 12 轮左右收敛）。
const TIERED_MERGE_MAX_ROUNDS: usize = 64;

/// 查询时对候选文档的正文解压预算：预算内逐篇解压正文做校验与打分，预算用完
/// 即停止扫描（宁可少召回也不让单次查询退化成数十万次正文解压）。
/// 见 `search_ids_mode` 里的 `decode_budget`。
/// 单词查询里能被单个 gram 精确表达的情形（此时 postings 命中 == 正文命中，
/// 不需要解压正文校验）：2 个 CJK 字符（建库侧会产出相邻字对 gram）、
/// ≤2 字节 ASCII 字母数字（查询侧走整词短 token）。
fn is_exact_gram_word(word: &str) -> bool {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() == 2 && chars.iter().all(|c| !c.is_ascii()) {
        return true;
    }
    !word.is_empty() && word.len() <= 2 && word.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SegmentDef {
    id: u64,
    file: String,
    meta: String,
    docs: u64,
    prints: u64,
    bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LightManifest {
    format_version: u32,
    generation: u64,
    next_segment_id: u64,
    live_docs: u64,
    segments: Vec<SegmentDef>,
    tombstones: Option<String>,
}

impl Default for LightManifest {
    fn default() -> Self {
        Self {
            format_version: 1,
            generation: 0,
            next_segment_id: 1,
            live_docs: 0,
            segments: Vec::new(),
            tombstones: None,
        }
    }
}

struct LoadedSegment {
    def: SegmentDef,
    index: Arc<LightIndex>,
    meta: Arc<SegmentMeta>,
}

struct LoadedState {
    manifest: LightManifest,
    segments: Vec<LoadedSegment>,
    tombstones: HashMap<u64, u64>,
    /// 全局 key → (段号, 段内 doc) 索引，**懒建**。
    ///
    /// 为什么要它：`lookup_in_state` 原本倒着逐段二分，段一多（生产 16 段）
    /// 每查一条就要摸 8 个段的 key 表，全在 mmap 上随机翻页。重建时按条目
    /// 搬正文要查 118 万次，光翻页就比重新读盘还贵——实测"复用"反而比全抽慢
    /// 1.6 倍就是它。这里把全库 key 顺序读一遍排成数组（1M 条 ≈ 19MB），
    /// 一次二分命中，且只在重建/复用这类批量路径上才建，不动查询常驻内存。
    key_index: std::sync::OnceLock<KeyIndex>,
}

/// 内容段是否启用了常驻内存缓存（有任意段以 owned 模式载入即置位）。
static MEMORY_CACHE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 查询热段允许常驻内存的磁盘字节预算（默认 9 GiB，可用
/// `FINDX_CONTENT_MEMORY_MB` 覆盖；0 关闭；`FINDX_CONTENT_MEMORY=1/0` 仍兼容）。
fn content_memory_budget_bytes() -> u64 {
    match std::env::var("FINDX_CONTENT_MEMORY").ok().as_deref() {
        Some("0") => return 0,
        Some("1") => return u64::MAX,
        _ => {}
    }
    let mb = std::env::var("FINDX_CONTENT_MEMORY_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(9 * 1024);
    mb.saturating_mul(1024 * 1024)
}

pub(crate) fn memory_cache_active() -> bool {
    MEMORY_CACHE_ACTIVE.load(Ordering::Relaxed)
}

/// key → (段号, 段内 doc)；按 key 排序，同 key 多版本时取最大段号（新版本）。
#[derive(Default)]
struct KeyIndex {
    ents: Vec<(u64, u32, u32)>,
}

impl KeyIndex {
    fn build(state: &LoadedState) -> Self {
        Self::from_tables(state.segments.iter().map(|s| (s.def.id, s.meta.as_ref())))
    }

    fn from_snapshot(snapshot: &SnapshotClone) -> Self {
        Self::from_tables(
            snapshot
                .segment_handles
                .iter()
                .map(|(sid, _, meta)| (*sid, meta.as_ref())),
        )
    }

    fn from_tables<'a>(tables: impl Iterator<Item = (u64, &'a SegmentMeta)>) -> Self {
        let mut ents: Vec<(u64, u32, u32)> = Vec::new();
        for (sid, meta) in tables {
            let n = meta.doc_count as u64;
            for pos in 0..n {
                let (Ok(k), Ok(d)) = (meta.key_at_sorted(pos), meta.doc_at_sorted(pos)) else {
                    continue;
                };
                ents.push((k, sid as u32, d));
            }
        }
        ents.sort_unstable_by_key(|e| (e.0, e.1));
        Self { ents }
    }

    /// 与 `lookup_in_state` 同义：同 key 取最大段号，且段号必须 ≥ `hide_before`。
    fn lookup(&self, key: u64, hide_before: u64) -> Option<(u64, u32)> {
        let lo = self.ents.partition_point(|e| e.0 < key);
        let mut best: Option<(u64, u32)> = None;
        for e in &self.ents[lo..] {
            if e.0 != key {
                break;
            }
            let sid = e.1 as u64;
            if sid < hide_before {
                continue;
            }
            if best.map_or(true, |(bsid, _)| sid >= bsid) {
                best = Some((sid, e.2));
            }
        }
        best
    }
}

fn encode_manifest(m: &LightManifest) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(m).map_err(|e| index_err(format!("manifest 序列化失败: {e}")))
}

fn load_manifest_file(path: &Path) -> Result<Option<LightManifest>> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read(path).map_err(|e| io_err(path, e))?;
    let m: LightManifest = serde_json::from_slice(&raw)
        .map_err(|e| index_err(format!("light manifest 解析失败: {e}")))?;
    if m.format_version != 1 {
        return Err(index_err(format!(
            "不支持的 light manifest 版本 {}",
            m.format_version
        )));
    }
    Ok(Some(m))
}

fn write_manifest_atomic(dir: &Path, manifest: &LightManifest) -> Result<()> {
    let path = dir.join(MANIFEST_FILE);
    let tmp = tmp_sibling(&path);
    let bytes = encode_manifest(manifest)?;
    {
        let mut f = File::create(&tmp).map_err(|e| io_err(&tmp, e))?;
        f.write_all(&bytes).map_err(|e| io_err(&tmp, e))?;
        // 与段文件同理：段本身不在每次 commit 做 FlushFileBuffers，单独给
        // manifest 加同步并不能保证崩溃后的数据完整性，反而在 Windows 上每次
        // 提交多花几十到几百毫秒（按字节限批后小段提交更频繁，代价被放大）。
    }
    fs::rename(&tmp, &path).map_err(|e| io_err(&path, e))?;
    Ok(())
}

fn tmp_sibling(path: &Path) -> PathBuf {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    path.with_file_name(format!("{name}.tmp-{}", std::process::id()))
}

// ---------------------------------------------------------------------------
// Pending writes
// ---------------------------------------------------------------------------

struct PendingDoc {
    meta: DocMetaRecord,
    text: String,
}

#[derive(Default)]
struct Pending {
    docs: HashMap<u64, PendingDoc>,
    deletes: HashSet<u64>,
}

// ---------------------------------------------------------------------------
// Filter parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Filter {
    Flag { bit: u32, want: bool },
    Tag(String),
    NotTag(String),
}

#[derive(Debug, Default)]
struct ParsedQuery {
    text: String,
    filters: Vec<Filter>,
}

fn split_filters(query: &str) -> ParsedQuery {
    let mut text: Vec<&str> = Vec::new();
    let mut filters = Vec::new();
    for token in query.split_whitespace() {
        let (neg, rest) = match token.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, token),
        };
        // tag:名称 / -tag:名称（按 Unicode 安全切片）
        let is_tag = rest
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case("tag:"));
        if is_tag && rest.len() > 4 {
            let name = crate::index::tag_term_value(&rest[4..]);
            if !name.is_empty() {
                if neg {
                    filters.push(Filter::NotTag(name));
                } else {
                    filters.push(Filter::Tag(name));
                }
                continue;
            }
        }
        if !neg {
            let (key, value) = match token.split_once(':') {
                Some((k, v)) => (k.to_ascii_lowercase(), v.to_ascii_lowercase()),
                None => (token.to_ascii_lowercase(), String::new()),
            };
            let flag = match (key.as_str(), value.as_str()) {
                ("has", "macros") => Some((0, true)),
                ("has", "external_links") => Some((1, true)),
                ("has", "comments") => Some((6, true)),
                ("has", "revisions") => Some((7, true)),
                ("has", "hidden_text") => Some((8, true)),
                ("has", "embedded") => Some((9, true)),
                ("has", "headers") => Some((10, true)),
                ("has", "ocr") => Some((11, true)),
                ("signed", "true") | ("signed", "1") => Some((2, true)),
                ("encrypted", "true") | ("encrypted", "1") => Some((3, true)),
                ("old_format", "true") | ("old_format", "1") => Some((4, true)),
                ("partial", "true") | ("partial", "1") => Some((5, true)),
                _ => None,
            };
            if let Some((bit, want)) = flag {
                filters.push(Filter::Flag { bit, want });
                continue;
            }
            if token.contains(':') {
                // 未知 key:value 按旧语义留作文本检索。
                text.push(token);
                continue;
            }
        }
        text.push(token);
    }
    ParsedQuery {
        text: text.join(" "),
        filters,
    }
}

fn doc_matches_filters(record: &DocMetaRecord, filters: &[Filter]) -> bool {
    for f in filters {
        match f {
            Filter::Flag { bit, want } => {
                if record.has(*bit) != *want {
                    return false;
                }
            }
            Filter::Tag(tag) => {
                if !record.tags.iter().any(|t| t == tag) {
                    return false;
                }
            }
            Filter::NotTag(tag) => {
                if record.tags.iter().any(|t| t == tag) {
                    return false;
                }
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------
// LightContentIndex
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TextCache {
    map: HashMap<(u64, u32), Arc<String>>,
    order: VecDeque<(u64, u32)>,
    bytes: usize,
}

impl TextCache {
    const CAP_BYTES: usize = 32 << 20;
    fn get(&self, k: &(u64, u32)) -> Option<Arc<String>> {
        self.map.get(k).cloned()
    }
    fn put(&mut self, k: (u64, u32), text: Arc<String>) {
        if text.len() > 16 << 20 || self.map.contains_key(&k) {
            return;
        }
        while self.bytes + text.len() > Self::CAP_BYTES {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(v) = self.map.remove(&old) {
                self.bytes = self.bytes.saturating_sub(v.len());
            }
        }
        if self.bytes + text.len() > Self::CAP_BYTES {
            return;
        }
        self.bytes += text.len();
        self.order.push_back(k);
        self.map.insert(k, text);
    }
}

struct SnippetCache {
    map: HashMap<(u64, String, usize), (String, usize, usize)>,
    order: VecDeque<(u64, String, usize)>,
}

impl SnippetCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }
    fn get(&self, k: &(u64, String, usize)) -> Option<(String, usize, usize)> {
        self.map.get(k).cloned()
    }
    fn put(&mut self, k: (u64, String, usize), v: (String, usize, usize)) {
        if self.map.contains_key(&k) {
            return;
        }
        const CAP: usize = 512;
        if self.map.len() >= CAP {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        self.order.push_back(k.clone());
        self.map.insert(k, v);
    }
}

pub struct LightContentIndex {
    dir: PathBuf,
    state: RwLock<LoadedState>,
    pending: Mutex<Pending>,
    commit_lock: Mutex<()>,
    reload_lock: Mutex<()>,
    writer_released: AtomicBool,
    read_only: bool,
    snippets: Mutex<SnippetCache>,
    /// 摘要慢文件黑名单：解压/解析一次超过 `SNIPPET_SLOW_MS` 的文档记入，
    /// 后续查询直接跳过（列表摘要宁缺勿慢，单条补取走单窗路径）。
    snippet_slow: Mutex<HashSet<u64>>,
    text_cache: Mutex<TextCache>,
    doctext: Arc<crate::doctext::DocTextStore>,
    /// 写段时是否给 ASCII 整词写倒排（`light::analyze_grams_aux`）。拼音辅库专用：
    /// 由 `open_aux` 与辅库重建入口打开；主内容库保持 false，不白涨体积。
    word_tokens: AtomicBool,
}

/// 轻量内容索引运行期统计（验收/巡检用）。
#[derive(Debug, Clone, Default)]
pub struct LightStats {
    pub docs: u64,
    pub prints: u64,
    pub segments: usize,
    pub compressed_text_bytes: u64,
    pub disk_bytes: u64,
    pub generation: u64,
    pub tombstones: usize,
}

impl LightContentIndex {
    pub fn open_or_create(dir: &Path) -> Result<Self> {
        Self::open_inner(dir, false)
    }

    pub fn open_reader(dir: &Path) -> Result<Self> {
        Self::open_inner(dir, true)
    }

    pub fn is_light(&self) -> bool {
        true
    }

    fn open_inner(dir: &Path, read_only: bool) -> Result<Self> {
        fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
        let manifest_path = dir.join(MANIFEST_FILE);
        let manifest = load_manifest_file(&manifest_path)?.unwrap_or_default();
        let state = Self::load_state(dir, manifest, &manifest_path)?;
        if !read_only {
            // 标记与版本文件：沿用旧目录检查（meta.json 存在 + schema_version 匹配）。
            if !dir.join(SCHEMA_VERSION_FILE).is_file() {
                fs::write(
                    dir.join(SCHEMA_VERSION_FILE),
                    LIGHT_SCHEMA_VERSION.to_string(),
                )
                .map_err(|e| io_err(dir, e))?;
            }
            if !dir.join(META_MARKER_FILE).is_file() {
                write_meta_marker(dir, state.manifest.generation)?;
            }
            if !manifest_path.is_file() {
                write_manifest_atomic(dir, &state.manifest)?;
            }
        }
        let doctext = Arc::new(crate::doctext::DocTextStore::open(dir)?);
        Ok(Self {
            dir: dir.to_path_buf(),
            state: RwLock::new(state),
            pending: Mutex::new(Pending::default()),
            commit_lock: Mutex::new(()),
            reload_lock: Mutex::new(()),
            writer_released: AtomicBool::new(read_only),
            read_only,
            snippets: Mutex::new(SnippetCache::new()),
            snippet_slow: Mutex::new(HashSet::new()),
            text_cache: Mutex::new(TextCache::default()),
            doctext,
            word_tokens: AtomicBool::new(false),
        })
    }

    /// 打开/关闭「ASCII 整词倒排」（拼音辅库专用，见 `light::analyze_grams_aux`）。
    /// 只影响本实例之后写出的段（`commit` / `merge_segments`）；必须在写入前设置。
    pub fn set_word_tokens(&self, on: bool) {
        self.word_tokens.store(on, Ordering::Relaxed);
    }

    pub fn word_tokens_enabled(&self) -> bool {
        self.word_tokens.load(Ordering::Relaxed)
    }

    /// 该索引的段里是否存在任意整词倒排键（`TAG_ASCII_WORD` 前缀）。
    ///
    /// 用来识别「旧版辅库」：升级前建的拼音辅库只有 3-gram，没有整词 posting，
    /// 新查询走整词求交会静默零命中——必须在打开辅库时检查出来并触发重建/拒绝挂载。
    pub fn has_word_tokens(&self) -> bool {
        let state = self.state.read();
        state.segments.iter().any(|seg| seg.index.has_gram_tag(crate::light::TAG_ASCII_WORD))
    }

    fn load_state(
        dir: &Path,
        manifest: LightManifest,
        manifest_path: &Path,
    ) -> Result<LoadedState> {
        Self::load_state_cached(dir, manifest, manifest_path, None)
    }

    fn load_state_cached(
        dir: &Path,
        manifest: LightManifest,
        manifest_path: &Path,
        prev: Option<&[(SegmentDef, Arc<LightIndex>, Arc<SegmentMeta>)]>,
    ) -> Result<LoadedState> {
        let mut segments = Vec::with_capacity(manifest.segments.len());
        let total_bytes: u64 = manifest
            .segments
            .iter()
            .map(|def| {
                fs::metadata(dir.join(&def.file))
                    .map(|m| m.len())
                    .unwrap_or(0)
            })
            .sum();
        let budget = content_memory_budget_bytes();
        let in_memory = budget > 0 && total_bytes > 0 && total_bytes <= budget;
        if in_memory {
            MEMORY_CACHE_ACTIVE.store(true, Ordering::Relaxed);
        }
        for def in &manifest.segments {
            let idx_path = dir.join(&def.file);
            let meta_path = dir.join(&def.meta);
            // 增量提交/合并只新增或移除段；未变的段直接复用已打开句柄（内存模式下
            // 也就是复用同一份常驻字节），绝不能每来一个新 manifest 就把 7GB 重读一遍。
            let reused = prev.and_then(|segs| {
                segs.iter()
                    .find(|(d, _, _)| {
                        d.id == def.id
                            && d.file == def.file
                            && d.meta == def.meta
                            && d.docs == def.docs
                            && d.prints == def.prints
                            && d.bytes == def.bytes
                    })
                    .map(|(_, idx, meta)| (idx.clone(), meta.clone()))
            });
            let (index, meta) = match reused {
                Some((index, meta)) => (index, meta),
                None => {
                    let index = Arc::new(if in_memory {
                        LightIndex::open_owned(&idx_path)?
                    } else {
                        LightIndex::open(&idx_path)?
                    });
                    let meta = Arc::new(SegmentMeta::open(&meta_path)?);
                    if index.doc_count() != meta.doc_count {
                        return Err(index_err(format!(
                            "light 段 {} 文档数与元数据不一致 ({} vs {})",
                            def.id,
                            index.doc_count(),
                            meta.doc_count
                        )));
                    }
                    if meta.doc_count != def.docs as u32 {
                        return Err(index_err(format!(
                            "light 段 {} manifest docs 不一致",
                            def.id
                        )));
                    }
                    (index, meta)
                }
            };
            segments.push(LoadedSegment {
                def: def.clone(),
                index,
                meta,
            });
        }
        segments.sort_unstable_by_key(|s| s.def.id);
        let tombstones = match &manifest.tombstones {
            Some(name) => {
                let p = dir.join(name);
                if p.is_file() {
                    load_tombstone_file(&p)?
                } else {
                    HashMap::new()
                }
            }
            None => HashMap::new(),
        };
        // 校验总文档数不低于 manifest live_docs（防止清单损坏导致查询错乱）。
        let total: u64 = segments.iter().map(|s| s.def.docs).sum();
        let _ = manifest_path;
        if manifest.live_docs > total {
            return Err(index_err(format!(
                "light manifest live_docs={} 超过段文档总数 {total}",
                manifest.live_docs
            )));
        }
        Ok(LoadedState {
            manifest,
            segments,
            tombstones,
            key_index: std::sync::OnceLock::new(),
        })
    }

    /// 若磁盘 manifest 的 generation 前进，则刷新只读快照。
    pub fn reload(&self) -> Result<()> {
        let _reload_guard = self.reload_lock.lock();
        let path = self.dir.join(MANIFEST_FILE);
        let Some(manifest) = load_manifest_file(&path)? else {
            return Ok(());
        };
        let gen = self.state.read().manifest.generation;
        if manifest.generation == gen {
            return Ok(());
        }
        if manifest.generation < gen {
            return Ok(());
        }
        // 先短暂持读锁把旧段句柄克隆出来，读盘/新段载入期间不阻塞查询；未变段
        // 直接复用（尤其内存模式不能重复吃一份常驻内存）。
        let prev: Vec<(SegmentDef, Arc<LightIndex>, Arc<SegmentMeta>)> = {
            let st = self.state.read();
            st.segments
                .iter()
                .map(|s| (s.def.clone(), s.index.clone(), s.meta.clone()))
                .collect()
        };
        let new_state = Self::load_state_cached(&self.dir, manifest, &path, Some(&prev))?;
        *self.state.write() = new_state;
        Ok(())
    }

    pub fn index_doc(&self, meta: &DocMeta, body: &str) -> Result<()> {
        if self.read_only {
            return Err(index_err("light reader 不可写"));
        }
        if self.writer_released.load(Ordering::Acquire) {
            return Err(index_err("content writer released (build in progress)"));
        }
        let key = doc_key(&meta.volume_id, meta.frn);
        let rec = DocMetaRecord::from_doc_meta(meta);
        let mut p = self.pending.lock();
        p.deletes.remove(&key);
        p.docs.insert(
            key,
            PendingDoc {
                meta: rec,
                text: body.to_owned(),
            },
        );
        Ok(())
    }

    pub fn delete_by_frn(&self, volume_id: &str, frn: u64) -> Result<()> {
        if self.read_only {
            return Err(index_err("light reader 不可写"));
        }
        if self.writer_released.load(Ordering::Acquire) {
            return Err(index_err("content writer released (build in progress)"));
        }
        let key = doc_key(volume_id, frn);
        let mut p = self.pending.lock();
        p.docs.remove(&key);
        p.deletes.insert(key);
        Ok(())
    }

    fn active_in_state(state: &LoadedState, key: u64) -> bool {
        Self::lookup_in_state(state, key).is_some()
    }

    /// 在给定快照里查 key 的当前有效位置：取满足 `segment_id >= tombstone_hide_before`
    /// 的最新段。没有墓碑时取最大段 id（upsert 新段胜出）。
    fn lookup_in_state(state: &LoadedState, key: u64) -> Option<(u64, u32)> {
        let hide_before = state.tombstones.get(&key).copied().unwrap_or(0);
        for seg in state.segments.iter().rev() {
            if seg.def.id < hide_before {
                continue;
            }
            if let Ok(Some(doc_id)) = seg.meta.lookup_key(key) {
                return Some((seg.def.id, doc_id));
            }
        }
        None
    }

    fn find_segment(state: &LoadedState, sid: u64) -> Option<&LoadedSegment> {
        state.segments.iter().find(|s| s.def.id == sid)
    }

    pub fn commit(&self) -> Result<()> {
        if self.read_only {
            return Err(index_err("light reader 不可写"));
        }
        if self.writer_released.load(Ordering::Acquire) {
            return Err(index_err("content writer released (build in progress)"));
        }
        let _commit_guard = self.commit_lock.lock();
        let (docs, deletes) = {
            let mut p = self.pending.lock();
            if p.docs.is_empty() && p.deletes.is_empty() {
                return Ok(());
            }
            (std::mem::take(&mut p.docs), std::mem::take(&mut p.deletes))
        };

        // 先 reload，确保 generation/segments 与磁盘一致（单写者场景通常无变化）。
        self.reload()?;
        let old = self.state.read();
        let old_manifest = old.manifest.clone();
        let old_snapshot = SnapshotClone::from_state(&old);
        drop(old);

        let generation = old_manifest.generation + 1;
        let sid = old_manifest.next_segment_id;
        let next_sid = sid + 1;

        // 计算存活文档数：每个 key 的旧状态是否有效。
        let mut live_docs = old_manifest.live_docs;
        let mut new_docs: Vec<(u64, PendingDoc)> = docs.into_iter().collect();
        new_docs.sort_unstable_by_key(|(k, _)| *k);
        let pending_keys: HashSet<u64> = new_docs.iter().map(|(k, _)| *k).collect();
        for key in &pending_keys {
            if !old_snapshot.active(*key) {
                live_docs += 1;
            }
        }
        for key in &deletes {
            if !pending_keys.contains(key) && old_snapshot.active(*key) {
                live_docs = live_docs.saturating_sub(1);
            }
        }

        let mut new_segments = old_manifest.segments.clone();
        if !new_docs.is_empty() {
            let seg_file = format!("seg-{sid:010}.fxlight");
            let meta_file = format!("seg-{sid:010}.fxmeta");
            let seg_path = self.dir.join(&seg_file);
            let meta_path = self.dir.join(&meta_file);
            let doc_refs: Vec<(u64, &str)> = new_docs
                .iter()
                .map(|(key, doc)| (*key, doc.text.as_str()))
                .collect();
            let builder = LightIndexBuilder::build_parallel_with(
                &doc_refs,
                self.word_tokens.load(Ordering::Relaxed),
            )?;
            let mut meta_builder = SegmentMetaBuilder::new();
            for (_, doc) in &new_docs {
                meta_builder.push(doc.meta.clone());
            }
            let prints = builder.print_count() as u64;
            let doc_count = builder.doc_count() as u64;
            builder.finish(&seg_path)?;
            meta_builder.finish(&meta_path)?;
            let bytes = fs::metadata(&seg_path).map(|m| m.len()).unwrap_or(0)
                + fs::metadata(&meta_path).map(|m| m.len()).unwrap_or(0);
            new_segments.push(SegmentDef {
                id: sid,
                file: seg_file,
                meta: meta_file,
                docs: doc_count,
                prints,
                bytes,
            });
            new_segments.sort_unstable_by_key(|s| s.id);
        }

        // 墓碑只记删除（hide_before=sid）；upsert 由新段 id 更大胜出。
        // 纯新增/覆盖提交不改墓碑时沿用旧文件，避免每次 commit 都白写一个
        // 空墓碑并多做一次 FlushFileBuffers（Windows 上单次可达数百毫秒）。
        let mut new_tombstones = old_snapshot.tombstones.clone();
        let tomb_name = if deletes.is_empty() {
            old_manifest.tombstones.clone()
        } else {
            for key in &deletes {
                new_tombstones.insert(*key, sid);
            }
            let name = format!("tombstones-{generation}.bin");
            let tomb_path = self.dir.join(&name);
            write_tombstone_file(&tomb_path, &new_tombstones)?;
            Some(name)
        };

        let new_manifest = LightManifest {
            format_version: 1,
            generation,
            next_segment_id: next_sid,
            live_docs,
            segments: new_segments,
            tombstones: tomb_name.clone(),
        };
        write_manifest_atomic(&self.dir, &new_manifest)?;
        write_meta_marker(&self.dir, generation)?;

        // 装载新状态：复用旧段句柄（按 id 匹配），只打开新段。
        let mut loaded_segments = Vec::with_capacity(new_manifest.segments.len());
        for def in &new_manifest.segments {
            if let Some(oldseg) = old_snapshot
                .segment_handles
                .iter()
                .find(|(id, _, _)| *id == def.id)
                .map(|(_, i, m)| (i.clone(), m.clone()))
            {
                loaded_segments.push(LoadedSegment {
                    def: def.clone(),
                    index: oldseg.0,
                    meta: oldseg.1,
                });
            } else {
                let index = Arc::new(LightIndex::open(&self.dir.join(&def.file))?);
                let meta = Arc::new(SegmentMeta::open(&self.dir.join(&def.meta))?);
                loaded_segments.push(LoadedSegment {
                    def: def.clone(),
                    index,
                    meta,
                });
            }
        }
        *self.state.write() = LoadedState {
            manifest: new_manifest,
            segments: loaded_segments,
            tombstones: new_tombstones,
            key_index: std::sync::OnceLock::new(),
        };
        if let Some(old_tomb) = old_manifest.tombstones.as_deref() {
            if Some(old_tomb) != tomb_name.as_deref() {
                let _ = fs::remove_file(self.dir.join(old_tomb));
            }
        }
        Ok(())
    }

    pub fn release_writer(&self) {
        self.writer_released.store(true, Ordering::Release);
    }

    pub fn reopen_writer(&self) -> Result<()> {
        if self.read_only {
            return Err(index_err("light reader 不可写"));
        }
        self.writer_released.store(false, Ordering::Release);
        Ok(())
    }

    pub fn finish_chunk(&self) -> Result<()> {
        self.commit()
    }

    pub fn segment_count(&self) -> usize {
        self.state.read().segments.len()
    }

    pub fn num_docs(&self) -> u64 {
        self.state.read().manifest.live_docs
    }

    pub fn stats(&self) -> LightStats {
        let st = self.state.read();
        LightStats {
            docs: st.manifest.live_docs,
            prints: st.segments.iter().map(|s| s.def.prints).sum(),
            segments: st.segments.len(),
            compressed_text_bytes: st
                .segments
                .iter()
                .map(|s| s.index.compressed_text_bytes())
                .sum(),
            disk_bytes: st.segments.iter().map(|s| s.def.bytes).sum(),
            generation: st.manifest.generation,
            tombstones: st.tombstones.len(),
        }
    }

    /// 文本块统计（诊断用，不解压）：(prints, prints_raw_gt_1m, 原文总字节, 块布隆总字节)。
    /// 用来看清「块布隆剪枝」的成本来源：巨文档的块布隆有多大、占比多高。
    pub fn text_bloom_stats(&self) -> (u64, u64, u64, u64) {
        let st = self.state.read();
        let (mut prints, mut big, mut raw_sum, mut bloom_sum) = (0u64, 0u64, 0u64, 0u64);
        for seg in &st.segments {
            for p in 0..seg.index.print_count() {
                if let Ok((_blocks, raw, bloom)) = seg.index.print_text_stats(p) {
                    prints += 1;
                    raw_sum += raw;
                    bloom_sum += bloom;
                    if raw > 1_000_000 {
                        big += 1;
                    }
                }
            }
        }
        (prints, big, raw_sum, bloom_sum)
    }

    /// 删除 manifest 未引用的段/墓碑/临时文件；旧段仍被 manifest 引用时保留。
    pub fn garbage_collect(&self) -> Result<()> {
        let state = self.state.read();
        let mut keep: HashSet<String> = HashSet::new();
        keep.insert(MANIFEST_FILE.to_string());
        keep.insert(META_MARKER_FILE.to_string());
        keep.insert(SCHEMA_VERSION_FILE.to_string());
        for s in &state.manifest.segments {
            keep.insert(s.file.clone());
            keep.insert(s.meta.clone());
        }
        if let Some(t) = &state.manifest.tombstones {
            keep.insert(t.clone());
        }
        drop(state);
        let Ok(rd) = fs::read_dir(&self.dir) else {
            return Ok(());
        };
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            let looks_tmp = name.contains(".tmp-");
            let looks_seg = name.starts_with("seg-");
            let looks_tomb = name.starts_with("tombstones-");
            if (looks_tmp || looks_seg || looks_tomb) && !keep.contains(&name) {
                // 仅清理本引擎格式文件，不碰 doctext/其他文件。
                let p = ent.path();
                if p.is_file() {
                    let _ = fs::remove_file(p);
                }
            }
        }
        Ok(())
    }

    /// 合并段：小库（≤10 万有效文档）或有墓碑时整体并成单段；
    /// 大库走**分层合并**（只并最小的若干段，每轮 ≤10 万文档），避免把百万文档
    /// postings 一次性堆进内存（P2 的内存预算是硬指标），同时把构建尾段小批提交
    /// 产生的大量小段收敛到 `TIERED_MERGE_TARGET_SEGMENTS` 以内。
    ///
    /// 背景（2026-12-28 实测）：真实 118 万文档全量重建后落了 311 个段，其中 100+
    /// 个是阶段尾每 32 条小批提交产生的 ~2MB 小段；不改这里的话 `optimize` 在
    /// 百万级库上直接 return（旧实现 `total_docs > 100_000` 即放弃合并），
    /// 首查要触页 5.7GB、WS 冲到 2.1GB。
    pub fn optimize(&self) -> Result<()> {
        let batch_docs = env_u64("FINDX_LIGHT_MERGE_DOCS").unwrap_or(TIERED_MERGE_BATCH_DOCS);
        let batch_bytes = env_u64("FINDX_LIGHT_MERGE_BYTES").unwrap_or(TIERED_MERGE_BATCH_BYTES);
        self.optimize_with(
            FULL_MERGE_MAX_DOCS,
            TIERED_MERGE_TARGET_SEGMENTS,
            batch_docs.max(1),
            batch_bytes,
            TIERED_MERGE_MAX_SOURCE_SEGMENTS,
        )
    }

    /// `optimize` 的可参数化版本：阈值由调用方给，便于用小语料验证分层循环。
    fn optimize_with(
        &self,
        full_merge_max_docs: u64,
        target_segments: usize,
        batch_docs: u64,
        batch_bytes: u64,
        max_source_segments: usize,
    ) -> Result<()> {
        if self.read_only {
            return Err(index_err("light reader 不可写"));
        }
        let _commit_guard = self.commit_lock.lock();
        self.reload()?;
        let (total_docs, seg_count, has_tombstones) = {
            let st = self.state.read();
            (
                st.manifest.live_docs,
                st.segments.len(),
                !st.tombstones.is_empty(),
            )
        };
        if total_docs == 0 || (seg_count <= 1 && !has_tombstones) {
            return self.garbage_collect();
        }
        if total_docs <= full_merge_max_docs {
            self.merge_segments(None)?;
            return self.garbage_collect();
        }
        // 大库即使有墓碑也只做分层合并：收集文档走的是 lookup()，墓碑隐藏的文档
        // 根本进不来，所以并小段不会让已删文档复活；墓碑文件与内存映射原样保留。
        // （2026-12-28 教训：早先这里把 has_tombstones 也算进整库合并条件，真实库
        //  118 万篇一旦存在墓碑就退化成一次性全库合并，两个进程各吃 8GB、机器换页到卡死。）
        for _ in 0..TIERED_MERGE_MAX_ROUNDS {
            let Some(ids) = self.pick_merge_subset(
                target_segments,
                batch_docs,
                batch_bytes,
                max_source_segments,
            )?
            else {
                break;
            };
            self.merge_segments(Some(&ids))?;
        }
        self.garbage_collect()
    }

    /// 文本仍是旧格式（整篇一条 zstd）的段 id 列表。这些段吃不到块级剪枝，
    /// 需要对它们做一次「重编码迁移」。
    pub fn legacy_text_segment_ids(&self) -> Vec<u64> {
        let st = self.state.read();
        let mut out = Vec::new();
        for seg in st.segments.iter() {
            if seg.index.print_count() == 0 {
                continue;
            }
            // 段内所有 print 都是同一版编码器写的，看第一条就够。
            if matches!(seg.index.print_text_has_v2_magic(0), Ok(false)) {
                out.push(seg.def.id);
            }
        }
        out
    }

    /// 把一批「旧文本格式」的段重编码成 v2（64KB 分块 + 块级布隆）。
    ///
    /// 只重写正文的落盘格式，文档内容、倒排、归属关系全部不变（走的是同一个
    /// `merge_segments`，那里会重新 `encode_text_record`）。按字节预算切批，
    /// 每次调用只推进一批；反复调用直到 [`Self::legacy_text_segment_ids`] 为空。
    /// 返回本次重编码的段数（0 = 已经没有旧格式段）。
    pub fn reencode_legacy_text_batch(&self, batch_bytes: u64) -> Result<usize> {
        if self.read_only {
            return Err(index_err("light reader 不可写"));
        }
        let _guard = self.commit_lock.lock();
        self.reload()?;
        let legacy: Vec<(u64, u64)> = {
            let st = self.state.read();
            st.segments
                .iter()
                .filter(|s| s.index.print_count() > 0)
                .filter(|s| matches!(s.index.print_text_has_v2_magic(0), Ok(false)))
                .map(|s| (s.def.id, s.def.bytes.max(1)))
                .collect()
        };
        if legacy.is_empty() {
            return Ok(0);
        }
        let limit = if batch_bytes == 0 {
            u64::MAX
        } else {
            batch_bytes
        };
        let mut ids: Vec<u64> = Vec::new();
        let mut sum = 0u64;
        for (id, bytes) in legacy {
            ids.push(id);
            sum += bytes;
            if sum >= limit {
                break;
            }
        }
        let n = ids.len();
        self.merge_segments(Some(&ids))?;
        Ok(n)
    }

    /// 挑选本轮要合并的段：按文档数升序取最小的一批，累计不超过 `batch_docs` 篇、
    /// 且正文合计不超过 `batch_bytes`（`0` = 不限字节）；段数已收敛到 `target_segments`
    /// 就不再合并。
    fn pick_merge_subset(
        &self,
        target_segments: usize,
        batch_docs: u64,
        batch_bytes: u64,
        max_source_segments: usize,
    ) -> Result<Option<Vec<u64>>> {
        let st = self.state.read();
        if st.segments.len() <= target_segments {
            return Ok(None);
        }
        let mut segs: Vec<(u64, u64, u64)> = st
            .segments
            .iter()
            .filter(|s| s.def.docs > 0)
            .map(|s| (s.def.id, s.def.docs, s.def.bytes))
            .collect();
        drop(st);
        segs.sort_unstable_by_key(|(id, docs, _)| (*docs, *id));
        let mut chosen: Vec<u64> = Vec::new();
        let mut sum_docs = 0u64;
        let mut sum_bytes = 0u64;
        for (id, docs, bytes) in segs {
            if chosen.len() >= max_source_segments {
                break;
            }
            let over_docs = sum_docs + docs > batch_docs;
            let over_bytes = batch_bytes > 0 && sum_bytes + bytes > batch_bytes;
            if !chosen.is_empty() && (over_docs || over_bytes) {
                // 装不下了：若还只有一个源段，为了收敛必须再带一个（允许小幅超限），
                // 否则最小段自己就占满配额，会永远停在「一轮只挑 1 个」的死循环。
                if chosen.len() < 2 {
                    chosen.push(id);
                }
                break;
            }
            chosen.push(id);
            sum_docs += docs;
            sum_bytes += bytes;
        }
        if chosen.len() < 2 {
            return Ok(None);
        }
        Ok(Some(chosen))
    }

    /// 把 `ids` 指定的段（`None` = 全部段）合并成一个新段。
    fn merge_segments(&self, ids: Option<&[u64]>) -> Result<()> {
        let (old_manifest, snapshot, kept, old_tombs) = {
            let old = self.state.read();
            let snapshot = SnapshotClone::from_state(&old);
            let kept: Vec<LoadedSegment> = match ids {
                None => Vec::new(),
                Some(set) => old
                    .segments
                    .iter()
                    .filter(|s| !set.contains(&s.def.id))
                    .map(|s| LoadedSegment {
                        def: s.def.clone(),
                        index: s.index.clone(),
                        meta: s.meta.clone(),
                    })
                    .collect(),
            };
            (old.manifest.clone(), snapshot, kept, old.tombstones.clone())
        };
        let docs = self.collect_active_docs_in_snapshot(&snapshot, ids)?;
        let generation = old_manifest.generation + 1;
        let sid = old_manifest.next_segment_id;
        let seg_file = format!("seg-{sid:010}.fxlight");
        let meta_file = format!("seg-{sid:010}.fxmeta");
        let doc_refs: Vec<(u64, &str)> = docs
            .iter()
            .map(|(key, _, text)| (*key, text.as_str()))
            .collect();
        let builder = LightIndexBuilder::build_parallel_with(
            &doc_refs,
            self.word_tokens.load(Ordering::Relaxed),
        )?;
        let mut meta_builder = SegmentMetaBuilder::new();
        for (_, record, _) in &docs {
            meta_builder.push(record.clone());
        }
        let prints = builder.print_count() as u64;
        let doc_count = builder.doc_count() as u64;
        let seg_path = self.dir.join(&seg_file);
        let meta_path = self.dir.join(&meta_file);
        builder.finish(&seg_path)?;
        meta_builder.finish(&meta_path)?;
        let bytes = fs::metadata(&seg_path).map(|m| m.len()).unwrap_or(0)
            + fs::metadata(&meta_path).map(|m| m.len()).unwrap_or(0);
        let new_def = SegmentDef {
            id: sid,
            file: seg_file,
            meta: meta_file,
            docs: doc_count,
            prints,
            bytes,
        };
        let mut segments: Vec<SegmentDef> = kept.iter().map(|s| s.def.clone()).collect();
        segments.push(new_def.clone());
        segments.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        // 子集合并：文档既没新增也没删除，live_docs 与墓碑都原样保留
        //（墓碑隐藏的文档本来就没被收进新段，不会复活）。整库合并才重置。
        let (live_docs, tombstone_file) = match ids {
            Some(_) => (old_manifest.live_docs, old_manifest.tombstones.clone()),
            None => (doc_count, None),
        };
        let new_manifest = LightManifest {
            format_version: 1,
            generation,
            next_segment_id: sid + 1,
            live_docs,
            segments,
            tombstones: tombstone_file,
        };
        write_manifest_atomic(&self.dir, &new_manifest)?;
        write_meta_marker(&self.dir, generation)?;
        let index = Arc::new(LightIndex::open(&self.dir.join(&new_def.file))?);
        let meta = Arc::new(SegmentMeta::open(&self.dir.join(&new_def.meta))?);
        let mut loaded = kept;
        loaded.push(LoadedSegment {
            def: new_def,
            index,
            meta,
        });
        loaded.sort_unstable_by_key(|s| s.def.id);
        *self.state.write() = LoadedState {
            manifest: new_manifest,
            segments: loaded,
            // 子集合并保留墓碑（含内存映射）；整库合并后墓碑已无意义，清空。
            tombstones: if ids.is_some() {
                old_tombs
            } else {
                HashMap::new()
            },
            key_index: std::sync::OnceLock::new(),
        };
        Ok(())
    }

    fn collect_active_docs_in_snapshot(
        &self,
        snapshot: &SnapshotClone,
        only: Option<&[u64]>,
    ) -> Result<Vec<(u64, DocMetaRecord, String)>> {
        // 旧实现：按段逐篇、每篇都调 `snapshot.lookup(key)` 从最新段倒着二分找赢家，
        // 然后**串行**解压正文。生产库 202 段、118 万篇时，这一步是合并墙钟的大头
        // （串行 zstd 解码 5.5GB + 每篇最多 202 次二分）。
        //
        // 现在：一次扫描全局 key 索引直接算出每个 key 的赢家（同 key 取最大段号且
        // ≥ 墓碑线，与 `lookup` 同义），再按赢家列表并行解压。
        let winners = Self::snapshot_winners(snapshot, only);
        if winners.is_empty() {
            return Ok(Vec::new());
        }
        let mut handles: HashMap<u64, (Arc<LightIndex>, Arc<SegmentMeta>)> = HashMap::new();
        for (sid, index, meta) in &snapshot.segment_handles {
            handles
                .entry(*sid)
                .or_insert_with(|| (index.clone(), meta.clone()));
        }
        let parts: Vec<Result<(u64, DocMetaRecord, String)>> = winners
            .par_iter()
            .map(|&(key, sid, doc_id)| {
                let Some((index, meta)) = handles.get(&sid) else {
                    return Err(index_err("合并快照缺少段"));
                };
                let record = meta.record(doc_id)?;
                let text = index.text_for_doc(doc_id)?;
                Ok((key, record, text))
            })
            .collect();
        let mut out = Vec::with_capacity(parts.len());
        for part in parts {
            out.push(part?);
        }
        // winners 已按 key 升序生成，这里保序输出（旧实现靠收尾 sort 保证）。
        Ok(out)
    }

    /// 快照里每个 key 的赢家（最大段号且 ≥ 墓碑线），按 key 升序。
    ///
    /// `only` 给定时只保留赢家落在这些段里的 key（子集合并语义）。
    fn snapshot_winners(snapshot: &SnapshotClone, only: Option<&[u64]>) -> Vec<(u64, u64, u32)> {
        let idx = KeyIndex::from_snapshot(snapshot);
        let mut out: Vec<(u64, u64, u32)> = Vec::with_capacity(idx.ents.len());
        let mut i = 0usize;
        let ents = &idx.ents;
        while i < ents.len() {
            let key = ents[i].0;
            let hide_before = snapshot.tombstones.get(&key).copied().unwrap_or(0);
            let mut best: Option<(u64, u32)> = None;
            while i < ents.len() && ents[i].0 == key {
                let sid = ents[i].1 as u64;
                if sid >= hide_before {
                    // 同 key 的条目按段号升序，最后一个赢（与 lookup 的"取最新段"一致）。
                    best = Some((sid, ents[i].2));
                }
                i += 1;
            }
            if let Some((sid, doc_id)) = best {
                if only.map_or(true, |set| set.contains(&sid)) {
                    out.push((key, sid, doc_id));
                }
            }
        }
        out
    }

    /// 供拼音辅库回填：按当前有效文档遍历（返回元数据与解码后的文本）。
    pub fn for_each_active_doc(
        &self,
        mut f: impl FnMut(&DocMetaRecord, &str) -> Result<()>,
    ) -> Result<u64> {
        self.reload()?;
        let state = self.state.read();
        let mut count = 0u64;
        for seg in state.segments.iter().rev() {
            for doc_id in 0..seg.index.doc_count() {
                let key = seg.index.doc_key_at(doc_id)?;
                if Self::lookup_in_state(&state, key) != Some((seg.def.id, doc_id)) {
                    continue;
                }
                let record = seg.meta.record(doc_id)?;
                let text = seg.index.text_for_doc(doc_id)?;
                f(&record, &text)?;
                count += 1;
            }
        }
        Ok(count)
    }

    /// 与 `for_each_active_doc` 同语义，但按小批并行解压正文（每批内 rayon 并行，
    /// 批间由调用方串行消费/写库）。
    ///
    /// 拼音辅库重建的 60–130s 大块成本是**单线程逐篇 zstd 解压** 1.07M 篇正文；
    /// 按批并行后既吃满多核，又把同时在内存里的正文限制在一批之内（区别于
    /// `collect_active_docs_in_snapshot` 一次性收全部正文，会吃掉数 GB）。
    /// 结果集合与串行遍历完全一致：赢家仍由全局 key 索引决定（同 key 取最大段号、
    /// 墓碑隐藏），只是解压改成并行的。
    pub fn for_each_active_doc_batched(
        &self,
        batch_docs: usize,
        mut f: impl FnMut(&[(DocMetaRecord, String)]) -> Result<()>,
    ) -> Result<u64> {
        use rayon::prelude::*;
        self.reload()?;
        let snapshot = {
            let state = self.state.read();
            SnapshotClone::from_state(&state)
        };
        let winners = Self::snapshot_winners(&snapshot, None);
        if winners.is_empty() {
            return Ok(0);
        }
        let mut handles: HashMap<u64, (Arc<LightIndex>, Arc<SegmentMeta>)> = HashMap::new();
        for (sid, index, meta) in &snapshot.segment_handles {
            handles
                .entry(*sid)
                .or_insert_with(|| (index.clone(), meta.clone()));
        }
        let step = batch_docs.max(1);
        let mut total = 0u64;
        for chunk in winners.chunks(step) {
            let parts: Vec<Result<(DocMetaRecord, String)>> = chunk
                .par_iter()
                .map(|&(key, sid, doc_id)| {
                    let Some((index, meta)) = handles.get(&sid) else {
                        return Err(index_err("拼音辅库批读取缺少段"));
                    };
                    let _ = key;
                    let record = meta.record(doc_id)?;
                    let text = index.text_for_doc(doc_id)?;
                    Ok((record, text))
                })
                .collect();
            let mut batch = Vec::with_capacity(parts.len());
            for part in parts {
                batch.push(part?);
            }
            f(&batch)?;
            total += batch.len() as u64;
        }
        Ok(total)
    }

    pub fn doctext_store(&self) -> &Arc<crate::doctext::DocTextStore> {
        &self.doctext
    }

    /// 遍历当前有效文档的**键与元数据**（不解码正文）。
    ///
    /// 用途：resync 结束后找出「库里还有、但本轮计划里已经没有」的条目，
    /// 逐条打墓碑。用 `for_each_active_doc` 会把 107 万篇正文全解一遍，
    /// 光解码就比整个 resync 还贵。
    pub fn for_each_active_meta(
        &self,
        mut f: impl FnMut(u64, &DocMetaRecord) -> Result<()>,
    ) -> Result<u64> {
        self.reload()?;
        let state = self.state.read();
        let mut count = 0u64;
        for seg in state.segments.iter().rev() {
            for doc_id in 0..seg.index.doc_count() {
                let key = seg.index.doc_key_at(doc_id)?;
                if Self::lookup_in_state(&state, key) != Some((seg.def.id, doc_id)) {
                    continue;
                }
                let record = seg.meta.record(doc_id)?;
                f(key, &record)?;
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn gc_doctext(&self) -> Result<crate::doctext::DocTextGcStats> {
        self.doctext.gc()
    }

    // -----------------------------------------------------------------------
    // Lookup by key for snippets / full text
    // -----------------------------------------------------------------------

    fn text_of(&self, seg: &LoadedSegment, doc_id: u32) -> Result<Arc<String>> {
        let cache_key = (seg.def.id, doc_id);
        if let Some(hit) = self.text_cache.lock().get(&cache_key) {
            return Ok(hit);
        }
        let text = Arc::new(seg.index.text_for_doc(doc_id)?);
        self.text_cache.lock().put(cache_key, text.clone());
        Ok(text)
    }

    fn lookup_doc(&self, key: u64) -> Option<(DocMetaRecord, Arc<String>)> {
        let state = self.state.read();
        let (sid, doc_id) = Self::lookup_in_state(&state, key)?;
        let seg = Self::find_segment(&state, sid)?;
        let record = seg.meta.record(doc_id).ok()?;
        let text = self.text_of(seg, doc_id).ok()?;
        Some((record, text))
    }

    pub fn text_for_key(&self, key: u64) -> Option<String> {
        self.lookup_doc(key).map(|(_, t)| t.as_str().to_owned())
    }

    /// 只取元数据（size/mtime/path/flags），**不解码正文**。
    ///
    /// 增量构建要对 100 万级条目做「这篇变了吗」的判定，如果走 `lookup_doc`
    /// 就得为每条把压缩文本解出来——判定本身会变成比抽取还贵的事。
    pub fn meta_for_key(&self, key: u64) -> Option<DocMetaRecord> {
        let state = self.state.read();
        let (sid, doc_id) = Self::lookup_in_state(&state, key)?;
        let seg = Self::find_segment(&state, sid)?;
        seg.meta.record(doc_id).ok()
    }

    /// 复用读：一次查表同时拿元数据与正文（重建时「搬正文」用，不必查两遍）。
    ///
    /// 返回 `Arc<String>` 而不是 `String`，调用方只读时不复制正文。
    ///
    /// 走全局 key 索引（建一次），**不走 `text_cache`**：复用每篇只读一次，
    /// 缓存只多两次全局互斥；而按 key 查段用索引，避免逐段二分造成的 mmap 随机翻页。
    pub fn doc_for_key(&self, key: u64) -> Option<(DocMetaRecord, Arc<String>)> {
        let state = self.state.read();
        let hide_before = state.tombstones.get(&key).copied().unwrap_or(0);
        let idx = state.key_index.get_or_init(|| KeyIndex::build(&state));
        let (sid, doc_id) = idx.lookup(key, hide_before)?;
        let seg = Self::find_segment(&state, sid)?;
        let record = seg.meta.record(doc_id).ok()?;
        let text = Arc::new(seg.index.text_for_doc(doc_id).ok()?);
        Some((record, text))
    }

    // -----------------------------------------------------------------------
    // Search
    // -----------------------------------------------------------------------

    pub fn search_ids(&self, query_text: &str, limit: usize) -> Result<Vec<(String, u64, f32)>> {
        self.search_ids_mode(query_text, limit, MatchMode::Any)
    }

    pub fn search_ids_mode(
        &self,
        query_text: &str,
        limit: usize,
        mode: MatchMode,
    ) -> Result<Vec<(String, u64, f32)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let _ = self.reload();
        let state = self.state.read();
        let parsed = split_filters(query_text);
        let words: Vec<String> = if parsed.text.trim().is_empty() {
            Vec::new()
        } else {
            match mode {
                MatchMode::Exact => vec![parsed.text.trim().to_lowercase()],
                _ => parsed
                    .text
                    .split_whitespace()
                    .map(|w| w.to_lowercase())
                    .filter(|w| !w.is_empty())
                    .collect(),
            }
        };

        // 先按段构造候选（按段 id 降序，保证新版本优先）。
        let mut hits: Vec<(String, u64, f32)> = Vec::new();
        let mut seen: HashSet<u64> = HashSet::new();
        // 精确 gram 快路径：**每个**查询词都能被单个 gram 精确表达（2 字 CJK → 相邻字对
        // gram；≤2 字节 ASCII → 短词 token）。此时 postings 命中就等于正文命中，
        // **不需要解压正文校验**，因此可以放开扫描预算做到不漏查。
        //
        // 多词同样成立：Any 的并集、All 的交集都建立在「每个词各自的 postings 命中 ==
        // 正文命中」之上，所以「空调 维修」这类高频双词查询也不必走解压预算，
        // 不会因为预算用尽而被截断成漏查（此前只有单词查询享受这条快路径）。
        // 下游 `search_content` 只取 (volume, frn)、不依赖 score，故扫描序不影响结果。
        let trusted_exact = !words.is_empty() && words.iter().all(|w| is_exact_gram_word(w));
        if trusted_exact {
            let mut hits: Vec<(String, u64, f32)> = Vec::new();
            let mut seen: HashSet<u64> = HashSet::new();
            // 2 字词的真实命中量级在千级（实测「空调」1100、「报表」3787），
            // 单次查询扫 20 万条 key 足够覆盖，且不做任何正文解压。
            let scan_cap = 200_000usize;
            for seg in state.segments.iter().rev() {
                let seg_docs = seg.index.doc_count();
                if seg_docs == 0 {
                    continue;
                }
                let candidates = self.candidate_docs_in_segment(
                    seg,
                    &words,
                    mode,
                    scan_cap.min(seg_docs as usize),
                )?;
                // 逐候选的 `doc_key_at` / `lookup_in_state` / `record` 都是只读 mmap 探测，
                // 冷缓存下每次要摸多段页：串行时 5000 命中要 2s（实测 content:合同 2020ms、
                // content:加密 2348ms）。按批并行预取，再按原 doc 顺序去重落库，顺序与结果不变。
                let mut start = 0usize;
                while start < candidates.len() && hits.len() < limit {
                    let end = (start + 8192).min(candidates.len());
                    let evaluated: Vec<Option<(u64, String, u64)>> = candidates[start..end]
                        .par_iter()
                        .map(|&doc_id| -> Result<Option<(u64, String, u64)>> {
                            let key = seg.index.doc_key_at(doc_id)?;
                            if Self::lookup_in_state(&state, key) != Some((seg.def.id, doc_id)) {
                                return Ok(None);
                            }
                            let record = seg.meta.record(doc_id)?;
                            if !doc_matches_filters(&record, &parsed.filters) {
                                return Ok(None);
                            }
                            Ok(Some((key, record.volume_id, record.frn)))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    for item in evaluated {
                        if hits.len() >= limit {
                            break;
                        }
                        let Some((key, volume_id, frn)) = item else {
                            continue;
                        };
                        if !seen.insert(key) {
                            continue;
                        }
                        hits.push((volume_id, frn, 1.0));
                    }
                    start = end;
                }
                if hits.len() >= limit {
                    break;
                }
            }
            hits.truncate(limit);
            return Ok(hits);
        }
        // 逐篇解压正文校验/打分的预算：高频词命中多且正文大时，逐篇解压就是 10s 级
        // （实测 content:空调 inner_ms=16347、hits=1100）。正文解压只是候选校验手段，
        // 用预算封顶：预算内逐篇校验，用完即停止扫描。
        // 注意 service 侧会用 limit=50000 来取候选再二次过滤，所以这里必须是
        // **绝对上限**，不能只按 limit 线性放大，否则等于没有上限。
        //
        // 旧口径是「解压篇数 2048 + 扫描 8192」这两个**按篇数**的硬上限，实测会把
        // 结果悄悄截断成漏查：4 字以上的词走非精确路径（如 `content:有限公司`），
        // 候选多是几百字节的小文档，32MB 字节预算本来允许解 3 万篇，却被 2048 篇
        // 的篇数上限先卡住 —— 后面段里的命中全丢，用户看到的就是「搜不全」。
        // 因此改为**以字节为唯一主预算**，篇数上限只保留一个宽松的兜底，
        // 再加一道墙钟保险丝（只在病态语料上触发，正常查询碰不到）。
        // 2026-12-30 实测：`content:machuntian`（10 字节 ASCII 串，118 万文档语料）
        // 3-gram 交集候选 5 万、真命中 420；逐篇校验是**冷随机页读取**主导，
        // 40 万次 4KB 随机读 ≈ 53s（limit=500 与 50000 一样慢，与请求 limit 无关）。
        // 一次这样的查询还会把服务端串行化：并发进来的 status/其它 search 全部排队
        // 25–50s，GUI 15s 超时 → 用户看到「搜索失败」。
        // 口径修正：候选上限（CONTENT_FAST_CAP）不变，但**单次查询的正文校验成本**
        // 必须封顶在百毫秒级；宽泛稀疏词只返回探针阶段已确认的命中（宁少不全），
        // 常见词因为命中率高会继续推进，召回不受影响。
        let decode_budget_cap = 4_096usize;
        let scan_budget_cap = 24_000usize;
        // 探针阶段：先验证这么多篇，命中率低于阈值就认定剩余候选同分布、直接收。
        const PROBE_DOCS: usize = 256;
        const PROBE_MIN_HIT_RATE: f32 = 0.05;
        let mut decode_budget: usize = limit.saturating_mul(16).clamp(4_096, decode_budget_cap);
        // 候选扫描预算：高频词每段候选可达 2 万（scan_cap），15 个段累加就是三十万次
        // doc_key_at（每次要摸 mmap 页）。冷缓存下这就是 10–40s 的随机读（实测
        // content:报表 38s、inner_ms=37469）。扫描量同样封顶。
        let mut scan_budget: usize = limit.saturating_mul(64).clamp(8_192, scan_budget_cap);
        // 正文解压还有字节预算：同一批候选里若都是几百 KB 的 sql/log/html（真实语料
        // 里「空调」正是这类），逐篇解压就是几百 MB 解压量、16s 级（实测
        // content:空调 inner_ms=16347、hits=1100）。按 record.size 预估解压成本，
        // 累计超过预算就停。预算是主控：大文档少解、小文档多解。
        let mut decode_bytes_budget: u64 = (limit as u64)
            .saturating_mul(64 << 10)
            .clamp(8 << 20, 24 << 20);
        let scan_cap = limit.saturating_mul(24).max(20_000);
        let decode_total = decode_budget;
        // 探针早停后要连外层「按段推进」一起收，否则下一段会重新开一轮扫描。
        let mut stop_all = false;
        // 不做墙钟熔断：结果必须可复现（同样的查询在任何机器上召回一致）。
        // 成本由字节预算 + 篇数兜底决定，两者都是确定值。

        for seg in state.segments.iter().rev() {
            let seg_docs = seg.index.doc_count();
            if seg_docs == 0 {
                continue;
            }
            let candidates: Vec<u32> = if words.is_empty() {
                // 仅过滤条件：扫全段，过滤后收集。
                (0..seg_docs).collect()
            } else {
                self.candidate_docs_in_segment(seg, &words, mode, scan_cap.min(seg_docs as usize))?
            };
            let mut start = 0usize;
            while start < candidates.len()
                && hits.len() < limit
                && scan_budget > 0
                && (words.is_empty() || decode_budget > 0)
            {
                let end = (start + 4096).min(candidates.len());
                // 阶段一（并行）：取 key、校验归属、过滤。全是只读 mmap 探测，冷缓存下
                // 每次要摸随机页，串行是主要成本（与精确 gram 快路径同款处理）。
                let evaluated: Vec<Option<(u64, u32, String, u64, u64)>> = candidates[start..end]
                    .par_iter()
                    .map(|&doc_id| -> Result<Option<(u64, u32, String, u64, u64)>> {
                        let key = seg.index.doc_key_at(doc_id)?;
                        if Self::lookup_in_state(&state, key) != Some((seg.def.id, doc_id)) {
                            return Ok(None);
                        }
                        let record = seg.meta.record(doc_id)?;
                        if !doc_matches_filters(&record, &parsed.filters) {
                            return Ok(None);
                        }
                        Ok(Some((
                            key,
                            doc_id,
                            record.volume_id,
                            record.frn,
                            record.size.max(1),
                        )))
                    })
                    .collect::<Result<Vec<_>>>()?;
                // 阶段二（串行）：扣预算、去重，挑出需要解压校验的文档。
                let mut batch: Vec<(u64, u32, String, u64, u64)> = Vec::new();
                let mut exhausted = false;
                for item in evaluated.into_iter().flatten() {
                    if scan_budget == 0 {
                        exhausted = true;
                        break;
                    }
                    scan_budget -= 1;
                    let (key, doc_id, volume_id, frn, size) = item;
                    if seen.contains(&key) {
                        continue;
                    }
                    if words.is_empty() {
                        seen.insert(key);
                        hits.push((volume_id, frn, 1.0));
                        if hits.len() >= limit {
                            break;
                        }
                        continue;
                    }
                    if decode_budget == 0 || size > decode_bytes_budget {
                        // 预算不够再解一篇这么大的正文：停止扫描（宁可少召回）。
                        exhausted = true;
                        break;
                    }
                    decode_bytes_budget -= size;
                    decode_budget -= 1;
                    batch.push((key, doc_id, volume_id, frn, size));
                }
                // 阶段三（并行）：解压正文 + 校验打分。旧实现逐篇串行解压，
                // 5 字词候选上千篇时就是 3s 级，而多核完全没被用上。
                //
                // 再进一步：库里同一份正文只存一次（96-bit 内容指纹去重），所以先按
                // print 归并，一份正文只解压一次、只校验一次，再把结论分发给共享该
                // print 的所有文档。语料里重复文件越多，收益越大，且语义完全等价。
                let mut print_ids: Vec<u32> = Vec::with_capacity(batch.len());
                for (_, doc_id, _, _, _) in &batch {
                    print_ids.push(seg.index.doc_print_id(*doc_id)?);
                }
                let mut uniq_prints = print_ids.clone();
                uniq_prints.sort_unstable();
                uniq_prints.dedup();
                let verdicts: Vec<Option<f32>> = uniq_prints
                    .par_iter()
                    .map(|&pid| score_print_pruned(seg, pid, &words, mode))
                    .collect::<Result<Vec<_>>>()?;
                let mut by_print: std::collections::HashMap<u32, Option<f32>> =
                    std::collections::HashMap::with_capacity(uniq_prints.len());
                for (pid, verdict) in uniq_prints.into_iter().zip(verdicts) {
                    by_print.insert(pid, verdict);
                }
                for (i, (key, _doc_id, volume_id, frn, _size)) in batch.into_iter().enumerate() {
                    let Some(score) = by_print.get(&print_ids[i]).copied().flatten() else {
                        continue;
                    };
                    if !seen.insert(key) {
                        continue;
                    }
                    hits.push((volume_id, frn, score));
                    if hits.len() >= limit {
                        break;
                    }
                }
                if !exhausted {
                    let decoded = decode_total.saturating_sub(decode_budget);
                    if decoded >= PROBE_DOCS
                        && (hits.len() as f32) < decoded as f32 * PROBE_MIN_HIT_RATE
                    {
                        // 命中率 < 5%：剩余候选大概率同分布，继续扫只是用 1ms/篇的
                        // 冷随机读换零星命中，收。
                        exhausted = true;
                        stop_all = true;
                    }
                }
                if exhausted || hits.len() >= limit {
                    break;
                }
                start = end;
            }
            if stop_all || hits.len() >= limit || scan_budget == 0 || decode_budget == 0 {
                break;
            }
        }
        // 轻量打分：稳定按分数降序（同分保持段/文档顺序）。
        hits.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        hits.truncate(limit);
        Ok(hits)
    }

    fn candidate_docs_in_segment(
        &self,
        seg: &LoadedSegment,
        words: &[String],
        mode: MatchMode,
        cap: usize,
    ) -> Result<Vec<u32>> {
        let seg_docs = seg.index.doc_count();
        let all_docs = || (0..seg_docs).collect::<Vec<u32>>();
        if words.is_empty() {
            return Ok(all_docs());
        }
        match mode {
            MatchMode::Any => {
                let mut union: Vec<u32> = Vec::new();
                let mut seen: HashSet<u32> = HashSet::new();
                for w in words {
                    let grams = analyze_query_grams(w);
                    if grams.is_empty() {
                        // 有无法 gram 化的词（纯标点/非 ASCII 字母）：Any 需要全段验证。
                        if text_word_has_any_alnum(w) {
                            return Ok(all_docs());
                        }
                        continue;
                    }
                    let docs = seg.index.candidate_docs_for_grams(&grams, cap)?;
                    for d in docs {
                        if seen.insert(d) {
                            union.push(d);
                            if union.len() >= cap {
                                return Ok(union);
                            }
                        }
                    }
                }
                Ok(union)
            }
            MatchMode::All => {
                let mut result: Option<HashSet<u32>> = None;
                for w in words {
                    let grams = analyze_query_grams(w);
                    if grams.is_empty() {
                        if text_word_has_any_alnum(w) {
                            return Ok(all_docs());
                        }
                        continue;
                    }
                    let docs: HashSet<u32> = seg
                        .index
                        .candidate_docs_for_grams(&grams, cap)?
                        .into_iter()
                        .collect();
                    result = Some(match result {
                        None => docs,
                        Some(prev) => prev.intersection(&docs).copied().collect(),
                    });
                    if result.as_ref().is_some_and(|r| r.is_empty()) {
                        return Ok(Vec::new());
                    }
                }
                let mut out: Vec<u32> = result.unwrap_or_default().into_iter().collect();
                out.sort_unstable();
                Ok(out)
            }
            MatchMode::Exact => {
                // 合并所有词的重叠 gram；若查询含非空白拼接的完整短语，直接对整串
                // 取 gram 可收紧候选，但词间空格会破坏 ASCII 3-gram；按词取 AND 近似，
                // 最终由 score_text 校验顺序与连续性。
                let mut result: Option<HashSet<u32>> = None;
                for w in words {
                    let grams = analyze_query_grams(w);
                    if grams.is_empty() {
                        if text_word_has_any_alnum(w) {
                            return Ok(all_docs());
                        }
                        continue;
                    }
                    let docs: HashSet<u32> = seg
                        .index
                        .candidate_docs_for_grams(&grams, cap)?
                        .into_iter()
                        .collect();
                    result = Some(match result {
                        None => docs,
                        Some(prev) => prev.intersection(&docs).copied().collect(),
                    });
                    if result.as_ref().is_some_and(|r| r.is_empty()) {
                        return Ok(Vec::new());
                    }
                }
                let mut out: Vec<u32> = result.unwrap_or_default().into_iter().collect();
                out.sort_unstable();
                Ok(out)
            }
        }
    }

    /// 拼音辅库查询：`for_full=true` 全拼走整词倒排精确求交（见 [`Self::search_pinyin_full`]）；
    /// `for_full=false` 首字母走 3 阶连写 gram 求交（宽召回）。主库/辅库都是同一
    /// LightContentIndex，只是 body 文本不同。
    pub fn search_pinyin(
        &self,
        query_text: &str,
        limit: usize,
        for_full: bool,
    ) -> Result<Vec<(String, u64, f32)>> {
        if limit == 0 || !query_text.is_ascii() {
            return Ok(Vec::new());
        }
        let _ = self.reload();
        let state = self.state.read();
        let terms: Vec<String> = query_text
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric()))
            .collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        if for_full {
            let terms = Self::normalize_full_terms(&terms);
            return Self::search_pinyin_full(&state, &terms, limit);
        }
        // 首字母侧：候选 = 3 阶连写 gram 求交（`mct` = 连续三个首字母），命中即收，
        // 不再逐篇解压校验（旧口径校验 200 篇要解压 200 次，实测 `content:mct` 865ms）。
        // 代价是跨音节边界的偶发三连带少量误报，首字母查询本来就是宽召回。
        let scan_cap = limit.saturating_mul(8).max(2_000);
        let mut hits: Vec<(String, u64, f32)> = Vec::new();
        let mut seen_keys: HashSet<u64> = HashSet::new();
        for seg in state.segments.iter().rev() {
            if hits.len() >= limit {
                break;
            }
            let candidates = pinyin_candidates_in_segment(seg, &terms, scan_cap)?;
            for doc_id in candidates {
                if hits.len() >= limit {
                    break;
                }
                let Ok(record) = seg.meta.record(doc_id) else {
                    continue;
                };
                let key = doc_key(&record.volume_id, record.frn);
                if seen_keys.insert(key) {
                    hits.push((record.volume_id, record.frn, 1.0));
                }
            }
        }
        Ok(hits)
    }

    /// 全拼查询词条归一成「音节 / 半截音节」列表：
    /// - 连续拼接的全拼（`machuntian`）按 strict/loose 切分成音节（`ma chun tian`）；
    /// - 带半截尾音（`machunti` → `ma chun ti`）保留尾段，后面按前缀展开；
    /// - 混写（`mchuntian` → `m chun tian`、`mact` → `ma c t`）同样拆开，单字母
    ///   交给前缀展开（`m` → ma/me/mi…）；
    /// - 已经是音节（`chun`）或切不动（`xyz`/`abc123`）的原样保留，由后续步骤处理。
    fn normalize_full_terms(chunks: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(chunks.len() + 2);
        for chunk in chunks {
            if crate::pinyin_aux::is_pinyin_syllable(chunk) {
                out.push(chunk.clone());
                continue;
            }
            if !chunk.bytes().all(|b| b.is_ascii_lowercase()) {
                // 含数字等非纯小写字母的词条不切分、不展开（交给精确路直接判空）。
                out.push(chunk.clone());
                continue;
            }
            let split = crate::pinyin_aux::split_pinyin_query(chunk)
                .or_else(|| crate::pinyin_aux::split_pinyin_query_loose(chunk));
            match split {
                Some((heads, tail))
                    if !heads.is_empty() && (heads.len() >= 2 || !tail.is_empty()) =>
                {
                    out.extend(heads);
                    if !tail.is_empty() {
                        split_tail_into(&tail, &mut out);
                    }
                }
                // 切不动（`qw` 这种纯首字母串，由首字母辅库负责；`xyz`/`abc123`
                // 这类非拼音串）原样保留，不拆成单字母乱展开。
                // 例外：前面已经切出真实音节（`ma ct` 的 `ct`）时，这里的「切不动」
                // 其实是「纯首字母尾串」，按 split_tail_into 拆开交给前缀展开。
                _ => {
                    let has_head = out
                        .iter()
                        .any(|x| crate::pinyin_aux::is_pinyin_syllable(x));
                    if has_head {
                        split_tail_into(chunk, &mut out);
                    } else {
                        out.push(chunk.clone());
                    }
                }
            }
        }
        out
    }

    /// 全拼查询的整词倒排求交（`search_pinyin` 的 `for_full=true` 分支）。
    ///
    /// 辅库正文的 token 形态（`findx2_pinyin::pinyin_texts`）：音节流 + 2 阶连写 +
    /// 3 阶连写。查询的「相邻音节」在索引里就是一个整词 token：
    /// `ma chun tian` → `machuntian`（3 阶）；`ma chun` → `machun`（2 阶）；
    /// `chun` → `chun`（单音节）。直接查 posting 即精确命中（同音相邻音节全收，
    /// 与 `content:马春田` 的召回对齐），不展开候选、不解压正文。
    ///
    /// 历史教训：旧实现用 3-gram 求候选再逐篇解压正文确认。拼音文本字母表只有
    /// a–z+空格，3-gram 在 64KB 块里几乎全饱和，块布隆/文档 3-gram 都筛不掉
    /// >1MB 的巨文档（198 篇候选里一半是巨文档），校验一次要解压 685MB：
    /// 实测 `ma chun tian` 候选 2629 篇、热缓存 137ms、冷盘 10s。
    ///
    /// 输入形态（用户口径：`machuntian`/`mchuntian`/`mct`/`mact` 都要能搜到）：
    /// - 完整音节直接用；不完整音节（混写首字母 `m`、半截尾音 `ti`）用
    ///   `syllables_with_prefix` 展开（`m` → ma/me/mi…；`ti` → ti/tian/tiao…）；
    /// - 展开后逐组合查 posting 取并集，组合数封顶 `FULL_COMBOS_CAP`
    ///   （`ma c t` = 33×19=627 组仍可走；更多首字母交给首字母辅库）；
    /// - ≥4 音节按相邻 3 音节窗口拆成多个 token 求交（`ma chun tian xi` →
    ///   `machuntian` ∩ `chuntianxi`）；
    /// - 精确路零命中时做一轮单音节模糊音替换兜底（z/zh、an/ang、n/l…）。
    fn search_pinyin_full(
        state: &LoadedState,
        terms: &[String],
        limit: usize,
    ) -> Result<Vec<(String, u64, f32)>> {
        let hits = Self::pinyin_full_lookup(state, terms, limit)?;
        if !hits.is_empty() || terms.len() > 3 {
            return Ok(hits);
        }
        // 模糊音兜底（仅精确路零命中时；逐位置替换一个完整音节）：
        // `zhan san` → `zhang san` 这类模糊音仍能召回。
        let mut seen: HashSet<u64> = HashSet::new();
        let mut out: Vec<(String, u64, f32)> = Vec::new();
        for i in 0..terms.len() {
            if !crate::pinyin_aux::is_pinyin_syllable(&terms[i]) {
                continue;
            }
            for v in crate::pinyin_aux::fuzzy_variants(&terms[i]) {
                if v == terms[i] {
                    continue;
                }
                let mut alt: Vec<String> = terms.to_vec();
                alt[i] = v.to_string();
                for (vid, frn, score) in Self::pinyin_full_lookup(state, &alt, limit)? {
                    if seen.insert(doc_key(&vid, frn)) {
                        out.push((vid, frn, score));
                    }
                    if out.len() >= limit {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }

    /// `search_pinyin_full` 的一次精确求交：每个词条必须是完整音节或可前缀展开
    /// 的不完整音节，「相邻音节」按窗口拼成整词 token 查 posting。
    fn pinyin_full_lookup(
        state: &LoadedState,
        terms: &[String],
        limit: usize,
    ) -> Result<Vec<(String, u64, f32)>> {
        // 词条 → 候选音节列表
        let k = terms.len();
        let mut choices: Vec<Vec<String>> = Vec::with_capacity(k);
        let mut combos: usize = 1;
        for (i, t) in terms.iter().enumerate() {
            let list: Vec<String> = if crate::pinyin_aux::is_pinyin_syllable(t) {
                if i + 1 == k && k >= 2 {
                    // 末音节可能没打完（`machunti` 的 `ti` 应命中 `tian`；`ma chun ti`
                    // 同理）：按前缀把 ti/tian/tiao/tie/ting 全收。完整音节本身是前缀
                    // 表的第一项，所以列表总包含它自己。单音节查询（`k == 1`）不收，
                    // 避免 `ma` 无故扩大成 mai/man/mang/mao。
                    crate::pinyin_aux::syllables_with_prefix(t)
                        .into_iter()
                        .map(str::to_string)
                        .collect()
                } else {
                    vec![t.clone()]
                }
            } else {
                // 非全小写字母（如数字串）没有音节可展开 → 直接无命中
                if !t.bytes().all(|b| b.is_ascii_lowercase()) {
                    return Ok(Vec::new());
                }
                crate::pinyin_aux::syllables_with_prefix(t)
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            };
            if list.is_empty() {
                return Ok(Vec::new());
            }
            combos = combos.saturating_mul(list.len());
            choices.push(list);
        }
        // 组合数上限：`ma c t`（ma + 两个首字母）= 33×19 = 627 组仍可承受；
        // 三个单字母（`m c t`，纯首字母）展开 = 约 21×33×19 ≈ 1.3 万组——
        // 只做 posting 查表，实测仍在几十毫秒内，放开到 2 万让「首字母 = 音节首字母」
        // 的精确求交可用；再大（≥4 个首字母混写）不走这条精确路，由首字母辅库宽召回兜底。
        const FULL_COMBOS_CAP: usize = 1_024;
        const SINGLE_LETTER_TRIPLE_CAP: usize = 20_000;
        let all_single_letter = terms.len() <= 3 && terms.iter().all(|t| t.len() == 1);
        let combo_cap = if all_single_letter {
            SINGLE_LETTER_TRIPLE_CAP
        } else {
            FULL_COMBOS_CAP
        };
        if combos > combo_cap {
            return Ok(Vec::new());
        }
        let win = k.min(3);
        let n_windows = k - win + 1;
        // 多窗口求交 / 多音节组合并集时每个窗口的候选要留余量：token posting 不保证同序，
        // 若某窗口只取前 limit 篇，交集/并集会在 key 展开中途被截断漏掉真命中
        // （`mact` 曾在 ma+chun+tian 之前的组合填满 3000 篇，15 篇马春田漏 2 篇）。
        let cap = if n_windows > 1 || combos > 1 {
            limit.saturating_mul(16).max(2_048)
        } else {
            limit
        };
        let mut hits: Vec<(String, u64, f32)> = Vec::new();
        let mut seen_keys: HashSet<u64> = HashSet::new();
        for seg in state.segments.iter().rev() {
            if hits.len() >= limit {
                break;
            }
            // 逐窗口：该窗口内所有音节组合的整词 token posting 并集（段内 doc_id）
            let mut windows: Vec<HashSet<u32>> = Vec::with_capacity(n_windows);
            for wi in 0..n_windows {
                let a = &choices[wi];
                let b = choices.get(wi + 1);
                let c = choices.get(wi + 2);
                let mut keys: Vec<u64> = Vec::new();
                let mut buf = String::new();
                match (b, c) {
                    (Some(b), Some(c)) if win == 3 => {
                        for x0 in a {
                            for x1 in b {
                                for x2 in c {
                                    buf.clear();
                                    buf.push_str(x0);
                                    buf.push_str(x1);
                                    buf.push_str(x2);
                                    if let Some(key) = crate::light::ascii_token_key(&buf) {
                                        keys.push(key);
                                    }
                                }
                            }
                        }
                    }
                    (Some(b), _) => {
                        for x0 in a {
                            for x1 in b {
                                buf.clear();
                                buf.push_str(x0);
                                buf.push_str(x1);
                                if let Some(key) = crate::light::ascii_token_key(&buf) {
                                    keys.push(key);
                                }
                            }
                        }
                    }
                    _ => {
                        for x0 in a {
                            if let Some(key) = crate::light::ascii_token_key(x0) {
                                keys.push(key);
                            }
                        }
                    }
                }
                // 去重但保留「展开顺序」：音节表按字母序，`m`→ma/mai/man/… 先展开
                // 自然的组合（`mchuntian` 的 ma+chun+tian 排在前面）；命中 doc 数
                // 达到 cap 提前收尾时不会被哈希序随机丢掉。
                let mut seen_local: HashSet<u64> = HashSet::with_capacity(keys.len());
                keys.retain(|key| seen_local.insert(*key));
                let mut docs: HashSet<u32> = HashSet::new();
                'keys: for key in keys {
                    for d in seg.index.candidate_docs_for_grams(&[key], cap)? {
                        docs.insert(d);
                        if docs.len() >= cap {
                            break 'keys;
                        }
                    }
                }
                if docs.is_empty() {
                    windows.clear();
                    break;
                }
                windows.push(docs);
            }
            if windows.is_empty() {
                continue;
            }
            // 多窗口求交（从最小集合起筛）
            windows.sort_by_key(|w| w.len());
            let mut cand: Vec<u32> = windows[0].iter().copied().collect();
            for w in &windows[1..] {
                cand.retain(|d| w.contains(d));
                if cand.is_empty() {
                    break;
                }
            }
            cand.sort_unstable();
            for doc_id in cand {
                if hits.len() >= limit {
                    break;
                }
                let Ok(record) = seg.meta.record(doc_id) else {
                    continue;
                };
                let key = doc_key(&record.volume_id, record.frn);
                if seen_keys.insert(key) {
                    hits.push((record.volume_id, record.frn, 1.0));
                }
            }
        }
        Ok(hits)
    }

    pub fn search(&self, query_text: &str, limit: usize) -> Result<Vec<ContentHit>> {
        let ids = self.search_ids_mode(query_text, limit, MatchMode::Any)?;
        let terms = crate::index::content_needles(query_text);
        let mut out = Vec::with_capacity(ids.len());
        let cap = ids.len().min(5);
        for (i, (volume_id, frn, score)) in ids.into_iter().enumerate() {
            let snippet = if i < cap && !terms.is_empty() {
                let key = doc_key(&volume_id, frn);
                self.lookup_doc(key)
                    .and_then(|(_, text)| build_snippet(text.as_str(), query_text, &terms, 0))
                    .map(|(html, _, _)| html)
                    .unwrap_or_default()
            } else {
                String::new()
            };
            out.push(ContentHit {
                volume_id,
                frn,
                score,
                snippet,
            });
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Snippets / preview
    // -----------------------------------------------------------------------

    pub fn snippets_for_keys(
        &self,
        query_text: &str,
        keys: &[u64],
        cap: usize,
    ) -> Result<HashMap<u64, String>> {
        Ok(self
            .snippets_for_keys_windowed(query_text, keys, cap, 0)?
            .into_iter()
            .map(|(k, (html, _, _))| (k, html))
            .collect())
    }

    pub fn snippets_for_keys_windowed(
        &self,
        query_text: &str,
        keys: &[u64],
        cap: usize,
        window_idx: usize,
    ) -> Result<HashMap<u64, (String, usize, usize)>> {
        let mut out = HashMap::new();
        if keys.is_empty() || cap == 0 {
            return Ok(out);
        }
        let terms = crate::index::content_needles(query_text);
        if terms.is_empty() {
            return Ok(out);
        }
        let _ = self.reload();
        // 并行取摘要：单篇要整篇解压再定位命中（实测大 docx 单篇数以百毫秒），
        // 串行 10 篇就是 500ms 长尾（`content:zhangsan` 历史 format_ms=559）。
        // 每篇独立只读，par_iter 安全；`cap` 已按页大小截断；超时单篇会被拉黑。
        let cand: Vec<u64> = keys
            .iter()
            .take(cap.min(SNIPPET_PAR_MAX))
            .copied()
            .collect();
        let hit: Vec<(u64, (String, usize, usize))> = cand
            .par_iter()
            .filter_map(|key| {
                if self.snippet_slow.lock().contains(key) {
                    return None;
                }
                let ckey = (*key, query_text.to_string(), window_idx);
                if let Some(hit) = self.snippets.lock().get(&ckey) {
                    return Some((*key, hit));
                }
                let t0 = Instant::now();
                let state = self.state.read();
                let (sid, doc_id) = Self::lookup_in_state(&state, *key)?;
                let seg = Self::find_segment(&state, sid)?;
                let record = seg.meta.record(doc_id).ok()?;
                if record.size > SNIPPET_LIST_MAX_BYTES {
                    return None;
                }
                let text = seg.index.text_for_doc(doc_id).ok()?;
                drop(state);
                let v = build_snippet(&text, query_text, &terms, window_idx)?;
                if t0.elapsed().as_millis() as u64 > SNIPPET_SLOW_MS {
                    // 一篇慢文档会把整页摘要拖成几百毫秒：记入黑名单，永久跳过。
                    self.snippet_slow.lock().insert(*key);
                    return None;
                }
                Some((*key, v))
            })
            .collect();
        for (key, v) in hit {
            // 摘要一律进缓存：超预算也不能不缓存，否则同一查询每次都要重算。
            self.snippets
                .lock()
                .put((key, query_text.to_string(), window_idx), v.clone());
            out.insert(key, v);
        }
        Ok(out)
    }

    pub fn all_windows_for_key(
        &self,
        query_text: &str,
        key: u64,
        cap: usize,
    ) -> Result<Option<(Vec<(usize, String)>, usize)>> {
        if cap == 0 {
            return Ok(None);
        }
        let terms = crate::index::content_needles(query_text);
        if terms.is_empty() {
            return Ok(None);
        }
        let _ = self.reload();
        let state = self.state.read();
        let Some((sid, doc_id)) = Self::lookup_in_state(&state, key) else {
            return Ok(None);
        };
        let Some(seg) = Self::find_segment(&state, sid) else {
            return Ok(None);
        };
        let record = seg.meta.record(doc_id)?;
        if record.size > SNIPPET_LIST_MAX_BYTES {
            return Ok(None);
        }
        let text = seg.index.text_for_doc(doc_id)?;
        drop(state);
        Ok(crate::snippet::windows_for_text(
            &text, query_text, &terms, cap,
        ))
    }

    pub fn full_text_for_key(
        &self,
        query_text: &str,
        key: u64,
        wire_cap: usize,
    ) -> Result<Option<(String, Vec<(usize, usize)>, usize, bool)>> {
        let terms = crate::index::content_needles(query_text);
        if terms.is_empty() {
            return Ok(None);
        }
        let Some((_, text)) = self.lookup_doc(key) else {
            return Ok(None);
        };
        let text: &str = text.as_str();
        let mut spans = crate::snippet::match_spans(text, &terms);
        let total = spans.len();
        let mut out = text.to_owned();
        let mut truncated = false;
        if out.len() > wire_cap {
            let mut n = wire_cap.min(out.len());
            while !out.is_char_boundary(n) {
                n -= 1;
            }
            out.truncate(n);
            out.push_str("\n[内容过长，仅显示开头部分]");
            truncated = true;
        }
        spans.retain(|(a, _)| *a < out.len());
        Ok(Some((out, spans, total, truncated)))
    }

    pub fn flags_for_keys(
        &self,
        keys: &[u64],
        cap: usize,
    ) -> Result<HashMap<u64, ContentDocFlags>> {
        let mut out = HashMap::new();
        if keys.is_empty() || cap == 0 {
            return Ok(out);
        }
        let _ = self.reload();
        let state = self.state.read();
        for key in keys.iter().take(cap) {
            let Some((sid, doc_id)) = Self::lookup_in_state(&state, *key) else {
                continue;
            };
            let Some(seg) = Self::find_segment(&state, sid) else {
                continue;
            };
            let Ok(record) = seg.meta.record(doc_id) else {
                continue;
            };
            let flags = record.content_flags();
            if flags.has_macros || flags.encrypted || flags.partial {
                out.insert(*key, flags);
            }
        }
        Ok(out)
    }
}

impl findx2_core::ContentSearch for LightContentIndex {
    fn search_content(
        &self,
        query: &str,
        limit: usize,
        mode: findx2_core::ContentMatchMode,
    ) -> std::result::Result<Vec<(String, u64)>, findx2_core::Error> {
        let m = match mode {
            findx2_core::ContentMatchMode::Exact => MatchMode::Exact,
            findx2_core::ContentMatchMode::All => MatchMode::All,
            findx2_core::ContentMatchMode::Any => MatchMode::Any,
        };
        self.search_ids_mode(query, limit, m)
            .map(|hits| hits.into_iter().map(|(v, f, _)| (v, f)).collect())
            .map_err(|e| findx2_core::Error::Persist(format!("内容索引查询失败: {e}")))
    }
}

// ---------------------------------------------------------------------------
// Snapshot helper (for commit/optimize while mutating state)
// ---------------------------------------------------------------------------

struct SnapshotClone {
    segment_handles: Vec<(u64, Arc<LightIndex>, Arc<SegmentMeta>)>,
    tombstones: HashMap<u64, u64>,
}

impl SnapshotClone {
    fn from_state(state: &LoadedState) -> Self {
        Self {
            segment_handles: state
                .segments
                .iter()
                .map(|s| (s.def.id, s.index.clone(), s.meta.clone()))
                .collect(),
            tombstones: state.tombstones.clone(),
        }
    }

    fn lookup(&self, key: u64) -> Option<(u64, u32)> {
        let hide_before = self.tombstones.get(&key).copied().unwrap_or(0);
        for (sid, index, meta) in self.segment_handles.iter().rev() {
            if *sid < hide_before {
                continue;
            }
            let _ = index;
            if let Ok(Some(doc_id)) = meta.lookup_key(key) {
                return Some((*sid, doc_id));
            }
        }
        None
    }

    fn active(&self, key: u64) -> bool {
        self.lookup(key).is_some()
    }
}

fn write_meta_marker(dir: &Path, generation: u64) -> Result<()> {
    // 供服务/CLI 检查目录已建成；同时明确标记 light 引擎。
    let marker = serde_json::json!({
        "engine": "light",
        "format_version": 1,
        "generation": generation,
    });
    let path = dir.join(META_MARKER_FILE);
    let tmp = tmp_sibling(&path);
    let bytes = serde_json::to_vec(&marker).unwrap_or_default();
    {
        let mut f = File::create(&tmp).map_err(|e| io_err(&tmp, e))?;
        f.write_all(&bytes).map_err(|e| io_err(&tmp, e))?;
    }
    fs::rename(&tmp, &path).map_err(|e| io_err(&path, e))?;
    Ok(())
}

pub fn is_light_dir(dir: &Path) -> bool {
    dir.join(MANIFEST_FILE).is_file()
}

/// 只读文档数（不打开段/mmap）：读 manifest 的 live_docs。
pub fn manifest_live_docs(dir: &Path) -> Option<u64> {
    let raw = fs::read(dir.join(MANIFEST_FILE)).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    v.get("live_docs").and_then(|x| x.as_u64())
}

// ---------------------------------------------------------------------------
// Text matching / scoring
// ---------------------------------------------------------------------------

fn text_word_has_any_alnum(word: &str) -> bool {
    word.chars().any(|c| c.is_alphanumeric())
}

fn normalize_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            if ch.is_ascii_uppercase() {
                out.push(ch.to_ascii_lowercase());
            } else {
                out.push(ch);
            }
            last_space = false;
        }
    }
    out
}

fn count_occurrences(hay: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let mut from = 0usize;
    let mut n = 0usize;
    while let Some(p) = hay[from..].find(needle) {
        n += 1;
        from += p + needle.len().max(1);
        // 打分只需要「出现几次」的相对强弱，不需要精确计数：数到 4 次就停，
        // 命中越多越早停，越是高频词省得越多。旧实现数到 200，等于把大文档
        // 通篇扫 200 遍（实测 5 字词单查询 3s 里绝大部分耗在这里）。
        if n >= 4 {
            break;
        }
    }
    n
}

/// 文本验证 + 轻量打分；不匹配返回 None（score>0，无命中词但过滤命中时可 0）。
///
/// 性能要点：`normalize_ws` 会给每篇文档**整篇复制一份 String**，几十万字节的大文档
/// 单这一项就是几十微秒到毫秒；而绝大多数查询词在原文里就能直接找到。因此先按原文
/// 直查（零分配），查不到才退回落空白归一化，宽松语义（跨换行/连续空白仍算命中）不变。
fn score_text(text: &str, words: &[String], mode: MatchMode) -> Option<f32> {
    if words.is_empty() {
        return Some(1.0);
    }
    if let Some(score) = score_text_raw(text, words, mode) {
        return Some(score);
    }
    let hay = normalize_ws(text);
    score_text_raw(&hay, words, mode)
}

/// 块剪枝后的正文校验：只解压「布隆认为可能含某个词」的块窗口。
///
/// 语义与 `score_text` 等价：布隆没有假阴性，命中块内仍做原文校验；只要有一个词
/// 在任何候选窗口里都没找到，就退回整篇解压复核（大小写归一、跨块短语等边界），
/// 因此只会多解压、绝不漏查。真实语料里慢的根因是「为确认几个字把 50MB 巨文档
/// 整篇解压」，分块 + 块级布隆后一份 9MB 正文通常只需解 1–2 个 64KB 块。
fn score_print_pruned(
    seg: &LoadedSegment,
    print_id: u32,
    words: &[String],
    mode: MatchMode,
) -> Result<Option<f32>> {
    let fallback = |seg: &LoadedSegment| -> Result<Option<f32>> {
        let text = seg.index.text_for_print(print_id)?;
        Ok(score_text(&text, words, mode))
    };
    if words.is_empty() {
        return Ok(Some(1.0));
    }
    // 多词 Exact（短语）要求「按顺序、允许中间只隔空白」，单块窗口无法保证顺序语义，
    // 直接整篇复核；单词 Exact 等价于子串存在性，可以走剪枝。
    if mode == MatchMode::Exact && words.len() > 1 {
        return fallback(seg);
    }
    // 超过窗口覆盖长度的词（> 64 字节）在单块窗口里可能被切断，也整篇复核。
    if words.iter().any(|w| w.len() > 64) {
        return fallback(seg);
    }
    let grams: Vec<Vec<u64>> = words.iter().map(|w| analyze_query_grams(w)).collect();
    // 块级布隆判定用的 gram：再加 CJK 三字 shingle（旧版本段没有 tri，函数内会自动退回）。
    let grams_tri: Vec<Vec<u64>> = words
        .iter()
        .map(|w| crate::light::analyze_block_bloom_grams(w))
        .collect();
    let cand_res = seg
        .index
        .print_block_word_candidates(print_id, &grams, &grams_tri);
    let Some((blocks, candidates)) = cand_res? else {
        // 旧格式（整篇一条 zstd）：没有块信息，只能整篇解压。
        return fallback(seg);
    };
    if blocks == 0 {
        return fallback(seg);
    }
    // 布隆把所有块都剪掉了：该正文肯定不含任何一个词。
    if candidates.is_empty() {
        return Ok(None);
    }
    let norm_words: Vec<String> = words
        .iter()
        .map(|w| normalize_ws(w).trim().to_string())
        .collect();
    let eval_window = |window: &str, word_ids: &[usize], already: u64| -> u64 {
        let mut mask = 0u64;
        let mut norm: Option<String> = None;
        for &wi in word_ids {
            if wi >= 64 || (already >> wi) & 1 != 0 || (mask >> wi) & 1 != 0 {
                continue;
            }
            let w = words[wi].as_str();
            let wq = norm_words[wi].as_str();
            if !wq.is_empty() && (window.contains(w) || window.contains(wq)) {
                mask |= 1 << wi;
                continue;
            }
            let hay = norm.get_or_insert_with(|| normalize_ws(window));
            if !wq.is_empty() && hay.contains(wq) {
                mask |= 1 << wi;
            }
        }
        mask
    };
    let found: Vec<bool> = if words.len() <= 64 {
        // 先看首个候选块：真实命中通常在首块就找全，直接走，不再解码其余块。
        // 首块没验全（巨文档里常见词散落的布隆伪阳性），其余候选块按 8 块批量
        // 校验：每批只解析一次 500+ 块头，相邻块（含窗口借用下一块 64 字节）只解一次，
        // 命中即停。外层 par_iter 已按文档并行，不在这里再嵌套并行（避免重复解压）。
        let all_mask: u64 = if words.len() >= 64 {
            u64::MAX
        } else {
            (1u64 << words.len()) - 1
        };
        let mut found_mask = 0u64;
        let mut idx = 0usize;
        while idx < candidates.len() && found_mask != all_mask {
            let take = if idx == 0 {
                1
            } else {
                8.min(candidates.len() - idx)
            };
            let blocks: Vec<u32> = candidates[idx..idx + take]
                .iter()
                .map(|(b, _)| *b)
                .collect();
            let windows = seg.index.print_block_windows(print_id, &blocks)?;
            for (j, (_, word_ids)) in candidates[idx..idx + take].iter().enumerate() {
                found_mask |= eval_window(&windows[j], word_ids, found_mask);
            }
            idx += take;
        }
        (0..words.len())
            .map(|i| (found_mask >> i) & 1 != 0)
            .collect()
    } else {
        let mut f = vec![false; words.len()];
        for (b, word_ids) in &candidates {
            let window = seg.index.print_block_window(print_id, *b)?;
            let mut norm: Option<String> = None;
            for &wi in word_ids {
                if f[wi] {
                    continue;
                }
                let w = words[wi].as_str();
                let wq = norm_words[wi].as_str();
                if !wq.is_empty() && (window.contains(w) || window.contains(wq)) {
                    f[wi] = true;
                    continue;
                }
                let hay = norm.get_or_insert_with(|| normalize_ws(&window));
                if !wq.is_empty() && hay.contains(wq) {
                    f[wi] = true;
                }
            }
            if f.iter().all(|x| *x) {
                break;
            }
        }
        f
    };
    let score = found.iter().filter(|f| **f).count() as f32;
    // 布隆没有假阴性：任何真正出现的词，必然至少让它所在块的布隆通过，且该块窗口
    // （本块 + 后 64 字节，覆盖跨块短语）里能查到（原文或空白/大小写归一后）。
    // 因此「候选块全查完仍没找到」就是真不含，直接判 None，不再退回整篇解压。
    //
    // 2026-12-30 实测：`content:企业所得税` 的候选里有两份 20MB+ 文档只是部分 gram
    // 命中了散布在不同块（布隆假阳性），旧逻辑「找不到就整篇回退」把它们 378 块全解，
    // 单篇 156ms/130ms，是当时 132ms 的主要来源。删掉回退后这类文档只解少量候选块。
    match mode {
        MatchMode::Any => {
            if found.iter().any(|f| *f) {
                Ok(Some(score.max(1.0)))
            } else {
                Ok(None)
            }
        }
        _ => {
            if found.iter().all(|f| *f) {
                Ok(Some(score.max(1.0)))
            } else {
                Ok(None)
            }
        }
    }
}

fn score_text_raw(hay: &str, words: &[String], mode: MatchMode) -> Option<f32> {
    if words.is_empty() {
        return Some(1.0);
    }
    let q: Vec<String> = words
        .iter()
        .map(|w| normalize_ws(w).trim().to_string())
        .filter(|w| !w.is_empty())
        .collect();
    if q.is_empty() {
        return None;
    }
    match mode {
        MatchMode::Exact => {
            // 整串按空白分词后要求按顺序连续出现（允许词间只隔空白/标点，复刻短语语义）。
            let mut rest = hay;
            let mut score = 0.0f32;
            for w in &q {
                let pos = rest.find(w.as_str())?;
                let occ = count_occurrences(rest, w);
                score += 1.0 + (occ.saturating_sub(1)).min(20) as f32 * 0.1;
                rest = &rest[pos + w.len()..];
            }
            Some(score.max(1.0))
        }
        MatchMode::All => {
            let mut score = 0.0f32;
            for w in &q {
                let occ = count_occurrences(&hay, w);
                if occ == 0 {
                    return None;
                }
                score += 1.0 + (occ - 1).min(20) as f32 * 0.1;
            }
            Some(score.max(1.0))
        }
        MatchMode::Any => {
            let mut score = 0.0f32;
            let mut hit = false;
            for w in &q {
                let occ = count_occurrences(&hay, w);
                if occ > 0 {
                    hit = true;
                    score += 1.0 + (occ - 1).min(20) as f32 * 0.1;
                }
            }
            if hit {
                Some(score.max(1.0))
            } else {
                None
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pinyin query candidate + validation
// ---------------------------------------------------------------------------

/// 词前缀候选：>=3 字节用 3-gram，1–2 字节用前缀 token。
fn prefix_candidate_docs(seg: &LoadedSegment, token: &str, cap: usize) -> Result<Vec<u32>> {
    let grams = prefix_query_grams(token);
    if grams.is_empty() {
        return Ok((0..seg.index.doc_count()).collect());
    }
    seg.index.candidate_docs_for_grams(&grams, cap)
}

fn intersect_doc_sets(a: Vec<u32>, b: &[u32]) -> Vec<u32> {
    let bset: HashSet<u32> = b.iter().copied().collect();
    a.into_iter().filter(|d| bset.contains(d)).collect()
}

/// 把切分剩下的尾串拆成「单字母序列 (+ 可选尾前缀)」：
/// `ct` → c, t；`cti` → c, ti；`ctd` → c, t, d。
///
/// 切分器（`split_pinyin_query`）对 `mact` 只给出 (`["ma"], "ct")`——尾串 `ct`
/// 是两个首字母，不是音节前缀（没有 `ct*` 音节）。不拆的话
/// `syllables_with_prefix("ct")` 为空，整条查询会静默零命中。每个单字母在后续
/// 展开成「该字母开头的所有音节」（`c` → ca/ce/cha/…/chun/cuo；`t` → ta/…/tian/…），
/// 于是 `mact` → `ma c t` → 展开后能命中 `ma+chun+tian`（马春田）。
fn split_tail_into(tail: &str, out: &mut Vec<String>) {
    let bytes = tail.as_bytes();
    let is_prefix = |s: &str| !crate::pinyin_aux::syllables_with_prefix(s).is_empty();
    if bytes.is_empty() || !bytes.iter().all(|b| b.is_ascii_lowercase()) || is_prefix(tail) {
        out.push(tail.to_string());
        return;
    }
    // 找最小切点 i：前 i 个字母各自能作单字母音节（存在以它开头的音节），
    // 余下 `tail[i..]` 是合法音节前缀（`d`/`ti`/`t` 都算）。
    for i in 1..bytes.len() {
        let head_ok = bytes[..i].iter().all(|b| is_prefix(&(*b as char).to_string()));
        if head_ok && is_prefix(&tail[i..]) {
            for b in &bytes[..i] {
                out.push((*b as char).to_string());
            }
            out.push(tail[i..].to_string());
            return;
        }
    }
    out.push(tail.to_string());
}

fn pinyin_candidates_in_segment(seg: &LoadedSegment, terms: &[String], cap: usize) -> Result<Vec<u32>> {
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    // 首字母侧：先按 3 阶连写（`mct`）求交——任意位置的「连续三首字母」都能命中，
    // 不再受 20 音节分块的块首限制。命中不了（辅库还没写完 gram）再回退旧前缀 OR。
    // （全拼侧不走这里：见 `LightContentIndex::search_pinyin` 的整词倒排路径。）
    let mut lseq: Vec<String> = Vec::new();
    if terms.iter().all(|t| t.chars().all(|c| c.is_ascii_alphabetic())) {
        lseq = if terms.len() > 1 {
            terms.to_vec()
        } else {
            terms[0].chars().map(|c| c.to_string()).collect()
        };
    }
    if lseq.len() >= 3 {
        let docs = ngram_and_docs(seg, &lseq, 3)?;
        if !docs.is_empty() {
            return Ok(docs.into_iter().take(cap).collect());
        }
    }
    // 回退：单 token 前缀 OR（旧路径）。
    let mut union = Vec::new();
    let mut seen = HashSet::new();
    for t in terms {
        for d in prefix_candidate_docs(seg, t, cap)? {
            if seen.insert(d) {
                union.push(d);
                if union.len() >= cap {
                    return Ok(union);
                }
            }
        }
    }
    Ok(union)
}


/// n 阶连写 n-gram「连续」求交：`seq = ["ma","chun","tian"]`、n=3 →
/// 查 `machuntian`（按 3-gram 包含匹配）。
///
/// 辅库里每个位置都写了 2 阶/3 阶连写 gram（见 `findx2_pinyin::pinyin_texts`），
/// 同时命中即证明音节连续出现——不需要位置信息，也不用为了「相邻」逐篇解压校验
/// （旧口径上千篇校验 ≈1.5s，候选一多还会被预算截断漏召回：`content:machuntian`
/// 长期只 8–15 条，而 `content:马春田` 13 条、集合还不一致）。
///
/// n 越大越稀有：3 音节人名用 3 阶一次就能命中小集合，2 阶要多路求交且贴片更大。
fn ngram_and_docs(seg: &LoadedSegment, seq: &[String], n: usize) -> Result<Vec<u32>> {
    let seg_docs = seg.index.doc_count() as usize;
    if seq.len() < n || n < 2 {
        return Ok(Vec::new());
    }
    let grams = |s: &[String]| -> Vec<String> {
        s.windows(n)
            .map(|w| w.concat())
            .filter(|g| g.len() >= 3)
            .collect()
    };
    let g0 = grams(seq);
    if g0.is_empty() {
        return Ok(Vec::new());
    }
    let docs = and_prefix_docs(seg, &g0, seg_docs)?;
    if !docs.is_empty() {
        return Ok(docs);
    }
    // 模糊兜底：逐音节单点替换（组合数 = 音节数 × 变体数，最坏 3×4）。
    let mut seen: HashSet<u32> = HashSet::new();
    let mut out: Vec<u32> = Vec::new();
    for i in 0..seq.len() {
        for f in crate::pinyin_aux::fuzzy_variants(&seq[i]) {
            let mut alt = seq.to_vec();
            alt[i] = f.to_string();
            let g = grams(&alt);
            if g.is_empty() {
                continue;
            }
            for d in and_prefix_docs(seg, &g, seg_docs)? {
                if seen.insert(d) {
                    out.push(d);
                }
            }
        }
    }
    out.sort_unstable();
    Ok(out)
}

/// 多个前缀 gram 集合求交（每个 gram 走 `prefix_candidate_docs`，上限 = 段内全部文档）。
fn and_prefix_docs(seg: &LoadedSegment, grams: &[String], cap: usize) -> Result<Vec<u32>> {
    let mut acc: Option<Vec<u32>> = None;
    for g in grams {
        let docs = prefix_candidate_docs(seg, g, cap)?;
        acc = Some(match acc {
            None => docs,
            Some(prev) => intersect_doc_sets(prev, &docs),
        });
        if acc.as_ref().is_some_and(|c| c.is_empty()) {
            break;
        }
    }
    Ok(acc.unwrap_or_default())
}

// ---------------------------------------------------------------------------
// Snippet helper
// ---------------------------------------------------------------------------

fn build_snippet(
    text: &str,
    query_text: &str,
    terms: &[String],
    window_idx: usize,
) -> Option<(String, usize, usize)> {
    match crate::snippet::make_snippet_windowed(text, terms, window_idx) {
        Some(v) => Some(v),
        None if query_text.is_ascii() && window_idx == 0 => {
            crate::snippet::head_snippet(text).map(|html| (html, 1, 0))
        }
        None => None,
    }
}

// ---------------------------------------------------------------------------
// Aux build helper (main light -> pinyin light)
// ---------------------------------------------------------------------------

pub fn build_pinyin_aux_from_light_main(
    main_dir: &Path,
    ini_dir: &Path,
    full_dir: &Path,
    rebuild: bool,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<crate::pinyin_aux::AuxStats> {
    // 重建时必须「先建到临时目录、最后原子换上去」：以前是开头就把正式目录删掉再
    // 直接往里写，一旦中途被取消/失败（生产上真发生过：主库 118 万篇建完后辅库
    // 被 cancel 打断），拼音辅库就被留成个位数篇——主库好好的，拼音检索却废了。
    // 现在取消/失败只丢临时目录，旧辅库原样可用。
    let (ini_work, full_work, swap_back) = if rebuild {
        let ini_tmp = dir_sibling(ini_dir, "building");
        let full_tmp = dir_sibling(full_dir, "building");
        for d in [&ini_tmp, &full_tmp] {
            if d.exists() {
                fs::remove_dir_all(d).map_err(|e| io_err(d, e))?;
            }
        }
        (ini_tmp, full_tmp, true)
    } else {
        (ini_dir.to_path_buf(), full_dir.to_path_buf(), false)
    };
    let built = build_pinyin_aux_into(main_dir, &ini_work, &full_work, progress);
    match built {
        Ok(st) => {
            if swap_back {
                replace_dir_atomic(&ini_work, ini_dir)?;
                replace_dir_atomic(&full_work, full_dir)?;
            }
            Ok(st)
        }
        Err(e) => {
            if swap_back {
                let _ = fs::remove_dir_all(&ini_work);
                let _ = fs::remove_dir_all(&full_work);
            }
            Err(e)
        }
    }
}

/// `<dir>.building-<pid>`：与目标同父目录，保证同卷 rename。
fn dir_sibling(dir: &Path, tag: &str) -> PathBuf {
    let name = dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "aux".into());
    dir.with_file_name(format!("{name}.{tag}-{}", std::process::id()))
}

/// 用临时目录原子替换正式目录：先把旧的改名让路，换成功再删旧的；换失败把旧的还回去。
fn replace_dir_atomic(tmp: &Path, dst: &Path) -> Result<()> {
    let old = dir_sibling(dst, "old");
    if old.exists() {
        let _ = fs::remove_dir_all(&old);
    }
    let had_old = dst.exists();
    if had_old {
        fs::rename(dst, &old).map_err(|e| io_err(dst, e))?;
    }
    match fs::rename(tmp, dst) {
        Ok(()) => {
            if had_old {
                let _ = fs::remove_dir_all(&old);
            }
            Ok(())
        }
        Err(e) => {
            if had_old {
                let _ = fs::rename(&old, dst);
            }
            Err(io_err(dst, e))
        }
    }
}

/// 辅库正文构建（不含目录交换）：拼音换算并行、写库串行，取消即返回 `Cancelled`。
fn build_pinyin_aux_into(
    main_dir: &Path,
    ini_dir: &Path,
    full_dir: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<crate::pinyin_aux::AuxStats> {
    let main = LightContentIndex::open_reader(main_dir)?;
    let aux_ini = crate::index::open_or_create(ini_dir)?;
    let aux_full = crate::index::open_or_create(full_dir)?;
    // 全拼辅库写入必须开整词倒排（`search_pinyin` 全拼路径靠 `TAG_ASCII_WORD` 精确求交）；
    // 首字母辅库不写整词（正文是 20 音节块 + 3 字母窗口，整词无意义还白涨体积）。
    if let crate::index::ContentIndex::Light(l) = &aux_full {
        l.set_word_tokens(true);
    }
    let mut st = crate::pinyin_aux::AuxStats::default();
    let mut scanned = 0u64;
    // 批内并行解压正文（之前是单线程逐篇 decode 1.07M 篇，约占辅库重建的大头），
    // 再批内并行换算拼音、批间串行写辅库。批大小固定，峰值内存只与一批有关。
    main.for_each_active_doc_batched(PINYIN_AUX_CHUNK, |batch| {
        flush_pinyin_chunk(batch, &aux_ini, &aux_full, &mut st)?;
        scanned += batch.len() as u64;
        if !progress(scanned, st.docs) {
            return Err(Error::Cancelled);
        }
        Ok(())
    })?;
    aux_ini.commit()?;
    aux_full.commit()?;
    let _ = aux_ini.optimize();
    let _ = aux_full.optimize();
    aux_ini.commit()?;
    aux_full.commit()?;
    Ok(st)
}

/// 拼音辅库重建的单块文档数：块内**并行**换算拼音，块间**串行**写库。
///
/// 为什么这么切：换算（`pinyin_texts`）是纯 CPU、互不依赖，可以铺满所有核；
/// 写库要拿段锁、顺序追加，并行写只会互相排队。1024 篇约 2–5MB 正文，
/// 解压后铺给 rayon 足够均衡，又不至于把常驻内存抬高（目标 300–400MB）。
const PINYIN_AUX_CHUNK: usize = 1024;

/// 列表摘要并行上限：单篇整篇解压约几十毫秒，一次最多并行这么多种子，
/// 再多的条目走缓存/后续滚动，避免首屏被摘要生成拖成半秒。
const SNIPPET_PAR_MAX: usize = 32;

/// 单篇摘要耗时上限（毫秒）：超过即记入慢文件黑名单并跳过。
/// 合版 docx / 大 xlsx 单篇解压可达数百毫秒，一篇就能把整页拖到 400ms+。
const SNIPPET_SLOW_MS: u64 = 120;

fn flush_pinyin_chunk(
    buf: &[(DocMetaRecord, String)],
    aux_ini: &crate::index::ContentIndex,
    aux_full: &crate::index::ContentIndex,
    st: &mut crate::pinyin_aux::AuxStats,
) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let converted: Vec<(DocMetaRecord, String, String)> = buf
        .par_iter()
        .map(|(rec, text)| {
            let (ini, full) = crate::pinyin_aux::pinyin_texts(text);
            (rec.clone(), ini, full)
        })
        .collect();
    for (rec, ini_text, full_text) in converted {
        let meta = rec.to_doc_meta();
        if !ini_text.is_empty() {
            aux_ini.index_doc(&meta, &ini_text)?;
            st.docs_ini += 1;
        }
        if !full_text.is_empty() {
            aux_full.index_doc(&meta, &full_text)?;
            st.docs_full += 1;
        }
        if !ini_text.is_empty() || !full_text.is_empty() {
            st.docs += 1;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 文本格式迁移（v1 整篇 zstd → v2 64KB 分块 + 块级布隆）
// ---------------------------------------------------------------------------

/// 离线把内容库里所有段的文本区升级成 v2。
///
/// **前提：服务必须停止**（段文件被 mmap 持有，Windows 下不能在映射期间替换文件）。
/// 只重写文本区，倒排/元数据字节原样保留，所以不动 manifest、不改段 id、不重建索引；
/// 单段内存占用≈单篇正文大小。逐段原子替换，失败即回滚该段并中止。
///
/// 返回 `(已升级段数, 本来就是 v2 跳过段数)`。
pub fn migrate_text_format(segment_dir: &Path) -> Result<(usize, usize)> {
    let mut upgraded = 0usize;
    let mut skipped = 0usize;
    let mut files: Vec<PathBuf> = fs::read_dir(segment_dir)
        .map_err(|e| Error::Io(segment_dir.display().to_string(), e))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.extension().map(|x| x == "fxlight").unwrap_or(false)
                && p.file_name()
                    .map(|n| n.to_string_lossy().starts_with("seg-"))
                    .unwrap_or(false)
        })
        .collect();
    files.sort();
    for path in files {
        let idx = LightIndex::open(&path)?;
        if idx.print_count() == 0 {
            skipped += 1;
            continue;
        }
        let new_path = path.with_extension("v2new");
        match idx.reencode_text_section_to(&new_path) {
            Ok(false) => {
                let _ = fs::remove_file(&new_path);
                skipped += 1;
                continue;
            }
            Ok(true) => {}
            Err(e) => {
                let _ = fs::remove_file(&new_path);
                return Err(e);
            }
        }
        drop(idx);
        let bak = path.with_extension("old-v2");
        fs::rename(&path, &bak).map_err(|e| Error::Io(path.display().to_string(), e))?;
        if let Err(e) = fs::rename(&new_path, &path) {
            let _ = fs::rename(&bak, &path);
            return Err(Error::Io(path.display().to_string(), e));
        }
        let _ = fs::remove_file(&bak);
        upgraded += 1;
    }
    Ok((upgraded, skipped))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{open_or_create, MatchMode};
    use crate::DocMeta;
    use tempfile::tempdir;

    fn meta(frn: u64, volume: &str) -> DocMeta {
        DocMeta {
            frn,
            volume_id: volume.into(),
            path: format!("f{frn}.txt"),
            mtime: 0,
            size: 0,
            meta: Default::default(),
            tags: Vec::new(),
            fingerprint: None,
        }
    }

    /// 全拼词条归一的形态矩阵：连写切音节、半截尾音保留、混写单字母不拆、
    /// 全拼 + 首字母尾串（`ma ct`）拆成单字母。
    #[test]
    fn normalize_full_terms_forms() {
        let n = |v: &[&str]| -> Vec<String> {
            LightContentIndex::normalize_full_terms(
                &v.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
        };
        assert_eq!(n(&["machuntian"]), ["ma", "chun", "tian"]);
        assert_eq!(n(&["ma", "chun", "tian"]), ["ma", "chun", "tian"]);
        assert_eq!(n(&["machunti"]), ["ma", "chun", "ti"]);
        assert_eq!(n(&["m", "chun", "tian"]), ["m", "chun", "tian"]);
        assert_eq!(n(&["ma", "ct"]), ["ma", "c", "t"]);
        assert_eq!(n(&["ma", "cti"]), ["ma", "c", "ti"]);
        assert_eq!(n(&["ma", "ctd"]), ["ma", "c", "t", "d"]);
        // 纯首字母串不拆（首字母辅库负责）
        assert_eq!(n(&["qw"]), ["qw"]);
        assert_eq!(n(&["mct"]), ["mct"]);
    }

    /// 冷查询口径：新进程 open_reader + 首次查询的真实成本。
    ///
    /// 用户口径是「查询要快」，而首次查询（服务刚启动/刚 promote 完）实测曾达 11 s，
    /// 之后同一条查询 200 ms。这份差额到底花在开库、段映射还是倒排首次解码，
    /// 必须分别计时才能对症——所以这里逐段打点，不猜。
    ///
    /// `FINDX_P2_REAL_CONTENT=D:\FindX\content cargo test -p findx2-content --release
    ///  --lib bench_cold_query_real_store -- --ignored --exact --nocapture`
    #[test]
    #[ignore]
    fn bench_cold_query_real_store() {
        let Ok(dir) = std::env::var("FINDX_P2_REAL_CONTENT") else {
            println!("跳过：未设 FINDX_P2_REAL_CONTENT");
            return;
        };
        let t_open = std::time::Instant::now();
        let idx = LightContentIndex::open_reader(Path::new(&dir)).unwrap();
        let open_ms = t_open.elapsed().as_secs_f64() * 1e3;
        let segs = { idx.state.read().segments.len() };
        println!("open_reader {open_ms:.1} ms · {segs} 段");

        for q in ["系统", "报告", "合同", "企业所得税"] {
            let t1 = std::time::Instant::now();
            let hits = idx.search_ids(q, 50).unwrap();
            let first_ms = t1.elapsed().as_secs_f64() * 1e3;
            let t2 = std::time::Instant::now();
            let hits2 = idx.search_ids(q, 50).unwrap();
            let second_ms = t2.elapsed().as_secs_f64() * 1e3;
            assert_eq!(hits.len(), hits2.len(), "同一查询两次结果必须一致");
            println!(
                "{q}: 首次 {first_ms:.1} ms · 二次 {second_ms:.1} ms · 返回 {} 条",
                hits.len()
            );
        }

        // 诊断：候选集规模。慢路径的成本 ≈ 候选篇数 × (取 key + 查归属 + 解压校验)，
        // 要把查询压到毫秒级，先要知道候选到底有多少、总字节多大。
        for q in ["有限公司", "企业所得税", "合同"] {
            let words = vec![q.to_string()];
            let st = idx.state.read();
            let (mut total, mut bytes, mut dup) = (0usize, 0u64, 0usize);
            let mut prints = std::collections::HashSet::new();
            for seg in &st.segments {
                let docs = idx
                    .candidate_docs_in_segment(seg, &words, MatchMode::All, 200_000)
                    .unwrap();
                total += docs.len();
                for d in &docs {
                    if let Ok(pid) = seg.index.doc_print_id(*d) {
                        prints.insert((seg.def.id, pid));
                    }
                    if let Ok(r) = seg.meta.record(*d) {
                        bytes += r.size;
                    }
                    dup += 1;
                }
            }
            println!(
                "[候选] {q}: {total} 篇 · 去重后正文 {} 份 · 正文合计 {:.1} MB",
                prints.len(),
                bytes as f64 / 1048576.0
            );
        }

        // 诊断 2：真正解压出来多少字节、要多久。record.size 是原始文件大小，不等于正文
        // 大小；判断「块级剪枝」到底能省多少，必须看真实解压量。
        for q in ["有限公司", "企业所得税"] {
            let words = vec![q.to_string()];
            let st = idx.state.read();
            let mut prints: Vec<(usize, u32)> = Vec::new();
            for (si, seg) in st.segments.iter().enumerate() {
                let docs = idx
                    .candidate_docs_in_segment(seg, &words, MatchMode::All, 200_000)
                    .unwrap();
                for d in &docs {
                    if let Ok(pid) = seg.index.doc_print_id(*d) {
                        prints.push((si, pid));
                    }
                }
            }
            prints.sort_unstable();
            prints.dedup();
            let t = std::time::Instant::now();
            let mut text_bytes = 0usize;
            let mut max_one = 0usize;
            for (si, pid) in &prints {
                if let Ok(text) = st.segments[*si].index.text_for_print(*pid) {
                    text_bytes += text.len();
                    max_one = max_one.max(text.len());
                }
            }
            println!(
                "[解压] {q}: {} 份正文 · 解压字数合计 {:.1} MB · 最大单篇 {:.1} MB · 纯解压 {:.0} ms",
                prints.len(),
                text_bytes as f64 / 1048576.0,
                max_one as f64 / 1048576.0,
                t.elapsed().as_secs_f64() * 1e3
            );
        }

        // 非精确 gram 词的真实命中量级：用来核对「篇数预算」到底有没有卡住召回。
        for (q, lim, md) in [
            ("有限公司", 60000usize, MatchMode::All),
            ("有限公司", 60000, MatchMode::Exact),
            ("企业所得税", 60000, MatchMode::All),
            ("企业所得税", 60000, MatchMode::Exact),
        ] {
            let t = std::time::Instant::now();
            let hits = idx.search_ids_mode(q, lim, md).unwrap();
            println!(
                "{q} limit={lim} mode={md:?}: 命中 {} 篇 · {:.0} ms",
                hits.len(),
                t.elapsed().as_secs_f64() * 1e3
            );
        }

        // 拆解「非精确 gram 词」（如 6 字短语）的成本构成：候选是多少、解码了多少。
        let words = vec!["企业所得税".to_string()];
        let st = idx.state.read();
        for seg in st.segments.iter().rev() {
            let seg_docs = seg.index.doc_count();
            if seg_docs == 0 {
                continue;
            }
            let t = std::time::Instant::now();
            let cands = idx
                .candidate_docs_in_segment(seg, &words, MatchMode::Any, seg_docs as usize)
                .unwrap();
            let ms = t.elapsed().as_secs_f64() * 1e3;
            if !cands.is_empty() {
                println!(
                    "段 {} · docs {} · 候选 {} · 取候选 {ms:.1} ms",
                    seg.def.id,
                    seg_docs,
                    cands.len()
                );
            }
        }
    }

    /// 多字词（走非精确 gram 路径）不许被「解压篇数上限」悄悄截断成漏查。
    ///
    /// 旧口径每轮最多解 2048 篇正文做校验，而 4 字词的真实命中常有几千上万篇；
    /// 候选又都是几百字节的小文档（32MB 字节预算本可解 3 万篇），于是命中排在
    /// 后面的段直接被丢掉，用户看到的是「搜不全」。这里造 2600 篇小文档把它钉死。
    #[test]
    fn multi_char_word_is_not_truncated_by_decode_count_budget() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        std::fs::create_dir_all(&src).unwrap();
        // 4 个汉字 = 非精确 gram 词（走解压校验路径）；每篇都含这个词。
        let word = "有限公司";
        let n = 2_600u64;
        let item = |frn: u64, path: &std::path::Path| crate::build::PlanItem {
            frn,
            dir_frn: 1,
            volume_key: "c".into(),
            path: path.to_string_lossy().into_owned(),
            mtime: 1,
            // size 只用于估算解压成本：给小值，保证字节预算不是瓶颈，专测篇数预算。
            size: 64,
            attrs: 0,
            tags: Vec::new(),
        };
        let mut items = Vec::new();
        for i in 0..n {
            let p = src.join(format!("c{i}.txt"));
            std::fs::write(&p, format!("{word} 第 {i} 号 正文很短\n")).unwrap();
            items.push(item(i + 1, &p));
        }
        let cdir = dir.path().join("live.content");
        let mut st = crate::build::BuildStats::default();
        {
            let mut b = crate::build::ContentBuilder::open(&cdir, true, &mut st).unwrap();
            b.run(&items, &mut st, Some(4), |_| true).unwrap();
            b.finish(false, &mut st).unwrap();
        }
        let idx = LightContentIndex::open_reader(&cdir).unwrap();
        let hits = idx.search_ids(word, n as usize + 100).unwrap();
        assert_eq!(
            hits.len() as u64,
            n,
            "命中 {n} 篇时必须全部返回；被篇数预算截断就是漏查"
        );
    }

    /// 手动基准：真实库上「复用搬正文」两条读路径的单篇成本对比。
    ///
    /// 索引路径 = `doc_for_key`（全局 key 索引一次二分 + 直接解压）；
    /// 扫描路径 = `lookup_doc`（倒着逐段二分 + TextCache 全局互斥）。
    /// `FINDX_P2_REAL_CONTENT=D:\FindX\content`，可选 `FINDX_P2_KEY_SAMPLE=20000`。
    #[test]
    #[ignore]
    fn bench_doc_for_key_real_store() {
        let Ok(dir) = std::env::var("FINDX_P2_REAL_CONTENT") else {
            println!("跳过：未设 FINDX_P2_REAL_CONTENT");
            return;
        };
        let want: usize = std::env::var("FINDX_P2_KEY_SAMPLE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20_000);
        let main = LightContentIndex::open_reader(Path::new(&dir)).unwrap();

        // 按段等距采样 key，保证多段都覆盖到（生产库 16 段）。
        let mut keys: Vec<u64> = Vec::new();
        let mut nsegs = 0usize;
        {
            let st = main.state.read();
            nsegs = st.segments.len();
            let per = (want / nsegs.max(1)).max(1);
            for seg in &st.segments {
                let total = seg.meta.doc_count as u64;
                if total == 0 {
                    continue;
                }
                let stride = ((total as usize) / per).max(1) as u64;
                let mut pos = 0u64;
                while pos < total && keys.len() < want {
                    if let Ok(k) = seg.meta.key_at_sorted(pos) {
                        keys.push(k);
                    }
                    pos += stride;
                }
            }
        }
        // 预热：让两条路径都跑在同样热的页缓存上（否则先跑的那条吃全冷亏）。
        for k in keys.iter().take(500) {
            let _ = main.lookup_doc(*k);
        }

        let mut hit_s = 0u64;
        let mut chars = 0usize;
        let t = Instant::now();
        for k in &keys {
            if let Some((_, tx)) = main.lookup_doc(*k) {
                hit_s += 1;
                chars += tx.chars().count();
            }
        }
        let scan_ms = t.elapsed().as_millis();

        let t = Instant::now();
        {
            let st = main.state.read();
            let _ = st.key_index.get_or_init(|| KeyIndex::build(&st));
        }
        let build_ms = t.elapsed().as_millis();
        let idx_entries = main
            .state
            .read()
            .key_index
            .get()
            .map(|i| i.ents.len())
            .unwrap_or(0);

        let mut hit_i = 0u64;
        let t = Instant::now();
        for k in &keys {
            if let Some((_, tx)) = main.doc_for_key(*k) {
                hit_i += 1;
            }
        }
        let idx_ms = t.elapsed().as_millis();

        let per_scan = scan_ms as f64 * 1000.0 / keys.len().max(1) as f64;
        let per_idx = idx_ms as f64 * 1000.0 / keys.len().max(1) as f64;
        println!(
            "REAL_DOCKEY segs={nsegs} sampled={} hits_scan={hit_s} hits_idx={hit_i} chars={chars} \
             index_entries={idx_entries} build_ms={build_ms} scan_ms={scan_ms} indexed_ms={idx_ms} \
             per_doc_us={per_scan:.2}->{per_idx:.2} speedup={:.2}x",
            keys.len(),
            scan_ms as f64 / idx_ms.max(1) as f64
        );
        assert_eq!(hit_s, hit_i, "两条路径命中数必须一致");
    }

    /// 手动基准：真实库副本上做一次子集合并，量「取正文 + 重写段」的吞吐。
    ///
    /// `FINDX_P2_REAL_STORE=D:\build\p2-real-store`（生产库的**可写副本**，跑完删掉），
    /// 可选 `FINDX_P2_MERGE_SEGMENTS=6`（挑最小的几个段合并）。
    #[test]
    #[ignore]
    fn bench_merge_subset_real_store() {
        let Ok(dir) = std::env::var("FINDX_P2_REAL_STORE") else {
            println!("跳过：未设 FINDX_P2_REAL_STORE");
            return;
        };
        let want: usize = std::env::var("FINDX_P2_MERGE_SEGMENTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(6);
        let idx = open_or_create(Path::new(&dir)).unwrap();
        let crate::ContentIndex::Light(light) = &idx else {
            panic!("期望轻量引擎")
        };
        light.reload().unwrap();
        let (picked, docs, all_docs, segs) = {
            let st = light.state.read();
            let mut v: Vec<(u64, u64)> =
                st.segments.iter().map(|s| (s.def.id, s.def.docs)).collect();
            v.sort_unstable_by_key(|(_, d)| *d);
            let picked: Vec<u64> = v.iter().take(want).map(|(id, _)| *id).collect();
            let docs: u64 = v.iter().take(want).map(|(_, d)| *d).sum();
            (picked, docs, st.manifest.live_docs, st.segments.len())
        };
        let t = Instant::now();
        light.merge_segments(Some(&picked)).unwrap();
        let ms = t.elapsed().as_millis();
        let per_doc = ms as f64 * 1000.0 / docs.max(1) as f64;
        println!(
            "REAL_MERGE segs_before={segs} merged_segments={want} docs={docs} live_docs={all_docs} \
             wall_ms={ms} docs_per_s={:.0} per_doc_us={per_doc:.1}",
            docs as f64 * 1000.0 / ms.max(1) as f64
        );
    }

    /// 手动基准：只跑「重建拼音辅库」本身（不先做采样扫描），用于真实库 A/B。
    ///
    /// `FINDX_P2_REAL_CONTENT=D:\FindX\content`（只读主库），`FINDX_P2_AUX_OUT` 输出目录；
    /// 设 `FINDX_P2_AUX_AB=1` 会在同一次运行里先跑旧的串行读实现，再做等价性核对后
    /// 跑并行批读取实现，给出同机同语料端到端对比。
    #[test]
    #[ignore]
    fn bench_pinyin_aux_rebuild_only_real_store() {
        let Ok(dir) = std::env::var("FINDX_P2_REAL_CONTENT") else {
            println!("跳过：未设 FINDX_P2_REAL_CONTENT");
            return;
        };
        let out =
            std::env::var("FINDX_P2_AUX_OUT").unwrap_or_else(|_| "D:\\build\\p2-aux-bench".into());
        let out = Path::new(&out);
        let ini_dir = out.join("aux-ini");
        let full_dir = out.join("aux-full");
        let ab = std::env::var("FINDX_P2_AUX_AB").ok().as_deref() == Some("1");
        let remove_aux = |ini: &Path, full: &Path| {
            let _ = fs::remove_dir_all(ini);
            let _ = fs::remove_dir_all(full);
        };
        if ab {
            remove_aux(&ini_dir, &full_dir);
            let main = LightContentIndex::open_reader(Path::new(&dir)).unwrap();
            let aux_ini = open_or_create(&ini_dir).unwrap();
            let aux_full = open_or_create(&full_dir).unwrap();
            let mut st = crate::pinyin_aux::AuxStats::default();
            let mut buf: Vec<(DocMetaRecord, String)> = Vec::with_capacity(PINYIN_AUX_CHUNK);
            let t = Instant::now();
            main.for_each_active_doc(|record, text| {
                buf.push((record.clone(), text.to_string()));
                if buf.len() >= PINYIN_AUX_CHUNK {
                    flush_pinyin_chunk(&buf, &aux_ini, &aux_full, &mut st)?;
                    buf.clear();
                }
                Ok(())
            })
            .unwrap();
            flush_pinyin_chunk(&buf, &aux_ini, &aux_full, &mut st).unwrap();
            aux_ini.commit().unwrap();
            aux_full.commit().unwrap();
            let _ = aux_ini.optimize();
            let _ = aux_full.optimize();
            aux_ini.commit().unwrap();
            aux_full.commit().unwrap();
            println!(
                "PINYIN_AUX_AB serial: {} ms docs={} ini={} full={}",
                t.elapsed().as_millis(),
                st.docs,
                st.docs_ini,
                st.docs_full
            );
            remove_aux(&ini_dir, &full_dir);
        }
        let t = Instant::now();
        let mut last = 0u64;
        let st = build_pinyin_aux_from_light_main(
            Path::new(&dir),
            &ini_dir,
            &full_dir,
            true,
            &mut |scanned, _| {
                if scanned / 200_000 != last / 200_000 {
                    last = scanned;
                    println!("  … 已扫 {scanned} 篇");
                }
                true
            },
        )
        .unwrap();
        println!(
            "PINYIN_AUX_AB batched: {} ms docs={} ini={} full={}",
            t.elapsed().as_millis(),
            st.docs,
            st.docs_ini,
            st.docs_full
        );
        remove_aux(&ini_dir, &full_dir);
    }

    /// 手动基准：真实生产库上的拼音辅库成本拆解（只读主库，辅库写临时目录）。
    ///
    /// `FINDX_P2_REAL_CONTENT=D:\FindX\content`（轻量主库目录），可选
    /// `FINDX_P2_AUX_SAMPLE=50`（每 N 篇采样一篇）、`FINDX_P2_AUX_FULL=1`
    /// （额外跑一遍完整辅库重建，量端到端墙钟，写到 `FINDX_P2_AUX_OUT` 或临时目录）。
    #[test]
    #[ignore]
    fn bench_pinyin_aux_build_real_store() {
        let Ok(dir) = std::env::var("FINDX_P2_REAL_CONTENT") else {
            println!("跳过：未设 FINDX_P2_REAL_CONTENT");
            return;
        };
        let every: u64 = std::env::var("FINDX_P2_AUX_SAMPLE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(50);
        let main = LightContentIndex::open_reader(Path::new(&dir)).unwrap();
        let tmp = tempdir().unwrap();
        let aux_ini = open_or_create(&tmp.path().join("aux-ini")).unwrap();
        let aux_full = open_or_create(&tmp.path().join("aux-full")).unwrap();

        let (mut docs, mut sampled, mut chars, mut cjk, mut sampled_cjk) =
            (0u64, 0u64, 0u64, 0u64, 0u64);
        let (mut ref_us, mut fast_us, mut index_us) = (0u128, 0u128, 0u128);
        let t_all = Instant::now();
        main.for_each_active_doc(|record, text| {
            docs += 1;
            chars += text.chars().count() as u64;
            cjk += text
                .chars()
                .filter(|c| crate::pinyin_aux::is_cjk(*c))
                .count() as u64;
            if docs % every != 0 {
                return Ok(());
            }
            sampled += 1;
            sampled_cjk += text
                .chars()
                .filter(|c| crate::pinyin_aux::is_cjk(*c))
                .count() as u64;
            let t0 = Instant::now();
            let (ri, rf) = crate::pinyin_aux::pinyin_texts_reference(text);
            ref_us += t0.elapsed().as_micros();
            let t1 = Instant::now();
            let (fi, ff) = crate::pinyin_aux::pinyin_texts(text);
            fast_us += t1.elapsed().as_micros();
            // 顺带用真实语料验证：快路径输出必须与改造前逐字节相同。
            assert_eq!(ri, fi, "{} 的 initials 与旧实现不一致", record.path);
            assert_eq!(rf, ff, "{} 的全拼与旧实现不一致", record.path);
            let t2 = Instant::now();
            let meta = record.to_doc_meta();
            if !fi.is_empty() {
                aux_ini.index_doc(&meta, &fi).unwrap();
            }
            if !ff.is_empty() {
                aux_full.index_doc(&meta, &ff).unwrap();
            }
            index_us += t2.elapsed().as_micros();
            Ok(())
        })
        .unwrap();
        let scan_ms = t_all.elapsed().as_millis();
        let per = |us: u128| us as f64 / sampled.max(1) as f64;
        println!("\n===== 拼音辅库成本拆解（真实生产库，只读）=====");
        println!(
            "扫描 {docs} 篇 / {scan_ms} ms；正文 {} 字符（CJK {cjk}）；采样 1/{every} 共 {sampled} 篇",
            chars
        );
        println!(
            "采样 CJK {} 字符 → {:.1} 字/篇",
            sampled_cjk,
            sampled_cjk as f64 / sampled.max(1) as f64
        );
        println!(
            "旧 pinyin_texts（两趟+每字 to_string）：{:.1} µs/篇",
            per(ref_us)
        );
        println!(
            "新 pinyin_texts（单趟+查表，单线程）：{:.1} µs/篇",
            per(fast_us)
        );
        println!(
            "提速 {:.2}×；折算单线程全量：旧 {:.1}s / 新 {:.1}s",
            per(ref_us) / per(fast_us).max(0.001),
            per(ref_us) * docs as f64 / 1e6,
            per(fast_us) * docs as f64 / 1e6
        );
        println!(
            "写辅库 index_doc 单线程：{:.1} µs/篇（折算全量 {:.1}s）",
            per(index_us),
            per(index_us) * docs as f64 / 1e6
        );

        if std::env::var("FINDX_P2_AUX_FULL").ok().as_deref() == Some("1") {
            let out = std::env::var("FINDX_P2_AUX_OUT")
                .unwrap_or_else(|_| "D:\\build\\p2-aux-bench".into());
            let ini_dir = Path::new(&out).join("aux-ini");
            let full_dir = Path::new(&out).join("aux-full");
            // FINDX_P2_AUX_LEGACY=1：同一次运行里再跑一遍「改造前」的串行实现，
            // 做同机同语料 A/B（复刻旧 `build_pinyin_aux_from_light_main`）。
            let legacy = std::env::var("FINDX_P2_AUX_LEGACY").ok().as_deref() == Some("1");
            let t = Instant::now();
            let mut last = 0u64;
            let st = build_pinyin_aux_from_light_main(
                Path::new(&dir),
                &ini_dir,
                &full_dir,
                true,
                &mut |scanned, aux| {
                    if scanned / 200_000 != last / 200_000 {
                        last = scanned;
                        println!("  … 已扫 {scanned} 篇 / 辅库 {aux} 篇");
                    }
                    true
                },
            )
            .unwrap();
            let ms = t.elapsed().as_millis();
            println!(
                "端到端辅库重建：{ms} ms（docs {} / ini {} / full {}），写入 {out}",
                st.docs, st.docs_ini, st.docs_full
            );
            let size: u64 = walkdir_size(Path::new(&out));
            println!("辅库体积 {:.1} MB", size as f64 / 1_048_576.0);

            if legacy {
                let ldir = Path::new(&out).join("legacy");
                let _ = fs::remove_dir_all(&ldir);
                let l_ini = open_or_create(&ldir.join("ini")).unwrap();
                let l_full = open_or_create(&ldir.join("full")).unwrap();
                let mut ldocs = 0u64;
                let tl = Instant::now();
                main.for_each_active_doc(|record, text| {
                    let (ini_text, full_text) = crate::pinyin_aux::pinyin_texts_reference(text);
                    let m = record.to_doc_meta();
                    if !ini_text.is_empty() {
                        l_ini.index_doc(&m, &ini_text)?;
                    }
                    if !full_text.is_empty() {
                        l_full.index_doc(&m, &full_text)?;
                    }
                    if !ini_text.is_empty() || !full_text.is_empty() {
                        ldocs += 1;
                    }
                    Ok(())
                })
                .unwrap();
                l_ini.commit().unwrap();
                l_full.commit().unwrap();
                let _ = l_ini.optimize();
                let _ = l_full.optimize();
                l_ini.commit().unwrap();
                l_full.commit().unwrap();
                let lms = tl.elapsed().as_millis();
                println!("旧实现（串行 + 两趟 to_string）端到端：{lms} ms（docs {ldocs}）");
                println!(
                    "本次优化 A/B：{:.2}× （{lms} ms → {ms} ms）",
                    lms as f64 / ms.max(1) as f64
                );
                let _ = fs::remove_dir_all(&ldir);
            }
        }
    }

    /// 全局 key 索引必须与「倒着逐段二分」完全同义。
    ///
    /// 覆盖三种最容易错的形态：同 key 跨段 upsert（必须取最新段）、
    /// 墓碑（删掉的必须查不到）、以及不存在的 key（不能误命中邻居）。
    #[test]
    fn doc_for_key_indexed_matches_scan_lookup() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("main");
        let idx = open_or_create(&root).unwrap();
        for seg in 0..3u64 {
            for i in 0..20u64 {
                let frn = seg * 20 + i;
                idx.index_doc(&meta(frn, "v"), &format!("seg{seg} doc{frn} 系统 报告"))
                    .unwrap();
            }
            idx.commit().unwrap();
        }
        // 跨段 upsert：新段把第 1 段的 frn=5 覆盖掉。
        idx.index_doc(&meta(5, "v"), "覆盖后的正文 cover v2")
            .unwrap();
        idx.commit().unwrap();
        // 墓碑：删掉第 1 段的 frn=7。
        idx.delete_by_frn("v", 7).unwrap();
        idx.commit().unwrap();
        drop(idx);

        let reader = LightContentIndex::open_reader(&root).unwrap();
        let mut hit = 0;
        for frn in 0..60u64 {
            let key = doc_key("v", frn);
            let fast = reader.doc_for_key(key);
            let slow = reader.lookup_doc(key);
            match (&fast, &slow) {
                (None, None) => {}
                (Some((fr, ft)), Some((sr, st))) => {
                    assert_eq!(fr.frn, sr.frn, "frn={frn} 元数据 frn 不一致");
                    assert_eq!(fr.path, sr.path, "frn={frn} path 不一致");
                    assert_eq!(fr.size, sr.size);
                    assert_eq!(fr.mtime, sr.mtime);
                    assert_eq!(fr.flags, sr.flags);
                    assert_eq!(fr.tags, sr.tags);
                    assert_eq!(ft.as_str(), st.as_str(), "frn={frn} 正文不一致");
                    hit += 1;
                }
                _ => panic!("frn={frn}：索引路径与逐段路径结论不同"),
            }
        }
        assert_eq!(hit, 59, "除墓碑 frn=7 外 59 篇都应命中");
        assert!(
            reader.doc_for_key(doc_key("v", 7)).is_none(),
            "已删除的必须查不到（墓碑生效）"
        );
        assert!(
            reader.doc_for_key(doc_key("v", 9999)).is_none(),
            "不存在的 key 不能误命中"
        );
        let (_, t) = reader.doc_for_key(doc_key("v", 5)).unwrap();
        assert_eq!(
            t.as_str(),
            "覆盖后的正文 cover v2",
            "跨段 upsert 必须拿最新版本"
        );
        assert!(
            reader.state.read().key_index.get().is_some(),
            "doc_for_key 必须真的走了全局索引，而不是又退回逐段查"
        );
    }

    /// 拼音辅库用的批读取必须与串行 `for_each_active_doc` 完全同集合同正文：
    /// 跨段 upsert 取最新段、墓碑隐藏、跨批边界（7 篇/批）不重不漏。
    #[test]
    fn batched_active_docs_match_serial_with_upserts_and_tombstones() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("main");
        let idx = open_or_create(&root).unwrap();
        for seg in 0..3u64 {
            for i in 0..20u64 {
                let frn = seg * 20 + i;
                idx.index_doc(
                    &meta(frn, "v"),
                    &format!("seg{seg} doc{frn} 空调 系统 报告"),
                )
                .unwrap();
            }
            idx.commit().unwrap();
        }
        idx.index_doc(&meta(5, "v"), "覆盖后的正文 cover v2 绿证")
            .unwrap();
        idx.commit().unwrap();
        idx.delete_by_frn("v", 7).unwrap();
        idx.commit().unwrap();
        drop(idx);
        let reader = LightContentIndex::open_reader(&root).unwrap();

        let mut serial: Vec<(u64, String, String)> = Vec::new();
        reader
            .for_each_active_doc(|rec, text| {
                serial.push((
                    doc_key(&rec.volume_id, rec.frn),
                    rec.path.clone(),
                    text.to_string(),
                ));
                Ok(())
            })
            .unwrap();
        let mut batched: Vec<(u64, String, String)> = Vec::new();
        let n = reader
            .for_each_active_doc_batched(7, |batch| {
                for (rec, text) in batch {
                    batched.push((
                        doc_key(&rec.volume_id, rec.frn),
                        rec.path.clone(),
                        text.clone(),
                    ));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(n, 59, "60 篇 upsert + 1 墓碑应剩 59 篇");
        assert_eq!(serial.len(), 59);
        serial.sort();
        batched.sort();
        assert_eq!(batched, serial, "批读取与串行遍历必须逐篇逐字一致");
        let hit5 = batched
            .iter()
            .find(|(k, _, _)| *k == doc_key("v", 5))
            .unwrap();
        assert!(hit5.2.contains("覆盖后的正文"), "upsert 必须取最新段正文");
        assert!(
            batched.iter().all(|(k, _, _)| *k != doc_key("v", 7)),
            "墓碑文档不能出现"
        );
    }

    /// 辅库重建被取消/失败时，**旧辅库必须原样可用**，且不留临时目录。
    ///
    /// 这条是真线上踩出来的：主库 118 万篇建完后辅库被 cancel 打断，旧实现开头就删
    /// 了正式目录，结果拼音辅库只剩 6 篇（拼音检索直接废掉，主库看不出来）。
    #[test]
    fn pinyin_aux_rebuild_cancel_keeps_previous_aux() {
        let dir = tempdir().unwrap();
        let main_dir = dir.path().join("main");
        let idx = open_or_create(&main_dir).unwrap();
        for i in 0..40u64 {
            idx.index_doc(&meta(i, "v"), &format!("第{i}篇 空调维修记录 绿证 马春天"))
                .unwrap();
        }
        idx.commit().unwrap();
        let ini = dir.path().join("aux-ini");
        let full = dir.path().join("aux-full");
        let st = build_pinyin_aux_from_light_main(&main_dir, &ini, &full, true, &mut |_, _| true)
            .unwrap();
        assert!(st.docs > 0, "首次建辅库必须有内容");
        let before = LightContentIndex::open_reader(&ini).unwrap().num_docs();
        assert!(before > 0);

        // 重建但立刻取消：旧辅库必须还在。
        let err = build_pinyin_aux_from_light_main(&main_dir, &ini, &full, true, &mut |_, _| false)
            .unwrap_err();
        assert!(matches!(err, Error::Cancelled), "取消要如实返回 Cancelled");
        let after = LightContentIndex::open_reader(&ini).unwrap().num_docs();
        assert_eq!(after, before, "取消不能把旧辅库清掉");
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".building-"))
            .collect();
        assert!(leftovers.is_empty(), "取消后不能留临时目录：{leftovers:?}");

        // 正常重建仍然能原子换上去。
        let st2 = build_pinyin_aux_from_light_main(&main_dir, &ini, &full, true, &mut |_, _| true)
            .unwrap();
        assert_eq!(st2.docs, st.docs);
        assert_eq!(
            LightContentIndex::open_reader(&ini).unwrap().num_docs(),
            before,
            "重建后的辅库文档数必须与首次一致"
        );
    }

    /// 顶层入口 `build_aux_from_index` 走轻量主库时也必须遵守「先建临时目录、原子替换」：
    /// 以前入口在分派到轻量实现之前就把正式辅库删了，下面的原子替换形同虚设——
    /// 重建一开始线上拼音搜索就降级，中途取消/失败则辅库只剩个位数篇。
    #[test]
    fn pinyin_aux_entrypoint_rebuild_cancel_keeps_previous_aux() {
        let dir = tempdir().unwrap();
        let index_bin = dir.path().join("index.bin");
        let main_dir = crate::content_dir_for(&index_bin);
        let idx = open_or_create(&main_dir).unwrap();
        for i in 0..40u64 {
            idx.index_doc(&meta(i, "v"), &format!("第{i}篇 空调维修记录 绿证 马春天"))
                .unwrap();
        }
        idx.commit().unwrap();
        drop(idx);

        let st = crate::pinyin_aux::build_aux_from_index(&index_bin, true, |_, _| true).unwrap();
        assert!(st.docs > 0, "首次建辅库必须有内容");
        let ini_dir =
            crate::pinyin_aux::aux_dir_for(&index_bin, crate::pinyin_aux::AUX_INITIALS_SUFFIX);
        let before = LightContentIndex::open_reader(&ini_dir).unwrap().num_docs();
        assert!(before > 0, "首次辅库应可读且非空");

        // 通过顶层入口重建并立刻取消：旧辅库必须原样可用。
        let err =
            crate::pinyin_aux::build_aux_from_index(&index_bin, true, |_, _| false).unwrap_err();
        assert!(matches!(err, Error::Cancelled), "取消要如实返回 Cancelled");
        let after = LightContentIndex::open_reader(&ini_dir).unwrap().num_docs();
        assert_eq!(after, before, "取消不能把线上旧辅库清掉或留成空库");

        // 正常重建仍应原子替换成功。
        let st2 = crate::pinyin_aux::build_aux_from_index(&index_bin, true, |_, _| true).unwrap();
        assert_eq!(st2.docs, st.docs);
        assert_eq!(
            LightContentIndex::open_reader(&ini_dir).unwrap().num_docs(),
            before
        );
    }

    /// 并行分块重建的辅库必须与「逐篇串行 + 旧算法」的辅库**逐篇逐字节相同**：
    /// 分块、并行、查表快路径都不许改变落库内容（拼音查询漏一个字就是漏查）。
    #[test]
    fn pinyin_aux_parallel_chunked_matches_serial_reference() {
        let dir = tempdir().unwrap();
        let main_dir = dir.path().join("main");
        let idx = open_or_create(&main_dir).unwrap();
        // 跨过 PINYIN_AUX_CHUNK（1024）两次以上，确保分块边界被覆盖。
        let n = PINYIN_AUX_CHUNK * 2 + 37;
        for i in 0..n {
            let text = format!("第{i}号 空调维修记录 绿证 马春天 女装 lvzheng");
            idx.index_doc(&meta(i as u64, "v"), &text).unwrap();
        }
        // 再来一批没有 CJK 的文档：辅库里必须一篇都不出现（旧行为）。
        for i in n..n + 50 {
            idx.index_doc(&meta(i as u64, "v"), &format!("ascii only {i}"))
                .unwrap();
        }
        idx.commit().unwrap();

        let fast_dir = dir.path().join("fast");
        let st_fast = build_pinyin_aux_from_light_main(
            &main_dir,
            &fast_dir.join("ini"),
            &fast_dir.join("full"),
            true,
            &mut |_, _| true,
        )
        .unwrap();

        // 参照实现：单线程 + 改造前的 pinyin_texts。
        let ref_dir = dir.path().join("ref");
        let ref_ini = open_or_create(&ref_dir.join("ini")).unwrap();
        let ref_full = open_or_create(&ref_dir.join("full")).unwrap();
        let mut st_ref = crate::pinyin_aux::AuxStats::default();
        let main = LightContentIndex::open_reader(&main_dir).unwrap();
        main.for_each_active_doc(|record, text| {
            let (ini_text, full_text) = crate::pinyin_aux::pinyin_texts_reference(text);
            let m = record.to_doc_meta();
            if !ini_text.is_empty() {
                ref_ini.index_doc(&m, &ini_text)?;
                st_ref.docs_ini += 1;
            }
            if !full_text.is_empty() {
                ref_full.index_doc(&m, &full_text)?;
                st_ref.docs_full += 1;
            }
            if !ini_text.is_empty() || !full_text.is_empty() {
                st_ref.docs += 1;
            }
            Ok(())
        })
        .unwrap();
        ref_ini.commit().unwrap();
        ref_full.commit().unwrap();

        assert_eq!(st_fast.docs, st_ref.docs, "辅库命中文档数必须一致");
        assert_eq!(st_fast.docs_ini, st_ref.docs_ini, "initials 文档数必须一致");
        assert_eq!(st_fast.docs_full, st_ref.docs_full, "全拼文档数必须一致");

        let dump = |d: &Path| -> Vec<(u64, String)> {
            let r = LightContentIndex::open_reader(d).unwrap();
            let mut v = Vec::new();
            r.for_each_active_doc(|record, text| {
                v.push((record.frn, text.to_string()));
                Ok(())
            })
            .unwrap();
            v.sort();
            v
        };
        let fast_ini = dump(&fast_dir.join("ini"));
        let ref_ini_docs = dump(&ref_dir.join("ini"));
        assert_eq!(fast_ini, ref_ini_docs, "initials 辅库内容必须逐篇相同");
        assert_eq!(
            dump(&fast_dir.join("full")),
            dump(&ref_dir.join("full")),
            "全拼辅库内容必须逐篇相同"
        );
        assert_eq!(fast_ini.len() as u64, st_fast.docs_ini);
        // 抽样确认拼音查询在两侧命中的文档集合一致。
        let fast = LightContentIndex::open_reader(&fast_dir.join("full")).unwrap();
        let reff = LightContentIndex::open_reader(&ref_dir.join("full")).unwrap();
        for q in ["lv zheng", "ma chun tian", "nv zhuang", "kong tiao"] {
            let mut a: Vec<u64> = fast
                .search_ids(q, 100)
                .unwrap()
                .iter()
                .map(|(_, f, _)| *f)
                .collect();
            let mut b: Vec<u64> = reff
                .search_ids(q, 100)
                .unwrap()
                .iter()
                .map(|(_, f, _)| *f)
                .collect();
            a.sort();
            b.sort();
            assert_eq!(a, b, "拼音查询 {q:?} 两侧命中必须相同");
            assert!(!a.is_empty(), "拼音查询 {q:?} 不该为空");
        }
    }

    fn walkdir_size(dir: &Path) -> u64 {
        let mut total = 0u64;
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    total += walkdir_size(&p);
                } else if let Ok(m) = e.metadata() {
                    total += m.len();
                }
            }
        }
        total
    }

    #[test]
    fn multi_segment_commit_upsert_delete_and_reload() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        assert!(idx.is_light());
        idx.index_doc(&meta(1, "v"), "青松数赋教育平台").unwrap();
        idx.index_doc(&meta(2, "v"), "马加入春天").unwrap();
        idx.commit().unwrap();
        assert_eq!(idx.num_docs(), 2);
        assert_eq!(idx.segment_count(), 1);

        // 第二个段：upsert 1 + 新增 3。
        idx.index_doc(&meta(1, "v"), "马春天采访文稿").unwrap();
        idx.index_doc(&meta(3, "v"), "山东哈尔滨理工大学").unwrap();
        idx.commit().unwrap();
        assert_eq!(idx.num_docs(), 3);
        assert_eq!(idx.segment_count(), 2);
        let hit = idx.search_ids_mode("马春天", 10, MatchMode::All).unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].1, 1);
        assert!(idx
            .search_ids_mode("青松数赋", 10, MatchMode::All)
            .unwrap()
            .is_empty());

        // 删除 2，再删后搜不到；live_docs 同步减。
        idx.delete_by_frn("v", 2).unwrap();
        idx.commit().unwrap();
        assert_eq!(idx.num_docs(), 2);
        assert!(idx
            .search_ids_mode("马加入春天", 10, MatchMode::All)
            .unwrap()
            .is_empty());

        // 只读打开模拟 reload：看到最新 generation / 墓碑。
        let r = LightContentIndex::open_reader(dir.path()).unwrap();
        assert_eq!(r.num_docs(), 2);
        assert_eq!(r.search_ids("马春天", 10).unwrap().len(), 1);
        assert!(r
            .search_ids("山东", 10)
            .unwrap()
            .iter()
            .any(|(_, f, _)| *f == 3));
    }

    #[test]
    fn query_decode_budget_does_not_fabricate_hits() {
        // 高频 2 字词的候选量很大，正文解压预算封顶后不允许靠 grad 交集编造命中：
        // 只有正文里真的连着出现「空调」的文档才算命中。
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        for frn in 1..=300u64 {
            idx.index_doc(&meta(frn, "v"), &format!("第{frn}号 空调维修记录 空调清洗"))
                .unwrap();
        }
        for frn in 400..=599u64 {
            idx.index_doc(&meta(frn, "v"), &format!("空 第{frn}号 调 分散出现"))
                .unwrap();
        }
        idx.commit().unwrap();

        for limit in [1usize, 5, 256, 400] {
            let hits = idx.search_ids("空调", limit).unwrap();
            assert!(hits.len() <= limit, "limit={limit} got {}", hits.len());
            for (_, frn, _) in &hits {
                assert!(
                    (1..=300).contains(frn),
                    "limit={limit} false positive frn={frn}"
                );
            }
        }
        // 小 limit 必须真的拿得到命中（预算不能被瞬间耗尽导致空结果）。
        assert!(!idx.search_ids("空调", 3).unwrap().is_empty());
    }

    #[test]
    fn exact_gram_fast_path_keeps_full_recall_and_no_false_positives() {
        // 2 字 CJK 词的 postings 命中 == 正文命中，走免解压快路径时必须
        // 既能拿全（不漏查），也不能把「空」「调」分散出现的文档算命中（不误查）。
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        for frn in 1..=40u64 {
            idx.index_doc(&meta(frn, "v"), &format!("第{frn}号 空调维修记录"))
                .unwrap();
        }
        for frn in 400..=459u64 {
            idx.index_doc(&meta(frn, "v"), &format!("空 第{frn}号 调 分散出现"))
                .unwrap();
        }
        idx.commit().unwrap();

        let all = idx.search_ids("空调", 5000).unwrap();
        assert_eq!(all.len(), 40, "全量召回必须等于真命中数");
        for (_, frn, _) in &all {
            assert!((1..=40).contains(frn), "false positive frn={frn}");
        }
        assert_eq!(idx.search_ids("空调", 5).unwrap().len(), 5);
    }

    #[test]
    fn multi_word_exact_gram_fast_path_full_recall() {
        // 多词查询的每个词都能被单个 gram 精确表达时，Any/All 都必须走免解压快路径：
        // 全量召回不能被解压预算截断，也不能把「空」「调」分散出现的文档算命中。
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        for frn in 1..=50u64 {
            idx.index_doc(&meta(frn, "v"), &format!("第{frn}号 空调 维修 记录"))
                .unwrap();
        }
        // 单一词的命中量刻意压到 2900 条：超过解压预算（2048）——旧实现走「解压校验」
        // 路径时会被预算截断成漏查，走快路径则必须一条不少。
        for frn in 100..=2999u64 {
            idx.index_doc(&meta(frn, "v"), &format!("第{frn}号 空调 清洗 记录"))
                .unwrap();
        }
        for frn in 2500..=2549u64 {
            idx.index_doc(&meta(frn, "v"), &format!("第{frn}号 维修 保养 记录"))
                .unwrap();
        }
        for frn in 5000..=5029u64 {
            idx.index_doc(&meta(frn, "v"), &format!("空 第{frn}号 调 维 修 分散出现"))
                .unwrap();
        }
        idx.commit().unwrap();

        let all = idx
            .search_ids_mode("空调 维修", 5000, MatchMode::All)
            .unwrap();
        assert_eq!(all.len(), 50, "All 必须精确召回同时含两词的文档");
        for (_, frn, _) in &all {
            assert!((1..=50).contains(frn), "All false positive frn={frn}");
        }

        let any = idx
            .search_ids_mode("空调 维修", 5000, MatchMode::Any)
            .unwrap();
        assert_eq!(
            any.len(),
            2950,
            "Any 必须召回含任一词的全部文档（不得被解压预算截断）"
        );
        for (_, frn, _) in &any {
            assert!(
                (1..=50).contains(frn) || (100..=2999).contains(frn),
                "Any false positive frn={frn}"
            );
        }
        // 分页：同一查询不同 limit 的前缀必须一致（页间不丢不重）。
        for lim in [1usize, 7, 60, 150] {
            let page = idx
                .search_ids_mode("空调 维修", lim, MatchMode::Any)
                .unwrap();
            assert_eq!(page.len(), lim.min(2950), "limit={lim}");
            assert_eq!(
                page.iter().map(|x| x.1).collect::<Vec<_>>(),
                any.iter().take(lim).map(|x| x.1).collect::<Vec<_>>(),
                "limit={lim} 的前缀必须与全量结果一致"
            );
        }
    }
    #[test]
    fn filters_short_ascii_modes_and_snippets() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        let mut m1 = meta(1, "v");
        m1.meta.facts.macros = true;
        m1.tags = vec!["合同".into()];
        m1.size = 10;
        idx.index_doc(&m1, "季度报告 青松 ab").unwrap();
        idx.index_doc(&meta(2, "v"), "季度报告 青松 abc").unwrap();
        idx.index_doc(&meta(3, "v"), "我不含目标词").unwrap();
        idx.commit().unwrap();

        assert_eq!(idx.search_ids("has:macros", 10).unwrap().len(), 1);
        assert_eq!(idx.search_ids("tag:合同", 10).unwrap().len(), 1);
        assert_eq!(idx.search_ids("季度报告 -tag:合同", 10).unwrap().len(), 1);
        assert_eq!(idx.search_ids("ab", 10).unwrap().len(), 1);
        assert_eq!(idx.search_ids("abc", 10).unwrap().len(), 1);
        assert!(idx.search_ids("xy", 10).unwrap().is_empty());

        let all = idx
            .search_ids_mode("青松 季度", 10, MatchMode::All)
            .unwrap();
        assert_eq!(all.len(), 2);
        let exact = idx
            .search_ids_mode("季度报告 青松", 10, MatchMode::Exact)
            .unwrap();
        assert_eq!(exact.len(), 2);
        let exact_bad = idx
            .search_ids_mode("青松 季度", 10, MatchMode::Exact)
            .unwrap();
        assert!(exact_bad.is_empty());

        let key = doc_key("v", 1);
        let sn = idx.snippets_for_keys("青松", &[key], 10).unwrap();
        assert!(sn.get(&key).is_some_and(|h| h.contains("<b>青松</b>")));
        let win = idx.all_windows_for_key("青松", key, 10).unwrap().unwrap();
        assert_eq!(win.1, 1);
        let full = idx.full_text_for_key("青松", key, 1024).unwrap().unwrap();
        assert!(full.0.contains("青松"));
        let flags = idx.flags_for_keys(&[key], 10).unwrap();
        assert!(flags.get(&key).is_some_and(|f| f.has_macros));
    }

    #[test]
    fn light_main_pinyin_aux_and_reader_roundtrip() {
        let dir = tempdir().unwrap();
        let index_bin = dir.path().join("index.bin");
        let main = open_or_create(&crate::content_dir_for(&index_bin)).unwrap();
        assert!(main.is_light());
        main.index_doc(&meta(1, "v"), "张三是山东青松教育科技有限公司员工")
            .unwrap();
        main.index_doc(&meta(2, "v"), "马春天采访文稿").unwrap();
        main.commit().unwrap();
        assert_eq!(crate::index::doc_count_readonly(&index_bin), Some(2));

        let r = crate::index::open_reader(&crate::content_dir_for(&index_bin)).unwrap();
        assert!(r.is_light());
        assert_eq!(r.search_ids("青松", 10).unwrap().len(), 1);

        let stats = crate::pinyin_aux::build_aux_from_index(&index_bin, true, |_, _| true).unwrap();
        assert_eq!(stats.docs, 2);
        let (ini, full) = crate::pinyin_aux::open_aux(&index_bin);
        let ini = ini.expect("initials aux");
        let full = full.expect("full aux");
        assert!(ini.is_light() && full.is_light());
        assert_eq!(ini.search_pinyin("mct", 10, false).unwrap()[0].1, 2);
        assert_eq!(ini.search_pinyin("zs", 10, false).unwrap()[0].1, 1);
        assert_eq!(full.search_pinyin("machuntian", 10, true).unwrap()[0].1, 2);
        assert_eq!(full.search_pinyin("qingsong", 10, true).unwrap()[0].1, 1);
        // 半音节尾部（前缀）也能命中：ma chun t
        assert!(full
            .search_pinyin("machunt", 10, true)
            .unwrap()
            .iter()
            .any(|(_, frn, _)| *frn == 2));
    }

    #[test]
    fn build_from_plan_extract_pipeline_and_incremental_append() {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data");
        fs::create_dir_all(&data).unwrap();
        let f1 = data.join("a.txt");
        let f2 = data.join("b.txt");
        fs::write(&f1, "马春天采访文稿 青松数赋教育平台").unwrap();
        fs::write(&f2, "山东哈尔滨理工大学 季度报告").unwrap();
        let item = |frn, path: &Path| crate::build::PlanItem {
            frn,
            dir_frn: 1,
            volume_key: "v".into(),
            path: path.to_string_lossy().into_owned(),
            mtime: 1,
            size: 20,
            attrs: 0,
            tags: vec!["合同".into()],
        };
        let cdir = dir.path().join("content");
        let mut st = crate::build::BuildStats::default();
        crate::build::build_from_plan(
            &[item(1, &f1), item(2, &f2)],
            &cdir,
            true,
            &mut st,
            true,
            Some(1),
            |_| true,
        )
        .unwrap();
        assert!(crate::light_store::is_light_dir(&cdir));
        let idx = open_or_create(&cdir).unwrap();
        assert_eq!(idx.num_docs(), 2);
        assert_eq!(idx.search_ids("马春天", 10).unwrap().len(), 1);
        assert_eq!(idx.search_ids("季度报告 tag:合同", 10).unwrap().len(), 1);
        let sn = idx
            .snippets_for_keys("青松", &[crate::index::doc_key("v", 1)], 10)
            .unwrap();
        assert!(sn.values().any(|h| h.contains("<b>青松</b>")));
        drop(idx);

        // 追加一轮：只索引新文件，旧文档保留。
        let f3 = data.join("c.txt");
        fs::write(&f3, "新增文档 青松教育").unwrap();
        let mut st2 = crate::build::BuildStats::default();
        crate::build::build_from_plan(
            &[item(3, &f3)],
            &cdir,
            false,
            &mut st2,
            true,
            Some(1),
            |_| true,
        )
        .unwrap();
        let idx = open_or_create(&cdir).unwrap();
        assert_eq!(idx.num_docs(), 3);
        assert_eq!(idx.search_ids("青松", 10).unwrap().len(), 2);
    }

    #[test]
    fn build_pipeline_double_buffers_across_many_small_batches() {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data");
        fs::create_dir_all(&data).unwrap();
        let mut items = Vec::new();
        for i in 0..7u64 {
            let path = data.join(format!("batch_{i}.txt"));
            fs::write(
                &path,
                format!("双缓冲管线 第{i}篇 唯一标记 mark{i} 青松数赋"),
            )
            .unwrap();
            let size = fs::metadata(&path).unwrap().len();
            items.push(crate::build::PlanItem {
                frn: i + 1,
                dir_frn: 1,
                volume_key: "v".into(),
                path: path.to_string_lossy().into_owned(),
                mtime: 1,
                size,
                attrs: 0,
                tags: Vec::new(),
            });
        }
        let cdir = dir.path().join("content");
        let mut st = crate::build::BuildStats::default();
        let mut b = crate::build::ContentBuilder::open(&cdir, true, &mut st).unwrap();
        // Some(2) 把 7 篇切成 4 个小批，覆盖后台预取线程与当前批抽取/入库重叠的
        // 多批流水线路径（包括最后一批没有下一批请求时的线程收尾）。
        b.run(&items, &mut st, Some(2), |_| true).unwrap();
        b.finish(false, &mut st).unwrap();
        assert_eq!(st.extracted, 7);
        let idx = open_or_create(&cdir).unwrap();
        assert_eq!(idx.num_docs(), 7);
        for i in 0..7u64 {
            assert_eq!(idx.search_ids(&format!("mark{i}"), 10).unwrap().len(), 1);
        }
    }

    #[test]
    fn snapshot_persistence_and_optimize_merges_small_store() {
        let dir = tempdir().unwrap();
        {
            let idx = open_or_create(dir.path()).unwrap();
            for i in 0..20u64 {
                idx.index_doc(&meta(i, "v"), &format!("文档 {i} 共同词 青松"))
                    .unwrap();
            }
            idx.commit().unwrap();
            idx.delete_by_frn("v", 5).unwrap();
            idx.commit().unwrap();
            assert_eq!(idx.num_docs(), 19);
            assert_eq!(idx.segment_count(), 1);
        }
        let idx = open_or_create(dir.path()).unwrap();
        assert_eq!(idx.num_docs(), 19);
        idx.optimize().unwrap();
        assert_eq!(idx.num_docs(), 19);
        assert_eq!(idx.segment_count(), 1);
        assert_eq!(idx.search_ids("共同词", 50).unwrap().len(), 19);
        // GC 后重新打开仍正常。
        drop(idx);
        let idx = open_or_create(dir.path()).unwrap();
        assert_eq!(idx.search_ids("青松", 50).unwrap().len(), 19);
    }

    /// 分层合并的「只并一部分段」路径：合并后段数减少、其余段原样保留、
    /// 文档一篇不丢（真实 118 万库优化时走的正是这条，必须钉住）。
    #[test]
    fn subset_merge_keeps_other_segments_and_all_docs() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        let crate::ContentIndex::Light(light) = &idx else {
            panic!("期望轻量引擎")
        };
        for batch in 0..3u64 {
            for i in 0..4u64 {
                let frn = batch * 10 + i;
                idx.index_doc(&meta(frn, "v"), &format!("分层合并 共同词 文档 {frn}"))
                    .unwrap();
            }
            idx.commit().unwrap();
        }
        assert_eq!(idx.segment_count(), 3);
        assert_eq!(idx.num_docs(), 12);
        let picked: Vec<u64> = {
            let st = light.state.read();
            st.segments.iter().take(2).map(|s| s.def.id).collect()
        };
        light.merge_segments(Some(&picked)).unwrap();
        assert_eq!(idx.segment_count(), 2, "只合并两个段，第三个段必须原样保留");
        assert_eq!(idx.num_docs(), 12, "subset 合并不能丢文档");
        assert_eq!(idx.search_ids("共同词", 50).unwrap().len(), 12);
        // 活下去：重开也要能读到合并结果。
        drop(idx);
        let idx = open_or_create(dir.path()).unwrap();
        assert_eq!(idx.num_docs(), 12);
        assert_eq!(idx.segment_count(), 2);
        assert_eq!(idx.search_ids("共同词", 50).unwrap().len(), 12);
    }

    /// 合并（重写段）必须与合并前的逐段查表结论**逐 key 全等**：
    /// 谁赢（跨段 upsert）、谁被墓碑吃掉、谁不该被搬走，三者都得一致。
    #[test]
    fn merge_winner_selection_matches_scan_lookup() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        // 三段，每段 12 篇；第 2、3 段各有 upsert；最后删掉两篇。
        for seg in 0..3u64 {
            for i in 0..12u64 {
                let frn = seg * 12 + i;
                idx.index_doc(&meta(frn, "v"), &format!("seg{seg} 合并等价 文档{frn}"))
                    .unwrap();
            }
            idx.commit().unwrap();
        }
        idx.index_doc(&meta(3, "v"), "第三段覆盖 甲").unwrap();
        idx.index_doc(&meta(20, "v"), "第三段覆盖 乙").unwrap();
        idx.commit().unwrap();
        idx.delete_by_frn("v", 5).unwrap();
        idx.delete_by_frn("v", 21).unwrap();
        idx.commit().unwrap();
        assert!(idx.segment_count() > 1);

        let before: Vec<(u64, String, String)> = {
            let crate::ContentIndex::Light(light) = &idx else {
                panic!("期望轻量引擎")
            };
            // 先用旧语义（逐段倒查）抓一份全量快照。
            let mut snap = Vec::new();
            for frn in 0..40u64 {
                if let Some((rec, text)) = light.lookup_doc(doc_key("v", frn)) {
                    snap.push((doc_key("v", frn), rec.path, text.as_str().to_owned()));
                }
            }
            // 整库合并（走新的 winner 扫描 + 并行解压路径）。
            light.merge_segments(None).unwrap();
            light.reload().unwrap();
            snap
        };
        assert_eq!(before.len(), 34, "40 篇 - 2 篇删除 - 4 篇 upsert 覆盖 = 34");
        assert_eq!(idx.segment_count(), 1, "整库合并后应只剩一个段");

        {
            let crate::ContentIndex::Light(light) = &idx else {
                panic!("期望轻量引擎")
            };
            let after: Vec<(u64, String, String)> = before
                .iter()
                .map(|(key, _, _)| match light.lookup_doc(*key) {
                    Some((rec, text)) => (*key, rec.path, text.as_str().to_owned()),
                    None => panic!("合并后丢了 key={key}"),
                })
                .collect();
            assert_eq!(after, before, "合并前后每个 key 的元数据与正文都必须全等");
            assert!(
                light.lookup_doc(doc_key("v", 5)).is_none(),
                "删除的不能复活"
            );
            assert!(
                light.lookup_doc(doc_key("v", 21)).is_none(),
                "删除的不能复活"
            );
            let (_, t) = light.lookup_doc(doc_key("v", 3)).unwrap();
            assert_eq!(t.as_str(), "第三段覆盖 甲", "upsert 必须留最新正文");
        }

        drop(idx);
        let idx = open_or_create(dir.path()).unwrap();
        assert_eq!(idx.num_docs(), 34);
        assert_eq!(idx.search_ids("合并等价", 50).unwrap().len(), 32);
        let crate::ContentIndex::Light(light) = &idx else {
            panic!("期望轻量引擎")
        };
        let (_, t) = light.lookup_doc(doc_key("v", 20)).unwrap();
        assert_eq!(t.as_str(), "第三段覆盖 乙");
    }
    /// 段数超过收敛目标时才挑批次合并；已经收敛就返回 None（避免无意义重写）。
    #[test]
    fn pick_merge_subset_respects_target_and_batch_cap() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        let crate::ContentIndex::Light(light) = &idx else {
            panic!("期望轻量引擎")
        };
        idx.index_doc(&meta(1, "v"), "单独一段 青松").unwrap();
        idx.commit().unwrap();
        assert!(
            light
                .pick_merge_subset(
                    TIERED_MERGE_TARGET_SEGMENTS,
                    TIERED_MERGE_BATCH_DOCS,
                    TIERED_MERGE_BATCH_BYTES,
                    TIERED_MERGE_MAX_SOURCE_SEGMENTS
                )
                .unwrap()
                .is_none(),
            "单段无需合并"
        );

        for i in 0..(TIERED_MERGE_TARGET_SEGMENTS as u64 + 4) {
            idx.index_doc(&meta(100 + i, "v"), &format!("第 {i} 段 青松"))
                .unwrap();
            idx.commit().unwrap();
        }
        let picked = light
            .pick_merge_subset(
                TIERED_MERGE_TARGET_SEGMENTS,
                TIERED_MERGE_BATCH_DOCS,
                TIERED_MERGE_BATCH_BYTES,
                TIERED_MERGE_MAX_SOURCE_SEGMENTS,
            )
            .unwrap()
            .expect("段数超目标时必须给批次");
        assert!(picked.len() >= 2);
        assert!(picked.len() <= TIERED_MERGE_MAX_SOURCE_SEGMENTS);
    }

    /// 合并限批必须同时守「篇数」和「正文字节」。
    ///
    /// 只按篇数限批时，10 万篇长正文（扫描版 PDF 抽出来的几十万字符）会把这一轮要
    /// 重排的 gram-postings 全塞进内存——2026-12-29 首轮全量重建收尾实测峰值 30.4 GB
    /// （整机 31.8 GB）。这里用小库把「字节预算生效」和「字节预算极小也能收敛」都钉住。
    #[test]
    fn pick_merge_subset_respects_byte_budget() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        let crate::ContentIndex::Light(light) = &idx else {
            panic!("期望轻量引擎")
        };
        // 8 个段，每段 3 篇、正文长度一致（只有编号不同），便于算字节预算。
        for seg in 0..8u64 {
            for i in 0..3u64 {
                let frn = seg * 10 + i;
                idx.index_doc(&meta(frn, "v"), &format!("预算 文档 {frn} 同一段正文"))
                    .unwrap();
            }
            idx.commit().unwrap();
        }
        let seg_bytes: Vec<u64> = {
            let st = light.state.read();
            st.segments
                .iter()
                .map(|s| s.def.bytes)
                .filter(|b| *b > 0)
                .collect()
        };
        assert_eq!(seg_bytes.len(), 8, "应有 8 个非空段");
        let max_seg = *seg_bytes.iter().max().unwrap();
        let total: u64 = seg_bytes.iter().sum();
        // 预算 = 总正文的一半：只装得下约 4 段。
        let budget = total / 2;
        let picked = light
            .pick_merge_subset(2, 1_000_000, budget, 32)
            .unwrap()
            .expect("段数超目标时必须给批次");
        assert!(picked.len() >= 2, "至少带两个段，否则永远收敛不了");
        assert!(picked.len() < 8, "字节预算必须真的卡住批次，不许一次挑满");
        let picked_bytes: u64 = {
            let st = light.state.read();
            st.segments
                .iter()
                .filter(|s| picked.contains(&s.def.id))
                .map(|s| s.def.bytes)
                .sum()
        };
        assert!(
            picked_bytes <= budget + max_seg,
            "挑出来的正文合计 {picked_bytes} 超了预算 {budget}（最多允许「至少两个」带来的一个段超限）"
        );
        // 字节预算 = 0 表示不限字节：只剩篇数/段数上限约束。
        let unlimited = light
            .pick_merge_subset(2, 1_000_000, 0, 32)
            .unwrap()
            .expect("段数超目标时必须给批次");
        assert_eq!(unlimited.len(), 8, "不限字节时 8 段应一次全挑进来");
    }

    /// 字节预算极小（比任何一段都小）时也必须收敛：允许每轮只带两段的小幅超限。
    #[test]
    fn tiered_merge_converges_with_tiny_byte_budget() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        let crate::ContentIndex::Light(light) = &idx else {
            panic!("期望轻量引擎")
        };
        for seg in 0..8u64 {
            for i in 0..3u64 {
                let frn = seg * 10 + i;
                idx.index_doc(&meta(frn, "v"), &format!("小预算 共同词 文档 {frn}"))
                    .unwrap();
            }
            idx.commit().unwrap();
        }
        assert_eq!(idx.segment_count(), 8);
        // 每轮最多 7 篇 / 正文 1 字节（远小于任何一段）、最多 4 个源段。
        light.optimize_with(5, 2, 7, 1, 4).unwrap();
        assert!(idx.segment_count() <= 2, "段数必须收敛到目标内");
        assert_eq!(idx.num_docs(), 24, "合并不许丢文档");
        assert_eq!(idx.search_ids("共同词", 50).unwrap().len(), 24);
    }

    /// 分层合并的循环：反复小批合并直到段数收敛，且文档一篇不丢。
    #[test]
    fn tiered_merge_loop_converges_and_keeps_all_docs() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        let crate::ContentIndex::Light(light) = &idx else {
            panic!("期望轻量引擎")
        };
        for seg in 0..8u64 {
            for i in 0..3u64 {
                let frn = seg * 10 + i;
                idx.index_doc(&meta(frn, "v"), &format!("收敛 共同词 文档 {frn}"))
                    .unwrap();
            }
            idx.commit().unwrap();
        }
        assert_eq!(idx.segment_count(), 8);
        // full_merge_max_docs=5 强制走分层路径；目标 2 段、每轮最多 7 篇 / 4 段。
        light.optimize_with(5, 2, 7, 0, 4).unwrap();
        assert!(idx.segment_count() <= 2, "段数必须收敛到目标内");
        assert_eq!(idx.num_docs(), 24);
        assert_eq!(idx.search_ids("共同词", 50).unwrap().len(), 24);
    }

    /// 有墓碑时分集合并不许让已删文档复活、也不许丢活文档。
    #[test]
    fn tiered_merge_with_tombstones_does_not_resurrect_deleted_docs() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        let crate::ContentIndex::Light(light) = &idx else {
            panic!("期望轻量引擎")
        };
        for seg in 0..6u64 {
            for i in 0..3u64 {
                let frn = seg * 10 + i;
                idx.index_doc(&meta(frn, "v"), &format!("墓碑 共同词 文档 {frn}"))
                    .unwrap();
            }
            idx.commit().unwrap();
        }
        idx.delete_by_frn("v", 20).unwrap();
        idx.delete_by_frn("v", 21).unwrap();
        idx.commit().unwrap();
        assert_eq!(idx.num_docs(), 16);
        light.optimize_with(5, 2, 7, 0, 4).unwrap();
        assert!(idx.segment_count() <= 2, "墓碑存在时也要走分层合并并收敛");
        assert_eq!(idx.num_docs(), 16, "墓碑隐藏的文档不能复活");
        assert_eq!(idx.search_ids("共同词", 50).unwrap().len(), 16);
        drop(idx);
        let idx = open_or_create(dir.path()).unwrap();
        assert_eq!(idx.num_docs(), 16);
        assert_eq!(idx.search_ids("共同词", 50).unwrap().len(), 16);
    }

    #[test]
    fn byte_capped_async_commit_keeps_all_docs() {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data");
        fs::create_dir_all(&data).unwrap();
        let mut items = Vec::new();
        // 12 个各约 1MiB 的独立文本：超过 8MiB 字节上限后触发一次后台 commit，
        // 同时消费者继续接收后续文档；最终 finish 不能丢前一段或后一段。
        for i in 0..12u64 {
            let path = data.join(format!("big_{i:02}.txt"));
            let mut body = format!("文件编号 {i} 唯一标记 token{i:02} 青松数赋\n");
            while body.len() < 1024 * 1024 {
                body.push_str(&format!(
                    "第{}行 代码索引 构建管线 value={} 混合 English text {}\n",
                    body.len(),
                    body.len().wrapping_mul(2654435761) % 999_983,
                    i
                ));
            }
            fs::write(&path, &body).unwrap();
            items.push(crate::build::PlanItem {
                frn: i + 1,
                dir_frn: 1,
                volume_key: "v".into(),
                path: path.to_string_lossy().into_owned(),
                mtime: 1,
                size: body.len() as u64,
                attrs: 0,
                tags: Vec::new(),
            });
        }
        let cdir = dir.path().join("content");
        let mut st = crate::build::BuildStats::default();
        // 直接设置本构建器的字节阈值（8MiB），不改进程级环境变量，避免并行单测
        // 先初始化旧的进程级 OnceLock 导致本用例随执行顺序波动。
        let mut b = crate::build::ContentBuilder::open(&cdir, true, &mut st).unwrap();
        b.set_light_commit_bytes_for_test(8 * 1024 * 1024);
        b.run(&items, &mut st, Some(4), |_| true).unwrap();
        b.finish(false, &mut st).unwrap();
        assert_eq!(st.extracted, 12);
        let idx = open_or_create(&cdir).unwrap();
        assert_eq!(idx.num_docs(), 12);
        assert!(
            idx.segment_count() >= 2,
            "byte cap should flush before finish, got {} segments",
            idx.segment_count()
        );
        assert_eq!(idx.search_ids("token00", 20).unwrap().len(), 1);
        assert_eq!(idx.search_ids("token11", 20).unwrap().len(), 1);
        assert_eq!(idx.search_ids("青松", 20).unwrap().len(), 12);
    }

    /// 块剪枝是性能优化，不是语义变更：任何情况下它的结论必须与「整篇解压复核」
    /// 完全一致（不能漏查、也不能错查）。这是允许它上生产的前提。
    #[test]
    fn block_pruning_verdict_equals_full_decode() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        let filler = "填充数据 fill line 0123456789\n";
        let mut big = String::from("首块命中词甲\n");
        while big.len() < 400_000 {
            big.push_str(filler);
        }
        big.push_str("中部命中词乙\n");
        while big.len() < 1_500_000 {
            big.push_str(filler);
        }
        big.push_str("末块命中词丙\n");
        idx.index_doc(&meta(1, "v"), &big).unwrap();
        idx.index_doc(&meta(2, "v"), "小文档 只有首块命中词甲 而已")
            .unwrap();
        idx.index_doc(&meta(3, "v"), "无关文档 完全不含目标")
            .unwrap();
        idx.commit().unwrap();

        let crate::ContentIndex::Light(light) = &idx else {
            panic!("期望轻量引擎")
        };
        let state = light.state.read();
        let seg = state.segments.last().unwrap();
        let cases: Vec<(Vec<String>, MatchMode)> = vec![
            (vec!["首块命中词甲".to_string()], MatchMode::All),
            (vec!["中部命中词乙".to_string()], MatchMode::All),
            (vec!["末块命中词丙".to_string()], MatchMode::All),
            (vec!["首块命中词甲".to_string()], MatchMode::Exact),
            (
                vec!["首块命中词甲".to_string(), "末块命中词丙".to_string()],
                MatchMode::All,
            ),
            (
                vec!["首块命中词甲".to_string(), "不存在词".to_string()],
                MatchMode::Any,
            ),
            (vec!["完全不存在".to_string()], MatchMode::All),
            (vec!["填充数据".to_string()], MatchMode::Any),
            // 大小写不一致：剪枝路径必须优雅回退整篇，结论仍要一致。
            (vec!["FILL LINE".to_string()], MatchMode::All),
        ];
        for doc_id in 0..seg.index.doc_count() {
            let pid = seg.index.doc_print_id(doc_id).unwrap();
            let text = seg.index.text_for_print(pid).unwrap();
            for (words, mode) in &cases {
                let expect = score_text(&text, words, *mode);
                let got = score_print_pruned(seg, pid, words, *mode).unwrap();
                assert_eq!(
                    expect.is_some(),
                    got.is_some(),
                    "doc={doc_id} words={words:?} mode={mode:?} 剪枝结论与整篇复核不一致"
                );
            }
        }

        // 剪枝必须真的生效：只出现在末块的词，通过布隆的块数要远小于总块数。
        let mut pid = 0u32;
        let mut best = 0usize;
        for d in 0..seg.index.doc_count() {
            let p = seg.index.doc_print_id(d).unwrap();
            let len = seg.index.text_for_print(p).unwrap().len();
            if len > best {
                best = len;
                pid = p;
            }
        }
        let blocks = seg.index.print_block_count(pid).unwrap() as usize;
        assert!(best > 1_000_000, "测试用语料必须 ≥1MB，实际 {best} 字节");
        assert!(blocks > 10, "1.5MB 正文应切成多块，实际 {blocks}");
        let blooms = seg.index.print_block_blooms(pid).unwrap().unwrap();
        let grams = analyze_query_grams("末块命中词丙");
        let passed = (0..blocks)
            .filter(|&b| bloom_may_contain_all(&blooms[b], &grams))
            .count();
        assert!(
            passed * 4 <= blocks,
            "末块词通过布隆的块数 {passed}/{blocks}，剪枝没有起作用"
        );
    }

    /// 旧真实库慢点回归：候选文档的每个 gram（单字/字对）都真实存在、但整词不存在，
    /// 且这些 gram 散布在不同块里。剪枝结论必须仍为「不命中」，且不能靠整篇回退
    /// （否则 20MB+ 文档一次就是 100ms+）。
    #[test]
    fn block_pruning_absent_word_with_scattered_grams_matches_full_decode() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        let filler = "填充数据 fill line 0123456789\n";
        // 正文里「企业」「所得税」「所得」都出现，但「企业所得税」这个连续词永远不出现；
        // 让它们相距数千字节、跨不同 64KB 块，模拟真实库里「gram 都在、整词不在」。
        let mut big = String::new();
        big.push_str("企业 概况\n");
        while big.len() < 300_000 {
            big.push_str(filler);
        }
        big.push_str("所得税 汇算\n");
        while big.len() < 700_000 {
            big.push_str(filler);
        }
        big.push_str("所得 说明\n");
        while big.len() < 1_300_000 {
            big.push_str(filler);
        }
        big.push_str("企业 所得税\n"); // 中间有空格：整词「企业所得税」依然不连续
        idx.index_doc(&meta(1, "v"), &big).unwrap();
        idx.commit().unwrap();

        let crate::ContentIndex::Light(light) = &idx else {
            panic!("期望轻量引擎")
        };
        let state = light.state.read();
        let seg = state.segments.last().unwrap();
        let pid = seg.index.doc_print_id(0).unwrap();
        let text = seg.index.text_for_print(pid).unwrap();
        let words = vec!["企业所得税".to_string()];
        let expect = score_text(&text, &words, MatchMode::All);
        assert!(expect.is_none(), "本文本确实不含连续词企业所得税");
        let t = std::time::Instant::now();
        let got = score_print_pruned(seg, pid, &words, MatchMode::All).unwrap();
        assert!(
            got.is_none(),
            "剪枝不能把 gram 都在但整词不在的文档判成命中"
        );
        // 剪枝路径不该整篇解压：1.3MB 文本整篇解压虽不算慢，但候选块数必须远小于总块数。
        let blocks = seg.index.print_block_count(pid).unwrap() as usize;
        let blooms = seg.index.print_block_blooms(pid).unwrap().unwrap();
        let grams = analyze_query_grams("企业所得税");
        let passed = (0..blocks)
            .filter(|&b| bloom_may_contain_all(&blooms[b], &grams))
            .count();
        assert!(
            passed * 20 <= blocks.max(1) || passed <= 2,
            "6bit 布隆仍放过太多块: {passed}/{blocks}"
        );
        let _ = t.elapsed();
    }

    /// 新写的段一律是 v2 分块格式，所以迁移入口必须是「空操作 + 幂等」；
    /// 只有历史旧段才会被列入重编码名单。
    #[test]
    fn reencode_legacy_text_is_noop_for_v2_segments() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        idx.index_doc(&meta(1, "v"), "青松数赋 迁移测试").unwrap();
        idx.index_doc(&meta(2, "v"), &"填充内容。".repeat(300_000))
            .unwrap();
        idx.commit().unwrap();
        assert!(
            idx.legacy_text_segment_ids().is_empty(),
            "新建段已是 v2 格式，不该再被认定需要迁移"
        );
        assert_eq!(idx.reencode_legacy_text_batch(256 << 20).unwrap(), 0);
        assert_eq!(idx.num_docs(), 2);
        assert_eq!(idx.search_ids("迁移测试", 10).unwrap().len(), 1);
    }

    /// 离线迁移入口：新库全是 v2，迁移应全部跳过，且迁移后检索结果不变。
    #[test]
    fn migrate_text_format_is_idempotent_on_v2_library() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        idx.index_doc(&meta(1, "v"), "青松数赋 迁移入口测试")
            .unwrap();
        idx.index_doc(&meta(2, "v"), &"填充内容。".repeat(200_000))
            .unwrap();
        idx.commit().unwrap();
        let before = idx.search_ids("迁移入口测试", 10).unwrap().len();
        drop(idx);

        let (upgraded, skipped) = migrate_text_format(dir.path()).unwrap();
        assert_eq!(upgraded, 0, "新建段已是 v2，不该被重写");
        assert!(skipped >= 1);

        let idx = open_or_create(dir.path()).unwrap();
        assert_eq!(idx.num_docs(), 2);
        assert_eq!(idx.search_ids("迁移入口测试", 10).unwrap().len(), before);
        assert!(idx.legacy_text_segment_ids().is_empty());
    }

    /// 只读探测真实库：还有多少段的文本是旧格式（需要重编码迁移）。
    ///
    /// `FINDX_P2_REAL_CONTENT=D:\FindX\content cargo test -p findx2-content --release
    ///  --lib probe_legacy_text_segments -- --ignored --exact --nocapture`
    #[test]
    #[ignore]
    fn probe_legacy_text_segments() {
        let Ok(dir) = std::env::var("FINDX_P2_REAL_CONTENT") else {
            println!("跳过：未设 FINDX_P2_REAL_CONTENT");
            return;
        };
        let idx = LightContentIndex::open_reader(Path::new(&dir)).unwrap();
        let legacy = idx.legacy_text_segment_ids();
        let total = idx.segment_count();
        println!(
            "[迁移] 共 {total} 段，旧文本格式 {} 段（{:?}）",
            legacy.len(),
            &legacy[..legacy.len().min(8)]
        );
    }

    /// 实测块剪枝相对「整篇解压」的收益：造几篇几十 MB 的巨文档，对比
    /// 「整篇解压 + 子串查找」与「真正查询（走块剪枝）」的耗时。
    ///
    /// `cargo test -p findx2-content --release --lib bench_block_pruning -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_block_pruning_vs_full_decode() {
        let dir = tempdir().unwrap();
        let idx = open_or_create(dir.path()).unwrap();
        let filler = "填充行 数据 data line 0123456789 青松数赋\r\n";
        // 3 篇 × 约 20MB，目标词只出现在每篇靠后的位置（模拟 SQL/HTML 巨物）。
        for frn in 1..=3u64 {
            let mut body = String::with_capacity(20 << 20);
            while body.len() < 20 << 20 {
                body.push_str(filler);
            }
            body.push_str("末段目标词 企业所得税 汇算清缴");
            idx.index_doc(&meta(frn, "v"), &body).unwrap();
        }
        idx.commit().unwrap();

        let t = std::time::Instant::now();
        let hits = idx.search_ids("企业所得税", 50).unwrap();
        let pruned_ms = t.elapsed().as_secs_f64() * 1e3;
        assert_eq!(hits.len(), 3, "三篇都要命中");

        let crate::ContentIndex::Light(light) = &idx else {
            panic!("期望轻量引擎")
        };
        let state = light.state.read();
        let seg = state.segments.last().unwrap();
        let t = std::time::Instant::now();
        let mut bytes = 0usize;
        for d in 0..seg.index.doc_count() {
            bytes += seg.index.text_for_doc(d).unwrap().len();
        }
        let full_ms = t.elapsed().as_secs_f64() * 1e3;
        println!(
            "[块剪枝] 3 篇 × 20MB：整篇解压 {bytes} 字节 = {full_ms:.1} ms · 查询（块剪枝）= {pruned_ms:.1} ms · 提速 {:.0}×",
            full_ms / pruned_ms.max(0.01)
        );
    }

    /// 诊断真实库上「慢路径」每一步的耗时与块剪枝命中率（临时用）。
    #[test]
    #[ignore]
    fn diag_prune_real_store() {
        let Ok(dir) = std::env::var("FINDX_P2_REAL_CONTENT") else {
            println!("跳过：未设 FINDX_P2_REAL_CONTENT");
            return;
        };
        let idx = LightContentIndex::open_reader(Path::new(&dir)).unwrap();
        for q in ["企业所得税", "有限公司"] {
            let words = vec![q.to_string()];
            let grams: Vec<Vec<u64>> = words.iter().map(|w| analyze_query_grams(w)).collect();
            let grams_tri: Vec<Vec<u64>> = words
                .iter()
                .map(|w| crate::light::analyze_block_bloom_grams(w))
                .collect();
            println!(
                "== {q}: 查询 gram 数 = {:?}",
                grams.iter().map(|g| g.len()).collect::<Vec<_>>()
            );
            let state = idx.state.read();
            let t_cand = std::time::Instant::now();
            let mut all: Vec<(usize, u32, usize)> = Vec::new();
            let mut per_seg: Vec<(u64, usize, f64)> = Vec::new();
            for (si, seg) in state.segments.iter().enumerate() {
                let t0 = std::time::Instant::now();
                let docs = idx
                    .candidate_docs_in_segment(seg, &words, MatchMode::All, 200_000)
                    .unwrap();
                if !docs.is_empty() {
                    per_seg.push((seg.def.id, docs.len(), t0.elapsed().as_secs_f64() * 1e3));
                }
                for d in docs {
                    if let Ok(pid) = seg.index.doc_print_id(d) {
                        let blocks = seg.index.print_block_count(pid).unwrap_or(0) as usize;
                        all.push((si, pid, blocks));
                    }
                }
            }
            all.sort_unstable();
            all.dedup();
            println!(
                "候选 {} 份 · 取候选 {:.2} ms · 分段 {:?}",
                all.len(),
                t_cand.elapsed().as_secs_f64() * 1e3,
                per_seg
            );
            let mut total_blocks = 0usize;
            let mut total_hits = 0usize;
            let mut total_win = 0usize;
            let mut total_pruned_ms = 0.0f64;
            let mut worst: Vec<(f64, usize, u32, usize, usize, Option<f32>)> = Vec::new();
            for (si, pid, blocks) in &all {
                let seg = &state.segments[*si];
                total_blocks += *blocks;
                let t0 = std::time::Instant::now();
                let cands = seg
                    .index
                    .print_block_word_candidates(*pid, &grams, &grams_tri)
                    .unwrap()
                    .map(|(_, c)| c)
                    .unwrap_or_default();
                total_hits += cands.len();
                total_win += cands.len();
                let verdict = score_print_pruned(seg, *pid, &words, MatchMode::All).unwrap();
                let ms = t0.elapsed().as_secs_f64() * 1e3;
                total_pruned_ms += ms;
                worst.push((ms, *si, *pid, *blocks, cands.len(), verdict));
            }
            worst.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
            println!(
                "blocks={total_blocks} 布隆通过块={total_hits} 校验 {:.1} ms · 最慢5: {:?}",
                total_pruned_ms,
                worst.iter().take(5).collect::<Vec<_>>()
            );
            if let Some((_, si, pid, _, _, _)) = worst.first() {
                let seg = &state.segments[*si];
                if let Ok(Some(blooms)) = seg.index.print_block_blooms(*pid) {
                    let nb = blooms.len();
                    let nonzero = blooms.iter().filter(|b| !b.is_empty()).count();
                    let lens: Vec<usize> = blooms
                        .iter()
                        .filter(|b| !b.is_empty())
                        .map(|b| b.len())
                        .collect();
                    let fill: f64 = blooms
                        .iter()
                        .filter(|b| !b.is_empty())
                        .map(|b| {
                            b.iter().map(|x| x.count_ones() as usize).sum::<usize>() as f64
                                / (b.len() * 8) as f64
                        })
                        .sum::<f64>()
                        / nonzero.max(1) as f64;
                    println!(
                        "慢文档 pid={pid} blocks={nb} 有布隆={nonzero} len min/max={:?}/{:?} avg_fill={:.2}",
                        lens.iter().min(),
                        lens.iter().max(),
                        fill
                    );
                }
            }
        }
    }

    /// 语料文本/布隆规模分布（只读块头，不解压）：评估把布隆阈值降到更小文档的磁盘代价。
    #[test]
    #[ignore]
    fn diag_text_stats() {
        let Ok(dir) = std::env::var("FINDX_P2_REAL_CONTENT") else {
            println!("跳过：未设 FINDX_P2_REAL_CONTENT");
            return;
        };
        let idx = LightContentIndex::open_reader(Path::new(&dir)).unwrap();
        let state = idx.state.read();
        let buckets = [
            (0u64, 64u64 << 10),
            (64 << 10, 256 << 10),
            (256 << 10, 1 << 20),
            (1 << 20, u64::MAX),
        ];
        let mut cnt = [0u64; 4];
        let mut raw = [0u64; 4];
        let mut bloom = [0u64; 4];
        let mut blocks = [0u64; 4];
        let mut total_prints = 0u64;
        let mut total_blocks = 0u64;
        let mut total_raw = 0u64;
        let mut total_bloom = 0u64;
        for seg in &state.segments {
            let t0 = std::time::Instant::now();
            for pid in 0..seg.index.print_count() {
                let Ok((b, r, bl)) = seg.index.print_text_stats(pid) else {
                    continue;
                };
                total_prints += 1;
                total_blocks += b as u64;
                total_raw += r;
                total_bloom += bl;
                let bi = buckets
                    .iter()
                    .position(|&(lo, hi)| r >= lo && r < hi)
                    .unwrap_or(3);
                cnt[bi] += 1;
                raw[bi] += r;
                bloom[bi] += bl;
                blocks[bi] += b as u64;
            }
            println!(
                "seg {} ({:.0} ms)",
                seg.def.id,
                t0.elapsed().as_secs_f64() * 1e3
            );
        }
        println!(
            "合计 prints={total_prints} blocks={total_blocks} raw={:.1} GB bloom={:.2} GB",
            total_raw as f64 / 1e9,
            total_bloom as f64 / 1e9
        );
        for (i, &(lo, hi)) in buckets.iter().enumerate() {
            println!(
                "  [{}, {}): docs={} raw={:.2} GB blocks={} bloom={:.2} GB (bloom/dos={:.2})",
                lo,
                if hi == u64::MAX {
                    "inf".to_string()
                } else {
                    hi.to_string()
                },
                cnt[i],
                raw[i] as f64 / 1e9,
                blocks[i],
                bloom[i] as f64 / 1e9,
                bloom[i] as f64 / cnt[i].max(1) as f64
            );
        }
    }
}
