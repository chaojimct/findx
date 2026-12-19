//! MCP 服务端主循环：stdio 传输。
//!
//! ## 生命周期
//!
//! ```text
//! AI 客户端启动 `findx mcp`
//!   → initialize        握手，返回 serverInfo + capabilities
//!   → notifications/initialized  （通知，无响应）
//!   → tools/list        列出工具
//!   → tools/call        调用工具（可多次）
//!   → EOF               客户端关闭 stdin，进程退出
//! ```
//!
//! ## 错误处理原则
//!
//! - **协议层错误**（坏 JSON、未知方法）→ JSON-RPC error 响应，进程继续。
//! - **工具错误**（参数错、服务不可达）→ `tools/call` 结果里 `isError: true`
//!   （MCP 规范做法），而不是 JSON-RPC error。这样 AI 能看到错误内容并自我纠正。
//! - **stdout 只能有 JSON-RPC 消息**。任何日志必须走 stderr，否则会破坏协议。

use crate::audit::{AuditEntry, AuditSink};
use crate::jsonrpc::{codes, RequestId, RpcError, RpcRequest, RpcResponse};
use crate::tool::{ToolContext, ToolRegistry};
use serde_json::{json, Value};
use std::io::{BufRead, Write};

/// MCP 协议版本。客户端可能请求不同版本，这里取交集。
const PROTOCOL_VERSION: &str = "2024-11-05";

/// 服务端信息。
const SERVER_NAME: &str = "findx";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// MCP 服务器。
pub struct Server {
    registry: ToolRegistry,
    backend: Box<dyn crate::tool::FindxBackend>,
    audit: Box<dyn AuditSink>,
    client_info: String,
}

impl Server {
    /// 构造服务器。
    pub fn new(
        registry: ToolRegistry,
        backend: Box<dyn crate::tool::FindxBackend>,
        audit: Box<dyn AuditSink>,
    ) -> Self {
        Self {
            registry,
            backend,
            audit,
            client_info: "unknown".into(),
        }
    }

    /// 用管道名构造（生产路径）。
    pub fn with_pipe(
        registry: ToolRegistry,
        pipe: impl Into<String>,
        audit: Box<dyn AuditSink>,
    ) -> Self {
        Self::new(
            registry,
            Box::new(crate::service_client::ServiceClient::new(pipe)),
            audit,
        )
    }

    /// 在 stdin/stdout 上跑主循环，直到 EOF。
    ///
    /// 返回处理的消息数（便于测试与日志）。
    pub fn serve_stdio(&mut self) -> std::io::Result<usize> {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        self.serve(stdin.lock(), stdout.lock())
    }

