//! One action model for search rows, directory rows and allocation nodes.
use super::*;
use super::workspace::{display_path, key};
use crate::{
    browser::FileAction,
    file_transfer::{self, Clipboard, Source},
};
use gpui_kit::component::menu::PopupMenu;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
type SelectionKey = (String, u64, u64);

/// 删除到回收站：统一走 `findx2-actions`（IFileOperation + FOF_ALLOWUNDO /
/// FOFX_ADDUNDORECORD / FOFX_RECYCLEONDELETE，进入资源管理器统一撤销栈；
/// 可选快速通道 `FINDX_FAST_RECYCLE=1`）。阻塞调用，必须在后台线程跑。
fn recycle_paths(paths: &[PathBuf]) -> Result<(), String> {
    findx2_actions::recycle::recycle_paths(paths).map(|_| ())
}

/// 同 `recycle_paths`，并返回 `(original, recycled)` 映射，供撤销删除（Ctrl+Z）还原。
fn recycle_with_mapping(paths: &[PathBuf]) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    findx2_actions::recycle::recycle_with_mapping(paths)
}

/// 把回收站条目还原到原路径（`undo_last` 的 Recycle 分支）。
/// 返回 `(成功还原的 pairs, 失败仍留在回收站的 pairs, 首条错误说明)`；
/// 失败项不丢：全部失败时原样放回撤销栈，部分失败时剩余部分放回撤销栈可再次 Ctrl+Z。
fn restore_recycled_pairs(
    pairs: Vec<(PathBuf, PathBuf)>,
) -> (Vec<(PathBuf, PathBuf)>, Vec<(PathBuf, PathBuf)>, Option<String>) {
    let mut restored: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut failed: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut first_err: Option<String> = None;
    for (original, recycled) in pairs {
        let precheck = if !recycled.exists() {
            Some(format!("回收站副本已不存在：{}", recycled.display()))
        } else if original.parent().is_some_and(|p| !p.is_dir()) {
            Some(format!("原目录已不存在：{}", original.display()))
        } else if original.exists() {
            Some(format!("原位置已有同名项：{}", original.display()))
        } else {
            None
        };
        if let Some(e) = precheck {
            first_err.get_or_insert(e);
            failed.push((original, recycled));
            continue;
        }
        match findx2_actions::recycle::restore_recycled(&original, &recycled) {
            Ok(()) => restored.push((original, recycled)),
            Err(e) => {
                first_err.get_or_insert_with(|| format!("还原 {} 失败：{e}", original.display()));
                failed.push((original, recycled));
            }
        }
    }
    (restored, failed, first_err)
}

/// 当前目录里不冲突的“新建文件夹”名字：新建文件夹、新建文件夹 (2)…
fn unique_folder_name(parent: &Path) -> String {
    let base = "新建文件夹";
    let mut name = base.to_string();
    for n in 2..10_000 {
        if !parent.join(&name).exists() {
            break;
        }
        name = format!("{base} ({n})");
    }
    name
}
fn capture_selection_sources(
    hits: Vec<SearchHitDto>,
    keys: Vec<SelectionKey>,
    known: std::collections::HashMap<SelectionKey, crate::file_identity::FileStamp>,
    cancel: Arc<AtomicBool>,
) -> Result<Vec<(SelectionKey, Source)>, String> {
    let mut sources = Vec::with_capacity(hits.len());
    for (hit, key) in hits.into_iter().zip(keys.iter()) {
        if cancel.load(Ordering::Acquire) {
            return Err("选择已更改；已取消身份核对".to_string());
        }
        let path = PathBuf::from(&hit.path);
        let stamp = if let Some(stamp) = known.get(key) {
            crate::file_identity::revalidate(&path, *stamp)?;
            *stamp
        } else {
            crate::file_identity::capture(&path)
                .map_err(|_| "条目不可访问；请检查文件、权限或磁盘连接".to_string())?
        };
        if !hit.is_directory
            && (hit.size != stamp.size
                || (hit.mtime != 0
                    && search_logic::unix_secs_from_mtime(hit.mtime)
                        != search_logic::unix_secs_from_mtime(stamp.modified)))
        {
            return Err("条目已变化或索引尚未更新；请刷新后重新选择".to_string());
        }
        sources.push((key.clone(), Source { path, stamp }));
    }
    Ok::<_, String>(sources)
}

/// 可撤销/可重做的操作（Ctrl+Z / Ctrl+Y）。只记录能安全逆转的：
/// 重命名、移动、复制、新建文件夹、删除到回收站（Recycle 记录 `(original, recycled)` 映射）。
enum UndoEntry {
    Rename { from: PathBuf, to: PathBuf },
    Move { from: PathBuf, to: PathBuf },
    Copy { to: PathBuf },
    NewFolder { path: PathBuf },
    /// 删除到回收站：`(原路径, 回收站 $R 路径)`。撤销 = 改名还原，重做 = 再删除。
    Recycle { pairs: Vec<(PathBuf, PathBuf)> },
}

/// 撤销/重做栈各自的深度上限。
const UNDO_STACK_LIMIT: usize = 50;

fn push_bounded<T>(stack: &mut Vec<T>, entry: T) {
    stack.push(entry);
    while stack.len() > UNDO_STACK_LIMIT {
        stack.remove(0);
    }
}

/// 粘贴冲突处理弹窗状态：一次列全所有同名冲突，逐项选 替换 / 跳过 / 保留两者。
pub(super) struct PasteConflictState {
    pub(super) target: PathBuf,
    pub(super) conflicts: Vec<findx2_actions::transfer::Conflict>,
    pub(super) choices: Vec<Option<findx2_actions::transfer::ConflictAction>>,
    /// 勾选后点击某行选项会同时套用到其余尚未决定的冲突项。
    pub(super) apply_rest: bool,
}

#[derive(Default)]
pub(super) struct FileActions {
    pub(super) keyboard_menu: Option<Entity<PopupMenu>>,
    pub(super) keyboard_menu_position: Point<Pixels>,
    notice_generation: u64,
    menu_subscription: Option<Subscription>,
    context_blank: bool,
    context_armed: bool,
    context_epoch: u64,
    context_hits: Vec<SearchHitDto>,
    pub(super) pending_shell: Option<(crate::open_path::ShellDialog, SearchHitDto)>,
    clipboard: Clipboard,
    clipboard_generation: u64,
    pointer_event: Option<(bool, usize)>,
    anchor: Option<(String, usize)>,
    pub(super) confirm_target: Option<PathBuf>,
    /// 粘贴冲突弹窗（非空时覆盖在确认框之上）。
    pub(super) paste_conflicts: Option<PasteConflictState>,
    /// 最近的、可撤销的文件操作（最多 50 条，先进后出）。
    undo: Vec<UndoEntry>,
    /// 被撤销后可以重做的操作（最多 50 条）；任何新的用户操作都会清空它。
    redo: Vec<UndoEntry>,
    pub(super) busy: bool,
    pub(super) cancel: Arc<AtomicBool>,
    /// 批处理进度（后台 worker 写、状态条读）。
    batch_progress: Arc<file_transfer::BatchProgress>,
    /// 4s 窗口速度 / 1.5s 停滞 / 100h ETA。
    batch_meter: crate::transfer_progress::SpeedMeter,
    batch_started: Option<std::time::Instant>,
    batch_speed_text: String,
    report: Vec<String>,
    pub(super) summary: String,
    show_report: bool,
    activity_dismissed: bool,
    pub(super) native_menu: crate::preview_visibility::MenuGate,
    keyboard_menu_token: Option<crate::preview_visibility::MenuToken>,
    pub(super) native_menu_focus_subscription: Option<Subscription>,
    snapshot_key: Vec<(String, u64, u64)>,
    snapshot_generation: u64,
    snapshot_cancel: Arc<AtomicBool>,
    snapshot_pending: bool,
    snapshot_error: Option<String>,
    snapshot_sources: Vec<Source>,
    identity_baselines:
        std::collections::HashMap<(String, u64, u64), crate::file_identity::FileStamp>,
    pending_clipboard: Option<bool>,
    /// Drag-and-drop target waiting for the async identity snapshot: when
    /// the clipboard lands, the paste dialog opens against this directory.
    pending_drop_target: Option<PathBuf>,
}
impl FileActions {
    /// 新的用户操作：清空重做栈，压入撤销栈（上限 50）。
    pub(super) fn push_undo(&mut self, entry: UndoEntry) {
        self.redo.clear();
        push_bounded(&mut self.undo, entry);
    }
    /// 撤销/重做流转时压回撤销栈：不清空重做栈。
    pub(super) fn push_undo_keep_redo(&mut self, entry: UndoEntry) {
        push_bounded(&mut self.undo, entry);
    }
    /// 撤销后把可重做的操作压入重做栈（上限 50）。
    pub(super) fn push_redo(&mut self, entry: UndoEntry) {
        push_bounded(&mut self.redo, entry);
    }
}
impl MainWindow {
    /// 剪切板上处于「剪切」态的来源路径（规范化 key，供列表淡化）。
    pub(super) fn cut_paths(&self) -> std::collections::HashSet<String> {
        if !self.file_actions.clipboard.cut {
            return std::collections::HashSet::new();
        }
        self.file_actions
            .clipboard
            .sources
            .iter()
            .map(|s| crate::file_transfer::path_key(&s.path))
            .collect()
    }

    /// 剪贴板变化后立刻同步两处表格的淡化集合（含未激活标签页）。
    pub(super) fn sync_cut_marks(&mut self, cx: &mut Context<Self>) {
        let cut = self.cut_paths();
        self.table.update(cx, |t, cx| {
            if t.delegate().cut != cut {
                t.delegate_mut().cut = cut.clone();
                t.refresh(cx);
            }
        });
        let mut tables = Vec::new();
        tables.push(self.workspace.table.clone());
        for page in self.workspace.tabs.iter() {
            tables.push(page.table.clone());
        }
        for table in tables {
            table.update(cx, |t, cx| {
                if t.delegate().cut != cut {
                    t.delegate_mut().cut = cut.clone();
                    t.refresh(cx);
                }
            });
        }
        cx.notify();
    }

