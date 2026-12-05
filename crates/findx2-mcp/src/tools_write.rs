//! 写操作工具：plan → 审批 → apply → undo。
//!
//! ## 两段式协议（为什么不是一步到位）
//!
//! ```text
//! 1. organize_plan   → 返回计划（不改文件），AI 可以拿给用户看/自己校验
//! 2. （用户审批）
//! 3. organize_apply  → 真的执行，返回 undo 句柄
//! 4. undo_operation  → 撤销
//! ```
//!
//! 分开的理由：
//! - AI 能在执行前**自己检查**计划是否合理（这是它擅长的事）；
//! - 用户看到的是具体要动哪些文件，而不是「AI 说它要整理一下」；
//! - 计划是纯数据，可以落盘、可以重放、可以测试。
//!
//! ## 安全闸门
//!
//! `apply` 类工具**必须**经过审批队列。即使 AI 跳过 plan 直接调 apply，
//! 也会因为没有审批记录而被拒绝——闸门在工具实现里，不在 AI 的自觉里。

use crate::tool::{Tool, ToolContext, ToolError, ToolResult, ToolTier};
use findx2_actions::approval::{ApprovalQueue, ApprovalRequest, Decision};
use findx2_actions::organizer::{Action, PlannedAction, Rule};
use serde_json::{json, Value};
use std::path::PathBuf;

/// 审批等待超时（秒）。超时 = 拒绝（安全默认）。
///
/// 取值权衡：太短则用户来不及看，AI 频繁失败；太长则 AI 会话被挂住。
/// 5 分钟覆盖「用户暂时离开又回来」的常见情况。
const APPROVAL_TIMEOUT_SECS: u64 = 300;

/// `organize_plan`：生成整理计划，不改文件。
pub struct OrganizePlan;

impl Tool for OrganizePlan {
    fn name(&self) -> &'static str {
        "organize_plan"
    }

    fn description(&self) -> &'static str {
        "根据规则生成文件整理计划（**不修改任何文件**）。\
         规则可按名称包含、扩展名、最小大小、最老天数筛选，动作可以是\
         移动到目标目录、加前缀重命名、或删除到回收站。\
         返回每一项的「从哪到哪」，请先检查计划是否合理，再用 organize_apply 执行。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Plan
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "files": {
                    "type": "array",
                    "description": "候选文件列表（通常来自 search_files 的结果）。",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string", "description": "完整路径"},
                            "size": {"type": "integer", "description": "字节数"},
                            "mtime": {"type": "integer", "description": "修改时间（Unix 秒）"}
                        },
                        "required": ["path"]
                    }
                },
                "action": {
                    "type": "string",
                    "enum": ["move", "rename", "recycle"],
                    "description": "move=移动到目标目录；rename=加前缀；recycle=删除到回收站"
                },
                "target": {
                    "type": "string",
                    "description": "move 的目标目录，或 rename 的名称前缀。recycle 时忽略。"
                },
                "name_contains": {"type": "string", "description": "名称包含（大小写不敏感，空=不限）"},
                "extensions": {"type": "string", "description": "扩展名列表，逗号分隔，如 `jpg,png`"},
                "min_bytes": {"type": "integer", "description": "最小字节数，0=不限"},
                "older_than_days": {"type": "integer", "description": "最老修改天数，0=不限"}
            },
            "required": ["files", "action"]
        })
    }

    fn call(&self, ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let rule = parse_rule(args)?;
        let files = parse_files(args)?;
        let planned = findx2_actions::organizer::plan(&rule, &files, now_secs());

        let items: Vec<Value> = planned
            .iter()
            .map(|p| {
                json!({
                    "from": p.from.to_string_lossy(),
                    "to": p.to.as_ref().map(|t| t.to_string_lossy().into_owned()),
                    "action": action_name(p.action),
                    "display_target": p.display_target(),
                })
            })
            .collect();

        Ok(json!({
            "planned_count": items.len(),
            "skipped_count": files.len().saturating_sub(items.len()),
            "action": action_name(rule.action),
            "items": items,
            "note": "这是计划，未修改任何文件。确认后用 organize_apply 执行（需用户审批）。",
        }))
    }
}

/// `organize_apply`：执行整理计划（需审批）。
pub struct OrganizeApply;

