//! 前台模式：加载索引、USN、命名管道、Everything IPC。

use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::OnceLock;
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use findx2_core::{
    load_index_bin_with_progress, v6_load, v6_save_full, v6_save_full_at, v6_try_commit,
    CommitOutcome, SearchEngine, V6Layout,
};
use tracing::{error, info};

use crate::load_state;
use crate::watch_health::set_watch_error;

/// 运行时开关：来自 CLI（`--no-everything-ipc` / `--no-backfill` / `--exclude-dir`）。
/// 抽 struct 而不是继续加位置参数，是因为 `run_foreground` 已经 5 个参数了，再扩会失控。
#[derive(Debug, Clone, Default)]
pub(crate) struct RunFlags {
    pub no_everything_ipc: bool,
    pub no_backfill: bool,
    pub no_watch: bool,
    pub usage_memory_mib: Option<usize>,
    pub usage_idle_minutes: u64,
    pub shutdown_file: Option<std::path::PathBuf>,
    pub fixture_events: Option<std::path::PathBuf>,
    /// CLI 注入的排除目录（与 sidecar 里的取并集，由 IndexStore 持有运行时副本）。
    pub extra_excluded_dirs: Vec<String>,
    /// Fold 调度策略（WAL 心跳之外的整段拷贝触发条件）。
    pub fold_policy: FoldPolicy,
}

/// Fold 调度策略：三档触发任一即 fold（take + commit 全量整段拷贝）。
/// - `fold_bytes`: WAL 攒到这么大（默认 256MB）；
/// - `fold_max`: 距上次 fold 最久这么长（默认 2h；`Duration::MAX` = 不按时间触发）；
/// - `fold_dirty`: 内存日志攒到这么多条（默认 1M，防 RAM 无限涨）。
/// 全是可配开关（`--fold-*`），默认即当前验证过的值。
#[derive(Debug, Clone, Copy)]
pub(crate) struct FoldPolicy {
    pub fold_bytes: u64,
    pub fold_max: Duration,
    pub fold_dirty: usize,
}
impl Default for FoldPolicy {
    fn default() -> Self {
        Self {
            fold_bytes: 256 << 20,
            fold_max: Duration::from_secs(7200),
            fold_dirty: 1 << 20,
        }
    }
}
impl FoldPolicy {
    pub(crate) fn from_cli(size_mb: u64, interval_min: u64, dirty: usize) -> Self {
        Self {
            fold_bytes: size_mb.max(1) << 20,
            fold_max: if interval_min == 0 {
                Duration::MAX
            } else {
                Duration::from_secs(interval_min.saturating_mul(60))
            },
            fold_dirty: dirty.max(1),
        }
    }
}

/// 全卷重建冻结集（P0-2 JournalGap 重建协议，按卷独立）。
/// 置位期间：该卷 watch 线程排空管道但不 apply、不推进 last_usn（事件靠 journal 重放补回，
/// 见 `rebuild_volume`）；其它卷不受影响。重建稀有，全局一个集合足够。
fn rebuild_frozen_volumes() -> &'static Mutex<std::collections::HashSet<char>> {
    static FROZEN: OnceLock<Mutex<std::collections::HashSet<char>>> = OnceLock::new();
    FROZEN.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

fn freeze_volume(letter: char, on: bool) {
    let key = letter.to_ascii_uppercase();
    if let Ok(mut g) = rebuild_frozen_volumes().lock() {
        if on {
            g.insert(key);
        } else {
            g.remove(&key);
        }
    }
}

fn is_volume_frozen(letter: char) -> bool {
    rebuild_frozen_volumes()
        .lock()
        .map(|g| g.contains(&letter.to_ascii_uppercase()))
        .unwrap_or(false)
}

/// 返回时先断开发送端，再 join。调用方不能在还握着索引写锁时丢弃它。
/// 已经进入 `OpenFileById` 的调用会跑完；其余排队文件由 worker 写成未验证后退出。
struct JoinedStatWorker {
    tx: Option<std::sync::mpsc::SyncSender<crate::stat_queue::StatMessage>>,
    handle: Option<JoinHandle<()>>,
}
impl JoinedStatWorker {
    fn tx(&self) -> &std::sync::mpsc::SyncSender<crate::stat_queue::StatMessage> {
        self.tx.as_ref().expect("stat sender live until shutdown")
    }
}
impl Drop for JoinedStatWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_stat_worker(
    engine: Arc<SearchEngine>,
    volume_device_path: String,
    stop: Arc<AtomicBool>,
) -> JoinedStatWorker {
    let (tx, rx) = std::sync::mpsc::sync_channel::<crate::stat_queue::StatMessage>(
        (4 * 1024 * 1024) / std::mem::size_of::<crate::stat_queue::StatMessage>(),
    );
    let device = volume_device_path.clone();
    let handle = std::thread::Builder::new()
        .name("findx2-stat-worker".into())
        .spawn(move || {
            crate::stat_queue::run_stat_worker(rx, engine, volume_device_path, stop, 5_000, move |frns, ids, indices, cancel| {
                findx2_windows::fill_metadata_by_id_pooled(&device, frns, ids, indices, None, cancel)
            });
        })
        .ok();
    JoinedStatWorker { tx: Some(tx), handle }
}

/// 串行化 `index.bin` 写盘：service 启动时按卷数 spawn 多个 USN watch 线程，
/// 每个线程都按 `save_interval_secs` 周期写**同一份** `index.bin`。旧实现没锁，
/// 三个卷在同一刻同时调 `save_index_bin` 会互相截断把文件写坏，下次启动报
/// `failed to fill whole buffer`。这里用 Mutex 强制串行：拿不到锁的卷直接跳过本轮。
fn persist_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// trigram 后台重建防重入标志：多卷 USN 线程 + 启动补建共享同一份全索引边车，
/// 同时跑两份构建只会互相覆盖 tmp / rename 打架。
fn trigram_rebuilding() -> &'static std::sync::atomic::AtomicBool {
    static FLAG: OnceLock<std::sync::atomic::AtomicBool> = OnceLock::new();
    FLAG.get_or_init(|| std::sync::atomic::AtomicBool::new(false))
}

struct TrigramRebuildGuard(());
impl TrigramRebuildGuard {
    fn acquire() -> Option<Self> {
        use std::sync::atomic::Ordering;
        if trigram_rebuilding().swap(true, Ordering::AcqRel) {
            None // 已有重建在进行
        } else {
            Some(Self(()))
        }
    }
}
impl Drop for TrigramRebuildGuard {
    fn drop(&mut self) {
        trigram_rebuilding().store(false, std::sync::atomic::Ordering::Release);
    }
}

/// 触发 trigram 边车后台重建（缺失补建 / 增量超阈值）。非阻塞：立刻返回。
/// 防重入由 [`TrigramRebuildGuard`] 保证，重建期间再次触发直接忽略
/// （溢出场景 pending 会继续积累到下一轮 save 周期再触发，无丢失）。
fn spawn_trigram_rebuild(engine: Arc<SearchEngine>, index: PathBuf, reason: &'static str) {
    let Some(guard) = TrigramRebuildGuard::acquire() else {
        return;
    };
    let lifecycle=match crate::runtime_lifecycle::reserve(&engine,"trigram-publisher") {Ok(v)=>v.map(|p|p.require_result()),Err(_)=>return};
    let spawned = std::thread::Builder::new()
        .name("findx2-trigram-rebuild".into())
        .spawn(move || {
            let mut lifecycle=lifecycle.map(|p|p.activate());
            let _guard = guard;
            info!("trigram：后台重建开始（{reason}）");
            crate::win_service::append_service_log(&format!("trigram 后台重建开始（{reason}）"));
            let t0 = Instant::now();
            let result=engine.rebuild_trigram_sidecar(&index);
            match &result{Ok(())=>crate::runtime_lifecycle::success_optional(&mut lifecycle),Err(e)=>crate::runtime_lifecycle::error_optional(&mut lifecycle,e.to_string())}
            match result {
                Ok(()) => {
                    let msg = format!("trigram 后台重建完成，耗时 {:.1}s", t0.elapsed().as_secs_f64());
                    info!("{msg}");
                    crate::win_service::append_service_log(&msg);
                }
                Err(e) => {
                    let msg = format!("trigram 后台重建失败（下一轮再试）: {e}");
                    error!("{msg}");
                    crate::win_service::append_service_log(&msg);
                }
            }
        });
    if spawned.is_err() {
        // spawn 失败时 guard 还没进线程，手动释放（否则标志永远卡在 true）。
        trigram_rebuilding().store(false, std::sync::atomic::Ordering::Release);
    }
}

/// save 周期后调用：增量超阈值时后台重建（阈值见 [`findx2_core::IndexStore::tri_pending_overflow`]，
/// 默认 max(条目数/32, 65536)）。未超阈值是常态，检查本身只是一次位图 len 读取。
fn maybe_rebuild_trigram(engine: &Arc<SearchEngine>, index: &Path) {
    if engine.index_store().tri_pending_overflow() {
        crate::win_service::append_service_log("trigram 待验证超阈值，触发后台重建");
        spawn_trigram_rebuild(engine.clone(), index.to_path_buf(), "USN 增量超过阈值");
    }
}

/// 多个卷的批量重建（自动重建 / 旧拓扑升级）期间，单卷 rebuild_volume
/// 不应各自拉起逐文件回填；统一由批量流程结束后决定。
static BULK_REBUILD_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 前台运行。（非 Windows 下不提供本模块）
/// 控制台模式用的「永不停止」标志：无 Ctrl+C 优雅停（journal 重放兜底），签名对齐服务模式。
pub(crate) fn never_stop_flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

// A shutdown-file request must publish the same shared STOP observed by
// watch workers; merely leaving the waiter made every shutdown consume 10 s.
fn shutdown_requested(stop: &AtomicBool, marker: Option<&Path>) -> bool {
    if stop.load(Ordering::SeqCst) { return true; }
    if marker.is_some_and(|path| path.exists()) {
        stop.store(true, Ordering::SeqCst);
        return true;
    }
    false
}

fn acquire_index_owner(index:&Path)->anyhow::Result<std::fs::File>{
    use std::os::windows::fs::OpenOptionsExt;
    let parent=index.parent().ok_or_else(||anyhow::anyhow!("index parent unavailable"))?.canonicalize()?;
    let name=index.file_name().ok_or_else(||anyhow::anyhow!("index filename missing"))?;
    let path=parent.join(format!("{}.runtime-owner",name.to_string_lossy()));
    std::fs::OpenOptions::new().read(true).write(true).create(true).share_mode(0).open(path).map_err(|e|anyhow::anyhow!("exclusive index runtime owner refused: {e}"))
}

