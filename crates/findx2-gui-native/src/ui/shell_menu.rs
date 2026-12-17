//! Shell 上下文菜单「显示更多选项」：后台线程取 IContextMenu 顶层/子菜单项，
//! 自绘菜单点开后异步补出系统项，点击按命令 id 调 InvokeCommand。
//! 非 Windows 平台返回空实现（菜单项静默降级）。
use super::*;
use gpui_kit::prelude::FluentBuilder as _;

pub(super) fn strip_access_key_text(text: &str) -> String {
    text.replace('&', "")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ShellMenuItem {
    pub id: u32,
    pub label: String,
    pub is_separator: bool,
    pub is_default: bool,
    pub disabled: bool,
}

pub(super) struct ShellMoreState {
    pub position: Point<Pixels>,
    pub paths: Vec<String>,
    pub loading: bool,
    pub items: Vec<ShellMenuItem>,
    pub error: Option<String>,
    pub generation: u64,
}

#[cfg(windows)]
mod win {
    use super::ShellMenuItem;
    use std::os::windows::ffi::OsStrExt as _;
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        CMF_EXPLORE, CMF_NORMAL, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX, IContextMenu,
        IShellFolder, SHBindToParent, SHParseDisplayName,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreatePopupMenu, DestroyMenu, GetMenuState, GetMenuItemCount, GetMenuItemID,
        GetMenuStringW, GetSubMenu, HMENU, MF_BYPOSITION, MF_DEFAULT, MF_DISABLED, MF_GRAYED,
        MF_POPUP, MF_SEPARATOR, SW_SHOWNORMAL,
    };
    use windows::core::{Interface as _, PCSTR, PCWSTR};

    fn wide(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn parent_key(path: &str) -> String {
        std::path::Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    }

    struct MenuGuard(HMENU);
    impl Drop for MenuGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }

    /// 解析路径取 (父 IShellFolder, 子 PIDL, 绝对 PIDL 持有)。
    unsafe fn bind_parent(path: &str) -> Result<(IShellFolder, *mut ITEMIDLIST, *mut ITEMIDLIST), String> {
        let w = wide(path);
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        unsafe { SHParseDisplayName(PCWSTR(w.as_ptr()), None, &mut pidl, 0, None) }
            .map_err(|e| format!("解析路径失败：{e}"))?;
        let mut child: *mut ITEMIDLIST = std::ptr::null_mut();
        let bound: Result<IShellFolder, _> =
            unsafe { SHBindToParent(pidl, Some(&mut child)) };
        match bound {
            Ok(folder) => Ok((folder, child, pidl)),
            Err(e) => {
                unsafe { CoTaskMemFree(Some(pidl as *const core::ffi::c_void)) };
                Err(format!("绑定父目录失败：{e}"))
            }
        }
    }

    struct Selection {
        folder: IShellFolder,
        children: Vec<*const ITEMIDLIST>,
        absolute: Vec<*mut ITEMIDLIST>,
    }
    impl Drop for Selection {
        fn drop(&mut self) {
            for pidl in self.absolute.drain(..) {
                unsafe { CoTaskMemFree(Some(pidl as *const core::ffi::c_void)) };
            }
        }
    }

    unsafe fn menu_for(paths: &[String]) -> Result<IContextMenu, String> {
        if paths.is_empty() {
            return Err("没有选中文件".into());
        }
        // GetUIObjectOf 只能为同一父目录下的多个子项生成菜单；跨目录时退回第一项。
        let first_parent = parent_key(&paths[0]);
        let usable: Vec<&String> = paths
            .iter()
            .take_while(|p| parent_key(p) == first_parent)
            .collect();
        let mut selection: Option<Selection> = None;
        for path in usable {
            let (folder, child, pidl) = unsafe { bind_parent(path) }?;
            match selection.as_mut() {
                None => {
                    selection = Some(Selection {
                        folder,
                        children: vec![child as *const ITEMIDLIST],
                        absolute: vec![pidl],
                    });
                }
                Some(sel) => {
                    sel.children.push(child as *const ITEMIDLIST);
                    sel.absolute.push(pidl);
                }
            }
        }
        let selection = selection.ok_or_else(|| "没有可用的 Shell 项".to_string())?;
        let cm: IContextMenu = unsafe {
            selection
                .folder
                .GetUIObjectOf(HWND(std::ptr::null_mut()), &selection.children, None)
        }
        .map_err(|e| format!("获取 IContextMenu 失败：{e}"))?;
        Ok(cm)
    }

    fn strip_access_key(text: &str) -> String {
        super::strip_access_key_text(text)
    }

    fn walk_menu(hmenu: HMENU, prefix: &str, out: &mut Vec<ShellMenuItem>, depth: usize) {
        if depth > 4 {
            return;
        }
        let count = unsafe { GetMenuItemCount(Some(hmenu)) };
        for i in 0..count.max(0) {
            let state = unsafe { GetMenuState(hmenu, i as u32, MF_BYPOSITION) };
            let is_sep = state & MF_SEPARATOR.0 != 0;
            let is_popup = state & MF_POPUP.0 != 0;
            let disabled = state & (MF_DISABLED.0 | MF_GRAYED.0) != 0;
            let default = state & MF_DEFAULT.0 != 0;
            let mut buf = vec![0u16; 512];
            let len = unsafe { GetMenuStringW(hmenu, i as u32, Some(&mut buf), MF_BYPOSITION) };
            let label = strip_access_key(&String::from_utf16_lossy(
                &buf[..(len.max(0) as usize).min(buf.len())],
            ))
            .trim()
            .to_string();
            if is_popup {
                let sub = unsafe { GetSubMenu(hmenu, i) };
                if sub.0.is_null() {
                    continue;
                }
                let next_prefix = if prefix.is_empty() {
                    label.clone()
                } else {
                    format!("{prefix} / {label}")
                };
                walk_menu(sub, &next_prefix, out, depth + 1);
                continue;
            }
            if is_sep {
                if prefix.is_empty()
                    && out.last().is_some_and(|last: &ShellMenuItem| !last.is_separator)
                {
                    out.push(ShellMenuItem {
                        id: 0,
                        label: String::new(),
                        is_separator: true,
                        is_default: false,
                        disabled: false,
                    });
                }
                continue;
            }
            let id = unsafe { GetMenuItemID(hmenu, i) };
            if id == u32::MAX || id == 0 || label.is_empty() {
                continue;
            }
            let full_label = if prefix.is_empty() {
                label
            } else {
                format!("{prefix} / {label}")
            };
            out.push(ShellMenuItem {
                id,
                label: full_label,
                is_separator: false,
                is_default: default,
                disabled,
            });
        }
    }

    pub(super) fn query(paths: &[String]) -> Result<Vec<ShellMenuItem>, String> {
        unsafe {
            let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let result = (|| {
                let cm = menu_for(paths)?;
                let hmenu = CreatePopupMenu().map_err(|e| format!("创建菜单失败：{e}"))?;
                let _guard = MenuGuard(hmenu);
                let flags = CMF_NORMAL | CMF_EXPLORE;
                cm.QueryContextMenu(hmenu, 0, 1, 0x7fff, flags)
                    .ok()
                    .map_err(|e| format!("QueryContextMenu 失败：{e}"))?;
                let mut items = Vec::new();
                walk_menu(hmenu, "", &mut items, 0);
                while items.last().is_some_and(|i| i.is_separator) {
                    items.pop();
                }
                // 默认项（粗体）置顶。
                if let Some(pos) = items.iter().position(|i| !i.is_separator && i.is_default) {
                    if pos > 0 {
                        let item = items.remove(pos);
                        items.insert(0, item);
                    }
                }
                Ok(items)
            })();
            if init.is_ok() {
                CoUninitialize();
            }
            result
        }
    }

    pub(super) fn invoke(paths: &[String], id: u32) -> Result<(), String> {
        unsafe {
            let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let result = (|| {
                let cm = menu_for(paths)?;
                let mut info = CMINVOKECOMMANDINFOEX::default();
                info.cbSize = std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32;
                info.fMask = 0;
                info.hwnd = HWND(std::ptr::null_mut());
                info.lpVerb = PCSTR(id as usize as *const u8);
                info.lpVerbW = PCWSTR(id as usize as *const u16);
                info.lpParameters = PCSTR::null();
                info.lpDirectory = PCSTR::null();
                info.lpTitle = PCSTR::null();
                info.nShow = SW_SHOWNORMAL.0;
                info.ptInvoke = POINT { x: 0, y: 0 };
                cm.InvokeCommand(&info as *const CMINVOKECOMMANDINFOEX as *const CMINVOKECOMMANDINFO)
                    .map_err(|e| format!("InvokeCommand 失败：{e}"))
            })();
            if init.is_ok() {
                CoUninitialize();
            }
            result
        }
    }
}

