//! service 常驻内容索引：打开 + 增量跟随 + 在线构建 + 查询装配。
//!
//! - `init(index_bin, engine)`：`<index>.content/` 存在则 mmap 打开并起后台增量线程；
//!   不存在则保持 `Missing`（`content:` 查询自动回退逐文件慢路径，行为正确只是慢）。
//!   打开时校验指纹边车（schema/文件名索引规模与卷集合），对不上 → `Stale`。
//! - `notify_applied(volume, events)`：watch 热路径调。`Ready` 时只做事件→job 的轻量提取
//!   （不碰 store 读锁、不读文件），job 经无界 channel 扔给后台线程（只排队不丢批：
//!   实测大爆发期有界 256 槽会丢上千批增量，被丢文件全文索引长期缺失）；
//!   `Building` 时暂存 stash（构建完应用，增量不丢）；其他状态直接丢弃。
//! - `start_build(rebuild)`：后台线程分片构建（`plan_range` 短持锁 + `build_from_plan`
//!   无锁执行），`tmp` 目录构建 → 原子 promote → 切增量跟随；可 `cancel_build()`。
//! - `content_opt()`：`search_ipc` / Everything `do_search` 共用，装入
//!   `SearchOptions.content`，使 `content:` 走 tantivy 快路径（仅 `Ready` 时挂载）。
//! - `status_snapshot()`：`Status` 轮询用（2s 一次，零新通道）。
//! - `snippets_for(...)`：搜索装配用，按页内 `entry_idx` 取前 N 个 snippet。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use findx2_content::SCHEMA_VERSION;
use findx2_core::{volume_key_for, ChangeEvent, SearchEngine};

/// 构建分片大小：每片持读锁只做纯内存规划，解锁后再抽取入库。
///
/// 这个值原本是 10_000，理由是「锁只持几十毫秒」。实机测出来真正的账不在这里：
/// 一片的固定成本是 **commit 约 5.5s + 段合并收尾约 1.0s**（13.5M 条目 × 10k
/// = 1350 片 → 光固定开销就要 2 个多小时），而一片里真正抽取的往往只有几十篇。
/// 所以片越大越省，上限只受两件事约束：
/// - 持锁时间 ≈ 条目数 × 1.4µs（实测 `plan_range_from_store` 1.4µs/条）：
///   10 万条 ≈ 140ms，构建期间偶发一次可接受；50 万条 ≈ 0.7s 就影响搜索手感了。
/// - 崩溃重做上限 = 一片（含抽取），10 万条对应的抽取量是分钟级。
/// 可用 `FINDX_PLAN_CHUNK` 覆盖，方便不重编译做 A/B。
fn plan_chunk() -> usize {
    static CHUNK: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CHUNK.get_or_init(|| {
        std::env::var("FINDX_PLAN_CHUNK")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v >= 1_000)
            .unwrap_or(100_000)
    })
}
/// 追加/resync 构建后能否直接沿用现有拼音辅库、跳过全量重建。
///
/// 只有同时满足以下条件才跳过（任一不满足都保守地全量重建一次）：
/// - 不是全量 tmp 发布（`use_tmp=false`，主库是原地补丁）；
/// - 主库本轮一篇没改：`extracted=0`（新入库/变化文档）且 `purged=0`（删除对账）；
/// - 现有拼音辅库两侧都存在且非空（避免把之前重建失败的空辅库当作可用保留）。
fn should_skip_aux_rebuild(
    use_tmp: bool,
    extracted: u64,
    purged: u64,
    aux_ini_docs: u64,
    aux_full_docs: u64,
) -> bool {
    !use_tmp && extracted == 0 && purged == 0 && aux_ini_docs > 0 && aux_full_docs > 0
}

/// 构建期间暂存增量上限，超了计数丢弃（构建完是全量快照，丢的只是重复 upsert）。
const STASH_CAP: usize = 100_000;
/// snippet 每页填充上限（tantivy 按 doc 生成，有界成本）。
/// 首屏 6 条足够看出「命中在哪」，再多就是拿 format 时间换满屏摘要
/// （`content:zhangsan` 10 条摘要实测吃掉 325ms）。
pub(crate) const SNIPPET_PER_PAGE: usize = 6;
/// 全窗口摘要上限（AnyTXT 式编号命中列表；单文档一次回读，多窗渲染）。
pub(crate) const SNIPPET_ALL_CAP: usize = 50;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StateKind {
    Missing,
    Building,
    Ready,
    Stale,
    Failed,
    /// P3 预留：service 应用 GUI 的 follow 开关后启用（当前增量常开）。
    #[allow(dead_code)]
    Disabled,
}

impl StateKind {
    fn as_str(self) -> &'static str {
        use findx2_ipc::content_state as cs;
        match self {
            StateKind::Missing => cs::MISSING,
            StateKind::Building => cs::BUILDING,
            StateKind::Ready => cs::READY,
            StateKind::Stale => cs::STALE,
            StateKind::Failed => cs::FAILED,
            StateKind::Disabled => cs::DISABLED,
        }
    }
}

#[derive(Clone, Copy)]
enum JobKind {
    Upsert,
    Delete,
    /// W6：CLOSE 唤醒（不重新抽取；把 worker 从 1 s recv 超时里叫醒并按 settle 时间提交）。
    Commit,
}

struct Job {
    volume: u8,
    frn: u64,
    kind: JobKind,
}

/// W6 脏文档集合：USN 事件（Create/Data/Rename/Delete）进入，CLOSE 标记写完成，
/// worker 成功 commit 后按最后事件时间清除；搜索路径据此直读当前文件做验证 / 补召回。
#[derive(Clone, Copy, Debug)]
struct DirtyDoc {
    last_event_ms: u64,
    close_ms: Option<u64>,
    /// 还有未完成的活（在增量队列里，或抽取失败待重试）。`false` 表示索引已跟上，
    /// 下一次 commit 就可以把它清掉——纯 CLOSE 唤醒、以及已处理完的条目靠这个收敛。
    pending: bool,
    /// 连续抽取/写入失败次数，超过 `DIRTY_MAX_FAILS` 就放弃脏标记。
    fails: u8,
}

/// 脏集合容量上限（防极端风暴常驻无限增长；超限丢最旧事件，索引最终仍由正常 worker 收敛）。
const DIRTY_CAP: usize = 8192;
/// CLOSE 后等待写句柄完全落稳再 commit（1–2 s settle 口径内）。
const CLOSE_SETTLE_MS: u64 = 1200;
/// 同一 FRN 连续抽取失败多少次后放弃脏标记。
///
/// 抽取失败的典型原因是文件正被独占写入（另存中）、加密/损坏。不设上限的话，
/// 这些 FRN 会永久留在脏集里：每次查询都要为它们付解析 + 随机 IO，脏集只增不减
///（生产实测长期积压 700–1000 条）。放弃标记后，文件下次变更会重新入队。
const DIRTY_MAX_FAILS: u8 = 4;
/// 单次搜索最多直读的脏文档数 / 总时间预算 / 单文件大小上限（避免慢盘长尾拖死搜索）。
///
/// 预算是"硬"的：每个脏文件都要现场抽取正文（一份几 MB 的 docx 就要十几毫秒），
/// 单个文件的抽取不受预算打断，所以文件数要压得很低——查得慢在这里是必然的，
/// 宁可少验证几个，也不能让一次搜索被两三个大文档拖到几十毫秒。
const DIRTY_DIRECT_MAX_FILES: usize = 3;
const DIRTY_DIRECT_BUDGET_MS: u64 = 6;
/// 脏直读的单文件上限：只验证"小文本"（笔记/源码/小 docx）。一份 4.8MB 的日志
/// 单次抽取就要 30ms，一次搜索被它拖死——这类文件交给后台增量（保存后 1–2 s 入库）。
const DIRTY_DIRECT_MAX_BYTES: u64 = 1 * 1024 * 1024;

/// 增量每批 commit 都会落一个新段。段数超过这个阈值就后台做一次分层合并，
/// 否则一天编辑下来段数会从十几涨到几百（实测 15 → 437），冷启动触页与
/// mmap 数量随之恶化。合并本身是分层 + 单轮限额的，不会一次吃掉整库。
const CONTENT_MERGE_TRIGGER_SEGMENTS: usize = 48;
static CONTENT_MERGE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// 旧文本格式（整篇一条 zstd）迁移到 v2（64KB 分块 + 块级布隆）。
///
/// **不要在生产启动路径调用**：它走 `merge_segments`，需要把整段 postings 重建进内存，
/// 2026-12-30 实测在 1.68GB 的巨段上把服务私有内存推到 28GB（整机 31.8GB），差点把
/// 机器拖死。正式迁移一律用停服离线命令
/// `findx2-service.exe --migrate-content-text <content目录>`（只重写文本区，见
/// `findx2_content::light_store::migrate_text_format`）。
static CONTENT_TEXT_REENCODE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn maybe_spawn_text_reencode(index: &Arc<findx2_content::ContentIndex>) {
    let pending = index.legacy_text_segment_ids().len();
    if pending == 0 {
        return;
    }
    if CONTENT_TEXT_REENCODE_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }
    let idx = Arc::clone(index);
    let spawned = std::thread::Builder::new()
        .name("content-text-reencode".into())
        .spawn(move || {
            let t0 = Instant::now();
            let mut rounds = 0usize;
            loop {
                match idx.reencode_legacy_text_batch(256 << 20) {
                    Ok(0) => break,
                    Ok(n) => {
                        rounds += 1;
                        tracing::info!(
                            kind = "content_text_reencode",
                            segments = n,
                            round = rounds,
                            "旧文本格式段重编码（分批）完成"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            kind = "content_text_reencode",
                            error = %e,
                            rounds,
                            "旧文本格式段重编码失败（下次启动继续）"
                        );
                        break;
                    }
                }
            }
            CONTENT_TEXT_REENCODE_IN_FLIGHT.store(false, Ordering::SeqCst);
            tracing::info!(
                kind = "content_text_reencode",
                rounds,
                elapsed_ms = t0.elapsed().as_millis() as u64,
                remaining = idx.legacy_text_segment_ids().len(),
                "旧文本格式段重编码任务结束"
            );
        });
    if spawned.is_err() {
        CONTENT_TEXT_REENCODE_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

fn maybe_spawn_segment_merge(index: &Arc<findx2_content::ContentIndex>) {
    if index.segment_count() < CONTENT_MERGE_TRIGGER_SEGMENTS {
        return;
    }
    if CONTENT_MERGE_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }
    let idx = Arc::clone(index);
    let spawned = std::thread::Builder::new()
        .name("content-merge".into())
        .spawn(move || {
            let t0 = Instant::now();
            let before = idx.segment_count();
            let res = idx.optimize();
            let after = idx.segment_count();
            CONTENT_MERGE_IN_FLIGHT.store(false, Ordering::SeqCst);
            match res {
                Ok(()) => tracing::info!(
                    kind = "content_segment_merge",
                    segments_before = before,
                    segments_after = after,
                    elapsed_ms = t0.elapsed().as_millis() as u64,
                    "增量段合并完成"
                ),
                Err(e) => tracing::warn!(
                    kind = "content_segment_merge",
                    error = %e,
                    segments = after,
                    "增量段合并失败"
                ),
            }
        });
    if spawned.is_err() {
        CONTENT_MERGE_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}
/// 单文件直读上限见上方 `DIRTY_DIRECT_MAX_BYTES`（1MB）。

fn dirty_map() -> &'static Mutex<HashMap<(u8, u64), DirtyDoc>> {
    static D: OnceLock<Mutex<HashMap<(u8, u64), DirtyDoc>>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mark_dirty(volume: u8, frn: u64, close: bool, pending: bool) {
    let now = now_unix_ms();
    let Ok(mut d) = dirty_map().lock() else {
        return;
    };
    if !d.contains_key(&(volume, frn)) && d.len() >= DIRTY_CAP {
        // 淘汰最旧条目：线性找最小 last_event_ms（仅在超限的异常风暴下发生）。
        if let Some(k) = d
            .iter()
            .min_by_key(|(_, v)| v.last_event_ms)
            .map(|(k, _)| *k)
        {
            d.remove(&k);
        }
    }
    let e = d.entry((volume, frn)).or_insert(DirtyDoc {
        last_event_ms: now,
        close_ms: None,
        pending,
        fails: 0,
    });
    e.last_event_ms = now;
    if close {
        e.close_ms = Some(now);
    }
    if pending {
        e.pending = true;
    }
}

fn dirty_clear(volume: u8, frn: u64) {
    if let Ok(mut d) = dirty_map().lock() {
        d.remove(&(volume, frn));
    }
}

/// worker 已把该 FRN 处理完（写入或确认无需写入）：条目不再"待处理"。
fn dirty_mark_done(volume: u8, frn: u64) {
    if let Ok(mut d) = dirty_map().lock() {
        if let Some(e) = d.get_mut(&(volume, frn)) {
            e.pending = false;
            e.fails = 0;
        }
    }
}

/// worker 处理失败：计次。达到 `DIRTY_MAX_FAILS` 就放弃这个脏标记（返回 true），
/// 否则它会在脏集里永驻，把每次查询都拖上一个失败文件。
fn dirty_note_fail(volume: u8, frn: u64) -> bool {
    let Ok(mut d) = dirty_map().lock() else {
        return false;
    };
    let Some(e) = d.get_mut(&(volume, frn)) else {
        return false;
    };
    e.fails = e.fails.saturating_add(1);
    if e.fails >= DIRTY_MAX_FAILS {
        d.remove(&(volume, frn));
        return true;
    }
    false
}

/// commit 成功后收敛脏集：凡是 `last_event_ms <= cutoff` 且没有待处理活的条目都清掉。
///
/// 早期版本只清"本批真正 apply 过的 key"（touched），于是两类条目永远清不掉：
/// ① 只收到 CLOSE、没有 Create/Data 的（保存即写，commit 唤醒时不重抽）；
/// ② 抽取失败/目标已消失的。它们日积月累就是生产上那 700–1000 条常驻脏集。
fn dirty_clear_settled(cutoff_ms: u64) {
    let Ok(mut d) = dirty_map().lock() else {
        return;
    };
    d.retain(|_, e| !(e.last_event_ms <= cutoff_ms && !e.pending));
}

fn dirty_snapshot() -> Vec<((u8, u64), DirtyDoc)> {
    // 查询路径调用：try_lock —— 提取/commit 线程持锁做 IO 时，查询不能在这里排队
    //（实测排队 40ms+，比索引查询本身还贵）。拿不到锁就当作「暂无脏项」，
    // 用索引结果直接返回；下一轮查询再补。
    let Ok(d) = dirty_map().try_lock() else {
        return Vec::new();
    };
    let mut v: Vec<_> = d.iter().map(|(k, e)| (*k, *e)).collect();
    // 最近写过的优先验证。
    v.sort_by_key(|(_, e)| std::cmp::Reverse(e.last_event_ms));
    v
}

fn dirty_close_deadline(volume: u8, frn: u64) -> Option<u64> {
    let d = dirty_map().lock().ok()?;
    d.get(&(volume, frn)).and_then(|e| e.close_ms)
}

/// 启动预热：服务起来后跑几条代表性查询，把内容段头 / 块布隆 / 条目表这些冷页
/// 先读进页缓存。
///
/// 由来：服务重启后**第一次** `content:` 查询实测 max 112–142ms（`format_ms` 就能占
/// 130ms，片段与条目表全是冷页），第二次就回落到 45ms 内。用户感受上"刚开机/刚更新完
/// 第一次搜就顿一下"，属于纯冷页代价，和后端算法无关——这里提前付掉。
///
/// 只跑 3 条、每条间隔 400ms、等索引 Ready 之后才动，后台线程失败不影响服务。
pub(crate) fn spawn_warmup(engine: std::sync::Arc<findx2_core::SearchEngine>) {
    let spawned = std::thread::Builder::new()
        .name("search-warmup".into())
        .spawn(move || {
            // 后台 IO 优先级：预热是"填补冷页"，绝不能和用户的首查抢盘。
            findx2_content::guard::lower_current_thread_priority();
            // 等内容索引挂载/构建结束：那期间预热只会和构建抢盘。
            std::thread::sleep(Duration::from_secs(6));
            let mut ready = false;
            for _ in 0..60 {
                match hub().lock() {
                    Ok(g) => {
                        if g.state == StateKind::Ready {
                            ready = g.index.is_some();
                            break;
                        }
                        if g.index.is_none() && g.state != StateKind::Building {
                            break; // 没启用内容索引：无需预热内容路径
                        }
                    }
                    Err(_) => break,
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            if !ready {
                tracing::info!(kind = "warmup", "内容索引未就绪，跳过启动预热");
                return;
            }
            // 8 个高频通用中文词、limit 与真实查询同量级：覆盖"内容倒排 → 段头/布隆 →
            // FRN 解析 → 条目/路径 → 片段"整条链路，也顺带把更多段的头页读进缓存。
            for query in [
                "content:管理",
                "content:公司",
                "content:合同",
                "content:项目",
                "content:报告",
                "content:资金",
                "content:客户",
                "content:系统",
            ] {
                // 用户已经在搜就先让路：实测预热与首查并发时，首查 max 被拖到 2s。
                findx2_content::guard::yield_to_search(3000);
                let t0 = Instant::now();
                let r = crate::ipc_dispatch::search_ipc(
                    &engine, query, true, 500, 0, true, true, 0, 0, None,
                );
                tracing::info!(
                    kind = "warmup",
                    query,
                    ms = t0.elapsed().as_millis() as u64,
                    ok = r.is_ok(),
                    "启动预热查询"
                );
                std::thread::sleep(Duration::from_millis(400));
                findx2_content::guard::yield_to_search(3000);
            }
        });
    if spawned.is_err() {
        tracing::warn!(kind = "warmup", "启动预热线程创建失败（不影响搜索）");
    }
}

/// W6：USN CLOSE 到达（run.rs 在 flush 同批命名空间事件后调用）。
pub(crate) fn notify_close(volume: u8, frn: u64) {
    // 纯 CLOSE（同批没有 Create/Data）：正文变化已经由前面的 Upsert 处理过，
    // 这里只标记"写完了、可以提交"，`pending=false` 让它随下一次 commit 收敛。
    mark_dirty(volume, frn, true, false);
    // 把 worker 从 recv_timeout 立即叫醒；worker 会在 settle 期限后 commit。
    if let Ok(g) = hub().lock() {
        if g.state == StateKind::Building {
            return;
        }
        if let Some(tx) = g.tx.as_ref() {
            let _ = tx.send(vec![Job {
                volume,
                frn,
                kind: JobKind::Commit,
            }]);
        }
    }
}

fn request_commit_wake() {
    // 查询路径调用：hub 一律 try_lock，拿不到锁就跳过（下一轮查询/定时器还会唤醒），
    // 绝不在查询线程里排队等构建/commit 线程的锁。
    if dirty_map().lock().map(|d| d.is_empty()).unwrap_or(true) {
        return;
    }
    if let Ok(g) = hub().try_lock() {
        if let Some(tx) = g.tx.as_ref() {
            let _ = tx.send(vec![Job {
                volume: 0,
                frn: 0,
                kind: JobKind::Commit,
            }]);
        }
    }
}

struct BuildProgress {
    epoch: u64,
    cancel: Arc<AtomicBool>,
    entry_total: u64,
    scanned: u64,
    extracted: u64,
    skipped: u64,
    failed: u64,
    /// 失败样本前几条（含具体错误原因）。以前这些只留在构建线程的 BuildStats
    /// 里，收尾就随线程一起消失，于是「失败五万篇」这种问题现场一点线索都没有，
    /// 只能靠重跑一轮去猜。同步到 status 里，构建进行中就能查。
    failed_samples: Vec<String>,
    prev_state: StateKind,
}

struct Manager {
    index_bin: PathBuf,
    /// 内容目录缓存（`content_dir_for(index_bin)`，可能来自边车文件）。
    /// 不能在 `hub()` 锁内调用 `content_dir_for`：它每次都会读边车文件，
    /// 构建期磁盘被占满时会把持锁线程堵十秒以上，连带卡死查询与 Status。
    content_dir: PathBuf,
    engine: Option<Arc<SearchEngine>>,
    index: Option<Arc<findx2_content::ContentIndex>>,
    /// 最近一次构建请求的开关：OCR 回填沿用，避免用户关掉 PDF 后被回填打开。
    last_max_mb: u64,
    last_index_kinds: u8,
    /// 拼音辅库（首字母 / 全拼；缺失即 None，查询自动降级为主库）。
    aux_ini: Option<Arc<findx2_content::ContentIndex>>,
    aux_full: Option<Arc<findx2_content::ContentIndex>>,
    state: StateKind,
    /// Stale 原因 / Failed 错误 / Building 备注。
    detail: String,
    dropped_batches: u64,
    stash_dropped: u64,
    docs: u64,
    bytes: u64,
    entry_total: u64,
    build: Option<BuildProgress>,
    build_epoch: u64,
    /// 正在写入的临时构建目录（仅 tmp + promote 路径；原地 resync/追加为 None）。
    /// 「边建边搜」只读这个目录里已提交的段，不靠扫描磁盘猜最新 `.build-*`，
    /// 避免把上次失败留下的半成品或 resync 写入中的 final 目录误当临时库。
    build_tmp: Option<PathBuf>,
    stash: Vec<Job>,
    /// 无界增量队列：watch 热路径 `send` 永不阻塞、永不因满丢弃。
    /// 每个 job 仅 24 字节，且只有真实文件变更才产生（爆发期几十万事件也只是几 MB）。
    tx: Option<std::sync::mpsc::Sender<Vec<Job>>>,
    worker: Option<std::thread::JoinHandle<()>>,
    /// 拼音打标缓存：needle(+开关) → 辅库命中的 (volume_key, frn) 全集（带查询 limit）。
    /// MergedContentSearch 在合并查询时顺手填入（与打标同源），命中即省掉两次
    /// TopDocs(CAP) 重查；FIFO 上限防内存膨胀。
    aux_mark_cache: HashMap<(String, bool, bool), (usize, HashSet<(String, u64)>)>,
    aux_mark_order: std::collections::VecDeque<(String, bool, bool)>,
}

impl Manager {
    fn new() -> Self {
        Self {
            index_bin: PathBuf::new(),
            content_dir: PathBuf::new(),
            engine: None,
            index: None,
            last_max_mb: 0,
            last_index_kinds: 0,
            aux_ini: None,
            aux_full: None,
            state: StateKind::Missing,
            detail: String::new(),
            dropped_batches: 0,
            stash_dropped: 0,
            docs: 0,
            bytes: 0,
            entry_total: 0,
            build: None,
            build_epoch: 0,
            build_tmp: None,
            stash: Vec::new(),
            tx: None,
            worker: None,
            aux_mark_cache: HashMap::new(),
            aux_mark_order: std::collections::VecDeque::new(),
        }
    }
}

/// 指纹边车（`<index>.content/findx-content.json`，tantivy 的 meta.json 之外独立文件）。
#[derive(serde::Serialize, serde::Deserialize)]
struct Fingerprint {
    schema_version: u32,
    #[serde(default)]
    file_build_id: String,
    entry_count: usize,
    volumes: Vec<String>,
    built_unix: u64,
}

const SIDECAR: &str = "findx-content.json";

fn sidecar_path(cdir: &Path) -> PathBuf {
    cdir.join(SIDECAR)
}

fn fingerprint_of(engine: &Arc<SearchEngine>, index_bin: &Path) -> Fingerprint {
    let g = engine.index_store();
    Fingerprint {
        schema_version: SCHEMA_VERSION,
        file_build_id: findx2_core::build_id::id_of(index_bin),
        entry_count: g.entry_count(),
        volumes: g.volumes.iter().map(|v| v.volume_id.clone()).collect(),
        built_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    }
}

fn read_sidecar(cdir: &Path) -> Option<Fingerprint> {
    let bytes = std::fs::read(sidecar_path(cdir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_sidecar(cdir: &Path, fp: &Fingerprint) {
    let _ = std::fs::write(
        sidecar_path(cdir),
        serde_json::to_vec_pretty(fp).unwrap_or_default(),
    );
}

fn dir_size(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(m) = ent.metadata() {
                total += m.len();
            }
        }
    }
    total
}

/// 拼接辅库目录后缀（`D:\FindX\content` + `.pinyin-full`），与
/// `findx2_content::aux_dir_for` 同口径，但不读边车文件，可在状态快照里零 IO 使用。
fn content_subdir(dir: &Path, suffix: &str) -> PathBuf {
    let mut s = dir.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// 辅库磁盘占用缓存（不放进 hub 锁里做磁盘 I/O）。
///
/// 旧实现 `status_snapshot()` 在持 `hub()` 互斥锁的期间递归 `dir_size` 扫描两个
/// 拼音辅库目录；GUI/探针每 2s 轮询 Status 时，一旦磁盘被构建尾段占满，这两次
/// 目录遍历能阻塞几十秒，把同一把锁上的查询装配（`content_opt_with`）与摘要
/// （`snippets_for`）全部堵成 41s / 75s 长尾。现在锁内只抄计数器，锁外读缓存；
/// 构建期（disk 可能饱和）完全不碰磁盘，返回构建前缓存的体积。
fn aux_dir_bytes_cached(dir: &Path, allow_io: bool) -> u64 {
    static CACHE: OnceLock<Mutex<HashMap<std::path::PathBuf, (u64, Instant)>>> = OnceLock::new();
    const TTL: Duration = Duration::from_secs(120);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = cache.lock() {
        if let Some((bytes, at)) = map.get(dir) {
            if !allow_io || at.elapsed() < TTL {
                return *bytes;
            }
        } else if !allow_io {
            return 0;
        }
    } else {
        return 0;
    }
    let bytes = dir_size(dir);
    if let Ok(mut map) = cache.lock() {
        map.insert(dir.to_path_buf(), (bytes, Instant::now()));
    }
    bytes
}

/// 指纹判定（纯函数，可单测）：无边车→旧版可用；版本/规模/卷集合任一对不上→Stale。
fn classify(fp: Option<&Fingerprint>, now: &Fingerprint) -> (StateKind, String) {
    match fp {
        None => (
            StateKind::Ready,
            "可用（旧版构建无指纹；范围变更后建议重建）".into(),
        ),
        Some(f) if f.schema_version != SCHEMA_VERSION => (
            StateKind::Stale,
            format!(
                "内容 schema v{}，当前 v{SCHEMA_VERSION}，需重建",
                f.schema_version
            ),
        ),
        Some(f)
            if !f.file_build_id.is_empty()
                && !now.file_build_id.is_empty()
                && f.file_build_id != now.file_build_id =>
        {
            (
                StateKind::Stale,
                "文件索引已重建（build id 变化），需重建内容索引".into(),
            )
        }
        Some(f)
            if (f.file_build_id.is_empty() || now.file_build_id.is_empty())
                && (f.entry_count != now.entry_count || f.volumes != now.volumes) =>
        {
            (
                StateKind::Stale,
                "文件名索引已变化（旧版无 build id），建议重建内容索引".into(),
            )
        }
        Some(_) => (StateKind::Ready, String::new()),
    }
}

fn build_current(g: &Manager, epoch: u64) -> bool {
    g.build.as_ref().map(|b| b.epoch) == Some(epoch)
}

/// 构建退出/发布前释放临时构建目录的只读查询句柄：先让查询侧停止再打开它，
/// 再丢掉缓存里的 mmap，避免 Windows 上 rename/清理临时目录被句柄挡住。
fn release_build_partial(epoch: u64) {
    let mut matched = false;
    if let Ok(mut g) = hub().lock() {
        if build_current(&g, epoch) {
            g.build_tmp = None;
            matched = true;
        }
    }
    if matched {
        clear_partial();
    }
}

fn hub() -> &'static Mutex<Manager> {
    static H: OnceLock<Mutex<Manager>> = OnceLock::new();
    H.get_or_init(|| Mutex::new(Manager::new()))
}

/// S4 SearchGuard：交互搜索活跃度打点。IPC `Search` 进入/退出时调用；
/// 内容索引的增量 worker 与全量构建在批边界通过 `findx2_content::guard::yield_to_search`
/// 探测本模块注入的探针，搜索静默后自动恢复。
static SEARCH_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static SEARCH_QUIET_AFTER_MS: AtomicU64 = AtomicU64::new(0);

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 交互搜索开始：搜索进行期间内容索引让路，结束后再保持 250 ms 静默窗口（防连打）。
pub(crate) fn note_search_begin() {
    crate::idle_trim::touch();
    SEARCH_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
    SEARCH_QUIET_AFTER_MS.store(now_unix_ms().saturating_add(250), Ordering::Release);
}

/// 交互搜索结束（成功/取消/报错均调用）。
pub(crate) fn note_search_end() {
    crate::idle_trim::touch();
    // 先刷新静默窗口再递减，避免并发下出现「已减到 0 但窗口还没写」的缝隙。
    SEARCH_QUIET_AFTER_MS.store(now_unix_ms().saturating_add(250), Ordering::Release);
    let _ = SEARCH_IN_FLIGHT.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
        Some(n.saturating_sub(1))
    });
}

/// 当前是否处于交互搜索活跃/刚结束的静默窗口内。
pub(crate) fn search_priority_active() -> bool {
    SEARCH_IN_FLIGHT.load(Ordering::Relaxed) > 0
        || now_unix_ms() < SEARCH_QUIET_AFTER_MS.load(Ordering::Acquire)
}

/// 交互查询活动 RAII 守卫：查询/摘要/全文/PDF 定位等任何读内容索引的 IPC
/// 进入时创建，返回（含提前 return / ? 错误路径）时自动 drop，保证构建让路
/// 能覆盖「搜索完立刻点开摘要/全文」的连续交互，而不只是 Search 本身。
pub(crate) struct SearchActivity;

impl SearchActivity {
    pub(crate) fn enter() -> Self {
        note_search_begin();
        Self
    }
}

impl Drop for SearchActivity {
    fn drop(&mut self) {
        note_search_end();
    }
}

fn stop_incremental_locked(m: &mut Manager) {
    m.tx.take();
    if let Some(h) = m.worker.take() {
        let _ = h.join();
    }
}

fn start_incremental_locked(
    m: &mut Manager,
    engine: Arc<SearchEngine>,
    index: Arc<findx2_content::ContentIndex>,
    aux_ini: Option<Arc<findx2_content::ContentIndex>>,
    aux_full: Option<Arc<findx2_content::ContentIndex>>,
) {
    if m.tx.is_some() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel::<Vec<Job>>();
    m.tx = Some(tx);
    // 用 Manager 已缓存的目录，避免在 hub 锁内读 `<index>.content-dir` 边车。
    let cdir = if m.content_dir.as_os_str().is_empty() {
        findx2_content::content_dir_for(&m.index_bin)
    } else {
        m.content_dir.clone()
    };
    std::thread::Builder::new()
        .name("findx2-content-index".into())
        .spawn(move || {
            // 增量 worker 也读盘/提交，单独降为后台线程（CPU+IO 低优先级），
            // 不拖累同进程的查询线程；原来进程级优先级降级已移除。
            findx2_content::guard::lower_current_thread_priority();
            worker_loop(engine, index, aux_ini, aux_full, rx, move |docs| {
                // `dir_size` 是递归目录 IO，必须先做完再锁 hub；以前在锁内扫描，
                // 磁盘被构建占满时会卡住同锁上的查询与 Status。
                let bytes = dir_size(&cdir);
                if let Ok(mut g) = hub().lock() {
                    g.docs = docs;
                    g.bytes = bytes;
                }
            });
        })
        .ok();
}

/// service 启动后调（engine 已挂 EngineSlot 时机均可，早调早跟随）。
/// 内容索引不存在 → 返回 false（`Missing`），不报错；存在 → 挂载并返回 true。
pub(crate) fn init(index_bin: &std::path::Path, engine: Arc<SearchEngine>) -> bool {
    // S4：注册交互搜索优先探针（全进程一次；重复 init 忽略）。
    findx2_content::guard::set_priority_probe(search_priority_active);
    // 顺手清理历史残留的 promote 备份（best-effort，失败不管）。
    let cdir = findx2_content::content_dir_for(index_bin);
    let cdir_bytes = dir_size(&cdir);
    if let Ok(rd) = std::fs::read_dir(&cdir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("content-backup-"))
            {
                let _ = std::fs::remove_dir_all(&p);
            }
        }
    }
    let mut m = hub().lock().expect("content hub 锁中毒");
    stop_incremental_locked(&mut m);
    m.index_bin = index_bin.to_path_buf();
    m.content_dir = cdir.clone();
    m.engine = Some(engine.clone());
    m.stash.clear();
    if let Ok(mut d) = dirty_map().lock() {
        d.clear();
    }
    m.build = None;
    m.build_tmp = None;
    clear_partial();
    m.aux_ini = None;
    m.aux_full = None;
    let Some(cidx) = findx2_content::open_if_exists(index_bin) else {
        m.index = None;
        m.docs = 0;
        m.bytes = 0;
        if findx2_content::schema_mismatch(index_bin) {
            // 新旧二进制混跑：库是旧 schema，静默走慢路径会超时；明确提示重建。
            m.state = StateKind::Stale;
            m.detail = "内容索引版本过旧，需重建（全文页点“重建”）".into();
            tracing::warn!(
                "内容索引 schema 版本过旧（{}），`content:` 查询走慢路径，请重建",
                cdir.display()
            );
        } else {
            m.state = StateKind::Missing;
            m.detail = "内容索引未建（`findx2 content-index` 或 GUI 全文页构建后加速）".into();
            tracing::info!(
                "内容索引未建（{} 不存在）：`content:` 查询走慢路径",
                cdir.display()
            );
        }
        return false;
    };
    let cidx = Arc::new(cidx);
    let fp_now = fingerprint_of(&engine, index_bin);
    let fp_old = read_sidecar(&cdir);
    let (state, detail) = classify(fp_old.as_ref(), &fp_now);
    m.state = state;
    m.detail = detail;
    if matches!(state, StateKind::Ready)
        && (fp_old.is_none() || fp_old.as_ref().is_some_and(|f| f.file_build_id.is_empty()))
        && !fp_now.file_build_id.is_empty()
    {
        // 旧版 CLI / 旧服务建的库：补写当前 build id（下次即可精确比对）。
        write_sidecar(&cdir, &fp_now);
    }
    m.docs = cidx.num_docs();
    m.bytes = cdir_bytes;
    m.entry_total = fp_now.entry_count as u64;
    m.index = Some(cidx.clone());
    // 拼音辅库：版本一致才挂载，否则视为未建（查询降级，不报错）。
    let (aux_ini, aux_full) = findx2_content::open_aux(index_bin);
    m.aux_ini = aux_ini.map(Arc::new);
    m.aux_full = aux_full.map(Arc::new);
    let (ai, af) = (m.aux_ini.clone(), m.aux_full.clone());
    // 过期/失败库不启动增量：旧 FRN 文档不能继续混入新事件，等重建。
    if matches!(state, StateKind::Ready) {
        start_incremental_locked(&mut m, engine, cidx, ai, af);
    }
    let docs = m.docs;
    let state = m.state;
    let has_ini = m.aux_ini.is_some();
    let has_full = m.aux_full.is_some();
    drop(m);
    tracing::info!(
        "内容索引已挂载：{}（{} docs，{:?}），拼音辅库 首字母={} 全拼={}，增量跟随启动",
        cdir.display(),
        docs,
        state,
        if has_ini { "已挂载" } else { "未建" },
        if has_full { "已挂载" } else { "未建" }
    );
    true
}

