#[path = "main_window_search.rs"]
mod main_window_search;
#[path = "main_window_actions.rs"]
mod main_window_actions;
#[path = "main_window_render.rs"]
mod main_window_render;
#[path = "main_window_chrome.rs"]
mod main_window_chrome;
#[path = "main_window_media.rs"]
mod main_window_media;
#[path = "main_window_preview.rs"]
mod main_window_preview;
#[path = "main_window_quicklook.rs"]
mod main_window_quicklook;
#[path = "main_window_pdf.rs"]
mod main_window_pdf;
#[path = "file_actions.rs"]
mod file_actions;
#[path = "dual_pane.rs"]
mod dual_pane;
#[path = "shell_menu.rs"]
mod shell_menu;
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
#[path = "remote_ui.rs"]
mod remote_ui;
use search_session::SearchSnapshot;
#[path = "workspace.rs"]
pub(super) mod workspace;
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
        ContextDualCopy,
        ContextDualMove,
        OpenOrganizer,
        OpenSpeedTest,
        UndoLast,
        RedoLast,
        DualCopyToOther,
        DualMoveToOther,
        ToggleDualCompare,
        FocusOtherPane,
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
        KeyBinding::new("ctrl-y", RedoLast, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("alt-c", DualCopyToOther, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("alt-m", DualMoveToOther, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("shift-f2", ToggleDualCompare, Some(FILE_SHORTCUT_CONTEXT)),
        KeyBinding::new("f6", FocusOtherPane, Some(FILE_SHORTCUT_CONTEXT)),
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

/// X2 悬停冻结：鼠标停留在结果行上时保留进入悬停瞬间的列表快照，新结果延后刷新。
#[derive(Clone)]
pub(crate) struct FrozenResults {
    pub hits: Vec<SearchHitDto>,
    pub match_total: u32,
    pub more: bool,
}

pub struct MainWindow {
    #[cfg(windows)]
    tray: Option<crate::native_tray::Tray>,
    #[cfg(windows)]
    global_hotkeys: Option<crate::native_hotkey::GlobalHotkeys>,
    exit_requested: bool,
    file_actions: FileActions,
    /// 供菜单项在只拿到 &mut App 时回到 MainWindow。
    self_weak: WeakEntity<MainWindow>,
    /// Shell 上下文菜单「显示更多选项」浮层状态（异步加载，点击后关闭）。
    shell_more: Option<shell_menu::ShellMoreState>,
    shell_more_gen: u64,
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
    remote_dialog: Option<remote_ui::RemoteDialog>,
    /// 远端/虚拟只读位置的全量行（顶部搜索框只在当前列表内筛选，不进入本地全局检索）。
    readonly_filter_base: Vec<SearchHitDto>,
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
    /// X2：结果行悬停冻结快照与「悬停期间来了新结果」标记。
    results_hovered: bool,
    frozen_results: Option<FrozenResults>,
    results_pending_while_hovered: bool,
    /// X2：当前悬停行号 + 延迟解冻令牌。滚轮滚动时旧行 false / 新行 true
    /// 交替出现，行间移动不算离开结果区，只有延迟后仍无悬停行才解冻。
    results_hover_row: Option<usize>,
    results_hover_token: u64,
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
    /// 服务端明确回了「这个文件没有可用正文」（典型：WPS 缓存副本、索引里 size=0
    /// 的陈旧条目）。为 true 时命中数按 0 显示，不再拿搜索回包里的陈旧
    /// snippet_total 撑出一个点不开的 "1/1"。
    content_empty: bool,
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
    /// 内容模型解析失败原因（如 pptx 超上限/损坏）：兜底空文本时明确显示，
    /// 不能一直停在「正在加载命中上下文…」。
    deck_error: Option<String>,
    /// PDF 命中点页号缓存：(entry_idx, search_gen, pages)。
    pdf_hit_pages: Option<(u32, u64, std::rc::Rc<Vec<u32>>)>,
    /// 页号表还没回来时，等回来再跳的 (entry_idx, 命中序号)。
    pdf_jump_pending: Option<(u32, usize)>,
    pdf_scroll: gpui_kit::ScrollHandle,
    pdf_scroll_to: Option<usize>,
    /// PDF 连续页流（类 PPT 预览）：所有页纵向堆叠 + 可见窗口按需光栅化。
    pdf_pages: crate::pdf_pages::PdfPages,
    /// PDF 连续页流的横向滚动句柄（放大超过栏宽时横滚）。
    pdf_hscroll: gpui_kit::ScrollHandle,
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
                        p.show_tab(&t, cx);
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
                && !crate::screenshot_mode::active()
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
            #[cfg(windows)]
            global_hotkeys: None,
            exit_requested: false,
            table_navigation_focus: Default::default(),
            file_actions: FileActions::default(),
            self_weak,
            shell_more: None,
            shell_more_gen: 0,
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
            remote_dialog: None,
            readonly_filter_base: Vec::new(),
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
            results_hovered: false,
            frozen_results: None,
            results_pending_while_hovered: false,
            results_hover_row: None,
            results_hover_token: 0,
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
            content_empty: false,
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
            deck_error: None,
            pdf_hit_pages: None,
            pdf_jump_pending: None,
            pdf_scroll: gpui_kit::ScrollHandle::new(),
            pdf_scroll_to: None,
            pdf_pages: crate::pdf_pages::PdfPages::new(),
            pdf_hscroll: gpui_kit::ScrollHandle::new(),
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
            // 托盘图标注册可能失败（Windows 会拒绝来自某些进程上下文的
            // `Shell_NotifyIcon`，返回 ERROR_ACCESS_DENIED=5，例如被某个受限的
            // 父进程/作业对象创建时）。这不是致命错误：窗口仍可见，退出消息也
            // 仍然可达（见 native_tray 的降级逻辑），但必须留下可查的痕迹，
            // 否则「托盘图标不见了」会变成无法定位的玄学问题。
            if let Some(tray) = this.tray.as_ref() {
                if !tray.ready() {
                    eprintln!(
                        "[tray] 通知区域图标注册失败（Win32 错误 {}）；窗口与退出仍可用",
                        tray.last_error()
                    );
                }
            }
            // X1：全局双击 Ctrl 呼出——复用托盘事件通道，不额外注册系统热键。
            if let Some(tx) = this.tray.as_ref().map(|t| t.trigger_sender()) {
                let pref = this.session.read(cx).prefs.quick_search_hotkey.clone();
                let mode = crate::native_hotkey::HotkeyMode::parse(&pref);
                this.global_hotkeys = crate::native_hotkey::start(tx, mode);
                if this.global_hotkeys.is_none() && mode != crate::native_hotkey::HotkeyMode::Off {
                    eprintln!("[hotkey] 全局呼出快捷键（{pref}）安装失败；托盘与窗口内快捷键仍可用");
                }
            }
            if this.tray.is_some() {
                let handle = window.window_handle();
                cx.spawn(async move |this,cx| {
                    // 图标补注册的预算：最初 10 次机会（每秒一次，共 10 秒）。
                    let mut retry_left: u32 = 10;
                    let mut retry_tick: u32 = 0;
                    loop {
                        cx.background_executor().timer(Duration::from_millis(100)).await;
                        // 图标注册可能因 Explorer 重启 / 通知区域暂时忙而失败，
                        // 但窗口是好的：最初 10 秒每秒重试一次，成功后停止。
                        retry_tick += 1;
                        if retry_left > 0 && retry_tick % 10 == 0 {
                            let r = this.update(cx, |this, _| match this.tray.as_ref() {
                                Some(t) if !t.ready() => Some(t.retry()),
                                _ => None,
                            });
                            match r {
                                Ok(Some(true)) => retry_left = 0,
                                Ok(Some(false)) => {
                                    retry_left -= 1;
                                    if retry_left == 0 {
                                        let err = this
                                            .update(cx, |this, _| this.tray.as_ref().map(|t| t.last_error()))
                                            .ok()
                                            .flatten()
                                            .unwrap_or(0);
                                        eprintln!("[tray] 图标重试放弃（Win32 错误 {err}）；窗口与退出仍可用");
                                    }
                                }
                                _ => retry_left = 0,
                            }
                        }
                        if retry_tick % 10 == 0 {
                            let pending = crate::approval_ui::ApprovalUi::default_location()
                                .map(|mut ui| {
                                    ui.refresh(findx2_actions::approval::now_ms(), 0);
                                    ui.pending_count()
                                })
                                .unwrap_or(0);
                            let _ = this.update(cx, |this, _| {
                                if let Some(tray) = this.tray.as_ref() {
                                    tray.set_pending(pending);
                                }
                            });
                        }
                        let Ok(event)=this.update(cx,|this,_|this.tray.as_ref().and_then(|t|t.event())) else {break};
                        if let Some(event)=event {
                            let _=handle.update(cx,|_,window,cx|{
                                let _=this.update(cx,|this,cx|match event {
                                    crate::native_tray::Event::Show=>{
                                        if let Some(t)=&this.tray{t.show();}
                                        window.activate_window();
                                        // 全局呼出 / 托盘显示后直接落到搜索框；呼出即搜。
                                        this.request_mode(ViewMode::Search, window, cx);
                                        window.focus(&this.search.read(cx).focus_handle(cx), cx);
                                    },
                                    crate::native_tray::Event::Approve=>{
                                        if let Some(t)=&this.tray{t.show();}
                                        window.activate_window();
                                        crate::ui::open_approval_window(cx);
                                    },
                                    crate::native_tray::Event::Mcp=>{
                                        if let Some(t)=&this.tray{t.show();}
                                        window.activate_window();
                                        this.open_settings_page_at(Some("mcp"), window, cx);
                                    },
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
        // 截图验证钩子：离屏截图模式下用 FINDX_SCREENSHOT_SETTINGS_TAB=<tab> 直接落
        // 到设置的指定页（如 mcp），复用既有 PrintWindow 主窗口抓图流程，不需要人点鼠标。
        if crate::screenshot_mode::active() {
            if let Some(tab) = std::env::var("FINDX_SCREENSHOT_SETTINGS_TAB")
                .ok()
                .filter(|tab| !tab.trim().is_empty())
            {
                this.open_settings_page_at(Some(tab.trim()), window, cx);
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
        let mut msg = crate::search_logic::empty_result_label(
            !self.current_query(cx).trim().is_empty(),
            self.loading,
            self.search_status.as_ref(),
        )
        .to_string();
        // X5：无结果时提示未收录卷（「文件在哪」），避免用户以为文件不存在。
        if !self.loading && self.hits.is_empty() && !self.current_query(cx).trim().is_empty() {
            let session = self.session.read(cx);
            let letters = status_logic::indexed_letters_from_status_json(&session.status_raw);
            let unindexed =
                crate::search_logic::unindexed_volumes(&session.available_roots, &letters);
            if let Some(hint) = crate::search_logic::unindexed_volume_hint(&unindexed) {
                msg.push(' ');
                msg.push_str(&hint);
            }
        }
        msg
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

    /// X5：需要提示/加入索引的未收录卷（仅正式产品、服务在线且状态含 indexed_drive_mask）。
    pub(super) fn unindexed_volumes_for_prompt(&self, cx: &App) -> Vec<String> {
        let session = self.session.read(cx);
        if !session.official_product || !session.connected {
            return Vec::new();
        }
        let letters = status_logic::indexed_letters_from_status_json(&session.status_raw);
        crate::search_logic::unindexed_volumes(&session.available_roots, &letters)
    }

    /// X5 一键加入索引：把未收录卷写入扫描范围（设置→索引→范围）并触发服务重建。
    pub(super) fn one_click_add_index(&mut self, cx: &mut Context<Self>) {
        if self.service_action_busy {
            return;
        }
        let unindexed = self.unindexed_volumes_for_prompt(cx);
        if unindexed.is_empty() {
            return;
        }
        let available = self.session.read(cx).available_roots.clone();
        self.session.update(cx, |session, cx| {
            // 旧语义「空=全盘」：改为显式勾选当前全部卷，避免以后新增卷继续隐形。
            session.settings.drives = crate::search_logic::drives_with_added_volumes(
                &session.settings.drives,
                &available,
                &unindexed,
            );
            crate::session::persist_settings(session.settings.clone(), cx);
        });
        let saved = self.session.read(cx).settings.clone();
        self.service_action_busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let snap = crate::service_control::snapshot()?;
                    crate::service_control::execute(
                        crate::service_control::Action::Rebuild,
                        snap,
                        saved,
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                this.service_action_busy = false;
                let msg = match result {
                    Ok(detail) => format!("已加入未收录磁盘并开始重建索引：{detail}"),
                    Err(e) => format!("加入索引失败：{e}"),
                };
                this.transient_file_notice(msg, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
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
        let mut last_group = "";
        for column in crate::property_columns::COLUMNS.iter() {
            if !last_group.is_empty() && column.group != last_group {
                menu = menu.separator();
            }
            last_group = column.group;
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
        // 归档虚拟目录不读 Shell 属性（合成路径不是真实文件）。
        if self.workspace.archive.is_some() {
            return;
        }
        // 网络位置不在列举后自动批量读 Shell 属性（每次可能都是一次网络往返）。
        if crate::drive_profile::is_network_path(&self.workspace.location) {
            return;
        }
        let loc_text = self.workspace.location.to_string_lossy();
        if crate::remote::is_remote_path(&loc_text) || crate::remote::is_virtual_path(&loc_text) {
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
                if this.workspace.sort_spec.iter().any(|t| {
                    matches!(t.field, workspace::SortField::Prop(_))
                }) {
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
            crate::command_palette::PaletteCommand { id: "open_settings_mcp", label: "设置：AI 接入（MCP）", keywords: &["mcp", "ai", "claude", "cursor", "codex", "接入", "agent"], group: "设置" },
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
            "open_settings_mcp" => self.open_settings_page_at(Some("mcp"), window, cx),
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


    /// PDF 工具栏动作：连续页流模式下图页按钮 = 滚到对应页顶，缩放 = 改页宽
    /// （不重载预览；位图档位不够时可见页自动升档重渲染）。
    fn pdf_action(&mut self, action: &str, cx: &mut Context<Self>) {
        if !self.preview_is_current() || self.pdf_count == 0 {
            return;
        }
        let count = self.pdf_count;
        if self.pdf_pages.count == 0 {
            // 页流还没同步（预览还在加载）：沿用旧的「按页重载」兜底。
            let previous_page = self.pdf_options.page;
            match action {
                "first" => self.pdf_options.page = 0,
                "previous" => self.pdf_options.navigate(-1, count),
                "next" => self.pdf_options.navigate(1, count),
                "last" => self.pdf_options.page = count.saturating_sub(1),
                "minus" => self.pdf_options.scale(1. / 1.25),
                "plus" => self.pdf_options.scale(1.25),
                "fit" => self.pdf_options.fit_width = true,
                "actual" => {
                    self.pdf_options.fit_width = false;
                    self.pdf_options.zoom = 1.;
                }
                _ => return,
            }
            if self.pdf_options.page != previous_page {
                self.request_preview(cx, false);
            } else {
                self.preview_options = self.pdf_options;
            }
            cx.notify();
            return;
        }
        let top = self.pdf_pages.top_page.min(count.saturating_sub(1));
        match action {
            "first" => self.pdf_pages.jump_page(0),
            "previous" => self.pdf_pages.jump_page(top.saturating_sub(1)),
            "next" => self.pdf_pages.jump_page((top + 1).min(count - 1)),
            "last" => self.pdf_pages.jump_page(count - 1),
            "minus" => self.pdf_set_zoom(self.pdf_pages.zoom / 1.25, cx),
            "plus" => self.pdf_set_zoom(self.pdf_pages.zoom * 1.25, cx),
            "fit" => self.pdf_set_zoom(1.0, cx),
            "actual" => {
                // 「100%」= 页面按 pt 折 px 的原始宽度（相对适宽倍率换算）。
                let avail = (self.actual_preview_width - 14. - 24.).max(120.);
                let base = self.pdf_pages.base_w.max(120.);
                self.pdf_set_zoom(base / avail, cx);
            }
            _ => return,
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
        let count = xdoc_model::pptx::pptx_visible_slide_count(&deck);
        if count == 0 {
            return div().into_any_element();
        }
        let width = (self.actual_preview_width - 24.).max(120.);
        let hits = std::rc::Rc::new(self.deck_hits.clone());
        let list_tokens = tokens.clone();
        let list = gpui_kit::uniform_list("pptx-slides", count, move |range, _w, _cx| {
            range
                .map(|pos| {
                    crate::ui::rich_view::render_pptx_slide(
                        &deck,
                        pos,
                        hits.as_slice(),
                        width,
                        &list_tokens,
                    )
                    .unwrap_or_else(|| div().into_any_element())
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
                if this.shell_more.is_some() && event.keystroke.key == "escape" {
                    this.shell_more = None;
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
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
                // X1：搜索框为空且无输入法组合时，Esc 隐藏到托盘（有文字则先把 Esc 交给搜索逻辑）。
                #[cfg(windows)]
                {
                    let empty_search = this.workspace.mode == ViewMode::Search
                        && this.search.read(cx).value().is_empty()
                        && this.search.update(cx, |i, cx| i.marked_text_range(window, cx).is_none());
                    if empty_search {
                        if let Some(t) = this.tray.as_ref().filter(|t| t.ready()) {
                            t.hide();
                            cx.stop_propagation();
                            return;
                        }
                    }
                }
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
            .on_action(cx.listener(|this, _: &ContextCopy, window, cx| {
                // 预览里拖选了文字：先复制选区文字，别让文件复制抢走 Ctrl+C。
                if this.copy_preview_selection(window, cx) {
                    return;
                }
                this.context_action(4, window, cx)
            }))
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
                if this.text_edit_active(window, cx)
                    || this.file_actions.busy
                    || this.workspace.archive.is_some()
                    || this.location_readonly_kind().is_some()
                {
                    return;
                }
                this.undo_last(cx)
            }))
            .on_action(cx.listener(|this, _: &RedoLast, window, cx| {
                if this.text_edit_active(window, cx)
                    || this.file_actions.busy
                    || this.workspace.archive.is_some()
                    || this.location_readonly_kind().is_some()
                {
                    return;
                }
                this.redo_last(cx)
            }))
            .on_action(cx.listener(|this, _: &ContextDualCopy, window, cx| {
                this.context_action(17, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ContextDualMove, window, cx| {
                this.context_action(18, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DualCopyToOther, window, cx| {
                if this.text_edit_active(window, cx) || this.file_actions.busy {
                    return;
                }
                this.dual_send_focused_to_other(false, cx);
            }))
            .on_action(cx.listener(|this, _: &DualMoveToOther, window, cx| {
                if this.text_edit_active(window, cx) || this.file_actions.busy {
                    return;
                }
                this.dual_send_focused_to_other(true, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleDualCompare, window, cx| {
                if this.text_edit_active(window, cx) {
                    return;
                }
                this.toggle_dual_compare(cx);
            }))
            .on_action(cx.listener(|this, _: &FocusOtherPane, _, cx| {
                this.focus_other_pane(cx);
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
                    || this.has_paste_modal()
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
                // 归档虚拟目录：选中文件在 Space 浮层中预览该归档条目。
                if this.workspace.archive.is_some() {
                    if let Some(hit) = this.active_workspace_hit() {
                        if hit.is_directory {
                            this.transient_file_notice("压缩包内目录：双击或回车进入".into(), cx);
                        } else {
                            this.activate_archive_hit(hit, cx);
                        }
                    }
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
                    || this.clear_paste_modal()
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
                    || this.has_paste_modal()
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
            .when(self.remote_dialog.is_some(), |view| {
                view.child(self.render_remote_dialog(cx))
            })
            .when(self.shell_more.is_some(), |view| {
                view.child(self.render_shell_more_menu(cx))
            })
            .when(self.file_actions.confirm_target.is_some(), |view| {
                view.child(self.render_paste_confirmation(cx))
            })
            .when(self.file_actions.paste_conflicts.is_some(), |view| {
                view.child(self.render_paste_conflicts(cx))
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
        let mut left: String = if self.workspace.mode == ViewMode::Search {
            if !footer.connected {
                // The right-hand indicator already shows 服务未运行 / 未连接 / 连接已断开.
                String::new()
            } else if self.file_actions.summary.is_empty() {
                self.search_status.to_string()
            } else {
                // 用「｜」把「搜索状态」和「文件操作反馈」分开：早先是两个空格直接拼，
                // 读起来像一句话（“匹配 921 条 … 条目已变化或索引尚未更新”）。
                format!("{} ｜ {}", self.search_status, self.file_actions.summary)
            }
        } else {
            self.workspace_footer_label()
        };
        // 冻结提示只在「悬停期间确实来了新结果」时才提示。
        // 旧行为是只要鼠标在结果行上就常驻一句“结果已冻结（悬停中）”，
        // 用户会把它当成报错（悬停本身是正常操作，不该占状态栏）。
        if self.workspace.mode == ViewMode::Search
            && self.frozen_results.is_some()
            && self.results_pending_while_hovered
        {
            let hint = "结果已冻结 · 有新结果，移开鼠标后刷新";
            left = if left.is_empty() {
                hint.to_string()
            } else {
                format!("{left} ｜ {hint}")
            };
        }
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
    // 三层准入：文本摘录层（rtf/pdf）、结构化模型层（docx/xlsx/pptx/md/csv）、
    // 旧二进制 Office（doc/xls/ppt → 系统预览或结构化 legacy 解析）。
    let structured = xdoc_model::structured_extensions().contains(&ext.as_str());
    if !crate::document_preview::supported(&ext) && !office && !structured {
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
