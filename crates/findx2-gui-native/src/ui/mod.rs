pub mod async_image;
mod async_publication;
mod browser_table;
pub(crate) mod motion;
pub(super) mod chrome;
mod file_icon;
pub(crate) mod os_drag;
pub(crate) mod shell_thumb;
pub mod main_window;
pub mod quicklook_window;
pub mod pptx_layout;
pub mod welcome_window;
mod native_focus;
mod result_table;
pub mod rich_view;
pub mod settings_window;
pub mod approval_window;
pub mod ui_stall;
pub mod update_card;

use gpui_kit::*;

use crate::cli::LaunchOptions;
use crate::session::AppSession;
use crate::ui::main_window::MainWindow;
use crate::ui::settings_window::SettingsWindow;
use std::sync::atomic::{AtomicBool, Ordering};

static APPROVAL_WINDOW_OPEN: AtomicBool = AtomicBool::new(false);

fn launch_window_size() -> Size<Pixels> {
    if let Ok(raw) = crate::isolation::development_var("FINDX_NATIVE_WINDOW_SIZE") {
        let lowered = raw.to_ascii_lowercase();
        let mut parts = lowered.split('x');
        if let (Some(w), Some(h)) = (parts.next(), parts.next()) {
            if let (Ok(w), Ok(h)) = (w.trim().parse::<f32>(), h.trim().parse::<f32>()) {
                if (560.0..4000.0).contains(&w) && (400.0..3000.0).contains(&h) {
                    return size(px(w), px(h));
                }
            }
        }
    }
    size(px(1100.), px(720.))
}

#[cfg(windows)]
fn set_official_app_user_model_id() {
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    use windows::core::w;
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(w!("FindX.FindX"));
    }
}

pub fn start(opts: LaunchOptions) {
    crate::isolation::configure_storage(opts.official_product);
    if let Err(e)=crate::prefs::migrate_legacy(){eprintln!("FindX legacy preferences retained; import not completed: {e}");}
    let title = opts.window_title().to_string();
    if opts.official_product {
        #[cfg(windows)]
        set_official_app_user_model_id();
    }
    crate::installer_health::checkpoint("create-platform");
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            crate::installer_health::checkpoint("application-run-entered");
            gpui_kit::init(cx);
            // Must run after init (which registers gpui-component's WindowState
            // plugin): our surface style is refined later and wins, removing
            // the opaque white root quad that would block DWM backdrops.
            gpui_kit::base::Root::register_plugin::<crate::window_material::GlassRoot>(
                cx,
                |_, _| crate::window_material::GlassRoot,
            );
            let dark = matches!(
                cx.window_appearance(),
                WindowAppearance::Dark | WindowAppearance::VibrantDark
            );
            let session = cx.new(|_| AppSession::load(&opts, dark));
            session.update(cx, |session, cx| {
                session.apply_theme(cx);
            });

            let roots_session = session.clone();
            cx.spawn(async move |cx| {
                let (roots, wsl_roots, cloud_locations) = cx
                    .background_spawn(async {
                        let (roots, wsl_roots) = crate::prefs::list_available_roots_and_wsl();
                        let cloud_locations =
                            crate::local_locations::discover_local_cloud_locations();
                        (roots, wsl_roots, cloud_locations)
                    })
                    .await;
                crate::wsl_watch_boot::spawn_if_needed(&roots);
                let _ = roots_session.update(cx, |session, cx| {
                    session.available_roots = roots;
                    session.wsl_distro_roots = wsl_roots;
                    session.local_cloud_locations = cloud_locations;
                    cx.notify();
                });
            })
            .detach();

            // 补发「GUI 不在时」攒下的通知。
            //
            // service（Session 0）和 `findx mcp`（AI 宿主进程）都无法直接弹托盘气泡：
            // 前者在 Session 0 没有交互桌面，后者没有 HWND。它们把通知落盘到
            // spool，GUI 启动后在这里补发——这是「通知一定送到用户」的最后一环。
            //
            // 放到 background_spawn 里：spool 读取 + 气泡投递有几十毫秒 IO，
            // 不能阻塞首帧。
            cx.spawn(async move |cx| {
                let (shown, failed) = cx
                    .background_spawn(async {
                        // 用户设置：关掉的类别不弹系统通知（但仍会进应用内列表，
                        // 由 GUI 从 spool 读出来渲染，不在这一步丢弃）。
                        let settings = crate::prefs::load_prefs().notice;
                        let mut d = if matches!(
                            settings.mode,
                            crate::notice_settings::DeliveryMode::InAppOnly
                        ) {
                            // 只落盘不弹窗：补发时把通知留在盘上供应用内展示。
                            findx2_notify::Dispatcher::new(findx2_notify::DispatcherConfig::default())
                        } else {
                            findx2_notify::default_dispatcher()
                        };
                        // 同时读「本机 spool」和「service 的 ProgramData spool」：
                        // service 在 Session 0 攒下的通知只有从这里才能到用户眼前。
                        d.resend_from_dirs(&findx2_notify::resend_source_dirs())
                    })
                    .await;
                if shown > 0 || failed > 0 {
                    eprintln!("FindX: 补发离线通知 成功 {shown} 条，失败 {failed} 条");
                }
            })
            .detach();

            // 启动时若有 AI 提交的待审批计划，直接把审批窗口拉起来。
            //
            // AI 提交时 GUI 可能没开（`findx mcp` 是独立进程），
            // 所以这个检查是必要的——否则用户永远不知道 AI 在等他。
            // 没有待批项时**不**开窗（不打扰）。
            open_approval_window_if_pending(cx);

            let window_size = launch_window_size();
            let bounds = Bounds::centered(None, window_size, cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                focus: !crate::installer_health::active() && crate::isolation::development_var_os("FINDX_NATIVE_USAGE_OPEN").is_none(),
                window_min_size: Some(size(px(560.), px(400.))),
                ..gpui_kit::component::TitleBar::window_options()
            };

            let session_for_window = session.clone();
            let title_for_window = title.clone();
            let _ = gpui_kit::open_window(options, cx, |window, cx| {
                window.set_window_title(&title_for_window);
                if let Some(s) = crate::screenshot_mode::scale() {
                    // E4：GPUI 的 rem 缩放等价于整体 UI 缩放（100%→16px）。
                    window.set_rem_size(gpui_kit::px(16.0 * s));
                }
                cx.new(|cx| MainWindow::new(session_for_window, window, cx))
            })
            .expect("open FindX native window");
            crate::screenshot_mode::schedule_exit(cx);
            crate::installer_health::checkpoint("native-window-created");

            if crate::isolation::development_var_os("FINDX_NATIVE_OPEN_ABOUT").is_some() {
                open_settings_window(session.clone(), cx);
            }

            // 首次启动引导由 MainWindow 以模态遮罩嵌入（不再另开窗口）。

            if opts.official_product {
                schedule_official_auto_check(session.clone(), cx);
            }

            cx.on_window_closed(|cx, _id| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
        });
    crate::prefs::flush_queued_prefs();
}