pub(crate) fn run_foreground(
    index: PathBuf,
    volume: String,
    pipe_name: String,
    save_interval_secs: u64,
    full_stat: bool,
    max_scan_threads: usize,
    flags: RunFlags,
    stop: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    if flags.no_watch && normalize_pipe_path(&pipe_name).eq_ignore_ascii_case(r"\\.\pipe\findx2") {
        anyhow::bail!("strict fixture must not use the formal findx2 pipe");
    }
    if flags.no_watch && (!flags.no_backfill || !flags.no_everything_ipc) {
        anyhow::bail!("--no-watch requires --no-backfill --no-everything-ipc (strict isolation)");
    }
    // F2：首次建库直写 v7 分段目录（manifest/published 存在即视为已有索引），不再要求 v5 `index.bin`。
    let initial_v6 = V6Layout::for_index(&index);
    let needs_initial_build = !index.exists() && !initial_v6.manifest_exists();
    if needs_initial_build && flags.no_watch {
        return Err(anyhow::anyhow!(
            "索引文件 {} 不存在；strict fixture 模式不会自动建库，请先准备索引。",
            index.display(),
        ));
    }

    // Exclusive OS handle spans load, all publishers, prepared STOP and teardown.
    // Different pipe names cannot open the same index in another new-engine process.
    // 首次建库要写同一个 index 文件，不能一边持有独占句柄一边写：建库完成后再加锁。
    let mut index_owner = if needs_initial_build {
        None
    } else {
        Some(acquire_index_owner(&index)?)
    };

    // P1-3：登记 index 位置，供自愈计数器（Status 展示 + 下次启动强制重建判定）定位健康文件。
    crate::rebuild_health::note_index_path(&index);
    // P1-D：launch 历史边车跟随同一 index 落盘。
    crate::launch_hist::note_launch_index(&index);

    // Crash tracer: a panic in a service process otherwise vanishes (SCM only
    // reports "terminated unexpectedly"). Leave the payload + location in the
    // service log so the next boot explains the last death.
    std::panic::set_hook(Box::new(|info| {
        let payload = info.payload();
        let text = payload.downcast_ref::<String>().cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "unknown panic payload".to_string());
        let mut msg = format!("PANIC: {text}");
        if let Some(loc) = info.location() {
            msg.push_str(&format!(" @ {}:{}", loc.file(), loc.line()));
        }
        crate::win_service::append_service_log(&msg);
    }));

    // 关键：管道在 load_index_bin 之前就开起来。
    // 大索引（千万级）反序列化要十几秒甚至几十秒，旧顺序下 GUI / IPC 会一直撞「管道超时」。
    // 现在改为：先挂 EngineSlot（None）→ 起 pipe 线程 → 加载索引 → 注入 Some(engine)。
    let slot: crate::ipc_dispatch::EngineSlot = Arc::new(RwLock::new(None));

    let pipe_path_join = normalize_pipe_path(&pipe_name);
    let slot_pipe = slot.clone();
    // detached：不 join。停机时进程退出由 OS 收割，命名管道句柄随进程关闭。
    let _pipe_thread = std::thread::Builder::new()
        .name("findx2-named-pipe".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    error!("tokio runtime 创建失败: {e}");
                    return;
                }
            };
            if let Err(e) = rt.block_on(crate::pipe_server::pipe_accept_loop(
                pipe_path_join,
                slot_pipe,
            )) {
                error!("pipe_accept_loop: {e}");
            }
        })
        .map_err(|e| anyhow::anyhow!("spawn named pipe 线程失败: {e}"))?;

    let mut policy = findx2_core::policy_io::load_or_migrate(&index, &flags.extra_excluded_dirs);
    // 自身数据目录自排除：内容库段文件（content\seg-*.fxlight）、manifest、备份、
    // spill 都在用户盘上，不排掉就会「索引索引自己」——段合并写新段 → USN 事件 →
    // 增量再收一遍 → 再合并，形成自我喂养的抖动，搜索结果里还会冒出 fxlight 之类垃圾命中。
    // 幂等：已有覆盖同一目录的规则时返回 false，不会每次启动都改策略、触发全表复核。
    {
        let content_dir = findx2_content::content_dir_for(&index);
        let mut changed = policy.ensure_auto_exclude_dir(
            "auto:findx-self-data",
            content_dir.to_string_lossy().to_string(),
            findx2_policy::Scopes::ALL,
            "FindX 自身内容索引目录（不索引自己）",
        );
        if let Some(parent) = content_dir.parent().filter(|p| p.file_name().is_some()) {
            changed |= policy.ensure_auto_exclude_dir(
                "auto:findx-self-root",
                parent.to_string_lossy().to_string(),
                findx2_policy::Scopes::ALL,
                "FindX 自身数据目录（备份 / spill / 索引文件）",
            );
        }
        if changed {
            info!(
                content_dir = %content_dir.display(),
                "排除策略补齐「自身数据目录自排除」；本次启动会做一次全表排除位复核"
            );
        }
        // 绝对目录只覆盖当前配置位置；历史遗留/搬家前的位置（实测拼音辅库还留在
        // C:\findx\content.pinyin-*）只能按名字模式兜住，否则段文件还是会被当文档收进来。
        let mut glob_changed = policy.ensure_auto_exclude_glob(
            "auto:findx-self-segments",
            r"**\*.fxlight",
            findx2_policy::Scopes::ALL,
            "FindX 轻量内容库段文件（不索引自己）",
        );
        for (id, pattern, note) in [
            (
                "auto:findx-self-pinyin-initials",
                r"**\*.pinyin-initials\**",
                "FindX 拼音辅库（首字母）",
            ),
            (
                "auto:findx-self-pinyin-full",
                r"**\*.pinyin-full\**",
                "FindX 拼音辅库（全拼）",
            ),
            (
                "auto:findx-self-tantivy-backup",
                r"**\*.tantivy-backup\**",
                "FindX 旧 Tantivy 索引备份",
            ),
        ] {
            glob_changed |= policy.ensure_auto_exclude_glob(
                id,
                pattern,
                findx2_policy::Scopes::ALL,
                note,
            );
        }
        if glob_changed {
            info!("排除策略补齐「自身数据文件」模式规则（段文件/拼音辅库/旧索引备份）");
        }
    }
    if needs_initial_build {
        // 首个实例持锁建库；第二个实例直接失败，不并发扫描/写同一 index。
        let _build_lock = acquire_initial_build_lock(&index)?;
        build_initial_index(&index, &volume, full_stat, max_scan_threads, &policy)?;
        index_owner = Some(acquire_index_owner(&index)?);
        if stop.load(Ordering::SeqCst) {
            info!("首次建库完成后收到停机指令，跳过启动直接退出");
            return Ok(());
        }
    }
    let _index_owner = index_owner;

    crate::load_state::note_custom_phase("正在加载索引分片");
    info!("加载索引 {:?}", index);
    // 映射后备大列放在内容数据盘同级目录（通常空间充足），避免 C 盘临时空间紧张；
    // 显式设置 FINDX2_SPILL_DIR 时以环境变量为准（set_spill_dir 只接受首次设置）。
    if std::env::var_os("FINDX2_SPILL_DIR").is_none() {
        let content_dir = findx2_content::content_dir_for(&index);
        if let Some(parent) = content_dir.parent().filter(|p| p.exists()) {
            findx2_core::spill::set_spill_dir(parent.join("spill"));
        }
    }
    let load_t0 = Instant::now();
    // v6 优先（增量分段文件）；v5 老库或 v6 损坏时回退 v5 并重建 v6（自愈，一次性全量写）。
    // v5 回退路径保留上游的 load_state 进度上报（千万级库加载要几十秒，Status 不能静默）。
    let v6 = V6Layout::for_index(&index);
    crate::run::note_index_layout_dir(v6.dir.clone());
    // X7 两段式启动：当前代校验/加载较慢时，先把仍保留在 gen/ 的上一代完整快照挂进
    // EngineSlot（只读可搜），随后正常加载当前代并在下方用新引擎替换；旧快照加载失败
    // 或不存在时静默回退到原子加载，不影响启动正确性。
    match findx2_core::persist_tx::load_previous_generation(&v6) {
        Ok(Some(prev)) => {
            let prev_entries = prev.entries.len();
            *slot.write().expect("EngineSlot 写锁中毒") =
                Some(Arc::new(SearchEngine::new(prev)));
            info!("X7 两段式启动：已先挂上一代快照（{prev_entries} 条目），当前代加载中");
        }
        Ok(None) => {}
        Err(e) => {
            info!("X7 两段式启动：上一代快照不可用，跳过（{e}）");
        }
    }
    let mut store = match v6_load(&v6) {
        Ok(s) => {
            load_state::note_entry_count(s.entry_count() as u64);
            load_state::note_finished();
            info!(
                "索引加载完成：{} 条目（v6，耗时 {:.2}s）",
                s.entry_count(),
                load_t0.elapsed().as_secs_f64()
            );
            s
        }
        Err(e) => {
            if v6.manifest_exists() {
                info!("v6 加载失败，回退 v5 并重建（{e:#}）");
            }
            crate::load_state::note_custom_finished();
            let s = match load_index_bin_with_progress(&index, &|p| {
                load_state::note_phase(p);
            }) {
                Ok(s) => {
                    load_state::note_entry_count(s.entry_count() as u64);
                    s
                }
                Err(e) => {
                    load_state::note_finished();
                    return Err(e.into());
                }
            };
            info!(
                "索引加载完成：{} 条目（v5，耗时 {:.2}s），开始 v6 转换…",
                s.entry_count(),
                load_t0.elapsed().as_secs_f64()
            );
            let t0 = Instant::now();
            let gen = v6_save_full(&v6, &s)?;
            load_state::note_finished();
            info!(
                "v5→v6 一次性转换完成（generation {gen}，耗时 {:.2}s）；后续增量落盘不再全量重写",
                t0.elapsed().as_secs_f64()
            );
            s
        }
    };
    // F3：加载/转换结束后把一次性工作集还给系统（冷页进 standby，再访问不落盘）。
    findx2_core::mem::trim_working_set();
    // v6 变更记录从此刻开始：之后的 mark/compact/USN 都会进日志，commit 时回放进分段文件。
    crate::load_state::note_custom_phase("正在回放变更日志");
    replay_wal_at_boot(&v6, &mut store);
    // WAL 回放可能追加了条目/名字；若超过加载时预留的 3% 余量触发了 Vec 翻倍，
    // 这里把它收回到紧凑容量 + 余量（无膨胀时是空操作）。
    store.reclaim_excess_capacity();
    // Boot is not a fold: the clock starts now so the first periodic ticks
    // only heartbeat. (A restart backlog folds on size/journal bounds.)
    stamp_fold_clock();
    store.set_track_mutations(true);

    // WSL 发行版索引：agent 在发行版内部扫描（并行 getdents64），结果以伪卷
    // 合并，显示根为 \\wsl.localhost\<发行版>。没有 NTFS journal，不参与 USN watch。
    #[cfg(windows)]
    {
        match crate::wsl_import::merge_imports(store, &index) {
            Ok((merged, imported)) => {
                store = merged;
                if imported > 0 {
                    info!("WSL 索引已合并：{imported} 个发行版");
                    if let Err(e) = v6_save_full(&v6, &store) {
                        tracing::warn!("WSL 索引落盘失败（本次仍可用，下次启动会重试）: {e}");
                    }
                }
            }
            Err(e) => return Err(e.context("WSL 索引导入")),
        }
    }

    // 老库补 build id（compact / v5→v6 不改命名空间，保留已有值）。
    {
        let volumes: Vec<String> = store
            .volumes
            .iter()
            .map(|v| ((v.volume_letter as char).to_ascii_uppercase()).to_string())
            .collect();
        let _ = findx2_core::build_id::ensure(&index, "load", volumes);
    }
    // 统一排除策略：只有策略内容变化时才全表复核墓碑/复活；否则仅编译 matcher。
    // 大库全表路径解析要几十秒到几分钟，不能每次启动都做。
    store.excluded_dirs = policy.legacy_excluded_dirs();
    let excluded_count_before = store.policy_excluded.len();
    if findx2_core::policy_io::applied_matches(&index, &policy, excluded_count_before) {
        store
            .set_policy(policy.clone())
            .map_err(|e| anyhow::anyhow!("排除策略编译失败: {e}"))?;
        info!("排除策略未变化且索引排除位一致（{excluded_count_before} 条），跳过全表复核");
    } else {
        let delta = store
            .apply_policy(policy.clone())
            .map_err(|e| anyhow::anyhow!("排除策略编译失败: {e}"))?;
        let excluded_count = store.policy_excluded.len();
        info!(
            "排除策略应用到现有索引：命中 {} 条（此前 {} 条），+{} / -{} 条",
            excluded_count,
            excluded_count_before,
            delta.file_excluded.len(),
            delta.file_included.len()
        );
        if let Err(e) = findx2_core::policy_io::save(&index, &policy) {
            tracing::warn!("排除策略边车写入失败（下次启动将重试）：{e}");
        }
        findx2_core::policy_io::mark_applied(&index, &policy, excluded_count);
    }

    // 墓碑自动压缩：体检命中（≥10 万条目且墓碑比 >15%）就在启动窗口内无感回收，
    // Status 显示「自动压缩墓碑」阶段（load_state 上报），GUI 状态栏可见。
    // v6 布局必须通过 v6_save_full 发布新 generation 才能持久化；写旧 index.bin 对
    // v6 加载路径不可见，会造成每次启动重复压缩。
    // 落盘失败只降级提示（内存已回收，下次启动重试）；守卫触发则 Err 退出，
    // 宁可不服务也不带可疑索引上线（历史事故教训，见 startup_compact 模块注释）。
    // 压缩阶段有自己的 label（自动压缩墓碑）；先结束 v6 加载阶段。
    crate::load_state::note_custom_finished();
    match crate::startup_compact::auto_compact_if_needed_for_v6(&mut store, &index, &v6)? {
        crate::startup_compact::AutoCompactOutcome::Skipped => {}
        crate::startup_compact::AutoCompactOutcome::Compacted { saved_ok, .. } => {
            if !saved_ok {
                if let Some(v) = store.volumes.first() {
                    let letter = (v.volume_letter as char).to_ascii_uppercase();
                    set_watch_error(
                        letter,
                        Some("索引已自动压缩，但落盘失败（请检查磁盘空间）；下次启动将重试".into()),
                    );
                }
            }
            // 压缩临时构建的 Vec 已转成映射列；把私有堆还给系统再进入引擎阶段。
            findx2_core::mem::trim_working_set();
        }
    }

    // 停止检查点：加载（可能几十秒）完成后若已收到 STOP，直接退出——
    // 大库加载不可中断，这里保证至多多等一轮加载而不是整套启动流程走完。
    if stop.load(Ordering::SeqCst) {
        info!("加载完成后检测到停机指令，跳过启动直接退出");
        return Ok(());
    }

    let engine = Arc::new(SearchEngine::new(store));
    let lifecycle=crate::runtime_lifecycle::Owner::attach(engine.clone(),index.clone(),stop.clone()).map_err(anyhow::Error::msg)?;
    // WSL 增量：agent 在发行版里把 inotify 事件追加到 wsl/<distro>.events.jsonl，
    // 这里按偏移 tail 并复用 USN 的 apply_volume_change 路径。
    #[cfg(windows)]
    if !flags.no_watch {
        crate::wsl_events::spawn(engine.clone(), index.clone(), stop.clone());
    }

    // 2.5.14/15 的 MFT extent 扫描在部分卷上产生 phantom 根目录与异常 size
    // （如 C:\amd64_~1.701\x.js = 55 PiB）。2.5.16 默认回到 ENUM，并对已落盘
    // 的坏库做一次同步重建；重建期间 Status 显示“修复异常索引”。
    if !flags.no_watch {
        if let Some((size, path)) = index_absurd_size(&engine) {
            tracing::warn!("索引含异常文件大小 {size}（{path}）；自动重建受影响卷…");
            crate::load_state::note_index_repair_started();
            let (monitor_stop, monitor) = spawn_scan_entries_monitor();
            let letters: Vec<char> = {
                let g = engine.index_store();
                let mut letters: Vec<char> = g
                    .volumes
                    .iter()
                    .map(|v| (v.volume_letter as char).to_ascii_uppercase())
                    .collect();
                letters.sort_unstable();
                letters.dedup();
                letters
            };
            for letter in letters {
                if let Err(e) = rebuild_volume(&engine, letter, &index) {
                    tracing::error!("异常索引自动重建失败（卷 {letter}）：{e:#}");
                }
            }
            stop_scan_entries_monitor(&monitor_stop, monitor);
            crate::load_state::note_initial_build_finished();
        }
    }

    // 先按实际条目修复 ready 标志位：重建成功但旧标志位残留 false 时，
    // 不应该再触发一轮完整重建（用户反馈“每次打开都重建”）。
    if !engine.index_store().metadata_ready || !engine.index_store().allocated_ready {
        let (meta, alloc) = engine.recompute_ready_flags_from_data();
        info!(
            metadata_ready = meta,
            allocated_ready = alloc,
            "从条目数据重算 ready 标志位"
        );
    }
    // 运行期 stat 队列溢出可能把少数条目打成未验证并落盘 metadata_ready=false。
    // 残留比例若已低于回填的 2% 接受阈值，整库重扫最后也会接受残留；直接在启动时
    // 接受，避免每次重启都重跑回填 + 构建占用树，造成 3GB 级内存峰值。
    if !engine.index_store().metadata_ready {
        let (unverified, files) = engine.unverified_metadata_stats();
        if files > 0 && unverified.saturating_mul(50) <= files {
            match engine.accept_residual_metadata() {
                Ok(n) => info!(
                    unverified,
                    files,
                    cleared = n,
                    "未验证元数据占比低于 2%，启动时直接接受残留（跳过整库回填）"
                ),
                Err(e) => tracing::warn!(error = %e, "启动时接受残留元数据失败，仍走回填"),
            }
        }
    }
    // 占用树按需构建：元数据已就绪时启动不建，首次打开占用页再建；
    // 回填依赖占用树（freshness/coverage），所以只有未就绪时才在此立即启用。
    let usage_needed = {
        let g = engine.index_store();
        // 只有元数据未就绪（回填依赖占用树）才在启动时立即构建；
        // allocated 缺失不影响逻辑大小，按需懒加载。
        !g.metadata_ready
    };
    let (entry_count, dir_count) = {
        let g = engine.index_store();
        (g.entries.len(), g.dirs.len())
    };
    // 预算无论是否立即构建都要算：懒加载首次构建时使用同一份预算。
    let usage_budget = if let Some(mib) = flags.usage_memory_mib {
        mib.checked_mul(1024 * 1024)
            .ok_or_else(|| anyhow::anyhow!("usage byte budget overflow"))?
    } else {
        use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut m = MEMORYSTATUSEX::default();
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        unsafe { GlobalMemoryStatusEx(&mut m) }.map_err(|e| {
            anyhow::anyhow!("available RAM query failed; specify --usage-memory-mib: {e}")
        })?;
        let available = m.ullAvailPhys as usize;
        let quarter = available / 4;
        let floor = usage_budget_floor(entry_count, dir_count);
        if floor <= available.saturating_mul(3) / 4 {
            quarter.max(floor)
        } else {
            quarter
        }
    };
    crate::usage_lifecycle::set_budget(usage_budget);
    info!(
        usage_extra_budget_bytes = usage_budget,
        entry_count,
        dir_count,
        "logical tree budget (additional resident/staging, not total process RSS)"
    );
    if usage_needed {
        if let Err(e) = engine.enable_usage(usage_budget) {
            let msg = format!("logical usage tree unavailable: {e} (budget={usage_budget}, entries={entry_count}, dirs={dir_count})");
            tracing::error!("{msg}; search continues without indexed usage");
            crate::win_service::append_service_log(&msg);
        } else {
            crate::usage_lifecycle::mark_active();
        }
    }
    let usage_idle = std::env::var("FINDX_USAGE_IDLE_MINUTES")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(flags.usage_idle_minutes);
    crate::usage_lifecycle::start_janitor(engine.clone(), usage_idle);
    // 空闲 30s 后把映射大列的工作集页转入 standby，常驻内存回落到几十 MB 量级。
    crate::idle_trim::start_janitor();
    {
        let mut g = slot.write().expect("EngineSlot 写锁中毒");
        *g = Some(engine.clone());
    }
    // 内容索引：存在则挂载 + 增量跟随；不存在则 `content:` 自动走慢路径。
    // 过期（schema/文件索引变化）只标记 stale，由 GUI 提示用户点“重建”；
    // 全文重建会读大量文件并跑 OCR，不能在每次升级启动时自动触发。
    crate::content_index::init(&index, engine.clone());
    // 启动预热：把内容段头/条目表这些冷页先读进来，免得用户第一次搜索吃 100ms+ 冷长尾。
    crate::content_index::spawn_warmup(engine.clone());
    // 可选 OCR：恢复用户选择；已启用但组件缺失时后台自动补装。
    crate::ocr_component::init(&index);
    // 可选压缩包条目目录：恢复选择；已启用但未建时后台补建。
    crate::archive_index::init(&index, engine.clone());

    // legacy 多卷索引拓扑自动升级：2.4.x 旧库没有每卷自父根（顶层目录 parent_idx==0
    // 哨兵），usage（目录占用树）等新特性在旧拓扑上无法构建——启动期的 enable_usage
    // 在上面刚失败过（搜索不受影响，rebuild_scoped_identity_maps 已退回 slot-0 全局表）。
    // 装好新引擎后按卷顺序后台重建：rebuild_volume 走 MFT 重扫 + 物理摘除旧卷 + 合并
    // 换入（merge 的 +dir_base 平移会为每卷产生自父根），全部完成后索引即为新格式，
    // 最后一卷的 rebuild_volume 内置 enable_usage 重试自然成功。期间旧索引持续服务，
    // 冻结协议保证重建窗口的事件由 frozen 游标回放，零丢失。个别卷失败（如移动盘
    // 不在线）只保留旧数据并记日志，下次启动自动重试（部分升级后 roots 仍对不上
    // 卷数，legacy 标志继续置位）。
    // 注意：进度**不得**写 watch_error——Status.healthy 按 watch 位图汇总，任何卷带
    // error 都会把 healthy 打成 false，安装器 Verify 的 Wait-NewServiceReady 门会超时。
    if false && engine.index_store().legacy_global_scope && !flags.no_watch {
        let letters: Vec<char> = {
            let g = engine.index_store();
            let mut letters: Vec<char> = g
                .volumes
                .iter()
                // 只重建真实盘符卷：WSL/Docker 伪卷没有 USN，不参与 Windows 侧扫描。
                .filter(|v| {
                    let c = v.volume_letter.to_ascii_uppercase();
                    (b'A'..=b'Z').contains(&c)
                        && v.root_prefix.len() == 3
                        && v.root_prefix.as_bytes()[1] == b':'
                })
                .map(|v| (v.volume_letter as char).to_ascii_uppercase())
                .collect();
            // 旧库可能残留重复卷状态（同一盘符出现两次）；只重建一次。
            letters.sort_unstable();
            letters.dedup();
            letters
        };
        info!(
            "检测到 2.4.x 旧版多卷索引拓扑（{} 卷 {}）：后台按卷全量重建，转换为新引擎格式（占用等新特性随后可用）…",
            letters.len(),
            letters.iter().map(|c| format!("{c}:")).collect::<Vec<_>>().join(" ")
        );
        let eng = engine.clone();
        let idx = index.clone();
        let stop_flag = stop.clone();
        let total = letters.len();
        std::thread::Builder::new()
            .name("legacy-index-upgrade".into())
            .spawn(move || {
                // 20s 启动宽限：避开安装器 Verify 的就绪窗口（Wait-NewServiceReady 会
                // 轮询 Status；重建期间不可设置 watch_error——healthy 按位图汇总，
                // 任何卷带 error 都会把 healthy 打成 false，安装器 12s 门必超时）。
                // 进度只走日志，不打扰 healthy / 代数回执校验。
                crate::load_state::note_custom_phase("正在升级旧索引");
                crate::load_state::note_rebuild_started("正在升级旧索引", total as u32);
                std::thread::sleep(std::time::Duration::from_secs(20));
                BULK_REBUILD_RUNNING.store(true, Ordering::Release);
                crate::load_state::note_rebuild_volume(0);
                let result = rebuild_all_volumes(&eng, &letters, &idx);
                BULK_REBUILD_RUNNING.store(false, Ordering::Release);
                crate::load_state::note_rebuild_finished();
                crate::load_state::note_custom_finished();
                match result {
                    Ok(()) => info!("旧版索引拓扑升级完成（{total} 卷）：占用树已随全量重建挂载"),
                    Err(e) => {
                        let msg = format!("旧版索引拓扑升级失败: {e:#}（保留旧数据，下次启动重试）");
                        error!("{msg}");
                        crate::win_service::append_service_log(&msg);
                        crate::backfill::spawn_backfill(Arc::clone(&eng), idx.clone(), stop_flag.clone());
                    }
                }
            })
            .map_err(|e| anyhow::anyhow!("spawn legacy-index-upgrade 失败: {e}"))?;
    }

    // 边车缺失 / 加载时被判不可信（重建窗口内崩溃过）：后台补建一次，
    // 本轮搜索先走全表扫描兜底，构建完成后自动切到剪枝路径。
    if !flags.no_watch && engine.index_store().trigram.is_none() {
        spawn_trigram_rebuild(engine.clone(), index.clone(), "启动时边车缺失或校验失败");
    }

    let _everything: Option<JoinHandle<()>> = if flags.no_everything_ipc {
        info!("已通过 --no-everything-ipc 关闭 Everything 兼容窗口（老客户端将无法连接）");
        None
    } else if crate::session_spawn::current_session_id() == 0 {
        info!("当前为 Session 0 系统服务，改在用户会话拉起 Everything 兼容窗口");
        crate::session_spawn::spawn_everything_host_watchdog(pipe_name.clone());
        None
    } else {
        Some(crate::everything_ipc::spawn_everything_ipc(engine.clone()))
    };

    // 老库缺元数据（size/mtime）或物理占用（v7 之前）时，直接按卷静默重建：
    // 一次 $MFT 重扫同步拿全 size/mtime/allocated，比逐文件回填数百万条快，
    // 也不会再出现 `metadata_ready=false` 长期卡住内容索引。重建期间旧索引
    // 继续服务（freeze/回放协议见 rebuild_volume）。
    let auto_rebuild = if flags.no_watch || flags.no_backfill {
        false
    } else {
        let (alloc_ready, metadata_ready, legacy, files) = {
            let g = engine.index_store();
            (
                g.allocated_ready,
                g.metadata_ready,
                g.legacy_global_scope,
                g.entry_count(),
            )
        };
        // 不再依赖 usage 的 metadata_coverage：占用统计可能因启动时内存紧张而
        // 初始化失败，旧逻辑会把“覆盖率不可用”当成 0% 缺口，从而跳过重建、
        // 随后回填报 “metadata coverage epoch unavailable”，用户永久卡住。
        // metadata_ready=false 或缺 v7 allocated 就直接重建。
        // 诊断/一次性修复入口：强制走全量重建（会做 size=0 的 OpenFileById 补采）。
        let forced = std::env::var("FINDX_FORCE_REBUILD").as_deref() == Ok("1");
        // 多卷全量重建路径仍在修：自动重建暂时只允许显式强制触发。
        // 元数据缺口走已修复的逐目录回填，不动正确的卷根/拓扑。
        let rebuild = forced;
        if rebuild {
            info!(
                alloc_ready,
                metadata_ready,
                files,
                "检测到老库元数据/物理占用未就绪：改为静默按卷重建文件索引，不再逐文件回填"
            );
        }
        rebuild
    };

    if flags.no_backfill {
        info!("已通过 --no-backfill 关闭后台元数据回填（fast 首遍后 size/mtime 可能为 0）");
        engine.set_backfill_error(Some(
            "元数据回填已关闭（设置或 --no-backfill）；时间与大小筛选可能不准".into(),
        ));
    } else if auto_rebuild {
        let eng = engine.clone();
        let idx = index.clone();
        let stop_flag = stop.clone();
        let letters: Vec<char> = {
            let g = engine.index_store();
            let mut letters: Vec<char> = g
                .volumes
                .iter()
                .map(|v| (v.volume_letter as char).to_ascii_uppercase())
                .collect();
            letters.sort_unstable();
            letters.dedup();
            letters
        };
        let spawned = std::thread::Builder::new()
            .name("findx2-auto-rebuild".into())
            .spawn(move || {
                crate::load_state::note_custom_phase("正在重建文件索引");
                crate::load_state::note_rebuild_started("正在重建文件索引", letters.len() as u32);
                // 20s 启动宽限：等 USN watch 线程就绪（与旧拓扑升级线程一致）。
                std::thread::sleep(std::time::Duration::from_secs(20));
                BULK_REBUILD_RUNNING.store(true, Ordering::Release);
                crate::load_state::note_rebuild_volume(0);
                let result = rebuild_all_volumes(&eng, &letters, &idx);
                BULK_REBUILD_RUNNING.store(false, Ordering::Release);
                crate::load_state::note_rebuild_finished();
                crate::load_state::note_custom_finished();
                if let Err(e) = result {
                    let msg = format!("自动重建失败: {e:#}（保留旧数据，退回逐文件补采）");
                    error!("{msg}");
                    crate::win_service::append_service_log(&msg);
                    crate::backfill::spawn_backfill(Arc::clone(&eng), idx, stop_flag);
                }
            });
        if let Err(e) = spawned {
            error!("无法启动自动重建线程: {e}；退回逐文件补采");
            crate::backfill::spawn_backfill(engine.clone(), index.clone(), stop.clone());
        }
    } else if !engine.index_store().metadata_ready {
        // 只有元数据缺口才回填；allocated 缺失不阻塞逻辑大小/占用页。
        crate::backfill::spawn_backfill(engine.clone(), index.clone(), stop.clone());
    }

    let volumes_watch: Vec<(String, u8)> = {
        let g = engine.index_store();
        if flags.no_watch {
            Vec::new()
        } else if g.volumes.is_empty() {
            let c = volume
                .chars()
                .find(|ch| ch.is_ascii_alphabetic())
                .unwrap_or('C')
                .to_ascii_uppercase();
            vec![(format!("{}:", c), c as u8)]
        } else {
            g.volumes
                .iter()
                // WSL/Docker 伪卷（0xC0+ 保留盘符、root_prefix 不是盘符）没有 USN journal。
                .filter(|v| {
                    let c = v.volume_letter.to_ascii_uppercase();
                    (b'A'..=b'Z').contains(&c)
                        && v.root_prefix.len() == 3
                        && v.root_prefix.as_bytes()[1] == b':'
                })
                .map(|v| {
                    let ch = (v.volume_letter as char).to_ascii_uppercase();
                    (format!("{}:", ch), ch as u8)
                })
                .collect()
        }
    };

    if flags.no_watch {
        crate::watch_health::set_watch_error(
            'F',
            Some("isolated no-watch mode: no real USN/MFT; fixture events only".into()),
        );
        if let Some(script) = flags.fixture_events.clone() {
            crate::usage_fixture::spawn_events(engine.clone(), script, stop.clone());
        }
    }
    let save_iv = save_interval_secs.max(1);
    // P0-3 journal 保障 + P1-6 MFT 碎片预警（每卷一次，需管理员；失败只记日志）：
    // journal 太小是“长期运行后静默丢变更”的根因，Everything 同款做法。
    for (vol_path, letter) in &volumes_watch {
        match findx2_windows::ensure_usn_journal(vol_path) {
            Ok(true) => info!("卷 {letter} USN journal 已保障（创建/放大到 512MB）"),
            Ok(false) => {}
            Err(e) => tracing::warn!("卷 {letter} journal 保障失败: {e}"),
        }
        if let Some(n) = findx2_windows::mft_extent_count(vol_path) {
            if n > 64 {
                tracing::warn!(
                    "卷 {letter} $MFT 碎片 {n} 段（>64）：首遍枚举在 HDD 上会明显变慢，空闲时可整理碎片"
                );
            } else {
                info!("卷 {letter} $MFT 碎片 {n} 段");
            }
        }
    }
    let mut usn_handles: Vec<JoinHandle<anyhow::Result<()>>> = Vec::new();
    for (vol_path, letter) in volumes_watch {
        let index_for_watch = index.clone();
        let engine_watch = engine.clone();
        let stop_watch = stop.clone();
        usn_handles.push(std::thread::spawn(move || {
            let result = usn_watch_loop(
                engine_watch,
                vol_path,
                letter,
                index_for_watch,
                save_iv,
                flags.fold_policy,
                stop_watch,
            );
            if let Err(e) = &result {
                crate::watch_health::set_watch_error(
                    letter as char,
                    Some(format!(
                        "watch mutation failed; cursor not acknowledged: {e}"
                    )),
                );
                error!("USN 监听线程退出 ({letter}): {e}");
            }
            result
        }));
    }

    // 停机等待：STOP 置位（或控制台模式的永不置位标志）→ 等 USN 线程 flush+落盘后返回。
    // pipe 线程 detached：进程退出时由 OS 收割（管道句柄随进程关闭）。
    // 之前这里 `pipe_thread.join()` 永久阻塞，服务停止完全靠 win_service 的 process::exit 硬杀。
    while !shutdown_requested(&stop, flags.shutdown_file.as_deref()) {
        std::thread::sleep(Duration::from_millis(50));
    }
    info!("Shutdown requested; waiting for watch workers without forced termination");
    crate::win_service::append_service_log("STOP: waiting for watch workers");
    let mut worker_errors = Vec::new();
    for h in usn_handles {
        // Do not detach unfinished writers on a deadline. SCM renews StopPending;
        // the installer must time out/refuse replacement, never kill this process.
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => worker_errors.push(format!("watch worker failed: {e:#}")),
            Err(_) => worker_errors.push("watch worker panicked during shutdown".into()),
        }
    }
    crate::win_service::append_service_log("STOP: watch workers joined");
    // An uncertain committed outcome MUST NOT unwind Owner/drop its RAM/fences.
    // A real joined worker failure is permanent until explicit operator recovery;
    // transient receipt/pointer IO is retried while the same sealed RAM lives.
    if !worker_errors.is_empty(){lifecycle.retain_terminal_failure(format!("watch worker shutdown failed: {}",worker_errors.join("; ")));}
    // Every wait below is bounded and logged. A plain SCM stop carries no
    // upgrade receipt, so draining can legitimately never finish (backfill /
    // trigram rebuild hold producer slots for minutes to hours); hanging in
    // STOP_PENDING forever is strictly worse than exiting with USN replay
    // pending — the persisted cursor bounds the replay on next start.
    let mut prepared_tries = 0u32;
    let prepared=loop{
        match lifecycle.prepared_stop(){
            Ok(v)=>break v,
            Err(e)=>{
                prepared_tries+=1;
                let msg=format!("STOP PENDING: terminal receipt check failed ({prepared_tries}/10), sealed RAM retained, no ACK: {e}");
                error!("{msg}");
                crate::win_service::append_service_log(&msg);
                if prepared_tries>=10{break None;}
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    };
    if let Some(receipt)=prepared {
        info!(?receipt,"exact sealed terminal checkpoint retained through normal STOP; process_stopped remains externally observed");
        return Ok(());
    }
    let mut drained=false;
    for attempt in 1..=4u32 {
        match lifecycle.drain_stop(Instant::now()+Duration::from_secs(10)) {
            Ok(_)=>{drained=true;break;}
            Err(e)=>{
                let msg=format!("STOP PENDING: runtime not drained ({attempt}/4), RAM retained: {e}");
                error!("{msg}");
                crate::win_service::append_service_log(&msg);
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
    if !drained {
        let msg="STOP PENDING: proceeding without full drain after ~45s; undrained deltas replay from the USN journal next start";
        error!("{msg}");
        crate::win_service::append_service_log(msg);
    }
    // A successful IO observation is NOT an upgrade receipt, but a plain STOP
    // carries none either: persist best-effort and leave. Anything still dirty
    // replays from the USN journal next start. Only genuine IO failure keeps
    // the process alive with a nonzero exit; a moving target never does.
    let mut persist_tries = 0u32;
    loop {
        match persist_shutdown_best_effort(&engine, &index) {
            Ok(_) => {
                if engine.has_pending_persistence() {
                    let msg = "STOP: best-effort checkpoint done; newer deltas remain, USN replay covers them";
                    info!("{msg}");
                    crate::win_service::append_service_log(msg);
                }
                break;
            }
            Err(e) => {
                persist_tries += 1;
                let msg = format!("STOP PENDING: save failed ({persist_tries}/6), retrying: {e}");
                error!("{msg}");
                crate::win_service::append_service_log(&msg);
                if persist_tries >= 6 {
                    anyhow::bail!("shutdown checkpoint failed after retries: {e:#}");
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        }
    }
    let runtime_errors=lifecycle.retained_errors();
    // stat 批次未决（permission/transient/stale）是常态而非损坏：真机上
    // pagefile/WindowsApps/被锁文件必然 stat 失败，队列按设计保留所有权重试。
    // 把它计入停机致命错误会让服务永远以非 0 退出（实测：6.5 小时长寿实例
    // 每次停止都 exit=1），SCM 事件日志全红，升级事务的停止门随之失败。
    // 未决条目已随 checkpoint 落盘，重启后 stat 队列继续处理，无数据丢失。
    let fatal_errors:Vec<String>=runtime_errors.iter().filter(|e|!e.contains("stat operations unresolved")).cloned().collect();
    if !fatal_errors.is_empty(){anyhow::bail!("saved RAM but runtime source failure remains: {}",fatal_errors.join("; "));}
    if fatal_errors.len()<runtime_errors.len(){info!("retained retryable stat-batch entries persisted with checkpoint; not a shutdown failure");}
    if !worker_errors.is_empty(){anyhow::bail!("saved accepted RAM, but watch shutdown failed: {}",worker_errors.join("; "));}
    info!("Shutdown checkpoint IO complete; NOT a producer-fenced final RAM durability receipt");
    info!(counts=?findx2_windows::metadata_terminal_counts(), "metadata terminal buckets: missing/access/sharing/invalid_id/not_found/other/success");
    Ok(())
}

pub(crate) fn normalize_pipe_path(pipe: &str) -> String {
    if pipe.starts_with(r"\\") {
        pipe.to_string()
    } else {
        format!(r"\\.\pipe\{pipe}")
    }
}

/// USN 写入批处理参数：
///
/// 一旦攒齐 [`USN_BATCH_MAX_EVENTS`] 条，或自上一次 batch 起超过 [`USN_BATCH_FLUSH_MS`]，
/// 就一次性拿 write lock 串行 apply，确保搜索读路径只被「批之间」短暂阻塞，
/// 而不是被每条增量都打断（写盘抖动场景下原实现搜索 P99 会被严重拉高）。
const USN_BATCH_MAX_EVENTS: usize = 4096;
const USN_BATCH_FLUSH_MS: u64 = 50;

// Shared by nonempty batches and idle checkpoints. A parked live identity must
// not require an unrelated future file operation before its known placement
// can be reconciled. NamespaceGate/engine remain the sole cursor admission path.
fn usn_watch_loop(
    engine: Arc<SearchEngine>,
    volume_path: String,
    volume_letter: u8,
    index_path: PathBuf,
    save_interval_secs: u64,
    fold_policy: FoldPolicy,
    stop: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let letter = (volume_letter as char).to_ascii_uppercase();
    // 初始 resume 由下面的 make_worker 每次重读（重建后游标已更新），这里不再预读。
    // P2 ReFS/无 journal 卷：journal_id==0 表示建库时就不可用，不启动监听
    //（否则 query 恒失败→无限重启刷屏）。状态进健康上报，用户可见。
    {
        let g = engine.index_store();
        let no_journal = g
            .volumes
            .iter()
            .find(|v| (v.volume_letter as char).to_ascii_uppercase() == letter)
            .map(|v| v.usn_journal_id == 0)
            .unwrap_or(false);
        if no_journal {
            set_watch_error(
                letter,
                Some("该卷无 USN journal（如 ReFS），不做增量监听；改动需手动重建".into()),
            );
            info!("卷 {letter} 无 USN journal，跳过增量监听");
            return Ok(());
        }
    }

    // P1-3：连续失败超阈值 → 启动时强制全卷重建（消费一次），而不是增量 resume。
    // 健康文件与 index.bin 同目录；计数器在成功 checkpoint 到达时清零（见下）。
    if crate::rebuild_health::take_force_rebuild(&index_path, letter) {
        set_watch_error(
            letter,
            Some("连续重建失败超阈值，启动时强制全卷重建…".into()),
        );
        tracing::warn!("卷 {letter} 自愈计数器超阈值，强制全卷重建");
        match rebuild_volume(&engine, letter, &index_path) {
            Ok(()) => {
                info!("卷 {letter} 启动强制重建完成，恢复增量监听");
                set_watch_error(letter, None);
            }
            Err(e) => {
                set_watch_error(letter, Some(format!("启动强制重建失败: {e:#}")));
                error!("卷 {letter} 启动强制重建失败: {e:#}");
                crate::rebuild_health::record_failure(&index_path, letter);
            }
        }
    }

    // 后台 stat worker（watch 线程只解析 journal，stat 全走这里；volume 固定，随 loop 常驻）。
    let vol_dev = format!(r"\\.\{}:", volume_letter as char);
    let stat_worker = spawn_stat_worker(engine.clone(), vol_dev, stop.clone());

    let save_every = Duration::from_secs(save_interval_secs);
    let mut last_save = Instant::now();

    let mut pending: Vec<findx2_core::ChangeEvent> = Vec::with_capacity(USN_BATCH_MAX_EVENTS);
    let mut batch_started = Instant::now();
    let flush_every = Duration::from_millis(USN_BATCH_FLUSH_MS);

    // USN flush：拿一次写锁 apply 一批。**关键约束**：单次写锁持有时间必须 <几十 ms，
    // 否则历史回放期间（service 启动后从 last_usn 追到当前，可能几十万条事件瞬间涌入）
    // 写锁会被持有数秒，期间所有 search 都被阻塞——这就是 GUI/CLI 表现"卡 10 秒"的元凶。
    //
    // 用 sub-batch（512 一组），每个 sub-batch 一把短写锁，组间不 sleep（让历史回放不至于
    // 拖太久），但每个 sub-batch 之间是新写锁——parking_lot 下让排队中的 search reader
    // 有插队窗口。
    // 返回实际 apply 的条数（0 = 无事发生），调用方据此置 dirty，避免空闲时也全量写盘。
    let flush_pending = |pending: &mut Vec<findx2_core::ChangeEvent>| -> anyhow::Result<usize> {
        let total = pending.len();
        if total == 0 { return Ok(0); }
        let (journal_id, last_usn) = {
            let g = engine.index_store();
            let v = g.volumes.iter().find(|v| v.volume_letter == volume_letter)
                .ok_or_else(|| anyhow::anyhow!("pending namespace volume unavailable"))?;
            (v.usn_journal_id, v.last_usn)
        };
        engine.apply_volume_batch(volume_letter, pending, journal_id, last_usn)
            .map_err(|e| {
                set_watch_error(letter, Some(format!("legacy namespace batch failed; cursor retained: {e}")));
                anyhow::anyhow!(e)
            })?;
        // 内容增量跟随：apply 成功后把事件转 job（热路径只做轻量提取）。
        crate::content_index::notify_applied(volume_letter, pending);
        // 压缩包条目增量跟随（与 content 同热路径）。
        crate::archive_index::notify_applied(volume_letter, pending);
        // `.gitignore` 变化：去抖后重新编译策略，只做现有条目的增删。
        crate::policy_watch::notify_applied(engine.clone(), pending);
        pending.clear();
        Ok(total)
    };

    // 脏计数：累计已 apply 但未提交的 ChangeEvent 条数。
    // 纯 Checkpoint（游标推进但无事件）只更新内存里的 last_usn，不触发落盘。
    // 提交条件见 persist_periodic_checkpoint：忙时阈值 + 全局限速（每提交必全量拷段），
    // 闲时涓流最多 ~10 分钟一次。Coalesced metadata delta cost scales with
    // dirty slots, not total corpus size.
    let mut dirty_count: usize = 0;

    // Checkpoint coverage is independent of consistency; retries retain dirty state.
    let mut checkpoint_retry = CheckpointRetryState::default();
    let mut try_maybe_persist = |dirty_count: &mut usize,
                             last_save: &mut Instant,
                             engine: &Arc<SearchEngine>,
                             index_path: &PathBuf| -> anyhow::Result<()> {
        persist_periodic_checkpoint_retrying(engine, index_path, dirty_count, last_save,
            &mut checkpoint_retry, save_every, fold_policy);
        Ok(())
    };

    // P0-2 保活：worker 死亡不结束本线程，而是判因重启。
    // - JournalGap（ID 变化/游标被覆写）→ 全卷重建后用新游标续跑（≤3 次，防疯狂 wrap 死循环）；
    // - 其它错误/panic → 指数退避重启；
    // - 健康状态实时进 watch_health → IPC Status → GUI 状态栏。
    let mut backoff = findx2_windows::edge::VolumeBackoff::default();
    let mut gap_rebuilds: u32 = 0;
    // journal 覆写预警（P2）：每次 checkpoint 查 FirstUsn（QUERY 一次 ioctl，很轻）。

    // worker 启动闭包：每次都重读最新游标（重建后 journal 游标已更新）。
    // 返回 None = 卷元数据都没了（索引被换），退避后外层重试。
    let make_worker = |tx: mpsc::SyncSender<findx2_windows::UsnWatchMsg>|
        -> Option<std::thread::JoinHandle<findx2_core::Result<()>>>
    {
        let vol_meta = {
            let g = engine.index_store();
            g.volumes
                .iter()
                .find(|v| {
                    (v.volume_letter as char).to_ascii_uppercase() == letter
                })
                .cloned()
        }?;
        let resume = findx2_windows::UsnResume {
            journal_id: vol_meta.usn_journal_id,
            start_usn: vol_meta.last_usn,
        };
        let vol_path = volume_path.clone();
        Some(std::thread::spawn(move || {
            findx2_windows::usn_watch_forever(&vol_path, Some(resume), tx)
        }))
    };

    // worker 持有发送端，主循环只收不发；重启时整套重建（resume 重读新游标）。
    let mut rx: mpsc::Receiver<findx2_windows::UsnWatchMsg>;
    let mut worker = {
        let (tx0, rx0) = mpsc::sync_channel::<findx2_windows::UsnWatchMsg>(1);
        rx = rx0;
        match make_worker(tx0) {
            Some(w) => w,
            None => {
                set_watch_error(letter, Some("索引中无卷元数据，等待…".into()));
                return Err(anyhow::anyhow!("索引中无卷元数据"));
            }
        }
    };

    // A fatal namespace failure fences all subsequent cursors. Do not consume a later
    // successful batch as proof the failed prefix committed. Search remains available;
    // restart/rebuild is required and resumes from the retained durable watermark.
    let watch_source=crate::runtime_lifecycle::watch_source(letter as u8).ok_or_else(||anyhow::anyhow!("invalid watch volume identity"))?;
    let mut namespace_gate = crate::watch_health::NamespaceGate::default();
    let mut unlink_resolver:Option<findx2_windows::NtfsUnlinkResolver>=None;
    let mut namespace_retry=crate::watch_health::NamespaceRetry::default();
    let mut namespace_retry_delay=Duration::from_millis(100);
    loop {
        // 停机检查：recv_timeout 只有 50ms 粒度，这里最多 50ms 响应一次。
        // 退出前 flush 内存 pending（游标停在最后 Checkpoint，journal 重放覆盖剩余变更）
        // Try a partial-coverage checkpoint without claiming crash atomicity.
        if stop.load(Ordering::SeqCst) {
            flush_pending(&mut pending)?;
            // 返回后 JoinedStatWorker 先断开发送端再 join。已经在内核里的 OpenFileById
            // 不会被打断；没打开的队列写成未验证。这不是时间上限。
            info!("卷 {letter} USN 监听线程停机退出");
            return Ok(());
        }
        let mut lifecycle=match crate::runtime_lifecycle::enter(&engine,watch_source) {Ok(p)=>p.require_result(),Err(_)=>return Ok(())};
        if namespace_gate.blocked {
            let _ = rx.recv_timeout(Duration::from_millis(100));
            std::thread::sleep(Duration::from_millis(100));
            lifecycle.success();
            continue;
        }
        // 重建冻结期（本卷）：排空丢弃，不 apply 不推进游标；journal 重放会补回。
        // 其它卷不受影响（标志按卷）。
        if is_volume_frozen(letter) {
            pending.clear();
            while rx.try_recv().is_ok() {}
            std::thread::sleep(Duration::from_millis(100));
            lifecycle.success();
            continue;
        }
        let (received,retry_binding)=match namespace_retry.take(){
            Some((events,journal_id,next_usn,binding))=>{
                std::thread::sleep(namespace_retry_delay);
                (Ok(findx2_windows::UsnWatchMsg::NamespaceBatch{events,journal_id,next_usn}),Some(binding))
            },None=>(rx.recv_timeout(flush_every),None)
        };
        match received {
            Ok(msg) => match msg {
                findx2_windows::UsnWatchMsg::NamespaceBatch {
                    events,
                    journal_id,
                    next_usn,
                } => {
                    dirty_count += flush_pending(&mut pending)?;
                    let binding=retry_binding.unwrap_or_else(||{let g=engine.index_store();(engine.metadata_epoch(),g.volumes.iter().find(|v|v.volume_letter==volume_letter).map(|v|v.volume_serial).unwrap_or(0))});
                    let prepared=(||->Result<Vec<findx2_core::ChangeEvent>,findx2_windows::NamespaceResolveError>{
                        if engine.metadata_epoch()!=binding.0{return Err("retained namespace batch belongs to replaced index generation".into());}
                        let (missing,parked)=engine.namespace_recovery_inputs(volume_letter,&events);
                        if missing.is_empty() && unlink_resolver.is_none(){return Ok(events.clone());}
                        if unlink_resolver.is_none(){
                            let serial={let g=engine.index_store();g.volumes.iter().find(|v|v.volume_letter==volume_letter).ok_or("unlink volume unavailable")?.volume_serial};
                            unlink_resolver=Some(findx2_windows::NtfsUnlinkResolver::new(&volume_path,volume_letter,serial,journal_id)?);
                        }
                        unlink_resolver.as_mut().unwrap().rewrite(&events,&parked,&missing,journal_id,|p|engine.namespace_parent_resolvable(volume_letter,p,&events),|id|engine.namespace_identity_live(volume_letter,id))
                    })();
                    let events=match prepared{Ok(e)=>{namespace_retry_delay=Duration::from_millis(100);namespace_retry.reset_attempts();e},Err(e)=>{
                        let detail=format!("namespace resolution failed; exact prefix/cursor retained: {e}");
                        tracing::warn!("watch={letter}: {detail}");
                        crate::win_service::append_service_log(&format!("watch={letter}: {detail}"));
                        set_watch_error(letter,Some(detail));
                        if e.requires_replay(){
                            // Drop receiver BEFORE joining: an old bounded sender must
                            // unblock normally. New native reader starts at retained disk
                            // cursor, reports real JournalGap, and existing scoped rebuild
                            // scans/replays before adopting a new RAM index generation.
                            let(tx_new,rx_new)=mpsc::sync_channel::<findx2_windows::UsnWatchMsg>(1);
                            let old=std::mem::replace(&mut rx,rx_new);drop(old);let _=worker.join();
                            worker=make_worker(tx_new).ok_or_else(||anyhow::anyhow!("exact watch volume unavailable for journal recovery"))?;
                            unlink_resolver=None;namespace_gate=crate::watch_health::NamespaceGate::default();
                            namespace_retry.reset_attempts();
                        }else if e.retryable(){
                            // `Retry` 里有**永久性**失败（典型：USN 尾巴里指向已删除的
                            // 临时目录，其 FRN 与父 FRN 都不再存在，重试永远不成功）。
                            // 无限重试会让游标永久卡住、每秒刷一条日志（生产实测 2.8 万条
                            // / 17 天）。超过上限就**放行**而不是 fence：
                            // fence 会让主循环再也收不到 Checkpoint，回填永远不启动
                            // （实测 CPU 归零、索引停在旧格式）。这里改用既有的
                            // `discard_unresolved_namespace`：丢掉解析不出父目录的事件、
                            // 保留可解析的、游标正常前进，缺失区域由全卷重建兜底。
                            if namespace_retry.record_attempt(){
                                let dropped=engine.discard_unresolved_namespace(volume_letter);
                                let note=format!(
                                    "namespace resolution gave up after {} attempts; dropped {} unresolved event(s), cursor advanced: {e}",
                                    crate::watch_health::NAMESPACE_RETRY_LIMIT,
                                    dropped
                                );
                                tracing::warn!("watch={letter}: {note}");
                                crate::win_service::append_service_log(&format!("watch={letter}: {note}"));
                                // 不清 watch_error：让上层仍能看到这条卷曾降级过；
                                // 但**不** fence，批次照常往下走以推进游标。
                                set_watch_error(letter,Some(note));
                                namespace_retry.reset_attempts();
                                namespace_retry_delay=Duration::from_millis(100);
                                lifecycle.recovered_source();
                                // 用空批次推进游标：解析不出的事件已由 discard 处理，
                                // 剩余的可解析事件保持原样等待后续真实事件驱动。
                                match namespace_gate.apply_bound(&engine, volume_letter, &[], journal_id, next_usn,Some(binding)) {
                                    Ok(()) => {
                                        // 游标已经推进，降级事实保留在日志；状态栏不再永久显示
                                        // “更新异常”，否则一次瞬时解析失败会让用户以为服务坏了。
                                        set_watch_error(letter, None);
                                    }
                                    Err(apply_err) => {
                                        set_watch_error(letter,Some(format!("watch cursor advance failed: {apply_err}")));
                                        error!("USN cursor advance failed ({letter}): {apply_err}");
                                        lifecycle.error(apply_err);
                                    }
                                }
                                continue;
                            }else{
                                namespace_retry.hold((events,journal_id,next_usn,binding)).map_err(anyhow::Error::msg)?;
                                namespace_retry_delay=(namespace_retry_delay*2).min(Duration::from_secs(1));
                            }
                        }else{namespace_gate.blocked=true;namespace_retry.reset_attempts();}
                        lifecycle.error(e.to_string());continue;
                    }};
                    match namespace_gate.apply_bound(&engine, volume_letter, &events, journal_id, next_usn,Some(binding)) {
                        Ok(()) => {
                            set_watch_error(letter, engine.has_pending_namespace(volume_letter).then(||
                                format!("missing-parent namespace events pending; durable cursor pinned for restart replay; {}", engine.pending_namespace_diagnostics(volume_letter))));
                            dirty_count += events.len();
                            // Only successful atomic application of the real retained
                            // prefix repairs this volume. Mere timeouts/fence drains or
                            // another volume's healthy batch cannot clear its failure.
                            if !engine.has_pending_namespace(volume_letter){lifecycle.recovered_source();}
                        }
                        Err(e) => {
                            set_watch_error(
                                letter,
                                Some(format!("watch mutation failed; cursor not acknowledged: {e}")),
                            );
                            error!("USN batch not committed ({letter}); namespace fenced until restart/rebuild: {e}");
                            namespace_gate.blocked = true;
                            lifecycle.error(e);
                        }
                    }
                }
                findx2_windows::UsnWatchMsg::Event(ev) => {
                    if pending.is_empty() {
                        batch_started = Instant::now();
                    }
                    pending.push(ev);
                    if pending.len() >= USN_BATCH_MAX_EVENTS {
                        dirty_count += flush_pending(&mut pending)?;
                    }
                }
                findx2_windows::UsnWatchMsg::Close { file_id } => {
                    // W6：先把同批命名空间事件 apply 完，再通知内容索引 CLOSE 写完成（settle 后 commit）。
                    dirty_count += flush_pending(&mut pending)?;
                    crate::content_index::notify_close(volume_letter, file_id);
                }
                findx2_windows::UsnWatchMsg::StatRefresh {
                    file_id,
                    file_id_128,
                } => {
                    dirty_count += flush_pending(&mut pending)?;
                    let _ = crate::stat_queue::offer_stat(stat_worker.tx(), &engine, volume_letter, file_id, file_id_128, &stop)?;
                }
                findx2_windows::UsnWatchMsg::StatBatch { items } => {
                    dirty_count += flush_pending(&mut pending)?;
                    // 队列满以后，其余已存在的文件写成持久未验证，不打开、不挡住下一次读取。
                    let mut room = true;
                    for (file_id, file_id_128) in items {
                        if room {
                            room = crate::stat_queue::offer_stat(stat_worker.tx(), &engine, volume_letter, file_id, file_id_128, &stop)?;
                        } else if file_id_128.is_some_and(|id| id[8..].iter().any(|&b| b != 0)) {
                            anyhow::bail!("full 128-bit stat binding unresolved; refusing low64 alias");
                        } else {
                            engine.retain_unverified_metadata(volume_letter, file_id).map_err(anyhow::Error::msg)?;
                        }
                    }
                }
                findx2_windows::UsnWatchMsg::Checkpoint {
                    journal_id,
                    next_usn,
                } => {
                    dirty_count += flush_pending(&mut pending)?;
                    // 停车事件在重放消费后仍无法解析 = 引用已被替换的 store 快照
                    // （升级/回滚换库窗口的典型产物；USN 单调序保证父目录的创建事件
                    // 不可能晚于子事件，继续钉死游标只会让 Status.healthy 永久 false，
                    // 安装器与升级器全数卡死——本机实测 64 条 C: 临时文件事件）。
                    // 丢弃放行；父目录当前可解析的事件保留；该区域由全卷重建
                    // （legacy 拓扑升级 / journal 断档自愈）兜底。
                    if engine.has_pending_namespace(volume_letter) {
                        let dropped = engine.discard_unresolved_namespace(volume_letter);
                        if dropped > 0 {
                            info!(
                                "卷 {letter} 丢弃 {dropped} 条引用已替换快照的 namespace 停车事件，游标放行"
                            );
                        }
                        if engine.has_pending_namespace(volume_letter) {
                            set_watch_error(letter, Some(format!("missing-parent namespace events pending; durable cursor pinned for restart replay; {}", engine.pending_namespace_diagnostics(volume_letter))));
                            lifecycle.error("unresolved namespace parents; cursor retained".into());
                            continue;
                        }
                        set_watch_error(letter, None);
                    }
                    if let Err(e) = namespace_gate.apply(&engine, volume_letter, &[], journal_id, next_usn) {
                        set_watch_error(letter, Some(format!("checkpoint rejected; namespace fenced: {e}")));
                        namespace_gate.blocked = true;
                        lifecycle.error(e);
                        continue;
                    }
                    // 存活确认：收到 journal 心跳即视为健康，复位退避/重建计数。
                    // P1-3：自愈计数器同步清零（增量链跑通的证明）。
                    backoff.record_online();
                    gap_rebuilds = 0;
                    crate::rebuild_health::record_success(&index_path, letter);
                    if let Some(w) = probe_journal_wrap_warning(&volume_path, letter, next_usn) {
                        set_watch_error(letter, Some(w));
                    } else {
                        set_watch_error(letter, None);
                        // Actual native reader + accepted current-journal checkpoint
                        // proves reconnect/rebuild recovery, not an idle timer.
                        lifecycle.recovered_source();
                    }
                    // 注：这里只改 USN 游标，不影响搜索结果/排序，故不 bump revision
                    //（否则每次 checkpoint 都会误杀分页缓存）。真正改条目的是上面的 flush_pending。
                    // v6：落盘走增量提交（KB 级），脏门控在 try_maybe_persist 里；
                    // Accepted partial metadata is mirrored and can be checkpointed.
                    try_maybe_persist(&mut dirty_count, &mut last_save, &engine, &index_path)?;
                }
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !pending.is_empty() && batch_started.elapsed() >= flush_every {
                    dirty_count += flush_pending(&mut pending)?;
                }
                try_maybe_persist(&mut dirty_count, &mut last_save, &engine, &index_path)?;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // worker 死了：join 判因后重启（先排空残留消息已由 Disconnected 语义保证）。
                dirty_count += flush_pending(&mut pending)?;
                let exit = worker.join();
                let reason = match &exit {
                    Ok(Ok(())) => "watch 线程异常返回（理论不可达）".to_string(),
                    Ok(Err(e)) => format!("{e}"),
                    Err(_) => "watch 线程 panic".to_string(),
                };
                lifecycle.error(reason.clone());
                let is_gap = matches!(&exit, Ok(Err(findx2_core::Error::JournalGap(_))));
                if is_gap && gap_rebuilds < 3 {
                    gap_rebuilds += 1;
                    set_watch_error(
                        letter,
                        Some(format!("USN 日志断档，全卷重建中（{gap_rebuilds}/3）…")),
                    );
                    error!("卷 {letter} {reason}，触发全卷重建");
                    if let Err(re) = rebuild_volume(&engine, letter, &index_path) {
                        set_watch_error(letter, Some(format!("重建失败: {re}，退避重试…")));
                        error!("卷 {letter} 重建失败: {re:#}");
                        // P1-3：重建失败记一次（跨进程累计；成功由 Checkpoint 到达清零）。
                        crate::rebuild_health::record_failure(&index_path, letter);
                    } else {
                        info!("卷 {letter} 重建完成，恢复增量监听");
                        set_watch_error(letter, None);
                        // 成功只说明新扫描已换入。若游标仍落在 journal 已覆写的
                        // 区间，下一轮会立刻再断档。计数留到真正收到 Checkpoint
                        // 再清零，否则状态栏永远停在「1/3」，重建会无限循环。
                    }
                } else if is_gap {
                    // P1-3：进程内 3 次用尽仍断档 → 跨进程记一次，下次启动强制重建。
                    crate::rebuild_health::record_failure(&index_path, letter);
                    set_watch_error(
                        letter,
                        Some("USN 断档且自动重建已达上限，请手动重建索引".into()),
                    );
                    error!("卷 {letter} USN 断档重建达上限，监听线程退出");
                    return Err(anyhow::anyhow!("卷 {letter} USN 断档重建达上限"));
                } else {
                    let denied = reason.contains("拒绝访问")
                        || reason.contains("0x80070005")
                        || reason.contains("Access is denied");
                    let msg = if denied {
                        format!(
                            "打开卷被拒绝（权限不足）。请确认系统服务 FindX2Search 正在运行，而不是普通权限的 findx2-service。{reason}"
                        )
                    } else {
                        format!("监听中断，重试中: {reason}")
                    };
                    set_watch_error(letter, Some(msg));
                    error!("卷 {letter} {reason}，退避重启监听");
                }
                // 重建 worker（resume 重读：重建后游标已回绕到 frozen 点）。
                // 任一分支都必须重建 worker 或直接返回，否则下轮循环用的是已 move 的旧句柄。
                match make_worker({
                    let (tx_new, rx_new) = mpsc::sync_channel::<findx2_windows::UsnWatchMsg>(1);
                    rx = rx_new;
                    tx_new
                }) {
                    Some(w) => {
                        worker = w;
                        unlink_resolver=None;namespace_gate=crate::watch_health::NamespaceGate::default();
                    }
                    None => {
                        return Err(anyhow::anyhow!("卷 {letter} 重启监听时索引中无卷元数据"));
                    }
                }
                // W8：未就绪卷 3 s 起指数退避到 48 s，卷上线/心跳成功后 record_online 立即恢复。
                let delay = backoff.record_unready();
                tracing::warn!(
                    volume = %letter,
                    delay_ms = delay.as_millis() as u64,
                    failures = backoff.failures(),
                    "卷未就绪/监听退出，指数退避后重启（上线自动恢复）"
                );
                std::thread::sleep(delay);
                continue;
            }
        }
        if !pending.is_empty() && batch_started.elapsed() >= flush_every {
            dirty_count += flush_pending(&mut pending)?;
        }
        dirty_count += flush_pending(&mut pending)?; // No accepted legacy batch crosses the prepare barrier.
        lifecycle.success();
    }
}

/// 首次建库独占锁：避免两个实例同时扫描/写同一 index；句柄关闭即释放。
fn acquire_initial_build_lock(index: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    if let Some(parent) = index.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("创建索引目录失败: {e}"))?;
    }
    let mut s = index.as_os_str().to_owned();
    s.push(".initial-build.lock");
    let path = PathBuf::from(s);
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .share_mode(0)
        .open(&path)
        .map_err(|e| anyhow::anyhow!("首次建库锁被占用（另一个实例正在建库？）: {e}"))
}

/// 首次建库的卷范围。
///
/// 安装器约定 `--volume C:`，但 CLI 默认会扫全部本地卷；新装用户通常期待
/// “全盘可搜”，所以把默认 `C:` 展开为本机全部本地卷。显式传其它卷/逗号
/// 列表时严格按用户范围。
fn initial_build_volumes(configured: &str) -> Vec<String> {
    let explicit: Vec<String> = configured
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let default_scope =
        explicit.is_empty() || (explicit.len() == 1 && explicit[0].eq_ignore_ascii_case("C:"));
    if default_scope {
        let all = findx2_windows::enumerate_local_drive_letters();
        if !all.is_empty() {
            return all;
        }
    }
    explicit
}

/// `index.bin` 不存在时由 service 自动建立首次索引（SYSTEM 权限可直接读 MFT）。
/// 扫描进度经 `load_state` 透出到 Status，GUI 状态栏显示“建立首次索引”。
fn build_initial_index(
    index: &Path,
    volume: &str,
    full_stat: bool,
    max_scan_threads: usize,
    policy: &findx2_policy::IndexPolicy,
) -> anyhow::Result<()> {
    let volumes = initial_build_volumes(volume);
    if volumes.is_empty() {
        return Err(anyhow::anyhow!("无法确定首次建库的扫描卷"));
    }
    info!(
        "索引不存在：自动建立首次索引（卷：{}）…",
        volumes.join("、")
    );
    // 全新索引 = 没有应用过任何策略：必须让 `<index>.policy-applied.json` 失效。
    // 否则残留 sidecar 会让 `applied_matches` 返回 true，服务据此跳过全表复核，
    // 排除规则**静默失效** —— 搜索会泄漏 `\Windows`、`\Program Files` 等条目，
    // 占用统计也拿不到「策略排除」标记。这是重建索引后最容易漏的一步。
    let _ = std::fs::remove_file(findx2_core::policy_io::applied_sidecar_path(index));

    load_state::note_initial_build_started();
    let (monitor_stop, monitor) = spawn_scan_entries_monitor();
    let result = findx2_windows::build_full_disk_index(
        index,
        full_stat,
        max_scan_threads,
        None,
        None,
        Some(volumes.clone()),
        policy.clone(),
    )
    .map_err(|e| anyhow::anyhow!("首次建库失败: {e}"));
    stop_scan_entries_monitor(&monitor_stop, monitor);
    let scanned = findx2_windows::SCAN_LIVE_ENTRIES.load(Ordering::Relaxed);
    load_state::note_initial_build_entries(scanned);
    load_state::note_initial_build_finished();

    // 建库完成/失败都要让用户知道：这是耗时最长的操作，用户往往在等它。
    // 走 findx2-notify 的落盘补发路径（service 在 Session 0，弹不出气泡；
    // 用户会话里的 GUI 启动后会 `resend_pending()` 补发）。
    crate::notice::emit_index_build_result(&result, &volumes, scanned);

    result
}

/// 扫描阶段实时把 `SCAN_LIVE_ENTRIES` 写进 Status 进度（首次建库 / 异常修复共用）。
fn spawn_scan_entries_monitor() -> (Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>) {
    let monitor_stop = Arc::new(AtomicBool::new(false));
    let handle = {
        let stop_monitor = monitor_stop.clone();
        std::thread::Builder::new()
            .name("findx2-scan-progress".into())
            .spawn(move || {
                while !stop_monitor.load(Ordering::Relaxed) {
                    load_state::note_initial_build_entries(
                        findx2_windows::SCAN_LIVE_ENTRIES.load(Ordering::Relaxed),
                    );
                    std::thread::sleep(Duration::from_millis(300));
                }
            })
            .ok()
    };
    (monitor_stop, handle)
}

fn stop_scan_entries_monitor(stop: &Arc<AtomicBool>, handle: Option<std::thread::JoinHandle<()>>) {
    stop.store(true, Ordering::Relaxed);
    if let Some(handle) = handle {
        let _ = handle.join();
    }
}

/// 索引里存在物理上不可能的文件大小（> 1 PiB）即视为 2.5.14/15 extent 扫描
/// 留下的坏数据。真实卷容量远小于此，正常文件不可能触发。
pub(crate) fn index_absurd_size(engine: &SearchEngine) -> Option<(u64, String)> {
    const MAX_SANE_FILE_SIZE: u64 = 1 << 50;
    let g = engine.index_store();
    for (idx, e) in g.entries.iter().enumerate() {
        if e.is_dir_entry() || e.is_deleted() || e.size <= MAX_SANE_FILE_SIZE {
            continue;
        }
        let path = g
            .entry_display_path(idx)
            .unwrap_or_else(|_| "<path unavailable>".into());
        return Some((e.size, path));
    }
    None
}

/// 单卷全量重建（JournalGap 后的退路；调用方 usn_watch_loop 负责 freeze/解冻之外的全部）。
///
/// 协议（重建期间零丢失）：
/// 1. 入口即 `freeze_volume(letter)`：watch 线程排空丢弃、不推进游标；
/// 2. 记下内存 `last_usn` 为 frozen 点（pending 已排空、checkpoint 先 flush 的不变量
///    保证 frozen ≤ 所有丢弃事件的 USN，重放全覆盖）；
/// 3. 重新 MFT 枚举 + build 新 store（数分钟，无锁；旧索引继续服务）；
/// 4. 读锁下克隆旧 store → 离线（无锁）：多卷时摘除旧卷再合并；单卷时整库换成新扫描
///    （`remove_volume_entries` 对「区间=整库」会拒绝，不能追加）。`excluded_dirs` 从旧库恢复；
/// 5. 写锁换入（µs）+ revision bump。`frozen` 仍在 journal 可读范围才回绕重放，
///    否则保留扫描结束时的 NextUsn（停机过久时旧游标已被覆写，回绕会立刻再断档）；
/// 6. 全量落盘 + trigram 边车重建；解冻后 worker 从换入后的游标续听
///    （重复事件幂等：Create→upsert 更新、Delete 缺失→ok、Rename→ok）。
/// 任何一步失败都解冻并返回 Err（外层退避重试；3 次后放弃并上报，需手动重建）。
fn rebuild_volume(
    engine: &Arc<SearchEngine>,
    volume_letter: char,
    index_path: &Path,
) -> anyhow::Result<()> {
    let letter = volume_letter.to_ascii_uppercase();
    let vol_str = format!("{letter}:");
    freeze_volume(letter, true);
    // 作用域守卫：任何返回路径都解冻（成功/失败一律）。
    struct Unfreeze(char);
    impl Drop for Unfreeze {
        fn drop(&mut self) {
            freeze_volume(self.0, false);
        }
    }
    let _unfreeze = Unfreeze(letter);

    let (frozen, frozen_journal_id, expected_serial) = {
        let g = engine.index_store();
        g.volumes
            .iter()
            .find(|v| (v.volume_letter as char).to_ascii_uppercase() == letter)
            .map(|v| (v.last_usn, v.usn_journal_id, v.volume_serial))
            .ok_or_else(||anyhow::anyhow!("exact rebuild volume absent; no foreign fallback"))?
    };
    info!("卷 {letter} 开始全量重建（frozen 游标 {frozen}，旧索引继续服务）…");

    // 1) 重新扫描（fast 首遍；size/mtime 由回填补——合并后 ready=false 会自动触发）。
    let serial = findx2_windows::get_volume_serial_number(&vol_str)
        .map_err(|e|anyhow::anyhow!("rebuild volume identity unavailable: {e}"))?;
    if serial!=expected_serial{return Err(anyhow::anyhow!("rebuild refused foreign volume identity"));}
    // Capture the NEW journal before enumeration, not after it. A changed journal
    // cannot rewind to the old cursor; using an end-of-scan watermark loses changes
    // that happened behind the scanner. Existing replay uses this pre-scan mark.
    let usn = findx2_windows::UsnJournalWatcher::new(&vol_str)
        .probe()
        .map_err(|e| anyhow::anyhow!("卷 {letter} journal 探测失败: {e}"))?;
    let (mut files, dirs) = findx2_windows::scan_volume_fast(&vol_str)
        .map_err(|e| anyhow::anyhow!("卷 {letter} MFT 重枚举失败: {e}"))?;
    fill_zero_size_entries(&mut files, letter);
    let after_serial=findx2_windows::get_volume_serial_number(&vol_str)
        .map_err(|e|anyhow::anyhow!("rebuild post-scan volume identity unavailable: {e}"))?;
    let(after_journal,_,_)=findx2_windows::query_journal_state(&vol_str)
        .map_err(|e|anyhow::anyhow!("rebuild post-scan journal unavailable: {e}"))?;
    if after_serial!=serial||after_journal!=usn.journal_id{return Err(anyhow::anyhow!("rebuild identity/journal changed during native scan; old index retained"));}
    // 扫描本身已经同步填满 size/mtime/allocated；不要再用旧的
    // `metadata_ready = false` 约定，否则重建完立刻又拉起一轮 7.98M 条的
    // 逐文件回填（正是这次事故的来源）。
    let metadata_ready = findx2_windows::metadata_is_complete(&files);
    let fresh = findx2_core::IndexBuilder::new(letter as u8, serial, usn.journal_id, usn.next_usn)
        .build_from_raw(files, dirs, metadata_ready)
        .map_err(|e| anyhow::anyhow!("卷 {letter} 索引构建失败: {e}"))?;
    info!(
        "卷 {letter} 重枚举完成：{} 条（旧索引仍在服务，开始离线合并）…",
        fresh.entry_count()
    );

    // 2) 读锁下克隆（memcpy 级，搜索不阻塞）→ 离线墓碑旧区间 + 合并。
    let old_snapshot = { engine.index_store().clone() };
    let merged = merge_rebuilt_volume(old_snapshot, fresh, letter)?;

    // 3) 写锁换入 + 游标。
    // 扫描期间的增量只有在 frozen 仍落在 journal 可读范围内时才回绕重放。
    // 服务停太久、FirstUsn 已经越过 frozen 时，回绕会让下一轮立刻再断档，
    // 全卷重建无限循环。这时新扫描自带的 NextUsn 才是能接上的游标。
    {
        let mut g = merged;
        // v6：整库换入后旧分段文件整体失效。恢复 tracking 并记 FullResync，
        // 下次 commit 走全量分段重写（换入的 store 可能 tracking 已关/日志为空，
        // 不显式标记就会静默分叉）。
        g.set_track_mutations(true);
        g.mark_full_resync();
        if let Some(v) = g
            .volumes
            .iter_mut()
            .find(|v| (v.volume_letter as char).to_ascii_uppercase() == letter)
        {
            let fresh_usn = v.last_usn;
            let resume = match findx2_windows::query_journal_state(&vol_str) {
                Ok((jid, first, _)) => {
                    resume_usn_after_rebuild(frozen, frozen_journal_id, fresh_usn, jid, first)
                }
                Err(e) => {
                    info!("卷 {letter} 重建后无法复查 journal（{e}），保留扫描游标 {fresh_usn}");
                    fresh_usn
                }
            };
            if resume == frozen && resume != fresh_usn {
                info!("卷 {letter} 回绕到 frozen={frozen} 重放扫描期间的增量");
            } else if resume != frozen {
                info!("卷 {letter} 断档游标 {frozen} 已不可读，保留扫描结束时的游标 {resume}");
            }
            v.last_usn = resume;
        }
        engine.replace_index_store(g);
    }
    if let Err(e) = engine.enable_usage(crate::usage_lifecycle::budget().max(engine.usage_budget())) {
        tracing::error!("logical usage tree unavailable after rebuild: {e}; search continues");
    } else {
        crate::usage_lifecycle::mark_active();
    }

    // 4) 落盘 + 新 build id + 通知派生索引；trigram 重建。
    persist_index(engine, index_path)?;
    let volumes: Vec<String> = {
        let g = engine.index_store();
        g.volumes
            .iter()
            .map(|v| ((v.volume_letter as char).to_ascii_uppercase()).to_string())
            .collect()
    };
    if let Err(e) = findx2_core::build_id::write_new(index_path, "volume-rebuild", volumes) {
        tracing::warn!("build id 写入失败（派生索引可能无法判定过期）：{e}");
    }
    crate::content_index::on_index_rebuilt("文件索引已重建");
    crate::archive_index::on_index_rebuilt("文件索引已重建");
    spawn_trigram_rebuild(
        engine.clone(),
        index_path.to_path_buf(),
        "单卷重建后边车重建",
    );
    // 合并后的元数据状态以扫描结果为准（见上面的 metadata_is_complete）；只有确实
    // 未就绪时才回填。批量重建期间不在这里单独拉起，避免每卷都启动/中止一次。
    if !BULK_REBUILD_RUNNING.load(Ordering::Acquire) {
        crate::backfill::spawn_backfill(Arc::clone(engine), index_path.to_path_buf(), Arc::new(AtomicBool::new(false)));
    }
    info!("卷 {letter} 重建完成（frozen={frozen}），恢复增量监听");
    Ok(())
}

/// 对快速扫描后 size=0 的文件做 OpenFileById 定向补采。
/// 大文件的 $DATA 在 $ATTRIBUTE_LIST 扩展记录里时，MFT 基记录读不到大小；
/// 这正是“文件数对得上、总大小少一半”的根因（WSL/Docker VHDX 等）。
fn fill_zero_size_entries(files: &mut [findx2_core::RawEntry], letter: char) {
    let zero: Vec<usize> = files
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.is_dir && e.size == 0)
        .map(|(i, _)| i)
        .collect();
    if zero.is_empty() {
        return;
    }
    info!("卷 {letter}: {} 个文件 size=0，OpenFileById 定向补采…", zero.len());
    let ids: Vec<u64> = files.iter().map(|e| e.file_id).collect();
    let ids128: Vec<Option<[u8; 16]>> = files.iter().map(|e| e.file_id_128).collect();
    let path = format!("\\\\.\\{letter}:");
    let updates = findx2_windows::fill_metadata_by_id_pooled(&path, &ids, &ids128, &zero, None, None);
    let mut filled = 0usize;
    for (idx, size, mtime, ctime) in updates {
        if let Some(e) = files.get_mut(idx) {
            e.size = size;
            e.mtime = mtime;
            e.ctime = ctime;
            if size > 0 {
                filled += 1;
            }
        }
    }
    info!("卷 {letter}: size=0 定向补采完成 {filled}/{}", zero.len());
}

/// 一次性重建所有卷：每卷 fresh 扫描后直接合并成**全新库**，不与旧库做增量合并。
///
/// 为什么需要它：旧的“逐卷 rebuild_volume + 旧库合并”在 legacy 多卷库上会因
/// first_entry_idx 区间重叠而摘不掉旧卷，每重建一次就多挂一份，条目数 13M→17M
/// 不断膨胀，且每次启动都被判成 legacy 再重建。全量重建只产生 N 个卷、N 个根，
/// 一次落盘，彻底消除重复卷状态。
fn rebuild_all_volumes(
    engine: &Arc<SearchEngine>,
    letters: &[char],
    index_path: &Path,
) -> anyhow::Result<()> {
    let letters: Vec<char> = {
        let mut v: Vec<char> = letters.iter().map(|c| c.to_ascii_uppercase()).collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    if letters.is_empty() {
        anyhow::bail!("全量重建：卷列表为空");
    }
    struct Unfreeze(Vec<char>);
    impl Drop for Unfreeze {
        fn drop(&mut self) {
            for l in &self.0 {
                freeze_volume(*l, false);
            }
        }
    }
    for &letter in &letters {
        freeze_volume(letter, true);
    }
    let _unfreeze = Unfreeze(letters.clone());

    let (old_policy, old_excludes, old_vols) = {
        let g = engine.index_store();
        (
            g.policy.clone(),
            g.excluded_dirs.clone(),
            g.volumes
                .iter()
                .map(|v| {
                    (
                        (v.volume_letter as char).to_ascii_uppercase(),
                        v.volume_serial,
                        v.last_usn,
                        v.usn_journal_id,
                    )
                })
                .collect::<Vec<_>>(),
        )
    };

    let mut fresh_stores = Vec::with_capacity(letters.len());
    let mut resume = Vec::with_capacity(letters.len());
    for &letter in &letters {
        let (serial, frozen, frozen_journal_id) = old_vols
            .iter()
            .find(|(l, _, _, _)| *l == letter)
            .map(|(_, s, f, j)| (*s, *f, *j))
            .ok_or_else(|| anyhow::anyhow!("全量重建：旧库缺少卷 {letter}"))?;
        let vol_str = format!("{letter}:");
        let usn = findx2_windows::UsnJournalWatcher::new(&vol_str)
            .probe()
            .map_err(|e| anyhow::anyhow!("卷 {letter} journal 探测失败: {e}"))?;
        info!("全量重建：卷 {letter} MFT 扫描开始（frozen={frozen}）…");
        let (mut files, dirs) = findx2_windows::scan_volume_fast(&vol_str)
            .map_err(|e| anyhow::anyhow!("卷 {letter} MFT 扫描失败: {e}"))?;
        // 大文件（如 WSL/Docker VHDX）的 $DATA 可能在 $ATTRIBUTE_LIST 扩展记录里，
        // 快速 MFT 直读只读基记录，size 会留 0。这里只对 size=0 的文件做一次
        // OpenFileById 定向补采，避免“文件在、大小是 0”的占用缺口。
        fill_zero_size_entries(&mut files, letter);
        let ready = findx2_windows::metadata_is_complete(&files);
        let store = findx2_core::IndexBuilder::new(
            letter as u8,
            serial,
            usn.journal_id,
            usn.next_usn,
        )
        .build_from_raw(files, dirs, ready)
        .map_err(|e| anyhow::anyhow!("卷 {letter} 索引构建失败: {e}"))?;
        info!(
            "全量重建：卷 {letter} 扫描完成 {} 条（metadata_ready={ready}）",
            store.entry_count()
        );
        fresh_stores.push(store);
        resume.push((letter, frozen, frozen_journal_id, usn.next_usn));
    }

    let mut merged = findx2_core::merge_index_stores(fresh_stores)
        .map_err(|e| anyhow::anyhow!("全量重建合并失败: {e}"))?;
    merged.excluded_dirs = old_excludes;
    merged
        .set_policy(old_policy)
        .map_err(|e| anyhow::anyhow!("全量重建后排除策略编译失败: {e}"))?;
    let marked = merged.mark_excluded_entries_for_scope(findx2_policy::Scope::FileIndex);
    if marked > 0 {
        info!("全量重建后重新套用排除策略，标记 {marked} 条");
    }
    for (letter, frozen, frozen_journal_id, fresh_usn) in resume {
        if let Some(v) = merged
            .volumes
            .iter_mut()
            .find(|v| (v.volume_letter as char).to_ascii_uppercase() == letter)
        {
            let vol_str = format!("{letter}:");
            let resume_usn = match findx2_windows::query_journal_state(&vol_str) {
                Ok((jid, first, _)) => {
                    resume_usn_after_rebuild(frozen, frozen_journal_id, fresh_usn, jid, first)
                }
                Err(_) => fresh_usn,
            };
            v.last_usn = resume_usn;
        }
    }
    merged.set_track_mutations(true);
    merged.mark_full_resync();
    engine.replace_index_store(merged);
    if let Err(e) = engine.enable_usage(crate::usage_lifecycle::budget().max(engine.usage_budget())) {
        let msg = format!("全量重建后占用树初始化失败: {e}");
        tracing::error!("{msg}");
        crate::win_service::append_service_log(&msg);
    } else {
        crate::usage_lifecycle::mark_active();
    }
    let _ = persist_index(engine, index_path)?;
    let volumes: Vec<String> = {
        let g = engine.index_store();
        g.volumes
            .iter()
            .map(|v| (v.volume_letter as char).to_ascii_uppercase().to_string())
            .collect()
    };
    if let Err(e) = findx2_core::build_id::write_new(index_path, "volume-rebuild", volumes) {
        tracing::warn!("build id 写入失败: {e}");
    }
    crate::content_index::on_index_rebuilt("文件索引已全量重建");
    crate::archive_index::on_index_rebuilt("文件索引已全量重建");
    spawn_trigram_rebuild(engine.clone(), index_path.to_path_buf(), "全量重建后边车重建");
    info!("全量重建完成（{} 卷）", letters.len());
    Ok(())
}

/// 离线合并：**物理摘除**旧卷数据（不打墓碑）+ 新 store 后挂合并。
///
/// 历史：这里原本对旧卷区间逐条 `delete_entry`（只打墓碑不删除），因为物理删除
/// 要牵动 `frns` / `dir_idx` / `dir_index` / `dir_path_ranges` 全套下标，当时判断
/// 「重建成本高、容易破坏不变量」而选择打墓碑。代价是**条目数只增不减**：
/// 每次全卷重建都把整卷旧数据留成永不回收的垃圾，实测某库 3.09 亿条目里 98.75%
/// 是墓碑、17.7 GB 里约 16.5 GB 是废数据、加载要 80 s。
///
/// 现在 core 提供了 [`findx2_core::IndexStore::remove_volume_entries`]，用「先算保留集、
/// 再整体重写」的方式统一重映射全部下标（不是逐个 remove），所以既物理回收了空间，
/// 又不必手工维护下标一致性。
///
/// 单卷库例外：该卷区间就是整库，`remove_volume_entries` 会拒绝摘除（防止误清空）。
/// 若这时仍走「追加合并」，每次全卷重建都把同一卷再挂一份，条目数翻倍，并且
/// 断档未消除时会一直翻。单卷重建的结果就是这次扫描，直接换掉旧库。
fn merge_rebuilt_volume(
    old: findx2_core::IndexStore,
    mut fresh: findx2_core::IndexStore,
    letter: char,
) -> anyhow::Result<findx2_core::IndexStore> {
    let up = letter.to_ascii_uppercase();
    let has_letter = old
        .volumes
        .iter()
        .any(|v| (v.volume_letter as char).to_ascii_uppercase() == up);
    let sole = has_letter
        && old
            .volumes
            .iter()
            .all(|v| (v.volume_letter as char).to_ascii_uppercase() == up);
    if sole {
        info!(
            "卷 {letter} 是索引中的唯一卷，整库替换为新扫描（{} 条 → {} 条）",
            old.entry_count(),
            fresh.entry_count()
        );
        recompute_ready_flags(&mut fresh);
        fresh.excluded_dirs = old.excluded_dirs.clone();
        let legacy = old.excluded_dirs.clone();
        let policy_empty = old.policy.rules.is_empty();
        fresh
            .set_policy(old.policy.clone())
            .map_err(|e| anyhow::anyhow!("卷 {letter} 重建后排除策略编译失败: {e}"))?;
        let marked = if policy_empty {
            fresh.mark_excluded_entries(&legacy)
        } else {
            fresh.mark_excluded_entries_for_scope(findx2_policy::Scope::FileIndex)
        };
        if marked > 0 {
            info!("卷 {letter} 重建后重新套用排除策略，标记 {marked} 条");
        }
        return Ok(fresh);
    }

    let mut old = old;
    let removed = old.remove_volume_entries(letter);
    if removed == 0 {
        info!("卷 {letter} 不在旧索引中，重建退化为纯追加合并");
    } else {
        info!(
            "卷 {letter} 旧数据已物理摘除 {} 条（不打墓碑），旧库剩余 {} 条",
            removed,
            old.entry_count()
        );
    }
    let policy = old.policy.clone();
    let policy_empty = policy.rules.is_empty();
    let legacy = old.excluded_dirs.clone();
    let mut merged = findx2_core::merge_index_stores(vec![old, fresh])
        .map_err(|e| anyhow::anyhow!("卷 {letter} 索引合并失败: {e}"))?;
    merged.excluded_dirs = legacy.clone();
    merged
        .set_policy(policy)
        .map_err(|e| anyhow::anyhow!("卷 {letter} 重建后排除策略编译失败: {e}"))?;
    let marked = if policy_empty {
        merged.mark_excluded_entries(&legacy)
    } else {
        merged.mark_excluded_entries_for_scope(findx2_policy::Scope::FileIndex)
    };
    if marked > 0 {
        info!("卷 {letter} 重建后重新套用排除策略，标记 {marked} 条");
    }
    recompute_ready_flags(&mut merged);
    Ok(merged)
}

/// 合并后的 metadata_ready / allocated_ready 不能直接 AND 旧库的标志位：
/// 旧库的 false 会一直残留，即使所有卷都已用新扫描替换，最终仍是 false，
/// 于是占用树把所有文件标成“未知”，回填也会再跑。这里按合并后的数据重算：
/// - metadata_ready：没有“size=0 且 mtime=0 且未验证”的活文件；
/// - allocated_ready：没有“有内容但 allocated=0”的活文件（空文件允许 0）。
fn recompute_ready_flags(store: &mut findx2_core::IndexStore) {
    let mut metadata_ready = true;
    for e in &store.entries {
        if e.is_dir_entry() || e.is_deleted() {
            continue;
        }
        if e.metadata_unverified() || (e.size == 0 && e.mtime == 0) {
            metadata_ready = false;
        }
    }
    // allocated_ready 是格式/迁移位，不按单个文件的 allocated 缺失翻转，
    // 否则 WSL VHDX 这类拿不到 AllocationSize 的文件会让服务每次启动都重建。
    store.metadata_ready = metadata_ready;
}

/// 重建换入后用哪条 USN 续听。
///
/// `frozen` 仍在当前 journal 里（ID 相同且 `frozen >= FirstUsn`）时回绕，
/// 重放扫描期间的增量。否则 journal 已经把这条游标覆写掉，回绕会让下一轮
/// 立刻再报断档；改用扫描结束时读到的 `NextUsn`。
fn resume_usn_after_rebuild(
    frozen: u64,
    frozen_journal_id: u64,
    fresh_usn: u64,
    live_journal_id: u64,
    first_usn: i64,
) -> u64 {
    if frozen_journal_id == live_journal_id && (frozen as i64) >= first_usn {
        frozen
    } else {
        fresh_usn
    }
}

/// P2 journal 覆写预警：FirstUsn 逼近尚未读到的游标时返回状态栏文案。
///
/// 不能用 `next - cursor` 当「剩余」。监听追上时 cursor ≈ next，该值恒为 0，
/// 而 `next - first`（已占用跨度）会随文件活动一直涨——状态栏就会显示
/// 「剩余 0 / 分母狂增」，纯属误报。
///
/// 真正有风险的是：我们还落后（next > cursor），且 FirstUsn 已经逼近 cursor
/// （历史缓冲 < 占用跨度的 5%）。追上后覆写的是早已处理过的旧记录，不必报警。
fn probe_journal_wrap_warning(volume_path: &str, letter: char, cursor_usn: u64) -> Option<String> {
    let Ok((_, first, next)) = findx2_windows::query_journal_state(volume_path) else {
        return None;
    };
    if next <= first {
        return None;
    }
    let cursor = cursor_usn as i64;
    if next <= cursor {
        return None;
    }
    let span = (next - first) as u64;
    let slack = cursor.saturating_sub(first).max(0) as u64;
    if span > 0 && slack < span / 20 {
        tracing::warn!("卷 {letter} USN journal 未读游标接近覆写前沿 (缓冲 {slack}/{span})");
        return Some(format!(
            "USN journal 未读记录即将被覆写（缓冲 {slack}/{span}），停机过久会触发全量重建"
        ));
    }
    None
}

fn persist_shutdown_checkpoint(engine: &SearchEngine, path: &Path) -> anyhow::Result<bool> {
    // No paged overlay fold: accepted producers mirror into the store.
    persist_index(engine, path)
}

/// WAL recovery (WAL-1): replay post-generation frames onto a freshly
/// loaded v6 store, before mutation tracking starts.
///
/// Best-effort by design: any replay problem leaves the store exactly as
/// loaded (clone-and-swap) and boot continues from generation cursors —
/// the USN journal regenerates the window (idempotent), backfill re-stats
/// it. A crash loses nothing committed; worst case it redoes the window.
fn replay_wal_at_boot(layout: &V6Layout, store: &mut findx2_core::IndexStore) {
    let manifest_seq = findx2_core::read_published(layout)
        .ok()
        .flatten()
        .map(|ptr| ptr.manifest.wal_seq)
        .unwrap_or(0);
    // Seq regression guard: seqs are file-local but the manifest watermark
    // is global. If the file was ever emptied (old retain) and seqs
    // restarted, new frames fall below the watermark and a plain
    // `wal_seq+1` filter would skip them all. Fall back to replay-from-0;
    // the pre-length guard arbitrates (stops at the first gap instead of
    // double-applying). Current retain keeps a tip anchor, so this path
    // only triggers on pre-anchor WALs.
    let file_tip = findx2_core::wal_current_tip(&layout.dir);
    let from_seq = if file_tip < manifest_seq && findx2_core::wal_file_len(&layout.dir) > 0 {
        tracing::warn!(file_tip, manifest_seq, "WAL seq regression: replaying from 0, pre-chain arbitrates");
        crate::win_service::append_service_log(&format!(
            "WAL seq regression (tip {file_tip} < gen {manifest_seq}): replaying from 0"
        ));
        0
    } else {
        manifest_seq.saturating_add(1)
    };
    let frames = match findx2_core::wal_read_from(&layout.dir, from_seq) {
        Ok(findx2_core::WalRead::Frames { frames, truncated_tail }) => {
            if truncated_tail {
                tracing::warn!("WAL torn tail dropped on boot");
                crate::win_service::append_service_log("WAL: torn tail dropped on boot");
            }
            frames
        }
        Err(e) => {
            tracing::warn!(%e, "WAL unreadable on boot; continuing from generation cursors");
            crate::win_service::append_service_log(&format!("WAL unreadable on boot ({e}); continuing from generation"));
            return;
        }
    };
    if frames.is_empty() {
        return;
    }
    match findx2_core::replay_frames_into_store(store, &frames) {
        Ok(out) if !out.stopped_early => {
            info!(frames = out.applied_frames, mutations = out.applied_mutations, "WAL replay complete");
            crate::win_service::append_service_log(&format!(
                "WAL replay: {} frames, {} mutations", out.applied_frames, out.applied_mutations
            ));
        }
        Ok(out) => {
            tracing::warn!(seq = out.stop_seq, reason = %out.stop_reason, applied = out.applied_frames, "WAL replay stopped early; resuming from generation cursors");
            crate::win_service::append_service_log(&format!(
                "WAL replay stopped at seq {} ({}); resumed from generation", out.stop_seq, out.stop_reason
            ));
        }
        Err(e) => {
            tracing::warn!(%e, "WAL replay failed; continuing from generation cursors");
            crate::win_service::append_service_log(&format!("WAL replay failed ({e}); continuing from generation"));
        }
    }
}

/// Best-effort shutdown persist that does NOT require lifecycle admission./// During STOP the admission gate is closed (stop_ingress), so the normal
/// `persist_index` path would always refuse; and producers still running
/// (backfill, trigram rebuild) keep appending after the batch is taken —
/// their deltas replay from the USN journal next start. The writer lock
/// alone serializes against concurrent checkpoint writers.
fn persist_shutdown_best_effort(engine: &SearchEngine, path: &Path) -> anyhow::Result<bool> {
    let _guard = persist_lock().lock().unwrap_or_else(|e| e.into_inner());
    persist_index_locked(engine, path, |layout, batch| {
        v6_try_commit(layout, batch).map_err(|e| anyhow::anyhow!("{e:#}"))
    })
}

/// Per-watcher checkpoint IO retry backoff. Disk failures are not namespace
/// failures: keep the watcher alive, but never hot-loop a 1+ GiB full-snapshot
/// retry (or flood the log/service log on C: ENOSPC) — especially while a
/// multi-minute content rebuild is already competing for disk and CPU.
#[derive(Debug, Default, Clone, Copy)]
struct CheckpointRetryState {
    attempts: u32,
    next: Option<Instant>,
}

impl CheckpointRetryState {
    fn is_waiting(&self) -> bool {
        self.next.is_some_and(|next| Instant::now() < next)
    }

    fn record_failure(&mut self, now: Instant) -> Duration {
        const BASE_MS: u64 = 5_000;
        const MAX_MS: u64 = 300_000;
        self.attempts = self.attempts.saturating_add(1);
        let shift = self.attempts.saturating_sub(1).min(6);
        let delay = Duration::from_millis(BASE_MS.saturating_mul(1u64 << shift).min(MAX_MS));
        self.next = Some(now + delay);
        delay
    }

    fn reset(&mut self) {
        self.attempts = 0;
        self.next = None;
    }
}

fn persist_periodic_checkpoint_retrying(
    engine: &Arc<SearchEngine>, path: &Path, dirty_count: &mut usize,
    last_save: &mut Instant, retry: &mut CheckpointRetryState, save_every: Duration,
    fold_policy: FoldPolicy,
) {
    if retry.is_waiting() { return; }
    match persist_periodic_checkpoint(engine, path, dirty_count, last_save, save_every, fold_policy) {
        Ok(()) => retry.reset(),
        Err(error) => {
            let delay = retry.record_failure(Instant::now());
            tracing::warn!(%error, state="waiting", dirty=true, waiting="retry_backoff",
                attempts=retry.attempts, retry_after_ms=delay.as_millis() as u64, durable=false,
                "Checkpoint IO failure does not terminate the namespace watcher");
        }
    }
}

fn persist_periodic_checkpoint(
    engine: &Arc<SearchEngine>, path: &Path, dirty_count: &mut usize,
    last_save: &mut Instant, save_every: Duration, fold_policy: FoldPolicy,
) -> anyhow::Result<()> {
    // WAL-2: durability and folding are separate cadences.
    // - heartbeat (cheap, ~5s): fsync the unflushed journal suffix. Crash
    //   window = seconds, independent of fold cost.
    // - fold (expensive, ~1 GB full-segment copies): only when the WAL is
    //   big, the journal is huge, or a long time passed. `save_every`
    //   survives as a floor for fold spacing (never more often than before),
    //   but heartbeats always run at 5s regardless.
    const HEARTBEAT: Duration = Duration::from_secs(5);
    if *dirty_count == 0 && !engine.has_pending_persistence() { return Ok(()); }
    let layout = V6Layout::for_index(path);
    // Heartbeat cadence: fixed 5s, or faster if the operator asked for it.
    // (`save_every` no longer gates folds — that was the 1 GB-per-commit
    // storm. It survives as an upper bound on heartbeat spacing.)
    let hb_every = save_every.min(HEARTBEAT);
    // 1) Heartbeat first: journal -> WAL (durable in seconds).
    if last_save.elapsed() >= hb_every {
        *last_save = Instant::now();
        match engine.wal_heartbeat(&layout.dir) {
            Ok(findx2_core::HeartbeatOutcome::None) => {}
            Ok(findx2_core::HeartbeatOutcome::Appended { seq }) => {
                tracing::debug!(seq, "WAL heartbeat appended");
            }
            Ok(findx2_core::HeartbeatOutcome::ForceFold) => {
                // Unreplayable marker pending: fold now (commit turns it
                // into a full snapshot, which converges).
                return fold_if_due(engine, path, dirty_count, true, fold_policy);
            }
            Err(e) => return Err(anyhow::anyhow!("WAL heartbeat failed: {e}")),
        }
    }
    // 2) Fold (take + commit) only when due.
    fold_if_due(engine, path, dirty_count, false, fold_policy)
}

/// 占用树（目录聚合 + 文件链接 + freshness + 拓扑 staging）的最小预算估算。
/// 与 `UsageRuntime::reserve` 的 next_power_of_two 容量模型对齐，再留 50% 余量。
fn usage_budget_floor(entries: usize, dirs: usize) -> usize {
    let n = entries.max(1).next_power_of_two();
    let d = dirs.max(1).next_power_of_two();
    let required = d
        .saturating_mul(64)
        .saturating_add(n.saturating_mul(8))
        .saturating_add(n.div_ceil(4))
        .saturating_add(dirs.saturating_mul(9))
        .saturating_add(16 * 1024 * 1024);
    required.saturating_add(required / 2)
}

/// Fold gating: size-, memory- and time-based. `force` bypasses everything
/// (FullResync pending, shutdown, tests). The reason is logged so the
/// 1 GB copy stays attributable (size / journal-RAM / staleness / forced).
fn fold_if_due(
    engine: &Arc<SearchEngine>, path: &Path, dirty_count: &mut usize, force: bool,
    fold_policy: FoldPolicy,
) -> anyhow::Result<()> {
    // 多卷 USN watch 线程会各自按 50ms 轮询 try_maybe_persist；staleness 到点时
    // 若同时看到"该 fold 了"，旧实现会一起打印 fold due 并排队做多次全量快照
    // （实测一次 staleness 刷出 ~700 行日志 + 重复 gen）。这里用非阻塞门闸让
    // 只一个线程执行 fold，其余直接跳过；force（shutdown/fullresync）才排队等待。
    let _gate = if force {
        Some(fold_gate().lock().unwrap_or_else(|e| e.into_inner()))
    } else {
        match fold_gate().try_lock() {
            Ok(g) => Some(g),
            Err(_) => return Ok(()),
        }
    };
    let Some(reason) = fold_reason(engine, path, *dirty_count, force, fold_policy) else { return Ok(()); };
    if persist_index(engine, path)? {
        tracing::info!(reason, dirty = *dirty_count, "fold due");
        crate::win_service::append_service_log(&format!("fold due ({reason}), dirty {dirty_count}"));
        *dirty_count = 0;
        last_fold_ms().store(commit_clock_ms(), Ordering::Relaxed);
        if engine.metadata_ready() { maybe_rebuild_trigram(engine, path); }
    }
    Ok(())
}

fn fold_gate() -> &'static std::sync::Mutex<()> {
    static GATE: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    GATE.get_or_init(|| std::sync::Mutex::new(()))
}

/// Pure fold predicate (unit-tested): fold when the WAL is big, the journal
/// is huge (RAM bound), the maximum staleness is reached, or forced.
/// Quiet trickle folds at FOLD_MAX; there is no minimum spacing because
/// every trigger resets itself (dirty clears, WAL retains, force is one-shot).
pub(crate) fn fold_due(engine: &SearchEngine, path: &Path, dirty: usize, policy: FoldPolicy) -> bool {
    fold_reason(engine, path, dirty, false, policy).is_some()
}

fn fold_reason(engine: &SearchEngine, path: &Path, dirty: usize, force: bool, policy: FoldPolicy) -> Option<&'static str> {
    if force {
        return Some("forced(fullresync/shutdown/test)");
    }
    if dirty == 0 && !engine.has_pending_persistence() { return None; }
    if dirty >= policy.fold_dirty { return Some("journal-ram"); }
    if findx2_core::wal_file_len(&V6Layout::for_index(path).dir) >= policy.fold_bytes { return Some("wal-size"); }
    if last_fold_ms().load(Ordering::Relaxed).saturating_add(policy.fold_max.as_millis() as u64) <= commit_clock_ms() {
        return Some("staleness");
    }
    None
}

/// Process-wide clock (wall millis) of the last successful fold.
/// Atomic so per-volume watch threads share one fold schedule without a lock.
fn last_fold_ms() -> &'static AtomicU64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    &LAST
}
fn commit_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Index layout dir captured at boot so the status IPC can report WAL
/// depth without threading the path through every pipe handler.
fn index_layout_dir() -> &'static std::sync::Mutex<Option<std::path::PathBuf>> {
    static DIR: std::sync::OnceLock<std::sync::Mutex<Option<std::path::PathBuf>>> = std::sync::OnceLock::new();
    DIR.get_or_init(Default::default)
}

