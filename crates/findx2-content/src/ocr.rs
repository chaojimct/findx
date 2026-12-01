//! Optional OCR (optical character recognition) support.
//!
//! The engine is **not** bundled with the app. The service downloads a small,
//! hash-pinned component (`findx-ocr-v1.zip`: ONNX Runtime + PP-OCRv6 small
//! Chinese/English models) only after the user enables OCR. This module owns
//! the in-process inference used for image files and by `pdf-worker` for
//! scanned PDF pages.
//!
//! Design notes:
//! - RapidOCR (`rapidocr-core`) runs the PP-OCR det/cls/rec ONNX pipeline.
//! - ONNX Runtime is loaded dynamically from the component directory, so the
//!   base installer never carries it and a missing component cannot break
//!   file-name search or text/Office/PDF indexing.
//! - One serialized engine per process: inference is CPU-heavy, and the
//!   content builder already parallelizes IO/parsing. Serializing OCR keeps
//!   memory bounded and avoids ONNX session contention.
//! - `pdf-worker` receives `FINDX_OCR_ENABLED` / `FINDX_OCR_DIR` from the pool
//!   and calls [`init_from_env`] at startup (see `pdf_pool`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;

use parking_lot::Mutex;

use crate::{Error, Result};

/// Bump together with `ocr/component.json` when the payload changes.
pub const COMPONENT_JSON: &str = include_str!("../ocr/component.json");

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ComponentFile {
    pub name: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ComponentSpec {
    pub version: String,
    pub model_set: String,
    pub display_name: String,
    pub zip_url: String,
    pub zip_sha256: String,
    pub zip_bytes: u64,
    pub files: Vec<ComponentFile>,
}

static COMPONENT: LazyLock<ComponentSpec> = LazyLock::new(|| {
    serde_json::from_str(COMPONENT_JSON).expect("ocr/component.json 损坏（打包时生成）")
});

/// Embedded component manifest (files, hashes, download URL).
pub fn component() -> &'static ComponentSpec {
    &COMPONENT
}

/// Image extensions that become indexable only while OCR is enabled.
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "bmp", "tif", "tiff", "webp", "gif"];

/// Skip tiny icons/thumbnails (AnyTXT uses the same 8 KiB floor).
pub const IMAGE_MIN_BYTES: u64 = 8 * 1024;
/// Upper bound for a single image, independent of the text/rich limits.
pub const IMAGE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Decode guard: 50 MP RGBA is ~200 MB, already generous for a scan/photo.
pub const OCR_MAX_PIXELS: u64 = 50_000_000;

static ENABLED: AtomicBool = AtomicBool::new(false);
static MODEL_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// True when the user enabled OCR and a component directory was configured.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Point inference at an installed component directory (does not load models).
pub fn set_model_dir(dir: impl Into<PathBuf>) {
    *MODEL_DIR.lock() = Some(dir.into());
}

pub fn model_dir() -> Option<PathBuf> {
    MODEL_DIR.lock().clone()
}

/// Worker startup: inherit selection from the parent process.
///
/// `pdf_pool` sets these variables when spawning `pdf-worker`; the environment
/// is captured at spawn time, so the pool is reset when OCR settings change.
pub fn init_from_env() {
    if std::env::var("FINDX_OCR_ENABLED").as_deref() != Ok("1") {
        set_enabled(false);
        return;
    }
    let Some(dir) = std::env::var_os("FINDX_OCR_DIR") else {
        set_enabled(false);
        return;
    };
    let dir = PathBuf::from(dir);
    if component_ready(&dir).is_ok() {
        set_model_dir(dir);
        set_enabled(true);
    } else {
        set_enabled(false);
    }
}

pub fn is_image_ext(ext: &str) -> bool {
    let ext = ext.to_ascii_lowercase();
    IMAGE_EXTENSIONS.iter().any(|e| *e == ext)
}

/// Whether a path is a PDF or an image that OCR can meaningfully re-extract.
pub fn ocr_eligible_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let ext = ext.to_ascii_lowercase();
    ext == "pdf" || (enabled() && is_image_ext(&ext))
}

