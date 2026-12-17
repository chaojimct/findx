//! Cohesive tabs, compact content-width breadcrumbs and transactional compound editor.
use super::*;
use crate::navigation::{self, Sibling, Siblings};
use gpui_kit::component::{
    ActiveTheme as _,
    menu::{PopupMenu, PopupMenuItem},
    tooltip::Tooltip,
};

pub(crate) fn format_recent_time(last_visit: i64) -> (String, String) {
    if last_visit <= 0 {
        return (String::new(), String::new());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let delta = (now - last_visit).max(0);
    let (ny, nmo, nd, _, _) = unix_local_parts(now);
    let (vy, vmo, vd, vh, vmin) = unix_local_parts(last_visit);
    let full = format!("{vy:04}-{vmo:02}-{vd:02} {vh:02}:{vmin:02}");
    let short = if delta < 60 {
        "刚刚".to_string()
    } else if delta < 3600 {
        format!("{} 分钟前", delta / 60)
    } else {
        let now_day = days_since_civil(ny, nmo, nd);
        let visit_day = days_since_civil(vy, vmo, vd);
        if now_day == visit_day + 1 {
            format!("昨天 {vh:02}:{vmin:02}")
        } else {
            format!("{vmo:02}-{vd:02}")
        }
    };
    (short, full)
}

fn days_since_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn unix_local_parts(unix: i64) -> (i64, i64, i64, i64, i64) {
    unix_utc_parts(unix)
}

fn unix_utc_parts(unix: i64) -> (i64, i64, i64, i64, i64) {
    let secs = unix.max(0);
    let days = secs / 86_400;
    let sod = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    (y, m, d, sod / 3600, (sod % 3600) / 60)
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

impl MainWindow {
    pub(in super::super) fn begin_path_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        if !self.workspace.editing_path {
            self.workspace.path_status_before_edit = Some(self.workspace.status.clone());
        }
        self.workspace.path_edit.begin();
        self.workspace.path_error = None;
        self.workspace.editing_path = true;
        let value = display_path(&self.workspace.location);
        self.workspace.path.update(cx, |input, cx| {
            input.set_value(value, window, cx);
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        cx.notify();
    }
    pub(in super::super) fn cancel_path_edit(&mut self, cx: &mut Context<Self>) {
        self.workspace.path_edit.invalidate();
        self.workspace.path_error = None;
        if std::mem::replace(&mut self.workspace.editing_path, false) {
            if let Some(status) = self.workspace.path_status_before_edit.take() {
                self.workspace.status = status;
            }
            self.update_location_input(cx);
            cx.notify();
        }
    }
    fn address_is_composing(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.workspace.path.update(cx, |input, cx| {
            input.marked_text_range(window, cx).is_some()
        })
    }
    pub(super) fn submit_path_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.address_is_composing(window, cx) {
            return;
        }
        let Some(ticket) = self.workspace.path_edit.submit() else {
            return;
        };
        let draft = self.workspace.path.read(cx).value().to_string();
        let current = self.workspace.location.clone();
        let mode = self.workspace.mode;
        self.workspace.path_error = None;
        // 地址栏命令：先当相对路径（存在就不抢），再当程序在当前目录启动。
        let trimmed = draft.trim();
        let path_exists = std::path::Path::new(trimmed).exists()
            || current.join(trimmed).exists();
        if !trimmed.is_empty()
            && !path_exists
            && let Some(command) = crate::address_commands::parse(trimmed)
        {
            self.cancel_path_edit(cx);
            match command.launch(&current) {
                Ok(()) => {
                    self.workspace.status = format!(
                        "已在 {} 启动 {}",
                        current.display(),
                        command.program()
                    );
                }
                Err(error) => {
                    self.workspace.path_error = Some(error.clone());
                    self.workspace.status = error;
                }
            }
            cx.notify();
            return;
        }
        // The home label is virtual: confirming it (or an empty edit) refreshes
        // the overview instead of failing filesystem validation.
        if is_home_path(&current)
            && (draft.trim().is_empty() || draft.trim() == HOME_LABEL)
        {
            self.cancel_path_edit(cx);
            self.workspace.engine_cancel.store(true, Ordering::Release);
            self.workspace.engine_busy = false;
            self.load_home_overview(cx);
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { navigation::validate_directory(&draft, &current) })
                .await;
            this.update(cx, |this, cx| {
                if !this.workspace.path_edit.finish(ticket) {
                    return;
                }
                match result {
                    Ok(path) => {
                        this.workspace_navigate(path, mode, None, true, cx);
                        let input = this.workspace.path.clone();
                        let focus = this.focus.clone();
                        let compound = this.workspace.address_focus.clone();
                        let _ = this.workspace.window.update(cx, move |_, window, cx| {
                            if window.is_window_active()
                                && (input.read(cx).focus_handle(cx).contains_focused(window, cx)
                                    || compound.contains_focused(window, cx))
                            {
                                focus.focus(window, cx);
                            }
                        });
                    }
                    Err(error) => {
                        let message = match error.kind() {
                            std::io::ErrorKind::NotFound => "位置不存在，请检查路径或驱动器连接。",
                            std::io::ErrorKind::PermissionDenied => "没有读取此目录的权限。",
                            std::io::ErrorKind::NotADirectory => "此路径不是目录。",
                            std::io::ErrorKind::InvalidInput => "请输入有效的目录路径。",
                            _ => "无法读取此位置；请检查路径、权限或驱动器连接。",
                        };
                        this.workspace.path_error = Some(message.into());
                        this.workspace.status = message.into();
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
    pub(in super::super) fn dismiss_address_menu(&mut self, cx: &mut Context<Self>) {
        // Only one anchored popup owns focus at a time.
        self.dismiss_recent_menu(cx);
        self.workspace.address_menu_generation =
            self.workspace.address_menu_generation.wrapping_add(1);
        self.workspace
            .address_menu_cancel
            .store(true, Ordering::Release);
        self.workspace.address_menu_header=None;
        if self.workspace.address_menu.take().is_some() {
            self.workspace.address_menu_subscription = None;
            if let Some(token) = self.workspace.address_menu_token.take() {
                self.finish_native_menu_focus(token, cx);
            }
            cx.notify();
        }
    }
    pub(in super::super) fn dismiss_recent_menu(&mut self, cx: &mut Context<Self>) {
        if self.workspace.recent_menu.take().is_some() {
            self.workspace.recent_menu_subscription = None;
            if let Some(token) = self.workspace.recent_menu_token.take() {
                self.finish_native_menu_focus(token, cx);
            }
            cx.notify();
        }
    }
    fn install_recent_menu(
        &mut self,
        menu: Entity<PopupMenu>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let token = self.track_native_menu_focus(menu.read(cx).focus_handle(cx), window, cx);
        self.workspace.recent_menu_token = Some(token);
        self.workspace.recent_menu_subscription = Some(cx.subscribe_in(
            &menu,
            window,
            move |this, _, _: &DismissEvent, window, cx| {
                if this.workspace.recent_menu_token != Some(token) {
                    return;
                }
                this.dismiss_recent_menu(cx);
                if window.focused(cx).is_none() {
                    this.focus.focus(window, cx);
                }
            },
        ));
        self.workspace.recent_menu_position = position;
        menu.read(cx).focus_handle(cx).focus(window, cx);
        self.workspace.recent_menu = Some(menu);
        cx.notify();
    }
    fn recent_menu_items(
        menu: PopupMenu,
        entries: Vec<(PathBuf, bool, i64)>,
        owner: WeakEntity<Self>,
        cx: &App,
    ) -> PopupMenu {
        let tokens = Self::tokens(cx);
        let mut menu = menu
            .min_w(px(320.))
            .max_w(px(320.))
            .max_h(px(480.))
            // Long histories scroll inside the cap; short ones never paint
            // a thumb because there is nothing to overflow.
            .scrollable(true);
        if entries.is_empty() {
            return menu.item(PopupMenuItem::label("暂无最近使用记录"));
        }
        for (path, directory, last_visit) in entries {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| display_path(&path));
            let full = display_path(&path);
            let shown = full.clone();
            let shown_click = full.clone();
            let target = path.clone();
            let owner = owner.clone();
            let (time_short, time_full) = format_recent_time(last_visit);
            menu = menu.item(
                PopupMenuItem::element(move |_, _| {
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .py_1()
                        .pr_3()
                        .child(
                            Icon::new(if directory {
                                IconName::Folder
                            } else {
                                IconName::File
                            })
                            .size_4()
                            .flex_shrink_0()
                            .text_color(tokens.text_secondary),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .w_full()
                                        .text_sm()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(name.clone()),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .text_xs()
                                        .text_color(tokens.text_tertiary)
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(shown.clone()),
                                ),
                        )
                        .child({
                            let mut time = div()
                                .id(SharedString::from(format!("recent-time-{}", &shown)))
                                .w(px(84.))
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(tokens.text_tertiary)
                                .text_right()
                                .whitespace_nowrap()
                                .text_ellipsis();
                            if !time_full.is_empty() {
                                let tip = time_full.clone();
                                time = time.tooltip(move |window, cx| {
                                    Tooltip::new(tip.clone()).build(window, cx)
                                });
                            }
                            time.child(time_short.clone())
                        })
                })
                .on_click(move |_, _, cx| {
                    owner
                        .update(cx, |this, cx| {
                            this.dismiss_recent_menu(cx);
                            if directory {
                                this.workspace_navigate(
                                    target.clone(),
                                    ViewMode::Directory,
                                    None,
                                    true,
                                    cx,
                                );
                            } else {
                                // Files are revealed in the shell; the popup
                                // never opens a file by itself.
                                this.reveal_sidebar_path(&shown_click, cx);
                            }
                        })
                        .ok();
                }),
            );
        }
        menu
    }
    /// Toolbar history button: recent directories without the sidebar row.
    pub(in super::super) fn open_recent_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        let recents = self
            .session
            .read(cx)
            .prefs
            .browser_recent
            .iter()
            .map(|e| (PathBuf::from(&e.path), e.last_visit))
            .collect::<Vec<_>>();
        let menu = PopupMenu::build(window, cx, |menu, _, _| {
            menu.min_w(px(320.))
                .max_w(px(320.))
                .max_h(px(480.))
                .scrollable(true)
                .item(PopupMenuItem::label("正在读取最近记录…"))
        });
        self.install_recent_menu(menu.clone(), position, window, cx);
        let owner = cx.weak_entity();
        cx.spawn(async move |this, cx| {
            // Directory/file classification touches the filesystem (and may
            // hit a disconnected share); never do it on the UI thread.
            let entries = cx
                .background_spawn(async move {
                    recents
                        .into_iter()
                        .map(|(path, last_visit)| {
                            let directory = path.is_dir();
                            (path, directory, last_visit)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |this, cx| {
                if this.workspace.recent_menu.as_ref() != Some(&menu) {
                    return;
                }
                let _ = this.workspace.window.update(cx, |_, window, cx| {
                    menu.update(cx, |menu, cx| {
                        menu.rebuild(window, cx, |menu, _, cx| {
                            Self::recent_menu_items(menu, entries, owner, cx)
                        });
                    });
                });
            })
            .ok();
        })
        .detach();
    }
    fn sibling_menu_items(
        menu: PopupMenu,
        items: Siblings,
        parent_total: Option<u64>,
        current: &Path,
        owner: WeakEntity<Self>,
        mode: ViewMode,
        cx: &App,
    ) -> PopupMenu {
        let tokens = Self::tokens(cx);
        let max = parent_total.unwrap_or_else(|| items
            .entries
            .iter()
            .filter_map(|e| e.bytes)
            .max()
            .unwrap_or(1)).max(1);
        let empty=items.entries.is_empty();
        // Short menus size to content: with the global always-show scrollbar
        // even a 1px overflow would paint a thumb. Only long lists scroll.
        let mut menu = menu.min_w(px(372.)).max_w(px(372.)).max_h(px(312.));
        if items.entries.len() > 9 {
            menu = menu.scrollable(true);
        }
        if empty {menu=menu.item(PopupMenuItem::label("没有可显示的子项"));}
        for item in items.entries {
            let selected = key(&item.path) == key(current);
            let path = item.path;
            let directory = item.directory;
            let name = item.name;
            let bytes = item.bytes;
            let uncertain = item.uncertain;
            let ratio = (bytes.unwrap_or(0) as f32 / max as f32).clamp(0.,1.);
            let owner = owner.clone();
            menu = menu.item(
                PopupMenuItem::element(move |_, _| {
                    h_flex()
                        .id(SharedString::from(format!("usage-sibling-{name}")))
                        .w(px(340.))
                        .role(gpui::Role::MenuItem)
                        .aria_label(format!("{}{}",name,if selected {"，当前项目"} else {""}))
                        .child(div().w(px(14.)).flex_shrink_0().when(selected,|tick|tick.child(Icon::new(IconName::Check).size_3())))
                        .when(selected,|row|row.bg(tokens.row_selected).rounded_sm())
                        .gap_2()
                        .text_size(px(12.))
                        .child(
                            Icon::new(if directory {
                                IconName::Folder
                            } else {
                                IconName::File
                            })
                            .size_3p5()
                            .text_color(tokens.text_secondary),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .when(selected, |d| d.font_weight(FontWeight::SEMIBOLD))
                                .child(name.clone()),
                        )
                        .when_some(bytes, |row, bytes| {
                            row.child(
                                div()
                                    .w(px(44.)).flex_shrink_0()
                                    .h(px(3.))
                                    .bg(tokens.border)
                                    .child(div().w(px(44. * ratio)).h_full().bg(tokens.accent)),
                            )
                            .child(
                                div()
                                    .w(px(98.)).min_w(px(98.)).flex_shrink_0().whitespace_nowrap()
                                    .text_right()
                                    .text_color(tokens.text_secondary)
                                    .child(format!(
                                        "{}{}",
                                        disk_usage::format_bytes(bytes),
                                        if uncertain { " +?" } else { "" }
                                    )),
                            )
                        })
                })
                .on_click(move |_, _, cx| {
                    owner
                        .update(cx, |this, cx| {
                            this.dismiss_address_menu(cx);
                            if directory {
                                this.workspace_navigate(path.clone(), mode, None, true, cx);
                            } else if let Some(parent) = path.parent() {
                                this.workspace_navigate(
                                    parent.to_path_buf(),
                                    ViewMode::Directory,
                                    Some(display_path(&path)),
                                    true,
                                    cx,
                                );
                            }
                        })
                        .ok();
                }),
            );
        }
        menu
    }
    fn install_address_menu(
        &mut self,
        menu: Entity<PopupMenu>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let token = self.track_native_menu_focus(menu.read(cx).focus_handle(cx), window, cx);
        self.workspace.address_menu_token = Some(token);
        self.workspace.address_menu_subscription = Some(cx.subscribe_in(
            &menu,
            window,
            move |this, _, _: &DismissEvent, window, cx| {
                if this.workspace.address_menu_token != Some(token) {
                    return;
                }
                this.dismiss_address_menu(cx);
                // Only reclaim focus while this popup was the focus owner, never after a user's outside click.
                if window.focused(cx).is_none() {
                    this.focus.focus(window, cx);
                }
            },
        ));
        self.workspace.address_menu_position = position;
        menu.read(cx).focus_handle(cx).focus(window, cx);
        self.workspace.address_menu = Some(menu);
        cx.notify();
    }
    /// Separator semantics follow Explorer: the chevron after crumb `dir`
    /// lists the children of `dir` (== the siblings of the next crumb),
    /// with the next crumb marked selected. The drive list is NOT here;
    /// it lives on the home chevron (children of home).
    fn open_child_menu(
        &mut self,
        dir: PathBuf,
        selected: Option<PathBuf>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        let owner = cx.weak_entity();
        let mode = self.workspace.mode;
        let current = selected.unwrap_or_else(|| dir.clone());
        if mode == ViewMode::Usage && self.workspace.engine_usage {
            // Usage children belong to `dir` itself. A re-rooted scene need
            // not contain it; read one indexed directory, not the filesystem
            // and not unbounded descendants.
            let header=format!("{} 的子项",display_path(&dir));
            let menu=PopupMenu::build(window,cx,|menu,_,_|menu
                .item(PopupMenuItem::label("正在读取索引…"))
                .min_w(px(372.)).max_w(px(372.)).max_h(px(312.)));
            self.workspace.address_menu_header=Some(header.clone());
            self.install_address_menu(menu.clone(),position,window,cx);
            let generation=self.workspace.address_menu_generation;
            self.workspace.address_menu_cancel=Arc::new(AtomicBool::new(false));
            let cancel=self.workspace.address_menu_cancel.clone();
            let expected=self.workspace.engine_generation;
            let cache=self.workspace.usage_page_cache.clone();
            let session=self.session.read(cx);let ipc=session.ipc.clone();let endpoint=session.endpoint.clone();
            cx.spawn(async move|this,cx|{
                let mut result: Result<crate::indexed_siblings::Listing, String> = Err("读取已取消".into());
                let mut attempt=0u32;
                loop{
                    // 服务重启/升级期间管道会短暂消失；面包屑子项是少数需要实时 IPC 的地方，
                    // 不应该在服务恢复后仍留着一个“服务未运行”的失败项。
                    result=crate::indexed_siblings::load(dir.clone(),expected,cache.clone(),cancel.clone(),|after,stamp|{
                        let ipc=ipc.clone();let endpoint=endpoint.clone();let cancel=cancel.clone();let path=display_path(&dir);
                        async move{match ipc.request_cancellable(endpoint,findx2_ipc::IpcRequest::UsageChildren{path,expected:stamp,after,max_bytes:48*1024},cancel).await.map_err(|_|"读取已取消".to_string())??{
                            findx2_ipc::IpcResponse::UsageChildrenResult{page}=>Ok(page),
                            findx2_ipc::IpcResponse::Error{message}=>Err(message),
                            _=>Err("索引响应不兼容".into()),
                        }}
                    }).await;
                    let retryable=result.as_ref().err().is_some_and(|e|crate::status_logic::is_service_not_listening(e));
                    if !retryable||attempt>=180||cancel.load(Ordering::Acquire){break}
                    attempt+=1;
                    cx.background_executor().timer(std::time::Duration::from_millis(2000)).await;
                }
                this.update(cx,|this,cx|{
                    if generation!=this.workspace.address_menu_generation||this.workspace.address_menu.is_none()||cancel.load(Ordering::Acquire)||this.workspace.mode!=ViewMode::Usage||!this.workspace.engine_usage{return}
                    let result=result.and_then(|r|if this.workspace.engine_generation.is_some_and(|g|g.0!=r.stamp.0){Err("索引已重新加载，请重新打开".into())}else{Ok(r)});
                    let _=this.workspace.window.update(cx,|_,window,cx|{
                        menu.update(cx,|menu,cx|menu.rebuild(window,cx,|menu,_,cx|{
                            let menu=menu.min_w(px(372.)).max_w(px(372.)).max_h(px(312.));
                            match result{
                                Ok(list)=>Self::sibling_menu_items(menu,list.items,Some(list.total),&current,owner,mode,cx),
                                Err(message)=>menu.item(PopupMenuItem::label(if crate::status_logic::is_service_not_listening(&message){format!("索引服务暂不可用，已自动重试 {attempt} 次；服务恢复后重新点开此目录即可")}else{format!("读取失败：{message}")})),
                            }
                        }));
                    });
                }).ok();
            }).detach();
            return;
        }
        if mode == ViewMode::Usage {
            let entries = self.usage_render_scan()
                .and_then(|scan|scan.nodes.iter().position(|n|key(&n.path)==key(&dir)).map(|i|(i,scan)))
                .map(|(i, scan)| {
                    let p = &scan.nodes[i];
                    Siblings {
                        partial: scan.partial || p.uncertain || p.children.len() > 256,
                        entries: p
                            .children
                            .iter()
                            .take(256)
                            .map(|&i| {
                                let n = &scan.nodes[i];
                                Sibling {
                                    path: n.path.clone(),
                                    name: n
                                        .path
                                        .file_name()
                                        .map(|s| s.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| display_path(&n.path)),
                                    directory: n.directory,
                                    bytes: Some(scan.weight(n)),
                                    uncertain: n.uncertain,
                                }
                            })
                            .collect(),
                    }
                });
            let menu = PopupMenu::build(window, cx, |menu, _, cx| {
                let menu = menu.item(PopupMenuItem::label(format!(
                    "{} 的子项",
                    display_path(&dir)
                )));
                match entries {
                    Some(items) => Self::sibling_menu_items(menu, items, None, &current, owner, mode, cx),
                    None => menu.item(PopupMenuItem::label("尚未扫描此层；打开菜单不会启动扫描")),
                }
            });
            self.install_address_menu(menu, position, window, cx);
            return;
        }
        let menu = PopupMenu::build(window, cx, |menu, _, _| {
            menu.item(PopupMenuItem::label("正在读取子目录…"))
        });
        self.install_address_menu(menu.clone(), position, window, cx);
        let generation = self.workspace.address_menu_generation;
        self.workspace.address_menu_cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.workspace.address_menu_cancel.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { navigation::list_siblings(&dir, &cancel) })
                .await;
            this.update(cx, |this, cx| {
                if generation != this.workspace.address_menu_generation
                    || this.workspace.address_menu.is_none()
                {
                    return;
                }
                let _ = this.workspace.window.update(cx, |_, window, cx| {
                    menu.update(cx, |menu, cx| {
                        menu.rebuild(window, cx, |menu, _, cx| match result {
                            Ok(items) => {
                                Self::sibling_menu_items(menu, items, None, &current, owner, mode, cx)
                            }
                            Err(_) => menu.item(PopupMenuItem::label(
                                "无法读取子目录；请检查权限或磁盘连接",
                            )),
                        });
                    })
                });
            })
            .ok();
        })
        .detach();
    }
    /// Drive switcher lives on the home chevron (children of home). At home
    /// no volume is current, so the virtual path is never injected as a
    /// drive. The switch preserves the current view mode.
    fn open_root_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        let mut roots = self.session.read(cx).available_roots.clone();
        if roots.is_empty() {
            roots = crate::prefs::list_available_roots();
        }
        // At home no volume is current: never inject the virtual path as a drive.
        let current = if is_home_path(&self.workspace.location) {
            None
        } else {
            Some(
                self.workspace
                    .location
                    .ancestors()
                    .last()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| self.workspace.location.clone()),
            )
        };
        if let Some(current) = &current {
            if !roots
                .iter()
                .any(|p| key(Path::new(p)) == key(current))
            {
                roots.push(display_path(current));
            }
        }
        roots.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
        roots.dedup_by(|a, b| key(Path::new(a)) == key(Path::new(b)));
        let owner = cx.weak_entity();
        let mode = self.workspace.mode;
        let menu = PopupMenu::build(window, cx, move |mut menu, _, _| {
            if roots.is_empty() {
                return menu.item(PopupMenuItem::label("未发现可用磁盘"));
            }
            let count = roots.len();
            for root in roots {
                let path = PathBuf::from(&root);
                let selected =
                    current.as_ref().is_some_and(|c| key(&path) == key(c));
                let owner = owner.clone();
                let target = path.clone();
                menu = menu.item(
                    PopupMenuItem::new(root)
                        .icon(Icon::default().path("icons/hard-drive.svg"))
                        .checked(selected)
                        .on_click(move |_, _, cx| {
                            owner
                                .update(cx, |this, cx| {
                                    this.dismiss_address_menu(cx);
                                    if key(&target) != key(&this.workspace.location) {
                                        this.workspace_navigate(
                                            target.clone(),
                                            mode,
                                            None,
                                            true,
                                            cx,
                                        );
                                    }
                                })
                                .ok();
                        }),
                );
            }
            // A handful of drives must never show a scrollbar; scrolling is
            // only enabled for abnormally long drive lists.
            if count > 10 {
                menu.scrollable(true).max_h(px(320.))
            } else {
                menu
            }
        });
        self.install_address_menu(menu, position, window, cx);
    }
    fn open_ancestor_menu(
        &mut self,
        paths: Vec<PathBuf>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        let owner = cx.weak_entity();
        let mode = self.workspace.mode;
        let menu = PopupMenu::build(window, cx, |mut menu, _, _| {
            let n = paths.len();
            for path in paths {
                let owner = owner.clone();
                menu = menu.item(
                    PopupMenuItem::new(display_path(&path))
                        .icon(IconName::Folder)
                        .on_click(move |_, _, cx| {
                            owner
                                .update(cx, |this, cx| {
                                    this.dismiss_address_menu(cx);
                                    this.workspace_navigate(path.clone(), mode, None, true, cx);
                                })
                                .ok();
                        }),
                );
            }
            if n > 10 {
                menu.scrollable(true).max_h(px(320.))
            } else {
                menu.max_h(px(320.))
            }
        });
        self.install_address_menu(menu, position, window, cx);
    }
    /// Entire tab is one surface; the close button is a small, geometry-stable child hot zone.
    pub(super) fn render_directory_tabs(
        &self,
        preview: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = Self::tokens(cx);
        h_flex()
            .w_full()
            .h(px(34.))
            .flex_shrink_0()
            .pl(px(10.))
            .pr_2()
            .gap_1()
            .bg(tokens.surface)
            .border_b_1()
            .border_color(tokens.border)
            .child(
                h_flex()
                    .id("directory-tab-scroll")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_x_scroll()
                    .track_scroll(&self.workspace.tab_scroll)
                    // Double-clicking the empty strip beside the tabs opens a new
                    // one, matching browser/file-manager muscle memory. Tab-level
                    // handlers stop propagation so their own double-click wins.
                    .on_double_click(cx.listener(|this, _, window, cx| {
                        this.new_directory_tab(window, cx);
                    }))
                    .children(self.workspace.tabs.iter().enumerate().map(|(index, tab)| {
                        let path = if index == self.workspace.active_tab {
                            &self.workspace.location
                        } else {
                            &tab.location
                        };
                        let title = path
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| display_path(path));
                        let tooltip = display_path(path);
                        let selected = index == self.workspace.active_tab;
                        h_flex()
                            .id(SharedString::from(format!("directory-tab-{index}")))
                            .h_full()
                            .w(px(
                                (title.chars().count() as f32 * 7. + 62.).clamp(100., 194.)
                            ))
                            .flex_shrink_0()
                            .px_2()
                            .gap_1()
                            .border_b_2()
                            .border_color(if selected {
                                tokens.accent
                            } else {
                                tokens.surface
                            })
                            .bg(if selected { tokens.bg } else { tokens.surface })
                            .text_color(if selected {
                                tokens.text_primary
                            } else {
                                tokens.text_secondary
                            })
                            .cursor_pointer()
                            .hover(|d| d.bg(tokens.surface_raised))
                            .aria_label(format!("目录标签：{tooltip}"))
                            .aria_selected(selected)
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip.clone()).build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_directory_tab(index, cx)
                            }))
                            // 拖出标签 = 在新窗口打开该目录（松开即开窗）。
                            .on_drag(
                                super::TabDragPayload { path: path.clone() },
                                |payload, _, _, cx| {
                                    let name = payload
                                        .path
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| {
                                            payload.path.to_string_lossy().into_owned()
                                        });
                                    cx.new(|_| crate::ui::browser_table::DragGhost {
                                        label: format!("在新窗口打开：{name}"),
                                    })
                                },
                            )
                            // Middle-click closes a tab (browser convention).
                            .on_mouse_down(
                                MouseButton::Middle,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.close_directory_tab(index, cx);
                                }),
                            )
                            // Double-click closes as well; stop propagation so the
                            // tab-strip handler above does not open a replacement.
                            .on_double_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_directory_tab(index, cx);
                            }))
                            .child(Icon::new(IconName::Folder).size_3p5().flex_shrink_0())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_nowrap()
                                    .text_size(px(12.))
                                    .text_ellipsis()
                                    .overflow_hidden()
                                    .child(title),
                            )
                            .child(div().w(px(22.)).flex_shrink_0().when(
                                self.workspace.tabs.len() > 1,
                                |d| {
                                    d.child(
                                        Button::new(SharedString::from(format!(
                                            "close-directory-tab-{index}"
                                        )))
                                        .ghost()
                                        .rounded_sm()
                                        .w(px(20.))
                                        .h(px(20.))
                                        .px_0()
                                        .icon(Icon::new(IconName::Close).size_3())
                                        .accessibility_label("关闭目录标签")
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.close_directory_tab(index, cx);
                                            }),
                                        ),
                                    )
                                },
                            ))
                    }))
                    .child(
                        Button::new("new-directory-tab")
                            .ghost()
                            .w(px(28.))
                            .h(px(28.))
                            .px_0()
                            .icon(Icon::new(IconName::Plus).size_3p5())
                            .accessibility_label("新建目录标签")
                            .on_click(cx.listener(|this, _, w, cx| this.new_directory_tab(w, cx))),
                    ),
            )
            .child(
                self.tool_button("directory-preview", "", 0, preview, cx)
                    .w(px(28.))
                    .px_0()
                    .flex_shrink_0()
                    .tooltip("预览")
                    .accessibility_label("预览"),
            )
            .into_any_element()
    }
    pub(super) fn render_address(&self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let measured_width = self.workspace.address_width.clone();
        let owner = cx.weak_entity();
        let frame = h_flex()
            .id("directory-address-compound")
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(30.))
            .overflow_hidden()
            .rounded_sm()
            .border_1()
            .border_color(if self.workspace.path_error.is_some() {
                tokens.error
            } else {
                tokens.border
            })
            .bg(tokens.surface_raised)
            .px_1()
            .track_focus(&self.workspace.address_focus)
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let width = f32::from(bounds.size.width);
                        if (measured_width.get() - width).abs() > 1. {
                            measured_width.set(width);
                            let _ = owner.update(cx, |_, cx| cx.notify());
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                if this.workspace.editing_path {
                    let input = this.workspace.path.read(cx);
                    let associated_popup = input.has_selection_focus(window, cx)
                        && !input.focus_handle(cx).contains_focused(window, cx);
                    if !associated_popup {
                        this.cancel_path_edit(cx);
                    }
                }
            }))
            .capture_action(
                cx.listener(|this, _: &gpui_kit::base::input::Escape, window, cx| {
                    let input = this.workspace.path.read(cx);
                    let internal_popup = input.has_selection_focus(window, cx)
                        && !input.focus_handle(cx).contains_focused(window, cx);
                    if !this.workspace.editing_path
                        || internal_popup
                        || this.address_is_composing(window, cx)
                    {
                        cx.propagate();
                        return;
                    }
                    this.cancel_path_edit(cx);
                    this.focus.focus(window, cx);
                    cx.stop_propagation();
                }),
            )
            .capture_action(
                cx.listener(|this, _: &gpui_kit::base::input::Enter, window, cx| {
                    this.workspace.path_ime_enter =
                        this.workspace.editing_path && this.address_is_composing(window, cx);
                    cx.propagate();
                }),
            )
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let composing =
                    this.workspace.editing_path && this.address_is_composing(window, cx);
                this.workspace.path_ime_enter = composing && event.keystroke.key == "enter";
                this.workspace.path_ime_escape = composing && event.keystroke.key == "escape";
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape"
                    && std::mem::take(&mut this.workspace.path_ime_escape)
                {
                    return;
                }
                if this.workspace.editing_path
                    && event.keystroke.key == "escape"
                    && !this.address_is_composing(window, cx)
                {
                    this.cancel_path_edit(cx);
                    this.focus.focus(window, cx);
                    cx.stop_propagation();
                }
            }));
        if self.workspace.editing_path {
            return frame
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.workspace.path).appearance(false)),
                )
                .child(
                    Button::new("commit-directory-address")
                        .ghost()
                        .w(px(24.))
                        .h(px(24.))
                        .px_0()
                        .icon(Icon::new(IconName::ArrowRight).size_3p5())
                        .accessibility_label("确认并转到目录")
                        .disabled(self.workspace.path_edit.pending())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.submit_path_edit(window, cx)),
                        ),
                )
                .into_any_element();
        }
        // Home ("此电脑") has no filesystem ancestors: a single home crumb
        // plus the shared drive switcher.
        if self.workspace.mode == ViewMode::Usage && is_home_path(&self.workspace.location) {
            return frame
                .child(
                    Button::new("home-crumb")
                        .ghost()
                        .with_size(gpui_kit::component::Size::XSmall)
                        .h(px(24.))
                        .w(px(28.))
                        .px_0()
                        .rounded_sm()
                        .icon(Icon::default().path("icons/house.svg"))
                        .tooltip("全部磁盘（点击刷新）")
                        .accessibility_label("全部磁盘")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.workspace_navigate(
                                PathBuf::from(HOME_PATH),
                                ViewMode::Usage,
                                None,
                                true,
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new("home-siblings")
                        .ghost()
                        .w(px(18.))
                        .h(px(24.))
                        .px_0()
                        .rounded_sm()
                        .icon(Icon::new(IconName::ChevronRight).size_3())
                        .accessibility_label("切换磁盘")
                        .tooltip("切换磁盘：C: / D: / E: …")
                        .on_click(cx.listener(
                            move |this, event: &ClickEvent, window, cx| {
                                this.open_root_menu(event.position(), window, cx)
                            },
                        )),
                )
                .child(
                    div()
                        .id("address-blank-edit")
                        .flex_1()
                        .min_w(px(12.))
                        .h_full()
                        .cursor_text()
                        .on_click(cx.listener(|this, _, window, cx| this.begin_path_edit(window, cx))),
                )
                .into_any_element();
        }
        // 远程位置：面包屑 = 协议/user@host › 路径各级，点击任意一级回该层。
        if let Some(url) = self.remote_url_of_location() {
            let tokens = Self::tokens(cx);
            let root_label = match &url.username {
                Some(user) => format!(
                    "{}://{}@{}",
                    url.protocol.scheme(),
                    user,
                    url.host
                ),
                None => format!("{}://{}", url.protocol.scheme(), url.host),
            };
            let root_target = url.with_path("/").to_url_string();
            let root_active = url.path == "/";
            let mut crumb_row =
                h_flex().flex_1().min_w_0().items_center().gap_1().overflow_hidden();
            crumb_row = crumb_row.child(
                div()
                    .id("remote-address-root")
                    .flex_shrink_0()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .text_sm()
                    .when(root_active, |v| v.bg(tokens.border_soft))
                    .text_color(tokens.text_primary)
                    .cursor_pointer()
                    .child(root_label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.workspace_navigate_remote(
                            root_target.clone(),
                            None,
                            true,
                            cx,
                        );
                    })),
            );
            for (i, (part, target_path)) in url.breadcrumbs().into_iter().enumerate() {
                let target = url.with_path(&target_path).to_url_string();
                let active = target_path == url.path;
                crumb_row = crumb_row
                    .child(div().flex_shrink_0().text_sm().text_color(tokens.text_tertiary).child("/"))
                    .child(
                        div()
                            .id(SharedString::from(format!("remote-address-crumb-{i}")))
                            .min_w_0()
                            .max_w(px(180.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .px_1()
                            .py_0p5()
                            .rounded_sm()
                            .text_sm()
                            .when(active, |v| v.bg(tokens.border_soft))
                            .text_color(tokens.text_primary)
                            .cursor_pointer()
                            .child(part)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.workspace_navigate_remote(
                                    target.clone(),
                                    None,
                                    true,
                                    cx,
                                );
                            })),
                    );
            }
            crumb_row = crumb_row.child(
                div()
                    .id("remote-address-blank-edit")
                    .flex_1()
                    .min_w(px(12.))
                    .h_full()
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| this.begin_path_edit(window, cx))),
            );
            return frame.child(crumb_row).into_any_element();
        }
        // 虚拟文件夹：只读平铺集合，单级面包屑。
        if let Some(id) = self.virtual_id_of_location() {
            let tokens = Self::tokens(cx);
            let label = self
                .session
                .read(cx)
                .prefs
                .virtual_folders
                .iter()
                .find(|f| f.id == id)
                .map(|f| f.name.clone())
                .or_else(|| (id == "recent").then(|| "最近访问".to_string()))
                .unwrap_or(id);
            return frame
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_1()
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_1()
                                .py_0p5()
                                .rounded_sm()
                                .text_sm()
                                .bg(tokens.border_soft)
                                .text_color(tokens.text_primary)
                                .child(label),
                        )
                        .child(
                            div()
                                .id("virtual-address-blank-edit")
                                .flex_1()
                                .min_w(px(12.))
                                .h_full()
                                .cursor_text()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.begin_path_edit(window, cx)
                                })),
                        ),
                )
                .into_any_element();
        }
        // 归档虚拟目录：面包屑 = 压缩包名 / 归档内目录 / 子目录，点击任意一级回该层。
        if let Some(archive) = self.workspace.archive.clone() {
            let tokens = Self::tokens(cx);
            let archive_display = display_path(&archive.archive_path);
            let root_label = archive
                .archive_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| archive_display.clone());
            let root_target = archive.archive_path.clone();
            let root_active = archive.inner.is_empty();
            let mut crumb_row = h_flex().flex_1().min_w_0().items_center().gap_1().overflow_hidden();
            crumb_row = crumb_row.child(
                div()
                    .id("archive-address-root")
                    .flex_shrink_0()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .text_sm()
                    .when(root_active, |v| v.bg(tokens.border_soft))
                    .text_color(tokens.text_primary)
                    .cursor_pointer()
                    .child(root_label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.workspace_navigate_archive(
                            root_target.clone(),
                            String::new(),
                            None,
                            true,
                            cx,
                        );
                    })),
            );
            let parts = crate::archive_tree::crumbs(&archive.inner);
            let mut acc = String::new();
            for (i, part) in parts.iter().enumerate() {
                acc = crate::archive_tree::join(&acc, part);
                let target = acc.clone();
                let archive_path = archive.archive_path.clone();
                let active = i + 1 == parts.len();
                crumb_row = crumb_row
                    .child(div().flex_shrink_0().text_sm().text_color(tokens.text_tertiary).child("/"))
                    .child(
                        div()
                            .id(SharedString::from(format!("archive-address-crumb-{i}")))
                            .min_w_0()
                            .max_w(px(220.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .px_1()
                            .py_0p5()
                            .rounded_sm()
                            .text_sm()
                            .when(active, |v| v.bg(tokens.border_soft))
                            .text_color(tokens.text_primary)
                            .cursor_pointer()
                            .child(part.clone())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.workspace_navigate_archive(
                                    archive_path.clone(),
                                    target.clone(),
                                    None,
                                    true,
                                    cx,
                                );
                            })),
                    );
            }
            crumb_row = crumb_row.child(
                div()
                    .id("archive-address-blank-edit")
                    .flex_1()
                    .min_w(px(12.))
                    .h_full()
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| this.begin_path_edit(window, cx))),
            );
            return frame.child(crumb_row).into_any_element();
        }
        let mut paths = self
            .workspace
            .location
            .ancestors()
            .map(Path::to_path_buf)
            .collect::<Vec<_>>();
        paths.reverse();
        let names = paths
            .iter()
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| display_path(p))
            })
            .collect::<Vec<_>>();
        let widths = names
            .iter()
            .map(|name| {
                let text_system = cx.text_system();
                let font = text_system.resolve_font(&Font {
                    family: cx.theme().font_family.clone(),
                    ..Default::default()
                });
                name.chars()
                    .map(|ch| f32::from(text_system.layout_width(font, px(12.), ch)))
                    .sum::<f32>()
                    + 30.
            })
            .collect::<Vec<_>>();
        let available = (self.last_content_width
            - if self.workspace.mode == ViewMode::Directory {
                self.actual_sidebar_width
                    + if self.last_content_width < 900. {
                        142.
                    } else {
                        196.
                    }
                    + 136.
            } else {
                150.
            })
        .max(100.);
        let available = if self.workspace.address_width.get() > 0. {
            (self.workspace.address_width.get() - 20.).max(80.)
        } else {
            available
        };
        let plan = navigation::plan_crumbs(&widths, available);
        let last = paths.len().saturating_sub(1);
        let hidden = plan
            .hidden
            .iter()
            .map(|&i| paths[i].clone())
            .collect::<Vec<_>>();
        frame
            .when(self.workspace.mode == ViewMode::Usage, |frame| {
                frame
                    .child(
                        Button::new("home-crumb-nav")
                            .ghost()
                            .with_size(gpui_kit::component::Size::XSmall)
                            .h(px(24.))
                            .w(px(28.))
                            .px_0()
                            .rounded_sm()
                            .icon(Icon::default().path("icons/house.svg"))
                            .tooltip("全部磁盘")
                            .accessibility_label("全部磁盘")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !is_home_path(&this.workspace.location) {
                                    this.workspace_navigate(
                                        PathBuf::from(HOME_PATH),
                                        ViewMode::Usage,
                                        None,
                                        true,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new("home-root-menu")
                            .ghost()
                            .w(px(18.))
                            .h(px(24.))
                            .px_0()
                            .rounded_sm()
                            .icon(Icon::new(IconName::ChevronRight).size_3())
                            .accessibility_label("切换磁盘")
                            .tooltip("切换磁盘：C: / D: / E: …")
                            .on_click(cx.listener(
                                move |this, event: &ClickEvent, window, cx| {
                                    this.open_root_menu(event.position(), window, cx)
                                },
                            )),
                    )
            })
            .children(
                plan.visible
                    .iter()
                    .enumerate()
                    .map(|(visible_index, &index)| {
                        let path = paths[index].clone();
                        let dir_path = path.clone();
                        let hover_path = dir_path.clone();
                        let next = paths.get(index + 1).cloned();
                        let tooltip = display_path(&path);
                        let width = if index == last {
                            plan.terminal_width
                        } else {
                            widths[index]
                        };
                        h_flex()
                            .flex_shrink_0()
                            .min_w_0()
                            .h_full()
                            .id(SharedString::from(format!("crumb-hover-{index}")))
                            .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                                if index != last {
                                    this.note_directory_hover(hover_path.clone(), *hovering, cx);
                                }
                            }))
                            .when(visible_index == 1 && !hidden.is_empty(), |row| {
                                let hidden = hidden.clone();
                                row.child(
                                    Button::new("collapsed-ancestors")
                                        .ghost()
                                        .w(px(28.))
                                        .h(px(24.))
                                        .px_0()
                                        .icon(IconName::Ellipsis)
                                        .accessibility_label("展开折叠的上级路径")
                                        .on_click(cx.listener(
                                            move |this, event: &ClickEvent, window, cx| {
                                                this.open_ancestor_menu(
                                                    hidden.clone(),
                                                    event.position(),
                                                    window,
                                                    cx,
                                                )
                                            },
                                        )),
                                )
                            })
                            .child(
                                Button::new(SharedString::from(format!("path-crumb-{index}")))
                                    .ghost()
                                    .with_size(gpui_kit::component::Size::XSmall)
                                    .h(px(24.))
                                    .w(px((width - 18.).max(18.)))
                                    .min_w_0()
                                    .px_1()
                                    .rounded_sm()
                                    .text_size(px(12.))
                                    .overflow_hidden()
                                    .label(names[index].clone())
                                    .when(index == last, |button| {
                                        button.font_weight(FontWeight::SEMIBOLD)
                                    })
                                    .tooltip(tooltip)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if key(&path) != key(&this.workspace.location) {
                                            this.workspace_navigate(
                                                path.clone(),
                                                this.workspace.mode,
                                                None,
                                                true,
                                                cx,
                                            );
                                        }
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("path-siblings-{index}")))
                                    .ghost()
                                    .w(px(18.))
                                    .h(px(24.))
                                    .px_0()
                                    .rounded_sm()
                                    .icon(Icon::new(IconName::ChevronRight).size_3())
                                    .accessibility_label("展开子目录")
                                    .tooltip(format!("{} 的子项", names[index]))
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, window, cx| {
                                            this.open_child_menu(
                                                dir_path.clone(),
                                                next.clone(),
                                                event.position(),
                                                window,
                                                cx,
                                            )
                                        },
                                    )),
                                )
                    }),
            )
            .child(
                div()
                    .id("address-blank-edit")
                    .flex_1()
                    .min_w(px(12.))
                    .h_full()
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| this.begin_path_edit(window, cx))),
            )
            .into_any_element()
    }
}

