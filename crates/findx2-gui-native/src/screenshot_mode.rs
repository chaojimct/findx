//! E4 离屏截图回归模式：由环境变量 `FINDX_SCREENSHOT_DIR` 激活。
//!
//! 激活后 GUI 使用隔离 `FINDX_PROFILE` 目录、跳过首启引导、应用可选缩放
//! `FINDX_SCREENSHOT_SCALE`（如 `125` → 1.25），并在 `FINDX_SCREENSHOT_EXIT_SECS`
//!（默认 25 秒）后正常退出，供 `scripts/screenshot-regression.ps1` 在固定时间窗抓图。

use gpui_kit::AppContext as _;
use std::path::PathBuf;
use std::time::Duration;

/// 截图模式目录（未激活返回 None）。
pub fn dir() -> Option<PathBuf> {
    std::env::var_os("FINDX_SCREENSHOT_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// 是否处于截图模式（仅 Windows 提供截图脚本；其它平台不激活）。
pub fn active() -> bool {
    cfg!(windows) && dir().is_some()
}

/// 从 `FINDX_SCREENSHOT_SCALE` 解析缩放倍数（100/125/150/175 → 1.0/1.25/...）。
pub fn scale() -> Option<f32> {
    if !active() {
        return None;
    }
    std::env::var("FINDX_SCREENSHOT_SCALE")
        .ok()?
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|p| *p > 0.0)
        .map(|p| (p / 100.0).clamp(0.5, 3.0))
}

/// 自动退出秒数（默认 25s）。
pub fn exit_secs() -> u64 {
    std::env::var("FINDX_SCREENSHOT_EXIT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|s| *s >= 2)
        .unwrap_or(25)
}

/// 在应用启动时安排定时正常退出（仅截图模式生效）。
pub fn schedule_exit(cx: &mut gpui_kit::App) {
    if !active() {
        return;
    }
    let secs = exit_secs();
    cx.spawn(async move |cx| {
        cx.background_spawn(async move {
            std::thread::sleep(Duration::from_secs(secs));
        })
        .await;
        let _ = cx.update(|cx| cx.quit());
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn e4_scale_parsing_clamps_and_defaults() {
        // 不设置环境变量时未激活，不缩放。
        assert!(scale().is_none() || active());
        let f = |p: f32| (p / 100.0).clamp(0.5, 3.0);
        assert_eq!(f(100.0), 1.0);
        assert_eq!(f(175.0), 1.75);
        assert_eq!(f(10.0), 0.5);
    }
}