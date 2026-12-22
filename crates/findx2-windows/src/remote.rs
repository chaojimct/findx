//! W8 远程共享（SMB / WebDAV）只读扫描与增量刷新。
//!
//! - SMB 根：`\\server\share`（无 USN，按目录 mtime 轮询增量刷新）
//! - WebDAV 根：`http(s)://host/path`（纯 Rust `ureq`，PROPFIND Depth:1 + GET）
//! - 增量：缓存每个已列目录的签名（etag / lastmodified / 目录 mtime）；父目录
//!   列表给出的子目录签名未变时直接复用缓存子树，只 PROPFIND 变化目录。
//! - 限速：请求间最小间隔 `min_interval_ms`；并发 `max_parallel` 独立于本地卷。
//! - 不可达：返回错误并由调用方退避；构建的索引为独立文件，不阻塞本地卷。

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use findx2_core::{IndexBuilder, IndexStore, RawEntry};
use rayon::prelude::*;

use crate::edge::{adapt_remote_concurrency, ConcurrencyChoice};

/// 远程根类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteRoot {
    /// `\\server\share`（SMB / UNC）。
    Unc(String),
    /// `http(s)://host/path`（WebDAV）。
    WebDav(String),
}

impl RemoteRoot {
    pub fn parse(root: &str) -> Result<Self, String> {
        let r = root.trim();
        if r.starts_with("\\\\") {
            let norm = r.trim_end_matches('\\').to_string();
            if norm.is_empty() || norm == "\\" {
                return Err("SMB 根不能为空".into());
            }
            return Ok(Self::Unc(norm));
        }
        let lower = r.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            let norm = r.trim_end_matches('/').to_string();
            return Ok(Self::WebDav(norm));
        }
        Err(format!("不支持的远程根（需 \\\\server\\share 或 http(s)://）：{root}"))
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Unc(s) | Self::WebDav(s) => s,
        }
    }
}

/// 远程目录项（相对根的路径使用 `/` 分隔）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    /// 相对路径（不含根，无前导 `/`）。
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    /// 目录内容变化签名：etag / lastmodified / 目录 mtime。
    pub sig: String,
}

impl RemoteEntry {
    pub fn parent(&self) -> &str {
        match self.path.rfind('/') {
            Some(i) => &self.path[..i],
            None => "",
        }
    }
}

/// 远程目录列举源。
pub trait RemoteSource: Sync {
    /// 列举某目录的直接子项（`rel == ""` 为根）；返回值按名字排序。
    fn list_dir(&self, rel: &str) -> Result<Vec<RemoteEntry>, String>;
    /// 限速钩子（默认无）。
    fn throttle(&self) {}
}

/// SMB / UNC 源（也用于本地目录 fixture 测试）。
pub struct SmbSource {
    base: PathBuf,
}

impl SmbSource {
    pub fn new(root: &str) -> Self {
        Self { base: PathBuf::from(root) }
    }
    pub fn from_local_dir(dir: &Path) -> Self {
        Self { base: dir.to_path_buf() }
    }
    fn full(&self, rel: &str) -> PathBuf {
        if rel.is_empty() {
            self.base.clone()
        } else {
            let mut p = self.base.clone();
            for seg in rel.split('/') {
                p.push(seg);
            }
            p
        }
    }
    fn signature(meta: &std::fs::Metadata) -> String {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("mtime:{mtime}")
    }
}