pub(crate) fn note_index_layout_dir(dir: std::path::PathBuf) {
    *index_layout_dir().lock().unwrap_or_else(|e| e.into_inner()) = Some(dir);
}

/// (WAL bytes pending fold, seconds since last successful fold or None).
/// Best-effort: I/O errors report 0 rather than failing the status query.
pub(crate) fn persistence_health_snapshot() -> (u64, Option<u64>) {
    let wal_bytes = index_layout_dir()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|dir| findx2_core::wal_file_len(dir))
        .unwrap_or(0);
    let age_ms = commit_clock_ms().saturating_sub(last_fold_ms().load(Ordering::Relaxed));
    let fold_age = (last_fold_ms().load(Ordering::Relaxed) != 0).then_some(age_ms / 1000);
    (wal_bytes, fold_age)
}
#[cfg(test)]
pub(crate) fn reset_fold_clock() {
    last_fold_ms().store(0, Ordering::Relaxed);
}

/// Stamp the fold clock with now (suppress the FOLD_MAX arm: boot, and tests
/// that exercise the heartbeat path without folding).
pub(crate) fn stamp_fold_clock() {
    last_fold_ms().store(commit_clock_ms(), Ordering::Relaxed);
}

#[derive(Default)]
struct PersistenceIoHealth {
    last_io_success_ms: Option<u128>,
    last_io_failure_ms: Option<u128>,
    last_error: Option<String>,
}
fn persistence_io_health() -> &'static std::sync::Mutex<PersistenceIoHealth> {
    static HEALTH: std::sync::OnceLock<std::sync::Mutex<PersistenceIoHealth>> = std::sync::OnceLock::new();
    HEALTH.get_or_init(Default::default)
}

