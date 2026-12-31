//! 预览的渲染层：PDF 工具栏/分页、媒体播放条、视频/音频卡片、预览内容与压缩包条目布局。
//!
//! 从 `main_window.rs` 拆出（2711 行）。这一组是纯渲染（`&self` + `cx`），
//! 不改业务状态；取数模型在 `main_window_preview.rs`，交互控制在 `main_window_media.rs`。
//!
//! 拆法沿用同目录既有范式：`use super::*` + `impl MainWindow`。

use super::*;

impl MainWindow {
    pub(crate) fn render_pdf_controls(&self, cx: &Context<Self>) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        // 命中计数并进这条工具栏（右对齐），不再单独占一行：预览头部保持两条。
        // 优先用命中自带的 `snippet_total`（PDF 常为 0），再退回页号表长度。
        let hit_tally = if self.preview_is_current() {
            self.active_workspace_hit().and_then(|h| {
                let fallback = self
                    .pdf_hit_pages
                    .as_ref()
                    .filter(|(e, g, pages)| {
                        *e == h.entry_idx && *g == self.search_gen && !pages.is_empty()
                    })
                    .map(|(_, _, pages)| pages.len());
                let total = match (h.snippet_total, fallback) {
                    (n, _) if n > 0 => n as usize,
                    (_, Some(n)) => n,
                    _ => return None,
                };
                let cur = (h.snippet_window + 1).min(total);
                Some(format!("命中 {cur}/{total}"))
            })
        } else {
            None
        };
        // 连续页流：页码跟随当前可见首屏页（滚动时实时变化）；页流未同步时退回加载页号。
        let page = if self.pdf_pages.count > 0 {
            self.pdf_pages
                .top_page
                .min(self.pdf_count.saturating_sub(1))
        } else {
            self.preview_options.page
        };
        h_flex()
            .w_full()
            .flex_shrink_0()
            .px_1()
            .py_1()
            .gap(px(2.))
            .items_center()
            .children(
                [
                    ("first", "|‹", "首页", page == 0),
                    ("previous", "‹", "上一页", page == 0),
                    ("next", "›", "下一页", page + 1 >= self.pdf_count),
                    ("last", "›|", "末页", page + 1 >= self.pdf_count),
                ]
                .into_iter()
                .map(|(id, _label, name, disabled)| {
                    let e = cx.entity();
                    Button::new(id)
                        .ghost()
                        .icon(Icon::default().path(match id {
                            "first" => "icons/chevrons-left.svg",
                            "previous" => "icons/chevron-left.svg",
                            "next" => "icons/chevron-right.svg",
                            _ => "icons/chevrons-right.svg",
                        }))
                        .tooltip(name)
                        .accessibility_label(name)
                        .w(px(20.))
                        .h(px(24.))
                        .px_0()
                        .text_xs()
                        .disabled(disabled || !self.preview_is_current())
                        .on_click(move |_, _, cx| e.update(cx, |this, cx| this.pdf_action(id, cx)))
                }),
            )
            .child(
                div()
                    .id("pdf-page-counter")
                    .role(gpui_kit::accesskit::Role::Label)
                    .aria_label(format!(
                        "PDF 第 {} / {} 页，{}",
                        page + 1,
                        self.pdf_count,
                        if self.preview.pdf.is_some() {
                            "已加载"
                        } else {
                            "正在加载"
                        }
                    ))
                    .w(px(30.))
                    .text_xs()
                    .whitespace_nowrap()
                    .child(format!("{}/{}", page + 1, self.pdf_count)),
            )
            .children(
                [("minus", "−"), ("plus", "+")]
                    .into_iter()
                    .map(|(id, _label)| {
                        let e = cx.entity();
                        Button::new(id)
                            .disabled(!self.preview_is_current())
                            .ghost()
                            .icon(if id == "minus" {
                                IconName::Minus
                            } else {
                                IconName::Plus
                            })
                            .tooltip(if id == "minus" { "缩小（-）" } else { "放大（+）" })
                            .accessibility_label(if id == "minus" { "缩小" } else { "放大" })
                            .w(px(20.))
                            .h(px(24.))
                            .px_0()
                            .on_click(move |_, _, cx| {
                                e.update(cx, |this, cx| this.pdf_action(id, cx))
                            })
                    }),
            )
            .child({
                let e = cx.entity();
                Button::new("fit")
                    .disabled(!self.preview_is_current())
                    .ghost()
                    .icon(Icon::default().path("icons/move-horizontal.svg"))
                    .tooltip("适应宽度（0）")
                    .accessibility_label("适宽")
                    .selected(self.pdf_pages.is_fit())
                    .w(px(22.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .on_click(move |_, _, cx| e.update(cx, |this, cx| this.pdf_action("fit", cx)))
            })
            .child({
                let e = cx.entity();
                Button::new("actual")
                    .disabled(!self.preview_is_current())
                    .ghost()
                    .icon(Icon::default().path("icons/scan.svg"))
                    .tooltip("恢复 100% 原始大小")
                    .accessibility_label("100%")
                    .w(px(22.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .on_click(move |_, _, cx| {
                        e.update(cx, |this, cx| this.pdf_action("actual", cx))
                    })
            })
            .child(div().flex_1().min_w_0())
            .when(self.pdf_selected_text().is_some(), |row| {
                let e = cx.entity();
                row.child(
                    Button::new("copy-pdf-selection")
                        .ghost()
                        .label("复制选区")
                        .tooltip("复制选中文字（Ctrl+C）")
                        .accessibility_label("复制选区")
                        .h(px(24.))
                        .px_1()
                        .text_xs()
                        .on_click(move |_, _, cx| {
                            e.update(cx, |this, cx| {
                                this.copy_pdf_selection(cx);
                            })
                        }),
                )
            })
            .when_some(hit_tally, |row, tally| {
                row.child(
                    div()
                        .id("pdf-hit-tally")
                        .role(gpui_kit::accesskit::Role::Label)
                        .aria_label(tally.clone())
                        .flex_shrink_0()
                        .text_xs()
                        .whitespace_nowrap()
                        .text_color(tokens.text_tertiary)
                        .child(tally),
                )
            })
    }
    /// PDF 连续滚动视图（类 PPT 预览）：所有页纵向堆叠成虚拟列表，
    /// 可见窗口按需光栅化（只保留视口附近的页图）；命中页叠蓝框、当前命中橙框；
    /// 页级滚动目标（点命中/翻页按钮）由 `apply_pdf_scroll` 预先下发到列表。
    fn pdf_page_view(
        &mut self,
        state: &PreviewState,
        _docked: bool,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if state.pdf.is_none() {
            return div().into_any_element();
        }
        if self.pdf_pages.count == 0 || self.pdf_pages.path.is_empty() {
            return v_flex()
                .w_full()
                .h_full()
                .p_3()
                .text_sm()
                .text_color(tokens.text_secondary)
                .child("PDF 页面不可用")
                .into_any_element();
        }
        let count = self.pdf_pages.count as usize;
        let (avail_w, page_w, edge) = self.pdf_layout();
        self.pdf_pages.layout_w = page_w;
        self.pdf_pages.edge = edge;

        // gpui 的 list 在首次布局（宽度未知）或宽度变化时会清掉所有 height hint：
        // 之后滚动条/跳转只剩「已测量项」的尺寸。这里补一次统一高度提示（同 docx）：
        // 先用 reset 时的 hint 顶一帧，布局后 max_offset 变小了再补，避免每帧重建。
        if (self.pdf_pages.hint_w - page_w).abs() > 0.5 {
            self.pdf_pages.hint_w = page_w;
            self.pdf_pages.hint_restored = false;
        }
        if !self.pdf_pages.hint_restored && count > 6 {
            let hint = page_w * self.pdf_pages.slots[0].aspect + crate::pdf_pages::PAGE_GAP;
            let expected = count as f32 * hint * 0.5;
            if self.pdf_pages.list.max_offset_for_scrollbar().y < px(expected) {
                self.pdf_pages
                    .list
                    .clone()
                    .with_uniform_item_height(px(hint));
                self.pdf_pages.hint_restored = true;
                cx.notify();
            }
        }

        // ---- 可见窗口 → 按需渲染 / 取命中框 / 回收窗口外页图 ----
        let list_state = self.pdf_pages.list.clone();
        let top_off = list_state.logical_scroll_top();
        let vp_h = f32::from(list_state.viewport_bounds().size.height);
        let top = top_off.item_ix.min(count - 1);
        let off = f32::from(top_off.offset_in_item);
        let (lo, hi) = {
            let slots = &self.pdf_pages.slots;
            crate::pdf_pages::visible_window(count, top, off, vp_h, |ix| {
                page_w * slots[ix].aspect + crate::pdf_pages::PAGE_GAP
            })
        };
        self.pdf_pages.view = (lo, hi);
        self.pdf_pages.top_page = top as u32;
        // 页卡 bounds 是渲染时 canvas prepaint 写入的：滚出可见窗口的页不会再刷新，
        // 旧坐标会盖在现在的页上（跳页后点选区选到上一页的文字）。这里只保留可见页。
        for ix in 0..self.pdf_pages.bounds.len() {
            if ix < lo || ix >= hi {
                self.pdf_pages.bounds[ix] = None;
            }
        }
        for ix in lo..hi {
            let p = ix as u32;
            if crate::pdf_pages::needs_render(&self.pdf_pages.slots[ix], edge) {
                self.request_pdf_page(p, edge, cx);
            }
            self.ensure_pdf_boxes(p, cx);
        }
        // 只保留视口附近的解码图（长边 1600 的页约 7MB/页）：窗口外释放，滚回来走 PNG 缓存。
        let keep_lo = lo.saturating_sub(1);
        let keep_hi = (hi + 2).min(count);
        self.pdf_pages.evict_outside(keep_lo, keep_hi);

        // ---- 渲染快照（列表闭包只读这份，不借用 self）----
        let active = self.pdf_active_box();
        let search_gen = self.search_gen;
        let sel = self.pdf_pages.sel;
        let items: std::rc::Rc<Vec<crate::pdf_pages::PdfFlowItem>> = std::rc::Rc::new(
            self.pdf_pages
                .slots
                .iter()
                .enumerate()
                .map(|(ix, slot)| {
                    // 选中页：把选区字格合成高亮带（归一化坐标，渲染时乘页像素宽高）。
                    let sel_runs = match (sel, slot.text.as_ref()) {
                        (Some(s), Some(chars)) if s.page as usize == ix => {
                            crate::pdf_text::selection_runs(chars, s.anchor, s.focus)
                        }
                        _ => Vec::new(),
                    };
                    crate::pdf_pages::PdfFlowItem {
                        w: page_w,
                        h: page_w * slot.aspect,
                        image: slot.image.clone(),
                        boxes: if slot.boxes_gen == Some(search_gen) {
                            slot.boxes.clone()
                        } else {
                            None
                        },
                        boxes_page: slot.boxes_page,
                        active: active.and_then(|(pg, bi)| (pg as usize == ix).then_some(bi)),
                        failed: slot.state == crate::pdf_pages::SlotState::Failed,
                        sel_runs: std::rc::Rc::new(sel_runs),
                    }
                })
                .collect(),
        );
        let list_items = items.clone();
        let list_tokens = tokens.clone();
        let page_owner = cx.entity().downgrade();
        let list = gpui_kit::list(self.pdf_pages.list.clone(), move |ix, _w, _cx| {
            let Some(it) = list_items.get(ix) else {
                return div().into_any_element();
            };
            let mut card = div()
                .relative()
                .w(px(it.w))
                .h(px(it.h))
                .rounded_sm()
                .overflow_hidden()
                .bg(list_tokens.surface_raised);
            if let Some(image) = it.image.clone() {
                card = card.child(
                    img(image)
                        .w(px(it.w))
                        .h(px(it.h))
                        .object_fit(ObjectFit::Fill),
                );
            } else {
                card = card.child(
                    div().size_full().flex().items_center().justify_center().child(
                        div()
                            .text_xs()
                            .text_color(list_tokens.text_tertiary)
                            .child(if it.failed {
                                format!("第 {} 页渲染失败", ix + 1)
                            } else {
                                format!("正在渲染第 {} 页…", ix + 1)
                            }),
                    ),
                );
            }
            if let Some(boxes) = it.boxes.as_ref() {
                let (pw, ph) = it.boxes_page;
                if pw > 1.0 && ph > 1.0 {
                    let sx = it.w / pw;
                    let sy = it.h / ph;
                    for (i, r) in boxes.iter().enumerate() {
                        let (bw, bh) = ((r[2] - r[0]) * sx, (r[3] - r[1]) * sy);
                        if bw <= 0. || bh <= 0. {
                            continue;
                        }
                        let b = div()
                            .absolute()
                            .left(px(r[0] * sx))
                            .top(px(r[1] * sy))
                            .w(px(bw))
                            .h(px(bh));
                        card = card.child(if it.active == Some(i) {
                            b.bg(rgba(0xffa00044))
                                .border_2()
                                .border_color(rgba(0xff7a00ff))
                        } else {
                            b.bg(rgba(0x4a90e233)).border_1().border_color(rgba(0x2f6fe0ff))
                        });
                    }
                }
            }
            // 页内文字选区高亮（蓝带）：字格归一化坐标 → 页像素。
            for r in it.sel_runs.iter() {
                let (bw, bh) = ((r[2] - r[0]) * it.w, (r[3] - r[1]) * it.h);
                if bw <= 0. || bh <= 0. {
                    continue;
                }
                card = card.child(
                    div()
                        .absolute()
                        .left(px(r[0] * it.w))
                        .top(px(r[1] * it.h))
                        .w(px(bw))
                        .h(px(bh))
                        .bg(rgba(0x3b82f655))
                        .border_1()
                        .border_color(rgba(0x60a5fa88)),
                );
            }
            // 页卡窗口坐标记录：鼠标事件是窗口坐标，要减去页卡原点才能换算成页面
            // 归一化坐标（页内选区的几何命中在窗口级监听里做，见 `pdf_page_view` 根上的 canvas）。
            let owner_bounds = page_owner.clone();
            card = card.child(
                canvas(
                    move |bounds, _, cx| {
                        let b = [
                            f32::from(bounds.origin.x),
                            f32::from(bounds.origin.y),
                            f32::from(bounds.size.width),
                            f32::from(bounds.size.height),
                        ];
                        let _ = owner_bounds.update(cx, |this, _| {
                            if let Some(slot) = this.pdf_pages.bounds.get_mut(ix)
                                && *slot != Some(b)
                            {
                                *slot = Some(b);
                            }
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0()
                .size_full(),
            );
            div()
                .w_full()
                .min_w_0()
                .pb(px(crate::pdf_pages::PAGE_GAP))
                .flex()
                .justify_center()
                .child(card)
                .into_any_element()
        })
        .size_full()
        .min_h_0();

        // 页内文字选区的窗口级鼠标监听 + 页流视口坐标记录。
        // 列表项里的 hitbox 收不到按下事件，所以不用命中层 div，改成在根上挂一个铺满的
        // canvas：prepaint 记视口窗口坐标，paint 时注册 `window.on_mouse_event`，事件里按
        // `pdf_pages.bounds` 做几何命中（同 gpui-base 文本选区的做法）。
        let view_owner = cx.entity().downgrade();
        let ev_down = cx.entity().downgrade();
        let ev_move = cx.entity().downgrade();
        let ev_up = cx.entity().downgrade();
        let view_canvas = canvas(
            move |bounds, _, cx| {
                let b = [
                    f32::from(bounds.origin.x),
                    f32::from(bounds.origin.y),
                    f32::from(bounds.size.width),
                    f32::from(bounds.size.height),
                ];
                let _ = view_owner.update(cx, |this, _| {
                    if this.pdf_pages.view_bounds != Some(b) {
                        this.pdf_pages.view_bounds = Some(b);
                    }
                });
            },
            move |_, _, window, _cx| {
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if !phase.bubble() || event.button != MouseButton::Left {
                        return;
                    }
                    let pos = (f32::from(event.position.x), f32::from(event.position.y));
                    let hit = ev_down
                        .update(cx, |this, _| this.pdf_pointer_page(pos))
                        .ok()
                        .flatten();
                    let Some(page) = hit else {
                        return;
                    };
                    // 点进 PDF 页：窗口级文本选区（docx 等）先清掉，避免 Ctrl+C 串台。
                    gpui_kit::base::TextSelection::clear(window, cx);
                    let double_click = event.click_count >= 2;
                    let _ = ev_down.update(cx, |this, cx| {
                        this.pdf_select_press(page, pos, double_click, cx);
                    });
                });
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
                    if !phase.bubble() {
                        return;
                    }
                    let pos = (f32::from(event.position.x), f32::from(event.position.y));
                    let _ = ev_move.update(cx, |this, cx| this.pdf_pointer_move(pos, cx));
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
                    if !phase.bubble() || event.button != MouseButton::Left {
                        return;
                    }
                    let _ = ev_up.update(cx, |this, cx| this.pdf_pointer_up(cx));
                });
            },
        )
        .absolute()
        .inset_0();

        let root = v_flex().relative().w_full().h_full().min_h_0().min_w_0();
        // 命中计数已并进上方工具栏（`render_pdf_controls`），这里不再单独占一行。
        // 「100%」时页宽可能超过栏宽：外层横向滚动（纵向仍由虚拟列表自己滚）。
        let content_w = (page_w + 24.).max(avail_w + 24.);
        root.child(view_canvas)
            .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(
                    div()
                        .id("pdf-flow-hscroll")
                        .absolute()
                        .top(px(0.))
                        .left(px(0.))
                        .right(px(14.))
                        .bottom(px(0.))
                        .track_scroll(&self.pdf_hscroll)
                        .overflow_x_scroll()
                        .child(
                            div()
                                .w(px(content_w))
                                .h_full()
                                .min_h_0()
                                .child(list),
                        ),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(0.))
                        .right(px(0.))
                        .bottom(px(0.))
                        .w(px(12.))
                        .child(
                            Scrollbar::vertical(&self.pdf_pages.list)
                                .viewport_from_layout()
                                .mode(ScrollbarMode::Always)
                                .styles(|styles| {
                                    styles
                                        .track(|style| style.bg(tokens.border_soft))
                                        .thumb(|style| style.bg(tokens.text_tertiary))
                                        .thumb_hover(|style| style.bg(tokens.text_secondary))
                                        .thumb_active(|style| style.bg(tokens.accent))
                                }),
                        ),
                ),
        )
        .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
            if !event.modifiers.control {
                return;
            }
            let steps = match event.delta {
                ScrollDelta::Lines(p) => f32::from(p.y),
                ScrollDelta::Pixels(p) => f32::from(p.y) / 40.0,
            };
            if steps.abs() < 0.01 {
                return;
            }
            let z = this.pdf_pages.zoom * 1.15_f32.powf(steps);
            this.pdf_set_zoom(z, cx);
            cx.stop_propagation();
        }))
        .into_any_element()
    }

    /// 音视频共用的一行控件：圆形播放、时间、进度、打开。
    fn media_transport(
        &mut self,
        seek_id: &'static str,
        video: bool,
        path: Option<String>,
        info: &crate::preview::MediaInfo,
        tokens: crate::theme::FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let total_label = if info.duration_ms > 0 {
            preview::format_media_clock(info.duration_ms)
        } else {
            info.duration.clone().unwrap_or_else(|| "0:00".into())
        };
        let ratio = if info.duration_ms > 0 {
            (info.position_ms as f32 / info.duration_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let seek_bounds = std::rc::Rc::new(std::cell::Cell::new(Bounds::default()));
        let seek_paint = seek_bounds.clone();
        let starting = info.starting;
        let playing = info.playing;
        let glyph = if starting {
            "…"
        } else if playing {
            "❚❚"
        } else {
            "▶"
        };
        let play_path = path.clone();
        let seek_path = path.clone();

        let mut row = h_flex()
            .w_full()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .id(SharedString::from(format!("{seek_id}-play")))
                    .flex_shrink_0()
                    .w(px(32.))
                    .h(px(32.))
                    .rounded_full()
                    .bg(tokens.accent)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|d| d.bg(tokens.accent_hover))
                    .child(
                        div()
                            .text_xs()
                            .text_color(gpui_kit::white())
                            .when(!playing && !starting, |d| d.pl(px(1.)))
                            .child(glyph),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if starting {
                                cx.stop_propagation();
                                return;
                            }
                            if let Some(path) = play_path.clone() {
                                #[cfg(windows)]
                                {
                                    if video {
                                        this.toggle_in_app_video(path, cx);
                                    } else {
                                        this.toggle_in_app_audio(path, cx);
                                    }
                                }
                            }
                            cx.stop_propagation();
                        }),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .child(preview::format_media_clock(info.position_ms)),
            )
            .child({
                let seek_video = video;
                div()
                    .id(seek_id)
                    .relative()
                    .occlude()
                    .flex_1()
                    .min_w(px(48.))
                    .h(px(18.))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            let bounds = seek_bounds.get();
                            let width = f32::from(bounds.size.width);
                            if width > 1.0 {
                                if let Some(path) = seek_path.clone() {
                                    let x = f32::from(event.position.x)
                                        - f32::from(bounds.origin.x);
                                    let ratio = (x / width).clamp(0.0, 1.0) as f64;
                                    #[cfg(windows)]
                                    {
                                        if seek_video {
                                            this.seek_in_app_video(path, ratio, cx);
                                        } else {
                                            this.seek_in_app_audio(path, ratio, cx);
                                        }
                                    }
                                }
                            }
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                seek_paint.set(bounds);
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .top(px(7.))
                            .h(px(4.))
                            .rounded_full()
                            .bg(tokens.border)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .bg(tokens.accent)
                                    .w(gpui_kit::relative(ratio)),
                            ),
                    )
            })
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .child(total_label),
            );
        if let Some(path) = path {
            if video {
                let fullscreen = self.video_fullscreen;
                row = row.child(
                    div()
                        .id(SharedString::from(format!("{seek_id}-full")))
                        .flex_shrink_0()
                        .px_1()
                        .h(px(24.))
                        .flex()
                        .items_center()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .hover(|style| {
                            style
                                .bg(tokens.hover)
                                .text_color(tokens.text_primary)
                        })
                        .child(if fullscreen { "退出" } else { "全屏" })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.set_video_fullscreen(!this.video_fullscreen, cx);
                                cx.stop_propagation();
                            }),
                        ),
                );
            }
            row = row.child(
                div()
                    .id(SharedString::from(format!("{seek_id}-open")))
                    .flex_shrink_0()
                    .px_1()
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .hover(|style| {
                        style
                            .bg(tokens.hover)
                            .text_color(tokens.text_primary)
                    })
                    .child("打开")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |_this, _, _, cx| {
                            // ShellExecute 必须离开界面线程。在窗口过程里同步调用时，
                            // 外壳扩展抛出的 C++ 异常会穿过不能展开的窗口过程，进程直接退出。
                            let path = path.clone();
                            cx.spawn(async move |this, cx| {
                                let result = cx
                                    .background_spawn(async move {
                                        crate::open_path::open_path(&path)
                                    })
                                    .await;
                                this.update(cx, |this, cx| {
                                    if let Err(e) = result {
                                        if let Some(info) = this.preview.media.as_mut() {
                                            info.note = Some(e);
                                        }
                                        cx.notify();
                                    }
                                })
                                .ok();
                            })
                            .detach();
                            cx.stop_propagation();
                        }),
                    ),
            );
        }

        let mut col = v_flex().w_full().gap_1().child(row);
        if let Some(note) = info.note.clone() {
            col = col.child(
                div()
                    .w_full()
                    .text_xs()
                    .text_color(tokens.error)
                    .child(note),
            );
        }
        col.into_any_element()
    }

    fn audio_card_view(
        &mut self,
        state: &PreviewState,
        info: &crate::preview::MediaInfo,
        tokens: crate::theme::FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = state.meta.as_ref().map(|m| m.path.clone());
        let title = info
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                state.meta.as_ref().and_then(|meta| {
                    std::path::Path::new(&meta.name)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                })
            })
            .unwrap_or_else(|| "音频".into());
        let subtitle = match (info.artist.clone(), info.album.clone()) {
            (Some(artist), Some(album)) => Some(format!("{artist} · {album}")),
            (Some(artist), None) => Some(artist),
            (None, Some(album)) => Some(album),
            (None, None) => None,
        };
        let mut card = v_flex().w(px(260.)).max_w_full().gap_2().items_center();
        if let Some(image) = state.image.clone() {
            let edge = 168.0_f32;
            let w = state.image_width.max(1) as f32;
            let h = state.image_height.max(1) as f32;
            let scale = edge / w.max(h);
            card = card.child(
                div()
                    .w(px((w * scale).max(1.0)))
                    .h(px((h * scale).max(1.0)))
                    .rounded_md()
                    .overflow_hidden()
                    .bg(tokens.surface_raised)
                    .child(
                        img(image)
                            .w(px((w * scale).max(1.0)))
                            .h(px((h * scale).max(1.0))),
                    ),
            );
        } else {
            card = card.child(
                div()
                    .w(px(168.))
                    .h(px(168.))
                    .rounded_md()
                    .bg(tokens.surface_raised)
                    .border_1()
                    .border_color(tokens.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_size(px(28.))
                            .text_color(tokens.text_tertiary)
                            .child("♪"),
                    ),
            );
        }
        card = card.child(
            div()
                .w_full()
                .text_center()
                .text_sm()
                .text_color(tokens.text_primary)
                .text_ellipsis()
                .child(title),
        );
        if let Some(subtitle) = subtitle {
            card = card.child(
                div()
                    .w_full()
                    .text_center()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .text_ellipsis()
                    .child(subtitle),
            );
        }
        if let Some(bitrate) = info.bitrate.clone() {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(bitrate),
            );
        }
        card = card.child(self.media_transport(
            "preview-audio-seek",
            false,
            path,
            info,
            tokens,
            cx,
        ));
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .px_4()
            .py_5()
            .child(card)
            .into_any_element()
    }

    pub(crate) fn render_video_fullscreen(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.video_fullscreen {
            return None;
        }
        let still = self.preview.kind == PreviewKind::Media
            && self.preview.media.as_ref().is_some_and(|info| info.video);
        if !still {
            self.video_fullscreen = false;
            return None;
        }
        // 菜单和全屏层都会铺满窗口。菜单打开时先拿掉这层，否则菜单画在黑底下面。
        let menu_open = self.workspace.show_actions
            || self.file_actions.native_menu.is_open()
            || self.workspace.address_menu.is_some()
            || self.workspace.recent_menu.is_some()
            || self.file_actions.keyboard_menu.is_some();
        if menu_open {
            #[cfg(windows)]
            if let Some(video) = &self.video {
                video.surface().hide();
            }
            return None;
        }
        let info = self.preview.media.clone().unwrap_or_default();
        let image = self.preview.image.clone();
        let path = self.preview.meta.as_ref().map(|meta| meta.path.clone());
        let tokens = Self::tokens(cx);
        #[cfg(windows)]
        let surface = self.video.as_ref().and_then(|video| {
            path.as_ref()
                .filter(|p| video.same_file(p))
                .map(|_| video.surface())
        });
        #[cfg(windows)]
        let show_surface = surface.is_some() && info.note.is_none();
        #[cfg(windows)]
        let surface_allowed = crate::preview_visibility::surface_allowed(
            show_surface,
            self.workspace.show_actions || self.file_actions.native_menu.is_open(),
            self.workspace.address_menu.is_some() || self.workspace.recent_menu.is_some(),
            self.file_actions.keyboard_menu.is_some(),
        );

        let stage_path = path.clone();
        let block_stage = info.starting;
        let playing = info.playing;
        let mut stage = div()
            .id("preview-video-fullscreen-stage")
            .relative()
            .w_full()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .bg(rgba(0x000000ff))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if event.click_count >= 2 {
                        this.set_video_fullscreen(false, cx);
                        cx.stop_propagation();
                        return;
                    }
                    if block_stage {
                        cx.stop_propagation();
                        return;
                    }
                    if let Some(path) = stage_path.clone() {
                        #[cfg(windows)]
                        this.toggle_in_app_video(path, cx);
                    }
                    cx.stop_propagation();
                }),
            );
        if !playing {
            if let Some(image) = image {
                stage = stage.child(img(image).size_full().object_fit(ObjectFit::Contain));
            }
            let glyph = if info.starting { "…" } else { "▶" };
            stage = stage.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(64.))
                            .h(px(64.))
                            .rounded_full()
                            .bg(rgba(0x00000066))
                            .border_1()
                            .border_color(rgba(0xffffff55))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .text_color(gpui_kit::white())
                                    .when(!info.starting, |d| d.pl(px(2.)))
                                    .child(glyph),
                            ),
                    ),
            );
        }
        #[cfg(windows)]
        if let Some(surface) = surface {
            stage = stage.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        if surface_allowed {
                            surface.place(bounds, window.scale_factor());
                        } else {
                            surface.hide();
                        }
                    },
                )
                .absolute()
                .inset_0(),
            );
        }

        let transport = self.media_transport(
            "preview-video-fullscreen-seek",
            true,
            path,
            &info,
            tokens,
            cx,
        );
        let layer = v_flex()
            .id("video-fullscreen")
            .absolute()
            .inset_0()
            .size_full()
            .occlude()
            .bg(rgba(0x000000ff))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(stage)
            .child(
                div()
                    .w_full()
                    .px_4()
                    .pt_2()
                    .pb_3()
                    .bg(tokens.surface)
                    .child(transport),
            );
        Some(
            deferred(layer)
                .with_priority(gpui_kit::base::POPUP_PRIORITY)
                .into_any_element(),
        )
    }

    fn video_frame_ratio(state: &PreviewState, info: &crate::preview::MediaInfo) -> f32 {
        if let Some(text) = info.dimensions.as_deref() {
            let parts: Vec<f32> = text
                .split(|c: char| !c.is_ascii_digit())
                .filter(|part| !part.is_empty())
                .filter_map(|part| part.parse().ok())
                .take(2)
                .collect();
            if parts.len() == 2 && parts[0] > 8.0 && parts[1] > 8.0 {
                return (parts[1] / parts[0]).clamp(0.35, 2.4);
            }
        }
        if state.image_width > 16 && state.image_height > 16 {
            let ratio = state.image_height as f32 / state.image_width as f32;
            if ratio.is_finite() {
                return ratio.clamp(0.35, 2.4);
            }
        }
        9.0 / 16.0
    }

    fn video_card_view(
        &mut self,
        state: &PreviewState,
        info: &crate::preview::MediaInfo,
        tokens: crate::theme::FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = state.meta.as_ref().map(|m| m.path.clone());
        #[cfg(windows)]
        let surface = self.video.as_ref().and_then(|video| {
            path.as_ref()
                .filter(|p| video.same_file(p))
                .map(|_| video.surface())
        });
        #[cfg(windows)]
        let show_surface = surface.is_some() && info.note.is_none();
        #[cfg(windows)]
        let surface_allowed = crate::preview_visibility::surface_allowed(
            show_surface,
            self.workspace.show_actions || self.file_actions.native_menu.is_open(),
            self.workspace.address_menu.is_some() || self.workspace.recent_menu.is_some(),
            self.file_actions.keyboard_menu.is_some(),
        );

        let stage_path = path.clone();
        let block_stage = info.starting;
        // 侧栏按画面比例给高度，宽度跟预览区。深色底不拉成整列。
        // 浮层仍然铺满。
        let fill_pane = self.quicklook;
        let mut stage = div()
            .id("preview-video-stage")
            .relative()
            .overflow_hidden()
            .bg(rgba(0x1b1e24ff))
            .cursor_pointer()
            .when(fill_pane, |stage| stage.w_full().flex_1().min_h_0().min_w_0())
            .when(!fill_pane, |stage| {
                // 高度不超过控制条上方的空位。竖屏放不下就收窄，操作条始终留在容器里。
                let ratio = Self::video_frame_ratio(state, info).max(0.35);
                let max_w = self.actual_preview_width.max(160.0);
                let measured = self.video_slot_height.get();
                let max_h = if measured > 64.0 { measured } else { 220.0 };
                let mut width = max_w;
                let mut height = width * ratio;
                if height > max_h {
                    height = max_h;
                    width = (height / ratio).clamp(96.0, max_w);
                }
                // 最低 96，但不能把舞台再撑出已测到的空位。
                let floor = 96.0_f32.min(max_h);
                if height < floor {
                    height = floor;
                }
                stage.w(px(width)).h(px(height)).flex_shrink_0()
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if event.click_count >= 2 {
                        this.set_video_fullscreen(true, cx);
                        cx.stop_propagation();
                        return;
                    }
                    if block_stage {
                        cx.stop_propagation();
                        return;
                    }
                    if let Some(path) = stage_path.clone() {
                        #[cfg(windows)]
                        this.toggle_in_app_video(path, cx);
                    }
                    cx.stop_propagation();
                }),
            );
        if let Some(image) = state.image.clone() {
            stage = stage.child(img(image).size_full().object_fit(ObjectFit::Contain));
        }
        if !info.playing {
            let glyph = if info.starting { "…" } else { "▶" };
            stage = stage.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(52.))
                            .h(px(52.))
                            .rounded_full()
                            .bg(rgba(0x00000066))
                            .border_1()
                            .border_color(rgba(0xffffff55))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(gpui_kit::white())
                                    .when(!info.starting, |d| d.pl(px(2.)))
                                    .child(glyph),
                            ),
                    ),
            );
        }
        #[cfg(windows)]
        if let Some(surface) = surface {
            let fullscreen = self.video_fullscreen;
            stage = stage.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        // 全屏层自己摆窗口。这里再摆一次会把画面缩回卡片。
                        if fullscreen {
                            return;
                        }
                        if surface_allowed {
                            surface.place(bounds, window.scale_factor());
                        } else {
                            surface.hide();
                        }
                    },
                )
                .absolute()
                .inset_0(),
            );
        }

        let transport = self.media_transport(
            "preview-video-seek",
            true,
            path,
            info,
            tokens,
            cx,
        );
        let mut meta = String::new();
        if let Some(dimensions) = info.dimensions.clone() {
            meta.push_str(&dimensions);
        }
        if let Some(bitrate) = info.bitrate.clone() {
            if !meta.is_empty() {
                meta.push_str(" · ");
            }
            meta.push_str(&bitrate);
        }
        let mut column = v_flex().w_full().min_w_0().items_center();
        if fill_pane {
            column = column.size_full().min_h_0().child(stage);
        } else {
            let slot_cell = self.video_slot_height.clone();
            let dirty = std::rc::Rc::new(std::cell::Cell::new(false));
            let dirty_paint = dirty.clone();
            let owner = cx.entity();
            column = column
                .size_full()
                .min_h_0()
                .overflow_hidden()
                .child(
                    div()
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        .overflow_hidden()
                        .child(
                            canvas(
                                move |bounds, _, _| {
                                    let h = bounds.size.height.as_f32();
                                    if (slot_cell.get() - h).abs() > 1.0 {
                                        slot_cell.set(h);
                                        dirty.set(true);
                                    }
                                },
                                move |_, _, _, cx| {
                                    if dirty_paint.replace(false) {
                                        let _ = owner.update(cx, |_, cx| cx.notify());
                                    }
                                },
                            )
                            .absolute()
                            .inset_0(),
                        )
                        // 画面脱离文档流，只能画在操作条上方的空位里，不会把操作条顶出去。
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .overflow_hidden()
                                .child(stage),
                        ),
                );
        }
        column = column.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_3()
                    .pt_2()
                    .pb_2()
                    .child(transport),
            );
        if !meta.is_empty() {
            column = column.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_3()
                    .pb_2()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(meta),
            );
        }
        column.into_any_element()
    }

    fn media_card_view(
        &mut self,
        state: &PreviewState,
        tokens: crate::theme::FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let info = state.media.clone().unwrap_or_default();
        if info.in_app {
            return self.audio_card_view(state, &info, tokens, cx);
        }
        if info.video {
            return self.video_card_view(state, &info, tokens, cx);
        }
        let path = state.meta.as_ref().map(|m| m.path.clone());
        let mut rows: Vec<(String, String)> = Vec::new();
        if let Some(v) = info.artist.clone() {
            rows.push(("艺术家".into(), v));
        }
        if let Some(v) = info.album.clone() {
            rows.push(("专辑".into(), v));
        }
        if let Some(v) = info.duration.clone() {
            rows.push(("时长".into(), v));
        }
        if let Some(v) = info.dimensions.clone() {
            rows.push(("尺寸".into(), v));
        }
        if let Some(v) = info.bitrate.clone() {
            rows.push(("比特率".into(), v));
        }

        let mut col = v_flex()
            .w_full()
            .p_3()
            .gap_3()
            .items_start();
        if let Some(note) = info.note.clone() {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(note),
            );
        }
        if let Some(image) = state.image.clone() {
            let max_edge = 240.0_f32;
            let w = state.image_width.max(1) as f32;
            let h = state.image_height.max(1) as f32;
            let scale = (max_edge / w.max(h)).min(1.0);
            col = col.child(
                div()
                    .w(px((w * scale).max(1.0)))
                    .h(px((h * scale).max(1.0)))
                    .rounded_md()
                    .overflow_hidden()
                    .child(
                        img(image)
                            .w(px((w * scale).max(1.0)))
                            .h(px((h * scale).max(1.0))),
                    ),
            );
        }
        let rows_empty = rows.is_empty();
        for (label, value) in rows {
            col = col.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_baseline()
                    .child(
                        div()
                            .w(px(56.))
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(label),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_sm()
                            .text_color(tokens.text_primary)
                            .text_ellipsis()
                            .child(value),
                    ),
            );
        }
        if !info.can_play && rows_empty && state.image.is_none() {
            col = col.child(
                div()
                    .text_sm()
                    .text_color(tokens.text_secondary)
                    .child("没有可用的系统预览处理器，也没有封面或媒体属性。"),
            );
        }
        if let Some(path) = path {
            if info.can_play {
                let play_path = path.clone();
                let starting = info.starting;
                col = col.child(
                    Button::new("preview-media-play")
                        .ghost()
                        .label(if starting { "正在打开…" } else { "播放" })
                        .disabled(starting)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_media_playback(play_path.clone(), cx);
                        })),
                );
            }
            col = col.child(
                Button::new("preview-media-open")
                    .ghost()
                    .label("用默认应用打开")
                    .on_click(cx.listener(move |_this, _, _, cx| {
                        // ShellExecute 必须离开界面线程。在窗口过程里同步调用时，
                        // 外壳扩展抛出的 C++ 异常会穿过不能展开的窗口过程，进程直接退出。
                        let path = path.clone();
                        cx.spawn(async move |this, cx| {
                            let result = cx
                                .background_spawn(async move {
                                    crate::open_path::open_path(&path)
                                })
                                .await;
                            this.update(cx, |this, cx| {
                                if let Err(e) = result {
                                    if let Some(info) = this.preview.media.as_mut() {
                                        info.note = Some(e);
                                    }
                                    cx.notify();
                                }
                            })
                            .ok();
                        })
                        .detach();
                    })),
            );
        }
        col.into_any_element()
    }

    /// 预览内容（不含头部/外壳）：从显式 `PreviewState` 渲染。
    /// 右侧面板与 Space 浮层里的压缩包条目共用这条内容链，不读取工作区命中。
    pub(crate) fn render_preview_content(
        &mut self,
        state: &PreviewState,
        layout: Option<&crate::archive_entry::ArchiveEntryLayout>,
        width: f32,
        docked: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = Self::tokens(cx);
        // 压缩包里的 Office 条目：真实版式优先于文字摘录。
        if let Some(layout) = layout {
            return self.render_archive_entry_layout(layout, width, tokens, cx);
        }
        match state.kind {
            PreviewKind::Empty => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .px_4()
                .child(
                    Icon::new(IconName::Eye)
                        .w(px(22.))
                        .h(px(22.))
                        .text_color(tokens.text_tertiary),
                )
                .child(
                    div()
                        .text_color(tokens.text_tertiary)
                        .text_sm()
                        .child("选择一条结果以预览"),
                )
                .into_any_element(),
            PreviewKind::NativeOffice => {
                #[cfg(windows)]
                {
                    if let Some(client) = &state.native {
                        let surface = client.surface.clone();
                        if surface.is_alive() {
                            canvas(
                                |_, _, _| (),
                                move |bounds, _, window, _| {
                                    // Placement cannot release a newer menu/page suppression.
                                    surface.place(bounds, window.scale_factor());
                                },
                            )
                            .size_full()
                            .into_any_element()
                        } else {
                            div()
                                .p_3()
                                .child("系统处理器已退出。可切换文字摘录或重试系统版式。")
                                .into_any_element()
                        }
                    } else {
                        div().child("系统预览未就绪").into_any_element()
                    }
                }
                #[cfg(not(windows))]
                {
                    div().child("系统预览需要 Windows").into_any_element()
                }
            }
            PreviewKind::Loading => div()
                .p_3()
                .text_sm()
                .text_color(tokens.text_secondary)
                .child(
                    state.message
                        .clone()
                        .unwrap_or_else(|| "正在加载预览…".into()),
                )
                .into_any_element(),
            PreviewKind::Error => v_flex()
                .p_3()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .text_color(tokens.text_secondary)
                        .child("暂时无法显示此文件。请检查本地可读性、文件关联，或稍后重试。"),
                )
                .child(
                    Button::new("preview-error-diagnostics")
                        .ghost()
                        .icon(IconName::Info)
                        .label(if self.preview_diagnostics {
                            "收起诊断"
                        } else {
                            "诊断详情"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.preview_diagnostics = !this.preview_diagnostics;
                            cx.notify();
                        })),
                )
                .when(self.preview_diagnostics, |view| {
                    view.child(
                        div()
                            .max_h(px(160.))
                            .overflow_y_scrollbar()
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child(
                                state.message
                                    .clone()
                                    .unwrap_or_else(|| "未提供额外诊断".into()),
                            ),
                    )
                })
                .into_any_element(),
            PreviewKind::Media => self.media_card_view(state, tokens, cx),
            PreviewKind::Unsupported => v_flex()
                .p_3()
                .gap_2()
                .child(
                    div().text_sm().text_color(tokens.text_secondary).child(
                        state.message
                            .clone()
                            .unwrap_or_else(|| "暂不支持此格式的内容预览".into()),
                    ),
                )
                .into_any_element(),
            PreviewKind::Image if state.pdf.is_some() => self.pdf_page_view(state, docked, tokens, cx),
            PreviewKind::Image => {
                // 压缩包内/外侧共用同一套图片预览：工具条、contain 适配、缩放平移。
                let mut col = v_flex()
                    .w_full()
                    .min_h_0()
                    .flex_1()
                    .px_3()
                    .pt_2()
                    .pb_3()
                    .gap_2();
                if let Some(note) = &state.image_note {
                    col = col.child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(note.clone()),
                    );
                }
                // 图片操作栏：与 PDF 页操作条同样的 20x24 ghost 图标按钮。
                col = col.child(self.render_image_toolbar(state, cx));
                let show_hl = state.image_hl_gen == Some(self.search_gen)
                    && state.image_hl_path.as_deref()
                        == state.meta.as_ref().map(|m| m.path.as_str());
                let rects = if show_hl {
                    state.image_highlights.clone()
                } else {
                    Vec::new()
                };
                // 换图时回到长边适配（100% = contain），不再沿用上一张的缩放。
                let cur_path = state.meta.as_ref().map(|m| m.path.clone());
                if cur_path.is_some() && self.preview_zoom_path != cur_path {
                    self.preview_zoom_path = cur_path;
                    self.preview_zoom = 1.0;
                    self.preview_pan = Default::default();
                }
                if !rects.is_empty() {
                    let active = self.snippet_window.min(rects.len() - 1);
                    let note = if rects.len() == 1 {
                        "OCR 命中 1 处 · 橙框为当前命中（叠加在原图上）".to_string()
                    } else {
                        format!(
                            "OCR 命中 {} 处 · 第 {} 处为橙框，其余为蓝框",
                            rects.len(),
                            active + 1
                        )
                    };
                    col = col.child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(note),
                    );
                }
                if let Some(image) = state.image.clone() {
                    let iw = state.image_width.max(1) as f32;
                    let ih = state.image_height.max(1) as f32;
                    let active = self.snippet_window;
                    let (bw, bh, dw, dh) = self.preview_image_geometry(iw, ih);
                    let pan = self.preview_pan;
                    let ox = (bw - dw) * 0.5 + f32::from(pan.x);
                    let oy = (bh - dh) * 0.5 + f32::from(pan.y);
                    // 视口 bounds 由 canvas prepaint 记录：滚轮缩放的锚点和
                    // 绝对定位的居中偏移都依赖上一帧真实尺寸。
                    let bounds_cell = self.preview_view_bounds.clone();
                    let zoom_owner = cx.entity();
                    let overlay = canvas(
                        |_, _, _| (),
                        move |bounds, _, window, cx| {
                            let old = bounds_cell.get();
                            let changed = old.origin != bounds.origin || old.size != bounds.size;
                            bounds_cell.set(bounds);
                            if changed {
                                let _ = zoom_owner.update(cx, |_, cx| cx.notify());
                            }
                            if rects.is_empty() {
                                return;
                            }
                            let bw = f32::from(bounds.size.width);
                            let bh = f32::from(bounds.size.height);
                            let dw = iw * (dw / iw.max(1.0));
                            let dh = ih * (dh / ih.max(1.0));
                            let ox = f32::from(bounds.origin.x) + (bw - dw) * 0.5 + f32::from(pan.x);
                            let oy = f32::from(bounds.origin.y) + (bh - dh) * 0.5 + f32::from(pan.y);
                            window.with_content_mask(
                                Some(ContentMask { bounds }),
                                |window| {
                                    for (i, r) in rects.iter().enumerate() {
                                        let w = (r[2] - r[0]) * dw;
                                        let h = (r[3] - r[1]) * dh;
                                        if w <= 0.5 || h <= 0.5 {
                                            continue;
                                        }
                                        let b = Bounds {
                                            origin: point(
                                                px(ox + r[0] * dw),
                                                px(oy + r[1] * dh),
                                            ),
                                            size: size(px(w), px(h)),
                                        };
                                        let (fill_c, border_c, lw) = if i == active {
                                            (rgba(0xffa00044), rgba(0xff7a00ff), 2.0)
                                        } else {
                                            (rgba(0x4a90e233), rgba(0x2f6fe0ff), 1.0)
                                        };
                                        window.paint_quad(quad(
                                            b,
                                            2.0,
                                            fill_c,
                                            lw,
                                            border_c,
                                            BorderStyle::Solid,
                                        ));
                                    }
                                },
                            );
                        },
                    )
                    .absolute()
                    .inset_0();
                    col = col.child(
                        div()
                            .relative()
                            .w_full()
                            .h_full()
                            .flex_1()
                            .min_h(px(80.))
                            .overflow_hidden()
                            .key_context("PreviewZoom")
                            .track_focus(&self.preview_zoom_focus)
                            .on_action(cx.listener(|this, _: &PreviewResetZoom, _, cx| {
                                this.preview_reset_zoom(cx);
                            }))
                            .on_scroll_wheel(cx.listener(
                                |this, event: &ScrollEvent, _, cx| {
                                    if event.modifiers.control {
                                        this.preview_zoom_wheel(event, cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                    this.preview_zoom_focus.focus(window, cx);
                                    if event.click_count >= 2 {
                                        this.preview_toggle_zoom(cx);
                                    } else {
                                        this.preview_drag =
                                            Some((event.position, this.preview_pan));
                                    }
                                    cx.stop_propagation();
                                }),
                            )
                            .on_mouse_move(cx.listener(
                                |this, event: &MouseMoveEvent, _, cx| {
                                    let Some((start, base)) = this.preview_drag else {
                                        return;
                                    };
                                    this.preview_pan = point(
                                        px(f32::from(base.x)
                                            + f32::from(event.position.x)
                                            - f32::from(start.x)),
                                        px(f32::from(base.y)
                                            + f32::from(event.position.y)
                                            - f32::from(start.y)),
                                    );
                                    cx.notify();
                                },
                            ))
                            .on_mouse_up(MouseButton::Left, cx.listener(
                                |this, _, _, cx| {
                                    if this.preview_drag.take().is_some() {
                                        cx.notify();
                                    }
                                },
                            ))
                            .on_mouse_up_out(MouseButton::Left, cx.listener(
                                |this, _, _, cx| {
                                    if this.preview_drag.take().is_some() {
                                        cx.notify();
                                    }
                                },
                            ))
                            .child(
                                // 居中放置，不用绝对定位：绝对定位依赖 canvas bounds，
                                // 一旦 bounds 是图片自身尺寸就会被裁成一条。
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size_full()
                                    .child(
                                        // 相对偏移只改绘制位置：平移量与命中框
                                        // 叠加坐标保持同一坐标系（1px 就是 1px）。
                                        div()
                                            .relative()
                                            .left(px(f32::from(pan.x)))
                                            .top(px(f32::from(pan.y)))
                                            .child(
                                                img(image)
                                                    .id("preview-image")
                                                    .w(px(dw))
                                                    .h(px(dh))
                                                    .object_fit(ObjectFit::Fill),
                                            ),
                                    ),
                            )
                            .child(overlay),
                    );
                }
                col.into_any_element()
            }
            PreviewKind::Text => {
                // 压缩包条目：内嵌文本卡（简单滚动框），与面板虚拟列表隔离。
                // 不用 overflow_y_scrollbar（Scrollable 会让内容按固有宽度撑开，
                // 短 txt / 长 URL 容易冒出假横条）；外层 clip，内层只竖滚并强制换行。
                if !docked {
                    let mut col = v_flex()
                        .w_full()
                        .h_full()
                        .min_h_0()
                        .min_w_0()
                        .px_3()
                        .py_2()
                        .gap_2();
                    if let Some(enc) = &state.text_encoding {
                        col = col.child(div().text_xs().text_color(tokens.text_tertiary).child(enc.clone()));
                    }
                    return col
                        .child(
                            div()
                                .id("archive-entry-text")
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .rounded_sm()
                                .border_1()
                                .border_color(tokens.border_soft)
                                .bg(tokens.surface)
                                .child(
                                    div()
                                        .id("archive-entry-text-body")
                                        .size_full()
                                        .min_w_0()
                                        .overflow_y_scroll()
                                        .overflow_x_hidden()
                                        .restrict_scroll_to_axis()
                                        .p_2()
                                        .text_xs()
                                        .whitespace_normal()
                                        .child(Self::soft_break_for_wrap(
                                            state.text.as_deref().unwrap_or(""),
                                        )),
                                ),
                        )
                        .into_any_element();
                }
                // 列表要占满剩余高度；变高虚拟列表只测量可见行，长行按宽度换行。
                let mut col = v_flex().w_full().h_full().min_h_0().px_3().py_2().gap_2();
                if let Some(enc) = &state.text_encoding {
                    let cap = if state.truncated {
                        format!("{enc}，仅显示开头部分")
                    } else {
                        enc.clone()
                    };
                    col = col.child(div().text_xs().text_color(tokens.text_tertiary).child(cap));
                }
                // 按行虚拟滚动：只渲染可见行，大文件不再整篇布局。
                // 每帧重建几万行会直接把滚动拖垮：按 (指针, 长度) 缓存，
                // 只有文本变了才重新切行。
                let src = state.text.as_deref().unwrap_or("");
                let key = (src.as_ptr() as usize, src.len());
                let lines: std::sync::Arc<Vec<SharedString>> =
                    match &self.preview_text_lines {
                        Some((p, n, cached)) if (*p, *n) == key => cached.clone(),
                        _ => {
                            let built = std::sync::Arc::new(
                                src.lines()
                                    .map(|l| SharedString::from(l.to_string()))
                                    .collect::<Vec<_>>(),
                            );
                            self.preview_text_lines = Some((key.0, key.1, built.clone()));
                            built
                        }
                    };
                let count = lines.len();
                // 变高列表：行宽/行高随换行变化，换文本时整体重置测量值。
                if self.preview_text_key != Some(key)
                    || self.preview_text_list.item_count() != count
                {
                    self.preview_text_key = Some(key);
                    self.preview_text_list
                        .reset_with_uniform_height(count, gpui::px(18.));
                }
                let text_tokens = tokens.clone();
                let list = gpui_kit::list(self.preview_text_list.clone(), move |ix, _w, _cx| {
                    let raw = lines.get(ix).map(|s| s.as_ref()).unwrap_or("");
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_sm()
                        .text_color(text_tokens.text_primary)
                        .child(Self::soft_break_for_wrap(raw))
                        .into_any_element()
                })
                .size_full()
                .min_h_0();
                let text_host = div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    // 右侧留出 12px 滚动条槽，文字不压在条下面。
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right(px(12.))
                            .bottom_0()
                            .child(list),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .right_0()
                            .bottom_0()
                            .w(px(12.))
                            // 实心底，别让正文从滚动条槽里透出来
                            .bg(tokens.surface)
                            .child(
                                Scrollbar::vertical(&self.preview_text_list)
                                    .viewport_from_layout()
                                    .mode(ScrollbarMode::Always)
                                    .styles(|styles| {
                                        styles
                                            .track(|style| style.bg(tokens.border_soft))
                                            .thumb(|style| style.bg(tokens.text_tertiary))
                                            .thumb_hover(|style| style.bg(tokens.text_secondary))
                                            .thumb_active(|style| style.bg(tokens.accent))
                                    }),
                            ),
                    );
                col.child(text_host).into_any_element()
            }
            PreviewKind::Archive => self.archive_view(state, tokens, cx),
            PreviewKind::Directory => {
                let parent = state.meta.as_ref().map(|m| m.path.clone());
                let mut col = v_flex().w_full().px_2().py_2().gap_1();
                let cap = if state.truncated {
                    format!(
                        "显示前 {} 项（共 {} 项）",
                        state.dir_entries.len(),
                        state.dir_total
                    )
                } else {
                    format!("{} 项", state.dir_total)
                };
                col = col.child(
                    div()
                        .px_1()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(cap),
                );
                for (i, entry) in state.dir_entries.iter().enumerate() {
                    let icon = if entry.is_dir {
                        IconName::Folder
                    } else {
                        IconName::File
                    };
                    let kind = if entry.is_dir { "文件夹" } else { "文件" };
                    let is_dir = entry.is_dir;
                    let name = entry.name.clone();
                    let parent = parent.clone();
                    let row_path = parent
                        .as_ref()
                        .map(|p| PathBuf::from(p).join(&entry.name));
                    let selected = row_path
                        .as_ref()
                        .zip(self.preview_dir_selected.as_ref())
                        .is_some_and(|(p, s)| p == PathBuf::from(s).as_path());
                    let mut row = h_flex()
                        .id(("preview-dir", i))
                        .w_full()
                        .h(px(24.))
                        .px_1()
                        .gap_2()
                        .items_center()
                        .rounded_md()
                        .cursor_pointer()
                        .occlude()
                        .when(selected, |row| row.bg(tokens.row_selected))
                        .when(!selected, |row| {
                            row.hover(|s| s.bg(tokens.row_selected.opacity(0.55)))
                        })
                        .child(
                            Icon::new(icon)
                                .w(px(13.))
                                .h(px(13.))
                                .text_color(tokens.text_secondary),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_sm()
                                .text_ellipsis()
                                .child(entry.name.clone()),
                        )
                        .child(div().text_xs().text_color(tokens.text_tertiary).child(kind));
                    if let Some(parent) = parent {
                        row = row.on_click(cx.listener(move |this, _, window, cx| {
                            let path = PathBuf::from(&parent).join(&name);
                            this.preview_dir_selected =
                                Some(path.to_string_lossy().into_owned());
                            if is_dir {
                                if this.quicklook {
                                    this.close_quicklook(cx);
                                }
                                this.workspace_navigate(path, ViewMode::Directory, None, true, cx);
                            } else {
                                this.open_quicklook_path(path, window, cx);
                            }
                        }));
                    }
                    col = col.child(row);
                }
                col.into_any_element()
            }
        }
    }

    /// 压缩包 Office 条目：复用面板的块模型（docx 块 / pptx 页 / xlsx 网格），
    /// 但使用条目自己的滚动句柄，不触碰右侧面板的文档/命中状态。
    fn render_archive_entry_layout(
        &mut self,
        layout: &crate::archive_entry::ArchiveEntryLayout,
        width: f32,
        tokens: FindxTokens,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::archive_entry::ArchiveEntryLayout as L;
        match layout {
            L::Markdown { doc, list } => {
                if list.item_count() != doc.blocks.len() {
                    list.reset_with_uniform_height(doc.blocks.len(), px(28.0));
                }
                let doc = doc.clone();
                let list_tokens = tokens.clone();
                let list_el = gpui_kit::list(list.clone(), move |ix, _w, _cx| {
                    div()
                        .w_full()
                        .min_w_0()
                        .child(crate::ui::rich_view::render_md_block(
                            doc.as_ref(),
                            ix,
                            &[],
                            &list_tokens,
                        ))
                        .into_any_element()
                })
                .size_full()
                .min_h_0();
                div()
                    .relative()
                    .size_full()
                    .min_h_0()
                    .min_w_0()
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .left(px(12.))
                            .bottom(px(0.))
                            .right(px(14.))
                            .child(list_el),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .right(px(0.))
                            .bottom(px(0.))
                            .w(px(12.))
                            .child(
                                Scrollbar::vertical(list)
                                    .viewport_from_layout()
                                    .mode(ScrollbarMode::Always)
                                    .styles(|styles| {
                                        styles
                                            .track(|style| style.bg(tokens.border_soft))
                                            .thumb(|style| style.bg(tokens.text_tertiary))
                                            .thumb_hover(|style| {
                                                style.bg(tokens.text_secondary)
                                            })
                                            .thumb_active(|style| style.bg(tokens.accent))
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            L::Docx { doc, list } => {
                if list.item_count() != doc.blocks.len() {
                    list.reset_with_uniform_height(
                        doc.blocks.len(),
                        px(doc.avg_block_height()),
                    );
                }
                let doc = doc.clone();
                let list_tokens = tokens.clone();
                let list_el = gpui_kit::list(list.clone(), move |ix, _w, _cx| {
                    div()
                        .w_full()
                        .min_w_0()
                        .child(crate::ui::rich_view::render_docx_block(
                            doc.as_ref(),
                            ix,
                            &[],
                            &list_tokens,
                        ))
                        .into_any_element()
                })
                .size_full()
                .min_h_0();
                div()
                    .relative()
                    .size_full()
                    .min_h_0()
                    .min_w_0()
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .left(px(12.))
                            .bottom(px(0.))
                            .right(px(14.))
                            .child(list_el),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .right(px(0.))
                            .bottom(px(0.))
                            .w(px(12.))
                            .child(
                                Scrollbar::vertical(list)
                                    .viewport_from_layout()
                                    .mode(ScrollbarMode::Always)
                                    .styles(|styles| {
                                        styles
                                            .track(|style| style.bg(tokens.border_soft))
                                            .thumb(|style| style.bg(tokens.text_tertiary))
                                            .thumb_hover(|style| {
                                                style.bg(tokens.text_secondary)
                                            })
                                            .thumb_active(|style| style.bg(tokens.accent))
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            L::Deck { deck, scroll } => {
                let count = xdoc_model::pptx::pptx_visible_slide_count(deck);
                if count == 0 {
                    return div()
                        .p_3()
                        .text_sm()
                        .text_color(tokens.text_tertiary)
                        .child("幻灯片为空")
                        .into_any_element();
                }
                let deck = deck.clone();
                let slide_tokens = tokens.clone();
                let slide_w = (width - 24.).max(120.);
                let list = gpui_kit::uniform_list(
                    "archive-entry-pptx-slides",
                    count,
                    move |range, _w, _cx| {
                        range
                            .map(|pos| {
                                crate::ui::rich_view::render_pptx_slide(
                                    &deck,
                                    pos,
                                    &[],
                                    slide_w,
                                    &slide_tokens,
                                )
                                .unwrap_or_else(|| div().into_any_element())
                            })
                            .collect::<Vec<_>>()
                    },
                )
                .track_scroll(scroll)
                .size_full()
                .min_h_0();
                div()
                    .relative()
                    .size_full()
                    .min_h_0()
                    .min_w_0()
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .left(px(0.))
                            .bottom(px(0.))
                            .right(px(14.))
                            .child(list),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .right(px(0.))
                            .bottom(px(0.))
                            .w(px(12.))
                            .child(
                                Scrollbar::vertical(scroll)
                                    .viewport_from_layout()
                                    .mode(ScrollbarMode::Always)
                                    .styles(|styles| {
                                        styles
                                            .track(|style| style.bg(tokens.border_soft))
                                            .thumb(|style| style.bg(tokens.text_tertiary))
                                            .thumb_hover(|style| {
                                                style.bg(tokens.text_secondary)
                                            })
                                            .thumb_active(|style| style.bg(tokens.accent))
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            L::Sheet {
                book,
                scroll,
                hscroll,
            } => {
                let Some(sheet) = book.sheets.get(book.focus_sheet) else {
                    return div()
                        .p_3()
                        .text_sm()
                        .text_color(tokens.text_tertiary)
                        .child("工作簿没有可显示的工作表")
                        .into_any_element();
                };
                let rows = sheet.rows.len();
                let mut note = if book.sheets.len() > 1 {
                    format!(
                        "工作表 {} / {}：{}",
                        book.focus_sheet + 1,
                        book.sheets.len(),
                        sheet.name
                    )
                } else {
                    format!("工作表：{}", sheet.name)
                };
                if rows < sheet.total_rows {
                    note.push_str(&format!(
                        " · 仅显示前 {rows} 行（共 {} 行）",
                        sheet.total_rows
                    ));
                }
                let grid = crate::ui::rich_view::render_sheet(
                    book,
                    &tokens,
                    None,
                    scroll,
                    hscroll,
                    &[],
                    None,
                    320.0,
                    None,
                );
                v_flex()
                    .w_full()
                    .h_full()
                    .min_h_0()
                    .gap_1()
                    .px_2()
                    .pt_1()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(note),
                    )
                    .child(div().flex_1().min_h_0().w_full().child(grid))
                    .into_any_element()
            }
        }
    }

    pub(crate) fn render_single_preview(&mut self, overlay: bool, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        // Space 浮层里的压缩包条目：只画条目内容，不画压缩包列表。
        if self.quicklook && self.archive_entry.is_some() {
            let width = self.actual_preview_width;
            return self.render_archive_entry_overlay(width, tokens, cx);
        }
        let wrap = self.session.read(cx).settings.preview_wrap;
        let header = match &self.preview.meta {
            Some(meta) => {
                let can_system = crate::preview_panel::system_supported(&meta.path);
                let preview_tags = self.tag_ui.row_tags(&meta.path);
                let entity = cx.entity();
                let on = self.system_preview;
                h_flex()
                    // 固定 56px 两行（文件名 / 元信息+标签）：行高和面板其它 44px 控件对齐，
                    // 又不至于把第二行挤到正文上去。
                    .h(px(56.))
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .px_3()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(tokens.border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .id("preview-filename")
                                    .role(gpui_kit::accesskit::Role::Label)
                                    .aria_label(meta.name.clone())
                                    .aria_description(meta.path.clone())
                                    .w_full()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_sm()
                                    .child(meta.name.clone()),
                            )
                            // 元信息与标签同一行：头部只占两条文字高度，不再为标签多开一行。
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .whitespace_nowrap()
                                            .text_xs()
                                            .text_color(tokens.text_secondary)
                                            .child(preview::format_meta_line(meta)),
                                    )
                                    .children(preview_tags.iter().map(|tag| {
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                div()
                                                    .w(px(6.))
                                                    .h(px(6.))
                                                    .rounded_full()
                                                    .bg(rgba((tag.color.rgb() << 8) | 0xff)),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(tokens.text_tertiary)
                                                    .child(tag.name.clone()),
                                            )
                                    })),
                            ),
                    )
                    // 系统版式入口固定在文件头右侧（只有支持的格式才出现）。
                    .when(can_system, |h| {
                        h.child(
                            Button::new("preview-system-toggle")
                                .ghost()
                                .label(if on { "内容视图" } else { "系统版式" })
                                .selected(on)
                                .h(px(22.))
                                .px_2()
                                .tooltip("系统版式由系统预览处理器渲染；离开即销毁并恢复亚克力")
                                .on_click(move |_, _, cx| {
                                    entity.update(cx, |this, cx| {
                                        this.toggle_system_preview(cx);
                                    });
                                }),
                        )
                    })
                    .into_any_element()
            }
            None => div().h(px(56.)).flex_shrink_0().into_any_element(),
        };

        let body: AnyElement = {
            let width = self.actual_preview_width;
            let state = std::mem::replace(&mut self.preview, PreviewState::empty());
            let body = self.render_preview_content(&state, None, width, true, cx);
            self.preview = state;
            body
        };

        // 浮层只要内容，不要面板的绝对定位、边框和头部。
        // 文本/图片/PDF/表格自带滚动；外层再套 overflow_y_scrollbar（Scrollable）
        // 会凭空冒出横向条（短 txt / 长 URL 尤其明显）。
        if overlay {
            let needs_outer_scroll = matches!(
                self.preview.kind,
                PreviewKind::Directory
                    | PreviewKind::Unsupported
                    | PreviewKind::Error
                    | PreviewKind::Empty
                    | PreviewKind::Loading
                    | PreviewKind::Media
            );
            return v_flex()
                .size_full()
                .min_h_0()
                .min_w_0()
                .child(
                    if needs_outer_scroll {
                        div()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .overflow_y_scrollbar()
                            .child(body)
                            .into_any_element()
                    } else {
                        div()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .overflow_hidden()
                            .child(body)
                            .into_any_element()
                    },
                )
                .into_any_element();
        }

        let scrollable_body = matches!(
            self.preview.kind,
            PreviewKind::Directory
                | PreviewKind::Unsupported
                | PreviewKind::Error
                | PreviewKind::Media
        ) && !self
            .preview
            .media
            .as_ref()
            .is_some_and(|info| info.video);

        // xlsx：命中上下文用专用表格布局（固定页签 + 自绘网格 + 双滚动条）。
        // 不能塞进 docx/md 的文本滚动容器：那会把「页签 + h_full 表格 + padding」
        // 当成滚动内容，凭空多出一条滚整块的外层滚动条，反而淹没表格自己的条。
        let sheet_preview = self.preview.meta.as_ref().is_some_and(|m| {
            std::path::Path::new(&m.path)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| {
                    matches!(
                        e.to_ascii_lowercase().as_str(),
                        "xlsx" | "xlsm" | "xls" | "csv" | "tsv"
                    )
                })
        });

        v_flex()
            .w(px(self.actual_preview_width))
            .h_full()
            .min_h_0()
            .flex_shrink_0()
            .overflow_hidden()
            // 浮层跟随设置里的窗口材质：纯色=实心，其余按“背景不透明度”透出。
            .bg(if self.quicklook {
                // 浮层自己铺材质色，面板本体透明，避免两层不透明面叠在一起。
                tokens.surface.opacity(0.0)
            } else {
                tokens.surface
            })
            .child(header)
            // 视图条：PDF 页码/缩放 放左边，「系统版式」开关固定右边。
            .when_some(self.render_view_bar(cx), |view, bar| view.child(bar))
            .child(if self.hit_text_active() {
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(
                        if self.content_loading
                            || (self.preview.pdf.is_none()
                                && matches!(self.preview.kind, PreviewKind::Loading)
                                && self.preview.meta.as_ref().is_some_and(|m| {
                                    m.path.to_ascii_lowercase().ends_with(".pdf")
                                }))
                        {
                            v_flex()
                                .size_full()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(tokens.text_tertiary)
                                        .child("正在加载预览…"),
                                )
                                .into_any_element()
                        } else if self.docx_doc.is_some() {
                            self.docx_list_view(tokens, cx)
                        } else if self.md_doc.is_some() {
                            self.md_list_view(tokens, cx)
                        } else if self.preview.pdf.is_some() {
                            // PDF：命中上下文里也显示真文档页面 + 命中黄框，
                            // 而不是退化成纯文本流。
                            let state =
                                std::mem::replace(&mut self.preview, PreviewState::empty());
                            let view = self.pdf_page_view(&state, true, tokens, cx);
                            self.preview = state;
                            div()
                                .flex_1()
                                .min_h_0()
                                .min_w_0()
                                .child(view)
                                .into_any_element()
                        } else if sheet_preview && self.sheet_book.is_some() {
                            // xlsx：专用表格布局。页签固定，网格自带横/纵滚动条，
                            // 不再经过 #hit-text-scroll（避免外层假滚动条）。
                            let words = self.hit_words(cx);
                            // 选中格浮层由 render_sheet 直接挂在行内（位置天然对齐），
                            // 这里只给关闭回调和可用高度。
                            let popup_close: Option<
                                std::rc::Rc<dyn Fn(&mut gpui_kit::App)>,
                            > = {
                                let entity = cx.entity();
                                Some(std::rc::Rc::new(move |cx: &mut gpui_kit::App| {
                                    entity.update(cx, |this, cx| {
                                        this.sheet_selected = None;
                                        cx.notify();
                                    });
                                }))
                            };
                            let popup_max_h = (self
                                .sheet_hscroll
                                .bounds()
                                .size
                                .height
                                .as_f32()
                                - 24.0
                                - 30.0)
                                .clamp(140.0, 520.0);
                            // 直接点单元格 → 选中该格（显示高亮 + 展开浮层）。
                            let on_select_cell: Option<
                                std::rc::Rc<
                                    dyn Fn(usize, usize, &mut gpui_kit::Window, &mut gpui_kit::App),
                                >,
                            > = {
                                let entity = cx.entity();
                                Some(std::rc::Rc::new(move |r, c, window, cx| {
                                    // 正在拖选单元格文字时不弹格浮层，让选区保持可见、可复制。
                                    if gpui_kit::base::TextSelection::has_selection(window, cx) {
                                        return;
                                    }
                                    entity.update(cx, |this, cx| {
                                        this.sheet_selected = Some((r, c));
                                        this.sheet_scroll_to = None;
                                        cx.notify();
                                    });
                                }))
                            };
                            let book = self.sheet_book.as_ref().expect("checked is_some");
                            v_flex()
                                .flex_1()
                                .min_h_0()
                                .min_w_0()
                                .child(
                                    div()
                                        .w_full()
                                        .flex_shrink_0()
                                        .px_2()
                                        .pt_2()
                                        .child(self.sheet_tabs_bar(cx)),
                                )
                                .child(
                                    v_flex()
                                        .id("xlsx-grid-host")
                                        .relative()
                                        .w_full()
                                        .flex_1()
                                        .min_h_0()
                                        .min_w_0()
                                        // 行号列的固定是「渲染时按 -hx 补偿」实现的：
                                        // 拖横向滚动条时 GPUI 不会重跑 render，这里在
                                        // 鼠标移动/滚轮时检测偏移变化并主动重绘。
                                        .on_mouse_move(cx.listener(|this, _, _, cx| {
                                            let max = this
                                                .sheet_hscroll
                                                .max_offset()
                                                .x
                                                .as_f32()
                                                .max(0.0);
                                            let hx = this
                                                .sheet_hscroll
                                                .offset()
                                                .x
                                                .as_f32()
                                                .clamp(-max, 0.0);
                                            if (hx - this.sheet_hx_seen).abs() > 0.5 {
                                                this.sheet_hx_seen = hx;
                                                cx.notify();
                                            }
                                        }))
                                        .on_scroll_wheel(cx.listener(|this, _, _, cx| {
                                            let max = this
                                                .sheet_hscroll
                                                .max_offset()
                                                .x
                                                .as_f32()
                                                .max(0.0);
                                            let hx = this
                                                .sheet_hscroll
                                                .offset()
                                                .x
                                                .as_f32()
                                                .clamp(-max, 0.0);
                                            if (hx - this.sheet_hx_seen).abs() > 0.5 {
                                                this.sheet_hx_seen = hx;
                                                cx.notify();
                                            }
                                        }))
                                        .child(crate::ui::rich_view::render_sheet(
                                            book,
                                            &tokens,
                                            self.sheet_selected,
                                            &self.sheet_scroll,
                                            &self.sheet_hscroll,
                                            &words,
                                            popup_close,
                                            popup_max_h,
                                            on_select_cell,
                                        )),
                                )
                                .into_any_element()
                        } else if self.deck.is_some() {
                            self.deck_list_view(tokens.clone(), cx)
                        } else if self.full_text.len() > 256 * 1024
                            && self.text_lines.len() > 1
                        {
                            // 大文本：虚拟滚动，只渲染可见行。
                            self.virtual_text_view(tokens)
                        } else {
                        div()
                            .relative()
                            .flex_1()
                            .w_full()
                            .min_h_0()
                            .min_w_0()
                            .child(
                                div()
                            .id("hit-text-scroll")
                            .w_full()
                            .h_full()
                            .min_w_0()
                            .track_scroll(&self.hit_scroll)
                            // 必须用原生 overflow_y_scroll：gpui-component 的
                            // overflow_y_scrollbar() 返回 Scrollable，它在 render 里
                            // 自建 scroll_handle，会完全忽略 track_scroll 的句柄
                            // （这是此前 set_offset/scroll_to_item 全部无效的根因）。
                            .overflow_y_scroll()
                            // 换行开：禁横滚，避免短 txt / 长 URL 假横条；
                            // 换行关：才允许长代码行横向滚动。
                            .when(wrap, |d| d.overflow_x_hidden().restrict_scroll_to_axis())
                            .when(!wrap, |d| d.overflow_x_scroll())
                            .px_3()
                            .py_2()
                            .text_sm()
                            // 每个块一个子元素：ScrollHandle::scroll_to_item(块号) 才能定位。
                            .children(if let Some(doc) = self.docx_doc.as_ref() {
                                // docx：纯 Rust 自绘真版式（标题/段落/粗体/表格/命中高亮）。
                                crate::ui::rich_view::render_docx(
                                    doc,
                                    &self.docx_hits,
                                    self.docx_focus,
                                    &tokens,
                                )
                            } else if let Some(doc) = self.md_doc.as_ref() {
                                // md：pulldown-cmark 块模型自绘（标题/段落/列表/表格/代码）。
                                crate::ui::rich_view::render_md(doc, &self.md_hits, &tokens)
                            } else if let Some(deck) = self.deck.as_ref() {
                                // pptx：与空格/剪贴板/资源管理器预览共用 xdoc-gpui 版式渲染。
                                crate::ui::rich_view::render_pptx_deck(
                                    deck,
                                    &self.deck_hits,
                                    (self.actual_preview_width - 24.).max(120.),
                                    &tokens,
                                )
                            } else {
                                // 未解析完成或解析失败：回退纯文本列（渐进态）。
                                let (plain, ranges) = self.hit_text_and_ranges();
                                if plain.trim().is_empty() {
                                    vec![div()
                                        .text_sm()
                                        .text_color(tokens.text_tertiary)
                                        .child(match self.deck_error.as_deref() {
                                            Some(err) => format!("无法预览：{err}"),
                                            None => "正在加载命中上下文…".to_string(),
                                        })
                                        .into_any_element()]
                                } else {
                                    // 按行切块渲染：ScrollHandle::scroll_to_top_of_item(块号)
                                    // 才能跳转（整段 StyledText 只有一个子元素，点了没反应）。
                                    let blocks = Self::text_blocks(&plain);
                                    // 不换行：按最长行估算内容宽度，横向滚动才有 range。
                                    let content_w = if wrap {
                                        0.0
                                    } else {
                                        plain
                                            .lines()
                                            .map(|l| {
                                                let units: usize = l
                                                    .chars()
                                                    .map(|c| if c.is_ascii() { 1 } else { 2 })
                                                    .sum();
                                                units as f32 * 7.6 + 16.0
                                            })
                                            .fold(self.actual_preview_width, f32::max)
                                    };
                                    let mut els: Vec<AnyElement> =
                                        Vec::with_capacity(blocks.len());
                                    for (a, b) in blocks {
                                        let seg = &plain[a..b];
                                        let rel: Vec<std::ops::Range<usize>> = ranges
                                            .iter()
                                            .filter_map(|r| {
                                                let s = r.start.max(a).checked_sub(a)?;
                                                let e = r.end.min(b).checked_sub(a)?;
                                                (s < e).then_some(s..e)
                                            })
                                            .collect();
                                        if seg.trim().is_empty() {
                                            els.push(div().h(px(6.)).into_any_element());
                                        } else if wrap {
                                            // 换行：长 URL 插入零宽断点；有高亮时不插断点以免区间错位。
                                            let display = if rel.is_empty() {
                                                Self::soft_break_for_wrap(seg)
                                            } else {
                                                seg.to_string()
                                            };
                                            els.push(
                                                div()
                                                    .w_full()
                                                    .min_w_0()
                                                    .whitespace_normal()
                                                    .child(
                                                        StyledText::new(display).with_highlights(
                                                            rel.into_iter().map(|range| {
                                                                (
                                                                    range,
                                                                    HighlightStyle {
                                                                        color: Some(tokens.hit_fg),
                                                                        background_color: Some(
                                                                            tokens.hit_bg,
                                                                        ),
                                                                        ..Default::default()
                                                                    },
                                                                )
                                                            }),
                                                        ),
                                                    )
                                                    .into_any_element(),
                                            );
                                        } else {
                                            els.push(
                                                div()
                                                    .w(px(content_w))
                                                    .whitespace_nowrap()
                                                    .child(
                                                        StyledText::new(seg.to_string())
                                                            .with_highlights(rel.into_iter().map(
                                                                |range| {
                                                                    (
                                                                        range,
                                                                        HighlightStyle {
                                                                            color: Some(
                                                                                tokens.hit_fg,
                                                                            ),
                                                                            background_color:
                                                                                Some(tokens.hit_bg),
                                                                            ..Default::default()
                                                                        },
                                                                    )
                                                                },
                                                            )),
                                                    )
                                                    .into_any_element(),
                                            );
                                        }
                                    }
                                    els
                                }
                            })
                            )
                            // 滚动条放在滚动容器的**兄弟**层：绝对定位覆盖在视口上，
                            // 不会随内容滚走，也不会被 overflow 裁剪。
                            .child(
                                div().absolute().inset_0().child(
                                    Scrollbar::vertical(&self.hit_scroll)
                                        .viewport_from_layout()
                                        .mode(ScrollbarMode::Always)
                                        .styles(|styles| {
                                            styles
                                                .track(|style| style.bg(tokens.border_soft))
                                                .thumb(|style| style.bg(tokens.text_tertiary))
                                                .thumb_hover(|style| style.bg(tokens.text_secondary))
                                                .thumb_active(|style| style.bg(tokens.accent))
                                        }),
                                ),
                            )
                            .when(!wrap, |d| {
                                d.child(
                                    div().absolute().inset_0().child(
                                        Scrollbar::horizontal(&self.hit_scroll)
                                            .viewport_from_layout()
                                            // 短文本不常驻横条；真有溢出才出现。
                                            .mode(ScrollbarMode::Scrolling)
                                            .styles(|styles| {
                                                styles
                                                    .track(|style| style.bg(tokens.border_soft))
                                                    .thumb(|style| {
                                                        style.bg(tokens.text_tertiary)
                                                    })
                                                    .thumb_hover(|style| {
                                                        style.bg(tokens.text_secondary)
                                                    })
                                                    .thumb_active(|style| {
                                                        style.bg(tokens.accent)
                                                    })
                                            }),
                                    ),
                                )
                            })
                            .into_any_element()
                        },
                    )
                    .when(self.hit_ctx_available(cx), |v| v.child(
                        div()
                            .id("hit-split-divider")
                            .w_full()
                            .h(px(6.))
                            .flex_shrink_0()
                            .bg(tokens.border)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                    this.split_drag = Some((
                                        event.position.y.as_f32(),
                                        this.match_list_h,
                                    ));
                                    cx.notify();
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.split_drag = None;
                                    cx.notify();
                                }),
                            ),
                    )
.child(
                        v_flex()
                            .w_full()
                            .flex_shrink_0()
                            .h(px(self.match_list_h))
                            .overflow_hidden()
                            .border_t_1()
                            .border_color(tokens.border_soft)
                            .child(self.snippet_pager(cx))
                            .child(if self.snippet_list_open {
                                // 虚拟列表自带上/下与横向常显滚动条，这里只给高度。
                                div()
                                    .w_full()
                                    .flex_1()
                                    .min_h_0()
                                    .min_w_0()
                                    .child(self.snippet_list_view(cx))
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }),
                    ))

                    .on_mouse_move(cx.listener(
                        |this, event: &MouseMoveEvent, _, cx| {
                            if let Some((start_y, start_h)) = this.split_drag {
                                let h = (start_h + (event.position.y.as_f32() - start_y))
                                    .clamp(80.0, 600.0);
                                if (h - this.match_list_h).abs() > 0.5 {
                                    this.match_list_h = h;
                                    cx.notify();
                                }
                            }
                        },
                    ))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            if this.split_drag.take().is_some() {
                                cx.notify();
                            }
                        }),
                    )
                    .into_any_element()
            } else if self.preview.pdf.is_some() {
                // PDF 连续页流自带虚拟列表滚动（含滚动条），不能再套外层滚动容器。
                v_flex()
                    .id("pdf-page-flow")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(body)
                    .into_any_element()
            } else if scrollable_body {
                div()
                    .id("preview-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(body)
                    .into_any_element()
            } else {
                div()
                    .id("preview-body")
                    .flex_1()
                    .min_h_0()
                    .child(body)
                    .into_any_element()
            })
            .into_any_element()
    }
}
