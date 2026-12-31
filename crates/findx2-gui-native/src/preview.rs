//! 选中项的内容预览。文件系统 I/O 与解码只允许在后台任务中调用。
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::RenderImage;
use image::imageops::FilterType;
use image::{GenericImageView, ImageReader, RgbaImage};

use crate::search_logic::{format_size, format_time};

pub const MAX_IMAGE_BYTES: u64 = 24 * 1024 * 1024;
pub const MAX_IMAGE_EDGE: u32 = 2048;
/// 文本预览读取上限：与 service 全文通道（64MB）一致，整篇读进来，
/// 不再按 256KB / 2000 行截断（渲染侧是虚拟列表，能承受大文本）。
pub const MAX_TEXT_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_DIR_ENTRIES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewClass {
    Empty,
    Directory,
    Image,
    Text,
    /// Zip/apk/jar/epub/… listing (P1).
    Archive,
    /// Audio / video. Poster card first; a registered IPreviewHandler starts only
    /// after the user presses play.
    Media,
    Binary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewKind {
    Empty,
    Loading,
    Image,
    NativeOffice,
    Text,
    Directory,
    Archive,
    Media,
    Unsupported,
    Error,
}

#[derive(Clone, Debug)]
pub struct PreviewMeta {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub mtime: u64,
    pub is_directory: bool,
    pub kind_label: String,
}

#[derive(Clone, Debug)]
pub struct DirEntryPreview {
    pub name: String,
    pub is_dir: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct PdfMeta {
    /// Page represented by this raster, not the page merely requested by the toolbar.
    pub page: u32,
    pub count: u32,
    pub width: f32,
    pub height: f32,
}

pub struct PreviewState {
    #[cfg(windows)]
    pub native: Option<crate::office_host::NativeClient>,
    pub pdf: Option<PdfMeta>,
    /// 首屏光栅那一页的文本层（PDF 选区/复制用；扫描版为空）。
    pub pdf_text: Vec<crate::preview_worker::PdfTextLineWire>,
    /// 自渲染 PDF 页的命中框（点坐标，左上原点；与 `pdf` 同页同文件才展示）。
    pub pdf_highlights: Vec<[f32; 4]>,
    pub pdf_hl_page: Option<u32>,
    pub pdf_hl_path: Option<String>,
    /// 命中框对应的 search 代（`fetch_pdf_boxes` 请求时的 `search_gen`）：
    /// 光栅先到、框后到是常态，凭此判定“已是最新查询的框”，避免重复请求。
    pub pdf_hl_gen: Option<u64>,
    pub generation: u64,
    pub meta: Option<PreviewMeta>,
    pub kind: PreviewKind,
    pub image: Option<Arc<RenderImage>>,
    pub image_width: u32,
    pub image_height: u32,
    pub image_note: Option<String>,
    /// 图片 OCR 命中框（归一化 0..1，左上原点；按命中顺序）。
    pub image_highlights: Vec<[f32; 4]>,
    pub image_hl_path: Option<String>,
    pub image_hl_gen: Option<u64>,
    pub text: Option<String>,
    pub text_encoding: Option<String>,
    pub truncated: bool,
    pub dir_entries: Vec<DirEntryPreview>,
    pub dir_total: usize,
    /// Archive listing (P1) and selected-entry preview.
    pub archive: Option<findx2_archive::ArchiveListing>,
    pub archive_path: Option<String>,
    pub archive_selected: Option<usize>,
    /// Media card (cover + IPropertyStore metadata). Playback is a separate step.
    pub media: Option<MediaInfo>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct MediaInfo {
    pub duration: Option<String>,
    pub dimensions: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub bitrate: Option<String>,
    pub note: Option<String>,
    pub title: Option<String>,
    /// System preview handler, or in-window audio. The card shows 「播放」
    /// and nothing starts until that click.
    pub can_play: bool,
    /// Audio played inside the card. Nothing starts until 「播放」.
    pub in_app: bool,
    /// Video played on the in-window surface. Nothing starts until 「播放」.
    pub video: bool,
    pub playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    /// Host process is being created. The button stays disabled so a second
    /// click cannot spawn another player.
    pub starting: bool,
}

impl PreviewState {
    pub fn pdf_frame_matches(&self, path: &str, page: u32) -> bool {
        self.meta.as_ref().is_some_and(|m| m.path == path)
            && self.pdf.is_some_and(|pdf| pdf.page == page)
    }

    pub fn empty() -> Self {
        Self {
            #[cfg(windows)]
            native: None,
            pdf: None,
            pdf_text: Vec::new(),
            pdf_highlights: Vec::new(),
            pdf_hl_page: None,
            pdf_hl_path: None,
            pdf_hl_gen: None,
            generation: 0,
            meta: None,
            kind: PreviewKind::Empty,
            image: None,
            image_width: 0,
            image_height: 0,
            image_note: None,
            image_highlights: Vec::new(),
            image_hl_path: None,
            image_hl_gen: None,
            text: None,
            text_encoding: None,
            truncated: false,
            dir_entries: Vec::new(),
            dir_total: 0,
            archive: None,
            archive_path: None,
            archive_selected: None,
            media: None,
            message: None,
        }
    }

    pub fn loading(generation: u64, meta: PreviewMeta) -> Self {
        Self {
            #[cfg(windows)]
            native: None,
            pdf: None,
            pdf_text: Vec::new(),
            pdf_highlights: Vec::new(),
            pdf_hl_page: None,
            pdf_hl_path: None,
            pdf_hl_gen: None,
            generation,
            meta: Some(meta),
            kind: PreviewKind::Loading,
            image: None,
            image_width: 0,
            image_height: 0,
            image_note: None,
            image_highlights: Vec::new(),
            image_hl_path: None,
            image_hl_gen: None,
            text: None,
            text_encoding: None,
            truncated: false,
            dir_entries: Vec::new(),
            dir_total: 0,
            archive: None,
            archive_path: None,
            archive_selected: None,
            media: None,
            message: Some("正在加载预览…".into()),
        }
    }
}

/// Both query/selection epoch and the payload epoch must still match.
pub fn is_current_generation(current: u64, requested: u64, loaded: u64) -> bool {
    current == requested && requested == loaded
}

pub fn meta_from_hit(
    name: &str,
    path: &str,
    size: u64,
    mtime: u64,
    is_directory: bool,
) -> PreviewMeta {
    PreviewMeta {
        name: name.to_string(),
        path: path.to_string(),
        size,
        mtime,
        is_directory,
        kind_label: {
            let class = classify_path(path, is_directory);
            if class == PreviewClass::Media {
                media_class_label(path)
            } else {
                class_label(class)
            }
        },
    }
}

pub fn class_label(class: PreviewClass) -> String {
    match class {
        PreviewClass::Empty => String::new(),
        PreviewClass::Directory => "文件夹".into(),
        PreviewClass::Image => "图片".into(),
        PreviewClass::Text => "文本".into(),
        PreviewClass::Archive => "压缩包".into(),
        PreviewClass::Media => "媒体".into(),
        PreviewClass::Binary => "文件".into(),
    }
}

pub fn classify_path(path: &str, is_directory: bool) -> PreviewClass {
    if path.trim().is_empty() {
        return PreviewClass::Empty;
    }
    if is_directory {
        return PreviewClass::Directory;
    }
    if findx2_archive::is_archive_name(path) {
        return PreviewClass::Archive;
    }
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if is_image_ext(&ext) {
        PreviewClass::Image
    } else if is_text_ext(&ext) {
        PreviewClass::Text
    } else if is_media_ext(&ext) {
        PreviewClass::Media
    } else if is_known_binary_ext(&ext) {
        PreviewClass::Binary
    } else {
        // Extensionless and unknown extensions are decided from a bounded prefix.
        PreviewClass::Binary
    }
}

pub fn needs_content_sniff(ext: &str) -> bool {
    !(is_image_ext(ext) || is_text_ext(ext) || is_media_ext(ext) || is_known_binary_ext(ext))
}

pub fn is_known_binary_ext(ext: &str) -> bool {
    matches!(
        ext,
        "exe"
            | "dll"
            | "sys"
            | "msi"
            | "com"
            | "scr"
            | "ocx"
            | "cpl"
            | "drv"
            | "zip"
            | "7z"
            | "rar"
            | "tar"
            | "gz"
            | "bz2"
            | "xz"
            | "tgz"
            | "cab"
            | "iso"
            | "img"
            | "mp3"
            | "mp4"
            | "avi"
            | "mkv"
            | "mov"
            | "flac"
            | "wav"
            | "wma"
            | "wmv"
            | "aac"
            | "ogg"
            | "webm"
            | "m4a"
            | "m4v"
            | "mpg"
            | "mpeg"
            | "opus"
            | "flv"
            | "db"
            | "sqlite"
            | "sqlite3"
            | "mdb"
            | "accdb"
            | "pdf"
            | "doc"
            | "xls"
            | "ppt"
            | "docx"
            | "xlsx"
            | "pptx"
            | "rtf"
            | "ttf"
            | "otf"
            | "woff"
            | "woff2"
            | "class"
            | "pyc"
            | "o"
            | "obj"
            | "lib"
            | "so"
            | "dylib"
            | "wasm"
            | "lnk"
            | "pdb"
            | "ilk"
            | "bin"
    )
}

pub const SNIFF_BYTES: usize = 8192;

/// Empty files and readable text prefixes are text. NUL and dense control bytes are binary.
/// UTF-16 BOM is text even though it contains NUL.
pub fn sniff_text_prefix(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF])
        || bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
    {
        return true;
    }
    if looks_binary(bytes) {
        return false;
    }
    let sample = &bytes[..bytes.len().min(1024)];
    let controls = sample
        .iter()
        .filter(|b| **b < 0x20 && !matches!(**b, b'\t' | b'\n' | b'\r' | 0x0c))
        .count();
    if sample.len() >= 8 && controls * 20 > sample.len() {
        return false;
    }
    if std::str::from_utf8(sample).is_ok() {
        return true;
    }
    let (_, _, had_errors) = encoding_rs::GBK.decode(sample);
    !had_errors
}

pub fn is_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff"
    )
}