pub(crate) fn last_persistence_error() -> Option<String> {
    persistence_io_health().lock().unwrap_or_else(|e| e.into_inner()).last_error.clone()
}

// Retain a drained batch on error AND unwinding. Recover the writer mutex after
/// 全量快照至少需要 3 GiB 余量：v6 一代快照实测约 1.6 GiB，加上临时文件/
/// 并发写入与 WAL 保留，低于该值会写到一半 ENOSPC（曾导致 C 盘仅剩
/// 0.2 GiB、连续重试冲击磁盘）。检查失败时宁可让检查点退避，也不要启动
/// 一次注定失败、且会长时间占住 IndexStore 读锁的 1.6 GiB 快照。
const MIN_FULL_SNAPSHOT_FREE_BYTES: u64 = 3 * 1024 * 1024 * 1024;

fn full_snapshot_space_ok(free: Option<u64>) -> bool {
    free.is_none_or(|b| b >= MIN_FULL_SNAPSHOT_FREE_BYTES)
}

fn volume_free_bytes_for(path: &Path) -> Option<u64> {
    for a in path.ancestors() {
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

// poison so a panic cannot silently disable all future persistence attempts.
struct UnacknowledgedBatch<'a> {
    engine: &'a SearchEngine,
    batch: Option<findx2_core::CommitBatch>,
}
impl Drop for UnacknowledgedBatch<'_> {
    fn drop(&mut self) {
        if let Some(batch) = self.batch.take() { self.engine.restore_persistence_batch(batch); }
    }
}

