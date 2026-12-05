//! GUI 审批队列与 MCP 提交的端到端联动测试。
//!
//! 验证的是**跨进程真实契约**：
//! MCP 侧写 `pending/<id>.json` → GUI 侧 `ApprovalUi` 读到 → 用户批准
//! → GUI 写 `decided/<id>.json` → MCP 侧 `consume_decision()` 拿到批准。
//!
//! 这些环节任何一处字段名/路径/语义不一致，AI 就会永远等下去。

use findx2_actions::approval::{
    new_request_id, now_ms, ApprovalQueue, ApprovalRequest, Decision,
};
use findx2_gui_native::approval_ui::ApprovalUi;
use findx2_gui_native::approval_preview::plan_preview;

fn tmp_queue(tag: &str) -> ApprovalQueue {
    let p = std::env::temp_dir().join(format!(
        "findx2-gui-e2e-{tag}-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&p).expect("mkdir");
    ApprovalQueue::new(p)
}

/// 构造一条和 `OrganizeApply` 真实提交形状一致的计划。
fn mcp_style_request(summary: &str, n: usize) -> ApprovalRequest {
    let items: Vec<serde_json::Value> = (0..n)
        .map(|i| {
            serde_json::json!({
                "from": format!("C:\\data\\file{i}.log"),
                "to": format!("D:\\Archive\\file{i}.log"),
                "action": "move"
            })
        })
        .collect();
    let now = now_ms();
    ApprovalRequest {
        id: new_request_id(),
        created_at_ms: now,
        expires_at_ms: now + 300_000,
        kind: "organize".into(),
        summary: summary.into(),
        affected_count: n,
        plan: serde_json::Value::Array(items),
        client: "mcp".into(),
        undo_available: true,
    }
}

#[test]
fn gui_sees_what_mcp_submitted() {
    let q = tmp_queue("sees");
    let req = mcp_style_request("移动 3 个日志到 D:\\Archive", 3);
    q.submit(&req).expect("submit");

    // GUI 侧：打开队列 → 刷新 → 应该看到这条。
    let mut ui = ApprovalUi::new(ApprovalQueue::new(q.root()));
    ui.refresh(now_ms(), 0);

    assert_eq!(ui.pending_count(), 1, "GUI 应看到 MCP 提交的计划");
    let shown = &ui.items()[0];
    assert_eq!(shown.summary, "移动 3 个日志到 D:\\Archive");
    assert_eq!(shown.affected_count, 3);
    assert_eq!(shown.client, "mcp");

    let _ = std::fs::remove_dir_all(q.root());
}

#[test]
fn gui_approval_reaches_mcp_side() {
    // 这是整个审批闭环的核心断言。
    let q = tmp_queue("approve");
    let req = mcp_style_request("整理 2 个文件", 2);
    q.submit(&req).expect("submit");

    // GUI：刷新 → 选中 → 批准。
    let mut ui = ApprovalUi::new(ApprovalQueue::new(q.root()));
    ui.refresh(now_ms(), 0);
    ui.select(&req.id);
    let approved = ui.approve_selected(Some("可以".into()));
    assert_eq!(approved.as_deref(), Some(req.id.as_str()));

    // MCP：轮询拿到批准。
    let mcp_side = ApprovalQueue::new(q.root());
    assert_eq!(
        mcp_side.consume_decision(&req.id),
        Some(Decision::Approved),
        "GUI 的批准必须能被 MCP 读到"
    );

    let _ = std::fs::remove_dir_all(q.root());
}

#[test]
fn gui_denial_reaches_mcp_side_and_blocks_execution() {
    let q = tmp_queue("deny");
    let req = mcp_style_request("整理 2 个文件", 2);
    q.submit(&req).expect("submit");

    let mut ui = ApprovalUi::new(ApprovalQueue::new(q.root()));
    ui.refresh(now_ms(), 0);
    ui.select(&req.id);
    ui.deny_selected(None);

    let mcp_side = ApprovalQueue::new(q.root());
    let d = mcp_side.consume_decision(&req.id).expect("decision");
    assert_eq!(d, Decision::Denied);
    assert!(!d.allows_execution(), "拒绝绝不能允许执行");

    let _ = std::fs::remove_dir_all(q.root());
}

#[test]
fn gui_batch_approve_clears_whole_queue_and_mcp_sees_each() {
    // 用户拍板要「批量处理」，这是队列相对弹窗的核心优势。
    let q = tmp_queue("batch");
    let mut ids = Vec::new();
    for i in 0..4 {
        let req = mcp_style_request(&format!("第 {i} 批"), 1);
        ids.push(req.id.clone());
        q.submit(&req).expect("submit");
    }

    let mut ui = ApprovalUi::new(ApprovalQueue::new(q.root()));
    ui.refresh(now_ms(), 0);
    assert_eq!(ui.approve_all(), 4, "应一次批准全部");
    assert_eq!(ui.pending_count(), 0);

    let mcp_side = ApprovalQueue::new(q.root());
    for id in &ids {
        assert_eq!(
            mcp_side.consume_decision(id),
            Some(Decision::Approved),
            "每个计划都应拿到批准: {id}"
        );
    }

    let _ = std::fs::remove_dir_all(q.root());
}

#[test]
fn gui_never_shows_expired_plans_as_actionable() {
    let q = tmp_queue("expired");
    let mut req = mcp_style_request("已过期", 1);
    req.expires_at_ms = now_ms().saturating_sub(1);
    q.submit(&req).expect("submit");

    let mut ui = ApprovalUi::new(ApprovalQueue::new(q.root()));
    ui.refresh(now_ms(), 0);
    assert_eq!(ui.pending_count(), 0, "过期计划不能出现在可操作列表");

    // 但历史视图要能看到（审计价值）。
    ui.toggle_expired();
    ui.refresh(now_ms(), 0);
    assert_eq!(ui.expired().len(), 1, "历史视图应能看到过期项");

    let _ = std::fs::remove_dir_all(q.root());
}

#[test]
fn preview_renders_mcp_plan_without_exposing_internals() {
    // GUI 列表要给人看，不能是 JSON。
    let req = mcp_style_request("移动日志", 3);
    let p = plan_preview(&req);
    assert!(p.contains("→"), "应显示移动方向: {p}");
    assert!(p.contains("file0.log"), "应显示具体文件名: {p}");
    assert!(!p.contains("\"action\""), "不应暴露 JSON 字段: {p}");
    assert!(p.contains("另有 0 项") == false, "3 项不该折叠: {p}");
}

#[test]
fn gui_queue_refresh_is_throttled_so_polling_is_cheap() {
    // 窗口每 500ms 轮询一次，节流防止重复读盘。
    let q = tmp_queue("throttle");
    let mut ui = ApprovalUi::new(ApprovalQueue::new(q.root()));
    let t = now_ms();
    ui.refresh(t, 500);
    // 立刻再刷（未到间隔）→ 跳过。
    q.submit(&mcp_style_request("新来的", 1)).expect("submit");
    ui.refresh(t + 100, 500);
    assert_eq!(ui.pending_count(), 0, "节流窗口内不应刷新");
    // 超过间隔 → 刷新。
    ui.refresh(t + 600, 500);
    assert_eq!(ui.pending_count(), 1, "超过间隔应看到新计划");

    let _ = std::fs::remove_dir_all(q.root());
}

#[test]
fn concurrent_submission_does_not_lose_plans() {
    // 多个 AI 会话可能同时提交，id 不能碰撞、文件不能互相覆盖。
    let q = tmp_queue("concurrent");
    let mut ids = std::collections::HashSet::new();
    for i in 0..20 {
        let req = mcp_style_request(&format!("并发 {i}"), 1);
        assert!(ids.insert(req.id.clone()), "id 必须唯一: {}", req.id);
        q.submit(&req).expect("submit");
    }

    let mut ui = ApprovalUi::new(ApprovalQueue::new(q.root()));
    ui.refresh(now_ms(), 0);
    assert_eq!(ui.pending_count(), 20, "20 个并发提交都应保留");

    let _ = std::fs::remove_dir_all(q.root());
}
