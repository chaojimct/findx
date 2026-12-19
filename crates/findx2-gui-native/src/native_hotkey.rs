//! X1：全局呼出快捷键（默认双击 Ctrl）。
//!
//! 用 `WH_KEYBOARD_LL` 低级键盘钩子（不注册系统热键、不改注册表）：
//! - 连续两次 Ctrl 按下（间隔 ≤ 400 ms，中间没有其它按键）→ 向托盘事件通道发送
//!   `Event::Show`，主窗口据此显示、置前并聚焦搜索框；
//! - 忽略注入按键（`LLKHF_INJECTED`），不拦截事件（始终 `CallNextHookEx`）；
//! - 钩子线程自带消息循环，`Drop` 时 `PostThreadMessageW(WM_QUIT)` 优雅退出并卸载。
//!
//! 纯状态机 [`DoubleCtrlDetector`] 独立可测，不依赖真实键盘。

use std::cell::RefCell;
use std::sync::mpsc::SyncSender;
use std::thread::JoinHandle;

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_LCONTROL, VK_RCONTROL};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PostThreadMessageW,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::native_tray::Event;

/// 双击 Ctrl 的有效时间窗（毫秒）。
pub const DOUBLE_CTRL_WINDOW_MS: u64 = 400;

/// 纯状态机：判断「两次 Ctrl 按下」是否构成双击 Ctrl。
#[derive(Debug, Clone)]
pub struct DoubleCtrlDetector {
    window_ms: u64,
    last_ctrl_down_ms: Option<u64>,
    ctrl_down: bool,
}

impl DoubleCtrlDetector {
    pub fn new(window_ms: u64) -> Self {
        Self {
            window_ms,
            last_ctrl_down_ms: None,
            ctrl_down: false,
        }
    }

    /// 输入一个按键事件；返回 `true` 表示本次事件构成双击 Ctrl。
    ///
    /// - `is_ctrl`：左/右 Ctrl；
    /// - `down`：按下为 true、抬起为 false；
    /// - `now_ms`：单调毫秒时间戳。
    pub fn on_key(&mut self, is_ctrl: bool, down: bool, now_ms: u64) -> bool {
        if !is_ctrl {
            // 中间按过其它键：本次双击序列作废。
            if down {
                self.last_ctrl_down_ms = None;
            }
            return false;
        }
        if down {
            if self.ctrl_down {
                // 按住 Ctrl 的自动重复不算新的一次。
                return false;
            }
            self.ctrl_down = true;
            let triggered = self
                .last_ctrl_down_ms
                .is_some_and(|prev| now_ms.saturating_sub(prev) <= self.window_ms);
            if triggered {
                self.last_ctrl_down_ms = None;
            } else {
                self.last_ctrl_down_ms = Some(now_ms);
            }
            triggered
        } else {
            self.ctrl_down = false;
            false
        }
    }
}

/// 全局呼出快捷键模式（偏好字段 `quickSearchHotkey`，默认 `double-ctrl`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyMode {
    DoubleCtrl,
    DoubleAlt,
    CtrlAltSpace,
    Off,
}

impl HotkeyMode {
    pub fn parse(pref: &str) -> Self {
        match pref.trim().to_ascii_lowercase().as_str() {
            "double-alt" => Self::DoubleAlt,
            "ctrl-alt-space" | "ctrl+alt+space" => Self::CtrlAltSpace,
            "off" | "none" | "disabled" => Self::Off,
            _ => Self::DoubleCtrl,
        }
    }
}

/// Ctrl+Alt+Space 组合键检测状态机。
#[derive(Debug, Default, Clone)]
pub struct ChordDetector {
    ctrl: bool,
    alt: bool,
    space_down: bool,
}

