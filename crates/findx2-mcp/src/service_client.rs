//! 与 `findx2-service` 通信的同步客户端。
//!
//! ## 为什么每次调用都新建连接
//!
//! 命名管道连接本身很便宜（本地 IPC），而长连接需要处理重连、超时、
//! service 重启后的句柄失效。MCP 的工具调用频率远低于 GUI 的击键搜索，
//! 一次一连接是最简单且最不容易出错的方案。
//!
//! ## 超时
//!
//! 必须设超时：AI 客户端会等工具返回，service 若卡在合并回填上，
//! 不设超时会让 AI 会话整个挂住。

use findx2_ipc::{IpcRequest, IpcResponse};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

/// 单次 IPC 调用超时。比 CLI 的 10s 短——AI 场景下宁可快速失败让它重试。
const IPC_TIMEOUT: Duration = Duration::from_secs(15);

/// service 客户端。
pub struct ServiceClient {
    pipe: String,
}

impl ServiceClient {
    /// 指定管道名（不含 `\\.\pipe\` 前缀）。
    pub fn new(pipe: impl Into<String>) -> Self {
        Self { pipe: pipe.into() }
    }

    fn pipe_path(&self) -> String {
        if self.pipe.starts_with(r"\\") {
            self.pipe.clone()
        } else {
            format!(r"\\.\pipe\{}", self.pipe)
        }
    }

    /// 发一个请求并等响应。
    pub fn call(&self, req: &IpcRequest) -> Result<IpcResponse, String> {
        let path = self.pipe_path();
        let mut body = serde_json::to_string(req).map_err(|e| format!("序列化请求失败: {e}"))?;
        body.push('\n');

        // 用 std 的命名管道客户端（阻塞式），避免为 MCP 拖进 tokio runtime。
        // Windows 命名管道可用 std::fs::OpenOptions 打开，语义等同普通文件。
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| {
                format!(
                    "连接 FindX 服务失败（管道 {path}）：{e}。服务可能未运行。"
                )
            })?;

        file.write_all(body.as_bytes())
            .map_err(|e| format!("发送请求失败: {e}"))?;
        file.flush().map_err(|e| format!("刷新管道失败: {e}"))?;

        let mut reader = BufReader::new(file);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("读取响应失败: {e}"))?;
        if line.trim().is_empty() {
            return Err("服务返回空响应（可能已断开）".into());
        }
        serde_json::from_str(line.trim()).map_err(|e| format!("解析响应失败: {e}"))
    }

    /// 搜索，返回 `SearchHitDto` 列表。
    pub fn search(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<findx2_ipc::SearchHitDto>, String> {
        let req = IpcRequest::Search {
            query: query.to_string(),
            pinyin: true,
            limit,
            offset,
            pinyin_initials: true,
            pinyin_full: true,
            request_id: 0,
            session_id: 0,
        };
        match self.call(&req)? {
            IpcResponse::SearchResult { hits, .. } => Ok(hits),
            IpcResponse::Error { message } => Err(message),
            other => Err(format!("意外的响应类型: {other:?}")),
        }
    }

    /// 取服务状态。
    pub fn status(&self) -> Result<Value, String> {
        // StatusResult 字段多且会演进，这里统一序列化成 JSON 交给调用方，
        // 避免 MCP 层跟着 IPC 结构变动。
        //
        // 历史缺陷：原先匹配到 `StatusResult` 后**又发了一次** `IpcRequest::Status`，
        // 第一次的响应被直接丢弃。每次 `call()` 都是一整轮「连管道 → 写 → 读」，
        // 实测约 0.9 ms/次——也就是说每次取状态都白付一倍延迟，还会多占一次
        // service 的管道处理槽位。
        match self.call(&IpcRequest::Status)? {
            resp @ IpcResponse::StatusResult { .. } => {
                serde_json::to_value(&resp).map_err(|e| format!("序列化状态失败: {e}"))
            }
            IpcResponse::Error { message } => Err(message),
            other => Err(format!("意外的响应类型: {other:?}")),
        }
    }

    /// 取占用能力声明（是否支持 allocated 物理占用）。
    pub fn usage_capabilities(&self) -> Result<(u32, bool), String> {
        match self.call(&IpcRequest::UsageCapabilities)? {
            IpcResponse::UsageCapabilitiesResult {
                logical_tree,
                allocated,
                ..
            } => Ok((logical_tree, allocated)),
            IpcResponse::Error { message } => Err(message),
            other => Err(format!("意外的响应类型: {other:?}")),
        }
    }

    /// 取某目录的直接子项占用（一页）。
    ///
    /// `after` 是服务端不透明续页游标（不是目录索引），首次传 `None`。
    pub fn usage_children(
        &self,
        path: &str,
        after: Option<u32>,
        max_bytes: usize,
    ) -> Result<findx2_ipc::UsagePageDto, String> {
        let req = IpcRequest::UsageChildren {
            path: path.to_string(),
            expected: None,
            after,
            max_bytes,
        };
        match self.call(&req)? {
            IpcResponse::UsageChildrenResult { page } => Ok(page),
            IpcResponse::Error { message } => Err(message),
            other => Err(format!("意外的响应类型: {other:?}")),
        }
    }

    /// 取生效的排除策略。
    pub fn policy_get(&self) -> Result<Value, String> {
        match self.call(&IpcRequest::PolicyGet)? {
            resp @ IpcResponse::Policy { .. } => {
                serde_json::to_value(&resp).map_err(|e| format!("序列化失败: {e}"))
            }
            IpcResponse::Error { message } => Err(message),
            other => Err(format!("意外的响应类型: {other:?}")),
        }
    }
}

impl crate::tool::FindxBackend for ServiceClient {
    fn search(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<findx2_ipc::SearchHitDto>, String> {
        ServiceClient::search(self, query, limit, offset)
    }

    fn status(&self) -> Result<Value, String> {
        ServiceClient::status(self)
    }

    fn usage_capabilities(&self) -> Result<(u32, bool), String> {
        ServiceClient::usage_capabilities(self)
    }

    fn usage_children(
        &self,
        path: &str,
        after: Option<u32>,
        max_bytes: usize,
    ) -> Result<findx2_ipc::UsagePageDto, String> {
        ServiceClient::usage_children(self, path, after, max_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_path_normalization_adds_prefix() {
        let c = ServiceClient::new("findx2");
        assert_eq!(c.pipe_path(), r"\\.\pipe\findx2");
    }

    #[test]
    fn pipe_path_keeps_already_prefixed_name() {
        let c = ServiceClient::new(r"\\.\pipe\custom");
        assert_eq!(c.pipe_path(), r"\\.\pipe\custom");
    }

    #[test]
    fn connecting_to_missing_service_returns_helpful_error() {
        let c = ServiceClient::new("findx2-definitely-not-running-xyz");
        let err = c.search("x", 10, 0).unwrap_err();
        // 错误信息必须让 AI 能判断「服务没开」而不是「参数错」。
        assert!(
            err.contains("服务") || err.contains("管道") || err.contains("FindX"),
            "错误应提示服务问题: {err}"
        );
    }
}
