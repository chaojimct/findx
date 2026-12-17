//! Distinct search, directory-tab and usage pages share file identity and explicit actions, not navigation histories.
//! Filesystem and allocation work never run on the render/input thread.
use gpui_kit::component::FocusableExt as _;
#[path = "workspace_navigation.rs"]
mod navigation_ui;
#[path = "workspace_pages.rs"]
mod pages;
#[path = "workspace_usage.rs"]
mod usage_ui;
#[path = "workspace_inspector.rs"]
mod inspector_ui;
use super::super::browser_table::{BrowserTable, MIN_WIDTHS as BROWSER_MIN_WIDTHS};
use super::*;

/// 目录标签拖出窗口时携带的路径（松开后在新窗口打开）。
#[derive(Clone, Debug)]
pub(super) struct TabDragPayload {
    pub path: std::path::PathBuf,
}
use crate::{
    browser::{self, FileAction},
    disk_usage::{self, Limits, Progress, Scan},
};
use gpui_kit::base::InteractiveElementExt as _;
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::AnimationExt as _;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub(super) const DIRECTORY_SIDEBAR_WIDTH: f32 = 184.;
/// Reserve actual table minimums, not an unrelated 620px guess that hid filters at 1024px.
pub(super) fn panel_budget(
    width: f32,
    rail: f32,
    list_min: f32,
    mut sidebar: bool,
    mut preview: bool,
    wanted: f32,
) -> (bool, bool, f32) {
    if preview && sidebar && width < rail + list_min + 250. {
        sidebar = false;
    }
    if preview && width < 566. {
        preview = false;
    }
    let pane = wanted.min((width - if sidebar { rail } else { 0. } - list_min - 10.).max(240.));
    (sidebar, preview, pane)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ViewMode {
    Search,
    Directory,
    Usage,
}
/// 归档虚拟目录上下文：当前物理压缩包 + 归档内路径（"" = 根）+ 已加载条目表。
#[derive(Clone)]
pub(super) struct ArchiveCtx {
    pub archive_path: PathBuf,
    pub inner: String,
    pub listing: Arc<findx2_archive::ArchiveListing>,
}
/// 慢盘/网络盘流式列举跨线程消息（UI 任务轮询接收）。
enum DirectoryStreamMsg {
    Batch { rows: Vec<SearchHitDto>, total: usize },
    Done { path: PathBuf, rows: Vec<SearchHitDto>, truncated: bool },
    Error(String),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Route {
    mode: ViewMode,
    path: PathBuf,
    pub(in crate::ui) selected: Option<String>,
    /// Some(inner) = 该路由位于归档内（path 为压缩包物理路径，selected 为合成路径）。
    archive_inner: Option<String>,
}
#[derive(Clone, Default)]
pub(super) struct History {
    back: Vec<Route>,
    forward: Vec<Route>,
}
impl History {
    pub(super) fn push(&mut self, r: Route) {
        if self.back.last() != Some(&r) {
            self.back.push(r);
            if self.back.len() > 128 {
                self.back.remove(0);
            }
        }
        self.forward.clear();
    }
    fn travel(&mut self, current: Route, forward: bool) -> Option<Route> {
        if forward {
            let next = self.forward.pop()?;
            self.back.push(current);
            Some(next)
        } else {
            let previous = self.back.pop()?;
            self.forward.push(current);
            Some(previous)
        }
    }
}
pub(super) fn display_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    if let Some(s) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", s)
    } else {
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
    }
}
/// 侧栏/树里给卷根用的短标签：WSL 伪卷不显示完整 UNC。
/// `\\wsl.localhost\Ubuntu` -> `WSL\Ubuntu`；其它盘符原样。
pub(super) fn friendly_root_label(path: &str) -> String {
    let trimmed = path.trim_end_matches(['\\', '/']);
    for prefix in ["\\\\wsl.localhost\\", "\\\\wsl$\\"] {
        if trimmed.len() >= prefix.len()
            && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix)
        {
            let name = &trimmed[prefix.len()..];
            if !name.is_empty() {
                return format!("WSL\\{name}");
            }
        }
    }
    path.to_string()
}

/// 是否是 WSL 伪卷 UNC 根（`\\wsl.localhost\<发行版>` / `\\wsl$\<发行版>`）。
pub(super) fn is_wsl_root(path: &str) -> bool {
    let trimmed = path.trim_end_matches(['\\', '/']);
    ["\\\\wsl.localhost\\", "\\\\wsl$\\"].iter().any(|prefix| {
        trimmed.len() >= prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix)
    })
}

pub(super) fn key(p: &Path) -> String {
    display_path(p)
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}
/// Home ("此电脑") overview scope: a virtual location above all volumes.
/// It is never sent to the engine; navigation branches to load_home_overview.
pub(crate) const HOME_PATH: &str = "findx-home";
pub(crate) const HOME_LABEL: &str = "此电脑";
pub(crate) fn is_home_path(p: &Path) -> bool {
    key(p) == HOME_PATH
}
pub(crate) fn home_display_name(p: &Path) -> String {
    if is_home_path(p) {
        HOME_LABEL.into()
    } else {
        p.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| display_path(p))
    }
}
fn root_hit(path: &Path) -> SearchHitDto {
    SearchHitDto {
        entry_idx: 0,
        name: path
            .file_name()
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| display_path(path)),
        path: display_path(path),
        size: 0,

        mtime: 0,
        is_directory: true,
        name_highlight: vec![],
        snippet: String::new(), pinyin_hit: false, snippet_window: 0, snippet_total: 0,
        ..Default::default()
    }
}

/// 路径是否指向或位于一个真实存在的压缩包：返回 (压缩包物理路径, 归档内路径)。
/// 支持 `C:\dl\a.zip` 与合成路径 `C:\dl\a.zip\dir\file.txt`；普通目录/不存在的路径返回 None。
pub(super) fn split_archive_location(path: &Path) -> Option<(PathBuf, String)> {
    if !path.is_absolute() {
        return None;
    }
    let components: Vec<_> = path.components().collect();
    let mut prefix = PathBuf::new();
    for (i, comp) in components.iter().enumerate() {
        prefix.push(comp.as_os_str());
        if !prefix.is_file() {
            continue;
        }
        let Some(name) = prefix.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !findx2_archive::is_archive_name(name) {
            continue;
        }
        let rest: Vec<String> = components[i + 1..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        return Some((prefix, crate::archive_tree::normalize(&rest.join("/"))));
    }
    None
}

#[derive(Clone)]
pub(super) struct PageContext {
    pub(in crate::ui) location: PathBuf,
    pub(in crate::ui) table: Entity<TableState<BrowserTable>>,
    pub(in crate::ui) rows: Vec<SearchHitDto>,
    pub(super) all_rows: Arc<Vec<SearchHitDto>>,
    pub(in crate::ui) selected_rows: std::collections::BTreeSet<usize>,
    pub(in crate::ui) selected: Option<usize>,
    history: History,
    status: String,
    filter: String,
    filter_recursive: bool,
    needs_load: bool,
    preview_force: Option<ForceState>,
    /// 侧栏标签「新标签页平铺」：Some(tag_id) 时本页是虚拟平铺，不走真实目录读取。
    pub(super) tag_flat_id: Option<String>,
    /// 归档虚拟目录：Some 时 location 为压缩包物理路径，rows 为该 inner 子目录的合成行。
    pub(super) archive: Option<ArchiveCtx>,
}

/// Directory list ordering: folders always group first (Explorer-style),
/// the key comparison follows the requested column and direction.
/// 排序键在比较前一次性构造（`sort_by_cached_key`）：小写名等派生字符串
/// 每行只算一次，比较阶段零分配（10 万项从 ~170 万次分配降到 0）。
pub(super) fn sort_directory_rows(rows: &mut [SearchHitDto], col: usize, descending: bool) {
    use std::cmp::Reverse;
    match (col, descending) {
        (1, false) => rows.sort_by_cached_key(|r| (!r.is_directory, r.size, r.name.to_lowercase())),
        (1, true) => {
            rows.sort_by_cached_key(|r| (!r.is_directory, Reverse(r.size), r.name.to_lowercase()))
        }
        (2, false) => {
            rows.sort_by_cached_key(|r| (!r.is_directory, sort_type_key(r), r.name.to_lowercase()))
        }
        (2, true) => rows.sort_by_cached_key(|r| {
            (
                !r.is_directory,
                Reverse(sort_type_key(r)),
                r.name.to_lowercase(),
            )
        }),
        (3, false) => {
            rows.sort_by_cached_key(|r| (!r.is_directory, r.mtime, r.name.to_lowercase()))
        }
        (3, true) => {
            rows.sort_by_cached_key(|r| (!r.is_directory, Reverse(r.mtime), r.name.to_lowercase()))
        }
        (_, false) => rows.sort_by_cached_key(|r| (!r.is_directory, r.name.to_lowercase())),
        (_, true) => {
            rows.sort_by_cached_key(|r| (!r.is_directory, Reverse(r.name.to_lowercase())))
        }
    }
}
/// 属性列排序键：缺失值永远最后（与升降序无关）；数字优先；其余按小写文本。
/// `descending` 只反转"有值"项之间的顺序。
#[derive(Clone, PartialEq)]
enum PropSortKey {
    Missing,
    Number(f64),
    Text(String),
}
impl Eq for PropSortKey {}
impl PartialOrd for PropSortKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for PropSortKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Self::Missing, Self::Missing) => Ordering::Equal,
            (Self::Missing, _) => Ordering::Greater,
            (_, Self::Missing) => Ordering::Less,
            (Self::Number(a), Self::Number(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
            (Self::Number(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Number(_)) => Ordering::Greater,
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
        }
    }
}
fn prop_sort_key(value: Option<&str>) -> PropSortKey {
    let Some(text) = value.map(str::trim).filter(|t| !t.is_empty()) else {
        return PropSortKey::Missing;
    };
    match crate::property_columns::numeric_sort_value(text) {
        Some(n) => PropSortKey::Number(n),
        None => PropSortKey::Text(text.to_lowercase()),
    }
}
/// 属性列排序：文件夹仍在前；有值的按属性值比较（数字优先），
/// 没有值的行无论升降序都排在最后。
pub(in crate::ui) fn sort_directory_rows_property(
    rows: &mut [SearchHitDto],
    values: &std::collections::HashMap<String, String>,
    descending: bool,
) {
    use std::cmp::Ordering;
    rows.sort_by_cached_key(|r| {
        let key = prop_sort_key(values.get(&r.path).map(String::as_str));
        // 缺失位单独置后（升降序都不影响）；有值项的方向由 PropSortKeyOrd 处理。
        let missing = matches!(key, PropSortKey::Missing);
        let lower = r.name.to_lowercase();
        (
            !r.is_directory,
            missing,
            PropSortKeyOrd { key, descending },
            lower,
        )
    });
    let _ = Ordering::Equal;
}
#[derive(Clone, PartialEq)]
struct PropSortKeyOrd {
    key: PropSortKey,
    descending: bool,
}
impl Eq for PropSortKeyOrd {}
impl PartialOrd for PropSortKeyOrd {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for PropSortKeyOrd {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if self.descending {
            other.key.cmp(&self.key)
        } else {
            self.key.cmp(&other.key)
        }
    }
}

/// 多列排序字段。属性列按 id 记忆：勾选/取消属性列后排序规格不失效。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) enum SortField {
    Name,
    Size,
    Type,
    Mtime,
    Prop(String),
}

/// 一条排序键。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) struct SortTerm {
    pub field: SortField,
    pub descending: bool,
}

/// 最多同时生效的排序键数。
pub(in crate::ui) const MAX_SORT_KEYS: usize = 3;

/// 表头点击后的排序规格更新（纯逻辑，便于单测）：
/// - 不按 Shift：仅有一个键且点的就是它时循环 升序 → 降序 → 清空；
///   否则（点了别的列 / 多键状态）重置为该列单键升序。
/// - 按住 Shift：已有该键则翻转方向；没有则追加为次要键；已满 3 键则替换最后一个次要键。
pub(in crate::ui) fn update_sort_spec(spec: &mut Vec<SortTerm>, field: SortField, shift: bool) {
    if shift {
        if let Some(pos) = spec.iter().position(|t| t.field == field) {
            spec[pos].descending = !spec[pos].descending;
        } else if spec.len() < MAX_SORT_KEYS {
            spec.push(SortTerm {
                field,
                descending: false,
            });
        } else if let Some(last) = spec.last_mut() {
            *last = SortTerm {
                field,
                descending: false,
            };
        }
        return;
    }
    if spec.len() == 1 && spec[0].field == field {
        if spec[0].descending {
            spec.clear();
        } else {
            spec[0].descending = true;
        }
        return;
    }
    *spec = vec![SortTerm {
        field,
        descending: false,
    }];
}

#[derive(Clone, PartialEq, Eq)]
enum SortAtom {
    Name(String),
    Size(u64),
    Type(String),
    Mtime(u64),
    Prop(PropSortKey),
    /// 属性列缺值：无论升降序永远排最后。
    PropMissing,
}
impl Ord for SortAtom {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Self::PropMissing, Self::PropMissing) => Ordering::Equal,
            (Self::PropMissing, _) => Ordering::Greater,
            (_, Self::PropMissing) => Ordering::Less,
            (Self::Name(a), Self::Name(b)) => a.cmp(b),
            (Self::Size(a), Self::Size(b)) => a.cmp(b),
            (Self::Type(a), Self::Type(b)) => a.cmp(b),
            (Self::Mtime(a), Self::Mtime(b)) => a.cmp(b),
            (Self::Prop(a), Self::Prop(b)) => a.cmp(b),
            // 同一位置的键在所有行上类型一致，不会走到这里。
            _ => Ordering::Equal,
        }
    }
}
impl PartialOrd for SortAtom {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DirectedAtom {
    atom: SortAtom,
    descending: bool,
}
impl Ord for DirectedAtom {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        if matches!(self.atom, SortAtom::PropMissing) {
            return match other.atom {
                SortAtom::PropMissing => Ordering::Equal,
                _ => Ordering::Greater,
            };
        }
        if matches!(other.atom, SortAtom::PropMissing) {
            return Ordering::Less;
        }
        let base = self.atom.cmp(&other.atom);
        if self.descending { base.reverse() } else { base }
    }
}
impl PartialOrd for DirectedAtom {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// 多列排序：目录永远在最前；各键按各自方向比较（属性列缺值永远垫后）；
/// 所有键都相同时按名称升序兜底，保证全序稳定。
/// `prop_value(term_ix, path)` 取该行在对应属性键上的已读值。
pub(in crate::ui) fn sort_directory_rows_multi<F>(
    rows: &mut [SearchHitDto],
    terms: &[SortTerm],
    prop_value: F,
) where
    F: Fn(usize, &str) -> Option<String>,
{
    rows.sort_by_cached_key(|r| {
        let mut atoms: Vec<DirectedAtom> = Vec::with_capacity(terms.len());
        for (i, term) in terms.iter().enumerate() {
            let atom = match &term.field {
                SortField::Name => SortAtom::Name(r.name.to_lowercase()),
                SortField::Size => SortAtom::Size(r.size),
                SortField::Type => SortAtom::Type(sort_type_key(r)),
                SortField::Mtime => SortAtom::Mtime(r.mtime),
                SortField::Prop(_) => {
                    let key = prop_sort_key(prop_value(i, &r.path).as_deref());
                    if matches!(key, PropSortKey::Missing) {
                        SortAtom::PropMissing
                    } else {
                        SortAtom::Prop(key)
                    }
                }
            };
            atoms.push(DirectedAtom {
                atom,
                descending: term.descending,
            });
        }
        (!r.is_directory, atoms, r.name.to_lowercase())
    });
}

fn sort_type_key(hit: &SearchHitDto) -> String {
    if hit.is_directory {
        String::new()
    } else {
        std::path::Path::new(&hit.name)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
    }
}
fn fit_columns(
    mut widths: [f32; 4],
    minimum: [f32; 4],
    flex: [usize; 2],
    available: f32,
) -> [f32; 4] {
    for i in 0..4 {
        widths[i] = if widths[i].is_finite() {
            widths[i].clamp(minimum[i], 1600.)
        } else {
            minimum[i]
        };
    }
    for group in [
        flex,
        [0, 1, 2, 3]
            .into_iter()
            .filter(|i| !flex.contains(i))
            .collect::<Vec<_>>()
            .try_into()
            .unwrap_or([2, 3]),
    ] {
        let deficit = (widths.iter().sum::<f32>() - available).max(0.);
        let capacity = group.iter().map(|&i| widths[i] - minimum[i]).sum::<f32>();
        if capacity > 0. {
            let amount = deficit.min(capacity);
            for i in group {
                widths[i] -= amount * (widths[i] - minimum[i]) / capacity;
            }
        }
    }
    let spare = (available - widths.iter().sum::<f32>()).max(0.);
    widths[flex[0]] += (1600. - widths[flex[0]]).max(0.).min(spare);
    widths.map(|v| (v * 2.).floor() / 2.)
}

pub(super) fn preview_stamp(path: &str, size: u64, mtime: u64) -> (String, u64, u64) {
    let seconds = if mtime > 100_000_000_000_000 {
        mtime.saturating_sub(116_444_736_000_000_000) / 10_000_000
    } else {
        mtime
    };
    (key(Path::new(path)), size, seconds)
}

pub(super) struct Workspace {
    resume_restored: bool,
    pub(super) show_hidden: bool,
    locations: Vec<(&'static str, &'static str, PathBuf)>,
    sidebar_source: Option<(&'static str, String)>,
    pub(super) collapsed_groups: std::collections::HashSet<&'static str>,
    /// Explorer-style folder tree: expanded keys, loaded children, in-flight loads.
    tree_expanded: HashMap<String, PathBuf>,
    tree_children: HashMap<String, Vec<(String, PathBuf)>>,
    tree_loading: std::collections::HashSet<String>,
    tree_generation: u64,
    tree_cancel: Arc<AtomicBool>,
    pub(super) mode: ViewMode,
    pub(super) tabs: Vec<PageContext>,
    active_tab: usize,
    usage_page: Option<PageContext>,
    search_preview: Option<ForceState>,
    pub(super) filter_input: Entity<InputState>,
    /// Directory filter starts as a single icon; this is only meaningful in
    /// directory mode (search mode owns a separate always-visible input).
    pub(super) filter_expanded: bool,
    /// Bumped on every expand/collapse so the width animation restarts with
    /// the new direction. 0 means "settled initial state": no entrance
    /// animation on first render.
    filter_anim_epoch: u64,
    pub(super) filter_text: String,
    pub(super) filter_recursive: bool,
    /// Recursive enumeration cache for search-recursive filtering:
    /// (location key, show_hidden, rows). Flat listing stays in all_rows.
    recursive_rows: Option<(String, bool, Arc<Vec<SearchHitDto>>)>,
    pub(super) filter_generation: u64,
    pub(super) filter_cancel: Arc<AtomicBool>,
    pub(super) all_rows: Arc<Vec<SearchHitDto>>,
    pub(super) editing_path: bool,
    path_edit: crate::navigation::AddressEdit,
    path_error: Option<String>,
    path_status_before_edit: Option<String>,
    path_ime_enter: bool,
    path_ime_escape: bool,
    address_focus: FocusHandle,
    pub(super) address_menu: Option<Entity<gpui_kit::component::menu::PopupMenu>>,
    pub(super) address_menu_header: Option<String>,
    pub(super) address_menu_position: Point<Pixels>,
    address_menu_subscription: Option<Subscription>,
    pub(super) address_menu_token: Option<crate::preview_visibility::MenuToken>,
    address_menu_generation: u64,
    address_menu_cancel: Arc<AtomicBool>,
    /// Anchored "最近使用" toolbar popup. Same deferred/focus-token lifecycle
    /// as the address menu, but it lists paths instead of directory children.
    pub(super) recent_menu: Option<Entity<gpui_kit::component::menu::PopupMenu>>,
    pub(super) recent_menu_position: Point<Pixels>,
    recent_menu_subscription: Option<Subscription>,
    pub(super) recent_menu_token: Option<crate::preview_visibility::MenuToken>,
    usage_facts_open: bool,
    tab_scroll: ScrollHandle,
    address_width: std::rc::Rc<std::cell::Cell<f32>>,
    pub(super) show_actions: bool,
    pub(super) path: Entity<InputState>,
    pub(super) status: String,
    pub(in crate::ui) location: PathBuf,
    pub(in crate::ui) table: Entity<TableState<BrowserTable>>,
    pub(in crate::ui) rows: Vec<SearchHitDto>,
    pub(in crate::ui) selected_rows: std::collections::BTreeSet<usize>,
    pub(in crate::ui) selected: Option<usize>,
    /// Directory presentation: details list vs icon tiles. Workspace-level
    /// (not per tab); persisted in prefs.
    pub(super) browser_view: crate::prefs::BrowserViewMode,
    /// Sticky list sorting: 多列排序规格（最多 3 键）。空 = 自然顺序
    /// (folders first, name ascending). Re-applied after every listing/filter.
    pub(in crate::ui) sort_spec: Vec<SortTerm>,
    pub(super) pending_hit: Option<SearchHitDto>,
    reveal_focus: Option<String>,
    pub(super) history: History,
    pub(in crate::ui) cache: HashMap<String, (Vec<SearchHitDto>, bool)>,
    pub(super) list_generation: u64,
    /// 属性列异步读取状态（状态栏「已读取 N/M」）。
    pub(super) prop_pending: bool,
    pub(super) prop_loaded: usize,
    pub(super) prop_total: usize,
    /// Bumped on every ViewMode change; drives the page-enter slide.
    /// (Same generation-counter pattern as `list_generation`.)
    pub(in crate::ui) page_epoch: u64,
    rows_epoch: Option<(u64, u64)>,
    pub(super) list_cancel: Arc<AtomicBool>,
    /// 目录监听：本机打开的目录有外部变更时，经 150 ms 去抖后刷新当前目录。
    watch: crate::watcher::WatchHub,
    /// 列举进行中收到目录变更：列举完成后补一次刷新。
    pub(super) watch_dirty: bool,
    pub(super) listing: bool,
    /// 侧栏标签「新标签页平铺」镜像：与当前活动 PageContext.tag_flat_id 同步。
    pub(super) tag_flat_id: Option<String>,
    /// 归档虚拟目录上下文镜像（与当前活动 PageContext.archive 同步）。
    pub(super) archive: Option<ArchiveCtx>,
    /// Cancel token for the background indexed-size fill of the browser.
    pub(super) size_fill_cancel: Arc<AtomicBool>,
    /// Hover/selection prefetch: an LRU of warmed paths plus the single
    /// in-flight prefetch cancel. Hover fires immediately.
    pub(super) prefetch_done: std::collections::VecDeque<String>,
    pub(super) prefetch_cancel: Arc<AtomicBool>,
    pub(super) window: AnyWindowHandle,
    pub(super) usage_depth: usize,
    usage_depth_pending: bool,
    usage_loaded_depth: usize,
    usage_more_depth: bool,
    usage_blocked_paths: std::collections::HashSet<String>,
    usage_scene_blocked_paths: std::collections::HashSet<String>,
    usage_scene_loaded_depth: usize,
    usage_scene_more_depth: bool,
    usage_volume: crate::usage_volume::State,
    pub(super) usage_page_cache: Arc<std::sync::Mutex<crate::indexed_depth::PageCache>>,
    pub(super) inspector: crate::usage_inspector::State,
    inspector_pin: Option<(crate::usage_inspector::Source,crate::disk_usage::Node)>,
    side_buttons: [bool;2],
    pub(super) engine_usage: bool,
    pub(super) engine_busy: bool,
    pub(super) engine_cancel: Arc<AtomicBool>,
    engine_checked: bool,
    engine_next: Option<u32>,
    pub(super) engine_generation: Option<(u64, u64)>,
    engine_tick: u8,
    usage_memory_profile: usize,
    scan: Option<Arc<Scan>>,
    usage_scene: Option<Arc<crate::usage_view::Scene>>,
    usage_scene_scan: Option<Arc<Scan>>,
    usage_scene_selected: Option<usize>,
    usage_scene_next: Option<u32>,
    usage_preview: std::cell::RefCell<crate::disktree::scan_preview::Motion>,
    usage_fixture_seen: usize,
    active_scan_root: Option<PathBuf>,
    usage_scene_key: Option<crate::usage_view::SceneKey>,
    usage_scene_generation: u64,
    usage_layout_inflight: bool,
    usage_pending_from: Option<PathBuf>,
    pub(super) usage_pending_direction:i8,
    pub(super) usage_pending_history:Option<History>,
    usage_tree_revision: usize,
    usage_camera: crate::usage_view::Camera,
    usage_bounds: std::rc::Rc<std::cell::Cell<Bounds<Pixels>>>,
    usage_map_focus: FocusHandle,
    usage_transition: Option<usage_ui::Transition>,
    usage_frame: std::rc::Rc<
        std::cell::RefCell<
            Vec<(
                crate::usage_view::TileKey,
                crate::usage_view::Rect,
                Option<crate::usage_view::Rect>,
            )>,
        >,
    >,
    usage_hover: Option<crate::usage_view::TileKey>,
    usage_wheel_gate: crate::usage_view::WheelGate,
    scan_lookup: HashMap<String, usize>,
    scan_generation: u64,
    scan_cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
    pub(in crate::ui) scanning: bool,
    pub(in crate::ui) scan_stale: bool,
    usage_focus: Option<String>,
    pub(super) suspend_preview: bool,
    scan_status: String,
    pub(super) operation: Option<FileAction>,
    source: Option<SearchHitDto>,
    source_identity: Option<crate::file_identity::FileStamp>,
    target: Entity<InputState>,
    confirmed: bool,
    pub(in crate::ui) op_busy: bool,
    op_cancel: Arc<AtomicBool>,
    op_hint: String,
    _tick: Option<Task<()>>,
}
impl Workspace {
    pub(super) fn new(widths: [f32; 4], window: &mut Window, cx: &mut Context<MainWindow>) -> Self {
        let widths = std::array::from_fn(|i| {
            if widths[i].is_finite() {
                widths[i].clamp(BROWSER_MIN_WIDTHS[i], 1600.)
            } else {
                super::super::browser_table::DEFAULT_WIDTHS[i]
            }
        });
        let location = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("C:\\"));
        let path = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("目录路径（Ctrl+L）")
                .default_value(display_path(&location))
        });
        let filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("在当前目录中搜索"));
        let target =
            cx.new(|cx| InputState::new(window, cx).placeholder("完整目标路径 / 新文件名"));
        let owner = cx.weak_entity();
        let table = cx.new(|cx| {
            TableState::new(
                BrowserTable {
                    owner: owner.clone(),
                    hits: vec![],
                    cut: Default::default(),
                    tags: Default::default(),
                    props: Vec::new(),
                    prop_widths: Vec::new(),
                    prop_values: Default::default(),
                    compare_marks: Default::default(),
                    widths,
                    more: false,
                    allocated: false,
                },
                window,
                cx,
            )
            .col_movable(false)
            .col_resizable(true)
            .row_selectable(true)
            .col_selectable(false)
        });
        let mut this = Self {
            resume_restored: false,
            show_hidden: false,
            locations: Vec::new(),
            sidebar_source: None,
            collapsed_groups: Default::default(),
            tree_expanded: Default::default(),
            tree_children: Default::default(),
            tree_loading: Default::default(),
            tree_generation: 0,
            tree_cancel: Arc::new(AtomicBool::new(false)),
            mode: ViewMode::Search,
            tabs: vec![],
            active_tab: 0,
            usage_page: None,
            search_preview: None,
            filter_input,
            filter_expanded: false,
            filter_anim_epoch: 0,
            filter_text: String::new(),
            filter_recursive: false,
            recursive_rows: None,
            filter_generation: 0,
            filter_cancel: Arc::new(AtomicBool::new(false)),
            all_rows: Arc::new(vec![]),
            editing_path: false,
            path_edit: Default::default(),
            path_error: None,
            path_status_before_edit: None,
            path_ime_enter: false,
            path_ime_escape: false,
            address_focus: cx.focus_handle(),
            address_menu: None,
            address_menu_header: None,
            address_menu_position: point(px(0.), px(0.)),
            address_menu_subscription: None,
            address_menu_token: None,
            address_menu_generation: 0,
            address_menu_cancel: Arc::new(AtomicBool::new(false)),
            recent_menu: None,
            recent_menu_position: point(px(0.), px(0.)),
            recent_menu_subscription: None,
            recent_menu_token: None,
            usage_facts_open: false,
            tab_scroll: ScrollHandle::new(),
            address_width: Default::default(),
            show_actions: false,
            path,
            status: "选择位置后浏览".into(),
            location,
            table,
            rows: vec![],
            selected_rows: Default::default(),
            selected: None,
            browser_view: crate::prefs::BrowserViewMode::List,
            sort_spec: Vec::new(),
            pending_hit: None,
            reveal_focus: None,
            history: History::default(),
            cache: HashMap::new(),
            list_generation: 0,
        page_epoch: 0,
            prop_pending: false,
            prop_loaded: 0,
            prop_total: 0,
            rows_epoch: None,
            list_cancel: Arc::new(AtomicBool::new(false)),
            watch: crate::watcher::WatchHub::new(),
            watch_dirty: false,
            size_fill_cancel: Arc::new(AtomicBool::new(false)),
            prefetch_done: std::collections::VecDeque::new(),
            prefetch_cancel: Arc::new(AtomicBool::new(false)),
            listing: false,
            tag_flat_id: None,
            archive: None,
            window: window.window_handle(),
            usage_depth: 3,
            usage_depth_pending: false,
            usage_loaded_depth: 1,
            usage_more_depth: true,
            usage_blocked_paths: Default::default(),
            usage_scene_blocked_paths: Default::default(),
            usage_scene_loaded_depth: 1,
            usage_scene_more_depth: true,
            usage_volume: Default::default(),
            usage_page_cache: Arc::new(std::sync::Mutex::new(crate::indexed_depth::PageCache::default())),
            inspector: crate::usage_inspector::State::default(),
            inspector_pin: None,
            side_buttons: [false;2],
            engine_usage: true,
            engine_busy: false,
            engine_cancel: Arc::new(AtomicBool::new(false)),
            engine_checked: false,
            engine_next: None,
            engine_generation: None,
            engine_tick: 0,
            usage_memory_profile: 0,
            scan: None,
            usage_scene: None,
            usage_scene_scan: None,
            usage_scene_selected: None,
            usage_scene_next: None,
            usage_preview: Default::default(),
            usage_fixture_seen: 0,
            active_scan_root: None,
            usage_scene_key: None,
            usage_scene_generation: 0,
            usage_layout_inflight: false,
            usage_pending_from: None,
            usage_pending_direction:0,
            usage_pending_history:None,
            usage_tree_revision: 1,
            usage_camera: Default::default(),
            usage_bounds: Default::default(),
            usage_map_focus: cx.focus_handle(),
            usage_transition: None,
            usage_frame: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            usage_hover: None,
            usage_wheel_gate: crate::usage_view::WheelGate::default(),
            scan_lookup: HashMap::new(),
            scan_generation: 0,
            scan_cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(Progress::default()),
            scanning: false,
            scan_stale: false,
            usage_focus: None,
            suspend_preview: false,
            scan_status: "尚未扫描；不会把搜索结果当作全盘统计".into(),
            operation: None,
            source: None,
            source_identity: None,
            target,
            confirmed: false,
            op_busy: false,
            op_cancel: Arc::new(AtomicBool::new(false)),
            op_hint: String::new(),
            _tick: None,
        };
        let initial = this.snapshot(Some(ForceState::Hide), true);
        this.tabs.push(initial.clone());
        let mut usage = initial;
        usage.table = cx.new(|cx| {
            TableState::new(
                BrowserTable {
                    owner: owner.clone(),
                    hits: vec![],
                    cut: Default::default(),
                    tags: Default::default(),
                    props: Vec::new(),
                    prop_widths: Vec::new(),
                    prop_values: Default::default(),
                    compare_marks: Default::default(),
                    widths,
                    more: false,
                    allocated: true,
                },
                window,
                cx,
            )
            .col_movable(false)
            .col_resizable(true)
            .row_selectable(true)
            .col_selectable(false)
        });
        this.usage_page = Some(usage);
        this
    }

    fn snapshot(&self, preview_force: Option<ForceState>, needs_load: bool) -> PageContext {
        PageContext {
            location: self.location.clone(),
            table: self.table.clone(),
            rows: self.rows.clone(),
            all_rows: self.all_rows.clone(),
            selected_rows: self.selected_rows.clone(),
            selected: self.selected,
            history: self.history.clone(),
            status: self.status.clone(),
            filter: self.filter_text.clone(),
            filter_recursive: self.filter_recursive,
            needs_load,
            tag_flat_id: self.tag_flat_id.clone(),
            archive: self.archive.clone(),
            preview_force,
        }
    }
}
impl Drop for Workspace {
    fn drop(&mut self) {
        self.list_cancel.store(true, Ordering::Release);
        self.scan_cancel.store(true, Ordering::Release);
        self.op_cancel.store(true, Ordering::Release);
        self.tree_cancel.store(true, Ordering::Release);
    }
}

