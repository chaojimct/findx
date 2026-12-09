//! 薄壳：docx 富文本块模型已抽到 `xdoc-model::docx`（零 UI 依赖）。
//!
//! 渲染仍在 `crate::ui::rich_view`：库只输出「结构 + 字节区间」，
//! 画成什么由调用方决定。
pub use xdoc_model::docx::*;