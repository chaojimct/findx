//! PDF worker 进程池：把 pdfium 隔离在独立单线程子进程里。
//!
//! 背景：pdfium 原生库在宿主多线程进程内并发使用会挂起整个进程
//!（串行 init 也救不回来）。AnyTXT 同构（ATDHelper* 独立进程）。
//! 池子里 N 个常驻 `pdf-worker`，单个文件崩/挂只 kill 重启该 worker，
//! 主构建最多丢一个文件（记失败），绝不冻屏。
//!
//! `PdfPool::global()` 进程级单例（构建/增量共用）；worker 缺失
//! （没编/没随包）则返回 None，调用方走纯 Rust 兜底。

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::{Error, Result};

/// 默认 worker 并发数：跟随构建抽取线程数（下限 4、上限 8），
/// 可用 `FINDX_PDF_WORKERS` 覆盖。每 worker 常驻 pdfium 约几十 MB，16 个在
/// 32GB 机器上虽然放得下，但会抬高常驻内存并放大构建峰值；上限维持 8，
/// 只把每个 job 新建/回收 OS 线程的开销去掉。
const MIN_POOL_SIZE: usize = 4;
const MAX_POOL_SIZE: usize = 8;
fn resolve_pool_size(env_value: Option<&str>, extract_threads: usize) -> usize {
    if let Some(v) = env_value.and_then(|s| s.trim().parse::<usize>().ok()) {
        return v.clamp(1, 64);
    }
    extract_threads.clamp(MIN_POOL_SIZE, MAX_POOL_SIZE)
}
fn default_pool_size() -> usize {
    let env = std::env::var("FINDX_PDF_WORKERS").ok();
    resolve_pool_size(env.as_deref(), crate::BuildConfig::auto().extract_threads)
}
/// 单文件超时：扫描版/巨型 PDF 也应在 1 分钟内有结果；超时 kill + 重启 worker。
const JOB_TIMEOUT: Duration = Duration::from_secs(60);
/// OCR 模式：逐页识别，整本扫描件可能要十几分钟。
const OCR_JOB_TIMEOUT: Duration = Duration::from_secs(900);

fn job_timeout() -> Duration {
    if crate::ocr::enabled() {
        OCR_JOB_TIMEOUT
    } else {
        JOB_TIMEOUT
    }
}
/// worker 连续异常退出超过此数则认为环境不可用，池子整体降级。
///
/// pdfium 在畸形 PDF 上崩溃是常态，3 太紧：连续 3 个坏文件就让整机剩下的
/// PDF 全部掉到会 panic 的纯 Rust 解析器。放宽到 6，并且降级有冷却期。
const MAX_CONSECUTIVE_CRASHES: u32 = 6;
/// 降级冷却：这段时间之后池自动复活。永久降级等于放弃 pdfium。
const DISABLED_COOLDOWN: Duration = Duration::from_secs(60);

const FAIL_MARK: u64 = u64::MAX;

struct Worker {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Result<Option<String>>>,
    reader: Option<JoinHandle<()>>,
    /// Pool generation at spawn time; reset() invalidates stale workers so a
    /// worker started before OCR was enabled cannot be reused afterwards.
    generation: u64,
    /// C3 沙箱：Job Object（内存上限 2 GiB / 禁子进程 / 关闭即杀）。Drop 顺序在 child 之后。
    _job: Option<crate::sandbox::JobHandle>,
}

pub struct PdfPool {
    exe: PathBuf,
    pool_size: usize,
    inner: Mutex<PoolState>,
}

struct PoolState {
    workers: Vec<Worker>,
    spawned: usize,
    consecutive_crashes: u32,
    disabled: bool,
    /// 进入降级的时间；冷却期过后自动复活（见 DISABLED_COOLDOWN）。
    disabled_since: Option<std::time::Instant>,
    generation: u64,
}

static GLOBAL: std::sync::OnceLock<Option<PdfPool>> = std::sync::OnceLock::new();

/// 进程级单例；worker exe 缺失则返回 None（调用方走纯 Rust 兜底）。
pub fn global() -> Option<&'static PdfPool> {
    GLOBAL.get_or_init(PdfPool::new).as_ref()
}

