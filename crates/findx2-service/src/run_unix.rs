use std::sync::atomic::{AtomicBool, Ordering};
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
extern "C" fn request_stop(_: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}
fn install_stop_handler() -> anyhow::Result<()> {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = request_stop as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        if libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut()) != 0
            || libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut()) != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}
// Unix 前台：加载索引、Unix socket、平台增量监听、周期性落盘。

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use findx2_core::{save_index_bin, ChangeEvent, SearchEngine, WatchCursor};
use tracing::{error, info, warn};

use crate::ipc_dispatch::EngineSlot;
use crate::load_state;
use crate::watch_health::set_watch_error_id;

pub(crate) fn run_foreground(
    index: PathBuf,
    volume: String,
    pipe_name: String,
    save_interval_secs: u64,
    extra_excluded: Vec<String>,
    full_stat: bool,
    no_backfill: bool,
    max_scan_threads: usize,
) -> anyhow::Result<()> {
    let socket = findx2_ipc::unix_socket_path(&pipe_name);
    info!(
        "Unix 服务：index={} socket={}",
        index.display(),
        socket.display()
    );

    let slot: EngineSlot = Arc::new(RwLock::new(None));
    let slot_ipc = slot.clone();
    let sock2 = socket.clone();
    std::thread::Builder::new()
        .name("findx2-unix-ipc".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio");
            if let Err(e) = rt.block_on(crate::unix_server::unix_accept_loop(sock2, slot_ipc)) {
                error!("Unix socket 退出: {e:#}");
            }
        })?;

    let mut store = if index.exists() {
        // 与 Windows 侧一致：阶段推进写进 load_state，Unix socket 的 Status 才不静默。
        let r = findx2_core::load_index_bin_with_progress(&index, &|p| {
            load_state::note_phase(p);
        });
        match r {
            Ok(s) => {
                load_state::note_entry_count(s.entry_count() as u64);
                load_state::note_finished();
                s
            }
            Err(e) => {
                load_state::note_finished();
                return Err(e.into());
            }
        }
    } else {
        info!("index.bin 不存在，开始全量建库…");
        build_unix_index(
            &index,
            &volume,
            &extra_excluded,
            full_stat,
            max_scan_threads,
        )?
    };
    if !extra_excluded.is_empty() {
        store.excluded_dirs = extra_excluded.clone();
        store.mark_excluded_entries(&extra_excluded);
    }

    // 墓碑自动压缩（与 Windows 侧一致）：体检命中就在启动窗口内无感回收。
    // tri 边车被置空后由下方「trigram.is_none() → 后台补建」路径接管。
    if let crate::startup_compact::AutoCompactOutcome::Compacted { saved_ok, .. } =
        crate::startup_compact::auto_compact_if_needed(&mut store, &index)?
    {
        if !saved_ok {
            set_watch_error_id(
                "compact",
                Some("索引已自动压缩，但落盘失败（请检查磁盘空间）；下次启动将重试".into()),
            );
        }
    }

    let engine = Arc::new(SearchEngine::new(store));
    {
        let mut g = slot.write().map_err(|e| anyhow::anyhow!("{e}"))?;
        *g = Some(engine.clone());
    }
    // 内容索引：存在则挂载 + 增量跟随；不存在则 `content:` 自动走慢路径。
    crate::content_index::init(&index, engine.clone());
    #[cfg(target_os = "macos")]
    if let Some(note) = findx2_macos::take_scan_note() {
        set_watch_error_id("macos", Some(note));
    }
    if engine.index_store().trigram.is_none() {
        let eng = engine.clone();
        let idx = index.clone();
        let _ = std::thread::Builder::new()
            .name("findx2-trigram-rebuild".into())
            .spawn(move || {
                if let Err(e) = eng.rebuild_trigram_sidecar(&idx) {
                    warn!("trigram：启动补建失败: {e}");
                } else {
                    info!("trigram：启动补建完成");
                }
            });
    }
    if no_backfill {
        info!("已通过 --no-backfill 关闭后台元数据回填");
        engine.set_backfill_error(Some(
            "元数据回填已关闭（设置或 --no-backfill）；时间与大小筛选可能不准".into(),
        ));
    } else {
        crate::backfill::spawn_backfill(engine.clone(), index.clone(), std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
    }

    let volume = normalize_unix_volume(&volume);
    let roots: Vec<String> = {
        let g = engine.index_store();
        let from_index: Vec<String> = g
            .volumes
            .iter()
            .map(|v| watch_root_for_volume(&v.root_prefix, &volume))
            .collect();
        if from_index.is_empty() {
            vec![watch_root_for_volume("", &volume)]
        } else {
            from_index
        }
    };
    info!("Unix 监听根路径：{:?}", roots);

    let (tx, rx) = mpsc::channel::<ChangeEvent>();
    let watch_roots = roots.clone();
    let watch_cursor = {
        let g = engine.index_store();
        g.volumes
            .first()
            .map(|v| WatchCursor {
                watch_gen: v.usn_journal_id,
                watch_cursor: v.last_usn,
            })
            .unwrap_or_default()
    };
    std::thread::Builder::new()
        .name("findx2-unix-watch".into())
        .spawn(move || {
            if let Err(e) = platform_watch(&watch_roots, watch_cursor, tx) {
                warn!("增量监听结束: {e}");
                set_watch_error_id("unix", Some(e.to_string()));
            }
        })?;

    install_stop_handler()?;
    let save_every = Duration::from_secs(save_interval_secs.max(5));
    let mut last_save = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(first) => {
                // 尽量排空通道，一批一把写锁，避免突发 Create 时每条事件各抢一次锁。
                let mut batch = vec![first];
                while let Ok(ev) = rx.try_recv() {
                    batch.push(ev);
                    if batch.len() >= 512 {
                        break;
                    }
                }
                {
                    let mut g = engine.index_store_mut();
                    for ev in &batch {
                        if let Err(e) = g.apply_change_event(ev) {
                            warn!("应用增量失败: {e}");
                        }
                    }
                }
                // 直接改 store 绕过 engine 写入方法：推进 revision，使分页缓存失效。
                // 漏 bump 时 GUI 反复搜同一词会一直命中旧页缓存，表现为「新建文件搜不到」。
                engine.note_external_mutation();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                #[cfg(target_os = "linux")]
                if let Some(note) = findx2_linux::take_watch_note() {
                    set_watch_error_id("linux", Some(note));
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                error!("监听通道断开，尝试重建卷…");
                set_watch_error_id("unix", Some("增量监听中断，正在重建".into()));
                match rebuild_unix(&engine, &index, &roots, full_stat, max_scan_threads) {
                    Ok(()) => set_watch_error_id("unix", None),
                    Err(e) => {
                        set_watch_error_id("unix", Some(e.to_string()));
                        std::thread::sleep(Duration::from_secs(5));
                    }
                }
            }
        }
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            let mut store = engine.index_store_mut();
            while let Ok(event) = rx.try_recv() {
                store.apply_change_event(&event)?;
            }
            drop(store);
            persist(&engine, &index)?;
            info!("Unix service stopped after final index save");
            return Ok(());
        }
        if last_save.elapsed() >= save_every {
            persist(&engine, &index)?;
            if engine.index_store().tri_pending_overflow() {
                let eng = engine.clone();
                let idx = index.clone();
                let _ = std::thread::Builder::new()
                    .name("findx2-trigram-rebuild".into())
                    .spawn(move || {
                        if let Err(e) = eng.rebuild_trigram_sidecar(&idx) {
                            warn!("trigram：增量重建失败: {e}");
                        }
                    });
            }
            last_save = Instant::now();
        }
    }
}

