//! W5：文档文本缓存（DocTextStore）+ 内容指纹去重。
//!
//! 索引时把每篇文档的规范化正文（tantivy 入库的那份 body）按**内容指纹**压缩落盘，
//! 多个同内容副本共享同一条记录（引用计数）；摘要 / 全文预览优先读缓存，
//! 只有缓存缺失时才回退 `extract_text(path)` 并异步补写缓存。
//!
//! 磁盘布局（`<content-dir>/doctext/`）：
//! - `pack.dat`：追加写包文件，每条记录 = `FXD1` + raw_len(u32) + crc32(u32) +
//!   zstd(payload)；payload = text + 行起点表 + 页/幻灯片起点表（二进制小端）。
//!   按内容指纹去重，同指纹只写一条；追加写避免每篇文档建/删文件的系统开销。
//! - `refs.json`：`doc_id 指纹hex 偏移 长度`，每 256 次变更 / commit / 关闭时批量原子替换。
//!
//! GC：删除副本只减引用计数，引用归零的记录累计 `dead_bytes`；当
//! `dead_bytes > 32 MB` 或 `dead_bytes > live_bytes` 时整包重写（只拷贝活记录）
//! 并重写 refs 表。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::{Error, Result};

pub const DOCTEXT_DIR: &str = "doctext";
const PACK_FILE: &str = "pack.dat";
/// 死文本阈值（字节）：超过即触发重写 / GC。
pub const DEAD_TEXT_LIMIT: u64 = 32 * 1024 * 1024;
const MAGIC: &[u8; 4] = b"FXD1";
const MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;
const FLUSH_OPS: u32 = 256;

/// 正文哈希指纹：SHA-256 截断 128 bit（16 字节）。
pub type Fingerprint = [u8; 16];

pub fn fingerprint_bytes(bytes: &[u8]) -> Fingerprint {
    let mut h = Sha256::new();
    h.update(bytes);
    let out = h.finalize();
    let mut fp = [0u8; 16];
    fp.copy_from_slice(&out[..16]);
    fp
}

/// 流式对文件原始字节算指纹（不整读进内存）。
pub fn fingerprint_path(path: &Path) -> std::io::Result<Fingerprint> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let out = h.finalize();
    let mut fp = [0u8; 16];
    fp.copy_from_slice(&out[..16]);
    Ok(fp)
}

/// 构建期用的有界采样指纹：避免为了去重把大 PDF/大源码整份再读一遍。
///
/// 小文件（≤ 768 KiB）整份读取；大文件取 头 256 KiB + 中间 256 KiB + 尾 256 KiB +
/// 文件长度一起算 SHA-256 前 128 bit。完全相同的副本指纹一致；只差中段的
/// 同名近似文件也会因头/中/尾或长度不同而分开。抽取阶段本来就只关心正文前部，
/// 这里不再为大文件多付一次整文件读盘。
pub fn fingerprint_path_sampled(path: &Path) -> std::io::Result<Fingerprint> {
    const SAMPLE: usize = 256 * 1024;
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut h = Sha256::new();
    h.update(b"findx-sampled-v1");
    h.update(len.to_le_bytes());
    if len <= (SAMPLE as u64) * 3 {
        let mut buf = Vec::with_capacity(len as usize);
        f.read_to_end(&mut buf)?;
        h.update(&buf);
    } else {
        let mut buf = vec![0u8; SAMPLE];
        let offsets = [0u64, len / 2 - (SAMPLE as u64) / 2, len - SAMPLE as u64];
        for off in offsets {
            f.seek(SeekFrom::Start(off))?;
            f.read_exact(&mut buf)?;
            h.update(&buf);
        }
    }
    let out = h.finalize();
    let mut fp = [0u8; 16];
    fp.copy_from_slice(&out[..16]);
    Ok(fp)
}

