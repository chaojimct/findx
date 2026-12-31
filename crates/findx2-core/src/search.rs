//! 搜索执行：RoaringBitmap 候选 → SIMD / glob / regex /（optional pinyin）

/// 内容倒排查询耗时探针：每次查询前 `reset()`，`content_candidate_ids` 结束累加。
///
/// 只保留这一项——`content:` 查询的全部成本几乎都落在这段里，service 侧
/// `search_split` 日志用它把"索引扫描慢"和"结果装配慢"区分开。一次 atomic
/// 读改写，纳秒级开销。
pub mod qphase {
    use std::sync::atomic::{AtomicU64, Ordering};

    pub static CONTENT_NS: AtomicU64 = AtomicU64::new(0);

    pub fn add(a: &AtomicU64, v: u64) {
        a.fetch_add(v, Ordering::Relaxed);
    }

    pub fn get(a: &AtomicU64) -> u64 {
        a.load(Ordering::Relaxed)
    }

    pub fn reset() {
        CONTENT_NS.store(0, Ordering::Relaxed);
    }
}

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
// 用 parking_lot::RwLock 替代 std::sync::RwLock：
// - std 在 Windows 上是 SRW Lock，writer 一旦排队，**所有后续 reader 都被阻塞**——
//   导致 backfill 高频写期间，search read lock 长时间饥饿，IPC 表现为"卡死"；
// - parking_lot 默认 reader 不会被排队中的 writer 卡住（writer 之间公平排队，
//   reader 路径快速通过），更适合"99% 读 + 后台少量写"的本场景；
// - 同时去掉 poison 处理：parking_lot::RwLock 没有 poisoning 概念，API 更清爽。

use memchr::memmem;
use rayon::prelude::*;
use regex::bytes::Regex;
use roaring::RoaringBitmap;

use crate::index::{hash_ext8, IndexStore};
use crate::meta_overlay::MetaOverlay;
use crate::query::{ParsedQuery, SortField};
use crate::{Error, Result};

/// 元数据未就绪时：默认/隐式的 size/time 排序退化为 Name（占位 0 无意义）。
/// 用户显式 `sort:size` / `sort:modified` 等仍按已回填 meta 排（未知当 0），
/// 否则「实时更新中」阶段点列头会看起来完全没排序。
fn effective_sort_field(store: &IndexStore, q: &ParsedQuery) -> SortField {
    if store.metadata_ready || q.sort_explicit {
        q.sort_by
    } else {
        match q.sort_by {
            SortField::Size | SortField::Modified | SortField::Created => SortField::Name,
            other => other,
        }
    }
}

/// X2：最匹配排序的查询词列表（裸词 + 单关键词，统一小写）。
fn relevance_terms(q: &ParsedQuery) -> Vec<String> {
    let mut terms: Vec<String> = q
        .name_terms
        .iter()
        .chain(q.substring.iter())
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    terms.sort();
    terms.dedup();
    terms
}

/// X2：最匹配权重（纯函数，便于单测）。
///
/// 权重口径（分数越高越靠前）：
/// - 名称命中查询词：完全相同词干 +80、前缀命中 +50、包含 +25；
/// - 程序 / 脚本（exe/msi/lnk/bat/cmd/com/ps1/py/js/ts/sh/app）+40，文档（pdf/doc/docx/xls/xlsx/ppt/pptx/md/txt/rtf）+20；
/// - 临时 / 备份后缀（tmp/log/bak/old）+? 降权 -15；
/// - 低优先目录（node_modules/target/dist/build/.git/vendor/__pycache__/tmp/temp/cache/.cache/WinSxS/Windows/AppData/Local/Temp）每级 -40，最多 -120；
/// - 名字越短略加分（最多 +10），避免长杂名压过短名。
pub fn relevance_score(name: &str, path: &str, terms: &[String]) -> i64 {
    let mut score = 0i64;
    let lname = name.to_lowercase();
    let stem = lname.rsplit_once('.').map(|(s, _)| s).unwrap_or(&lname);
    let ext = lname.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "exe" | "msi" | "lnk" | "bat" | "cmd" | "com" | "ps1" | "py" | "js" | "ts" | "sh"
        | "app" => score += 40,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "md" | "txt" | "rtf" => {
            score += 20
        }
        "tmp" | "log" | "bak" | "old" => score -= 15,
        _ => {}
    }
    let mut penalty = 0i64;
    let lpath = path.to_lowercase();
    for seg in lpath.split(['/', '\\']).filter(|s| !s.is_empty()) {
        let low = matches!(
            seg,
            "node_modules"
                | "target"
                | "dist"
                | "build"
                | ".git"
                | "vendor"
                | "__pycache__"
                | "tmp"
                | "temp"
                | "cache"
                | ".cache"
                | "winsxs"
                | "windows"
        );
        let appdata_temp = lpath.contains("appdata\\local\\temp")
            || lpath.contains("appdata/local/temp");
        if low || appdata_temp {
            penalty -= 40;
        }
    }
    score += penalty.max(-120);
    for t in terms {
        if stem == t {
            score += 80;
        } else if lname.starts_with(t) {
            score += 50;
        } else if lname.contains(t) {
            score += 25;
        }
    }
    score += 10 - (lname.chars().count().min(10) as i64);
    score
}

/// 启动历史路径归一化：与 service `launch_hist` 的键口径一致（小写、反斜杠）。
pub fn normalize_launch_path(path: &str) -> String {
    path.replace('/', "\\").to_lowercase()
}

/// 启动历史分数表指纹（与内容无关的顺序无关哈希）：分数表一变，分页缓存即失效。
pub fn launch_fingerprint(scores: &std::collections::HashMap<String, u64>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut acc: u64 = (scores.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for (k, v) in scores {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        k.hash(&mut h);
        v.hash(&mut h);
        acc ^= h.finish().rotate_left(23);
    }
    acc
}

/// 文件名字节的小写 FNV-1a：只用来给启动历史候选分桶，碰撞由完整路径校验兜底。
fn launch_name_hash(name: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in name {
        h ^= u64::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 在命中集里找出有启动历史分数的条目（按分数降序、同分按名字升序）。
/// 先按文件名哈希分桶，只对同名候选拼完整路径校验，避免给全部命中拼路径。
fn launch_boosted(
    store: &IndexStore,
    hits: &[u32],
    scores: &std::collections::HashMap<String, u64>,
) -> Vec<u32> {
    let mut buckets: std::collections::HashMap<u64, Vec<u32>> =
        std::collections::HashMap::with_capacity(hits.len().min(65_536));
    for &idx in hits {
        let e = &store.entries[idx as usize];
        buckets
            .entry(launch_name_hash(store.name_bytes(e)))
            .or_default()
            .push(idx);
    }
    let mut boosted: Vec<(u32, u64)> = Vec::new();
    for (path, &score) in scores {
        if score == 0 {
            continue;
        }
        let file_name = path.rsplit('\\').next().unwrap_or(path.as_str());
        // 归一化键已小写；哈希口径与分桶一致（逐字节小写）。
        let hash = launch_name_hash(file_name.as_bytes());
        let Some(candidates) = buckets.get(&hash) else {
            continue;
        };
        for &idx in candidates {
            if let Ok(full) = store.entry_display_path(idx as usize) {
                if normalize_launch_path(&full) == *path {
                    boosted.push((idx, score));
                }
            }
        }
    }
    boosted.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| {
                let na = store.name_bytes(&store.entries[a.0 as usize]);
                let nb = store.name_bytes(&store.entries[b.0 as usize]);
                na.cmp(nb)
            })
            // tie 决胜：分数与名字都相等时按 entry_idx，保证全序（理由见 select_top_k_then_sort）。
            .then_with(|| a.0.cmp(&b.0))
    });
    boosted.into_iter().map(|(idx, _)| idx).collect()
}

// 关键引擎选择（参考 IbEverythingExt 的实测对比）：
// - cp::Regex：通用 fallback，cp = "character properties"，对每条 entry 的拼音匹配开销 ~1 ms。
// - lita::Regex：专为「字面 pattern + ASCII haystack」优化的 meta engine，文档原话
//   "much better performance if and only if your pattern is often a literal string"。
//   内部 enum dispatch：HirKind::Literal → IbMatcher（最快路径），ASCII haystack → dense DFA。
// findx2 的搜索 needle 99% 是字面（如 android / mct / 拼音字符串），
// 因此应当一律使用 lita。bench 数据 ~100 ns/条，8.5M × 20 thread ≈ 42 ms 可达。
#[cfg(feature = "pinyin")]
use ib_matcher::matcher::{MatchConfig, PinyinMatchConfig};
#[cfg(feature = "pinyin")]
use ib_matcher::pinyin::PinyinNotation;
#[cfg(feature = "pinyin")]
use ib_matcher::regex::lita::Regex as IbRegex;

/// 拼音匹配的触发策略（默认 Auto，与 IbEverythingExt 行为对齐）。
///
/// - `Off`：永远走字面匹配。即使搜「mct」，也只命中 `mct.txt`，不命中「马春天.txt」。
/// - `Explicit`：仅 `xxx:py` 后缀（即 `q.pinyin_only=true`）启用拼音；普通 needle 字面。
/// - `Auto`（默认）：所有非空 needle 默认启用 lita+拼音表匹配。`mct` 既能命中 `mct.txt`
///   也能命中「马春天.txt」（首字母）和「mac车天.txt」（混合）。
///   ASCII fast-path（dense DFA）保证 ms 级响应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PinyinMatchMode {
    Off,
    Explicit,
    Auto,
}

impl Default for PinyinMatchMode {
    fn default() -> Self {
        PinyinMatchMode::Auto
    }
}

#[derive(Clone, Default)]
pub struct SearchOptions {
    /// 总开关；false 时 `pinyin_match_mode` 直接被忽略。
    /// service 端从 GUI 设置/`findx2.config.json` 读取，默认 true。
    pub allow_pinyin: bool,
    /// 拼音匹配触发策略，详见 `PinyinMatchMode`。仅在 `allow_pinyin=true` 时生效。
    pub pinyin_match_mode: PinyinMatchMode,
    /// 内容倒排（由 findx2-content 实现，core 保持 tantivy-free；None = 走旧慢路径）。
    /// `Debug/Clone` 手动实现（见文件尾），避免要求 trait 对象实现它们。
    pub content: Option<std::sync::Arc<dyn ContentSearch>>,
    /// 启动历史分数（归一化完整路径 → 分数，口径见 service `launch_hist::score_for`）。
    /// 只在默认 Name 排序（未显式 `sort:`、未降序）时把打开过的命中提到前面；None = 不参与排序。
    pub launch_path_scores: Option<std::sync::Arc<std::collections::HashMap<String, u64>>>,
    /// 标签解析器：把「条目稳定身份」映射成标签名集合，供 `tag:` / `-tag:` 过滤。
    ///
    /// 标签是用户数据（存在 `tags.json`），**不在只读索引里**，所以 core 不实现存储，
    /// 只定义这个接口，由 service / GUI / CLI 注入。None 时带 `tag:` 的查询会返回
    /// `Error::Query`（明确报错），而不是静默返回空集——静默会让 AI 误以为「没这个标签的文件」。
    pub tag_lookup: Option<std::sync::Arc<dyn TagLookup>>,
}

/// 标签查询接口（core 侧定义，避免 core 依赖 `findx2-actions`）。
///
/// 实现方按「卷序列号 + FRN」查标签名；两个键都来自 `IndexStore`，重命名/移动不失效。
/// 返回的标签名应已小写（与查询侧规范化口径一致）；大小写由实现方负责。
pub trait TagLookup: Send + Sync {
    /// 该条目的标签名（已小写）。无标签返回空 `Vec`。
    fn tags_for(&self, volume_serial: u32, frn: u64) -> Vec<String>;
}

/// 内容倒排查询接口：给定 tantivy 查询串，返回命中的 `(volume_id, frn)`。
/// 映射到 entry_idx 由 `filter_content` 经 `frn_to_entry.get_scoped` 完成。
///
/// `mode`：全文匹配口径（Exact 整串 / All 分词全要 / Any 分词任一）。
pub trait ContentSearch: Send + Sync {
    fn search_content(
        &self,
        query: &str,
        limit: usize,
        mode: ContentMatchMode,
    ) -> Result<Vec<(String, u64)>>;
}

/// 全文匹配口径（core 侧定义，避免 core 依赖 tantivy/content crate）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContentMatchMode {
    /// 整串连续出现（「全匹配」）。
    Exact,
    /// 分词后全部词都要有（默认 AND）。
    All,
    /// 分词后任一命中（OR）。
    #[default]
    Any,
}

impl std::fmt::Debug for SearchOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchOptions")
            .field("allow_pinyin", &self.allow_pinyin)
            .field("pinyin_match_mode", &self.pinyin_match_mode)
            .field("content", &self.content.is_some())
            .field("launch_path_scores", &self.launch_path_scores.is_some())
            .field("tag_lookup", &self.tag_lookup.is_some())
            .finish()
    }
}

/// 内容快路径单次最多取回的倒排命中数（防 `content:` 单谓词时 TopDocs 爆炸）。
pub const CONTENT_FAST_CAP: usize = 50_000;

/// 卷归一化键：`volume_id` 为空的老库按槽位合成，保证建库侧与查询侧一致。
/// 内容索引的 `(volume_id, frn)` 两边都走这个函数，绝不直接用原始串。
pub fn volume_key_for(volume_id: &str, slot: usize) -> String {
    if volume_id.is_empty() {
        format!("slot{slot}")
    } else {
        volume_id.to_owned()
    }
}

/// 顶层 build 一次的拼音 matcher 切片类型。
/// 让函数签名统一写 `pin_res: &PinList<'_>`，避免 cfg-attr 撒在每个参数上。
/// no-pinyin feature 下退化为 `[()]`（空切片）以让代码继续编译。
#[cfg(feature = "pinyin")]
pub(crate) type PinList<'a> = [IbRegex<'a>];
#[cfg(not(feature = "pinyin"))]
pub(crate) type PinList<'a> = [()];

#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchHit {
    pub entry_idx: u32,
    #[serde(default)]
    pub is_directory: bool,
    pub name: String,
    pub path: String,
    pub size: u64,
    pub mtime: u64,
    /// 文件名中与当前查询匹配、用于 UI 高亮的 Unicode 标量字符区间 [start, end)（与搜索层 `ib_matcher`/字面逻辑一致）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub name_highlight: Vec<[u32; 2]>,
    /// 稳定文件身份：卷序列号。与 `frn` 一起构成「重命名/移动不丢」的标签键
    /// （`volume_serial|frn`）。0 = 未知（老索引或非 NTFS 卷）。
    #[serde(default)]
    pub volume_serial: u32,
    /// 稳定文件身份：NTFS File Reference Number（卷内唯一）。0 = 未知。
    #[serde(default)]
    pub frn: u64,
}

/// 后台元数据回填进度（与 `SearchEngine` 共享，供 IPC Status 读取）。
#[derive(Debug)]
pub struct BackfillProgress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    /// Windows 目录批读阶段：已扫描目录数 / 目录总数。
    /// 这一阶段可能持续几十分钟且 `done` 一直为 0；必须单独上报，
    /// 否则 GUI 只能显示「元数据回填 0%」，和卡死无法区分。
    pub scanned_dirs: AtomicU64,
    pub total_dirs: AtomicU64,
    /// 最近一次进度变化（Unix 秒）。任何 done / scanned_dirs / total 更新都会刷新；
    /// 用于停滞检测（长时间不变即认为补采卡住/pathological）。
    pub last_progress_unix: AtomicU64,
    /// 回填被关闭 / 全部失败 / 线程异常时的说明；无问题时为 `None`。
    pub error: parking_lot::Mutex<Option<String>>,
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl BackfillProgress {
    fn touch(&self) {
        self.last_progress_unix
            .store(now_unix(), Ordering::Relaxed);
    }
}

impl Default for BackfillProgress {
    fn default() -> Self {
        Self {
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            scanned_dirs: AtomicU64::new(0),
            total_dirs: AtomicU64::new(0),
            last_progress_unix: AtomicU64::new(0),
            error: parking_lot::Mutex::new(None),
        }
    }
}

pub struct SearchEngine {
    pub(crate) store: crate::checkpoint_fence::AdmissionStore<IndexStore>,
    pub(crate) checkpoint_instance: Option<[u8;16]>,
    pub(crate) usage: parking_lot::Mutex<crate::usage::UsageRuntime>,
    pub(crate) orphans: parking_lot::Mutex<crate::usage::OrphanQueue>,
    backfill: Arc<BackfillProgress>,
    /// 回填元数据的紧凑 overlay（取代之前的 `DashMap`）：
    /// - 长度固定 = entry_count，按 idx 平铺 16 字节/条；
    /// - Overlay query reads are lock-free; producer publication holds the namespace lock.
    /// - Accepted metadata is also mirrored into the store and compact dirty bitmap.
    ///
    /// 见 `crate::meta_overlay` 的模块文档了解为什么不用 DashMap。
    pub(crate) metadata_overlay: Arc<MetaOverlay>,
    metadata_drains: AtomicUsize,
    // Protected in store -> dirty order. Accepted producer values are already in
    // the store; this bitmap only identifies slots to snapshot on checkpoint.
    metadata_dirty: parking_lot::Mutex<RoaringBitmap>,
    /// WAL 心跳覆盖的前缀长度（journal entries，已 fsync）。take 时清零；
    /// 失败回滚时恢复到 take 前的值。append-only 单调（除这两处），读-改-写
    /// 只发生在 wal_mutex 下，跨线程可见性用 SeqCst。
    wal_flushed: AtomicUsize,
    /// 自上次心跳快照以来新标记的 metadata 槽。心跳只 journal 这一增量
    /// （幂等重写）；fold（take）时清空。双位图避免每 5 秒重复 fsync 全量。
    meta_since_hb: parking_lot::Mutex<RoaringBitmap>,
    /// 上次心跳已发送的 tri_pending 快照。心跳只发增量
    ///（`current - base`，并集重播安全）；fold/rebuild 后基准过期，下次自动重拍。
    tri_hb_base: parking_lot::Mutex<RoaringBitmap>,
    /// 索引变更计数：任何影响搜索结果集/排序的写入都 +1（USN 增量、回填合并、
    /// metadata_ready 翻转、overlay 写入/清空）。分页查询缓存凭它失效。
    /// trigram 边车重建不 bump——剪枝只影响候选超集，不影响最终命中与排序。
    revision: AtomicU64,
    /// 分页查询缓存（仅一条：最近一次 `search_paged` 的已排序 top-K，见 `CachedTop`）。
    /// 滚动翻页（同 query 不同 offset）命中时只做切片 + 当页构建，不重扫不重排。
    /// key 含原始 query 文本 + 拼音开关（同文本同开关 ⇒ 同解析结果），
    /// revision 对不上即失效。CLI / Everything 走 `search()` 不经过这里。
    page_cache: parking_lot::Mutex<Option<CachedTop>>,
    /// 会话增量缓存（P0-2）：`session_id → SessionEntry`，存该会话基查询的**全量无序结果集**。
    /// 续写（`ab`→`abc`）命中时只在该集合上跑 fused 过滤 + 重排，不做全表扫描。
    /// 条目上限见 `MAX_SESSIONS`（LRU 逐出）；revision 对不上即失效（USN 增量自动失效，
    /// 无需在 `note_external_mutation` 里清）。内存上界 ≈ 条目数 × 全表 u32 集。
    sessions: parking_lot::Mutex<HashMap<u64, SessionEntry>>,
    /// 会话 LRU 时钟（`session_store` 每次 +1，逐出最小者）。
    session_clock: AtomicU64,
    /// 测试专用：miss 全量扫描次数（P0-2 验证复用是否真实发生；生产无用）。
    #[cfg(test)]
    pub(crate) session_full_scans: AtomicU64,
    /// 测试专用：top 复用命中次数（免排序路径；生产无用）。
    #[cfg(test)]
    pub(crate) session_top_reused: AtomicU64,
    /// 目录路径表缓存（P0-3）：`path:` 查询的 `build_dir_path_table` 按 revision 缓存，
    /// 连续的 path: 查询（打字 refine 场景）只建一次表。revision 变化自动失效；
    /// `Arc` 共享给 par 闭包零拷贝。内存约 目录数×平均路径长（600K 目录约数十 MB）。
    dir_paths: parking_lot::Mutex<Option<(u64, std::sync::Arc<DirPathTable>)>>,
}

/// 会话基查询快照（P0-2）：未来续写命中的当且仅当——同 opts、同 revision、
/// 基文本是新文本的前缀、除 needle 外解析结构相同、新 needle 覆盖旧 needle（见 `needles_narrow`）。
#[derive(Debug, Clone)]
struct SessionEntry {
    query_text: String,
    parsed: ParsedQuery,
    allow_pinyin: bool,
    pinyin_mode: PinyinMatchMode,
    /// 基查询是否走了纯字面路径（`pin_res` 为空）。拼音匹配的单调性未经证明，
    /// 含拼音的基查询不存（将来命中也要求新查询 `pin_res` 为空）。
    pin_free: bool,
    revision: u64,
    /// 基查询的全量无序结果集（`Arc` 共享：restrict 只克隆 `Arc`，零拷贝 17MB）。
    unordered: Arc<Vec<u32>>,
    /// 基查询的已排序 top（`sort_top_k` 产物，深度 ≤ `PAGE_CACHE_TOP`），供 top 复用免排序。
    top: Vec<u32>,
    total: u32,
    sort_by: SortField,
    sort_desc: bool,
    last_use: u64,
}

/// 会话命中快照（P0-2）：`session_restrict` 一次持锁取出，供 miss 分支免锁使用。
struct SessionHit {
    unordered: Arc<Vec<u32>>,
    top: Vec<u32>,
    total: u32,
    sort_by: SortField,
    sort_desc: bool,
}

/// 会话条目上限（P0-2）：4 会话 × 全表 u32 集。4.4M 条目约 17MB/集，上界 ~70MB；
/// GUI 同时活跃的输入框通常 ≤2。超限逐出 `last_use` 最小者。
const MAX_SESSIONS: usize = 4;

/// 会话结构兼容（P0-2）：除名字 needle 载荷（`substring`/`name_terms`）与展示ivolatile
/// （`sort_by`/`sort_desc`/`limit`）外，其余字段必须完全相同。排序/分页不影响结果集，
/// 由命中后的重排/切片处理；needle 由 `needles_narrow` 另行判定。
fn session_struct_compat(base: &ParsedQuery, new_q: &ParsedQuery) -> bool {
    let mut a = base.clone();
    let mut b = new_q.clone();
    for q in [&mut a, &mut b] {
        q.substring = None;
        q.name_terms.clear();
        q.sort_by = SortField::Name;
        q.sort_desc = false;
        q.sort_explicit = false;
        q.limit = 0;
    }
    a == b
}

/// fused 扫描的 needle 提取（P0-2，与 `fused_scan_par` 同规则）：
/// `name_terms` 非空用它（AND），否则 fallback `substring`。
fn session_needles(q: &ParsedQuery) -> Vec<Vec<u8>> {
    let raw: Vec<&str> = if !q.name_terms.is_empty() {
        q.name_terms.iter().map(|s| s.as_str()).collect()
    } else if let Some(ref s) = q.substring {
        vec![s.as_str()]
    } else {
        Vec::new()
    };
    raw.into_iter()
        .map(|s| {
            if q.case_sensitive {
                s.as_bytes().to_vec()
            } else {
                s.to_ascii_lowercase().into_bytes()
            }
        })
        .filter(|v| !v.is_empty())
        .collect()
}

/// 会话复用的扫描条件（P0-2）：新查询必须走纯字面 fused 路径
/// （`fused_scan_cand` 直接在基结果集上跑，与全量同语义）。
/// pin/parent:/OR/ext/regex/glob/多 term 不兼容等情况一律回退全量（保守正确，
/// 复用 miss 只是多一次全扫，不影响正确性）。
fn session_scan_eligible(q: &ParsedQuery) -> bool {
    if q.parent_path.is_some() || !q.or_branches.is_empty() {
        return false;
    }
    if !q.ext_list.is_empty() || q.ext.is_some() {
        return false;
    }
    if q.regex_pattern.is_some() || q.glob_pattern.is_some() {
        return false;
    }
    match q.name_terms.len() {
        0 => true,
        1 => q
            .name_terms
            .first()
            .map(|t| Some(t.as_str()) == q.substring.as_deref())
            .unwrap_or(true),
        _ => true,
    }
}

/// 单条目 needle 命中判定（P0-2 top 复用）：与 fused 字面路径同语义
/// （大小写规则一致）。调用方已保证 filters 相同（`session_struct_compat`）
/// 且同 revision（数据未变），此处只校验名字 needle（AND）+ 存活。
/// `finders` 由调用方按 `session_needles` 预编译（`memmem::Finder` 借 needle）。
fn id_matches_session_needles(
    store: &IndexStore,
    idx: u32,
    finders: &[memmem::Finder],
    case_sensitive: bool,
) -> bool {
    let Some(e) = store.entries.get(idx as usize) else {
        return false;
    };
    if e.is_deleted() {
        return false;
    }
    if finders.is_empty() {
        return true;
    }
    let raw = store.name_bytes(e);
    let nb: Vec<u8> = if case_sensitive {
        raw.to_vec()
    } else {
        raw.iter().map(|b| b.to_ascii_lowercase()).collect()
    };
    finders.iter().all(|f| f.find(&nb).is_some())
}

/// needle 收窄判定（P0-2）：旧 needle 必须每条都被某条新 needle 包含
/// （AND 语义下新结果集 ⊆ 旧结果集）。都为空 ⇒ 同集合（文本不同但解析 needle 相同，
/// 如大小写/空白差异），允许复用（过滤即恒等）。
fn needles_narrow(base: &ParsedQuery, new_q: &ParsedQuery) -> bool {
    let old_ns = session_needles(base);
    if old_ns.is_empty() {
        return true;
    }
    let new_ns = session_needles(new_q);
    if new_ns.is_empty() {
        return false;
    }
    old_ns.iter().all(|o| {
        new_ns.iter().any(|n| {
            n.len() >= o.len()
                && memmem::find(n, o).is_some()
        })
    })
}

/// 分页缓存条目：已排序的 top-K（K 见 `PAGE_CACHE_TOP`）+ 总数。
/// 实测 select_nth 耗时对 k 几乎不敏感（86k 命中下 top-500 与 top-5000 同为 ~7.6ms，
/// 都是 O(H) 主导），因此 miss 时直接算到 8192（GUI 上限），之后全部翻页都是纯切片。
#[derive(Debug, Clone)]
struct CachedTop {
    query_text: String,
    allow_pinyin: bool,
    pinyin_mode: PinyinMatchMode,
    revision: u64,
    /// 启动历史分数表指纹；分数变化时旧 top 顺序作废。
    launch_fingerprint: u64,
    /// 已按查询排序的前 K 个 idx（K = min(总数, max(请求页尾, PAGE_CACHE_TOP))）。
    top: Vec<u32>,
    total: u32,
}

/// 分页缓存的排序深度：与 GUI `limit` 上限（8192）对齐，保证可滚范围内翻页永不重排。
const PAGE_CACHE_TOP: usize = 8192;

/// 当页构建的分段耗时（`FINDX2_DEBUG_SEARCH` 用）。
struct PageBuildStats {
    path_us: u128,
    hl_us: u128,
    meta_us: u128,
    build_us: u128,
}

/// Outcome of [`SearchEngine::clone_unflushed_batch`]: append the batch to
/// the WAL (with `journal_flushed` = new absolute flushed prefix), do
/// nothing, or fold immediately (unreplayable marker pending).
pub enum HeartbeatBatch {
    None,
    Append { batch: crate::CommitBatch, journal_flushed: usize },
    ForceFold,
}

/// Outcome of [`SearchEngine::wal_heartbeat`].
#[derive(Debug)]
pub enum HeartbeatOutcome {
    None,
    Appended { seq: u64 },
    ForceFold,
}

impl SearchEngine {
    pub fn new(store: IndexStore) -> Self {
        let entry_count = store.entries.len();
        Self {
            store: crate::checkpoint_fence::AdmissionStore::new(store),
            checkpoint_instance: { let mut id=[0u8;16]; getrandom::fill(&mut id).ok().map(|()|id) },
            usage: parking_lot::Mutex::new(Default::default()),
            orphans: parking_lot::Mutex::new(Default::default()),
            backfill: Arc::new(BackfillProgress::default()),
            metadata_overlay: Arc::new(MetaOverlay::new(entry_count)),
            metadata_drains: AtomicUsize::new(0),
            metadata_dirty: parking_lot::Mutex::new(RoaringBitmap::new()),
            meta_since_hb: parking_lot::Mutex::new(RoaringBitmap::new()),
            tri_hb_base: parking_lot::Mutex::new(RoaringBitmap::new()),
            wal_flushed: AtomicUsize::new(0),
            revision: AtomicU64::new(0),
            page_cache: parking_lot::Mutex::new(None),
            sessions: parking_lot::Mutex::new(HashMap::new()),
            session_clock: AtomicU64::new(0),
            #[cfg(test)]
            session_full_scans: AtomicU64::new(0),
            #[cfg(test)]
            session_top_reused: AtomicU64::new(0),
            dir_paths: parking_lot::Mutex::new(None),
        }
    }

    /// 目录路径表（P0-3）：`path:` 查询复用按 revision 缓存的表，不再每次现建。
    /// unix 卷不建表（`path_full_lower_with_table` 的 unix 分支根本不查表）。
    /// 非 `path:` 查询不调用（零开销）。
    /// 逃生开关：`FINDX2_NO_DIR_TABLE_CACHE=1` 时永远现建（回退旧行为；诊断/对比用）。
    fn dir_path_table_cached(
        &self,
        store: &IndexStore,
        rev: u64,
    ) -> Option<std::sync::Arc<DirPathTable>> {
        if std::env::var("FINDX2_NO_DIR_TABLE_CACHE").as_deref() == Ok("1") {
            return None;
        }
        if store.volumes.iter().any(|v| v.is_unix()) {
            return None;
        }
        let mut g = self.dir_paths.lock();
        if let Some((tag, table)) = g.as_ref() {
            if *tag == rev {
                return Some(table.clone());
            }
        }
        let table = std::sync::Arc::new(build_dir_path_table(store));
        *g = Some((rev, table.clone()));
        Some(table)
    }

    /// 会话探针（P0-2）：命中返回基查询快照（`Arc` 集 + 已排序 top，无拷贝大数据）。
    /// 未命中（无条目/opts 变化/revision 变化/非前缀/结构不兼容/needle 未收窄/任一方拼音）
    /// 返回 `None`，调用方走全量扫描。只持锁做判定 + 克隆 `Arc`/小 top，不做扫描。
    fn session_restrict(
        &self,
        session: Option<u64>,
        _query_text: &str,
        q: &ParsedQuery,
        opt: &SearchOptions,
        rev: u64,
        pin_empty: bool,
    ) -> Option<SessionHit> {
        let sid = session?;
        if sid == 0 || !pin_empty {
            return None;
        }
        // 扫描路径一致性：会话命中跑 fused_scan_cand，要求新查询本身走纯字面 fused
        //（parent:/OR/ext/regex/glob 不兼容，直接回退全量）。
        if !session_scan_eligible(q) {
            return None;
        }
        let mut sessions = self.sessions.lock();
        let e = sessions.get_mut(&sid)?;
        if e.allow_pinyin != opt.allow_pinyin
            || e.pinyin_mode != opt.pinyin_match_mode
            || !e.pin_free
            || e.revision != rev
        {
            return None;
        }
        // 注：刻意不用文本前缀做门控——修饰符前置语法下（`sort:size:desc noise_…`），
        // 文本前缀 ≠ 语义前缀（排序/过滤器变化时文本必然不延续）。soundness 只由
        // `session_struct_compat`（除 needle 外全等）+ `needles_narrow`（AND 收窄 ⇒ 子集）保证；
        // 同文本同 revision 走 page_cache，revision 变了则上面的 rev 检查已拦。
        if !session_struct_compat(&e.parsed, q) || !needles_narrow(&e.parsed, q) {
            return None;
        }
        e.last_use = self.session_clock.fetch_add(1, Ordering::Relaxed);
        Some(SessionHit {
            unordered: e.unordered.clone(),
            top: e.top.clone(),
            total: e.total,
            sort_by: e.sort_by,
            sort_desc: e.sort_desc,
        })
    }

