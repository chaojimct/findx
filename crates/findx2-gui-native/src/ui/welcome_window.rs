//! 首次启动引导（参考 Argus 的多步向导）：欢迎 → 索引范围 → 全文检索（可选）
//! → 完成。版本号写在 `LocalPrefs::onboarding_version`，跳过后不再打扰。

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Selectable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::session::AppSession;
use crate::settings_logic::{ContentDefaultMode, FindxGuiSettings};
use crate::theme::{FindxTokens, ThemeStyle};

/// 当前引导版本：改动引导内容后 +1 会重新弹一次。
pub const ONBOARDING_VERSION: u32 = 1;

const STEPS: usize = 4;

#[derive(Clone, Copy)]
pub enum WelcomeEvent {
    Finished,
}

pub struct WelcomeWindow {
    session: Entity<AppSession>,
    step: usize,
    style: ThemeStyle,
    settings: FindxGuiSettings,
    /// 选中的磁盘（空 = 全部）。
    drives: Vec<String>,
    /// 全文检索开关（默认关）。
    content_enabled: bool,
    /// 可选 OCR：开启后下载组件，扫描件/图片可搜。
    ocr_enabled: bool,
    /// 拼音辅助：首字母 / 全拼。
    pinyin_initials: bool,
    pinyin_full: bool,
    /// 索引内容：Office / PDF / 代码与文本。
    index_office: bool,
    index_pdf: bool,
    index_code: bool,
    /// 开启全文后的默认搜索模式。
    default_mode: ContentDefaultMode,
    /// 嵌入主窗口做模态遮罩（首次启动）；false = 独立向导窗口。
    embedded: bool,
    hint: SharedString,
}

impl WelcomeWindow {
    pub fn new(
        session: Entity<AppSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with(session, window, cx, false)
    }

    /// 嵌入主窗口的首次启动引导（全窗口遮罩 + 居中卡片）。
    pub fn new_embedded(
        session: Entity<AppSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with(session, window, cx, true)
    }

    fn new_with(
        session: Entity<AppSession>,
        _window: &mut Window,
        cx: &mut Context<Self>,
        embedded: bool,
    ) -> Self {
        let (style, settings) = session.read_with(cx, |s, _| (s.prefs.theme_style, s.settings.clone()));
        let drives = settings.drives.clone();
        let content_enabled = settings.content_enabled;
        Self {
            session,
            step: 0,
            style,
            settings: settings.clone(),
            drives,
            content_enabled,
            ocr_enabled: settings.content_ocr_enabled,
            pinyin_initials: settings.content_pinyin_initials,
            pinyin_full: settings.content_pinyin_full,
            index_office: settings.content_index_office,
            index_pdf: settings.content_index_pdf,
            index_code: settings.content_index_code,
            default_mode: settings.content_default_mode,
            embedded,
            hint: SharedString::default(),
        }
    }

    fn tokens(cx: &App) -> FindxTokens {
        if cx.has_global::<FindxTokens>() {
            *cx.global::<FindxTokens>()
        } else {
            FindxTokens::for_theme(crate::settings_logic::EffectiveTheme::Light)
        }
    }

