//! 应用内测速页：当前目录的枚举/过滤/排序耗时，让"卡不卡"可以复现。
use super::MainWindow;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Default)]
pub(super) struct SpeedTest {
    pub(super) running: bool,
    pub(super) report: Option<crate::bench::BenchReport>,
    pub(super) message: Option<String>,
    pub(super) cancel: Arc<AtomicBool>,
}

impl MainWindow {
    pub(crate) fn open_speed_test(&mut self, cx: &mut Context<Self>) {
        if self.speed_test.is_none() {
            self.speed_test = Some(SpeedTest::default());
        }
        if !self
            .speed_test
            .as_ref()
            .is_some_and(|test| test.running)
        {
            self.run_speed_test(cx);
        }
    }

    fn run_speed_test(&mut self, cx: &mut Context<Self>) {
        let Some(test) = self.speed_test.as_mut() else {
            return;
        };
        test.cancel.store(true, Ordering::Release);
        test.cancel = Arc::new(AtomicBool::new(false));
        let cancel = test.cancel.clone();
        test.running = true;
        test.message = Some("正在测量当前目录…".into());
        let root = self.workspace.location.clone();
        cx.spawn(async move |this, cx| {
            let report =
                cx.background_spawn(async move { crate::bench::run(&root, &cancel) })
                    .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(test) = this.speed_test.as_mut() {
                    test.running = false;
                    test.message = None;
                    test.report = Some(report);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn render_speed_test(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let Some(test) = self.speed_test.as_ref() else {
            return div().into_any_element();
        };
        let running = test.running;
        let report = test.report.clone();
        let message = test.message.clone();
        let metric = |label: &'static str, value: String| {
            v_flex()
                .flex_1()
                .min_w(px(120.))
                .gap_1()
                .p_2()
                .rounded_sm()
                .bg(tokens.bg)
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(label),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .child(value),
                )
                .into_any_element()
        };
        let owner = cx.entity();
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
                    .m_4()
                    .p_4()
                    .gap_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.surface_raised)
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::default()
                                    .path("icons/gauge.svg")
                                    .size_4()
                                    .text_color(tokens.accent),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .child("应用内测速"),
                            )
                            .child(
                                Button::new("speed-close")
                                    .ghost()
                                    .label("关闭")
                                    .h(px(24.))
                                    .text_xs()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(test) = this.speed_test.as_mut() {
                                            test.cancel.store(true, Ordering::Release);
                                        }
                                        this.speed_test = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child(report.as_ref().map(|r| r.root.clone()).unwrap_or_default()),
                    )
                    .when_some(report, |card, report| {
                        card.child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .child(metric("条目", format!("{}", report.entries)))
                                .child(metric(
                                    "列举",
                                    format!("{:.1} ms", report.enumerate_ms),
                                ))
                                .child(metric("重排", format!("{:.1} ms", report.sort_ms)))
                                .child(metric(
                                    "行内存",
                                    format!("{:.0} KB", report.rows_bytes as f64 / 1024.0),
                                )),
                        )
                        .child(
                            div()
                                .w_full()
                                .text_xs()
                                .text_color(tokens.text_tertiary)
                                .child(report.summary()),
                        )
                        .when(report.truncated, |card| {
                            card.child(
                                div()
                                    .text_xs()
                                    .text_color(tokens.warning)
                                    .child(format!(
                                        "仅测量前 {} 项（目录过大）",
                                        crate::bench::MAX_ENTRIES
                                    )),
                            )
                        })
                    })
                    .when_some(message, |card, message| {
                        card.child(
                            div()
                                .w_full()
                                .text_xs()
                                .text_color(tokens.text_secondary)
                                .child(message),
                        )
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("speed-run")
                                    .primary()
                                    .label(if running { "测量中…" } else { "重新测速" })
                                    .disabled(running)
                                    .on_click(move |_, _, cx| {
                                        let _ = owner.update(cx, |this, cx| {
                                            this.run_speed_test(cx);
                                        });
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }
}
