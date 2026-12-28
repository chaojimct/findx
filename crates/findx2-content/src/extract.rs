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

/// 内容抽取体积上限口径。
///
/// `FindxDefault` 保持 FindX 自己的历史口径（纯文本/代码 64MB，富文档 512MB）；
/// `WinShun` 对齐本机 WinShun 0.99.27 的 `WinShun.ini [Content]` 默认值：
/// 通用 2MB / 代码 1MB / 数据 2MB / 文档 50MB。用于同机同语料对标验收；
/// 分类按扩展名近似映射 WinShun 的四档（PDF/Office 等归文档，源码归代码，
/// json/xml/csv/yaml 等归数据，txt/md 等归通用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SizeLimitProfile {
    FindxDefault = 0,
    WinShun = 1,
}

static SIZE_LIMIT_PROFILE: AtomicU8 = AtomicU8::new(SizeLimitProfile::FindxDefault as u8);

pub fn set_size_limit_profile(profile: SizeLimitProfile) {
    SIZE_LIMIT_PROFILE.store(profile as u8, Ordering::Relaxed);
}

pub fn size_limit_profile() -> SizeLimitProfile {
    if SIZE_LIMIT_PROFILE.load(Ordering::Relaxed) == SizeLimitProfile::WinShun as u8 {
        SizeLimitProfile::WinShun
    } else {
        SizeLimitProfile::FindxDefault
    }
}

pub const WINSHUN_GENERAL_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub const WINSHUN_CODE_MAX_BYTES: u64 = 1 * 1024 * 1024;
pub const WINSHUN_DATA_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub const WINSHUN_DOCUMENT_MAX_BYTES: u64 = 50 * 1024 * 1024;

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
        "docx" | "docm" | "dotx" | "dotm" | "xlsx" | "xlsm" | "xltx" | "xltm" | "xls" | "xlsb"
        | "ods" | "odt" | "odp" | "otp" | "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm"
        | "doc" | "ppt" | "rtf" | "msg" => INDEX_OFFICE,
        _ => INDEX_TEXT,
    }
}

/// 富格式走专用抽取器（不是整文件读入后分词）。
pub fn is_rich_ext(ext: &str) -> bool {
    matches!(
        ext,
        "docx"
            | "docm"
            | "dotx"
            | "dotm"
            | "xlsx"
            | "xlsm"
            | "xltx"
            | "xltm"
            | "xls"
            | "xlsb"
            | "ods"
            | "odt"
            | "odp"
            | "otp"
            | "pptx"
            | "pptm"
            | "potx"
            | "potm"
            | "ppsx"
            | "ppsm"
            | "doc"
            | "ppt"
            | "rtf"
            | "msg"
            | "pdf"
    )
}

/// 运行时覆盖：纯文本单文件上限（MB），0 = 用内置默认值。
/// GUI 设置里的「单文件上限（MB）」随构建请求传进来（service 进程内生效）。
static MAX_TEXT_MB_OVERRIDE: AtomicU64 = AtomicU64::new(0);

pub fn set_max_text_mb(mb: u64) {
    MAX_TEXT_MB_OVERRIDE.store(mb, Ordering::Relaxed);
}


/// 单文档**入库文本**上限（字节）的运行时覆盖；0 = 用内置默认值。
///
/// 与 `max_text_bytes()` 语义不同：那个是「文件超过就不索引」的**拒绝**线，
/// 这个是「只索引前 N 字节」的**截断**线。后者才是构建速度的关键 ——
/// 实测 361,476 个候选（15.08 GB）里，1,564 个 >1MB 的大文件（0.4%）
/// 占了 10.23 GB（67.8%）的字节量，而全文检索的价值集中在文档前部；
/// 入库文本截到 1MB 后，分词/写倒排的工作量降到约三分之一。
static INDEXED_TEXT_CAP: AtomicU64 = AtomicU64::new(0);

/// 单文档入库文本上限的**安全网**（不是常规截断）。
///
/// 默认与文件拒绝线一致（64 MiB），即正常情况**不截断** —— 大文件由
/// 「大文件低速通道」延后完整收录，不牺牲搜索完整性。
/// 保留这个上限只为挡住病态输入（例如被误判为文本的 200 MB 转储）。
///
/// 历史教训：曾把默认设成 1 MiB 换取构建速度，虽然快了 2.9 倍，
/// 但等于让 1,564 个大文件只索引前 1 MB —— 用户搜不到文档后半段，
/// 而且没有任何提示。这不可接受；现在靠分流（见 `content_index.rs`
/// 的大小文件双通道）解决速度，而不是牺牲覆盖率。
pub const DEFAULT_INDEXED_TEXT_BYTES: u64 = 64 * 1024 * 1024;

