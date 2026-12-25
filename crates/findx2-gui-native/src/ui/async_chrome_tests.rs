//! Render-contract regression tests, not physical/continuous-frame acceptance.
#[test]
fn usage_chrome_never_inserts_async_controls_or_duplicates_cancel() {
    let src=include_str!("workspace_pages.rs");
    let toolbar=src.split("fn render_usage_toolbar").nth(1).unwrap().split("pub(super) fn render_workspace_usage").next().unwrap();
    assert!(!toolbar.contains(".when("));
    assert_eq!(toolbar.matches("Button::new(\"cancel-workspace-scan\")").count(),1);
    assert!(!toolbar.contains("usage-index-cancel"));
    for fixed in [".w(px(28.)).h(px(24.))", ".w(px(64.))", ".w(px(104.))", ".w(px(28.)).h(px(28.))"] { assert!(toolbar.contains(fixed), "{fixed}"); }
    assert!(toolbar.contains("this.cancel_engine_usage(cx)"));
    assert!(toolbar.contains("this.workspace.scan_cancel.store(true, Ordering::Release)"));
    assert!(toolbar.contains(".disabled(!(self.workspace.scanning || self.workspace.engine_busy"));
}
#[test]
fn shared_footer_async_polls_cannot_insert_activity_button() {
    let src=include_str!("main_window.rs");
    let footer=src.split("fn render_status_bar").nth(1).unwrap().split("impl Drop").next().unwrap();
    assert!(!footer.contains("ViewMode::Search && self.workspace.scanning"));
    // Converged footer (61203a6): fixed ids, no mode-gated disables or width
    // slots an async poll could hijack for an activity button.
    assert!(footer.contains("footer-operation-summary"));
    assert!(footer.contains("workspace-index-status"));
    assert!(!footer.contains(".disabled("));
    // The true engine warning is retained, not hidden by this layout correction.
    assert!(footer.contains("footer.warning()")); assert!(footer.contains(".tooltip("));
}
#[test]
fn update_async_status_and_progress_have_permanent_reserved_rows() {
    let src=include_str!("update_card.rs");
    assert!(!src.contains(".when_some(model.status"));
    assert!(!src.contains(".when_some(model.progress_text"));
    assert!(src.contains("id(\"update-status\").h(px(20.))"));
    assert!(src.contains("id(\"update-progress\").h(px(20.))"));
    assert!(src.contains(".w(px(192.))"));
    // The bar row itself is permanent; only the fill is conditional.
    assert!(src.contains("id(\"update-progress-bar\")"));
    assert!(src.contains(".h(px(12.))"));
    assert!(src.contains("Progress::new(\"update-progress-fill\")"));
}

#[test] fn window_material_picker_is_wired_end_to_end() {
    let mat = include_str!("../window_material.rs");
    for variant in ["Solid", "Mica", "MicaAlt", "AcrylicThin", "AcrylicStandard"] {
        assert!(mat.contains(variant), "missing material variant {variant}");
    }
    for label in ["纯色", "云母", "云母 Alt", "标准亚克力", "轻薄亚克力"] {
        assert!(mat.contains(label), "missing material label {label}");
    }
    // DWM attribute numbers are stable ABI; gpui-pre-windows only covers
    // SYSTEMBACKDROP on 22621+, so the module probes both attributes itself.
    assert!(mat.contains("38") && mat.contains("1029"),
        "must drive SYSTEMBACKDROP_TYPE with a MICA_EFFECT fallback");
    assert!(mat.contains("SetWindowCompositionAttribute"),
        "tinted acrylics go through the legacy composition path");
    assert!(mat.contains("set_background_appearance"),
        "renderer clear (opaque vs transparent) must follow the material");
    assert!(mat.contains("WindowBackgroundAppearance::Opaque")
        && mat.contains("WindowBackgroundAppearance::MicaBackdrop")
        && mat.contains("WindowBackgroundAppearance::MicaAltBackdrop")
        && mat.contains("WindowBackgroundAppearance::Transparent"),
        "every material needs its renderer-clear mode");
    assert!(mat.contains("apply_to_window"));
    assert!(mat.contains("not(windows)"),
        "off Windows the whole thing must be a no-op");
    // Silent fallbacks are a bug magnet: support is probed, surfaced in the
    // picker, and reported when a switch degrades.
    assert!(mat.contains("OsBackdropSupport") && mat.contains("RtlGetVersion"),
        "OS capability must be probed from ntdll, never assumed");
    assert!(mat.contains("fn supports("),
        "each material must declare whether this OS can honor it");
    assert!(mat.contains("-> Material"),
        "apply must return what actually stuck so the UI can report fallback");

    let prefs = include_str!("../prefs.rs");
    assert!(prefs.contains("pub window_material:"),
        "material must persist in LocalPrefs");
    assert!(prefs.contains("window_material: crate::window_material::WindowMaterial::default()"),
        "old prefs files without the field must load as solid");

    let settings = include_str!("settings_window.rs");
    assert!(settings.contains("window-material-"),
        "appearance tab must render one button per material");
    assert!(settings.contains("fn set_material"),
        "switching must persist + repaint + re-apply to every live window");
    // The full-window root background would cover any backdrop, so it is
    // only painted for solid; inner panes keep their own backgrounds.
    // (Whitespace-compacted: working copies check out CRLF.)
    let compact_settings: String = settings.split_whitespace().collect();
    assert!(compact_settings.contains("Solid,|v|v.bg(tokens.bg)"),
        "settings root must skip its opaque background for materials");
    // Opacity slider: drag repaints live, release persists.
    assert!(settings.contains("material_opacity: Entity<SliderState>"),
        "slider state must live on the settings view");
    assert!(settings.contains("Slider::new(&self.material_opacity)"),
        "appearance card must render the opacity slider");
    assert!(settings.contains("SliderEvent::Change") && settings.contains("SliderEvent::Release"),
        "drags repaint live, only releases touch the disk");
    assert!(mat.contains("clamp_opacity"),
        "slider range must be clamped to a usable band");
    assert!(settings.contains(".disabled(!support.supports(material))"),
        "unsupported materials must be disabled up front, not fail silently");
    assert!(settings.contains("已回退纯色"),
        "a degraded switch must say so in the hint");
    // No cross-window loop: a window taken for dispatch cannot be updated
    // from another handler, so each window converges its own HWND in render.
    assert!(!settings.contains("cx.windows()"),
        "material must not enumerate windows from a dispatch handler");
    assert!(settings.contains("applied_material: None")
        && settings.contains("self.applied_material != Some(material)"),
        "settings window must converge its own backdrop in render");
    assert!(settings.contains("apply_to_window(window, material, dark)"),
        "render convergence must reach the DWM applier with the theme tint");

    let main = include_str!("main_window.rs");
    assert!(main.contains("applied_material: None")
        && main.contains("self.applied_material != Some(material)"),
        "main window must converge its own backdrop in render, not via handles");
    assert!(main.contains(".when(solid_root, |v| v.bg(tokens.bg))"),
        "main root must skip its opaque background for materials");

    let session = include_str!("../session.rs");
    assert!(session.contains("apply_material_translucency"),
        "theme application must add translucent chrome for materials");
    let theme = include_str!("../theme.rs");
    assert!(theme.contains("c.title_bar = set(")
        && theme.contains("c.sidebar = set(")
        && theme.contains("c.status_bar = set("),
        "only frame surfaces go translucent; content stays opaque");
    assert!(theme.contains("cfg!(windows)"),
        "without a compositor backdrop the alpha would only dull colors");

    let search = include_str!("../settings_search.rs");
    assert!(search.contains("\"window_material\""),
        "the picker must be findable from settings search");
}