pub fn is_audio_ext(ext: &str) -> bool {
    matches!(
        ext,
        "mp3" | "wav" | "aac" | "m4a" | "wma" | "flac" | "ogg" | "opus"
    )
}

pub fn is_video_ext(ext: &str) -> bool {
    matches!(
        ext,
        "mp4" | "avi" | "wmv" | "m4v" | "mpg" | "mpeg" | "mkv" | "webm" | "mov" | "flv"
    )
}

pub fn is_media_ext(ext: &str) -> bool {
    is_audio_ext(ext) || is_video_ext(ext)
}

pub fn is_media_path(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    is_media_ext(&ext)
}

pub fn format_media_clock(ms: u64) -> String {
    let total = ms / 1000;
    let s = total % 60;
    let m = (total / 60) % 60;
    let h = total / 3600;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn media_class_label(path: &str) -> String {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if is_audio_ext(&ext) {
        "音频".into()
    } else {
        "视频".into()
    }
}

/// 缩放时保持光标下的内容不动，返回新的平移量。
///
/// 坐标系：内容中心在 center + pan + scroll，光标在 cursor。先换算出光标
/// 相对内容中心的位置，再按新旧比例反推平移，这样 PDF 页面比视口高、已经
/// 向下滚过（scroll 为负）时锚点也精确落在光标处。
pub fn zoom_anchor_pan(
    pan: f32,
    cursor: f32,
    center: f32,
    scroll: f32,
    old_scale: f32,
    new_scale: f32,
) -> f32 {
    if !(old_scale > 0.0) || !new_scale.is_finite() || !cursor.is_finite() || !center.is_finite() {
        return pan;
    }
    let k = new_scale / old_scale;
    let u = cursor - center - scroll;
    pan + (u - pan) * (1.0 - k)
}

/// 浮层 / 图片预览的键盘命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewCommand {
    Close,
    StepPrev,
    StepNext,
    ZoomIn,
    ZoomOut,
    Fit,
    Fullscreen,
    PageUp,
    PageDown,
    CopyPath,
}