pub fn set_indexed_text_cap(bytes: u64) {
    INDEXED_TEXT_CAP.store(bytes, Ordering::Relaxed);
}

/// 当前生效的单文档入库文本上限（字节）。
///
/// 优先级：运行时 `set_indexed_text_cap` > 环境变量 `FINDX_INDEXED_TEXT_MB`
/// > 默认 1 MiB。环境变量首次调用读一次（每个文档都要问，不能每次 getenv）。
pub fn indexed_text_cap() -> u64 {
    static ENV_CAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let explicit = INDEXED_TEXT_CAP.load(Ordering::Relaxed);
    if explicit != 0 {
        return explicit;
    }
    *ENV_CAP.get_or_init(|| {
        std::env::var("FINDX_INDEXED_TEXT_MB")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|mb| *mb > 0)
            .map(|mb| mb.saturating_mul(1024 * 1024))
            .unwrap_or(DEFAULT_INDEXED_TEXT_BYTES)
    })
}

/// 按字符边界把文本截到至多 `cap` 字节（不劈开多字节字符）。
pub fn truncate_text(text: &str, cap: u64) -> &str {
    if text.len() as u64 <= cap {
        return text;
    }
    let mut end = cap as usize;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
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
    max_bytes_for_ext_with_profile(ext, size_limit_profile())
}

/// 按指定口径取扩展名体积上限（无全局状态，便于单测与同口径基准）。
pub fn max_bytes_for_ext_with_profile(ext: &str, profile: SizeLimitProfile) -> u64 {
    if profile == SizeLimitProfile::WinShun {
        if is_rich_ext(ext) {
            return WINSHUN_DOCUMENT_MAX_BYTES;
        }
        if is_winshun_code_ext(ext) {
            return WINSHUN_CODE_MAX_BYTES;
        }
        if is_winshun_data_ext(ext) {
            return WINSHUN_DATA_MAX_BYTES;
        }
        return WINSHUN_GENERAL_MAX_BYTES;
    }
    if is_rich_ext(ext) {
        MAX_RICH_BYTES
    } else {
        max_text_bytes()
    }
}

fn is_winshun_code_ext(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" | "jsx" | "tsx" | "css" | "scss"
            | "less" | "sass" | "py" | "pyi" | "go" | "java" | "kt" | "kts" | "c" | "h" | "hpp"
            | "hxx" | "cpp" | "cc" | "cxx" | "cs" | "swift" | "rb" | "php" | "lua" | "r" | "pl"
            | "pm" | "sh" | "bash" | "zsh" | "fish" | "ps1" | "psm1" | "psd1" | "bat" | "cmd"
            | "sql" | "vue" | "svelte" | "astro" | "html" | "htm" | "xhtml" | "gradle" | "cmake"
            | "make" | "mk" | "ninja" | "proto" | "thrift" | "graphql" | "gql" | "tex" | "bib"
            | "rst" | "adoc" | "org" | "vim" | "el" | "ex" | "exs" | "erl" | "hrl" | "hs" | "ml"
            | "mli" | "fs" | "fsx" | "dart" | "scala" | "groovy" | "jl" | "nim" | "zig" | "v"
            | "sv" | "vhd" | "tcl" | "awk" | "sed" | "diff" | "patch" | "gitignore"
            | "gitattributes" | "gitmodules" | "editorconfig" | "dockerignore" | "npmignore"
    )
}

fn is_winshun_data_ext(ext: &str) -> bool {
    matches!(
        ext,
        "json" | "json5" | "xml" | "yaml" | "yml" | "toml" | "csv" | "tsv" | "ini" | "cfg"
            | "env" | "properties" | "lock" | "log"
    )
}

/// 小写字节文件名对应的体积上限（规划热循环用，无分配）。
/// 语义与 `lower_name_supported` 的切分一致：无点/点在首位视作无扩展名。
pub fn max_bytes_for_lower_name(lower: &[u8]) -> u64 {
    max_bytes_for_lower_name_with_profile(lower, size_limit_profile())
}

pub fn max_bytes_for_lower_name_with_profile(lower: &[u8], profile: SizeLimitProfile) -> u64 {
    match lower.iter().rposition(|&b| b == b'.') {
        None | Some(0) => max_bytes_for_ext_with_profile("", profile),
        Some(i) => {
            let ext = std::str::from_utf8(&lower[i + 1..]).unwrap_or("");
            max_bytes_for_ext_with_profile(ext, profile)
        }
    }
}

