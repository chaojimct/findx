//! # xdoc-model
//!
//! 文档格式解析与版式模型（**零 UI 依赖**，可独立复用）。
//!
//! 这一层只回答两个问题：
//!   1. 这个文件里有什么？（结构 + 样式 + 文本 + 内嵌图片字节）
//!   2. 某个查询词落在文档的哪些字节区间？（字面 / 拼音对齐）
//!
//! 渲染由调用方决定：FindX 自己用 GPUI 画，其他项目可以画成 HTML、转文本、
//! 做索引、做检索高亮——都不需要把 GUI 拖进来。
//!
//! ## 支持格式
//!
//! | 格式 | 结构化模型 | 文本抽取 |
//! |------|-----------|---------|
//! | docx / doc | ✅ 富文本块（标题/run 样式/表格/列表/图片） | ✅ |
//! | xlsx / xlsm / xls | ✅ 工作表（单元格/公式文本/合并区） | ✅ |
//! | pptx / ppt | ✅ 幻灯片（master/layout 继承、绝对坐标） | ✅ |
//! | md / markdown | ✅ 块模型 | — |
//! | csv / tsv | ✅ 表格（→ Workbook） | — |
//! | rtf | — | ✅ |
//! | pdf | — | ✅（pdfium，feature `pdf`） |
//!
//! 明确不支持：分页/文本绕排、图表/SmartArt/公式/动画、ODF、epub、邮件、
//! 压缩包内嵌（另有独立 archive 模块处理）。
//!
//! ## feature 开关
//!
//! 每个格式一个 feature，可在依赖侧裁剪：
//! ```toml
//! xdoc-model = { version = "*", default-features = false, features = ["docx", "pinyin"] }
//! ```
//! `image` / `text` / `hits` 这类基础能力不占重量级依赖，默认常开。

#[cfg(feature = "csv")]
pub mod csv;
#[cfg(feature = "docx")]
pub mod docx;
#[cfg(feature = "text")]
pub mod extract;
pub mod image;
#[cfg(feature = "markdown")]
pub mod markdown;
#[cfg(feature = "pptx")]
pub mod pptx;
pub mod text;
#[cfg(feature = "xlsx")]
pub mod xlsx;

pub use image::{image_key, is_metafile_bytes};

/// 统一入口：按扩展名解析成结构化模型。
///
/// 返回 `None` = 该扩展名没有结构化模型（或解析失败），调用方可退回
/// [`extract::load_text`] 拿纯文本；FindX 就是这样降级到「文字摘录」的。
#[cfg(any(feature = "docx", feature = "xlsx", feature = "pptx", feature = "markdown"))]
/// 统一入口：按扩展名解析成结构化模型。
///
/// 返回 `None` = 该扩展名没有结构化模型（或解析失败），调用方可退回
/// [`extract::load_text`] 拿纯文本；FindX 就是这样降级到「文字摘录」的。
///
/// 注意：`markdown` 的解析器收的是**文本**而不是路径，这里统一按路径读文件
/// 并走 [`text::decode_bytes`]（与预览/索引同一套编码判定）。
#[cfg(any(feature = "docx", feature = "xlsx", feature = "pptx", feature = "markdown"))]
pub fn parse_structured(path: &std::path::Path) -> Option<ParsedDoc> {
    let p = path.to_str()?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        #[cfg(feature = "docx")]
        "docx" => docx::parse(p).ok().map(|d| ParsedDoc::Docx(std::sync::Arc::new(d))),
        #[cfg(feature = "docx")]
        "doc" => docx::parse_legacy_doc(p)
            .ok()
            .map(|d| ParsedDoc::Docx(std::sync::Arc::new(d))),
        #[cfg(feature = "markdown")]
        "md" | "markdown" => {
            let bytes = std::fs::read(path).ok()?;
            let (body, _) = text::decode_bytes(&bytes);
            Some(ParsedDoc::Markdown(markdown::parse(&body)))
        }
        #[cfg(feature = "pptx")]
        "pptx" => pptx::parse(p)
            .ok()
            .map(|d| ParsedDoc::Pptx(std::sync::Arc::new(d))),
        #[cfg(feature = "pptx")]
        "ppt" => pptx::parse_ppt(p)
            .ok()
            .map(|d| ParsedDoc::Pptx(std::sync::Arc::new(d))),
        #[cfg(feature = "xlsx")]
        "xlsx" | "xlsm" => xlsx::parse_full(p).ok().map(ParsedDoc::Xlsx),
        #[cfg(feature = "xlsx")]
        "xls" => xlsx::parse_xls(p).ok().map(ParsedDoc::Xlsx),
        #[cfg(feature = "csv")]
        "csv" | "tsv" => csv::load(p).ok().map(|t| ParsedDoc::Xlsx(t.into_workbook())),
        _ => None,
    }
}

/// 按扩展名分派的结构化文档。
///
/// 各变体保留自己的专用模型（docx 的块、xlsx 的工作表、pptx 的幻灯片），
/// 因为它们的能力差异很大；调用方按需匹配即可，不必强行统一成「万能块」。
#[derive(Debug, Clone)]
pub enum ParsedDoc {
    #[cfg(feature = "docx")]
    Docx(std::sync::Arc<docx::DocxDoc>),
    #[cfg(feature = "markdown")]
    Markdown(markdown::MdDoc),
    #[cfg(feature = "pptx")]
    Pptx(std::sync::Arc<pptx::Deck>),
    #[cfg(feature = "xlsx")]
    Xlsx(xlsx::Workbook),
}

/// 本库能解析成结构化模型的扩展名（不含仅支持文本抽取的格式）。
#[cfg(any(feature = "docx", feature = "xlsx", feature = "pptx", feature = "markdown", feature = "csv"))]
pub fn structured_extensions() -> &'static [&'static str] {
    &[
        #[cfg(feature = "docx")]
        "docx",
        #[cfg(feature = "docx")]
        "doc",
        #[cfg(feature = "xlsx")]
        "xlsx",
        #[cfg(feature = "xlsx")]
        "xlsm",
        #[cfg(feature = "xlsx")]
        "xls",
        #[cfg(feature = "pptx")]
        "pptx",
        #[cfg(feature = "pptx")]
        "ppt",
        #[cfg(feature = "markdown")]
        "md",
        #[cfg(feature = "markdown")]
        "markdown",
        #[cfg(feature = "csv")]
        "csv",
        #[cfg(feature = "csv")]
        "tsv",
    ]
}