/// 查询装配：search_ipc / do_search 共用。仅 `Ready` 挂载，其他状态回退慢路径。
pub(crate) fn content_opt() -> Option<Arc<dyn findx2_core::ContentSearch>> {
    content_opt_with(true, true)
}

/// 带拼音开关的装配（IPC `pinyin_initials` / `pinyin_full` 透传）。
/// 辅库缺失/开关关闭 → 自动降级为主库直查。
pub(crate) fn content_opt_with(
    use_ini: bool,
    use_full: bool,
) -> Option<Arc<dyn findx2_core::ContentSearch>> {
    let (state, build_tmp, main, ini, full, engine) = {
        let g = hub().lock().ok()?;
        (
            g.state,
            g.build_tmp.clone(),
            g.index.clone(),
            if use_ini { g.aux_ini.clone() } else { None },
            if use_full { g.aux_full.clone() } else { None },
            g.engine.clone(),
        )
    };
    if state == StateKind::Building {
        // 「边建边搜」：
        // - 旧库仍在（重建/原地 resync/追加）时永远优先由旧快照提供全量结果；
        //   原地构建的旧句柄每次查询会 reload manifest，能看到最新已提交段。
        // - tmp 构建另开只读句柄读已提交段，与旧库合并去重；fresh build 第一段
        //   提交后即可搜索，不用等整轮 promote。
        // - 只读句柄不抢构建 writer；构建目录由 Manager.build_tmp 精确指明，
        //   不扫描磁盘（避免误读上次失败残留）。
        let old = main.map(|m| merged_base_search(m, ini, full));
        let partial = build_tmp.as_deref().and_then(partial_content);
        // fresh build 首段尚未提交时返回空结果查询（毫秒级），绝不回退到全盘抽取
        // 慢路径去和构建线程抢磁盘。
        return Some(compose_building_search(old, partial).unwrap_or_else(|| {
            Arc::new(EmptyContentSearch) as Arc<dyn findx2_core::ContentSearch>
        }));
    }
    if state != StateKind::Ready {
        return None;
    }
    let main = main?;
    let base = merged_base_search(main, ini, full);
    Some(Arc::new(DirtyContentSearch {
        inner: base,
        engine,
    }) as Arc<dyn findx2_core::ContentSearch>)
}

/// 主库 + 可选拼音辅库装配（Ready 查询与构建中旧快照共用同一套合并口径）。
fn merged_base_search(
    main: Arc<findx2_content::ContentIndex>,
    ini: Option<Arc<findx2_content::ContentIndex>>,
    full: Option<Arc<findx2_content::ContentIndex>>,
) -> Arc<dyn findx2_core::ContentSearch> {
    if ini.is_none() && full.is_none() {
        main as Arc<dyn findx2_core::ContentSearch>
    } else {
        Arc::new(MergedContentSearch { main, ini, full })
    }
}

/// W6 搜索脏文档直读兜底：先走正常倒排；若还有 USN 已见但未 commit 的脏文档，
/// 直接读取当前文件文本验证旧命中并补召回（超时/失败/删除按旧索引结果回退，不报错）。
struct DirtyContentSearch {
    inner: Arc<dyn findx2_core::ContentSearch>,
    engine: Option<Arc<SearchEngine>>,
}

fn direct_text_matches(text: &str, query: &str, mode: findx2_core::ContentMatchMode) -> bool {
    direct_text_matches_lower(&text.to_lowercase(), query, mode)
}

/// `hay` 必须是已小写化的正文（来自 `DIRTY_TEXT_CACHE` 或现场小写化）。
fn direct_text_matches_lower(hay: &str, query: &str, mode: findx2_core::ContentMatchMode) -> bool {
    use findx2_core::ContentMatchMode;
    let q = query.trim();
    if q.is_empty() {
        return false;
    }
    let ql = q.to_lowercase();
    match mode {
        ContentMatchMode::Exact => hay.contains(&ql),
        ContentMatchMode::All => ql.split_whitespace().all(|t| hay.contains(t)),
        ContentMatchMode::Any => ql.split_whitespace().any(|t| hay.contains(t)),
    }
}

/// 脏文档直读的正文缓存：键 (路径, mtime, 文件长度)，值是小写正文。
///
/// 每次查询都要对最多 32 个 dirty 文件 `extract_text` 重新抽取，实测 overlay
/// 段固定吃掉 300–440ms —— 文件没变（mtime/长度一致）就没理由重抽。
static DIRTY_TEXT_CACHE: Mutex<Option<HashMap<(PathBuf, u64, u64), Option<Arc<String>>>>> =
    Mutex::new(None);
const DIRTY_TEXT_CACHE_MAX: usize = 64;

fn dirty_cached_text(path: &Path, mtime: u64, len: u64) -> Option<Option<Arc<String>>> {
    let g = DIRTY_TEXT_CACHE.lock().ok()?;
    g.as_ref()?.get(&(path.to_path_buf(), mtime, len)).cloned()
}

fn dirty_store_text(path: &Path, mtime: u64, len: u64, text: Option<Arc<String>>) {
    let Ok(mut g) = DIRTY_TEXT_CACHE.lock() else {
        return;
    };
    let map = g.get_or_insert_with(HashMap::new);
    if map.len() >= DIRTY_TEXT_CACHE_MAX {
        map.clear();
    }
    map.insert((path.to_path_buf(), mtime, len), text);
}

fn resolve_dirty_target(engine: &SearchEngine, volume: u8, frn: u64) -> Option<(String, String)> {
    // 本函数在核心 `search_paged` 持着 IndexStore 读锁期间被调用（filter_content →
    // ContentSearch）。不能在这里再 `index_store().read()`：parking_lot 的读锁不保证
    // 递归安全，后台持久化/USN 写线程一旦在排队，重复加读锁就会卡死整个 IPC 搜索线程。
    let g = engine.try_index_store()?;
    for (i, v) in g.volumes.iter().enumerate() {
        if volume != 0 && v.volume_letter != volume {
            continue;
        }
        let idx = g.frn_to_entry.get_scoped(frn, i as u32)? as usize;
        let e = g.entries.get(idx)?;
        if e.is_dir_entry() || e.is_deleted() {
            return None;
        }
        let path = g.entry_display_path(idx).ok()?;
        // 内容作用域已排除的路径（FindX 自身数据/日志目录、AppData 缓存等）本来就不该有
        // 内容条目：不进候选，否则查询线程会去现场抽取一个"根本不会被索引"的文件。
        // 生产上 service.log（4.8MB，每写一行就产生一次 USN 事件）就是这样被反复抽取
        // 30ms 的——查询写日志 → 日志变脏 → 下次查询又抽它，形成自我喂养的抖动。
        if g.matcher
            .as_ref()
            .is_some_and(|m| m.is_excluded(&path, findx2_policy::Scope::Content))
        {
            return None;
        }
        return Some((volume_key_for(&v.volume_id, i), path));
    }
    None
}

/// 纯函数核：对已解析路径的脏文档做直读验证 / 补召回。`path=None`（删除/移动/解析失败）保留旧命中。
fn apply_dirty_overlay(
    hits: &mut Vec<(String, u64)>,
    dirty: &[((String, u64), Option<PathBuf>)],
    query: &str,
    mode: findx2_core::ContentMatchMode,
    limit: usize,
) {
    let start = Instant::now();
    let mut checked = 0usize;
    for ((vol_key, frn), path) in dirty {
        if checked >= DIRTY_DIRECT_MAX_FILES
            || start.elapsed().as_millis() as u64 > DIRTY_DIRECT_BUDGET_MS
        {
            break;
        }
        let Some(path) = path else { continue };
        if findx2_content::should_extract(path).is_none() {
            continue;
        }
        let Ok(md) = std::fs::metadata(path) else {
            continue; // 删除/占用/过大：回退旧索引结果
        };
        if md.is_dir() || md.len() > DIRTY_DIRECT_MAX_BYTES {
            continue;
        }
        let mtime_ticks = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let lower = match dirty_cached_text(path, mtime_ticks, md.len()) {
            Some(Some(t)) => t,
            Some(None) => continue,
            None => {
                let t_extract = Instant::now();
                match findx2_content::extract_text(path) {
                    Ok(t) => {
                        let lower = Arc::new(t.text.to_lowercase());
                        dirty_store_text(path, mtime_ticks, md.len(), Some(lower.clone()));
                        let us = t_extract.elapsed().as_micros() as u64;
                        if us >= 5_000 {
                            tracing::info!(
                                kind = "dirty_extract",
                                path = %path.display(),
                                bytes = md.len(),
                                us,
                                "脏文档直读抽取偏慢"
                            );
                        }
                        lower
                    }
                    Err(_) => {
                        // 负缓存：解析失败的文件（加密/扫描件/worker 失败）不要每次查询都重抽一遍。
                        dirty_store_text(path, mtime_ticks, md.len(), None);
                        continue;
                    }
                }
            }
        };
        checked += 1;
        if direct_text_matches_lower(&lower, query, mode) {
            if !hits.iter().any(|(v, f)| v == vol_key && f == frn) && hits.len() < limit {
                hits.push((vol_key.clone(), *frn));
            }
        } else {
            // 文件现文本已不含查询词：旧命中失效。
            hits.retain(|(v, f)| !(v == vol_key && f == frn));
        }
    }
}

impl findx2_core::ContentSearch for DirtyContentSearch {
    fn search_content(
        &self,
        query: &str,
        limit: usize,
        mode: findx2_core::ContentMatchMode,
    ) -> Result<Vec<(String, u64)>, findx2_core::Error> {
        let t0 = std::time::Instant::now();
        let mut hits = self.inner.search_content(query, limit, mode)?;
        let inner_ms = t0.elapsed().as_millis();
        if limit == 0 {
            return Ok(hits);
        }
        let dirty = dirty_snapshot();
        let dirty_len = dirty.len();
        // 有脏文件时先唤醒后台 commit：让增量尽早收敛，查询侧不必反复为同一批脏文件付费。
        if !dirty.is_empty() {
            request_commit_wake();
        }
        if dirty.is_empty() {
            if inner_ms >= 20 {
                tracing::info!(
                    kind = "content_search_slow",
                    query = query,
                    limit,
                    inner_ms,
                    dirty = 0usize,
                    "content 查询偏慢"
                );
            }
            return Ok(hits);
        }
        // 脏集过大（增量提取落后于文件变更）：查询侧不再逐条 overlay，直接用索引结果。
        // 否则每次查询都要为几百条脏文件付 30ms 级随机 IO，构建/编辑高峰查询必然抖动。
        // 后台 commit 会逐步收敛；日常稳态（脏集很小）仍然走逐条 overlay，语义不退化。
        const DIRTY_OVERLAY_MAX_SNAPSHOT: usize = 64;
        if dirty_len > DIRTY_OVERLAY_MAX_SNAPSHOT {
            return Ok(hits);
        }
        let t_resolve = std::time::Instant::now();
        let mut candidates = Vec::new();
        // 解析上限：脏集合可能有几百上千条（今天编辑/重建的残留），逐条 `resolve_dirty_target`
        // 是「查 FRN → 拼全路径」的随机访问，实测每条 0.2–1ms；只看前若干个就够，
        // 否则每条查询都要为几十万条无关脏文件付固定成本。
        const DIRTY_RESOLVE_ATTEMPTS: usize = 6;
        // 解析也要有预算：`resolve_dirty_target` 是「查 FRN → 拼全路径」，脏条目多时
        // 光解析就能吃掉十几毫秒，而这一步在 overlay 预算之外。
        const DIRTY_RESOLVE_BUDGET_MS: u64 = 3;
        let mut attempts = 0usize;
        for ((vol, frn), _) in dirty {
            if candidates.len() >= DIRTY_DIRECT_MAX_FILES
                || attempts >= DIRTY_RESOLVE_ATTEMPTS
                || t_resolve.elapsed().as_millis() as u64 > DIRTY_RESOLVE_BUDGET_MS
            {
                break;
            }
            attempts += 1;
            if let Some((vol_key, path)) = self
                .engine
                .as_ref()
                .and_then(|e| resolve_dirty_target(e, vol, frn))
            {
                candidates.push(((vol_key, frn), Some(PathBuf::from(path))));
            }
            // 解析不到路径（已删除/已移动/索引无条目）不加入候选：旧索引命中原样保留。
        }
        let resolve_ms = t_resolve.elapsed().as_millis();
        let t1 = std::time::Instant::now();
        if !candidates.is_empty() {
            apply_dirty_overlay(&mut hits, &candidates, query, mode, limit);
        }
        let overlay_ms = t1.elapsed().as_millis();
        // 搜索结束后触发一次提前 commit（不重抽，只唤醒 worker）。不放进 overlay 计时：
        // 它是跨线程投递，不是本次查询的正文成本。
        request_commit_wake();
        if inner_ms + overlay_ms + resolve_ms >= 20 {
            tracing::info!(
                kind = "content_search_slow",
                query = query,
                limit,
                inner_ms,
                resolve_ms,
                overlay_ms,
                dirty_candidates = candidates.len(),
                dirty_total = dirty_len,
                hits = hits.len(),
                "content 查询偏慢"
            );
        }
        Ok(hits)
    }
}

/// 主库 + 拼音辅库合并查询：按 token 形态分发到主库字面 / 全拼辅库 / 首字母辅库，
/// 多 token 按 `All`（AND）求交、`Any`（OR）求并，最后按键去重截断到 limit。
struct MergedContentSearch {
    main: Arc<findx2_content::ContentIndex>,
    ini: Option<Arc<findx2_content::ContentIndex>>,
    full: Option<Arc<findx2_content::ContentIndex>>,
}

/// 查询 token 形态：决定这一个词条去哪儿查。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TokKind {
    /// 含非 ASCII（汉字 / 日文等）：主库字面子串。
    Text,
    /// 全拼（`machuntian` / `ma` / `zhangsan`）：全拼辅库。
    Full,
    /// 首字母（`mct` / `lxy`）：首字母辅库。
    Ini,
    /// 首字母 + 全拼混写（`mchuntian` = m + chun + tian）：全拼辅库（单字母按前缀展开）。
    Mixed,
    /// 纯英文 / 带数字的路径串（`config` / `rust` / `machuntian001`）：主库字面。
    Latin,
}

/// 词条形态判定。
///
/// 拼音辅库按音节建索引：首字母库存 `mct` 这类连写串，全拼库存 `ma chun tian`。
/// 同一个搜索框里用户可能写汉字、全拼、首字母，甚至 `马春田 mct` 这种混搭，
/// 所以先逐词定性，再分子句查询求交，不能把整串当子串去字面撞。
fn classify_token(t: &str) -> TokKind {
    if t.chars().any(|c| !c.is_ascii()) {
        return TokKind::Text;
    }
    if !t.chars().all(|c| c.is_ascii_alphabetic()) {
        return TokKind::Latin;
    }
    let lower = t.to_ascii_lowercase();
    // 单音节（`ma` / `chun`）：`split_pinyin_query` 对整串单音节返回 None，先认掉。
    if findx2_content::pinyin_aux::is_pinyin_syllable(&lower) {
        return TokKind::Full;
    }
    if let Some((heads, tail)) = findx2_content::split_pinyin_query(&lower) {
        if !heads.is_empty() && tail.is_empty() {
            // 全切成单字母（`ma`+`c`+`t` 之类）→ 首字母连写。
            if heads.iter().all(|h| h.len() == 1) {
                return TokKind::Ini;
            }
            if heads
                .iter()
                .all(|h| findx2_content::pinyin_aux::is_pinyin_syllable(h))
            {
                return TokKind::Full;
            }
        }
    }
    // 首字母 + 全拼混写（`mchuntian`）：严格切分切不动单个字母，宽松切分能切出
    // `m`+`chun`+`tian` → 走全拼辅库，单字母按前缀展开。穿帮判据在泛型函数里
    // （单字母后面必须还能切出音节），所以 `config`/`pdf` 不会被误判成拼音。
    if let Some((heads, tail)) = findx2_content::split_pinyin_query_loose(&lower) {
        // 尾巴是 2–3 个单字母（`mact` = ma+c+t、`mchuntian` = m+chun+tian）也算混写：
        // 尾字母就是首字母，拼出来的 `mct` 正好命中首字母辅库的 3 阶连写。
        let tail_ok =
            !tail.is_empty() && tail.len() <= 3 && tail.chars().all(|c| c.is_ascii_alphabetic());
        if !heads.is_empty() && (tail.is_empty() || tail_ok) && heads.iter().any(|h| h.len() > 1) {
            return TokKind::Mixed;
        }
    }
    // 无元音的纯字母串（`mct` / `lxy`）按首字母处理；含 a/e/i/o/u/v 的多半是英文词。
    if lower.len() >= 2 && lower.len() <= 12 && !lower.chars().any(|c| "aeiouv".contains(c)) {
        return TokKind::Ini;
    }
    TokKind::Latin
}

/// 拼音类词条 → 「空格分隔的音节串」。
///
/// 连写形态（`machuntian`）只按首音节前缀召回会漏：前缀候选按 doc 序取前 N 条、
/// 校验预算又只够校验几百篇，"马春田"出现在长文档后部时整篇被漏掉
/// （实测 `content:machuntian` 10 篇 vs `content:马春田` 12 篇）。
/// 拆成音节串后走「多音节 AND 召回 + 相邻序列校验」，一条都不丢。
/// 混写（`mchuntian` / `mact`）同样适用：单字母音节按前缀展开。
fn pinyin_sequence_query(t: &str) -> String {
    let lower = t.to_ascii_lowercase();
    if let Some((heads, tail)) = findx2_content::split_pinyin_query(&lower)
        .or_else(|| findx2_content::split_pinyin_query_loose(&lower))
    {
        if !heads.is_empty() && heads.len() >= 1 && (heads.len() >= 2 || !tail.is_empty()) {
            let mut out = heads.join(" ");
            if !tail.is_empty() {
                out.push(' ');
                out.push_str(&tail);
            }
            return out;
        }
    }
    lower
}

/// 混写词条 → 首字母串（`mchuntian` → `mct`，`mact` → `mct`）。
///
/// 每段只取首字母：交给首字母辅库的 3 阶连写（`mct`）直接命中——任意位置的
/// 「连续三首字母」都在，不用管 20 音节分块、也不用逐篇解压校验。
fn initials_query(t: &str) -> String {
    let lower = t.to_ascii_lowercase();
    let mut out = String::new();
    match findx2_content::split_pinyin_query_loose(&lower) {
        Some((heads, tail)) => {
            for p in &heads {
                if let Some(c) = p.chars().next() {
                    out.push(c);
                }
            }
            if !tail.is_empty() {
                // 尾段是「半截音节」（`quanw` 的 `w`）只取首字母；是纯首字母串
                // （`mact` 的 `ct`）则逐字母收下：`mact` → `mct`。
                let tail_is_partial_syllable = !findx2_content::syllables_with_prefix(&tail).is_empty();
                if tail_is_partial_syllable {
                    if let Some(c) = tail.chars().next() {
                        out.push(c);
                    }
                } else {
                    out.extend(tail.chars());
                }
            }
        }
        None => out.push_str(&lower),
    }
    out
}