fn schedule_official_auto_check(session: Entity<AppSession>, cx: &mut App) {
    cx.spawn(async move |cx| {
        cx.background_spawn(async {
            std::thread::sleep(std::time::Duration::from_millis(3500));
        })
        .await;
        let mut should = false;
        let _ = session.update(cx, |session, _| {
            should = crate::update_logic::should_auto_check(
                session.official_product,
                session.settings.auto_check_update,
                session.prefs.last_official_update_check_unix,
            );
        });
        if !should {
            return;
        }
        let current = env!("CARGO_PKG_VERSION").to_string();
        let info = cx
            .background_spawn(async move { crate::update_logic::check_latest_release(&current) })
            .await;
        let _ = session.update(cx, |session, cx| {
            session.update_state.busy = false;
            session.update_state.info = Some(info);
            session.prefs.last_official_update_check_unix = crate::update_logic::now_unix();
            crate::session::persist_prefs(session.prefs.clone(), cx);
            cx.notify();
        });
    })
    .detach();
}

pub fn open_settings_window(session: Entity<AppSession>, cx: &mut App) {
    if let Some(handle) = session.read(cx).settings_window {
        if handle
            .update(cx, |_, window, _| {
                window.activate_window();
            })
            .is_ok()
        {
            return;
        }
    }

    let official = session.read(cx).official_product;
    let live = session.read(cx).live;
    let title = if official {
        "FindX 设置"
    } else if live {
        "FindX2 设置 (native)"
    } else {
        "FindX2 设置 (isolated)"
    };

    let bounds = Bounds::centered(None, size(px(760.), px(680.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(480.), px(520.))),
        ..gpui_kit::component::TitleBar::window_options()
    };
    let session_for_view = session.clone();
    match gpui_kit::open_window(options, cx, |window, cx| {
        window.set_window_title(title);
        cx.new(|cx| SettingsWindow::new(session_for_view, window, cx))
    }) {
        Ok((handle, _)) => {
            session.update(cx, |session, _| {
                session.settings_window = Some(handle);
            });
        }
        Err(err) => eprintln!("findx2-gui-native: failed to open settings: {err:?}"),
    }
}

/// 打开 AI 操作审批窗口。
///
/// ## 为什么按需打开而不是常驻
///
/// 审批窗口常驻会让用户觉得「总有个东西在等我」，而实际上大多数时候
/// 队列是空的。按需打开（托盘红点/菜单点击）符合「有事才找你」的原则。
///
/// 窗口关闭后 AI 仍在等待——计划在文件系统里，用户重新打开就能看到。
/// 这也是队列相对弹窗的核心优势：**不依赖窗口存活**。
pub fn open_approval_window(cx: &mut App) {
    // 托盘点击/启动轮询可能连续触发；同一进程只保留一个审批窗口。
    if APPROVAL_WINDOW_OPEN.swap(true, Ordering::AcqRel) {
        return;
    }
    let bounds = Bounds::centered(None, size(px(720.), px(560.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(480.), px(360.))),
        ..gpui_kit::component::TitleBar::window_options()
    };
    match gpui_kit::open_window(options, cx, |window, cx| {
        window.set_window_title("FindX — AI 操作审批");
        cx.new(|cx| approval_window::ApprovalWindow::new(window, cx))
    }) {
        Ok(_) => {}
        Err(err) => {
            APPROVAL_WINDOW_OPEN.store(false, Ordering::Release);
            eprintln!("findx2-gui-native: failed to open approval window: {err:?}");
        }
    }
}

/// 审批窗口关闭时释放单实例占位。
pub(crate) fn approval_window_closed() {
    APPROVAL_WINDOW_OPEN.store(false, Ordering::Release);
}

/// 启动时若有待审批项，自动打开审批窗口。
///
/// 只在**确实有事**时打扰用户。AI 提交计划时 GUI 可能没开
/// （`findx mcp` 独立进程），所以启动检查是必要的——
/// 否则用户永远不知道 AI 在等他。
pub fn open_approval_window_if_pending(cx: &mut App) {
    let pending = crate::approval_ui::ApprovalUi::default_location()
        .map(|mut ui| {
            ui.refresh(findx2_actions::approval::now_ms(), 0);
            ui.pending_count()
        })
        .unwrap_or(0);
    if pending > 0 {
        open_approval_window(cx);
    }
}

#[cfg(test)]
mod async_chrome_tests;