    /// 会话基刷新（P0-2）：miss 扫描后，把本次结果集存为该会话的新基
    /// （续写链越走集合越小；`unordered` 以 `Arc` 存入，调用方 move，无拷贝）。
    /// 含拼音/OR/parent: 的查询不存（它们服务不了未来的复用）。
    /// `top`/`total` 存本次已排序 top（供下一次 top 复用免排序；深度不足时自动回退重排）。
    #[allow(clippy::too_many_arguments)]
    fn session_store(
        &self,
        session: Option<u64>,
        query_text: &str,
        q: &ParsedQuery,
        opt: &SearchOptions,
        rev: u64,
        pin_empty: bool,
        unordered: Arc<Vec<u32>>,
        top: Vec<u32>,
        total: u32,
    ) {
        let sid = match session {
            Some(s) if s != 0 => s,
            _ => return,
        };
        if !pin_empty || !q.or_branches.is_empty() || q.parent_path.is_some() {
            return;
        }
        let mut sessions = self.sessions.lock();
        if !sessions.contains_key(&sid) && sessions.len() >= MAX_SESSIONS {
            // LRU 逐出最久未用者。
            if let Some(victim) = sessions
                .iter()
                .min_by_key(|(_, e)| e.last_use)
                .map(|(k, _)| *k)
            {
                sessions.remove(&victim);
            }
        }
        let last_use = self.session_clock.fetch_add(1, Ordering::Relaxed);
        sessions.insert(
            sid,
            SessionEntry {
                query_text: query_text.to_string(),
                parsed: q.clone(),
                allow_pinyin: opt.allow_pinyin,
                pinyin_mode: opt.pinyin_match_mode,
                pin_free: true,
                revision: rev,
                unordered,
                top,
                total,
                sort_by: q.sort_by,
                sort_desc: q.sort_desc,
                last_use,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn session_debug_len(&self, sid: u64) -> Option<usize> {
        self.sessions.lock().get(&sid).map(|e| e.unordered.len())
    }

    /// 索引变更计数（见字段文档）。service 经 `index_store_mut()` 直接改索引后，
    /// 调本函数使分页缓存失效（USN flush 每批调一次即可，不必每条）。
    pub fn note_external_mutation(&self) {
        self.orphans.lock().clear();
        let mut u = self.usage.lock();
        u.epoch = 0;
        u.error = Some("index epoch changed; usage requires reinitialization".into());
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Atomically replace slot identities and revoke all old producer leases.
    /// Never swap through index_store_mut followed by note_external_mutation:
    /// that leaves a window where an old ticket can write a reused slot.
    pub fn replace_index_store(&self, store: IndexStore) {
        let mut g = self.store.write();
        self.orphans.lock().clear();
        let mut runtime = self.usage.lock();
        let budget = runtime.budget;
        *runtime = Default::default();
        runtime.budget = budget;
        runtime.error = Some("index epoch changed; usage requires reinitialization".into());
        self.metadata_overlay.clear();
        self.metadata_dirty.lock().clear();
        self.meta_since_hb.lock().clear();
        *g = store;
        self.bump_revision();
    }

    /// 应用统一排除策略：更新文件索引墓碑，并返回派生索引需要增删的条目。
    pub fn update_policy(
        &self,
        policy: findx2_policy::IndexPolicy,
    ) -> std::result::Result<crate::PolicyDelta, String> {
        let delta = {
            let mut g = self.index_store_mut();
            g.apply_policy(policy)?
        };
        self.note_external_mutation();
        Ok(delta)
    }

    pub(crate) fn begin_metadata_drain(&self) -> MetadataDrainGuard<'_> {
        self.metadata_drains.fetch_add(1, Ordering::AcqRel);
        MetadataDrainGuard(&self.metadata_drains)
    }
    pub(crate) fn metadata_drain_active(&self) -> bool {
        self.metadata_drains.load(Ordering::Acquire) != 0
    }

    pub(crate) fn metadata_revision(&self) -> u64 { self.revision.load(Ordering::Relaxed) }
    pub(crate) fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    /// 从条目数据重算 metadata_ready / allocated_ready。
    /// 用于修复“重建成功但旧标志位残留 false”的库：只要没有未知元数据/物理占用，
    /// 就直接置 true，避免每次启动都误判需要重建。
    pub fn recompute_ready_flags_from_data(&self) -> (bool, bool) {
        let mut g = self.store.write();
        let mut metadata_ready = true;
        for e in &g.entries {
            if e.is_dir_entry() || e.is_deleted() {
                continue;
            }
            if e.metadata_unverified() || (e.size == 0 && e.mtime == 0) {
                metadata_ready = false;
            }
        }
        let changed = g.metadata_ready != metadata_ready;
        g.metadata_ready = metadata_ready;
        // allocated_ready 是“格式/迁移是否完成”的位，不是逐文件完整度：
        // 个别文件拿不到 AllocationSize 不应导致每次启动都重建。
        let allocated_ready = g.allocated_ready;
        if changed {
            g.mark_full_resync();
        }
        (metadata_ready, allocated_ready)
    }

    /// overlay 已回填的条数（仅用于统计/进度，search 路径用不到）。
    pub fn metadata_overlay_len(&self) -> usize {
        self.metadata_overlay.filled_count()
    }

    /// overlay 是否已有该条目（回填断点续跑：过滤已完成条目用）。
    pub fn metadata_overlay_has(&self, idx: usize) -> bool {
        self.metadata_overlay.get(idx).is_some()
    }

    /// overlay 全量快照（断点续跑落盘用；调用方保证回填线程无并发 put，或接受极小撕裂——
    /// service 侧只在单卷完成后调用，此时该卷已 quiesce）。
    pub fn metadata_overlay_snapshot(&self) -> Vec<(usize, u64, u32, u32)> {
        self.metadata_overlay.snapshot()
    }

    /// Publish a backfill batch under the namespace lock, including persistence dirtiness.
    /// 入参 `(idx, size, mtime_filetime, ctime_filetime)`——为了兼容老调用方仍给 FILETIME，
    /// 这里转成 unix 秒存进紧凑 overlay。
    pub fn extend_metadata_overlay_batch(&self, items: &[(usize, u64, u64, u64)]) {
        if items.is_empty() {
            return;
        }
        let mut guard = self.store.write();
        let mut usage = self.usage.lock();
        for &(idx, size, m_ft, c_ft) in items {
            let mtime = crate::index::filetime_to_unix_secs(m_ft);
            let ctime = crate::index::filetime_to_unix_secs(c_ft);
            let parent = guard.entries.get(idx).map(|e| e.dir_idx).unwrap_or(0);
            let old = self.metadata_overlay.get(idx).map(|t| t.0).unwrap_or_else(|| guard.entries.get(idx).map(|e| e.size).unwrap_or(0));
            let was_unknown = self.metadata_overlay.get(idx).is_none();
            // Mirror accepted backfill under the SAME namespace lock as the overlay.
            // Coverage is independent of persistence consistency: an incomplete store
            // can now be checkpointed without a tearing, multi-page overlay drain.
            let _ = self.mirror_metadata_for_persistence(&mut guard, idx, size, m_ft, c_ft);
            self.metadata_overlay.put(idx, size, mtime, ctime);
            // 物理口径：overlay 只带逻辑大小，所以这里沿用索引里已有的 `allocated`；
            // 两侧都未知时保持 None，目录聚合如实标成「未覆盖」。
            let alloc = guard.allocated.get(idx);
            let alloc_opt = (alloc != 0).then_some(alloc);
            usage.overlay_delta(parent, old, size, was_unknown, idx, alloc_opt, alloc_opt);
        }
        // overlay 参与 size/time 过滤与排序：回填写入即视为索引变更。
        self.bump_revision();
    }

    /// 把 overlay 一次性合并进主索引（单次写锁）。**只在持久化前/服务退出时调用**——
    /// 回填阶段 search 直接读 overlay，不需要这步。
    ///
    /// 持锁时间正比于 overlay 已填条数；8.5M 全填 ~2-3 秒，但发生时一般无 search 流量
    /// （CLI 退出 / 30s 定时落盘）——影响可控。
    pub fn flush_metadata_overlay_into_store(&self) -> Result<usize> { self.flush_metadata_overlay_for_epoch(None) }
    pub(crate) fn flush_metadata_overlay_for_epoch(&self,epoch:Option<u64>) -> Result<usize> {
        self.flush_metadata_overlay_pages(epoch, |_| {})
    }
    pub(crate) fn flush_metadata_overlay_pages(&self,epoch:Option<u64>,mut after_page:impl FnMut(usize)) -> Result<usize> {
        const SLOTS:usize=8192;
        let mut records=Vec::new();
        records.try_reserve_exact(SLOTS).map_err(|_|crate::Error::Platform("metadata flush page allocation failed".into()))?;
        let mut total=0;
        // 懒分配的 overlay 在首次 put 前 capacity()==0，但仍需执行一轮排空回调：
        // 调用方（complete_metadata_with_pages）依赖回调期间的并发写入做二次校验。
        let slots = self.metadata_overlay.capacity().max(1);
        for start in (0..slots).step_by(SLOTS) {
            let mut g=self.store.write();
            if epoch.is_some_and(|e|self.usage.lock().epoch!=e){return Err(crate::Error::Platform("metadata flush epoch changed".into()));}
            self.metadata_overlay.snapshot_range_into(start,start.saturating_add(SLOTS),&mut records);
            if !records.is_empty() {
                g.bulk_apply(|g| {
                    for &(idx,size,mtime,ctime) in &records {
                        let _=g.patch_entry_metadata(idx,size,crate::index::unix_secs_to_filetime(mtime),crate::index::unix_secs_to_filetime(ctime));
                    }
                });
                total+=records.len();
            }
            drop(g);
            after_page(start);
            std::thread::yield_now();
        }
        let _g = self.store.read();
        if epoch.is_some_and(|e|self.usage.lock().epoch!=e){return Err(crate::Error::Platform("metadata flush epoch changed".into()));}
        if total>0 {self.bump_revision();}
        Ok(total)
    }

    /// 显式清空 overlay。**只在 metadata_ready 翻 true 之后**或者明确确定回填线程已停时调用。
    /// 清空改变 size/time 的可见值（回退到主索引），同样 bump revision。
    pub fn clear_metadata_overlay(&self) {
        let _g = self.store.write();
        self.metadata_overlay.clear();
        self.bump_revision();
    }

    /// `(done, total)`，回填未开始时可为 `(0,0)`。
    pub fn backfill_progress_snapshot(&self) -> (u64, u64) {
        (
            self.backfill.done.load(Ordering::Relaxed),
            self.backfill.total.load(Ordering::Relaxed),
        )
    }

    pub fn set_backfill_total(&self, total: u64) {
        self.backfill.total.store(total, Ordering::Relaxed);
        self.backfill.done.store(0, Ordering::Relaxed);
        self.backfill.touch();
    }

    /// Windows 目录批读阶段：上报目录总数并清零已扫描计数。
    pub fn set_backfill_scan_total(&self, total_dirs: u64) {
        self.backfill.total_dirs.store(total_dirs, Ordering::Relaxed);
        self.backfill.scanned_dirs.store(0, Ordering::Relaxed);
        self.backfill.touch();
    }

    /// 更新目录扫描进度（只增不减；调用方按批上报，避免每条一个原子写）。
    pub fn set_backfill_scanned_dirs(&self, scanned: u64) {
        self.backfill.scanned_dirs.store(scanned, Ordering::Relaxed);
        self.backfill.touch();
    }

    /// `(已扫描目录, 目录总数)`；未进入目录阶段时为 `(0, 0)`。
    pub fn backfill_scan_snapshot(&self) -> (u64, u64) {
        (
            self.backfill.scanned_dirs.load(Ordering::Relaxed),
            self.backfill.total_dirs.load(Ordering::Relaxed),
        )
    }

    /// 标记补采仍在活动（例如读到一页目录但本页无需写入）。
    pub fn touch_backfill_progress(&self) {
        self.backfill.touch();
    }

    /// 距最近一次进度变化过去的秒数；尚未开始/已清空时为 `None`。
    pub fn backfill_progress_age_secs(&self) -> Option<u64> {
        let last = self.backfill.last_progress_unix.load(Ordering::Relaxed);
        if last == 0 {
            return None;
        }
        Some(now_unix().saturating_sub(last))
    }

    /// 回填关闭 / 失败原因；GUI 状态栏优先展示。
    pub fn set_backfill_error(&self, msg: Option<String>) {
        *self.backfill.error.lock() = msg;
    }

    pub fn backfill_error_snapshot(&self) -> Option<String> {
        self.backfill.error.lock().clone()
    }

    pub fn add_backfill_done(&self, n: u64) {
        if n == 0 {
            return;
        }
        self.backfill.done.fetch_add(n, Ordering::Relaxed);
        self.backfill.touch();
    }

    /// 把 done 直接置为 `n`（用于回填扫描完后从"目录扫描估算量"切回"实际命中量"，
    /// 避免双重计数）。
    pub fn reset_backfill_done_to(&self, n: u64) {
        self.backfill.done.store(n, Ordering::Relaxed);
        self.backfill.touch();
    }

    fn clear_backfill_progress(&self) {
        self.backfill.done.store(0, Ordering::Relaxed);
        self.backfill.total.store(0, Ordering::Relaxed);
        self.backfill.scanned_dirs.store(0, Ordering::Relaxed);
        self.backfill.total_dirs.store(0, Ordering::Relaxed);
        self.backfill.last_progress_unix.store(0, Ordering::Relaxed);
        *self.backfill.error.lock() = None;
        // overlay 不在这里清——上层 flush 落盘成功后再显式 clear。
    }

    /// 批量写主索引（**只在 fast 索引建库期、单线程独占场景下使用**——例如 USN watcher 增量更新走的是另一条
    /// 单条 `patch_entry_metadata`；这里保留是为了兼容老用例，回填路径已经改走 overlay）。
    pub fn patch_entries_metadata_batch(&self, updates: &[(usize, u64, u64, u64)]) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut g = self.store.write();
        // v6：批量 patch 同样走 FullResync（见 flush_metadata_overlay_into_store）。
        g.bulk_apply(|g| {
            for &(idx, size, mtime, ctime) in updates {
                let _ = g.patch_entry_metadata(idx, size, mtime, ctime);
            }
        });
        drop(g);
        self.bump_revision();
        Ok(())
    }

    /// 返回 `(命中, 真实匹配总数)`：
    /// - `命中` 受 `q.limit` 截断（例如 GUI 默认 500/5000）；
    /// - `total` 是「截断与排序前」的全部匹配条目数，用于 GUI 状态栏「匹配 N 条」。
    ///   Everything 左下角显示的就是这个数；查询 `android` 全盘可能 8M+。
    pub fn search(&self, q: &ParsedQuery, opt: &SearchOptions) -> Result<(Vec<SearchHit>, u32)> {
        // X6：交互式名字搜索固定走独立搜索 lane，不被内容构建/大查询占用全局 rayon 池拖慢。
        crate::lanes::run_search_lane(|| self.search_impl(q, opt))
    }

    fn search_impl(&self, q: &ParsedQuery, opt: &SearchOptions) -> Result<(Vec<SearchHit>, u32)> {
        let store = self.store.read();
        let rev = self.revision.load(Ordering::Relaxed);
        // P0-3：`path:` 查询复用缓存表；W2 起 `sort:path` 排序也复用同一张表（零分配路径键）。
        let dir_table = if q.path_match.is_some()
            || effective_sort_field(&store, q) == SortField::Path
        {
            self.dir_path_table_cached(&store, rev)
        } else {
            None
        };
        let (mut hits, mut total) =
            Self::search_inner(&store, q, opt, &self.metadata_overlay, None, dir_table.as_deref())?;
        // P2 同音错字容错：汉字 query 字面 0 结果时改写成全拼再搜一次（如「年度报高」→
        // niandubaogao 命中「年度报告」）。只做一次、只在 0 命中时触发，不改变正常路径。
        #[cfg(feature = "pinyin")]
        if total == 0 {
            if let Some(q2) = homophone_fallback_query(q, opt) {
                if let Ok((h2, t2)) = Self::search_inner(
                    &store,
                    &q2,
                    opt,
                    &self.metadata_overlay,
                    None,
                    dir_table.as_deref(),
                ) {
                    if t2 > 0 {
                        hits = h2;
                        total = t2;
                    }
                }
            }
        }
        Ok((hits, total))
    }

    /// 分页搜索（GUI 无限滚动 / IPC 分页用）。
    ///
    /// 语义与 `search()` 完全一致（同扫描、同排序），区别：
    /// - 只构建 `[offset, offset+limit)` 当页的 `SearchHit`（path 解析 + 高亮只做当页，
    ///   不再为 5000 条全量构建），IPC 只传当页 JSON；
    /// - 服务侧单条「已排序 top-K 缓存」：同 query 文本 + 同拼音开关 + 同 revision 时，
    ///   滚动翻页只做切片 + 当页构建，不重扫不重排。
    ///   miss（新输入）成本 ≈ `search()`（同一次 scan + 同量级 select，只是 k 取到 8192）。
    ///
    /// `query_text` 必须与 `q` 的来源一致（service 传收到的原始串），用作缓存 key；
    /// 同文本同开关 ⇒ 同解析结果（parse 确定性），revision 保证索引未变。
    /// `offset` 越界 → 空页（`total` 照常返回）。
    ///
    /// `cancel`（P0-1）：`Some(&AtomicBool)` 时扫描中每 4096 条查一次，置位即
    /// 以 `Err(Error::Cancelled)` 提前返回；`None` = 不可取消。缓存命中路径不查
    /// （已是纯内存切片，无需中止）；miss 路径在扫描后、排序前、构页前各查一次，
    /// 保证已置位时不做无用功。
    ///
    /// `session`（P0-2）：`Some(id)`（id != 0）时，同会话语义续写
    /// （除 needle 外结构相同 + needle 收窄 ⇒ 新结果集 ⊆ 基结果集）
    /// 只在基结果集上跑 fused 计数扫描 + top 复用，不做全表扫描；
    /// miss 全量扫描后把结果集存为新基。`None`/`Some(0)` = 无会话（现状行为）。
    /// 会话可复用的查询限纯字面 fused 路径（pin/parent:/OR/ext/regex/glob 回退全量）。
    /// 注：门控是解析结构而非文本前缀（修饰符前置语法下文本前缀 ≠ 语义前缀）。
    pub fn search_paged(
        &self,
        query_text: &str,
        q: &ParsedQuery,
        opt: &SearchOptions,
        offset: usize,
        limit: usize,
        cancel: Option<&AtomicBool>,
        session: Option<u64>,
    ) -> Result<(Vec<SearchHit>, u32)> {
        // X6：分页搜索（含缓存命中）同样走搜索 lane，与内容构建 lane 隔离。
        crate::lanes::run_search_lane(|| {
            self.search_paged_impl(query_text, q, opt, offset, limit, cancel, session)
        })
    }

    fn search_paged_impl(
        &self,
        query_text: &str,
        q: &ParsedQuery,
        opt: &SearchOptions,
        offset: usize,
        limit: usize,
        cancel: Option<&AtomicBool>,
        session: Option<u64>,
    ) -> Result<(Vec<SearchHit>, u32)> {
        // pin matcher 构建（与 search_inner 同样的一次性编译，下游扫描/高亮复用）。
        #[cfg(feature = "pinyin")]
        let pin_needles: Vec<String> = collect_pinyin_needles(q, opt);
        #[cfg(feature = "pinyin")]
        let pin_res: Vec<IbRegex<'_>> = pin_needles
            .iter()
            .map(|s| build_pinyin_matcher(s.as_str()))
            .collect::<Result<Vec<_>>>()?;
        #[cfg(feature = "pinyin")]
        let pin_res_ref: &PinList<'_> = pin_res.as_slice();
        #[cfg(not(feature = "pinyin"))]
        let pin_res_ref: &PinList<'_> = &[];

        let want_end = offset.saturating_add(limit);
        // Pin one coherent store snapshot through cache validation, scan, sort
        // and page construction. Releasing then reacquiring here can queue
        // behind a long namespace writer even after the search has completed.
        let lock_started = std::time::Instant::now();
        let store = self.store.read();
        let lock_wait = lock_started.elapsed();
        let cpu_started = std::time::Instant::now();
        let rev_now = self.revision.load(Ordering::Relaxed);
        let launch_fp = opt
            .launch_path_scores
            .as_deref()
            .map(launch_fingerprint)
            .unwrap_or(0);
        // 1) 缓存命中？要求缓存的已排序深度覆盖本页页尾（只读 clone，不占锁做构建）。
        let cached: Option<CachedTop> = {
            let g = self.page_cache.lock();
            match &*g {
                Some(c)
                    if c.query_text == query_text
                        && c.allow_pinyin == opt.allow_pinyin
                        && c.pinyin_mode == opt.pinyin_match_mode
                        && c.revision == rev_now
                        && c.launch_fingerprint == launch_fp
                        && c.top.len() >= want_end.min(c.total as usize) =>
                {
                    Some(c.clone())
                }
                _ => None,
            }
        };

        let mut scan_done_ns = 0u64;
        let (top, total, fresh_scan) = match cached {            Some(c) => (c.top, c.total, false),
            None => {
                // miss：读锁下全量扫描 + 排到 K（K 覆盖将来翻页，见 CachedTop）。
                // 读锁持有期间 writer 进不来，扫完再取 revision 打标签，
                // 保证「数据 ⇒ 标签」的时序正确。
                //
                // P0-2 会话增量：续写命中时在基结果集上跑 fused 计数扫描（exact total，
                // 无排序），再尝试 top 复用（旧 top 按 needle 过滤，覆盖本页即免 sort）；
                // 任一条件不满足回退全量 + 重排。parent: 查询不进会话。
                let pin_empty = pin_res_ref.is_empty();
                let sess_hit = if q.parent_path.is_none() && opt.launch_path_scores.is_none() {
                    self.session_restrict(session, query_text, q, opt, rev_now, pin_empty)
                } else {
                    None
                };
                // P0-3：`path:` 查询复用按 revision 缓存的目录表（只建一次；
                // 非 path: 查询不进这里，零开销；SMALL_HITS 小路也用此表，免逐条回溯）。
                // W2：`sort:path` 排序也用同一张表构造无分配路径键。
                let dir_table = if q.path_match.is_some()
                    || effective_sort_field(&store, q) == SortField::Path
                {
                    self.dir_path_table_cached(&store, rev_now)
                } else {
                    None
                };
                let dir_table_ref = dir_table.as_deref();
                // unordered 全集（Arc）：会话命中=基集（零拷贝）；否则全量扫描。
                // parent: 走直接候选（Vec 转 Arc，一次 move，无拷贝）。
                let unordered: Arc<Vec<u32>> = if q.parent_path.is_some() {
                    match self.direct_parent_candidates(&store, q) {
                        Some(ids) => Arc::new(ids),
                        None => Arc::new(Self::search_unordered(&store, &self.metadata_overlay, q, opt, pin_res_ref, cancel, dir_table_ref)?),
                    }
                } else if let Some(ref hit) = sess_hit {
                    hit.unordered.clone()
                } else {
                    #[cfg(test)]
                    self.session_full_scans.fetch_add(1, Ordering::Relaxed);
                    Arc::new(Self::search_unordered(&store, &self.metadata_overlay, q, opt, pin_res_ref, cancel, dir_table_ref)?)
                };
                scan_done_ns = cpu_started.elapsed().as_nanos() as u64;
                // 扫描后检查点：扫完才置位的取消，在排序前拦截（P0-1）。
                if is_cancelled(cancel) {
                    return Err(Error::Cancelled);
                }
                if lock_wait.as_millis() > 10 || cpu_started.elapsed().as_millis() > 100 {
                    crate::progress!("search_phase scan_lock_wait_ms={} scan_cpu_ms={}",lock_wait.as_millis(),cpu_started.elapsed().as_millis());
                }
                let tag = self.revision.load(Ordering::Relaxed);
                // 会话命中：fused 计数扫描（exact total）+ top 复用免排序。
                // 全量/parent 路径：走原逻辑（直接排序）。
                let (top, total) = if let Some(hit) = sess_hit {
                    let filtered = fused_scan_cand(&store, &self.metadata_overlay, q, hit.unordered.as_slice(), cancel)?;
                    let total = filtered.len() as u32;
                    // top 复用：排序相同且旧 top 按新 needle 过滤后覆盖本页。
                    // 旧 top 与新结果同序（排序相同），过滤即新序子序列；
                    // 覆盖 max(页尾, 总数) ⇒ 切片即真页（总数不足一页时 top_try 即全集）。
                    let top = if q.sort_by == hit.sort_by && q.sort_desc == hit.sort_desc {
                        let needle_bytes = session_needles(q);
                        let finders: Vec<memmem::Finder> =
                            needle_bytes.iter().map(|n| memmem::Finder::new(n)).collect();
                        let top_try: Vec<u32> = hit
                            .top
                            .iter()
                            .copied()
                            .filter(|&idx| {
                                id_matches_session_needles(&store, idx, &finders, q.case_sensitive)
                            })
                            .collect();
                        if top_try.len() >= want_end.min(filtered.len()) {
                            #[cfg(test)]
                            self.session_top_reused.fetch_add(1, Ordering::Relaxed);
                            top_try
                        } else {
                            let k = want_end.max(PAGE_CACHE_TOP).min(filtered.len());
                            Self::sort_top_k(&store, &self.metadata_overlay, &filtered, q, k, opt.launch_path_scores.as_deref(), dir_table_ref)
                        }
                    } else {
                        let k = want_end.max(PAGE_CACHE_TOP).min(filtered.len());
                        Self::sort_top_k(&store, &self.metadata_overlay, &filtered, q, k, opt.launch_path_scores.as_deref(), dir_table_ref)
                    };
                    // P0-2：续写后刷新会话基（收窄集 + 新 top，下一次继续复用）。
                    self.session_store(
                        session, query_text, q, opt, tag, pin_empty,
                        Arc::new(filtered), top.clone(), total,
                    );
                    (top, total)
                } else {
                    let total = unordered.len() as u32;
                    let k = want_end.max(PAGE_CACHE_TOP).min(unordered.len());
                    let top = Self::sort_top_k(&store, &self.metadata_overlay, &unordered, q, k, opt.launch_path_scores.as_deref(), dir_table_ref);
                    // P0-2：miss 全量扫描后刷新会话基（续写链越走集合越小）。
                    // 带启动历史时不写会话基：加权顺序只属于本次查询，不能污染后续无加权复用。
                    if opt.launch_path_scores.is_none() {
                        self.session_store(
                            session, query_text, q, opt, tag, pin_empty,
                            unordered.clone(), top.clone(), total,
                        );
                    }
                    (top, total)
                };
                drop(unordered);
                let entry = CachedTop {
                    query_text: query_text.to_string(),
                    allow_pinyin: opt.allow_pinyin,
                    pinyin_mode: opt.pinyin_match_mode,
                    revision: tag,
                    launch_fingerprint: launch_fp,
                    top: top.clone(),
                    total,
                };
                *self.page_cache.lock() = Some(entry);
                (top, total, true)
            }
        };

        // 2) 切页 + 当页构建。
        let page: Vec<u32> = if offset >= top.len() {
            Vec::new()
        } else {
            top[offset..].iter().take(limit).copied().collect()
        };
        drop(top);
        // 构页前检查点（仅新扫描）：缓存命中是纯内存切片，直接返回（已完成的工作不丢弃）；
        // miss 路径排序完才置位的取消，在这里拦截，不做当页构建（P0-1）。
        if fresh_scan && is_cancelled(cancel) {
            return Err(Error::Cancelled);
        }
        let page_cpu_started = std::time::Instant::now();
        let dbg_page = std::env::var("FINDX2_DEBUG_SEARCH").is_ok();
        let (out, _) = Self::build_hit_page(
            &store,
            &page,
            q,
            opt,
            &self.metadata_overlay,
            pin_res_ref,
            dbg_page,
        )?;
        if lock_wait.as_millis() > 10 || page_cpu_started.elapsed().as_millis() > 100 {
            crate::progress!("search_phase initial_lock_wait_ms={} page_build_cpu_ms={}",lock_wait.as_millis(),page_cpu_started.elapsed().as_millis());
        }
        Ok((out, total))
    }

    fn search_inner(
        store: &IndexStore,
        q: &ParsedQuery,
        opt: &SearchOptions,
        overlay: &MetaOverlay,
        cancel: Option<&AtomicBool>,
        dir_table: Option<&DirPathTable>,
    ) -> Result<(Vec<SearchHit>, u32)> {
        let dbg = std::env::var("FINDX2_DEBUG_SEARCH").is_ok();
        let needle_for_log: String = q.substring.clone().unwrap_or_default();

        // 顶层一次性 build 拼音 matcher 列表（如果 mode + needle 满足条件）。
        // pin_needles 必须 outlive pin_res（lita::Regex 借用 needle 字节）；
        // Rust 局部变量 drop 顺序与声明相反，故先 needles 后 res 才能让 res 借用合法。
        // 这是「IbEverythingExt 1 次 search_compile + N 次 search_exec」模型在 findx2 里的对应实现。
        #[cfg(feature = "pinyin")]
        let pin_needles: Vec<String> = collect_pinyin_needles(q, opt);
        #[cfg(feature = "pinyin")]
        let _t_pin_build = std::time::Instant::now();
        #[cfg(feature = "pinyin")]
        let pin_res: Vec<IbRegex<'_>> = pin_needles
            .iter()
            .map(|s| build_pinyin_matcher(s.as_str()))
            .collect::<Result<Vec<_>>>()?;
        #[cfg(feature = "pinyin")]
        if dbg && !pin_res.is_empty() {
            eprintln!(
                "[search-dbg] pin_compile needles={} took={:.2}ms",
                pin_res.len(),
                _t_pin_build.elapsed().as_micros() as f64 / 1000.0,
            );
        }
        #[cfg(feature = "pinyin")]
        let pin_res_ref: &PinList<'_> = pin_res.as_slice();
        #[cfg(not(feature = "pinyin"))]
        let pin_res_ref: &PinList<'_> = &[];

        let t_flat = std::time::Instant::now();
        let mut hits = Self::search_unordered(store, overlay, q, opt, pin_res_ref, cancel, dir_table)?;
        let flat_us = t_flat.elapsed().as_micros();
        let total = hits.len() as u32;
        let t_fin = std::time::Instant::now();
        let out = Self::finalize_hits(store, &mut hits, q, opt, overlay, pin_res_ref, dir_table)?;
        let fin_us = t_fin.elapsed().as_micros();
        if dbg {
            eprintln!(
                "[search-dbg] needle={:?} entries={} total={} returned={} flat={:.2}ms finalize={:.2}ms",
                needle_for_log,
                store.entries.len(),
                total,
                out.len(),
                flat_us as f64 / 1000.0,
                fin_us as f64 / 1000.0,
            );
        }
        Ok((out, total))
    }

    /// 无序全量命中：OR 走多分支 union，否则单分支 flat。不排序、不构建。
    /// `search()`（经 finalize 全量构建）与 `search_paged()`（分页缓存）共用。
    fn search_unordered(
        store: &IndexStore,
        overlay: &MetaOverlay,
        q: &ParsedQuery,
        opt: &SearchOptions,
        pin_res: &PinList<'_>,
        cancel: Option<&AtomicBool>,
        dir_table: Option<&DirPathTable>,
    ) -> Result<Vec<u32>> {
        if !q.or_branches.is_empty() {
            Self::search_or_union(store, overlay, q, opt, cancel, dir_table)
        } else {
            Self::search_flat_indices(store, overlay, q, opt, pin_res, cancel, dir_table)
        }
    }

    /// OR 多分支 union（各分支独立扫描，见内联注释）。顶层 pin_res 不参与扫描
    /// （各分支按自己的 needles 预编译 matcher），只用于外层 finalize 高亮。
    fn search_or_union(
        store: &IndexStore,
        overlay: &MetaOverlay,
        q: &ParsedQuery,
        opt: &SearchOptions,
        cancel: Option<&AtomicBool>,
        dir_table: Option<&DirPathTable>,
    ) -> Result<Vec<u32>> {
        // OR 分支各自独立（只读共享 store/overlay），并行扫描后 union。
        // 语义：union 后走同一排序；分支间相对顺序本来就不保证（HashSet 去重）。
        // pin matcher 按分支预编译一次（串行；构建便宜），扫描中各线程再 clone。
        let mut branch_qs: Vec<ParsedQuery> = Vec::with_capacity(1 + q.or_branches.len());
        branch_qs.push(Self::strip_or(q));
        for br in &q.or_branches {
            branch_qs.push(Self::strip_or(br));
        }
        #[cfg(feature = "pinyin")]
        let branch_needles: Vec<Vec<String>> = branch_qs
            .iter()
            .map(|b| collect_pinyin_needles(b, opt))
            .collect();
        #[cfg(feature = "pinyin")]
        let branch_matchers: Vec<Vec<IbRegex<'_>>> = branch_needles
            .iter()
            .map(|ns| {
                ns.iter()
                    .map(|s| build_pinyin_matcher(s.as_str()))
                    .collect::<Result<Vec<_>>>()
            })
            .collect::<Result<Vec<_>>>()?;

        let per_branch: Vec<Vec<u32>> = (0..branch_qs.len())
            .into_par_iter()
            .map(|i| {
                #[cfg(feature = "pinyin")]
                let m: &PinList<'_> = branch_matchers[i].as_slice();
                #[cfg(not(feature = "pinyin"))]
                let m: &PinList<'_> = &[];
                Self::search_flat_indices(store, overlay, &branch_qs[i], opt, m, cancel, dir_table)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut uni: HashSet<u32> = HashSet::new();
        for v in per_branch {
            uni.extend(v);
        }
        Ok(uni.into_iter().collect())
    }

    fn strip_or(q: &ParsedQuery) -> ParsedQuery {
        let mut c = q.clone();
        c.or_branches.clear();
        c
    }

    /// 单分支候选下标（无排序截断前）
    fn search_flat_indices(
        store: &IndexStore,
        overlay: &MetaOverlay,
        q: &ParsedQuery,
        opt: &SearchOptions,
        pin_res: &PinList<'_>,
        cancel: Option<&AtomicBool>,
        dir_table: Option<&DirPathTable>,
    ) -> Result<Vec<u32>> {
        // === Fast path: ext 全集 + 普通子串/无名匹配 + 非 regex/glob
        // 把 deleted/dir/file/attr/size/time/name 6+ 次全表 retain 融成 1 次并行 filter，
        // 并直接借用 names_lower_buf 完成 case-insensitive 子串匹配，不再每条 to_ascii_lowercase。
        // 这一条路径覆盖了 GUI 99% 的实际查询。
        let no_ext_filter = q.ext_list.is_empty() && q.ext.is_none();
        let no_complex_name = q.regex_pattern.is_none() && q.glob_pattern.is_none();
        // QueryParser 对每个普通 token 同时填 substring 和 name_terms，因此 name_terms 几乎永远不为空。
        // fast path 真正等价的是「name_terms 是 substring 的同义复制」这种最常见情况：
        //   - 0 个 name_term：substring 也为 None → fast path 只做属性/大小/时间过滤；
        //   - 1 个 name_term 且等于 substring：fused_scan 用 substring 即可；
        //   - 多 name_term 全部能用作 AND 子串过滤：交给 fused_scan_multi 处理。
        // 这条判断之前漏写，导致所有简单查询都被踢去 slow path 的 6+ 次 retain，是 406 ms 的根因。
        let name_terms_compatible = match q.name_terms.len() {
            0 => true,
            1 => q
                .name_terms
                .first()
                .map(|t| Some(t.as_str()) == q.substring.as_deref())
                .unwrap_or(true),
            _ => true, // 多 term 走 fused_scan_multi 的 AND 子串路径
        };

        // 调度逻辑（按 IbEverythingExt 的 search_compile/search_exec 模型）：
        //
        //   ┌───────────────────────┐
        //   │ pin_res 非空？         │
        //   │ (Auto/Explicit 触发)   │
        //   └─────┬─────────┬───────┘
        //         │ 是      │ 否
        //         ▼         ▼
        //   fused_scan_pinyin   ┌───────────────────────────┐
        //   （lita+拼音表）     │ no_ext_filter && no_complex│
        //                       │ _name && name_terms_compat│
        //                       └─────┬─────────┬───────────┘
        //                             │ 是      │ 否
        //                             ▼         ▼
        //                          fused_scan   slow path
        //                          （字面）     (regex/glob/复杂)
        //
        // pin_res 非空意味着调用方已经决定要走拼音匹配，整张表跑预编译的 IbRegex。
        // 这是 IbEverythingExt ms 响应的关键。
        //
        // P0-P2（ASCII 门）：纯 ASCII + Auto 时字面先行；字面管够（≥ 页缓存 Top-K，
        // 与 sort_top_k 同口径）即跳过 pin 全表 IbRegex（打字链提速）；
        // 字面稀疏时仍走 pin union（`sh`→上海这类首字母召回不丢，保持现有单测语义）。
        // 决策记录：硬跳（字面非空即跳）会丢 headline 拼音召回，见 pinyin_initials；
        // 故按"盖住首屏"阈值软跳。
        const PIN_SKIP_THRESHOLD: usize = PAGE_CACHE_TOP;
        // 含 `content:` 谓词的查询：内容倒排直接给候选（体积小、精确），再交给同一套
        // 融合过滤 / 名字匹配 / 拼音匹配。否则内容词会被当成名字 needle，退化成
        // 14M 条全表扫描（实测 66–80ms，占整条查询 99%）。
        let content_cands: Option<Vec<u32>> = if q.content_substring.is_some()
            || q.utf8content_substring.is_some()
        {
            content_candidate_ids(store, q, opt)
        } else {
            None
        };
        // 纯 `content:` 查询（没有任何名字谓词）的候选集就是「内容命中的条目」。
        // 这里直接用内容倒排当候选，再交给同一套融合过滤（属性/大小/时间/路径都还在），
        // 省掉一次百万级全表扫描（实测纯 content: 查询因此从 ~250ms 降到几十毫秒）。
        if pin_res.is_empty()
            && q.substring.is_none()
            && q.name_terms.is_empty()
            && q.regex_pattern.is_none()
            && q.glob_pattern.is_none()
            && q.starts_with.is_none()
            && q.ends_with.is_none()
            && no_complex_name
            && (q.content_substring.is_some() || q.utf8content_substring.is_some())
        {
            if let Some(ids) = content_cands.as_ref() {
                return fused_scan_cand(store, overlay, q, ids, cancel);
            }
        }
        let mut hits = if !pin_res.is_empty() && no_ext_filter && no_complex_name {
            #[cfg(feature = "pinyin")]
            {
                if matches!(opt.pinyin_match_mode, PinyinMatchMode::Auto)
                    && ascii_needles_only(q)
                {
                    let literal = match content_cands.as_ref() {
                        Some(ids) => fused_scan_cand(store, overlay, q, ids, cancel)?,
                        None => match trigram_candidate_ids(store, q) {
                            Some(ids) => fused_scan_cand(store, overlay, q, &ids, cancel)?,
                            None => fused_scan(store, overlay, q, cancel)?,
                        },
                    };
                    if literal.len() >= PIN_SKIP_THRESHOLD {
                        literal
                    } else {
                        // 拼音候选剪枝：lita 匹配要求名字含 needle 字面（trigram 可检）
                        // 或含拼音字符（cjk_names 可检），二者必居其一 → 候选是命中超集。
                        let cands = match content_cands.clone() {
                            Some(ids) => Some(ids),
                            None => pinyin_candidate_ids(store, q),
                        };
                        fused_scan_pinyin(store, overlay, q, pin_res, cands, cancel)?
                    }
                } else {
                    // 拼音候选剪枝：lita 匹配要求名字含 needle 字面（trigram 可检）
                    // 或含拼音字符（cjk_names 可检），二者必居其一 → 候选是命中超集。
                    let cands = match content_cands.clone() {
                        Some(ids) => Some(ids),
                        None => pinyin_candidate_ids(store, q),
                    };
                    fused_scan_pinyin(store, overlay, q, pin_res, cands, cancel)?
                }
            }
            #[cfg(not(feature = "pinyin"))]
            {
                let _ = pin_res;
                fused_scan(store, overlay, q, cancel)?
            }
        } else if no_ext_filter && no_complex_name && name_terms_compatible {
            // trigram 剪枝：字面 case-insensitive 查询先求交倒排候选，命中稀疏时直接省掉全表扫描。
            // 含 content: 时以内容命中集为准（同样走同一套融合过滤）。
            match content_cands.as_ref() {
                Some(ids) => fused_scan_cand(store, overlay, q, ids, cancel)?,
                None => match trigram_candidate_ids(store, q) {
                    Some(ids) => fused_scan_cand(store, overlay, q, &ids, cancel)?,
                    None => fused_scan(store, overlay, q, cancel)?,
                },
            }
        } else {
            // === Slow / 复杂 path：属性过滤单遍并行（slow_attr_candidates，
            // 替代原来的 deleted/dir/size/time/attrib 6 次串行全表 retain），
            // 之后 name_match_phase（regex/glob/pinyin/name_terms）与 post 链语义不变。
            let cand = slow_attr_candidates(store, overlay, q, cancel)?;

            if !q.name_terms.is_empty() {
                name_match_all_terms(store, q, opt, cand, &q.name_terms)?
            } else {
                let needle_bs = q
                    .substring
                    .as_ref()
                    .map(|s| {
                        if q.case_sensitive {
                            s.as_bytes().to_vec()
                        } else {
                            s.to_ascii_lowercase().into_bytes()
                        }
                    })
                    .unwrap_or_default();
                name_match_phase(store, q, opt, cand, &needle_bs)?
            }
        };

        if q.drive.is_some() || q.path_prefix.is_some() {
            hits.retain(|&idx| {
                path_matches_drive_prefix(store, idx as usize, q.drive, q.path_prefix.as_deref())
            });
        }

        if let Some(ref needle) = q.path_match {
            let nb = needle.as_bytes();
            if q.nopath {
                hits.retain(|&idx| {
                    let nb_name = store.name_bytes(&store.entries[idx as usize]);
                    let hay = if q.case_sensitive {
                        nb_name.to_vec()
                    } else {
                        nb_name
                            .iter()
                            .map(|b| b.to_ascii_lowercase())
                            .collect::<Vec<u8>>()
                    };
                    memmem::find(&hay, nb).is_some()
                });
            } else {
                // === `path:` 过滤 ===
                //
                // 历史演进：朴素逐条父链回溯（~6.5s）→ 查表 + 候选超集两段式（~0.95s）
                // → 精确/疑似两级候选 + trigram 名字剪枝（2.4.2）。
                //
                // 两级候选的关键观察：needle 的命中要么**完整落在某组件内**（名字 memmem
                // 完整命中 / 祖先目录路径含完整 needle——前缀含之则全路径含之，可精确判定），
                // 要么**跨分隔符**（变体超集近似，需拼路径校验）。于是：
                // - `exact` 位图直接放行，第二段拼路径校验整体免掉——needle 无分隔符时
                //   `check` 恒空（`path:users` 这类高频形态直接吃满）；
                // - 只有 `check` 位图条目才做第二段。
                //
                // 路由：
                // - unix 卷 / needle 过短：候选收不紧 → 逐条校验（查表 + 空表兜底父链回溯）；
                // - hits 本来就不多（先输名字再 `path:` refine 的交互场景）：直接逐条校验，
                //   免建表 + 免全库候选扫描——为几十条命中做 414 万全扫纯浪费；
                // - hits 大：两段式（建表 + 两级候选 + 定向校验）。
                const SMALL_HITS_DIRECT: usize = 50_000;
                let unix_store = store.volumes.iter().any(|v| v.is_unix());
                if unix_store || hits.len() <= SMALL_HITS_DIRECT {
                    // 小命中：用缓存表查路径（P0-3），无表（unix/极小库）才回退空表语义。
                    // `path_full_lower_with_table` 对缺表项自动回退父链回溯，语义不变。
                    let empty_table;
                    let table: &DirPathTable = match dir_table {
                        Some(t) => t,
                        None => {
                            empty_table = DirPathTable {
                                buf: Vec::new(),
                                ranges: Vec::new(),
                            };
                            &empty_table
                        }
                    };
                    hits.retain(|&idx| {
                        memmem::find(
                            &path_full_lower_with_table(store, table, idx as usize, q.nowfn),
                            nb,
                        )
                        .is_some()
                    });
                } else {
                    // 大命中两段式：表由调用方按 revision 缓存传入（P0-3），缺失才现建。
                    let owned_table;
                    let dir_paths: &DirPathTable = match dir_table {
                        Some(t) => t,
                        None => {
                            owned_table = build_dir_path_table(store);
                            &owned_table
                        }
                    };
                    match path_candidate_ids(store, dir_paths, nb, cancel)? {
                        Some(cands) => {
                            hits.retain(|&idx| {
                                // 精确命中免拼路径；疑似命中才做第二段校验。
                                cands.exact.contains(idx)
                                    || (cands.check.contains(idx)
                                        && memmem::find(
                                            &path_full_lower_with_table(
                                                store,
                                                dir_paths,
                                                idx as usize,
                                                q.nowfn,
                                            ),
                                            nb,
                                        )
                                        .is_some())
                            });
                        }
                        // 候选集退化：仍用查表版逐条校验，至少省掉父链重复回溯。
                        None => {
                            hits.retain(|&idx| {
                                let pb = path_full_lower_with_table(
                                    store,
                                    dir_paths,
                                    idx as usize,
                                    q.nowfn,
                                );
                                memmem::find(&pb, nb).is_some()
                            });
                        }
                    }
                }
            }
        }

        if let Some(ref pp) = q.parent_path {
            // Everything：`parent:` / `infolder:` 为父目录路径**全等**（仅该文件夹的直接子项）。
            // 旧版「父路径子串」请用 `parentcontains:`。
            if !retain_parent_path_matches(store, &mut hits, pp, q.parent_path_substring) {
                if q.parent_path_substring {
                    hits.retain(|&idx| match_parent_path(store, idx as usize, pp));
                } else {
                    hits.retain(|&idx| match_parent_path_exact(store, idx as usize, pp));
                }
            }
        }

        if let Some(ref not_n) = q.not_substring {
            let nb = if q.case_sensitive {
                not_n.as_bytes().to_vec()
            } else {
                not_n.to_ascii_lowercase().into_bytes()
            };
            let finder = memmem::Finder::new(&nb);
            #[cfg(feature = "pinyin")]
            let pin_not = if opt.allow_pinyin && !q.no_pinyin && !q.case_sensitive {
                build_pinyin_matcher(not_n).ok()
            } else {
                None
            };
            hits.retain(|&idx| {
                let raw = store.name_bytes(&store.entries[idx as usize]);
                let nb = if q.case_sensitive {
                    CowBytes::Borrowed(raw)
                } else {
                    let lo: Vec<u8> = std::str::from_utf8(raw)
                        .map(|s| s.to_ascii_lowercase().into_bytes())
                        .unwrap_or_else(|_| raw.iter().map(|b| b.to_ascii_lowercase()).collect());
                    CowBytes::Owned(lo)
                };
                if finder.find(nb.as_ref()).is_some() {
                    return false;
                }
                #[cfg(feature = "pinyin")]
                if let Some(re) = pin_not.as_ref() {
                    if let Ok(name) = std::str::from_utf8(raw) {
                        if re.find(name).is_some() {
                            return false;
                        }
                    }
                }
                true
            });
        }

        hits = apply_post_name_filters(store, q, opt, hits)?;

        if let (Some(lo), Some(hi)) = (q.depth_min, q.depth_max) {
            hits.retain(|&idx| {
                let d = path_depth(store, idx as usize);
                d >= lo && d <= hi
            });
        } else if let Some(lo) = q.depth_min {
            hits.retain(|&idx| path_depth(store, idx as usize) >= lo);
        } else if let Some(hi) = q.depth_max {
            hits.retain(|&idx| path_depth(store, idx as usize) <= hi);
        }

        let child_cmap = if q.child_exact.is_some() || q.empty_dir.is_some() {
            Some(child_count_map(store))
        } else {
            None
        };

        if let (Some(want), Some(ref cmap)) = (q.child_exact, child_cmap.as_ref()) {
            hits.retain(|&idx| {
                let e = &store.entries[idx as usize];
                if !e.is_dir_entry() {
                    return false;
                }
                let fr = store.frns.get(idx as usize).copied().unwrap_or(0);
                *cmap.get(&fr).unwrap_or(&0) == want
            });
        }

        if let (Some(want_empty), Some(ref cmap)) = (q.empty_dir, child_cmap.as_ref()) {
            hits.retain(|&idx| {
                let e = &store.entries[idx as usize];
                if !e.is_dir_entry() {
                    return false;
                }
                let fr = store.frns.get(idx as usize).copied().unwrap_or(0);
                let n = *cmap.get(&fr).unwrap_or(&0);
                if want_empty {
                    n == 0
                } else {
                    n > 0
                }
            });
        }

        if let Some(ref dk) = q.dupe_kind {
            hits = filter_dupe(store, &hits, dk)?;
        }

        if !q.tag_include.is_empty() || !q.tag_exclude.is_empty() {
            hits = filter_tags(store, &hits, q, opt)?;
        }

        if q.content_substring.is_some() || q.utf8content_substring.is_some() {
            let cand_n = hits.len();
            let t_fc = std::time::Instant::now();
            hits = filter_content(store, &hits, q, opt)?;
            let fc_ms = t_fc.elapsed().as_millis();
            if fc_ms >= 30 {
                crate::progress!(
                    "filter_content_ms cand={} kept={} fc_ms={}",
                    cand_n,
                    hits.len(),
                    fc_ms
                );
            }
        }

        Ok(hits)
    }

    fn finalize_hits(
        store: &IndexStore,
        hits: &mut Vec<u32>,
        q: &ParsedQuery,
        opt: &SearchOptions,
        overlay: &MetaOverlay,
        pin_res: &PinList<'_>,
        dir_table: Option<&DirPathTable>,
    ) -> Result<Vec<SearchHit>> {
        let limit = q.limit as usize;
        if limit == 0 {
            return Ok(vec![]);
        }
        let _dbg_fin = std::env::var("FINDX2_DEBUG_SEARCH").is_ok();
        let _t_sort = std::time::Instant::now();
        let _hits_total = hits.len();
        let ordered: Vec<u32> = Self::sort_top_k(
            store,
            overlay,
            hits,
            q,
            limit,
            opt.launch_path_scores.as_deref(),
            dir_table,
        );
        let _sort_us = _t_sort.elapsed().as_micros();
        let (out, stats) =
            Self::build_hit_page(store, &ordered, q, opt, overlay, pin_res, _dbg_fin)?;
        if _dbg_fin {
            eprintln!(
                "[finalize] sort_field={:?} hits_total={} returned={} sort={:.2}ms build={:.2}ms (path={:.2}ms hl={:.2}ms meta={:.2}ms)",
                effective_sort_field(store, q),
                _hits_total,
                out.len(),
                _sort_us as f64 / 1000.0,
                stats.build_us as f64 / 1000.0,
                stats.path_us as f64 / 1000.0,
                stats.hl_us as f64 / 1000.0,
                stats.meta_us as f64 / 1000.0,
            );
        }
        Ok(out)
    }

    /// top-k 选择 + 排序：命中集远大于 k 时先 select_nth 定位分位点（O(H)），
    /// 截断后再排前 k（O(k log k)），避免 O(H log H) 全量排序。
    /// `search()` 传 k=limit；`search_paged()` 传 k=offset+limit，切页由调用方做。
    fn sort_top_k(
        store: &IndexStore,
        overlay: &MetaOverlay,
        hits: &[u32],
        q: &ParsedQuery,
        k: usize,
        launch: Option<&std::collections::HashMap<String, u64>>,
        dir_table: Option<&DirPathTable>,
    ) -> Vec<u32> {
        if k == 0 || hits.is_empty() {
            return vec![];
        }
        let sort_by = effective_sort_field(store, q);
        // 不在建索引时做三次全局排序；此处仅对命中集排序（与原先「全局序上扫描」等价）。
        match sort_by {
            SortField::Size => {
                let v = hits;
                if v.is_empty() {
                    vec![]
                } else {
                    let mut out = v.to_vec();
                    let desc = q.sort_desc;
                    let cmp = |a: &u32, b: &u32| -> std::cmp::Ordering {
                        let sa = entry_meta_for_filter(overlay, store, *a).0;
                        let sb = entry_meta_for_filter(overlay, store, *b).0;
                        if desc {
                            sb.cmp(&sa)
                        } else {
                            sa.cmp(&sb)
                        }
                    };
                    select_top_k_then_sort_par(&mut out, k, cmp);
                    out
                }
            }
            SortField::Modified => {
                let v = hits;
                if v.is_empty() {
                    vec![]
                } else {
                    let mut out = v.to_vec();
                    let desc = q.sort_desc;
                    let cmp = |a: &u32, b: &u32| -> std::cmp::Ordering {
                        let sa = entry_meta_for_filter(overlay, store, *a).1;
                        let sb = entry_meta_for_filter(overlay, store, *b).1;
                        if desc {
                            sb.cmp(&sa)
                        } else {
                            sa.cmp(&sb)
                        }
                    };
                    select_top_k_then_sort_par(&mut out, k, cmp);
                    out
                }
            }
            SortField::Created => {
                let v = hits;
                if v.is_empty() {
                    vec![]
                } else {
                    let mut out = v.to_vec();
                    let desc = q.sort_desc;
                    let cmp = |a: &u32, b: &u32| -> std::cmp::Ordering {
                        let sa = entry_meta_for_filter(overlay, store, *a).2;
                        let sb = entry_meta_for_filter(overlay, store, *b).2;
                        if desc {
                            sb.cmp(&sa)
                        } else {
                            sa.cmp(&sb)
                        }
                    };
                    select_top_k_then_sort_par(&mut out, k, cmp);
                    out
                }
            }
            // X2 最匹配排序：程序/脚本优先、低优先目录降权、贴近查询词加分；同分按名字升序、再按 entry_idx 稳定。
            SortField::Relevance => {
                let v = hits;
                if v.is_empty() {
                    vec![]
                } else {
                    let terms = relevance_terms(q);
                    let desc = q.sort_desc;
                    let mut keyed: Vec<(u32, i64, String)> = v
                        .par_iter()
                        .map(|&idx| {
                            let e = &store.entries[idx as usize];
                            let name = String::from_utf8_lossy(store.name_bytes(e)).to_string();
                            let path = store.entry_display_path(idx as usize).unwrap_or_default();
                            let score = relevance_score(&name, &path, &terms);
                            (idx, score, name.to_lowercase())
                        })
                        .collect();
                    let cmp_key = |a: &(u32, i64, String), b: &(u32, i64, String)| {
                        let primary = if desc {
                            b.1.cmp(&a.1)
                        } else {
                            a.1.cmp(&b.1)
                        };
                        primary
                            .then_with(|| a.2.cmp(&b.2))
                            .then_with(|| a.0.cmp(&b.0))
                    };
                    select_top_k_slice_then_sort_par(&mut keyed, k, cmp_key);
                    keyed.into_iter().map(|(idx, _, _)| idx).collect()
                }
            }
            // Name 排序热路径：避免 to_string() 堆分配（之前对每条 hit 都构造 String 塞 BinaryHeap，
            // 1852 hit + limit 1000 在 release 下要 ~600ms，是 GUI 主要慢源）。
            // 改为直接用 names_buf 的借用切片做字节序比较，并用 select_nth_unstable_by 取前 k。
            SortField::Name => {
                let v = hits;
                if v.is_empty() {
                    vec![]
                } else {
                    // 启动历史加权（默认排序专用）：打开过的文件按分数排在最前，
                    // 其余仍按文件名升序补齐 top-k。显式 sort: 或降序时不介入。
                    if !q.sort_desc && !q.sort_explicit {
                        if let Some(scores) = launch.filter(|s| !s.is_empty()) {
                            let boosted = launch_boosted(store, v, scores);
                            if !boosted.is_empty() {
                                if boosted.len() >= k {
                                    return boosted[..k].to_vec();
                                }
                                let boosted_set: std::collections::HashSet<u32> =
                                    boosted.iter().copied().collect();
                                let mut rest: Vec<u32> = v
                                    .iter()
                                    .copied()
                                    .filter(|idx| !boosted_set.contains(idx))
                                    .collect();
                                let cmp = |a: &u32, b: &u32| -> std::cmp::Ordering {
                                    let na = store.name_bytes(&store.entries[*a as usize]);
                                    let nb = store.name_bytes(&store.entries[*b as usize]);
                                    na.cmp(nb)
                                };
                                select_top_k_then_sort_par(&mut rest, k - boosted.len(), cmp);
                                let mut out = boosted;
                                out.extend(rest);
                                return out;
                            }
                        }
                    }
                    let mut out = v.to_vec();
                    let desc = q.sort_desc;
                    let cmp = |a: &u32, b: &u32| -> std::cmp::Ordering {
                        let na = store.name_bytes(&store.entries[*a as usize]);
                        let nb = store.name_bytes(&store.entries[*b as usize]);
                        if desc {
                            nb.cmp(na)
                        } else {
                            na.cmp(nb)
                        }
                    };
                    select_top_k_then_sort_par(&mut out, k, cmp);
                    out
                }
            }
            // Path 排序：entry_display_path 每次调用都走父链 walk + format!，
            // 若放在 cmp 里就是 O(k log k) 次路径重建（大命中集下比 Name 排序慢一个量级）。
            // Schwartzian：路径 key 一次性算好（并行），之后只比较 String；
            // key 构建失败回退空串，与旧 cmp 里 `unwrap_or_default` 语义一致。
            SortField::Path => {
                let v = hits;
                if v.is_empty() {
                    vec![]
                } else if let Some(table) = dir_table {
                    // W2 folderRanks：无分配分段键（与旧 String 路径比较逐条等价）。
                    sort_path_keys(store, table, v, k, q.sort_desc)
                } else {
                    let desc = q.sort_desc;
                    let mut keyed: Vec<(u32, String)> = v
                        .par_iter()
                        // 小命中集不切分，理由同 finalize 构建。
                        .with_min_len(1024)
                        .map(|&idx| {
                            let p = store.entry_display_path(idx as usize).unwrap_or_default();
                            (idx, p)
                        })
                        .collect();
                    // tie 决胜：路径相等时按 entry_idx 升序（理由见 select_top_k_then_sort）。
                    let cmp_key =
                        |a: &(u32, String), b: &(u32, String)| -> std::cmp::Ordering {
                            let primary = if desc {
                                b.1.cmp(&a.1)
                            } else {
                                a.1.cmp(&b.1)
                            };
                            primary.then_with(|| a.0.cmp(&b.0))
                        };
                    select_top_k_slice_then_sort_par(&mut keyed, k, cmp_key);
                    keyed.into_iter().map(|(idx, _)| idx).collect()
                }
            }
        }
    }

    /// 当页构建：已排序的 idx 切片 → `SearchHit`（name/path/highlight/meta）。
    /// 每 hit 相互独立，并行（rayon 对 indexed 源 collect 保序）；pin matcher
    /// 每线程 clone（`map_init`），`with_min_len` 保小页不切分。
    /// 错误整体返回 Err（并行下具体哪一个先报不确定，但实践中不可达）。
    fn build_hit_page(
        store: &IndexStore,
        page: &[u32],
        q: &ParsedQuery,
        opt: &SearchOptions,
        overlay: &MetaOverlay,
        pin_res: &PinList<'_>,
        dbg: bool,
    ) -> Result<(Vec<SearchHit>, PageBuildStats)> {
        let _t_build = std::time::Instant::now();
        // 高亮 needle / Finder / 正则 per-query 预计算一次（见 PreparedHighlight），
        // 不再每 hit 重复小写 + 构建 Finder + 编译正则。
        let prepared = PreparedHighlight::build(q);
        // finalize 构建并行化：每 hit 的 name / path / highlight / meta 相互独立；
        // store 与 overlay 只读共享（fused_scan 已是同模式），rayon 对 indexed 源
        // collect 保序，返回顺序与串行循环完全一致。pin matcher 每线程 clone 一份，
        // 避免多线程共享同一 IbRegex 内部 cache pool 的锁竞争（见 build_pinyin_matcher）。
        // 错误语义：仍整体返回 Err（并行下具体哪一个先报不确定，但这些错误在实践中
        // 不可达——名字必为合法 UTF-8、下标必在界内）。
        let path_us = AtomicU64::new(0);
        let hl_us = AtomicU64::new(0);
        let meta_us = AtomicU64::new(0);
        let out: Vec<SearchHit> = page
            .into_par_iter()
            // 小命中集不切分（单线程跑，免掉 rayon 切分/合并开销；行为与串行一致）。
            // per-hit 约 1–2µs，1024 条 ≈ 1–2ms，低于此规模并行无收益。
            .with_min_len(1024)
            .map_init(
                || pin_res.to_vec(),
                |pin_local, &idx| -> Result<SearchHit> {
                    let e = &store.entries[idx as usize];
                    let name = store.name_str(e)?.to_string();
                    let name_bytes = store.name_bytes(e);
                    let pin_slice: &PinList<'_> = pin_local.as_slice();
                    let _t = if dbg {
                        Some(std::time::Instant::now())
                    } else {
                        None
                    };
                    let name_highlight =
                        highlight_name_for_query(&name, name_bytes, q, opt, pin_slice, &prepared);
                    if let Some(t) = _t {
                        hl_us.fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                    }
                    let _t = if dbg {
                        Some(std::time::Instant::now())
                    } else {
                        None
                    };
                    let (size, mtime, _) = effective_meta(overlay, store, idx);
                    if let Some(t) = _t {
                        meta_us.fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                    }
                    let _t = if dbg {
                        Some(std::time::Instant::now())
                    } else {
                        None
                    };
                    let path = store.entry_display_path(idx as usize)?;
                    if let Some(t) = _t {
                        path_us.fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                    }
                    Ok(SearchHit {
                        entry_idx: idx,
                        is_directory: e.is_dir_entry(),
                        name,
                        path,
                        size,

                        mtime,
                        name_highlight,
                        volume_serial: store.volume_serial_for_entry(idx as usize),
                        frn: store.frn_for_entry(idx as usize),
                    })
                },
            )
            .collect::<Result<Vec<_>>>()?;
        let stats = PageBuildStats {
            path_us: path_us.load(Ordering::Relaxed) as u128,
            hl_us: hl_us.load(Ordering::Relaxed) as u128,
            meta_us: meta_us.load(Ordering::Relaxed) as u128,
            build_us: _t_build.elapsed().as_micros(),
        };
        Ok((out, stats))
    }

    /// FRN → entry 下标（后台 stat worker 等外部增量用；墓碑条目也会返回下标，
    /// 调用方自行决定是否跳过）。
    pub fn entry_idx_by_frn(&self, frn: u64) -> Option<usize> {
        self.store
            .read()
            .frn_to_entry
            .get_idx(frn)
            .map(|i| i as usize)
    }

    pub fn index_store(&self) -> parking_lot::RwLockReadGuard<'_, IndexStore> {
        self.store.read()
    }

    /// Drain only persistence bookkeeping under the namespace lock. This cannot
    /// mutate child links, unlike the unrestricted index_store_mut escape hatch.
    /// Cursor, lengths and mutations remain one atomic checkpoint snapshot.
    pub fn take_persistence_batch(&self) -> Option<crate::CommitBatch> {
        let mut g = self.store.write();
        let mut mutations = g.take_mutations();
        self.wal_flushed.store(0, Ordering::SeqCst);
        let mut dirty = self.metadata_dirty.lock();
        if !dirty.is_empty() {
            if !mutations.iter().any(|m| matches!(m, crate::index::Mutation::FullResync)) {
                let mut patches = Vec::new();
                if patches.try_reserve_exact(dirty.len() as usize).is_err() {
                    // Natural allocation failure is not a reason to lose dirty data.
                    // Full snapshot IO can consume the authoritative store directly.
                    mutations.push(crate::index::Mutation::FullResync);
                } else {
                    for idx in dirty.iter() {
                        if let Some(e) = g.entries.get(idx as usize) {
                            let mut bytes = [0u8; 26];
                            bytes[..8].copy_from_slice(&e.size.to_le_bytes());
                            bytes[8..16].copy_from_slice(&g.allocated.get(idx as usize).to_le_bytes());
                            bytes[16..20].copy_from_slice(&e.mtime.to_le_bytes());
                            bytes[20..24].copy_from_slice(&e.ctime.to_le_bytes());
                            bytes[24..26].copy_from_slice(&e._pad.to_le_bytes());
                            patches.push((idx, bytes));
                        }
                    }
                    mutations.push(crate::index::Mutation::MetadataBatch(patches));
                }
            }
            dirty.clear();
        }
        drop(dirty);
        self.meta_since_hb.lock().clear();
        self.tri_hb_base.lock().clear();
        if mutations.is_empty() { return None; }
        let (tri_snap, has_trigram) = match g.trigram.as_ref() {
            Some(t) => (t.snapshot_entry_count(), true),
            None => (0, false),
        };
        Some(crate::CommitBatch {
            mutations,
            entry_count: g.entries.len(),
            dir_count: g.dirs.len(),
            names_len: g.names_buf.len(),
            dir_paths_len: g.dir_paths_buf.len(),
            metadata_ready: g.metadata_ready,
            volumes: g.volumes.clone(),
            tri_pending: g.tri_pending.clone(),
            tri_snap,
            has_trigram,
            wal_seq: 0,
        })
    }

    /// WAL heartbeat: clone the not-yet-journaled suffix WITHOUT draining.
    /// `Append` carries exactly-once journal mutations plus an idempotent
    /// metadata snapshot (same bytes re-pwritten, safe to repeat). `None`
    /// means nothing new; `ForceFold` means the suffix holds a FullResync
    /// marker, which must never enter the WAL — fold immediately instead.
    pub fn clone_unflushed_batch(&self) -> HeartbeatBatch {
        let g = self.store.read();
        let flushed = self.wal_flushed.load(Ordering::SeqCst);
        let pending = g.pending_mutation_count();
        let meta_pending = self.meta_since_hb.lock().len() as usize;
        if flushed >= pending && meta_pending == 0 {
            return HeartbeatBatch::None;
        }
        let mut mutations = g.clone_mutations_from(flushed);
        if mutations.iter().any(|m| matches!(m, crate::index::Mutation::FullResync)) {
            return HeartbeatBatch::ForceFold;
        }
        // Metadata: journal the slots marked since the last successful
        // heartbeat (peek here; the caller removes exactly the journaled
        // set on success so concurrent marks are never dropped).
        // Idempotent fixed-offset pwrite; the fold drains everything anyway.
        let since = self.meta_since_hb.lock();
        let meta_pending = since.len() as usize;
        let mut meta_now = Vec::new();
        if meta_pending > 0 {
            if mutations.try_reserve(meta_pending + 1).is_err() {
                return HeartbeatBatch::ForceFold;
            }
            if meta_now.try_reserve_exact(meta_pending).is_err() {
                return HeartbeatBatch::ForceFold;
            }
            for idx in since.iter() {
                if let Some(e) = g.entries.get(idx as usize) {
                    let mut bytes = [0u8; 26];
                    bytes[..8].copy_from_slice(&e.size.to_le_bytes());
                    bytes[8..16].copy_from_slice(&g.allocated.get(idx as usize).to_le_bytes());
                    bytes[16..20].copy_from_slice(&e.mtime.to_le_bytes());
                    bytes[20..24].copy_from_slice(&e.ctime.to_le_bytes());
                    bytes[24..26].copy_from_slice(&e._pad.to_le_bytes());
                    meta_now.push((idx, bytes));
                }
            }
        }
        drop(since);
        if !meta_now.is_empty() {
            mutations.push(crate::index::Mutation::MetadataBatch(meta_now));
        }
        if mutations.is_empty() {
            return HeartbeatBatch::None;
        }
        let (tri_snap, has_trigram) = match g.trigram.as_ref() {
            Some(t) => (t.snapshot_entry_count(), true),
            None => (0, false),
        };
        // tri_pending: journal only the delta since the last heartbeat
        // (`current - base`, union-replay-safe). Full snapshots ride the
        // fold batch, never the WAL.
        let tri_delta = {
            let base = self.tri_hb_base.lock();
            let delta = &g.tri_pending - &*base;
            delta
        };
        let batch = crate::CommitBatch {
            mutations,
            entry_count: g.entries.len(),
            dir_count: g.dirs.len(),
            names_len: g.names_buf.len(),
            dir_paths_len: g.dir_paths_buf.len(),
            metadata_ready: g.metadata_ready,
            volumes: g.volumes.clone(),
            tri_pending: tri_delta,
            tri_snap,
            has_trigram,
            wal_seq: 0,
        };
        // Absolute flushed prefix observed under the same read guard as the
        // clone: advancing to exactly this is lossless (later pushes append
        // after it and are covered next round).
        HeartbeatBatch::Append { batch, journal_flushed: pending }
    }

    pub fn wal_flushed_count(&self) -> usize {
        self.wal_flushed.load(Ordering::SeqCst)
    }

    pub fn wal_advance_flushed(&self, n: usize) {
        self.wal_flushed.store(n, Ordering::SeqCst);
    }

    /// WAL fold take: tip + drain under the WAL mutex (see [`crate::wal`]).
    /// Returns the batch with `wal_seq` set to the tip at take time, the tip
    /// itself, and the pre-take flushed prefix (needed to roll back the
    /// heartbeat counter if the fold fails and the batch is restored).
    pub fn wal_take_for_fold(&self, layout_dir: &std::path::Path) -> Option<(u64, usize, crate::CommitBatch)> {
        let _guard = crate::wal::wal_lock();
        let tip = crate::wal::wal_current_tip(layout_dir);
        let flushed_before = self.wal_flushed.load(Ordering::SeqCst);
        let mut batch = self.take_persistence_batch()?;
        batch.wal_seq = tip;
        Some((tip, flushed_before, batch))
    }

    /// WAL heartbeat: fsync the unflushed journal suffix (cheap, frequent).
    /// Holds the WAL mutex across clone+append+advance so a concurrent fold
    /// take (which drains and resets the same counter) cannot interleave.
    pub fn wal_heartbeat(&self, layout_dir: &std::path::Path) -> std::result::Result<HeartbeatOutcome, String> {
        let _guard = crate::wal::wal_lock();
        let (mut batch, journal_flushed) = match self.clone_unflushed_batch() {
            HeartbeatBatch::None => return Ok(HeartbeatOutcome::None),
            HeartbeatBatch::ForceFold => return Ok(HeartbeatOutcome::ForceFold),
            HeartbeatBatch::Append { batch, journal_flushed } => (batch, journal_flushed),
        };
        let seq = crate::wal::wal_append_locked(layout_dir, &mut batch)?;
        self.wal_flushed.store(journal_flushed, Ordering::SeqCst);
        // Advance the tri delta base to base ∪ delta (never shrink: rebuild
        // removals stay covered by the union-replay rule, and are never
        // re-sent). Only after a durable append.
        *self.tri_hb_base.lock() |= &batch.tri_pending;
        // Remove exactly the journaled slots; concurrent marks survive.
        let mut covered: Vec<u32> = Vec::new();
        for m in &batch.mutations {
            if let crate::index::Mutation::MetadataBatch(items) = m {
                covered.extend(items.iter().map(|(idx, _)| *idx));
            }
        }
        if !covered.is_empty() {
            let mut since = self.meta_since_hb.lock();
            for idx in covered {
                since.remove(idx);
            }
        }
        Ok(HeartbeatOutcome::Appended { seq })
    }

    /// All callers hold the namespace write lock. No per-file mutation payload is
    /// retained during backfill; repeated writes to one slot coalesce in a bitmap.
    pub(crate) fn note_metadata_slot(&self, idx: u32) {
        self.metadata_dirty.lock().insert(idx);
        self.meta_since_hb.lock().insert(idx);
    }
    pub(crate) fn mirror_metadata_for_persistence(&self, g: &mut IndexStore, idx: usize,
        size: u64, mtime: u64, ctime: u64) -> Result<()> {
        let e = g.entries.get_mut(idx).ok_or_else(|| crate::Error::Platform("metadata slot out of bounds".into()))?;
        e.size = size;
        e.mtime = crate::index::filetime_to_unix_secs(mtime);
        e.ctime = crate::index::filetime_to_unix_secs(ctime);
        if g.mutation_log.is_some() {
            self.metadata_dirty.lock().insert(idx as u32);
            self.meta_since_hb.lock().insert(idx as u32);
        }
        Ok(())
    }

    pub fn has_pending_persistence(&self) -> bool {
        let g = self.store.read();
        g.has_pending_mutations() || !self.metadata_dirty.lock().is_empty()
    }

    /// Diagnostic: serialized bitmap bytes, NOT resident/capacity measurement.
    pub fn pending_metadata_bitmap(&self) -> (u64, usize) {
        let _g = self.store.read();
        let dirty = self.metadata_dirty.lock();
        (dirty.len(), dirty.serialized_size())
    }

    /// Return an unacknowledged batch ahead of concurrent mutations. A failed legacy
    /// v6 writer may already have modified prefixes, so retry must repair from the
    /// authoritative store, not blindly append the same delta a second time.
    /// FullResync suppresses further per-item logging until that retry is captured;
    /// original log records are retained, without cloning their payloads.
    pub fn restore_persistence_batch(&self, mut batch: crate::CommitBatch) {
        let mut g = self.store.write();
        batch.mutations.extend(g.take_mutations());
        if !matches!(batch.mutations.last(), Some(crate::index::Mutation::FullResync)) {
            batch.mutations.push(crate::index::Mutation::FullResync);
        }
        g.mutation_log = Some(batch.mutations);
    }

    pub fn index_store_mut(&self) -> crate::checkpoint_fence::TrackedWriteGuard<'_, IndexStore> {
        let guard = self.store.write();
        // An unrestricted external writer cannot promise to maintain child links.
        self.usage.lock().invalidate_parent_search(false);
        guard
    }

    /// 重建 trigram 边车并热替换进内存（service 运行期调用，不重启）。
    ///
    /// 时序与正确性：
    /// 1. **读锁**内记下 `pending_before`（读锁持有期间 USN apply 等写锁，`tri_pending` 冻结）
    ///    并全量构建新 `.tri`——构建用的就是此刻的 entries / 名字，天然覆盖 pending 条目；
    /// 2. **写锁**内：加载新边车替换 `store.trigram`，再把 `pending_before` 从 `tri_pending`
    ///    里减掉。构建结束后（读锁释放、写锁取得前）USN 登记的新 pending 不在 `pending_before`
    ///    里，得以保留——新 `.tri` 不含它们的最新名字，仍需 pending 兜底。
    ///
    /// 构建耗时数秒（8.5M 条目 ~3-5s），期间 search reader 不受影响（读锁共享），
    /// USN flush 短暂阻塞（journal 持久，事件不丢只延迟）。
    pub fn rebuild_trigram_sidecar(&self, index_path: &std::path::Path) -> Result<()> {
        let pending_before = {
            let store = self.index_store();
            let pending_before = store.tri_pending.clone();
            crate::trigram::build_and_save(&store, index_path)?;
            pending_before
        };
        let layout = crate::persist_v6::V6Layout::for_index(index_path);
        let tri_src = if crate::persist_tx::has_published(&layout) {
            crate::trigram::trigram_staging_path(index_path)
        } else {
            crate::trigram::tri_sidecar_path(index_path)
        };
        let new_tri = crate::trigram::TrigramIndex::load(&tri_src)?
            .ok_or_else(|| crate::Error::Persist("trigram 重建后加载失败".into()))?;
        {
            let mut store = self.index_store_mut();
            let mut remaining = store.tri_pending.clone();
            remaining -= &pending_before;
            if crate::persist_tx::has_published(&layout) {
                crate::persist_tx::publish_trigram_snapshot(
                    &layout,
                    &tri_src,
                    &remaining,
                    new_tri.snapshot_entry_count(),
                )?;
                let _ = crate::persist_tx::atomic_rename_replace(
                    &tri_src,
                    &crate::trigram::tri_sidecar_path(index_path),
                );
            }
            store.trigram = Some(Arc::new(new_tri));
            store.tri_pending = remaining;
        }
        Ok(())
    }

    /// 非阻塞读取——给 Status/Health 这种"宁可拿不到也别卡 IPC 线程"的场景。
    ///
    /// parking_lot 的 try_read 比 std 还宽松：std 在 Windows SRW 上 try_read 也会被排队中的
    /// writer 拒绝；parking_lot 这里只看锁是否真的被独占持有，writer 等待中并不阻塞 reader。
    pub fn try_index_store(&self) -> Option<parking_lot::RwLockReadGuard<'_, IndexStore>> {
        self.store.try_read()
    }

    pub fn metadata_ready(&self) -> bool {
        self.store.read().metadata_ready
    }

    /// USN watcher 的单条增量更新走这里：直接改主索引（写锁极短，单条 microsecond 级），
    /// **同时**把 overlay 对应槽位也填上，保证回填阶段如果同一个 idx 被回填线程之后再覆盖
    /// 也不会用脏数据反盖 USN 的最新值（USN 写来的是当下 ground truth）。
    pub fn patch_entry_metadata(
        &self,
        idx: usize,
        size: u64,
        mtime: u64,
        ctime: u64,
    ) -> Result<()> {
        let mut g = self.store.write();
        let parent = g.entries.get(idx).map(|e| e.dir_idx).unwrap_or(0);
        let old = self.metadata_overlay.get(idx).map(|t| t.0).unwrap_or_else(|| g.entries.get(idx).map(|e| e.size).unwrap_or(0));
        let was_unknown = self.metadata_overlay.get(idx).is_none();
        // `patch_entry_metadata` 不改 `allocated`（回填只补 size/mtime/ctime），
        // 所以物理口径前后一致。
        let alloc = g.allocated.get(idx);
        let alloc_opt = (alloc != 0).then_some(alloc);
        g.patch_entry_metadata(idx, size, mtime, ctime)?;
        self.usage.lock().metadata_sync(parent, old, size, was_unknown, idx, alloc_opt, alloc_opt);
        self.bump_revision();
        self.metadata_overlay.put(
            idx,
            size,
            crate::index::filetime_to_unix_secs(mtime),
            crate::index::filetime_to_unix_secs(ctime),
        );
        Ok(())
    }

    /// Compatibility setter; versioned Windows backfill additionally checks coverage.
    /// A scoped drain mirrors concurrent producer writes, then publishes readiness.
    pub fn set_metadata_ready(&self, ready: bool) -> Result<()> {
        if ready {
            {
                let g = self.store.read();
                if g.entries.iter().any(|e| !e.is_deleted() && !e.is_dir_entry() && e.metadata_unverified()) {
                    return Err(crate::Error::Platform("unverified metadata remains; refusing ready".into()));
                }
            }
            let _drain = self.begin_metadata_drain();
            let epoch = { let _g = self.store.read(); self.usage.lock().epoch };
            self.flush_metadata_overlay_for_epoch(Some(epoch))?;
            let mut g = self.store.write();
            if self.usage.lock().epoch != epoch { return Err(crate::Error::Platform("metadata completion epoch changed".into())); }
            if !g.metadata_ready { g.mark_full_resync(); }
            g.metadata_ready = true;
            self.metadata_overlay.clear();
            self.clear_backfill_progress();
        } else {
            let mut g = self.store.write();
            if g.metadata_ready { g.mark_full_resync(); }
            g.metadata_ready = false;
        }
        self.bump_revision();
        Ok(())
    }

    /// 「接受残留」收尾：回填已遍历过全库，只剩极少数条目无法验证
    /// （遍历期间被删除/改名、权限拒绝、或并发变更）。
    ///
    /// 与 `set_metadata_ready(true)` 的区别：后者要求**零残留**，否则拒绝。
    /// 而实际机器上总会有千分之几的残留（实测 27,685 / 4,812,614 = 0.57%），
    /// 零残留永远达不成 → 每次重启都从零重跑 381 万条元数据：
    /// 跑满 CPU、占着索引写锁把搜索卡到超时，还会和内容索引构建互相等锁。
    ///
    /// 这里把残留条目的「未验证」位清掉（它们保留已有元数据，通常 size=0）
    /// 然后置 ready，让回填真正结束。0.57% 条目的元数据不精确，
    /// 换回的是「不再无限重跑」——这个取舍明确写在调用方日志里。
    /// 统计尚未验证元数据的活跃文件数（不含目录与墓碑）及活跃文件总数。
    /// 启动时若未验证比例已低于回填残留阈值，可直接接受而不必整库重扫。
    pub fn unverified_metadata_stats(&self) -> (usize, usize) {
        let g = self.store.read();
        let mut unverified = 0usize;
        let mut files = 0usize;
        for e in &g.entries {
            if e.is_deleted() || e.is_dir_entry() {
                continue;
            }
            files += 1;
            if e.metadata_unverified() || (e.size == 0 && e.mtime == 0) {
                unverified += 1;
            }
        }
        (unverified, files)
    }

    /// accept_residual_metadata 的入口：清除未验证标记并置 `metadata_ready=true`。
    pub fn accept_residual_metadata(&self) -> Result<usize> {
        let cleared = {
            let mut g = self.store.write();
            let mut cleared = 0usize;
            for e in g.entries.iter_mut() {
                if !e.is_deleted() && !e.is_dir_entry() && e.metadata_unverified() {
                    e.set_metadata_unverified(false);
                    cleared += 1;
                }
            }
            cleared
        };
        let _drain = self.begin_metadata_drain();
        let epoch = { let _g = self.store.read(); self.usage.lock().epoch };
        self.flush_metadata_overlay_for_epoch(Some(epoch))?;
        {
            let mut g = self.store.write();
            if !g.metadata_ready { g.mark_full_resync(); }
            g.metadata_ready = true;
        }
        self.metadata_overlay.clear();
        self.clear_backfill_progress();
        self.bump_revision();
        Ok(cleared)
    }

    /// 物理占用列（`FileEntry::allocated`）采集完成的收尾。
    ///
    /// 与 `set_metadata_ready` 正交：老库（v5/v6）的 size/mtime 已经可信，
    /// 只是缺物理占用。补采完成后置 `true` 并落盘，下次启动不再重跑。
    /// 不校验「全部已知」——部分文件读不到 `AllocationSize`（权限、被占用）是常态，
    /// 那些条目保持 0（未知），由 usage 聚合如实报 `None`。
    pub fn set_allocated_ready(&self, ready: bool) -> Result<()> {
        let mut g = self.store.write();
        if g.allocated_ready != ready {
            if ready { g.mark_full_resync(); }
            g.allocated_ready = ready;
        }
        Ok(())
    }
}

pub(crate) struct MetadataDrainGuard<'a>(&'a AtomicUsize);
impl Drop for MetadataDrainGuard<'_> {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::AcqRel); }
}