pub fn fp_hex(fp: &Fingerprint) -> String {
    let mut s = String::with_capacity(32);
    for b in fp {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn hex_fp(s: &str) -> Option<Fingerprint> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// 页 / 幻灯片 / 行号映射（字节偏移，升序，首项 0）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocTextMap {
    /// 行起点字节偏移（第 1 行起点 = 0）。
    pub lines: Vec<u32>,
    /// 页 / 幻灯片起点字节偏移（第 1 页起点 = 0；`\x0c` 换页）。
    pub pages: Vec<u32>,
}

impl DocTextMap {
    /// 从规范化正文构建映射：`\n` 切行，`\x0c`（换页/换片符）切页。
    pub fn build(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut lines = Vec::with_capacity(bytes.len() / 48 + 1);
        let mut pages = Vec::new();
        lines.push(0);
        pages.push(0);
        for (i, b) in bytes.iter().enumerate() {
            if *b == b'\n' && i + 1 < bytes.len() {
                lines.push((i + 1) as u32);
            } else if *b == 0x0c && i + 1 < bytes.len() {
                pages.push((i + 1) as u32);
            }
        }
        Self { lines, pages }
    }

    /// 字节偏移所在页（1 起始）。
    pub fn page_of(&self, pos: usize) -> usize {
        let p = pos as u32;
        self.pages.partition_point(|&s| s <= p).max(1)
    }

    /// 字节偏移所在行（1 起始）与列（字符数，0 起始）。
    pub fn line_col(&self, text: &str, pos: usize) -> (usize, usize) {
        let pos = pos.min(text.len());
        let p = pos as u32;
        let line = self.lines.partition_point(|&s| s <= p).max(1);
        let start = self.lines.get(line - 1).copied().unwrap_or(0) as usize;
        let col = text
            .get(start..pos)
            .map(|s| s.chars().count())
            .unwrap_or(0);
        (line, col)
    }

    /// 字节偏移 → (页 1 起始, 行 1 起始, 列 0 起始)。
    pub fn locate(&self, text: &str, pos: usize) -> (usize, usize, usize) {
        let (line, col) = self.line_col(text, pos);
        (self.page_of(pos), line, col)
    }
}

/// 一篇文档的缓存文本 + 映射。
pub struct DocTextData {
    pub text: Arc<String>,
    pub map: DocTextMap,
    pub fingerprint: Fingerprint,
}

fn encode_payload(text: &str, map: &DocTextMap) -> Vec<u8> {
    let mut p = Vec::with_capacity(text.len() + 8 + (map.lines.len() + map.pages.len()) * 4);
    p.extend_from_slice(&(text.len() as u32).to_le_bytes());
    p.extend_from_slice(text.as_bytes());
    p.extend_from_slice(&(map.lines.len() as u32).to_le_bytes());
    for &v in &map.lines {
        p.extend_from_slice(&v.to_le_bytes());
    }
    p.extend_from_slice(&(map.pages.len() as u32).to_le_bytes());
    for &v in &map.pages {
        p.extend_from_slice(&v.to_le_bytes());
    }
    p
}

fn decode_payload(raw: &[u8]) -> Option<(String, DocTextMap)> {
    let mut off = 0usize;
    let take_u32 = |off: &mut usize| -> Option<u32> {
        let v = u32::from_le_bytes(raw.get(*off..*off + 4)?.try_into().ok()?);
        *off += 4;
        Some(v)
    };
    let tlen = take_u32(&mut off)? as usize;
    let text = std::str::from_utf8(raw.get(off..off + tlen)?).ok()?.to_owned();
    off += tlen;
    let n = take_u32(&mut off)? as usize;
    let mut lines = Vec::with_capacity(n);
    for _ in 0..n {
        lines.push(take_u32(&mut off)?);
    }
    let m = take_u32(&mut off)? as usize;
    let mut pages = Vec::with_capacity(m);
    for _ in 0..m {
        pages.push(take_u32(&mut off)?);
    }
    if off != raw.len() {
        return None;
    }
    Some((text, DocTextMap { lines, pages }))
}

/// 编码为落盘记录（`FXD1` + raw_len + crc32 + zstd）。
pub fn encode_doc_record(text: &str, map: &DocTextMap) -> Result<Vec<u8>> {
    let payload = encode_payload(text, map);
    let raw_len = u32::try_from(payload.len())
        .map_err(|_| Error::Index("DocText 记录超过 4GB 上限".into()))?;
    let crc = crc32fast::hash(&payload);
    let z = zstd::stream::encode_all(&payload[..], 1)
        .map_err(|e| Error::Index(format!("DocText zstd 压缩失败: {e}")))?;
    let mut out = Vec::with_capacity(12 + z.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&raw_len.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&z);
    Ok(out)
}

/// 解码落盘记录；任何损坏（magic/长度/crc/zstd/结构）返回 None。
pub fn decode_doc_record(data: &[u8]) -> Option<(String, DocTextMap)> {
    if data.len() < 12 || &data[..4] != MAGIC {
        return None;
    }
    let raw_len = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
    let crc = u32::from_le_bytes(data[8..12].try_into().ok()?);
    let raw = zstd::stream::decode_all(&data[12..]).ok()?;
    if raw.len() != raw_len || crc32fast::hash(&raw) != crc {
        return None;
    }
    decode_payload(&raw)
}

#[derive(Default)]
struct State {
    /// doc_id -> 指纹
    refs: BTreeMap<u64, Fingerprint>,
    /// 指纹 -> 引用副本数
    counts: HashMap<Fingerprint, u32>,
    /// 指纹 -> (包内偏移, 记录长度)
    offsets: HashMap<Fingerprint, (u64, u64)>,
    /// 当前包文件长度（追加写位置）
    pack_len: u64,
    pack_file: Option<File>,
    dead_bytes: u64,
    live_bytes: u64,
    cache: HashMap<Fingerprint, Arc<DocTextData>>,
    cache_order: VecDeque<Fingerprint>,
    cache_bytes: usize,
    gc_runs: u64,
    /// refs.json 批量落盘：每 256 次变更或 commit/flush/Drop 时写一次。
    dirty: bool,
    pending_ops: u32,
}

/// 文档文本缓存（线程安全；所有内容索引共享一份）。
pub struct DocTextStore {
    dir: PathBuf,
    state: Mutex<State>,
}

/// GC / 重写结果统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DocTextGcStats {
    pub removed_files: u64,
    pub removed_bytes: u64,
    pub live_files: u64,
    pub live_bytes: u64,
}

