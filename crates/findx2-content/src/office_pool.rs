//! W7 OOXML/ODF/表格 worker 进程池：与 PDF/IFilter 共用 `pdf-worker --office` 同一进程族与沙箱。
//!
//! 安全边界：
//! - 父进程先把文件以只读句柄打开（`File::open`），再 `DuplicateHandle` 进 worker 进程；
//!   协议行为 `\x01<hex>:<ext>`，worker 不接收路径、不再二次打开，消除解析期 TOCTOU；
//! - worker 启动即自降权（受限令牌 + Low 完整性），并套 Job Object（2 GiB 内存 / 禁子进程 / 关闭即杀）；
//! - 单文件 60 s 超时：kill 当前 worker 并由池补位，主进程与其它文件不受影响。

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::{Error, Result};

/// 默认 worker 并发数：跟随构建抽取线程数（上限 16），可用 `FINDX_OFFICE_WORKERS` 覆盖。
/// 旧实现固定 4：20 核机器上 16 个抽取线程抢 4 个 office worker，docx/xlsx/pptx
/// 大量排队，是阶段 0 富文档构建的主要瓶颈之一。
const MIN_POOL_SIZE: usize = 4;
const MAX_POOL_SIZE: usize = 16;
fn resolve_pool_size(env_value: Option<&str>, extract_threads: usize) -> usize {
    if let Some(v) = env_value.and_then(|s| s.trim().parse::<usize>().ok()) {
        return v.clamp(1, 64);
    }
    extract_threads.clamp(MIN_POOL_SIZE, MAX_POOL_SIZE)
}
fn default_pool_size() -> usize {
    let env = std::env::var("FINDX_OFFICE_WORKERS").ok();
    resolve_pool_size(env.as_deref(), crate::BuildConfig::auto().extract_threads)
}
const JOB_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_CONSECUTIVE_CRASHES: u32 = 6;
const FAIL_MARK: u64 = u64::MAX;

struct Worker {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Result<Option<String>>>,
    reader: Option<JoinHandle<()>>,
    /// Pool generation at spawn time; reset() invalidates workers checked out
    /// across a build-end recycle so they are dropped on return, not pooled.
    generation: u64,
    _job: Option<crate::sandbox::JobHandle>,
}

pub struct OfficePool {
    exe: PathBuf,
    pool_size: usize,
    inner: Mutex<PoolState>,
}

struct PoolState {
    workers: Vec<Worker>,
    spawned: usize,
    consecutive_crashes: u32,
    disabled: bool,
    generation: u64,
}

static GLOBAL: std::sync::OnceLock<Option<OfficePool>> = std::sync::OnceLock::new();

pub fn global() -> Option<&'static OfficePool> {
    GLOBAL.get_or_init(OfficePool::new).as_ref()
}

/// 生产入口：worker 可用时走句柄沙箱池；worker 缺失（未构建/裁剪包）回退进程内解析。
pub fn extract(path: &Path, ext: &str) -> Result<String> {
    extract_handle(path, ext, None)
}

/// 带句柄的入口：调用方（构建期顺序预热）已经打开了文件，直接复制进 worker，
/// 省掉 worker 侧按路径再 open 一次（冷盘实测 30 ms/篇）。
pub fn extract_handle(
    path: &Path,
    ext: &str,
    file: Option<std::fs::File>,
) -> Result<String> {
    if let Some(pool) = global() {
        return pool.extract_one(path, ext, file);
    }
    match ext {
        "docx" | "docm" | "dotx" | "dotm" => crate::office::extract_docx(path),
        "xlsx" | "xlsm" | "xltx" | "xltm" | "xls" | "xlsb" | "ods" => {
            crate::office::extract_sheet_book(path)
        }
        "odt" | "odp" | "otp" => crate::office::extract_odf_text(path),
        "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm" => crate::office::extract_pptx(path),
        _ => Err(Error::Extract(path.display().to_string(), format!("不支持的 office 扩展名: {ext}"))),
    }
}

impl OfficePool {
    fn new() -> Option<Self> {
        let exe = crate::pdf_pool::worker_exe()?;
        Some(Self {
            exe,
            pool_size: default_pool_size(),
            inner: Mutex::new(PoolState {
                workers: Vec::new(),
                spawned: 0,
                consecutive_crashes: 0,
                disabled: false,
                generation: 0,
            }),
        })
    }