#[test] fn update_install_is_observable_and_honest() {
    let logic = include_str!("../update_logic.rs");
    // P2: the installer must show its own progress window, never go fully dark.
    assert!(logic.contains("/SILENT /SUPPRESSMSGBOXES /NORESTART"));
    assert!(!logic.contains("VERYSILENT"),
        "VERYSILENT hides the installer window; install progress would be invisible again");
    // P1: fire-and-forget ShellExecuteW is gone; the GUI waits on the process.
    assert!(!logic.contains("ShellExecuteW("),
        "launch must return a process handle via ShellExecuteExW");
    assert!(logic.contains("ShellExecuteExW") && logic.contains("SEE_MASK_NOCLOSEPROCESS"),
        "installer launch must hand back a waitable process");
    assert!(logic.contains("WaitForSingleObject") && logic.contains("GetExitCodeProcess"),
        "the GUI must observe installer exit instead of guessing");
    assert!(logic.contains("run_setup_and_wait") && logic.contains("SetupOutcome"),
        "stages and terminal states must be explicit, not a static hint");
    assert!(logic.contains("SETUP_ROLLBACK_EXIT_CODE") && logic.contains("installed_version_matches"),
        "exit 80 is rollback-not-success; exit 0 still needs the version flip");
    assert!(logic.contains("InstallStage::Launching") && logic.contains("InstallStage::Running")
        && logic.contains("InstallStage::Verifying"),
        "installing card must narrate launch/running/verify");

    let pages = include_str!("settings_window.rs");
    assert!(pages.contains("run_setup_and_wait") && pages.contains("SETUP_WAIT_TIMEOUT"),
        "install must wait on a bounded budget, never kill the installer");
    assert!(pages.contains("SetupOutcome::Committed") && pages.contains("SetupOutcome::RolledBack")
        && pages.contains("SetupOutcome::Failed") && pages.contains("SetupOutcome::Timeout"),
        "every terminal state needs its own hint, not one static line");

    let card = include_str!("update_card.rs");
    assert!(card.contains(".loading("),
        "install bar must be indeterminate: Inno owns the copy loop");
}
#[test]
fn settings_identification_keeps_permanent_rows_and_diagnostics_viewport() {
    let src=include_str!("settings_window.rs");
    let service=src.split("fn render_service_tab").nth(1).unwrap().split("fn render_service_confirm").next().unwrap();
    assert!(!service.contains(".when_some(self.service_snapshot"));
    for id in ["service-hint", "service-path", "service-options", "service-login"] {assert!(service.contains(id));}
    assert!(src.contains("id(\"raw-status-viewport\").h(px(192.))"));
}

