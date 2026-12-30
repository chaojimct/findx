//! Per-window Windows notification icon. No global hotkey, service or registry changes.
//! Subclassing preserves GPUI's window procedure. All HWND calls stay on the UI thread.
#![cfg(windows)]
use std::{cell::Cell, mem::size_of, sync::mpsc::{self, Receiver, SyncSender}};
use windows::{core::{w, PCWSTR}, Win32::{Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM}, Graphics::Gdi::*, UI::{Shell::*, WindowsAndMessaging::*}}};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event { Show, Exit, Approve, Mcp }
struct State {
    callback:u32,
    taskbar:u32,
    quit:u32,
    data:std::cell::UnsafeCell<NOTIFYICONDATAW>,
    base_icon:HICON,
    badge_icon:Cell<HICON>,
    pending:Cell<usize>,
    tx:SyncSender<Event>,
    ready:Cell<bool>,
    err:Cell<u32>,
}
fn wide(text:&str)->Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() }
pub struct Tray { hwnd:HWND, state:Box<State>, rx:Receiver<Event> }
const SUBCLASS:usize=0x46495854;
impl Tray {
    pub fn new(window:&gpui_kit::Window, title:&str)->Option<Self> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let RawWindowHandle::Win32(h)=HasWindowHandle::window_handle(window).ok()?.as_raw() else{return None};
        Self::for_hwnd(HWND(h.hwnd.get() as *mut _), title)
    }
    fn for_hwnd(hwnd:HWND,title:&str)->Option<Self> {
        let (tx,rx)=mpsc::sync_channel(8);
        unsafe {
            let callback=RegisterWindowMessageW(w!("FindX.Native.Tray.v1"));
            let taskbar=RegisterWindowMessageW(w!("TaskbarCreated"));
            let quit_name=wide(crate::gui_quit::NORMAL_QUIT_MESSAGE);
            let quit=RegisterWindowMessageW(PCWSTR(quit_name.as_ptr()));
            if callback==0 || taskbar==0 || quit==0 {return None;}
            // Elevated setup may post only this message. Shipped 2.5.3 does not allow it.
            let _=ChangeWindowMessageFilterEx(hwnd,quit,MSGFLT_ALLOW,None);
            let mut data=NOTIFYICONDATAW::default();
            data.cbSize=size_of::<NOTIFYICONDATAW>() as u32;data.hWnd=hwnd;data.uID=1;
            data.uFlags=NIF_MESSAGE|NIF_ICON|NIF_TIP;data.uCallbackMessage=callback;
            let module=windows::Win32::System::LibraryLoader::GetModuleHandleW(None).ok();
            // A missing icon must not drop the quit subclass. Shipped 2.5.3 is quit from its tray;
            // a future build still has to answer FindX.Native.NormalQuit.v1 when the icon fails.
            if let Some(icon)=module.and_then(|m|LoadIconW(Some(HINSTANCE(m.0)),PCWSTR(1usize as *const u16)).ok())
                .or_else(||LoadIconW(None,IDI_APPLICATION).ok()) {
                data.hIcon=icon;
            } else {
                data.uFlags=NIF_MESSAGE|NIF_TIP;
            }
            for (out,ch) in data.szTip.iter_mut().take(127).zip(title.encode_utf16()){*out=ch;}
            let base_icon=data.hIcon;
            let mut state=Box::new(State{
                callback,taskbar,quit,
                data:std::cell::UnsafeCell::new(data),
                base_icon,
                badge_icon:Cell::new(HICON::default()),
                pending:Cell::new(0),
                tx,ready:Cell::new(false),err:Cell::new(0),
            });
            if !SetWindowSubclass(hwnd,Some(callback_proc),SUBCLASS,(&mut *state) as *mut State as usize).as_bool(){return None;}
            // The icon can fail. The quit subclass still has to stay, or an upgrade cannot exit.
            // 记录失败原因：Windows 会拒绝**高完整性（提权）进程**加入通知区域
            // （UIPI，GetLastError=5 ERROR_ACCESS_DENIED）。这不是缺陷，
            // 但调用方需要能区分「环境不允许」和「真的写错了」。
            let added=Shell_NotifyIconW(NIM_ADD,&*state.data.get()).as_bool();
            state.ready.set(added);
            if !added { state.err.set(windows::Win32::Foundation::GetLastError().0); }
            Some(Self{hwnd,state,rx})
        }
    }
    pub fn ready(&self)->bool { self.state.ready.get() }
    /// 最近一次 `Shell_NotifyIcon` 失败时的 Win32 错误码（0 = 成功）。
    /// 5 = ERROR_ACCESS_DENIED：进程没有权限操作通知区域（见下方 retry 的说明）。
    pub fn last_error(&self)->u32 { self.state.err.get() }
    /// 重新尝试注册图标。
    ///
    /// 为什么需要：`Shell_NotifyIcon(NIM_ADD)` 会在 Explorer 刚重启、通知区域
    /// 短暂忙、或图标槽位残留时失败，但窗口本身是好的——这时把图标补回去，
    /// 用户就不必重启程序。同一 `hWnd`+`uID` 重复 NIM_ADD 是原地更新，幂等。
    pub fn retry(&self)->bool {
        unsafe {
            let added=Shell_NotifyIconW(NIM_ADD,&*self.state.data.get()).as_bool();
            self.state.ready.set(added);
            self.state.err.set(if added {0} else {windows::Win32::Foundation::GetLastError().0});
            added
        }
    }
    /// 更新审批待办角标与托盘提示。`0` 恢复普通图标；重复数量不重绘。
    ///
    /// 必须在创建托盘的 UI 线程调用；内部只做一次小位图绘制和 `NIM_MODIFY`。
    pub fn set_pending(&self, count: usize) {
        let count = count.min(99);
        if self.state.pending.get() == count {
            return;
        }
        self.state.pending.set(count);
        unsafe {
            let data = &mut *self.state.data.get();
            let tip = if count == 0 {
                "FindX".to_string()
            } else if count == 1 {
                "FindX — 1 项操作等待审批".to_string()
            } else {
                format!("FindX — {count} 项操作等待审批")
            };
            for (out, ch) in data.szTip.iter_mut().take(127).zip(tip.encode_utf16()) {
                *out = ch;
            }
            data.szTip[tip.encode_utf16().count().min(127)] = 0;

            let next_icon = if count == 0 {
                self.state.base_icon
            } else {
                make_approval_badge(self.state.base_icon).unwrap_or(self.state.base_icon)
            };
            let old_badge = self.state.badge_icon.replace(if count == 0 {
                HICON::default()
            } else if next_icon == self.state.base_icon {
                HICON::default()
            } else {
                next_icon
            });
            if !old_badge.is_invalid() && old_badge != self.state.base_icon {
                let _ = DestroyIcon(old_badge);
            }
            if !next_icon.is_invalid() {
                data.hIcon = next_icon;
                data.uFlags |= NIF_ICON | NIF_TIP;
                let ok = Shell_NotifyIconW(NIM_MODIFY, data).as_bool();
                if !ok {
                    self.state.err.set(windows::Win32::Foundation::GetLastError().0);
                }
            }
        }
    }
    /// X1：克隆事件发送端，供全局呼出快捷键线程向主窗口投递 `Event::Show`。
    pub fn trigger_sender(&self)->SyncSender<Event>{self.state.tx.clone()}
    pub fn event(&self)->Option<Event>{self.rx.try_recv().ok()}
    pub fn hide(&self){unsafe{let _=ShowWindow(self.hwnd,SW_HIDE);}}
    pub fn show(&self){unsafe{let _=ShowWindow(self.hwnd,if IsIconic(self.hwnd).as_bool(){SW_RESTORE}else{SW_SHOW});let _=SetForegroundWindow(self.hwnd);}}
}
impl Drop for Tray {
    fn drop(&mut self){unsafe{
        let badge=self.state.badge_icon.get();
        if !badge.is_invalid() && badge != self.state.base_icon {let _=DestroyIcon(badge);}
        let _=Shell_NotifyIconW(NIM_DELETE,&*self.state.data.get());
        let _=RemoveWindowSubclass(self.hwnd,Some(callback_proc),SUBCLASS);
    }}
}
/// 在 32bpp BGRA 托盘位图右下角直接写入红色角标。
///
/// 不用 GDI 画刷：GDI 椭圆不会可靠维护 32bpp alpha 通道，在资源管理器托盘里
/// 可能变成黑块。角标是纯色圆，直接写像素最简单也最可控。
fn paint_approval_badge(bgra: &mut [u8], size: usize) {
    let center = (size as f32) - 8.5;
    let outer = 7.5_f32;
    let inner = 5.8_f32;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 + 0.5 - center;
            let dy = y as f32 + 0.5 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist > outer {
                continue;
            }
            let Some(offset) = (y * size * 4 + x * 4).checked_add(3) else { continue };
            if offset >= bgra.len() {
                continue;
            }
            let (b, g, r) = if dist <= inner {
                (53_u8, 57_u8, 229_u8) // #E53935
            } else {
                (255, 255, 255)
            };
            bgra[offset - 3] = b;
            bgra[offset - 2] = g;
            bgra[offset - 1] = r;
            bgra[offset] = 255;
        }
    }
}