impl RemoteSource for SmbSource {
    fn list_dir(&self, rel: &str) -> Result<Vec<RemoteEntry>, String> {
        let dir = self.full(rel);
        let rd = std::fs::read_dir(&dir).map_err(|e| format!("列举 {} 失败: {e}", dir.display()))?;
        let mut out = Vec::new();
        for ent in rd {
            let ent = ent.map_err(|e| format!("读目录项失败: {e}"))?;
            let name = ent.file_name().to_string_lossy().into_owned();
            let meta = ent
                .metadata()
                .map_err(|e| format!("读元数据 {} 失败: {e}", ent.path().display()))?;
            let is_dir = meta.is_dir();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let path = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            out.push(RemoteEntry {
                path,
                name,
                is_dir,
                size: if is_dir { 0 } else { meta.len() },
                mtime,
                sig: Self::signature(&meta),
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }
}

/// WebDAV 客户端（只读 PROPFIND / GET）。
pub struct WebDavSource {
    base: String,
    agent: ureq::Agent,
    min_interval: Duration,
    last_request: Mutex<Option<Instant>>,
    requests: AtomicUsize,
}

impl WebDavSource {
    pub fn new(base: &str, timeout: Duration, min_interval: Duration) -> Result<Self, String> {
        if timeout.is_zero() {
            return Err("timeout 必须 > 0".into());
        }
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(timeout)
            .timeout_read(timeout)
            .timeout_write(timeout)
            .build();
        Ok(Self {
            base: base.trim_end_matches('/').to_string(),
            agent,
            min_interval,
            last_request: Mutex::new(None),
            requests: AtomicUsize::new(0),
        })
    }

    pub fn request_count(&self) -> usize {
        self.requests.load(Ordering::Relaxed)
    }

    fn throttle_request(&self) {
        if self.min_interval.is_zero() {
            return;
        }
        let mut g = self.last_request.lock().unwrap();
        if let Some(prev) = *g {
            let elapsed = prev.elapsed();
            if elapsed < self.min_interval {
                std::thread::sleep(self.min_interval - elapsed);
            }
        }
        *g = Some(Instant::now());
    }

    fn url_for(&self, rel: &str) -> String {
        if rel.is_empty() {
            self.base.clone()
        } else {
            let encoded: Vec<String> = rel
                .split('/')
                .filter(|s| !s.is_empty())
                .map(percent_encode_segment)
                .collect();
            format!("{}/{}", self.base, encoded.join("/"))
        }
    }

    fn base_path(&self) -> String {
        let after_scheme = self.base.split_once("://").map(|(_, r)| r).unwrap_or(&self.base);
        let path = after_scheme.find('/').map(|i| &after_scheme[i..]).unwrap_or("/");
        path.trim_end_matches('/').to_string()
    }

    /// 发送 PROPFIND Depth:1，返回解析后的直接子项。
    fn propfind(&self, rel: &str) -> Result<(Vec<RemoteEntry>, Option<String>), String> {
        self.throttle_request();
        self.requests.fetch_add(1, Ordering::Relaxed);
        let url = self.url_for(rel);
        let body = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:allprop/></d:propfind>"#;
        let resp = self
            .agent
            .request("PROPFIND", &url)
            .set("Depth", "1")
            .set("Content-Type", "application/xml; charset=utf-8")
            .send_string(body)
            .map_err(|e| format!("PROPFIND {url} 失败: {e}"))?;
        let header_sig = resp
            .header("ETag")
            .or_else(|| resp.header("Last-Modified"))
            .map(|s| s.to_string());
        let mut text = String::new();
        resp.into_reader()
            .take(16 * 1024 * 1024)
            .read_to_string(&mut text)
            .map_err(|e| format!("读取 PROPFIND {url} 响应失败: {e}"))?;
        let base_path = self.base_path();
        let mut entries = parse_multistatus(&text, &base_path)?;
        // 服务器可能带前缀差异：剔除当前目录自身（以及根），只留直接子项。
        entries.retain(|e| !e.path.is_empty() && e.path != rel);
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok((entries, header_sig))
    }

    /// WebDAV GET：读取远程文件字节（用于预览/打开）。
    pub fn get(&self, rel: &str) -> Result<Vec<u8>, String> {
        self.throttle_request();
        self.requests.fetch_add(1, Ordering::Relaxed);
        let url = self.url_for(rel);
        let resp = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| format!("GET {url} 失败: {e}"))?;
        let mut buf = Vec::new();
        resp.into_reader()
            .take(64 * 1024 * 1024)
            .read_to_end(&mut buf)
            .map_err(|e| format!("读取 GET {url} 响应失败: {e}"))?;
        Ok(buf)
    }
}

impl RemoteSource for WebDavSource {
    fn list_dir(&self, rel: &str) -> Result<Vec<RemoteEntry>, String> {
        Ok(self.propfind(rel)?.0)
    }
    fn throttle(&self) {
        self.throttle_request();
    }
}

/// 解析 WebDAV multistatus XML，提取相对 `base_path` 的直接子项。
pub fn parse_multistatus(xml: &str, base_path: &str) -> Result<Vec<RemoteEntry>, String> {
    let base = base_path.trim_end_matches('/');
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(block) = take_element(rest, "response") {
        let (inner, after) = block;
        rest = after;
        let href_raw = element_text(inner, "href").unwrap_or_default();
        let href = percent_decode(href_raw.trim());
        // 转成 URL path 部分
        let path_part = if let Some(rest) = href.find("://").and_then(|i| href[i + 3..].find('/').map(|j| i + 3 + j)) {
            &href[rest..]
        } else {
            href.as_str()
        };
        let path_part = path_part.trim_end_matches('/');
        let rel_raw = if base.is_empty() {
            path_part.trim_start_matches('/')
        } else if let Some(stripped) = path_part.strip_prefix(base) {
            stripped.trim_start_matches('/')
        } else if path_part == base {
            ""
        } else {
            // 不在根路径下的响应忽略
            continue;
        };
        if rel_raw.is_empty() {
            continue; // 根自身
        }
        if rel_raw.split('/').any(|s| s == ".." || s.is_empty()) {
            continue;
        }
        let name = rel_raw.rsplit('/').next().unwrap_or(rel_raw).to_string();
        let is_dir = take_element(inner, "resourcetype")
            .map(|(raw, _)| raw.to_ascii_lowercase().contains("collection"))
            .unwrap_or(false);
        let size = element_text(inner, "getcontentlength")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let lastmod = element_text(inner, "getlastmodified").map(|s| s.trim().to_string());
        let etag = element_text(inner, "getetag")
            .map(|s| s.trim().trim_matches('"').to_string())
            .filter(|s| !s.is_empty());
        let mtime = lastmod.as_deref().map(parse_http_time).unwrap_or(0);
        let sig = etag
            .or_else(|| lastmod.clone())
            .unwrap_or_else(|| format!("mtime:{mtime}"));
        out.push(RemoteEntry {
            path: rel_raw.to_string(),
            name,
            is_dir,
            size,
            mtime,
            sig,
        });
    }
    Ok(out)
}

/// 提取 XML 中指定本地名的第一个元素内容（跳过命名空间前缀）。
fn take_element<'a>(xml: &'a str, local: &str) -> Option<(&'a str, &'a str)> {
    let bytes = xml.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let start = i;
        let mut j = i + 1;
        if j < bytes.len() && bytes[j] == b'/' {
            i = j + 1;
            continue;
        }
        while j < bytes.len() && !matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>') {
            j += 1;
        }
        let tag = &xml[start + 1..j];
        let tag_local = tag.rsplit(':').next().unwrap_or(tag);
        if tag_local.eq_ignore_ascii_case(local) {
            let content_start = xml[j..].find('>').map(|k| j + k + 1)?;
            // 找对应的闭合标签
            let mut depth = 1usize;
            let mut pos = content_start;
            while pos < bytes.len() {
                let Some(off) = xml[pos..].find('<') else { break };
                let lt = pos + off;
                let after = &xml[lt + 1..];
                if after.starts_with('/') {
                    let end = after.find('>')?;
                    let close_tag = &after[1..end];
                    let close_local = close_tag.trim().rsplit(':').next().unwrap_or(close_tag.trim());
                    if close_local.eq_ignore_ascii_case(local) {
                        depth -= 1;
                        if depth == 0 {
                            return Some((&xml[content_start..lt], &xml[lt + 1 + end + 1..]));
                        }
                    }
                    pos = lt + 1 + end + 1;
                } else {
                    let end = after.find('>')?;
                    let open = &after[..end];
                    let self_close = open.trim_end().ends_with('/');
                    let name = open.split_whitespace().next().unwrap_or("");
                    let open_local = name.rsplit(':').next().unwrap_or(name);
                    if open_local.eq_ignore_ascii_case(local) && !self_close {
                        depth += 1;
                    }
                    pos = lt + 1 + end + 1;
                }
            }
            return None;
        }
        i = j;
    }
    None
}

