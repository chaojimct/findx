//! 审批计划的展示转换：把 AI 提交的 JSON 计划变成人话。
//!
//! ## 为什么单独成模块
//!
//! 这些是纯函数，与 GPUI 无关。放在 `approval_window.rs`（GPUI 渲染文件）里
//! 会导致两个问题：
//! 1. `#[test]` 在 GPUI 宏展开下触发递归限制（实测报错）；
//! 2. 渲染文件里混业务逻辑，改 UI 时容易误伤。
//!
//! ## 为什么必须转换
//!
//! AI 提交的计划长这样：
//! ```json
//! [{"from":"C:\\a.txt","to":"D:\\Archive\\a.txt","action":"move"}]
//! ```
//! 直接给用户看是不可接受的——用户要判断的是「这些文件要不要动」，
//! 不是解析 JSON。所以转成：
//! ```text
//! C:\a.txt → D:\Archive\a.txt
//! C:\old.log → 回收站
//! ```

use findx2_actions::approval::ApprovalRequest;

/// 计划预览最多显示几项（其余折叠成「另有 N 项」）。
const PREVIEW_LIMIT: usize = 3;

/// 路径显示上限（字符数）。
const PATH_LIMIT: usize = 64;

/// 把计划压成多行人话预览。
pub fn plan_preview(req: &ApprovalRequest) -> String {
    let Some(items) = req.plan.as_array() else {
        return format!("{} 项操作", req.affected_count);
    };
    let mut lines: Vec<String> = Vec::new();
    for it in items.iter().take(PREVIEW_LIMIT) {
        let from = it.get("from").and_then(|v| v.as_str()).unwrap_or("?");
        let action = it.get("action").and_then(|v| v.as_str()).unwrap_or("?");
        let to = it.get("to").and_then(|v| v.as_str());
        let short_from = shorten_path(from);
        match (action, to) {
            ("move" | "rename", Some(t)) => {
                lines.push(format!("{short_from} → {}", shorten_path(t)));
            }
            ("recycle", _) => lines.push(format!("{short_from} → 回收站")),
            _ => lines.push(short_from),
        }
    }
    if items.len() > PREVIEW_LIMIT {
        lines.push(format!("…另有 {} 项", items.len() - PREVIEW_LIMIT));
    }
    lines.join("\n")
}

/// 路径太长时保留头尾、中间省略。
///
/// **保留尾部**很重要：文件名在尾部，那才是用户判断「这是什么文件」的依据。
pub fn shorten_path(p: &str) -> String {
    if p.chars().count() <= PATH_LIMIT {
        return p.to_string();
    }
    let chars: Vec<char> = p.chars().collect();
    let head: String = chars[..30].iter().collect();
    let tail: String = chars[chars.len() - 30..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req_with_plan(plan: serde_json::Value, count: usize) -> ApprovalRequest {
        ApprovalRequest {
            id: "t1".into(),
            created_at_ms: 0,
            expires_at_ms: u64::MAX,
            kind: "organize".into(),
            summary: "整理".into(),
            affected_count: count,
            plan,
            client: "cursor/1.0".into(),
            undo_available: true,
        }
    }

    #[test]
    fn preview_translates_move_to_human_readable_arrow() {
        let r = req_with_plan(
            serde_json::json!([{"from":"C:\\a.txt","to":"D:\\Archive\\a.txt","action":"move"}]),
            1,
        );
        let p = plan_preview(&r);
        assert!(p.contains("→"), "应显示为箭头: {p}");
        assert!(p.contains("a.txt"));
    }

    #[test]
    fn preview_translates_recycle_to_chinese_not_json() {
        // 用户看不懂 "action":"recycle"，必须变成人话。
        let r = req_with_plan(
            serde_json::json!([{"from":"C:\\old.log","to":null,"action":"recycle"}]),
            1,
        );
        let p = plan_preview(&r);
        assert!(p.contains("回收站"), "回收站应中文化: {p}");
        assert!(!p.contains("recycle"), "不应把内部枚举名暴露给用户: {p}");
    }

    #[test]
    fn preview_truncates_long_plans() {
        let items: Vec<serde_json::Value> = (0..10)
            .map(|i| {
                serde_json::json!({
                    "from": format!("C:\\f{i}.txt"),
                    "to": format!("D:\\f{i}.txt"),
                    "action": "move"
                })
            })
            .collect();
        let r = req_with_plan(serde_json::Value::Array(items), 10);
        let p = plan_preview(&r);
        assert!(p.contains("另有 7 项"), "长计划应折叠: {p}");
    }

    #[test]
    fn preview_handles_missing_plan_gracefully() {
        let r = req_with_plan(serde_json::Value::Null, 5);
        assert_eq!(plan_preview(&r), "5 项操作");
    }

    #[test]
    fn long_paths_are_shortened_in_the_middle() {
        let long = format!("C:\\{}\\target.txt", "a".repeat(200));
        let s = shorten_path(&long);
        assert!(s.chars().count() <= PATH_LIMIT, "应缩短: {}", s.chars().count());
        assert!(s.contains('…'));
        assert!(s.ends_with("target.txt"), "尾部（文件名）必须保留");
    }

    #[test]
    fn short_paths_are_untouched() {
        assert_eq!(shorten_path("C:\\a.txt"), "C:\\a.txt");
    }

    #[test]
    fn rename_action_also_shows_arrow() {
        let r = req_with_plan(
            serde_json::json!([{"from":"C:\\a.txt","to":"C:\\旧-a.txt","action":"rename"}]),
            1,
        );
        assert!(plan_preview(&r).contains("→"));
    }
}