/// Keystroke → preview command. Modifiers other than a bare Ctrl+C never
/// produce a preview command, so Ctrl+wheel/Ctrl+0 and text input keep their
/// normal meaning.
pub fn preview_command(
    key: &str,
    control: bool,
    alt: bool,
    platform: bool,
    function: bool,
) -> Option<PreviewCommand> {
    if control || alt || platform || function {
        return (control && !alt && !platform && !function && key == "c")
            .then_some(PreviewCommand::CopyPath);
    }
    match key {
        "escape" | "space" => Some(PreviewCommand::Close),
        "left" => Some(PreviewCommand::StepPrev),
        "right" => Some(PreviewCommand::StepNext),
        "+" | "=" | "add" => Some(PreviewCommand::ZoomIn),
        "-" | "subtract" | "_" => Some(PreviewCommand::ZoomOut),
        "0" => Some(PreviewCommand::Fit),
        "f" => Some(PreviewCommand::Fullscreen),
        "pageup" => Some(PreviewCommand::PageUp),
        "pagedown" => Some(PreviewCommand::PageDown),
        _ => None,
    }
}

/// 图片列表里上一张/下一张的目标位（循环）；空列表没有目标。
pub fn step_media_position(current: Option<usize>, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match current {
        Some(pos) if pos < len => (pos as isize + delta).rem_euclid(len as isize) as usize,
        _ if delta < 0 => len - 1,
        _ => 0,
    })
}

pub fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        "txt"
            | "md"
            | "markdown"
            | "json"
            | "jsonc"
            | "rs"
            | "toml"
            | "xml"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "py"
            | "go"
            | "java"
            | "kt"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cc"
            | "cs"
            | "sh"
            | "bash"
            | "zsh"
            | "bat"
            | "cmd"
            | "ps1"
            | "yaml"
            | "yml"
            | "ini"
            | "cfg"
            | "conf"
            | "log"
            | "csv"
            | "tsv"
            | "svg"
            | "gitignore"
            | "gitattributes"
            | "env"
            | "lock"
            | "sql"
            | "rb"
            | "php"
            | "lua"
            | "r"
            | "swift"
            | "gradle"
            | "properties"
            | "editorconfig"
            | "dockerfile"
    )
}

pub fn format_meta_line(meta: &PreviewMeta) -> String {
    let mut parts = Vec::new();
    if !meta.kind_label.is_empty() {
        parts.push(meta.kind_label.clone());
    }
    let size = crate::search_logic::format_size_known(
        meta.size,
        meta.mtime,
        meta.is_directory,
    );
    if !size.is_empty() {
        parts.push(size);
    }
    if meta.mtime != 0 {
        parts.push(format_time(meta.mtime));
    }
    parts.join("  ")
}

pub fn io_error_message(err: &std::io::Error, path: &str) -> String {
    match err.kind() {
        std::io::ErrorKind::NotFound => format!("找不到文件：{path}"),
        std::io::ErrorKind::PermissionDenied => format!("没有权限读取：{path}"),
        _ => format!("无法读取预览：{err}"),
    }
}

/// 在后台线程加载预览。不要从 UI 线程调用。
pub fn load_preview(
    generation: u64,
    name: &str,
    path: &str,
    size: u64,
    mtime: u64,
    is_directory: bool,
) -> PreviewState {
    // Sync wrapper for tests; the UI always awaits the async version.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("preview test runtime")
        .block_on(load_preview_with_options(
            generation,
            name,
            path,
            size,
            mtime,
            is_directory,
            crate::preview_worker::PdfOptions::default(),
            false,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ))
}

