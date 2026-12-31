//! 预览的滚动/缩放、压缩包条目浏览、媒体（音频/视频）播放控制。
//!
//! 从 `main_window.rs` 拆出（1402 行）。这一组操作 `MainWindow` 的 preview/archive/media
//! 字段与播放任务句柄，是预览子系统的「交互层」（取数模型在 `main_window_preview.rs`）。
//!
//! 拆法沿用同目录既有范式：`use super::*` + `impl MainWindow`。

use super::*;

impl MainWindow {
    pub(crate) fn preview_scroll_page(&mut self, dir: isize, cx: &mut Context<Self>) {
        if self.preview.pdf.is_some() {
            if self.pdf_pages.count > 0 {
                // 连续页流：PageUp/PageDown 让虚拟列表翻一屏。
                let vh = f32::from(self.pdf_pages.list.viewport_bounds().size.height).max(120.0);
                self.pdf_pages.list.scroll_by(px(dir as f32 * vh * 0.9));
            } else {
                let b = self.preview_view_bounds.get();
                let viewport = f32::from(b.size.height).max(120.0);
                let offset = self.pdf_scroll.offset();
                let max = self.pdf_scroll.max_offset();
                let y = (f32::from(offset.y) - dir as f32 * viewport * 0.9)
                    .clamp(-f32::from(max.y), 0.0);
                self.pdf_scroll.set_offset(point(offset.x, px(y)));
            }
        } else if matches!(self.preview.kind, PreviewKind::Image) {
            let b = self.preview_view_bounds.get();
            let viewport = f32::from(b.size.height).max(120.0);
            self.preview_pan = point(
                self.preview_pan.x,
                px(f32::from(self.preview_pan.y) - dir as f32 * viewport * 0.5),
            );
        } else if matches!(self.preview.kind, PreviewKind::Text) {
            let b = self.preview_view_bounds.get();
            let viewport = f32::from(b.size.height).max(120.0);
            self.preview_text_list
                .scroll_by(px(dir as f32 * viewport * 0.9));
        }
        cx.notify();
    }

    /// 图片预览几何：视口尺寸，以及「适配 × 缩放」后的显示尺寸。
    pub(crate) fn preview_image_geometry(&self, iw: f32, ih: f32) -> (f32, f32, f32, f32) {
        // 优先用上一帧 canvas 实测视口（absolute inset_0 盖在 size_full 容器上，
        // 与图片显示尺寸解耦，不是死循环）。首帧尚未测到时再回退估算。
        // 适配策略：完整显示（contain）——按较短边比例缩放，正方形也能铺满可用区。
        let measured = self.preview_view_bounds.get();
        let mw = f32::from(measured.size.width);
        let mh = f32::from(measured.size.height);
        let bw = if mw > 8.0 {
            mw
        } else {
            (self.actual_preview_width - 24.0).max(160.0)
        };
        let bh = if mh > 8.0 {
            mh
        } else if self.quicklook {
            (self.quicklook_view.1 - 120.0).max(240.0)
        } else {
            (bw * 0.78).max(360.0)
        };
        let iw = iw.max(1.0);
        let ih = ih.max(1.0);
        let fit = (bw / iw).min(bh / ih);
        let scale = fit * self.preview_zoom;
        eprintln!(
            "[img] iw={iw:.0} ih={ih:.0} bw={bw:.0} bh={bh:.0} fit={fit:.3} zoom={:.2} dw={:.0} dh={:.0}",
            self.preview_zoom,
            iw * scale,
            ih * scale
        );
        (bw, bh, iw * scale, ih * scale)
    }

    /// PDF 当前页显示尺寸：(视口宽, 视口高, 页宽, 页高)。
    pub(crate) fn pdf_page_geometry(
        &self,
        state: &PreviewState,
        docked: bool,
    ) -> Option<(f32, f32, f32, f32)> {
        let pdf = state.pdf?;
        // 浮层里的条目 PDF 与面板共用 preview_zoom（Ctrl+滚轮 / +/- / 双击），
        // 但没有面板的 fit_width 选项：基准永远按浮层宽度适配。
        let base = if !docked || self.preview_options.fit_width {
            (self.actual_preview_width - 24.).max(120.)
        } else {
            pdf.width * self.preview_options.zoom
        };
        let width = (base * self.preview_zoom).clamp(40., 20000.);
        let height = width * pdf.height / pdf.width.max(1.);
        let b = self.preview_view_bounds.get();
        Some((
            f32::from(b.size.width).max(1.0),
            f32::from(b.size.height).max(1.0),
            width,
            height,
        ))
    }

