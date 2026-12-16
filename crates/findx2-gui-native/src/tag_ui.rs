use crate::file_identity::FileStamp;
use crate::tags::{self, Tag, TagColor, TagStore};
use findx2_ipc::SearchHitDto;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// Stable key for one file: volume|FRN when identity capture succeeded, path fallback otherwise.
pub fn stamp_key(stamp: &FileStamp) -> String {
    tags::frn_key(&stamp.volume.to_string(), stamp.id as u64)
}

/// A tag as rendered in lists/menus (owned so tables don't borrow the store).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowTag {
    pub id: String,
    pub name: String,
    pub color: TagColor,
}

impl RowTag {
    fn from_tag(tag: &Tag) -> Self {
        Self {
            id: tag.id.clone(),
            name: tag.name.clone(),
            color: tag.color,
        }
    }
}

/// Include/exclude tag-id sets. Multiple includes are ANDed (like the model).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagFilter {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

impl TagFilter {
    pub fn is_active(&self) -> bool {
        !self.include.is_empty() || !self.exclude.is_empty()
    }

    pub fn for_query(store: &TagStore, query: &str) -> Self {
        let (include, exclude) = store.parse_query(query);
        Self { include, exclude }
    }

    /// Sidebar selection plus any `tag:` tokens in the listing filter.
    pub fn combined(store: &TagStore, sidebar: Option<&str>, query: &str) -> Self {
        let mut filter = Self::for_query(store, query);
        if let Some(id) = sidebar {
            if !filter.include.iter().any(|x| x == id) {
                filter.include.push(id.to_string());
            }
        }
        filter
    }

    pub fn matches(&self, store: &TagStore, key: &str) -> bool {
        store.matches(key, &self.include, &self.exclude)
    }
}