pub(crate) fn worker_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    #[cfg(windows)]
    const WORKER: &str = "pdf-worker.exe";
    #[cfg(not(windows))]
    const WORKER: &str = "pdf-worker";
    // exe 同目录（service/GUI/CLI 正式布局），或向上查找（cargo test 的 deps/ 与 build-script 包装目录）。
    let mut cur = Some(dir);
    for _ in 0..6 {
        let d = cur?;
        let cand = d.join(WORKER);
        if cand.is_file() {
            return Some(cand);
        }
        cur = d.parent();
    }
    None
}

impl PdfPool {
    fn new() -> Option<Self> {
        let exe = worker_exe()?;
        Some(Self {
            exe,
            pool_size: default_pool_size(),
            inner: Mutex::new(PoolState {
                workers: Vec::new(),
                spawned: 0,
                consecutive_crashes: 0,
                disabled: false,
                disabled_since: None,
                generation: 0,
            }),
        })
    }

    fn spawn_locked(&self, st: &mut PoolState) -> Result<()> {
        let mut cmd = Command::new(&self.exe);
        // OCR 选择在 worker 启动时捕获；设置变更后由 reset() 重启池。
        cmd.env(
            "FINDX_OCR_ENABLED",
            if crate::ocr::enabled() { "1" } else { "0" },
        );
        if let Some(dir) = crate::ocr::model_dir() {
            cmd.env("FINDX_OCR_DIR", dir);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::Extract("pdf-worker".into(), format!("启动失败: {e}")))?;
        // C3：worker 套 Job Object（2 GiB 内存硬上限、禁子进程、主进程句柄关闭即杀）。
        let job = crate::sandbox::attach_job(&child, 2048);
        let stdin = child.stdin.take().ok_or_else(|| {
            Error::Extract("pdf-worker".into(), "stdin 接管失败".into())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            Error::Extract("pdf-worker".into(), "stdout 接管失败".into())
        })?;
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::Builder::new()
            .name("findx-pdf-reader".into())
            .spawn(move || {
                let mut out = BufReader::new(stdout);
                loop {
                    let frame = read_frame(&mut out);
                    let terminal = frame.is_err();
                    if tx.send(frame).is_err() || terminal {
                        break;
                    }
                }
            })
            .map_err(|e| Error::Extract("pdf-worker".into(), format!("读线程创建失败: {e}")))?;
        st.workers.push(Worker {
            child,
            stdin,
            rx,
            reader: Some(reader),
            generation: st.generation,
            _job: job,
        });
        st.spawned += 1;
        Ok(())
    }

    /// 抽取单个 PDF 全文，保留「worker 正常返回但无文本/解析失败」与
    /// 「worker 基础设施错误（崩溃/超时/池降级）」的区分：前者不应再
    /// 触发慢速纯 Rust 兜底（大体积扫描版 PDF 会把单个构建分片拖死数分钟）。
    pub fn extract_opt(&self, path: &Path) -> Result<Option<String>> {
        let mut worker = self.checkout()?;
        let job = path.as_os_str().as_encoded_bytes().to_vec();
        let r = run_job(&mut worker, &job);
        self.checkin(worker, r.is_ok());
        r
    }

    /// 抽取单个 PDF 全文。worker 崩/超时 → kill + 补 worker，本文件记失败。
    pub fn extract(&self, path: &Path) -> Result<String> {
        self.extract_opt(path)?.ok_or_else(|| {
            Error::Extract(path.display().to_string(), "pdf 无文本层或解析失败".into())
        })
    }

