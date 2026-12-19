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
