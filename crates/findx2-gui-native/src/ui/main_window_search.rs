//! 搜索管道：查询构造、排序、执行、表格同步、状态轮询、typeahead、属性列。
//!
//! 从 `main_window.rs` 拆出（952 行）。这是主窗口的「数据流主干」：
//! 输入 → 查询 → 搜索 → 结果 → 表格/状态。UI 渲染在 `main_window_render.rs`，
//! 预览取数在 `main_window_preview.rs`。
//!
//! 拆法沿用同目录既有范式：`use super::*` + `impl MainWindow`。

use super::*;

impl MainWindow {
    pub(crate) fn current_query(&self, cx: &App) -> String {
        let raw = self.search.read(cx).value().to_string();
        let raw = search_logic::apply_content_mode(&raw, self.effective_content_mode(cx));
        search_logic::build_full_query(
            &raw,
            self.type_filter,
            self.time_filter,
            search_logic::today_local(),
            &self.path_prefix,
            &self.size_min,
            &self.size_max,
        )
    }

    /// 设置总开关关时恒为文件名（搜索框模式按钮同步隐藏）。
    pub(crate) fn effective_content_mode(&self, cx: &App) -> ContentDefaultMode {
        let s = self.session.read(cx);
        crate::settings_logic::effective_content_mode(
            s.settings.content_enabled
                && crate::settings_logic::content_index_searchable(&s.content_index.state),
            self.content_mode,
        )
    }

