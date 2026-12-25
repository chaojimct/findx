//! Virtualized Kit table: shared header/body geometry, resize handles and two scrollbars.
use super::main_window::MainWindow;
use crate::search_logic::{format_size_known, format_time, highlight_segments};
use findx2_ipc::SearchHitDto;
use gpui_kit::component::table::{Column, ColumnSort, TableDelegate, TableState};
use gpui_kit::component::{Icon, IconName, h_flex};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::path::PathBuf;

pub(super) const DEFAULT_WIDTHS: [f32; 4] = [280., 360., 90., 164.];
pub(super) const MIN_WIDTHS: [f32; 4] = [160., 160., 72., 150.];

fn content_badge(label: &'static str, tokens: crate::theme::FindxTokens) -> Div {
    div()
        .ml_1()
        .flex_shrink_0()
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.border_soft)
        .text_xs()
        .text_color(tokens.text_secondary)
        .child(label)
}

pub(super) struct ResultsTable {
    pub hits: Vec<SearchHitDto>,
    /// 剪切板中的路径（规范化 key）：行淡化提示"将移动"。
    pub cut: std::collections::HashSet<String>,
    /// 归一化路径 -> 标签（只存有标签的行）。
    pub tags: std::collections::BTreeMap<String, Vec<crate::tag_ui::RowTag>>,
    pub widths: [f32; 4],
    pub more: bool,
    /// 全文/混合模式时名称列头的后缀标记（`·全文` / `·混合`），低调区分。
    pub content_suffix: SharedString,
    pub owner: WeakEntity<MainWindow>,
}
impl TableDelegate for ResultsTable {
    fn render_tr(
        &mut self,
        row: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let owner = self.owner.clone();
        let right_owner = owner.clone();
        let up_owner = owner.clone();
        let press_owner = owner.clone();
        let hover_owner = owner.clone();
        let painted_scope = owner.read_with(cx, |view, _| view.row_paint_scope(true)).ok().flatten();
        let selected = owner
            .read_with(cx, |view, cx| view.context_row_selected(true, row, cx))
            .unwrap_or(false);
        let press_dir = self
            .hits
            .get(row)
            .filter(|h| h.is_directory)
            .map(|h| PathBuf::from(h.path.clone()));
        let tokens = *cx.global::<crate::theme::FindxTokens>();
        let cut = self
            .hits
            .get(row)
            .is_some_and(|h| {
                self.cut
                    .contains(&crate::file_transfer::path_key(std::path::Path::new(&h.path)))
            });
        let first_tag = self
            .hits
            .get(row)
            .and_then(|h| self.tags.get(&crate::color_tags::tag_key(&h.path)))
            .and_then(|tags| tags.first())
            .cloned();
        div()
            .id(("row", row))
            .on_hover(move |hovering: &bool, _, cx| {
                let _ = hover_owner.update(cx, |view, cx| view.set_result_row_hovered(row, *hovering, cx));
            })
            // 剪切板来源行淡化（粘贴/Ctrl+C 后集合更新即恢复）。
            .when(cut, |v| v.opacity(0.55))
            // Selection is a full-row fill, never an accent underline.
            .border_b_1()
            .border_color(tokens.border_soft)
            .when(selected, |v| v.bg(tokens.row_selected))
            // 第一个标签给整行低饱和底色；选中态保持主题色优先。
            .when_some(first_tag.filter(|_| !selected), |v, tag| {
                v.bg(rgba((tag.color.rgb() << 8) | 0x26))
            })
            .on_mouse_down(MouseButton::Left, move |event, _, cx| {
                let _ = press_owner.update(cx, |view, cx| {
                    if !crate::ui::async_publication::painted_event_current(painted_scope, view.row_paint_scope(true)) {
                        cx.stop_propagation(); return;
                    }
                    view.selection_pointer(true, row, event.modifiers, cx);
                    if !event.modifiers.control && !event.modifiers.shift {
                        view.press_row = Some((true, row, event.position));
                    }
                    if let Some(dir) = press_dir.clone() {
                        view.queue_prefetch(dir, cx);
                    }
                });
            })
            .on_mouse_up(MouseButton::Left, move |event, _, cx| {
                let _ = up_owner.update(cx, |view, cx| {
                    view.collapse_press_selection(true, row, event.modifiers, event.position, cx);
                });
            })
            .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                let valid=right_owner.read_with(cx,|view,_| crate::ui::async_publication::painted_event_current(painted_scope,view.row_paint_scope(true))).unwrap_or(false);
                if !valid { cx.stop_propagation(); }
            })
    }
    fn context_menu(
        &mut self,
        row: usize,
        menu: gpui_kit::component::menu::PopupMenu,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> gpui_kit::component::menu::PopupMenu {
        let owner = self.owner.clone();
        let table = cx.entity();
        cx.defer(move |cx| table.update(cx, |t, cx| t.set_selected_row(row, cx)));
        owner
            .update(cx, |view, cx| {
                view.prepare_context_row(true, row, cx);
                view.file_context_menu(menu, false, window, cx)
            })
            .unwrap_or_else(|_| panic!("menu owner closed during event"))
    }
    fn columns_count(&self, _: &App) -> usize {
        4
    }
    fn rows_count(&self, _: &App) -> usize {
        self.hits.len()
    }
    /// 点列头循环：升序 → 降序 → 默认；由引擎按 `sort:` 重排全量命中。
    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>
    ) -> impl IntoElement {
        let owner = self.owner.clone();
        let (active, descending) = owner
            .read_with(cx, |view, _| {
                view.search_sort_spec()
                    .map(|(c, d)| (c == col_ix, d))
                    .unwrap_or((false, false))
            })
            .unwrap_or((false, false));
        let label: SharedString = match col_ix {
            0 if !self.content_suffix.is_empty() => {
                format!("名称{}", self.content_suffix).into()
            }
            0 => "名称".into(),
            1 => "路径".into(),
            2 => "大小".into(),
            _ => "修改时间".into(),
        };
        let tokens = *cx.global::<crate::theme::FindxTokens>();
        let dbl_owner = self.owner.clone();
        h_flex()
            .id(("th-search-sort", col_ix))
            .w_full()
            .items_center()
            .gap_1()
            .when(col_ix == 2, |v| v.justify_end())
            .cursor_pointer()
            .when(active && col_ix == 2, |v| {
                v.child(
                    Icon::new(if descending {
                        IconName::ArrowDown
                    } else {
                        IconName::ArrowUp
                    })
                    .size_3()
                    .text_color(tokens.accent),
                )
            })
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.text_secondary)
                    .child(label),
            )
            .when(active && col_ix != 2, |v| {
                v.child(
                    Icon::new(if descending {
                        IconName::ArrowDown
                    } else {
                        IconName::ArrowUp
                    })
                    .size_3()
                    .text_color(tokens.accent),
                )
            })
            .on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, _, cx| {
                if event.click_count == 2 {
                    let _ = dbl_owner.update(cx, |view, cx| view.autofit_columns_on_header_dblclick(cx));
                    cx.stop_propagation();
                }
            })
            .on_click(move |_, _, cx| {
                let _ = owner.update(cx, |view, cx| {
                    let next = match view.search_sort_spec() {
                        Some((c, false)) if c == col_ix => ColumnSort::Descending,
                        Some((c, true)) if c == col_ix => ColumnSort::Default,
                        _ => ColumnSort::Ascending,
                    };
                    view.apply_search_sort(col_ix, next, cx);
                });
            })
    }
    fn column(&self, ix: usize, _: &App) -> Column {
        let (key, label): (&str, SharedString) = match ix {
            // 全文/混合模式名称列头加低调后缀（搜索框模式键的列表侧呼应）。
            0 if !self.content_suffix.is_empty() => {
                ("name", format!("名称{}", self.content_suffix).into())
            }
            _ => {
                let (k, l) = [
                    ("name", "名称"),
                    ("path", "路径"),
                    ("size", "大小"),
                    ("mtime", "修改时间"),
                ][ix];
                (k, l.into())
            }
        };
        let mut column = Column::new(key, label)
            .width(px(self.widths[ix]))
            .min_width(px(MIN_WIDTHS[ix]))
            .max_width(px(1600.))
            .movable(false)
            .resizable(true);
        column.align = if ix == 2 {
            TextAlign::Right
        } else {
            TextAlign::Left
        };
        column
    }
    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        let hit = self.hits.get(row)?;
        Some(
            match col {
                0 => hit.name.clone(),
                1 => hit.path.clone(),
                2 => format_size_known(hit.size, hit.mtime, hit.is_directory),
                _ => format_time(hit.mtime),
            }
            .into(),
        )
    }
    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(hit) = self.hits.get(row) else {
            return div().into_any_element();
        };
        let tokens = *cx.global::<crate::theme::FindxTokens>();
        if col == 0 {
            let full_path = hit.path.clone();
            let path_tags = self
                .tags
                .get(&crate::color_tags::tag_key(&hit.path))
                .cloned()
                .unwrap_or_default();
            let tooltip = crate::tag_ui::tooltip_text(&full_path, &path_tags);
            let first_tag = path_tags.first().cloned();
            let menu_open = self
                .owner
                .read_with(cx, |view, _| view.file_menu_is_open())
                .unwrap_or(false);
            return div()
                .id(("search-name-cell", row))
                .when(!menu_open, |view| {
                    view.tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tooltip.clone())
                            .build(window, cx)
                    })
                })
                .flex()
                .items_center()
                .w_full()
                .h_full()
                .min_w_0()
                .overflow_hidden()
                .child(super::shell_thumb::icon_or_fallback(
                    &hit.path,
                    &hit.name,
                    hit.is_directory,
                    tokens,
                    16.,
                ))
                .when_some(first_tag, |cell, tag| {
                    cell.child(
                        div()
                            .ml_1()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .flex_shrink_0()
                            .bg(rgba((tag.color.rgb() << 8) | 0xff)),
                    )
                })
                .child(
                    div()
                        .ml_2()
                        .flex()
                        .items_center()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .children(
                            highlight_segments(&hit.name, &hit.name_highlight)
                                .into_iter()
                                .map(|(text, on)| {
                                    div()
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .when(on, |view| {
                                            view.bg(tokens.hit_bg).text_color(tokens.hit_fg)
                                        })
                                        .child(text.to_owned())
                                }),
                        ),
                )
                // 拼音辅库命中徽标（content: + ascii 拼音查到中文时）。
                .when(hit.pinyin_hit, |view| {
                    view.child(
                        div()
                            .ml_1()
                            .flex_shrink_0()
                            .px_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(tokens.border)
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child("拼"),
                    )
                })
                // 压缩包内条目命中徽标（外层文件是压缩包时）。
                .when(hit.archive_matches > 0, |view| {
                    view.child(
                        div()
                            .ml_1()
                            .flex_shrink_0()
                            .px_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(tokens.border)
                            .bg(tokens.border_soft)
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child(format!("包内 {} 项", hit.archive_matches)),
                    )
                })
                // 内容事实徽标（content 索引 FAST 列）。
                .when(hit.has_macros, |view| {
                    view.child(content_badge("宏", tokens))
                })
                .when(hit.encrypted, |view| {
                    view.child(content_badge("加密", tokens))
                })
                .when(hit.partial, |view| {
                    view.child(content_badge("不完整", tokens))
                })
                .into_any_element();
        }
        let text = match col {
            1 => crate::search_logic::ellipsize_middle_path(&hit.path, 64),
            2 => format_size_known(hit.size, hit.mtime, hit.is_directory),
            _ => format_time(hit.mtime),
        };
        div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .when(col == 2, |v| v.text_right())
            .text_color(tokens.text_secondary)
            .child(text)
            .into_any_element()
    }
    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let label = self.owner.read_with(cx, |view, cx| view.search_empty_message(cx)).unwrap_or_default();
        let unindexed = self
            .owner
            .read_with(cx, |view, cx| view.unindexed_volumes_for_prompt(cx))
            .unwrap_or_default();
        let tokens = *cx.global::<crate::theme::FindxTokens>();
        let owner = self.owner.clone();
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                div()
                    .w_full()
                    .max_w(px(420.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .text_center()
                    .whitespace_normal()
                    .text_color(tokens.text_secondary)
                    .child(label)
                    .when(!unindexed.is_empty(), |this| {
                        this.child(
                            Button::new("search-add-unindexed-volumes")
                                .primary()
                                .h(px(30.))
                                .label("加入索引并重建")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    let owner = owner.clone();
                                    let _ = owner.update(cx, |view, cx| view.one_click_add_index(cx));
                                })),
                        )
                    }),
            )
    }
    fn has_more(&self, _: &App) -> bool {
        self.more
    }
    fn load_more(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        let owner = self.owner.clone();
        cx.defer(move |cx| {
            let _ = owner.update(cx, |view, cx| view.load_next_page(cx));
        });
    }
}