pub(crate) fn persist_index(engine: &SearchEngine, path: &Path) -> anyhow::Result<bool> {
    persist_index_with(engine, path, |layout, batch| {
        v6_try_commit(layout, batch).map_err(|e| anyhow::anyhow!("{e:#}"))
    })
}

pub(crate) fn persist_index_with(
    engine: &SearchEngine, path: &Path,
    writer: impl FnOnce(&V6Layout, &findx2_core::CommitBatch) -> anyhow::Result<CommitOutcome>,
) -> anyhow::Result<bool> {
    let lifecycle=crate::runtime_lifecycle::enter(engine,"persister").map_err(anyhow::Error::msg)?.require_result();
    lifecycle.finish_persistence(persist_index_with_inner(engine,path,writer))
}
fn persist_index_with_inner(
    engine:&SearchEngine,path:&Path,
    writer:impl FnOnce(&V6Layout,&findx2_core::CommitBatch)->anyhow::Result<CommitOutcome>,
)->anyhow::Result<bool>{
    let _guard = match persist_lock().try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => {
            tracing::warn!("Recovering checkpoint writer after panic; retained batch requires full repair");
            e.into_inner()
        }
        Err(std::sync::TryLockError::WouldBlock) => {
            tracing::debug!(state="waiting", dirty=true, waiting="writer_busy", durable=false,
                "Checkpoint deferred; dirty state retained");
            return Ok(false);
        }
    };
    persist_index_locked(engine, path, writer)
}

