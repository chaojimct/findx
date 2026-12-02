//! Space 快速预览的独立无边框窗口（WS_POPUP + DWM 亚克力）。
//!
//! 预览模型仍由 MainWindow 持有：本窗口只负责窗框、亚克力材质与键盘路由，
//! 内容直接复用 MainWindow 的预览链，避免出现第二套解析/缓存。
use super::main_window::MainWindow;
use crate::session::AppSession;
use crate::theme::FindxTokens;
use crate::window_material::{self, WindowMaterial};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

const CARD_W: f32 = 920.0;
const CARD_H: f32 = 640.0;

pub struct QuickLookWindow {
    main: Entity<MainWindow>,
    session: Entity<AppSession>,
    focus: FocusHandle,
    main_handle: AnyWindowHandle,
    applied_material: Option<WindowMaterial>,
    /// 当前窗口尺寸是否已按全屏开关调整过。
    fullscreen: bool,
    /// 是否已经请求关闭（避免一帧内重复 remove_window）。
    closing: bool,
}

impl QuickLookWindow {
    fn new(
        main: Entity<MainWindow>,
        session: Entity<AppSession>,
        main_handle: AnyWindowHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let view = Self {
            main,
            session,
            focus,
            main_handle,
            applied_material: None,
            fullscreen: false,
            closing: false,
        };
        // 预览模型/选中项变化都必须让浮层重绘；内容由 MainWindow 提供。
        cx.observe(&view.main.clone(), |_, _, cx| cx.notify()).detach();
        view
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.main
            .update(cx, |main, cx| main.close_quicklook(cx));
        window.remove_window();
        let handle = self.main_handle;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
        });
    }

    fn dispatch(&mut self, command: crate::preview::PreviewCommand, cx: &mut Context<Self>) {
        let main = self.main.clone();
        let _ = main.update(cx, |main, cx| {
            main.apply_preview_command(command, false, cx);
        });
        cx.notify();
    }
}

impl Render for QuickLookWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.main.read(cx).quicklook_open() {
            if !self.closing {
                self.closing = true;
                window.remove_window();
            }
            return div().into_any_element();
        }
        let (material, dark) = self.session.read_with(cx, |s, _| {
            (s.prefs.window_material, s.effective_theme().is_dark())
        });
        if self.applied_material != Some(material) {
            self.applied_material =
                Some(window_material::apply_to_window(window, material, dark));
        }
        // 全屏开关由内容里的按钮/快捷键写入 MainWindow；这里同步窗口尺寸。
        let want_full = self.main.read(cx).quicklook_fullscreen();
        if want_full != self.fullscreen {
            self.fullscreen = want_full;
            let size = if want_full {
                self.main_handle
                    .update(cx, |_, window, _| window.viewport_size())
                    .ok()
                    .unwrap_or_else(|| size(px(CARD_W), px(CARD_H)))
            } else {
                size(px(CARD_W), px(CARD_H))
            };
            window.resize(size);
        }
        let tokens = *cx.global::<FindxTokens>();
        let solid = self.applied_material.unwrap_or(material) == WindowMaterial::Solid;
        let title = self
            .main
            .read(cx)
            .quicklook_title()
            .unwrap_or_else(|| "快速预览".to_string());
        let width = window.viewport_size().width.as_f32();
        let body = {
            let main = self.main.clone();
            main.update(cx, |main, cx| main.render_quicklook_body(width, cx))
        };
        let header_bg = if solid {
            tokens.surface
        } else {
            tokens.surface.opacity(0.55)
        };
        v_flex()
            .id("quicklook-window")
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .track_focus(&self.focus)
            .key_context("QuickLook")
            .border_1()
            .border_color(if solid {
                tokens.border
            } else {
                tokens.border.opacity(0.65)
            })
            .when(solid, |view| view.bg(tokens.bg))
            .text_color(tokens.text_primary)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let mods = &event.keystroke.modifiers;
                let Some(command) = crate::preview::preview_command(
                    event.keystroke.key.as_str(),
                    mods.control,
                    mods.alt,
                    mods.platform,
                    mods.function,
                ) else {
                    return;
                };
                cx.stop_propagation();
                if matches!(command, crate::preview::PreviewCommand::Close)
                    && !event.is_held
                {
                    this.close(window, cx);
                    return;
                }
                if matches!(command, crate::preview::PreviewCommand::CopyPath) {
                    let main = this.main.clone();
                    main.update(cx, |main, cx| {
                        main.apply_preview_command(command, event.is_held, cx)
                    });
                    cx.notify();
                    return;
                }
                this.dispatch(command, cx);
            }))
            .child(
                h_flex()
                    .id("quicklook-header")
                    .w_full()
                    .h(px(40.))
                    .flex_shrink_0()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .bg(header_bg)
                    .border_b_1()
                    .border_color(tokens.border.opacity(if solid { 1.0 } else { 0.55 }))
                    .on_mouse_down(MouseButton::Left, |_, window, _| {
                        window.start_window_move();
                    })
                    .child(
                        Icon::new(IconName::Eye)
                            .w(px(14.))
                            .h(px(14.))
                            .text_color(tokens.text_tertiary),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child(title),
                    )
                    .child(
                        Button::new("quicklook-close")
                            .ghost()
                            .icon(Icon::default().path("icons/x.svg"))
                            .tooltip("关闭（Esc / Space）")
                            .accessibility_label("关闭快速预览")
                            .w(px(22.))
                            .h(px(24.))
                            .px_0()
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    ),
            )
            .child(
                // 内容区始终不透明：亚克力只透过标题栏/边框。
                div()
                    .id("quicklook-content")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_hidden()
                    .bg(super::main_window::solid_overlay(tokens.surface, tokens.bg))
                    .child(body),
            )
            .into_any_element()
    }
}

