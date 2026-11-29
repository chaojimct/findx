//! M0 文本抽取：纯文本三件套（txt/md/csv）。设计上限见 `MAX_EXTRACT_BYTES`。
//!
//! - 编码：UTF-8 优先，失败回退 GB18030（encoding_rs），再失败走 lossy。
//! - 超限/毒文件：返回 `Error::Extract`，由调用方计数跳过，绝不 panic。

use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use crate::{Error, Result};

/// 纯文本/代码单文件上限：整文件读入内存再分词，64MB 已能覆盖日志/代码。
pub const MAX_EXTRACT_BYTES: u64 = 64 * 1024 * 1024;

/// 富格式（docx/xlsx/pptx/doc/ppt/rtf/msg/pdf）单文件上限。
/// 这类文件体积大头是图片/嵌入对象，真正要索引的文本很少（zip 流式解包、
/// PDF 按页抽）。给到 512MB，避免“几十 MB 的 Word 直接不索引”。
pub const MAX_RICH_BYTES: u64 = 512 * 1024 * 1024;

// ---- 建库“索引内容”开关：Office / PDF / 代码与文本 ----
pub const INDEX_OFFICE: u8 = 1;
pub const INDEX_PDF: u8 = 2;
pub const INDEX_TEXT: u8 = 4;
pub const INDEX_ALL: u8 = INDEX_OFFICE | INDEX_PDF | INDEX_TEXT;

static INDEX_KINDS: AtomicU8 = AtomicU8::new(INDEX_ALL);

/// 由 GUI/设置传下来的索引类型掩码（0 视为全部，避免全关后建空库）。
pub fn set_index_kinds(mask: u8) {
    INDEX_KINDS.store(if mask == 0 { INDEX_ALL } else { mask }, Ordering::Relaxed);
}

pub fn index_kinds() -> u8 {
    INDEX_KINDS.load(Ordering::Relaxed)
}

/// 扩展名 → 索引类型位。
pub fn kind_of_ext(ext: &str) -> u8 {
    match ext {
        "pdf" => INDEX_PDF,
        "docx" | "xlsx" | "xls" | "pptx" | "doc" | "ppt" | "rtf" | "msg" => INDEX_OFFICE,
        _ => INDEX_TEXT,
    }
}

/// 富格式走专用抽取器（不是整文件读入后分词）。
pub fn is_rich_ext(ext: &str) -> bool {
    matches!(
        ext,
        "docx" | "xlsx" | "xls" | "pptx" | "doc" | "ppt" | "rtf" | "msg" | "pdf"
    )
}

/// 运行时覆盖：纯文本单文件上限（MB），0 = 用内置默认值。
/// GUI 设置里的「单文件上限（MB）」随构建请求传进来（service 进程内生效）。
static MAX_TEXT_MB_OVERRIDE: AtomicU64 = AtomicU64::new(0);

pub fn set_max_text_mb(mb: u64) {
    MAX_TEXT_MB_OVERRIDE.store(mb, Ordering::Relaxed);
}

/// 当前生效的纯文本上限（字节）。
pub fn max_text_bytes() -> u64 {
    match MAX_TEXT_MB_OVERRIDE.load(Ordering::Relaxed) {
        0 => MAX_EXTRACT_BYTES,
        mb => mb.saturating_mul(1024 * 1024),
    }
}

/// 某扩展名的抽取体积上限（纯文本与富格式分开）。
pub fn max_bytes_for_ext(ext: &str) -> u64 {
    if is_rich_ext(ext) {
        MAX_RICH_BYTES
    } else {
        max_text_bytes()
    }
}

