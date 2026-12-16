//! 托盘气泡冒烟验证：真的往系统托盘发一条通知。
//!
//! 运行：`cargo run -p findx2-notify --example balloon_smoke`
//!
//! 期望：任务栏右下角弹出「FindX 建库完成」气泡（Win10/11 会同时进通知中心）。
//! 在无交互桌面（Session 0 / 远程无桌面）上会打印 FAILED 并说明原因——
//! 这正是降级链依赖的行为：失败要能落盘补发，而不是 panic。


#[cfg(windows)]
mod imp {
use findx2_notify::{BalloonNotifier, Notice, NoticeKind, Notifier};

pub fn main() {
    let notice = Notice::new(
        NoticeKind::IndexBuildComplete,
        "FindX 建库完成",
        "C: 共 1,204,331 个文件（冒烟验证）",
    )
    .with_action("查看", "open://index");

    let notifier = BalloonNotifier::new();
    println!("available = {}", notifier.available());
    println!("title     = {}", notice.title_for_balloon());
    println!("body      = {}", notice.body_for_balloon());

    match notifier.show(&notice) {
        Ok(()) => println!("RESULT: SHOWN —— 气泡已交给 Shell"),
        Err(e) => println!("RESULT: FAILED —— {e}"),
    }
}
}

#[cfg(windows)]
fn main() {
    imp::main()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("此示例为 Windows 专属探测，当前平台跳过");
}