fn element_text(xml: &str, local: &str) -> Option<String> {
    take_element(xml, local).map(|(inner, _)| strip_tags(inner))
}

fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn percent_encode_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 解析 HTTP 日期（RFC 1123 / RFC 850 / asctime，常见 WebDAV 格式）。
pub fn parse_http_time(s: &str) -> u64 {
    // 优先 ISO8601: 2026-12-19T07:00:00Z
    let t = s.trim();
    if t.len() >= 19 && t.as_bytes().get(4) == Some(&b'-') && t.as_bytes().get(10) == Some(&b'T') {
        if let (Ok(y), Ok(mo), Ok(d)) = (t[0..4].parse::<i64>(), t[5..7].parse::<u32>(), t[8..10].parse::<u32>()) {
            let h = t[11..13].parse::<u32>().unwrap_or(0);
            let mi = t[14..16].parse::<u32>().unwrap_or(0);
            let se = t[17..19].parse::<u32>().unwrap_or(0);
            return civil_to_unix(y, mo, d, h, mi, se);
        }
    }
    // RFC 1123: Sat, 19 Dec 2026 07:00:00 GMT
    let parts: Vec<&str> = t.split_whitespace().collect();
    if parts.len() >= 5 {
        let d = parts[1].parse::<u32>().ok();
        let mo = month_num(parts[2]);
        let y = parts[3].parse::<i64>().ok();
        let hms: Vec<&str> = parts[4].split(':').collect();
        if let (Some(d), Some(mo), Some(y), 3) = (d, mo, y, hms.len()) {
            let h = hms[0].parse::<u32>().unwrap_or(0);
            let mi = hms[1].parse::<u32>().unwrap_or(0);
            let se = hms[2].parse::<u32>().unwrap_or(0);
            return civil_to_unix(y, mo, d, h, mi, se);
        }
    }
    0
}

fn month_num(s: &str) -> Option<u32> {
    let m = s.get(0..3)?.to_ascii_lowercase();
    Some(match m.as_str() {
        "jan" => 1, "feb" => 2, "mar" => 3, "apr" => 4, "may" => 5, "jun" => 6,
        "jul" => 7, "aug" => 8, "sep" => 9, "oct" => 10, "nov" => 11, "dec" => 12,
        _ => return None,
    })
}

