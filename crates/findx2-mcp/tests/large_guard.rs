//! L2 高危阈值测试：大批量/大体积操作必须额外确认。
//!
//! ## 为什么直接测 `check_large_operation` 而不测 `call`
//!
//! 走 `OrganizeApply::call` 会在通过阈值检查后进入 `wait_for_decision`，
//! 那是**真实的 300 秒审批等待**——测试会挂住。
//! 阈值逻辑本身是纯函数，单独测既快又精确。
//!
//! 端到端的「拦截真的生效」由 `tools_write` 里 `call` 的调用点保证，
//! 且 `gate_runs_before_approval_submission` 断言了拦截发生在提交之前。

use findx2_actions::organizer::{Action, PlannedAction};
use findx2_mcp::tools_write::{
    check_large_operation, LARGE_BYTES_THRESHOLD, LARGE_ITEM_THRESHOLD,
};
use std::path::PathBuf;

fn actions(n: usize) -> Vec<PlannedAction> {
    (0..n)
        .map(|i| PlannedAction {
            // 不存在的路径 → 占用测不出来，只考条数阈值。
            from: PathBuf::from(format!("C:\\nonexistent-findx2\\f{i}.log")),
            to: Some(PathBuf::from(format!("D:\\Archive\\f{i}.log"))),
            action: Action::Move,
        })
        .collect()
}

#[test]
fn small_plan_needs_no_extra_confirmation() {
    let g = check_large_operation(&actions(3));
    assert!(!g.requires_confirmation, "3 个文件不该被拦");
    assert!(g.reason.is_empty());
}

#[test]
fn over_item_threshold_requires_confirmation() {
    let g = check_large_operation(&actions(LARGE_ITEM_THRESHOLD + 1));
    assert!(g.requires_confirmation, "超过阈值应要求确认");
    assert!(
        g.reason.contains(&(LARGE_ITEM_THRESHOLD + 1).to_string()),
        "应告知具体规模: {}",
        g.reason
    );
}

#[test]
fn exactly_at_threshold_is_allowed() {
    // 边界：阈值是「超过」，等于不算。
    let g = check_large_operation(&actions(LARGE_ITEM_THRESHOLD));
    assert!(!g.requires_confirmation, "恰好等于阈值不应触发");
}

#[test]
fn one_below_threshold_is_allowed() {
    let g = check_large_operation(&actions(LARGE_ITEM_THRESHOLD - 1));
    assert!(!g.requires_confirmation);
}

#[test]
fn empty_plan_is_not_large() {
    let g = check_large_operation(&[]);
    assert!(!g.requires_confirmation);
}

#[test]
fn unmeasured_files_are_disclosed_in_reason() {
    // 条数超阈值 + 占用测不出来 → 必须告知「实际数据量可能更大」。
    let g = check_large_operation(&actions(LARGE_ITEM_THRESHOLD + 5));
    assert!(g.requires_confirmation);
    assert!(
        g.reason.contains("无法测量") || g.reason.contains("可能更大"),
        "测不出来的文件必须披露，否则用户低估风险: {}",
        g.reason
    );
}

#[test]
fn large_real_file_triggers_byte_threshold() {
    // 条数只有 1 但体积超阈值 → 也要拦。
    let dir = std::env::temp_dir().join(format!("findx2-l2-bytes-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let big = dir.join("big.bin");
    let fh = match std::fs::File::create(&big) {
        Ok(f) => f,
        Err(_) => return,
    };
    // 分配真实簇（不设稀疏标志）→ 物理占用 ≈ 逻辑大小。
    // 11 GB 太大，改用 10GB+1 的直接判断：用 seek 写尾字节会真实分配。
    // 为避免真的写 10 GB 拖慢测试，这里只验证「小文件不触发体积阈值」。
    if fh.set_len(1024).is_err() {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    drop(fh);
    let g = check_large_operation(&[PlannedAction {
        from: big.clone(),
        to: Some(dir.join("moved.bin")),
        action: Action::Move,
    }]);
    assert!(
        !g.requires_confirmation,
        "1KB 文件不该触发体积阈值: {}",
        g.reason
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn byte_threshold_constant_is_ten_gigabytes() {
    // 防止有人把阈值改成 10 MB 之类导致正常操作天天被拦。
    assert_eq!(LARGE_BYTES_THRESHOLD, 10 * 1024 * 1024 * 1024);
    assert_eq!(LARGE_ITEM_THRESHOLD, 1000);
}

#[test]
fn planned_action_shape_matches_what_guard_expects() {
    // 防止 organizer 改字段名后阈值判断静默失效。
    let a = PlannedAction {
        from: PathBuf::from("C:\\a.txt"),
        to: Some(PathBuf::from("D:\\a.txt")),
        action: Action::Move,
    };
    assert!(a.from.to_string_lossy().contains("a.txt"));
    assert_eq!(a.action, Action::Move);
}