    /// 滚轮缩放：以光标为锚点，光标下的图像内容在缩放前后保持不动。
    pub(crate) fn preview_zoom_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        // 压缩包条目 PDF 的光栅在条目自己的 PreviewState 里，面板的
        // preview.image 为空；它同样使用 preview_zoom，不能被这里挡住。
        let entry_pdf = self.archive_entry_pdf_active();
        if self.preview.image.is_none() && !entry_pdf {
            return;
        }
        let steps = match event.delta {
            ScrollDelta::Lines(p) => f32::from(p.y),
            ScrollDelta::Pixels(p) => f32::from(p.y) / 40.0,
        };
        if steps.abs() < 0.01 {
            return;
        }
        let old = self.preview_zoom;
        let new = (old * 1.15_f32.powf(steps)).clamp(0.1, 8.0);
        if (new - old).abs() < 1e-4 {
            return;
        }
        let b = self.preview_view_bounds.get();
        let bw = f32::from(b.size.width);
        let bh = f32::from(b.size.height);
        if bw > 1.0 && bh > 1.0 {
            // PDF 页可能比视口高：滚动偏移参与锚点换算，缩放前后光标下的
            // 内容点保持不动（图片的滚动偏移恒为 0）。
            let (scroll_x, scroll_y) = if self.preview.pdf.is_some() || entry_pdf {
                let o = self.pdf_scroll.offset();
                (f32::from(o.x), f32::from(o.y))
            } else {
                (0.0, 0.0)
            };
            let pan_x = f32::from(self.preview_pan.x);
            let pan_y = f32::from(self.preview_pan.y);
            self.preview_pan = point(
                px(crate::preview::zoom_anchor_pan(
                    pan_x,
                    f32::from(event.position.x),
                    f32::from(b.origin.x) + bw * 0.5,
                    scroll_x,
                    old,
                    new,
                )),
                px(crate::preview::zoom_anchor_pan(
                    pan_y,
                    f32::from(event.position.y),
                    f32::from(b.origin.y) + bh * 0.5,
                    scroll_y,
                    old,
                    new,
                )),
            );
        }
        self.preview_zoom = new;
        cx.notify();
    }

    /// Ctrl+0 / 双击回退：100% → 适配。
    pub(crate) fn preview_reset_zoom(&mut self, cx: &mut Context<Self>) {
        self.preview_zoom = 1.0;
        self.preview_pan = Default::default();
        self.preview_drag = None;
        cx.notify();
    }

    /// 双击在「适配」和「100%（原始像素）」之间切换。
    pub(crate) fn preview_toggle_zoom(&mut self, cx: &mut Context<Self>) {
        if self.preview_zoom > 1.02 {
            self.preview_reset_zoom(cx);
            return;
        }
        let entry_pdf = self
            .archive_entry
            .as_ref()
            .and_then(|entry| entry.preview.pdf);
        let (iw, ih) = if let Some(pdf) = self.preview.pdf.or(entry_pdf) {
            (pdf.width.max(1.0), pdf.height.max(1.0))
        } else {
            (
                self.preview.image_width.max(1) as f32,
                self.preview.image_height.max(1) as f32,
            )
        };
        let b = self.preview_view_bounds.get();
        let mut bw = f32::from(b.size.width);
        let mut bh = f32::from(b.size.height);
        if bw <= 1.0 || bh <= 1.0 {
            bw = (self.actual_preview_width - 24.0).max(120.0);
            bh = 420.0;
        }
        let fit = (bw / iw).min(bh / ih).max(1e-4);
        self.preview_zoom = (1.0 / fit).clamp(0.1, 8.0);
        self.preview_pan = Default::default();
        cx.notify();
    }

    /// 当前虚拟路径下展开后的可见行（深度, 条目）；最多 2000 行防爆。
    fn archive_visible_rows(
        &self,
        listing: &findx2_archive::ArchiveListing,
    ) -> Vec<(usize, crate::archive_tree::TreeEntry)> {
        fn walk(
            entries: &[findx2_archive::ArchiveEntry],
            dir: &str,
            depth: usize,
            expanded: &std::collections::BTreeSet<String>,
            out: &mut Vec<(usize, crate::archive_tree::TreeEntry)>,
        ) {
            if out.len() >= 2000 {
                return;
            }
            for child in crate::archive_tree::children(entries, dir) {
                let open = child.is_dir && expanded.contains(&child.path);
                let path = child.path.clone();
                out.push((depth, child));
                if open {
                    walk(entries, &path, depth + 1, expanded, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(
            &listing.entries,
            &self.archive_dir,
            0,
            &self.archive_expanded,
            &mut out,
        );
        out
    }

    /// 压缩包：元数据、面包屑、目录树（文件夹展开/收起，文件点开浮层预览）。
    pub(crate) fn archive_view(
        &mut self,
        state: &PreviewState,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(listing) = state.archive.clone() else {
            return div().p_3().child("压缩包内容不可用").into_any_element();
        };
        let mut col = v_flex()
            .w_full()
            .h_full()
            .min_h_0()
            .px_3()
            .py_2()
            .gap_2();
        col = col.child(
            div()
                .text_xs()
                .text_color(tokens.text_secondary)
                .child(format!(
                    "{} · {} 个条目{}",
                    listing.format,
                    listing.total_entries,
                    if listing.truncated {
                        " · 列表已截断"
                    } else {
                        ""
                    }
                )),
        );
        if let Some(pkg) = &listing.metadata.package {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_primary)
                    .child(format!("ID / 包名：{pkg}")),
            );
        }
        if let Some(ver) = &listing.metadata.version {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_primary)
                    .child(format!("版本：{ver}")),
            );
        }
        if let Some(name) = &listing.metadata.app_name {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_primary)
                    .child(format!("名称：{name}")),
            );
        }
        // 面包屑：压缩包名 / 目录 / 子目录，点击任意一级跳转。
        let root_label = state
            .meta
            .as_ref()
            .map(|m| m.name.clone())
            .unwrap_or_else(|| "压缩包".into());
        let root_active = self.archive_dir.is_empty();
        let mut crumbs_row = h_flex().w_full().min_w_0().items_center().gap_1();
        crumbs_row = crumbs_row.child(
            div()
                .id("archive-crumb-root")
                .px_1()
                .py_0p5()
                .rounded_sm()
                .text_xs()
                .when(root_active, |v| v.bg(tokens.border_soft))
                .cursor_pointer()
                .child(root_label)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.archive_dir.clear();
                    cx.notify();
                })),
        );
        let parts = crate::archive_tree::crumbs(&self.archive_dir);
        let mut acc = String::new();
        for (i, part) in parts.iter().enumerate() {
            acc = crate::archive_tree::join(&acc, part);
            let target = acc.clone();
            let active = i + 1 == parts.len();
            crumbs_row = crumbs_row
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child("/"),
                )
                .child(
                    div()
                        .id(("archive-crumb", i))
                        .px_1()
                        .py_0p5()
                        .rounded_sm()
                        .text_xs()
                        .when(active, |v| v.bg(tokens.border_soft))
                        .cursor_pointer()
                        .child(part.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.archive_dir = target.clone();
                            cx.notify();
                        })),
                );
        }
        col = col.child(crumbs_row);
        // 目录树：文件夹单击展开/收起，双击进入；文件单击打开 Space 浮层。
        let rows = self.archive_visible_rows(&listing);
        let mut tree = v_flex()
            .id("archive-tree")
            .w_full()
            .gap_0p5()
            .max_h(px(460.))
            .overflow_y_scrollbar();
        if rows.is_empty() {
            tree = tree.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child("此目录没有条目"),
            );
        }
        for (depth, entry) in rows.iter() {
            let is_dir = entry.is_dir;
            let expanded = is_dir && self.archive_expanded.contains(&entry.path);
            let path = entry.path.clone();
            let size = if is_dir {
                if entry.child_count > 0 {
                    format!("{} 项", entry.child_count)
                } else {
                    String::new()
                }
            } else {
                crate::search_logic::format_size(entry.size, false)
            };
            let mut row = h_flex()
                .id(SharedString::from(format!("archive-entry-{}", entry.path)))
                .h(px(22.))
                .pl(px(6.0 + *depth as f32 * 14.0))
                .pr_1()
                .items_center()
                .gap_1()
                .rounded_sm()
                .cursor_pointer()
                .child(
                    div()
                        .w(px(12.))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(if is_dir {
                            if expanded { "▾" } else { "▸" }
                        } else {
                            ""
                        }),
                )
                .child(
                    Icon::new(if is_dir {
                        IconName::Folder
                    } else {
                        IconName::File
                    })
                    .w(px(13.))
                    .h(px(13.))
                    .text_color(tokens.text_secondary),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_ellipsis()
                        .text_xs()
                        .child(if entry.encrypted {
                            format!("{}（加密）", entry.name)
                        } else {
                            entry.name.clone()
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(size),
                );
            if is_dir {
                row = row.on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    if event.click_count() >= 2 {
                        this.archive_dir = path.clone();
                    } else if !this.archive_expanded.remove(&path) {
                        this.archive_expanded.insert(path.clone());
                    }
                    cx.notify();
                }));
            } else {
                row = row.on_click(cx.listener(move |this, _, _, cx| {
                    this.open_archive_entry_overlay(path.clone(), cx);
                }));
            }
            tree = tree.child(row);
        }
        col = col.child(tree);
        if rows.len() >= 2000 {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child("仅显示前 2000 行；用面包屑进入子目录收窄范围"),
            );
        }
        col.child(
            div()
                .text_xs()
                .text_color(tokens.text_tertiary)
                .child("单击文件夹展开/收起，双击进入；单击文件在 Space 浮层中查看"),
        )
        .into_any_element()
    }

    /// 单击/回车归档条目：打开 Space 浮层并加载该条目（不再占用面板内区域）。
    fn open_archive_entry_overlay(&mut self, entry_path: String, cx: &mut Context<Self>) {
        let Some(entry) = self.preview.archive.as_ref().and_then(|l| {
            l.entries
                .iter()
                .find(|e| crate::archive_tree::normalize(&e.path) == entry_path)
                .cloned()
        }) else {
            return;
        };
        let Some(archive) = self.preview.archive_path.clone() else {
            return;
        };
        self.open_archive_entry_for(PathBuf::from(archive), entry, cx);
    }

    /// 打开任意压缩包内条目的 Space 浮层预览（压缩包预览树与目录页归档视图共用）。
    pub(super) fn open_archive_entry_for(
        &mut self,
        archive: PathBuf,
        entry: findx2_archive::ArchiveEntry,
        cx: &mut Context<Self>,
    ) {
        // 新条目：先删掉上一条目的临时文件（会复位 esc_to_list），再建独立加载状态。
        self.drop_archive_entry_preview();
        // 浮层已开（Space 看压缩包）→ Esc 回列表；侧栏/目录页点开 → Esc 直接关浮层。
        // 必须在 drop 之后赋值，否则会被 drop_archive_entry_preview 清成 false。
        self.archive_entry_esc_to_list = self.quicklook;
        self.quicklook = true;
        self.quicklook_fullscreen = false;
        self.archive_entry_gen = self.archive_entry_gen.wrapping_add(1);
        let generation = self.archive_entry_gen;
        let entry_path = entry.path.clone();
        let entry_name = entry.name.clone();
        self.archive_entry = Some(ArchiveEntryPreview::loading(
            entry_path.clone(),
            entry_name,
            generation,
        ));
        // 条目 PDF 复用面板的滚动/平移/缩放句柄：从旧文件继承的偏移或
        // 缩放会让新页一开始就滚出视口（看起来像空白卡），打开条目时归零。
        self.preview_pan = Default::default();
        self.preview_zoom = 1.0;
        self.pdf_scroll.set_offset(point(px(0.), px(0.)));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let archive = archive.to_string_lossy().into_owned();
            let entry_for_load = entry.clone();
            let content = cx
                .background_spawn(async move {
                    load_archive_entry_content(archive, entry_for_load).await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let accepts = this
                    .archive_entry
                    .as_ref()
                    .is_some_and(|current| current.accepts(generation, &entry_path));
                if !accepts {
                    discard_archive_entry_content(content);
                    return;
                }
                if let Some(current) = this.archive_entry.as_mut() {
                    current.apply(content);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 条目 PDF 是否处于可翻页状态（键位分流用）。
    pub(crate) fn archive_entry_pdf_active(&self) -> bool {
        self.archive_entry
            .as_ref()
            .is_some_and(|entry| entry.pdf_pages().is_some_and(|(_, count)| count > 0))
    }

    /// 压缩包条目 PDF 翻页：只重渲染条目自己的临时文件，不碰 preview_file。
    pub(crate) fn archive_entry_pdf_page(&mut self, delta: i64, cx: &mut Context<Self>) {
        let Some((page, count)) = self
            .archive_entry
            .as_ref()
            .and_then(|entry| entry.pdf_pages())
        else {
            return;
        };
        if count == 0 {
            return;
        }
        let target = crate::archive_entry::pdf_page_step(page, count, delta);
        if target == page {
            return;
        }
        let Some((generation, entry_path, temp_path, page_gen)) =
            self.archive_entry.as_mut().map(|entry| {
                let page_gen = entry.begin_page_request();
                (
                    entry.generation,
                    entry.entry_path.clone(),
                    entry.temp_path.clone(),
                    page_gen,
                )
            })
        else {
            return;
        };
        let Some(temp_path) = temp_path else {
            return;
        };
        // 乐观更新页码，让工具条和「第 X / N 页」立即响应；光栅稍后替换。
        if let Some(entry) = self.archive_entry.as_mut() {
            if let Some(pdf) = entry.preview.pdf.as_mut() {
                pdf.page = target;
            }
            entry.preview.image_note =
                Some(format!("PDF 第 {} / {count} 页", target + 1));
        }
        // 翻页后从页面原点开始，绝不让新页沿用上一页的滚动/平移。
        self.preview_pan = Default::default();
        self.pdf_scroll.set_offset(point(px(0.), px(0.)));
        cx.notify();
        let options = crate::preview_worker::PdfOptions {
            page: target,
            ..Default::default()
        };
        cx.spawn(async move |this, cx| {
            let path = temp_path.display().to_string();
            let name = std::path::Path::new(&entry_path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry_path.clone());
            let (size, mtime) = std::fs::metadata(&temp_path)
                .map(|meta| {
                    (
                        meta.len(),
                        meta.modified()
                            .ok()
                            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|t| t.as_secs())
                            .unwrap_or(0),
                    )
                })
                .unwrap_or((0, 0));
            let rendered = crate::preview::load_preview_with_options(
                0,
                &name,
                &path,
                size,
                mtime,
                false,
                options,
                false,
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .await;
            let _ = this.update(cx, |this, cx| {
                let accepts = this.archive_entry.as_ref().is_some_and(|entry| {
                    entry.accepts_page(page_gen, generation, &entry_path)
                });
                if !accepts {
                    return;
                }
                if let Some(entry) = this.archive_entry.as_mut() {
                    if rendered.pdf.is_some() {
                        entry.preview.pdf = rendered.pdf;
                        entry.preview.image = rendered.image;
                        entry.preview.image_note = rendered.image_note;
                        entry.preview.kind = rendered.kind;
                    } else {
                        entry.preview.kind = crate::preview::PreviewKind::Error;
                        entry.preview.message = rendered
                            .message
                            .or_else(|| Some("PDF 页面渲染失败".into()));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 浮层中的压缩包条目：标题 + 与右侧面板共用的内容渲染链。
    pub(crate) fn render_archive_entry_overlay(
        &mut self,
        width: f32,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(entry) = self.archive_entry.take() else {
            return div().into_any_element();
        };
        let title = entry.title.clone();
        let entry_path = entry.entry_path.clone();
        let kind = entry.kind;
        let pdf_pages = entry.pdf_pages();
        let body = self.render_preview_content(
            &entry.preview,
            entry.layout.as_ref(),
            width,
            false,
            cx,
        );
        self.archive_entry = Some(entry);
        let mut col = v_flex()
            .w_full()
            .h_full()
            .min_h_0()
            .px_4()
            .py_3()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::File)
                            .w(px(16.))
                            .h(px(16.))
                            .text_color(tokens.text_secondary),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(kind.label()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(if self.archive_entry_esc_to_list {
                                "Esc 返回列表 · Space 关闭"
                            } else {
                                "Esc 关闭 · Space 关闭"
                            }),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(entry_path),
            );
        if let Some((page, count)) = pdf_pages {
            col = col.child(self.render_archive_entry_pdf_bar(page, count, cx));
        }
        col.child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .child(body),
        )
        .into_any_element()
    }

    /// 压缩包条目 PDF 的页操作条：只操作条目自己的预览状态。
    fn render_archive_entry_pdf_bar(
        &self,
        page: u32,
        count: u32,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tokens = Self::tokens(cx);
        let at_first = page == 0;
        let at_last = page + 1 >= count;
        h_flex()
            .w_full()
            .flex_shrink_0()
            .items_center()
            .gap(px(2.))
            .px_1()
            .py_1()
            .rounded_sm()
            .bg(tokens.surface)
            .border_1()
            .border_color(tokens.border_soft)
            .child(
                Button::new("archive-entry-pdf-prev")
                    .ghost()
                    .icon(Icon::default().path("icons/chevron-left.svg"))
                    .tooltip("上一页（← / PageUp）")
                    .accessibility_label("上一页")
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .disabled(at_first)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.archive_entry_pdf_page(-1, cx);
                    })),
            )
            .child(
                div()
                    .id("archive-entry-pdf-counter")
                    .role(gpui_kit::accesskit::Role::Label)
                    .aria_label(format!("PDF 第 {} / {} 页", page + 1, count))
                    .px_1()
                    .text_xs()
                    .whitespace_nowrap()
                    .child(format!("第 {} / {} 页", page + 1, count)),
            )
            .child(
                Button::new("archive-entry-pdf-next")
                    .ghost()
                    .icon(Icon::default().path("icons/chevron-right.svg"))
                    .tooltip("下一页（→ / PageDown）")
                    .accessibility_label("下一页")
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .disabled(at_last)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.archive_entry_pdf_page(1, cx);
                    })),
            )
            .into_any_element()
    }

    pub(crate) fn start_media_playback(&mut self, path: String, cx: &mut Context<Self>) {
        #[cfg(windows)]
        {
            let ready = self.preview.kind == PreviewKind::Media
                && self.preview.meta.as_ref().is_some_and(|m| m.path == path)
                && self
                    .preview
                    .media
                    .as_ref()
                    .is_some_and(|info| info.can_play && !info.starting);
            if !ready {
                return;
            }
            if let Some(info) = self.preview.media.as_mut() {
                info.starting = true;
                info.note = None;
            }
            let generation = self.preview.generation;
            let cancel = self.preview_cancel.clone();
            let host_path = path.clone();
            self._media_play_task = Some(cx.spawn(async move |this, cx| {
                let started = cx
                    .background_spawn(async move {
                        crate::office_host::start_media(&host_path, cancel)
                    })
                    .await;
                this.update(cx, |this, cx| {
                    let current = this.preview.generation == generation
                        && this.preview.kind == PreviewKind::Media
                        && this.preview.meta.as_ref().is_some_and(|m| m.path == path);
                    match started {
                        Ok(client) if current => {
                            this.preview.native = Some(client);
                            this.preview.kind = PreviewKind::NativeOffice;
                            if let Some(info) = this.preview.media.as_mut() {
                                info.starting = false;
                            }
                        }
                        Ok(_stale) => {}
                        Err(err) => {
                            if current {
                                if let Some(info) = this.preview.media.as_mut() {
                                    info.starting = false;
                                    info.note = Some(err);
                                }
                            }
                        }
                    }
                    cx.notify();
                })
                .ok();
            }));
            cx.notify();
        }
        #[cfg(not(windows))]
        {
            let _ = (path, cx);
        }
    }

    pub(crate) fn stop_in_app_audio(&mut self) {
        self.video_fullscreen = false;
        #[cfg(windows)]
        {
            self.audio = None;
            self.video = None;
        }
    }

    pub(crate) fn set_video_fullscreen(&mut self, on: bool, cx: &mut Context<Self>) {
        self.video_fullscreen = on;
        if on {
            let path = self.preview.meta.as_ref().map(|meta| meta.path.clone());
            if let Some(path) = path {
                #[cfg(windows)]
                {
                    let playing = self
                        .video
                        .as_ref()
                        .is_some_and(|video| video.same_file(&path) && video.is_usable());
                    if !playing {
                        self.start_in_app_video(path, cx);
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = path;
                }
            }
        }
        cx.notify();
    }

    /// 把窗口切到当前显示器大小。只在期望状态变了的那一帧调一次。
    pub(crate) fn sync_video_screen(&mut self, window: &mut Window) {
        if self.video_fullscreen == self.video_os_fullscreen {
            return;
        }
        self.video_os_fullscreen = self.video_fullscreen;
        window.toggle_fullscreen();
    }

    #[cfg(windows)]
    pub(crate) fn toggle_in_app_audio(&mut self, path: String, cx: &mut Context<Self>) {
        if self
            .audio
            .as_ref()
            .is_some_and(|audio| audio.same_file(&path) && audio.is_usable())
        {
            if let Some(audio) = &self.audio {
                audio.toggle();
            }
            if let Some(info) = self.preview.media.as_mut() {
                info.note = None;
            }
            cx.notify();
            return;
        }
        self.start_in_app_audio(path, cx);
    }

    #[cfg(windows)]
    pub(crate) fn seek_in_app_audio(&mut self, path: String, ratio: f64, cx: &mut Context<Self>) {
        if self
            .audio
            .as_ref()
            .is_some_and(|audio| audio.same_file(&path) && audio.is_usable())
        {
            if let Some(audio) = &self.audio {
                audio.seek(ratio);
            }
            return;
        }
        self.start_in_app_audio(path, cx);
        if let Some(audio) = &self.audio {
            audio.seek(ratio);
        }
    }

    #[cfg(windows)]
    fn start_in_app_audio(&mut self, path: String, cx: &mut Context<Self>) {
        let ready = self.preview.kind == PreviewKind::Media
            && self.preview.meta.as_ref().is_some_and(|m| m.path == path)
            && self.preview.media.as_ref().is_some_and(|info| info.in_app);
        if !ready {
            return;
        }
        self.audio = Some(crate::audio_player::AudioHandle::start(path.clone()));
        if let Some(info) = self.preview.media.as_mut() {
            info.starting = true;
            info.playing = true;
            info.note = None;
            info.position_ms = 0;
        }
        let generation = self.preview.generation;
        self._media_play_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        let Some(audio) = this.audio.as_ref() else {
                            return false;
                        };
                        if !audio.same_file(&path) {
                            return false;
                        }
                        let current = this.preview.generation == generation
                            && this.preview.kind == PreviewKind::Media
                            && this.preview.meta.as_ref().is_some_and(|m| m.path == path);
                        if !current {
                            return false;
                        }
                        let st = audio.snapshot();
                        if let Some(info) = this.preview.media.as_mut() {
                            let starting = !st.ready && st.error.is_none();
                            let changed = info.playing != st.playing
                                || info.position_ms != st.position_ms
                                || info.duration_ms != st.duration_ms
                                || info.note != st.error
                                || info.starting != starting;
                            info.playing = st.playing;
                            info.position_ms = st.position_ms;
                            info.duration_ms = st.duration_ms;
                            info.note = st.error;
                            info.starting = starting;
                            if changed {
                                cx.notify();
                            }
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
        cx.notify();
    }

    #[cfg(windows)]
    pub(crate) fn toggle_in_app_video(&mut self, path: String, cx: &mut Context<Self>) {
        if self
            .video
            .as_ref()
            .is_some_and(|video| video.same_file(&path) && video.is_usable())
        {
            if let Some(video) = &self.video {
                video.toggle();
            }
            if let Some(info) = self.preview.media.as_mut() {
                info.note = None;
            }
            cx.notify();
            return;
        }
        self.start_in_app_video(path, cx);
    }

    #[cfg(windows)]
    pub(crate) fn seek_in_app_video(&mut self, path: String, ratio: f64, cx: &mut Context<Self>) {
        if self
            .video
            .as_ref()
            .is_some_and(|video| video.same_file(&path) && video.is_usable())
        {
            if let Some(video) = &self.video {
                video.seek(ratio);
            }
            return;
        }
        self.start_in_app_video(path, cx);
        if let Some(video) = &self.video {
            video.seek(ratio);
        }
    }

    #[cfg(windows)]
    fn start_in_app_video(&mut self, path: String, cx: &mut Context<Self>) {
        let ready = self.preview.kind == PreviewKind::Media
            && self.preview.meta.as_ref().is_some_and(|m| m.path == path)
            && self.preview.media.as_ref().is_some_and(|info| info.video);
        if !ready {
            return;
        }
        self.audio = None;
        self.video = Some(crate::video_host::VideoHandle::start(path.clone()));
        if let Some(info) = self.preview.media.as_mut() {
            info.starting = true;
            info.playing = true;
            info.note = None;
            info.position_ms = 0;
        }
        let generation = self.preview.generation;
        self._media_play_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        let toggle_fullscreen = this
                            .video
                            .as_ref()
                            .is_some_and(|video| video.take_fullscreen_request());
                        if toggle_fullscreen {
                            let on = !this.video_fullscreen;
                            this.set_video_fullscreen(on, cx);
                        }
                        let Some(video) = this.video.as_ref() else {
                            return false;
                        };
                        if !video.same_file(&path) {
                            return false;
                        }
                        let current = this.preview.generation == generation
                            && this.preview.kind == PreviewKind::Media
                            && this.preview.meta.as_ref().is_some_and(|m| m.path == path);
                        if !current {
                            return false;
                        }
                        let st = video.snapshot();
                        if let Some(info) = this.preview.media.as_mut() {
                            let starting = !st.ready && st.error.is_none();
                            let changed = info.playing != st.playing
                                || info.position_ms != st.position_ms
                                || info.duration_ms != st.duration_ms
                                || info.note != st.error
                                || info.starting != starting;
                            info.playing = st.playing;
                            info.position_ms = st.position_ms;
                            info.duration_ms = st.duration_ms;
                            info.note = st.error.clone();
                            info.starting = starting;
                            if changed {
                                cx.notify();
                            }
                        }
                        st.error.is_none()
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
        cx.notify();
    }

    pub(crate) fn request_preview(&mut self, cx: &mut Context<Self>, reset_view: bool) {
        // Same media file already on screen: don't cancel the host or rebuild
        // the card. Any other request_preview used to spawn a new player.
        let visible = self.quicklook
            || (self.settings_page.is_none()
                && self.workspace.mode != ViewMode::Usage
                && match self.preview_force {
                    Some(ForceState::Hide) => false,
                    Some(ForceState::Show) => true,
                    None => self.session.read(cx).prefs.preview_open,
                });
        let next_path = self
            .quicklook_path
            .clone()
            .or_else(|| self.active_workspace_hit().map(|h| h.path.clone()))
            .or_else(|| self.preview_file.clone());
        // 同一媒体文件已经在卡片上时会直接返回。先关掉命中上下文，
        // 否则 Space 打开时设上的 snippet 视图会盖住卡片，停在「正在加载命中上下文…」。
        if next_path.as_deref().is_some_and(preview::is_media_path) {
            self.preview_snippet_view = false;
        }
        if visible
            && next_path.as_ref().is_some_and(|path| {
                matches!(self.preview.kind, PreviewKind::Media | PreviewKind::NativeOffice)
                    && self.preview.meta.as_ref().is_some_and(|m| &m.path == path)
            })
        {
            return;
        }
        self.preview_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        self.preview_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel = self.preview_cancel.clone();
        let options = self.pdf_options;
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let generation = self.preview_gen;
        // 浮层也需要预览数据：加载条件不能只看右侧栏是否展开。
        let visible = self.quicklook
            || (self.settings_page.is_none()
            && self.workspace.mode != ViewMode::Usage
            && match self.preview_force {
                Some(ForceState::Hide) => false,
                Some(ForceState::Show) => true,
                None => self.session.read(cx).prefs.preview_open,
            });
        if !visible {
            self._preview_task = None;
            self._media_play_task = None;
            self.stop_in_app_audio();
            self.preview = PreviewState::empty();
            self.preview_snippet.clear();
            self.snippet_list.clear();
            self.snippet_list_open = false;
            self.snippet_list_loading = false;
            self.preview_snippet_view = false;
            self.full_text.clear();
            self.full_spans.clear();
            self.full_total = 0;
            self.full_truncated = false;
            self.content_empty = false;
            return;
        }
        let local_file = self.preview_file.is_some() || self.workspace.mode != ViewMode::Search;
        let path_hit = |path: &String| SearchHitDto {
            entry_idx: 0,
            name: std::path::Path::new(path)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone()),
            path: path.clone(),
            size: 0,

            mtime: 0,
            is_directory: false,
            name_highlight: Vec::new(),
            snippet: String::new(), pinyin_hit: false, snippet_window: 0, snippet_total: 0,
            ..Default::default()
        };
        let target = self
            .quicklook_path
            .as_ref()
            .map(path_hit)
            .or_else(|| self.active_workspace_hit())
            .or_else(|| self.preview_file.as_ref().map(path_hit));
        let Some(hit) = target else {
            self.pdf_count = 0;
            self.pdf_options = Default::default();
            self.office_text_only = false;
            self.preview = PreviewState::empty();
            self.preview_snippet.clear();
            self.snippet_list.clear();
            self.snippet_list_open = false;
            self.snippet_list_loading = false;
            self.preview_snippet_view = false;
            self.full_text.clear();
            self.full_spans.clear();
            self.full_total = 0;
            self.full_truncated = false;
            self.content_empty = false;
            self._preview_task = None;
            self._media_play_task = None;
            self.stop_in_app_audio();
            return;
        };
        // 新目标：模型代自增（旧目标的异步解析结果一律作废）。
        let remote_preview = crate::remote::is_remote_path(&hit.path);
        let remote_connections = self.session.read(cx).prefs.remote_connections.clone();
        self.model_gen = self.model_gen.wrapping_add(1);
        // 换文件时 PDF 页码归零，避免新文件继承上一个文件的当前页。
        let same_preview_file = self
            .preview
            .meta
            .as_ref()
            .is_some_and(|m| m.path == hit.path);
        if !same_preview_file {
            self.pdf_options.page = 0;
            self.pdf_hit_pages = None;
            self.pdf_jump_pending = None;
            self.pdf_scroll_to = None;
            // 连续页流：缩放回适宽、横滚归零；页槽在对齐新文档时整体重建。
            self.pdf_pages.zoom = 1.0;
            self.pdf_pages.scroll_to = None;
            self.pdf_hscroll.set_offset(point(px(0.), px(0.)));
            self.system_preview = false;
            // 换文件：缩放/平移回到「适配」，避免新图沿用上一张的视口。
            self.preview_zoom = 1.0;
            self.preview_pan = Default::default();
            self.preview_drag = None;
            // 换压缩包：虚拟路径与展开态从头开始。
            self.archive_dir.clear();
            self.archive_expanded.clear();
            self.drop_archive_entry_preview();
            // 换文件立刻停掉上一个媒体宿主，不等封面读完。
            self._media_play_task = None;
            self.stop_in_app_audio();
            #[cfg(windows)]
            {
                self.preview.native = None;
            }
            if matches!(self.preview.kind, PreviewKind::Media | PreviewKind::NativeOffice) {
                self.preview = PreviewState::loading(
                    generation,
                    preview::meta_from_hit(
                        &hit.name,
                        &hit.path,
                        hit.size,
                        hit.mtime,
                        hit.is_directory,
                    ),
                );
            }
        }
        self.preview_snippet = hit.snippet.clone();
        self.snippet_window = hit.snippet_window;
        self.snippet_total = hit.snippet_total;
        // 全文检索：选中非目录文件即激活命中上下文 tab（不等全文/摘要异步返回）。
        // 非全文查询：沿用旧口径（有摘要才激活）。
        let content_query = self.is_content_query(cx);
        // 新目标：编号列表清空（旧文档的窗与新目标无关）。
        self.snippet_list.clear();
        // AnyTXT 式：全文检索时默认展开编号列表（内容在上、列表在下）。
        self.snippet_list_open = content_query || hit.snippet_total > 1;
        self.snippet_list_loading = false;
        // 换文件/重新选中才清全文命中；同一文件的换页重绘不清。
        // 清掉后重新发请求会被后续 request_preview 推进的 model_gen 作废，
        // PDF 点行后命中列表整块为空正是这个原因。
        if !same_preview_file || reset_view {
            self.full_text.clear();
            self.full_spans.clear();
            self.full_total = 0;
            self.full_truncated = false;
            self.content_empty = false;
        }
        // 任何新目标都先清空 docx 状态：非 docx 文件不会走 fetch_docx_blocks，
        // 不清就会渲染上一个 docx 的内容（预览卡住）。
        self.content_loading = false;
        self.deck_error = None;
        self.docx_doc = None;
        self.docx_hits.clear();
        self.docx_focus = None;
        self.docx_list.reset(0);
        let ext_l = std::path::Path::new(&hit.path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        // 默认永远走内容视图（自渲染）；系统版式只在用户点按钮时启动，
        // PDF 永不提供系统版式（栅格页 + 命中框已覆盖）。
        let content_supported = crate::preview_panel::content_supported(&hit.path);
        let system_preview =
            self.system_preview && crate::preview_panel::system_supported(&hit.path);
        if reset_view {
            // 支持的格式默认进内容视图（标题搜索/文件浏览也一样）；
            // 系统版式必须手动进入。
            self.preview_snippet_view =
                !hit.is_directory && content_supported && !system_preview && !remote_preview;
            self.preview_snippet_lock = false;
        }
        // 选中行无摘要时按需补第 0 窗（列表首屏只填前 N 行；失败静默）。
        if hit.snippet.is_empty() && !remote_preview {
            let entry_idx = hit.entry_idx;
            self.fetch_snippet_window(entry_idx, 0, false, cx);
        }
        // 内容视图需要预取全文/编号列表。
        let prefer_native = system_preview;
        if self.preview_snippet_view && !hit.is_directory && !remote_preview {
            self.fetch_full_text(hit.entry_idx, cx);
            self.fetch_snippet_list(hit.entry_idx, cx);
            // docx / md：纯 Rust 块解析 → 命中上下文自绘真版式（零外部进程）。
            // 块文档：docx/doc(legacy) + ODF 文本(odt/ott) + 邮件(msg，转段落)
            // 三者都产出同一个 DocxDoc，复用同一条渲染/命中链路。
            if matches!(ext_l.as_str(), "docx" | "doc" | "odt" | "ott" | "msg") {
                self.fetch_docx_blocks(hit.path.clone(), cx);
            } else if matches!(ext_l.as_str(), "md" | "markdown") {
                self.fetch_md_blocks(hit.path.clone(), cx);
            // 表格：xlsx/xlsm/xls + ODF 表格(ods/ots)
            } else if matches!(ext_l.as_str(), "xlsx" | "xlsm" | "xls" | "ods" | "ots") {
                self.fetch_sheet(hit.path.clone(), cx);
            } else if matches!(ext_l.as_str(), "csv" | "tsv") {
                self.fetch_csv_table(hit.path.clone(), cx);
            // 幻灯片：pptx/ppt + ODF 演示(odp/otp)
            } else if matches!(ext_l.as_str(), "pptx" | "ppt" | "odp" | "otp") {
                self.fetch_deck(hit.path.clone(), cx);
            }
        }
        if self.preview_memo.len() > 64 {
            self.preview_memo.clear();
        }
        self.preview_memo.insert(
            workspace::preview_stamp(&hit.path, hit.size, hit.mtime),
            self.pdf_options,
        );
        // Header, raster/text and its PDF camera are one immutable presentation.
        // Do not clear it or label it with the newly requested page while decoding.
        // First load from a blank slate still needs a visible state: header +
        // loading, so selection never sits on the "nothing selected" placeholder.
        if matches!(self.preview.kind, PreviewKind::Empty) {
            self.preview = PreviewState::loading(
                generation,
                preview::meta_from_hit(
                    &hit.name,
                    &hit.path,
                    hit.size,
                    hit.mtime,
                    hit.is_directory,
                ),
            );
        }
        self._preview_task = Some(cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let mut hit = hit;
                    if remote_preview {
                        let remote_path = hit.path.clone();
                        let secrets = crate::remote::system_secret_store();
                        return match crate::remote::download_to_cache(
                            &remote_path,
                            &remote_connections,
                            secrets.as_ref(),
                            32 * 1024 * 1024,
                            Some(12_000),
                        ) {
                            Ok(local) => {
                                let local_text = local.to_string_lossy().into_owned();
                                let mut loaded = preview::load_preview_with_options(
                                    generation,
                                    &hit.name,
                                    &local_text,
                                    hit.size,
                                    hit.mtime,
                                    false,
                                    options,
                                    false,
                                    cancel,
                                )
                                .await;
                                if let Some(meta) = loaded.meta.as_mut() {
                                    meta.path = remote_path.clone();
                                    meta.kind_label = format!("远端 · {}", meta.kind_label);
                                }
                                loaded
                            }
                            Err(error) => preview::error_state(
                                generation,
                                &hit.name,
                                &remote_path,
                                hit.size,
                                hit.mtime,
                                format!("远端读取失败：{error}"),
                            ),
                        };
                    }
                    if local_file {
                        if let Ok(meta) = std::fs::metadata(&hit.path) {
                            hit.size = meta.len();
                            hit.mtime = meta
                                .modified()
                                .ok()
                                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|t| t.as_secs())
                                .unwrap_or(0);
                            hit.is_directory = meta.is_dir();
                        }
                    }
                    preview::load_preview_with_options(
                        generation,
                        &hit.name,
                        &hit.path,
                        hit.size,
                        hit.mtime,
                        hit.is_directory,
                        options,
                        prefer_native,
                        cancel,
                    )
                    .await
                })
                .await;
            this.update(cx, |this, cx| {
                if !preview::is_current_generation(this.preview_gen, generation, loaded.generation)
                {
                    return;
                }
                // 同一文件已经在播：迟到的卡片结果不能把宿主换掉。
                #[cfg(windows)]
                if this.preview.kind == PreviewKind::NativeOffice
                    && this.preview.native.is_some()
                    && this.preview.meta.as_ref().map(|m| m.path.as_str())
                        == loaded.meta.as_ref().map(|m| m.path.as_str())
                {
                    return;
                }
                this.preview_options = options;
                this.pdf_count = loaded.pdf.map(|pdf| pdf.count).unwrap_or(0);
                if let Some(pdf) = loaded.pdf {
                    this.pdf_options.page = pdf.page;
                    this.preview_options.page = pdf.page;
                }
                {
                    use std::io::Write as _;
                    let _ = writeln!(
                        std::io::stderr(),
                        "[load] gen={} kind={:?} pdf={} page={}",
                        generation,
                        loaded.kind,
                        loaded.pdf.is_some(),
                        loaded.pdf.map(|p| p.page).unwrap_or(99)
                    );
                }
                this.preview = loaded;
                let preview_remote = this
                    .preview
                    .meta
                    .as_ref()
                    .is_some_and(|m| crate::remote::is_remote_path(&m.path));
                // 自渲染 PDF 页：对齐连续页流状态（换文档才重建槽位），
                // 首屏光栅（本次加载的页）直接入槽，其余页由可见窗口按需渲染。
                if !preview_remote
                    && let (Some(pdf), Some(meta)) =
                        (this.preview.pdf, this.preview.meta.clone())
                {
                    let lines = std::mem::take(&mut this.preview.pdf_text);
                    this.sync_pdf_pages(pdf, &meta.path, &lines);
                } else if this.preview.kind == PreviewKind::Image && !preview_remote {
                    // 图片：取 OCR 行框用于预览定位（首次/换图/换查询才请求）。
                    if let (Some(meta), Some(h)) =
                        (this.preview.meta.clone(), this.active_workspace_hit())
                    {
                        let fresh = this.preview.image_hl_path.as_deref()
                            == Some(meta.path.as_str())
                            && this.preview.image_hl_gen == Some(this.search_gen);
                        if !fresh {
                            this.fetch_image_boxes(h.entry_idx, meta.path.clone(), cx);
                        }
                    }
                }
                cx.notify();
                // 待跳的 PDF 页：加载完成后重试一次（take 掉避免同目标请求拦截）。
                if let Some((entry, h)) = this.pdf_jump_pending.take() {
                    this.goto_pdf_hit(entry, h, cx);
                }
                // PDF 栅格可能比全文晚到：到这里再试一次「跳到首个命中页」。
                this.maybe_auto_first_hit(cx);
            })
            .ok();
        }));
    }
}