#[cfg(test)]mod sibling_stability_tests{#[test]fn heading_is_outside_scroll_and_selection_never_arms_delayed_auto_scroll(){let nav=include_str!("workspace_navigation.rs");let body=nav.split("fn sibling_menu_items(").nth(1).unwrap().split("fn install_address_menu(").next().unwrap();assert!(!body.contains(".checked(selected)"));assert!(!body.contains("items.partial"));assert!(!body.contains("完整记录请进入父目录"));let ui=include_str!("main_window.rs");assert!(ui.contains("address_menu_header.clone()"));assert!(ui.contains(".h(px(340.))"));assert!(nav.contains("address_menu_header=None"));}}

#[cfg(test)]mod child_menu_tests{#[test]fn chevron_lists_children_of_its_left_crumb(){
 // Explorer rule: the separator after crumb `dir` lists children of `dir`
 // (== siblings of the next crumb), never siblings of `dir` itself.
 let nav=include_str!("workspace_navigation.rs");
 assert!(nav.contains("fn open_child_menu("));assert!(!nav.contains("fn open_sibling_menu(\n"));
 assert!(nav.contains("paths.get(index + 1).cloned()"));
 let body=nav.split("fn open_child_menu(").nth(1).unwrap().split("fn open_root_menu(").next().unwrap();
 assert!(body.contains("load(dir.clone()"));assert!(body.contains("list_siblings(&dir"));assert!(!body.contains("path.parent()"));
}}

#[cfg(test)]
mod recent_time_tests {
    use super::format_recent_time;

    #[test]
    fn formats_recent_thresholds() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert_eq!(format_recent_time(0).0, "");
        assert_eq!(format_recent_time(now - 10).0, "刚刚");
        assert_eq!(format_recent_time(now - 125).0, "2 分钟前");
        let day = format_recent_time(now - 26 * 3600).0;
        assert!(day == "昨天 " .to_string() + &format_recent_time(now - 26 * 3600).0[6..] || day.contains('-') || day.starts_with("昨天"));
    }
}