/// Verify that every file listed in the component manifest exists with the
/// expected size. The installer already checked SHA-256; workers do a cheap
/// structural check on every start instead of re-hashing ~50 MB each time.
pub fn component_ready(dir: &Path) -> std::result::Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("OCR 组件目录不存在：{}", dir.display()));
    }
    let local = dir.join("manifest.json");
    if !local.is_file() {
        return Err("OCR 组件未安装完整（缺少 manifest.json）".into());
    }
    for f in &COMPONENT.files {
        let p = dir.join(&f.name);
        match std::fs::metadata(&p) {
            Ok(m) if m.is_file() && m.len() == f.bytes => {}
            Ok(m) => {
                return Err(format!(
                    "OCR 组件文件大小不符：{}（{} != {}）",
                    f.name,
                    m.len(),
                    f.bytes
                ))
            }
            Err(e) => return Err(format!("OCR 组件文件缺失：{}（{e}）", f.name)),
        }
    }
    Ok(())
}

struct Engine {
    dir: PathBuf,
    ocr: rapidocr_core::RapidOcr,
    _runtime: rapidocr_core::runtime::OcrRuntime,
}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

fn build_engine(dir: &Path) -> std::result::Result<Engine, String> {
    use rapidocr_core::model::{ModelCache, ModelDownloadMode, PPOCRV6_SMALL};
    use rapidocr_core::runtime::OcrRuntime;

    component_ready(dir)?;
    let runtime = OcrRuntime::load_from(dir.join("onnxruntime.dll"))
        .map_err(|e| format!("加载 ONNX Runtime 失败：{e}"))?;
    let cache = ModelCache::new(dir);
    cache
        .ensure_model_set(&PPOCRV6_SMALL, ModelDownloadMode::Never)
        .map_err(|e| format!("OCR 模型校验失败：{e}"))?;
    let mut cfg = cache.config_for(&PPOCRV6_SMALL);
    // Background work: keep two cores for the rest of the machine.
    cfg.inference.intra_threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 2))
        .unwrap_or(2);
    let ocr = rapidocr_core::RapidOcr::new_with_runtime(cfg, &runtime)
        .map_err(|e| format!("初始化 OCR 引擎失败：{e}"))?;
    Ok(Engine {
        dir: dir.to_path_buf(),
        ocr,
        _runtime: runtime,
    })
}

fn with_engine<T>(
    f: impl FnOnce(&mut Engine) -> std::result::Result<T, String>,
) -> std::result::Result<T, String> {
    if !enabled() {
        return Err("OCR 未启用".into());
    }
    let dir = model_dir().ok_or_else(|| "OCR 组件目录未配置".to_string())?;
    let mut guard = ENGINE.lock();
    if guard.as_ref().is_none_or(|e| e.dir != dir) {
        *guard = Some(build_engine(&dir)?);
    }
    f(guard.as_mut().expect("engine just initialized"))
}

/// One recognized line with its axis-aligned box in image pixels.
#[derive(Clone, Debug)]
pub struct OcrLineBox {
    pub text: String,
    /// `[x0, y0, x1, y1]`, top-left origin, image pixel coordinates.
    pub bbox: [f32; 4],
}

/// OCR result with per-line boxes (used for image preview highlights).
#[derive(Clone, Debug)]
pub struct ImageOcr {
    pub width: u32,
    pub height: u32,
    pub lines: Vec<OcrLineBox>,
}

fn line_boxes(out: rapidocr_core::types::OcrOutput) -> Vec<OcrLineBox> {
    let mut lines = Vec::with_capacity(out.lines.len());
    for line in out.lines {
        let text = line.text.trim().to_string();
        if text.is_empty() {
            continue;
        }
        let (mut x0, mut y0) = (f32::INFINITY, f32::INFINITY);
        let (mut x1, mut y1) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
        for p in line.bbox.points {
            x0 = x0.min(p[0]);
            y0 = y0.min(p[1]);
            x1 = x1.max(p[0]);
            y1 = y1.max(p[1]);
        }
        if x1 > x0 && y1 > y0 {
            lines.push(OcrLineBox {
                text,
                bbox: [x0, y0, x1, y1],
            });
        }
    }
    lines
}

/// Approximate horizontal fraction (0..1) of a line for a byte span.
///
/// RapidOCR returns one box per text line, not per character. For a tight
/// "matched word" highlight inside a line we split the line box by character
/// widths: CJK/full-width chars are uniform, ASCII letters/digits are narrower.
/// This is exact for pure-Chinese lines and close for mixed digits/text.
pub fn char_span_fraction(text: &str, from: usize, to: usize) -> (f32, f32) {
    let from = from.min(text.len());
    let to = to.min(text.len());
    let mut total = 0.0f32;
    let mut a = 0.0f32;
    let mut b = 0.0f32;
    for (idx, c) in text.char_indices() {
        let w = char_weight(c);
        if idx < from {
            a += w;
        }
        if idx < to {
            b += w;
        }
        total += w;
    }
    if total <= 0.0 {
        (0.0, 1.0)
    } else {
        ((a / total).clamp(0.0, 1.0), (b / total).clamp(0.0, 1.0))
    }
}