    /// 用**调用方已经打开的句柄**抽取：worker 不再按路径二次打开。
    ///
    /// 为什么值这个复杂度：冷盘上按路径打开要逐级解析目录项（实测 30 ms/篇，
    /// 是预热阶段 read 的 3.7 倍），而构建侧为了顺序预热本来就要打开一次。
    /// 一次 open 复用给 worker，等于把每篇 PDF 的握手成本砍掉一半。
    /// 句柄以只读方式复制进 worker（`DuplicateHandle`），worker 只读它不持有路径。
    pub fn extract_opt_handle(&self, path: &Path, file: std::fs::File) -> Result<Option<String>> {
        let mut worker = self.checkout()?;
        let handle = match crate::sandbox::duplicate_file_to_child(&worker.child, &file) {
            Ok(h) => h,
            Err(e) => {
                self.checkin(worker, true);
                return Err(Error::Extract(
                    path.display().to_string(),
                    format!("句柄传入 pdf worker 失败: {e}"),
                ));
            }
        };
        let job = format!("\x01{handle:016x}").into_bytes();
        let r = run_job(&mut worker, &job);
        self.checkin(worker, r.is_ok());
        r
    }

    fn checkout(&self) -> Result<Worker> {
        let mut st = self.inner.lock().expect("pdf pool 锁中毒");
        if st.disabled {
            // 降级有冷却期：pdfium 在个别畸形 PDF 上崩溃属于常态，永久降级
            // 等于让整机剩下的 PDF 全部掉到会 panic 的纯 Rust 解析器。
            let expired = st
                .disabled_since
                .map(|t| t.elapsed() >= DISABLED_COOLDOWN)
                .unwrap_or(true);
            if expired {
                st.disabled = false;
                st.disabled_since = None;
                st.consecutive_crashes = 0;
            } else {
                return Err(Error::Extract("pdf-worker".into(), "池已降级（冷却中）".into()));
            }
        }
        if let Some(w) = take_alive(&mut st) {
            return Ok(w);
        }
        if st.spawned < self.pool_size {
            self.spawn_locked(&mut st)?;
            return take_alive(&mut st)
                .ok_or_else(|| Error::Extract("pdf-worker".into(), "无可用 worker".into()));
        }
        // 池满：短暂自旋等待归还（rayon 线程会在此排队，正好做天然背压）。
        drop(st);
        let mut waited = 0u32;
        loop {
            std::thread::sleep(Duration::from_millis(5));
            waited += 1;
            let mut st = self.inner.lock().expect("pdf pool 锁中毒");
            if st.disabled {
                let expired = st
                    .disabled_since
                    .map(|t| t.elapsed() >= DISABLED_COOLDOWN)
                    .unwrap_or(true);
                if !expired {
                    return Err(Error::Extract("pdf-worker".into(), "池已降级（冷却中）".into()));
                }
                st.disabled = false;
                st.disabled_since = None;
                st.consecutive_crashes = 0;
            }
            if let Some(w) = take_alive(&mut st) {
                return Ok(w);
            }
            if waited > 12_000 {
                // 60s 都没 worker：极端饥饿，降级让调用方走兜底。
                return Err(Error::Extract("pdf-worker".into(), "等待 worker 超时".into()));
            }
        }
    }

    fn checkin(&self, worker: Worker, ok: bool) {
        let mut st = self.inner.lock().expect("pdf pool 锁中毒");
        if ok && worker.generation != st.generation {
            // Worker predates a reset (OCR settings changed): drop it, the next
            // checkout spawns one with the current environment.
            drop(worker);
            st.spawned = st.spawned.saturating_sub(1);
            return;
        }
        if ok {
            st.consecutive_crashes = 0;
            st.workers.push(worker);
        } else {
            // 坏 worker 已死，必须把 spawned 减回去。以前不减：崩一次之后
            // workers 空、spawned 仍等于 POOL_SIZE，后续每个 PDF 都要白等
            // 60 秒超时再掉到会 panic 的 pdf-extract —— 一次崩溃就把池废了。
            st.spawned = st.spawned.saturating_sub(1);
            st.consecutive_crashes += 1;
            if st.consecutive_crashes >= MAX_CONSECUTIVE_CRASHES {
                st.disabled = true;
                st.disabled_since = Some(std::time::Instant::now());
            }
            // 坏 worker 不归还（子进程已死或管道已断，由 Drop 回收）。
        }
    }