#[test] fn tables_retain_until_response_and_terminal_failure_ends_pending() {
 // `run_search` 已拆到 `main_window_search.rs`（god object 拆分）。
 let src=include_str!("main_window_search.rs");
 let start=src.split("fn run_search").nth(1).unwrap().split("let old_generation").next().unwrap();
 let nonempty=start.split("self.page_loading = false").nth(1).unwrap();
 assert!(!nonempty.contains("self.hits.clear()"));
 assert!(nonempty.contains("self.freeze_preview()"));
 let files=include_str!("workspace.rs");
 let pending=files.split("self.workspace.listing = true;").nth(1).unwrap().split("let cancel =").next().unwrap();
 assert!(!pending.contains("rows.clear()")); assert!(pending.contains("freeze_preview"));
 assert!(files.contains("this.workspace.rows_epoch = None;") || files.contains("self.workspace.rows_epoch = None;"));
 for table in [include_str!("result_table.rs"),include_str!("browser_table.rs")] { assert!(table.contains("painted_event_current")); }
}
#[test] fn preview_publishes_payload_and_camera_together_not_loading_placeholder() {
 let src=include_str!("main_window.rs");
 // `request_preview` 已拆到 `main_window_media.rs` 且是该文件的最后一个函数（god object 拆分）；
 // 约束改为扫该文件从锚点到结尾，避免拆分后测试扫不到而静默失效。
 let media = include_str!("main_window_media.rs");
 let request=media.split("fn request_preview").nth(1).unwrap();
 // First paint from a blank slate may show loading; replacing live content
 // with a placeholder (flashing) stays forbidden.
 assert!(!request.contains("PreviewState::loading(")
     || request.contains("matches!(self.preview.kind, PreviewKind::Empty)"),
     "request_preview must only paint a loading placeholder over Empty, never over live content");
 assert!(request.contains("this.preview_options = options;"));
 assert!(request.contains("is_current_generation"));
 // `render_pdf_controls` 已拆到 `main_window_render.rs`（god object 拆分）；
 // 该文件里它后面不再有 `render_diag`，所以扫到 `render_archive_entry_layout` 为止。
 let render_src = include_str!("main_window_render.rs");
 let render=render_src.split("fn render_pdf_controls").nth(1).unwrap().split("fn render_archive_entry_layout").next().unwrap();
 assert!(!render.contains("self.pdf_options"));
 assert!(src.contains(".set_interactive(self.preview_is_current() && !snippet_active)"));
}

#[test] fn usage_terminal_error_rolls_back_published_scope_without_hiding_error() {
 let src=include_str!("workspace.rs");
 let failure=src.split("// A terminal error ends pending navigation too.").nth(1).unwrap().split("let degraded =").next().unwrap();
 assert!(failure.contains("this.cancel_engine_usage(cx)"));
 // scan_status keeps the genuine error (generation-restart maps to its own
 // message, anything else keeps the read-failure text with the cause).
 assert!(failure.contains("this.workspace.scan_status"));
 assert!(failure.contains("format!(\"目录读取失败：{e}\")"));
 assert!(failure.contains("this.workspace.engine_checked = false"));
}

#[test]
fn usage_activation_keeps_map_and_reserves_files_reveal_for_explicit_action() {
    let src=include_str!("workspace.rs");
    let handler=src.split("fn select_usage_node(").nth(1).unwrap().split("#[cfg(debug_assertions)]").next().unwrap();
    assert!(handler.contains("ViewMode::Usage"));
    assert!(handler.contains("Activation::Preview"));
    assert!(!handler.contains("self.workspace_reveal(cx)"));
    assert!(handler.contains("self.preview_active_selection(cx)"));
    let nav=include_str!("workspace_navigation.rs");
    let crumb=nav.split("path-crumb-{index}").nth(1).unwrap().split("path-siblings-{index}").next().unwrap();
    assert!(crumb.contains("this.workspace_navigate("));
    assert!(crumb.contains("this.workspace.mode"));
    assert!(!crumb.contains("file_scope_current"));
}
#[test]
fn usage_toolbar_width_accounts_for_label_padding_and_address_minimum() {
    let src=include_str!("workspace_pages.rs");
    let toolbar=src.split("fn render_usage_toolbar").nth(1).unwrap().split("pub(super) fn render_workspace_usage").next().unwrap();
    for id in ["usage-index-source","usage-index-next","usage-reset-compact"] {
        let b=toolbar.split(&format!("Button::new(\"{id}\")")).nth(1).unwrap().split(".on_click").next().unwrap();
        assert!(b.contains("Size::XSmall"));assert!(b.contains(if id=="usage-reset-compact" {".px_2()"} else {".px_0()"}));assert!(b.contains(".flex_shrink_0()"));
    }
    assert!(toolbar.contains(".min_w(px(120.))"));
}

#[test] fn actual_cancel_restores_published_scan_even_when_only_depth_data_arrived(){
 let s=include_str!("workspace.rs");let f=s.split("fn cancel_engine_usage(").nth(1).unwrap().split("fn select_engine_usage_source").next().unwrap();
 assert!(f.contains("usage_depth_pending || self.workspace.usage_pending_from.is_some()"));
 assert!(f.contains("cancel_pending_layout"));assert!(f.contains("self.workspace.scan=Some(scan.clone())"));
 assert!(f.contains("usage_scene_loaded_depth"));assert!(f.contains("usage_scene_blocked_paths.clone()"));
 let toolbar=include_str!("workspace_pages.rs");assert!(toolbar.contains("|| self.workspace.usage_depth_pending))"));
}

#[test]fn usage_quality_is_scope_level_without_repeated_unknown_dots_and_capacity_is_fixed(){
 let paint=include_str!("workspace_usage.rs");assert!(!paint.contains("if d.unknown {"));assert!(paint.contains("usage_presentation::fit_label"));assert!(paint.contains("usage_presentation::label_plan"));
 let page=include_str!("workspace_pages.rs");assert!(page.contains("usage-quality-summary"));assert!(page.contains(".h(px(126.)).min_h(px(126.)).max_h(px(126.))"));assert!(page.contains("usage_volume.get(volume_path)"));
 let w=include_str!("workspace.rs");assert!(w.contains("background_executor().spawn(async move{crate::usage_volume::query(&path)})"));
}

#[test]
fn index_tab_shows_live_indexed_locations_not_configured_drives() {
    let src = include_str!("settings_window.rs");
    let idx = src
        .split("fn render_index_tab")
        .nth(1)
        .unwrap()
        .split("fn render_service_tab")
        .next()
        .unwrap();
    assert!(idx.contains("indexed_locations_label"));
    assert!(idx.contains("id(\"indexed-locations-row\")"));
    assert!(idx.contains("暂无已索引位置"));
    // The live label itself parses indexed_drive_mask (with a legacy
    // volume_letter fallback) in the pure status_logic layer.
    let logic = include_str!("../status_logic.rs");
    assert!(logic.contains("indexed_drive_mask"));
    assert!(logic.contains("fn indexed_locations_label"));
}