impl Tool for OrganizeApply {
    fn name(&self) -> &'static str {
        "organize_apply"
    }

    fn description(&self) -> &'static str {
        "执行整理计划（**会修改文件**）。必须提供 organize_plan 返回的计划内容。\
         执行前会把计划提交给用户审批；用户未批准则不会动任何文件。\
         成功后返回撤销句柄，可用 undo_operation 回滚。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Apply
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "items": {
                    "type": "array",
                    "description": "organize_plan 返回的 items 原样传入。",
                    "items": {
                        "type": "object",
                        "properties": {
                            "from": {"type": "string"},
                            "to": {"type": ["string", "null"]},
                            "action": {"type": "string", "enum": ["move", "rename", "recycle"]}
                        },
                        "required": ["from", "action"]
                    }
                },
                "summary": {
                    "type": "string",
                    "description": "给用户看的一句话摘要，如「移动 12 个文件到 D:\\Archive」。"
                },
                "confirm_large": {
                    "type": "boolean",
                    "description": "超过 1000 个文件或 10 GB 的计划必须显式传 true。\
                                    首次调用会返回错误要求你先向用户说明规模，\
                                    用户确认后带 true 重试。"
                }
            },
            "required": ["items"]
        })
    }

    fn call(&self, ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let items = args
            .get("items")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ToolError::invalid_params("缺少 items 数组"))?;
        if items.is_empty() {
            return Err(ToolError::invalid_params("items 为空，没有可执行的计划"));
        }

        let planned = parse_planned(items)?;
        let summary = args
            .get("summary")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("整理 {} 个文件", planned.len()));

        // ── L2 高危闸门：大批量/大体积必须显式确认 ────────────────
        //
        // 为什么需要第二道闸门：审批队列本身是「逐条过目」的，
        // 但 5000 个文件的计划用户根本看不过来——他会直接点「全部允许」。
        // 这时候审批就退化成橡皮图章了。
        //
        // 所以对超阈值计划要求 AI **额外**传 `confirm_large: true`，
        // 强制它在对话里先把规模告诉用户，而不是闷头提交。
        let guard = check_large_operation(&planned);
        let confirmed = args
            .get("confirm_large")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if guard.requires_confirmation && !confirmed {
            return Err(ToolError::new(
                crate::jsonrpc::codes::APPROVAL_REQUIRED,
                format!(
                    "{}。这是高危操作，请先在对话中告知用户具体规模，\
                     用户确认后再以 confirm_large=true 重试。\
                     未提交审批，任何文件都未被改动。",
                    guard.reason
                ),
            ));
        }

        // ── 安全闸门：提交审批并等待 ──────────────────────────────
        let queue = ApprovalQueue::default_location().ok_or_else(|| {
            ToolError::capability_disabled(
                "无法确定审批目录（LOCALAPPDATA 未设置），拒绝执行写操作",
            )
        })?;

        let now = findx2_actions::approval::now_ms();
        let request = ApprovalRequest {
            id: findx2_actions::approval::new_request_id(),
            created_at_ms: now,
            expires_at_ms: now + APPROVAL_TIMEOUT_SECS * 1000,
            kind: "organize".into(),
            summary: summary.clone(),
            affected_count: planned.len(),
            plan: serde_json::to_value(&planned).map_err(|e| {
                ToolError::new(crate::jsonrpc::codes::INTERNAL_ERROR, format!("计划序列化失败: {e}"))
            })?,
            client: "mcp".into(),
            undo_available: true,
        };

        queue
            .submit(&request)
            .map_err(|e| ToolError::capability_disabled(format!("提交审批失败: {e}")))?;

        // 通知用户有待审批项（这是「通知到位」的一部分）。
        ctx.notifier.notify(
            findx2_notify::Notice::new(
                findx2_notify::NoticeKind::ApprovalPending,
                "FindX 有整理计划待审批",
                summary.clone(),
            )
            .with_action("去处理", "open://approvals")
            .with_payload(json!({
                "request_id": request.id,
                "affected": planned.len(),
            })),
        );
        let _ = ctx.notifier.flush();

        // 轮询等用户决定。
        let decision = wait_for_decision(&queue, &request.id, APPROVAL_TIMEOUT_SECS);
        match decision {
            Some(Decision::Approved) => {}
            Some(other) => {
                return Ok(json!({
                    "executed": false,
                    "decision": other.label(),
                    "message": format!("用户未批准（{}），未修改任何文件。", other.label()),
                }));
            }
            None => {
                // 超时：明确告知 AI 是超时而不是拒绝，便于它决定是否重试。
                let _ = queue.decide(&request.id, Decision::TimedOut, None);
                return Ok(json!({
                    "executed": false,
                    "decision": "timed_out",
                    "message": format!(
                        "等待用户审批超时（{} 秒），已自动拒绝，未修改任何文件。\
                         计划已保存在审批队列中，用户稍后仍可查看。",
                        APPROVAL_TIMEOUT_SECS
                    ),
                }));
            }
        }

        // ── 执行 ──────────────────────────────────────────────────
        let report = execute(&planned);
        let done = report.success;
        let failed = report.failed.len();

        // 结果通知：写操作完成/失败都必须让用户知道。
        ctx.notifier.notify(
            if failed == 0 {
                findx2_notify::Notice::new(
                    findx2_notify::NoticeKind::OperationComplete,
                    "FindX 整理完成",
                    format!("成功处理 {done} 个文件"),
                )
                .with_dedupe_key("organize-apply")
            } else {
                findx2_notify::Notice::new(
                    findx2_notify::NoticeKind::OperationFailed,
                    "FindX 整理部分失败",
                    format!("成功 {done} 个，失败 {failed} 个"),
                )
                .not_mergeable()
            },
        );
        let _ = ctx.notifier.flush();

        Ok(json!({
            "executed": true,
            "decision": "approved",
            "success_count": done,
            "failed_count": failed,
            "failures": report.failed,
            "undo_token": report.undo_token,
            "message": if failed == 0 {
                format!("已成功处理 {done} 个文件。如需回滚请用 undo_operation。")
            } else {
                format!("成功 {done} 个，失败 {failed} 个。失败项未改动。")
            },
        }))
    }
}