impl MainWindow {
    pub(super) fn init_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let locations = cx
                .background_spawn(async { browser::standard_locations() })
                .await;
            this.update(cx, |this, cx| {
                this.workspace.locations = locations;
                cx.notify();
            })
            .ok();
        })
        .detach();

        self.subscribe_workspace_table(self.workspace.table.clone(), cx);
        self.start_dir_watch_task(cx);
        self.sync_dir_watch();
        let filter = self.workspace.filter_input.clone();
        self._subscriptions.push(cx.subscribe_in(
            &filter,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) && this.workspace.mode == ViewMode::Directory
                {
                    let composing = this
                        .workspace
                        .filter_input
                        .update(cx, |i, cx| i.marked_text_range(window, cx).is_some());
                    this.directory_filter_changed(composing, cx);
                }
            },
        ));
        let filter_focus = filter.read(cx).focus_handle(cx);
        let watched_focus = filter_focus.clone();
        self._subscriptions.push(cx.on_focus_out(
            &filter_focus,
            window,
            move |this, _, window, cx| {
                let filter_focus = watched_focus.clone();
                cx.defer_in(window, move |this, window, cx| {
                    if this.workspace.mode == ViewMode::Directory
                        && this.workspace.filter_expanded
                        && this.workspace.filter_input.read(cx).value().is_empty()
                        && !filter_focus.contains_focused(window, cx)
                    {
                        this.collapse_directory_filter(cx);
                    }
                });
            },
        ));
        let target = self.workspace.target.clone();
        self._subscriptions
            .push(cx.subscribe(&target, |this, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.workspace.confirmed = false;
                    cx.notify();
                }
            }));
        let path = self.workspace.path.clone();
        self._subscriptions.push(cx.subscribe_in(
            &path,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } if this.workspace.editing_path => {
                    if !std::mem::take(&mut this.workspace.path_ime_enter) {
                        this.submit_path_edit(window, cx);
                    }
                }
                InputEvent::Change if this.workspace.editing_path => {
                    this.workspace.path_edit.change();
                    this.workspace.path_error = None;
                    cx.notify();
                }
                _ => {}
            },
        ));
        let address_focus = self.workspace.address_focus.clone();
        self._subscriptions.push(
            cx.on_focus_out(&address_focus, window, |this, _, window, cx| {
                if this.workspace.editing_path {
                    cx.defer_in(window, |this, window, cx| {
                        if this.workspace.editing_path
                            && !this.workspace.address_focus.contains_focused(window, cx)
                            && !this.workspace.path.read(cx).has_selection_focus(window, cx)
                        {
                            this.cancel_path_edit(cx);
                        }
                    });
                }
            }),
        );
        self._subscriptions
            .push(cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() {
                    this.cancel_path_edit(cx);
                    this.dismiss_address_menu(cx);
                }
            }));
        self.workspace._tick = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        this.persist_workspace_resume(cx);
                        if this.workspace.scanning {
                            cx.notify();
                        }
                        #[cfg(debug_assertions)]
                        this.usage_fixture_commands(cx);
                        this.workspace.engine_tick = this.workspace.engine_tick.wrapping_add(1);
                        if this.workspace.engine_tick % 8 == 0 {this.refresh_usage_volume(cx);}
                        if this.workspace.engine_tick % 8 == 0
                            && this.workspace.mode == ViewMode::Usage
                            && this.workspace.engine_usage
                            && this.workspace.engine_checked
                            && !this.workspace.engine_busy
                        {
                            this.load_engine_usage(false, cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }
    /// Ctrl+F / palette / icon click: expand the collapsed field, then focus
    /// it. The epoch bump restarts the width animation on a fresh id.
    pub(super) fn focus_directory_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.mode == ViewMode::Directory && !self.workspace.filter_expanded {
            self.workspace.filter_expanded = true;
            self.workspace.filter_anim_epoch = self.workspace.filter_anim_epoch.wrapping_add(1);
            cx.notify();
        }
        // Defer so the input is laid out before we steal focus; a second
        // focus on an already-focused input is harmless.
        cx.defer_in(window, |this, window, cx| {
            if this.workspace.mode != ViewMode::Directory || !this.workspace.filter_expanded {
                return;
            }
            this.workspace
                .filter_input
                .update(cx, |input, cx| input.focus(window, cx));
        });
    }
    /// Collapse the directory filter. With text present this only blurs when
    /// called from an explicit dismiss; empty-text callers get a full collapse.
    pub(super) fn collapse_directory_filter(&mut self, cx: &mut Context<Self>) {
        if !self.workspace.filter_expanded {
            return;
        }
        let has_text = !self.workspace.filter_input.read(cx).value().is_empty();
        if has_text {
            return;
        }
        self.workspace.filter_expanded = false;
        self.workspace.filter_anim_epoch = self.workspace.filter_anim_epoch.wrapping_add(1);
        self.typeahead.cancel();
        self.typeahead_suggest = None;
        cx.notify();
    }

    /// Explicit user dismiss (Esc / icon toggle). Clears the query, restores
    /// the full directory listing, and collapses the field.
    pub(super) fn dismiss_directory_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.workspace.filter_expanded {
            return;
        }
        self.workspace.filter_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.workspace.filter_text.clear();
        self.workspace.filter_cancel.store(true, Ordering::Release);
        self.workspace.filter_generation = self.workspace.filter_generation.wrapping_add(1);
        self.workspace.filter_expanded = false;
        self.workspace.filter_anim_epoch = self.workspace.filter_anim_epoch.wrapping_add(1);
        self.typeahead.cancel();
        self.typeahead_suggest = None;
        if self.workspace.mode == ViewMode::Directory && !self.workspace.listing {
            let focus = self.active_workspace_hit().map(|h| h.path);
            if self.tag_ui.sidebar_filter.is_some() {
                self.schedule_directory_filter(focus, cx);
            } else {
                let allocated = self.workspace.table.read(cx).delegate().allocated;
                let rows = self.workspace.all_rows.as_ref().clone();
                self.apply_workspace_rows(rows, focus, allocated, cx);
            }
        } else {
            cx.notify();
        }
        self.focus_workspace_table(window, cx);
    }

    pub(super) fn fit_active_columns(&self, available: f32, cx: &mut Context<Self>) {
        let prefs = &self.session.read(cx).prefs;
        if self.workspace.mode == ViewMode::Search && prefs.search_fit_columns {
            let natural = prefs.column_widths.unwrap_or(DEFAULT_WIDTHS);
            let desired = fit_columns(natural, MIN_WIDTHS, [0, 1], available - 4.);
            if self.table.read(cx).delegate().widths != desired {
                self.table.update(cx, |table, cx| {
                    table.delegate_mut().widths = desired;
                    table.refresh(cx);
                });
            }
        } else if self.workspace.mode == ViewMode::Directory && prefs.browser_fit_columns {
            let natural = prefs
                .browser_column_widths
                .map(|w| {
                    super::super::browser_table::migrate_widths(w, prefs.browser_column_schema)
                })
                .unwrap_or(super::super::browser_table::DEFAULT_WIDTHS);
            let desired = fit_columns(natural, BROWSER_MIN_WIDTHS, [0, 2], available - 4.);
            if self.workspace.table.read(cx).delegate().widths != desired {
                self.workspace.table.update(cx, |table, cx| {
                    table.delegate_mut().widths = desired;
                    table.refresh(cx);
                });
            }
        }
    }

    fn subscribe_workspace_table(
        &mut self,
        table: Entity<TableState<BrowserTable>>,
        cx: &mut Context<Self>,
    ) {
        self._subscriptions
            .push(cx.subscribe(&table, |this, table, ev: &TableEvent, cx| {
                if table.entity_id() != this.workspace.table.entity_id() {
                    return;
                }
                match ev {
                    TableEvent::SelectRow(ix) => this.table_selected_event(false, *ix, cx),
                    TableEvent::DoubleClickedRow(ix) => {
                        this.workspace_select(*ix, cx);
                        this.workspace_enter(cx);
                    }
                    TableEvent::ColumnWidthsChanged(w) => {
                        let prop_count = this
                            .workspace
                            .table
                            .read(cx)
                            .delegate()
                            .props
                            .len();
                        if w.len() != 4 + prop_count {
                            return;
                        }
                        let widths = std::array::from_fn(|i| {
                            w[i].as_f32().clamp(BROWSER_MIN_WIDTHS[i], 1600.)
                        });
                        let prop_widths: Vec<f32> = (4..4 + prop_count)
                            .map(|i| w[i].as_f32().clamp(64., 600.))
                            .collect();
                        this.workspace.table.update(cx, |t, _| {
                            t.delegate_mut().widths = widths;
                            t.delegate_mut().prop_widths = prop_widths.clone();
                        });
                        this.session.update(cx, |s, cx| {
                            s.prefs.browser_column_widths = Some(widths);
                            s.prefs.browser_property_widths = prop_widths;
                            s.prefs.browser_column_schema = 2;
                            s.prefs.browser_fit_columns = false;
                            crate::session::persist_prefs(s.prefs.clone(), cx);
                        });
                    }
                    _ => {}
                }
            }));
    }

    pub(super) fn persist_workspace_resume(&mut self,cx:&mut Context<Self>){
        if !self.workspace.resume_restored{return;}
        let previous=&self.session.read(cx).prefs.workspace_resume;
        if previous.validate().is_err(){return;} // Unknown future data is not overwritten.
        let mut state=crate::legacy_compat::Resume{tabs:self.workspace.tabs.iter().map(|p|p.location.to_string_lossy().into_owned()).collect(),active:self.workspace.active_tab,directory:self.workspace.mode==ViewMode::Directory,extra:previous.extra.clone(),..Default::default()};
        if state.directory&&!state.tabs.is_empty(){state.tabs[state.active]=self.workspace.location.to_string_lossy().into_owned();}
        if state.validate().is_err()||*previous==state{return;}
        self.session.update(cx,|s,cx|{s.prefs.workspace_resume=state;crate::session::persist_prefs(s.prefs.clone(),cx);});
    }
    pub(super) fn restore_workspace_resume(&mut self,window:&mut Window,cx:&mut Context<Self>){
        self.workspace.resume_restored=true;
        let state=self.session.read(cx).prefs.workspace_resume.clone();
        if state.validate().is_err()||state.tabs.is_empty(){return;}
        let widths=self.workspace.table.read(cx).delegate().widths;let mut tabs=Vec::new();
        for path in &state.tabs{
            let owner=cx.weak_entity();let table=cx.new(|cx|TableState::new(BrowserTable{owner,hits:vec![],cut:Default::default(),tags:Default::default(),props:Vec::new(),prop_widths:Vec::new(),prop_values:Default::default(),compare_marks:Default::default(),widths,more:false,allocated:false},window,cx).col_movable(false).col_resizable(true).row_selectable(true).col_selectable(false));
            self.subscribe_workspace_table(table.clone(),cx);
            let mut page=self.workspace.tabs[0].clone();page.table=table;page.location=PathBuf::from(path);page.rows.clear();page.all_rows=Arc::new(vec![]);page.selected_rows.clear();page.selected=None;page.filter.clear();page.history=History::default();page.needs_load=true;tabs.push(page);
        }
        self.workspace.tabs=tabs;self.workspace.active_tab=state.active;
        self.sync_dir_watch();
        if state.directory{self.workspace.mode=ViewMode::Directory;let page=self.workspace.tabs[state.active].clone();self.restore_page_context(page,cx);self.workspace_navigate(PathBuf::from(&state.tabs[state.active]),ViewMode::Directory,None,false,cx);}
    }

    fn save_page_context(&mut self) {
        let state = self
            .workspace
            .snapshot(self.preview_force, self.workspace.listing || !self.file_rows_current(false));
        match self.workspace.mode {
            ViewMode::Directory => self.workspace.tabs[self.workspace.active_tab] = state,
            ViewMode::Usage => self.workspace.usage_page = Some(state),
            ViewMode::Search => self.workspace.search_preview = self.preview_force,
        }
    }

    fn restore_page_context(&mut self, state: PageContext, cx: &mut Context<Self>) -> bool {
        self.workspace.location = state.location;
        self.workspace.table = state.table;
        self.workspace.rows = state.rows;
        self.workspace.all_rows = state.all_rows;
        self.workspace.selected_rows = state.selected_rows;
        self.workspace.selected = state.selected;
        self.workspace.pending_hit = None;
        self.workspace.history = state.history;
        self.workspace.status = state.status;
        self.workspace.filter_text = state.filter.clone();
        self.workspace.filter_recursive = state.filter_recursive;
        self.workspace.listing = false;
        self.workspace.rows_epoch = (!state.needs_load).then_some((self.workspace.list_generation, self.workspace.filter_generation));
        self.preview_force = state.preview_force;
        self.workspace.tag_flat_id = state.tag_flat_id;
        self.workspace.archive = state.archive;
        self.update_location_input(cx);
        let input = self.workspace.filter_input.clone();
        let _ = self.workspace.window.update(cx, move |_, window, cx| {
            input.update(cx, |input, cx| input.set_value(state.filter, window, cx))
        });
        state.needs_load
    }

    fn select_directory_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        self.workspace.inspector.cancel();

        self.workspace.usage_facts_open=false;
        self.cancel_path_edit(cx);
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        if index >= self.workspace.tabs.len() || index == self.workspace.active_tab {
            return;
        }
        self.save_page_context();
        self.workspace.list_cancel.store(true, Ordering::Release);
        self.workspace.list_generation = self.workspace.list_generation.wrapping_add(1);
        self.workspace.active_tab = index;
        self.workspace.tab_scroll.scroll_to_item(index);
        let state = self.workspace.tabs[index].clone();
        let needs_load = self.restore_page_context(state, cx);
        if needs_load {
            if let Some(archive) = self.workspace.archive.clone() {
                self.workspace_navigate_archive(
                    archive.archive_path,
                    archive.inner,
                    None,
                    false,
                    cx,
                );
            } else {
                self.workspace_navigate(
                    self.workspace.location.clone(),
                    ViewMode::Directory,
                    None,
                    false,
                    cx,
                );
            }
        } else {
            // Cached tab: rows were stored before sizes arrived.
            self.maybe_fill_index_sizes(cx);
            self.prefetch_related(cx);
        }
        self.preview_active_selection(cx);
        self.sync_dir_watch();
        cx.notify();
    }

    /// 右键「在新标签页中打开」：新建一个目录标签并直接导航到目标目录。
    pub(super) fn open_directory_in_new_tab(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_page.is_some() || self.workspace.tabs.len() >= 12 {
            return;
        }
        // The sidebar is visible in search mode too; new_directory_tab plus the
        // explicit Directory navigate below switch the page for us.
        self.new_directory_tab(window, cx);
        self.workspace_navigate(path, ViewMode::Directory, None, true, cx);
    }

    pub(super) fn new_directory_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_path_edit(cx);
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        if self.workspace.tabs.len() >= 12 {
            self.workspace.status = "最多同时打开 12 个目录标签".into();
            cx.notify();
            return;
        }
        self.save_page_context();
        let widths = self.workspace.table.read(cx).delegate().widths;
        let owner = cx.weak_entity();
        let table = cx.new(|cx| {
            TableState::new(
                BrowserTable {
                    owner: owner.clone(),
                    hits: vec![],
                    cut: Default::default(),
                    tags: Default::default(),
                    props: Vec::new(),
                    prop_widths: Vec::new(),
                    prop_values: Default::default(),
                    compare_marks: Default::default(),
                    widths,
                    more: false,
                    allocated: false,
                },
                window,
                cx,
            )
            .col_movable(false)
            .col_resizable(true)
            .row_selectable(true)
            .col_selectable(false)
        });
        self.subscribe_workspace_table(table.clone(), cx);
        let mut state = self.workspace.snapshot(Some(ForceState::Hide), true);
        state.table = table;
        // New tabs open at the user's home directory, not a copy of the
        // current tab: snapshot() clones the current location/filter.
        state.location = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\"));
        state.rows.clear();
        state.all_rows = Arc::new(vec![]);
        state.selected_rows.clear();
        state.selected = None;
        state.filter.clear();
        state.filter_recursive = self.session.read(cx).prefs.browser_recursive;
        state.history = History::default();
        state.tag_flat_id = None;
        state.archive = None;
        self.workspace.tag_flat_id = None;
        self.workspace.archive = None;
        self.workspace.tabs.push(state);
        self.select_directory_tab(self.workspace.tabs.len() - 1, cx);
    }

    /// Ctrl+1..9 / Ctrl+0 select a directory tab by position (0 = last).
    pub(super) fn select_directory_tab_number(&mut self, number: usize, cx: &mut Context<Self>) {
        if self.settings_page.is_some() || self.workspace.mode != ViewMode::Directory {
            return;
        }
        let count = self.workspace.tabs.len();
        if count == 0 {
            return;
        }
        let index = if number == 0 {
            count - 1
        } else if number <= count {
            number - 1
        } else {
            return;
        };
        self.select_directory_tab(index, cx);
    }

    pub(super) fn directory_tab_shortcut(
        &mut self,
        kind: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_page.is_some() || self.workspace.mode != ViewMode::Directory {
            return;
        }
        match kind {
            0 => self.new_directory_tab(window, cx),
            1 => self.close_directory_tab(self.workspace.active_tab, cx),
            2 | 3 => {
                let count = self.workspace.tabs.len();
                if count > 0 {
                    let step = if kind == 2 { 1 } else { count - 1 };
                    self.select_directory_tab((self.workspace.active_tab + step) % count, cx);
                }
            }
            _ => {}
        }
    }

    fn close_directory_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        self.cancel_path_edit(cx);
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        if self.workspace.tabs.len() == 1 {
            return;
        }
        if index == self.workspace.active_tab {
            let next = if index == 0 { 1 } else { index - 1 };
            self.select_directory_tab(next, cx);
        }
        self.workspace.tabs.remove(index);
        if self.workspace.active_tab > index {
            self.workspace.active_tab -= 1;
        }
        self.sync_dir_watch();
        cx.notify();
    }

    pub(super) fn file_rows_current(&self, search: bool) -> bool {
        if search { !self.loading && self.search_keyboard.ready(self.search_gen) }
        else { crate::ui::async_publication::scope_current(self.workspace.rows_epoch,
            (self.workspace.list_generation, self.workspace.filter_generation), self.workspace.listing) }
    }
    pub(in crate::ui) fn row_paint_scope(&self, search: bool) -> Option<(u64,u64)> {
        self.file_rows_current(search).then_some(if search { (self.search_gen,0) }
            else { (self.workspace.list_generation,self.workspace.filter_generation) })
    }
    pub(super) fn file_scope_current(&self) -> bool {
        match self.workspace.mode {
            ViewMode::Search => self.file_rows_current(true),
            ViewMode::Directory => self.file_rows_current(false),
            ViewMode::Usage => self.usage_scene_interactive(),
        }
    }
    pub(super) fn active_workspace_hit(&self) -> Option<SearchHitDto> {
        if self.workspace.mode == ViewMode::Directory && !self.file_rows_current(false) { return None; }

        if self.workspace.mode == ViewMode::Search && !self.search_keyboard.ready(self.search_gen) {
            return None;
        }

        if self.workspace.mode == ViewMode::Search {
            self.selected.and_then(|i| self.hits.get(i).cloned())
        } else if self.workspace.mode == ViewMode::Usage {
            if let Some(node) = self
                .workspace
                .usage_focus
                .as_ref()
                .and_then(|path| self.workspace.scan_lookup.get(&key(Path::new(path))))
                .and_then(|&i| self.workspace.scan.as_ref()?.nodes.get(i))
                .or_else(||self.workspace.inspector_pin.as_ref().filter(|(source,n)|Some(*source)==self.inspector_source()&&self.workspace.usage_focus.as_ref().is_some_and(|p|key(Path::new(p))==key(&n.path))).map(|(_,n)|n))
            {
                if self.workspace.usage_blocked_paths.contains(&key(&node.path)) {return None;}
                Some(SearchHitDto {
                    entry_idx: 0,
                    name: node
                        .path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    path: display_path(&node.path),
                    size: node.logical,

                    mtime: node.mtime,
                    is_directory: node.directory,
                    name_highlight: vec![],
                    snippet: String::new(), pinyin_hit: false, snippet_window: 0, snippet_total: 0,
                    ..Default::default()
                })
            } else {
                Some(root_hit(&self.workspace.location))
            }
        } else {
            self.workspace
                .selected
                .and_then(|i| self.workspace.rows.get(i).cloned())
                .or_else(|| self.workspace.pending_hit.clone())
                .or_else(|| Some(root_hit(&self.workspace.location)))
        }
    }
    pub(super) fn current_route(&self) -> Route {
        Route {
            mode: self.workspace.mode,
            path: self.workspace.location.clone(),
            selected: self.active_workspace_hit().map(|h| h.path),
            archive_inner: self.workspace.archive.as_ref().map(|a| a.inner.clone()),
        }
    }
    pub(super) fn preview_active_selection(&mut self, cx: &mut Context<Self>) {
        // 归档虚拟目录里的行是合成路径：不走物理文件身份/预览，Space 走归档条目浮层。
        if self.workspace.archive.is_some() {
            self.quicklook_path = None;
            self.pause_preview();
            cx.notify();
            return;
        }
        self.refresh_selection_snapshot(cx);
        // 文件夹预览里点开的文件正在 Space 浮层中：不要被主列表选中项把内容冲掉。
        if self.quicklook_path.is_some() {
            return;
        }
        if self.selected_file_hits().len() > 1 {
            self.pause_preview();
            cx.notify();
            return;
        }
        // The focused directory (mouse or keyboard) warms the size cache.
        if let Some(hit) = self.active_workspace_hit() {
            if hit.is_directory {
                self.queue_prefetch(PathBuf::from(&hit.path), cx);
            }
        }
        if self.workspace.suspend_preview {
            return;
        }
        let Some(identity_hit) = self.active_workspace_hit() else {
            self.identity_key = None;
            self.selected_identity = None;
            self.pause_preview();
            cx.notify();
            return;
        };
        if !self.ensure_selection_identity(&identity_hit, cx) {
            // A row IS selected: never show the "nothing selected" placeholder.
            // Identity may still be verifying on a background thread (or have
            // failed) — show the file header from the index hit plus a state.
            let meta = preview::meta_from_hit(
                &identity_hit.name,
                &identity_hit.path,
                identity_hit.size,
                identity_hit.mtime,
                identity_hit.is_directory,
            );
            if self.identity_pending {
                self.freeze_preview();
                // freeze keeps previous content to avoid flicker; but with
                // nothing to keep (first selection), show header + loading.
                if matches!(self.preview.kind, PreviewKind::Empty) {
                    let mut stub = PreviewState::loading(self.preview_gen, meta);
                    stub.message = Some("正在核对文件…".into());
                    self.preview = stub;
                }
            } else {
                // Identity failed (gone/changed/unreadable): keep the header
                // so the file info stays visible, explain in the body.
                let reason = self
                    .identity_error
                    .clone()
                    .unwrap_or_else(|| "无法确认文件状态".into());
                let mut stub = PreviewState::loading(self.preview_gen, meta);
                stub.kind = PreviewKind::Error;
                stub.message = Some(reason);
                self.preview = stub;
            }
            cx.notify();
            return;
        }
        let visible = self.settings_page.is_none()
            && self.workspace.mode != ViewMode::Usage
            && match self.preview_force {
                Some(ForceState::Hide) => false,
                Some(ForceState::Show) => true,
                None => self.session.read(cx).prefs.preview_open,
            };
        if !visible {
            self.pause_preview();
            cx.notify();
            return;
        }
        let target = self.active_workspace_hit();
        if target.as_ref().is_some_and(|h| {
            self.preview.meta.as_ref().is_some_and(|m| {
                preview_stamp(&m.path, m.size, m.mtime) == preview_stamp(&h.path, h.size, h.mtime)
            })
        }) && self.preview_is_current() && !matches!(self.preview.kind, PreviewKind::Empty | PreviewKind::Loading)
        {
            cx.notify();
            return;
        }
        self.pdf_options = target
            .as_ref()
            .and_then(|hit| {
                self.preview_memo
                    .get(&preview_stamp(&hit.path, hit.size, hit.mtime))
            })
            .copied()
            .unwrap_or_default();
        self.office_text_only = false;
        self.request_preview(cx, true);
        cx.notify();
    }
    /// Single choke point for ViewMode changes: bumps `page_epoch` (drives
    /// the page-enter slide) only on an actual change, never on same-mode
    /// re-navigation (path moves must not replay the enter animation).
    pub(super) fn set_workspace_mode(&mut self, mode: ViewMode) {
        if self.workspace.mode != mode {
            // The filter belongs to directory mode. Leave it settled:
            // an empty field starts collapsed on the next directory visit,
            // while a live query keeps its expanded state.
            if self.workspace.mode == ViewMode::Directory
                && self.workspace.filter_text.is_empty()
            {
                self.workspace.filter_expanded = false;
                self.workspace.filter_anim_epoch = 0;
            }
            self.workspace.mode = mode;
            self.workspace.page_epoch = self.workspace.page_epoch.wrapping_add(1);
        }
    }
    pub(super) fn workspace_switch(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        self.workspace.filter_cancel.store(true, Ordering::Release);
        self.workspace.filter_generation = self.workspace.filter_generation.wrapping_add(1);
        self.workspace.engine_cancel.store(true, Ordering::Release);
        self.workspace.engine_busy = false;
        self.cancel_path_edit(cx);
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        if mode == self.workspace.mode {
            return;
        }
        self.save_page_context();
        self.workspace.list_cancel.store(true, Ordering::Release);
        self.workspace.list_generation = self.workspace.list_generation.wrapping_add(1);
        self.workspace.listing = false;
        self.workspace.operation = None;
        self.workspace.show_actions = false;
        self.set_workspace_mode(mode);
        match mode {
            ViewMode::Search => self.preview_force = self.workspace.search_preview,
            ViewMode::Directory => {
                let state = self.workspace.tabs[self.workspace.active_tab].clone();
                let needs_load = self.restore_page_context(state, cx);
                if needs_load {
                    self.workspace_navigate(self.workspace.location.clone(), mode, None, false, cx);
                }
            }
            ViewMode::Usage => {
                if let Some(state) = self.workspace.usage_page.clone() {
                    self.restore_page_context(state, cx);
                }
                // First visit defaults to the home overview, not wherever the
                // file browser happens to stand. A saved usage context or an
                // existing scene restores through the branch below.
                if self.workspace.usage_page.is_none()
                    && self.workspace.usage_scene.is_none()
                    && self.workspace.scan.is_none()
                    && self.workspace.engine_usage
                {
                    self.workspace_navigate(
                        PathBuf::from(HOME_PATH),
                        ViewMode::Usage,
                        None,
                        true,
                        cx,
                    );
                    self.preview_active_selection(cx);
                    cx.notify();
                    return;
                }
                let focus = self.active_workspace_hit().map(|h| h.path);
                if !self.workspace.suspend_preview && !self.show_scanned_directory(focus, cx) {
                    self.load_usage_cache(cx);
                }
            }
        }
        self.preview_active_selection(cx);
        cx.notify();
    }
    pub(super) fn update_location_input(&self, cx: &mut Context<Self>) {
        let input = self.workspace.path.clone();
        let text = if is_home_path(&self.workspace.location) {
            HOME_LABEL.into()
        } else if let Some(id) = crate::remote::parse_virtual_location(&display_path(&self.workspace.location)) {
            let name = self
                .session
                .read(cx)
                .prefs
                .virtual_folders
                .iter()
                .find(|f| f.id == id)
                .map(|f| f.name.clone())
                .or_else(|| (id == "recent").then(|| "最近访问".to_string()))
                .unwrap_or(id);
            format!("虚拟文件夹：{name}")
        } else if let Some(archive) = &self.workspace.archive {
            crate::archive_tree::display_in_archive(
                &display_path(&archive.archive_path),
                &archive.inner,
            )
        } else {
            display_path(&self.workspace.location)
        };
        let _ = self.workspace.window.update(cx, move |_, w, cx| {
            input.update(cx, |i, cx| i.set_value(text, w, cx))
        });
    }
    /// Fill folder sizes from the covering usage scan (占用 data), measured
    /// or indexed-logical alike. Indexed values render under the plain 大小
    /// header; only measured scans flip the shared allocated flag (实际占用).
    /// Locations without scan data keep the blank cell, and no new
    /// measurement is triggered. Returns (filled, measured).
    pub(super) fn fill_scan_sizes(&mut self, rows: &mut [SearchHitDto]) -> (bool, bool) {
        let Some(ix) = self.scan_node() else {
            return (false, false);
        };
        let Some(scan) = &self.workspace.scan else {
            return (false, false);
        };
        let measured = scan.logical_generation.is_none();
        let mut weights = std::collections::HashMap::new();
        for &i in &scan.nodes[ix].children {
            let n = &scan.nodes[i];
            if n.directory {
                weights.insert(key(&n.path), scan.weight(n));
            }
        }
        if weights.is_empty() {
            return (false, false);
        }
        let mut filled = false;
        for h in rows.iter_mut() {
            if h.is_directory && h.size == 0 {
                if let Some(&w) = weights.get(&key(Path::new(&h.path))) {
                    h.size = w;
                    filled = true;
                }
            }
        }
        (filled, measured)
    }
    /// 排序与列头图标共用一个规格（最多 3 键）。属性列读当前已到货的值
    /// （缺失排最后，读取完成后再排一次）。
    pub(in crate::ui) fn sort_rows_for_spec(&self, rows: &mut Vec<SearchHitDto>, cx: &App) {
        if self.workspace.sort_spec.is_empty() {
            return;
        }
        let terms = self.workspace.sort_spec.clone();
        // 每个属性键各建一份「路径 → 当前已读值」表（列序号按当前属性列布局换算）。
        let table = self.workspace.table.read(cx);
        let delegate = table.delegate();
        let mut prop_maps: Vec<Option<std::collections::HashMap<String, String>>> =
            Vec::with_capacity(terms.len());
        for term in &terms {
            if let SortField::Prop(id) = &term.field {
                let map = delegate
                    .props
                    .iter()
                    .position(|c| &c.id == id)
                    .map(|col_ix| {
                        delegate
                            .prop_values
                            .iter()
                            .filter(|((_, c), _)| *c == col_ix)
                            .map(|((path, _), value)| (path.clone(), value.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                prop_maps.push(Some(map));
            } else {
                prop_maps.push(None);
            }
        }
        sort_directory_rows_multi(rows, &terms, |term_ix, path| {
            prop_maps
                .get(term_ix)
                .and_then(|m| m.as_ref())
                .and_then(|m| m.get(path))
                .cloned()
        });
    }

    pub(super) fn set_workspace_rows(
        &mut self,
        rows: Vec<SearchHitDto>,
        focus: Option<String>,
        allocated: bool,
        cx: &mut Context<Self>,
    ) {
        self.workspace.filter_cancel.store(true, Ordering::Release);
        self.workspace.filter_generation = self.workspace.filter_generation.wrapping_add(1);
        let mut rows = rows;
        // Directory listings borrow folder sizes from a covering measured
        // scan; measured values flip the allocation column via the shared flag.
        let allocated = if self.workspace.mode == ViewMode::Directory {
            let (filled, measured) = self.fill_scan_sizes(&mut rows);
            self.sort_rows_for_spec(&mut rows, cx);
            allocated || (filled && measured)
        } else {
            allocated
        };
        self.workspace.all_rows = Arc::new(rows);
        if self.workspace.mode == ViewMode::Directory
            && (!self.workspace.filter_text.is_empty()
                || self.tag_ui.sidebar_filter.is_some())
        {
            self.schedule_directory_filter(focus, cx);
            return;
        }
        let rows = self.workspace.all_rows.as_ref().clone();
        self.apply_workspace_rows(rows, focus, allocated, cx);
    }
    fn directory_filter_changed(&mut self, composing: bool, cx: &mut Context<Self>) {
        self.workspace.filter_text = self.workspace.filter_input.read(cx).value().to_string();
        self.workspace.filter_cancel.store(true, Ordering::Release);
        self.workspace.filter_generation = self.workspace.filter_generation.wrapping_add(1);
        self.freeze_preview();
        if self.workspace.listing { cx.notify(); return; }
        if !composing {
            let focus = self.active_workspace_hit().map(|h| h.path);
            self.schedule_directory_filter(focus, cx);
        }
    }
    pub(super) fn schedule_directory_filter(&mut self, focus: Option<String>, cx: &mut Context<Self>) {
        self.workspace.filter_cancel.store(true, Ordering::Release);
        self.workspace.filter_cancel = Arc::new(AtomicBool::new(false));
        self.workspace.filter_generation = self.workspace.filter_generation.wrapping_add(1);
        let generation = self.workspace.filter_generation;
        let cancel = self.workspace.filter_cancel.clone();
        let scope = key(&self.workspace.location);
        let query = self.workspace.filter_text.clone();
        let name_query = crate::tag_ui::strip_tag_tokens(&query);
        let tag_filter = self.tag_ui.active_filter(&query);
        let tag_path_keys = self.tag_ui.path_keys.clone();
        let tag_store = self.tag_ui.store.clone();
        // Search-recursive: a non-empty query searches the whole subtree.
        // The subtree is enumerated once per location and cached; an empty
        // query always shows the flat single level.
        if self.workspace.filter_recursive
            && !query.is_empty()
            && self.workspace.mode == ViewMode::Directory
            && self.workspace.archive.is_none()
            && !crate::remote::is_remote_path(&display_path(&self.workspace.location))
            && !crate::remote::is_virtual_path(&display_path(&self.workspace.location))
        {
            let location = self.workspace.location.clone();
            let hidden = self.workspace.show_hidden;
            let cached = self
                .workspace
                .recursive_rows
                .as_ref()
                .filter(|(k, h, _)| *k == scope && *h == hidden)
                .map(|(_, _, rows)| rows.clone());
            if let Some(source) = cached {
                Self::spawn_filter_rows(
                    source,
                    name_query,
                    tag_filter,
                    tag_path_keys,
                    tag_store,
                    focus,
                    scope,
                    generation,
                    cancel,
                    cx,
                );
                return;
            }
            self.workspace.status = "正在递归搜索…".into();
            cx.notify();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let list_cancel = cancel.clone();
                let enumerated = cx
                    .background_spawn(async move {
                        browser::list_recursive(&location, &list_cancel, hidden, None)
                            .ok()
                            .map(|(_, rows, _)| Arc::new(rows))
                    })
                    .await;
                this.update(cx, |this, cx| {
                    if cancel.load(Ordering::Acquire)
                        || generation != this.workspace.filter_generation
                        || this.workspace.mode != ViewMode::Directory
                        || key(&this.workspace.location) != scope
                    {
                        return;
                    }
                    let Some(source) = enumerated else {
                        return;
                    };
                    this.workspace.recursive_rows =
                        Some((scope.clone(), hidden, source.clone()));
                    Self::spawn_filter_rows(
                        source,
                        crate::tag_ui::strip_tag_tokens(&query),
                        this.tag_ui.active_filter(&query),
                        this.tag_ui.path_keys.clone(),
                        this.tag_ui.store.clone(),
                        focus,
                        scope,
                        generation,
                        cancel,
                        cx,
                    );
                })
                .ok();
            })
            .detach();
            return;
        }
        let source = self.workspace.all_rows.clone();
        Self::spawn_filter_rows(
            source,
            name_query,
            tag_filter,
            tag_path_keys,
            tag_store,
            focus,
            scope,
            generation,
            cancel,
            cx,
        );
    }
    /// Debounced background filter shared by the flat and recursive paths.
    #[allow(clippy::too_many_arguments)]
    fn spawn_filter_rows(
        source: Arc<Vec<SearchHitDto>>,
        query: String,
        tag_filter: crate::tag_ui::TagFilter,
        tag_path_keys: std::collections::HashMap<String, String>,
        tag_store: crate::tags::TagStore,
        focus: Option<String>,
        scope: String,
        generation: u64,
        cancel: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        let work = source.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let work_cancel = cancel.clone();
            let rows = cx
                .background_spawn(async move {
                    let rows = crate::directory_filter::filter_rows(&work, &query, &work_cancel)?;
                    Some(if tag_filter.is_active() {
                        crate::tag_ui::filter_rows(&rows, &tag_path_keys, &tag_filter, &tag_store)
                    } else {
                        rows
                    })
                })
                .await;
            this.update(cx, |this, cx| {
                if !crate::directory_filter::can_publish(
                    cancel.load(Ordering::Acquire),
                    generation,
                    this.workspace.filter_generation,
                    this.workspace.mode == ViewMode::Directory,
                    key(&this.workspace.location) == scope,
                    Arc::ptr_eq(&source, &this.workspace.all_rows)
                        || this
                            .workspace
                            .recursive_rows
                            .as_ref()
                            .is_some_and(|(_, _, rows)| Arc::ptr_eq(&source, rows)),
                ) {
                    return;
                }
                if let Some(rows) = rows {
                    let focus = this.active_workspace_hit().map(|h| h.path).or(focus);
                    this.apply_workspace_rows(rows, focus, false, cx);
                }
            })
            .ok();
        })
        .detach();
    }
    pub(super) fn apply_workspace_rows(
        &mut self,
        rows: Vec<SearchHitDto>,
        focus: Option<String>,
        allocated: bool,
        cx: &mut Context<Self>,
    ) {
        // Single choke point for every publish path (listing, filter,
        // refill): sticky sort is enforced here so the header icon can
        // never disagree with the row order.
        let mut rows = rows;
        if self.workspace.mode == ViewMode::Directory {
            self.sort_rows_for_spec(&mut rows, cx);
        }
        self.workspace.rows_epoch = Some((self.workspace.list_generation, self.workspace.filter_generation));
        self.workspace.selected = focus.as_ref().and_then(|p| {
            rows.iter()
                .position(|h| key(Path::new(&h.path)) == key(Path::new(p)))
        });
        self.workspace.selected_rows.clear();
        self.workspace.selected_rows.extend(self.workspace.selected);
        self.workspace.rows = rows;
        self.workspace.pending_hit = None;
        let rows = self.workspace.rows.clone();
        let selected = self.workspace.selected;
        let tags = self.tag_row_map(self.workspace.rows.iter().map(|h| h.path.as_str()));
        let compare_marks: std::collections::HashMap<String, &'static str> = self
            .dual
            .as_ref()
            .and_then(|d| d.compare.as_ref())
            .map(|c| c.left.iter().map(|(k, m)| (k.clone(), m.label())).collect())
            .unwrap_or_default();
        self.workspace.table.update(cx, |t, cx| {
            t.delegate_mut().hits = rows;
            t.delegate_mut().cut = self.cut_paths();
            t.delegate_mut().tags = tags;
            t.delegate_mut().compare_marks = compare_marks.clone();
            t.delegate_mut().allocated = allocated;
            t.refresh(cx);
            if let Some(ix) = selected {
                t.set_selected_row(ix, cx);
                t.scroll_to_row(ix, cx);
            } else {
                t.clear_selection(cx);
            }
        });
        if self.workspace.mode != ViewMode::Search {
            self.preview_active_selection(cx);
        }
        if self.workspace.mode == ViewMode::Directory {
            self.schedule_property_read(cx);
            if self.dual.as_ref().is_some_and(|d| d.compare.is_some() && !d.loading) {
                self.recompute_dual_compare(cx);
            }
        }
        // 没有任何标签时跳过整表路径克隆（resolve_tag_keys 原本也会立即返回）；
        // 10 万项目录这里省下 10 万次 String 分配。
        if !self.tag_ui.store.files.is_empty() {
            let paths: Vec<String> = self.workspace.rows.iter().map(|h| h.path.clone()).collect();
            self.resolve_tag_keys(paths, cx);
        }
        cx.notify();
    }
    // Only the published scene may interpret pointer/inspector indices. Request
    // state can already name another directory (or generation) while it builds.
    fn usage_scene_interactive(&self) -> bool {
        crate::usage_view::presentation_interactive(
            self.workspace.usage_pending_from.is_some(),
            self.workspace.usage_scene.as_ref().map(|s|(s.key.scan,s.key.root)),
            self.workspace.scan.as_ref().and_then(|scan|self.scan_node().map(|root|(self.usage_scan_identity(scan),root))),
            )
    }
    fn usage_inspector_current(&self,rendered:Option<crate::usage_inspector::ActionKey>)->bool{
        self.usage_scene_interactive()&&rendered.zip(self.inspector_source()).is_some_and(|(key,source)|self.workspace.inspector.accepts(key,source))
    }
    fn usage_render_scan(&self) -> Option<&Arc<Scan>> {
        self.workspace
            .usage_scene_scan
            .as_ref()
            .or(self.workspace.scan.as_ref())
    }
    fn usage_scan_identity(&self, scan: &Arc<Scan>) -> usize {
        crate::indexed_usage::scene_identity(
            self.workspace.engine_usage,
            self.workspace.usage_tree_revision,
            Arc::as_ptr(scan) as usize,
        )
    }
    fn scan_node(&self) -> Option<usize> {
        self.workspace
            .scan_lookup
            .get(&key(&self.workspace.location))
            .copied()
    }
    fn show_scanned_directory(&mut self, focus: Option<String>, cx: &mut Context<Self>) -> bool {
        let Some(ix) = self.scan_node() else {
            return false;
        };
        let Some(scan) = &self.workspace.scan else {
            return false;
        };
        let children = &scan.nodes[ix].children;
        let rows = children
            .iter()
            .take(80)
            .map(|&i| {
                let n = &scan.nodes[i];
                SearchHitDto {
                    entry_idx: i as u32,
                    name: n
                        .path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    path: display_path(&n.path),
                    size: scan.weight(n),

                    mtime: n.mtime,
                    is_directory: n.directory,
                    name_highlight: vec![],
                    snippet: String::new(), pinyin_hit: false, snippet_window: 0, snippet_total: 0,
                    ..Default::default()
                }
            })
            .collect();
        let focus = focus.or_else(|| Some(display_path(&scan.nodes[ix].path)));
        self.workspace.usage_focus = focus.clone();
        self.workspace.status = if scan.is_legacy_entry_truncation() {
            "占用  旧的截断结果，请手动重新扫描".into()
        } else if scan.memory_limit_reached {
            "占用  达到内存预算的部分结果".into()
        } else if scan.alloc_failed {
            "占用  系统内存不足，已保留已测部分".into()
        } else if scan.partial {
            "占用  部分结果".into()
        } else {
            format!("占用  {} 个子项", children.len())
        };
        self.set_workspace_rows(rows, focus, scan.logical_generation.is_none(), cx);
        true
    }
    pub(super) fn workspace_navigate(
        &mut self,
        path: PathBuf,
        mode: ViewMode,
        focus: Option<String>,
        remember: bool,
        cx: &mut Context<Self>,
    ) {
        if crate::isolation::development_var_os("FINDX_NATIVE_FIXTURE_LOCK").is_some() && !self.session.read(cx).live {
            if let Some(root) = crate::isolation::isolated_usage_open_path(
                false,
                crate::isolation::development_var_os("FINDX_NATIVE_USAGE_OPEN")
                    .map(PathBuf::from)
                    .as_deref(),
            ) {
                if path
                    .canonicalize()
                    .ok()
                    .is_none_or(|p| !p.starts_with(&root))
                {
                    return;
                }
            }
        }
        // 进入真实目录/占用时退出标签平铺虚拟页。
        if mode != ViewMode::Directory || !path.to_string_lossy().starts_with("标签：") {
            self.workspace.tag_flat_id = None;
        }
        // 远程位置 / 虚拟文件夹：合成 URL 不经过本地文件系统与归档分支。
        if mode == ViewMode::Directory {
            let raw = display_path(&path);
            if crate::remote::is_remote_path(&raw) {
                self.workspace_navigate_remote(raw, focus, remember, cx);
                return;
            }
            if crate::remote::is_virtual_path(&raw) {
                self.workspace_navigate_virtual(raw, focus, remember, cx);
                return;
            }
        }
        // 归档虚拟目录：路径命中真实压缩包（a.zip 或 a.zip/dir/file）则进入归档只读浏览。
        if mode == ViewMode::Directory
            && let Some((archive_path, inner)) = split_archive_location(&path)
        {
            self.workspace_navigate_archive(archive_path, inner, focus, remember, cx);
            return;
        }
        self.workspace.usage_pending_history=None;self.workspace.usage_pending_direction=0;
        self.workspace.filter_cancel.store(true, Ordering::Release);
        self.workspace.filter_generation = self.workspace.filter_generation.wrapping_add(1);
        self.workspace.engine_cancel.store(true, Ordering::Release);
        self.workspace.engine_busy = false;
        // A newer location supersedes an in-flight request. Its completion must
        // not strand the new scope behind the previous scope's busy flag.
        if mode == ViewMode::Usage && self.workspace.engine_usage {
            self.workspace.scan_generation = self.workspace.scan_generation.wrapping_add(1);
            self.workspace.engine_busy = false;
        }
        let path =
            if self.workspace.scanning && mode == ViewMode::Usage && !self.workspace.engine_usage {
                self.workspace.active_scan_root.clone().unwrap_or(path)
            } else {
                path
            };
        let source_hit = self.active_workspace_hit();
        if self.workspace.mode != mode {
            self.workspace.suspend_preview = true;
            self.workspace_switch(mode, cx);
            self.workspace.suspend_preview = false;
        }
        if remember {
            let route = self.current_route();
            self.workspace.history.push(route);
        }
        // 普通文件系统导航一律退出归档虚拟目录（归档分支已在上面提前 return）。
        self.workspace.archive = None;
        self.workspace.list_cancel.store(true, Ordering::Release);
        self.workspace.list_cancel = Arc::new(AtomicBool::new(false));
        self.workspace.size_fill_cancel.store(true, Ordering::Release);
        self.workspace.size_fill_cancel = Arc::new(AtomicBool::new(false));
        self.workspace.list_generation = self.workspace.list_generation.wrapping_add(1);
        self.workspace.watch_dirty = false;
        let generation = self.workspace.list_generation;
        let pending = source_hit.filter(|h| {
            focus
                .as_ref()
                .is_some_and(|p| key(Path::new(p)) == key(Path::new(&h.path)))
        });
        self.workspace.inspector.cancel();self.workspace.usage_facts_open=false;
        self.cancel_path_edit(cx);
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        self.workspace.show_actions = false;
        self.set_workspace_mode(mode);
        self.workspace.pending_hit = pending;
        if mode == ViewMode::Usage
            && key(&self.workspace.location) != key(&path)
            && self.workspace.usage_pending_from.is_none()
        {
            self.workspace.usage_pending_from =
                self.workspace.usage_scene.as_ref().and_then(|scene| {
                    self.workspace
                        .usage_scene_scan
                        .as_ref()
                        .and_then(|scan| scan.nodes.get(scene.key.root))
                        .map(|n| n.path.clone())
                });
        }
        if key(&self.workspace.location) != key(&path) {
            // 标签过滤只属于当前目录；换目录即清除，避免「明明有文件却空列表」。
            self.tag_ui.sidebar_filter = None;
            self.workspace.usage_loaded_depth=1;

            self.workspace.usage_depth_pending=false;
            self.workspace.usage_more_depth=true;
            // Keep the ONE bounded verified-page cache across roots. Each request
            // still reads its authoritative root; expand validates epoch/generation
            // and every cached directory identity/metrics before using its children.
            // Clearing here made every Back/Up/down drill cold again.
        }
        self.workspace.location = PathBuf::from(display_path(&path));
        self.workspace.operation = None;
        self.update_location_input(cx);
        self.sync_dir_watch();
        if mode == ViewMode::Usage {
            self.workspace.usage_focus = focus.clone();
        }
        if mode == ViewMode::Usage && self.workspace.engine_usage {
            // Retain only the last published immutable frame, explicitly labelled
            // as the previous directory and non-interactive until atomic handoff.
            if self.workspace.usage_pending_from.is_none() {
                self.workspace.usage_pending_from =
                    self.workspace.usage_scene.as_ref().and_then(|scene| {
                        self.workspace
                            .usage_scene_scan
                            .as_ref()
                            .and_then(|scan| scan.nodes.get(scene.key.root))
                            .map(|n| n.path.clone())
                    });
            }
            self.workspace.scan_cancel.store(true, Ordering::Release);
            self.workspace.scanning = false;
            self.workspace.active_scan_root = None;
            self.workspace.scan = None;
            self.workspace.scan_lookup.clear();
            self.workspace.usage_scene_key = None;
            self.workspace.usage_scene_generation =
                self.workspace.usage_scene_generation.wrapping_add(1);
            // Pending input is gated by source identity, not by destroying the
            // painted frame/motion needed for continuous asynchronous handoff.
            self.workspace.usage_hover = None;
            self.workspace.usage_focus = None;
            self.workspace.pending_hit = None;
            self.workspace.engine_next = None;
            self.workspace.engine_generation = None;
            self.workspace.scan_status = "正在读取索引目录（最长 45 秒，可取消）".into();
            self.set_workspace_rows(vec![], None, false, cx);
            if is_home_path(&self.workspace.location) {
                self.load_home_overview(cx);
            } else {
                self.load_engine_usage(false, cx);
            }
            cx.notify();
            return;
        }
        if mode == ViewMode::Usage {
            if !self.show_scanned_directory(focus.clone(), cx) {
                self.workspace.status = "待扫描，开始后读取占用".into();
                self.set_workspace_rows(vec![], None, true, cx);
                self.load_usage_cache(cx);
            }
            cx.notify();
            return;
        }
        let reveal = self.workspace.reveal_focus.clone().filter(|focus| {
            Path::new(focus).parent().is_some_and(|parent| key(parent) == key(&path))
        });
        if reveal.is_some() {
            self.workspace.reveal_focus = None;
            self.clear_directory_filter(cx);
        }
        if reveal.is_none()
            && let Some((rows, cap)) = self.workspace.cache.get(&key(&path)).cloned() {
            self.workspace.listing = false;
            self.workspace.status = format!(
                "{} 项{}，已保留目录上下文",
                rows.len(),
                if cap { "（已达安全上限）" } else { "" }
            );
            self.remember_directory(cx);
            self.set_workspace_rows(rows, focus, false, cx);
            self.maybe_fill_index_sizes(cx);
            self.prefetch_related(cx);
            return;
        }
        // tag_flat short-circuit：虚拟平铺页不走真实 read_dir。
        if let Some(tag_id) = self.workspace.tag_flat_id.clone() {
            self.reload_tag_flat_tab(&tag_id, cx);
            return;
        }
        self.workspace.listing = true;
        self.workspace.status = "读取目录中，搜索可用".into();
        // Keep the complete published table/preview until the matching response.
        // Its list/filter epoch no longer matches, so all row actions are fenced.
        self.freeze_preview();
        let cancel = self.workspace.list_cancel.clone();
        let show_hidden = self.workspace.show_hidden;
        let reveal_path = reveal.as_ref().map(PathBuf::from);
        let announce_locate = reveal.is_some();
        let profile = crate::drive_profile::listing_profile(&path);
        let trace = std::env::var_os("FINDX_TRACE_LIST").is_some();
        let stream = std::env::var_os("FINDX_DISABLE_STREAM_LIST").is_none()
            && (profile.prefers_streaming() || std::env::var_os("FINDX_STREAM_LIST").is_some());
        let scope = key(&self.workspace.location);
        cx.spawn(async move |this, cx| {
            if profile == crate::drive_profile::DriveKind::Network
                && !crate::drive_profile::is_wsl_unc_path(&path)
            {
                let probe_path = path.clone();
                let probe_cancel = cancel.clone();
                let probed = cx
                    .background_spawn(async move {
                        browser::probe_network_path_cancel(&probe_path, 2000, Some(&probe_cancel))
                    })
                    .await;
                if let Err(e) = probed {
                    let _ = this.update(cx, |this, cx| {
                        if this.workspace.list_generation != generation {
                            return;
                        }
                        this.fail_directory_listing(&format!("网络位置无响应：{e}"), announce_locate, cx);
                    });
                    return;
                }
            }
            if stream {
                let (tx, rx) = std::sync::mpsc::channel::<DirectoryStreamMsg>();
                let bg_path = path.clone();
                let bg_cancel = cancel.clone();
                let bg_reveal = reveal_path.clone();
                let bg_show_hidden = show_hidden;
                let spawn = std::thread::Builder::new()
                    .name("findx-list-stream".into())
                    .spawn(move || {
                        browser::list_with_hidden_stream(
                            &bg_path,
                            &bg_cancel,
                            bg_show_hidden,
                            bg_reveal.as_deref(),
                            512,
                            &mut |msg| {
                                let mapped = match msg {
                                    browser::ListStreamMsg::Batch { rows, total } => {
                                        DirectoryStreamMsg::Batch {
                                            rows: rows
                                                .into_iter()
                                                .map(|mut h| {
                                                    h.path = display_path(Path::new(&h.path));
                                                    h
                                                })
                                                .collect(),
                                            total,
                                        }
                                    }
                                    browser::ListStreamMsg::Done { path, rows, truncated } => {
                                        DirectoryStreamMsg::Done {
                                            path,
                                            rows: rows
                                                .into_iter()
                                                .map(|mut h| {
                                                    h.path = display_path(Path::new(&h.path));
                                                    h
                                                })
                                                .collect(),
                                            truncated,
                                        }
                                    }
                                    browser::ListStreamMsg::Error(e) => DirectoryStreamMsg::Error(e),
                                };
                                tx.send(mapped).is_ok()
                            },
                        );
                    });
                if spawn.is_err() {
                    let _ = this.update(cx, |this, cx| {
                        if this.workspace.list_generation != generation {
                            return;
                        }
                        this.fail_directory_listing("无法启动目录读取线程", announce_locate, cx);
                    });
                    return;
                }
                let started = std::time::Instant::now();
                let mut accumulated: Vec<SearchHitDto> = Vec::new();
                let mut last_ui_at = std::time::Instant::now();
                let mut last_ui_count = 0usize;
                let mut first_trace = true;
                loop {
                    // 已被新导航/刷新取代：立刻结束轮询，阻塞在系统调用里的读线程自行收尾。
                    if cancel.load(std::sync::atomic::Ordering::Acquire) {
                        return;
                    }
                    let mut disconnected = false;
                    loop {
                        match rx.try_recv() {
                            Ok(DirectoryStreamMsg::Batch { rows, total }) => {
                                accumulated.extend(rows);
                                let should_ui = last_ui_count == 0
                                    || accumulated.len() >= last_ui_count + 2048
                                    || last_ui_at.elapsed() >= std::time::Duration::from_millis(200);
                                if should_ui {
                                    last_ui_at = std::time::Instant::now();
                                    last_ui_count = accumulated.len();
                                    let snapshot = accumulated.clone();
                                    let alive = this
                                        .update(cx, |this, cx| {
                                            if this.workspace.list_generation != generation
                                                || this.workspace.mode != ViewMode::Directory
                                                || key(&this.workspace.location) != scope
                                            {
                                                return false;
                                            }
                                            this.publish_stream_batch(snapshot, cx);
                                            if trace && first_trace {
                                                first_trace = false;
                                                eprintln!(
                                                    "[findx-list] batch=stream-first rows={} total={} ms={:.1} drive={}",
                                                    last_ui_count,
                                                    total,
                                                    started.elapsed().as_secs_f64() * 1000.0,
                                                    profile.label()
                                                );
                                            }
                                            true
                                        })
                                        .unwrap_or(false);
                                    if !alive {
                                        return;
                                    }
                                }
                            }
                            Ok(DirectoryStreamMsg::Done { path, rows, truncated }) => {
                                let focus_keep = focus.clone();
                                let _ = this.update(cx, |this, cx| {
                                    if this.workspace.list_generation != generation
                                        || this.workspace.mode != ViewMode::Directory
                                        || key(&this.workspace.location) != scope
                                    {
                                        return;
                                    }
                                    let focus_keep = this
                                        .workspace
                                        .selected
                                        .and_then(|ix| this.workspace.rows.get(ix).map(|h| h.path.clone()))
                                        .or(focus_keep);
                                    let count = rows.len();
                                    this.finish_directory_listing(
                                        path,
                                        rows,
                                        truncated,
                                        focus_keep,
                                        announce_locate,
                                        cx,
                                    );
                                    if trace {
                                        eprintln!(
                                            "[findx-list] batch=stream-final rows={} truncated={} ms={:.1} drive={}",
                                            count,
                                            truncated,
                                            started.elapsed().as_secs_f64() * 1000.0,
                                            profile.label()
                                        );
                                    }
                                });
                                return;
                            }
                            Ok(DirectoryStreamMsg::Error(e)) => {
                                let _ = this.update(cx, |this, cx| {
                                    if this.workspace.list_generation != generation {
                                        return;
                                    }
                                    this.fail_directory_listing(&e, announce_locate, cx);
                                });
                                return;
                            }
                            Err(std::sync::mpsc::TryRecvError::Empty) => break,
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                disconnected = true;
                                break;
                            }
                        }
                    }
                    if disconnected {
                        let _ = this.update(cx, |this, cx| {
                            if this.workspace.list_generation != generation {
                                return;
                            }
                            this.fail_directory_listing("目录请求已取消", announce_locate, cx);
                        });
                        return;
                    }
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(16))
                        .await;
                }
            }
            let result = cx
                .background_spawn(async move {
                    browser::list_with_hidden(&path, &cancel, show_hidden, reveal_path.as_deref()).map(
                        |(path, mut rows, cap)| {
                            for h in &mut rows {
                                h.path = display_path(Path::new(&h.path));
                            }
                            (path, rows, cap)
                        },
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                if this.workspace.list_generation != generation {
                    return;
                }
                match result {
                    Ok((path, rows, cap)) => {
                        this.finish_directory_listing(path, rows, cap, focus, announce_locate, cx);
                    }
                    Err(e) => this.fail_directory_listing(&e, announce_locate, cx),
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// 目录列举完成（一次性或流式 Done）：统一发布行、写入缓存与状态栏。
    fn finish_directory_listing(
        &mut self,
        path: PathBuf,
        rows: Vec<SearchHitDto>,
        cap: bool,
        focus: Option<String>,
        announce_locate: bool,
        cx: &mut Context<Self>,
    ) {
        self.workspace.listing = false;
        self.workspace.location = PathBuf::from(display_path(&path));
        self.update_location_input(cx);
        self.remember_directory(cx);
        if !announce_locate {
            if self.workspace.cache.len() >= 4 {
                self.workspace.cache.clear();
            }
            self.workspace.cache.insert(key(&path), (rows.clone(), cap));
        }
        let trace = std::env::var_os("FINDX_TRACE_LIST").is_some();
        let row_count = rows.len();
        self.workspace.status = format!(
            "{} 项{}",
            row_count,
            if cap {
                "（达到 100000 项安全上限）"
            } else {
                ""
            }
        );
        if self.workspace.mode != ViewMode::Search {
            let missing = focus.as_ref().is_some_and(|focus| {
                !rows.iter().any(|row| key(Path::new(&row.path)) == key(Path::new(focus)))
            });
            let t0 = std::time::Instant::now();
            self.publish_listed_rows(rows, focus, cx);
            if trace {
                eprintln!(
                    "[findx-list] batch=directory rows={row_count} cap={cap} ui_ms={:.2} status={:?}",
                    t0.elapsed().as_secs_f64() * 1000.0,
                    self.workspace.status
                );
            }
            self.prefetch_related(cx);
            if announce_locate && missing {
                self.transient_file_notice("无法定位：目标不在该目录中".into(), cx);
            }
        } else {
            self.workspace.selected_rows.clear();
            self.workspace.rows = rows;
        }
        // 列举期间目录又变了（下载落盘/解压等）：补一次刷新，
        // 否则界面会停在跟实际不一致的快照上。
        if self.workspace.watch_dirty {
            self.workspace.watch_dirty = false;
            self.workspace_refresh(cx);
        }
        cx.notify();
    }

    /// 目录列举失败：发布空范围并终止旧快照，保留现有错误文案。
    fn fail_directory_listing(&mut self, e: &str, announce_locate: bool, cx: &mut Context<Self>) {
        self.workspace.listing = false;
        self.workspace.all_rows = Arc::new(Vec::new());
        self.apply_workspace_rows(Vec::new(), None, false, cx);
        self.workspace.rows_epoch = None;
        self.pause_preview();
        self.workspace.status = format!("目录读取失败：{e}");
        if announce_locate {
            self.transient_file_notice("无法定位：上级目录不存在或无法访问".into(), cx);
        }
        if self.workspace.watch_dirty {
            self.workspace.watch_dirty = false;
            self.workspace_refresh(cx);
        }
        cx.notify();
    }

    /// 流式批次：按到达顺序先展示，不做 UI 排序；保留当前选中路径与滚动位置。
    fn publish_stream_batch(&mut self, rows: Vec<SearchHitDto>, cx: &mut Context<Self>) {
        let keep = self
            .workspace
            .selected
            .and_then(|ix| self.workspace.rows.get(ix).map(|h| h.path.clone()));
        self.workspace.all_rows = Arc::new(rows.clone());
        self.workspace.rows_epoch = Some((self.workspace.list_generation, self.workspace.filter_generation));
        let selected = keep
            .as_ref()
            .and_then(|p| rows.iter().position(|h| key(Path::new(&h.path)) == key(Path::new(p))));
        self.workspace.selected = selected;
        self.workspace.selected_rows.clear();
        if let Some(ix) = selected {
            self.workspace.selected_rows.insert(ix);
        }
        let count = rows.len();
        self.workspace.rows = rows.clone();
        self.workspace.table.update(cx, |t, cx| {
            t.delegate_mut().hits = rows;
            t.refresh(cx);
            if let Some(ix) = selected {
                t.set_selected_row(ix, cx);
            } else {
                t.clear_selection(cx);
            }
        });
        self.workspace.status = format!("已加载 {count} 项，读取中…");
        cx.notify();
    }
    /// 进入压缩包（或其中的子目录）：压缩包内只读浏览。
/// 同一压缩包再次导航子目录复用已加载条目表；换压缩包则后台读条目表。
pub(super) fn workspace_navigate_archive(
        &mut self,
        archive_path: PathBuf,
        inner: String,
        focus: Option<String>,
        remember: bool,
        cx: &mut Context<Self>,
    ) {
        let inner = crate::archive_tree::normalize(&inner);
        let archive_display = display_path(&archive_path);
        if self.workspace.mode != ViewMode::Directory {
            self.workspace.suspend_preview = true;
            self.workspace_switch(ViewMode::Directory, cx);
            self.workspace.suspend_preview = false;
        }
        if remember {
            let route = self.current_route();
            self.workspace.history.push(route);
        }
        self.workspace.tag_flat_id = None;
        self.workspace.filter_cancel.store(true, Ordering::Release);
        self.workspace.filter_generation = self.workspace.filter_generation.wrapping_add(1);
        self.workspace.list_cancel.store(true, Ordering::Release);
        self.workspace.list_cancel = Arc::new(AtomicBool::new(false));
        self.workspace.size_fill_cancel.store(true, Ordering::Release);
        self.workspace.size_fill_cancel = Arc::new(AtomicBool::new(false));
        self.workspace.list_generation = self.workspace.list_generation.wrapping_add(1);
        let generation = self.workspace.list_generation;
        self.workspace.operation = None;
        self.cancel_path_edit(cx);
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        self.workspace.show_actions = false;
        self.set_workspace_mode(ViewMode::Directory);
        self.workspace.location = PathBuf::from(&archive_display);
        self.sync_dir_watch();
        let same_archive = self
            .workspace
            .archive
            .as_ref()
            .is_some_and(|a| key(&a.archive_path) == key(&archive_path) && !a.listing.entries.is_empty());
        if same_archive {
            let listing = self
                .workspace
                .archive
                .as_ref()
                .map(|a| a.listing.clone())
                .unwrap_or_default();
            self.workspace.archive = Some(ArchiveCtx {
                archive_path,
                inner: inner.clone(),
                listing: listing.clone(),
            });
            self.update_location_input(cx);
            self.workspace.listing = false;
            let truncated = listing.truncated;
            let rows = crate::archive_tree::rows_for_dir(&archive_display, &listing, &inner);
            self.workspace.status = format!(
                "{} 项 · 压缩包{}（只读浏览）",
                rows.len(),
                if truncated { "（条目已截断）" } else { "" }
            );
            self.set_workspace_rows(rows, focus, false, cx);
            cx.notify();
            return;
        }
        // 新压缩包：先发布空列表，后台读条目表后一次发布。
        self.workspace.listing = true;
        self.workspace.status = "读取压缩包中…".into();
        self.workspace.archive = Some(ArchiveCtx {
            archive_path: archive_path.clone(),
            inner: inner.clone(),
            listing: Arc::new(findx2_archive::ArchiveListing::default()),
        });
        self.update_location_input(cx);
        self.set_workspace_rows(Vec::new(), None, false, cx);
        let cancel = self.workspace.list_cancel.clone();
        cx.spawn(async move |this, cx| {
            let archive_path_bg = archive_path.clone();
            let result = cx
                .background_spawn(async move {
                    if cancel.load(Ordering::Acquire) {
                        return Err("已取消".to_string());
                    }
                    findx2_archive::list(&archive_path_bg, 20000)
                })
                .await;
            this.update(cx, |this, cx| {
                if this.workspace.list_generation != generation {
                    return;
                }
                this.workspace.listing = false;
                match result {
                    Ok(listing) => {
                        let listing = Arc::new(listing);
                        let truncated = listing.truncated;
                        this.workspace.archive = Some(ArchiveCtx {
                            archive_path: archive_path.clone(),
                            inner: inner.clone(),
                            listing: listing.clone(),
                        });
                        this.update_location_input(cx);
                        let rows =
                            crate::archive_tree::rows_for_dir(&archive_display, &listing, &inner);
                        this.workspace.status = format!(
                            "{} 项 · 压缩包{}（只读浏览）",
                            rows.len(),
                            if truncated { "（条目已截断）" } else { "" }
                        );
                        this.set_workspace_rows(rows, focus.clone(), false, cx);
                    }
                    Err(error) => {
                        this.workspace.archive = None;
                        this.workspace.status = format!("压缩包读取失败：{error}");
                        this.set_workspace_rows(Vec::new(), None, false, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
    pub(super) fn workspace_history(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.workspace.scanning && !forward {
            let up = self.workspace.usage_preview.borrow_mut().up();
            if up {
                self.workspace.usage_camera.reset();
                cx.notify();
                return;
            }
        }
        let current = self.current_route();
        let Some(route) = self.workspace.history.travel(current, forward) else {
            return;
        };
        if route.mode == ViewMode::Search {
            self.set_workspace_mode(ViewMode::Search);
            self.workspace.operation = None;
            self.preview_active_selection(cx);
        } else if route.mode == ViewMode::Directory
            && let Some(inner) = route.archive_inner.clone()
        {
            self.workspace_navigate_archive(route.path, inner, route.selected, false, cx);
        } else {
            self.workspace_navigate(route.path, route.mode, route.selected, false, cx);
        }
    }
    pub(super) fn native_window_handle(&self) -> AnyWindowHandle {
        self.workspace.window
    }
    pub(super) fn focus_workspace_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace
            .table
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
    }

    pub(super) fn file_navigation_focused(&self, window: &Window, cx: &App) -> bool {
        self.focus.is_focused(window)
            || self.table.read(cx).focus_handle(cx).is_focused(window)
            || self
                .workspace
                .table
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self.workspace.usage_map_focus.is_focused(window)
    }
    /// Keep file commands out of all editors and IME composition, even when
    /// an Input action bubbles to the window after handling a keystroke.
    pub(super) fn text_edit_active(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if crate::interaction_logic::file_commands_blocked(
            false,
            false,
            self.settings_page.is_some()
                || self.workspace.operation.is_some()
                || self.workspace.editing_path,
        ) {
            return true;
        }
        // 标签新建/重命名浮层的输入必须算进「正在编辑」，否则 capture_key_down
        // 里的 type-ahead 会把字母吞掉，表现为「新建标签打不上字」。
        for input in [
            self.search.clone(),
            self.workspace.path.clone(),
            self.workspace.filter_input.clone(),
            self.tag_name_input.clone(),
            self.command_palette_query.clone(),
        ] {
            let focused = input.read(cx).focus_handle(cx).is_focused(window);
            let composing = input.update(cx, |i, cx| i.marked_text_range(window, cx).is_some());
            if crate::interaction_logic::file_commands_blocked(focused, composing, false) {
                return true;
            }
        }
        // 双栏的独立筛选框同样属于文本编辑，不能被首字母跳转抢键。
        if let Some(dual) = &self.dual {
            let input = dual.filter_input.clone();
            let focused = input.read(cx).focus_handle(cx).is_focused(window);
            let composing = input.update(cx, |i, cx| i.marked_text_range(window, cx).is_some());
            if crate::interaction_logic::file_commands_blocked(focused, composing, false) {
                return true;
            }
        }
        // 浮层已打开时即便焦点短暂漂移，也先别让列表快捷键/首字母跳转抢键。
        if self.tag_editor.is_some() || self.command_palette_open {
            return true;
        }
        false
    }
    pub(super) fn workspace_up(&mut self, cx: &mut Context<Self>) {
        // 远程位置：上移在远端路径内回上级；主机根再上移回本地根/主页。
        if let Some(url) = self.remote_url_of_location() {
            if let Some(parent) = url.parent() {
                let focus = Some(url.to_url_string());
                self.workspace_navigate_remote(parent.to_url_string(), focus, true, cx);
            } else {
                self.workspace_navigate(PathBuf::from(HOME_PATH), ViewMode::Usage, None, true, cx);
            }
            return;
        }
        // 虚拟文件夹是平铺集合，没有文件系统上级。
        if self.virtual_id_of_location().is_some() {
            return;
        }
        // 归档虚拟目录：上移先在归档内回上级；已在归档根则退回压缩包所在物理目录。
        if let Some(archive) = self.workspace.archive.clone() {
            let archive_display = display_path(&archive.archive_path);
            if let Some((parent_inner, _)) = archive.inner.rsplit_once('/') {
                let focus = Some(crate::archive_tree::display_in_archive(
                    &archive_display,
                    &archive.inner,
                ));
                self.workspace_navigate_archive(
                    archive.archive_path,
                    parent_inner.to_string(),
                    focus,
                    true,
                    cx,
                );
            } else if !archive.inner.is_empty() {
                self.workspace_navigate_archive(archive.archive_path, String::new(), None, true, cx);
            } else if let Some(parent) = archive.archive_path.parent().map(Path::to_path_buf) {
                let focus = Some(archive_display);
                self.workspace_navigate(parent, ViewMode::Directory, focus, true, cx);
            }
            return;
        }
        if self.workspace.mode == ViewMode::Usage && is_home_path(&self.workspace.location) {
            return;
        }
        if self.workspace.scanning {
            let up = self.workspace.usage_preview.borrow_mut().up();
            if up {
                self.workspace.usage_camera.reset();
                cx.notify();
                return;
            }
        }
        let path = if self.workspace.mode == ViewMode::Search {
            self.active_workspace_hit()
                .and_then(|h| PathBuf::from(h.path).parent().map(Path::to_path_buf))
        } else {
            self.workspace.location.parent().map(Path::to_path_buf)
        };
        if let Some(p) = path {
            let focus = Some(display_path(&self.workspace.location));
            let mode = if self.workspace.mode == ViewMode::Search {
                ViewMode::Directory
            } else {
                self.workspace.mode
            };
            self.workspace_navigate(p, mode, focus, true, cx);
        } else if self.workspace.mode == ViewMode::Usage && self.workspace.engine_usage {
            // Volume roots have no filesystem parent; their parent is home.
            self.workspace_navigate(PathBuf::from(HOME_PATH), ViewMode::Usage, None, true, cx);
        }
    }
    pub(super) fn workspace_refresh(&mut self, cx: &mut Context<Self>) {
        self.reset_selected_identity_baselines();
        self.identity_key = None;
        self.selected_identity = None;
        self.identity_generation = self.identity_generation.wrapping_add(1);
        self.identity_pending = false;
        self.identity_error = None;
        if self.workspace.mode == ViewMode::Search {
            self.run_search(cx);
        } else if self.workspace.mode == ViewMode::Usage {
            // F5/刷新 is an explicit gesture; navigation alone only loads cache.
            if is_home_path(&self.workspace.location) {
                self.workspace.engine_cancel.store(true, Ordering::Release);
                self.workspace.engine_busy = false;
                self.load_home_overview(cx);
            } else {
                self.start_workspace_scan(true, cx);
            }
        } else if let Some(url) = self.remote_url_of_location() {
            let focus = self.active_workspace_hit().map(|h| h.path);
            crate::remote::invalidate_directory_cache();
            self.workspace_navigate_remote(url.to_url_string(), focus, false, cx);
        } else if let Some(id) = self.virtual_id_of_location() {
            let focus = self.active_workspace_hit().map(|h| h.path);
            self.workspace_navigate_virtual(crate::remote::virtual_location(&id), focus, false, cx);
        } else if let Some(tag_id) = self.workspace.tag_flat_id.clone() {
            self.reload_tag_flat_tab(&tag_id, cx);
        } else if let Some(archive) = self.workspace.archive.clone() {
            let focus = self.active_workspace_hit().map(|h| h.path);
            // 清掉旧条目表，强制重读压缩包目录索引。
            self.workspace.archive = None;
            self.workspace_navigate_archive(archive.archive_path, archive.inner, focus, false, cx);
        } else {
            let p = self.workspace.location.clone();
            let focus = self.active_workspace_hit().map(|h| h.path);
            self.workspace.cache.remove(&key(&p));
            self.workspace_navigate(p, ViewMode::Directory, focus, false, cx);
        }
    }

    /// 需要挂目录监听的路径：目录模式的当前目录 + 每个目录标签页（虚拟平铺页不监听）。
    /// 历史/搜索/占用页不挂；本机判断与去重由 `WatchHub::sync` 负责。
    fn watch_targets(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if self.workspace.mode == ViewMode::Directory
            && self.workspace.tag_flat_id.is_none()
            && self.workspace.archive.is_none()
            && !crate::remote::is_remote_path(&display_path(&self.workspace.location))
            && !crate::remote::is_virtual_path(&display_path(&self.workspace.location))
        {
            out.push(self.workspace.location.clone());
        }
        for tab in &self.workspace.tabs {
            if tab.tag_flat_id.is_none()
                && tab.archive.is_none()
                && !crate::remote::is_remote_path(&display_path(&tab.location))
                && !crate::remote::is_virtual_path(&display_path(&tab.location))
            {
                out.push(tab.location.clone());
            }
        }
        out
    }

    /// 让监听集合与当前打开的目录对齐（导航、切/开/关标签时调用）。
    pub(super) fn sync_dir_watch(&mut self) {
        let targets = self.watch_targets();
        self.workspace.watch.sync(&targets);
    }

    /// 启动目录监听的 UI 轮询任务（整个窗口生命周期一条）。事件先去抖，
    /// 这里每 80 ms 取一批；窗口销毁时通道断开，任务自然退出。
    pub(super) fn start_dir_watch_task(&mut self, cx: &mut Context<Self>) {
        let Some(rx) = self.workspace.watch.take_events() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            loop {
                loop {
                    match rx.try_recv() {
                        Ok(dir) => {
                            let alive = this
                                .update(cx, |this, cx| this.on_directory_changed(dir, cx))
                                .is_ok();
                            if !alive {
                                return;
                            }
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                    }
                }
                cx.background_spawn(async { std::thread::sleep(crate::watcher::POLL) })
                    .await;
            }
        })
        .detach();
    }

    /// 某个被监听目录发生了变更：先让它的列举缓存失效（其它标签页切回时重新读），
    /// 若就是当前正在看的目录且没有列举/地址编辑在进行，则就地刷新（保留选中项）。
    fn on_directory_changed(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let k = key(&dir);
        self.workspace.cache.remove(&k);
        if self.workspace.mode != ViewMode::Directory
            || self.workspace.tag_flat_id.is_some()
            || self.workspace.archive.is_some()
            || self.workspace.editing_path
            // 本应用正在执行文件操作（改名/删除确认/新建…）：由操作自身的回调刷新，
            // 这里不插队，避免导航把 `operation` 清掉。
            || self.workspace.operation.is_some()
            || key(&self.workspace.location) != k
        {
            return;
        }
        if self.workspace.listing {
            self.workspace.watch_dirty = true;
            return;
        }
        self.workspace_refresh(cx);
    }
    pub(in crate::ui) fn workspace_analyze_selected(&mut self, cx: &mut Context<Self>) {
        let path = self
            .active_workspace_hit()
            .map(|hit| {
                if hit.is_directory {
                    PathBuf::from(hit.path)
                } else {
                    PathBuf::from(hit.path)
                        .parent()
                        .unwrap_or(Path::new("C:\\"))
                        .to_path_buf()
                }
            })
            .unwrap_or_else(|| self.workspace.location.clone());
        self.workspace.usage_focus = None;
        self.workspace_navigate(path, ViewMode::Usage, None, true, cx);
        // Root preparation is not permission to start scanning.
    }
    pub(super) fn workspace_reveal(&mut self, cx: &mut Context<Self>) {
        if let Some(h) = self.active_workspace_hit() {
            self.reveal_in_directory(&h, cx);
        } else {
            self.transient_file_notice("无法定位：没有选中的文件".into(), cx);
        }
    }
    pub(super) fn reveal_in_directory(&mut self, hit: &SearchHitDto, cx: &mut Context<Self>) {
        let Some(parent) = crate::interaction_logic::locate_parent(&hit.path) else {
            self.transient_file_notice("无法定位：没有上级目录".into(), cx);
            return;
        };
        self.workspace.reveal_focus = Some(hit.path.clone());
        self.workspace_navigate(PathBuf::from(parent), ViewMode::Directory, Some(hit.path.clone()), true, cx);
    }
    pub(super) fn workspace_open_hit(&mut self, hit: SearchHitDto, cx: &mut Context<Self>) {
        if self.workspace.mode == ViewMode::Usage {
            self.workspace_enter(cx);
            return;
        }
        if self.workspace.archive.is_some() {
            self.activate_archive_hit(hit, cx);
            return;
        }
        if crate::remote::is_remote_path(&hit.path) {
            if hit.is_directory {
                self.workspace_navigate(PathBuf::from(&hit.path), ViewMode::Directory, None, true, cx);
            } else {
                self.open_remote_file(hit, cx);
            }
            return;
        }
        if hit.is_directory {
            self.workspace_navigate(hit.path.into(), ViewMode::Directory, None, true, cx);
        } else if findx2_archive::is_archive_name(&hit.name) {
            // 压缩包当文件夹进入（只读浏览条目）。
            self.workspace_navigate(PathBuf::from(&hit.path), ViewMode::Directory, None, true, cx);
        } else {
            self.activate_system_file(hit, cx);
        }
    }
    /// 归档视图内激活行：目录进入归档子目录；文件在 Space 浮层预览该条目。
    pub(super) fn activate_archive_hit(&mut self, hit: SearchHitDto, cx: &mut Context<Self>) {
        let Some(archive) = self.workspace.archive.clone() else {
            return;
        };
        let archive_display = display_path(&archive.archive_path);
        if hit.is_directory {
            if let Some(inner) = crate::archive_tree::inner_from_display(&archive_display, &hit.path)
            {
                self.workspace_navigate_archive(
                    archive.archive_path.clone(),
                    inner,
                    None,
                    true,
                    cx,
                );
            }
            return;
        }
        let Some(inner) = crate::archive_tree::inner_from_display(&archive_display, &hit.path) else {
            return;
        };
        let Some(entry) = archive
            .listing
            .entries
            .iter()
            .find(|e| crate::archive_tree::normalize(&e.path) == inner)
            .cloned()
        else {
            self.transient_file_notice("归档条目已变化，按 F5 刷新后重试".into(), cx);
            return;
        };
        self.open_archive_entry_for(archive.archive_path.clone(), entry, cx);
    }
    fn clear_directory_filter(&mut self, cx: &mut Context<Self>) {
        self.workspace.filter_cancel.store(true, Ordering::Release);
        self.workspace.filter_generation = self.workspace.filter_generation.wrapping_add(1);
        self.workspace.filter_text.clear();
        let input = self.workspace.filter_input.clone();
        let _ = self.workspace.window.update(cx, move |_, window, cx| {
            input.update(cx, |input, cx| input.set_value(String::new(), window, cx));
        });
    }
    pub(super) fn workspace_enter(&mut self, cx: &mut Context<Self>) {
        if self.workspace.mode == ViewMode::Usage {
            if let Some(index) = self.active_workspace_hit().and_then(|hit| {
                self.workspace
                    .scan_lookup
                    .get(&key(Path::new(&hit.path)))
                    .copied()
            }) {
                self.select_usage_node(index, true, cx);
            } else if let Some(hit)=self.active_workspace_hit().filter(|h|h.is_directory){
                self.workspace_navigate(hit.path.into(),ViewMode::Usage,None,true,cx);
            }
            return;
        }
        if let Some(h) = self.active_workspace_hit() {
            if self.workspace.archive.is_some() {
                self.activate_archive_hit(h, cx);
                return;
            }
            if crate::remote::is_remote_path(&h.path) {
                if h.is_directory {
                    self.workspace_navigate(
                        PathBuf::from(&h.path),
                        ViewMode::Directory,
                        None,
                        true,
                        cx,
                    );
                } else {
                    self.open_remote_file(h, cx);
                }
                return;
            }
            if h.is_directory {
                let mode = if self.workspace.mode == ViewMode::Usage {
                    ViewMode::Usage
                } else {
                    ViewMode::Directory
                };
                self.workspace_navigate(h.path.into(), mode, None, true, cx);
            } else if findx2_archive::is_archive_name(&h.name) {
                self.workspace_navigate(PathBuf::from(&h.path), ViewMode::Directory, None, true, cx);
            } else {
                self.activate_system_file(h, cx);
            }
        }
    }
    pub(in crate::ui) fn workspace_select(&mut self, ix: usize, cx: &mut Context<Self>) {
        if !self.file_rows_current(false) || ix >= self.workspace.rows.len() {
            return;
        }
        self.typeahead_suggest = None;
        self.record_single_selection(false, Some(ix));
        self.workspace.selected = Some(ix);
        self.workspace.operation = None;
        if let Some(dual) = self.dual.as_mut() {
            dual.active = false;
        }
        self.preview_active_selection(cx);
    }
    pub(super) fn workspace_move_selection(&mut self, key: ResultNavKey, cx: &mut Context<Self>) {
        if !self.file_rows_current(false) { return; }
        if let Some(ix) =
            move_result_selection(self.workspace.selected, key, self.workspace.rows.len())
        {
            self.workspace_select(ix, cx);
            self.workspace.table.update(cx, |t, cx| {
                t.set_selected_row(ix, cx);
                t.scroll_to_row(ix, cx);
            });
        }
    }
    fn select_usage_node(&mut self, index: usize, enter: bool, cx: &mut Context<Self>) {
        if !self.usage_scene_interactive() {
            return;
        }

        let Some(scan) = self.workspace.scan.as_ref() else {
            return;
        };
        let Some(n) = scan.nodes.get(index) else {
            return;
        };
        let path = display_path(&n.path);
        let directory = n.directory;
        if enter && self.workspace.usage_blocked_paths.contains(&key(&n.path)) {
            self.workspace.scan_status="目录身份存在冲突，保留原汇总且未展开；未选择或合并任何冲突记录".into();
            cx.notify();return;
        }
        if self.workspace.engine_usage && enter && directory {
            self.workspace_navigate(PathBuf::from(&path), ViewMode::Usage, None, true, cx);
            return;
        }
        self.workspace.usage_focus = Some(path.clone());
        self.workspace.usage_scene_selected = Some(index);
        self.workspace.inspector_pin=None;
        self.inspector_select(index,cx);
        if let Some(ix) = self
            .workspace
            .rows
            .iter()
            .position(|h| key(Path::new(&h.path)) == key(Path::new(&path)))
        {
            self.workspace_select(ix, cx);
            self.workspace.table.update(cx, |t, cx| {
                t.set_selected_row(ix, cx);
                t.scroll_to_row(ix, cx);
            });
        }
        match crate::usage_view::activation(enter, directory) {
            crate::usage_view::Activation::Select => cx.notify(),
            crate::usage_view::Activation::Drill => {
                self.workspace.usage_focus = None;
                self.workspace_navigate(path.into(), ViewMode::Usage, None, true, cx);
            }
            crate::usage_view::Activation::Preview => {
                // Enter and double-click share this path. A map never executes a file.
                // Usage activation must stay on the map. Revealing in Files is
                // an explicit context-menu action, never an implicit preview step.
                self.preview_force = Some(ForceState::Show);
                self.preview_active_selection(cx);
            }
        }
    }
    #[cfg(debug_assertions)]
    fn usage_fixture_commands(&mut self, cx: &mut Context<Self>) {
        if self.session.read(cx).live || crate::isolation::development_var_os("FINDX_NATIVE_FIXTURE_LOCK").is_none() {
            return;
        }
        let Some(path) = crate::isolation::development_var_os("FINDX_NATIVE_USAGE_FIXTURE_COMMANDS") else {
            return;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            return;
        };
        if meta.len() > 16384 {
            return;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        for command in text
            .lines()
            .skip(self.workspace.usage_fixture_seen)
            .collect::<Vec<_>>()
        {
            self.workspace.usage_fixture_seen += 1;
            match command {
                "depth+" => {
                    self.adjust_usage_depth(1,cx);
                }
                "depth-" => {
                    self.adjust_usage_depth(-1,cx);
                }
                c if c.starts_with("path:") => {
                    self.workspace_navigate(PathBuf::from(&c[5..]), ViewMode::Usage, None, true, cx)
                }
                c if c.starts_with("directory:") => self.workspace_navigate(
                    PathBuf::from(&c[10..]),
                    ViewMode::Directory,
                    None,
                    true,
                    cx,
                ),
                c if c.starts_with("filter:") => {
                    let input = self.workspace.filter_input.clone();
                    let value = c[7..].to_string();
                    let _ = self.workspace.window.update(cx, move |_, w, cx| {
                        input.update(cx, |i, cx| i.set_value(value, w, cx))
                    });
                    self.directory_filter_changed(false, cx);
                }
                c if c.starts_with("search:") => {
                    self.workspace_switch(ViewMode::Search,cx);
                    let input=self.search.clone();let value=c[7..].to_string();
                    let _=self.workspace.window.update(cx,move|_,w,cx|input.update(cx,|i,cx|i.set_value(value,w,cx)));
                }
                "preview-show" => {
                    self.preview_force=Some(ForceState::Show);
                    self.preview_active_selection(cx);cx.notify();
                }
                "select-first" if self.workspace.mode == ViewMode::Search => {
                    self.set_selected(Some(0),cx);
                    self.table.update(cx,|t,cx|t.set_selected_row(0,cx));cx.notify();
                }
                "select-first" => {
                    self.workspace_select(0, cx);
                    self.workspace
                        .table
                        .update(cx, |t, cx| t.set_selected_row(0, cx));
                    cx.notify();
                }
                "select-last" => {
                    let ix = self.workspace.rows.len().saturating_sub(1);
                    self.workspace_select(ix, cx);
                    self.workspace.table.update(cx, |t, cx| {
                        t.set_selected_row(ix, cx);
                        t.scroll_to_row(ix, cx);
                    });
                    cx.notify();
                }
                "refresh-directory" => self.workspace_refresh(cx),
                "zoom" => self.zoom_usage_center(1.3, cx),
                "reset" => {
                    self.workspace.usage_camera.reset();
                    cx.notify();
                }
                "drill" => {
                    let id = self.workspace.usage_preview.borrow().first_child();
                    if let Some(id) = id {
                        self.workspace.usage_preview.borrow_mut().enter(id);
                        self.workspace.usage_camera.reset();
                        cx.notify();
                    }
                }
                "up" => self.workspace_up(cx),
                "cancel" => {
                    if self.workspace.engine_usage {
                        self.cancel_engine_usage(cx);
                        continue;
                    }
                    self.workspace.scan_cancel.store(true, Ordering::Release);
                    self.workspace.scan_status = "正在取消；已测部分将保留".into();
                    cx.notify();
                }
                _ => {}
            }
            eprintln!("usage_fixture command={command}");
        }
    }
    fn cancel_engine_usage(&mut self, cx: &mut Context<Self>) {
        let pending=self.workspace.usage_depth_pending || self.workspace.usage_pending_from.is_some();
        self.workspace.usage_depth_pending=false;
        self.workspace.usage_pending_direction=0;

        self.workspace.engine_cancel.store(true, Ordering::Release);
        self.workspace.scan_generation = self.workspace.scan_generation.wrapping_add(1);
        self.workspace.engine_busy = false;
        self.workspace.engine_checked = false;
        if pending {
            if let Some(history)=self.workspace.usage_pending_history.take(){self.workspace.history=history;}
            crate::usage_view::cancel_pending_layout(&mut self.workspace.usage_scene_generation);
            if let (Some(scan),Some(scene))=(self.workspace.usage_scene_scan.clone(),self.workspace.usage_scene.clone()) {
                if let Ok(lookup)=fallible_usage_lookup(&scan) {
                    self.workspace.location=scan.nodes[scene.key.root].path.clone();
                    self.workspace.usage_focus=self.workspace.usage_scene_selected.and_then(|i|scan.nodes.get(i)).map(|n|display_path(&n.path));
                    self.workspace.scan_lookup=lookup;
                    self.workspace.scan=Some(scan.clone());
                    self.workspace.usage_tree_revision=scene.key.scan;
                    self.workspace.usage_scene_key=Some(scene.key.clone());
                    self.workspace.usage_loaded_depth=self.workspace.usage_scene_loaded_depth;
                    self.workspace.usage_more_depth=self.workspace.usage_scene_more_depth;
                    self.workspace.usage_blocked_paths=self.workspace.usage_scene_blocked_paths.clone();
                    self.workspace.engine_generation=scan.logical_generation;
                    self.workspace.engine_next=self.workspace.usage_scene_next;
                    self.workspace.usage_pending_from=None;
                    self.update_location_input(cx);
                    self.show_scanned_directory(self.workspace.usage_focus.clone(),cx);
                }
            } else {
                self.workspace.scan=None;
                self.workspace.scan_lookup.clear();
                self.workspace.usage_scene_key=None;
                self.workspace.usage_loaded_depth=1;
                self.workspace.usage_blocked_paths.clear();
            }
        }
        self.workspace.scan_status = "已取消索引目录请求；刷新可重试".into();
        cx.notify();
    }
    fn select_engine_usage_source(&mut self, cx: &mut Context<Self>) {
        self.workspace.scan_cancel.store(true, Ordering::Release);
        self.workspace.scanning = false;
        self.workspace.active_scan_root = None;
        self.workspace.scan_generation = self.workspace.scan_generation.wrapping_add(1);
        self.workspace.engine_usage = true;
        self.workspace.usage_pending_from = None;
        self.workspace.engine_checked = false;
        self.workspace.engine_busy = false;
        self.workspace.engine_generation = None;
        let old = self.workspace.scan.take();
        let lookup = std::mem::take(&mut self.workspace.scan_lookup);
        self.workspace.usage_scene = None;
        self.workspace.usage_scene_scan = None;
        self.workspace.usage_scene_key = None;
        self.workspace.usage_transition = None;
        self.workspace.usage_scene_generation += 1;
        cx.background_executor()
            .spawn(async move {
                drop(old);
                drop(lookup);
            })
            .detach();
        if is_home_path(&self.workspace.location) {
            self.load_home_overview(cx);
        } else {
            self.load_engine_usage(false, cx);
        }
        cx.notify();
    }
    pub(super) fn adjust_usage_depth(&mut self, step:isize,cx:&mut Context<Self>) {
        if is_home_path(&self.workspace.location) {
            // The overview is always one level (volumes); depth is meaningless here.
            return;
        }
        let target=(self.workspace.usage_depth as isize+step).clamp(1,6) as usize;
        if target==self.workspace.usage_depth{return}
        self.workspace.usage_depth=target;
        self.session.update(cx,|session,cx|{session.prefs.usage_preferred_depth=target;crate::session::persist_prefs(session.prefs.clone(),cx);});
        if self.workspace.scanning || !self.workspace.engine_usage || (target<=self.workspace.usage_loaded_depth && !self.workspace.engine_busy){
            self.workspace.usage_depth_pending=false;cx.notify();return;
        }
        self.workspace.usage_depth_pending=true;
        self.workspace.engine_cancel.store(true,Ordering::Release);
        self.workspace.engine_busy=false;
        self.load_engine_usage(false,cx);
        cx.notify();
    }
    fn refresh_usage_volume(&mut self,cx:&mut Context<Self>){
        if self.workspace.mode != ViewMode::Usage{return}
        if is_home_path(&self.workspace.location) {
            // Capacity for each volume tile fills in gradually, not one virtual path.
            self.refresh_home_volumes(cx);
            return;
        }
        let Some(query)=self.workspace.usage_volume.begin(&self.workspace.location)else{return};
        let path=query.path.clone();
        let worker=cx.background_executor().spawn(async move{crate::usage_volume::query(&path)});
        cx.spawn(async move|this,cx|{let result=worker.await;let _=this.update(cx,|this,cx|{this.workspace.usage_volume.finish(query,result);cx.notify();});}).detach();
    }
    /// Volumes for the home overview, in stable sorted order.
    fn available_volume_roots(&self, cx: &App) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = {
            let session_roots = self.session.read(cx).available_roots.clone();
            let list = if session_roots.is_empty() {
                crate::prefs::list_available_roots()
            } else {
                session_roots
            };
            list.into_iter().map(PathBuf::from).collect()
        };
        roots.sort_by(|a, b| {
            display_path(a)
                .to_ascii_lowercase()
                .cmp(&display_path(b).to_ascii_lowercase())
        });
        roots.dedup_by(|a, b| key(a) == key(b));
        roots
    }
    /// System capacity for home tiles fills in gradually: one outstanding OS
    /// query at most, the rest on later ticks. Never blocks the overview.
    fn refresh_home_volumes(&mut self, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Usage || !is_home_path(&self.workspace.location) {
            return;
        }
        for root in self.available_volume_roots(cx) {
            if self.workspace.usage_volume.get(&root).is_some() {
                continue;
            }
            let Some(query) = self.workspace.usage_volume.begin(&root) else {
                return;
            };
            let path = query.path.clone();
            let worker = cx
                .background_executor()
                .spawn(async move { crate::usage_volume::query(&path) });
            cx.spawn(async move |this, cx| {
                let result = worker.await;
                let _ = this.update(cx, |this, cx| {
                    this.workspace.usage_volume.finish(query, result);
                    cx.notify();
                });
            })
            .detach();
            return;
        }
    }
    /// Home ("此电脑") overview: one tile per volume root, sized by each
    /// volume's indexed logical total. One small page per volume (root totals
    /// only); a volume that fails is skipped and the scene is marked partial.
    fn load_home_overview(&mut self, cx: &mut Context<Self>) {
        self.refresh_home_volumes(cx);
        if self.workspace.engine_busy {
            return;
        }
        self.workspace.engine_busy = true;
        self.workspace.engine_cancel.store(true, Ordering::Release);
        self.workspace.engine_cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.workspace.engine_cancel.clone();
        self.workspace.scan_generation = self.workspace.scan_generation.wrapping_add(1);
        let request_started = std::time::Instant::now();
        let request_generation = self.workspace.scan_generation;
        let requested = self.workspace.location.clone();
        let roots = self.available_volume_roots(cx);
        let page_cache = self.workspace.usage_page_cache.clone();
        let session = self.session.read(cx);
        let ipc = session.ipc.clone();
        let endpoint = session.endpoint.clone();
        cx.spawn(async move |this, cx| {
            let result: Result<(crate::disk_usage::Scan, usize), String> = async {
                let mut scans = Vec::new();
                let mut failed = 0usize;
                let mut requests = 0usize;
                let mut first_error: Option<String> = None;
                for root in &roots {
                    crate::indexed_usage::ensure_not_cancelled(&cancel)?;
                    let path = display_path(root);
                    let response = ipc
                        .request_cancellable(
                            endpoint.clone(),
                            findx2_ipc::IpcRequest::UsageChildren {
                                path: path.clone(),
                                expected: None,
                                after: None,
                                max_bytes: 48 * 1024,
                            },
                            cancel.clone(),
                        )
                        .await
                        .map_err(|_| "全览请求已取消".to_string())??;
                    let page = match response {
                        findx2_ipc::IpcResponse::UsageChildrenResult { page } => page,
                        findx2_ipc::IpcResponse::Error { message } => {
                            failed += 1;
                            first_error = first_error.or(Some(message));
                            continue;
                        }
                        _ => {
                            failed += 1;
                            first_error = first_error.or(Some("全览响应不兼容".into()));
                            continue;
                        }
                    };
                    if !page.root.directory {
                        failed += 1;
                        continue;
                    }
                    requests += 1;
                    // Two levels per volume (volume → top dirs): the same
                    // bounded expansion the per-volume view uses, with its
                    // conflict/partial handling and verified-page cache.
                    let fetch = |path: PathBuf,
                                 after: Option<u32>,
                                 stamp: (u64, u64)| {
                        let ipc = ipc.clone();
                        let endpoint = endpoint.clone();
                        let cancel = cancel.clone();
                        async move {
                            match ipc
                                .request_cancellable(
                                    endpoint,
                                    findx2_ipc::IpcRequest::UsageChildren {
                                        path: display_path(&path),
                                        expected: Some(stamp),
                                        after,
                                        max_bytes: 48 * 1024,
                                    },
                                    cancel,
                                )
                                .await
                                .map_err(|_| "全览子项读取已取消".to_string())??
                            {
                                findx2_ipc::IpcResponse::UsageChildrenResult { page } => {
                                    Ok(page)
                                }
                                findx2_ipc::IpcResponse::Error { message } => Err(message),
                                _ => Err("全览响应不兼容".into()),
                            }
                        }
                    };
                    match crate::indexed_depth::expand(
                        &page,
                        root.clone(),
                        2,
                        page_cache.clone(),
                        cancel.clone(),
                        fetch,
                    )
                    .await
                    {
                        Ok(tree) => {
                            requests += tree.requests;
                            scans.push(tree.scan);
                        }
                        Err(e) if e.contains("取消") || e.contains("cancel") => {
                            return Err(e)
                        }
                        Err(_) => {
                            // Descendant expansion failed; the volume tile
                            // itself (authoritative root totals) still shows.
                            scans.push(crate::indexed_usage::scan_from_page(
                                &page,
                                root.clone(),
                            ));
                        }
                    }
                }
                if scans.is_empty() {
                    return Err(first_error.unwrap_or_else(|| "无可用磁盘索引".into()));
                }
                // Largest first: deterministic treemap before layout sorts.
                scans.sort_by(|a, b| {
                    b.nodes
                        .first()
                        .map(|n| n.logical)
                        .unwrap_or(0)
                        .cmp(&a.nodes.first().map(|n| n.logical).unwrap_or(0))
                });
                let partial = failed > 0 || scans.iter().any(|s| s.partial);
                Ok((
                    crate::indexed_usage::merge_volume_scans(
                        PathBuf::from(HOME_PATH),
                        &scans,
                        partial,
                    ),
                    requests,
                ))
            }
            .await;
            this.update(cx, |this, cx| {
                if crate::isolation::development_var_os("FINDX_NATIVE_USAGE_TRACE").is_some() {
                    eprintln!("home_completion token={} current={} requested={:?} current_path={:?} cancelled={} error={:?} elapsed_ms={}",request_generation,this.workspace.scan_generation,requested,this.workspace.location,cancel.load(Ordering::Acquire),result.as_ref().err(),request_started.elapsed().as_millis());
                }
                if !crate::indexed_usage::request_is_current(
                    this.workspace.scan_generation,
                    request_generation,
                    &this.workspace.location,
                    &requested,
                    cancel.load(Ordering::Acquire),
                ) {
                    return;
                }
                this.workspace.engine_busy = false;
                if !this.workspace.engine_usage
                    || this.workspace.mode != ViewMode::Usage
                    || this.workspace.location != requested
                {
                    return;
                }
                let (scan, requests) = match result {
                    Ok(s) => s,
                    Err(e) => {
                        if this.workspace.usage_pending_from.is_some()
                            || this.workspace.usage_depth_pending
                        {
                            this.cancel_engine_usage(cx);
                        }
                        this.workspace.scan_stale = true;
                        this.workspace.scan_status = format!("全览读取失败：{e}");
                        this.workspace.engine_checked = false;
                        cx.notify();
                        return;
                    }
                };
                this.workspace.engine_checked = true;
                // No single generation covers the aggregate; per-volume reads
                // below always go out with no precondition.
                this.workspace.engine_generation = None;
                this.workspace.engine_next = None;
                this.workspace.usage_loaded_depth = 1;
                this.workspace.usage_more_depth = false;
                this.workspace.usage_blocked_paths = Default::default();
                this.workspace.scan_stale = scan.partial;
                let volumes = scan.nodes.len().saturating_sub(1);
                this.workspace.scan_status = format!(
                    "全览  {volumes} 个磁盘（索引逻辑合计）；双击磁盘进入，面包屑 > 可切换{partial}\n{requests}次索引读取",
                    partial = if scan.partial {
                        "；部分磁盘未就绪"
                    } else {
                        ""
                    },
                );
                match fallible_usage_lookup(&scan) {
                    Ok(lookup) => this.workspace.scan_lookup = lookup,
                    Err(e) => {
                        this.workspace.scan_status = e;
                        cx.notify();
                        return;
                    }
                }
                this.workspace.usage_tree_revision =
                    this.workspace.usage_tree_revision.wrapping_add(1);
                this.workspace.scan = Some(Arc::new(scan));
                // Keep the published pair intact: usage_scene_scan still names
                // the scan the stale scene was built from. The scene handoff
                // swaps both together; swapping early pairs stale tile indices
                // with the new graph and panics on small scenes like home.
                this.workspace.usage_scene_key = None;
                this.workspace.usage_scene_generation += 1;
                let focus = this.workspace.usage_focus.clone();
                this.show_scanned_directory(focus, cx);
                this.workspace.status = "全览显示各盘索引逻辑大小；选中磁盘见右侧系统卷容量".into();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
    fn load_engine_usage(&mut self, next: bool, cx: &mut Context<Self>) {
        self.refresh_usage_volume(cx);
        if self.workspace.engine_busy {
            return;
        }
        self.workspace.engine_busy = true;
        self.workspace.engine_cancel.store(true, Ordering::Release);
        self.workspace.engine_cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.workspace.engine_cancel.clone();
        self.workspace.scan_generation = self.workspace.scan_generation.wrapping_add(1);
        let request_started=std::time::Instant::now();
        let request_generation = self.workspace.scan_generation;
        if crate::isolation::development_var_os("FINDX_NATIVE_USAGE_TRACE").is_some() {
            eprintln!(
                "usage_request start token={} revision={}",
                request_generation, self.workspace.usage_tree_revision
            );
        }
        let path = display_path(&self.workspace.location);
        let requested = self.workspace.location.clone();
        let requested_depth=self.workspace.usage_depth.max(self.workspace.usage_loaded_depth);
        let page_cache=self.workspace.usage_page_cache.clone();
        let session = self.session.read(cx);
        let ipc = session.ipc.clone();
        let endpoint = session.endpoint.clone();
        let checked = self.workspace.engine_checked;
        let expected = if next {
            self.workspace.engine_generation
        } else {
            None
        };
        let after = if next {
            self.workspace.engine_next
        } else {
            None
        };
        cx.spawn(async move |this, cx| {
            let result = async {
                if !checked {
                    // 占用树按需构建：首次进入占用页时服务要扫全量条目，约 1-3 秒。
                    // 这段时间返回“正在初始化”，客户端应等待并重试，而不是报不支持。
                    let mut attempts = 0u32;
                    loop {
                        match ipc
                            .request_cancellable(endpoint.clone(), findx2_ipc::IpcRequest::UsageCapabilities, cancel.clone())
                            .await
                            .map_err(|_| "用量能力请求已取消".to_string())??
                        {
                            findx2_ipc::IpcResponse::UsageCapabilitiesResult {
                                logical_tree: 1,
                                ..
                            } => break,
                            findx2_ipc::IpcResponse::UsageCapabilitiesResult { reason, .. }
                                if reason.as_deref().is_some_and(|r| r.contains("初始化"))
                                    && attempts < 40 =>
                            {
                                attempts += 1;
                                cx.background_executor()
                                    .timer(std::time::Duration::from_millis(500))
                                    .await;
                            }
                            findx2_ipc::IpcResponse::UsageCapabilitiesResult { reason, .. } => {
                                return Err(reason.unwrap_or_else(|| {
                                    "当前引擎未启用目录占用统计；可选择本地实测（不会自动更新服务）"
                                        .to_string()
                                }))
                            }
                            _ => return Err(
                                "当前引擎不支持目录占用接口；需更新引擎，或选择本地实测（不会自动更新服务）"
                                    .to_string(),
                            ),
                        }
                    }
                }
                let mut page_cursor = crate::indexed_usage::UsagePageCursor {
                    expected,
                    after,
                    restarts: 0,
                };
                loop {
                    let attempt: Result<_, String> = async {
                        let mut guard = crate::indexed_usage::EmptyPageGuard::new(
                            page_cursor.expected,
                            page_cursor.after,
                        );
                        let mut cursor = page_cursor.after;
                        let mut stamp = page_cursor.expected;
                        loop {
                            crate::indexed_usage::ensure_not_cancelled(&cancel)?;
                            let response = ipc
                                .request_cancellable(
                                    endpoint.clone(),
                                    findx2_ipc::IpcRequest::UsageChildren {
                                        path: path.clone(),
                                        expected: stamp,
                                        after: cursor,
                                        max_bytes: 48 * 1024,
                                    },
                                    cancel.clone(),
                                )
                                .await
                                .map_err(|_| "usage request cancelled".to_string())??;
                            crate::indexed_usage::ensure_not_cancelled(&cancel)?;
                            let page = match response {
                                findx2_ipc::IpcResponse::UsageChildrenResult { page } => page,
                                findx2_ipc::IpcResponse::Error { message } => return Err(message),
                                _ => return Err("incompatible indexed usage response".into()),
                            };
                            if let Some(next) = guard.follow(&page)? {
                                stamp = Some((page.epoch, page.generation));
                                cursor = Some(next);
                            } else {
                                let tree = crate::indexed_depth::expand(
                                    &page,
                                    requested.clone(),
                                    requested_depth,
                                    page_cache.clone(),
                                    cancel.clone(),
                                    |path, after, stamp| {
                                        let ipc = ipc.clone();
                                        let endpoint = endpoint.clone();
                                        let cancel = cancel.clone();
                                        async move {
                                            match ipc
                                                .request_cancellable(
                                                    endpoint,
                                                    findx2_ipc::IpcRequest::UsageChildren {
                                                        path: display_path(&path),
                                                        expected: Some(stamp),
                                                        after,
                                                        max_bytes: 48 * 1024,
                                                    },
                                                    cancel,
                                                )
                                                .await
                                                .map_err(|_| {
                                                    "usage descendant request cancelled".to_string()
                                                })??
                                            {
                                                findx2_ipc::IpcResponse::UsageChildrenResult {
                                                    page,
                                                } => Ok(page),
                                                findx2_ipc::IpcResponse::Error { message } => {
                                                    Err(message)
                                                }
                                                _ => Err("incompatible descendant response".into()),
                                            }
                                        }
                                    },
                                )
                                .await?;
                                return Ok((page, guard.skipped(), tree));
                            }
                        }
                    }
                    .await;
                    match attempt {
                        Err(e) => {
                            let (next, decision) = page_cursor.restart_after(&e);
                            match decision {
                                crate::indexed_usage::GenerationRetry::Again(delay) => {
                                    page_cursor = next;
                                    cx.background_executor().timer(delay).await;
                                    if cancel.load(Ordering::Acquire) {
                                        break Err(e);
                                    }
                                }
                                crate::indexed_usage::GenerationRetry::Exhausted
                                | crate::indexed_usage::GenerationRetry::Other => break Err(e),
                            }
                        }
                        ok => break ok,
                    }
                }
            }
            .await;
            this.update(cx, |this, cx| {
                if crate::isolation::development_var_os("FINDX_NATIVE_USAGE_TRACE").is_some() {
                    eprintln!("usage_completion token={} current={} requested={:?} current_path={:?} cancelled={} error={:?} elapsed_ms={}",request_generation,this.workspace.scan_generation,requested,this.workspace.location,cancel.load(Ordering::Acquire),result.as_ref().err(),request_started.elapsed().as_millis());
                }
                if !crate::indexed_usage::request_is_current(
                    this.workspace.scan_generation, request_generation,
                    &this.workspace.location, &requested,
                    cancel.load(Ordering::Acquire),
                ) { return; }
                this.workspace.engine_busy = false;
                if !this.workspace.engine_usage
                    || this.workspace.mode != ViewMode::Usage
                    || this.workspace.location != requested
                {
                    return;
                }
                let (page,skipped_empty,tree) = match result {
                    Ok(p) => p,
                    Err(e) => {
                        // A terminal error ends pending navigation too. Reuse the
                        // cancellation rollback to restore the whole last published
                        // scene/path/inspector, then retain the genuine error.
                        if this.workspace.usage_pending_from.is_some() || this.workspace.usage_depth_pending {
                            this.cancel_engine_usage(cx);
                        }
                        this.workspace.scan_stale = !e.contains("不支持");
                        this.workspace.scan_status = if crate::indexed_usage::is_usage_generation_restart(&e) {
                            crate::indexed_usage::GENERATION_RESTART_MESSAGE.to_string()
                        } else {
                            format!("目录读取失败：{e}")
                        };
                        if crate::isolation::development_var_os("FINDX_NATIVE_USAGE_TRACE").is_some() {
                            eprintln!("usage_navigation_failed requested={:?} error={}",requested,e);
                        }
                        this.workspace.engine_checked = false;
                        cx.notify();
                        return;
                    }
                };
                this.workspace.engine_checked = true;
                // Health can change without a namespace generation: never hide
                // journal/backfill failures behind the unchanged-tree fast path.
                let degraded = page.watch_error.is_some() || page.metadata_error.is_some() || tree.issue.is_some();
                this.workspace.scan_stale = degraded;
                this.workspace.scan_status = format!(
                    "索引逻辑\n{}\n元数据待验 {}\n{}\ng{}\n{}",
                    if page.next.is_some() {
                        "当前分页，尚有子项"
                    } else {
                        "当前层完整"
                    },
                    page.root.unknown,
                    if degraded {
                        "监控/元数据未就绪或降级"
                    } else {
                        "监控未报告错误（不代表全量新鲜）"
                    },
                    page.generation,
                    page.state
                );
                if skipped_empty>0 {this.workspace.scan_status.push_str(&format!(" [{} empty pages skipped; continuation retained]",skipped_empty));}
                if crate::isolation::development_var_os("FINDX_NATIVE_USAGE_TRACE").is_some() {
                    eprintln!("usage_response token={} epoch={} generation={} bytes={} children={} unknown={} same_layout={}", request_generation, page.epoch, page.generation, page.root.logical, page.children.len(), page.root.unknown, this.workspace.scan.as_ref().is_some_and(|s| crate::indexed_usage::same_layout(s,&requested,&page)));
                }
                this.workspace.engine_generation = Some((page.epoch, page.generation));
                this.workspace.engine_next = page.next;
                let published_depth=this.workspace.usage_depth.min(tree.max_depth).max(1);
                this.workspace.usage_loaded_depth=tree.max_depth;
                this.workspace.usage_more_depth=tree.more||tree.limited;
                this.workspace.usage_blocked_paths=tree.blocked.iter().map(|p|key(p)).collect();
                this.workspace.scan_status.push_str(&format!("\n显示{} / 请求{}\n{}节点\n{}次读取/{}缓存{}",published_depth,this.workspace.usage_depth,tree.scan.nodes.len(),tree.requests,tree.cache_hits,if tree.limited {"\n后代数据未完整（有界预算/错误）"} else {""}));
                if let Some(issue)=&tree.issue {this.workspace.scan_status.push_str(&format!("\n{issue}"));}
                if crate::isolation::development_var_os("FINDX_NATIVE_USAGE_TRACE").is_some(){eprintln!("usage_depth_data requested={} published={} max={} nodes={} reads={} hits={} limited={} more={}",this.workspace.usage_depth,published_depth,tree.max_depth,tree.scan.nodes.len(),tree.requests,tree.cache_hits,tree.limited,tree.more);}
                // Compare the ENTIRE bounded graph; periodic root-page polling must
                // not collapse grandchildren or conceal their metric changes.
                if !next && this.workspace.scan.as_ref().is_some_and(|old|crate::indexed_depth::same_geometry(old,&tree.scan)) {
                    let interactive=this.usage_scene_interactive();
                    this.workspace.scan=Some(Arc::new(tree.scan));
                    if interactive {
                        this.workspace.usage_scene_scan=this.workspace.scan.clone();
                        this.workspace.usage_scene_loaded_depth=this.workspace.usage_loaded_depth;
                        this.workspace.usage_scene_more_depth=this.workspace.usage_more_depth;
                        this.workspace.usage_scene_blocked_paths=this.workspace.usage_blocked_paths.clone();
                    }

                    this.workspace.usage_depth_pending=false;
                    cx.notify();return;
                }
                let scan=tree.scan;
                match fallible_usage_lookup(&scan) {
                    Ok(lookup) => this.workspace.scan_lookup = lookup,
                    Err(e) => {
                        this.workspace.scan_status = e;
                        cx.notify();
                        return;
                    }
                }
                this.workspace.usage_tree_revision = this.workspace.usage_tree_revision.wrapping_add(1);
                this.workspace.usage_depth_pending=true;
                this.workspace.scan = Some(Arc::new(scan));
                this.workspace.scan_stale = degraded;
                this.workspace.usage_scene_key = None;
                this.workspace.usage_scene_generation += 1;
                let focus = this.workspace.usage_focus.clone();
                this.show_scanned_directory(focus, cx);
                this.workspace.status =
                    "索引逻辑大小，非实际占用；时效及元数据状态见下方".into();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
    fn load_usage_cache(&mut self, cx: &mut Context<Self>) {
        if is_home_path(&self.workspace.location) {
            self.load_home_overview(cx);
            return;
        }
        if self.workspace.engine_usage {
            self.load_engine_usage(false, cx);
            return;
        }
        if self.workspace.scanning {
            return;
        }
        let location = self.workspace.location.clone();
        let generation = self.workspace.scan_generation;
        cx.spawn(async move |this, cx| {
            let requested = location.clone();
            let value = cx
                .background_spawn(async move {
                    crate::usage_cache::Repository::global()
                        .lookup_reported(&requested)
                        .and_then(|value| {
                            value
                                .map(|value| {
                                    let lookup = fallible_usage_lookup(&value.scan)?;
                                    Ok((value, lookup))
                                })
                                .transpose()
                        })
                })
                .await;
            this.update(cx, |this, cx| {
                if this.workspace.mode != ViewMode::Usage
                    || this.workspace.location != location
                    || this.workspace.scanning
                    || this.workspace.scan_generation != generation
                {
                    return;
                }
                let value = match value {
                    Ok(value) => value,
                    Err(reason) => {
                        this.workspace.scan_status = reason;
                        cx.notify();
                        return;
                    }
                };
                if let Some((value, lookup)) = value {
                    let old_lookup = std::mem::replace(&mut this.workspace.scan_lookup, lookup);
                    cx.background_executor()
                        .spawn(async move {
                            drop(old_lookup);
                        })
                        .detach();
                    this.workspace.scan_status = value.label();
                    this.workspace.scan_stale = true;
                    let previous = this.workspace.scan.replace(value.scan);
                    cx.background_executor()
                        .spawn(async move {
                            drop(previous);
                        })
                        .detach();
                    this.show_scanned_directory(None, cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }
    pub(super) fn start_workspace_scan(&mut self, force: bool, cx: &mut Context<Self>) {
        self.workspace.filter_cancel.store(true, Ordering::Release);
        self.workspace.filter_generation = self.workspace.filter_generation.wrapping_add(1);
        self.workspace.engine_cancel.store(true, Ordering::Release);
        self.workspace.engine_busy = false;
        if self.workspace.op_busy || self.file_actions.busy || self.workspace.scanning {
            return;
        }
        if self.workspace.engine_usage {
            // Never relabel an indexed-logical picture as measured allocation.
            self.workspace.scan = None;
            self.workspace.scan_lookup.clear();
            self.workspace.usage_scene = None;
            self.workspace.usage_scene_scan = None;
            self.workspace.usage_scene_key = None;
            self.workspace.usage_transition = None;
            self.workspace.usage_scene_generation += 1;
        }
        self.workspace.engine_usage = false;
        self.workspace.engine_checked = false;
        self.workspace.engine_busy = false;
        self.workspace.engine_generation = None;
        self.workspace.scan_generation = self.workspace.scan_generation.wrapping_add(1);
        let generation = self.workspace.scan_generation;
        let path = self.workspace.location.clone();
        if !self.session.read(cx).live {
            if let Some(root) = crate::isolation::isolated_usage_open_path(
                false,
                crate::isolation::development_var_os("FINDX_NATIVE_USAGE_OPEN")
                    .map(PathBuf::from)
                    .as_deref(),
            ) {
                if path
                    .canonicalize()
                    .ok()
                    .is_none_or(|p| !p.starts_with(root))
                {
                    self.workspace.scan_status =
                        "隔离 fixture 入口拒绝扫描公开 fixture 范围外目录".into();
                    cx.notify();
                    return;
                }
            }
        }
        let repository = crate::usage_cache::Repository::global();
        let job = repository.request(
            &path,
            force,
            Limits::memory_profile(self.workspace.usage_memory_profile),
        );
        self.workspace.scan_cancel = job.cancel.clone();
        self.workspace.active_scan_root = Some(path.clone());
        self.workspace.progress = job.progress.clone();
        self.workspace.scanning = true;
        self.workspace.scan_status = "扫描当前目录  搜索可用  不跟随链接/挂载".into();
        self.workspace.scan_stale = false;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    repository.run(&job).and_then(|value| {
                        let lookup = fallible_usage_lookup(&value.scan)?;
                        #[cfg(debug_assertions)]
                        if crate::isolation::development_var_os("FINDX_NATIVE_USAGE_OPEN").is_some() {
                            use std::io::Write;
                            let log = std::env::temp_dir().join(format!("findx-fixture-memory-{}.log", std::process::id()));
                            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
                                let scan = &value.scan;
                                let resident = crate::disk_usage::tree_storage_bytes(&scan.nodes)
                                    + (scan.nodes.capacity() - scan.nodes.len()) * std::mem::size_of::<crate::disk_usage::Node>();
                                let _ = writeln!(f, "nodes={} node_capacity={} managed_allowance={} lookup_capacity={} volume_available={}",
                                    scan.nodes.len(), scan.nodes.capacity(), resident, lookup.capacity(), scan.volume.is_some());
                            }
                        }
                        Ok((value, lookup))
                    })
                })
                .await;
            this.update(cx, |this, cx| {
                if this.workspace.scan_generation != generation {
                    return;
                }
                this.workspace.scanning = false;
                this.workspace.active_scan_root = None;
                match result {
                    Ok((value, lookup)) => {
                        this.workspace.scan_stale =
                            value.source != crate::usage_cache::Source::Measured;
                        this.workspace.scan_status = value.label();
                        let previous_scan = this.workspace.scan.replace(value.scan);
                        let previous_lookup =
                            std::mem::replace(&mut this.workspace.scan_lookup, lookup);
                        cx.background_executor()
                            .spawn(async move {
                                drop((previous_scan, previous_lookup));
                            })
                            .detach();
                        if this.workspace.mode == ViewMode::Usage {
                            let scope=this.workspace.usage_preview.borrow().scope;
                            let scope_path=this.workspace.scan.as_ref().and_then(|s|s.nodes.get(scope)).filter(|n|n.directory).map(|n|n.path.clone());
                            if let Some(path)=scope_path{this.workspace.location=path;this.update_location_input(cx);}
                            let selected=this.workspace.usage_preview.borrow().selected;
                            let focus=selected.and_then(|i|this.workspace.scan.as_ref().and_then(|s|s.nodes.get(i))).map(|n|display_path(&n.path));
                            this.show_scanned_directory(focus, cx);
                        } else if this.workspace.mode == ViewMode::Directory {
                            // A measurement triggered from the file panel:
                            // refill the visible rows in place, no navigation.
                            this.refill_directory_sizes(cx);
                        }
                    }
                    Err(e) => this.workspace.scan_status = format!("扫描失败：{e}"),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
    pub(in crate::ui) fn begin_workspace_operation(
        &mut self,
        action: FileAction,
        hit: SearchHitDto,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ensure_selection_identity(&hit, cx) {
            self.workspace.status = "正在核对身份，请稍后重试；不可用项需刷新后重新选择。".into();
            self.file_actions.summary = self.workspace.status.clone();
            cx.notify();
            return;
        }
        self.workspace.source_identity = self.selected_identity;
        self.workspace.source = Some(hit.clone());
        self.workspace.operation = Some(action);
        self.workspace.confirmed = false;
        let text = if action == FileAction::Rename {
            hit.name
        } else {
            Path::new(&hit.path)
                .parent()
                .unwrap_or(Path::new("C:\\"))
                .join(format!("副本-{}", hit.name))
                .to_string_lossy()
                .into_owned()
        };
        self.workspace
            .target
            .update(cx, |i, cx| i.set_value(text, window, cx));
        self.workspace.op_hint = "不会覆盖、不会跟随重解析点；请核对源与目标。".into();
        cx.notify();
    }
    fn execute_workspace_operation(&mut self, cx: &mut Context<Self>) {
        let Some(action) = self.workspace.operation else {
            return;
        };
        let Some(hit) = self.workspace.source.clone() else {
            return;
        };
        let src = PathBuf::from(hit.path);
        let dst = match browser::destination(action, &src, &self.workspace.target.read(cx).value())
        {
            Ok(p) => p,
            Err(e) => {
                self.workspace.op_hint = e;
                cx.notify();
                return;
            }
        };
        if !self.workspace.confirmed {
            self.workspace.confirmed = true;
            self.workspace.op_hint = format!(
                "确认{}：{} → {}。不覆盖已有项；请再次点击确认执行。",
                action.label(),
                src.display(),
                dst.display()
            );
            cx.notify();
            return;
        }
        let Some(source_identity) = self.workspace.source_identity else {
            return;
        };
        self.pause_preview();
        self.workspace.op_busy = true;
        self.workspace.op_cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.workspace.op_cancel.clone();
        self.workspace.op_hint = "正在后台执行；复制可取消，已提交的重命名/移动不可撤回。".into();
        let selected = display_path(&dst);
        // 撤销用：进后台前留一份源/目标（后台闭包会消费掉原来的）。
        let undo_from = src.clone();
        let undo_to = dst.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    crate::file_identity::revalidate(&src, source_identity)?;
                    browser::operate(action, &src, &dst, &cancel)
                })
                .await;
            this.update(cx, |this, cx| {
                this.workspace.op_busy = false;
                match result {
                    Ok(()) => {
                        match action {
                            FileAction::Rename => {
                                this.record_rename_undo(undo_from, undo_to, cx)
                            }
                            FileAction::Move => {
                                this.record_move_undo(undo_from, undo_to, cx)
                            }
                            FileAction::Copy => this.record_copy_undo(undo_to),
                        }
                        this.file_actions.summary =
                            format!("{}完成；搜索索引稍后同步。", action.label());
                        this.workspace.op_hint.clear();
                        this.workspace.operation = None;
                        this.workspace.scan_stale = true;
                        this.workspace.cache.clear();
                        if this.workspace.mode == ViewMode::Directory {
                            this.workspace_navigate(
                                this.workspace.location.clone(),
                                ViewMode::Directory,
                                Some(selected),
                                false,
                                cx,
                            );
                        }
                    }
                    Err(e) => {
                        this.workspace.op_hint = format!("未完成：{e}");
                        this.workspace.confirmed = false;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn workspace_footer_label(&self) -> String {
        let mut detail = self.workspace_scan_status();
        if self.workspace.mode == ViewMode::Directory && self.workspace.prop_total > 0 {
            if self.workspace.prop_pending {
                detail.push_str(" · 正在读取属性…");
            } else {
                detail.push_str(&format!(
                    " · 已读取 {}/{}",
                    self.workspace.prop_loaded, self.workspace.prop_total
                ));
            }
        }
        if self.workspace.engine_usage {
            let scene_visible =
                self.workspace.usage_scene.is_some() && self.scan_node().is_some();
            if let Some(label) = crate::indexed_usage::usage_failure_footer(
                &self.workspace.scan_status,
                self.workspace.engine_busy,
                scene_visible,
            ) {
                return label.into();
            }
        }
        if self.workspace.engine_usage && self.workspace.scan_status.starts_with("目录读取失败：") {
            return if self.workspace.engine_busy{"上次目录读取失败，正在重试；详情保留诊断"}else{"目录读取失败，保留原画面；详见提示"}.into();
        }
        if self.workspace.engine_usage {
            crate::footer_status::compact_usage(
                &detail,
                self.workspace.scan.as_ref().map(|s| s.unknown),
                self.workspace.scanning,
                self.workspace.scan_stale,
            )
        } else {
            detail
        }
    }

    pub(super) fn workspace_scan_status(&self) -> String {
        if self.workspace.scanning {
            format!(
                "后台扫描  {} 路径  {} 目录  已测 {}  总量未知",
                self.workspace.progress.entries.load(Ordering::Relaxed),
                self.workspace.progress.directories.load(Ordering::Relaxed),
                disk_usage::format_bytes(self.workspace.progress.allocated.load(Ordering::Relaxed))
            )
        } else if self.workspace.scan_stale {
            format!(
                "{}\n{}",
                if self.workspace.engine_usage {
                    "索引可能滞后"
                } else {
                    "缓存可能过期"
                },
                self.workspace.scan_status
            )
        } else {
            self.workspace.scan_status.clone()
        }
    }

    pub(super) fn render_workspace_title(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        let brand_width = (window.viewport_size().width.as_f32() / 2. - 96.).max(64.);
        let settings_open = self.settings_page.is_some();
        let settings = div()
            .relative()
            .h_full()
            .child(
                Button::new("titlebar-settings")
                    .ghost()
                    .icon(IconName::Settings)
                    .accessibility_label("设置")
                    .tooltip("设置（Ctrl+,）")
                    .w(px(36.))
                    .h(px(32.))
                    .mr_2()
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_settings_page(window, cx)),
                    ),
            )
            // Same current-tab underline as the mode tabs, so the gear reads
            // as "where you are" while the settings page is open.
            .when(settings_open, |v| {
                v.child(
                    div()
                        .absolute()
                        .bottom(px(0.))
                        .left(px(0.))
                        .right(px(8.))
                        .h(px(2.))
                        .bg(tokens.accent),
                )
            });
        crate::ui::chrome::title_bar_with_tools(
            h_flex()
                .h_full()
                .child(
                    div()
                        .w(px(brand_width))
                        .px_3()
                        .h_full()
                        .flex()
                        .items_center()
                        .window_control_area(WindowControlArea::Drag)
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tokens.text_primary)
                                .child("FindX"),
                        ),
                )
                .children(
                    [
                        (ViewMode::Search, "搜索"),
                        (ViewMode::Directory, "文件"),
                        (ViewMode::Usage, "占用"),
                    ]
                    .into_iter()
                    .map(|(mode, label)| {
                        let active = self.settings_page.is_none() && self.workspace.mode == mode;
                        div()
                            .h_full()
                            .relative()
                            .child(
                                Button::new(SharedString::from(format!("mode-{label}")))
                                    .ghost()
                                    .rounded_none()
                                    .w(px(64.))
                                    .h_full()
                                    .label(label)
                                    .text_color(if active {
                                        tokens.text_primary
                                    } else {
                                        tokens.text_secondary
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.request_mode(mode, window, cx)
                                    })),
                            )
                            .child(
                                // Animated active indicator: crossfades in/out on
                                // mode switch (each button animates its own bar,
                                // so no geometry measurement is needed and a
                                // mid-transition re-switch restarts cleanly).
                                // Painted after the button so hover fill never
                                // covers the active underline.
                                div()
                                    .absolute()
                                    .bottom(px(0.))
                                    .left(px(0.))
                                    .right(px(0.))
                                    .h(px(2.))
                                    .bg(tokens.accent)
                                    .with_animation(
                                        gpui_kit::ElementId::named_usize(
                                            "mode-ind",
                                            (mode as u8 as usize) * 2 + usize::from(active),
                                        ),
                                        gpui_kit::Animation::new(Duration::from_millis(200))
                                            .with_easing(crate::ui::motion::ease_out_cubic),
                                        move |el, delta| {
                                            el.opacity(if active { delta } else { 1.0 - delta })
                                        },
                                    ),
                            )
                    }),
                ),
            settings,
            window,
            cx,
        )
    }

    pub(super) fn render_workspace_actions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        let entity = cx.entity();
        v_flex()
            .id("workspace-actions-menu")
            .absolute()
            .top(px(76.))
            .right(px(8.))
            .w(px(218.))
            .p_1()
            .gap_1()
            .bg(tokens.surface_raised)
            .border_1()
            .border_color(tokens.border)
            .rounded_md()
            .shadow_md()
            .occlude()
            .on_mouse_down_out({
                let e = entity.clone();
                move |_, _, cx| {
                    e.update(cx, |this, cx| {
                        this.workspace.show_actions = false;
                        cx.notify();
                    })
                }
            })
            .child(
                Button::new("auto-fit-columns")
                    .ghost()
                    .label("自动适应列宽")
                    .selected(if self.workspace.mode == ViewMode::Search {
                        self.session.read(cx).prefs.search_fit_columns
                    } else {
                        self.session.read(cx).prefs.browser_fit_columns
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        let search = this.workspace.mode == ViewMode::Search;
                        this.session.update(cx, |session, cx| {
                            if search {
                                session.prefs.search_fit_columns =
                                    !session.prefs.search_fit_columns;
                            } else {
                                session.prefs.browser_fit_columns =
                                    !session.prefs.browser_fit_columns;
                            }
                            crate::session::persist_prefs(session.prefs.clone(), cx);
                        });
                        this.workspace.show_actions = false;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("explicit-locate")
                    .ghost()
                    .label("在文件中定位")
                    .disabled(self.active_workspace_hit().is_none())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.workspace.show_actions = false;
                        this.workspace_reveal(cx);
                    })),
            )
            .child(
                Button::new("explicit-analyze")
                    .ghost()
                    .label("分析此目录 / 所在目录")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.workspace.show_actions = false;
                        this.workspace_analyze_selected(cx);
                    })),
            )
            .child(
                Button::new("explicit-scope-search")
                    .ghost()
                    .label("在此范围搜索（含子目录）")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let path = this
                            .active_workspace_hit()
                            .map(|hit| {
                                if hit.is_directory {
                                    PathBuf::from(hit.path)
                                } else {
                                    PathBuf::from(hit.path)
                                        .parent()
                                        .unwrap_or(Path::new("C:\\"))
                                        .to_path_buf()
                                }
                            })
                            .unwrap_or_else(|| this.workspace.location.clone());
                        this.workspace.show_actions = false;
                        this.begin_scoped_search(path, window, cx);
                    })),
            )
            .children(
                [FileAction::Copy, FileAction::Move, FileAction::Rename]
                    .into_iter()
                    .map(|action| {
                        let e = entity.clone();
                        Button::new(SharedString::from(format!("op-{}", action.label())))
                            .ghost()
                            .label(action.label())
                            .disabled(
                                self.workspace.op_busy
                                    || self.workspace.scanning
                                    || self.active_workspace_hit().is_none(),
                            )
                            .on_click(move |_, w, cx| {
                                e.update(cx, |this, cx| {
                                    this.workspace.show_actions = false;
                                    if let Some(hit) = this.active_workspace_hit() {
                                        this.begin_workspace_operation(action, hit, w, cx);
                                    }
                                })
                            })
                    }),
            )
            .child({
                let e = entity.clone();
                Button::new("workspace-refresh")
                    .ghost()
                    .label("刷新")
                    .on_click(move |_, _, cx| {
                        e.update(cx, |this, cx| {
                            this.workspace.show_actions = false;
                            this.workspace_refresh(cx);
                        })
                    })
            })
    }
    pub(super) fn render_preview_separator(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        let _ = window;
        // Overlay the hit target on the pane join: a 6px in-flow splitter
        // was transparent and exposed the window material as a third strip
        // between the list and the preview.
        div()
            .id("preview-width-handle")
            .accessibility_id("preview-width-handle")
            .role(gpui_kit::accesskit::Role::Splitter)
            .aria_label("调整预览宽度")
            .absolute()
            .top_0()
            .bottom_0()
            .right(px((self.actual_preview_width - 3.).max(0.)))
            .w(px(6.))
            .h_full()
            .cursor_col_resize()
            .bg(gpui::transparent_black())
            .hover(|s| s.bg(tokens.border_soft.opacity(0.35)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, w, cx| {
                    this.preview_resize =
                        Some((event.position.x.as_f32(), this.actual_preview_width));
                    crate::ui::chrome::capture_pointer(w);
                    w.prevent_default();
                    cx.stop_propagation();
                }),
            )
    }
    pub(super) fn render_sidebar_separator(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = Self::tokens(cx);
        let _ = window;
        // Same overlay as the preview handle: keep the resize hit area
        // without a 6px layout gap of the parent background.
        div()
            .id("sidebar-width-handle")
            .accessibility_id("sidebar-width-handle")
            .role(gpui_kit::accesskit::Role::Splitter)
            .aria_label("调整侧栏宽度")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px((self.actual_sidebar_width - 3.).max(0.)))
            .w(px(6.))
            .h_full()
            .cursor_col_resize()
            .bg(gpui::transparent_black())
            .hover(|s| s.bg(tokens.border_soft.opacity(0.35)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, w, cx| {
                    this.sidebar_resize =
                        Some((event.position.x.as_f32(), this.actual_sidebar_width));
                    crate::ui::chrome::capture_pointer(w);
                    w.prevent_default();
                    cx.stop_propagation();
                }),
            )
    }
    pub(super) fn resize_sidebar_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if let Some((start, width)) = self.sidebar_resize {
            let next = (width + event.position.x.as_f32() - start)
                .clamp(120., 320.)
                .min((self.last_content_width - 566.).max(120.));
            self.session
                .update(cx, |s, _| s.prefs.sidebar_width = Some(next));
            cx.notify();
        }
    }
    pub(super) fn finish_sidebar_resize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_resize.take().is_some() {
            // Same rationale as the preview splitter: release with the live
            // event window so a re-entered WindowHandle cannot leak capture.
            crate::ui::chrome::release_pointer(window);
            let prefs = self.session.read(cx).prefs.clone();
            crate::session::persist_prefs(prefs, cx);
            cx.notify();
        }
    }
    pub(super) fn resize_preview_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if let Some((start, width)) = self.preview_resize {
            let next = (width + start - event.position.x.as_f32())
                .clamp(240., 600.)
                .min((self.last_content_width - 326.).max(240.));
            self.session
                .update(cx, |s, _| s.prefs.preview_width = Some(next));
            cx.notify();
        }
    }
    pub(super) fn finish_preview_resize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preview_resize.take().is_some() {
            // Use the live event window: re-entering the same WindowHandle here
            // can fail while it is already borrowed, leaking native capture.
            crate::ui::chrome::release_pointer(window);
            let prefs = self.session.read(cx).prefs.clone();
            crate::session::persist_prefs(prefs, cx);
            cx.notify();
        }
    }
    pub(super) fn render_workspace_center(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.workspace.mode {
            ViewMode::Search => div()
                .id("search-table-context")
                .relative()
                .size_full()
                .child(crate::ui::native_focus::table_frame(
                    DataTable::new(&self.table)
                        .focus_ring(false)
                        .scrollbar_visible(
                            true,
                            self.table.read(cx).delegate().widths.iter().sum::<f32>()
                                > self.table_viewport_width + 0.5,
                        )
                        .bordered(false),
                    self.table_navigation_focus.visible(
                        self.table.read(cx).focus_handle(cx).is_focused(window),
                        window.is_window_active(),
                    ),
                    Self::tokens(cx).text_tertiary,
                ))
                .context_menu({
                    let owner = cx.weak_entity();
                    move |menu, window, cx| {
                        owner
                            .update(cx, |view, cx| {
                                view.file_context_menu(menu, true, window, cx)
                            })
                            .unwrap()
                    }
                })
                .when(self.service_down(cx), |view| view.child(self.render_service_down(cx)))
                .into_any_element(),
            ViewMode::Directory => {
                if self.workspace.browser_view == crate::prefs::BrowserViewMode::Icons {
                    self.render_directory_grid(window, cx)
                } else {
                    self.render_directory_table(window, cx)
                }
            }
            ViewMode::Usage => self.render_workspace_usage(cx).into_any_element(),
        }
    }
    pub(super) fn render_workspace_operation(&self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let Some(action) = self.workspace.operation else {
            return div().into_any_element();
        };
        let entity = cx.entity();
        v_flex()
            .w_full()
            .flex_shrink_0()
            .p_2()
            .gap_1()
            .bg(tokens.surface_raised)
            .border_t_1()
            .border_color(tokens.border)
            .child(div().text_sm().child(format!(
                    "{}  {}",
                    action.label(),
                    self.workspace
                        .source
                        .as_ref()
                        .map(|h| h.path.as_str())
                        .unwrap_or("")
                )))
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.workspace.target)),
                    )
                    .child({
                        let e = entity.clone();
                        Button::new("confirm-workspace-operation")
                            .label(if self.workspace.confirmed {
                                "确认执行"
                            } else {
                                "检查目标"
                            })
                            .disabled(self.workspace.op_busy)
                            .on_click(move |_, _, cx| {
                                e.update(cx, |this, cx| this.execute_workspace_operation(cx))
                            })
                    })
                    .child({
                        let e = entity.clone();
                        Button::new("cancel-workspace-operation")
                            .label("取消")
                            .on_click(move |_, _, cx| {
                                e.update(cx, |this, cx| {
                                    this.workspace.op_cancel.store(true, Ordering::Release);
                                    if !this.workspace.op_busy {
                                        this.workspace.operation = None;
                                    }
                                    cx.notify();
                                })
                            })
                    }),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.warning)
                    .child(self.workspace.op_hint.clone()),
            )
            .into_any_element()
    }
}
#[cfg(test)]
mod tests {
    use super::{History, Route, ViewMode, display_path, key};
    use core::prelude::v1::test;
    use std::path::Path;
    #[test]
    fn split_archive_location_detects_real_archive_prefix_and_inner_path() {
        let dir = std::env::temp_dir().join(format!("findx2-archive-split-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let zip = dir.join("demo.zip");
        std::fs::write(&zip, b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0").unwrap();
        // 直接指向压缩包 → 根目录。
        assert_eq!(
            super::split_archive_location(&zip),
            Some((zip.clone(), String::new()))
        );
        // 合成路径 → 归档内路径。
        let synthetic = zip.join("dir").join("sub").join("a.txt");
        assert_eq!(
            super::split_archive_location(&synthetic),
            Some((zip.clone(), "dir/sub/a.txt".into()))
        );
        // 非压缩包文件与普通目录不拦截。
        let txt = dir.join("readme.txt");
        std::fs::write(&txt, b"x").unwrap();
        assert_eq!(super::split_archive_location(&txt), None);
        assert_eq!(super::split_archive_location(&dir), None);
        // 不存在的压缩包路径不拦截。
        assert_eq!(
            super::split_archive_location(&dir.join("missing.zip")),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn history_keeps_search_route_and_selection() {
        let a = Route {
            mode: ViewMode::Search,
            path: "C:\\".into(),
            selected: Some("C:\\public.docx".into()),
            archive_inner: None,
        };
        let b = Route {
            mode: ViewMode::Directory,
            path: "C:\\public".into(),
            selected: Some("C:\\public\\fixture.txt".into()),
            archive_inner: None,
        };
        let c = Route {
            mode: ViewMode::Usage,
            path: "C:\\public".into(),
            selected: None,
            archive_inner: None,
        };
        let mut h = History::default();
        h.push(a.clone());
        h.push(b.clone());
        assert_eq!(h.travel(c.clone(), false), Some(b.clone()));
        assert_eq!(h.travel(b, false), Some(a.clone()));
        assert_eq!(h.travel(a, true).unwrap().mode, ViewMode::Directory);
    }
    #[test]
    fn windows_keys_match_live_index_and_canonical_paths() {
        assert_eq!(
            key(Path::new(r"\\?\C:\Users\Public")),
            key(Path::new(r"c:\users\public\"))
        );
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\server\public")),
            r"\\server\public"
        );
    }
    #[test]
    fn tab_drag_payload_is_path_addressed_and_cloneable() {
        let payload = super::TabDragPayload {
            path: std::path::PathBuf::from("C:\\A"),
        };
        assert_eq!(payload.clone().path, std::path::PathBuf::from("C:\\A"));
    }

    #[test]
    fn property_sort_orders_values_and_keeps_blanks_last() {
        use findx2_ipc::SearchHitDto;
        use std::collections::HashMap;
        let hit = |name: &str, dir: bool| SearchHitDto {
            name: name.into(),
            path: format!("C:\\x\\{name}"),
            is_directory: dir,
            ..Default::default()
        };
        let mut rows = vec![
            hit("blank.txt", false),
            hit("fast.mp4", false),
            hit("slow.mp4", false),
            hit("folder", true),
        ];
        let mut values = HashMap::new();
        values.insert("C:\\x\\fast.mp4".to_string(), "8.0 Mbps".to_string());
        values.insert("C:\\x\\slow.mp4".to_string(), "192 kbps".to_string());
        super::sort_directory_rows_property(&mut rows, &values, false);
        let names: Vec<_> = rows.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["folder", "slow.mp4", "fast.mp4", "blank.txt"]);
        super::sort_directory_rows_property(&mut rows, &values, true);
        let names: Vec<_> = rows.iter().map(|h| h.name.as_str()).collect();
        // 降序只翻转有值的行；没有值的行仍然在最后。
        assert_eq!(names, ["folder", "fast.mp4", "slow.mp4", "blank.txt"]);
    }

    #[test]
    fn directory_sort_matches_legacy_ordering_for_every_column() {
        use findx2_ipc::SearchHitDto;
        let hit = |name: &str, dir: bool, size: u64, mtime: u64| SearchHitDto {
            name: name.into(),
            path: format!("C:\\x\\{name}"),
            is_directory: dir,
            size,
            mtime,
            ..Default::default()
        };
        let base = || {
            vec![
                hit("b.txt", false, 10, 3),
                hit("A.txt", false, 30, 1),
                hit("dirB", true, 0, 5),
                hit("dira", true, 0, 2),
                hit("c.mp4", false, 20, 2),
            ]
        };
        // 名称升序：目录在前，大小写不敏感；名相同顺序稳定。
        let mut rows = base();
        super::sort_directory_rows(&mut rows, 0, false);
        let names: Vec<_> = rows.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["dira", "dirB", "A.txt", "b.txt", "c.mp4"]);
        // 名称降序：目录仍在前。
        let mut rows = base();
        super::sort_directory_rows(&mut rows, 0, true);
        let names: Vec<_> = rows.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["dirB", "dira", "c.mp4", "b.txt", "A.txt"]);
        // 大小降序：平手按名称升序。
        let mut rows = base();
        super::sort_directory_rows(&mut rows, 1, true);
        let names: Vec<_> = rows.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["dira", "dirB", "A.txt", "c.mp4", "b.txt"]);
        // 修改时间升序。
        let mut rows = base();
        super::sort_directory_rows(&mut rows, 3, false);
        let names: Vec<_> = rows.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["dira", "dirB", "A.txt", "c.mp4", "b.txt"]);
        // 类型列：扩展名排序（mp4 < txt），目录空扩展名仍在前。
        let mut rows = base();
        super::sort_directory_rows(&mut rows, 2, false);
        let names: Vec<_> = rows.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["dira", "dirB", "c.mp4", "A.txt", "b.txt"]);
    }

    #[test]
    fn multi_column_sort_applies_secondary_keys_and_shift_rules() {
        use super::{SortField, SortTerm, sort_directory_rows_multi, update_sort_spec};
        use findx2_ipc::SearchHitDto;
        let hit = |name: &str, dir: bool, size: u64, mtime: u64| SearchHitDto {
            name: name.into(),
            path: format!("C:\\x\\{name}"),
            is_directory: dir,
            size,
            mtime,
            ..Default::default()
        };
        // 类型升序 → 大小降序 → 名称兜底
        let mut rows = vec![
            hit("b.txt", false, 10, 1),
            hit("a.txt", false, 30, 2),
            hit("c.txt", false, 30, 3),
            hit("d.mp4", false, 99, 4),
            hit("dir", true, 0, 5),
        ];
        let terms = vec![
            SortTerm { field: SortField::Type, descending: false },
            SortTerm { field: SortField::Size, descending: true },
        ];
        sort_directory_rows_multi(&mut rows, &terms, |_, _| None);
        let names: Vec<_> = rows.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["dir", "d.mp4", "a.txt", "c.txt", "b.txt"]);

        // 属性键作为第二键：8.0 Mbps 在 192 kbps 前；缺值永远垫后（即使降序）。
        let mut rows = vec![
            hit("blank1.txt", false, 0, 0),
            hit("fast.mp4", false, 0, 0),
            hit("slow.mp4", false, 0, 0),
            hit("blank2.mp4", false, 0, 0),
        ];
        let terms = vec![
            SortTerm { field: SortField::Type, descending: false },
            SortTerm { field: SortField::Prop("bitrate".into()), descending: true },
        ];
        sort_directory_rows_multi(&mut rows, &terms, |i, path| {
            if i != 1 {
                return None;
            }
            let name = path.rsplit('\\').next().unwrap_or("");
            match name {
                "fast.mp4" => Some("8.0 Mbps".to_string()),
                "slow.mp4" => Some("192 kbps".to_string()),
                _ => None,
            }
        });
        let names: Vec<_> = rows.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["fast.mp4", "slow.mp4", "blank2.mp4", "blank1.txt"]);

        // Shift 规则：单击新列→单键升序；再点同列→降序；别的列单击→重设；再点→清空。
        let mut spec = Vec::new();
        update_sort_spec(&mut spec, SortField::Name, false);
        assert_eq!(spec, vec![SortTerm { field: SortField::Name, descending: false }]);
        update_sort_spec(&mut spec, SortField::Name, false);
        assert_eq!(spec, vec![SortTerm { field: SortField::Name, descending: true }]);
        update_sort_spec(&mut spec, SortField::Size, false);
        assert_eq!(spec, vec![SortTerm { field: SortField::Size, descending: false }]);
        // Shift 追加、翻转已有键、满 3 键后替换末键升序。
        update_sort_spec(&mut spec, SortField::Mtime, true);
        update_sort_spec(&mut spec, SortField::Prop("bitrate".into()), true);
        assert_eq!(spec.len(), 3);
        assert_eq!(spec[2].field, SortField::Prop("bitrate".into()));
        update_sort_spec(&mut spec, SortField::Mtime, true);
        assert!(spec[1].descending);
        update_sort_spec(&mut spec, SortField::Type, true);
        assert_eq!(spec.len(), 3);
        assert_eq!(spec[2].field, SortField::Type);
        assert!(!spec[2].descending);
        update_sort_spec(&mut spec, SortField::Size, false);
        assert_eq!(spec, vec![SortTerm { field: SortField::Size, descending: false }]);
        update_sort_spec(&mut spec, SortField::Size, false);
        assert!(spec[0].descending);
        update_sort_spec(&mut spec, SortField::Size, false);
        assert!(spec.is_empty());
    }

    #[test]
    fn new_navigation_discards_forward_branch() {
        let a = Route {
            mode: ViewMode::Search,
            path: "C:\\".into(),
            selected: None,
            archive_inner: None,
        };
        let mut h = History::default();
        h.push(a.clone());
        h.travel(a.clone(), false);
        h.push(a);
        assert!(h.forward.is_empty());
    }
}

#[cfg(test)]
mod interaction_contract_tests {
    use super::*;
    use core::prelude::v1::test;
    #[test]
    fn auto_fit_preserves_size_time_and_never_makes_name_path_unreadable() {
        let natural = [400., 600., 90., 164.];
        let fit = fit_columns(natural, [160., 160., 72., 150.], [0, 1], 800.);
        assert!(fit.iter().sum::<f32>() <= 800.);
        assert_eq!(fit[2], 90.);
        assert_eq!(fit[3], 164.);
        assert!(fit[0] >= 160. && fit[1] >= 160.);
        assert_eq!(natural, [400., 600., 90., 164.]);
    }
    #[test]
    fn compact_search_keeps_filters_preview_and_readable_columns_at_1024() {
        let (sidebar, preview, pane) = panel_budget(
            1016.,
            SIDEBAR_WIDTH_PX,
            MIN_WIDTHS.iter().sum(),
            true,
            true,
            320.,
        );
        assert!(sidebar && preview);
        assert!(pane >= 240. && pane <= 320.);
        assert!(1016. - SIDEBAR_WIDTH_PX - pane - 6. >= MIN_WIDTHS.iter().sum::<f32>());
        let (sidebar, preview, pane) = panel_budget(
            720.,
            SIDEBAR_WIDTH_PX,
            MIN_WIDTHS.iter().sum(),
            true,
            true,
            320.,
        );
        assert!(!sidebar && preview && pane >= 240.);
        assert!(720. - pane - 6. >= 300.);
    }
    #[test]
    fn too_narrow_keeps_minimums_and_requires_horizontal_scroll() {
        assert_eq!(
            fit_columns(
                [400., 600., 90., 164.],
                [160., 160., 72., 150.],
                [0, 1],
                300.
            ),
            [160., 160., 72., 150.]
        );
    }
    #[test]
    fn preview_identity_normalizes_path_and_filetime_but_not_content_version() {
        let seconds = 1_790_000_000u64;
        let filetime = (seconds + 11_644_473_600) * 10_000_000;
        assert_eq!(
            preview_stamp(r"\\?\C:\A\doc.pdf", 20, filetime),
            preview_stamp("c:/a/doc.pdf", 20, seconds)
        );
        assert_ne!(
            preview_stamp(r"C:\A\doc.pdf", 20, filetime),
            preview_stamp("c:/a/doc.pdf", 21, seconds)
        );
    }
}

impl MainWindow {
    pub(super) fn remember_directory(&mut self, cx: &mut Context<Self>) {
        let path = display_path(&self.workspace.location);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        self.session.update(cx, |s, cx| {
            if let Some(pos) = s
                .prefs
                .browser_recent
                .iter()
                .position(|p| key(Path::new(&p.path)) == key(Path::new(&path)))
            {
                let mut entry = s.prefs.browser_recent.remove(pos);
                entry.last_visit = now;
                s.prefs.browser_recent.insert(0, entry);
            } else {
                s.prefs.browser_recent.insert(
                    0,
                    crate::prefs::BrowserRecentEntry::new(path, now),
                );
            }
            s.prefs.browser_recent.truncate(12);
            crate::session::persist_prefs(s.prefs.clone(), cx);
        });
    }
    /// Lazy, cancellable directory enumeration for the Explorer-style sidebar tree.
    /// Only immediate subdirectories are kept; filesystem work stays off the UI thread.
    fn load_tree_children(&mut self, k: String, path: PathBuf, cx: &mut Context<Self>) {
        if self.workspace.tree_children.contains_key(&k)
            || !self.workspace.tree_loading.insert(k.clone())
        {
            return;
        }
        let generation = self.workspace.tree_generation;
        let cancel = self.workspace.tree_cancel.clone();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let siblings = crate::navigation::list_siblings(&path, &cancel)?;
                    Ok::<Vec<(String, PathBuf)>, std::io::Error>(
                        siblings
                            .entries
                            .into_iter()
                            .filter(|entry| entry.directory && !entry.name.starts_with('.'))
                            .take(64)
                            .map(|entry| (entry.name, entry.path))
                            .collect(),
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                this.workspace.tree_loading.remove(&k);
                if generation != this.workspace.tree_generation {
                    return;
                }
                this.workspace
                    .tree_children
                    .insert(k, loaded.unwrap_or_default());
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn toggle_tree_node(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let k = key(&path);
        if self.workspace.tree_expanded.remove(&k).is_some() {
            cx.notify();
            return;
        }
        self.workspace.tree_expanded.insert(k.clone(), path.clone());
        self.load_tree_children(k, path, cx);
        cx.notify();
    }

    fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        self.workspace.tree_cancel.store(true, Ordering::Release);
        self.workspace.tree_cancel = Arc::new(AtomicBool::new(false));
        self.workspace.tree_generation = self.workspace.tree_generation.wrapping_add(1);
        self.workspace.tree_children.clear();
        self.workspace.tree_loading.clear();
        let expanded: Vec<(String, PathBuf)> = self
            .workspace
            .tree_expanded
            .iter()
            .map(|(k, p)| (k.clone(), p.clone()))
            .collect();
        for (k, p) in expanded {
            self.load_tree_children(k, p, cx);
        }
        cx.notify();
    }

    pub(super) fn toggle_favorite(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.session.update(cx, |s, cx| {
            let k = key(&path);
            if s.prefs
                .browser_favorites
                .iter()
                .any(|p| key(Path::new(p)) == k)
            {
                s.prefs.browser_favorites.retain(|p| key(Path::new(p)) != k);
            } else if s.prefs.browser_favorites.len() < 24 {
                s.prefs.browser_favorites.push(display_path(&path));
            }
            crate::session::persist_prefs(s.prefs.clone(), cx);
        });
        cx.notify();
    }
    pub(super) fn set_show_hidden(&mut self, show: bool, cx: &mut Context<Self>) {
        self.workspace.show_hidden = show;
        self.workspace.cache.clear();
        self.session.update(cx, |s, cx| {
            s.prefs.browser_show_hidden = show;
            crate::session::persist_prefs(s.prefs.clone(), cx);
        });
        self.workspace_refresh(cx);
    }
}

impl MainWindow {
    pub(in crate::ui) fn analyze_directory(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.workspace.usage_focus = None;
        self.workspace_navigate(path, ViewMode::Usage, None, true, cx);
    }
}

/// Large lookup bucket allocation is fallible; a resource failure leaves the
/// existing view/snapshot intact and is shown as a resource error, never a cap.
fn fallible_usage_lookup(scan: &disk_usage::Scan) -> Result<HashMap<String, usize>, String> {
    let mut result = HashMap::new();
    result.try_reserve(scan.nodes.len()).map_err(|_| {
        "目录定位表内存分配失败；已测树/原快照保留，可降低资源占用后重试".to_string()
    })?;
    for (i, n) in scan.nodes.iter().enumerate() {
        result.insert(key(&n.path), i);
    }
    Ok(result)
}