    /// 杀掉所有常驻 worker（OCR 开关/组件变更后让新进程继承新环境）。
    pub fn reset(&self) {
        let mut st = self.inner.lock().expect("pdf pool 锁中毒");
        st.generation = st.generation.wrapping_add(1);
        st.workers.clear(); // Drop 里 kill + wait
        st.spawned = 0;
        st.consecutive_crashes = 0;
        st.disabled = false;
        st.disabled_since = None;
    }
}

/// 进程级重置（构建收尾回收常驻 worker / 组件安装卸载后调用）；池未初始化则无操作。
pub fn reset_global() {
    if let Some(Some(pool)) = GLOBAL.get() {
        pool.reset();
    }
}

/// 在 scope 线程里做阻塞读写，主线程 `recv_timeout` 做超时；超时后杀进程。
/// scope 保证读写线程 join 后才返回，无游离线程、无 unsafe。
fn run_job(worker: &mut Worker, job: &[u8]) -> Result<Option<String>> {
    worker
        .stdin
        .write_all(job)
        .and_then(|_| worker.stdin.write_all(b"\n"))
        .and_then(|_| worker.stdin.flush())
        .map_err(|e| Error::Extract("pdf-worker".into(), format!("下发任务失败: {e}")))?;
    match worker.rx.recv_timeout(job_timeout()) {
        Ok(r) => r,
        Err(_) => {
            let _ = worker.child.kill();
            Err(Error::Extract(
                "pdf-worker".into(),
                format!("单文件超时 {}s，已重启 worker", job_timeout().as_secs()),
            ))
        }
    }
}

fn read_frame(out: &mut BufReader<ChildStdout>) -> Result<Option<String>> {
    let mut len_b = [0u8; 8];
    out.read_exact(&mut len_b)
        .map_err(|e| Error::Extract("pdf-worker".into(), format!("读回包失败: {e}")))?;
    let len = u64::from_le_bytes(len_b);
    if len == FAIL_MARK {
        return Ok(None);
    }
    if len > 512 * 1024 * 1024 {
        return Err(Error::Extract(
            "pdf-worker".into(),
            format!("回包超限 {len}B，疑似 worker 异常"),
        ));
    }
    let mut buf = vec![0u8; len as usize];
    out.read_exact(&mut buf)
        .map_err(|e| Error::Extract("pdf-worker".into(), format!("读正文失败: {e}")))?;
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| Error::Extract("pdf-worker".into(), format!("非 UTF-8 回包: {e}")))
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
        // 绝不 wait：这个 Drop 经常在**持池锁**时执行（checkin 丢弃坏 worker、
        // checkout 淘汰死 worker），而 `wait()` 会一直阻塞到子进程真正退出。
        // pdfium 在某些畸形 PDF 上会僵死到 TerminateProcess 都得等，于是一次
        // 回收就把池锁永久占住，16 个抽取线程全部卡在 checkout——实测服务
        // CPU 归零、构建 35 分钟没有任何进度。Windows 上没有僵尸进程概念，
        // kill 之后进程句柄一关由系统回收，本进程也不需要它的退出码。
    }
}