fn civil_to_unix(y: i64, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> u64 {
    // Howard Hinnant days_from_civil
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let secs = days * 86400 + hh as i64 * 3600 + mm as i64 * 60 + ss as i64;
    secs.max(0) as u64
}

/// 同步缓存快照（落盘与 `<output>.remote.json`）。
#[derive(Debug, Default, Clone)]
pub struct RemoteSnapshot {
    pub root: String,
    pub entries: Vec<RemoteEntry>,
    /// 已列目录 -> 该目录自身的签名。
    pub dir_sigs: HashMap<String, String>,
}

impl RemoteSnapshot {
    pub fn to_json(&self) -> String {
        let entries: Vec<serde_json::Value> = self
            .entries
            .iter()
            .map(|e| {
                serde_json::json!({
                    "path": e.path, "name": e.name, "is_dir": e.is_dir,
                    "size": e.size, "mtime": e.mtime, "sig": e.sig
                })
            })
            .collect();
        let sigs: serde_json::Map<String, serde_json::Value> = self
            .dir_sigs
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        serde_json::json!({"root": self.root, "entries": entries, "dir_sigs": sigs}).to_string()
    }

    pub fn from_json(s: &str) -> Option<Self> {
        let v: serde_json::Value = serde_json::from_str(s).ok()?;
        let root = v.get("root")?.as_str()?.to_string();
        let mut entries = Vec::new();
        for e in v.get("entries")?.as_array()? {
            entries.push(RemoteEntry {
                path: e.get("path")?.as_str()?.to_string(),
                name: e.get("name")?.as_str()?.to_string(),
                is_dir: e.get("is_dir")?.as_bool()?,
                size: e.get("size")?.as_u64().unwrap_or(0),
                mtime: e.get("mtime")?.as_u64().unwrap_or(0),
                sig: e.get("sig")?.as_str().unwrap_or("").to_string(),
            });
        }
        let mut dir_sigs = HashMap::new();
        if let Some(obj) = v.get("dir_sigs").and_then(|x| x.as_object()) {
            for (k, val) in obj {
                if let Some(s) = val.as_str() {
                    dir_sigs.insert(k.clone(), s.to_string());
                }
            }
        }
        Some(Self { root, entries, dir_sigs })
    }
}

/// 远程同步选项。
#[derive(Debug, Clone)]
pub struct RemoteSyncOptions {
    pub timeout: Duration,
    /// 两次远程请求之间最小间隔（限速）。
    pub min_interval: Duration,
    /// 远程目录列举并发（独立于本地卷）。
    pub max_parallel: usize,
    pub max_entries: usize,
    pub max_depth: usize,
}

impl Default for RemoteSyncOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(20),
            min_interval: Duration::from_millis(0),
            max_parallel: 4,
            max_entries: 200_000,
            max_depth: 32,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct RemoteSyncStats {
    pub listed_dirs: usize,
    pub reused_dirs: usize,
    pub entries: usize,
}

/// 增量同步远程根。`cache` 为上次快照（root 不匹配时忽略）。
pub fn sync_remote(
    source: &dyn RemoteSource,
    root: &str,
    cache: Option<&RemoteSnapshot>,
    opts: &RemoteSyncOptions,
) -> Result<(RemoteSnapshot, RemoteSyncStats), String> {
    let cache = cache.filter(|c| c.root == root);
    let stats = Arc::new(Mutex::new(RemoteSyncStats::default()));
    let count = Arc::new(AtomicUsize::new(0));
    let sigs_lock = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(opts.max_parallel.max(1))
        .build()
        .map_err(|e| format!("创建远程扫描线程池失败: {e}"))?;
    let entries = pool.install(|| {
        scan_dir_par(
            source, cache, opts, &pool, "", None, 0, &stats, &count, &sigs_lock,
        )
    })?;
    let mut new_sigs: HashMap<String, String> = HashMap::new();
    for (k, v) in sigs_lock.lock().unwrap().drain(..) {
        new_sigs.insert(k, v);
    }
    let st = *stats.lock().unwrap();
    Ok((
        RemoteSnapshot { root: root.to_string(), entries, dir_sigs: new_sigs },
        st,
    ))
}

/// 远程目录递归列举：子目录通过线程池并行（并发度 `opts.max_parallel`，
/// 独立于本地卷线程池；限速在 RemoteSource 内按请求间隔执行）。
#[allow(clippy::too_many_arguments)]
fn scan_dir_par(
    source: &dyn RemoteSource,
    cache: Option<&RemoteSnapshot>,
    opts: &RemoteSyncOptions,
    pool: &rayon::ThreadPool,
    dir: &str,
    dir_sig: Option<&str>,
    depth: usize,
    stats: &Arc<Mutex<RemoteSyncStats>>,
    count: &Arc<AtomicUsize>,
    sigs_lock: &Arc<Mutex<Vec<(String, String)>>>,
) -> Result<Vec<RemoteEntry>, String> {
    if depth > opts.max_depth {
        return Err(format!("远程目录深度超过上限 {}（{dir}）", opts.max_depth));
    }
    if !dir.is_empty() {
        let unchanged = match (cache, dir_sig) {
            (Some(c), Some(s)) if !s.is_empty() => {
                c.dir_sigs.get(dir).is_some_and(|old| old == s)
            }
            _ => false,
        };
        if unchanged {
            let c = cache.unwrap();
            let prefix = format!("{dir}/");
            let reused: Vec<RemoteEntry> = c
                .entries
                .iter()
                .filter(|e| e.path.starts_with(&prefix))
                .cloned()
                .collect();
            // 保留子树内各目录签名，保证下次刷新仍可继续复用。
            {
                let mut sigs = sigs_lock.lock().unwrap();
                for (k, v) in &c.dir_sigs {
                    if k == dir || k.starts_with(&prefix) {
                        sigs.push((k.clone(), v.clone()));
                    }
                }
            }
            let mut st = stats.lock().unwrap();
            st.reused_dirs += 1;
            st.entries += reused.len();
            count.fetch_add(reused.len(), Ordering::Relaxed);
            return Ok(reused);
        }
    }
    let children = source.list_dir(dir)?;
    if !dir.is_empty() {
        if let Some(s) = dir_sig {
            sigs_lock.lock().unwrap().push((dir.to_string(), s.to_string()));
        }
        stats.lock().unwrap().listed_dirs += 1;
    }
    let total = count.fetch_add(children.len(), Ordering::Relaxed) + children.len();
    if total > opts.max_entries {
        return Err(format!("远程条目数超过上限 {}", opts.max_entries));
    }
    stats.lock().unwrap().entries += children.len();
    let sub_dirs: Vec<(String, String)> = children
        .iter()
        .filter(|e| e.is_dir)
        .map(|e| (e.path.clone(), e.sig.clone()))
        .collect();
    let mut out = children;
    if !sub_dirs.is_empty() {
        let subs: Vec<Result<Vec<RemoteEntry>, String>> = pool.install(|| {
            sub_dirs
                .par_iter()
                .map(|(p, sig)| {
                    scan_dir_par(
                        source, cache, opts, pool, p, Some(sig), depth + 1, stats, count,
                        sigs_lock,
                    )
                })
                .collect()
        });
        for r in subs {
            out.extend(r?);
        }
    }
    Ok(out)
}

/// W8 Samba/UNC 并发自适应：先测 1 路目录列举基准，再 4 路并发探测，
/// 全部成功且延迟未明显退化则 4 线程，否则 2/1 路，失败退回串行。
pub fn probe_smb_concurrency(source: &dyn RemoteSource) -> ConcurrencyChoice {
    let t0 = Instant::now();
    if source.list_dir("").is_err() {
        return ConcurrencyChoice { threads: 1, serial_fallback: true };
    }
    let base_ms = t0.elapsed().as_millis().max(1);
    let results: Vec<Result<u128, ()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let t = Instant::now();
                    match source.list_dir("") {
                        Ok(_) => Ok(t.elapsed().as_millis().max(1)),
                        Err(_) => Err(()),
                    }
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or(Err(()))).collect()
    });
    let mut samples = Vec::with_capacity(5);
    samples.push(Ok(base_ms));
    samples.extend(results);
    adapt_remote_concurrency(&samples)
}

