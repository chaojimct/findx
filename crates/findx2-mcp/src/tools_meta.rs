//! 标签与批量改名的 MCP 工具。
//!
//! ## 为什么这两个和 `organize_apply` 分开
//!
//! 它们的**副作用性质不同**：
//!
//! | 工具 | 改什么 | 可撤销 | 危险度 |
//! |---|---|---|---|
//! | `tag_apply` | 只改 FindX 自己的 `tags.json` | 再 toggle 一次 | 低 |
//! | `rename_apply` | 改文件名 | 反向改名 | 中 |
//! | `organize_apply` | 移动文件位置 | undo 日志 | 高 |
//!
//! `tag_apply` 其实**不动用户文件**，只改 FindX 的元数据——但它仍然走审批，
//! 因为「AI 悄悄给我 2000 个文件打了标签」也是用户该知道的事。
//! 区别在于它的撤销代价极低（不会丢数据），所以不需要 undo 日志。

use crate::jsonrpc::codes;
use crate::tool::{Tool, ToolContext, ToolError, ToolResult, ToolTier};
use findx2_actions::tags::{self, TagColor};
use serde_json::{json, Value};
use std::path::PathBuf;

/// 标签操作在审批队列里的超时（秒）。
///
/// 比 `organize_apply` 短：打标签不紧急，AI 不该为它挂太久。
const TAG_APPROVAL_TIMEOUT_SECS: u64 = 180;

/// `tag_apply`：给一批文件打/取消标签。
///
/// 只写 FindX 的 `tags.json`，**不碰用户文件本身**。
pub struct TagApply;

impl Tool for TagApply {
    fn name(&self) -> &'static str {
        "tag_apply"
    }

    fn description(&self) -> &'static str {
        "给一批文件添加或移除标签（**只改 FindX 的标签数据，不改文件本身**）。\
         标签可用于后续搜索过滤（`tag:名称`）。\
         会先提交用户审批；用户未批准则不修改任何标签。\
         重复添加同一标签是幂等的。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Apply
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "paths": {
                    "type": "array",
                    "description": "要打标签的文件绝对路径列表。",
                    "items": {"type": "string"},
                    "minItems": 1,
                    "maxItems": 5000
                },
                "tag": {
                    "type": "string",
                    "description": "标签名。不存在时会自动创建。"
                },
                "color": {
                    "type": "string",
                    "description": "新建标签时的颜色。",
                    "enum": ["red", "orange", "yellow", "green", "blue", "purple", "gray"],
                    "default": "blue"
                },
                "remove": {
                    "type": "boolean",
                    "description": "true = 移除标签，false = 添加标签。默认 false。",
                    "default": false
                }
            },
            "required": ["paths", "tag"]
        })
    }

    fn call(&self, ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let paths = args
            .get("paths")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ToolError::invalid_params("缺少 paths 数组"))?;
        if paths.is_empty() {
            return Err(ToolError::invalid_params("paths 为空"));
        }
        let tag_name = args
            .get("tag")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::invalid_params("tag 不能为空"))?;
        let remove = args
            .get("remove")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let color = args
            .get("color")
            .and_then(|v| v.as_str())
            .map(parse_color)
            .unwrap_or(TagColor::Blue);

        let targets: Vec<PathBuf> = paths
            .iter()
            .filter_map(|v| v.as_str())
            .map(PathBuf::from)
            .collect();
        if targets.is_empty() {
            return Err(ToolError::invalid_params("paths 中没有有效字符串"));
        }

        let action_word = if remove { "移除" } else { "添加" };
        let summary = format!(
            "为 {} 个文件{action_word}标签「{tag_name}」",
            targets.len()
        );

        // ── 审批闸门 ──────────────────────────────────────────
        let queue = findx2_actions::approval::ApprovalQueue::default_location()
            .ok_or_else(|| {
                ToolError::capability_disabled(
                    "无法确定审批目录（LOCALAPPDATA 未设置），拒绝修改标签",
                )
            })?;

        let now = findx2_actions::approval::now_ms();
        let request = findx2_actions::approval::ApprovalRequest {
            id: findx2_actions::approval::new_request_id(),
            created_at_ms: now,
            expires_at_ms: now + TAG_APPROVAL_TIMEOUT_SECS * 1000,
            kind: "tag".into(),
            summary: summary.clone(),
            affected_count: targets.len(),
            plan: json!(targets
                .iter()
                .map(|p| json!({
                    "from": p.to_string_lossy(),
                    "to": null,
                    "action": if remove { "untag" } else { "tag" },
                    "tag": tag_name,
                }))
                .collect::<Vec<_>>()),
            client: "mcp".into(),
            // 标签可再 toggle 回来，不需要 undo 日志。
            undo_available: false,
        };

        queue
            .submit(&request)
            .map_err(|e| ToolError::capability_disabled(format!("提交审批失败: {e}")))?;

        ctx.notifier.notify(findx2_notify::Notice::new(
            findx2_notify::NoticeKind::ApprovalPending,
            format!("AI 请求{action_word}标签"),
            summary.clone(),
        ));

        let decision = crate::tools_write::wait_for_decision_pub(
            &queue,
            &request.id,
            TAG_APPROVAL_TIMEOUT_SECS,
        );

        use findx2_actions::approval::Decision;
        match decision {
            Decision::Approved => {}
            Decision::Denied => {
                return Ok(json!({
                    "executed": false,
                    "reason": "用户拒绝了该操作",
                    "files_changed": 0,
                }))
            }
            Decision::TimedOut => {
                return Ok(json!({
                    "executed": false,
                    "reason": "审批超时（未在窗口期内处理），按拒绝处理",
                    "files_changed": 0,
                }))
            }
            Decision::Dismissed => {
                return Ok(json!({
                    "executed": false,
                    "reason": "用户关闭了审批窗口",
                    "files_changed": 0,
                }))
            }
        }

        // ── 执行：只改 tags.json ─────────────────────────────
        let mut store = tags::load_user();
        // 不存在就创建（AI 打新标签是正常用法）。
        let tag_id = match store.tag_by_name(tag_name) {
            Some(t) => t.id.clone(),
            None => {
                if remove {
                    // 移除一个不存在的标签 = 什么都没做，别创建空标签。
                    return Ok(json!({
                        "executed": true,
                        "files_changed": 0,
                        "note": format!("标签「{tag_name}」不存在，无需移除"),
                    }));
                }
                store.create(tag_name, color).id.clone()
            }
        };

        let mut changed = 0usize;
        let mut already = 0usize;
        for p in &targets {
            let key = tags::path_key(p);
            let has = store
                .tags_for(&key)
                .iter()
                .any(|t| t.id == tag_id);
            if remove {
                if has {
                    store.toggle(&key, &tag_id);
                    changed += 1;
                } else {
                    already += 1;
                }
            } else if has {
                already += 1;
            } else {
                store.toggle(&key, &tag_id);
                changed += 1;
            }
        }

        if let Err(e) = tags::save_to(&tags::store_path(), &store) {
            return Err(ToolError::new(
                codes::INTERNAL_ERROR,
                format!("保存标签失败: {e}"),
            ));
        }

        ctx.notifier.notify(findx2_notify::Notice::new(
            findx2_notify::NoticeKind::OperationComplete,
            format!("标签已{action_word}"),
            format!("{changed} 个文件 · 标签「{tag_name}」"),
        ));

        Ok(json!({
            "executed": true,
            "tag": tag_name,
            "tag_id": tag_id,
            "action": if remove { "remove" } else { "add" },
            "files_changed": changed,
            "already_in_state": already,
            "note": "只修改了 FindX 的标签数据，文件本身未被改动。",
        }))
    }
}

