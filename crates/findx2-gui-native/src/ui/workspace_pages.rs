//! Three deliberately different information architectures, inside one custom window shell.
use super::*;
use crate::prefs::BrowserViewMode;
use crate::settings_logic::ContentDefaultMode;
use findx2_ipc::SearchHitDto;
use gpui_kit::component::FocusableExt as _;
use gpui_kit::component::popover::Popover;
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu};
use gpui_kit::AnimationExt as _;

impl MainWindow {
    pub(in super::super) fn render_workspace_page(
        &mut self,
        sidebar: bool,
        preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body: AnyElement = match self.workspace.mode {
            ViewMode::Search => v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(self.render_search_toolbar(preview, cx))
                .child(
                    h_flex()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .items_stretch()
                        .overflow_hidden()
                        .when(sidebar, |view| view.child(self.render_sidebar(cx)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .min_h_0()
                                .child(self.render_workspace_center(window, cx)),
                        )
                        .when(preview, |view| view.child(self.render_preview(cx)))
                        // Paint resize handles last so they overlay the joins
                        // instead of inserting a transparent gutter.
                        .when(sidebar, |view| {
                            view.child(self.render_sidebar_separator(window, cx))
                        })
                        .when(preview, |view| {
                            view.child(self.render_preview_separator(window, cx))
                        }),
                )
                .into_any_element(),
            // 标签和地址栏像搜索栏一样横跨整页，左边到侧栏、右边到预览。
            // 侧栏、列表、预览都从这两条下面开始。
            ViewMode::Directory => v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .child(self.render_directory_tabs(preview, cx))
                .child(self.render_directory_toolbar(preview, cx))
                .child(
                    h_flex()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .items_stretch()
                        .overflow_hidden()
                        .when(sidebar, |view| view.child(self.render_locations(cx)))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_h_0()
                                .min_w_0()
                                .items_stretch()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .min_h_0()
                                        .child(self.render_workspace_center(window, cx)),
                                )
                                .when(self.dual.is_some(), |row| {
                                    row.child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .min_h_0()
                                            .child(self.render_dual_pane(cx)),
                                    )
                                }),
                        )
                        .when(preview, |view| view.child(self.render_preview(cx)))
                        .when(sidebar, |view| {
                            view.child(self.render_sidebar_separator(window, cx))
                        })
                        .when(preview, |view| {
                            view.child(self.render_preview_separator(window, cx))
                        }),
                )
                .into_any_element(),
            ViewMode::Usage => v_flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .overflow_hidden()
                .child(self.render_usage_toolbar(cx))
                .child(self.render_workspace_usage(cx))
                .into_any_element(),
        };
        // Page-enter slide (Argus parity, stock GPUI): new mode glides in
        // +32px -> 0 over 250ms ease-out with full opacity throughout.
        // A fresh animation id per page_epoch restarts the slide on every
        // mode switch; same-mode navigation reuses the id (no replay).
        // `relative` keeps layout stable: only paint offset changes per frame.
        // Honour the global motion kill-switch (settings UI binding follows).
        if self.session.read(cx).prefs.reduce_motion {
            return body;
        }
        let epoch = self.workspace.page_epoch;
        // This wrapper MUST be a flex column: `body` carries `flex_1()` and only
        // expands to fill when its parent is a flex container. A plain non-flex
        // container here collapses `body` to content height and leaves a blank
        // strip between the page and the status bar.
        v_flex()
            .relative()
            .size_full()
            .child(body)
            .with_animation(
                gpui_kit::ElementId::named_usize("page-enter", epoch as usize),
                gpui_kit::Animation::new(std::time::Duration::from_millis(
                    crate::ui::motion::PAGE_ENTER_MS,
                ))
                .with_easing(crate::ui::motion::ease_out_cubic),
                move |el, delta| {
                    el.left(px(crate::ui::motion::PAGE_ENTER_PX * (1.0 - delta)))
                        .opacity(delta)
                },
            )
            .into_any_element()
    }

    pub(super) fn tool_button(
        &self,
        id: &'static str,
        label: &'static str,
        action: u8,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> Button {
        // An empty `.label("")` still engages gpui-kit's "icon + label"
        // layout (gap + a label slot), so a selected icon-only control
        // paints a large empty highlight to the right of the icon.
        // Only attach a label when there is visible text.
        let mut button = Button::new(id)
            .ghost()
            .icon(match action {
                0 => IconName::PanelRight,
                1 => IconName::Settings,
                2 => IconName::Ellipsis,
                _ => IconName::FolderOpen,
            })
            .selected(selected)
            .h(px(30.))
            .px_2();
        if !label.is_empty() && label != "⋯" {
            button = button.label(label).tooltip(label);
        } else if label == "⋯" {
            button = button.tooltip("文件操作");
        } else {
            // icon-only：没有文字标签，但必须有 tooltip，否则鼠标悬停毫无提示。
            // 按 action 给默认说明，调用方传空 label 即可得到「只有图标」的控件。
            button = button.tooltip(match action {
                0 => "预览面板",
                1 => "设置",
                2 => "文件操作",
                3 => "在文件夹中显示",
                _ => "",
            });
        }
        button
            .on_click(cx.listener(move |this, _, window, cx| match action {
                0 => this.toggle_panel(search_logic::PanelKind::Preview, selected, cx),
                1 => this.open_settings_page(window, cx),
                2 => {
                    this.show_file_menu(window, cx);
                }
                3 => this.workspace_reveal(cx),
                _ => {}
            }))
    }

    /// 搜索框输入框内左侧的三段 switch（名称/全文/混合，直选）。
    /// 去边框底色、直接长在输入框底色上；选中态只靠滑动指示块 + 加粗。
    /// tooltip 保留完整语义即拼音入口。
    /// 搜索框内部右侧的选项图标组：Aa（大小写）/ ab（全匹配）/ *（通配符）/ OR。
    /// 点击即切换并立刻重搜；状态不落盘（会话内有效）。
    fn search_option_icons(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        let opts: [(&'static str, &'static str, &'static str, bool); 4] = [
            (
                "search-opt-case",
                "Aa",
                "区分大小写：标题搜索精确生效；全文搜索按原文后置过滤",
                self.search_match_case,
            ),
            (
                "search-opt-exact",
                "ab",
                "全匹配：整串连续出现才算命中（关闭 = 分词匹配）",
                self.search_exact,
            ),
            (
                "search-opt-glob",
                "*",
                "通配符：* 任意多字，? 单字（关闭时按字面）",
                self.search_wildcard,
            ),
            (
                "search-opt-or",
                "OR",
                "OR 模式：分词词任一命中即可（默认 AND 全要）",
                self.search_or,
            ),
        ];
        h_flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(1.))
            .pr(px(2.))
            .children(opts.into_iter().map(|(id, label, tip, on)| {
                let entity = cx.entity();
                Button::new(id)
                    .ghost()
                    .label(label)
                    .selected(on)
                    .h(px(18.))
                    .px(px(4.))
                    .tooltip(tip)
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |this, cx| {
                            match id {
                                "search-opt-case" => {
                                    this.search_match_case = !this.search_match_case
                                }
                                "search-opt-exact" => this.search_exact = !this.search_exact,
                                "search-opt-glob" => this.search_wildcard = !this.search_wildcard,
                                "search-opt-or" => this.search_or = !this.search_or,
                                _ => {}
                            }
                            cx.notify();
                            // 选项变化立即按新口径重搜（有查询词时）。
                            if !this.current_query(cx).trim().is_empty() {
                                this.run_search(cx);
                            }
                        })
                    })
            }))
    }

    fn mode_segmented(&self, cx: &mut Context<Self>) -> impl IntoElement {        use crate::settings_logic::{CONTENT_MODE_PAD_X, CONTENT_MODE_SEG_W};
        let tokens = Self::tokens(cx);
        let gx = self.content_mode_glide_px;
        h_flex()
            .id("search-content-mode")
            .relative()
            .flex_shrink_0()
            .items_center()
            .h(px(24.))
            .pl(px(CONTENT_MODE_PAD_X))
            .cursor_pointer()
            .tooltip({
                let tip: SharedString =
                    "检索范围：标题 / 全文 / 混合。全文支持拼音首字母与全拼；点击切换"
                        .into();
                move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                        .build(window, cx)
                }
            })
            // 滑动指示块：位置由逐帧动画驱动（set_content_mode 起任务）。
            .child(
                div()
                    .absolute()
                    .top(px(1.))
                    .bottom(px(1.))
                    .left(px(gx))
                    .w(px(CONTENT_MODE_SEG_W))
                    .rounded_md()
                    .bg(tokens.row_selected),
            )
            .children(
                [
                    ContentDefaultMode::Name,
                    ContentDefaultMode::Content,
                    ContentDefaultMode::Mix,
                ]
                .into_iter()
                .map(|m| {
                    let active = self.content_mode == m;
                    div()
                        .id(SharedString::from(format!(
                            "search-mode-{}",
                            m.as_str()
                        )))
                        .w(px(CONTENT_MODE_SEG_W))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .whitespace_nowrap()
                        .cursor_pointer()
                        .when(active, |d| {
                            d.text_color(tokens.text_primary)
                                .font_weight(FontWeight::SEMIBOLD)
                        })
                        .when(!active, |d| d.text_color(tokens.text_secondary))
                        .child(m.label())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.set_content_mode(m, window, cx);
                        }))
                }),
            )
            // 与右侧真实输入框之间的小分隔线（弱化存在感，只做分区）。
            // 左侧留白与此分隔线左侧间距相等（CONTENT_MODE_PAD_X），左右对称。
            .child(
                div()
                    .w(px(1.))
                    .h(px(16.))
                    .flex_shrink_0()
                    .bg(tokens.border_soft)
                    .ml(px(crate::settings_logic::CONTENT_MODE_PAD_X)),
            )
    }

    fn render_search_toolbar(&self, preview: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        // 全文索引的「建立/重建」入口已从工具条移除（统一走设置页），
        // 这里只需要判断「能不能搜全文」来决定搜索框是否挂模式切换器。
        let content_enabled = {
            let session = self.session.read(cx);
            session.settings.content_enabled
                && crate::settings_logic::content_index_searchable(&session.content_index.state)
        };
        h_flex()
            .w_full()
            .px_3()
            .py_2()
            .gap_2()
            .flex_shrink_0()
            .bg(tokens.bg)
            .border_b_1()
            .border_color(tokens.border)
            .when_some(self.search_scope.as_ref(), |view, path| {
                view.child(
                    div()
                        .id("search-scope-summary")
                        .min_w_0()
                        .max_w(px(190.))
                        .tooltip({
                            let full = display_path(path);
                            move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(full.clone())
                                    .build(window, cx)
                            }
                        })
                        .text_xs()
                        .text_color(tokens.text_secondary)
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(format!("范围：{}（含子目录）", display_path(path))),
                )
                .child(
                    Button::new("return-global-search")
                        .icon(Icon::default().path("icons/arrow-left.svg"))
                        .ghost()
                        .label("返回全局")
                        .on_click(cx.listener(|this, _, _, cx| this.return_global_search(cx))),
                )
            })
            .child(
                div().flex_1().min_w_0().child({
                    let input = Input::new(&self.search)
                        .cleanable(false)
                        .focus_bordered(false)
                        .suffix(self.search_option_icons(cx));
                    if content_enabled {
                        input.prefix(self.mode_segmented(cx))
                    } else {
                        input
                    }
                }),
            )
            // 全文索引的状态/入口按钮已移除：搜索框右侧不再常驻「建立/重建全文索引」。
            // 这类低频、带破坏性的操作统一走设置页（设置 → 全文），避免误点重建。
            // 预览开关只要图标：文字标签在密集工具条里占地，图标 + tooltip 已经够。
            // 选中态由 `.selected()` 的底色承担（`tool_button` 里 icon-only 不挂 label 槽）。
            .child(self.tool_button("search-preview", "", 0, preview, cx))
    }

    pub(super) fn render_directory_table(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = Self::tokens(cx);
        let empty = self.workspace.rows.is_empty();
        let message = if self.workspace.listing {
            "正在读取目录…"
        } else if self.workspace.status.starts_with("目录读取失败") {
            "无法读取此目录；请检查位置、权限或磁盘连接。诊断见状态栏。"
        } else if !self.workspace.filter_text.is_empty() {
            if self.workspace.filter_recursive {
                "当前目录及子目录没有匹配项。"
            } else {
                "当前目录没有匹配项；本层过滤不包含子目录。"
            }
        } else {
            "此目录为空"
        };
        let owner = cx.weak_entity();
        let drop_owner = cx.weak_entity();
        let ext_owner = cx.weak_entity();
        div()
            .id("directory-table-context")
            .relative()
            .size_full()
            .child(crate::ui::native_focus::table_frame(
                DataTable::new(&self.workspace.table)
                    .focus_ring(false)
                    .scrollbar_visible(
                        true,
                        self.workspace
                            .table
                            .read(cx)
                            .delegate()
                            .widths
                            .iter()
                            .sum::<f32>()
                            > self.table_viewport_width + 0.5,
                    )
                    .bordered(false),
                self.table_navigation_focus.visible(
                    self.workspace
                        .table
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window),
                    window.is_window_active(),
                ),
                tokens.text_tertiary,
            ))
            .when(empty, |view| {
                view.child(
                    div()
                        .absolute()
                        .top(px(32.))
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .bg(tokens.bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .p_4()
                        .text_sm()
                        .text_color(tokens.text_secondary)
                        .child(message),
                )
            })
            .on_drop::<crate::ui::browser_table::FileDragPayload>(move |payload, _, cx| {
                let _ = drop_owner.update(cx, |view, cx| {
                    let target = view.workspace.location.clone();
                    view.drop_files_on_directory(payload.hits.clone(), true, target, cx)
                });
            })
            .on_drop::<gpui_kit::ExternalPaths>(move |paths, _, cx| {
                let _ = ext_owner.update(cx, |view, cx| {
                    let hits = view.external_hits(&paths.0);
                    let target = view.workspace.location.clone();
                    view.drop_files_on_directory(hits, false, target, cx)
                });
            })
            .context_menu(move |menu, window, cx| {
                owner
                    .update(cx, |view, cx| {
                        view.file_context_menu(menu, true, window, cx)
                    })
                    .unwrap()
            })
            .into_any_element()
    }

    pub(super) fn set_browser_view(&mut self, mode: BrowserViewMode, cx: &mut Context<Self>) {
        if self.workspace.browser_view == mode {
            return;
        }
        self.workspace.browser_view = mode;
        self.session.update(cx, |s, cx| {
            s.prefs.browser_view_mode = mode;
            crate::session::persist_prefs(s.prefs.clone(), cx);
        });
        cx.notify();
    }

    /// Search-recursive toggle for the active tab: only the filter scope
    /// changes. The listing stays single-level; a non-empty query searches
    /// the cached subtree, an empty query always shows the flat level.
    pub(super) fn set_filter_recursive(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Directory || self.workspace.tabs.is_empty() {
            return;
        }
        if self.workspace.filter_recursive == on {
            return;
        }
        self.workspace.filter_recursive = on;
        self.workspace.tabs[self.workspace.active_tab].filter_recursive = on;
        self.session.update(cx, |s, cx| {
            s.prefs.browser_recursive = on;
            crate::session::persist_prefs(s.prefs.clone(), cx);
        });
        if !self.workspace.filter_text.is_empty() {
            let focus = self.active_workspace_hit().map(|h| h.path);
            self.schedule_directory_filter(focus, cx);
        }
        cx.notify();
    }

    /// Cap for the icon grid: a wrapping flex renders every cell eagerly,
    /// so bound it and point at the list for huge directories.
    const GRID_CAP: usize = 1200;

    pub(super) fn render_directory_grid(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = Self::tokens(cx);
        let _ = window;
        let total = self.workspace.rows.len();
        let shown = total.min(Self::GRID_CAP);
        let empty_message = if self.workspace.listing {
            "正在读取目录…"
        } else if self.workspace.status.starts_with("目录读取失败") {
            "无法读取此目录；请检查位置、权限或磁盘连接。诊断见状态栏。"
        } else if !self.workspace.filter_text.is_empty() {
            if self.workspace.filter_recursive {
                "当前目录及子目录没有匹配项。"
            } else {
                "当前目录没有匹配项；本层过滤不包含子目录。"
            }
        } else {
            "此目录为空"
        };
        let owner = cx.weak_entity();
        let drop_owner = cx.weak_entity();
        let ext_owner = cx.weak_entity();
        div()
            .id("directory-grid-context")
            .relative()
            .size_full()
            .bg(tokens.bg)
            .overflow_y_scrollbar()
            .p_2()
            .child(
                h_flex()
                    .flex_wrap()
                    .w_full()
                    .items_start()
                    .gap_2()
                    .children(
                        self.workspace.rows[..shown]
                            .iter()
                            .enumerate()
                            .map(|(ix, hit)| self.grid_cell(ix, hit, cx)),
                    ),
            )
            .when(total == 0, |view| {
                view.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .p_4()
                        .text_sm()
                        .text_color(tokens.text_secondary)
                        .child(empty_message),
                )
            })
            .when(total > shown, |view| {
                view.child(
                    div()
                        .w_full()
                        .pt_2()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(format!(
                            "仅显示前 {shown} 项（共 {total} 项），切到列表查看全部。"
                        )),
                )
            })
            .on_drop::<crate::ui::browser_table::FileDragPayload>(move |payload, _, cx| {
                let _ = drop_owner.update(cx, |view, cx| {
                    let target = view.workspace.location.clone();
                    view.drop_files_on_directory(payload.hits.clone(), true, target, cx)
                });
            })
            .on_drop::<gpui_kit::ExternalPaths>(move |paths, _, cx| {
                let _ = ext_owner.update(cx, |view, cx| {
                    let hits = view.external_hits(&paths.0);
                    let target = view.workspace.location.clone();
                    view.drop_files_on_directory(hits, false, target, cx)
                });
            })
            .context_menu(move |menu, window, cx| {
                owner
                    .update(cx, |view, cx| {
                        view.file_context_menu(menu, true, window, cx)
                    })
                    .unwrap()
            })
            .into_any_element()
    }

    fn grid_cell(&self, ix: usize, hit: &SearchHitDto, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let selected = self.workspace.selected_rows.contains(&ix);
        let full = hit.path.clone();
        let owner = cx.weak_entity();
        let hover_path = hit.path.clone();
        let hover_path_down = hover_path.clone();
        let hover_dir = hit.is_directory;        // Same drag rule as table rows: a selected cell drags the selection.
        let drag_hits = if selected {
            self.workspace
                .selected_rows
                .iter()
                .filter_map(|&i| self.workspace.rows.get(i))
                .cloned()
                .collect()
        } else {
            vec![hit.clone()]
        };
        let drop_dir = if hit.is_directory {
            Some(PathBuf::from(hit.path.clone()))
        } else {
            None
        };
        let drop_owner = cx.weak_entity();
        v_flex()
            .id(("grid-cell", ix))
            .w(px(104.))
            .items_center()
            .py_2()
            .gap_1()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |v| v.bg(tokens.row_selected))
            .when(!selected, |v| {
                v.hover(|s| s.bg(tokens.row_selected.opacity(0.55)))
            })
            .tooltip({
                let full = full.clone();
                move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(full.clone()).build(window, cx)
                }
            })
            .child(crate::ui::file_icon::file_icon_sized(
                &hit.name,
                hit.is_directory,
                tokens,
                40.,
            ))
            .child(
                div()
                    .w_full()
                    .px_1()
                    .text_xs()
                    .text_center()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(if selected {
                        tokens.text_primary
                    } else {
                        tokens.text_secondary
                    })
                    .child(hit.name.clone()),
            )
            .on_drag(
                crate::ui::browser_table::FileDragPayload { hits: drag_hits },
                |payload, _, _, cx| {
                    cx.new(|_| crate::ui::browser_table::DragGhost {
                        label: format!("移动 {} 项", payload.hits.len().max(1)),
                    })
                },
            )
            .on_drop::<crate::ui::browser_table::FileDragPayload>(move |payload, _, cx| {
                if let Some(dir) = drop_dir.clone() {
                    let _ = drop_owner.update(cx, |view, cx| {
                        view.drop_files_on_directory(payload.hits.clone(), true, dir, cx)
                    });
                }
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.selection_pointer(false, ix, event.modifiers, cx);
                    if !event.modifiers.control && !event.modifiers.shift {
                        this.press_row = Some((false, ix, event.position));
                    }
                    if hover_dir {
                        this.queue_prefetch(PathBuf::from(hover_path_down.clone()), cx);
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseUpEvent, _, cx| {
                    this.collapse_press_selection(false, ix, event.modifiers, event.position, cx);
                }),
            )
            .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                if hover_dir {
                    this.note_directory_hover(PathBuf::from(hover_path.clone()), *hovering, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, _, cx| {
                    this.prepare_context_row(false, ix, cx)
                }),
            )
            .on_double_click(cx.listener(move |this, _, _, cx| {
                this.workspace_select(ix, cx);
                this.open_selected(cx)
            }))
            .context_menu(move |menu, window, cx| {
                owner
                    .update(cx, |view, cx| {
                        view.prepare_context_row(false, ix, cx);
                        view.file_context_menu(menu, false, window, cx)
                    })
                    .unwrap()
            })
            .into_any_element()
    }

    fn navigation_buttons(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // Hovering a nav button warms the target directory, so going
        // back/forward/up fills sizes instantly from cache.
        let back_target = self
            .workspace
            .history
            .back
            .last()
            .map(|r| r.path.clone());
        let fwd_target = self
            .workspace
            .history
            .forward
            .last()
            .map(|r| r.path.clone());
        let up_target = self
            .workspace
            .location
            .parent()
            .map(|p| p.to_path_buf());
        h_flex().flex_shrink_0().gap_1().children(
            [
                ("directory-back", "后退（Alt+Left）", 0),
                ("directory-forward", "前进（Alt+Right）", 1),
                ("directory-up", "上一级（Alt+Up）", 2),
            ]
            .into_iter()
            .map(|(id, label, action)| {
                let hover_target = match action {
                    0 => back_target.clone(),
                    1 => fwd_target.clone(),
                    _ => up_target.clone(),
                };
                let button = Button::new(id)
                    .ghost()
                    .icon(match action {
                        0 => IconName::ArrowLeft,
                        1 => IconName::ArrowRight,
                        _ => IconName::ArrowUp,
                    })
                    .tooltip(label)
                    .accessibility_label(label)
                    .w(px(28.))
                    .h(px(30.))
                    .px_0()
                    .disabled(match action {
                        0 => self.workspace.history.back.is_empty(),
                        1 => self.workspace.history.forward.is_empty(),
                        // Volume roots in indexed usage drill up to home.
                        _ => {
                            if is_home_path(&self.workspace.location) {
                                true
                            } else if self
                                .workspace
                                .location
                                .parent()
                                .filter(|p| !p.as_os_str().is_empty())
                                .is_some()
                            {
                                false
                            } else {
                                !(self.workspace.mode == ViewMode::Usage
                                    && self.workspace.engine_usage)
                            }
                        }
                    })
                    .on_click(cx.listener(move |this, _, _, cx| match action {
                        0 => this.workspace_history(false, cx),
                        1 => this.workspace_history(true, cx),
                        _ => this.workspace_up(cx),
                    }));
                match hover_target {
                    Some(target) => div()
                        .id(SharedString::from(format!("nav-hover-{id}")))
                        .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                            this.note_directory_hover(target.clone(), *hovering, cx)
                        }))
                        .child(button)
                        .into_any_element(),
                    None => button.into_any_element(),
                }
            }),
        )
    }

    /// Directory filter: collapsed it is a 24px search icon. Expanded, a
    /// 30px address-bar-like field is revealed by a 200ms width clip.
    /// Both the settled and animated clip branches must attach the field;
    /// a width-only overflow_hidden parent would otherwise lay the text
    /// slot out at 0 height and paint an empty capsule.
    fn render_directory_filter(&self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let expanded = self.workspace.filter_expanded;
        let target = if self.last_content_width < 900. {
            200.
        } else {
            256.
        };
        let field = h_flex()
            .w(px(target))
            .min_w(px(target))
            .h(px(30.))
            .flex_shrink_0()
            .items_center()
            .overflow_hidden()
            .rounded_sm()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.surface_raised)
            .px_1()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        Input::new(&self.workspace.filter_input)
                            .appearance(false)
                            .cleanable(true)
                            .focus_bordered(false)
                            .h(px(30.))
                            .suffix(
                                Button::new("browser-filter-recursive")
                                    .ghost()
                                    .child(
                                        Icon::default()
                                            .path("icons/folder-search.svg")
                                            .size_4(),
                                    )
                                    .w(px(28.))
                                    .h(px(22.))
                                    .px_0()
                                    .selected(self.workspace.filter_recursive)
                                    .tooltip("递归搜索子文件夹（深度≤10，上限10万项）")
                                    .accessibility_label("递归搜索子文件夹")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let next = !this.workspace.filter_recursive;
                                        this.set_filter_recursive(next, cx)
                                    })),
                            ),
                    ),
            );
        let epoch = self.workspace.filter_anim_epoch;
        let animated: AnyElement = if epoch == 0 {
            // First paint is settled; only user toggles animate.
            div()
                .w(px(if expanded { target } else { 0. }))
                .h(px(30.))
                .flex_shrink_0()
                .overflow_hidden()
                .child(field)
                .into_any_element()
        } else {
            div()
                .w(px(if expanded { target } else { 0. }))
                .h(px(30.))
                .flex_shrink_0()
                .overflow_hidden()
                .child(field)
                .with_animation(
                    gpui_kit::ElementId::named_usize(
                        "directory-filter-width",
                        epoch as usize,
                    ),
                    gpui_kit::Animation::new(std::time::Duration::from_millis(200))
                        .with_easing(crate::ui::motion::ease_out_cubic),
                    move |el, delta| {
                        let progress = if expanded { delta } else { 1.0 - delta };
                        el.w(px(target * progress)).h(px(30.))
                    },
                )
                .into_any_element()
        };
        h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .h(px(30.))
            .capture_action(cx.listener(|this, _: &gpui_kit::component::input::Escape, window, cx| {
                if this.workspace.mode == ViewMode::Directory && this.workspace.filter_expanded {
                    this.dismiss_directory_filter(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                Button::new("directory-filter-toggle")
                    .ghost()
                    .icon(Icon::default().path("icons/search.svg"))
                    .tooltip("过滤当前目录（Ctrl+F）")
                    .accessibility_label("过滤当前目录")
                    .w(px(24.))
                    .h(px(24.))
                    .px_0()
                    .flex_shrink_0()
                    .on_click(
                        cx.listener(|this, _, window, cx| {
                            if this.workspace.filter_expanded
                                && this.workspace.filter_input.read(cx).value().is_empty()
                            {
                                this.dismiss_directory_filter(window, cx);
                            } else {
                                this.focus_directory_filter(window, cx);
                            }
                        }),
                    ),
            )
            .child(animated)
            .into_any_element()
    }

    fn render_directory_toolbar(&self, _preview: bool, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        h_flex()
            .w_full()
            .h(px(44.))
            .pl(px(10.))
            .pr_2()
            .gap_2()
            .flex_shrink_0()
            .bg(tokens.bg)
            .border_b_1()
            .border_color(tokens.border)
            .child(self.navigation_buttons(cx))
            .child(self.render_address(cx))
            .child(self.render_directory_filter(cx))
            .child(
                Button::new("recent-locations")
                    .ghost()
                    .icon(Icon::default().path("icons/clock.svg"))
                    .tooltip("最近使用")
                    .accessibility_label("最近使用")
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .flex_shrink_0()
                    .selected(self.workspace.recent_menu.is_some())
                    .on_click(cx.listener(
                        |this, event: &ClickEvent, window, cx| {
                            this.open_recent_menu(event.position(), window, cx)
                        },
                    )),
            )
            .child(
                Button::new("browser-view-toggle")
                    .ghost()
                    .child(
                        Icon::default()
                            .path(if self.workspace.browser_view == BrowserViewMode::List {
                                "icons/layout-grid.svg"
                            } else {
                                "icons/layout-list.svg"
                            })
                            .size_4(),
                    )
                    .tooltip(if self.workspace.browser_view == BrowserViewMode::List {
                        "切换到平铺视图"
                    } else {
                        "切换到列表视图"
                    })
                    .accessibility_label("切换列表/平铺视图")
                    .w(px(28.))
                    .h(px(30.))
                    .px_0()
                    .selected(self.workspace.browser_view == BrowserViewMode::Icons)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_browser_view(
                            if this.workspace.browser_view == BrowserViewMode::List {
                                BrowserViewMode::Icons
                            } else {
                                BrowserViewMode::List
                            },
                            cx,
                        )
                    })),
            )
            .child(
                Button::new("speed-test-open")
                    .ghost()
                    .icon(Icon::default().path("icons/gauge.svg"))
                    .tooltip("应用内测速（当前目录枚举/过滤/排序）")
                    .accessibility_label("应用内测速")
                    .w(px(28.))
                    .h(px(30.))
                    .px_0()
                    .on_click(cx.listener(|this, _, _, cx| this.open_speed_test(cx))),
            )
            .child(
                Button::new("dual-pane-toggle")
                    .ghost()
                    .icon(Icon::default().path("icons/columns-2.svg"))
                    .tooltip("双栏浏览")
                    .accessibility_label("双栏浏览")
                    .w(px(28.))
                    .h(px(30.))
                    .px_0()
                    .selected(self.dual.is_some())
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_dual_pane(window, cx))),
            )
            .child(
                Button::new("organizer-open")
                    .ghost()
                    .icon(Icon::default().path("icons/funnel.svg"))
                    .tooltip("整理规则（按名称/扩展名/大小/年龄批量处理）")
                    .accessibility_label("整理规则")
                    .w(px(28.))
                    .h(px(30.))
                    .px_0()
                    .on_click(cx.listener(|this, _, window, cx| this.open_organizer(window, cx))),
            )
            .child(
                Button::new("shelf-toggle")
                    .ghost()
                    .icon(Icon::default().path("icons/shelving-unit.svg"))
                    .tooltip(format!("暂存架（{} 项）", self.shelf.len()))
                    .accessibility_label("暂存架")
                    .w(px(28.))
                    .h(px(30.))
                    .px_0()
                    .selected(self.shelf_open)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.shelf_open = !this.shelf_open;
                        cx.notify();
                    })),
            )
                        .into_any_element()
    }

    // Sidebar anatomy is fixed for every group and item. No label-sized centring.
    fn sidebar_active_group(&self, cx: &App) -> Option<&'static str> {
        let current = key(&self.workspace.location);
        if let Some((group, path)) = &self.workspace.sidebar_source {
            if path == &current {
                return Some(*group);
            }
        }
        let session = self.session.read(cx);
        if session
            .local_cloud_locations
            .iter()
            .any(|loc| key(&loc.path) == current)
        {
            return Some("cloud");
        }
        if session
            .wsl_distro_roots
            .iter()
            .any(|p| key(Path::new(p)) == current)
            || session
                .available_roots
                .iter()
                .any(|p| is_wsl_root(p) && key(Path::new(p)) == current)
        {
            return Some("linux");
        }
        if self
            .workspace
            .locations
            .iter()
            .any(|(_, _, p)| key(p) == current)
            || session
                .prefs
                .browser_favorites
                .iter()
                .any(|p| key(Path::new(p)) == current)
        {
            return Some("favorites");
        }
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
        if home.as_ref().is_some_and(|p| key(p) == current)
            || session
                .available_roots
                .iter()
                .filter(|p| !is_wsl_root(p))
                .any(|p| key(Path::new(p)) == current)
            || self.workspace.tree_children.values().any(|children| {
                children
                    .iter()
                    .any(|(_, path)| key(path) == current)
            })
        {
            return Some("tree");
        }
        if session
            .prefs
            .browser_recent
            .iter()
            .any(|p| key(Path::new(&p.path)) == current)
        {
            Some("recent")
        } else {
            None
        }
    }
    pub(crate) fn sidebar_header(
        &self,
        group: &'static str,
        title: &'static str,
        empty: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = Self::tokens(cx);
        let collapsed = self.workspace.collapsed_groups.contains(group);
        let favorite = self
            .session
            .read(cx)
            .prefs
            .browser_favorites
            .iter()
            .any(|p| key(Path::new(p)) == key(&self.workspace.location));
        // 16px outer padding + 8px header inset + a permanent 24px action slot.
        let header_content = (self.actual_sidebar_width - 16. - 8. - 24.).max(64.);
        h_flex()
            .w_full()
            .h(px(26.))
            .px_1()
            .child(
                Button::new(SharedString::from(format!("sidebar-group-{group}")))
                    .ghost()
                    .rounded_sm()
                    .h_full()
                    .px_0()
                    .flex_1()
                    .min_w_0()
                    .accessibility_label(format!(
                        "{}{}分组",
                        if collapsed { "展开" } else { "折叠" },
                        title
                    ))
                    .child(
                        h_flex()
                            .w(px(header_content))
                            .items_center()
                            .child(
                                h_flex().w(px(16.)).flex_shrink_0().justify_center().child(
                                    Icon::new(if collapsed {
                                        IconName::ChevronRight
                                    } else {
                                        IconName::ChevronDown
                                    })
                                    .size_3(),
                                ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .pl_1()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_xs()
                                    .text_color(t.text_primary)
                                    .text_ellipsis()
                                    .child(title),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.workspace.collapsed_groups.remove(group) {
                            this.workspace.collapsed_groups.insert(group);
                        }
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .w(px(24.))
                    .h_full()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .when(group == "favorites", |v| {
                        v.child(
                            Button::new("favorite-current-directory")
                                .ghost()
                                .w(px(24.))
                                .h(px(24.))
                                .px_0()
                                .icon(Icon::default().path(if favorite {
                                    "icons/bookmark-minus.svg"
                                } else {
                                    "icons/plus.svg"
                                }))
                                .tooltip(if favorite {
                                    "从收藏夹移除此目录"
                                } else {
                                    "收藏当前目录"
                                })
                                .accessibility_label(if favorite {
                                    "从收藏夹移除此目录"
                                } else {
                                    "收藏当前目录"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_favorite(this.workspace.location.clone(), cx)
                                })),
                        )
                    })
                    .when(group == "tree", |v| {
                        v.child(
                            Button::new("refresh-directory-tree")
                                .ghost()
                                .w(px(24.))
                                .h(px(24.))
                                .px_0()
                                .icon(IconName::RefreshCw)
                                .tooltip("刷新文件夹树")
                                .accessibility_label("刷新文件夹树")
                                .on_click(cx.listener(|this, _, _, cx| this.refresh_tree(cx))),
                        )
                    })
                    .when(group == "recent" && !empty, |v| {
                        v.child(
                            Button::new("clear-recent-directories")
                                .ghost()
                                .w(px(24.))
                                .h(px(24.))
                                .px_0()
                                .icon(IconName::Close)
                                .tooltip("清空最近目录记录")
                                .accessibility_label("清空最近目录记录")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.session.update(cx, |s, cx| {
                                        s.prefs.browser_recent.clear();
                                        crate::session::persist_prefs(s.prefs.clone(), cx);
                                    });
                                    cx.notify();
                                })),
                        )
                    })
                    .when(group == "remote", |v| {
                        v.child(
                            Button::new("sidebar-remote-add")
                                .ghost()
                                .w(px(24.))
                                .h(px(24.))
                                .px_0()
                                .icon(Icon::default().path("icons/plus.svg"))
                                .tooltip("添加网络位置")
                                .accessibility_label("添加网络位置")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_remote_dialog(None, window, cx);
                                })),
                        )
                    })
                    .when(group == "tags", |v| {
                        v.child(
                            Button::new("sidebar-tag-manage")
                                .ghost()
                                .w(px(24.))
                                .h(px(24.))
                                .px_0()
                                .icon(Icon::default().path("icons/ellipsis.svg"))
                                .tooltip("管理标签")
                                .accessibility_label("管理标签")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.tag_manager_open = true;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .into_any_element()
    }
    /// One shared context menu for every sidebar row. Actions carry the path
    /// themselves, so rows no longer need an `on_mouse_down(Right)` listener
    /// (which made GPUI leave a stale pressed highlight after the menu closed).
    fn sidebar_context_menu(
        &self,
        path: &Path,
        favorite_label: Option<&'static str>,
        expandable: bool,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let focus = self.focus.clone();
        let path = SharedString::from(display_path(path));
        move |menu, _, _| {
            let mut menu = menu.menu(
                "在新标签页中打开",
                Box::new(SidebarOpenNewTab { path: path.clone() }),
            );
            if let Some(label) = favorite_label {
                menu = menu.menu(label, Box::new(SidebarToggleFavorite { path: path.clone() }));
            }
            menu = menu.menu(
                "在文件资源管理器中显示",
                Box::new(SidebarReveal { path: path.clone() }),
            );
            menu = menu.menu("复制路径", Box::new(SidebarCopyPath { path: path.clone() }));
            if expandable {
                menu = menu.menu(
                    "展开 / 折叠文件夹",
                    Box::new(SidebarToggleExpand { path: path.clone() }),
                );
            }
            menu.action_context(focus.clone())
        }
    }

    fn sidebar_item(
        &self,
        group: &'static str,
        index: usize,
        label: String,
        icon: String,
        path: PathBuf,
        favorite_label: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let on = self.sidebar_active_group(cx) == Some(group)
            && key(&path) == key(&self.workspace.location);
        let full = display_path(&path);
        let t = Self::tokens(cx);
        // Shared sidebar-row language (mirrors the search filter rows):
        // 32px, rounded, blue-family hover, accent bar + tinted icon on select.
        let row_width = (self.actual_sidebar_width - 24.).max(88.);
        let menu = self.sidebar_context_menu(&path, favorite_label, false);
        Button::new(SharedString::from(format!("sidebar-{group}-{index}")))
            .ghost()
            .w_full()
            .h(px(28.))
            .px_0()
            .rounded_md()
            .selected(on)
            .accessibility_label(label.clone())
            .tooltip(full)
            .child(
                h_flex()
                    .w(px(row_width))
                    .h_full()
                    .items_center()
                    .px_1()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .when(on, |v| v.bg(t.row_selected))
                    .when(!on, |v| {
                        v.hover(|s| s.bg(t.row_selected.opacity(0.55)))
                    })
                    .child(
                        div()
                            .w(px(3.))
                            .h(px(12.))
                            .rounded_sm()
                            .flex_shrink_0()
                            .when(on, |v| v.bg(t.accent))
                            .when(!on, |v| v.bg(hsla(0., 0., 0., 0.))),
                    )
                    .child(
                        h_flex()
                            .w(px(20.))
                            .flex_shrink_0()
                            .justify_center()
                            .child(
                                Icon::default()
                                    .path(format!("icons/{icon}.svg"))
                                    .size_4()
                                    .text_color(if on {
                                        t.accent
                                    } else {
                                        t.text_secondary
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_sm()
                            .child(label),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.workspace.sidebar_source = Some((group, key(&path)));
                this.workspace_navigate(path.clone(), ViewMode::Directory, None, true, cx);
            }))
            .context_menu(menu)
            .into_any_element()
    }
    fn render_location_group(
        &self,
        group: &'static str,
        title: &'static str,
        items: Vec<(String, String, PathBuf, Option<&'static str>)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = Self::tokens(cx);
        let collapsed = self.workspace.collapsed_groups.contains(group);
        let empty = items.is_empty();
        v_flex()
            .w_full()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(t.border_soft)
            .child(self.sidebar_header(group, title, empty, cx))
            .when(!collapsed, |v| {
                v.child(
                    v_flex()
                        .w_full()
                        .px_1()
                        .gap_1()
                        .children(
                            items
                                .into_iter()
                                .enumerate()
                                .map(|(i, (label, icon, path, favorite_label))| {
                                    self.sidebar_item(
                                        group,
                                        i,
                                        label,
                                        icon,
                                        path,
                                        favorite_label,
                                        cx,
                                    )
                                }),
                        ),
                )
            })
            .when(!collapsed && empty, |v| {
                v.child(
                    div()
                        .pl(px(32.))
                        .pr_3()
                        .py_2()
                        .text_xs()
                        .text_color(t.text_tertiary)
                        .child(if group == "favorites" {
                            "点 + 收藏当前目录"
                        } else if group == "recent" {
                            "访问目录后在此显示"
                        } else {
                            "暂无可用位置"
                        }),
                )
            })
            .into_any_element()
    }
    /// One row of the Explorer-style folder tree. The chevron loads children
    /// lazily; the row itself navigates. Right-click uses the shared menu.
    fn sidebar_tree_item(
        &self,
        depth: usize,
        label: String,
        icon: String,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = Self::tokens(cx);
        let k = key(&path);
        let expanded = self.workspace.tree_expanded.contains_key(&k);
        let on = self.sidebar_active_group(cx) == Some("tree")
            && key(&path) == key(&self.workspace.location);
        let full = display_path(&path);
        let chevron_path = path.clone();
        let favorite_label = if self
            .session
            .read(cx)
            .prefs
            .browser_favorites
            .iter()
            .any(|p| key(Path::new(p)) == k)
        {
            Some("从收藏夹移除")
        } else {
            Some("加入收藏夹")
        };
        let indent = 4. + depth.min(6) as f32 * 12.;
        let row_width = (self.actual_sidebar_width - 24.).max(88.);
        let menu = self.sidebar_context_menu(&path, favorite_label, true);
        div()
            .id(SharedString::from(format!("sidebar-tree-{k}")))
            .w(px(row_width))
            .h(px(28.))
            .flex_shrink_0()
            .rounded_md()
            .cursor_pointer()
            .when(on, |v| v.bg(t.row_selected))
            .when(!on, |v| {
                v.hover(|s| s.bg(t.row_selected.opacity(0.55)))
            })
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(full.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.workspace.sidebar_source = Some(("tree", key(&path)));
                this.workspace_navigate(path.clone(), ViewMode::Directory, None, true, cx);
            }))
            .context_menu(menu)
            .child(
                h_flex()
                    .w_full()
                    .h_full()
                    .items_center()
                    .child(div().w(px(indent)).flex_shrink_0())
                    .child(
                        Button::new(SharedString::from(format!("sidebar-tree-chevron-{k}")))
                            .ghost()
                            .w(px(16.))
                            .h(px(24.))
                            .px_0()
                            .flex_shrink_0()
                            .icon(Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            }).size_3())
                            .accessibility_label(if expanded { "折叠文件夹" } else { "展开文件夹" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_tree_node(chevron_path.clone(), cx);
                            })),
                    )
                    .child(
                        h_flex()
                            .w(px(18.))
                            .flex_shrink_0()
                            .justify_center()
                            .child(
                                Icon::default()
                                    .path(format!("icons/{icon}.svg"))
                                    .size_4()
                                    .text_color(if on {
                                        t.accent
                                    } else {
                                        t.text_secondary
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .pl_1()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_sm()
                            .child(label),
                    )
                    .child(div().w(px(8.)).flex_shrink_0()),
            )
            .into_any_element()
    }

    fn sidebar_tree_children(
        &self,
        parent: &Path,
        depth: usize,
        rows: &mut Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) {
        if depth >= 8 || !self.workspace.tree_expanded.contains_key(&key(parent)) {
            return;
        }
        let Some(children) = self.workspace.tree_children.get(&key(parent)).cloned() else {
            return;
        };
        if children.is_empty() {
            rows.push(
                div()
                    .pl(px(20. + depth.min(6) as f32 * 12.))
                    .py_0p5()
                    .text_xs()
                    .text_color(Self::tokens(cx).text_tertiary)
                    .child("（空文件夹）")
                    .into_any_element(),
            );
            return;
        }
        for (label, path) in children {
            rows.push(self.sidebar_tree_item(
                depth + 1,
                label,
                "folder".into(),
                path.clone(),
                cx,
            ));
            self.sidebar_tree_children(&path, depth + 1, rows, cx);
        }
    }

    fn render_tree_group(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = Self::tokens(cx);
        let collapsed = self.workspace.collapsed_groups.contains("tree");
        let home = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("C:\\"));
        let roots = { self.session.read(cx).available_roots.clone() };
        let mut items = vec![("主目录".to_string(), "house".to_string(), home)];
        for drive in roots {
            // WSL 发行版独立成 Linux 分组，不在“此电脑”下重复出现。
            if is_wsl_root(&drive) {
                continue;
            }
            // 侧栏显示短标签，导航仍用完整根路径。
            let label = friendly_root_label(&drive);
            items.push((label, "hard-drive".to_string(), PathBuf::from(drive)));
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        for (label, icon, path) in items {
            rows.push(self.sidebar_tree_item(0, label, icon, path.clone(), cx));
            self.sidebar_tree_children(&path, 0, &mut rows, cx);
        }
        v_flex()
            .w_full()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(t.border_soft)
            .child(self.sidebar_header("tree", "此电脑", false, cx))
            .when(!collapsed, |v| v.child(v_flex().w_full().px_1().gap_1().children(rows)))
            .into_any_element()
    }

    fn render_locations(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Self::tokens(cx);
        let fav_paths = { self.session.read(cx).prefs.browser_favorites.clone() };
        let path_items = |paths: &Vec<String>, icon: &str, label: Option<&'static str>| {
            paths
                .iter()
                .take(8)
                .map(|p| {
                    let path = PathBuf::from(p);
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| display_path(&path));
                    (name, icon.to_string(), path, label)
                })
                .collect::<Vec<_>>()
        };
        // Windows known folders are fixed favorites, not a separate "位置" group.
        let mut favorites: Vec<(String, String, PathBuf, Option<&'static str>)> = self
            .workspace
            .locations
            .iter()
            .map(|(name, icon, path)| {
                ((*name).to_string(), (*icon).to_string(), path.clone(), None)
            })
            .collect();
        for item in path_items(&fav_paths, "folder", Some("从收藏夹移除")) {
            if favorites.iter().any(|(_, _, p, _)| key(p) == key(&item.2)) {
                continue;
            }
            favorites.push(item);
        }
        // 云盘同步根（OneDrive / WPS / 其它 Cloud Files 客户端）与 Linux 发行版。
        // 数据在启动后台任务里发现后写入 session，首帧不被注册表/进程探测阻塞。
        let (cloud_items, wsl_items) = {
            let session = self.session.read(cx);
            let cloud_items = session
                .local_cloud_locations
                .iter()
                .map(|loc| {
                    (
                        loc.label.clone(),
                        loc.icon().to_string(),
                        loc.path.clone(),
                        None,
                    )
                })
                .collect::<Vec<_>>();
            let mut wsl_roots = session.wsl_distro_roots.clone();
            for root in &session.available_roots {
                if is_wsl_root(root)
                    && !wsl_roots
                        .iter()
                        .any(|existing| key(Path::new(existing)) == key(Path::new(root)))
                {
                    wsl_roots.push(root.clone());
                }
            }
            let wsl_items = wsl_roots
                .into_iter()
                .filter(|root| !root.trim().is_empty())
                .map(|root| {
                    (
                        crate::local_locations::wsl_root_display_name(&root),
                        "terminal".to_string(),
                        PathBuf::from(root),
                        None,
                    )
                })
                .collect::<Vec<_>>();
            (cloud_items, wsl_items)
        };
        // 标签段挂在收藏夹/此电脑下面：文件页与搜索页同一套侧栏标签入口。
        let tag_section = self.render_tag_sidebar_section(cx);
        v_flex()
            .w(px(self.actual_sidebar_width))
            .h_full()
            .min_h_0()
            .flex_shrink_0()
            .bg(t.surface)
            .child(
                v_flex()
                    .id("browser-location-groups")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px_2()
                    .child(self.render_location_group("favorites", "收藏夹", favorites, cx))
                    .when(!cloud_items.is_empty(), |v| {
                        v.child(self.render_location_group("cloud", "云盘", cloud_items, cx))
                    })
                    .child(self.render_tree_group(cx))
                    .when(!wsl_items.is_empty(), |v| {
                        v.child(self.render_location_group("linux", "Linux", wsl_items, cx))
                    })
                    .child(self.render_remote_sidebar_section(cx))
                    // 虚拟文件夹（含内置「最近访问」）暂不在侧栏展示，保留底层实现供后续重做。
                    .child(tag_section),
            )
    }

    fn render_usage_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        h_flex()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .h(px(40.))
            .flex_shrink_0()
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(tokens.border)
            .bg(tokens.bg)
            .child(self.navigation_buttons(cx))
            .child(
                Button::new("usage-home")
                    .with_size(gpui_kit::component::Size::XSmall)
                    .ghost()
                    .icon(Icon::default().path("icons/house.svg"))
                    .w(px(28.)).h(px(24.)).px_0().flex_shrink_0()
                    .selected(is_home_path(&self.workspace.location))
                    .accessibility_label("全部磁盘")
                    .tooltip("全部磁盘全览：各盘索引逻辑合计，点击磁盘进入")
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
                Button::new("usage-index-source")
                    .with_size(gpui_kit::component::Size::XSmall)
                    .ghost()
                    .icon(Icon::default().path("icons/database.svg"))
                    .w(px(28.)).h(px(24.)).px_0().flex_shrink_0()
                    .accessibility_label("索引逻辑")
                    .tooltip(if self.workspace.engine_usage {
                        "索引逻辑大小，非实际占用；不会更新或重启引擎"
                    } else {
                        "当前为本地实测；选择索引逻辑，不更新或重启引擎"
                    })
                    .selected(self.workspace.engine_usage)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_engine_usage_source(cx);
                    })),
            )
            // Async work never inserts/replaces a navigation slot. Paging is
            // permanently reserved; the single cancel control lives on the right.
            .child(
                Button::new("usage-index-next")
                    .with_size(gpui_kit::component::Size::XSmall)
                    .ghost()
                    .icon(Icon::default().path("icons/list-plus.svg"))
                    .w(px(28.)).h(px(24.)).px_0().flex_shrink_0()
                    .accessibility_label("下一页")
                    .tooltip("读取下一页索引子项；无后续页或读取中时不可用")
                    .disabled(!self.workspace.engine_usage || self.workspace.engine_busy
                        || self.workspace.engine_next.is_none())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.workspace.engine_usage && !this.workspace.engine_busy
                            && this.workspace.engine_next.is_some() {
                            this.load_engine_usage(true, cx);
                        }
                    })),
            )
            .child(
                div()
                    .mx_1()
                    .h(px(16.))
                    .border_r_1()
                    .border_color(tokens.border),
            )
            .child(
                h_flex().id("usage-depth-controls").flex_shrink_0().gap(px(2.))
                .child(
                    Button::new("usage-depth-down")
                        .flex_shrink_0()
                        .ghost()
                        .icon(IconName::Minus)
                        .w(px(22.))
                        .h(px(24.))
                        .px_0()
                        .accessibility_label("减少显示层数")
                        .tooltip("减少显示层数；最少 1 层")
                        .disabled(self.workspace.usage_depth <= 1)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if !this.workspace.scanning && !this.usage_scene_interactive(){return;}
                            this.adjust_usage_depth(-1,cx);
                        })),
                )
                .child(
                    div()
                        .id("usage-depth-value")
                        .text_xs()
                        .w(px(16.)).flex_shrink_0().text_center().whitespace_nowrap()
                        .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new("显示层数（1–6）").build(window, cx))
                        .child(self.workspace.usage_depth.to_string()),
                )
                .child(
                    Button::new("usage-depth-up")
                        .flex_shrink_0()
                        .ghost()
                        .icon(IconName::Plus)
                        .w(px(22.))
                        .h(px(24.))
                        .px_0()
                        .accessibility_label("增加显示层数")
                        .disabled(self.workspace.usage_depth >= 6)
                        .tooltip("显示更深一级；按需读取索引元数据，不重新扫描")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if !this.workspace.scanning && !this.usage_scene_interactive(){return;}
                            this.adjust_usage_depth(1,cx);
                        })),
                )
            )
            .child(
                Button::new("usage-reset-compact")
                    .with_size(gpui_kit::component::Size::XSmall)
                    .px_2()
                    .text_size(px(12.))
                    .ghost()
                    .h(px(24.))
                    .w(px(64.)).flex_shrink_0()
                    .label(format!("{:.0}%", self.workspace.usage_camera.scale * 100.))
                    .tooltip(
                        "滚轮以指针缩放；边界再滚进入/返回；Shift 横移，Ctrl 平移，0 复位，不重扫",
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.workspace.scanning && !this.usage_scene_interactive(){return;}
                        this.workspace.usage_camera.reset();
                        this.workspace.usage_transition = None;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(120.))
                    .overflow_hidden()
                    .child(self.render_address(cx)),
            )
            .child(
                Button::new("scan-current-directory")
                    .icon(Icon::default().path("icons/scan.svg"))
                    .primary()
                    .flex_shrink_0()
                    .h(px(28.))
                    .w(px(104.))
                    .label("本地实测")
                    .disabled(self.workspace.scanning || self.workspace.op_busy
                        || is_home_path(&self.workspace.location))
                    .tooltip(if is_home_path(&self.workspace.location) {
                        "全览为虚拟范围，不可实测；双击进入磁盘后再测"
                    } else {
                        "本地实测当前目录"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.start_workspace_scan(this.scan_node().is_some(), cx)
                    })),
            )
            .child(
                Button::new("cancel-workspace-scan")
                    .ghost()
                    .icon(IconName::Close)
                    .w(px(28.)).h(px(28.)).px_0().flex_shrink_0()
                    .accessibility_label("取消当前占用任务")
                    .disabled(!(self.workspace.scanning || self.workspace.engine_busy
                        || self.workspace.usage_pending_from.is_some() || self.workspace.usage_depth_pending))
                    .tooltip("取消当前目录读取或实测；保留已发布画面，不影响引擎监听")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.workspace.engine_usage {
                            this.cancel_engine_usage(cx);
                        } else if this.workspace.scanning {
                            this.workspace.scan_cancel.store(true, Ordering::Release);
                            this.workspace.scan_status = "正在取消；已测部分将保留".into();
                            cx.notify();
                        }
                    })),
            )
    }

    pub(super) fn render_workspace_usage(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        let (root,selected)=crate::usage_view::presented_scope(
            self.workspace.usage_scene.as_ref().map(|scene|(scene.key.root,self.workspace.usage_scene_selected)),
            self.scan_node(),
            self.workspace.usage_focus.as_ref().and_then(|p|self.workspace.scan_lookup.get(&key(Path::new(p)))).copied(),
        );
        let map = self.render_cached_usage_map(cx);
        v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_hidden()
            .child(
                h_flex()
                    .h(px(22.))
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .px_2()
                    .gap_2()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .bg(tokens.surface)
                    .children(
                        crate::disktree::classify::Category::LEGEND
                            .into_iter().chain(std::iter::once(crate::disktree::classify::Category::Other))
                            .map(|class| {
                                h_flex()
                                    .gap_1()
                                    .child(
                                        div()
                                            .w(px(8.))
                                            .h(px(8.))
                                            .rounded_sm()
                                            .bg(tokens.usage_accent(class)),
                                    )
                                    .child(FindxTokens::usage_class_label(class))
                            }),
                    )
                    .child(div().flex_1())
                    .child("滚轮缩放 / 层级"),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .overflow_hidden()
                    .items_stretch()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_hidden()
                            .bg(tokens.surface)
                            .child(map),
                    )
                    .child(self.render_usage_details(selected, root, cx)),
            )
    }

    pub(super) fn usage_empty(
        &self,
        label: &str,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let retry = label == crate::indexed_usage::GENERATION_RESTART_MESSAGE;
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .p_6()
            .child(
                div()
                    .h(px(20.))
                    .flex_shrink_0()
                    .text_sm()
                    .text_color(tokens.text_secondary)
                    .child(label.to_string()),
            )
            .child(
                div().h(px(32.)).flex_shrink_0().when(retry, |slot| {
                    slot.child(
                        Button::new("usage-generation-retry")
                            .w(px(72.))
                            .h(px(32.))
                            .flex_shrink_0()
                            .label("重试")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.load_engine_usage(false, cx);
                            })),
                    )
                }),
            )
    }

    fn render_usage_details(
        &self,
        selected: Option<usize>,
        root: Option<usize>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = Self::tokens(cx);
        const INSPECTOR: f32 = 280.;
        let inspector_scope=self.usage_inspector_key();
        let mut panel = v_flex()
            .id("usage-detail-panel")
            .overflow_hidden()
            .w(px(INSPECTOR))
            .min_w(px(INSPECTOR))
            .max_w(px(INSPECTOR))
            .h_full()
            .min_h_0()
            .flex_shrink_0()
            // Readout panel stays opaque even on glass: selected rows,
            // scrollbar and cards inside are solid fills; a translucent base
            // would leave them floating harshly over the backdrop.
            .bg(Hsla { a: 1.0, ..tokens.surface });
        let watcher_detail=self.session.read(cx).engine_footer.last.as_ref().and_then(|s|s.watch_error.clone());
        let source_label=if self.workspace.inspector.pending.is_some(){"读取详情…"}else{crate::usage_presentation::source_label(self.workspace.engine_usage,watcher_detail.as_deref())};
        let mut head = v_flex()
            .flex_shrink_0()
            .px_3()
            .py_2()
            .gap_1()
            .child(h_flex().w_full().h(px(26.)).min_h(px(26.)).justify_between().gap_1()
                .child(div().flex_1().min_w_0().text_xs().text_ellipsis().whitespace_nowrap().text_color(tokens.text_secondary).child(source_label))
                .child(Popover::new("usage-facts-popover").anchor(Anchor::RightCenter).w(px(348.))
                    .open(self.workspace.usage_facts_open)
                    .on_open_change({let owner=cx.weak_entity();move|open,_,cx|{let _=owner.update(cx,|this,cx|{this.workspace.usage_facts_open=*open;cx.notify();});}})
                    .trigger(Button::new("usage-quality-summary").ghost().w(px(100.)).h(px(24.)).px_1()
                        .label(if self.usage_render_scan().is_some_and(|s|s.unknown>0||s.partial||s.errors>0)||watcher_detail.is_some(){"详情  待核对"}else{"详细信息"})
                        .accessibility_label("详细信息")
                        // The framework's mouse-down wrapper alone exposes no UIA
                        // Invoke. Keep one normal button activation path for pointer,
                        // keyboard and assistive technology; suppress double toggle.
                        .on_mouse_down(MouseButton::Left,|_,_,cx|cx.stop_propagation())
                        .on_click(cx.listener(|this,_,_,cx|{this.workspace.usage_facts_open=!this.workspace.usage_facts_open;cx.notify();}))
                        .text_color(if self.usage_render_scan().is_some_and(|s|s.unknown>0||s.partial||s.errors>0)||watcher_detail.is_some(){tokens.warning}else{tokens.text_secondary})
                        .tooltip("记录数、写入时间与范围质量；按 Esc 关闭"))
                    .content({let owner=cx.weak_entity();move|_,_,cx|{
                        let close_owner=owner.clone();
                        div().id("usage-facts-body").child(h_flex().w_full().justify_between().px_3().pt_2().child(div().text_xs().child("详细信息")).child(Button::new("usage-facts-close").ghost().icon(Icon::default().path("icons/x.svg")).accessibility_label("关闭详细信息").tooltip("关闭详细信息（Esc）").on_click(move|_,_,cx|{let _=close_owner.update(cx,|this,cx|{this.workspace.usage_facts_open=false;cx.notify();});}))).child(owner.upgrade().map(|owner|owner.read(cx).render_usage_facts(cx)).unwrap_or_else(||div().child("详情暂不可用").into_any_element())).into_any_element()
                    }})));
        if self.workspace.scanning {
            let preview = self.workspace.usage_preview.borrow();
            head = head
                .child(
                    div()
                        .text_lg()
                        .child(format!("扫描预览  {}", preview.scope_name)),
                )
                .child(div().text_xs().child("仅已测部分，总量未知"))
                .child(
                    div()
                        .text_xs()
                        .child("双击目录深入 / 向上返回；文件操作待扫描结束"),
                );
        }
        let mut mid = v_flex()
            .id("usage-detail-scroll")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .px_3()
            .gap_1()
            .overflow_y_scrollbar();
        let mut foot = v_flex()
            .flex_shrink_0()
            .px_3()
            .py_2()
            .gap_1()
            .h(px(126.)).min_h(px(126.)).max_h(px(126.))
            .border_t_1()
            .border_color(tokens.border);
        if self.workspace.scanning {
            use std::sync::atomic::Ordering;
            let progress = &self.workspace.progress;
            let preview = self.workspace.usage_preview.borrow();
            mid = mid
                .child(div().text_2xl().child(disk_usage::format_bytes(
                    progress.allocated.load(Ordering::Relaxed),
                )))
                .child(div().text_xs().child(format!(
                    "{} 条路径  {} 目录",
                    progress.entries.load(Ordering::Relaxed),
                    progress.directories.load(Ordering::Relaxed)
                )))
                .child(div().text_xs().child(if preview.coarsened {
                    "预览按资源预算合并；不影响实际扫描"
                } else {
                    "层级与面积仅表示目前已测部分"
                }));
            if let Some((name, bytes)) = preview.selection_detail() {
                mid = mid
                    .child(div().mt_3().text_sm().child(name))
                    .child(div().text_xs().child(format!(
                        "已测 {}，未完成",
                        disk_usage::format_bytes(bytes)
                    )));
            }
            foot = foot.child(
                div()
                    .text_xs()
                    .child("扫描中不提供清理操作；未知占用不是 0"),
            );
            return panel.child(head).child(mid).child(foot).into_any_element();
        }
        if let Some((scan,index,visible_root)) = self.inspector_data(selected,root) {
            let root=Some(visible_root);
            let node = &scan.nodes[index];
            let name = home_display_name(&node.path);
            let absolute_path=if is_home_path(&node.path) {
                HOME_LABEL.into()
            } else {
                display_path(&node.path)
            };
            let total = root.map(|i| scan.weight(&scan.nodes[i])).unwrap_or(0);
            let ratio = if total > 0 {
                scan.weight(node) as f64 / total as f64 * 100.
            } else {
                0.
            };
            head = head
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(name),
                )
                .child(div().id("usage-object-path").h(px(17.)).min_h(px(17.)).text_xs().text_color(tokens.text_secondary).text_ellipsis().whitespace_nowrap().overflow_hidden().child(absolute_path.clone()).tooltip(move|window,cx|gpui_kit::component::tooltip::Tooltip::new(absolute_path.clone()).build(window,cx)))
                .child(
                    div()
                        .text_2xl()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(disk_usage::format_bytes(scan.weight(node))),
                )
                .child(div().w_full().h(px(4.)).rounded_sm().bg(tokens.border_soft).child(div().h_full().w(relative((ratio/100.).clamp(0.,1.) as f32)).bg(tokens.accent)))
                .child(div().text_xs().text_color(tokens.text_secondary).child(
                    if Some(index)==root {"当前范围 100%".into()}
                    else if ratio<=100. {format!("占当前范围 {ratio:.1}%")}
                    else {"索引汇总暂不能核对比例".into()},
                ))
                .child(
                    h_flex()
                        .w_full()
                        .gap_1()
                        .mt_1()
                        .child(
                            Button::new("usage-scope-search")
                                .ghost()
                                .icon(IconName::Search)
                                .w(px(28.))
                                .h(px(26.))
                                .px_0()
                                .tooltip("在此范围搜索")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.inspector_action(inspector_scope,0,Some(window),cx);
                                })),
                        )
                        .child(
                            Button::new("usage-locate")
                                .ghost()
                                .icon(IconName::FolderOpen)
                                .w(px(28.))
                                .h(px(26.))
                                .px_0()
                                .tooltip("在文件中定位")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.inspector_action(inspector_scope,1,None,cx);
                                })),
                        )
                        .when(node.directory, |v| {
                            v.child(
                                Button::new("usage-enter")
                                    .ghost()
                                    .icon(IconName::ArrowRight)
                                    .w(px(28.))
                                    .h(px(26.))
                                    .px_0()
                                    .tooltip("进入此目录")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.inspector_action(inspector_scope,2,None,cx);
                                    })),
                            )
                        }),
                );
            if let Some(scene) = &self.workspace.usage_scene {
                if Some(index)==root && !scene.worth_a_look.is_empty() {
                    mid = mid
                        .child(
                            div()
                                .mt_2()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("值得一看"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(tokens.text_tertiary)
                                .child("规则候选，不是可释放量或删除建议"),
                        );
                    for (name, reason, bytes) in scene.worth_a_look.iter().take(5) {
                        mid = mid.child(
                            h_flex()
                                .w_full()
                                .text_xs()
                                .gap_1()
                                .child(div().flex_1().min_w_0().text_ellipsis().child(name.clone()))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(tokens.text_secondary)
                                        .child(reason.clone()),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .child(disk_usage::format_bytes(*bytes)),
                                ),
                        );
                    }
                }
            }
            let mut children=node.children.clone();
            children.sort_by(|a,b|scan.weight(&scan.nodes[*b]).cmp(&scan.weight(&scan.nodes[*a])).then_with(||scan.nodes[*a].path.cmp(&scan.nodes[*b].path)));
            let count = children.len();
            let inspector_issue=self.workspace.inspector.displayed.as_ref().and_then(|s|s.issue.clone());
            let inspector_partial=self.workspace.inspector.displayed.as_ref().is_some_and(|s|s.partial);
            if node.directory && count==0 {
                let status=inspector_issue.clone().unwrap_or_else(||if inspector_partial{"子项列表受限".into()}else if self.workspace.engine_usage{"索引未列出子项".into()}else{"没有已测子项".into()});
                mid=mid.child(div().id("usage-children-status").mt_2().h(px(20.)).min_h(px(20.)).text_xs().text_color(tokens.text_secondary).text_ellipsis().whitespace_nowrap().child(status.clone()).tooltip(move|window,cx|gpui_kit::component::tooltip::Tooltip::new(status.clone()).build(window,cx)));
            }
            if count > 0 {
                mid = mid.child(
                    div()
                        .mt_2()
                        .text_xs()
                        .text_color(tokens.text_secondary)
                        .child(format!(
                            "较大子项 {count} 项（{}）",
                            if inspector_partial {"已载入列表"}else if self.workspace.engine_usage {"逻辑大小"}else{"实际占用"}
                        )),
                );
                mid = mid.child(
                    v_flex()
                        .id("usage-details-children")
                        .gap_1()
                        .overflow_y_scrollbar()
                        .children(children.iter().copied().take(12).map(|child| {
                            let n = &scan.nodes[child];
                            let label = n
                                .path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned();
                            h_flex()
                                .id(SharedString::from(format!("usage-detail-{child}")))
                                .w_full()
                                .px_1()
                                .py_1()
                                .gap_2()
                                .cursor_pointer()
                                .rounded_sm()
                                .hover(|s| s.bg(tokens.hover))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(tokens.text_secondary)
                                        .child(disk_usage::format_bytes(scan.weight(n))),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.inspector_pick(inspector_scope,child,false,cx);
                                }))
                                .on_double_click(cx.listener(move |this, _, _, cx| {
                                    this.inspector_pick(inspector_scope,child,true,cx);
                                }))
                        }))
                        .when(count > 12, |view| {
                            view.child(
                                div()
                                    .text_xs()
                                    .text_color(tokens.text_tertiary)
                                    .child(if inspector_partial{"列已载入项中最大 12 项；双击目录深入"}else{"仅列最大 12 项；双击目录继续查看"}),
                            )
                        }),
                );
            }
            // At home the foot follows the selected volume tile; the virtual
            // root itself has no OS capacity.
            let volume_path= {
                let root_path=&scan.nodes[root.unwrap_or(0)].path;
                if is_home_path(root_path) {
                    selected.and_then(|i|scan.nodes.get(i)).filter(|n|n.parent==Some(root.unwrap_or(0))).map(|n|&n.path).unwrap_or(root_path)
                } else { root_path }
            };
            let cached=self.workspace.usage_volume.get(volume_path);
            let value=match cached{Some(Ok(v))=>Some(v),Some(Err(_))=>None,None=>scan.volume.as_ref()};
            foot=foot.child(div().h(px(18.)).min_h(px(18.)).text_xs().font_weight(FontWeight::SEMIBOLD).text_ellipsis().whitespace_nowrap().overflow_hidden().child(value.map(|v|format!("系统卷容量  {}",display_path(&v.root))).unwrap_or_else(||"系统卷容量".into())));
            let volume_ratio=value.map_or(0.,|v|v.used() as f64/v.total.max(1) as f64) as f32;
            foot=foot.child(div().w_full().h(px(5.)).rounded_sm().bg(tokens.border_soft).child(div().h_full().w(relative(volume_ratio.clamp(0.,1.))).bg(tokens.accent)));
            let mut values=h_flex().w_full().gap_2();
            for (label,number) in [("总量",value.map(|v|v.total)),("已用",value.map(|v|v.used())),("剩余",value.map(|v|v.free))] {
                values=values.child(v_flex().flex_1().min_w_0().child(div().text_xs().text_color(tokens.text_secondary).child(label)).child(div().text_xs().font_weight(FontWeight::SEMIBOLD).child(number.map(disk_usage::format_bytes).unwrap_or_else(||"—".into()))));
            }
            foot=foot.child(values);
            let explanation=if let Some(Err(_))=cached{"系统未返回容量；不是 0，也不由目录合计推算".to_string()}
            else if let Some(v)=value{if let Some(age)=self.workspace.usage_volume.age(volume_path){format!("{} 秒前采样  账户可用 {}",age.as_secs(),disk_usage::format_bytes(v.available))}else{"扫描时容量，独立刷新中".into()}}
            else if self.workspace.usage_volume.slow(volume_path){"系统响应较慢；保持界面可用".into()}
            else {"正在读取系统容量；与目录大小口径不同".into()};
            let explanation_detail=match cached{Some(Err(e))=>e.clone(),_=>"卷已用 = 总量 − 系统空闲；不等于目录逻辑合计，不能推算可清理量。索引时效见连接状态。".into()};
            foot=foot.child(div().id("usage-volume-explanation").h(px(30.)).overflow_hidden().text_xs().text_color(tokens.text_tertiary).child(explanation).tooltip(move|window,cx|gpui_kit::component::tooltip::Tooltip::new(explanation_detail.clone()).build(window,cx)));
            panel = panel.child(head).child(mid).child(foot);
        } else {
            panel = panel
                .child(div().px_3().py_2().text_sm().child("选中项详情"))
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.text_secondary)
                        .child("扫描后选择图块。未知占用不是 0，也不提供清理判断。"),
                );
        }
        panel.into_any_element()
    }

    fn render_usage_facts(&self,cx:&App)->AnyElement {
        let tokens=Self::tokens(cx);
        let mut body=v_flex().id("usage-facts-scroll").w_full().max_h(px(300.)).overflow_y_scrollbar().p_3().gap_2().text_xs();
        let (root,selected)=crate::usage_view::presented_scope(self.workspace.usage_scene.as_ref().map(|s|(s.key.root,self.workspace.usage_scene_selected)),self.scan_node(),self.workspace.usage_focus.as_ref().and_then(|p|self.workspace.scan_lookup.get(&key(Path::new(p)))).copied());
        let Some((scan,selected,_root))=self.inspector_data(selected,root) else{return body.child("尚无已发布的目录数据").into_any_element()};
        let Some(facts)=crate::usage_presentation::inspector_facts(&scan,Some(selected)) else{return body.child("请选择目录或文件").into_any_element()};
        let node=facts.selected;
        let section=|title:&str|div().font_weight(FontWeight::SEMIBOLD).text_color(tokens.text_primary).child(title.to_owned());
        let row=|label:&str,value:String|h_flex().w_full().gap_2().items_start()
            .child(div().w(px(76.)).flex_shrink_0().text_color(tokens.text_secondary).child(label.to_owned()))
            .child(div().flex_1().min_w_0().child(value));
        let list_status=self.workspace.inspector.displayed.as_ref().map(|s|s.issue.clone().unwrap_or_else(||if s.partial{"当前有界列表不完整".into()}else if node.directory{format!("{} 个直接子项",node.children.len())}else{"文件不含子项".into()})).unwrap_or_else(||"尚未读取".into());
        body=body.child(section("当前对象"))
            .child(row("路径",display_path(&node.path)))
            .child(row("文件记录",node.files.to_string()))
            .child(row("目录记录",node.directories.to_string()))
            .child(row("写入时间",if node.mtime>0{search_logic::format_time(node.mtime)}else{"未记录".into()}))
            .child(row("子项",list_status))
            .when(node.hardlink_duplicate,|b|b.child(div().text_color(tokens.warning).child("硬链接别名；空间计入另一路径")))
            .child(div().h(px(1.)).bg(tokens.border))
            .child(section(if scan.logical_generation.is_some(){"索引统计范围"}else{"扫描统计范围"}))
            .child(row("范围",display_path(facts.statistics_root)))
            .child(div().text_color(if scan.partial||scan.unknown>0||scan.errors>0{tokens.warning}else{tokens.text_secondary}).child(self.usage_warning_line(&scan)))
            .child(div().text_color(tokens.text_tertiary).child("待验证数属于上述统计范围，不是选中项计数"))
            .child(div().h(px(1.)).bg(tokens.border))
            .child(section("口径与连接"))
            .child(div().text_color(tokens.text_secondary).child(if self.workspace.engine_usage{"目录显示索引逻辑大小，不等于磁盘实占；系统卷容量独立采样"}else{"目录显示本地已测占用；系统卷容量独立采样"}));
        if let Some(error)=self.session.read(cx).engine_footer.last.as_ref().and_then(|s|s.watch_error.as_ref()){
            body=body.child(row("全局连接",error.clone())).child(div().text_color(tokens.text_tertiary).child("全局诊断可能涉及其他卷，不代表选中对象的独立时效"));
        }
        body.child(row("索引标识",format!("{:?}",scan.logical_generation)))
            .when(!self.workspace.scan_status.is_empty(),|b|b.child(row("读取状态",self.workspace.scan_status.clone())))
            .into_any_element()
    }

    fn usage_warning_line(&self, scan: &disk_usage::Scan) -> String {
        if scan.logical_generation.is_some() {
            let mut text=if scan.unknown>0{format!("{} 项元数据待验证",scan.unknown)}else{"索引数据已载入".into()};
            if scan.partial{text.push_str("；部分未确认");}
            return text;
        }
        let mut parts = Vec::new();
        if scan.is_legacy_entry_truncation() {
            parts.push("旧的条目或时间上限截断结果，请手动重新扫描".into());
        }
        if scan.memory_limit_reached {
            parts.push(format!(
                "达到内存预算 {}",
                disk_usage::format_bytes(scan.limits.memory_bytes as u64)
            ));
        }
        if scan.alloc_failed {
            parts.push("系统内存不足".into());
        }
        if scan.cancelled {
            parts.push("已取消".into());
        }
        if scan.errors > 0 {
            parts.push(format!("{} 无法读取", scan.errors));
        }
        if scan.skipped_links > 0 {
            parts.push(format!("{} 个边界未跟随", scan.skipped_links));
        }
        if scan.unknown > 0 {
            parts.push(format!("{} 项占用未知", scan.unknown));
        }
        if parts.is_empty() && scan.partial {
            parts.push("部分结果".into());
        }
        parts.join("；")
    }
}