unsafe fn make_approval_badge(base: HICON) -> Option<HICON> {
    unsafe {
    if base.is_invalid() {
        return None;
    }
    const SIZE: i32 = 32;
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = SIZE;
    bmi.bmiHeader.biHeight = -SIZE; // top-down
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB.0;

    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let color = CreateDIBSection(
        None,
        &bmi,
        DIB_RGB_COLORS,
        &mut bits,
        None,
        0,
    )
    .ok()?;
    if color.is_invalid() || bits.is_null() {
        return None;
    }
    let dc = CreateCompatibleDC(None);
    if dc.is_invalid() {
        let _ = DeleteObject(color.into());
        return None;
    }
    let old_bmp = SelectObject(dc, color.into());
    let drawn = DrawIconEx(
        dc,
        0,
        0,
        base,
        SIZE,
        SIZE,
        0,
        None,
        DI_NORMAL,
    )
    .is_ok();
    if drawn {
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, (SIZE * SIZE * 4) as usize);
        paint_approval_badge(pixels, SIZE as usize);
    }
    let mask = CreateBitmap(SIZE, SIZE, 1, 1, None);
    let icon = if !mask.is_invalid() {
        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        CreateIconIndirect(&info).ok()
    } else {
        None
    };
    let _ = SelectObject(dc, old_bmp);
    let _ = DeleteDC(dc);
    let _ = DeleteObject(mask.into());
    let _ = DeleteObject(color.into());
    icon
    }
}

