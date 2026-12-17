//! 双栏（dual pane）：独立目录列表，可与主栏互相复制/移动、拖放、对比。
//! 只画轻量行列表，不另建 DataTable，避免两套选择状态互相抢事件。
use super::MainWindow;
use crate::search_logic::format_size;
use findx2_ipc::SearchHitDto;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering as AtomicOrdering},
};

/// 另一栏双击的目标：目录进入自身，文件进入所在目录。
pub(super) fn double_click_target(path: &Path, is_dir: bool) -> Option<PathBuf> {
    if is_dir {
        Some(path.to_path_buf())
    } else {
        path.parent().map(Path::to_path_buf)
    }
}

/// 双栏对比标记（两栏共用同一枚举，随所在栏语义显示为「左新/右新」）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompareMark {
    OnlyLeft,
    OnlyRight,
    LeftNewer,
    RightNewer,
    SizeDiffers,
}

impl CompareMark {
    pub(super) fn label(self) -> &'static str {
        match self {
            CompareMark::OnlyLeft => "仅左",
            CompareMark::OnlyRight => "仅右",
            CompareMark::LeftNewer => "左新",
            CompareMark::RightNewer => "右新",
            CompareMark::SizeDiffers => "大小不同",
        }
    }
}

/// 双栏对比结果：左/右按小写名称索引的标记表 + 左栏差异行路径（规范化 key）+ 各类计数。
#[derive(Default, Clone, Debug)]
pub(super) struct DualCompare {
    pub left: HashMap<String, CompareMark>,
    pub right: HashMap<String, CompareMark>,
    pub diff_rows: Vec<String>,
    pub only_left: usize,
    pub only_right: usize,
    pub left_newer: usize,
    pub right_newer: usize,
    pub size_differs: usize,
}

impl DualCompare {
    pub(super) fn summary(&self) -> String {
        format!(
            "仅左 {} · 仅右 {} · 左新 {} · 右新 {} · 大小不同 {}",
            self.only_left,
            self.only_right,
            self.left_newer,
            self.right_newer,
            self.size_differs
        )
    }

    pub(super) fn has_diff(&self) -> bool {
        !self.diff_rows.is_empty() || self.only_right > 0
    }
}

/// 按名称（不区分大小写）对比两栏：
/// - 仅存在于一栏 → 仅左 / 仅右；
/// - 同名但一侧是目录另一侧是文件，或都是文件且大小不同 → 大小不同；
/// - 同名同类型同大小 → 比修改时间，新的一方标 左新 / 右新；时间相同不算差异。
pub(super) fn compare_rows(left: &[SearchHitDto], right: &[SearchHitDto]) -> DualCompare {
    let mut right_by_name: HashMap<String, &SearchHitDto> = HashMap::new();
    for r in right {
        right_by_name.entry(r.name.to_lowercase()).or_insert(r);
    }
    let mut left_by_name: HashMap<String, &SearchHitDto> = HashMap::new();
    for l in left {
        left_by_name.entry(l.name.to_lowercase()).or_insert(l);
    }
    let mut out = DualCompare::default();
    for l in left {
        let key = l.name.to_lowercase();
        let mark = match right_by_name.get(&key) {
            None => Some(CompareMark::OnlyLeft),
            Some(r) => {
                if l.is_directory != r.is_directory
                    || (!l.is_directory && l.size != r.size)
                {
                    Some(CompareMark::SizeDiffers)
                } else if l.mtime > r.mtime {
                    Some(CompareMark::LeftNewer)
                } else if r.mtime > l.mtime {
                    Some(CompareMark::RightNewer)
                } else {
                    None
                }
            }
        };
        if let Some(m) = mark {
            out.left.insert(key.clone(), m);
            out.right.insert(key, m);
            out.diff_rows
                .push(crate::file_transfer::path_key(Path::new(&l.path)));
            match m {
                CompareMark::OnlyLeft => out.only_left += 1,
                CompareMark::LeftNewer => out.left_newer += 1,
                CompareMark::RightNewer => out.right_newer += 1,
                CompareMark::SizeDiffers => out.size_differs += 1,
                CompareMark::OnlyRight => {}
            }
        }
    }
    for r in right {
        let key = r.name.to_lowercase();
        if !left_by_name.contains_key(&key) {
            out.right.insert(key, CompareMark::OnlyRight);
            out.only_right += 1;
        }
    }
    out
}