/// M0 支持的扩展名（小写，无点）：纯文本 + 常见代码/配置文件。
/// 二进制（exe/dll/zip/7z）、富格式（pdf/docx/xlsx/pptx）走 M1 专用抽取器。
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    // 纯文本
    "txt",
    "md",
    "markdown",
    "csv",
    "log",
    "ini",
    "cfg",
    "env",
    "properties",
    "text",
    // M1 富格式（专用抽取器，见 office.rs）
    "docx",
    "docm",
    "dotx",
    "dotm",
    "xlsx",
    "xlsm",
    "xltx",
    "xltm",
    "xls",
    "xlsb",
    "ods",
    "odt",
    "odp",
    "otp",
    "pptx",
    "pptm",
    "potx",
    "potm",
    "ppsx",
    "ppsm",
    "pdf",
    // 老格式 / 邮件 / RTF：走系统 IFilter（ifilter_pool，worker 进程隔离）
    "doc",
    "ppt",
    "msg",
    "rtf",
    // 代码
    "rs",
    "toml",
    "json",
    "json5",
    "xml",
    "html",
    "htm",
    "xhtml",
    "js",
    "mjs",
    "cjs",
    "ts",
    "mts",
    "cts",
    "jsx",
    "tsx",
    "css",
    "scss",
    "less",
    "sass",
    "py",
    "pyi",
    "go",
    "java",
    "kt",
    "kts",
    "c",
    "h",
    "hpp",
    "hxx",
    "cpp",
    "cc",
    "cxx",
    "cs",
    "swift",
    "rb",
    "php",
    "lua",
    "r",
    "pl",
    "pm",
    "sh",
    "bash",
    "zsh",
    "fish",
    "ps1",
    "psm1",
    "psd1",
    "bat",
    "cmd",
    "sql",
    "vue",
    "svelte",
    "astro",
    "yaml",
    "yml",
    "lock",
    "gitignore",
    "gitattributes",
    "gitmodules",
    "editorconfig",
    "dockerignore",
    "npmignore",
    "gradle",
    "cmake",
    "make",
    "mk",
    "ninja",
    "proto",
    "thrift",
    "graphql",
    "gql",
    "tex",
    "bib",
    "rst",
    "adoc",
    "org",
    "vim",
    "el",
    "ex",
    "exs",
    "erl",
    "hrl",
    "hs",
    "ml",
    "mli",
    "fs",
    "fsx",
    "dart",
    "scala",
    "groovy",
    "jl",
    "nim",
    "zig",
    "v",
    "sv",
    "vhd",
    "tcl",
    "awk",
    "sed",
    "diff",
    "patch",
];

/// 无扩展名的已知文本文件（小写全名匹配）。
pub const TEXT_BASENAMES: &[&str] = &[
    "makefile",
    "dockerfile",
    "license",
    "licence",
    "authors",
    "changelog",
    "readme",
    "notice",
    "cmakelists.txt",
];

#[derive(Debug, Default, Clone)]
pub struct ExtractMeta {
    pub facts: crate::facts::DocFacts,
    pub props: crate::facts::DocProps,
    pub flags: crate::facts::ContentFlags,
    pub ocr_images: u32,
    pub ocr_chars: u32,
}

pub struct ExtractedText {
    /// 分词用正文（已解码）。
    pub text: String,
    /// 抽取字节数（解码前），用于 bench 体积比统计。
    pub raw_bytes: u64,
    /// 文档事实/属性/隐藏内容/OCR 统计；失败/纯文本时为空。
    pub meta: ExtractMeta,
}

