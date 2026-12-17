//! 目录监听：为当前打开的本机目录挂非递归 watcher（`notify` / Windows
//! `ReadDirectoryChangesW`），事件经 150 ms 去抖后交给 UI 刷新当前目录。
//! 网络盘（UNC）不挂监听：SMB 上的目录变更通知可能长期挂起，交给用户 F5。
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

pub const DEBOUNCE: Duration = Duration::from_millis(150);
/// UI 侧轮询（读去抖通道）间隔：总跟随延迟 ≈ DEBOUNCE + POLL。
pub const POLL: Duration = Duration::from_millis(80);

/// 纯去抖逻辑：同一目录在窗口内的事件合并成一次通知；窗口从最后一次事件重新起算。
/// 拆出来单独单测，不依赖真实文件系统事件。
pub struct Debouncer {
    window: Duration,
    pending: HashMap<PathBuf, Instant>,
}

impl Debouncer {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            pending: HashMap::new(),
        }
    }

    /// 记录一次事件（同一目录只刷新截止时间）。
    pub fn push(&mut self, dir: PathBuf, now: Instant) {
        self.pending.insert(dir, now + self.window);
    }

    /// 取出已过窗口的目录。
    pub fn drain_ready(&mut self, now: Instant) -> Vec<PathBuf> {
        let ready: Vec<PathBuf> = self
            .pending
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(dir, _)| dir.clone())
            .collect();
        for dir in &ready {
            self.pending.remove(dir);
        }
        ready
    }

    /// 最近一个待发目录的截止时间。
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().min().copied()
    }
}

