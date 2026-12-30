use gpui_kit::component::{Icon, IconName};
use gpui_kit::AnimationExt as _;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::switch::Switch;

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_kit::component::{Disableable as _, Selectable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::prefs;
use crate::session::AppSession;
use findx2_mcp::integrations::ClientStatus;
use crate::settings_logic::{
    ContentDefaultMode, DraftCommit, FindxGuiSettings, UiThemePref, commit_content_commit_docs,
    commit_content_commit_secs, commit_content_max_file_mb, commit_content_mix_limit,
    commit_save_interval_secs, commit_search_limit,
};
use crate::theme::{FindxTokens, ThemeStyle};
use crate::ui::update_card::{UpdateCardState, render_update_card};
use crate::update_logic::{
    UpdatePhase, derive_update_phase, should_auto_check, start_silent_setup,
};

// A changing hint uses one reserved line; the complete text remains accessible
// by tooltip instead of wrapping and moving the controls beneath it.
fn settings_async_line(id: SharedString, text: String) -> impl IntoElement {
    let detail = text.clone();
    div().id(id).h(px(20.)).flex_shrink_0().min_w_0().text_sm()
        .whitespace_nowrap().text_ellipsis()
        .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(detail.clone()).build(window, cx))
        .child(text)
}

// Fixed-width content avoids Button's internal centered label changing each row's icon origin.
fn settings_nav_content(icon: Icon, label: &'static str) -> impl IntoElement {
    h_flex()
        .w(px(152.))
        .items_center()
        .child(div().w(px(8.)).flex_shrink_0())
        .child(
            h_flex()
                .w(px(20.))
                .flex_shrink_0()
                .justify_center()
                .child(icon.size_4()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pl_1()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(label),
        )
        .child(div().w(px(8.)).flex_shrink_0())
}

/// Fresh per-instance id so the enter slide replays only when a settings page
/// is created, not on every tab switch or re-render.
static SETTINGS_ENTER_EPOCH: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Appearance,
    Files,
    Preview,
    Shortcuts,
    About,
    Index,
    Search,
    Service,
    Mcp,
    Diagnostics,
}

impl SettingsTab {
    pub fn from_canonical(tab: &str) -> Self {
        match crate::settings_search::canonical_tab(tab) {
            "appearance" => Self::Appearance,
            "files" => Self::Files,
            "preview" => Self::Preview,
            "shortcuts" => Self::Shortcuts,
            "about" => Self::About,
            "index" => Self::Index,
            "search" => Self::Search,
            // 旧深链接：全文页已并入索引页。
            "content" => Self::Index,
            "service" | "maintenance" => Self::Service,
            "mcp" => Self::Mcp,
            "diagnostics" => Self::Diagnostics,
            _ => Self::Appearance,
        }
    }
    pub fn canonical(self) -> &'static str {
        match self {
            Self::Appearance => "appearance",
            Self::Files => "files",
            Self::Preview => "preview",
            Self::Shortcuts => "shortcuts",
            Self::About => "about",
            Self::Index => "index",
            Self::Search => "search",
            Self::Service => "service",
            Self::Mcp => "mcp",
            Self::Diagnostics => "diagnostics",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PolicyRuleKind {
    Dir,
    Glob,
    Regex,
}

impl PolicyRuleKind {
    fn label(self) -> &'static str {
        match self {
            Self::Dir => "目录",
            Self::Glob => "Glob",
            Self::Regex => "正则",
        }
    }
}

fn policy_rule_kind(rule: &findx2_policy::ExcludeRule) -> &'static str {
    match &rule.pattern {
        findx2_policy::RulePattern::DirPrefix { .. } => "目录",
        findx2_policy::RulePattern::Glob { .. } => "Glob",
        findx2_policy::RulePattern::Regex { .. } => "正则",
    }
}

fn policy_rule_text(rule: &findx2_policy::ExcludeRule) -> String {
    let text = match &rule.pattern {
        findx2_policy::RulePattern::DirPrefix { path, .. }
        | findx2_policy::RulePattern::Glob { pattern: path, .. }
        | findx2_policy::RulePattern::Regex { pattern: path, .. } => path.clone(),
    };
    if text.chars().count() > 64 {
        format!("{}…", text.chars().take(64).collect::<String>())
    } else {
        text
    }
}

fn policy_source_label(rule: &findx2_policy::ExcludeRule) -> &'static str {
    match rule.source {
        findx2_policy::RuleSource::Auto => "默认",
        findx2_policy::RuleSource::User => "用户",
        findx2_policy::RuleSource::GitIgnore => "Git",
    }
}

#[derive(Clone, Copy)]
pub enum SettingsEvent {
    Return,
    CloseApp,
    Stay,
    /// A service action finished. The workspace should poll immediately.
    ServiceChanged,
    /// Start succeeded. Reconnect and refresh an in-progress search.
    ServiceReady,
}
impl EventEmitter<SettingsEvent> for SettingsWindow {}

/// 索引页内的二级分栏。原来这一页把「索引范围 / 已索引位置 / 排除策略 / 元数据」
/// 四张卡和全文索引的五张卡全堆在一条长滚动里（445 行渲染代码），
/// 用户要滚很久才能找到目标设置。拆成 tab 后每屏只显示一类。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IndexSubTab {
    Scope,
    Exclusions,
    Metadata,
    Content,
}

impl IndexSubTab {
    pub const ALL: [IndexSubTab; 4] = [
        IndexSubTab::Scope,
        IndexSubTab::Exclusions,
        IndexSubTab::Metadata,
        IndexSubTab::Content,
    ];

    pub fn label(self) -> &'static str {
        match self {
            IndexSubTab::Scope => "范围",
            IndexSubTab::Exclusions => "排除策略",
            IndexSubTab::Metadata => "元数据",
            IndexSubTab::Content => "全文索引",
        }
    }
}

pub struct SettingsWindow {
    embedded: bool,
    closing_app: bool,
    style: ThemeStyle,
    session: Entity<AppSession>,
    pub tab: SettingsTab,
    index_sub_tab: IndexSubTab,
    // Live truth: every control writes through to the session and disk
    // immediately. There is no draft/original pair, no save button.
    settings: FindxGuiSettings,
    theme: UiThemePref,
    material: crate::window_material::WindowMaterial,
    material_opacity: Entity<SliderState>,
    /// See `MainWindow::applied_material`: render converges the backdrop.
    applied_material: Option<crate::window_material::WindowMaterial>,
    search_limit: Entity<InputState>,
    save_interval: Entity<InputState>,
    content_max_file: Entity<InputState>,
    content_mix_limit: Entity<InputState>,
    content_commit_docs: Entity<InputState>,
    content_commit_secs: Entity<InputState>,
    nav_search: Entity<InputState>,
    /// 搜索结果跳转后定位到的设置项文案，用于内容区顶部反馈。
    located_label: Option<&'static str>,
    /// 页面进入动画的 id，每个实例唯一（与 workspace 的 page_epoch 同理）。
    enter_epoch: usize,
    /// 正在等待录入的快捷键 id（快捷键页点击「修改」后设置）。
    capturing: Option<String>,
    /// 让 SettingsWindow 根节点可聚焦，录制时接收原始 KeyDown。
    capture_focus: FocusHandle,
    /// 快捷键页的即时反馈（冲突 / 取消 / 已保存）。
    shortcut_hint: String,
    index_path: Entity<InputState>,
    pipe_name: Entity<InputState>,
    service_exe: Entity<InputState>,
    excluded: Entity<TextareaState>,
    policy: findx2_policy::IndexPolicy,
    new_rule_path: Entity<InputState>,
    new_rule_kind: PolicyRuleKind,
    new_rule_scopes: findx2_policy::Scopes,
    policy_test_path: Entity<InputState>,
    policy_result: String,
    hint: SharedString,
    update: UpdateCardState,
    show_syntax: bool,
    service_snapshot: Option<crate::service_control::Snapshot>,
    service_pending: Option<crate::service_control::Action>,
    service_busy: bool,
    service_advanced: bool,
    content_advanced: bool,
    service_hint: String,
    autostart_enabled: bool,
    autostart_supported: bool,
    /// 「AI 接入（MCP）」页快照：工具清单、客户端接入状态、最近审计。
    mcp_snapshot: Option<crate::mcp_panel::McpPanelSnapshot>,
    mcp_loading: bool,
    /// 正在写入 / 移除某个客户端配置。
    mcp_busy: bool,
    /// 「AI 接入」页自己的即时反馈（成功 / 失败）。
    mcp_hint: String,
    _subscriptions: Vec<Subscription>,
}

impl SettingsWindow {
    pub fn new(session: Entity<AppSession>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_inner(session, false, window, cx, None)
    }

    pub fn new_embedded(
        session: Entity<AppSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_embedded_at(session, window, cx, None)
    }

    pub fn new_embedded_at(
        session: Entity<AppSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
        initial_tab: Option<&str>,
    ) -> Self {
        Self::new_inner(session, true, window, cx, initial_tab)
    }