impl findx2_core::ContentSearch for MergedContentSearch {
    fn search_content(
        &self,
        query: &str,
        limit: usize,
        mode: findx2_core::ContentMatchMode,
    ) -> Result<Vec<(String, u64)>, findx2_core::Error> {
        use findx2_core::ContentMatchMode as CM;
        use std::collections::{HashMap, HashSet};
        let map_err = |e: findx2_content::Error| {
            findx2_core::Error::Persist(format!("内容索引查询失败: {e}"))
        };
        if limit == 0 {
            return Ok(Vec::new());
        }
        let content_mode = match mode {
            CM::Exact => findx2_content::MatchMode::Exact,
            CM::All => findx2_content::MatchMode::All,
            CM::Any => findx2_content::MatchMode::Any,
        };
        let toks: Vec<&str> = query.split_whitespace().filter(|t| !t.is_empty()).collect();
        if toks.is_empty() {
            return Ok(Vec::new());
        }
        // 精确匹配（引号串）只认整串字面，不掺拼音。
        if matches!(mode, CM::Exact) {
            let hits = self
                .main
                .search_ids_mode(query, limit, content_mode)
                .map_err(map_err)?;
            return Ok(hits.into_iter().map(|(v, f, _)| (v, f)).collect());
        }
        let single = toks.len() == 1;
        // 字面（汉字 / 英文 / 路径）走主库字面扫描：3-gram + 布隆很快，单/多 token
        // 都取全量上限 50_000，否则多词 AND 会因每路只留 2_000 而被截成几十条
        // （`content:项目 content:资金` 历史 1218 条一度掉到 52 条）。
        // 50_000 与 core 侧 `CONTENT_FAST_CAP` 同口径。
        let lit_cap = 50_000usize;
        // 混写探字面只要知道「有没有」，不需要全量。
        let probe_cap = 2_000usize;
        // 辅库候选还要逐篇解压 + 全文转拼音二次确认（单篇 ~5ms），
        // 首屏够用即可，不能按 5 万级往下扫（旧口径 content:machuntian 53s）。
        let aux_cap = if single {
            limit.min(AUX_FIRST_CAP)
        } else {
            limit.min(AUX_FIRST_CAP).max(64)
        };
        let mut sets: Vec<Vec<(String, u64, f32)>> = Vec::with_capacity(toks.len());
        // 多词条全拼（引号整串进来的 `content:"ma chun tian"`）：走辅库的连续音节序列，
        // 音节之间有相邻约束，比逐词求交精确得多；整串零命中再退回逐词路径。
        if toks.len() > 1 && toks.iter().all(|t| classify_token(t) == TokKind::Full) {
            if let Some(full) = self.full.as_ref() {
                let mut hits = full.search_pinyin(query, aux_cap, true).map_err(map_err)?;
                if !hits.is_empty() {
                    hits.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
                    hits.truncate(limit);
                    tracing::info!(
                        kind = "content_route",
                        query = %query,
                        toks = format!("{} => FullSeq={}", query, hits.len()),
                        out = hits.len(),
                        "content 分词路由"
                    );
                    return Ok(hits.into_iter().map(|(v, f, _)| (v, f)).collect());
                }
            }
        }
        // 可观测性：一次查询打一条分词路由（哪个词走了哪套索引、各命中多少），
        // 拼音搜不出来时能一眼看出是分类错、辅库空还是字面过长。
        let mut route: Vec<String> = Vec::with_capacity(toks.len());
        for t in &toks {
            let kind = classify_token(t);
            let mut hits: Vec<(String, u64, f32)> = Vec::new();
            match kind {
                TokKind::Ini => {
                    if let Some(ini) = self.ini.as_ref() {
                        hits = ini.search_pinyin(t, aux_cap, false).map_err(map_err)?;
                        note_aux_marks(
                            t,
                            true,
                            false,
                            aux_cap,
                            hits.iter().map(|(v, f, _)| (v.clone(), *f)),
                        );
                    }
                }
                TokKind::Full => {
                    if let Some(full) = self.full.as_ref() {
                        let seq = pinyin_sequence_query(t);
                        hits = full.search_pinyin(&seq, aux_cap, true).map_err(map_err)?;
                        note_aux_marks(
                            t,
                            false,
                            true,
                            aux_cap,
                            hits.iter().map(|(v, f, _)| (v.clone(), *f)),
                        );
                    }
                }
                TokKind::Mixed => {
                    // 混写（`mchuntian` = m+chun+tian、`mact` = ma+c+t）：先走全拼辅库的
                    // 「整词倒排精确腿」——不完整音节按前缀展开成完整音节，相邻音节拼成
                    // 整词 token 查 posting（`mchuntian` → ma/mi/…+chun+tian 的
                    // `machuntian` 等），零校验、毫秒级、精确覆盖「马春田」。
                    // 精确腿零命中（如 `mct` 这类切不出多音节的）才退回首字母辅库的
                    // 3 阶连写宽召回（`mct`）；宽召回上千篇，命中精确腿时不能掺进来，
                    // 否则 limit 截断会把真命中挤到后面。
                    // 切不出多音节（`rust` 这类被宽松切分蹭到的英文词）就等价字面，不白付辅库开销。
                    let seq = pinyin_sequence_query(t);
                    if !seq.contains(' ') {
                        hits = self
                            .main
                            .search_ids_mode(t, probe_cap, content_mode)
                            .map_err(map_err)?;
                    } else {
                        if let Some(full) = self.full.as_ref() {
                            let mut got =
                                full.search_pinyin(&seq, aux_cap, true).map_err(map_err)?;
                            note_aux_marks(
                                t,
                                false,
                                true,
                                aux_cap,
                                got.iter().map(|(v, f, _)| (v.clone(), *f)),
                            );
                            hits.append(&mut got);
                        }
                        if hits.is_empty() {
                            if let Some(ini) = self.ini.as_ref() {
                                let iq = initials_query(t);
                                if iq.len() >= 2 {
                                    let mut got = ini
                                        .search_pinyin(&iq, aux_cap, false)
                                        .map_err(map_err)?;
                                    note_aux_marks(
                                        t,
                                        true,
                                        false,
                                        aux_cap,
                                        got.iter().map(|(v, f, _)| (v.clone(), *f)),
                                    );
                                    hits.append(&mut got);
                                }
                            }
                        }
                    }
                }
                TokKind::Text | TokKind::Latin => {}
            }
            // 拼音没命中（真英文、或人名不在库里）→ 回退字面，不要静默丢词。
            if hits.is_empty() {
                hits = self
                    .main
                    .search_ids_mode(t, lit_cap, content_mode)
                    .map_err(map_err)?;
            }
            route.push(format!("{}:{:?}={}", t, kind, hits.len()));
            sets.push(hits);
        }
        let final_out: Vec<(String, u64)> = if sets.len() == 1 {
            let mut v = sets.pop().unwrap_or_default();
            v.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
            v.truncate(limit);
            v.into_iter().map(|(v, f, _)| (v, f)).collect()
        } else if matches!(mode, CM::Any) {
            let mut best: HashMap<(String, u64), f32> = HashMap::new();
            let mut order: Vec<(String, u64)> = Vec::new();
            for set in &sets {
                for (v, f, s) in set {
                    let key = (v.clone(), *f);
                    match best.get_mut(&key) {
                        Some(cur) => {
                            if *s > *cur {
                                *cur = *s;
                            }
                        }
                        None => {
                            best.insert(key.clone(), *s);
                            order.push(key);
                        }
                    }
                }
            }
            let mut scored: Vec<(String, u64, f32)> = order
                .into_iter()
                .map(|(v, f)| {
                    let s = best.get(&(v.clone(), f)).copied().unwrap_or(1.0);
                    (v, f, s)
                })
                .collect();
            scored.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
            scored.truncate(limit);
            scored.into_iter().map(|(v, f, _)| (v, f)).collect()
        } else {
            // AND：从小集合出发，其余各路按键存在性校验；顺序按候选最少的先走。
            let mut order: Vec<usize> = (0..sets.len()).collect();
            order.sort_by_key(|&i| sets[i].len());
            let base_idx = order[0];
            let others: Vec<HashSet<(String, u64)>> = order[1..]
                .iter()
                .map(|&i| {
                    sets[i]
                        .iter()
                        .map(|(v, f, _)| (v.clone(), *f))
                        .collect::<HashSet<_>>()
                })
                .collect();
            let mut out: Vec<(String, u64, f32)> = Vec::new();
            for (v, f, s) in sets[base_idx].iter() {
                if out.len() >= limit {
                    break;
                }
                let key = (v.clone(), *f);
                if others.iter().all(|set| set.contains(&key)) {
                    out.push((v.clone(), *f, *s));
                }
            }
            out.into_iter().map(|(v, f, _)| (v, f)).collect()
        };
        tracing::info!(
            kind = "content_route",
            query = %query,
            toks = route.join(" | "),
            out = final_out.len(),
            "content 分词路由"
        );
        Ok(final_out)
    }
}

/// 拼音辅库单次查询取数上限。
///
/// 整词倒排上线后 `search_pinyin` 是纯 posting 求交、不再逐篇解压校验，成本与
/// 「取几篇」几乎无关，所以上限从 500 提到 3000：`mct` 这类首字母宽查询有
/// ~2000 篇真实命中，旧口径随机截 500 篇会把「马春田」的文档截在集合外（召回不全，
/// 翻页也翻不到）。3000 仍只是单次 posting 解码的毫秒级成本，且核心侧
/// `CONTENT_FAST_CAP`=5 万本来就要接住这么大的集合。
const AUX_FIRST_CAP: usize = 3000;

/// 构建刚开始、既无旧库也无已提交新段时的占位查询：立即返回空集合，
/// 避免落到按盘抽取的慢路径（还要和构建线程抢 IO）。
struct EmptyContentSearch;

impl findx2_core::ContentSearch for EmptyContentSearch {
    fn search_content(
        &self,
        _query: &str,
        _limit: usize,
        _mode: findx2_core::ContentMatchMode,
    ) -> Result<Vec<(String, u64)>, findx2_core::Error> {
        Ok(Vec::new())
    }
}

/// 构建期双快照合并查询：旧库（全量）在前，新构建目录已提交段补后，按键去重。
/// 旧库填满 limit 时不必再查新段；旧库未填满（窄查询/新文档）时把新段结果补进来。
struct CombinedContentSearch {
    primary: Arc<dyn findx2_core::ContentSearch>,
    secondary: Arc<dyn findx2_core::ContentSearch>,
}

impl findx2_core::ContentSearch for CombinedContentSearch {
    fn search_content(
        &self,
        query: &str,
        limit: usize,
        mode: findx2_core::ContentMatchMode,
    ) -> Result<Vec<(String, u64)>, findx2_core::Error> {
        use std::collections::HashSet;
        let mut out = self.primary.search_content(query, limit, mode)?;
        if limit == 0 || out.len() >= limit {
            return Ok(out);
        }
        let Ok(extra) = self.secondary.search_content(query, limit, mode) else {
            // 临时构建目录正在切换/尚未就绪时，旧库结果仍应可用。
            return Ok(out);
        };
        let mut seen: HashSet<(String, u64)> = out.iter().cloned().collect();
        for pair in extra {
            if out.len() >= limit {
                break;
            }
            if seen.insert(pair.clone()) {
                out.push(pair);
            }
        }
        Ok(out)
    }
}

/// 构建期查询装配（纯函数，可单测）：旧库 + 临时新库任一侧可用即返回查询句柄。
fn compose_building_search(
    old: Option<Arc<dyn findx2_core::ContentSearch>>,
    partial: Option<Arc<dyn findx2_core::ContentSearch>>,
) -> Option<Arc<dyn findx2_core::ContentSearch>> {
    match (old, partial) {
        (Some(a), Some(b)) => Some(Arc::new(CombinedContentSearch {
            primary: a,
            secondary: b,
        })),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// 拼音命中键集合（service 侧打 `pinyin_hit` 徽标用；与主库是否命中无关，只表示辅库可查到）。
/// 非 ASCII 查询直接返回空（走主库中文分词，无拼音概念）。
/// 合并查询已顺手填缓存（同 needle 同开关同 limit）：命中即免两次 TopDocs 重查。
pub(crate) fn aux_pinyin_keys(
    query: &str,
    use_ini: bool,
    use_full: bool,
    limit: usize,
) -> std::collections::HashSet<(String, u64)> {
    use std::collections::HashSet;
    let mut out = HashSet::new();
    if !query.is_ascii() || limit == 0 {
        return out;
    }
    if let Some(cached) = read_aux_marks(query, use_ini, use_full, limit) {
        return cached;
    }
    // 合并查询是按「单路」回填的（`content:zhangsan` 只走全拼库 → 键是 (false, true)），
    // 打标却按「两路都要」来查（true, true）——键对不上，缓存永远 miss，
    // 于是同一个查询每次都要重跑一次全文转拼音校验（实测 45 篇 381ms）。
    // 这里先按单路取，命中就用：徽标只需知道「这一页里哪些是拼音命中」，单路足够。
    if use_ini && use_full {
        if let Some(cached) = read_aux_marks(query, false, true, limit) {
            return cached;
        }
        if let Some(cached) = read_aux_marks(query, true, false, limit) {
            return cached;
        }
    }
    let g = match hub().lock() {
        Ok(g) => g,
        Err(_) => return out,
    };
    if g.state != StateKind::Ready {
        return out;
    }
    if use_ini {
        if let Some(ini) = g.aux_ini.as_ref() {
            if let Ok(h) = ini.search_pinyin(query, limit, false) {
                for (v, f, _) in h {
                    out.insert((v, f));
                }
            }
        }
    }
    if use_full {
        if let Some(full) = g.aux_full.as_ref() {
            if let Ok(h) = full.search_pinyin(query, limit, true) {
                for (v, f, _) in h {
                    out.insert((v, f));
                }
            }
        }
    }
    drop(g);
    // 回填缓存（合并查询没跑过此 needle 时走这里，后续翻页/重查命中）。
    note_aux_marks(
        query,
        use_ini,
        use_full,
        limit,
        out.iter().map(|(v, f)| (v.clone(), *f)),
    );
    out
}

/// 打标缓存上限（needle 级，每项按当页 limit 条计，通常数百字节~数十 KB）。
/// 只留 4 条时，矩阵式轮流查询会把刚填的项立刻逐出，等于没缓存（实测 zhangsan
/// 每次都要重算 381ms），放到 64 条足够覆盖一段连续操作。
const AUX_MARK_CACHE_CAP: usize = 64;

/// 合并查询顺手填入 / miss 时回填（FIFO 逐出最老）。
fn note_aux_marks(
    query: &str,
    use_ini: bool,
    use_full: bool,
    limit: usize,
    keys: impl Iterator<Item = (String, u64)>,
) {
    let Ok(mut g) = hub().lock() else {
        return;
    };
    let k = (query.to_string(), use_ini, use_full);
    if !g.aux_mark_cache.contains_key(&k) {
        g.aux_mark_order.push_back(k.clone());
        while g.aux_mark_order.len() > AUX_MARK_CACHE_CAP {
            if let Some(old) = g.aux_mark_order.pop_front() {
                g.aux_mark_cache.remove(&old);
            }
        }
    }
    g.aux_mark_cache.insert(k, (limit, keys.collect()));
}

/// 排除策略变更后，把内容作用域变化应用到现有内容库。后台执行。
pub(crate) fn spawn_policy_delta(engine: Arc<SearchEngine>, delta: findx2_core::PolicyDelta) {
    if delta.content_excluded.is_empty() && delta.content_included.is_empty() {
        return;
    }
    std::thread::Builder::new()
        .name("findx2-content-policy".into())
        .spawn(move || {
            let jobs: Vec<Job> = {
                let g = engine.index_store();
                let mut jobs = Vec::new();
                for idx in &delta.content_excluded {
                    let Some(vol) = g.volume_for_entry(*idx as usize) else {
                        continue;
                    };
                    let Some(frn) = g.frns.get(*idx as usize).copied() else {
                        continue;
                    };
                    jobs.push(Job {
                        volume: vol.volume_letter,
                        frn,
                        kind: JobKind::Delete,
                    });
                }
                for idx in &delta.content_included {
                    let Some(vol) = g.volume_for_entry(*idx as usize) else {
                        continue;
                    };
                    let Some(frn) = g.frns.get(*idx as usize).copied() else {
                        continue;
                    };
                    jobs.push(Job {
                        volume: vol.volume_letter,
                        frn,
                        kind: JobKind::Upsert,
                    });
                }
                jobs
            };
            let (index, aux_ini, aux_full) = {
                let mut g = match hub().lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                if g.state == StateKind::Building {
                    if g.stash.len() + jobs.len() <= STASH_CAP {
                        g.stash.extend(jobs);
                    }
                    return;
                }
                if g.state != StateKind::Ready {
                    return;
                }
                let Some(index) = g.index.clone() else {
                    return;
                };
                (index, g.aux_ini.clone(), g.aux_full.clone())
            };
            let mut changed = 0usize;
            for job in &jobs {
                if apply_job(&engine, &index, aux_ini.as_ref(), aux_full.as_ref(), job).is_ok() {
                    changed += 1;
                }
            }
            if changed > 0 {
                let _ = index.commit();
                if let Some(a) = aux_ini.as_ref() {
                    let _ = a.commit();
                }
                if let Some(a) = aux_full.as_ref() {
                    let _ = a.commit();
                }
                tracing::info!("内容索引策略增量应用：{changed}/{} 条", jobs.len());
            }
        })
        .ok();
}

/// 缓存命中要求同 needle 同开关且缓存 limit 覆盖本次请求（合并查询的 cap
/// 随候选集大小浮动；覆盖不足时回退重查，不毒化徽标）。
fn read_aux_marks(
    query: &str,
    use_ini: bool,
    use_full: bool,
    limit: usize,
) -> Option<std::collections::HashSet<(String, u64)>> {
    let g = hub().lock().ok()?;
    let (cached_limit, set) = g
        .aux_mark_cache
        .get(&(query.to_string(), use_ini, use_full))?;
    if *cached_limit >= limit {
        Some(set.clone())
    } else {
        None
    }
}

/// watch 热路径调。`Ready/Stale/Failed` 翻译成 job（不阻塞，不碰 store）；
/// `Building` 暂存 stash（构建完应用）；其他状态丢弃。
pub(crate) fn notify_applied(volume: u8, events: &[ChangeEvent]) {
    let jobs: Vec<Job> = events
        .iter()
        .filter_map(|ev| match ev {
            ChangeEvent::Create { entry } if !entry.is_dir => {
                Some((entry.file_id, JobKind::Upsert))
            }
            ChangeEvent::CreatePending {
                file_id, is_dir, ..
            } if !is_dir => Some((*file_id, JobKind::Upsert)),
            ChangeEvent::Delete { file_id } => Some((*file_id, JobKind::Delete)),
            ChangeEvent::Rename { file_id, .. } => Some((*file_id, JobKind::Upsert)),
            ChangeEvent::DataOrMeta { file_id, .. } => Some((*file_id, JobKind::Upsert)),
            _ => None,
        })
        .map(|(frn, kind)| Job { volume, frn, kind })
        .collect();
    if jobs.is_empty() {
        return;
    }
    let mut g = match hub().lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if g.state == StateKind::Building {
        if g.stash.len() + jobs.len() <= STASH_CAP {
            // 只有真正进了暂存区的 job 才标脏：被丢弃的 job 不会有人处理，
            // 标脏只会让这些 FRN 永久驻留脏集（查询侧每次都为它们付费）。
            for j in &jobs {
                mark_dirty(volume, j.frn, false, true);
            }
            g.stash.extend(jobs);
        } else {
            g.stash_dropped += jobs.len() as u64;
            tracing::warn!(
                "内容构建中增量暂存溢出，丢弃 {}（构建完是全量快照，可自愈）",
                jobs.len()
            );
        }
        return;
    }
    let Some(tx) = g.tx.as_ref() else {
        return;
    };
    // 无界队列：只有接收端（worker）已退出才会失败——真正异常，留计数可观测。
    let n = jobs.len();
    let frns: Vec<u64> = jobs.iter().map(|j| j.frn).collect();
    if tx.send(jobs).is_err() {
        g.dropped_batches += 1;
        tracing::warn!("内容索引增量线程已退出：丢弃 {n} 条增量（重建可自愈）");
    } else {
        for frn in frns {
            mark_dirty(volume, frn, false, true);
        }
    }
}

/// 开始后台构建。`rebuild=true` 删旧全量重建；否则复用追加（旧索引在构建期间照常服务）。
/// 已在构建 → Err。调用方（IPC）立即返回，进度走 `status_snapshot` 轮询。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildScope {
    /// 全部支持格式。
    All,
    /// 只重抽 PDF 与图片（OCR 首次启用后的回填）。
    Ocr,
}

pub(crate) fn start_build(
    rebuild: bool,
    max_file_mb: u64,
    index_kinds: u8,
) -> Result<String, String> {
    start_build_scope(rebuild, max_file_mb, index_kinds, BuildScope::All)
}

/// OCR 首次启用后：只重抽 PDF/图片，让已建库里的扫描件立即可搜。
/// 正在构建时静默跳过（GUI 仍可手动“识别扫描件”）。
pub(crate) fn start_ocr_backfill() -> Result<String, String> {
    if !findx2_content::ocr::enabled() {
        return Err("OCR 未启用".into());
    }
    let (max_mb, kinds) = hub()
        .lock()
        .map(|g| (g.last_max_mb, g.last_index_kinds))
        .unwrap_or((0, 0));
    match start_build_scope(false, max_mb, kinds, BuildScope::Ocr) {
        Ok(m) => {
            tracing::info!("OCR 回填已开始（仅 PDF/图片）");
            Ok(m)
        }
        Err(e) => {
            tracing::info!("OCR 回填暂不可用：{e}");
            Err(e)
        }
    }
}

/// 文件索引重建/换入后调用：旧内容库的 FRN/path 已不可信，暂停增量并标记过期。
pub(crate) fn on_index_rebuilt(reason: &str) {
    let Ok(mut g) = hub().lock() else {
        return;
    };
    if g.engine.is_none() {
        return;
    }
    stop_incremental_locked(&mut g);
    g.build_epoch = g.build_epoch.wrapping_add(1);
    if let Some(b) = g.build.take() {
        b.cancel.store(true, std::sync::atomic::Ordering::Release);
    }
    g.stash.clear();
    g.state = StateKind::Stale;
    g.detail = format!("{reason}，需重建内容索引");
    tracing::warn!("内容索引已标记过期：{reason}");
}

pub(crate) fn is_building() -> bool {
    hub()
        .lock()
        .map(|g| g.state == StateKind::Building)
        .unwrap_or(false)
}

fn start_build_scope(
    rebuild: bool,
    max_file_mb: u64,
    index_kinds: u8,
    scope: BuildScope,
) -> Result<String, String> {
    if scope == BuildScope::Ocr && !findx2_content::ocr::enabled() {
        return Err("OCR 未启用".into());
    }
    // 单文件上限与索引类型由 GUI 设置驱动（0 = 服务内置默认值）。
    findx2_content::set_max_text_mb(max_file_mb);
    findx2_content::set_index_kinds(index_kinds);
    let (engine, index_bin, prev, cancel) = {
        let mut g = hub().lock().map_err(|_| "内容管理器锁中毒".to_string())?;
        if g.state == StateKind::Building {
            return Err("内容索引正在构建中".into());
        }
        if g.state == StateKind::Stale && !rebuild {
            return Err("内容索引已过期（文件索引已重建），请点“重建”而不是“构建”".into());
        }
        let engine = g.engine.clone().ok_or("文件名索引尚未加载")?;
        // 启动前磁盘守卫：全量构建本身把内容写 D:/E:，但文件索引的 v6 代际快照
        // （实测约 1.6 GB/代，失败重试用 full_snapshot）写在 index.bin 所在卷（C:）。
        // 上次 C: 只剩 2.1 GB 时放行，结果构建期间快照反复 ENOSPC，把搜索/系统
        // 拖到 75–97s 卡顿。开始前就先检查两个卷，空间不够直接拒绝并给出明确原因，
        // 不停止增量、不进入 Building 状态。
        check_build_volume_space(
            free_bytes_for(&g.index_bin),
            &g.index_bin,
            MIN_INDEX_VOLUME_FREE_BYTES,
            "系统/索引卷可用空间不足",
        )?;
        let target_cdir = findx2_content::content_dir_for(&g.index_bin);
        check_build_volume_space(
            free_bytes_for(&target_cdir),
            &target_cdir,
            MIN_CONTENT_VOLUME_FREE_BYTES,
            "内容索引目标卷可用空间不足",
        )?;
        // 元数据回填与内容索引可以并行：前者只在每页提交时短暂持写锁，
        // 后者只在规划分片时短暂持读锁，二者不会互相等待。旧的“回填未完成
        // 就拒绝内容构建”把用户永久挡在门外（回填一旦卡住，内容索引就永远
        // 不能开始）。这里只记录降级信息，由 run_build 降低并发让路。
        if !engine.metadata_ready() {
            let (done, total) = engine.backfill_progress_snapshot();
            tracing::warn!(
                done,
                total,
                "文件元数据仍在补全；内容索引将并行构建并降低抽取并发"
            );
        }
        // 构建期间停增量 worker（同一目录不允许两个 writer），job 进 stash。
        stop_incremental_locked(&mut g);
        // 上一轮构建目录的只读句柄先释放：Windows 上带着 mmap 句柄无法清理/改名
        // 半成品目录，也会让新构建的临时目录缓存串到旧目录。
        clear_partial();
        g.build_tmp = None;
        let prev = g.index.clone();
        // 追加构建直接写 final 目录：常驻 ContentIndex 自己持有 IndexWriter，
        // 不先释放就会 LockBusy。读快照仍可用；失败/取消时再 reopen。
        let cdir = findx2_content::content_dir_for(&g.index_bin);
        let use_tmp = rebuild || !cdir.join("meta.json").is_file();
        if !use_tmp {
            if let Some(p) = prev.as_ref() {
                p.release_writer();
            }
        }
        // 拼音辅库目录也要重建：先释放已挂载辅库的 writer，否则 build_aux 打开
        // 同一目录会 LockBusy（全量 tmp 构建时辅库通常还没挂载，所以以前没暴露）。
        if let Some(a) = g.aux_ini.as_ref() {
            a.release_writer();
        }
        if let Some(a) = g.aux_full.as_ref() {
            a.release_writer();
        }
        let prev_state = g.state;
        let cancel = Arc::new(AtomicBool::new(false));
        g.state = StateKind::Building;
        g.detail = match (scope, rebuild) {
            (BuildScope::Ocr, _) => "正在识别扫描件/图片（OCR）",
            (_, true) => "全量重建中",
            _ => "增量复用构建中",
        }
        .into();
        g.last_max_mb = max_file_mb;
        g.last_index_kinds = index_kinds;
        g.build_epoch = g.build_epoch.wrapping_add(1);
        let epoch = g.build_epoch;
        g.build = Some(BuildProgress {
            epoch,
            cancel: cancel.clone(),
            entry_total: 0,
            scanned: 0,
            extracted: 0,
            skipped: 0,
            failed: 0,
            failed_samples: Vec::new(),
            prev_state,
        });
        g.stash.clear();
        (engine, g.index_bin.clone(), prev, cancel)
    };
    std::thread::Builder::new()
        .name("findx2-content-build".into())
        .spawn(move || {
            // 全量构建结束/取消/panic 都回收常驻富文档 worker；否则一次构建会留下
            // 最多 8 pdf + 16 office + 2 ifilter 个 pdf-worker.exe 常驻直到服务重启。
            let _recycle_workers = RecycleExtractWorkersGuard;
            // 构建线程 panic（毒文件/解析器 bug 漏网）不能无声冻屏：
            // 兜底落 FAILED 状态，GUI 看得到、下次可重建。
            if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_build(engine, index_bin, rebuild, prev, cancel, scope)
            })) {
                let msg = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
                    .unwrap_or_else(|| "构建线程 panic".to_string());
                tracing::error!("内容索引构建线程 panic：{msg}");
                clear_partial();
                if let Ok(mut g) = hub().lock() {
                    g.build = None;
                    g.build_tmp = None;
                    g.state = StateKind::Failed;
                    g.detail = format!("构建线程崩溃（{msg}），可重试");
                }
            }
        })
        .map_err(|e| format!("构建线程启动失败：{e}"))?;
    Ok(if rebuild {
        "已开始全量重建"
    } else {
        "已开始构建"
    }
    .into())
}

/// 取消正在进行的构建（幂等；无构建在跑也返回 true）。
pub(crate) fn cancel_build() -> bool {
    let g = hub().lock().ok();
    match g.as_ref().and_then(|g| g.build.as_ref()) {
        Some(b) => {
            b.cancel.store(true, Ordering::Release);
            true
        }
        None => true,
    }
}

pub(crate) struct ContentStatusSnapshot {
    pub state: &'static str,
    pub detail: String,
    pub docs: u64,
    pub bytes: u64,
    pub entry_total: u64,
    pub scanned: u64,
    pub extracted: u64,
    pub skipped: u64,
    pub failed: u64,
    pub error: Option<String>,
    /// service 实际挂载的内容目录（GUI 设置页展示用；不从 GUI 的 indexPath 推导，
    /// dev 隔离 service 的 index 与 GUI 设置里的正式库路径不同）。
    pub content_dir: String,
    /// 拼音辅库挂载情况（缺库/开关关闭即 0，查询自动降级）。
    pub aux_ini_docs: u64,
    pub aux_ini_bytes: u64,
    pub aux_full_docs: u64,
    pub aux_full_bytes: u64,
}

/// Status 轮询用快照（2s 一次；只读计数器，不碰 tantivy）。
pub(crate) fn status_snapshot() -> ContentStatusSnapshot {
    // 锁内只抄内存计数器；辅库体积的目录遍历放到锁外（构建期直接走缓存，
    // 不碰磁盘），避免 Status 轮询把同锁上的查询装配/摘要一起堵住。
    let (mut snap, allow_aux_io, ini_dir, full_dir) = {
        let g = hub().lock().expect("content hub 锁中毒");
        let (scanned, extracted, skipped, failed, entry_total) = match &g.build {
            Some(b) => (b.scanned, b.extracted, b.skipped, b.failed, b.entry_total),
            None => (0, 0, 0, 0, g.entry_total),
        };
        let mut error = None;
        if g.state == StateKind::Failed {
            error = Some(g.detail.clone());
        } else if g.dropped_batches > 0 {
            error = Some(format!(
                "增量丢批 {} 次（增量线程异常退出；重建可自愈）",
                g.dropped_batches
            ));
        } else if let Some(b) = g.build.as_ref() {
            // 构建进行中：把失败样本前几条挂出来，直接能看到「失败原因」，
            // 不用再等一轮全量跑完去猜。
            if !b.failed_samples.is_empty() {
                let brief: Vec<String> = b
                    .failed_samples
                    .iter()
                    .take(3)
                    .map(|s| s.chars().take(140).collect::<String>())
                    .collect();
                error = Some(format!("失败样本 {} 条：{}", b.failed, brief.join(" ｜ ")));
            }
        }
        let snap = ContentStatusSnapshot {
            state: g.state.as_str(),
            detail: g.detail.clone(),
            docs: g.docs,
            bytes: g.bytes,
            entry_total,
            scanned,
            extracted,
            skipped,
            failed,
            error,
            content_dir: g.content_dir.display().to_string(),
            aux_ini_docs: g.aux_ini.as_ref().map(|a| a.num_docs()).unwrap_or(0),
            aux_ini_bytes: 0,
            aux_full_docs: g.aux_full.as_ref().map(|a| a.num_docs()).unwrap_or(0),
            aux_full_bytes: 0,
        };
        let allow_aux_io = g.state == StateKind::Ready;
        let ini_dir = g
            .aux_ini
            .as_ref()
            .map(|_| content_subdir(&g.content_dir, findx2_content::AUX_INITIALS_SUFFIX));
        let full_dir = g
            .aux_full
            .as_ref()
            .map(|_| content_subdir(&g.content_dir, findx2_content::AUX_FULL_SUFFIX));
        (snap, allow_aux_io, ini_dir, full_dir)
    };
    snap.aux_ini_bytes = ini_dir
        .map(|d| aux_dir_bytes_cached(&d, allow_aux_io))
        .unwrap_or(0);
    snap.aux_full_bytes = full_dir
        .map(|d| aux_dir_bytes_cached(&d, allow_aux_io))
        .unwrap_or(0);
    snap
}

