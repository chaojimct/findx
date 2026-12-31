//! 批量重命名（同目录多文件）与货架（shelf，暂存区）的完整实现。
//!
//! 从 `main_window.rs` 拆出（848 行）。两块都是「选中集 → 批量动作」的独立子系统：
//! 状态、计算、渲染、应用四步自成闭环，只通过 `MainWindow` 的选中集与命中表交互。
//!
//! 拆法沿用同目录既有范式：`use super::*` + `impl MainWindow`。

use super::*;

impl MainWindow {
    pub(crate) fn open_bulk_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.bulk_rename.is_some() {
            return;
        }
        let hits = self.selected_file_hits();
        let Some(first) = hits.first() else {
            self.transient_file_notice("请先选择要重命名的文件".into(), cx);
            return;
        };
        let parent = PathBuf::from(&first.path)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        let paths: Vec<PathBuf> = hits
            .iter()
            .filter(|h| !h.is_directory)
            .map(|h| PathBuf::from(&h.path))
            .filter(|p| p.parent() == Some(parent.as_path()))
            .collect();
        if paths.len() < 2 {
            self.transient_file_notice("批量重命名至少需要选择 2 个文件".into(), cx);
            return;
        }
        let existing: std::collections::HashSet<String> = std::fs::read_dir(&parent)
            .map(|it| {
                it.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let find = cx.new(|cx| InputState::new(window, cx).placeholder("查找"));
        let replace = cx.new(|cx| InputState::new(window, cx).placeholder("替换为"));
        let prefix = cx.new(|cx| InputState::new(window, cx).placeholder("前缀"));
        let suffix = cx.new(|cx| InputState::new(window, cx).placeholder("后缀"));
        let counter_start = cx.new(|cx| InputState::new(window, cx).placeholder("1"));
        self.bulk_rename = Some(BulkRenameDialog {
            find: find.clone(),
            replace: replace.clone(),
            prefix: prefix.clone(),
            suffix: suffix.clone(),
            counter_start: counter_start.clone(),
            counter: false,
            case: crate::batch_rename::CaseMode::Keep,
            paths,
            existing,
            entries: Vec::new(),
            message: None,
        });
        find.update(cx, |input, cx| input.focus(window, cx));
        for input in [find, replace, prefix, suffix, counter_start] {
            self._subscriptions.push(cx.subscribe(
                &input,
                |this, _, _: &InputEvent, cx| {
                    this.recompute_bulk_rename(cx);
                },
            ));
        }
        self.recompute_bulk_rename(cx);
    }

    fn recompute_bulk_rename(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.bulk_rename.as_mut() else {
            return;
        };
        let start = dialog
            .counter_start
            .read(cx)
            .value()
            .trim()
            .parse::<usize>()
            .unwrap_or(1);
        let opts = crate::batch_rename::RenameOptions {
            find: dialog.find.read(cx).value().to_string(),
            replace: dialog.replace.read(cx).value().to_string(),
            prefix: dialog.prefix.read(cx).value().to_string(),
            suffix: dialog.suffix.read(cx).value().to_string(),
            counter: dialog.counter,
            counter_start: start,
            counter_pad: 2,
            case: dialog.case,
        };
        dialog.entries = crate::batch_rename::plan(&dialog.paths, &opts, &dialog.existing);
        if dialog.entries.iter().any(|e| e.is_blocking()) {
            dialog.message = Some("存在冲突：修正高亮项后才能应用".into());
        } else {
            dialog.message = None;
        }
        cx.notify();
    }

    pub(crate) fn render_bulk_rename(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let Some(dialog) = self.bulk_rename.as_ref() else {
            return div().into_any_element();
        };
        let blocking = dialog.entries.iter().any(|e| e.is_blocking());
        let any_change = dialog.entries.iter().any(|e| e.changed());
        let count = dialog.entries.len();
        let field = |label: &'static str, input: &Entity<InputState>| {
            v_flex()
                .flex_1()
                .min_w(px(90.))
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(label),
                )
                .child(Input::new(input).w_full().h(px(28.)))
                .into_any_element()
        };
        let mut rows = v_flex().w_full().gap_0p5();
        for entry in dialog.entries.iter().take(120) {
            let from_name = entry
                .from
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let conflict = entry.conflict;
            rows = rows.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .text_xs()
                    .when(entry.is_blocking(), |v| v.bg(tokens.warning.opacity(0.12)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_ellipsis()
                            .text_color(tokens.text_secondary)
                            .child(from_name),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(tokens.text_tertiary)
                            .child("→"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_ellipsis()
                            .when(entry.is_blocking(), |v| v.text_color(tokens.warning))
                            .child(entry.new_name.clone()),
                    )
                    .when_some(conflict, |v, c| {
                        v.child(
                            div()
                                .flex_shrink_0()
                                .text_color(tokens.text_tertiary)
                                .child(c.label()),
                        )
                    }),
            );
        }
        let preview_note = if count > 120 {
            format!("仅显示前 120 项（共 {count} 项）")
        } else {
            format!("共 {count} 项")
        };
        let apply = cx.entity();
        div()
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x00000066))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                v_flex()
                    .w(px(560.))
                    .max_w_full()
                    .max_h_full()
                    .m_4()
                    .p_4()
                    .gap_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.surface_raised)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .child(format!("批量重命名 · {count} 项")),
                            )
                            .child("Esc 取消"),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(field("查找", &dialog.find))
                            .child(field("替换为", &dialog.replace)),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(field("前缀", &dialog.prefix))
                            .child(field("后缀", &dialog.suffix))
                            .when(dialog.counter, |v| v.child(field("起始编号", &dialog.counter_start))),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("bulk-counter")
                                    .ghost()
                                    .label("计数器")
                                    .selected(dialog.counter)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(d) = this.bulk_rename.as_mut() {
                                            d.counter = !d.counter;
                                        }
                                        this.recompute_bulk_rename(cx);
                                    })),
                            )
                            .child(
                                Button::new("bulk-case")
                                    .ghost()
                                    .label(format!("大小写：{}", dialog.case.label()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(d) = this.bulk_rename.as_mut() {
                                            d.case = d.case.next();
                                        }
                                        this.recompute_bulk_rename(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(if blocking {
                                        tokens.warning
                                    } else {
                                        tokens.text_tertiary
                                    })
                                    .child(
                                        dialog
                                            .message
                                            .clone()
                                            .unwrap_or_else(|| preview_note.clone()),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .id("bulk-rename-preview")
                            .w_full()
                            .max_h(px(260.))
                            .overflow_y_scrollbar()
                            .gap_0p5()
                            .border_1()
                            .border_color(tokens.border_soft)
                            .rounded_sm()
                            .p_2()
                            .child(rows),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("bulk-cancel")
                                    .label("取消")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.bulk_rename = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("bulk-apply")
                                    .primary()
                                    .label("应用重命名")
                                    .disabled(blocking || !any_change)
                                    .on_click(move |_, _, cx| {
                                        let _ = apply.update(cx, |this, cx| {
                                            this.apply_bulk_rename(cx);
                                        });
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn apply_bulk_rename(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.bulk_rename.take() else {
            return;
        };
        if dialog.entries.is_empty()
            || dialog.entries.iter().any(|e| e.is_blocking())
            || !dialog.entries.iter().any(|e| e.changed())
        {
            self.bulk_rename = Some(dialog);
            return;
        }
        let entries = dialog.entries;
        let tag = format!("{}", std::process::id());
        let plan = crate::batch_rename::two_phase(&entries, &tag);
        let undo: Vec<(PathBuf, PathBuf)> = entries
            .iter()
            .filter(|e| e.changed())
            .map(|e| (e.from.clone(), e.to.clone()))
            .collect();
        let count = undo.len();
        self.file_actions.busy = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    for step in &plan.stage {
                        std::fs::rename(&step.from, &step.to).map_err(|e| {
                            format!("{} → {}：{e}", step.from.display(), step.to.display())
                        })?;
                    }
                    for step in &plan.finish {
                        std::fs::rename(&step.from, &step.to).map_err(|e| {
                            format!("{} → {}：{e}", step.from.display(), step.to.display())
                        })?;
                    }
                    Ok::<(), String>(())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.file_actions.busy = false;
                match result {
                    Ok(()) => {
                        for (from, to) in undo {
                            this.record_rename_undo(from, to, cx);
                        }
                        this.transient_file_notice(format!("已重命名 {count} 项"), cx);
                        this.workspace.scan_stale = true;
                        this.workspace.cache.clear();
                        this.workspace_refresh(cx);
                    }
                    Err(e) => {
                        this.transient_file_notice(format!("批量重命名未完成：{e}"), cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn set_selected(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        if !self.file_rows_current(true) { return; }
        self.typeahead_suggest = None;
        self.record_single_selection(true, index);
        if self.selected != index {
            if index.is_some() {
                self.preview_file = None;
            }
            self.office_text_only = false;
            // 同一文件的不同命中行（常见于多卷重复文件）：预览模型还可以复用，
            // 不能清空——清空后 preview_active_selection 的“同文件早退”会让模型
            // 永远补不回来（预览退化/不自动定位的根因之一）。
            let prev_path = self
                .selected
                .and_then(|i| self.hits.get(i))
                .map(|h| h.path.clone());
            let next_path = index
                .and_then(|i| self.hits.get(i))
                .map(|h| h.path.clone());
            let same_file = prev_path.is_some() && prev_path == next_path;
            self.selected = index;
            if !same_file {
                // 关键：先把上一个文件的预览模型/列表清干净，否则列表会串文件。
                self.clear_preview_models();
            }
            self.auto_first_pending = index.is_some();
            {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "[sel] idx={index:?} auto_first={}",
                    self.auto_first_pending
                );
            }
            self.preview_active_selection(cx);
        } else {
            self.selected = index;
        }
        cx.notify();
    }

    // Cancel pending work without destroying the complete published presentation.

    /// 图片/浮层是否接收专用预览快捷键（输入框聚焦时不抢键）。
    pub(crate) fn preview_shortcut_active(&self, window: &Window) -> bool {
        self.preview_zoom_focus.is_focused(window)
            && matches!(
                self.preview.kind,
                PreviewKind::Image | PreviewKind::Text | PreviewKind::Empty
            )
    }

    /// 图片/PDF 预览的键盘操作；返回 true 表示按键已消费。
    pub(crate) fn preview_shortcut_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.text_edit_active(window, cx) {
            return false;
        }
        let mods = &event.keystroke.modifiers;
        let Some(command) = crate::preview::preview_command(
            event.keystroke.key.as_str(),
            mods.control,
            mods.alt,
            mods.platform,
            mods.function,
        ) else {
            return false;
        };
        if matches!(command, crate::preview::PreviewCommand::Close)
            && event.keystroke.key != "escape"
            && self.quicklook
        {
            // Space 关闭整个浮层；条目回退只属于 Esc。
            self.close_quicklook(cx);
            return true;
        }
        self.apply_preview_command(command, event.is_held, cx)
    }

    /// 预览里有文字选区时把选区文本写进剪贴板，返回是否命中。
    ///
    /// docx / pptx / xlsx / md 预览用 `xdoc-gpui` 的 `SelectableStyledText` 渲染，
    /// 已注册窗口级 `TextSelection`；但 `ctrl-c` 在本窗口被 `FILE_SHORTCUT_CONTEXT`
    /// 绑到了 `ContextCopy`（应用内复制文件），会抢在为文本复制之前。
    /// 所以复制类动作先问一次「窗口里有没有文字选区」。
    pub(crate) fn copy_preview_selection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // PDF 预览的页内文字选区是自绘选区（PDF 光栅页上叠字格，见 `pdf_text`），
        // 不注册窗口级 TextSelection，所以先问它；没有再看窗口级选区（docx 等）。
        if self.copy_pdf_selection(cx) {
            cx.stop_propagation();
            return true;
        }
        let text = gpui_kit::base::TextSelection::selected_text(window, cx)
            .trim()
            .to_string();
        if text.is_empty() {
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.workspace.status = "已复制选中文字".into();
        cx.stop_propagation();
        cx.notify();
        true
    }

    /// 预览命令的共享实现：主窗口快捷键与 Space 浮层窗口都走这里。
    pub(crate) fn apply_preview_command(
        &mut self,
        command: crate::preview::PreviewCommand,
        is_held: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::preview::PreviewCommand as C;
        match command {
            C::CopyPath => {
                if let Some(meta) = self.preview.meta.as_ref() {
                    cx.write_to_clipboard(ClipboardItem::new_string(meta.path.clone()));
                    self.workspace.status = "已复制预览文件路径".into();
                    cx.notify();
                    return true;
                }
                false
            }
            C::Close => {
                if is_held {
                    return true;
                }
                // 逐层退出：先清压缩包条目（回到列表），再退全屏/关浮层。
                if self.quicklook_escape(cx) {
                    self.close_quicklook(cx);
                } else if !self.quicklook {
                    self.preview_force = Some(ForceState::Hide);
                }
                cx.notify();
                true
            }
            C::StepPrev => {
                // 条目 PDF 打开时，← 翻页优先于浮层的文件步进。
                if self.archive_entry_pdf_active() {
                    self.archive_entry_pdf_page(-1, cx);
                } else {
                    self.quicklook_step_media(-1, cx);
                }
                true
            }
            C::StepNext => {
                if self.archive_entry_pdf_active() {
                    self.archive_entry_pdf_page(1, cx);
                } else {
                    self.quicklook_step_media(1, cx);
                }
                true
            }
            C::ZoomIn => {
                if self.preview.pdf.is_some() {
                    self.pdf_action("plus", cx);
                } else {
                    self.preview_zoom = (self.preview_zoom * 1.25).clamp(0.1, 8.0);
                    cx.notify();
                }
                true
            }
            C::ZoomOut => {
                if self.preview.pdf.is_some() {
                    self.pdf_action("minus", cx);
                } else {
                    self.preview_zoom = (self.preview_zoom / 1.25).clamp(0.1, 8.0);
                    cx.notify();
                }
                true
            }
            C::Fit => {
                if self.preview.pdf.is_some() {
                    self.pdf_action("fit", cx);
                } else {
                    self.preview_reset_zoom(cx);
                }
                true
            }
            C::Fullscreen => {
                if self.quicklook {
                    self.quicklook_fullscreen = !self.quicklook_fullscreen;
                    cx.notify();
                    true
                } else {
                    false
                }
            }
            C::PageUp => {
                // 条目 PDF：PageUp 翻上一页；其他预览保持滚动语义。
                if self.archive_entry_pdf_active() {
                    self.archive_entry_pdf_page(-1, cx);
                } else {
                    self.preview_scroll_page(-1, cx);
                }
                true
            }
            C::PageDown => {
                if self.archive_entry_pdf_active() {
                    self.archive_entry_pdf_page(1, cx);
                } else {
                    self.preview_scroll_page(1, cx);
                }
                true
            }
        }
    }



    /// 把目录标签拖出后在新窗口打开：复用整套主窗口，不另建只读浏览器。
    pub(crate) fn open_tab_in_new_window(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let bounds = Bounds::centered(None, size(px(1100.), px(720.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(560.), px(400.))),
            ..gpui_kit::component::TitleBar::window_options()
        };
        let opened = gpui_kit::open_window(options, cx, move |window, cx| {
            window.set_window_title("FindX");
            let session = session.clone();
            let view = cx.new(|cx| MainWindow::new(session, window, cx));
            view.update(cx, |main, cx| {
                main.workspace_navigate(path.clone(), ViewMode::Directory, None, false, cx);
            });
            view
        });
        if opened.is_err() {
            self.transient_file_notice("无法打开新窗口".into(), cx);
        }
        cx.notify();
    }

    /// 选中项加入暂存架（跨目录收集，最后一起复制/移动/删除）。
    pub(crate) fn shelf_add_selected(&mut self, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = self
            .selected_file_hits()
            .into_iter()
            .map(|hit| PathBuf::from(&hit.path))
            .collect();
        if paths.is_empty() {
            self.transient_file_notice("请先选择要暂存的文件".into(), cx);
            return;
        }
        let count = paths.len();
        let added = self.shelf.add(paths);
        self.shelf_open = true;
        self.transient_file_notice(
            if added == 0 {
                "所选项目已在暂存架中".into()
            } else {
                format!("已加入暂存架：{added} 项（共 {count} 项，{} 项目前在架）", self.shelf.len())
            },
            cx,
        );
        cx.notify();
    }

    /// 把暂存架里的项目复制/移动到当前目录；移动成功后从架上移除。
    fn shelf_transfer(&mut self, cut: bool, cx: &mut Context<Self>) {
        if self.shelf.is_empty() || self.file_actions.busy {
            return;
        }
        let target = self.workspace.location.clone();
        let mut sources = Vec::new();
        for path in self.shelf.items() {
            if let Ok(stamp) = crate::file_identity::capture(path) {
                sources.push(crate::file_transfer::Source {
                    path: path.clone(),
                    stamp,
                });
            }
        }
        if sources.is_empty() {
            self.transient_file_notice("暂存架里的项目都已不存在".into(), cx);
            self.shelf.prune_missing();
            cx.notify();
            return;
        }
        let clipboard = crate::file_transfer::Clipboard { sources, cut };
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.file_actions.cancel = cancel.clone();
        self.file_actions.busy = true;
        let verb = if cut { "移动" } else { "复制" };
        cx.spawn(async move |this, cx| {
            let out = cx
                .background_spawn(async move {
                    crate::file_transfer::transfer(&clipboard, &target, &cancel)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.file_actions.busy = false;
                if cut {
                    for path in &out.completed {
                        this.shelf.remove(path);
                    }
                }
                let failed = out.failed.len();
                this.transient_file_notice(
                    format!(
                        "暂存架{verb}完成：{} 项{}{}",
                        out.completed.len(),
                        if failed > 0 {
                            format!("，失败 {failed} 项")
                        } else {
                            String::new()
                        },
                        if out.cancelled { "（已取消）" } else { "" }
                    ),
                    cx,
                );
                this.workspace_refresh(cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// 暂存架项目删除到回收站。
    fn shelf_delete(&mut self, cx: &mut Context<Self>) {
        if self.shelf.is_empty() || self.file_actions.busy {
            return;
        }
        let hits: Vec<SearchHitDto> = self
            .shelf
            .items()
            .iter()
            .map(|path| SearchHitDto {
                name: path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned()),
                path: path.to_string_lossy().into_owned(),
                ..Default::default()
            })
            .collect();
        self.shelf.clear();
        self.delete_hits_to_recycle_bin(hits, cx);
        cx.notify();
    }

    pub(crate) fn render_shelf(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.shelf.prune_missing();
        let tokens = Self::tokens(cx);
        let busy = self.file_actions.busy;
        let items = self.shelf.items().to_vec();
        let owner = cx.entity();
        let mut list = v_flex().w_full().gap_1();
        for path in items.iter().take(200) {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            let parent = path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let remove_owner = owner.clone();
            let remove_path = path.clone();
            list = list.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .px_1()
                    .py(px(2.))
                    .rounded_sm()
                    .hover(|s| s.bg(tokens.hover))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_xs()
                            .child(name),
                    )
                    .child(
                        div()
                            .w(px(220.))
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(parent),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "shelf-remove-{}",
                            remove_path.display()
                        )))
                        .ghost()
                        .icon(IconName::Close)
                        .w(px(18.))
                        .h(px(18.))
                        .px_0()
                        .tooltip("从暂存架移除")
                        .on_click(move |_, _, cx| {
                            remove_owner.update(cx, |this, cx| {
                                this.shelf.remove(&remove_path);
                                cx.notify();
                            })
                        }),
                    ),
            );
        }
        if items.is_empty() {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child("暂存架是空的：在任意目录选中文件，右键「添加到暂存架」。"),
            );
        }
        v_flex()
            .w_full()
            .h_full()
            .gap_2()
            .p_2()
            .bg(tokens.surface_raised)
            .border_1()
            .border_color(tokens.border)
            .rounded_md()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_1()
                    .child(
                        Icon::default()
                            .path("icons/shelving-unit.svg")
                            .size_4()
                            .text_color(tokens.text_secondary),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .child(format!("暂存架 · {} 项", items.len())),
                    )
                    .child(
                        Button::new("shelf-copy")
                            .ghost()
                            .label("复制到此目录")
                            .h(px(24.))
                            .text_xs()
                            .disabled(busy || items.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.shelf_transfer(false, cx))),
                    )
                    .child(
                        Button::new("shelf-move")
                            .ghost()
                            .label("移动到此目录")
                            .h(px(24.))
                            .text_xs()
                            .disabled(busy || items.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.shelf_transfer(true, cx))),
                    )
                    .child(
                        Button::new("shelf-delete")
                            .ghost()
                            .icon(Icon::default().path("icons/trash.svg"))
                            .h(px(24.))
                            .w(px(24.))
                            .px_0()
                            .tooltip("删除暂存项到回收站")
                            .disabled(busy || items.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.shelf_delete(cx))),
                    )
                    .child(
                        Button::new("shelf-clear")
                            .ghost()
                            .label("清空")
                            .h(px(24.))
                            .text_xs()
                            .disabled(items.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.shelf.clear();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("shelf-close")
                            .ghost()
                            .icon(IconName::Close)
                            .h(px(24.))
                            .w(px(24.))
                            .px_0()
                            .tooltip("关闭暂存架")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.shelf_open = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .child(list),
            )
            .into_any_element()
    }
}