    fn new_inner(
        session: Entity<AppSession>,
        embedded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        initial_tab: Option<&str>,
    ) -> Self {
        let style = session.read(cx).prefs.theme_style;
        let material = session.read(cx).prefs.window_material;
        let (settings, theme) = session.read_with(cx, |s, _| (s.settings.clone(), s.prefs.theme));
        let search_limit = cx
            .new(|cx| InputState::new(window, cx).default_value(settings.search_limit.to_string()));
        let save_interval = cx.new(|cx| {
            InputState::new(window, cx).default_value(settings.save_interval_secs.to_string())
        });
        let content_max_file = cx.new(|cx| {
            InputState::new(window, cx).default_value(settings.content_max_file_mb.to_string())
        });
        let content_mix_limit = cx.new(|cx| {
            InputState::new(window, cx).default_value(settings.content_mix_limit.to_string())
        });
        let content_commit_docs = cx.new(|cx| {
            InputState::new(window, cx).default_value(settings.content_commit_docs.to_string())
        });
        let content_commit_secs = cx.new(|cx| {
            InputState::new(window, cx).default_value(settings.content_commit_secs.to_string())
        });
        let index_path =
            cx.new(|cx| InputState::new(window, cx).default_value(settings.index_path.clone()));
        let pipe_name =
            cx.new(|cx| InputState::new(window, cx).default_value(settings.pipe_name.clone()));
        let service_exe = cx
            .new(|cx| InputState::new(window, cx).default_value(settings.service_exe_path.clone()));
        let excluded = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(4)
                .default_value(settings.excluded_dirs.join("\n"))
        });
        let policy = findx2_policy::IndexPolicy::with_defaults();
        let new_rule_path = cx.new(|cx| {
            InputState::new(window, cx).placeholder(r"C:\Windows 或 **\node_modules\**")
        });
        let policy_test_path = cx.new(|cx| {
            InputState::new(window, cx).placeholder(r"C:\Users\me\AppData\Local")
        });

        let nav_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder("搜索设置项…")
        });
        let saved_opacity =
            crate::window_material::clamp_opacity(session.read(cx).prefs.material_opacity);
        let material_opacity = cx.new(|_| {
            SliderState::new()
                .min(25.)
                .max(100.)
                .step(1.)
                .default_value(saved_opacity * 100.)
        });

        let mut this = Self {
            embedded,
            closing_app: false,
            style,
            session,
            tab: if let Some(t) = initial_tab {
                SettingsTab::from_canonical(t)
            } else if crate::isolation::development_var_os("FINDX_NATIVE_OPEN_ABOUT").is_some() {
                SettingsTab::About
            } else {
                SettingsTab::Appearance
            },
            index_sub_tab: IndexSubTab::Scope,
            settings,
            theme,
            material,
            material_opacity: material_opacity.clone(),
            applied_material: None,
            search_limit: search_limit.clone(),
            save_interval: save_interval.clone(),
            content_max_file: content_max_file.clone(),
            content_mix_limit: content_mix_limit.clone(),
            content_commit_docs: content_commit_docs.clone(),
            content_commit_secs: content_commit_secs.clone(),
            nav_search: nav_search.clone(),
            located_label: None,
            enter_epoch: SETTINGS_ENTER_EPOCH.fetch_add(1, Ordering::Relaxed) as usize,
            capturing: None,
            capture_focus: cx.focus_handle(),
            shortcut_hint: String::new(),
            index_path: index_path.clone(),
            pipe_name: pipe_name.clone(),
            service_exe: service_exe.clone(),
            excluded: excluded.clone(),
            policy,
            new_rule_path,
            new_rule_kind: PolicyRuleKind::Dir,
            new_rule_scopes: findx2_policy::Scopes::ALL,
            policy_test_path,
            policy_result: String::new(),
            hint: SharedString::from(""),
            update: UpdateCardState::new(theme_auto_check_placeholder()),
            show_syntax: false,
            service_snapshot: None,
            service_pending: None,
            service_busy: false,
            service_advanced: false,
            content_advanced: false,
            service_hint: "正在读取服务状态".into(),
            autostart_enabled: false,
            autostart_supported: true,
            mcp_snapshot: None,
            mcp_loading: false,
            mcp_busy: false,
            mcp_hint: String::new(),
            _subscriptions: Vec::new(),
        };
        this.update.auto_check = this.settings.auto_check_update;

        // Every text control applies live: valid input persists immediately,
        // invalid input only raises the hint and never touches saved state.
        for input in [
            this.search_limit.clone(),
            this.save_interval.clone(),
            this.content_max_file.clone(),
            this.content_mix_limit.clone(),
            this.content_commit_docs.clone(),
            this.content_commit_secs.clone(),
        ] {
            this._subscriptions
                .push(cx.subscribe_in(&input, window, move |this, _, ev, _, cx| {
                    if let InputEvent::Change = ev {
                        this.commit_numeric_fields(cx);
                    }
                }));
        }
        for input in [
            this.index_path.clone(),
            this.pipe_name.clone(),
            this.service_exe.clone(),
        ] {
            this._subscriptions
                .push(cx.subscribe_in(&input, window, move |this, _, ev, _, cx| {
                    if let InputEvent::Change = ev {
                        this.commit_text_fields(cx);
                    }
                }));
        }

        this._subscriptions
            .push(cx.observe(&this.session, |_, _, cx| cx.notify()));
        // 搜索框改动要重绘左栏（并清掉上一次的定位反馈）：InputState 只通知自己，
        // 父视图不会自动重绘。
        this._subscriptions.push(
            cx.subscribe_in(&this.nav_search, window, |this, _, ev, _, cx| {
                if let InputEvent::Change = ev {
                    this.located_label = None;
                    cx.notify();
                }
            }),
        );
        // Opacity drags repaint live; only the release touches the disk.
        this._subscriptions.push(cx.subscribe_in(
            &this.material_opacity,
            window,
            |this, _, event: &SliderEvent, _, cx| match event {
                SliderEvent::Change(value) => this.preview_opacity(*value, cx),
                SliderEvent::Release(value) => this.commit_opacity(*value, cx),
            },
        ));
        this._subscriptions.push(
            cx.subscribe_in(&this.excluded, window, |this, _, ev, _, cx| {
                if let InputEvent::Change = ev {
                    this.sync_text_fields(cx);
                    this.apply_settings(cx);
                    cx.notify();
                }
            }),
        );
        if !embedded {
            let entity = cx.entity();
            window.on_window_should_close(cx, move |window, cx| {
                entity.update(cx, |this, cx| this.request_app_close(window, cx))
            });
        }

        this.refresh_service(cx);
        this.refresh_mcp(cx);
        this.request_policy_get(cx);
        this
    }

    fn sync_text_fields(&mut self, cx: &App) {
        self.settings.index_path = self.index_path.read(cx).value().to_string();
        self.settings.pipe_name = self.pipe_name.read(cx).value().to_string();
        self.settings.service_exe_path = self.service_exe.read(cx).value().to_string();
        self.settings.excluded_dirs = self
            .excluded
            .read(cx)
            .value()
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }

    fn search_limit_text(&self, cx: &App) -> String {
        self.search_limit.read(cx).value().to_string()
    }

    fn save_interval_text(&self, cx: &App) -> String {
        self.save_interval.read(cx).value().to_string()
    }

    fn content_max_file_text(&self, cx: &App) -> String {
        self.content_max_file.read(cx).value().to_string()
    }

    fn content_mix_limit_text(&self, cx: &App) -> String {
        self.content_mix_limit.read(cx).value().to_string()
    }

    fn content_commit_docs_text(&self, cx: &App) -> String {
        self.content_commit_docs.read(cx).value().to_string()
    }

    fn content_commit_secs_text(&self, cx: &App) -> String {
        self.content_commit_secs.read(cx).value().to_string()
    }

    /// Push the live struct into the session and onto disk right away.
    fn apply_settings(&mut self, cx: &mut App) {
        let next = self.settings.clone();
        self.session.update(cx, |session, cx| {
            session.settings = next;
            crate::session::persist_settings(session.settings.clone(), cx);
        });
    }

    /// Apply theme + style instantly: session, live UI, and disk, no draft.
    fn apply_theme_now(&mut self, style: ThemeStyle, theme: UiThemePref, cx: &mut Context<Self>) {
        self.style = style;
        self.theme = theme;
        self.session.update(cx, |s, cx| {
            s.prefs.theme = theme;
            s.prefs.theme_style = style;
            s.preview_theme = None;
            s.apply_theme(cx);
            cx.notify();
        });
        crate::session::persist_prefs(self.session.read(cx).prefs.clone(), cx);
        cx.refresh_windows();
        cx.notify();
    }

    /// Numeric fields validate on every keystroke: valid values apply
    /// instantly, invalid ones only raise the hint (saved state untouched).
    fn commit_numeric_fields(&mut self, cx: &mut Context<Self>) {
        match (
            commit_search_limit(&self.search_limit_text(cx)),
            commit_save_interval_secs(&self.save_interval_text(cx)),
            commit_content_max_file_mb(&self.content_max_file_text(cx)),
            commit_content_mix_limit(&self.content_mix_limit_text(cx)),
            commit_content_commit_docs(&self.content_commit_docs_text(cx)),
            commit_content_commit_secs(&self.content_commit_secs_text(cx)),
        ) {
            (
                DraftCommit::Ok(l),
                DraftCommit::Ok(i),
                DraftCommit::Ok(mb),
                DraftCommit::Ok(mix),
                DraftCommit::Ok(docs),
                DraftCommit::Ok(secs),
            ) => {
                let changed = self.settings.search_limit != l as u32
                    || self.settings.save_interval_secs != i
                    || self.settings.content_max_file_mb != mb
                    || self.settings.content_mix_limit != mix as u32
                    || self.settings.content_commit_docs != docs
                    || self.settings.content_commit_secs != secs;
                self.settings.search_limit = l as u32;
                self.settings.save_interval_secs = i;
                self.settings.content_max_file_mb = mb;
                self.settings.content_mix_limit = mix as u32;
                self.settings.content_commit_docs = docs;
                self.settings.content_commit_secs = secs;
                if changed {
                    self.hint = SharedString::from("");
                    self.apply_settings(cx);
                }
                cx.notify();
            }
            (DraftCommit::Err(msg), _, _, _, _, _)
            | (_, DraftCommit::Err(msg), _, _, _, _)
            | (_, _, DraftCommit::Err(msg), _, _, _)
            | (_, _, _, DraftCommit::Err(msg), _, _)
            | (_, _, _, _, DraftCommit::Err(msg), _)
            | (_, _, _, _, _, DraftCommit::Err(msg)) => {
                self.hint = msg.into();
                cx.notify();
            }
        }
    }

    /// Text fields sync on every keystroke; an illegal pipe name is refused
    /// with a hint instead of being persisted.
    fn commit_text_fields(&mut self, cx: &mut Context<Self>) {
        self.sync_text_fields(cx);
        if crate::isolation::is_production_pipe(&self.settings.pipe_name)
            && !crate::isolation::official_storage()
        {
            self.hint = "管道名称不可用，请换一个名称".into();
            cx.notify();
            return;
        }
        self.apply_settings(cx);
        cx.notify();
    }

    fn tokens(cx: &App) -> FindxTokens {
        if cx.has_global::<FindxTokens>() {
            *cx.global::<FindxTokens>()
        } else {
            FindxTokens::for_theme(crate::settings_logic::EffectiveTheme::Light)
        }
    }

    fn set_theme(&mut self, pref: UiThemePref, cx: &mut Context<Self>) {
        self.apply_theme_now(self.style, pref, cx);
    }

    /// Slider drags repaint the chrome live; only the release writes to disk.
    fn preview_opacity(&mut self, value: SliderValue, cx: &mut Context<Self>) {
        let SliderValue::Single(percent) = value else {
            return;
        };
        let opacity = crate::window_material::clamp_opacity(percent / 100.);
        if (opacity - self.session.read(cx).prefs.material_opacity).abs() < f32::EPSILON
        {
            return;
        }
        self.session.update(cx, |s, cx| {
            s.prefs.material_opacity = opacity;
            s.apply_theme(cx);
            cx.notify();
        });
        cx.refresh_windows();
        cx.notify();
    }

    fn commit_opacity(&mut self, value: SliderValue, cx: &mut Context<Self>) {
        self.preview_opacity(value, cx);
        crate::session::persist_prefs(self.session.read(cx).prefs.clone(), cx);
    }

    /// Switch the saved material: session, theme, and disk, no draft.
    /// Every open window converges itself on its next render (see
    /// `applied_material`): a cross-window update cannot touch a window
    /// mid-dispatch, so the loop over handles is gone. Mirrors
    /// `apply_theme_now`.
    fn set_material(
        &mut self,
        material: crate::window_material::WindowMaterial,
        cx: &mut Context<Self>,
    ) {
        self.material = material;
        self.session.update(cx, |s, cx| {
            s.prefs.window_material = material;
            s.apply_theme(cx);
            cx.notify();
        });
        crate::session::persist_prefs(self.session.read(cx).prefs.clone(), cx);
        if !crate::window_material::os_support().supports(material) {
            self.hint = SharedString::from(format!(
                "当前系统不支持「{}」，已回退纯色。",
                material.label()
            ));
        }
        cx.refresh_windows();
        cx.notify();
    }

    // ---- Shortcut editing -------------------------------------------------
    fn begin_capture(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.capturing = Some(id.to_string());
        self.shortcut_hint = format!(
            "正在录入「{}」：请按下新组合键，Esc 取消",
            crate::keybindings::def(id)
                .map(|d| d.label)
                .unwrap_or(id)
        );
        self.capture_focus.focus(window, cx);
        cx.notify();
    }

    fn cancel_capture(&mut self, cx: &mut Context<Self>) {
        self.capturing = None;
        self.shortcut_hint.clear();
        cx.notify();
    }

    fn save_shortcut(
        &mut self,
        id: &str,
        stroke: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(stroke) = stroke else {
            self.shortcut_hint = "这个按键不能作为快捷键，请换一个（例如 Ctrl+K）".into();
            self.capturing = None;
            cx.notify();
            return;
        };
        // Reject keys already owned by another action so a binding never
        // silently shadows its neighbour.
        let mut overrides = self.session.read(cx).prefs.key_bindings.clone();
        overrides.retain(|other, _| other != id);
        let owner = crate::keybindings::defs().iter().find(|definition| {
            definition.id != id
                && crate::keybindings::effective(definition.id, &overrides) == stroke
        });
        if let Some(owner) = owner {
            self.shortcut_hint = format!("「{}」已经在使用 {stroke}", owner.label);
            self.capturing = None;
            cx.notify();
            return;
        }
        if crate::keybindings::default_for(id) == stroke {
            overrides.remove(id);
            self.shortcut_hint = "已恢复默认快捷键".into();
        } else {
            overrides.insert(id.to_string(), stroke.clone());
            self.shortcut_hint = format!("已保存为 {}", crate::keybindings::display(&stroke));
        }
        self.capturing = None;
        let session = self.session.clone();
        session.update(cx, |session, cx| session.set_key_bindings(overrides, cx));
        cx.notify();
    }

    fn reset_shortcut(&mut self, id: &str, cx: &mut Context<Self>) {
        let mut overrides = self.session.read(cx).prefs.key_bindings.clone();
        if overrides.remove(id).is_none() {
            return;
        }
        self.shortcut_hint = "已恢复默认快捷键".into();
        let session = self.session.clone();
        session.update(cx, |session, cx| session.set_key_bindings(overrides, cx));
        cx.notify();
    }

    fn reset_all_shortcuts(&mut self, cx: &mut Context<Self>) {
        if self.session.read(cx).prefs.key_bindings.is_empty() {
            return;
        }
        self.shortcut_hint = "所有快捷键已恢复默认".into();
        let session = self.session.clone();
        session.update(cx, |session, cx| session.set_key_bindings(Default::default(), cx));
        cx.notify();
    }

    pub fn request_leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.closing_app = false;
        self.close_clicked(window, cx);
    }

    pub fn request_app_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.closing_app = true;
        // Nothing to confirm: every control already applied. Only an
        // in-flight service operation holds the page.
        if self.service_busy {
            self.hint = "正在执行服务操作，完成前不能离开设置".into();
            cx.notify();
            return false;
        }
        let _ = window;
        true
    }

    fn finish_leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.embedded {
            cx.emit(if self.closing_app {
                SettingsEvent::CloseApp
            } else {
                SettingsEvent::Return
            });
        } else {
            window.remove_window();
        }
    }

    fn close_clicked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.service_busy {
            self.hint = "正在执行服务操作，完成前不能离开设置".into();
            cx.notify();
            return;
        }
        self.finish_leave(window, cx);
    }

    fn restore_defaults(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings = FindxGuiSettings::isolated_default(
            "findx2-native-dev",
            crate::isolation::isolated_index_path()
                .to_string_lossy()
                .into_owned(),
        );
        if crate::isolation::official_storage() {
            // Installed builds are managed by the system service: never
            // persist a dev pipe or index path over them.
            self.settings.pipe_name = "findx2".into();
            self.settings.index_path = crate::isolation::official_index_path()
                .to_string_lossy()
                .into_owned();
        }
        self.theme = UiThemePref::Light;
        self.style = ThemeStyle::VSCode;
        for (input, value) in [
            (&self.search_limit, self.settings.search_limit.to_string()),
            (
                &self.save_interval,
                self.settings.save_interval_secs.to_string(),
            ),
            (
                &self.content_max_file,
                self.settings.content_max_file_mb.to_string(),
            ),
            (
                &self.content_mix_limit,
                self.settings.content_mix_limit.to_string(),
            ),
            (
                &self.content_commit_docs,
                self.settings.content_commit_docs.to_string(),
            ),
            (
                &self.content_commit_secs,
                self.settings.content_commit_secs.to_string(),
            ),
            (&self.index_path, self.settings.index_path.clone()),
            (&self.pipe_name, self.settings.pipe_name.clone()),
            (&self.service_exe, self.settings.service_exe_path.clone()),
        ] {
            input.update(cx, |i, cx| i.set_value(value, window, cx));
        }
        self.excluded.update(cx, |i, cx| {
            i.set_value(self.settings.excluded_dirs.join("\n"), window, cx)
        });
        self.content_advanced = false;
        self.apply_settings(cx);
        self.apply_theme_now(self.style, self.theme, cx);
        self.hint = "已恢复默认值".into();
        cx.notify();
    }
}

fn theme_auto_check_placeholder() -> bool {
    false
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Same convergence as the main window (see
        // `MainWindow::applied_material`): render runs inside this window,
        // so it can always touch its own HWND.
        let (material, dark) = self.session.read_with(cx, |s, _| {
            (
                s.prefs.window_material,
                s.effective_theme().is_dark(),
            )
        });
        if self.applied_material != Some(material) {
            self.applied_material =
                Some(crate::window_material::apply_to_window(window, material, dark));
        }
        let tokens = Self::tokens(cx);
        let roots = self.session.read(cx).available_roots.clone();
        let nav_query = self.nav_search.read(cx).value().to_string();
        let searching = !nav_query.trim().is_empty();
        // 搜索命中设置项的内容（文案 / 分组 / 关键词 / 拼音），而不再只匹配 tab 标题。
        let matched_items: Vec<crate::settings_search::SettingsItem> = if searching {
            crate::settings_search::filter(
                &crate::settings_search::all_settings_items(),
                &nav_query,
            )
        } else {
            Vec::new()
        };
        // 搜索时左栏只列命中的设置项，用其所属 tab 去重后给标题栏定位。
        let categories: Vec<(SettingsTab, &'static str)> = if searching {
            let mut tabs: Vec<(SettingsTab, &'static str)> = Vec::new();
            for it in &matched_items {
                let tab = SettingsTab::from_canonical(it.tab);
                if !tabs.iter().any(|(t, _)| *t == tab) {
                    tabs.push((tab, crate::settings_search::tab_label(it.tab)));
                }
            }
            tabs
        } else {
            [
                (SettingsTab::Appearance, "外观"),
                (SettingsTab::Search, "搜索"),
                (SettingsTab::Files, "文件浏览"),
                (SettingsTab::Preview, "预览"),
                (SettingsTab::Index, "索引"),
                (SettingsTab::Service, "服务"),
                (SettingsTab::Mcp, "AI 接入"),
                (SettingsTab::Shortcuts, "快捷键"),
                (SettingsTab::Diagnostics, "诊断"),
                (SettingsTab::About, "关于"),
            ]
            .to_vec()
        };

        let title = categories
            .iter()
            .find(|(tab, _)| *tab == self.tab)
            .map(|(_, label)| *label)
            .unwrap_or("设置");
        let body = match self.tab {
            SettingsTab::Appearance => self.render_appearance(tokens, cx).into_any_element(),
            SettingsTab::Search => self.render_search_tab(tokens, cx).into_any_element(),
            SettingsTab::Index => settings_page()
                .child(self.render_index_tab(&roots, tokens, cx))
                .into_any_element(),
            SettingsTab::Service => settings_page()
                .child(self.render_service_tab(tokens, cx))
                .child(self.render_maintenance(tokens, cx))
                .into_any_element(),
            SettingsTab::Mcp => self.render_mcp_tab(tokens, cx),
            SettingsTab::About => self.render_about(tokens, cx).into_any_element(),
            SettingsTab::Diagnostics => self.render_diagnostics(tokens, cx).into_any_element(),
            SettingsTab::Files => self
                .render_policy(
                    "目录",
                    &[
                        ("标签", "每个目录标签记住自己的位置、历史和选中项"),
                        ("过滤", "只匹配当前这一层的名称"),
                        ("子目录", "要查找下层文件，请到搜索页发起搜索"),
                        ("操作", "复制、移动和重命名前会确认，默认不覆盖"),
                    ],
                    tokens,
                )
                .into_any_element(),
            SettingsTab::Preview => self
                .render_policy(
                    "预览",
                    &[
                        ("打开", "在搜索或文件页按需展开预览"),
                        ("宽度", "拖动分隔线调整，关闭后会记住"),
                        ("文档", "PDF 可以翻页；Office 使用本机预览"),
                        ("主题", "预览外壳跟随界面主题"),
                    ],
                    tokens,
                )
                .into_any_element(),
            SettingsTab::Shortcuts => self.render_shortcuts(tokens, cx).into_any_element(),
        };
        let navigation = v_flex()
            .id("settings-navigation")
            .min_h_0()
            .overflow_y_scrollbar()
            .w(px(176.))
            .h_full()
            .flex_shrink_0()
            .p_3()
            .gap_1()
            .bg(tokens.surface)
            .border_r_1()
            .border_color(tokens.border)
            .child(div().text_lg().px_2().py_3().child("设置"))
            .child(
                div().px_2().pb_2().child(
                    Input::new(&self.nav_search)
                        .w_full()
                        .h(px(30.)),
                ),
            )
            .child(
                Button::new("settings-back")
                    .ghost()
                    .w_full()
                    .h(px(32.))
                    .px_0()
                    .accessibility_label("返回工作区")
                    .child(settings_nav_content(
                        Icon::new(IconName::ArrowLeft),
                        "返回工作区",
                    ))
                    .on_click(cx.listener(|this, _, window, cx| this.request_leave(window, cx))),
            )
            .child(div().h(px(12.)))
            .when(searching, |v| {
                v.child(
                    div()
                        .text_xs()
                        .px_2()
                        .py_1()
                        .text_color(tokens.text_secondary)
                        .child(format!("匹配的设置项（{}）", matched_items.len())),
                )
                .when(matched_items.is_empty(), |v| {
                    v.child(div().text_xs().px_2().py_2().text_color(tokens.text_tertiary).child("无匹配的设置项"))
                })
                .children(matched_items.iter().map(|it| {
                    let tab_id = it.tab;
                    let label = it.label;
                    Button::new(SharedString::from(format!("settings-match-{}", it.id)))
                        .ghost()
                        .w_full()
                        .h(px(32.))
                        .px_0()
                        .accessibility_label(label)
                        .child(settings_nav_content(
                            Icon::default().path(match tab_id {
                                "appearance" => "icons/palette.svg",
                                "search" => "icons/search.svg",
                                "files" => "icons/folder.svg",
                                "preview" => "icons/panel-right.svg",
                                "index" => "icons/database.svg",
                                "content" => "icons/file-text.svg",
                                "shortcuts" => "icons/keyboard.svg",
                                "diagnostics" => "icons/activity.svg",
                                "mcp" => "icons/plug.svg",
                                "about" => "icons/info.svg",
                                _ => "icons/info.svg",
                            }),
                            label,
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.tab = SettingsTab::from_canonical(tab_id);
                            this.located_label = Some(label);
                            this.hint = SharedString::from(format!("已定位到「{}」", label));
                            cx.notify();
                        }))
                }))
            })
            .when(!searching, |v| {
                v.children(categories.into_iter().map(|(tab, label)| {
                    Button::new(SharedString::from(format!("settings-category-{label}")))
                        .ghost()
                        .w_full()
                        .h(px(32.))
                        .px_0()
                        .accessibility_label(label)
                        .child(settings_nav_content(
                            Icon::default().path(match tab {
                                SettingsTab::Appearance => "icons/palette.svg",
                                SettingsTab::Search => "icons/search.svg",
                                SettingsTab::Files => "icons/folder.svg",
                                SettingsTab::Preview => "icons/panel-right.svg",
                                SettingsTab::Index => "icons/database.svg",
                                SettingsTab::Service => "icons/activity.svg",
                                SettingsTab::Mcp => "icons/plug.svg",
                                SettingsTab::Shortcuts => "icons/keyboard.svg",
                                SettingsTab::Diagnostics => "icons/activity.svg",
                                SettingsTab::About => "icons/info.svg",
                            }),
                            label,
                        ))
                        .selected(self.tab == tab)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.tab = tab;
                            if tab == SettingsTab::Index {
                                this.request_policy_get(cx);
                            }
                            if tab == SettingsTab::Mcp {
                                this.refresh_mcp(cx);
                            }
                            cx.notify();
                        }))
                }))
            });
        let content = v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(
                h_flex()
                    .px_6()
                    .py_4()
                    .gap_3()
                    .items_center()
                    .border_b_1()
                    .border_color(tokens.border)
                    .child(div().text_lg().child(title))
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child(if searching {
                                match self.located_label {
                                    Some(l) => SharedString::from(format!(
                                        "已定位到「{}」，左侧可继续选择其它结果",
                                        l
                                    )),
                                    None => SharedString::from(format!(
                                        "找到 {} 项设置，点击左侧结果跳转到所在分类",
                                        matched_items.len()
                                    )),
                                }
                            } else {
                                SharedString::from("")
                            }),
                    ),
                )
            .child(
                div()
                    .id(SharedString::from(format!(
                        "settings-scroll-{}",
                        self.tab.canonical()
                    )))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_6()
                    .child(h_flex().w_full().justify_center().child(body)),
            );
        // Page-enter slide, same feel as the search/files switch: the main area
        // glides in +32px -> 0 over 250ms ease-out. A per-instance epoch keeps the
        // animation id stable across re-renders but fresh for each opened page;
        // the global reduce-motion switch bypasses it entirely.
        let main_row: AnyElement = if self.session.read(cx).prefs.reduce_motion {
            h_flex()
                .w_full()
                .flex_1()
                .min_h_0()
                .items_stretch()
                .child(navigation)
                .child(content)
                .into_any_element()
        } else {
            v_flex()
                .w_full()
                .flex_1()
                .min_h_0()
                .relative()
                .child(
                    h_flex()
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .items_stretch()
                        .child(navigation)
                        .child(content),
                )
                .with_animation(
                    gpui_kit::ElementId::named_usize("settings-enter", self.enter_epoch),
                    gpui_kit::Animation::new(std::time::Duration::from_millis(
                        crate::ui::motion::PAGE_ENTER_MS,
                    ))
                    .with_easing(crate::ui::motion::ease_out_cubic),
                    move |el, delta| {
                        el.left(px(crate::ui::motion::PAGE_ENTER_PX * (1.0 - delta)))
                            .opacity(delta)
                    },
                )
                .into_any_element()
        };
        v_flex()
            .size_full()
            .relative()
            .overflow_hidden()
            .track_focus(&self.capture_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                let Some(id) = this.capturing.clone() else {
                    return;
                };
                cx.stop_propagation();
                if event.keystroke.key.eq_ignore_ascii_case("escape") {
                    this.cancel_capture(cx);
                    return;
                }
                let stroke = crate::keybindings::from_keystroke(&event.keystroke);
                this.save_shortcut(&id, stroke, cx);
            }))
            .when(
                self.material == crate::window_material::WindowMaterial::Solid,
                |v| v.bg(tokens.bg),
            )
            .when(
                self.material != crate::window_material::WindowMaterial::Solid,
                // Non-solid roots need their own translucent base: otherwise
                // gaps between cards show raw glass (alpha 0, ignores the
                // opacity slider) while cards are milky. surface follows
                // the slider via apply_material_translucency.
                |v| v.bg(tokens.surface),
            )
            .text_color(tokens.text_primary)
            .when(!self.embedded, |view| {
                view.child(crate::ui::chrome::title_bar(
                    div().px_3().text_sm().child("FindX 设置"),
                    window,
                    cx,
                ))
            })
            .child(main_row)
            .child(self.render_footer(tokens, cx))
            .when(self.service_pending.is_some(), |view| {
                view.child(self.render_service_confirm(tokens, cx))
            })
            .when(self.show_syntax, |view| {
                view.child(self.render_syntax_help(tokens, cx))
            })
    }
}