#[test]
fn diagnostics_copy_redacts_before_it_reaches_the_clipboard() {
    let src = include_str!("settings_window.rs");
    let handler = src
        .split("fn copy_diagnostics")
        .nth(1)
        .unwrap()
        .split("fn render_footer")
        .next()
        .unwrap();
    let redacted = handler.find("diagnostics_bundle::redact").unwrap();
    let clipboard = handler.find("write_to_clipboard").unwrap();
    assert!(redacted < clipboard, "redaction must precede the clipboard write");
    assert!(handler.contains("diagnostics_bundle::home_dir"));
    assert!(handler.contains("已隐去用户名与邮箱"));
    // The button is a plain action: no async state, no extra rows.
    assert!(src.contains("Button::new(\"copy-diagnostics\")"));
    assert!(src.contains(".accessibility_label(\"复制已脱敏的诊断信息\")"));
}

#[test]
fn usage_copy_uses_grouping_without_changing_fixed_slots_or_raw_diagnostics() {
    let page=include_str!("workspace_pages.rs");
    let usage=&page[page.find("usage-detail-scroll").unwrap()..];
    assert!(!usage.contains('·'));
    for stable in ["usage-quality-summary", "usage-facts-popover", "usage-facts-scroll", "索引统计范围", "全局连接", ".h(px(126.)).min_h(px(126.)).max_h(px(126.))", "系统未返回容量；不是 0", "卷已用 = 总量 − 系统空闲", "索引时效见连接状态", "scan.unknown", "scan.partial", "scan.errors"] { assert!(page.contains(stable), "missing {stable}"); }
    assert!(!include_str!("../usage_presentation.rs").contains('·'));
    assert!(!include_str!("workspace_usage.rs").contains('·'));
    assert!(include_str!("../footer_status.rs").contains("detail.contains(\"索引逻辑 ·\")"));
}

#[test]
fn usage_toolbar_icon_slots_and_depth_value_are_compact_and_stable() {
    let page=include_str!("workspace_pages.rs");
    let bar=&page[page.find("fn render_usage_toolbar").unwrap()..page.find("pub(super) fn render_workspace_usage").unwrap()];
    for label in ["索引逻辑", "下一页", "减少显示层数", "增加显示层数"] { assert!(bar.contains(&format!(".accessibility_label(\"{label}\")"))); }
    assert!(bar.contains("icons/database.svg"));assert!(bar.contains("icons/list-plus.svg"));
    assert!(!bar.contains(".label(\"下一页\")"));assert!(!bar.contains(".w(px(76.))"));assert!(!bar.contains(".w(px(72.))"));assert!(!bar.contains(".w(px(30.))"));
    assert!(bar.contains(".w(px(16.)).flex_shrink_0().text_center().whitespace_nowrap()"));
    assert!(bar.contains("h_flex().id(\"usage-depth-controls\").flex_shrink_0().gap(px(2.))"));
    assert!(bar.contains("self.workspace.usage_depth <= 1"));assert!(bar.contains("self.workspace.usage_depth >= 6"));
    assert!(bar.contains("self.workspace.engine_next.is_none()"));
    assert!(bar.contains("Button::new(\"cancel-workspace-scan\")"));
    assert!(!bar.contains(".when(")); // Busy, cancel and paging never remove/insert slots.
}

#[test]fn usage_facts_trigger_has_one_accessible_activation_path(){
 let page=include_str!("workspace_pages.rs");let trigger=&page[page.find(r#"Popover::new("usage-facts-popover")"#).unwrap()..];let trigger=&trigger[..trigger.find(".content(").unwrap()];
 assert!(trigger.contains(".open(self.workspace.usage_facts_open)"));assert!(trigger.contains(".on_open_change("));assert!(trigger.contains(".on_mouse_down(MouseButton::Left"));assert!(trigger.contains(".on_click(cx.listener("));assert!(trigger.contains(r#".accessibility_label("详细信息")"#));
}

#[test] fn every_palette_command_has_an_execution_branch() {
    // Logic closure: every command offered in the palette must be handled in
    // run_command_palette_selected, otherwise it silently does nothing.
    let src = include_str!("main_window.rs");
    let list = src.split("fn command_palette_commands").nth(1).unwrap()
        .split("fn run_command_palette_selected").next().unwrap();
    let run = src.split("fn run_command_palette_selected").nth(1).unwrap()
        .split("fn toggle_panel").next().unwrap();
    let ids: Vec<&str> = list.split("id: \"").skip(1)
        .map(|s| s.split('"').next().unwrap()).collect();
    assert!(!ids.is_empty(), "palette must offer commands");
    for id in ids {
        assert!(run.contains(&format!("\"{id}\" =>")),
            "palette command '{id}' has no execution branch (dead command)");
    }
    // CSV export was explicitly rejected; it must not reappear in the palette.
    assert!(!list.contains("export_results"), "CSV export command must stay removed");
}

#[test] fn settings_page_enter_slide_matches_workspace_and_honours_reduce_motion() {
    let src = include_str!("settings_window.rs");
    assert!(src.contains("with_animation("), "settings page must animate on enter");
    assert!(src.contains("\"settings-enter\""), "animation id must be settings-specific");
    assert!(src.contains("self.enter_epoch"), "animation id must include per-instance epoch");
    assert!(src.contains("motion::PAGE_ENTER_MS"), "must reuse the shared 250ms duration");
    assert!(src.contains("motion::ease_out_cubic"), "must reuse the shared easing");
    assert!(src.contains("motion::PAGE_ENTER_PX"), "must reuse the shared 32px travel");
    assert!(src.contains("prefs.reduce_motion"), "must honour the global motion kill-switch");
    // Enter epoch must be assigned once per instance, not derived from the tab.
    assert!(src.contains("SETTINGS_ENTER_EPOCH.fetch_add(1"), "epoch must be fresh per page");
}

#[test] fn settings_nav_search_has_gray_placeholder() {
    let src = include_str!("settings_window.rs");
    assert!(src.contains("InputState::new(window, cx).placeholder(\"搜索设置项…\")"),
        "nav search must show a short gray placeholder hint that fits the rail");
}

