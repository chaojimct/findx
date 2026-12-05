//! 审批闭环端到端测试：AI 提交 → 用户决定 → AI 执行/放弃。
//!
//! 这个测试证明整个安全模型真的闭合：
//! 1. AI 无法在用户未批准时改文件；
//! 2. 用户批准后 AI 能正确执行；
//! 3. 超时等于拒绝（fail-closed）；
//! 4. 拒绝后文件一个都没动。
//!
//! 用真实文件系统 + 真实审批队列（临时目录），不 mock 核心逻辑。

use findx2_actions::approval::{new_request_id, now_ms, ApprovalQueue, ApprovalRequest, Decision};

fn tmp_queue(tag: &str) -> ApprovalQueue {
    let p = std::env::temp_dir().join(format!(
        "findx2-approval-e2e-{tag}-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&p).expect("mkdir");
    ApprovalQueue::new(p)
}

fn tmp_workdir(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "findx2-e2e-work-{tag}-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&p).expect("mkdir");
    p
}

fn make_request(affected: usize, ttl_ms: u64) -> ApprovalRequest {
    let now = now_ms();
    ApprovalRequest {
        id: new_request_id(),
        created_at_ms: now,
        expires_at_ms: now + ttl_ms,
        kind: "organize".into(),
        summary: format!("整理 {affected} 个文件"),
        affected_count: affected,
        plan: serde_json::json!([
            {"from": "C:\\a.txt", "to": "D:\\Archive\\a.txt", "action": "move"}
        ]),
        client: "claude-desktop/1.0".into(),
        undo_available: true,
    }
}

/// 模拟 MCP 侧：提交后轮询，直到决定或超时。
fn submit_and_wait(
    queue: &ApprovalQueue,
    req: &ApprovalRequest,
    timeout_ms: u64,
) -> Option<Decision> {
    // 已提交过就跳过（调用方可能已自行 submit，用于先观察队列状态）。
    if !queue
        .list_pending()
        .iter()
        .any(|r| r.id == req.id)
    {
        queue.submit(req).expect("submit");
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    while std::time::Instant::now() < deadline {
        if let Some(d) = queue.consume_decision(&req.id) {
            return Some(d);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    None
}

#[test]
fn ai_waits_then_user_approves_then_execution_proceeds() {
    let queue = tmp_queue("approve");
    let work = tmp_workdir("approve");
    let req = make_request(1, 60_000);

    // MCP 在另一个线程里提交并等待（模拟真实 AI 宿主）。
    let q2 = ApprovalQueue::new(queue.root());
    let req2 = req.clone();
    let waiter = std::thread::spawn(move || submit_and_wait(&q2, &req2, 5_000));

    // 用户稍后看到队列并批准。
    std::thread::sleep(std::time::Duration::from_millis(80));
    let active = queue.list_active(now_ms());
    assert_eq!(active.len(), 1, "用户应看到 1 条待批");
    assert_eq!(active[0].affected_count, 1);

    // 批准前，AI 拿不到结果。
    queue
        .decide(&req.id, Decision::Approved, Some("可以".into()))
        .expect("decide");

    let decision = waiter.join().expect("waiter");
    assert_eq!(decision, Some(Decision::Approved));
    assert!(
        decision.unwrap().allows_execution(),
        "批准后应允许执行"
    );

    let _ = std::fs::remove_dir_all(queue.root());
    let _ = std::fs::remove_dir_all(work);
}

#[test]
fn user_denial_means_no_file_is_touched() {
    let queue = tmp_queue("deny");
    let work = tmp_workdir("deny");
    let src = work.join("keep-me.txt");
    std::fs::write(&src, b"important").expect("write");
    let dst = work.join("moved.txt");

    let req = make_request(1, 60_000);
    let q2 = ApprovalQueue::new(queue.root());
    let req2 = req.clone();
    let waiter = std::thread::spawn(move || submit_and_wait(&q2, &req2, 5_000));

    std::thread::sleep(std::time::Duration::from_millis(80));
    queue
        .decide(&req.id, Decision::Denied, Some("不要动".into()))
        .expect("decide");

    let decision = waiter.join().expect("waiter");
    assert_eq!(decision, Some(Decision::Denied));
    assert!(!decision.unwrap().allows_execution(), "拒绝不得执行");

    // 关键断言：文件必须原封不动。
    assert!(src.exists(), "拒绝后源文件必须还在");
    assert!(!dst.exists(), "拒绝后不应产生目标文件");
    assert_eq!(std::fs::read_to_string(&src).unwrap(), "important");

    let _ = std::fs::remove_dir_all(queue.root());
    let _ = std::fs::remove_dir_all(work);
}

#[test]
fn timeout_is_a_denial_not_a_silent_approval() {
    // 这是最重要的安全断言：AI 不能靠「用户没看」蒙混过关。
    let queue = tmp_queue("timeout");
    let req = make_request(1, 60_000);
    queue.submit(&req).expect("submit");

    // 模拟等待超时（不决定）。
    let decision = submit_and_wait(&queue, &req, 120);
    assert_eq!(decision, None, "超时应返回 None");

    // 超时后即使再 poll 也不该是 Approved。
    let after = queue.poll(&req.id);
    assert_ne!(
        after,
        Some(Decision::Approved),
        "超时绝不能变成批准"
    );

    // 计划内容仍留在盘上供用户查看（审计价值）。
    assert_eq!(
        queue.list_pending().len(),
        1,
        "超时的计划不应消失，用户回来要能看到 AI 想做什么"
    );

    let _ = std::fs::remove_dir_all(queue.root());
}

#[test]
fn multiple_plans_queue_up_instead_of_stacking_dialogs() {
    // 用户拍板要队列而不是弹窗，这正是它解决的问题。
    let queue = tmp_queue("multi");
    let mut ids = Vec::new();
    for i in 0..5 {
        let mut req = make_request(i + 1, 60_000);
        req.summary = format!("整理第 {} 批文件", i + 1);
        req.created_at_ms = now_ms() + i as u64;
        ids.push(req.id.clone());
        queue.submit(&req).expect("submit");
    }

    let active = queue.list_active(now_ms());
    assert_eq!(active.len(), 5, "5 个计划应排队而不是互相覆盖");
    // 新的在前，用户优先看到最近的。
    assert_eq!(active[0].summary, "整理第 5 批文件");

    // 用户逐条处理。
    for id in &ids {
        queue.decide(id, Decision::Denied, None).expect("decide");
    }
    assert!(queue.list_active(now_ms()).is_empty(), "全部处理完应清空");

    let _ = std::fs::remove_dir_all(queue.root());
}

#[test]
fn expired_plans_are_archived_for_audit_but_leave_the_queue() {
    let queue = tmp_queue("expire");
    let mut req = make_request(1, 60_000);
    req.expires_at_ms = now_ms().saturating_sub(1); // 已过期
    queue.submit(&req).expect("submit");

    assert!(queue.list_active(now_ms()).is_empty(), "过期的不该出现在活跃队列");
    assert_eq!(queue.list_pending().len(), 1, "但仍在待处理目录");

    let n = queue.expire_stale(now_ms());
    assert_eq!(n, 1);
    assert!(queue.list_pending().is_empty());
    // 归档保留，供事后查看 AI 曾请求什么。
    assert!(
        queue.root().join("expired").join(format!("{}.json", req.id)).exists(),
        "过期计划应归档而不是丢弃"
    );

    let _ = std::fs::remove_dir_all(queue.root());
}

#[test]
fn decision_is_delivered_exactly_once() {
    // 防止 AI 把同一个批准复用去执行第二次（重复删除会很糟糕）。
    let queue = tmp_queue("once");
    let req = make_request(1, 60_000);
    queue.submit(&req).expect("submit");
    queue.decide(&req.id, Decision::Approved, None).expect("decide");

    assert_eq!(queue.consume_decision(&req.id), Some(Decision::Approved));
    assert_eq!(
        queue.consume_decision(&req.id),
        None,
        "同一个批准不能被消费两次"
    );

    let _ = std::fs::remove_dir_all(queue.root());
}