/// 远程根可搜索引构建：同步快照 → 写入独立 index 文件 + `<output>.remote.json` 缓存。
/// 返回 `(entries, stats)`；失败时保留旧索引与旧缓存不动。
pub fn build_remote_index(
    root: &str,
    output: &Path,
    opts: &RemoteSyncOptions,
) -> Result<(RemoteSnapshot, RemoteSyncStats), String> {
    let parsed = RemoteRoot::parse(root)?;
    let cache_path = PathBuf::from(format!("{}.remote.json", output.display()));
    let cache = std::fs::read_to_string(&cache_path)
        .ok()
        .and_then(|s| RemoteSnapshot::from_json(&s));
    let mut opts = opts.clone();
    let (snapshot, stats) = match &parsed {
        RemoteRoot::Unc(path) => {
            let src = SmbSource::new(path);
            if opts.max_parallel > 1 {
                let choice = probe_smb_concurrency(&src);
                opts.max_parallel = choice.threads;
                if choice.serial_fallback {
                    eprintln!("SMB 并发探测失败/退化，回退串行扫描：{path}");
                }
            }
            sync_remote(&src, parsed.as_str(), cache.as_ref(), &opts)?
        }
        RemoteRoot::WebDav(url) => {
            let src = WebDavSource::new(url, opts.timeout, opts.min_interval)?;
            sync_remote(&src, parsed.as_str(), cache.as_ref(), &opts)?
        }
    };
    let _ = &opts;
    let store = build_store_from_snapshot(&parsed, &snapshot)?;
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建输出目录失败: {e}"))?;
        }
    }
    let layout = findx2_core::V6Layout::for_index(output);
    findx2_core::v6_save_full(&layout, &store).map_err(|e| format!("写入远程索引失败: {e}"))?;
    let tmp = PathBuf::from(format!("{}.tmp-{}", cache_path.display(), std::process::id()));
    std::fs::write(&tmp, snapshot.to_json()).map_err(|e| format!("写远程缓存失败: {e}"))?;
    std::fs::rename(&tmp, &cache_path).map_err(|e| format!("提交远程缓存失败: {e}"))?;
    Ok((snapshot, stats))
}

/// 把远程快照构建为 IndexStore（远端路径按原 URL / UNC 展示，可被 SearchEngine 搜索）。
pub fn build_store_from_snapshot(
    parsed: &RemoteRoot,
    snapshot: &RemoteSnapshot,
) -> Result<IndexStore, String> {
    let root = parsed.as_str().trim_end_matches(['/', '\\']);
    let mut entries: Vec<&RemoteEntry> = snapshot.entries.iter().collect();
    // 祖先目录必须在子项之前，保证 FRN 可解析；同层按路径稳定排序。
    entries.sort_by(|a, b| {
        let da = a.path.matches('/').count() + if a.is_dir { 1 } else { 0 };
        let db = b.path.matches('/').count() + if b.is_dir { 1 } else { 0 };
        (da, &a.path).cmp(&(db, &b.path))
    });
    let mut frn_of: HashMap<String, u64> = HashMap::new();
    frn_of.insert(String::new(), 1);
    let mut next = 2u64;
    // 父目录可能未出现在列表（异常服务器），补合成目录项。
    let mut dir_paths: BTreeMap<String, u64> = BTreeMap::new();
    for e in &snapshot.entries {
        if e.is_dir {
            let frn = *frn_of.entry(e.path.clone()).or_insert_with(|| {
                let v = next;
                next += 1;
                v
            });
            dir_paths.insert(e.path.clone(), frn);
        }
    }
    let mut dirs: Vec<RawEntry> = Vec::new();
    let mut files: Vec<RawEntry> = Vec::new();
    // 合成缺失父目录
    let mut all_dirs: BTreeMap<String, (u64, String)> = BTreeMap::new();
    all_dirs.insert(String::new(), (1, String::new()));
    for (p, frn) in &dir_paths {
        all_dirs.insert(p.clone(), (*frn, p.rsplit('/').next().unwrap_or(p).to_string()));
    }
    for e in &snapshot.entries {
        if e.is_dir {
            let mut ancestors: Vec<String> = Vec::new();
            let mut cur = e.parent().to_string();
            while !cur.is_empty() && !all_dirs.contains_key(&cur) {
                ancestors.push(cur.clone());
                cur = cur.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
            }
            for a in ancestors.into_iter().rev() {
                let frn = next;
                next += 1;
                let name = a.rsplit('/').next().unwrap_or(&a).to_string();
                all_dirs.insert(a, (frn, name));
            }
        }
    }
    let parent_frn = |rel: &str| -> u64 {
        let p = rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        if p.is_empty() {
            1
        } else {
            all_dirs.get(p).map(|(f, _)| *f).unwrap_or(1)
        }
    };
    for (p, (frn, name)) in &all_dirs {
        if p.is_empty() {
            dirs.push(RawEntry {
                file_id: *frn,
                file_id_128: None,
                parent_id: 0,
                name: String::new(),
                size: 0,
                allocated: 0,
                mtime: 0,
                ctime: 0,
                attrs: 0x10,
                is_dir: true,
            });
        } else {
            let mtime = snapshot
                .entries
                .iter()
                .find(|e| e.is_dir && &e.path == p)
                .map(|e| e.mtime)
                .unwrap_or(0);
            dirs.push(RawEntry {
                file_id: *frn,
                file_id_128: None,
                parent_id: parent_frn(p),
                name: name.clone(),
                size: 0,
                allocated: 0,
                mtime,
                ctime: mtime,
                attrs: 0x10,
                is_dir: true,
            });
        }
    }
    for e in &snapshot.entries {
        if e.is_dir {
            continue;
        }
        let frn = *frn_of.entry(e.path.clone()).or_insert_with(|| {
            let v = next;
            next += 1;
            v
        });
        files.push(RawEntry {
            file_id: frn,
            file_id_128: None,
            parent_id: parent_frn(&e.path),
            name: e.name.clone(),
            size: e.size,
            allocated: 0,
            mtime: e.mtime,
            ctime: e.mtime,
            attrs: 0x20,
            is_dir: false,
        });
    }
    let builder = IndexBuilder::new(0, 0, 0, 0).with_unix_volume(root.to_string(), root.to_string());
    builder
        .build_from_raw(files, dirs, true)
        .map_err(|e| format!("构建远程索引失败: {e}"))
}