#[test] fn file_context_menu_is_mode_aware_and_can_open_new_tab() {
    let menu = include_str!("file_actions.rs");
    // 搜索页保留「定位所在目录」；文件页用原生资源管理器显示。
    assert!(menu.contains("\"定位所在目录\""),
        "search context menu must keep the in-app parent locate");
    assert!(menu.contains("\"在文件资源管理器中显示\""),
        "directory context menu must use the native-manager label");
    assert!(menu.contains("self.workspace.mode == ViewMode::Search"),
        "locate label must be selected by page mode");
    assert!(menu.contains("2 if single && self.workspace.mode == ViewMode::Search =>"),
        "search locate branch must be mode-gated");
    assert!(menu.contains("self.reveal_in_directory(&hits[0], cx)"),
        "search locate must navigate in-app to the parent directory");
    assert!(menu.contains("2 if single => self.reveal_in_file_manager(&hits[0], cx)"),
        "directory locate must dispatch to native file-manager reveal");
    // 文件页新增「在新标签页中打开」。
    assert!(menu.contains("\"在新标签页中打开\""), "directory menu must offer open-in-new-tab");
    assert!(menu.contains("\"在新标签页中打开所在目录\""), "file menu must offer open-parent-in-new-tab");
    assert!(menu.contains("Box::new(ContextOpenInNewTab)"), "new-tab item must have an action");
    assert!(menu.contains("11 if single => {"), "new-tab action must have an execution branch");

    let ctx = include_str!("file_context.rs");
    assert!(ctx.contains("pub(super) fn reveal_in_file_manager"),
        "native reveal handler must exist");
    assert!(ctx.contains("crate::open_path::reveal_in_folder"),
        "must call the existing native reveal implementation");
    assert!(ctx.contains("background_spawn"), "shell call must run off the render thread");

    let ws = include_str!("workspace.rs");
    assert!(ws.contains("pub(super) fn open_directory_in_new_tab"),
        "new-tab handler must exist");
    let main = include_str!("main_window.rs");
    assert!(main.contains("ContextOpenInNewTab"), "new-tab action must be declared and routed");
}

#[test] fn directory_tabs_support_mouse_close_and_strip_double_click() {
    let src = include_str!("workspace_navigation.rs");
    let tabs = src
        .split("pub(super) fn render_directory_tabs")
        .nth(1)
        .unwrap()
        .split("pub(super) fn render_address")
        .next()
        .unwrap();
    assert!(tabs.contains("MouseButton::Middle"), "middle-click must be wired on tabs");
    assert!(tabs.contains("this.close_directory_tab(index, cx)"),
        "middle/double click must close that exact tab");
    // One close-button click plus the two new mouse gestures.
    assert_eq!(tabs.matches("this.close_directory_tab(index, cx)").count(), 3,
        "both middle-click and double-click must close, alongside the X button");
    assert!(tabs.contains(".on_double_click("), "double-click handler must exist");
    assert!(tabs.contains("this.new_directory_tab(window, cx)"),
        "double-click on the empty strip must open a new tab");
    assert!(tabs.contains("cx.stop_propagation()"),
        "tab handlers must stop the strip-level double-click");
    assert!(tabs.contains(".whitespace_nowrap()") && tabs.contains(".text_ellipsis()"),
        "tab titles must never wrap (e.g. the trailing 's' in Documents) - \
         ellipsis alone does not stop line breaking");
}

#[test] fn shortcuts_page_is_editable_and_persists_overrides() {
    let src = include_str!("settings_window.rs");
    assert!(src.contains("fn render_shortcuts("), "shortcuts tab must be a real editor");
    assert!(src.contains("crate::keybindings::defs()"),
        "every rebindable action must be listed");
    assert!(src.contains("fn begin_capture(") && src.contains("fn save_shortcut("),
        "capture -> save flow must exist");
    assert!(src.contains("fn reset_shortcut(") && src.contains("fn reset_all_shortcuts("),
        "per-item and global reset must exist");
    assert!(src.contains("crate::keybindings::from_keystroke(&event.keystroke)"),
        "raw key events must be recorded as canonical bindings");
    assert!(src.contains("session.set_key_bindings(overrides, cx)"),
        "edits must persist through the session");
    assert!(src.contains(".track_focus(&self.capture_focus)"),
        "capture focus must be tracked so raw key events reach the view");

    let registry = include_str!("../keybindings.rs");
    assert!(registry.contains("pub fn apply("), "keymap must be reconciled at runtime");
    assert!(registry.contains("cx.clear_key_bindings()") == false,
        "clearing the whole keymap would destroy lazily registered component bindings");
    assert!(registry.contains("Unbind("), "old bindings must be explicitly unbound");

    let main = include_str!("main_window.rs");
    assert!(main.contains("crate::keybindings::apply(&saved_bindings, cx)"),
        "saved shortcuts must be applied at startup");
}