    /// 含 `content:` 且索引未就绪时的状态栏后缀（慢速逐文件提示）。
    /// 就绪/旧服务（状态未知）返回空串。
    fn content_slow_hint(sent_query: &str, content_state: &str) -> &'static str {
        if !sent_query.to_ascii_lowercase().contains("content:") {
            return "";
        }
        match content_state {
            s if s == findx2_ipc::content_state::MISSING => "（全文索引未建，走慢速逐文件）",
            s if s == findx2_ipc::content_state::BUILDING => "（全文索引构建中，结果可能不全）",
            s if s == findx2_ipc::content_state::STALE => "（全文索引过期，建议重建；走慢速）",
            s if s == findx2_ipc::content_state::FAILED => "（全文索引失败，走慢速）",
            _ => "",
        }
    }

    pub(crate) fn set_content_mode(
        &mut self,
        m: ContentDefaultMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.content_mode == m {
            return;
        }
        let from = self.content_mode_glide_px;
        self.content_mode = m;
        self.animate_content_glide(cx, from, crate::settings_logic::content_mode_left(m));
        self.schedule_search(window, cx);
        // 占位提示跟随检索模式（全文顺带提示拼音）。
        let hint: SharedString = m.hint().into();
        self.shown_placeholder_mode = m;
        self.search.update(cx, |input, cx| {
            input.set_placeholder(hint, window, cx);
        });
        cx.notify();
    }

    /// 滑块逐帧滑动：确定性重绘，不依赖声明式动画排期。
    /// 快速连点时只有最新一代跑完，旧任务中途认输。
    fn animate_content_glide(&mut self, cx: &mut Context<Self>, from: f32, to: f32) {
        self.content_mode_glide_gen = self.content_mode_glide_gen.wrapping_add(1);
        let round = self.content_mode_glide_gen;
        cx.spawn(async move |this, cx| {
            let t0 = std::time::Instant::now();
            let total = std::time::Duration::from_millis(
                crate::settings_logic::CONTENT_MODE_GLIDE_MS,
            );
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(16))
                    .await;
                let t = (t0.elapsed().as_secs_f32() / total.as_secs_f32()).min(1.0);
                let eased = crate::ui::motion::ease_in_out_cubic(t);
                let cont = this
                    .update(cx, |this, cx| {
                        if this.content_mode_glide_gen != round {
                            return false;
                        }
                        this.content_mode_glide_px = from + (to - from) * eased;
                        cx.notify();
                        t < 1.0
                    })
                    .unwrap_or(false);
                if !cont {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn schedule_search(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        // 远端/虚拟位置：顶部搜索只筛选当前列表，不混入本地索引结果。
        if self.workspace.mode == ViewMode::Directory
            && self.location_readonly_kind().is_some()
        {
            let query = self.search.read(cx).value().to_string();
            self.filter_readonly_rows(&query, cx);
            return;
        }
        if self.workspace.mode != ViewMode::Search {
            self.workspace_switch(ViewMode::Search, cx);
        }
        self.search_gen = self.search_gen.wrapping_add(1);
        self.search_keyboard.invalidate();
        self.selected = None;
        self.search_selection.clear();
        self.freeze_preview();
        let generation = self.search_gen;
        self._search_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            this.update(cx, |this, cx| {
                if this.search_gen == generation {
                    this.run_search(cx);
                }
            })
            .ok();
        }));
    }

    /// 把搜索选项拼进查询串（只用于发请求；输入框显示不变）。
    /// 修饰符必须前置：混合模式是 `raw | content:raw`，后缀会被挂到 OR 右支，
    /// 主查询的 sort/case 仍是默认，表头看起来点了却毫无效果。
    pub(crate) fn effective_query(&self, cx: &mut Context<Self>) -> String {
        let mut q = self.current_query(cx);
        if q.trim().is_empty() {
            return q;
        }
        // 表头排序覆盖查询串里手写的 sort:，避免叠双重。
        if self.search_sort_spec.is_some() {
            q = crate::search_logic::strip_sort_tokens(&q);
        }
        let mut prefix = String::new();
        if self.search_match_case {
            prefix.push_str("case:1 ");
        }
        if self.search_exact {
            prefix.push_str("exact:1 ");
        } else if self.search_or {
            prefix.push_str("or:1 ");
        }
        if !self.search_wildcard {
            prefix.push_str("glob:0 ");
        }
        if let Some((col, desc)) = self.search_sort_spec {
            if let Some(token) = crate::search_logic::search_sort_token(col, desc) {
                prefix.push_str(token);
                prefix.push(' ');
            }
        }
        if prefix.is_empty() {
            q
        } else {
            format!("{prefix}{q}")
        }
    }

    /// 搜索结果表头当前排序（供 ResultsTable 画箭头）。
    pub(in crate::ui) fn search_sort_spec(&self) -> Option<(usize, bool)> {
        self.search_sort_spec
    }

    /// 搜索页点列头：升序 → 降序 → 默认；立刻重发查询（不走输入防抖）。
    /// 排序交给引擎 `sort:`（search_paged/sort_top_k），GUI 只注入修饰符。
    pub(crate) fn apply_search_sort(
        &mut self,
        col: usize,
        sort: gpui_kit::component::table::ColumnSort,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.mode != ViewMode::Search {
            return;
        }
        if crate::search_logic::search_sort_token(col, false).is_none()
            && !matches!(sort, gpui_kit::component::table::ColumnSort::Default)
        {
            return;
        }
        self.search_sort_spec = match sort {
            gpui_kit::component::table::ColumnSort::Ascending => Some((col, false)),
            gpui_kit::component::table::ColumnSort::Descending => Some((col, true)),
            gpui_kit::component::table::ColumnSort::Default => None,
        };
        if self.current_query(cx).trim().is_empty() {
            self.sync_table(false, cx);
            cx.notify();
            return;
        }
        self.run_search(cx);
    }

    pub(crate) fn run_search(&mut self, cx: &mut Context<Self>) {
        let query = self.effective_query(cx);
        if query.trim().is_empty() {
            self.record_reset("查询变空");
            self.hits_all.clear();
            self.hits.clear();
            self.match_total = 0;
            self.search_selection.clear();
            self.selected = None;
            self.loading = false;
            self.search_keyboard.invalidate();
            self.search_status = "就绪".into();
            // 清空也取消在飞搜索（服务端立刻停扫；无在飞则幂等无操作）。
            // 此前清空后旧扫描继续烧 CPU 且其回包只能靠代检查丢弃。
            let rid = self.search_request_id;
            if rid > 0 {
                let (endpoint, ipc) = self
                    .session
                    .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
                ipc.cancel_search(endpoint, rid);
            }
            self.request_preview(cx, true);
            self.sync_table(true, cx);
            cx.notify();
            return;
        }
        self.page_loading = false;
        self.page_error = false;
        self._page_task = None;
        // Retain published rows and scroll geometry until this generation completes.
        self.record_reset("重新查询");
        self.search_selection.clear();
        self.selected = None;
        // 上一次文件操作/身份核对留下的提示（如「条目已变化或索引尚未更新」）
        // 不能跟着新查询一直挂在状态栏里，用户会以为是本次搜索报错。
        self.file_actions.summary.clear();
        self.freeze_preview();
        // 新查询：上一代的 PDF 跳页待办/页号缓存/滚动待办一律作废。
        // pdf_jump_pending 不带代次，残留会让下一次点击被「同目标在途」直接挡掉。
        self.pdf_jump_pending = None;
        self.pdf_hit_pages = None;
        self.pdf_scroll_to = None;
        self.loading = true;
        self.search_status = "搜索中…".into();
        // 新查询覆盖旧的操作反馈（陈旧的位置/身份警告不再 relevant）。
        self.file_actions.summary.clear();
        let old_generation = self.search_gen;
        self.search_gen = self.search_gen.wrapping_add(1);
        let generation = self.search_gen;
        self.search_keyboard
            .begin(old_generation, generation, &query);
        let (endpoint, pinyin, pinyin_initials, pinyin_full, limit, mix_limit, content_state, ipc) =
            self.session.read_with(cx, |s, _| {
                (
                    s.endpoint.clone(),
                    s.settings.pinyin_default,
                    s.settings.content_pinyin_initials,
                    s.settings.content_pinyin_full,
                    s.settings.search_limit.max(1).min(PAGE_SIZE as u32) as usize,
                    s.settings.content_mix_limit,
                    s.content_index.state.clone(),
                    s.ipc.clone(),
                )
            });
        // PAGE_SIZE is the first-page fetch; search_limit is the ceiling shown in status.
        // 全文/混合模式再按“混合模式内容上限”截断单次取回（防 TopDocs 爆炸）。
        let mode = self.effective_content_mode(cx);
        let fetch = if mode == ContentDefaultMode::Name {
            PAGE_SIZE.min(limit.max(1))
        } else {
            PAGE_SIZE
                .min(limit.max(1))
                .min(mix_limit.max(1) as usize)
        };
        let slow_hint = Self::content_slow_hint(&query, &content_state);
        // P0-1/P0-2：每次击键搜索 request_id +1，会话按输入框固定；
        // 先取消在飞的上一查询（fire-and-forget，service 幂等），防堆积。
        self.search_request_id = self.search_request_id.wrapping_add(1).max(1);
        let rid = self.search_request_id;
        let sid = self.search_session_id;
        if rid > 1 {
            ipc.cancel_search(endpoint.clone(), rid - 1);
        }
        let rx = ipc.search_tracked(
            endpoint,
            query,
            pinyin,
            pinyin_initials,
            pinyin_full,
            fetch,
            0,
            rid,
            sid,
        );
        self._search_task = Some(cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            this.update(cx, |this, cx| {
                if this.search_gen != generation {
                    return;
                }
                // P0-1：过期回包 / 取消确认一律静默丢弃（不清空旧结果、不弹错）。
                match &result {
                    Ok(out)
                        if crate::ipc::is_stale_response(out.request_id, this.search_request_id) =>
                    {
                        return
                    }
                    // 能走到这里说明本代仍是最新（顶部 gen 检查已过）却收到取消确认：
                    // 没有更新查询在途的迹象，立即收掉 loading，状态栏不得永远
                    //「搜索中…」（实测「搜不了」的即时自愈；兜底看门狗在 run_search）。
                    Err(e) if crate::ipc::is_cancelled_err(e) => {
                        this.loading = false;
                        this.search_status = "查询已取消".into();
                        cx.notify();
                        return;
                    }
                    _ => {}
                }
                this.loading = false;
                let mut pending_key = None;
                match result {
                    Ok(out) => {
                        pending_key = this.search_keyboard.publish(generation);
                        this.hits_all = out
                            .hits
                            .into_iter()
                            .map(|mut hit| {
                                hit.path = workspace::display_path(std::path::Path::new(&hit.path));
                                hit
                            })
                            .collect();

                        this.apply_search_tag_filter(cx);
                        this.refresh_list_cache(cx);
                        this.match_total = out.total;
                        let shown = this.hits.len();
                        let total = out.total as usize;
                        let head = if total == 0 {
                            "无匹配".to_string()
                        } else if shown >= total {
                            format!("匹配 {total} 条")
                        } else {
                            format!("匹配 {total} 条，已显示 {shown} 条")
                        };
                        this.search_status = if out.elapsed_ms > 0 {
                            format!("{head}，{} ms{slow_hint}", out.elapsed_ms).into()
                        } else {
                            format!("{head}{slow_hint}").into()
                        };
                    }
                    Err(err) => {
                        // 诊断：搜索失败必须留痕（突发连击下偶发 Error 却无服务端记录，
                        // stderr 是定位 connect/超时/通道三类错误的唯一现场）。
                        eprintln!("[findx-gui] search failed gen={} rid={} err={}", generation, this.search_request_id, err.as_str());
                        this.search_keyboard.invalidate();
                        this.hits_all.clear();
                        this.hits.clear();
                        this.match_total = 0;
                        this.record_reset("查询失败");
                        this.search_selection.clear();
                        this.selected = None;
                        this.search_status = if status_logic::is_service_not_listening(&err) {
                            "服务未运行".into()
                        } else {
                            "搜索失败".into()
                        };
                        this.session.update(cx, |session, _| {
                            session.engine_footer.observe(&Err(err.clone()));
                            session.connected = false;
                            session.last_error = Some(err.clone());
                            session.index_status = status_logic::disconnected_status(&err);
                        });
                        this.request_preview(cx, true);
                    }
                }
                this.search_selection.clear();
                this.selected = None;
                this.sync_table(true, cx);
                if pending_key.is_none() { this.request_preview(cx, true); }
                if let Some(intent) = pending_key {
                    let handle = this.native_window_handle();
                    let owner = cx.weak_entity();
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = owner.update(cx, |this, cx| {
                                if this.search_gen == generation
                                    && this.search_keyboard.ready(generation)
                                {
                                    this.apply_search_key(intent, window, cx);
                                    // Lost focus / new IME composition may reject the queued key.
                                    // Then publish the legitimate no-selection preview, not old data forever.
                                    if this.selected.is_none() { this.request_preview(cx, true); }
                                }
                            });
                        });
                    });
                }
                cx.notify();
            })
            .ok();
        }));
        // 看门狗（P0-1 兜底）：取消/过期分支不回写状态，响应若因竞态彻底未达
        //（连接消失、任务替换、服务端无响应），loading 会永远挂 true——本次
        //「搜不了」的实测形态。16s（> IPC 15s 超时）后按代收口；正常路径
        // 早已清掉 loading，看门狗无事可做。
        let wd_gen = generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(16))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.search_gen == wd_gen && this.loading {
                    this.loading = false;
                    this.search_status = "搜索响应超时（已自动收口）；请重试".into();
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// X2：悬停冻结。指针停在结果行上时拍快照；悬停期间新结果照常进 `self.hits`，
    /// 但列表继续展示快照，页脚提示有新结果；离开结果区后解除冻结并刷新列表。
    ///
    /// 滚轮滚动时指针下的行不停切换（旧行 hover=false / 新行 hover=true）。
    /// 行间移动不算离开：只有短暂延迟后仍无任何行被悬停才解冻；且解冻仅当
    /// 悬停期间确实来过新查询结果（`results_pending_while_hovered`）才重置
    /// 滚动/选中，否则保留滚动位置——否则每滚过一行就被 `sync_table(true)`
    /// 拉回顶部、清掉滚动。
    pub(crate) fn set_result_row_hovered(
        &mut self,
        row: usize,
        hovering: bool,
        cx: &mut Context<Self>,
    ) {
        if hovering {
            self.results_hover_row = Some(row);
            self.results_hover_token = self.results_hover_token.wrapping_add(1);
            if !self.results_hovered {
                self.results_hovered = true;
                let more = self.hits.len() < self.match_total as usize
                    && !self.page_loading
                    && !self.page_error;
                self.frozen_results = Some(crate::ui::main_window::FrozenResults {
                    hits: self.hits.clone(),
                    match_total: self.match_total,
                    more,
                });
                self.results_pending_while_hovered = false;
                cx.notify();
            }
        } else if self.results_hover_row == Some(row) {
            self.results_hover_row = None;
            let token = self.results_hover_token.wrapping_add(1);
            self.results_hover_token = token;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(40))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.results_hover_token == token && this.results_hover_row.is_none() {
                        this.release_results_hover(cx);
                    }
                });
            })
            .detach();
        }
    }

    fn release_results_hover(&mut self, cx: &mut Context<Self>) {
        if !self.results_hovered {
            return;
        }
        self.results_hovered = false;
        self.frozen_results = None;
        let pending = self.results_pending_while_hovered;
        self.results_pending_while_hovered = false;
        self.sync_table(pending, cx);
        cx.notify();
    }

    /// X2：列头双击立即重置为自然列宽并按当前视口宽度适配（无需先去设置页开自动适配）。
    pub(crate) fn autofit_columns_on_header_dblclick(&mut self, cx: &mut Context<Self>) {
        if self.workspace.mode == ViewMode::Search {
            self.session.update(cx, |s, cx| {
                s.prefs.search_fit_columns = true;
                s.prefs.column_widths = None;
                crate::session::persist_prefs(s.prefs.clone(), cx);
            });
        } else if self.workspace.mode == ViewMode::Directory {
            self.session.update(cx, |s, cx| {
                s.prefs.browser_fit_columns = true;
                s.prefs.browser_column_widths = None;
                crate::session::persist_prefs(s.prefs.clone(), cx);
            });
        } else {
            return;
        }
        self.fit_active_columns(self.table_viewport_width, cx);
        cx.notify();
    }

    pub(crate) fn sync_table(&mut self, reset: bool, cx: &mut Context<Self>) {
        let frozen = self.frozen_results.is_some();
        let more_now = self.hits.len() < self.match_total as usize
            && !self.page_loading
            && !self.page_error;
        if frozen {
            if reset {
                self.results_pending_while_hovered = true;
            } else if let Some(f) = self.frozen_results.as_mut() {
                // 追加/过滤刷新不是换查询：把快照同步到最新模型。否则悬停中
                // 滚到底触发翻页，新行永远进不了当前展示的冻结快照。
                f.hits = self.hits.clone();
                f.match_total = self.match_total;
                f.more = more_now;
            }
        }
        let display_hits = if let Some(f) = &self.frozen_results {
            f.hits.clone()
        } else {
            self.hits.clone()
        };
        let more = if let Some(f) = &self.frozen_results {
            f.more
        } else {
            more_now
        };
        let tag_rows = self.tag_row_map(display_hits.iter().map(|h| h.path.as_str()));
        let paths: Vec<String> = display_hits.iter().map(|h| h.path.clone()).collect();
        // 全文/混合模式名称列头加低调后缀（搜索框模式键的列表侧呼应）。
        let content_suffix: SharedString = {
            let enabled = self.session.read(cx).settings.content_enabled;
            if !enabled {
                "".into()
            } else {
                match self.effective_content_mode(cx) {
                    ContentDefaultMode::Content => "·全文".into(),
                    ContentDefaultMode::Mix => "·混合".into(),
                    ContentDefaultMode::Name => "".into(),
                }
            }
        };
        self.table.update(cx, |table, cx| {
            table.delegate_mut().hits = display_hits;
            table.delegate_mut().tags = tag_rows;
            table.delegate_mut().more = more;
            table.delegate_mut().content_suffix = content_suffix;
            if reset && !frozen {
                table.clear_selection(cx);
                table.scroll_to_row(0, cx);
                table.scroll_to_col(0, cx);
            }
            cx.notify();
        });
        self.resolve_tag_keys(paths, cx);
    }

    pub(crate) fn load_next_page(&mut self, cx: &mut Context<Self>) {
        if self.loading
            || self.page_loading
            || self.page_error
            || self.hits_all.len() >= self.match_total as usize
        {
            return;
        }
        self.page_loading = true;
        self.sync_table(false, cx);
        let generation = self.search_gen;
        let offset = self.hits_all.len();
        // 翻页必须与首屏同一套 effective_query（含表头 sort: / case: 等）。
        let query = self.effective_query(cx);
        let (endpoint, pinyin, pinyin_initials, pinyin_full, mix_limit, content_state, ipc) =
            self.session.read_with(cx, |s, _| {
                (
                    s.endpoint.clone(),
                    s.settings.pinyin_default,
                    s.settings.content_pinyin_initials,
                    s.settings.content_pinyin_full,
                    s.settings.content_mix_limit,
                    s.content_index.state.clone(),
                    s.ipc.clone(),
                )
            });
        let fetch = if self.effective_content_mode(cx) == ContentDefaultMode::Name {
            PAGE_SIZE
        } else {
            PAGE_SIZE.min(mix_limit.max(1) as usize)
        };
        let slow_hint = Self::content_slow_hint(&query, &content_state);
        // 翻页沿用当前 request_id/session_id（不自增、不取消；回包照样验旧丢弃）。
        let rid = self.search_request_id;
        let sid = self.search_session_id;
        let rx = ipc.search_tracked(
            endpoint,
            query,
            pinyin,
            pinyin_initials,
            pinyin_full,
            fetch,
            offset,
            rid,
            sid,
        );
        self._page_task = Some(cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != generation || this.hits_all.len() != offset {
                    return;
                }
                // P0-1：翻页回包同样过期/取消丢弃（不置 page_error，避免误报）。
                match &result {
                    Ok(out)
                        if crate::ipc::is_stale_response(out.request_id, this.search_request_id) =>
                    {
                        return
                    }
                    Err(e) if crate::ipc::is_cancelled_err(e) => return,
                    _ => {}
                }
                this.page_loading = false;
                match result {
                    Ok(out) => {
                        if out.hits.is_empty() {
                            this.match_total = this.hits_all.len() as u32;
                        } else {
                            this.hits_all.extend(out.hits.into_iter().map(|mut hit| {
                                hit.path = workspace::display_path(std::path::Path::new(&hit.path));
                                hit
                            }));
                            this.match_total = out.total;

                            this.apply_search_tag_filter(cx);
                        }
                        this.search_status = format!(
                            "匹配 {} 条，已加载 {} 条{slow_hint}",
                            this.match_total,
                            this.hits_all.len()
                        )
                        .into();
                    }
                    Err(err) => {
                        this.page_error = true;
                        this.search_status = if status_logic::is_service_not_listening(&err) {
                            "服务未运行".into()
                        } else {
                            "加载下一页失败，请重新搜索".into()
                        };
                    }
                }
                this.sync_table(false, cx);
                cx.notify();
            });
        }));
    }

    pub(crate) fn schedule_status_poll(&mut self, cx: &mut Context<Self>) {
        self.poll_status(cx);
        self._status_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                if this.update(cx, |this, cx| this.poll_status(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    pub(crate) fn poll_status(&mut self, cx: &mut Context<Self>) {
        // At most one status request. Otherwise the 2s timer can continually
        // supersede a 5s timeout and leave a genuinely offline engine "online".
        if self.status_inflight {
            return;
        }
        self.status_inflight = true;
        self.status_gen = self.status_gen.wrapping_add(1);
        let generation = self.status_gen;
        let (endpoint, ipc, backfill) = self.session.read_with(cx, |s, _| {
            (
                s.endpoint.clone(),
                s.ipc.clone(),
                if s.live {
                    true
                } else {
                    s.settings.enable_metadata_backfill
                },
            )
        });
        self.session
            .update(cx, |s, _| s.engine_footer.set_source(&endpoint));
        let rx = ipc.status(endpoint.clone());
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            this.update(cx, |this, cx| {
                if this.status_gen != generation {
                    return;
                }
                this.status_inflight = false;
                if this.session.read(cx).endpoint != endpoint {
                    return;
                }
                let resume = this.resume_search_when_connected;
                let mut connected_now = false;
                let effective_before = this.effective_content_mode(cx);
                this.session.update(cx, |session, cx| {
                    session.engine_footer.observe(&result);
                    session.connected = session.engine_footer.connected;
                    match result {
                        Ok(resp) => {
                            session.status_raw = serde_json::to_string_pretty(&resp)
                                .unwrap_or_else(|e| e.to_string());
                            session.status_checked = search_logic::format_time(
                                std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_secs(),
                            );
                            session.last_error = None;
                            connected_now = true;
                            session.index_status = status_logic::apply_status(
                                Some(&session.index_status),
                                &resp,
                                backfill,
                            );
                            // 全文索引快照：设置页全文 tab 直接读这里。
                            if let findx2_ipc::IpcResponse::StatusResult {
                                content_state,
                                content_docs,
                                content_bytes,
                                content_scanned,
                                content_extracted,
                                content_skipped,
                                content_failed,
                                content_error,
                                content_detail,
                                content_entry_total,
                                content_dir,
                                content_aux_ini_docs,
                                content_aux_ini_bytes,
                                content_aux_full_docs,
                                content_aux_full_bytes,
                                ocr_enabled,
                                ocr_state,
                                ocr_detail,
                                ocr_progress,
                                ocr_bytes,
                                ocr_total,
                                ocr_version,
                                archive_enabled,
                                archive_state,
                                archive_docs,
                                archive_archives,
                                archive_failed,
                                archive_detail,
                                archive_error,
                                ..
                            } = &resp
                            {
                                session.content_index = crate::session::ContentIndexStatus {
                                    state: content_state.clone(),
                                    detail: content_detail.clone(),
                                    docs: *content_docs,
                                    bytes: *content_bytes,
                                    entry_total: *content_entry_total,
                                    scanned: *content_scanned,
                                    extracted: *content_extracted,
                                    skipped: *content_skipped,
                                    failed: *content_failed,
                                    error: content_error.clone(),
                                    dir: content_dir.clone(),
                                    aux_ini_docs: *content_aux_ini_docs,
                                    aux_ini_bytes: *content_aux_ini_bytes,
                                    aux_full_docs: *content_aux_full_docs,
                                    aux_full_bytes: *content_aux_full_bytes,
                                    ocr_enabled: *ocr_enabled,
                                    ocr_state: ocr_state.clone(),
                                    ocr_detail: ocr_detail.clone(),
                                    ocr_progress: *ocr_progress,
                                    ocr_bytes: *ocr_bytes,
                                    ocr_total: *ocr_total,
                                    ocr_version: ocr_version.clone(),
                                    archive_enabled: *archive_enabled,
                                    archive_state: archive_state.clone(),
                                    archive_docs: *archive_docs,
                                    archive_archives: *archive_archives,
                                    archive_failed: *archive_failed,
                                    archive_detail: archive_detail.clone(),
                                    archive_error: archive_error.clone(),
                                };
                                // 服务状态是 OCR 的唯一真相：off/ready/error 时同步开关；
                                // installing 期间保留用户的“开”，避免进度条中途回弹。
                                if matches!(ocr_state.as_str(), "off" | "ready" | "error") {
                                    session.settings.content_ocr_enabled = *ocr_enabled;
                                }
                                if matches!(archive_state.as_str(), "off" | "ready" | "failed") {
                                    session.settings.archive_enabled = *archive_enabled;
                                }
                            }
                        }
                        Err(err) => {
                            session.connected = false;
                            session.last_error = Some(err.clone());
                            session.index_status = status_logic::disconnected_status(&err);
                            // 服务掉线（崩溃/被停）：构建态必须显式变“中断”，
                            // 否则设置页会永远停在崩溃那一刻的百分比。
                            if session.content_index.state
                                == findx2_ipc::content_state::BUILDING
                            {
                                session.content_index.state =
                                    findx2_ipc::content_state::FAILED.to_string();
                                session.content_index.detail =
                                    "服务已停止，构建中断；再次重建会从断点继续".into();
                            }
                        }
                    }
                    cx.notify();
                });
                if effective_before != this.effective_content_mode(cx)
                    && !this.current_query(cx).trim().is_empty()
                {
                    this.run_search(cx);
                }
                if connected_now && resume {
                    this.resume_search_when_connected = false;
                    if !this.current_query(cx).trim().is_empty() {
                        this.run_search(cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn record_reset(&mut self, reason: &str) {
        self.selection_resets.push(format!(
            "{reason}@{}",
            self.selected
                .map(|i| i.to_string())
                .unwrap_or_else(|| "null".into())
        ));
        if self.selection_resets.len() > 8 {
            let drop = self.selection_resets.len() - 8;
            self.selection_resets.drain(0..drop);
        }
    }

    pub(crate) fn record_key(&mut self, key: &str, decision: &str, after: Option<usize>) {
        self.key_traces.push(format!(
            "keydown key={key} composing=false decision={decision} before={} after={} n={}",
            self.selected
                .map(|i| i.to_string())
                .unwrap_or_else(|| "null".into()),
            after
                .map(|i| i.to_string())
                .unwrap_or_else(|| "null".into()),
            self.hits.len()
        ));
        if self.key_traces.len() > 20 {
            let drop = self.key_traces.len() - 20;
            self.key_traces.drain(0..drop);
        }
    }

    /// 切换文件时清空上一个文件的预览模型与命中列表。
    /// 不清会让「上一个文件」的 sheet/docx/deck/full_text 继续参与列表渲染
    /// （例如 xlsx 的 "E2: ..." 行会卡在 pptx 的预览下面不动）。
    pub(crate) fn clear_preview_models(&mut self) {
        // 代自增：所有在途的异步解析结果立刻作废。
        self.model_gen = self.model_gen.wrapping_add(1);
        self.docx_doc = None;
        self.docx_hits.clear();
        self.docx_focus = None;
        self.md_doc = None;
        self.md_hits.clear();
        self.deck = None;
        self.deck_hits.clear();
        self.deck_error = None;
        self.sheet_book = None;
        self.sheet_selected = None;
        self.sheet_scroll_to = None;
        self.full_text.clear();
        self.full_spans.clear();
        self.full_total = 0;
        self.full_truncated = false;
        self.text_arc = std::sync::Arc::new(String::new());
        self.text_lines = std::sync::Arc::new(Vec::new());
        self.text_spans = std::sync::Arc::new(Vec::new());
        self.text_content_w = 0.0;
        self.snippet_list.clear();
        self.snippet_total = 0;
        self.snippet_list_loading = false;
        self.list_rows = std::rc::Rc::new(Vec::new());
        self.list_hits = 0;
        self.list_collapsed.clear();
        self.list_groups = std::rc::Rc::new(Vec::new());
        // 列表滚动位置也归零（否则新文件的列表停在旧位置）。
        self.list_vscroll
            .scroll_to_item(0, gpui_kit::ScrollStrategy::Top);
        self.preview_snippet.clear();
        self.snippet_window = 0;
    }

    /// type-ahead：当前列表已加载行上的拼音/首字母前缀定位。
    /// 返回 true 表示按键已消费（调用方 stop_propagation）。
    fn typeahead_input(&mut self, ch: char, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.workspace.mode == ViewMode::Directory && self.workspace.filter_expanded {
            return false;
        }
        let now = self.typeahead_epoch.elapsed().as_millis() as u64;
        let Some(query) = self.typeahead.input(ch, now) else {
            return false;
        };
        let (rows, directory) = if self.workspace.mode == ViewMode::Directory {
            (&self.workspace.rows, true)
        } else {
            (&self.hits, false)
        };
        if rows.is_empty() {
            return false;
        }
        let matches = crate::directory_filter::typeahead_matches(rows, &query.text);
        if matches.is_empty() {
            // No hit for this letter. Consume the key so it cannot land in
            // a leftover editor, and keep the one-letter buffer.
            self.typeahead_suggest = None;
            return true;
        }
        self.typeahead_suggest = None;
        let current = if directory {
            self.workspace.selected
        } else {
            self.selected
        };
        let pos = current.and_then(|c| matches.iter().position(|m| *m == c));
        let ix = if query.cycle {
            let next = pos.map(|p| (p + 1) % matches.len()).unwrap_or(0);
            matches[next]
        } else {
            matches[pos.unwrap_or(0)]
        };
        if directory {
            self.workspace_select(ix, cx);
            self.workspace.table.update(cx, |t, cx| {
                t.set_selected_row(ix, cx);
                t.scroll_to_row(ix, cx);
            });
            self.focus_workspace_table(window, cx);
        } else {
            self.set_selected(Some(ix), cx);
            self.table.update(cx, |t, cx| {
                t.set_selected_row(ix, cx);
                t.scroll_to_row(ix, cx);
            });
            self.table.read(cx).focus_handle(cx).focus(window, cx);
        }
        cx.notify();
        true
    }

    /// 文本输入框聚焦时绝不拦截字符/删除键。
    pub(crate) fn typeahead_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.workspace.mode == ViewMode::Directory && self.workspace.filter_expanded {
            return false;
        }
        // The collapsed filter Input stays in the tree. A table refresh after
        // the first jump can leave it focused, so later letters are treated as
        // typing and type-ahead goes dead until the list is clicked.
        if self.workspace.mode == ViewMode::Directory
            && !self.workspace.filter_expanded
            && self
                .workspace
                .filter_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            self.focus_workspace_table(window, cx);
        }
        if self.text_edit_active(window, cx) {
            return false;
        }
        let now = self.typeahead_epoch.elapsed().as_millis() as u64;
        let active = self.typeahead.is_active_at(now);
        match event.keystroke.key.as_str() {
            "escape" if active || self.typeahead_suggest.is_some() => {
                self.typeahead.cancel();
                self.typeahead_suggest = None;
                cx.notify();
                true
            }
            "backspace" if active => {
                self.typeahead_suggest = None;
                let Some(query) = self.typeahead.backspace(now) else {
                    cx.notify();
                    return true;
                };
                let (rows, directory) = if self.workspace.mode == ViewMode::Directory {
                    (&self.workspace.rows, true)
                } else {
                    (&self.hits, false)
                };
                if let Some(ix) = crate::directory_filter::typeahead_matches(rows, &query.text).first().copied() {
                    if directory {
                        self.workspace_select(ix, cx);
                        self.workspace.table.update(cx, |t, cx| {
                            t.set_selected_row(ix, cx);
                            t.scroll_to_row(ix, cx);
                        });
                    } else {
                        self.set_selected(Some(ix), cx);
                        self.table.update(cx, |t, cx| {
                            t.set_selected_row(ix, cx);
                            t.scroll_to_row(ix, cx);
                        });
                    }
                }
                cx.notify();
                true
            }
            key => {
                let mods = &event.keystroke.modifiers;
                let plain = !mods.control && !mods.alt && !mods.platform && !mods.function;
                let mut chars = key.chars();
                if plain && let (Some(ch), None) = (chars.next(), chars.next()) {
                    return self.typeahead_input(ch, window, cx);
                }
                false
            }
        }
    }

    /// 读取偏好里的属性列（未知 id 忽略，宽度夹紧）。
    fn property_columns_from_prefs(
        &self,
        cx: &Context<Self>,
    ) -> (Vec<crate::property_columns::PropertyColumn>, Vec<f32>) {
        let prefs = &self.session.read(cx).prefs;
        let cols: Vec<_> = prefs
            .browser_property_columns
            .iter()
            .filter_map(|id| crate::property_columns::by_id(id))
            .collect();
        let widths = cols
            .iter()
            .enumerate()
            .map(|(i, c)| {
                prefs
                    .browser_property_widths
                    .get(i)
                    .copied()
                    .unwrap_or(c.default_width)
                    .clamp(64., 600.)
            })
            .collect();
        (cols, widths)
    }

    /// 把偏好中的属性列同步到所有目录表格，并触发一次异步读取。
    pub(crate) fn apply_property_columns_to_tables(&mut self, cx: &mut Context<Self>) {
        let (cols, widths) = self.property_columns_from_prefs(cx);
        let mut tables = vec![self.workspace.table.clone()];
        for page in self.workspace.tabs.iter() {
            tables.push(page.table.clone());
        }
        for table in tables {
            table.update(cx, |t, cx| {
                let d = t.delegate_mut();
                d.props = cols.clone();
                d.prop_widths = widths.clone();
                d.prop_values.clear();
                t.refresh(cx);
            });
        }
        self.schedule_property_read(cx);
    }
}
