//! 第二栏（dual pane）：独立目录列表，可与主栏互相复制/移动。
//! 只画轻量行列表，不另建 DataTable，避免两套选择状态互相抢事件。
use super::MainWindow;
use findx2_ipc::SearchHitDto;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// 另一栏双击的目标：目录进入自身，文件进入所在目录。
pub(super) fn double_click_target(path: &Path, is_dir: bool) -> Option<PathBuf> {
    if is_dir {
        Some(path.to_path_buf())
    } else {
        path.parent().map(Path::to_path_buf)
    }
}

#[derive(Default)]
pub(super) struct DualPane {
    pub location: PathBuf,
    pub rows: Vec<SearchHitDto>,
    pub selected: Option<usize>,
    pub loading: bool,
    pub status: String,
    pub active: bool,
    generation: u64,
    cancel: Arc<AtomicBool>,
}

impl MainWindow {
    pub(super) fn toggle_dual_pane(&mut self, cx: &mut Context<Self>) {
        if self.dual.is_some() {
            if let Some(dual) = self.dual.as_ref() {
                dual.cancel.store(true, Ordering::Release);
            }
            self.dual = None;
            cx.notify();
            return;
        }
        let location = self.workspace.location.clone();
        self.dual = Some(DualPane {
            status: "正在读取另一栏…".into(),
            ..Default::default()
        });
        self.dual_navigate(location, cx);
    }