fn parse_color(s: &str) -> TagColor {
    match s {
        "red" => TagColor::Red,
        "orange" => TagColor::Orange,
        "yellow" => TagColor::Yellow,
        "green" => TagColor::Green,
        "blue" => TagColor::Blue,
        "purple" => TagColor::Purple,
        _ => TagColor::Gray,
    }
}

/// `rename_apply`：按规则批量改名。
///
/// 与 `organize_apply` 的区别：只改文件名，不移动位置。
/// 仍然走完整审批 + undo（改名也可能出错）。
pub struct RenameApply;

impl Tool for RenameApply {
    fn name(&self) -> &'static str {
        "rename_apply"
    }

    fn description(&self) -> &'static str {
        "按规则批量重命名文件（**会改文件名**，不移动位置）。\
         会先提交用户审批；未批准则不改动任何文件。\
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
                    "description": "rename_plan 返回的 items 原样传入。",
                    "items": {
                        "type": "object",
                        "properties": {
                            "from": {"type": "string"},
                            "to": {"type": "string"}
                        },
                        "required": ["from", "to"]
                    }
                },
                "summary": {
                    "type": "string",
                    "description": "给用户看的一句话摘要。"
                },
                "confirm_large": {
                    "type": "boolean",
                    "description": "超过 1000 个文件或 10 GB 必须显式传 true。"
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
            return Err(ToolError::invalid_params("items 为空"));
        }

        // 复用 organize 的计划解析（形状兼容：from/to/action）。
        let mut planned = Vec::with_capacity(items.len());
        for (i, it) in items.iter().enumerate() {
            let from = it
                .get("from")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::invalid_params(format!("items[{i}] 缺少 from")))?;
            let to = it
                .get("to")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::invalid_params(format!("items[{i}] 缺少 to")))?;
            planned.push(findx2_actions::organizer::PlannedAction {
                from: PathBuf::from(from),
                to: Some(PathBuf::from(to)),
                action: findx2_actions::organizer::Action::Rename,
            });
        }

        let summary = args
            .get("summary")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("重命名 {} 个文件", planned.len()));

        // L2 高危闸门（与 organize 同一套阈值）。
        let guard = crate::tools_write::check_large_operation(&planned);
        let confirmed = args
            .get("confirm_large")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if guard.requires_confirmation && !confirmed {
            return Err(ToolError::new(
                codes::APPROVAL_REQUIRED,
                format!(
                    "{}。这是高危操作，请先告知用户具体规模，\
                     确认后以 confirm_large=true 重试。未提交审批，文件名未被改动。",
                    guard.reason
                ),
            ));
        }

        crate::tools_write::submit_approve_and_execute(ctx, planned, summary, "rename")
    }
}
