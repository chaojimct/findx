//! 窗内视频。Media Foundation 的播放器和窗口都在专用线程上，
//! 不进 GPUI 的窗口过程：之前在界面线程里同步调 Shell 会把进程打掉。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, GetStockObject, BLACK_BRUSH, HBRUSH};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
    GetWindowLongPtrW, RegisterClassW, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    TranslateMessage, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, IDC_ARROW, MSG,
    PM_REMOVE, SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE,
    WM_LBUTTONDBLCLK, WNDCLASSW, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{GUID, HRESULT, PCWSTR};

#[derive(Clone, Copy, Debug, Default)]
struct Slot {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    visible: bool,
}

pub struct VideoSurface {
    slot: Mutex<Slot>,
    owner: Mutex<isize>,
    /// 画面上的双击。窗口过程里置位，界面线程取走。
    fullscreen_request: AtomicBool,
}

impl VideoSurface {
    pub fn place(&self, bounds: gpui_kit::Bounds<gpui_kit::Pixels>, scale: f32) {
        let w = (bounds.size.width.as_f32() * scale).round() as i32;
        let h = (bounds.size.height.as_f32() * scale).round() as i32;
        if let Ok(mut slot) = self.slot.lock() {
            *slot = Slot {
                x: (bounds.origin.x.as_f32() * scale).round() as i32,
                y: (bounds.origin.y.as_f32() * scale).round() as i32,
                w,
                h,
                visible: w > 8 && h > 8,
            };
        }
    }

    pub fn hide(&self) {
        if let Ok(mut slot) = self.slot.lock() {
            slot.visible = false;
        }
    }

    pub fn request_fullscreen(&self) {
        self.fullscreen_request.store(true, Ordering::Release);
    }

    pub fn take_fullscreen_request(&self) -> bool {
        self.fullscreen_request.swap(false, Ordering::AcqRel)
    }
}

#[derive(Clone, Debug)]
pub struct VideoStatus {
    pub playing: bool,
    pub ready: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub error: Option<String>,
    stopped: bool,
}

impl Default for VideoStatus {
    fn default() -> Self {
        Self {
            playing: false,
            ready: false,
            position_ms: 0,
            duration_ms: 0,
            error: None,
            stopped: false,
        }
    }
}

enum Cmd {
    Toggle,
    Seek(f64),
    Stop,
}

pub struct VideoHandle {
    path: String,
    tx: Sender<Cmd>,
    status: Arc<Mutex<VideoStatus>>,
    surface: Arc<VideoSurface>,
}

impl VideoHandle {
    pub fn start(path: String) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(VideoStatus::default()));
        let surface = Arc::new(VideoSurface {
            slot: Mutex::new(Slot::default()),
            owner: Mutex::new(0),
            fullscreen_request: AtomicBool::new(false),
        });
        let worker_status = status.clone();
        let worker_surface = surface.clone();
        let worker_path = path.clone();
        if std::thread::Builder::new()
            .name("findx-video".into())
            .spawn(move || worker(worker_path, rx, worker_status, worker_surface))
            .is_err()
        {
            if let Ok(mut st) = status.lock() {
                st.error = Some("无法创建视频线程".into());
                st.ready = true;
                st.stopped = true;
            }
        }
        Self {
            path,
            tx,
            status,
            surface,
        }
    }

    pub fn same_file(&self, path: &str) -> bool {
        self.path == path
    }

    pub fn is_usable(&self) -> bool {
        self.status
            .lock()
            .ok()
            .is_some_and(|st| st.error.is_none() && !st.stopped)
    }

    pub fn snapshot(&self) -> VideoStatus {
        self.status.lock().map(|st| st.clone()).unwrap_or_default()
    }

    pub fn surface(&self) -> Arc<VideoSurface> {
        self.surface.clone()
    }

    pub fn take_fullscreen_request(&self) -> bool {
        self.surface.take_fullscreen_request()
    }

    pub fn toggle(&self) {
        let _ = self.tx.send(Cmd::Toggle);
    }

    pub fn seek(&self, ratio: f64) {
        let _ = self.tx.send(Cmd::Seek(ratio.clamp(0.0, 1.0)));
    }
}

impl Drop for VideoHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Stop);
        if let Ok(mut slot) = self.surface.slot.lock() {
            slot.visible = false;
        }
    }
}