pub async fn load_preview_with_options(
    generation: u64,
    name: &str,
    path: &str,
    size: u64,
    mtime: u64,
    is_directory: bool,
    options: crate::preview_worker::PdfOptions,
    prefer_native: bool,
    cancel: crate::preview_worker::Cancel,
) -> PreviewState {
    let class = classify_path(path, is_directory);
    let mut state = PreviewState::loading(
        generation,
        meta_from_hit(name, path, size, mtime, is_directory),
    );
    if path.trim().is_empty() {
        state.kind = PreviewKind::Empty;
        state.message = None;
        return state;
    }
    let path_buf = PathBuf::from(path);
    let ext = path_buf
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let office = matches!(
        ext.as_str(),
        "docx" | "xlsx" | "pptx" | "rtf" | "doc" | "xls" | "ppt"
    );
    let mut native_error = None;
    if !is_directory && office && prefer_native {
        #[cfg(windows)]
        match crate::office_host::start(path, cancel.clone()) {
            Ok(client) => {
                state.native = Some(client);
                state.kind = PreviewKind::NativeOffice;
                state.message = Some("系统预览处理器，实际版式由已安装应用提供".into());
                return state;
            }
            Err(e) => native_error = Some(e),
        }
    }
    // docx/xlsx 等走系统预览处理器（IPreviewHandler）或活文档管线；
    // 不做任何内置转换（用户已明确否决 docx→PDF/图片路线）。
    // 处理器缺失时落回文字摘录。
    // PDF优先走已安装的系统预览处理器(与Office文档同一条路):
    // 处理器进程常驻、文档只解析一次、原生滚动;不再为每页起新进程、
    // 重解析全文。WinRT光栅只在没有可用处理器时兜底。
    if !is_directory && ext == "pdf" && prefer_native {
        #[cfg(windows)]
        match crate::office_host::start(path, cancel.clone()) {
            Ok(client) => {
                state.native = Some(client);
                state.kind = PreviewKind::NativeOffice;
                state.message = Some("系统预览处理器已接管，可直接滚动浏览".into());
                return state;
            }
            Err(e) => native_error = Some(e),
        }
    }
    if matches!(ext.as_str(), "doc" | "xls" | "ppt") {
        state.kind = PreviewKind::Unsupported;
        state.message = Some(native_error.unwrap_or_else(|| {
            "旧二进制 Office 格式需要可用的系统预览处理器；没有文字摘录后备".into()
        }));
        return state;
    }
    if !is_directory && crate::document_preview::supported(&ext) {
        let request = if ext == "pdf" {
            crate::preview_worker::Request::Pdf {
                path: path.to_owned(),
                page: options.page,
                edge: pdf_edge(&options),
            }
        } else {
            crate::preview_worker::Request::Text {
                path: path.to_owned(),
                ext: ext.clone(),
            }
        };
        match crate::preview_worker::run(request, cancel, crate::preview_worker::HARD_TIMEOUT).await {
            Ok(crate::preview_worker::Output::Pdf {
                png,
                count,
                width,
                height,
                lines,
            }) => match decode_image_bytes(&png, png.len() as u64) {
                Ok(image) => {
                    apply_image(&mut state, image);
                    // The raster is a derived PNG, not the source document's file size.
                    if let Some(meta) = state.meta.as_mut() {
                        meta.size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(size);
                    }
                    state.pdf = Some(PdfMeta {
                        page: options.page.min(count.saturating_sub(1)),
                        count,
                        width,
                        height,
                    });
                    state.pdf_text = lines;
                    state.image_note = Some(format!(
                        "PDF 第 {} / {count} 页",
                        options.page.min(count.saturating_sub(1)) + 1
                    ));
                }
                Err(e) => apply_error(&mut state, e),
            },
            Ok(crate::preview_worker::Output::Text(text)) => {
                state.kind = PreviewKind::Text;
                state.text = Some(if text.trim().is_empty() {
                    "未提取到文本（可能只有图片）".into()
                } else {
                    text
                });
                state.text_encoding = Some(if ext == "rtf" {
                    "RTF 文本摘录，非版式预览".into()
                } else {
                    "OOXML 文本摘录，非版式预览；不执行宏/外链/公式".into()
                });
                state.message = None;
                if let Some(reason) = native_error {
                    state.text_encoding = Some(format!(
                        "系统版式不可用：{reason}\n已降级为文字摘录（不保留完整排版）"
                    ));
                }
            }
            Err(e) => apply_error(&mut state, e),
        }
        return state;
    }
    if !is_directory && findx2_archive::is_archive_name(path) {
        match findx2_archive::list(&path_buf, 2000) {
            Ok(listing) => apply_archive(&mut state, listing, path),
            Err(err) => apply_error(&mut state, err),
        }
        return state;
    }
    match class {
        PreviewClass::Empty => {
            state.kind = PreviewKind::Empty;
            state.message = None;
        }
        PreviewClass::Directory => match load_directory(&path_buf) {
            Ok((entries, total, truncated)) => {
                state.kind = PreviewKind::Directory;
                state.dir_entries = entries;
                state.dir_total = total;
                state.truncated = truncated;
                state.message = None;
            }
            Err(err) => apply_error(&mut state, err),
        },
        PreviewClass::Archive => {
            state.kind = PreviewKind::Archive;
        }
        PreviewClass::Image => match load_image(&path_buf) {
            Ok(image) => apply_image(&mut state, image),
            Err(err) => apply_error(&mut state, err),
        },
        PreviewClass::Text => match load_text(&path_buf) {
            Ok(text) => apply_text(&mut state, text),
            Err(err) => apply_error(&mut state, err),
        },
        PreviewClass::Media => apply_media(&mut state, path, &path_buf),
        PreviewClass::Binary if needs_content_sniff(&ext) => match sniff_regular_file(&path_buf) {
            Ok(true) => match load_text(&path_buf) {
                Ok(text) => {
                    if let Some(meta) = state.meta.as_mut() {
                        meta.kind_label = "文本".into();
                    }
                    apply_text(&mut state, text);
                }
                Err(err) => apply_error(&mut state, err),
            },
            Ok(false) => {
                state.kind = PreviewKind::Unsupported;
                state.message = Some("暂不支持此格式的内容预览".into());
            }
            Err(err) => apply_error(&mut state, err),
        },
        PreviewClass::Binary => match file_len_or_size(&path_buf, size) {
            Ok(actual) => {
                if let Some(meta) = state.meta.as_mut() {
                    meta.size = actual;
                }
                state.kind = PreviewKind::Unsupported;
                state.message = Some("暂不支持此格式的内容预览".into());
            }
            Err(err) => apply_error(&mut state, err),
        },
    }
    state
}

/// 远程等外部来源预览失败时的错误态（保留名称/远端路径供标题栏展示）。
pub(crate) fn error_state(
    generation: u64,
    name: &str,
    path: &str,
    size: u64,
    mtime: u64,
    message: String,
) -> PreviewState {
    let mut state = PreviewState::loading(generation, meta_from_hit(name, path, size, mtime, false));
    state.generation = generation;
    apply_error(&mut state, message);
    state
}

fn apply_error(state: &mut PreviewState, message: String) {
    state.kind = PreviewKind::Error;
    state.message = Some(message);
    state.image = None;
    state.text = None;
    state.media = None;
    state.dir_entries.clear();
}

fn apply_archive(state: &mut PreviewState, listing: findx2_archive::ArchiveListing, path: &str) {
    if let Some(meta) = state.meta.as_mut() {
        meta.kind_label = format!("压缩包 · {}", listing.format);
    }
    state.kind = PreviewKind::Archive;
    state.archive_path = Some(path.to_string());
    state.archive = Some(listing);
    state.archive_selected = None;
    state.message = None;
}