fn char_weight(c: char) -> f32 {
    if c.is_whitespace() {
        0.5
    } else if c.is_ascii() {
        0.55
    } else {
        1.0
    }
}

/// Canonical indexed text for OCR lines (must match what `extract_image` stores).
pub fn join_ocr_lines(lines: &[OcrLineBox]) -> String {
    let mut text = String::new();
    for line in lines {
        let t = line.text.trim();
        if t.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(t);
    }
    text
}

fn join_lines(out: rapidocr_core::types::OcrOutput) -> String {
    join_ocr_lines(&line_boxes(out))
}

/// OCR an already decoded RGB image (used for rendered PDF pages).
pub fn ocr_rgb(image: &image::RgbImage) -> std::result::Result<String, String> {
    with_engine(|e| {
        let out = e
            .ocr
            .run_image(image)
            .map_err(|err| format!("OCR 识别失败：{err}"))?;
        Ok(join_lines(out))
    })
}

/// OCR an already decoded RGBA buffer (rendered PDF page).
///
/// pdfium renders BGRA/RGBA depending on config; `as_rgba_bytes` normalizes to
/// RGBA, and this helper drops alpha before inference.
pub fn ocr_rgba(width: u32, height: u32, rgba: &[u8]) -> std::result::Result<String, String> {
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "位图尺寸溢出".to_string())?;
    if width == 0 || height == 0 || rgba.len() < pixels.saturating_mul(4) {
        return Err("位图数据不完整".into());
    }
    let mut rgb = Vec::with_capacity(pixels * 3);
    for px in rgba.chunks_exact(4).take(pixels) {
        rgb.extend_from_slice(&px[..3]);
    }
    let img =
        image::RgbImage::from_raw(width, height, rgb).ok_or_else(|| "位图构造失败".to_string())?;
    ocr_rgb(&img)
}

/// OCR an image and keep per-line pixel boxes (preview highlight positioning).
pub fn ocr_image_boxes(path: &Path) -> Result<ImageOcr> {
    let (mut width, mut height) = image::image_dimensions(path).unwrap_or((0, 0));
    if width as u64 * height as u64 > OCR_MAX_PIXELS {
        return Err(Error::Extract(
            path.display().to_string(),
            format!("图片分辨率过大（{width}x{height}），跳过 OCR"),
        ));
    }
    let out = with_engine(|e| {
        let out = e
            .ocr
            .run_path(path)
            .map_err(|err| format!("OCR 识别失败：{err}"))?;
        Ok(out)
    })
    .map_err(|e| Error::Extract(path.display().to_string(), e))?;
    let lines = line_boxes(out);
    if lines.is_empty() {
        return Err(Error::Extract(
            path.display().to_string(),
            "OCR 未识别到文字".into(),
        ));
    }
    if width == 0 || height == 0 {
        width = lines
            .iter()
            .map(|l| l.bbox[2].ceil() as u32)
            .max()
            .unwrap_or(1)
            .max(1);
        height = lines
            .iter()
            .map(|l| l.bbox[3].ceil() as u32)
            .max()
            .unwrap_or(1)
            .max(1);
    }
    Ok(ImageOcr {
        width,
        height,
        lines,
    })
}

/// OCR image bytes already in memory (images embedded in docx/pptx/xlsx).
///
/// This is the same inference path as `ocr_image`, but it avoids materializing a
/// temp file for every `word/media/*` part.
pub fn ocr_bytes(bytes: &[u8]) -> Result<String> {
    let img = image::load_from_memory(bytes)
        .map_err(|e| Error::Extract("<embedded image>".into(), format!("图片解码失败: {e}")))?;
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err(Error::Extract(
            "<embedded image>".into(),
            "图片尺寸无效".into(),
        ));
    }
    if w as u64 * h as u64 > OCR_MAX_PIXELS {
        return Err(Error::Extract(
            "<embedded image>".into(),
            format!("图片分辨率过大（{w}x{h}），跳过 OCR"),
        ));
    }
    let text = ocr_rgb(&img.to_rgb8()).map_err(|e| Error::Extract("<embedded image>".into(), e))?;
    if text.trim().is_empty() {
        return Err(Error::Extract(
            "<embedded image>".into(),
            "OCR 未识别到文字".into(),
        ));
    }
    Ok(text)
}

