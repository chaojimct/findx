//! JSON-RPC 2.0 帧与 MCP 消息类型。
//!
//! ## 传输格式
//!
//! MCP 的 stdio 传输是**换行分隔的 JSON**（每条消息一行，不含 `Content-Length` 头——
//! 那是 LSP 的做法）。这里严格按 MCP 规范实现。
//!
//! ## 为什么要自己实现而不是用现成 SDK
//!
//! - 官方 Rust SDK 依赖 tokio 全功能 + 较重，而 FindX 的 MCP 只需要
//!   `initialize` / `tools/list` / `tools/call` 三个方法；
//! - 自己实现可以在协议层做**参数校验与错误归一化**，让工具实现只管业务；
//! - 依赖面小意味着 `findx mcp` 启动快（AI 客户端对启动延迟敏感）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// JSON-RPC 请求 id。规范允许 string / number / null，这里保留原样透传。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    /// 数字 id（最常见）。
    Number(i64),
    /// 字符串 id。
    String(String),
}

/// 一条 JSON-RPC 消息（请求或通知）。
#[derive(Debug, Clone, Deserialize)]
pub struct RpcRequest {
    /// 协议版本，固定 `"2.0"`。
    #[serde(default = "v2")]
    pub jsonrpc: String,
    /// 请求 id；通知消息没有 id。
    #[serde(default)]
    pub id: Option<RequestId>,
    /// 方法名。
    pub method: String,
    /// 参数。
    #[serde(default)]
    pub params: Option<Value>,
}

fn v2() -> String {
    "2.0".to_string()
}

/// JSON-RPC 响应。
#[derive(Debug, Clone, Serialize)]
pub struct RpcResponse {
    /// 固定 `"2.0"`。
    pub jsonrpc: &'static str,
    /// 回显请求 id；通知的响应为 `None`（不发送）。
    pub id: Option<RequestId>,
    /// 成功结果。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// 失败错误。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    /// 成功响应。
    pub fn ok(id: Option<RequestId>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    /// 错误响应。
    pub fn err(id: Option<RequestId>, error: RpcError) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// JSON-RPC 错误对象。
#[derive(Debug, Clone, Serialize)]
pub struct RpcError {
    /// 错误码（见 [`codes`]）。
    pub code: i32,
    /// 人类可读消息。
    pub message: String,
    /// 附加数据（可选）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    /// 构造错误。
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// 附加结构化数据（AI 客户端会看到，便于自我纠正）。
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// JSON-RPC 标准错误码。
pub mod codes {
    /// 解析错误：发来的不是合法 JSON。
    pub const PARSE_ERROR: i32 = -32700;
    /// 无效请求：缺字段或字段类型错。
    pub const INVALID_REQUEST: i32 = -32600;
    /// 方法不存在。
    pub const METHOD_NOT_FOUND: i32 = -32601;
    /// 参数无效。
    pub const INVALID_PARAMS: i32 = -32602;
    /// 内部错误。
    pub const INTERNAL_ERROR: i32 = -32603;

    /// FindX 自定义：service 不可达（未运行/管道连不上）。
    ///
    /// 用自定义码而不是 `INTERNAL_ERROR`，让 AI 能区分「我参数写错了」和
    /// 「FindX 没启动」——前者它自己能修，后者要告诉用户。
    pub const SERVICE_UNAVAILABLE: i32 = -32000;
    /// FindX 自定义：能力未启用（如标签库不可用）。
    pub const CAPABILITY_DISABLED: i32 = -32001;
    /// FindX 自定义：需要用户审批。
    pub const APPROVAL_REQUIRED: i32 = -32002;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_request_with_numeric_id() {
        let raw = r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#;
        let req: RpcRequest = serde_json::from_str(raw).expect("parse");
        assert_eq!(req.method, "tools/list");
        assert_eq!(req.id, Some(RequestId::Number(7)));
        assert!(req.params.is_none());
    }

    #[test]
    fn parses_notification_without_id() {
        let raw = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let req: RpcRequest = serde_json::from_str(raw).expect("parse");
        assert!(req.id.is_none());
    }

    #[test]
    fn response_omits_none_fields() {
        let r = RpcResponse::ok(Some(RequestId::Number(1)), serde_json::json!({"a":1}));
        let s = serde_json::to_string(&r).expect("serialize");
        assert!(s.contains("\"result\""));
        assert!(!s.contains("\"error\""), "成功响应不应带 error 字段: {s}");
    }

    #[test]
    fn error_response_omits_result() {
        let r = RpcResponse::err(
            Some(RequestId::Number(2)),
            RpcError::new(codes::METHOD_NOT_FOUND, "没有这个方法"),
        );
        let s = serde_json::to_string(&r).expect("serialize");
        assert!(s.contains("\"error\""));
        assert!(!s.contains("\"result\""), "错误响应不应带 result 字段: {s}");
    }
}
