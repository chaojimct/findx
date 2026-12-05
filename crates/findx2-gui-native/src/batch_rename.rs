//! 批量重命名：实现在 `findx2-actions::batch_rename`（GUI 与 MCP 共用同一份）。
//!
//! 两阶段交换逻辑（A↔B 改名不能互相覆盖）是这里最容易出错的部分，
//! 抽到能力层后由 8 个既有测试守着，AI 调用走同一份实现。

pub use findx2_actions::batch_rename::*;