fn finish(path: &Path, ext: &str, text: String, raw_bytes: u64, ocr: (u32, u32)) -> ExtractedText {
    // Plain text/code has no package facts; avoid an extra open per file.
    let facts = if is_rich_ext(ext) {
        crate::facts::probe(path, ext)
    } else {
        crate::facts::DocFacts::default()
    };
    let (props, flags) = crate::facts::props_and_flags(path, ext);
    ExtractedText {
        text,
        raw_bytes,
        meta: ExtractMeta {
            facts,
            props,
            flags,
            ocr_images: ocr.0,
            ocr_chars: ocr.1,
        },
    }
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
/// 路径分类结果（纯 CPU，不碰磁盘）。
struct PathClass {
    limit: u64,
    is_image: bool,
}

/// 「这个路径是否在全文索引范围内」的纯 CPU 判定：扩展名白名单、OCR 开关、
/// 索引类型开关、大小上限。所有需要磁盘的判定（是不是文件、多大、什么属性）
/// 留给调用方——因为索引里这些信息本来就有，不必再 stat 一次。
fn classify(path: &Path) -> Option<PathClass> {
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
    Some(PathClass { limit, is_image })
}

/// 用索引里已知的 `size` / `attrs` 判定是否抽取，**不做 stat**。
///
/// 为什么要它：`should_extract` 唯一的目的就是拿文件大小和属性，但在冷盘上
/// `metadata()` 实测 **13–18ms/次**（要读 MFT 记录），全量构建 10 万篇就是
/// 1800s 线程累计时间，占线程总时间的 42%。而索引的 `FileEntry` 本来就带着
/// `size` 和 `attrs`（都来自 USN 记录），语义等价。
///
/// `size == 0` 时退回 stat：可能真是空文件，也可能是老索引没回填——不能凭 0
/// 判定「空」就把文件漏掉（用户明确要求小文件必须收）。
///
/// 索引里的 `attrs` 只保留了 Windows `FileAttributes` 的低 8 位
/// （`FileEntry::pack_attrs_from_windows_file`），`RECALL_ON_DATA_ACCESS`(0x400000) /
/// `OFFLINE`(0x1000) 这类高位属性**不在里面**，不能直接拿来判云占位。能看出的唯一线索是
/// `ATTR_REPARSE`（原始属性 0x400 重解析点：OneDrive / WPS 云的按需文件都是重解析点）：
/// 命中就走实测 stat，用真实属性（`should_extract` 里的 OFFLINE|RECALL 判定）把云占位
/// 在抽取前计为跳过——既不 `File::open` 撞上「云文件提供程序未运行」的 IO 失败，也不冒
/// 触发整文件下载的险；已下载到本地的云文件、普通符号链接实测无云端位，照常抽取。
pub fn should_extract_known(path: &Path, size: u64, attrs: u32) -> Option<u64> {
    if size == 0 {
        return should_extract(path);
    }
    let c = classify(path)?;
    #[cfg(windows)]
    {
        // 旧注释里「attrs & 0x400000 直接拒」的写法从未生效（低 8 位里没有这个位），
        // 已删除；改判 ATTR_REPARSE 后走 stat 实测（见上）。
        if attrs & findx2_core::FileEntry::ATTR_REPARSE != 0 {
            return should_extract(path);
        }
    }
    if size > c.limit {
        return None;
    }
    if c.is_image && size < crate::ocr::IMAGE_MIN_BYTES {
        return None;
    }
    Some(size)
}

pub fn should_extract(path: &Path) -> Option<u64> {
    let c = classify(path)?;
    let meta = std::fs::metadata(path).ok()?;
    let too_small = c.is_image && meta.len() < crate::ocr::IMAGE_MIN_BYTES;
    if !meta.is_file() || meta.len() > c.limit || meta.len() == 0 || too_small {
        return None;
    }
    // 云占位文件（OneDrive/WPS 云随用随下）：读一次触发整文件下载，
    // 构建期绝不能碰。只认属性（本次 stat 已拿到，无额外 syscall），不读内容。
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
        const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x400000;
        if meta.file_attributes() & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
            != 0
        {
            return None;
        }
    }
    Some(meta.len())
}

/// Merge OCR text from embedded Office images. If the normal text extraction
/// failed because a doc is image-only, OCR text still makes it searchable.
fn with_embedded_ocr(
    path: &Path,
    prefixes: &[&str],
    text: Result<String>,
) -> Result<(String, u32, u32)> {
    let (ocr, n) = crate::office_media::ocr_zip_media(
        path,
        prefixes,
        &crate::office_media::MediaLimits::default(),
    );
    let ocr_chars = ocr.chars().count() as u32;
    match text {
        Ok(mut t) => {
            if !ocr.trim().is_empty() {
                if t.trim().is_empty() {
                    t = ocr;
                } else {
                    t.push_str("\n[图片文字]\n");
                    t.push_str(&ocr);
                }
            }
            Ok((t, n, ocr_chars))
        }
        Err(e) => {
            if !ocr.trim().is_empty() {
                Ok((ocr, n, ocr_chars))
            } else {
                Err(e)
            }
        }
    }
}

pub fn extract_text(path: &Path) -> Result<ExtractedText> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    // A single damaged document must not take down a rayon extraction worker.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        extract_text_inner(path, None)
    }));
    match result {
        Ok(Ok(t)) => Ok(t),
        Ok(Err(e)) => sniff_retry(path, &ext, e),
        Err(_) => {
            // Still try a sniffed alternative: a mislabeled file can also panic
            // the nominal extractor while another reader handles it.
            sniff_retry(
                path,
                &ext,
                Error::Extract(path.display().to_string(), "extractor panic".into()),
            )
        }
    }
}

