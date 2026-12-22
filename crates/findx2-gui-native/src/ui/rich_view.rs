//! 薄壳：GPUI 文档渲染器已抽到 `xdoc-gpui`（零业务依赖、可被其他 FindX 复用）。
//!
//! 这里只做两件**宿主侧**的事，样式/布局代码已经完全不在本仓库 GUI 里了：
//!
//! 1. `FindxTokens` → [`DocTheme`]：把主题的 10 个颜色字段映射成库的配色。
//! 2. `async_image` → [`ImageProvider`]：图片解码/缓存/图元栅格化是宿主资产
//!    （FindX 有异步解码器和 Windows EMF 光栅化），所以由宿主实现。
//!
//! 对外保留简单包装（`tokens: &FindxTokens` 入参），调用点统一走这里；
//! pptx / xlsx 直接复用 `xdoc-gpui` 的版式渲染与渐进虚拟滚动实现。

use std::ops::Range;
use std::rc::Rc;

use gpui_kit::{AnyElement, App, ScrollHandle, UniformListScrollHandle, Window};

use crate::theme::FindxTokens;
use xdoc_gpui::{DocTheme, ImageProvider, ImageState};

/// 把 FindX 主题映射成渲染器配色。
///
/// 只有这 10 个字段参与文档绘制；其余 token（标题栏/搜索框/侧栏…）属于应用外壳。
fn doc_theme(tokens: &FindxTokens) -> DocTheme {
    DocTheme {
        surface_raised: tokens.surface_raised,
        border: tokens.border,
        border_soft: tokens.border_soft,
        text_primary: tokens.text_primary,
        text_secondary: tokens.text_secondary,
        text_tertiary: tokens.text_tertiary,
        accent: tokens.accent,
        hit_bg: tokens.hit_bg,
        hit_fg: tokens.hit_fg,
        row_selected: tokens.row_selected,
    }
}

/// 宿主的图片解码器：转发到 `ui::async_image`（异步解码 + 缓存 + 图元栅格化）。
struct FindxImages;

impl ImageProvider for FindxImages {
    fn image(&self, key: u64, bytes: &[u8]) -> ImageState {
        use crate::ui::async_image::{self, Decoded};
        match async_image::image(key, bytes) {
            Decoded::Ready(img) => ImageState::Ready(img),
            Decoded::Pending => ImageState::Pending,
            Decoded::Failed => ImageState::Failed,
        }
    }

    fn image_box(
        &self,
        key: u64,
        bytes: &[u8],
        crop: [f32; 4],
        rot_deg: f32,
        flip_h: bool,
        flip_v: bool,
    ) -> ImageState {
        use crate::ui::async_image::{self, Decoded, ImageXform};
        let xform = ImageXform {
            crop,
            rot_deg,
            flip_h,
            flip_v,
        };
        match async_image::image_with_xform(key, bytes, xform) {
            Decoded::Ready(img) => ImageState::Ready(img),
            Decoded::Pending => ImageState::Pending,
            Decoded::Failed => ImageState::Failed,
        }
    }
}

/// 渲染单个 docx 块（虚拟滚动用）。
pub fn render_docx_block(
    doc: &xdoc_model::docx::DocxDoc,
    index: usize,
    hit_ranges: &[Range<usize>],
    tokens: &FindxTokens,
) -> AnyElement {
    let theme = doc_theme(tokens);
    xdoc_gpui::render_docx_block(doc, index, hit_ranges, &theme, &FindxImages)
}

/// 渲染整篇 docx（长文请按块调用 [`render_docx_block`]）。
pub fn render_docx(
    doc: &xdoc_model::docx::DocxDoc,
    hit_ranges: &[Range<usize>],
    focus_block: Option<usize>,
    tokens: &FindxTokens,
) -> Vec<AnyElement> {
    let theme = doc_theme(tokens);
    xdoc_gpui::render_docx(doc, hit_ranges, focus_block, &theme, &FindxImages)
}

/// 渲染整篇 pptx（按预览宽度缩放，含母版/图片裁切旋转/备注块）。
pub fn render_pptx_deck(
    deck: &xdoc_model::pptx::Deck,
    hits: &[Range<usize>],
    width: f32,
    tokens: &FindxTokens,
) -> Vec<AnyElement> {
    let theme = doc_theme(tokens);
    xdoc_gpui::render_pptx_deck(deck, hits, &theme, width, &FindxImages)
}

/// 渲染单张可见幻灯片（虚拟滚动用；`visible_idx` 是可见页序号，不是 slides 下标）。
pub fn render_pptx_slide(
    deck: &xdoc_model::pptx::Deck,
    visible_idx: usize,
    hits: &[Range<usize>],
    width: f32,
    tokens: &FindxTokens,
) -> Option<AnyElement> {
    let theme = doc_theme(tokens);
    xdoc_gpui::render_pptx_slide(deck, visible_idx, hits, &theme, width, &FindxImages)
}

/// 渲染表格（渐进虚拟滚动 + 选中格 + 命中词）。
#[allow(clippy::too_many_arguments)]
pub fn render_sheet(
    book: &xdoc_model::xlsx::Workbook,
    tokens: &FindxTokens,
    selected: Option<(usize, usize)>,
    scroll: &UniformListScrollHandle,
    hscroll: &ScrollHandle,
    hit_words: &[String],
    popup_close: Option<Rc<dyn Fn(&mut App)>>,
    popup_max_h: f32,
    on_select_cell: Option<Rc<dyn Fn(usize, usize, &mut Window, &mut App)>>,
) -> AnyElement {
    let theme = doc_theme(tokens);
    xdoc_gpui::render_sheet_progressive(
        book,
        &theme,
        selected,
        scroll,
        hscroll,
        hit_words,
        popup_close,
        popup_max_h,
        on_select_cell,
    )
}

/// 渲染整篇 markdown。
pub fn render_md(
    doc: &xdoc_model::markdown::MdDoc,
    hit_ranges: &[Range<usize>],
    tokens: &FindxTokens,
) -> Vec<AnyElement> {
    let theme = doc_theme(tokens);
    xdoc_gpui::render_md(doc, hit_ranges, &theme)
}

/// 渲染单个 markdown 块。
pub fn render_md_block(
    doc: &xdoc_model::markdown::MdDoc,
    ix: usize,
    hit_ranges: &[Range<usize>],
    tokens: &FindxTokens,
) -> AnyElement {
    let theme = doc_theme(tokens);
    xdoc_gpui::render_md_block(doc, ix, hit_ranges, &theme)
}

// 布局常量仍由调用方（表格列宽/行高）使用，这里保持原路径可用。
pub use xdoc_gpui::{SHEET_CELL_W, SHEET_GUTTER_W};
