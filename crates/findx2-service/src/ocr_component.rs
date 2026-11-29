//! Optional OCR component lifecycle: config, on-demand download, install and
//! status reporting.
//!
//! The component lives next to the index (`<index>.ocr/<version>/`) so the
//! dev profile and the production ProgramData profile stay isolated, and the
//! admin service (not the interactive user) owns the files. Nothing is
//! downloaded until the user turns OCR on.
//!
//! Install is fail-closed: zip SHA-256, every file's SHA-256/size, a local
//! marker, and a real engine warm-up must all pass before the directory is
//! promoted and `enabled=true` is persisted. A failed install leaves file-name
//! search, text/Office/PDF indexing untouched.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use sha2::{Digest, Sha256};

use findx2_content::ocr::{self, ComponentSpec};

/// `ocr_state` values reported over IPC.
pub mod ocr_state {
    pub const OFF: &str = "off";
    pub const MISSING: &str = "missing";
    pub const INSTALLING: &str = "installing";
    pub const READY: &str = "ready";
    pub const ERROR: &str = "error";
}

#[derive(Debug, Clone)]
pub struct OcrStatus {
    pub enabled: bool,
    pub state: &'static str,
    pub detail: String,
    pub progress: u32,
    pub downloaded: u64,
    pub total: u64,
    pub version: String,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Persisted {
    version: u32,
    enabled: bool,
    component: String,
    /// Delete the payload on the next service start (the DLL is locked while
    /// this process has ONNX Runtime loaded).
    #[serde(default)]
    remove_pending: bool,
}

struct Hub {
    index_bin: PathBuf,
    enabled: bool,
    state: &'static str,
    detail: String,
    downloaded: Arc<AtomicU64>,
    total: u64,
}

static HUB: OnceLock<Mutex<Hub>> = OnceLock::new();

fn hub() -> &'static Mutex<Hub> {
    HUB.get_or_init(|| {
        Mutex::new(Hub {
            index_bin: PathBuf::new(),
            enabled: false,
            state: ocr_state::OFF,
            detail: String::new(),
            downloaded: Arc::new(AtomicU64::new(0)),
            total: 0,
        })
    })
}

fn ocr_root(index_bin: &Path) -> PathBuf {
    let mut s = index_bin.as_os_str().to_owned();
    s.push(".ocr");
    PathBuf::from(s)
}

fn config_path(index_bin: &Path) -> PathBuf {
    let mut s = index_bin.as_os_str().to_owned();
    s.push(".ocr.json");
    PathBuf::from(s)
}

fn component_dir(index_bin: &Path, version: &str) -> PathBuf {
    ocr_root(index_bin).join(version)
}