    fn spawn_locked(&self, st: &mut PoolState) -> Result<()> {
        let mut child = Command::new(&self.exe)
            .arg("--office")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::Extract("office-worker".into(), format!("启动失败: {e}")))?;
        let job = crate::sandbox::attach_job(&child, 2048);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::Extract("office-worker".into(), "stdin 接管失败".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Extract("office-worker".into(), "stdout 接管失败".into()))?;
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::Builder::new()
            .name("findx-office-reader".into())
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
            .map_err(|e| Error::Extract("office-worker".into(), format!("读线程创建失败: {e}")))?;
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

    fn extract_one(
        &self,
        path: &Path,
        ext: &str,
        file: Option<std::fs::File>,
    ) -> Result<String> {
        let mut worker = self.checkout()?;
        let opened;
        let file = match file {
            Some(f) => f,
            None => {
                opened =
                    std::fs::File::open(path).map_err(|e| Error::Io(path.display().to_string(), e))?;
                opened
            }
        };
        let handle = match crate::sandbox::duplicate_file_to_child(&worker.child, &file) {
            Ok(h) => h,
            Err(e) => {
                self.checkin(worker, true);
                return Err(Error::Extract(
                    path.display().to_string(),
                    format!("句柄传入 worker 失败: {e}"),
                ));
            }
        };
        let job = format!("\x01{handle:016x}:{ext}").into_bytes();
        let r = run_job(&mut worker, &job);
        self.checkin(worker, r.is_ok());
        r.and_then(|opt| {
            opt.ok_or_else(|| {
                Error::Extract(path.display().to_string(), "office worker 解析失败".into())
            })
        })
    }

    fn checkout(&self) -> Result<Worker> {
        let mut st = self.inner.lock().expect("office pool 锁中毒");
        if st.disabled {
            return Err(Error::Extract("office-worker".into(), "池已降级".into()));
        }
        if let Some(w) = take_alive(&mut st) {
            return Ok(w);
        }
        if st.spawned < self.pool_size {
            self.spawn_locked(&mut st)?;
            return take_alive(&mut st)
                .ok_or_else(|| Error::Extract("office-worker".into(), "无可用 worker".into()));
        }
        drop(st);
        let mut waited = 0u32;
        loop {
            std::thread::sleep(Duration::from_millis(5));
            waited += 1;
            let mut st = self.inner.lock().expect("office pool 锁中毒");
            if st.disabled {
                return Err(Error::Extract("office-worker".into(), "池已降级".into()));
            }
            if let Some(w) = take_alive(&mut st) {
                return Ok(w);
            }
            if waited > 12_000 {
                return Err(Error::Extract("office-worker".into(), "等待 worker 超时".into()));
            }
        }
    }

    fn checkin(&self, worker: Worker, ok: bool) {
        let mut st = self.inner.lock().expect("office pool 锁中毒");
        if ok && worker.generation != st.generation {
            drop(worker);
            st.spawned = st.spawned.saturating_sub(1);
            return;
        }
        if ok {
            st.consecutive_crashes = 0;
            st.workers.push(worker);
        } else {
            st.spawned = st.spawned.saturating_sub(1);
            st.consecutive_crashes += 1;
            if st.consecutive_crashes >= MAX_CONSECUTIVE_CRASHES {
                st.disabled = true;
            }
        }
    }

    /// 杀掉所有空闲 worker（构建收尾回收；下次 checkout 按需补位）。
    pub fn reset(&self) {
        let mut st = self.inner.lock().expect("office pool 锁中毒");
        st.generation = st.generation.wrapping_add(1);
        st.workers.clear();
        st.spawned = 0;
        st.consecutive_crashes = 0;
        st.disabled = false;
    }
}

/// 进程级重置（构建收尾回收常驻 worker）；池未初始化则无操作。
pub fn reset_global() {
    if let Some(Some(pool)) = GLOBAL.get() {
        pool.reset();
    }
}

fn run_job(worker: &mut Worker, job: &[u8]) -> Result<Option<String>> {
    worker
        .stdin
        .write_all(job)
        .and_then(|_| worker.stdin.write_all(b"\n"))
        .and_then(|_| worker.stdin.flush())
        .map_err(|e| Error::Extract("office-worker".into(), format!("下发任务失败: {e}")))?;
    match worker.rx.recv_timeout(JOB_TIMEOUT) {
        Ok(r) => r,
        Err(_) => {
            let _ = worker.child.kill();
            Err(Error::Extract(
                "office-worker".into(),
                "单文件超时 60s，已重启 worker".into(),
            ))
        }
    }
}