#[cfg(windows)]
pub(super) fn query_menu(paths: &[String]) -> Result<Vec<ShellMenuItem>, String> {
    win::query(paths)
}

#[cfg(not(windows))]
pub(super) fn query_menu(_paths: &[String]) -> Result<Vec<ShellMenuItem>, String> {
    Err("当前系统不支持 Shell 上下文菜单".into())
}

#[cfg(windows)]
pub(super) fn invoke_command(paths: &[String], id: u32) -> Result<(), String> {
    win::invoke(paths, id)
}

#[cfg(not(windows))]
pub(super) fn invoke_command(_paths: &[String], _id: u32) -> Result<(), String> {
    Err("当前系统不支持 Shell 上下文菜单".into())
}

impl MainWindow {
    /// 自绘菜单里的「显示更多选项…」项：点击后异步加载系统菜单并弹出浮层。
    pub(super) fn shell_more_menu_item(&mut self, cx: &mut App) -> gpui_kit::component::menu::PopupMenuItem {
        let owner = self.self_weak.clone();
        gpui_kit::component::menu::PopupMenuItem::element(move |_, _| {
            div().child("显示更多选项…")
        })
        .on_click(move |event, _window, cx| {
            let position = event.position();
            let _ = owner.update(cx, |this, cx| this.open_shell_more_menu(position, cx));
        })
    }