impl ChordDetector {
    pub fn on_key(&mut self, key: ChordKey, down: bool) -> bool {
        match key {
            ChordKey::Ctrl => {
                self.ctrl = down;
                false
            }
            ChordKey::Alt => {
                self.alt = down;
                false
            }
            ChordKey::Space => {
                if down {
                    let fired = self.ctrl && self.alt && !self.space_down;
                    self.space_down = true;
                    fired
                } else {
                    self.space_down = false;
                    false
                }
            }
            ChordKey::Other => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChordKey {
    Ctrl,
    Alt,
    Space,
    Other,
}

struct HookState {
    mode: HotkeyMode,
    detector: DoubleCtrlDetector,
    chord: ChordDetector,
    tx: SyncSender<Event>,
}

thread_local! {
    static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

fn is_ctrl_vk(vk: u32) -> bool {
    vk == VK_CONTROL.0 as u32 || vk == VK_LCONTROL.0 as u32 || vk == VK_RCONTROL.0 as u32
}

fn is_alt_vk(vk: u32) -> bool {
    vk == windows::Win32::UI::Input::KeyboardAndMouse::VK_MENU.0 as u32
        || vk == windows::Win32::UI::Input::KeyboardAndMouse::VK_LMENU.0 as u32
        || vk == windows::Win32::UI::Input::KeyboardAndMouse::VK_RMENU.0 as u32
}

fn is_space_vk(vk: u32) -> bool {
    vk == windows::Win32::UI::Input::KeyboardAndMouse::VK_SPACE.0 as u32
}

unsafe extern "system" fn keyboard_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let msg = wp.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if is_down || is_up {
            let kb = unsafe { &*(lp.0 as *const KBDLLHOOKSTRUCT) };
            let injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
            if !injected {
                let vk = kb.vkCode;
                let now = kb.time as u64;
                let fired = HOOK_STATE.with(|cell| {
                    let mut guard = cell.borrow_mut();
                    let Some(st) = guard.as_mut() else { return false };
                    match st.mode {
                        HotkeyMode::Off => false,
                        HotkeyMode::DoubleCtrl => st.detector.on_key(is_ctrl_vk(vk), is_down, now),
                        HotkeyMode::DoubleAlt => st.detector.on_key(is_alt_vk(vk), is_down, now),
                        HotkeyMode::CtrlAltSpace => {
                            let key = if is_ctrl_vk(vk) {
                                ChordKey::Ctrl
                            } else if is_alt_vk(vk) {
                                ChordKey::Alt
                            } else if is_space_vk(vk) {
                                ChordKey::Space
                            } else {
                                ChordKey::Other
                            };
                            st.chord.on_key(key, is_down)
                        }
                    }
                });
                if fired {
                    HOOK_STATE.with(|cell| {
                        if let Some(st) = cell.borrow().as_ref() {
                            let _ = st.tx.try_send(Event::Show);
                        }
                    });
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

/// 已安装的全局双击 Ctrl 钩子；`Drop` 时退出钩子线程。
pub struct GlobalHotkeys {
    thread_id: u32,
    handle: Option<JoinHandle<()>>,
}

impl GlobalHotkeys {
    /// 是否仍在运行（钩子线程未意外退出）。
    pub fn is_running(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_finished())
    }
}

impl Drop for GlobalHotkeys {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// 启动全局呼出监听：按 `mode` 触发时向 `tx` 发送 `Event::Show`。
/// 安装失败（钩子被拒等）返回 `None`，不影响主程序其它功能；`Off` 直接返回 `None`。
pub fn start(tx: SyncSender<Event>, mode: HotkeyMode) -> Option<GlobalHotkeys> {
    if mode == HotkeyMode::Off {
        return None;
    }
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Option<u32>>();
    let handle = std::thread::Builder::new()
        .name("findx-double-ctrl".into())
        .spawn(move || unsafe {
            let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0) {
                Ok(h) => h,
                Err(_) => {
                    let _ = ready_tx.send(None);
                    return;
                }
            };
            let thread_id = GetCurrentThreadId();
            HOOK_STATE.with(|cell| {
                *cell.borrow_mut() = Some(HookState {
                    mode,
                    detector: DoubleCtrlDetector::new(DOUBLE_CTRL_WINDOW_MS),
                    chord: ChordDetector::default(),
                    tx,
                });
            });
            let _ = ready_tx.send(Some(thread_id));
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
            HOOK_STATE.with(|cell| {
                *cell.borrow_mut() = None;
            });
            let _ = UnhookWindowsHookEx(hook);
        })
        .ok()?;
    let thread_id = ready_rx.recv().ok().flatten()?;
    Some(GlobalHotkeys {
        thread_id,
        handle: Some(handle),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_mode_parses_pref_and_chord_detector_requires_ctrl_alt() {
        assert_eq!(HotkeyMode::parse("double-ctrl"), HotkeyMode::DoubleCtrl);
        assert_eq!(HotkeyMode::parse(" Double-Alt "), HotkeyMode::DoubleAlt);
        assert_eq!(HotkeyMode::parse("ctrl-alt-space"), HotkeyMode::CtrlAltSpace);
        assert_eq!(HotkeyMode::parse("off"), HotkeyMode::Off);
        assert_eq!(HotkeyMode::parse("unknown"), HotkeyMode::DoubleCtrl);

        let mut c = ChordDetector::default();
        // 只按 Ctrl+Space 不触发。
        assert!(!c.on_key(ChordKey::Ctrl, true));
        assert!(!c.on_key(ChordKey::Space, true));
        assert!(!c.on_key(ChordKey::Space, false));
        // 再按 Alt 后 Ctrl+Alt+Space 触发一次；按住 Space 重复不连发。
        assert!(!c.on_key(ChordKey::Alt, true));
        assert!(c.on_key(ChordKey::Space, true));
        assert!(!c.on_key(ChordKey::Space, true));
        assert!(!c.on_key(ChordKey::Space, false));
        assert!(c.on_key(ChordKey::Space, true));
        assert!(!c.on_key(ChordKey::Alt, false));
        assert!(!c.on_key(ChordKey::Space, false));
        assert!(!c.on_key(ChordKey::Space, true));
    }

    fn key(det: &mut DoubleCtrlDetector, ctrl: bool, down: bool, t: u64) -> bool {
        det.on_key(ctrl, down, t)
    }

    #[test]
    fn double_ctrl_within_window_triggers_once() {
        let mut det = DoubleCtrlDetector::new(DOUBLE_CTRL_WINDOW_MS);
        assert!(!key(&mut det, true, true, 100));
        assert!(!key(&mut det, true, false, 130));
        assert!(key(&mut det, true, true, 250));
        assert!(!key(&mut det, true, false, 280));
        // 序列已消费：再按一次不连续触发。
        assert!(!key(&mut det, true, true, 350));
    }

    #[test]
    fn ctrl_auto_repeat_and_long_gap_do_not_trigger() {
        let mut det = DoubleCtrlDetector::new(DOUBLE_CTRL_WINDOW_MS);
        assert!(!key(&mut det, true, true, 0));
        // 按住时的重复按下（未抬起）不算第二次。
        assert!(!key(&mut det, true, true, 80));
        assert!(!key(&mut det, true, true, 160));
        assert!(!key(&mut det, true, false, 200));
        // 间隔超过时间窗。
        assert!(!key(&mut det, true, true, 700));
    }

    #[test]
    fn other_keys_between_ctrl_presses_cancel_sequence() {
        let mut det = DoubleCtrlDetector::new(DOUBLE_CTRL_WINDOW_MS);
        assert!(!key(&mut det, true, true, 100));
        assert!(!key(&mut det, true, false, 120));
        assert!(!key(&mut det, false, true, 150)); // 例如 Ctrl+C 的 C
        assert!(!key(&mut det, false, false, 160));
        assert!(!key(&mut det, true, true, 200));
        // 左右 Ctrl 混用同样算 Ctrl。
        assert!(!key(&mut det, true, false, 220));
        assert!(key(&mut det, true, true, 300));
    }

    #[test]
    fn non_ctrl_release_does_not_break_and_window_boundary_inclusive() {
        let mut det = DoubleCtrlDetector::new(400);
        assert!(!key(&mut det, true, true, 1000));
        assert!(!key(&mut det, true, false, 1010));
        assert!(!key(&mut det, false, false, 1020)); // 其它键抬起不清序列
        assert!(key(&mut det, true, true, 1400)); // 恰好 400ms 仍算双击
    }
}