/// `undo_operation`：撤销上一次写操作。
pub struct UndoOperation;

impl Tool for UndoOperation {
    fn name(&self) -> &'static str {
        "undo_operation"
    }

    fn description(&self) -> &'static str {
        "撤销之前 apply 类操作（把文件移回原位置）。\
         需要传入 apply 返回的 undo_token。回收站删除**无法**用此工具撤销，\
         需用户在系统回收站手动还原。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Apply
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "undo_token": {
                    "type": "string",
                    "description": "apply 返回的 undo_token"
                }
            },
            "required": ["undo_token"]
        })
    }

    fn call(&self, ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let token = args
            .get("undo_token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::invalid_params("缺少 undo_token"))?;

        let journal = UndoJournal::load(token).map_err(|e| {
            ToolError::invalid_params(format!("找不到撤销记录（{token}）：{e}"))
        })?;

        // 撤销同样是写操作，也要审批——防止 AI 用撤销绕过审批乱动文件。
        let queue = ApprovalQueue::default_location().ok_or_else(|| {
            ToolError::capability_disabled("无法确定审批目录，拒绝执行撤销")
        })?;
        let now = findx2_actions::approval::now_ms();
        let req = ApprovalRequest {
            id: findx2_actions::approval::new_request_id(),
            created_at_ms: now,
            expires_at_ms: now + APPROVAL_TIMEOUT_SECS * 1000,
            kind: "undo".into(),
            summary: format!("撤销操作：移回 {} 个文件", journal.entries.len()),
            affected_count: journal.entries.len(),
            plan: serde_json::to_value(&journal).unwrap_or(Value::Null),
            client: "mcp".into(),
            undo_available: false,
        };
        queue
            .submit(&req)
            .map_err(|e| ToolError::capability_disabled(format!("提交审批失败: {e}")))?;
        ctx.notifier.notify(
            findx2_notify::Notice::new(
                findx2_notify::NoticeKind::ApprovalPending,
                "FindX 有撤销请求待审批",
                req.summary.clone(),
            )
            .with_action("去处理", "open://approvals"),
        );
        let _ = ctx.notifier.flush();

        match wait_for_decision(&queue, &req.id, APPROVAL_TIMEOUT_SECS) {
            Some(Decision::Approved) => {}
            Some(other) => {
                return Ok(json!({
                    "undone": false,
                    "decision": other.label(),
                    "message": format!("用户未批准撤销（{}）。", other.label()),
                }));
            }
            None => {
                let _ = queue.decide(&req.id, Decision::TimedOut, None);
                return Ok(json!({
                    "undone": false,
                    "decision": "timed_out",
                    "message": "等待审批超时，已自动拒绝。",
                }));
            }
        }

        let mut restored = 0usize;
        let mut failures = Vec::new();
        // 逆序撤销：后做的先撤。
        for entry in journal.entries.iter().rev() {
            let Some(to) = entry.to.as_ref() else {
                // 回收站项无法用文件移动撤销。
                continue;
            };
            let back = PathBuf::from(&entry.from);
            if back.exists() {
                failures.push(json!({
                    "from": entry.from,
                    "reason": "原位置已被占用，跳过以免覆盖",
                }));
                continue;
            }
            match std::fs::rename(to, &back) {
                Ok(()) => restored += 1,
                Err(e) => failures.push(json!({
                    "from": entry.from,
                    "reason": format!("移回失败: {e}"),
                })),
            }
        }

        // 撤销成功后删除日志（避免重复撤销）。
        let _ = std::fs::remove_file(journal_path(token));

        Ok(json!({
            "undone": true,
            "restored_count": restored,
            "failed_count": failures.len(),
            "failures": failures,
            "message": format!("已移回 {restored} 个文件。"),
        }))
    }
}