impl DocTextStore {
    /// 打开或创建 `<content-dir>/doctext/`。
    pub fn open(content_dir: &Path) -> Result<Self> {
        let dir = content_dir.join(DOCTEXT_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| Error::Io(dir.display().to_string(), e))?;
        let store = Self {
            dir,
            state: Mutex::new(State::default()),
        };
        store.reload_refs()?;
        let pack_path = store.pack_path();
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&pack_path)
            .map_err(|e| Error::Io(pack_path.display().to_string(), e))?;
        let len = f
            .metadata()
            .map_err(|e| Error::Io(pack_path.display().to_string(), e))?
            .len();
        let mut st = store.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pack_file = Some(f);
        st.pack_len = len;
        drop(st);
        Ok(store)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn pack_path(&self) -> PathBuf {
        self.dir.join(PACK_FILE)
    }

    fn refs_path(&self) -> PathBuf {
        self.dir.join("refs.json")
    }

    /// 当前包内记录数（按指纹去重；测试/统计用）。
    pub fn record_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .offsets
            .len()
    }

    fn reload_refs(&self) -> Result<()> {
        let txt = match std::fs::read_to_string(self.refs_path()) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(Error::Io(self.refs_path().display().to_string(), e)),
        };
        let mut refs: BTreeMap<u64, Fingerprint> = BTreeMap::new();
        let mut offsets: HashMap<Fingerprint, (u64, u64)> = HashMap::new();
        for line in txt.lines() {
            let mut it = line.split_whitespace();
            let (Some(k), Some(v), Some(off), Some(len)) = (it.next(), it.next(), it.next(), it.next())
            else {
                continue;
            };
            let (Ok(doc), Some(fp), Ok(off), Ok(len)) =
                (k.parse::<u64>(), hex_fp(v), off.parse::<u64>(), len.parse::<u64>())
            else {
                continue;
            };
            refs.insert(doc, fp);
            offsets.entry(fp).or_insert((off, len));
        }
        let mut counts: HashMap<Fingerprint, u32> = HashMap::new();
        let mut live_bytes = 0u64;
        for fp in refs.values() {
            *counts.entry(*fp).or_insert(0) += 1;
            if let Some(&(_, len)) = offsets.get(fp) {
                live_bytes += len;
            }
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.refs = refs;
        st.counts = counts;
        // 旧版 `<hex>.dtz` 布局升级：不搬旧数据（缓存可重建），偏移表以 refs.json 为准。
        st.live_bytes = live_bytes;
        st.offsets = offsets;
        Ok(())
    }

    fn persist_refs_locked(&self, st: &State) -> Result<()> {
        use std::fmt::Write;
        let mut s = String::with_capacity(st.refs.len() * 64);
        for (doc, fp) in &st.refs {
            let (off, len) = st.offsets.get(fp).copied().unwrap_or((0, 0));
            let _ = writeln!(s, "{doc} {} {off} {len}", fp_hex(fp));
        }
        let tmp = self.dir.join("refs.json.tmp");
        std::fs::write(&tmp, s.as_bytes())
            .map_err(|e| Error::Io(tmp.display().to_string(), e))?;
        // Windows 上 rename 不能覆盖已存在文件：先删旧文件再改名（读侧容忍短暂缺失）。
        let dst = self.refs_path();
        if dst.exists() {
            let _ = std::fs::remove_file(&dst);
        }
        std::fs::rename(&tmp, &dst).map_err(|e| Error::Io(dst.display().to_string(), e))?;
        Ok(())
    }

    fn maybe_flush_locked(&self, st: &mut State) -> Result<()> {
        st.dirty = true;
        st.pending_ops += 1;
        if st.pending_ops >= FLUSH_OPS {
            // 失败也清零计数：否则磁盘满等持续错误下每篇文档都重试落盘并刷日志。
            st.pending_ops = 0;
            let r = self.persist_refs_locked(st);
            if r.is_ok() {
                st.dirty = false;
            }
            return r;
        }
        Ok(())
    }

    /// 同步 upsert：登记 `doc_id -> 指纹`，同指纹只追加一条记录。
    pub fn upsert(&self, doc_id: u64, fp: Fingerprint, text: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.refs.get(&doc_id) == Some(&fp)
            && st.offsets.get(&fp).map(|&(_, l)| l > 0).unwrap_or(false)
        {
            return Ok(());
        }
        // 已有同指纹记录 → 复用（1000 副本只写一次）。
        let map = DocTextMap::build(text);
        let size = if let Some(&(_, len)) = st.offsets.get(&fp) {
            if len > 0 {
                len
            } else {
                self.append_locked(&mut st, fp, text, &map)?
            }
        } else {
            self.append_locked(&mut st, fp, text, &map)?
        };
        let old = st.refs.remove(&doc_id);
        if let Some(old) = old {
            if let Some(c) = st.counts.get_mut(&old) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    let sz = st.offsets.get(&old).map(|&(_, l)| l).unwrap_or(0);
                    st.dead_bytes += sz;
                    st.live_bytes = st.live_bytes.saturating_sub(sz);
                }
            }
        }
        st.refs.insert(doc_id, fp);
        *st.counts.entry(fp).or_insert(0) += 1;
        if !st.cache.contains_key(&fp) {
            let data = Arc::new(DocTextData {
                text: Arc::new(text.to_owned()),
                map: map.clone(),
                fingerprint: fp,
            });
            if data.text.len() <= MAX_CACHED_BYTES {
                st.cache_bytes += data.text.len();
                st.cache_order.push_back(fp);
                st.cache.insert(fp, data);
                while st.cache_bytes > MAX_CACHED_BYTES {
                    let Some(old) = st.cache_order.pop_front() else { break };
                    if let Some(v) = st.cache.remove(&old) {
                        st.cache_bytes = st.cache_bytes.saturating_sub(v.text.len());
                    }
                }
            }
        }
        // 新指纹已由 append_locked 计入 live_bytes；若旧 ref 同指纹则不变。
        let _ = size;
        self.maybe_flush_locked(&mut st)?;
        drop(st);
        self.maybe_gc()?;
        Ok(())
    }

    fn append_locked(
        &self,
        st: &mut State,
        fp: Fingerprint,
        text: &str,
        map: &DocTextMap,
    ) -> Result<u64> {
        let data = encode_doc_record(text, map)?;
        let off = st.pack_len;
        let len = data.len() as u64;
        let f = st
            .pack_file
            .as_mut()
            .ok_or_else(|| Error::Index("DocText pack 未打开".into()))?;
        f.seek(SeekFrom::End(0))
            .and_then(|_| f.write_all(&data))
            .map_err(|e| Error::Io(self.pack_path().display().to_string(), e))?;
        st.pack_len = off + len;
        st.offsets.insert(fp, (off, len));
        st.live_bytes += len;
        Ok(len)
    }

    /// 批量落盘 refs.json（commit / 关闭前调用；未脏则无 IO）。
    pub fn flush(&self) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.dirty {
            self.persist_refs_locked(&st)?;
            st.dirty = false;
            st.pending_ops = 0;
        }
        Ok(())
    }

    /// 删除副本：引用计数归零先记死文本，留待 GC/重写回收。
    pub fn remove_doc(&self, doc_id: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(old) = st.refs.remove(&doc_id) else {
            return Ok(());
        };
        if let Some(c) = st.counts.get_mut(&old) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                let sz = st.offsets.get(&old).map(|&(_, l)| l).unwrap_or(0);
                st.dead_bytes += sz;
                st.live_bytes = st.live_bytes.saturating_sub(sz);
            }
        }
        self.maybe_flush_locked(&mut st)?;
        drop(st);
        self.maybe_gc()?;
        Ok(())
    }

    /// 死文本超过阈值（32 MB 或多于活文本）时触发整包重写 / GC。
    pub fn maybe_gc(&self) -> Result<Option<DocTextGcStats>> {
        let need = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.dead_bytes > DEAD_TEXT_LIMIT
                || (st.dead_bytes > 0 && st.dead_bytes > st.live_bytes.max(1))
        };
        if !need {
            return Ok(None);
        }
        self.gc().map(Some)
    }

    /// 强制 GC：重写 pack.dat（只保留活记录）、重写 refs.json、清理孤儿/临时文件。
    pub fn gc(&self) -> Result<DocTextGcStats> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let live: HashSet<Fingerprint> = st
            .counts
            .iter()
            .filter(|(_, &c)| c > 0)
            .map(|(fp, _)| *fp)
            .collect();
        let old_len = st.pack_len;
        let dead_records = st.offsets.keys().filter(|fp| !live.contains(*fp)).count() as u64;
        // 关掉旧句柄，拷贝活记录到 pack.tmp。
        st.pack_file = None;
        let pack_path = self.pack_path();
        let tmp = self.dir.join("pack.tmp");
        let mut new_offsets: HashMap<Fingerprint, (u64, u64)> = HashMap::new();
        let mut new_len = 0u64;
        {
            let mut old = File::open(&pack_path).ok();
            let mut newf = File::create(&tmp).map_err(|e| Error::Io(tmp.display().to_string(), e))?;
            let mut keys: Vec<&Fingerprint> = live.iter().collect();
            keys.sort_by_key(|fp| st.offsets.get(*fp).map(|&(o, _)| o).unwrap_or(u64::MAX));
            for fp in keys {
                if let Some(&(off, len)) = st.offsets.get(fp) {
                    if len == 0 {
                        continue;
                    }
                    if let Some(of) = old.as_mut() {
                        let mut buf = vec![0u8; len as usize];
                        if of.seek(SeekFrom::Start(off)).is_err() || of.read_exact(&mut buf).is_err() {
                            continue; // 损坏记录跳过（缓存可重建）
                        }
                        newf
                            .write_all(&buf)
                            .map_err(|e| Error::Io(tmp.display().to_string(), e))?;
                        new_offsets.insert(*fp, (new_len, len));
                        new_len += len;
                    }
                }
            }
            newf.flush().map_err(|e| Error::Io(tmp.display().to_string(), e))?;
        }
        if pack_path.exists() {
            let _ = std::fs::remove_file(&pack_path);
        }
        std::fs::rename(&tmp, &pack_path).map_err(|e| Error::Io(pack_path.display().to_string(), e))?;
        if let Ok(f) = OpenOptions::new().read(true).write(true).open(&pack_path) {
            st.pack_file = Some(f);
        }
        // 丢弃引用但记录缺失的 doc（损坏记录）：
        let missing: HashSet<Fingerprint> = st
            .counts
            .keys()
            .filter(|fp| !new_offsets.contains_key(*fp))
            .copied()
            .collect();
        if !missing.is_empty() {
            st.refs.retain(|_, fp| !missing.contains(&*fp));
            for fp in &missing {
                st.counts.remove(fp);
            }
        }
        st.offsets = new_offsets;
        st.pack_len = new_len;
        st.live_bytes = new_len;
        st.dead_bytes = 0;
        st.gc_runs += 1;
        st.dirty = true;
        self.persist_refs_locked(&st)?;
        st.dirty = false;
        st.pending_ops = 0;
        let live_files = st.counts.values().filter(|&&c| c > 0).count() as u64;
        // 清理临时文件与旧版散列 .dtz 文件。
        let mut removed_files = dead_records;
        let mut removed_bytes = old_len.saturating_sub(new_len);
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for ent in rd.flatten() {
                let name = ent.file_name();
                let name = name.to_string_lossy();
                if name.ends_with(".tmp") || name.ends_with(".dtz") || name.starts_with("refs.json.") {
                    let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
                    if std::fs::remove_file(ent.path()).is_ok() && name.ends_with(".dtz") {
                        removed_files += 1;
                        removed_bytes += sz;
                    }
                }
            }
        }
        let _ = live_files;
        Ok(DocTextGcStats {
            removed_files,
            removed_bytes,
            live_files,
            live_bytes: new_len,
        })
    }

    /// 按 doc_id 取缓存文本；缺失 / 记录损坏返回 None（调用方回退抽取）。
    pub fn get(&self, doc_id: u64) -> Option<Arc<DocTextData>> {
        let fp = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let fp = st.refs.get(&doc_id).copied()?;
            if let Some(hit) = st.cache.get(&fp) {
                return Some(hit.clone());
            }
            fp
        };
        let (off, len) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let &(off, len) = st.offsets.get(&fp)?;
            (off, len)
        };
        if len == 0 {
            return None;
        }
        let mut f = File::open(self.pack_path()).ok()?;
        let mut buf = vec![0u8; len as usize];
        f.seek(SeekFrom::Start(off)).ok()?;
        f.read_exact(&mut buf).ok()?;
        let (text, map) = decode_doc_record(&buf)?;
        let d = Arc::new(DocTextData {
            text: Arc::new(text),
            map,
            fingerprint: fp,
        });
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cache_bytes += d.text.len();
        st.cache_order.push_back(fp);
        st.cache.insert(fp, d.clone());
        while st.cache_bytes > MAX_CACHED_BYTES {
            let Some(old) = st.cache_order.pop_front() else { break };
            if let Some(v) = st.cache.remove(&old) {
                st.cache_bytes = st.cache_bytes.saturating_sub(v.text.len());
            }
        }
        Some(d)
    }

    /// 统计快照 `(live_files, live_bytes, dead_bytes, gc_runs)`。
    pub fn stats(&self) -> (u64, u64, u64, u64) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let live_files = st.counts.values().filter(|&&c| c > 0).count() as u64;
        (live_files, st.live_bytes, st.dead_bytes, st.gc_runs)
    }

    /// 只读判断某 doc 是否有缓存条目（不读盘解压）。
    pub fn has_doc(&self, doc_id: u64) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.refs
            .get(&doc_id)
            .map(|fp| st.offsets.get(fp).map(|&(_, l)| l > 0).unwrap_or(false))
            .unwrap_or(false)
    }
}