impl SettingsWindow {
    /// 快捷键页：列出全部可改快捷键，点击「修改」后按键即可重新绑定。
    fn render_shortcuts(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> AnyElement {
        let overrides = self.session.read(cx).prefs.key_bindings.clone();
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut last_group = "";
        for definition in crate::keybindings::defs() {
            if definition.group != last_group {
                last_group = definition.group;
                rows.push(
                    div()
                        .w_full()
                        .pt_2()
                        .pb_1()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(definition.group.to_string())
                        .into_any_element(),
                );
            }
            let id = definition.id;
            let stroke = crate::keybindings::effective(id, &overrides);
            let custom = overrides.contains_key(id) && stroke != crate::keybindings::default_for(id);
            let capturing = self.capturing.as_deref() == Some(id);
            rows.push(
                h_flex()
                    .id(SharedString::from(format!("shortcut-row-{id}")))
                    .w_full()
                    .h(px(34.))
                    .items_center()
                    .gap_3()
                    .px_2()
                    .rounded_md()
                    .bg(if capturing {
                        tokens.surface_raised
                    } else {
                        tokens.bg
                    })
                    .child(
                        div()
                            .w(px(184.))
                            .flex_shrink_0()
                            .text_sm()
                            .child(definition.label.to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(tokens.surface_raised)
                                    .text_xs()
                                    .text_color(if custom {
                                        tokens.accent
                                    } else {
                                        tokens.text_secondary
                                    })
                                    .child(if capturing {
                                        "请按键…".to_string()
                                    } else {
                                        crate::keybindings::display(&stroke)
                                    }),
                            ),
                    )
                    .child(
                        Button::new(SharedString::from(format!("shortcut-edit-{id}")))
                            .ghost()
                            .h(px(26.))
                            .px_2()
                            .child(if capturing { "取消" } else { "修改" })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.capturing.as_deref() == Some(id) {
                                    this.cancel_capture(cx);
                                } else {
                                    this.begin_capture(id, window, cx);
                                }
                            })),
                    )
                    .when(custom, |row| {
                        row.child(
                            Button::new(SharedString::from(format!("shortcut-reset-{id}")))
                                .ghost()
                                .h(px(26.))
                                .px_2()
                                .child("重置")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.reset_shortcut(id, cx)
                                })),
                        )
                    })
                    .into_any_element(),
            );
        }
        settings_page()
            .child(
                settings_card(tokens)
                    .child(section_title("快捷键", tokens))
                    .child(settings_note(
                        "点击「修改」后按下新组合键即可生效；修改立即保存。",
                        tokens,
                    ))
                    .child(
                        div()
                            .id("shortcut-hint")
                            .min_h(px(20.))
                            .text_sm()
                            .text_color(tokens.accent)
                            .child(self.shortcut_hint.clone()),
                    )
                    .child(
                        Button::new("shortcut-reset-all")
                            .ghost()
                            .h(px(28.))
                            .px_2()
                            .child("全部恢复默认")
                            .on_click(cx.listener(|this, _, _, cx| this.reset_all_shortcuts(cx))),
                    ),
            )
            .child(
                settings_card(tokens)
                    .w_full()
                    .overflow_y_scrollbar()
                    .children(rows),
            )
            .into_any_element()
    }

    fn render_policy(&self, title: &str, rows: &[(&str, &str)], tokens: FindxTokens) -> AnyElement {
        settings_page()
            .child(
                settings_card(tokens)
                    .child(section_title(title, tokens))
                    .children(
                        rows.iter()
                            .map(|(label, detail)| settings_kv(*label, *detail, tokens)),
                    ),
            )
            .into_any_element()
    }

    fn render_appearance(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let dark = self.theme.resolve(self.session.read(cx).system_dark);
        settings_page()
            .child(
                settings_card(tokens)
                    .child(section_title("主题风格", tokens))
                    .child(settings_note(
                        "选择后立即生效。",
                        tokens,
                    ))
                    .child(h_flex().w_full().gap_3().items_stretch().children(ThemeStyle::ALL.into_iter().map(
                        |(style, label)| {
                            let p = FindxTokens::for_style(style, dark);
                            let selected = self.style == style;
                            div()
                                .id(SharedString::from(format!("theme-style-{label}")))
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .h(px(156.))
                                .overflow_hidden()
                                .p_3()
                                .gap_2()
                                .rounded_lg()
                                .border_2()
                                .border_color(if selected { tokens.accent } else { tokens.border })
                                .bg(p.bg)
                                .cursor_pointer()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .h(px(88.))
                                        .flex_shrink_0()
                                        .rounded_md()
                                        .overflow_hidden()
                                        .border_1()
                                        .border_color(p.border)
                                        .child(div().w(px(34.)).h_full().flex_shrink_0().bg(p.surface))
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .p_2()
                                                .gap_2()
                                                .child(div().h(px(8.)).w_full().bg(p.surface))
                                                .child(div().h(px(8.)).w(px(72.)).bg(p.row_selected))
                                                .child(div().h(px(8.)).w(px(92.)).bg(p.border_soft)),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .h(px(24.))
                                        .w_full()
                                        .flex_shrink_0()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .id(SharedString::from(format!("theme-check-{label}")))
                                                .w(px(16.))
                                                .h(px(16.))
                                                .flex_shrink_0()
                                                .when(selected, |slot| {
                                                    slot.child(Icon::new(IconName::Check).size_3())
                                                }),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_sm()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .text_color(p.text_primary)
                                                .child(label.to_string()),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.apply_theme_now(style, this.theme, cx);
                                }))
                        },
                    ))),
            )
            .child(
                settings_card(tokens)
                    .child(section_title("明暗模式", tokens))
                    .child(h_flex().gap_2().children(
                        [
                            (UiThemePref::Light, "浅色"),
                            (UiThemePref::Dark, "深色"),
                            (UiThemePref::System, "跟随系统"),
                        ]
                        .into_iter()
                        .map(|(pref, label)| {
                            Button::new(SharedString::from(format!("theme-mode-{label}")))
                                .w(px(112.))
                                .h(px(32.))
                                .flex_shrink_0()
                                .label(label)
                                .selected(self.theme == pref)
                                .on_click(cx.listener(move |this, _, _, cx| this.set_theme(pref, cx)))
                        }),
                    ))
                    .child(settings_note("跟随系统时，外观会随系统切换。", tokens))
            )
            // Backdrop materials are a Windows-only DWM feature; other
            // platforms keep the solid theme background.
            .when(cfg!(windows), |v| {
                let support = crate::window_material::os_support();
                v.child(
                    settings_card(tokens)
                        .child(section_title("窗口材质", tokens))
                        .child(h_flex().gap_2().children(
                            crate::window_material::WindowMaterial::ALL
                                .into_iter()
                                .map(|(material, label)| {
                                    Button::new(SharedString::from(format!(
                                        "window-material-{label}"
                                    )))
                                    .flex_1()
                                    .min_w_0()
                                    .h(px(32.))
                                    .label(label)
                                    .selected(self.material == material)
                                    .disabled(!support.supports(material))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_material(material, cx)
                                    }))
                                }),
                        ))
                        .child(
                            h_flex().gap_2().items_center().child(
                                div().text_sm().text_color(tokens.text_secondary).child(
                                    "背景不透明度",
                                ),
                            )
                            .child(Slider::new(&self.material_opacity).flex_1().disabled(
                                self.material
                                    == crate::window_material::WindowMaterial::Solid,
                            ))
                            .child(
                                div().w(px(44.)).text_sm().text_color(tokens.text_primary).child(
                                    format!(
                                        "{}%",
                                        match self.material_opacity.read(cx).value() {
                                            SliderValue::Single(v) => v as i32,
                                            SliderValue::Range(_, end) => end as i32,
                                        }
                                    ),
                                ),
                            ),
                        )
                        .child(settings_note(self.material.note(), tokens))
                        .child(self.service_switch_row(
                            "content-translucent",
                            "内容区透明",
                            "列表、预览、详情等内容底色跟随材质透明（纯色材质下不可用）。",
                            self.session.read(cx).prefs.content_translucent,
                            self.material
                                == crate::window_material::WindowMaterial::Solid,
                            tokens,
                            cx,
                            |this, on, cx| {
                                let on = *on;
                                this.session.update(cx, |s, cx| {
                                    s.prefs.content_translucent = on;
                                    s.apply_theme(cx);
                                    crate::session::persist_prefs(s.prefs.clone(), cx);
                                });
                                cx.refresh_windows();
                                cx.notify();
                            },
                        ))
                        .child(settings_note(
                            if support.supports(
                                crate::window_material::WindowMaterial::Mica,
                            ) {
                                "切换立即生效；亚克力在壁纸上最明显。"
                            } else {
                                "当前系统仅支持亚克力与纯色；云母需要 Windows 11。"
                            },
                            tokens,
                        )),
                )
            })
    }

    fn render_index_tab(
        &self,
        roots: &[String],
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let body: AnyElement = match self.index_sub_tab {
            IndexSubTab::Scope => self.render_index_scope(roots, tokens, cx),
            IndexSubTab::Exclusions => self.render_index_exclusions(tokens, cx),
            IndexSubTab::Metadata => self.render_index_meta(tokens, cx),
            IndexSubTab::Content => self.render_content_tab(tokens, cx).into_any_element(),
        };
        v_flex()
            .w_full()
            .gap_4()
            .child(self.render_index_subtabs(tokens, cx))
            .child(body)
    }

    /// 索引页的二级 tab 条。
    fn render_index_subtabs(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let _ = tokens;
        h_flex()
            .id("index-subtabs")
            .w_full()
            .gap_2()
            .children(IndexSubTab::ALL.into_iter().map(|tab| {
                Button::new(SharedString::from(format!("index-subtab-{}", tab.label())))
                    .ghost()
                    .h(px(30.))
                    .px_3()
                    .accessibility_label(tab.label())
                    .label(tab.label())
                    .selected(self.index_sub_tab == tab)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.index_sub_tab = tab;
                        cx.notify();
                    }))
            }))
    }

    fn render_index_scope(
        &self,
        roots: &[String],
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = self.settings.drives.clone();
        v_flex().w_full().gap_4()
            .child(
                settings_card(tokens)
                    .child(section_title("索引范围", tokens))
                    .child(settings_note(
                        "勾选要扫描的磁盘；都不勾选 = 全盘。范围保存后到「服务」页重建才会生效。",
                        tokens,
                    ))
                    .child(h_flex().id("settings-drives-viewport").w_full().flex_wrap().gap_2()
                    .when(roots.is_empty(), |this| {
                        this.child(div().text_sm().text_color(tokens.text_tertiary).child("（加载磁盘列表中…）"))
                    })
            .children(roots.iter().cloned().map(|root| {
                let checked = selected.is_empty() || selected.iter().any(|d| d == &root);
                let root_key = root.clone();
                Checkbox::new(SharedString::from(format!("drive-{root}")))
                    .label(root.clone())
                    .checked(checked && !selected.is_empty() || selected.iter().any(|d| d == &root))
                    .on_change({
                    let entity = cx.entity();
                    move |checked, _, cx| {
                        entity.update(cx, |this, cx| {
                        let mut drives = this.settings.drives.clone();
                        if *checked {
                            if !drives.iter().any(|d| d == &root_key) {
                                drives.push(root_key.clone());
                            }
                        } else {
                            drives.retain(|d| d != &root_key);
                        }
                        this.settings.drives = drives;
                        this.apply_settings(cx);
                        cx.notify();
                        });
                    }
                })
            })))
            )
            .child(
                settings_card(tokens)
                    .child(section_title("已索引位置", tokens))
                    .child(settings_note(
                        "状态条持续更新，此处的位置信息来自 service 的最新状态快照；已勾选的磁盘可能尚未完成扫描。",
                        tokens,
                    ))
                    .child({
                        // The live label, not the configured drives: this is a
                        // report of what the index actually covers.
                        let raw = self.session.read(cx).status_raw.clone();
                        let label =
                            crate::status_logic::indexed_locations_label(&raw);
                        div()
                            .id("indexed-locations-row")
                            .w_full()
                            .h(px(24.))
                            .text_sm()
                            .text_color(tokens.text_secondary)
                            .child(match label {
                                Some(l) => l,
                                None => "暂无已索引位置".into(),
                            })
                    }),
            )
            .into_any_element()
    }

    fn render_index_exclusions(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> AnyElement {
        v_flex().w_full().gap_4()
            .child(
                settings_card(tokens)
                    .child(section_title("排除策略", tokens))
                    .child(settings_note(
                        "每条规则可分别作用于文件名、全文/OCR、压缩包。默认规则可直接关掉；新增规则后点「应用策略」生效。",
                        tokens,
                    ))
                    .child(
                        h_flex()
                            .id("policy-rule-header")
                            .w_full()
                            .h(px(24.))
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(div().w(px(28.)).child("启用"))
                            .child(div().w(px(48.)).child("类型"))
                            .child(div().flex_1().child("路径 / 模式"))
                            .child(div().w(px(44.)).child("文件"))
                            .child(div().w(px(44.)).child("全文"))
                            .child(div().w(px(52.)).child("压缩包"))
                            .child(div().w(px(40.)).child("来源"))
                            .child(div().w(px(44.))),
                    )
                    .child(
                        v_flex()
                            .id("policy-rules")
                            .w_full()
                            .h(px(286.))
                            .flex_shrink_0()
                            .gap_1()
                            .overflow_y_scrollbar()
                            .children(self.policy.rules.iter().enumerate().map(|(i, rule)| {
                                let enabled = rule.enabled;
                                let scopes = rule.scopes;
                                let text = policy_rule_text(rule);
                                let kind = policy_rule_kind(rule);
                                let source = policy_source_label(rule);
                                h_flex()
                                    .w_full()
                                    .h(px(28.))
                                    .gap_2()
                                    .items_center()
                                    .child({
                                        let entity = cx.entity();
                                        Checkbox::new(SharedString::from(format!(
                                            "policy-enabled-{i}"
                                        )))
                                        .checked(enabled)
                                        .on_change(move |checked, _, cx| {
                                            entity.update(cx, |this, cx| {
                                                if let Some(r) = this.policy.rules.get_mut(i) {
                                                    r.enabled = *checked;
                                                }
                                                cx.notify();
                                            });
                                        })
                                    })
                                    .child(
                                        div()
                                            .w(px(48.))
                                            .text_xs()
                                            .text_color(tokens.text_secondary)
                                            .child(kind),
                                    )
                                    .child(div().flex_1().text_sm().child(text))
                                    .child({
                                        let entity = cx.entity();
                                        Button::new(SharedString::from(format!(
                                            "policy-scope-file-{i}"
                                        )))
                                        .w(px(44.))
                                        .h(px(22.))
                                        .label("文件")
                                        .selected(scopes.file_index)
                                        .on_click(move |_, _, cx| {
                                            entity.update(cx, |this, cx| {
                                                if let Some(r) = this.policy.rules.get_mut(i) {
                                                    r.scopes.file_index = !r.scopes.file_index;
                                                }
                                                cx.notify();
                                            });
                                        })
                                    })
                                    .child({
                                        let entity = cx.entity();
                                        Button::new(SharedString::from(format!(
                                            "policy-scope-content-{i}"
                                        )))
                                        .w(px(44.))
                                        .h(px(22.))
                                        .label("全文")
                                        .selected(scopes.content)
                                        .on_click(move |_, _, cx| {
                                            entity.update(cx, |this, cx| {
                                                if let Some(r) = this.policy.rules.get_mut(i) {
                                                    r.scopes.content = !r.scopes.content;
                                                }
                                                cx.notify();
                                            });
                                        })
                                    })
                                    .child({
                                        let entity = cx.entity();
                                        Button::new(SharedString::from(format!(
                                            "policy-scope-archive-{i}"
                                        )))
                                        .w(px(52.))
                                        .h(px(22.))
                                        .label("压缩包")
                                        .selected(scopes.archive)
                                        .on_click(move |_, _, cx| {
                                            entity.update(cx, |this, cx| {
                                                if let Some(r) = this.policy.rules.get_mut(i) {
                                                    r.scopes.archive = !r.scopes.archive;
                                                }
                                                cx.notify();
                                            });
                                        })
                                    })
                                    .child(
                                        div()
                                            .w(px(40.))
                                            .text_xs()
                                            .text_color(tokens.text_tertiary)
                                            .child(source),
                                    )
                                    .child({
                                        let entity = cx.entity();
                                        Button::new(SharedString::from(format!(
                                            "policy-delete-{i}"
                                        )))
                                        .ghost()
                                        .w(px(44.))
                                        .label("删除")
                                        .on_click(move |_, _, cx| {
                                            entity.update(cx, |this, cx| {
                                                if i < this.policy.rules.len() {
                                                    this.policy.rules.remove(i);
                                                }
                                                cx.notify();
                                            });
                                        })
                                    })
                            })),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().child(Input::new(&self.new_rule_path)))
                            .children(
                                [
                                    (PolicyRuleKind::Dir, "目录"),
                                    (PolicyRuleKind::Glob, "Glob"),
                                    (PolicyRuleKind::Regex, "正则"),
                                ]
                                .into_iter()
                                .map(|(kind, label)| {
                                    let entity = cx.entity();
                                    Button::new(SharedString::from(format!(
                                        "policy-kind-{}",
                                        kind.label()
                                    )))
                                    .w(px(56.))
                                    .label(label)
                                    .selected(self.new_rule_kind == kind)
                                    .on_click(move |_, _, cx| {
                                        entity.update(cx, |this, cx| {
                                            this.new_rule_kind = kind;
                                            cx.notify();
                                        });
                                    })
                                }),
                            )
                            .child({
                                let entity = cx.entity();
                                Button::new("policy-add")
                                    .primary()
                                    .label("添加")
                                    .on_click(move |_, window, cx| {
                                        entity.update(cx, |this, cx| {
                                            this.add_policy_rule(window, cx)
                                        })
                                    })
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .children(
                                [
                                    ("文件", true),
                                    ("全文", false),
                                    ("压缩包", false),
                                ]
                                .into_iter()
                                .map(|(label, _)| {
                                    let entity = cx.entity();
                                    let scope = match label {
                                        "文件" => findx2_policy::Scope::FileIndex,
                                        "全文" => findx2_policy::Scope::Content,
                                        _ => findx2_policy::Scope::Archive,
                                    };
                                    let on = self.new_rule_scopes.get(scope);
                                    Button::new(SharedString::from(format!(
                                        "new-rule-scope-{label}"
                                    )))
                                    .w(px(64.))
                                    .h(px(24.))
                                    .label(label)
                                    .selected(on)
                                    .on_click(move |_, _, cx| {
                                        entity.update(cx, |this, cx| {
                                            match scope {
                                                findx2_policy::Scope::FileIndex => {
                                                    this.new_rule_scopes.file_index =
                                                        !this.new_rule_scopes.file_index
                                                }
                                                findx2_policy::Scope::Content => {
                                                    this.new_rule_scopes.content =
                                                        !this.new_rule_scopes.content
                                                }
                                                findx2_policy::Scope::Archive => {
                                                    this.new_rule_scopes.archive =
                                                        !this.new_rule_scopes.archive
                                                }
                                            }
                                            cx.notify();
                                        });
                                    })
                                }),
                            )
                            .child(div().flex_1())
                            .child({
                                let entity = cx.entity();
                                Button::new("policy-reload")
                                    .label("从服务加载")
                                    .on_click(move |_, _, cx| {
                                        entity.update(cx, |this, cx| {
                                            this.request_policy_get(cx)
                                        })
                                    })
                            })
                            .child({
                                let entity = cx.entity();
                                Button::new("policy-defaults")
                                    .label("恢复默认")
                                    .on_click(move |_, _, cx| {
                                        entity.update(cx, |this, cx| {
                                            this.policy =
                                                findx2_policy::IndexPolicy::with_defaults();
                                            this.policy_result =
                                                "已恢复默认规则；点「应用策略」后生效".into();
                                            cx.notify();
                                        });
                                    })
                            })
                            .child({
                                let entity = cx.entity();
                                Button::new("policy-apply")
                                    .primary()
                                    .label("应用策略")
                                    .on_click(move |_, _, cx| {
                                        entity.update(cx, |this, cx| {
                                            this.request_policy_set(cx)
                                        })
                                    })
                            }),
                    )
                    .child(settings_note(
                        "应用后立即对现有条目做增量增删：文件索引打墓碑/复活；全文按 FRN 删除/补抽；压缩包在启用时后台重扫。",
                        tokens,
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().child(Input::new(&self.policy_test_path)))
                            .child({
                                let entity = cx.entity();
                                Button::new("policy-test")
                                    .label("测试路径")
                                    .on_click(move |_, _, cx| {
                                        entity.update(cx, |this, cx| {
                                            this.request_policy_test(cx)
                                        })
                                    })
                            }),
                    )
                    .child(settings_note(&self.policy_result, tokens)),
            )
            .into_any_element()
    }

    fn render_index_meta(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> AnyElement {
        v_flex().w_full().gap_4()
            .child(
                settings_card(tokens).child(section_title("元数据", tokens))
            .child(
                Checkbox::new("backfill")
                    .checked(self.settings.enable_metadata_backfill)
                    .label("回填文件的时间和大小")
                    .on_change({
                    let entity = cx.entity();
                    move |checked, _, cx| {
                        entity.update(cx, |this, cx| {
                        this.settings.enable_metadata_backfill = *checked;
                        this.apply_settings(cx);
                        cx.notify();
                        });
                    }
                }),
            )
            .child(
                Checkbox::new("full-stat")
                    .checked(self.settings.first_index_full_metadata)
                    .label("首次建库时读取完整信息")
                    .on_change({
                    let entity = cx.entity();
                    move |checked, _, cx| {
                        entity.update(cx, |this, cx| {
                        this.settings.first_index_full_metadata = *checked;
                        this.apply_settings(cx);
                        cx.notify();
                        });
                    }
                }),
            )
            .child(
                Checkbox::new("everything-ipc")
                    .checked(self.settings.enable_everything_ipc)
                    .label("启用 Everything IPC（仅 Windows；Unix 不提供此接口）")
                    .on_change({
                    let entity = cx.entity();
                    move |checked, _, cx| {
                        entity.update(cx, |this, cx| {
                        this.settings.enable_everything_ipc = *checked;
                        this.apply_settings(cx);
                        cx.notify();
                        });
                    }
                }),
            )
            .child(
                h_flex()
                    .h(px(36.))
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .w(px(160.))
                            .flex_shrink_0()
                            .text_sm()
                            .child("落盘间隔（秒）"),
                    )
                    .child(
                        div()
                            .w(px(140.))
                            .flex_shrink_0()
                            .child(Input::new(&self.save_interval)),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.text_secondary)
                    .child("服务选项保存后自动应用；维护操作在「服务」页执行并保留完整备份。Unix 写入当前用户服务配置并恢复原运行状态；Windows 使用 SCM。"),
            )
            .child(settings_note(
                "修改即时保存，可在高级维护中应用到已安装的服务。",
                tokens,
            ))
        )
            .into_any_element()
    }

    fn render_search_tab(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        settings_page()
            .child(
            settings_card(tokens)
                .child(section_title("搜索", tokens))
                .child(
                    h_flex().h(px(36.)).items_center().child(
                        Checkbox::new("pinyin")
                            .checked(self.settings.pinyin_default)
                            .label("默认拼音匹配")
                            .on_change({
                                let entity = cx.entity();
                                move |checked, _, cx| {
                                    entity.update(cx, |this, cx| {
                                        this.settings.pinyin_default = *checked;
                                        this.apply_settings(cx);
                                        cx.notify();
                                    });
                                }
                            }),
                    ),
                )
                .child(settings_note("可用全拼或简拼。更多写法见语法帮助。", tokens))
                .child(
                    h_flex()
                        .h(px(36.))
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .w(px(160.))
                                .flex_shrink_0()
                                .text_sm()
                                .child("结果上限"),
                        )
                        .child(
                            div()
                                .w(px(140.))
                                .flex_shrink_0()
                                .child(Input::new(&self.search_limit)),
                        )
                        .child({
                            let entity = cx.entity();
                            Button::new("syntax")
                                .w(px(96.))
                                .flex_shrink_0()
                                .label("语法帮助")
                                .on_click(move |_, _, cx| {
                                    entity.update(cx, |this, cx| {
                                        this.show_syntax = true;
                                        cx.notify();
                                    });
                                })
                        }),
                )
                .child(settings_note(
                    "须为 1 到 4294967295 的整数，默认 5000。输入即时生效，无效输入会被忽略并提示。",
                    tokens,
                ))
            )
            .child(self.render_content_query(tokens, cx))
    }

    /// 索引页的派生索引小节（全文 / OCR / 压缩包 / 范围 / 高级）。
    fn render_content_tab(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w_full()
            .gap_4()
            .child(self.render_content_status(tokens, cx))
            .child(self.render_ocr_card(tokens, cx))
            .child(self.render_archive_card(tokens, cx))
            .child(self.render_content_scope(tokens, cx))
            .child(self.render_content_advanced(tokens, cx))
    }

    /// 压缩包内文件名索引（P1：zip/apk/jar/epub/msix/…；只读目录，不解压）。
    fn render_archive_card(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let st = self.session.read(cx).content_index.clone();
        let building = st.archive_state == "building";
        let ready = st.archive_state == "ready";
        let failed = st.archive_state == "failed" || st.archive_state == "stale";
        let state_line = if building {
            format!(
                "扫描中 · 压缩包 {} 个 · 条目 {} 条 · 失败 {}",
                st.archive_archives, st.archive_docs, st.archive_failed
            )
        } else if ready {
            format!(
                "已启用 · {} 个条目（来自 {} 个压缩包）",
                st.archive_docs, st.archive_archives
            )
        } else if failed {
            format!(
                "失败：{}",
                st.archive_error
                    .clone()
                    .unwrap_or_else(|| st.archive_detail.clone())
            )
        } else if st.archive_state == "missing" {
            "未建立（开启后扫描）".to_string()
        } else {
            "未启用".to_string()
        };
        settings_card(tokens)
            .child(section_title("压缩包内文件名", tokens))
            .child(settings_note(
                "可选：索引 zip / apk / jar / epub / msix 等常见压缩包内的文件路径。只读取目录，不解压内容、不进全文索引；结果里以“压缩包 + 内含匹配”的形式出现。",
                tokens,
            ))
            .child(self.service_switch_row(
                "archive-enabled",
                "索引压缩包内文件名",
                "开启后后台扫描；关闭只是不查询/不更新，已建目录保留",
                self.settings.archive_enabled,
                building,
                tokens,
                cx,
                |this, on, cx| {
                    this.settings.archive_enabled = *on;
                    this.apply_settings(cx);
                    this.request_archive_set(*on, cx);
                },
            ))
            .child(settings_kv("状态", &state_line, tokens))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("archive-build")
                            .label(if ready { "重新扫描" } else { "开始扫描" })
                            .disabled(building || !self.settings.archive_enabled)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_archive_build(true, cx)
                            })),
                    ),
            )
            .child(settings_note(
                "P1 支持 ZIP 家族、TAR/TAR.GZ；7z/RAR/ISO 与包内全文搜索在后续版本。",
                tokens,
            ))
    }

    /// 可选 OCR：默认关闭；开启后才下载组件（图片 / 扫描版 PDF 可搜）。
    fn render_ocr_card(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let st = self.session.read(cx).content_index.clone();
        let installing = st.ocr_state == "installing";
        let ready = st.ocr_state == "ready";
        let failed = st.ocr_state == "error";
        let content_enabled = self.settings.content_enabled;
        let checked = self.settings.content_ocr_enabled;
        let state_line = if installing {
            format!(
                "下载中 {}%（{} / {}）",
                st.ocr_progress,
                crate::search_logic::format_size(st.ocr_bytes, false),
                crate::search_logic::format_size(st.ocr_total.max(1), false)
            )
        } else if ready {
            if st.ocr_detail.is_empty() {
                "已启用".to_string()
            } else {
                format!("已启用 · {}", st.ocr_detail)
            }
        } else if failed {
            format!("失败：{}", st.ocr_detail)
        } else if st.ocr_state == "missing" {
            "组件缺失，等待下载".to_string()
        } else {
            "未启用（组件尚未下载）".to_string()
        };

        settings_card(tokens)
            .child(section_title("文字识别（OCR）", tokens))
            .child(settings_note(
                "可选功能：图片和扫描版 PDF 里没有文字层，需要本机 OCR。开启后才下载组件（约 33MB：ONNX Runtime + PP-OCRv6 中英文模型），文件内容不上传。",
                tokens,
            ))
            .child(self.service_switch_row(
                "ocr-enabled",
                "启用文字识别",
                "关闭后不下载、不识别；已建索引里的旧 OCR 文本仍可搜",
                checked,
                !content_enabled || installing,
                tokens,
                cx,
                |this, on, cx| {
                    this.settings.content_ocr_enabled = *on;
                    this.apply_settings(cx);
                    this.request_ocr_set(*on, cx);
                },
            ))
            .child(settings_kv("状态", &state_line, tokens))
            .when(installing, |v| {
                v.child(
                    div()
                        .w_full()
                        .h(px(6.))
                        .rounded_sm()
                        .bg(tokens.border_soft)
                        .child(
                            div()
                                .h_full()
                                .rounded_sm()
                                .bg(tokens.accent)
                                .w(gpui_kit::relative(st.ocr_progress as f32 / 100.0)),
                        ),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("ocr-retry")
                            .label(if failed { "重试下载" } else { "下载/启用" })
                            .disabled(!content_enabled || installing || ready)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings.content_ocr_enabled = true;
                                this.apply_settings(cx);
                                this.request_ocr_set(true, cx);
                            })),
                    )
                    .child(
                        Button::new("ocr-backfill")
                            .label("识别扫描件/图片")
                            .disabled(!ready)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_ocr_backfill(cx)
                            })),
                    )
                    .child(
                        Button::new("ocr-remove")
                            .label("删除组件")
                            .disabled(installing || (!ready && st.ocr_state != "error"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_ocr_remove(cx)
                            })),
                    ),
            )
            .child(settings_note(
                "首次启用会自动回填已建立的索引（只重抽 PDF/图片，不重建整个库）。删除组件会先关闭 OCR；正在构建时请先取消。",
                tokens,
            ))
    }

    fn content_dir_label(&self) -> String {
        format!("{}.content", self.settings.index_path)
    }

    /// 设置页展示的内容目录：优先 service 上报的实际挂载路径（dev 隔离 service
    /// 与 GUI 设置里的正式库路径不同）；老服务未上报时回退到本地推导。
    fn content_dir_shown(&self, cx: &App) -> String {
        let dir = self.session.read(cx).content_index.dir.clone();
        if dir.is_empty() {
            self.content_dir_label()
        } else {
            dir
        }
    }

    /// 辅库状态行：有库报篇数体积，无库明示降级（与查询开关文案呼应）。
    fn aux_state_line(docs: u64, bytes: u64) -> String {
        if docs == 0 {
            "未建（查询自动降级为主库）".to_string()
        } else {
            format!(
                "{} 篇 · {}",
                docs,
                crate::search_logic::format_size(bytes, false)
            )
        }
    }

    fn content_state_label(state: &str) -> &'static str {
        if state == findx2_ipc::content_state::MISSING {
            "未建立"
        } else if state == findx2_ipc::content_state::BUILDING {
            "构建中"
        } else if state == findx2_ipc::content_state::READY {
            "就绪"
        } else if state == findx2_ipc::content_state::STALE {
            "需重建"
        } else if state == findx2_ipc::content_state::FAILED {
            "失败"
        } else if state == findx2_ipc::content_state::DISABLED {
            "已停用"
        } else if state.is_empty() {
            "未知（旧服务）"
        } else {
            "未知"
        }
    }

    /// 构建/重建：发 IPC 后靠 2s 状态轮询刷新进度；结果进右下 hint。
    fn request_content_build(&mut self, rebuild: bool, cx: &mut Context<Self>) {
        let (ipc, endpoint) = self
            .session
            .read_with(cx, |s, _| (s.ipc.clone(), s.endpoint.clone()));
        let label = if rebuild { "重建" } else { "构建" };
        let max_file_mb = self.settings.content_max_file_mb;
        let index_kinds = crate::settings_logic::content_kind_mask(&self.settings);
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentBuild {
                        rebuild,
                        max_file_mb,
                        index_kinds,
                        ocr_only: false,
                    },
                )
                .await
                .map_err(|_| "IPC 通道已关闭".to_string())
                .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                this.hint = match result {
                    Ok(findx2_ipc::IpcResponse::Pong) => {
                        format!("已发送{label}请求，进度随状态轮询刷新").into()
                    }
                    Ok(findx2_ipc::IpcResponse::Error { message }) => {
                        format!("{label}被拒绝：{message}").into()
                    }
                    Ok(_) => format!("{label}返回了非预期的响应类型").into(),
                    Err(e) => format!("{label}请求失败：{e}").into(),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn add_policy_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.new_rule_path.read(cx).value().trim().to_string();
        if path.is_empty() {
            self.policy_result = "请输入目录/模式".into();
            cx.notify();
            return;
        }
        if !self.new_rule_scopes.any() {
            self.policy_result = "请至少选择一个作用域（文件 / 全文 / 压缩包）".into();
            cx.notify();
            return;
        }
        let base = if findx2_policy::is_absolute_rule_path(&path) {
            findx2_policy::Base::Absolute
        } else {
            findx2_policy::Base::AllVolumes
        };
        let pattern = match self.new_rule_kind {
            PolicyRuleKind::Dir => findx2_policy::RulePattern::DirPrefix { base, path },
            PolicyRuleKind::Glob => findx2_policy::RulePattern::Glob {
                base,
                pattern: path,
            },
            PolicyRuleKind::Regex => findx2_policy::RulePattern::Regex {
                base,
                pattern: path,
            },
        };
        self.policy.revision = self.policy.revision.saturating_add(1);
        self.policy.rules.push(findx2_policy::ExcludeRule {
            id: format!("user:{}", self.policy.revision),
            pattern,
            scopes: self.new_rule_scopes,
            source: findx2_policy::RuleSource::User,
            enabled: self.new_rule_scopes.any(),
            note: String::new(),
        });
        self.new_rule_path
            .update(cx, |i, cx| i.set_value("", window, cx));
        self.policy_result = "已添加到列表；点「应用策略」后生效".into();
        cx.notify();
    }

    fn request_policy_get(&mut self, cx: &mut Context<Self>) {
        let (ipc, endpoint) = self
            .session
            .read_with(cx, |s, _| (s.ipc.clone(), s.endpoint.clone()));
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(endpoint, findx2_ipc::IpcRequest::PolicyGet)
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(findx2_ipc::IpcResponse::Policy { policy })) => {
                        this.policy = policy;
                        this.policy_result =
                            format!("已读取服务端策略：{} 条规则", this.policy.rules.len());
                    }
                    Ok(Ok(findx2_ipc::IpcResponse::Error { message })) => {
                        this.policy_result = format!("读取策略失败：{message}");
                    }
                    Ok(Ok(_)) => this.policy_result = "读取策略返回了非预期响应".into(),
                    Ok(Err(e)) => this.policy_result = format!("读取策略失败：{e}"),
                    Err(e) => this.policy_result = format!("读取策略失败：{e}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn request_policy_set(&mut self, cx: &mut Context<Self>) {
        let policy = self.policy.clone();
        let (ipc, endpoint) = self
            .session
            .read_with(cx, |s, _| (s.ipc.clone(), s.endpoint.clone()));
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(endpoint, findx2_ipc::IpcRequest::PolicySet { policy })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.policy_result = match result {
                    Ok(Ok(findx2_ipc::IpcResponse::Policy { policy })) => {
                        this.policy = policy;
                        if this.policy.rules.is_empty() {
                            "策略已应用（没有规则）".to_string()
                        } else {
                            format!("策略已应用：{} 条规则", this.policy.rules.len())
                        }
                    }
                    Ok(Ok(findx2_ipc::IpcResponse::Error { message })) => {
                        format!("策略被拒绝：{message}")
                    }
                    Ok(Ok(_)) => "策略返回了非预期响应".to_string(),
                    Ok(Err(e)) => format!("策略请求失败：{e}"),
                    Err(e) => format!("策略请求失败：{e}"),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn request_policy_test(&mut self, cx: &mut Context<Self>) {
        let path = self.policy_test_path.read(cx).value().to_string();
        if path.trim().is_empty() {
            self.policy_result = "请输入要测试的完整路径".into();
            cx.notify();
            return;
        }
        let (ipc, endpoint) = self
            .session
            .read_with(cx, |s, _| (s.ipc.clone(), s.endpoint.clone()));
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(endpoint, findx2_ipc::IpcRequest::PolicyTest { path })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.policy_result = match result {
                    Ok(Ok(findx2_ipc::IpcResponse::PolicyTest {
                        matches,
                        file_index,
                        content,
                        archive,
                    })) => {
                        let ids: Vec<String> = matches
                            .iter()
                            .map(|m| format!("{}（{}）", m.id, m.source))
                            .collect();
                        format!(
                            "文件 {} · 全文 {} · 压缩包 {}｜命中：{}",
                            if file_index { "排除" } else { "保留" },
                            if content { "排除" } else { "保留" },
                            if archive { "排除" } else { "保留" },
                            if ids.is_empty() { "无".to_string() } else { ids.join(", ") }
                        )
                    }
                    Ok(Ok(findx2_ipc::IpcResponse::Error { message })) => {
                        format!("测试失败：{message}")
                    }
                    Ok(Ok(_)) => "测试返回了非预期响应".to_string(),
                    Ok(Err(e)) => format!("测试请求失败：{e}"),
                    Err(e) => format!("测试请求失败：{e}"),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn request_content_cancel(&mut self, cx: &mut Context<Self>) {
        let (ipc, endpoint) = self
            .session
            .read_with(cx, |s, _| (s.ipc.clone(), s.endpoint.clone()));
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(endpoint, findx2_ipc::IpcRequest::ContentCancel)
                .await
                .map_err(|_| "IPC 通道已关闭".to_string())
                .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                this.hint = match result {
                    Ok(_) => "已发送取消请求".into(),
                    Err(e) => format!("取消请求失败：{e}").into(),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn request_ocr_set(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let (ipc, endpoint) = self
            .session
            .read_with(cx, |s, _| (s.ipc.clone(), s.endpoint.clone()));
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(endpoint, findx2_ipc::IpcRequest::OcrSet { enabled })
                .await
                .map_err(|_| "IPC 通道已关闭".to_string())
                .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                this.hint = match result {
                    Ok(findx2_ipc::IpcResponse::Pong) => {
                        if enabled {
                            "已请求启用 OCR；组件下载与首次识别进度见状态行".into()
                        } else {
                            "OCR 已关闭".into()
                        }
                    }
                    Ok(findx2_ipc::IpcResponse::Error { message }) => {
                        format!("OCR 请求被拒绝：{message}").into()
                    }
                    Ok(_) => "OCR 返回了非预期的响应类型".into(),
                    Err(e) => format!("OCR 请求失败：{e}").into(),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn request_ocr_remove(&mut self, cx: &mut Context<Self>) {
        let (ipc, endpoint) = self
            .session
            .read_with(cx, |s, _| (s.ipc.clone(), s.endpoint.clone()));
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(endpoint, findx2_ipc::IpcRequest::OcrRemove)
                .await
                .map_err(|_| "IPC 通道已关闭".to_string())
                .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                match &result {
                    Ok(findx2_ipc::IpcResponse::Pong) => {
                        this.settings.content_ocr_enabled = false;
                        this.apply_settings(cx);
                        this.hint = "OCR 组件已删除".into();
                    }
                    Ok(findx2_ipc::IpcResponse::Error { message }) => {
                        this.hint = format!("删除 OCR 组件失败：{message}").into();
                    }
                    Ok(_) => {
                        this.hint = "删除 OCR 组件返回了非预期的响应类型".into();
                    }
                    Err(e) => {
                        this.hint = format!("删除 OCR 组件失败：{e}").into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 只重抽 PDF/图片（OCR 回填）；正常构建不受影响。
    fn request_ocr_backfill(&mut self, cx: &mut Context<Self>) {
        let (ipc, endpoint) = self
            .session
            .read_with(cx, |s, _| (s.ipc.clone(), s.endpoint.clone()));
        let max_file_mb = self.settings.content_max_file_mb;
        let index_kinds = crate::settings_logic::content_kind_mask(&self.settings);
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentBuild {
                        rebuild: false,
                        max_file_mb,
                        index_kinds,
                        ocr_only: true,
                    },
                )
                .await
                .map_err(|_| "IPC 通道已关闭".to_string())
                .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                this.hint = match result {
                    Ok(findx2_ipc::IpcResponse::Pong) => {
                        "已开始重新识别扫描件/图片，进度见状态行".into()
                    }
                    Ok(findx2_ipc::IpcResponse::Error { message }) => {
                        format!("OCR 回填被拒绝：{message}").into()
                    }
                    Ok(_) => "OCR 回填返回了非预期的响应类型".into(),
                    Err(e) => format!("OCR 回填请求失败：{e}").into(),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn request_archive_set(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let (ipc, endpoint) = self
            .session
            .read_with(cx, |s, _| (s.ipc.clone(), s.endpoint.clone()));
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(endpoint, findx2_ipc::IpcRequest::ArchiveSet { enabled })
                .await
                .map_err(|_| "IPC 通道已关闭".to_string())
                .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                this.hint = match result {
                    Ok(findx2_ipc::IpcResponse::Pong) => {
                        if enabled {
                            "已开启压缩包内文件名索引；扫描进度见状态行".into()
                        } else {
                            "已关闭压缩包内文件名索引".into()
                        }
                    }
                    Ok(findx2_ipc::IpcResponse::Error { message }) => {
                        format!("压缩包索引请求被拒绝：{message}").into()
                    }
                    Ok(_) => "压缩包索引返回了非预期的响应类型".into(),
                    Err(e) => format!("压缩包索引请求失败：{e}").into(),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn request_archive_build(&mut self, rebuild: bool, cx: &mut Context<Self>) {
        let (ipc, endpoint) = self
            .session
            .read_with(cx, |s, _| (s.ipc.clone(), s.endpoint.clone()));
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(endpoint, findx2_ipc::IpcRequest::ArchiveBuild { rebuild })
                .await
                .map_err(|_| "IPC 通道已关闭".to_string())
                .and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                this.hint = match result {
                    Ok(findx2_ipc::IpcResponse::Pong) => "已开始扫描压缩包，进度见状态行".into(),
                    Ok(findx2_ipc::IpcResponse::Error { message }) => {
                        format!("压缩包扫描被拒绝：{message}").into()
                    }
                    Ok(_) => "压缩包扫描返回了非预期的响应类型".into(),
                    Err(e) => format!("压缩包扫描请求失败：{e}").into(),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn render_content_status(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let st = self.session.read(cx).content_index.clone();
        let building = st.state == findx2_ipc::content_state::BUILDING;
        let progress_pct = if st.entry_total > 0 && building {
            ((st.scanned.min(st.entry_total) as f64 / st.entry_total as f64) * 100.0) as u32
        } else {
            0
        };
        let state_line = if st.detail.is_empty() {
            Self::content_state_label(&st.state).to_string()
        } else {
            format!("{}（{}）", Self::content_state_label(&st.state), st.detail)
        };
        settings_card(tokens)
            .child(section_title("全文索引状态", tokens))
            .child(settings_note(
                "内容倒排与文件名索引独立存放；schema v1 多卷 key 隔离。构建跳过系统/程序/缓存目录。未建时 content: 查询走慢速逐文件。",
                tokens,
            ))
            .child(settings_kv("索引目录", &self.content_dir_shown(cx), tokens))
            .child(settings_kv("状态", &state_line, tokens))
            .child(settings_kv(
                "文档 / 体积",
                &format!(
                    "{} 篇 · {}",
                    st.docs,
                    crate::search_logic::format_size(st.bytes, false)
                ),
                tokens,
            ))
            .child(settings_kv(
                "拼音辅库（首字母）",
                &Self::aux_state_line(st.aux_ini_docs, st.aux_ini_bytes),
                tokens,
            ))
            .child(settings_kv(
                "拼音辅库（全拼）",
                &Self::aux_state_line(st.aux_full_docs, st.aux_full_bytes),
                tokens,
            ))
            .when(building, |v| {
                v.child(
                    div()
                        .w_full()
                        .h(px(6.))
                        .rounded_sm()
                        .bg(tokens.border_soft)
                        .child(
                            div()
                                .h_full()
                                .rounded_sm()
                                .bg(tokens.accent)
                                .w(gpui_kit::relative(progress_pct as f32 / 100.0)),
                        ),
                )
                .child(settings_note(
                    &format!(
                        "构建进度 {}/{}（{}%）· 已抽取 {} · 跳过 {} · 失败 {}",
                        st.scanned,
                        st.entry_total,
                        progress_pct,
                        st.extracted,
                        st.skipped,
                        st.failed
                    ),
                    tokens,
                ))
            })
            .when_some(st.error.clone(), |v, err| {
                v.child(
                    div()
                        .text_xs()
                        .text_color(tokens.error)
                        .child(format!("异常：{err}"))
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("content-build")
                            .label("构建索引")
                            .disabled(
                                building
                                    || !self.settings.content_enabled
                                    || st.state == findx2_ipc::content_state::STALE,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_content_build(false, cx)
                            })),
                    )
                    .child(
                        Button::new("content-rebuild")
                            .label("重建")
                            .disabled(building || !self.settings.content_enabled)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_content_build(true, cx)
                            })),
                    )
                    .child(
                        Button::new("content-cancel")
                            .label("取消")
                            .disabled(!building)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_content_cancel(cx)
                            })),
                    ),
            )
            .child(settings_note(
                "构建为增量复用（旧索引构建期间照常服务）；重建删除旧库全量重来。中断后再次重建会从断点继续，点“取消”才放弃进度。",
                tokens,
            ))
    }

    fn render_content_query(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = self.settings.content_default_mode;
        settings_card(tokens)
            .child(section_title("查询行为", tokens))
            .child(self.service_switch_row(
                "content-enabled",
                "启用全文搜索",
                "关闭后搜索页隐藏全文入口；已建索引与增量跟随不受影响",
                self.settings.content_enabled,
                false,
                tokens,
                cx,
                |this, on, cx| {
                    this.settings.content_enabled = *on;
                    this.apply_settings(cx);
                    if *on {
                        // 首次开启：索引缺失/过期才算“创建”，已就绪不重复构建。
                        let st = this.session.read(cx).content_index.clone();
                        let missing = st.state.is_empty()
                            || st.state == findx2_ipc::content_state::MISSING
                            || st.state == findx2_ipc::content_state::FAILED;
                        let stale = st.state == findx2_ipc::content_state::STALE;
                        if missing || stale {
                            this.request_content_build(stale, cx);
                            this.hint = "已开启全文检索，正在后台创建索引…".into();
                        }
                    }
                    cx.notify();
                },
            ))
            .child(
                h_flex()
                    .h(px(36.))
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(160.))
                            .flex_shrink_0()
                            .text_sm()
                            .child("默认搜索模式"),
                    )
                    .children(
                        [
                            ContentDefaultMode::Name,
                            ContentDefaultMode::Content,
                            ContentDefaultMode::Mix,
                        ]
                        .into_iter()
                        .map(|m| {
                            let entity = cx.entity();
                            Button::new(SharedString::from(format!(
                                "content-mode-{}",
                                m.as_str()
                            )))
                            .w(px(80.))
                            .flex_shrink_0()
                            .label(m.label())
                            .selected(mode == m)
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |this, cx| {
                                    this.settings.content_default_mode = m;
                                    this.apply_settings(cx);
                                    cx.notify();
                                });
                            })
                        }),
                    ),
            )
            .child(settings_note(
                "文件名：只搜文件名；全文：只搜内容，保留类型/时间/大小过滤；混合：两者并集。",
                tokens,
            ))
            .child(self.service_switch_row(
                "content-snippet",
                "命中摘要",
                "结果表第二行与预览窗显示命中上下文",
                self.settings.content_snippet,
                false,
                tokens,
                cx,
                |this, on, cx| {
                    this.settings.content_snippet = *on;
                    this.apply_settings(cx);
                    cx.notify();
                },
            ))
            .child(self.service_switch_row(
                "content-pinyin-initials",
                "全文拼音首字母",
                "content: 查询支持首字母（如 qw 命中“全文”）；辅库未建时自动降级",
                self.settings.content_pinyin_initials,
                false,
                tokens,
                cx,
                |this, on, cx| {
                    this.settings.content_pinyin_initials = *on;
                    this.apply_settings(cx);
                    cx.notify();
                },
            ))
            .child(self.service_switch_row(
                "content-pinyin-full",
                "全文拼音全拼",
                "content: 查询支持全拼（如 quan wen 命中“全文”）；辅库未建时自动降级",
                self.settings.content_pinyin_full,
                false,
                tokens,
                cx,
                |this, on, cx| {
                    this.settings.content_pinyin_full = *on;
                    this.apply_settings(cx);
                    cx.notify();
                },
            ))
            .child(
                h_flex()
                    .h(px(36.))
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .w(px(160.))
                            .flex_shrink_0()
                            .text_sm()
                            .child("混合模式内容上限"),
                    )
                    .child(
                        div()
                            .w(px(140.))
                            .flex_shrink_0()
                            .child(Input::new(&self.content_mix_limit)),
                    ),
            )
            .child(settings_note(
                "1 到 100000 的整数，默认 200。输入即时生效，无效输入会被忽略并提示。",
                tokens,
            ))
    }

    fn render_content_scope(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        settings_card(tokens)
            .child(section_title("索引范围与限额", tokens))
            .child(settings_note(
                "范围跟随「索引」页的磁盘勾选与排除策略；内容库从同一文件名索引全量构建。",
                tokens,
            ))
            .child(
                h_flex()
                    .h(px(36.))
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .w(px(160.))
                            .flex_shrink_0()
                            .text_sm()
                            .child("纯文本单文件上限（MB）"),
                    )
                    .child(
                        div()
                            .w(px(140.))
                            .flex_shrink_0()
                            .child(Input::new(&self.content_max_file)),
                    ),
            )
            .child(settings_note(
                "1 到 512 的整数 MB，默认 64；只作用于纯文本/代码。Office/PDF 等富格式另有 512MB 上限（体积大头是图片）。下次构建/重建生效，已索引文件要重建才会重新抽取。",
                tokens,
            ))
            .child(self.service_switch_row(
                "content-office",
                "抽取 Office 文档",
                "docx / xlsx / pptx（纯 Rust 解析）",
                self.settings.content_index_office,
                false,
                tokens,
                cx,
                |this, on, cx| {
                    this.settings.content_index_office = *on;
                    this.apply_settings(cx);
                    cx.notify();
                },
            ))
            .child(self.service_switch_row(
                "content-pdf",
                "抽取 PDF",
                "扫描版与损坏文件自动跳过",
                self.settings.content_index_pdf,
                false,
                tokens,
                cx,
                |this, on, cx| {
                    this.settings.content_index_pdf = *on;
                    this.apply_settings(cx);
                    cx.notify();
                },
            ))
            .child(self.service_switch_row(
                "content-code",
                "抽取代码文件",
                "80+ 代码/配置文件扩展名",
                self.settings.content_index_code,
                false,
                tokens,
                cx,
                |this, on, cx| {
                    this.settings.content_index_code = *on;
                    this.apply_settings(cx);
                    cx.notify();
                },
            ))
            .child(settings_note(
                "另支持 txt/md/csv/log 等纯文本；老 doc/xls、压缩包内文件、图片 OCR 跳过。索引类型的改动在下次构建/重建时生效。",
                tokens,
            ))
    }

    fn render_content_advanced(
        &self,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        settings_card(tokens)
            .child(
                h_flex().h(px(36.)).items_center().justify_between().child(section_title(
                    "高级",
                    tokens,
                )).child({
                    let entity = cx.entity();
                    Button::new("content-advanced")
                        .ghost()
                        .w(px(112.))
                        .flex_shrink_0()
                        .selected(self.content_advanced)
                        .label(if self.content_advanced { "收起" } else { "展开" })
                        .on_click(move |_, _, cx| {
                            entity.update(cx, |this, cx| {
                                this.content_advanced = !this.content_advanced;
                                cx.notify();
                            });
                        })
                }),
            )
            .when(self.content_advanced, |card| {
                card.child(self.service_switch_row(
                    "content-follow",
                    "增量跟随",
                    "service 常驻时文件变更自动更新内容索引；关闭则只保留已建快照",
                    self.settings.content_follow_incremental,
                    false,
                    tokens,
                    cx,
                    |this, on, cx| {
                        this.settings.content_follow_incremental = *on;
                        this.apply_settings(cx);
                        cx.notify();
                    },
                ))
                .child(
                    h_flex()
                        .h(px(36.))
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .w(px(160.))
                                .flex_shrink_0()
                                .text_sm()
                                .child("攒批文档数"),
                        )
                        .child(
                            div()
                                .w(px(140.))
                                .flex_shrink_0()
                                .child(Input::new(&self.content_commit_docs)),
                        ),
                )
                .child(
                    h_flex()
                        .h(px(36.))
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .w(px(160.))
                                .flex_shrink_0()
                                .text_sm()
                                .child("攒批间隔（秒）"),
                        )
                        .child(
                            div()
                                .w(px(140.))
                                .flex_shrink_0()
                                .child(Input::new(&self.content_commit_secs)),
                        ),
                )
                .child(settings_note(
                    "增量线程按文档数或间隔 commit；改动需应用到服务后生效。",
                    tokens,
                ))
            })
    }

    fn refresh_service(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let (snapshot, auto) = cx
                .background_spawn(async {
                    let s = crate::service_control::snapshot();
                    let a = crate::autostart::read();
                    (s, a)
                })
                .await;
            this.update(cx, |this, cx| {
                this.autostart_enabled = auto.enabled;
                this.autostart_supported = auto.supported && auto.unsupported_reason.is_none();
                match snapshot {
                    Ok(s) => {
                        this.service_hint.clear();
                        if this.service_snapshot.is_none()
                            && this.session.read(cx).live
                            && let Ok((interval, backfill, everything)) =
                                crate::service_control::official_runtime_options(&s)
                        {
                            this.settings.save_interval_secs = interval;
                            this.settings.enable_metadata_backfill = backfill;
                            this.settings.enable_everything_ipc = everything;
                            this.session.update(cx, |session, _| {
                                session.settings.save_interval_secs = interval;
                                session.settings.enable_metadata_backfill = backfill;
                                session.settings.enable_everything_ipc = everything;
                            });
                        }
                        this.service_snapshot = Some(s);
                    }
                    Err(e) => {
                        this.service_snapshot = None;
                        this.service_hint = e;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
    fn service_locked(&self, cx: &App) -> bool {
        self.service_busy
            || self.service_snapshot.is_none()
            || (cfg!(unix) && !self.session.read(cx).official_product)
    }

    fn queue_service(&mut self, action: crate::service_control::Action, cx: &mut Context<Self>) {
        if self.service_locked(cx) {
            return;
        }
        if action.needs_confirmation() {
            self.service_pending = Some(action);
            cx.notify();
            return;
        }
        self.begin_service_action(action, cx);
    }

    fn begin_service_action(&mut self, action: crate::service_control::Action, cx: &mut Context<Self>) {
        let Some(expected) = self.service_snapshot.clone() else {
            return;
        };
        self.service_pending = None;
        self.service_busy = true;
        self.service_hint = "正在执行".into();
        cx.notify();
        let saved_preferences = self.session.read(cx).settings.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    crate::service_control::execute(action, expected, saved_preferences)
                })
                .await;
            this.update(cx, |this, cx| {
                this.service_busy = false;
                this.hint = match &result {
                    Ok(message) => message.clone().into(),
                    Err(error) => format!("操作失败：{error}").into(),
                };
                if matches!(result, Ok(_)) && action == crate::service_control::Action::Start {
                    cx.emit(SettingsEvent::ServiceReady);
                } else {
                    cx.emit(SettingsEvent::ServiceChanged);
                }
                this.refresh_service(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_service_tab(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::service_control::Action;
        let running = self
            .service_snapshot
            .as_ref()
            .is_some_and(|s| s.state.eq_ignore_ascii_case("Running"));
        let boot = self
            .service_snapshot
            .as_ref()
            .is_some_and(|s| s.start_mode.eq_ignore_ascii_case("Auto"));
        let locked = self.service_locked(cx);
        let state = self
            .service_snapshot
            .as_ref()
            .map(|s| service_state_label(&s.state))
            .unwrap_or("未检测到服务");
        v_flex().gap_3().w_full()
            .child(settings_card(tokens)
            .child(section_title("索引服务", tokens))
            .child(
                h_flex()
                    .id("service-status")
                    .h(px(52.))
                    .px_3()
                    .items_center()
                    .gap_3()
                    .rounded_md()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.surface)
                    .child(
                        div()
                            .w(px(8.))
                            .h(px(8.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(if running { tokens.success } else { tokens.text_tertiary }),
                    )
                    .child(
                        div()
                            .w(px(112.))
                            .flex_shrink_0()
                            .text_sm()
                            .child(state),
                    )
                    .child(div().flex_1())
                    .child({
                        let entity = cx.entity();
                        Button::new("service-start-stop")
                            .primary()
                            .w(px(112.))
                            .label(if running { "停止服务" } else { "启动服务" })
                            .disabled(locked)
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |this, cx| {
                                    let running = this
                                        .service_snapshot
                                        .as_ref()
                                        .is_some_and(|s| s.state.eq_ignore_ascii_case("Running"));
                                    this.queue_service(
                                        if running { Action::Stop } else { Action::Start },
                                        cx,
                                    );
                                });
                            })
                    }),
            )
            .child(self.service_switch_row(
                "service-boot",
                "服务开机自启",
                "开机后自动启动索引服务",
                boot,
                locked,
                tokens,
                cx,
                |this, on, cx| {
                    this.queue_service(if *on { Action::Auto } else { Action::Manual }, cx);
                },
            ))
            .child(self.service_switch_row(
                "service-login",
                "登录时自动启动 FindX",
                "登录后打开 FindX",
                self.autostart_enabled,
                locked || !self.autostart_supported,
                tokens,
                cx,
                |this, on, cx| {
                    this.queue_service(
                        if *on {
                            Action::GuiAutoOn
                        } else {
                            Action::GuiAutoOff
                        },
                        cx,
                    );
                },
            ))
            .child(settings_async_line("service-hint".into(), self.service_hint.clone())))
            .child(settings_note(
                "状态每 2 秒自动刷新；开关切换后立即应用，失败会回滚。原始命令行、身份校验详情和维护操作在下方「高级」。",
                tokens,
            ))
    }

    fn render_maintenance(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::service_control::Action;
        let locked = self.service_locked(cx);
        let name = self
            .service_snapshot
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "不可用".into());
        let path = self
            .service_snapshot
            .as_ref()
            .map(|s| s.path_name.clone())
            .unwrap_or_else(|| "不可用".into());
        let options = self
            .service_snapshot
            .as_ref()
            .and_then(|s| crate::service_control::official_runtime_options(s).ok())
            .map(|(interval, backfill, everything)| {
                format!(
                    "落盘 {interval} 秒，元数据回填 {}，Everything {}",
                    if backfill { "开启" } else { "关闭" },
                    if everything { "开启" } else { "关闭" }
                )
            })
            .unwrap_or_else(|| "不可用".into());
        settings_card(tokens)
            .child(
                h_flex().h(px(36.)).items_center().justify_between().child(section_title(
                    "高级维护",
                    tokens,
                )).child({
                    let entity = cx.entity();
                    Button::new("service-advanced")
                        .ghost()
                        .w(px(112.))
                        .flex_shrink_0()
                        .selected(self.service_advanced)
                        .label(if self.service_advanced { "收起" } else { "展开" })
                        .on_click(move |_, _, cx| {
                            entity.update(cx, |this, cx| {
                                this.service_advanced = !this.service_advanced;
                                cx.notify();
                            });
                        })
                }),
            )
            .child(settings_note(
                "压缩或重建会先完整备份。失败时保留原索引和备份。",
                tokens,
            ))
            .child(
                div()
                    .id("service-advanced-body")
                    .w_full()
                    .h(if self.service_advanced { px(264.) } else { px(0.) })
                    .flex_shrink_0()
                    .overflow_hidden()
                    .child(
                        v_flex()
                            .gap_3()
                            .child(self.maintenance_button(Action::Compact, locked, cx))
                            .child(self.maintenance_button(Action::Rebuild, locked, cx))
                            .child(settings_async_line(
                                "service-name".into(),
                                format!("服务名称  {name}"),
                            ))
                            .child(settings_async_line("service-path".into(), path))
                            .child(settings_async_line("service-options".into(), options)),
                    ),
            )
    }

    fn service_switch_row(
        &self,
        id: &'static str,
        title: &'static str,
        detail: &'static str,
        checked: bool,
        disabled: bool,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
        on_toggle: impl Fn(&mut Self, &bool, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        h_flex()
            .id(id)
            .h(px(48.))
            .px_3()
            .items_center()
            .gap_3()
            .rounded_md()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.surface)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().child(title))
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child(detail),
                    ),
            )
            .child(
                div().w(px(48.)).flex_shrink_0().child(
                    Switch::new(SharedString::from(format!("{id}-switch")))
                        .checked(checked)
                        .disabled(disabled)
                        .on_click(cx.listener(move |this, on, _, cx| on_toggle(this, on, cx))),
                ),
            )
    }

    fn maintenance_button(
        &self,
        action: crate::service_control::Action,
        locked: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let entity = cx.entity();
        Button::new(SharedString::from(action.key()))
            .w(px(220.))
            .label(action.label())
            .disabled(locked)
            .on_click(move |_, _, cx| {
                entity.update(cx, |this, cx| this.queue_service(action, cx));
            })
    }

    fn render_service_confirm(
        &self,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let action = self.service_pending.unwrap();
        let target = self
            .service_snapshot
            .as_ref()
            .map(|s| {
                format!(
                    "目标：{} · PID {} · {}\n{}",
                    s.name, s.process_id, s.state, s.path_name
                )
            })
            .unwrap_or_default();
        div().absolute().inset_0().occlude().bg(rgba(0x00000088)).flex().items_center().justify_center().child(v_flex().w(px(520.)).max_w_full().m_4().p_4().gap_3().rounded_lg().bg(tokens.surface_raised)
            .child(div().child(format!("确认{}？",action.label())))
            .child(div().text_sm().child(target))
            .when(action==crate::service_control::Action::ApplyPreferences,|v|{let saved=&self.session.read(cx).settings;let official=self.service_snapshot.as_ref().and_then(|s|crate::service_control::official_runtime_options(s).ok()).map(|(i,b,e)|format!("正式服务当前：落盘 {i} 秒，回填 {}，Everything {}",if b{"开启"}else{"关闭"},if e{"开启"}else{"关闭"})).unwrap_or_else(||"无法解析正式服务当前选项".into());v.child(div().text_sm().child(official)).child(div().text_sm().child(format!("将写入已保存选项：落盘 {} 秒，元数据回填 {}，Everything {}。请先在设置中保存再应用。不迁移开发索引/管道/路径。Unix 应用时恢复原运行状态；Windows 下次启动生效。",saved.save_interval_secs,if saved.enable_metadata_backfill{"开启"}else{"关闭"},if saved.enable_everything_ipc{"开启"}else{"关闭"})))})
            .child(div().text_sm().child("此操作真正影响正式 FindX。停止/维护期间搜索将不可用。备份可能占用大量磁盘空间；过程失败会明确报告。没有自动删除备份。"))
            .child(h_flex().gap_2().child({let e=cx.entity();Button::new("confirm-service").label("确认执行").on_click(move|_,_,cx|e.update(cx,|this,cx|{let Some(expected)=this.service_snapshot.clone()else{return;};this.service_pending=None;this.service_busy=true;this.service_hint="正在执行正式服务操作，请勿关闭窗口…".into();cx.notify();let saved_preferences=this.session.read(cx).settings.clone();cx.spawn(async move|this,cx|{let result=cx.background_spawn(async move{crate::service_control::execute(action,expected,saved_preferences)}).await;this.update(cx,|this,cx|{this.service_busy=false;this.hint=match result{Ok(m)=>m.into(),Err(e)=>format!("操作失败：{e}").into()};this.refresh_service(cx);cx.notify();}).ok();}).detach();}))})
            .child({let e=cx.entity();Button::new("cancel-service").label("取消操作").on_click(move|_,_,cx|e.update(cx,|this,cx|{this.service_pending=None;cx.notify();}))})))
    }

    fn persist_auto_check(&mut self, checked: bool, cx: &mut Context<Self>) {
        self.update.auto_check = checked;
        self.settings.auto_check_update = checked;
        self.session.update(cx, |session, cx| {
            session.settings.auto_check_update = checked;
            crate::session::persist_settings(session.settings.clone(), cx);
        });
        if checked {
            let official = self.session.read(cx).official_product;
            let last = self.session.read(cx).prefs.last_official_update_check_unix;
            if should_auto_check(official, true, last) {
                self.start_check(cx);
            }
        }
        cx.notify();
    }

    fn start_update_action(&mut self, cx: &mut Context<Self>) {
        let official = self.session.read(cx).official_product;
        if !official {
            return;
        }
        let state = self.session.read(cx).update_state.clone();
        let phase = derive_update_phase(
            state.busy,
            state.progress.as_ref(),
            state.info.as_ref(),
            state.downloaded_path.as_deref(),
        );
        match phase {
            UpdatePhase::Available => self.start_download_install(cx),
            UpdatePhase::Downloaded => self.start_install(cx),
            UpdatePhase::Checking | UpdatePhase::Downloading | UpdatePhase::Installing => {}
            UpdatePhase::Idle | UpdatePhase::Current | UpdatePhase::Error => self.start_check(cx),
        }
    }

    fn start_check(&mut self, cx: &mut Context<Self>) {
        if !self.session.read(cx).official_product {
            return;
        }
        if self.session.read(cx).update_state.busy {
            return;
        }
        self.session.update(cx, |session, cx| {
            session.update_state.busy = true;
            session.update_state.progress = None;
            session.update_state.downloaded_path = None;
            cx.notify();
        });
        let current = env!("CARGO_PKG_VERSION").to_string();
        cx.spawn(async move |this, cx| {
            let info = cx
                .background_spawn(
                    async move { crate::update_logic::check_latest_release(&current) },
                )
                .await;
            let _ = this.update(cx, |this, cx| {
                this.session.update(cx, |session, cx| {
                    session.update_state.busy = false;
                    session.update_state.info = Some(info);
                    session.prefs.last_official_update_check_unix = crate::update_logic::now_unix();
                    crate::session::persist_prefs(session.prefs.clone(), cx);
                    cx.notify();
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn start_download_install(&mut self, cx: &mut Context<Self>) {
        if !self.session.read(cx).official_product {
            return;
        }
        if self.session.read(cx).update_state.busy {
            return;
        }
        if self.session.read(cx).update_state.downloaded_path.is_some() {
            self.start_install(cx);
            return;
        }
        let Some(url) = self
            .session
            .read(cx)
            .update_state
            .info
            .as_ref()
            .and_then(|i| i.download_url.clone())
        else {
            self.session.update(cx, |session, cx| {
                if let Some(info) = session.update_state.info.as_mut() {
                    info.ok = false;
                    info.error = Some("没有可用的官方安装包下载地址。".into());
                }
                cx.notify();
            });
            return;
        };
        let expected = self
            .session
            .read(cx)
            .update_state
            .info
            .as_ref()
            .and_then(|i| i.asset_size);
        let checksum_url = self
            .session
            .read(cx)
            .update_state
            .info
            .as_ref()
            .and_then(|i| i.checksum_url.clone());
        self.session.update(cx, |session, cx| {
            session.update_state.busy = true;
            session.update_state.progress = Some(crate::update_logic::UpdateProgress {
                downloaded: 0,
                total: expected.unwrap_or(0),
                percent: 0.0,
            });
            cx.notify();
        });
        let (tx, rx) = std::sync::mpsc::channel();
        cx.spawn(async move |this, cx| {
            let worker = std::thread::spawn(move || {
                crate::update_logic::download_official_setup(
                    &url,
                    expected,
                    checksum_url.as_deref(),
                    |progress| {
                        let _ = tx.send(progress);
                    },
                )
            });
            loop {
                while let Ok(progress) = rx.try_recv() {
                    let _ = this.update(cx, |this, cx| {
                        this.session.update(cx, |session, cx| {
                            session.update_state.progress = Some(progress);
                            cx.notify();
                        });
                    });
                }
                if worker.is_finished() {
                    break;
                }
                cx.background_spawn(async {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                })
                .await;
            }
            let result = worker
                .join()
                .unwrap_or_else(|_| Err("下载线程异常退出。".into()));
            let _ = this.update(cx, |this, cx| {
                this.session.update(cx, |session, cx| {
                    session.update_state.busy = false;
                    match &result {
                        Ok(path) => {
                            session.update_state.downloaded_path =
                                Some(path.to_string_lossy().into_owned());
                            session.update_state.progress =
                                session.update_state.progress.take().map(|mut p| {
                                    p.percent = 100.0;
                                    p
                                });
                        }
                        Err(e) => {
                            if let Some(info) = session.update_state.info.as_mut() {
                                info.ok = false;
                                info.error = Some(e.clone());
                            }
                            session.update_state.progress = None;
                        }
                    }
                    cx.notify();
                });
                if result.is_ok() {
                    this.start_install(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_install(&mut self, cx: &mut Context<Self>) {
        if !self.session.read(cx).official_product || self.session.read(cx).update_state.busy {
            return;
        }
        let Some(path) = self.session.read(cx).update_state.downloaded_path.clone() else {
            return;
        };
        // 这里要的是**目标版本**（下载到的那个安装包），不是当前版本。
        // 传当前版本会让 run_setup_and_wait 认为"已装的就是它"，直接拒绝安装。
        let target_version =
            crate::update_logic::install_target_version(&self.session.read(cx).update_state);
        self.session.update(cx, |s, _| {
            s.update_state.busy = true;
            s.update_state.progress = None;
        });
        self.hint = "正在安装更新（会弹出系统权限确认）…".into();
        cx.notify();

        #[cfg(windows)]
        {
            use crate::update_logic::{InstallStage, SetupOutcome, run_setup_and_wait};
            enum Ev {
                Stage(InstallStage),
                Done(SetupOutcome),
            }
            let (tx, rx) = std::sync::mpsc::channel::<Ev>();
            let stage_tx = tx.clone();
            std::thread::spawn(move || {
                let outcome = run_setup_and_wait(
                    std::path::Path::new(&path),
                    &target_version,
                    move |stage| {
                        let _ = stage_tx.send(Ev::Stage(stage));
                    },
                    crate::update_logic::SETUP_WAIT_TIMEOUT,
                );
                let _ = tx.send(Ev::Done(outcome));
            });
            cx.spawn(async move |this, cx| loop {
                let mut stage = None;
                let mut done = None;
                loop {
                    match rx.try_recv() {
                        Ok(Ev::Stage(s)) => stage = Some(s),
                        Ok(Ev::Done(o)) => {
                            done = Some(o);
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                    }
                }
                if let Some(stage) = stage {
                    let _ = this.update(cx, |this, cx| {
                        this.session.update(cx, |s, _| {
                            s.update_state.install_stage = Some(stage);
                        });
                        cx.notify();
                    });
                }
                if let Some(outcome) = done {
                    let _ = this.update(cx, |this, cx| {
                        this.session.update(cx, |s, _| {
                            s.update_state.busy = false;
                            s.update_state.install_stage = None;
                        });
                        this.hint = match outcome {
                            SetupOutcome::Committed => {
                                "安装完成。重新打开 FindX 即可使用新版本。".into()
                            }
                            SetupOutcome::RolledBack => {
                                "安装已回滚（安装程序返回 80），当前版本未变。".into()
                            }
                            SetupOutcome::Timeout => {
                                "安装等待超时（15 分钟），请到下载页手动安装。".into()
                            }
                            SetupOutcome::Failed(e) => format!("安装失败：{e}"),
                        }
                        .into();
                        cx.notify();
                    });
                    break;
                }
                cx.background_spawn(async {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                })
                .await;
            })
            .detach();
        }

        #[cfg(not(windows))]
        {
            let path = path.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move { start_silent_setup(std::path::Path::new(&path)) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.session.update(cx, |s, _| {
                        s.update_state.busy = false;
                    });
                    match result {
                        Ok(()) => {
                            let launch = if cfg!(target_os = "macos") {
                                std::process::Command::new("/usr/bin/open")
                                    .args(["-n", "/Applications/FindX.app"])
                                    .spawn()
                            } else {
                                std::process::Command::new("/opt/FindX/FindX").spawn()
                            };
                            match launch {
                                Ok(_) => cx.quit(),
                                Err(e) => {
                                    this.hint = format!(
                                        "更新已安装，但重新启动失败：{e}；请手动重新打开 FindX。"
                                    )
                                    .into();
                                }
                            }
                        }
                        Err(e) => {
                            this.hint = format!("安装未完成：{e}").into();
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }


    fn render_about(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let auto = self.update.auto_check;
        settings_page().child({
            let official = self.session.read(cx).official_product;
            let runtime = self.session.read(cx).update_state.clone();
            render_update_card(
                official,
                env!("CARGO_PKG_VERSION"),
                runtime,
                auto,
                tokens,
                {
                    let entity = entity.clone();
                    Rc::new(move |_, cx: &mut App, checked| {
                        entity.update(cx, |this, cx| {
                            this.persist_auto_check(checked, cx);
                        });
                    })
                },
                {
                    let entity = entity.clone();
                    Rc::new(move |_, cx: &mut App| {
                        entity.update(cx, |this, cx| {
                            this.start_update_action(cx);
                        });
                    })
                },
            )
        })
    }

    fn render_storage_fields(&self, tokens: FindxTokens) -> impl IntoElement {
        settings_card(tokens)
            .child(section_title("连接与存储", tokens))
            .child(settings_note("已安装版本由系统服务管理这些值。", tokens))
            .child(settings_field("索引文件", Input::new(&self.index_path)))
            .child(settings_field("管道名称", Input::new(&self.pipe_name)))
            .child(settings_field("服务程序", Input::new(&self.service_exe)))
    }

    fn render_diagnostics(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.session.read(cx);
        let rows = vec![
            format!(
                "客户端版本：{} {}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::ARCH
            ),
            format!("连接：{}", if s.connected { "已连接" } else { "未连接" }),
            format!("连接地址：{}", s.endpoint),
            format!(
                "运行方式：{}",
                if s.mock {
                    "模拟数据"
                } else if s.official_product {
                    "已安装的索引服务"
                } else if s.live {
                    "连接到已有服务"
                } else {
                    "独立配置"
                }
            ),
            format!("最近状态：{}", s.status_checked),
            "服务版本：接口未提供".into(),
            crate::status_logic::diagnostic_index_line(&s.index_status.summary),
            format!("错误：{}", s.last_error.as_deref().unwrap_or("无")),
            format!("设置文件：{}", prefs::settings_path().display()),
            format!("管道名称：{}", self.settings.pipe_name),
            "窗口较窄时，预览和侧栏会自动收起，也可以手动展开。".into(),
            "这里只读取状态，不会改动索引。".into(),
        ];
        v_flex()
            .w_full()
            .gap_3()
            .child(section_title("只读运行诊断", tokens))
            .children(rows.into_iter().enumerate().map(|(i,r)| settings_async_line(format!("runtime-diagnostic-{i}").into(), r)))
            .child({
                let session = self.session.clone();
                Checkbox::new("main-diagnostics")
                    .checked(s.prefs.diag_enabled)
                    .label("显示主窗诊断浮层（立即生效，Ctrl+Shift+D）")
                    .on_change(move |on, _, cx| {
                        session.update(cx, |s, cx| {
                            s.set_diag(*on, cx);
                            cx.notify();
                        })
                    })
            })
            .child(
                        h_flex()
                            .h(px(36.))
                            .items_center()
                            .gap_2()
                            .child(settings_note(
                                "复制的内容与上方一致，只是隐去用户名与邮箱；数字和路径保持原样。",
                                tokens,
                            ))
                            .child(
                                Button::new("copy-diagnostics")
                                    .ghost()
                                    .w(px(120.))
                                    .flex_shrink_0()
                                    .label("复制诊断")
                                    .accessibility_label("复制已脱敏的诊断信息")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.copy_diagnostics(cx);
                                    })),
                            )
            )
            .child(section_title("原始 Status 响应（每 2 秒更新）", tokens))
            .child(
                div()
                    .id("raw-status-viewport").h(px(192.)).flex_shrink_0().overflow_y_scrollbar()
                    .text_xs()
                    .p_3()
                    .bg(tokens.surface)
                    .child(s.status_raw.clone()),
            )
            .child(self.render_storage_fields(tokens))
    }

    /// Support report: same facts as the rows above, with usernames and e-mail
    /// addresses removed. The clipboard is the delivery channel so nothing is
    /// written to disk without the user asking for a file.
    fn copy_diagnostics(&mut self, cx: &mut Context<Self>) {
        let s = self.session.read(cx);
        let mode = if s.mock {
            "模拟数据"
        } else if s.official_product {
            "已安装的索引服务"
        } else if s.live {
            "连接到已有服务"
        } else {
            "独立配置"
        };
        let mut header = crate::diagnostics_bundle::environment(env!("CARGO_PKG_VERSION"));
        header.push(format!("运行方式: {mode}"));
        header.push(format!("连接: {}", if s.connected { "已连接" } else { "未连接" }));
        header.push(format!("连接地址: {}", s.endpoint));
        header.push(format!("管道名称: {}", self.settings.pipe_name));
        header.push(format!(
            "设置文件: {}",
            prefs::settings_path().display()
        ));
        let mut index_lines = vec![
            crate::status_logic::diagnostic_index_line(&s.index_status.summary),
            format!("最近状态: {}", s.status_checked),
            format!("错误: {}", s.last_error.as_deref().unwrap_or("无")),
        ];
        if let Some(detail) = s.index_status.detail.clone() {
            index_lines.push(detail);
        }
        if let Some(wal) = s.engine_footer.wal_label() {
            index_lines.push(format!("WAL: {wal}"));
        }
        let raw = s
            .status_raw
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let now_unix_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let generated_at = crate::search_logic::format_time(now_unix_secs);
        let doc = crate::diagnostics_bundle::render(
            &generated_at,
            &header,
            &[
                crate::diagnostics_bundle::Section { title: "索引状态".into(), lines: index_lines },
                crate::diagnostics_bundle::Section { title: "原始状态".into(), lines: raw },
            ],
        );
        let home = crate::diagnostics_bundle::home_dir();
        let doc = crate::diagnostics_bundle::redact(&doc, home.as_deref());
        cx.write_to_clipboard(ClipboardItem::new_string(doc));
        self.hint = "已复制诊断信息（已隐去用户名与邮箱）".into();
        cx.notify();
    }

    fn render_footer(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .w_full()
            .h(px(56.))
            .flex_shrink_0()
            .px_4()
            .gap_2()
            .items_center()
            .bg(tokens.surface)
            .border_t_1()
            .border_color(tokens.border)
            .child({
                let hint = self.hint.clone();
                div()
                    .id("settings-footer-hint")
                    .flex_1()
                    .min_w_0()
                    .h(px(20.))
                    .text_sm()
                    .text_color(tokens.text_secondary)
                    .text_ellipsis()
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(hint.clone()).build(window, cx)
                    })
                    .child(self.hint.clone())
            })
            .child(
                Button::new("settings-defaults")
                    .ghost()
                    .w(px(96.))
                    .flex_shrink_0()
                    .label("恢复默认")
                    .disabled(self.service_busy)
                    .on_click(cx.listener(|this, _, window, cx| this.restore_defaults(window, cx))),
            )
    }

    fn render_syntax_help(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        {
            let entity = cx.entity();
            let entity2 = entity.clone();
            div()
                .id("syntax-overlay")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x00000066))
                .on_click(move |_, _, cx| {
                    entity.update(cx, |this, cx| {
                        this.show_syntax = false;
                        cx.notify();
                    });
                })
                .child(
                    v_flex()
                        .id("syntax-dialog")
                        .w(px(520.))
                        .max_h(px(560.))
                        .p_4()
                        .gap_2()
                        .rounded_lg()
                        .bg(tokens.surface_raised)
                        .border_1()
                        .border_color(tokens.border)
                        .on_click(|_, _, _| {})
                        .child(
                            h_flex()
                                .justify_between()
                                .child(div().child("搜索语法帮助"))
                                .child(Button::new("close-syntax").ghost().label("关闭").on_click(
                                    move |_, _, cx| {
                                        entity2.update(cx, |this, cx| {
                                            this.show_syntax = false;
                                            cx.notify();
                                        });
                                    },
                                )),
                        )
                        .child(
                            div()
                                .id("syntax-body")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scrollbar()
                                .text_sm()
                                .text_color(tokens.text_secondary)
                                .child(
                                    "基础：beijing / bj 拼音，直接英文名。\n\
修饰：;py 强制拼音，;en 或 ;np 关拼音。\n\
类型：ext:pdf、file:report、folder:docs、startwith:2024、endwith:backup、path:、parent:。\n\
组合：report | document 为或，!temp 排除。\n\
路径：Windows 用 C:\\Users\\...，Unix 用 /home/user 或 ~/Documents，不要写盘符。",
                                ),
                        ),
                )
        }
    }
// ---- AI 接入（MCP） ---------------------------------------------------

    /// 从命令面板 / 托盘 / 深链接切换设置页签（设置页已打开时走这里）。
    ///
    /// 与点击左栏分类等价：进入「索引」「AI 接入」时顺带刷新对应数据。
    pub(crate) fn show_tab(&mut self, canonical: &str, cx: &mut Context<Self>) {
        self.tab = SettingsTab::from_canonical(canonical);
        if self.tab == SettingsTab::Index {
            self.request_policy_get(cx);
        }
        if self.tab == SettingsTab::Mcp {
            self.refresh_mcp(cx);
        }
        cx.notify();
    }

    fn refresh_mcp(&mut self, cx: &mut Context<Self>) {
        let pipe = self.session.read(cx).settings.pipe_name.clone();
        self.mcp_loading = true;
        cx.spawn(async move |this, cx| {
            let snapshot = cx
                .background_spawn(async move {
                    let exe = std::env::current_exe().ok();
                    crate::mcp_panel::collect_snapshot(exe.as_deref(), &pipe)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.mcp_snapshot = Some(snapshot);
                this.mcp_loading = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn install_mcp_client(&mut self, id: &'static str, cx: &mut Context<Self>) {
        if self.mcp_busy {
            return;
        }
        let Some(snapshot) = self.mcp_snapshot.as_ref() else {
            return;
        };
        let Some(state) = snapshot.client(id).cloned() else {
            return;
        };
        let target = state.target;
        let server = snapshot.command.clone();
        let name = target.name;
        self.mcp_busy = true;
        self.mcp_hint = format!("正在写入 {name} 配置…");
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    findx2_mcp::integrations::install_client(&target, &server)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.mcp_busy = false;
                let message = match result {
                    Ok(outcome) if outcome.changed => match outcome.backup {
                        Some(backup) => {
                            format!("已接入 {name}，原配置备份在 {}", backup.display())
                        }
                        None => format!("已接入 {name}，重启或新开会话后生效"),
                    },
                    Ok(_) => format!("{name} 已是最新配置"),
                    Err(err) => format!("接入 {name} 失败：{err}"),
                };
                this.mcp_hint = message.clone();
                this.hint = message.into();
                this.refresh_mcp(cx);
            });
        })
        .detach();
    }

    fn remove_mcp_client(&mut self, id: &'static str, cx: &mut Context<Self>) {
        if self.mcp_busy {
            return;
        }
        let Some(state) = self.mcp_snapshot.as_ref().and_then(|s| s.client(id).cloned()) else {
            return;
        };
        let target = state.target;
        let name = target.name;
        self.mcp_busy = true;
        self.mcp_hint = format!("正在从 {name} 移除 findx…");
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { findx2_mcp::integrations::uninstall_client(&target) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.mcp_busy = false;
                let message = match result {
                    Ok(outcome) if outcome.changed => match outcome.backup {
                        Some(backup) => {
                            format!("已从 {name} 移除 findx，原配置备份在 {}", backup.display())
                        }
                        None => format!("已从 {name} 移除 findx"),
                    },
                    Ok(_) => format!("{name} 未接入 findx，无需移除"),
                    Err(err) => format!("移除 {name} 的配置失败：{err}"),
                };
                this.mcp_hint = message.clone();
                this.hint = message.into();
                this.refresh_mcp(cx);
            });
        })
        .detach();
    }

    fn copy_mcp_clipboard(&mut self, text: String, hint: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.mcp_hint = hint.to_string();
        self.hint = hint.to_string().into();
        cx.notify();
    }

    fn render_mcp_tab(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> AnyElement {
        let Some(snapshot) = self.mcp_snapshot.as_ref() else {
            return settings_page()
                .child(
                    settings_card(tokens)
                        .child(section_title("MCP 服务", tokens))
                        .child(settings_note("正在读取 MCP 接入状态…", tokens)),
                )
                .into_any_element();
        };
        let (read, plan, apply) = snapshot.tools.count_by_tier();
        let tool_count = snapshot.tools.total();
        let ready = snapshot.exe.is_some();
        let dot_color = if ready { tokens.success } else { tokens.warning };
        let status_title = if ready {
            "已就绪 · 等待 AI 客户端连接"
        } else {
            "未找到 FindX CLI（findx2.exe）"
        };
        let status_line = if ready {
            format!("{tool_count} 个工具 · 只读 {read} / 计划 {plan} / 写操作 {apply}（需审批）")
        } else {
            "将写入命令名 findx2，需要它在 PATH 中；安装版 FindX 会随附 findx2.exe".to_string()
        };
        let exe_line = match (&snapshot.exe, snapshot.exe_source) {
            (Some(exe), source) => format!("{}（{}）", exe.display(), source.label()),
            (None, _) => "未找到 findx2.exe · 回退为命令名 findx2".to_string(),
        };
        let recent_line = match snapshot.recent.first() {
            Some(entry) => {
                let outcome = if crate::mcp_panel::audit_ok(entry) {
                    "成功"
                } else {
                    "失败"
                };
                format!(
                    "最近一次 {} · {} · {} · {} · {}",
                    crate::mcp_panel::format_audit_time(entry.at_ms),
                    entry.tool,
                    outcome,
                    crate::mcp_panel::audit_client(entry),
                    crate::mcp_panel::format_elapsed(entry.elapsed_ms),
                )
            }
            None => "暂无调用 · 接入 AI 客户端并调用后显示在这里".to_string(),
        };
        let approval_line = if snapshot.pending_approvals > 0 {
            format!("{} 项写操作等待审批", snapshot.pending_approvals)
        } else {
            "队列为空 · 写操作执行前会停下来等你确认".to_string()
        };
        let copy_json = findx2_mcp::integrations::generic_mcp_json(&snapshot.command);
        let copy_command = snapshot.command.command_line();
        let copy_command_for_btn = copy_command.clone();
        let configured = snapshot.configured_count();
        let clients_total = snapshot.clients.len();

        // 卡片 1：服务状态与连接信息
        let status_card = settings_card(tokens)
            .child(
                h_flex()
                    .h(px(28.))
                    .items_center()
                    .justify_between()
                    .child(section_title("MCP 服务", tokens))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("mcp-copy-command")
                                    .ghost()
                                    .h(px(28.))
                                    .px_2()
                                    .child("复制启动命令")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_mcp_clipboard(
                                            copy_command_for_btn.clone(),
                                            "已复制 MCP 启动命令",
                                            cx,
                                        )
                                    })),
                            )
                            .child(
                                Button::new("mcp-refresh")
                                    .ghost()
                                    .h(px(28.))
                                    .px_2()
                                    .child(if self.mcp_loading { "刷新中…" } else { "刷新" })
                                    .disabled(self.mcp_loading)
                                    .on_click(cx.listener(|this, _, _, cx| this.refresh_mcp(cx))),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .id("mcp-status")
                    .min_h(px(52.))
                    .px_3()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .rounded_md()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.surface)
                    .child(
                        div()
                            .w(px(8.))
                            .h(px(8.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(dot_color),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_sm().child(status_title))
                            .child(
                                div()
                                    .id("mcp-status-line")
                                    .text_xs()
                                    .text_color(tokens.text_secondary)
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .tooltip({
                                        let tip = status_line.clone();
                                        move |window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                                .build(window, cx)
                                        }
                                    })
                                    .child(status_line.clone()),
                            ),
                    ),
            )
            .child(settings_kv("启动命令", &copy_command, tokens))
            .child(settings_kv("传输方式", "本机 stdio（JSON-RPC 2.0）· 不监听端口", tokens))
            .child(settings_kv(
                "服务管道",
                &format!("{} · 写入客户端配置时使用这个管道", snapshot.pipe),
                tokens,
            ))
            .child(settings_kv("可执行文件", &exe_line, tokens))
            .child(settings_kv("最近调用", &recent_line, tokens))
            .child(
                h_flex()
                    .w_full()
                    .h(px(36.))
                    .flex_shrink_0()
                    .items_center()
                    .gap_4()
                    .child(div().w(px(132.)).flex_shrink_0().text_sm().child("写操作审批"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(if snapshot.pending_approvals > 0 {
                                tokens.warning
                            } else {
                                tokens.text_secondary
                            })
                            .text_ellipsis()
                            .child(approval_line),
                    )
                    .child(
                        Button::new("mcp-open-approvals")
                            .ghost()
                            .h(px(28.))
                            .px_2()
                            .flex_shrink_0()
                            .child("打开审批窗口")
                            .on_click(cx.listener(|_, _, _, cx| {
                                crate::ui::open_approval_window(cx);
                            })),
                    ),
            )
            .when(!self.mcp_hint.is_empty(), |card| {
                card.child(settings_async_line("mcp-hint".into(), self.mcp_hint.clone()))
            })
            .child(mcp_wrapped_note(
                "MCP 由 AI 客户端按需拉起，无需在这里启动/停止；所有调用写入审计日志，写操作一律先进入 FindX 审批。",
                tokens,
            ));

        // 卡片 2：一键接入 AI 工具
        let mut clients_card = settings_card(tokens)
            .child(
                h_flex()
                    .h(px(24.))
                    .items_center()
                    .justify_between()
                    .child(section_title("一键接入 AI 工具", tokens))
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child(if clients_total == 0 {
                                "未读取到用户目录".to_string()
                            } else {
                                format!("已接入 {configured} / {clients_total}")
                            }),
                    ),
            )
            .child(mcp_wrapped_note(
                "只写入 findx 这一项，不动其它 MCP 服务；修改前自动把原配置备份为 *.findx-bak。写入前请先关闭对应工具，避免它退出时覆盖配置。",
                tokens,
            ));
        for state in &snapshot.clients {
            clients_card = clients_card.child(self.render_mcp_client_row(snapshot, state, tokens, cx));
        }

        // 卡片 3：开放的工具
        let mut tools_card = settings_card(tokens)
            .child(
                h_flex()
                    .h(px(24.))
                    .items_center()
                    .justify_between()
                    .child(section_title(&format!("开放的工具（{tool_count}）"), tokens))
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child(format!("只读 {read} · 计划 {plan} · 写操作 {apply}（需审批）")),
                    ),
            )
            .child(mcp_wrapped_note(
                "只读与计划类由 AI 直接调用；写操作一律进入 FindX 审批队列，确认后才会执行。",
                tokens,
            ))
            .child(
                v_flex()
                    .id("mcp-tools-viewport")
                    .w_full()
                    .gap_1()
                    .children(
                        snapshot
                            .tools
                            .tools
                            .iter()
                            .map(|tool| self.render_mcp_tool_row(tool, tokens)),
                    ),
            );
        for error in &snapshot.tools.plugin_errors {
            tools_card = tools_card.child(settings_note(
                &format!("插件加载失败：{error}"),
                tokens,
            ));
        }
        if let Some(dir) = &snapshot.plugins_dir {
            tools_card = tools_card.child(settings_note(
                &format!(
                    "只读脚本插件目录：{}（已加载 {} 个插件工具）",
                    dir.display(),
                    snapshot.tools.plugin_count()
                ),
                tokens,
            ));
        }

        // 卡片 4：最近调用
        let audit_path_text = snapshot
            .audit_path
            .as_ref()
            .map(|path| format!("审计日志：{}", path.display()))
            .unwrap_or_else(|| "审计路径不可用".to_string());
        let mut audit_card = settings_card(tokens).child(
            h_flex()
                .h(px(24.))
                .items_center()
                .justify_between()
                .child(section_title("最近调用", tokens))
                .child({
                    let tip = audit_path_text.clone();
                    div()
                        .id("mcp-audit-path")
                        .max_w(px(520.))
                        .text_xs()
                        .text_color(tokens.text_secondary)
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                        })
                        .child(audit_path_text)
                }),
        );
        if snapshot.recent.is_empty() {
            audit_card = audit_card.child(mcp_wrapped_note(
                "暂无调用记录。接入 AI 客户端并让它调用 FindX 工具后，这里会列出最近 8 次调用。",
                tokens,
            ));
        } else {
            audit_card = audit_card.child(
                v_flex()
                    .id("mcp-audit-viewport")
                    .w_full()
                    .gap_1()
                    .children(
                        snapshot
                            .recent
                            .iter()
                            .enumerate()
                            .map(|(ix, entry)| self.render_mcp_audit_row(ix, entry, tokens)),
                    ),
            );
        }

        settings_page()
            .child(status_card)
            .child(clients_card)
            .child(tools_card)
            .child(audit_card)
            .into_any_element()
    }

    fn render_mcp_client_row(
        &self,
        snapshot: &crate::mcp_panel::McpPanelSnapshot,
        state: &findx2_mcp::integrations::ClientState,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = state.target.id;
        let name = state.target.name;
        let (status_label, status_color) = match &state.status {
            ClientStatus::Configured if state.command_matches => ("已接入", tokens.success),
            ClientStatus::Configured => ("已接入 · 命令待更新", tokens.warning),
            ClientStatus::Missing if state.installed => ("未接入", tokens.text_secondary),
            ClientStatus::Missing => ("未检测到该工具", tokens.text_tertiary),
            ClientStatus::Invalid(_) => ("配置异常", tokens.warning),
        };
        let status_tip = match &state.status {
            ClientStatus::Invalid(err) => format!("配置文件无法解析：{err}"),
            _ => format!("{}（{}）", state.target.note, state.target.config_path.display()),
        };
        let path_text = state.target.config_path.display().to_string();
        let path_tip = path_text.clone();

        let mut actions = h_flex().flex_shrink_0().gap_2().items_center();
        if state.is_configured() {
            if !state.command_matches {
                actions = actions.child(
                    Button::new(SharedString::from(format!("mcp-update-{id}")))
                        .primary()
                        .h(px(28.))
                        .px_2()
                        .child("更新配置")
                        .disabled(self.mcp_busy)
                        .on_click(cx.listener(move |this, _, _, cx| this.install_mcp_client(id, cx))),
                );
            }
            actions = actions.child(
                Button::new(SharedString::from(format!("mcp-remove-{id}")))
                    .ghost()
                    .h(px(28.))
                    .px_2()
                    .child("移除")
                    .disabled(self.mcp_busy)
                    .on_click(cx.listener(move |this, _, _, cx| this.remove_mcp_client(id, cx))),
            );
        } else if matches!(state.status, ClientStatus::Missing) {
            actions = actions.child(
                Button::new(SharedString::from(format!("mcp-install-{id}")))
                    .primary()
                    .h(px(28.))
                    .px_2()
                    .child(if state.installed { "一键接入" } else { "写入配置" })
                    .disabled(self.mcp_busy)
                    .on_click(cx.listener(move |this, _, _, cx| this.install_mcp_client(id, cx))),
            );
        }
        let snippet = findx2_mcp::integrations::config_snippet(&state.target, &snapshot.command);
        let copy_hint = format!("已复制 {name} 的 MCP 配置片段");
        actions = actions.child(
            Button::new(SharedString::from(format!("mcp-copy-{id}")))
                .ghost()
                .h(px(28.))
                .px_2()
                .child("复制配置")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.copy_mcp_clipboard(snippet.clone(), &copy_hint, cx)
                })),
        );

        h_flex()
            .id(SharedString::from(format!("mcp-client-{id}")))
            .w_full()
            .h(px(52.))
            .px_3()
            .gap_3()
            .items_center()
            .rounded_md()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.surface)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().text_sm().child(name))
                            .child(
                                div()
                                    .id(SharedString::from(format!("mcp-state-{id}")))
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(tokens.border_soft)
                                    .bg(tokens.bg)
                                    .text_xs()
                                    .text_color(status_color)
                                    .tooltip({
                                        let tip = status_tip.clone();
                                        move |window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                                .build(window, cx)
                                        }
                                    })
                                    .child(status_label),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("mcp-path-{id}")))
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(path_tip.clone())
                                    .build(window, cx)
                            })
                            .child(path_text),
                    ),
            )
            .child(actions)
            .into_any_element()
    }

    fn render_mcp_tool_row(
        &self,
        tool: &findx2_mcp::integrations::ToolSummary,
        tokens: FindxTokens,
    ) -> AnyElement {
        let params = tool.params_summary();
        let detail = if params.is_empty() {
            tool.description.clone()
        } else {
            format!("{}\n\n参数 — {}", tool.description, params)
        };
        let tier_color = match tool.tier {
            "apply" => tokens.warning,
            "plan" => tokens.accent,
            _ => tokens.text_secondary,
        };
        h_flex()
            .id(SharedString::from(format!("mcp-tool-{}", tool.name)))
            .w_full()
            .h(px(26.))
            .px_2()
            .gap_2()
            .items_center()
            .rounded_sm()
            .hover(|style| style.bg(tokens.hover))
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(detail.clone()).build(window, cx)
            })
            .child(
                div()
                    .w(px(176.))
                    .flex_shrink_0()
                    .text_sm()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(tool.name.clone()),
            )
            .child(
                div()
                    .w(px(104.))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(tier_color)
                    .child(tool.tier_label()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(tool.description.clone()),
            )
            .into_any_element()
    }

    fn render_mcp_audit_row(
        &self,
        ix: usize,
        entry: &findx2_mcp::AuditEntry,
        tokens: FindxTokens,
    ) -> AnyElement {
        let ok = crate::mcp_panel::audit_ok(entry);
        let status_text = if ok {
            "成功".to_string()
        } else {
            let err = crate::mcp_panel::audit_error(entry);
            if err.is_empty() {
                "失败".to_string()
            } else {
                format!("失败：{err}")
            }
        };
        let status_tip = status_text.clone();
        let tier_label = match entry.tier.as_str() {
            "read" => "只读",
            "plan" => "计划",
            "apply" => "写",
            _ => "—",
        };
        let tier_color = match entry.tier.as_str() {
            "apply" => tokens.warning,
            "plan" => tokens.accent,
            _ => tokens.text_secondary,
        };
        h_flex()
            .id(SharedString::from(format!("mcp-audit-{ix}")))
            .w_full()
            .h(px(28.))
            .px_2()
            .gap_2()
            .items_center()
            .rounded_sm()
            .child(
                div()
                    .w(px(86.))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .child(crate::mcp_panel::format_audit_time(entry.at_ms)),
            )
            .child(
                div()
                    .w(px(144.))
                    .flex_shrink_0()
                    .text_xs()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(entry.tool.clone()),
            )
            .child(
                div()
                    .w(px(36.))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(tier_color)
                    .child(tier_label),
            )
            .child(
                div()
                    .w(px(112.))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(crate::mcp_panel::audit_client(entry)),
            )
            .child(
                div()
                    .id(SharedString::from(format!("mcp-audit-status-{ix}")))
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(if ok { tokens.text_secondary } else { tokens.error })
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(status_tip.clone())
                            .build(window, cx)
                    })
                    .child(status_text),
            )
            .child(
                div()
                    .w(px(56.))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(crate::mcp_panel::format_elapsed(entry.elapsed_ms)),
            )
            .into_any_element()
    }
}

