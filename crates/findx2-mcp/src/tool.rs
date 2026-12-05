//! 工具注册表：把「能力」抽象成可注册的工具。
//!
//! ## 为什么用注册表而不是大 match
//!
//! 现有 IPC 是 27 个变体的大 `match`，加一个能力要动 4 处（枚举、dispatch、
//! DTO、GUI 绑定）。MCP 侧如果照抄，能力一多就会失控。
//!
//! 这里把工具描述（名字、说明、参数 schema、危险级别）与实现放在一起，
//! **新增一个工具 = 实现一个 trait + 注册一行**，不用改分发逻辑。
//!
//! ## 危险级别
//!
//! AI 客户端会读 `description` 决定要不要调用。但**真正决定能不能执行的是
//! [`ToolTier`]**，由宿主强制，不依赖 AI 自觉：
//!
//! - `Read`：只读，直接执行；
//! - `Plan`：产生计划但不改文件，直接执行；
//! - `Apply`：真的改文件，**必须经审批队列**。
//!
//! 这个分级是安全模型的地基：即使 AI 被提示注入骗了，`Apply` 类工具也过不去。

use serde_json::{json, Value};

/// 工具的危险级别。宿主据此决定是否需要审批。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ToolTier {
    /// 只读：搜索、统计、读标签。可直接执行。
    Read,
    /// 生成计划：不改文件，返回「将要做什么」。可直接执行。
    Plan,
    /// 执行写操作：真的改文件。**必须经用户审批**。
    Apply,
}

impl ToolTier {
    /// 是否需要用户审批才能执行。
    pub fn needs_approval(self) -> bool {
        matches!(self, ToolTier::Apply)
    }

    /// 用于 `tools/list` 里展示给 AI 的提示文本。
    pub fn hint(self) -> &'static str {
        match self {
            ToolTier::Read => "只读，不会修改任何文件。",
            ToolTier::Plan => "只生成计划，不会修改文件。结果需再调 apply 才执行。",
            ToolTier::Apply => "会修改文件，执行前需用户审批。",
        }
    }
}

/// 后端能力抽象：工具通过它访问 FindX 索引，而不直接连管道。
///
/// ## 为什么要这层抽象
///
/// 最初工具内部直接 `ServiceClient::new(ctx.pipe)`，导致：
/// - 无法在没有 service 的环境下测试（只能起假管道，容易挂起）；
/// - 每个工具重复处理连接错误；
/// - 将来接本地索引（无服务模式）要改所有工具。
///
/// 抽出 trait 后，工具只依赖「能搜索/能查占用」这件事，实现可换：
/// 真实管道、内存索引、测试桩。测试因此变成纯函数式，不会挂。
pub trait FindxBackend: Send + Sync {
    /// 搜索，返回 `(命中, 是否可能还有更多)`。
    fn search(&self, query: &str, limit: usize, offset: usize) -> Result<Vec<findx2_ipc::SearchHitDto>, String>;

    /// 索引状态（JSON）。
    fn status(&self) -> Result<Value, String>;

    /// 占用能力声明：`(logical_tree, allocated_supported)`。
    fn usage_capabilities(&self) -> Result<(u32, bool), String>;

    /// 某目录的子项占用页。
    fn usage_children(
        &self,
        path: &str,
        after: Option<u32>,
        max_bytes: usize,
    ) -> Result<findx2_ipc::UsagePageDto, String>;
}

/// 工具执行上下文：给工具实现提供它需要的外部依赖。
///
/// 用 `&mut` 是因为后续写工具需要发通知、记审计。只读工具忽略即可。
pub struct ToolContext<'a> {
    /// 索引后端（真实管道或测试桩）。
    pub backend: &'a dyn FindxBackend,
    /// 通知调度器（写工具用；只读工具可忽略）。
    pub notifier: &'a mut findx2_notify::Dispatcher,
    /// 审计日志写入器。
    pub audit: &'a dyn crate::audit::AuditSink,
}

/// 工具执行结果。
pub type ToolResult = Result<Value, ToolError>;

/// 工具错误。会被转成 JSON-RPC error，`data` 里带可操作提示。
#[derive(Debug, Clone)]
pub struct ToolError {
    /// 错误码（复用 [`crate::jsonrpc::codes`]）。
    pub code: i32,
    /// 人类可读消息。
    pub message: String,
    /// 给 AI 的纠正建议（可选）。
    pub hint: Option<String>,
}

