//! 侧栏与筛选栏的渲染、视图模式切换、主题令牌与类型图标。
//!
//! 从 `main_window.rs` 拆出（175 行）。这一组是「chrome 层」：只读 `MainWindow` 的
//! 筛选/面板状态并渲染，不改业务数据。
//!
//! 拆法沿用同目录既有范式：`use super::*` + `impl MainWindow`。

use super::*;

impl MainWindow {
    pub(crate) fn tokens(cx: &App) -> FindxTokens {
        if cx.has_global::<FindxTokens>() {
            *cx.global::<FindxTokens>()
        } else {
            FindxTokens::for_theme(crate::settings_logic::EffectiveTheme::Light)
        }
    }

    fn type_icon(filter: TypeFilter) -> Icon {
        Icon::default().path(match filter {
            TypeFilter::All => "icons/files.svg",
            TypeFilter::Folder => "icons/folder.svg",
            TypeFilter::File => "icons/file.svg",
            TypeFilter::Doc => "icons/file-text.svg",
            TypeFilter::Image => "icons/image.svg",
            TypeFilter::Video => "icons/film.svg",
            TypeFilter::Audio => "icons/music.svg",
        })
    }

    fn render_section_header(label: &'static str, tokens: FindxTokens) -> impl IntoElement {
        div()
            .w_full()
            .px_2()
            .pt_2()
            .pb_1()
            .text_color(tokens.text_tertiary)
            .text_xs()
            .child(label)
    }

    fn render_filter_row(
        id: SharedString,
        icon: Icon,
        label: &'static str,
        selected: bool,
        tokens: FindxTokens,
        row_width: f32,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        Button::new(id)
            .ghost()
            .w_full()
            .h(px(28.))
            .px_0()
            .accessibility_label(label)
            .selected(selected)
            .on_click(on_click)
            .child(
                h_flex()
                    .w(px(row_width))
                    .h(px(28.))
                    .px_1()
                    .gap_2()
                    .items_center()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |this| this.bg(tokens.row_selected))
                    .when(!selected, |this| {
                        this.hover(|s| s.bg(tokens.row_selected.opacity(0.55)))
                    })
                    .child(
                        div()
                            .w(px(3.))
                            .h(px(12.))
                            .rounded_sm()
                            .when(selected, |this| this.bg(tokens.accent))
                            .when(!selected, |this| this.bg(hsla(0., 0., 0., 0.))),
                    )
                    .child(
                        icon.with_size(gpui_kit::component::Size::Small)
                            .flex_shrink_0()
                            .text_color(if selected {
                                tokens.accent
                            } else {
                                tokens.text_secondary
                            }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_sm()
                            .text_ellipsis()
                            .text_color(if selected {
                                tokens.accent
                            } else {
                                tokens.text_primary
                            })
                            .child(label),
                    ),
            )
    }

    pub(crate) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        let entity = cx.entity();
        let type_section = v_flex()
            .w_full()
            .gap_1()
            .child(Self::render_section_header("类型", tokens))
            .children(TypeFilter::ALL.iter().map(|filter| {
                let selected = self.type_filter == *filter;
                let f = *filter;
                let entity = entity.clone();
                Self::render_filter_row(
                    SharedString::from(format!("type-{}", f.label())),
                    Self::type_icon(f),
                    f.label(),
                    selected,
                    tokens,
                    (self.actual_sidebar_width - 16.).max(88.),
                    move |_, window, cx| {
                        entity.update(cx, |this, cx| {
                            this.type_filter = f;
                            this.schedule_search(window, cx);
                            cx.notify();
                        });
                    },
                )
            }));
        let time_section = v_flex()
            .w_full()
            .gap_1()
            .child(
                div()
                    .w_full()
                    .px_2()
                    .py_2()
                    .child(div().h(px(1.)).w_full().bg(tokens.border_soft)),
            )
            .child(Self::render_section_header("时间", tokens))
            .children(TimeFilter::ALL.iter().map(|filter| {
                let selected = self.time_filter == *filter;
                let f = *filter;
                let entity = entity.clone();
                Self::render_filter_row(
                    SharedString::from(format!("time-{}", f.label())),
                    Icon::new(IconName::Calendar),
                    f.label(),
                    selected,
                    tokens,
                    (self.actual_sidebar_width - 16.).max(88.),
                    move |_, window, cx| {
                        entity.update(cx, |this, cx| {
                            this.time_filter = f;
                            this.schedule_search(window, cx);
                            cx.notify();
                        });
                    },
                )
            }));

        let tag_section = self.render_tag_sidebar_section(cx);

        v_flex()
            .w(px(self.actual_sidebar_width))
            .min_h_0()
            .flex_shrink_0()
            .bg(tokens.surface)
            .overflow_hidden()
            .child(
                v_flex()
                    .id("sidebar-filter-rail")
                    .flex_1()
                    .min_h_0()
                    .px_2()
                    .pt_1()
                    .pb_2()
                    .overflow_y_scrollbar()
                    .child(type_section)
                    .child(time_section)
                    .child(tag_section),
            )
    }
}