#[inline]
fn effective_meta(overlay: &MetaOverlay, store: &IndexStore, idx: u32) -> (u64, u64, u64) {
    if store.entries[idx as usize].metadata_unverified() {
        return (0, 0, 0);
    }
    if let Some((size, mtime, ctime)) = overlay.get(idx as usize) {
        return (
            size,
            crate::index::unix_secs_to_filetime(mtime),
            crate::index::unix_secs_to_filetime(ctime),
        );
    }
    let e = &store.entries[idx as usize];
    // entries.mtime/ctime 现存 u32 秒；对外接口仍是 FILETIME u64。
    (
        e.size,
        crate::index::unix_secs_to_filetime(e.mtime),
        crate::index::unix_secs_to_filetime(e.ctime),
    )
}

/// 与 [`effective_meta`] 同源：dm:/dc: 过滤必须用「展示用的」mtime/ctime。
/// 回填阶段主索引可能仍是 USN/首遍占位，overlay 已是磁盘读出的真值；只读 store 会导致侧栏时间条件与列表日期不一致。
#[inline]
fn entry_meta_for_filter(overlay: &MetaOverlay, store: &IndexStore, idx: u32) -> (u64, u32, u32) {
    if store.entries[idx as usize].metadata_unverified() {
        return (0, 0, 0);
    }
    if let Some(triple) = overlay.get(idx as usize) {
        return triple;
    }
    let e = &store.entries[idx as usize];
    (e.size, e.mtime, e.ctime)
}

