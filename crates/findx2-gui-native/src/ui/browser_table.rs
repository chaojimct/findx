//! Virtualized Kit table: shared header/body geometry, resize handles and two scrollbars.

use crate::search_logic::{format_size, format_time};
use findx2_ipc::SearchHitDto;
use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::{Icon, IconName, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::path::PathBuf;

pub(super) const DEFAULT_WIDTHS: [f32; 4] = [360., 104., 112., 170.];
pub(super) const MIN_WIDTHS: [f32; 4] = [180., 88., 88., 150.];

pub(super) struct BrowserTable {
    pub owner: WeakEntity<super::main_window::MainWindow>,
    pub hits: Vec<SearchHitDto>,
    /// 剪切板中的路径（规范化 key）：行淡化提示"将移动"。
    pub cut: std::collections::HashSet<String>,
    /// 标签：归一化路径 -> RowTag 列表（只存有标签的行）。
    pub tags: std::collections::BTreeMap<String, Vec<crate::tag_ui::RowTag>>,
    pub widths: [f32; 4],
    /// 属性列（IPropertyStore；空 = 关闭）。
    pub props: Vec<crate::property_columns::PropertyColumn>,
    pub prop_widths: Vec<f32>,
    /// (文件路径, 属性列序号) → 已格式化值；缺失 = 未读到/读取中。
    /// 以路径为键，排序换行后取值不会错位；目录刷新也不会串行。
    pub prop_values: std::collections::HashMap<(String, usize), String>,
    /// 双栏对比标记：名称小写 -> 「仅左/左新/右新/大小不同」（仅对比开启时非空）。
    pub compare_marks: std::collections::HashMap<String, &'static str>,
    pub more: bool,
    pub allocated: bool,
}

/// App-internal file drag payload: the grabbed rows travel as DTO clones so
/// the drop target does not depend on selection surviving the gesture.
#[derive(Clone, Debug)]
pub(crate) struct FileDragPayload {
    pub hits: Vec<SearchHitDto>,
}

/// Minimal drag ghost: a count label; the platform draws nothing for us.
pub(crate) struct DragGhost {
    pub label: String,
}
impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = *cx.global::<crate::theme::FindxTokens>();
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(t.surface_raised)
            .border_1()
            .border_color(t.border)
            .text_sm()
            .text_color(t.text_primary)
            .child(self.label.clone())
    }
}
impl TableDelegate for BrowserTable {
    fn render_tr(
        &mut self,
        row: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let owner = self.owner.clone();
        let right_owner = owner.clone();
        let up_owner = owner.clone();
        let hover_owner = owner.clone();
        let painted_scope = owner.read_with(cx, |view, _| view.row_paint_scope(false)).ok().flatten();
        let selected = owner
            .read_with(cx, |view, cx| view.context_row_selected(false, row, cx))
            .unwrap_or(false);
        // Drag payload follows the click-selection rule; computed at paint
        // time (mousedown repaints before the drag threshold trips).
        let drag_hits = owner
            .read_with(cx, |view, _| {
                view.drag_hits_for_row(row, &self.hits)
            })
            .unwrap_or_default();
        let drop_dir = self
            .hits
            .get(row)
            .filter(|h| h.is_directory)
            .map(|h| PathBuf::from(h.path.clone()));
        let hover_dir = drop_dir.clone();
        let press_dir = drop_dir.clone();
        let drop_owner = owner.clone();
        let tokens = *cx.global::<crate::theme::FindxTokens>();
        let cut = self
            .hits
            .get(row)
            .is_some_and(|h| {
                self.cut
                    .contains(&crate::file_transfer::path_key(std::path::Path::new(&h.path)))
            });
        let tag = self
            .hits
            .get(row)
            .and_then(|h| self.tags.get(&crate::color_tags::tag_key(&h.path)))
            .and_then(|tags| tags.first())
            .cloned();
        div()
            .id(("row", row))
            .when(cut, |v| v.opacity(0.55))
            .border_b_1()
            .border_color(tokens.border_soft)
            .when(selected, |v| v.bg(tokens.row_selected))
            // 颜色标签用低饱和底色提示；选中态保持主题色优先。
            .when_some(tag.filter(|_| !selected), |v, tag| {
                v.bg(rgba((tag.color.rgb() << 8) | 0x26))
            })
            .on_drag(
                FileDragPayload { hits: drag_hits },
                |payload, _, _, cx| {
                    // 拖过阈值即并行启动系统 CF_HDROP 拖放：拖到资源管理器/桌面为复制，
                    // 拖回应用内仍按 FileDragPayload 完成移动（FINDX_DISABLE_OS_DRAG 可关）。
                    crate::ui::os_drag::begin_os_drag(
                        payload.hits.iter().map(|h| h.path.clone()).collect(),
                    );
                    cx.new(|_| DragGhost {
                        label: format!("移动 {} 项", payload.hits.len().max(1)),
                    })
                },
            )
            .on_drop::<FileDragPayload>(move |payload, _, cx| {
                if let Some(dir) = drop_dir.clone() {
                    let _ = drop_owner.update(cx, |view, cx| {
                        view.drop_files_on_directory(
                            payload.hits.clone(),
                            true,
                            dir,
                            cx,
                        )
                    });
                }
            })
            .on_mouse_down(MouseButton::Left, move |event, _, cx| {
                let _ = owner.update(cx, |view, cx| {
                    if !crate::ui::async_publication::painted_event_current(painted_scope, view.row_paint_scope(false)) {
                        cx.stop_propagation(); return;
                    }
                    view.selection_pointer(false, row, event.modifiers, cx);
                    if !event.modifiers.control && !event.modifiers.shift {
                        view.press_row = Some((false, row, event.position));
                    }
                    // A press is definite interest (double-click navigates
                    // without any mouse move, so hover never fires): warm it.
                    if let Some(dir) = press_dir.clone() {
                        view.queue_prefetch(dir, cx);
                    }
                });
            })
            .on_mouse_up(MouseButton::Left, move |event, _, cx| {
                let _ = up_owner.update(cx, |view, cx| {
                    view.collapse_press_selection(false, row, event.modifiers, event.position, cx);
                });
            })
            .on_hover(move |hovering: &bool, _, cx| {
                if let Some(dir) = hover_dir.clone() {
                    let _ = hover_owner.update(cx, |view, cx| {
                        view.note_directory_hover(dir, *hovering, cx);
                    });
                }
            })
            .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                let valid=right_owner.read_with(cx,|view,_| crate::ui::async_publication::painted_event_current(painted_scope,view.row_paint_scope(false))).unwrap_or(false);
                if !valid { cx.stop_propagation(); }
            })
    }
    /// Header click cycles asc -> desc -> default on a single key: the
    /// widget's own cycle starts with descending and only the tiny icon is
    /// clickable, so the header is owned here and the widget stays unsorted.
    /// Shift+click appends a secondary key (up to 3), flips an existing key,
    /// or replaces the last secondary key when full.
    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>
    ) -> impl IntoElement {
        use super::main_window::workspace::SortField;
        let owner = self.owner.clone();
        let field = if col_ix >= 4 {
            match self.props.get(col_ix - 4) {
                Some(c) => SortField::Prop(c.id.to_string()),
                None => SortField::Name,
            }
        } else {
            match col_ix {
                0 => SortField::Name,
                1 => SortField::Size,
                2 => SortField::Type,
                _ => SortField::Mtime,
            }
        };
        let (pos, descending, total) = owner
            .read_with(cx, |view, _| {
                let terms = view.directory_sort_terms();
                match terms.iter().position(|t| t.field == field) {
                    Some(i) => (Some(i), terms[i].descending, terms.len()),
                    None => (None, false, terms.len()),
                }
            })
            .unwrap_or((None, false, 0));
        let active = pos.is_some();
        // 多列排序时在箭头旁标出优先级 1/2/3。
        let badge: Option<String> = pos
            .filter(|_| total > 1)
            .map(|i| (i + 1).to_string());
        let label = if col_ix >= 4 {
            self.props
                .get(col_ix - 4)
                .map(|c| c.label)
                .unwrap_or("属性")
        } else {
            match col_ix {
                0 => "名称",
                1 => {
                    if self.allocated {
                        "实际占用"
                    } else {
                        "大小"
                    }
                }
                2 => "类型",
                _ => "修改时间",
            }
        };
        let tokens = *cx.global::<crate::theme::FindxTokens>();
        let arrow = || {
            Icon::new(if descending {
                IconName::ArrowDown
            } else {
                IconName::ArrowUp
            })
            .size_3()
            .text_color(tokens.accent)
        };
        h_flex()
            .id(("th-sort", col_ix))
            .w_full()
            .items_center()
            .gap_1()
            .when(col_ix == 1, |v| v.justify_end())
            .cursor_pointer()
            .when(active && col_ix == 1, |v| v.child(arrow()))
            .when_some(badge.clone().filter(|_| col_ix == 1), |v, b| {
                v.child(div().text_xs().text_color(tokens.text_secondary).child(b))
            })
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.text_secondary)
                    .child(label),
            )
            .when(active && col_ix != 1, |v| v.child(arrow()))
            .when_some(badge.filter(|_| col_ix != 1), |v, b| {
                v.child(div().text_xs().text_color(tokens.text_secondary).child(b))
            })
            .on_click(move |event, _, cx| {
                let shift = event.modifiers().shift;
                let _ = owner.update(cx, |view, cx| {
                    view.apply_directory_sort(col_ix, shift, cx);
                });
            })
            .context_menu({
                let owner = self.owner.clone();
                move |menu, window, cx| {
                    owner
                        .update(cx, |view, cx| view.property_header_menu(menu, window, cx))
                        .unwrap()
                }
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
                view.prepare_context_row(false, row, cx);
                view.file_context_menu(menu, false, window, cx)
            })
            .unwrap_or_else(|_| panic!("menu owner closed during event"))
    }
    fn columns_count(&self, _: &App) -> usize {
        4 + self.props.len()
    }
    fn rows_count(&self, _: &App) -> usize {
        self.hits.len()
    }
    fn column(&self, ix: usize, _: &App) -> Column {
        if ix >= 4 {
            let prop = self.props[ix - 4];
            let width = self
                .prop_widths
                .get(ix - 4)
                .copied()
                .unwrap_or(prop.default_width);
            let mut column = Column::new(prop.id, prop.label)
                .width(px(width))
                .min_width(px(64.))
                .max_width(px(600.))
                .movable(false)
                .resizable(true);
            column.align = TextAlign::Left;
            return column;
        }
        let (key, label) = [
            ("name", "名称"),
            ("size", "大小"),
            ("type", "类型"),
            ("mtime", "修改时间"),
        ][ix];
        let mut column = Column::new(
            key,
            if ix == 1 && self.allocated {
                "实际占用"
            } else {
                label
            },
        )
        .width(px(self.widths[ix]))
        .min_width(px(MIN_WIDTHS[ix]))
        .max_width(px(1600.))
        .movable(false)
        .resizable(true);
        column.align = if ix == 1 {
            TextAlign::Right
        } else {
            TextAlign::Left
        };
        column
    }
    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        let hit = self.hits.get(row)?;
        if col >= 4 {
            return Some(
                self.prop_values
                    .get(&(hit.path.clone(), col - 4))
                    .cloned()
                    .unwrap_or_else(|| "—".into())
                    .into(),
            );
        }
        Some(
            match col {
                0 => hit.name.clone(),
                1 => format_size(hit.size, hit.is_directory && hit.size == 0 && !self.allocated),
                2 => type_label(hit),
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
                .id(("browser-name-cell", row))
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
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(
                            StyledText::new(hit.name.clone()).with_highlights(
                                crate::search_logic::highlight_byte_ranges(
                                    &hit.name,
                                    &hit.name_highlight,
                                )
                                .into_iter()
                                .map(|range| {
                                    (
                                        range,
                                        HighlightStyle {
                                            color: Some(tokens.hit_fg),
                                            background_color: Some(tokens.hit_bg),
                                            ..Default::default()
                                        },
                                    )
                                }),
                            ),
                        ),
                )
                .when_some(
                    self.compare_marks
                        .get(&hit.name.to_lowercase())
                        .copied()
                        .filter(|m| !m.is_empty()),
                    |cell, mark| {
                        cell.child(
                            div()
                                .ml_1()
                                .flex_shrink_0()
                                .px_1()
                                .rounded_sm()
                                .text_xs()
                                .text_color(tokens.accent)
                                .bg(tokens.surface_raised)
                                .child(mark),
                        )
                    },
                )
                .into_any_element();
        }
        if col >= 4 {
            let value = self
                .prop_values
                .get(&(hit.path.clone(), col - 4))
                .cloned()
                .unwrap_or_else(|| "…".into());
            return div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .text_color(tokens.text_secondary)
                .child(value)
                .into_any_element();
        }
        let text = match col {
            1 => format_size(hit.size, hit.is_directory && hit.size == 0 && !self.allocated),
            2 => type_label(hit),
            _ => format_time(hit.mtime),
        };
        div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .when(col == 1, |v| v.text_right())
            .when(col > 0, |v| v.text_color(tokens.text_secondary))
            .child(text)
            .into_any_element()
    }
    fn render_empty(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child("空目录（或尚未加载）")
    }
    fn has_more(&self, _: &App) -> bool {
        self.more
    }
}

fn type_label(hit: &SearchHitDto) -> String {
    if hit.is_directory {
        "文件夹".into()
    } else {
        match std::path::Path::new(&hit.name)
            .extension()
            .and_then(|s| s.to_str())
        {
            Some(ext) if !ext.is_empty() => ext.to_ascii_uppercase(),
            _ => "文件".into(),
        }
    }
}

pub(super) fn migrate_widths(widths: [f32; 4], schema: u8) -> [f32; 4] {
    if schema >= 2 {
        widths
    } else {
        [widths[0], widths[1], DEFAULT_WIDTHS[2], widths[2]]
    }
}
#[cfg(test)]
mod column_tests {
    #[test]
    fn old_widths_preserve_name_size_and_date() {
        assert_eq!(
            super::migrate_widths([300., 100., 180., 900.], 0),
            [300., 100., 112., 180.]
        );
    }
}
