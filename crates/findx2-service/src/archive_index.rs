//! Archive entry catalog (`<index>.archive/`).
//!
//! P1 stores *entry names only* in a small tantivy index. The outer file stays
//! the search result; matching inner paths are attached to it. The catalog is
//! opt-in and built in the background from the file index, in a fresh
//! generation directory pointed to by `<index>.archive.json` (no rename over a
//! memory-mapped index).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use findx2_core::SearchEngine;
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, Occur, Query, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, STORED, STRING,
};
use tantivy::tokenizer::{LowerCaser, NgramTokenizer, TextAnalyzer};
use tantivy::{doc, Index, IndexReader, IndexWriter, TantivyDocument, Term};

use findx2_archive::{is_archive_name, list, MAX_ARCHIVE_BYTES, MAX_ENTRIES};

const SCHEMA_VERSION: u32 = 1;
const BUILD_BATCH: usize = 1024;
const NGRAM_TOKENIZER: &str = "archive_ngram";

#[derive(Clone, Copy)]
struct Fields {
    ngram: Field,
    path: Field,
    name: Field,
    volume: Field,
    frn: Field,
    size: Field,
    mtime: Field,
    is_dir: Field,
    encrypted: Field,
    format: Field,
}

fn build_schema() -> (Schema, Fields) {
    let mut sb = Schema::builder();
    let ngram_opts = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(NGRAM_TOKENIZER)
            .set_index_option(IndexRecordOption::WithFreqs),
    );
    let fields = Fields {
        ngram: sb.add_text_field("ngram", ngram_opts),
        path: sb.add_text_field("path", STORED),
        name: sb.add_text_field("name", STORED),
        volume: sb.add_text_field("volume", STRING | STORED),
        frn: sb.add_u64_field("frn", STORED),
        size: sb.add_u64_field("size", STORED),
        mtime: sb.add_u64_field("mtime", STORED),
        is_dir: sb.add_u64_field("is_dir", STORED),
        encrypted: sb.add_u64_field("encrypted", STORED),
        format: sb.add_text_field("format", STRING | STORED),
    };
    (sb.build(), fields)
}

fn register_tokenizer(index: &Index) {
    let tokenizer = NgramTokenizer::new(2, 3, false).expect("ngram 2..=3");
    let analyzer = TextAnalyzer::builder(tokenizer).filter(LowerCaser).build();
    index.tokenizers().register(NGRAM_TOKENIZER, analyzer);
}

fn fields_of(schema: &Schema) -> Result<Fields, String> {
    let f = |n: &str| {
        schema
            .get_field(n)
            .map_err(|_| format!("归档 schema 缺少字段 {n}"))
    };
    Ok(Fields {
        ngram: f("ngram")?,
        path: f("path")?,
        name: f("name")?,
        volume: f("volume")?,
        frn: f("frn")?,
        size: f("size")?,
        mtime: f("mtime")?,
        is_dir: f("is_dir")?,
        encrypted: f("encrypted")?,
        format: f("format")?,
    })
}

struct ArchiveIndex {
    reader: IndexReader,
    fields: Fields,
}

impl ArchiveIndex {
    fn open(dir: &Path) -> Result<Self, String> {
        let index = Index::open_in_dir(dir).map_err(|e| format!("打开归档索引失败: {e}"))?;
        register_tokenizer(&index);
        let fields = fields_of(&index.schema())?;
        let reader = index
            .reader()
            .map_err(|e| format!("归档 reader 失败: {e}"))?;
        Ok(Self { reader, fields })
    }