/// PDF 单页命中框（预览高亮用）：entry_idx → 文件路径 → `pdf_boxes` 常驻 worker。
/// 非 PDF/解析失败/worker 失败一律返回 None（调用方回空 rects，前端降级无高亮）。
pub(crate) fn pdf_boxes_for(
    engine: &SearchEngine,
    needles: &[String],
    entry_idx: u32,
    page: u32,
) -> Option<(Vec<[f32; 4]>, f32, f32)> {
    if needles.is_empty() || page > 100_000 {
        return None;
    }
    let path = {
        let g = engine.index_store();
        g.entry_display_path(entry_idx as usize).ok()?
    };
    if !path.to_ascii_lowercase().ends_with(".pdf") {
        return None;
    }
    let pb = findx2_content::pdf_boxes::page_boxes(Path::new(&path), page, needles).ok()?;
    Some((pb.rects, pb.page_w, pb.page_h))
}

/// 最近一次图片 OCR 的文本与行框缓存（预览定位用；只缓存一张图）。
struct CachedImageOcr {
    path: PathBuf,
    mtime: u64,
    width: f32,
    height: f32,
    text: String,
    /// (start, end, bbox) in `text`, byte offsets including the trailing `\n` gap.
    lines: Vec<(usize, usize, [f32; 4])>,
}

static IMAGE_OCR_CACHE: Mutex<Option<Arc<CachedImageOcr>>> = Mutex::new(None);

fn cached_image_ocr(path: &Path, mtime: u64) -> Option<Arc<CachedImageOcr>> {
    if let Ok(g) = IMAGE_OCR_CACHE.lock() {
        if let Some(c) = g.as_ref() {
            if c.path == path && c.mtime == mtime {
                return Some(c.clone());
            }
        }
    }
    let img = findx2_content::ocr::ocr_image_boxes(path).ok()?;
    let mut text = String::new();
    let mut lines = Vec::with_capacity(img.lines.len());
    for line in &img.lines {
        let start = text.len();
        text.push_str(&line.text);
        lines.push((start, text.len(), line.bbox));
        text.push('\n');
    }
    let cached = Arc::new(CachedImageOcr {
        path: path.to_path_buf(),
        mtime,
        width: img.width.max(1) as f32,
        height: img.height.max(1) as f32,
        text,
        lines,
    });
    if let Ok(mut g) = IMAGE_OCR_CACHE.lock() {
        *g = Some(cached.clone());
    }
    Some(cached)
}

/// 图片的命中框（归一化 0..1，左上原点）；按命中出现顺序返回，供预览高亮。
/// OCR 结果按 (path, mtime) 缓存，翻摘要窗口不重复识别。
pub(crate) fn image_boxes_for(
    engine: &SearchEngine,
    needles: &[String],
    entry_idx: u32,
) -> Option<Vec<[f32; 4]>> {
    if needles.is_empty() {
        return None;
    }
    let path = {
        let g = engine.index_store();
        g.entry_display_path(entry_idx as usize).ok()?
    };
    let p = Path::new(&path);
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())?;
    if !findx2_content::ocr::is_image_ext(&ext) {
        return None;
    }
    let mtime = std::fs::metadata(p)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs();
    let img = cached_image_ocr(p, mtime)?;
    let spans = findx2_content::snippet::match_spans(&img.text, needles);
    if spans.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for (a, b) in spans.into_iter().take(500) {
        // Within each line, narrow the box to the matched characters instead
        // of highlighting the whole OCR line.
        let mut pieces: Vec<[f32; 4]> = Vec::new();
        for (start, end, bbox) in &img.lines {
            if a < *end && b > *start {
                let line_text = img.text.get(*start..*end).unwrap_or("");
                let from = a.saturating_sub(*start).min(line_text.len());
                let to = b.saturating_sub(*start).min(line_text.len());
                let (f0, f1) = findx2_content::ocr::char_span_fraction(line_text, from, to);
                let w = bbox[2] - bbox[0];
                let pad = (w * 0.015).max(0.0);
                let x0 = (bbox[0] + f0 * w - pad).max(bbox[0]);
                let x1 = (bbox[0] + f1 * w + pad).min(bbox[2]);
                if x1 > x0 {
                    pieces.push([x0, bbox[1], x1, bbox[3]]);
                }
            }
        }
        if pieces.is_empty() {
            continue;
        }
        let (mut x0, mut y0) = (f32::INFINITY, f32::INFINITY);
        let (mut x1, mut y1) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
        for r in pieces {
            x0 = x0.min(r[0]);
            y0 = y0.min(r[1]);
            x1 = x1.max(r[2]);
            y1 = y1.max(r[3]);
        }
        if x1 > x0 && y1 > y0 {
            out.push([
                (x0 / img.width).clamp(0.0, 1.0),
                (y0 / img.height).clamp(0.0, 1.0),
                (x1 / img.width).clamp(0.0, 1.0),
                (y1 / img.height).clamp(0.0, 1.0),
            ]);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// PDF 每个命中点所在页号（与 `ContentSnippets` 的 window 同序）。
/// 索引里的 PDF 全文就是 `pdf-worker --extract` 的「每页 text().all() + '\n'」，
/// 所以用 `pdf_boxes::page_ends` 的累计偏移可以直接二分映射到页号。
pub(crate) fn pdf_hit_pages_for(engine: &SearchEngine, query: &str, entry_index: u32) -> Vec<u32> {
    let path = {
        let g = engine.index_store();
        g.entry_display_path(entry_index as usize).ok()
    }
    .unwrap_or_default();
    if !path.to_ascii_lowercase().ends_with(".pdf") {
        return Vec::new();
    }
    let ends = match findx2_content::pdf_boxes::page_ends(Path::new(&path)) {
        Ok(e) if !e.is_empty() => e,
        _ => return Vec::new(),
    };
    let Some((_text, spans, _total, _trunc)) = full_text_for(engine, query, entry_index) else {
        return Vec::new();
    };
    let last = ends.len().saturating_sub(1);
    let mut out = Vec::with_capacity(spans.len());
    for [a, _b] in spans {
        let p = ends.partition_point(|&e| (e as usize) <= a);
        out.push(p.min(last) as u32);
    }
    out
}

/// 搜索装配用：按页内 `entry_idx` 取前 `cap` 个 snippet（key→html，无命中缺席）。
/// 搜索装配用：按页内 `entry_idx` 取第 `window_idx` 个匹配窗口的 snippet。
/// 返回 `entry_idx → (html, 全文匹配点总数, 实际窗口号)`；找不到/回读失败的 key 缺席。
pub(crate) fn snippets_for(
    engine: &SearchEngine,
    query: &str,
    entry_indices: &[u32],
    cap: usize,
    window_idx: usize,
) -> HashMap<u32, (String, usize, usize)> {
    let cidx = match hub().lock().ok().and_then(|g| g.index.clone()) {
        Some(c) => c,
        None => return HashMap::new(),
    };
    // entry_idx → (volume_key, frn)：FRN 只在卷内唯一，逐卷核对 slot。
    let (keys, mut rev): (Vec<u64>, HashMap<u64, u32>) = {
        let g = engine.index_store();
        let mut keys = Vec::with_capacity(entry_indices.len().min(cap.max(1)));
        let mut rev = HashMap::new();
        for &idx in entry_indices {
            let frn = match g.frns.get(idx as usize).copied() {
                Some(f) => f,
                None => continue,
            };
            for (slot, vol) in g.volumes.iter().enumerate() {
                if g.frn_to_entry.get_scoped(frn, slot as u32) == Some(idx) {
                    let key = findx2_content::doc_key(&volume_key_for(&vol.volume_id, slot), frn);
                    keys.push(key);
                    rev.insert(key, idx);
                    break;
                }
            }
            if keys.len() >= cap.max(1) {
                break;
            }
        }
        (keys, rev)
    };
    cidx.snippets_for_keys_windowed(query, &keys, cap, window_idx)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, (html, total, window))| {
            rev.remove(&k).map(|idx| (idx, (html, total, window)))
        })
        .collect()
}

/// 搜索装配用：按页内 entry_idx 批量取内容徽标（宏/加密/不完整）。
/// 找不到或缺索引的 entry 缺席；cap 取页大小即可。
pub(crate) fn flags_for(
    engine: &SearchEngine,
    entry_indices: &[u32],
    cap: usize,
) -> HashMap<u32, findx2_content::ContentDocFlags> {
    let cidx = match hub().lock().ok().and_then(|g| g.index.clone()) {
        Some(c) => c,
        None => return HashMap::new(),
    };
    let (keys, mut rev): (Vec<u64>, HashMap<u64, u32>) = {
        let g = engine.index_store();
        let mut keys = Vec::with_capacity(entry_indices.len().min(cap.max(1)));
        let mut rev = HashMap::new();
        for &idx in entry_indices {
            let frn = match g.frns.get(idx as usize).copied() {
                Some(f) => f,
                None => continue,
            };
            for (slot, vol) in g.volumes.iter().enumerate() {
                if g.frn_to_entry.get_scoped(frn, slot as u32) == Some(idx) {
                    let key = findx2_content::doc_key(&volume_key_for(&vol.volume_id, slot), frn);
                    keys.push(key);
                    rev.insert(key, idx);
                    break;
                }
            }
            if keys.len() >= cap.max(1) {
                break;
            }
        }
        (keys, rev)
    };
    cidx.flags_for_keys(&keys, cap)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, flags)| rev.remove(&k).map(|idx| (idx, flags)))
        .collect()
}

/// 全窗口摘要（AnyTXT 式编号命中列表用）：单 entry 全窗一次回读。
/// 返回 `(Vec<(实际窗口号, html)>, 全文匹配点总数)`；`cap` 截断返回个数。
pub(crate) fn snippets_all_for(
    engine: &SearchEngine,
    query: &str,
    entry_index: u32,
    cap: usize,
) -> Option<(Vec<(usize, String)>, usize)> {
    let cidx = hub().lock().ok().and_then(|g| g.index.clone())?;
    let key = {
        let g = engine.index_store();
        let frn = g.frns.get(entry_index as usize).copied()?;
        let mut found = None;
        for (slot, vol) in g.volumes.iter().enumerate() {
            if g.frn_to_entry.get_scoped(frn, slot as u32) == Some(entry_index) {
                found = Some(findx2_content::doc_key(
                    &volume_key_for(&vol.volume_id, slot),
                    frn,
                ));
                break;
            }
        }
        found?
    };
    cidx.all_windows_for_key(query, key, cap.max(1))
        .unwrap_or_default()
}

/// 全文文本预览（命中上下文升级用）：单 entry 一次回读 + 命中 spans。
/// 返回 `(文本, [(起, 止)], 全文匹配点总数, 是否截断)`；超大/失败 → None
///（调用方回退摘要窗展示）。
pub(crate) fn full_text_for(
    engine: &SearchEngine,
    query: &str,
    entry_index: u32,
) -> Option<(String, Vec<[usize; 2]>, u32, bool)> {
    let cidx = hub().lock().ok().and_then(|g| g.index.clone())?;
    let key = {
        let g = engine.index_store();
        let frn = g.frns.get(entry_index as usize).copied()?;
        let mut found = None;
        for (slot, vol) in g.volumes.iter().enumerate() {
            if g.frn_to_entry.get_scoped(frn, slot as u32) == Some(entry_index) {
                found = Some(findx2_content::doc_key(
                    &volume_key_for(&vol.volume_id, slot),
                    frn,
                ));
                break;
            }
        }
        found?
    };
    // 传输上限 256 KiB（与 GUI 预览渲染量级匹配，过长截断明示）。
    let (text, spans, total, truncated) = cidx.full_text_for_key(query, key, 64 << 20).ok()??;
    let spans = spans.into_iter().map(|(a, b)| [a, b]).collect();
    Some((text, spans, total as u32, truncated))
}

fn tmp_build_dir(final_cdir: &Path) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut s = final_cdir.as_os_str().to_owned();
    s.push(format!(".build-{nanos}"));
    PathBuf::from(s)
}

/// 重建断点：每完成一个规划分片（`build_from_plan` 返回时内部已 commit）
/// 就落盘一次。进程被杀 / 断电 / 服务崩溃后，下次重建直接从该分片继续，
/// 最多重做 `plan_chunk()` 条规划项，而不是从 0 再扫 200 多万条。
///
/// 只有文件索引 build id、schema 版本、条目数、scope 全部一致时才复用；
/// 连续失败 3 次也丢弃断点，避免卡死在同一个坏分片。
#[derive(Clone)]
struct BuildResume {
    build_id: String,
    schema: u32,
    scope: String,
    /// 构建阶段（0 = 文档优先，1 = 代码/数据）。旧断点无该字段时按 0 继续。
    phase: u8,
    start: usize,
    entry_total: usize,
    attempts: u32,
    tmp: String,
    st: findx2_content::BuildStats,
    /// `start` 是整轮全局物理序列表中的序号（true）还是原始条目下标（false）。
    ordered: bool,
}

fn path_with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// 内容索引位置的边车文件路径（content_dir_for 读它）。
fn content_dir_pointer_path(index_bin: &std::path::Path) -> PathBuf {
    path_with_suffix(index_bin, ".content-dir")
}

/// 启动全量构建前索引卷所需余量：v6 一代快照实测约 1.6 GB，再给段合并/WAL 留余量。
pub(crate) const MIN_INDEX_VOLUME_FREE_BYTES: u64 = 3 * 1024 * 1024 * 1024;
/// 启动全量构建前内容索引目标卷最低余量（与运行期间的 2 GB 守卫一致）。
pub(crate) const MIN_CONTENT_VOLUME_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// 启动前空间守卫纯函数（便于单测）；`None` 表示无法探测，保持放行。
fn check_build_volume_space(
    free: Option<u64>,
    path: &Path,
    min_free: u64,
    label: &str,
) -> Result<(), String> {
    if let Some(free) = free {
        if free < min_free {
            return Err(format!(
                "{label}（{} 剩 {:.1} GB，需 ≥{:.0} GB）。请先释放该卷空间后再开始构建",
                path.display(),
                free as f64 / 1073741824.0,
                min_free as f64 / 1073741824.0,
            ));
        }
    }
    Ok(())
}

/// 内容索引目标卷的可用空间（目录可能还没建，向上找到已存在的祖先）。
fn free_bytes_for(p: &Path) -> Option<u64> {
    for a in p.ancestors() {
        if a.as_os_str().is_empty() {
            break;
        }
        if a.exists() {
            #[cfg(windows)]
            {
                return findx2_windows::free_bytes(a);
            }
            #[cfg(not(windows))]
            {
                let _ = a;
                return None;
            }
        }
    }
    None
}

fn resume_path(final_cdir: &Path) -> PathBuf {
    let mut s = final_cdir.as_os_str().to_owned();
    s.push(".resume");
    PathBuf::from(s)
}

fn resume_tail_path(final_cdir: &Path) -> PathBuf {
    let mut s = final_cdir.as_os_str().to_owned();
    s.push(".resume-tail.json");
    PathBuf::from(s)
}