struct ComInit(bool);
impl ComInit {
    fn new() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self(hr.is_ok() && hr.0 == 0)
    }
}
impl Drop for ComInit {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn worker(
    path: String,
    rx: Receiver<Cmd>,
    status: Arc<Mutex<VideoStatus>>,
    surface: Arc<VideoSurface>,
) {
    let _com = ComInit::new();
    let owner = crate::office_host::main_hwnd();
    if let Ok(mut slot) = surface.owner.lock() {
        *slot = owner.0 as isize;
    }
    let hwnd = match create_window(owner, Arc::as_ptr(&surface) as isize) {
        Ok(hwnd) => hwnd,
        Err(err) => {
            fail(&status, err);
            mark_stopped(&status);
            return;
        }
    };
    let mut player = match open_player(&path, hwnd) {
        Ok(player) => player,
        Err(err) => {
            fail(&status, err);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            mark_stopped(&status);
            return;
        }
    };

    let mut pending_seek = None;
    let mut last_size = (0, 0);
    loop {
        pump();
        match rx.recv_timeout(Duration::from_millis(16)) {
            Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Cmd::Toggle) => player.toggle(),
            Ok(Cmd::Seek(ratio)) => pending_seek = Some(ratio),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if status.lock().ok().is_some_and(|st| st.error.is_some()) {
            break;
        }
        place_window(hwnd, owner, &surface, &mut player, &mut last_size);
        if let Some(ratio) = pending_seek {
            if player.seek_ratio(ratio) {
                pending_seek = None;
            }
        }
        player.publish(&status);
    }
    player.shutdown();
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    mark_stopped(&status);
}

fn create_window(owner: HWND, user: isize) -> Result<HWND, String> {
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = class_name();
        let cursor = windows::Win32::UI::WindowsAndMessaging::LoadCursorW(None, IDC_ARROW)
            .unwrap_or_default();
        let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: cursor,
            hbrBackground: brush,
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let parent = if owner.0.is_null() { None } else { Some(owner) };
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            PCWSTR(class.as_ptr()),
            PCWSTR::null(),
            WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            0,
            0,
            320,
            180,
            parent,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("无法创建视频窗口：{e}"))?;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, user);
        Ok(hwnd)
    }
}