impl Drop for DocTextStore {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_lines_and_pages() {
        let text = "第一行\n第二行\n\x0c第三页\n第四行";
        let m = DocTextMap::build(text);
        assert_eq!(m.lines, vec![0, 10, 20, 31]);
        assert_eq!(m.pages, vec![0, 21]);
        assert_eq!(m.page_of(0), 1);
        assert_eq!(m.page_of(21), 2);
        assert_eq!(m.line_col(text, 21), (3, 1));
        let (page, line, col) = m.locate(text, 21 + 3);
        assert_eq!((page, line, col), (2, 3, 2));
    }

    #[test]
    fn record_roundtrip_and_corruption() {
        let text = "hello 世界\nline2\n\x0cslide2";
        let map = DocTextMap::build(text);
        let enc = encode_doc_record(text, &map).unwrap();
        let (t2, m2) = decode_doc_record(&enc).unwrap();
        assert_eq!(t2, text);
        assert_eq!(m2, map);
        let mut bad = enc.clone();
        let n = bad.len();
        bad[n - 3] ^= 0x40;
        assert!(decode_doc_record(&bad).is_none());
        assert!(decode_doc_record(&enc[..10]).is_none());
        assert!(decode_doc_record(b"XXXX").is_none());
    }

    #[test]
    fn dedupe_refcount_shared_and_gc() {
        let d = tempfile::tempdir().unwrap();
        let store = DocTextStore::open(d.path()).unwrap();
        let text = "重复内容副本正文";
        let fp = fingerprint_bytes(text.as_bytes());
        for doc in 1..=1000u64 {
            store.upsert(doc, fp, text).unwrap();
        }
        assert_eq!(store.record_count(), 1, "1000 副本只应有一条包记录");
        let (live_files, live_bytes, _, _) = store.stats();
        assert_eq!(live_files, 1);
        assert!(live_bytes > 0);
        // 删除一个副本，共享数据仍在
        store.remove_doc(1).unwrap();
        assert!(store.get(2).is_some());
        assert!(store.get(1).is_none());
        // 删除全部副本后引用归零，GC 重写后包内无记录
        for doc in 2..=1000u64 {
            store.remove_doc(doc).unwrap();
        }
        assert!(store.get(2).is_none());
        let stats = store.gc().unwrap();
        assert_eq!(stats.live_files, 0);
        assert_eq!(stats.live_bytes, 0);
        assert_eq!(store.record_count(), 0);
        // 重启后 refs 持久化生效
        drop(store);
        let store2 = DocTextStore::open(d.path()).unwrap();
        store2.upsert(42, fp, text).unwrap();
        drop(store2);
        let store3 = DocTextStore::open(d.path()).unwrap();
        let got = store3.get(42).unwrap();
        assert_eq!(got.text.as_str(), text);
        assert_eq!(got.map, DocTextMap::build(text));
    }

