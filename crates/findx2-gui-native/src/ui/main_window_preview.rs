//! 预览状态机与内容模型：文本/表格/幻灯片/PDF/图片的取数、命中定位、滚动与分页。
//!
//! 从 `main_window.rs` 拆出（2657 行）。这一组只依赖 `MainWindow` 的 preview/archive
//! 相关字段与 `crate::preview`，与搜索、表格、侧栏互不依赖。
//!
//! 拆法沿用同目录既有范式（`workspace_navigation.rs`）：`use super::*` + `impl MainWindow`，
//! 私有字段在同一 crate 的模块树内可见。

use super::*;

impl MainWindow {
    pub(crate) fn freeze_preview(&mut self) {
        self.preview_cancel.store(true, std::sync::atomic::Ordering::Release);
        self.preview_gen = self.preview_gen.wrapping_add(1);
        self._preview_task = None;
        self._media_play_task = None;
        self.stop_in_app_audio();
        #[cfg(windows)]
        if let Some(client) = &self.preview.native { client.surface.set_interactive(false); }
    }
    pub(crate) fn preview_is_current(&self) -> bool {
        self.preview_state_is_current(&self.preview)
    }

    fn preview_state_is_current(&self, state: &PreviewState) -> bool {
        self.file_scope_current() && !self.identity_pending
            && state.generation == self.preview_gen
            && state.meta.as_ref().is_some_and(|meta| {
                self.active_workspace_hit().map(|h| h.path).or_else(|| self.preview_file.clone())
                    .is_some_and(|path| path == meta.path)
            })
    }
    /// 是否「全文检索」上下文：模式是全文/混合，或查询串显式含 content:/utf8content:。
    /// 全文检索时命中上下文 tab 应立即出现，不等全文异步返回。
    pub(crate) fn is_content_query(&self, cx: &mut Context<Self>) -> bool {
        if self.effective_content_mode(cx) != ContentDefaultMode::Name {
            return true;
        }
        let q = self.current_query(cx).to_ascii_lowercase();
        q.contains("content:") || q.contains("utf8content:")
    }

    /// 只取查询串里的内容表达式（`content:…` / `utf8content:…`），去掉 `glob:0`、
    /// `case:1`、`sort:…` 等修饰符。
    ///
    /// service 的 `ContentFullText` / `ContentPdfHitPages` / `ContentSnippets*` 只认内容
    /// 表达式：带 `glob:0 ` 前缀时它把这些 token 当普通词解析，回包就是空文本 / 空页
    /// （实测现象：PDF 命中列表整块空白、全文取回 len=0）。
    pub(crate) fn content_query_only(&self, cx: &App) -> Option<String> {
        let raw = self.search.read(cx).value().to_string();
        let q = search_logic::apply_content_mode(&raw, self.effective_content_mode(cx));
        let low = q.to_ascii_lowercase();
        let (start, head) = match (low.find("utf8content:"), low.find("content:")) {
            (Some(i), _) => (i, "utf8content:"),
            (None, Some(i)) => (i, "content:"),
            (None, None) => return None,
        };
        let body = q.get(start + head.len()..)?.trim();
        if body.is_empty() {
            return None;
        }
        Some(format!("{head}{body}"))
    }

    /// 命中上下文是否可用（与是否已有异步结果无关）：
    /// 全文检索 + 选中非目录文件。tab 显示与激活态都用这个口径。
    pub(crate) fn hit_ctx_available(&self, cx: &mut Context<Self>) -> bool {
        // 新的 UI 骨架：命中栏/列表只由「内容检索 + 确实有命中」决定。
        if !self.is_content_query(cx) {
            return false;
        }
        if self.hit_count() == 0 && self.snippet_total == 0 {
            return false;
        }
        match self.active_workspace_hit() {
            Some(h) => !h.is_directory,
            None => false,
        }
    }

    /// 命中上下文文本列是否激活：只要该 tab 处于打开态就渲染区域
    /// （内容未到先显示占位，避免"过一会才冒出来"的跳变）。
    /// 音视频没有全文，占位会把封面和播放器盖住。
    pub(crate) fn hit_text_active(&self) -> bool {
        if self
            .preview
            .meta
            .as_ref()
            .is_some_and(|meta| preview::is_media_path(&meta.path))
            || self
                .quicklook_path
                .as_deref()
                .is_some_and(preview::is_media_path)
        {
            return false;
        }
        self.preview_snippet_view
    }

    /// 命中上下文文本列内容：全文优先（spans 为字节区间），
    /// 全文未到/超大回退时用摘要窗（`<b>` 标记解析成区间）。
    pub(crate) fn hit_text_and_ranges(&self) -> (String, Vec<std::ops::Range<usize>>) {
        // 大文件全文只传前 256KB：若命中点不在这段里，spans 为空，
        // 此时必须回退摘要窗，否则预览永远停在文件开头、点了也不跳。
        if !self.full_text.is_empty() && !self.full_spans.is_empty() {
            let t = &self.full_text;
            let ranges: Vec<std::ops::Range<usize>> = self
                .full_spans
                .iter()
                .filter_map(|&[a, b]| {
                    let b = b.min(t.len());
                    let a = a.min(b);
                    t.get(a..b).map(|_| a..b)
                })
                .collect();
            (t.clone(), ranges)
        } else if let Some(t) = self.preview.text.as_ref().filter(|t| !t.trim().is_empty()) {
            // 标题搜索 / 文件浏览：没有全文命中，直接展示抽取出来的正文。
            (t.clone(), Vec::new())
        } else if !self.full_text.is_empty() {
            (self.full_text.clone(), Vec::new())
        } else {
            search_logic::snippet_plain_and_ranges(&self.preview_snippet)
        }
    }



    pub(crate) fn pause_preview(&mut self) {
        self.preview_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        self.preview_gen = self.preview_gen.wrapping_add(1);
        self._preview_task = None;
        self._media_play_task = None;
        self.stop_in_app_audio();
        self.preview = PreviewState::empty();
    }

    /// 当前预览目标路径（搜索模式以选中行为准，其余以打开的预览文件为准）。
    /// 不能用 `preview.meta`：切换目标后它要等新预览加载完成才更新。
    fn selected_preview_path(&self) -> Option<String> {
        if self.workspace.mode == ViewMode::Search {
            self.active_workspace_hit().map(|h| h.path)
        } else {
            self.preview_file
                .clone()
                .or_else(|| self.preview.meta.as_ref().map(|m| m.path.clone()))
        }
    }