/// M0 支持的扩展名（小写，无点）：纯文本 + 常见代码/配置文件。
/// 二进制（exe/dll/zip/7z）、富格式（pdf/docx/xlsx/pptx）走 M1 专用抽取器。
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    // 纯文本
    "txt", "md", "markdown", "csv", "log", "ini", "cfg", "env", "properties", "text",
    // M1 富格式（专用抽取器，见 office.rs）
    "docx", "xlsx", "xls", "pptx", "pdf",
    // 老格式 / 邮件 / RTF：走系统 IFilter（ifilter_pool，worker 进程隔离）
    "doc", "ppt", "msg", "rtf",
    // 代码
    "rs", "toml", "json", "json5", "xml", "html", "htm", "xhtml", "js", "mjs", "cjs", "ts",
    "mts", "cts", "jsx", "tsx", "css", "scss", "less", "sass", "py", "pyi", "go", "java",
    "kt", "kts", "c", "h", "hpp", "hxx", "cpp", "cc", "cxx", "cs", "swift", "rb", "php",
    "lua", "r", "pl", "pm", "sh", "bash", "zsh", "fish", "ps1", "psm1", "psd1", "bat",
    "cmd", "sql", "vue", "svelte", "astro", "yaml", "yml", "lock", "gitignore",
    "gitattributes", "gitmodules", "editorconfig", "dockerignore", "npmignore", "gradle",
    "cmake", "make", "mk", "ninja", "proto", "thrift", "graphql", "gql", "tex", "bib",
    "rst", "adoc", "org", "vim", "el", "ex", "exs", "erl", "hrl", "hs", "ml", "mli",
    "fs", "fsx", "dart", "scala", "groovy", "jl", "nim", "zig", "v", "sv", "vhd",
    "tcl", "awk", "sed", "diff", "patch",
];

/// 无扩展名的已知文本文件（小写全名匹配）。
pub const TEXT_BASENAMES: &[&str] = &[
    "makefile", "dockerfile", "license", "licence", "authors", "changelog", "readme",
    "notice", "cmakelists.txt",
];

pub struct ExtractedText {
    /// 分词用正文（已解码）。
    pub text: String,
    /// 抽取字节数（解码前），用于 bench 体积比统计。
    pub raw_bytes: u64,
}

/// 纯内存预检：只看文件名（不 stat 不读盘），供全量规划阶段前置过滤。
/// 语义与 `should_extract` 的“扩展名/无扩展名白名单”部分一致：
/// 有扩展名查扩展名表，无扩展名查全名表。大小写不敏感。
pub fn file_name_supported(file_name: &str) -> bool {
    lower_name_supported(file_name.to_ascii_lowercase().as_bytes())
}

/// 小写字节名预检（无分配）：`file_name_supported` 的字节版，供规划热循环用
///（`IndexStore::name_lower_into` 栈缓冲直传，449 万条目零堆分配）。
/// 切分语义与 `Path::extension` 对齐：无点/点在首字符（如 `.gitignore`）→
/// 无扩展名，走全名表；尾点（`foo.`）→ 空扩展名，不在白名单。
pub fn lower_name_supported(lower: &[u8]) -> bool {
    match lower.iter().rposition(|&b| b == b'.') {
        None | Some(0) => TEXT_BASENAMES.iter().any(|b| lower == b.as_bytes()),
        Some(i) => {
            let ext = &lower[i + 1..];
            // 图片只在 OCR 启用时可索引：规划热循环直接读原子，零分配。
            if crate::ocr::IMAGE_EXTENSIONS
                .iter()
                .any(|s| ext == s.as_bytes())
            {
                return crate::ocr::enabled();
            }
            SUPPORTED_EXTENSIONS.iter().any(|s| ext == s.as_bytes())
        }
    }
}

/// 是否值得抽取：扩展名/无扩展名白名单 + 大小预检。目录/超限返回 None（跳过，非错误）。
pub fn should_extract(path: &Path) -> Option<u64> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase())
        .unwrap_or_default();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let is_image = crate::ocr::is_image_ext(&ext);
    let supported = if is_image {
        crate::ocr::enabled()
    } else {
        match path.extension().and_then(|e| e.to_str()) {
            Some(ext) => SUPPORTED_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()),
            None => TEXT_BASENAMES.iter().any(|b| *b == name),
        }
    };
    if !supported {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    let limit = if is_image {
        crate::ocr::IMAGE_MAX_BYTES
    } else {
        max_bytes_for_ext(&ext)
    };
    // 索引类型开关（Office / PDF / 代码文本）。图片归入文本类，关掉就不 OCR。
    let kind = if ext.is_empty() {
        INDEX_TEXT
    } else {
        kind_of_ext(&ext)
    };
    if index_kinds() & kind == 0 {
        return None;
    }
    let too_small = is_image && meta.len() < crate::ocr::IMAGE_MIN_BYTES;
    if !meta.is_file() || meta.len() > limit || meta.len() == 0 || too_small {
        return None;
    }
    // 云占位文件（OneDrive/WPS 云随用随下）：读一次触发整文件下载，
    // 构建期绝不能碰。只认属性（本次 stat 已拿到，无额外 syscall），不读内容。
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
        const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x400000;
        if meta.file_attributes()
            & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
            != 0
        {
            return None;
        }
    }
    Some(meta.len())
}