/// 阶段收尾的大文件积压队列断点：分片断点只记 `start`，积压项没有进入
/// 有序列表末尾之前就崩溃的话会随进程丢失；单独落 JSON 以便续建时补做。
fn save_resume_tail(final_cdir: &Path, items: &[findx2_content::PlanItem]) {
    let path = resume_tail_path(final_cdir);
    if items.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    let Ok(body) = serde_json::to_vec(items) else {
        return;
    };
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn load_resume_tail(final_cdir: &Path) -> Vec<findx2_content::PlanItem> {
    std::fs::read(resume_tail_path(final_cdir))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn large_tail_chunk_size(extract_threads: usize) -> usize {
    extract_threads.saturating_mul(2).clamp(16, 64)
}

fn scope_name(scope: BuildScope) -> &'static str {
    match scope {
        BuildScope::All => "all",
        BuildScope::Ocr => "ocr",
    }
}

fn read_build_id(index_bin: &Path) -> String {
    let mut p = index_bin.as_os_str().to_owned();
    p.push(".build-id");
    std::fs::read_to_string(PathBuf::from(p))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn save_resume(final_cdir: &Path, r: &BuildResume) {
    let st = &r.st;
    let body = format!(
        "build_id={}\nschema={}\nscope={}\nphase={}\nstart={}\nentry_total={}\nattempts={}\ntmp={}\nordered={}\nscanned={}\nextracted={}\nskipped={}\nmissing={}\nfailed={}\nbytes={}\ndocs={}\nencrypted={}\nrights_managed={}\nneeds_ocr={}\ntoo_large={}\ndamaged={}\npartial={}\nocr_docs={}\nocr_images={}\n",
        r.build_id,
        r.schema,
        r.scope,
        r.phase,
        r.start,
        r.entry_total,
        r.attempts,
        r.tmp,
        if r.ordered { 1 } else { 0 },
        st.scanned,
        st.extracted,
        st.skipped,
        st.missing,
        st.failed,
        st.bytes,
        st.docs,
        st.encrypted,
        st.rights_managed,
        st.needs_ocr,
        st.too_large,
        st.damaged,
        st.partial,
        st.ocr_docs,
        st.ocr_images,
    );
    let path = resume_path(final_cdir);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// 内容索引耗时日志（`ProgramData\FindX\content-timing.log`）。
///
/// 服务的 stderr 没有接收方（关键节点走 `svc_log`），`progress!` 输出会凭空蒸发；
/// 一轮几十分钟的构建跑完不留证据，就只能靠猜。这个文件是构建性能的唯一账本。
fn lcn_cache_path(letter: u8) -> Option<std::path::PathBuf> {
    let pd = std::env::var_os("ProgramData")?;
    Some(
        std::path::Path::new(&pd)
            .join("FindX")
            .join(format!("lcn-cache-{}.bin", letter as char)),
    )
}

/// 卷内「FRN → 卷内簇号」表，带磁盘缓存。
///
/// 为什么要缓存：建表要整卷顺序读一遍 `$MFT`，本机实测 C: 424 万条/171s、
/// D: 255 万条/515s、E: 72 万条/127s——一次全量构建光建表就 7 分钟往上。
/// 而按物理位置排序只是启发式优化（实测只在同目录多文件时拿到轻微收益），
/// 用 7 分钟换这点收益不划算。表落盘后 30 天内直接复用（秒级）。
///
/// 不校验索引代数：位置错位只会让排序不那么优，不影响任何正确性。
///
/// `allow_build=false` 且无缓存时返回 `Ok(None)` —— 调用方整卷退回路径序。
fn lcn_map_cached(
    letter: u8,
    allow_build: bool,
) -> Result<Option<(HashMap<u64, u64>, bool)>, findx2_core::Error> {
    const MAGIC: &[u8; 8] = b"FXLNMAP1";
    if let Some(p) = lcn_cache_path(letter) {
        if let Ok(md) = std::fs::metadata(&p) {
            let fresh = md
                .modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .map(|d| d.as_secs() < 30 * 86400)
                .unwrap_or(false);
            if fresh {
                if let Ok(bytes) = std::fs::read(&p) {
                    if bytes.len() > 16 && &bytes[0..8] == MAGIC {
                        let n = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
                        if bytes.len() == 16 + n * 16 {
                            let mut h = HashMap::with_capacity(n);
                            for i in 0..n {
                                let off = 16 + i * 16;
                                let frn =
                                    u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
                                let lcn = u64::from_le_bytes(
                                    bytes[off + 8..off + 16].try_into().unwrap(),
                                );
                                h.insert(frn, lcn);
                            }
                            if !h.is_empty() {
                                return Ok(Some((h, true)));
                            }
                        }
                    }
                }
            }
        }
    }

    if !allow_build {
        return Ok(None);
    }

    // 物理簇序排序是 Windows NTFS 的优化（读 $MFT 建表），其他平台整卷退回路径序。
    #[cfg(not(windows))]
    {
        let _ = letter;
        return Ok(None);
    }

    #[cfg(windows)]
    {
        let v = findx2_windows::file_lcn_map(&format!("{}:\\", letter as char))?;
        let mut h = HashMap::with_capacity(v.len());
        for (frn, lcn) in &v {
            h.insert(*frn, *lcn);
        }
        if let Some(p) = lcn_cache_path(letter) {
            use std::io::Write;
            if let Ok(f) = std::fs::File::create(&p) {
                let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
                let _ = w.write_all(MAGIC);
                let _ = w.write_all(&(v.len() as u64).to_le_bytes());
                for (frn, lcn) in &v {
                    let _ = w.write_all(&frn.to_le_bytes());
                    let _ = w.write_all(&lcn.to_le_bytes());
                }
                let _ = w.flush();
            }
        }
        Ok(Some((h, false)))
    }
}

fn mft_data_cache_path(letter: u8) -> Option<std::path::PathBuf> {
    let dir = match std::env::var_os("FINDX_MFT_DATA_CACHE_DIR") {
        Some(d) if !d.is_empty() => std::path::PathBuf::from(d),
        _ => std::path::Path::new(&std::env::var_os("ProgramData")?).join("FindX"),
    };
    Some(dir.join(format!("mft-data-{}.bin", letter as char)))
}

/// 环境开关布尔语义：未设置 / 空 / 0 / false / off / no 视为关闭，其余视为开启。
/// 避免 `FINDX_MFT_DATA_FORCE=0` 仍强制重建缓存。
fn env_flag_enabled(v: Option<&str>) -> bool {
    match v.map(str::trim) {
        None => false,
        Some(s) if s.is_empty() => false,
        Some(s) => !matches!(
            s.to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
    }
}

fn mft_data_force_enabled() -> bool {
    env_flag_enabled(std::env::var("FINDX_MFT_DATA_FORCE").ok().as_deref())
}

#[cfg(windows)]
fn mft_data_cache_reusable(root: &str, path: &Path) -> bool {
    let Ok(md) = std::fs::metadata(path) else {
        return false;
    };
    let fresh = md
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map(|d| d.as_secs() < findx2_windows::MFT_DATA_CACHE_TTL_SECS)
        .unwrap_or(false);
    if !fresh {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    // 只解析 64B 头校验文件长度与 USN 水位，不把几十 MB 缓存完整解码分配。
    let Ok(header) = findx2_windows::decode_mft_data_cache_header(&bytes) else {
        return false;
    };
    if header.entries == 0 || header.expected_len() != Some(bytes.len()) {
        return false;
    }
    let Ok((id, first, next)) = findx2_windows::query_journal_state(root) else {
        return false;
    };
    // 与 BulkReader 加载侧共用同一判定（journal id/水位范围/256MiB 增量上限），
    // 之后的写入由加载时读取 USN 增量按 FRN 标脏回退，无需整表重扫。
    findx2_windows::mft_cache_usn_reusable(header.usn_journal_id, header.usn_next, id, first, next)
}

#[cfg(not(windows))]
fn mft_data_cache_reusable(_root: &str, _path: &Path) -> bool {
    false
}

#[cfg(windows)]
fn mft_data_cache_disabled() -> bool {
    findx2_windows::mft_data_cache_env_disabled(
        std::env::var("FINDX_MFT_RAW").ok().as_deref(),
        env_flag_enabled(std::env::var("FINDX_NO_MFT_DATA_CACHE").ok().as_deref()),
    )
}

#[cfg(not(windows))]
fn mft_data_cache_disabled() -> bool {
    false
}

fn mft_data_cache_needs_build(letter: u8) -> bool {
    if mft_data_cache_disabled() {
        return false;
    }
    let root = format!("{}:\\", letter as char);
    let Some(path) = mft_data_cache_path(letter) else {
        return false;
    };
    mft_data_force_enabled() || !mft_data_cache_reusable(&root, &path)
}

/// 在整轮构建开始前，为每个卷的候选 FRN 准备 `$MFT` 记录级 `$DATA` 缓存。
/// 需管理员/SYSTEM（生产服务是 LocalSystem）；失败只记日志并继续旧路径。
fn ensure_mft_data_cache(
    letter: u8,
    p0: &[findx2_content::PlanOrderEntry],
    p1: &[findx2_content::PlanOrderEntry],
) {
    #[cfg(not(windows))]
    {
        let _ = (letter, p0, p1);
    }
    #[cfg(windows)]
    {
        if mft_data_cache_disabled() {
            return;
        }
        let root = format!("{}:\\", letter as char);
        let path = match mft_data_cache_path(letter) {
            Some(p) => p,
            None => return,
        };
        let force = mft_data_force_enabled();
        if !force && mft_data_cache_reusable(&root, &path) {
            append_content_timing(&format!(
                "[{}] MFT DATA 缓存 {}: 复用（USN 水位一致）\n",
                chrono::Local::now().format("%H:%M:%S%.3f"),
                path.display(),
            ));
            return;
        }
        let mut wanted: HashSet<u64> = HashSet::with_capacity(p0.len() / 2 + p1.len() / 2);
        for e in p0.iter().chain(p1.iter()) {
            if e.volume == letter && e.frn != 0 {
                wanted.insert(e.frn);
            }
        }
        if wanted.is_empty() {
            return;
        }
        let t0 = std::time::Instant::now();
        match findx2_windows::write_mft_data_cache(&root, &wanted, &path) {
            Ok(n) => append_content_timing(&format!(
                "[{}] MFT DATA 缓存 {root}: {n}/{} 候选 · {:.1}s · {}\n",
                chrono::Local::now().format("%H:%M:%S%.3f"),
                wanted.len(),
                t0.elapsed().as_secs_f64(),
                path.display(),
            )),
            Err(e) => append_content_timing(&format!(
                "[{}] MFT DATA 缓存 {root} 跳过（{e}），继续旧句柄路径\n",
                chrono::Local::now().format("%H:%M:%S%.3f"),
            )),
        }
    }
}

fn append_content_timing(line: &str) {
    let Ok(pd) = std::env::var("ProgramData") else {
        return;
    };
    let path = std::path::Path::new(&pd)
        .join("FindX")
        .join("content-timing.log");
    // 全量构建每个分片都会写计时行；长期多次构建后同样需要大小上限。
    let _ = crate::log_file::append_line_rotating(&path, line, 8 << 20);
}

/// 全文重抽完成的世代标记：只有「本轮确实把正文全抽过一遍」的库，才允许
/// 后续重建从它复用正文。
///
/// 由来：预热句柄曾按「批内下标」而不是「分片 + 下标」入表，预取的下一片会覆盖
/// 当前片同下标的句柄，抽取于是串档——生产库里有一批文档的正文属于别的文件。
/// 这种库不能当复用源，否则污染会被一轮轮复制下去；宁可先慢一轮，也不要错查。
const EXTRACTOR_EPOCH: u32 = 2;

fn full_extract_marker_path(final_cdir: &Path) -> PathBuf {
    final_cdir.join("full-extract.txt")
}

/// 标记本轮把正文全抽过一遍（epoch 与抽取代际绑定）。
fn mark_full_extract(final_cdir: &Path, docs: u64) {
    let body = format!("epoch={EXTRACTOR_EPOCH}\ndocs={docs}\n");
    if let Err(e) = std::fs::write(full_extract_marker_path(final_cdir), body) {
        tracing::warn!("写全抽标记失败（下次重建会退化成全抽，不影响正确性）：{e}");
    }
}

/// 这个库是否由「抽取代际一致的全抽」产出，可作为复用源。
fn store_is_clean_for_reuse(final_cdir: &Path) -> bool {
    let Ok(txt) = std::fs::read_to_string(full_extract_marker_path(final_cdir)) else {
        return false;
    };
    txt.lines().any(|l| {
        l.trim()
            .strip_prefix("epoch=")
            .and_then(|v| v.trim().parse::<u32>().ok())
            == Some(EXTRACTOR_EPOCH)
    })
}

fn load_resume(final_cdir: &Path) -> Option<BuildResume> {
    let txt = std::fs::read_to_string(resume_path(final_cdir)).ok()?;
    let mut map: HashMap<&str, &str> = HashMap::new();
    for line in txt.lines() {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim(), v.trim());
        }
    }
    let num = |k: &str| -> u64 { map.get(k).and_then(|v| v.parse().ok()).unwrap_or(0) };
    let st = findx2_content::BuildStats {
        scanned: num("scanned"),
        extracted: num("extracted"),
        skipped: num("skipped"),
        missing: num("missing"),
        failed: num("failed"),
        bytes: num("bytes"),
        docs: num("docs"),
        encrypted: num("encrypted"),
        rights_managed: num("rights_managed"),
        needs_ocr: num("needs_ocr"),
        too_large: num("too_large"),
        damaged: num("damaged"),
        partial: num("partial"),
        ocr_docs: num("ocr_docs"),
        ocr_images: num("ocr_images"),
        failed_samples: Vec::new(),
        // 阶段计时不进断点文件：它们是本次运行的诊断数据，续建后重新累计即可。
        ..Default::default()
    };
    Some(BuildResume {
        build_id: map.get("build_id")?.to_string(),
        schema: num("schema") as u32,
        scope: map.get("scope")?.to_string(),
        phase: num("phase").min(1) as u8,
        start: num("start") as usize,
        entry_total: num("entry_total") as usize,
        attempts: num("attempts") as u32,
        tmp: map.get("tmp")?.to_string(),
        st,
        ordered: num("ordered") != 0,
    })
}

fn clear_resume(final_cdir: &Path) {
    let _ = std::fs::remove_file(resume_path(final_cdir));
    let _ = std::fs::remove_file(resume_tail_path(final_cdir));
}

/// 清掉遗留的 `<content>.build-*` 临时目录（崩溃/取消留下的半成品）。
fn sweep_stale_build_dirs(final_cdir: &Path, keep: Option<&Path>) {
    let Some(parent) = final_cdir.parent() else {
        return;
    };
    let Some(name) = final_cdir.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let prefix = format!("{name}.build-");
    let Ok(rd) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        let fname = entry.file_name();
        let Some(fname) = fname.to_str() else {
            continue;
        };
        if fname.starts_with(&prefix) && keep != Some(p.as_path()) {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

/// 卸掉当前挂着的旧内容库：停增量 worker + 交出 index/aux 的 Arc。
///
/// 发布新库前必须调用。Windows 上 `rename` 一个目录时，只要目录里还有打开的
/// 句柄就报 `os error 5 拒绝访问`，而 `Manager::index` / `aux_*` 正是旧库的
/// 打开者（倒排 mmap + docstore 文件句柄）。返回值由调用方 drop——Arc 的
/// 最后一个引用消失后句柄才真正关闭。
type Detached = (
    Option<Arc<findx2_content::ContentIndex>>,
    Option<Arc<findx2_content::ContentIndex>>,
    Option<Arc<findx2_content::ContentIndex>>,
);

fn detach_content() -> Detached {
    let Ok(mut g) = hub().lock() else {
        return (None, None, None);
    };
    // 先关增量入口：worker 收到通道关闭后会退出循环，它手里的 Arc 随之释放。
    let _ = g.tx.take();
    (g.index.take(), g.aux_ini.take(), g.aux_full.take())
}

/// 发布失败时把磁盘上的旧库重新挂回去（发布前被 `detach_content` 卸过）。
/// 返回 false 表示旧库也打不开了，调用方应把状态记为 Failed。
fn reattach_content(index_bin: &Path) -> bool {
    let Some(c) = findx2_content::open_if_exists(index_bin) else {
        return false;
    };
    let c = Arc::new(c);
    let _ = c.reopen_writer();
    let (ai, af) = findx2_content::open_aux(index_bin);
    let Ok(mut g) = hub().lock() else {
        return false;
    };
    g.docs = c.num_docs();
    g.index = Some(c);
    g.aux_ini = ai.map(Arc::new);
    g.aux_full = af.map(Arc::new);
    true
}

/// Windows 目录改名会被「仍打开着的 mmap/搜索句柄」短暂拒绝（os error 5/32）。
/// 「边建边搜」后，查询侧可能正拿着临时构建目录的只读句柄；发布前已阻止新查询
/// 再打开它，但已在途的查询要几十~几百毫秒才释放，所以目录改名必须退避重试。
/// `NotFound` 等确定性错误立即返回，避免拖慢失败路径。
fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let retryable = |e: &std::io::Error| -> bool {
        if e.kind() == std::io::ErrorKind::NotFound {
            return false;
        }
        #[cfg(windows)]
        {
            matches!(e.raw_os_error(), Some(5) | Some(32) | Some(33))
                || e.kind() == std::io::ErrorKind::PermissionDenied
        }
        #[cfg(not(windows))]
        {
            let _ = e;
            false
        }
    };
    for attempt in 0..20u64 {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if retryable(&e) && attempt < 19 => {
                std::thread::sleep(std::time::Duration::from_millis(50 + attempt * 50));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// 原子 promote：`final → backup` → `tmp → final`。
///
/// 旧目录是旧 Tantivy 索引时，`backup` 使用稳定名字 `<content>.tantivy-backup`
/// 且成功后保留（含其拼音辅库），供 `findx2 content-index-rollback` 回退；
/// 旧目录本来就是轻量索引时沿用一次性时间戳 backup，成功后删除。
///
/// Windows 下只要旧目录里还有**任何**打开的句柄（本进程的 mmap / docstore
/// 文件，或一次正在进行的搜索），目录 rename 就返回 `os error 5 拒绝访问`。
/// 调用方会先卸掉自己持有的旧库引用（见 `detach_content`），但并发搜索可能
/// 还短暂持着 Arc，所以这里退避重试而不是一次就放弃——实测不重试时，每次
/// 全量构建都发布失败，只能人工停服务改目录名。
fn promote_dir(tmp: &Path, fin: &Path) -> Result<(), String> {
    if !fin.exists() {
        return rename_retry(tmp, fin).map_err(|e| format!("发布内容索引失败：{e}"));
    }
    let legacy = findx2_content::is_legacy_tantivy_dir(fin);
    let bak = if legacy {
        let bak = findx2_content::legacy_content_backup_dir(fin);
        // 重复迁移：清掉上一份旧备份（含其同级辅库）再放入当前旧 Tantivy。
        if bak.exists() {
            std::fs::remove_dir_all(&bak).map_err(|e| format!("清理旧 Tantivy 备份失败：{e}"))?;
        }
        for suffix in [
            findx2_content::AUX_INITIALS_SUFFIX,
            findx2_content::AUX_FULL_SUFFIX,
        ] {
            let stale = path_with_suffix(&bak, suffix);
            if stale.exists() {
                std::fs::remove_dir_all(&stale)
                    .map_err(|e| format!("清理旧 Tantivy 辅库备份失败：{e}"))?;
            }
        }
        bak
    } else {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        path_with_suffix(fin, &format!(".backup-{nanos}"))
    };
    let mut last_err = String::new();
    let mut moved = false;
    for attempt in 0..12u64 {
        match std::fs::rename(fin, &bak) {
            Ok(()) => {
                moved = true;
                if attempt > 0 {
                    append_content_timing(&format!(
                        "[{}] 旧索引移出重试 {} 次后成功\n",
                        chrono::Local::now().format("%H:%M:%S%.3f"),
                        attempt
                    ));
                }
                break;
            }
            Err(e) => {
                last_err = format!("旧索引移出失败（可能有搜索正在进行）：{e}");
                // 句柄通常在几十毫秒内释放（搜索结束/worker 退出）；退避到约 7 秒。
                std::thread::sleep(std::time::Duration::from_millis(100 + attempt * 100));
            }
        }
    }
    if !moved {
        return Err(last_err);
    }
    match rename_retry(tmp, fin) {
        Ok(()) => {
            if legacy {
                // 旧 Tantivy 辅库位于内容目录同级（<content>.pinyin-*），一并挪到备份旁边，
                // 防止稍后的轻量辅库 rebuild 删除它们；回退时再搬回来。
                for suffix in [
                    findx2_content::AUX_INITIALS_SUFFIX,
                    findx2_content::AUX_FULL_SUFFIX,
                ] {
                    let from = path_with_suffix(fin, suffix);
                    if from.exists() {
                        let to = path_with_suffix(&bak, suffix);
                        let _ = std::fs::rename(&from, &to);
                    }
                }
            } else {
                let _ = std::fs::remove_dir_all(&bak);
            }
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::rename(&bak, fin);
            Err(format!("新索引就位失败，已恢复旧索引：{e}"))
        }
    }
}

/// 发布兜底：旧目录 rename 不掉时，把新库搬到一个全新目录并改写指针。
///
/// Windows 上只要旧库目录里还有任何一个句柄——并发搜索临时 clone 的 Arc、
/// 正在收尾的增量 worker、甚至杀毒软件的扫描句柄——`rename(旧目录)` 就会
/// 一直返回 `os error 5 拒绝访问`，退避重试再久也没用。
///
/// 那就干脆不碰旧目录：新库改名 → `<index>.content-dir` 指向新名字 → 调用方
/// 按指针重新打开。旧目录原样留在盘上，由下一次启动的清理逻辑回收。
/// 全程只 rename 我们自己刚建好、writer 已关闭的目录，成功率接近 100%。
fn promote_side(index_bin: &Path, tmp: &Path) -> Result<std::path::PathBuf, String> {
    let parent = tmp.parent().ok_or("新建目录没有父目录")?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let target = parent.join(format!("content-{nanos}"));
    rename_retry(tmp, &target).map_err(|e| format!("新索引换名失败：{e}"))?;

    let mut side = index_bin.as_os_str().to_owned();
    side.push(".content-dir");
    let side = std::path::PathBuf::from(side);
    let old = std::fs::read_to_string(&side).ok();
    if let Err(e) = std::fs::write(&side, format!("{}\n", target.display())) {
        // 指针写不进去就别留半成品：改名回退，指针恢复原样。
        let _ = std::fs::rename(&target, tmp);
        if let Some(o) = old {
            let _ = std::fs::write(&side, o);
        }
        return Err(format!("写内容索引指针失败：{e}"));
    }
    Ok(target)
}

/// 一轮「重建」该怎么跑（纯函数，便于单测）。
///
/// 返回 `(resync, use_tmp, need_rebuild)`：
/// - `resync`：旧库在、抽取代际一致 → **打开旧库只打补丁**，未变文档整篇跳过。
/// - `use_tmp`：是否写临时目录再 promote。resync 直接写现库，所以为 false。
/// - `need_rebuild`：是否清库从零来。resync 时必须为 false，
///   否则 `ContentBuilder::open` 会把旧库 `remove_dir_all`，后面「跳过未变文档」
///   就变成静默丢文档。
fn decide_rebuild_mode(
    rebuild: bool,
    has_store: bool,
    clean_for_reuse: bool,
) -> (bool, bool, bool) {
    let resync = rebuild && has_store && clean_for_reuse;
    let use_tmp = (rebuild && !resync) || !has_store;
    let need_rebuild = use_tmp && !resync;
    (resync, use_tmp, need_rebuild)
}

#[cfg(test)]
mod rebuild_mode_tests {
    use super::decide_rebuild_mode;

    #[test]
    fn fresh_store_needs_full_build_even_without_rebuild() {
        // 没有库：不管是不是"重建"，都得从零写，且走 tmp + promote。
        assert_eq!(decide_rebuild_mode(true, false, true), (false, true, true));
        assert_eq!(decide_rebuild_mode(false, false, true), (false, true, true));
    }

    #[test]
    fn rebuild_on_clean_store_becomes_resync() {
        // 库在 + 抽取代际一致 → resync：不写 tmp、不清库。
        assert_eq!(decide_rebuild_mode(true, true, true), (true, false, false));
    }

    #[test]
    fn rebuild_on_dirty_store_stays_full_rebuild() {
        // 旧库抽取代际不符（或来自 Tantivy）：宁可全量重抽，也不拿污染库打补丁。
        assert_eq!(decide_rebuild_mode(true, true, false), (false, true, true));
    }

    #[test]
    fn incremental_append_touches_store_in_place() {
        // 普通增量：直接写现库，不清库、不 promote。
        assert_eq!(
            decide_rebuild_mode(false, true, true),
            (false, false, false)
        );
        assert_eq!(
            decide_rebuild_mode(false, true, false),
            (false, false, false)
        );
    }

    #[test]
    fn aux_rebuild_skipped_only_when_store_untouched_and_aux_present() {
        use super::should_skip_aux_rebuild as skip;
        // 原地补丁、无新入库、无删除对账、双侧辅库非空 → 可以跳过（resync 常态）。
        assert!(skip(false, 0, 0, 273_442, 273_442));
        // 全量 tmp 发布必须重建。
        assert!(!skip(true, 0, 0, 273_442, 273_442));
        // 有任何文档入库/删除都必须重建。
        assert!(!skip(false, 1, 0, 273_442, 273_442));
        assert!(!skip(false, 0, 1, 273_442, 273_442));
        // 辅库缺失/为空（上次失败或未建）不能当作可用保留。
        assert!(!skip(false, 0, 0, 0, 273_442));
        assert!(!skip(false, 0, 0, 273_442, 0));
    }
}

fn run_build(
    engine: Arc<SearchEngine>,
    index_bin: PathBuf,
    rebuild: bool,
    prev: Option<Arc<findx2_content::ContentIndex>>,
    cancel_flag: Arc<AtomicBool>,
    scope: BuildScope,
) {
    // 发布兜底（promote_side）成功后这里会被改写成新目录名，后面的拼音辅库、
    // 断点清理都跟着走新目录，所以必须是 mut。
    let mut final_cdir = findx2_content::content_dir_for(&index_bin);
    let build_epoch = hub()
        .lock()
        .ok()
        .and_then(|g| g.build.as_ref().map(|b| b.epoch))
        .unwrap_or(0);
    let entry_len = engine.index_store().entries.len();
    // 复用追加可直接写 final（增量 worker 已停，无 writer 冲突）；
    // 重建/新建走 tmp + promote，旧索引构建期间照常服务。
    //
    // 【resync】库已存在且抽取代际没变时，「重建」不再从零写一份新库，而是
    // **打开旧库只打补丁**（WinShun 语义：只增量，从不整库重写）。
    // 实测依据（2026-12-29 第四轮，1,073,968 篇）：从零重建里「未变文档也要
    // 解压→重新编码→写回」占了主体 1,784.6s（线程累计），尾段 2,180 个大文件
    // 更是吃掉 3,002s（整轮 80.6min 的 62%）；而这些文档一个字都没变。
    // resync 把它们整篇跳过：不抽、不搬、不写。
    // 删除仍交给增量跟随（USN delete → delete_by_frn）这条已经在生产跑通的路径，
    // 本函数不新增"删档"逻辑——在重建路径上凭计划集合删文档，漏收集一处就是误删。
    let has_store = final_cdir.join("meta.json").is_file();
    let (resync, use_tmp, need_rebuild) =
        decide_rebuild_mode(rebuild, has_store, store_is_clean_for_reuse(&final_cdir));
    // 增量复用开关：追加构建（写既有目录）跳过没变的文档；重建（tmp + promote）
    // 不跳过，但会把没变文档的正文从旧库搬过来（见 `set_reuse_source`）——重建
    // 语义仍是「从零写一份新库」，只是不再把 95% 的时间花在重解析同一批 PDF 上。
    // `FINDX_CONTENT_REUSE_UNCHANGED=0` 用来做同条件 A/B，默认开。
    let reuse_enabled = !matches!(
        std::env::var("FINDX_CONTENT_REUSE_UNCHANGED")
            .as_deref()
            .map(str::trim),
        Ok("0") | Ok("off") | Ok("false")
    );
    let reuse_unchanged = !use_tmp && scope == BuildScope::All && reuse_enabled;
    // 上次重建没跑完（进程被杀 / 断电 / 服务崩溃 / 构建报错）时接着跑：
    // 断点里的分片偏移可复用（entry 下标只追加不移动），要求文件索引 build id、
    // schema、条目数、scope 全部一致，否则当过期断点丢弃。
    let mut resume = if use_tmp {
        load_resume(&final_cdir).filter(|r| {
            r.attempts < 3
                && r.entry_total == entry_len
                && r.schema == SCHEMA_VERSION
                && r.scope == scope_name(scope)
                && r.build_id == read_build_id(&index_bin)
                && Path::new(&r.tmp).join("meta.json").is_file()
        })
    } else {
        None
    };
    if let Some(r) = &resume {
        tracing::info!(
            "内容索引重建断点续建：从 {} / {} 条继续（已完成第 {} 次尝试）",
            r.start,
            r.entry_total,
            r.attempts
        );
    }
    let cdir = if let Some(r) = &resume {
        PathBuf::from(&r.tmp)
    } else if use_tmp {
        tmp_build_dir(&final_cdir)
    } else {
        final_cdir.clone()
    };
    if use_tmp && resume.is_none() {
        if cdir.exists() {
            let _ = std::fs::remove_dir_all(&cdir);
        }
        // 之前崩溃/失败留下的半成品临时目录：全新重建时一并清掉。
        sweep_stale_build_dirs(&final_cdir, Some(cdir.as_path()));
    }
    {
        let mut g = match hub().lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if !build_current(&g, build_epoch) {
            return;
        }
        if let Some(b) = g.build.as_mut() {
            b.entry_total = entry_len as u64 * (if scope == BuildScope::All { 2 } else { 1 });
        }
        // 告知查询侧：只有 tmp 构建才去读 `.build-*` 里已提交的段；
        // 原地 resync/追加的旧句柄自己 reload 就能看到新段。
        g.build_tmp = if use_tmp { Some(cdir.clone()) } else { None };
    }
    let (vols, policy) = {
        let g = engine.index_store();
        (
            findx2_content::build_vols(&g),
            findx2_content::compiled_policy_for_store(&g),
        )
    };
    let mut st = resume.as_ref().map(|r| r.st.clone()).unwrap_or_default();
    let attempt = resume.as_ref().map(|r| r.attempts + 1).unwrap_or(1);
    // 整轮最后一刻是否做终局段合并（把所有段并成一段，查询最省）。
    let mut want_optimize = false;
    let mut lcn_hit_logged = false;
    let mut result: Result<u64, findx2_content::Error> = Ok(0);
    // ── 物理顺序（LCN）排序表 ─────────────────────────────────────────────
    // 机械盘上按路径序只能拿到一半的顺序读收益（E: 随机 55 MB/s / 路径序 85 /
    // 纯顺序 177），按「卷内首个簇序号」排才是真顺序读。建表要整卷顺序读一遍
    // $MFT（E: 约 1.1GB / 8 个 extent），失败（无卷句柄、非 NTFS）就整卷退回路径序。
    // 关掉：设置 FINDX_NO_LCN_ORDER=1。
    // 建表成本实测三卷合计 813s（纯 IO 瓶颈），而排序收益上限 20%，全量构建只有
    // 30 分钟，所以默认**不建表**（详见 lcn_map_cached 注释）：只有位置表缓存已
    // 存在时才用物理序，否则整卷按路径序。要一次性建表并落盘：FINDX_LCN_ORDER=1。
    let want_disk_order = resume.is_none() && (rebuild || use_tmp);
    let lcn_tables: std::collections::HashMap<u8, std::collections::HashMap<u64, u64>> = {
        let mut m: std::collections::HashMap<u8, std::collections::HashMap<u64, u64>> =
            std::collections::HashMap::new();
        if want_disk_order && std::env::var("FINDX_NO_LCN_ORDER").is_err() {
            let mut seen = std::collections::HashSet::new();
            for (root, _key) in &vols {
                let Some(c) = root.chars().next() else {
                    continue;
                };
                let letter = c.to_ascii_uppercase() as u8;
                if !seen.insert(letter) {
                    continue;
                }
                let root_s = format!("{}:\\", letter as char);
                let t0 = std::time::Instant::now();
                // 建表要整卷顺序读一遍 $MFT：本机实测 C: 424 万条/171s、D: 255 万/515s、
                // E: 72 万/127s，三卷合计 **813s（13.5 分钟）**，而且是纯 IO 瓶颈
                // （并行解析期间进程 CPU 占用为 0）。而按物理位置排序只是启发式优化，
                // 实测最多省 10–20% 的读时间。全量构建本身约 30 分钟 → 排序要回本得省
                // 43%，数学上不可能。所以：**默认不建表**，只有缓存已存在（秒级读入）
                // 或显式 FINDX_LCN_ORDER=1 时才用物理序。
                let allow_build = std::env::var("FINDX_LCN_ORDER").is_ok();
                match lcn_map_cached(letter, allow_build) {
                    Ok(Some((h, from_cache))) => {
                        append_content_timing(&format!(
                            "[{}] LCN 建表 {root_s}: {} 个文件有物理位置 · {:.1}s{}\n",
                            chrono::Local::now().format("%H:%M:%S%.3f"),
                            h.len(),
                            t0.elapsed().as_secs_f64(),
                            if from_cache { "（缓存）" } else { "" },
                        ));
                        m.insert(letter, h);
                    }
                    Ok(None) => append_content_timing(&format!(
                        "[{}] LCN 位置表 {root_s}: 无缓存，按路径序（要建表设 FINDX_LCN_ORDER=1）\n",
                        chrono::Local::now().format("%H:%M:%S%.3f"),
                    )),
                    Err(e) => append_content_timing(&format!(
                        "[{}] LCN 建表 {root_s} 跳过（{e}），该卷按路径序\n",
                        chrono::Local::now().format("%H:%M:%S%.3f"),
                    )),
                }
            }
        }
        m
    };
    // ── 整轮全局物理序（LCN） ─────────────────────────────────────────────
    // 只按每个 10 万条分片局部排 LCN 是伪全局序：每个分片都从卷头扫到卷尾，
    // 1,285,699 条候选 = 13 个分片 = 机械盘重复 13 次全盘来回寻道。
    // 这里先用轻量描述符（idx/phase/volume/lcn，不存路径）扫一遍索引，
    // 分阶段做一次真正的全局排序；抽取时再按排序结果按 10 万条切片重建
    // PlanItem。扫描只做过滤/读路径，不触碰文件内容（实测规划本身秒级）。
    let mut order_tables: Option<[Vec<findx2_content::PlanOrderEntry>; 2]> = None;
    let mut mft_letters: Vec<u8> = Vec::new();
    for (root, _) in &vols {
        if let Some(c) = root.chars().next() {
            if c.is_ascii_alphabetic() {
                let letter = c.to_ascii_uppercase() as u8;
                if !mft_letters.contains(&letter) {
                    mft_letters.push(letter);
                }
            }
        }
    }
    mft_letters.sort_unstable();
    let want_global_order = !lcn_tables.is_empty() && scope == BuildScope::All;
    let prep_mft = scope == BuildScope::All
        && mft_letters
            .iter()
            .any(|&letter| mft_data_cache_needs_build(letter));
    // 没有 LCN 表（首次运行/缓存过期）时也照样预生成 MFT `$DATA` 缓存：
    // RawVolume 直读只在缓存存在时生效，不能让它隐式依赖 LCN 位置表。
    if want_global_order || prep_mft {
        if want_global_order && resume.as_ref().is_some_and(|r| !r.ordered) {
            // 旧版断点的 start 是原始条目下标，语义与全局物理序不兼容；
            // 宁可丢掉旧半成品重新按物理序规划，也不能错位跳过文档。
            tracing::info!("旧断点按条目下标记录进度，切换全局物理序后重建规划");
            let _ = std::fs::remove_dir_all(&cdir);
            clear_resume(&final_cdir);
            resume = None;
        }
        let t_ord = std::time::Instant::now();
        let g = engine.index_store();
        let desc =
            findx2_content::plan_order_from_store(&g, &vols, 0, entry_len, &policy, &lcn_tables);
        drop(g);
        let mut p0 = Vec::new();
        let mut p1 = Vec::new();
        for e in desc {
            if e.phase == 0 {
                p0.push(e)
            } else {
                p1.push(e)
            }
        }
        if want_global_order {
            findx2_content::sort_order_entries_by_lcn(&mut p0);
            findx2_content::sort_order_entries_by_lcn(&mut p1);
            append_content_timing(&format!(
                "[{}] 全局物理序规划：阶段0 {} 条 / 阶段1 {} 条 · 耗时 {:.1}s\n",
                chrono::Local::now().format("%H:%M:%S%.3f"),
                p0.len(),
                p1.len(),
                t_ord.elapsed().as_secs_f64(),
            ));
        }
        if prep_mft {
            for &letter in &mft_letters {
                if mft_data_cache_needs_build(letter) {
                    ensure_mft_data_cache(letter, &p0, &p1);
                }
            }
        }
        if want_global_order {
            order_tables = Some([p0, p1]);
        }
    }
    // ── 大小文件双通道 ───────────────────────────────────────────────────
    // 用户要求：不仅要快，而且**不能牺牲收录完整性**。
    // 大文件（>1 MiB）只占候选的 0.4%，却贡献 68% 的字节量，是构建慢的主因；
    // 但它们也是「全文搜索真正要覆盖」的内容，不能截断、不能跳过。
    // 方案：小文件走全速通道先建（分钟级就能搜），大文件进积压队列，
    // 之后用**低并发**通道补建 —— 不抢 IO/CPU，前台使用不受影响，最终全量收录。
    const LARGE_FILE_THRESHOLD: u64 = 1024 * 1024;
    const LARGE_BACKLOG_CAP: usize = 20_000;
    let mut extract_threads = findx2_content::BuildConfig::auto().extract_threads;
    // 元数据补全**确实在跑**时才给回填让路（抽取线程减半）。
    // 只看 `metadata_ready()` 是错的：本机 metadata_ready=false 且回填进度停在
    // 0/1083 万条不动，于是内容构建永远只拿一半线程（12 → 6）。实测抽取线程
    // 是满负荷的（线程累计 6839s vs 6 线程理论上限 6510s），等于长期白丢一半
    // 算力。改用「距最近一次回填进度变化多少秒」判断是否真在跑。
    if !engine.metadata_ready() {
        let backfill_running =
            matches!(engine.backfill_progress_age_secs(), Some(age) if age <= 120);
        if backfill_running {
            extract_threads = (extract_threads / 2).max(2);
        }
    }
    // 大文件通道只用四分之一的抽取线程（至少 2 条），把机器留给用户。
    let low_threads = (extract_threads / 4).max(2);
    // 阶段收尾积压队列不走有序列表下标（分片断点 start 在进入尾段前已到
    // active_len），必须从边车 JSON 恢复；否则尾段中断后续建会跳过整批大文件。
    let mut large_backlog: Vec<findx2_content::PlanItem> = if use_tmp && resume.is_some() {
        let tail = load_resume_tail(&final_cdir);
        if !tail.is_empty() {
            append_content_timing(&format!(
                "[{}] 续建恢复阶段尾积压队列 {} 条\n",
                chrono::Local::now().format("%H:%M:%S%.3f"),
                tail.len(),
            ));
        }
        tail
    } else {
        if use_tmp {
            let _ = std::fs::remove_file(resume_tail_path(&final_cdir));
        }
        Vec::new()
    };
    // 整轮构建共用一个 `ContentBuilder`：writer、抽取线程池只建一次，
    // 中途按「条数或时间」节流 commit，段合并交给后台线程。
    // 旧写法每片都 `build_from_plan`，等于每片重开 writer + commit + 等合并，
    // 实测每片固定成本 6–8s（commit 5.5–8s + 收尾 1–2s），1350 片就是 2 小时。
    // resync 时绝不能 need_rebuild：那会 `remove_dir_all` 把旧库删掉，
    // 后面"跳过未变文档"就变成了静默丢文档。
    let need_rebuild = resume.is_none() && use_tmp && !resync;
    let mut builder = match findx2_content::ContentBuilder::open(&cdir, need_rebuild, &mut st) {
        Ok(b) => Some(b),
        Err(e) => {
            result = Err(e);
            None
        }
    };
    // LCN 位置表命中时 items 已按卷→物理簇号全局排序；批内不能再按大小 LPT
    // 重排，否则 RawVolume 逐文件读 extent 时会把顺序读打回随机寻道。
    if !lcn_tables.is_empty() {
        if let Some(b) = builder.as_mut() {
            b.set_preserve_batch_order(true);
        }
    }
    // 重建（tmp + promote）复用旧库正文：只看 (卷, frn) + (size, mtime) 是否一字不差，
    // 变了一个字节就照旧重新抽取。旧库是 Tantivy 或没有旧库时不启用（退化成全抽）。
    if (use_tmp || resync) && reuse_enabled && scope == BuildScope::All {
        if let (Some(p), Some(b)) = (prev.as_ref(), builder.as_mut()) {
            // 只复用「全抽合格」的库：抽取代际不符（或没有标记）说明那批正文
            // 可能来自有串档 bug 的旧构建，宁可这一轮全抽一遍，也不把污染带下去。
            if store_is_clean_for_reuse(&final_cdir) {
                if p.is_light() {
                    b.set_reuse_source(findx2_content::ReuseSource::new(p.clone()));
                    if resync {
                        // 只打补丁：命中原库且 (size, mtime) 未变 → 整篇跳过。
                        b.set_resync(true);
                        tracing::info!(
                            "内容重建采用 resync（只打补丁）：未变文档整篇跳过，不重写正文"
                        );
                        append_content_timing(&format!(
                            "[{}] 重建语义：resync（打开旧库只打补丁，不重写未变文档）\n",
                            chrono::Local::now().format("%H:%M:%S%.3f"),
                        ));
                    } else {
                        tracing::info!(
                            "内容重建启用正文复用：未变文档不再重新解析，只从旧库搬正文"
                        );
                    }
                }
            } else {
                tracing::info!(
                        "内容重建不使用正文复用：旧库没有「全抽合格」标记（抽取代际 {}），本轮全量重抽并打标记",
                        EXTRACTOR_EPOCH
                    );
            }
        }
    }
    let run = |b: &findx2_content::ContentBuilder,
               batch: &[findx2_content::PlanItem],
               threads: Option<usize>,
               st: &mut findx2_content::BuildStats|
     -> Result<(), findx2_content::Error> {
        // 服务的 stderr 没有接收方（关键节点走 `svc_log`），`progress!` 的输出
        // 在这里会凭空蒸发——耗时数据必须自己落文件，否则一轮几十分钟的构建
        // 跑完什么证据都不剩（实机验证过：日志里 grep 不到任何 content 行）。
        fn log_stage_summary(
            st: &findx2_content::BuildStats,
            mft: findx2_content::bulk::MftRawStats,
            reuse: Option<(u64, u64, f64, f64)>,
            wall_s: f64,
            pool_threads: usize,
        ) {
            let s = |us: u64| us as f64 / 1e6;
            // 并发度 = 线程累计 / 墙钟。这是判断「到底有没有真并行」的唯一硬指标：
            // 旧日志只打线程累计，看起来 1,490s 像很忙，实际墙钟也是 2,419s
            // （并发 ≈1），等于十几条抽取线程常年只有一个在干活。
            let busy = s(st.extract_us);
            let conc = if wall_s > 0.0 { busy / wall_s } else { 0.0 };
            let reuse_txt = match reuse {
                Some((hit, rej, hit_s, miss_s)) => {
                    format!(" · 复用命中 {hit}（{hit_s:.1}s）拒绝 {rej}（{miss_s:.1}s）")
                }
                None => String::new(),
            };
            let line = format!(
                    "[{}] 累计 | 墙钟 {:.1}s · 并发度 {:.2}/{:.0} 线程 · 抽取(线程累计) {:.1}s · stat {:.1}s · 等入库 {:.1}s · 入库 {:.1}s · commit {:.1}s · 开库 {:.2}s · 收尾 {:.2}s · 尾段 {:.2}s | 成功 {} 失败 {} 跳过 {}（含缺失路径 {}）· 删除对账 {} · 未变复用 {}{} | bulk 直读 {} / 回退 {} | MFT raw 命中 {} / 回退 {} · 缓存条目 {} · 启用卷 {}/{}\n",
                    chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
                    wall_s,
                    conc,
                    pool_threads as f64,
                    busy,
                    s(st.stat_us),
                    s(st.send_us),
                    s(st.index_us),
                    s(st.commit_us),
                    s(st.open_us),
                    s(st.finish_us),
                    s(st.tail_us),
                    st.extracted,
                    st.failed,
                    st.skipped, st.missing,
                    st.purged,
                    st.unchanged_reused,
                    reuse_txt,
                    st.bulk_reads,
                    st.bulk_fallbacks,
                    mft.raw_reads,
                    mft.raw_fallbacks,
                    mft.cache_entries,
                    mft.active_volumes,
                    mft.volumes,
                );
            append_content_timing(&line);
        }
        let flag = cancel_flag.clone();
        let t_chunk_wall = std::time::Instant::now();
        let out = b.run(batch, st, threads, |s| {
            if let Ok(mut g) = hub().lock() {
                if let Some(b) = g.build.as_mut() {
                    b.scanned = s.scanned;
                    b.extracted = s.extracted;
                    b.skipped = s.skipped;
                    b.failed = s.failed;
                    // 失败样本跟着进度一起暴露出去：构建中就能查明「为什么失败」，
                    // 不必等收尾（样本那时已随线程消失）。
                    if s.failed > 0 {
                        let n = s.failed_samples.len().min(8);
                        b.failed_samples = s.failed_samples[..n].to_vec();
                    }
                }
            }
            !flag.load(Ordering::Acquire)
        });
        if out.is_ok() {
            let wall_s = t_chunk_wall.elapsed().as_secs_f64();
            log_stage_summary(
                st,
                b.mft_raw_stats(),
                b.reuse_timing(),
                wall_s,
                b.pool_threads(),
            );
        }
        out
    };
    let mut phase: u8 = if scope == BuildScope::All {
        resume.as_ref().map(|r| r.phase).unwrap_or(0)
    } else {
        0
    };
    let last_phase: u8 = if scope == BuildScope::All { 1 } else { 0 };
    let mut start = resume.as_ref().map(|r| r.start).unwrap_or(0);
    'phases: loop {
        // 全局物理序模式：start 是当前阶段有序列表的序号，列表长度就是该阶段
        // 候选总数；普通模式仍按原始 entry 下标推进。
        let active_len = order_tables
            .as_ref()
            .and_then(|t| t.get(phase as usize))
            .map(|v| v.len())
            .unwrap_or(entry_len);
        while start < active_len {
            if cancel_flag.load(Ordering::Acquire) {
                result = Err(findx2_content::Error::Cancelled);
                break;
            }
            // 磁盘守卫：内容索引的中间目录远大于最终索引（tantivy 分段），
            // 曾经把一个 6 GB 文本量的构建写成 30 GB、把系统盘写满，
            // 构建在 98.5% 卡死且服务再无响应。这里每片查一次可用空间，
            // 留 2 GiB 余量就报错退出（错误信息带路径，用户能自己清盘重试）。
            if let Some(free) = free_bytes_for(&final_cdir) {
                const MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
                if free < MIN_FREE_BYTES {
                    result = Err(findx2_content::Error::Io(
                        cdir.display().to_string(),
                        std::io::Error::new(
                            std::io::ErrorKind::StorageFull,
                            format!(
                                "磁盘可用空间不足（{} 剩 {:.1} GB，需 ≥2 GB）。可把全文索引换到其他盘：在 {} 写入目标目录（如 E:\\FindX\\content）后重建",
                                cdir.display(),
                                free as f64 / 1073741824.0,
                                content_dir_pointer_path(&index_bin).display(),
                            ),
                        ),
                    ));
                    break;
                }
            }
            let end = (start + plan_chunk()).min(active_len);
            // 短持锁：纯内存规划，毫秒级。
            // 但「毫秒级」是假设——真机上要验证：拿锁等了多久、规划本身多久、
            // 真正抽取多久。三者一分开，慢在哪一目了然（实测 CLI 侧规划 52 万条/s，
            // 服务侧却只有 18 篇/s，中间差的那十几秒必须落在锁或调度上）。
            let t_chunk = std::time::Instant::now();
            let mut t_lock_ms = 0f64;
            let mut items = {
                let t_lock = std::time::Instant::now();
                let g = engine.index_store();
                t_lock_ms = t_lock.elapsed().as_secs_f64() * 1000.0;
                let mut tmp_st = findx2_content::BuildStats::default();
                let items = if let Some(ord) = &order_tables {
                    let indices: Vec<usize> = ord[phase as usize][start..end]
                        .iter()
                        .map(|e| e.idx)
                        .collect();
                    findx2_content::plan_indices_from_store(
                        &g,
                        &vols,
                        &indices,
                        &mut tmp_st,
                        &policy,
                    )
                } else {
                    findx2_content::plan_range_from_store(
                        &g,
                        &vols,
                        start,
                        end,
                        &mut tmp_st,
                        &policy,
                    )
                };
                st.scanned += tmp_st.scanned;
                st.failed += tmp_st.failed;
                if st.failed_samples.len() < 100 && !tmp_st.failed_samples.is_empty() {
                    let room = 100 - st.failed_samples.len();
                    st.failed_samples
                        .extend(tmp_st.failed_samples.into_iter().take(room));
                }
                // 规划阶段的预过滤跳过（扩展名不支持/锁文件/依赖目录/策略排除…）
                // 以前不计入 st.skipped，导致「跳过」只剩抽取阶段那点零头。
                st.skipped += tmp_st.skipped;
                if scope == BuildScope::Ocr {
                    // 诊断/测试用：只回填指定目录（正常发布不设置该变量）。
                    let only = std::env::var("FINDX_OCR_SCOPE_DIR")
                        .ok()
                        .map(|d| d.to_lowercase());
                    items
                        .into_iter()
                        .filter(|i| {
                            let eligible =
                                findx2_content::ocr::ocr_eligible_path(Path::new(&i.path));
                            eligible
                                && only
                                    .as_ref()
                                    .is_none_or(|d| i.path.to_lowercase().starts_with(d))
                        })
                        .collect()
                } else {
                    items
                }
            };
            // 文档优先：阶段 0 只建文档，阶段 1 才建代码/数据（最终收录范围不变）。
            // 全局物理序模式下列表已按阶段分好并全局排序，不再逐片 retain/重排。
            if scope == BuildScope::All && order_tables.is_none() {
                items.retain(|i| findx2_content::plan_class(&i.path) == phase);
            }
            // 增量复用：追加构建（写的就是既有目录）时，(size, mtime) 与已入库记录
            // 完全一致的文档根本不用再抽一遍——正文已经在索引里，重抽只是把同一段文本
            // 重新解析、重新压一遍。这一步把「第二次之后的构建」从全盘解析降到分钟级。
            // 只在追加路径成立：重建走 tmp 目录 + promote，跳过就等于丢文档。
            if reuse_unchanged {
                if let Some(idx) = prev.as_ref() {
                    let skipped =
                        findx2_content::retain_unchanged_skipped(idx.as_ref(), &mut items);
                    if skipped > 0 {
                        st.unchanged_reused += skipped;
                    }
                }
            }
            // 同一阶段内部按物理位置聚拢：机械盘上把每篇一次随机读变成相邻簇连续读。
            // 本机实测随机序 40–41 ms/篇（16 并发也只到 62 篇/秒），纯顺序读可达 177 MB/s。
            // 有 LCN 表就按 LCN 排（真顺序），没有就退回「卷 → 路径」序（次优但零成本）。
            // 只改处理顺序：收录范围、断点、upsert 语义都与顺序无关。
            if order_tables.is_some() {
                // 已是整轮全局物理序，保持列表顺序不动。
            } else if lcn_tables.is_empty() {
                findx2_content::sort_plan_for_locality(&mut items);
            } else {
                findx2_content::sort_plan_by_lcn(&mut items, &lcn_tables);
            }
            if !lcn_hit_logged && !items.is_empty() && !lcn_tables.is_empty() {
                lcn_hit_logged = true;
                let hit = items
                    .iter()
                    .filter(|i| {
                        let l = i
                            .path
                            .as_bytes()
                            .first()
                            .map(|c| c.to_ascii_uppercase())
                            .unwrap_or(0);
                        lcn_tables
                            .get(&l)
                            .map(|m| m.contains_key(&i.frn))
                            .unwrap_or(false)
                    })
                    .count();
                append_content_timing(&format!(
                    "[{}] LCN 命中率：本片 {} 条里 {} 条命中（{:.1}%）\n",
                    chrono::Local::now().format("%H:%M:%S%.3f"),
                    items.len(),
                    hit,
                    hit as f64 * 100.0 / items.len() as f64,
                ));
            }
            // 规划完成即上报“已扫描”，避免首批抽取较慢时状态栏长时间停在 0。
            if let Ok(mut g) = hub().lock() {
                if let Some(b) = g.build.as_mut() {
                    b.scanned = st.scanned;
                    b.failed = st.failed;
                }
            }
            // 续建时目录里已经有已入库文档，绝不能走 `rebuild`（会删目录重来）。
            // 现在这一步在 `ContentBuilder::open` 里做，循环内不再判断。

            // 分流：小于阈值走全速通道，其余进大文件积压队列。
            let cand = items.len();
            let (small, large): (Vec<_>, Vec<_>) = items
                .into_iter()
                .partition(|i| i.size < LARGE_FILE_THRESHOLD);
            large_backlog.extend(large);
            if use_tmp {
                save_resume_tail(&final_cdir, &large_backlog);
            }
            append_content_timing(&format!(
                "[{}] 片 {}..{} 阶段{}: 锁等待 {:.0}ms · 规划 {:.0}ms · 候选 {} 条（小 {} / 积压 {}）\n",
                chrono::Local::now().format("%H:%M:%S%.3f"),
                start,
                end,
                phase,
                t_lock_ms,
                t_chunk.elapsed().as_secs_f64() * 1000.0,
                cand,
                small.len(),
                large_backlog.len(),
            ));

            // 最后一片且积压队列已空 → 整轮结束时做终局段合并（只做一次）。
            let small_is_last =
                end >= active_len && phase == last_phase && large_backlog.is_empty();
            want_optimize = small_is_last;
            // S4：分片边界让路（分片内每个抽取批/文件也有 guard 让路点）。
            findx2_content::guard::yield_to_search(1500);
            if !small.is_empty() {
                if let Some(b) = builder.as_ref() {
                    if let Err(e) = run(b, &small, None, &mut st) {
                        result = Err(e);
                        break;
                    }
                }
            }
            // 积压过多就先清一批（低速通道），控制内存。
            if large_backlog.len() > LARGE_BACKLOG_CAP {
                let batch: Vec<_> = large_backlog.drain(..).collect();
                if let Some(b) = builder.as_ref() {
                    if let Err(e) = run(b, &batch, Some(low_threads), &mut st) {
                        result = Err(e);
                        break;
                    }
                }
                if use_tmp {
                    save_resume_tail(&final_cdir, &large_backlog);
                }
            }
            start = end;
            // 分片完成（build_from_plan 返回前已 commit）→ 落断点。
            // 崩溃最多让当前分片重做，不会把之前几十分钟的进度全丢。
            if use_tmp {
                save_resume(
                    &final_cdir,
                    &BuildResume {
                        build_id: read_build_id(&index_bin),
                        schema: SCHEMA_VERSION,
                        scope: scope_name(scope).to_string(),
                        phase,
                        start,
                        entry_total: entry_len,
                        attempts: attempt,
                        tmp: cdir.to_string_lossy().to_string(),
                        st: st.clone(),
                        ordered: order_tables.is_some(),
                    },
                );
            }
        }
        // 阶段收尾：本阶段的积压大文件先补建，避免跨阶段堆积。
        // 以前一次把整个积压队列塞进 `run`（默认按 1024 条 barrier），既看不到
        // 进度、取消也只能等整批；现在按线程数的 2 倍小批推进，每批前后落积压
        // 断点，失败/取消最多重做一个小批。
        if result.is_ok() && !large_backlog.is_empty() {
            let mut tail_items: Vec<_> = std::mem::take(&mut large_backlog);
            // LPT：大文件先启动。按 size 升序会把 38GB 的巨型 PDF/PPTX 留到最后，
            // 收尾阶段只剩少数线程工作，全量构建被长尾拖成单线程等待。
            tail_items.sort_by_key(|i| std::cmp::Reverse(i.size));
            let tail_chunk = large_tail_chunk_size(extract_threads);
            let tail_total = tail_items.len();
            append_content_timing(&format!(
                "[{}] 阶段{}尾段积压开始：{} 条，每小批 {} 条\n",
                chrono::Local::now().format("%H:%M:%S%.3f"),
                phase,
                tail_total,
                tail_chunk,
            ));
            let mut tail_done = 0usize;
            while tail_done < tail_items.len() && result.is_ok() {
                if cancel_flag.load(Ordering::Acquire) {
                    result = Err(findx2_content::Error::Cancelled);
                    break;
                }
                let tail_end = (tail_done + tail_chunk).min(tail_items.len());
                // 运行前先保存当前小批 + 余下队列：小批中途崩溃也可整批恢复。
                if use_tmp {
                    save_resume_tail(&final_cdir, &tail_items[tail_done..]);
                }
                if let Some(b) = builder.as_ref() {
                    // 尾段积压都是大文件：走低速通道（4 线程），不让十几路大
                    // PDF/Office 解析同时把磁盘队列和页缓存打满，把交互查询拖慢。
                    if let Err(e) = run(
                        b,
                        &tail_items[tail_done..tail_end],
                        Some(low_threads),
                        &mut st,
                    ) {
                        result = Err(e);
                        break;
                    }
                }
                tail_done = tail_end;
                if use_tmp {
                    save_resume_tail(&final_cdir, &tail_items[tail_done..]);
                }
                append_content_timing(&format!(
                    "[{}] 阶段{}尾段进度：{}/{}（剩 {}）\n",
                    chrono::Local::now().format("%H:%M:%S%.3f"),
                    phase,
                    tail_done,
                    tail_total,
                    tail_items.len() - tail_done,
                ));
            }
        }
        if result.is_err() || phase >= last_phase {
            break 'phases;
        }
        phase += 1;
        start = 0;
    }
    // 收尾：最后一次 commit + 段合并收敛（终局合并只在整轮最后做一次）。
    // 这一段以前是**每片**都要付一次的固定成本，现在整轮只付一次。
    let mut final_docs: Option<u64> = None;
    if result.is_ok() {
        // 大文件积压会在主循环结束后补建；最后一小片时计算的 want_optimize 可能仍是
        // false。所有阶段和积压都完成后，在这里重新判定一次，避免漏掉终局合并。
        let optimize_at_end = want_optimize || (phase >= last_phase && large_backlog.is_empty());
        if let Some(b) = builder.take() {
            let t_fin = std::time::Instant::now();
            match b.finish(optimize_at_end, &mut st) {
                Ok(d) => {
                    append_content_timing(&format!(
                        "[{}] 收尾完成：入库 {} 篇 · 用时 {:.1}s（commit {:.1}s · 收尾 {:.1}s · 尾段 {:.1}s · 删除对账 {} 篇）\n",
                        chrono::Local::now().format("%H:%M:%S%.3f"),
                        d,
                        t_fin.elapsed().as_secs_f64(),
                        st.commit_us as f64 / 1e6,
                        st.finish_us as f64 / 1e6,
                        st.tail_us as f64 / 1e6,
                        st.purged,
                    ));
                    final_docs = Some(d);
                }
                Err(e) => result = Err(e),
            }
        }
    }
    let docs = match result {
        Err(findx2_content::Error::Cancelled) => {
            release_build_partial(build_epoch);
            if use_tmp {
                let _ = std::fs::remove_dir_all(&cdir);
            }
            // 显式取消 = 放弃进度，下次“重建”从零开始。
            clear_resume(&final_cdir);
            let mut g = match hub().lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            if !build_current(&g, build_epoch) {
                return;
            }
            let prev_state = g
                .build
                .as_ref()
                .map(|b| b.prev_state)
                .unwrap_or(StateKind::Missing);
            // 复用追加被取消：final 里可能有未 commit 的隐形段（下次打开不可见，无害）。
            g.build = None;
            if prev.is_some() {
                g.state = StateKind::Ready;
                g.detail = "构建已取消，仍用旧索引".into();
                let (eng, idx, ai, af) = (
                    g.engine.clone(),
                    g.index.clone(),
                    g.aux_ini.clone(),
                    g.aux_full.clone(),
                );
                drop(g);
                if let (Some(eng), Some(idx)) = (eng, idx) {
                    let _ = idx.reopen_writer();
                    if let Some(a) = ai.as_ref() {
                        let _ = a.reopen_writer();
                    }
                    if let Some(a) = af.as_ref() {
                        let _ = a.reopen_writer();
                    }
                    let mut m = hub().lock().expect("content hub 锁中毒");
                    start_incremental_locked(&mut m, eng, idx, ai, af);
                }
            } else {
                g.state = prev_state;
                g.detail = "构建已取消".into();
            }
            tracing::info!("内容索引构建已取消");
            return;
        }
        Err(e) => {
            // 失败（磁盘满 / 解析崩溃等）保留半成品 + 断点：空间腾出来后
            // 再点“重建”会从最后一个分片继续，而不是重扫全盘。
            release_build_partial(build_epoch);
            let mut g = match hub().lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            if !build_current(&g, build_epoch) {
                return;
            }
            g.build = None;
            if prev.is_some() {
                // 重建失败：旧索引继续服务 + 恢复增量。
                g.state = StateKind::Ready;
                g.detail = format!("重建失败，仍用旧索引：{e}");
                let (eng, idx, ai, af) = (
                    g.engine.clone(),
                    g.index.clone(),
                    g.aux_ini.clone(),
                    g.aux_full.clone(),
                );
                drop(g);
                if let (Some(eng), Some(idx)) = (eng, idx) {
                    let _ = idx.reopen_writer();
                    if let Some(a) = ai.as_ref() {
                        let _ = a.reopen_writer();
                    }
                    if let Some(a) = af.as_ref() {
                        let _ = a.reopen_writer();
                    }
                    let mut m = hub().lock().expect("content hub 锁中毒");
                    start_incremental_locked(&mut m, eng, idx, ai, af);
                }
            } else {
                g.state = StateKind::Failed;
                g.detail = format!("构建失败：{e}");
            }
            tracing::warn!("内容索引构建失败：{e}");
            return;
        }
        Ok(_) => final_docs.unwrap_or(0),
    };
    // 成功：promote（tmp 路径）→ 重开 → 指纹 → stash 应用 → 恢复增量。
    if !hub()
        .lock()
        .map(|g| build_current(&g, build_epoch))
        .unwrap_or(false)
    {
        release_build_partial(build_epoch);
        if use_tmp {
            let _ = std::fs::remove_dir_all(&cdir);
        }
        return;
    }
    if use_tmp {
        // 发布前先释放「边建边搜」持有的临时目录只读句柄，再卸旧库句柄，
        // 否则 Windows 上 rename(tmp) / rename(旧目录) 都可能被句柄挡住。
        release_build_partial(build_epoch);
        // 发布前先卸掉旧库句柄，否则 Windows 上的目录 rename 必然失败（见
        // detach_content 注释）。
        //
        // 顺序是关键：必须**先 drop 再 rename**。曾经写成 `detach → promote →
        // drop(detached)`，detached 自己就握着旧库的 mmap 和 docstore 句柄，
        // rename 时它们还活着，于是十二次重试全部 `os error 5`——等于没卸。
        // 另外构建入口 clone 的 `prev` 也持着同一份 Arc，一并释放。
        let detached = detach_content();
        drop(detached);
        drop(prev);
        let mut promote_result = promote_dir(&cdir, &final_cdir);
        // 旧目录怎么都移不走（并发搜索/收尾中的增量 worker 还攥着句柄）：
        // 换一条完全不碰旧目录的路——新库改名 + 指针改指 + 按指针重开。
        if let Err(e) = &promote_result {
            if e.starts_with("旧索引移出失败") {
                match promote_side(&index_bin, &cdir) {
                    Ok(newdir) => {
                        append_content_timing(&format!(
                            "[{}] 旧索引移不走，改走指针切换：{}\n",
                            chrono::Local::now().format("%H:%M:%S%.3f"),
                            newdir.display()
                        ));
                        final_cdir = newdir;
                        promote_result = Ok(());
                    }
                    Err(e2) => promote_result = Err(format!("{e}；指针切换也失败：{e2}")),
                }
            }
        }
        if let Err(e) = promote_result {
            let mut g = match hub().lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            if !build_current(&g, build_epoch) {
                return;
            }
            g.build = None;
            g.build_tmp = None;
            let republished = reattach_content(&index_bin);
            if !republished {
                g.state = StateKind::Failed;
                g.detail = format!("{e}；旧索引也打不开了");
                tracing::warn!("内容索引发布失败且旧索引不可用：{e}");
                return;
            }
            let (eng, idx, ai, af) = (
                g.engine.clone(),
                g.index.clone(),
                g.aux_ini.clone(),
                g.aux_full.clone(),
            );
            drop(g);
            if let (Some(eng), Some(idx)) = (eng, idx) {
                let mut m = hub().lock().expect("content hub 锁中毒");
                if build_current(&m, build_epoch) {
                    m.state = StateKind::Ready;
                    m.detail = format!("发布失败，仍用旧索引：{e}");
                    start_incremental_locked(&mut m, eng, idx, ai, af);
                }
            }
            tracing::warn!("内容索引发布失败");
            return;
        }
    }
    // 主库已经就位：断点作废（拼音辅库重建失败不影响主库）。
    clear_resume(&final_cdir);
    // 整轮重建（tmp + promote）成功后打「全抽合格」标记：只有带标记的库以后才允许
    // 被当作复用源。用复用建的库也带标记——它的复用源本身是合格的。
    if use_tmp {
        mark_full_extract(&final_cdir, final_docs.unwrap_or(0));
    }
    let cidx = match findx2_content::open_if_exists(&index_bin) {
        Some(c) => Arc::new(c),
        None => {
            let mut g = match hub().lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            if !build_current(&g, build_epoch) {
                return;
            }
            g.build = None;
            g.build_tmp = None;
            g.state = StateKind::Failed;
            g.detail = "构建完成但索引打不开（磁盘异常？）".into();
            return;
        }
    };
    // 最近一次 commit 的 reader 计数可能晚于 merge 完成；新开的 cidx 是权威值。
    let docs = cidx.num_docs();
    // 主库已经就位、拼音辅库还要再建几十秒：先立刻挂上新主库（并摘掉旧辅库），
    // 让「边建边搜」在这个窗口直接查完整新主库，而不是掉回慢路径/空结果。
    if let Ok(mut g) = hub().lock() {
        if build_current(&g, build_epoch) {
            g.index = Some(cidx.clone());
            g.aux_ini = None;
            g.aux_full = None;
            g.docs = docs;
        }
    }
    // 主库建成后重建拼音辅库（幂等 upsert；全量 tmp 发布后 rebuild=true 清旧）。
    // 辅库失败不影响主库可用：记 detail 提示，查询自动降级。
    // 追加构建时 cidx 自己持有 main 目录的 writer；拼音辅库重建要再开一次
    // 主库（同一进程会 LockBusy）。先释放，重建完再拿回来。
    cidx.release_writer();
    // 主库已经「落地」了：从这里开始取消请求已经没有主库可取消——它只会把拼音辅库
    // 建到一半丢下。生产上就因此出现过「主库 118 万篇 ready，辅库只剩 6 篇、拼音检索
    // 全废」。所以先清掉取消标志：取消的语义是「别继续建主库」，不是「留个残辅库」。
    if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
        tracing::info!("主库已发布，取消请求不再作用于拼音辅库；继续把辅库建完");
        cancel_flag.store(false, std::sync::atomic::Ordering::Release);
    }
    // resync/追加构建若主库一篇都没改（extracted=0 且 purged=0），现有拼音辅库
    // 依然与主库一致，没必要再全量扫 107 万篇重写 1.6GB 辅库（实测这步要 ~2 分钟，
    // 是 resync 5–7 分钟里除主链外最大的一块）。只有全量 tmp 发布（use_tmp）或
    // 有新旧文档变更时才重建；辅库缺失/为空时不跳过，避免把降级状态保留下来。
    let mut kept_aux = None;
    let mut skip_aux = false;
    if !use_tmp && st.extracted == 0 && st.purged == 0 {
        let (ai, af) = findx2_content::open_aux(&index_bin);
        let ini_docs = ai.as_ref().map(|a| a.num_docs()).unwrap_or(0);
        let full_docs = af.as_ref().map(|a| a.num_docs()).unwrap_or(0);
        if should_skip_aux_rebuild(use_tmp, st.extracted, st.purged, ini_docs, full_docs) {
            tracing::info!(
                "内容主库本轮无变更（extracted=0 purged=0），跳过拼音辅库全量重建（保持 {} 篇）",
                ini_docs
            );
            kept_aux = Some((ai, af));
            skip_aux = true;
        }
    }
    let aux_note = if skip_aux {
        String::new()
    } else {
        match findx2_content::build_aux_from_index(&index_bin, use_tmp, |_, _| {
            !cancel_flag.load(std::sync::atomic::Ordering::Acquire)
        }) {
            Ok(st) => {
                tracing::info!(
                    "拼音辅库重建完成：{} docs（ini {}/full {}）",
                    st.docs,
                    st.docs_ini,
                    st.docs_full
                );
                String::new()
            }
            Err(e) => {
                tracing::warn!("拼音辅库重建失败（主库可用，拼音降级）：{e}");
                format!("（拼音辅库失败：{e}）")
            }
        }
    };
    if let Err(e) = cidx.reopen_writer() {
        tracing::warn!("内容索引 writer 恢复失败（增量将不可用）：{e}");
    }
    let (aux_ini_new, aux_full_new) = match kept_aux {
        Some(pair) => pair,
        None => findx2_content::open_aux(&index_bin),
    };
    write_sidecar(&final_cdir, &fingerprint_of(&engine, &index_bin));
    let bytes = dir_size(&final_cdir);
    let stash: Vec<Job> = {
        let mut g = match hub().lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if !build_current(&g, build_epoch) {
            return;
        }
        g.build = None;
        g.build_tmp = None;
        g.content_dir = final_cdir.clone();
        g.index = Some(cidx.clone());
        g.aux_ini = aux_ini_new.map(Arc::new);
        g.aux_full = aux_full_new.map(Arc::new);
        g.docs = docs;
        g.bytes = bytes;
        g.entry_total = entry_len as u64;
        g.state = StateKind::Ready;
        g.detail.clear();
        if !aux_note.is_empty() {
            g.detail = aux_note;
        }
        let (ai, af) = (g.aux_ini.clone(), g.aux_full.clone());
        start_incremental_locked(&mut g, engine.clone(), cidx.clone(), ai, af);
        std::mem::take(&mut g.stash)
    };
    // 构建窗口期的增量：按 FRN 重新 resolve 后应用（改名/删除天然收敛，主+辅同写）。
    if !stash.is_empty() {
        let n = stash.len();
        let (ai, af) = hub()
            .lock()
            .ok()
            .map(|g| (g.aux_ini.clone(), g.aux_full.clone()))
            .unwrap_or((None, None));
        for job in &stash {
            let _ = apply_job(&engine, &cidx, ai.as_ref(), af.as_ref(), job);
        }
        let _ = cidx.commit();
        if let Some(a) = ai.as_ref() {
            let _ = a.commit();
        }
        if let Some(a) = af.as_ref() {
            let _ = a.commit();
        }
        // 构建窗口的脏事件已经按 FRN 全量应用并提交，清空脏集合。
        if let Ok(mut d) = dirty_map().lock() {
            d.clear();
        }
        tracing::info!("内容索引构建完成，应用构建窗口增量 {n} 条");
    }
    tracing::info!(
        "内容索引构建完成：{} docs，{} → 增量跟随已恢复",
        docs,
        final_cdir.display()
    );
}

struct RecycleExtractWorkersGuard;

impl Drop for RecycleExtractWorkersGuard {
    fn drop(&mut self) {
        findx2_content::recycle_extract_workers();
    }
}

fn worker_loop(
    engine: Arc<SearchEngine>,
    index: Arc<findx2_content::ContentIndex>,
    aux_ini: Option<Arc<findx2_content::ContentIndex>>,
    aux_full: Option<Arc<findx2_content::ContentIndex>>,
    rx: std::sync::mpsc::Receiver<Vec<Job>>,
    on_commit: impl Fn(u64) + Send + 'static,
) {
    let mut since_commit = 0u64;
    // 旧文本格式（v1 整篇 zstd）的段吃不到块级剪枝，需要在**停服**状态用
    // `findx2-service.exe --migrate-content-text <content目录>` 做一次性离线迁移
    // （只重写文本区，不动倒排/manifest）。
    // 这里刻意不在后台自动迁移：走 merge_segments 迁移要在内存里重建整段 postings，
    // 实测 1.68GB 巨段把服务私有内存推到 28GB（2026-12-30），机器会被换页拖死。
    let pending_legacy = index.legacy_text_segment_ids().len();
    if pending_legacy > 0 {
        tracing::warn!(
            kind = "content_text_reencode",
            segments = pending_legacy,
            "仍有旧文本格式段，需停服执行 --migrate-content-text 迁移（块级剪枝尚未生效）"
        );
    }
    // 增量 upsert 会持续产生旧段/删除文档。tantivy 后台合并负责段合并，但合并后的
    // 孤儿文件仍需 GC；服务常驻时不能只等全量构建收尾。10 分钟最多回收一次。
    let mut last_gc = Instant::now();
    let mut upserts = 0u64;
    let mut deletes = 0u64;
    let mut failed = 0u64;
    let mut abandoned = 0u64;
    // 脏集/增量健康度：5 分钟一行，作为长期可观测口径（脏集只增不减时一眼能看出来）。
    let mut last_stat = Instant::now();
    loop {
        // S4：交互搜索活跃/刚结束时，增量 worker 在批边界让路（最多 1.5s），避免抢盘抢 CPU。
        findx2_content::guard::yield_to_search(1500);
        if last_stat.elapsed() >= Duration::from_secs(300) {
            let dirty = dirty_map().lock().map(|d| d.len()).unwrap_or(0);
            tracing::info!(
                kind = "content_dirty",
                dirty,
                upserts,
                deletes,
                failed,
                abandoned,
                "内容增量与脏集状态"
            );
            last_stat = Instant::now();
        }
        // S5 保存即搜：1 秒一批（原 5 s），批次内是 USN 写入/关闭/改名事件；忙时仍按 5000 条封顶攒批。
        let mut batch: Vec<Job> = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(j) => j,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Vec::new(),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        while let Ok(mut more) = rx.try_recv() {
            batch.append(&mut more);
            if batch.len() >= 5000 {
                break;
            }
        }
        let mut settle_until = 0u64;
        for (job_i, job) in batch.iter().enumerate() {
            if job_i > 0 && job_i % 8 == 0 {
                findx2_content::guard::yield_to_search(1500);
            }
            if matches!(job.kind, JobKind::Commit) {
                // W6：CLOSE 唤醒 → 按本次 CLOSE 时间 + settle 等待后提交（不重抽）。
                if let Some(close_ms) = dirty_close_deadline(job.volume, job.frn) {
                    settle_until = settle_until.max(close_ms.saturating_add(CLOSE_SETTLE_MS));
                } else if job.volume == 0 && job.frn == 0 {
                    settle_until = settle_until.max(now_unix_ms());
                }
                continue;
            }
            match apply_job(&engine, &index, aux_ini.as_ref(), aux_full.as_ref(), job) {
                Ok(true) => {
                    dirty_mark_done(job.volume, job.frn);
                    since_commit += 1;
                    match job.kind {
                        JobKind::Upsert => upserts += 1,
                        JobKind::Delete => deletes += 1,
                        JobKind::Commit => {}
                    }
                }
                Ok(false) => {
                    dirty_mark_done(job.volume, job.frn);
                }
                Err(_) => {
                    failed += 1;
                    // 有界重试：同一文件连续失败到上限就放弃脏标记，否则它会在脏集里
                    // 永驻，把之后每一次查询都拖上一个必然失败的抽取。
                    if dirty_note_fail(job.volume, job.frn) {
                        abandoned += 1;
                    }
                }
            }
        }
        // CLOSE 后 settle（最多再等 2 s，正常 ≤1.2 s）：让另存/落盘数据稳定后再 commit。
        let now_ms = now_unix_ms();
        if settle_until > now_ms {
            std::thread::sleep(Duration::from_millis((settle_until - now_ms).min(2000)));
        }
        // S5 保存即搜：不再等「≥500 条或 30 s」——每批增量处理完立即 commit，
        // 另存 Word/PDF 后约 1–2 s 即可按新词搜到（原口径最坏 30 s+）。
        if since_commit > 0 {
            // 增量 commit 同样会写段落盘；搜索活跃时先让路，避免新建文档后的
            // 提交把用户正在看的搜索/摘要拖慢。
            findx2_content::guard::yield_to_search(2000);
            let cutoff = now_unix_ms();
            if index.commit().is_ok() {
                if let Some(a) = aux_ini.as_ref() {
                    let _ = a.commit();
                }
                if let Some(a) = aux_full.as_ref() {
                    let _ = a.commit();
                }
                // 增量每批都 commit（保存即搜），每批都会落一个新段；不收敛的话
                // 一天下来段数能涨到几百（实测 15 → 437），冷启动与内存都会恶化。
                maybe_spawn_segment_merge(&index);
                // W6：成功 commit 后才清 dirty（期间搜索仍可直读兜底）。
                // 收敛口径是"没有待处理活且事件早于 cutoff"，不再只看本批 touched——
                // 否则纯 CLOSE 条目和抽取失败的条目永远不会被清，脏集只增不减。
                dirty_clear_settled(cutoff);
                if last_gc.elapsed() >= Duration::from_secs(600) {
                    let _ = index.garbage_collect();
                    if let Some(a) = aux_ini.as_ref() {
                        let _ = a.garbage_collect();
                    }
                    if let Some(a) = aux_full.as_ref() {
                        let _ = a.garbage_collect();
                    }
                    last_gc = Instant::now();
                }
                since_commit = 0;
                on_commit(index.num_docs());
            }
        }
    }
    let _ = index.commit();
    if let Some(a) = aux_ini.as_ref() {
        let _ = a.commit();
    }
    if let Some(a) = aux_full.as_ref() {
        let _ = a.commit();
    }
    on_commit(index.num_docs());
    tracing::info!(
        "内容索引线程退出：upsert {upserts} / delete {deletes} / 失败 {failed} / 放弃脏标记 {abandoned}"
    );
}

/// 单 job：resolve → 抽取 → 入库（主库 + 拼音辅库同写）。返回 Ok(true)=产生变更。
fn apply_job(
    engine: &Arc<SearchEngine>,
    index: &Arc<findx2_content::ContentIndex>,
    aux_ini: Option<&Arc<findx2_content::ContentIndex>>,
    aux_full: Option<&Arc<findx2_content::ContentIndex>>,
    job: &Job,
) -> Result<bool, ()> {
    // 路径解析：FRN 在多卷下可能碰撞，按 volume_letter 命中卷，兜底扫全卷。
    let (slot, vol_key, path, mtime, size) = {
        let g = engine.index_store();
        let mut hit: Option<(u32, String, String, u64, u64)> = None;
        for (i, v) in g.volumes.iter().enumerate() {
            if v.volume_letter != job.volume && job.volume != 0 {
                continue;
            }
            let idx = match g.frn_to_entry.get_scoped(job.frn, i as u32) {
                Some(idx) => idx as usize,
                None => continue,
            };
            let e = match g.entries.get(idx) {
                Some(e) => e,
                None => continue,
            };
            if e.is_dir_entry() || e.is_deleted() {
                // 目录/墓碑：Delete 事件走删除；Upsert 遇到说明条目已变，直接跳过。
                if matches!(job.kind, JobKind::Delete) {
                    hit = Some((
                        i as u32,
                        volume_key_for(&v.volume_id, i),
                        String::new(),
                        0,
                        0,
                    ));
                    break;
                }
                continue;
            }
            // 路径取不到：跳过这个卷，最后按"已收敛"处理（不再当成失败）。
            let Some(p) = g.entry_display_path(idx).ok() else {
                continue;
            };
            hit = Some((
                i as u32,
                volume_key_for(&v.volume_id, i),
                p,
                e.mtime as u64,
                e.size,
            ));
            break;
        }
        // volume_letter==0（unix 多卷）或字母对不上：全卷扫 FRN。
        if hit.is_none() {
            for (i, v) in g.volumes.iter().enumerate() {
                let idx = match g.frn_to_entry.get_scoped(job.frn, i as u32) {
                    Some(idx) => idx as usize,
                    None => continue,
                };
                let e = match g.entries.get(idx) {
                    Some(e) => e,
                    None => continue,
                };
                if e.is_dir_entry() || e.is_deleted() {
                    continue;
                }
                // 路径取不到（条目刚被回收/元数据异常）：跳过这个卷，最后按"已收敛"处理。
                let Some(p) = g.entry_display_path(idx).ok() else {
                    continue;
                };
                hit = Some((
                    i as u32,
                    volume_key_for(&v.volume_id, i),
                    p,
                    e.mtime as u64,
                    e.size,
                ));
                break;
            }
        }
        // FRN 在索引里已经不存在（文件已删、条目已回收、事件乱序）：
        // 没有正文需要写入，这是"已收敛"而不是失败。以前这里返回 Err，被计进
        // 失败数并且永远不会清脏标记——生产日志里每次退出都是「失败 144–682」，
        // 脏集 700–1000 条积压的主因就在这里。
        let Some(hit) = hit else {
            return Ok(false);
        };
        hit
    };
    let _ = slot;
    match job.kind {
        JobKind::Delete => {
            index.delete_by_frn(&vol_key, job.frn).map_err(|_| ())?;
            if let Some(a) = aux_ini {
                let _ = a.delete_by_frn(&vol_key, job.frn);
            }
            if let Some(a) = aux_full {
                let _ = a.delete_by_frn(&vol_key, job.frn);
            }
            Ok(true)
        }
        JobKind::Upsert => {
            // USN 增量也必须遵守 content 作用域；否则新建的 AppData 缓存
            // 仍会被抽取/OCR（全量构建只在 plan 阶段过滤）。
            let content_excluded = {
                let g = engine.index_store();
                g.matcher
                    .as_ref()
                    .is_some_and(|m| m.is_excluded(&path, findx2_policy::Scope::Content))
            };
            if content_excluded {
                let _ = index.delete_by_frn(&vol_key, job.frn);
                if let Some(a) = aux_ini {
                    let _ = a.delete_by_frn(&vol_key, job.frn);
                }
                if let Some(a) = aux_full {
                    let _ = a.delete_by_frn(&vol_key, job.frn);
                }
                return Ok(false);
            }
            let p = std::path::Path::new(&path);
            if findx2_content::should_extract(p).is_none() {
                return Ok(false);
            }
            let t = findx2_content::extract_text(p).map_err(|_| ())?;
            // 增量入库同样灌标签（与全量规划同一口径），否则改过的文件会丢标签。
            let doc_tags = {
                let g = engine.index_store();
                let serial = g
                    .volumes
                    .get(slot as usize)
                    .map(|v| v.volume_serial)
                    .unwrap_or(0);
                findx2_content::doc_tag_names(serial, &vol_key, job.frn, &path)
            };
            let meta = findx2_content::DocMeta {
                frn: job.frn,
                volume_id: vol_key,
                path,
                mtime,
                size,
                meta: t.meta.clone(),
                tags: doc_tags,
                fingerprint: None,
            };
            index.index_doc(&meta, &t.text).map_err(|_| ())?;
            // 辅库同写：拼音文本由原文派生（与回填同一算法），失败不影响主库。
            if aux_ini.is_some() || aux_full.is_some() {
                let (ini_text, full_text) = findx2_content::pinyin_texts(&t.text);
                if let Some(a) = aux_ini {
                    if !ini_text.is_empty() {
                        let _ = a.index_doc(&meta, &ini_text);
                    } else {
                        let _ = a.delete_by_frn(&meta.volume_id, meta.frn);
                    }
                }
                if let Some(a) = aux_full {
                    if !full_text.is_empty() {
                        let _ = a.index_doc(&meta, &full_text);
                    } else {
                        let _ = a.delete_by_frn(&meta.volume_id, meta.frn);
                    }
                }
            }
            Ok(true)
        }
        JobKind::Commit => Ok(false),
    }
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;

    fn fp(schema: u32, entries: usize, vols: &[&str]) -> Fingerprint {
        Fingerprint {
            schema_version: schema,
            file_build_id: String::new(),
            entry_count: entries,
            volumes: vols.iter().map(|s| s.to_string()).collect(),
            built_unix: 0,
        }
    }

    #[test]
    fn build_id_mismatch_is_stale_but_entry_growth_is_ready() {
        let mut now = fp(SCHEMA_VERSION, 120, &["v1"]);
        now.file_build_id = "new".into();
        let mut old = fp(SCHEMA_VERSION, 100, &["v1"]);
        old.file_build_id = "new".into();
        assert_eq!(classify(Some(&old), &now).0, StateKind::Ready);
        old.file_build_id = "old".into();
        assert_eq!(classify(Some(&old), &now).0, StateKind::Stale);
    }

    #[test]
    fn env_flag_parsing_handles_falsey_values() {
        assert!(!env_flag_enabled(None));
        assert!(!env_flag_enabled(Some("")));
        assert!(!env_flag_enabled(Some(" 0 ")));
        assert!(!env_flag_enabled(Some("false")));
        assert!(!env_flag_enabled(Some("OFF")));
        assert!(!env_flag_enabled(Some("No")));
        assert!(env_flag_enabled(Some("1")));
        assert!(env_flag_enabled(Some("true")));
        assert!(env_flag_enabled(Some("on")));
    }

    #[test]
    fn build_preflight_rejects_low_index_or_content_volume_free_space() {
        let idx = Path::new(r"C:\ProgramData\FindX\index.bin");
        let err = check_build_volume_space(
            Some(MIN_INDEX_VOLUME_FREE_BYTES - 1),
            idx,
            MIN_INDEX_VOLUME_FREE_BYTES,
            "系统/索引卷可用空间不足",
        )
        .unwrap_err();
        assert!(err.contains("系统/索引卷可用空间不足"), "{err}");
        assert!(err.contains("需 ≥3 GB"), "{err}");
        assert!(check_build_volume_space(
            Some(MIN_INDEX_VOLUME_FREE_BYTES),
            idx,
            MIN_INDEX_VOLUME_FREE_BYTES,
            "x"
        )
        .is_ok());
        // 无法探测（非 Windows/网络路径）不阻塞构建。
        assert!(check_build_volume_space(None, idx, MIN_INDEX_VOLUME_FREE_BYTES, "x").is_ok());
        let content = Path::new(r"D:\FindX\content");
        let err = check_build_volume_space(
            Some(MIN_CONTENT_VOLUME_FREE_BYTES - 1),
            content,
            MIN_CONTENT_VOLUME_FREE_BYTES,
            "内容索引目标卷可用空间不足",
        )
        .unwrap_err();
        assert!(err.contains("内容索引目标卷可用空间不足"), "{err}");
    }

    #[test]
    #[cfg(windows)]
    fn mft_data_cache_reusable_rejects_invalid_file_without_allocating_entries() {
        let case = tempfile::tempdir().unwrap();
        let path = case.path().join("mft-data-Z.bin");
        assert!(!mft_data_cache_reusable("Z:\\", &path));
        std::fs::write(&path, b"not a cache").unwrap();
        assert!(!mft_data_cache_reusable("Z:\\", &path));
        // 合法 64B 头但声明 1 条 48B 条目、实际文件不足 → 长度校验直接拒绝。
        let mut header = vec![0u8; 64];
        header[0..8].copy_from_slice(findx2_windows::MFT_DATA_CACHE_MAGIC);
        header[8..12].copy_from_slice(&1u32.to_le_bytes());
        header[16..24].copy_from_slice(&1u64.to_le_bytes());
        header[40..48].copy_from_slice(&4096u64.to_le_bytes());
        header[48..56].copy_from_slice(&7u64.to_le_bytes());
        header[56..64].copy_from_slice(&100u64.to_le_bytes());
        std::fs::write(&path, &header).unwrap();
        assert!(!mft_data_cache_reusable("Z:\\", &path));
    }

    #[test]
    fn missing_sidecar_is_usable_legacy() {
        let now = fp(SCHEMA_VERSION, 100, &["v1"]);
        let (st, detail) = classify(None, &now);
        assert_eq!(st, StateKind::Ready);
        assert!(detail.contains("旧版"), "{detail}");
    }

    #[test]
    fn schema_bump_needs_rebuild() {
        let now = fp(SCHEMA_VERSION, 100, &["v1"]);
        let other = fp(SCHEMA_VERSION + 1, 100, &["v1"]);
        let (st, detail) = classify(Some(&other), &now);
        assert_eq!(st, StateKind::Stale);
        assert!(detail.contains("需重建"), "{detail}");
    }

    #[test]
    fn index_rescale_or_revolume_is_stale() {
        let now = fp(SCHEMA_VERSION, 100, &["v1"]);
        assert_eq!(
            classify(Some(&fp(SCHEMA_VERSION, 90, &["v1"])), &now).0,
            StateKind::Stale
        );
        assert_eq!(
            classify(Some(&fp(SCHEMA_VERSION, 100, &["v2"])), &now).0,
            StateKind::Stale
        );
        assert_eq!(
            classify(Some(&fp(SCHEMA_VERSION, 100, &["v1"])), &now).0,
            StateKind::Ready
        );
    }

    #[test]
    fn state_strings_match_ipc_contract() {
        use findx2_ipc::content_state as cs;
        assert_eq!(StateKind::Missing.as_str(), cs::MISSING);
        assert_eq!(StateKind::Building.as_str(), cs::BUILDING);
        assert_eq!(StateKind::Ready.as_str(), cs::READY);
        assert_eq!(StateKind::Stale.as_str(), cs::STALE);
        assert_eq!(StateKind::Failed.as_str(), cs::FAILED);
        assert_eq!(StateKind::Disabled.as_str(), cs::DISABLED);
    }

    #[test]
    fn promote_dir_preserves_legacy_backup_and_rolls_back() {
        let case = tempfile::tempdir().unwrap();
        let index_bin = case.path().join("index.bin");
        let fin = case.path().join("index.bin.content");
        std::fs::create_dir_all(&fin).unwrap();
        std::fs::write(fin.join("meta.json"), "{}").unwrap();
        std::fs::write(fin.join("schema_version.json"), SCHEMA_VERSION.to_string()).unwrap();
        std::fs::write(fin.join("legacy.marker"), "old").unwrap();
        let old_aux = path_with_suffix(&fin, findx2_content::AUX_INITIALS_SUFFIX);
        std::fs::create_dir_all(&old_aux).unwrap();
        std::fs::write(old_aux.join("aux.marker"), "old-aux").unwrap();

        let tmp = case.path().join("index.bin.content.build-1");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("meta.json"), "{}").unwrap();
        std::fs::write(tmp.join("schema_version.json"), SCHEMA_VERSION.to_string()).unwrap();
        std::fs::write(tmp.join("light_manifest.json"), "{}").unwrap();
        std::fs::write(tmp.join("light.marker"), "new").unwrap();

        promote_dir(&tmp, &fin).unwrap();
        assert_eq!(
            std::fs::read_to_string(fin.join("light.marker")).unwrap(),
            "new"
        );
        assert!(!fin.join("legacy.marker").exists());
        let bak = findx2_content::legacy_content_backup_dir(&fin);
        assert_eq!(
            std::fs::read_to_string(bak.join("legacy.marker")).unwrap(),
            "old"
        );
        let bak_aux = path_with_suffix(&bak, findx2_content::AUX_INITIALS_SUFFIX);
        assert_eq!(
            std::fs::read_to_string(bak_aux.join("aux.marker")).unwrap(),
            "old-aux"
        );
        assert!(!old_aux.exists(), "旧辅库应已让位给后续轻量辅库重建");

        let out = findx2_content::rollback_legacy_content(&index_bin).unwrap();
        assert!(!out.already_legacy);
        assert_eq!(
            std::fs::read_to_string(fin.join("legacy.marker")).unwrap(),
            "old"
        );
        assert!(!fin.join("light_manifest.json").exists());
        assert_eq!(
            std::fs::read_to_string(old_aux.join("aux.marker")).unwrap(),
            "old-aux"
        );
        let kept = out.kept_light.expect("轻量索引应保留");
        assert!(kept.join("light.marker").is_file());
        assert!(!bak.exists());
    }

    #[test]
    fn promote_dir_replaces_light_index_without_legacy_backup() {
        let case = tempfile::tempdir().unwrap();
        let fin = case.path().join("index.bin.content");
        std::fs::create_dir_all(&fin).unwrap();
        std::fs::write(fin.join("meta.json"), "{}").unwrap();
        std::fs::write(fin.join("schema_version.json"), SCHEMA_VERSION.to_string()).unwrap();
        std::fs::write(fin.join("light_manifest.json"), "{}").unwrap();
        std::fs::write(fin.join("old.marker"), "old-light").unwrap();

        let tmp = case.path().join("index.bin.content.build-2");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("meta.json"), "{}").unwrap();
        std::fs::write(tmp.join("schema_version.json"), SCHEMA_VERSION.to_string()).unwrap();
        std::fs::write(tmp.join("light_manifest.json"), "{}").unwrap();
        std::fs::write(tmp.join("light.marker"), "new-light").unwrap();

        promote_dir(&tmp, &fin).unwrap();
        assert_eq!(
            std::fs::read_to_string(fin.join("light.marker")).unwrap(),
            "new-light"
        );
        assert!(!findx2_content::legacy_content_backup_dir(&fin).exists());
        let leftovers: Vec<_> = std::fs::read_dir(case.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("index.bin.content.backup-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn promote_dir_restores_legacy_when_new_index_cannot_move_in() {
        let case = tempfile::tempdir().unwrap();
        let fin = case.path().join("index.bin.content");
        std::fs::create_dir_all(&fin).unwrap();
        std::fs::write(fin.join("meta.json"), "{}").unwrap();
        std::fs::write(fin.join("schema_version.json"), SCHEMA_VERSION.to_string()).unwrap();
        std::fs::write(fin.join("legacy.marker"), "old").unwrap();
        // tmp 不存在：fin 改名备份后 rename(tmp, fin) 失败，必须把旧库放回原位。
        let missing_tmp = case.path().join("index.bin.content.build-missing");
        assert!(promote_dir(&missing_tmp, &fin).is_err());
        assert_eq!(
            std::fs::read_to_string(fin.join("legacy.marker")).unwrap(),
            "old"
        );
        assert!(!findx2_content::legacy_content_backup_dir(&fin).exists());
    }
}

#[cfg(test)]
mod merged_search_tests {
    use super::*;
    use findx2_core::{ContentMatchMode, ContentSearch};

    fn tiny_index(
        dir: &std::path::Path,
        docs: &[(&str, u64, &str)],
    ) -> Arc<findx2_content::ContentIndex> {
        tiny_index_with(dir, docs, false)
    }

    /// 全拼辅库必须带整词倒排（`word_tokens`）：生产的 `open_aux` 靠
    /// `has_word_tokens()` 识别/拒挂旧库，`MergedContentSearch` 的整词 token
    /// 查询也只在这种库上有命中。测试里的辅库若用普通 `tiny_index` 建，
    /// 建出来的是「没有整词 posting 的旧库」，拼音查询必然零命中。
    fn tiny_pinyin_index(
        dir: &std::path::Path,
        docs: &[(&str, u64, &str)],
    ) -> Arc<findx2_content::ContentIndex> {
        tiny_index_with(dir, docs, true)
    }

    fn tiny_index_with(
        dir: &std::path::Path,
        docs: &[(&str, u64, &str)],
        word_tokens: bool,
    ) -> Arc<findx2_content::ContentIndex> {
        let idx = Arc::new(findx2_content::open_or_create(dir).unwrap());
        if word_tokens {
            if let findx2_content::ContentIndex::Light(l) = idx.as_ref() {
                l.set_word_tokens(true);
            }
        }
        for (vol, frn, body) in docs {
            idx.index_doc(
                &findx2_content::DocMeta {
                    frn: *frn,
                    volume_id: (*vol).to_string(),
                    path: format!("C:\\t\\{frn}.txt"),
                    mtime: 0,
                    size: body.len() as u64,
                    meta: Default::default(),
                    tags: Vec::new(),
                    fingerprint: None,
                },
                body,
            )
            .unwrap();
        }
        idx.commit().unwrap();
        idx
    }

    /// 回归：内容搜索在核心搜索持有 IndexStore 读锁期间调用 dirty overlay 解析路径。
    /// 如果这里递归 `index_store()` 取读锁、同时后台写线程在排队，就会自锁住
    /// 整个 IPC 搜索线程（现象：任何 `content:` 查询让服务永久无响应）。
    #[test]
    fn resolve_dirty_target_does_not_deadlock_under_held_store_read() {
        use findx2_core::{IndexBuilder, RawEntry, SearchEngine};
        let root = RawEntry {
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
        };
        let file = RawEntry {
            file_id: 42,
            file_id_128: None,
            parent_id: 1,
            name: "dirty.txt".into(),
            size: 5,
            allocated: 4096,
            mtime: 0,
            ctime: 0,
            attrs: 0,
            is_dir: false,
        };
        let store = IndexBuilder::new(b'C', 1, 1, 0)
            .build_from_raw(vec![file], vec![root], true)
            .unwrap();
        let engine = Arc::new(SearchEngine::new(store));
        let held = engine.index_store();
        let e2 = engine.clone();
        let writer = std::thread::spawn(move || {
            let _write = e2.index_store_mut();
        });
        // 等写线程进入排队：parking_lot 的读锁不是递归安全的，旧实现会在这里卡死。
        std::thread::sleep(std::time::Duration::from_millis(80));
        let t0 = std::time::Instant::now();
        let _ = resolve_dirty_target(&engine, b'C', 42);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(500),
            "resolve_dirty_target blocked under queued writer: {:?}",
            t0.elapsed()
        );
        drop(held);
        writer.join().unwrap();
        let target = resolve_dirty_target(&engine, b'C', 42);
        assert!(
            target
                .as_ref()
                .is_some_and(|(_, path)| path.ends_with("dirty.txt")),
            "expected dirty target path, got {target:?}"
        );
    }

    #[test]
    fn merged_search_finds_cjk_via_pinyin_and_dedups() {
        let case = tempfile::tempdir().unwrap();
        // 主库含 CJK + 一段 ascii（ascii 部分让主/辅同时命中，验证去重）。
        let main = tiny_index(&case.path().join("main"), &[("v", 7, "全文搜索 qw 备注")]);
        let (ini_text, full_text) = findx2_content::pinyin_texts("全文搜索 qw 备注");
        assert!(!ini_text.is_empty() && !full_text.is_empty());
        let ini = tiny_index(&case.path().join("ini"), &[("v", 7, &ini_text)]);
        let full = tiny_pinyin_index(&case.path().join("full"), &[("v", 7, &full_text)]);
        let merged = MergedContentSearch {
            main,
            ini: Some(ini),
            full: Some(full),
        };
        // 中文直查命中主库。
        let zh = merged
            .search_content("全文", 50, ContentMatchMode::All)
            .unwrap();
        assert!(zh.iter().any(|(_, f)| *f == 7), "{zh:?}");
        // 首字母命中（主库亦有 ascii qw，去重后只出现一次）。
        let py = merged
            .search_content("qw", 50, ContentMatchMode::All)
            .unwrap();
        assert!(py.iter().any(|(_, f)| *f == 7), "{py:?}");
        assert_eq!(py.iter().filter(|(_, f)| *f == 7).count(), 1, "{py:?}");
        // 全拼命中。
        let qp = merged
            .search_content("quan wen", 50, ContentMatchMode::All)
            .unwrap();
        assert!(qp.iter().any(|(_, f)| *f == 7), "{qp:?}");
        // 非 ASCII 查询不走辅库、不 panic。
        let _ = merged
            .search_content("全文搜索", 50, ContentMatchMode::All)
            .unwrap();
    }

    #[test]
    fn merged_search_without_aux_behaves_like_main() {
        let case = tempfile::tempdir().unwrap();
        let main = tiny_index(&case.path().join("m"), &[("v", 9, "hello world")]);
        let merged = MergedContentSearch {
            main,
            ini: None,
            full: None,
        };
        let hits = merged
            .search_content("hello", 50, ContentMatchMode::All)
            .unwrap();
        assert!(hits.iter().any(|(_, f)| *f == 9), "{hits:?}");
        // 无辅库时拼音查中文为空（不回退慢路径、不 panic）。
        let main2 = tiny_index(&case.path().join("m2"), &[("v", 10, "全文")]);
        let merged2 = MergedContentSearch {
            main: main2,
            ini: None,
            full: None,
        };
        assert!(merged2
            .search_content("qw", 50, ContentMatchMode::All)
            .unwrap()
            .is_empty());
    }

    fn doc_meta(vol: &str, frn: u64, body: &str) -> findx2_content::DocMeta {
        findx2_content::DocMeta {
            frn,
            volume_id: vol.to_string(),
            path: format!("C:\\t\\{frn}.txt"),
            mtime: 0,
            size: body.len() as u64,
            meta: Default::default(),
            tags: Vec::new(),
            fingerprint: None,
        }
    }

    /// 构建期搜索必须同时满足：
    /// 1) 旧库在第一次新段提交前就能继续出全量结果（重建不降级/不空窗）；
    /// 2) tmp 构建目录第一段提交后立刻能搜到新文档，且同一只读句柄能看到后续提交；
    /// 3) 合并结果按键去重，旧库在前、新段补后。
    #[test]
    fn building_search_unions_old_index_and_live_partial_commits() {
        clear_partial();
        let case = tempfile::tempdir().unwrap();
        let old = tiny_index(&case.path().join("old"), &[("v", 1, "oldtoken sharedterm")]);
        let old_dyn: Arc<dyn ContentSearch> = old.clone();
        let build_dir = case.path().join("index.bin.content.build-1");

        // fresh/首段未提交：partial 尚无可见文档；旧库仍可独立服务。
        let writer = findx2_content::open_or_create(&build_dir).unwrap();
        assert!(
            partial_content(&build_dir).is_none(),
            "empty build dir has no committed docs"
        );
        let old_only = compose_building_search(Some(old_dyn.clone()), None).unwrap();
        let hits = old_only
            .search_content("oldtoken", 50, ContentMatchMode::All)
            .unwrap();
        assert!(
            hits.iter().any(|(vol, frn)| vol == "v" && *frn == 1),
            "{hits:?}"
        );
        assert!(
            compose_building_search(None, None).is_none(),
            "no old index and no committed segment -> None (fallback slow path)"
        );

        // 第一段提交后：新旧合并，旧结果在前、新结果补后。
        writer
            .index_doc(
                &doc_meta("v", 2, "newtoken sharedterm"),
                "newtoken sharedterm",
            )
            .unwrap();
        writer.commit().unwrap();
        let partial =
            partial_content(&build_dir).expect("first commit visible to build-time search");
        let combined = compose_building_search(Some(old_dyn), Some(partial.clone())).unwrap();
        let both = combined
            .search_content("sharedterm", 50, ContentMatchMode::All)
            .unwrap();
        assert_eq!(
            both.iter().filter(|(_, f)| *f == 1 || *f == 2).count(),
            2,
            "one hit per doc across old + partial, got {both:?}"
        );
        assert_eq!(
            both[0],
            ("v".to_string(), 1),
            "old index results come first: {both:?}"
        );
        let newest = combined
            .search_content("newtoken", 50, ContentMatchMode::All)
            .unwrap();
        assert!(newest.iter().any(|(_, f)| *f == 2), "{newest:?}");
        let old_only_hit = combined
            .search_content("oldtoken", 50, ContentMatchMode::All)
            .unwrap();
        assert!(
            old_only_hit.iter().any(|(_, f)| *f == 1),
            "{old_only_hit:?}"
        );

        // 同一个缓存的只读句柄/合并对象，在第二段提交后必须能 reload 看到新文档。
        writer
            .index_doc(&doc_meta("v", 3, "secondsegment"), "secondsegment")
            .unwrap();
        writer.commit().unwrap();
        let combined2 = compose_building_search(None, Some(partial)).unwrap();
        let second = combined2
            .search_content("secondsegment", 50, ContentMatchMode::All)
            .unwrap();
        assert!(
            second.iter().any(|(_, f)| *f == 3),
            "second commit visible via reload: {second:?}"
        );
        drop(writer);
        clear_partial();
    }

    /// 原地 resync/追加构建：常驻旧句柄与构建 writer 同时存在，查询侧每次 reload
    /// manifest 必须能看到构建过程中新提交的段（不需要重开 ContentIndex）。
    #[test]
    fn in_place_build_reader_sees_live_commits_via_reload() {
        let case = tempfile::tempdir().unwrap();
        let dir = case.path().join("inplace");
        let resident = tiny_index(&dir, &[("v", 10, "beforebuild")]);
        let writer = findx2_content::open_or_create(&dir).unwrap();
        writer
            .index_doc(&doc_meta("v", 11, "duringbuild"), "duringbuild")
            .unwrap();
        writer.commit().unwrap();
        let hits = resident
            .search_content("duringbuild", 50, ContentMatchMode::All)
            .unwrap();
        assert!(
            hits.iter().any(|(_, f)| *f == 11),
            "resident handle must reload manifest and see in-place commit: {hits:?}"
        );
        let before = resident
            .search_content("beforebuild", 50, ContentMatchMode::All)
            .unwrap();
        assert!(before.iter().any(|(_, f)| *f == 10), "{before:?}");
    }

    /// 只读句柄只绑定 Manager 指定的活动构建目录，磁盘上的其他 `.build-*` 干扰目录
    /// 即使更新/更旧也不能被混入（避免误读上次失败残留）。
    #[test]
    fn partial_content_serves_exact_active_build_dir_only() {
        clear_partial();
        let case = tempfile::tempdir().unwrap();
        // 构建线程还没建目录/还没落 manifest 时，查询侧不能主动 create_dir_all，
        // 否则会和 rebuild 的 remove_dir_all 抢跑并缓存空句柄。
        let ghost = case.path().join("not-created-yet");
        assert!(partial_content(&ghost).is_none());
        assert!(
            !ghost.exists(),
            "partial_content must not create build directory"
        );
        let stale = case.path().join("index.bin.content.build-old");
        let active = case.path().join("index.bin.content.build-active");
        {
            let w = tiny_index(&stale, &[("v", 20, "staleterm")]);
            drop(w);
        }
        {
            let w = tiny_index(&active, &[("v", 21, "activeterm")]);
            drop(w);
        }
        let partial = partial_content(&active).expect("active dir readable");
        let hit = partial
            .search_content("activeterm", 50, ContentMatchMode::All)
            .unwrap();
        assert!(hit.iter().any(|(_, f)| *f == 21), "{hit:?}");
        let miss = partial
            .search_content("staleterm", 50, ContentMatchMode::All)
            .unwrap();
        assert!(
            miss.is_empty(),
            "other build dir must not leak in: {miss:?}"
        );
        clear_partial();
    }

    /// 发布前释放 PARTIAL 句柄后，临时构建目录在 Windows 上必须能被改名，
    /// 否则 promote(tmp→final) / promote_side 会被 mmap 句柄挡住。
    #[test]
    fn clear_partial_releases_build_dir_for_promote_rename() {
        clear_partial();
        let case = tempfile::tempdir().unwrap();
        let build_dir = case.path().join("index.bin.content.build-1");
        {
            let w = findx2_content::open_or_create(&build_dir).unwrap();
            w.index_doc(&doc_meta("v", 30, "renamable"), "renamable")
                .unwrap();
            w.commit().unwrap();
        }
        let partial = partial_content(&build_dir).expect("cached reader opened");
        let hit = partial
            .search_content("renamable", 50, ContentMatchMode::All)
            .unwrap();
        assert!(hit.iter().any(|(_, f)| *f == 30), "{hit:?}");
        drop(partial);
        clear_partial();
        let final_dir = case.path().join("index.bin.content");
        rename_retry(&build_dir, &final_dir).expect("after clear_partial rename must succeed");
        assert!(!build_dir.exists() && final_dir.join("meta.json").is_file());
    }

    /// 断点文件必须能原样读回：崩溃续建靠它恢复「扫到哪」和累计计数。
    #[test]
    fn build_resume_roundtrips_offset_and_stats() {
        let case = tempfile::tempdir().unwrap();
        let final_cdir = case.path().join("index.bin.content");
        let st = findx2_content::BuildStats {
            scanned: 561_796,
            extracted: 72_308,
            skipped: 3_901,
            missing: 6,
            failed: 79,
            bytes: 2_860_000_000,
            docs: 72_308,
            encrypted: 12,
            rights_managed: 3,
            needs_ocr: 5,
            too_large: 7,
            damaged: 11,
            partial: 9,
            ocr_docs: 4,
            ocr_images: 21,
            failed_samples: vec!["ignored".into()],
            ..Default::default()
        };
        save_resume(
            &final_cdir,
            &BuildResume {
                build_id: "4a5253a01cef9f4af4034346060bc2c3".into(),
                schema: SCHEMA_VERSION,
                scope: "all".into(),
                phase: 1,
                start: 40_000,
                entry_total: 2_379_882,
                attempts: 2,
                tmp: r"C:\ProgramData\FindX\index.bin.content.build-1".into(),
                st: st.clone(),
                ordered: true,
            },
        );
        let back = load_resume(&final_cdir).expect("resume file");
        assert_eq!(back.start, 40_000);
        assert_eq!(back.entry_total, 2_379_882);
        assert_eq!(back.schema, SCHEMA_VERSION);
        assert_eq!(back.scope, "all");
        assert_eq!(back.phase, 1);
        assert!(back.ordered);
        assert_eq!(back.attempts, 2);
        assert_eq!(back.build_id, "4a5253a01cef9f4af4034346060bc2c3");
        assert_eq!(back.st.scanned, 561_796);
        assert_eq!(back.st.extracted, 72_308);
        assert_eq!(back.st.missing, 6);
        assert_eq!(back.st.bytes, 2_860_000_000);
        assert_eq!(back.st.ocr_images, 21);
        // 断点不保留失败样本（体积大且只是诊断用的前 100 条）。
        assert!(back.st.failed_samples.is_empty());

        clear_resume(&final_cdir);
        assert!(load_resume(&final_cdir).is_none());
    }

    #[test]
    fn resume_tail_roundtrips_pending_large_items_and_clears() {
        let case = tempfile::tempdir().unwrap();
        let final_cdir = case.path().join("index.bin.content");
        assert!(load_resume_tail(&final_cdir).is_empty());
        let items = vec![
            findx2_content::PlanItem {
                frn: 11,
                dir_frn: 5,
                volume_key: "C".into(),
                path: r"C:\docs\big1.pdf".into(),
                mtime: 1_700_000_000,
                size: 2 * 1024 * 1024,
                attrs: 0x20,
                tags: vec!["重要".into()],
            },
            findx2_content::PlanItem {
                frn: 12,
                dir_frn: 5,
                volume_key: "C".into(),
                path: r"C:\docs\big2.xlsx".into(),
                mtime: 1_700_000_001,
                size: 3 * 1024 * 1024,
                attrs: 0x20,
                tags: vec![],
            },
        ];
        save_resume_tail(&final_cdir, &items);
        assert!(resume_tail_path(&final_cdir).is_file());
        let back = load_resume_tail(&final_cdir);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].frn, 11);
        assert_eq!(back[0].size, 2 * 1024 * 1024);
        assert_eq!(back[0].tags, vec!["重要".to_string()]);
        assert_eq!(back[1].path, r"C:\docs\big2.xlsx");

        save_resume_tail(&final_cdir, &[]);
        assert!(!resume_tail_path(&final_cdir).exists());
        save_resume_tail(&final_cdir, &items);
        clear_resume(&final_cdir);
        assert!(!resume_tail_path(&final_cdir).exists());
    }

    /// 复用源必须带「本代际全抽合格」标记：没有标记（旧库、串档库）一律不放行。
    ///
    /// 红线是「不可错查」：宁可这一轮全抽一遍慢 20 分钟，也不能把可能有别人的
    /// 正文再复用到下一个库里。
    #[test]
    fn reuse_source_requires_full_extract_marker_of_current_epoch() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        assert!(!store_is_clean_for_reuse(dir), "没有标记的库不能当复用源");
        mark_full_extract(dir, 7);
        assert!(store_is_clean_for_reuse(dir), "刚打的本代际标记必须放行");
        std::fs::write(full_extract_marker_path(dir), "epoch=1\ndocs=7\n").unwrap();
        assert!(!store_is_clean_for_reuse(dir), "旧抽取代际的标记不能放行");
        std::fs::write(full_extract_marker_path(dir), "epoch=2\n").unwrap();
        assert!(
            store_is_clean_for_reuse(dir),
            "标记只认代际，不强制带 docs 行"
        );
        std::fs::write(full_extract_marker_path(dir), "garbage").unwrap();
        assert!(!store_is_clean_for_reuse(dir), "坏标记按「不可复用」处理");
    }

    #[test]
    fn large_tail_chunk_size_is_bounded() {
        assert_eq!(large_tail_chunk_size(2), 16);
        assert_eq!(large_tail_chunk_size(8), 16);
        assert_eq!(large_tail_chunk_size(16), 32);
        assert_eq!(large_tail_chunk_size(20), 40);
        assert_eq!(large_tail_chunk_size(64), 64);
        assert_eq!(large_tail_chunk_size(128), 64);
    }

    /// 全新重建要清掉上次崩溃留下的 `*.build-*` 半成品目录。
    #[test]
    fn sweep_removes_orphan_build_dirs() {
        let case = tempfile::tempdir().unwrap();
        let final_cdir = case.path().join("index.bin.content");
        std::fs::create_dir_all(&final_cdir).unwrap();
        let orphan = case.path().join("index.bin.content.build-111");
        let keep = case.path().join("index.bin.content.build-222");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::create_dir_all(&keep).unwrap();
        sweep_stale_build_dirs(&final_cdir, Some(keep.as_path()));
        assert!(!orphan.exists(), "orphan build dir should be removed");
        assert!(keep.exists(), "active build dir must be kept");
    }
}
/// 「边建边搜」句柄缓存：(构建目录, 只读索引, 上次 reload 时间)。
static PARTIAL: Mutex<
    Option<(
        std::path::PathBuf,
        Arc<findx2_content::ContentIndex>,
        std::time::Instant,
    )>,
> = Mutex::new(None);

/// 释放临时构建目录的只读句柄；发布/取消/重新构建前必须调用（Windows 目录改名
/// 和清理会被仍打开的 mmap 句柄挡住）。
fn clear_partial() {
    if let Ok(mut slot) = PARTIAL.lock() {
        *slot = None;
    }
}

/// 构建进行中时，用**只读句柄**打开当前构建目录里已提交的段，让搜索能立刻出结果。
///
/// 为什么不直接复用构建线程的 writer：轻量引擎每次 commit 都换 manifest 代际，
/// 独立只读句柄按 manifest `reload()` 即可看到最新已提交段，与 writer 解耦，
/// 不抢构建锁。目录由 `Manager.build_tmp` 精确传入，不扫描磁盘猜最新目录。
fn partial_content(dir: &std::path::Path) -> Option<Arc<dyn findx2_core::ContentSearch>> {
    // 不能对「尚未落 manifest 的构建目录」调用 open_reader：它在空目录上也会
    // create_dir_all + 建 DocText 句柄，既会提前创建构建目录（打断构建线程的
    // rebuild remove_dir_all），又会把空句柄缓存住。首段 commit 落 manifest 后
    // 再打开即可。
    if !dir.join("light_manifest.json").is_file() && !dir.join("meta.json").is_file() {
        return None;
    }
    let dir = dir.to_path_buf();
    let mut slot = PARTIAL.lock().ok()?;
    let reuse = matches!(slot.as_ref(), Some((p, _, _)) if p == &dir);
    if !reuse {
        let ci = findx2_content::open_reader(&dir).ok()?;
        *slot = Some((dir, Arc::new(ci), std::time::Instant::now()));
    }
    let (_, ci, last) = slot.as_mut()?;
    // 空库（fresh build 尚未提交第一段）时每次查询都尝试 reload 一次，保证第一段
    // 一提交马上可见；已有数据后再按 800ms 限流（轻量引擎查询自身也会 reload）。
    if ci.num_docs() == 0 || last.elapsed().as_millis() >= 800 {
        let _ = ci.reload();
        *last = std::time::Instant::now();
    }
    if ci.num_docs() == 0 {
        return None;
    }
    Some(ci.clone() as Arc<dyn findx2_core::ContentSearch>)
}

#[cfg(test)]
mod w6_dirty_tests {
    use super::*;
    use findx2_core::ContentMatchMode;

    #[test]
    fn direct_text_matches_exact_all_any() {
        let text = "Hello 世界 NewWord";
        assert!(direct_text_matches(
            text,
            "newword",
            ContentMatchMode::Exact
        ));
        assert!(direct_text_matches(
            text,
            "hello newword",
            ContentMatchMode::All
        ));
        assert!(direct_text_matches(
            text,
            "missing newword",
            ContentMatchMode::Any
        ));
        assert!(!direct_text_matches(
            text,
            "missing newword",
            ContentMatchMode::All
        ));
        assert!(!direct_text_matches(text, "", ContentMatchMode::Any));
    }

    #[test]
    fn dirty_overlay_verifies_and_recalls_and_falls_back() {
        let case = tempfile::tempdir().unwrap();
        let dirty_file = case.path().join("dirty.txt");
        let recall_file = case.path().join("recall.txt");
        std::fs::write(&dirty_file, "alpha newword").unwrap();
        std::fs::write(&recall_file, "beta newword").unwrap();
        let mut hits = vec![("v".to_string(), 7u64), ("v".to_string(), 99u64)];
        let dirty = vec![
            (("v".to_string(), 7u64), Some(dirty_file.clone())),
            (("v".to_string(), 8u64), Some(recall_file.clone())),
            (("v".to_string(), 9u64), None), // 删除/移动/解析失败：保留旧命中
        ];
        apply_dirty_overlay(&mut hits, &dirty, "newword", ContentMatchMode::All, 10);
        assert!(
            hits.contains(&("v".into(), 7)),
            "new word in dirty file keeps hit: {hits:?}"
        );
        assert!(
            hits.contains(&("v".into(), 8)),
            "dirty file not in index is recalled: {hits:?}"
        );
        assert!(
            hits.contains(&("v".into(), 99)),
            "dirty None keeps old hit: {hits:?}"
        );
        // 现文本已不含 query：旧命中被剔除，但不报错。
        let mut old = vec![("v".to_string(), 7u64)];
        apply_dirty_overlay(
            &mut old,
            &[(("v".to_string(), 7), Some(dirty_file.clone()))],
            "goneword",
            ContentMatchMode::All,
            10,
        );
        assert!(old.is_empty(), "{old:?}");
        // 文件已不存在：回退旧命中。
        let mut missing = vec![("v".to_string(), 7u64)];
        apply_dirty_overlay(
            &mut missing,
            &[(("v".to_string(), 7), Some(case.path().join("deleted.txt")))],
            "goneword",
            ContentMatchMode::All,
            10,
        );
        assert_eq!(missing, vec![("v".to_string(), 7)]);
        let _ = std::fs::remove_file(&dirty_file);
    }

    #[test]
    fn dirty_tracker_settles_only_committed_and_unpending() {
        let key = (b'Z', 424242u64);
        dirty_clear(key.0, key.1);
        // 入队的 job：pending=true，commit 前不会被清。
        mark_dirty(key.0, key.1, false, true);
        assert!(dirty_close_deadline(key.0, key.1).is_none());
        let t_before = now_unix_ms();
        std::thread::sleep(Duration::from_millis(3));
        mark_dirty(key.0, key.1, true, true);
        assert!(dirty_close_deadline(key.0, key.1).is_some());
        let snap = dirty_snapshot();
        assert!(snap
            .iter()
            .any(|((v, f), e)| *v == key.0 && *f == key.1 && e.close_ms.is_some()));
        dirty_clear_settled(t_before);
        assert!(
            dirty_snapshot()
                .iter()
                .any(|((v, f), _)| *v == key.0 && *f == key.1),
            "events newer than cutoff stay dirty"
        );
        // 仍在待处理（pending）也留着，避免"清掉但没入库"漏搜。
        dirty_clear_settled(now_unix_ms() + 1);
        assert!(dirty_snapshot()
            .iter()
            .any(|((v, f), _)| *v == key.0 && *f == key.1));
        // worker 处理完（pending=false）后随下一次 commit 收敛。
        dirty_mark_done(key.0, key.1);
        dirty_clear_settled(now_unix_ms() + 1);
        assert!(!dirty_snapshot()
            .iter()
            .any(|((v, f), _)| *v == key.0 && *f == key.1));
    }

    #[test]
    fn dirty_tracker_gives_up_after_repeated_failures() {
        let key = (b'Z', 515151u64);
        dirty_clear(key.0, key.1);
        mark_dirty(key.0, key.1, false, true);
        // 失败未到上限：保留（查询侧仍可直读兜底）。
        for _ in 0..(DIRTY_MAX_FAILS - 1) {
            assert!(!dirty_note_fail(key.0, key.1));
        }
        assert!(dirty_snapshot()
            .iter()
            .any(|((v, f), _)| *v == key.0 && *f == key.1));
        // 到上限：放弃脏标记，否则这个 FRN 会把之后每次查询都拖上一个必然失败的抽取。
        assert!(dirty_note_fail(key.0, key.1));
        assert!(!dirty_snapshot()
            .iter()
            .any(|((v, f), _)| *v == key.0 && *f == key.1));
    }

    #[test]
    fn aux_dir_bytes_cache_avoids_disk_io_when_disallowed() {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(td.path().join("a.bin"), vec![0u8; 1234]).unwrap();
        assert_eq!(aux_dir_bytes_cached(td.path(), true), 1234);
        // 文件删掉但 TTL 内缓存仍返回旧值；构建期 allow_io=false 更是零磁盘访问。
        std::fs::remove_file(td.path().join("a.bin")).unwrap();
        assert_eq!(aux_dir_bytes_cached(td.path(), false), 1234);
        let missing = td.path().join("cache-not-populated-yet");
        assert_eq!(aux_dir_bytes_cached(&missing, false), 0);
    }

    #[test]
    fn content_subdir_matches_aux_dir_layout() {
        let td = tempfile::tempdir().unwrap();
        let base = td.path().join("content");
        let ini = content_subdir(&base, findx2_content::AUX_INITIALS_SUFFIX);
        let full = content_subdir(&base, findx2_content::AUX_FULL_SUFFIX);
        let expect = |suffix: &str| {
            let mut s = base.as_os_str().to_owned();
            s.push(suffix);
            PathBuf::from(s)
        };
        assert_eq!(ini, expect(findx2_content::AUX_INITIALS_SUFFIX));
        assert_eq!(full, expect(findx2_content::AUX_FULL_SUFFIX));
    }
}

#[cfg(test)]
mod token_route_tests {
    use super::{classify_token, TokKind};

    /// 汉字（含标点混排）走主库字面子串。
    #[test]
    fn chinese_tokens_are_literal() {
        for q in ["马春田", "有限公司", "项目", "税务管理", "马春田，"] {
            assert_eq!(classify_token(q), TokKind::Text, "{q}");
        }
    }

    /// 全拼（连写 / 单音节 / 大小写混合 / ü→v）走全拼辅库。
    #[test]
    fn full_pinyin_goes_to_full_index() {
        for q in [
            "machuntian",
            "zhangsan",
            "MaChunTian",
            "quanwen",
            "ma",
            "chun",
            "lv",
        ] {
            assert_eq!(classify_token(q), TokKind::Full, "{q}");
        }
    }

    /// 首字母连写（无元音）走首字母辅库。
    #[test]
    fn initials_go_to_initials_index() {
        for q in ["mct", "lxy", "zhx"] {
            assert_eq!(classify_token(q), TokKind::Ini, "{q}");
        }
    }

    /// 首字母 + 全拼混写（`mchuntian` = m+chun+tian）走全拼库（单字母按前缀展开）；
    /// 真英文（`config`/`rust`/`flutter`）必须留在字面，不能被宽松切分吃掉。
    #[test]
    fn mixed_initials_full_goes_to_full_index() {
        for q in ["mchuntian", "lxyzhang", "lxymachuntian"] {
            assert_eq!(classify_token(q), TokKind::Mixed, "{q}");
        }
        for q in ["machuntian", "zhangsan"] {
            assert_eq!(classify_token(q), TokKind::Full, "{q}");
        }
        // 真英文不能被判成「纯拼音全拼」（章全拼会绕过字面、召回一堆噪声）；
        // 混写分支本身字面优先，所以偶被宽松切分蹭到也无损。
        for q in ["config", "rust", "flutter", "pdf", "xlsx", "gradle"] {
            let k = classify_token(q);
            assert!(k != TokKind::Full, "{q} 不该被判成全拼，实得 {k:?}");
        }
    }

    /// 混写/半截形态的查询序列契约（`content:` 路由到全拼整词倒排的输入）。
    #[test]
    fn pinyin_sequence_forms() {
        use super::{classify_token, initials_query, pinyin_sequence_query};
        for (q, seq) in [
            ("mchuntian", "m chun tian"),
            ("machuntian", "ma chun tian"),
            ("machunti", "ma chun ti"),
            ("mchunti", "m chun ti"),
            ("mchunt", "m chun t"),
            ("mact", "ma ct"),
            ("macti", "ma cti"),
            ("mactd", "ma ctd"),
        ] {
            assert_eq!(pinyin_sequence_query(q), seq, "{q}");
        }
        assert_eq!(classify_token("machuntian"), TokKind::Full);
        assert_eq!(classify_token("mchuntian"), TokKind::Mixed);
        assert_eq!(classify_token("mact"), TokKind::Mixed);
        assert_eq!(classify_token("mct"), TokKind::Ini);
        assert_eq!(initials_query("mchuntian"), "mct");
        assert_eq!(initials_query("mact"), "mct");
    }

    /// 真英文 / 带数字的路径串等价字面：不掺拼音，避免噪声。
    /// （`rust` 会被宽松切分成 `ru`+`st` 而判 Mixed，但 Mixed 在「切不出多音节」时
    /// 直接走字面、不查辅库，行为等价 Latin。）
    #[test]
    fn english_and_path_tokens_are_literal() {
        for q in ["config", "rust", "machuntian001", "gradle-9.1.0"] {
            let k = classify_token(q);
            assert!(
                matches!(k, TokKind::Latin | TokKind::Mixed),
                "{q} 实得 {k:?}"
            );
        }
    }
}
