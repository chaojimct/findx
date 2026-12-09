//! # xdoc-gpui
//!
//! GPUI 文档视图组件：把 [`xdoc_model`] 解析出来的文档模型画成 GPUI 元素树。
//!
//! 零业务依赖——不碰 IPC、搜索、会话、设置。宿主只需要提供两样东西：
//!
//! 1. [`DocTheme`]：9 个颜色（正文/次要/弱化文字、边框、卡片底、强调、命中底色/字色）。
//!    其余排版（字号、行高、缩进、表格网格尺寸）是组件自身的视觉设计，内置为常量。
//! 2. [`ImageProvider`]：内嵌图片的**解码**。FindX 的图元栅格化（EMF→PNG）、异步
//!    解码与缓存都是宿主资产，所以这里只定义三态接口，由宿主实现。
//!
//! ## 版本约束
//!
//! `gpui-kit` 精确锁在 `=0.9.1`：宿主与库必须用同一版本，否则 `Hsla` /
//! `AnyElement` / `ScrollHandle` 等类型不互通（Rust 视不同版本为不同类型）。
//!
//! ## 用法
//!
//! ```ignore
//! use xdoc_gpui::{render_docx, DocTheme};
//! use xdoc_model::docx::DocxDoc;
//!
//! let theme = DocTheme { /* 宿主配色 */ ..DocTheme::default() };
//! let elements: Vec<_> = render_docx(&doc, &hit_ranges, None, &theme, &my_images);
//! ```
//!
//! 详细边界见 `README.md`，各格式还原度边界见 `xdoc-model` 对应模块文档。

mod render;

pub use render::{
    SHEET_CELL_W, SHEET_GUTTER_W,
    render_docx, render_docx_block, render_md, render_md_block, render_pptx, render_sheet,
};

use gpui_kit::*;

/// 宿主注入的配色。只覆盖**文字与容器**颜色，排版由组件内部常量决定。
///
/// 字段挑选依据：FindX 的主题（`FindxTokens`）在被抽出的渲染器里实际只用到这 9 个，
/// 其余 token 都属于应用外壳（标题栏、搜索框、侧栏等）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DocTheme {
    /// 卡片/浮层底色（表格单元格、图片占位背景等）。
    pub surface_raised: Hsla,
    /// 主边框（表格外框）。
    pub border: Hsla,
    /// 细分隔线（表格内框、引用条）。
    pub border_soft: Hsla,
    /// 正文主色。
    pub text_primary: Hsla,
    /// 次要文字（表格副文本、图注）。
    pub text_secondary: Hsla,
    /// 弱化文字（占位提示、行号、元信息）。
    pub text_tertiary: Hsla,
    /// 强调色（链接、列表标记）。
    pub accent: Hsla,
    /// 表格选中行底色（虚拟滚动高亮当前行）。
    pub row_selected: Hsla,
    /// 命中底色。
    pub hit_bg: Hsla,
    /// 命中字色。
    pub hit_fg: Hsla,
}

impl Default for DocTheme {
    /// 中性浅色默认值：方便其他项目一行跑起来（FindX 会覆盖成自己的主题）。
    fn default() -> Self {
        Self {
            surface_raised: hsla(0.0, 0.0, 1.0, 1.0),
            border: hsla(0.0, 0.0, 0.78, 1.0),
            border_soft: hsla(0.0, 0.0, 0.88, 1.0),
            text_primary: hsla(0.0, 0.0, 0.12, 1.0),
            text_secondary: hsla(0.0, 0.0, 0.32, 1.0),
            text_tertiary: hsla(0.0, 0.0, 0.52, 1.0),
            accent: hsla(0.58, 0.72, 0.48, 1.0),
            row_selected: hsla(0.58, 0.72, 0.48, 0.12),
            hit_bg: hsla(0.13, 0.92, 0.78, 1.0),
            hit_fg: hsla(0.0, 0.0, 0.10, 1.0),
        }
    }
}

/// 内嵌图片的三态：宿主决定解码时机与缓存策略。
///
/// `Pending` 必须画**同尺寸占位**（否则长文档滚动会被大图解压卡住），
/// `Failed` 画带替代文字（alt）的占位框。
pub enum ImageState {
    /// 已解码，可直接贴图。
    Ready(std::sync::Arc<RenderImage>),
    /// 后台正在解码：当前帧画占位。
    Pending,
    /// 解码失败或超出像素预算：画占位，并保留 alt 文本。
    Failed,
}

/// 图片解码服务（由宿主实现）。
pub trait ImageProvider {
    /// 按内容指纹 `key` 取图片；同一 `key` 会被同一帧内多次查询，实现方应缓存。
    fn image(&self, key: u64, bytes: &[u8]) -> ImageState;
}

/// 什么都不解码的 provider：所有图片都显示为占位。
///
/// 给「只想快速把文档画出来」的项目用；FindX 用自己的异步解码器。
pub struct NoImages;

impl ImageProvider for NoImages {
    fn image(&self, _key: u64, _bytes: &[u8]) -> ImageState {
        ImageState::Failed
    }
}