    pub(super) fn open_shell_more_menu(
        &mut self,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.archive.is_some() || self.location_readonly_kind().is_some() {
            return;
        }
        let mut paths: Vec<String> = self
            .selected_file_hits()
            .into_iter()
            .map(|h| h.path)
            .collect();
        if paths.is_empty() {
            if let Some(hit) = self.active_workspace_hit() {
                paths.push(hit.path);
            }
        }
        if paths.is_empty() {
            return;
        }
        self.shell_more_gen = self.shell_more_gen.wrapping_add(1);
        let generation = self.shell_more_gen;
        self.shell_more = Some(ShellMoreState {
            position,
            paths: paths.clone(),
            loading: true,
            items: Vec::new(),
            error: None,
            generation,
        });
        cx.spawn(async move |this, cx| {
            let queried = cx
                .background_spawn(async move { query_menu(&paths) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(state) = this.shell_more.as_mut() {
                    if state.generation != generation {
                        return;
                    }
                    state.loading = false;
                    match queried {
                        Ok(items) => {
                            if items.is_empty() {
                                state.error = Some("系统没有提供额外菜单项".into());
                            }
                            state.items = items;
                        }
                        Err(error) => state.error = Some(error),
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn invoke_shell_more_item(&mut self, id: u32, cx: &mut Context<Self>) {
        let Some(state) = self.shell_more.take() else {
            return;
        };
        let paths = state.paths;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { invoke_command(&paths, id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.transient_file_notice(format!("系统菜单命令失败：{error}"), cx);
                } else {
                    this.workspace_refresh(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn render_shell_more_menu(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let Some(state) = self.shell_more.as_ref() else {
            return div().into_any_element();
        };
        let position = state.position;
        let loading = state.loading;
        let error = state.error.clone();
        let items = state.items.clone();
        let mut panel = v_flex()
            .id("shell-more-menu")
            .w(px(300.))
            .max_h(px(440.))
            .overflow_y_scrollbar()
            .rounded_lg()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.surface_raised)
            .shadow_lg()
            .py_1();
        if loading {
            panel = panel.child(
                div()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .text_color(tokens.text_secondary)
                    .child("正在加载系统菜单…"),
            );
        } else if let Some(error) = error {
            panel = panel.child(
                div()
                    .px_3()
                    .py_2()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(format!("系统菜单不可用：{error}")),
            );
        } else {
            for (ix, item) in items.iter().enumerate() {
                if item.is_separator {
                    panel = panel.child(div().mx_2().my_1().h(px(1.)).bg(tokens.border_soft));
                    continue;
                }
                let id = item.id;
                let disabled = item.disabled;
                let strong = item.is_default;
                panel = panel.child(
                    h_flex()
                        .id(SharedString::from(format!("shell-more-item-{ix}")))
                        .w_full()
                        .px_3()
                        .py_1()
                        .text_sm()
                        .text_color(tokens.text_primary)
                        .when(strong, |row| row.font_weight(FontWeight::SEMIBOLD))
                        .when(disabled, |row| row.opacity(0.45))
                        .when(!disabled, |row| row.cursor_pointer().hover(|row| row.bg(tokens.hover)).on_click(
                            cx.listener(move |this, _, _, cx| this.invoke_shell_more_item(id, cx)),
                        ))
                        .child(item.label.clone()),
                );
            }
        }
        deferred(
            anchored()
                .position(position)
                .snap_to_window_with_margin(px(8.))
                .child(panel),
        )
        .with_priority(gpui_kit::base::POPUP_PRIORITY)
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{ShellMenuItem, strip_access_key_text};

    #[test]
    fn access_key_ampersands_are_removed_for_display() {
        assert_eq!(strip_access_key_text("打开(&O)"), "打开(O)");
        assert_eq!(strip_access_key_text("发送到(&N)"), "发送到(N)");
    }

    #[test]
    #[ignore]
    fn manual_shell_query_real_file() {
        let dir = std::env::temp_dir().join(format!("findx2-shellmenu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        let items = super::query_menu(&[file.to_string_lossy().into_owned()]).unwrap();
        eprintln!(
            "shell menu items: {:?}",
            items
                .iter()
                .map(|i| (i.label.clone(), i.id, i.is_default, i.disabled))
                .collect::<Vec<_>>()
        );
        assert!(items.iter().any(|i| !i.is_separator));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn menu_item_separator_is_distinct_from_command() {
        let sep = ShellMenuItem {
            id: 0,
            label: String::new(),
            is_separator: true,
            is_default: false,
            disabled: false,
        };
        assert!(sep.is_separator);
        assert_eq!(sep.id, 0);
    }
}