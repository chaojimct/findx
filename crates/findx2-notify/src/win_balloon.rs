//! Windows 托盘气泡投递（`NIF_INFO`）。
//!
//! ## 为什么必须自建隐藏窗口
//!
//! 当前 GUI 的托盘图标挂在**主窗口**上（见 `findx2-gui-native::native_tray`），
//! GUI 一关图标就没了。而「索引建库完成」这类通知往往在 GUI 没开时产生。
//! 所以这里自建一个隐藏的 `HWND_MESSAGE` 窗口 + 独立图标实例：
//! - 不依赖 GUI 生命周期；
//! - `uID` 与 GUI 的 `uID = 1` 不同，两个图标可以并存互不干扰。
//!
//! ## 线程模型
//!
//! 窗口消息必须由创建它的线程泵。这里每条 `show()` 都在调用线程上
//! 同步创建窗口→加图标→发气泡→移除图标→销毁窗口。
//!
//! 这看起来浪费（每次建窗口），但：
//! - 通知频率极低（一次建库、一次批量操作），不是热路径；
//! - 避免长期持有消息循环线程与它带来的退出清理问题；
//! - 气泡本身由 Shell 持有，窗口销毁不影响已弹出的气泡显示。
//!
//! 关键点：`Shell_NotifyIconW(NIM_MODIFY)` 之后必须让消息泵跑一会儿，
//! 否则窗口立刻销毁会导致气泡来不及显示。这里用 `PeekMessage` 泵 ~50ms。

#![cfg(windows)]

use crate::delivery::Notifier;
use crate::model::{Notice, Severity};
use std::mem::size_of;
use windows::core::w;
use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO,
    NIIF_NONE, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    NOTIFY_ICON_INFOTIP_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, HWND_MESSAGE,
    MSG, PM_REMOVE, WINDOW_EX_STYLE, WS_OVERLAPPED,
};

/// 通知图标的 `uID`。必须与 GUI 托盘的 `uID = 1` 区分开，
/// 否则两个进程会抢同一个图标槽。
const NOTIFY_ICON_ID: u32 = 0x464E_5832; // "FNX2"

/// 托盘气泡投递器。
///
/// `available()` 恒为 `true`：Windows 上即使 Shell 暂时不可用，
/// 也应该尝试一次（用户可能刚重启 Explorer），失败再落盘。
pub struct BalloonNotifier {
    /// 气泡显示后保持消息泵的毫秒数。太小气泡可能来不及渲染。
    pump_ms: u64,
}

impl BalloonNotifier {
    /// 使用默认消息泵时长创建投递器。
    pub fn new() -> Self {
        Self { pump_ms: 120 }
    }

    /// 仅供测试：缩短泵时长。
    #[cfg(test)]
    fn with_pump_ms(ms: u64) -> Self {
        Self { pump_ms: ms }
    }
}

impl Default for BalloonNotifier {
    fn default() -> Self {
        Self::new()
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn info_flags(sev: Severity) -> NOTIFY_ICON_INFOTIP_FLAGS {
    match sev {
        Severity::Info => NIIF_INFO,
        Severity::Success => NIIF_NONE,
        Severity::Warning => NIIF_WARNING,
        Severity::Error => NIIF_ERROR,
    }
}

impl Notifier for BalloonNotifier {
    fn available(&self) -> bool {
        true
    }

    fn show(&self, notice: &Notice) -> Result<(), String> {
        unsafe { show_balloon(notice, self.pump_ms) }
    }
}

unsafe fn show_balloon(notice: &Notice, pump_ms: u64) -> Result<(), String> {
    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(None)
            .map_err(|e| format!("GetModuleHandleW 失败: {e}"))?
            .into();

        // 用系统预注册的 "STATIC" 类，避免自己 RegisterClassW
        // （那需要 Win32_Graphics_Gdi feature，而本 crate 不想为了一个通知
        // 拖进整个 GDI）。HWND_MESSAGE = 只收消息、不显示、不进任务栏。
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("FindX 通知"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            None,
        )
        .map_err(|e| format!("创建通知窗口失败: {e}"))?;

        let mut data = NOTIFYICONDATAW::default();
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = NOTIFY_ICON_ID;

        // 先加图标（带 message 回调，保证图标可被 Shell 管理）。
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = 0;
        let tip = wide("FindX");
        for (out, ch) in data.szTip.iter_mut().take(127).zip(tip.iter()) {
            *out = *ch;
        }
        if Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
            // 图标已在。现在填气泡内容再 MODIFY。
            let title = wide(notice.title_for_balloon());
            let body = wide(&notice.body_for_balloon());
            for (out, ch) in data.szInfoTitle.iter_mut().zip(title.iter()) {
                *out = *ch;
            }
            for (out, ch) in data.szInfo.iter_mut().zip(body.iter()) {
                *out = *ch;
            }
            data.uFlags = NIF_INFO;
            data.dwInfoFlags = info_flags(notice.severity);

            let modified = Shell_NotifyIconW(NIM_MODIFY, &data).as_bool();
            // 让消息泵跑一小会儿，否则窗口立刻销毁气泡可能来不及显示。
            pump_for(pump_ms);
            // 清理图标（气泡已交给 Shell，移除图标不影响它）。
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            let _ = DestroyWindow(hwnd);

            if modified {
                return Ok(());
            }
            return Err("Shell_NotifyIconW(NIM_MODIFY) 未生效".into());
        }

        let _ = DestroyWindow(hwnd);
        Err("Shell_NotifyIconW(NIM_ADD) 失败（Shell 可能未运行）".into())
    }
}

/// 在当前线程泵消息 `ms` 毫秒。用 `PeekMessage` 轮询而不是阻塞 `GetMessage`，
/// 避免在无消息时卡住调用方。
unsafe fn pump_for(ms: u64) {
    unsafe {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        let mut msg = MSG::default();
        while std::time::Instant::now() < deadline {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NoticeKind;

    #[test]
    fn severity_maps_to_distinct_balloon_icons() {
        assert_eq!(info_flags(Severity::Info), NIIF_INFO);
        assert_eq!(info_flags(Severity::Success), NIIF_NONE);
        assert_eq!(info_flags(Severity::Warning), NIIF_WARNING);
        assert_eq!(info_flags(Severity::Error), NIIF_ERROR);
    }
    /// 冒烟：真的往系统托盘发一条气泡。
    ///
    /// 在无交互桌面（Session 0 / CI）上 Shell 不可用，此时必须**干净地返回 Err**
    /// 而不是 panic —— 这正是降级链依赖的行为。
    #[test]
    fn show_returns_err_without_panicking_when_shell_unavailable() {
        let n = Notice::new(NoticeKind::IndexBuildComplete, "建库完成", "C: 1 文件");
        let notifier = BalloonNotifier::with_pump_ms(10);
        match notifier.show(&n) {
            Ok(()) => { /* 有交互桌面：气泡已发 */ }
            Err(e) => assert!(!e.is_empty(), "失败必须带原因，供落盘降级记录"),
        }
    }

    #[test]
    fn notifier_reports_available_even_before_first_show() {
        // available() 恒 true：Shell 可能刚重启，值得试一次。
        assert!(BalloonNotifier::new().available());
    }
}