pub(crate) fn decode_archive_image_sized(
    bytes: &[u8],
) -> Result<(Arc<RenderImage>, u32, u32), String> {
    let loaded = decode_image_bytes(bytes, bytes.len() as u64)?;
    Ok((loaded.image, loaded.width, loaded.height))
}

pub(crate) fn decode_archive_image(bytes: &[u8]) -> Result<Arc<RenderImage>, String> {
    Ok(decode_archive_image_sized(bytes)?.0)
}

fn apply_media(state: &mut PreviewState, path: &str, path_buf: &Path) {
    if let Ok(actual) = file_len_or_size(path_buf, 0) {
        if let Some(meta) = state.meta.as_mut() {
            meta.size = actual;
            meta.kind_label = media_class_label(path);
        }
    }

    // Poster first. Starting the handler here blocks the preview task for up to
    // 8 seconds and DoPreview begins playback, so arrowing through a folder
    // would spawn a player per file.
    apply_media_card(state, path, None);
    #[cfg(windows)]
    if let Some(info) = state.media.as_mut() {
        let ext = Path::new(path)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        // 音频走窗内 MediaPlayer，视频走窗内 Media Foundation。
        // 都是选中只出卡片，点「播放」才开始，不依赖系统里常常没有的 IPreviewHandler。
        info.in_app = is_audio_ext(&ext);
        info.video = is_video_ext(&ext);
        info.can_play =
            info.in_app || info.video || crate::office_host::has_preview_handler(path_buf);
    }
}

fn apply_media_card(state: &mut PreviewState, path: &str, handler_error: Option<String>) {
    let mut info = MediaInfo {
        duration: nonempty_prop(path, "duration"),
        dimensions: nonempty_prop(path, "dimensions"),
        artist: nonempty_prop(path, "artist")
            .or_else(|| nonempty_prop(path, "authors")),
        album: nonempty_prop(path, "album"),
        bitrate: nonempty_prop(path, "bitrate"),
        note: handler_error,
        ..Default::default()
    };
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if is_video_ext(&ext) {
        if let Some((w, h)) = video_display_size(path) {
            info.dimensions = Some(format!("{w} × {h}"));
        }
    }
    let mut id3_cover = None;
    if is_audio_ext(&ext) {
        let tags = crate::id3::read_path(path);
        if info.artist.is_none() {
            info.artist = tags.artist;
        }
        if info.album.is_none() {
            info.album = tags.album;
        }
        info.title = tags.title;
        id3_cover = tags.cover;
    }
    if let Some((w, h, rgba)) = crate::property_columns::read_thumbnail_rgba(path, 512) {
        if let Ok(loaded) = render_image_from_rgba(w, h, rgba) {
            state.image = Some(loaded);
            state.image_width = w;
            state.image_height = h;
        }
    }
    if state.image.is_none() {
        if let Some(bytes) = id3_cover {
            if let Ok(loaded) = decode_image_bytes(&bytes, bytes.len() as u64) {
                state.image_width = loaded.width;
                state.image_height = loaded.height;
                state.image = Some(loaded.image);
            }
        }
    }
    // Drop a completely empty note so the card stays clean when no handler was expected.
    if info.note.as_ref().is_some_and(|s| s.is_empty()) {
        info.note = None;
    }
    state.kind = PreviewKind::Media;
    state.media = Some(info);
    state.message = None;
}

/// 显示用的视频宽高。横着存的手机视频会带 90/270 度，这里换成看见的方向。
fn video_display_size(path: &str) -> Option<(u32, u32)> {
    let width: u32 = nonempty_prop(path, "frame_width")?.trim().parse().ok()?;
    let height: u32 = nonempty_prop(path, "frame_height")?.trim().parse().ok()?;
    if width < 16 || height < 16 {
        return None;
    }
    let angle: u32 = nonempty_prop(path, "video_orientation")
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0);
    if angle == 90 || angle == 270 {
        Some((height, width))
    } else {
        Some((width, height))
    }
}

fn nonempty_prop(path: &str, id: &str) -> Option<String> {
    crate::property_columns::read(path, id).filter(|s| !s.trim().is_empty())
}

pub(crate) fn render_image_from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Result<Arc<RenderImage>, String> {
    if width == 0 || height == 0 {
        return Err("无效封面尺寸".into());
    }
    let expected = width as usize * height as usize * 4;
    if rgba.len() != expected {
        return Err("封面像素长度不匹配".into());
    }
    let image = RgbaImage::from_raw(width, height, rgba).ok_or("无法构造封面图像")?;
    // decode_image_bytes swaps R and B for RenderImage; these bytes are already RGBA
    // after property_columns::read_thumbnail_rgba. RenderImage / gpui also wants BGRA?
    // decode_image_bytes does swap 0,2 on RGBA from the image crate to feed RenderImage,
    // so match that here.
    let mut bgra = image;
    for pixel in bgra.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let frame = image::Frame::new(bgra);
    Ok(Arc::new(RenderImage::new(vec![frame])))
}

fn apply_image(state: &mut PreviewState, loaded: LoadedImage) {

    if let Some(meta) = state.meta.as_mut() {
        meta.size = loaded.file_len;
    }
    state.kind = PreviewKind::Image;
    state.image = Some(loaded.image);
    state.image_width = loaded.width;
    state.image_height = loaded.height;
    state.image_note = loaded.note;
    state.image_highlights.clear();
    state.image_hl_path = None;
    state.image_hl_gen = None;
    state.message = None;
}

fn apply_text(state: &mut PreviewState, loaded: LoadedText) {
    if let Some(meta) = state.meta.as_mut() {
        meta.size = loaded.file_len;
    }
    state.kind = PreviewKind::Text;
    state.text = Some(loaded.text);
    state.text_encoding = Some(loaded.encoding);
    state.truncated = loaded.truncated;
    state.message = None;
}