/// 双栏独立排序键。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DualSortKey {
    Name,
    Size,
    Mtime,
}

impl DualSortKey {
    pub(super) fn label(self) -> &'static str {
        match self {
            DualSortKey::Name => "名称",
            DualSortKey::Size => "大小",
            DualSortKey::Mtime => "修改时间",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DualSort {
    pub key: DualSortKey,
    pub descending: bool,
}

/// 表头点击循环：升序 → 降序 → 取消排序。
pub(super) fn cycle_dual_sort(current: Option<&DualSort>, key: DualSortKey) -> Option<DualSort> {
    match current {
        Some(s) if s.key == key && !s.descending => Some(DualSort {
            key,
            descending: true,
        }),
        Some(s) if s.key == key => None,
        _ => Some(DualSort {
            key,
            descending: false,
        }),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DualAtom {
    key: DualSortKey,
    descending: bool,
    name: String,
    size: u64,
    mtime: u64,
}

impl Ord for DualAtom {
    fn cmp(&self, other: &Self) -> Ordering {
        let base = match self.key {
            DualSortKey::Name => self.name.cmp(&other.name),
            DualSortKey::Size => self.size.cmp(&other.size),
            DualSortKey::Mtime => self.mtime.cmp(&other.mtime),
        };
        if self.descending {
            base.reverse()
        } else {
            base
        }
    }
}

impl PartialOrd for DualAtom {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// 另一栏的独立筛选 + 排序视图（不改原始 rows）：
/// 名称子串筛选不区分大小写；目录永远在前，末键名称升序兜底。
pub(super) fn dual_view<'a>(
    rows: &'a [SearchHitDto],
    filter: &str,
    sort: Option<&DualSort>,
) -> Vec<&'a SearchHitDto> {
    let needle = filter.trim().to_lowercase();
    let mut view: Vec<&SearchHitDto> = rows
        .iter()
        .filter(|h| needle.is_empty() || h.name.to_lowercase().contains(&needle))
        .collect();
    match sort {
        None => view.sort_by_cached_key(|h| (!h.is_directory, h.name.to_lowercase())),
        Some(s) => view.sort_by_cached_key(|h| {
            (
                !h.is_directory,
                DualAtom {
                    key: s.key,
                    descending: s.descending,
                    name: h.name.to_lowercase(),
                    size: h.size,
                    mtime: h.mtime,
                },
                h.name.to_lowercase(),
            )
        }),
    }
    view
}

pub(super) struct DualPane {
    pub location: PathBuf,
    pub rows: Vec<SearchHitDto>,
    /// 选中项按路径记录：筛选/排序/刷新后选择不丢。
    pub selected_path: Option<String>,
    pub loading: bool,
    pub status: String,
    pub active: bool,
    /// 本栏独立筛选输入框（值在渲染时读取）。
    pub filter_input: Entity<InputState>,
    /// 本栏独立排序（None = 名称升序）。
    pub sort: Option<DualSort>,
    /// 双栏对比标记（Some = 对比开启）。
    pub compare: Option<DualCompare>,
    generation: u64,
    cancel: Arc<AtomicBool>,
}

impl MainWindow {
    pub(super) fn toggle_dual_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dual.is_some() {
            if let Some(dual) = self.dual.as_ref() {
                dual.cancel.store(true, AtomicOrdering::Release);
            }
            self.dual = None;
            self.clear_compare_marks(cx);
            cx.notify();
            return;
        }
        let location = self.workspace.location.clone();
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("筛选这一栏"));
        self.dual = Some(DualPane {
            location: PathBuf::new(),
            rows: Vec::new(),
            selected_path: None,
            loading: false,
            status: "正在读取另一栏…".into(),
            active: false,
            filter_input,
            sort: None,
            compare: None,
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        self.dual_navigate(location, cx);
    }

    pub(super) fn dual_navigate(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(dual) = self.dual.as_mut() else {
            return;
        };
        dual.cancel.store(true, AtomicOrdering::Release);
        dual.cancel = Arc::new(AtomicBool::new(false));
        let cancel = dual.cancel.clone();
        dual.generation = dual.generation.wrapping_add(1);
        let generation = dual.generation;
        dual.loading = true;
        dual.selected_path = None;
        dual.rows.clear();
        dual.status = "正在读取另一栏…".into();
        let show_hidden = self.session.read(cx).prefs.browser_show_hidden;
        let remote_listing = path
            .to_str()
            .filter(|text| crate::remote::is_remote_path(text))
            .and_then(|text| crate::remote::RemoteUrl::parse(text).ok().map(|url| (text.to_string(), url)));
        let connections = if remote_listing.is_some() {
            self.session.read(cx).prefs.remote_connections.clone()
        } else {
            Vec::new()
        };
        cx.spawn(async move |this, cx| {
            let listed: Result<(PathBuf, Vec<SearchHitDto>, bool), String> = if let Some((url_text, url)) =
                remote_listing.clone()
            {
                cx.background_spawn(async move {
                    let secrets = crate::remote::system_secret_store();
                    let entries = crate::remote::list_directory_cached(
                        &url_text,
                        &connections,
                        secrets.as_ref(),
                        Some(12_000),
                    )?;
                    let rows = entries
                        .iter()
                        .map(|entry| super::remote_ui::remote_hit(&url, entry))
                        .collect();
                    Ok((PathBuf::from(url_text), rows, false))
                })
                .await
            } else {
                cx.background_spawn(async move {
                    crate::browser::list_with_hidden(&path, &cancel, show_hidden, None)
                })
                .await
            };
            let _ = this.update(cx, |this, cx| {
                let recompute = {
                    let Some(dual) = this.dual.as_mut() else {
                        return;
                    };
                    if dual.generation != generation {
                        return;
                    }
                    dual.loading = false;
                    match listed {
                        Ok((path, rows, cap)) => {
                            dual.location = path;
                            dual.status = if remote_listing.is_some() {
                                format!("{} 项 · 远端（只读）", rows.len())
                            } else {
                                format!(
                                    "{} 项{}",
                                    rows.len(),
                                    if cap { "（达到上限）" } else { "" }
                                )
                            };
                            dual.rows = rows;
                        }
                        Err(error) => dual.status = format!("读取失败：{error}"),
                    }
                    dual.compare.is_some()
                };
                if recompute {
                    this.recompute_dual_compare(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 主栏当前选中项复制/移动到另一栏。
    pub(super) fn dual_send_from_main(&mut self, cut: bool, cx: &mut Context<Self>) {
        let hits = self.selected_file_hits();
        self.dual_send_hits_from_main(hits, cut, cx);
    }

    /// 把指定 hits（来自主栏右键菜单/选中项）复制/移动到另一栏当前目录。
    pub(super) fn dual_send_hits_from_main(
        &mut self,
        hits: Vec<SearchHitDto>,
        cut: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.dual.as_ref().map(|d| d.location.clone()) else {
            self.transient_file_notice("请先打开双栏".into(), cx);
            return;
        };
        if hits.is_empty() {
            self.transient_file_notice("请先在左栏选择文件".into(), cx);
            return;
        }
        if let Some(kind_label) = self.location_readonly_kind() {
            self.transient_file_notice(
                format!("{kind_label}：不支持向其他位置发送或写入"),
                cx,
            );
            return;
        }
        if self.workspace.archive.is_some() {
            self.transient_file_notice(
                "压缩包内为只读浏览：请先解压或复制到外部目录再操作".into(),
                cx,
            );
            return;
        }
        self.drop_files_on_directory(hits, cut, target, cx);
    }

    /// 另一栏选中项复制/移动到主栏当前目录。
    pub(super) fn dual_send_to_main(&mut self, cut: bool, cx: &mut Context<Self>) {
        let Some(dual) = self.dual.as_ref() else {
            self.transient_file_notice("请先打开双栏".into(), cx);
            return;
        };
        let hit = dual
            .selected_path
            .as_deref()
            .and_then(|selected| dual.rows.iter().find(|h| h.path == selected).cloned());
        let Some(hit) = hit else {
            self.transient_file_notice("请先在右栏选择文件".into(), cx);
            return;
        };
        let target = self.workspace.location.clone();
        self.drop_files_on_directory(vec![hit], cut, target, cx);
    }

    /// 当前聚焦栏的选中项复制/移动到另一栏（Alt+C / Alt+M）。
    pub(super) fn dual_send_focused_to_other(&mut self, cut: bool, cx: &mut Context<Self>) {
        let Some(dual) = self.dual.as_ref() else {
            self.transient_file_notice("请先打开双栏".into(), cx);
            return;
        };
        if dual.active {
            self.dual_send_to_main(cut, cx);
        } else {
            self.dual_send_from_main(cut, cx);
        }
    }

    /// F6：主栏/另一栏焦点切换。
    pub(super) fn focus_other_pane(&mut self, cx: &mut Context<Self>) {
        let Some(dual) = self.dual.as_mut() else {
            self.transient_file_notice("请先打开双栏".into(), cx);
            return;
        };
        dual.active = !dual.active;
        cx.notify();
    }

    fn clear_compare_marks(&mut self, cx: &mut Context<Self>) {
        self.workspace.table.update(cx, |t, cx| {
            if !t.delegate().compare_marks.is_empty() {
                t.delegate_mut().compare_marks.clear();
                t.refresh(cx);
            }
        });
    }

    /// 主栏行变化后按当前两栏内容重算对比。
    pub(super) fn recompute_dual_compare(&mut self, cx: &mut Context<Self>) {
        let Some(dual) = self.dual.as_ref() else {
            return;
        };
        if dual.compare.is_none() {
            return;
        }
        let left = self.workspace.rows.clone();
        let right = dual.rows.clone();
        let cmp = compare_rows(&left, &right);
        let marks: HashMap<String, &'static str> = cmp
            .left
            .iter()
            .map(|(k, m)| (k.clone(), m.label()))
            .collect();
        if let Some(dual) = self.dual.as_mut() {
            dual.compare = Some(cmp);
        }
        self.workspace.table.update(cx, |t, cx| {
            t.delegate_mut().compare_marks = marks;
            t.refresh(cx);
        });
    }

    /// Shift+F2：开启/关闭双栏对比。
    pub(super) fn toggle_dual_compare(&mut self, cx: &mut Context<Self>) {
        let Some(dual) = self.dual.as_ref() else {
            self.transient_file_notice("请先打开双栏，再按 Shift+F2 对比".into(), cx);
            return;
        };
        if dual.compare.is_some() {
            if let Some(dual) = self.dual.as_mut() {
                dual.compare = None;
            }
            self.clear_compare_marks(cx);
            self.transient_file_notice("已关闭双栏对比".into(), cx);
            cx.notify();
            return;
        }
        let left = self.workspace.rows.clone();
        let right = dual.rows.clone();
        let cmp = compare_rows(&left, &right);
        let notice = format!(
            "双栏对比：{}（左 {} 项 / 右 {} 项）",
            cmp.summary(),
            left.len(),
            right.len()
        );
        let marks: HashMap<String, &'static str> = cmp
            .left
            .iter()
            .map(|(k, m)| (k.clone(), m.label()))
            .collect();
        if let Some(dual) = self.dual.as_mut() {
            dual.compare = Some(cmp);
        }
        self.workspace.table.update(cx, |t, cx| {
            t.delegate_mut().compare_marks = marks;
            t.refresh(cx);
        });
        self.transient_file_notice(notice, cx);
        cx.notify();
    }

    /// 把主栏中所有差异行设为选中（随后可整体复制/移动/删除）。
    pub(super) fn select_dual_diff_rows(&mut self, cx: &mut Context<Self>) {
        let Some(cmp) = self.dual.as_ref().and_then(|d| d.compare.as_ref()) else {
            return;
        };
        if cmp.diff_rows.is_empty() {
            self.transient_file_notice("左栏没有差异项".into(), cx);
            return;
        }
        let diff: std::collections::HashSet<&str> =
            cmp.diff_rows.iter().map(String::as_str).collect();
        let indices: std::collections::BTreeSet<usize> = self
            .workspace
            .rows
            .iter()
            .enumerate()
            .filter(|(_, h)| diff.contains(crate::file_transfer::path_key(Path::new(&h.path)).as_str()))
            .map(|(i, _)| i)
            .collect();
        if indices.is_empty() {
            self.transient_file_notice("左栏没有差异项".into(), cx);
            return;
        }
        let n = indices.len();
        let first = indices.iter().next().copied();
        self.workspace.selected_rows = indices;
        self.workspace.selected = first;
        self.workspace.table.update(cx, |t, cx| {
            if let Some(ix) = first {
                t.set_selected_row(ix, cx);
                t.scroll_to_row(ix, cx);
            } else {
                t.clear_selection(cx);
            }
        });
        self.preview_active_selection(cx);
        self.transient_file_notice(format!("已选中左栏 {n} 项差异"), cx);
        cx.notify();
    }

    pub(super) fn render_dual_pane(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let Some(dual) = self.dual.as_ref() else {
            return div().into_any_element();
        };
        let location = dual.location.clone();
        let status = dual.status.clone();
        let selected_path = dual.selected_path.clone();
        let rows = dual.rows.clone();
        let loading = dual.loading;
        let active = dual.active;
        let filter_input = dual.filter_input.clone();
        let sort = dual.sort.clone();
        let compare = dual.compare.clone();
        let filter_text = filter_input.read(cx).value().to_string();
        let view = dual_view(&rows, &filter_text, sort.as_ref());
        let entity = cx.entity();
        let drop_root_owner = entity.clone();
        let drop_root_target = location.clone();

        let mut header_buttons = h_flex().items_center().gap_1();
        for (ix, key) in [DualSortKey::Name, DualSortKey::Size, DualSortKey::Mtime]
            .into_iter()
            .enumerate()
        {
            let active_sort = sort.as_ref().filter(|s| s.key == key);
            let label = format!(
                "{}{}",
                key.label(),
                match active_sort {
                    Some(s) if s.descending => " ↓",
                    Some(_) => " ↑",
                    None => "",
                }
            );
            let owner = entity.clone();
            let id = SharedString::from(format!("dual-sort-{ix}"));
            let base = if active_sort.is_some() {
                Button::new(id).primary()
            } else {
                Button::new(id).ghost()
            };
            header_buttons = header_buttons.child(
                base.label(label)
                    .h(px(20.))
                    .px_1()
                    .text_xs()
                    .tooltip("这一栏独立排序：升序 → 降序 → 默认")
                    .on_click(move |_, _, cx| {
                        owner.update(cx, |this, cx| {
                            if let Some(dual) = this.dual.as_mut() {
                                dual.sort = cycle_dual_sort(dual.sort.as_ref(), key);
                                this.dual_sync_selection_after_view(cx);
                                cx.notify();
                            }
                        });
                    }),
            );
        }

        let mut list = v_flex().w_full().gap(px(0.));
        for (ix, hit) in view.iter().enumerate().take(2000) {
            let hit: &SearchHitDto = hit;
            let name = hit.name.clone();
            let is_dir = hit.is_directory;
            let path_buf = PathBuf::from(&hit.path);
            let path_string = hit.path.clone();
            let size_text = if is_dir {
                String::new()
            } else {
                format_size(hit.size, false)
            };
            let mark = compare
                .as_ref()
                .and_then(|c| c.right.get(&name.to_lowercase()).copied());
            let selected = selected_path.as_deref() == Some(path_string.as_str());
            let row_owner = entity.clone();
            let drag_hit = hit.clone();
            let drop_owner = entity.clone();
            let drop_target = is_dir.then(|| path_buf.clone());
            let icon_name = name.clone();
            list = list.child(
                h_flex()
                    .id(("dual-row", ix))
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py(px(5.))
                    .cursor_pointer()
                    .when(selected, |row| row.bg(tokens.row_selected))
                    .hover(|row| row.bg(tokens.hover))
                    .on_drag(
                        crate::ui::browser_table::FileDragPayload {
                            hits: vec![drag_hit],
                        },
                        |payload, _, _, cx| {
                            crate::ui::os_drag::begin_os_drag(
                                payload.hits.iter().map(|h| h.path.clone()).collect(),
                            );
                            cx.new(|_| crate::ui::browser_table::DragGhost {
                                label: format!("移动 {} 项", payload.hits.len().max(1)),
                            })
                        },
                    )
                    .on_drop::<crate::ui::browser_table::FileDragPayload>(
                        move |payload, _, cx| {
                            if let Some(dir) = drop_target.clone() {
                                let _ = drop_owner.update(cx, |this, cx| {
                                    this.drop_files_on_directory(
                                        payload.hits.clone(),
                                        true,
                                        dir.clone(),
                                        cx,
                                    );
                                });
                            }
                        },
                    )
                    .on_click(move |event, _, cx| {
                        row_owner.update(cx, |this, cx| {
                            if let Some(dual) = this.dual.as_mut() {
                                dual.selected_path = Some(path_string.clone());
                                dual.active = true;
                            }
                            if event.click_count() >= 2
                                && let Some(next) = double_click_target(&path_buf, is_dir)
                                && (!crate::remote::is_remote_path(&path_string) || is_dir)
                            {
                                this.dual_navigate(next, cx);
                            }
                            cx.notify();
                        });
                    })
                    .child(super::super::file_icon::file_icon(&icon_name, is_dir, tokens))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_sm()
                            .child(name),
                    )
                    .when(!size_text.is_empty(), |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(tokens.text_tertiary)
                                .child(size_text),
                        )
                    })
                    .when_some(mark, |row, mark| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .px_1()
                                .rounded_sm()
                                .text_xs()
                                .text_color(tokens.accent)
                                .bg(tokens.surface_raised)
                                .child(mark.label()),
                        )
                    }),
            );
        }
        if rows.is_empty() {
            list = list.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(if loading { "正在读取…" } else { "空目录" }),
            );
        } else if view.is_empty() {
            list = list.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child("没有匹配的项"),
            );
        }
        let up = if let Some(url_text) = location
            .to_str()
            .filter(|text| crate::remote::is_remote_path(text))
        {
            crate::remote::RemoteUrl::parse(url_text)
                .ok()
                .and_then(|url| url.parent())
                .map(|parent| PathBuf::from(parent.to_url_string()))
        } else {
            location.parent().map(Path::to_path_buf)
        };
        let compare_on = compare.is_some();
        let compare_bar = compare.as_ref().map(|cmp| {
            h_flex()
                .w_full()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .bg(tokens.surface_raised)
                .border_b_1()
                .border_color(tokens.border_soft)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(tokens.text_secondary)
                        .child(cmp.summary()),
                )
                .child(
                    Button::new("dual-compare-select-diff")
                        .ghost()
                        .label("选中差异项")
                        .h(px(20.))
                        .px_1()
                        .text_xs()
                        .disabled(cmp.diff_rows.is_empty())
                        .tooltip("在左栏选中所有差异行")
                        .on_click(cx.listener(|this, _, _, cx| this.select_dual_diff_rows(cx))),
                )
                .into_any_element()
        });
        v_flex()
            .w_full()
            .h_full()
            .min_w_0()
            .min_h_0()
            .bg(tokens.bg)
            .when(!active, |v| v.opacity(0.90))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                if let Some(dual) = this.dual.as_mut() {
                    dual.active = true;
                    cx.notify();
                }
            }))
            .on_drop::<crate::ui::browser_table::FileDragPayload>(move |payload, _, cx| {
                let _ = drop_root_owner.update(cx, |this, cx| {
                    this.drop_files_on_directory(
                        payload.hits.clone(),
                        true,
                        drop_root_target.clone(),
                        cx,
                    );
                });
            })
            .child(
                h_flex()
                    .w_full()
                    .h(px(32.))
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .px_3()
                    .child(
                        Icon::default()
                            .path("icons/columns-2.svg")
                            .size_4()
                            .text_color(if active { tokens.accent } else { tokens.text_secondary }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_sm()
                            .text_color(if active { tokens.text_primary } else { tokens.text_secondary })
                            .child(location.to_string_lossy().into_owned()),
                    )
                    .child({
                        let compare_base = if compare_on {
                            Button::new("dual-compare-toggle").primary()
                        } else {
                            Button::new("dual-compare-toggle").ghost()
                        };
                        compare_base
                            .label("对比")
                            .h(px(22.))
                            .px_1()
                            .text_xs()
                            .tooltip("双栏对比 (Shift+F2)")
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_dual_compare(cx)))
                    })
                    .child(
                        Button::new("dual-up")
                            .ghost()
                            .icon(IconName::ArrowUp)
                            .w(px(22.))
                            .h(px(22.))
                            .px_0()
                            .tooltip("另一栏返回上级")
                            .disabled(up.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(parent) = up.clone() {
                                    this.dual_navigate(parent, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("dual-refresh")
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .w(px(22.))
                            .h(px(22.))
                            .px_0()
                            .tooltip("刷新另一栏")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let path = this
                                    .dual
                                    .as_ref()
                                    .map(|d| d.location.clone())
                                    .unwrap_or_default();
                                if path
                                    .to_str()
                                    .is_some_and(|text| crate::remote::is_remote_path(text))
                                {
                                    crate::remote::invalidate_directory_cache();
                                }
                                this.dual_navigate(path, cx);
                            })),
                    )
                    .child(
                        Button::new("dual-close")
                            .ghost()
                            .icon(IconName::Close)
                            .w(px(22.))
                            .h(px(22.))
                            .px_0()
                            .tooltip("关闭双栏")
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_dual_pane(window, cx))),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .h(px(28.))
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .child(
                        Button::new("dual-from-main-copy")
                            .ghost()
                            .label("← 复制")
                            .h(px(22.))
                            .text_xs()
                            .tooltip("把左栏选中项复制到这一栏 (Alt+C)")
                            .on_click(cx.listener(|this, _, _, cx| this.dual_send_from_main(false, cx))),
                    )
                    .child(
                        Button::new("dual-from-main-move")
                            .ghost()
                            .label("← 移动")
                            .h(px(22.))
                            .text_xs()
                            .tooltip("把左栏选中项移动到这一栏 (Alt+M)")
                            .on_click(cx.listener(|this, _, _, cx| this.dual_send_from_main(true, cx))),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("dual-to-main-copy")
                            .ghost()
                            .label("复制 →")
                            .h(px(22.))
                            .text_xs()
                            .tooltip("把这一栏的选中项复制到左栏当前目录")
                            .disabled(selected_path.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.dual_send_to_main(false, cx))),
                    )
                    .child(
                        Button::new("dual-to-main-move")
                            .ghost()
                            .label("移动 →")
                            .h(px(22.))
                            .text_xs()
                            .tooltip("把这一栏的选中项移动到左栏当前目录")
                            .disabled(selected_path.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.dual_send_to_main(true, cx))),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .pb_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                Input::new(&filter_input)
                                    .appearance(false)
                                    .cleanable(true)
                                    .focus_bordered(false)
                                    .h(px(26.)),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py(px(2.))
                    .border_b_1()
                    .border_color(tokens.border_soft)
                    .child(header_buttons),
            )
            .when_some(compare_bar, |v, bar| v.child(bar))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .child(list),
            )
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_3()
                    .py_1()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child(status),
            )
            .into_any_element()
    }

    fn dual_sync_selection_after_view(&mut self, cx: &mut Context<Self>) {
        // 视图重排后按路径保持选择；当前仅需触发重绘，选择本身按路径存储无需迁移索引。
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CompareMark, DualSort, DualSortKey, SearchHitDto, compare_rows, cycle_dual_sort,
        double_click_target, dual_view,
    };
    use core::prelude::v1::test;
    use std::path::{Path, PathBuf};

    fn hit(name: &str, path: &str, size: u64, mtime: u64, is_dir: bool) -> SearchHitDto {
        SearchHitDto {
            name: name.into(),
            path: path.into(),
            size,
            mtime,
            is_directory: is_dir,
            ..Default::default()
        }
    }

    #[test]
    fn double_click_enters_directories_and_files_go_to_parent() {
        assert_eq!(
            double_click_target(Path::new(r"C:\A\B"), true),
            Some(PathBuf::from(r"C:\A\B"))
        );
        assert_eq!(
            double_click_target(Path::new(r"C:\A\x.txt"), false),
            Some(PathBuf::from(r"C:\A"))
        );
    }

    #[test]
    fn compare_marks_only_left_only_right_newer_and_size_diff() {
        let left = vec![
            hit("same.txt", r"C:\L\same.txt", 10, 100, false),
            hit("onlyleft.txt", r"C:\L\onlyleft.txt", 10, 100, false),
            hit("newer.txt", r"C:\L\newer.txt", 10, 300, false),
            hit("older.txt", r"C:\L\older.txt", 10, 100, false),
            hit("size.txt", r"C:\L\size.txt", 20, 100, false),
            hit("Case.TXT", r"C:\L\Case.TXT", 5, 100, false),
        ];
        let right = vec![
            hit("SAME.TXT", r"C:\R\SAME.TXT", 10, 100, false),
            hit("onlyright.txt", r"C:\R\onlyright.txt", 10, 100, false),
            hit("newer.txt", r"C:\R\newer.txt", 10, 100, false),
            hit("older.txt", r"C:\R\older.txt", 10, 400, false),
            hit("size.txt", r"C:\R\size.txt", 21, 100, false),
            hit("case.txt", r"C:\R\case.txt", 5, 100, false),
        ];
        let cmp = compare_rows(&left, &right);
        assert_eq!(cmp.left.get("same.txt"), None);
        assert_eq!(cmp.left.get("onlyleft.txt"), Some(&CompareMark::OnlyLeft));
        assert_eq!(cmp.left.get("newer.txt"), Some(&CompareMark::LeftNewer));
        assert_eq!(cmp.left.get("older.txt"), Some(&CompareMark::RightNewer));
        assert_eq!(cmp.left.get("size.txt"), Some(&CompareMark::SizeDiffers));
        assert_eq!(cmp.left.get("case.txt"), None);
        assert_eq!(cmp.right.get("onlyright.txt"), Some(&CompareMark::OnlyRight));
        assert_eq!(cmp.right.get("newer.txt"), Some(&CompareMark::LeftNewer));
        assert_eq!(cmp.only_left, 1);
        assert_eq!(cmp.only_right, 1);
        assert_eq!(cmp.left_newer, 1);
        assert_eq!(cmp.right_newer, 1);
        assert_eq!(cmp.size_differs, 1);
        // 左栏差异行：仅左 + 左新 + 右新 + 大小不同 = 4（大小写不同但内容相同不算）。
        assert_eq!(cmp.diff_rows.len(), 4);
        assert!(cmp.diff_rows.iter().all(|p| p.contains(r"c:\l\") || p.contains(r"C:\L\")));
        assert!(cmp.has_diff());
    }

    #[test]
    fn compare_treats_dirs_with_same_name_as_type_difference() {
        let left = vec![hit("x", r"C:\L\x", 0, 100, true)];
        let right = vec![hit("x", r"C:\R\x", 0, 100, false)];
        let cmp = compare_rows(&left, &right);
        assert_eq!(cmp.left.get("x"), Some(&CompareMark::SizeDiffers));
    }

    #[test]
    fn dual_view_filters_case_insensitively_and_sorts_dirs_first() {
        let rows = vec![
            hit("zeta.txt", r"C:\R\zeta.txt", 30, 300, false),
            hit("Alpha.txt", r"C:\R\Alpha.txt", 10, 100, false),
            hit("beta", r"C:\R\beta", 0, 500, true),
            hit("alpha2.txt", r"C:\R\alpha2.txt", 20, 200, false),
        ];
        let defaults = dual_view(&rows, "", None);
        let names: Vec<&str> = defaults.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, vec!["beta", "Alpha.txt", "alpha2.txt", "zeta.txt"]);

        let filtered = dual_view(&rows, " ALPHA ", None);
        let names: Vec<&str> = filtered.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha.txt", "alpha2.txt"]);

        let by_size = DualSort {
            key: DualSortKey::Size,
            descending: true,
        };
        let sorted = dual_view(&rows, "", Some(&by_size));
        let names: Vec<&str> = sorted.iter().map(|h| h.name.as_str()).collect();
        // 目录永远在前，其余按大小降序。
        assert_eq!(names, vec!["beta", "zeta.txt", "alpha2.txt", "Alpha.txt"]);

        let by_mtime = DualSort {
            key: DualSortKey::Mtime,
            descending: false,
        };
        let sorted = dual_view(&rows, "", Some(&by_mtime));
        let names: Vec<&str> = sorted.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, vec!["beta", "Alpha.txt", "alpha2.txt", "zeta.txt"]);
    }

    #[test]
    fn dual_sort_header_cycles_asc_desc_none() {
        let first = cycle_dual_sort(None, DualSortKey::Name).unwrap();
        assert_eq!(first, DualSort {
            key: DualSortKey::Name,
            descending: false,
        });
        let second = cycle_dual_sort(Some(&first), DualSortKey::Name).unwrap();
        assert!(second.descending);
        assert_eq!(cycle_dual_sort(Some(&second), DualSortKey::Name), None);
        // 换列直接切到新列升序。
        let other = cycle_dual_sort(Some(&second), DualSortKey::Size).unwrap();
        assert_eq!(other, DualSort {
            key: DualSortKey::Size,
            descending: false,
        });
    }
}