fn persist(engine: &SearchEngine, path: &PathBuf) -> anyhow::Result<()> {
    let store = engine.index_store();
    save_index_bin(path, &store)?;
    Ok(())
}

/// clap 在 Unix 上仍默认 `--volume C:`；把它当成「未指定」，走平台默认扫描根。
pub(crate) fn normalize_unix_volume(volume: &str) -> String {
    let v = volume.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("C:") || v.eq_ignore_ascii_case(r"C:\") {
        String::new()
    } else {
        v.to_string()
    }
}

fn default_unix_watch_root() -> String {
    #[cfg(target_os = "macos")]
    {
        findx2_macos::default_scan_root()
    }
    #[cfg(target_os = "linux")]
    {
        findx2_linux::default_scan_root()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        "/".into()
    }
}

/// Data 卷在索引里的 `root_prefix` 是 `/`（给用户看的路径），监听必须落到真实扫描根，
/// 绝不能把 Windows 默认盘符 `C:` 交给 FSEvents。
fn watch_root_for_volume(root_prefix: &str, volume: &str) -> String {
    let prefix = root_prefix.trim();
    if prefix.len() > 1 {
        return prefix.to_string();
    }
    let vol = normalize_unix_volume(volume);
    if !vol.is_empty() {
        return vol;
    }
    default_unix_watch_root()
}

fn build_unix_index(
    output: &PathBuf,
    volume: &str,
    extra_excluded: &[String],
    full_stat: bool,
    max_scan_threads: usize,
) -> anyhow::Result<findx2_core::IndexStore> {
    let roots = if normalize_unix_volume(volume).is_empty() {
        Vec::new()
    } else {
        volume
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let policy = findx2_core::policy_io::load_or_migrate(output, extra_excluded);
    #[cfg(target_os = "macos")]
    {
        return findx2_macos::build_full_disk_index(
            output,
            roots,
            policy,
            full_stat,
            max_scan_threads,
        )
        .map_err(|e| anyhow::anyhow!("{e}"));
    }
    #[cfg(target_os = "linux")]
    {
        return findx2_linux::build_full_disk_index(
            output,
            roots,
            policy,
            full_stat,
            max_scan_threads,
        )
        .map_err(|e| anyhow::anyhow!("{e}"));
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (output, roots, policy, full_stat, max_scan_threads);
        anyhow::bail!("当前 Unix 平台未实现建库");
    }
}

fn platform_watch(
    roots: &[String],
    cursor: WatchCursor,
    tx: mpsc::Sender<ChangeEvent>,
) -> findx2_core::Result<WatchCursor> {
    #[cfg(target_os = "macos")]
    {
        let root = roots
            .first()
            .cloned()
            .unwrap_or_else(default_unix_watch_root);
        return findx2_macos::watch_loop(&root, cursor, tx);
    }
    #[cfg(target_os = "linux")]
    {
        return findx2_linux::watch_loop(roots, cursor, tx);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (roots, cursor, tx);
        Err(findx2_core::Error::Platform("无 Unix 监听后端".into()))
    }
}

fn rebuild_unix(
    engine: &Arc<SearchEngine>,
    index: &PathBuf,
    roots: &[String],
    full_stat: bool,
    max_scan_threads: usize,
) -> anyhow::Result<()> {
    info!("Unix 卷重建：{:?}", roots);
    let fresh = build_unix_index(index, &roots.join(","), &[], full_stat, max_scan_threads)?;
    {
        let mut g = engine.index_store_mut();
        *g = fresh;
    }
    persist(engine, index)?;
    #[cfg(target_os = "macos")]
    if let Some(note) = findx2_macos::take_scan_note() {
        set_watch_error_id("macos", Some(note));
    }
    Ok(())
}