/// 这个扩展名的抽取器是否吃「调用方句柄」：PDF → pdfium worker，Office → office worker，
/// 两者都在子进程里 `DuplicateHandle` 后自己读，省掉按路径二次 open。
///
/// 不吃句柄的：纯文本/图片（本来就整读字节）、.doc/.ppt/.rtf（IFilter 走 COM 按路径开）、
/// .msg（先嗅探再分流）。给它们句柄只会白占一个文件对象。
pub fn supports_file_handle(ext: &str) -> bool {
    matches!(
        ext,
        "pdf"
            | "docx"
            | "docm"
            | "dotx"
            | "dotm"
            | "xlsx"
            | "xlsm"
            | "xltx"
            | "xltm"
            | "xls"
            | "xlsb"
            | "ods"
            | "odt"
            | "odp"
            | "otp"
            | "pptx"
            | "pptm"
            | "potx"
            | "potm"
            | "ppsx"
            | "ppsm"
    )
}

/// 带句柄的抽取入口：调用方已经把文件打开（构建期的顺序预热本来就要打开一次），
/// 这里把同一个句柄交给抽取器，避免「预热一次 open + worker 再 open 一次」。
///
/// PDF 与 Office(docx/xlsx/pptx/odf) 都走 worker 进程，都能靠 `DuplicateHandle`
/// 收句柄后自己读；纯文本/图片/IFilter(.doc/.ppt/.rtf) 不吃句柄——纯文本本来整读
/// 字节、IFilter 走 COM 按路径打开，句柄在这两类上没有价值，直接关掉走原路径。
pub fn extract_text_with_file(path: &Path, file: Option<std::fs::File>) -> Result<ExtractedText> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    // 预热已把整个文件顺序读到 EOF，读位置停在末尾；worker 侧必须从 0 开始读。
    let file = file.map(|mut f| {
        use std::io::Seek;
        let _ = f.seek(std::io::SeekFrom::Start(0));
        f
    });
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        extract_text_inner(path, file)
    }));
    match result {
        Ok(Ok(t)) => Ok(t),
        Ok(Err(e)) => sniff_retry(path, &ext, e),
        Err(_) => sniff_retry(
            path,
            &ext,
            Error::Extract(path.display().to_string(), "extractor panic".into()),
        ),
    }
}

fn extract_text_inner(
    path: &Path,
    file: Option<std::fs::File>,
) -> Result<ExtractedText> {
    let mut file = file;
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
        let chars = text.chars().count() as u32;
        return Ok(finish(path, &ext, text, raw_bytes, (1, chars)));
    }
    // M1 富格式走专用抽取器。`file` 若有值，是构建侧预热时已打开的句柄，
    // 直接交给 worker，省掉它按路径再 open 一次（冷盘 30 ms/篇）。
    match ext.as_str() {
        "docx" | "docm" | "dotx" | "dotm" => {
            let (text, n, c) = with_embedded_ocr(
                path,
                &["word/media/"],
                crate::office_pool::extract_handle(path, &ext, file.take()),
            )?;
            let raw = text.len() as u64;
            return Ok(finish(path, &ext, text, raw, (n, c)));
        }
        "xlsx" | "xlsm" | "xltx" | "xltm" | "xls" | "xlsb" | "ods" => {
            let (text, n, c) = with_embedded_ocr(
                path,
                &["xl/media/"],
                crate::office_pool::extract_handle(path, &ext, file.take()),
            )?;
            let raw = text.len() as u64;
            return Ok(finish(path, &ext, text, raw, (n, c)));
        }
        "odt" | "odp" | "otp" => {
            let text = crate::office_pool::extract_handle(path, &ext, file.take())?;
            let raw = text.len() as u64;
            return Ok(finish(path, &ext, text, raw, (0, 0)));
        }
        "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm" => {
            let (text, n, c) = with_embedded_ocr(
                path,
                &["ppt/media/"],
                crate::office_pool::extract_handle(path, &ext, file.take()),
            )?;
            let raw = text.len() as u64;
            return Ok(finish(path, &ext, text, raw, (n, c)));
        }
        "pdf" => {
            let text = crate::office::extract_pdf_with_file(path, file.take())?;
            let raw = text.len() as u64;
            return Ok(finish(path, &ext, text, raw, (0, 0)));
        }
        "doc" | "ppt" | "rtf" => {
            let text = crate::ifilter_pool::extract(path)?;
            let raw = text.len() as u64;
            return Ok(finish(path, &ext, text, raw, (0, 0)));
        }
        "msg" => {
            // .msg 有两种：Outlook 二进制邮件，以及 Tcl/系统里的纯文本消息目录。
            // 文本目录 IFilter 不认识（会直接失败），先嗅探再分流。
            if is_probably_text(path) {
                return extract_plain(path);
            }
            let text = crate::ifilter_pool::extract(path)?;
            let raw = text.len() as u64;
            return Ok(finish(path, &ext, text, raw, (0, 0)));
        }
        _ => {}
    }
    extract_plain(path)
}

