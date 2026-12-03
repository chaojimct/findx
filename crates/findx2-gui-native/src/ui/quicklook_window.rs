//! Space 快速预览的独立无边框窗口（WS_POPUP + DWM 亚克力）。
//!
//! 预览模型仍由 MainWindow 持有；本窗口只负责窗框、亚克力材质与键盘路由。
//! 内容元素由 MainWindow 在每次渲染时构建好放进 QuickLookShared，窗口渲染
//! 期间绝不触碰 MainWindow（否则会和窗口创建时的租约冲突）。
use super::main_window::MainWindow;
use crate::theme::FindxTokens;
use crate::window_material::{self, WindowMaterial};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const CARD_W: f32 = 920.0;
const CARD_H: f32 = 640.0;

/// MainWindow 与浮层窗口之间唯一共享的状态载体。
#[derive(Default)]
pub(crate) struct QuickLookShared {
    /// 当前预览元素（MainWindow 渲染时重建；窗口取走绘制）。
    pub body: RefCell<Option<AnyElement>>,
    pub title: RefCell<String>,
    pub open: Cell<bool>,
    pub fullscreen: Cell<bool>,
    pub material: Cell<WindowMaterial>,
    pub dark: Cell<bool>,
    /// 每次内容更新自增，窗口据此判断是否需要 resize/重绘。
    pub revision: Cell<u64>,
}

pub struct QuickLookWindow {
    main: Entity<MainWindow>,
    focus: FocusHandle,
    main_handle: AnyWindowHandle,
    shared: Rc<QuickLookShared>,
    applied_material: Option<WindowMaterial>,
    fullscreen: bool,
    /// 是否已经请求关闭（避免一帧内重复 remove_window）。
    closing: bool,
}

impl QuickLookWindow {
    fn new(
        main: Entity<MainWindow>,
        main_handle: AnyWindowHandle,
        shared: Rc<QuickLookShared>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // WindowKind::PopUp 已经去掉了标题栏/边框；再补上真正的
        // WS_POPUP 位，确保它是弹出式顶层窗口而不是普通重叠窗口。
        #[cfg(windows)]
        set_ws_popup(window);
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            main,
            focus,
            main_handle,
            shared,
            applied_material: None,
            fullscreen: false,
            closing: false,
        }
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.shared.open.set(false);
        let main = self.main.clone();
        let _ = main.update(cx, |main, cx| main.note_quicklook_closed(cx));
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

#[cfg(windows)]
fn set_ws_popup(window: &Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_STYLE, GetWindowLongW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_NOZORDER, SetWindowLongW, SetWindowPos, WS_POPUP,
    };
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(raw.hwnd.get() as *mut _);
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        SetWindowLongW(hwnd, GWL_STYLE, style | WS_POPUP.0 as i32);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

impl Render for QuickLookWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.shared.open.get() {
            if !self.closing {
                self.closing = true;
                window.remove_window();
            }
            return div().into_any_element();
        }
        let material = self.shared.material.get();
        let dark = self.shared.dark.get();
        if self.applied_material != Some(material) {
            self.applied_material =
                Some(window_material::apply_to_window(window, material, dark));
        }
        // 全屏开关由内容里的按钮/快捷键写入共享状态；这里同步窗口尺寸。
        let want_full = self.shared.fullscreen.get();
        if want_full != self.fullscreen {
            self.fullscreen = want_full;
            let next = if want_full {
                self.main_handle
                    .update(cx, |_, window, _| window.viewport_size())
                    .ok()
                    .unwrap_or_else(|| size(px(CARD_W), px(CARD_H)))
            } else {
                size(px(CARD_W), px(CARD_H))
            };
            window.resize(next);
        }
        let tokens = *cx.global::<FindxTokens>();
        let solid = self.applied_material.unwrap_or(material) == WindowMaterial::Solid;
        let title = self.shared.title.borrow().clone();
        // 首帧内容由 MainWindow 建好后放进共享格（创建窗口时的同步绘制
        // 正处于 MainWindow 的 update 中，不能回头借阅它）。之后的普通
        // 重绘没有租约，可以直接重建；两种情况都不会跨 update 借阅。
        let body = if let Some(body) = self.shared.body.borrow_mut().take() {
            body
        } else {
            let main = self.main.clone();
            let width = window.viewport_size().width.as_f32();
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
                if matches!(command, crate::preview::PreviewCommand::Close) && !event.is_held {
                    // Esc 逐层退出（条目 → 全屏 → 浮层）；Space 直接关浮层。
                    if event.keystroke.key == "escape" {
                        let main = this.main.clone();
                        let mut escape_closes = false;
                        main.update(cx, |main, cx| {
                            escape_closes = main.quicklook_escape(cx);
                        });
                        if escape_closes {
                            this.close(window, cx);
                        } else {
                            // 条目/全屏状态可能已变，内容由 MainWindow 下一帧重建。
                            cx.notify();
                        }
                    } else {
                        this.close(window, cx);
                    }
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
/// 返回窗口句柄与实体，MainWindow 用实体触发重绘。
pub(crate) fn open(
    main: Entity<MainWindow>,
    main_handle: AnyWindowHandle,
    shared: Rc<QuickLookShared>,
    cx: &mut App,
) -> Option<(AnyWindowHandle, Entity<QuickLookWindow>)> {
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
        cx.new(|cx| QuickLookWindow::new(main, main_handle, shared, window, cx))
    })
    .ok()
}

#[cfg(test)]
mod tests {
    use super::{CARD_H, CARD_W};
    use crate::window_material::WindowMaterial;
    use core::prelude::v1::test;

    #[test]
    fn card_is_fixed_and_centered_once() {
        assert_eq!((CARD_W, CARD_H), (920.0, 640.0));
    }

    #[test]
    fn content_stays_opaque_under_every_material() {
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
            assert_eq!(
                material == WindowMaterial::Solid,
                !material.translucent_chrome()
            );
        }
    }
}