unsafe extern "system" fn callback_proc(hwnd:HWND,msg:u32,wp:WPARAM,lp:LPARAM,_:usize,reference:usize)->LRESULT {
    // The Box is owned by the window entity and the subclass is removed before it drops.
    let s=unsafe{&*(reference as *const State)};
    if msg==s.quit {
        let _=s.tx.try_send(Event::Exit);
        return LRESULT(0);
    }
    if msg==s.taskbar {
        let added=unsafe{Shell_NotifyIconW(NIM_ADD,&*s.data.get())}.as_bool();
        s.ready.set(added);
        s.err.set(if added {0} else {unsafe{windows::Win32::Foundation::GetLastError().0}});
        // Failed recreation must not strand a hidden window without its icon.
        if !s.ready.get() {unsafe{let _=ShowWindow(hwnd,SW_RESTORE);}}
    } else if msg==s.callback {
        match lp.0 as u32 {
            WM_LBUTTONUP|WM_LBUTTONDBLCLK => {
                let event = if s.pending.get() > 0 { Event::Approve } else { Event::Show };
                let _=s.tx.try_send(event);
            }
            WM_RBUTTONUP|WM_CONTEXTMENU => unsafe {
                if let Ok(menu)=CreatePopupMenu(){
                    let pending=s.pending.get();
                    if pending>0 {
                        let caption=if pending==1 {
                            "审批待办（1）".to_string()
                        } else {
                            format!("审批待办（{pending}）")
                        };
                        let caption=wide(&caption);
                        let _=AppendMenuW(menu,MF_STRING,3,PCWSTR(caption.as_ptr()));
                        let _=AppendMenuW(menu,MF_SEPARATOR,0,None);
                    }
                    let _=AppendMenuW(menu,MF_STRING,4,w!("AI 接入（MCP）…"));
                    let _=AppendMenuW(menu,MF_STRING,1,w!("显示 FindX"));
                    let quit_caption=wide(crate::gui_quit::TRAY_QUIT_CAPTION);
                    let _=AppendMenuW(menu,MF_STRING,2,PCWSTR(quit_caption.as_ptr()));
                    let mut p=POINT::default();let _=GetCursorPos(&mut p);let _=SetForegroundWindow(hwnd);
                    let id=TrackPopupMenu(menu,TPM_RETURNCMD|TPM_NONOTIFY|TPM_RIGHTBUTTON,p.x,p.y,None,hwnd,None).0;
                    let _=DestroyMenu(menu);let _=PostMessageW(Some(hwnd),WM_NULL,WPARAM(0),LPARAM(0));
                    match id {
                        1=>{let _=s.tx.try_send(Event::Show);},
                        2=>{let _=s.tx.try_send(Event::Exit);},
                        3=>{let _=s.tx.try_send(Event::Approve);},
                        4=>{let _=s.tx.try_send(Event::Mcp);},
                        _=>{}
                    }
                }
            },
            _=>{}
        }
        return LRESULT(0);
    } else if msg==WM_NCDESTROY {
        s.ready.set(false);unsafe{
            let badge=s.badge_icon.get();
            if !badge.is_invalid() && badge != s.base_icon {let _=DestroyIcon(badge);}
            let _=Shell_NotifyIconW(NIM_DELETE,&*s.data.get());
            let _=RemoveWindowSubclass(hwnd,Some(callback_proc),SUBCLASS);
        }
    }
    unsafe{DefSubclassProc(hwnd,msg,wp,lp)}
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 托盘：子类化 + 事件路由在任何环境都必须成立；系统图标是否可用取决于环境。
    ///
    /// 实测（2026-12，本机）：从自动化 harness 的 shell 直接运行、或经计划任务
    /// 以当前用户运行，`Shell_NotifyIcon(NIM_ADD)` 都返回 FALSE 且
    /// `GetLastError()==5`（ERROR_ACCESS_DENIED）；而以 High 完整性运行则成功；
    /// 由 Explorer 正常启动的 FindX 托盘图标确实存在（用户截图确认）。
    /// 所以这是**进程创建上下文**导致的环境差异，不是本模块缺陷——
    /// 测试不能断言「必须有图标」，否则在受限上下文里必然假失败。
    ///
    /// 按环境分流：有图标就验证「图标丢失 → TaskbarCreated 重建」；
    /// 没图标就验证降级路径（窗口必须恢复显示、退出消息必须可达），
    /// 后者才是图标任何原因注册失败时真正救命的逻辑。
    #[test]
    fn tray_subclass_events_and_icon_fallback() {
        unsafe {
            let hwnd=CreateWindowExW(WINDOW_EX_STYLE::default(),w!("STATIC"),w!("FindX tray fixture"),WS_OVERLAPPED,0,0,1,1,None,None,None,None).unwrap();
            assert!(!IsWindowVisible(hwnd).as_bool());
            let tray=Tray::for_hwnd(hwnd,"FindX isolated tray fixture").expect("子类化安装失败（与托盘无关）");
            // 事件路由不依赖系统托盘：无论有没有图标都必须工作
            SendMessageW(hwnd,tray.state.callback,Some(WPARAM(1)),Some(LPARAM(WM_LBUTTONUP as isize)));
            assert_eq!(tray.event(),Some(Event::Show));
            assert_eq!(tray.event(),None);

            if tray.ready() {
                // 有图标：只丢失本 fixture 的图标（不是 Explorer 重启），应能重建
                assert!(Shell_NotifyIconW(NIM_DELETE,tray.state.data.get()).as_bool());
                SendMessageW(hwnd,tray.state.taskbar,None,None);
                assert!(tray.ready(),"图标丢失后应能重建");
            } else {
                // 无图标：断言降级行为，而不是断言「必须有图标」
                let err=tray.last_error();
                eprintln!("[tray] 通知区域不可用（Win32 错误 {err}），跳过图标断言并验证降级");
                assert!(
                    err==5 || err==0,
                    "无托盘的非预期错误码: {err}（5=提权导致，0=Shell 未响应）"
                );
                assert!(!IsWindowVisible(hwnd).as_bool());
                let _=ShowWindow(hwnd,SW_HIDE);
                // 模拟 TaskbarCreated 重建失败
                SendMessageW(hwnd,tray.state.taskbar,None,None);
                assert!(!tray.ready());
                assert!(
                    IsWindowVisible(hwnd).as_bool(),
                    "图标重建失败必须把窗口恢复显示，否则用户彻底失去入口"
                );
                let _=ShowWindow(hwnd,SW_HIDE);
            }

            // 退出消息（FindX.Native.NormalQuit.v1）任何情况下都必须可达，
            // 否则提权/无托盘环境无法退出程序。
            SendMessageW(hwnd,tray.state.quit,None,None);
            assert_eq!(tray.event(),Some(Event::Exit));

            // 事件队列上限：sync_channel(8)，溢出后 try_send 丢弃而不是阻塞 UI。
            while tray.event().is_some() {}
            for _ in 0..100 {SendMessageW(hwnd,tray.state.callback,Some(WPARAM(1)),Some(LPARAM(WM_LBUTTONUP as isize)));}
            let mut queued=0;while tray.event().is_some(){queued+=1;}
            assert_eq!(queued,8,"事件队列应恰好保留 8 条，不得阻塞 UI 线程");

            // 待办状态与角标绘制不能依赖 Shell_NotifyIcon 是否成功；菜单/轮询读的是同一计数。
            tray.set_pending(2);
            assert_eq!(tray.state.pending.get(), 2);
            tray.set_pending(0);
            assert_eq!(tray.state.pending.get(), 0);

            assert!(!IsWindowVisible(hwnd).as_bool());
            drop(tray);
            assert!(IsWindow(Some(hwnd)).as_bool(),"drop 只移除子类，不应销毁窗口");
            let _=DestroyWindow(hwnd);
        }
    }
}