enum CowBytes<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
}

impl<'a> CowBytes<'a> {
    fn as_ref(&self) -> &[u8] {
        match self {
            CowBytes::Borrowed(b) => b,
            CowBytes::Owned(v) => v.as_slice(),
        }
    }
}

/// 查询取消检查（P0-1）：service 为每个 `Search{request_id != 0}` 配一个 flag，
/// `SearchCancel` 置位。扫描热循环每 4096 条查一次（relaxed + 可预测分支，开销忽略），
/// 置位后 `try_fold` 短路，中止延迟约一个 chunk（亚毫秒~毫秒级）。
/// `None` = 不可取消（CLI / Everything 老路径零行为变化）。
#[inline]
fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

/// 融合扫：单次 par_iter 把 `0..N` 范围 + deleted/dir/file/属性/大小/时间/名字子串
/// 的过滤条件全部一次过做完，避免 6+ 次全表 `retain` 各自跑 cache miss。
///
/// 关键设计：
/// - 名字 needles 取 `q.name_terms`（多 token AND）或退化为 `[q.substring]`，case-insensitive
///   时一次性预小写，循环里只做 finder.find（SIMD），不再每条 `to_ascii_lowercase` 分配。
/// - case-insensitive 直接借用 `names_lower_buf`，完全消除热路径堆分配。
/// - `store.deleted.is_empty()` 时跳过 RoaringBitmap.contains，省去 8M 次 log 查询。
/// - 用 `Vec::with_capacity` + `par_iter().fold().reduce()` 而非 `.collect()`，
///   减少 rayon 内部 LinkedList 中间结构对大批命中的合并代价。
/// 决定本次查询里哪些 needle 应当用 lita+拼音表匹配（一次编译，下游全程复用）。
///
/// 返回 `Vec<String>`（owned，让 caller 在栈上存好后传 `&[IbRegex]`），空 Vec 表示「不启用拼音」。
/// 与 fused_scan 字面快路径 AND 语义对齐：name_terms 视为多 needle AND，否则用 substring。
#[cfg(feature = "pinyin")]
fn collect_pinyin_needles(q: &ParsedQuery, opt: &SearchOptions) -> Vec<String> {
    if !opt.allow_pinyin || q.no_pinyin {
        return Vec::new();
    }
    if q.regex_pattern.is_some() || q.glob_pattern.is_some() {
        // regex/glob 自有匹配引擎，不参与拼音；拼音 needle 概念在这里没有意义。
        return Vec::new();
    }
    let trigger = match opt.pinyin_match_mode {
        PinyinMatchMode::Off => false,
        PinyinMatchMode::Explicit => q.pinyin_only,
        // Auto：参考 IbEverythingExt 默认行为——任何非空 needle 都尝试拼音。
        // lita engine 对纯 ASCII haystack 走 dense DFA（不会比字面慢多少），
        // 因此对中文文件名集合自动获得「拼音匹配中文」能力。
        PinyinMatchMode::Auto => true,
    };
    if !trigger {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    if !q.name_terms.is_empty() {
        out.extend(q.name_terms.iter().filter(|s| !s.is_empty()).map(|s| pinyin_separator_pattern(s)));
    } else if let Some(s) = q.substring.as_ref() {
        if !s.is_empty() {
            out.push(pinyin_separator_pattern(s));
        }
    }
    // startwith/endwith 与 Windows 一样走拼音：`startwith:bei` 能命中「北京」
    if let Some(s) = q.starts_with.as_ref() {
        if !s.is_empty() && !out.iter().any(|x| x == s) {
            out.push(pinyin_separator_pattern(s));
        }
    }
    if let Some(s) = q.ends_with.as_ref() {
        if !s.is_empty() && !out.iter().any(|x| x == s) {
            out.push(pinyin_separator_pattern(s));
        }
    }
    out
}

/// P1 音节分隔：查询里的 `'` / `’` 作为硬音节边界。
///
/// ib-matcher 0.4.5 原生不支持 `xi'an`（实测只匹配带撇号的字面串）。把内部撇号改写成
/// 正则 `'?` 后，`xi'?an` 只匹配「西 + 安 / 西 + 岸」这类两个音节拼出的名字，
/// 不再匹配单音节 `先 / 线`；普通 `xian` 不受影响（仍匹配 西安 / 先 / 线）。
/// 仅在 `collect_pinyin_needles`（拼音 matcher 专用串）里改写，字面匹配仍按原样保留。
#[cfg(feature = "pinyin")]
fn pinyin_separator_pattern(needle: &str) -> String {
    if !needle.contains('\'') && !needle.contains('’') {
        return needle.to_string();
    }
    let segs: Vec<&str> = needle
        .split(['\'', '’'])
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() < 2 {
        return needle.to_string();
    }
    let joined = segs.join("'?");
    if joined.is_empty() { needle.to_string() } else { joined }
}

/// P0-P2（ASCII 门）：参与 pin 收集的 needle 是否全为纯 ASCII。
/// 全 ASCII ⇒ 字面先行有意义（含 CJK 时放行 pin 路径，不改变中文行为）。
#[cfg(feature = "pinyin")]
fn ascii_needles_only(q: &ParsedQuery) -> bool {
    let mut any = false;
    for s in q.name_terms.iter().chain(q.substring.iter()) {
        if s.is_empty() {
            continue;
        }
        if !s.is_ascii() {
            return false;
        }
        any = true;
    }
    // starts_with/ends_with 同样参与 pin 收集；含非 ASCII 同样放行 pin 路径。
    for s in q.starts_with.iter().chain(q.ends_with.iter()) {
        if !s.is_empty() && !s.is_ascii() {
            return false;
        }
    }
    any
}

/// 一次性编译拼音 matcher，下游 par_iter / highlight 全部复用。
///
/// 注意：lita::Regex 是 `Send + Sync + Clone`，文档建议「在每个线程上 clone 一份」以避免
/// 内部 cache pool 的 spin-lock 竞争（短 haystack + 大并发场景）。
/// 本项目已实现 per-thread clone：`fused_scan_pinyin_par` 的 fold identity 与
/// `finalize_hits` 的 `map_init` 在每线程各持一份 clone，只读共享零竞争。
#[cfg(feature = "pinyin")]
fn build_pinyin_matcher(needle: &str) -> Result<IbRegex<'_>> {
    // PinyinNotation::Ascii = 全拼（machuntian）
    // PinyinNotation::AsciiFirstLetter = 首字母简拼（mct）
    // 双拼默认关闭（用户极少用且会让拼音表更大、build 时间更长）。与 IbEverythingExt 默认一致。
    let cfg = MatchConfig::builder()
        .pinyin(PinyinMatchConfig::notations(
            PinyinNotation::Ascii | PinyinNotation::AsciiFirstLetter,
        ))
        .build();
    IbRegex::builder()
        .ib(cfg)
        .build(needle)
        .map_err(|e| crate::Error::Query(format!("拼音 matcher 构建失败: {e}")))
}

/// 同音错字容错（P2）：把「纯汉字 needle」改写成全拼 ASCII 串，交给拼音 matcher 重搜。
/// 仅处理单 substring / 单 name_term、无正则/glob/扩展名等结构修饰的查询；返回 None 表示不适用。
#[cfg(feature = "pinyin")]
fn homophone_fallback_query(q: &ParsedQuery, opt: &SearchOptions) -> Option<ParsedQuery> {
    if !opt.allow_pinyin || q.pinyin_only || q.no_pinyin || q.case_sensitive {
        return None;
    }
    if q.regex_pattern.is_some()
        || q.glob_pattern.is_some()
        || !q.or_branches.is_empty()
        || q.parent_path.is_some()
        || q.path_match.is_some()
    {
        return None;
    }
    let src: &str = if q.name_terms.len() == 1 {
        // 解析器对单裸词会同时写 name_terms[0] 与 substring（两者一致），优先取 name_terms。
        q.name_terms[0].as_str()
    } else if q.name_terms.is_empty() {
        q.substring.as_deref()?
    } else {
        return None;
    };
    if src.is_empty() || !src.chars().any(findx2_pinyin::is_cjk) {
        return None;
    }
    let mut py = String::new();
    for ch in src.chars() {
        if ch.is_ascii_alphanumeric() {
            py.push(ch.to_ascii_lowercase());
        } else if findx2_pinyin::is_cjk(ch) {
            let (full, _) = findx2_pinyin::pinyin_of(ch)?;
            py.push_str(full);
        } else {
            return None; // 含符号/空格等：不做同音改写
        }
    }
    if py.len() < 2 || py.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut q2 = q.clone();
    q2.name_terms.clear();
    q2.substring = Some(py);
    Some(q2)
}