/// 该路径是否值得挂监听：UNC / `\\?\UNC\` 不挂（SMB 通知不可靠）；其余按本地路径处理。
pub fn watchable(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let s = s.as_ref();
    if s.starts_with(r"\\?\UNC\") || s.starts_with(r"//?/UNC/") {
        return false;
    }
    // 远程位置 URL（sftp:// / ftp:// / ftps://）与虚拟文件夹不是本地文件系统路径。
    if crate::remote::is_remote_path(s) || crate::remote::is_virtual_path(s) {
        return false;
    }
    // 纯 UNC（\\server\share）不是本地盘；\\?\ 前缀的本地 verbatim 路径允许。
    !(s.starts_with(r"\\") && !s.starts_with(r"\\?\"))
}

/// 把原始事件通道包一层去抖转发线程：满窗后把目录发给 out。
fn spawn_debouncer(rx: Receiver<PathBuf>) -> Receiver<PathBuf> {
    let (out_tx, out_rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("findx-dirwatch".into())
        .spawn(move || {
            let mut deb = Debouncer::new(DEBOUNCE);
            let flush = |deb: &mut Debouncer, out_tx: &Sender<PathBuf>, now: Instant| -> bool {
                for dir in deb.drain_ready(now) {
                    if out_tx.send(dir).is_err() {
                        return false;
                    }
                }
                true
            };
            loop {
                let first = match rx.recv() {
                    Ok(dir) => dir,
                    Err(_) => return,
                };
                deb.push(first, Instant::now());
                loop {
                    let Some(deadline) = deb.next_deadline() else {
                        break;
                    };
                    let now = Instant::now();
                    if deadline <= now {
                        if !flush(&mut deb, &out_tx, now) {
                            return;
                        }
                        continue;
                    }
                    match rx.recv_timeout(deadline.saturating_duration_since(now)) {
                        Ok(dir) => deb.push(dir, Instant::now()),
                        Err(RecvTimeoutError::Timeout) => {
                            if !flush(&mut deb, &out_tx, Instant::now()) {
                                return;
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => {
                            let _ = flush(&mut deb, &out_tx, Instant::now() + DEBOUNCE * 8);
                            return;
                        }
                    }
                }
            }
        });
    out_rx
}

/// 每个打开目录一个 watcher；`sync` 把监听集合对齐到当前需要监听的目录。
pub struct WatchHub {
    raw_tx: Sender<PathBuf>,
    events: Option<Receiver<PathBuf>>,
    watched: HashMap<String, (PathBuf, RecommendedWatcher)>,
}

impl Default for WatchHub {
    fn default() -> Self {
        Self::new()
    }
}

impl WatchHub {
    pub fn new() -> Self {
        let (raw_tx, raw_rx) = mpsc::channel();
        let events = spawn_debouncer(raw_rx);
        Self {
            raw_tx,
            events: Some(events),
            watched: HashMap::new(),
        }
    }

    /// 去抖后的目录通知接收端；只能被取走一次（取走后交给 UI 任务长期持有）。
    pub fn take_events(&mut self) -> Option<Receiver<PathBuf>> {
        self.events.take()
    }

    /// 当前正在监听的目录数（测试/诊断用）。
    pub fn watched_len(&self) -> usize {
        self.watched.len()
    }

    /// 把监听集合同步为 `targets`：移除不再需要的，为新增目录挂非递归 watcher。
    /// 不可监听或挂载失败的目录静默跳过（不阻塞、不报错）。
    pub fn sync(&mut self, targets: &[PathBuf]) {
        let mut wanted: HashMap<String, PathBuf> = HashMap::new();
        for dir in targets {
            if watchable(dir) {
                wanted.entry(path_key(dir)).or_insert_with(|| dir.clone());
            }
        }
        self.watched.retain(|k, _| wanted.contains_key(k));
        for (k, dir) in wanted {
            if self.watched.contains_key(&k) {
                continue;
            }
            let tx = self.raw_tx.clone();
            let changed = dir.clone();
            let handler = move |res: notify::Result<notify::Event>| {
                let Ok(event) = res else { return };
                // 读访问事件不代表目录内容变化（notify 默认也不发，防御性过滤）。
                if matches!(event.kind, notify::EventKind::Access(_)) {
                    return;
                }
                let _ = tx.send(changed.clone());
            };
            let Ok(mut watcher) = notify::recommended_watcher(handler) else {
                continue;
            };
            if watcher.watch(&dir, RecursiveMode::NonRecursive).is_ok() {
                self.watched.insert(k, (dir, watcher));
            }
        }
    }
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debouncer_coalesces_within_window_and_rearms_on_new_event() {
        let mut deb = Debouncer::new(Duration::from_millis(150));
        let t0 = Instant::now();
        let a = PathBuf::from(r"C:\A");
        let b = PathBuf::from(r"C:\B");
        deb.push(a.clone(), t0);
        deb.push(a.clone(), t0 + Duration::from_millis(100));
        deb.push(b.clone(), t0);
        // A 的事件把截止时间推到了 t0+250ms；到 160ms 只有 B 到期。
        assert_eq!(deb.drain_ready(t0 + Duration::from_millis(160)), vec![b]);
        assert!(deb.drain_ready(t0 + Duration::from_millis(200)).is_empty());
        assert_eq!(deb.drain_ready(t0 + Duration::from_millis(250)), vec![a]);
        assert!(deb.next_deadline().is_none());
    }

    #[test]
    fn debouncer_keeps_multiple_dirs_and_reports_earliest_deadline() {
        let mut deb = Debouncer::new(Duration::from_millis(150));
        let t0 = Instant::now();
        deb.push(PathBuf::from(r"C:\slow"), t0 + Duration::from_millis(50));
        deb.push(PathBuf::from(r"C:\fast"), t0);
        assert_eq!(deb.next_deadline(), Some(t0 + Duration::from_millis(150)));
        let mut ready = deb.drain_ready(t0 + Duration::from_millis(160));
        ready.sort();
        assert_eq!(ready, vec![PathBuf::from(r"C:\fast")]);
        assert_eq!(deb.next_deadline(), Some(t0 + Duration::from_millis(200)));
    }

    #[test]
    fn watchable_rejects_only_unc_paths() {
        assert!(watchable(Path::new(r"C:\Users\public")));
        assert!(watchable(Path::new(r"\\?\C:\Users\public")));
        assert!(!watchable(Path::new(r"\\server\share\dir")));
        assert!(!watchable(Path::new(r"\\?\UNC\server\share\dir")));
        assert!(!watchable(Path::new("ftp://host/dir")));
        assert!(!watchable(Path::new("sftp://user@host/dir")));
        assert!(!watchable(Path::new("findx-virtual:recent")));
    }

    #[test]
    fn hub_sync_watches_existing_dirs_and_drops_removed_ones() {
        let dir = std::env::temp_dir().join(format!(
            "findx-watch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut hub = WatchHub::new();
        hub.sync(&[dir.clone()]);
        assert_eq!(hub.watched_len(), 1);
        // 幂等：重复 sync 不重复挂。
        hub.sync(&[dir.clone()]);
        assert_eq!(hub.watched_len(), 1);
        hub.sync(&[]);
        assert_eq!(hub.watched_len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "manual: 真实文件系统事件往返（ReadDirectoryChangesW/inotify）"]
    fn manual_real_watch_delivers_debounced_event() {
        let dir = std::env::temp_dir().join(format!(
            "findx-watch-real-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut hub = WatchHub::new();
        let rx = hub.take_events().unwrap();
        hub.sync(&[dir.clone()]);
        std::thread::sleep(Duration::from_millis(120));
        let t0 = Instant::now();
        // 一次突发写 20 个文件：去抖后应合并成 1 条通知。
        for i in 0..20 {
            std::fs::write(dir.join(format!("f{i}.txt")), b"x").unwrap();
        }
        let got = rx.recv_timeout(Duration::from_secs(3)).expect("应收到目录变更");
        let elapsed = t0.elapsed();
        assert_eq!(path_key(&got), path_key(&dir));
        assert!(elapsed >= DEBOUNCE, "去抖不应提前放行: {elapsed:?}");
        // 窗口结束后不应再有第二条（事件已合并）。
        assert!(rx.recv_timeout(Duration::from_millis(400)).is_err());
        println!("watch latency {:?} (debounce {:?})", elapsed, DEBOUNCE);
        hub.sync(&[]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}