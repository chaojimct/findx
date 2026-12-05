//! 文件夹整理规则：实现在 `findx2-actions::organizer`（GUI 与 MCP 共用同一份）。
//!
//! 保留模块名是为了让 GUI 内既有调用点零改动。真正重要的收益是：
//! **GUI 的整理对话框和 AI 的 `organize_apply` 现在调同一个 `plan()`**，
//! 不可能再出现「预览是一个结果、执行是另一个结果」。

pub use findx2_actions::organizer::*;