impl ToolError {
    /// 构造错误。
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: None,
        }
    }

    /// 附加纠正建议。
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// 参数错误（AI 通常能自己修正）。
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(crate::jsonrpc::codes::INVALID_PARAMS, message)
    }

    /// service 不可达。
    pub fn service_unavailable(detail: impl Into<String>) -> Self {
        Self::new(crate::jsonrpc::codes::SERVICE_UNAVAILABLE, detail).with_hint(
            "FindX 服务可能未运行。请提示用户在 FindX 界面启动索引服务，或确认服务状态。",
        )
    }

    /// 能力未启用。
    pub fn capability_disabled(message: impl Into<String>) -> Self {
        Self::new(crate::jsonrpc::codes::CAPABILITY_DISABLED, message)
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ToolError {}

/// 一个可注册的工具。
pub trait Tool: Send + Sync {
    /// 工具名（MCP 要求小写+下划线，如 `search_files`）。
    fn name(&self) -> &'static str;

    /// 给 AI 看的说明。写清楚「什么时候该用」比写清「参数是什么」更重要。
    fn description(&self) -> &'static str;

    /// 危险级别。
    fn tier(&self) -> ToolTier;

    /// 参数的 JSON Schema。
    fn input_schema(&self) -> Value;

    /// 执行。
    fn call(&self, ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult;
}

/// 工具注册表。
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
}

impl ToolRegistry {
    /// 空注册表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一个工具。重名会覆盖旧的（便于测试替换）。
    pub fn register(&mut self, tool: Box<dyn Tool>) {
        let name = tool.name().to_string();
        self.tools.retain(|t| t.name() != name);
        self.tools.push(tool);
    }

    /// 按名查找。
    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools.iter().find(|t| t.name() == name).map(|t| t.as_ref())
    }

    /// 全部工具（注册顺序）。
    pub fn all(&self) -> &[Box<dyn Tool>] {
        &self.tools
    }

    /// 生成 `tools/list` 的响应。
    pub fn list_json(&self) -> Value {
        let tools: Vec<Value> = self
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name(),
                    "description": format!("{}\n\n（{}）", t.description(), t.tier().hint()),
                    "inputSchema": t.input_schema(),
                })
            })
            .collect();
        json!({ "tools": tools })
    }

    /// 统计各级别工具数，用于启动日志与自检。
    pub fn count_by_tier(&self) -> (usize, usize, usize) {
        let mut read = 0;
        let mut plan = 0;
        let mut apply = 0;
        for t in &self.tools {
            match t.tier() {
                ToolTier::Read => read += 1,
                ToolTier::Plan => plan += 1,
                ToolTier::Apply => apply += 1,
            }
        }
        (read, plan, apply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::NullAudit;

    struct EchoTool;

    impl Tool for EchoTool {
        fn name(&self) -> &'static str {
            "echo"
        }
        fn description(&self) -> &'static str {
            "回显输入"
        }
        fn tier(&self) -> ToolTier {
            ToolTier::Read
        }
        fn input_schema(&self) -> Value {
            json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]})
        }
        fn call(&self, _ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
            Ok(json!({ "echo": args.get("text").cloned().unwrap_or(Value::Null) }))
        }
    }

    fn ctx<'a>(
        backend: &'a dyn FindxBackend,
        notifier: &'a mut findx2_notify::Dispatcher,
        audit: &'a NullAudit,
    ) -> ToolContext<'a> {
        ToolContext {
            backend,
            notifier,
            audit,
        }
    }

    #[test]
    fn register_and_lookup_roundtrip() {
        let mut r = ToolRegistry::new();
        r.register(Box::new(EchoTool));
        assert!(r.get("echo").is_some());
        assert!(r.get("nope").is_none());
    }

    #[test]
    fn registering_same_name_replaces() {
        let mut r = ToolRegistry::new();
        r.register(Box::new(EchoTool));
        r.register(Box::new(EchoTool));
        assert_eq!(r.all().len(), 1, "同名工具应替换而非重复");
    }

    #[test]
    fn list_json_exposes_tier_hint_so_ai_knows_it_is_safe() {
        let mut r = ToolRegistry::new();
        r.register(Box::new(EchoTool));
        let v = r.list_json();
        let tools = v.get("tools").and_then(|t| t.as_array()).expect("tools");
        assert_eq!(tools.len(), 1);
        let desc = tools[0].get("description").and_then(|d| d.as_str()).unwrap();
        assert!(desc.contains("只读"), "描述应含危险级别提示: {desc}");
        assert!(tools[0].get("inputSchema").is_some());
    }

    #[test]
    fn count_by_tier_counts_each_level() {
        let mut r = ToolRegistry::new();
        r.register(Box::new(EchoTool));
        assert_eq!(r.count_by_tier(), (1, 0, 0));
    }

    /// 什么都不做的后端，供不依赖索引的工具测试用。
    struct EmptyBackend;

    impl FindxBackend for EmptyBackend {
        fn search(
            &self,
            _q: &str,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<findx2_ipc::SearchHitDto>, String> {
            Ok(Vec::new())
        }
        fn status(&self) -> Result<Value, String> {
            Ok(Value::Null)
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
            Err("empty backend".into())
        }
    }

    #[test]
    fn tool_call_dispatches_through_context() {
        let mut r = ToolRegistry::new();
        r.register(Box::new(EchoTool));
        let mut notifier = findx2_notify::Dispatcher::new(findx2_notify::DispatcherConfig {
            capacity: 4,
            spool_dir: None,
        });
        let audit = NullAudit;
        let backend = EmptyBackend;
        let mut c = ctx(&backend, &mut notifier, &audit);
        let out = r
            .get("echo")
            .unwrap()
            .call(&mut c, &json!({"text":"hi"}))
            .expect("call");
        assert_eq!(out, json!({"echo":"hi"}));
    }

    #[test]
    fn tier_approval_matrix_is_the_security_floor() {
        // 这条断言是整个安全模型的地基：Apply 必须审批，其余不审批。
        assert!(!ToolTier::Read.needs_approval());
        assert!(!ToolTier::Plan.needs_approval());
        assert!(ToolTier::Apply.needs_approval());
    }
}