    #[test]
    fn upsert_new_content_replaces_old_ref() {
        let d = tempfile::tempdir().unwrap();
        let store = DocTextStore::open(d.path()).unwrap();
        let fp1 = fingerprint_bytes(b"old");
        let fp2 = fingerprint_bytes(b"new content");
        store.upsert(7, fp1, "old").unwrap();
        store.upsert(7, fp2, "new content").unwrap();
        let got = store.get(7).unwrap();
        assert_eq!(got.text.as_str(), "new content");
        let stats = store.gc().unwrap();
        assert_eq!(stats.live_files, 1, "旧指纹引用归零应在 GC 时回收");
        assert_eq!(stats.removed_files, 1);
        assert_eq!(store.record_count(), 1);
    }

    #[test]
    fn dead_threshold_triggers_gc() {
        let d = tempfile::tempdir().unwrap();
        let store = DocTextStore::open(d.path()).unwrap();
        let mut rnd1 = String::new();
        let mut x = 0x9e3779b97f4a7c15u64;
        for _ in 0..200_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            rnd1.push(char::from(b'a' + (x % 26) as u8));
        }
        store.upsert(1, fingerprint_bytes(b"k3"), &rnd1).unwrap();
        let (_lf, live1, _, _) = store.stats();
        assert!(live1 > 50_000, "随机文本压缩后应仍有可观体积: {live1}");
        store.upsert(1, fingerprint_bytes(b"k4"), "tiny").unwrap();
        let (lf, _live, dead, gc_runs) = store.stats();
        assert_eq!(lf, 1);
        assert_eq!(dead, 0, "死文本多于活文本应已触发 GC/重写");
        assert!(gc_runs >= 1);
        assert_eq!(store.record_count(), 1);
    }

    #[test]
    fn sampled_fingerprint_stable_and_sensitive_to_head_mid_tail() {
        let d = tempfile::tempdir().unwrap();
        let make = |name: &str, patch: Option<usize>| {
            let p = d.path().join(name);
            let mut buf: Vec<u8> = (0..(1024 * 1024usize))
                .map(|i| (i.wrapping_mul(31) ^ (i >> 7)) as u8)
                .collect();
            if let Some(off) = patch {
                buf[off] ^= 0x5a;
            }
            std::fs::write(&p, &buf).unwrap();
            p
        };
        let base = make("base.bin", None);
        let copy = make("copy.bin", None);
        let f0 = fingerprint_path_sampled(&base).unwrap();
        assert_eq!(f0, fingerprint_path_sampled(&copy).unwrap(), "相同大文件副本指纹一致");
        assert_ne!(f0, fingerprint_path_sampled(&make("head.bin", Some(64))).unwrap());
        assert_ne!(
            f0,
            fingerprint_path_sampled(&make("mid.bin", Some(512 * 1024))).unwrap()
        );
        assert_ne!(
            f0,
            fingerprint_path_sampled(&make("tail.bin", Some(1024 * 1024 - 32))).unwrap()
        );
        // 小文件走整份读取分支，同样稳定。
        let small = d.path().join("small.txt");
        std::fs::write(&small, b"hello world").unwrap();
        assert_eq!(
            fingerprint_path_sampled(&small).unwrap(),
            fingerprint_path_sampled(&small).unwrap()
        );
    }
}