    /// Entry names/paths whose lowercased text contains every query term.
    fn search(&self, terms: &[String], limit: usize) -> Result<Vec<ArchiveGroup>, String> {
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let mut grams: Vec<String> = Vec::new();
        for term in terms {
            let chars: Vec<char> = term.chars().collect();
            if chars.len() < 2 {
                return Ok(Vec::new());
            }
            for n in 2..=3usize {
                for w in chars.windows(n) {
                    grams.push(w.iter().collect());
                }
            }
        }
        grams.sort();
        grams.dedup();
        if grams.is_empty() {
            return Ok(Vec::new());
        }
        let clauses: Vec<(Occur, Box<dyn Query>)> = grams
            .into_iter()
            .map(|g| {
                (
                    Occur::Must,
                    Box::new(TermQuery::new(
                        Term::from_field_text(self.fields.ngram, &g),
                        IndexRecordOption::WithFreqs,
                    )) as Box<dyn Query>,
                )
            })
            .collect();
        let query = BooleanQuery::new(clauses);
        let searcher = self.reader.searcher();
        let top = searcher
            .search(
                &query,
                &TopDocs::with_limit((limit * 12).max(48)).order_by_score(),
            )
            .map_err(|e| format!("归档查询失败: {e}"))?;
        let mut groups: Vec<ArchiveGroup> = Vec::new();
        let mut pos: HashMap<(String, u64), usize> = HashMap::new();
        for (_score, addr) in top {
            let Ok(doc) = searcher.doc::<TantivyDocument>(addr) else {
                continue;
            };
            let get_str = |field: Field| {
                doc.get_first(field)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            };
            let path = get_str(self.fields.path);
            let name = get_str(self.fields.name);
            let volume = get_str(self.fields.volume);
            let frn = doc
                .get_first(self.fields.frn)
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if volume.is_empty() || frn == 0 || path.is_empty() {
                continue;
            }
            let path_lc = path.to_lowercase();
            let name_lc = name.to_lowercase();
            if !terms
                .iter()
                .all(|t| path_lc.contains(t) || name_lc.contains(t))
            {
                continue;
            }
            let key = (volume.clone(), frn);
            let entry = ArchiveMatch {
                path,
                name,
                size: doc
                    .get_first(self.fields.size)
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                is_dir: doc
                    .get_first(self.fields.is_dir)
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    != 0,
            };
            if let Some(&i) = pos.get(&key) {
                groups[i].total = groups[i].total.saturating_add(1);
                if groups[i].matches.len() < 6 {
                    groups[i].matches.push(entry);
                }
            } else if groups.len() < limit {
                pos.insert(key, groups.len());
                groups.push(ArchiveGroup {
                    volume,
                    frn,
                    total: 1,
                    matches: vec![entry],
                });
            }
        }
        Ok(groups)
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct ArchiveMatch {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Clone, Debug)]
pub struct ArchiveGroup {
    pub volume: String,
    pub frn: u64,
    pub total: u32,
    pub matches: Vec<ArchiveMatch>,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Persisted {
    version: u32,
    enabled: bool,
    current: String,
    docs: u64,
    /// Archives scanned and entries/failures of the last completed build.
    #[serde(default)]
    archives: u64,
    #[serde(default)]
    failed: u64,
    /// 构建时文件索引的 build id；不匹配说明文件索引已重建。
    #[serde(default)]
    file_build_id: String,
    built_unix: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Off,
    Missing,
    Building,
    Ready,
    Stale,
    Failed,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Off => "off",
            State::Missing => "missing",
            State::Building => "building",
            State::Ready => "ready",
            State::Stale => "stale",
            State::Failed => "failed",
        }
    }
}

struct BuildState {
    epoch: u64,
    cancel: Arc<AtomicBool>,
    archives: AtomicU64,
    entries: AtomicU64,
    failed: AtomicU64,
}

struct Manager {
    index_bin: PathBuf,
    engine: Option<Arc<SearchEngine>>,
    index: Option<ArchiveIndex>,
    enabled: bool,
    state: State,
    docs: u64,
    archives: u64,
    failed: u64,
    detail: String,
    error: Option<String>,
    build: Option<Arc<BuildState>>,
    build_epoch: u64,
}

impl Manager {
    fn new() -> Self {
        Self {
            index_bin: PathBuf::new(),
            engine: None,
            index: None,
            enabled: false,
            state: State::Off,
            docs: 0,
            archives: 0,
            failed: 0,
            detail: String::new(),
            error: None,
            build: None,
            build_epoch: 0,
        }
    }
}

static HUB: OnceLock<Mutex<Manager>> = OnceLock::new();

fn hub() -> &'static Mutex<Manager> {
    HUB.get_or_init(|| Mutex::new(Manager::new()))
}

fn root_dir(index_bin: &Path) -> PathBuf {
    let mut s = index_bin.as_os_str().to_owned();
    s.push(".archive");
    PathBuf::from(s)
}

fn config_path(index_bin: &Path) -> PathBuf {
    let mut s = index_bin.as_os_str().to_owned();
    s.push(".archive.json");
    PathBuf::from(s)
}