#[test] fn settings_search_lists_matched_items_and_jumps_to_their_tab() {
    // Logic closure: the nav search must search setting *content* via the
    // shared catalog/pinyin filter, list match buttons, and jump to their tab.
    let src = include_str!("settings_window.rs");
    assert!(src.contains("crate::settings_search::filter("),
        "nav search must use the content filter, not just tab-title matching");
    assert!(src.contains("crate::settings_search::all_settings_items()"),
        "nav search must use the full settings catalog");
    assert!(src.contains("settings-match-"),
        "matched settings must be rendered as clickable rail items");
    assert!(src.contains("this.tab = SettingsTab::from_canonical(tab_id)"),
        "clicking a match must switch to that setting's tab");
    assert!(src.contains("this.located_label = Some(label)"),
        "clicking a match must give visible location feedback");
    // The old title-only filter must be gone.
    assert!(!src.contains("label.to_lowercase().contains(&q)"),
        "title-only filtering must not remain");
}

#[test] fn page_enter_wrapper_is_flex_column_so_content_fills_height() {
    // Regression: the page-enter slide must not wrap `body` in a plain `div()`.
    // `body` carries `flex_1()`; only a flex-column parent lets it expand to the
    // full available height. A non-flex wrapper collapses it to content height
    // and leaves a blank strip between the page and the status bar.
    let src = include_str!("workspace_pages.rs");
    let start = src.find("let epoch = self.workspace.page_epoch;").unwrap();
    let wrap = &src[start..src[start..].find(".with_animation(").unwrap() + start];
    assert!(wrap.contains("v_flex()"), "page-enter wrapper must be v_flex(), got: {wrap}");
    assert!(!wrap.contains("div()"), "page-enter wrapper must not be a plain div(): {wrap}");
    assert!(wrap.contains(".size_full()"));
    assert!(wrap.contains(".child(body)"));
}

#[test] fn sidebar_merges_locations_into_favorites_and_adds_expandable_tree() {
    let src = include_str!("workspace_pages.rs");
    let start = src.find("fn render_locations(&self").unwrap();
    let end = src[start..].find("fn render_usage_toolbar").unwrap() + start;
    let render = &src[start..end];
    let compact: String = render.split_whitespace().collect();
    assert!(!render.contains("render_location_group(\"locations\""),
        "the separate 位置 group must be gone; known folders are fixed favorites");
    assert!(!render.contains("\"user\""),
        "the separate 用户目录 group must be replaced by the 此电脑 tree");
    assert!(render.contains("render_location_group(\"favorites\", \"收藏夹\""),
        "favorites must be the top group");
    assert!(compact.contains("self.workspace.locations"),
        "built-in known folders must feed the favorites group");
    assert!(compact.contains("prefs.browser_favorites"),
        "user favorites must feed the same group");
    assert!(compact.contains("key(p)==key(&item.2)"),
        "duplicates between built-in and user favorites must be removed");
    assert!(render.contains("self.render_tree_group(cx)"),
        "the expandable 此电脑 tree must follow favorites");
    assert!(!render.contains("render_location_group(\"recent\""),
        "最近使用 moved to the directory toolbar popup, not the sidebar");

    let active = src
        .split("fn sidebar_active_group")
        .nth(1)
        .unwrap()
        .split("fn sidebar_header")
        .next()
        .unwrap();
    let compact_active: String = active.split_whitespace().collect();
    let favorites = compact_active
        .find("ifself")
        .unwrap();
    let fav_end = compact_active[favorites..]
        .find("returnSome(\"favorites\")")
        .unwrap();
    assert!(compact_active[favorites..favorites + fav_end].contains("workspace.locations"),
        "known folders must now report the favorites group as active");
    assert!(active.contains("return Some(\"tree\")"),
        "tree nodes must have their own active group");
}

#[test] fn sidebar_tree_children_are_loaded_off_thread_with_generation_guards() {
    let src = include_str!("workspace.rs");
    let start = src.find("fn load_tree_children").unwrap();
    let end = src.find("fn toggle_favorite").unwrap();
    let tree = &src[start..end];
    assert!(tree.contains("crate::navigation::list_siblings(&path, &cancel)"),
        "children must come from the existing bounded sibling lister");
    assert!(tree.contains(".background_spawn("),
        "filesystem enumeration must never run on the UI thread");
    assert!(tree.contains("entry.directory"), "only subdirectories belong in the tree");
    assert!(tree.contains(".take(64)"), "child enumeration must be bounded");
    assert!(tree.contains("generation != this.workspace.tree_generation"),
        "stale loads must be discarded");
    assert!(tree.contains("this.workspace.tree_loading.remove(&k)"),
        "in-flight state must always be cleared");
    assert!(tree.contains("fn toggle_tree_node") && tree.contains("tree_expanded.insert"),
        "chevron must toggle expansion state");
    assert!(tree.contains("fn refresh_tree") && tree.contains("tree_children.clear()"),
        "refresh must invalidate the tree cache and reload expanded nodes");
    assert!(include_str!("workspace.rs").contains("self.tree_cancel.store(true, Ordering::Release);"),
        "tree loads must be cancelled on drop");
}