/// The metadata finalizer keeps its producer permit while the existing writer
/// finishes. This is a mutex wait, not success-on-busy or a polling timeout.
/// false means obsolete epoch, NEVER a durability receipt for that epoch.
pub(crate) fn persist_metadata_final(engine: &SearchEngine, path: &Path, epoch: Option<u64>) -> anyhow::Result<bool> {
    persist_metadata_final_with(engine, path, epoch, |layout, batch| {
        v6_try_commit(layout, batch).map_err(|e| anyhow::anyhow!("{e:#}"))
    })
}
fn persist_metadata_final_with(
    engine: &SearchEngine, path: &Path, epoch: Option<u64>,
    writer: impl FnOnce(&V6Layout, &findx2_core::CommitBatch) -> anyhow::Result<CommitOutcome>,
) -> anyhow::Result<bool> {
    // No producer is joined and no admission lock is held while waiting. The
    // caller already owns an active finalizer, so STOP must drain it, not free RAM.
    let _guard = persist_lock().lock().unwrap_or_else(|e| e.into_inner());
    if epoch.is_some_and(|e| engine.metadata_epoch() != e) { return Ok(false); }
    anyhow::ensure!(engine.metadata_ready(), "metadata coverage changed before final commit");
    persist_index_locked(engine, path, writer)?;
    // An epoch replacement during real IO cannot complete the old finalizer.
    if epoch.is_some_and(|e| engine.metadata_epoch() != e) { return Ok(false); }
    anyhow::ensure!(engine.metadata_ready(), "metadata coverage changed during final commit");
    Ok(true)
}
fn persist_index_locked(
    engine: &SearchEngine, path: &Path,
    writer: impl FnOnce(&V6Layout, &findx2_core::CommitBatch) -> anyhow::Result<CommitOutcome>,
) -> anyhow::Result<bool> {
    // Tip + take are one atomic fold-take (core holds the WAL mutex across
    // both): a heartbeat append can neither slip between them nor interleave
    // a drain. batch.wal_seq = tip at take; the commit below folds exactly
    // that. Heartbeats appended during the commit IO carry higher seqs and
    // replay later; the pre-length guard keeps recovery exact either way.
    let Some((wal_seq, flushed_before, batch)) = engine.wal_take_for_fold(&V6Layout::for_index(path).dir) else { return Ok(true); };
    let mut pending = UnacknowledgedBatch { engine, batch: Some(batch) };
    let layout = V6Layout::for_index(path);
    let batch = pending.batch.as_ref().unwrap();
    let started = Instant::now();
    let result = (|| -> anyhow::Result<()> {
        match writer(&layout, batch)? {
            CommitOutcome::Delta { applied, bytes, generation } => {
                tracing::debug!(applied, bytes, generation, "Checkpoint delta IO completed");
                let phys = findx2_core::take_commit_physical_bytes();
                let fallback = findx2_core::take_clone_fallbacks();
                let clone_err = findx2_core::take_last_clone_error();
                crate::win_service::append_service_log(&format!(
                    "checkpoint delta: {applied} mutations, {bytes} delta bytes, {phys} disk bytes, clone_fallback={fallback} clone_err={clone_err}, wal {wal_seq}, gen {generation}"
                ));
            }
            CommitOutcome::NeedFull { reason } => {
                info!(%reason, "Checkpoint requires full repair/snapshot");
                crate::win_service::append_service_log(&format!(
                    "checkpoint FULL snapshot ({reason})"
                ));
                let free = volume_free_bytes_for(path);
                if !full_snapshot_space_ok(free) {
                    return Err(anyhow::anyhow!(
                        "索引卷可用空间不足，暂缓全量快照：仅 {:.2} GiB，至少需要 3.00 GiB",
                        free.unwrap_or(0) as f64 / 1073741824.0
                    ));
                }
                let store = engine.index_store();
                // Snapshot coverage = exactly the take tip: the snapshot
                // folds RAM (a superset of the drained batch), while newer
                // heartbeat frames stay live and replay later. Claiming more
                // (the live tip) would skip frames whose content never made
                // it into the files.
                let generation = v6_save_full_at(&layout, &store, batch.wal_seq).map_err(|e| anyhow::anyhow!("{e:#}"))?;
                info!(generation, "Checkpoint full snapshot IO completed");
                let phys = findx2_core::take_commit_physical_bytes();
                crate::win_service::append_service_log(&format!("checkpoint full snapshot done, gen {generation}, {phys} disk bytes"));
            }
        }
        Ok(())
    })();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
    let mut health = persistence_io_health().lock().unwrap_or_else(|e| e.into_inner());
    match result {
        Ok(()) => {
            pending.batch.take(); // acknowledge only after the ENTIRE writer succeeds
            // The published generation folds everything through wal_seq.
            // Retention rewrites the file, so trigger it lazily by size;
            // stale lower-seq frames are filtered by seq on recovery anyway.
            if findx2_core::wal_file_len(&layout.dir) > (32 << 20) {
                if let Err(e) = findx2_core::wal_retain_from(&layout.dir, wal_seq + 1) {
                    tracing::warn!(%e, "WAL retain failed; stale frames replay-harmless on next boot");
                }
            }
            health.last_io_success_ms = Some(now);
            health.last_error = None;
            info!(state="io_completed", dirty=engine.has_pending_persistence(),
                metadata_ready=engine.metadata_ready(),
                last_io_success_ms=?health.last_io_success_ms, last_io_failure_ms=?health.last_io_failure_ms,
                elapsed_ms=started.elapsed().as_millis() as u64,
                durable=true, transactional=true,
                "Checkpoint generation published; protocol durable, not a certified physical power-loss result");
            Ok(true)
        }
        Err(error) => {
            // Roll the WAL back to the take tip: heartbeats appended during
            // the failed commit covered re-queued journal content; without
            // truncation the next heartbeat would frame it twice and
            // recovery would replay duplicates. Then restore the flushed
            // prefix so the next heartbeat reframes exactly the gap.
            if let Err(e) = findx2_core::wal_truncate_after(&layout.dir, wal_seq) {
                tracing::warn!(%e, wal_seq, "WAL truncate-after failed after commit error");
            }
            engine.wal_advance_flushed(flushed_before);
            drop(pending); // restore first, including mutations arriving during IO
            health.last_io_failure_ms = Some(now);
            health.last_error = Some(format!("{error:#}"));
            tracing::error!(state="failed", dirty=true, retry="full_snapshot", durable=false,
                metadata_ready=engine.metadata_ready(),
                last_io_success_ms=?health.last_io_success_ms, last_io_failure_ms=?health.last_io_failure_ms,
                error=%error, "Checkpoint failed; batch retained for repair");
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    fn checkpoint_test_guard()->std::sync::MutexGuard<'static,()> {
        static LOCK:std::sync::Mutex<()>=std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|p|p.into_inner())
    }
    #[test]
    fn shutdown_marker_publishes_shared_stop_and_releases_fake_watcher() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let marker = std::env::temp_dir().join(format!("findx-shutdown-unit-{}-{stamp}.signal", std::process::id()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        assert!(!super::shutdown_requested(&stop, Some(&marker)));
        let worker_stop = stop.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            while !worker_stop.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            tx.send(()).unwrap();
        });
        std::fs::write(&marker, b"owned test stop").unwrap();
        let started = std::time::Instant::now();
        assert!(super::shutdown_requested(&stop, Some(&marker)));
        assert!(stop.load(std::sync::atomic::Ordering::SeqCst));
        rx.recv_timeout(std::time::Duration::from_secs(1)).expect("watcher must observe stop, not sit through the ten-second grace");
        worker.join().unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        std::fs::remove_file(marker).unwrap();
    }
    #[test]
    fn preexisting_external_stop_does_not_require_a_marker() {
        let stop = std::sync::atomic::AtomicBool::new(true);
        assert!(super::shutdown_requested(&stop, None));
    }
    use super::{merge_rebuilt_volume, resume_usn_after_rebuild};
    use findx2_core::{IndexBuilder, RawEntry};

    fn tiny_store(letter: u8, journal: u64, usn: u64, name: &str) -> findx2_core::IndexStore {
        let dirs = vec![RawEntry {
            file_id: 100,
            file_id_128: None,
            parent_id: 0,
            name: "Users".into(),
            size: 0,
allocated: 0,
            mtime: 0,
            ctime: 0,
            attrs: 0x10,
            is_dir: true,
        }];
        let files = vec![RawEntry {
            file_id: 1,
            file_id_128: None,
            parent_id: 100,
            name: name.into(),
            size: 10,
allocated: 0,
            mtime: 1,
            ctime: 1,
            attrs: 0,
            is_dir: false,
        }];
        IndexBuilder::new(letter, 1, journal, usn)
            .build_from_raw(files, dirs, true)
            .unwrap()
    }

    #[test]
    fn partial_backfill_shutdown_persists_namespace_cursor_without_claiming_ready() {
        let _checkpoint=checkpoint_test_guard();
        let dir=std::env::temp_dir().join(format!("findx-partial-shutdown-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&dir).unwrap();let path=dir.join("synthetic.bin");let layout=findx2_core::V6Layout::for_index(&path);
        let mut store=tiny_store(b'C',7,100,"public-file.txt");store.metadata_ready=false;store.set_track_mutations(true);
        findx2_core::v6_save_full(&layout,&store).unwrap();
        let engine=findx2_core::SearchEngine::new(store);engine.enable_usage(16*1024*1024).unwrap();
        let ticket=engine.metadata_ticket_by_id(b'C',1).unwrap();assert!(engine.commit_metadata(ticket,456,0,0).unwrap());
        engine.apply_volume_batch(b'C',&[findx2_core::ChangeEvent::Create {entry:RawEntry{file_id:2,file_id_128:None,parent_id:100,name:"public-new.txt".into(),size:123, allocated: 0,mtime:0,ctime:0,attrs:0,is_dir:false}}],7,200).unwrap();
        assert!(super::persist_shutdown_checkpoint(&engine,&path).unwrap());
        let restored=findx2_core::v6_load(&layout).unwrap();
        assert!(!restored.metadata_ready);assert_eq!(restored.volumes[0].last_usn,200);
        let i=restored.entry_on_volume(b'C',1).unwrap();assert_eq!(restored.entries[i as usize].size,456);
        assert!(restored.entry_on_volume(b'C',2).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }



    #[test]
    fn shutdown_actual_writer_faults_reach_expected_stage_and_ipc_without_ack() {
        use findx2_core::PersistFault;
        for (label, fault, expected) in [
            ("quota", PersistFault::DiskFull { max_bytes: 0 }, "disk full (injected quota"),
            // 该路径是 v9 基上的增量提交：先解压重基为原始 v8 段，故障注入落在 entries.dat。
            ("short", PersistFault::ShortWrite { file: "entries.dat".into(), max_bytes: 0 }, "injected short write: entries.dat"),
            ("access", PersistFault::AccessDenied { file: "entries.dat".into() }, "injected access failure: entries.dat"),
            ("synced", PersistFault::AfterDataSync, "injected failure after data sync"),
            ("before-publish", PersistFault::BeforePublish, "injected failure before publish"),
            ("rename", PersistFault::RenameFail, "injected rename failure"),
        ] {
            let (path, engine) = checkpoint_fixture(label);
            let layout=findx2_core::V6Layout::for_index(&path);
            let pointer=layout.dir.join("published.json");
            let before=std::fs::read(&pointer).unwrap();
            checkpoint_patch(&engine,456);
            findx2_core::set_persist_fault(fault);
            let io=super::persist_shutdown_checkpoint(&engine,&path);
            findx2_core::clear_persist_fault();
            let error=format!("{:#}",io.as_ref().expect_err("fault must reach actual writer"));
            assert!(error.contains(expected),"{label} reached wrong failure stage: {error}");
            assert!(matches!(crate::shutdown::require_checkpoint_result(io, || engine.has_pending_persistence()), Err(crate::shutdown::CheckpointFailure::Writer(_))));
            assert!(engine.has_pending_persistence());
            assert_eq!(std::fs::read(&pointer).unwrap(),before,"failure must not replace published pointer");
            assert_eq!(restored_size(&path),10,"failed save must retain prior complete generation");
            let slot=std::sync::Arc::new(std::sync::RwLock::new(Some(engine.clone())));
            match crate::ipc_dispatch::process_request(&slot,findx2_ipc::IpcRequest::UpgradeCapabilities { protocol_version: 1 }) {
                findx2_ipc::IpcResponse::UpgradeCapabilitiesResult { durable_prepare:false, last_checkpoint_error:Some(e), .. } => assert!(e.contains(expected),"IPC lost actual cause: {e}"),
                response=>panic!("missing failure or falsely enabled prepare: {response:?}"),
            }
            assert!(super::persist_shutdown_checkpoint(&engine,&path).unwrap());
            assert!(!engine.has_pending_persistence());
            assert_eq!(restored_size(&path),456);
            assert!(super::last_persistence_error().is_none());
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }

    fn checkpoint_fixture(label: &str) -> (std::path::PathBuf, std::sync::Arc<findx2_core::SearchEngine>) {
        let dir = std::env::temp_dir().join(format!("findx-t153-{label}-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        let path=dir.join("synthetic.bin");
        let mut store=tiny_store(b'C',7,100,"public-file.txt");
        store.metadata_ready=false;store.set_track_mutations(true);
        findx2_core::v6_save_full(&findx2_core::V6Layout::for_index(&path),&store).unwrap();
        let engine=std::sync::Arc::new(findx2_core::SearchEngine::new(store));
        engine.enable_usage(16*1024*1024).unwrap();
        (path,engine)
    }
    fn metadata_finalizer_fixture(label: &str) -> (std::path::PathBuf, std::sync::Arc<findx2_core::SearchEngine>, crate::runtime_lifecycle::Owner) {
        let (path,e)=checkpoint_fixture(label);
        let owner=crate::runtime_lifecycle::Owner::attach(e.clone(),path.clone(),std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
        checkpoint_patch(&e,456);
        assert!(e.complete_metadata_if_covered(e.metadata_epoch()).unwrap());
        (path,e,owner)
    }
    #[test]
    fn metadata_finalizer_real_writer_contention_retains_owner_then_commits() {
        use std::{sync::mpsc,thread,time::Duration};
        let (path,e,owner)=metadata_finalizer_fixture("finalizer-busy");
        let (entered,seen)=mpsc::channel();let (release,go)=mpsc::channel();
        let w=e.clone();let p=path.clone();
        let writer=thread::spawn(move||super::persist_index_with(&w,&p,|layout,batch|{
            entered.send(()).unwrap();go.recv_timeout(Duration::from_secs(5)).unwrap();
            findx2_core::v6_try_commit(layout,batch).map_err(|e|anyhow::anyhow!("{e:#}"))
        }));
        seen.recv_timeout(Duration::from_secs(5)).unwrap();
        let permit=crate::runtime_lifecycle::reserve(&e,"metadata-finalizer").unwrap().unwrap().require_result();
        let (done,result)=mpsc::channel();let f=e.clone();let p=path.clone();let epoch=e.metadata_epoch();
        let finalizer=thread::spawn(move||{let activity=permit.activate();done.send(activity.finish_persistence(super::persist_metadata_final(&f,&p,Some(epoch)))).unwrap();});
        assert!(result.recv_timeout(Duration::from_millis(40)).is_err());
        assert!(owner.retained_errors().is_empty());
        release.send(()).unwrap();assert!(writer.join().unwrap().unwrap());
        assert!(result.recv_timeout(Duration::from_secs(5)).unwrap().unwrap());finalizer.join().unwrap();
        assert!(owner.retained_errors().is_empty());
        let disk=findx2_core::v6_load(&findx2_core::V6Layout::for_index(&path)).unwrap();assert!(disk.metadata_ready);
        assert_eq!(disk.entries[disk.entry_on_volume(b'C',1).unwrap() as usize].size,456);
        drop(owner);std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn metadata_finalizer_epoch_replaced_while_waiting_or_during_io_cannot_complete() {
        use std::{sync::mpsc,thread,time::Duration};
        let (path,e,owner)=metadata_finalizer_fixture("finalizer-epoch");let epoch=e.metadata_epoch();
        let guard=super::persist_lock().lock().unwrap_or_else(|e|e.into_inner());
        let f=e.clone();let p=path.clone();let (started,begin)=mpsc::channel();
        let job=thread::spawn(move||{started.send(()).unwrap();super::persist_metadata_final_with(&f,&p,Some(epoch),|_,_|panic!("obsolete writer must not run"))});
        begin.recv_timeout(Duration::from_secs(5)).unwrap();e.enable_usage(16*1024*1024).unwrap();drop(guard);
        assert!(!job.join().unwrap().unwrap());
        checkpoint_patch(&e,789);assert!(e.complete_metadata_if_covered(e.metadata_epoch()).unwrap());let epoch=e.metadata_epoch();
        let replacement=std::cell::Cell::new(None);
        assert!(!super::persist_metadata_final_with(&e,&path,Some(epoch),|layout,batch|{
            let outcome=findx2_core::v6_try_commit(layout,batch).map_err(|e|anyhow::anyhow!("{e:#}"))?;
            e.enable_usage(16*1024*1024).unwrap();replacement.set(Some((e.metadata_epoch(),e.metadata_ready())));Ok(outcome)
        }).unwrap());
        assert_ne!(epoch,e.metadata_epoch());
        // Re-enabling tracking over already complete metadata need not make the
        // new store incomplete. The old finalizer must leave its actual state
        // unchanged and still MUST return obsolete, not a completion receipt.
        assert_eq!(Some((e.metadata_epoch(),e.metadata_ready())),replacement.get());
        drop(owner);std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn metadata_finalizer_real_writer_failure_retains_ram_and_requires_real_retry() {
        let (path,e,owner)=metadata_finalizer_fixture("finalizer-failure");let epoch=e.metadata_epoch();
        let permit=crate::runtime_lifecycle::reserve(&e,"metadata-finalizer").unwrap().unwrap().require_result().activate();
        findx2_core::set_persist_fault(findx2_core::PersistFault::AfterDataSync);
        let failed=permit.finish_persistence(super::persist_metadata_final(&e,&path,Some(epoch)));
        findx2_core::clear_persist_fault();
        assert!(format!("{:#}",failed.unwrap_err()).contains("after data sync"));
        assert!(e.has_pending_persistence());assert!(!owner.retained_errors().is_empty());
        assert_eq!(e.index_store().entries[e.index_store().entry_on_volume(b'C',1).unwrap() as usize].size,456);
        let permit=crate::runtime_lifecycle::reserve(&e,"metadata-finalizer").unwrap().unwrap().require_result().activate();
        assert!(permit.finish_persistence(super::persist_metadata_final(&e,&path,Some(epoch))).unwrap());
        assert!(owner.retained_errors().is_empty());assert!(!e.has_pending_persistence());
        let disk=findx2_core::v6_load(&findx2_core::V6Layout::for_index(&path)).unwrap();assert!(disk.metadata_ready);
        drop(owner);std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }


    #[test]
    fn observed_deleted_identity_denial_fences_later_batches_and_durable_cursor() {
        let _checkpoint=checkpoint_test_guard();
        let _health=crate::watch_health::test_health_guard();
        let (path,engine)=checkpoint_fixture("t164-denied-identity");
        let mut gate=crate::watch_health::NamespaceGate::default();
        let observed="bound unlink identity metadata unavailable: 拒绝访问。 (0x80070005); cursor retained";
        assert!(gate.prepare(b'C',Err(observed.into())).is_err());
        assert!(gate.blocked);
        assert!(crate::watch_health::watch_error_summary().unwrap().contains(observed));
        for _ in 0..3 {
            assert!(gate.prepare(b'C',Ok(vec![findx2_core::ChangeEvent::Delete{file_id:1}])).is_err());
            assert!(gate.apply(&engine,b'C',&[],7,999).is_err());
        }
        assert!(super::persist_shutdown_checkpoint(&engine,&path).unwrap());
        let restored=findx2_core::v6_load(&findx2_core::V6Layout::for_index(&path)).unwrap();
        assert_eq!(restored.volumes[0].last_usn,100);
        assert!(restored.entry_on_volume(b'C',1).is_some());
        assert!(crate::watch_health::watch_error_summary().unwrap().contains(observed));
        crate::watch_health::set_watch_error('C',None);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    fn checkpoint_patch(engine: &findx2_core::SearchEngine, size:u64) {
        let ticket=engine.metadata_ticket_by_id(b'C',1).unwrap();
        assert!(engine.commit_metadata(ticket,size,0,0).unwrap());
    }
    fn restored_size(path:&std::path::Path) -> u64 {
        let store=findx2_core::v6_load(&findx2_core::V6Layout::for_index(path)).unwrap();
        assert!(!store.metadata_ready);
        let size=store.entries[store.entry_on_volume(b'C',1).unwrap() as usize].size;
        let reader=findx2_core::SearchEngine::new(store);
        let q=findx2_core::QueryParser::parse("public-file.txt").unwrap();
        let (hits,total)=reader.search(&q,&findx2_core::SearchOptions::default()).unwrap();
        assert_eq!(total,1);assert_eq!(hits.len(),1);assert_eq!(hits[0].size,size);
        size
    }

    #[test]
    fn checkpoint_partial_metadata_is_journaled_before_any_overlay_drain() {
        let _checkpoint=checkpoint_test_guard();
        let (path,engine)=checkpoint_fixture("mirroring");
        checkpoint_patch(&engine,456);
        engine.set_backfill_error(Some("80 metadata access errors remain".into()));
        let batch=engine.take_persistence_batch().expect("accepted partial metadata must create a persistence batch");
        assert!(!batch.metadata_ready);
        assert!(batch.mutations.iter().any(|m| matches!(m,findx2_core::Mutation::MetadataBatch(items) if items.iter().any(|(_,bytes)| u64::from_le_bytes(bytes[..8].try_into().unwrap())==456))));
        let store=engine.index_store();
        assert_eq!(store.entries[store.entry_on_volume(b'C',1).unwrap() as usize].size,456);
        drop(store);
        engine.restore_persistence_batch(batch);
        assert!(!engine.metadata_ready());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn checkpoint_periodic_heartbeat_then_fold_preserves_namespace_and_cursor() {
        let (path,engine)=checkpoint_fixture("periodic");
        super::stamp_fold_clock();
        checkpoint_patch(&engine,456);
        engine.set_backfill_error(Some("80 metadata access errors remain".into()));
        engine.apply_volume_batch(b'C',&[findx2_core::ChangeEvent::Create {entry:RawEntry{file_id:2,file_id_128:None,parent_id:100,name:"public-new.txt".into(),size:123, allocated: 0,mtime:0,ctime:0,attrs:0,is_dir:false}}],7,200).unwrap();
        let new_ticket=engine.metadata_ticket_by_id(b'C',2).unwrap();
        assert!(engine.commit_metadata(new_ticket,999,0,0).unwrap());
        let mut dirty=1;
        let mut last=std::time::Instant::now();
        let layout=findx2_core::V6Layout::for_index(&path);
        super::persist_periodic_checkpoint(&engine,&path,&mut dirty,&mut last,std::time::Duration::from_secs(30),super::FoldPolicy::default()).unwrap();
        assert_eq!(restored_size(&path),10,"not due must remain unchanged");
        assert_eq!(dirty,1);
        // Heartbeat due: journal fsync-appended, NOT folded (gen untouched).
        super::stamp_fold_clock();
        last-=std::time::Duration::from_secs(31);
        super::persist_periodic_checkpoint(&engine,&path,&mut dirty,&mut last,std::time::Duration::from_secs(30),super::FoldPolicy::default()).unwrap();
        assert_eq!(dirty,1,"heartbeat retains dirty; only a fold clears it");
        assert_eq!(restored_size(&path),10,"heartbeat must not publish a generation");
        let frames=findx2_core::wal_read_from(&layout.dir,1).unwrap();
        match frames {
            findx2_core::WalRead::Frames { frames, truncated_tail } => {
                assert!(!truncated_tail);
                assert_eq!(frames.len(),1,"one heartbeat = one frame");
                assert_eq!(frames[0].seq,1);
                assert!(frames[0].batch.mutations.len()>=2);
            }
        }
        // Fold (the old commit path) publishes everything heartbeat-covered.
        assert!(super::persist_index(&engine,&path).unwrap());
        assert_eq!(dirty,1,"direct fold does not touch the caller's dirty counter");
        assert_eq!(restored_size(&path),456);
        let restored=findx2_core::v6_load(&findx2_core::V6Layout::for_index(&path)).unwrap();
        assert_eq!(restored.volumes[0].last_usn,200);
        let new=restored.entry_on_volume(b'C',2).unwrap() as usize;
        assert_eq!(restored.entries[new].size,999);
        assert!(!engine.metadata_ready());
        assert_eq!(engine.backfill_error_snapshot().as_deref(),Some("80 metadata access errors remain"));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn checkpoint_io_failure_retains_batch_and_concurrent_writes_then_retries() {
        let _checkpoint=checkpoint_test_guard();
        let (path,engine)=checkpoint_fixture("failure-retry");
        // Real filesystem failure: a required segment is missing. The writer
        // fails after draining; no permission changes or real index are involved.
        checkpoint_patch(&engine,456);
        // Do not sabotage the published generation file; an injected writer failure
        // keeps the committed generation intact and still retains the drained batch.
        findx2_core::set_persist_fault(findx2_core::PersistFault::AfterDataSync);
        assert!(super::persist_index(&engine,&path).is_err());
        findx2_core::clear_persist_fault();
        assert!(engine.has_pending_persistence());
        checkpoint_patch(&engine,789);
        engine.apply_volume_batch(b'C',&[],7,201).unwrap();
        assert!(super::persist_index(&engine,&path).unwrap());
        assert_eq!(restored_size(&path),789);
        let restored=findx2_core::v6_load(&findx2_core::V6Layout::for_index(&path)).unwrap();
        assert_eq!(restored.volumes[0].last_usn,201);
        assert!(!engine.has_pending_persistence());
        // A mutation arriving during the drained batch IO remains queued; on a
        // reported failure it is repaired together with the old batch.
        checkpoint_patch(&engine,900);
        assert!(super::persist_index_with(&engine,&path,|_,_| {
            let worker=engine.clone();
            std::thread::spawn(move||checkpoint_patch(&worker,901)).join().unwrap();
            anyhow::bail!("injected writer access failure after concurrent accepted metadata")
        }).is_err());
        assert!(engine.has_pending_persistence());
        assert!(super::persist_index(&engine,&path).unwrap());
        assert_eq!(restored_size(&path),901);
        assert!(super::persist_index(&engine,&path).unwrap());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }



    #[test]
    fn checkpoint_success_does_not_acknowledge_metadata_arriving_during_io() {
        let _checkpoint=checkpoint_test_guard();
        let (path,engine)=checkpoint_fixture("late-after-snapshot");
        checkpoint_patch(&engine,456);
        let io = super::persist_index_with(&engine,&path,|layout,batch| {
            let result=findx2_core::v6_try_commit(layout,batch).map_err(|e|anyhow::anyhow!("{e:#}"))?;
            let writer=engine.clone();
            std::thread::spawn(move||checkpoint_patch(&writer,789)).join().unwrap();
            Ok(result)
        });
        assert_eq!(crate::shutdown::require_checkpoint_result(io, || engine.has_pending_persistence()),
            Err(crate::shutdown::CheckpointFailure::NewerMutations));
        assert_eq!(restored_size(&path),456);
        assert!(engine.has_pending_persistence(),"newer accepted metadata cannot be acknowledged by an older batch");
        assert!(super::persist_index(&engine,&path).unwrap());
        assert_eq!(restored_size(&path),789);
        assert!(!engine.has_pending_persistence());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn checkpoint_disk_failure_does_not_end_watcher_and_retry_is_backed_off() {
        let _checkpoint=checkpoint_test_guard();
        let (path,engine)=checkpoint_fixture("periodic-retry");
        super::reset_fold_clock();
        checkpoint_patch(&engine,456);
        findx2_core::set_persist_fault(findx2_core::PersistFault::DiskFull { max_bytes: 16 });
        // Force a fold via the journal-RAM bound (size/time arms stay quiet
        // on fixtures); the fold fails on injected DiskFull.
        let mut dirty=1usize<<20;
        let mut last=std::time::Instant::now();
        let original=last;
        let mut retry=super::CheckpointRetryState::default();
        super::persist_periodic_checkpoint_retrying(&engine,&path,&mut dirty,&mut last,&mut retry,std::time::Duration::from_secs(30),super::FoldPolicy::default());
        findx2_core::clear_persist_fault();
        assert!(retry.next.is_some());
        assert_eq!(retry.attempts,1);
        assert_eq!(dirty,1usize<<20,"failed fold retains dirty");
        assert!(engine.has_pending_persistence());
        super::persist_periodic_checkpoint_retrying(&engine,&path,&mut dirty,&mut last,&mut retry,std::time::Duration::from_secs(30),super::FoldPolicy::default());
        assert_eq!(restored_size(&path),10,"backoff holds the retry, disk untouched");
        retry.next=Some(std::time::Instant::now()-std::time::Duration::from_secs(1));
        super::persist_periodic_checkpoint_retrying(&engine,&path,&mut dirty,&mut last,&mut retry,std::time::Duration::from_secs(30),super::FoldPolicy::default());
        assert_eq!(dirty,0);assert!(retry.next.is_none());assert_eq!(retry.attempts,0);
        assert_eq!(restored_size(&path),456);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn checkpoint_retry_backoff_doubles_and_caps() {
        let mut retry = super::CheckpointRetryState::default();
        let now = std::time::Instant::now();
        assert!(!retry.is_waiting());
        for expected_secs in [5u64, 10, 20, 40, 80, 160, 300, 300] {
            assert_eq!(retry.record_failure(now), std::time::Duration::from_secs(expected_secs));
        }
        assert!(retry.next.unwrap() > now);
        retry.reset();
        assert!(!retry.is_waiting());
        assert_eq!(retry.attempts, 0);
    }

    #[test]
    fn checkpoint_repeated_metadata_writes_coalesce_and_observation_is_logged() {
        let _checkpoint=checkpoint_test_guard();
        let (path,engine)=checkpoint_fixture("coalesced");
        for size in 0..10_000 { checkpoint_patch(&engine,size); }
        assert_eq!(engine.pending_metadata_bitmap().0,1);
        assert!(!engine.index_store().has_pending_mutations(),"no retained per-update enum log");
        let batch=engine.take_persistence_batch().unwrap();
        assert_eq!(batch.mutations.len(),1);
        match &batch.mutations[0] {
            findx2_core::Mutation::MetadataBatch(items) => {
                assert_eq!(items.len(),1);
                assert_eq!(u64::from_le_bytes(items[0].1[..8].try_into().unwrap()),9999);
                // v7：u32 idx + [u8; 26]（size/allocated/mtime/ctime/_pad）= 32 字节。
                assert_eq!(std::mem::size_of_val(&items[0]),32);
            }
            _ => panic!("expected compact final metadata projection"),
        }
        engine.restore_persistence_batch(batch);
        assert!(super::persist_index(&engine,&path).unwrap());
        assert_eq!(restored_size(&path),9999);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        // Exercise the directory/FRN observation producer separately from tickets.
        let (path,engine)=checkpoint_fixture("observation");
        let stamp=engine.begin_metadata_observation(engine.metadata_epoch()).unwrap();
        assert_eq!(engine.commit_metadata_observation(b'C',stamp,&[(1,321,0,0,0)],4096).unwrap(),1);
        assert!(engine.has_pending_persistence());
        assert!(super::persist_index(&engine,&path).unwrap());
        assert_eq!(restored_size(&path),321);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn checkpoint_busy_keeps_dirty_and_clock_and_does_not_drain() {
        let _checkpoint=checkpoint_test_guard();
        let (path,engine)=checkpoint_fixture("busy");
        super::reset_fold_clock();
        checkpoint_patch(&engine,456);
        let guard=super::persist_lock().lock().unwrap_or_else(|e|e.into_inner());
        let mut dirty=5;
        let mut last=std::time::Instant::now()-std::time::Duration::from_secs(31);
        let layout=findx2_core::V6Layout::for_index(&path);
        super::persist_periodic_checkpoint(&engine,&path,&mut dirty,&mut last,std::time::Duration::from_secs(30),super::FoldPolicy::default()).unwrap();
        // Heartbeat needs no persist lock: it appends the WAL and retains
        // dirty. Only the fold defers while the writer is busy.
        assert_eq!(dirty,5);
        assert!(engine.has_pending_persistence());
        let frames=findx2_core::wal_read_from(&layout.dir,1).unwrap();
        match frames {
            findx2_core::WalRead::Frames { frames, .. } => assert_eq!(frames.len(),1,"heartbeat proceeds under writer lock"),
        }
        drop(guard);
        assert!(super::persist_index(&engine,&path).unwrap());
        assert_eq!(restored_size(&path),456);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn checkpoint_heartbeat_appends_without_folding() {
        // The 5s heartbeat fsyncs the journal; the 1 GB fold stays parked
        // until size/time/journal bounds trip. Disk generations must not
        // move on heartbeat ticks.
        let (path,engine)=checkpoint_fixture("heartbeat-only");
        super::stamp_fold_clock();
        checkpoint_patch(&engine,456);
        let mut dirty=30;
        let mut last=std::time::Instant::now()-std::time::Duration::from_secs(3600);
        let layout=findx2_core::V6Layout::for_index(&path);
        super::persist_periodic_checkpoint(&engine,&path,&mut dirty,&mut last,std::time::Duration::from_secs(30),super::FoldPolicy::default()).unwrap();
        assert_eq!(dirty,30,"heartbeat retains dirty; only a fold clears it");
        assert_eq!(restored_size(&path),10,"heartbeat must not publish");
        let frames=findx2_core::wal_read_from(&layout.dir,1).unwrap();
        match frames {
            findx2_core::WalRead::Frames { frames, truncated_tail } => {
                assert!(!truncated_tail);
                assert_eq!(frames.len(),1);
                assert_eq!(frames[0].seq,1);
            }
        }
        // Second tick with no new mutations: no second frame.
        last-=std::time::Duration::from_secs(3600);
        super::persist_periodic_checkpoint(&engine,&path,&mut dirty,&mut last,std::time::Duration::from_secs(30),super::FoldPolicy::default()).unwrap();
        let frames=findx2_core::wal_read_from(&layout.dir,1).unwrap();
        match frames {
            findx2_core::WalRead::Frames { frames, .. } => assert_eq!(frames.len(),1,"quiet tick appends nothing"),
        }
        assert!(engine.has_pending_persistence());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn fold_due_predicate_matrix() {
        let (path,engine)=checkpoint_fixture("fold-predicate");
        // Nothing pending: never due, even with an ancient clock.
        super::reset_fold_clock();
        let mut dirty=0;
        assert!(!super::fold_due(&engine,&path,dirty,super::FoldPolicy::default()));
        // Journal-RAM bound trips immediately (bounds ~100 MB of journal).
        dirty=1usize<<20;
        assert!(super::fold_due(&engine,&path,dirty,super::FoldPolicy::default()));
        // Staleness arm: ancient clock + pending work => due.
        dirty=1;
        assert!(super::fold_due(&engine,&path,dirty,super::FoldPolicy::default()));
        // Fresh clock + small WAL + small dirty => park the fold.
        super::stamp_fold_clock();
        assert!(!super::fold_due(&engine,&path,dirty,super::FoldPolicy::default()));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn checkpoint_unwind_requeues_and_does_not_permanently_poison_writer() {
        let _checkpoint=checkpoint_test_guard();
        let (path,engine)=checkpoint_fixture("unwind");
        checkpoint_patch(&engine,456);
        let unwind=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||{
            let _=super::persist_index_with(&engine,&path,|_,_| panic!("owned fixture writer panic"));
        }));
        assert!(unwind.is_err());
        assert!(engine.has_pending_persistence());
        assert!(super::persist_index(&engine,&path).unwrap());
        assert_eq!(restored_size(&path),456);
        assert!(!engine.has_pending_persistence());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn sole_volume_rebuild_replaces_instead_of_appending() {
        let mut old = tiny_store(b'C', 7, 100, "old.txt");
        old.excluded_dirs = vec![r"C:\Users".into()];
        let fresh = tiny_store(b'C', 7, 50_000, "new.txt");
        let old_n = old.entry_count();
        let fresh_n = fresh.entry_count();
        let merged = merge_rebuilt_volume(old, fresh, 'C').unwrap();
        assert_eq!(merged.entry_count(), fresh_n);
        assert_ne!(merged.entry_count(), old_n + fresh_n);
        assert_eq!(merged.volumes.len(), 1);
        assert_eq!(merged.volumes[0].last_usn, 50_000);
        assert_eq!(merged.excluded_dirs, vec![r"C:\Users".to_string()]);
        // 排除目录下的条目进 policy_excluded（搜索隐藏但占用计入），
        // 不能进 deleted —— 那会让占用统计漏掉整片目录。
        assert!(
            !merged.policy_excluded.is_empty(),
            "排除目录下的新扫描条目应进 policy_excluded"
        );
        assert!(
            merged.deleted.is_empty(),
            "仅策略排除不得产生真删除墓碑"
        );
    }

    #[test]
    fn resume_usn_keeps_scan_cursor_when_frozen_was_overwritten() {
        let fresh = 85_472_796_576u64;
        let first = 84_474_593_280i64;
        let frozen = 80_312_296_848u64;
        assert_eq!(resume_usn_after_rebuild(frozen, 9, fresh, 9, first), fresh);
        assert_eq!(resume_usn_after_rebuild(fresh, 9, fresh, 9, first), fresh);
        assert_eq!(
            resume_usn_after_rebuild(first as u64, 9, fresh, 9, first),
            first as u64
        );
        assert_eq!(resume_usn_after_rebuild(fresh, 1, fresh, 9, first), fresh);
    }

    #[test]
    fn full_snapshot_space_guard_requires_three_gibibytes() {
        assert!(super::full_snapshot_space_ok(None));
        assert!(super::full_snapshot_space_ok(Some(3 * 1024 * 1024 * 1024)));
        assert!(!super::full_snapshot_space_ok(Some(
            3 * 1024 * 1024 * 1024 - 1
        )));
        assert!(!super::full_snapshot_space_ok(Some(2_100_000_000)));
    }
}

#[cfg(test)]mod index_owner_tests{
 use super::*;
 #[test]fn actual_os_owner_handle_excludes_same_index_until_dropped(){
  let d=std::env::temp_dir().join(format!("findx-owner-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));std::fs::create_dir(&d).unwrap();let p=d.join("index.bin");let a=acquire_index_owner(&p).unwrap();assert!(acquire_index_owner(&p).is_err());drop(a);assert!(acquire_index_owner(&p).is_ok());std::fs::remove_dir_all(d).unwrap();
 }
}

#[cfg(test)]
mod initial_build_tests {
    use super::initial_build_volumes;

    #[test]
    fn explicit_scope_is_respected() {
        assert_eq!(initial_build_volumes("D:"), vec!["D:".to_string()]);
        assert_eq!(
            initial_build_volumes("D:, E:"),
            vec!["D:".to_string(), "E:".to_string()]
        );
    }

    #[test]
    fn default_c_scope_expands_to_local_drives() {
        let vols = initial_build_volumes("C:");
        assert!(!vols.is_empty());
        assert!(vols.iter().any(|v| v.eq_ignore_ascii_case("C:")));
    }

    #[test]
    fn empty_scope_expands_to_local_drives() {
        assert!(!initial_build_volumes(" ").is_empty());
    }

    fn raw(
        id: u64,
        parent: u64,
        name: &str,
        is_dir: bool,
        size: u64,
    ) -> findx2_core::RawEntry {
        findx2_core::RawEntry {
            file_id: id,
            file_id_128: None,
            parent_id: parent,
            name: name.into(),
            size,
             allocated: 0,
            mtime: 1,
            ctime: 1,
            attrs: if is_dir { 0x10 } else { 0 },
            is_dir,
        }
    }

    #[test]
    fn absurd_size_detection_flags_corrupt_extent_entries() {
        let store = findx2_core::IndexBuilder::new(b'F', 1, 7, 0)
            .build_from_raw(
                vec![
                    raw(10, 2, "ok.js", false, 4096),
                    raw(11, 2, "bad.js", false, (1u64 << 51) + 123),
                ],
                vec![raw(1, 0, "", true, 0), raw(2, 1, "dir", true, 0)],
                true,
            )
            .unwrap();
        let engine = findx2_core::SearchEngine::new(store);
        let (size, path) = super::index_absurd_size(&engine).expect("must flag 2 PiB entry");
        assert!(size > (1u64 << 50));
        assert!(path.contains("bad.js"), "{path}");
    }

    #[test]
    fn sane_sizes_are_not_flagged() {
        let store = findx2_core::IndexBuilder::new(b'F', 1, 7, 0)
            .build_from_raw(
                vec![raw(10, 2, "ok.js", false, 4096)],
                vec![raw(1, 0, "", true, 0), raw(2, 1, "dir", true, 0)],
                true,
            )
            .unwrap();
        let engine = findx2_core::SearchEngine::new(store);
        assert!(super::index_absurd_size(&engine).is_none());
    }
}
