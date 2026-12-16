//! 审批队列窗口：AI 的写操作在这里等用户点头。
//!
//! ## 为什么是独立窗口而不是侧栏
//!
//! - 用户可以把它拖到第二块屏，边看文件边批；
//! - 不打断主搜索（用户可能正在找「AI 说要整理的那批文件」）；
//! - 可置顶，AI 阻塞等待时用户能立刻看到。
//!
//! ## 业务逻辑不在这里
//!
//! 状态机全在 [`crate::approval_ui::ApprovalUi`]（10 个测试覆盖刷新节流、
//! 批量批准、过期视图、选中项维护）。
//! 计划文本转换在 [`crate::approval_preview`]（7 个测试）。
//! 本文件只做两件事：
//! 1. 把状态画出来；
//! 2. 把点击翻译成状态操作。

use crate::approval_preview::plan_preview;
use crate::approval_ui::ApprovalUi;
use crate::theme::FindxTokens;
use findx2_actions::approval::now_ms;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::*;
use std::time::Duration;

/// 刷新间隔：500ms 足够跟手，又不会每帧读盘。
const REFRESH_MS: u64 = 500;

pub struct ApprovalWindow {
    ui: ApprovalUi,
    /// 用户输入给 AI 的备注（可选）。
    note: String,
    /// 上一次操作的结果提示。
    status: String,
    _tick: Task<()>,
}

impl ApprovalWindow {
    pub fn new(_w: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut ui = ApprovalUi::default_location().unwrap_or_else(|| {
            // 拿不到 LOCALAPPDATA 时用一个不会崩的空队列。
            ApprovalUi::new(findx2_actions::approval::ApprovalQueue::new(
                std::env::temp_dir().join("findx-approvals-fallback"),
            ))
        });
        // 启动时归档过期项，避免它们永远占着「历史」。
        ui.refresh(now_ms(), 0);
        ui.archive_expired(now_ms());

        // 后台轮询：AI 可能随时提交新计划。
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(REFRESH_MS))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        this.ui.refresh(now_ms(), REFRESH_MS);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        Self {
            ui,
            note: String::new(),
            status: String::new(),
            _tick: tick,
        }
    }

    fn decide(&mut self, id: &str, approved: bool, cx: &mut Context<Self>) {
        use findx2_actions::approval::Decision;
        let note = if self.note.trim().is_empty() {
            None
        } else {
            Some(self.note.trim().to_string())
        };
        let decision = if approved {
            Decision::Approved
        } else {
            Decision::Denied
        };
        if self.ui.decide(id, decision, note) {
            self.status = format!("已{}", decision.label());
            self.note.clear();
        } else {
            self.status = "处理失败：审批队列文件不可写".into();
        }
        cx.notify();
    }

    fn approve_all(&mut self, cx: &mut Context<Self>) {
        let n = self.ui.approve_all();
        self.status = if n == 0 {
            "没有可批准的项目".into()
        } else {
            format!("已批准 {n} 项")
        };
        cx.notify();
    }

    fn deny_all(&mut self, cx: &mut Context<Self>) {
        let n = self.ui.deny_all();
        self.status = if n == 0 {
            "没有可拒绝的项目".into()
        } else {
            format!("已拒绝 {n} 项")
        };
        cx.notify();
    }

    fn toggle_history(&mut self, cx: &mut Context<Self>) {
        self.ui.toggle_expired();
        self.ui.refresh(now_ms(), 0);
        cx.notify();
    }
}

impl Drop for ApprovalWindow {
    fn drop(&mut self) {
        crate::ui::approval_window_closed();
    }
}

impl Render for ApprovalWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = *cx.global::<FindxTokens>();
        let count = self.ui.pending_count();
        let showing_history = self.ui.showing_expired();

        let mut list = v_flex().gap_2().w_full();
        if self.ui.items().is_empty() {
            list = list.child(
                div()
                    .p_6()
                    .text_color(tokens.text_secondary)
                    .child("没有待审批的 AI 操作。"),
            );
        } else {
            for req in self.ui.items().to_vec() {
                let selected = self.ui.selected().map(|s| s.id == req.id).unwrap_or(false);
                let id_sel = req.id.clone();
                let id_ok = req.id.clone();
                let id_no = req.id.clone();
                list = list.child(
                    v_flex()
                        .id(ElementId::Name(SharedString::from(req.id.clone())))
                        .gap_1()
                        .p_3()
                        .rounded_md()
                        .bg(if selected { tokens.hover } else { tokens.surface })
                        .border_1()
                        .border_color(tokens.border)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.ui.select(&id_sel);
                            cx.notify();
                        }))
                        .child(
                            h_flex()
                                .justify_between()
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(SharedString::from(req.summary.clone())),
                                )
                                .child(
                                    div().text_xs().text_color(tokens.text_secondary).child(
                                        SharedString::from(format!(
                                            "{} · {} 项",
                                            req.client, req.affected_count
                                        )),
                                    ),
                                ),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(tokens.text_secondary)
                                .child(SharedString::from(plan_preview(&req))),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "approve-{}",
                                        req.id
                                    )))
                                    .label("允许")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.decide(&id_ok, true, cx);
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("deny-{}", req.id)))
                                        .label("拒绝")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.decide(&id_no, false, cx);
                                        })),
                                ),
                        ),
                );
            }
        }

        // 历史视图（已过期项，只能看不能批）。
        if showing_history {
            let expired = self.ui.expired().to_vec();
            list = list.child(
                div()
                    .mt_4()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(SharedString::from(format!(
                        "已过期（{}）—— AI 曾请求但未在窗口期内处理",
                        expired.len()
                    ))),
            );
            for req in expired {
                list = list.child(
                    v_flex()
                        .gap_1()
                        .p_2()
                        .rounded_md()
                        .bg(tokens.surface)
                        .opacity(0.7)
                        .child(div().text_sm().child(SharedString::from(req.summary)))
                        .child(
                            div().text_xs().text_color(tokens.text_secondary).child(
                                SharedString::from(format!(
                                    "{} · {} 项 · 已超时",
                                    req.client, req.affected_count
                                )),
                            ),
                        ),
                );
            }
        }

        let status_text = if self.status.is_empty() {
            "批准后 AI 会立即执行；拒绝则不会改动任何文件。".to_string()
        } else {
            self.status.clone()
        };

        v_flex()
            .size_full()
            .bg(tokens.bg)
            .child(
                h_flex()
                    .p_4()
                    .gap_3()
                    .justify_between()
                    .border_b_1()
                    .border_color(tokens.border)
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("AI 操作审批"),
                            )
                            .child(div().text_xs().text_color(tokens.text_secondary).child(
                                SharedString::from(format!(
                                    "{count} 项待处理 · AI 会在此等待，超时自动拒绝"
                                )),
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("approve-all")
                                    .label("全部允许")
                                    .disabled(count == 0)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.approve_all(cx);
                                    })),
                            )
                            .child(
                                Button::new("deny-all")
                                    .label("全部拒绝")
                                    .disabled(count == 0)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.deny_all(cx);
                                    })),
                            )
                            .child(
                                Button::new("history")
                                    .label(if showing_history {
                                        "隐藏历史"
                                    } else {
                                        "查看历史"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_history(cx);
                                    })),
                            ),
                    ),
            )
            .child(div().flex_1().min_h_0().overflow_y_scrollbar().p_4().child(list))
            .child(
                h_flex()
                    .p_3()
                    .gap_2()
                    .border_t_1()
                    .border_color(tokens.border)
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child(SharedString::from(status_text)),
                    ),
            )
    }
}