fn service_state_label(state: &str) -> &'static str {
    if state.eq_ignore_ascii_case("Running") {
        "运行中"
    } else if state.eq_ignore_ascii_case("Stopped") {
        "已停止"
    } else if state.eq_ignore_ascii_case("Start Pending")
        || state.eq_ignore_ascii_case("Stop Pending")
    {
        "正在切换"
    } else {
        "状态未知"
    }
}

fn section_title(text: &str, tokens: FindxTokens) -> impl IntoElement {
    div()
        .h(px(24.))
        .flex_shrink_0()
        .text_sm()
        .text_color(tokens.text_primary)
        .child(text.to_string())
}

fn settings_page() -> Div {
    v_flex().w(px(960.)).max_w_full().gap_4()
}

fn settings_card(tokens: FindxTokens) -> Div {
    v_flex()
        .w_full()
        .gap_3()
        .p_4()
        .rounded_lg()
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.surface)
}

fn settings_note(text: &str, tokens: FindxTokens) -> impl IntoElement {
    let detail = text.to_string();
    div()
        .id(SharedString::from(format!("settings-note-{text}")))
        .h(px(20.))
        .flex_shrink_0()
        .min_w_0()
        .text_sm()
        .text_color(tokens.text_secondary)
        .whitespace_nowrap()
        .text_ellipsis()
        .tooltip(move |window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(detail.clone()).build(window, cx)
        })
        .child(text.to_string())
}

/// AI 接入页的说明文字：允许换行（`settings_note` 是单行省略，长句会被截断）。
fn mcp_wrapped_note(text: &str, tokens: FindxTokens) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .text_xs()
        .text_color(tokens.text_secondary)
        .whitespace_normal()
        .child(text.to_string())
}

fn settings_kv(label: &str, detail: &str, tokens: FindxTokens) -> impl IntoElement {
    let text = detail.to_string();
    let tip = text.clone();
    h_flex()
        .h(px(36.))
        .w_full()
        .flex_shrink_0()
        .items_center()
        .gap_4()
        .child(
            div()
                .w(px(132.))
                .flex_shrink_0()
                .text_sm()
                .child(label.to_string()),
        )
        .child(
            div()
                .id(SharedString::from(format!("settings-kv-{label}")))
                .flex_1()
                .min_w_0()
                .text_sm()
                .text_color(tokens.text_secondary)
                .text_ellipsis()
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                })
                .child(text),
        )
}

fn settings_field(label: &str, control: impl IntoElement) -> impl IntoElement {
    v_flex()
        .w_full()
        .gap_1()
        .flex_shrink_0()
        .child(div().h(px(20.)).text_sm().child(label.to_string()))
        .child(control)
}