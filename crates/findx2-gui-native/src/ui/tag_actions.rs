//! 标签 UI：持久化、身份键解析、筛选刷新、右键子菜单与编辑浮层。
use super::*;
use crate::tag_ui::{self, RowTag, TagFilter};
use crate::tags::TagColor;
use crate::ui::browser_table::BrowserTable;
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

impl MainWindow {
    pub(super) fn save_tag_store(&self) {
        if let Err(e) = self.tag_ui.save(&self.tag_store_path) {
            eprintln!("[findx-tags] save failed: {e}");
        }
    }

    pub(super) fn tag_row_map<'a>(
        &'a self,
        paths: impl Iterator<Item = &'a str>,
    ) -> BTreeMap<String, Vec<RowTag>> {
        self.tag_ui.rows_map(paths)
    }

    fn apply_tag_map(
        table: &Entity<TableState<BrowserTable>>,
        tags: BTreeMap<String, Vec<RowTag>>,
        cx: &mut Context<Self>,
    ) {
        table.update(cx, |t, cx| {
            t.delegate_mut().tags = tags;
            t.refresh(cx);
        });
    }

    /// Repaint both visible tables from the store (no disk work).
    pub(super) fn publish_tag_rows(&mut self, cx: &mut Context<Self>) {
        let search_tags = self.tag_row_map(self.hits.iter().map(|h| h.path.as_str()));
        let browser_tags = self.tag_row_map(self.workspace.rows.iter().map(|h| h.path.as_str()));
        self.table.update(cx, |t, cx| {
            t.delegate_mut().tags = search_tags;
            t.refresh(cx);
        });
        Self::apply_tag_map(&self.workspace.table, browser_tags, cx);
        cx.notify();
    }

    /// Resolve `path -> volume|FRN` in the background; rows publish path-keyed
    /// maps so filtering/rendering can run without disk I/O on the UI thread.
    pub(super) fn resolve_tag_keys(
        &mut self,
        paths: impl IntoIterator<Item = String>,
        cx: &mut Context<Self>,
    ) {
        if self.tag_ui.store.files.is_empty() {
            return;
        }
        let mut wanted = Vec::new();
        let mut seen = HashSet::new();
        for path in paths {
            let normalized = crate::tags::path_key(Path::new(&path));
            if !seen.insert(normalized) {
                continue;
            }
            if self.tag_ui.mark_pending(&path) {
                wanted.push(path);
            }
        }
        if wanted.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let resolved = cx
                .background_spawn(async move {
                    wanted
                        .into_iter()
                        .map(|path| {
                            let key = crate::file_identity::capture(Path::new(&path))
                                .map(|stamp| tag_ui::stamp_key(&stamp))
                                .unwrap_or_else(|_| crate::tags::path_key(Path::new(&path)));
                            (path, key)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |this, cx| {
                for (path, key) in resolved {
                    this.tag_ui.promote_path_assignment(&path, &key);
                }
                if this.tag_ui.take_dirty() {
                    this.save_tag_store();
                }
                this.publish_tag_rows(cx);
                this.refresh_tag_dependent_views(cx);
            })
            .ok();
        })
        .detach();
    }

    fn directory_tag_filter_active(&self) -> bool {
        self.tag_ui.sidebar_filter.is_some()
            || TagFilter::for_query(&self.tag_ui.store, &self.workspace.filter_text).is_active()
    }

    fn search_tag_filter_active(&self) -> bool {
        self.tag_ui.sidebar_filter.is_some()
    }

    /// Re-apply the tag filter after async key resolution or a store mutation.
    pub(super) fn refresh_tag_dependent_views(&mut self, cx: &mut Context<Self>) {
        if self.workspace.mode == ViewMode::Search {
            if self.search_tag_filter_active() {
                self.apply_search_tag_filter(cx);
                self.sync_table(false, cx);
                self.request_preview(cx, true);
            }
        } else if self.workspace.mode == ViewMode::Directory
            && !self.workspace.listing
            && self.directory_tag_filter_active()
        {
            let focus = self.active_workspace_hit().map(|h| h.path);
            self.schedule_directory_filter(focus, cx);
        }
    }

    /// Force a re-filter even when the sidebar selection is being cleared.
    pub(super) fn force_refresh_tag_listing(&mut self, cx: &mut Context<Self>) {
        if self.workspace.mode == ViewMode::Search {
            self.apply_search_tag_filter(cx);
            self.sync_table(false, cx);
            self.request_preview(cx, true);
        } else if self.workspace.mode == ViewMode::Directory && !self.workspace.listing {
            let focus = self.active_workspace_hit().map(|h| h.path);
            self.schedule_directory_filter(focus, cx);
        }
    }

    pub(super) fn apply_search_tag_filter(&mut self, cx: &mut Context<Self>) {
        let selected_path = self
            .selected
            .and_then(|i| self.hits.get(i))
            .map(|h| h.path.clone());
        let filter = TagFilter::combined(
            &self.tag_ui.store,
            self.tag_ui.sidebar_filter.as_deref(),
            "",
        );
        self.hits = tag_ui::filter_rows(
            &self.hits_all,
            &self.tag_ui.path_keys,
            &filter,
            &self.tag_ui.store,
        );
        self.selected = selected_path.and_then(|path| {
            self.hits
                .iter()
                .position(|h| {
                    crate::file_transfer::path_key(std::path::Path::new(&h.path))
                        == crate::file_transfer::path_key(std::path::Path::new(&path))
                })
        });
        self.search_selection.clear();
        self.search_selection.extend(self.selected);
        let _ = cx;
    }

    /// Sidebar click: filter the current listing to this tag; click again clears.
    pub(super) fn toggle_sidebar_tag(&mut self, id: String, cx: &mut Context<Self>) {
        self.tag_ui.sidebar_filter = if self.tag_ui.sidebar_filter.as_deref() == Some(id.as_str()) {
            None
        } else {
            Some(id)
        };
        self.force_refresh_tag_listing(cx);
        cx.notify();
    }

    /// Keys for the current selection, resolved by identity where possible.
    fn selected_tag_keys(&mut self) -> Vec<String> {
        let hits = self.selected_file_hits();
        let mut keys = Vec::with_capacity(hits.len());
        for hit in &hits {
            keys.push(self.tag_ui.resolve_path_key(&hit.path));
        }
        if self.tag_ui.take_dirty() {
            self.save_tag_store();
        }
        keys
    }

    pub(super) fn toggle_selection_tag(&mut self, tag_id: &str, cx: &mut Context<Self>) {
        let keys = self.selected_tag_keys();
        if keys.is_empty() {
            self.transient_file_notice("请先选择文件".into(), cx);
            return;
        }
        let count = keys.len();
        let all = keys.iter().all(|key| {
            self.tag_ui
                .store
                .files
                .get(key)
                .is_some_and(|ids| ids.iter().any(|id| id == tag_id))
        });
        tag_ui::toggle_keys(&mut self.tag_ui.store, &keys, tag_id);
        self.save_tag_store();
        self.publish_tag_rows(cx);
        self.refresh_tag_dependent_views(cx);
        let name = self
            .tag_ui
            .store
            .tag(tag_id)
            .map(|t| t.name.clone())
            .unwrap_or_default();
        self.transient_file_notice(
            if all {
                format!("已从 {count} 项移除标签「{name}」")
            } else {
                format!("已为 {count} 项添加标签「{name}」")
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn clear_selection_tags(&mut self, cx: &mut Context<Self>) {
        let keys = self.selected_tag_keys();
        if keys.is_empty() {
            self.transient_file_notice("请先选择文件".into(), cx);
            return;
        }
        let count = keys.len();
        for key in &keys {
            self.tag_ui.store.clear(key);
        }
        self.save_tag_store();
        self.publish_tag_rows(cx);
        self.refresh_tag_dependent_views(cx);
        self.transient_file_notice(format!("已清除 {count} 项的标签"), cx);
        cx.notify();
    }

    /// Rename/move hook: move tag assignments with the file; Ctrl+Z calls the
    /// same method in reverse so the old key is restored.
    pub(super) fn rekey_tags_on_change(
        &mut self,
        from: &Path,
        to: &Path,
        cx: &mut Context<Self>,
    ) {
        if self.tag_ui.rekey_paths(from, to) {
            self.save_tag_store();
            self.publish_tag_rows(cx);
        }
    }

    pub(super) fn open_tag_editor(
        &mut self,
        edit_id: Option<String>,
        targets: Vec<String>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (name, color) = match edit_id.as_deref().and_then(|id| self.tag_ui.store.tag(id)) {
            Some(tag) => (tag.name.clone(), tag.color),
            None => (String::new(), TagColor::default()),
        };
        self.tag_name_input
            .update(cx, |input, cx| input.set_value(name, window, cx));
        self.tag_editor = Some(TagEditor {
            edit_id,
            targets,
            position,
            color,
            error: None,
        });
        // 同步 focus 一次；右键菜单关掉当帧还可能抢焦点，再 defer 一次兜住。
        self.tag_name_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.defer_in(window, |this, window, cx| {
            if this.tag_editor.is_none() {
                return;
            }
            this.tag_name_input
                .update(cx, |input, cx| input.focus(window, cx));
        });
        cx.notify();
    }

    pub(super) fn open_tag_editor_for_selection(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = self.selected_tag_keys();
        self.open_tag_editor(None, targets, position, window, cx);
    }

    pub(super) fn close_tag_editor(&mut self, cx: &mut Context<Self>) {
        self.tag_editor = None;
        cx.notify();
    }

    pub(super) fn submit_tag_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.tag_editor.as_ref() else {
            return;
        };
        let edit_id = editor.edit_id.clone();
        let editing = edit_id.is_some();
        let targets = editor.targets.clone();
        let color = editor.color;
        let name = self.tag_name_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            if let Some(editor) = self.tag_editor.as_mut() {
                editor.error = Some("标签名不能为空".into());
            }
            cx.notify();
            return;
        }
        let id = if let Some(id) = edit_id {
            if !self.tag_ui.rename_tag(&id, &name) {
                if let Some(editor) = self.tag_editor.as_mut() {
                    editor.error = Some("标签名为空或与现有标签重名".into());
                }
                cx.notify();
                return;
            }
            self.tag_ui.set_tag_color(&id, color);
            id
        } else {
            let id = self.tag_ui.store.create(&name, color).id.clone();
            self.tag_ui.set_tag_color(&id, color);
            for key in &targets {
                tag_ui::set_key_tag(&mut self.tag_ui.store, key, &id, true);
            }
            id
        };
        self.tag_editor = None;
        self.save_tag_store();
        self.publish_tag_rows(cx);
        self.refresh_tag_dependent_views(cx);
        let suffix = if targets.is_empty() {
            String::new()
        } else {
            format!("，已加到 {} 项", targets.len())
        };
        self.transient_file_notice(
            format!(
                "标签「{name}」已{}保存{suffix}",
                if editing { "" } else { "创建并" }
            ),
            cx,
        );
        let _ = id;
        cx.notify();
    }

    pub(super) fn rename_tag_from_manager(
        &mut self,
        id: String,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_tag_editor(Some(id), Vec::new(), position, window, cx);
    }

    pub(super) fn set_tag_color_from_manager(
        &mut self,
        id: &str,
        color: TagColor,
        cx: &mut Context<Self>,
    ) {
        if self.tag_ui.set_tag_color(id, color) {
            self.save_tag_store();
            self.publish_tag_rows(cx);
        }
        cx.notify();
    }

    pub(super) fn delete_tag_from_manager(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.tag_ui.delete_tag(id) {
            self.save_tag_store();
            self.publish_tag_rows(cx);
            self.force_refresh_tag_listing(cx);
            self.transient_file_notice("标签已删除".into(), cx);
        }
        cx.notify();
    }

    /// `标签` 子菜单：勾选项 + 新建/清除。菜单动作直接复用同一个 store。
    pub(super) fn tag_context_submenu(
        &mut self,
        menu: PopupMenu,
        window: &mut Window,
        cx: &mut App,
    ) -> PopupMenu {
        let hits = self.selected_file_hits();
        let icon = Icon::default().path("icons/tag.svg");
        if hits.is_empty() {
            let submenu = PopupMenu::build(window, cx, |menu, _, _| menu.label("请先选择文件"));
            return menu.item(PopupMenuItem::submenu("标签", submenu).icon(icon));
        }
        let mut keys = Vec::with_capacity(hits.len());
        for hit in &hits {
            keys.push(self.tag_ui.resolve_path_key(&hit.path));
        }
        if self.tag_ui.take_dirty() {
            self.save_tag_store();
        }
        let entries = tag_ui::menu_state(&self.tag_ui.store, &keys);
        let owner = self.self_weak.clone();
        let editor_owner = owner.clone();
        let submenu = PopupMenu::build(window, cx, move |mut menu, _, _| {
                for entry in &entries {
                    let tag_id = entry.id.clone();
                    let tag_name = entry.name.clone();
                    let color = entry.color;
                    let checked = entry.checked;
                    let owner = owner.clone();
                    menu = menu.item(
                        PopupMenuItem::element(move |_, _| {
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .w(px(9.))
                                        .h(px(9.))
                                        .rounded_full()
                                        .flex_shrink_0()
                                        .bg(rgba((color.rgb() << 8) | 0xff)),
                                )
                                .child(tag_name.clone())
                        })
                        .checked(checked)
                        .on_click(move |_, _, cx| {
                            let tag_id = tag_id.clone();
                            let _ = owner.update(cx, |this, cx| {
                                this.toggle_selection_tag(&tag_id, cx)
                            });
                        }),
                    );
                }
                menu.separator()
                    .item(
                        PopupMenuItem::element(move |_, _| {
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(Icon::default().path("icons/tag.svg").size_4())
                                .child("新建标签…")
                        })
                        .on_click(move |_, window, cx| {
                            let position = window.mouse_position();
                            let _ = editor_owner.update(cx, |this, cx| {
                                this.open_tag_editor_for_selection(position, window, cx)
                            });
                        }),
                    )
                    .item(
                        PopupMenuItem::element(move |_, _| {
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    Icon::default().path("icons/circle-slash.svg").size_4(),
                                )
                                .child("清除标签")
                        })
                        .on_click(move |_, _, cx| {
                            let _ = owner.update(cx, |this, cx| this.clear_selection_tags(cx));
                        }),
                    )
        });
        menu.item(PopupMenuItem::submenu("标签", submenu).icon(icon))
    }

    fn tag_color_row(
        selected: TagColor,
        prefix: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        h_flex().gap_1().children(TagColor::ALL.into_iter().enumerate().map(|(i, color)| {
            let on = color == selected;
            Button::new(SharedString::from(format!("{prefix}-color-{i}")))
                .ghost()
                .w(px(24.))
                .h(px(24.))
                .px_0()
                .rounded_full()
                .tooltip(color.label())
                .child(
                    div()
                        .w(px(14.))
                        .h(px(14.))
                        .rounded_full()
                        .bg(rgba((color.rgb() << 8) | 0xff))
                        .when(on, |dot| dot.border_2().border_color(tokens.text_primary)),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(editor) = this.tag_editor.as_mut() {
                        editor.color = color;
                    }
                    cx.notify();
                }))
        }))
    }

    pub(super) fn render_tag_editor(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(editor) = self.tag_editor.as_ref() else {
            return div().into_any_element();
        };
        let tokens = Self::tokens(cx);
        let position = editor.position;
        let title = if editor.edit_id.is_some() { "编辑标签" } else { "新建标签" };
        let color = editor.color;
        let error = editor.error.clone();
        let confirm = if editor.edit_id.is_some() { "保存" } else { "创建" };
        let colors = Self::tag_color_row(color, "tag-editor", cx);
        deferred(
            anchored()
                .position(position)
                .snap_to_window_with_margin(px(8.))
                .child(
                    v_flex()
                        .id("tag-editor")
                        .w(px(300.))
                        .p_3()
                        .gap_3()
                        .rounded_lg()
                        .border_1()
                        .border_color(tokens.border)
                        .bg(tokens.surface_raised)
                        .shadow_lg()
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(title))
                        .child(Input::new(&self.tag_name_input).w_full().h(px(30.)))
                        .child(colors)
                        .when_some(error, |v, error| {
                            v.child(div().text_xs().text_color(tokens.error).child(error))
                        })
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new("tag-editor-cancel")
                                        .label("取消")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_tag_editor(cx)
                                        })),
                                )
                                .child(
                                    Button::new("tag-editor-confirm")
                                        .primary()
                                        .label(confirm)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_tag_editor(cx)
                                        })),
                                ),
                        ),
                ),
        )
        .with_priority(gpui_kit::base::POPUP_PRIORITY)
        .into_any_element()
    }

    pub(super) fn render_tag_manager(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let tags = self.tag_ui.store.tags().to_vec();
        let owner = cx.entity();
        let mut list = v_flex().w_full().gap_1();
        for tag in &tags {
            let id_color = tag.id.clone();
            let id_delete = tag.id.clone();
            let id_rename = tag.id.clone();
            let color = tag.color;
            let owner_color = owner.clone();
            let owner_delete = owner.clone();
            list = list.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .px_1()
                    .py_1()
                    .rounded_sm()
                    .hover(|s| s.bg(tokens.hover))
                    .child(
                        div()
                            .w(px(10.))
                            .h(px(10.))
                            .rounded_full()
                            .flex_shrink_0()
                            .bg(rgba((color.rgb() << 8) | 0xff)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_ellipsis()
                            .child(tag.name.clone()),
                    )
                    .child(
                        h_flex().gap_0p5().children(TagColor::ALL.into_iter().map(|c| {
                            let color_owner = owner_color.clone();
                            let id = id_color.clone();
                            Button::new(SharedString::from(format!("tag-manager-{}-{}", id, c.label())))
                                .ghost()
                                .w(px(18.))
                                .h(px(18.))
                                .px_0()
                                .tooltip(c.label())
                                .child(
                                    div()
                                        .w(px(10.))
                                        .h(px(10.))
                                        .rounded_full()
                                        .bg(rgba((c.rgb() << 8) | 0xff)),
                                )
                                .on_click(move |_, _, cx| {
                                    let id = id.clone();
                                    color_owner.update(cx, |this, cx| {
                                        this.set_tag_color_from_manager(&id, c, cx)
                                    });
                                })
                        })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("tag-manager-rename-{id_rename}")))
                            .ghost()
                            .w(px(22.))
                            .h(px(22.))
                            .px_0()
                            .icon(Icon::default().path("icons/pencil.svg"))
                            .tooltip("重命名")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let position = window.mouse_position();
                                this.rename_tag_from_manager(id_rename.clone(), position, window, cx);
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("tag-manager-delete-{id_delete}")))
                            .ghost()
                            .w(px(22.))
                            .h(px(22.))
                            .px_0()
                            .icon(Icon::default().path("icons/trash.svg"))
                            .tooltip("删除标签（同时清理文件引用）")
                            .on_click(move |_, _, cx| {
                                let id = id_delete.clone();
                                owner_delete.update(cx, |this, cx| {
                                    this.delete_tag_from_manager(&id, cx)
                                });
                            }),
                    ),
            );
        }
        if tags.is_empty() {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child("还没有标签。右键文件 →「标签」→ 新建标签。"),
            );
        }
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(rgba(0x00000055))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.tag_manager_open = false;
                cx.notify();
            }))
            .child(
                v_flex()
                    .w(px(440.))
                    .max_h_full()
                    .m_4()
                    .p_4()
                    .gap_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.surface_raised)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(div().text_base().font_weight(FontWeight::SEMIBOLD).child("管理标签"))
                            .child(
                                Button::new("tag-manager-close")
                                    .ghost()
                                    .icon(IconName::Close)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.tag_manager_open = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().text_xs().text_color(tokens.text_secondary).child("重命名与改色即时生效；删除标签会清理所有文件引用。"))
                    .child(div().flex_1().min_h_0().overflow_y_scrollbar().child(list))
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("tag-manager-new")
                                    .primary()
                                    .label("新建标签…")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let position = window.mouse_position();
                                        this.open_tag_editor(None, Vec::new(), position, window, cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }
    /// 侧栏标签「在新标签页中打开」：新建目录标签，平铺该标签下全部文件/文件夹。
    pub(crate) fn open_tag_flat_tab(
        &mut self,
        tag_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tag) = self.tag_ui.store.tag(&tag_id).cloned() else {
            self.workspace.status = "标签不存在".into();
            cx.notify();
            return;
        };
        if self.settings_page.is_some() || self.workspace.tabs.len() >= 12 {
            self.workspace.status = "最多同时打开 12 个目录标签".into();
            cx.notify();
            return;
        }
        self.new_directory_tab(window, cx);
        // 虚拟路径只为页签标题：file_name = 标签名。
        self.workspace.location = PathBuf::from(format!("标签：{}", tag.name));
        self.workspace.tag_flat_id = Some(tag_id.clone());
        self.update_location_input(cx);
        self.reload_tag_flat_tab(&tag_id, cx);
    }

    pub(crate) fn reload_tag_flat_tab(&mut self, tag_id: &str, cx: &mut Context<Self>) {
        let name = self
            .tag_ui
            .store
            .tag(tag_id)
            .map(|t| t.name.clone())
            .unwrap_or_else(|| tag_id.to_string());
        let rows = self.tag_ui.flat_hits_for_tag(tag_id);
        let n = rows.len();
        self.workspace.listing = false;
        self.workspace.tag_flat_id = Some(tag_id.to_string());
        self.workspace.location = PathBuf::from(format!("标签：{name}"));
        self.update_location_input(cx);
        self.workspace.status = format!("标签「{name}」· {n} 项（平铺）");
        self.set_workspace_rows(rows, None, false, cx);
        self.publish_tag_rows(cx);
        cx.notify();
    }

    pub(super) fn render_tag_sidebar_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let tags = self.tag_ui.store.tags().to_vec();
        let counts = self.tag_ui.sidebar_counts();
        let selected = self.tag_ui.sidebar_filter.clone();
        let row_width = (self.actual_sidebar_width - 16.).max(88.);
        let mut list = v_flex().w_full().gap_1();
        for tag in &tags {
            let id = tag.id.clone();
            let on = selected.as_deref() == Some(id.as_str());
            let count = counts.get(&tag.id).copied().unwrap_or(0);
            let focus = self.focus.clone();
            let menu_id = SharedString::from(tag.id.clone());
            let menu_id_rename = menu_id.clone();
            let menu_id_delete = menu_id.clone();
            list = list.child(
                div()
                    .w_full()
                    .context_menu(move |menu, _, _| {
                        menu.menu(
                            "在新标签页中打开",
                            Box::new(SidebarOpenTagTab {
                                tag_id: menu_id.clone(),
                            }),
                        )
                        .menu(
                            "重命名…",
                            Box::new(SidebarRenameTag {
                                tag_id: menu_id_rename.clone(),
                            }),
                        )
                        .separator()
                        .menu(
                            "删除标签",
                            Box::new(SidebarDeleteTag {
                                tag_id: menu_id_delete.clone(),
                            }),
                        )
                        .action_context(focus.clone())
                    })
                    .child(
                        Button::new(SharedString::from(format!("sidebar-tag-{}", tag.id)))
                            .ghost()
                            .w_full()
                            .h(px(28.))
                            .px_0()
                            .accessibility_label(tag.name.clone())
                            .selected(on)
                            .child(
                                h_flex()
                                    .w(px(row_width))
                                    .h(px(28.))
                                    .px_1()
                                    .gap_2()
                                    .items_center()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .when(on, |this| this.bg(tokens.row_selected))
                                    .when(!on, |this| {
                                        this.hover(|s| s.bg(tokens.row_selected.opacity(0.55)))
                                    })
                                    .child(
                                        div()
                                            .w(px(3.))
                                            .h(px(12.))
                                            .rounded_sm()
                                            .when(on, |this| this.bg(tokens.accent))
                                            .when(!on, |this| this.bg(hsla(0., 0., 0., 0.))),
                                    )
                                    .child(
                                        div()
                                            .w(px(9.))
                                            .h(px(9.))
                                            .rounded_full()
                                            .flex_shrink_0()
                                            .bg(rgba((tag.color.rgb() << 8) | 0xff)),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_sm()
                                            .text_ellipsis()
                                            .text_color(if on {
                                                tokens.accent
                                            } else {
                                                tokens.text_primary
                                            })
                                            .child(tag.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(tokens.text_tertiary)
                                            .child(count.to_string()),
                                    ),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_sidebar_tag(id.clone(), cx)
                            })),
                    ),
            );
        }
        if tags.is_empty() {
            list = list.child(
                div()
                    .px_1()
                    .py_1()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child("还没有标签。右键文件 →「标签」新建。"),
            );
        }
        v_flex()
            .w_full()
            .gap_1()
            .child(
                div()
                    .w_full()
                    .px_2()
                    .pt_2()
                    .pb_1()
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .text_color(tokens.text_tertiary)
                                    .text_xs()
                                    .child("标签"),
                            )
                            .child(
                                Button::new("sidebar-tag-manage")
                                    .ghost()
                                    .w(px(22.))
                                    .h(px(22.))
                                    .px_0()
                                    .icon(Icon::default().path("icons/ellipsis.svg"))
                                    .tooltip("管理标签")
                                    .accessibility_label("管理标签")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.tag_manager_open = true;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(list)
            .into_any_element()
    }
}