    /// 切换文件后，等该类型的命中模型就绪 → 自动定位第一个命中。
    pub(crate) fn maybe_auto_first_hit(&mut self, cx: &mut Context<Self>) {
        if !self.auto_first_pending {
            return;
        }
        // 就绪判断必须按**当前文件的类型**来做：旧模型（比如刚切走的 xlsx）
        // 还在内存里时不能算“就绪”，否则 pending 会被它消费掉，新文件到了反而没跳。
        let ext = self
            .selected_preview_path()
            .and_then(|p| {
                std::path::Path::new(&p)
                    .extension()
                    .map(|e| e.to_ascii_lowercase())
            })
            .and_then(|e| e.to_str().map(|s| s.to_string()))
            .unwrap_or_default();
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[auto?] ext={ext} pdf={} spans={} selected={:?}",
                self.preview.pdf.is_some(),
                self.full_spans.len(),
                self.selected
            );
        }
        if ext == "pdf" && self.preview.pdf.is_some() {
            {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "[auto] pdf ext={ext} spans={} pending={}",
                    self.full_spans.len(),
                    self.auto_first_pending
                );
            }
            if self.full_spans.is_empty() {
                return;
            }
            let Some(hit) = self.active_workspace_hit() else {
                return;
            };
            // 先跳再清 pending：goto_pdf_hit 在位图未就绪时会直接返回，
            // 若先清 pending，位图晚到后就再也不会跳了（实测的竞态）。
            self.auto_first_pending = false;
            // 用搜索命中的窗口（PDF 的一条命中可能落在很后面的窗口/页）。
            self.goto_pdf_hit(hit.entry_idx, hit.snippet_window, cx);
            return;
        }
        let (ready, has_hits) = match ext.as_str() {
            // .doc 与 .docx 共用同一套块模型/命中。
            "docx" | "doc" => (self.docx_doc.is_some(), !self.docx_hits.is_empty()),
            "md" | "markdown" => (self.md_doc.is_some(), !self.md_hits.is_empty()),
            "pptx" | "ppt" => (self.deck.is_some(), !self.deck_hits.is_empty()),
            "xlsx" | "xlsm" | "xls" => (
                self.sheet_book.is_some(),
                self.sheet_book
                    .as_ref()
                    .is_some_and(|b| b.sheets.iter().any(|s| !s.hits.is_empty())),
            ),
            _ => (
                !self.full_text.is_empty() || !self.full_spans.is_empty(),
                !self.full_spans.is_empty() && self.preview.pdf.is_none(),
            ),
        };
        if !ready {
            return;
        }
        self.auto_first_pending = false;
        if !has_hits {
            return;
        }
        // xlsx：选中第一个命中单元格（纵向 + 横向一起定位）。
        if matches!(ext.as_str(), "xlsx" | "xlsm" | "xls") {
            if let Some((si, r, c)) = self.sheet_hit_at(0) {
                self.goto_sheet_cell(si, r, c);
            }
            return;
        }
        self.snippet_window = 0;
        // uniform_list 的 scroll_to_item 会延迟到下次布局；docx 走 docx_focus
        // 渲染窗口；两者都能在数据写入后立即调用。
        self.scroll_to_hit(0);
        cx.notify();
    }

    /// 大文本虚拟滚动快照：行索引 + spans + 内容宽度（只在全文更新时算一次）。
    fn rebuild_text_view(&mut self) {
        let mut lines: Vec<(usize, usize)> = Vec::new();
        let mut start = 0usize;
        // 内容宽度只按真实行宽累计；不要用面板宽度做下限，否则短文本也会
        // 比视口宽几个像素，硬逼出横向滚动条。
        let mut width = 0.0f32;
        let mut units = 0usize;
        for (i, ch) in self.full_text.char_indices() {
            if ch == '\n' {
                let end = i + 1;
                lines.push((start, end));
                width = width.max(units as f32 * 7.6 + 16.0);
                units = 0;
                start = end;
            } else {
                units += if ch.is_ascii() { 1 } else { 2 };
            }
        }
        if start < self.full_text.len() {
            lines.push((start, self.full_text.len()));
            width = width.max(units as f32 * 7.6 + 16.0);
        }
        let spans: Vec<std::ops::Range<usize>> =
            self.full_spans.iter().map(|&[a, b]| a..b).collect();
        self.text_arc = std::sync::Arc::new(self.full_text.clone());
        self.text_lines = std::sync::Arc::new(lines);
        self.text_spans = std::sync::Arc::new(spans);
        self.text_content_w = width;
    }

    /// 大文本渲染：uniform_list 只画可见行，纵向/横向都是原生滚动。
    pub(crate) fn virtual_text_view(&self, tokens: FindxTokens) -> AnyElement {
        let lines = self.text_lines.clone();
        let spans = self.text_spans.clone();
        let text = self.text_arc.clone();
        let content_w = self.text_content_w;
        let line_count = lines.len();
        let tokens_copy = tokens;
        let processor = move |range: std::ops::Range<usize>,
                              _window: &mut gpui_kit::Window,
                              _cx: &mut gpui_kit::App|
              -> Vec<AnyElement> {
            let mut out: Vec<AnyElement> = Vec::with_capacity(range.len());
            for i in range {
                let Some(&(a, b)) = lines.get(i) else {
                    continue;
                };
                let raw = &text[a..b];
                let line = raw.strip_suffix('\n').unwrap_or(raw);
                let idx = spans.partition_point(|s| s.end <= a);
                let mut rel: Vec<std::ops::Range<usize>> = Vec::new();
                for s in spans[idx..].iter() {
                    if s.start >= b {
                        break;
                    }
                    let x = s.start.max(a) - a;
                    let y = s.end.min(b) - a;
                    if x < y {
                        rel.push(x..y);
                    }
                }
                out.push(
                    div()
                        .w(px(content_w.max(1.0)))
                        .h(px(18.0))
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(px(13.0))
                        .line_height(px(18.0))
                        .child(
                            StyledText::new(line.to_string()).with_highlights(rel.into_iter().map(
                                |range| {
                                    (
                                        range,
                                        HighlightStyle {
                                            color: Some(tokens_copy.hit_fg),
                                            background_color: Some(tokens_copy.hit_bg),
                                            ..Default::default()
                                        },
                                    )
                                },
                            )),
                        )
                        .into_any_element(),
                );
            }
            out
        };
        // 只有真比面板宽才开横向滚动；短文本走满宽换行，彻底去掉假横条。
        let panel_w = (self.actual_preview_width - 40.0).max(120.0);
        let needs_hscroll = content_w > panel_w + 1.0;
        let line_w = if needs_hscroll {
            content_w.max(1.0)
        } else {
            panel_w
        };
        let list = gpui_kit::uniform_list("hit-text-lines", line_count, processor)
            .track_scroll(&self.text_scroll)
            .w_full()
            .flex_1()
            .min_h_0();
        let body = if needs_hscroll {
            div()
                .id("hit-text-hscroll")
                .size_full()
                .track_scroll(&self.text_hscroll)
                .overflow_x_scroll()
                .restrict_scroll_to_axis()
                .child(
                    v_flex()
                        .w(px(line_w))
                        .h_full()
                        .min_h_0()
                        .child(list),
                )
                .into_any_element()
        } else {
            v_flex()
                .size_full()
                .min_h_0()
                .min_w_0()
                .child(list)
                .into_any_element()
        };
        let mut root = div().relative().w_full().h_full().min_h_0().min_w_0().child(body);
        if needs_hscroll {
            root = root.child(
                div()
                    .absolute()
                    .left(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .h(px(14.))
                    .child(
                        Scrollbar::horizontal(&self.text_hscroll)
                            .viewport_from_layout()
                            .mode(ScrollbarMode::Scrolling)
                            .styles(|styles| {
                                styles
                                    .track(|style| style.bg(tokens.border_soft))
                                    .thumb(|style| style.bg(tokens.text_tertiary))
                                    .thumb_hover(|style| style.bg(tokens.text_secondary))
                                    .thumb_active(|style| style.bg(tokens.accent))
                            }),
                    ),
            );
        }
        root.child(
            div()
                .absolute()
                .top(px(0.))
                .right(px(0.))
                .bottom(px(if needs_hscroll { 14. } else { 0. }))
                .w(px(14.))
                .child(
                    Scrollbar::vertical(&self.text_scroll)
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
        .into_any_element()
    }

    /// 当前文档的命中总数（列表 / 翻页 / 边界判断同一口径）。
    fn hit_count(&self) -> usize {
        if self.docx_doc.is_some() && !self.docx_hits.is_empty() {
            self.docx_hits.len()
        } else if self
            .sheet_book
            .as_ref()
            .is_some_and(|b| b.sheets.iter().any(|s| !s.hits.is_empty()))
        {
            self.sheet_book
                .as_ref()
                .map(|b| b.sheets.iter().map(|s| s.hits.len()).sum())
                .unwrap_or(0)
        } else if self.md_doc.is_some() && !self.md_hits.is_empty() {
            self.md_hits.len()
        } else if self.deck.is_some() && !self.deck_hits.is_empty() {
            self.deck_hits.len()
        } else if !self.full_spans.is_empty()
            && self.docx_doc.is_none()
            && self.md_doc.is_none()
            && self.deck.is_none()
            && self.sheet_book.is_none()
        {
            self.full_spans.len()
        } else if let Some(n) = self.pdf_hit_page_count() {
            // PDF：全文回包还没到（或超大文件服务端只回前 256KB、没有 spans）时，
            // 用 service 算好的命中页数兜底，命中列表/翻页不会因全文迟到而消失。
            n
        } else if self.content_empty {
            // 服务端已明确「没有可用正文」：别再拿搜索回包的旧 snippet_total 当命中数，
            // 否则会出现「翻页器 1/1 但列表空」的自相矛盾（WPS 缓存副本就是这样）。
            0
        } else {
            self.snippet_total as usize
        }
    }

    /// 当前 PDF 的命中页数（entry/查询代次都对得上才算数）。
    fn pdf_hit_page_count(&self) -> Option<usize> {
        let (entry_idx, pages_gen, pages) = self.pdf_hit_pages.as_ref()?;
        if *pages_gen != self.search_gen {
            return None;
        }
        let cur = self.active_workspace_hit()?.entry_idx;
        if *entry_idx != cur || pages.is_empty() {
            return None;
        }
        Some(pages.len())
    }

    pub(crate) fn snippet_pager(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        let cur = self.snippet_window;
        let wrap = self.session.read(cx).settings.preview_wrap;
        let virtual_text = self.full_text.len() > 256 * 1024 && !self.text_lines.is_empty();
        // 命中数以侧模型为准（与列表/高亮同源）。
        let docx_mode = self.docx_doc.is_some() && !self.docx_hits.is_empty();
        let sheet_mode = self
            .sheet_book
            .as_ref()
            .is_some_and(|b| b.sheets.iter().any(|s| !s.hits.is_empty()));
        let total = self.hit_count();
        let label = if total > 0 {
            format!("{}/{}", cur + 1, total)
        } else if self.list_rows.is_empty() {
            // 一条正文命中都拿不到：不显示 "1"，否则和下面「空态说明」互相打脸。
            "0".to_string()
        } else {
            format!("{}", cur + 1)
        };
        h_flex()
            .items_center()
            .gap_1()
            .flex_shrink_0()
            .child(
                Button::new("snippet-prev")
                    .ghost()
                    .label("上一个")
                    .disabled(cur == 0)
                    .h(px(22.))
                    .px_2()
                    .tooltip("上一个匹配处")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let Some(entry_idx) =
                            this.active_workspace_hit().map(|h| h.entry_idx)
                        else {
                            return;
                        };
                        if this.snippet_window == 0 {
                            return;
                        }
                        let w = this.snippet_window - 1;
                        this.preview_snippet_lock = true;
                        if this.sheet_book.is_some() {
                            this.snippet_window = w;
                            if let Some((si, r, c)) = this.sheet_hit_at(w) {
                                this.goto_sheet_cell(si, r, c);
                            }
                        } else if this.preview.pdf.is_some() {
                            // PDF：跳到该命中所在页（页内全部命中高亮）。
                            this.goto_pdf_hit(entry_idx, w, cx);
                        } else if this.docx_doc.is_some()
                            || this.md_doc.is_some()
                            || this.deck.is_some()
                            || !this.full_spans.is_empty()
                        {
                            this.snippet_window = w;
                            this.scroll_to_hit(w);
                        } else {
                            this.fetch_snippet_window(entry_idx, w, true, cx);
                            this.scroll_to_hit(w);
                        }
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .child(label),
            )
            .child(
                Button::new("snippet-next")
                    .ghost()
                    .label("下一个")
                    .disabled(total > 0 && cur + 1 >= total)
                    .h(px(22.))
                    .px_2()
                    .tooltip("下一个匹配处")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let Some(entry_idx) =
                            this.active_workspace_hit().map(|h| h.entry_idx)
                        else {
                            return;
                        };
                        let total = this.hit_count();
                        if total > 0 && this.snippet_window + 1 >= total {
                            return;
                        }
                        let w = this.snippet_window + 1;
                        this.preview_snippet_lock = true;
                        if this.sheet_book.is_some() {
                            this.snippet_window = w;
                            if let Some((si, r, c)) = this.sheet_hit_at(w) {
                                this.goto_sheet_cell(si, r, c);
                            }
                        } else if this.preview.pdf.is_some() {
                            // PDF：跳到该命中所在页（页内全部命中高亮）。
                            this.goto_pdf_hit(entry_idx, w, cx);
                        } else if this.docx_doc.is_some()
                            || this.md_doc.is_some()
                            || this.deck.is_some()
                            || !this.full_spans.is_empty()
                        {
                            this.snippet_window = w;
                            this.scroll_to_hit(w);
                        } else {
                            this.fetch_snippet_window(entry_idx, w, true, cx);
                            this.scroll_to_hit(w);
                        }
                        cx.notify();
                    })),
            )
            .when(total > 1, |row| {
                let list_label = if self.snippet_list_loading {
                    SharedString::from("拉取中…")
                } else {
                    SharedString::from(format!("全部{total}处"))
                };
                row.child(
                    Button::new("snippet-list")
                        .ghost()
                        .label(list_label)
                        .disabled(self.snippet_list_loading)
                        .h(px(22.))
                        .px_2()
                        .tooltip("展开全部命中列表，并回到第一处")
                        .on_click(cx.listener(|this, _, _, cx| {
                            // 不再支持“收起”（收起没有实际意义）：点击只保证列表
                            // 展开并回到第一处。
                            if !this.snippet_list_open {
                                this.snippet_list_open = true;
                            }
                            this.list_vscroll
                                .scroll_to_item(0, gpui_kit::ScrollStrategy::Top);
                            if !this.snippet_list.is_empty() {
                                cx.notify();
                                return;
                            }
                            let Some(entry_idx) =
                                this.active_workspace_hit().map(|h| h.entry_idx)
                            else {
                                cx.notify();
                                return;
                            };
                            this.fetch_snippet_list(entry_idx, cx);
                        })),
                )
            })
            .child(div().flex_1())
            .child(
                Button::new("preview-wrap-toggle")
                    .ghost()
                    .h(px(22.))
                    .px_2()
                    .label(if virtual_text {
                        "自动换行: 大文件虚拟滚动"
                    } else if wrap {
                        "自动换行: 开"
                    } else {
                        "自动换行: 关"
                    })
                    .disabled(virtual_text)
                    .tooltip("大文件使用虚拟滚动（不换行），横向滚动查看长行")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let new = !this.session.read(cx).settings.preview_wrap;
                        this.session.update(cx, |s, cx| {
                            s.settings.preview_wrap = new;
                            crate::session::persist_settings(s.settings.clone(), cx);
                        });
                        cx.notify();
                    })),
            )
    }

    /// 给长无空格串（URL / base64）插入零宽断点，whitespace_normal 才能换行。
    /// 优先在 URL 分隔符后断开；没有分隔符则每 24 个字断一次。
    pub(crate) fn soft_break_for_wrap(text: &str) -> String {
        let mut out = String::with_capacity(text.len() + text.len() / 16);
        let mut run = 0usize;
        for ch in text.chars() {
            out.push(ch);
            if ch.is_whitespace() {
                run = 0;
                continue;
            }
            run += 1;
            if matches!(ch, '/' | '?' | '&' | '=' | '-' | '_' | '.' | '#' | '%') || run >= 24 {
                out.push('\u{200B}');
                run = 0;
            }
        }
        out
    }

    /// 纯文本块切分：按行聚合，每块约 512B（超长行再按 512B 切）。
    /// 渲染与 scroll_to_hit 必须用同一套切分，块号才对得上。
    /// 不逐行成块：256KB 全文逐行会有数千个子元素，渲染太重。
    pub(crate) fn text_blocks(text: &str) -> Vec<(usize, usize)> {
        const MAX: usize = 512;
        let mut out: Vec<(usize, usize)> = Vec::new();
        let mut group_start = 0usize;
        let mut group_end = 0usize;
        let mut pos = 0usize;
        while pos < text.len() {
            let line_end = text[pos..]
                .find('\n')
                .map(|i| pos + i + 1)
                .unwrap_or(text.len());
            if line_end - pos > MAX {
                if group_end > group_start {
                    out.push((group_start, group_end));
                }
                Self::push_text_block(text, pos, line_end, MAX, &mut out);
                group_start = line_end;
                group_end = line_end;
            } else if group_end > group_start && line_end - group_start > MAX {
                out.push((group_start, group_end));
                group_start = pos;
                group_end = line_end;
            } else {
                group_end = line_end;
            }
            pos = line_end;
        }
        if group_end > group_start {
            out.push((group_start, group_end));
        }
        if out.is_empty() && !text.is_empty() {
            out.push((0, text.len()));
        }
        out
    }

    pub(crate) fn push_text_block(
        text: &str,
        start: usize,
        end: usize,
        max: usize,
        out: &mut Vec<(usize, usize)>,
    ) {
        let mut a = start;
        while end - a > max {
            let mut b = (a + max).min(end);
            while b > a && !text.is_char_boundary(b) {
                b -= 1;
            }
            if b == a {
                b = end;
            }
            out.push((a, b));
            a = b;
        }
        if a < end {
            out.push((a, end));
        }
    }

    pub(crate) fn block_index(blocks: &[(usize, usize)], off: usize) -> Option<usize> {
        if blocks.is_empty() {
            return None;
        }
        let (mut lo, mut hi) = (0usize, blocks.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if blocks[mid].0 <= off {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Some(lo.saturating_sub(1))
    }

    /// 摘要窗很长（日志一行可能上千字）：只保留第一个命中词前后一段，
    /// 避免列表行前面全是无效前缀、高亮词被挤出屏幕。
    fn center_on_first_hit(
        text: &str,
        ranges: &[std::ops::Range<usize>],
        before: usize,
        after: usize,
    ) -> (String, Vec<std::ops::Range<usize>>) {
        let Some(first) = ranges.first() else {
            return (text.to_string(), ranges.to_vec());
        };
        let mut a = first.start.saturating_sub(before);
        while a > 0 && !text.is_char_boundary(a) {
            a -= 1;
        }
        let mut b = (first.end + after).min(text.len());
        while b < text.len() && !text.is_char_boundary(b) {
            b += 1;
        }
        let line = text[a..b].replace(['\n', '\r', '\t'], " ");
        let inner: Vec<std::ops::Range<usize>> = ranges
            .iter()
            .filter(|r| r.start >= a && r.end <= b)
            .map(|r| (r.start - a)..(r.end - a))
            .collect();
        (line, inner)
    }

    /// 统一命中行模型：每条 = 命中前后 ctx 字节上下文 + 该条内部的高亮区间。
    /// 上下文里的换行/制表替换成空格（1 字节→1 字节，偏移不变）。
    pub(crate) fn hit_rows(
        text: &str,
        hits: &[std::ops::Range<usize>],
        ctx: usize,
    ) -> Vec<(String, Vec<std::ops::Range<usize>>)> {
        hits.iter()
            .take(2000)
            .map(|r| {
                let mut a = r.start.saturating_sub(ctx);
                while a > 0 && !text.is_char_boundary(a) {
                    a -= 1;
                }
                let mut b = (r.end + ctx).min(text.len());
                while b < text.len() && !text.is_char_boundary(b) {
                    b += 1;
                }
                let line = text[a..b].replace(['\n', '\r', '\t'], " ");
                let inner: Vec<std::ops::Range<usize>> = hits
                    .iter()
                    .filter(|h| h.start >= a && h.end <= b)
                    .map(|h| (h.start - a)..(h.end - a))
                    .collect();
                (line, inner)
            })
            .collect()
    }

    /// pptx：命中偏移 → 幻灯片下标（再按可见页序号定位虚拟列表）。
    pub(crate) fn deck_slide_of_offset(deck: &crate::pptx_blocks::Deck, off: usize) -> Option<usize> {
        let para = match deck.para_starts.binary_search(&off) {
            Ok(i) => i,
            Err(0) => 0,
            Err(i) => i - 1,
        };
        deck.para_slide.get(para).copied()
    }


    /// AnyTXT 式编号命中列表：行号 badge + 单行摘要；点 badge 即跳窗。
    /// 当前窗行高亮；行数 = service 回传窗数（cap 50 截断，末尾明示）。
    /// docx 内容定位到第 N 个命中所在的块（点列表行 / 翻页共用）。
    /// 采用「定向渲染窗口」而非滚动：切 focus 块重绘，命中必在首屏。
    pub(crate) fn scroll_to_hit(&mut self, n: usize) {
        // docx：把目标块锚到视口顶部。
        if let Some(doc) = self.docx_doc.as_ref() {
            if let Some(off) = self.docx_hits.get(n).map(|r| r.start) {
                if let Some(block) = doc.block_of_offset(off) {
                    self.docx_focus = Some(block);
                    // 高变高虚拟列表：直接锚定**块号**（scroll_to），不要用
                    // scroll_to_reveal_item —— 后者按像素估算，未测量项高度为 0，
                    // 跳远距离会落回错误位置（实测：几千块的大文档跳不动/乱跳）。
                    self.docx_list.scroll_to(gpui_kit::ListOffset {
                        item_ix: block,
                        offset_in_item: gpui::px(0.),
                    });
                }
            }
            return;
        }
        // md：块模型与 render_md 一一对应。
        if let Some(doc) = self.md_doc.as_ref() {
            if let Some(off) = self.md_hits.get(n).map(|r| r.start) {
                if let Some(block) = doc.block_of_offset(off) {
                    self.hit_scroll.scroll_to_top_of_item(block);
                }
            }
            return;
        }
        // pptx：页标题 + 段落块。
        if let Some(deck) = self.deck.as_ref() {
            if let Some(off) = self.deck_hits.get(n).map(|r| r.start) {
                if let Some(slide) = Self::deck_slide_of_offset(deck, off) {
                    let visible = xdoc_model::pptx::pptx_visible_slide_indices(deck);
                    if !visible.is_empty() {
                        let pos = visible.iter().position(|&i| i == slide).unwrap_or_else(|| {
                            visible
                                .partition_point(|&i| i < slide)
                                .min(visible.len() - 1)
                        });
                        self.deck_scroll
                            .scroll_to_item(pos, gpui_kit::ScrollStrategy::Top);
                    }
                }
            }
            return;
        }
        // 大文本虚拟滚动：按行号跳，并横向滚到命中列附近。
        if self.full_text.len() > 256 * 1024 && !self.text_lines.is_empty() {
            if let Some(off) = self.full_spans.get(n).map(|s| s[0]) {
                let line = self
                    .text_lines
                    .partition_point(|&(a, _)| a <= off)
                    .saturating_sub(1);
                self.text_scroll
                    .scroll_to_item(line, gpui_kit::ScrollStrategy::Top);
                if let Some(&(a, _)) = self.text_lines.get(line) {
                    let off = off.min(self.full_text.len());
                    let prefix: usize = self.full_text[a..off]
                        .chars()
                        .map(|c| if c.is_ascii() { 1 } else { 2 })
                        .sum();
                    let x = prefix as f32 * 7.6;
                    let vw = self.actual_preview_width.max(200.0);
                    self.text_hscroll.set_offset(gpui::point(
                        gpui::px((vw * 0.5 - x).min(0.0)),
                        gpui::px(0.0),
                    ));
                }
            }
            return;
        }
        // 纯文本：按行块滚动（与渲染同一套切分）。
        if let Some(off) = self.full_spans.get(n).map(|s| s[0]) {
            let (plain, _) = self.hit_text_and_ranges();
            let blocks = Self::text_blocks(&plain);
            if let Some(block) = Self::block_index(&blocks, off) {
                self.hit_scroll.scroll_to_top_of_item(block);
            }
        }
    }

    /// docx 命中列表（与文档高亮/跳转同源）：
    /// 每条 = 一个命中区间 + 命中前后各 40 字上下文 + 该条内部的高亮区间。
    /// 列表条目数 == docx_hits.len()，点第 N 条就跳到第 N 个命中块。
    pub(crate) fn docx_hit_rows(&self) -> Vec<(String, Vec<std::ops::Range<usize>>)> {
        let Some(doc) = self.docx_doc.as_ref() else {
            return Vec::new();
        };
        Self::hit_rows(&doc.plain, &self.docx_hits, 40)
    }

    /// 重建编号列表缓存：只在模型/查询变化时调用，渲染阶段只克隆 Rc。
    pub(crate) fn refresh_list_cache(&mut self, cx: &mut Context<Self>) {
        let (total, rows) = self.build_list_rows(cx);
        self.list_hits = total;
        self.list_groups = std::rc::Rc::new(
            rows.iter()
                .enumerate()
                .filter_map(|(i, row)| match row {
                    HitListRow::Group {
                        si, name, count, ..
                    } => Some(ListGroup {
                        row: i,
                        si: *si,
                        name: name.clone(),
                        count: *count,
                    }),
                    _ => None,
                })
                .collect(),
        );
        self.list_rows = std::rc::Rc::new(rows);
    }

    /// 把一行单元格拼成列表文本，并给命中单元格内的匹配文字算高亮区间。
    pub(crate) fn xlsx_row_label(
        row: Option<&Vec<String>>,
        hit_col: usize,
        words: &[String],
    ) -> (String, Vec<std::ops::Range<usize>>) {
        let Some(cells) = row else {
            return (String::new(), Vec::new());
        };
        let hit_cell = cells.get(hit_col).map(|s| s.trim()).unwrap_or("");
        let hits = crate::docx_blocks::match_hits_multi(hit_cell, words);
        // 命中格内取「命中前后一小段」的窗口：列表首屏就能看到关键字，
        // 不再把 A..K 列全部拼进去导致命中跑到屏幕外。
        let (win, mut ranges) = if let Some(first) = hits.first() {
            let mut ws = first.start.saturating_sub(28);
            while ws > 0 && !hit_cell.is_char_boundary(ws) {
                ws -= 1;
            }
            let mut we = (first.end + 90).min(hit_cell.len());
            while we < hit_cell.len() && !hit_cell.is_char_boundary(we) {
                we += 1;
            }
            let rel = hits
                .iter()
                .filter_map(|r| {
                    let a = r.start.max(ws);
                    let b = r.end.min(we);
                    (a < b).then_some(a - ws..b - ws)
                })
                .collect::<Vec<_>>();
            (hit_cell[ws..we].to_string(), rel)
        } else {
            let mut we = hit_cell.len().min(120);
            while we < hit_cell.len() && !hit_cell.is_char_boundary(we) {
                we += 1;
            }
            (hit_cell[..we].to_string(), Vec::new())
        };
        // 行首 ID（命中列之外的第一个非空格）作为上下文，便于识别是哪一行。
        let id = cells
            .iter()
            .enumerate()
            .find(|(i, c)| *i != hit_col && !c.trim().is_empty())
            .map(|(_, c)| c.trim().chars().take(16).collect::<String>())
            .unwrap_or_default();
        let mut label = String::new();
        if !id.is_empty() {
            label.push_str(&id);
            label.push_str("  ");
        }
        if win.len() < hit_cell.len() {
            label.push('…');
        }
        let base = label.len();
        label.push_str(&win);
        for r in &mut ranges {
            r.start += base;
            r.end += base;
        }
        (label, ranges)
    }

    /// 生成列表行（按当前目标类型）：xlsx 按 sheet 分组，其余用文档/全文命中。
    pub(crate) fn build_list_rows(&self, cx: &mut Context<Self>) -> (usize, Vec<HitListRow>) {
        let ext = self
            .selected_preview_path()
            .and_then(|p| {
                std::path::Path::new(&p)
                    .extension()
                    .map(|e| e.to_ascii_lowercase())
            })
            .and_then(|e| e.to_str().map(|s| s.to_string()))
            .unwrap_or_default();
        // .doc 也走 docx 块模型（rwml 直读），命中列表与高亮共用 docx_hits。
        let is_docx = matches!(ext.as_str(), "docx" | "doc");
        let is_sheet = matches!(ext.as_str(), "xlsx" | "xlsm" | "xls");
        let is_md = matches!(ext.as_str(), "md" | "markdown");
        let is_ppt = matches!(ext.as_str(), "pptx" | "ppt");

        // xlsx：AnyTXT 式按 sheet 分组，组头可点（切换 sheet），行文本是整行内容。
        if is_sheet
            && self
                .sheet_book
                .as_ref()
                .is_some_and(|b| b.sheets.iter().any(|s| !s.hits.is_empty()))
        {
            let book = self.sheet_book.as_ref().expect("checked");
            let q = self.effective_query(cx);
            let words = crate::docx_blocks::content_needles_of(&q);
            let mut out: Vec<HitListRow> = Vec::new();
            let mut window = 0usize;
            'sheets: for (si, sh) in book.sheets.iter().enumerate() {
                if sh.hits.is_empty() {
                    continue;
                }
                let collapsed = self.list_collapsed.contains(&si);
                out.push(HitListRow::Group {
                    si,
                    name: sh.name.clone(),
                    count: sh.hits.len(),
                    collapsed,
                });
                if collapsed {
                    // 折叠也要占号：否则后面分组的 window 会从 0 重新开始，
                    // 点列表会跳到第一个 sheet 的错误格子。
                    window += sh.hits.len();
                    continue;
                }
                for &(r, c) in sh.hits.iter() {
                    let (text, ranges) = Self::xlsx_row_label(sh.rows.get(r), c, &words);
                    out.push(HitListRow::Hit {
                        window,
                        text,
                        ranges,
                        exact: false,
                    });
                    window += 1;
                }
            }
            return (window, out);
        }

        // 统一行模型：序号 / 单行文本 / 高亮区间 / 是否整串命中。
        // docx 场景用**文档侧 hits**生成（与高亮、跳转同一套坐标），
        // 非 docx 继续用 service 摘要窗口。
        let (total, rows): (
            usize,
            Vec<(usize, String, Vec<std::ops::Range<usize>>, bool)>,
        ) = if is_docx && self.docx_doc.is_some() && !self.docx_hits.is_empty() {
            let q = self.effective_query(cx);
            let mut uniq = crate::docx_blocks::content_needles_of(&q);
            uniq.sort();
            uniq.dedup();
            let single = uniq.len() <= 1;
            let rs = self.docx_hit_rows();
            let total = rs.len();
            {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "[list] docx rows={} hits={} ext={}",
                    total,
                    self.docx_hits.len(),
                    ext
                );
            }
            let rows = rs
                .into_iter()
                .enumerate()
                .map(|(i, (ctx, ranges))| (i, ctx, ranges, single))
                .collect();
            (total, rows)
        } else if is_md && self.md_doc.as_ref().is_some_and(|d| !self.md_hits.is_empty()) {
            let needles = crate::docx_blocks::content_needles_of(&self.effective_query(cx));
            let single = needles.len() <= 1;
            let doc = self.md_doc.as_ref().expect("checked");
            let rows = Self::hit_rows(&doc.plain, &self.md_hits, 40);
            let total = rows.len();
            let rows = rows
                .into_iter()
                .enumerate()
                .map(|(i, (ctx, ranges))| (i, ctx, ranges, single))
                .collect();
            (total, rows)
        } else if is_ppt && self.deck.as_ref().is_some_and(|d| !self.deck_hits.is_empty()) {
            let needles = crate::docx_blocks::content_needles_of(&self.effective_query(cx));
            let single = needles.len() <= 1;
            let deck = self.deck.as_ref().expect("checked");
            let rows = Self::hit_rows(&deck.plain, &self.deck_hits, 40);
            let total = rows.len();
            let rows = rows
                .into_iter()
                .enumerate()
                .map(|(i, (ctx, ranges))| (i, ctx, ranges, single))
                .collect();
            (total, rows)
        } else if !self.full_spans.is_empty()
            && self.docx_doc.is_none()
            && self.md_doc.is_none()
            && self.deck.is_none()
            && self.sheet_book.is_none()
        {
            let needles = crate::docx_blocks::content_needles_of(&self.effective_query(cx));
            let single = needles.len() <= 1;
            let hits: Vec<std::ops::Range<usize>> =
                self.full_spans.iter().map(|&[a, b]| a..b).collect();
            let rows = Self::hit_rows(&self.full_text, &hits, 60);
            let total = rows.len();
            let rows = rows
                .into_iter()
                .enumerate()
                .map(|(i, (ctx, ranges))| (i, ctx, ranges, single))
                .collect();
            (total, rows)
        } else {
            let needle = {
                let q = self.current_query(cx);
                let lower = q.to_ascii_lowercase();
                lower
                    .split("content:")
                    .nth(1)
                    .map(|rest| {
                        let v = rest.trim_start();
                        if let Some(stripped) = v.strip_prefix('"') {
                            stripped.chars().take_while(|&c| c != '"').collect::<String>()
                        } else {
                            v.chars().take_while(|c| !c.is_whitespace()).collect::<String>()
                        }
                    })
                    .filter(|s| !s.is_empty())
            };
            let rows = self
                .snippet_list
                .iter()
                .map(|(w, html)| {
                    let (plain, ranges) = search_logic::snippet_plain_and_ranges(html);
                    let (flat, flat_ranges) = flatten_with_ranges(&plain, &ranges);
                    let is_exact = needle.as_ref().is_some_and(|n| {
                        flat_ranges.iter().any(|r| {
                            flat.get(r.clone()).is_some_and(|s| s.eq_ignore_ascii_case(n))
                        })
                    });
                    let (flat, flat_ranges) =
                        Self::center_on_first_hit(&flat, &flat_ranges, 48, 96);
                    (*w, flat, flat_ranges, is_exact)
                })
                .collect();
            (self.snippet_total as usize, rows)
        };
        let rows = rows
            .into_iter()
            .map(|(window, text, ranges, exact)| HitListRow::Hit {
                window,
                text,
                ranges,
                exact,
            })
            .collect();
        (total, rows)
    }

    /// 编号命中列表：虚拟滚动（只渲染可见行）+ 常显横向滚动条。
    pub(crate) fn snippet_list_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let cur = self.snippet_window;
        let rows = self.list_rows.clone();
        let count = rows.len();

        if count == 0 {
            // 空态要说清「为什么没有列表」：最常见的两种是
            // ① 这条只靠文件名/拼音命中（正文里根本没有那个词）；
            // ② 该文件还没进内容索引（缓存副本、刚改动、服务端跳过大文件）。
            let no_content = self.full_spans.is_empty() && self.snippet_list.is_empty();
            let msg = if self.sheet_book.is_some() {
                "当前表格已解析行内没有命中（可切换「文字摘录」看全文命中）"
            } else if self.content_loading {
                "正在解析正文里的命中位置…"
            } else if no_content
                && self
                    .active_workspace_hit()
                    .is_some_and(|h| h.pinyin_hit)
            {
                "这条是文件名/拼音命中，正文里没有匹配"
            } else if no_content && !self.full_text.is_empty() {
                "正文里没有匹配"
            } else if no_content {
                "该文件暂无可用的内容索引（缓存副本或索引尚未更新）"
            } else {
                "暂无命中列表"
            };
            return v_flex()
                .w_full()
                .flex_shrink_0()
                .px_2()
                .py_2()
                .text_xs()
                .text_color(tokens.text_tertiary)
                .child(msg)
                .into_any_element();
        }

        // 列表不再横向滚动：行宽 = 面板宽，超出裁剪。命中靠「行首 ID +
        // 命中格内窗口」保证首屏可见。
        let tokens_copy = tokens;
        let entity = cx.entity();
        // 当前 sheet 在 render 时取，不在列表缓存里存（缓存会过期，
        // 导致两个分组同时显示「当前」）。
        let active_sheet = self
            .sheet_book
            .as_ref()
            .map(|b| b.focus_sheet)
            .unwrap_or(usize::MAX);
        let processor = move |range: std::ops::Range<usize>,
                              _window: &mut gpui_kit::Window,
                              _cx: &mut gpui_kit::App|
              -> Vec<AnyElement> {
            let mut out: Vec<AnyElement> = Vec::with_capacity(range.len());
            for i in range {
                let Some(row) = rows.get(i) else {
                    continue;
                };
                match row {
                    HitListRow::Group {
                        si,
                        name,
                        count,
                        collapsed,
                    } => {
                        let si = *si;
                        let active = si == active_sheet;
                        let collapsed = *collapsed;
                        let label = if active {
                            format!("{name}  （{count} 个结果）  · 当前")
                        } else {
                            format!("{name}  （{count} 个结果）")
                        };
                        // 树状分组：三角只负责展开/收起；点名称切到该 sheet
                        // （并把列表滚到该分组），两个动作互不干扰。
                        let e_toggle = entity.clone();
                        let e_select = entity.clone();
                        out.push(
                            h_flex()
                                .w_full()
                                .h(px(LIST_ROW_H))
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(4.))
                                .px_2()
                                .bg(tokens_copy.surface_raised)
                                .text_xs()
                                .when(active, |d| {
                                    d.text_color(tokens_copy.accent)
                                        .font_weight(FontWeight::BOLD)
                                })
                                .when(!active, |d| d.text_color(tokens_copy.text_secondary))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "snippet-group-toggle-{si}"
                                        )))
                                        .w(px(14.))
                                        .cursor_pointer()
                                        .hover(|d| d.text_color(tokens_copy.text_primary))
                                        .child(if collapsed { "▸" } else { "▾" })
                                        .on_click(move |_, _, cx| {
                                            e_toggle.update(cx, |this, cx| {
                                                this.toggle_list_sheet(si, cx);
                                            });
                                        }),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("snippet-group-{si}")))
                                        .flex_1()
                                        .min_w_0()
                                        .cursor_pointer()
                                        .hover(|d| d.text_color(tokens_copy.text_primary))
                                        .child(label)
                                        .on_click(move |_, _, cx| {
                                            e_select.update(cx, |this, cx| {
                                                this.select_sheet(si, cx);
                                            });
                                        }),
                                )
                                .into_any_element(),
                        );
                    }
                    HitListRow::Hit {
                        window,
                        text,
                        ranges,
                        exact,
                    } => {
                        let w = *window;
                        let selected = w == cur;
                        let badge_text = if *exact { "全" } else { "词" };
                        let badge_color = if *exact {
                            tokens_copy.accent
                        } else {
                            tokens_copy.text_tertiary
                        };
                        let entity = entity.clone();
                        let text = text.clone();
                        let ranges = ranges.clone();
                        out.push(
                            h_flex()
                                .id(SharedString::from(format!("snippet-row-{w}")))
                                .w_full()
                                .h(px(LIST_ROW_H))
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(6.))
                                .px_2()
                                .rounded_sm()
                                .cursor_pointer()
                                .when(selected, |d| d.bg(tokens_copy.row_selected))
                                .hover(|d| d.bg(tokens_copy.hover))
                                .on_click(move |_, _, cx| {
                                    entity.update(cx, |this, cx| {
                                        let Some(entry_idx) =
                                            this.active_workspace_hit().map(|h| h.entry_idx)
                                        else {
                                            return;
                                        };
                                        if !this.snippet_list_open {
                                            return;
                                        }
                                        this.preview_snippet_lock = true;
                                        {
                                            use std::io::Write as _;
                                            let _ = writeln!(
                                                std::io::stderr(),
                                                "[row-click] w={w} sheet={} pdf={} doc={} text_spans={}",
                                                this.sheet_book.is_some(),
                                                this.preview.pdf.is_some(),
                                                this.docx_doc.is_some() || this.md_doc.is_some() || this.deck.is_some(),
                                                this.full_spans.len()
                                            );
                                        }
                                        if this.sheet_book.is_some() {
                                            // xlsx：滚到命中格并选中（sheet/行/列）。
                                            this.snippet_window = w;
                                            let at = this.sheet_hit_at(w);
                                            {
                                                use std::io::Write as _;
                                                let _ = writeln!(
                                                    std::io::stderr(),
                                                    "[xlsx-click] w={w} at={at:?} focus={}",
                                                    this.sheet_book
                                                        .as_ref()
                                                        .map(|b| b.focus_sheet)
                                                        .unwrap_or(0)
                                                );
                                            }
                                            if let Some((si, r, c)) = at {
                                                this.goto_sheet_cell(si, r, c);
                                            }
                                        } else if this.preview.pdf.is_some() {
                                            // PDF：跳到该命中所在页（页内全部命中高亮）。
                                            this.goto_pdf_hit(entry_idx, w, cx);
                                        } else if this.docx_doc.is_some()
                                            || this.md_doc.is_some()
                                            || this.deck.is_some()
                                            || !this.full_text.is_empty()
                                        {
                                            // 文档侧命中：列表与高亮同源，直接滚到对应块。
                                            this.snippet_window = w;
                                            this.scroll_to_hit(w);
                                        } else {
                                            this.fetch_snippet_window(entry_idx, w, true, cx);
                                        }
                                        this.list_vscroll
                                            .scroll_to_item(i, gpui_kit::ScrollStrategy::Center);
                                        cx.notify();
                                    });
                                })
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .w(px(38.))
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_xs()
                                        .text_color(tokens_copy.text_tertiary)
                                        .child(format!("{}", w + 1)),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(3.))
                                        .rounded_sm()
                                        .text_xs()
                                        .text_color(badge_color)
                                        .when(*exact, |d| d.bg(tokens_copy.row_selected))
                                        .child(badge_text),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_xs()
                                        .text_color(if selected {
                                            tokens_copy.text_primary
                                        } else {
                                            tokens_copy.text_secondary
                                        })
                                        .child({
                                            StyledText::new(text).with_highlights(
                                                ranges.into_iter().map(|r| {
                                                    (
                                                        r,
                                                        HighlightStyle {
                                                            background_color: Some(
                                                                tokens_copy.hit_bg,
                                                            ),
                                                            color: Some(tokens_copy.hit_fg),
                                                            ..Default::default()
                                                        },
                                                    )
                                                }),
                                            )
                                        }),
                                )
                                .into_any_element(),
                        );
                    }
                }
            }
            out
        };

        let list = gpui_kit::uniform_list("snippet-hit-rows", count, processor)
            .track_scroll(&self.list_vscroll)
            .w_full()
            .h_full();

        // 吸顶分组头：按「当前可见首行」找所属分组（不需要把组头做成 row）。
        // uniform_list 的 base_handle 只维护像素偏移（不填 child_bounds），
        // 所以用 offset / 行高算首行，而不是 logical_scroll_top()（恒为 0）。
        let first = {
            let st = self.list_vscroll.0.borrow();
            let off = st.base_handle.offset().y.as_f32();
            let mut idx = ((-off) / LIST_ROW_H).floor().max(0.0) as usize;
            if let Some(d) = st.deferred_scroll_to_item.as_ref() {
                idx = idx.max(d.item_index);
            }
            idx.min(count.saturating_sub(1))
        };
        // 第一行本身是分组头时不需要吸顶条（组头就在眼前，避免出现两行一样
        // 的内容；也避免盖住组头后三角点不到）。
        let at_group_header = self.list_groups.iter().any(|g| g.row == first);
        let sticky = if at_group_header {
            None
        } else {
            self.list_groups
                .partition_point(|g| g.row <= first)
                .checked_sub(1)
                .and_then(|i| self.list_groups.get(i))
                .cloned()
        };

        // 覆盖式吸顶：只盖住「命中行」（组头行时上面已判空），所以折叠三角
        // 永远点得到，也不会出现两行相同内容。
        let mut host = div()
            .relative()
            .w_full()
            .h_full()
            .min_h_0()
            .min_w_0()
            .child(list)
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .w(px(12.))
                    .child(
                        Scrollbar::vertical(&self.list_vscroll)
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
        if let Some(g) = sticky {
            host = host.child(self.sticky_group_bar(&g, tokens_copy, cx));
        }
        host.into_any_element()
    }

    /// 按需取指定窗口的摘要（选中行补取 + 上一个/下一个翻页共用）。
    /// window==0 时同时回填行内摘要；总是刷新预览卡；总数回填供翻页按钮用。
    /// force=true（用户点了翻页）时无视 tab 锁；自动补取只在未锁定时抢回激活态。
    pub(crate) fn fetch_snippet_window(
        &mut self,
        entry_idx: u32,
        window: usize,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.mode != ViewMode::Search || self.preview_file.is_some() {
            return;
        }
        if !self.session.read(cx).settings.content_snippet {
            return;
        }
        let Some(sent) = self.content_query_only(cx) else {
            return;
        };
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentSnippets {
                        query: sent,
                        entry_indices: vec![entry_idx],
                        window,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let Ok(findx2_ipc::IpcResponse::ContentSnippets { snippets }) = result
            else {
                return;
            };
            let Some(s) = snippets.into_iter().find(|s| s.entry_idx == entry_idx) else {
                return;
            };
            if s.html.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != search_gen_at_req {
                    return;
                }
                if window == 0 {
                    if let Some(h) = this.hits.iter_mut().find(|h| h.entry_idx == entry_idx) {
                        h.snippet = s.html.clone();
                        h.snippet_window = s.window;
                        h.snippet_total = s.total;
                    }
                }
                if this
                    .active_workspace_hit()
                    .is_some_and(|h| h.entry_idx == entry_idx)
                {
                    this.preview_snippet = s.html;
                    this.snippet_window = s.window;
                    this.snippet_total = s.total;
                    if (force || !this.preview_snippet_lock)
                        && !this
                            .active_workspace_hit()
                            .is_some_and(|hit| preview::is_media_path(&hit.path))
                    {
                        this.preview_snippet_view = true;
                    }
                    // 摘要里的 <b> 片段是 service 真正的命中词：用它重算 xlsx 命中，
                    // 解决「整词 needles 与分词命中口径不一致导致表格不高亮」。
                    this.recompute_sheet_hits(cx);
                    this.sync_table(false, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// AnyTXT 式编号命中列表：一次拉全窗（cap 50，service 侧钳制），点击行即跳窗。
    /// 复用单窗缓存（service 侧拉全窗时顺手写入），翻页按钮仍走原单窗通道。
    /// 新目标/新查询时面板与缓存一起清空（见 request_preview）。
    pub(crate) fn fetch_snippet_list(&mut self, entry_idx: u32, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Search || self.preview_file.is_some() {
            return;
        }
        if !self.session.read(cx).settings.content_snippet {
            return;
        }
        if self.snippet_list_loading {
            return;
        }
        let Some(sent) = self.content_query_only(cx) else {
            return;
        };
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        self.snippet_list_loading = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentSnippetsAll {
                        query: sent,
                        entry_index: entry_idx,
                        cap: 50,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let _ = this.update(cx, |this, cx| {
                // loading 必须在任何分支前复位，否则一次代次失配就永久卡在加载态。
                this.snippet_list_loading = false;
                // 目标已切走：晚到的旧列表必须丢弃（否则右侧列表卡在上一个文件）。
                // 只认查询代次，不认 model_gen（PDF 跳页会推进 model_gen）。
                if this.search_gen != search_gen_at_req {
                    cx.notify();
                    return;
                }
                let Ok(findx2_ipc::IpcResponse::ContentSnippets { snippets }) = result
                else {
                    cx.notify();
                    return;
                };
                // 只收本 entry 的窗（service 原样回显 entry_idx；防御性过滤）。
                let mut list: Vec<(usize, String)> = snippets
                    .into_iter()
                    .filter(|s| s.entry_idx == entry_idx)
                    .map(|s| (s.window, s.html))
                    .collect();
                list.sort_by_key(|(w, _)| *w);
                list.dedup_by_key(|(w, _)| *w);
                if list.is_empty() {
                    cx.notify();
                    return;
                }
                this.snippet_list = list;
                this.snippet_list_open = true;
                this.refresh_list_cache(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 全文文本预览：命中上下文升级用，选中即取一次，service 侧缓存；
    /// 超大/失败回空文本（调用方回退摘要展示）。
    pub(crate) fn fetch_full_text(&mut self, entry_idx: u32, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Search || self.preview_file.is_some() {
            return;
        }
        if !self.session.read(cx).settings.content_snippet {
            return;
        }
        let Some(sent) = self.content_query_only(cx) else {
            return;
        };
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentFullText {
                        query: sent,
                        entry_index: entry_idx,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let responded = result.is_ok();
            let Ok(findx2_ipc::IpcResponse::ContentFullText {
                text,
                spans,
                total,
                truncated,
            }) = result
            else {
                // 服务端正常应答但不是「全文」= 这条没有可用正文（索引里 size=0 的
                // 缓存副本就是这样）。标记一下，命中数按 0 显示，别撑出假的 1/1。
                if responded {
                    let _ = this.update(cx, |this, cx| {
                        if this.search_gen != search_gen_at_req {
                            return;
                        }
                        if this
                            .active_workspace_hit()
                            .is_some_and(|h| h.entry_idx == entry_idx)
                            && this.full_text.is_empty()
                        {
                            this.content_empty = true;
                            this.refresh_list_cache(cx);
                            cx.notify();
                        }
                    });
                }
                return;
            };
            if text.is_empty() {
                let _ = this.update(cx, |this, cx| {
                    if this.search_gen != search_gen_at_req {
                        return;
                    }
                    if this
                        .active_workspace_hit()
                        .is_some_and(|h| h.entry_idx == entry_idx)
                    {
                        this.content_empty = true;
                        this.refresh_list_cache(cx);
                        cx.notify();
                    }
                });
                return;
            }
            let _ = this.update(cx, |this, cx| {
                // 只认查询代次：PDF 跳页会再走一次 request_preview 推进 model_gen，
                // 再校验 model_gen 会把刚到手的全文当过期丢掉（右栏恒空）。
                if this.search_gen != search_gen_at_req {
                    return;
                }
                if this
                    .active_workspace_hit()
                    .is_some_and(|h| h.entry_idx == entry_idx)
                {
                    // 服务端回空正文 = 这个文件没有可用内容（缓存副本/陈旧条目）。
                    this.content_empty = text.is_empty() && total == 0;
                    this.full_text = text;
                    this.full_spans = spans;
                    this.full_total = total;
                    this.full_truncated = truncated;
                    this.rebuild_text_view();
                    // 全文到了：用命中词在 docx.plain 内重新定位（拼音已对齐到汉字）。
                    this.recompute_docx_hits(cx);
                    this.recompute_deck_hits(cx);
                    // xlsx 命中也用全文命中词重算（比摘要窗口的 <b> 更准）。
                    this.recompute_sheet_hits(cx);
                    this.refresh_list_cache(cx);
                    cx.notify();
                    this.maybe_auto_first_hit(cx);
                }
            });
        })
        .detach();
    }

    /// pptx 幻灯片解析（按页分组 + 命中高亮）：quick-xml 纯 Rust。
    pub(crate) fn fetch_deck(&mut self, path: String, cx: &mut Context<Self>) {
        self.deck = None;
        self.deck_hits.clear();
        self.deck_error = None;
        self.deck_scroll = gpui_kit::UniformListScrollHandle::new();
        self.sheet_selected = None;
        self.content_loading = true;
        let q = self.effective_query(cx);
        let needles = crate::docx_blocks::content_needles_of(&q);
        let model_gen_at_req = self.model_gen;
        let legacy_ppt = path.to_ascii_lowercase().ends_with(".ppt");
        cx.spawn(async move |this, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                // 统一入口：pptx / ppt(legacy) / odp / otp
                let _ = legacy_ppt;
                let r = xdoc_model::parse_deck_any(std::path::Path::new(&path));
                let _ = tx.send(r);
            });
            let parsed = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.model_gen != model_gen_at_req {
                    return;
                }
                this.content_loading = false;
                match parsed {
                    Ok(Ok(deck)) => {
                        this.deck_hits =
                            crate::docx_blocks::match_hits_multi(&deck.plain, &needles);
                        this.deck = Some(std::sync::Arc::new(deck));
                        this.refresh_list_cache(cx);
                        cx.notify();
                        this.maybe_auto_first_hit(cx);
                    }
                    Ok(Err(err)) => {
                        // 解析失败要给出原因，否则空文本兜底会永远显示「正在加载…」。
                        this.deck_error = Some(err);
                        cx.notify();
                    }
                    Err(_) => {
                        this.deck_error = Some("解析线程异常退出".into());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// xlsx 工作簿解析（命中上下文表格自绘）：calamine 纯 Rust。
    /// 解析阶段只读单元格（不做命中检测），命中由 `recompute_sheet_hits` 另算，
    /// 避免「3 万格 × N 词 × 逐字拼音」把加载拖慢一个数量级。
    /// CSV/TSV 表格预览：后台嗅探分隔符 + 分块解析，复用 xlsx 网格渲染。
    pub(crate) fn fetch_csv_table(&mut self, path: String, cx: &mut Context<Self>) {
        self.sheet_book = None;
        self.content_loading = true;
        let model_gen_at_req = self.model_gen;
        cx.spawn(async move |this, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let r = crate::csv_table::load(&path).map(|t| t.into_workbook());
                let _ = tx.send(r);
            });
            let parsed = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.model_gen != model_gen_at_req {
                    return;
                }
                this.content_loading = false;
                if let Ok(Ok(wb)) = parsed {
                    this.sheet_book = Some(wb);
                    this.recompute_sheet_hits(cx);
                    cx.notify();
                    this.maybe_auto_first_hit(cx);
                }
            });
        })
        .detach();
    }

    pub(crate) fn fetch_sheet(&mut self, path: String, cx: &mut Context<Self>) {
        self.sheet_book = None;
        self.content_loading = true;
        // 阶段一：首屏快照（只读前 1200 行），立刻出表格。
        // 阶段二：后台全量（大表十几秒），把整张表补全（不截断）。
        let model_gen_at_req = self.model_gen;
        // 老式 .xls（BIFF8）：calamine 一次读完，直接进同一套表格视图。
        let ext_l = path
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        // 单次全读类表格：xls(BIFF8) / ods / ots —— 一次 parse_sheet_any 直接出模型
        if matches!(ext_l.as_str(), "xls" | "ods" | "ots") {
            let path_xls = path.clone();
            cx.spawn(async move |this, cx| {
                let (tx, rx) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(xdoc_model::parse_sheet_any(std::path::Path::new(&path_xls)));
                });
                let parsed = rx.await;
                let _ = this.update(cx, |this, cx| {
                    if this.model_gen != model_gen_at_req {
                        return;
                    }
                    this.content_loading = false;
                    if let Ok(Ok(mut wb)) = parsed {
                        let words = this.hit_words(cx);
                        crate::xlsx_blocks::recompute_hits(&mut wb, &words);
                        eprintln!(
                            "[ql] sheet ready sheets={}",
                            wb.sheets.len()
                        );
                        this.sheet_book = Some(wb);
                        this.refresh_list_cache(cx);
                        cx.notify();
                        this.maybe_auto_first_hit(cx);
                    }
                });
            })
            .detach();
            return;
        }
        let path_fast = path.clone();
        let path_full = path.clone();
        let path_fast_for_update = path.clone();
        let path_full_for_update = path.clone();
        cx.spawn(async move |this, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(crate::xlsx_blocks::parse_fast(&path_fast));
            });
            let parsed = rx.await;
            let _ = this.update(cx, |this, cx| {
                // 浮层和面板共用同一份模型：只要路径还是当前预览目标，
                // 就不能因为身份核对的代际变化把结果丢掉。
                let still_target = this
                    .preview
                    .meta
                    .as_ref()
                    .is_some_and(|m| m.path == path_fast_for_update);
                if this.model_gen != model_gen_at_req && !still_target {
                    eprintln!("[ql] sheet discarded gen mismatch");
                    return;
                }
                this.content_loading = false;
                if let Ok(Ok(mut wb)) = parsed {
                    let words = this.hit_words(cx);
                    crate::xlsx_blocks::recompute_hits(&mut wb, &words);
                    eprintln!("[ql] sheet ready sheets={}", wb.sheets.len());
                    this.sheet_book = Some(wb);
                    this.refresh_list_cache(cx);
                    cx.notify();
                    this.maybe_auto_first_hit(cx);
                }
            });

            let (tx2, rx2) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx2.send(crate::xlsx_blocks::parse_full(&path_full));
            });
            let full = rx2.await;
            let _ = this.update(cx, |this, cx| {
                // 用户可能已经切走：大表全扫要十几秒，晚到的结果必须丢弃。
                // 但只要路径仍是当前预览目标，代际变化不该作废全表结果
                //（否则表里会一直显示「未加载行」）。
                let still_target = this
                    .preview
                    .meta
                    .as_ref()
                    .is_some_and(|m| m.path == path_full_for_update);
                if this.model_gen != model_gen_at_req && !still_target {
                    return;
                }
                this.content_loading = false;
                if let Ok(Ok(mut wb)) = full {
                    let words = this.hit_words(cx);
                    crate::xlsx_blocks::recompute_hits(&mut wb, &words);
                    this.sheet_book = Some(wb);
                    this.refresh_list_cache(cx);
                    cx.notify();
                    this.maybe_auto_first_hit(cx);
                    // 全扫替换模型后行索引可能变化：优先保持已有选中格，
                    // 否则补一次「首个命中格」定位（命中在首屏 1200 行之外时，
                    // 首屏快照那次没有命中可跳，这里才拿到）。
                    if let Some((r, c)) = this.sheet_selected {
                        let si = this
                            .sheet_book
                            .as_ref()
                            .map(|b| b.focus_sheet)
                            .unwrap_or(0);
                        this.goto_sheet_cell(si, r, c);
                        cx.notify();
                    } else if let Some((si, r, c)) = this.sheet_hit_at(0) {
                        this.goto_sheet_cell(si, r, c);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// 全局第 w 个命中格 (sheet, row, col)：与列表/翻页同一顺序、不分配文本。
    fn sheet_hit_at(&self, w: usize) -> Option<(usize, usize, usize)> {
        let book = self.sheet_book.as_ref()?;
        let mut base = 0usize;
        for (si, sh) in book.sheets.iter().enumerate() {
            if w < base + sh.hits.len() {
                let (r, c) = sh.hits[w - base];
                return Some((si, r, c));
            }
            base += sh.hits.len();
        }
        None
    }

    /// 列表里展开/收起某个 sheet 分组。
    fn toggle_list_sheet(&mut self, si: usize, cx: &mut Context<Self>) {
        if !self.list_collapsed.remove(&si) {
            self.list_collapsed.insert(si);
        }
        self.refresh_list_cache(cx);
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[list-toggle] si={si} collapsed={} rows={}",
                self.list_collapsed.contains(&si),
                self.list_rows.len()
            );
        }
        cx.notify();
    }

    /// 切换预览当前 sheet（页签 / 分组名共用）：回到该 sheet 顶部，
    /// 并收/展开无关分组后把列表滚到该 sheet 的分组头。
    fn select_sheet(&mut self, si: usize, cx: &mut Context<Self>) {
        let Some(book) = self.sheet_book.as_mut() else {
            return;
        };
        if si >= book.sheets.len() {
            return;
        }
        book.focus_sheet = si;
        self.sheet_selected = None;
        self.sheet_scroll_to = Some((0, 0));
        self.sheet_scroll
            .scroll_to_item(0, gpui_kit::ScrollStrategy::Top);
        self.sheet_hscroll
            .set_offset(gpui::point(gpui::px(0.), gpui::px(0.)));
        self.list_collapsed.remove(&si);
        self.refresh_list_cache(cx);
        if let Some(pos) = self
            .list_rows
            .iter()
            .position(|r| matches!(r, HitListRow::Group { si: g, .. } if *g == si))
        {
            self.list_vscroll
                .scroll_to_item(pos, gpui_kit::ScrollStrategy::Top);
        }
        cx.notify();
    }

    /// 吸顶分组头（样式与列表里的分组行一致）。
    fn sticky_group_bar(
        &self,
        g: &ListGroup,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let si = g.si;
        let collapsed = self.list_collapsed.contains(&si);
        let active = self
            .sheet_book
            .as_ref()
            .is_some_and(|b| b.focus_sheet == si);
        let label = if active {
            format!("{}  （{} 个结果）  · 当前", g.name, g.count)
        } else {
            format!("{}  （{} 个结果）", g.name, g.count)
        };
        let e_toggle = cx.entity();
        let e_select = cx.entity();
        h_flex()
            .absolute()
            .left(px(0.))
            .right(px(12.))
            .top(px(0.))
            .h(px(LIST_ROW_H))
            .items_center()
            .gap(px(4.))
            .px_2()
            .bg(tokens.surface_raised)
            .border_b_1()
            .border_color(tokens.border_soft)
            .text_xs()
            .when(active, |d| {
                d.text_color(tokens.accent)
                    .font_weight(FontWeight::BOLD)
            })
            .when(!active, |d| d.text_color(tokens.text_secondary))
            .child(
                div()
                    .id(SharedString::from(format!("sticky-group-toggle-{si}")))
                    .w(px(14.))
                    .cursor_pointer()
                    .hover(|d| d.text_color(tokens.text_primary))
                    .child(if collapsed { "▸" } else { "▾" })
                    .on_click(move |_, _, cx| {
                        e_toggle.update(cx, |this, cx| this.toggle_list_sheet(si, cx));
                    }),
            )
            .child(
                div()
                    .id(SharedString::from(format!("sticky-group-{si}")))
                    .flex_1()
                    .min_w_0()
                    .cursor_pointer()
                    .hover(|d| d.text_color(tokens.text_primary))
                    .child(label)
                    .on_click(move |_, _, cx| {
                        e_select.update(cx, |this, cx| this.select_sheet(si, cx));
                    }),
            )
            .into_any_element()
    }

    /// 预览上方的 sheet 页签（可点击切换）。
    pub(crate) fn sheet_tabs_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let Some(book) = self.sheet_book.as_ref() else {
            return div().into_any_element();
        };
        let mut row = h_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(2.))
            .px_2()
            .py(px(3.));
        for (i, sh) in book.sheets.iter().enumerate() {
            let active = i == book.focus_sheet;
            let label = if sh.hits.is_empty() {
                sh.name.clone()
            } else {
                format!("{} ({})", sh.name, sh.hits.len())
            };
            let entity = cx.entity();
            row = row.child(
                div()
                    .id(SharedString::from(format!("sheet-tab-{i}")))
                    .px_2()
                    .py(px(2.))
                    .rounded_sm()
                    .text_xs()
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(tokens.row_selected)
                            .text_color(tokens.text_primary)
                            .font_weight(FontWeight::BOLD)
                    })
                    .when(!active, |d| {
                        d.text_color(tokens.text_secondary)
                            .hover(|d| d.bg(tokens.hover))
                    })
                    .child(label)
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |this, cx| this.select_sheet(i, cx));
                    }),
            );
        }
        row.into_any_element()
    }

    /// 跳到 PDF 第 h 个命中所在的页（与摘要窗口同序）。
    /// 页号表按 (entry, search_gen) 缓存，第一次请求后本地直接命中。
    pub(crate) fn goto_pdf_hit(&mut self, entry_idx: u32, h: usize, cx: &mut Context<Self>) {
        self.snippet_window = h;
        self.pdf_scroll_to = Some(h);
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[pdf] goto entry={entry_idx} h={h} cur_page={} cached={}",
                self.pdf_options.page,
                self.pdf_hit_pages.is_some()
            );
        }
        if let Some((e, g, pages)) = self.pdf_hit_pages.as_ref() {
            if *e == entry_idx && *g == self.search_gen {
                let page = pages.get(h).copied().unwrap_or(0);
                if self.preview.pdf.is_some()
                    && self.pdf_options.page == page
                    && self.preview.pdf.map(|p| p.page) == Some(page)
                {
                    // 已经在目标页：只滚到命中框。
                    self.pdf_jump_pending = None;
                    cx.notify();
                    return;
                }
                self.pdf_options.page = page;
                // 位图还没加载完也先记下目标页，加载完成回调会再进来一次。
                self.pdf_jump_pending = Some((entry_idx, h));
                self.request_preview(cx, false);
                // request_preview 会用搜索命中的 snippet_window 覆盖，重置回目标命中。
                self.snippet_window = h;
                cx.notify();
                return;
            }
        }
        if self.pdf_jump_pending == Some((entry_idx, h)) {
            return; // 同目标请求在途
        }
        let Some(sent) = self.content_query_only(cx) else {
            return;
        };
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        self.pdf_jump_pending = Some((entry_idx, h));
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentPdfHitPages {
                        query: sent,
                        entry_index: entry_idx,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let Ok(findx2_ipc::IpcResponse::ContentPdfHitPages { pages }) = result else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != search_gen_at_req {
                    return;
                }
                if this.pdf_jump_pending.take() != Some((entry_idx, h)) {
                    return;
                }
                if !this
                    .active_workspace_hit()
                    .is_some_and(|hit| hit.entry_idx == entry_idx)
                {
                    return;
                }
                this.pdf_hit_pages =
                    Some((entry_idx, search_gen_at_req, std::rc::Rc::new(pages)));
                this.goto_pdf_hit(entry_idx, h, cx);
            });
        })
        .detach();
    }

    /// 点 xlsx 列表项：滚到该行并选中该格。
    fn goto_sheet_cell(&mut self, sheet_idx: usize, row: usize, col: usize) {
        if let Some(book) = self.sheet_book.as_mut() {
            book.focus_sheet = sheet_idx;
        }
        self.sheet_selected = Some((row, col));
        self.sheet_scroll_to = Some((row, col));
        // 浮层向下展开会占很多行：把命中行「尽量往上滚」（放在顶部下 1 行），
        // 这样浮层能完整显示，不用把网格滚到底才看得见。
        self.sheet_scroll.scroll_to_item_strict_with_offset(
            row,
            gpui_kit::ScrollStrategy::Top,
            1,
        );
    }

    /// 把 PDF 页面视图滚到「当前命中框」附近（命中框可能在同一页多次出现）。
    pub(crate) fn apply_pdf_scroll(&mut self) {
        let (Some(pdf), Some(h)) = (self.preview.pdf, self.pdf_scroll_to) else {
            return;
        };
        let Some((entry, g, pages)) = self.pdf_hit_pages.as_ref() else {
            return;
        };
        if *g != self.search_gen {
            return;
        }
        let Some(hit) = self.active_workspace_hit() else {
            return;
        };
        if *entry != hit.entry_idx {
            return;
        }
        if pages.get(h).copied() != Some(pdf.page) {
            return;
        }
        let Some(first) = pages.iter().position(|&p| p == pdf.page) else {
            return;
        };
        let bi = h.saturating_sub(first);
        let vh = self.pdf_scroll.bounds().size.height.as_f32();
        let Some(r) = self.preview.pdf_highlights.get(bi).cloned() else {
            // 框还没回来（本页框是异步取的）：保留待办，下一帧再试。
            return;
        };
        if vh <= 1.0 {
            // 页面视图还没布局出来：set_offset 会被首次布局清掉，保留待办。
            return;
        }
        let width = if self.preview_options.fit_width {
            (self.actual_preview_width - 24.).max(120.)
        } else {
            pdf.width * self.preview_options.zoom
        };
        let height = width * pdf.height / pdf.width.max(1.);
        let y = r[1] * height / pdf.height.max(1.);
        let target = (y - vh * 0.3).max(0.0);
        self.pdf_scroll
            .set_offset(gpui::point(gpui::px(0.), gpui::px(-target)));
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[pdf-scroll] h={h} box_y={y:.1} vh={vh:.1} target={target:.1}"
            );
        }
        self.pdf_scroll_to = None;
    }

    /// 应用待定位的命中格：纵向滚到行 + 横向把命中列滚进视口。
    /// 必须在 render 里调用：此时能拿到上一帧的真实视口宽，
    /// set_offset 才不会被首次布局（宽=0）覆盖成 0。
    pub(crate) fn apply_sheet_scroll_to(&mut self) {
        let Some((_row, col)) = self.sheet_scroll_to else {
            return;
        };
        let vw = self.sheet_hscroll.bounds().size.width.as_f32();
        if vw <= 1.0 {
            // 还没布局出来：保留待办，下一帧再试。
            return;
        }
        self.sheet_scroll_to = None;
        let x = crate::ui::rich_view::SHEET_GUTTER_W
            + crate::ui::rich_view::SHEET_CELL_W * col as f32;
        // 命中列落在视口左侧 1/3 附近（列宽固定，可直接算）。
        // 注意偏移是**负数**（向左滚）：写成 (x - vw*0.3).min(0) 会把所有
        // 正数目标夹成 0 —— 这正是「横向不跳转」的根因。
        let target = (vw * 0.3 - x).min(0.0);
        self.sheet_hscroll
            .set_offset(gpui::point(gpui::px(target), gpui::px(0.0)));
    }

    /// 实际命中词，按可信度排序：
    /// 1) **全文命中区间**（service 在原文里真正匹配到的片段，最准）
    /// 2) 查询词（整词）
    /// 3) 摘要 `<b>` 片段（兜底——注意它只是窗口，可能含"山东"这类邻近噪声词，
    ///    所以只在 1/2 都没有时才用）
    pub(crate) fn hit_words(&self, cx: &mut Context<Self>) -> Vec<String> {
        let mut words: Vec<String> = Vec::new();
        if !self.full_text.is_empty() && !self.full_spans.is_empty() {
            for &[a, b] in self.full_spans.iter().take(64) {
                if b <= a || b > self.full_text.len() {
                    continue;
                }
                if let Some(w) = self.full_text.get(a..b) {
                    let w = w.trim();
                    if !w.is_empty() && w.len() <= 64 {
                        words.push(w.to_string());
                    }
                }
            }
        }
        let q = self.effective_query(cx);
        words.extend(crate::docx_blocks::content_needles_of(&q));
        if words.is_empty() {
            let (plain, ranges) = search_logic::snippet_plain_and_ranges(&self.preview_snippet);
            for r in ranges.iter().take(16) {
                if let Some(w) = plain.get(r.clone()) {
                    let w = w.trim();
                    if !w.is_empty() && w.len() <= 64 {
                        words.push(w.to_string());
                    }
                }
            }
        }
        words.sort();
        words.dedup();
        words.truncate(32);
        words
    }

    /// 摘要到达后重算 xlsx 命中（与 `hit_words` 同源）。
    fn recompute_sheet_hits(&mut self, cx: &mut Context<Self>) {
        if self.sheet_book.is_none() {
            return;
        }
        let words = self.hit_words(cx);
        let mut total_hits = 0usize;
        if let Some(wb) = self.sheet_book.as_mut() {
            crate::xlsx_blocks::recompute_hits(wb, &words);
            total_hits = wb.sheets.iter().map(|s| s.hits.len()).sum();
        }
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[sheet] words={words:?} hits={total_hits} full_text_len={} full_spans={}",
                self.full_text.len(),
                self.full_spans.len()
            );
        }
        self.refresh_list_cache(cx);
    }

    /// md 块解析（命中上下文自绘用）：pulldown-cmark 纯 Rust，毫秒级。
    pub(crate) fn fetch_md_blocks(&mut self, path: String, cx: &mut Context<Self>) {
        self.md_doc = None;
        self.md_hits.clear();
        self.sheet_book = None;
        self.content_loading = true;
        let model_gen_at_req = self.model_gen;
        cx.spawn(async move |this, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let r = std::fs::read_to_string(&path)
                    .map(|text| crate::markdown_blocks::parse(&text))
                    .map_err(|e| e.to_string());
                let _ = tx.send(r);
            });
            let parsed = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.model_gen != model_gen_at_req {
                    return;
                }
                this.content_loading = false;
                if let Ok(Ok(doc)) = parsed {
                    this.md_doc = Some(doc);
                    this.recompute_md_hits(cx);
                    cx.notify();
                    this.maybe_auto_first_hit(cx);
                }
            });
        })
        .detach();
    }

    /// md 命中：用查询词在 md.plain 内自算（字面 + 拼音）。
    fn recompute_md_hits(&mut self, cx: &mut Context<Self>) {
        self.md_hits.clear();
        let Some(doc) = self.md_doc.as_ref() else {
            return;
        };
        let q = self.effective_query(cx);
        let needles = crate::docx_blocks::content_needles_of(&q);
        if needles.is_empty() {
            return;
        }
        self.md_hits = crate::docx_blocks::match_hits_multi(&doc.plain, &needles);
        self.refresh_list_cache(cx);
    }

    /// docx 富文本块解析（命中上下文自绘用）：纯 Rust、进程内，约 90ms。
    /// 后台线程解析，不卡 UI；代际校验防止旧结果覆盖新目标。
    pub(crate) fn fetch_docx_blocks(&mut self, path: String, cx: &mut Context<Self>) {
        self.docx_gen = self.docx_gen.wrapping_add(1);
        let req_gen = self.docx_gen;
        let model_gen_at_req = self.model_gen;
        self.content_loading = true;
        self.docx_doc = None;
        self.docx_hits.clear();
        self.docx_focus = None;
        self.md_doc = None;
        self.md_hits.clear();
        let legacy_doc = path.to_ascii_lowercase().ends_with(".doc");
        cx.spawn(async move |this, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                // 统一入口：docx / doc(legacy) / odt / ott / msg 都产出块模型，
                // 预览侧只认 DocxDoc，不必为每种格式再写一套渲染器。
                let _ = legacy_doc;
                let r = xdoc_model::parse_docx_any(std::path::Path::new(&path));
                let _ = tx.send(r);
            });
            let parsed = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.docx_gen != req_gen || this.model_gen != model_gen_at_req {
                    return;
                }
                this.content_loading = false;
                match parsed {
                    Ok(Ok(doc)) => {
                        // 未测量项按 0 高会让滚动条/跳转失真，先给统一高度提示。
                        let hint = doc.avg_block_height();
                        this.docx_avg_h = hint;
                        this.docx_hint_restored = false;
                        let doc = std::sync::Arc::new(doc);
                        this.docx_list
                            .reset_with_uniform_height(doc.blocks.len(), gpui::px(hint));
                        this.docx_doc = Some(doc);
                        this.recompute_docx_hits(cx);
                    this.recompute_deck_hits(cx);
                        cx.notify();
                        this.maybe_auto_first_hit(cx);
                    }
                    _ => {
                        // 解析失败：保持 None，渲染回退到纯文本列。
                        this.docx_doc = None;
                    }
                }
            });
        })
        .detach();
    }

    /// 用查询词在 docx.plain 内自算命中（字面 + 拼音对齐）。
    /// 不依赖 service 的 full_spans：两套文本提取器的空白/表格顺序不同，
    /// 跨提取器按字节定位会失败（这是此前"命中列表有、文档内无高亮"的根因）。
    /// Recompute PPTX hit ranges after the query/full text arrives; without
    /// this the deck kept the needles from selection time and later content
    /// searches showed no highlight.
    fn recompute_deck_hits(&mut self, cx: &mut Context<Self>) {
        self.deck_hits.clear();
        let Some(deck) = self.deck.as_ref() else {
            return;
        };
        let q = self.effective_query(cx);
        let needles = crate::docx_blocks::content_needles_of(&q);
        if needles.is_empty() {
            return;
        }
        self.deck_hits = crate::docx_blocks::match_hits_multi(&deck.plain, &needles);
    }

    fn recompute_docx_hits(&mut self, cx: &mut Context<Self>) {
        self.docx_hits.clear();
        let Some(doc) = self.docx_doc.as_ref() else {
            return;
        };
        let q = self.effective_query(cx);
        let needles = crate::docx_blocks::content_needles_of(&q);
        if needles.is_empty() {
            return;
        }
        self.docx_hits = crate::docx_blocks::match_hits_multi(&doc.plain, &needles);
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[docx] query={:?} needles={:?} hits={} plain_len={}",
                q,
                needles,
                self.docx_hits.len(),
                doc.plain.len()
            );
        }
        // 命中定位：默认跳到第一处，避免长文档打开在开头看不到命中。
        self.docx_focus = self
            .docx_hits
            .first()
            .and_then(|r| doc.block_of_offset(r.start));
        self.refresh_list_cache(cx);
    }

    /// 取自渲染 PDF 当前页的命中框（高亮黄框用；失败/无命中静默无高亮）。
    pub(crate) fn fetch_pdf_boxes(&mut self, entry_idx: u32, page: u32, path: String, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Search || self.preview_file.is_some() {
            return;
        }
        let Some(sent) = self.content_query_only(cx) else {
            return;
        };
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentPdfBoxes {
                        query: sent,
                        entry_index: entry_idx,
                        page,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let Ok(findx2_ipc::IpcResponse::ContentPdfBoxes {
                rects,
                page_w: _,
                page_h: _,
            }) = result
            else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != search_gen_at_req {
                    return;
                }
                let cur = this.preview.pdf.map(|p| p.page);
                let cur_path = this.preview.meta.as_ref().map(|m| m.path.clone());
                if cur == Some(page) && cur_path.as_deref() == Some(path.as_str()) {
                    this.preview.pdf_highlights = rects;
                    this.preview.pdf_hl_page = Some(page);
                    this.preview.pdf_hl_path = Some(path);
                    this.preview.pdf_hl_gen = Some(search_gen_at_req);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 图片 OCR 命中框（归一化坐标；失败/未启用/无命中静默无高亮）。
    pub(crate) fn fetch_image_boxes(&mut self, entry_idx: u32, path: String, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Search || self.preview_file.is_some() {
            return;
        }
        let Some(sent) = self.content_query_only(cx) else {
            return;
        };
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentImageBoxes {
                        query: sent,
                        entry_index: entry_idx,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let Ok(findx2_ipc::IpcResponse::ContentImageBoxes { rects }) = result else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != search_gen_at_req {
                    return;
                }
                let cur_path = this.preview.meta.as_ref().map(|m| m.path.clone());
                if cur_path.as_deref() == Some(path.as_str()) {
                    this.preview.image_highlights = rects;
                    this.preview.image_hl_path = Some(path);
                    this.preview.image_hl_gen = Some(search_gen_at_req);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 当前目录里可连续浏览的图片行（保持列表顺序）。
    fn image_rows(&self) -> Vec<usize> {
        if self.workspace.mode != ViewMode::Directory {
            return Vec::new();
        }
        self.workspace
            .rows
            .iter()
            .enumerate()
            .filter(|(_, h)| {
                !h.is_directory
                    && std::path::Path::new(&h.name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| crate::preview::is_image_ext(&e.to_ascii_lowercase()))
                        .unwrap_or(false)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// 当前图片在目录图片列表里的位置：(序号, 总数)，序号从 1 开始。
    fn image_position(&self) -> Option<(usize, usize)> {
        let rows = self.image_rows();
        let selected = self.workspace.selected?;
        let pos = rows.iter().position(|&r| r == selected)?;
        Some((pos + 1, rows.len()))
    }

    /// 上一张 / 下一张：沿目录图片列表循环选择，并把浮层预览切过去。
    pub(crate) fn quicklook_step_media(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Directory || self.preview.kind != PreviewKind::Image {
            return;
        }
        let rows = self.image_rows();
        if rows.is_empty() {
            return;
        }
        let current = self
            .workspace
            .selected
            .and_then(|c| rows.iter().position(|&r| r == c));
        let Some(next) = crate::preview::step_media_position(current, rows.len(), delta) else {
            return;
        };
        let ix = rows[next];
        self.workspace_select(ix, cx);
        self.workspace.table.update(cx, |t, cx| {
            t.set_selected_row(ix, cx);
            t.scroll_to_row(ix, cx);
        });
        // 右栏关着时 preview_active_selection 不装载；浮层必须显式加载。
        if self.quicklook {
            self.request_preview(cx, false);
        }
        cx.notify();
    }

    /// 图片预览工具条：与 PDF 页操作条同一套 20x24 ghost 图标按钮。
    pub(crate) fn render_image_toolbar(&self, state: &PreviewState, cx: &Context<Self>) -> AnyElement {
        let (position, total) = self.image_position().unwrap_or((0, 0));
        let has_list = total > 0;
        h_flex()
            .gap(px(2.))
            .items_center()
            .child(
                Button::new("img-prev-file")
                    .ghost()
                    .icon(Icon::default().path("icons/chevrons-left.svg"))
                    .tooltip("上一张图片（←）")
                    .accessibility_label("上一张图片")
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .disabled(!has_list || !self.preview_state_is_current(state))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.quicklook_step_media(-1, cx)
                    })),
            )
            .child(
                div()
                    .id("image-position-counter")
                    .role(gpui_kit::accesskit::Role::Label)
                    .aria_label(format!("第 {position} / {total} 张图片"))
                    .w(px(38.))
                    .text_xs()
                    .whitespace_nowrap()
                    .child(if has_list {
                        format!("{position}/{total}")
                    } else {
                        "—/—".into()
                    }),
            )
            .child(
                Button::new("img-next-file")
                    .ghost()
                    .icon(Icon::default().path("icons/chevrons-right.svg"))
                    .tooltip("下一张图片（→）")
                    .accessibility_label("下一张图片")
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .disabled(!has_list || !self.preview_state_is_current(state))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.quicklook_step_media(1, cx)
                    })),
            )
            .child(
                Button::new("img-zoom-out")
                    .icon(Icon::default().path("icons/minus.svg"))
                    .ghost()
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .tooltip("缩小（-）")
                    .accessibility_label("缩小")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preview_zoom = (this.preview_zoom / 1.25).clamp(0.1, 8.0);
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .w(px(38.))
                    .whitespace_nowrap()
                    .child(format!("{:.0}%", self.preview_zoom * 100.0)),
            )
            .child(
                Button::new("img-zoom-in")
                    .icon(Icon::default().path("icons/plus.svg"))
                    .ghost()
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .tooltip("放大（+）")
                    .accessibility_label("放大")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preview_zoom = (this.preview_zoom * 1.25).clamp(0.1, 8.0);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("img-zoom-fit")
                    .icon(Icon::default().path("icons/move-horizontal.svg"))
                    .ghost()
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .tooltip("适应窗口（0）")
                    .accessibility_label("适应窗口")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preview_reset_zoom(cx);
                    })),
            )
            .when(self.quicklook, |bar| {
                bar.child(
                    Button::new("img-fullscreen")
                        .ghost()
                        .icon(Icon::default().path(if self.quicklook_fullscreen {
                            "icons/minimize.svg"
                        } else {
                            "icons/maximize.svg"
                        }))
                        .tooltip(if self.quicklook_fullscreen {
                            "还原浮层（Esc）"
                        } else {
                            "全屏浮层（F）"
                        })
                        .accessibility_label("切换全屏浮层")
                        .selected(self.quicklook_fullscreen)
                        .w(px(20.))
                        .h(px(24.))
                        .px_0()
                        .text_xs()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.quicklook_fullscreen = !this.quicklook_fullscreen;
                            cx.notify();
                        })),
                )
            })
            .into_any_element()
    }
}