fn read_frame(out: &mut BufReader<ChildStdout>) -> Result<Option<String>> {
    let mut len_b = [0u8; 8];
    out.read_exact(&mut len_b)
        .map_err(|e| Error::Extract("office-worker".into(), format!("读回包失败: {e}")))?;
    let len = u64::from_le_bytes(len_b);
    if len == FAIL_MARK {
        return Ok(None);
    }
    if len > 512 * 1024 * 1024 {
        return Err(Error::Extract(
            "office-worker".into(),
            format!("回包超限 {len}B，疑似 worker 异常"),
        ));
    }
    let mut buf = vec![0u8; len as usize];
    out.read_exact(&mut buf)
        .map_err(|e| Error::Extract("office-worker".into(), format!("读正文失败: {e}")))?;
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| Error::Extract("office-worker".into(), format!("非 UTF-8 回包: {e}")))
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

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
    use std::io::Write;

    /// 最小 docx（zip 内 word/document.xml，文本 "w7 handle office"）。
    fn tiny_docx(path: &Path) {
        let f = std::fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        z.start_file("word/document.xml", opts).unwrap();
        z.write_all(br#"<w:document xmlns:w="w"><w:body><w:p><w:r><w:t>w7 handle office</w:t></w:r></w:p></w:body></w:document>"#).unwrap();
        z.finish().unwrap();
    }

    #[test]
    fn office_pool_size_follows_extract_threads_and_env_override() {
        assert_eq!(resolve_pool_size(None, 2), 4);
        assert_eq!(resolve_pool_size(None, 8), 8);
        assert_eq!(resolve_pool_size(None, 16), 16);
        assert_eq!(resolve_pool_size(None, 64), 16);
        assert_eq!(resolve_pool_size(Some("12"), 16), 12);
        assert_eq!(resolve_pool_size(Some(" 0 "), 16), 1);
        assert_eq!(resolve_pool_size(Some("bad"), 10), 10);
    }

    #[test]
    fn reset_reaps_idle_workers_and_pool_stays_usable() {
        if crate::pdf_pool::worker_exe().is_none() {
            eprintln!("SKIP: pdf-worker 未构建");
            return;
        }
        let pool = OfficePool::new().unwrap();
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("tiny.docx");
        tiny_docx(&p);
        assert!(pool.extract_one(&p, "docx", None).unwrap().contains("w7 handle office"));
        assert_eq!(pool.inner.lock().unwrap().workers.len(), 1);
        assert_eq!(pool.inner.lock().unwrap().spawned, 1);
        pool.reset();
        let st = pool.inner.lock().unwrap();
        assert_eq!(st.workers.len(), 0, "reset 后不应再有常驻 worker");
        assert_eq!(st.spawned, 0);
        drop(st);
        // 回收后按需补位，池仍可正常抽取。
        assert!(pool.extract_one(&p, "docx", None).unwrap().contains("w7 handle office"));
    }

    #[test]
    fn office_worker_reads_duplicated_handle_without_path_reopen() {
        if crate::pdf_pool::worker_exe().is_none() {
            eprintln!(
                "SKIP: pdf-worker 未构建（先 cargo build -p findx2-cli --bin pdf-worker） current_exe={:?}",
                std::env::current_exe()
            );
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("tiny.docx");
        tiny_docx(&p);
        // 直接走句柄协议（有 worker_exe 时 global 必为 Some）。
        let pool = global().expect("worker 存在时池应可用");
        let text = pool.extract_one(&p, "docx", None).expect("句柄模式应解出 docx 文本");
        assert!(text.contains("w7 handle office"), "{text:?}");
        // 不存在的路径不会让 worker 崩溃/降级；错误是显式的。
        let missing = d.path().join("missing.docx");
        assert!(pool.extract_one(&missing, "docx", None).is_err());
        let text2 = pool.extract_one(&p, "docx", None).expect("池在失败后仍可用");
        assert!(text2.contains("w7 handle office"));
    }

    #[test]
    fn caller_handle_matches_path_and_survives_warm_read() {
        if crate::pdf_pool::worker_exe().is_none() {
            eprintln!("SKIP: pdf-worker 未构建（先 cargo build -p findx2-cli --bin pdf-worker）");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("tiny-handle.docx");
        tiny_docx(&p);
        let pool = global().expect("worker 存在时池应可用");
        let by_path = pool.extract_one(&p, "docx", None).expect("路径路径应解出 docx");

        // 模拟构建期预热：整篇读到 EOF 后再把句柄交出去，句柄路径必须给出同样结果。
        use std::io::Read;
        let mut f = std::fs::File::open(&p).unwrap();
        let mut sink = Vec::new();
        f.read_to_end(&mut sink).unwrap();
        let by_handle = pool
            .extract_one(&p, "docx", Some(f))
            .expect("调用方句柄应解出 docx 文本");
        assert!(by_handle.contains("w7 handle office"), "{by_handle:?}");
        assert_eq!(by_handle, by_path, "句柄路径与路径路径必须一致");
    }
}