fn class_name() -> &'static [u16] {
    use std::sync::OnceLock;
    static NAME: OnceLock<Vec<u16>> = OnceLock::new();
    NAME.get_or_init(|| "FindXVideoPreview\0".encode_utf16().collect())
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_LBUTTONDBLCLK {
            let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const VideoSurface;
            if !raw.is_null() {
                (*raw).request_fullscreen();
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

fn place_window(
    hwnd: HWND,
    owner: HWND,
    surface: &VideoSurface,
    player: &mut Player,
    last_size: &mut (i32, i32),
) {
    let slot = surface.slot.lock().map(|slot| *slot).unwrap_or_default();
    unsafe {
        if !slot.visible {
            let _ = ShowWindow(hwnd, SW_HIDE);
            return;
        }
        let mut origin = POINT { x: slot.x, y: slot.y };
        if !owner.0.is_null() {
            let _ = ClientToScreen(owner, &mut origin);
        }
        let _ = SetWindowPos(
            hwnd,
            None,
            origin.x,
            origin.y,
            slot.w,
            slot.h,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
        );
        if *last_size != (slot.w, slot.h) {
            *last_size = (slot.w, slot.h);
            player.update_video();
        }
    }
}

fn pump() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn open_player(path: &str, hwnd: HWND) -> Result<Player, String> {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let wide: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let hr = MFStartup(0x0002_0070, 1);
        if hr.is_err() {
            return Err(format!("媒体基础库未就绪：{hr}"));
        }
        let mut raw = std::ptr::null_mut();
        let hr = MFPCreateMediaPlayer(
            PCWSTR(wide.as_ptr()),
            1,
            0,
            std::ptr::null_mut(),
            hwnd,
            &mut raw,
        );
        if hr.is_err() || raw.is_null() {
            let _ = MFShutdown();
            return Err(format!("无法播放此视频：{hr}"));
        }
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Ok(Player { raw, mf: true })
    }
}

struct Player {
    raw: *mut core::ffi::c_void,
    mf: bool,
}

unsafe impl Send for Player {}

impl Player {
    fn toggle(&mut self) {
        let state = self.state();
        unsafe {
            if state == 2 {
                let _ = (self.vt().pause)(self.raw);
            } else {
                let _ = (self.vt().play)(self.raw);
            }
        }
    }

    fn seek_ratio(&mut self, ratio: f64) -> bool {
        let Some(duration) = self.duration_100ns() else {
            return false;
        };
        if duration <= 0 {
            return false;
        }
        let pos = (duration as f64 * ratio.clamp(0.0, 1.0)) as i64;
        self.set_position(pos.min(duration));
        true
    }

    fn publish(&self, status: &Mutex<VideoStatus>) {
        let Ok(mut st) = status.lock() else {
            return;
        };
        if st.error.is_some() {
            return;
        }
        if let Some(dur) = self.duration_100ns() {
            if dur > 0 {
                st.duration_ms = (dur / 10_000) as u64;
            }
        }
        if let Some(pos) = self.position_100ns() {
            st.position_ms = (pos.max(0) / 10_000) as u64;
        }
        let state = self.state();
        st.playing = state == 2;
        st.ready = true;
        if state == 1 && st.duration_ms > 0 && st.position_ms + 400 >= st.duration_ms {
            st.position_ms = st.duration_ms;
        }
    }

    fn update_video(&mut self) {
        unsafe {
            let _ = (self.vt().update_video)(self.raw);
        }
    }

    fn shutdown(&mut self) {
        if self.raw.is_null() {
            return;
        }
        unsafe {
            let _ = (self.vt().stop)(self.raw);
            let _ = (self.vt().shutdown)(self.raw);
            release(self.raw);
            if self.mf {
                let _ = MFShutdown();
            }
        }
        self.raw = std::ptr::null_mut();
        self.mf = false;
    }

    fn state(&self) -> i32 {
        let mut state = 0i32;
        unsafe {
            if (self.vt().get_state)(self.raw, &mut state).is_ok() {
                state
            } else {
                0
            }
        }
    }

    fn duration_100ns(&self) -> Option<i64> {
        read_time(self, true)
    }

    fn position_100ns(&self) -> Option<i64> {
        read_time(self, false)
    }

    fn set_position(&mut self, ticks: i64) {
        let mut pv = time_variant(ticks);
        let guid = GUID::zeroed();
        unsafe {
            let _ = (self.vt().set_position)(self.raw, &guid, &pv);
            let _ = PropVariantClear(&mut pv);
        }
    }

    fn vt(&self) -> &'static Vtbl {
        unsafe { &**(self.raw as *const *const Vtbl) }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn read_time(player: &Player, duration: bool) -> Option<i64> {
    let mut pv = PROPVARIANT::default();
    let guid = GUID::zeroed();
    let hr = unsafe {
        if duration {
            (player.vt().get_duration)(player.raw, &guid, &mut pv)
        } else {
            (player.vt().get_position)(player.raw, &guid, &mut pv)
        }
    };
    let ticks = if hr.is_ok() { variant_i64(&pv) } else { None };
    unsafe {
        let _ = PropVariantClear(&mut pv);
    }
    ticks
}

fn time_variant(ticks: i64) -> PROPVARIANT {
    let mut pv = PROPVARIANT::default();
    unsafe {
        let inner = &mut pv.Anonymous.Anonymous;
        inner.vt = windows::Win32::System::Variant::VARENUM(20);
        inner.Anonymous.uhVal = ticks as u64;
    }
    pv
}

fn variant_i64(pv: &PROPVARIANT) -> Option<i64> {
    unsafe {
        let inner = &pv.Anonymous.Anonymous;
        let vt = inner.vt.0;
        if vt == 21 || vt == 20 {
            Some(inner.Anonymous.uhVal as i64)
        } else {
            None
        }
    }
}

fn fail(status: &Mutex<VideoStatus>, err: impl std::fmt::Display) {
    let mut message = format!("无法播放此视频：{err}");
    if message.chars().count() > 180 {
        message = message.chars().take(180).collect();
        message.push('…');
    }
    if let Ok(mut st) = status.lock() {
        if st.error.is_none() {
            st.error = Some(message);
        }
        st.playing = false;
        st.ready = true;
    }
}

fn mark_stopped(status: &Mutex<VideoStatus>) {
    if let Ok(mut st) = status.lock() {
        st.stopped = true;
        st.playing = false;
        st.ready = true;
    }
}

#[repr(C)]
struct Vtbl {
    _unk: [usize; 3],
    play: unsafe extern "system" fn(*mut core::ffi::c_void) -> HRESULT,
    pause: unsafe extern "system" fn(*mut core::ffi::c_void) -> HRESULT,
    stop: unsafe extern "system" fn(*mut core::ffi::c_void) -> HRESULT,
    _frame_step: usize,
    set_position: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const GUID,
        *const PROPVARIANT,
    ) -> HRESULT,
    get_position: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const GUID,
        *mut PROPVARIANT,
    ) -> HRESULT,
    get_duration: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const GUID,
        *mut PROPVARIANT,
    ) -> HRESULT,
    // SetRate、GetRate、GetSupportedRates，然后才是 GetState。
    _rates: [usize; 3],
    get_state: unsafe extern "system" fn(*mut core::ffi::c_void, *mut i32) -> HRESULT,
    // CreateMediaItemFromURL … GetVideoWindow，共 18 个槽，接下来才是 UpdateVideo。
    _mid: [usize; 18],
    update_video: unsafe extern "system" fn(*mut core::ffi::c_void) -> HRESULT,
    _border_set: usize,
    _border_get: usize,
    _insert_effect: usize,
    _remove_effect: usize,
    _remove_all: usize,
    shutdown: unsafe extern "system" fn(*mut core::ffi::c_void) -> HRESULT,
}

unsafe fn release(ptr: *mut core::ffi::c_void) {
    let vtbl = *(ptr as *const *const usize);
    let release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32 =
        std::mem::transmute(*vtbl.add(2));
    release(ptr);
}

#[link(name = "mfplat")]
unsafe extern "system" {
    fn MFStartup(version: u32, flags: u32) -> HRESULT;
    fn MFShutdown() -> HRESULT;
}

#[link(name = "mfplay")]
unsafe extern "system" {
    fn MFPCreateMediaPlayer(
        url: PCWSTR,
        start: i32,
        options: u32,
        callback: *mut core::ffi::c_void,
        hwnd: HWND,
        player: *mut *mut core::ffi::c_void,
    ) -> HRESULT;
}

use std::os::windows::ffi::OsStrExt;