fn read_config(index_bin: &Path) -> Persisted {
    std::fs::read(config_path(index_bin))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_config(index_bin: &Path, cfg: &Persisted) {
    let path = config_path(index_bin);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, serde_json::to_vec_pretty(cfg).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Startup: open the current generation (if any), clean older generations, and
/// auto-resume a build when the user had enabled the catalog.
pub fn init(index_bin: &Path, engine: Arc<SearchEngine>) {
    let cfg = read_config(index_bin);
    let root = root_dir(index_bin);
    let current = root.join(&cfg.current);
    let index = if cfg.enabled && !cfg.current.is_empty() && current.is_dir() {
        ArchiveIndex::open(&current).ok()
    } else {
        None
    };
    // Best-effort cleanup of older generations; keep the current one.
    if let Ok(rd) = std::fs::read_dir(&root) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if name.starts_with("gen-") && name != cfg.current {
                let _ = std::fs::remove_dir_all(ent.path());
            }
        }
    }
    let mut m = hub().lock().unwrap_or_else(|e| e.into_inner());
    m.index_bin = index_bin.to_path_buf();
    m.engine = Some(engine);
    m.enabled = cfg.enabled;
    m.index = index;
    m.docs = cfg.docs;
    m.archives = cfg.archives;
    m.failed = cfg.failed;
    m.build = None;
    if !cfg.enabled {
        m.state = State::Off;
        m.detail = String::new();
        m.error = None;
        return;
    }
    let current_build_id = findx2_core::build_id::id_of(index_bin);
    let build_matches = cfg.file_build_id.is_empty()
        || current_build_id.is_empty()
        || cfg.file_build_id == current_build_id;
    if m.index.is_some() && cfg.version == SCHEMA_VERSION && build_matches {
        m.state = State::Ready;
        m.detail = format!("{} 个条目", cfg.docs);
        m.error = None;
        if cfg.file_build_id.is_empty() && !current_build_id.is_empty() {
            let mut cfg = cfg;
            cfg.file_build_id = current_build_id;
            write_config(index_bin, &cfg);
        }
    } else if m.index.is_some() && cfg.version == SCHEMA_VERSION {
        m.state = State::Stale;
        m.detail = "文件索引已重建，需重扫压缩包".into();
        m.error = None;
        drop(m);
        let _ = start_build(true);
    } else {
        m.state = State::Missing;
        m.detail = "压缩包条目索引未建".into();
        m.error = None;
        drop(m);
        let _ = start_build(false);
    }
}

/// 文件索引重建/换入后调用：旧压缩包条目的外层 FRN 已不可信。
pub fn on_index_rebuilt(reason: &str) {
    let Ok(mut m) = hub().lock() else {
        return;
    };
    if m.index_bin.as_os_str().is_empty() || !m.enabled {
        return;
    }
    m.build_epoch = m.build_epoch.wrapping_add(1);
    if let Some(b) = m.build.take() {
        b.cancel.store(true, Ordering::Release);
    }
    m.state = State::Stale;
    m.detail = format!("{reason}，需重扫压缩包");
    m.error = None;
    let enabled = m.enabled;
    tracing::warn!("压缩包条目索引已标记过期：{reason}");
    drop(m);
    if enabled {
        let _ = start_build(true);
    }
}

/// 排除策略变更：标记过期，启用时后台重扫。
pub fn on_policy_changed() {
    let enabled = hub().lock().map(|m| m.enabled).unwrap_or(false);
    if !enabled {
        return;
    }
    on_index_rebuilt("排除规则已变更");
}

pub fn set_enabled(enabled: bool) -> Result<String, String> {
    {
        let mut m = hub().lock().map_err(|_| "归档管理器锁中毒".to_string())?;
        if m.index_bin.as_os_str().is_empty() {
            return Err("服务尚未加载索引".into());
        }
        m.enabled = enabled;
        let mut cfg = read_config(&m.index_bin);
        cfg.version = SCHEMA_VERSION;
        cfg.enabled = enabled;
        write_config(&m.index_bin, &cfg);
        if !enabled {
            if let Some(b) = m.build.take() {
                b.cancel.store(true, Ordering::Release);
            }
            m.state = State::Off;
            m.detail.clear();
            m.error = None;
            return Ok("已关闭压缩包条目索引".into());
        }
        if m.index.is_some() && m.state == State::Ready {
            return Ok("压缩包条目索引已启用".into());
        }
    };
    start_build(false)?;
    Ok("已开始建立压缩包条目索引".into())
}