/// 打开（或聚焦）Space 浮层窗口：固定 920x640，只在创建时居中一次。
pub fn open(
    session: Entity<AppSession>,
    main: Entity<MainWindow>,
    main_handle: AnyWindowHandle,
    cx: &mut App,
) -> Option<AnyWindowHandle> {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::centered(
            size(px(CARD_W), px(CARD_H)),
            cx,
        )),
        titlebar: None,
        kind: WindowKind::PopUp,
        focus: true,
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        window_min_size: Some(size(px(CARD_W), px(CARD_H))),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, move |window, cx| {
        let session_for_view = session.clone();
        let main_for_view = main.clone();
        cx.new(|cx| QuickLookWindow::new(main_for_view, session_for_view, main_handle, window, cx))
    })
    .ok()
    .map(|(handle, _)| handle)
}

#[cfg(test)]
mod tests {
    use super::{CARD_H, CARD_W};
    use crate::window_material::WindowMaterial;
    use core::prelude::v1::test;

    #[test]
    fn card_is_fixed_and_centered_once() {
        // P6 约定：固定 920x640；只有首次 open 时 WindowBounds::centered。
        assert_eq!((CARD_W, CARD_H), (920.0, 640.0));
    }

    #[test]
    fn content_stays_opaque_under_every_material() {
        // 标题/边框可以半透明，内容区必须合成到不透明背景。
        let fg: gpui_kit::Hsla = gpui_kit::rgba(0xffffff33).into();
        let bg: gpui_kit::Hsla = gpui_kit::rgba(0x101010ff).into();
        let content = super::super::main_window::solid_overlay(fg, bg);
        let rgba: gpui_kit::Rgba = content.into();
        assert_eq!(rgba.a, 1.0);
        for material in [
            WindowMaterial::Solid,
            WindowMaterial::Mica,
            WindowMaterial::MicaAlt,
            WindowMaterial::AcrylicThin,
            WindowMaterial::AcrylicStandard,
        ] {
            assert_eq!(material == WindowMaterial::Solid, !material.translucent_chrome());
        }
    }
}