/// 头 4KB 无 NUL 视为文本（Tcl .msg / 误标扩展名的文件）。
fn sniff_retry(path: &Path, ext: &str, original: Error) -> Result<ExtractedText> {
    use std::io::Read;
    const OLE: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    let Ok(mut f) = std::fs::File::open(path) else {
        return Err(original);
    };
    let mut head = [0u8; 8];
    let n = f.read(&mut head).unwrap_or(0);
    let head = &head[..n];

    if head.starts_with(b"PK") {
        for candidate in ["docx", "xlsx", "pptx"] {
            if candidate == ext {
                continue;
            }
            let r = match candidate {
                _ => with_embedded_ocr(
                    path,
                    match candidate {
                        "docx" => &["word/media/"][..],
                        "xlsx" => &["xl/media/"][..],
                        _ => &["ppt/media/"][..],
                    },
                    crate::office_pool::extract(path, candidate),
                ),
            };
            if let Ok((text, ocr_n, ocr_c)) = r {
                let raw = text.len() as u64;
                return Ok(finish(path, candidate, text, raw, (ocr_n, ocr_c)));
            }
        }
    } else if head.starts_with(b"%PDF") && ext != "pdf" {
        if let Ok(text) = crate::office::extract_pdf(path) {
            let raw = text.len() as u64;
            return Ok(finish(path, "pdf", text, raw, (0, 0)));
        }
    } else if head == OLE && !matches!(ext, "doc" | "xls" | "ppt" | "msg") {
        if let Ok(text) = crate::ifilter_pool::extract(path) {
            let raw = text.len() as u64;
            return Ok(finish(path, "doc", text, raw, (0, 0)));
        }
    } else if head.starts_with(b"{\\rtf") && ext != "rtf" {
        if let Ok(text) = crate::ifilter_pool::extract(path) {
            let raw = text.len() as u64;
            return Ok(finish(path, "rtf", text, raw, (0, 0)));
        }
    }
    Err(original)
}

fn is_probably_text(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 4096];
    let n = f.read(&mut buf).unwrap_or(0);
    !buf[..n].contains(&0)
}

/// W4/W5：对已读入内存的纯文本/代码字节直接解码抽取（bulk 直读与指纹去重共用）。
/// 仅用于纯文本类（非富格式/非图片）；语义与 `extract_plain` 一致（三级解码 + 入库上限截断）。
pub fn extract_text_from_bytes(path: &Path, bytes: &[u8]) -> Result<ExtractedText> {
    let cap = indexed_text_cap().min(max_text_bytes()) as usize;
    let raw = &bytes[..bytes.len().min(cap)];
    let (text, _) = decode_best_effort(raw);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    Ok(finish(path, &ext, text, raw.len() as u64, (0, 0)))
}

/// 纯文本/代码路径：整读 → UTF-8 / GB18030 / lossy 三级解码。
fn extract_plain(path: &Path) -> Result<ExtractedText> {
    // 只读到「入库文本上限」，不整读大文件：
    // 40MB 的日志/转储整份读进来只为了索引前 1MB，纯属浪费 IO。
    // 文件超过拒绝线（`max_text_bytes`）由 `should_extract` 用 stat 先挡掉，
    // 走到这里的一定在上限内；这里再用 take 兜一层，避免极端情况下整读。
    let cap = indexed_text_cap().min(max_text_bytes()) as usize;
    let f = std::fs::File::open(path).map_err(|e| Error::Io(path.display().to_string(), e))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    plain_from_reader(f, path, &ext, cap)
}

/// 在已打开的句柄上读纯文本（不再有任何路径解析）。
fn plain_from_reader<R: std::io::Read>(
    r: R,
    path: &Path,
    ext: &str,
    cap: usize,
) -> Result<ExtractedText> {
    use std::io::Read;
    let mut raw = Vec::new();
    r.take(cap as u64)
        .read_to_end(&mut raw)
        .map_err(|e| Error::Io(path.display().to_string(), e))?;
    let (text, _) = decode_best_effort(&raw);
    Ok(finish(path, ext, text, raw.len() as u64, (0, 0)))
}