pub fn start_build(_rebuild: bool) -> Result<String, String> {
    let (index_bin, engine, build) = {
        let mut m = hub().lock().map_err(|_| "归档管理器锁中毒".to_string())?;
        if m.index_bin.as_os_str().is_empty() {
            return Err("服务尚未加载索引".into());
        }
        if m.build.is_some() {
            return Err("压缩包条目索引正在构建".into());
        }
        let engine = m.engine.clone().ok_or("文件名索引尚未加载")?;
        m.build_epoch = m.build_epoch.wrapping_add(1);
        let epoch = m.build_epoch;
        let build = Arc::new(BuildState {
            epoch,
            cancel: Arc::new(AtomicBool::new(false)),
            archives: AtomicU64::new(0),
            entries: AtomicU64::new(0),
            failed: AtomicU64::new(0),
        });
        m.build = Some(build.clone());
        m.state = State::Building;
        m.detail = "正在扫描压缩包".into();
        m.error = None;
        m.enabled = true;
        (m.index_bin.clone(), engine, build)
    };
    // Persist the enabled intent immediately.
    {
        let g = hub().lock().ok();
        if let Some(g) = g {
            let mut cfg = read_config(&g.index_bin);
            cfg.version = SCHEMA_VERSION;
            cfg.enabled = true;
            write_config(&g.index_bin, &cfg);
        }
    }
    std::thread::Builder::new()
        .name("findx2-archive-build".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_build(&index_bin, &engine, &build)
            }))
            .unwrap_or_else(|_| Err("归档构建线程崩溃".to_string()));
            let mut m = hub().lock().unwrap_or_else(|e| e.into_inner());
            if m.build_epoch != build.epoch {
                // 已被新的构建/索引重建取代：丢弃旧结果，避免覆盖新状态。
                return;
            }
            m.build = None;
            match result {
                Ok((dir, docs, archives, failed)) => match ArchiveIndex::open(&dir) {
                    Ok(idx) => {
                        m.index = Some(idx);
                        m.docs = docs;
                        m.archives = archives;
                        m.failed = failed;
                        m.state = State::Ready;
                        m.detail = format!("{docs} 个条目");
                        m.error = None;
                        let mut cfg = read_config(&m.index_bin);
                        cfg.version = SCHEMA_VERSION;
                        cfg.enabled = true;
                        cfg.current = dir
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        cfg.docs = docs;
                        cfg.archives = archives;
                        cfg.failed = failed;
                        cfg.file_build_id = findx2_core::build_id::id_of(&m.index_bin);
                        cfg.built_unix = now_unix();
                        write_config(&m.index_bin, &cfg);
                        tracing::info!("压缩包条目索引完成：{docs} 条，{}", dir.display());
                    }
                    Err(e) => {
                        m.state = State::Failed;
                        m.error = Some(e.clone());
                        m.detail = format!("索引已建但打开失败：{e}");
                    }
                },
                Err(e) => {
                    m.state = State::Failed;
                    m.detail = e.clone();
                    m.error = Some(e);
                }
            }
        })
        .map_err(|e| format!("归档构建线程启动失败: {e}"))?;
    Ok("已开始建立压缩包条目索引".into())
}