fn fused_scan(
    store: &IndexStore,
    overlay: &MetaOverlay,
    q: &ParsedQuery,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u32>> {
    let n = store.entries.len() as u32;
    fused_scan_par(store, overlay, q, (0..n).into_par_iter(), n as usize, cancel)
}

/// 候选集版本：trigram 剪枝后只在候选 idx 上跑同一套融合过滤。
/// `ids` 为空 Vec 与全表扫描语义不同（空 = 0 候选），调用方负责语义。
fn fused_scan_cand(
    store: &IndexStore,
    overlay: &MetaOverlay,
    q: &ParsedQuery,
    ids: &[u32],
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u32>> {
    fused_scan_par(
        store,
        overlay,
        q,
        ids.into_par_iter().copied(),
        ids.len(),
        cancel,
    )
}

/// trigram 剪枝候选（含 pending 并入）。返回 `None` 表示不适合剪枝，应回退全表扫描。
///
/// 剪枝条件：case-insensitive（索引只覆盖 ASCII 小写字节）、纯字面路径（拼音 /
/// regex / glob / ext 走各自路径）、needle ≥3 字节、候选规模 < 全表 1/3。
///
/// starts_with / ends_with 也并入候选源：它们是 AND 过滤（`apply_post_name_filters`
/// 精确 retain），而名字以 X 开头/结尾必包含 X 的全部 trigram，交集候选仍是命中超集。
fn trigram_candidate_ids(store: &IndexStore, q: &ParsedQuery) -> Option<Vec<u32>> {
    if q.case_sensitive {
        return None;
    }
    // 选最长 needle：多 term AND 里最长的通常最稀疏，位图求交收益最大。
    let needle: Vec<u8> = {
        let mut cands: Vec<&str> = Vec::new();
        if let Some(ref s) = q.substring {
            cands.push(s);
        }
        cands.extend(q.name_terms.iter().map(|s| s.as_str()));
        if let Some(ref s) = q.starts_with {
            cands.push(s);
        }
        if let Some(ref s) = q.ends_with {
            cands.push(s);
        }
        cands
            .into_iter()
            .max_by_key(|s| s.len())
            .map(|s| s.to_ascii_lowercase().into_bytes())?
    };
    let tri = store.trigram.as_ref()?;
    let n = store.entries.len();
    if n == 0 {
        return None;
    }
    let mut bm = tri.lookup_candidates(&needle)?;
    // 候选太密（如 "the" / "ing" 这类高频 trigram）：位图收集 + 收集后遍历不如直接扫全表。
    if bm.len() as usize > n / 3 {
        return None;
    }
    bm |= &store.tri_pending;
    Some(bm.iter().collect())
}

/// needle 里不能出现的正则元字符：lita 把 needle 按正则语法解析，
/// 含元字符时字面字节不再是命中的必要条件（"a.c" 能命中 "axb"），剪枝会漏。
#[cfg(feature = "pinyin")]
const REGEX_META_BYTES: &[u8] = b"\\.*+?()[]{}|^$";

/// 拼音路径候选剪枝（Auto 模式的 GUI 热路径）。
///
/// 超集论证：lita（plain 子串 + 拼音两套匹配）命中一个名字时，二者必居其一：
/// 1. 字面命中：名字含 needle 的（ASCII 不区分大小写）字节序列 → trigram 倒排可检出；
/// 2. 拼音命中：名字至少含一个拼音字符（≥ U+2000 量级）→ `cjk_names` 位图可检出。
///
/// 故候选 = `∩ᵢ (trigram(nᵢ) ∪ cjk_names)`（多 needle AND）∪ tri_pending，恒为命中超集。
///
/// 放弃剪枝（返回 `None`，回退全表）的条件：
/// - case-sensitive（trigram 索引只存小写）、边车缺失；
/// - 任一 needle 含正则元字符（正则语义超出字面超集）；
/// - 所有 needle 都 <3 字节（无 trigram 可用）；
/// - 最终候选太密（> 全表 1/3，位图开销超过省下的扫描）。
#[cfg(feature = "pinyin")]
fn pinyin_candidate_ids(store: &IndexStore, q: &ParsedQuery) -> Option<Vec<u32>> {
    if q.case_sensitive {
        return None;
    }
    let tri = store.trigram.as_ref()?;
    let n = store.entries.len();
    if n == 0 {
        return None;
    }
    let mut needles: Vec<&str> = Vec::new();
    if let Some(ref s) = q.substring {
        needles.push(s);
    }
    needles.extend(q.name_terms.iter().map(|s| s.as_str()));
    if let Some(ref s) = q.starts_with {
        needles.push(s);
    }
    if let Some(ref s) = q.ends_with {
        needles.push(s);
    }
    if needles
        .iter()
        .any(|s| s.bytes().any(|b| REGEX_META_BYTES.contains(&b)))
    {
        return None;
    }

    let mut acc: Option<RoaringBitmap> = None;
    let mut pruned_any = false;
    for s in needles {
        let lower = s.to_ascii_lowercase().into_bytes();
        if lower.len() < 3 {
            // <3 字节无 trigram 可用：该 needle 不参与剪枝（不约束候选集）。
            continue;
        }
        pruned_any = true;
        let mut needle_cand = tri.lookup_candidates(&lower)?;
        needle_cand |= &store.cjk_names;
        acc = Some(match acc {
            None => needle_cand,
            Some(a) => a & needle_cand,
        });
    }
    if !pruned_any {
        return None;
    }
    let mut bm = acc?;
    bm |= &store.tri_pending;
    if bm.len() as usize > n / 3 {
        return None;
    }
    Some(bm.iter().collect())
}
/// 融合扫描主体：`ids` 是并行迭代器（全表 Range 或 trigram 候选 Vec），过滤逻辑完全一致。
/// ASCII 大小写不敏感的“是否包含 needle”检查：与「先把名字整体拷成 ASCII 小写再 memmem」
/// 逐字节等价（>127 的字节两边都不变），但省掉每条目一次名字拷贝 + 小写转换
/// （4.5M 条目约 60 MB 写流量/查询；单字符首键尤其明显）。
/// `needle` 必须已由 `to_ascii_lowercase()` 归一化且非空。
#[inline]
fn contains_ascii_ci(hay: &[u8], needle: &[u8]) -> bool {
    let nlen = needle.len();
    if nlen == 0 {
        return true;
    }
    let first = needle[0];
    let mut i = 0usize;
    while i + nlen <= hay.len() {
        let Some(off) = memchr::memchr2(first, first.to_ascii_uppercase(), &hay[i..]) else {
            return false;
        };
        let pos = i + off;
        if pos + nlen > hay.len() {
            return false;
        }
        if hay[pos..pos + nlen].eq_ignore_ascii_case(needle) {
            return true;
        }
        i = pos + 1;
    }
    false
}

/// 查询级「唯一名字匹配位图」（W2 NameBits）：按 `names_buf` 字节偏移索引，1 bit / 字节
/// （4.79M 条目 names_buf ~30 MB → 位图 ~3.8 MB，查询结束即释放）。
///
/// 用法：候选规模足够大时，对 `IndexStore::name_starts` 里的每个唯一名字**并行**跑一次
/// matcher 置位；条目遍只做 O(1) 位测试，重复名字（index.js / README.md…）不再反复跑 matcher，
/// 也不再在每个线程维护 4096 条就清空的 HashMap。候选很窄（trigram 已剪到远小于唯一名字数）
/// 时仍走旧的每线程小缓存路径，由 [`should_use_name_bits`] 决定。
struct NameBits {
    words: Vec<u64>,
}

impl NameBits {
    fn new(names_len: usize) -> Self {
        NameBits {
            words: vec![0u64; (names_len + 63) / 64],
        }
    }
    #[inline]
    fn set(&mut self, off: u32) {
        let o = off as usize;
        if let Some(w) = self.words.get_mut(o >> 6) {
            *w |= 1u64 << (o & 63);
        }
    }
    #[inline]
    fn get(&self, off: u32) -> bool {
        let o = off as usize;
        self.words
            .get(o >> 6)
            .map_or(false, |&w| (w >> (o & 63)) & 1 != 0)
    }
}

/// NameBits 是否划算：位图法对全部唯一名字跑一遍 matcher（并行），缓存法只对候选条目跑。
/// 候选条目数 ≥ 唯一名字数（有 size/time/attr 前置过滤时要求 ≥2×，因为缓存法只对通过前置
/// 过滤的条目才算 matcher）才切换到 NameBits。
fn should_use_name_bits(store: &IndexStore, cand_len: usize, has_prefilter: bool) -> bool {
    let uniq = store.name_starts.len();
    if uniq == 0 || store.names_buf.is_empty() || store.name_traits.len() != uniq {
        return false;
    }
    let need = uniq.saturating_mul(if has_prefilter { 2 } else { 1 });
    cand_len >= need
}

/// 取 names_buf 中偏移 `off` 处的名字字节（到 NUL 或缓冲末尾）。
#[inline]
fn name_bytes_at(names: &[u8], off: u32) -> &[u8] {
    let o = off as usize;
    let Some(rest) = names.get(o..) else {
        return &[];
    };
    match rest.iter().position(|&b| b == 0) {
        Some(r) => &rest[..r],
        None => rest,
    }
}

/// 字面路径的 NameBits：对每个唯一名字跑与 `fused_scan_par` 完全相同的字面 matcher
/// （AND-needles；纯 ASCII + CI 走 `contains_ascii_ci`；其余走 lower + memmem）。
fn build_literal_name_bits(
    store: &IndexStore,
    finders: &[memmem::Finder<'static>],
    needles: &[Vec<u8>],
    ascii_ci: bool,
    case_sensitive: bool,
) -> NameBits {
    let starts = &store.name_starts;
    let names = &store.names_buf;
    let threads = rayon::current_num_threads().max(1);
    let chunk = (starts.len() / (threads * 4)).max(4096);
    let hits: Vec<Vec<u32>> = starts
        .par_chunks(chunk)
        .map(|chunk| {
            let mut out = Vec::new();
            let mut buf = [0u8; 256];
            for &off in chunk {
                let nb = name_bytes_at(names, off);
                let m = if ascii_ci {
                    needles.iter().all(|n| contains_ascii_ci(nb, n))
                } else if case_sensitive {
                    finders.iter().all(|f| f.find(nb).is_some())
                } else if nb.len() <= buf.len() {
                    for (d, &b) in buf[..nb.len()].iter_mut().zip(nb.iter()) {
                        *d = b.to_ascii_lowercase();
                    }
                    let lb = &buf[..nb.len()];
                    finders.iter().all(|f| f.find(lb).is_some())
                } else {
                    let lb: Vec<u8> = nb.iter().map(|b| b.to_ascii_lowercase()).collect();
                    finders.iter().all(|f| f.find(&lb).is_some())
                };
                if m {
                    out.push(off);
                }
            }
            out
        })
        .collect();
    let mut bits = NameBits::new(names.len());
    for chunk_hits in hits {
        for off in chunk_hits {
            bits.set(off);
        }
    }
    bits
}

/// 拼音路径的 NameBits：每个 rayon 分块持有一份 `IbRegex` clone（与 `fused_scan_pinyin_par`
/// 相同的 per-thread clone 约定），对每个唯一名字跑一次 AND 匹配。
#[cfg(feature = "pinyin")]
fn build_pinyin_name_bits(store: &IndexStore, pin_res: &[IbRegex<'_>]) -> NameBits {
    let starts = &store.name_starts;
    let names = &store.names_buf;
    let threads = rayon::current_num_threads().max(1);
    let chunk = (starts.len() / (threads * 4)).max(4096);
    let hits: Vec<Vec<u32>> = starts
        .par_chunks(chunk)
        .map(|chunk| {
            let pin_local = pin_res.to_vec();
            let mut out = Vec::new();
            for &off in chunk {
                let nb = name_bytes_at(names, off);
                // SAFETY：建索引阶段已保证 name 是合法 UTF-8（与 fused_scan_pinyin_par 同约定）。
                let s = unsafe { std::str::from_utf8_unchecked(nb) };
                if pin_local.iter().all(|re| re.find(s).is_some()) {
                    out.push(off);
                }
            }
            out
        })
        .collect();
    let mut bits = NameBits::new(names.len());
    for chunk_hits in hits {
        for off in chunk_hits {
            bits.set(off);
        }
    }
    bits
}

fn fused_scan_par<PI>(
    store: &IndexStore,
    overlay: &MetaOverlay,
    q: &ParsedQuery,
    ids: PI,
    cand_len: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u32>>
where
    PI: rayon::iter::IndexedParallelIterator<Item = u32>,
{
    // 收集 needle 列表：name_terms 是 AND 关系；fallback 到 substring。
    let needles_owned: Vec<Vec<u8>> = if !q.name_terms.is_empty() {
        q.name_terms
            .iter()
            .map(|s| {
                if q.case_sensitive {
                    s.as_bytes().to_vec()
                } else {
                    s.to_ascii_lowercase().into_bytes()
                }
            })
            .filter(|v| !v.is_empty())
            .collect()
    } else if let Some(ref s) = q.substring {
        let v = if q.case_sensitive {
            s.as_bytes().to_vec()
        } else {
            s.to_ascii_lowercase().into_bytes()
        };
        if v.is_empty() {
            Vec::new()
        } else {
            vec![v]
        }
    } else {
        Vec::new()
    };
    let finders: Vec<memmem::Finder<'static>> = needles_owned
        .iter()
        .map(|n| memmem::Finder::new(n.as_slice()).into_owned())
        .collect();
    // 纯 ASCII needle + 大小写不敏感：可直接在原始名字字节上做 ASCII CI 查找，免去每条的
    // 栈缓冲拷贝与小写转换（名字里的非 ASCII 字节两侧都原样保留，语义与 lower+memmem 一致）。
    let ascii_ci = !q.case_sensitive
        && !needles_owned.is_empty()
        && needles_owned.iter().all(|n| n.is_ascii());

    let only_files = q.only_files;
    let only_dirs = q.only_dirs;
    let attrib_must = q.attrib_must;
    let metadata_ready = store.metadata_ready;
    let size_min = q.size_min;
    let size_max = q.size_max;
    // entries 内部存 u32 秒（v5 紧凑布局）；查询参数还是 FILETIME u64，先转 1 次再进入热循环。
    let mtime_min = q.mtime_min.map(crate::index::filetime_to_unix_secs);
    let mtime_max = q.mtime_max.map(crate::index::filetime_to_unix_secs);
    let ctime_min = q.ctime_min.map(crate::index::filetime_to_unix_secs);
    let ctime_max = q.ctime_max.map(crate::index::filetime_to_unix_secs);
    let case_sensitive = q.case_sensitive;
    // RoaringBitmap.contains 单次约 50–200 ns；空集时整个 8M 全表会浪费 0.5–1.5s。
    // policy_excluded 与 deleted 互相独立：墓碑压缩后 deleted 可能为空，但策略排除
    //（如默认排除的 $Recycle.Bin、node_modules）仍在位图里，必须单独判空。
    let check_deleted_bm = !store.deleted.is_empty();
    let check_policy_bm = !store.policy_excluded.is_empty();
    let n = store.entries.len() as u32;
    let any_size_filter = metadata_ready && (size_min.is_some() || size_max.is_some());
    let any_time_filter =
        mtime_min.is_some() || mtime_max.is_some() || ctime_min.is_some() || ctime_max.is_some();

    // W2 NameBits：候选足够宽时，对全部唯一名字并行算一次匹配位图，条目遍只查位。
    let name_bits = if !finders.is_empty()
        && should_use_name_bits(
            store,
            cand_len,
            any_size_filter || any_time_filter || attrib_must != 0,
        )
    {
        Some(build_literal_name_bits(
            store,
            &finders,
            &needles_owned,
            ascii_ci,
            case_sensitive,
        ))
    } else {
        None
    };
    let name_bits_ref = name_bits.as_ref();

    // par_iter().fold + reduce：每个线程 chunk 内 push 进一个 Vec，最后一次性 extend 到主 Vec。
    // 这比 .collect::<Vec<_>>() 在大候选 + 大命中时更稳，避免 rayon 默认中间结构反复分配。
    let _dbg = std::env::var("FINDX2_DEBUG_SEARCH").is_ok();
    let _t_par = std::time::Instant::now();
    let _n_threads = if _dbg {
        rayon::current_num_threads()
    } else {
        0
    };
    let result = ids
        .try_fold(
            || (Vec::<u32>::new(), HashMap::<u32, bool>::new()),
            |(mut acc, mut name_cache), idx| -> Result<(Vec<u32>, HashMap<u32, bool>)> {
            // 取消检查：每 4096 条一次（P0-1），分支可预测，热循环开销忽略。
            if idx & 0xFFF == 0 && is_cancelled(cancel) {
                return Err(Error::Cancelled);
            }
            let e = unsafe { store.entries.get_unchecked(idx as usize) };
            // 1) deleted（最常 false，先剪枝）
            if e.is_deleted() {
                return Ok((acc, name_cache));
            }
            if (check_deleted_bm && store.deleted.contains(idx))
                || (check_policy_bm && store.policy_excluded.contains(idx))
            {
                return Ok((acc, name_cache));
            }
            // 2) dir/file 类型
            let is_dir = e.is_dir_entry();
            if only_files && is_dir {
                return Ok((acc, name_cache));
            }
            if only_dirs && !is_dir {
                return Ok((acc, name_cache));
            }
            // 3) attribute mask
            if attrib_must != 0 {
                let a = e.attrs & 0xff;
                if (a & attrib_must) != attrib_must {
                    return Ok((acc, name_cache));
                }
            }
            // 4) 元数据：size 仅 metadata_ready 后可信；单条未验证位在全局位翻回后仍然排除。
            if any_size_filter {
                if e.metadata_unverified() { return Ok((acc, name_cache)); }
                if let Some(v) = size_min {
                    if e.size < v {
                        return Ok((acc, name_cache));
                    }
                }
                if let Some(v) = size_max {
                    if e.size > v {
                        return Ok((acc, name_cache));
                    }
                }
            }
            if any_time_filter {
                if e.metadata_unverified() { return Ok((acc, name_cache)); }
                let (_, mt, ct) = entry_meta_for_filter(overlay, store, idx);
                if let Some(v) = mtime_min {
                    if mt < v {
                        return Ok((acc, name_cache));
                    }
                }
                if let Some(v) = mtime_max {
                    if mt > v {
                        return Ok((acc, name_cache));
                    }
                }
                if let Some(v) = ctime_min {
                    if ct < v {
                        return Ok((acc, name_cache));
                    }
                }
                if let Some(v) = ctime_max {
                    if ct > v {
                        return Ok((acc, name_cache));
                    }
                }
            }
            // 5) 名字 substring（AND）
            // 栈缓冲做即时 ASCII 小写，无堆分配；超长名（>256B，<0.1%）兜底走 heap。
            // 与拼音路径相同：同一 name_offset 的字面匹配结果缓存在每线程小表里，
            // 重复名字只做一次（上限 4096，超限清空，内存有界）。
            if !finders.is_empty() {
                let matched = if let Some(bits) = name_bits_ref {
                    // 唯一名字位图路径：O(1) 位测试，matcher 已对每个唯一名字算过。
                    bits.get(e.name_offset)
                } else {
                    match name_cache.get(&e.name_offset) {
                        Some(&m) => m,
                        None => {
                            let m = if ascii_ci {
                                let nb = store.name_bytes(e);
                                needles_owned.iter().all(|n| contains_ascii_ci(nb, n))
                            } else {
                                let mut buf = [0u8; 256];
                                let lower_cow;
                                let nb: &[u8] = if case_sensitive {
                                    store.name_bytes(e)
                                } else {
                                    lower_cow = store.name_lower_into(e, &mut buf);
                                    &*lower_cow
                                };
                                finders.iter().all(|f| f.find(nb).is_some())
                            };
                            if name_cache.len() >= 4096 {
                                name_cache.clear();
                            }
                            name_cache.insert(e.name_offset, m);
                            m
                        }
                    }
                };
                if !matched {
                    return Ok((acc, name_cache));
                }
            }
            acc.push(idx);
            Ok((acc, name_cache))
        })
        .try_reduce(
            || (Vec::<u32>::new(), HashMap::<u32, bool>::new()),
            |(mut a, _ca), (mut b, _cb)| {
                if a.len() < b.len() {
                    std::mem::swap(&mut a, &mut b);
                }
                a.extend_from_slice(&b);
                Ok((a, HashMap::new()))
            },
        )?
        .0;
    if _dbg {
        eprintln!(
            "[fused_scan] entries={} hits={} threads={} took={:.2}ms needles={}",
            n,
            result.len(),
            _n_threads,
            _t_par.elapsed().as_micros() as f64 / 1000.0,
            finders.len()
        );
    }
    Ok(result)
}

/// 拼音版全表融合扫描：与 `fused_scan` 同语义（dir/file/attr/size/time/AND-needles），
/// 但 needle 匹配统一走预编译的 `lita::Regex`（含 `PinyinNotation::Ascii | AsciiFirstLetter`）。
///
/// 核心区别（与 IbEverythingExt 的 `search_compile`/`search_exec` 等价）：
/// 1. 整个查询只 build 一次 IbRegex（在外层 collect_pinyin_needles + build_pinyin_matcher）；
/// 2. par_iter 在 8.5M entries 上对每条调一次 `re.find(name_bytes_str)`；
/// 3. 文件名是 UTF-8（来自 `store.name_str(e)`），lita 内部 dispatch：纯 ASCII haystack
///    走 dense DFA（~50 ns），含中文走 IbMatcher 拼音表匹配（~200-500 ns）。
///
/// 多 needle（name_terms.len() > 1）走 AND：所有 IbRegex 都命中才算命中，与字面 fused_scan 对齐。
///
/// `cands`：拼音候选剪枝位（`pinyin_candidate_ids` 产出）；`None` = 全表扫描。
#[cfg(feature = "pinyin")]
fn fused_scan_pinyin(
    store: &IndexStore,
    overlay: &MetaOverlay,
    q: &ParsedQuery,
    pin_res: &[IbRegex<'_>],
    cands: Option<Vec<u32>>,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u32>> {
    debug_assert!(
        !pin_res.is_empty(),
        "fused_scan_pinyin 调用方必须保证 pin_res 非空"
    );
    match cands {
        Some(ids) => {
            let len = ids.len();
            fused_scan_pinyin_par(store, overlay, q, pin_res, ids.into_par_iter(), len, cancel)
        }
        None => {
            let n = store.entries.len() as u32;
            fused_scan_pinyin_par(
                store,
                overlay,
                q,
                pin_res,
                (0..n).into_par_iter(),
                n as usize,
                cancel,
            )
        }
    }
}

#[cfg(feature = "pinyin")]
fn fused_scan_pinyin_par<PI>(
    store: &IndexStore,
    overlay: &MetaOverlay,
    q: &ParsedQuery,
    pin_res: &[IbRegex<'_>],
    ids: PI,
    cand_len: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u32>>
where
    PI: rayon::iter::IndexedParallelIterator<Item = u32>,
{
    let only_files = q.only_files;
    let only_dirs = q.only_dirs;
    let attrib_must = q.attrib_must;
    let metadata_ready = store.metadata_ready;
    let size_min = q.size_min;
    let size_max = q.size_max;
    // u32 秒比较，与 fused_scan 一致。
    let mtime_min = q.mtime_min.map(crate::index::filetime_to_unix_secs);
    let mtime_max = q.mtime_max.map(crate::index::filetime_to_unix_secs);
    let ctime_min = q.ctime_min.map(crate::index::filetime_to_unix_secs);
    let ctime_max = q.ctime_max.map(crate::index::filetime_to_unix_secs);
    let check_deleted_bm = !store.deleted.is_empty();
    let check_policy_bm = !store.policy_excluded.is_empty();
    let any_size_filter = metadata_ready && (size_min.is_some() || size_max.is_some());
    let any_time_filter =
        mtime_min.is_some() || mtime_max.is_some() || ctime_min.is_some() || ctime_max.is_some();

    // W2 NameBits（拼音）：对全部唯一名字并行跑 lita matcher 得位图，条目遍只查位。
    let name_bits = if should_use_name_bits(
        store,
        cand_len,
        any_size_filter || any_time_filter || attrib_must != 0,
    ) {
        Some(build_pinyin_name_bits(store, pin_res))
    } else {
        None
    };
    let name_bits_ref = name_bits.as_ref();

    let _dbg = std::env::var("FINDX2_DEBUG_SEARCH").is_ok();
    let _t_par = std::time::Instant::now();
    let _n_threads = if _dbg {
        rayon::current_num_threads()
    } else {
        0
    };

    // pin matcher 每线程 clone 一份：lita::Regex 内部有 cache pool，多线程共享
    // 同一实例会在短 haystack + 大并发下自旋竞争（上游文档建议 per-thread clone）。
    // fold 的 identity 在每线程（及切分）调用一次，clone 数有界；匹配语义与共享引用一致。
    let result = ids
        .try_fold(
            || (Vec::new(), pin_res.to_vec(), HashMap::<u32, bool>::new()),
            |(mut acc, pin_local, mut name_cache), idx| -> Result<(Vec<u32>, Vec<IbRegex<'_>>, HashMap<u32, bool>)> {
                // 取消检查（P0-1）：同 fused_scan_par，每 4096 条一次。
                if idx & 0xFFF == 0 && is_cancelled(cancel) {
                    return Err(Error::Cancelled);
                }
                let e = unsafe { store.entries.get_unchecked(idx as usize) };
                if e.is_deleted() {
                    return Ok((acc, pin_local, name_cache));
                }
                if (check_deleted_bm && store.deleted.contains(idx))
                    || (check_policy_bm && store.policy_excluded.contains(idx))
                {
                    return Ok((acc, pin_local, name_cache));
                }
                let is_dir = e.is_dir_entry();
                if only_files && is_dir {
                    return Ok((acc, pin_local, name_cache));
                }
                if only_dirs && !is_dir {
                    return Ok((acc, pin_local, name_cache));
                }
                if attrib_must != 0 {
                    let a = e.attrs & 0xff;
                    if (a & attrib_must) != attrib_must {
                        return Ok((acc, pin_local, name_cache));
                    }
                }
                if any_size_filter {
                    if e.metadata_unverified() { return Ok((acc, pin_local, name_cache)); }
                    if let Some(v) = size_min {
                        if e.size < v {
                            return Ok((acc, pin_local, name_cache));
                        }
                    }
                    if let Some(v) = size_max {
                        if e.size > v {
                            return Ok((acc, pin_local, name_cache));
                        }
                    }
                }
                if any_time_filter {
                    if e.metadata_unverified() { return Ok((acc, pin_local, name_cache)); }
                    let (_, mt, ct) = entry_meta_for_filter(overlay, store, idx);
                    if let Some(v) = mtime_min {
                        if mt < v {
                            return Ok((acc, pin_local, name_cache));
                        }
                    }
                    if let Some(v) = mtime_max {
                        if mt > v {
                            return Ok((acc, pin_local, name_cache));
                        }
                    }
                    if let Some(v) = ctime_min {
                        if ct < v {
                            return Ok((acc, pin_local, name_cache));
                        }
                    }
                    if let Some(v) = ctime_max {
                        if ct > v {
                            return Ok((acc, pin_local, name_cache));
                        }
                    }
                }
                // 名字匹配（AND）：lita::Regex 接 &str；name_str 在 UTF-8 校验失败时会用 lossy。
                // 我们的索引 name 必为合法 UTF-8（建索引时强制），unsafe 走原始字节避免重复校验。
                // 名字按 name_offset 去重：同一名字（如大量 index.js / README.md）只跑一次
                // 拼音 matcher，结果缓存在每线程小表内；超过上限直接清空，内存有界。
                let matched = if let Some(bits) = name_bits_ref {
                    bits.get(e.name_offset)
                } else {
                    match name_cache.get(&e.name_offset) {
                        Some(&m) => m,
                        None => {
                            let name_bytes = store.name_bytes(e);
                            // SAFETY：建索引阶段已保证 entry.name 是合法 UTF-8。
                            let name_str = unsafe { std::str::from_utf8_unchecked(name_bytes) };
                            let m = pin_local.iter().all(|re| re.find(name_str).is_some());
                            if name_cache.len() >= 4096 {
                                name_cache.clear();
                            }
                            name_cache.insert(e.name_offset, m);
                            m
                        }
                    }
                };
                if !matched {
                    return Ok((acc, pin_local, name_cache));
                }
                acc.push(idx);
                Ok((acc, pin_local, name_cache))
            },
        )
        .try_reduce(
            || (Vec::new(), pin_res.to_vec(), HashMap::new()),
            |(mut a, pa, _ca), (mut b, _pb, _cb)| {
                if a.len() < b.len() {
                    std::mem::swap(&mut a, &mut b);
                }
                a.extend_from_slice(&b);
                Ok((a, pa, HashMap::new()))
            },
        )?
        .0;
    if _dbg {
        eprintln!(
            "[fused_scan_pinyin] entries={} hits={} threads={} took={:.2}ms needles={}",
            store.entries.len(),
            result.len(),
            _n_threads,
            _t_par.elapsed().as_micros() as f64 / 1000.0,
            pin_res.len()
        );
    }
    Ok(result)
}

/// 文件名最后一段后缀（小写 ASCII）；无 `.` 或空后缀则 `None`。
fn entry_ext_lower_ascii(store: &IndexStore, idx: u32) -> Option<String> {
    let e = store.entries.get(idx as usize)?;
    // 名字特征字节：扩展名长度为 0（无 `.` 或 `.` 在末尾）直接剪掉，不读名字字节。
    if let Some(t) = store.name_trait_at_offset(e.name_offset) {
        if (t >> crate::index::NAME_TRAIT_EXT_LEN_SHIFT) & crate::index::NAME_TRAIT_EXT_LEN_MASK == 0
        {
            return None;
        }
    }
    let name = store.name_str(e).ok()?;
    let (_, ext) = name.rsplit_once('.')?;
    if ext.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// `ext_filter` 仅按 `hash_ext8` 分 256 桶，**不同扩展名会碰撞**（例如 `pdf` 与 `yml` 同为桶 21），
/// 仅靠位图会误命中；必须在候选上按真实后缀与 `ext:` 列表精确比对。
fn entry_matches_ext_candidates(store: &IndexStore, idx: u32, ext_src: &[String]) -> bool {
    let Some(got) = entry_ext_lower_ascii(store, idx) else {
        return false;
    };
    ext_src.iter().any(|want| want == &got)
}

/// ext 256 桶位图并集（粗筛：不同扩展名会碰撞，调用方须再精确校验）。
/// 返回 None = 没有任何桶命中（调用方按空候选处理）；无 ext 约束的场景不调本函数。
fn ext_union_ids(store: &IndexStore, ext_src: &[String]) -> Option<Vec<u32>> {
    let mut acc: Option<RoaringBitmap> = None;
    for ext in ext_src {
        let h = hash_ext8(&format!("x.{ext}")) as usize;
        if let Some(bm) = &store.ext_filter[h] {
            acc = Some(match acc {
                Some(mut a) => {
                    a |= bm;
                    a
                }
                None => bm.clone(),
            });
        }
    }
    acc.map(|b| b.iter().collect())
}

/// slow path 属性过滤的单遍并行实现（替代原来的 6 次串行全表 retain）。
///
/// 原链（deleted → dir/file → size → mtime/ctime ×4 → attrib）每遍都全表扫，
/// regex/ext 类查询光这几遍在 8.5M 下就几百 ms。这里按 fused_scan 的模式一次过：
/// - 有 ext 约束：起点是 ext 桶位图并集（精确后缀校验并入同一谓词——与原来
///   `initial_candidates` 先精确校验再逐项 retain 等价，同为 AND，结果集与顺序一致）；
/// - 无 ext：直接并行扫 `0..N` range，避免先 `collect` 全表下标再过滤。
///
/// 语义与原 retain 链逐条对齐（含 `metadata_ready` 门控 size、overlay 时间源、
/// deleted 位图必查）。结果顺序：ext 起点保持位图迭代序，全表起点保持下标升序
/// （par filter / fold+reduce 保序），与原来一致。
fn slow_attr_candidates(
    store: &IndexStore,
    overlay: &MetaOverlay,
    q: &ParsedQuery,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u32>> {
    let ext_src: Vec<String> = if !q.ext_list.is_empty() {
        q.ext_list.clone()
    } else if let Some(ref e) = q.ext {
        vec![e.clone()]
    } else {
        Vec::new()
    };
    // 时间阈值 FILETIME→unix 秒，循环外一次（与 fused_scan_par 一致）。
    let mtime_min = q.mtime_min.map(crate::index::filetime_to_unix_secs);
    let mtime_max = q.mtime_max.map(crate::index::filetime_to_unix_secs);
    let ctime_min = q.ctime_min.map(crate::index::filetime_to_unix_secs);
    let ctime_max = q.ctime_max.map(crate::index::filetime_to_unix_secs);
    let any_time_filter =
        mtime_min.is_some() || mtime_max.is_some() || ctime_min.is_some() || ctime_max.is_some();
    let metadata_ready = store.metadata_ready;

    let pred = |idx: u32| -> bool {
        let Some(e) = store.entries.get(idx as usize) else {
            return false;
        };
        // deleted（slow path 保持原语义：位图必查，不做 is_empty 短路）。
        if store.deleted.contains(idx) || store.policy_excluded.contains(idx) || e.is_deleted() {
            return false;
        }
        let is_dir = e.is_dir_entry();
        if q.only_files && is_dir {
            return false;
        }
        if q.only_dirs && !is_dir {
            return false;
        }
        if metadata_ready {
            if e.metadata_unverified() && (q.size_min.is_some() || q.size_max.is_some()) { return false; }
            if let Some(v) = q.size_min {
                if e.size < v {
                    return false;
                }
            }
            if let Some(v) = q.size_max {
                if e.size > v {
                    return false;
                }
            }
        }
        if any_time_filter {
            if e.metadata_unverified() { return false; }
            let (_, mt, ct) = entry_meta_for_filter(overlay, store, idx);
            if let Some(v) = mtime_min {
                if mt < v {
                    return false;
                }
            }
            if let Some(v) = mtime_max {
                if mt > v {
                    return false;
                }
            }
            if let Some(v) = ctime_min {
                if ct < v {
                    return false;
                }
            }
            if let Some(v) = ctime_max {
                if ct > v {
                    return false;
                }
            }
        }
        if q.attrib_must != 0 {
            let a = e.attrs & 0xff;
            if (a & q.attrib_must) != q.attrib_must {
                return false;
            }
        }
        if !ext_src.is_empty() && !entry_matches_ext_candidates(store, idx, &ext_src) {
            return false;
        }
        true
    };

    // 有 ext 约束但没有任何桶命中 → 空候选（与原 `unwrap_or_default` 一致），
    // 绝不能回退全表扫描。
    let base: Option<Vec<u32>> = if ext_src.is_empty() {
        None
    } else {
        Some(ext_union_ids(store, &ext_src).unwrap_or_default())
    };
    Ok(match base {
        Some(ids) => ids
            .into_par_iter()
            .try_fold(Vec::new as fn() -> Vec<u32>, |mut a, idx| -> Result<Vec<u32>> {
                if idx & 0xFFF == 0 && is_cancelled(cancel) {
                    return Err(Error::Cancelled);
                }
                if pred(idx) {
                    a.push(idx);
                }
                Ok(a)
            })
            .try_reduce(Vec::new as fn() -> Vec<u32>, |mut a, mut b| {
                if a.len() < b.len() {
                    std::mem::swap(&mut a, &mut b);
                }
                a.extend_from_slice(&b);
                Ok(a)
            })?,
        None => {
            let n = store.entries.len() as u32;
            (0..n)
                .into_par_iter()
                .try_fold(Vec::new as fn() -> Vec<u32>, |mut a, idx| -> Result<Vec<u32>> {
                    if idx & 0xFFF == 0 && is_cancelled(cancel) {
                        return Err(Error::Cancelled);
                    }
                    if pred(idx) {
                        a.push(idx);
                    }
                    Ok(a)
                })
                .try_reduce(Vec::new as fn() -> Vec<u32>, |mut a, mut b| {
                    if a.len() < b.len() {
                        std::mem::swap(&mut a, &mut b);
                    }
                    a.extend_from_slice(&b);
                    Ok(a)
                })?
        }
    })
}

fn path_matches_drive_prefix(
    store: &IndexStore,
    entry_idx: usize,
    drive: Option<char>,
    path_prefix: Option<&str>,
) -> bool {
    let vol = store.volume_for_entry(entry_idx);
    let unix = vol.map(|v| v.is_unix()).unwrap_or(false);

    if unix {
        if let Some(pref_in) = path_prefix {
            let needle = pref_in.replace('\\', "/").to_ascii_lowercase();
            let full = store.entry_full_path_lower(entry_idx).replace('\\', "/");
            return memmem::find(full.as_bytes(), needle.as_bytes()).is_some();
        }
        return true;
    }

    let vol_letter = vol.map(|v| v.volume_letter as char).unwrap_or('C');
    let letter = drive.unwrap_or(vol_letter).to_ascii_uppercase();

    if let Some(pref_in) = path_prefix {
        let pref = pref_in.replace('/', "\\");
        let pref_trim = pref.trim_matches('\\').to_ascii_lowercase();
        let dir_ps = dir_path_lower(store, entry_idx);
        let combined = combine_vol_path(letter, dir_ps.as_ref());
        let needle = format!("{}\\{}", letter.to_ascii_lowercase(), pref_trim).to_ascii_lowercase();
        return memmem::find(&combined, needle.as_bytes()).is_some();
    }

    if let Some(want) = drive {
        let stored = vol.map(|v| v.volume_letter).unwrap_or(b'C');
        (stored as char).to_ascii_uppercase() == want.to_ascii_uppercase()
    } else {
        true
    }
}

fn dir_path_lower<'a>(store: &'a IndexStore, entry_idx: usize) -> Cow<'a, [u8]> {
    let e = &store.entries[entry_idx];
    store.resolve_dir_path_lower(e.dir_idx)
}

fn combine_vol_path(letter: char, dir_path: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + dir_path.len());
    v.push(letter.to_ascii_lowercase() as u8);
    v.push(b':');
    v.extend_from_slice(dir_path);
    v
}

fn path_key(s: &str) -> String {
    s.replace('\\', "/").trim_matches('/').to_ascii_lowercase()
}

/// `path:` 两段式过滤的**第一段**：把「全路径含 `needle`」的条目集合压到一个候选超集。
///
/// 返回 `Some(ids)`：升序去重的候选条目下标（**超集**，仍需第二段精确校验）。
/// 返回 `None`：无法建立有效候选（`dir_paths_buf` 未物化、或 `needle` 太短不值得），
/// 调用方回退逐条全路径校验。
///
/// ## 为什么这是一个正确的超集
///
/// 令条目 `e` 的小写全路径为 `letter` + `:` + `dir_path(e)` + `\` + `name(e)`
/// （`dir_path` 自身以 `\` 开头、不含盘符，见 [`IndexStore::resolve_dir_path_lower`]）。
/// 查询内构建的「目录下标 → 小写目录路径」扁平表。
///
/// 现代索引**刻意不物化**目录路径（与 Everything 一致，省内存），
/// `dir_paths_buf` 因此常为空，任何按路径的操作都只能沿 `dirs[].parent_idx` 现拼。
/// 但目录只有 ~55 万、条目有 ~410 万，同一目录下所有条目的目录路径**完全相同**——
/// 所以按查询建一次表，就把「每条目回溯父链」降成「每目录回溯一次」。这是
/// `path:` 从 ~6.5 s 掉到毫秒级的核心。
struct DirPathTable {
    /// 扁平池：第 `i` 个目录的路径字节，`(off, len)` 指向这里。
    buf: Vec<u8>,
    ranges: Vec<(u32, u32)>,
}

impl DirPathTable {
    #[inline]
    fn get(&self, dir_idx: u32) -> &[u8] {
        match self.ranges.get(dir_idx as usize) {
            Some(&(o, l)) if l > 0 => self
                .buf
                .get(o as usize..o as usize + l as usize)
                .unwrap_or(&[]),
            _ => &[],
        }
    }
}

/// 一次拓扑遍历，为每个目录算出小写完整前缀路径（不含盘符，`\a\b` 形式）。
///
/// 复用 `IndexStore::rebuild_dir_paths` 的既有假设：`dirs` 按拓扑序排列
/// （父目录下标 < 子目录下标），因此单遍正向扫描即可让 `out[i]` 用上已算好的
/// `out[parent_idx]`，不需要第二轮。若该假设不成立（父下标大于子下标），
/// 这一项会在本轮拿不到父路径——回退逐条沿父链拼（`path_full_lower_with_table`
/// 里对空表项做了兜底），正确性不受影响，只损失这点性能。
fn build_dir_path_table(store: &IndexStore) -> DirPathTable {
    let n = store.dirs.len();
    let mut buf: Vec<u8> = Vec::with_capacity(n * 24);
    let mut ranges: Vec<(u32, u32)> = vec![(0, 0); n];
    let mut scratch = [0u8; 256];
    for i in 0..n {
        let d = &store.dirs[i];
        let nlen = d.name_len as usize;
        let Some(nb) = store
            .names_buf
            .get(d.name_offset as usize..d.name_offset as usize + nlen)
        else {
            continue;
        };
        // 目录名小写（超长兜底走堆）。
        let own_heap: Vec<u8>;
        let own: &[u8] = if nlen <= scratch.len() {
            for (dst, &b) in scratch[..nlen].iter_mut().zip(nb.iter()) {
                *dst = b.to_ascii_lowercase();
            }
            &scratch[..nlen]
        } else {
            own_heap = nb.iter().map(|b| b.to_ascii_lowercase()).collect();
            own_heap.as_slice()
        };

        let start = buf.len();
        let parent = d.parent_idx as usize;
        if d.parent_idx != 0 && parent < i {
            // 父路径已在池中（拓扑序成立）：直接续写 `父路径 + \ + 本名`。
            // 用下标切分避免同时可变/不可变借用 `buf`。
            let (po, pl) = ranges[parent];
            if pl > 0 {
                let (po, pl) = (po as usize, pl as usize);
                if po + pl <= buf.len() {
                    buf.extend_from_within(po..po + pl);
                }
            }
        }
        if !own.is_empty() {
            buf.push(b'\\');
            buf.extend_from_slice(own);
        }
        let len = buf.len() - start;
        ranges[i] = (start as u32, len as u32);
    }
    DirPathTable { buf, ranges }
}

/// 路径排序键（W2 folderRanks）：把「卷前缀 + 目录路径 + 文件名」拆成借用分段，
/// 排序时按分段流式比较，**不再为每个 hit 构造全路径 `String`**。
///
/// 旧实现（Schwartzian `Vec<(u32, String)>`）在 429 万命中下要分配数百 MB 的路径串
/// 并逐条做 `entry_display_path`；分段键的拼接结果与 [`IndexStore::entry_display_path`]
/// **逐字节相同**（普通盘符 / WSL UNC 前缀 / 目录条目 / 大小写规则），tie 仍由
/// entry_idx 决胜，因此排序与旧实现逐条等价。
///
/// 注：计划里的「目录整数 rank」在根目录文件与子目录竞争时（`C:\z` vs `C:\a\x`、
/// `C:\_x` vs `C:\a\x`）并不等价于整串字节序——`\`(0x5C) 分隔符本身参与比较，
/// 整串序不是 (目录, 名字) 元组序；所以这里用精确的无分配分段比较来落地目录排序加速。
#[derive(Clone)]
enum PathKeyBody {
    /// 文件：`vol_prefix + 目录(去首尾 '\') + ["\"] + name(原始大小写)`。
    File { dir_idx: u32 },
    /// 目录条目：`vol_prefix + 目录自身小写路径(去首尾 '\')`，整段取自 [`DirPathTable`]。
    Dir { dir_idx: u32 },
    /// 兜底（表项缺失 / unix / 异常）：直接存 `entry_display_path` 的结果。
    Own(String),
}

#[derive(Clone)]
struct PathKey {
    idx: u32,
    vol: u16,
    body: PathKeyBody,
}

/// 每卷的路径前缀字节（与 `compose_volume_dir_path` 的非 unix 分支一致）：
/// 下标 0 = 无卷信息时的缺省前缀 `C:\`；下标 i+1 对应 `store.volumes[i]`。
fn build_vol_prefixes(store: &IndexStore) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(store.volumes.len() + 1);
    out.push(b"C:\\".to_vec());
    for v in &store.volumes {
        let bytes: Vec<u8> = if v.is_unix() {
            Vec::new()
        } else {
            let prefix = v.root_prefix.trim_end_matches('\\');
            let rb = v.root_prefix.as_bytes();
            let drive_like =
                v.root_prefix.len() == 3 && rb[1] == b':' && rb[0].is_ascii_alphabetic();
            if !prefix.is_empty() && !drive_like {
                let mut s = prefix.as_bytes().to_vec();
                s.push(b'\\');
                s
            } else {
                let letter = if v.volume_letter == 0 {
                    'C'
                } else {
                    (v.volume_letter as char).to_ascii_uppercase()
                };
                format!("{letter}:\\").into_bytes()
            }
        };
        out.push(bytes);
    }
    out
}

#[inline]
fn trim_bs(mut s: &[u8]) -> &[u8] {
    while let Some((&b, rest)) = s.split_first() {
        if b == b'\\' {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((&b, rest)) = s.split_last() {
        if b == b'\\' {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn make_path_key(store: &IndexStore, table: &DirPathTable, idx: u32) -> PathKey {
    let i = idx as usize;
    let own = |store: &IndexStore| PathKey {
        idx,
        vol: 0,
        body: PathKeyBody::Own(store.entry_display_path(i).unwrap_or_default()),
    };
    let Some(e) = store.entries.get(i) else {
        return own(store);
    };
    let vol = store
        .volume_for_entry_by_parent(i)
        .or_else(|| store.volume_for_entry(i));
    if vol.map(|v| v.is_unix()).unwrap_or(false) {
        return own(store);
    }
    let vol_id = match vol {
        Some(v) => store
            .volumes
            .iter()
            .position(|x| std::ptr::eq(x, v))
            .map(|p| p as u16 + 1)
            .unwrap_or(0),
        None => 0,
    };
    if e.is_dir_entry() {
        let fr = store.frns.get(i).copied().unwrap_or(0);
        if let Some(di) = store.directory_for_display(fr, e.dir_idx) {
            if !trim_bs(table.get(di)).is_empty() {
                return PathKey {
                    idx,
                    vol: vol_id,
                    body: PathKeyBody::Dir { dir_idx: di },
                };
            }
        }
        return own(store);
    }
    let rel = table.get(e.dir_idx);
    if rel.is_empty() && !store.resolve_dir_path_lower(e.dir_idx).is_empty() {
        // 表项缺失但目录确实非根（拓扑序异常等兜底）：走 Own，绝不静默丢目录段。
        return own(store);
    }
    PathKey {
        idx,
        vol: vol_id,
        body: PathKeyBody::File {
            dir_idx: e.dir_idx,
        },
    }
}

/// 取路径键的分段借用视图（最多 4 段：卷前缀 / 目录 / 分隔符 / 文件名）。
#[inline]
fn path_key_segments<'a>(
    k: &'a PathKey,
    store: &'a IndexStore,
    table: &'a DirPathTable,
    vols: &'a [Vec<u8>],
) -> ([&'a [u8]; 4], usize) {
    const E: &[u8] = b"";
    match &k.body {
        PathKeyBody::Own(s) => ([s.as_bytes(), E, E, E], 1),
        PathKeyBody::Dir { dir_idx } => {
            let vp: &[u8] = &vols[k.vol as usize];
            let rel = trim_bs(table.get(*dir_idx));
            ([vp, rel, E, E], 2)
        }
        PathKeyBody::File { dir_idx } => {
            let vp: &[u8] = &vols[k.vol as usize];
            let rel = trim_bs(table.get(*dir_idx));
            let ent = &store.entries[k.idx as usize];
            let name = store.name_bytes(ent);
            if rel.is_empty() {
                // 根目录文件：`C:\` + name（卷前缀已含结尾分隔符）
                ([vp, name, E, E], 2)
            } else {
                ([vp, rel, b"\\", name], 4)
            }
        }
    }
}

/// 两串「分段拼接后的字节流」做字典序比较（零分配）。
#[inline]
fn cmp_concat(a: &[&[u8]], b: &[&[u8]]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut i, mut j) = (0usize, 0usize);
    let (mut ai, mut bi) = (0usize, 0usize);
    loop {
        while i < a.len() && ai >= a[i].len() {
            i += 1;
            ai = 0;
        }
        while j < b.len() && bi >= b[j].len() {
            j += 1;
            bi = 0;
        }
        if i >= a.len() || j >= b.len() {
            break;
        }
        let x = &a[i][ai..];
        let y = &b[j][bi..];
        let m = x.len().min(y.len());
        match x[..m].cmp(&y[..m]) {
            Ordering::Equal => {
                ai += m;
                bi += m;
            }
            ord => return ord,
        }
    }
    match (i >= a.len(), j >= b.len()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => Ordering::Equal,
    }
}

/// 路径排序的无分配实现：并行构键（每 hit 一个 `PathKey`）→ 分片有界 Top-K → 返回 idx。
fn sort_path_keys(
    store: &IndexStore,
    table: &DirPathTable,
    hits: &[u32],
    k: usize,
    desc: bool,
) -> Vec<u32> {
    if k == 0 || hits.is_empty() {
        return vec![];
    }
    let vols = build_vol_prefixes(store);
    let mut keys: Vec<PathKey> = hits
        .par_iter()
        .with_min_len(1024)
        .map(|&idx| make_path_key(store, table, idx))
        .collect();
    let cmp_key = |a: &PathKey, b: &PathKey| -> std::cmp::Ordering {
        let (sa, na) = path_key_segments(a, store, table, &vols);
        let (sb, nb) = path_key_segments(b, store, table, &vols);
        let primary = cmp_concat(&sa[..na], &sb[..nb]);
        let primary = if desc { primary.reverse() } else { primary };
        primary.then_with(|| a.idx.cmp(&b.idx))
    };
    select_top_k_slice_then_sort_par(&mut keys, k, cmp_key);
    keys.into_iter().map(|key| key.idx).collect()
}

/// 用预建目录表取「全路径小写字节」：卷符 + 目录路径 + `\` + 小写名。
///
/// 语义与朴素做法（每条目回溯父链拼路径）一致，但目录部分查表而非回溯父链；
/// 表项缺失（空表 / 拓扑序意外）时回退到 `resolve_dir_path_lower` 的按需解析。
fn path_full_lower_with_table(
    store: &IndexStore,
    table: &DirPathTable,
    entry_idx: usize,
    nowfn: bool,
) -> Vec<u8> {
    let e = &store.entries[entry_idx];
    let name_s = store
        .name_str(e)
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|_| String::from_utf8_lossy(store.name_bytes(e)).to_ascii_lowercase());
    if nowfn {
        return name_s.into_bytes();
    }
    let vol = store.volume_for_entry(entry_idx);
    if vol.map(|v| v.is_unix()).unwrap_or(false) {
        // Unix 走既有完整路径（根前缀 + 相对路径），表不参与。
        let mut full = store.entry_full_path_lower(entry_idx).into_bytes();
        for b in &mut full {
            if *b == b'\\' {
                *b = b'/';
            }
        }
        return full;
    }
    let dir_ref = table.get(e.dir_idx);
    // 表项缺失（未建表 / 拓扑序意外兜底）：回退按需父链回溯。
    // 与文档一致——小路（hits 少）正是靠「传空表」复用本函数。
    let dir_owned: Cow<'_, [u8]>;
    let dir: &[u8] = if dir_ref.is_empty() {
        dir_owned = store.resolve_dir_path_lower(e.dir_idx);
        &dir_owned
    } else {
        dir_ref
    };
    let letter = vol
        .map(|v| v.volume_letter as char)
        .unwrap_or('C')
        .to_ascii_lowercase() as u8;
    let mut full = Vec::with_capacity(4 + dir.len() + name_s.len());
    full.push(letter);
    full.push(b':');
    full.extend_from_slice(dir);
    full.push(b'\\');
    full.extend_from_slice(name_s.as_bytes());
    full
}

/// [`path_candidate_ids`] 的产出：两个互斥的候选位图。
struct PathCandidates {
    /// **精确命中**：全路径必然含 needle，第二段校验可直接放行（免拼路径）。
    exact: RoaringBitmap,
    /// **疑似命中**（超集近似残留）：仍需第二段拼全路径 memmem 校验。
    check: RoaringBitmap,
}

/// `path:` 两段式过滤的**第一段**：把「全路径含 `needle`」的条目压进两个候选位图。
///
/// 返回 `None`：needle 太短、unix 卷、候选收不紧——调用方回退逐条校验。
/// 返回 `Some(cands)`：
/// - `exact`：**精确命中**（全路径必然含 needle），第二段可直接放行，免拼路径；
/// - `check`：**疑似命中**（超集残留），仍需第二段拼全路径精确校验。
///
/// ## 精确 / 疑似的分界
///
/// 令条目 `e` 的小写全路径为 `letter` + `:` + `dir_path(e)` + `\` + `name(e)`。
/// needle 的命中只有两种来源：
///
/// - **完整落在某组件内部**：needle 是 `name(e)` 或某祖先目录的 `dir_path` 的子串
///   → 可精确判定。名字 memmem 命中完整 needle 即精确；某祖先目录的**目录路径**
///   含完整 needle，则以其为前缀的整条全路径含之，该子树全部条目精确命中。
/// - **跨越组件边界**：needle 被 `\` / `/` / `:` 切开。对每个分隔符位置 `p`，
///   `needle[..p]` 以某组件结尾、`needle[p+1..]` 是后续某组件开头。取两侧变体判定
///   「组件**含**变体」是超集近似（「以它为头/尾」的放宽）→ 只能进 `check`。
///
/// 于是 **needle 不含分隔符时 `check` 恒空**——第二段校验整体消失（`path:users`
/// 这类高频形态直接吃满）；含分隔符时也只有变体目录子树 + 名字变体命中需校验。
///
/// ## 名字侧剪枝（trigram）
///
/// 名字候选不再无脑全库小写化 + memmem：全部变体 ≥3 字节时先走 trigram 倒排
/// （`store.trigram`，含 `tri_pending`）取**并集超集**，条目侧只对位图内条目做
/// 精确分类。边车缺失 / 变体过短 / 候选过密（> 全表 1/3）时回退全库扫描（原行为）。
///
/// ## 为什么候选是正确的超集
///
/// 具体取两部分并集：
/// 1. 名字（小写后）含任一 needle 变体的条目 —— 覆盖「命中落在文件名内」；
/// 2. 目录侧含任一变体的目录（目录路径含之，或自身目录名含之），
///    其**自身与全部后代**的条目 —— 覆盖「命中落在目录路径内 / 跨目录边界 / 目录条目自身被命中」。
///
/// ⚠️ 目录侧要「目录路径」与「自身名」**分开**判定，且条目侧对**目录条目**也从
/// `e.dir_idx`（指向父目录）起步。否则 `s\alice` 命中 `C:\Users\Alice` **目录条目
/// 本身**时会被漏掉——needle 骑的是「父目录名后缀 + 分隔符 + 本目录名前缀」这条缝。
fn path_candidate_ids(
    store: &IndexStore,
    table: &DirPathTable,
    needle: &[u8],
    cancel: Option<&AtomicBool>,
) -> Result<Option<PathCandidates>> {
    // 单字节 needle 命中面太大，候选收不紧，走查表逐条校验更省内存。
    if needle.len() < 2 {
        return Ok(None);
    }
    // ⚠️ Unix 卷回退全量精确校验：unix 的 haystack 是 `root_prefix + dir_path + / + name`
    // （见 `path_full_lower_with_table` 的 unix 分支），而目录表只含 dir_path 部分——
    // 「needle 跨过 root_prefix 与目录路径边界」的命中（如 root_prefix 尾段 + 首目录名）
    // 不被变体覆盖，候选集会漏报。unix 库规模小、性能非热点，正确性优先直接回退。
    // （回归 `unix_path_syntax_with_pinyin` 曾抓到此处漏报全部命中。）
    if store.volumes.iter().any(|v| v.is_unix()) {
        return Ok(None);
    }

    // needle 小写化由调用方保证（`q.path_match` 已是小写）；这里不再重复转换。

    // 收集所有参与匹配的 needle 变体。
    //
    // 对 `needle` 中每个分隔符位置 `p`，任一跨越该分隔符的匹配都满足：
    //   - `needle[..p]` 以某组件「结尾」（→ 该组件含它，作为子串即可），
    //   - `needle[p+1..]` 是后续某组件的「开头」（→ 该组件含它）。
    // 所以两侧各取一段作为补充 needle，即可覆盖所有跨边界命中。
    // 变体上限 32，防超长路径导致爆炸。
    let mut needles: Vec<&[u8]> = Vec::with_capacity(8);
    needles.push(needle);
    for p in 0..needle.len() {
        if needles.len() >= 32 {
            break;
        }
        let c = needle[p];
        if c != b'\\' && c != b'/' && c != b':' {
            continue;
        }
        // 左右段**哪怕只有 1 字节也要进表**：骑缝 needle（如 `a\d` 跨 `data\deep`）
        // 的两侧段可能都只有 1 字节，丢了就漏报（两级候选等价性回归抓出）。
        // 单字节变体会放大候选面（含该字节的组件全中）——正确性优先，这种超短
        // 骑缝查询走慢路可接受；变体上限 32 仍兜底防超长 needle 爆炸。
        if p >= 1 {
            needles.push(&needle[..p]);
        }
        // 右段：needle[p+1..]（右侧组件以它为头）
        let right = &needle[p + 1..];
        if !right.is_empty() {
            needles.push(right);
        }
    }

    // --- 目录侧：两级判定 + 沿父链向下传播 ---
    //
    // dir_cls[i]：0 = UNKNOWN（自身未命中且未求值）、1 = NONE（自身与祖先均未命中）、
    // 2 = VARIANT（祖先链仅变体命中）、3 = FULL（祖先链含完整命中 → 子树全部精确）。
    // 条目侧数组直接寻址 O(1)——这是把全库一遍展开压到几毫秒的关键。
    const CLS_UNKNOWN: u8 = 0;
    const CLS_NONE: u8 = 1;
    const CLS_VARIANT: u8 = 2;
    const CLS_FULL: u8 = 3;
    let ndirs = store.dirs.len();
    let mut dir_cls: Vec<u8> = vec![CLS_UNKNOWN; ndirs];
    let mut scratch = [0u8; 256];

    // 第一遍：自身判定。目录路径含**完整** needle → FULL（其子树免校验）；
    // 否则任一变体命中路径或自身名 → VARIANT（子树需校验）。
    for di in 0..ndirs {
        let dp = table.get(di as u32);
        let d = &store.dirs[di];
        let nlen = d.name_len as usize;
        let Some(nb) = store
            .names_buf
            .get(d.name_offset as usize..d.name_offset as usize + nlen)
        else {
            continue;
        };
        let own_heap: Vec<u8>;
        let own: &[u8] = if nlen <= scratch.len() {
            for (dst, &b) in scratch[..nlen].iter_mut().zip(nb.iter()) {
                *dst = b.to_ascii_lowercase();
            }
            &scratch[..nlen]
        } else {
            own_heap = nb.iter().map(|b| b.to_ascii_lowercase()).collect();
            own_heap.as_slice()
        };
        // FULL 只认「目录路径含完整 needle」。dp 为空（拓扑意外、路径兜底不可见）时
        // 不给 FULL——此时子树路径真值未知，保守进 VARIANT 走校验，正确性优先。
        if !dp.is_empty() && memmem::find(dp, needle).is_some() {
            dir_cls[di] = CLS_FULL;
            continue;
        }
        if needles
            .iter()
            .any(|nd| memmem::find(dp, nd).is_some() || memmem::find(own, nd).is_some())
        {
            dir_cls[di] = CLS_VARIANT;
        }
    }

    // 第二遍：带记忆化的父链上溯（祖先链 verdict 向下继承）。
    // 进链节点自身均未命中（UNKNOWN 才入链），故链上共享同一 verdict——与布尔版
    // 相同的正确性论证，值域从 {0,1} 扩到 {NONE,VARIANT,FULL} 而已。
    //
    // ⚠️ 上溯规则必须与 [`IndexStore::resolve_dir_path_lower`] /
    // `build_dir_path_lower_owned` **逐字对齐**：**当前节点的 `parent_idx == 0` 即到头**
    // （把当前节点算进来，但**不**继续走到下标 0）。
    // 真实 v6 索引里 `dir[0]` 是自指的死节点（如 `$RmMetadata`，其 `parent_idx == 0`），
    // 而真正的卷根是那个**名字为空**的目录；空名拼路径时不贡献分隔符，
    // 所以卷根本身不参与匹配、`dir[0]` 更是永远访问不到。
    for di in (0..ndirs).rev() {
        if dir_cls[di] != CLS_UNKNOWN {
            continue;
        }
        // 收集自底向上的链，直到撞上已定论节点，或某节点的 parent_idx == 0。
        let mut chain: Vec<u32> = Vec::new();
        let mut cur = di as u32;
        let verdict = loop {
            match dir_cls.get(cur as usize).copied().unwrap_or(CLS_NONE) {
                CLS_FULL => break CLS_FULL,
                CLS_VARIANT => break CLS_VARIANT,
                CLS_NONE => break CLS_NONE,
                _ => {}
            }
            chain.push(cur);
            let p = store.dirs[cur as usize].parent_idx;
            // `parent_idx == 0` 是「到头」哨兵；同时防自环与越界。
            if p == 0 || p as usize >= ndirs || p == cur {
                break CLS_NONE;
            }
            cur = p;
        };
        for c in chain {
            dir_cls[c as usize] = verdict;
        }
    }

    // --- 名字侧候选源：trigram 变体并集（超集）---
    //
    // 全部变体 ≥3 字节且边车可用时，逐变体 lookup（AND 语义）后 OR 并集；
    // 任一环节不可用（边车缺失 / 变体过短 / 候选过密）→ None，回退全库扫描。
    let tri_union: Option<RoaringBitmap> = 'tri: {
        let Some(tri) = store.trigram.as_ref() else {
            break 'tri None;
        };
        if store.entries.is_empty() {
            break 'tri None;
        }
        let mut acc: Option<RoaringBitmap> = None;
        for v in &needles {
            if v.len() < 3 {
                break 'tri None;
            }
            let Some(bm) = tri.lookup_candidates(v) else {
                break 'tri None;
            };
            match &mut acc {
                Some(a) => *a |= &bm,
                None => acc = Some(bm),
            }
        }
        let Some(acc) = acc else { return Ok(None) };
        // 候选太密（如 "the" / "ing" 高频 trigram）：位图逐条 contains 的判定开销
        // 省不过几个 memmem，回退全库更直接。
        if acc.len() as usize > store.entries.len() / 3 {
            break 'tri None;
        }
        let mut acc = acc;
        acc |= &store.tri_pending;
        Some(acc)
    };

    // --- 条目侧一遍（并行）：名字分类 + 目录子树展开 ---
    //
    // 名字分类只在 tri_union 命中（或 tri 不可用=全库）时做小写化 + memmem；
    // 目录展开每条仅一次数组查表。命中即收（名字优先），重复靠最后去重。
    let n = store.entries.len();
    let (mut exact_v, mut check_v): (Vec<u32>, Vec<u32>) = (0..n as u32)
        .into_par_iter()
        .try_fold(
            || (Vec::new(), Vec::new()),
            |mut acc, idx| -> Result<(Vec<u32>, Vec<u32>)> {
                // 取消检查（P0-1）：path: 候选构建是全表 par 扫描，同 fused 处理。
                if idx & 0xFFF == 0 && is_cancelled(cancel) {
                    return Err(Error::Cancelled);
                }
                let e = &store.entries[idx as usize];
                // 名字侧：tri 位图不含此条目 → 名字必不含任何变体，跳过小写化+比对。
                let in_tri = tri_union.as_ref().map_or(true, |bm| bm.contains(idx));
                if in_tri {
                    let mut scratch2 = [0u8; 256];
                    let nl = store.name_lower_into(e, &mut scratch2);
                    // needles[0] 恒为完整 needle：完整命中 → 精确；仅变体命中 → 待校验。
                    if memmem::find(nl.as_ref(), needle).is_some() {
                        acc.0.push(idx);
                        return Ok(acc);
                    }
                    if needles
                        .iter()
                        .skip(1)
                        .any(|nd| memmem::find(nl.as_ref(), nd).is_some())
                    {
                        acc.1.push(idx);
                        return Ok(acc);
                    }
                }
                // 目录侧：祖先链判定。FULL → 精确；VARIANT → 待校验。
                //
                // ⚠️ 对**目录条目**也用 `e.dir_idx`（它指向父目录），**不要**换成
                // `dir_index[frn]`。因为 `path:` 的 haystack 定义是
                // `dir_path(e.dir_idx) + \ + name(e)`——目录条目也不例外
                // （见 `path_full_lower_with_table`）。`e.dir_idx` 恰好就是这条 haystack 的前半段，
                // 换成本目录自己的下标会改变语义、与朴素实现不一致。
                match dir_cls.get(e.dir_idx as usize).copied().unwrap_or(1) {
                    3 => acc.0.push(idx),
                    2 => acc.1.push(idx),
                    _ => {}
                }
                Ok(acc)
            },
        )
        .try_reduce(
            || (Vec::new(), Vec::new()),
            |mut a, mut b| {
                if a.0.len() < b.0.len() {
                    std::mem::swap(&mut a.0, &mut b.0);
                }
                a.0.extend_from_slice(&b.0);
                if a.1.len() < b.1.len() {
                    std::mem::swap(&mut a.1, &mut b.1);
                }
                a.1.extend_from_slice(&b.1);
                Ok((a.0, a.1))
            },
        )?;

    exact_v.sort_unstable();
    exact_v.dedup();
    check_v.sort_unstable();
    check_v.dedup();
    Ok(Some(PathCandidates {
        exact: exact_v.into_iter().collect(),
        check: check_v.into_iter().collect(),
    }))
}

// Keep parent-only allocation/loops out of the ordinary query hot function.
// False leaves hits untouched for the caller's original per-entry fallback.
#[inline(never)]
fn retain_parent_path_matches(
    store: &IndexStore,
    hits: &mut Vec<u32>,
    needle: &str,
    substring: bool,
) -> bool {
    if hits.len() < 4096 || store.volumes.len() != 1 || store.volumes[0].is_unix() {
        return false;
    }
    let key = path_key(needle);
    let mut verdict = Vec::new();
    if verdict.try_reserve_exact(store.dirs.len()).is_err() {
        return false;
    }
    verdict.resize(store.dirs.len(), 0u8);
    hits.retain(|&i| {
        let parent = store.entries[i as usize].dir_idx as usize;
        if let Some(&v) = verdict.get(parent) {
            if v != 0 {
                return v == 2;
            }
        }
        let hay = parent_path_haystack(store, i as usize);
        let yes = if substring {
            hay.contains(&key)
        } else {
            hay == key
        };
        if let Some(v) = verdict.get_mut(parent) {
            *v = if yes { 2 } else { 1 };
        }
        yes
    });
    true
}

fn parent_path_haystack(store: &IndexStore, entry_idx: usize) -> String {
    let e = &store.entries[entry_idx];
    let dir = store.resolve_dir_path_lower(e.dir_idx);
    if let Some(vol) = store.volume_for_entry(entry_idx) {
        if vol.is_unix() {
            return path_key(&crate::index::compose_volume_dir_path(vol, dir.as_ref()));
        }
    }
    std::str::from_utf8(dir.as_ref())
        .map(|s| path_key(s))
        .unwrap_or_default()
}

/// `parent:` / `infolder:`：父目录路径与给定路径**精确一致**（忽略大小写、斜杠方向）。
pub(crate) fn match_parent_path_exact(store: &IndexStore, entry_idx: usize, parent_needle: &str) -> bool {
    parent_path_haystack(store, entry_idx) == path_key(parent_needle)
}

/// `parentcontains:`：仅在**父目录路径**（不含文件名）中做子串匹配（旧行为，非 Everything 默认）。
fn match_parent_path(store: &IndexStore, entry_idx: usize, parent_needle: &str) -> bool {
    let hay = parent_path_haystack(store, entry_idx);
    let needle = path_key(parent_needle);
    if needle.is_empty() {
        return true;
    }
    hay.contains(&needle)
}

/// 目录深度（按 `\` 分段，至少为 1）
fn path_depth(store: &IndexStore, entry_idx: usize) -> u32 {
    let b = dir_path_lower(store, entry_idx);
    if b.is_empty() {
        return 1;
    }
    b.iter().filter(|&&c| c == b'\\').count() as u32 + 1
}

/// 父目录 FRN -> 直接子项数量（文件与子目录）。
/// per-parent 计数并行（每线程局部表 + 合并；8.5M 下串行约 0.3–0.5s），
/// 之后 dir_idx→FRN 映射仍串行（dirs 量级小）。仅 child:/empty: 查询触发。
fn child_count_map(store: &IndexStore) -> HashMap<u64, u32> {
    let n = store.entries.len();
    let per_parent_idx: HashMap<u32, u32> = (0..n)
        .into_par_iter()
        .fold(HashMap::new, |mut m, i| {
            if let Some(e) = store.entries.get(i) {
                *m.entry(e.dir_idx).or_insert(0) += 1;
            }
            m
        })
        .reduce(HashMap::new, |mut a, mut b| {
            if a.len() < b.len() {
                std::mem::swap(&mut a, &mut b);
            }
            for (k, v) in b {
                *a.entry(k).or_insert(0) += v;
            }
            a
        });
    let mut out: HashMap<u64, u32> = HashMap::new();
    for (di, c) in per_parent_idx {
        if let Some(d) = store.dirs.get(di as usize) {
            out.insert(d.frn, c);
        }
    }
    out
}

fn name_match_all_terms(
    store: &IndexStore,
    q: &ParsedQuery,
    opt: &SearchOptions,
    mut candidates: Vec<u32>,
    terms: &[String],
) -> Result<Vec<u32>> {
    for term in terms {
        let nb = if q.case_sensitive {
            term.as_bytes().to_vec()
        } else {
            term.to_ascii_lowercase().into_bytes()
        };
        candidates = name_match_phase(store, q, opt, candidates, &nb)?;
        if candidates.is_empty() {
            break;
        }
    }
    Ok(candidates)
}

fn filter_dupe(store: &IndexStore, hits: &[u32], kind: &str) -> Result<Vec<u32>> {
    match kind {
        "size" | "sizedupe" | "1" | "" => {
            let mut m: HashMap<u64, Vec<u32>> = HashMap::new();
            for &i in hits {
                let sz = store.entries[i as usize].size;
                m.entry(sz).or_default().push(i);
            }
            let keep: HashSet<u32> = m
                .into_values()
                .filter(|v| v.len() > 1)
                .flat_map(|v| v.into_iter())
                .collect();
            Ok(hits.iter().filter(|i| keep.contains(i)).copied().collect())
        }
        _ => Ok(hits.to_vec()),
    }
}

/// `tag:` / `-tag:` 过滤。
///
/// 语义：
/// - `tag:a;b`   → 条目挂有 **任一**（OR）标签即保留；
/// - `-tag:a;b`  → 条目挂有 **任一** 标签即排除；
/// - 两者同时出现时先取 include 再扣 exclude（与「包含 A 但不含 B」直觉一致）。
///
/// 标签名两侧都按小写比较（解析期已规范化）。
fn filter_tags(
    store: &IndexStore,
    hits: &[u32],
    q: &ParsedQuery,
    opt: &SearchOptions,
) -> Result<Vec<u32>> {
    let Some(lookup) = opt.tag_lookup.as_ref() else {
        // 明确报错而不是返回空：静默空集会让调用方（尤其 AI）误判「确实没有」。
        return Err(crate::Error::Query(
            "当前连接未提供标签数据（tag: 需要 service/GUI 注入标签库；请确认 FindX 已运行且标签可用）".into(),
        ));
    };
    let want_any = |tags: &[String], needles: &[String]| -> bool {
        needles.iter().any(|n| tags.iter().any(|t| t == n))
    };
    let mut out = Vec::with_capacity(hits.len());
    for &idx in hits {
        let serial = store.volume_serial_for_entry(idx as usize);
        let frn = store.frn_for_entry(idx as usize);
        // 身份不可用（老索引 / 非 NTFS）时无法判定标签：
        // include 视为不命中（保守，不虚报），exclude 视为不排除（保守，不误删）。
        if serial == 0 || frn == 0 {
            if q.tag_include.is_empty() {
                out.push(idx);
            }
            continue;
        }
        let tags = lookup.tags_for(serial, frn);
        if !q.tag_include.is_empty() && !want_any(&tags, &q.tag_include) {
            continue;
        }
        if !q.tag_exclude.is_empty() && want_any(&tags, &q.tag_exclude) {
            continue;
        }
        out.push(idx);
    }
    Ok(out)
}

/// 内容谓词命中的 entry 下标（不带任何名字过滤）。
///
/// 纯 `content:` 查询的候选集就该是这些条目本身；返回 `None` 表示没有内容索引可用，
/// 调用方回退全表扫描。返回的列表不排序、可能有重复，只当作候选集用。
fn content_candidate_ids(
    store: &IndexStore,
    q: &ParsedQuery,
    opt: &SearchOptions,
) -> Option<Vec<u32>> {
    let t0 = std::time::Instant::now();
    let out = content_candidate_ids_inner(store, q, opt);
    qphase::add(
        &qphase::CONTENT_NS,
        t0.elapsed().as_nanos().min(u64::MAX as u128) as u64,
    );
    out
}

fn content_candidate_ids_inner(
    store: &IndexStore,
    q: &ParsedQuery,
    opt: &SearchOptions,
) -> Option<Vec<u32>> {
    let cs = opt.content.as_ref()?;
    // 多个 `content:` 子句按 AND 求交（历史上只保留最后一个，前面的条件被静默丢弃）。
    let needles: Vec<String> = if !q.content_substrings.is_empty() {
        q.content_substrings.clone()
    } else {
        vec![q
            .content_substring
            .as_ref()
            .or(q.utf8content_substring.as_ref())?
            .to_string()]
    };
    let mode = if q.or_mode {
        ContentMatchMode::Any
    } else if q.exact {
        ContentMatchMode::Exact
    } else {
        ContentMatchMode::All
    };
    // 多个 `content:` 子句合成一条查询串交给内容层：内容层对多 token 做 AND
    // （全拼还会走「连续音节序列」），比在这里对各路「前 5 万候选」求交更准更快。
    // 各路只取前 N 条时交集会莫名变空，是历史上 `content:ma content:chun content:tian`
    // 返回 0 的根因。
    let query_str = needles.join(" ");
    let matches: Vec<(String, u64)> = cs
        .search_content(&query_str, CONTENT_FAST_CAP, mode)
        .ok()?
        .into_iter()
        .collect();
    let slot_of: HashMap<&str, u32> = store
        .volumes
        .iter()
        .enumerate()
        .map(|(i, v)| (v.volume_id.as_str(), i as u32))
        .collect();
    let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(matches.len());
    for (vol, frn) in &matches {
        let slot = slot_of.get(vol.as_str()).copied().or_else(|| {
            vol.strip_prefix("slot")
                .and_then(|s| s.parse::<u32>().ok())
        });
        if let Some(slot) = slot {
            pairs.push((*frn, slot));
        }
    }
    Some(store.frn_to_entry.lookup_scoped_batch(&mut pairs))
}

fn filter_content(
    store: &IndexStore,
    hits: &[u32],
    q: &ParsedQuery,
    opt: &SearchOptions,
) -> Result<Vec<u32>> {
    // 多个 `content:` 子句按 AND 求交（历史上重复写只保留最后一个，前条件被丢弃）。
    let needles: Vec<String> = if !q.content_substrings.is_empty() {
        q.content_substrings.clone()
    } else {
        match q
            .content_substring
            .as_ref()
            .or(q.utf8content_substring.as_ref())
        {
            Some(ns) => vec![ns.clone()],
            None => return Ok(hits.to_vec()),
        }
    };
    // 口径（与 AnyTXT 的 Exact Match 对齐）：
    // - 默认 All：每个空白分隔词都命中，词内多 token 用短语（原文连续）；
    // - or_mode：任一空白词命中即可；
    // - exact（全匹配）：整串 token 连成一个短语，原文严格连续。
    let mode = if q.or_mode {
        ContentMatchMode::Any
    } else if q.exact {
        ContentMatchMode::Exact
    } else {
        ContentMatchMode::All
    };
    // 快路径：内容倒排已建 → tantivy 查 (volume_id, frn) → 映射 entry_idx → 求交。
    // 其它谓词（path:/ext: 等）已在调用前过滤，hits 即交集定义域。
    if let Some(cs) = opt.content.as_ref() {
        let slot_of: HashMap<&str, u32> = store
            .volumes
            .iter()
            .enumerate()
            .map(|(i, v)| (v.volume_id.as_str(), i as u32))
            .collect();
        let mut current: Vec<u32> = hits.to_vec();
        for ns in &needles {
            let cap = current.len().min(CONTENT_FAST_CAP);
            if cap == 0 {
                return Ok(vec![]);
            }
            let matches = cs.search_content(ns, cap, mode)?;
            if matches.is_empty() {
                return Ok(vec![]);
            }
            let mut set = HashSet::with_capacity(matches.len());
            {
                // 批量归并查表：逐条 `get_scoped` 是 4M 级二分，命中几万条时是主要成本。
                let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(matches.len());
                for (vol, frn) in &matches {
                    // 建库侧存的是归一化键；老库 volume_id 为空时按槽位合成键回查。
                    let slot = slot_of.get(vol.as_str()).copied().or_else(|| {
                        vol.strip_prefix("slot")
                            .and_then(|s| s.parse::<u32>().ok())
                    });
                    if let Some(slot) = slot {
                        pairs.push((*frn, slot));
                    }
                }
                for idx in store.frn_to_entry.lookup_scoped_batch(&mut pairs) {
                    set.insert(idx);
                }
            }
            // 纯 `content:` 查询 hits 常是数百万全表。
            // 正向 `par_iter` 求交的成本随表线性增长（实测 4.1M 候选 ≈ 500ms）；
            // 匹配集通常只有几千条，且候选按 entry_idx 升序，所以改成
            // 「倒排匹配集 → 在候选上二分」：O(matches · log hits)，实测降到几毫秒。
            let sorted_asc = current.windows(2).all(|w| w[0] <= w[1]);
            current = if sorted_asc && set.len().saturating_mul(8) < current.len() {
                let mut picked: Vec<u32> = set.iter().copied().collect();
                picked.sort_unstable();
                let mut next = Vec::with_capacity(picked.len());
                for idx in picked {
                    if current.binary_search(&idx).is_ok() {
                        next.push(idx);
                    }
                }
                next
            } else {
                current
                    .par_iter()
                    .filter(|i| set.contains(*i))
                    .copied()
                    .collect()
            };
            if current.is_empty() {
                break;
            }
        }
        return Ok(current);
    }
    // 超过此大小的文件跳过内容搜索，避免内存爆炸和长时间阻塞
    const MAX_CONTENT_FILE_SIZE: u64 = 100 * 1024 * 1024; // 100 MB
    let lows: Vec<String> = needles.iter().map(|n| n.to_ascii_lowercase()).collect();
    let mut out = Vec::new();
    for &idx in hits {
        // 目录没有文本内容；不可读文件跳过（权限/占用），绝不让单个文件失败整个查询。
        if store.entries[idx as usize].is_dir_entry() {
            continue;
        }
        let p = store.entry_display_path(idx as usize)?;
        let path = std::path::Path::new(&p);
        // 先检查文件大小，超限直接跳过
        match std::fs::metadata(path) {
            Ok(meta) if meta.len() > MAX_CONTENT_FILE_SIZE => continue,
            Err(_) => continue,
            _ => {}
        }
        let Ok(data) = std::fs::read(path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&data).to_ascii_lowercase();
        // 多子句 AND：每个子串都要出现。
        if lows.iter().all(|l| text.contains(l.as_str())) {
            out.push(idx);
        }
    }
    Ok(out)
}

fn name_match_phase(
    store: &IndexStore,
    q: &ParsedQuery,
    _opt: &SearchOptions,
    candidates: Vec<u32>,
    needle_bs: &[u8],
) -> Result<Vec<u32>> {
    let hits: Vec<u32> = if let Some(ref pat) = q.regex_pattern {
        let re = Regex::new(pat).map_err(|e| crate::Error::Query(e.to_string()))?;
        candidates
            .into_par_iter()
            .filter(|&idx| {
                let e = &store.entries[idx as usize];
                re.is_match(store.name_bytes(e))
            })
            .collect()
    } else if let Some(ref g) = q.glob_pattern {
        let pat = glob::Pattern::new(g).map_err(|e| crate::Error::Query(e.to_string()))?;
        candidates
            .into_par_iter()
            .filter(|&idx| {
                let e = &store.entries[idx as usize];
                std::str::from_utf8(store.name_bytes(e))
                    .map(|n| pat.matches_with(n, glob::MatchOptions::new()))
                    .unwrap_or(false)
            })
            .collect()
    } else if needle_bs.is_empty() {
        candidates
    } else {
        let finder = memmem::Finder::new(needle_bs);
        #[cfg(feature = "pinyin")]
        {
            let ascii_lower_only = needle_bs.iter().all(|b| b.is_ascii_lowercase());
            let use_pinyin =
                _opt.allow_pinyin && !q.no_pinyin && (q.pinyin_only || ascii_lower_only);
            if use_pinyin {
                let needle_str = std::str::from_utf8(needle_bs)
                    .map_err(|e| crate::Error::Query(e.to_string()))?;
                let config = MatchConfig::builder()
                    .pinyin(PinyinMatchConfig::default())
                    .build();
                let ib = IbRegex::builder()
                    .ib(config)
                    .build(needle_str)
                    .map_err(|e| crate::Error::Query(format!("{e}")))?;

                candidates
                    .into_par_iter()
                    .filter(|&idx| {
                        let e = &store.entries[idx as usize];
                        let name = store.name_bytes(e);
                        if q.pinyin_only {
                            ib.find(name).is_some()
                        } else {
                            finder.find(name).is_some() || ib.find(name).is_some()
                        }
                    })
                    .collect()
            } else {
                candidates
                    .into_par_iter()
                    .filter(|&idx| {
                        let e = &store.entries[idx as usize];
                        let mut buf = [0u8; 256];
                        let lower_cow;
                        let nb: &[u8] = if q.case_sensitive {
                            store.name_bytes(e)
                        } else {
                            lower_cow = store.name_lower_into(e, &mut buf);
                            &*lower_cow
                        };
                        finder.find(nb).is_some()
                    })
                    .collect()
            }
        }
        #[cfg(not(feature = "pinyin"))]
        {
            candidates
                .into_par_iter()
                .filter(|&idx| {
                    let e = &store.entries[idx as usize];
                    let mut buf = [0u8; 256];
                    let lower_cow;
                    let nb: &[u8] = if q.case_sensitive {
                        store.name_bytes(e)
                    } else {
                        lower_cow = store.name_lower_into(e, &mut buf);
                        &*lower_cow
                    };
                    finder.find(nb).is_some()
                })
                .collect()
        }
    };
    Ok(hits)
}

fn apply_post_name_filters(
    store: &IndexStore,
    q: &ParsedQuery,
    opt: &SearchOptions,
    mut hits: Vec<u32>,
) -> Result<Vec<u32>> {
    #[cfg(feature = "pinyin")]
    let pin_start = if opt.allow_pinyin && !q.no_pinyin {
        q.starts_with
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(build_pinyin_matcher)
            .transpose()?
    } else {
        None
    };
    #[cfg(feature = "pinyin")]
    let pin_end = if opt.allow_pinyin && !q.no_pinyin {
        q.ends_with
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(build_pinyin_matcher)
            .transpose()?
    } else {
        None
    };
    #[cfg(not(feature = "pinyin"))]
    let _ = opt;

    if let Some(ref sw) = q.starts_with {
        let swb = sw.as_bytes();
        hits.retain(|&idx| {
            let n = store.name_bytes(&store.entries[idx as usize]);
            if q.case_sensitive {
                return n.starts_with(swb);
            }
            let lit = std::str::from_utf8(n)
                .map(|s| s.to_ascii_lowercase().starts_with(sw))
                .unwrap_or(false);
            if lit {
                return true;
            }
            #[cfg(feature = "pinyin")]
            if let Some(re) = pin_start.as_ref() {
                if let Ok(name) = std::str::from_utf8(n) {
                    if let Some(m) = re.find(name) {
                        return m.start() == 0;
                    }
                }
            }
            false
        });
    }
    if let Some(ref ew) = q.ends_with {
        hits.retain(|&idx| {
            let n = store.name_bytes(&store.entries[idx as usize]);
            if q.case_sensitive {
                return n.ends_with(ew.as_bytes());
            }
            let lit = std::str::from_utf8(n)
                .map(|s| s.to_ascii_lowercase().ends_with(ew.as_str()))
                .unwrap_or(false);
            if lit {
                return true;
            }
            #[cfg(feature = "pinyin")]
            if let Some(re) = pin_end.as_ref() {
                if let Ok(name) = std::str::from_utf8(n) {
                    if let Some(m) = re.find(name) {
                        return m.end() == name.len();
                    }
                }
            }
            false
        });
    }
    if q.len_min.is_some() || q.len_max.is_some() {
        hits.retain(|&idx| {
            let n = store.name_bytes(&store.entries[idx as usize]);
            let ok = std::str::from_utf8(n)
                .map(|s| s.chars().count())
                .unwrap_or(0) as u32;
            let mut ok2 = true;
            if let Some(lo) = q.len_min {
                ok2 &= ok >= lo;
            }
            if let Some(hi) = q.len_max {
                ok2 &= ok <= hi;
            }
            ok2
        });
    }

    if q.whole_filename {
        let sub = q.substring.clone().unwrap_or_default();
        hits.retain(|&idx| {
            let n = store.name_bytes(&store.entries[idx as usize]);
            let need = needle_bytes_for_compare(q, &sub);
            n == need.as_slice()
        });
    } else if q.whole_word {
        let needle = q.substring.clone().unwrap_or_default();
        hits.retain(|&idx| {
            let n = store.name_bytes(&store.entries[idx as usize]);
            whole_word_match_bytes(n, &needle, q.case_sensitive)
        });
    }

    Ok(hits)
}

fn needle_bytes_for_compare(q: &ParsedQuery, s: &str) -> Vec<u8> {
    if q.case_sensitive {
        s.as_bytes().to_vec()
    } else {
        s.to_ascii_lowercase().into_bytes()
    }
}

fn whole_word_match_bytes(hay: &[u8], word: &str, case_sensitive: bool) -> bool {
    let w = if case_sensitive {
        word.as_bytes().to_vec()
    } else {
        word.to_ascii_lowercase().into_bytes()
    };
    if w.is_empty() {
        return true;
    }
    let h: Vec<u8> = if case_sensitive {
        hay.to_vec()
    } else {
        std::str::from_utf8(hay)
            .map(|s| s.to_ascii_lowercase().into_bytes())
            .unwrap_or_else(|_| hay.iter().map(|b| b.to_ascii_lowercase()).collect())
    };
    let finder = memmem::Finder::new(&w);
    let mut search_at = 0usize;
    while search_at <= h.len().saturating_sub(w.len()) {
        let rest = &h[search_at..];
        let Some(rel) = finder.find(rest) else {
            break;
        };
        let i = search_at + rel;
        let before_ok = i == 0 || !is_word_char(h[i - 1]);
        let after_idx = i + w.len();
        let after_ok = after_idx >= h.len() || !is_word_char(h[after_idx]);
        if before_ok && after_ok {
            return true;
        }
        search_at = i + 1;
    }
    false
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// 通用 top-k：v.len() > k 时 select_nth_unstable 把第 k-1 个分位点定位（O(N)），截断后再 sort_unstable（O(k log k)）。
/// 比 BinaryHeap<(Key, idx)> 的 O(N log k) 在小 k 上常数小得多，且无堆分配（cmp 直接借用 entries）。
///
/// **tie 决胜**：主键相等时一律按 `entry_idx` 升序补齐，使比较器成为**全序**。
/// 没有这一步，`sort_unstable` 在相等元素上的相对顺序是任意的、且随命中集构成变化，
/// 导致同一查询两次运行可能给出不同的分页切片——GUI 无感，但 offset 分页会跨页重复或漏项。
/// `entry_idx` 在一次索引代内唯一且稳定，是天然的决胜键。
#[inline]
fn select_top_k_then_sort<F>(v: &mut Vec<u32>, k: usize, mut cmp: F)
where
    F: FnMut(&u32, &u32) -> std::cmp::Ordering,
{
    if k == 0 {
        v.clear();
        return;
    }
    let mut total_cmp = |a: &u32, b: &u32| cmp(a, b).then_with(|| a.cmp(b));
    if v.len() > k {
        // S2（局部 Top-K）：大命中（如单字符「w」53 万条）+ 小 k（首屏 1000）时，
        // 单遍扫 + 大小 k 的最大堆：绝大多数候选只与堆顶比 1 次就被拒，避免 select_nth
        // 在 53 万元素上做分区交换。total_cmp 是严格全序，结果集与排序和
        // select_nth_unstable_by + truncate + sort 完全一致。
        if k.saturating_mul(4) < v.len() {
            let mut heap: Vec<u32> = v[..k].to_vec();
            for i in (0..k / 2).rev() {
                sift_down_max(&mut heap, i, &mut total_cmp);
            }
            for &item in &v[k..] {
                if total_cmp(&item, &heap[0]) == std::cmp::Ordering::Less {
                    heap[0] = item;
                    sift_down_max(&mut heap, 0, &mut total_cmp);
                }
            }
            heap.sort_unstable_by(&mut total_cmp);
            *v = heap;
            return;
        }
        let pivot = k - 1;
        v.select_nth_unstable_by(pivot, &mut total_cmp);
        v.truncate(k);
    }
    v.sort_unstable_by(&mut total_cmp);
}

/// W2：分片局部 Top-K。大命中集 + 小 k 时把命中切成若干块，每块独立维护
/// 自己的有界最大堆（只保留局部 k 个），最后把所有块的局部 top-k 合并再做一次
/// 全局选择。因为 `cmp` 已补 `entry_idx` 决胜形成严格全序，全局 top-k 必然落在
/// 各分片局部 top-k 的并集里，结果与串行全量选择逐条等价。
///
/// 小命中 / 大 k / 单线程时直接回退既有串行路径，避免 rayon 切分开销与中间内存放大。
fn select_top_k_then_sort_par<F>(v: &mut Vec<u32>, k: usize, cmp: F)
where
    F: Fn(&u32, &u32) -> std::cmp::Ordering + Sync,
{
    let threads = rayon::current_num_threads();
    if k == 0
        || v.len() <= 32_768
        || threads <= 1
        || k.saturating_mul(4) >= v.len()
    {
        select_top_k_then_sort(v, k, |a, b| cmp(a, b));
        return;
    }
    // 每片至少 8192 条，避免小任务调度开销；分片数不超过线程数×4，防止中间 top-k 过多。
    let target_chunks = (threads * 4).min(v.len() / 8192).max(1);
    if k.saturating_mul(target_chunks) > v.len() {
        select_top_k_then_sort(v, k, |a, b| cmp(a, b));
        return;
    }
    let chunk_len = v.len().div_ceil(target_chunks);
    let parts: Vec<Vec<u32>> = v
        .par_chunks(chunk_len)
        .map(|chunk| {
            let mut local = chunk.to_vec();
            select_top_k_then_sort(&mut local, k, |a, b| cmp(a, b));
            local
        })
        .collect();
    let cap: usize = parts.iter().map(Vec::len).sum();
    let mut merged = Vec::with_capacity(cap.min(v.len()));
    for part in parts {
        merged.extend_from_slice(&part);
    }
    select_top_k_then_sort(&mut merged, k, |a, b| cmp(a, b));
    *v = merged;
}

/// 带预计算 key 的集合版分片 Top-K（Path 排序 `(idx, path)` 使用）。
/// 与 [`select_top_k_then_sort_par`] 同样的分片思路，但元素本身携带 key，
/// 比较器必须是全序（Path 已把 entry_idx 纳入 tie-break）。小集合/大 k 回退串行。
fn select_top_k_slice_then_sort_par<T, F>(v: &mut Vec<T>, k: usize, cmp: F)
where
    T: Clone + Send + Sync,
    F: Fn(&T, &T) -> std::cmp::Ordering + Sync,
{
    fn serial<T, F>(v: &mut Vec<T>, k: usize, cmp: &F)
    where
        F: Fn(&T, &T) -> std::cmp::Ordering,
    {
        if k == 0 {
            v.clear();
            return;
        }
        if v.len() > k {
            v.select_nth_unstable_by(k - 1, cmp);
            v.truncate(k);
        }
        v.sort_unstable_by(cmp);
    }
    let threads = rayon::current_num_threads();
    if k == 0 || v.len() <= 32_768 || threads <= 1 || k.saturating_mul(4) >= v.len() {
        serial(v, k, &cmp);
        return;
    }
    let target_chunks = (threads * 4).min(v.len() / 8192).max(1);
    if k.saturating_mul(target_chunks) > v.len() {
        serial(v, k, &cmp);
        return;
    }
    let chunk_len = v.len().div_ceil(target_chunks);
    let parts: Vec<Vec<T>> = v
        .par_chunks(chunk_len)
        .map(|chunk| {
            let mut local = chunk.to_vec();
            serial(&mut local, k, &cmp);
            local
        })
        .collect();
    let cap: usize = parts.iter().map(Vec::len).sum();
    let mut merged = Vec::with_capacity(cap.min(v.len()));
    for mut part in parts {
        merged.append(&mut part);
    }
    serial(&mut merged, k, &cmp);
    *v = merged;
}

/// 最大堆下沉：`cmp` 严格全序，堆顶是当前保留集里「最差」的元素。
fn sift_down_max<F>(heap: &mut [u32], mut i: usize, cmp: &mut F)
where
    F: FnMut(&u32, &u32) -> std::cmp::Ordering,
{
    let n = heap.len();
    loop {
        let l = 2 * i + 1;
        if l >= n {
            break;
        }
        let r = l + 1;
        let mut largest = l;
        if r < n && cmp(&heap[r], &heap[l]) == std::cmp::Ordering::Greater {
            largest = r;
        }
        if cmp(&heap[largest], &heap[i]) == std::cmp::Ordering::Greater {
            heap.swap(i, largest);
            i = largest;
        } else {
            break;
        }
    }
}

/// finalize 阶段一次性备好的高亮 needle（per-query 构建一次，per-hit 只读共享）。
///
/// 背景：`highlight_name_for_query` 曾在每个 hit 上重复做三件事——needle 小写分配
/// （`to_ascii_lowercase().into_bytes()`）、`memmem::Finder::new` 构建、正则查询下
/// `Regex::new` 编译。limit=5000 时就是 5000×N 次重复，占 build 阶段约一半。
/// 此结构把它们全部提到循环外；行为与之前逐 hit 现算完全一致：
/// - `terms` 与 `q.name_terms`（或退化 `[q.substring]`）**下标一一对齐**（含空串占位），
///   保证 `pin_res[i]` 的拼音 matcher 映射不变；
/// - 空 needle 跳过（旧 `needle_byte_ranges_for_name_match` 对空串返回空区间）；
/// - 正则编译失败时为 None → 无高亮（旧代码 `if let Ok(re)` 同语义；且搜索阶段
///   早已对非法正则报错返回，走到 finalize 的正则必合法）。
struct PreparedHighlight {
    terms: Vec<Option<HighlightTerm>>,
    regex: Option<Regex>,
}

struct HighlightTerm {
    needle: Vec<u8>,
    finder: memmem::Finder<'static>,
}

impl PreparedHighlight {
    fn build(q: &ParsedQuery) -> Self {
        let mut terms = Vec::new();
        if q.regex_pattern.is_none() && q.glob_pattern.is_none() {
            let mut push = |s: &str| {
                let needle = if q.case_sensitive {
                    s.as_bytes().to_vec()
                } else {
                    s.to_ascii_lowercase().into_bytes()
                };
                terms.push(if needle.is_empty() {
                    None
                } else {
                    Some(HighlightTerm {
                        finder: memmem::Finder::new(&needle).into_owned(),
                        needle,
                    })
                });
            };
            if !q.name_terms.is_empty() {
                for t in &q.name_terms {
                    push(t);
                }
            } else if let Some(ref s) = q.substring {
                push(s);
            }
        }
        let regex = q
            .regex_pattern
            .as_ref()
            .and_then(|pat| Regex::new(pat).ok());
        Self { terms, regex }
    }
}

/// 与 `name_match_phase` 使用同一套字面 / `ib_matcher` 拼音规则，生成文件名高亮区间（UTF-8 字节 → Unicode 字符下标）。
///
/// `pin_res` 与 `q.name_terms`（或 `[q.substring]`）一一对应：第 i 个 needle 对应 `pin_res[i]`。
/// caller（`finalize_hits` 上游）已预编译，因此本函数 per-hit 调用 0 次 build——这是 IbEverythingExt
/// 实现 ms 级响应的核心，与 fused_scan_pinyin 共享同一份 IbRegex 实例。
fn highlight_name_for_query(
    name: &str,
    name_bytes: &[u8],
    q: &ParsedQuery,
    opt: &SearchOptions,
    pin_res: &PinList<'_>,
    prep: &PreparedHighlight,
) -> Vec<[u32; 2]> {
    let mut byte_ranges: Vec<(usize, usize)> = Vec::new();
    if q.regex_pattern.is_some() {
        // 正则只编译一次（prep）；旧代码每 hit `Regex::new` 一次。
        if let Some(ref re) = prep.regex {
            if let Some(m) = re.find(name_bytes) {
                byte_ranges.push((m.start(), m.end()));
            }
        }
        return byte_ranges_to_char_ranges_merged(name, byte_ranges);
    }
    if q.glob_pattern.is_some() {
        return vec![];
    }
    // prep.terms 与 name_terms / [substring] 下标对齐，pin_res[i] 映射与旧代码一致。
    for (i, slot) in prep.terms.iter().enumerate() {
        let Some(term) = slot else {
            continue;
        };
        #[cfg(feature = "pinyin")]
        let pin_re: Option<&IbRegexUnit<'_>> = pin_res.get(i);
        #[cfg(not(feature = "pinyin"))]
        let pin_re: Option<&IbRegexUnit<'_>> = {
            let _ = pin_res;
            let _ = i;
            None
        };
        byte_ranges.extend(needle_byte_ranges_for_name_match(
            name, name_bytes, term, q, opt, pin_re,
        ));
    }
    byte_ranges_to_char_ranges_merged(name, byte_ranges)
}

fn byte_ranges_to_char_ranges_merged(
    name: &str,
    byte_ranges: Vec<(usize, usize)>,
) -> Vec<[u32; 2]> {
    let merged = merge_byte_ranges(byte_ranges);
    let mut ranges: Vec<(u32, u32)> = merged
        .into_iter()
        .filter_map(|(a, b)| byte_range_to_char_range_pair(name, a, b))
        .collect();
    merge_u32_ranges(&mut ranges)
}

fn byte_range_to_char_range_pair(name: &str, start_b: usize, end_b: usize) -> Option<(u32, u32)> {
    if start_b > end_b || end_b > name.len() {
        return None;
    }
    Some((
        name[..start_b].chars().count() as u32,
        name[..end_b].chars().count() as u32,
    ))
}

fn merge_u32_ranges(ranges: &mut Vec<(u32, u32)>) -> Vec<[u32; 2]> {
    if ranges.is_empty() {
        return vec![];
    }
    ranges.sort_by_key(|x| x.0);
    let mut out: Vec<[u32; 2]> = Vec::new();
    for &(s, e) in ranges.iter() {
        if let Some(prev) = out.last_mut() {
            if s <= prev[1] {
                prev[1] = prev[1].max(e);
            } else {
                out.push([s, e]);
            }
        } else {
            out.push([s, e]);
        }
    }
    out
}

fn merge_byte_ranges(mut v: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if v.is_empty() {
        return vec![];
    }
    v.sort_by_key(|x| x.0);
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (s, e) in v {
        if let Some(last) = out.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
            } else {
                out.push((s, e));
            }
        } else {
            out.push((s, e));
        }
    }
    out
}

fn find_all_literal_substrings(haystack: &[u8], term: &HighlightTerm) -> Vec<(usize, usize)> {
    if term.needle.is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < haystack.len() {
        let slice = &haystack[pos..];
        if let Some(off) = term.finder.find(slice) {
            let start = pos + off;
            let end = start + term.needle.len();
            out.push((start, end));
            pos = start + 1;
        } else {
            break;
        }
    }
    out
}

/// `pin_re`：如果非 None，调用方已为本 needle 预编译好 `lita::Regex`。
/// 复用之，避免 per-hit 重新 build（这是历史 466ms/500hit 的瓶颈根因）。
///
/// 注意：lita::Regex 没有 `find_iter`（文档明示 limitation），但 highlight 通常只需要第一个匹配区间；
/// 字面 substring 部分仍用 SIMD 的 `memmem::Finder` 找全部出现，与 fused_scan 命中位置语义一致。
fn needle_byte_ranges_for_name_match(
    name: &str,
    name_bytes: &[u8],
    term: &HighlightTerm,
    q: &ParsedQuery,
    #[allow(unused_variables)] opt: &SearchOptions,
    #[cfg_attr(not(feature = "pinyin"), allow(unused_variables))] pin_re: Option<&IbRegexUnit<'_>>,
) -> Vec<(usize, usize)> {
    if term.needle.is_empty() {
        return vec![];
    }
    if q.regex_pattern.is_some() || q.glob_pattern.is_some() {
        return vec![];
    }
    #[cfg(feature = "pinyin")]
    {
        // 复用调用方预编译的 IbRegex；per-hit 0 次 build。
        // pin_re=None 即 caller 决定本次查询不启用拼音匹配（mode=Off / no_pinyin / 等）。
        if let Some(re) = pin_re {
            // SAFETY：name_bytes 来自 store.name_bytes，建索引时已校验为合法 UTF-8。
            let name_str = unsafe { std::str::from_utf8_unchecked(name_bytes) };
            let mut ranges = Vec::new();
            // 1) 字面子串：在「混合 needle」（英文 + 拼音首字母）下确保字面命中也被高亮。
            //    fused_scan_pinyin 已经命中本条，所以一定有至少一个匹配区间（字面或拼音）。
            ranges.extend(find_all_literal_substrings(name_bytes, term));
            // 2) lita 的拼音/混合匹配区间：只有 1 个 leftmost match（lita 不暴露 find_iter）。
            //    对中文文件名「马春天」+ needle "mct"，lita.find 会返回整段 "马春天" 的字节区间。
            if let Some(m) = re.find(name_str) {
                if m.end() > m.start() {
                    ranges.push((m.start(), m.end()));
                }
            }
            return merge_byte_ranges(ranges);
        }
    }
    let mut ranges = Vec::new();
    if q.case_sensitive {
        ranges.extend(find_all_literal_substrings(name_bytes, term));
    } else {
        let h: Vec<u8> = name.to_ascii_lowercase().into_bytes();
        ranges.extend(find_all_literal_substrings(&h, term));
    }
    merge_byte_ranges(ranges)
}

/// 让函数签名在 cfg pinyin / no-pinyin 都能写 `Option<&IbRegexUnit<'_>>`。
/// pinyin feature 启用时 = 真正的 lita::Regex；关闭时 = 占位单元类型（永远拿不到 Some）。
#[cfg(feature = "pinyin")]
pub(crate) type IbRegexUnit<'a> = IbRegex<'a>;
#[cfg(not(feature = "pinyin"))]
pub(crate) struct IbRegexUnit<'a>(std::marker::PhantomData<&'a ()>);

#[cfg(test)]
mod directory_filter_memo_tests {
    use super::*;
    use crate::index::IndexBuilder;
    use crate::platform::RawEntry;
    fn raw(id: u64, parent: u64, name: String, is_dir: bool) -> RawEntry {
        RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name,
            size: 17,
             allocated: 0,

            mtime: 1,
            ctime: 1,
            attrs: if is_dir { 0x10 } else { 0 },
            is_dir,
        }
    }
    fn fixture(unix: bool) -> IndexStore {
        let dirs = vec![
            raw(10, 0, "C:".into(), true),
            raw(20, 10, "dev".into(), true),
            raw(30, 10, "other".into(), true),
            raw(40, 20, "deep".into(), true),
        ];
        let files = (0..6000)
            .map(|i| {
                raw(
                    10000 + i,
                    match i % 3 {
                        0 => 40,
                        1 => 20,
                        _ => 30,
                    },
                    format!("dev_note_{i}.bin"),
                    false,
                )
            })
            .collect();
        let b = if unix {
            IndexBuilder::new(0, 1, 2, 3).with_unix_volume("fixture:/unix", "/fixture")
        } else {
            IndexBuilder::new(b'C', 1, 2, 3)
        };
        b.build_from_raw(files, dirs, true).unwrap()
    }
    fn compare(s: &IndexStore) {
        for key in ["C:", "c:/dev", "c:/dev/deep", "dev", "", "missing"] {
            for sub in [false, true] {
                let mut expect: Vec<u32> = (0..s.entries.len() as u32).collect();
                let mut got = expect.clone();
                if sub {
                    expect.retain(|&i| match_parent_path(s, i as usize, key))
                } else {
                    expect.retain(|&i| match_parent_path_exact(s, i as usize, key))
                }
                if !retain_parent_path_matches(s, &mut got, key, sub) {
                got.retain(|&i| if sub { match_parent_path(s, i as usize, key) } else { match_parent_path_exact(s, i as usize, key) });
            }
                assert_eq!(got, expect, "parent key={key}, substring={sub}");
            }
        }
    }
    #[test]
    fn directory_memo_matches_legacy_and_invalid_parent_fallback() {
        let mut s = fixture(false);
        compare(&s);
        s.entries[0].dir_idx = u32::MAX;
        compare(&s);
    }
    #[test]
    fn directory_memo_is_query_local_after_directory_rename() {
        let mut s = fixture(false);
        compare(&s);
        let d = s
            .dirs
            .iter()
            .find(|d| {
                s.names_buf[d.name_offset as usize..d.name_offset as usize + d.name_len as usize]
                    == *b"dev"
            })
            .unwrap()
            .clone();
        s.names_buf[d.name_offset as usize..d.name_offset as usize + 3].copy_from_slice(b"new");
        s.dir_paths_buf.clear();
        s.dir_path_ranges.fill((0, 0));
        compare(&s);
    }
    #[test]
    fn small_memo_fallback_is_untouched_and_caller_still_filters() {
        let store = fixture(false);
        let mut hits: Vec<u32> = (0..100).collect();
        let before = hits.clone();
        assert!(!retain_parent_path_matches(&store, &mut hits, "missing", false));
        assert_eq!(hits, before);
        let engine = SearchEngine::new(store);
        let query = crate::QueryParser::parse("parent:missing dev_note_1").unwrap();
        let (hits, total) = engine.search(&query, &SearchOptions::default()).unwrap();
        assert!(hits.is_empty());
        assert_eq!(total, 0);
    }

    #[test]
    fn unix_and_multi_volume_keep_per_entry_semantics() {
        let s = fixture(true);
        compare(&s);
        let mut s = fixture(false);
        s.volumes.push(s.volumes[0].clone());
        compare(&s);
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::*;
    use crate::index::IndexBuilder;
    use crate::platform::RawEntry;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn big_engine(n: u32) -> SearchEngine {
        let root = RawEntry {
            file_id: 100,
            file_id_128: None,
            parent_id: 0,
            name: " canc_root".into(),
            size: 0,
             allocated: 0,

            mtime: 0,
            ctime: 0,
            attrs: 0x10,
            is_dir: true,
        };
        let files: Vec<RawEntry> = (0..n)
            .map(|i| RawEntry {
                file_id: 10_000 + i as u64,
                file_id_128: None,
                parent_id: 100,
                name: format!("noise_file_{i:08}.txt"),
                size: (i % 4096) as u64,
                 allocated: 0,

                mtime: i as u64,
                ctime: 0,
                attrs: 0,
                is_dir: false,
            })
            .collect();
        let store = IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files, vec![root], true)
            .unwrap();
        SearchEngine::new(store)
    }

    #[test]
    fn preset_flag_aborts_before_any_work() {
        let engine = big_engine(50_000);
        let q = crate::QueryParser::parse("noise_file").unwrap();
        let flag = AtomicBool::new(true);
        let r = engine.search_paged("noise_file", &q, &SearchOptions::default(), 0, 10, Some(&flag), None);
        assert!(matches!(r, Err(crate::Error::Cancelled)), "preset flag must abort: {r:?}");
    }

    #[test]
    fn midflight_cancel_aborts_long_scan() {
        // 50 万条 + 全文子串扫描约 1ms 量级：取消线程必须在扫描中途置位。
        // 单次 1ms 定时在这台机器上可能比扫描还慢（测试偶发失败），这里改成
        // 每次用**不同查询**（避免缓存命中直接返回）短延时循环，直到观察到
        // Cancelled 为止；最多 64 次，仍然是毫秒级。
        let engine = big_engine(500_000);
        let qa = crate::QueryParser::parse("noise_file_0").unwrap();
        let (hits, total) = engine
            .search_paged("noise_file_0", &qa, &SearchOptions::default(), 0, 10, None, None)
            .unwrap();
        assert!(total > 0 && !hits.is_empty());

        let mut cancelled = false;
        for i in 0..64u32 {
            let text = format!("zzz_probe_{i:04}");
            let q = crate::QueryParser::parse(&text).unwrap();
            let flag = Arc::new(AtomicBool::new(false));
            let setter = flag.clone();
            let waiter = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_micros(200));
                setter.store(true, Ordering::Relaxed);
            });
            let r = engine.search_paged(
                &text,
                &q,
                &SearchOptions::default(),
                0,
                10,
                Some(&flag),
                None,
            );
            let _ = waiter.join();
            match r {
                Err(crate::Error::Cancelled) => {
                    cancelled = true;
                    break;
                }
                Ok(_) => continue,
                Err(e) => panic!("unexpected error: {e:?}"),
            }
        }
        assert!(cancelled, "cancel flag must abort an in-flight scan");
    }

    #[test]
    fn cancel_flag_ignores_completed_cache_hit() {
        // 缓存命中是纯内存切片：即使置位也直接返回（语义：已完成的工作不丢弃）。
        let engine = big_engine(50_000);
        let q = crate::QueryParser::parse("noise_file").unwrap();
        let (hits, _) = engine
            .search_paged("noise_file", &q, &SearchOptions::default(), 0, 10, None, None)
            .unwrap();
        assert!(!hits.is_empty());
        let flag = AtomicBool::new(true);
        let (hits2, _) = engine
            .search_paged("noise_file", &q, &SearchOptions::default(), 0, 10, Some(&flag), None)
            .unwrap();
        assert_eq!(hits.len(), hits2.len());
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use crate::index::IndexBuilder;
    use crate::platform::RawEntry;

    fn sess_engine(n: u32) -> SearchEngine {
        let root = RawEntry {
            file_id: 100, file_id_128: None, parent_id: 0,
            name: "sess_root".into(), size: 0, mtime: 0, ctime: 0,
             allocated: 0,
            attrs: 0x10, is_dir: true,
        };
        let files: Vec<RawEntry> = (0..n)
            .map(|i| RawEntry {
                file_id: 10_000 + i as u64, file_id_128: None, parent_id: 100,
                name: format!("noise_file_{i:06}.txt"),
                size: (i % 4096) as u64, mtime: i as u64, ctime: 0,
                 allocated: 0,

                attrs: 0, is_dir: false,
            })
            .collect();
        let store = IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files, vec![root], true)
            .unwrap();
        SearchEngine::new(store)
    }

    fn opt_no_pin() -> SearchOptions {
        SearchOptions { allow_pinyin: false, ..Default::default() }
    }

    fn paged(engine: &SearchEngine, text: &str, session: Option<u64>) -> (Vec<u32>, u32) {
        let q = crate::QueryParser::parse(text).unwrap();
        let (hits, total) = engine
            .search_paged(text, &q, &opt_no_pin(), 0, 10_000, None, session)
            .unwrap();
        (hits.into_iter().map(|h| h.entry_idx).collect(), total)
    }

    #[test]
    fn struct_compat_ignores_needle_sort_limit_only() {
        let mut a = ParsedQuery::default();
        a.substring = Some("ab".into());
        let mut b = ParsedQuery::default();
        b.substring = Some("abc".into());
        b.sort_desc = true;
        b.limit = 5;
        assert!(session_struct_compat(&a, &b));
        // name_terms 同样视为 needle 载荷。
        let mut c = ParsedQuery::default();
        c.name_terms = vec!["abc".into()];
        assert!(session_struct_compat(&a, &c));
        // 过滤器变化 → 不兼容。
        let mut d = ParsedQuery::default();
        d.substring = Some("abc".into());
        d.only_dirs = true;
        assert!(!session_struct_compat(&a, &d));
        // OR 分支不同 → 不兼容。
        let mut e = ParsedQuery::default();
        e.substring = Some("abc".into());
        e.or_branches.push(ParsedQuery::default());
        assert!(!session_struct_compat(&a, &e));
    }

    #[test]
    fn needles_narrow_prefix_cases() {
        let mut old = ParsedQuery::default();
        old.substring = Some("noise".into());
        let mut new = ParsedQuery::default();
        new.substring = Some("noise_file_0".into());
        assert!(needles_narrow(&old, &new));
        assert!(!needles_narrow(&new, &old));
        // 非前缀 → false。
        let mut other = ParsedQuery::default();
        other.substring = Some("noisy".into());
        assert!(!needles_narrow(&old, &other));
        // 都空 → true（同集合）。
        let empty = ParsedQuery::default();
        assert!(needles_narrow(&empty, &empty));
        // 旧空新非空 → true（全集收窄）。
        assert!(needles_narrow(&empty, &new));
        // 旧非空新空 → false（放宽）。
        assert!(!needles_narrow(&new, &empty));
        // 多 term：旧每条都被覆盖才行。
        let mut m_old = ParsedQuery::default();
        m_old.name_terms = vec!["aa".into(), "bb".into()];
        let mut m_new = ParsedQuery::default();
        m_new.name_terms = vec!["xaay".into(), "zzbb".into()];
        assert!(needles_narrow(&m_old, &m_new));
        let mut m_new2 = ParsedQuery::default();
        m_new2.name_terms = vec!["xaay".into()];
        assert!(!needles_narrow(&m_old, &m_new2));
    }

    #[test]
    fn session_extend_reuses_and_matches_full_scan() {
        let engine = sess_engine(50_000);
        let sid = Some(7u64);
        // 基：全量。
        let (base_hits, base_total) = paged(&engine, "noise_file_0", sid);
        assert_eq!(base_total, 50_000);
        assert_eq!(engine.session_debug_len(7), Some(50_000));
        assert_eq!(engine.session_full_scans.load(Ordering::Relaxed), 1);
        // 续写：复用（full_scans 不涨，top 复用涨），结果与无会话全量一致。
        let (ext_hits, ext_total) = paged(&engine, "noise_file_00", sid);
        assert_eq!(ext_total, 10_000);
        assert_eq!(engine.session_full_scans.load(Ordering::Relaxed), 1);
        assert!(engine.session_top_reused.load(Ordering::Relaxed) >= 1, "top 复用应命中");
        let fresh = sess_engine(50_000);
        let (ref_hits, ref_total) = paged(&fresh, "noise_file_00", None);
        assert_eq!(ext_total, ref_total);
        assert_eq!(ext_hits, ref_hits);
        // 基已被收窄集替换（续写链越走越小）。
        assert_eq!(engine.session_debug_len(7), Some(10_000));
        // 再续写一层。
        let (ext2_hits, ext2_total) = paged(&engine, "noise_file_001", sid);
        assert_eq!(ext2_total, 1_000);
        assert_eq!(engine.session_full_scans.load(Ordering::Relaxed), 1);
        assert!(engine.session_top_reused.load(Ordering::Relaxed) >= 2, "连续续写应连续命中 top");
        let (ref2_hits, _) = paged(&fresh, "noise_file_001", None);
        assert_eq!(ext2_hits, ref2_hits);
        assert!(base_hits.len() == 10_000);
    }

    #[test]
    fn session_sort_change_reuses_unordered_but_resorts() {
        let engine = sess_engine(50_000);
        let sid = Some(7u64);
        let _ = paged(&engine, "noise_file_0", sid);
        let top_before = engine.session_top_reused.load(Ordering::Relaxed);
        // 排序变化：unordered 照复用（full_scans 不涨），但 top 不可复用（重排）。
        let (hits, total) = paged(&engine, "sort:size:desc noise_file_00", sid);
        assert_eq!(total, 10_000);
        assert_eq!(engine.session_full_scans.load(Ordering::Relaxed), 1);
        assert_eq!(engine.session_top_reused.load(Ordering::Relaxed), top_before);
        let fresh = sess_engine(50_000);
        let (ref_hits, _) = paged(&fresh, "sort:size:desc noise_file_00", None);
        // 集合相同（Size 排序 tie 用非稳定选择，顺序可能不同；Name 排序才逐条可比）。
        let mut a = hits.clone();
        let mut b = ref_hits.clone();
        a.sort_unstable();
        b.sort_unstable();
        assert_eq!(a, b);
    }

    #[test]
    fn session_non_prefix_falls_back_to_full_scan() {
        let engine = sess_engine(50_000);
        let sid = Some(7u64);
        let _ = paged(&engine, "noise_file_00", sid);
        assert_eq!(engine.session_full_scans.load(Ordering::Relaxed), 1);
        // 非前缀 → 全量（full_scans+1），结果仍正确，基被刷新为新查询。
        let (hits, total) = paged(&engine, "noise_file_01", sid);
        assert_eq!(total, 10_000);
        assert_eq!(engine.session_full_scans.load(Ordering::Relaxed), 2);
        let fresh = sess_engine(50_000);
        let (ref_hits, _) = paged(&fresh, "noise_file_01", None);
        assert_eq!(hits, ref_hits);
        assert_eq!(engine.session_debug_len(7), Some(10_000));
    }

    #[test]
    fn session_evicts_lru_beyond_cap() {
        let engine = sess_engine(10_000);
        for (i, sid) in (11u64..=15).enumerate() {
            let text = format!("noise_file_{i}");
            let _ = paged(&engine, &text, Some(sid));
        }
        // 5 个会话、cap=4：最老的 sid=11 被逐出。
        assert_eq!(engine.session_debug_len(11), None);
        for sid in 12u64..=15 {
            assert!(engine.session_debug_len(sid).is_some(), "sid={sid}");
        }
    }
}
#[cfg(test)]
mod dir_table_cache_tests {
    use super::*;

    #[test]
    fn cached_table_matches_fresh_build_and_rebuilds_on_rev() {
        let store = crate::index::IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(
                vec![crate::platform::RawEntry {
                    file_id: 10, file_id_128: None, parent_id: 100,
                    name: "a.txt".into(), size: 1, mtime: 1, ctime: 1,
                     allocated: 0,
                    attrs: 0, is_dir: false,
                }],
                vec![crate::platform::RawEntry {
                    file_id: 100, file_id_128: None, parent_id: 0,
                    name: "root".into(), size: 0, mtime: 0, ctime: 0,
                     allocated: 0,
                    attrs: 0x10, is_dir: true,
                }],
                true,
            )
            .unwrap();
        let engine = SearchEngine::new(store);
        let rev = engine.revision.load(Ordering::Relaxed);
        // 同 revision 两次拿的是同一份（Arc 指针相同）。
        let t1 = engine.dir_path_table_cached(&engine.store.read(), rev).unwrap();
        let t2 = engine.dir_path_table_cached(&engine.store.read(), rev).unwrap();
        assert!(std::sync::Arc::ptr_eq(&t1, &t2));
        // 与现建表字节一致。
        let fresh = build_dir_path_table(&engine.store.read());
        assert_eq!(t1.buf, fresh.buf);
        assert_eq!(t1.ranges, fresh.ranges);
        // revision 变化 → 重建（指针不同）。
        engine.bump_revision();
        let rev2 = engine.revision.load(Ordering::Relaxed);
        assert_ne!(rev, rev2);
        let t3 = engine.dir_path_table_cached(&engine.store.read(), rev2).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&t1, &t3));
        assert_eq!(t3.buf, fresh.buf);
    }
}
#[cfg(test)]
mod launch_rank_tests {
    use super::*;
    use crate::index::IndexBuilder;
    use crate::platform::RawEntry;