/// X9：规范化远程相对路径（`/` 分隔、无前导分隔符、拒绝 `.` / `..` 穿越）。
pub fn normalize_remote_rel(rel: &str) -> Result<String, String> {
    let trimmed = rel.trim().replace('\\', "/");
    let trimmed = trimmed.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\0') {
            return Err(format!("非法远程相对路径：{rel}"));
        }
    }
    Ok(trimmed.to_string())
}

/// X9：把远程相对路径拼成可浏览 / 可打开的完整位置（SMB 用反斜杠，WebDAV 保留 URL）。
pub fn remote_display_path(root: &str, rel: &str) -> Result<String, String> {
    let parsed = RemoteRoot::parse(root)?;
    let rel = normalize_remote_rel(rel)?;
    Ok(match &parsed {
        RemoteRoot::Unc(base) => {
            if rel.is_empty() {
                base.trim_end_matches(['/', '\\']).to_string()
            } else {
                format!(
                    "{}\\{}",
                    base.trim_end_matches(['/', '\\']),
                    rel.replace('/', "\\")
                )
            }
        }
        RemoteRoot::WebDav(base) => {
            if rel.is_empty() {
                base.trim_end_matches('/').to_string()
            } else {
                let mut out = base.trim_end_matches('/').to_string();
                for seg in rel.split('/') {
                    out.push('/');
                    out.push_str(&x9_percent_encode_segment(seg));
                }
                out
            }
        }
    })
}

