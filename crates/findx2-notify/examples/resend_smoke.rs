//! 真实补发冒烟：从「本机 + service」两个 spool 目录读通知并投递。
//!
//! 这不是单元测试——它**真的会弹托盘气泡**，用于人工确认
//! 「service 在 Session 0 攒下的通知能到达用户桌面」这条链路通了。
//!
//! 跑法：
//! ```text
//! cargo run -p findx2-notify --example resend_smoke
//! ```

use findx2_notify::{default_dispatcher, resend_source_dirs};

fn main() {
    let dirs = resend_source_dirs();
    println!("== 补发源目录 ==");
    for d in &dirs {
        let exists = d.exists();
        let count = if exists {
            std::fs::read_to_string(d.join("pending.jsonl"))
                .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
                .unwrap_or(0)
        } else {
            0
        };
        println!(
            "  {} [{}] 待补发 {count} 条",
            d.display(),
            if exists { "存在" } else { "不存在" }
        );
    }

    let mut d = default_dispatcher();
    let (shown, failed) = d.resend_from_dirs(&dirs);
    println!();
    println!("== 结果 ==");
    println!("  成功投递: {shown}");
    println!("  仍失败:   {failed}");
    if shown > 0 {
        println!("  RESULT: DELIVERED —— 应能看到托盘气泡");
    } else if failed > 0 {
        println!("  RESULT: STILL_PENDING —— 通知保留在盘上");
    } else {
        println!("  RESULT: NOTHING —— 没有待补发通知");
    }
}