    /// 在任意读写器上跑主循环（测试用）。
    pub fn serve<R: BufRead, W: Write>(&mut self, input: R, mut output: W) -> std::io::Result<usize> {
        let mut handled = 0usize;
        for line in input.lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => break,
            };
            if line.trim().is_empty() {
                continue;
            }
            let Some(resp) = self.handle_line(&line) else {
                // 通知（无 id）不需要响应。
                continue;
            };
            // 一行一条 JSON-RPC 消息。
            serde_json::to_writer(&mut output, &resp)?;
            output.write_all(b"\n")?;
            output.flush()?;
            handled += 1;
        }
        Ok(handled)
    }

    /// 处理一行输入。返回 `None` 表示这是通知，不该响应。
    pub fn handle_line(&mut self, line: &str) -> Option<RpcResponse> {
        let req: RpcRequest = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(e) => {
                // 解析失败时没有 id 可回显，按规范回 id: null。
                return Some(RpcResponse::err(
                    None,
                    RpcError::new(codes::PARSE_ERROR, format!("JSON 解析失败: {e}")),
                ));
            }
        };
        let id = req.id.clone();
        // 通知（无 id）也要处理，但不回响应。
        let is_notification = id.is_none();
        let result = self.dispatch(&req);
        if is_notification {
            return None;
        }
        Some(match result {
            Ok(v) => RpcResponse::ok(id, v),
            Err(e) => RpcResponse::err(id, e),
        })
    }

    /// 分发方法。
    fn dispatch(&mut self, req: &RpcRequest) -> Result<Value, RpcError> {
        match req.method.as_str() {
            "initialize" => {
                // 记录客户端标识，写进审计，便于事后区分「哪个 AI 干的」。
                if let Some(params) = req.params.as_ref() {
                    if let Some(ci) = params.get("clientInfo") {
                        let name = ci.get("name").and_then(|v| v.as_str()).unwrap_or("unknown");
                        let ver = ci.get("version").and_then(|v| v.as_str()).unwrap_or("?");
                        self.client_info = format!("{name}/{ver}");
                    }
                }
                Ok(json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {
                        // 只声明 tools；不声明 resources/prompts，避免客户端期待我们没实现的东西。
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": SERVER_NAME,
                        "version": SERVER_VERSION,
                    }
                }))
            }
            "notifications/initialized" => {
                // 客户端确认初始化完成。无需动作。
                Ok(Value::Null)
            }
            "tools/list" => Ok(self.registry.list_json()),
            "tools/call" => self.call_tool(req.params.as_ref()),
            "ping" => Ok(json!({})),
            other => Err(RpcError::new(
                codes::METHOD_NOT_FOUND,
                format!("不支持的方法: {other}"),
            )),
        }
    }

    /// 执行 `tools/call`。
    fn call_tool(&mut self, params: Option<&Value>) -> Result<Value, RpcError> {
        let params = params.ok_or_else(|| {
            RpcError::new(codes::INVALID_PARAMS, "tools/call 需要 params")
        })?;
        let name = params
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "缺少 params.name"))?;
        let args = params.get("arguments").cloned().unwrap_or(json!({}));

        let Some(tool) = self.registry.get(name) else {
            return Err(RpcError::new(
                codes::METHOD_NOT_FOUND,
                format!("没有名为 {name} 的工具"),
            )
            .with_data(json!({
                "available": self.registry.all().iter().map(|t| t.name()).collect::<Vec<_>>()
            })));
        };

        let tier = tool.tier();
        let started = std::time::Instant::now();
        // 拆出 registry 与其它字段的借用，避免同时可变借用 self。
        let registry = &self.registry;
        let backend = &*self.backend;
        let audit = &*self.audit;
        let mut notifier = findx2_notify::Dispatcher::new(findx2_notify::DispatcherConfig {
            capacity: 16,
            spool_dir: findx2_notify::default_spool_dir(),
        });
        let mut ctx = ToolContext {
            backend,
            notifier: &mut notifier,
            audit,
        };
        let result = registry
            .get(name)
            .expect("just checked")
            .call(&mut ctx, &args);
        let elapsed_ms = started.elapsed().as_millis() as u64;

        // 审计：无论成败都记。这是事后追责与撤销的基础。
        let outcome = match &result {
            Ok(_) => json!({"ok": true}),
            Err(e) => json!({"ok": false, "error": e.message, "code": e.code}),
        };
        self.audit.record(&AuditEntry {
            at_ms: crate::audit::now_ms(),
            tool: name.to_string(),
            tier: match tier {
                crate::tool::ToolTier::Read => "read".to_string(),
                crate::tool::ToolTier::Plan => "plan".to_string(),
                crate::tool::ToolTier::Apply => "apply".to_string(),
            },
            args: args.clone(),
            outcome,
            elapsed_ms,
            client: self.client_info.clone(),
        });

        match result {
            Ok(v) => Ok(json!({
                "content": [{
                    "type": "text",
                    // MCP 的 content 是 text 数组；结构化数据也序列化成 JSON 文本，
                    // 这是兼容性最好的做法（客户端不保证支持 structuredContent）。
                    "text": serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()),
                }],
                "isError": false,
            })),
            Err(e) => {
                // 工具错误用 isError: true 而不是 JSON-RPC error：
                // 这样 AI 能看到错误文本并自我纠正（MCP 规范推荐做法）。
                let mut text = e.message.clone();
                if let Some(hint) = e.hint.as_deref() {
                    text.push_str("\n\n建议：");
                    text.push_str(hint);
                }
                Ok(json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": true,
                    "_meta": { "findxErrorCode": e.code },
                }))
            }
        }
    }
}

