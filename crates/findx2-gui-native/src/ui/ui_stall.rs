//! `FINDX_TRACE_STALL=1`（或毫秒数）：UI 线程被卡住超过阈值时打一行日志。
//!
//! 做法（借自 rustyfiles 的 `ui_stall`）：在 UI 线程上向后台定时器要一个 10ms 后的唤醒；
//! 唤醒只能等 UI 线程空下来才轮得到，晚到多久就是被占用了多久。不读窗口、不读磁盘。
//! 默认关闭时只多一次环境变量查询，没有常驻任务。
//!
//! 用法：`FINDX_TRACE_STALL=30 target\\debug\\findx2-gui-native.exe --live 2> stall.log`

use std::time::{Duration, Instant};

use gpui_kit::*;

const TICK: Duration = Duration::from_millis(10);
const DEFAULT_LIMIT_MS: u64 = 50;

/// 环境变量里的阈值：毫秒数；`1`/`true`/`on` 之类的开关值用默认 50ms。
fn limit_from(text: &str) -> Duration {
    match text.trim().parse::<u64>() {
        Ok(ms) if ms >= 10 => Duration::from_millis(ms),
        _ => Duration::from_millis(DEFAULT_LIMIT_MS),
    }
}

/// 一次 tick 实际用了 `took`，扣掉本来的 10ms，剩下的就是 UI 线程被占用的时间。
fn held(took: Duration) -> Duration {
    took.saturating_sub(TICK)
}

/// 启动看门狗（全进程一次）。多窗口时只有第一个窗口生效。
pub fn start<T: 'static>(cx: &mut Context<T>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    let Some(text) = std::env::var_os("FINDX_TRACE_STALL") else {
        return;
    };
    let limit = limit_from(&text.to_string_lossy());
    eprintln!(
        "[stall] trace on: UI thread held for more than {} ms is logged",
        limit.as_millis()
    );
    cx.spawn(async move |_, cx| {
        let mut longest = Duration::ZERO;
        loop {
            let t = Instant::now();
            cx.background_executor().timer(TICK).await;
            let late = held(t.elapsed());
            if late >= limit {
                longest = longest.max(late);
                eprintln!(
                    "[stall] ui stall: held {} ms (longest so far {} ms)",
                    late.as_millis(),
                    longest.as_millis()
                );
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::{held, limit_from};
    use std::time::Duration;

    #[test]
    fn the_limit_reads_a_number_or_falls_back() {
        assert_eq!(limit_from("1"), Duration::from_millis(50));
        assert_eq!(limit_from("true"), Duration::from_millis(50));
        assert_eq!(limit_from(""), Duration::from_millis(50));
        assert_eq!(limit_from(" 200 "), Duration::from_millis(200));
        assert_eq!(limit_from("10"), Duration::from_millis(10));
    }

    #[test]
    fn a_tick_that_came_on_time_held_nothing() {
        assert_eq!(held(Duration::from_millis(9)), Duration::ZERO);
        assert_eq!(held(Duration::from_millis(10)), Duration::ZERO);
        assert_eq!(held(Duration::from_millis(1510)), Duration::from_millis(1500));
    }
}