#[test] fn sidebar_context_menu_actions_are_declared_and_routed() {
    let pages = include_str!("workspace_pages.rs");
    assert!(pages.contains("SidebarOpenNewTab") && pages.contains("SidebarToggleFavorite")
        && pages.contains("SidebarReveal") && pages.contains("SidebarCopyPath")
        && pages.contains("SidebarToggleExpand"),
        "sidebar rows must expose the full context-menu action set");
    assert!(!pages.contains("sidebar_tree_target"),
        "actions carry their own path; no right-click target stashing may remain");
    assert_eq!(pages.matches(".on_mouse_down(MouseButton::Right").count(), 0,
        "right-click must not mark rows as pressed; that caused stale highlights");
    assert_eq!(pages.matches(".context_menu(menu)").count(), 2,
        "both flat rows and tree rows must attach the shared menu");
    assert!(pages.contains("加入收藏夹") && pages.contains("从收藏夹移除"),
        "sidebar favorite action must reflect current state");

    let main = include_str!("main_window.rs");
    let actions = main
        .split("actions!(")
        .nth(1)
        .unwrap()
        .split(");")
        .next()
        .unwrap();
    assert!(actions.contains("ContextToggleFavorite"),
        "file context menu needs a favorite action in the GPUI registry");
    assert!(main.contains("&SidebarOpenNewTab") && main.contains("open_directory_in_new_tab("),
        "new-tab action must actually open a tab at the carried path");
    assert!(main.contains("&SidebarToggleFavorite") && main.contains("toggle_favorite("),
        "favorite action must actually update the saved favorites");
    assert!(main.contains("&SidebarReveal") && main.contains("reveal_sidebar_path("),
        "reveal action must open Explorer");
    assert!(main.contains("&SidebarCopyPath") && main.contains("write_to_clipboard("),
        "copy-path action must write the clipboard");
    assert!(main.contains("&SidebarToggleExpand") && main.contains("toggle_tree_node("),
        "expand action must toggle the tree node");
    assert!(main.contains("&ContextToggleFavorite") && main.contains("context_action(13, window, cx)"),
        "file favorite action must route through the shared context handler");
    assert!(main.contains("event.button == MouseButton::Right") && main.contains("window.prevent_default()"),
        "right-click must not leave GPUI's pressed/active highlight behind");
    assert!(!main.contains("SidebarTreeOpenNewTab") && !main.contains("SidebarTreeToggleFavorite"),
        "old target-based actions must be gone");
}

#[test] fn file_context_menu_exposes_favorite_for_files_and_directories() {
    let src = include_str!("file_actions.rs");
    assert!(src.contains("ContextToggleFavorite"),
        "file right-click menu must include the favorite action");
    assert!(src.contains("收藏此目录") && src.contains("收藏所在目录"),
        "label must distinguish a folder/file-parent target");
    assert!(src.contains("取消收藏此目录") && src.contains("取消收藏所在目录"),
        "label must reflect the already-favorited state");
    assert!(src.contains("IconName::Star") && src.contains("IconName::StarOff"),
        "favorite icon must reflect current state");
    assert!(src.contains("13 if single =>") && src.contains("13 if current_root =>"),
        "context handler must favorite a selected row or the current blank directory");
    assert!(src.contains("locate_parent(&hits[0].path)"),
        "files must favorite their containing directory, not the file itself");
}

#[test]
fn directory_filter_collapses_to_an_icon_and_animates_in_a_clipped_child() {
    let pages = include_str!("workspace_pages.rs");
    let filter = pages
        .split("fn render_directory_filter")
        .nth(1)
        .unwrap()
        .split("fn render_directory_toolbar")
        .next()
        .unwrap();
    assert!(filter.contains("icons/search.svg"),
        "collapsed state is a single search icon");
    assert!(filter.contains("Button::new(\"directory-filter-toggle\")"),
        "the icon must expand and focus the field");
    assert!(filter.contains("focus_directory_filter(window, cx)"),
        "clicking the icon must focus the input after expanding");
    assert!(filter.contains(".min_w_0()") && filter.contains(".overflow_hidden()"),
        "the animated width must live in a clipped min_w_0 flex child");
    assert!(filter.contains("motion::ease_out_cubic")
        && filter.contains("from_millis(200)"),
        "width animation must be 200ms ease-out");
    assert!(!filter.contains("w_full()"),
        "the filter must not force the toolbar row to relayout");
    assert!(filter.contains("Input::new(&self.workspace.filter_input)")
        && filter.contains(".appearance(false)")
        && filter.contains(".h(px(30.))")
        && filter.contains("tokens.surface_raised")
        && filter.contains(".flex_1()")
        && filter.contains(".min_w_0()"),
        "expanded filter must be an address-bar-like 30px field laid out at full size inside the clip");
    assert!(filter.contains("capture_action") && filter.contains("dismiss_directory_filter(window, cx)"),
        "Esc must collapse the directory filter deterministically");
    let dismiss = include_str!("workspace.rs")
        .split("fn dismiss_directory_filter")
        .nth(1)
        .unwrap()
        .split("fn fit_active_columns")
        .next()
        .unwrap();
    assert!(dismiss.contains("filter_text.clear()")
        && dismiss.contains("apply_workspace_rows"),
        "Esc must clear the query and restore the unfiltered directory listing");
    assert!(filter.matches(".child(field)").count() >= 2,
        "the width-animation branch must also attach the field, not only the settled first paint");

    let workspace = include_str!("workspace.rs");
    assert!(workspace.contains("filter_expanded: false"),
        "directory mode starts collapsed");
    let focus = workspace
        .split("fn focus_directory_filter")
        .nth(1)
        .unwrap()
        .split("fn collapse_directory_filter")
        .next()
        .unwrap();
    assert!(focus.contains("filter_expanded = true")
        && focus.contains("filter_anim_epoch"),
        "Ctrl+F/palette expansion must restart the width animation");
    assert!(focus.contains("defer_in"),
        "focus must be deferred until the input is laid out");
    let blur = workspace
        .split("let watched_focus")
        .nth(1)
        .unwrap()
        .split("let target")
        .next()
        .unwrap();
    assert!(blur.contains(".value().is_empty()")
        && blur.contains("collapse_directory_filter")
        && blur.contains("contains_focused"),
        "focus loss collapses only an empty, truly unfocused field");

    let main = include_str!("main_window.rs");
    let search = include_str!("main_window_search.rs");
    assert!(main.contains("dismiss_directory_filter") || main.contains("collapse_directory_filter"),
        "Esc must collapse/dismiss the expanded filter");
    // `filter_expanded` 仍在 `main_window.rs`（Esc 处理），`typeahead_input` 在
    // `main_window_search.rs`（搜索管道）——拆分后两者分处不同文件，各查各的。
    assert!((main.contains("filter_expanded") || search.contains("filter_expanded"))
        && search.contains("typeahead_input"),
        "type-ahead must be disabled while directory filter is expanded");
    assert!(!search.contains("suggest_scoped_search"),
        "type-ahead must not offer a scoped-search chip");
    let table = include_str!("workspace_pages.rs")
        .split("fn render_directory_table")
        .nth(1)
        .unwrap()
        .split("fn set_browser_view")
        .next()
        .unwrap();
    assert!(!table.contains("typeahead-scoped-search")
        && !table.contains("在当前目录中搜索"),
        "type-ahead must not paint a directory-filter hint over the file list");
}