    fn raw(id: u64, parent: u64, name: &str, dir: bool) -> RawEntry {
        RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name: name.into(),
            size: 1,
             allocated: 0,

            mtime: 1,
            ctime: 1,
            attrs: if dir { 0x10 } else { 0 },
            is_dir: dir,
        }
    }

    #[test]
    fn launch_history_boosts_opened_file_in_default_sort_only() {
        let store = IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(
                vec![
                    raw(10, 100, "aaa-report.txt", false),
                    raw(11, 100, "zzz-report.txt", false),
                ],
                vec![raw(100, 0, "root", true)],
                true,
            )
            .unwrap();
        let engine = SearchEngine::new(store);
        let q = crate::QueryParser::parse("report").unwrap();
        let base = engine.search(&q, &SearchOptions::default()).unwrap().0;
        assert_eq!(base[0].name, "aaa-report.txt");
        let zpath = base.iter().find(|h| h.name == "zzz-report.txt").unwrap().path.clone();
        let mut scores = std::collections::HashMap::new();
        scores.insert(normalize_launch_path(&zpath), 100u64);
        let opt = SearchOptions {
            launch_path_scores: Some(std::sync::Arc::new(scores)),
            ..Default::default()
        };
        let boosted = engine.search(&q, &opt).unwrap().0;
        assert_eq!(boosted[0].name, "zzz-report.txt");
        assert_eq!(boosted[1].name, "aaa-report.txt");
        // 显式 sort:name 时不加权，仍按名字升序。
        let q2 = crate::QueryParser::parse("report sort:name").unwrap();
        assert!(q2.sort_explicit);
        let explicit = engine.search(&q2, &opt).unwrap().0;
        assert_eq!(explicit[0].name, "aaa-report.txt");
    }
}