pub fn extract_text(path: &Path) -> Result<ExtractedText> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    // 图片：可选 OCR（组件未启用时规划阶段已过滤，这里再兜底）。
    if crate::ocr::is_image_ext(&ext) {
        if !crate::ocr::enabled() {
            return Err(Error::Extract(
                path.display().to_string(),
                "OCR 未启用，跳过图片".into(),
            ));
        }
        let text = crate::ocr::ocr_image(path)?;
        let raw_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        return Ok(ExtractedText { text, raw_bytes });
    }
    // M1 富格式走专用抽取器。
    match ext.as_str() {
        "docx" => {
            let text = crate::office::extract_docx(path)?;
            return Ok(ExtractedText {
                raw_bytes: text.len() as u64,
                text,
            });
        }
        "xlsx" | "xls" => {
            let text = crate::office::extract_sheet_book(path)?;
            return Ok(ExtractedText {
                raw_bytes: text.len() as u64,
                text,
            });
        }
        "pptx" => {
            let text = crate::office::extract_pptx(path)?;
            return Ok(ExtractedText {
                raw_bytes: text.len() as u64,
                text,
            });
        }
        "pdf" => {
            let text = crate::office::extract_pdf(path)?;
            return Ok(ExtractedText {
                raw_bytes: text.len() as u64,
                text,
            });
        }
        "doc" | "ppt" | "rtf" => {
            let text = crate::ifilter_pool::extract(path)?;
            return Ok(ExtractedText {
                raw_bytes: text.len() as u64,
                text,
            });
        }
        "msg" => {
            // .msg 有两种：Outlook 二进制邮件，以及 Tcl/系统里的纯文本消息目录。
            // 文本目录 IFilter 不认识（会直接失败），先嗅探再分流。
            if is_probably_text(path) {
                return extract_plain(path);
            }
            let text = crate::ifilter_pool::extract(path)?;
            return Ok(ExtractedText {
                raw_bytes: text.len() as u64,
                text,
            });
        }
        _ => {}
    }
    extract_plain(path)
}

/// 头 4KB 无 NUL 视为文本（Tcl .msg / 误标扩展名的文件）。
fn is_probably_text(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 4096];
    let n = f.read(&mut buf).unwrap_or(0);
    !buf[..n].contains(&0)
}

/// 纯文本/代码路径：整读 → UTF-8 / GB18030 / lossy 三级解码。
fn extract_plain(path: &Path) -> Result<ExtractedText> {
    let raw = std::fs::read(path).map_err(|e| Error::Io(path.display().to_string(), e))?;
    if raw.len() as u64 > max_text_bytes() {
        return Err(Error::Extract(
            path.display().to_string(),
            format!("超限 {}B > {}B", raw.len(), max_text_bytes()),
        ));
    }
    let (text, _) = decode_best_effort(&raw);
    Ok(ExtractedText {
        text,
        raw_bytes: raw.len() as u64,
    })
}