#[test]
fn recent_locations_live_in_an_anchored_toolbar_popup() {
    let pages = include_str!("workspace_pages.rs");
    let toolbar = pages
        .split("fn render_directory_toolbar")
        .nth(1)
        .unwrap()
        .split("fn sidebar_active_group")
        .next()
        .unwrap();
    assert!(toolbar.contains("Button::new(\"recent-locations\")"),
        "the toolbar needs a recent-locations button");
    assert!(toolbar.contains("icons/clock.svg"),
        "the button must use the clock/history icon");
    assert!(
        toolbar.contains(".w(px(20.))") && toolbar.contains(".h(px(24.))"),
        "the icon button must stay a 20x24 ghost slot"
    );
    assert!(toolbar.contains("open_recent_menu(event.position()"),
        "clicking the icon must anchor the popup at the click");
    assert!(!pages.contains("render_location_group(\"recent\""),
        "the sidebar must no longer render a recent list");

    let nav = include_str!("workspace_navigation.rs");
    let open = nav
        .split("fn open_recent_menu")
        .nth(1)
        .unwrap()
        .split("fn sibling_menu_items")
        .next()
        .unwrap();
    assert!(open.contains("min_w(px(320.))")
        && open.contains("max_w(px(320.))")
        && open.contains("max_h(px(480.))")
        && open.contains(".scrollable(true)"),
        "recent popup is 320 wide, capped at 480, and scrolls");
    assert!(open.contains("browser_recent"),
        "the existing prefs data source must feed the popup");
    assert!(open.contains("background_spawn"),
        "path classification must stay off the UI thread");
    assert!(nav.contains("IconName::Folder") && nav.contains("IconName::File"),
        "recent rows need folder and file icons");
    assert!(nav.contains("this.workspace_navigate(") && nav.contains("this.reveal_sidebar_path("),
        "directories navigate and files reveal in the shell");

    let main = include_str!("main_window.rs");
    assert!(main.contains("self.workspace.recent_menu.clone()"),
        "the popup must render through the shared layer");
    assert!(main.contains(".position(self.workspace.recent_menu_position)"),
        "the popup must anchor at the stored position");
}

#[test]fn home_completion_keeps_published_scene_scan_until_scene_handoff(){
 // A scope change publishes (scene, scene_scan) atomically at handoff. If a
 // completion overwrote usage_scene_scan early, the stale scene's tile indices
 // would be interpreted against the new graph: harmless for 8k-node volumes,
 // an out-of-bounds panic for the 4-node home scene (observed index 5).
 let src=include_str!("workspace.rs");
 let home=src.split("fn load_home_overview").nth(1).unwrap().split("fn load_engine_usage").next().unwrap();
 assert!(!home.contains("usage_scene_scan=")&&!home.contains("usage_scene_scan ="),"home completion must not touch the published scene scan");
 assert!(home.contains("usage_scene_key = None"),"home completion must still trigger a scene rebuild");
}

#[test] fn result_row_hover_unfreeze_never_resets_scroll_without_pending_results() {
 // Regression: wheel scrolling moves rows under the pointer, firing hover=false
 // for the old row. Unfreezing must not call sync_table(true) (scroll_to_row(0))
 // unless a new query result actually arrived while frozen, and row-to-row moves
 // are debounced with a per-row token instead of releasing immediately.
 let table = include_str!("result_table.rs");
 assert!(table.contains("set_result_row_hovered(row"), "rows must report their row index on hover");
 assert!(!table.contains("set_results_hovered("), "stale bool-only hover hook would reset scroll on every wheel step");
 let search = include_str!("main_window_search.rs");
 let release = search.split("fn release_results_hover").nth(1).unwrap()
     .split("pub(crate) fn sync_table").next().unwrap();
 assert!(release.contains("let pending = self.results_pending_while_hovered;"));
 assert!(release.contains("self.sync_table(pending, cx);"));
 assert!(!release.contains("sync_table(true"), "unhover without pending results must preserve scroll/selection");
 let sync = search.split("pub(crate) fn sync_table").nth(1).unwrap()
     .split("pub(crate) fn load_next_page").next().unwrap();
 assert!(sync.contains("f.hits = self.hits.clone();"), "append-only updates must refresh the frozen snapshot so pagination stays visible while hovered");
}

#[test] fn deck_parse_errors_are_surfaced_not_stuck_on_loading_text() {
 // A 74 MiB media-heavy pptx hit the old 64 MiB cap; fetch_deck ignored the
 // Err and never notified, leaving the pane on "正在加载命中上下文…" forever.
 let prev = include_str!("main_window_preview.rs");
 let deck = prev.split("pub(crate) fn fetch_deck").nth(1).unwrap()
     .split("pub(crate) fn fetch_csv_table").next().unwrap();
 assert!(deck.contains("this.deck_error = Some(err);"), "deck parse errors must be recorded");
 assert!(deck.contains("解析线程异常退出"), "a dead parse thread must also produce a visible error");
 let render = include_str!("main_window_render.rs");
 assert!(render.contains("无法预览：{err}"), "the preview fallback must render the parse error");
}