    pub(super) fn dual_navigate(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(dual) = self.dual.as_mut() else {
            return;
        };
        dual.cancel.store(true, Ordering::Release);
        dual.cancel = Arc::new(AtomicBool::new(false));
        let cancel = dual.cancel.clone();
        dual.generation = dual.generation.wrapping_add(1);
        let generation = dual.generation;
        dual.loading = true;
        dual.selected = None;
        dual.rows.clear();
        dual.status = "正在读取另一栏…".into();
        let show_hidden = self.session.read(cx).prefs.browser_show_hidden;
        cx.spawn(async move |this, cx| {
            let listed = cx
                .background_spawn(async move {
                    crate::browser::list_with_hidden(&path, &cancel, show_hidden, None)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(dual) = this.dual.as_mut() else {
                    return;
                };
                if dual.generation != generation {
                    return;
                }
                dual.loading = false;
                match listed {
                    Ok((path, rows, cap)) => {
                        dual.location = path;
                        dual.status = format!(
                            "{} 项{}",
                            rows.len(),
                            if cap { "（达到上限）" } else { "" }
                        );
                        dual.rows = rows;
                    }
                    Err(error) => dual.status = format!("读取失败：{error}"),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 主栏选中项复制/移动到另一栏。
    pub(super) fn dual_send_from_main(&mut self, cut: bool, cx: &mut Context<Self>) {
        let Some(target) = self.dual.as_ref().map(|d| d.location.clone()) else {
            return;
        };
        let hits = self.selected_file_hits();
        if hits.is_empty() {
            self.transient_file_notice("请先在左栏选择文件".into(), cx);
            return;
        }
        self.drop_files_on_directory(hits, cut, target, cx);
    }

    /// 另一栏选中项复制/移动到主栏当前目录。
    pub(super) fn dual_send_to_main(&mut self, cut: bool, cx: &mut Context<Self>) {
        let Some(dual) = self.dual.as_ref() else {
            return;
        };
        let Some(hit) = dual.selected.and_then(|i| dual.rows.get(i).cloned()) else {
            self.transient_file_notice("请先在右栏选择文件".into(), cx);
            return;
        };
        let target = self.workspace.location.clone();
        self.drop_files_on_directory(vec![hit], cut, target, cx);
    }

    pub(super) fn render_dual_pane(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let Some(dual) = self.dual.as_ref() else {
            return div().into_any_element();
        };
        let location = dual.location.clone();
        let status = dual.status.clone();
        let selected = dual.selected;
        let rows = dual.rows.clone();
        let loading = dual.loading;
        let active = dual.active;
        let entity = cx.entity();
        let mut list = v_flex().w_full().gap(px(0.));
        for (ix, hit) in rows.iter().take(2000).enumerate() {
            let name = hit.name.clone();
            let is_dir = hit.is_directory;
            let path = PathBuf::from(&hit.path);
            let row_owner = entity.clone();
            let icon_name = name.clone();
            list = list.child(
                h_flex()
                    .id(("dual-row", ix))
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py(px(5.))
                    .cursor_pointer()
                    .when(selected == Some(ix), |row| row.bg(tokens.row_selected))
                    .hover(|row| row.bg(tokens.hover))
                    .on_click(move |event, _, cx| {
                        row_owner.update(cx, |this, cx| {
                            if let Some(dual) = this.dual.as_mut() {
                                dual.selected = Some(ix);
                                dual.active = true;
                            }
                            if event.click_count() >= 2
                                && let Some(next) = double_click_target(&path, is_dir)
                            {
                                this.dual_navigate(next, cx);
                            }
                            cx.notify();
                        });
                    })
                    .child(super::super::file_icon::file_icon(&icon_name, is_dir, tokens))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_sm()
                            .child(name),
                    ),
            );
        }
        if rows.is_empty() {
            list = list.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(if loading { "正在读取…" } else { "空目录" }),
            );
        }
        let up = location.parent().map(Path::to_path_buf);
        v_flex()
            .w_full()
            .h_full()
            .min_w_0()
            .min_h_0()
            .bg(tokens.bg)
            .when(!active, |v| v.opacity(0.90))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                if let Some(dual) = this.dual.as_mut() {
                    dual.active = true;
                    cx.notify();
                }
            }))
            .child(
                h_flex()
                    .w_full()
                    .h(px(32.))
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .px_3()
                    .child(
                        Icon::default()
                            .path("icons/columns-2.svg")
                            .size_4()
                            .text_color(if active { tokens.accent } else { tokens.text_secondary }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_sm()
                            .text_color(if active { tokens.text_primary } else { tokens.text_secondary })
                            .child(location.to_string_lossy().into_owned()),
                    )
                    .child(
                        Button::new("dual-up")
                            .ghost()
                            .icon(IconName::ArrowUp)
                            .w(px(22.))
                            .h(px(22.))
                            .px_0()
                            .tooltip("另一栏返回上级")
                            .disabled(up.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(parent) = up.clone() {
                                    this.dual_navigate(parent, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("dual-refresh")
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .w(px(22.))
                            .h(px(22.))
                            .px_0()
                            .tooltip("刷新另一栏")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let path = this
                                    .dual
                                    .as_ref()
                                    .map(|d| d.location.clone())
                                    .unwrap_or_default();
                                this.dual_navigate(path, cx);
                            })),
                    )
                    .child(
                        Button::new("dual-close")
                            .ghost()
                            .icon(IconName::Close)
                            .w(px(22.))
                            .h(px(22.))
                            .px_0()
                            .tooltip("关闭双栏")
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_dual_pane(cx))),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .h(px(28.))
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .child(
                        Button::new("dual-from-main-copy")
                            .ghost()
                            .label("← 复制")
                            .h(px(22.))
                            .text_xs()
                            .tooltip("把左栏选中项复制到这一栏")
                            .on_click(cx.listener(|this, _, _, cx| this.dual_send_from_main(false, cx))),
                    )
                    .child(
                        Button::new("dual-from-main-move")
                            .ghost()
                            .label("← 移动")
                            .h(px(22.))
                            .text_xs()
                            .tooltip("把左栏选中项移动到这一栏")
                            .on_click(cx.listener(|this, _, _, cx| this.dual_send_from_main(true, cx))),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("dual-to-main-copy")
                            .ghost()
                            .label("复制 →")
                            .h(px(22.))
                            .text_xs()
                            .tooltip("把这一栏的选中项复制到左栏当前目录")
                            .disabled(selected.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.dual_send_to_main(false, cx))),
                    )
                    .child(
                        Button::new("dual-to-main-move")
                            .ghost()
                            .label("移动 →")
                            .h(px(22.))
                            .text_xs()
                            .tooltip("把这一栏的选中项移动到左栏当前目录")
                            .disabled(selected.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.dual_send_to_main(true, cx))),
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
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_3()
                    .py_1()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(status),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::double_click_target;
    use core::prelude::v1::test;
    use std::path::{Path, PathBuf};

    #[test]
    fn double_click_enters_directories_and_files_go_to_parent() {
        assert_eq!(
            double_click_target(Path::new(r"C:\A\B"), true),
            Some(PathBuf::from(r"C:\A\B"))
        );
        assert_eq!(
            double_click_target(Path::new(r"C:\A\x.txt"), false),
            Some(PathBuf::from(r"C:\A"))
        );
    }
}