// ── 辅助 ──────────────────────────────────────────────────────

fn action_name(a: Action) -> &'static str {
    match a {
        Action::Move => "move",
        Action::Rename => "rename",
        Action::Recycle => "recycle",
    }
}

fn parse_action(s: &str) -> Option<Action> {
    match s {
        "move" => Some(Action::Move),
        "rename" => Some(Action::Rename),
        "recycle" => Some(Action::Recycle),
        _ => None,
    }
}

fn parse_rule(args: &Value) -> Result<Rule, ToolError> {
    let action_str = args
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::invalid_params("缺少 action"))?;
    let action = parse_action(action_str).ok_or_else(|| {
        ToolError::invalid_params(format!(
            "action 必须是 move/rename/recycle，收到 {action_str}"
        ))
    })?;
    let target = args
        .get("target")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // move/rename 必须有 target，否则计划会全部被跳过（静默无效）。
    if matches!(action, Action::Move | Action::Rename) && target.trim().is_empty() {
        return Err(ToolError::invalid_params(format!(
            "action={action_str} 需要 target（{}）",
            if action == Action::Move { "目标目录" } else { "名称前缀" }
        )));
    }

    Ok(Rule {
        name_contains: args
            .get("name_contains")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        extensions: args
            .get("extensions")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        min_bytes: args.get("min_bytes").and_then(|v| v.as_u64()).unwrap_or(0),
        older_than_days: args
            .get("older_than_days")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        action,
        target,
    })
}

fn parse_files(args: &Value) -> Result<Vec<(PathBuf, u64, u64)>, ToolError> {
    let arr = args
        .get("files")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ToolError::invalid_params("缺少 files 数组"))?;
    if arr.is_empty() {
        return Err(ToolError::invalid_params("files 为空"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, f) in arr.iter().enumerate() {
        let path = f
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::invalid_params(format!("files[{i}] 缺少 path")))?;
        out.push((
            PathBuf::from(path),
            f.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
            f.get("mtime").and_then(|v| v.as_u64()).unwrap_or(0),
        ));
    }
    Ok(out)
}

/// 高危操作的判定结果。
#[derive(Debug, Clone)]
pub struct LargeGuard {
    /// 是否需要 AI 先向用户确认规模。
    pub requires_confirmation: bool,
    /// 给 AI 看的人话说明。
    pub reason: String,
}

/// L2 高危阈值：超过这些就要额外确认。
///
/// ## 阈值怎么定的
///
/// - **1000 个文件**：用户在一次审批里能真正过目的上限大约几十条。
///   超过 1000 条，「全部允许」必然是无脑点击，审批失去意义。
/// - **10 GB**：机械盘上 10 GB 的移动要几分钟，SSD 上也要几十秒。
///   这个量级的误操作代价足够大，值得多问一句。
///
/// 两个阈值都**不是**安全边界（真正的安全边界是审批队列本身），
/// 而是「防止审批退化成橡皮图章」的可用性边界。
pub const LARGE_ITEM_THRESHOLD: usize = 1000;

/// 体积阈值：超过 10 GB 的写操作需要额外确认。
///
/// 见 [`LARGE_ITEM_THRESHOLD`] 的说明。用**物理占用**而非逻辑大小判断，
/// 因为稀疏文件逻辑上可能 100 GB 但实际只占几 MB，按逻辑大小拦是误伤。
pub const LARGE_BYTES_THRESHOLD: u64 = 10 * 1024 * 1024 * 1024;

/// 检查计划规模。
///
/// 公开以便单测——阈值逻辑必须能脱离「提交审批」单独验证，
/// 否则测它就得真的跑一遍 300 秒审批等待。
pub fn check_large_operation(planned: &[PlannedAction]) -> LargeGuard {
    let count = planned.len();
    let mut total_bytes = 0u64;
    let mut measured = 0usize;

    // 只统计**源文件**的实际占用。测不出来的跳过（不阻塞操作，
    // 但会导致 total_bytes 偏小——所以下面的判断用「至少」语义）。
    for action in planned {
        if let Ok(info) = findx2_actions::alloc::measure(&action.from) {
            total_bytes = total_bytes.saturating_add(info.allocated);
            measured += 1;
        }
    }

    let mut reasons: Vec<String> = Vec::new();
    if count > LARGE_ITEM_THRESHOLD {
        reasons.push(format!(
            "本次计划涉及 {count} 个文件（超过 {LARGE_ITEM_THRESHOLD} 个）"
        ));
    }
    if total_bytes > LARGE_BYTES_THRESHOLD {
        reasons.push(format!(
            "涉及数据约 {:.1} GB（超过 10 GB）",
            total_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
        ));
    }

    if reasons.is_empty() {
        return LargeGuard {
            requires_confirmation: false,
            reason: String::new(),
        };
    }

    let mut reason = reasons.join("，");
    if measured < count {
        reason.push_str(&format!(
            "；另有 {} 个文件无法测量占用，实际数据量可能更大",
            count - measured
        ));
    }
    LargeGuard {
        requires_confirmation: true,
        reason,
    }
}