fn run_build(
    index_bin: &Path,
    engine: &Arc<SearchEngine>,
    build: &Arc<BuildState>,
) -> Result<(PathBuf, u64, u64, u64), String> {
    let root = root_dir(index_bin);
    std::fs::create_dir_all(&root).map_err(|e| format!("创建归档目录失败: {e}"))?;
    let gen_name = format!("gen-{}", now_unix());
    let dir = root.join(&gen_name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建归档代目录失败: {e}"))?;
    let (schema, fields) = build_schema();
    let index = Index::create_in_dir(&dir, schema).map_err(|e| format!("创建归档索引失败: {e}"))?;
    register_tokenizer(&index);
    let mut writer: IndexWriter<TantivyDocument> = index
        .writer_with_num_threads(1, 64 << 20)
        .map_err(|e| format!("归档 writer 失败: {e}"))?;

    let (entry_len, volumes, policy) = {
        let g = engine.index_store();
        (
            g.entries.len(),
            findx2_content::build_vols(&g),
            findx2_content::compiled_policy_for_store(&g),
        )
    };
    let mut docs = 0u64;
    let mut since_commit = 0u64;
    let mut start = 0usize;
    while start < entry_len {
        if build.cancel.load(Ordering::Acquire) {
            drop(writer);
            let _ = std::fs::remove_dir_all(&dir);
            return Err("构建已取消".into());
        }
        let end = (start + BUILD_BATCH).min(entry_len);
        let batch: Vec<(u64, String, String, u64)> = {
            let g = engine.index_store();
            let mut out = Vec::new();
            for idx in start..end {
                let e = &g.entries[idx];
                if e.is_dir_entry() || e.is_deleted() || e.size == 0 || e.size > MAX_ARCHIVE_BYTES {
                    continue;
                }
                let Ok(name) = g.name_str(e) else {
                    continue;
                };
                if !is_archive_name(name) {
                    continue;
                }
                let Ok(path) = g.entry_display_path(idx) else {
                    continue;
                };
                if policy.is_excluded(&path, findx2_policy::Scope::Archive) {
                    continue;
                }
                let pl = path.to_lowercase();
                let mut best = 0usize;
                let mut slot = 0usize;
                for (i, (prefix, _)) in volumes.iter().enumerate() {
                    if !prefix.is_empty() && pl.starts_with(prefix) && prefix.len() >= best {
                        best = prefix.len();
                        slot = i;
                    }
                }
                if best == 0 || slot >= volumes.len() {
                    continue;
                }
                let frn = g.frns.get(idx).copied().unwrap_or(0);
                if frn == 0 {
                    continue;
                }
                out.push((frn, volumes[slot].1.clone(), path, e.size));
            }
            out
        };
        for (frn, volume, path, _size) in batch {
            if build.cancel.load(Ordering::Acquire) {
                drop(writer);
                let _ = std::fs::remove_dir_all(&dir);
                return Err("构建已取消".into());
            }
            build.archives.fetch_add(1, Ordering::Relaxed);
            let listing = match list(Path::new(&path), MAX_ENTRIES) {
                Ok(l) => l,
                Err(_) => {
                    build.failed.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            };
            for e in &listing.entries {
                if e.path.is_empty() {
                    continue;
                }
                let ngram = format!("{} {}", e.path.to_lowercase(), e.name.to_lowercase());
                writer
                    .add_document(doc!(
                        fields.ngram => ngram,
                        fields.path => e.path.clone(),
                        fields.name => e.name.clone(),
                        fields.volume => volume.clone(),
                        fields.frn => frn,
                        fields.size => e.size,
                        fields.mtime => e.mtime,
                        fields.is_dir => if e.is_dir { 1u64 } else { 0u64 },
                        fields.encrypted => if e.encrypted { 1u64 } else { 0u64 },
                        fields.format => listing.format.clone(),
                    ))
                    .map_err(|e| format!("写入归档条目失败: {e}"))?;
                docs += 1;
                since_commit += 1;
            }
            build.entries.store(docs, Ordering::Relaxed);
            if since_commit >= 10_000 {
                writer
                    .commit()
                    .map_err(|e| format!("提交归档索引失败: {e}"))?;
                since_commit = 0;
            }
        }
        start = end;
    }
    writer
        .commit()
        .map_err(|e| format!("提交归档索引失败: {e}"))?;
    drop(writer);
    Ok((
        dir,
        docs,
        build.archives.load(Ordering::Relaxed),
        build.failed.load(Ordering::Relaxed),
    ))
}

#[derive(Clone)]
pub struct ArchiveStatus {
    pub enabled: bool,
    pub state: &'static str,
    pub docs: u64,
    pub archives: u64,
    pub failed: u64,
    pub detail: String,
    pub error: Option<String>,
}

pub fn status() -> ArchiveStatus {
    let m = hub().lock().unwrap_or_else(|e| e.into_inner());
    let (archives, failed) = m
        .build
        .as_ref()
        .map(|b| {
            (
                b.archives.load(Ordering::Relaxed),
                b.failed.load(Ordering::Relaxed),
            )
        })
        .unwrap_or((m.archives, m.failed));
    let docs = m
        .build
        .as_ref()
        .map(|b| b.entries.load(Ordering::Relaxed))
        .unwrap_or(m.docs);
    ArchiveStatus {
        enabled: m.enabled,
        state: m.state.as_str(),
        docs,
        archives,
        failed,
        detail: m.detail.clone(),
        error: m.error.clone(),
    }
}

/// Search the entry catalog. `query` is the raw search box text; queries with
/// field predicates (`content:`, `ext:`, …) are ignored in P1.
pub fn search(query: &str, limit: usize) -> Vec<ArchiveGroup> {
    let raw = query.trim();
    if raw.is_empty() || raw.contains('|') || raw.contains('"') {
        return Vec::new();
    }
    // The GUI appends predicates such as `glob:0`/`ext:zip`; they describe the
    // outer file, not the inner entry. Ignore them for entry-name matching.
    // `content:` is a different search domain entirely.
    let lower = raw.to_ascii_lowercase();
    if lower.contains("content:") || lower.contains("utf8content:") {
        return Vec::new();
    }
    let terms: Vec<String> = raw
        .split_whitespace()
        .filter(|t| !t.contains(':'))
        .map(|t| t.trim_matches('"').to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if terms.is_empty() || terms.iter().any(|t| t.chars().count() < 2) {
        return Vec::new();
    }
    let m = hub().lock().unwrap_or_else(|e| e.into_inner());
    if !m.enabled || m.state != State::Ready {
        return Vec::new();
    }
    let Some(index) = m.index.as_ref() else {
        return Vec::new();
    };
    index.search(&terms, limit).unwrap_or_default()
}