    /// 完成/跳过：写 settings + prefs；若开启全文则立刻创建索引。
    fn complete(&mut self, skipped: bool, window: &mut Window, cx: &mut Context<Self>) {
        let version = ONBOARDING_VERSION;
        let mut settings = self.settings.clone();
        if !skipped {
            settings.drives = self.drives.clone();
            settings.content_enabled = self.content_enabled;
            settings.content_pinyin_initials = self.pinyin_initials;
            settings.content_pinyin_full = self.pinyin_full;
            settings.content_index_office = self.index_office;
            settings.content_index_pdf = self.index_pdf;
            settings.content_index_code = self.index_code;
            settings.content_default_mode = self.default_mode;
            settings.content_ocr_enabled = self.ocr_enabled;
        }
        let enable_content = !skipped && self.content_enabled;
        let session = self.session.clone();
        session.update(cx, |s, cx| {
            s.settings = settings.clone();
            s.prefs.onboarding_version = version;
            crate::session::persist_settings(settings.clone(), cx);
            crate::session::persist_prefs(s.prefs.clone(), cx);
            cx.notify();
        });
        if enable_content {
            let (ipc, endpoint) = session.read_with(cx, |s, _| (s.ipc.clone(), s.endpoint.clone()));
            let max_file_mb = settings.content_max_file_mb;
            let index_kinds = crate::settings_logic::content_kind_mask(&settings);
            let enable_ocr = self.ocr_enabled;
            cx.spawn(async move |_this, _cx| {
                // 先启用 OCR（下载在 service 后台进行），再建全文；
                // 若下载晚于构建，service 会在构建结束后自动回填 PDF/图片。
                if enable_ocr {
                    let _ = ipc
                        .request(endpoint.clone(), findx2_ipc::IpcRequest::OcrSet { enabled: true })
                        .await;
                }
                let _ = ipc
                    .request(
                        endpoint,
                        findx2_ipc::IpcRequest::ContentBuild {
                            rebuild: false,
                            max_file_mb,
                            index_kinds,
                            ocr_only: false,
                        },
                    )
                    .await;
            })
            .detach();
        }
        if self.embedded {
            cx.emit(WelcomeEvent::Finished);
        } else {
            window.remove_window();
        }
    }

    fn dots(&self, tokens: FindxTokens) -> impl IntoElement {
        let mut row = h_flex().gap_1();
        for i in 0..STEPS {
            let active = i == self.step;
            row = row.child(
                div()
                    .w(px(if active { 18. } else { 6. }))
                    .h(px(6.))
                    .rounded_full()
                    .bg(if active { tokens.accent } else { tokens.border }),
            );
        }
        row
    }