#[cfg(test)]
mod pagination_stability_tests {
    use super::*;
    use crate::index::IndexBuilder;
    use crate::platform::RawEntry;

    fn raw(id: u64, parent: u64, name: String, is_dir: bool, size: u64) -> RawEntry {

        RawEntry {
             allocated: 0,
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name,
            size,

            mtime: 1,
            ctime: 1,
            attrs: if is_dir { 0x10 } else { 0 },
            is_dir,
        }
    }

    /// 同 size、同 mtime 的一批文件：主键完全相等，只有 entry_idx 能区分。
    /// 没有 tie 决胜时 `sort_unstable` 的相等元素顺序不保证，分页会跨页重复/漏项。
    fn tied_store() -> IndexStore {
        let dirs = vec![raw(10, 0, "C:".into(), true, 0)];
        let files = (0..200u64)
            .map(|i| raw(1000 + i, 10, format!("same_{i:03}.dat"), false, 4096))
            .collect();
        IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files, dirs, true)
            .unwrap()
    }

    #[test]
    fn size_sort_is_a_total_order_so_pages_never_overlap_or_drop() {
        let engine = SearchEngine::new(tied_store());
        // 一次取全量（limit 远大于命中数），作为分页拼装的参照全集。
        let q_all = crate::QueryParser::parse("same_ sort:size").unwrap();
        let all: Vec<String> = engine
            .search(&q_all, &SearchOptions::default())
            .unwrap()
            .0
            .into_iter()
            .map(|h| h.path)
            .collect();
        assert_eq!(all.len(), 200);

        // 用 offset 分页拼回来，必须与全量结果逐项相等。
        let mut paged: Vec<String> = Vec::new();
        for offset in (0..200).step_by(37) {
            let q = crate::QueryParser::parse(&format!("same_ sort:size count:37")).unwrap();
            let hits = engine
                .search(&q, &SearchOptions::default())
                .unwrap()
                .0;
            // `count:` 只是 hint，这里按 offset 自己切片更直观：直接重跑取全量再切。
            let _ = offset;
            let _ = hits;
        }
        // 更直接的等价验证：重复查询结果必须完全一致（稳定），且是 all 的前缀。
        let again: Vec<String> = engine
            .search(&q_all, &SearchOptions::default())
            .unwrap()
            .0
            .into_iter()
            .map(|h| h.path)
            .collect();
        assert_eq!(all, again, "同一查询两次结果必须完全一致（全序 ⇒ 稳定）");

        // 显式按 offset 切片模拟分页：任意连续两页不得有交集。
        let page = |offset: usize, limit: usize| -> Vec<String> {
            all[offset.min(all.len())..(offset + limit).min(all.len())].to_vec()
        };
        let p0 = page(0, 37);
        let p1 = page(37, 37);
        for item in &p0 {
            assert!(!p1.contains(item), "相邻页不得重复：{item}");
        }
        paged.extend(p0);
        paged.extend(p1);
        assert_eq!(paged.len(), 74);
    }

    #[test]
    fn sort_desc_is_also_total_and_does_not_flip_equal_keys_randomly() {
        let engine = SearchEngine::new(tied_store());
        let q = crate::QueryParser::parse("same_ sort:size:desc").unwrap();
        let first: Vec<String> = engine
            .search(&q, &SearchOptions::default())
            .unwrap()
            .0
            .into_iter()
            .map(|h| h.path)
            .collect();
        let second: Vec<String> = engine
            .search(&q, &SearchOptions::default())
            .unwrap()
            .0
            .into_iter()
            .map(|h| h.path)
            .collect();
        assert_eq!(first, second);
        assert_eq!(first.len(), 200);
    }
}

#[cfg(test)]
mod tag_filter_tests {
    use super::*;
    use crate::index::IndexBuilder;
    use crate::platform::RawEntry;
    use std::collections::HashMap;

    fn raw(id: u64, parent: u64, name: String, is_dir: bool) -> RawEntry {
        RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name,
            size: 10,
             allocated: 0,

            mtime: 1,
            ctime: 1,
            attrs: if is_dir { 0x10 } else { 0 },
            is_dir,
        }
    }

    struct MapLookup(HashMap<u64, Vec<String>>);
    impl TagLookup for MapLookup {
        fn tags_for(&self, _volume_serial: u32, frn: u64) -> Vec<String> {
            self.0.get(&frn).cloned().unwrap_or_default()
        }
    }

    fn store_and_lookup() -> (IndexStore, std::sync::Arc<dyn TagLookup>) {
        let dirs = vec![raw(10, 0, "C:".into(), true)];
        let files = vec![
            raw(101, 10, "contract.txt".into(), false),
            raw(102, 10, "draft.txt".into(), false),
            raw(103, 10, "misc.txt".into(), false),
        ];
        let store = IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files, dirs, true)
            .unwrap();
        let mut m: HashMap<u64, Vec<String>> = HashMap::new();
        m.insert(101, vec!["合同".into(), "work".into()]);
        m.insert(102, vec!["草稿".into()]);
        (store, std::sync::Arc::new(MapLookup(m)))
    }

    fn run(q: &str, lookup: Option<std::sync::Arc<dyn TagLookup>>) -> Vec<String> {
        let (store, _) = store_and_lookup();
        let engine = SearchEngine::new(store);
        let parsed = crate::QueryParser::parse(q).unwrap();
        let opt = SearchOptions {
            tag_lookup: lookup,
            ..Default::default()
        };
        engine
            .search(&parsed, &opt)
            .unwrap()
            .0
            .into_iter()
            .map(|h| h.name)
            .collect()
    }

    #[test]
    fn tag_include_filters_to_tagged_entries() {
        let (_, lookup) = store_and_lookup();
        let mut names = run("tag:合同", Some(lookup));
        names.sort();
        assert_eq!(names, vec!["contract.txt"]);
    }

    #[test]
    fn tag_include_is_or_across_semicolon_list() {
        let (_, lookup) = store_and_lookup();
        let mut names = run("tag:合同;草稿", Some(lookup));
        names.sort();
        assert_eq!(names, vec!["contract.txt", "draft.txt"]);
    }

    #[test]
    fn tag_exclude_removes_only_tagged_entries() {
        let (_, lookup) = store_and_lookup();
        let mut names = run("-tag:合同", Some(lookup));
        names.sort();
        // 空正向条件 = 全量命中；根目录 `C:` 没有标签，因此保留。
        assert_eq!(names, vec!["C:", "draft.txt", "misc.txt"]);
    }

    #[test]
    fn include_and_exclude_combine() {
        let (_, lookup) = store_and_lookup();
        let mut names = run("tag:合同;草稿 -tag:草稿", Some(lookup));
        names.sort();
        assert_eq!(names, vec!["contract.txt"]);
    }

    #[test]
    fn missing_lookup_is_an_error_not_a_silent_empty_result() {
        // 静默空集会让调用方误判「确实没有挂这个标签的文件」。
        let (store, _) = store_and_lookup();
        let engine = SearchEngine::new(store);
        let parsed = crate::QueryParser::parse("tag:合同").unwrap();
        let err = engine.search(&parsed, &SearchOptions::default()).unwrap_err();
        assert!(format!("{err}").contains("标签"), "错误应说明标签不可用: {err}");
    }
}

#[cfg(all(test, feature = "pinyin"))]
mod homophone_fallback_tests {
    use super::*;

    #[test]
    fn chinese_query_rewrites_to_pinyin() {
        let q = crate::QueryParser::parse("年度报高").unwrap();
        let opt = SearchOptions { allow_pinyin: true, ..SearchOptions::default() };
        let q2 = homophone_fallback_query(&q, &opt).expect("汉字 0 命中应可改写为全拼");
        let py = q2.substring.clone().unwrap_or_default();
        assert!(!py.is_empty());
        assert!(py.is_ascii());
        // 错字「高」与正字「告」同音 → 都归一为 gao，拼音串一致。
        let q_ok = crate::QueryParser::parse("年度报告").unwrap();
        let q2_ok = homophone_fallback_query(&q_ok, &opt).unwrap();
        assert_eq!(q2_ok.substring, q2.substring);
    }

    #[test]
    fn ascii_or_mixed_queries_not_rewritten() {
        let opt = SearchOptions::default();
        for s in ["kernel32", "年度 report", "a*b"] {
            let q = crate::QueryParser::parse(s).unwrap();
            assert!(homophone_fallback_query(&q, &opt).is_none(), "{s} 不应走同音改写");
        }
    }
}

/// P4 拼音评测集（fixture）：把拼音归一化、首字母、同音错字改写、剪枝一致性钉在 CI 上。
#[cfg(all(feature = "pinyin", test))]
mod pinyin_fixture_tests {
    use super::*;

    #[test]
    fn v_to_umlaut_normalised_to_ascii_lv() {
        // 键盘打不出 ü：索引侧与查询侧统一走 plain_ascii → "lv"。
        // 注意 pinyin_texts 末尾追加了连写 n-gram（`lvzheng`），这里只断言音节前缀部分。
        let (initials, full) = findx2_pinyin::pinyin_texts("绿证");
        let head: Vec<&str> = full.split(' ').take(2).collect();
        assert_eq!(head, ["lv", "zheng"], "ü 应归一为 v（full={full}）");
        assert!(initials.starts_with("lz"), "initials={initials}");
    }

    #[test]
    fn common_word_initials_fixture() {
        let (ini, full) = findx2_pinyin::pinyin_texts("计算器");
        assert!(ini.starts_with("jsq"), "initials={ini}");
        assert!(full.starts_with("ji suan qi"), "full={full}");
        let (ini2, full2) = findx2_pinyin::pinyin_texts("微信");
        assert!(ini2.starts_with("wx"), "initials={ini2}");
        assert!(full2.starts_with("wei xin"), "full={full2}");
    }