/// 从池里取一个仍然活着的 worker；已退出的顺手淘汰并把名额还回去。
///
/// 不去探活的话，崩溃后头几次调用会各白跑一趟（拿到死管道、下发失败），
/// 每次都在抽取线程上白烧一轮。`try_wait` 只是 waitpid 非阻塞查询，很便宜。
fn take_alive(st: &mut PoolState) -> Option<Worker> {
    while let Some(mut w) = st.workers.pop() {
        if matches!(w.child.try_wait(), Ok(None)) {
            return Some(w);
        }
        st.spawned = st.spawned.saturating_sub(1);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 最小单页 PDF（无 xref，pdfium 可重建），"hello pool" 明文。
    const TINY_PDF: &[u8] = b"%PDF-1.4
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>endobj
4 0 obj<</Length 44>>stream
BT /F1 12 Tf 50 150 Td (hello pool) Tj ET
endstream
endobj
5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj
trailer<</Root 1 0 R>>";

    fn worker_exe_for_test() -> Option<PathBuf> {
        super::worker_exe()
    }

    #[test]
    fn pdf_pool_size_follows_extract_threads_and_env_override() {
        assert_eq!(resolve_pool_size(None, 2), 4);
        assert_eq!(resolve_pool_size(None, 8), 8);
        assert_eq!(resolve_pool_size(None, 16), 8);
        assert_eq!(resolve_pool_size(None, 64), 8);
        assert_eq!(resolve_pool_size(Some("6"), 16), 6);
        assert_eq!(resolve_pool_size(Some(" 999 "), 8), 64);
        assert_eq!(resolve_pool_size(Some("bad"), 10), 8);
    }

    #[test]
    fn pool_roundtrip_tiny_pdf() {
        if worker_exe_for_test().is_none() {
            eprintln!("SKIP: pdf-worker 未构建（先 cargo build -p findx2-cli --bin pdf-worker）");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("tiny.pdf");
        std::fs::write(&p, TINY_PDF).unwrap();
        let pool = global().expect("worker 存在时池应可用");
        let text = pool.extract(&p).expect("最小 PDF 应解出文本");
        assert!(text.contains("hello pool"), "{text:?}");
    }

    #[test]
    fn pool_handle_path_matches_path_path_even_after_warm_read() {
        if worker_exe_for_test().is_none() {
            eprintln!("SKIP: pdf-worker 未构建（先 cargo build -p findx2-cli --bin pdf-worker）");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("tiny-handle.pdf");
        std::fs::write(&p, TINY_PDF).unwrap();
        let pool = global().expect("worker 存在时池应可用");
        let by_path = pool.extract(&p).expect("路径主路径应解出文本");

        // 模拟构建期的预热：整篇读到 EOF 后才把句柄交出去。
        // 若 worker 侧没有 seek(0)，read_to_end 会立刻 EOF，这里必然拿不到文本。
        use std::io::Read;
        let mut f = std::fs::File::open(&p).unwrap();
        let mut sink = Vec::new();
        f.read_to_end(&mut sink).unwrap();
        assert_eq!(sink.len(), TINY_PDF.len());

        let by_handle = pool
            .extract_opt_handle(&p, f)
            .expect("句柄路径不应返回基础设施错误")
            .expect("读到 EOF 后仍应解出文本（worker 必须 seek 回 0）");
        assert!(
            by_handle.contains("hello pool"),
            "句柄路径解出的文本应与路径路径一致: {by_handle:?}"
        );
        assert_eq!(
            by_handle, by_path,
            "同一篇 PDF 的句柄路径与路径路径必须给出完全一致的结果"
        );
    }

    #[test]
    fn pool_preserves_text_for_non_ascii_pdf_path() {
        if worker_exe_for_test().is_none() {
            eprintln!("SKIP: pdf-worker 未构建（先 cargo build -p findx2-cli --bin pdf-worker）");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("中文目录");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("测试文档.pdf");
        std::fs::write(&p, TINY_PDF).unwrap();
        let pool = global().expect("worker 存在时池应可用");
        let text = pool.extract(&p).expect("非 ASCII 路径 PDF 应解出文本");
        assert!(text.contains("hello pool"), "{text:?}");
    }

    #[test]
    fn pool_reports_no_text_layer_as_worker_none() {
        if worker_exe_for_test().is_none() {
            eprintln!("SKIP: pdf-worker 未构建（先 cargo build -p findx2-cli --bin pdf-worker）");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("no-text.pdf");
        // 单页无文字 PDF：验证按需文件读取仍能成功打开文档，且「无文本层」
        // 走 Ok(None) 而不是加载失败/基础设施错误（后者会触发慢兜底）。
        const NO_TEXT_PDF: &[u8] = b"%PDF-1.4
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]/Contents 4 0 R>>endobj
4 0 obj<</Length 0>>stream
endstream
endobj
trailer<</Root 1 0 R>>";
        std::fs::write(&p, NO_TEXT_PDF).unwrap();
        let pool = global().expect("worker 存在时池应可用");
        assert_eq!(pool.extract_opt(&p).unwrap(), None);
    }
}