    /// 全文检索的附属选项：索引内容 / 拼音辅助 / 默认模式。
    fn content_options(
        &self,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .w_full()
            .gap_2()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(tokens.border_soft)
            .bg(tokens.surface_raised)
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .flex_wrap()
                    .child(div().w(px(72.)).text_xs().text_color(tokens.text_tertiary).child("索引内容"))
                    .child(
                        Checkbox::new("onboarding-kind-office")
                            .label("Office 文档")
                            .checked(self.index_office)
                            .on_click(cx.listener(|this, on, _, cx| {
                                this.index_office = *on;
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("onboarding-kind-pdf")
                            .label("PDF")
                            .checked(self.index_pdf)
                            .on_click(cx.listener(|this, on, _, cx| {
                                this.index_pdf = *on;
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("onboarding-kind-code")
                            .label("代码与文本")
                            .checked(self.index_code)
                            .on_click(cx.listener(|this, on, _, cx| {
                                this.index_code = *on;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .flex_wrap()
                    .child(div().w(px(72.)).text_xs().text_color(tokens.text_tertiary).child("文字识别"))
                    .child(
                        Checkbox::new("onboarding-ocr")
                            .label("OCR（扫描件/图片，约 33MB）")
                            .checked(self.ocr_enabled)
                            .on_click(cx.listener(|this, on, _, cx| {
                                this.ocr_enabled = *on;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child("开启后才下载，仅本机识别"),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .flex_wrap()
                    .child(div().w(px(72.)).text_xs().text_color(tokens.text_tertiary).child("拼音辅助"))
                    .child(
                        Checkbox::new("onboarding-pinyin-initials")
                            .label("首字母 qw")
                            .checked(self.pinyin_initials)
                            .on_click(cx.listener(|this, on, _, cx| {
                                this.pinyin_initials = *on;
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("onboarding-pinyin-full")
                            .label("全拼 quan wen")
                            .checked(self.pinyin_full)
                            .on_click(cx.listener(|this, on, _, cx| {
                                this.pinyin_full = *on;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(div().w(px(72.)).text_xs().text_color(tokens.text_tertiary).child("默认模式"))
                    .children([ContentDefaultMode::Name, ContentDefaultMode::Content, ContentDefaultMode::Mix].into_iter().map(|m| {
                        let active = self.default_mode == m;
                        Button::new(SharedString::from(format!("onboarding-mode-{}", m.as_str())))
                            .outline()
                            .selected(active)
                            .label(m.label())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.default_mode = m;
                                cx.notify();
                            }))
                    })),
            )
    }

    fn step_body(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> AnyElement {
        match self.step {
            0 => v_flex()
                .gap_3()
                .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child("欢迎使用 FindX"))
                .child(
                    div()
                        .text_sm()
                        .text_color(tokens.text_secondary)
                        .child("FindX 直接读取 NTFS 索引，文件名、路径、大小、时间都是毫秒级；内容预览与全文检索都在本地完成，不联网、不上传。"),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .text_sm()
                        .child("· 毫秒级搜索：文件名 / 路径 / 通配符 / 拼音")
                        .child("· 内容预览：Office / PDF / 代码 / 表格，命中高亮")
                        .child("· 全文检索：可选，默认关闭，开启后建立本地内容索引"),
                )
                .into_any_element(),
            1 => {
                let roots = self.session.read(cx).available_roots.clone();
                let mut list = v_flex().gap_2().text_sm();
                if roots.is_empty() {
                    list = list.child(
                        div()
                            .text_color(tokens.text_secondary)
                            .child("未检测到磁盘列表（稍后会自动使用全部磁盘，可在设置里调整）。"),
                    );
                } else {
                    let mut row = h_flex().gap_2().flex_wrap();
                    for root in roots {
                        let selected = self.drives.is_empty() || self.drives.contains(&root);
                        let label = root.clone();
                        row = row.child(
                            Button::new(SharedString::from(format!("scope-{root}")))
                                .outline()
                                .toggled(selected)
                                .label(label.clone())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.drives.is_empty() {
                                        // 从“全部”切换到显式选择：先选中全部再取消当前
                                        this.drives = this
                                            .session
                                            .read(cx)
                                            .available_roots
                                            .clone();
                                    }
                                    if let Some(pos) = this.drives.iter().position(|d| d == &label) {
                                        this.drives.remove(pos);
                                    } else {
                                        this.drives.push(label.clone());
                                    }
                                    cx.notify();
                                })),
                        );
                    }
                    list = list.child(row).child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child("点选要建立索引的磁盘；全部取消 = 使用全部磁盘。可在设置里排除目录。"),
                    );
                }
                v_flex()
                    .gap_3()
                    .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child("索引范围"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(tokens.text_secondary)
                            .child("FindX 只读取文件名索引，不移动、不改写任何文件。"),
                    )
                    .child(list)
                    .into_any_element()
            }
            2 => v_flex()
                .gap_3()
                .child(
                    div()
                        .text_2xl()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("全文检索（可选）"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(tokens.text_secondary)
                        .child("开启后会在后台建立本地内容索引，可以搜索 docx / xlsx / pptx / pdf / 代码等文档内部的文字，支持命中高亮与跳转。"),
                )
                .child(
                    h_flex()
                        .h(px(52.))
                        .px_3()
                        .gap_3()
                        .items_center()
                        .rounded_md()
                        .border_1()
                        .border_color(tokens.border)
                        .child(
                            v_flex()
                                .flex_1()
                                .child(div().text_sm().child("建立全文索引"))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(tokens.text_secondary)
                                        .child("默认关闭。占用磁盘空间；开启后后台构建，10 万文档约需 5–15 分钟（按 CPU/磁盘与文档大小浮动），期间可正常按文件名搜索，也可随时在设置里暂停或关闭。"),
                                ),
                        )
                        .child(
                            div().w(px(48.)).child(
                                Switch::new("onboarding-content")
                                    .checked(self.content_enabled)
                                    .on_click(cx.listener(|this, on, _, cx| {
                                        this.content_enabled = *on;
                                        cx.notify();
                                    })),
                            ),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child("关闭时只搜索文件名和路径（最快）；开启后搜索框才会出现「全文 / 混合」模式。"),
                )
                .when(self.content_enabled, |v| {
                    v.child(self.content_options(tokens, cx))
                })
                .into_any_element(),
            _ => {
                let scope = if self.drives.is_empty() {
                    "全部磁盘".to_string()
                } else {
                    self.drives.join("、")
                };
                let content = if self.content_enabled {
                    "开启（后台构建，预计约 5–15 分钟，期间可先按文件名搜索）"
                } else {
                    "关闭（只搜文件名，可随时在设置里开启）"
                };
                let kinds = if !self.content_enabled {
                    "—".to_string()
                } else {
                    let mut v = Vec::new();
                    if self.index_office {
                        v.push("Office");
                    }
                    if self.index_pdf {
                        v.push("PDF");
                    }
                    if self.index_code {
                        v.push("代码与文本");
                    }
                    if v.is_empty() {
                        "全部".to_string()
                    } else {
                        v.join(" / ")
                    }
                };
                let pinyin = if !self.content_enabled {
                    "—".to_string()
                } else {
                    match (self.pinyin_initials, self.pinyin_full) {
                        (true, true) => "首字母 + 全拼".to_string(),
                        (true, false) => "首字母".to_string(),
                        (false, true) => "全拼".to_string(),
                        (false, false) => "关闭".to_string(),
                    }
                };
                let mode = if !self.content_enabled {
                    "—".to_string()
                } else {
                    self.default_mode.label().to_string()
                };
                let ocr = if !self.content_enabled {
                    "—".to_string()
                } else if self.ocr_enabled {
                    "开启（首次使用前自动下载组件）".to_string()
                } else {
                    "关闭".to_string()
                };
                v_flex()
                    .gap_3()
                    .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child("准备就绪"))
                    .child(
                        v_flex()
                            .gap_2()
                            .text_sm()
                            .child(format!("索引范围：{scope}"))
                            .child(format!("全文检索：{content}"))
                            .child(format!("索引内容：{kinds}"))
                            .child(format!("拼音辅助：{pinyin}"))
                            .child(format!("文字识别：{ocr}"))
                            .child(format!("默认模式：{mode}")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child("随时可以在「设置」里调整；全文构建进度显示在设置 → 全文索引，以及搜索页底部状态。"),
                    )
                    .into_any_element()
            }
        }
    }
}

impl Render for WelcomeWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let card = self.card(tokens, cx);
        if self.embedded {
            card.into_any_element()
        } else {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(tokens.surface)
                .child(card)
                .into_any_element()
        }
    }
}

impl WelcomeWindow {
    fn card(&self, tokens: FindxTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let step = self.step;
        let last = step + 1 == STEPS;
        let hint = self.hint.clone();
        // 主窗口可能启用了半透明材质，tokens.surface 会带 alpha；引导卡片必须
        // 不透明，否则后面的搜索框占位符/表格会透过来。
        let card_bg = Hsla {
            a: 1.0,
            ..tokens.surface
        };

        v_flex()
                    .w(px(560.))
                    .min_h(px(420.))
                    .p_5()
                    .gap_5()
                    .rounded_xl()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(card_bg)
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(tokens.text_tertiary)
                                    .child(format!("{} / {}", step + 1, STEPS)),
                            )
                            .child(self.dots(tokens)),
                    )
                    .child(div().flex_1().min_h(px(220.)).child(self.step_body(tokens, cx)))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(tokens.text_tertiary)
                                    .child(hint),
                            )
                            .when_some(
                                if step == 0 {
                                    Some(
                                        Button::new("onboarding-skip")
                                            .ghost()
                                            .label("跳过")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.complete(true, window, cx)
                                            })),
                                    )
                                } else {
                                    None
                                },
                                |row, btn| row.child(btn),
                            )
                            .when(step > 0, |row| {
                                row.child(
                                    Button::new("onboarding-back")
                                        .ghost()
                                        .label("上一步")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.step = this.step.saturating_sub(1);
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                Button::new("onboarding-next")
                                    .primary()
                                    .label(if last { "开始使用" } else { "下一步" })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if last {
                                            this.complete(false, window, cx);
                                        } else {
                                            this.step += 1;
                                            cx.notify();
                                        }
                                    })),
                            ),
                    )
    }
}

impl gpui_kit::EventEmitter<WelcomeEvent> for WelcomeWindow {}

/// 首次启动（onboarding_version 落后）时打开引导窗口。
pub fn open(session: Entity<AppSession>, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(760.), px(660.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(600.), px(540.))),
        ..gpui_kit::component::TitleBar::window_options()
    };
    let session_for_view = session.clone();
    match gpui_kit::open_window(options, cx, |window, cx| {
        window.set_window_title("欢迎使用 FindX");
        cx.new(|cx| WelcomeWindow::new(session_for_view, window, cx))
    }) {
        Ok(_) => {}
        Err(err) => eprintln!("findx2-gui-native: failed to open welcome: {err:?}"),
    }
}
