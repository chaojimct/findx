//! 文件夹整理规则对话框：条件 -> 预览 -> 移动/重命名/回收，执行后可撤销
//! （移动/重命名进 Ctrl+Z 栈；回收走回收站，由回收站还原）。
use super::MainWindow;
use super::workspace::ViewMode;
use crate::organizer::{Action, PlannedAction, Rule};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Selectable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::path::PathBuf;

pub(super) struct OrganizerDialog {
    name: Entity<InputState>,
    ext: Entity<InputState>,
    min_mb: Entity<InputState>,
    days: Entity<InputState>,
    target: Entity<InputState>,
    action: Action,
    plan: Vec<PlannedAction>,
    message: Option<String>,
    applied: bool,
}

impl MainWindow {
    pub(crate) fn open_organizer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Directory {
            self.transient_file_notice("整理规则只在目录页可用".into(), cx);
            return;
        }
        if self.organizer.is_some() {
            return;
        }
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("名称包含（可空）"));
        let ext = cx.new(|cx| InputState::new(window, cx).placeholder("jpg,png（可空）"));
        let min_mb = cx.new(|cx| InputState::new(window, cx).placeholder("大于 MB"));
        let days = cx.new(|cx| InputState::new(window, cx).placeholder("早于天数"));
        let target = cx.new(|cx| {
            InputState::new(window, cx).placeholder("目标目录 / 重命名前缀")
        });
        for input in [&name, &ext, &min_mb, &days, &target] {
            let input = input.clone();
            self._subscriptions.push(cx.subscribe(&input, |this, _, _: &InputEvent, cx| {
                this.recompute_organizer(cx);
            }));
        }
        self.organizer = Some(OrganizerDialog {
            name: name.clone(),
            ext,
            min_mb,
            days,
            target,
            action: Action::Move,
            plan: Vec::new(),
            message: None,
            applied: false,
        });
        name.update(cx, |input, cx| input.focus(window, cx));
        self.recompute_organizer(cx);
    }

    fn organizer_rule(&self, cx: &App) -> Rule {
        let Some(dialog) = self.organizer.as_ref() else {
            return Rule::default();
        };
        let min_mb = dialog
            .min_mb
            .read(cx)
            .value()
            .trim()
            .parse::<f64>()
            .unwrap_or(0.0)
            .max(0.0);
        Rule {
            name_contains: dialog.name.read(cx).value().to_string(),
            extensions: dialog.ext.read(cx).value().to_string(),
            min_bytes: (min_mb * 1024.0 * 1024.0) as u64,
            older_than_days: dialog
                .days
                .read(cx)
                .value()
                .trim()
                .parse::<u64>()
                .unwrap_or(0),
            action: dialog.action,
            target: dialog.target.read(cx).value().to_string(),
        }
    }

    pub(super) fn recompute_organizer(&mut self, cx: &mut Context<Self>) {
        if self.organizer.is_none() {
            return;
        }
        let rule = self.organizer_rule(cx);
        let Some(dialog) = self.organizer.as_mut() else {
            return;
        };
        dialog.plan = Vec::new();
        dialog.message = None;
        if self.workspace.mode != ViewMode::Directory {
            return;
        }
        let files: Vec<(PathBuf, u64, u64)> = self
            .workspace
            .rows
            .iter()
            .filter(|h| !h.is_directory)
            .take(5000)
            .map(|h| (PathBuf::from(&h.path), h.size, h.mtime))
            .collect();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let plan = crate::organizer::plan(&rule, &files, now);
        if plan.is_empty() {
            dialog.message = Some(match rule.action {
                Action::Move if rule.target.trim().is_empty() => {
                    "请填写目标目录（不会覆盖同名文件）".into()
                }
                Action::Rename if rule.target.trim().is_empty() => {
                    "请填写重命名前缀".into()
                }
                _ => "当前目录没有满足条件的文件".into(),
            });
        } else {
            dialog.message = Some(format!(
                "预览：{} 项将被{}（同名目标自动跳过）",
                plan.len(),
                rule.action.label()
            ));
        }
        dialog.plan = plan;
        cx.notify();
    }

    pub(super) fn apply_organizer(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.organizer.as_mut() else {
            return;
        };
        if dialog.applied || dialog.plan.is_empty() {
            return;
        }
        dialog.applied = true;
        let plan = dialog.plan.clone();
        let action = dialog.action;
        if action == Action::Recycle {
            let hits: Vec<findx2_ipc::SearchHitDto> = plan
                .iter()
                .map(|p| findx2_ipc::SearchHitDto {
                    name: p
                        .from
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    path: p.from.to_string_lossy().into_owned(),
                    ..Default::default()
                })
                .collect();
            self.organizer = None;
            self.delete_hits_to_recycle_bin(hits, cx);
            return;
        }
        let count = plan.len();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.file_actions.cancel = cancel.clone();
        self.file_actions.busy = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let mut done: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
                    for item in &plan {
                        let Some(to) = item.to.clone() else {
                            continue;
                        };
                        let outcome = if item.action == Action::Rename {
                            std::fs::rename(&item.from, &to)
                                .map_err(|e| format!("{}：{e}", item.from.display()))
                        } else {
                            crate::browser::operate(
                                crate::browser::FileAction::Move,
                                &item.from,
                                &to,
                                &cancel,
                            )
                        };
                        match outcome {
                            Ok(()) => done.push((
                                item.from.clone(),
                                to,
                                item.action == Action::Rename,
                            )),
                            Err(_) => {}
                        }
                    }
                    done
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.file_actions.busy = false;
                this.organizer = None;
                for (from, to, rename) in &result {
                    if *rename {
                        this.record_rename_undo(from.clone(), to.clone(), cx);
                    } else {
                        this.record_move_undo(from.clone(), to.clone(), cx);
                    }
                }
                this.transient_file_notice(
                    format!(
                        "整理完成：{} / {count} 项{}",
                        result.len(),
                        if result.len() == count {
                            "；移动/重命名可用 Ctrl+Z 撤销"
                        } else {
                            "；跳过/失败项保持原样"
                        }
                    ),
                    cx,
                );
                this.workspace_refresh(cx);
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn render_organizer(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let Some(dialog) = self.organizer.as_ref() else {
            return div().into_any_element();
        };
        let field = |label: &'static str, input: &Entity<InputState>| {
            v_flex()
                .flex_1()
                .min_w(px(100.))
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(label),
                )
                .child(Input::new(input).w_full().h(px(28.)))
                .into_any_element()
        };
        let mut rows = v_flex().w_full().gap_0p5();
        for item in dialog.plan.iter().take(80) {
            let from = item
                .from
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| item.from.to_string_lossy().into_owned());
            rows = rows.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .text_xs()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_ellipsis()
                            .text_color(tokens.text_secondary)
                            .child(from),
                    )
                    .child(div().flex_shrink_0().child("→"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_ellipsis()
                            .child(item.display_target()),
                    ),
            );
        }
        let count = dialog.plan.len();
        let message = dialog.message.clone();
        let action = dialog.action;
        let applied = dialog.applied;
        let apply_owner = cx.entity();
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
                    .w(px(640.))
                    .max_w_full()
                    .max_h_full()
                    .m_4()
                    .p_4()
                    .gap_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.surface_raised)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .child("文件夹整理规则 · 预览后应用"),
                            )
                            .child("Esc 取消"),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(field("名称包含", &dialog.name))
                            .child(field("扩展名", &dialog.ext)),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(field("大于 (MB)", &dialog.min_mb))
                            .child(field("早于 (天)", &dialog.days))
                            .child(field("目标目录 / 改名前缀", &dialog.target)),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .children([Action::Move, Action::Rename, Action::Recycle].map(
                                |candidate| {
                                    let owner = apply_owner.clone();
                                    Button::new(SharedString::from(format!(
                                        "organizer-action-{}",
                                        candidate.label()
                                    )))
                                    .ghost()
                                    .label(candidate.label())
                                    .selected(action == candidate)
                                    .on_click(move |_, _, cx| {
                                        owner.update(cx, |this, cx| {
                                            if let Some(dialog) = this.organizer.as_mut() {
                                                dialog.action = candidate;
                                            }
                                            this.recompute_organizer(cx);
                                        })
                                    })
                                },
                            )),
                    )
                    .when_some(message, |view, message| {
                        view.child(
                            div()
                                .w_full()
                                .text_xs()
                                .text_color(tokens.text_secondary)
                                .child(message),
                        )
                    })
                    .child(
                        div()
                            .id("organizer-preview")
                            .w_full()
                            .max_h(px(260.))
                            .overflow_y_scrollbar()
                            .border_1()
                            .border_color(tokens.border_soft)
                            .rounded_sm()
                            .p_2()
                            .child(rows),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("organizer-cancel")
                                    .label("取消")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.organizer = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("organizer-apply")
                                    .primary()
                                    .label(format!("应用到 {count} 项"))
                                    .disabled(count == 0 || applied)
                                    .on_click(move |_, _, cx| {
                                        let _ = apply_owner.update(cx, |this, cx| {
                                            this.apply_organizer(cx);
                                        });
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }
}