/// UTF-8 → GB18030 → lossy 三级解码（中文盘存量 GBK 文本可搜是 M0 验收项之一）。
fn decode_best_effort(raw: &[u8]) -> (String, &'static str) {
    if let Ok(s) = std::str::from_utf8(raw) {
        return (s.to_owned(), "utf-8");
    }
    let (cow, _, had_errors) = encoding_rs::GB18030.decode(raw);
    if !had_errors {
        return (cow.into_owned(), "gb18030");
    }
    (String::from_utf8_lossy(raw).into_owned(), "lossy")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp_file(name: &str, data: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(name);
        std::fs::File::create(&p).unwrap().write_all(data).unwrap();
        (dir, p)
    }

    #[test]
    fn utf8_roundtrip() {
        let (_d, p) = tmp_file("a.txt", "全文搜索 hello world".as_bytes());
        let e = extract_text(&p).unwrap();
        assert!(e.text.contains("全文搜索"));
    }

    #[test]
    fn gbk_fallback() {
        // "中文" 的 GBK 编码（非合法 UTF-8），验证二级解码。
        let (_d, p) = tmp_file("b.txt", &[0xD6, 0xD0, 0xCE, 0xC4]);
        let e = extract_text(&p).unwrap();
        assert_eq!(e.text, "中文");
    }

    #[test]
    fn unsupported_ext_skipped() {
        let (_d, p) = tmp_file("c.exe", b"MZ fake binary");
        assert!(should_extract(&p).is_none());
    }

    #[test]
    fn file_name_supported_matches_should_extract() {
        // 白名单内：大小写不敏感。
        assert!(file_name_supported("a.txt"));
        assert!(file_name_supported("A.TXT"));
        assert!(file_name_supported("report.DOCX"));
        assert!(file_name_supported("report.XLS"));
        assert!(file_name_supported("main.rs"));
        // 白名单外。
        assert!(!file_name_supported("c.exe"));
        assert!(!file_name_supported("driver.sys"));
        assert!(!file_name_supported("lib.dll"));
        // 无扩展名：全名表（大小写不敏感）。
        assert!(file_name_supported("Makefile"));
        assert!(file_name_supported("makefile"));
        assert!(!file_name_supported(".gitignore"));
        assert!(!file_name_supported("foo."));
        // 字节版与字符串版一致（含隐藏文件/尾点边界）。
        for name in [
            "a.txt",
            "A.TXT",
            "report.DOCX",
            "main.rs",
            "Makefile",
            ".gitignore",
            "foo.",
            "archive.tar.gz",
        ] {
            assert_eq!(
                lower_name_supported(name.to_ascii_lowercase().as_bytes()),
                file_name_supported(name),
                "{name}"
            );
        }
    }

    #[test]
    fn code_ext_supported() {
        let (_d, p) = tmp_file("d.rs", b"fn main() {}");
        assert!(should_extract(&p).is_some());
        let (_d, q) = tmp_file("Makefile", b"all:\n\techo hi\n");
        // "Makefile" 无扩展名但在白名单
        assert!(should_extract(&q).is_some());
    }

    /// 富格式（docx/pdf…）与纯文本用不同的体积上限：前者体积大头是图片，
    /// 几十 MB 的 Word 不该被 20MB 门槛直接跳过。
    #[test]
    fn rich_formats_get_larger_size_budget() {
        assert_eq!(max_bytes_for_ext("docx"), MAX_RICH_BYTES);
        assert_eq!(max_bytes_for_ext("PDF"), MAX_EXTRACT_BYTES);
        assert_eq!(max_bytes_for_ext("pdf"), MAX_RICH_BYTES);
        assert_eq!(max_bytes_for_ext("doc"), MAX_RICH_BYTES);
        assert_eq!(max_bytes_for_ext("txt"), MAX_EXTRACT_BYTES);
        assert_eq!(max_bytes_for_ext("rs"), MAX_EXTRACT_BYTES);
        assert!(MAX_RICH_BYTES > MAX_EXTRACT_BYTES);
    }

    /// 稀疏文件验证门槛：65MB 的 .txt 跳过，65MB 的 .docx 仍会抽取。
    #[test]
    fn size_threshold_is_per_extension() {
        let dir = tempfile::tempdir().unwrap();
        let txt = dir.path().join("big.txt");
        let docx = dir.path().join("big.docx");
        let n = 65 * 1024 * 1024u64;
        for p in [&txt, &docx] {
            let f = std::fs::File::create(p).unwrap();
            f.set_len(n).unwrap();
        }
        assert!(should_extract(&txt).is_none(), "65MB txt should be skipped");
        assert!(should_extract(&docx).is_some(), "65MB docx should be indexed");
    }

    #[test]
    fn index_kinds_filter_extensions() {
        assert_eq!(kind_of_ext("docx"), INDEX_OFFICE);
        assert_eq!(kind_of_ext("pdf"), INDEX_PDF);
        assert_eq!(kind_of_ext("rs"), INDEX_TEXT);
        // 关掉 PDF：pdf 不再计划，docx/rd 仍计划。
        set_index_kinds(INDEX_OFFICE | INDEX_TEXT);
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("a.pdf");
        let docx = dir.path().join("a.docx");
        let txt = dir.path().join("a.txt");
        for p in [&pdf, &docx, &txt] {
            std::fs::write(p, b"x").unwrap();
        }
        assert!(should_extract(&pdf).is_none(), "pdf disabled");
        assert!(should_extract(&docx).is_some());
        assert!(should_extract(&txt).is_some());
        // 0 = 全部
        set_index_kinds(0);
        assert!(should_extract(&pdf).is_some());
        set_index_kinds(INDEX_ALL);
    }
}