    pub(crate) fn file_menu_is_open(&self) -> bool {
        self.file_actions.native_menu.is_open() || self.file_actions.keyboard_menu.is_some()
    }
    pub(super) fn transient_file_notice(&mut self, message: String, cx: &mut Context<Self>) {
        self.file_actions.notice_generation = self.file_actions.notice_generation.wrapping_add(1);
        let ticket = self.file_actions.notice_generation;
        self.file_actions.summary = message.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            let _ = this.update(cx, |this, cx| {
                if crate::interaction_logic::notice_can_expire(
                    ticket,
                    this.file_actions.notice_generation,
                    &message,
                    &this.file_actions.summary,
                    this.file_actions.busy || this.workspace.op_busy,
                ) {
                    this.file_actions.summary.clear();
                    cx.notify();
                }
            });
        })
        .detach();
    }
    pub(crate) fn context_row_selected(&self, search: bool, row: usize, _: &App) -> bool {
        if search {
            self.search_selection.contains(&row)
        } else {
            self.workspace.selected_rows.contains(&row)
        }
    }
    pub(crate) fn selected_file_hits(&self) -> Vec<SearchHitDto> {
        if !self.file_scope_current() { return Vec::new(); }
        if self.workspace.mode == ViewMode::Usage {
            return self.active_workspace_hit().into_iter().collect();
        }
        let (set, rows, index) = if self.workspace.mode == ViewMode::Search {
            (&self.search_selection, &self.hits, self.selected)
        } else {
            (
                &self.workspace.selected_rows,
                &self.workspace.rows,
                self.workspace.selected,
            )
        };
        if set.is_empty() {
            index
                .and_then(|i| rows.get(i).cloned())
                .into_iter()
                .collect()
        } else {
            set.iter().filter_map(|&i| rows.get(i).cloned()).collect()
        }
    }
    fn selection_table_key(&self, search: bool) -> String {
        format!(
            "{:?}",
            if search {
                self.table.entity_id()
            } else {
                self.workspace.table.entity_id()
            }
        )
    }
    pub(crate) fn selection_pointer(
        &mut self,
        search: bool,
        row: usize,
        modifiers: Modifiers,
        cx: &mut Context<Self>,
    ) {
        if !self.file_rows_current(search) { return; }
        let key = self.selection_table_key(search);
        let previous = if search {
            self.selected
        } else {
            self.workspace.selected
        };
        let anchor = self
            .file_actions
            .anchor
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, i)| *i)
            .or(previous)
            .unwrap_or(row);
        let set = if search {
            &mut self.search_selection
        } else {
            &mut self.workspace.selected_rows
        };
        // Plain mousedown on an already-selected row keeps the multi-selection
        // so a drag can start with it; a click that never moves collapses on
        // mouseup (collapse_press_selection).
        if modifiers.control || modifiers.shift || !set.contains(&row) {
            update_selection(set, row, anchor, modifiers.control, modifiers.shift);
        }
        let focus = if set.contains(&row) {
            Some(row)
        } else {
            set.iter().next_back().copied()
        };
        if !modifiers.shift {
            self.file_actions.anchor = Some((key, row));
        }
        self.file_actions.pointer_event = Some((search, row));
        if search {
            // 鼠标点搜索结果必须和键盘一样触发「自动定位第一个命中」：
            // 这里原来直接改 self.selected，绕过了 set_selected 的
            // clear_preview_models + auto_first_pending 逻辑，所以点文件
            // 只会换预览、不会跳到命中（也不会有翻页/滚动定位）。
            let prev_path = self
                .selected
                .and_then(|i| self.hits.get(i))
                .map(|h| h.path.clone());
            let next_path = focus
                .and_then(|i| self.hits.get(i))
                .map(|h| h.path.clone());
            let same_file = prev_path.is_some() && prev_path == next_path;
            self.selected = focus;
            self.preview_file = None;
            if !same_file && focus.is_some() {
                self.clear_preview_models();
            }
            self.auto_first_pending = focus.is_some() && !same_file;
            {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "[sel-mouse] row={row} focus={focus:?} same_file={same_file} auto_first={}",
                    self.auto_first_pending
                );
            }
        } else {
            self.workspace.selected = focus;
        }
        self.office_text_only = false;
        self.preview_active_selection(cx);
        // PDF：立刻按搜索命中的窗口发起跳页（不必等 full_text/模型回调，
        // 位图没就绪时会把目标页记下来，加载完成再跳）。
        if search {
            if let Some(hit) = self.active_workspace_hit() {
                if std::path::Path::new(&hit.path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
                {
                    self.goto_pdf_hit(hit.entry_idx, hit.snippet_window, cx);
                }
            }
        }
        if focus != Some(row) {
            let owner = cx.weak_entity();
            let table_search = self.table.clone();
            let table_directory = self.workspace.table.clone();
            cx.defer(move |cx| {
                if let Some(index) = focus {
                    let _ = owner.update(cx, |view, _| {
                        view.file_actions.pointer_event = Some((search, index))
                    });
                    if search {
                        table_search.update(cx, |t, cx| t.set_selected_row(index, cx));
                    } else {
                        table_directory.update(cx, |t, cx| t.set_selected_row(index, cx));
                    }
                } else if search {
                    table_search.update(cx, |t, cx| t.clear_selection(cx));
                } else {
                    table_directory.update(cx, |t, cx| t.clear_selection(cx));
                }
            });
        }
        cx.notify();
    }
    pub(crate) fn record_single_selection(&mut self, search: bool, index: Option<usize>) {
        let set = if search {
            &mut self.search_selection
        } else {
            &mut self.workspace.selected_rows
        };
        set.clear();
        set.extend(index);
    }
    /// Plain mousedown on an already-selected row keeps the multi-selection so a
    /// drag can start; a click that never moves collapses here on mouseup.
    pub(crate) fn collapse_press_selection(
        &mut self,
        search: bool,
        row: usize,
        modifiers: Modifiers,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some((psearch, prow, ppos)) = self.press_row.take() else {
            return;
        };
        if psearch != search || prow != row {
            return;
        }
        if modifiers.control || modifiers.shift {
            return;
        }
        let moved = (position.x.as_f32() - ppos.x.as_f32()).abs()
            + (position.y.as_f32() - ppos.y.as_f32()).abs();
        if moved > 8. {
            return;
        }
        let set = if search {
            &mut self.search_selection
        } else {
            &mut self.workspace.selected_rows
        };
        if set.len() > 1 && set.contains(&row) {
            set.clear();
            set.insert(row);
            if search {
                self.selected = Some(row);
            } else {
                self.workspace.selected = Some(row);
            }
            self.file_actions.anchor = Some((self.selection_table_key(search), row));
            self.preview_active_selection(cx);
            cx.notify();
        }
    }
    /// Header-click sorting for the directory list. Cycles Default (natural
    /// order) → Descending → Ascending per the table widget; selection
    /// follows file identity, not row position.
    /// Shared indexed-children fetch behind fill and prefetch: one bounded
    /// page per directory, cancellable, result warms the shared cache.
    async fn fetch_indexed_children(
        path: PathBuf,
        stamp: Option<(u64, u64)>,
        cache: Arc<std::sync::Mutex<crate::indexed_depth::PageCache>>,
        cancel: Arc<AtomicBool>,
        ipc: crate::ipc::IpcClient,
        endpoint: String,
    ) -> Result<crate::indexed_siblings::Listing, String> {
        let path_str = workspace::display_path(&path);
        crate::indexed_siblings::load(
            path,
            stamp,
            cache,
            cancel.clone(),
            |after, expected| {
                let ipc = ipc.clone();
                let endpoint = endpoint.clone();
                let cancel = cancel.clone();
                let path = path_str.clone();
                async move {
                    match ipc
                        .request_cancellable(
                            endpoint,
                            findx2_ipc::IpcRequest::UsageChildren {
                                path,
                                expected,
                                after,
                                max_bytes: 48 * 1024,
                            },
                            cancel,
                        )
                        .await
                        .map_err(|_| "读取已取消".to_string())??
                    {
                        findx2_ipc::IpcResponse::UsageChildrenResult { page } => Ok(page),
                        findx2_ipc::IpcResponse::Error { message } => Err(message),
                        _ => Err("索引响应不兼容".to_string()),
                    }
                }
            },
        )
        .await
    }
    /// Indexed sizes for the browser, filled by default: after a listing,
    /// directories without a size get their logical weight from the engine
    /// index (bounded page, background, cancellable). Measured scans still
    /// win through the shared fill path; unindexed locations keep the blank
    /// cell and no local measurement is triggered.
    /// Publish a fresh listing. When sorted by size with unknown folder
    /// sizes, the first paint waits for the index (bounded): entering a
    /// size-sorted directory then never flashes blank cells. Every other
    /// case publishes immediately and backfills as usual.
    pub(super) fn publish_listed_rows(
        &mut self,
        rows: Vec<SearchHitDto>,
        focus: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let need_hold = matches!(
            self.workspace.sort_spec.first().map(|t| &t.field),
            Some(super::workspace::SortField::Size)
        )
            && self.workspace.mode == ViewMode::Directory
            && rows.iter().any(|h| h.is_directory && h.size == 0);
        if !need_hold {
            self.set_workspace_rows(rows, focus, false, cx);
            self.maybe_fill_index_sizes(cx);
            return;
        }
        let location = self.workspace.location.clone();
        let scope = key(&location);
        let generation = self.workspace.list_generation;
        let trace_start = std::time::Instant::now();
        let trace = std::env::var_os("FINDX_TRACE_LIST").is_some();
        let published = Arc::new(AtomicBool::new(false));
        // Slow path: bounded wait, first finisher publishes.
        {
            let published = published.clone();
            let scope = scope.clone();
            let published = published.clone();
            let rows = rows.clone();
            let focus = focus.clone();
            let scope = scope.clone();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(1200))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if published.swap(true, Ordering::AcqRel) {
                        return;
                    }
                    if this.workspace.list_generation != generation
                        || key(&this.workspace.location) != scope
                        || this.workspace.mode != ViewMode::Directory
                    {
                        return;
                    }
                    let row_count = rows.len();
                    if trace {
                        eprintln!(
                            "[findx-list] batch=deferred rows={row_count} ui_ms={:.2}",
                            trace_start.elapsed().as_secs_f64() * 1000.0
                        );
                    }
                    if this.workspace.mode == ViewMode::Directory {
                        this.workspace.status = format!("{row_count} 项");
                    }
                    this.set_workspace_rows(rows, focus, false, cx);
                    this.maybe_fill_index_sizes(cx);
                    cx.notify();
                });
            })
            .detach();
        }
        // Fast path: indexed fill, then publish filled.
        let cache = self.workspace.usage_page_cache.clone();
        let stamp = self.workspace.engine_generation;
        let cancel = self.workspace.size_fill_cancel.clone();
        let session = self.session.read(cx);
        let ipc = session.ipc.clone();
        let endpoint = session.endpoint.clone();
        drop(session);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(Self::fetch_indexed_children(
                    location,
                    stamp,
                    cache,
                    cancel,
                    ipc,
                    endpoint,
                ))
                .await;
            let _ = this.update(cx, |this, cx| {
                if published.swap(true, Ordering::AcqRel) {
                    return;
                }
                if this.workspace.list_generation != generation
                    || key(&this.workspace.location) != scope
                    || this.workspace.mode != ViewMode::Directory
                {
                    return;
                }
                let mut rows = rows;
                if let Ok(listing) = result {
                    let mut weights = std::collections::HashMap::new();
                    for e in &listing.items.entries {
                        if e.directory {
                            if let Some(b) = e.bytes {
                                weights.insert(key(&e.path), b);
                            }
                        }
                    }
                    for h in rows.iter_mut() {
                        if h.is_directory && h.size == 0 {
                            if let Some(&w) = weights.get(&key(std::path::Path::new(&h.path))) {
                                h.size = w;
                            }
                        }
                    }
                }
                let row_count = rows.len();
                if trace {
                    eprintln!(
                        "[findx-list] batch=indexed rows={row_count} ui_ms={:.2}",
                        trace_start.elapsed().as_secs_f64() * 1000.0
                    );
                }
                if this.workspace.mode == ViewMode::Directory {
                    this.workspace.status = format!("{row_count} 项");
                }
                this.set_workspace_rows(rows, focus, false, cx);
                this.maybe_fill_index_sizes(cx);
                cx.notify();
            });
        })
        .detach();
    }
    pub(super) fn maybe_fill_index_sizes(&mut self, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Directory {
            return;
        }
        if !self
            .workspace
            .rows
            .iter()
            .any(|h| h.is_directory && h.size == 0)
        {
            return;
        }
        // No gate on engine_generation: None means "accept whatever epoch the
        // service is on". If the index service is down the request just fails
        // and the cells stay blank.
        let stamp = self.workspace.engine_generation;
        self.workspace.size_fill_cancel.store(true, Ordering::Release);
        let cancel = Arc::new(AtomicBool::new(false));
        self.workspace.size_fill_cancel = cancel.clone();
        let location = self.workspace.location.clone();
        let scope = key(&location);
        let generation = self.workspace.list_generation;
        let cache = self.workspace.usage_page_cache.clone();
        let session = self.session.read(cx);
        let ipc = session.ipc.clone();
        let endpoint = session.endpoint.clone();
        drop(session);
        let cancelled = cancel.clone();
        cx.spawn(async move |this, cx| {
            let fetch_ipc = ipc.clone();
            let fetch_endpoint = endpoint.clone();
            let result = cx
                .background_spawn(Self::fetch_indexed_children(
                    location,
                    stamp,
                    cache,
                    cancel.clone(),
                    fetch_ipc,
                    fetch_endpoint,
                ))
                .await;
            this.update(cx, |this, cx| {
                if this.workspace.list_generation != generation
                    || this.workspace.mode != ViewMode::Directory
                    || key(&this.workspace.location) != scope
                {
                    return;
                }
                let Ok(listing) = result else {
                    // A superseded fill (cancelled by a newer one) stays
                    // silent; a real outage is surfaced so blank cells
                    // aren't a mystery. The next navigation retries.
                    if cancelled.load(Ordering::Acquire) {
                        return;
                    }
                    this.workspace.status = format!(
                        "{} 项（索引未连接，文件夹大小缺失）",
                        this.workspace.rows.len()
                    );
                    cx.notify();
                    return;
                };
                let mut weights = std::collections::HashMap::new();
                for e in &listing.items.entries {
                    if e.directory {
                        if let Some(b) = e.bytes {
                            weights.insert(key(&e.path), b);
                        }
                    }
                }
                if weights.is_empty() {
                    return;
                }
                let mut touched = false;
                for h in this.workspace.rows.iter_mut() {
                    if h.is_directory && h.size == 0 {
                        if let Some(&w) = weights.get(&key(Path::new(&h.path))) {
                            h.size = w;
                            touched = true;
                        }
                    }
                }
                if touched {
                    // Clone-on-write: filter tasks may still hold the old Arc.
                    for h in Arc::make_mut(&mut this.workspace.all_rows).iter_mut() {
                        if h.is_directory && h.size == 0 {
                            if let Some(&w) = weights.get(&key(Path::new(&h.path))) {
                                h.size = w;
                            }
                        }
                    }
                }
                // Clone-on-write: filter tasks may still hold the old Arc.
                if touched {
                    // Sizes landed after the publish-time sort, so re-apply
                    // it and remap the selection by identity.
                    let sel_paths: Vec<String> = this
                        .workspace
                        .selected_rows
                        .iter()
                        .filter_map(|&i| this.workspace.rows.get(i))
                        .map(|h| h.path.clone())
                        .collect();
                    let focus_path = this
                        .workspace
                        .selected
                        .and_then(|i| this.workspace.rows.get(i))
                        .map(|h| h.path.clone());
                    if !this.workspace.sort_spec.is_empty() {
                        let mut rows = std::mem::take(&mut this.workspace.rows);
                        this.sort_rows_for_spec(&mut rows, cx);
                        this.workspace.rows = rows;
                    }
                    this.workspace.selected_rows = sel_paths
                        .iter()
                        .filter_map(|p| {
                            this.workspace
                                .rows
                                .iter()
                                .position(|h| key(Path::new(&h.path)) == key(Path::new(p)))
                        })
                        .collect();
                    this.workspace.selected = focus_path.as_ref().and_then(|p| {
                        this.workspace
                            .rows
                            .iter()
                            .position(|h| key(Path::new(&h.path)) == key(Path::new(p)))
                    });
                    let rows = this.workspace.rows.clone();
                    let selected = this.workspace.selected;
                    this.workspace.table.update(cx, |t, cx| {
                        t.delegate_mut().hits = rows;
                        t.refresh(cx);
                        if let Some(ix) = selected {
                            t.set_selected_row(ix, cx);
                        } else {
                            t.clear_selection(cx);
                        }
                    });
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// After a listing lands, warm the parent directory: the likeliest next
    /// step (up/back) then fills instantly from cache.
    pub(super) fn prefetch_related(&mut self, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Directory {
            return;
        }
        if let Some(parent) = self.workspace.location.parent() {
            let parent = parent.to_path_buf();
            if !parent.as_os_str().is_empty() {
                self.queue_prefetch(parent, cx);
            }
        }
    }
    /// Re-fill folder sizes for the visible rows after a scan lands while
    /// browsing. Filtered views re-filter from the filled source.
    pub(super) fn refill_directory_sizes(&mut self, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Directory {
            return;
        }
        let mut all = self.workspace.all_rows.as_ref().clone();
        let (filled, measured) = self.fill_scan_sizes(&mut all);
        if !filled {
            self.workspace.status = "当前目录暂无可用占用数据".into();
            cx.notify();
            return;
        }
        self.workspace.all_rows = Arc::new(all);
        if self.workspace.filter_text.is_empty() {
            let rows = self.workspace.all_rows.as_ref().clone();
            let focus = self.active_workspace_hit().map(|h| h.path);
            let allocated = measured
                || self
                    .workspace
                    .table
                    .read(cx)
                    .delegate()
                    .allocated;
            self.apply_workspace_rows(rows, focus, allocated, cx);
            self.workspace.status = format!(
                "{} 项，文件夹大小已更新（{}）",
                self.workspace.rows.len(),
                if measured { "实测" } else { "索引" }
            );
        } else {
            let focus = self.active_workspace_hit().map(|h| h.path);
            self.schedule_directory_filter(focus, cx);
        }
        cx.notify();
    }
    /// 列序号 → 排序字段（属性列按 id 记忆，属性列增删/换序不影响已有排序）。
    fn sort_field_for_col(&self, col: usize, cx: &Context<Self>) -> super::workspace::SortField {
        use super::workspace::SortField;
        match col {
            0 => SortField::Name,
            1 => SortField::Size,
            2 => SortField::Type,
            3 => SortField::Mtime,
            _ => self
                .workspace
                .table
                .read(cx)
                .delegate()
                .props
                .get(col - 4)
                .map(|c| SortField::Prop(c.id.to_string()))
                .unwrap_or(SortField::Name),
        }
    }

    /// 表头点击：无 Shift 单击循环 升序→降序→默认（或重置为该列单键）；
    /// 按住 Shift 追加/翻转/替换次要键，最多 3 键。
    pub(crate) fn apply_directory_sort(
        &mut self,
        col: usize,
        shift: bool,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.mode != ViewMode::Directory {
            return;
        }
        let field = self.sort_field_for_col(col, cx);
        let mut spec = self.workspace.sort_spec.clone();
        super::workspace::update_sort_spec(&mut spec, field, shift);
        let paths: Vec<String> = self
            .workspace
            .selected_rows
            .iter()
            .filter_map(|&i| self.workspace.rows.get(i))
            .map(|h| h.path.clone())
            .collect();
        let focus_path = self
            .workspace
            .selected
            .and_then(|i| self.workspace.rows.get(i))
            .map(|h| h.path.clone());
        self.workspace.sort_spec = spec;
        // 属性列用已读到的值排序；缺失值排最后，读取完成后再排一次。
        let mut rows = std::mem::take(&mut self.workspace.rows);
        if self.workspace.sort_spec.is_empty() {
            super::workspace::sort_directory_rows(&mut rows, 0, false);
        } else {
            self.sort_rows_for_spec(&mut rows, cx);
        }
        self.workspace.rows = rows;
        self.workspace.selected_rows = paths
            .iter()
            .filter_map(|p| {
                self.workspace
                    .rows
                    .iter()
                    .position(|h| key(Path::new(&h.path)) == key(Path::new(p)))
            })
            .collect();
        self.workspace.selected = focus_path.as_ref().and_then(|p| {
            self.workspace
                .rows
                .iter()
                .position(|h| key(Path::new(&h.path)) == key(Path::new(p)))
        });
        // The table entity is mid-dispatch (it invoked this sort), so the
        // delegate refresh must run after it releases its borrow.
        let rows = self.workspace.rows.clone();
        let selected = self.workspace.selected;
        let table = self.workspace.table.clone();
        cx.defer(move |cx| {
            table.update(cx, |t, cx| {
                t.delegate_mut().hits = rows;
                t.refresh(cx);
                if let Some(ix) = selected {
                    t.set_selected_row(ix, cx);
                } else {
                    t.clear_selection(cx);
                }
            })
        });
        cx.notify();
    }
    /// Current sticky multi-key sort spec for header icons (single source of
    /// truth lives in the workspace; the delegate never caches it).
    pub(in crate::ui) fn directory_sort_terms(&self) -> &[super::workspace::SortTerm] {
        &self.workspace.sort_spec
    }
    pub(crate) fn table_selected_event(
        &mut self,
        search: bool,
        row: usize,
        cx: &mut Context<Self>,
    ) {
        if !self.file_rows_current(search) { return; }
        if self.file_actions.pointer_event.take() == Some((search, row)) {
            cx.notify();
            return;
        }
        if search {
            self.set_selected(Some(row), cx);
        } else {
            self.workspace_select(row, cx);
        }
    }
    pub(crate) fn prepare_context_row(&mut self, search: bool, row: usize, cx: &mut Context<Self>) {
        if !self.file_rows_current(search) { return; }
        let set = if search {
            &mut self.search_selection
        } else {
            &mut self.workspace.selected_rows
        };
        if !set.contains(&row) {
            set.clear();
            set.insert(row);
        }
        if search {
            self.selected = Some(row);
        } else {
            self.workspace.selected = Some(row);
        }
        self.file_actions.pointer_event = Some((search, row));
        self.preview_active_selection(cx);
        cx.notify();
    }
    fn paste_directory(&self) -> Option<PathBuf> {
        if !self.file_scope_current() { return None; }
        if self.workspace.mode == ViewMode::Directory {
            Some(self.workspace.location.clone())
        } else {
            self.active_workspace_hit()
                .filter(|h| h.is_directory)
                .map(|h| h.path.into())
        }
    }
    pub(super) fn finish_native_menu_focus(
        &mut self,
        token: crate::preview_visibility::MenuToken,
        cx: &mut Context<Self>,
    ) {
        if self.file_actions.native_menu.finish(token) {
            let epoch = self.file_actions.context_epoch;
            self.file_actions.native_menu_focus_subscription = None;
            // The menu click dispatches its action on the next turn, after
            // dismiss has already restored the previous focus. Keep the row
            // snapshot until that action consumes it.
            let owner = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = owner.update(cx, |this, cx| {
                    if this.file_actions.context_armed && this.file_actions.context_epoch == epoch {
                        this.file_actions.context_armed = false;
                        this.file_actions.context_blank = false;
                        this.file_actions.context_hits.clear();
                    }
                    cx.notify();
                });
            });
            cx.notify();
        }
    }
    pub(super) fn dismiss_file_menu(&mut self, cx: &mut Context<Self>) {
        if self.file_actions.keyboard_menu.take().is_some() {
            self.file_actions.menu_subscription = None;
            if let Some(token) = self.file_actions.keyboard_menu_token.take() {
                self.finish_native_menu_focus(token, cx);
            }
            cx.notify();
        }
    }
    pub(super) fn track_native_menu_focus(
        &mut self,
        focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> crate::preview_visibility::MenuToken {
        let token = self.file_actions.native_menu.begin();
        #[cfg(windows)]
        if let Some(client) = &self.preview.native {
            client.surface.set_suppressed(true);
        }
        let domain = focus.clone();
        self.file_actions.native_menu_focus_subscription =
            Some(
                cx.on_focus_out(&focus, window, move |_this, _, window, cx| {
                    let domain = domain.clone();
                    cx.defer_in(window, move |this, window, cx| {
                        if !domain.contains_focused(window, cx) {
                            this.finish_native_menu_focus(token, cx);
                        }
                    });
                }),
            );
        cx.notify();
        token
    }
    pub(crate) fn file_context_menu(
        &mut self,
        menu: PopupMenu,
        blank: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PopupMenu {
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        self.shell_more = None;
        self.track_native_menu_focus(menu.focus_handle(cx), window, cx);
        self.build_file_context_menu(menu, blank, window, cx)
            .action_context(self.focus.clone())
    }
    fn build_file_context_menu(
        &mut self,
        menu: PopupMenu,
        blank: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> PopupMenu {
        use crate::interaction_logic::{FileMenuContext, file_menu_context};
        let hits = self.selected_file_hits();
        let context = file_menu_context(
            blank,
            hits.len(),
            hits.first().is_some_and(|h| h.is_directory),
        );
        let blank = context == FileMenuContext::Blank;
        self.file_actions.context_epoch = self.file_actions.context_epoch.wrapping_add(1);
        self.file_actions.context_armed = true;
        self.file_actions.context_blank = blank;
        self.file_actions.context_hits = if blank { Vec::new() } else { hits.clone() };
        let single = matches!(context, FileMenuContext::File | FileMenuContext::Directory);
        let directory = context == FileMenuContext::Directory;
        let busy = self.file_actions.busy || self.workspace.op_busy;
        // 归档虚拟目录只读：写操作与 Shell 宿主操作全部禁用（合成路径不是真实文件）。
        let readonly_kind = self.location_readonly_kind();
        let archive_ro = self.workspace.archive.is_some() || readonly_kind.is_some();
        let lock = busy || archive_ro;
        let paste = !self.file_actions.clipboard.sources.is_empty()
            && !busy
            && !archive_ro
            && (!blank || self.workspace.mode == ViewMode::Directory)
            && self.paste_directory().is_some();
        if blank {
            let fit = if self.workspace.mode == ViewMode::Search {
                self.session.read(cx).prefs.search_fit_columns
            } else {
                self.session.read(cx).prefs.browser_fit_columns
            };
            let blank_favorite = self.workspace.mode == ViewMode::Directory
                && self
                    .session
                    .read(cx)
                    .prefs
                    .browser_favorites
                    .iter()
                    .any(|p| key(Path::new(p)) == key(&self.workspace.location));
            return menu
                .menu_with_icon("刷新", IconName::RefreshCw, Box::new(WorkspaceRefresh))
                .menu_with_icon_and_disabled(
                    "撤销上一步 (Ctrl+Z)",
                    Icon::default().path("icons/undo-2.svg"),
                    Box::new(UndoLast),
                    self.file_actions.busy || self.file_actions.undo.is_empty() || archive_ro,
                )
                .menu_with_icon_and_disabled(
                    "重做 (Ctrl+Y)",
                    IconName::RefreshCw,
                    Box::new(RedoLast),
                    self.file_actions.busy || self.file_actions.redo.is_empty() || archive_ro,
                )
                .menu_with_icon_and_disabled(
                    "全选（当前已加载）",
                    IconName::Check,
                    Box::new(ContextSelectAll),
                    self.workspace.mode == ViewMode::Usage
                        || if self.workspace.mode == ViewMode::Search {
                            self.hits.is_empty()
                        } else {
                            self.workspace.rows.is_empty()
                        },
                )
                .menu_with_icon_and_disabled(
                    if fit {
                        "停用自动适宽"
                    } else {
                        "自动适应列宽"
                    },
                    Icon::default().path("icons/columns-3.svg"),
                    Box::new(ContextAutoFit),
                    self.workspace.mode == ViewMode::Usage,
                )
                .when(self.workspace.mode == ViewMode::Directory && !archive_ro, |menu| {
                    menu.separator()
                        .menu_with_icon_and_disabled(
                            "粘贴文件…",
                            Icon::default().path("icons/clipboard-paste.svg"),
                            Box::new(ContextPaste),
                            !paste,
                        )
                        .separator()
                        .menu_with_icon(
                            "分析当前目录占用",
                            IconName::ChartPie,
                            Box::new(ContextAnalyze),
                        )
                        .menu_with_icon(
                            "在当前目录范围搜索",
                            IconName::Search,
                            Box::new(ContextScope),
                        )
                        .menu_with_icon(
                            "整理规则…（预览后应用）",
                            Icon::default().path("icons/funnel.svg"),
                            Box::new(OpenOrganizer),
                        )
                        .menu_with_icon(
                            "应用内测速…",
                            Icon::default().path("icons/gauge.svg"),
                            Box::new(OpenSpeedTest),
                        )
                        .menu_with_icon(
                            if blank_favorite {
                                "取消收藏此目录"
                            } else {
                                "收藏此目录"
                            },
                            if blank_favorite {
                                IconName::StarOff
                            } else {
                                IconName::Star
                            },
                            Box::new(ContextToggleFavorite),
                        )
                });
        }
        // Favorites are directory shortcuts. A file resolves to its parent, a
        // folder to itself, and blank space in a directory to that directory.
        let favorite_target = if blank {
            Some((self.workspace.location.clone(), "此目录"))
        } else if single {
            let path = &hits[0].path;
            if hits[0].is_directory {
                Some((PathBuf::from(path), "此目录"))
            } else {
                crate::interaction_logic::locate_parent(path)
                    .map(|parent| (PathBuf::from(parent), "所在目录"))
            }
        } else {
            None
        };
        let show_favorite = favorite_target.is_some();
        let (favorite_label, favorite_icon) = match &favorite_target {
            Some((path, noun)) => {
                let fav = self
                    .session
                    .read(cx)
                    .prefs
                    .browser_favorites
                    .iter()
                    .any(|p| key(Path::new(p)) == key(path));
                let verb = if fav { "取消收藏" } else { "收藏" };
                let label: &'static str = match (verb, *noun) {
                    ("收藏", "此目录") => "收藏此目录",
                    ("收藏", _) => "收藏所在目录",
                    (_, "此目录") => "取消收藏此目录",
                    (_, _) => "取消收藏所在目录",
                };
                (
                    label,
                    if fav {
                        IconName::StarOff
                    } else {
                        IconName::Star
                    },
                )
            }
            None => ("收藏此目录", IconName::Star),
        };
        let menu = self.tag_context_submenu(menu, window, cx);
        menu.menu_with_icon_and_disabled(
            "打开",
            IconName::ExternalLink,
            Box::new(ContextOpen),
            !single,
        )
        .when(!directory, |menu| {
            menu.menu_with_icon_and_disabled(
                "打开方式…",
                IconName::File,
                Box::new(ContextOpenWith),
                !single || archive_ro,
            )
        })
        // 搜索结果不是本机文件树的一部分，「定位所在目录」（跳到应用内父目录）
        // 才有意义；文件页则是本机路径，交给系统文件管理器更自然。
        .when(self.workspace.mode == ViewMode::Search, |menu| {
            menu.menu_with_icon_and_disabled(
                "定位所在目录",
                IconName::FolderOpen,
                Box::new(ContextLocate),
                !single,
            )
        })
        .when(self.workspace.mode != ViewMode::Search, |menu| {
            menu.menu_with_icon_and_disabled(
                "在文件资源管理器中显示",
                IconName::FolderOpen,
                Box::new(ContextLocate),
                !single || archive_ro,
            )
        })
        .when(self.workspace.mode == ViewMode::Directory && single, |menu| {
            menu.menu_with_icon(
                if directory {
                    "在新标签页中打开"
                } else {
                    "在新标签页中打开所在目录"
                },
                Icon::default().path("icons/folder-plus.svg"),
                Box::new(ContextOpenInNewTab),
            )
        })
        .when(show_favorite && !archive_ro, |menu| {
            menu.menu_with_icon(favorite_label, favorite_icon, Box::new(ContextToggleFavorite))
        })
        .separator()
        .menu_with_icon("复制路径", IconName::Copy, Box::new(ContextCopyPath))
        .menu_with_icon_and_disabled("复制文件", IconName::Copy, Box::new(ContextCopy), lock)
        .menu_with_icon_and_disabled(
            "剪切文件",
            Icon::default().path("icons/scissors.svg"),
            Box::new(ContextCut),
            lock,
        )
        .menu_with_icon_and_disabled(
            "粘贴文件…",
            Icon::default().path("icons/clipboard-paste.svg"),
            Box::new(ContextPaste),
            !paste,
        )
        .when(self.dual.is_some(), |menu| {
            menu.menu_with_icon_and_disabled(
                "复制到另一栏 (Alt+C)",
                IconName::Copy,
                Box::new(ContextDualCopy),
                hits.is_empty() || lock,
            )
            .menu_with_icon_and_disabled(
                "移动到另一栏 (Alt+M)",
                Icon::default().path("icons/scissors.svg"),
                Box::new(ContextDualMove),
                hits.is_empty() || lock,
            )
        })
        .menu_with_icon_and_disabled(
            "添加到暂存架",
            Icon::default().path("icons/shelving-unit.svg"),
            Box::new(ContextShelfAdd),
            hits.is_empty() || lock,
        )
        .menu_with_icon_and_disabled(
            "重命名…",
            Icon::default().path("icons/square-pen.svg"),
            Box::new(ContextRename),
            !single || lock,
        )
        // 新建只在目录页的空白处（或根目录本身）有意义。
        .when(directory, |menu| {
            menu.menu_with_icon_and_disabled(
                "新建文件夹",
                Icon::default().path("icons/folder-plus.svg"),
                Box::new(ContextNewFolder),
                lock,
            )
        })
        .menu_with_icon_and_disabled(
            "删除到回收站",
            Icon::default().path("icons/trash.svg"),
            Box::new(ContextDelete),
            hits.is_empty() || lock,
        )
        .when(directory && !archive_ro, |menu| {
            menu.separator()
                .menu_with_icon(
                    "分析此目录占用",
                    IconName::ChartPie,
                    Box::new(ContextAnalyze),
                )
                .menu_with_icon("在此目录范围搜索", IconName::Search, Box::new(ContextScope))
        })
        .separator()
        .menu_with_icon_and_disabled(
            "属性",
            IconName::Info,
            Box::new(ContextProperties),
            !single || archive_ro,
        )
        .when(!archive_ro, |menu| {
            menu.separator().item(self.shell_more_menu_item(cx))
        })
    }
    pub(crate) fn show_file_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_page.is_some() {
            return;
        }
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        let menu = PopupMenu::build(window, cx, |menu, window, cx| {
            self.build_file_context_menu(menu, false, window, cx)
                .action_context(self.focus.clone())
        });
        let token = self.track_native_menu_focus(menu.read(cx).focus_handle(cx), window, cx);
        self.file_actions.keyboard_menu_token = Some(token);
        self.file_actions.menu_subscription =
            Some(cx.subscribe(&menu, move |this, _, _: &DismissEvent, cx| {
                if this.file_actions.keyboard_menu_token != Some(token) {
                    return;
                }
                this.file_actions.keyboard_menu_token = None;
                this.finish_native_menu_focus(token, cx);
                this.file_actions.keyboard_menu = None;
                this.file_actions.menu_subscription = None;
                cx.notify();
            }));
        menu.read(cx).focus_handle(cx).focus(window, cx);
        self.file_actions.keyboard_menu_position = window.mouse_position();
        self.file_actions.keyboard_menu = Some(menu);
        cx.notify();
    }
    pub(super) fn cancel_active_batch_before_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.file_actions.busy {
            self.file_actions.cancel.store(true, Ordering::Release);
            self.file_actions.summary =
                "正在取消文件操作；安全收尾后请再次关闭窗口，已完成项不会自动撤销".into();
            cx.notify();
            true
        } else {
            false
        }
    }
    /// 记下可撤销操作（新的用户操作会清空重做栈），最多 50 条。
    pub(super) fn push_undo(&mut self, entry: UndoEntry) {
        self.file_actions.push_undo(entry);
    }

    /// 撤销/重做流转时压栈：不清空重做栈。
    fn push_undo_keep_redo(&mut self, entry: UndoEntry) {
        self.file_actions.push_undo_keep_redo(entry);
    }

    /// 撤销后把可重做的操作压入重做栈（最多 50 条）。
    fn push_redo(&mut self, entry: UndoEntry) {
        self.file_actions.push_redo(entry);
    }

    pub(super) fn record_rename_undo(
        &mut self,
        from: PathBuf,
        to: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.rekey_tags_on_change(&from, &to, cx);
        self.push_undo(UndoEntry::Rename { from, to });
    }

    pub(super) fn record_move_undo(
        &mut self,
        from: PathBuf,
        to: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.rekey_tags_on_change(&from, &to, cx);
        self.push_undo(UndoEntry::Move { from, to });
    }

    pub(super) fn record_copy_undo(&mut self, to: PathBuf) {
        self.push_undo(UndoEntry::Copy { to });
    }

    /// Ctrl+Z：撤销上一步（重命名/移动/复制/新建文件夹/删除到回收站）。
    pub(crate) fn undo_last(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.file_actions.undo.pop() else {
            self.transient_file_notice("没有可撤销的操作".into(), cx);
            return;
        };
        match entry {
            UndoEntry::Rename { from, to } => {
                let what = format!("{} → {}", to.display(), from.display());
                let r = if !to.exists() {
                    Err("目标已不存在，无法撤销".to_string())
                } else if from.exists() {
                    Err(format!("原位置已有同名项：{}", from.display()))
                } else {
                    std::fs::rename(&to, &from).map_err(|e| format!("撤销失败：{e}"))
                };
                match r {
                    Ok(()) => {
                        self.rekey_tags_on_change(&to, &from, cx);
                        self.push_redo(UndoEntry::Rename { from, to });
                        self.transient_file_notice(format!("已撤销：{what}"), cx);
                        self.workspace_refresh(cx);
                    }
                    Err(e) => self.transient_file_notice(e, cx),
                }
            }
            UndoEntry::Move { from, to } => {
                let what = format!("{} → {}", to.display(), from.display());
                let r = if !to.exists() {
                    Err("目标已不存在，无法撤销".to_string())
                } else if from.exists() {
                    Err(format!("原位置已有同名项：{}", from.display()))
                } else {
                    std::fs::rename(&to, &from).map_err(|e| format!("撤销失败：{e}"))
                };
                match r {
                    Ok(()) => {
                        self.rekey_tags_on_change(&to, &from, cx);
                        self.push_redo(UndoEntry::Move { from, to });
                        self.transient_file_notice(format!("已撤销：{what}"), cx);
                        self.workspace_refresh(cx);
                    }
                    Err(e) => self.transient_file_notice(e, cx),
                }
            }
            UndoEntry::Copy { to } => match recycle_paths(std::slice::from_ref(&to)) {
                Ok(()) => {
                    self.transient_file_notice(
                        format!("已撤销：删除复制出的 {}", to.display()),
                        cx,
                    );
                    self.workspace_refresh(cx);
                }
                Err(e) => self.transient_file_notice(e, cx),
            },
            UndoEntry::NewFolder { path } => match recycle_paths(std::slice::from_ref(&path)) {
                Ok(()) => {
                    self.transient_file_notice(
                        format!("已撤销：删除新建的 {}", path.display()),
                        cx,
                    );
                    self.workspace_refresh(cx);
                }
                Err(e) => self.transient_file_notice(e, cx),
            },
            UndoEntry::Recycle { pairs } => {
                let (restored, failed, first_err) = restore_recycled_pairs(pairs);
                if restored.is_empty() {
                    // 全部失败：条目放回撤销栈，修好条件后 Ctrl+Z 仍可重试
                    if !failed.is_empty() {
                        self.file_actions
                            .undo
                            .push(UndoEntry::Recycle { pairs: failed });
                    }
                    self.transient_file_notice(
                        first_err.unwrap_or_else(|| "撤销删除失败".into()),
                        cx,
                    );
                } else {
                    let n = restored.len();
                    self.push_redo(UndoEntry::Recycle { pairs: restored });
                    if failed.is_empty() {
                        self.transient_file_notice(format!("已撤销：从回收站还原 {n} 项"), cx);
                    } else {
                        // 部分成功：剩余仍在回收站，放回撤销栈可再次尝试
                        self.file_actions
                            .undo
                            .push(UndoEntry::Recycle { pairs: failed });
                        let e = first_err.unwrap_or_default();
                        self.transient_file_notice(
                            format!("已还原 {n} 项；其余仍在回收站：{e}"),
                            cx,
                        );
                    }
                    self.workspace_refresh(cx);
                }
            }
        }
        cx.notify();
    }

    /// Ctrl+Y：重做上一步撤销。撤销操作本身再执行一遍，成功则压回撤销栈（不清空重做栈）。
    pub(crate) fn redo_last(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.file_actions.redo.pop() else {
            self.transient_file_notice("没有可重做的操作".into(), cx);
            return;
        };
        match entry {
            UndoEntry::Rename { from, to } => {
                self.redo_rename_like(from, to, false, cx);
            }
            UndoEntry::Move { from, to } => {
                self.redo_rename_like(from, to, true, cx);
            }
            UndoEntry::Copy { .. } => {
                self.transient_file_notice("复制操作不支持重做".into(), cx);
            }
            UndoEntry::NewFolder { path } => match std::fs::create_dir(&path) {
                Ok(()) => {
                    let name = path
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    self.push_undo_keep_redo(UndoEntry::NewFolder { path });
                    self.transient_file_notice(format!("已重做：新建文件夹 {name}"), cx);
                    self.workspace_refresh(cx);
                }
                Err(e) => self.transient_file_notice(format!("重做失败：{e}"), cx),
            },
            UndoEntry::Recycle { pairs } => {
                let originals: Vec<PathBuf> = pairs.into_iter().map(|(o, _)| o).collect();
                if originals.is_empty() {
                    cx.notify();
                    return;
                }
                let count = originals.len();
                self.file_actions.busy = true;
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move { recycle_with_mapping(&originals) })
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        this.file_actions.busy = false;
                        match result {
                            Ok(new_pairs) => {
                                let mapped = new_pairs.len();
                                if !new_pairs.is_empty() {
                                    this.push_undo_keep_redo(UndoEntry::Recycle {
                                        pairs: new_pairs,
                                    });
                                }
                                if mapped == count {
                                    this.transient_file_notice(
                                        format!("已重做：删除 {count} 项到回收站"),
                                        cx,
                                    );
                                } else {
                                    this.transient_file_notice(
                                        format!(
                                            "已重做：{mapped}/{count} 项进入回收站（其余未能建立撤销映射）"
                                        ),
                                        cx,
                                    );
                                }
                                this.workspace_refresh(cx);
                            }
                            Err(e) => this.transient_file_notice(e, cx),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }

    fn redo_rename_like(
        &mut self,
        from: PathBuf,
        to: PathBuf,
        is_move: bool,
        cx: &mut Context<Self>,
    ) {
        let what = format!("{} → {}", from.display(), to.display());
        let r = if !from.exists() {
            Err("源已不存在，无法重做".to_string())
        } else if to.exists() {
            Err(format!("目标位置已有同名项：{}", to.display()))
        } else {
            std::fs::rename(&from, &to).map_err(|e| format!("重做失败：{e}"))
        };
        match r {
            Ok(()) => {
                self.rekey_tags_on_change(&from, &to, cx);
                let entry = if is_move {
                    UndoEntry::Move { from, to }
                } else {
                    UndoEntry::Rename { from, to }
                };
                self.push_undo_keep_redo(entry);
                self.transient_file_notice(format!("已重做：{what}"), cx);
                self.workspace_refresh(cx);
            }
            Err(e) => self.transient_file_notice(e, cx),
        }
    }

    /// 删除到回收站（Del / 菜单）。统一走 `recycle_with_mapping`：可快速路径
    /// （默认关，FINDX_FAST_RECYCLE=1）、可撤销（Ctrl+Z 还原）、不永久删除。
    pub(crate) fn delete_hits_to_recycle_bin(
        &mut self,
        hits: Vec<SearchHitDto>,
        cx: &mut Context<Self>,
    ) {
        if self.file_actions.busy {
            return;
        }
        let paths: Vec<PathBuf> = hits
            .iter()
            .map(|h| PathBuf::from(&h.path))
            .filter(|p| p.exists())
            .collect();
        if paths.is_empty() {
            self.transient_file_notice("没有可删除的项".into(), cx);
            return;
        }
        let count = paths.len();
        self.file_actions.busy = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { recycle_with_mapping(&paths) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.file_actions.busy = false;
                match result {
                    Ok(pairs) => {
                        let mapped = pairs.len();
                        if !pairs.is_empty() {
                            this.push_undo(UndoEntry::Recycle { pairs });
                        }
                        let tip = if mapped > 0 {
                            format!("已删除 {count} 项到回收站（Ctrl+Z 可撤销）")
                        } else {
                            format!("已删除 {count} 项到回收站（可在回收站还原）")
                        };
                        this.transient_file_notice(tip, cx);
                        this.workspace_refresh(cx);
                    }
                    Err(e) => this.transient_file_notice(e, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 在当前目录新建文件夹（Ctrl+Shift+N）。名字冲突时顺延 “新建文件夹 (2)”。
    pub(crate) fn create_folder_in_current_dir(&mut self, cx: &mut Context<Self>) {
        if self.workspace.mode != ViewMode::Directory {
            return;
        }
        let parent = self.workspace.location.clone();
        let name = unique_folder_name(&parent);
        match std::fs::create_dir(parent.join(&name)) {
            Ok(()) => {
                self.push_undo(UndoEntry::NewFolder {
                    path: parent.join(&name),
                });
                self.transient_file_notice(format!("已新建文件夹：{name}"), cx);
                self.workspace_refresh(cx);
            }
            Err(e) => self.transient_file_notice(format!("新建文件夹失败：{e}"), cx),
        }
    }

    pub(crate) fn context_action(
        &mut self,
        kind: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let menu_snapshot = self.file_actions.context_armed.then(|| {
            self.file_actions.context_armed = false;
            self.file_actions.context_epoch = self.file_actions.context_epoch.wrapping_add(1);
            (
                std::mem::take(&mut self.file_actions.context_blank),
                std::mem::take(&mut self.file_actions.context_hits),
            )
        });
        let editor_focused = self.text_edit_active(window, cx);
        let resolved = crate::interaction_logic::resolve_context_rows(
            menu_snapshot,
            editor_focused,
            self.file_scope_current(),
            self.selected_file_hits(),
        );
        let (blank, hits) = match resolved {
            crate::interaction_logic::ContextResolution::Ignored => return,
            crate::interaction_logic::ContextResolution::Blank => (true, Vec::new()),
            crate::interaction_logic::ContextResolution::Rows(hits) => (false, hits),
        };
        let single = hits.len() == 1;
        // 归档虚拟目录只读：写操作、Shell 宿主操作、暂存架/双栏发送一律拦截并提示。
        if let Some(kind_label) = self.location_readonly_kind() {
            if matches!(kind, 1 | 2 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 13 | 14 | 15 | 16 | 17 | 18) {
                self.transient_file_notice(
                    format!("{kind_label}：不支持修改、删除、新建或跨位置发送"),
                    cx,
                );
                cx.notify();
                return;
            }
        }
        // 归档虚拟目录只读：写操作、Shell 宿主操作、暂存架/双栏发送一律拦截并提示。
        if self.workspace.archive.is_some() && matches!(kind, 1 | 2 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 13 | 14 | 15 | 16 | 17 | 18) {
            self.transient_file_notice(
                "压缩包内为只读浏览：请先解压或复制到外部目录再操作".into(),
                cx,
            );
            cx.notify();
            return;
        }
        let current_root = self.workspace.mode == ViewMode::Directory && (blank || hits.is_empty());
        match kind {
            0 if single => self.workspace_open_hit(hits[0].clone(), cx),
            1 if single && !hits[0].is_directory => {
                self.open_shell_dialog(hits[0].clone(), crate::open_path::ShellDialog::OpenWith, cx)
            }
            2 if single && self.workspace.mode == ViewMode::Search => {
                self.reveal_in_directory(&hits[0], cx)
            }
            2 if single => self.reveal_in_file_manager(&hits[0], cx),
            11 if single => {
                let target = if hits[0].is_directory {
                    PathBuf::from(&hits[0].path)
                } else {
                    match crate::interaction_logic::locate_parent(&hits[0].path) {
                        Some(parent) => PathBuf::from(parent),
                        None => {
                            self.transient_file_notice("无法打开：没有上级目录".into(), cx);
                            return;
                        }
                    }
                };
                self.open_directory_in_new_tab(target, window, cx);
            }
            3 if !hits.is_empty() => {
                cx.write_to_clipboard(ClipboardItem::new_string(
                    hits.iter()
                        .map(|h| h.path.clone())
                        .collect::<Vec<_>>()
                        .join("\r\n"),
                ));
                self.transient_file_notice(format!("已复制 {} 条路径", hits.len()), cx);
            }
            4 | 5 if !hits.is_empty() && !self.file_actions.busy => {
                self.capture_file_clipboard(hits, kind == 5, cx)
            }
            6 if !self.file_actions.busy
                && !self.file_actions.clipboard.sources.is_empty()
                && (!blank || self.workspace.mode == ViewMode::Directory) =>
            {
                self.file_actions.confirm_target = self.paste_directory();
            }
            7 if single && !self.file_actions.busy => {
                self.begin_workspace_operation(FileAction::Rename, hits[0].clone(), window, cx)
            }
            8 if single => self.open_shell_dialog(
                hits[0].clone(),
                crate::open_path::ShellDialog::Properties,
                cx,
            ),
            9 if current_root => self.analyze_directory(self.workspace.location.clone(), cx),
            9 if single && hits[0].is_directory => {
                self.analyze_directory(PathBuf::from(&hits[0].path), cx);
            }
            10 if current_root => {
                self.begin_scoped_search(self.workspace.location.clone(), window, cx)
            }
            10 if single && hits[0].is_directory => {
                self.begin_scoped_search(hits[0].path.clone().into(), window, cx)
            }
            11 => {
                if self.workspace.mode == ViewMode::Search {
                    self.search_selection = (0..self.hits.len()).collect();
                } else if self.workspace.mode == ViewMode::Directory {
                    self.workspace.selected_rows = (0..self.workspace.rows.len()).collect();
                }
                self.preview_active_selection(cx);
            }
            13 if single => {
                let target = if hits[0].is_directory {
                    PathBuf::from(&hits[0].path)
                } else {
                    match crate::interaction_logic::locate_parent(&hits[0].path) {
                        Some(parent) => PathBuf::from(parent),
                        None => return,
                    }
                };
                self.toggle_favorite(target, cx);
            }
            13 if current_root => {
                let path = self.workspace.location.clone();
                self.toggle_favorite(path, cx);
            }
            // 删除到回收站：与资源管理器同一语义（可撤销，不永久删）。
            14 if !hits.is_empty() && !self.file_actions.busy => {
                self.delete_hits_to_recycle_bin(hits, cx)
            }
            // 新建文件夹：目录页空白处/根目录。
            15 if self.workspace.mode == ViewMode::Directory && current_root => {
                self.create_folder_in_current_dir(cx)
            }
            // 添加到跨目录暂存架。
            16 if !hits.is_empty() => {
                let paths = hits
                    .iter()
                    .map(|h| PathBuf::from(&h.path))
                    .collect::<Vec<_>>();
                let added = self.shelf.add(paths);
                if added > 0 {
                    self.shelf_open = true;
                }
                let total = self.shelf.len();
                self.transient_file_notice(
                    format!("已加入暂存架：{added} 项（共 {total} 项）"),
                    cx,
                );
                cx.notify();
            }
            // 双栏：复制/移动到另一栏（另一栏未打开时给出提示）。
            17 if !hits.is_empty() && !self.file_actions.busy => {
                self.dual_send_hits_from_main(hits, false, cx)
            }
            18 if !hits.is_empty() && !self.file_actions.busy => {
                self.dual_send_hits_from_main(hits, true, cx)
            }
            12 if self.workspace.mode != ViewMode::Usage => {
                let search = self.workspace.mode == ViewMode::Search;
                self.session.update(cx, |s, cx| {
                    if search {
                        s.prefs.search_fit_columns = !s.prefs.search_fit_columns;
                    } else {
                        s.prefs.browser_fit_columns = !s.prefs.browser_fit_columns;
                    }
                    crate::session::persist_prefs(s.prefs.clone(), cx);
                });
            }
            _ => {}
        }
        cx.notify();
    }
    pub(super) fn cancel_file_background(&self) {
        self.file_actions
            .snapshot_cancel
            .store(true, Ordering::Release);
        self.file_actions.cancel.store(true, Ordering::Release);
    }
    pub(super) fn reset_selected_identity_baselines(&mut self) {
        let keys = self
            .selected_file_hits()
            .iter()
            .map(|h| workspace::preview_stamp(&h.path, h.size, h.mtime))
            .collect::<Vec<_>>();
        for key in keys {
            self.file_actions.identity_baselines.remove(&key);
        }
        self.file_actions
            .snapshot_cancel
            .store(true, Ordering::Release);
        self.file_actions.snapshot_generation =
            self.file_actions.snapshot_generation.wrapping_add(1);
        self.file_actions.snapshot_key.clear();
        self.file_actions.snapshot_sources.clear();
        self.file_actions.snapshot_error = None;
        self.file_actions.snapshot_pending = false;
        self.file_actions.pending_clipboard = None;
        self.file_actions.pending_drop_target = None;
    }
    pub(super) fn refresh_selection_snapshot(&mut self, cx: &mut Context<Self>) {
        let hits = self.selected_file_hits();
        self.refresh_snapshot_for(hits, cx);
    }
    /// Snapshot identity for an explicit hit list (drag-and-drop builds its
    /// own list instead of going through the selection).
    fn refresh_snapshot_for(&mut self, hits: Vec<SearchHitDto>, cx: &mut Context<Self>) {
        let keys = hits
            .iter()
            .map(|h| workspace::preview_stamp(&h.path, h.size, h.mtime))
            .collect::<Vec<_>>();
        if self.file_actions.snapshot_key == keys {
            return;
        }
        let mut known = std::collections::HashMap::new();
        {
            let wanted = keys.iter().collect::<std::collections::HashSet<_>>();
            for (key, source) in self
                .file_actions
                .snapshot_key
                .iter()
                .zip(self.file_actions.snapshot_sources.iter())
            {
                if wanted.contains(key) {
                    known.insert(key.clone(), source.stamp);
                }
            }
        }
        for key in &keys {
            if let Some(stamp) = self.file_actions.identity_baselines.get(key) {
                known.entry(key.clone()).or_insert(*stamp);
            }
        }
        self.file_actions
            .snapshot_cancel
            .store(true, Ordering::Release);
        let cancel = Arc::new(AtomicBool::new(false));
        self.file_actions.snapshot_cancel = cancel.clone();
        self.file_actions.snapshot_generation =
            self.file_actions.snapshot_generation.wrapping_add(1);
        let generation = self.file_actions.snapshot_generation;
        self.file_actions.snapshot_key = keys.clone();
        self.file_actions.snapshot_sources.clear();
        self.file_actions.snapshot_error = None;
        self.file_actions.snapshot_pending = !keys.is_empty();
        if self.file_actions.pending_clipboard.take().is_some() {
            self.file_actions.summary = "选中项已更改；未记录文件剪贴板，请重新复制或剪切".into();
        }
        if keys.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(
                    async move { capture_selection_sources(hits, keys, known, cancel) },
                )
                .await;
            this.update(cx, |this, cx| {
                if this.file_actions.snapshot_generation != generation {
                    return;
                }
                this.file_actions.snapshot_pending = false;
                match result {
                    Ok(sources) => {
                        if this.file_actions.identity_baselines.len() + sources.len() > 4096 {
                            this.file_actions.identity_baselines.clear();
                        }
                        for (key, source) in sources.iter().take(4096) {
                            this.file_actions
                                .identity_baselines
                                .insert(key.clone(), source.stamp);
                        }
                        this.file_actions.snapshot_sources =
                            sources.into_iter().map(|(_, source)| source).collect();
                        if let Some(cut) = this.file_actions.pending_clipboard.take() {
                            this.finish_file_clipboard(cut, cx);
                        }
                    }
                    Err(error) => {
                        // 选中即快照身份：这是后台预检，用户没要求任何写操作。
                        // 索引里的 size/mtime 过期（WPS 缓存副本、刚保存的文件）时
                        // 以前会在这里直接把错误写进状态栏，于是「只是点了下一行」
                        // 底栏就永久挂一句「条目已变化或索引尚未更新；请刷新后重新选择」。
                        // 现在只留内部标记：真去复制/剪切/拖拽时会重新校验并给出针对性提示。
                        this.file_actions.snapshot_error = Some(error.clone());
                        if this.file_actions.pending_clipboard.take().is_some() {
                            this.file_actions.summary = error;
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
    /// Drag payload rule shared by table rows and grid cells: a selected
    /// row drags the whole selection, otherwise just itself.
    pub(crate) fn drag_hits_for_row(
        &self,
        row: usize,
        hits: &[SearchHitDto],
    ) -> Vec<SearchHitDto> {
        if self.workspace.selected_rows.contains(&row) {
            self.workspace
                .selected_rows
                .iter()
                .filter_map(|&i| hits.get(i))
                .cloned()
                .collect()
        } else {
            hits.get(row).into_iter().cloned().collect()
        }
    }
    /// Drag-and-drop entry: snapshot the dragged hits, then open the same
    /// paste-confirm dialog against `target`. Internal drags move (`cut`),
    /// OS drops copy. Dropping onto one of the dragged paths is a no-op.
    /// Predictive size warmup: hovering a directory (rows, grid cells,
    /// crumbs, back/up targets) or landing the selection on one warms the
    /// shared index cache, so entering it later fills sizes from cache.
    /// Dwell-debounced, single-flight, bounded LRU; silent on any failure.
    pub(crate) fn note_directory_hover(
        &mut self,
        path: PathBuf,
        hovering: bool,
        cx: &mut Context<Self>
    ) {
        if hovering {
            self.queue_prefetch(path, cx);
        }
    }
    pub(crate) fn queue_prefetch(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !path.is_absolute() {
            return;
        }
        let k = key(&path);
        if self.workspace.prefetch_done.iter().any(|p| *p == k) {
            return;
        }
        self.workspace.prefetch_cancel.store(true, Ordering::Release);
        let cancel = Arc::new(AtomicBool::new(false));
        self.workspace.prefetch_cancel = cancel.clone();

        cx.notify();
        let cache = self.workspace.usage_page_cache.clone();
        let stamp = self.workspace.engine_generation;
        let session = self.session.read(cx);
        let ipc = session.ipc.clone();
        let endpoint = session.endpoint.clone();
        drop(session);
        cx.spawn(async move |this, cx| {
            let first = cx
                .background_spawn(Self::fetch_indexed_children(
                    path.clone(),
                    stamp,
                    cache.clone(),
                    cancel.clone(),
                    ipc.clone(),
                    endpoint.clone(),
                ))
                .await;
            if first.is_ok() {
                let _ = this.update(cx, |this, _| {
                    if !this.workspace.prefetch_done.iter().any(|p| *p == k) {
                        this.workspace.prefetch_done.push_back(k.clone());
                        while this.workspace.prefetch_done.len() > 256 {
                            this.workspace.prefetch_done.pop_front();
                        }
                    }
                });
                // Second layer: warm grandchildren too, so diving two
                // levels stays instant. Bounded, shares the cancel token.
                let subs: Vec<PathBuf> = first
                    .as_ref()
                    .map(|listing| {
                        listing
                            .items
                            .entries
                            .iter()
                            .filter(|e| e.directory)
                            .take(15)
                            .map(|e| e.path.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                for sub in subs {
                    if cancel.load(Ordering::Acquire) {
                        break;
                    }
                    let ks = key(&sub);
                    let fresh = this
                        .update(cx, |this, _| {
                            !this.workspace.prefetch_done.iter().any(|p| *p == ks)
                        })
                        .unwrap_or(false);
                    if !fresh {
                        continue;
                    }
                    let got = cx
                        .background_spawn(Self::fetch_indexed_children(
                            sub,
                            stamp,
                            cache.clone(),
                            cancel.clone(),
                            ipc.clone(),
                            endpoint.clone(),
                        ))
                        .await;
                    if got.is_ok() {
                        let _ = this.update(cx, |this, _| {
                            this.workspace.prefetch_done.push_back(ks);
                            while this.workspace.prefetch_done.len() > 256 {
                                this.workspace.prefetch_done.pop_front();
                            }
                        });
                    }
                }
            }

        })
        .detach();
    }
    pub(crate) fn drop_files_on_directory(
        &mut self,
        hits: Vec<SearchHitDto>,
        cut: bool,
        target: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if hits.is_empty() || self.file_actions.busy {
            return;
        }
        if let Some(kind_label) = self.location_readonly_kind() {
            self.transient_file_notice(
                format!("{kind_label}：不支持把文件移入或写入"),
                cx,
            );
            cx.notify();
            return;
        }
        if target
            .to_str()
            .is_some_and(|text| crate::remote::is_remote_path(text) || crate::remote::is_virtual_path(text))
        {
            self.transient_file_notice(
                "目标位置为远端/虚拟文件夹（只读）：首期不支持上传或写入".into(),
                cx,
            );
            cx.notify();
            return;
        }
        if self.workspace.archive.is_some() {
            self.transient_file_notice(
                "当前处于压缩包内只读浏览：不支持写入或移出归档条目（请先解压）".into(),
                cx,
            );
            cx.notify();
            return;
        }
        let target_key = key(&target);
        if hits
            .iter()
            .any(|h| key(Path::new(&h.path)) == target_key)
        {
            self.transient_file_notice("不能放到所选项自身".into(), cx);
            return;
        }
        self.file_actions.clipboard_generation =
            self.file_actions.clipboard_generation.wrapping_add(1);
        self.file_actions.clipboard = Clipboard::default();
        self.file_actions.pending_drop_target = Some(target);
        self.refresh_selection_snapshot_for_drop(hits, cut, cx);
    }
    fn refresh_selection_snapshot_for_drop(
        &mut self,
        hits: Vec<SearchHitDto>,
        cut: bool,
        cx: &mut Context<Self>,
    ) {
        self.refresh_snapshot_for(hits, cx);
        if self.file_actions.snapshot_pending {
            self.file_actions.pending_clipboard = Some(cut);
            self.file_actions.summary = "正在核对所选文件身份；尚未记录文件剪贴板".into();
        } else {
            self.finish_file_clipboard(cut, cx);
        }
        cx.notify();
    }
    /// Build drop DTOs for OS-dragged paths. Size/mtime/is_dir come from a
    /// fresh stat so the identity check passes; the snapshot revalidates.
    pub(crate) fn external_hits(&self, paths: &[PathBuf]) -> Vec<SearchHitDto> {
        paths
            .iter()
            .map(|p| {
                let meta = std::fs::metadata(p).ok();
                let is_directory = meta.as_ref().is_some_and(|m| m.is_dir());
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.to_string_lossy().into_owned());
                SearchHitDto {
                    entry_idx: 0,
                    name,
                    path: p.to_string_lossy().into_owned(),
                    size: if is_directory {
                        0
                    } else {
                        meta.as_ref().map(|m| m.len()).unwrap_or(0)
                    },
                    mtime: meta
                        .as_ref()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                    is_directory,
                    name_highlight: Vec::new(),
                    snippet: String::new(), pinyin_hit: false, snippet_window: 0, snippet_total: 0,
                    ..Default::default()
                }
            })
            .collect()
    }
    fn capture_file_clipboard(
        &mut self,
        _hits: Vec<SearchHitDto>,
        cut: bool,
        cx: &mut Context<Self>,
    ) {        self.file_actions.clipboard_generation =
            self.file_actions.clipboard_generation.wrapping_add(1);
        // A failed new copy must not leave an older unrelated file list ready to paste.
        self.file_actions.clipboard = Clipboard::default();
        self.refresh_selection_snapshot(cx);
        if self.file_actions.snapshot_pending {
            self.file_actions.pending_clipboard = Some(cut);
            self.file_actions.summary = "正在核对所选文件身份；尚未记录文件剪贴板".into();
        } else {
            self.finish_file_clipboard(cut, cx);
        }
        cx.notify();
    }
    fn finish_file_clipboard(&mut self, cut: bool, cx: &mut Context<Self>) {
        if let Some(error) = self.file_actions.snapshot_error.clone() {
            self.file_actions.pending_drop_target = None;
            self.file_actions.summary = error;
            cx.notify();
            return;
        }
        let sources = self.file_actions.snapshot_sources.clone();
        if sources.is_empty() {
            self.file_actions.pending_drop_target = None;
            self.file_actions.summary = "没有可复制的有效文件；请重新选择".into();
            cx.notify();
            return;
        }
        let generation = self.file_actions.clipboard_generation;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    for source in &sources {
                        crate::file_identity::revalidate(&source.path, source.stamp)?;
                    }
                    Ok::<_, String>(sources)
                })
                .await;
            this.update(cx, |this, cx| {
                if this.file_actions.clipboard_generation != generation {
                    return;
                }
                match result {
                    Ok(sources) => {
                        let count = sources.len();
                        this.file_actions.clipboard = Clipboard { sources, cut };
                    this.sync_cut_marks(cx);
                        // Mirror the paths to the OS clipboard so Explorer can
                        // paste them; internal flow is unchanged. Best effort.
                        let paths = this
                            .file_actions
                            .clipboard
                            .sources
                            .iter()
                            .map(|s| s.path.clone())
                            .collect::<Vec<_>>();
                        crate::drop_clipboard::write_hdrop(&paths);
                        this.file_actions.summary = format!(
                            "应用内{} {count} 项，到目标目录粘贴；尚未修改源文件",
                            if cut { "剪切" } else { "复制" }
                        );
                        if let Some(target) =
                            this.file_actions.pending_drop_target.take()
                        {
                            this.file_actions.confirm_target = Some(target);
                        }
                    }
                    Err(error) => {
                        this.file_actions.pending_drop_target = None;
                        this.file_actions.summary = error;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
    pub(super) fn open_shell_dialog(
        &mut self,
        hit: SearchHitDto,
        dialog: crate::open_path::ShellDialog,
        cx: &mut Context<Self>,
    ) {
        if !self.ensure_selection_identity(&hit, cx) {
            if self.identity_pending {
                self.file_actions.pending_shell = Some((dialog, hit));
            } else {
                self.workspace.status = "位置不可用或身份已变化；请刷新后重选".into();
                return;
            }
            self.workspace.status = "正在核对文件身份…".into();
            return;
        }
        let Some(stamp) = self.selected_identity else {
            return;
        };
        self.pause_preview();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    crate::file_identity::revalidate(Path::new(&hit.path), stamp)?;
                    crate::open_path::shell_dialog(&hit.path, dialog)
                })
                .await;
            this.update(cx, |this, cx| {
                this.file_actions.summary = match result {
                    Ok(()) => "已请求系统对话框；不会绕过权限或修改默认关联".into(),
                    Err(_) => "系统对话框不可用；请检查文件关联或访问权限".into(),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
    /// 粘贴确认 / 冲突处理任一层弹窗开着。
    pub(super) fn has_paste_modal(&self) -> bool {
        self.file_actions.confirm_target.is_some() || self.file_actions.paste_conflicts.is_some()
    }

    /// Esc：先关冲突弹窗，再关确认弹窗；任意一层处理了就返回 true。
    pub(super) fn clear_paste_modal(&mut self) -> bool {
        if self.file_actions.paste_conflicts.take().is_some() {
            return true;
        }
        self.file_actions.confirm_target.take().is_some()
    }

    fn execute_paste(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.file_actions.confirm_target.take() else {
            return;
        };
        if self.file_actions.busy {
            return;
        }
        // 计划阶段：检测顶层同名冲突；无冲突直接开始，有冲突一次列全让用户三选一。
        let sources: Vec<PathBuf> = self
            .file_actions
            .clipboard
            .sources
            .iter()
            .map(|s| s.path.clone())
            .collect();
        let conflicts = findx2_actions::transfer::detect_conflicts(&sources, &target);
        if conflicts.is_empty() {
            self.start_paste_transfer(target, std::collections::HashMap::new(), cx);
            return;
        }
        let n = conflicts.len();
        self.file_actions.paste_conflicts = Some(PasteConflictState {
            target,
            conflicts,
            choices: vec![None; n],
            apply_rest: true,
        });
        cx.notify();
    }

    /// 冲突弹窗里为某一项选定处理方式；勾选「应用于其余项」时连带填满尚未决定的项。
    fn choose_paste_conflict(
        &mut self,
        index: usize,
        action: findx2_actions::transfer::ConflictAction,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.file_actions.paste_conflicts.as_mut() else {
            return;
        };
        if index >= state.choices.len() {
            return;
        }
        state.choices[index] = Some(action);
        if state.apply_rest {
            for choice in state.choices.iter_mut() {
                if choice.is_none() {
                    *choice = Some(action);
                }
            }
        }
        cx.notify();
    }

    fn choose_all_paste_conflicts(
        &mut self,
        action: findx2_actions::transfer::ConflictAction,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.file_actions.paste_conflicts.as_mut() else {
            return;
        };
        for choice in state.choices.iter_mut() {
            *choice = Some(action);
        }
        cx.notify();
    }

    fn confirm_paste_conflicts(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.file_actions.paste_conflicts.take() else {
            return;
        };
        if self.file_actions.busy {
            return;
        }
        let mut answers = std::collections::HashMap::new();
        for (conflict, choice) in state.conflicts.iter().zip(state.choices.iter()) {
            answers.insert(
                file_transfer::path_key(&conflict.src),
                choice.unwrap_or(findx2_actions::transfer::ConflictAction::Skip),
            );
        }
        self.start_paste_transfer(state.target, answers, cx);
    }

    fn start_paste_transfer(
        &mut self,
        target: PathBuf,
        answers: std::collections::HashMap<String, findx2_actions::transfer::ConflictAction>,
        cx: &mut Context<Self>,
    ) {
        self.pause_preview();
        self.file_actions.busy = true;
        self.file_actions.activity_dismissed = false;
        self.file_actions.show_report = false;
        self.file_actions.report.clear();
        self.file_actions.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.file_actions.cancel.clone();
        let clipboard = self.file_actions.clipboard.clone();
        let generation = self.file_actions.clipboard_generation;
        let target_for_dual = target.clone();
        // 速度/ETA 需要总量：剪贴板建立时已核对过每项的大小。
        let total_bytes = clipboard.sources.iter().map(|s| s.stamp.size).sum();
        let progress = Arc::new(file_transfer::BatchProgress::new(
            clipboard.sources.len(),
            total_bytes,
        ));
        self.file_actions.batch_progress = progress.clone();
        self.file_actions.batch_meter.reset(0);
        self.file_actions.batch_started = Some(std::time::Instant::now());
        self.file_actions.batch_speed_text.clear();
        self.file_actions.summary = "正在处理文件，可导航或取消；完成项不会自动撤销".into();
        let worker_progress = progress.clone();
        // 250ms 更新一次速度/ETA（4s 窗口；1.5s 无进展显示停滞）。
        let tick_progress = progress.clone();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        if !this.file_actions.busy {
                            return false;
                        }
                        let now = this
                            .file_actions
                            .batch_started
                            .map(|t| t.elapsed().as_millis() as u64)
                            .unwrap_or(0);
                        let done = tick_progress.done_bytes();
                        this.file_actions.batch_meter.observe(now, done);
                        let total = tick_progress.total_bytes();
                        let report = this.file_actions.batch_meter.report(now, total);
                        let speed = crate::transfer_progress::format_speed(report.speed_bps);
                        let eta = report
                            .eta_secs
                            .map(crate::transfer_progress::format_eta)
                            .filter(|s| !s.is_empty());
                        this.file_actions.batch_speed_text = match (speed.is_empty(), eta) {
                            (true, _) => if report.stalled { "停滞".into() } else { String::new() },
                            (false, Some(eta)) => format!("{speed} · 剩余 {eta}"),
                            (false, None) => speed,
                        };
                        if report.stalled && !this.file_actions.batch_speed_text.starts_with("停滞") {
                            this.file_actions.batch_speed_text =
                                format!("{} · 停滞", this.file_actions.batch_speed_text);
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    file_transfer::transfer_resolved(
                        &clipboard,
                        &target,
                        &cancel,
                        Some(&worker_progress),
                        &answers,
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                this.file_actions.busy = false;
                this.file_actions.summary = format!(
                    "{}，成功 {} / 跳过 {} / 失败 {}，索引稍后同步",
                    if result.cancelled {
                        "操作已取消"
                    } else {
                        "操作完成"
                    },
                    result.completed.len(),
                    result.skipped,
                    result.failed.len()
                );
                this.file_actions.report = result
                    .failed
                    .into_iter()
                    .map(|(p, e)| format!("{}：{}", workspace::display_path(&p), e))
                    .collect();
                if this.file_actions.clipboard.cut
                    && this.file_actions.clipboard_generation == generation
                {
                    this.file_actions
                        .clipboard
                        .sources
                        .retain(|s| !result.completed.contains(&s.path));
                    this.sync_cut_marks(cx);
                }
                this.workspace.cache.clear();
                this.workspace.scan_stale = true;
                if this.workspace.mode == ViewMode::Directory {
                    this.workspace_refresh(cx);
                }
                // 双栏联动：另一栏是目标（收到文件）或源（被移走）时自动刷新。
                if let Some(dual) = this.dual.as_ref() {
                    let dual_loc = dual.location.clone();
                    let recv = file_transfer::path_key(&dual_loc) == file_transfer::path_key(&target_for_dual);
                    let sent = result.completed.iter().any(|p| {
                        p.parent().is_some_and(|parent| {
                            file_transfer::path_key(parent) == file_transfer::path_key(&dual_loc)
                        })
                    });
                    let compare_on = dual.compare.is_some();
                    if recv || sent {
                        this.dual_navigate(dual_loc, cx);
                    } else if compare_on {
                        this.recompute_dual_compare(cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
    pub(super) fn render_paste_confirmation(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Self::tokens(cx);
        let target = self
            .file_actions
            .confirm_target
            .as_ref()
            .map(|p| workspace::display_path(p))
            .unwrap_or_default();
        div().absolute().inset_0().occlude().bg(rgba(0x00000066)).flex().items_center().justify_center().child(v_flex().w(px(480.)).max_w_full().m_4().p_5().gap_4().rounded_lg().border_1().border_color(t.border).bg(t.surface_raised).child(format!("确认{} {} 项",if self.file_actions.clipboard.cut{"移动"}else{"复制"},self.file_actions.clipboard.sources.len())).child(div().id("paste-target-path").text_sm().text_ellipsis().aria_description(target.clone()).child(target)).child(div().text_sm().text_color(t.text_secondary).child("同名项会先列出让你选 替换 / 跳过 / 保留两者；不选择时跳过。跨卷目录移动先完整复制再删源，失败不丢源；取消只停止后续工作，不保证撤销已完成项。操作前释放预览并核对物理身份。")).child(h_flex().justify_end().gap_2().child(Button::new("cancel-file-paste").label("取消").on_click(cx.listener(|this,_,_,cx|{this.file_actions.confirm_target=None;cx.notify();}))).child(Button::new("confirm-file-paste").primary().label("确认粘贴").on_click(cx.listener(|this,_,_,cx|this.execute_paste(cx))))))
    }
    /// 粘贴冲突处理弹窗：一次列全 替换 / 跳过 / 保留两者，支持「应用于其余项」与批量选择。
    pub(super) fn render_paste_conflicts(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use findx2_actions::transfer::ConflictAction;
        let t = Self::tokens(cx);
        let Some(state) = self.file_actions.paste_conflicts.as_ref() else {
            return div().into_any_element();
        };
        let target = workspace::display_path(&state.target);
        let cut = self.file_actions.clipboard.cut;
        let total = state.conflicts.len();
        let unresolved = state.choices.iter().filter(|c| c.is_none()).count();
        let apply_rest = state.apply_rest;
        let rows = state
            .conflicts
            .iter()
            .enumerate()
            .map(|(i, conflict)| {
                let choose = state.choices[i];
                let name = conflict
                    .src
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let kind = conflict.kind.label();
                let action_btn = |action: ConflictAction, label: &'static str| -> AnyElement {
                    let id = SharedString::from(format!("paste-conflict-{i}-{label}"));
                    let selected = choose == Some(action);
                    let base = if selected {
                        Button::new(id).primary().label(label)
                    } else {
                        Button::new(id).ghost().label(label)
                    };
                    base.on_click(cx.listener(move |this, _, _, cx| {
                        this.choose_paste_conflict(i, action, cx)
                    }))
                    .into_any_element()
                };
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .border_b_1()
                    .border_color(t.border_soft)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_sm().text_ellipsis().child(name))
                            .child(div().text_xs().text_color(t.text_secondary).child(kind)),
                    )
                    .child(action_btn(ConflictAction::Replace, "替换"))
                    .child(action_btn(ConflictAction::Skip, "跳过"))
                    .child(action_btn(ConflictAction::KeepBoth, "保留两者"))
            })
            .collect::<Vec<_>>();
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(rgba(0x00000066))
            .flex()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .w(px(560.))
                    .max_w_full()
                    .m_4()
                    .p_5()
                    .gap_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(t.border)
                    .bg(t.surface_raised)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(div().text_sm().child(format!("处理 {total} 个同名冲突")))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(t.text_secondary)
                                    .text_ellipsis()
                                    .child(target),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("paste-conflict-all-replace")
                                    .ghost()
                                    .label("全部替换")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.choose_all_paste_conflicts(ConflictAction::Replace, cx)
                                    })),
                            )
                            .child(
                                Button::new("paste-conflict-all-skip")
                                    .ghost()
                                    .label("全部跳过")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.choose_all_paste_conflicts(ConflictAction::Skip, cx)
                                    })),
                            )
                            .child(
                                Button::new("paste-conflict-all-keep")
                                    .ghost()
                                    .label("全部保留两者")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.choose_all_paste_conflicts(ConflictAction::KeepBoth, cx)
                                    })),
                            ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .max_h(px(300.))
                            .overflow_y_scrollbar()
                            .children(rows),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                            if let Some(state) =
                                                this.file_actions.paste_conflicts.as_mut()
                                            {
                                                state.apply_rest = !state.apply_rest;
                                            }
                                            cx.notify();
                                        }),
                                    )
                                    .child(
                                        div()
                                            .w(px(14.))
                                            .h(px(14.))
                                            .rounded_sm()
                                            .border_1()
                                            .border_color(if apply_rest { t.accent } else { t.border })
                                            .when(apply_rest, |d| d.bg(t.accent)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(t.text_secondary)
                                            .child("应用于其余项"),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .when(unresolved > 0, |h| {
                                        h.child(
                                            div()
                                                .text_xs()
                                                .text_color(t.text_secondary)
                                                .child(format!("{unresolved} 项未选择，按跳过处理")),
                                        )
                                    })
                                    .child(
                                        Button::new("cancel-paste-conflicts")
                                            .label("取消")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.file_actions.paste_conflicts = None;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("confirm-paste-conflicts")
                                            .primary()
                                            .label(if cut { "开始移动" } else { "开始复制" })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_paste_conflicts(cx)
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
    pub(super) fn render_file_activity(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Self::tokens(cx);
        let done_items = self
            .file_actions
            .batch_progress
            .items_done();
        let total_items = self
            .file_actions
            .batch_progress
            .items_total
            .load(Ordering::Relaxed);
        let done_bytes = self
            .file_actions
            .batch_progress
            .done_bytes();
        let total_bytes = self
            .file_actions
            .batch_progress
            .total_bytes();
        let ratio = if total_bytes > 0 {
            (done_bytes as f32 / total_bytes as f32).clamp(0.0, 1.0)
        } else if total_items > 0 {
            (done_items as f32 / total_items as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        v_flex()
            .w_full()
            .flex_shrink_0()
            .bg(t.surface)
            .border_t_1()
            .border_color(t.border)
            .when(self.file_actions.busy, |v| {
                v.child(
                    v_flex()
                        .w_full()
                        .px_3()
                        .pt_1()
                        .gap_1()
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .text_xs()
                                .text_color(t.text_secondary)
                                .child(format!(
                                    "批处理 {done_items} / {total_items} 项 · {} / {}",
                                    crate::search_logic::format_size(done_bytes, false),
                                    crate::search_logic::format_size(total_bytes, false)
                                ))
                                .child(self.file_actions.batch_speed_text.clone()),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(4.))
                                .rounded_sm()
                                .bg(t.border_soft)
                                .child(
                                    div()
                                        .h_full()
                                        .rounded_sm()
                                        .bg(t.accent)
                                        .w(gpui_kit::relative(ratio)),
                                ),
                        ),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_ellipsis()
                            .child(self.file_actions.summary.clone()),
                    )
                    .when(self.file_actions.busy, |v| {
                        v.child(
                            Button::new("cancel-file-batch")
                                .ghost()
                                .icon(IconName::Close)
                                .label("取消操作")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.file_actions.cancel.store(true, Ordering::Release);
                                    cx.notify();
                                })),
                        )
                    })
                    .when(!self.file_actions.report.is_empty(), |v| {
                        v.child(
                            Button::new("file-batch-report")
                                .ghost()
                                .icon(IconName::Info)
                                .label("操作详情")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.file_actions.show_report = !this.file_actions.show_report;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(!self.file_actions.busy, |v| {
                        v.child(
                            Button::new("dismiss-file-notice")
                                .ghost()
                                .icon(IconName::Close)
                                .w(px(24.))
                                .h(px(24.))
                                .px_0()
                                .tooltip("收起操作通知")
                                .accessibility_label("收起操作通知")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.file_actions.activity_dismissed = true;
                                    this.file_actions.show_report = false;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .when(self.file_actions.show_report, |v| {
                v.child(
                    v_flex()
                        .max_h(px(160.))
                        .overflow_y_scrollbar()
                        .px_3()
                        .py_2()
                        .text_xs()
                        .children(
                            self.file_actions
                                .report
                                .iter()
                                .map(|line| div().child(line.clone())),
                        ),
                )
            })
    }
    pub(super) fn has_file_activity(&self) -> bool {
        (!self.file_actions.report.is_empty() && !self.file_actions.activity_dismissed)
            || self.file_actions.busy
    }
    pub(super) fn render_preview(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let hits = self.selected_file_hits();
        if hits.len() < 2 {
            return self.render_single_preview(false, cx);
        }
        let t = Self::tokens(cx);
        v_flex().w(px(self.actual_preview_width)).h_full().flex_shrink_0().p_4().gap_3().bg(t.surface).child(Icon::new(Icon::default().path("icons/files.svg")).size_6()).child(format!("已选择 {} 项",hits.len())).child(div().text_sm().text_color(t.text_secondary).child("多选仅显示摘要，不加载任意一份文档。复制/剪切按选区处理；重命名、打开和属性仅支持单项。")).child(div().text_sm().child(format!("普通文件逻辑大小：{}",search_logic::format_size(hits.iter().filter(|h|!h.is_directory).map(|h|h.size).sum(),false)))).child(div().text_xs().text_color(t.text_secondary).child("全选仅针对当前已加载行；目录大小不在此处递归计算，硬链接逻辑大小不代表可回收空间。")).into_any_element()
    }
}
fn update_selection(
    set: &mut BTreeSet<usize>,
    row: usize,
    anchor: usize,
    control: bool,
    shift: bool,
) {
    if shift {
        if !control {
            set.clear();
        }
        set.extend(anchor.min(row)..=anchor.max(row));
    } else if control {
        if !set.remove(&row) {
            set.insert(row);
        }
    } else {
        set.clear();
        set.insert(row);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;
    #[test]
    fn snapshot_rejects_same_metadata_replacement_and_keeps_alias_paths() {
        let root = std::env::temp_dir().join(format!(
            "findx-selection-id-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let first = root.join("first.txt");
        let alias = root.join("alias.txt");
        std::fs::write(&first, b"fixture").unwrap();
        std::fs::hard_link(&first, &alias).unwrap();
        let make_hit = |path: &Path| {
            let m = std::fs::metadata(path).unwrap();
            SearchHitDto {
                entry_idx: 0,
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                path: path.to_string_lossy().into_owned(),
                size: m.len(),

                mtime: m
                    .modified()
                    .unwrap()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                is_directory: false,
                name_highlight: vec![],
                snippet: String::new(), pinyin_hit: false, snippet_window: 0, snippet_total: 0,
                ..Default::default()
            }
        };
        let hits = vec![make_hit(&first), make_hit(&alias)];
        let keys = hits
            .iter()
            .map(|h| workspace::preview_stamp(&h.path, h.size, h.mtime))
            .collect::<Vec<_>>();
        let initial = capture_selection_sources(
            hits.clone(),
            keys.clone(),
            std::collections::HashMap::new(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(initial.len(), 2);
        assert_ne!(initial[0].1.path, initial[1].1.path);
        assert_eq!(initial[0].1.stamp.id, initial[1].1.stamp.id);
        let modified = std::fs::metadata(&first).unwrap().modified().unwrap();
        std::fs::rename(&first, root.join("old.txt")).unwrap();
        std::fs::write(&first, b"fixture").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&first)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let known = initial.iter().map(|(k, s)| (k.clone(), s.stamp)).collect();
        assert!(
            capture_selection_sources(
                hits.clone(),
                keys.clone(),
                known,
                Arc::new(AtomicBool::new(false))
            )
            .is_err()
        );
        assert!(
            capture_selection_sources(
                hits.clone(),
                keys.clone(),
                std::collections::HashMap::new(),
                Arc::new(AtomicBool::new(false))
            )
            .is_ok()
        );
        assert!(
            capture_selection_sources(
                hits,
                keys,
                std::collections::HashMap::new(),
                Arc::new(AtomicBool::new(true))
            )
            .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn new_folder_names_do_not_collide() {
        let root = std::env::temp_dir().join(format!("findx-newdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(super::unique_folder_name(&root), "新建文件夹");
        std::fs::create_dir(root.join("新建文件夹")).unwrap();
        assert_eq!(super::unique_folder_name(&root), "新建文件夹 (2)");
        std::fs::create_dir(root.join("新建文件夹 (2)")).unwrap();
        assert_eq!(super::unique_folder_name(&root), "新建文件夹 (3)");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn undo_stack_clears_redo_on_new_action_and_bounds_to_50() {
        let mut fa = FileActions::default();
        for i in 0..60 {
            fa.push_undo(UndoEntry::NewFolder {
                path: PathBuf::from(format!("p{i}")),
            });
        }
        assert_eq!(fa.undo.len(), 50);
        // 模拟连续撤销两次（pop undo → push redo）
        let a = fa.undo.pop().unwrap();
        fa.push_redo(a);
        let b = fa.undo.pop().unwrap();
        fa.push_redo(b);
        assert_eq!(fa.redo.len(), 2);
        assert_eq!(fa.undo.len(), 48);
        // 重做一滴（pop redo → push_undo_keep_redo 不清空 redo）
        let r = fa.redo.pop().unwrap();
        fa.push_undo_keep_redo(r);
        assert_eq!(fa.redo.len(), 1);
        assert_eq!(fa.undo.len(), 49);
        // 新的用户操作清空重做栈
        fa.push_undo(UndoEntry::NewFolder {
            path: PathBuf::from("new"),
        });
        assert!(fa.redo.is_empty());
        assert_eq!(fa.undo.len(), 50);
        // 重做栈同样封顶 50
        for i in 0..55 {
            fa.push_redo(UndoEntry::Copy {
                to: PathBuf::from(format!("c{i}")),
            });
        }
        assert_eq!(fa.redo.len(), 50);
    }

    #[test]
    fn restore_recycled_pairs_full_partial_and_failed() {
        let root = std::env::temp_dir().join(format!("findx-restore-pairs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let orig_dir = root.join("orig");
        let bin = root.join("bin");
        std::fs::create_dir_all(&orig_dir).unwrap();
        std::fs::create_dir_all(&bin).unwrap();

        // 1) 成功还原
        let recycled1 = bin.join("$RAAA.txt");
        std::fs::write(&recycled1, b"one").unwrap();
        let orig1 = orig_dir.join("a.txt");
        let (restored, failed, err) =
            super::restore_recycled_pairs(vec![(orig1.clone(), recycled1.clone())]);
        assert_eq!(restored, vec![(orig1.clone(), recycled1.clone())]);
        assert!(failed.is_empty() && err.is_none());
        assert_eq!(std::fs::read(&orig1).unwrap(), b"one");
        assert!(!recycled1.exists());

        // 2) 原目录不存在 → 失败且文件留在回收站
        let recycled2 = bin.join("$RBBB.txt");
        std::fs::write(&recycled2, b"two").unwrap();
        let orig2 = root.join("missing").join("b.txt");
        let (restored, failed, err) =
            super::restore_recycled_pairs(vec![(orig2.clone(), recycled2.clone())]);
        assert!(restored.is_empty());
        assert_eq!(failed.len(), 1);
        assert!(err.unwrap().contains("原目录已不存在"));
        assert!(recycled2.exists());

        // 3) 原位置已有同名项 → 失败
        let recycled3 = bin.join("$RCCC.txt");
        std::fs::write(&recycled3, b"three").unwrap();
        let (restored, failed, err) =
            super::restore_recycled_pairs(vec![(orig1.clone(), recycled3.clone())]);
        assert!(restored.is_empty());
        assert_eq!(failed.len(), 1);
        assert!(err.unwrap().contains("原位置已有同名项"));
        assert!(recycled3.exists());

        // 4) 混合：一成一败
        let recycled4 = bin.join("$RDDD.txt");
        std::fs::write(&recycled4, b"four").unwrap();
        let orig4 = orig_dir.join("d.txt");
        let orig5 = root.join("missing2").join("e.txt");
        let (restored, failed, err) =
            super::restore_recycled_pairs(vec![(orig4.clone(), recycled4.clone()), (orig5, recycled2.clone())]);
        assert_eq!(restored.len(), 1);
        assert_eq!(failed.len(), 1);
        assert!(err.is_some());
        assert!(orig4.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn modifiers_keep_range_and_toggle() {
        let mut s = BTreeSet::new();
        update_selection(&mut s, 2, 0, false, false);
        update_selection(&mut s, 4, 2, true, false);
        assert_eq!(s, [2, 4].into_iter().collect());
        update_selection(&mut s, 2, 4, true, false);
        assert_eq!(s, [4].into_iter().collect());
        update_selection(&mut s, 1, 4, false, true);
        assert_eq!(s, [1, 2, 3, 4].into_iter().collect());
    }
}