fn parse_planned(items: &[Value]) -> Result<Vec<PlannedAction>, ToolError> {
    let mut out = Vec::with_capacity(items.len());
    for (i, it) in items.iter().enumerate() {
        let from = it
            .get("from")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::invalid_params(format!("items[{i}] 缺少 from")))?;
        let action_str = it
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::invalid_params(format!("items[{i}] 缺少 action")))?;
        let action = parse_action(action_str).ok_or_else(|| {
            ToolError::invalid_params(format!("items[{i}] action 非法: {action_str}"))
        })?;
        let to = it
            .get("to")
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        // recycle 必须没有 to；move/rename 必须有 to。
        match action {
            Action::Recycle if to.is_some() => {
                return Err(ToolError::invalid_params(format!(
                    "items[{i}] action=recycle 不应有 to"
                )));
            }
            Action::Move | Action::Rename if to.is_none() => {
                return Err(ToolError::invalid_params(format!(
                    "items[{i}] action={action_str} 需要 to"
                )));
            }
            _ => {}
        }
        out.push(PlannedAction {
            from: PathBuf::from(from),
            to,
            action,
        });
    }
    Ok(out)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 提交计划给用户审批，等决定，批准则执行。
///
/// 从 `OrganizeApply::call` 抽出来的公共流程，供 `rename_apply` 复用——
/// 两者的审批语义完全相同（提交 → 通知 → 等待 → 执行 → 通知 → 返回 undo 句柄），
/// 只有 `kind` 和摘要不同。复制一份会导致安全逻辑双份维护、容易漏改。
pub fn submit_approve_and_execute(
    ctx: &mut ToolContext<'_>,
    planned: Vec<PlannedAction>,
    summary: String,
    kind: &str,
) -> ToolResult {
    let queue = ApprovalQueue::default_location().ok_or_else(|| {
        ToolError::capability_disabled(
            "无法确定审批目录（LOCALAPPDATA 未设置），拒绝执行写操作",
        )
    })?;

    let now = findx2_actions::approval::now_ms();
    let request = ApprovalRequest {
        id: findx2_actions::approval::new_request_id(),
        created_at_ms: now,
        expires_at_ms: now + APPROVAL_TIMEOUT_SECS * 1000,
        kind: kind.into(),
        summary: summary.clone(),
        affected_count: planned.len(),
        plan: serde_json::to_value(&planned).map_err(|e| {
            ToolError::new(crate::jsonrpc::codes::INTERNAL_ERROR, format!("计划序列化失败: {e}"))
        })?,
        client: "mcp".into(),
        undo_available: true,
    };

    queue
        .submit(&request)
        .map_err(|e| ToolError::capability_disabled(format!("提交审批失败: {e}")))?;

    ctx.notifier.notify(
        findx2_notify::Notice::new(
            findx2_notify::NoticeKind::ApprovalPending,
            "FindX 有写操作待审批",
            summary.clone(),
        )
        .with_action("去处理", "open://approvals")
        .with_payload(json!({
            "request_id": request.id,
            "affected": planned.len(),
        })),
    );
    let _ = ctx.notifier.flush();

    let decision = wait_for_decision(&queue, &request.id, APPROVAL_TIMEOUT_SECS);
    match decision {
        Some(Decision::Approved) => {}
        Some(other) => {
            return Ok(json!({
                "executed": false,
                "decision": other.label(),
                "message": format!("用户未批准（{}），未修改任何文件。", other.label()),
            }));
        }
        None => {
            let _ = queue.decide(&request.id, Decision::TimedOut, None);
            return Ok(json!({
                "executed": false,
                "decision": "timed_out",
                "message": format!(
                    "等待用户审批超时（{} 秒），已自动拒绝，未修改任何文件。\
                     计划已保存在审批队列中，用户稍后仍可查看。",
                    APPROVAL_TIMEOUT_SECS
                ),
            }));
        }
    }

    let report = execute(&planned);
    let done = report.success;
    let failed = report.failed.len();

    ctx.notifier.notify(
        if failed == 0 {
            findx2_notify::Notice::new(
                findx2_notify::NoticeKind::OperationComplete,
                "FindX 操作完成",
                format!("成功处理 {done} 个文件"),
            )
            .with_dedupe_key(kind)
        } else {
            findx2_notify::Notice::new(
                findx2_notify::NoticeKind::OperationFailed,
                "FindX 操作部分失败",
                format!("成功 {done} 个，失败 {failed} 个"),
            )
            .not_mergeable()
        },
    );
    let _ = ctx.notifier.flush();

    Ok(json!({
        "executed": true,
        "decision": "approved",
        "success_count": done,
        "failed_count": failed,
        "failures": report.failed,
        "undo_token": report.undo_token,
        "message": if failed == 0 {
            format!("已成功处理 {done} 个文件。如需回滚请用 undo_operation。")
        } else {
            format!("成功 {done} 个，失败 {failed} 个。失败项未改动。")
        },
    }))
}