/// 构造默认工具注册表（只读 + 计划 + 写操作）。
///
/// 顺序有意义：`tools/list` 按注册顺序输出，只读工具排前面，
/// 让 AI 先看到「安全能用的」，再看到「需要审批的」。
pub fn default_registry() -> ToolRegistry {
    let mut r = ToolRegistry::new();
    // 只读（无需审批）
    r.register(Box::new(crate::tools_read::SearchFiles));
    r.register(Box::new(crate::tools_read::GetIndexStatus));
    r.register(Box::new(crate::tools_read::UsageTop));
    r.register(Box::new(crate::tools_read::DiskReport));
    r.register(Box::new(crate::tools_read::ListTags));
    // X4：文件系统查询与定位（只读/定位，不修改文件）
    r.register(Box::new(crate::tools_fs::ReadFileText));
    r.register(Box::new(crate::tools_fs::ListFolder));
    r.register(Box::new(crate::tools_fs::ListFiles));
    r.register(Box::new(crate::tools_fs::GetFileInfo));
    r.register(Box::new(crate::tools_fs::RecentFiles));
    // 计划（不改文件，无需审批）
    r.register(Box::new(crate::tools_write::OrganizePlan));
    r.register(Box::new(crate::tools_fs::OpenItem));
    r.register(Box::new(crate::tools_fs::ShowInFolder));
    // 写操作（必须审批）
    r.register(Box::new(crate::tools_write::OrganizeApply));
    r.register(Box::new(crate::tools_write::UndoOperation));
    r.register(Box::new(crate::tools_meta::TagApply));
    r.register(Box::new(crate::tools_meta::RenameApply));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::MemoryAudit;
    use crate::tool::FindxBackend;
    use serde_json::Value;

    /// 测试桩后端：可配置成功或失败，不碰任何真实 IPC。
    struct StubBackend {
        fail: bool,
    }

    impl FindxBackend for StubBackend {
        fn search(
            &self,
            _q: &str,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<findx2_ipc::SearchHitDto>, String> {
            if self.fail {
                return Err("服务未运行".into());
            }
            Ok(Vec::new())
        }
        fn status(&self) -> Result<Value, String> {
            if self.fail {
                return Err("服务未运行".into());
            }
            Ok(json!({"ready": true, "entries": 123}))
        }
        fn usage_capabilities(&self) -> Result<(u32, bool), String> {
            Ok((1, false))
        }
        fn usage_children(
            &self,
            _path: &str,
            _after: Option<u32>,
            _max_bytes: usize,
        ) -> Result<findx2_ipc::UsagePageDto, String> {
            Err("not needed in stub".into())
        }
    }

    fn server() -> Server {
        Server::new(
            default_registry(),
            Box::new(StubBackend { fail: true }),
            Box::new(MemoryAudit::new()),
        )
    }

    fn server_ok() -> Server {
        Server::new(
            default_registry(),
            Box::new(StubBackend { fail: false }),
            Box::new(MemoryAudit::new()),
        )
    }

    fn call(server: &mut Server, line: &str) -> RpcResponse {
        server.handle_line(line).expect("expected a response")
    }

    #[test]
    fn initialize_returns_protocol_and_server_info() {
        let mut s = server();
        let r = call(
            &mut s,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"claude","version":"1.2"}}}"#,
        );
        let result = r.result.expect("result");
        assert_eq!(result["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(result["serverInfo"]["name"], "findx");
        assert!(result["capabilities"]["tools"].is_object());
    }

    #[test]
    fn initialize_records_client_for_audit() {
        let mut s = server();
        let _ = call(
            &mut s,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"cursor","version":"0.9"}}}"#,
        );
        assert_eq!(s.client_info, "cursor/0.9");
    }

    #[test]
    fn tools_list_returns_all_registered() {
        let mut s = server();
        let r = call(&mut s, r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
        let tools = r.result.expect("result")["tools"]
            .as_array()
            .cloned()
            .expect("tools array");
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
            .collect();
        assert!(names.contains(&"search_files"));
        assert!(names.contains(&"usage_top"));
        assert!(names.contains(&"list_tags"));
    }

    #[test]
    fn unknown_method_returns_method_not_found() {
        let mut s = server();
        let r = call(&mut s, r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#);
        let err = r.error.expect("error");
        assert_eq!(err.code, codes::METHOD_NOT_FOUND);
    }

    #[test]
    fn bad_json_returns_parse_error_without_crashing() {
        let mut s = server();
        let r = call(&mut s, "{not json at all");
        assert_eq!(r.error.expect("error").code, codes::PARSE_ERROR);
        // 之后还能正常服务（进程没死）。
        let r2 = call(&mut s, r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#);
        assert!(r2.error.is_none());
    }

    #[test]
    fn notifications_get_no_response() {
        let mut s = server();
        assert!(
            s.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none(),
            "通知不应产生响应"
        );
    }

    #[test]
    fn tool_error_is_reported_as_iserror_not_rpc_error() {
        let mut s = server();
        // 管道不存在 → 工具层错误 → 应为 isError:true 的**成功响应**。
        let r = call(
            &mut s,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"search_files","arguments":{"query":"x"}}}"#,
        );
        assert!(r.error.is_none(), "工具错误不应变成 JSON-RPC error");
        let result = r.result.expect("result");
        assert_eq!(result["isError"], true);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(!text.is_empty(), "错误文本要给 AI 看");
    }

    #[test]
    fn unknown_tool_lists_available_ones() {
        let mut s = server();
        let r = call(
            &mut s,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#,
        );
        let err = r.error.expect("error");
        assert_eq!(err.code, codes::METHOD_NOT_FOUND);
        let avail = err.data.expect("data")["available"].clone();
        assert!(avail.as_array().unwrap().len() >= 4);
    }

    #[test]
    fn serve_processes_multiple_messages_and_skips_notifications() {
        let mut s = server();
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n"
        );
        let mut out = Vec::new();
        let handled = s
            .serve(std::io::Cursor::new(input.as_bytes()), &mut out)
            .expect("serve");
        // 2 条有 id 的请求 → 2 条响应；通知不产生响应。
        assert_eq!(handled, 2);
        let text = String::from_utf8(out).expect("utf8");
        assert_eq!(text.lines().count(), 2, "每行一条 JSON-RPC 响应");
        for line in text.lines() {
            let v: Value = serde_json::from_str(line).expect("每行必须是合法 JSON");
            assert_eq!(v["jsonrpc"], "2.0");
        }
    }

    #[test]
    fn every_tool_call_is_audited_with_tier() {
        let mut s = server();
        let _ = call(
            &mut s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_index_status","arguments":{}}}"#,
        );
        // 通过 downcast 拿回 MemoryAudit 不方便，这里改为直接断言审计被调用过：
        // 用一个新的 server + MemoryAudit 引用。
        let audit = std::sync::Arc::new(MemoryAudit::new());
        struct Fwd(std::sync::Arc<MemoryAudit>);
        impl AuditSink for Fwd {
            fn record(&self, e: &AuditEntry) {
                self.0.record(e);
            }
        }
        let mut s2 = Server::new(
            default_registry(),
            Box::new(StubBackend { fail: false }),
            Box::new(Fwd(audit.clone())),
        );
        let _ = call(
            &mut s2,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_tags","arguments":{}}}"#,
        );
        let entries = audit.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].tool, "list_tags");
        assert_eq!(entries[0].tier, "read");
    }
}