/// Remove `tag:` / `-tag:` tokens before the ordinary name matcher sees them.
pub fn strip_tag_tokens(query: &str) -> String {
    query
        .split_whitespace()
        .filter(|token| {
            let rest = token.strip_prefix('-').unwrap_or(token);
            !rest.starts_with("tag:")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Filter already-loaded rows by tag membership (uses `path_keys`, path fallback).
pub fn filter_rows(
    rows: &[SearchHitDto],
    path_keys: &HashMap<String, String>,
    filter: &TagFilter,
    store: &TagStore,
) -> Vec<SearchHitDto> {
    if !filter.is_active() {
        return rows.to_vec();
    }
    rows.iter()
        .filter(|row| {
            let key = key_with(path_keys, &row.path);
            filter.matches(store, &key)
        })
        .cloned()
        .collect()
}

fn key_with(path_keys: &HashMap<String, String>, path: &str) -> String {
    path_keys
        .get(&tags::path_key(Path::new(path)))
        .cloned()
        .unwrap_or_else(|| tags::path_key(Path::new(path)))
}

/// Menu check state for a selection: a tag is checked when every file has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagMenuEntry {
    pub id: String,
    pub name: String,
    pub color: TagColor,
    pub checked: bool,
}

pub fn menu_state(store: &TagStore, keys: &[String]) -> Vec<TagMenuEntry> {
    store
        .tags()
        .iter()
        .map(|tag| TagMenuEntry {
            id: tag.id.clone(),
            name: tag.name.clone(),
            color: tag.color,
            checked: !keys.is_empty()
                && keys.iter().all(|key| {
                    store
                        .files
                        .get(key)
                        .is_some_and(|ids| ids.iter().any(|id| id == &tag.id))
                }),
        })
        .collect()
}

pub fn set_key_tag(store: &mut TagStore, key: &str, tag_id: &str, on: bool) {
    let has = store
        .files
        .get(key)
        .is_some_and(|ids| ids.iter().any(|id| id == tag_id));
    if has != on {
        store.toggle(key, tag_id);
    }
}

/// Toggle a tag across a selection: remove when every key has it, otherwise add.
pub fn toggle_keys(store: &mut TagStore, keys: &[String], tag_id: &str) {
    let all = !keys.is_empty()
        && keys.iter().all(|key| {
            store
                .files
                .get(key)
                .is_some_and(|ids| ids.iter().any(|id| id == tag_id))
        });
    for key in keys {
        set_key_tag(store, key, tag_id, !all);
    }
}

/// UI state: the tag store plus the path -> identity-key cache and sidebar filter.
#[derive(Default)]
pub struct TagUi {
    pub store: TagStore,
    pub path_keys: HashMap<String, String>,
    pub sidebar_filter: Option<String>,
    pending: HashSet<String>,
    dirty: bool,
}

impl TagUi {
    pub fn load(path: &Path) -> Self {
        let mut store = tags::load_from(path);
        let seeded = tags::ensure_default_tags(&mut store);
        let mut ui = Self {
            store,
            ..Self::default()
        };
        if seeded {
            ui.dirty = true;
            let _ = ui.save(path);
            ui.dirty = false;
        }
        ui
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        tags::save_to(path, &self.store)?;
        // 生产路径同时发布服务共享快照；测试临时路径不发布，避免污染 ProgramData。
        if path == tags::store_path() {
            let _ = tags::publish_shared_snapshot(path, &self.store);
        }
        Ok(())
    }

    pub fn key_for_path(&self, path: &str) -> String {
        key_with(&self.path_keys, path)
    }

    pub fn remember(&mut self, path: &str, key: &str) {
        let normalized = tags::path_key(Path::new(path));
        self.pending.remove(&normalized);
        self.path_keys.insert(normalized, key.to_string());
    }

    /// Capture succeeded later than an initial path-fallback assignment: move
    /// the tags to the stable identity key so rename/move keeps them.
    pub fn promote_path_assignment(&mut self, path: &str, key: &str) -> bool {
        let normalized = tags::path_key(Path::new(path));
        let moved = key != normalized
            && self
                .store
                .files
                .remove(&normalized)
                .map(|ids| {
                    self.store.files.entry(key.to_string()).or_insert(ids);
                })
                .is_some();
        self.remember(path, key);
        if moved {
            self.dirty = true;
        }
        moved
    }

    /// The caller owns persistence: true when a promotion changed the store.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn mark_pending(&mut self, path: &str) -> bool {
        let normalized = tags::path_key(Path::new(path));
        if self.path_keys.contains_key(&normalized) || self.pending.contains(&normalized) {
            return false;
        }
        self.pending.insert(normalized);
        true
    }

    /// Capture identity now (used for explicit user actions and menu targets).
    pub fn resolve_path_key(&mut self, path: &str) -> String {
        let normalized = tags::path_key(Path::new(path));
        if let Some(key) = self.path_keys.get(&normalized) {
            return key.clone();
        }
        let key = crate::file_identity::capture(Path::new(path))
            .map(|stamp| stamp_key(&stamp))
            .unwrap_or_else(|_| normalized.clone());
        self.promote_path_assignment(path, &key);
        key
    }

    pub fn tags_for_path(&self, path: &str) -> Vec<&Tag> {
        let key = self.key_for_path(path);
        self.store.tags_for(&key)
    }

    pub fn row_tags(&self, path: &str) -> Vec<RowTag> {
        self.tags_for_path(path)
            .into_iter()
            .map(RowTag::from_tag)
            .collect()
    }

    /// Path-keyed map for table delegates; only tagged rows are stored.
    pub fn rows_map<'a>(&self, paths: impl IntoIterator<Item = &'a str>) -> BTreeMap<String, Vec<RowTag>> {
        let mut out = BTreeMap::new();
        for path in paths {
            let key = self.key_for_path(path);
            let Some(ids) = self.store.files.get(&key) else {
                continue;
            };
            let tags: Vec<RowTag> = ids
                .iter()
                .filter_map(|id| self.store.tag(id))
                .map(RowTag::from_tag)
                .collect();
            if !tags.is_empty() {
                out.insert(crate::color_tags::tag_key(path), tags);
            }
        }
        out
    }

    pub fn active_filter(&self, query: &str) -> TagFilter {
        TagFilter::combined(&self.store, self.sidebar_filter.as_deref(), query)
    }

    /// 标签 → 平铺列表用的 SearchHitDto（按磁盘 meta；缺失文件跳过）。
    pub fn flat_hits_for_tag(&self, tag_id: &str) -> Vec<findx2_ipc::SearchHitDto> {
        let mut rows = Vec::new();
        for path in self.store.paths_for_tag(tag_id, &self.path_keys) {
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            rows.push(findx2_ipc::SearchHitDto {
                entry_idx: rows.len() as u32,
                name,
                path: path.to_string_lossy().into_owned(),
                size: meta.len(),

                mtime: meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|t| t.as_secs())
                    .unwrap_or(0),
                is_directory: meta.is_dir(),
                ..Default::default()
            });
        }
        rows.sort_by(|a, b| {
            b.is_directory
                .cmp(&a.is_directory)
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
        rows
    }

    pub fn sidebar_counts(&self) -> BTreeMap<String, usize> {
        self.store.counts()
    }

    /// Rename/move hook: move the old key (FRN or path fallback) to the new
    /// identity and remember the new path. Returns true when an assignment moved.
    pub fn rekey_paths(&mut self, from: &Path, to: &Path) -> bool {
        let from_key = self.key_for_path(&from.to_string_lossy());
        let to_normalized = tags::path_key(to);
        let to_key = crate::file_identity::capture(to)
            .map(|stamp| stamp_key(&stamp))
            .unwrap_or_else(|_| to_normalized.clone());
        let had = self.store.files.contains_key(&from_key);
        self.store.rekey(&from_key, &to_key);
        self.remember(&to.to_string_lossy(), &to_key);
        had
    }

    pub fn rekey_keys(&mut self, from: &str, to: &str) -> bool {
        let had = self.store.files.contains_key(from);
        self.store.rekey(from, to);
        had
    }

    pub fn rename_tag(&mut self, id: &str, name: &str) -> bool {
        self.store.rename(id, name)
    }

    pub fn set_tag_color(&mut self, id: &str, color: TagColor) -> bool {
        self.store.set_color(id, color)
    }

    pub fn delete_tag(&mut self, id: &str) -> bool {
        if self.sidebar_filter.as_deref() == Some(id) {
            self.sidebar_filter = None;
        }
        self.store.delete(id)
    }
}

/// `A、B` for tooltips/headers; empty when no tags.
pub fn tag_names(tags: &[RowTag]) -> String {
    tags.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join("、")
}

/// Appended tooltip line, preserving the existing path-only tooltip when untagged.
pub fn tooltip_text(path: &str, tags: &[RowTag]) -> String {
    if tags.is_empty() {
        path.to_string()
    } else {
        format!("{path}\n标签：{}", tag_names(tags))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tags::TagColor;

    fn hit(name: &str) -> SearchHitDto {
        SearchHitDto {
            name: name.into(),
            path: format!("C:\\fixture\\{name}"),
            ..Default::default()
        }
    }

    fn keys_for(rows: &[SearchHitDto]) -> Vec<String> {
        rows.iter()
            .map(|r| tags::path_key(Path::new(&r.path)))
            .collect()
    }

    #[test]
    fn menu_state_checks_only_when_every_selected_file_has_the_tag() {
        let mut store = TagStore::default();
        let red = store.create("合同", TagColor::Red).id.clone();
        let blue = store.create("2026", TagColor::Blue).id.clone();
        store.toggle("k1", &red);
        store.toggle("k2", &red);
        store.toggle("k2", &blue);
        let one = menu_state(&store, &["k1".into()]);
        assert_eq!(one.len(), 2);
        assert!(one[0].checked);
        assert!(!one[1].checked);
        let both = menu_state(&store, &["k1".into(), "k2".into()]);
        assert!(both[0].checked, "both files share red");
        assert!(!both[1].checked, "blue is only on one file");
    }

    #[test]
    fn toggling_a_menu_item_is_multi_select_and_reversible() {
        let mut store = TagStore::default();
        let id = store.create("重要", TagColor::Orange).id.clone();
        let keys = vec!["a".to_string(), "b".to_string()];
        toggle_keys(&mut store, &keys, &id);
        assert!(keys.iter().all(|k| store.tags_for(k).iter().any(|t| t.id == id)));
        toggle_keys(&mut store, &keys, &id);
        assert!(keys.iter().all(|k| store.tags_for(k).is_empty()));
        // Mixed selection adds everywhere instead of removing.
        set_key_tag(&mut store, "a", &id, true);
        toggle_keys(&mut store, &keys, &id);
        assert!(keys.iter().all(|k| store.tags_for(k).iter().any(|t| t.id == id)));
    }

    #[test]
    fn sidebar_tag_filter_includes_and_excludes_rows() {
        let mut ui = TagUi::default();
        let red = ui.store.create("合同", TagColor::Red).id.clone();
        let blue = ui.store.create("2026", TagColor::Blue).id.clone();
        let rows = vec![hit("a.txt"), hit("b.txt"), hit("c.txt")];
        let keys = keys_for(&rows);
        ui.store.toggle(&keys[0], &red);
        ui.store.toggle(&keys[1], &red);
        ui.store.toggle(&keys[1], &blue);
        let filter = TagFilter::combined(&ui.store, Some(&red), "");
        let out = filter_rows(&rows, &ui.path_keys, &filter, &ui.store);
        assert_eq!(out.len(), 2);
        let filter = TagFilter::combined(&ui.store, Some(&red), "-tag:2026");
        let out = filter_rows(&rows, &ui.path_keys, &filter, &ui.store);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "a.txt");
    }

    #[test]
    fn strip_tag_tokens_leaves_the_name_query_alone() {
        assert_eq!(strip_tag_tokens("tag:合同 -tag:2026 报告"), "报告");
        assert_eq!(strip_tag_tokens("报告 tag:合同"), "报告");
        assert_eq!(strip_tag_tokens("tag:合同"), "");
        assert_eq!(strip_tag_tokens("报告"), "报告");
    }

    #[test]
    fn row_lookup_uses_identity_key_then_path_fallback() {
        let mut ui = TagUi::default();
        let id = ui.store.create("客户", TagColor::Cyan).id.clone();
        let path = "C:\\work\\a.txt";
        ui.remember(path, "7|42");
        ui.store.toggle("7|42", &id);
        let tags = ui.row_tags(path);
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "客户");
        assert_eq!(ui.row_tags("C:\\work\\b.txt").len(), 0);
        // A tag stored under the normalized path key still resolves.
        let fallback = tags::path_key(Path::new("C:\\work\\b.txt"));
        ui.store.toggle(&fallback, &id);
        assert_eq!(ui.row_tags("c:/WORK/B.TXT").len(), 1);
        let map = ui.rows_map([path, "C:\\work\\b.txt"]);
        assert_eq!(map.len(), 2);
        assert!(tooltip_text("C:\\work\\a.txt", &tags).contains("客户"));
    }

    #[test]
    fn later_identity_capture_promotes_a_path_fallback_assignment() {
        let mut ui = TagUi::default();
        let id = ui.store.create("T", TagColor::Gray).id.clone();
        let path = "C:\\work\\a.txt";
        let fallback = tags::path_key(Path::new(path));
        ui.store.toggle(&fallback, &id);
        assert!(ui.promote_path_assignment(path, "5|55"));
        assert!(ui.store.tags_for(&fallback).is_empty());
        assert_eq!(ui.store.tags_for("5|55").len(), 1);
        assert_eq!(ui.row_tags(path)[0].name, "T");
        // Remembering the same identity twice is not a second move.
        assert!(!ui.promote_path_assignment(path, "5|55"));
    }

    #[test]
    fn rekey_moves_assignments_and_undo_can_move_them_back() {
        let mut ui = TagUi::default();
        let id = ui.store.create("T", TagColor::Gray).id.clone();
        let from = tags::path_key(Path::new("C:\\old\\a.txt"));
        ui.store.toggle(&from, &id);
        let to = tags::path_key(Path::new("C:\\new\\a.txt"));
        assert!(ui.rekey_keys(&from, &to));
        assert!(ui.store.tags_for(&from).is_empty());
        assert_eq!(ui.store.tags_for(&to).len(), 1);
        // Ctrl+Z reverses the same rekey.
        assert!(ui.rekey_keys(&to, &from));
        assert_eq!(ui.store.tags_for(&from).len(), 1);
        assert!(ui.store.tags_for(&to).is_empty());
    }

    #[test]
    fn filesystem_rename_keeps_the_tag_through_frn_and_undo_restores_it() {
        let dir = std::env::temp_dir().join(format!(
            "findx-tag-rekey-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let from = dir.join("before.txt");
        let to = dir.join("after.txt");
        std::fs::write(&from, b"tagged").unwrap();
        let mut ui = TagUi::default();
        let id = ui.store.create("T", TagColor::Red).id.clone();
        let key = ui.resolve_path_key(&from.to_string_lossy());
        ui.store.toggle(&key, &id);
        std::fs::rename(&from, &to).unwrap();
        assert!(ui.rekey_paths(&from, &to));
        assert_eq!(ui.row_tags(&to.to_string_lossy()).len(), 1);
        // Undo: rename back and rekey in reverse.
        std::fs::rename(&to, &from).unwrap();
        assert!(ui.rekey_paths(&to, &from));
        assert_eq!(ui.row_tags(&from.to_string_lossy()).len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn persistence_roundtrip_keeps_tags_and_assignments() {
        let dir = std::env::temp_dir().join(format!(
            "findx-tag-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("tags.json");
        let mut ui = TagUi::default();
        let id = ui.store.create("客户", TagColor::Purple).id.clone();
        ui.store.toggle("9|99", &id);
        ui.save(&path).unwrap();
        let back = TagUi::load(&path);
        assert_eq!(back.store.tags().len(), 1);
        assert_eq!(back.store.tags_for("9|99").len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