fn x9_percent_encode_segment(seg: &str) -> String {
    let mut out = String::new();
    for b in seg.bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// X9：按远程根类型构造扫描源（SMB / WebDAV）。
pub fn remote_source_for(
    root: &str,
    timeout: Duration,
    min_interval: Duration,
) -> Result<Box<dyn RemoteSource>, String> {
    let parsed = RemoteRoot::parse(root)?;
    Ok(match &parsed {
        RemoteRoot::Unc(path) => Box::new(SmbSource::new(path)),
        RemoteRoot::WebDav(url) => Box::new(WebDavSource::new(url, timeout, min_interval)?),
    })
}

/// X9：直接列举远程目录（浏览共享用，不走完整索引）。
pub fn list_remote_dir(
    root: &str,
    rel: &str,
    opts: &RemoteSyncOptions,
) -> Result<Vec<RemoteEntry>, String> {
    let rel = normalize_remote_rel(rel)?;
    let src = remote_source_for(root, opts.timeout, opts.min_interval)?;
    list_remote_dir_with(&*src, &rel)
}

/// X9：用已有扫描源列举目录（统一排序：目录在前、名称不区分大小写）。
pub fn list_remote_dir_with(
    src: &dyn RemoteSource,
    rel: &str,
) -> Result<Vec<RemoteEntry>, String> {
    let rel = normalize_remote_rel(rel)?;
    let mut items = src.list_dir(&rel)?;
    items.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(items)
}

fn read_capped_file(base: &Path, rel: &str, limit: usize) -> Result<Vec<u8>, String> {
    let mut full = base.to_path_buf();
    for seg in rel.split('/') {
        full.push(seg);
    }
    let file = std::fs::File::open(&full)
        .map_err(|e| format!("打开远程文件失败（{}）: {e}", full.display()))?;
    let meta = file.metadata().map_err(|e| format!("读取远程文件元数据失败: {e}"))?;
    if meta.is_dir() {
        return Err(format!("目标是目录，不能预览：{}", full.display()));
    }
    let mut buf = Vec::new();
    file.take(limit as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取远程文件失败: {e}"))?;
    Ok(buf)
}

/// X9：读取远程文件字节用于预览（最多 `max_bytes`；UNC 直接 read，WebDAV 走 GET）。
pub fn read_remote_file(
    root: &str,
    rel: &str,
    max_bytes: usize,
    opts: &RemoteSyncOptions,
) -> Result<Vec<u8>, String> {
    let parsed = RemoteRoot::parse(root)?;
    let rel = normalize_remote_rel(rel)?;
    if rel.is_empty() {
        return Err("不能把远程根目录当文件读取".into());
    }
    let limit = max_bytes.min(64 * 1024 * 1024);
    match &parsed {
        RemoteRoot::Unc(base) => read_capped_file(Path::new(base), &rel, limit),
        RemoteRoot::WebDav(url) => {
            let src = WebDavSource::new(url, opts.timeout, opts.min_interval)?;
            let mut buf = src.get(&rel)?;
            buf.truncate(limit);
            Ok(buf)
        }
    }
}

/// X9：用系统默认程序打开远程共享中的文件（先确认条目存在，避免对不存在路径弹错）。
pub fn open_remote_item(
    root: &str,
    rel: &str,
    opts: &RemoteSyncOptions,
) -> Result<String, String> {
    RemoteRoot::parse(root)?;
    let rel = normalize_remote_rel(rel)?;
    if rel.is_empty() {
        return Err("请指定要打开的文件".into());
    }
    let (parent, name) = match rel.rsplit_once('/') {
        Some((p, n)) => (p, n),
        None => ("", rel.as_str()),
    };
    let items = list_remote_dir(root, parent, opts)?;
    if !items.iter().any(|e| e.name == name) {
        return Err(format!("远程条目不存在：{rel}"));
    }
    let target = remote_display_path(root, &rel)?;
    #[cfg(windows)]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &target])
            .spawn()
            .map_err(|e| format!("启动系统打开程序失败: {e}"))?;
        Ok(target)
    }
    #[cfg(not(windows))]
    {
        let _ = opts;
        Err(format!("远程打开当前仅 Windows 构建提供：{target}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_roots_and_smb_sources_list_local_fixture() {
        assert_eq!(RemoteRoot::parse("\\\\srv\\share\\").unwrap(), RemoteRoot::Unc("\\\\srv\\share".into()));
        assert_eq!(RemoteRoot::parse("http://h/dav/").unwrap(), RemoteRoot::WebDav("http://h/dav".into()));
        assert!(RemoteRoot::parse("C:\\local").is_err());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::write(dir.path().join("a/b/one.txt"), b"one").unwrap();
        std::fs::create_dir_all(dir.path().join("keep")).unwrap();
        std::fs::write(dir.path().join("keep/k.txt"), b"k").unwrap();
        let src = SmbSource::from_local_dir(dir.path());
        let opts = RemoteSyncOptions { max_parallel: 1, ..Default::default() };
        let (snap1, st1) = sync_remote(&src, "\\\\fixture\\share", None, &opts).unwrap();
        assert_eq!(st1.listed_dirs, 3); // a, a/b, keep
        assert_eq!(st1.entries, 5);
        assert!(snap1.entries.iter().any(|e| e.path == "a/b/one.txt"));
        assert_eq!(snap1.dir_sigs.len(), 3);
        // 二次无变化刷新：结果逐条一致；Windows/SMB 目录 mtime 可能懒刷新一次，
        // 因此“零重列”的严格断言由下方可控签名 ManualSource 用例保证。
        let (snap2, st2) = sync_remote(&src, "\\\\fixture\\share", Some(&snap1), &opts).unwrap();
        assert!(st2.reused_dirs >= 1, "{st2:?}");
        assert_eq!(snap2.entries.len(), snap1.entries.len());
        let mut a1: Vec<&str> = snap1.entries.iter().map(|e| e.path.as_str()).collect();
        let mut a2: Vec<&str> = snap2.entries.iter().map(|e| e.path.as_str()).collect();
        a1.sort();
        a2.sort();
        assert_eq!(a1, a2);
    }

    /// 可控签名的内存目录源：精确验证增量复用 / 新增 / 删除逻辑，不依赖 OS 目录 mtime 延迟。
    struct ManualSource {
        dirs: Mutex<HashMap<String, Vec<RemoteEntry>>>,
        lists: AtomicUsize,
    }

    impl RemoteSource for ManualSource {
        fn list_dir(&self, rel: &str) -> Result<Vec<RemoteEntry>, String> {
            self.lists.fetch_add(1, Ordering::Relaxed);
            self.dirs
                .lock()
                .unwrap()
                .get(rel)
                .cloned()
                .ok_or_else(|| format!("no dir {rel}"))
        }
    }

    #[test]
    fn incremental_sync_reuses_unchanged_subtrees_and_drops_deleted() {
        let e = |path: &str, dir: bool, sig: &str| RemoteEntry {
            path: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            is_dir: dir,
            size: if dir { 0 } else { 3 },
            mtime: 1,
            sig: sig.into(),
        };
        let mut root_map: HashMap<String, Vec<RemoteEntry>> = HashMap::new();
        root_map.insert("".into(), vec![e("a", true, "a1"), e("keep", true, "k1")]);
        root_map.insert("a".into(), vec![e("a/sub", true, "s1")]);
        root_map.insert("a/sub".into(), vec![e("a/sub/one.txt", false, "m1")]);
        root_map.insert("keep".into(), vec![e("keep/k.txt", false, "m2")]);
        let src = ManualSource { dirs: Mutex::new(root_map), lists: AtomicUsize::new(0) };
        let opts = RemoteSyncOptions { max_parallel: 2, ..Default::default() };
        let (snap1, st1) = sync_remote(&src, "\\\\manual\\share", None, &opts).unwrap();
        assert_eq!(st1.listed_dirs, 3);
        assert_eq!(src.lists.load(Ordering::Relaxed), 4); // 根 + 3 子目录

        // keep 签名变化并新增文件；a 子树不变 → 复用（不再列 a 与 a/sub）。
        src.lists.store(0, Ordering::Relaxed);
        {
            let mut g = src.dirs.lock().unwrap();
            g.get_mut("").unwrap()[1].sig = "k2".into();
            g.get_mut("keep").unwrap().push(e("keep/new.txt", false, "m3"));
        }
        let (snap2, st2) = sync_remote(&src, "\\\\manual\\share", Some(&snap1), &opts).unwrap();
        assert_eq!(st2.listed_dirs, 1, "{st2:?}");
        assert_eq!(st2.reused_dirs, 1, "{st2:?}");
        assert_eq!(src.lists.load(Ordering::Relaxed), 2); // 根 + keep
        assert!(snap2.entries.iter().any(|x| x.path == "keep/new.txt"));
        assert!(snap2.entries.iter().any(|x| x.path == "a/sub/one.txt"));

        // 删除 new.txt 且 keep 签名再变 → 刷新后消失。
        src.lists.store(0, Ordering::Relaxed);
        {
            let mut g = src.dirs.lock().unwrap();
            g.get_mut("").unwrap()[1].sig = "k3".into();
            g.get_mut("keep").unwrap().pop();
        }
        let (snap3, _) = sync_remote(&src, "\\\\manual\\share", Some(&snap2), &opts).unwrap();
        assert!(!snap3.entries.iter().any(|x| x.path == "keep/new.txt"));
        assert!(snap3.entries.iter().any(|x| x.path == "keep/k.txt"));
    }

    #[test]
    fn smb_probe_reports_bounded_concurrency() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
        let src = SmbSource::from_local_dir(dir.path());
        let c = probe_smb_concurrency(&src);
        assert!((1..=4).contains(&c.threads));
    }

    #[test]
    fn multistatus_parse_and_http_time() {
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:">
 <d:response><d:href>/dav/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat></d:response>
 <d:response><d:href>/dav/docs/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getlastmodified>Sat, 19 Dec 2026 07:00:00 GMT</d:getlastmodified><d:getetag>"e1"</d:getetag></d:prop></d:propstat></d:response>
 <d:response><d:href>/dav/docs/%E6%B5%8B%E8%AF%95.txt</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>12</d:getcontentlength><d:getlastmodified>Sat, 19 Dec 2026 07:00:00 GMT</d:getlastmodified></d:prop></d:propstat></d:response>
</d:multistatus>"#;
        let es = parse_multistatus(xml, "/dav").unwrap();
        assert_eq!(es.len(), 2);
        assert_eq!(es[0].path, "docs");
        assert!(es[0].is_dir);
        assert_eq!(es[0].sig, "e1");
        assert_eq!(es[1].path, "docs/测试.txt");
        assert_eq!(es[1].size, 12);
        assert!(es[1].mtime > 1_700_000_000);
        assert_eq!(parse_http_time("2026-12-19T07:00:00Z"), parse_http_time("Sat, 19 Dec 2026 07:00:00 GMT"));
    }

    #[test]
    fn snapshot_json_roundtrip_and_store_paths() {
        let snap = RemoteSnapshot {
            root: "http://h/dav".into(),
            entries: vec![
                RemoteEntry { path: "docs".into(), name: "docs".into(), is_dir: true, size: 0, mtime: 10, sig: "e".into() },
                RemoteEntry { path: "docs/a.txt".into(), name: "a.txt".into(), is_dir: false, size: 3, mtime: 11, sig: "m".into() },
            ],
            dir_sigs: HashMap::from([("docs".to_string(), "e".to_string())]),
        };
        let back = RemoteSnapshot::from_json(&snap.to_json()).unwrap();
        assert_eq!(back.entries, snap.entries);
        assert_eq!(back.dir_sigs, snap.dir_sigs);
        let parsed = RemoteRoot::WebDav("http://h/dav".into());
        let store = build_store_from_snapshot(&parsed, &snap).unwrap();
        let hits: Vec<String> = (0..store.entry_count()).filter_map(|i| store.entry_display_path(i).ok()).collect();
        assert!(hits.iter().any(|p| p == "http://h/dav/docs/a.txt"), "{hits:?}");
    }

    #[test]
    fn x9_remote_browse_preview_and_open_validation() {
        // 路径规范化与展示路径
        assert_eq!(normalize_remote_rel("/docs/a b/报告.txt").unwrap(), "docs/a b/报告.txt");
        assert!(normalize_remote_rel("docs/../secrets").is_err());
        assert!(normalize_remote_rel("docs//a").is_err());
        assert_eq!(
            remote_display_path("\\\\srv\\share", "docs/a b.txt").unwrap(),
            "\\\\srv\\share\\docs\\a b.txt"
        );
        assert_eq!(
            remote_display_path("http://h/dav/", "docs/a b/报告.txt").unwrap(),
            "http://h/dav/docs/a%20b/%E6%8A%A5%E5%91%8A.txt"
        );

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/a.txt"), b"hello remote preview").unwrap();
        std::fs::write(dir.path().join("z.txt"), b"zz").unwrap();
        let src = SmbSource::from_local_dir(dir.path());
        let opts = RemoteSyncOptions { max_parallel: 1, ..Default::default() };
        let items = list_remote_dir_with(&src, "").unwrap();
        assert_eq!(items[0].name, "docs");
        assert!(items[0].is_dir);
        let docs = list_remote_dir_with(&src, "docs").unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].name, "a.txt");
        assert!(list_remote_dir_with(&src, "../x").is_err());
        let bytes = read_capped_file(dir.path(), "docs/a.txt", 5).unwrap();
        assert_eq!(bytes, b"hello");
        assert!(read_remote_file("C:\\not-a-remote", "docs/a.txt", 5, &opts).is_err());
        assert!(list_remote_dir("C:\\not-a-remote", "", &opts).is_err());
        // 打开不存在条目应拒绝，且不会启动任何进程；相对路径穿越也拒绝。
        assert!(open_remote_item("\\\\127.0.0.1\\no-such-share", "docs/missing.txt", &opts).is_err());
        assert!(open_remote_item("\\\\127.0.0.1\\no-such-share", "", &opts).is_err());
        assert!(open_remote_item("\\\\127.0.0.1\\no-such-share", "../x", &opts).is_err());
        assert!(read_capped_file(dir.path(), "docs", 5).is_err());
        assert!(read_capped_file(dir.path(), "docs/missing.txt", 5).is_err());
    }
}