/// 轮询等待用户决定（超时返回 `TimedOut` 而不是 `None`）。
pub fn wait_for_decision_pub(queue: &ApprovalQueue, id: &str, timeout_secs: u64) -> Decision {
    wait_for_decision(queue, id, timeout_secs).unwrap_or(Decision::TimedOut)
}

/// 轮询等待用户决定。
///
/// 返回 `None` = 超时。轮询而不是阻塞等待文件事件，是因为跨进程文件通知
/// 在 Windows 上要 ReadDirectoryChangesW，复杂度和收益不成正比（250ms 轮询足够）。
fn wait_for_decision(queue: &ApprovalQueue, id: &str, timeout_secs: u64) -> Option<Decision> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    while std::time::Instant::now() < deadline {
        if let Some(d) = queue.consume_decision(id) {
            return Some(d);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    None
}

/// 执行结果。
struct ExecuteReport {
    success: usize,
    failed: Vec<Value>,
    undo_token: String,
}

/// 撤销日志：记录「从哪到哪」，供撤销用。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct UndoJournal {
    token: String,
    entries: Vec<UndoEntry>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct UndoEntry {
    from: String,
    to: Option<String>,
    action: String,
}

fn undo_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("FindX").join("undo"))
}

fn journal_path(token: &str) -> PathBuf {
    undo_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("{token}.json"))
}

impl UndoJournal {
    fn load(token: &str) -> std::io::Result<Self> {
        let text = std::fs::read_to_string(journal_path(token))?;
        serde_json::from_str(&text).map_err(std::io::Error::other)
    }

    fn save(&self) -> std::io::Result<()> {
        let path = journal_path(&self.token);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let body = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(&path, body)
    }
}