/// UTF-8 → GB18030 → lossy 三级解码（中文盘存量 GBK 文本可搜是 M0 验收项之一）。
fn decode_best_effort(raw: &[u8]) -> (String, &'static str) {
    if let Some(rest) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return (String::from_utf8_lossy(rest).into_owned(), "utf-8-bom");
    }
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        return (decode_utf16(rest, true), "utf-16le");
    }
    if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        return (decode_utf16(rest, false), "utf-16be");
    }
    if let Some(le) = sniff_utf16_without_bom(raw) {
        return (
            decode_utf16(raw, le),
            if le { "utf-16le" } else { "utf-16be" },
        );
    }
    if let Ok(s) = std::str::from_utf8(raw) {
        return (s.to_owned(), "utf-8");
    }
    let (cow, _, had_errors) = encoding_rs::GB18030.decode(raw);
    if !had_errors {
        return (cow.into_owned(), "gb18030");
    }
    (String::from_utf8_lossy(raw).into_owned(), "lossy")
}

fn decode_utf16(raw: &[u8], le: bool) -> String {
    let mut units = Vec::with_capacity(raw.len() / 2);
    for c in raw.chunks_exact(2) {
        units.push(if le {
            u16::from_le_bytes([c[0], c[1]])
        } else {
            u16::from_be_bytes([c[0], c[1]])
        });
    }
    String::from_utf16_lossy(&units)
}

/// 无 BOM 的 UTF-16 启发式：ASCII 范围文本会有大量 0 高字节/低字节，
/// 按奇偶位置统计（与 ApexDesk 的 encoding::detect 同一思路）。
fn sniff_utf16_without_bom(raw: &[u8]) -> Option<bool> {
    let head = &raw[..raw.len().min(4096) & !1];
    if head.len() < 4 {
        return None;
    }
    let pairs = head.len() / 2;
    let odd = head
        .chunks_exact(2)
        .filter(|c| c[1] == 0 && c[0] != 0)
        .count();
    let even = head
        .chunks_exact(2)
        .filter(|c| c[0] == 0 && c[1] != 0)
        .count();
    if odd * 10 >= pairs * 3 && even * 10 < pairs {
        return Some(true);
    }
    if even * 10 >= pairs * 3 && odd * 10 < pairs {
        return Some(false);
    }
    None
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

    #[test]
    fn winshun_size_profile_matches_ini_limits() {
        let p = SizeLimitProfile::WinShun;
        assert_eq!(max_bytes_for_ext_with_profile("pdf", p), 50 * 1024 * 1024);
        assert_eq!(max_bytes_for_ext_with_profile("docx", p), 50 * 1024 * 1024);
        assert_eq!(max_bytes_for_ext_with_profile("rs", p), 1024 * 1024);
        assert_eq!(max_bytes_for_ext_with_profile("py", p), 1024 * 1024);
        assert_eq!(max_bytes_for_ext_with_profile("json", p), 2 * 1024 * 1024);
        assert_eq!(max_bytes_for_ext_with_profile("csv", p), 2 * 1024 * 1024);
        assert_eq!(max_bytes_for_ext_with_profile("txt", p), 2 * 1024 * 1024);
        assert_eq!(max_bytes_for_ext_with_profile("md", p), 2 * 1024 * 1024);
        // 默认口径不受 WinShun 常量影响。
        assert_eq!(
            max_bytes_for_ext_with_profile("pdf", SizeLimitProfile::FindxDefault),
            MAX_RICH_BYTES
        );
        assert_eq!(
            max_bytes_for_ext_with_profile("rs", SizeLimitProfile::FindxDefault),
            MAX_EXTRACT_BYTES
        );
        // 规划热循环同一套判定（含无扩展名文件）。
        assert_eq!(
            max_bytes_for_lower_name_with_profile(b"report.pdf", p),
            WINSHUN_DOCUMENT_MAX_BYTES
        );
        assert_eq!(
            max_bytes_for_lower_name_with_profile(b"main.rs", p),
            WINSHUN_CODE_MAX_BYTES
        );
        assert_eq!(
            max_bytes_for_lower_name_with_profile(b"data.json", p),
            WINSHUN_DATA_MAX_BYTES
        );
        assert_eq!(
            max_bytes_for_lower_name_with_profile(b"readme", p),
            WINSHUN_GENERAL_MAX_BYTES
        );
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
        assert!(
            should_extract(&docx).is_some(),
            "65MB docx should be indexed"
        );
    }

    #[test]
    fn office_format_aliases_are_supported() {
        for ext in [
            "docm", "dotx", "dotm", "xlsm", "xltx", "xltm", "xlsb", "ods", "pptm", "potx", "potm",
            "ppsx", "ppsm",
        ] {
            assert!(
                SUPPORTED_EXTENSIONS.contains(&ext),
                "{ext} should be supported"
            );
            assert_eq!(kind_of_ext(ext), INDEX_OFFICE, "{ext}");
        }
    }

    #[test]
    fn utf16_bom_and_without_bom_decode() {
        let text = "全文搜索 hello";
        let le: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let be: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();

        let mut le_bom = vec![0xFF, 0xFE];
        le_bom.extend_from_slice(&le);
        let mut be_bom = vec![0xFE, 0xFF];
        be_bom.extend_from_slice(&be);

        assert_eq!(decode_best_effort(&le_bom).0, text);
        assert_eq!(decode_best_effort(&be_bom).0, text);
        assert_eq!(decode_best_effort(&le).0, text);
        assert_eq!(decode_best_effort(&be).0, text);
    }

    #[test]
    fn utf8_bom_is_stripped() {
        let mut raw = vec![0xEF, 0xBB, 0xBF];
        raw.extend_from_slice("中文".as_bytes());
        assert_eq!(decode_best_effort(&raw).0, "中文");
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

    /// 索引 attrs 带 ATTR_REPARSE（重解析点：云占位 / 符号链接）时不能凭索引 size/attrs
    /// 直接放行，必须走实测 stat：路径不存在 → 跳过；真实本地文件 → 照常抽取。
    /// （索引里 attrs 只有 Windows 属性低 8 位，RECALL/OFFLINE 高位位不在里面，
    /// ATTR_REPARSE 是规划/抽取前唯一能看出「可能是云占位」的线索。）
    #[test]
    fn reparse_candidates_fall_back_to_real_stat() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("local.txt");
        std::fs::write(&real, b"hello reparse fallback").unwrap();
        let missing = dir.path().join("gone.txt");
        // 普通条目：只凭索引 size 放行，不 stat。
        assert_eq!(should_extract_known(&missing, 16, 0), Some(16));
        // 重解析点实测回退只在 Windows 生效（ATTR_REPARSE 语义属于 Windows 属性）。
        #[cfg(windows)]
        {
            let rep = findx2_core::FileEntry::ATTR_REPARSE;
            // 重解析点 + 文件真实存在：实测后按真实大小放行（不是索引里的旧 size 16）。
            assert_eq!(should_extract_known(&real, 16, rep), Some(22));
            // 重解析点 + 路径已不存在：跳过（证明没有直接采信索引 size）。
            assert_eq!(should_extract_known(&missing, 16, rep), None);
        }
        #[cfg(not(windows))]
        let _ = &real;
    }
}
#[cfg(test)]
mod cap_tests {
    use super::*;

