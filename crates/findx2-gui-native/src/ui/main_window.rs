#[path = "file_actions.rs"]
mod file_actions;
#[path = "dual_pane.rs"]
mod dual_pane;
#[path = "organizer_dialog.rs"]
mod organizer_dialog;
#[path = "speed_test.rs"]
mod speed_test;
use file_actions::FileActions;
#[path = "file_context.rs"]
mod file_context;
#[path = "search_session.rs"]
mod search_session;
#[path = "tag_actions.rs"]
mod tag_actions;
use search_session::SearchSnapshot;
#[path = "workspace.rs"]
mod workspace;
use gpui_kit::component::Disableable as _;
use std::path::PathBuf;
use std::time::Duration;
use workspace::{ViewMode, Workspace, key};

use findx2_ipc::SearchHitDto;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode, ScrollableElement as _};
use gpui_kit::component::{Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::result_table::{DEFAULT_WIDTHS, MIN_WIDTHS, ResultsTable};
use crate::archive_entry::{ArchiveEntryContent, ArchiveEntryPreview, QuickLookEscape};
use crate::preview::{self, PreviewKind, PreviewState};
use crate::search_logic::{
    self, ForceState, PREVIEW_DEFAULT_WIDTH_PX, ResultNavKey, SIDEBAR_WIDTH_PX, TimeFilter,
    TypeFilter, explain_panels, move_result_selection,
};
use crate::session::AppSession;
use crate::settings_logic::ContentDefaultMode;
use crate::status_logic::{self, IndexStatusView};
use crate::theme::FindxTokens;
use gpui_kit::component::menu::PopupMenu;
use gpui_kit::component::table::{DataTable, TableEvent, TableState};

actions!(
    findx_native,
    [
        SelectNextResult,
        SelectPrevResult,
        SelectFirstResult,
        SelectLastResult,
        OpenSelected,
        PreviewSelected,
        DismissTransient,
        ParentSelected,
        RevealSelected,
        ToggleDiag,
        ToggleCommandPalette,
        DismissCommandPalette,
        FocusSearch,
        OpenSettings,
        ShowFileMenu,
        ContextOpen,
        ContextOpenWith,
        ContextLocate,
        ContextOpenInNewTab,
        ContextToggleFavorite,
        ContextCopyPath,
        ContextCopy,
        ContextCut,
        ContextPaste,
        ContextRename,
        ContextDelete,
        ContextNewFolder,
        ContextProperties,
        ContextAnalyze,
        ContextScope,
        ContextSelectAll,
        ContextAutoFit,
        ContextShelfAdd,
        OpenOrganizer,
        OpenSpeedTest,
        UndoLast,
        ToggleQuickLook,
        PreviewResetZoom,
        BulkRename,
        WorkspaceBack,
        WorkspaceForward,
        WorkspaceUp,
        WorkspaceFocusPath,
        WorkspaceRefresh,
        DirectoryNewTab,
        DirectoryCloseTab,
        DirectoryNextTab,
        DirectoryPreviousTab,
        DirectoryLastTab,
        DirectoryTab1,
        DirectoryTab2,
        DirectoryTab3,
        DirectoryTab4,
        DirectoryTab5,
        DirectoryTab6,
        DirectoryTab7,
        DirectoryTab8,
        DirectoryTab9,
        ToggleSidebar,
    ]
);

#[derive(Clone, PartialEq, Action)]
#[action(namespace = findx_native, no_json)]
pub struct TogglePropertyColumn {
    pub id: SharedString,
}

#[derive(Clone, PartialEq, Action)]
#[action(namespace = findx_native, no_json)]
pub struct ClearPropertyColumns;

// Sidebar context-menu actions carry their own path. That removes the need for
// an `on_mouse_down(Right)` handler on every row, which made GPUI apply the
// pressed/hover style on right-click and leave a stale highlight behind.
#[derive(Clone, PartialEq, Action)]
#[action(namespace = findx_native, no_json)]
pub struct SidebarOpenNewTab {
    pub path: SharedString,
}
#[derive(Clone, PartialEq, Action)]
#[action(namespace = findx_native, no_json)]
pub struct SidebarToggleFavorite {
    pub path: SharedString,
}
#[derive(Clone, PartialEq, Action)]
#[action(namespace = findx_native, no_json)]
pub struct SidebarReveal {
    pub path: SharedString,
}
#[derive(Clone, PartialEq, Action)]
#[action(namespace = findx_native, no_json)]
pub struct SidebarCopyPath {
    pub path: SharedString,
}
#[derive(Clone, PartialEq, Action)]
#[action(namespace = findx_native, no_json)]
pub struct SidebarToggleExpand {
    pub path: SharedString,
}

#[derive(Clone, PartialEq, Action)]
#[action(namespace = findx_native, no_json)]
pub struct SidebarOpenTagTab {
    pub tag_id: SharedString,
}
#[derive(Clone, PartialEq, Action)]
#[action(namespace = findx_native, no_json)]
pub struct SidebarRenameTag {
    pub tag_id: SharedString,
}
#[derive(Clone, PartialEq, Action)]
#[action(namespace = findx_native, no_json)]
pub struct SidebarDeleteTag {
    pub tag_id: SharedString,
}

const FILE_SHORTCUT_CONTEXT: &str = "FindXMain && !Input";

// Match the same ancestor depth as GPUI's keymap. `eval` only examines the
// deepest node; a focused DataTable would otherwise fail FindXMain and make
// every raw Space/Enter/Escape look like text editing.
/// 把半透明前景合成到一个不透明背景上，得到实心颜色。
fn solid_over(fg: gpui_kit::Hsla, bg: gpui_kit::Hsla) -> gpui_kit::Hsla {
    let f: gpui_kit::Rgba = fg.into();
    let b: gpui_kit::Rgba = bg.into();
    let a = f.a.clamp(0.0, 1.0);
    gpui_kit::Rgba {
        r: f.r * a + b.r * (1.0 - a),
        g: f.g * a + b.g * (1.0 - a),
        b: f.b * a + b.b * (1.0 - a),
        a: 1.0,
    }
    .into()
}

/// 浮层窗口也要用同一套不透明合成色（内容区不能透出桌面）。
pub(crate) fn solid_overlay(fg: gpui_kit::Hsla, bg: gpui_kit::Hsla) -> gpui_kit::Hsla {
    solid_over(fg, bg)
}

fn file_shortcuts_allowed(contexts: &[gpui_kit::KeyContext]) -> bool {
    KeyBindingContextPredicate::parse(FILE_SHORTCUT_CONTEXT)
        .expect("static file shortcut context")
        .depth_of(contexts)
        .is_some()
}

// gpui-component binds Escape at DataTable depth, ahead of the main context.
// Override only our table; nested text editors/IME remain excluded.
const TABLE_RAW_ESCAPE_CONTEXT: &str = "(FindXMain > DataTable) && !Input";
const PAGE_SIZE: usize = 200;
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(60);

/// Shared with routing regressions: never add repeat-blind bare activation
/// actions here; their raw KeyDownEvent path retains the platform held bit.
pub(crate) fn main_key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("shift-f10", ShowFileMenu, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("menu", ShowFileMenu, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-c", ContextCopy, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-x", ContextCut, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-v", ContextPaste, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-shift-c", ContextCopyPath, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("f2", ContextRename, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("delete", ContextDelete, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-shift-n", ContextNewFolder, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-z", UndoLast, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("alt-enter", ContextProperties, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-a", ContextSelectAll, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("alt-left", WorkspaceBack, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("alt-right", WorkspaceForward, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("alt-up", WorkspaceUp, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-l", WorkspaceFocusPath, Some("FindXMain")),
        KeyBinding::new("f5", WorkspaceRefresh, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-t", DirectoryNewTab, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-w", DirectoryCloseTab, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-tab", DirectoryNextTab, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new(
            "ctrl-shift-tab",
            DirectoryPreviousTab,
            Some(FILE_SHORTCUT_CONTEXT),
        ),
        KeyBinding::new("down", SelectNextResult, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("up", SelectPrevResult, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("home", SelectFirstResult, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("end", SelectLastResult, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-enter", RevealSelected, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-0", PreviewResetZoom, Some("PreviewZoom")),
        KeyBinding::new("ctrl-shift-r", BulkRename, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-shift-d", ToggleDiag, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-f", FocusSearch, Some("FindXMain")),
        KeyBinding::new("ctrl-k", ToggleCommandPalette, Some("FindXMain")),
        KeyBinding::new("ctrl-comma", OpenSettings, Some("FindXMain")),
        KeyBinding::new("escape", NoAction, Some(TABLE_RAW_ESCAPE_CONTEXT)),
        KeyBinding::new("backspace", ParentSelected, Some(FILE_SHORTCUT_CONTEXT)),
        // Familiar aliases from browsers / VS Code / Explorer. All map to the
        // same actions, so they inherit the existing action guards.
        KeyBinding::new("ctrl-n", DirectoryNewTab, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-r", WorkspaceRefresh, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("alt-d", WorkspaceFocusPath, Some("FindXMain")),
        KeyBinding::new("ctrl-backspace", ParentSelected, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("f1", ToggleCommandPalette, Some("FindXMain")),
        KeyBinding::new("ctrl-shift-p", ToggleCommandPalette, Some("FindXMain")),
        KeyBinding::new("ctrl-i", PreviewSelected, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-b", ToggleSidebar, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-0", DirectoryLastTab, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-1", DirectoryTab1, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-2", DirectoryTab2, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-3", DirectoryTab3, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-4", DirectoryTab4, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-5", DirectoryTab5, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-6", DirectoryTab6, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-7", DirectoryTab7, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-8", DirectoryTab8, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("ctrl-9", DirectoryTab9, Some(FILE_SHORTCUT_CONTEXT)),
    ]
}

/// 编号列表的一行：xlsx 的 sheet 分组头，或普通命中行。
#[derive(Clone)]
enum HitListRow {
    /// xlsx：按 sheet 分组的分组头（点击切换 sheet）。
    Group {
        si: usize,
        name: String,
        count: usize,
        collapsed: bool,
    },
    /// 命中行：`window` 是全局命中序号（与翻页/跳转同口径）。
    Hit {
        window: usize,
        text: String,
        ranges: Vec<std::ops::Range<usize>>,
        exact: bool,
    },
}

/// 列表里的 sheet 分组元信息（供吸顶头定位用）。
#[derive(Clone)]
struct ListGroup {
    /// 分组头在 `list_rows` 里的行号。
    row: usize,
    si: usize,
    name: String,
    count: usize,
}

/// 编号列表最多缓存多少条命中行（虚拟滚动，只渲染可见行）。
/// 编号列表行高（px，uniform_list 固定行高）。
const LIST_ROW_H: f32 = 20.0;

/// 批量重命名对话框的输入与实时预览（纯 plan 在 `batch_rename` 模块）。
/// 标签新建/重命名浮层：名字输入 + 8 色选择，锚定在触发菜单附近。
struct TagEditor {
    edit_id: Option<String>,
    /// 新建时套用到这些身份键（右键选中的文件）；管理面板新建时为空。
    targets: Vec<String>,
    position: Point<Pixels>,
    color: crate::tags::TagColor,
    error: Option<String>,
}

struct BulkRenameDialog {
    find: Entity<InputState>,
    replace: Entity<InputState>,
    prefix: Entity<InputState>,
    suffix: Entity<InputState>,
    counter_start: Entity<InputState>,
    counter: bool,
    case: crate::batch_rename::CaseMode,
    paths: Vec<PathBuf>,
    existing: std::collections::HashSet<String>,
    entries: Vec<crate::batch_rename::RenameEntry>,
    message: Option<String>,
}

pub struct MainWindow {
    #[cfg(windows)]
    tray: Option<crate::native_tray::Tray>,
    exit_requested: bool,
    file_actions: FileActions,
    /// 供菜单项在只拿到 &mut App 时回到 MainWindow。
    self_weak: WeakEntity<MainWindow>,
    /// Space 浮层预览（Quick Look）。
    quicklook: bool,
    /// 浮层要看的路径（文件夹预览里点开的文件）；关闭浮层后清掉，右侧栏回到当前选中项。
    quicklook_path: Option<String>,
    /// 右侧文件夹预览里当前点中的条目（行高亮）；预览目录换了就自然对不上。
    preview_dir_selected: Option<String>,
    /// Space 浮层是否铺满窗口（库视图之外的全屏看图）。
    quicklook_fullscreen: bool,
    /// 浮层内容区尺寸（普通 920x640，全屏时跟随窗口）。
    quicklook_view: (f32, f32),
    /// 独立浮层窗口是否已打开（打开失败时退回窗口内浮层）。
    quicklook_window: bool,
    /// 与浮层窗口共享的内容/状态（渲染期间不跨实体借阅）。
    quicklook_shared: std::rc::Rc<super::quicklook_window::QuickLookShared>,
    /// 浮层窗口实体：内容更新后主动触发一次重绘。
    quicklook_popup: Option<Entity<super::quicklook_window::QuickLookWindow>>,
    /// 纯文本预览的变高虚拟列表（长行换行，不再省略号截断）。
    preview_text_list: gpui_kit::ListState,
    /// 文本按行切分缓存：(源文本地址, 长度, 行)。
    preview_text_lines: Option<(usize, usize, std::sync::Arc<Vec<SharedString>>)>,
    /// 变高列表上一次装载的源文本键（换文本时重置测量值）。
    preview_text_key: Option<(usize, usize)>,
    /// 图片/PDF 预览缩放（1.0 = 适配窗口；范围 0.1..=8.0）。
    preview_zoom: f32,
    /// Space 浮层中的压缩包条目预览（独立于 `preview_file` / 工作区命中）。
    archive_entry: Option<crate::archive_entry::ArchiveEntryPreview>,
    /// 压缩包条目预览代次（后台结果回来时丢弃过期条目）。
    archive_entry_gen: u64,
    /// Esc 清条目后是否保留浮层。
    /// true = Space 已打开压缩包列表，Esc 回列表；false = 侧栏点开条目，Esc 直接关浮层。
    archive_entry_esc_to_list: bool,
    /// 当前缩放对应的图片路径：换图时自动回到"长边适配"。
    preview_zoom_path: Option<String>,
    /// 图片/PDF 预览平移（相对适配居中的像素偏移）。
    preview_pan: Point<Pixels>,
    /// 拖拽平移起点：(按下位置, 当时平移)。
    preview_drag: Option<(Point<Pixels>, Point<Pixels>)>,
    /// 图片/PDF 视口 bounds（上一帧由 canvas 记录；用于光标锚定缩放）。
    preview_view_bounds: std::rc::Rc<std::cell::Cell<Bounds<Pixels>>>,
    /// 侧栏视频里，控制条以上的可用高度。上一帧由 canvas 记下。
    video_slot_height: std::rc::Rc<std::cell::Cell<f32>>,
    /// 缩放视图焦点（Ctrl+0 只在预览视图内生效）。
    preview_zoom_focus: FocusHandle,
    /// 压缩包虚拟路径（当前浏览的目录，空 = 根）。
    archive_dir: String,
    /// 已展开的压缩包目录路径。
    archive_expanded: std::collections::BTreeSet<String>,
    /// 文件列表 type-ahead 缓冲（600ms、拼音/首字母前缀）。
    typeahead: crate::typeahead::TypeAhead,
    /// 本地无命中时的建议行：在当前目录中做一次范围搜索。
    typeahead_suggest: Option<String>,
    /// 跨目录暂存架（Shelf）。
    shelf: crate::shelf::Shelf,
    shelf_open: bool,
    /// 第二栏（双栏浏览）。
    dual: Option<dual_pane::DualPane>,
    /// 文件夹整理规则对话框。
    organizer: Option<organizer_dialog::OrganizerDialog>,
    /// 应用内测速页。
    speed_test: Option<speed_test::SpeedTest>,
    /// type-ahead 计时基准（单调时钟，避免系统时间跳变）。
    typeahead_epoch: std::time::Instant,
    /// 批量重命名对话框（打开时渲染模态层）。
    bulk_rename: Option<BulkRenameDialog>,
    /// 属性列读取代次（旧结果作废）。
    property_gen: u64,
    /// 属性列读取取消标记（换目录/换列/重新发布时置位）。
    property_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    search_selection: std::collections::BTreeSet<usize>,
    focus: FocusHandle,
    table_navigation_focus: crate::ui::native_focus::TableNavigationFocus,
    identity_key: Option<(String, u64, u64)>,
    identity_generation: u64,
    selected_identity: Option<crate::file_identity::FileStamp>,
    identity_pending: bool,
    identity_error: Option<String>,
    pending_open: Option<SearchHitDto>,
    run_pending: Option<(SearchHitDto, crate::file_identity::FileStamp)>,
    workspace: Workspace,
    settings_page: Option<Entity<super::settings_window::SettingsWindow>>,
    /// 首次启动引导（嵌入主窗口的模态遮罩）。
    onboarding: Option<Entity<super::welcome_window::WelcomeWindow>>,
    settings_pending_mode: Option<ViewMode>,
    settings_pending_tab: Option<String>,
    // Command palette overlay state.
    command_palette_open: bool,
    command_palette_query: Entity<InputState>,
    command_palette_selected: usize,
    preview_resize: Option<(f32, f32)>,
    actual_preview_width: f32,
    sidebar_resize: Option<(f32, f32)>,
    actual_sidebar_width: f32,
    /// Plain mousedown anchor for click-vs-drag disambiguation: (search page, row, position).
    pub(super) press_row: Option<(bool, usize, Point<Pixels>)>,
    table: Entity<TableState<ResultsTable>>,
    page_loading: bool,
    page_error: bool,
    _page_task: Option<Task<()>>,
    session: Entity<AppSession>,
    /// Backdrop actually applied to this window's HWND. Render converges
    /// it toward prefs: cross-window updates cannot touch a window that is
    /// mid-dispatch, so each window reconciles itself.
    applied_material: Option<crate::window_material::WindowMaterial>,
    search: Entity<InputState>,
    search_scope: Option<std::path::PathBuf>,
    global_search: Option<SearchSnapshot>,
    type_filter: TypeFilter,
    time_filter: TimeFilter,
    /// 标签系统：存储、路径→身份键缓存与侧栏过滤。
    tag_ui: crate::tag_ui::TagUi,
    tag_store_path: PathBuf,
    tag_name_input: Entity<InputState>,
    tag_editor: Option<TagEditor>,
    tag_manager_open: bool,
    path_prefix: String,
    size_min: String,
    size_max: String,
    /// 搜索框全文模式（文件名/全文检索/混合检索；`content_enabled` 关时恒为文件名）。
    /// 初值取自设置页“默认搜索模式”。
    content_mode: ContentDefaultMode,
    /// 三段 switch 滑块当前位置（px）；点击后逐帧划向新位置，杜绝哑火。
    content_mode_glide_px: f32,
    /// 滑块动画代次：快速连点时旧任务自动认输，保证只剩最后一个在跑。
    content_mode_glide_gen: u64,
    /// 当前占位符对应的实际模式（全文本可用性变化时在 render 里校正）。
    shown_placeholder_mode: ContentDefaultMode,
    /// 服务端返回的全部已加载命中（标签过滤前）。
    hits_all: Vec<SearchHitDto>,
    hits: Vec<SearchHitDto>,
    selected: Option<usize>,
    match_total: u32,
    search_status: SharedString,
    service_action_busy: bool,
    resume_search_when_connected: bool,
    search_gen: u64,
    search_keyboard: crate::interaction_logic::SearchKeyboard,
    /// P0-1：最后一次发出的查询 ID（每次击键搜索 +1；翻页沿用，不自增）。
    /// 回包 `request_id` 对不上即过期丢弃；`__CANCELLED__` 静默丢弃。
    search_request_id: u64,
    /// P0-2：当前输入框固定的会话 ID（主框 1；范围框每次新建递增；返回全局恢复）。
    /// 同会话 + needle 收窄时 service 侧复用基结果集免全表扫描。
    search_session_id: u64,
    /// 会话 ID 分配器（0 保留 = 未跟踪）。
    next_search_session_id: u64,
    status_gen: u64,
    status_inflight: bool,
    preview_diagnostics: bool,
    preview: PreviewState,
    preview_memo: std::collections::HashMap<(String, u64, u64), crate::preview_worker::PdfOptions>,
    preview_gen: u64,
    preview_cancel: crate::preview_worker::Cancel,
    pdf_options: crate::preview_worker::PdfOptions,
    preview_options: crate::preview_worker::PdfOptions,
    pdf_count: u32,
    office_text_only: bool,
    preview_file: Option<String>,
    /// 当前预览命中的摘要（content: 查询 service 回填；预览窗展示用）。
    preview_snippet: String,
    /// 当前预览摘要所处的匹配窗口序号（上一个/下一个用；新目标重置为 0）。
    snippet_window: usize,
    /// 当前预览摘要的全文匹配点总数（0 = 未知；首屏命中自带，补取时回填）。
    snippet_total: u32,
    /// AnyTXT 式编号命中列表：全部窗口摘要（window, html），按需拉取后缓存。
    /// 点击行即跳窗（复用 fetch_snippet_window）；新目标/新查询时清空。
    snippet_list: Vec<(usize, String)>,
    full_text: String,
    full_spans: Vec<[usize; 2]>,
    full_total: u32,
    full_truncated: bool,
    match_list_h: f32,
    split_drag: Option<(f32, f32)>,
    /// docx 块模型（命中上下文富文本自绘：纯 Rust 解析，零外部进程）。
    docx_doc: Option<std::sync::Arc<crate::docx_blocks::DocxDoc>>,
    /// docx 块的高变高虚拟列表（没有段数上限）。
    docx_list: gpui_kit::ListState,
    /// docx 命中区间（docx.plain 字节坐标，由命中词在 plain 内字面定位）。
    docx_hits: Vec<std::ops::Range<usize>>,
    /// docx 解析代（防止旧解析覆盖新目标）。
    docx_gen: u64,
    /// docx 内容区滚动句柄：块与子元素一一对应，点击列表行/翻页可精确定位。
    hit_scroll: gpui_kit::ScrollHandle,
    /// 大文本虚拟滚动：全文快照 + 行索引 + 命中 spans（只在全文更新时重建）。
    text_arc: std::sync::Arc<String>,
    text_lines: std::sync::Arc<Vec<(usize, usize)>>,
    text_spans: std::sync::Arc<Vec<std::ops::Range<usize>>>,
    text_content_w: f32,
    text_scroll: gpui_kit::UniformListScrollHandle,
    text_hscroll: gpui_kit::ScrollHandle,
    /// 切换选中文件后，等该文件命中模型就绪自动定位第一个命中。
    auto_first_pending: bool,
    /// 预览模型代：每次切换目标/重开预览自增。异步解析回来时代不同就丢弃，
    /// 防止「上一个文件」的 xlsx/docx/pptx 解析结果晚到后把列表和内容串回去。
    model_gen: u64,
    /// 编号列表缓存：模型/查询变化时重建，渲染只克隆 Rc。
    /// 之前每帧重建几千行（xlsx 5000 行 × 多个 div + 高亮扫描）是滚动卡顿的根因。
    list_rows: std::rc::Rc<Vec<HitListRow>>,
    /// 列表命中总数（不含 sheet 分组头）。
    list_hits: usize,
    /// 列表里被收起的 sheet 分组（树状折叠）。
    list_collapsed: std::collections::BTreeSet<usize>,
    /// 列表分组头位置（吸顶用；按行号升序）。
    list_groups: std::rc::Rc<Vec<ListGroup>>,
    /// 编号列表虚拟滚动（只渲染可见行）。
    list_vscroll: gpui_kit::UniformListScrollHandle,
    /// docx 定向渲染焦点块（点击列表/翻页时切换，只渲染该块附近的窗口）。
    docx_focus: Option<usize>,
    /// docx 块的平均高度估值（virtual list 的统一高度提示）。
    docx_avg_h: f32,
    /// 首次布局会把 height hint 全部清成 0（gpui list 按宽度失效重建），
    /// 布局后需要补一次提示；这个标记保证只补一次。
    docx_hint_restored: bool,
    /// md/txt 块模型（命中上下文富文本自绘；与 docx 共用渲染器）。
    md_doc: Option<crate::markdown_blocks::MdDoc>,
    /// md 块的高变高虚拟列表（大 md 只渲染可见块）。
    md_list: gpui_kit::ListState,
    /// md 块平均高度估值与「布局后补提示」标记（同 docx）。
    md_avg_h: f32,
    md_hint_restored: bool,
    /// md 命中区间（md.plain 字节坐标）。
    md_hits: Vec<std::ops::Range<usize>>,
    /// xlsx 工作簿模型（表格网格自绘：行列标 + sheet 页签 + 命中格高亮）。
    sheet_book: Option<crate::xlsx_blocks::Workbook>,
    /// pptx 幻灯片模型（按页分组渲染 + 命中高亮）。
    deck: Option<std::sync::Arc<crate::pptx_blocks::Deck>>,
    /// pptx 命中区间（deck.plain 字节坐标）。
    deck_hits: Vec<std::ops::Range<usize>>,
    /// PPTX 版式卡片的虚拟滚动句柄。
    deck_scroll: gpui_kit::UniformListScrollHandle,
    /// xlsx 虚拟列表滚动句柄（点列表项 → 滚到该行）。
    sheet_scroll: gpui_kit::UniformListScrollHandle,
    /// xlsx 横向滚动句柄（列多时横向滚动 + 横向滚动条）。
    sheet_hscroll: gpui_kit::ScrollHandle,
    /// 当前选中的单元格 (row, col)：蓝底强调（对齐 AnyTXT）。
    sheet_selected: Option<(usize, usize)>,
    /// 待定位的命中格 (row, col)：在 render 里应用（此时已有上一帧布局，
    /// 横向 set_offset 不会被首次布局覆盖掉——「横向不滚动」的根因）。
    sheet_scroll_to: Option<(usize, usize)>,
    /// 上次渲染时的横向偏移（行号列固定需要跟着滚动态重绘）。
    sheet_hx_seen: f32,
    /// 是否在用系统版式（外部 IPreviewHandler）。默认 false：只能手动点按钮进入。
    system_preview: bool,
    /// 内容模型（docx/md/xlsx/pptx）解析中：显示 loading，而不是先把抽取文本闪一下。
    content_loading: bool,
    /// PDF 命中点页号缓存：(entry_idx, search_gen, pages)。
    pdf_hit_pages: Option<(u32, u64, std::rc::Rc<Vec<u32>>)>,
    /// 页号表还没回来时，等回来再跳的 (entry_idx, 命中序号)。
    pdf_jump_pending: Option<(u32, usize)>,
    pdf_scroll: gpui_kit::ScrollHandle,
    pdf_scroll_to: Option<usize>,
    /// 搜索选项：区分大小写（Aa）。标题搜索精确生效；全文搜索后置过滤。
    search_match_case: bool,
    /// 搜索结果表头排序：(列, 降序)。None = 引擎默认（含启动历史加权）。
    search_sort_spec: Option<(usize, bool)>,
    /// 搜索选项：全匹配（ab）。整串连续出现才算命中。
    search_exact: bool,
    /// 搜索选项：通配符（*）。开 = `*`/`?` 生效；关 = 按字面。
    search_wildcard: bool,
    /// 搜索选项：OR 模式。默认 AND（分词词全要）；开 = 任一命中。
    search_or: bool,
    /// 列表面板展开态（默认收起，只占 pager 行一个按钮）。
    snippet_list_open: bool,
    /// 列表拉取中（按钮置灰防重复请求）。
    snippet_list_loading: bool,
    /// 摘要 tab 是否激活（office 预览 [命中上下文|系统版式|文字摘录] 三态之一）。
    preview_snippet_view: bool,
    /// 用户手动点过预览展示 tab 后锁定：后到的摘要不再抢回激活态。
    preview_snippet_lock: bool,
    loading: bool,
    sidebar_force: Option<ForceState>,
    preview_force: Option<ForceState>,
    last_content_width: f32,
    table_viewport_width: f32,
    last_diag: String,
    key_traces: Vec<String>,
    selection_resets: Vec<String>,
    _subscriptions: Vec<Subscription>,
    _search_task: Option<Task<()>>,
    _status_task: Option<Task<()>>,
    _preview_task: Option<Task<()>>,
    /// In-flight 「播放」. Dropped on selection change so a late host cannot attach.
    _media_play_task: Option<Task<()>>,
    /// 窗内音频。丢掉这个句柄就会停。WinRT 调用都在播放线程上。
    #[cfg(windows)]
    audio: Option<crate::audio_player::AudioHandle>,
    /// 窗内视频。丢掉这个句柄就会停并拆掉浮层。Media Foundation 在专用线程上。
    #[cfg(windows)]
    video: Option<crate::video_host::VideoHandle>,
    /// 视频要占满当前显示器。Esc、再点「退出」或双击画面退出，播放不停。
    video_fullscreen: bool,
    /// 系统全屏已经按上面的状态切过。GPUI 的切换是异步的，同一状态只发一次。
    video_os_fullscreen: bool,
}

/// 原生预览宿主处理的文件类型（与 preview.rs 走同一条路：office 文档 + pdf）。
/// 这类预览才有展示形态 tab 行（命中上下文/系统版式/文字摘录）。
/// 单行化：把空白折叠成一个空格，同时按字符重映射高亮区间（保持对齐）。
fn flatten_with_ranges(
    text: &str,
    ranges: &[std::ops::Range<usize>],
) -> (String, Vec<std::ops::Range<usize>>) {
    let mut out = String::with_capacity(text.len());
    // 旧字节偏移 → 新字节偏移
    let mut map: Vec<(usize, usize)> = Vec::with_capacity(text.len() + 1);
    let mut prev_space = false;
    for (i, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if prev_space {
                // 折叠：不产出，但记录映射（指向当前位置）
                map.push((i, out.len()));
                continue;
            }
            prev_space = true;
            map.push((i, out.len()));
            out.push(' ');
        } else {
            prev_space = false;
            map.push((i, out.len()));
            out.push(ch);
        }
    }
    map.push((text.len(), out.len()));
    let remap = |b: usize| -> usize {
        // 二分找最后一个 <= b 的映射
        match map.binary_search_by_key(&b, |&(old, _)| old) {
            Ok(i) => map[i].1,
            Err(i) => {
                if i == 0 {
                    0
                } else {
                    map[i - 1].1
                }
            }
        }
    };
    let new_ranges = ranges
        .iter()
        .filter_map(|r| {
            let a = remap(r.start.min(text.len()));
            let b = remap(r.end.min(text.len()));
            (b > a).then_some(a..b)
        })
        .collect();
    (out, new_ranges)
}

fn preview_has_mode_tabs(path: &str) -> bool {    matches!(
        std::path::Path::new(path)
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "docx" | "xlsx" | "pptx" | "rtf" | "doc" | "xls" | "ppt" | "pdf"
    )
}

impl MainWindow {
    fn open_settings_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_page_at(None, window, cx)
    }

    fn open_settings_page_at(&mut self, tab: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let tab = tab.map(str::to_string).or_else(|| self.settings_pending_tab.take());
        self.cancel_path_edit(cx);
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        if self.settings_page.is_some() {
            // Already open: just switch the tab.
            if let Some(tab) = tab {
                if let Some(page) = self.settings_page.clone() {
                    let t = tab.to_string();
                    page.update(cx, |p, cx| {
                        p.tab = super::settings_window::SettingsTab::from_canonical(&t);
                        cx.notify();
                    });
                }
            }
            return;
        }
        self.pause_preview();
        self.workspace.show_actions = false;
        let session = self.session.clone();
        let tab_for_page = tab.clone();
        let page = cx.new(|cx| {
            super::settings_window::SettingsWindow::new_embedded_at(session, window, cx, tab_for_page.as_deref())
        });
        self._subscriptions.push(
            cx.subscribe_in(&page, window, |this, _, event, window, cx| {
                use super::settings_window::SettingsEvent;
                match event {
                    SettingsEvent::Return => {
                        this.settings_page = None;
                        // 全文搜索被关闭时，搜索框模式必须回到“标题”：
                        // 否则模式仍停在全文/混合，而模式切换器又已隐藏，用户无法改回。
                        if !this.session.read(cx).settings.content_enabled {
                            this.set_content_mode(ContentDefaultMode::Name, window, cx);
                        }
                        if let Some(mode) = this.settings_pending_mode.take() {
                            this.workspace_switch(mode, cx);
                        }
                        cx.notify();
                    }
                    SettingsEvent::CloseApp => {
                        if this.exit_requested {
                            cx.quit();
                        } else {
                            window.remove_window();
                        }
                    }
                    SettingsEvent::Stay => {
                        this.exit_requested = false;
                        this.settings_pending_mode = None;
                        cx.notify();
                    }
                    SettingsEvent::ServiceChanged => this.poll_status(cx),
                    SettingsEvent::ServiceReady => {
                        this.resume_search_when_connected = true;
                        this.poll_status(cx);
                    }
                }
            }),
        );
        self.settings_page = Some(page);
        cx.notify();
    }

    fn request_mode(&mut self, mode: ViewMode, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(page) = self.settings_page.clone() {
            self.settings_pending_mode = Some(mode);
            page.update(cx, |page, cx| page.request_leave(window, cx));
        } else {
            self.workspace_switch(mode, cx);
            if mode == ViewMode::Search {
                self.search.update(cx, |input, cx| input.focus(window, cx));
            } else {
                window.focus(&self.focus, cx);
            }
        }
    }

    pub fn new(session: Entity<AppSession>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // 启动时清掉外部遗留的置顶（FindX 自身不设 topmost）。
        super::chrome::ensure_not_topmost(window);
        // FINDX_TRACE_STALL=1 时记录 UI 线程被卡超过阈值的事件（默认不开销）。
        crate::ui::ui_stall::start(cx);
        cx.bind_keys(main_key_bindings());
        // The first render converges the saved backdrop (see
        // `applied_material`); that single mechanism owns DWM state.
        // Saved user shortcuts are applied on top of the factory bindings.
        let saved_bindings = session.read(cx).prefs.key_bindings.clone();
        crate::keybindings::apply(&saved_bindings, cx);

        // 全文总开关关闭时，启动即按“标题”渲染；否则占位符/模式会停留在全文。
        let initial_content_mode = {
            let s = session.read(cx);
            crate::settings_logic::effective_content_mode(
                s.settings.content_enabled,
                s.settings.content_default_mode,
            )
        };
        let initial_placeholder_mode = {
            let s = session.read(cx);
            crate::settings_logic::effective_content_mode(
                s.settings.content_enabled
                    && crate::settings_logic::content_index_searchable(&s.content_index.state),
                s.settings.content_default_mode,
            )
        };
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(initial_placeholder_mode.hint())
        });

        let widths = session
            .read(cx)
            .prefs
            .column_widths
            .unwrap_or(DEFAULT_WIDTHS);
        let widths = std::array::from_fn(|i| {
            if widths[i].is_finite() {
                widths[i].clamp(MIN_WIDTHS[i], 1600.)
            } else {
                DEFAULT_WIDTHS[i]
            }
        });
        let owner = cx.weak_entity();
        let table = cx.new(|cx| {
            TableState::new(
                ResultsTable {
                    hits: Vec::new(),
                    cut: Default::default(),
                    tags: Default::default(),
                    widths,
                    more: false,
                    content_suffix: SharedString::default(),
                    owner,
                },
                window,
                cx,
            )
            .col_movable(false)
            .col_resizable(true)
            .row_selectable(true)
            .col_selectable(false)
        });
        let browser_widths = session
            .read(cx)
            .prefs
            .browser_column_widths
            .unwrap_or(super::browser_table::DEFAULT_WIDTHS);
        let browser_widths = if session.read(cx).prefs.browser_column_widths.is_some() {
            super::browser_table::migrate_widths(
                browser_widths,
                session.read(cx).prefs.browser_column_schema,
            )
        } else {
            browser_widths
        };
        let show_onboarding = {
            let s = session.read(cx);
            s.prefs.onboarding_version < super::welcome_window::ONBOARDING_VERSION
                && !crate::installer_health::active()
                && crate::isolation::development_var_os("FINDX_NATIVE_USAGE_OPEN").is_none()
                && crate::isolation::development_var_os("FINDX_NATIVE_SKIP_ONBOARDING").is_none()
        };
        let onboarding = if show_onboarding {
            Some(cx.new(|cx| {
                super::welcome_window::WelcomeWindow::new_embedded(session.clone(), window, cx)
            }))
        } else {
            None
        };
        let mut workspace = Workspace::new(browser_widths, window, cx);
        workspace.usage_depth = session.read(cx).prefs.usage_preferred_depth.clamp(1,6);
        workspace.show_hidden = session.read(cx).prefs.browser_show_hidden;
        workspace.browser_view = session.read(cx).prefs.browser_view_mode;
        workspace.filter_recursive = session.read(cx).prefs.browser_recursive;
        let command_palette_query = cx.new(|cx| InputState::new(window, cx));
        let self_weak = cx.weak_entity();
        let tag_store_path = crate::tags::store_path();
        let tag_ui = crate::tag_ui::TagUi::load(&tag_store_path);
        let tag_name_input = cx.new(|cx| InputState::new(window, cx).placeholder("标签名称"));
        let mut this = Self {
            #[cfg(windows)]
            tray: None,
            exit_requested: false,
            table_navigation_focus: Default::default(),
            file_actions: FileActions::default(),
            self_weak,
            quicklook: false,
            quicklook_path: None,
            preview_dir_selected: None,
            quicklook_fullscreen: false,
            quicklook_view: (920., 640.),
            quicklook_window: false,
            quicklook_shared: Default::default(),
            quicklook_popup: None,
            preview_text_list: gpui_kit::ListState::new(
                0,
                gpui_kit::ListAlignment::Top,
                gpui::px(18.),
            ),
            preview_text_lines: None,
            preview_text_key: None,
            preview_zoom: 1.0,
            preview_zoom_path: None,
            archive_entry: None,
            archive_entry_gen: 0,
            archive_entry_esc_to_list: false,
            preview_pan: Default::default(),
            preview_drag: None,
            preview_view_bounds: Default::default(),
            video_slot_height: std::rc::Rc::new(std::cell::Cell::new(0.0)),
            preview_zoom_focus: cx.focus_handle(),
            archive_dir: String::new(),
            archive_expanded: std::collections::BTreeSet::new(),
            typeahead: Default::default(),
            typeahead_suggest: None,
            shelf: Default::default(),
            shelf_open: false,
            dual: None,
            organizer: None,
            speed_test: None,
            typeahead_epoch: std::time::Instant::now(),
            bulk_rename: None,
            property_gen: 0,
            property_cancel: Default::default(),
            search_selection: Default::default(),
            focus: cx.focus_handle(),
            identity_key: None,
            identity_generation: 0,
            selected_identity: None,
            identity_pending: false,
            identity_error: None,
            pending_open: None,
            run_pending: None,
            workspace,
            settings_page: None,
            onboarding: onboarding.clone(),
            settings_pending_mode: None,
            settings_pending_tab: None,
            command_palette_open: false,
            command_palette_query: command_palette_query.clone(),
            command_palette_selected: 0,
            preview_resize: None,
            actual_preview_width: PREVIEW_DEFAULT_WIDTH_PX,
            sidebar_resize: None,
            actual_sidebar_width: SIDEBAR_WIDTH_PX,
            press_row: None,
            table: table.clone(),
            page_loading: false,
            page_error: false,
            _page_task: None,
            session: session.clone(),
            applied_material: None,
            search: search.clone(),
            search_scope: None,
            global_search: None,
            type_filter: TypeFilter::All,
            time_filter: TimeFilter::All,
            tag_ui,
            tag_store_path,
            tag_name_input: tag_name_input.clone(),
            tag_editor: None,
            tag_manager_open: false,
            path_prefix: String::new(),
            size_min: String::new(),
            size_max: String::new(),
            content_mode: initial_content_mode,
            content_mode_glide_px: crate::settings_logic::content_mode_left(initial_content_mode),
            content_mode_glide_gen: 0,
            shown_placeholder_mode: initial_placeholder_mode,
            hits_all: Vec::new(),
            hits: Vec::new(),
            selected: None,
            match_total: 0,
            search_status: "就绪".into(),
            service_action_busy: false,
            resume_search_when_connected: false,
            search_gen: 0,
            search_keyboard: Default::default(),
            search_request_id: 0,
            search_session_id: 1,
            next_search_session_id: 2,
            status_gen: 0,
            status_inflight: false,
            preview_diagnostics: false,
            preview: PreviewState::empty(),
            preview_memo: std::collections::HashMap::new(),
            preview_gen: 0,
            preview_cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pdf_options: Default::default(),
            preview_options: Default::default(),
            pdf_count: 0,
            office_text_only: false,
            preview_file: session.read(cx).preview_file.clone(),
            loading: false,
            sidebar_force: None,
            preview_force: None,
            preview_snippet: String::new(),
            snippet_window: 0,
            snippet_total: 0,
            snippet_list: Vec::new(),
            snippet_list_open: false,
            snippet_list_loading: false,
            full_text: String::new(),
            full_spans: Vec::new(),
            full_total: 0,
            full_truncated: false,
            match_list_h: 220.0,
            split_drag: None,
            docx_doc: None,
            docx_list: gpui_kit::ListState::new(
                0,
                gpui_kit::ListAlignment::Top,
                gpui::px(600.),
            ),
            docx_hits: Vec::new(),
            docx_gen: 0,
            hit_scroll: gpui_kit::ScrollHandle::new(),
            text_arc: std::sync::Arc::new(String::new()),
            text_lines: std::sync::Arc::new(Vec::new()),
            text_spans: std::sync::Arc::new(Vec::new()),
            text_content_w: 0.0,
            text_scroll: gpui_kit::UniformListScrollHandle::new(),
            text_hscroll: gpui_kit::ScrollHandle::new(),
            auto_first_pending: false,
            model_gen: 0,
            list_rows: std::rc::Rc::new(Vec::new()),
            list_hits: 0,
            list_collapsed: std::collections::BTreeSet::new(),
            list_groups: std::rc::Rc::new(Vec::new()),
            list_vscroll: gpui_kit::UniformListScrollHandle::new(),
            docx_focus: None,
            docx_avg_h: 40.0,
            docx_hint_restored: false,
            md_doc: None,
            md_list: gpui_kit::ListState::new(
                0,
                gpui_kit::ListAlignment::Top,
                gpui::px(42.),
            ),
            md_avg_h: 42.0,
            md_hint_restored: false,
            md_hits: Vec::new(),
            sheet_book: None,
            deck: None,
            deck_hits: Vec::new(),
            deck_scroll: gpui_kit::UniformListScrollHandle::new(),
            sheet_scroll: gpui_kit::UniformListScrollHandle::new(),
            sheet_hscroll: gpui_kit::ScrollHandle::new(),
            sheet_selected: None,
            sheet_scroll_to: None,
            sheet_hx_seen: 0.0,
            system_preview: false,
            content_loading: false,
            pdf_hit_pages: None,
            pdf_jump_pending: None,
            pdf_scroll: gpui_kit::ScrollHandle::new(),
            pdf_scroll_to: None,
            search_match_case: false,
            search_sort_spec: None,
            search_exact: false,
            search_wildcard: false,
            search_or: false,
            preview_snippet_view: false,
            preview_snippet_lock: false,
            last_content_width: 1100.0,
            table_viewport_width: 1100.0,
            last_diag: String::new(),
            key_traces: Vec::new(),
            selection_resets: Vec::new(),
            _subscriptions: Vec::new(),
            _search_task: None,
            _status_task: None,
            _preview_task: None,
            _media_play_task: None,
            #[cfg(windows)]
            audio: None,
            #[cfg(windows)]
            video: None,
            video_fullscreen: false,
            video_os_fullscreen: false,
        };

        this.apply_property_columns_to_tables(cx);
        if let Some(page) = onboarding {
            this._subscriptions.push(cx.subscribe_in(
                &page,
                window,
                |this, _, _: &super::welcome_window::WelcomeEvent, _window, cx| {
                    this.onboarding = None;
                    cx.notify();
                },
            ));
        }
        // Observe resolved keystrokes too: Tab can be consumed by SDK actions
        // before raw capture_key_down handlers are called. Never consume input.
        let owner_window = window.window_handle();
        this._subscriptions
            .push(cx.observe_keystrokes(move |this, event, window, cx| {
                if window.window_handle() == owner_window
                    && this.table_navigation_focus.keystroke(&event.keystroke)
                {
                    cx.notify();
                }
            }));
        // Complete a splitter drag if activation is lost; do not retain a
        // captured pointer/resize state when the user switches applications.
        this._subscriptions
            .push(cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() {
                    this.finish_preview_resize(window, cx);
                    this.finish_sidebar_resize(window, cx);
                    this.reset_side_buttons();
                    this.dismiss_usage_facts();
                    cx.notify();
                }
            }));
        this.subscribe_search_input(search.clone(), window, cx);
        this._subscriptions
            .push(cx.observe(&session, |this, _, cx| {
                cx.notify();
                let _ = this;
            }));

        this.subscribe_results_table(table.clone(), cx);
        let palette_q = command_palette_query.clone();
        this._subscriptions.push(cx.subscribe_in(&palette_q, window, |this, _, ev, window, cx| {
            match ev {
                gpui_kit::component::input::InputEvent::Change => {
                    this.command_palette_selected = 0;
                    cx.notify();
                }
                gpui_kit::component::input::InputEvent::PressEnter { .. } => {
                    this.run_command_palette_selected(window, cx);
                }
                _ => {}
            }
        }));
        let tag_name = tag_name_input.clone();
        this._subscriptions
            .push(cx.subscribe(&tag_name, |this, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.submit_tag_editor(cx);
                }
            }));
        let session_for_appearance = session.clone();
        this._subscriptions
            .push(window.observe_window_appearance(move |window, cx| {
                let dark = matches!(
                    window.appearance(),
                    WindowAppearance::Dark | WindowAppearance::VibrantDark
                );
                session_for_appearance.update(cx, |s, cx| {
                    s.system_dark = dark;
                    if s.preview_theme
                        .map(|(_, pref)| pref)
                        .unwrap_or(s.prefs.theme)
                        == crate::settings_logic::UiThemePref::System
                    {
                        s.apply_theme(cx);
                        cx.refresh_windows();
                    }
                    cx.notify();
                });
            }));
        let closing = cx.entity();
        window.on_window_should_close(cx, move |window, cx| {
            closing.update(cx, |this, cx| {
                this.persist_workspace_resume(cx);
                // Hiding is not shutdown: retain active work and unsaved settings.
                #[cfg(windows)]
                if let Some(tray) = this.tray.as_ref().filter(|t| t.ready()) {
                    tray.hide();
                    return false;
                }
                if this.cancel_active_batch_before_close(cx) {
                    return false;
                }
                if let Some(settings) = this.settings_page.clone() {
                    settings.update(cx, |page, cx| page.request_app_close(window, cx))
                } else {
                    true
                }
            })
        });
        // Background PPTX image decodes bump a generation; repaint the
        // preview when new images are ready instead of blocking the scroll.
        // Shell 结果行缩略图共用同一轮询：generation 变化时刷新表格。
        cx.spawn(async move |this, cx| {
            let mut seen_img = crate::ui::async_image::ready_gen();
            let mut seen_thumb = super::shell_thumb::ready_gen();
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let now_img = crate::ui::async_image::ready_gen();
                let now_thumb = super::shell_thumb::ready_gen();
                if now_img != seen_img || now_thumb != seen_thumb {
                    let img_changed = now_img != seen_img;
                    let thumb_changed = now_thumb != seen_thumb;
                    seen_img = now_img;
                    seen_thumb = now_thumb;
                    let _ = this.update(cx, |this, cx| {
                        if img_changed && (this.deck.is_some() || this.docx_doc.is_some()) {
                            cx.notify();
                        }
                        if thumb_changed {
                            this.table.update(cx, |t, cx| t.refresh(cx));
                            this.workspace.table.update(cx, |t, cx| t.refresh(cx));
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();

        #[cfg(windows)]
        {
            let title = if this.session.read(cx).official_product {
                "FindX"
            } else {
                "FindX — isolated native candidate"
            };
            this.tray = crate::native_tray::Tray::new(window, title);
            if this.tray.is_some() {
                let handle = window.window_handle();
                cx.spawn(async move |this,cx| {
                    loop {
                        cx.background_executor().timer(Duration::from_millis(100)).await;
                        let Ok(event)=this.update(cx,|this,_|this.tray.as_ref().and_then(|t|t.event())) else {break};
                        if let Some(event)=event {
                            let _=handle.update(cx,|_,window,cx|{
                                let _=this.update(cx,|this,cx|match event {
                                    crate::native_tray::Event::Show=>{if let Some(t)=&this.tray{t.show();}window.activate_window();},
                                    crate::native_tray::Event::Exit=>{
                                        // A hidden window must reveal cancellation/unsaved prompts.
                                        if let Some(t)=&this.tray{t.show();}window.activate_window();
                                        if this.cancel_active_batch_before_close(cx){return;}
                                        if this.session.read(cx).settings_window.is_some(){
                                            if let Some(t)=&this.tray{t.show();}
                                            this.transient_file_notice("请先关闭独立设置窗口，再退出 FindX；索引服务不受影响".into(),cx);return;
                                        }
                                        this.exit_requested=true;
                                        if let Some(page)=this.settings_page.clone(){
                                            if !page.update(cx,|page,cx|page.request_app_close(window,cx)){return;}
                                        }
                                        cx.quit();
                                    }
                                });
                            });
                        }
                    }
                }).detach();
            }
        }
        this.init_workspace(window, cx);
        cx.defer_in(window,|this,window,cx|this.restore_workspace_resume(window,cx));
        if let Some(path) = crate::isolation::isolated_usage_open_path(
            this.session.read(cx).live,
            crate::isolation::development_var_os("FINDX_NATIVE_USAGE_OPEN")
                .map(std::path::PathBuf::from)
                .as_deref(),
        ) {
            this.workspace_navigate(path, ViewMode::Usage, None, true, cx);
            if crate::isolation::development_var_os("FINDX_NATIVE_USAGE_INDEXED").is_none() {
                this.start_workspace_scan(true, cx);
            }
        }
        // Read-only live startup route; never enables a filesystem scan.
        if this.session.read(cx).live {
            if let Some(path) = crate::isolation::development_var_os("FINDX_NATIVE_LIVE_DIRECTORY_PATH") {
                this.workspace_navigate(
                    std::path::PathBuf::from(path),
                    ViewMode::Directory,
                    None,
                    true,
                    cx,
                );
            }
            if let Some(path) = crate::isolation::development_var_os("FINDX_NATIVE_LIVE_USAGE_PATH") {
                this.workspace_navigate(
                    std::path::PathBuf::from(path),
                    ViewMode::Usage,
                    None,
                    true,
                    cx,
                );
            }
        }
        // Establish a keyboard route on a freshly opened window, before any
        // pointer click. Otherwise even Ctrl-F has no FindXMain focus context.
        if this.workspace.mode == ViewMode::Search && this.preview_file.is_none() {
            window.focus(&this.search.read(cx).focus_handle(cx), cx);
        } else {
            window.focus(&this.focus, cx);
        }
        this.schedule_status_poll(cx);
        if this.preview_file.is_some() {
            this.request_preview(cx, true);
        }
        this
    }

    fn subscribe_search_input(
        &mut self,
        input: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, input, event, window, cx| {
                if input.entity_id() != this.search.entity_id() {
                    return;
                }
                if let InputEvent::Change = event {
                    this.schedule_search(window, cx);
                }
            },
        ));
    }
    fn subscribe_results_table(
        &mut self,
        table: Entity<TableState<ResultsTable>>,
        cx: &mut Context<Self>,
    ) {
        self._subscriptions
            .push(cx.subscribe(&table, |this, table, event: &TableEvent, cx| {
                if table.entity_id() != this.table.entity_id() {
                    return;
                }
                match event {
                    TableEvent::SelectRow(ix) => this.table_selected_event(true, *ix, cx),
                    TableEvent::DoubleClickedRow(ix) => {
                        this.set_selected(Some(*ix), cx);
                        this.open_selected(cx);
                    }
                    TableEvent::ColumnWidthsChanged(widths) if widths.len() == 4 => {
                        let widths =
                            std::array::from_fn(|i| widths[i].as_f32().clamp(MIN_WIDTHS[i], 1600.));
                        this.session.update(cx, |s, cx| {
                            s.prefs.column_widths = Some(widths);
                            s.prefs.search_fit_columns = false;
                            crate::session::persist_prefs(s.prefs.clone(), cx);
                        });
                        // Keep delegate widths current so a later header refresh cannot undo a drag.
                        this.table
                            .update(cx, |t, _| t.delegate_mut().widths = widths);
                    }
                    _ => {}
                }
            }));
    }

    pub(super) fn search_empty_message(&self, cx: &App) -> String {
        if self.service_down(cx) {
            return "索引服务未运行".into();
        }
        crate::search_logic::empty_result_label(
            !self.current_query(cx).trim().is_empty(),
            self.loading,
            self.search_status.as_ref(),
        )
        .into()
    }

    pub(super) fn service_down(&self, cx: &App) -> bool {
        if self.loading || !self.hits.is_empty() {
            return false;
        }
        let session = self.session.read(cx);
        !session.connected
            && session
                .last_error
                .as_deref()
                .is_some_and(status_logic::is_service_not_listening)
    }

    pub(super) fn render_service_down(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        let official = self.session.read(cx).official_product;
        let busy = self.service_action_busy;
        v_flex()
            .absolute()
            .inset_0()
            .bg(tokens.bg)
            .items_center()
            .justify_center()
            .p_6()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(360.))
                    .items_center()
                    .gap_2()
                    .child(div().text_base().text_center().child("索引服务未运行"))
                    .child(
                        div()
                            .text_sm()
                            .text_center()
                            .whitespace_normal()
                            .text_color(tokens.text_secondary)
                            .child(if official {
                                "启动后台索引服务后即可开始搜索。"
                            } else {
                                "请先启动已有的索引服务，再重新搜索。"
                            }),
                    )
                    .when(official, |view| {
                        view.child(
                            Button::new("search-start-service")
                                .primary()
                                .w(px(128.))
                                .h(px(32.))
                                .label("启动服务")
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| this.start_official_service(cx))),
                        )
                    })
                    .child(
                        div()
                            .h(px(20.))
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(if busy { "正在启动服务" } else { "" }),
                    ),
            )
    }

    fn start_official_service(&mut self, cx: &mut Context<Self>) {
        if self.service_action_busy || !self.session.read(cx).official_product {
            return;
        }
        self.service_action_busy = true;
        self.resume_search_when_connected = true;
        self.search_status = "服务未运行".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async { crate::service_control::start_official() })
                .await;
            this.update(cx, |this, cx| {
                this.service_action_busy = false;
                match result {
                    Ok(_) => this.poll_status(cx),
                    Err(error) => {
                        this.resume_search_when_connected = false;
                        this.search_status = "服务未运行".into();
                        this.session.update(cx, |session, _| {
                            session.last_error = Some(error);
                        });
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
    fn current_query(&self, cx: &App) -> String {
        let raw = self.search.read(cx).value().to_string();
        let raw = search_logic::apply_content_mode(&raw, self.effective_content_mode(cx));
        search_logic::build_full_query(
            &raw,
            self.type_filter,
            self.time_filter,
            search_logic::today_local(),
            &self.path_prefix,
            &self.size_min,
            &self.size_max,
        )
    }

    /// 设置总开关关时恒为文件名（搜索框模式按钮同步隐藏）。
    fn effective_content_mode(&self, cx: &App) -> ContentDefaultMode {
        let s = self.session.read(cx);
        crate::settings_logic::effective_content_mode(
            s.settings.content_enabled
                && crate::settings_logic::content_index_searchable(&s.content_index.state),
            self.content_mode,
        )
    }

    /// 含 `content:` 且索引未就绪时的状态栏后缀（慢速逐文件提示）。
    /// 就绪/旧服务（状态未知）返回空串。
    fn content_slow_hint(sent_query: &str, content_state: &str) -> &'static str {
        if !sent_query.to_ascii_lowercase().contains("content:") {
            return "";
        }
        match content_state {
            s if s == findx2_ipc::content_state::MISSING => "（全文索引未建，走慢速逐文件）",
            s if s == findx2_ipc::content_state::BUILDING => "（全文索引构建中，结果可能不全）",
            s if s == findx2_ipc::content_state::STALE => "（全文索引过期，建议重建；走慢速）",
            s if s == findx2_ipc::content_state::FAILED => "（全文索引失败，走慢速）",
            _ => "",
        }
    }

    fn set_content_mode(
        &mut self,
        m: ContentDefaultMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.content_mode == m {
            return;
        }
        let from = self.content_mode_glide_px;
        self.content_mode = m;
        self.animate_content_glide(cx, from, crate::settings_logic::content_mode_left(m));
        self.schedule_search(window, cx);
        // 占位提示跟随检索模式（全文顺带提示拼音）。
        let hint: SharedString = m.hint().into();
        self.shown_placeholder_mode = m;
        self.search.update(cx, |input, cx| {
            input.set_placeholder(hint, window, cx);
        });
        cx.notify();
    }

    /// 滑块逐帧滑动：确定性重绘，不依赖声明式动画排期。
    /// 快速连点时只有最新一代跑完，旧任务中途认输。
    fn animate_content_glide(&mut self, cx: &mut Context<Self>, from: f32, to: f32) {
        self.content_mode_glide_gen = self.content_mode_glide_gen.wrapping_add(1);
        let round = self.content_mode_glide_gen;
        cx.spawn(async move |this, cx| {
            let t0 = std::time::Instant::now();
            let total = std::time::Duration::from_millis(
                crate::settings_logic::CONTENT_MODE_GLIDE_MS,
            );
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(16))
                    .await;
                let t = (t0.elapsed().as_secs_f32() / total.as_secs_f32()).min(1.0);
                let eased = crate::ui::motion::ease_in_out_cubic(t);
                let cont = this
                    .update(cx, |this, cx| {
                        if this.content_mode_glide_gen != round {
                            return false;
                        }
                        this.content_mode_glide_px = from + (to - from) * eased;
                        cx.notify();
                        t < 1.0
                    })
                    .unwrap_or(false);
                if !cont {
                    break;
                }
            }
        })
        .detach();
    }

    fn schedule_search(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Search {
            self.workspace_switch(ViewMode::Search, cx);
        }
        self.search_gen = self.search_gen.wrapping_add(1);
        self.search_keyboard.invalidate();
        self.selected = None;
        self.search_selection.clear();
        self.freeze_preview();
        let generation = self.search_gen;
        self._search_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            this.update(cx, |this, cx| {
                if this.search_gen == generation {
                    this.run_search(cx);
                }
            })
            .ok();
        }));
    }

    /// 把搜索选项拼进查询串（只用于发请求；输入框显示不变）。
    /// 修饰符必须前置：混合模式是 `raw | content:raw`，后缀会被挂到 OR 右支，
    /// 主查询的 sort/case 仍是默认，表头看起来点了却毫无效果。
    fn effective_query(&self, cx: &mut Context<Self>) -> String {
        let mut q = self.current_query(cx);
        if q.trim().is_empty() {
            return q;
        }
        // 表头排序覆盖查询串里手写的 sort:，避免叠双重。
        if self.search_sort_spec.is_some() {
            q = crate::search_logic::strip_sort_tokens(&q);
        }
        let mut prefix = String::new();
        if self.search_match_case {
            prefix.push_str("case:1 ");
        }
        if self.search_exact {
            prefix.push_str("exact:1 ");
        } else if self.search_or {
            prefix.push_str("or:1 ");
        }
        if !self.search_wildcard {
            prefix.push_str("glob:0 ");
        }
        if let Some((col, desc)) = self.search_sort_spec {
            if let Some(token) = crate::search_logic::search_sort_token(col, desc) {
                prefix.push_str(token);
                prefix.push(' ');
            }
        }
        if prefix.is_empty() {
            q
        } else {
            format!("{prefix}{q}")
        }
    }

    /// 搜索结果表头当前排序（供 ResultsTable 画箭头）。
    pub(in crate::ui) fn search_sort_spec(&self) -> Option<(usize, bool)> {
        self.search_sort_spec
    }

    /// 搜索页点列头：升序 → 降序 → 默认；立刻重发查询（不走输入防抖）。
    /// 排序交给引擎 `sort:`（search_paged/sort_top_k），GUI 只注入修饰符。
    pub(crate) fn apply_search_sort(
        &mut self,
        col: usize,
        sort: gpui_kit::component::table::ColumnSort,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.mode != ViewMode::Search {
            return;
        }
        if crate::search_logic::search_sort_token(col, false).is_none()
            && !matches!(sort, gpui_kit::component::table::ColumnSort::Default)
        {
            return;
        }
        self.search_sort_spec = match sort {
            gpui_kit::component::table::ColumnSort::Ascending => Some((col, false)),
            gpui_kit::component::table::ColumnSort::Descending => Some((col, true)),
            gpui_kit::component::table::ColumnSort::Default => None,
        };
        if self.current_query(cx).trim().is_empty() {
            self.sync_table(false, cx);
            cx.notify();
            return;
        }
        self.run_search(cx);
    }

    fn run_search(&mut self, cx: &mut Context<Self>) {
        let query = self.effective_query(cx);
        if query.trim().is_empty() {
            self.record_reset("查询变空");
            self.hits_all.clear();
            self.hits.clear();
            self.match_total = 0;
            self.search_selection.clear();
            self.selected = None;
            self.loading = false;
            self.search_keyboard.invalidate();
            self.search_status = "就绪".into();
            // 清空也取消在飞搜索（服务端立刻停扫；无在飞则幂等无操作）。
            // 此前清空后旧扫描继续烧 CPU 且其回包只能靠代检查丢弃。
            let rid = self.search_request_id;
            if rid > 0 {
                let (endpoint, ipc) = self
                    .session
                    .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
                ipc.cancel_search(endpoint, rid);
            }
            self.request_preview(cx, true);
            self.sync_table(true, cx);
            cx.notify();
            return;
        }
        self.page_loading = false;
        self.page_error = false;
        self._page_task = None;
        // Retain published rows and scroll geometry until this generation completes.
        self.record_reset("重新查询");
        self.search_selection.clear();
        self.selected = None;
        self.freeze_preview();
        self.loading = true;
        self.search_status = "搜索中…".into();
        // 新查询覆盖旧的操作反馈（陈旧的位置/身份警告不再 relevant）。
        self.file_actions.summary.clear();
        let old_generation = self.search_gen;
        self.search_gen = self.search_gen.wrapping_add(1);
        let generation = self.search_gen;
        self.search_keyboard
            .begin(old_generation, generation, &query);
        let (endpoint, pinyin, pinyin_initials, pinyin_full, limit, mix_limit, content_state, ipc) =
            self.session.read_with(cx, |s, _| {
                (
                    s.endpoint.clone(),
                    s.settings.pinyin_default,
                    s.settings.content_pinyin_initials,
                    s.settings.content_pinyin_full,
                    s.settings.search_limit.max(1).min(PAGE_SIZE as u32) as usize,
                    s.settings.content_mix_limit,
                    s.content_index.state.clone(),
                    s.ipc.clone(),
                )
            });
        // PAGE_SIZE is the first-page fetch; search_limit is the ceiling shown in status.
        // 全文/混合模式再按“混合模式内容上限”截断单次取回（防 TopDocs 爆炸）。
        let mode = self.effective_content_mode(cx);
        let fetch = if mode == ContentDefaultMode::Name {
            PAGE_SIZE.min(limit.max(1))
        } else {
            PAGE_SIZE
                .min(limit.max(1))
                .min(mix_limit.max(1) as usize)
        };
        let slow_hint = Self::content_slow_hint(&query, &content_state);
        // P0-1/P0-2：每次击键搜索 request_id +1，会话按输入框固定；
        // 先取消在飞的上一查询（fire-and-forget，service 幂等），防堆积。
        self.search_request_id = self.search_request_id.wrapping_add(1).max(1);
        let rid = self.search_request_id;
        let sid = self.search_session_id;
        if rid > 1 {
            ipc.cancel_search(endpoint.clone(), rid - 1);
        }
        let rx = ipc.search_tracked(
            endpoint,
            query,
            pinyin,
            pinyin_initials,
            pinyin_full,
            fetch,
            0,
            rid,
            sid,
        );
        self._search_task = Some(cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            this.update(cx, |this, cx| {
                if this.search_gen != generation {
                    return;
                }
                // P0-1：过期回包 / 取消确认一律静默丢弃（不清空旧结果、不弹错）。
                match &result {
                    Ok(out)
                        if crate::ipc::is_stale_response(out.request_id, this.search_request_id) =>
                    {
                        return
                    }
                    // 能走到这里说明本代仍是最新（顶部 gen 检查已过）却收到取消确认：
                    // 没有更新查询在途的迹象，立即收掉 loading，状态栏不得永远
                    //「搜索中…」（实测「搜不了」的即时自愈；兜底看门狗在 run_search）。
                    Err(e) if crate::ipc::is_cancelled_err(e) => {
                        this.loading = false;
                        this.search_status = "查询已取消".into();
                        cx.notify();
                        return;
                    }
                    _ => {}
                }
                this.loading = false;
                let mut pending_key = None;
                match result {
                    Ok(out) => {
                        pending_key = this.search_keyboard.publish(generation);
                        this.hits_all = out
                            .hits
                            .into_iter()
                            .map(|mut hit| {
                                hit.path = workspace::display_path(std::path::Path::new(&hit.path));
                                hit
                            })
                            .collect();

                        this.apply_search_tag_filter(cx);
                        this.refresh_list_cache(cx);
                        this.match_total = out.total;
                        let shown = this.hits.len();
                        let total = out.total as usize;
                        let head = if total == 0 {
                            "无匹配".to_string()
                        } else if shown >= total {
                            format!("匹配 {total} 条")
                        } else {
                            format!("匹配 {total} 条，已显示 {shown} 条")
                        };
                        this.search_status = if out.elapsed_ms > 0 {
                            format!("{head}，{} ms{slow_hint}", out.elapsed_ms).into()
                        } else {
                            format!("{head}{slow_hint}").into()
                        };
                    }
                    Err(err) => {
                        // 诊断：搜索失败必须留痕（突发连击下偶发 Error 却无服务端记录，
                        // stderr 是定位 connect/超时/通道三类错误的唯一现场）。
                        eprintln!("[findx-gui] search failed gen={} rid={} err={}", generation, this.search_request_id, err.as_str());
                        this.search_keyboard.invalidate();
                        this.hits_all.clear();
                        this.hits.clear();
                        this.match_total = 0;
                        this.record_reset("查询失败");
                        this.search_selection.clear();
                        this.selected = None;
                        this.search_status = if status_logic::is_service_not_listening(&err) {
                            "服务未运行".into()
                        } else {
                            "搜索失败".into()
                        };
                        this.session.update(cx, |session, _| {
                            session.engine_footer.observe(&Err(err.clone()));
                            session.connected = false;
                            session.last_error = Some(err.clone());
                            session.index_status = status_logic::disconnected_status(&err);
                        });
                        this.request_preview(cx, true);
                    }
                }
                this.search_selection.clear();
                this.selected = None;
                this.sync_table(true, cx);
                if pending_key.is_none() { this.request_preview(cx, true); }
                if let Some(intent) = pending_key {
                    let handle = this.native_window_handle();
                    let owner = cx.weak_entity();
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ = owner.update(cx, |this, cx| {
                                if this.search_gen == generation
                                    && this.search_keyboard.ready(generation)
                                {
                                    this.apply_search_key(intent, window, cx);
                                    // Lost focus / new IME composition may reject the queued key.
                                    // Then publish the legitimate no-selection preview, not old data forever.
                                    if this.selected.is_none() { this.request_preview(cx, true); }
                                }
                            });
                        });
                    });
                }
                cx.notify();
            })
            .ok();
        }));
        // 看门狗（P0-1 兜底）：取消/过期分支不回写状态，响应若因竞态彻底未达
        //（连接消失、任务替换、服务端无响应），loading 会永远挂 true——本次
        //「搜不了」的实测形态。16s（> IPC 15s 超时）后按代收口；正常路径
        // 早已清掉 loading，看门狗无事可做。
        let wd_gen = generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(16))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.search_gen == wd_gen && this.loading {
                    this.loading = false;
                    this.search_status = "搜索响应超时（已自动收口）；请重试".into();
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn sync_table(&mut self, reset: bool, cx: &mut Context<Self>) {
        let hits = self.hits.clone();
        let tag_rows = self.tag_row_map(self.hits.iter().map(|h| h.path.as_str()));
        let more = hits.len() < self.match_total as usize && !self.page_loading && !self.page_error;
        // 全文/混合模式名称列头加低调后缀（搜索框模式键的列表侧呼应）。
        let content_suffix: SharedString = {
            let enabled = self.session.read(cx).settings.content_enabled;
            if !enabled {
                "".into()
            } else {
                match self.effective_content_mode(cx) {
                    ContentDefaultMode::Content => "·全文".into(),
                    ContentDefaultMode::Mix => "·混合".into(),
                    ContentDefaultMode::Name => "".into(),
                }
            }
        };
        self.table.update(cx, |table, cx| {
            table.delegate_mut().hits = hits;
            table.delegate_mut().tags = tag_rows;
            table.delegate_mut().more = more;
            table.delegate_mut().content_suffix = content_suffix;
            if reset {
                table.clear_selection(cx);
                table.scroll_to_row(0, cx);
                table.scroll_to_col(0, cx);
            }
            cx.notify();
        });
        let paths: Vec<String> = self.hits.iter().map(|h| h.path.clone()).collect();
        self.resolve_tag_keys(paths, cx);
    }

    pub(super) fn load_next_page(&mut self, cx: &mut Context<Self>) {
        if self.loading
            || self.page_loading
            || self.page_error
            || self.hits_all.len() >= self.match_total as usize
        {
            return;
        }
        self.page_loading = true;
        self.sync_table(false, cx);
        let generation = self.search_gen;
        let offset = self.hits_all.len();
        // 翻页必须与首屏同一套 effective_query（含表头 sort: / case: 等）。
        let query = self.effective_query(cx);
        let (endpoint, pinyin, pinyin_initials, pinyin_full, mix_limit, content_state, ipc) =
            self.session.read_with(cx, |s, _| {
                (
                    s.endpoint.clone(),
                    s.settings.pinyin_default,
                    s.settings.content_pinyin_initials,
                    s.settings.content_pinyin_full,
                    s.settings.content_mix_limit,
                    s.content_index.state.clone(),
                    s.ipc.clone(),
                )
            });
        let fetch = if self.effective_content_mode(cx) == ContentDefaultMode::Name {
            PAGE_SIZE
        } else {
            PAGE_SIZE.min(mix_limit.max(1) as usize)
        };
        let slow_hint = Self::content_slow_hint(&query, &content_state);
        // 翻页沿用当前 request_id/session_id（不自增、不取消；回包照样验旧丢弃）。
        let rid = self.search_request_id;
        let sid = self.search_session_id;
        let rx = ipc.search_tracked(
            endpoint,
            query,
            pinyin,
            pinyin_initials,
            pinyin_full,
            fetch,
            offset,
            rid,
            sid,
        );
        self._page_task = Some(cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != generation || this.hits_all.len() != offset {
                    return;
                }
                // P0-1：翻页回包同样过期/取消丢弃（不置 page_error，避免误报）。
                match &result {
                    Ok(out)
                        if crate::ipc::is_stale_response(out.request_id, this.search_request_id) =>
                    {
                        return
                    }
                    Err(e) if crate::ipc::is_cancelled_err(e) => return,
                    _ => {}
                }
                this.page_loading = false;
                match result {
                    Ok(out) => {
                        if out.hits.is_empty() {
                            this.match_total = this.hits_all.len() as u32;
                        } else {
                            this.hits_all.extend(out.hits.into_iter().map(|mut hit| {
                                hit.path = workspace::display_path(std::path::Path::new(&hit.path));
                                hit
                            }));
                            this.match_total = out.total;

                            this.apply_search_tag_filter(cx);
                        }
                        this.search_status = format!(
                            "匹配 {} 条，已加载 {} 条{slow_hint}",
                            this.match_total,
                            this.hits_all.len()
                        )
                        .into();
                    }
                    Err(err) => {
                        this.page_error = true;
                        this.search_status = if status_logic::is_service_not_listening(&err) {
                            "服务未运行".into()
                        } else {
                            "加载下一页失败，请重新搜索".into()
                        };
                    }
                }
                this.sync_table(false, cx);
                cx.notify();
            });
        }));
    }

    fn schedule_status_poll(&mut self, cx: &mut Context<Self>) {
        self.poll_status(cx);
        self._status_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                if this.update(cx, |this, cx| this.poll_status(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    fn poll_status(&mut self, cx: &mut Context<Self>) {
        // At most one status request. Otherwise the 2s timer can continually
        // supersede a 5s timeout and leave a genuinely offline engine "online".
        if self.status_inflight {
            return;
        }
        self.status_inflight = true;
        self.status_gen = self.status_gen.wrapping_add(1);
        let generation = self.status_gen;
        let (endpoint, ipc, backfill) = self.session.read_with(cx, |s, _| {
            (
                s.endpoint.clone(),
                s.ipc.clone(),
                if s.live {
                    true
                } else {
                    s.settings.enable_metadata_backfill
                },
            )
        });
        self.session
            .update(cx, |s, _| s.engine_footer.set_source(&endpoint));
        let rx = ipc.status(endpoint.clone());
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            this.update(cx, |this, cx| {
                if this.status_gen != generation {
                    return;
                }
                this.status_inflight = false;
                if this.session.read(cx).endpoint != endpoint {
                    return;
                }
                let resume = this.resume_search_when_connected;
                let mut connected_now = false;
                let effective_before = this.effective_content_mode(cx);
                this.session.update(cx, |session, cx| {
                    session.engine_footer.observe(&result);
                    session.connected = session.engine_footer.connected;
                    match result {
                        Ok(resp) => {
                            session.status_raw = serde_json::to_string_pretty(&resp)
                                .unwrap_or_else(|e| e.to_string());
                            session.status_checked = search_logic::format_time(
                                std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_secs(),
                            );
                            session.last_error = None;
                            connected_now = true;
                            session.index_status = status_logic::apply_status(
                                Some(&session.index_status),
                                &resp,
                                backfill,
                            );
                            // 全文索引快照：设置页全文 tab 直接读这里。
                            if let findx2_ipc::IpcResponse::StatusResult {
                                content_state,
                                content_docs,
                                content_bytes,
                                content_scanned,
                                content_extracted,
                                content_skipped,
                                content_failed,
                                content_error,
                                content_detail,
                                content_entry_total,
                                content_dir,
                                content_aux_ini_docs,
                                content_aux_ini_bytes,
                                content_aux_full_docs,
                                content_aux_full_bytes,
                                ocr_enabled,
                                ocr_state,
                                ocr_detail,
                                ocr_progress,
                                ocr_bytes,
                                ocr_total,
                                ocr_version,
                                archive_enabled,
                                archive_state,
                                archive_docs,
                                archive_archives,
                                archive_failed,
                                archive_detail,
                                archive_error,
                                ..
                            } = &resp
                            {
                                session.content_index = crate::session::ContentIndexStatus {
                                    state: content_state.clone(),
                                    detail: content_detail.clone(),
                                    docs: *content_docs,
                                    bytes: *content_bytes,
                                    entry_total: *content_entry_total,
                                    scanned: *content_scanned,
                                    extracted: *content_extracted,
                                    skipped: *content_skipped,
                                    failed: *content_failed,
                                    error: content_error.clone(),
                                    dir: content_dir.clone(),
                                    aux_ini_docs: *content_aux_ini_docs,
                                    aux_ini_bytes: *content_aux_ini_bytes,
                                    aux_full_docs: *content_aux_full_docs,
                                    aux_full_bytes: *content_aux_full_bytes,
                                    ocr_enabled: *ocr_enabled,
                                    ocr_state: ocr_state.clone(),
                                    ocr_detail: ocr_detail.clone(),
                                    ocr_progress: *ocr_progress,
                                    ocr_bytes: *ocr_bytes,
                                    ocr_total: *ocr_total,
                                    ocr_version: ocr_version.clone(),
                                    archive_enabled: *archive_enabled,
                                    archive_state: archive_state.clone(),
                                    archive_docs: *archive_docs,
                                    archive_archives: *archive_archives,
                                    archive_failed: *archive_failed,
                                    archive_detail: archive_detail.clone(),
                                    archive_error: archive_error.clone(),
                                };
                                // 服务状态是 OCR 的唯一真相：off/ready/error 时同步开关；
                                // installing 期间保留用户的“开”，避免进度条中途回弹。
                                if matches!(ocr_state.as_str(), "off" | "ready" | "error") {
                                    session.settings.content_ocr_enabled = *ocr_enabled;
                                }
                                if matches!(archive_state.as_str(), "off" | "ready" | "failed") {
                                    session.settings.archive_enabled = *archive_enabled;
                                }
                            }
                        }
                        Err(err) => {
                            session.connected = false;
                            session.last_error = Some(err.clone());
                            session.index_status = status_logic::disconnected_status(&err);
                            // 服务掉线（崩溃/被停）：构建态必须显式变“中断”，
                            // 否则设置页会永远停在崩溃那一刻的百分比。
                            if session.content_index.state
                                == findx2_ipc::content_state::BUILDING
                            {
                                session.content_index.state =
                                    findx2_ipc::content_state::FAILED.to_string();
                                session.content_index.detail =
                                    "服务已停止，构建中断；再次重建会从断点继续".into();
                            }
                        }
                    }
                    cx.notify();
                });
                if effective_before != this.effective_content_mode(cx)
                    && !this.current_query(cx).trim().is_empty()
                {
                    this.run_search(cx);
                }
                if connected_now && resume {
                    this.resume_search_when_connected = false;
                    if !this.current_query(cx).trim().is_empty() {
                        this.run_search(cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn record_reset(&mut self, reason: &str) {
        self.selection_resets.push(format!(
            "{reason}@{}",
            self.selected
                .map(|i| i.to_string())
                .unwrap_or_else(|| "null".into())
        ));
        if self.selection_resets.len() > 8 {
            let drop = self.selection_resets.len() - 8;
            self.selection_resets.drain(0..drop);
        }
    }

    fn record_key(&mut self, key: &str, decision: &str, after: Option<usize>) {
        self.key_traces.push(format!(
            "keydown key={key} composing=false decision={decision} before={} after={} n={}",
            self.selected
                .map(|i| i.to_string())
                .unwrap_or_else(|| "null".into()),
            after
                .map(|i| i.to_string())
                .unwrap_or_else(|| "null".into()),
            self.hits.len()
        ));
        if self.key_traces.len() > 20 {
            let drop = self.key_traces.len() - 20;
            self.key_traces.drain(0..drop);
        }
    }

    /// 切换文件时清空上一个文件的预览模型与命中列表。
    /// 不清会让「上一个文件」的 sheet/docx/deck/full_text 继续参与列表渲染
    /// （例如 xlsx 的 "E2: ..." 行会卡在 pptx 的预览下面不动）。
    fn clear_preview_models(&mut self) {
        // 代自增：所有在途的异步解析结果立刻作废。
        self.model_gen = self.model_gen.wrapping_add(1);
        self.docx_doc = None;
        self.docx_hits.clear();
        self.docx_focus = None;
        self.md_doc = None;
        self.md_hits.clear();
        self.deck = None;
        self.deck_hits.clear();
        self.sheet_book = None;
        self.sheet_selected = None;
        self.sheet_scroll_to = None;
        self.full_text.clear();
        self.full_spans.clear();
        self.full_total = 0;
        self.full_truncated = false;
        self.text_arc = std::sync::Arc::new(String::new());
        self.text_lines = std::sync::Arc::new(Vec::new());
        self.text_spans = std::sync::Arc::new(Vec::new());
        self.text_content_w = 0.0;
        self.snippet_list.clear();
        self.snippet_total = 0;
        self.snippet_list_loading = false;
        self.list_rows = std::rc::Rc::new(Vec::new());
        self.list_hits = 0;
        self.list_collapsed.clear();
        self.list_groups = std::rc::Rc::new(Vec::new());
        // 列表滚动位置也归零（否则新文件的列表停在旧位置）。
        self.list_vscroll
            .scroll_to_item(0, gpui_kit::ScrollStrategy::Top);
        self.preview_snippet.clear();
        self.snippet_window = 0;
    }

    /// type-ahead：当前列表已加载行上的拼音/首字母前缀定位。
    /// 返回 true 表示按键已消费（调用方 stop_propagation）。
    fn typeahead_input(&mut self, ch: char, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.workspace.mode == ViewMode::Directory && self.workspace.filter_expanded {
            return false;
        }
        let now = self.typeahead_epoch.elapsed().as_millis() as u64;
        let Some(query) = self.typeahead.input(ch, now) else {
            return false;
        };
        let (rows, directory) = if self.workspace.mode == ViewMode::Directory {
            (&self.workspace.rows, true)
        } else {
            (&self.hits, false)
        };
        if rows.is_empty() {
            return false;
        }
        let matches = crate::directory_filter::typeahead_matches(rows, &query.text);
        if matches.is_empty() {
            // No hit for this letter. Consume the key so it cannot land in
            // a leftover editor, and keep the one-letter buffer.
            self.typeahead_suggest = None;
            return true;
        }
        self.typeahead_suggest = None;
        let current = if directory {
            self.workspace.selected
        } else {
            self.selected
        };
        let pos = current.and_then(|c| matches.iter().position(|m| *m == c));
        let ix = if query.cycle {
            let next = pos.map(|p| (p + 1) % matches.len()).unwrap_or(0);
            matches[next]
        } else {
            matches[pos.unwrap_or(0)]
        };
        if directory {
            self.workspace_select(ix, cx);
            self.workspace.table.update(cx, |t, cx| {
                t.set_selected_row(ix, cx);
                t.scroll_to_row(ix, cx);
            });
            self.focus_workspace_table(window, cx);
        } else {
            self.set_selected(Some(ix), cx);
            self.table.update(cx, |t, cx| {
                t.set_selected_row(ix, cx);
                t.scroll_to_row(ix, cx);
            });
            self.table.read(cx).focus_handle(cx).focus(window, cx);
        }
        cx.notify();
        true
    }

    /// 文本输入框聚焦时绝不拦截字符/删除键。
    fn typeahead_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.workspace.mode == ViewMode::Directory && self.workspace.filter_expanded {
            return false;
        }
        // The collapsed filter Input stays in the tree. A table refresh after
        // the first jump can leave it focused, so later letters are treated as
        // typing and type-ahead goes dead until the list is clicked.
        if self.workspace.mode == ViewMode::Directory
            && !self.workspace.filter_expanded
            && self
                .workspace
                .filter_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            self.focus_workspace_table(window, cx);
        }
        if self.text_edit_active(window, cx) {
            return false;
        }
        let now = self.typeahead_epoch.elapsed().as_millis() as u64;
        let active = self.typeahead.is_active_at(now);
        match event.keystroke.key.as_str() {
            "escape" if active || self.typeahead_suggest.is_some() => {
                self.typeahead.cancel();
                self.typeahead_suggest = None;
                cx.notify();
                true
            }
            "backspace" if active => {
                self.typeahead_suggest = None;
                let Some(query) = self.typeahead.backspace(now) else {
                    cx.notify();
                    return true;
                };
                let (rows, directory) = if self.workspace.mode == ViewMode::Directory {
                    (&self.workspace.rows, true)
                } else {
                    (&self.hits, false)
                };
                if let Some(ix) = crate::directory_filter::typeahead_matches(rows, &query.text).first().copied() {
                    if directory {
                        self.workspace_select(ix, cx);
                        self.workspace.table.update(cx, |t, cx| {
                            t.set_selected_row(ix, cx);
                            t.scroll_to_row(ix, cx);
                        });
                    } else {
                        self.set_selected(Some(ix), cx);
                        self.table.update(cx, |t, cx| {
                            t.set_selected_row(ix, cx);
                            t.scroll_to_row(ix, cx);
                        });
                    }
                }
                cx.notify();
                true
            }
            key => {
                let mods = &event.keystroke.modifiers;
                let plain = !mods.control && !mods.alt && !mods.platform && !mods.function;
                let mut chars = key.chars();
                if plain && let (Some(ch), None) = (chars.next(), chars.next()) {
                    return self.typeahead_input(ch, window, cx);
                }
                false
            }
        }
    }

    /// 读取偏好里的属性列（未知 id 忽略，宽度夹紧）。
    fn property_columns_from_prefs(
        &self,
        cx: &Context<Self>,
    ) -> (Vec<crate::property_columns::PropertyColumn>, Vec<f32>) {
        let prefs = &self.session.read(cx).prefs;
        let cols: Vec<_> = prefs
            .browser_property_columns
            .iter()
            .filter_map(|id| crate::property_columns::by_id(id))
            .collect();
        let widths = cols
            .iter()
            .enumerate()
            .map(|(i, c)| {
                prefs
                    .browser_property_widths
                    .get(i)
                    .copied()
                    .unwrap_or(c.default_width)
                    .clamp(64., 600.)
            })
            .collect();
        (cols, widths)
    }

    /// 把偏好中的属性列同步到所有目录表格，并触发一次异步读取。
    fn apply_property_columns_to_tables(&mut self, cx: &mut Context<Self>) {
        let (cols, widths) = self.property_columns_from_prefs(cx);
        let mut tables = vec![self.workspace.table.clone()];
        for page in self.workspace.tabs.iter() {
            tables.push(page.table.clone());
        }
        for table in tables {
            table.update(cx, |t, cx| {
                let d = t.delegate_mut();
                d.props = cols.clone();
                d.prop_widths = widths.clone();
                d.prop_values.clear();
                t.refresh(cx);
            });
        }
        self.schedule_property_read(cx);
    }

    pub(crate) fn set_property_columns(&mut self, ids: Vec<String>, cx: &mut Context<Self>) {
        let ids: Vec<String> = ids
            .into_iter()
            .filter(|id| crate::property_columns::by_id(id).is_some())
            .collect();
        self.session.update(cx, |s, cx| {
            s.prefs.browser_property_columns = ids;
            crate::session::persist_prefs(s.prefs.clone(), cx);
        });
        self.apply_property_columns_to_tables(cx);
        cx.notify();
    }

    fn toggle_property_column(&mut self, id: &str, cx: &mut Context<Self>) {
        let mut ids = self.session.read(cx).prefs.browser_property_columns.clone();
        if let Some(pos) = ids.iter().position(|e| e == id) {
            ids.remove(pos);
        } else if crate::property_columns::by_id(id).is_some() {
            ids.push(id.to_string());
        }
        self.set_property_columns(ids, cx);
    }

    /// 表头右键：勾选/取消属性列（持久化）。
    pub(crate) fn property_header_menu(
        &mut self,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> PopupMenu {
        let enabled = self.session.read(cx).prefs.browser_property_columns.clone();
        let mut menu = menu;
        for column in crate::property_columns::COLUMNS.iter() {
            let on = enabled.iter().any(|id| id == column.id);
            menu = menu.menu_with_icon_and_disabled(
                if on {
                    format!("✓ {}", column.label)
                } else {
                    column.label.to_string()
                },
                if on { IconName::Check } else { IconName::File },
                Box::new(TogglePropertyColumn {
                    id: column.id.into(),
                }),
                false,
            );
        }
        menu.separator().menu_with_icon_and_disabled(
            "清除属性列",
            IconName::Close,
            Box::new(ClearPropertyColumns),
            enabled.is_empty(),
        )
    }

    /// 目录行发布后异步读取属性列（最多 500 行，旧代次结果丢弃）。
    pub(super) fn schedule_property_read(&mut self, cx: &mut Context<Self>) {
        // 离开目录/关闭属性列也要让旧读取停下。
        self.property_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        if self.workspace.mode != ViewMode::Directory {
            return;
        }
        let props = self.workspace.table.read(cx).delegate().props.clone();
        if props.is_empty() {
            return;
        }
        let paths: Vec<String> = self
            .workspace
            .rows
            .iter()
            .take(500)
            .map(|h| h.path.clone())
            .collect();
        let total_cells = paths.len() * props.len();
        self.property_gen = self.property_gen.wrapping_add(1);
        let generation = self.property_gen;
        // 新的读取让旧读取立刻停下（换目录/换列/重新发布时不再白读）。
        self.property_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        self.property_cancel =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel = self.property_cancel.clone();
        self.workspace.prop_pending = !paths.is_empty();
        self.workspace.prop_total = total_cells;
        self.workspace.prop_loaded = 0;
        self.workspace.table.update(cx, |t, cx| {
            t.delegate_mut().prop_values.clear();
            t.refresh(cx);
        });
        if paths.is_empty() {
            return;
        }
        let paths_for_rows = paths.clone();
        cx.spawn(async move |this, cx| {
            let values = cx
                .background_spawn(async move {
                    let mut out: Vec<Vec<Option<String>>> = Vec::with_capacity(paths.len());
                    for path in &paths {
                        if cancel.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                        let mut row = Vec::with_capacity(props.len());
                        for column in &props {
                            row.push(crate::property_columns::read(path, column.id));
                        }
                        out.push(row);
                    }
                    out
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.property_gen != generation {
                    return;
                }
                let mut map = std::collections::HashMap::new();
                let mut loaded = 0usize;
                for (row, cells) in values.into_iter().enumerate() {
                    let Some(path) = paths_for_rows.get(row).cloned() else {
                        continue;
                    };
                    for (col, value) in cells.into_iter().enumerate() {
                        if let Some(value) = value {
                            loaded += 1;
                            map.insert((path.clone(), col), value);
                        }
                    }
                }
                this.workspace.prop_pending = false;
                this.workspace.prop_loaded = loaded;
                this.workspace.table.update(cx, |t, cx| {
                    t.delegate_mut().prop_values = map;
                    t.refresh(cx);
                });
                // 属性列排序：值到货后一次性重排，避免边读边跳。
                if matches!(this.workspace.sort_spec, Some((c, _)) if c >= 4) {
                    let focus = this
                        .workspace
                        .selected
                        .and_then(|i| this.workspace.rows.get(i))
                        .map(|h| h.path.clone());
                    let mut rows = std::mem::take(&mut this.workspace.rows);
                    this.sort_rows_for_spec(&mut rows, cx);
                    this.workspace.rows = rows;
                    this.workspace.selected = focus.as_ref().and_then(|p| {
                        this.workspace.rows.iter().position(|h| &h.path == p)
                    });
                    this.workspace.selected_rows = this.workspace.selected.into_iter().collect();
                    let rows = this.workspace.rows.clone();
                    let selected = this.workspace.selected;
                    this.workspace.table.update(cx, |t, cx| {
                        t.delegate_mut().hits = rows;
                        t.refresh(cx);
                        if let Some(ix) = selected {
                            t.set_selected_row(ix, cx);
                        }
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开批量重命名（仅同一目录下的多个普通文件）。
    fn open_bulk_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.bulk_rename.is_some() {
            return;
        }
        let hits = self.selected_file_hits();
        let Some(first) = hits.first() else {
            self.transient_file_notice("请先选择要重命名的文件".into(), cx);
            return;
        };
        let parent = PathBuf::from(&first.path)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        let paths: Vec<PathBuf> = hits
            .iter()
            .filter(|h| !h.is_directory)
            .map(|h| PathBuf::from(&h.path))
            .filter(|p| p.parent() == Some(parent.as_path()))
            .collect();
        if paths.len() < 2 {
            self.transient_file_notice("批量重命名至少需要选择 2 个文件".into(), cx);
            return;
        }
        let existing: std::collections::HashSet<String> = std::fs::read_dir(&parent)
            .map(|it| {
                it.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let find = cx.new(|cx| InputState::new(window, cx).placeholder("查找"));
        let replace = cx.new(|cx| InputState::new(window, cx).placeholder("替换为"));
        let prefix = cx.new(|cx| InputState::new(window, cx).placeholder("前缀"));
        let suffix = cx.new(|cx| InputState::new(window, cx).placeholder("后缀"));
        let counter_start = cx.new(|cx| InputState::new(window, cx).placeholder("1"));
        self.bulk_rename = Some(BulkRenameDialog {
            find: find.clone(),
            replace: replace.clone(),
            prefix: prefix.clone(),
            suffix: suffix.clone(),
            counter_start: counter_start.clone(),
            counter: false,
            case: crate::batch_rename::CaseMode::Keep,
            paths,
            existing,
            entries: Vec::new(),
            message: None,
        });
        find.update(cx, |input, cx| input.focus(window, cx));
        for input in [find, replace, prefix, suffix, counter_start] {
            self._subscriptions.push(cx.subscribe(
                &input,
                |this, _, _: &InputEvent, cx| {
                    this.recompute_bulk_rename(cx);
                },
            ));
        }
        self.recompute_bulk_rename(cx);
    }

    fn recompute_bulk_rename(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.bulk_rename.as_mut() else {
            return;
        };
        let start = dialog
            .counter_start
            .read(cx)
            .value()
            .trim()
            .parse::<usize>()
            .unwrap_or(1);
        let opts = crate::batch_rename::RenameOptions {
            find: dialog.find.read(cx).value().to_string(),
            replace: dialog.replace.read(cx).value().to_string(),
            prefix: dialog.prefix.read(cx).value().to_string(),
            suffix: dialog.suffix.read(cx).value().to_string(),
            counter: dialog.counter,
            counter_start: start,
            counter_pad: 2,
            case: dialog.case,
        };
        dialog.entries = crate::batch_rename::plan(&dialog.paths, &opts, &dialog.existing);
        if dialog.entries.iter().any(|e| e.is_blocking()) {
            dialog.message = Some("存在冲突：修正高亮项后才能应用".into());
        } else {
            dialog.message = None;
        }
        cx.notify();
    }

    fn render_bulk_rename(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let Some(dialog) = self.bulk_rename.as_ref() else {
            return div().into_any_element();
        };
        let blocking = dialog.entries.iter().any(|e| e.is_blocking());
        let any_change = dialog.entries.iter().any(|e| e.changed());
        let count = dialog.entries.len();
        let field = |label: &'static str, input: &Entity<InputState>| {
            v_flex()
                .flex_1()
                .min_w(px(90.))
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
        for entry in dialog.entries.iter().take(120) {
            let from_name = entry
                .from
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let conflict = entry.conflict;
            rows = rows.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .text_xs()
                    .when(entry.is_blocking(), |v| v.bg(tokens.warning.opacity(0.12)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_ellipsis()
                            .text_color(tokens.text_secondary)
                            .child(from_name),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(tokens.text_tertiary)
                            .child("→"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_ellipsis()
                            .when(entry.is_blocking(), |v| v.text_color(tokens.warning))
                            .child(entry.new_name.clone()),
                    )
                    .when_some(conflict, |v, c| {
                        v.child(
                            div()
                                .flex_shrink_0()
                                .text_color(tokens.text_tertiary)
                                .child(c.label()),
                        )
                    }),
            );
        }
        let preview_note = if count > 120 {
            format!("仅显示前 120 项（共 {count} 项）")
        } else {
            format!("共 {count} 项")
        };
        let apply = cx.entity();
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
                                    .child(format!("批量重命名 · {count} 项")),
                            )
                            .child("Esc 取消"),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(field("查找", &dialog.find))
                            .child(field("替换为", &dialog.replace)),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(field("前缀", &dialog.prefix))
                            .child(field("后缀", &dialog.suffix))
                            .when(dialog.counter, |v| v.child(field("起始编号", &dialog.counter_start))),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("bulk-counter")
                                    .ghost()
                                    .label("计数器")
                                    .selected(dialog.counter)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(d) = this.bulk_rename.as_mut() {
                                            d.counter = !d.counter;
                                        }
                                        this.recompute_bulk_rename(cx);
                                    })),
                            )
                            .child(
                                Button::new("bulk-case")
                                    .ghost()
                                    .label(format!("大小写：{}", dialog.case.label()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(d) = this.bulk_rename.as_mut() {
                                            d.case = d.case.next();
                                        }
                                        this.recompute_bulk_rename(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(if blocking {
                                        tokens.warning
                                    } else {
                                        tokens.text_tertiary
                                    })
                                    .child(
                                        dialog
                                            .message
                                            .clone()
                                            .unwrap_or_else(|| preview_note.clone()),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .id("bulk-rename-preview")
                            .w_full()
                            .max_h(px(260.))
                            .overflow_y_scrollbar()
                            .gap_0p5()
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
                                Button::new("bulk-cancel")
                                    .label("取消")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.bulk_rename = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("bulk-apply")
                                    .primary()
                                    .label("应用重命名")
                                    .disabled(blocking || !any_change)
                                    .on_click(move |_, _, cx| {
                                        let _ = apply.update(cx, |this, cx| {
                                            this.apply_bulk_rename(cx);
                                        });
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn apply_bulk_rename(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.bulk_rename.take() else {
            return;
        };
        if dialog.entries.is_empty()
            || dialog.entries.iter().any(|e| e.is_blocking())
            || !dialog.entries.iter().any(|e| e.changed())
        {
            self.bulk_rename = Some(dialog);
            return;
        }
        let entries = dialog.entries;
        let tag = format!("{}", std::process::id());
        let plan = crate::batch_rename::two_phase(&entries, &tag);
        let undo: Vec<(PathBuf, PathBuf)> = entries
            .iter()
            .filter(|e| e.changed())
            .map(|e| (e.from.clone(), e.to.clone()))
            .collect();
        let count = undo.len();
        self.file_actions.busy = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    for step in &plan.stage {
                        std::fs::rename(&step.from, &step.to).map_err(|e| {
                            format!("{} → {}：{e}", step.from.display(), step.to.display())
                        })?;
                    }
                    for step in &plan.finish {
                        std::fs::rename(&step.from, &step.to).map_err(|e| {
                            format!("{} → {}：{e}", step.from.display(), step.to.display())
                        })?;
                    }
                    Ok::<(), String>(())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.file_actions.busy = false;
                match result {
                    Ok(()) => {
                        for (from, to) in undo {
                            this.record_rename_undo(from, to, cx);
                        }
                        this.transient_file_notice(format!("已重命名 {count} 项"), cx);
                        this.workspace.scan_stale = true;
                        this.workspace.cache.clear();
                        this.workspace_refresh(cx);
                    }
                    Err(e) => {
                        this.transient_file_notice(format!("批量重命名未完成：{e}"), cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_selected(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        if !self.file_rows_current(true) { return; }
        self.typeahead_suggest = None;
        self.record_single_selection(true, index);
        if self.selected != index {
            if index.is_some() {
                self.preview_file = None;
            }
            self.office_text_only = false;
            // 同一文件的不同命中行（常见于多卷重复文件）：预览模型还可以复用，
            // 不能清空——清空后 preview_active_selection 的“同文件早退”会让模型
            // 永远补不回来（预览退化/不自动定位的根因之一）。
            let prev_path = self
                .selected
                .and_then(|i| self.hits.get(i))
                .map(|h| h.path.clone());
            let next_path = index
                .and_then(|i| self.hits.get(i))
                .map(|h| h.path.clone());
            let same_file = prev_path.is_some() && prev_path == next_path;
            self.selected = index;
            if !same_file {
                // 关键：先把上一个文件的预览模型/列表清干净，否则列表会串文件。
                self.clear_preview_models();
            }
            self.auto_first_pending = index.is_some();
            {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "[sel] idx={index:?} auto_first={}",
                    self.auto_first_pending
                );
            }
            self.preview_active_selection(cx);
        } else {
            self.selected = index;
        }
        cx.notify();
    }

    // Cancel pending work without destroying the complete published presentation.
    fn freeze_preview(&mut self) {
        self.preview_cancel.store(true, std::sync::atomic::Ordering::Release);
        self.preview_gen = self.preview_gen.wrapping_add(1);
        self._preview_task = None;
        self._media_play_task = None;
        self.stop_in_app_audio();
        #[cfg(windows)]
        if let Some(client) = &self.preview.native { client.surface.set_interactive(false); }
    }
    fn preview_is_current(&self) -> bool {
        self.preview_state_is_current(&self.preview)
    }

    fn preview_state_is_current(&self, state: &PreviewState) -> bool {
        self.file_scope_current() && !self.identity_pending
            && state.generation == self.preview_gen
            && state.meta.as_ref().is_some_and(|meta| {
                self.active_workspace_hit().map(|h| h.path).or_else(|| self.preview_file.clone())
                    .is_some_and(|path| path == meta.path)
            })
    }
    /// 是否「全文检索」上下文：模式是全文/混合，或查询串显式含 content:/utf8content:。
    /// 全文检索时命中上下文 tab 应立即出现，不等全文异步返回。
    fn is_content_query(&self, cx: &mut Context<Self>) -> bool {
        if self.effective_content_mode(cx) != ContentDefaultMode::Name {
            return true;
        }
        let q = self.current_query(cx).to_ascii_lowercase();
        q.contains("content:") || q.contains("utf8content:")
    }

    /// 命中上下文是否可用（与是否已有异步结果无关）：
    /// 全文检索 + 选中非目录文件。tab 显示与激活态都用这个口径。
    fn hit_ctx_available(&self, cx: &mut Context<Self>) -> bool {
        // 新的 UI 骨架：命中栏/列表只由「内容检索 + 确实有命中」决定。
        if !self.is_content_query(cx) {
            return false;
        }
        if self.hit_count() == 0 && self.snippet_total == 0 {
            return false;
        }
        match self.active_workspace_hit() {
            Some(h) => !h.is_directory,
            None => false,
        }
    }

    /// 命中上下文文本列是否激活：只要该 tab 处于打开态就渲染区域
    /// （内容未到先显示占位，避免"过一会才冒出来"的跳变）。
    /// 音视频没有全文，占位会把封面和播放器盖住。
    fn hit_text_active(&self) -> bool {
        if self
            .preview
            .meta
            .as_ref()
            .is_some_and(|meta| preview::is_media_path(&meta.path))
            || self
                .quicklook_path
                .as_deref()
                .is_some_and(preview::is_media_path)
        {
            return false;
        }
        self.preview_snippet_view
    }

    /// 命中上下文文本列内容：全文优先（spans 为字节区间），
    /// 全文未到/超大回退时用摘要窗（`<b>` 标记解析成区间）。
    fn hit_text_and_ranges(&self) -> (String, Vec<std::ops::Range<usize>>) {
        // 大文件全文只传前 256KB：若命中点不在这段里，spans 为空，
        // 此时必须回退摘要窗，否则预览永远停在文件开头、点了也不跳。
        if !self.full_text.is_empty() && !self.full_spans.is_empty() {
            let t = &self.full_text;
            let ranges: Vec<std::ops::Range<usize>> = self
                .full_spans
                .iter()
                .filter_map(|&[a, b]| {
                    let b = b.min(t.len());
                    let a = a.min(b);
                    t.get(a..b).map(|_| a..b)
                })
                .collect();
            (t.clone(), ranges)
        } else if let Some(t) = self.preview.text.as_ref().filter(|t| !t.trim().is_empty()) {
            // 标题搜索 / 文件浏览：没有全文命中，直接展示抽取出来的正文。
            (t.clone(), Vec::new())
        } else if !self.full_text.is_empty() {
            (self.full_text.clone(), Vec::new())
        } else {
            search_logic::snippet_plain_and_ranges(&self.preview_snippet)
        }
    }



    fn pause_preview(&mut self) {
        self.preview_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        self.preview_gen = self.preview_gen.wrapping_add(1);
        self._preview_task = None;
        self._media_play_task = None;
        self.stop_in_app_audio();
        self.preview = PreviewState::empty();
    }

    /// 当前预览目标路径（搜索模式以选中行为准，其余以打开的预览文件为准）。
    /// 不能用 `preview.meta`：切换目标后它要等新预览加载完成才更新。
    fn selected_preview_path(&self) -> Option<String> {
        if self.workspace.mode == ViewMode::Search {
            self.active_workspace_hit().map(|h| h.path)
        } else {
            self.preview_file
                .clone()
                .or_else(|| self.preview.meta.as_ref().map(|m| m.path.clone()))
        }
    }

    /// 切换文件后，等该类型的命中模型就绪 → 自动定位第一个命中。
    fn maybe_auto_first_hit(&mut self, cx: &mut Context<Self>) {
        if !self.auto_first_pending {
            return;
        }
        // 就绪判断必须按**当前文件的类型**来做：旧模型（比如刚切走的 xlsx）
        // 还在内存里时不能算“就绪”，否则 pending 会被它消费掉，新文件到了反而没跳。
        let ext = self
            .selected_preview_path()
            .and_then(|p| {
                std::path::Path::new(&p)
                    .extension()
                    .map(|e| e.to_ascii_lowercase())
            })
            .and_then(|e| e.to_str().map(|s| s.to_string()))
            .unwrap_or_default();
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[auto?] ext={ext} pdf={} spans={} selected={:?}",
                self.preview.pdf.is_some(),
                self.full_spans.len(),
                self.selected
            );
        }
        if ext == "pdf" && self.preview.pdf.is_some() {
            {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "[auto] pdf ext={ext} spans={} pending={}",
                    self.full_spans.len(),
                    self.auto_first_pending
                );
            }
            if self.full_spans.is_empty() {
                return;
            }
            let Some(hit) = self.active_workspace_hit() else {
                return;
            };
            // 先跳再清 pending：goto_pdf_hit 在位图未就绪时会直接返回，
            // 若先清 pending，位图晚到后就再也不会跳了（实测的竞态）。
            self.auto_first_pending = false;
            // 用搜索命中的窗口（PDF 的一条命中可能落在很后面的窗口/页）。
            self.goto_pdf_hit(hit.entry_idx, hit.snippet_window, cx);
            return;
        }
        let (ready, has_hits) = match ext.as_str() {
            // .doc 与 .docx 共用同一套块模型/命中。
            "docx" | "doc" => (self.docx_doc.is_some(), !self.docx_hits.is_empty()),
            "md" | "markdown" => (self.md_doc.is_some(), !self.md_hits.is_empty()),
            "pptx" | "ppt" => (self.deck.is_some(), !self.deck_hits.is_empty()),
            "xlsx" | "xlsm" | "xls" => (
                self.sheet_book.is_some(),
                self.sheet_book
                    .as_ref()
                    .is_some_and(|b| b.sheets.iter().any(|s| !s.hits.is_empty())),
            ),
            _ => (
                !self.full_text.is_empty() || !self.full_spans.is_empty(),
                !self.full_spans.is_empty() && self.preview.pdf.is_none(),
            ),
        };
        if !ready {
            return;
        }
        self.auto_first_pending = false;
        if !has_hits {
            return;
        }
        // xlsx：选中第一个命中单元格（纵向 + 横向一起定位）。
        if matches!(ext.as_str(), "xlsx" | "xlsm" | "xls") {
            if let Some((si, r, c)) = self.sheet_hit_at(0) {
                self.goto_sheet_cell(si, r, c);
            }
            return;
        }
        self.snippet_window = 0;
        // uniform_list 的 scroll_to_item 会延迟到下次布局；docx 走 docx_focus
        // 渲染窗口；两者都能在数据写入后立即调用。
        self.scroll_to_hit(0);
        cx.notify();
    }

    /// 大文本虚拟滚动快照：行索引 + spans + 内容宽度（只在全文更新时算一次）。
    fn rebuild_text_view(&mut self) {
        let mut lines: Vec<(usize, usize)> = Vec::new();
        let mut start = 0usize;
        // 内容宽度只按真实行宽累计；不要用面板宽度做下限，否则短文本也会
        // 比视口宽几个像素，硬逼出横向滚动条。
        let mut width = 0.0f32;
        let mut units = 0usize;
        for (i, ch) in self.full_text.char_indices() {
            if ch == '\n' {
                let end = i + 1;
                lines.push((start, end));
                width = width.max(units as f32 * 7.6 + 16.0);
                units = 0;
                start = end;
            } else {
                units += if ch.is_ascii() { 1 } else { 2 };
            }
        }
        if start < self.full_text.len() {
            lines.push((start, self.full_text.len()));
            width = width.max(units as f32 * 7.6 + 16.0);
        }
        let spans: Vec<std::ops::Range<usize>> =
            self.full_spans.iter().map(|&[a, b]| a..b).collect();
        self.text_arc = std::sync::Arc::new(self.full_text.clone());
        self.text_lines = std::sync::Arc::new(lines);
        self.text_spans = std::sync::Arc::new(spans);
        self.text_content_w = width;
    }

    /// 大文本渲染：uniform_list 只画可见行，纵向/横向都是原生滚动。
    fn virtual_text_view(&self, tokens: FindxTokens) -> AnyElement {
        let lines = self.text_lines.clone();
        let spans = self.text_spans.clone();
        let text = self.text_arc.clone();
        let content_w = self.text_content_w;
        let line_count = lines.len();
        let tokens_copy = tokens;
        let processor = move |range: std::ops::Range<usize>,
                              _window: &mut gpui_kit::Window,
                              _cx: &mut gpui_kit::App|
              -> Vec<AnyElement> {
            let mut out: Vec<AnyElement> = Vec::with_capacity(range.len());
            for i in range {
                let Some(&(a, b)) = lines.get(i) else {
                    continue;
                };
                let raw = &text[a..b];
                let line = raw.strip_suffix('\n').unwrap_or(raw);
                let idx = spans.partition_point(|s| s.end <= a);
                let mut rel: Vec<std::ops::Range<usize>> = Vec::new();
                for s in spans[idx..].iter() {
                    if s.start >= b {
                        break;
                    }
                    let x = s.start.max(a) - a;
                    let y = s.end.min(b) - a;
                    if x < y {
                        rel.push(x..y);
                    }
                }
                out.push(
                    div()
                        .w(px(content_w.max(1.0)))
                        .h(px(18.0))
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(px(13.0))
                        .line_height(px(18.0))
                        .child(
                            StyledText::new(line.to_string()).with_highlights(rel.into_iter().map(
                                |range| {
                                    (
                                        range,
                                        HighlightStyle {
                                            color: Some(tokens_copy.hit_fg),
                                            background_color: Some(tokens_copy.hit_bg),
                                            ..Default::default()
                                        },
                                    )
                                },
                            )),
                        )
                        .into_any_element(),
                );
            }
            out
        };
        // 只有真比面板宽才开横向滚动；短文本走满宽换行，彻底去掉假横条。
        let panel_w = (self.actual_preview_width - 40.0).max(120.0);
        let needs_hscroll = content_w > panel_w + 1.0;
        let line_w = if needs_hscroll {
            content_w.max(1.0)
        } else {
            panel_w
        };
        let list = gpui_kit::uniform_list("hit-text-lines", line_count, processor)
            .track_scroll(&self.text_scroll)
            .w_full()
            .flex_1()
            .min_h_0();
        let body = if needs_hscroll {
            div()
                .id("hit-text-hscroll")
                .size_full()
                .track_scroll(&self.text_hscroll)
                .overflow_x_scroll()
                .restrict_scroll_to_axis()
                .child(
                    v_flex()
                        .w(px(line_w))
                        .h_full()
                        .min_h_0()
                        .child(list),
                )
                .into_any_element()
        } else {
            v_flex()
                .size_full()
                .min_h_0()
                .min_w_0()
                .child(list)
                .into_any_element()
        };
        let mut root = div().relative().w_full().h_full().min_h_0().min_w_0().child(body);
        if needs_hscroll {
            root = root.child(
                div()
                    .absolute()
                    .left(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .h(px(14.))
                    .child(
                        Scrollbar::horizontal(&self.text_hscroll)
                            .viewport_from_layout()
                            .mode(ScrollbarMode::Scrolling)
                            .styles(|styles| {
                                styles
                                    .track(|style| style.bg(tokens.border_soft))
                                    .thumb(|style| style.bg(tokens.text_tertiary))
                                    .thumb_hover(|style| style.bg(tokens.text_secondary))
                                    .thumb_active(|style| style.bg(tokens.accent))
                            }),
                    ),
            );
        }
        root.child(
            div()
                .absolute()
                .top(px(0.))
                .right(px(0.))
                .bottom(px(if needs_hscroll { 14. } else { 0. }))
                .w(px(14.))
                .child(
                    Scrollbar::vertical(&self.text_scroll)
                        .viewport_from_layout()
                        .mode(ScrollbarMode::Always)
                        .styles(|styles| {
                            styles
                                .track(|style| style.bg(tokens.border_soft))
                                .thumb(|style| style.bg(tokens.text_tertiary))
                                .thumb_hover(|style| style.bg(tokens.text_secondary))
                                .thumb_active(|style| style.bg(tokens.accent))
                        }),
                ),
        )
        .into_any_element()
    }

    /// 当前文档的命中总数（列表 / 翻页 / 边界判断同一口径）。
    fn hit_count(&self) -> usize {
        if self.docx_doc.is_some() && !self.docx_hits.is_empty() {
            self.docx_hits.len()
        } else if self
            .sheet_book
            .as_ref()
            .is_some_and(|b| b.sheets.iter().any(|s| !s.hits.is_empty()))
        {
            self.sheet_book
                .as_ref()
                .map(|b| b.sheets.iter().map(|s| s.hits.len()).sum())
                .unwrap_or(0)
        } else if self.md_doc.is_some() && !self.md_hits.is_empty() {
            self.md_hits.len()
        } else if self.deck.is_some() && !self.deck_hits.is_empty() {
            self.deck_hits.len()
        } else if !self.full_spans.is_empty()
            && self.docx_doc.is_none()
            && self.md_doc.is_none()
            && self.deck.is_none()
            && self.sheet_book.is_none()
        {
            self.full_spans.len()
        } else {
            self.snippet_total as usize
        }
    }

    fn snippet_pager(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        let cur = self.snippet_window;
        let wrap = self.session.read(cx).settings.preview_wrap;
        let virtual_text = self.full_text.len() > 256 * 1024 && !self.text_lines.is_empty();
        // 命中数以侧模型为准（与列表/高亮同源）。
        let docx_mode = self.docx_doc.is_some() && !self.docx_hits.is_empty();
        let sheet_mode = self
            .sheet_book
            .as_ref()
            .is_some_and(|b| b.sheets.iter().any(|s| !s.hits.is_empty()));
        let total = self.hit_count();
        let label = if total > 0 {
            format!("{}/{}", cur + 1, total)
        } else {
            format!("{}", cur + 1)
        };
        h_flex()
            .items_center()
            .gap_1()
            .flex_shrink_0()
            .child(
                Button::new("snippet-prev")
                    .ghost()
                    .label("上一个")
                    .disabled(cur == 0)
                    .h(px(22.))
                    .px_2()
                    .tooltip("上一个匹配处")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let Some(entry_idx) =
                            this.active_workspace_hit().map(|h| h.entry_idx)
                        else {
                            return;
                        };
                        if this.snippet_window == 0 {
                            return;
                        }
                        let w = this.snippet_window - 1;
                        this.preview_snippet_lock = true;
                        if this.sheet_book.is_some() {
                            this.snippet_window = w;
                            if let Some((si, r, c)) = this.sheet_hit_at(w) {
                                this.goto_sheet_cell(si, r, c);
                            }
                        } else if this.preview.pdf.is_some() {
                            // PDF：跳到该命中所在页（页内全部命中高亮）。
                            this.goto_pdf_hit(entry_idx, w, cx);
                        } else if this.docx_doc.is_some()
                            || this.md_doc.is_some()
                            || this.deck.is_some()
                            || !this.full_spans.is_empty()
                        {
                            this.snippet_window = w;
                            this.scroll_to_hit(w);
                        } else {
                            this.fetch_snippet_window(entry_idx, w, true, cx);
                            this.scroll_to_hit(w);
                        }
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .child(label),
            )
            .child(
                Button::new("snippet-next")
                    .ghost()
                    .label("下一个")
                    .disabled(total > 0 && cur + 1 >= total)
                    .h(px(22.))
                    .px_2()
                    .tooltip("下一个匹配处")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let Some(entry_idx) =
                            this.active_workspace_hit().map(|h| h.entry_idx)
                        else {
                            return;
                        };
                        let total = this.hit_count();
                        if total > 0 && this.snippet_window + 1 >= total {
                            return;
                        }
                        let w = this.snippet_window + 1;
                        this.preview_snippet_lock = true;
                        if this.sheet_book.is_some() {
                            this.snippet_window = w;
                            if let Some((si, r, c)) = this.sheet_hit_at(w) {
                                this.goto_sheet_cell(si, r, c);
                            }
                        } else if this.preview.pdf.is_some() {
                            // PDF：跳到该命中所在页（页内全部命中高亮）。
                            this.goto_pdf_hit(entry_idx, w, cx);
                        } else if this.docx_doc.is_some()
                            || this.md_doc.is_some()
                            || this.deck.is_some()
                            || !this.full_spans.is_empty()
                        {
                            this.snippet_window = w;
                            this.scroll_to_hit(w);
                        } else {
                            this.fetch_snippet_window(entry_idx, w, true, cx);
                            this.scroll_to_hit(w);
                        }
                        cx.notify();
                    })),
            )
            .when(total > 1, |row| {
                let list_label = if self.snippet_list_loading {
                    SharedString::from("拉取中…")
                } else {
                    SharedString::from(format!("全部{total}处"))
                };
                row.child(
                    Button::new("snippet-list")
                        .ghost()
                        .label(list_label)
                        .disabled(self.snippet_list_loading)
                        .h(px(22.))
                        .px_2()
                        .tooltip("展开全部命中列表，并回到第一处")
                        .on_click(cx.listener(|this, _, _, cx| {
                            // 不再支持“收起”（收起没有实际意义）：点击只保证列表
                            // 展开并回到第一处。
                            if !this.snippet_list_open {
                                this.snippet_list_open = true;
                            }
                            this.list_vscroll
                                .scroll_to_item(0, gpui_kit::ScrollStrategy::Top);
                            if !this.snippet_list.is_empty() {
                                cx.notify();
                                return;
                            }
                            let Some(entry_idx) =
                                this.active_workspace_hit().map(|h| h.entry_idx)
                            else {
                                cx.notify();
                                return;
                            };
                            this.fetch_snippet_list(entry_idx, cx);
                        })),
                )
            })
            .child(div().flex_1())
            .child(
                Button::new("preview-wrap-toggle")
                    .ghost()
                    .h(px(22.))
                    .px_2()
                    .label(if virtual_text {
                        "自动换行: 大文件虚拟滚动"
                    } else if wrap {
                        "自动换行: 开"
                    } else {
                        "自动换行: 关"
                    })
                    .disabled(virtual_text)
                    .tooltip("大文件使用虚拟滚动（不换行），横向滚动查看长行")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let new = !this.session.read(cx).settings.preview_wrap;
                        this.session.update(cx, |s, cx| {
                            s.settings.preview_wrap = new;
                            crate::session::persist_settings(s.settings.clone(), cx);
                        });
                        cx.notify();
                    })),
            )
    }

    /// 给长无空格串（URL / base64）插入零宽断点，whitespace_normal 才能换行。
    /// 优先在 URL 分隔符后断开；没有分隔符则每 24 个字断一次。
    fn soft_break_for_wrap(text: &str) -> String {
        let mut out = String::with_capacity(text.len() + text.len() / 16);
        let mut run = 0usize;
        for ch in text.chars() {
            out.push(ch);
            if ch.is_whitespace() {
                run = 0;
                continue;
            }
            run += 1;
            if matches!(ch, '/' | '?' | '&' | '=' | '-' | '_' | '.' | '#' | '%') || run >= 24 {
                out.push('\u{200B}');
                run = 0;
            }
        }
        out
    }

    /// 纯文本块切分：按行聚合，每块约 512B（超长行再按 512B 切）。
    /// 渲染与 scroll_to_hit 必须用同一套切分，块号才对得上。
    /// 不逐行成块：256KB 全文逐行会有数千个子元素，渲染太重。
    fn text_blocks(text: &str) -> Vec<(usize, usize)> {
        const MAX: usize = 512;
        let mut out: Vec<(usize, usize)> = Vec::new();
        let mut group_start = 0usize;
        let mut group_end = 0usize;
        let mut pos = 0usize;
        while pos < text.len() {
            let line_end = text[pos..]
                .find('\n')
                .map(|i| pos + i + 1)
                .unwrap_or(text.len());
            if line_end - pos > MAX {
                if group_end > group_start {
                    out.push((group_start, group_end));
                }
                Self::push_text_block(text, pos, line_end, MAX, &mut out);
                group_start = line_end;
                group_end = line_end;
            } else if group_end > group_start && line_end - group_start > MAX {
                out.push((group_start, group_end));
                group_start = pos;
                group_end = line_end;
            } else {
                group_end = line_end;
            }
            pos = line_end;
        }
        if group_end > group_start {
            out.push((group_start, group_end));
        }
        if out.is_empty() && !text.is_empty() {
            out.push((0, text.len()));
        }
        out
    }

    fn push_text_block(
        text: &str,
        start: usize,
        end: usize,
        max: usize,
        out: &mut Vec<(usize, usize)>,
    ) {
        let mut a = start;
        while end - a > max {
            let mut b = (a + max).min(end);
            while b > a && !text.is_char_boundary(b) {
                b -= 1;
            }
            if b == a {
                b = end;
            }
            out.push((a, b));
            a = b;
        }
        if a < end {
            out.push((a, end));
        }
    }

    fn block_index(blocks: &[(usize, usize)], off: usize) -> Option<usize> {
        if blocks.is_empty() {
            return None;
        }
        let (mut lo, mut hi) = (0usize, blocks.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if blocks[mid].0 <= off {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Some(lo.saturating_sub(1))
    }

    /// 摘要窗很长（日志一行可能上千字）：只保留第一个命中词前后一段，
    /// 避免列表行前面全是无效前缀、高亮词被挤出屏幕。
    fn center_on_first_hit(
        text: &str,
        ranges: &[std::ops::Range<usize>],
        before: usize,
        after: usize,
    ) -> (String, Vec<std::ops::Range<usize>>) {
        let Some(first) = ranges.first() else {
            return (text.to_string(), ranges.to_vec());
        };
        let mut a = first.start.saturating_sub(before);
        while a > 0 && !text.is_char_boundary(a) {
            a -= 1;
        }
        let mut b = (first.end + after).min(text.len());
        while b < text.len() && !text.is_char_boundary(b) {
            b += 1;
        }
        let line = text[a..b].replace(['\n', '\r', '\t'], " ");
        let inner: Vec<std::ops::Range<usize>> = ranges
            .iter()
            .filter(|r| r.start >= a && r.end <= b)
            .map(|r| (r.start - a)..(r.end - a))
            .collect();
        (line, inner)
    }

    /// 统一命中行模型：每条 = 命中前后 ctx 字节上下文 + 该条内部的高亮区间。
    /// 上下文里的换行/制表替换成空格（1 字节→1 字节，偏移不变）。
    fn hit_rows(
        text: &str,
        hits: &[std::ops::Range<usize>],
        ctx: usize,
    ) -> Vec<(String, Vec<std::ops::Range<usize>>)> {
        hits.iter()
            .take(2000)
            .map(|r| {
                let mut a = r.start.saturating_sub(ctx);
                while a > 0 && !text.is_char_boundary(a) {
                    a -= 1;
                }
                let mut b = (r.end + ctx).min(text.len());
                while b < text.len() && !text.is_char_boundary(b) {
                    b += 1;
                }
                let line = text[a..b].replace(['\n', '\r', '\t'], " ");
                let inner: Vec<std::ops::Range<usize>> = hits
                    .iter()
                    .filter(|h| h.start >= a && h.end <= b)
                    .map(|h| (h.start - a)..(h.end - a))
                    .collect();
                (line, inner)
            })
            .collect()
    }

    /// pptx：命中偏移 → render_pptx 输出里的块序号（每页 1 个标题块 + N 段落块）。
    fn deck_slide_of_offset(deck: &crate::pptx_blocks::Deck, off: usize) -> Option<usize> {
        let para = match deck.para_starts.binary_search(&off) {
            Ok(i) => i,
            Err(0) => 0,
            Err(i) => i - 1,
        };
        deck.para_slide.get(para).copied()
    }

    fn deck_block_of_offset(deck: &crate::pptx_blocks::Deck, off: usize) -> Option<usize> {
        let mut block = 0usize;
        let mut para = 0usize;
        for slide in &deck.slides {
            for k in 0..slide.paragraphs.len() {
                let start = deck.para_starts.get(para + k).copied().unwrap_or(0);
                let end = deck
                    .para_starts
                    .get(para + k + 1)
                    .copied()
                    .unwrap_or(deck.plain.len());
                if off >= start && off < end {
                    return Some(block + 1 + k);
                }
            }
            block += 1 + slide.paragraphs.len();
            para += slide.paragraphs.len();
        }
        None
    }

    /// AnyTXT 式编号命中列表：行号 badge + 单行摘要；点 badge 即跳窗。
    /// 当前窗行高亮；行数 = service 回传窗数（cap 50 截断，末尾明示）。
    /// docx 内容定位到第 N 个命中所在的块（点列表行 / 翻页共用）。
    /// 采用「定向渲染窗口」而非滚动：切 focus 块重绘，命中必在首屏。
    fn scroll_to_hit(&mut self, n: usize) {
        // docx：把目标块锚到视口顶部。
        if let Some(doc) = self.docx_doc.as_ref() {
            if let Some(off) = self.docx_hits.get(n).map(|r| r.start) {
                if let Some(block) = doc.block_of_offset(off) {
                    self.docx_focus = Some(block);
                    // 高变高虚拟列表：直接锚定**块号**（scroll_to），不要用
                    // scroll_to_reveal_item —— 后者按像素估算，未测量项高度为 0，
                    // 跳远距离会落回错误位置（实测：几千块的大文档跳不动/乱跳）。
                    self.docx_list.scroll_to(gpui_kit::ListOffset {
                        item_ix: block,
                        offset_in_item: gpui::px(0.),
                    });
                }
            }
            return;
        }
        // md：块模型与 render_md 一一对应。
        if let Some(doc) = self.md_doc.as_ref() {
            if let Some(off) = self.md_hits.get(n).map(|r| r.start) {
                if let Some(block) = doc.block_of_offset(off) {
                    self.hit_scroll.scroll_to_top_of_item(block);
                }
            }
            return;
        }
        // pptx：页标题 + 段落块。
        if let Some(deck) = self.deck.as_ref() {
            if let Some(off) = self.deck_hits.get(n).map(|r| r.start) {
                if let Some(slide) = Self::deck_slide_of_offset(deck, off) {
                    let pos = deck.slides[..slide]
                        .iter()
                        .filter(|s| s.notes_of.is_none())
                        .count();
                    self.deck_scroll
                        .scroll_to_item(pos, gpui_kit::ScrollStrategy::Top);
                }
            }
            return;
        }
        // 大文本虚拟滚动：按行号跳，并横向滚到命中列附近。
        if self.full_text.len() > 256 * 1024 && !self.text_lines.is_empty() {
            if let Some(off) = self.full_spans.get(n).map(|s| s[0]) {
                let line = self
                    .text_lines
                    .partition_point(|&(a, _)| a <= off)
                    .saturating_sub(1);
                self.text_scroll
                    .scroll_to_item(line, gpui_kit::ScrollStrategy::Top);
                if let Some(&(a, _)) = self.text_lines.get(line) {
                    let off = off.min(self.full_text.len());
                    let prefix: usize = self.full_text[a..off]
                        .chars()
                        .map(|c| if c.is_ascii() { 1 } else { 2 })
                        .sum();
                    let x = prefix as f32 * 7.6;
                    let vw = self.actual_preview_width.max(200.0);
                    self.text_hscroll.set_offset(gpui::point(
                        gpui::px((vw * 0.5 - x).min(0.0)),
                        gpui::px(0.0),
                    ));
                }
            }
            return;
        }
        // 纯文本：按行块滚动（与渲染同一套切分）。
        if let Some(off) = self.full_spans.get(n).map(|s| s[0]) {
            let (plain, _) = self.hit_text_and_ranges();
            let blocks = Self::text_blocks(&plain);
            if let Some(block) = Self::block_index(&blocks, off) {
                self.hit_scroll.scroll_to_top_of_item(block);
            }
        }
    }

    /// docx 命中列表（与文档高亮/跳转同源）：
    /// 每条 = 一个命中区间 + 命中前后各 40 字上下文 + 该条内部的高亮区间。
    /// 列表条目数 == docx_hits.len()，点第 N 条就跳到第 N 个命中块。
    fn docx_hit_rows(&self) -> Vec<(String, Vec<std::ops::Range<usize>>)> {
        let Some(doc) = self.docx_doc.as_ref() else {
            return Vec::new();
        };
        Self::hit_rows(&doc.plain, &self.docx_hits, 40)
    }

    /// 重建编号列表缓存：只在模型/查询变化时调用，渲染阶段只克隆 Rc。
    fn refresh_list_cache(&mut self, cx: &mut Context<Self>) {
        let (total, rows) = self.build_list_rows(cx);
        self.list_hits = total;
        self.list_groups = std::rc::Rc::new(
            rows.iter()
                .enumerate()
                .filter_map(|(i, row)| match row {
                    HitListRow::Group {
                        si, name, count, ..
                    } => Some(ListGroup {
                        row: i,
                        si: *si,
                        name: name.clone(),
                        count: *count,
                    }),
                    _ => None,
                })
                .collect(),
        );
        self.list_rows = std::rc::Rc::new(rows);
    }

    /// 把一行单元格拼成列表文本，并给命中单元格内的匹配文字算高亮区间。
    fn xlsx_row_label(
        row: Option<&Vec<String>>,
        hit_col: usize,
        words: &[String],
    ) -> (String, Vec<std::ops::Range<usize>>) {
        let Some(cells) = row else {
            return (String::new(), Vec::new());
        };
        let hit_cell = cells.get(hit_col).map(|s| s.trim()).unwrap_or("");
        let hits = crate::docx_blocks::match_hits_multi(hit_cell, words);
        // 命中格内取「命中前后一小段」的窗口：列表首屏就能看到关键字，
        // 不再把 A..K 列全部拼进去导致命中跑到屏幕外。
        let (win, mut ranges) = if let Some(first) = hits.first() {
            let mut ws = first.start.saturating_sub(28);
            while ws > 0 && !hit_cell.is_char_boundary(ws) {
                ws -= 1;
            }
            let mut we = (first.end + 90).min(hit_cell.len());
            while we < hit_cell.len() && !hit_cell.is_char_boundary(we) {
                we += 1;
            }
            let rel = hits
                .iter()
                .filter_map(|r| {
                    let a = r.start.max(ws);
                    let b = r.end.min(we);
                    (a < b).then_some(a - ws..b - ws)
                })
                .collect::<Vec<_>>();
            (hit_cell[ws..we].to_string(), rel)
        } else {
            let mut we = hit_cell.len().min(120);
            while we < hit_cell.len() && !hit_cell.is_char_boundary(we) {
                we += 1;
            }
            (hit_cell[..we].to_string(), Vec::new())
        };
        // 行首 ID（命中列之外的第一个非空格）作为上下文，便于识别是哪一行。
        let id = cells
            .iter()
            .enumerate()
            .find(|(i, c)| *i != hit_col && !c.trim().is_empty())
            .map(|(_, c)| c.trim().chars().take(16).collect::<String>())
            .unwrap_or_default();
        let mut label = String::new();
        if !id.is_empty() {
            label.push_str(&id);
            label.push_str("  ");
        }
        if win.len() < hit_cell.len() {
            label.push('…');
        }
        let base = label.len();
        label.push_str(&win);
        for r in &mut ranges {
            r.start += base;
            r.end += base;
        }
        (label, ranges)
    }

    /// 生成列表行（按当前目标类型）：xlsx 按 sheet 分组，其余用文档/全文命中。
    fn build_list_rows(&self, cx: &mut Context<Self>) -> (usize, Vec<HitListRow>) {
        let ext = self
            .selected_preview_path()
            .and_then(|p| {
                std::path::Path::new(&p)
                    .extension()
                    .map(|e| e.to_ascii_lowercase())
            })
            .and_then(|e| e.to_str().map(|s| s.to_string()))
            .unwrap_or_default();
        // .doc 也走 docx 块模型（rwml 直读），命中列表与高亮共用 docx_hits。
        let is_docx = matches!(ext.as_str(), "docx" | "doc");
        let is_sheet = matches!(ext.as_str(), "xlsx" | "xlsm" | "xls");
        let is_md = matches!(ext.as_str(), "md" | "markdown");
        let is_ppt = matches!(ext.as_str(), "pptx" | "ppt");

        // xlsx：AnyTXT 式按 sheet 分组，组头可点（切换 sheet），行文本是整行内容。
        if is_sheet
            && self
                .sheet_book
                .as_ref()
                .is_some_and(|b| b.sheets.iter().any(|s| !s.hits.is_empty()))
        {
            let book = self.sheet_book.as_ref().expect("checked");
            let q = self.effective_query(cx);
            let words = crate::docx_blocks::content_needles_of(&q);
            let mut out: Vec<HitListRow> = Vec::new();
            let mut window = 0usize;
            'sheets: for (si, sh) in book.sheets.iter().enumerate() {
                if sh.hits.is_empty() {
                    continue;
                }
                let collapsed = self.list_collapsed.contains(&si);
                out.push(HitListRow::Group {
                    si,
                    name: sh.name.clone(),
                    count: sh.hits.len(),
                    collapsed,
                });
                if collapsed {
                    // 折叠也要占号：否则后面分组的 window 会从 0 重新开始，
                    // 点列表会跳到第一个 sheet 的错误格子。
                    window += sh.hits.len();
                    continue;
                }
                for &(r, c) in sh.hits.iter() {
                    let (text, ranges) = Self::xlsx_row_label(sh.rows.get(r), c, &words);
                    out.push(HitListRow::Hit {
                        window,
                        text,
                        ranges,
                        exact: false,
                    });
                    window += 1;
                }
            }
            return (window, out);
        }

        // 统一行模型：序号 / 单行文本 / 高亮区间 / 是否整串命中。
        // docx 场景用**文档侧 hits**生成（与高亮、跳转同一套坐标），
        // 非 docx 继续用 service 摘要窗口。
        let (total, rows): (
            usize,
            Vec<(usize, String, Vec<std::ops::Range<usize>>, bool)>,
        ) = if is_docx && self.docx_doc.is_some() && !self.docx_hits.is_empty() {
            let q = self.effective_query(cx);
            let mut uniq = crate::docx_blocks::content_needles_of(&q);
            uniq.sort();
            uniq.dedup();
            let single = uniq.len() <= 1;
            let rs = self.docx_hit_rows();
            let total = rs.len();
            {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "[list] docx rows={} hits={} ext={}",
                    total,
                    self.docx_hits.len(),
                    ext
                );
            }
            let rows = rs
                .into_iter()
                .enumerate()
                .map(|(i, (ctx, ranges))| (i, ctx, ranges, single))
                .collect();
            (total, rows)
        } else if is_md && self.md_doc.as_ref().is_some_and(|d| !self.md_hits.is_empty()) {
            let needles = crate::docx_blocks::content_needles_of(&self.effective_query(cx));
            let single = needles.len() <= 1;
            let doc = self.md_doc.as_ref().expect("checked");
            let rows = Self::hit_rows(&doc.plain, &self.md_hits, 40);
            let total = rows.len();
            let rows = rows
                .into_iter()
                .enumerate()
                .map(|(i, (ctx, ranges))| (i, ctx, ranges, single))
                .collect();
            (total, rows)
        } else if is_ppt && self.deck.as_ref().is_some_and(|d| !self.deck_hits.is_empty()) {
            let needles = crate::docx_blocks::content_needles_of(&self.effective_query(cx));
            let single = needles.len() <= 1;
            let deck = self.deck.as_ref().expect("checked");
            let rows = Self::hit_rows(&deck.plain, &self.deck_hits, 40);
            let total = rows.len();
            let rows = rows
                .into_iter()
                .enumerate()
                .map(|(i, (ctx, ranges))| (i, ctx, ranges, single))
                .collect();
            (total, rows)
        } else if !self.full_spans.is_empty()
            && self.docx_doc.is_none()
            && self.md_doc.is_none()
            && self.deck.is_none()
            && self.sheet_book.is_none()
        {
            let needles = crate::docx_blocks::content_needles_of(&self.effective_query(cx));
            let single = needles.len() <= 1;
            let hits: Vec<std::ops::Range<usize>> =
                self.full_spans.iter().map(|&[a, b]| a..b).collect();
            let rows = Self::hit_rows(&self.full_text, &hits, 60);
            let total = rows.len();
            let rows = rows
                .into_iter()
                .enumerate()
                .map(|(i, (ctx, ranges))| (i, ctx, ranges, single))
                .collect();
            (total, rows)
        } else {
            let needle = {
                let q = self.current_query(cx);
                let lower = q.to_ascii_lowercase();
                lower
                    .split("content:")
                    .nth(1)
                    .map(|rest| {
                        let v = rest.trim_start();
                        if let Some(stripped) = v.strip_prefix('"') {
                            stripped.chars().take_while(|&c| c != '"').collect::<String>()
                        } else {
                            v.chars().take_while(|c| !c.is_whitespace()).collect::<String>()
                        }
                    })
                    .filter(|s| !s.is_empty())
            };
            let rows = self
                .snippet_list
                .iter()
                .map(|(w, html)| {
                    let (plain, ranges) = search_logic::snippet_plain_and_ranges(html);
                    let (flat, flat_ranges) = flatten_with_ranges(&plain, &ranges);
                    let is_exact = needle.as_ref().is_some_and(|n| {
                        flat_ranges.iter().any(|r| {
                            flat.get(r.clone()).is_some_and(|s| s.eq_ignore_ascii_case(n))
                        })
                    });
                    let (flat, flat_ranges) =
                        Self::center_on_first_hit(&flat, &flat_ranges, 48, 96);
                    (*w, flat, flat_ranges, is_exact)
                })
                .collect();
            (self.snippet_total as usize, rows)
        };
        let rows = rows
            .into_iter()
            .map(|(window, text, ranges, exact)| HitListRow::Hit {
                window,
                text,
                ranges,
                exact,
            })
            .collect();
        (total, rows)
    }

    /// 编号命中列表：虚拟滚动（只渲染可见行）+ 常显横向滚动条。
    fn snippet_list_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let cur = self.snippet_window;
        let rows = self.list_rows.clone();
        let count = rows.len();

        if count == 0 {
            let msg = if self.sheet_book.is_some() {
                "当前表格已解析行内没有命中（可切换「文字摘录」看全文命中）"
            } else {
                "暂无命中列表"
            };
            return v_flex()
                .w_full()
                .flex_shrink_0()
                .px_2()
                .py_2()
                .text_xs()
                .text_color(tokens.text_tertiary)
                .child(msg)
                .into_any_element();
        }

        // 列表不再横向滚动：行宽 = 面板宽，超出裁剪。命中靠「行首 ID +
        // 命中格内窗口」保证首屏可见。
        let tokens_copy = tokens;
        let entity = cx.entity();
        // 当前 sheet 在 render 时取，不在列表缓存里存（缓存会过期，
        // 导致两个分组同时显示「当前」）。
        let active_sheet = self
            .sheet_book
            .as_ref()
            .map(|b| b.focus_sheet)
            .unwrap_or(usize::MAX);
        let processor = move |range: std::ops::Range<usize>,
                              _window: &mut gpui_kit::Window,
                              _cx: &mut gpui_kit::App|
              -> Vec<AnyElement> {
            let mut out: Vec<AnyElement> = Vec::with_capacity(range.len());
            for i in range {
                let Some(row) = rows.get(i) else {
                    continue;
                };
                match row {
                    HitListRow::Group {
                        si,
                        name,
                        count,
                        collapsed,
                    } => {
                        let si = *si;
                        let active = si == active_sheet;
                        let collapsed = *collapsed;
                        let label = if active {
                            format!("{name}  （{count} 个结果）  · 当前")
                        } else {
                            format!("{name}  （{count} 个结果）")
                        };
                        // 树状分组：三角只负责展开/收起；点名称切到该 sheet
                        // （并把列表滚到该分组），两个动作互不干扰。
                        let e_toggle = entity.clone();
                        let e_select = entity.clone();
                        out.push(
                            h_flex()
                                .w_full()
                                .h(px(LIST_ROW_H))
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(4.))
                                .px_2()
                                .bg(tokens_copy.surface_raised)
                                .text_xs()
                                .when(active, |d| {
                                    d.text_color(tokens_copy.accent)
                                        .font_weight(FontWeight::BOLD)
                                })
                                .when(!active, |d| d.text_color(tokens_copy.text_secondary))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "snippet-group-toggle-{si}"
                                        )))
                                        .w(px(14.))
                                        .cursor_pointer()
                                        .hover(|d| d.text_color(tokens_copy.text_primary))
                                        .child(if collapsed { "▸" } else { "▾" })
                                        .on_click(move |_, _, cx| {
                                            e_toggle.update(cx, |this, cx| {
                                                this.toggle_list_sheet(si, cx);
                                            });
                                        }),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("snippet-group-{si}")))
                                        .flex_1()
                                        .min_w_0()
                                        .cursor_pointer()
                                        .hover(|d| d.text_color(tokens_copy.text_primary))
                                        .child(label)
                                        .on_click(move |_, _, cx| {
                                            e_select.update(cx, |this, cx| {
                                                this.select_sheet(si, cx);
                                            });
                                        }),
                                )
                                .into_any_element(),
                        );
                    }
                    HitListRow::Hit {
                        window,
                        text,
                        ranges,
                        exact,
                    } => {
                        let w = *window;
                        let selected = w == cur;
                        let badge_text = if *exact { "全" } else { "词" };
                        let badge_color = if *exact {
                            tokens_copy.accent
                        } else {
                            tokens_copy.text_tertiary
                        };
                        let entity = entity.clone();
                        let text = text.clone();
                        let ranges = ranges.clone();
                        out.push(
                            h_flex()
                                .id(SharedString::from(format!("snippet-row-{w}")))
                                .w_full()
                                .h(px(LIST_ROW_H))
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(6.))
                                .px_2()
                                .rounded_sm()
                                .cursor_pointer()
                                .when(selected, |d| d.bg(tokens_copy.row_selected))
                                .hover(|d| d.bg(tokens_copy.hover))
                                .on_click(move |_, _, cx| {
                                    entity.update(cx, |this, cx| {
                                        let Some(entry_idx) =
                                            this.active_workspace_hit().map(|h| h.entry_idx)
                                        else {
                                            return;
                                        };
                                        if !this.snippet_list_open {
                                            return;
                                        }
                                        this.preview_snippet_lock = true;
                                        {
                                            use std::io::Write as _;
                                            let _ = writeln!(
                                                std::io::stderr(),
                                                "[row-click] w={w} sheet={} pdf={} doc={} text_spans={}",
                                                this.sheet_book.is_some(),
                                                this.preview.pdf.is_some(),
                                                this.docx_doc.is_some() || this.md_doc.is_some() || this.deck.is_some(),
                                                this.full_spans.len()
                                            );
                                        }
                                        if this.sheet_book.is_some() {
                                            // xlsx：滚到命中格并选中（sheet/行/列）。
                                            this.snippet_window = w;
                                            let at = this.sheet_hit_at(w);
                                            {
                                                use std::io::Write as _;
                                                let _ = writeln!(
                                                    std::io::stderr(),
                                                    "[xlsx-click] w={w} at={at:?} focus={}",
                                                    this.sheet_book
                                                        .as_ref()
                                                        .map(|b| b.focus_sheet)
                                                        .unwrap_or(0)
                                                );
                                            }
                                            if let Some((si, r, c)) = at {
                                                this.goto_sheet_cell(si, r, c);
                                            }
                                        } else if this.preview.pdf.is_some() {
                                            // PDF：跳到该命中所在页（页内全部命中高亮）。
                                            this.goto_pdf_hit(entry_idx, w, cx);
                                        } else if this.docx_doc.is_some()
                                            || this.md_doc.is_some()
                                            || this.deck.is_some()
                                            || !this.full_text.is_empty()
                                        {
                                            // 文档侧命中：列表与高亮同源，直接滚到对应块。
                                            this.snippet_window = w;
                                            this.scroll_to_hit(w);
                                        } else {
                                            this.fetch_snippet_window(entry_idx, w, true, cx);
                                        }
                                        this.list_vscroll
                                            .scroll_to_item(i, gpui_kit::ScrollStrategy::Center);
                                        cx.notify();
                                    });
                                })
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .w(px(38.))
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_xs()
                                        .text_color(tokens_copy.text_tertiary)
                                        .child(format!("{}", w + 1)),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(3.))
                                        .rounded_sm()
                                        .text_xs()
                                        .text_color(badge_color)
                                        .when(*exact, |d| d.bg(tokens_copy.row_selected))
                                        .child(badge_text),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_xs()
                                        .text_color(if selected {
                                            tokens_copy.text_primary
                                        } else {
                                            tokens_copy.text_secondary
                                        })
                                        .child({
                                            StyledText::new(text).with_highlights(
                                                ranges.into_iter().map(|r| {
                                                    (
                                                        r,
                                                        HighlightStyle {
                                                            background_color: Some(
                                                                tokens_copy.hit_bg,
                                                            ),
                                                            color: Some(tokens_copy.hit_fg),
                                                            ..Default::default()
                                                        },
                                                    )
                                                }),
                                            )
                                        }),
                                )
                                .into_any_element(),
                        );
                    }
                }
            }
            out
        };

        let list = gpui_kit::uniform_list("snippet-hit-rows", count, processor)
            .track_scroll(&self.list_vscroll)
            .w_full()
            .h_full();

        // 吸顶分组头：按「当前可见首行」找所属分组（不需要把组头做成 row）。
        // uniform_list 的 base_handle 只维护像素偏移（不填 child_bounds），
        // 所以用 offset / 行高算首行，而不是 logical_scroll_top()（恒为 0）。
        let first = {
            let st = self.list_vscroll.0.borrow();
            let off = st.base_handle.offset().y.as_f32();
            let mut idx = ((-off) / LIST_ROW_H).floor().max(0.0) as usize;
            if let Some(d) = st.deferred_scroll_to_item.as_ref() {
                idx = idx.max(d.item_index);
            }
            idx.min(count.saturating_sub(1))
        };
        // 第一行本身是分组头时不需要吸顶条（组头就在眼前，避免出现两行一样
        // 的内容；也避免盖住组头后三角点不到）。
        let at_group_header = self.list_groups.iter().any(|g| g.row == first);
        let sticky = if at_group_header {
            None
        } else {
            self.list_groups
                .partition_point(|g| g.row <= first)
                .checked_sub(1)
                .and_then(|i| self.list_groups.get(i))
                .cloned()
        };

        // 覆盖式吸顶：只盖住「命中行」（组头行时上面已判空），所以折叠三角
        // 永远点得到，也不会出现两行相同内容。
        let mut host = div()
            .relative()
            .w_full()
            .h_full()
            .min_h_0()
            .min_w_0()
            .child(list)
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .w(px(12.))
                    .child(
                        Scrollbar::vertical(&self.list_vscroll)
                            .viewport_from_layout()
                            .mode(ScrollbarMode::Always)
                            .styles(|styles| {
                                styles
                                    .track(|style| style.bg(tokens.border_soft))
                                    .thumb(|style| style.bg(tokens.text_tertiary))
                                    .thumb_hover(|style| style.bg(tokens.text_secondary))
                                    .thumb_active(|style| style.bg(tokens.accent))
                            }),
                    ),
            );
        if let Some(g) = sticky {
            host = host.child(self.sticky_group_bar(&g, tokens_copy, cx));
        }
        host.into_any_element()
    }

    /// 按需取指定窗口的摘要（选中行补取 + 上一个/下一个翻页共用）。
    /// window==0 时同时回填行内摘要；总是刷新预览卡；总数回填供翻页按钮用。
    /// force=true（用户点了翻页）时无视 tab 锁；自动补取只在未锁定时抢回激活态。
    fn fetch_snippet_window(
        &mut self,
        entry_idx: u32,
        window: usize,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.mode != ViewMode::Search || self.preview_file.is_some() {
            return;
        }
        if !self.session.read(cx).settings.content_snippet {
            return;
        }
        let sent = self.effective_query(cx);
        if !sent.to_ascii_lowercase().contains("content:") {
            return;
        }
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentSnippets {
                        query: sent,
                        entry_indices: vec![entry_idx],
                        window,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let Ok(findx2_ipc::IpcResponse::ContentSnippets { snippets }) = result
            else {
                return;
            };
            let Some(s) = snippets.into_iter().find(|s| s.entry_idx == entry_idx) else {
                return;
            };
            if s.html.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != search_gen_at_req {
                    return;
                }
                if window == 0 {
                    if let Some(h) = this.hits.iter_mut().find(|h| h.entry_idx == entry_idx) {
                        h.snippet = s.html.clone();
                        h.snippet_window = s.window;
                        h.snippet_total = s.total;
                    }
                }
                if this
                    .active_workspace_hit()
                    .is_some_and(|h| h.entry_idx == entry_idx)
                {
                    this.preview_snippet = s.html;
                    this.snippet_window = s.window;
                    this.snippet_total = s.total;
                    if (force || !this.preview_snippet_lock)
                        && !this
                            .active_workspace_hit()
                            .is_some_and(|hit| preview::is_media_path(&hit.path))
                    {
                        this.preview_snippet_view = true;
                    }
                    // 摘要里的 <b> 片段是 service 真正的命中词：用它重算 xlsx 命中，
                    // 解决「整词 needles 与分词命中口径不一致导致表格不高亮」。
                    this.recompute_sheet_hits(cx);
                    this.sync_table(false, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// AnyTXT 式编号命中列表：一次拉全窗（cap 50，service 侧钳制），点击行即跳窗。
    /// 复用单窗缓存（service 侧拉全窗时顺手写入），翻页按钮仍走原单窗通道。
    /// 新目标/新查询时面板与缓存一起清空（见 request_preview）。
    fn fetch_snippet_list(&mut self, entry_idx: u32, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Search || self.preview_file.is_some() {
            return;
        }
        if !self.session.read(cx).settings.content_snippet {
            return;
        }
        if self.snippet_list_loading {
            return;
        }
        let sent = self.effective_query(cx);
        if !sent.to_ascii_lowercase().contains("content:") {
            return;
        }
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        let model_gen_at_req = self.model_gen;
        self.snippet_list_loading = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentSnippetsAll {
                        query: sent,
                        entry_index: entry_idx,
                        cap: 50,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let _ = this.update(cx, |this, cx| {
                // 目标已切走：晚到的旧列表必须丢弃（否则右侧列表卡在上一个文件）。
                if this.search_gen != search_gen_at_req || this.model_gen != model_gen_at_req {
                    return;
                }
                this.snippet_list_loading = false;
                let Ok(findx2_ipc::IpcResponse::ContentSnippets { snippets }) = result
                else {
                    return;
                };
                // 只收本 entry 的窗（service 原样回显 entry_idx；防御性过滤）。
                let mut list: Vec<(usize, String)> = snippets
                    .into_iter()
                    .filter(|s| s.entry_idx == entry_idx)
                    .map(|s| (s.window, s.html))
                    .collect();
                list.sort_by_key(|(w, _)| *w);
                list.dedup_by_key(|(w, _)| *w);
                if list.is_empty() {
                    cx.notify();
                    return;
                }
                this.snippet_list = list;
                this.snippet_list_open = true;
                this.refresh_list_cache(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 全文文本预览：命中上下文升级用，选中即取一次，service 侧缓存；
    /// 超大/失败回空文本（调用方回退摘要展示）。
    fn fetch_full_text(&mut self, entry_idx: u32, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Search || self.preview_file.is_some() {
            return;
        }
        if !self.session.read(cx).settings.content_snippet {
            return;
        }
        let sent = self.effective_query(cx);
        if !sent.to_ascii_lowercase().contains("content:") {
            return;
        }
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        let model_gen_at_req = self.model_gen;
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentFullText {
                        query: sent,
                        entry_index: entry_idx,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let Ok(findx2_ipc::IpcResponse::ContentFullText {
                text,
                spans,
                total,
                truncated,
            }) = result
            else {
                return;
            };
            if text.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != search_gen_at_req || this.model_gen != model_gen_at_req {
                    return;
                }
                if this
                    .active_workspace_hit()
                    .is_some_and(|h| h.entry_idx == entry_idx)
                {
                    this.full_text = text;
                    this.full_spans = spans;
                    this.full_total = total;
                    this.full_truncated = truncated;
                    this.rebuild_text_view();
                    // 全文到了：用命中词在 docx.plain 内重新定位（拼音已对齐到汉字）。
                    this.recompute_docx_hits(cx);
                    this.recompute_deck_hits(cx);
                    // xlsx 命中也用全文命中词重算（比摘要窗口的 <b> 更准）。
                    this.recompute_sheet_hits(cx);
                    this.refresh_list_cache(cx);
                    cx.notify();
                    this.maybe_auto_first_hit(cx);
                }
            });
        })
        .detach();
    }

    /// pptx 幻灯片解析（按页分组 + 命中高亮）：quick-xml 纯 Rust。
    fn fetch_deck(&mut self, path: String, cx: &mut Context<Self>) {
        self.deck = None;
        self.deck_hits.clear();
        self.deck_scroll = gpui_kit::UniformListScrollHandle::new();
        self.sheet_selected = None;
        self.content_loading = true;
        let q = self.effective_query(cx);
        let needles = crate::docx_blocks::content_needles_of(&q);
        let model_gen_at_req = self.model_gen;
        let legacy_ppt = path.to_ascii_lowercase().ends_with(".ppt");
        cx.spawn(async move |this, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let r = if legacy_ppt {
                    crate::pptx_blocks::parse_ppt(&path)
                } else {
                    crate::pptx_blocks::parse(&path)
                };
                let _ = tx.send(r);
            });
            let parsed = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.model_gen != model_gen_at_req {
                    return;
                }
                this.content_loading = false;
                if let Ok(Ok(deck)) = parsed {
                    this.deck_hits = crate::docx_blocks::match_hits_multi(&deck.plain, &needles);
                    this.deck = Some(std::sync::Arc::new(deck));
                    this.refresh_list_cache(cx);
                    cx.notify();
                    this.maybe_auto_first_hit(cx);
                }
            });
        })
        .detach();
    }

    /// xlsx 工作簿解析（命中上下文表格自绘）：calamine 纯 Rust。
    /// 解析阶段只读单元格（不做命中检测），命中由 `recompute_sheet_hits` 另算，
    /// 避免「3 万格 × N 词 × 逐字拼音」把加载拖慢一个数量级。
    /// CSV/TSV 表格预览：后台嗅探分隔符 + 分块解析，复用 xlsx 网格渲染。
    fn fetch_csv_table(&mut self, path: String, cx: &mut Context<Self>) {
        self.sheet_book = None;
        self.content_loading = true;
        let model_gen_at_req = self.model_gen;
        cx.spawn(async move |this, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let r = crate::csv_table::load(&path).map(|t| t.into_workbook());
                let _ = tx.send(r);
            });
            let parsed = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.model_gen != model_gen_at_req {
                    return;
                }
                this.content_loading = false;
                if let Ok(Ok(wb)) = parsed {
                    this.sheet_book = Some(wb);
                    this.recompute_sheet_hits(cx);
                    cx.notify();
                    this.maybe_auto_first_hit(cx);
                }
            });
        })
        .detach();
    }

    fn fetch_sheet(&mut self, path: String, cx: &mut Context<Self>) {
        self.sheet_book = None;
        self.content_loading = true;
        // 阶段一：首屏快照（只读前 1200 行），立刻出表格。
        // 阶段二：后台全量（大表十几秒），把整张表补全（不截断）。
        let model_gen_at_req = self.model_gen;
        // 老式 .xls（BIFF8）：calamine 一次读完，直接进同一套表格视图。
        if path.to_ascii_lowercase().ends_with(".xls") {
            let path_xls = path.clone();
            cx.spawn(async move |this, cx| {
                let (tx, rx) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(crate::xlsx_blocks::parse_xls(&path_xls));
                });
                let parsed = rx.await;
                let _ = this.update(cx, |this, cx| {
                    if this.model_gen != model_gen_at_req {
                        return;
                    }
                    this.content_loading = false;
                    if let Ok(Ok(mut wb)) = parsed {
                        let words = this.hit_words(cx);
                        crate::xlsx_blocks::recompute_hits(&mut wb, &words);
                        eprintln!(
                            "[ql] sheet ready sheets={}",
                            wb.sheets.len()
                        );
                        this.sheet_book = Some(wb);
                        this.refresh_list_cache(cx);
                        cx.notify();
                        this.maybe_auto_first_hit(cx);
                    }
                });
            })
            .detach();
            return;
        }
        let path_fast = path.clone();
        let path_full = path.clone();
        let path_fast_for_update = path.clone();
        let path_full_for_update = path.clone();
        cx.spawn(async move |this, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(crate::xlsx_blocks::parse_fast(&path_fast));
            });
            let parsed = rx.await;
            let _ = this.update(cx, |this, cx| {
                // 浮层和面板共用同一份模型：只要路径还是当前预览目标，
                // 就不能因为身份核对的代际变化把结果丢掉。
                let still_target = this
                    .preview
                    .meta
                    .as_ref()
                    .is_some_and(|m| m.path == path_fast_for_update);
                if this.model_gen != model_gen_at_req && !still_target {
                    eprintln!("[ql] sheet discarded gen mismatch");
                    return;
                }
                this.content_loading = false;
                if let Ok(Ok(mut wb)) = parsed {
                    let words = this.hit_words(cx);
                    crate::xlsx_blocks::recompute_hits(&mut wb, &words);
                    eprintln!("[ql] sheet ready sheets={}", wb.sheets.len());
                    this.sheet_book = Some(wb);
                    this.refresh_list_cache(cx);
                    cx.notify();
                    this.maybe_auto_first_hit(cx);
                }
            });

            let (tx2, rx2) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx2.send(crate::xlsx_blocks::parse_full(&path_full));
            });
            let full = rx2.await;
            let _ = this.update(cx, |this, cx| {
                // 用户可能已经切走：大表全扫要十几秒，晚到的结果必须丢弃。
                // 但只要路径仍是当前预览目标，代际变化不该作废全表结果
                //（否则表里会一直显示「未加载行」）。
                let still_target = this
                    .preview
                    .meta
                    .as_ref()
                    .is_some_and(|m| m.path == path_full_for_update);
                if this.model_gen != model_gen_at_req && !still_target {
                    return;
                }
                this.content_loading = false;
                if let Ok(Ok(mut wb)) = full {
                    let words = this.hit_words(cx);
                    crate::xlsx_blocks::recompute_hits(&mut wb, &words);
                    this.sheet_book = Some(wb);
                    this.refresh_list_cache(cx);
                    cx.notify();
                    this.maybe_auto_first_hit(cx);
                    // 全扫替换模型后行索引可能变化：优先保持已有选中格，
                    // 否则补一次「首个命中格」定位（命中在首屏 1200 行之外时，
                    // 首屏快照那次没有命中可跳，这里才拿到）。
                    if let Some((r, c)) = this.sheet_selected {
                        let si = this
                            .sheet_book
                            .as_ref()
                            .map(|b| b.focus_sheet)
                            .unwrap_or(0);
                        this.goto_sheet_cell(si, r, c);
                        cx.notify();
                    } else if let Some((si, r, c)) = this.sheet_hit_at(0) {
                        this.goto_sheet_cell(si, r, c);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// 全局第 w 个命中格 (sheet, row, col)：与列表/翻页同一顺序、不分配文本。
    fn sheet_hit_at(&self, w: usize) -> Option<(usize, usize, usize)> {
        let book = self.sheet_book.as_ref()?;
        let mut base = 0usize;
        for (si, sh) in book.sheets.iter().enumerate() {
            if w < base + sh.hits.len() {
                let (r, c) = sh.hits[w - base];
                return Some((si, r, c));
            }
            base += sh.hits.len();
        }
        None
    }

    /// 列表里展开/收起某个 sheet 分组。
    fn toggle_list_sheet(&mut self, si: usize, cx: &mut Context<Self>) {
        if !self.list_collapsed.remove(&si) {
            self.list_collapsed.insert(si);
        }
        self.refresh_list_cache(cx);
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[list-toggle] si={si} collapsed={} rows={}",
                self.list_collapsed.contains(&si),
                self.list_rows.len()
            );
        }
        cx.notify();
    }

    /// 切换预览当前 sheet（页签 / 分组名共用）：回到该 sheet 顶部，
    /// 并收/展开无关分组后把列表滚到该 sheet 的分组头。
    fn select_sheet(&mut self, si: usize, cx: &mut Context<Self>) {
        let Some(book) = self.sheet_book.as_mut() else {
            return;
        };
        if si >= book.sheets.len() {
            return;
        }
        book.focus_sheet = si;
        self.sheet_selected = None;
        self.sheet_scroll_to = Some((0, 0));
        self.sheet_scroll
            .scroll_to_item(0, gpui_kit::ScrollStrategy::Top);
        self.sheet_hscroll
            .set_offset(gpui::point(gpui::px(0.), gpui::px(0.)));
        self.list_collapsed.remove(&si);
        self.refresh_list_cache(cx);
        if let Some(pos) = self
            .list_rows
            .iter()
            .position(|r| matches!(r, HitListRow::Group { si: g, .. } if *g == si))
        {
            self.list_vscroll
                .scroll_to_item(pos, gpui_kit::ScrollStrategy::Top);
        }
        cx.notify();
    }

    /// 吸顶分组头（样式与列表里的分组行一致）。
    fn sticky_group_bar(
        &self,
        g: &ListGroup,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let si = g.si;
        let collapsed = self.list_collapsed.contains(&si);
        let active = self
            .sheet_book
            .as_ref()
            .is_some_and(|b| b.focus_sheet == si);
        let label = if active {
            format!("{}  （{} 个结果）  · 当前", g.name, g.count)
        } else {
            format!("{}  （{} 个结果）", g.name, g.count)
        };
        let e_toggle = cx.entity();
        let e_select = cx.entity();
        h_flex()
            .absolute()
            .left(px(0.))
            .right(px(12.))
            .top(px(0.))
            .h(px(LIST_ROW_H))
            .items_center()
            .gap(px(4.))
            .px_2()
            .bg(tokens.surface_raised)
            .border_b_1()
            .border_color(tokens.border_soft)
            .text_xs()
            .when(active, |d| {
                d.text_color(tokens.accent)
                    .font_weight(FontWeight::BOLD)
            })
            .when(!active, |d| d.text_color(tokens.text_secondary))
            .child(
                div()
                    .id(SharedString::from(format!("sticky-group-toggle-{si}")))
                    .w(px(14.))
                    .cursor_pointer()
                    .hover(|d| d.text_color(tokens.text_primary))
                    .child(if collapsed { "▸" } else { "▾" })
                    .on_click(move |_, _, cx| {
                        e_toggle.update(cx, |this, cx| this.toggle_list_sheet(si, cx));
                    }),
            )
            .child(
                div()
                    .id(SharedString::from(format!("sticky-group-{si}")))
                    .flex_1()
                    .min_w_0()
                    .cursor_pointer()
                    .hover(|d| d.text_color(tokens.text_primary))
                    .child(label)
                    .on_click(move |_, _, cx| {
                        e_select.update(cx, |this, cx| this.select_sheet(si, cx));
                    }),
            )
            .into_any_element()
    }

    /// 预览上方的 sheet 页签（可点击切换）。
    fn sheet_tabs_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let Some(book) = self.sheet_book.as_ref() else {
            return div().into_any_element();
        };
        let mut row = h_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(2.))
            .px_2()
            .py(px(3.));
        for (i, sh) in book.sheets.iter().enumerate() {
            let active = i == book.focus_sheet;
            let label = if sh.hits.is_empty() {
                sh.name.clone()
            } else {
                format!("{} ({})", sh.name, sh.hits.len())
            };
            let entity = cx.entity();
            row = row.child(
                div()
                    .id(SharedString::from(format!("sheet-tab-{i}")))
                    .px_2()
                    .py(px(2.))
                    .rounded_sm()
                    .text_xs()
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(tokens.row_selected)
                            .text_color(tokens.text_primary)
                            .font_weight(FontWeight::BOLD)
                    })
                    .when(!active, |d| {
                        d.text_color(tokens.text_secondary)
                            .hover(|d| d.bg(tokens.hover))
                    })
                    .child(label)
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |this, cx| this.select_sheet(i, cx));
                    }),
            );
        }
        row.into_any_element()
    }

    /// 跳到 PDF 第 h 个命中所在的页（与摘要窗口同序）。
    /// 页号表按 (entry, search_gen) 缓存，第一次请求后本地直接命中。
    fn goto_pdf_hit(&mut self, entry_idx: u32, h: usize, cx: &mut Context<Self>) {
        self.snippet_window = h;
        self.pdf_scroll_to = Some(h);
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[pdf] goto entry={entry_idx} h={h} cur_page={} cached={}",
                self.pdf_options.page,
                self.pdf_hit_pages.is_some()
            );
        }
        if let Some((e, g, pages)) = self.pdf_hit_pages.as_ref() {
            if *e == entry_idx && *g == self.search_gen {
                let page = pages.get(h).copied().unwrap_or(0);
                if self.preview.pdf.is_some()
                    && self.pdf_options.page == page
                    && self.preview.pdf.map(|p| p.page) == Some(page)
                {
                    // 已经在目标页：只滚到命中框。
                    self.pdf_jump_pending = None;
                    cx.notify();
                    return;
                }
                self.pdf_options.page = page;
                // 位图还没加载完也先记下目标页，加载完成回调会再进来一次。
                self.pdf_jump_pending = Some((entry_idx, h));
                self.request_preview(cx, false);
                // request_preview 会用搜索命中的 snippet_window 覆盖，重置回目标命中。
                self.snippet_window = h;
                cx.notify();
                return;
            }
        }
        if self.pdf_jump_pending == Some((entry_idx, h)) {
            return; // 同目标请求在途
        }
        let sent = self.effective_query(cx);
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        self.pdf_jump_pending = Some((entry_idx, h));
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentPdfHitPages {
                        query: sent,
                        entry_index: entry_idx,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let Ok(findx2_ipc::IpcResponse::ContentPdfHitPages { pages }) = result else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != search_gen_at_req {
                    return;
                }
                if this.pdf_jump_pending.take() != Some((entry_idx, h)) {
                    return;
                }
                if !this
                    .active_workspace_hit()
                    .is_some_and(|hit| hit.entry_idx == entry_idx)
                {
                    return;
                }
                this.pdf_hit_pages =
                    Some((entry_idx, search_gen_at_req, std::rc::Rc::new(pages)));
                this.goto_pdf_hit(entry_idx, h, cx);
            });
        })
        .detach();
    }

    /// 点 xlsx 列表项：滚到该行并选中该格。
    fn goto_sheet_cell(&mut self, sheet_idx: usize, row: usize, col: usize) {
        if let Some(book) = self.sheet_book.as_mut() {
            book.focus_sheet = sheet_idx;
        }
        self.sheet_selected = Some((row, col));
        self.sheet_scroll_to = Some((row, col));
        // 浮层向下展开会占很多行：把命中行「尽量往上滚」（放在顶部下 1 行），
        // 这样浮层能完整显示，不用把网格滚到底才看得见。
        self.sheet_scroll.scroll_to_item_strict_with_offset(
            row,
            gpui_kit::ScrollStrategy::Top,
            1,
        );
    }

    /// 把 PDF 页面视图滚到「当前命中框」附近（命中框可能在同一页多次出现）。
    fn apply_pdf_scroll(&mut self) {
        let (Some(pdf), Some(h)) = (self.preview.pdf, self.pdf_scroll_to) else {
            return;
        };
        let Some((entry, g, pages)) = self.pdf_hit_pages.as_ref() else {
            return;
        };
        if *g != self.search_gen {
            return;
        }
        let Some(hit) = self.active_workspace_hit() else {
            return;
        };
        if *entry != hit.entry_idx {
            return;
        }
        if pages.get(h).copied() != Some(pdf.page) {
            return;
        }
        let Some(first) = pages.iter().position(|&p| p == pdf.page) else {
            return;
        };
        let bi = h.saturating_sub(first);
        let vh = self.pdf_scroll.bounds().size.height.as_f32();
        let Some(r) = self.preview.pdf_highlights.get(bi).cloned() else {
            // 框还没回来（本页框是异步取的）：保留待办，下一帧再试。
            return;
        };
        if vh <= 1.0 {
            // 页面视图还没布局出来：set_offset 会被首次布局清掉，保留待办。
            return;
        }
        let width = if self.preview_options.fit_width {
            (self.actual_preview_width - 24.).max(120.)
        } else {
            pdf.width * self.preview_options.zoom
        };
        let height = width * pdf.height / pdf.width.max(1.);
        let y = r[1] * height / pdf.height.max(1.);
        let target = (y - vh * 0.3).max(0.0);
        self.pdf_scroll
            .set_offset(gpui::point(gpui::px(0.), gpui::px(-target)));
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[pdf-scroll] h={h} box_y={y:.1} vh={vh:.1} target={target:.1}"
            );
        }
        self.pdf_scroll_to = None;
    }

    /// 应用待定位的命中格：纵向滚到行 + 横向把命中列滚进视口。
    /// 必须在 render 里调用：此时能拿到上一帧的真实视口宽，
    /// set_offset 才不会被首次布局（宽=0）覆盖成 0。
    fn apply_sheet_scroll_to(&mut self) {
        let Some((_row, col)) = self.sheet_scroll_to else {
            return;
        };
        let vw = self.sheet_hscroll.bounds().size.width.as_f32();
        if vw <= 1.0 {
            // 还没布局出来：保留待办，下一帧再试。
            return;
        }
        self.sheet_scroll_to = None;
        let x = crate::ui::rich_view::SHEET_GUTTER_W
            + crate::ui::rich_view::SHEET_CELL_W * col as f32;
        // 命中列落在视口左侧 1/3 附近（列宽固定，可直接算）。
        // 注意偏移是**负数**（向左滚）：写成 (x - vw*0.3).min(0) 会把所有
        // 正数目标夹成 0 —— 这正是「横向不跳转」的根因。
        let target = (vw * 0.3 - x).min(0.0);
        self.sheet_hscroll
            .set_offset(gpui::point(gpui::px(target), gpui::px(0.0)));
    }

    /// 实际命中词，按可信度排序：
    /// 1) **全文命中区间**（service 在原文里真正匹配到的片段，最准）
    /// 2) 查询词（整词）
    /// 3) 摘要 `<b>` 片段（兜底——注意它只是窗口，可能含"山东"这类邻近噪声词，
    ///    所以只在 1/2 都没有时才用）
    fn hit_words(&self, cx: &mut Context<Self>) -> Vec<String> {
        let mut words: Vec<String> = Vec::new();
        if !self.full_text.is_empty() && !self.full_spans.is_empty() {
            for &[a, b] in self.full_spans.iter().take(64) {
                if b <= a || b > self.full_text.len() {
                    continue;
                }
                if let Some(w) = self.full_text.get(a..b) {
                    let w = w.trim();
                    if !w.is_empty() && w.len() <= 64 {
                        words.push(w.to_string());
                    }
                }
            }
        }
        let q = self.effective_query(cx);
        words.extend(crate::docx_blocks::content_needles_of(&q));
        if words.is_empty() {
            let (plain, ranges) = search_logic::snippet_plain_and_ranges(&self.preview_snippet);
            for r in ranges.iter().take(16) {
                if let Some(w) = plain.get(r.clone()) {
                    let w = w.trim();
                    if !w.is_empty() && w.len() <= 64 {
                        words.push(w.to_string());
                    }
                }
            }
        }
        words.sort();
        words.dedup();
        words.truncate(32);
        words
    }

    /// 摘要到达后重算 xlsx 命中（与 `hit_words` 同源）。
    fn recompute_sheet_hits(&mut self, cx: &mut Context<Self>) {
        if self.sheet_book.is_none() {
            return;
        }
        let words = self.hit_words(cx);
        let mut total_hits = 0usize;
        if let Some(wb) = self.sheet_book.as_mut() {
            crate::xlsx_blocks::recompute_hits(wb, &words);
            total_hits = wb.sheets.iter().map(|s| s.hits.len()).sum();
        }
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[sheet] words={words:?} hits={total_hits} full_text_len={} full_spans={}",
                self.full_text.len(),
                self.full_spans.len()
            );
        }
        self.refresh_list_cache(cx);
    }

    /// md 块解析（命中上下文自绘用）：pulldown-cmark 纯 Rust，毫秒级。
    fn fetch_md_blocks(&mut self, path: String, cx: &mut Context<Self>) {
        self.md_doc = None;
        self.md_hits.clear();
        self.sheet_book = None;
        self.content_loading = true;
        let model_gen_at_req = self.model_gen;
        cx.spawn(async move |this, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let r = std::fs::read_to_string(&path)
                    .map(|text| crate::markdown_blocks::parse(&text))
                    .map_err(|e| e.to_string());
                let _ = tx.send(r);
            });
            let parsed = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.model_gen != model_gen_at_req {
                    return;
                }
                this.content_loading = false;
                if let Ok(Ok(doc)) = parsed {
                    this.md_doc = Some(doc);
                    this.recompute_md_hits(cx);
                    cx.notify();
                    this.maybe_auto_first_hit(cx);
                }
            });
        })
        .detach();
    }

    /// md 命中：用查询词在 md.plain 内自算（字面 + 拼音）。
    fn recompute_md_hits(&mut self, cx: &mut Context<Self>) {
        self.md_hits.clear();
        let Some(doc) = self.md_doc.as_ref() else {
            return;
        };
        let q = self.effective_query(cx);
        let needles = crate::docx_blocks::content_needles_of(&q);
        if needles.is_empty() {
            return;
        }
        self.md_hits = crate::docx_blocks::match_hits_multi(&doc.plain, &needles);
        self.refresh_list_cache(cx);
    }

    /// docx 富文本块解析（命中上下文自绘用）：纯 Rust、进程内，约 90ms。
    /// 后台线程解析，不卡 UI；代际校验防止旧结果覆盖新目标。
    fn fetch_docx_blocks(&mut self, path: String, cx: &mut Context<Self>) {
        self.docx_gen = self.docx_gen.wrapping_add(1);
        let req_gen = self.docx_gen;
        let model_gen_at_req = self.model_gen;
        self.content_loading = true;
        self.docx_doc = None;
        self.docx_hits.clear();
        self.docx_focus = None;
        self.md_doc = None;
        self.md_hits.clear();
        let legacy_doc = path.to_ascii_lowercase().ends_with(".doc");
        cx.spawn(async move |this, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let r = if legacy_doc {
                    crate::docx_blocks::parse_legacy_doc(&path)
                } else {
                    crate::docx_blocks::parse(&path)
                };
                let _ = tx.send(r);
            });
            let parsed = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.docx_gen != req_gen || this.model_gen != model_gen_at_req {
                    return;
                }
                this.content_loading = false;
                match parsed {
                    Ok(Ok(doc)) => {
                        // 未测量项按 0 高会让滚动条/跳转失真，先给统一高度提示。
                        let hint = doc.avg_block_height();
                        this.docx_avg_h = hint;
                        this.docx_hint_restored = false;
                        let doc = std::sync::Arc::new(doc);
                        this.docx_list
                            .reset_with_uniform_height(doc.blocks.len(), gpui::px(hint));
                        this.docx_doc = Some(doc);
                        this.recompute_docx_hits(cx);
                    this.recompute_deck_hits(cx);
                        cx.notify();
                        this.maybe_auto_first_hit(cx);
                    }
                    _ => {
                        // 解析失败：保持 None，渲染回退到纯文本列。
                        this.docx_doc = None;
                    }
                }
            });
        })
        .detach();
    }

    /// 用查询词在 docx.plain 内自算命中（字面 + 拼音对齐）。
    /// 不依赖 service 的 full_spans：两套文本提取器的空白/表格顺序不同，
    /// 跨提取器按字节定位会失败（这是此前"命中列表有、文档内无高亮"的根因）。
    /// Recompute PPTX hit ranges after the query/full text arrives; without
    /// this the deck kept the needles from selection time and later content
    /// searches showed no highlight.
    fn recompute_deck_hits(&mut self, cx: &mut Context<Self>) {
        self.deck_hits.clear();
        let Some(deck) = self.deck.as_ref() else {
            return;
        };
        let q = self.effective_query(cx);
        let needles = crate::docx_blocks::content_needles_of(&q);
        if needles.is_empty() {
            return;
        }
        self.deck_hits = crate::docx_blocks::match_hits_multi(&deck.plain, &needles);
    }

    fn recompute_docx_hits(&mut self, cx: &mut Context<Self>) {
        self.docx_hits.clear();
        let Some(doc) = self.docx_doc.as_ref() else {
            return;
        };
        let q = self.effective_query(cx);
        let needles = crate::docx_blocks::content_needles_of(&q);
        if needles.is_empty() {
            return;
        }
        self.docx_hits = crate::docx_blocks::match_hits_multi(&doc.plain, &needles);
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[docx] query={:?} needles={:?} hits={} plain_len={}",
                q,
                needles,
                self.docx_hits.len(),
                doc.plain.len()
            );
        }
        // 命中定位：默认跳到第一处，避免长文档打开在开头看不到命中。
        self.docx_focus = self
            .docx_hits
            .first()
            .and_then(|r| doc.block_of_offset(r.start));
        self.refresh_list_cache(cx);
    }

    /// 取自渲染 PDF 当前页的命中框（高亮黄框用；失败/无命中静默无高亮）。
    fn fetch_pdf_boxes(&mut self, entry_idx: u32, page: u32, path: String, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Search || self.preview_file.is_some() {
            return;
        }
        let sent = self.effective_query(cx);
        if !sent.to_ascii_lowercase().contains("content:") {
            return;
        }
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentPdfBoxes {
                        query: sent,
                        entry_index: entry_idx,
                        page,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let Ok(findx2_ipc::IpcResponse::ContentPdfBoxes {
                rects,
                page_w: _,
                page_h: _,
            }) = result
            else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != search_gen_at_req {
                    return;
                }
                let cur = this.preview.pdf.map(|p| p.page);
                let cur_path = this.preview.meta.as_ref().map(|m| m.path.clone());
                if cur == Some(page) && cur_path.as_deref() == Some(path.as_str()) {
                    this.preview.pdf_highlights = rects;
                    this.preview.pdf_hl_page = Some(page);
                    this.preview.pdf_hl_path = Some(path);
                    this.preview.pdf_hl_gen = Some(search_gen_at_req);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 图片 OCR 命中框（归一化坐标；失败/未启用/无命中静默无高亮）。
    fn fetch_image_boxes(&mut self, entry_idx: u32, path: String, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Search || self.preview_file.is_some() {
            return;
        }
        let sent = self.effective_query(cx);
        if !sent.to_ascii_lowercase().contains("content:") {
            return;
        }
        let (endpoint, ipc) = self
            .session
            .read_with(cx, |s, _| (s.endpoint.clone(), s.ipc.clone()));
        let search_gen_at_req = self.search_gen;
        cx.spawn(async move |this, cx| {
            let result = ipc
                .request(
                    endpoint,
                    findx2_ipc::IpcRequest::ContentImageBoxes {
                        query: sent,
                        entry_index: entry_idx,
                    },
                )
                .await
                .unwrap_or_else(|_| Err("IPC 通道已关闭".into()));
            let Ok(findx2_ipc::IpcResponse::ContentImageBoxes { rects }) = result else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != search_gen_at_req {
                    return;
                }
                let cur_path = this.preview.meta.as_ref().map(|m| m.path.clone());
                if cur_path.as_deref() == Some(path.as_str()) {
                    this.preview.image_highlights = rects;
                    this.preview.image_hl_path = Some(path);
                    this.preview.image_hl_gen = Some(search_gen_at_req);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 当前目录里可连续浏览的图片行（保持列表顺序）。
    fn image_rows(&self) -> Vec<usize> {
        if self.workspace.mode != ViewMode::Directory {
            return Vec::new();
        }
        self.workspace
            .rows
            .iter()
            .enumerate()
            .filter(|(_, h)| {
                !h.is_directory
                    && std::path::Path::new(&h.name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| crate::preview::is_image_ext(&e.to_ascii_lowercase()))
                        .unwrap_or(false)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// 当前图片在目录图片列表里的位置：(序号, 总数)，序号从 1 开始。
    fn image_position(&self) -> Option<(usize, usize)> {
        let rows = self.image_rows();
        let selected = self.workspace.selected?;
        let pos = rows.iter().position(|&r| r == selected)?;
        Some((pos + 1, rows.len()))
    }

    /// 上一张 / 下一张：沿目录图片列表循环选择，并把浮层预览切过去。
    fn quicklook_step_media(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Directory || self.preview.kind != PreviewKind::Image {
            return;
        }
        let rows = self.image_rows();
        if rows.is_empty() {
            return;
        }
        let current = self
            .workspace
            .selected
            .and_then(|c| rows.iter().position(|&r| r == c));
        let Some(next) = crate::preview::step_media_position(current, rows.len(), delta) else {
            return;
        };
        let ix = rows[next];
        self.workspace_select(ix, cx);
        self.workspace.table.update(cx, |t, cx| {
            t.set_selected_row(ix, cx);
            t.scroll_to_row(ix, cx);
        });
        // 右栏关着时 preview_active_selection 不装载；浮层必须显式加载。
        if self.quicklook {
            self.request_preview(cx, false);
        }
        cx.notify();
    }

    /// 图片预览工具条：与 PDF 页操作条同一套 20x24 ghost 图标按钮。
    fn render_image_toolbar(&self, state: &PreviewState, cx: &Context<Self>) -> AnyElement {
        let (position, total) = self.image_position().unwrap_or((0, 0));
        let has_list = total > 0;
        h_flex()
            .gap(px(2.))
            .items_center()
            .child(
                Button::new("img-prev-file")
                    .ghost()
                    .icon(Icon::default().path("icons/chevrons-left.svg"))
                    .tooltip("上一张图片（←）")
                    .accessibility_label("上一张图片")
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .disabled(!has_list || !self.preview_state_is_current(state))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.quicklook_step_media(-1, cx)
                    })),
            )
            .child(
                div()
                    .id("image-position-counter")
                    .role(gpui_kit::accesskit::Role::Label)
                    .aria_label(format!("第 {position} / {total} 张图片"))
                    .w(px(38.))
                    .text_xs()
                    .whitespace_nowrap()
                    .child(if has_list {
                        format!("{position}/{total}")
                    } else {
                        "—/—".into()
                    }),
            )
            .child(
                Button::new("img-next-file")
                    .ghost()
                    .icon(Icon::default().path("icons/chevrons-right.svg"))
                    .tooltip("下一张图片（→）")
                    .accessibility_label("下一张图片")
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .disabled(!has_list || !self.preview_state_is_current(state))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.quicklook_step_media(1, cx)
                    })),
            )
            .child(
                Button::new("img-zoom-out")
                    .icon(Icon::default().path("icons/minus.svg"))
                    .ghost()
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .tooltip("缩小（-）")
                    .accessibility_label("缩小")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preview_zoom = (this.preview_zoom / 1.25).clamp(0.1, 8.0);
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .w(px(38.))
                    .whitespace_nowrap()
                    .child(format!("{:.0}%", self.preview_zoom * 100.0)),
            )
            .child(
                Button::new("img-zoom-in")
                    .icon(Icon::default().path("icons/plus.svg"))
                    .ghost()
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .tooltip("放大（+）")
                    .accessibility_label("放大")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preview_zoom = (this.preview_zoom * 1.25).clamp(0.1, 8.0);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("img-zoom-fit")
                    .icon(Icon::default().path("icons/move-horizontal.svg"))
                    .ghost()
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .tooltip("适应窗口（0）")
                    .accessibility_label("适应窗口")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preview_reset_zoom(cx);
                    })),
            )
            .when(self.quicklook, |bar| {
                bar.child(
                    Button::new("img-fullscreen")
                        .ghost()
                        .icon(Icon::default().path(if self.quicklook_fullscreen {
                            "icons/minimize.svg"
                        } else {
                            "icons/maximize.svg"
                        }))
                        .tooltip(if self.quicklook_fullscreen {
                            "还原浮层（Esc）"
                        } else {
                            "全屏浮层（F）"
                        })
                        .accessibility_label("切换全屏浮层")
                        .selected(self.quicklook_fullscreen)
                        .w(px(20.))
                        .h(px(24.))
                        .px_0()
                        .text_xs()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.quicklook_fullscreen = !this.quicklook_fullscreen;
                            cx.notify();
                        })),
                )
            })
            .into_any_element()
    }

    /// 图片/浮层是否接收专用预览快捷键（输入框聚焦时不抢键）。
    fn preview_shortcut_active(&self, window: &Window) -> bool {
        self.preview_zoom_focus.is_focused(window)
            && matches!(
                self.preview.kind,
                PreviewKind::Image | PreviewKind::Text | PreviewKind::Empty
            )
    }

    /// 图片/PDF 预览的键盘操作；返回 true 表示按键已消费。
    fn preview_shortcut_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.text_edit_active(window, cx) {
            return false;
        }
        let mods = &event.keystroke.modifiers;
        let Some(command) = crate::preview::preview_command(
            event.keystroke.key.as_str(),
            mods.control,
            mods.alt,
            mods.platform,
            mods.function,
        ) else {
            return false;
        };
        if matches!(command, crate::preview::PreviewCommand::Close)
            && event.keystroke.key != "escape"
            && self.quicklook
        {
            // Space 关闭整个浮层；条目回退只属于 Esc。
            self.close_quicklook(cx);
            return true;
        }
        self.apply_preview_command(command, event.is_held, cx)
    }

    /// 预览命令的共享实现：主窗口快捷键与 Space 浮层窗口都走这里。
    pub(crate) fn apply_preview_command(
        &mut self,
        command: crate::preview::PreviewCommand,
        is_held: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::preview::PreviewCommand as C;
        match command {
            C::CopyPath => {
                if let Some(meta) = self.preview.meta.as_ref() {
                    cx.write_to_clipboard(ClipboardItem::new_string(meta.path.clone()));
                    self.workspace.status = "已复制预览文件路径".into();
                    cx.notify();
                    return true;
                }
                false
            }
            C::Close => {
                if is_held {
                    return true;
                }
                // 逐层退出：先清压缩包条目（回到列表），再退全屏/关浮层。
                if self.quicklook_escape(cx) {
                    self.close_quicklook(cx);
                } else if !self.quicklook {
                    self.preview_force = Some(ForceState::Hide);
                }
                cx.notify();
                true
            }
            C::StepPrev => {
                // 条目 PDF 打开时，← 翻页优先于浮层的文件步进。
                if self.archive_entry_pdf_active() {
                    self.archive_entry_pdf_page(-1, cx);
                } else {
                    self.quicklook_step_media(-1, cx);
                }
                true
            }
            C::StepNext => {
                if self.archive_entry_pdf_active() {
                    self.archive_entry_pdf_page(1, cx);
                } else {
                    self.quicklook_step_media(1, cx);
                }
                true
            }
            C::ZoomIn => {
                if self.preview.pdf.is_some() {
                    self.pdf_action("plus", cx);
                } else {
                    self.preview_zoom = (self.preview_zoom * 1.25).clamp(0.1, 8.0);
                    cx.notify();
                }
                true
            }
            C::ZoomOut => {
                if self.preview.pdf.is_some() {
                    self.pdf_action("minus", cx);
                } else {
                    self.preview_zoom = (self.preview_zoom / 1.25).clamp(0.1, 8.0);
                    cx.notify();
                }
                true
            }
            C::Fit => {
                if self.preview.pdf.is_some() {
                    self.pdf_action("fit", cx);
                } else {
                    self.preview_reset_zoom(cx);
                }
                true
            }
            C::Fullscreen => {
                if self.quicklook {
                    self.quicklook_fullscreen = !self.quicklook_fullscreen;
                    cx.notify();
                    true
                } else {
                    false
                }
            }
            C::PageUp => {
                // 条目 PDF：PageUp 翻上一页；其他预览保持滚动语义。
                if self.archive_entry_pdf_active() {
                    self.archive_entry_pdf_page(-1, cx);
                } else {
                    self.preview_scroll_page(-1, cx);
                }
                true
            }
            C::PageDown => {
                if self.archive_entry_pdf_active() {
                    self.archive_entry_pdf_page(1, cx);
                } else {
                    self.preview_scroll_page(1, cx);
                }
                true
            }
        }
    }

    pub(crate) fn quicklook_open(&self) -> bool {
        self.quicklook
    }

    pub(crate) fn quicklook_fullscreen(&self) -> bool {
        self.quicklook_fullscreen
    }

    pub(crate) fn quicklook_title(&self) -> Option<String> {
        self.archive_entry
            .as_ref()
            .map(|entry| entry.title.clone())
            .or_else(|| {
                self.preview
                    .meta
                    .as_ref()
                    .map(|meta| meta.name.clone())
            })
    }

    /// 清掉压缩包条目预览（含解压临时文件），浮层本身保持打开。
    pub(crate) fn clear_archive_entry_preview(&mut self, cx: &mut Context<Self>) {
        if let Some(mut entry) = self.archive_entry.take() {
            entry.discard_temp();
        }
        // 保留 esc_to_list 由 quicklook_escape 自行清；其它入口关闭时一并复位。
        cx.notify();
    }

    /// 关闭条目预览但不触发重绘（调用方随后自行 notify）。
    fn drop_archive_entry_preview(&mut self) {
        if let Some(mut entry) = self.archive_entry.take() {
            entry.discard_temp();
        }
        self.archive_entry_esc_to_list = false;
    }

    /// Esc 的逐层退出：条目 → 全屏 → 浮层。返回 true 表示应关闭浮层。
    pub(crate) fn quicklook_escape(&mut self, cx: &mut Context<Self>) -> bool {
        // 侧栏压缩包点开的条目：浮层只为这一条服务，Esc 直接关浮层。
        // Space 已打开压缩包列表后再点条目：Esc 先回列表，再 Esc 才关浮层。
        if self.archive_entry.is_some() {
            let keep_overlay = self.archive_entry_esc_to_list;
            self.clear_archive_entry_preview(cx);
            self.archive_entry_esc_to_list = false;
            // keep → 留在压缩包列表浮层；否则返回 true 由调用方 close_quicklook。
            return !keep_overlay;
        }
        match crate::archive_entry::escape_action(
            self.quicklook,
            self.quicklook_fullscreen,
            false,
        ) {
            QuickLookEscape::ClearArchiveEntry => false, // 无条目时不应走到
            QuickLookEscape::ExitFullscreen => {
                self.quicklook_fullscreen = false;
                cx.notify();
                false
            }
            QuickLookEscape::CloseOverlay => true,
            QuickLookEscape::DismissPreviewPane => false,
        }
    }

    /// 关闭逻辑状态；浮层窗口观察它后自行移除。
    pub(crate) fn close_quicklook(&mut self, cx: &mut Context<Self>) {
        self.quicklook = false;
        self.quicklook_fullscreen = false;
        self.drop_archive_entry_preview();
        self.quicklook_window = false;
        self.quicklook_shared.open.set(false);
        // 浮层窗口正在关闭自己时不要回调它（实体处于 update 租约中）。
        if let Some(popup) = self.quicklook_popup.take() {
            popup.update(cx, |_, cx| cx.notify());
        }
        if self.quicklook_path.take().is_some() {
            self.request_preview(cx, true);
        }
        cx.notify();
    }

    /// 把已装载的预览内容推到 Space 浮层（窗口内或独立窗口）。
    fn present_quicklook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let width = self.quicklook_view.0;
        let body = self.render_quicklook_body(width, cx);
        let shared = self.quicklook_shared.clone();
        shared.body.replace(Some(body));
        shared.title.replace(self.quicklook_title().unwrap_or_default());
        shared.open.set(true);
        shared.fullscreen.set(false);
        let (material, dark) = self.session.read_with(cx, |s, _| {
            (s.prefs.window_material, s.effective_theme().is_dark())
        });
        shared.material.set(material);
        shared.dark.set(dark);
        if self.quicklook_window {
            if let Some(popup) = self.quicklook_popup.as_ref() {
                popup.update(cx, |_, cx| cx.notify());
            }
            return;
        }
        // 独立亚克力窗口在部分机器上会 fail-fast（ucrtbase 0xc0000409），
        // 默认关闭，设置 FINDX_ACRYLIC_POPUP=1 才启用；否则走窗口内浮层。
        if std::env::var_os("FINDX_ACRYLIC_POPUP").is_none() {
            self.quicklook_window = false;
        } else {
            let main = cx.entity();
            match super::quicklook_window::open(
                main,
                window.window_handle(),
                shared,
                cx,
            ) {
                Some((_, popup)) => {
                    self.quicklook_window = true;
                    self.quicklook_popup = Some(popup);
                }
                None => self.quicklook_window = false,
            }
        }
    }

    /// 单击文件夹预览里的文件：打开现有 Space 浮层看该文件，不改主列表选中项。
    fn open_quicklook_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let path_str = path.to_string_lossy().into_owned();
        self.quicklook_path = Some(path_str.clone());
        self.quicklook = true;
        self.quicklook_fullscreen = false;
        self.drop_archive_entry_preview();
        self.preview_snippet_view = true;
        eprintln!("[ql] open path={path_str}");
        self.request_preview(cx, true);
        self.present_quicklook(window, cx);
        cx.notify();
    }

    /// 浮层窗口已自行关闭：只清状态，不回调窗口实体。
    pub(crate) fn note_quicklook_closed(&mut self, cx: &mut Context<Self>) {
        self.quicklook = false;
        self.quicklook_fullscreen = false;
        self.drop_archive_entry_preview();
        self.quicklook_window = false;
        self.quicklook_shared.open.set(false);
        if self.quicklook_path.take().is_some() {
            self.request_preview(cx, true);
        }
        cx.notify();
    }

    /// 浮层窗口的内容：临时把预览宽度换成窗口内容宽。
    pub(crate) fn render_quicklook_body(
        &mut self,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let old = self.actual_preview_width;
        self.actual_preview_width = width;
        let element = self.render_single_preview(false, cx);
        self.actual_preview_width = old;
        element
    }

    /// 把目录标签拖出后在新窗口打开：复用整套主窗口，不另建只读浏览器。
    pub(crate) fn open_tab_in_new_window(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let bounds = Bounds::centered(None, size(px(1100.), px(720.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(560.), px(400.))),
            ..gpui_kit::component::TitleBar::window_options()
        };
        let opened = gpui_kit::open_window(options, cx, move |window, cx| {
            window.set_window_title("FindX");
            let session = session.clone();
            let view = cx.new(|cx| MainWindow::new(session, window, cx));
            view.update(cx, |main, cx| {
                main.workspace_navigate(path.clone(), ViewMode::Directory, None, false, cx);
            });
            view
        });
        if opened.is_err() {
            self.transient_file_notice("无法打开新窗口".into(), cx);
        }
        cx.notify();
    }

    /// 选中项加入暂存架（跨目录收集，最后一起复制/移动/删除）。
    pub(crate) fn shelf_add_selected(&mut self, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = self
            .selected_file_hits()
            .into_iter()
            .map(|hit| PathBuf::from(&hit.path))
            .collect();
        if paths.is_empty() {
            self.transient_file_notice("请先选择要暂存的文件".into(), cx);
            return;
        }
        let count = paths.len();
        let added = self.shelf.add(paths);
        self.shelf_open = true;
        self.transient_file_notice(
            if added == 0 {
                "所选项目已在暂存架中".into()
            } else {
                format!("已加入暂存架：{added} 项（共 {count} 项，{} 项目前在架）", self.shelf.len())
            },
            cx,
        );
        cx.notify();
    }

    /// 把暂存架里的项目复制/移动到当前目录；移动成功后从架上移除。
    fn shelf_transfer(&mut self, cut: bool, cx: &mut Context<Self>) {
        if self.shelf.is_empty() || self.file_actions.busy {
            return;
        }
        let target = self.workspace.location.clone();
        let mut sources = Vec::new();
        for path in self.shelf.items() {
            if let Ok(stamp) = crate::file_identity::capture(path) {
                sources.push(crate::file_transfer::Source {
                    path: path.clone(),
                    stamp,
                });
            }
        }
        if sources.is_empty() {
            self.transient_file_notice("暂存架里的项目都已不存在".into(), cx);
            self.shelf.prune_missing();
            cx.notify();
            return;
        }
        let clipboard = crate::file_transfer::Clipboard { sources, cut };
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.file_actions.cancel = cancel.clone();
        self.file_actions.busy = true;
        let verb = if cut { "移动" } else { "复制" };
        cx.spawn(async move |this, cx| {
            let out = cx
                .background_spawn(async move {
                    crate::file_transfer::transfer(&clipboard, &target, &cancel)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.file_actions.busy = false;
                if cut {
                    for path in &out.completed {
                        this.shelf.remove(path);
                    }
                }
                let failed = out.failed.len();
                this.transient_file_notice(
                    format!(
                        "暂存架{verb}完成：{} 项{}{}",
                        out.completed.len(),
                        if failed > 0 {
                            format!("，失败 {failed} 项")
                        } else {
                            String::new()
                        },
                        if out.cancelled { "（已取消）" } else { "" }
                    ),
                    cx,
                );
                this.workspace_refresh(cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// 暂存架项目删除到回收站。
    fn shelf_delete(&mut self, cx: &mut Context<Self>) {
        if self.shelf.is_empty() || self.file_actions.busy {
            return;
        }
        let hits: Vec<SearchHitDto> = self
            .shelf
            .items()
            .iter()
            .map(|path| SearchHitDto {
                name: path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned()),
                path: path.to_string_lossy().into_owned(),
                ..Default::default()
            })
            .collect();
        self.shelf.clear();
        self.delete_hits_to_recycle_bin(hits, cx);
        cx.notify();
    }

    fn render_shelf(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.shelf.prune_missing();
        let tokens = Self::tokens(cx);
        let busy = self.file_actions.busy;
        let items = self.shelf.items().to_vec();
        let owner = cx.entity();
        let mut list = v_flex().w_full().gap_1();
        for path in items.iter().take(200) {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            let parent = path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let remove_owner = owner.clone();
            let remove_path = path.clone();
            list = list.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .px_1()
                    .py(px(2.))
                    .rounded_sm()
                    .hover(|s| s.bg(tokens.hover))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_xs()
                            .child(name),
                    )
                    .child(
                        div()
                            .w(px(220.))
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(parent),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "shelf-remove-{}",
                            remove_path.display()
                        )))
                        .ghost()
                        .icon(IconName::Close)
                        .w(px(18.))
                        .h(px(18.))
                        .px_0()
                        .tooltip("从暂存架移除")
                        .on_click(move |_, _, cx| {
                            remove_owner.update(cx, |this, cx| {
                                this.shelf.remove(&remove_path);
                                cx.notify();
                            })
                        }),
                    ),
            );
        }
        if items.is_empty() {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child("暂存架是空的：在任意目录选中文件，右键「添加到暂存架」。"),
            );
        }
        v_flex()
            .w_full()
            .h_full()
            .gap_2()
            .p_2()
            .bg(tokens.surface_raised)
            .border_1()
            .border_color(tokens.border)
            .rounded_md()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_1()
                    .child(
                        Icon::default()
                            .path("icons/shelving-unit.svg")
                            .size_4()
                            .text_color(tokens.text_secondary),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .child(format!("暂存架 · {} 项", items.len())),
                    )
                    .child(
                        Button::new("shelf-copy")
                            .ghost()
                            .label("复制到此目录")
                            .h(px(24.))
                            .text_xs()
                            .disabled(busy || items.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.shelf_transfer(false, cx))),
                    )
                    .child(
                        Button::new("shelf-move")
                            .ghost()
                            .label("移动到此目录")
                            .h(px(24.))
                            .text_xs()
                            .disabled(busy || items.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.shelf_transfer(true, cx))),
                    )
                    .child(
                        Button::new("shelf-delete")
                            .ghost()
                            .icon(Icon::default().path("icons/trash.svg"))
                            .h(px(24.))
                            .w(px(24.))
                            .px_0()
                            .tooltip("删除暂存项到回收站")
                            .disabled(busy || items.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.shelf_delete(cx))),
                    )
                    .child(
                        Button::new("shelf-clear")
                            .ghost()
                            .label("清空")
                            .h(px(24.))
                            .text_xs()
                            .disabled(items.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.shelf.clear();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("shelf-close")
                            .ghost()
                            .icon(IconName::Close)
                            .h(px(24.))
                            .w(px(24.))
                            .px_0()
                            .tooltip("关闭暂存架")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.shelf_open = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .child(list),
            )
            .into_any_element()
    }

    /// PageUp/PageDown：按视口高度滚动当前预览（PDF / 文本 / 长图）。
    fn preview_scroll_page(&mut self, dir: isize, cx: &mut Context<Self>) {
        if self.preview.pdf.is_some() {
            let b = self.preview_view_bounds.get();
            let viewport = f32::from(b.size.height).max(120.0);
            let offset = self.pdf_scroll.offset();
            let max = self.pdf_scroll.max_offset();
            let y = (f32::from(offset.y) - dir as f32 * viewport * 0.9)
                .clamp(-f32::from(max.y), 0.0);
            self.pdf_scroll.set_offset(point(offset.x, px(y)));
        } else if matches!(self.preview.kind, PreviewKind::Image) {
            let b = self.preview_view_bounds.get();
            let viewport = f32::from(b.size.height).max(120.0);
            self.preview_pan = point(
                self.preview_pan.x,
                px(f32::from(self.preview_pan.y) - dir as f32 * viewport * 0.5),
            );
        } else if matches!(self.preview.kind, PreviewKind::Text) {
            let b = self.preview_view_bounds.get();
            let viewport = f32::from(b.size.height).max(120.0);
            self.preview_text_list
                .scroll_by(px(dir as f32 * viewport * 0.9));
        }
        cx.notify();
    }

    /// 图片预览几何：视口尺寸，以及「适配 × 缩放」后的显示尺寸。
    fn preview_image_geometry(&self, iw: f32, ih: f32) -> (f32, f32, f32, f32) {
        // 优先用上一帧 canvas 实测视口（absolute inset_0 盖在 size_full 容器上，
        // 与图片显示尺寸解耦，不是死循环）。首帧尚未测到时再回退估算。
        // 适配策略：完整显示（contain）——按较短边比例缩放，正方形也能铺满可用区。
        let measured = self.preview_view_bounds.get();
        let mw = f32::from(measured.size.width);
        let mh = f32::from(measured.size.height);
        let bw = if mw > 8.0 {
            mw
        } else {
            (self.actual_preview_width - 24.0).max(160.0)
        };
        let bh = if mh > 8.0 {
            mh
        } else if self.quicklook {
            (self.quicklook_view.1 - 120.0).max(240.0)
        } else {
            (bw * 0.78).max(360.0)
        };
        let iw = iw.max(1.0);
        let ih = ih.max(1.0);
        let fit = (bw / iw).min(bh / ih);
        let scale = fit * self.preview_zoom;
        eprintln!(
            "[img] iw={iw:.0} ih={ih:.0} bw={bw:.0} bh={bh:.0} fit={fit:.3} zoom={:.2} dw={:.0} dh={:.0}",
            self.preview_zoom,
            iw * scale,
            ih * scale
        );
        (bw, bh, iw * scale, ih * scale)
    }

    /// PDF 当前页显示尺寸：(视口宽, 视口高, 页宽, 页高)。
    fn pdf_page_geometry(
        &self,
        state: &PreviewState,
        docked: bool,
    ) -> Option<(f32, f32, f32, f32)> {
        let pdf = state.pdf?;
        // 浮层里的条目 PDF 与面板共用 preview_zoom（Ctrl+滚轮 / +/- / 双击），
        // 但没有面板的 fit_width 选项：基准永远按浮层宽度适配。
        let base = if !docked || self.preview_options.fit_width {
            (self.actual_preview_width - 24.).max(120.)
        } else {
            pdf.width * self.preview_options.zoom
        };
        let width = (base * self.preview_zoom).clamp(40., 20000.);
        let height = width * pdf.height / pdf.width.max(1.);
        let b = self.preview_view_bounds.get();
        Some((
            f32::from(b.size.width).max(1.0),
            f32::from(b.size.height).max(1.0),
            width,
            height,
        ))
    }

    /// 滚轮缩放：以光标为锚点，光标下的图像内容在缩放前后保持不动。
    fn preview_zoom_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        // 压缩包条目 PDF 的光栅在条目自己的 PreviewState 里，面板的
        // preview.image 为空；它同样使用 preview_zoom，不能被这里挡住。
        let entry_pdf = self.archive_entry_pdf_active();
        if self.preview.image.is_none() && !entry_pdf {
            return;
        }
        let steps = match event.delta {
            ScrollDelta::Lines(p) => f32::from(p.y),
            ScrollDelta::Pixels(p) => f32::from(p.y) / 40.0,
        };
        if steps.abs() < 0.01 {
            return;
        }
        let old = self.preview_zoom;
        let new = (old * 1.15_f32.powf(steps)).clamp(0.1, 8.0);
        if (new - old).abs() < 1e-4 {
            return;
        }
        let b = self.preview_view_bounds.get();
        let bw = f32::from(b.size.width);
        let bh = f32::from(b.size.height);
        if bw > 1.0 && bh > 1.0 {
            // PDF 页可能比视口高：滚动偏移参与锚点换算，缩放前后光标下的
            // 内容点保持不动（图片的滚动偏移恒为 0）。
            let (scroll_x, scroll_y) = if self.preview.pdf.is_some() || entry_pdf {
                let o = self.pdf_scroll.offset();
                (f32::from(o.x), f32::from(o.y))
            } else {
                (0.0, 0.0)
            };
            let pan_x = f32::from(self.preview_pan.x);
            let pan_y = f32::from(self.preview_pan.y);
            self.preview_pan = point(
                px(crate::preview::zoom_anchor_pan(
                    pan_x,
                    f32::from(event.position.x),
                    f32::from(b.origin.x) + bw * 0.5,
                    scroll_x,
                    old,
                    new,
                )),
                px(crate::preview::zoom_anchor_pan(
                    pan_y,
                    f32::from(event.position.y),
                    f32::from(b.origin.y) + bh * 0.5,
                    scroll_y,
                    old,
                    new,
                )),
            );
        }
        self.preview_zoom = new;
        cx.notify();
    }

    /// Ctrl+0 / 双击回退：100% → 适配。
    fn preview_reset_zoom(&mut self, cx: &mut Context<Self>) {
        self.preview_zoom = 1.0;
        self.preview_pan = Default::default();
        self.preview_drag = None;
        cx.notify();
    }

    /// 双击在「适配」和「100%（原始像素）」之间切换。
    fn preview_toggle_zoom(&mut self, cx: &mut Context<Self>) {
        if self.preview_zoom > 1.02 {
            self.preview_reset_zoom(cx);
            return;
        }
        let entry_pdf = self
            .archive_entry
            .as_ref()
            .and_then(|entry| entry.preview.pdf);
        let (iw, ih) = if let Some(pdf) = self.preview.pdf.or(entry_pdf) {
            (pdf.width.max(1.0), pdf.height.max(1.0))
        } else {
            (
                self.preview.image_width.max(1) as f32,
                self.preview.image_height.max(1) as f32,
            )
        };
        let b = self.preview_view_bounds.get();
        let mut bw = f32::from(b.size.width);
        let mut bh = f32::from(b.size.height);
        if bw <= 1.0 || bh <= 1.0 {
            bw = (self.actual_preview_width - 24.0).max(120.0);
            bh = 420.0;
        }
        let fit = (bw / iw).min(bh / ih).max(1e-4);
        self.preview_zoom = (1.0 / fit).clamp(0.1, 8.0);
        self.preview_pan = Default::default();
        cx.notify();
    }

    /// 当前虚拟路径下展开后的可见行（深度, 条目）；最多 2000 行防爆。
    fn archive_visible_rows(
        &self,
        listing: &findx2_archive::ArchiveListing,
    ) -> Vec<(usize, crate::archive_tree::TreeEntry)> {
        fn walk(
            entries: &[findx2_archive::ArchiveEntry],
            dir: &str,
            depth: usize,
            expanded: &std::collections::BTreeSet<String>,
            out: &mut Vec<(usize, crate::archive_tree::TreeEntry)>,
        ) {
            if out.len() >= 2000 {
                return;
            }
            for child in crate::archive_tree::children(entries, dir) {
                let open = child.is_dir && expanded.contains(&child.path);
                let path = child.path.clone();
                out.push((depth, child));
                if open {
                    walk(entries, &path, depth + 1, expanded, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(
            &listing.entries,
            &self.archive_dir,
            0,
            &self.archive_expanded,
            &mut out,
        );
        out
    }

    /// 压缩包：元数据、面包屑、目录树（文件夹展开/收起，文件点开浮层预览）。
    fn archive_view(
        &mut self,
        state: &PreviewState,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(listing) = state.archive.clone() else {
            return div().p_3().child("压缩包内容不可用").into_any_element();
        };
        let mut col = v_flex()
            .w_full()
            .h_full()
            .min_h_0()
            .px_3()
            .py_2()
            .gap_2();
        col = col.child(
            div()
                .text_xs()
                .text_color(tokens.text_secondary)
                .child(format!(
                    "{} · {} 个条目{}",
                    listing.format,
                    listing.total_entries,
                    if listing.truncated {
                        " · 列表已截断"
                    } else {
                        ""
                    }
                )),
        );
        if let Some(pkg) = &listing.metadata.package {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_primary)
                    .child(format!("ID / 包名：{pkg}")),
            );
        }
        if let Some(ver) = &listing.metadata.version {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_primary)
                    .child(format!("版本：{ver}")),
            );
        }
        if let Some(name) = &listing.metadata.app_name {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_primary)
                    .child(format!("名称：{name}")),
            );
        }
        // 面包屑：压缩包名 / 目录 / 子目录，点击任意一级跳转。
        let root_label = state
            .meta
            .as_ref()
            .map(|m| m.name.clone())
            .unwrap_or_else(|| "压缩包".into());
        let root_active = self.archive_dir.is_empty();
        let mut crumbs_row = h_flex().w_full().min_w_0().items_center().gap_1();
        crumbs_row = crumbs_row.child(
            div()
                .id("archive-crumb-root")
                .px_1()
                .py_0p5()
                .rounded_sm()
                .text_xs()
                .when(root_active, |v| v.bg(tokens.border_soft))
                .cursor_pointer()
                .child(root_label)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.archive_dir.clear();
                    cx.notify();
                })),
        );
        let parts = crate::archive_tree::crumbs(&self.archive_dir);
        let mut acc = String::new();
        for (i, part) in parts.iter().enumerate() {
            acc = crate::archive_tree::join(&acc, part);
            let target = acc.clone();
            let active = i + 1 == parts.len();
            crumbs_row = crumbs_row
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child("/"),
                )
                .child(
                    div()
                        .id(("archive-crumb", i))
                        .px_1()
                        .py_0p5()
                        .rounded_sm()
                        .text_xs()
                        .when(active, |v| v.bg(tokens.border_soft))
                        .cursor_pointer()
                        .child(part.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.archive_dir = target.clone();
                            cx.notify();
                        })),
                );
        }
        col = col.child(crumbs_row);
        // 目录树：文件夹单击展开/收起，双击进入；文件单击打开 Space 浮层。
        let rows = self.archive_visible_rows(&listing);
        let mut tree = v_flex()
            .id("archive-tree")
            .w_full()
            .gap_0p5()
            .max_h(px(460.))
            .overflow_y_scrollbar();
        if rows.is_empty() {
            tree = tree.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child("此目录没有条目"),
            );
        }
        for (depth, entry) in rows.iter() {
            let is_dir = entry.is_dir;
            let expanded = is_dir && self.archive_expanded.contains(&entry.path);
            let path = entry.path.clone();
            let size = if is_dir {
                if entry.child_count > 0 {
                    format!("{} 项", entry.child_count)
                } else {
                    String::new()
                }
            } else {
                crate::search_logic::format_size(entry.size, false)
            };
            let mut row = h_flex()
                .id(SharedString::from(format!("archive-entry-{}", entry.path)))
                .h(px(22.))
                .pl(px(6.0 + *depth as f32 * 14.0))
                .pr_1()
                .items_center()
                .gap_1()
                .rounded_sm()
                .cursor_pointer()
                .child(
                    div()
                        .w(px(12.))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(if is_dir {
                            if expanded { "▾" } else { "▸" }
                        } else {
                            ""
                        }),
                )
                .child(
                    Icon::new(if is_dir {
                        IconName::Folder
                    } else {
                        IconName::File
                    })
                    .w(px(13.))
                    .h(px(13.))
                    .text_color(tokens.text_secondary),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_ellipsis()
                        .text_xs()
                        .child(if entry.encrypted {
                            format!("{}（加密）", entry.name)
                        } else {
                            entry.name.clone()
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(size),
                );
            if is_dir {
                row = row.on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    if event.click_count() >= 2 {
                        this.archive_dir = path.clone();
                    } else if !this.archive_expanded.remove(&path) {
                        this.archive_expanded.insert(path.clone());
                    }
                    cx.notify();
                }));
            } else {
                row = row.on_click(cx.listener(move |this, _, _, cx| {
                    this.open_archive_entry_overlay(path.clone(), cx);
                }));
            }
            tree = tree.child(row);
        }
        col = col.child(tree);
        if rows.len() >= 2000 {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child("仅显示前 2000 行；用面包屑进入子目录收窄范围"),
            );
        }
        col.child(
            div()
                .text_xs()
                .text_color(tokens.text_tertiary)
                .child("单击文件夹展开/收起，双击进入；单击文件在 Space 浮层中查看"),
        )
        .into_any_element()
    }

    /// 单击压缩包内文件：打开 Space 浮层并加载该条目（不再占用面板内区域）。
    fn open_archive_entry_overlay(&mut self, entry_path: String, cx: &mut Context<Self>) {
        let Some(entry) = self.preview.archive.as_ref().and_then(|l| {
            l.entries
                .iter()
                .find(|e| crate::archive_tree::normalize(&e.path) == entry_path)
                .cloned()
        }) else {
            return;
        };
        // 新条目：先删掉上一条目的临时文件（会复位 esc_to_list），再建独立加载状态。
        self.drop_archive_entry_preview();
        // 浮层已开（Space 看压缩包）→ Esc 回列表；侧栏点开 → Esc 直接关浮层。
        // 必须在 drop 之后赋值，否则会被 drop_archive_entry_preview 清成 false。
        self.archive_entry_esc_to_list = self.quicklook;
        self.quicklook = true;
        self.quicklook_fullscreen = false;
        self.archive_entry_gen = self.archive_entry_gen.wrapping_add(1);
        let generation = self.archive_entry_gen;
        self.archive_entry = Some(ArchiveEntryPreview::loading(
            entry.path.clone(),
            entry.name.clone(),
            generation,
        ));
        // 条目 PDF 复用面板的滚动/平移/缩放句柄：从旧文件继承的偏移或
        // 缩放会让新页一开始就滚出视口（看起来像空白卡），打开条目时归零。
        self.preview_pan = Default::default();
        self.preview_zoom = 1.0;
        self.pdf_scroll.set_offset(point(px(0.), px(0.)));
        cx.notify();
        let archive = self.preview.archive_path.clone();
        let entry_path = entry.path.clone();
        cx.spawn(async move |this, cx| {
            let Some(archive) = archive else {
                return;
            };
            let entry_for_load = entry.clone();
            let content = cx
                .background_spawn(async move {
                    load_archive_entry_content(archive, entry_for_load).await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let accepts = this
                    .archive_entry
                    .as_ref()
                    .is_some_and(|current| current.accepts(generation, &entry_path));
                if !accepts {
                    discard_archive_entry_content(content);
                    return;
                }
                if let Some(current) = this.archive_entry.as_mut() {
                    current.apply(content);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 条目 PDF 是否处于可翻页状态（键位分流用）。
    fn archive_entry_pdf_active(&self) -> bool {
        self.archive_entry
            .as_ref()
            .is_some_and(|entry| entry.pdf_pages().is_some_and(|(_, count)| count > 0))
    }

    /// 压缩包条目 PDF 翻页：只重渲染条目自己的临时文件，不碰 preview_file。
    fn archive_entry_pdf_page(&mut self, delta: i64, cx: &mut Context<Self>) {
        let Some((page, count)) = self
            .archive_entry
            .as_ref()
            .and_then(|entry| entry.pdf_pages())
        else {
            return;
        };
        if count == 0 {
            return;
        }
        let target = crate::archive_entry::pdf_page_step(page, count, delta);
        if target == page {
            return;
        }
        let Some((generation, entry_path, temp_path, page_gen)) =
            self.archive_entry.as_mut().map(|entry| {
                let page_gen = entry.begin_page_request();
                (
                    entry.generation,
                    entry.entry_path.clone(),
                    entry.temp_path.clone(),
                    page_gen,
                )
            })
        else {
            return;
        };
        let Some(temp_path) = temp_path else {
            return;
        };
        // 乐观更新页码，让工具条和「第 X / N 页」立即响应；光栅稍后替换。
        if let Some(entry) = self.archive_entry.as_mut() {
            if let Some(pdf) = entry.preview.pdf.as_mut() {
                pdf.page = target;
            }
            entry.preview.image_note =
                Some(format!("PDF 第 {} / {count} 页", target + 1));
        }
        // 翻页后从页面原点开始，绝不让新页沿用上一页的滚动/平移。
        self.preview_pan = Default::default();
        self.pdf_scroll.set_offset(point(px(0.), px(0.)));
        cx.notify();
        let options = crate::preview_worker::PdfOptions {
            page: target,
            ..Default::default()
        };
        cx.spawn(async move |this, cx| {
            let path = temp_path.display().to_string();
            let name = std::path::Path::new(&entry_path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry_path.clone());
            let (size, mtime) = std::fs::metadata(&temp_path)
                .map(|meta| {
                    (
                        meta.len(),
                        meta.modified()
                            .ok()
                            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|t| t.as_secs())
                            .unwrap_or(0),
                    )
                })
                .unwrap_or((0, 0));
            let rendered = crate::preview::load_preview_with_options(
                0,
                &name,
                &path,
                size,
                mtime,
                false,
                options,
                false,
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .await;
            let _ = this.update(cx, |this, cx| {
                let accepts = this.archive_entry.as_ref().is_some_and(|entry| {
                    entry.accepts_page(page_gen, generation, &entry_path)
                });
                if !accepts {
                    return;
                }
                if let Some(entry) = this.archive_entry.as_mut() {
                    if rendered.pdf.is_some() {
                        entry.preview.pdf = rendered.pdf;
                        entry.preview.image = rendered.image;
                        entry.preview.image_note = rendered.image_note;
                        entry.preview.kind = rendered.kind;
                    } else {
                        entry.preview.kind = crate::preview::PreviewKind::Error;
                        entry.preview.message = rendered
                            .message
                            .or_else(|| Some("PDF 页面渲染失败".into()));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 浮层中的压缩包条目：标题 + 与右侧面板共用的内容渲染链。
    fn render_archive_entry_overlay(
        &mut self,
        width: f32,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(entry) = self.archive_entry.take() else {
            return div().into_any_element();
        };
        let title = entry.title.clone();
        let entry_path = entry.entry_path.clone();
        let kind = entry.kind;
        let pdf_pages = entry.pdf_pages();
        let body = self.render_preview_content(
            &entry.preview,
            entry.layout.as_ref(),
            width,
            false,
            cx,
        );
        self.archive_entry = Some(entry);
        let mut col = v_flex()
            .w_full()
            .h_full()
            .min_h_0()
            .px_4()
            .py_3()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::File)
                            .w(px(16.))
                            .h(px(16.))
                            .text_color(tokens.text_secondary),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(kind.label()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(if self.archive_entry_esc_to_list {
                                "Esc 返回列表 · Space 关闭"
                            } else {
                                "Esc 关闭 · Space 关闭"
                            }),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(entry_path),
            );
        if let Some((page, count)) = pdf_pages {
            col = col.child(self.render_archive_entry_pdf_bar(page, count, cx));
        }
        col.child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .child(body),
        )
        .into_any_element()
    }

    /// 压缩包条目 PDF 的页操作条：只操作条目自己的预览状态。
    fn render_archive_entry_pdf_bar(
        &self,
        page: u32,
        count: u32,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tokens = Self::tokens(cx);
        let at_first = page == 0;
        let at_last = page + 1 >= count;
        h_flex()
            .w_full()
            .flex_shrink_0()
            .items_center()
            .gap(px(2.))
            .px_1()
            .py_1()
            .rounded_sm()
            .bg(tokens.surface)
            .border_1()
            .border_color(tokens.border_soft)
            .child(
                Button::new("archive-entry-pdf-prev")
                    .ghost()
                    .icon(Icon::default().path("icons/chevron-left.svg"))
                    .tooltip("上一页（← / PageUp）")
                    .accessibility_label("上一页")
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .disabled(at_first)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.archive_entry_pdf_page(-1, cx);
                    })),
            )
            .child(
                div()
                    .id("archive-entry-pdf-counter")
                    .role(gpui_kit::accesskit::Role::Label)
                    .aria_label(format!("PDF 第 {} / {} 页", page + 1, count))
                    .px_1()
                    .text_xs()
                    .whitespace_nowrap()
                    .child(format!("第 {} / {} 页", page + 1, count)),
            )
            .child(
                Button::new("archive-entry-pdf-next")
                    .ghost()
                    .icon(Icon::default().path("icons/chevron-right.svg"))
                    .tooltip("下一页（→ / PageDown）")
                    .accessibility_label("下一页")
                    .w(px(20.))
                    .h(px(24.))
                    .px_0()
                    .disabled(at_last)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.archive_entry_pdf_page(1, cx);
                    })),
            )
            .into_any_element()
    }

    fn start_media_playback(&mut self, path: String, cx: &mut Context<Self>) {
        #[cfg(windows)]
        {
            let ready = self.preview.kind == PreviewKind::Media
                && self.preview.meta.as_ref().is_some_and(|m| m.path == path)
                && self
                    .preview
                    .media
                    .as_ref()
                    .is_some_and(|info| info.can_play && !info.starting);
            if !ready {
                return;
            }
            if let Some(info) = self.preview.media.as_mut() {
                info.starting = true;
                info.note = None;
            }
            let generation = self.preview.generation;
            let cancel = self.preview_cancel.clone();
            let host_path = path.clone();
            self._media_play_task = Some(cx.spawn(async move |this, cx| {
                let started = cx
                    .background_spawn(async move {
                        crate::office_host::start_media(&host_path, cancel)
                    })
                    .await;
                this.update(cx, |this, cx| {
                    let current = this.preview.generation == generation
                        && this.preview.kind == PreviewKind::Media
                        && this.preview.meta.as_ref().is_some_and(|m| m.path == path);
                    match started {
                        Ok(client) if current => {
                            this.preview.native = Some(client);
                            this.preview.kind = PreviewKind::NativeOffice;
                            if let Some(info) = this.preview.media.as_mut() {
                                info.starting = false;
                            }
                        }
                        Ok(_stale) => {}
                        Err(err) => {
                            if current {
                                if let Some(info) = this.preview.media.as_mut() {
                                    info.starting = false;
                                    info.note = Some(err);
                                }
                            }
                        }
                    }
                    cx.notify();
                })
                .ok();
            }));
            cx.notify();
        }
        #[cfg(not(windows))]
        {
            let _ = (path, cx);
        }
    }

    fn stop_in_app_audio(&mut self) {
        self.video_fullscreen = false;
        #[cfg(windows)]
        {
            self.audio = None;
            self.video = None;
        }
    }

    fn set_video_fullscreen(&mut self, on: bool, cx: &mut Context<Self>) {
        self.video_fullscreen = on;
        if on {
            let path = self.preview.meta.as_ref().map(|meta| meta.path.clone());
            if let Some(path) = path {
                #[cfg(windows)]
                {
                    let playing = self
                        .video
                        .as_ref()
                        .is_some_and(|video| video.same_file(&path) && video.is_usable());
                    if !playing {
                        self.start_in_app_video(path, cx);
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = path;
                }
            }
        }
        cx.notify();
    }

    /// 把窗口切到当前显示器大小。只在期望状态变了的那一帧调一次。
    fn sync_video_screen(&mut self, window: &mut Window) {
        if self.video_fullscreen == self.video_os_fullscreen {
            return;
        }
        self.video_os_fullscreen = self.video_fullscreen;
        window.toggle_fullscreen();
    }

    #[cfg(windows)]
    fn toggle_in_app_audio(&mut self, path: String, cx: &mut Context<Self>) {
        if self
            .audio
            .as_ref()
            .is_some_and(|audio| audio.same_file(&path) && audio.is_usable())
        {
            if let Some(audio) = &self.audio {
                audio.toggle();
            }
            if let Some(info) = self.preview.media.as_mut() {
                info.note = None;
            }
            cx.notify();
            return;
        }
        self.start_in_app_audio(path, cx);
    }

    #[cfg(windows)]
    fn seek_in_app_audio(&mut self, path: String, ratio: f64, cx: &mut Context<Self>) {
        if self
            .audio
            .as_ref()
            .is_some_and(|audio| audio.same_file(&path) && audio.is_usable())
        {
            if let Some(audio) = &self.audio {
                audio.seek(ratio);
            }
            return;
        }
        self.start_in_app_audio(path, cx);
        if let Some(audio) = &self.audio {
            audio.seek(ratio);
        }
    }

    #[cfg(windows)]
    fn start_in_app_audio(&mut self, path: String, cx: &mut Context<Self>) {
        let ready = self.preview.kind == PreviewKind::Media
            && self.preview.meta.as_ref().is_some_and(|m| m.path == path)
            && self.preview.media.as_ref().is_some_and(|info| info.in_app);
        if !ready {
            return;
        }
        self.audio = Some(crate::audio_player::AudioHandle::start(path.clone()));
        if let Some(info) = self.preview.media.as_mut() {
            info.starting = true;
            info.playing = true;
            info.note = None;
            info.position_ms = 0;
        }
        let generation = self.preview.generation;
        self._media_play_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        let Some(audio) = this.audio.as_ref() else {
                            return false;
                        };
                        if !audio.same_file(&path) {
                            return false;
                        }
                        let current = this.preview.generation == generation
                            && this.preview.kind == PreviewKind::Media
                            && this.preview.meta.as_ref().is_some_and(|m| m.path == path);
                        if !current {
                            return false;
                        }
                        let st = audio.snapshot();
                        if let Some(info) = this.preview.media.as_mut() {
                            let starting = !st.ready && st.error.is_none();
                            let changed = info.playing != st.playing
                                || info.position_ms != st.position_ms
                                || info.duration_ms != st.duration_ms
                                || info.note != st.error
                                || info.starting != starting;
                            info.playing = st.playing;
                            info.position_ms = st.position_ms;
                            info.duration_ms = st.duration_ms;
                            info.note = st.error;
                            info.starting = starting;
                            if changed {
                                cx.notify();
                            }
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
        cx.notify();
    }

    #[cfg(windows)]
    fn toggle_in_app_video(&mut self, path: String, cx: &mut Context<Self>) {
        if self
            .video
            .as_ref()
            .is_some_and(|video| video.same_file(&path) && video.is_usable())
        {
            if let Some(video) = &self.video {
                video.toggle();
            }
            if let Some(info) = self.preview.media.as_mut() {
                info.note = None;
            }
            cx.notify();
            return;
        }
        self.start_in_app_video(path, cx);
    }

    #[cfg(windows)]
    fn seek_in_app_video(&mut self, path: String, ratio: f64, cx: &mut Context<Self>) {
        if self
            .video
            .as_ref()
            .is_some_and(|video| video.same_file(&path) && video.is_usable())
        {
            if let Some(video) = &self.video {
                video.seek(ratio);
            }
            return;
        }
        self.start_in_app_video(path, cx);
        if let Some(video) = &self.video {
            video.seek(ratio);
        }
    }

    #[cfg(windows)]
    fn start_in_app_video(&mut self, path: String, cx: &mut Context<Self>) {
        let ready = self.preview.kind == PreviewKind::Media
            && self.preview.meta.as_ref().is_some_and(|m| m.path == path)
            && self.preview.media.as_ref().is_some_and(|info| info.video);
        if !ready {
            return;
        }
        self.audio = None;
        self.video = Some(crate::video_host::VideoHandle::start(path.clone()));
        if let Some(info) = self.preview.media.as_mut() {
            info.starting = true;
            info.playing = true;
            info.note = None;
            info.position_ms = 0;
        }
        let generation = self.preview.generation;
        self._media_play_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        let toggle_fullscreen = this
                            .video
                            .as_ref()
                            .is_some_and(|video| video.take_fullscreen_request());
                        if toggle_fullscreen {
                            let on = !this.video_fullscreen;
                            this.set_video_fullscreen(on, cx);
                        }
                        let Some(video) = this.video.as_ref() else {
                            return false;
                        };
                        if !video.same_file(&path) {
                            return false;
                        }
                        let current = this.preview.generation == generation
                            && this.preview.kind == PreviewKind::Media
                            && this.preview.meta.as_ref().is_some_and(|m| m.path == path);
                        if !current {
                            return false;
                        }
                        let st = video.snapshot();
                        if let Some(info) = this.preview.media.as_mut() {
                            let starting = !st.ready && st.error.is_none();
                            let changed = info.playing != st.playing
                                || info.position_ms != st.position_ms
                                || info.duration_ms != st.duration_ms
                                || info.note != st.error
                                || info.starting != starting;
                            info.playing = st.playing;
                            info.position_ms = st.position_ms;
                            info.duration_ms = st.duration_ms;
                            info.note = st.error.clone();
                            info.starting = starting;
                            if changed {
                                cx.notify();
                            }
                        }
                        st.error.is_none()
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn request_preview(&mut self, cx: &mut Context<Self>, reset_view: bool) {
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "[req] reset={reset_view} page={} snippet_view={} office_text={}",
                self.pdf_options.page,
                self.preview_snippet_view,
                self.office_text_only
            );
        }
        // Same media file already on screen: don't cancel the host or rebuild
        // the card. Any other request_preview used to spawn a new player.
        let visible = self.quicklook
            || (self.settings_page.is_none()
                && self.workspace.mode != ViewMode::Usage
                && match self.preview_force {
                    Some(ForceState::Hide) => false,
                    Some(ForceState::Show) => true,
                    None => self.session.read(cx).prefs.preview_open,
                });
        let next_path = self
            .quicklook_path
            .clone()
            .or_else(|| self.active_workspace_hit().map(|h| h.path.clone()))
            .or_else(|| self.preview_file.clone());
        // 同一媒体文件已经在卡片上时会直接返回。先关掉命中上下文，
        // 否则 Space 打开时设上的 snippet 视图会盖住卡片，停在「正在加载命中上下文…」。
        if next_path.as_deref().is_some_and(preview::is_media_path) {
            self.preview_snippet_view = false;
        }
        if visible
            && next_path.as_ref().is_some_and(|path| {
                matches!(self.preview.kind, PreviewKind::Media | PreviewKind::NativeOffice)
                    && self.preview.meta.as_ref().is_some_and(|m| &m.path == path)
            })
        {
            return;
        }
        self.preview_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        self.preview_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel = self.preview_cancel.clone();
        let options = self.pdf_options;
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let generation = self.preview_gen;
        // 浮层也需要预览数据：加载条件不能只看右侧栏是否展开。
        let visible = self.quicklook
            || (self.settings_page.is_none()
            && self.workspace.mode != ViewMode::Usage
            && match self.preview_force {
                Some(ForceState::Hide) => false,
                Some(ForceState::Show) => true,
                None => self.session.read(cx).prefs.preview_open,
            });
        if !visible {
            self._preview_task = None;
            self._media_play_task = None;
            self.stop_in_app_audio();
            self.preview = PreviewState::empty();
            self.preview_snippet.clear();
            self.snippet_list.clear();
            self.snippet_list_open = false;
            self.snippet_list_loading = false;
            self.preview_snippet_view = false;
            return;
        }
        let local_file = self.preview_file.is_some() || self.workspace.mode != ViewMode::Search;
        let path_hit = |path: &String| SearchHitDto {
            entry_idx: 0,
            name: std::path::Path::new(path)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone()),
            path: path.clone(),
            size: 0,
            mtime: 0,
            is_directory: false,
            name_highlight: Vec::new(),
            snippet: String::new(), pinyin_hit: false, snippet_window: 0, snippet_total: 0,
            ..Default::default()
        };
        let target = self
            .quicklook_path
            .as_ref()
            .map(path_hit)
            .or_else(|| self.active_workspace_hit())
            .or_else(|| self.preview_file.as_ref().map(path_hit));
        let Some(hit) = target else {
            self.pdf_count = 0;
            self.pdf_options = Default::default();
            self.office_text_only = false;
            self.preview = PreviewState::empty();
            self.preview_snippet.clear();
            self.snippet_list.clear();
            self.snippet_list_open = false;
            self.snippet_list_loading = false;
            self.preview_snippet_view = false;
            self._preview_task = None;
            self._media_play_task = None;
            self.stop_in_app_audio();
            return;
        };
        // 新目标：模型代自增（旧目标的异步解析结果一律作废）。
        self.model_gen = self.model_gen.wrapping_add(1);
        // 换文件时 PDF 页码归零，避免新文件继承上一个文件的当前页。
        let same_preview_file = self
            .preview
            .meta
            .as_ref()
            .is_some_and(|m| m.path == hit.path);
        if !same_preview_file {
            self.pdf_options.page = 0;
            self.pdf_hit_pages = None;
            self.pdf_jump_pending = None;
            self.pdf_scroll_to = None;
            self.system_preview = false;
            // 换文件：缩放/平移回到「适配」，避免新图沿用上一张的视口。
            self.preview_zoom = 1.0;
            self.preview_pan = Default::default();
            self.preview_drag = None;
            // 换压缩包：虚拟路径与展开态从头开始。
            self.archive_dir.clear();
            self.archive_expanded.clear();
            self.drop_archive_entry_preview();
            // 换文件立刻停掉上一个媒体宿主，不等封面读完。
            self._media_play_task = None;
            self.stop_in_app_audio();
            #[cfg(windows)]
            {
                self.preview.native = None;
            }
            if matches!(self.preview.kind, PreviewKind::Media | PreviewKind::NativeOffice) {
                self.preview = PreviewState::loading(
                    generation,
                    preview::meta_from_hit(
                        &hit.name,
                        &hit.path,
                        hit.size,
                        hit.mtime,
                        hit.is_directory,
                    ),
                );
            }
        }
        self.preview_snippet = hit.snippet.clone();
        self.snippet_window = hit.snippet_window;
        self.snippet_total = hit.snippet_total;
        // 全文检索：选中非目录文件即激活命中上下文 tab（不等全文/摘要异步返回）。
        // 非全文查询：沿用旧口径（有摘要才激活）。
        let content_query = self.is_content_query(cx);
        // 新目标：编号列表清空（旧文档的窗与新目标无关）。
        self.snippet_list.clear();
        // AnyTXT 式：全文检索时默认展开编号列表（内容在上、列表在下）。
        self.snippet_list_open = content_query || hit.snippet_total > 1;
        self.snippet_list_loading = false;
        self.full_text.clear();
        self.full_spans.clear();
        self.full_total = 0;
        self.full_truncated = false;
        // 任何新目标都先清空 docx 状态：非 docx 文件不会走 fetch_docx_blocks，
        // 不清就会渲染上一个 docx 的内容（预览卡住）。
        self.content_loading = false;
        self.docx_doc = None;
        self.docx_hits.clear();
        self.docx_focus = None;
        self.docx_list.reset(0);
        let ext_l = std::path::Path::new(&hit.path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        // 默认永远走内容视图（自渲染）；系统版式只在用户点按钮时启动，
        // PDF 永不提供系统版式（栅格页 + 命中框已覆盖）。
        let content_supported = crate::preview_panel::content_supported(&hit.path);
        let system_preview =
            self.system_preview && crate::preview_panel::system_supported(&hit.path);
        if reset_view {
            // 支持的格式默认进内容视图（标题搜索/文件浏览也一样）；
            // 系统版式必须手动进入。
            self.preview_snippet_view =
                !hit.is_directory && content_supported && !system_preview;
            self.preview_snippet_lock = false;
        }
        // 选中行无摘要时按需补第 0 窗（列表首屏只填前 N 行；失败静默）。
        if hit.snippet.is_empty() {
            let entry_idx = hit.entry_idx;
            self.fetch_snippet_window(entry_idx, 0, false, cx);
        }
        // 内容视图需要预取全文/编号列表。
        let prefer_native = system_preview;
        if self.preview_snippet_view && !hit.is_directory {
            self.fetch_full_text(hit.entry_idx, cx);
            self.fetch_snippet_list(hit.entry_idx, cx);
            // docx / md：纯 Rust 块解析 → 命中上下文自绘真版式（零外部进程）。
            if ext_l == "docx" || ext_l == "doc" {
                self.fetch_docx_blocks(hit.path.clone(), cx);
            } else if matches!(ext_l.as_str(), "md" | "markdown") {
                self.fetch_md_blocks(hit.path.clone(), cx);
            } else if matches!(ext_l.as_str(), "xlsx" | "xlsm" | "xls") {
                self.fetch_sheet(hit.path.clone(), cx);
            } else if matches!(ext_l.as_str(), "csv" | "tsv") {
                self.fetch_csv_table(hit.path.clone(), cx);
            } else if matches!(ext_l.as_str(), "pptx" | "ppt") {
                self.fetch_deck(hit.path.clone(), cx);
            }
        }
        if self.preview_memo.len() > 64 {
            self.preview_memo.clear();
        }
        self.preview_memo.insert(
            workspace::preview_stamp(&hit.path, hit.size, hit.mtime),
            self.pdf_options,
        );
        // Header, raster/text and its PDF camera are one immutable presentation.
        // Do not clear it or label it with the newly requested page while decoding.
        // First load from a blank slate still needs a visible state: header +
        // loading, so selection never sits on the "nothing selected" placeholder.
        if matches!(self.preview.kind, PreviewKind::Empty) {
            self.preview = PreviewState::loading(
                generation,
                preview::meta_from_hit(
                    &hit.name,
                    &hit.path,
                    hit.size,
                    hit.mtime,
                    hit.is_directory,
                ),
            );
        }
        self._preview_task = Some(cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let mut hit = hit;
                    if local_file {
                        if let Ok(meta) = std::fs::metadata(&hit.path) {
                            hit.size = meta.len();
                            hit.mtime = meta
                                .modified()
                                .ok()
                                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|t| t.as_secs())
                                .unwrap_or(0);
                            hit.is_directory = meta.is_dir();
                        }
                    }
                    preview::load_preview_with_options(
                        generation,
                        &hit.name,
                        &hit.path,
                        hit.size,
                        hit.mtime,
                        hit.is_directory,
                        options,
                        prefer_native,
                        cancel,
                    )
                    .await
                })
                .await;
            this.update(cx, |this, cx| {
                if !preview::is_current_generation(this.preview_gen, generation, loaded.generation)
                {
                    return;
                }
                // 同一文件已经在播：迟到的卡片结果不能把宿主换掉。
                #[cfg(windows)]
                if this.preview.kind == PreviewKind::NativeOffice
                    && this.preview.native.is_some()
                    && this.preview.meta.as_ref().map(|m| m.path.as_str())
                        == loaded.meta.as_ref().map(|m| m.path.as_str())
                {
                    return;
                }
                this.preview_options = options;
                this.pdf_count = loaded.pdf.map(|pdf| pdf.count).unwrap_or(0);
                if let Some(pdf) = loaded.pdf {
                    this.pdf_options.page = pdf.page;
                    this.preview_options.page = pdf.page;
                }
                {
                    use std::io::Write as _;
                    let _ = writeln!(
                        std::io::stderr(),
                        "[load] gen={} kind={:?} pdf={} page={}",
                        generation,
                        loaded.kind,
                        loaded.pdf.is_some(),
                        loaded.pdf.map(|p| p.page).unwrap_or(99)
                    );
                }
                this.preview = loaded;
                // 自渲染 PDF 页：顺手取本页命中框（翻页重载也会经过这里）。
                // 预取（request 时并行发出）通常已命中：仅当框缺失/过期
                //（页被钳制、查询已换代）才按实际页补一次，避免重复请求。
                if let (Some(pdf), Some(meta)) =
                    (this.preview.pdf, this.preview.meta.clone())
                {
                    let hl_fresh = this.preview.pdf_hl_path.as_deref()
                        == Some(meta.path.as_str())
                        && this.preview.pdf_hl_page == Some(pdf.page)
                        && this.preview.pdf_hl_gen == Some(this.search_gen);
                    if !hl_fresh {
                        if let Some(h) = this.active_workspace_hit() {
                            let (idx, path) = (h.entry_idx, meta.path.clone());
                            this.fetch_pdf_boxes(idx, pdf.page, path, cx);
                        }
                    }
                } else if this.preview.kind == PreviewKind::Image {
                    // 图片：取 OCR 行框用于预览定位（首次/换图/换查询才请求）。
                    if let (Some(meta), Some(h)) =
                        (this.preview.meta.clone(), this.active_workspace_hit())
                    {
                        let fresh = this.preview.image_hl_path.as_deref()
                            == Some(meta.path.as_str())
                            && this.preview.image_hl_gen == Some(this.search_gen);
                        if !fresh {
                            this.fetch_image_boxes(h.entry_idx, meta.path.clone(), cx);
                        }
                    }
                }
                cx.notify();
                // 待跳的 PDF 页：加载完成后重试一次（take 掉避免同目标请求拦截）。
                if let Some((entry, h)) = this.pdf_jump_pending.take() {
                    this.goto_pdf_hit(entry, h, cx);
                }
                // PDF 栅格可能比全文晚到：到这里再试一次「跳到首个命中页」。
                this.maybe_auto_first_hit(cx);
            })
            .ok();
        }));
    }

    fn move_sel(&mut self, key: ResultNavKey, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Search {
            self.workspace_move_selection(key, cx);
            return;
        }
        if let Some(index) = move_result_selection(self.selected, key, self.hits.len()) {
            let label = match key {
                ResultNavKey::ArrowDown => "down",
                ResultNavKey::ArrowUp => "up",
                ResultNavKey::Home => "home",
                ResultNavKey::End => "end",
            };
            self.record_key(label, "move", Some(index));
            self.set_selected(Some(index), cx);
            self.table.update(cx, |table, cx| {
                table.set_selected_row(index, cx);
                table.scroll_to_row(index, cx);
            });
        }
    }

    fn open_selected(&mut self, cx: &mut Context<Self>) {
        self.workspace_enter(cx);
    }
    fn reveal_selected(&mut self, cx: &mut Context<Self>) {
        self.workspace_reveal(cx);
    }

    fn toggle_diag(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| {
            let next = !session.prefs.diag_enabled;
            session.set_diag(next, cx);
        });
        cx.notify();
    }

    fn toggle_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_page.is_some() {
            return;
        }
        self.command_palette_open = !self.command_palette_open;
        if self.command_palette_open {
            self.command_palette_selected = 0;
            self.command_palette_query.update(cx, |q, cx| q.set_value(String::new(), window, cx));
            window.focus(&self.command_palette_query.read(cx).focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn command_palette_commands(&self) -> Vec<crate::command_palette::PaletteCommand> {
        vec![
            crate::command_palette::PaletteCommand { id: "focus_search", label: "聚焦搜索框", keywords: &["search", "find"], group: "导航" },
            crate::command_palette::PaletteCommand { id: "open_settings", label: "打开设置", keywords: &["settings", "preferences"], group: "导航" },
            crate::command_palette::PaletteCommand { id: "open_settings_index", label: "设置：索引与服务", keywords: &["index", "service"], group: "设置" },
            crate::command_palette::PaletteCommand { id: "open_settings_diagnostics", label: "设置：诊断", keywords: &["diagnostics", "debug"], group: "设置" },
            crate::command_palette::PaletteCommand { id: "toggle_diag", label: "切换诊断浮层", keywords: &["diag", "debug"], group: "视图" },
            crate::command_palette::PaletteCommand { id: "workspace_back", label: "后退", keywords: &["back"], group: "导航" },
            crate::command_palette::PaletteCommand { id: "workspace_forward", label: "前进", keywords: &["forward"], group: "导航" },
            crate::command_palette::PaletteCommand { id: "reveal_selected", label: "在目录中定位", keywords: &["reveal", "locate"], group: "文件" },
            crate::command_palette::PaletteCommand { id: "bulk_rename", label: "批量重命名", keywords: &["rename", "batch", "批量"], group: "文件" },
        ]
    }

    fn run_command_palette_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.command_palette_query.read(cx).value().to_string();
        let cmds = self.command_palette_commands();
        let matches = crate::command_palette::filter(&cmds, &query);
        let idx = self.command_palette_selected.min(matches.len().saturating_sub(1));
        let Some(m) = matches.get(idx) else {
            self.command_palette_open = false;
            cx.notify();
            return;
        };
        let id = m.command.id;
        self.command_palette_open = false;
        cx.notify();
        match id {
            "focus_search" => {
                if self.workspace.mode == ViewMode::Directory {
                    self.focus_directory_filter(window, cx);
                } else {
                    self.workspace_switch(ViewMode::Search, cx);
                    window.focus(&self.search.read(cx).focus_handle(cx), cx);
                }
            }
            "open_settings" => self.open_settings_page(window, cx),
            "open_settings_index" => self.open_settings_page_at(Some("index"), window, cx),
            "open_settings_diagnostics" => self.open_settings_page_at(Some("diagnostics"), window, cx),
            "toggle_diag" => self.toggle_diag(cx),
            "workspace_back" => {
                if !self.text_edit_active(window, cx) { self.workspace_history(false, cx); }
            }
            "workspace_forward" => {
                if !self.text_edit_active(window, cx) { self.workspace_history(true, cx); }
            }
            "reveal_selected" => self.reveal_selected(cx),
            "bulk_rename" => self.open_bulk_rename(window, cx),
            _ => {}
        }
    }

    fn toggle_panel(
        &mut self,
        kind: search_logic::PanelKind,
        currently_open: bool,
        cx: &mut Context<Self>,
    ) {
        let force = if currently_open {
            Some(ForceState::Hide)
        } else {
            Some(ForceState::Show)
        };
        match kind {
            search_logic::PanelKind::Sidebar => self.sidebar_force = force,
            search_logic::PanelKind::Preview => self.preview_force = force,
        }
        self.session.update(cx, |session, cx| match kind {
            search_logic::PanelKind::Sidebar => session.set_panels(Some(!currently_open), None, cx),
            search_logic::PanelKind::Preview => session.set_panels(None, Some(!currently_open), cx),
        });
        if matches!(kind, search_logic::PanelKind::Preview) {
            if currently_open {
                self.pause_preview();
            } else {
                self.preview_active_selection(cx);
            }
        }
        cx.notify();
    }

    fn tokens(cx: &App) -> FindxTokens {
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

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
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

    fn pdf_action(&mut self, action: &str, cx: &mut Context<Self>) {
        if !self.preview_is_current() || self.pdf_count == 0 { return; }
        let previous_page = self.pdf_options.page;
        let previous_edge = if self.pdf_options.fit_width {
            1600u32
        } else {
            (1600. * self.pdf_options.zoom).clamp(400., 3072.) as u32
        };
        match action {
            "first" => self.pdf_options.page = 0,
            "previous" => self.pdf_options.navigate(-1, self.pdf_count),
            "next" => self.pdf_options.navigate(1, self.pdf_count),
            "last" => self.pdf_options.page = self.pdf_count.saturating_sub(1),
            "minus" => self.pdf_options.scale(1. / 1.25),
            "plus" => self.pdf_options.scale(1.25),
            "fit" => self.pdf_options.fit_width = true,
            "actual" => {
                self.pdf_options.fit_width = false;
                self.pdf_options.zoom = 1.;
            }
            _ => return,
        }
        let edge = if self.pdf_options.fit_width {
            1600u32
        } else {
            (1600. * self.pdf_options.zoom).clamp(400., 3072.) as u32
        };
        // Fit/100%/zoom can relayout the current raster immediately. Reload only when
        // the page changed or a sharper (or smaller) decode is actually required.
        if self.pdf_options.page != previous_page || edge != previous_edge {
            self.request_preview(cx, false);
        } else {
            self.preview_options = self.pdf_options;
        }
        cx.notify();
    }
    /// docx 正文：高变高虚拟列表（ListState），按需渲染可见段，没有段数上限。
    /// Scroll events downgrade the visible cards to draft quality; after a
    /// short idle they repaint with images and full runs.
    /// PPTX 版式：固定高度卡片的虚拟列表，只渲染可见页。
    fn deck_list_view(&mut self, tokens: FindxTokens, _cx: &mut Context<Self>) -> AnyElement {
        let Some(deck) = self.deck.clone() else {
            return div().into_any_element();
        };
        let visible = std::rc::Rc::new(crate::ui::pptx_layout::visible_slides(&deck));
        let count = visible.len();
        if count == 0 {
            return div().into_any_element();
        }
        let width = (self.actual_preview_width - 24.).max(120.);
        let hits = std::rc::Rc::new(self.deck_hits.clone());
        let list_tokens = tokens.clone();
        let list = gpui_kit::uniform_list("pptx-slides", count, move |range, _w, _cx| {
            range
                .map(|pos| {
                    let idx = visible.get(pos).copied().unwrap_or(0);
                    crate::ui::pptx_layout::render_slide(
                        &deck,
                        idx,
                        &hits,
                        &list_tokens,
                        width,
                        crate::ui::pptx_layout::RenderQuality::Full,
                    )
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&self.deck_scroll)
        .size_full()
        .min_h_0();
        div()
            .relative()
            .w_full()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .bottom(px(0.))
                    .right(px(14.))
                    .child(list),
            )
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .w(px(12.))
                    .child(
                        Scrollbar::vertical(&self.deck_scroll)
                            .viewport_from_layout()
                            .mode(ScrollbarMode::Always)
                            .styles(|styles| {
                                styles
                                    .track(|style| style.bg(tokens.border_soft))
                                    .thumb(|style| style.bg(tokens.text_tertiary))
                                    .thumb_hover(|style| style.bg(tokens.text_secondary))
                                    .thumb_active(|style| style.bg(tokens.accent))
                            }),
                    ),
            )
            .into_any_element()
    }

    fn docx_list_view(&mut self, tokens: FindxTokens, cx: &mut Context<Self>) -> AnyElement {
        let Some(doc) = self.docx_doc.clone() else {
            return div().into_any_element();
        };
        // 渲染前保证列表项数与文档块数一致（解析完成/换文件/reset 时机都可能错开）。
        // 用统一高度提示重置：未测量项按 0 高会让滚动条/跳转整体失真。
        if self.docx_list.item_count() != doc.blocks.len() {
            self.docx_avg_h = doc.avg_block_height();
            self.docx_hint_restored = false;
            self.docx_list
                .reset_with_uniform_height(doc.blocks.len(), gpui::px(self.docx_avg_h));
        }
        // gpui 的 list 在**首次布局**（宽度未知）时会把所有 height hint 清成 0：
        // 之后滚动条只剩「已测量项」的高度，几千块的文档滑块比例会严重偏小，
        // 拖动/跳转也失去依据。这里在布局后补一次统一高度提示（只补一次，
        // 否则每帧重建 SumTree 会把已测量项也打回未测量）。
        if !self.docx_hint_restored && self.docx_list.item_count() > 24 {
            let expected = self.docx_list.item_count() as f32 * self.docx_avg_h * 0.5;
            if self.docx_list.max_offset_for_scrollbar().y < gpui::px(expected) {
                self.docx_list
                    .clone()
                    .with_uniform_item_height(gpui::px(self.docx_avg_h));
                self.docx_hint_restored = true;
                cx.notify();
            }
        }
        let hits = std::rc::Rc::new(self.docx_hits.clone());
        let list = gpui_kit::list(self.docx_list.clone(), move |ix, _w, _cx| {
            let hits = hits.clone();
            // 每个 item 包一层 w_full 行（与 gpui-component 的 message_scroller
            // 用法一致）；直接把段落元素交给 list 时，行宽可能塌成 0。
            div()
                .w_full()
                .min_w_0()
                .child(crate::ui::rich_view::render_docx_block(
                    doc.as_ref(),
                    ix,
                    &hits,
                    &tokens,
                ))
                .into_any_element()
        })
        // List 必须显式给满尺寸，否则在 flex 列里高度塌成 0（只闪一下）。
        .size_full()
        .min_h_0();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            // 正文左右留白：左 12px，右侧给滚动条留 14px（12px 条 + 2px 间隙），
            // 这样文字不会压在滚动条下面，左右观感基本对称。
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .left(px(12.))
                    .bottom(px(0.))
                    .right(px(14.))
                    .child(list),
            )
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .w(px(12.))
                    .child(
                        Scrollbar::vertical(&self.docx_list)
                            .viewport_from_layout()
                            .mode(ScrollbarMode::Always)
                            .styles(|styles| {
                                styles
                                    .track(|style| style.bg(tokens.border_soft))
                                    .thumb(|style| style.bg(tokens.text_tertiary))
                                    .thumb_hover(|style| style.bg(tokens.text_secondary))
                                    .thumb_active(|style| style.bg(tokens.accent))
                            }),
                    ),
            )
            .into_any_element()
    }

    /// md 块虚拟列表：与 docx 相同的变高列表 + 右侧滚动条。
    fn md_list_view(&mut self, tokens: FindxTokens, cx: &mut Context<Self>) -> AnyElement {
        let Some(doc) = self.md_doc.clone() else {
            return div().into_any_element();
        };
        if self.md_list.item_count() != doc.blocks.len() {
            self.md_hint_restored = false;
            self.md_list
                .reset_with_uniform_height(doc.blocks.len(), gpui::px(self.md_avg_h));
        }
        // 首次布局会把 height hint 清成 0：布局后补一次统一高度（同 docx）。
        if !self.md_hint_restored && self.md_list.item_count() > 24 {
            let expected = self.md_list.item_count() as f32 * self.md_avg_h * 0.5;
            if self.md_list.max_offset_for_scrollbar().y < gpui::px(expected) {
                self.md_list
                    .clone()
                    .with_uniform_item_height(gpui::px(self.md_avg_h));
                self.md_hint_restored = true;
                cx.notify();
            }
        }
        let hits = std::rc::Rc::new(self.md_hits.clone());
        let list = gpui_kit::list(self.md_list.clone(), move |ix, _w, _cx| {
            let hits = hits.clone();
            div()
                .w_full()
                .min_w_0()
                .child(crate::ui::rich_view::render_md_block(
                    &doc, ix, &hits, &tokens,
                ))
                .into_any_element()
        })
        .size_full()
        .min_h_0();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .left(px(12.))
                    .bottom(px(0.))
                    .right(px(14.))
                    .child(list),
            )
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .w(px(12.))
                    .child(
                        Scrollbar::vertical(&self.md_list)
                            .viewport_from_layout()
                            .mode(ScrollbarMode::Always)
                            .styles(|styles| {
                                styles
                                    .track(|style| style.bg(tokens.border_soft))
                                    .thumb(|style| style.bg(tokens.text_tertiary))
                                    .thumb_hover(|style| style.bg(tokens.text_secondary))
                                    .thumb_active(|style| style.bg(tokens.accent))
                            }),
                    ),
            )
            .into_any_element()
    }

    /// 预览视图条：左侧当前视图的操作（PDF 页码/缩放），右侧「系统版式」开关。
    fn render_view_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // 只有 PDF 需要额外的页操作条；系统版式按钮在文件头右侧。
        let has_pdf_controls = self.preview.pdf.is_some() && self.preview_snippet_view;
        if !has_pdf_controls {
            return None;
        }
        let tokens = Self::tokens(cx);
        Some(
            h_flex()
                .w_full()
                .flex_shrink_0()
                .items_center()
                .gap_1()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(tokens.border_soft)
                .child(self.render_pdf_controls(cx))
                .into_any_element(),
        )
    }

    /// 进入/退出系统版式：只在点击时发生，绝不自动启动。
    fn toggle_system_preview(&mut self, cx: &mut Context<Self>) {
        if !self
            .preview
            .meta
            .as_ref()
            .is_some_and(|m| crate::preview_panel::system_supported(&m.path))
        {
            return;
        }
        self.system_preview = !self.system_preview;
        self.preview_snippet_view = !self.system_preview;
        self.preview_snippet_lock = true;
        self.request_preview(cx, false);
        cx.notify();
    }

    fn render_pdf_controls(&self, cx: &Context<Self>) -> impl IntoElement {
        let page = self.preview_options.page;
        h_flex()
            .w_full()
            .flex_shrink_0()
            .px_1()
            .py_1()
            .gap(px(2.))
            .items_center()
            .children(
                [
                    ("first", "|‹", "首页", page == 0),
                    ("previous", "‹", "上一页", page == 0),
                    ("next", "›", "下一页", page + 1 >= self.pdf_count),
                    ("last", "›|", "末页", page + 1 >= self.pdf_count),
                ]
                .into_iter()
                .map(|(id, _label, name, disabled)| {
                    let e = cx.entity();
                    Button::new(id)
                        .ghost()
                        .icon(Icon::default().path(match id {
                            "first" => "icons/chevrons-left.svg",
                            "previous" => "icons/chevron-left.svg",
                            "next" => "icons/chevron-right.svg",
                            _ => "icons/chevrons-right.svg",
                        }))
                        .tooltip(name)
                        .accessibility_label(name)
                        .w(px(20.))
                        .h(px(24.))
                        .px_0()
                        .text_xs()
                        .disabled(disabled || !self.preview_is_current())
                        .on_click(move |_, _, cx| e.update(cx, |this, cx| this.pdf_action(id, cx)))
                }),
            )
            .child(
                div()
                    .id("pdf-page-counter")
                    .role(gpui_kit::accesskit::Role::Label)
                    .aria_label(format!(
                        "PDF 第 {} / {} 页，{}",
                        page + 1,
                        self.pdf_count,
                        if self.preview.pdf.is_some() {
                            "已加载"
                        } else {
                            "正在加载"
                        }
                    ))
                    .w(px(30.))
                    .text_xs()
                    .whitespace_nowrap()
                    .child(format!("{}/{}", page + 1, self.pdf_count)),
            )
            .children(
                [("minus", "−"), ("plus", "+")]
                    .into_iter()
                    .map(|(id, _label)| {
                        let e = cx.entity();
                        Button::new(id)
                            .disabled(!self.preview_is_current())
                            .ghost()
                            .icon(if id == "minus" {
                                IconName::Minus
                            } else {
                                IconName::Plus
                            })
                            .tooltip(if id == "minus" { "缩小（-）" } else { "放大（+）" })
                            .accessibility_label(if id == "minus" { "缩小" } else { "放大" })
                            .w(px(20.))
                            .h(px(24.))
                            .px_0()
                            .on_click(move |_, _, cx| {
                                e.update(cx, |this, cx| this.pdf_action(id, cx))
                            })
                    }),
            )
            .child({
                let e = cx.entity();
                Button::new("fit")
                    .disabled(!self.preview_is_current())
                    .ghost()
                    .icon(Icon::default().path("icons/move-horizontal.svg"))
                    .tooltip("适应宽度（0）")
                    .accessibility_label("适宽")
                    .selected(self.preview_options.fit_width)
                    .w(px(22.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .on_click(move |_, _, cx| e.update(cx, |this, cx| this.pdf_action("fit", cx)))
            })
            .child({
                let e = cx.entity();
                Button::new("actual")
                    .disabled(!self.preview_is_current())
                    .ghost()
                    .icon(Icon::default().path("icons/scan.svg"))
                    .tooltip("恢复 100% 原始大小")
                    .accessibility_label("100%")
                    .w(px(22.))
                    .h(px(24.))
                    .px_0()
                    .text_xs()
                    .on_click(move |_, _, cx| {
                        e.update(cx, |this, cx| this.pdf_action("actual", cx))
                    })
            })
    }
    /// PDF 页面视图：光栅页 + 本页命中黄框（命中上下文与独立预览共用）。
    fn pdf_page_view(
        &mut self,
        state: &PreviewState,
        docked: bool,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(pdf) = state.pdf else {
            return div().into_any_element();
        };
        let Some(image) = state.image.clone() else {
            return div()
                .p_3()
                .text_sm()
                .text_color(tokens.text_secondary)
                .child("PDF 页面不可用")
                .into_any_element();
        };
        let (_, _, width, height) = self
            .pdf_page_geometry(state, docked)
            .unwrap_or((1.0, 1.0, pdf.width.max(1.0), pdf.height.max(1.0)));
        let pan = self.preview_pan;
        let show_hl = docked
            && state.pdf_hl_page == Some(pdf.page)
            && state
                .pdf_hl_path
                .as_deref()
                .zip(state.meta.as_ref().map(|m| m.path.as_str()))
                .is_some_and(|(a, b)| a == b);
        let hl = if show_hl {
            state.pdf_highlights.clone()
        } else {
            Vec::new()
        };
        // 当前选中的命中在本页的第几个框（用于高亮区分）。
        let active_box = if docked {
            self.pdf_hit_pages
                .as_ref()
                .and_then(|(entry, g, pages)| {
                    if *g != self.search_gen {
                        return None;
                    }
                    if *entry != self.active_workspace_hit()?.entry_idx {
                        return None;
                    }
                    if pages.get(self.snippet_window).copied() != Some(pdf.page) {
                        return None;
                    }
                    let first = pages.iter().position(|&p| p == pdf.page)?;
                    Some(self.snippet_window.saturating_sub(first))
                })
        } else {
            None
        };
        let sx = width / pdf.width.max(1.);
        let sy = height / pdf.height.max(1.);
        let mut stack = div().relative().child(
            img(image)
                .w(px(width))
                .h(px(height))
                .object_fit(ObjectFit::Contain),
        );
        for (i, r) in hl.iter().enumerate() {
            let (w, h) = ((r[2] - r[0]) * sx, (r[3] - r[1]) * sy);
            if w <= 0. || h <= 0. {
                continue;
            }
            let active = active_box == Some(i);
            let mut box_el = div()
                .absolute()
                .left(px(r[0] * sx))
                .top(px(r[1] * sy))
                .w(px(w))
                .h(px(h));
            box_el = if active {
                box_el
                    .bg(rgba(0xffa00044))
                    .border_2()
                    .border_color(rgba(0xff7a00ff))
            } else {
                box_el
                    .bg(rgba(0x4a90e233))
                    .border_1()
                    .border_color(rgba(0x2f6fe0ff))
            };
            stack = stack.child(box_el);
        }
        let mut col = v_flex().p_3().gap_1();
        if !docked {
            if let Some(note) = &state.image_note {
                col = col.child(
                    div()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(note.clone()),
                );
            }
        }
        if !state.pdf_highlights.is_empty() && show_hl {
            let total_hits = self.pdf_hit_pages.as_ref().map(|(_, _, p)| p.len()).unwrap_or(0);
            col = col.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(format!(
                        "命中 {}/{} · 第 {}/{} 页 · 本页 {} 个框{}",
                        (self.snippet_window + 1).min(total_hits.max(1)),
                        total_hits,
                        pdf.page + 1,
                        pdf.count,
                        state.pdf_highlights.len(),
                        if active_box.is_some() {
                            "（当前命中已框出）"
                        } else {
                            "（未定位到本页命中）"
                        }
                    )),
            );
        }
        let bounds_cell = self.preview_view_bounds.clone();
        let bounds_dirty = std::rc::Rc::new(std::cell::Cell::new(false));
        let bounds_dirty_paint = bounds_dirty.clone();
        let zoom_owner = cx.entity();
        div()
            .relative()
            .w_full()
            .h_full()
            .min_h_0()
            .min_w_0()
            .key_context("PreviewZoom")
            .track_focus(&self.preview_zoom_focus)
            .on_action(cx.listener(|this, _: &PreviewResetZoom, _, cx| {
                this.preview_reset_zoom(cx);
            }))
            // 普通滚轮保留滚动/翻页语义；只有 Ctrl+滚轮才缩放。
            .on_scroll_wheel(cx.listener(|this, event: &ScrollEvent, _, cx| {
                if event.modifiers.control {
                    this.preview_zoom_wheel(event, cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.preview_zoom_focus.focus(window, cx);
                    if event.click_count >= 2 {
                        this.preview_toggle_zoom(cx);
                    } else {
                        this.preview_drag = Some((event.position, this.preview_pan));
                    }
                    cx.stop_propagation();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                let Some((start, base)) = this.preview_drag else {
                    return;
                };
                this.preview_pan = point(
                    px(f32::from(base.x) + f32::from(event.position.x) - f32::from(start.x)),
                    px(f32::from(base.y) + f32::from(event.position.y) - f32::from(start.y)),
                );
                cx.notify();
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                if this.preview_drag.take().is_some() {
                    cx.notify();
                }
            }))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| {
                if this.preview_drag.take().is_some() {
                    cx.notify();
                }
            }))
            .child(
                div()
                    .id("pdf-hit-scroll")
                    .size_full()
                    .track_scroll(&self.pdf_scroll)
                    .overflow_y_scroll()
                    .overflow_x_scroll()
                    .child(
                        col.child(
                            div()
                                .relative()
                                .left(px(f32::from(pan.x)))
                                .top(px(f32::from(pan.y)))
                                .child(stack),
                        ),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    .w(px(12.))
                    .child(
                        Scrollbar::vertical(&self.pdf_scroll)
                            .viewport_from_layout()
                            .mode(ScrollbarMode::Always)
                            .styles(|styles| {
                                styles
                                    .track(|style| style.bg(tokens.border_soft))
                                    .thumb(|style| style.bg(tokens.text_tertiary))
                                    .thumb_hover(|style| style.bg(tokens.text_secondary))
                                    .thumb_active(|style| style.bg(tokens.accent))
                            }),
                    ),
            )
            .child(
                canvas(
                    move |bounds, _, _| {
                        let old = bounds_cell.get();
                        if old.origin != bounds.origin || old.size != bounds.size {
                            bounds_cell.set(bounds);
                            bounds_dirty.set(true);
                        }
                    },
                    move |_, _, _, cx| {
                        if bounds_dirty_paint.replace(false) {
                            let _ = zoom_owner.update(cx, |_, cx| cx.notify());
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )            .into_any_element()
    }

    /// 音视频共用的一行控件：圆形播放、时间、进度、打开。
    fn media_transport(
        &mut self,
        seek_id: &'static str,
        video: bool,
        path: Option<String>,
        info: &crate::preview::MediaInfo,
        tokens: crate::theme::FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let total_label = if info.duration_ms > 0 {
            preview::format_media_clock(info.duration_ms)
        } else {
            info.duration.clone().unwrap_or_else(|| "0:00".into())
        };
        let ratio = if info.duration_ms > 0 {
            (info.position_ms as f32 / info.duration_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let seek_bounds = std::rc::Rc::new(std::cell::Cell::new(Bounds::default()));
        let seek_paint = seek_bounds.clone();
        let starting = info.starting;
        let playing = info.playing;
        let glyph = if starting {
            "…"
        } else if playing {
            "❚❚"
        } else {
            "▶"
        };
        let play_path = path.clone();
        let seek_path = path.clone();

        let mut row = h_flex()
            .w_full()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .id(SharedString::from(format!("{seek_id}-play")))
                    .flex_shrink_0()
                    .w(px(32.))
                    .h(px(32.))
                    .rounded_full()
                    .bg(tokens.accent)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|d| d.bg(tokens.accent_hover))
                    .child(
                        div()
                            .text_xs()
                            .text_color(gpui_kit::white())
                            .when(!playing && !starting, |d| d.pl(px(1.)))
                            .child(glyph),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if starting {
                                cx.stop_propagation();
                                return;
                            }
                            if let Some(path) = play_path.clone() {
                                #[cfg(windows)]
                                {
                                    if video {
                                        this.toggle_in_app_video(path, cx);
                                    } else {
                                        this.toggle_in_app_audio(path, cx);
                                    }
                                }
                            }
                            cx.stop_propagation();
                        }),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .child(preview::format_media_clock(info.position_ms)),
            )
            .child({
                let seek_video = video;
                div()
                    .id(seek_id)
                    .relative()
                    .occlude()
                    .flex_1()
                    .min_w(px(48.))
                    .h(px(18.))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            let bounds = seek_bounds.get();
                            let width = f32::from(bounds.size.width);
                            if width > 1.0 {
                                if let Some(path) = seek_path.clone() {
                                    let x = f32::from(event.position.x)
                                        - f32::from(bounds.origin.x);
                                    let ratio = (x / width).clamp(0.0, 1.0) as f64;
                                    #[cfg(windows)]
                                    {
                                        if seek_video {
                                            this.seek_in_app_video(path, ratio, cx);
                                        } else {
                                            this.seek_in_app_audio(path, ratio, cx);
                                        }
                                    }
                                }
                            }
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                seek_paint.set(bounds);
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .top(px(7.))
                            .h(px(4.))
                            .rounded_full()
                            .bg(tokens.border)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .bg(tokens.accent)
                                    .w(gpui_kit::relative(ratio)),
                            ),
                    )
            })
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .child(total_label),
            );
        if let Some(path) = path {
            if video {
                let fullscreen = self.video_fullscreen;
                row = row.child(
                    div()
                        .id(SharedString::from(format!("{seek_id}-full")))
                        .flex_shrink_0()
                        .px_1()
                        .h(px(24.))
                        .flex()
                        .items_center()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .hover(|style| {
                            style
                                .bg(tokens.hover)
                                .text_color(tokens.text_primary)
                        })
                        .child(if fullscreen { "退出" } else { "全屏" })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.set_video_fullscreen(!this.video_fullscreen, cx);
                                cx.stop_propagation();
                            }),
                        ),
                );
            }
            row = row.child(
                div()
                    .id(SharedString::from(format!("{seek_id}-open")))
                    .flex_shrink_0()
                    .px_1()
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .hover(|style| {
                        style
                            .bg(tokens.hover)
                            .text_color(tokens.text_primary)
                    })
                    .child("打开")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |_this, _, _, cx| {
                            // ShellExecute 必须离开界面线程。在窗口过程里同步调用时，
                            // 外壳扩展抛出的 C++ 异常会穿过不能展开的窗口过程，进程直接退出。
                            let path = path.clone();
                            cx.spawn(async move |this, cx| {
                                let result = cx
                                    .background_spawn(async move {
                                        crate::open_path::open_path(&path)
                                    })
                                    .await;
                                this.update(cx, |this, cx| {
                                    if let Err(e) = result {
                                        if let Some(info) = this.preview.media.as_mut() {
                                            info.note = Some(e);
                                        }
                                        cx.notify();
                                    }
                                })
                                .ok();
                            })
                            .detach();
                            cx.stop_propagation();
                        }),
                    ),
            );
        }

        let mut col = v_flex().w_full().gap_1().child(row);
        if let Some(note) = info.note.clone() {
            col = col.child(
                div()
                    .w_full()
                    .text_xs()
                    .text_color(tokens.error)
                    .child(note),
            );
        }
        col.into_any_element()
    }

    fn audio_card_view(
        &mut self,
        state: &PreviewState,
        info: &crate::preview::MediaInfo,
        tokens: crate::theme::FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = state.meta.as_ref().map(|m| m.path.clone());
        let title = info
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                state.meta.as_ref().and_then(|meta| {
                    std::path::Path::new(&meta.name)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                })
            })
            .unwrap_or_else(|| "音频".into());
        let subtitle = match (info.artist.clone(), info.album.clone()) {
            (Some(artist), Some(album)) => Some(format!("{artist} · {album}")),
            (Some(artist), None) => Some(artist),
            (None, Some(album)) => Some(album),
            (None, None) => None,
        };
        let mut card = v_flex().w(px(260.)).max_w_full().gap_2().items_center();
        if let Some(image) = state.image.clone() {
            let edge = 168.0_f32;
            let w = state.image_width.max(1) as f32;
            let h = state.image_height.max(1) as f32;
            let scale = edge / w.max(h);
            card = card.child(
                div()
                    .w(px((w * scale).max(1.0)))
                    .h(px((h * scale).max(1.0)))
                    .rounded_md()
                    .overflow_hidden()
                    .bg(tokens.surface_raised)
                    .child(
                        img(image)
                            .w(px((w * scale).max(1.0)))
                            .h(px((h * scale).max(1.0))),
                    ),
            );
        } else {
            card = card.child(
                div()
                    .w(px(168.))
                    .h(px(168.))
                    .rounded_md()
                    .bg(tokens.surface_raised)
                    .border_1()
                    .border_color(tokens.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_size(px(28.))
                            .text_color(tokens.text_tertiary)
                            .child("♪"),
                    ),
            );
        }
        card = card.child(
            div()
                .w_full()
                .text_center()
                .text_sm()
                .text_color(tokens.text_primary)
                .text_ellipsis()
                .child(title),
        );
        if let Some(subtitle) = subtitle {
            card = card.child(
                div()
                    .w_full()
                    .text_center()
                    .text_xs()
                    .text_color(tokens.text_secondary)
                    .text_ellipsis()
                    .child(subtitle),
            );
        }
        if let Some(bitrate) = info.bitrate.clone() {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(bitrate),
            );
        }
        card = card.child(self.media_transport(
            "preview-audio-seek",
            false,
            path,
            info,
            tokens,
            cx,
        ));
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .px_4()
            .py_5()
            .child(card)
            .into_any_element()
    }

    fn render_video_fullscreen(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.video_fullscreen {
            return None;
        }
        let still = self.preview.kind == PreviewKind::Media
            && self.preview.media.as_ref().is_some_and(|info| info.video);
        if !still {
            self.video_fullscreen = false;
            return None;
        }
        // 菜单和全屏层都会铺满窗口。菜单打开时先拿掉这层，否则菜单画在黑底下面。
        let menu_open = self.workspace.show_actions
            || self.file_actions.native_menu.is_open()
            || self.workspace.address_menu.is_some()
            || self.workspace.recent_menu.is_some()
            || self.file_actions.keyboard_menu.is_some();
        if menu_open {
            #[cfg(windows)]
            if let Some(video) = &self.video {
                video.surface().hide();
            }
            return None;
        }
        let info = self.preview.media.clone().unwrap_or_default();
        let image = self.preview.image.clone();
        let path = self.preview.meta.as_ref().map(|meta| meta.path.clone());
        let tokens = Self::tokens(cx);
        #[cfg(windows)]
        let surface = self.video.as_ref().and_then(|video| {
            path.as_ref()
                .filter(|p| video.same_file(p))
                .map(|_| video.surface())
        });
        #[cfg(windows)]
        let show_surface = surface.is_some() && info.note.is_none();
        #[cfg(windows)]
        let surface_allowed = crate::preview_visibility::surface_allowed(
            show_surface,
            self.workspace.show_actions || self.file_actions.native_menu.is_open(),
            self.workspace.address_menu.is_some() || self.workspace.recent_menu.is_some(),
            self.file_actions.keyboard_menu.is_some(),
        );

        let stage_path = path.clone();
        let block_stage = info.starting;
        let playing = info.playing;
        let mut stage = div()
            .id("preview-video-fullscreen-stage")
            .relative()
            .w_full()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .bg(rgba(0x000000ff))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if event.click_count >= 2 {
                        this.set_video_fullscreen(false, cx);
                        cx.stop_propagation();
                        return;
                    }
                    if block_stage {
                        cx.stop_propagation();
                        return;
                    }
                    if let Some(path) = stage_path.clone() {
                        #[cfg(windows)]
                        this.toggle_in_app_video(path, cx);
                    }
                    cx.stop_propagation();
                }),
            );
        if !playing {
            if let Some(image) = image {
                stage = stage.child(img(image).size_full().object_fit(ObjectFit::Contain));
            }
            let glyph = if info.starting { "…" } else { "▶" };
            stage = stage.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(64.))
                            .h(px(64.))
                            .rounded_full()
                            .bg(rgba(0x00000066))
                            .border_1()
                            .border_color(rgba(0xffffff55))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .text_color(gpui_kit::white())
                                    .when(!info.starting, |d| d.pl(px(2.)))
                                    .child(glyph),
                            ),
                    ),
            );
        }
        #[cfg(windows)]
        if let Some(surface) = surface {
            stage = stage.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        if surface_allowed {
                            surface.place(bounds, window.scale_factor());
                        } else {
                            surface.hide();
                        }
                    },
                )
                .absolute()
                .inset_0(),
            );
        }

        let transport = self.media_transport(
            "preview-video-fullscreen-seek",
            true,
            path,
            &info,
            tokens,
            cx,
        );
        let layer = v_flex()
            .id("video-fullscreen")
            .absolute()
            .inset_0()
            .size_full()
            .occlude()
            .bg(rgba(0x000000ff))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(stage)
            .child(
                div()
                    .w_full()
                    .px_4()
                    .pt_2()
                    .pb_3()
                    .bg(tokens.surface)
                    .child(transport),
            );
        Some(
            deferred(layer)
                .with_priority(gpui_kit::base::POPUP_PRIORITY)
                .into_any_element(),
        )
    }

    fn video_frame_ratio(state: &PreviewState, info: &crate::preview::MediaInfo) -> f32 {
        if let Some(text) = info.dimensions.as_deref() {
            let parts: Vec<f32> = text
                .split(|c: char| !c.is_ascii_digit())
                .filter(|part| !part.is_empty())
                .filter_map(|part| part.parse().ok())
                .take(2)
                .collect();
            if parts.len() == 2 && parts[0] > 8.0 && parts[1] > 8.0 {
                return (parts[1] / parts[0]).clamp(0.35, 2.4);
            }
        }
        if state.image_width > 16 && state.image_height > 16 {
            let ratio = state.image_height as f32 / state.image_width as f32;
            if ratio.is_finite() {
                return ratio.clamp(0.35, 2.4);
            }
        }
        9.0 / 16.0
    }

    fn video_card_view(
        &mut self,
        state: &PreviewState,
        info: &crate::preview::MediaInfo,
        tokens: crate::theme::FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = state.meta.as_ref().map(|m| m.path.clone());
        #[cfg(windows)]
        let surface = self.video.as_ref().and_then(|video| {
            path.as_ref()
                .filter(|p| video.same_file(p))
                .map(|_| video.surface())
        });
        #[cfg(windows)]
        let show_surface = surface.is_some() && info.note.is_none();
        #[cfg(windows)]
        let surface_allowed = crate::preview_visibility::surface_allowed(
            show_surface,
            self.workspace.show_actions || self.file_actions.native_menu.is_open(),
            self.workspace.address_menu.is_some() || self.workspace.recent_menu.is_some(),
            self.file_actions.keyboard_menu.is_some(),
        );

        let stage_path = path.clone();
        let block_stage = info.starting;
        // 侧栏按画面比例给高度，宽度跟预览区。深色底不拉成整列。
        // 浮层仍然铺满。
        let fill_pane = self.quicklook;
        let mut stage = div()
            .id("preview-video-stage")
            .relative()
            .overflow_hidden()
            .bg(rgba(0x1b1e24ff))
            .cursor_pointer()
            .when(fill_pane, |stage| stage.w_full().flex_1().min_h_0().min_w_0())
            .when(!fill_pane, |stage| {
                // 高度不超过控制条上方的空位。竖屏放不下就收窄，操作条始终留在容器里。
                let ratio = Self::video_frame_ratio(state, info).max(0.35);
                let max_w = self.actual_preview_width.max(160.0);
                let measured = self.video_slot_height.get();
                let max_h = if measured > 64.0 { measured } else { 220.0 };
                let mut width = max_w;
                let mut height = width * ratio;
                if height > max_h {
                    height = max_h;
                    width = (height / ratio).clamp(96.0, max_w);
                }
                // 最低 96，但不能把舞台再撑出已测到的空位。
                let floor = 96.0_f32.min(max_h);
                if height < floor {
                    height = floor;
                }
                stage.w(px(width)).h(px(height)).flex_shrink_0()
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if event.click_count >= 2 {
                        this.set_video_fullscreen(true, cx);
                        cx.stop_propagation();
                        return;
                    }
                    if block_stage {
                        cx.stop_propagation();
                        return;
                    }
                    if let Some(path) = stage_path.clone() {
                        #[cfg(windows)]
                        this.toggle_in_app_video(path, cx);
                    }
                    cx.stop_propagation();
                }),
            );
        if let Some(image) = state.image.clone() {
            stage = stage.child(img(image).size_full().object_fit(ObjectFit::Contain));
        }
        if !info.playing {
            let glyph = if info.starting { "…" } else { "▶" };
            stage = stage.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(52.))
                            .h(px(52.))
                            .rounded_full()
                            .bg(rgba(0x00000066))
                            .border_1()
                            .border_color(rgba(0xffffff55))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(gpui_kit::white())
                                    .when(!info.starting, |d| d.pl(px(2.)))
                                    .child(glyph),
                            ),
                    ),
            );
        }
        #[cfg(windows)]
        if let Some(surface) = surface {
            let fullscreen = self.video_fullscreen;
            stage = stage.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        // 全屏层自己摆窗口。这里再摆一次会把画面缩回卡片。
                        if fullscreen {
                            return;
                        }
                        if surface_allowed {
                            surface.place(bounds, window.scale_factor());
                        } else {
                            surface.hide();
                        }
                    },
                )
                .absolute()
                .inset_0(),
            );
        }

        let transport = self.media_transport(
            "preview-video-seek",
            true,
            path,
            info,
            tokens,
            cx,
        );
        let mut meta = String::new();
        if let Some(dimensions) = info.dimensions.clone() {
            meta.push_str(&dimensions);
        }
        if let Some(bitrate) = info.bitrate.clone() {
            if !meta.is_empty() {
                meta.push_str(" · ");
            }
            meta.push_str(&bitrate);
        }
        let mut column = v_flex().w_full().min_w_0().items_center();
        if fill_pane {
            column = column.size_full().min_h_0().child(stage);
        } else {
            let slot_cell = self.video_slot_height.clone();
            let dirty = std::rc::Rc::new(std::cell::Cell::new(false));
            let dirty_paint = dirty.clone();
            let owner = cx.entity();
            column = column
                .size_full()
                .min_h_0()
                .overflow_hidden()
                .child(
                    div()
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .relative()
                        .overflow_hidden()
                        .child(
                            canvas(
                                move |bounds, _, _| {
                                    let h = bounds.size.height.as_f32();
                                    if (slot_cell.get() - h).abs() > 1.0 {
                                        slot_cell.set(h);
                                        dirty.set(true);
                                    }
                                },
                                move |_, _, _, cx| {
                                    if dirty_paint.replace(false) {
                                        let _ = owner.update(cx, |_, cx| cx.notify());
                                    }
                                },
                            )
                            .absolute()
                            .inset_0(),
                        )
                        // 画面脱离文档流，只能画在操作条上方的空位里，不会把操作条顶出去。
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .overflow_hidden()
                                .child(stage),
                        ),
                );
        }
        column = column.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_3()
                    .pt_2()
                    .pb_2()
                    .child(transport),
            );
        if !meta.is_empty() {
            column = column.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_3()
                    .pb_2()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(meta),
            );
        }
        column.into_any_element()
    }

    fn media_card_view(
        &mut self,
        state: &PreviewState,
        tokens: crate::theme::FindxTokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let info = state.media.clone().unwrap_or_default();
        if info.in_app {
            return self.audio_card_view(state, &info, tokens, cx);
        }
        if info.video {
            return self.video_card_view(state, &info, tokens, cx);
        }
        let path = state.meta.as_ref().map(|m| m.path.clone());
        let mut rows: Vec<(String, String)> = Vec::new();
        if let Some(v) = info.artist.clone() {
            rows.push(("艺术家".into(), v));
        }
        if let Some(v) = info.album.clone() {
            rows.push(("专辑".into(), v));
        }
        if let Some(v) = info.duration.clone() {
            rows.push(("时长".into(), v));
        }
        if let Some(v) = info.dimensions.clone() {
            rows.push(("尺寸".into(), v));
        }
        if let Some(v) = info.bitrate.clone() {
            rows.push(("比特率".into(), v));
        }

        let mut col = v_flex()
            .w_full()
            .p_3()
            .gap_3()
            .items_start();
        if let Some(note) = info.note.clone() {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(note),
            );
        }
        if let Some(image) = state.image.clone() {
            let max_edge = 240.0_f32;
            let w = state.image_width.max(1) as f32;
            let h = state.image_height.max(1) as f32;
            let scale = (max_edge / w.max(h)).min(1.0);
            col = col.child(
                div()
                    .w(px((w * scale).max(1.0)))
                    .h(px((h * scale).max(1.0)))
                    .rounded_md()
                    .overflow_hidden()
                    .child(
                        img(image)
                            .w(px((w * scale).max(1.0)))
                            .h(px((h * scale).max(1.0))),
                    ),
            );
        }
        let rows_empty = rows.is_empty();
        for (label, value) in rows {
            col = col.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_baseline()
                    .child(
                        div()
                            .w(px(56.))
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(label),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_sm()
                            .text_color(tokens.text_primary)
                            .text_ellipsis()
                            .child(value),
                    ),
            );
        }
        if !info.can_play && rows_empty && state.image.is_none() {
            col = col.child(
                div()
                    .text_sm()
                    .text_color(tokens.text_secondary)
                    .child("没有可用的系统预览处理器，也没有封面或媒体属性。"),
            );
        }
        if let Some(path) = path {
            if info.can_play {
                let play_path = path.clone();
                let starting = info.starting;
                col = col.child(
                    Button::new("preview-media-play")
                        .ghost()
                        .label(if starting { "正在打开…" } else { "播放" })
                        .disabled(starting)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_media_playback(play_path.clone(), cx);
                        })),
                );
            }
            col = col.child(
                Button::new("preview-media-open")
                    .ghost()
                    .label("用默认应用打开")
                    .on_click(cx.listener(move |_this, _, _, cx| {
                        // ShellExecute 必须离开界面线程。在窗口过程里同步调用时，
                        // 外壳扩展抛出的 C++ 异常会穿过不能展开的窗口过程，进程直接退出。
                        let path = path.clone();
                        cx.spawn(async move |this, cx| {
                            let result = cx
                                .background_spawn(async move {
                                    crate::open_path::open_path(&path)
                                })
                                .await;
                            this.update(cx, |this, cx| {
                                if let Err(e) = result {
                                    if let Some(info) = this.preview.media.as_mut() {
                                        info.note = Some(e);
                                    }
                                    cx.notify();
                                }
                            })
                            .ok();
                        })
                        .detach();
                    })),
            );
        }
        col.into_any_element()
    }

    /// 预览内容（不含头部/外壳）：从显式 `PreviewState` 渲染。
    /// 右侧面板与 Space 浮层里的压缩包条目共用这条内容链，不读取工作区命中。
    fn render_preview_content(
        &mut self,
        state: &PreviewState,
        layout: Option<&crate::archive_entry::ArchiveEntryLayout>,
        width: f32,
        docked: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = Self::tokens(cx);
        // 压缩包里的 Office 条目：真实版式优先于文字摘录。
        if let Some(layout) = layout {
            return self.render_archive_entry_layout(layout, width, tokens, cx);
        }
        match state.kind {
            PreviewKind::Empty => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .px_4()
                .child(
                    Icon::new(IconName::Eye)
                        .w(px(22.))
                        .h(px(22.))
                        .text_color(tokens.text_tertiary),
                )
                .child(
                    div()
                        .text_color(tokens.text_tertiary)
                        .text_sm()
                        .child("选择一条结果以预览"),
                )
                .into_any_element(),
            PreviewKind::NativeOffice => {
                #[cfg(windows)]
                {
                    if let Some(client) = &state.native {
                        let surface = client.surface.clone();
                        if surface.is_alive() {
                            canvas(
                                |_, _, _| (),
                                move |bounds, _, window, _| {
                                    // Placement cannot release a newer menu/page suppression.
                                    surface.place(bounds, window.scale_factor());
                                },
                            )
                            .size_full()
                            .into_any_element()
                        } else {
                            div()
                                .p_3()
                                .child("系统处理器已退出。可切换文字摘录或重试系统版式。")
                                .into_any_element()
                        }
                    } else {
                        div().child("系统预览未就绪").into_any_element()
                    }
                }
                #[cfg(not(windows))]
                {
                    div().child("系统预览需要 Windows").into_any_element()
                }
            }
            PreviewKind::Loading => div()
                .p_3()
                .text_sm()
                .text_color(tokens.text_secondary)
                .child(
                    state.message
                        .clone()
                        .unwrap_or_else(|| "正在加载预览…".into()),
                )
                .into_any_element(),
            PreviewKind::Error => v_flex()
                .p_3()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .text_color(tokens.text_secondary)
                        .child("暂时无法显示此文件。请检查本地可读性、文件关联，或稍后重试。"),
                )
                .child(
                    Button::new("preview-error-diagnostics")
                        .ghost()
                        .icon(IconName::Info)
                        .label(if self.preview_diagnostics {
                            "收起诊断"
                        } else {
                            "诊断详情"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.preview_diagnostics = !this.preview_diagnostics;
                            cx.notify();
                        })),
                )
                .when(self.preview_diagnostics, |view| {
                    view.child(
                        div()
                            .max_h(px(160.))
                            .overflow_y_scrollbar()
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child(
                                state.message
                                    .clone()
                                    .unwrap_or_else(|| "未提供额外诊断".into()),
                            ),
                    )
                })
                .into_any_element(),
            PreviewKind::Media => self.media_card_view(state, tokens, cx),
            PreviewKind::Unsupported => v_flex()
                .p_3()
                .gap_2()
                .child(
                    div().text_sm().text_color(tokens.text_secondary).child(
                        state.message
                            .clone()
                            .unwrap_or_else(|| "暂不支持此格式的内容预览".into()),
                    ),
                )
                .into_any_element(),
            PreviewKind::Image if state.pdf.is_some() => self.pdf_page_view(state, docked, tokens, cx),
            PreviewKind::Image => {
                // 压缩包内/外侧共用同一套图片预览：工具条、contain 适配、缩放平移。
                let mut col = v_flex()
                    .w_full()
                    .min_h_0()
                    .flex_1()
                    .px_3()
                    .pt_2()
                    .pb_3()
                    .gap_2();
                if let Some(note) = &state.image_note {
                    col = col.child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(note.clone()),
                    );
                }
                // 图片操作栏：与 PDF 页操作条同样的 20x24 ghost 图标按钮。
                col = col.child(self.render_image_toolbar(state, cx));
                let show_hl = state.image_hl_gen == Some(self.search_gen)
                    && state.image_hl_path.as_deref()
                        == state.meta.as_ref().map(|m| m.path.as_str());
                let rects = if show_hl {
                    state.image_highlights.clone()
                } else {
                    Vec::new()
                };
                // 换图时回到长边适配（100% = contain），不再沿用上一张的缩放。
                let cur_path = state.meta.as_ref().map(|m| m.path.clone());
                if cur_path.is_some() && self.preview_zoom_path != cur_path {
                    self.preview_zoom_path = cur_path;
                    self.preview_zoom = 1.0;
                    self.preview_pan = Default::default();
                }
                if !rects.is_empty() {
                    let active = self.snippet_window.min(rects.len() - 1);
                    let note = if rects.len() == 1 {
                        "OCR 命中 1 处 · 橙框为当前命中（叠加在原图上）".to_string()
                    } else {
                        format!(
                            "OCR 命中 {} 处 · 第 {} 处为橙框，其余为蓝框",
                            rects.len(),
                            active + 1
                        )
                    };
                    col = col.child(
                        div()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(note),
                    );
                }
                if let Some(image) = state.image.clone() {
                    let iw = state.image_width.max(1) as f32;
                    let ih = state.image_height.max(1) as f32;
                    let active = self.snippet_window;
                    let (bw, bh, dw, dh) = self.preview_image_geometry(iw, ih);
                    let pan = self.preview_pan;
                    let ox = (bw - dw) * 0.5 + f32::from(pan.x);
                    let oy = (bh - dh) * 0.5 + f32::from(pan.y);
                    // 视口 bounds 由 canvas prepaint 记录：滚轮缩放的锚点和
                    // 绝对定位的居中偏移都依赖上一帧真实尺寸。
                    let bounds_cell = self.preview_view_bounds.clone();
                    let zoom_owner = cx.entity();
                    let overlay = canvas(
                        |_, _, _| (),
                        move |bounds, _, window, cx| {
                            let old = bounds_cell.get();
                            let changed = old.origin != bounds.origin || old.size != bounds.size;
                            bounds_cell.set(bounds);
                            if changed {
                                let _ = zoom_owner.update(cx, |_, cx| cx.notify());
                            }
                            if rects.is_empty() {
                                return;
                            }
                            let bw = f32::from(bounds.size.width);
                            let bh = f32::from(bounds.size.height);
                            let dw = iw * (dw / iw.max(1.0));
                            let dh = ih * (dh / ih.max(1.0));
                            let ox = f32::from(bounds.origin.x) + (bw - dw) * 0.5 + f32::from(pan.x);
                            let oy = f32::from(bounds.origin.y) + (bh - dh) * 0.5 + f32::from(pan.y);
                            window.with_content_mask(
                                Some(ContentMask { bounds }),
                                |window| {
                                    for (i, r) in rects.iter().enumerate() {
                                        let w = (r[2] - r[0]) * dw;
                                        let h = (r[3] - r[1]) * dh;
                                        if w <= 0.5 || h <= 0.5 {
                                            continue;
                                        }
                                        let b = Bounds {
                                            origin: point(
                                                px(ox + r[0] * dw),
                                                px(oy + r[1] * dh),
                                            ),
                                            size: size(px(w), px(h)),
                                        };
                                        let (fill_c, border_c, lw) = if i == active {
                                            (rgba(0xffa00044), rgba(0xff7a00ff), 2.0)
                                        } else {
                                            (rgba(0x4a90e233), rgba(0x2f6fe0ff), 1.0)
                                        };
                                        window.paint_quad(quad(
                                            b,
                                            2.0,
                                            fill_c,
                                            lw,
                                            border_c,
                                            BorderStyle::Solid,
                                        ));
                                    }
                                },
                            );
                        },
                    )
                    .absolute()
                    .inset_0();
                    col = col.child(
                        div()
                            .relative()
                            .w_full()
                            .h_full()
                            .flex_1()
                            .min_h(px(80.))
                            .overflow_hidden()
                            .key_context("PreviewZoom")
                            .track_focus(&self.preview_zoom_focus)
                            .on_action(cx.listener(|this, _: &PreviewResetZoom, _, cx| {
                                this.preview_reset_zoom(cx);
                            }))
                            .on_scroll_wheel(cx.listener(
                                |this, event: &ScrollEvent, _, cx| {
                                    if event.modifiers.control {
                                        this.preview_zoom_wheel(event, cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                    this.preview_zoom_focus.focus(window, cx);
                                    if event.click_count >= 2 {
                                        this.preview_toggle_zoom(cx);
                                    } else {
                                        this.preview_drag =
                                            Some((event.position, this.preview_pan));
                                    }
                                    cx.stop_propagation();
                                }),
                            )
                            .on_mouse_move(cx.listener(
                                |this, event: &MouseMoveEvent, _, cx| {
                                    let Some((start, base)) = this.preview_drag else {
                                        return;
                                    };
                                    this.preview_pan = point(
                                        px(f32::from(base.x)
                                            + f32::from(event.position.x)
                                            - f32::from(start.x)),
                                        px(f32::from(base.y)
                                            + f32::from(event.position.y)
                                            - f32::from(start.y)),
                                    );
                                    cx.notify();
                                },
                            ))
                            .on_mouse_up(MouseButton::Left, cx.listener(
                                |this, _, _, cx| {
                                    if this.preview_drag.take().is_some() {
                                        cx.notify();
                                    }
                                },
                            ))
                            .on_mouse_up_out(MouseButton::Left, cx.listener(
                                |this, _, _, cx| {
                                    if this.preview_drag.take().is_some() {
                                        cx.notify();
                                    }
                                },
                            ))
                            .child(
                                // 居中放置，不用绝对定位：绝对定位依赖 canvas bounds，
                                // 一旦 bounds 是图片自身尺寸就会被裁成一条。
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size_full()
                                    .child(
                                        // 相对偏移只改绘制位置：平移量与命中框
                                        // 叠加坐标保持同一坐标系（1px 就是 1px）。
                                        div()
                                            .relative()
                                            .left(px(f32::from(pan.x)))
                                            .top(px(f32::from(pan.y)))
                                            .child(
                                                img(image)
                                                    .id("preview-image")
                                                    .w(px(dw))
                                                    .h(px(dh))
                                                    .object_fit(ObjectFit::Fill),
                                            ),
                                    ),
                            )
                            .child(overlay),
                    );
                }
                col.into_any_element()
            }
            PreviewKind::Text => {
                // 压缩包条目：内嵌文本卡（简单滚动框），与面板虚拟列表隔离。
                // 不用 overflow_y_scrollbar（Scrollable 会让内容按固有宽度撑开，
                // 短 txt / 长 URL 容易冒出假横条）；外层 clip，内层只竖滚并强制换行。
                if !docked {
                    let mut col = v_flex()
                        .w_full()
                        .h_full()
                        .min_h_0()
                        .min_w_0()
                        .px_3()
                        .py_2()
                        .gap_2();
                    if let Some(enc) = &state.text_encoding {
                        col = col.child(div().text_xs().text_color(tokens.text_tertiary).child(enc.clone()));
                    }
                    return col
                        .child(
                            div()
                                .id("archive-entry-text")
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .rounded_sm()
                                .border_1()
                                .border_color(tokens.border_soft)
                                .bg(tokens.surface)
                                .child(
                                    div()
                                        .id("archive-entry-text-body")
                                        .size_full()
                                        .min_w_0()
                                        .overflow_y_scroll()
                                        .overflow_x_hidden()
                                        .restrict_scroll_to_axis()
                                        .p_2()
                                        .text_xs()
                                        .whitespace_normal()
                                        .child(Self::soft_break_for_wrap(
                                            state.text.as_deref().unwrap_or(""),
                                        )),
                                ),
                        )
                        .into_any_element();
                }
                // 列表要占满剩余高度；变高虚拟列表只测量可见行，长行按宽度换行。
                let mut col = v_flex().w_full().h_full().min_h_0().px_3().py_2().gap_2();
                if let Some(enc) = &state.text_encoding {
                    let cap = if state.truncated {
                        format!("{enc}，仅显示开头部分")
                    } else {
                        enc.clone()
                    };
                    col = col.child(div().text_xs().text_color(tokens.text_tertiary).child(cap));
                }
                // 按行虚拟滚动：只渲染可见行，大文件不再整篇布局。
                // 每帧重建几万行会直接把滚动拖垮：按 (指针, 长度) 缓存，
                // 只有文本变了才重新切行。
                let src = state.text.as_deref().unwrap_or("");
                let key = (src.as_ptr() as usize, src.len());
                let lines: std::sync::Arc<Vec<SharedString>> =
                    match &self.preview_text_lines {
                        Some((p, n, cached)) if (*p, *n) == key => cached.clone(),
                        _ => {
                            let built = std::sync::Arc::new(
                                src.lines()
                                    .map(|l| SharedString::from(l.to_string()))
                                    .collect::<Vec<_>>(),
                            );
                            self.preview_text_lines = Some((key.0, key.1, built.clone()));
                            built
                        }
                    };
                let count = lines.len();
                // 变高列表：行宽/行高随换行变化，换文本时整体重置测量值。
                if self.preview_text_key != Some(key)
                    || self.preview_text_list.item_count() != count
                {
                    self.preview_text_key = Some(key);
                    self.preview_text_list
                        .reset_with_uniform_height(count, gpui::px(18.));
                }
                let text_tokens = tokens.clone();
                let list = gpui_kit::list(self.preview_text_list.clone(), move |ix, _w, _cx| {
                    let raw = lines.get(ix).map(|s| s.as_ref()).unwrap_or("");
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_sm()
                        .text_color(text_tokens.text_primary)
                        .child(Self::soft_break_for_wrap(raw))
                        .into_any_element()
                })
                .size_full()
                .min_h_0();
                let text_host = div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    // 右侧留出 12px 滚动条槽，文字不压在条下面。
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right(px(12.))
                            .bottom_0()
                            .child(list),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .right_0()
                            .bottom_0()
                            .w(px(12.))
                            // 实心底，别让正文从滚动条槽里透出来
                            .bg(tokens.surface)
                            .child(
                                Scrollbar::vertical(&self.preview_text_list)
                                    .viewport_from_layout()
                                    .mode(ScrollbarMode::Always)
                                    .styles(|styles| {
                                        styles
                                            .track(|style| style.bg(tokens.border_soft))
                                            .thumb(|style| style.bg(tokens.text_tertiary))
                                            .thumb_hover(|style| style.bg(tokens.text_secondary))
                                            .thumb_active(|style| style.bg(tokens.accent))
                                    }),
                            ),
                    );
                col.child(text_host).into_any_element()
            }
            PreviewKind::Archive => self.archive_view(state, tokens, cx),
            PreviewKind::Directory => {
                let parent = state.meta.as_ref().map(|m| m.path.clone());
                let mut col = v_flex().w_full().px_2().py_2().gap_1();
                let cap = if state.truncated {
                    format!(
                        "显示前 {} 项（共 {} 项）",
                        state.dir_entries.len(),
                        state.dir_total
                    )
                } else {
                    format!("{} 项", state.dir_total)
                };
                col = col.child(
                    div()
                        .px_1()
                        .text_xs()
                        .text_color(tokens.text_tertiary)
                        .child(cap),
                );
                for (i, entry) in state.dir_entries.iter().enumerate() {
                    let icon = if entry.is_dir {
                        IconName::Folder
                    } else {
                        IconName::File
                    };
                    let kind = if entry.is_dir { "文件夹" } else { "文件" };
                    let is_dir = entry.is_dir;
                    let name = entry.name.clone();
                    let parent = parent.clone();
                    let row_path = parent
                        .as_ref()
                        .map(|p| PathBuf::from(p).join(&entry.name));
                    let selected = row_path
                        .as_ref()
                        .zip(self.preview_dir_selected.as_ref())
                        .is_some_and(|(p, s)| p == PathBuf::from(s).as_path());
                    let mut row = h_flex()
                        .id(("preview-dir", i))
                        .w_full()
                        .h(px(24.))
                        .px_1()
                        .gap_2()
                        .items_center()
                        .rounded_md()
                        .cursor_pointer()
                        .occlude()
                        .when(selected, |row| row.bg(tokens.row_selected))
                        .when(!selected, |row| {
                            row.hover(|s| s.bg(tokens.row_selected.opacity(0.55)))
                        })
                        .child(
                            Icon::new(icon)
                                .w(px(13.))
                                .h(px(13.))
                                .text_color(tokens.text_secondary),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_sm()
                                .text_ellipsis()
                                .child(entry.name.clone()),
                        )
                        .child(div().text_xs().text_color(tokens.text_tertiary).child(kind));
                    if let Some(parent) = parent {
                        row = row.on_click(cx.listener(move |this, _, window, cx| {
                            let path = PathBuf::from(&parent).join(&name);
                            this.preview_dir_selected =
                                Some(path.to_string_lossy().into_owned());
                            if is_dir {
                                if this.quicklook {
                                    this.close_quicklook(cx);
                                }
                                this.workspace_navigate(path, ViewMode::Directory, None, true, cx);
                            } else {
                                this.open_quicklook_path(path, window, cx);
                            }
                        }));
                    }
                    col = col.child(row);
                }
                col.into_any_element()
            }
        }
    }

    /// 压缩包 Office 条目：复用面板的块模型（docx 块 / pptx 页 / xlsx 网格），
    /// 但使用条目自己的滚动句柄，不触碰右侧面板的文档/命中状态。
    fn render_archive_entry_layout(
        &mut self,
        layout: &crate::archive_entry::ArchiveEntryLayout,
        width: f32,
        tokens: FindxTokens,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::archive_entry::ArchiveEntryLayout as L;
        match layout {
            L::Markdown { doc, list } => {
                if list.item_count() != doc.blocks.len() {
                    list.reset_with_uniform_height(doc.blocks.len(), px(28.0));
                }
                let doc = doc.clone();
                let list_tokens = tokens.clone();
                let list_el = gpui_kit::list(list.clone(), move |ix, _w, _cx| {
                    div()
                        .w_full()
                        .min_w_0()
                        .child(crate::ui::rich_view::render_md_block(
                            doc.as_ref(),
                            ix,
                            &[],
                            &list_tokens,
                        ))
                        .into_any_element()
                })
                .size_full()
                .min_h_0();
                div()
                    .relative()
                    .size_full()
                    .min_h_0()
                    .min_w_0()
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .left(px(12.))
                            .bottom(px(0.))
                            .right(px(14.))
                            .child(list_el),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .right(px(0.))
                            .bottom(px(0.))
                            .w(px(12.))
                            .child(
                                Scrollbar::vertical(list)
                                    .viewport_from_layout()
                                    .mode(ScrollbarMode::Always)
                                    .styles(|styles| {
                                        styles
                                            .track(|style| style.bg(tokens.border_soft))
                                            .thumb(|style| style.bg(tokens.text_tertiary))
                                            .thumb_hover(|style| {
                                                style.bg(tokens.text_secondary)
                                            })
                                            .thumb_active(|style| style.bg(tokens.accent))
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            L::Docx { doc, list } => {
                if list.item_count() != doc.blocks.len() {
                    list.reset_with_uniform_height(
                        doc.blocks.len(),
                        px(doc.avg_block_height()),
                    );
                }
                let doc = doc.clone();
                let list_tokens = tokens.clone();
                let list_el = gpui_kit::list(list.clone(), move |ix, _w, _cx| {
                    div()
                        .w_full()
                        .min_w_0()
                        .child(crate::ui::rich_view::render_docx_block(
                            doc.as_ref(),
                            ix,
                            &[],
                            &list_tokens,
                        ))
                        .into_any_element()
                })
                .size_full()
                .min_h_0();
                div()
                    .relative()
                    .size_full()
                    .min_h_0()
                    .min_w_0()
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .left(px(12.))
                            .bottom(px(0.))
                            .right(px(14.))
                            .child(list_el),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .right(px(0.))
                            .bottom(px(0.))
                            .w(px(12.))
                            .child(
                                Scrollbar::vertical(list)
                                    .viewport_from_layout()
                                    .mode(ScrollbarMode::Always)
                                    .styles(|styles| {
                                        styles
                                            .track(|style| style.bg(tokens.border_soft))
                                            .thumb(|style| style.bg(tokens.text_tertiary))
                                            .thumb_hover(|style| {
                                                style.bg(tokens.text_secondary)
                                            })
                                            .thumb_active(|style| style.bg(tokens.accent))
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            L::Deck { deck, scroll } => {
                let visible = std::rc::Rc::new(crate::ui::pptx_layout::visible_slides(deck));
                let count = visible.len();
                if count == 0 {
                    return div()
                        .p_3()
                        .text_sm()
                        .text_color(tokens.text_tertiary)
                        .child("幻灯片为空")
                        .into_any_element();
                }
                let deck = deck.clone();
                let slide_tokens = tokens.clone();
                let slide_w = (width - 24.).max(120.);
                let list = gpui_kit::uniform_list(
                    "archive-entry-pptx-slides",
                    count,
                    move |range, _w, _cx| {
                        range
                            .map(|pos| {
                                let idx = visible.get(pos).copied().unwrap_or(0);
                                crate::ui::pptx_layout::render_slide(
                                    &deck,
                                    idx,
                                    &[],
                                    &slide_tokens,
                                    slide_w,
                                    crate::ui::pptx_layout::RenderQuality::Full,
                                )
                            })
                            .collect::<Vec<_>>()
                    },
                )
                .track_scroll(scroll)
                .size_full()
                .min_h_0();
                div()
                    .relative()
                    .size_full()
                    .min_h_0()
                    .min_w_0()
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .left(px(0.))
                            .bottom(px(0.))
                            .right(px(14.))
                            .child(list),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(0.))
                            .right(px(0.))
                            .bottom(px(0.))
                            .w(px(12.))
                            .child(
                                Scrollbar::vertical(scroll)
                                    .viewport_from_layout()
                                    .mode(ScrollbarMode::Always)
                                    .styles(|styles| {
                                        styles
                                            .track(|style| style.bg(tokens.border_soft))
                                            .thumb(|style| style.bg(tokens.text_tertiary))
                                            .thumb_hover(|style| {
                                                style.bg(tokens.text_secondary)
                                            })
                                            .thumb_active(|style| style.bg(tokens.accent))
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            L::Sheet {
                book,
                scroll,
                hscroll,
            } => {
                let Some(sheet) = book.sheets.get(book.focus_sheet) else {
                    return div()
                        .p_3()
                        .text_sm()
                        .text_color(tokens.text_tertiary)
                        .child("工作簿没有可显示的工作表")
                        .into_any_element();
                };
                let rows = sheet.rows.len();
                let mut note = if book.sheets.len() > 1 {
                    format!(
                        "工作表 {} / {}：{}",
                        book.focus_sheet + 1,
                        book.sheets.len(),
                        sheet.name
                    )
                } else {
                    format!("工作表：{}", sheet.name)
                };
                if rows < sheet.total_rows {
                    note.push_str(&format!(
                        " · 仅显示前 {rows} 行（共 {} 行）",
                        sheet.total_rows
                    ));
                }
                let grid = crate::ui::rich_view::render_sheet(
                    book,
                    &tokens,
                    None,
                    scroll,
                    hscroll,
                    &[],
                    None,
                    320.0,
                    None,
                );
                v_flex()
                    .w_full()
                    .h_full()
                    .min_h_0()
                    .gap_1()
                    .px_2()
                    .pt_1()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(tokens.text_tertiary)
                            .child(note),
                    )
                    .child(div().flex_1().min_h_0().w_full().child(grid))
                    .into_any_element()
            }
        }
    }

    fn render_single_preview(&mut self, overlay: bool, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        // Space 浮层里的压缩包条目：只画条目内容，不画压缩包列表。
        if self.quicklook && self.archive_entry.is_some() {
            let width = self.actual_preview_width;
            return self.render_archive_entry_overlay(width, tokens, cx);
        }
        let wrap = self.session.read(cx).settings.preview_wrap;
        let header = match &self.preview.meta {
            Some(meta) => {
                let can_system = crate::preview_panel::system_supported(&meta.path);
                let preview_tags = self.tag_ui.row_tags(&meta.path);
                let entity = cx.entity();
                let on = self.system_preview;
                h_flex()
                    .h(px(56.))
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(tokens.border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .id("preview-filename")
                                    .role(gpui_kit::accesskit::Role::Label)
                                    .aria_label(meta.name.clone())
                                    .w_full()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_sm()
                                    .aria_description(meta.path.clone())
                                    .child(meta.name.clone()),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_xs()
                                    .text_color(tokens.text_secondary)
                                    .child(preview::format_meta_line(meta)),
                            )
                            .when(!preview_tags.is_empty(), |v| {
                                v.child(
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .gap_2()
                                        .overflow_hidden()
                                        .children(preview_tags.iter().map(|tag| {
                                            h_flex()
                                                .gap_1()
                                                .flex_shrink_0()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .w(px(6.))
                                                        .h(px(6.))
                                                        .rounded_full()
                                                        .bg(rgba((tag.color.rgb() << 8) | 0xff)),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(tokens.text_tertiary)
                                                        .child(tag.name.clone()),
                                                )
                                        })),
                                )
                            }),
                    )
                    // 系统版式入口固定在文件头右侧（只有支持的格式才出现）。
                    .when(can_system, |h| {
                        h.child(
                            Button::new("preview-system-toggle")
                                .ghost()
                                .label(if on { "内容视图" } else { "系统版式" })
                                .selected(on)
                                .h(px(22.))
                                .px_2()
                                .tooltip("系统版式由系统预览处理器渲染；离开即销毁并恢复亚克力")
                                .on_click(move |_, _, cx| {
                                    entity.update(cx, |this, cx| {
                                        this.toggle_system_preview(cx);
                                    });
                                }),
                        )
                    })
                    .into_any_element()
            }
            None => div().h(px(56.)).flex_shrink_0().into_any_element(),
        };

        let body: AnyElement = {
            let width = self.actual_preview_width;
            let state = std::mem::replace(&mut self.preview, PreviewState::empty());
            let body = self.render_preview_content(&state, None, width, true, cx);
            self.preview = state;
            body
        };

        // 浮层只要内容，不要面板的绝对定位、边框和头部。
        // 文本/图片/PDF/表格自带滚动；外层再套 overflow_y_scrollbar（Scrollable）
        // 会凭空冒出横向条（短 txt / 长 URL 尤其明显）。
        if overlay {
            let needs_outer_scroll = matches!(
                self.preview.kind,
                PreviewKind::Directory
                    | PreviewKind::Unsupported
                    | PreviewKind::Error
                    | PreviewKind::Empty
                    | PreviewKind::Loading
                    | PreviewKind::Media
            );
            return v_flex()
                .size_full()
                .min_h_0()
                .min_w_0()
                .child(
                    if needs_outer_scroll {
                        div()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .overflow_y_scrollbar()
                            .child(body)
                            .into_any_element()
                    } else {
                        div()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .overflow_hidden()
                            .child(body)
                            .into_any_element()
                    },
                )
                .into_any_element();
        }

        let scrollable_body = matches!(
            self.preview.kind,
            PreviewKind::Directory
                | PreviewKind::Unsupported
                | PreviewKind::Error
                | PreviewKind::Media
        ) && !self
            .preview
            .media
            .as_ref()
            .is_some_and(|info| info.video);

        // xlsx：命中上下文用专用表格布局（固定页签 + 自绘网格 + 双滚动条）。
        // 不能塞进 docx/md 的文本滚动容器：那会把「页签 + h_full 表格 + padding」
        // 当成滚动内容，凭空多出一条滚整块的外层滚动条，反而淹没表格自己的条。
        let sheet_preview = self.preview.meta.as_ref().is_some_and(|m| {
            std::path::Path::new(&m.path)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| {
                    matches!(
                        e.to_ascii_lowercase().as_str(),
                        "xlsx" | "xlsm" | "xls" | "csv" | "tsv"
                    )
                })
        });

        v_flex()
            .w(px(self.actual_preview_width))
            .h_full()
            .min_h_0()
            .flex_shrink_0()
            .overflow_hidden()
            // 浮层跟随设置里的窗口材质：纯色=实心，其余按“背景不透明度”透出。
            .bg(if self.quicklook {
                // 浮层自己铺材质色，面板本体透明，避免两层不透明面叠在一起。
                tokens.surface.opacity(0.0)
            } else {
                tokens.surface
            })
            .child(header)
            // 视图条：PDF 页码/缩放 放左边，「系统版式」开关固定右边。
            .when_some(self.render_view_bar(cx), |view, bar| view.child(bar))
            .child(if self.hit_text_active() {
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(
                        if self.content_loading
                            || (self.preview.pdf.is_none()
                                && matches!(self.preview.kind, PreviewKind::Loading)
                                && self.preview.meta.as_ref().is_some_and(|m| {
                                    m.path.to_ascii_lowercase().ends_with(".pdf")
                                }))
                        {
                            v_flex()
                                .size_full()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(tokens.text_tertiary)
                                        .child("正在加载预览…"),
                                )
                                .into_any_element()
                        } else if self.docx_doc.is_some() {
                            self.docx_list_view(tokens, cx)
                        } else if self.md_doc.is_some() {
                            self.md_list_view(tokens, cx)
                        } else if self.preview.pdf.is_some() {
                            // PDF：命中上下文里也显示真文档页面 + 命中黄框，
                            // 而不是退化成纯文本流。
                            let state =
                                std::mem::replace(&mut self.preview, PreviewState::empty());
                            let view = self.pdf_page_view(&state, true, tokens, cx);
                            self.preview = state;
                            div()
                                .flex_1()
                                .min_h_0()
                                .min_w_0()
                                .child(view)
                                .into_any_element()
                        } else if sheet_preview && self.sheet_book.is_some() {
                            // xlsx：专用表格布局。页签固定，网格自带横/纵滚动条，
                            // 不再经过 #hit-text-scroll（避免外层假滚动条）。
                            let words = self.hit_words(cx);
                            // 选中格浮层由 render_sheet 直接挂在行内（位置天然对齐），
                            // 这里只给关闭回调和可用高度。
                            let popup_close: Option<
                                std::rc::Rc<dyn Fn(&mut gpui_kit::App)>,
                            > = {
                                let entity = cx.entity();
                                Some(std::rc::Rc::new(move |cx: &mut gpui_kit::App| {
                                    entity.update(cx, |this, cx| {
                                        this.sheet_selected = None;
                                        cx.notify();
                                    });
                                }))
                            };
                            let popup_max_h = (self
                                .sheet_hscroll
                                .bounds()
                                .size
                                .height
                                .as_f32()
                                - 24.0
                                - 30.0)
                                .clamp(140.0, 520.0);
                            // 直接点单元格 → 选中该格（显示高亮 + 展开浮层）。
                            let on_select_cell: Option<
                                std::rc::Rc<
                                    dyn Fn(usize, usize, &mut gpui_kit::App),
                                >,
                            > = {
                                let entity = cx.entity();
                                Some(std::rc::Rc::new(move |r, c, cx| {
                                    entity.update(cx, |this, cx| {
                                        this.sheet_selected = Some((r, c));
                                        this.sheet_scroll_to = None;
                                        cx.notify();
                                    });
                                }))
                            };
                            let book = self.sheet_book.as_ref().expect("checked is_some");
                            v_flex()
                                .flex_1()
                                .min_h_0()
                                .min_w_0()
                                .child(
                                    div()
                                        .w_full()
                                        .flex_shrink_0()
                                        .px_2()
                                        .pt_2()
                                        .child(self.sheet_tabs_bar(cx)),
                                )
                                .child(
                                    v_flex()
                                        .id("xlsx-grid-host")
                                        .relative()
                                        .w_full()
                                        .flex_1()
                                        .min_h_0()
                                        .min_w_0()
                                        // 行号列的固定是「渲染时按 -hx 补偿」实现的：
                                        // 拖横向滚动条时 GPUI 不会重跑 render，这里在
                                        // 鼠标移动/滚轮时检测偏移变化并主动重绘。
                                        .on_mouse_move(cx.listener(|this, _, _, cx| {
                                            let max = this
                                                .sheet_hscroll
                                                .max_offset()
                                                .x
                                                .as_f32()
                                                .max(0.0);
                                            let hx = this
                                                .sheet_hscroll
                                                .offset()
                                                .x
                                                .as_f32()
                                                .clamp(-max, 0.0);
                                            if (hx - this.sheet_hx_seen).abs() > 0.5 {
                                                this.sheet_hx_seen = hx;
                                                cx.notify();
                                            }
                                        }))
                                        .on_scroll_wheel(cx.listener(|this, _, _, cx| {
                                            let max = this
                                                .sheet_hscroll
                                                .max_offset()
                                                .x
                                                .as_f32()
                                                .max(0.0);
                                            let hx = this
                                                .sheet_hscroll
                                                .offset()
                                                .x
                                                .as_f32()
                                                .clamp(-max, 0.0);
                                            if (hx - this.sheet_hx_seen).abs() > 0.5 {
                                                this.sheet_hx_seen = hx;
                                                cx.notify();
                                            }
                                        }))
                                        .child(crate::ui::rich_view::render_sheet(
                                            book,
                                            &tokens,
                                            self.sheet_selected,
                                            &self.sheet_scroll,
                                            &self.sheet_hscroll,
                                            &words,
                                            popup_close,
                                            popup_max_h,
                                            on_select_cell,
                                        )),
                                )
                                .into_any_element()
                        } else if self.deck.is_some() {
                            self.deck_list_view(tokens.clone(), cx)
                        } else if self.full_text.len() > 256 * 1024
                            && self.text_lines.len() > 1
                        {
                            // 大文本：虚拟滚动，只渲染可见行。
                            self.virtual_text_view(tokens)
                        } else {
                        div()
                            .relative()
                            .flex_1()
                            .w_full()
                            .min_h_0()
                            .min_w_0()
                            .child(
                                div()
                            .id("hit-text-scroll")
                            .w_full()
                            .h_full()
                            .min_w_0()
                            .track_scroll(&self.hit_scroll)
                            // 必须用原生 overflow_y_scroll：gpui-component 的
                            // overflow_y_scrollbar() 返回 Scrollable，它在 render 里
                            // 自建 scroll_handle，会完全忽略 track_scroll 的句柄
                            // （这是此前 set_offset/scroll_to_item 全部无效的根因）。
                            .overflow_y_scroll()
                            // 换行开：禁横滚，避免短 txt / 长 URL 假横条；
                            // 换行关：才允许长代码行横向滚动。
                            .when(wrap, |d| d.overflow_x_hidden().restrict_scroll_to_axis())
                            .when(!wrap, |d| d.overflow_x_scroll())
                            .px_3()
                            .py_2()
                            .text_sm()
                            // 每个块一个子元素：ScrollHandle::scroll_to_item(块号) 才能定位。
                            .children(if let Some(doc) = self.docx_doc.as_ref() {
                                // docx：纯 Rust 自绘真版式（标题/段落/粗体/表格/命中高亮）。
                                crate::ui::rich_view::render_docx(
                                    doc,
                                    &self.docx_hits,
                                    self.docx_focus,
                                    &tokens,
                                )
                            } else if let Some(doc) = self.md_doc.as_ref() {
                                // md：pulldown-cmark 块模型自绘（标题/段落/列表/表格/代码）。
                                crate::ui::rich_view::render_md(doc, &self.md_hits, &tokens)
                            } else if let Some(deck) = self.deck.as_ref() {
                                // pptx：按页分组 + 段落 + 命中高亮。
                                crate::ui::pptx_layout::render_deck(
                                    deck,
                                    &self.deck_hits,
                                    &tokens,
                                    (self.actual_preview_width - 24.).max(120.),
                                )
                            } else {
                                // 未解析完成或解析失败：回退纯文本列（渐进态）。
                                let (plain, ranges) = self.hit_text_and_ranges();
                                if plain.trim().is_empty() {
                                    vec![div()
                                        .text_sm()
                                        .text_color(tokens.text_tertiary)
                                        .child("正在加载命中上下文…")
                                        .into_any_element()]
                                } else {
                                    // 按行切块渲染：ScrollHandle::scroll_to_top_of_item(块号)
                                    // 才能跳转（整段 StyledText 只有一个子元素，点了没反应）。
                                    let blocks = Self::text_blocks(&plain);
                                    // 不换行：按最长行估算内容宽度，横向滚动才有 range。
                                    let content_w = if wrap {
                                        0.0
                                    } else {
                                        plain
                                            .lines()
                                            .map(|l| {
                                                let units: usize = l
                                                    .chars()
                                                    .map(|c| if c.is_ascii() { 1 } else { 2 })
                                                    .sum();
                                                units as f32 * 7.6 + 16.0
                                            })
                                            .fold(self.actual_preview_width, f32::max)
                                    };
                                    let mut els: Vec<AnyElement> =
                                        Vec::with_capacity(blocks.len());
                                    for (a, b) in blocks {
                                        let seg = &plain[a..b];
                                        let rel: Vec<std::ops::Range<usize>> = ranges
                                            .iter()
                                            .filter_map(|r| {
                                                let s = r.start.max(a).checked_sub(a)?;
                                                let e = r.end.min(b).checked_sub(a)?;
                                                (s < e).then_some(s..e)
                                            })
                                            .collect();
                                        if seg.trim().is_empty() {
                                            els.push(div().h(px(6.)).into_any_element());
                                        } else if wrap {
                                            // 换行：长 URL 插入零宽断点；有高亮时不插断点以免区间错位。
                                            let display = if rel.is_empty() {
                                                Self::soft_break_for_wrap(seg)
                                            } else {
                                                seg.to_string()
                                            };
                                            els.push(
                                                div()
                                                    .w_full()
                                                    .min_w_0()
                                                    .whitespace_normal()
                                                    .child(
                                                        StyledText::new(display).with_highlights(
                                                            rel.into_iter().map(|range| {
                                                                (
                                                                    range,
                                                                    HighlightStyle {
                                                                        color: Some(tokens.hit_fg),
                                                                        background_color: Some(
                                                                            tokens.hit_bg,
                                                                        ),
                                                                        ..Default::default()
                                                                    },
                                                                )
                                                            }),
                                                        ),
                                                    )
                                                    .into_any_element(),
                                            );
                                        } else {
                                            els.push(
                                                div()
                                                    .w(px(content_w))
                                                    .whitespace_nowrap()
                                                    .child(
                                                        StyledText::new(seg.to_string())
                                                            .with_highlights(rel.into_iter().map(
                                                                |range| {
                                                                    (
                                                                        range,
                                                                        HighlightStyle {
                                                                            color: Some(
                                                                                tokens.hit_fg,
                                                                            ),
                                                                            background_color:
                                                                                Some(tokens.hit_bg),
                                                                            ..Default::default()
                                                                        },
                                                                    )
                                                                },
                                                            )),
                                                    )
                                                    .into_any_element(),
                                            );
                                        }
                                    }
                                    els
                                }
                            })
                            )
                            // 滚动条放在滚动容器的**兄弟**层：绝对定位覆盖在视口上，
                            // 不会随内容滚走，也不会被 overflow 裁剪。
                            .child(
                                div().absolute().inset_0().child(
                                    Scrollbar::vertical(&self.hit_scroll)
                                        .viewport_from_layout()
                                        .mode(ScrollbarMode::Always)
                                        .styles(|styles| {
                                            styles
                                                .track(|style| style.bg(tokens.border_soft))
                                                .thumb(|style| style.bg(tokens.text_tertiary))
                                                .thumb_hover(|style| style.bg(tokens.text_secondary))
                                                .thumb_active(|style| style.bg(tokens.accent))
                                        }),
                                ),
                            )
                            .when(!wrap, |d| {
                                d.child(
                                    div().absolute().inset_0().child(
                                        Scrollbar::horizontal(&self.hit_scroll)
                                            .viewport_from_layout()
                                            // 短文本不常驻横条；真有溢出才出现。
                                            .mode(ScrollbarMode::Scrolling)
                                            .styles(|styles| {
                                                styles
                                                    .track(|style| style.bg(tokens.border_soft))
                                                    .thumb(|style| {
                                                        style.bg(tokens.text_tertiary)
                                                    })
                                                    .thumb_hover(|style| {
                                                        style.bg(tokens.text_secondary)
                                                    })
                                                    .thumb_active(|style| {
                                                        style.bg(tokens.accent)
                                                    })
                                            }),
                                    ),
                                )
                            })
                            .into_any_element()
                        },
                    )
                    .when(self.hit_ctx_available(cx), |v| v.child(
                        div()
                            .id("hit-split-divider")
                            .w_full()
                            .h(px(6.))
                            .flex_shrink_0()
                            .bg(tokens.border)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                    this.split_drag = Some((
                                        event.position.y.as_f32(),
                                        this.match_list_h,
                                    ));
                                    cx.notify();
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.split_drag = None;
                                    cx.notify();
                                }),
                            ),
                    )
.child(
                        v_flex()
                            .w_full()
                            .flex_shrink_0()
                            .h(px(self.match_list_h))
                            .overflow_hidden()
                            .border_t_1()
                            .border_color(tokens.border_soft)
                            .child(self.snippet_pager(cx))
                            .child(if self.snippet_list_open {
                                // 虚拟列表自带上/下与横向常显滚动条，这里只给高度。
                                div()
                                    .w_full()
                                    .flex_1()
                                    .min_h_0()
                                    .min_w_0()
                                    .child(self.snippet_list_view(cx))
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }),
                    ))

                    .on_mouse_move(cx.listener(
                        |this, event: &MouseMoveEvent, _, cx| {
                            if let Some((start_y, start_h)) = this.split_drag {
                                let h = (start_h + (event.position.y.as_f32() - start_y))
                                    .clamp(80.0, 600.0);
                                if (h - this.match_list_h).abs() > 0.5 {
                                    this.match_list_h = h;
                                    cx.notify();
                                }
                            }
                        },
                    ))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            if this.split_drag.take().is_some() {
                                cx.notify();
                            }
                        }),
                    )
                    .into_any_element()
            } else if self.preview.pdf.is_some() {
                div()
                    .id("pdf-page-scroll")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_scrollbar()
                    .child(body)
                    .into_any_element()
            } else if scrollable_body {
                div()
                    .id("preview-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(body)
                    .into_any_element()
            } else {
                div()
                    .id("preview-body")
                    .flex_1()
                    .min_h_0()
                    .child(body)
                    .into_any_element()
            })
            .into_any_element()
    }

    fn render_diag(
        &self,
        content_width: f32,
        sidebar: bool,
        preview: bool,
        sidebar_reason: &str,
        preview_reason: &str,
        cx: &App,
    ) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        let session = self.session.read(cx);
        let text = format!(
            "这段文字只报告测量，不改变折叠。原生窗口用逻辑像素，不是 CSS。\n\
决策宽度 contentWidth={content_width}\n\
viewport 见窗口当前尺寸，devicePixelRatio 由系统缩放决定\n\
{preview_reason}\n\
{sidebar_reason}\n\
手动 force preview={:?} sidebar={:?}  保存 preview={} sidebar={}\n\
selectedIndex={}  results={}\n\
{}\n最近按键：\n{}",
            self.preview_force,
            self.sidebar_force,
            if session.prefs.preview_open {
                "开"
            } else {
                "关"
            },
            if session.prefs.sidebar_open {
                "开"
            } else {
                "关"
            },
            self.selected
                .map(|i| i.to_string())
                .unwrap_or_else(|| "null".into()),
            self.hits.len(),
            if self.selection_resets.is_empty() {
                "选中未被查询清掉".into()
            } else {
                format!("选中被清掉: {}", self.selection_resets.join(" | "))
            },
            if self.key_traces.is_empty() {
                "（空则说明方向键还没进视图）".into()
            } else {
                self.key_traces.join("\n")
            },
        );
        let _ = (sidebar, preview);
        div()
            .absolute()
            .top_8()
            .right_4()
            .w(px(420.))
            .max_h(px(360.))
            .p_3()
            .rounded_md()
            .bg(tokens.surface_raised)
            .border_1()
            .border_color(tokens.border)
            .text_color(tokens.text_secondary)
            .text_sm()
            .overflow_hidden()
            .child(text)
    }
}

impl Render for MainWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 全文索引缺失/构建中/过期时，模式实际退回标题；占位符跟随实际模式。
        let effective_mode = self.effective_content_mode(cx);
        if effective_mode != self.shown_placeholder_mode {
            self.shown_placeholder_mode = effective_mode;
            let hint: SharedString = effective_mode.hint().into();
            self.search.update(cx, |input, cx| {
                input.set_placeholder(hint, window, cx);
            });
        }
        // xlsx 命中定位的横向偏移必须在 render 里应用（此时拿到的是上一帧
        // 真实视口宽）；放在创建表格之前，本帧布局即按新偏移绘制。
        // Space 浮层（Quick Look）：920x640 居中卡片，内容只取预览 body。
        // 独立浮层窗口打开时不重复绘制窗口内浮层（只有开窗失败才回退）。
        let quicklook_layer: Option<AnyElement> = if self.quicklook && !self.quicklook_window {
            let tokens = Self::tokens(cx);
            let viewport = window.viewport_size();
            self.quicklook_view = if self.quicklook_fullscreen {
                (viewport.width.as_f32(), viewport.height.as_f32())
            } else {
                (920.0_f32.min(viewport.width.as_f32()), 640.0_f32.min(viewport.height.as_f32()))
            };
            Some(
                deferred(
                div()
                    .id("quicklook-overlay")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(gpui_kit::black().opacity(0.45))
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                        this.close_quicklook(cx);
                    }))
                    .child(
                        div()
                            .relative()
                            // 内容区点击不再冒泡到背板：只有点卡片外面才关闭。
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .when(self.quicklook_fullscreen, |v| v.size_full())
                            .when(!self.quicklook_fullscreen, |v| {
                                v.w(px(920.)).h(px(640.)).max_w_full().max_h_full()
                            })
                            .overflow_hidden()
                            .when(!self.quicklook_fullscreen, |v| v.rounded_lg())
                            .border_1()
                            .border_color(tokens.border)
                            // 关掉透明：主题 surface 自带 glass alpha，必须合成到
                            // 不透明背景上，否则会透出下面的文件列表。
                            .bg(solid_over(tokens.surface, tokens.bg))
                            // 直接复用面板的完整内容链（docx/pdf/表格/版式都在这条链里），
                            // 只把宽度临时改成浮层宽度；body 只是 Text 分支的兜底。
                            .child({
                                let old = self.actual_preview_width;
                                self.actual_preview_width = self.quicklook_view.0;
                                let element = self.render_single_preview(false, cx);
                                self.actual_preview_width = old;
                                element
                            })

                    )
                )
                .with_priority(gpui_kit::base::POPUP_PRIORITY)
                .into_any_element(),
            )
        } else {
            None
        };
        // 独立浮层窗口：内容由这里构建并放进共享格；窗口绘制时只取走元素，
        // 绝不跨实体借阅（窗口创建/绘制可以发生在本窗口的 update 内）。
        if self.quicklook && self.quicklook_window {
            let viewport = window.viewport_size();
            self.quicklook_view = if self.quicklook_fullscreen {
                (viewport.width.as_f32(), viewport.height.as_f32())
            } else {
                (
                    920.0_f32.min(viewport.width.as_f32()),
                    640.0_f32.min(viewport.height.as_f32()),
                )
            };
            let body = self.render_quicklook_body(self.quicklook_view.0, cx);
            let shared = self.quicklook_shared.clone();
            shared.body.replace(Some(body));
            shared.title.replace(self.quicklook_title().unwrap_or_default());
            shared.open.set(true);
            shared.fullscreen.set(self.quicklook_fullscreen);
            let (material, dark) = self.session.read_with(cx, |s, _| {
                (s.prefs.window_material, s.effective_theme().is_dark())
            });
            shared.material.set(material);
            shared.dark.set(dark);
            if let Some(popup) = self.quicklook_popup.clone() {
                popup.update(cx, |_, cx| cx.notify());
            }
        } else if !self.quicklook {
            self.quicklook_shared.open.set(false);
        }
        // 跨目录暂存架：目录页底部浮出，不改变表格布局。
        let shelf_layer: Option<AnyElement> = if self.shelf_open
            && self.settings_page.is_none()
            && self.workspace.mode == ViewMode::Directory
        {
            Some(
                deferred(
                    div()
                        .id("shelf-overlay")
                        .absolute()
                        .left(px(220.))
                        .right(px(24.))
                        .bottom(px(36.))
                        .h(px(220.))
                        .child(self.render_shelf(cx)),
                )
                .with_priority(gpui_kit::base::POPUP_PRIORITY)
                .into_any_element(),
            )
        } else {
            None
        };
        let video_fullscreen_layer = self.render_video_fullscreen(cx);
        self.sync_video_screen(window);
        self.apply_sheet_scroll_to();
        self.apply_pdf_scroll();
        // Each window converges its own backdrop: a cross-window update
        // cannot touch a window mid-dispatch (its state is taken out of the
        // map), but render always runs inside its own window. DWM is only
        // touched when prefs actually changed.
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
        if crate::installer_health::active() {
            let session=self.session.read(cx);
            crate::installer_health::rendered(window,session.prefs.clone(),session.settings.clone());
        }
        let tokens = Self::tokens(cx);
        let viewport = window.viewport_size();
        let content_width = viewport.width.as_f32();
        self.last_content_width = content_width;
        self.ensure_usage_scene(window, cx);
        let wanted_sidebar = self
            .session
            .read(cx)
            .prefs
            .sidebar_width
            .unwrap_or(if self.workspace.mode == ViewMode::Directory {
                workspace::DIRECTORY_SIDEBAR_WIDTH
            } else {
                SIDEBAR_WIDTH_PX
            })
            .clamp(120., 320.);
        let rail_width = wanted_sidebar;
        // Viewport can report the outer frame; leave slack for title bar + borders
        // so the pinned status bar is never pushed off-screen.
        let (saved_sidebar, saved_preview, diag_on, index_view) =
            self.session.read_with(cx, |s, _| {
                (
                    s.prefs.sidebar_open,
                    s.prefs.preview_open,
                    s.prefs.diag_enabled,
                    s.index_status.clone(),
                )
            });
        let (mut sidebar, mut preview, sidebar_reason, preview_reason) = explain_panels(
            content_width,
            PREVIEW_DEFAULT_WIDTH_PX,
            wanted_sidebar,
            saved_sidebar,
            saved_preview,
            self.sidebar_force,
            self.preview_force,
        );
        let wanted = self
            .session
            .read(cx)
            .prefs
            .preview_width
            .unwrap_or(PREVIEW_DEFAULT_WIDTH_PX)
            .clamp(240., 600.);
        let list_min = if self.workspace.mode == ViewMode::Directory {
            super::browser_table::MIN_WIDTHS.iter().sum()
        } else {
            super::result_table::MIN_WIDTHS.iter().sum()
        };
        (sidebar, preview, self.actual_preview_width) = workspace::panel_budget(
            content_width,
            rail_width,
            list_min,
            sidebar,
            preview,
            wanted,
        );
        self.actual_sidebar_width = wanted_sidebar;
        self.table_viewport_width = content_width
            - if sidebar { rail_width } else { 0. }
            - if preview {
                self.actual_preview_width
            } else {
                0.
            };
        self.fit_active_columns(self.table_viewport_width, cx);
        self.last_diag = format!("{sidebar_reason}\n{preview_reason}");
        if self.workspace.mode == ViewMode::Usage {
            sidebar = false;
            preview = false;
        }
        if self.settings_page.is_some() {
            preview = false;
            sidebar = false;
        }
        #[cfg(windows)]
        if let Some(client) = &self.preview.native {
            // 摘要 tab 激活时原生覆盖层必须让位：否则它盖住摘要正文还抢焦点
            //（这正是“切回命中上下文没反应”的根因：kind 没变，mounted 照旧）。
            let snippet_active =
                self.preview_snippet_view && !self.preview_snippet.is_empty();
            client
                .surface
                .set_interactive(self.preview_is_current() && !snippet_active);
            let mounted = preview
                && matches!(self.preview.kind, PreviewKind::NativeOffice)
                && !snippet_active;
            let allowed = crate::preview_visibility::surface_allowed(
                mounted,
                self.workspace.show_actions || self.file_actions.native_menu.is_open(),
                self.workspace.address_menu.is_some() || self.workspace.recent_menu.is_some(),
                self.file_actions.keyboard_menu.is_some(),
            );
            client.surface.set_suppressed(!allowed);
        }

        // A backdrop material needs the final pixel to stay translucent: the
        // full-window root background is only painted for the solid material.
        // Inner panes keep their own backgrounds (opaque content, dimmed
        // chrome), so only the frame shows the backdrop through.
        let solid_root = self.session.read(cx).prefs.window_material
            == crate::window_material::WindowMaterial::Solid;
        v_flex()
            .id("findx-main")
            .relative()
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                // GPUI marks any element under a MouseDown as "active" in the
                // bubble phase, including right-clicks. That leaves a stale
                // pressed/hover highlight on rows and buttons after a context
                // menu closes. Right-click never needs that pressed state, and
                // gpui-component's context menu does not check default_prevented.
                if event.button == MouseButton::Right {
                    window.prevent_default();
                }
                if this.table_navigation_focus.pointer() {
                    cx.notify();
                }
            }))
            // No bare Space/Enter keymap actions: keymap actions run before raw
            // handlers and discard is_held. Scoped NoAction also bypasses the
            // SDK table Escape Cancel; native controls/inputs still win.
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.tag_editor.is_some() {
                    if event.keystroke.key == "escape" {
                        this.close_tag_editor(cx);
                        cx.stop_propagation();
                        return;
                    }
                    // 字母/编辑键交给 Input；勿被 type-ahead / 文件快捷键截走。
                    if this.text_edit_active(window, cx) {
                        return;
                    }
                }
                if this.organizer.is_some() {
                    if event.keystroke.key == "escape" {
                        this.organizer = None;
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                if let Some(test) = this.speed_test.as_mut() {
                    if event.keystroke.key == "escape" {
                        test.cancel
                            .store(true, std::sync::atomic::Ordering::Release);
                        this.speed_test = None;
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                if this.bulk_rename.is_some() {
                    if event.keystroke.key == "escape" {
                        this.bulk_rename = None;
                        cx.notify();
                        cx.stop_propagation();
                        return;
                    }
                    if this.text_edit_active(window, cx) {
                        return;
                    }
                    cx.stop_propagation();
                    return;
                }
                if this.video_fullscreen && event.keystroke.key == "escape" {
                    this.set_video_fullscreen(false, cx);
                    cx.stop_propagation();
                    return;
                }
                // 浮层/图片预览的专用快捷键优先于文件列表键位。
                if (this.quicklook || this.preview_shortcut_active(window))
                    && this.preview_shortcut_key(event, window, cx)
                {
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.key=="escape" && !this.text_edit_active(window,cx) && this.dismiss_usage_facts(){cx.notify();cx.stop_propagation();return;}
                // type-ahead 优先于文件快捷键：字母/Backspace/Esc 只在列表有匹配时消费。
                if this.workspace.mode != ViewMode::Usage && this.typeahead_key(event, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                use crate::ui::native_focus::{FileKey, FileKeyRoute, route_file_key};
                if FileKey::parse(&event.keystroke).is_none() {
                    return;
                }
                let allowed = file_shortcuts_allowed(&window.context_stack());
                let editing = !allowed || this.text_edit_active(window, cx);
                let file_target = this.file_navigation_focused(window, cx);
                if crate::isolation::development_var_os("FINDX_NATIVE_KEY_DIAGNOSTICS").is_some() {
                    eprintln!("[native-key] key={} held={} editing={} file_focus={} selected={:?} context={:?}",event.keystroke.key,event.is_held,editing,file_target,this.selected,window.context_stack());
                }
                match route_file_key(event, editing, file_target) {
                    FileKeyRoute::Pass => return,
                    FileKeyRoute::ConsumeRepeat => {}
                    FileKeyRoute::Dispatch(key) => {
                        let action: Box<dyn Action> = match key {
                            FileKey::Preview => Box::new(PreviewSelected),
            FileKey::QuickLook => Box::new(ToggleQuickLook),
                            FileKey::Open => Box::new(OpenSelected),
                            FileKey::Dismiss => Box::new(DismissTransient),
                        };
                        window.dispatch_action(action, cx);
                    }
                }
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &gpui_kit::component::input::MoveDown, window, cx| {
                if this.query_key_allowed(window, cx) {
                    this.request_search_key(crate::interaction_logic::SearchKeyIntent::Next, window, cx);
                    cx.stop_propagation();
                } else { cx.propagate(); }
            }))
            .capture_action(cx.listener(|this, _: &gpui_kit::component::input::MoveUp, window, cx| {
                if this.query_key_allowed(window, cx) {
                    this.request_search_key(crate::interaction_logic::SearchKeyIntent::Previous, window, cx);
                    cx.stop_propagation();
                } else { cx.propagate(); }
            }))
            .capture_action(cx.listener(|this, _: &gpui_kit::component::input::Escape, window, cx| {
                if this.query_key_allowed(window, cx) { this.search_keyboard.cancel(); }
                // Directory filter: Esc hides the collapsed field only while
                // it is empty and focused. Text keeps it expanded.
                if this.workspace.mode == ViewMode::Directory
                    && this.workspace.filter_expanded
                    && this.workspace.filter_input.read(cx).focus_handle(cx).is_focused(window)
                {
                    let composing = this
                        .workspace
                        .filter_input
                        .update(cx, |i, cx| i.marked_text_range(window, cx).is_some());
                    if !composing
                        && this.workspace.filter_input.read(cx).value().is_empty()
                    {
                        this.collapse_directory_filter(cx);
                        this.focus.focus(window, cx);
                        cx.stop_propagation();
                        return;
                    }
                }
                cx.propagate();
            }))
            .capture_action(cx.listener(|this, action: &gpui_kit::component::input::Enter, window, cx| {
                if !action.shift && !action.secondary && this.query_key_allowed(window, cx) {
                    this.request_search_key(crate::interaction_logic::SearchKeyIntent::Open, window, cx);
                    cx.stop_propagation();
                } else { cx.propagate(); }
            }))
            .key_context("FindXMain")
            .on_drop::<workspace::TabDragPayload>(
                cx.listener(|this, payload: &workspace::TabDragPayload, _, cx| {
                    this.open_tab_in_new_window(payload.path.clone(), cx);
                }),
            )
            .track_focus(&self.focus)
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .relative()
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                this.resize_preview_move(event, cx);
                this.resize_sidebar_move(event, cx)
            }))
            .capture_any_mouse_down(cx.listener(|this,event:&MouseDownEvent,_,cx|{
                this.workspace_native_side(event.button,cx);
            }))
            .on_mouse_up(MouseButton::Navigate(NavigationDirection::Back),cx.listener(|this,_,_,_|this.release_side_button(false)))
            .on_mouse_up_out(MouseButton::Navigate(NavigationDirection::Back),cx.listener(|this,_,_,_|this.release_side_button(false)))
            .on_mouse_up(MouseButton::Navigate(NavigationDirection::Forward),cx.listener(|this,_,_,_|this.release_side_button(true)))
            .on_mouse_up_out(MouseButton::Navigate(NavigationDirection::Forward),cx.listener(|this,_,_,_|this.release_side_button(true)))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, window, cx| {
                    this.finish_preview_resize(window, cx);
                    this.finish_sidebar_resize(window, cx)
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    if event.button == MouseButton::Left {
                        this.finish_preview_resize(window, cx);
                        this.finish_sidebar_resize(window, cx);
                    }
                }),
            )
            .overflow_hidden()
            .when(solid_root, |v| v.bg(tokens.bg))
            .text_color(tokens.text_primary)
            .on_action(cx.listener(|this, _: &WorkspaceBack, window, cx| {
                if !this.text_edit_active(window, cx) {
                    this.workspace_history(false, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &WorkspaceForward, window, cx| {
                if !this.text_edit_active(window, cx) {
                    this.workspace_history(true, cx)
                }
            }))
            .on_action(
                cx.listener(|this, _: &ShowFileMenu, window, cx| this.show_file_menu(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ContextOpen, window, cx| this.context_action(0, window, cx)),
            )
            .on_action(cx.listener(|this, _: &ContextOpenWith, window, cx| {
                this.context_action(1, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ContextLocate, window, cx| {
                    this.context_action(2, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ContextOpenInNewTab, window, cx| {
                    this.context_action(11, window, cx)
                }),
            )
            .on_action(cx.listener(|this, action: &SidebarOpenNewTab, window, cx| {
                this.open_directory_in_new_tab(PathBuf::from(action.path.to_string()), window, cx);
            }))
            .on_action(cx.listener(|this, action: &SidebarToggleFavorite, _, cx| {
                this.toggle_favorite(PathBuf::from(action.path.to_string()), cx);
            }))
            .on_action(cx.listener(|this, action: &SidebarReveal, _, cx| {
                this.reveal_sidebar_path(&action.path, cx);
            }))
            .on_action(cx.listener(|this, action: &SidebarCopyPath, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(action.path.to_string()));
                this.workspace.status = "已复制路径".into();
                cx.notify();
            }))
            .on_action(cx.listener(|this, action: &SidebarToggleExpand, _, cx| {
                this.toggle_tree_node(PathBuf::from(action.path.to_string()), cx);
            }))
            .on_action(cx.listener(|this, action: &SidebarOpenTagTab, window, cx| {
                this.open_tag_flat_tab(action.tag_id.to_string(), window, cx);
            }))
            .on_action(cx.listener(|this, action: &SidebarRenameTag, window, cx| {
                let position = window.mouse_position();
                this.open_tag_editor(
                    Some(action.tag_id.to_string()),
                    Vec::new(),
                    position,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, action: &SidebarDeleteTag, _, cx| {
                this.delete_tag_from_manager(&action.tag_id, cx);
            }))
            .on_action(cx.listener(|this, _: &ContextToggleFavorite, window, cx| {
                this.context_action(13, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ContextCopyPath, window, cx| {
                this.context_action(3, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ContextCopy, window, cx| this.context_action(4, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ContextCut, window, cx| this.context_action(5, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ContextPaste, window, cx| {
                    this.context_action(6, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ContextRename, window, cx| {
                    this.context_action(7, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ContextDelete, window, cx| {
                    this.context_action(14, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ContextNewFolder, window, cx| {
                    this.context_action(15, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ContextShelfAdd, _, cx| {
                this.shelf_add_selected(cx);
            }))
            .on_action(cx.listener(|this, _: &OpenOrganizer, window, cx| {
                this.open_organizer(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSpeedTest, _, cx| {
                this.open_speed_test(cx);
            }))
            .on_action(cx.listener(|this, _: &UndoLast, window, cx| {
                if this.text_edit_active(window, cx) || this.file_actions.busy {
                    return;
                }
                this.undo_last(cx)
            }))
            .on_action(cx.listener(|this, _: &ContextProperties, window, cx| {
                this.context_action(8, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ContextAnalyze, window, cx| {
                this.context_action(9, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ContextScope, window, cx| {
                    this.context_action(10, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ContextSelectAll, window, cx| {
                this.context_action(11, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ContextAutoFit, window, cx| {
                this.context_action(12, window, cx)
            }))
            .on_action(cx.listener(|this, _: &WorkspaceUp, window, cx| {
                if !this.text_edit_active(window, cx) {
                    this.workspace_up(cx)
                }
            }))
            .on_action(cx.listener(|this, _: &ParentSelected, window, cx| {
                if !this.text_edit_active(window, cx) {
                    this.workspace_up(cx)
                }
            }))
            .on_action(cx.listener(|this, _: &PreviewSelected, window, cx| {
                if this.text_edit_active(window, cx)
                    || this.preview_resize.is_some()
                    || this.sidebar_resize.is_some()
                    || this.file_menu_is_open()
                    || this.run_pending.is_some()
                    || this.file_actions.confirm_target.is_some()
                {
                    return;
                }
                if this.active_workspace_hit().is_none() {
                    return;
                }
                this.preview_force = Some(crate::interaction_logic::toggle_preview_force(
                    this.preview_force,
                    this.session.read(cx).prefs.preview_open,
                ));
                this.preview_active_selection(cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &BulkRename, window, cx| {
                this.open_bulk_rename(window, cx);
            }))
            .on_action(cx.listener(|this, action: &TogglePropertyColumn, _, cx| {
                this.toggle_property_column(action.id.as_ref(), cx);
            }))
            .on_action(cx.listener(|this, _: &ClearPropertyColumns, _, cx| {
                this.set_property_columns(Vec::new(), cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleQuickLook, window, cx| {
                if this.text_edit_active(window, cx) {
                    return;
                }
                if this.active_workspace_hit().is_none() {
                    return;
                }
                if this.quicklook {
                    if this.quicklook_fullscreen {
                        this.quicklook_fullscreen = false;
                        cx.notify();
                        return;
                    }
                    this.close_quicklook(cx);
                    return;
                }
                this.quicklook_path = None;
                this.quicklook = true;
                this.quicklook_fullscreen = false;
                {
                    // 普通文件浮层：清掉上一次压缩包条目的内容与临时文件。
                    this.drop_archive_entry_preview();
                    // 浮层和面板一样要「内容视图」：否则 docx/xlsx/pptx 只会给文本摘录。
                    this.preview_snippet_view = true;
                    this.preview_active_selection(cx);
                    // 面板关着时上面的调用只做身份核对；这里显式加载。
                    this.request_preview(cx, true);
                    let hit = this
                        .selected_file_hits()
                        .into_iter()
                        .next()
                        .or_else(|| this.active_workspace_hit());
                    if let Some(hit) = hit {
                        let ext = std::path::Path::new(&hit.path)
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.to_ascii_lowercase())
                            .unwrap_or_default();
                        eprintln!("[ql] open hit={} ext={ext}", hit.path);
                    }
                    // 独立无边框浮层窗口：固定 920x640，亚克力跟随 prefs。
                    // 打开失败时回退到窗口内浮层（quicklook_window=false）。
                    // 先构建首帧内容：窗口创建时会同步绘制，绘制期间不能再
                    // 借 MainWindow（否则与外层 update 的租约冲突）。
                    let width = this.quicklook_view.0;
                    let body = this.render_quicklook_body(width, cx);
                    let shared = this.quicklook_shared.clone();
                    shared.body.replace(Some(body));
                    shared.title.replace(this.quicklook_title().unwrap_or_default());
                    shared.open.set(true);
                    shared.fullscreen.set(false);
                    let (material, dark) = this.session.read_with(cx, |s, _| {
                        (s.prefs.window_material, s.effective_theme().is_dark())
                    });
                    shared.material.set(material);
                    shared.dark.set(dark);
                    let main = cx.entity();
                    // 独立亚克力窗口在部分机器上会 fail-fast（ucrtbase 0xc0000409），
                    // 默认关闭，设置 FINDX_ACRYLIC_POPUP=1 才启用；否则走窗口内浮层。
                    if std::env::var_os("FINDX_ACRYLIC_POPUP").is_none() {
                        this.quicklook_window = false;
                    } else {
                        match super::quicklook_window::open(
                            main,
                            window.window_handle(),
                            shared,
                            cx,
                        ) {
                            Some((_, popup)) => {
                                this.quicklook_window = true;
                                this.quicklook_popup = Some(popup);
                            }
                            None => this.quicklook_window = false,
                        }
                    }
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &DismissTransient, window, cx| {
                if this.text_edit_active(window, cx) {
                    return;
                }
                // 先关最内层：压缩包条目预览 → 全屏 → 浮层。
                if this.quicklook || this.archive_entry.is_some() {
                    if this.quicklook_escape(cx) {
                        this.close_quicklook(cx);
                    }
                    return;
                }
                this.search_keyboard.cancel();
                crate::interaction_logic::cancel_deferred_file_intents(
                    &mut this.pending_open,
                    &mut this.file_actions.pending_shell,
                );
                if this.preview_resize.is_some() {
                    this.finish_preview_resize(window, cx);
                    return;
                }
                if this.sidebar_resize.is_some() {
                    this.finish_sidebar_resize(window, cx);
                    return;
                }
                if this.file_menu_is_open() {
                    this.dismiss_file_menu(cx);
                    return;
                }
                if this.run_pending.take().is_some()
                    || this.file_actions.confirm_target.take().is_some()
                {
                    cx.notify();
                    return;
                }
                this.dismiss_address_menu(cx);
                this.workspace.show_actions = false;
                this.preview_force = Some(ForceState::Hide);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &WorkspaceRefresh, _, cx| this.workspace_refresh(cx)))
            .on_action(cx.listener(|this, _: &DirectoryNewTab, window, cx| {
                this.directory_tab_shortcut(0, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryCloseTab, window, cx| {
                this.directory_tab_shortcut(1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryNextTab, window, cx| {
                this.directory_tab_shortcut(2, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryPreviousTab, window, cx| {
                this.directory_tab_shortcut(3, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryLastTab, _, cx| {
                this.select_directory_tab_number(0, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryTab1, _, cx| {
                this.select_directory_tab_number(1, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryTab2, _, cx| {
                this.select_directory_tab_number(2, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryTab3, _, cx| {
                this.select_directory_tab_number(3, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryTab4, _, cx| {
                this.select_directory_tab_number(4, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryTab5, _, cx| {
                this.select_directory_tab_number(5, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryTab6, _, cx| {
                this.select_directory_tab_number(6, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryTab7, _, cx| {
                this.select_directory_tab_number(7, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryTab8, _, cx| {
                this.select_directory_tab_number(8, cx)
            }))
            .on_action(cx.listener(|this, _: &DirectoryTab9, _, cx| {
                this.select_directory_tab_number(9, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                if this.settings_page.is_some() || this.workspace.mode == ViewMode::Search {
                    return;
                }
                let pref = this.session.read(cx).prefs.sidebar_open;
                let effective = match this.sidebar_force {
                    Some(ForceState::Show) => true,
                    Some(ForceState::Hide) => false,
                    None => pref,
                };
                this.toggle_panel(search_logic::PanelKind::Sidebar, effective, cx);
            }))
            .on_action(cx.listener(|this, _: &WorkspaceFocusPath, window, cx| {
                if this.settings_page.is_some() || this.workspace.mode == ViewMode::Search {
                    return;
                }
                this.begin_path_edit(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectNextResult, window, cx| {
                if this.text_edit_active(window, cx) {
                    return;
                }
                this.move_sel(ResultNavKey::ArrowDown, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectPrevResult, window, cx| {
                if this.text_edit_active(window, cx) {
                    return;
                }
                this.move_sel(ResultNavKey::ArrowUp, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectFirstResult, window, cx| {
                // Home/End in the search box should stay with the input.
                if this.text_edit_active(window, cx) {
                    return;
                }
                this.move_sel(ResultNavKey::Home, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectLastResult, window, cx| {
                if this.text_edit_active(window, cx) {
                    return;
                }
                this.move_sel(ResultNavKey::End, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenSelected, window, cx| {
                if this.text_edit_active(window, cx)
                    || this.preview_resize.is_some()
                    || this.sidebar_resize.is_some()
                    || this.file_menu_is_open()
                    || this.run_pending.is_some()
                    || this.file_actions.confirm_target.is_some()
                {
                    return;
                }
                this.open_selected(cx)
            }))
            .on_action(cx.listener(|this, _: &RevealSelected, _, cx| this.reveal_selected(cx)))
            .on_action(cx.listener(|this, _: &ToggleDiag, _, cx| this.toggle_diag(cx)))
            .on_action(cx.listener(|this, _: &ToggleCommandPalette, window, cx| {
                this.toggle_command_palette(window, cx)
            }))
            .on_action(cx.listener(|this, _: &DismissCommandPalette, _, cx| {
                if this.command_palette_open {
                    this.command_palette_open = false;
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                if this.settings_page.is_some() {
                    return;
                }
                if this.workspace.mode == ViewMode::Directory {
                    this.focus_directory_filter(window, cx);
                } else {
                    this.workspace_switch(ViewMode::Search, cx);
                    window.focus(&this.search.read(cx).focus_handle(cx), cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &OpenSettings, window, cx| {
                    this.open_settings_page(window, cx)
                }),
            )
            .child(self.render_workspace_title(window, cx))
            .when_some(self.settings_page.clone(), |view, page| {
                view.child(div().flex_1().min_h_0().child(page))
            })
            .when(self.settings_page.is_none(), |view| {
                view.child(
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .w_full()
                        .overflow_hidden()
                        .child(self.render_workspace_page(
                    sidebar,
                    // 浮层打开时隐藏右侧预览栏，避免两份同样的内容。
                    preview && !self.quicklook,
                    window,
                    cx,
                )),
                )
                .child(self.render_workspace_operation(cx))
                .when(self.has_file_activity(), |view| {
                    view.child(self.render_file_activity(cx))
                })
                .when(self.command_palette_open, |view| {
                view.child(self.render_command_palette(window, cx))
            })
            .child(self.render_status_bar(&index_view, cx))
                .when(self.workspace.show_actions, |view| {
                    view.child(self.render_workspace_actions(cx))
                })
            })
            .when_some(self.workspace.address_menu.clone(), |view, menu| {
                view.child(
                    deferred(
                        anchored()
                            .position(self.workspace.address_menu_position)
                            .snap_to_window_with_margin(px(8.))
                            .child(v_flex().when_some(self.workspace.address_menu_header.clone(),|container,header|container
                                .w(px(372.)).h(px(340.))
                                .child(div().h(px(28.)).flex_shrink_0().w_full().px_3().py_1().bg(Self::tokens(cx).surface).border_1().border_color(Self::tokens(cx).border).text_xs().overflow_hidden().whitespace_nowrap().child(header)))
                                .child(menu)),
                    )
                    .with_priority(gpui_kit::base::POPUP_PRIORITY),
                )
            })
            .when_some(self.workspace.recent_menu.clone(), |view, menu| {
                view.child(
                    deferred(
                        anchored()
                            .position(self.workspace.recent_menu_position)
                            .snap_to_window_with_margin(px(8.))
                            .child(menu),
                    )
                    .with_priority(gpui_kit::base::POPUP_PRIORITY),
                )
            })
            .when_some(self.file_actions.keyboard_menu.clone(), |view, menu| {
                view.child(
                    deferred(
                        anchored()
                            .position(self.file_actions.keyboard_menu_position)
                            .snap_to_window_with_margin(px(8.))
                            .child(menu),
                    )
                    .with_priority(gpui_kit::base::POPUP_PRIORITY),
                )
            })
            .when(self.tag_manager_open, |view| {
                view.child(self.render_tag_manager(cx))
            })
            .when(self.tag_editor.is_some(), |view| {
                view.child(self.render_tag_editor(cx))
            })
            .when(self.file_actions.confirm_target.is_some(), |view| {
                view.child(self.render_paste_confirmation(cx))
            })
            .when(self.run_pending.is_some(), |view| {
                view.child(self.render_run_confirmation(cx))
            })
            .when(diag_on, |this| {
                this.child(self.render_diag(
                    content_width,
                    sidebar,
                    preview,
                    &sidebar_reason,
                    &preview_reason,
                    cx,
                ))
            })
            .when_some(
                self.bulk_rename
                    .is_some()
                    .then(|| self.render_bulk_rename(cx)),
                |view, layer| view.child(layer),
            )
            .when_some(
                self.organizer
                    .is_some()
                    .then(|| self.render_organizer(cx)),
                |view, layer| view.child(layer),
            )
            .when_some(
                self.speed_test
                    .is_some()
                    .then(|| self.render_speed_test(cx)),
                |view, layer| view.child(layer),
            )
            .when_some(shelf_layer, |view, layer| view.child(layer))
            .when_some(quicklook_layer, |view, layer| view.child(layer))
            .when_some(video_fullscreen_layer, |view, layer| view.child(layer))
            .when_some(self.onboarding.clone(), |view, page| {
                view.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(Self::tokens(cx).text_primary.opacity(0.18))
                        .child(page),
                )
            })
    }
}

impl MainWindow {
    fn render_command_palette(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let query = self.command_palette_query.read(cx).value().to_string();
        let cmds = self.command_palette_commands();
        let matches = crate::command_palette::filter(&cmds, &query);
        let selected = self.command_palette_selected.min(matches.len().saturating_sub(1));
        let list: Vec<AnyElement> = matches
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let is_sel = i == selected;
                div()
                    .id(SharedString::from(format!("cp-{}", m.command.id)))
                    .w_full()
                    .h(px(32.))
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .when(is_sel, |d| d.bg(tokens.accent))
                    .child(div().text_xs().text_color(tokens.text_tertiary).child(m.command.group))
                    .child(div().text_sm().child(m.command.label))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.command_palette_selected = i;
                        this.run_command_palette_selected(window, cx);
                    }))
                    .into_any_element()
            })
            .collect();
        div()
            .absolute()
            .inset_0()
            .occlude()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "escape" => {
                        this.command_palette_open = false;
                        cx.stop_propagation();
                        cx.notify();
                    }
                    "up" => {
                        if this.command_palette_selected > 0 {
                            this.command_palette_selected -= 1;
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }
                    "down" => {
                        let q = this.command_palette_query.read(cx).value().to_string();
                        let cmds = this.command_palette_commands();
                        let n = crate::command_palette::filter(&cmds, &q).len();
                        if this.command_palette_selected + 1 < n {
                            this.command_palette_selected += 1;
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }
                    "enter" => {
                        this.run_command_palette_selected(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x00000066))
            .child(
                v_flex()
                    .w(px(420.))
                    .max_h(px(480.))
                    .bg(tokens.surface)
                    .border_1()
                    .border_color(tokens.border)
                    .rounded_lg()
                    .shadow_lg()
                    .p_3()
                    .gap_2()
                    .child(Input::new(&self.command_palette_query).w_full().h(px(34.)))
                    .child(
                        div()
                            .id("cp-list")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .children(if list.is_empty() {
                                vec![div().text_sm().text_color(tokens.text_tertiary).child("无匹配命令").into_any_element()]
                            } else {
                                list
                            }),
                    )
                    .child(div().text_xs().text_color(tokens.text_tertiary).child("↑↓ 选择 · Enter 执行 · Esc 关闭")),
            )
            .into_any_element()
    }

    /// 悬浮卡片共用小件：标题 / 键值行 / 正文行（深浅主题靠透明度区分，不写死颜色）。
    fn tip_title(text: &str) -> Div {
        div()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .child(text.to_string())
    }
    fn tip_kv(label: &str, value: String) -> Div {
        h_flex()
            .gap_2()
            .items_start()
            .child(
                div()
                    .w(px(52.))
                    .flex_shrink_0()
                    .text_xs()
                    .opacity(0.65)
                    .child(label.to_string()),
            )
            .child(div().flex_1().min_w_0().text_xs().child(value))
    }
    fn tip_note(text: String) -> Div {
        div().flex_1().min_w_0().text_xs().child(text)
    }
    /// “已索引 N 项”悬浮卡：标题 + 键值行 + 任务/告警/WAL 段（替代裸字符串拼接）。
    /// Tooltip 容器自带 popover 底/边框/阴影，这里只管内容排版；
    /// 颜色全部继承容器，层级靠字号/透明度区分，保证深浅主题都可用。
    /// `warn` 为告警标题色（调用方从主题取）。
    fn index_tooltip_card(tip: crate::footer_status::IndexTooltip, warn: Hsla) -> impl IntoElement {
        v_flex()
            .max_w(px(340.))
            .gap_1()
            .p_1()
            .child(Self::tip_title("索引统计"))
            .child(Self::tip_kv(
                "统计范围",
                "全部已索引位置，不代表已扫描所有磁盘".into(),
            ))
            .child(Self::tip_kv("更新频率", tip.freshness.clone()))
            .child(Self::tip_kv(
                "统计口径",
                "含文件和目录，已扣删除项；尚不能拆分文件数和目录数".into(),
            ))
            .when_some(tip.scan.clone(), |v, scan| {
                v.child(Self::tip_title("后台任务"))
                    .child(Self::tip_note(scan))
            })
            .when_some(tip.alert.clone(), |v, alert| {
                v.child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(warn)
                        .child("需要注意"),
                )
                .child(Self::tip_note(alert))
            })
            .when_some(tip.wal_state.clone(), |v, state| {
                v.child(Self::tip_title("后台写入（WAL）"))
                    .child(Self::tip_kv("当前状态", state))
                    .child(
                        div()
                            .text_xs()
                            .opacity(0.8)
                            .child("心跳 5 秒 fsync（KB 级）；256MB / 2 小时 / 100 万条做一次 fold；常态写入应接近 0"),
                    )
            })
    }

    /// 占用页悬浮卡：扫描管线的多行诊断串按已知行式分类展示。
    /// 生产方字符串保持原样（测试与日志不受影响），未知行按正文直排。
    fn usage_tooltip_card(scan: String, warn: Hsla) -> impl IntoElement {
        let mut title = "占用详情".to_string();
        let mut scope: Vec<String> = Vec::new();
        let mut quality: Vec<String> = Vec::new();
        let mut monitor: Vec<String> = Vec::new();
        let mut generation: Option<String> = None;
        let mut probe: Vec<String> = Vec::new();
        let mut incomplete = false;
        let mut english: Vec<String> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        for (i, raw) in scan.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if i == 0
                && (line == "索引逻辑"
                    || line == "索引可能滞后"
                    || line == "缓存可能过期"
                    || line.starts_with("正在")
                    || line.starts_with("目录读取失败"))
            {
                title = line.to_string();
                continue;
            }
            if line.starts_with("当前分页") || line.starts_with("当前层完整") {
                scope.push(line.to_string());
            } else if line.starts_with("元数据待验") {
                quality.push(line.to_string());
            } else if line.starts_with("监控") {
                monitor.push(line.to_string());
            } else if line.len() < 20
                && line.starts_with('g')
                && line[1..].chars().all(|c| c.is_ascii_digit())
            {
                generation = Some(line.to_string());
            } else if line.contains("显示") && line.contains("请求") {
                probe.push(line.to_string());
            } else if line.ends_with("节点") {
                probe.push(line.to_string());
            } else if line.contains("次读取") {
                probe.push(line.to_string());
            } else if line.starts_with("后代数据未完整") {
                incomplete = true;
            } else if line.is_ascii() {
                english.push(line.to_string());
            } else {
                notes.push(line.to_string());
            }
        }
        let mut v = v_flex().max_w(px(360.)).gap_1().p_1();
        v = v.child(Self::tip_title(&title));
        if !scope.is_empty() {
            v = v.child(Self::tip_note(scope.join("；")));
        }
        if !quality.is_empty() || !monitor.is_empty() {
            let mut parts = quality;
            parts.extend(monitor);
            v = v.child(Self::tip_kv("数据质量", parts.join("；")));
        }
        if let Some(g) = generation {
            v = v.child(Self::tip_kv("代数", g));
        }
        if !probe.is_empty() {
            v = v.child(Self::tip_kv("探测", probe.join(" · ")));
        }
        if incomplete {
            v = v.child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(warn)
                    .child("后代数据未完整（有界预算/错误）"),
            );
        }
        for n in notes {
            v = v.child(Self::tip_note(n));
        }
        if !english.is_empty() {
            v = v.child(Self::tip_title("原始详情（诊断）"));
            v = v.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .opacity(0.65)
                    .child(english.join("\n")),
            );
        }
        v
    }

    /// Prefetch probe for the status bar: whether entering the current
    /// directory warmed its children sizes ahead of time. Fixed width so
    /// the switch next to it never jumps.
    /// Fill-state marker for the status bar: it answers "are THIS page's
    /// folder sizes actually on screen", not whether the index cache was
    /// warmed. Green = all shown, pulsing = fill running, amber = blank
    /// cells remain (index unreachable; retry on next navigation).
    /// 全文索引状态胶囊：缺失/构建中/过期/失败时显示在底部状态栏，
    /// 点击直接打开设置页「全文」建立或重建；构建中实时显示进度。
    fn content_status_chip(
        &self,
        tokens: FindxTokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.workspace.mode != ViewMode::Search {
            return None;
        }
        let (enabled, state, detail, error, scanned, total) = {
            let s = self.session.read(cx);
            (
                s.settings.content_enabled,
                s.content_index.state.clone(),
                s.content_index.detail.clone(),
                s.content_index.error.clone(),
                s.content_index.scanned,
                s.content_index.entry_total,
            )
        };
        if !enabled {
            return None;
        }
        let building = state == findx2_ipc::content_state::BUILDING;
        let pct = if building && total > 0 {
            ((scanned.min(total) as f64 / total as f64) * 100.0) as u32
        } else {
            0
        };
        let (label, color, icon, tip) = match state.as_str() {
            findx2_ipc::content_state::MISSING => (
                "全文索引未建 · 点击建立".to_string(),
                tokens.warning,
                "icons/info.svg",
                "点击打开设置并建立全文索引".to_string(),
            ),
            findx2_ipc::content_state::BUILDING => (
                if total > 0 {
                    format!("全文索引构建中 {}/{} · {}%", scanned.min(total), total, pct)
                } else {
                    format!("全文索引构建中 · 已扫描 {scanned}")
                },
                tokens.accent,
                "icons/info.svg",
                if detail.is_empty() {
                    "全文索引构建中，完成后自动可搜".to_string()
                } else {
                    detail
                },
            ),
            findx2_ipc::content_state::STALE => (
                "全文索引过期 · 点击重建".to_string(),
                tokens.warning,
                "icons/circle-alert.svg",
                "点击打开设置并重建全文索引".to_string(),
            ),
            findx2_ipc::content_state::FAILED => (
                "全文索引失败 · 点击查看".to_string(),
                tokens.error,
                "icons/circle-alert.svg",
                error.unwrap_or_else(|| "全文索引构建失败，点击查看详情".to_string()),
            ),
            _ => return None,
        };
        let mut chip = div()
            .id("content-index-status-chip")
            .h(px(24.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .rounded_md()
            .text_xs()
            .whitespace_nowrap()
            .text_color(color)
            .cursor_pointer()
            .hover(|style| style.bg(tokens.surface))
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
            })
            .child(Icon::default().path(icon).w(px(14.)).h(px(14.)))
            .child(label)
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_settings_page_at(Some("content"), window, cx)
            }));
        if building && total > 0 {
            chip = chip.child(
                div()
                    .w(px(44.))
                    .h(px(3.))
                    .rounded_full()
                    .bg(tokens.border_soft)
                    .child(
                        div()
                            .h_full()
                            .rounded_full()
                            .bg(tokens.accent)
                            .w(gpui_kit::relative(pct as f32 / 100.0)),
                    ),
            );
        }
        Some(chip.into_any_element())
    }

    fn render_status_bar(&self, index: &IndexStatusView, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        if self.workspace.mode == ViewMode::Directory {
            let count = self.workspace.rows.len();
            let selected = self.selected_file_hits().len();
            let summary = if self.workspace.listing {
                "正在读取目录…".to_string()
            } else if self.workspace.status.starts_with("目录读取失败") {
                "目录不可用：请检查权限或磁盘连接".to_string()
            } else {
                self.file_actions.summary.clone()
            };
            return h_flex()
                .w_full()
                .h(px(32.))
                .flex_shrink_0()
                .px_3()
                .gap_3()
                .border_t_1()
                .border_color(tokens.border)
                .bg(tokens.surface)
                .text_xs()
                .text_color(tokens.text_secondary)
                .child(div().w(px(200.)).flex_shrink_0().text_ellipsis().child(if selected > 0 {
                    format!("{selected} 个项目已选择 · 共 {count} 个项目")
                } else {
                    format!("{count} 个项目")
                }))
                .child(div().flex_1().min_w_0().text_ellipsis().child(summary))
                .child(
                    gpui_kit::component::switch::Switch::new("browser-show-hidden")
                        .small()
                        .checked(self.workspace.show_hidden)
                        .label("显示隐藏文件")
                        .on_click(cx.listener(|this, show, _, cx| this.set_show_hidden(*show, cx))),
                )
                .child(
                    Button::new("browser-index-status")
                        .ghost()
                        .icon(Icon::default().path(if self.session.read(cx).connected {
                            "icons/circle-check.svg"
                        } else {
                            "icons/circle-alert.svg"
                        }))
                        .w(px(24.))
                        .h(px(24.))
                        .px_0()
                        .tooltip(index.summary.clone())
                        .accessibility_label("索引连接状态"),
                )
                .into_any_element();
        }
        let footer = self.session.read(cx).engine_footer.clone();
        let left: String = if self.workspace.mode == ViewMode::Search {
            if !footer.connected {
                // The right-hand indicator already shows 服务未运行 / 未连接 / 连接已断开.
                String::new()
            } else if self.file_actions.summary.is_empty() {
                self.search_status.to_string()
            } else {
                format!("{}  {}", self.search_status, self.file_actions.summary)
            }
        } else {
            self.workspace_footer_label()
        };
        let left_detail = if self.workspace.mode == ViewMode::Usage {
            self.workspace_scan_status()
        } else {
            left.clone()
        };
        h_flex()
            .w_full()
            .h(px(32.))
            .flex_shrink_0()
            .overflow_hidden()
            .px_3()
            .gap_3()
            .items_center()
            .bg(tokens.surface)
            .border_t_1()
            .border_color(tokens.border)
            .text_xs()
            .text_color(tokens.text_secondary)
            .child(
                div()
                    .id("footer-operation-summary")
                    .role(gpui_kit::accesskit::Role::Status)
                    .accessibility_id("usage-read-state")
                    .aria_label(left_detail.clone())
                    .flex_1()
                    .min_w_0()
                    .text_ellipsis()
                    .tooltip({
                        let warn_color = tokens.warning;
                        move |window, cx| {
                            let tip_text = left_detail.clone();
                            // 占用页的悬浮提示是扫描管线的多行诊断串：按已知行式
                            // 分类成卡片（生产方字符串原样保留，测试与日志不受影响）。
                            let card = if tip_text.lines().count() > 1 {
                                Some(tip_text.clone())
                            } else {
                                None
                            };
                            match card.clone() {
                                Some(t) => gpui_kit::component::tooltip::Tooltip::element(
                                    move |_, _| Self::usage_tooltip_card(t.clone(), warn_color),
                                )
                                .build(window, cx),
                                None => {
                                    gpui_kit::component::tooltip::Tooltip::new(tip_text).build(window, cx)
                                }
                            }
                        }
                    })
                    .child(left),
            )
            .when_some(self.content_status_chip(tokens, cx), |view, chip| {
                view.child(chip)
            })
            .child(
                div()
                    .id("workspace-index-status")
                    .accessibility_id("engine-status-pill")
                    .aria_label("引擎状态和索引统计")
                    .h(px(24.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .rounded_md()
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(if footer.warning() {
                        tokens.warning
                    } else {
                        tokens.text_secondary
                    })
                    .hover(|s| s.bg(tokens.surface))
                    .child(
                        Icon::default()
                            .path(if footer.warning() {
                                "icons/circle-alert.svg"
                            } else if footer.needs_details() {
                                "icons/info.svg"
                            } else {
                                "icons/circle-check.svg"
                            })
                            .w(px(14.))
                            .h(px(14.)),
                    )
                    .child(if self.workspace.mode == ViewMode::Search {
                        // 计数与状态并入同一钮：之前是“计数 + WAL 文 + 扫描图标 + 状态钮”四个元素。
                        // WAL 文案已并入悬浮卡；扫描中时标签直接体现，点击跳占用页（原小图标按钮的行为）。
                        let counts = footer.counts_label();
                        if self.workspace.scanning {
                            format!("正在扫描 · {counts}")
                        } else {
                            format!("{counts} · {}", footer.label())
                        }
                    } else {
                        footer.label()
                    })
                    .tooltip({
                        let tip_text = footer.tooltip();
                        let mut card = footer.index_tooltip();
                        if let Some(t) = card.as_mut() {
                            if self.workspace.scanning {
                                t.scan = Some(self.workspace_scan_status());
                            }
                        }
                        let warn = tokens.warning;
                        move |window, cx| {
                            let tip_text = tip_text.clone();
                            match card.clone() {
                                Some(t) => gpui_kit::component::tooltip::Tooltip::element(
                                    move |_, _| Self::index_tooltip_card(t.clone(), warn),
                                )
                                .build(window, cx),
                                None => {
                                    gpui_kit::component::tooltip::Tooltip::new(tip_text).build(window, cx)
                                }
                            }
                        }
                    })
                    .when(self.workspace.scanning, |v| {
                        v.on_click(cx.listener(|this, _, _, cx| {
                            this.workspace_switch(ViewMode::Usage, cx)
                        }))
                    }),
            )
            .into_any_element()
    }
}

/// 压缩包条目解压到的唯一临时路径（保留扩展名，供预览管线识别格式）。
fn archive_entry_temp_path(entry: &findx2_archive::ArchiveEntry) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let base = findx2_archive::temp_file_name(entry);
    std::env::temp_dir()
        .join("FindX")
        .join("archive-preview")
        .join(format!("{}-{seq}-{base}", std::process::id()))
}

fn discard_archive_entry_content(content: ArchiveEntryContent) {
    if let ArchiveEntryContent::Document { temp_path, .. }
    | ArchiveEntryContent::OfficeLayout { temp_path, .. } = content
    {
        let _ = std::fs::remove_file(temp_path);
    }
}

/// 在后台线程读取/解压一个压缩包条目。
///
/// 文本与图片直接内嵌；PDF/Office 先解压到临时文件，再走正式预览管线
/// （load_preview_with_options），但完全不读写工作区命中 / preview_file。
async fn load_archive_entry_content(
    archive: String,
    entry: findx2_archive::ArchiveEntry,
) -> ArchiveEntryContent {
    if entry.is_dir {
        return ArchiveEntryContent::Message {
            text: "目录条目没有可预览内容".into(),
            unsupported: true,
        };
    }
    if entry.encrypted {
        return ArchiveEntryContent::Message {
            text: "加密条目，无法读取".into(),
            unsupported: false,
        };
    }
    let archive_path = std::path::Path::new(&archive);
    if findx2_archive::is_text_entry(&entry.name) {
        return match findx2_archive::read_entry(archive_path, &entry, 16 << 20) {
            Ok(data) if !data.iter().take(2048).any(|&b| b == 0) => {
                let text = findx2_archive::decode_text(&data);
                // md / csv 与右侧面板同一条富文本/表格管线，不落回纯文本。
                if crate::archive_entry::is_markdown_entry(&entry.name) {
                    ArchiveEntryContent::Markdown(std::sync::Arc::new(
                        crate::markdown_blocks::parse(&text),
                    ))
                } else if crate::archive_entry::is_csv_entry(&entry.name) {
                    let delim = if crate::archive_entry::entry_ext(&entry.name) == "tsv" {
                        '\t'
                    } else {
                        crate::csv_table::sniff_delimiter(&text)
                    };
                    let (mut records, truncated) = crate::csv_table::parse_records(
                        &text,
                        delim,
                        crate::csv_table::MAX_ROWS + 1,
                    );
                    let data_truncated =
                        truncated || records.len() > crate::csv_table::MAX_ROWS;
                    let headers = if records.is_empty() {
                        Vec::new()
                    } else {
                        records.remove(0)
                    };
                    if records.len() > crate::csv_table::MAX_ROWS {
                        records.truncate(crate::csv_table::MAX_ROWS);
                    }
                    let table = crate::csv_table::CsvTable {
                        delimiter: delim,
                        headers,
                        rows: records,
                        truncated: data_truncated,
                        encoding: "压缩包内 CSV/TSV".into(),
                    };
                    let mut preview = crate::preview::PreviewState::empty();
                    preview.kind = crate::preview::PreviewKind::Text;
                    preview.text = Some(text);
                    preview.text_encoding = Some(table.label());
                    ArchiveEntryContent::EmbeddedLayout {
                        preview,
                        layout: crate::archive_entry::OfficeLayoutData::Sheet(
                            std::sync::Arc::new(table.into_workbook()),
                        ),
                    }
                } else {
                    ArchiveEntryContent::Text(text)
                }
            }
            Ok(_) => ArchiveEntryContent::Message {
                text: "二进制条目，暂不内嵌预览".into(),
                unsupported: true,
            },
            Err(error) => ArchiveEntryContent::Message {
                text: error,
                unsupported: false,
            },
        };
    }
    if findx2_archive::is_image_entry(&entry.name) {
        return match findx2_archive::read_entry(archive_path, &entry, 24 << 20) {
            Ok(data) => match crate::preview::decode_archive_image_sized(&data) {
                Ok((image, width, height)) => ArchiveEntryContent::Image {
                    image,
                    width,
                    height,
                },
                Err(error) => ArchiveEntryContent::Message {
                    text: error,
                    unsupported: false,
                },
            },
            Err(error) => ArchiveEntryContent::Message {
                text: error,
                unsupported: false,
            },
        };
    }
    // 扩展名不在白名单里的条目（.pem/.crt/.conf…）先按内容嗅探：
    // 前 4KB 没有 NUL 就当文本预览，而不是只提示“临时文件”。
    if let Ok(data) = findx2_archive::read_entry(archive_path, &entry, 1 << 20) {
        if !data.iter().take(4096).any(|&b| b == 0) {
            return ArchiveEntryContent::Text(findx2_archive::decode_text(&data));
        }
    }
    let ext = findx2_archive::extension_of(std::path::Path::new(&entry.name));
    let office = matches!(ext.as_str(), "doc" | "xls" | "ppt");
    if !crate::document_preview::supported(&ext) && !office {
        return ArchiveEntryContent::Message {
            text: "此条目的格式暂不支持预览".into(),
            unsupported: true,
        };
    }
    let temp_path = archive_entry_temp_path(&entry);
    if let Err(error) = findx2_archive::extract_entry(archive_path, &entry, &temp_path, 64 << 20) {
        return ArchiveEntryContent::Message {
            text: error,
            unsupported: false,
        };
    }
    let (size, mtime) = std::fs::metadata(&temp_path)
        .map(|meta| {
            (
                meta.len(),
                meta.modified()
                    .ok()
                    .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|t| t.as_secs())
                    .unwrap_or(0),
            )
        })
        .unwrap_or((0, 0));
    let name = std::path::Path::new(&entry.name)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| entry.name.clone());
    let mut preview = crate::preview::load_preview_with_options(
        0,
        &name,
        &temp_path.display().to_string(),
        size,
        mtime,
        false,
        crate::preview_worker::PdfOptions::default(),
        false,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .await;
    // Office 条目：临时文件已经带正确扩展名，直接复用面板的纯 Rust 块解析，
    // 在后台线程解析出真实版式；失败/过大时保留上面的文字摘录作为后备。
    let temp_display = temp_path.display().to_string();
    let layout = match crate::archive_entry::office_layout_kind(&entry.name) {
        Some(crate::archive_entry::ArchiveEntryLayoutKind::Docx) => {
            let parsed = if ext == "doc" {
                crate::docx_blocks::parse_legacy_doc(&temp_display)
            } else {
                crate::docx_blocks::parse(&temp_display)
            };
            parsed
                .ok()
                .map(|doc| crate::archive_entry::OfficeLayoutData::Docx(std::sync::Arc::new(doc)))
        }
        Some(crate::archive_entry::ArchiveEntryLayoutKind::Deck) => {
            let parsed = if ext == "ppt" {
                crate::pptx_blocks::parse_ppt(&temp_display)
            } else {
                crate::pptx_blocks::parse(&temp_display)
            };
            parsed
                .ok()
                .map(|deck| crate::archive_entry::OfficeLayoutData::Deck(std::sync::Arc::new(deck)))
        }
        Some(crate::archive_entry::ArchiveEntryLayoutKind::Sheet) => {
            // 只做首屏快速解析（每页前若干行）；完整表格动辄十几秒，
            // 压缩包浮层里不值得，失败时回落到文字摘录并标注。
            let parsed = if ext == "xls" {
                crate::xlsx_blocks::parse_xls(&temp_display)
            } else {
                crate::xlsx_blocks::parse_fast(&temp_display)
            };
            parsed
                .ok()
                .map(|book| crate::archive_entry::OfficeLayoutData::Sheet(std::sync::Arc::new(book)))
        }
        None => None,
    };
    match layout {
        Some(layout) => ArchiveEntryContent::OfficeLayout {
            preview,
            temp_path,
            layout,
        },
        None => {
            if crate::archive_entry::office_layout_kind(&entry.name).is_some() {
                // 版式解析不可用：文字摘录仍可读，但明确说明不是版式预览。
                preview.text_encoding =
                    Some("版式解析不可用，已按文本摘录显示（不保留完整排版）".into());
            }
            ArchiveEntryContent::Document { preview, temp_path }
        }
    }
}

impl Drop for MainWindow {
    fn drop(&mut self) {
        self.cancel_file_background();
        self.preview_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        // 退出时也清掉压缩包条目解压出的临时文件。
        self.drop_archive_entry_preview();
    }
}

#[cfg(test)]
mod archive_entry_loader_tests {
    use super::*;
    use std::io::Write;

    fn unique_path(ext: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "findx-entry-loader-{}-{nanos}.{ext}",
            std::process::id()
        ))
    }

    fn make_zip(entries: &[(&str, &[u8])]) -> PathBuf {
        let path = unique_path("zip");
        let file = std::fs::File::create(&path).expect("create zip");
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        for (name, data) in entries {
            writer.start_file(*name, options).expect("start entry");
            writer.write_all(data).expect("write entry");
        }
        writer.finish().expect("finish zip");
        path
    }

    fn entry(path: &str) -> findx2_archive::ArchiveEntry {
        findx2_archive::ArchiveEntry {
            path: path.into(),
            name: path.rsplit('/').next().unwrap_or(path).into(),
            size: 0,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn text_entry_is_inline() {
        let zip_path = make_zip(&[("docs/note.txt", b"hello\nbody")]);
        let content = load_archive_entry_content(
            zip_path.display().to_string(),
            entry("docs/note.txt"),
        )
        .await;
        match content {
            ArchiveEntryContent::Text(text) => assert_eq!(text, "hello\nbody"),
            _ => panic!("text entry must render inline"),
        }
        let _ = std::fs::remove_file(zip_path);
    }

    #[tokio::test]
    async fn markdown_entry_parses_blocks() {
        let zip_path = make_zip(&[("docs/readme.md", b"# hello\n\nbody")]);
        let content = load_archive_entry_content(
            zip_path.display().to_string(),
            entry("docs/readme.md"),
        )
        .await;
        match content {
            ArchiveEntryContent::Markdown(doc) => {
                assert!(!doc.blocks.is_empty(), "md blocks must not be empty");
                assert!(doc.plain.contains("hello"));
            }
            _ => panic!("md entry must parse to Markdown"),
        }
        let _ = std::fs::remove_file(zip_path);
    }

    #[tokio::test]
    async fn image_entry_is_inline() {
        let mut png = Vec::new();
        let image = image::RgbaImage::from_pixel(2, 3, image::Rgba([200, 10, 20, 255]));
        image::DynamicImage::ImageRgba8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut png),
                image::ImageFormat::Png,
            )
            .expect("encode png");
        let zip_path = make_zip(&[("pics/pixel.png", png.as_slice())]);
        let content = load_archive_entry_content(
            zip_path.display().to_string(),
            entry("pics/pixel.png"),
        )
        .await;
        match content {
            ArchiveEntryContent::Image { width, height, .. } => {
                assert_eq!((width, height), (2, 3));
            }
            _ => panic!("image entry must render inline"),
        }
        let _ = std::fs::remove_file(zip_path);
    }

    #[tokio::test]
    async fn unsupported_entry_never_extracts() {
        let zip_path = make_zip(&[("bin/blob.bin", &[0u8, 1, 2, 3, 0, 4])]);
        let content = load_archive_entry_content(
            zip_path.display().to_string(),
            entry("bin/blob.bin"),
        )
        .await;
        match content {
            ArchiveEntryContent::Message { unsupported, .. } => assert!(unsupported),
            _ => panic!("unknown binary entries must not be extracted"),
        }
        let _ = std::fs::remove_file(zip_path);
    }
}

#[cfg(test)]
mod key_binding_tests {
    #[test]
    fn context_and_file_shortcuts_parse_before_startup() {
        for key in [
            "menu",
            "shift-f10",
            "ctrl-c",
            "ctrl-x",
            "ctrl-v",
            "ctrl-shift-c",
            "f2",
            "alt-enter",
            "ctrl-a",
            "ctrl-t",
            "ctrl-w",
            "ctrl-tab",
            "ctrl-shift-tab",
        ] {
            assert!(
                gpui_kit::Keystroke::parse(key).is_ok(),
                "invalid shortcut {key}"
            );
        }
    }
}

#[cfg(test)]
mod shortcut_context_tests {
    use super::{DismissTransient, FILE_SHORTCUT_CONTEXT, OpenSelected, main_key_bindings};
    use gpui_kit::{KeyBindingContextPredicate, KeyContext};
    #[test]
    fn production_raw_guard_matches_real_window_table_context_and_rejects_editors() {
        use super::file_shortcuts_allowed;
        let context = |name| KeyContext::parse(name).unwrap();
        let table = vec![context("Root"), context("FindXMain"), context("DataTable")];
        assert!(file_shortcuts_allowed(&table));
        // This reproduces the runtime defect, not just the SDK keymap helper.
        let predicate = KeyBindingContextPredicate::parse(FILE_SHORTCUT_CONTEXT).unwrap();
        assert!(!predicate.eval(&table));
        for input in ["Input", "Input mode=editor", "Input mode=textarea"] {
            let mut nested = table.clone();
            nested.push(context(input));
            assert!(!file_shortcuts_allowed(&nested));
            nested.push(context("CompletionMenu"));
            assert!(!file_shortcuts_allowed(&nested));
        }
        assert!(!file_shortcuts_allowed(&[context("OtherApp"), context("DataTable")]));
        assert!(!file_shortcuts_allowed(&[]));
    }
    #[test]
    fn actual_gpui_predicate_excludes_all_nested_text_inputs() {
        let p = KeyBindingContextPredicate::parse(FILE_SHORTCUT_CONTEXT).unwrap();
        let main = KeyContext::parse("FindXMain").unwrap();
        assert!(p.depth_of(&[main.clone()]).is_some());
        assert!(
            p.depth_of(&[main.clone(), KeyContext::parse("DataTable").unwrap()])
                .is_some()
        );
        for editor in ["Input", "Input mode=editor", "Input mode=textarea"] {
            assert!(
                p.depth_of(&[main.clone(), KeyContext::parse(editor).unwrap()])
                    .is_none()
            );
            assert!(
                p.depth_of(&[
                    main.clone(),
                    KeyContext::parse(editor).unwrap(),
                    KeyContext::parse("CompletionMenu").unwrap()
                ])
                .is_none()
            );
        }
        assert!(
            p.depth_of(&[KeyContext::parse("OtherApp").unwrap()])
                .is_none()
        );
    }
    #[test]
    fn escape_overrides_real_datatable_depth_but_never_a_nested_editor() {
        use gpui_kit::{KeyBinding, Keymap, Keystroke};
        // Same shortcut/context as the SDK's private DataTable Cancel action.
        let mut keys = vec![KeyBinding::new("escape", OpenSelected, Some("DataTable"))];
        keys.extend(main_key_bindings());
        let map = Keymap::new(keys);
        let main = KeyContext::parse("FindXMain").unwrap();
        let table = KeyContext::parse("DataTable").unwrap();
        let key = Keystroke::parse("escape").unwrap();
        let (bindings, pending) =
            map.bindings_for_input(&[key.clone()], &[main.clone(), table.clone()]);
        assert!(!pending);
        assert!(
            bindings.is_empty(),
            "SDK table Escape must reach raw repeat-aware preview dismiss"
        );
        for input in ["Input", "Input mode=editor", "Input mode=textarea"] {
            let (bindings, _) = map.bindings_for_input(
                &[key.clone()],
                &[
                    main.clone(),
                    table.clone(),
                    KeyContext::parse(input).unwrap(),
                ],
            );
            assert!(
                bindings
                    .iter()
                    .all(|b| !b.action().as_any().is::<DismissTransient>()),
                "app Escape cannot hijack nested input/IME"
            );
        }
        let (bindings, _) =
            map.bindings_for_input(&[key], &[KeyContext::parse("OtherApp").unwrap(), table]);
        assert!(
            bindings
                .iter()
                .all(|b| !b.action().as_any().is::<DismissTransient>())
        );
    }
    #[test]
    fn production_keymap_leaves_bare_activation_for_repeat_aware_raw_dispatch() {
        use gpui_kit::{Keymap, Keystroke};
        let map = Keymap::new(main_key_bindings());
        for ctx in [
            vec![KeyContext::parse("FindXMain").unwrap()],
            vec![
                KeyContext::parse("FindXMain").unwrap(),
                KeyContext::parse("DataTable").unwrap(),
            ],
        ] {
            for key in ["space", "enter", "escape"] {
                let (bindings, pending) =
                    map.bindings_for_input(&[Keystroke::parse(key).unwrap()], &ctx);
                assert!(!pending);
                assert!(
                    bindings.is_empty(),
                    "{key} must reach raw held-aware dispatch"
                );
            }
            for key in ["up", "down", "home", "end", "backspace"] {
                let (bindings, _) = map.bindings_for_input(&[Keystroke::parse(key).unwrap()], &ctx);
                assert!(
                    !bindings.is_empty(),
                    "navigation {key} must retain normal repeat"
                );
            }
        }
    }
    #[test]
    fn production_override_preserves_deeper_native_button_and_input_actions() {
        use gpui_kit::{KeyBinding, Keymap, Keystroke};
        let mut keys = vec![
            KeyBinding::new("space", OpenSelected, Some("Button")),
            KeyBinding::new("enter", OpenSelected, Some("Button")),
            KeyBinding::new("escape", DismissTransient, Some("Input")),
        ];
        keys.extend(main_key_bindings());
        let map = Keymap::new(keys);
        for (key, native) in [
            ("space", "Button"),
            ("enter", "Button"),
            ("escape", "Input mode=editor"),
        ] {
            let stack = [
                KeyContext::parse("FindXMain").unwrap(),
                KeyContext::parse("DataTable").unwrap(),
                KeyContext::parse(native).unwrap(),
            ];
            let (bindings, pending) =
                map.bindings_for_input(&[Keystroke::parse(key).unwrap()], &stack);
            assert!(!pending);
            assert_eq!(
                bindings.len(),
                1,
                "native {native} {key} action must survive"
            );
        }
    }
    #[test]
    fn actual_input_context_resolves_sdk_actions_captured_by_query_navigation() {
        use gpui_kit::component::input::{Enter, MoveDown, MoveUp};
        use gpui_kit::{KeyBinding, Keymap, Keystroke};
        let mut keys = vec![
            KeyBinding::new("down", MoveDown, Some("Input")),
            KeyBinding::new("up", MoveUp, Some("Input")),
            KeyBinding::new(
                "enter",
                Enter {
                    secondary: false,
                    shift: false,
                },
                Some("Input"),
            ),
        ];
        keys.extend(main_key_bindings());
        let map = Keymap::new(keys);
        for key in ["down", "up", "enter"] {
            let (bindings, pending) = map.bindings_for_input(
                &[Keystroke::parse(key).unwrap()],
                &[
                    KeyContext::parse("FindXMain").unwrap(),
                    KeyContext::parse("Input").unwrap(),
                ],
            );
            assert!(!pending);
            assert_eq!(bindings.len(), 1);
            let a = bindings[0].action().as_any();
            assert!(match key {
                "down" => a.is::<MoveDown>(),
                "up" => a.is::<MoveUp>(),
                _ => a.is::<Enter>(),
            });
        }
    }
}
