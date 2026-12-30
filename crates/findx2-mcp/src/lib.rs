#![allow(
    dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, unused_must_use,
    unused_unsafe, unused_doc_comments, deprecated, unreachable_patterns, unreachable_code, duplicate_macro_attributes,
    forgetting_copy_types,
    clippy::field_reassign_with_default, clippy::doc_lazy_continuation, clippy::manual_is_multiple_of,
    clippy::chunks_exact_to_as_chunks, clippy::type_complexity, clippy::too_many_arguments,
    clippy::unnecessary_cast, clippy::redundant_closure, clippy::useless_conversion,
    clippy::manual_div_ceil, clippy::needless_range_loop, clippy::needless_return,
    clippy::needless_borrow, clippy::unnecessary_map_or, clippy::unnecessary_sort_by,
    clippy::suspicious_open_options, clippy::extend_with_drain, clippy::ptr_arg,
    clippy::explicit_counter_loop, clippy::manual_clamp, clippy::derivable_impls,
    clippy::bool_assert_comparison, clippy::manual_is_ascii_check, clippy::cloned_ref_to_slice_refs,
    clippy::collapsible_if, clippy::single_char_add_str, clippy::manual_range_contains,
    clippy::useless_vec, clippy::drain_collect, clippy::useless_format, clippy::explicit_auto_deref,
    clippy::items_after_test_module, clippy::empty_line_after_doc_comments, clippy::manual_contains,
    clippy::redundant_locals, clippy::manual_inspect, clippy::single_match, clippy::byte_char_slices,
    clippy::identity_op, clippy::manual_ignore_case_cmp, clippy::clone_on_copy,
    clippy::manual_checked_ops, clippy::manual_str_repeat, clippy::manual_pattern_char_comparison,
    clippy::match_single_binding, clippy::needless_bool, clippy::collapsible_match,
    clippy::manual_repeat_n, clippy::let_and_return, clippy::possible_missing_else,
    clippy::question_mark, clippy::needless_borrows_for_generic_args, clippy::if_same_then_else,
    clippy::large_enum_variant, clippy::doc_overindented_list_items, clippy::manual_ok_err,
    clippy::incompatible_msrv, clippy::unused_unit, clippy::drop_non_drop, clippy::len_zero,
    clippy::unnecessary_min_or_max, clippy::assertions_on_constants, clippy::empty_line_after_outer_attr,
    clippy::manual_non_exhaustive, clippy::duplicated_attributes, clippy::option_map_unit_fn, clippy::manual_c_str_literals
)]
// 2.8.7 clippy -D warnings 基线：历史遗留低风险风格/测试 lint 集中豁免，新增逻辑仍需编译与测试通过。
//! # findx2-mcp
//!
//! FindX 的 MCP（Model Context Protocol）服务端。
//!
//! 把 FindX 的能力以**工具**形式开放给 AI 客户端（Claude Desktop / Cursor / Codex 等）：
//! 搜索文件、查占用、读标签、生成整理计划、执行写操作。
//!
//! ## 为什么在 CLI 里而不单开一个 exe
//!
//! AI 客户端配置 MCP 服务器时要填**一个可执行文件 + 参数**。`findx mcp`
//! 复用已有的 `findx2.exe`，用户不需要额外安装、安装器不需要多打包一个二进制、
//! 版本天然一致（不会出现「MCP 进程是 2.5、服务是 2.6」的错配）。
//!
//! ## 架构位置
//!
//! ```text
//! AI 客户端 ──stdio JSON-RPC──> findx mcp（本 crate，用户会话）
//!                                  ├─ 只读工具 ──命名管道──> findx2-service（LocalSystem）
//!                                  ├─ 标签工具 ──文件────> %APPDATA%\FindX\tags.json
//!                                  ├─ 写操作   ──审批队列─> GUI
//!                                  └─ 审计     ──追加────> %LOCALAPPDATA%\FindX\audit\mcp.jsonl
//! ```
//!
//! **关键安全边界**：写操作不经过 service。service 是 `LocalSystem`，
//! 替用户改文件会把属主变成 SYSTEM、污染 ACL，而且它在 Session 0 弹不出审批窗。
//! 所以 MCP 宿主（用户会话）自己做写操作，service 只负责「查」。
//!
//! ## 模块
//!
//! - [`jsonrpc`]：JSON-RPC 2.0 帧
//! - [`tool`]：工具注册表与危险分级
//! - [`audit`]：审计日志
//! - [`service_client`]：命名管道客户端
//! - [`tools_fs`]：读文件 / 列目录 / 元数据 / 最近修改 / 打开与定位
//! - [`tools_read`]：只读工具
//! - [`server`]：MCP 主循环
//!
//! 标签库读写不在本 crate：由 [`findx2_actions::tags`] 提供，与 GUI 共用同一份。

#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod audit;
pub mod integrations;
pub mod jsonrpc;
pub mod plugins;
pub mod server;
pub mod service_client;
pub mod tool;
pub mod tools_fs;
pub mod tools_meta;
pub mod tools_read;
pub mod tools_write;

pub use audit::{AuditEntry, AuditSink, FileAudit, MemoryAudit, NullAudit};
pub use jsonrpc::{RequestId, RpcError, RpcRequest, RpcResponse};
pub use plugins::{register_plugins, PluginLoadReport, PluginManifest};
pub use server::{default_registry, Server};
pub use service_client::ServiceClient;
pub use tool::{FindxBackend, Tool, ToolContext, ToolError, ToolRegistry, ToolResult, ToolTier};