/// 真的执行计划。
///
/// 关键设计：
/// - **不覆盖**：目标已存在就跳过并记录失败（覆盖是数据丢失）；
/// - **逐项独立**：一项失败不影响其它项；
/// - **先建目录**：move 的目标目录不存在时先创建；
/// - **回收站**：调用系统回收站 API（不是直接删），用户能从回收站还原。
fn execute(planned: &[PlannedAction]) -> ExecuteReport {
    let token = format!("undo-{}", findx2_actions::approval::new_request_id());
    let mut journal = UndoJournal {
        token: token.clone(),
        entries: Vec::new(),
    };
    let mut success = 0usize;
    let mut failed = Vec::new();

    for p in planned {
        let from = &p.from;
        if !from.exists() {
            failed.push(json!({
                "path": from.to_string_lossy(),
                "reason": "源文件不存在（可能已被移动或删除）",
            }));
            continue;
        }
        match p.action {
            Action::Move | Action::Rename => {
                let Some(to) = p.to.as_ref() else {
                    failed.push(json!({"path": from.to_string_lossy(), "reason": "缺少目标路径"}));
                    continue;
                };
                if to.exists() {
                    // 绝不覆盖。
                    failed.push(json!({
                        "path": from.to_string_lossy(),
                        "reason": format!("目标已存在，跳过以免覆盖: {}", to.to_string_lossy()),
                    }));
                    continue;
                }
                if let Some(parent) = to.parent() {
                    if !parent.exists() {
                        if let Err(e) = std::fs::create_dir_all(parent) {
                            failed.push(json!({
                                "path": from.to_string_lossy(),
                                "reason": format!("创建目标目录失败: {e}"),
                            }));
                            continue;
                        }
                    }
                }
                match std::fs::rename(from, to) {
                    Ok(()) => {
                        success += 1;
                        journal.entries.push(UndoEntry {
                            from: from.to_string_lossy().into_owned(),
                            to: Some(to.to_string_lossy().into_owned()),
                            action: action_name(p.action).to_string(),
                        });
                    }
                    Err(e) => {
                        failed.push(json!({
                            "path": from.to_string_lossy(),
                            "reason": format!("移动失败: {e}"),
                        }));
                    }
                }
            }
            Action::Recycle => {
                match findx2_actions::recycle::recycle_paths(std::slice::from_ref(from)) {
                    Ok(n) if n > 0 => {
                        success += 1;
                        // 回收站无法用文件移动撤销，记录但 to 为 None。
                        journal.entries.push(UndoEntry {
                            from: from.to_string_lossy().into_owned(),
                            to: None,
                            action: "recycle".into(),
                        });
                    }
                    Ok(_) => failed.push(json!({
                        "path": from.to_string_lossy(),
                        "reason": "回收站操作未处理该文件",
                    })),
                    Err(e) => failed.push(json!({
                        "path": from.to_string_lossy(),
                        "reason": format!("移入回收站失败: {e}"),
                    })),
                }
            }
        }
    }

    // ── 撤销日志必须落盘 ────────────────────────────────────────
    //
    // 历史缺陷：这里是 `let _ = journal.save();`——写失败被完全吞掉。
    // 后果是用户看到「成功 N 个，如需回滚请用 undo_operation」，但撤销凭据
    // 根本不存在，`undo_operation` 会报「找不到日志」。文件已经动了，
    // 用户却没有任何回退路径。
    //
    // 现在：写失败要明确告诉调用方（AI）和用户，而不是假装成功。
    if !journal.entries.is_empty() {
        if let Err(e) = journal.save() {
            failed.push(json!({
                "path": journal_path(&token).to_string_lossy(),
                "reason": format!("撤销日志写入失败，本次操作无法撤销: {e}"),
            }));
        }
    }

    ExecuteReport {
        success,
        failed,
        undo_token: token,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_backend() -> impl Fn() -> () {
        || ()
    }

    #[test]
    fn plan_requires_action() {
        let _ = ctx_backend();
        assert!(parse_rule(&json!({})).is_err());
    }

    #[test]
    fn move_requires_target_to_avoid_silently_doing_nothing() {
        let err = parse_rule(&json!({"action":"move"})).unwrap_err();
        assert!(err.message.contains("target"));
    }

    #[test]
    fn recycle_does_not_require_target() {
        assert!(parse_rule(&json!({"action":"recycle"})).is_ok());
    }

    #[test]
    fn planned_items_are_validated_for_action_target_consistency() {
        // recycle 带 to → 报错（语义矛盾）。
        let err = parse_planned(&[json!({
            "from":"C:\\a.txt","to":"D:\\b.txt","action":"recycle"
        })])
        .unwrap_err();
        assert!(err.message.contains("不应有 to"));

        // move 不带 to → 报错。
        let err = parse_planned(&[json!({"from":"C:\\a.txt","action":"move"})]).unwrap_err();
        assert!(err.message.contains("需要 to"));

        // 正常项通过。
        assert!(parse_planned(&[json!({
            "from":"C:\\a.txt","to":"D:\\a.txt","action":"move"
        })])
        .is_ok());
    }

    #[test]
    fn apply_tools_are_tier_apply_and_therefore_need_approval() {
        assert_eq!(OrganizeApply.tier(), ToolTier::Apply);
        assert!(OrganizeApply.tier().needs_approval());
        assert_eq!(UndoOperation.tier(), ToolTier::Apply);
        assert!(UndoOperation.tier().needs_approval());
        // plan 不需要审批（它不改文件）。
        assert_eq!(OrganizePlan.tier(), ToolTier::Plan);
        assert!(!OrganizePlan.tier().needs_approval());
    }

    #[test]
    fn execute_never_overwrites_existing_target() {
        let dir = std::env::temp_dir().join(format!(
            "findx2-exec-{}-{}",
            std::process::id(),
            now_secs()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("src.txt");
        let dst = dir.join("dst.txt");
        std::fs::write(&src, b"source").expect("write src");
        std::fs::write(&dst, b"existing").expect("write dst");

        let report = execute(&[PlannedAction {
            from: src.clone(),
            to: Some(dst.clone()),
            action: Action::Move,
        }]);

        assert_eq!(report.success, 0, "不应覆盖");
        assert_eq!(report.failed.len(), 1);
        // 目标文件内容必须保持原样。
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "existing");
        // 源文件还在。
        assert!(src.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn execute_moves_and_records_undo_journal() {
        let dir = std::env::temp_dir().join(format!(
            "findx2-exec2-{}-{}",
            std::process::id(),
            now_secs()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("a.txt");
        let dst = dir.join("sub").join("a.txt");
        std::fs::write(&src, b"data").expect("write");

        let report = execute(&[PlannedAction {
            from: src.clone(),
            to: Some(dst.clone()),
            action: Action::Move,
        }]);

        assert_eq!(report.success, 1);
        assert!(dst.exists(), "目标应存在");
        assert!(!src.exists(), "源应已移走");

        // 撤销日志应能读回。
        //
        // 但如果 `%LOCALAPPDATA%` 不可写（受限环境 / 沙箱），日志落不了盘，
        // `execute` 会**如实**把它记进 `failed`——这正是修复后的预期行为：
        // 以前是 `let _ = journal.save()` 静默吞掉，用户以为能撤销其实不能。
        if let Some(f) = report
            .failed
            .iter()
            .find(|f| f["reason"].as_str().is_some_and(|r| r.contains("撤销日志")))
        {
            println!("SKIP 撤销日志断言：环境不允许写 LOCALAPPDATA（{f}）");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let journal = UndoJournal::load(&report.undo_token).expect("journal should load");
        assert_eq!(journal.entries.len(), 1);
        assert_eq!(journal.entries[0].from, src.to_string_lossy());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(journal_path(&report.undo_token));
    }

    #[test]
    fn undo_journal_write_failure_is_reported_not_swallowed() {
        // 回归钉子：`let _ = journal.save();` 会让「文件已动但无法撤销」
        // 被当成成功。现在必须出现在 `failed` 里。
        //
        // 用一个不存在的 LOCALAPPDATA 强制 save 失败。
        let dir = std::env::temp_dir().join(format!("findx2-journal-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("a.txt");
        let dst = dir.join("b.txt");
        std::fs::write(&src, b"data").expect("write");

        // `undo_dir()` 读 LOCALAPPDATA；指向一个不可能建目录的位置。
        // 用环境变量隔离本测试（单线程执行，不会与并行测试互相影响）。
        let prev = std::env::var_os("LOCALAPPDATA");
        // 找一个父路径是普通文件的路径 → create_dir_all 必然失败。
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"x").expect("write blocker");
        unsafe { std::env::set_var("LOCALAPPDATA", &blocker) };

        let report = execute(&[PlannedAction {
            from: src.clone(),
            to: Some(dst.clone()),
            action: Action::Move,
        }]);

        // 恢复环境变量，避免污染同进程后续测试。
        unsafe {
            match prev {
                Some(v) => std::env::set_var("LOCALAPPDATA", v),
                None => std::env::remove_var("LOCALAPPDATA"),
            }
        }

        assert_eq!(report.success, 1, "文件移动本身应成功");
        assert!(
            report
                .failed
                .iter()
                .any(|f| f["reason"].as_str().is_some_and(|r| r.contains("撤销日志"))),
            "日志写失败必须出现在 failed 里，否则用户以为能撤销: {:?}",
            report.failed
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn execute_creates_missing_target_directory() {
        let dir = std::env::temp_dir().join(format!(
            "findx2-exec3-{}-{}",
            std::process::id(),
            now_secs()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("b.txt");
        let dst = dir.join("deep").join("nested").join("b.txt");
        std::fs::write(&src, b"data").expect("write");

        let report = execute(&[PlannedAction {
            from: src.clone(),
            to: Some(dst.clone()),
            action: Action::Move,
        }]);
        assert_eq!(report.success, 1);
        assert!(dst.exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(journal_path(&report.undo_token));
    }

    #[test]
    fn execute_reports_missing_source_without_failing_others() {
        let dir = std::env::temp_dir().join(format!(
            "findx2-exec4-{}-{}",
            std::process::id(),
            now_secs()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let real = dir.join("real.txt");
        std::fs::write(&real, b"x").expect("write");
        let ghost = dir.join("ghost.txt");
        let dst_real = dir.join("real2.txt");

        let report = execute(&[
            PlannedAction {
                from: ghost,
                to: Some(dir.join("ghost2.txt")),
                action: Action::Move,
            },
            PlannedAction {
                from: real,
                to: Some(dst_real.clone()),
                action: Action::Move,
            },
        ]);
        // 一项失败不影响另一项。
        assert_eq!(report.success, 1);
        assert!(dst_real.exists());

        // 业务失败应恰好一条（ghost 源不存在）。
        // 撤销日志写失败（受限环境下 LOCALAPPDATA 不可写）单独计，
        // 不应算进「源文件缺失」这类业务失败里。
        let business_failures: Vec<_> = report
            .failed
            .iter()
            .filter(|f| !f["reason"].as_str().is_some_and(|r| r.contains("撤销日志")))
            .collect();
        assert_eq!(business_failures.len(), 1, "业务失败应只有 ghost 一条: {:?}", report.failed);
        assert!(
            business_failures[0]["path"]
                .as_str()
                .is_some_and(|p| p.contains("ghost")),
            "失败项应是 ghost: {:?}",
            business_failures[0]
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(journal_path(&report.undo_token));
    }
}