/// OCR an image file (png/jpeg/bmp/tiff/webp/gif).
pub fn ocr_image(path: &Path) -> Result<String> {
    if let Ok((w, h)) = image::image_dimensions(path) {
        if w as u64 * h as u64 > OCR_MAX_PIXELS {
            return Err(Error::Extract(
                path.display().to_string(),
                format!("图片分辨率过大（{w}x{h}），跳过 OCR"),
            ));
        }
    }
    let text = with_engine(|e| {
        let out = e
            .ocr
            .run_path(path)
            .map_err(|err| format!("OCR 识别失败：{err}"))?;
        Ok(join_lines(out))
    })
    .map_err(|e| Error::Extract(path.display().to_string(), e))?;
    if text.trim().is_empty() {
        return Err(Error::Extract(
            path.display().to_string(),
            "OCR 未识别到文字".into(),
        ));
    }
    Ok(text)
}

/// Drop the loaded sessions (component update/removal, pool reset).
pub fn reset_engine() {
    *ENGINE.lock() = None;
}

/// Load ONNX Runtime and the models once, so installation can verify the
/// component end-to-end before reporting "ready".
pub fn warm_up() -> std::result::Result<(), String> {
    with_engine(|_| Ok(()))
}

/// True when the engine has been initialized in this process.
pub fn engine_loaded() -> bool {
    ENGINE.lock().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_component_manifest_is_consistent() {
        let c = component();
        assert_eq!(c.version, "v1");
        assert!(
            !c.zip_sha256.is_empty(),
            "run scripts/pack-ocr-component.py"
        );
        assert!(c.zip_bytes > 0);
        assert!(c.files.len() >= 6);
        assert!(c.files.iter().any(|f| f.name == "onnxruntime.dll"));
        assert!(c.files.iter().any(|f| f.name == "PP-OCRv6_rec_small.onnx"));
        for f in &c.files {
            assert_eq!(f.sha256.len(), 64, "{}", f.name);
            assert!(f.bytes > 0, "{}", f.name);
        }
    }

    #[test]
    fn char_span_fraction_locates_a_word_inside_a_line() {
        let t = "增值税电子发票";
        let a = t.find("电子").unwrap();
        let b = a + "电子发票".len();
        let (x0, x1) = char_span_fraction(t, a, b);
        assert!((x0 - 3.0 / 7.0).abs() < 0.001, "{x0}");
        assert!((x1 - 1.0).abs() < 0.001, "{x1}");

        let t = "发票号码 778899";
        let a = t.find("778899").unwrap();
        let b = a + 6;
        let (x0, x1) = char_span_fraction(t, a, b);
        assert!(x0 > 0.5 && x0 < 0.7, "{x0}");
        assert!((x1 - 1.0).abs() < 0.001, "{x1}");
    }

    #[test]
    fn image_extensions_are_recognised_and_gated() {
        set_enabled(false);
        assert!(is_image_ext("PNG"));
        assert!(is_image_ext("jpeg"));
        assert!(!is_image_ext("pdf"));
        assert!(!ocr_eligible_path(Path::new("a.png")));
        set_enabled(true);
        assert!(ocr_eligible_path(Path::new("a.png")));
        assert!(ocr_eligible_path(Path::new("a.PDF")));
        assert!(!ocr_eligible_path(Path::new("a.txt")));
        set_enabled(false);
    }

    /// Manual component test:
    /// `FINDX_OCR_DIR=target/ocr-component/v1 FINDX_OCR_TEST_FILE=... \
    ///  cargo test -p findx2-content live_ocr -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_ocr_extracts_env_file() {
        let dir = std::env::var("FINDX_OCR_DIR").expect("FINDX_OCR_DIR");
        let file = std::env::var("FINDX_OCR_TEST_FILE").expect("FINDX_OCR_TEST_FILE");
        set_model_dir(dir);
        set_enabled(true);
        let text = crate::extract::extract_text(Path::new(&file)).expect("extract");
        println!("OCR TEXT:\n{}", text.text);
        assert!(!text.text.trim().is_empty());
        set_enabled(false);
    }
}