fn read_config(index_bin: &Path) -> Persisted {
    std::fs::read(config_path(index_bin))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_config(index_bin: &Path, enabled: bool, remove_pending: bool) {
    let path = config_path(index_bin);
    let data = Persisted {
        version: 1,
        enabled,
        component: ocr::component().version.clone(),
        remove_pending,
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, serde_json::to_vec_pretty(&data).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Configure the content engine for OCR (or turn it off) and restart PDF
/// workers so they inherit the new environment.
fn apply(enabled: bool) {
    if let Some(dir) = ocr::model_dir() {
        if enabled && ocr::component_ready(&dir).is_err() {
            ocr::set_enabled(false);
        } else {
            ocr::set_enabled(enabled);
        }
    } else {
        ocr::set_enabled(false);
    }
    ocr::reset_engine();
    findx2_content::pdf_pool::reset_global();
}

/// Service startup: restore the persisted choice and auto-heal a missing
/// component (e.g. the user deleted ProgramData or an upgrade moved things).
pub fn init(index_bin: &Path) {
    let spec = ocr::component();
    let cfg = read_config(index_bin);
    let dir = component_dir(index_bin, &spec.version);
    // Pending removal from a previous session: the DLL is no longer loaded at
    // startup, so the directory can finally be deleted.
    if cfg.remove_pending {
        let root = ocr_root(index_bin);
        let removed = if root.exists() {
            std::fs::remove_dir_all(&root).is_ok()
        } else {
            true
        };
        if removed {
            write_config(index_bin, false, false);
            tracing::info!("OCR 组件已在重启后删除");
        } else {
            tracing::warn!("OCR 组件待删目录仍被占用：{}", root.display());
        }
        let mut h = hub().lock().unwrap_or_else(|e| e.into_inner());
        h.index_bin = index_bin.to_path_buf();
        h.total = spec.zip_bytes;
        h.enabled = false;
        h.state = ocr_state::OFF;
        h.detail = if removed {
            "OCR 组件已删除".into()
        } else {
            "OCR 组件将在下次启动时重试删除".into()
        };
        ocr::set_enabled(false);
        return;
    }
    let mut h = hub().lock().unwrap_or_else(|e| e.into_inner());
    h.index_bin = index_bin.to_path_buf();
    h.total = spec.zip_bytes;
    if !cfg.enabled {
        h.enabled = false;
        h.state = ocr_state::OFF;
        h.detail = String::new();
        drop(h);
        ocr::set_enabled(false);
        return;
    }
    if ocr::component_ready(&dir).is_ok() {
        ocr::set_model_dir(dir.clone());
        ocr::set_enabled(true);
        h.enabled = true;
        h.state = ocr_state::READY;
        h.detail = format!("{}（{}）", spec.display_name, spec.version);
        drop(h);
        findx2_content::pdf_pool::reset_global();
        tracing::info!("OCR 已启用：{}", dir.display());
        return;
    }
    // Persisted enabled but payload missing: mark and download in background.
    h.enabled = true;
    h.state = ocr_state::MISSING;
    h.detail = "OCR 组件缺失，正在重新下载".into();
    drop(h);
    spawn_install(index_bin.to_path_buf(), spec.version.clone(), false);
}

fn set_phase(state: &'static str, detail: String) {
    if let Ok(mut h) = hub().lock() {
        h.state = state;
        h.detail = detail;
    }
}

pub fn status() -> OcrStatus {
    let spec = ocr::component();
    let h = hub().lock().unwrap_or_else(|e| e.into_inner());
    let downloaded = h.downloaded.load(Ordering::Relaxed);
    let total = if h.total == 0 { spec.zip_bytes } else { h.total };
    let progress = if total == 0 {
        0
    } else {
        ((downloaded.min(total) as u128 * 100 / total as u128) as u32).min(100)
    };
    OcrStatus {
        enabled: h.enabled,
        state: h.state,
        detail: h.detail.clone(),
        progress,
        downloaded,
        total,
        version: spec.version.clone(),
    }
}

/// IPC: turn OCR on/off. Returns immediately; download runs in background.
pub fn set_enabled(enabled: bool) -> Result<String, String> {
    let index_bin = {
        let h = hub().lock().map_err(|_| "OCR 管理器锁中毒".to_string())?;
        if h.index_bin.as_os_str().is_empty() {
            return Err("服务尚未加载索引".into());
        }
        h.index_bin.clone()
    };
    if !enabled {
        ocr::set_enabled(false);
        apply(false);
        write_config(&index_bin, false, false);
        if let Ok(mut h) = hub().lock() {
            h.enabled = false;
            h.state = ocr_state::OFF;
            h.detail = String::new();
        }
        return Ok("OCR 已关闭".into());
    }

    let spec = ocr::component();
    let dir = component_dir(&index_bin, &spec.version);
    if ocr::component_ready(&dir).is_ok() {
        ocr::set_model_dir(dir.clone());
        apply(true);
        if let Err(e) = ocr::warm_up() {
            ocr::set_enabled(false);
            set_phase(ocr_state::ERROR, format!("OCR 引擎启动失败：{e}"));
            return Err(format!("OCR 引擎启动失败：{e}"));
        }
        write_config(&index_bin, true, false);
        if let Ok(mut h) = hub().lock() {
            h.enabled = true;
            h.state = ocr_state::READY;
            h.detail = format!("{}（{}）", spec.display_name, spec.version);
        }
        schedule_backfill();
        return Ok("OCR 已启用".into());
    }

    {
        let mut h = hub().lock().map_err(|_| "OCR 管理器锁中毒".to_string())?;
        if h.state == ocr_state::INSTALLING {
            return Ok("OCR 组件正在下载".into());
        }
        h.enabled = true;
        h.state = ocr_state::INSTALLING;
        h.detail = format!("正在下载 OCR 组件（约 {} MB）", spec.zip_bytes / 1_048_576);
        h.downloaded.store(0, Ordering::Relaxed);
        h.total = spec.zip_bytes;
    }
    spawn_install(index_bin, spec.version.clone(), true);
    Ok("已开始下载 OCR 组件".into())
}

/// IPC: delete the component (keeps OCR off). Refused while a build runs,
/// because Windows locks the loaded DLL and a running build may still OCR.
pub fn remove() -> Result<String, String> {
    let index_bin = {
        let h = hub().lock().map_err(|_| "OCR 管理器锁中毒".to_string())?;
        if h.index_bin.as_os_str().is_empty() {
            return Err("服务尚未加载索引".into());
        }
        h.index_bin.clone()
    };
    if crate::content_index::is_building() {
        return Err("内容索引正在构建，请先取消/等待完成再删除 OCR 组件".into());
    }
    ocr::set_enabled(false);
    apply(false);
    // ONNX Runtime cannot be unloaded on Windows: mark for deletion at the
    // next service start, and still turn OCR off now.
    write_config(&index_bin, false, true);
    let root = ocr_root(&index_bin);
    let deleted = if root.exists() {
        std::fs::remove_dir_all(&root).is_ok()
    } else {
        true
    };
    if deleted {
        write_config(&index_bin, false, false);
    }
    if let Ok(mut h) = hub().lock() {
        h.enabled = false;
        h.state = ocr_state::OFF;
        h.detail = if deleted {
            "OCR 组件已删除".into()
        } else {
            "OCR 已关闭；组件文件被占用，将在服务重启后删除".into()
        };
    }
    Ok(if deleted {
        "OCR 组件已删除".into()
    } else {
        "OCR 已关闭，组件将在服务重启后删除".into()
    })
}

/// Start the PDF/image backfill once the current build (if any) finishes.
/// Enabling OCR while a full build is running must not lose the backfill.
fn schedule_backfill() {
    if !ocr::enabled() {
        return;
    }
    if !crate::content_index::is_building() {
        let _ = crate::content_index::start_ocr_backfill();
        return;
    }
    std::thread::Builder::new()
        .name("findx2-ocr-backfill-wait".into())
        .spawn(|| {
            for _ in 0..3600 {
                std::thread::sleep(Duration::from_secs(2));
                if !ocr::enabled() {
                    return;
                }
                if !crate::content_index::is_building() {
                    let _ = crate::content_index::start_ocr_backfill();
                    return;
                }
            }
            tracing::warn!("OCR 回填等待构建结束超时（2h），可在设置里手动“识别扫描件/图片”");
        })
        .ok();
}

fn spawn_install(index_bin: PathBuf, version: String, persist: bool) {
    std::thread::Builder::new()
        .name("findx2-ocr-install".into())
        .spawn(move || {
            let spec = ocr::component();
            let root = ocr_root(&index_bin);
            let dir = root.join(&version);
            let downloaded = hub()
                .lock()
                .ok()
                .map(|h| h.downloaded.clone())
                .unwrap_or_else(|| Arc::new(AtomicU64::new(0)));

            let result = install(&root, &version, spec, &downloaded).and_then(|installed| {
                ocr::set_model_dir(installed.clone());
                ocr::set_enabled(true);
                findx2_content::pdf_pool::reset_global();
                ocr::warm_up().map_err(|e| format!("组件已下载但引擎启动失败：{e}"))?;
                Ok(installed)
            });

            match result {
                Ok(installed) => {
                    write_config(&index_bin, true, false);
                    if let Ok(mut h) = hub().lock() {
                        h.enabled = true;
                        h.state = ocr_state::READY;
                        h.detail = format!("{}（{}）", spec.display_name, spec.version);
                        h.total = spec.zip_bytes;
                        h.downloaded
                            .store(spec.zip_bytes, std::sync::atomic::Ordering::Relaxed);
                    }
                    tracing::info!("OCR 组件已安装：{}", installed.display());
                    // First enable: make already-indexed scans/images searchable.
                    if persist {
                        schedule_backfill();
                    }
                }
                Err(e) => {
                    tracing::warn!("OCR 组件安装失败：{e}");
                    ocr::set_enabled(false);
                    apply(false);
                    write_config(&index_bin, false, false);
                    set_phase(ocr_state::ERROR, e);
                }
            }
        })
        .ok();
}

/// Download (or copy a local dev zip), verify, extract and atomically promote.
fn install(
    root: &Path,
    version: &str,
    spec: &ComponentSpec,
    downloaded: &AtomicU64,
) -> Result<PathBuf, String> {
    if spec.zip_sha256.is_empty() || spec.zip_bytes == 0 {
        return Err("OCR 组件清单未打包（component.json 缺少 zip 哈希）".into());
    }
    std::fs::create_dir_all(root).map_err(|e| format!("创建 OCR 目录失败：{e}"))?;
    let tmp = root.join(format!("{version}.tmp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| format!("创建临时目录失败：{e}"))?;

    let zip_path = tmp.join("component.zip");
    let local = std::env::var_os("FINDX_OCR_ZIP").map(PathBuf::from);
    if let Some(local) = local.filter(|p| p.is_file()) {
        download_stream(
            std::fs::File::open(&local).map_err(|e| format!("读取本地 OCR 组件失败：{e}"))?,
            spec.zip_bytes,
            &zip_path,
            downloaded,
        )?;
    } else {
        let resp = ureq::get(&spec.zip_url)
            .timeout(Duration::from_secs(60))
            .call()
            .map_err(|e| format!("下载 OCR 组件失败：{e}"))?;
        let total = resp
            .header("content-length")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(spec.zip_bytes);
        download_stream(resp.into_reader(), total, &zip_path, downloaded)?;
    }

    let got = sha256_file(&zip_path)?;
    if got != spec.zip_sha256 {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!(
            "OCR 组件校验失败（zip sha256 {got} != {}）",
            spec.zip_sha256
        ));
    }

    extract_component(&zip_path, &tmp, spec)?;
    let _ = std::fs::remove_file(&zip_path);

    let final_dir = root.join(version);
    if final_dir.exists() {
        std::fs::remove_dir_all(&final_dir).map_err(|e| {
            format!("替换旧 OCR 组件失败（可能正在使用，重启服务后重试）：{e}")
        })?;
    }
    std::fs::rename(&tmp, &final_dir)
        .map_err(|e| format!("OCR 组件就位失败（可能被占用，重启服务后重试）：{e}"))?;
    Ok(final_dir)
}

fn download_stream(
    mut reader: impl Read,
    total: u64,
    dest: &Path,
    downloaded: &AtomicU64,
) -> Result<(), String> {
    let mut file = std::fs::File::create(dest).map_err(|e| format!("创建下载文件失败：{e}"))?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("下载 OCR 组件中断：{e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("写入 OCR 组件失败：{e}"))?;
        done += n as u64;
        downloaded.store(done.min(total.max(done)), Ordering::Relaxed);
    }
    file.flush().map_err(|e| format!("写入 OCR 组件失败：{e}"))?;
    if total > 0 && done != total {
        return Err(format!("OCR 组件下载不完整（{done}/{total} 字节）"));
    }
    Ok(())
}

fn extract_component(zip_path: &Path, tmp: &Path, spec: &ComponentSpec) -> Result<(), String> {
    let file = std::fs::File::open(zip_path).map_err(|e| format!("打开 OCR 组件包失败：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("解析 OCR 组件包失败：{e}"))?;
    for entry in &spec.files {
        let mut zf = zip
            .by_name(&entry.name)
            .map_err(|_| format!("OCR 组件缺少文件：{}", entry.name))?;
        let mut data = Vec::with_capacity(entry.bytes as usize);
        zf.read_to_end(&mut data)
            .map_err(|e| format!("解压 {} 失败：{e}", entry.name))?;
        if data.len() as u64 != entry.bytes {
            return Err(format!(
                "OCR 组件文件大小不符：{}（{} != {}）",
                entry.name,
                data.len(),
                entry.bytes
            ));
        }
        let got = hex_sha256(&data);
        if got != entry.sha256 {
            return Err(format!("OCR 组件文件校验失败：{}（{got}）", entry.name));
        }
        std::fs::write(tmp.join(&entry.name), &data)
            .map_err(|e| format!("写入 {} 失败：{e}", entry.name))?;
    }
    // Local readiness marker; component_ready() checks it plus every file.
    let marker = serde_json::json!({
        "version": spec.version,
        "model_set": spec.model_set,
        "display_name": spec.display_name,
        "files": spec.files.iter().map(|f| serde_json::json!({
            "name": f.name, "sha256": f.sha256, "bytes": f.bytes
        })).collect::<Vec<_>>(),
    });
    std::fs::write(
        tmp.join("manifest.json"),
        serde_json::to_vec_pretty(&marker).unwrap_or_default(),
    )
    .map_err(|e| format!("写入 OCR 组件标记失败：{e}"))?;
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("打开文件失败：{e}"))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

fn hex_sha256(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn config_roundtrip_and_paths() {
        let d = tempfile::tempdir().unwrap();
        let index = d.path().join("index.bin");
        assert!(!read_config(&index).enabled);
        write_config(&index, true, false);
        assert!(read_config(&index).enabled);
        assert!(config_path(&index).ends_with("index.bin.ocr.json"));
        assert!(ocr_root(&index).ends_with("index.bin.ocr"));
    }

    #[test]
    fn extract_rejects_corrupt_entry_and_accepts_valid_zip() {
        let d = tempfile::tempdir().unwrap();
        let zip_path = d.path().join("c.zip");
        {
            let mut z = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
            z.start_file("a.bin", zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(b"hello").unwrap();
            z.finish().unwrap();
        }
        let spec = ComponentSpec {
            version: "v1".into(),
            model_set: "test".into(),
            display_name: "test".into(),
            zip_url: String::new(),
            zip_sha256: String::new(),
            zip_bytes: 0,
            files: vec![ocr::ComponentFile {
                name: "a.bin".into(),
                sha256: hex_sha256(b"hello"),
                bytes: 5,
            }],
        };
        let out = d.path().join("out");
        std::fs::create_dir(&out).unwrap();
        extract_component(&zip_path, &out, &spec).unwrap();
        assert_eq!(std::fs::read(out.join("a.bin")).unwrap(), b"hello");
        assert!(out.join("manifest.json").is_file());

        let bad = ComponentSpec {
            files: vec![ocr::ComponentFile {
                name: "a.bin".into(),
                sha256: "0".repeat(64),
                bytes: 5,
            }],
            ..spec
        };
        let out2 = d.path().join("out2");
        std::fs::create_dir(&out2).unwrap();
        assert!(extract_component(&zip_path, &out2, &bad).is_err());
    }
}