fn file_len_or_size(path: &Path, fallback: u64) -> Result<u64, String> {
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(err) if fallback > 0 && err.kind() != std::io::ErrorKind::NotFound => Ok(fallback),
        Err(err) => Err(io_error_message(&err, &path.display().to_string())),
    }
}

pub(crate) struct LoadedImage {
    image: Arc<RenderImage>,
    width: u32,
    height: u32,
    file_len: u64,
    note: Option<String>,
}

fn load_image(path: &Path) -> Result<LoadedImage, String> {
    let display = path.display().to_string();
    let meta = fs::metadata(path).map_err(|err| io_error_message(&err, &display))?;
    if !meta.is_file() {
        return Err(format!("不是可预览的图片文件：{display}"));
    }
    let file_len = meta.len();
    if file_len > MAX_IMAGE_BYTES {
        let mb = file_len as f64 / (1024.0 * 1024.0);
        return Err(format!(
            "图片过大（{mb:.1} MB），已跳过内容预览，以免占用过多内存。"
        ));
    }
    let bytes = fs::read(path).map_err(|err| io_error_message(&err, &display))?;
    decode_image_bytes(&bytes, file_len)
}

pub(crate) fn decode_image_bytes(bytes: &[u8], file_len: u64) -> Result<LoadedImage, String> {
    let reader = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| format!("无法识别图片格式：{err}"))?;
    let mut decoded = reader
        .decode()
        .map_err(|err| format!("无法解码图片：{err}"))?;
    let (orig_w, orig_h) = decoded.dimensions();
    if orig_w == 0 || orig_h == 0 {
        return Err("图片尺寸无效".into());
    }
    let mut note = None;
    if orig_w.max(orig_h) > MAX_IMAGE_EDGE {
        decoded = decoded.resize(MAX_IMAGE_EDGE, MAX_IMAGE_EDGE, FilterType::Triangle);
        note = Some(format!("已缩小显示（原图 {orig_w}×{orig_h}）"));
    }
    let (width, height) = decoded.dimensions();
    let mut rgba: RgbaImage = decoded.into_rgba8();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    let image = Arc::new(RenderImage::new(vec![frame]));
    Ok(LoadedImage {
        image,
        width,
        height,
        file_len,
        note,
    })
}

/// 解码一页 PDF 光栅 PNG（连续页流按需渲染用；`LoadImage` 字段私有，给个口子）。
pub(crate) fn decode_page_png(bytes: &[u8]) -> Result<Arc<RenderImage>, String> {
    let loaded = decode_image_bytes(bytes, bytes.len() as u64)?;
    Ok(loaded.image)
}

/// 首屏页（`request_preview` 那一次）的光栅长边：与连续页流的档位无关，
/// 记录该页图的 edge 用，避免首屏页立刻被判「档位不够」再渲染一遍。
pub(crate) fn pdf_edge(options: &crate::preview_worker::PdfOptions) -> u32 {
    if options.fit_width {
        1600
    } else {
        (1600. * options.zoom).clamp(400., 3072.) as u32
    }
}

struct LoadedText {
    text: String,
    encoding: String,
    truncated: bool,
    file_len: u64,
}

fn sniff_regular_file(path: &Path) -> Result<bool, String> {
    let display = path.display().to_string();
    let link = fs::symlink_metadata(path).map_err(|err| io_error_message(&err, &display))?;
    let meta = if link.file_type().is_symlink() {
        let target = fs::metadata(path).map_err(|err| io_error_message(&err, &display))?;
        if !target.is_file() {
            return Err(format!("无法预览此链接目标：{display}"));
        }
        target
    } else if link.is_file() {
        link
    } else {
        return Err(format!("不是可预览的普通文件：{display}"));
    };
    let file_len = meta.len();
    if file_len == 0 {
        return Ok(true);
    }
    let mut file = File::open(path).map_err(|err| io_error_message(&err, &display))?;
    let mut buf = vec![0u8; SNIFF_BYTES.min(file_len as usize)];
    let n = file
        .read(&mut buf)
        .map_err(|err| io_error_message(&err, &display))?;
    buf.truncate(n);
    Ok(sniff_text_prefix(&buf))
}

fn load_text(path: &Path) -> Result<LoadedText, String> {
    let display = path.display().to_string();
    let meta = fs::metadata(path).map_err(|err| io_error_message(&err, &display))?;
    if !meta.is_file() {
        return Err(format!("不是可预览的文本文件：{display}"));
    }
    let file_len = meta.len();
    let mut file = File::open(path).map_err(|err| io_error_message(&err, &display))?;
    let mut buf = Vec::new();
    let to_read = (MAX_TEXT_BYTES + 1).min(file_len as usize);
    buf.resize(to_read, 0);
    let n = file
        .read(&mut buf)
        .map_err(|err| io_error_message(&err, &display))?;
    buf.truncate(n);
    if looks_binary(&buf) {
        return Err("该文件看起来是二进制内容，暂不支持此格式的内容预览".into());
    }
    let mut truncated = file_len as usize > n;
    if !truncated {
        // If we were not at EOF for a growing file, still check.
        if file.seek(SeekFrom::Current(0)).ok() != Some(file_len) && file_len as usize > n {
            truncated = true;
        }
    }
    let (mut text, encoding) = decode_text_bytes(&buf);
    truncated = truncated || text.len() > MAX_TEXT_BYTES;
    if text.len() > MAX_TEXT_BYTES {
        // keep a valid UTF-8 prefix
        let mut end = MAX_TEXT_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        truncated = true;
    }
    Ok(LoadedText {
        text,
        encoding: encoding.to_string(),
        truncated,
        file_len,
    })
}