    /// 默认入库上限 4 MiB：实测 1MB 与 4MB 构建耗时几乎相同（14.8s vs 14.2s），
    /// 但 4MB 只截断 609 个文件（0.2%），1MB 会截断 1,564 个（0.4%）——
    /// 用同样的时间换更完整的搜索深度。16MB 才开始明显变慢（+34%）。
    #[test]
    /// 默认上限 = 64 MiB，与文件拒绝线一致，即**常规情况不截断**。
    /// 大文件靠「大文件低速通道」延后完整收录（见 service/content_index.rs 的双通道），
    /// 不靠牺牲覆盖率换速度。
    /// 历史教训：曾把默认设成 1 MiB，构建确实快 2.9 倍，但 1,564 个大文件
    /// 只索引前 1 MB 且无任何提示 —— 搜索完整性不可接受，已撤销。
    #[test]
    fn default_indexed_cap_is_unlimited_in_practice() {
        assert_eq!(indexed_text_cap(), 64 * 1024 * 1024);
    }

    /// 截断必须落在字符边界上，不能劈开多字节字符（否则倒排里出现替换符）。
    #[test]
    fn truncate_respects_char_boundary() {
        let s = "中文abc"; // 「中」占 3 字节
        assert_eq!(truncate_text(s, 1), "");   // 1 落在「中」中间 → 退到 0
        assert_eq!(truncate_text(s, 2), "");
        assert_eq!(truncate_text(s, 3), "中"); // 正好边界
        assert_eq!(truncate_text(s, 4), "中");
        assert_eq!(truncate_text(s, 6), "中文");
        assert_eq!(truncate_text(s, 100), s);  // 未超限原样返回
    }

    /// 超长纯文本只读前 N 字节：不再整读大文件（40MB 日志只读 1MB）。
    #[test]
    fn plain_extract_reads_only_cap() {
        let dir = std::env::temp_dir().join("findx-cap-test");
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("big.log");
        let big = "A".repeat(3 * 1024 * 1024);
        std::fs::write(&f, &big).unwrap();
        let got = extract_plain(&f).expect("extract");
        assert!(
            got.raw_bytes <= indexed_text_cap(),
            "只应读入 {} 字节，实际 {}",
            indexed_text_cap(),
            got.raw_bytes
        );
        assert!(got.text.len() <= indexed_text_cap() as usize);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
