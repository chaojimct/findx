//! 薄壳：文档文本抽取已抽到 `xdoc-model`（零 UI 依赖，可被其他项目复用）。
//!
//! 保留本模块名是为了让 `crate::document_preview::*` 的既有调用点零改动；
//! 后续可以逐步删掉薄壳、直接 `use xdoc_model::extract`。
pub use xdoc_model::extract::*;