pub fn looks_binary(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return false;
    }
    let sample = &bytes[..bytes.len().min(1024)];
    sample.contains(&0)
}

/// 字节 → 文本 + 编码判定（库内实现，见 `xdoc_model::text::decode_bytes`）。
pub fn decode_text_bytes(bytes: &[u8]) -> (String, &'static str) {
    xdoc_model::text::decode_bytes(bytes)
}


fn load_directory(path: &Path) -> Result<(Vec<DirEntryPreview>, usize, bool), String> {
    let display = path.display().to_string();
    let mut entries: Vec<DirEntryPreview> = Vec::new();
    let iter = fs::read_dir(path).map_err(|err| io_error_message(&err, &display))?;
    for item in iter {
        let item = match item {
            Ok(item) => item,
            Err(_) => continue,
        };
        let name = item.file_name().to_string_lossy().into_owned();
        let is_dir = item.file_type().map(|t| t.is_dir()).unwrap_or(false);
        entries.push(DirEntryPreview { name, is_dir });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let total = entries.len();
    let truncated = total > MAX_DIR_ENTRIES;
    entries.truncate(MAX_DIR_ENTRIES);
    Ok((entries, total, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn zoom_anchor_keeps_the_point_under_the_cursor() {
        // 光标在中心右侧 100px：放大 2 倍后内容中心必须左移 100px。
        assert!((zoom_anchor_pan(0.0, 600.0, 500.0, 0.0, 1.0, 2.0) + 100.0).abs() < 0.01);
        // 页面已向下滚动（offset 为负）：仍按同一内容点锚定。
        let pan = zoom_anchor_pan(0.0, 500.0, 500.0, -300.0, 1.0, 2.0);
        assert!((pan + 300.0).abs() < 0.01);
        // 校验：缩放后光标下的内容点仍是同一个 p。
        let p_before = (500.0 - 500.0 + 300.0) / 1.0;
        let p_after = (500.0 - 500.0 + 300.0 - pan) / 2.0;
        assert!((p_before - p_after).abs() < 0.01);
        // 缩小同样成立。
        let pan = zoom_anchor_pan(-40.0, 700.0, 500.0, -120.0, 2.0, 1.0);
        let p_before = (700.0 - 500.0 + 120.0 + 40.0) / 2.0;
        let p_after = (700.0 - 500.0 + 120.0 - pan) / 1.0;
        assert!((p_before - p_after).abs() < 0.01);
        // 非法输入不产生 NaN。
        assert_eq!(zoom_anchor_pan(5.0, 1.0, 1.0, 0.0, 0.0, 2.0), 5.0);
        assert_eq!(zoom_anchor_pan(5.0, f32::NAN, 1.0, 0.0, 1.0, 2.0), 5.0);
    }

    #[test]
    fn preview_commands_map_keys_and_respect_modifiers() {
        use PreviewCommand::*;
        assert_eq!(preview_command("escape", false, false, false, false), Some(Close));
        assert_eq!(preview_command("space", false, false, false, false), Some(Close));
        assert_eq!(preview_command("left", false, false, false, false), Some(StepPrev));
        assert_eq!(preview_command("right", false, false, false, false), Some(StepNext));
        assert_eq!(preview_command("=", false, false, false, false), Some(ZoomIn));
        assert_eq!(preview_command("+", false, false, false, false), Some(ZoomIn));
        assert_eq!(preview_command("-", false, false, false, false), Some(ZoomOut));
        assert_eq!(preview_command("0", false, false, false, false), Some(Fit));
        assert_eq!(preview_command("f", false, false, false, false), Some(Fullscreen));
        assert_eq!(preview_command("pageup", false, false, false, false), Some(PageUp));
        assert_eq!(preview_command("pagedown", false, false, false, false), Some(PageDown));
        assert_eq!(preview_command("c", true, false, false, false), Some(CopyPath));
        // 其它修饰键/组合不抢：文本输入、Ctrl+0、Alt+方向键维持原义。
        assert_eq!(preview_command("c", false, false, false, false), None);
        assert_eq!(preview_command("0", true, false, false, false), None);
        assert_eq!(preview_command("left", false, true, false, false), None);
        assert_eq!(preview_command("a", false, false, false, false), None);
    }

    #[test]
    fn media_step_wraps_and_handles_empty_lists() {
        assert_eq!(step_media_position(None, 0, 1), None);
        assert_eq!(step_media_position(Some(0), 0, 1), None);
        assert_eq!(step_media_position(Some(0), 3, 1), Some(1));
        assert_eq!(step_media_position(Some(2), 3, 1), Some(0));
        assert_eq!(step_media_position(Some(0), 3, -1), Some(2));
        assert_eq!(step_media_position(None, 3, 1), Some(0));
        assert_eq!(step_media_position(None, 3, -1), Some(2));
        // 越界的位置（列表刚换过）从边界重新开始。
        assert_eq!(step_media_position(Some(9), 3, 1), Some(0));
    }

    #[test]
    fn classifies_common_extensions() {
        assert_eq!(classify_path("/tmp/a.png", false), PreviewClass::Image);
        assert_eq!(classify_path("C:\\docs\\a.JPG", false), PreviewClass::Image);
        assert_eq!(classify_path("note.md", false), PreviewClass::Text);
        assert_eq!(classify_path("main.rs", false), PreviewClass::Text);
        assert_eq!(classify_path("song.mp3", false), PreviewClass::Media);
        assert_eq!(classify_path("clip.MP4", false), PreviewClass::Media);
        assert_eq!(classify_path("track.flac", false), PreviewClass::Media);
        assert_eq!(media_class_label("song.mp3"), "音频");
        assert_eq!(media_class_label("clip.mp4"), "视频");
        assert!(is_video_ext("mp4"));
        assert!(is_video_ext("mkv"));
        assert!(!is_video_ext("mp3"));
        assert!(is_media_path(r"C:\clips\a.WMV"));
        assert!(!is_media_path(r"C:\src\main.ts"));
        assert_eq!(format_media_clock(0), "0:00");
        assert_eq!(format_media_clock(5_000), "0:05");
        assert_eq!(format_media_clock(65_000), "1:05");
        assert_eq!(format_media_clock(3_725_000), "1:02:05");
        assert_eq!(classify_path("C:\\folder", true), PreviewClass::Directory);
        assert_eq!(classify_path("", false), PreviewClass::Empty);
    }

    #[test]
    fn utf8_and_gbk_text_decode() {
        assert_eq!(
            decode_text_bytes("你好".as_bytes()),
            ("你好".into(), "UTF-8")
        );
        let gbk = encoding_rs::GBK.encode("你好世界").0;
        let (text, enc) = decode_text_bytes(&gbk);
        assert_eq!(text, "你好世界");
        assert_eq!(enc, "GBK");
        let mut utf16 = vec![0xFF, 0xFE];
        for u in "Hi".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        let (text, enc) = decode_text_bytes(&utf16);
        assert_eq!(text, "Hi");
        assert_eq!(enc, "UTF-16 LE");
    }


    #[test]
    fn nul_bytes_look_binary() {
        assert!(looks_binary(b"MZ\0\0"));
        assert!(!looks_binary(b"hello text"));
        assert!(!looks_binary(&[0xFF, 0xFE, 0x61, 0x00]));
    }

    #[test]
    fn extensionless_and_unknown_text_is_sniffed_and_nul_is_rejected() {
        assert!(needs_content_sniff(""));
        assert!(needs_content_sniff("token"));
        assert!(!needs_content_sniff("png"));
        assert!(!needs_content_sniff("exe"));
        assert!(!needs_content_sniff("pdf"));
        assert!(sniff_text_prefix(b""));
        assert!(sniff_text_prefix(b"aau_token"));
        assert!(sniff_text_prefix(&[0xFF, 0xFE, b'a', 0, b'b', 0]));
        assert!(sniff_text_prefix("你好".as_bytes()));
        let gbk = encoding_rs::GBK.encode("配置文件").0;
        assert!(sniff_text_prefix(&gbk));
        assert!(!sniff_text_prefix(b"MZ\0\0binary"));
        let dir = std::env::temp_dir().join("findx-native-sniff-tests");
        let _ = fs::create_dir_all(&dir);
        let token = dir.join("aau_token");
        fs::write(&token, b"public-token").unwrap();
        let state = load_preview(1, "aau_token", &token.to_string_lossy(), 12, 0, false);
        assert_eq!(state.kind, PreviewKind::Text);
        assert_eq!(state.text.as_deref(), Some("public-token"));
        assert_eq!(state.meta.as_ref().map(|m| m.kind_label.as_str()), Some("文本"));
        let empty = dir.join("empty-file");
        fs::write(&empty, b"").unwrap();
        let state = load_preview(1, "empty-file", &empty.to_string_lossy(), 0, 0, false);
        assert_eq!(state.kind, PreviewKind::Text);
        let bin = dir.join("blob.unknown");
        fs::write(&bin, b"abc\0def").unwrap();
        let state = load_preview(1, "blob.unknown", &bin.to_string_lossy(), 7, 0, false);
        assert_eq!(state.kind, PreviewKind::Unsupported);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_text_file_respects_caps() {
        let dir = std::env::temp_dir().join("findx-native-preview-tests");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("sample.txt");
        let mut file = File::create(&path).unwrap();
        writeln!(file, "first line").unwrap();
        writeln!(file, "second line").unwrap();
        drop(file);
        let loaded = load_text(&path).unwrap();
        assert!(loaded.text.contains("first line"));
        assert_eq!(loaded.encoding, "UTF-8");
        assert!(!loaded.truncated);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn pdf_frame_identity_includes_the_rendered_page_and_path() {
        let mut state = PreviewState::loading(1, meta_from_hit("f.pdf", r"C:\f.pdf", 10, 0, false));
        state.pdf = Some(PdfMeta {
            page: 0,
            count: 3,
            width: 100.,
            height: 200.,
        });
        assert!(state.pdf_frame_matches(r"C:\f.pdf", 0));
        assert!(!state.pdf_frame_matches(r"C:\f.pdf", 1));
        assert!(!state.pdf_frame_matches(r"C:\other.pdf", 0));
    }
    #[test]
    fn tiny_png_decodes() {
        // 1x1 red PNG
        let png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x05, 0xFE,
            0xD4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        // The IDAT above may not be a perfectly valid tiny PNG depending on checksum;
        // generate one with the image crate instead if decode fails.
        let decoded = decode_image_bytes(png, png.len() as u64).or_else(|_| {
            let mut buf = Vec::new();
            image::RgbImage::from_pixel(2, 2, image::Rgb([255, 0, 0]))
                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .unwrap();
            decode_image_bytes(&buf, buf.len() as u64)
        });
        let loaded = decoded.expect("png should decode");
        assert!(loaded.width >= 1 && loaded.height >= 1);
        assert!(loaded.image.frame_count() >= 1);
    }

    #[test]
    fn directory_listing_is_capped() {
        let dir = std::env::temp_dir().join("findx-native-preview-dir-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for i in 0..8 {
            fs::write(dir.join(format!("f{i}.txt")), b"x").unwrap();
        }
        fs::create_dir(dir.join("sub")).unwrap();
        let (entries, total, truncated) = load_directory(&dir).unwrap();
        assert_eq!(total, 9);
        assert!(!truncated);
        assert!(entries.first().is_some_and(|e| e.is_dir && e.name == "sub"));
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod generation_tests {
    #[test]
    fn selection_stale_payload_is_rejected() {
        assert!(super::is_current_generation(7, 7, 7));
        assert!(!super::is_current_generation(8, 7, 7));
        assert!(!super::is_current_generation(8, 8, 7));
    }
}