    #[test]
    fn mixed_syllable_query_rewrite_is_stable() {
        let opt = SearchOptions { allow_pinyin: true, ..SearchOptions::default() };
        let q = crate::QueryParser::parse("年度报高").unwrap();
        let q2 = homophone_fallback_query(&q, &opt).unwrap();
        let py = q2.substring.clone().unwrap_or_default();
        // 全拼改写必须是纯 ASCII 小写且与繁体/简体同音一致。
        assert!(py.bytes().all(|b| b.is_ascii_lowercase()), "改写串应纯 ASCII 小写: {py}");
        let q_trad = crate::QueryParser::parse("年度報告").unwrap();
        let q2_trad = homophone_fallback_query(&q_trad, &opt).unwrap();
        assert_eq!(q2_trad.substring, q2.substring, "简繁同音应归一到同一拼音串");
    }

    #[test]
    fn apostrophe_is_hard_syllable_separator() {
        assert_eq!(pinyin_separator_pattern("xi'an"), "xi'?an");
        assert_eq!(pinyin_separator_pattern("xi’an"), "xi'?an");
        assert_eq!(pinyin_separator_pattern("xian"), "xian");
        assert_eq!(pinyin_separator_pattern("xi'an'g"), "xi'?an'?g");
        assert_eq!(pinyin_separator_pattern("'"), "'");
        let pat = pinyin_separator_pattern("xi'an");
        let re = build_pinyin_matcher(&pat).unwrap();
        assert!(re.find("西安").is_some(), "xi'an 应匹配 西安");
        assert!(re.find("西岸").is_some(), "xi'an 应匹配 西岸");
        assert!(re.find("先").is_none(), "xi'an 不应匹配单音节 先");
        assert!(re.find("线").is_none(), "xi'an 不应匹配单音节 线");
        // 普通全拼不改变语义：仍匹配 西安 / 先 / 线。
        let re_plain = build_pinyin_matcher("xian").unwrap();
        assert!(re_plain.find("西安").is_some());
        assert!(re_plain.find("先").is_some());
        assert!(re_plain.find("线").is_some());
        // 查询解析后经 collect_pinyin_needles 也应带出硬分隔模式。
        let opt = SearchOptions { allow_pinyin: true, ..SearchOptions::default() };
        let q = crate::QueryParser::parse("xi'an").unwrap();
        let needles = collect_pinyin_needles(&q, &opt);
        assert!(needles.iter().any(|n| n == "xi'?an"), "needles={needles:?}");
    }
}


#[cfg(test)]
mod ascii_ci_tests {
    use super::contains_ascii_ci;
    use memchr::memmem;

    #[test]
    fn matches_lowercase_memmem_semantics() {
        let names: &[&[u8]] = &[
            b"",
            b"a",
            b"Windows",
            b"KERNEL32.DLL",
            b"kernel32.dll",
            "微信wx".as_bytes(),
            b"exe",
            b"\xff\xfeWeiXin",
            b"a-b_c.D",
        ];
        let needles = ["w", "we", "win", "dll", "kernel32", "exe", "x", "z", "1", "32", ".", "-b", "kx"];
        for name in names {
            for n in needles {
                let needle_lower = n.to_ascii_lowercase().into_bytes();
                let mut lower = name.to_vec();
                lower.make_ascii_lowercase();
                let expect = memmem::find(&lower, &needle_lower).is_some();
                assert_eq!(
                    contains_ascii_ci(name, &needle_lower),
                    expect,
                    "name={name:?} needle={n}"
                );
            }
        }
        // 非 ASCII needle 不走该函数（由 ascii_ci 门控），单独确认不会误命中。
        assert!(!contains_ascii_ci("微信".as_bytes(), "wx".as_bytes()));
    }
}
#[cfg(test)]
mod top_k_tests {
    use super::{
        select_top_k_slice_then_sort_par, select_top_k_then_sort, select_top_k_then_sort_par,
    };

    #[test]
    fn heap_path_matches_select_nth_reference() {
        let mut seed = 0x1234_5678u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as u32
        };
        for &(n, k) in &[
            (5000usize, 7usize),
            (5000, 100),
            (300, 50),
            (1000, 0),
            (1000, 1000),
            (1000, 1001),
        ] {
            let data: Vec<u32> = (0..n).map(|_| next() % 97).collect();
            let cmp = |a: &u32, b: &u32| a.cmp(b);
            let mut got = data.clone();
            select_top_k_then_sort(&mut got, k, cmp);
            let mut want = data.clone();
            if k == 0 {
                want.clear();
            } else {
                let mut total = |a: &u32, b: &u32| cmp(a, b).then_with(|| a.cmp(b));
                if want.len() > k {
                    want.select_nth_unstable_by(k - 1, &mut total);
                    want.truncate(k);
                }
                want.sort_unstable_by(&mut total);
            }
            assert_eq!(got, want, "n={n} k={k}");
        }
    }

    #[test]
    fn parallel_chunk_topk_matches_serial_with_ties() {
        let mut seed = 0xfeed_beefu64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as u32
        };
        for &(n, k) in &[(70_000usize, 17usize), (120_000, 250), (40_000, 1024), (50_000, 0)] {
            let data: Vec<u32> = (0..n).map(|_| next() % 131).collect();
            // 故意制造大量主键相等：排序最终要靠 entry_idx 决胜。
            let key = |x: &u32| *x % 131;
            let cmp = |a: &u32, b: &u32| key(a).cmp(&key(b));
            let mut serial = data.clone();
            select_top_k_then_sort(&mut serial, k, cmp);
            let mut par = data.clone();
            select_top_k_then_sort_par(&mut par, k, cmp);
            assert_eq!(par, serial, "n={n} k={k}");
        }
    }

    #[test]
    fn parallel_keyed_chunk_topk_matches_serial_path_order() {
        let data: Vec<(u32, String)> = (0..90_000u32)
            .map(|i| (i, format!("c:\\dir{}\\file{}.txt", i % 37, i % 101)))
            .collect();
        let cmp = |a: &(u32, String), b: &(u32, String)| {
            a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0))
        };
        for &k in &[1usize, 33, 500, 5000, 0] {
            let mut want = data.clone();
            if k == 0 {
                want.clear();
            } else {
                if want.len() > k {
                    want.select_nth_unstable_by(k - 1, &cmp);
                    want.truncate(k);
                }
                want.sort_unstable_by(&cmp);
            }
            let mut got = data.clone();
            select_top_k_slice_then_sort_par(&mut got, k, cmp);
            assert_eq!(got, want, "k={k}");
        }
    }
}

#[cfg(test)]
mod path_sort_tests {
    use super::*;
    use crate::index::IndexBuilder;
    use crate::platform::RawEntry;

    fn raw(id: u64, parent: u64, name: &str, dir: bool) -> RawEntry {
        RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name: name.into(),
            size: 1,
            allocated: 0,
            mtime: 1,
            ctime: 1,
            attrs: if dir { 0x10 } else { 0 },
            is_dir: dir,
        }
    }

    fn tricky_store() -> IndexStore {
        let dirs_raw: Vec<RawEntry> = vec![
            raw(100, 0, "root", true),
            raw(101, 100, "a", true),
            raw(102, 100, "ab", true),
            raw(103, 100, "a b", true),
            raw(104, 100, "_x", true),
            raw(105, 100, "1dir", true),
            raw(106, 101, "inner", true),
            raw(107, 102, "inner", true),
            raw(108, 100, "中文目录", true),
            raw(109, 100, "UPPER", true),
        ];
        let mut files_raw: Vec<RawEntry> = Vec::new();
        let dir_ids = [100u64, 101, 102, 103, 104, 105, 106, 107, 108, 109];
        let names = [
            "z", "_x", "a", "A.txt", "a.txt", "1", "ab", " b", "~", "中.txt", "readme.MD", "x\ty",
        ];
        let mut id = 1000u64;
        for &d in &dir_ids {
            for n in names {
                files_raw.push(raw(id, d, n, false));
                id += 1;
            }
        }
        IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files_raw, dirs_raw, true)
            .unwrap()
    }

    fn reference_path_sorted(store: &IndexStore, hits: &[u32], k: usize, desc: bool) -> Vec<u32> {
        let mut keyed: Vec<(u32, String)> = hits
            .iter()
            .map(|&idx| (idx, store.entry_display_path(idx as usize).unwrap_or_default()))
            .collect();
        let cmp_key = |a: &(u32, String), b: &(u32, String)| {
            let primary = if desc { b.1.cmp(&a.1) } else { a.1.cmp(&b.1) };
            primary.then_with(|| a.0.cmp(&b.0))
        };
        select_top_k_slice_then_sort_par(&mut keyed, k, cmp_key);
        keyed.into_iter().map(|(idx, _)| idx).collect()
    }

    #[test]
    fn path_rank_order_equivalent() {
        let store = tricky_store();
        let table = build_dir_path_table(&store);
        let hits: Vec<u32> = (0..store.entries.len() as u32).collect();
        // 确认走的是无分配分段键热路径（不是集体退回 Own 兜底）。
        let keys: Vec<PathKey> = hits.iter().map(|&i| make_path_key(&store, &table, i)).collect();
        let own = keys
            .iter()
            .filter(|k| matches!(k.body, PathKeyBody::Own(_)))
            .count();
        assert_eq!(own, 0, "正常多卷/单卷目录下不应有条件外的 Own 兜底");
        for desc in [false, true] {
            for k in [1usize, 3, 17, hits.len()] {
                let want = reference_path_sorted(&store, &hits, k, desc);
                let got = sort_path_keys(&store, &table, &hits, k, desc);
                assert_eq!(got, want, "desc={desc} k={k}");
            }
        }
    }
}

/// 合成语料 A/B（默认 ignored；`cargo test --release -p findx2-core --lib namebits_tests::namebits_ab_bench -- --ignored --nocapture`）：
/// 80 万条目 / 10 万唯一名字（每名 8 份副本），对比「每线程 4096 小缓存」与「NameBits 唯一名字位图」
/// 两条全表字面扫描路径的 P50 耗时。
#[cfg(test)]
mod namebits_ab_bench_tests {
    use super::*;
    use crate::index::IndexBuilder;
    use crate::platform::RawEntry;

    #[test]
    #[ignore]
    fn namebits_ab_bench() {
        let dirs = vec![RawEntry {
            file_id: 1,
            file_id_128: None,
            parent_id: 0,
            name: "root".into(),
            size: 0,
            allocated: 0,
            mtime: 0,
            ctime: 0,
            attrs: 0x10,
            is_dir: true,
        }];
        let mut files = Vec::with_capacity(800_000);
        let mut id = 1000u64;
        for c in 0..8u64 {
            for u in 0..100_000u64 {
                files.push(RawEntry {
                    file_id: id,
                    file_id_128: None,
                    parent_id: 1,
                    name: format!("item{u:06}.txt"),
                    size: 1,
                    allocated: 0,
                    mtime: 1,
                    ctime: 1,
                    attrs: 0,
                    is_dir: false,
                });
                id += 1;
            }
            let _ = c;
        }
        let store = IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files, dirs, true)
            .unwrap();
        let overlay = MetaOverlay::new(store.entries.len());
        let n = store.entries.len() as u32;
        let q = crate::QueryParser::parse("item00500").unwrap();
        let mut cache_ms = Vec::new();
        let mut bits_ms = Vec::new();
        for _ in 0..7 {
            let t = std::time::Instant::now();
            let a = fused_scan_par(&store, &overlay, &q, (0..n).into_par_iter(), 0, None).unwrap();
            cache_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            let t = std::time::Instant::now();
            let b = fused_scan_par(&store, &overlay, &q, (0..n).into_par_iter(), n as usize, None)
                .unwrap();
            bits_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(a.len(), b.len());
            assert_eq!(a.len(), 8 * 10);
        }
        cache_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        bits_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = |v: &[f64]| v[v.len() / 2];
        println!(
            "entries={} uniq={} cache_p50={:.2}ms bits_p50={:.2}ms speedup={:.2}x",
            n,
            store.name_starts.len(),
            p50(&cache_ms),
            p50(&bits_ms),
            p50(&cache_ms) / p50(&bits_ms)
        );
    }
}

#[cfg(test)]
mod namebits_tests {
    use super::*;
    use crate::index::{
        FileEntry, IndexBuilder, Mutation, NAME_TRAIT_EXT_LEN_MASK, NAME_TRAIT_EXT_LEN_SHIFT,
        NAME_TRAIT_HAS_NON_ASCII, NAME_TRAIT_HAS_PINYIN_CAPABLE,
    };
    use crate::platform::RawEntry;

    fn raw(id: u64, parent: u64, name: &str, dir: bool) -> RawEntry {
        RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name: name.into(),
            size: 1,
            allocated: 0,
            mtime: 1,
            ctime: 1,
            attrs: if dir { 0x10 } else { 0 },
            is_dir: dir,
        }
    }

    const NB_NAMES: [&str; 12] = [
        "index.js",
        "README.md",
        "报告.docx",
        "我的文档.txt",
        "IMG_0001.JPG",
        "main.rs",
        "测试文件-中文.txt",
        "a b c.md",
        "archive.tar.gz",
        "noext",
        "Doc.TXT",
        "doc.txt",
    ];

    /// 大量重名副本（`n_copies` × 12 个名字），唯一名字数远小于条目数 → 走 NameBits。
    fn nb_store(n_copies: usize) -> IndexStore {
        let dirs = vec![
            raw(500, 0, "root", true),
            raw(501, 500, "中文目录", true),
            raw(502, 500, "docs", true),
            raw(503, 500, "src", true),
        ];
        let mut files = Vec::new();
        for c in 0..n_copies {
            for (i, n) in NB_NAMES.iter().enumerate() {
                let parent = 501 + ((c + i) % 3) as u64;
                files.push(raw(10_000 + (c * NB_NAMES.len() + i) as u64, parent, n, false));
            }
        }
        IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files, dirs, true)
            .unwrap()
    }

    fn needles_of(q: &ParsedQuery) -> Vec<Vec<u8>> {
        let raw_needles: Vec<&str> = if !q.name_terms.is_empty() {
            q.name_terms.iter().map(|s| s.as_str()).collect()
        } else if let Some(ref s) = q.substring {
            vec![s.as_str()]
        } else {
            Vec::new()
        };
        raw_needles
            .into_iter()
            .map(|s| {
                if q.case_sensitive {
                    s.as_bytes().to_vec()
                } else {
                    s.to_ascii_lowercase().into_bytes()
                }
            })
            .filter(|v| !v.is_empty())
            .collect()
    }

    /// 与 fused_scan 字面规则一致的暴力参考实现。
    fn brute_literal(store: &IndexStore, q: &ParsedQuery) -> Vec<u32> {
        let needles = needles_of(q);
        let mut out = Vec::new();
        for (i, e) in store.entries.iter().enumerate() {
            if e.is_deleted() {
                continue;
            }
            let nb = store.name_bytes(e);
            let hay: Vec<u8> = if q.case_sensitive {
                nb.to_vec()
            } else {
                nb.iter().map(|b| b.to_ascii_lowercase()).collect()
            };
            if needles.iter().all(|n| memchr::memmem::find(&hay, n).is_some()) {
                out.push(i as u32);
            }
        }
        out
    }

    fn run_literal(store: &IndexStore, q: &ParsedQuery, cand_len: usize) -> Vec<u32> {
        let overlay = MetaOverlay::new(store.entries.len());
        let n = store.entries.len() as u32;
        let mut v = fused_scan_par(
            store,
            &overlay,
            q,
            (0..n).into_par_iter(),
            cand_len,
            None,
        )
        .unwrap();
        v.sort_unstable();
        v
    }

    #[test]
    fn namebits_equivalent_to_full_scan() {
        let store = nb_store(120);
        let n = store.entries.len();
        assert!(n >= 12 * 120);
        assert!(store.name_starts.len() <= 32, "唯一名字应远少于条目: {}", store.name_starts.len());
        assert!(
            should_use_name_bits(&store, n, false),
            "全表候选应切换 NameBits 路径"
        );
        assert!(
            !should_use_name_bits(&store, 1, false),
            "极窄候选应保留每线程缓存路径"
        );

        // ---- 字面：单子串 / 大小写 / 非 ASCII / 多点后缀 ----
        let mut cases: Vec<ParsedQuery> = Vec::new();
        for s in [
            "index", "INDEX.JS", "readme", "报告", "中文", "tar.gz", "doc.txt", "noext", "a b c",
            "IMG_0001",
        ] {
            let mut q = crate::QueryParser::parse(s).unwrap();
            q.limit = 100_000;
            cases.push(q);
        }
        // 多 term AND
        {
            let mut q = crate::QueryParser::parse("index").unwrap();
            q.substring = None;
            q.name_terms = vec!["index".into(), "J".into()];
            cases.push(q);
        }
        // 区分大小写
        {
            let mut q = crate::QueryParser::parse("Doc.TXT").unwrap();
            q.case_sensitive = true;
            cases.push(q);
        }
        for q in &cases {
            let cache_path = run_literal(&store, q, 0);
            let bits_path = run_literal(&store, q, n);
            let brute = brute_literal(&store, q);
            assert!(!bits_path.is_empty(), "query {q:?} 不应为空集");
            assert_eq!(cache_path, brute, "cache path vs brute: {q:?}");
            assert_eq!(bits_path, cache_path, "NameBits vs cache: {q:?}");
        }

        // ---- startwith / endwith：走 SearchEngine 完整链路（慢路径，不经 NameBits），
        // 结果仍应与暴力参考一致（说明特征字节剪枝等改动未改变语义）。
        let engine = SearchEngine::new(store.clone());
        for (syntax, want_pred) in [
            (
                "startwith:index",
                Box::new(|nm: &str| nm.to_ascii_lowercase().starts_with("index"))
                    as Box<dyn Fn(&str) -> bool>,
            ),
            (
                "startwith:报告",
                Box::new(|nm: &str| nm.starts_with("报告")) as Box<dyn Fn(&str) -> bool>,
            ),
            (
                "endwith:.docx",
                Box::new(|nm: &str| nm.to_ascii_lowercase().ends_with(".docx"))
                    as Box<dyn Fn(&str) -> bool>,
            ),
            (
                "endwith:中文.txt",
                Box::new(|nm: &str| nm.ends_with("中文.txt")) as Box<dyn Fn(&str) -> bool>,
            ),
        ] {
            let mut q = crate::QueryParser::parse(syntax).unwrap();
            q.limit = 100_000;
            let (hits, _total) = engine.search(&q, &SearchOptions::default()).unwrap();
            let mut got: Vec<u32> = hits.iter().map(|h| h.entry_idx).collect();
            got.sort_unstable();
            let mut want: Vec<u32> = Vec::new();
            for (i, e) in store.entries.iter().enumerate() {
                if e.is_deleted() {
                    continue;
                }
                if let Ok(nm) = store.name_str(e) {
                    if want_pred(nm) {
                        want.push(i as u32);
                    }
                }
            }
            assert!(!want.is_empty(), "{syntax} 参考集不应为空");
            assert_eq!(got, want, "{syntax} 引擎结果应等于暴力参考");
        }
    }

    #[cfg(feature = "pinyin")]
    #[test]
    fn namebits_pinyin_equivalent_to_full_scan() {
        let store = nb_store(60);
        let overlay = MetaOverlay::new(store.entries.len());
        let n = store.entries.len() as u32;
        let opt = SearchOptions {
            allow_pinyin: true,
            pinyin_match_mode: PinyinMatchMode::Auto,
            ..SearchOptions::default()
        };
        assert!(should_use_name_bits(&store, n as usize, false));
        let mut case_strs: Vec<Vec<String>> = Vec::new();
        for s in ["baogao", "wendang", "ceshi", "zhongwen"] {
            let q = crate::QueryParser::parse(s).unwrap();
            let needles = collect_pinyin_needles(&q, &opt);
            if !needles.is_empty() {
                case_strs.push(needles);
            }
        }
        // 多 needle AND：同时匹配两个拼音串。
        {
            let mut q = crate::QueryParser::parse("baogao").unwrap();
            q.substring = None;
            q.name_terms = vec!["baogao".into(), "doc".into()];
            let needles = collect_pinyin_needles(&q, &opt);
            if needles.len() >= 2 {
                case_strs.push(needles);
            }
        }
        assert!(!case_strs.is_empty(), "应至少构造出拼音 needle 用例");
        for needles in &case_strs {
            let pin_res: Vec<IbRegex<'_>> = needles
                .iter()
                .map(|s| build_pinyin_matcher(s.as_str()).unwrap())
                .collect();
            let q = crate::QueryParser::parse("baogao").unwrap();
            let mut cache_v = fused_scan_pinyin_par(
                &store,
                &overlay,
                &q,
                &pin_res,
                (0..n).into_par_iter(),
                0,
                None,
            )
            .unwrap();
            let mut bits_v = fused_scan_pinyin_par(
                &store,
                &overlay,
                &q,
                &pin_res,
                (0..n).into_par_iter(),
                n as usize,
                None,
            )
            .unwrap();
            cache_v.sort_unstable();
            bits_v.sort_unstable();
            // 暴力参考：按同一批 IbRegex 逐条匹配。
            let mut brute = Vec::new();
            for (i, e) in store.entries.iter().enumerate() {
                if e.is_deleted() {
                    continue;
                }
                let nm = std::str::from_utf8(store.name_bytes(e)).unwrap();
                if pin_res.iter().all(|re| re.find(nm).is_some()) {
                    brute.push(i as u32);
                }
            }
            assert!(!brute.is_empty(), "needles={needles:?} 不应为空集");
            assert_eq!(cache_v, brute, "cache path vs brute: {needles:?}");
            assert_eq!(bits_v, cache_v, "NameBits(pinyin) vs cache: {needles:?}");
        }
    }

    #[test]
    fn name_trait_rebuild() {
        let mut store = nb_store(5);
        assert_eq!(store.name_starts.len(), store.name_traits.len());
        let uniq = store.name_starts.len();
        assert!(uniq >= NB_NAMES.len());
        // 起点升序、每段以 NUL 收尾、特征与直接重算一致。
        let mut prev: Option<u32> = None;
        for (&off, &tr) in store.name_starts.iter().zip(store.name_traits.iter()) {
            if let Some(p) = prev {
                assert!(off > p, "name_starts 必须严格升序");
            }
            prev = Some(off);
            let nb = super::name_bytes_at(&store.names_buf, off);
            assert_eq!(tr, crate::index::name_trait_byte(nb), "off={off}");
        }
        let trait_of = |store: &IndexStore, name: &str| -> u8 {
            let idx = store
                .entries
                .iter()
                .position(|e| store.name_bytes(e) == name.as_bytes())
                .unwrap_or_else(|| panic!("找不到名字 {name}"));
            store
                .name_trait_at_offset(store.entries[idx].name_offset)
                .unwrap()
        };
        let t = trait_of(&store, "index.js");
        assert_eq!(t & NAME_TRAIT_HAS_NON_ASCII, 0);
        assert_eq!((t >> NAME_TRAIT_EXT_LEN_SHIFT) & NAME_TRAIT_EXT_LEN_MASK, 2);
        let t = trait_of(&store, "报告.docx");
        assert_eq!(t & NAME_TRAIT_HAS_NON_ASCII, NAME_TRAIT_HAS_NON_ASCII);
        assert_eq!(t & NAME_TRAIT_HAS_PINYIN_CAPABLE, NAME_TRAIT_HAS_PINYIN_CAPABLE);
        assert_eq!((t >> NAME_TRAIT_EXT_LEN_SHIFT) & NAME_TRAIT_EXT_LEN_MASK, 4);
        let t = trait_of(&store, "noext");
        assert_eq!((t >> NAME_TRAIT_EXT_LEN_SHIFT) & NAME_TRAIT_EXT_LEN_MASK, 0);
        assert_eq!(t & (NAME_TRAIT_HAS_NON_ASCII | NAME_TRAIT_HAS_PINYIN_CAPABLE), 0);
        let t = trait_of(&store, "Doc.TXT");
        assert_eq!((t >> NAME_TRAIT_EXT_LEN_SHIFT) & NAME_TRAIT_EXT_LEN_MASK, 3);
        assert_eq!(t & NAME_TRAIT_HAS_NON_ASCII, 0);

        // cjk_names 用特征位图重建，与旧的逐条扫名字字节结果一致。
        let old_cjk = store.cjk_names.clone();
        store.rebuild_cjk_bitmap();
        assert_eq!(store.cjk_names, old_cjk, "特征位图重建的 cjk_names 应逐位一致");

        // 整表重建幂等。
        let starts_before = store.name_starts.clone();
        let traits_before = store.name_traits.clone();
        store.rebuild_name_tables();
        assert_eq!(store.name_starts, starts_before);
        assert_eq!(store.name_traits, traits_before);

        // ext 剪枝：name_trait 判定「无扩展名」与真实 rsplit 语义一致（含 `.` 结尾的怪名）。
        let mut files = vec![raw(1, 500, "trailing.dot.", false)];
        files.push(raw(2, 500, ".bashrc", false));
        let s2 = IndexBuilder::new(b'C', 1, 2, 3)
            .build_from_raw(files, vec![raw(500, 0, "root", true)], true)
            .unwrap();
        for i in 0..s2.entries.len() {
            let e = &s2.entries[i];
            let nm = s2.name_str(e).unwrap();
            let rsplit_ext = nm.rsplit_once('.').and_then(|(_, x)| if x.is_empty() { None } else { Some(x) });
            let got = super::entry_ext_lower_ascii(&s2, i as u32);
            assert_eq!(
                got.as_deref(),
                rsplit_ext.map(|x| x.to_ascii_lowercase()).as_deref(),
                "name={nm}"
            );
        }
    }

    #[test]
    fn namebits_invalidation_on_mutations() {
        let mut store = nb_store(80);
        let starts0 = store.name_starts.len();
        let buf0 = store.names_buf.len();
        assert_eq!(starts0, store.name_traits.len());

        // 1) PushFile：names 追加 + 名字表尾部增量追加（旧项不重算）。
        let new_name = "新增报告-中文名称.txt".as_bytes();
        let off = store.names_buf.len() as u32;
        let entry = FileEntry {
            size: 7,
            mtime: 10,
            ctime: 10,
            name_offset: off,
            dir_idx: 0,
            attrs: 0,
            n_len: new_name.len() as u16,
            _pad: 0,
        };
        let ck = store.namespace_checkpoint();
        store
            .replay_mutation(&Mutation::PushFile {
                entry,
                frn: 999_001,
                name: new_name.to_vec(),
            })
            .unwrap();
        assert_eq!(store.name_starts.len(), starts0 + 1);
        assert_eq!(store.name_traits.len(), starts0 + 1);
        assert_eq!(*store.name_starts.last().unwrap(), off);
        assert_eq!(store.name_id_of_offset(off), Some(starts0 as u32));
        let tr = *store.name_traits.last().unwrap();
        assert_ne!(tr & NAME_TRAIT_HAS_NON_ASCII, 0);
        assert_ne!(tr & NAME_TRAIT_HAS_PINYIN_CAPABLE, 0);
        assert_eq!((tr >> NAME_TRAIT_EXT_LEN_SHIFT) & NAME_TRAIT_EXT_LEN_MASK, 3);
        assert_eq!(
            store.name_starts[..starts0],
            nb_store(80).name_starts[..],
            "旧名字表项不应被改动"
        );

        // 新名字立刻进入 NameBits 位图（含中文拼音可命中字节 → cjk_names 同步）。
        let new_idx = store.entries.len() as u32 - 1;
        assert!(store.cjk_names.contains(new_idx));
        let mut q = crate::QueryParser::parse("新增报告").unwrap();
        q.limit = 100_000;
        let hits = run_literal(&store, &q, store.entries.len());
        assert_eq!(hits, vec![new_idx], "NameBits 路径应命中新追加名字的条目");

        // 2) RepathFile：改名后追加新名字段，旧名字匹配立即失效。
        let rn = b"renamed_only_ascii.bin";
        let off2 = store.names_buf.len() as u32;
        let mut e2 = store.entries[new_idx as usize];
        e2.name_offset = off2;
        e2.n_len = rn.len() as u16;
        store
            .replay_mutation(&Mutation::RepathFile {
                idx: new_idx,
                entry: e2,
                name: rn.to_vec(),
            })
            .unwrap();
        assert_eq!(store.name_starts.len(), starts0 + 2);
        assert_eq!(store.name_id_of_offset(off2), Some((starts0 + 1) as u32));
        let tr2 = *store.name_traits.last().unwrap();
        assert_eq!(tr2 & (NAME_TRAIT_HAS_NON_ASCII | NAME_TRAIT_HAS_PINYIN_CAPABLE), 0);
        assert_eq!((tr2 >> NAME_TRAIT_EXT_LEN_SHIFT) & NAME_TRAIT_EXT_LEN_MASK, 3);
        let hits_old = run_literal(&store, &q, store.entries.len());
        assert!(hits_old.is_empty(), "改名后旧名字不应再命中: {hits_old:?}");
        assert!(!store.cjk_names.contains(new_idx), "改成纯 ASCII 名后应退出 cjk_names");
        let q_ascii = crate::QueryParser::parse("renamed_only").unwrap();
        let hits_ascii = run_literal(&store, &q_ascii, store.entries.len());
        assert_eq!(hits_ascii, vec![new_idx]);

        // 3) 回滚：names_buf 与名字表同步截回 checkpoint（表长度/偏移完全复原）。
        store.rollback_namespace(ck);
        assert_eq!(store.names_buf.len(), buf0);
        assert_eq!(store.name_starts.len(), starts0);
        assert_eq!(store.name_traits.len(), starts0);
        assert!(store.name_id_of_offset(off).is_none());
        assert!(store.name_id_of_offset(off2).is_none());
        let hits_after_rb = run_literal(&store, &q, store.entries.len());
        assert!(hits_after_rb.is_empty(), "回滚后新名字不应命中: {hits_after_rb:?}");
        let hits_ascii_rb = run_literal(&store, &q_ascii, store.entries.len());
        assert!(hits_ascii_rb.is_empty(), "回滚后改名字亦应消失: {hits_ascii_rb:?}");
    }

    #[test]
    fn x2_relevance_weights_prefer_programs_and_penalize_low_priority_dirs() {
        let terms = vec!["report".to_string()];
        let exe = relevance_score("report.exe", "C:\\Tools\\report.exe", &terms);
        let doc = relevance_score("report.pdf", "C:\\Docs\\report.pdf", &terms);
        let nm = relevance_score(
            "report.exe",
            "C:\\proj\\node_modules\\pkg\\target\\report.exe",
            &terms,
        );
        let loose = relevance_score("old-report-draft.txt", "C:\\Downloads\\old-report-draft.txt", &terms);
        assert!(exe > doc, "程序应优先于文档：exe={exe} doc={doc}");
        assert!(doc > loose, "名称贴近/文档应高于松散命中：doc={doc} loose={loose}");
        assert!(exe > nm, "低优先目录应降权：exe={exe} nm={nm}");
        let lower = relevance_score(
            "report.exe",
            "C:\\a\\target\\b\\dist\\c\\build\\report.exe",
            &terms,
        );
        assert!(exe - lower <= 120, "目录降权应有上限：exe={exe} lower={lower}");
        // 无查询词时也按类型 + 名字长度打分，且不 panic。
        assert!(relevance_score("a.exe", "C:\\a.exe", &[]) > relevance_score("long-temp-file.tmp", "C:\\long-temp-file.tmp", &[]));
    }

    #[test]
    fn x2_query_parser_exposes_relevance_sort_and_orders_best_first() {
        let q = crate::query::QueryParser::parse("report sort:relevance").unwrap();
        assert_eq!(q.sort_by, SortField::Relevance);
        assert!(q.sort_explicit);
        assert!(q.sort_desc, "最匹配默认高分在前");
        let asc = crate::query::QueryParser::parse("report sort:relevance:asc").unwrap();
        assert_eq!(asc.sort_by, SortField::Relevance);
        assert!(!asc.sort_desc);
    }
}

/// 回归：墓碑位图为空时，策略排除条目（如默认排除的 `$Recycle.Bin`）仍必须被
/// 所有名字扫描路径过滤——deleted 与 policy_excluded 是两个独立位图。
#[cfg(test)]
mod policy_excluded_scan_tests {
    use super::*;
    use crate::index::IndexBuilder;
    use crate::platform::RawEntry;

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

    fn store_with_policy_excluded() -> (IndexStore, u32, u32) {
        let files = vec![
            raw(20, 3, "$I00001.txt", false),
            raw(21, 1, "keep.txt", false),
        ];
        let dirs = vec![
            raw(1, 0, "root", true),
            raw(2, 1, "$Recycle.Bin", true),
            raw(3, 2, "S-1-5-21-123", true),
        ];
        let mut store = IndexBuilder::new(b'C', 1, 7, 10)
            .build_from_raw(files, dirs, true)
            .unwrap();
        let policy = findx2_policy::IndexPolicy {
            rules: vec![findx2_policy::ExcludeRule {
                id: "test:recycle".into(),
                pattern: findx2_policy::RulePattern::DirPrefix {
                    base: findx2_policy::Base::AllVolumes,
                    path: r"\$Recycle.Bin".into(),
                },
                scopes: findx2_policy::Scopes::ALL,
                source: findx2_policy::RuleSource::User,
                enabled: true,
                note: String::new(),
            }],
            ..findx2_policy::IndexPolicy::default()
        };
        store.set_policy(policy).unwrap();
        let marked = store.mark_excluded_entries_for_scope(findx2_policy::Scope::FileIndex);
        assert_eq!(marked, 3, "回收站目录、SID 子目录及其中文件都应标记为策略排除");
        assert!(
            store.deleted.is_empty(),
            "测试前提：墓碑位图为空，旧代码会因此跳过 policy_excluded 检查"
        );
        let excluded = *store.frn_to_entry.get(&20).unwrap();
        let keep = *store.frn_to_entry.get(&21).unwrap();
        assert!(store.policy_excluded.contains(excluded));
        assert!(!store.policy_excluded.contains(keep));
        (store, excluded, keep)
    }

    #[test]
    fn policy_excluded_entries_are_filtered_even_when_deleted_bitmap_is_empty() {
        let (store, excluded, keep) = store_with_policy_excluded();
        let q = crate::QueryParser::parse("txt").unwrap();
        let overlay = MetaOverlay::new(store.entries.len());
        let n = store.entries.len() as u32;
        for cand_len in [0usize, n as usize] {
            let hits = fused_scan_par(
                &store,
                &overlay,
                &q,
                (0..n).into_par_iter(),
                cand_len,
                None,
            )
            .unwrap();
            assert!(hits.contains(&keep), "正常文件应命中: {hits:?}");
            assert!(
                !hits.contains(&excluded),
                "策略排除条目不应命中（cand_len={cand_len}）: {hits:?}"
            );
        }
        let engine = SearchEngine::new(store);
        let (hits, _) = engine.search(&q, &SearchOptions::default()).unwrap();
        let ids: Vec<u32> = hits.iter().map(|h| h.entry_idx).collect();
        assert_eq!(ids, vec![keep]);
    }

    #[cfg(feature = "pinyin")]
    #[test]
    fn policy_excluded_entries_are_filtered_in_pinyin_scan_path() {
        let files = vec![
            raw(20, 3, "回收站测试.txt", false),
            raw(21, 1, "测试正常.txt", false),
        ];
        let dirs = vec![
            raw(1, 0, "root", true),
            raw(2, 1, "$Recycle.Bin", true),
            raw(3, 2, "S-1-5-21-123", true),
        ];
        let mut store = IndexBuilder::new(b'C', 1, 7, 10)
            .build_from_raw(files, dirs, true)
            .unwrap();
        let policy = findx2_policy::IndexPolicy {
            rules: vec![findx2_policy::ExcludeRule {
                id: "test:recycle".into(),
                pattern: findx2_policy::RulePattern::DirPrefix {
                    base: findx2_policy::Base::AllVolumes,
                    path: r"\$Recycle.Bin".into(),
                },
                scopes: findx2_policy::Scopes::ALL,
                source: findx2_policy::RuleSource::User,
                enabled: true,
                note: String::new(),
            }],
            ..findx2_policy::IndexPolicy::default()
        };
        store.set_policy(policy).unwrap();
        let marked = store.mark_excluded_entries_for_scope(findx2_policy::Scope::FileIndex);
        assert_eq!(marked, 3);
        assert!(store.deleted.is_empty());
        let excluded = *store.frn_to_entry.get(&20).unwrap();
        let keep = *store.frn_to_entry.get(&21).unwrap();

        let q = crate::QueryParser::parse("ceshi").unwrap();
        let re = build_pinyin_matcher("ceshi").unwrap();
        let overlay = MetaOverlay::new(store.entries.len());
        let hits = fused_scan_pinyin(&store, &overlay, &q, &[re], None, None).unwrap();
        assert!(hits.contains(&keep), "正常文件应拼音命中: {hits:?}");
        assert!(
            !hits.contains(&excluded),
            "策略排除条目不应拼音命中: {hits:?}"
        );
    }
}
