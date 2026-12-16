//! 文件标签：多标签、8 个预设色、自定义文本，Finder 式扁平标签表。
//!
//! 存储 `%APPDATA%\FindX\tags.json`（原子写 + .bak）；键优先 `volume|frn`
//! （重命名/移动不丢），FRN 失效时调用方回退到路径键。
//! 本模块只有纯模型与读写，不依赖 GPUI，可单独测试。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// 8 个预设色（对齐 Finder 的 7 色 + 青）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TagColor {
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
    Cyan,
    Gray,
}

impl Default for TagColor {
    fn default() -> Self {
        Self::Blue
    }
}

impl TagColor {
    /// 8 个预设色，顺序与右键/管理面板的色点一致。
    pub const ALL: [Self; 8] = [
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Blue,
        Self::Purple,
        Self::Cyan,
        Self::Gray,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Red => "红色",
            Self::Orange => "橙色",
            Self::Yellow => "黄色",
            Self::Green => "绿色",
            Self::Blue => "蓝色",
            Self::Purple => "紫色",
            Self::Cyan => "青色",
            Self::Gray => "灰色",
        }
    }

    /// 0xRRGGBB（界面里再补 alpha）。
    pub fn rgb(self) -> u32 {
        match self {
            Self::Red => 0xd9534f,
            Self::Orange => 0xe08a3c,
            Self::Yellow => 0xd6b13a,
            Self::Green => 0x4f9d5d,
            Self::Blue => 0x4a7fd0,
            Self::Purple => 0x8b6bb5,
            Self::Cyan => 0x3aa6a6,
            Self::Gray => 0x8a8a8a,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Tag {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub color: TagColor,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TagStore {
    #[serde(default)]
    pub tags: Vec<Tag>,
    /// key -> tag ids（去重、保序）。
    #[serde(default)]
    pub files: BTreeMap<String, Vec<String>>,
    #[serde(skip)]
    next_id: u64,
}

/// 路径兜底键：统一小写、正斜杠，避免大小写/分隔符差异产生重复项。
pub fn path_key(path: &Path) -> String {
    format!("path|{}", path.to_string_lossy().replace('\\', "/").to_lowercase())
}

/// FRN 键：`volume|frn`。拿不到 FRN 时调用方用 `path_key`。
pub fn frn_key(volume: &str, frn: u64) -> String {
    format!("{volume}|{frn}")
}

impl TagStore {
    pub fn tags(&self) -> &[Tag] {
        &self.tags
    }

    pub fn tag(&self, id: &str) -> Option<&Tag> {
        self.tags.iter().find(|t| t.id == id)
    }

    pub fn tag_by_name(&self, name: &str) -> Option<&Tag> {
        let lower = name.trim().to_lowercase();
        self.tags.iter().find(|t| t.name.to_lowercase() == lower)
    }

    /// 新建标签；同名（忽略大小写）返回已有标签。
    pub fn create(&mut self, name: &str, color: TagColor) -> &Tag {
        let name = name.trim();
        if let Some(idx) = self
            .tags
            .iter()
            .position(|t| t.name.eq_ignore_ascii_case(name))
        {
            return &self.tags[idx];
        }
        self.next_id += 1;
        let id = format!("t{}", self.next_id.max(self.tags.len() as u64 + 1));
        self.tags.push(Tag {
            id,
            name: name.to_string(),
            color,
        });
        self.tags.last().expect("just pushed")
    }

    pub fn rename(&mut self, id: &str, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() || self.tags.iter().any(|t| t.id != id && t.name.eq_ignore_ascii_case(name)) {
            return false;
        }
        match self.tags.iter_mut().find(|t| t.id == id) {
            Some(tag) => {
                tag.name = name.to_string();
                true
            }
            None => false,
        }
    }

    pub fn set_color(&mut self, id: &str, color: TagColor) -> bool {
        match self.tags.iter_mut().find(|t| t.id == id) {
            Some(tag) => {
                tag.color = color;
                true
            }
            None => false,
        }
    }

    /// 删除标签并清理所有引用。
    pub fn delete(&mut self, id: &str) -> bool {
        let before = self.tags.len();
        self.tags.retain(|t| t.id != id);
        self.files.retain(|_, ids| {
            ids.retain(|x| x != id);
            !ids.is_empty()
        });
        self.tags.len() != before
    }

    pub fn tags_for(&self, key: &str) -> Vec<&Tag> {
        let Some(ids) = self.files.get(key) else {
            return Vec::new();
        };
        ids.iter().filter_map(|id| self.tag(id)).collect()
    }

    pub fn toggle(&mut self, key: &str, id: &str) -> bool {
        let entry = self.files.entry(key.to_string()).or_default();
        if let Some(pos) = entry.iter().position(|x| x == id) {
            entry.remove(pos);
            if entry.is_empty() {
                self.files.remove(key);
            }
            false
        } else {
            entry.push(id.to_string());
            true
        }
    }

    pub fn clear(&mut self, key: &str) {
        self.files.remove(key);
    }

    /// 文件移动/重命名后搬键（旧键不存在则无操作）。
    pub fn rekey(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        if let Some(ids) = self.files.remove(from) {
            self.files.entry(to.to_string()).or_insert(ids);
        }
    }

    pub fn files_with_tag(&self, id: &str) -> BTreeSet<&str> {
        self.files
            .iter()
            .filter(|(_, ids)| ids.iter().any(|x| x == id))
            .map(|(k, _)| k.as_str())
            .collect()
    }

    /// 把标签下的存储键还原成可打开路径（path|… 直接拆；FRN 键靠 path_keys 反查）。
    pub fn paths_for_tag(
        &self,
        id: &str,
        path_keys: &std::collections::HashMap<String, String>,
    ) -> Vec<std::path::PathBuf> {
        let mut reverse = std::collections::HashMap::new();
        for (path, key) in path_keys {
            reverse.insert(key.as_str(), path.as_str());
        }
        let mut out = Vec::new();
        for key in self.files_with_tag(id) {
            if let Some(rest) = key.strip_prefix("path|") {
                out.push(std::path::PathBuf::from(rest.replace('/', "\\")));
            } else if let Some(path) = reverse.get(key) {
                out.push(std::path::PathBuf::from(*path));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    pub fn counts(&self) -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for t in &self.tags {
            out.insert(t.id.clone(), 0);
        }
        for ids in self.files.values() {
            for id in ids {
                if let Some(c) = out.get_mut(id) {
                    *c += 1;
                }
            }
        }
        out
    }

    /// 解析 `tag:` 查询：返回 (包含, 排除) 的标签 id。
    pub fn parse_query(&self, query: &str) -> (Vec<String>, Vec<String>) {
        let mut include = Vec::new();
        let mut exclude = Vec::new();
        for token in query.split_whitespace() {
            let (neg, rest) = match token.strip_prefix('-') {
                Some(r) => (true, r),
                None => (false, token),
            };
            let Some(name) = rest.strip_prefix("tag:") else {
                continue;
            };
            let Some(tag) = self.tag_by_name(name) else {
                continue;
            };
            if neg {
                exclude.push(tag.id.clone());
            } else {
                include.push(tag.id.clone());
            }
        }
        (include, exclude)
    }

    pub fn matches(&self, key: &str, include: &[String], exclude: &[String]) -> bool {
        let Some(ids) = self.files.get(key) else {
            // 没有标签的文件满足「排除某些标签」，但不满足任何包含条件。
            return include.is_empty();
        };
        include.iter().all(|id| ids.iter().any(|x| x == id))
            && !exclude.iter().any(|id| ids.iter().any(|x| x == id))
    }
}

/// `%APPDATA%\FindX\tags.json`
pub fn store_path() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir())
        .join("FindX")
        .join("tags.json")
}

/// 服务可读的多用户标签快照目录。
///
/// GUI/MCP 仍以交互用户的 `%APPDATA%\FindX\tags.json` 为权威库；每次保存后把副本
/// 发布到这里，LocalSystem 服务即可合并所有用户快照，而不必猜测用户配置目录。
pub fn shared_snapshot_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("FINDX_TAGS_SHARED_DIR") {
        let p = PathBuf::from(p);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    #[cfg(windows)]
    {
        std::env::var_os("PROGRAMDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("FindX")
            .join("tags-snapshots")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/var/lib/findx/tags-snapshots")
    }
}

/// 为某个权威 tags.json 路径生成稳定的共享快照文件名。
///
/// 用路径哈希而不是用户名，避免域名/本地账户重名和用户名中的非法文件名字符；
/// 同一用户的 APPDATA 路径稳定，因此始终覆盖自己的快照。
pub fn shared_snapshot_path_for(authoritative_path: &Path) -> PathBuf {
    let key = authoritative_path.to_string_lossy();
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in key.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    shared_snapshot_dir().join(format!("{hash:016x}.json"))
}

/// 保存权威用户库，并尽力发布服务侧共享快照。
///
/// 共享目录不可写（例如旧安装包尚未配置 ProgramData ACL）时不影响 GUI/MCP
/// 主保存流程；调用方仍得到用户库写入成功，只把发布错误作为返回值中的警告。
pub fn save_user(store: &TagStore) -> std::io::Result<Option<PathBuf>> {
    let path = store_path();
    save_to(&path, store)?;
    match publish_shared_snapshot(&path, store) {
        Ok(p) => Ok(Some(p)),
        Err(e) => {
            eprintln!("[findx-tags] 发布服务共享快照失败（用户标签已保存）: {e}");
            Ok(None)
        }
    }
}

/// 把指定标签库原子发布到共享快照目录。
pub fn publish_shared_snapshot(
    authoritative_path: &Path,
    store: &TagStore,
) -> std::io::Result<PathBuf> {
    let target = shared_snapshot_path_for(authoritative_path);
    save_to(&target, store)?;
    Ok(target)
}

pub fn load_from(path: &Path) -> TagStore {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<TagStore>(&s).ok())
        .unwrap_or_default()
}

/// 加载当前用户的标签库（`%APPDATA%\FindX\tags.json`）。
///
/// 文件不存在或损坏时返回空库——标签不可用不该让调用方崩掉。
/// 这是 GUI 与 MCP 共用的唯一入口。
pub fn load_user() -> TagStore {
    load_from(&store_path())
}

impl TagStore {
    /// 某个标签关联的条目数。
    ///
    /// `files` 里同时存 FRN 键（`volume|frn`）和路径兜底键（`path|...`），
    /// 两者都算一次关联。用于「标签管理」面板与 AI 的 `list_tags` 输出。
    pub fn count_for_tag(&self, tag_id: &str) -> usize {
        self.files
            .values()
            .filter(|ids| ids.iter().any(|i| i == tag_id))
            .count()
    }
}

/// 首次空库种 4 个常用标签（侧栏「标签」段一眼可见）。已有用户数据时不动。
/// 返回是否新写入了默认项（调用方应落盘）。
pub fn ensure_default_tags(store: &mut TagStore) -> bool {
    if !store.tags.is_empty() {
        return false;
    }
    store.create("重要", TagColor::Red);
    store.create("工作", TagColor::Blue);
    store.create("待办", TagColor::Orange);
    store.create("个人", TagColor::Green);
    true
}

/// 原子写：写 .tmp → 备份旧文件为 .bak → rename。
pub fn save_to(path: &Path, store: &TagStore) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_json::to_string_pretty(store).map_err(std::io::Error::other)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, body)?;
    if path.exists() {
        let mut bak = path.as_os_str().to_owned();
        bak.push(".bak");
        let _ = std::fs::copy(path, PathBuf::from(bak));
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> TagStore {
        TagStore::default()
    }

    #[test]
    fn ensure_default_tags_only_fills_empty_store() {
        let mut empty = TagStore::default();
        assert!(ensure_default_tags(&mut empty));
        assert_eq!(empty.tags.len(), 4);
        assert!(!ensure_default_tags(&mut empty));
        assert_eq!(empty.tags.len(), 4);
    }

    #[test]
    fn eight_preset_colors_have_distinct_labels_and_rgb() {
        let mut labels = std::collections::BTreeSet::new();
        let mut colors = std::collections::BTreeSet::new();
        for color in TagColor::ALL {
            labels.insert(color.label());
            colors.insert(color.rgb());
        }
        assert_eq!(labels.len(), 8);
        assert_eq!(colors.len(), 8);
    }

    #[test]
    fn create_is_case_insensitive_and_assigns_ids() {
        let mut s = store();
        let a = s.create("合同", TagColor::Red).id.clone();
        let b = s.create("合同", TagColor::Blue).id.clone();
        assert_eq!(a, b);
        assert_eq!(s.tags().len(), 1);
    }

    #[test]
    fn toggle_adds_and_removes_and_counts() {
        let mut s = store();
        let t = s.create("重要", TagColor::Orange).id.clone();
        assert!(s.toggle("C|1", &t));
        assert!(s.toggle("C|2", &t));
        assert_eq!(s.counts()[&t], 2);
        assert!(!s.toggle("C|1", &t));
        assert_eq!(s.counts()[&t], 1);
        assert!(s.files_with_tag(&t).contains("C|2"));
    }

    #[test]
    fn delete_cleans_references() {
        let mut s = store();
        let a = s.create("A", TagColor::Red).id.clone();
        let b = s.create("B", TagColor::Green).id.clone();
        s.toggle("k", &a);
        s.toggle("k", &b);
        assert!(s.delete(&a));
        assert_eq!(s.tags_for("k").len(), 1);
        assert!(!s.files_with_tag(&a).contains("k"));
    }

    #[test]
    fn rename_rejects_duplicates_and_blank() {
        let mut s = store();
        let a = s.create("A", TagColor::Red).id.clone();
        s.create("B", TagColor::Green);
        assert!(!s.rename(&a, "B"));
        assert!(!s.rename(&a, "  "));
        assert!(s.rename(&a, "C"));
        assert_eq!(s.tag(&a).unwrap().name, "C");
    }

    #[test]
    fn query_parses_include_and_exclude() {
        let mut s = store();
        let a = s.create("合同", TagColor::Red).id.clone();
        let b = s.create("2026", TagColor::Blue).id.clone();
        s.toggle("k", &a);
        let (inc, exc) = s.parse_query("tag:合同 -tag:2026");
        assert_eq!(inc, vec![a.clone()]);
        assert_eq!(exc, vec![b.clone()]);
        assert!(s.matches("k", &inc, &exc));
        s.toggle("k", &b);
        assert!(!s.matches("k", &inc, &exc));
        // 排除条件对没有标签的文件也成立。
        assert!(s.matches("untagged", &[], &exc));
        assert!(!s.matches("untagged", &inc, &[]));
    }

    #[test]
    fn rekey_moves_assignments() {
        let mut s = store();
        let t = s.create("T", TagColor::Gray).id.clone();
        s.toggle("old", &t);
        s.rekey("old", "new");
        assert!(s.tags_for("old").is_empty());
        assert_eq!(s.tags_for("new").len(), 1);
    }

    #[test]
    fn roundtrip_through_disk() {
        let dir = std::env::temp_dir().join(format!("findx-tags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("tags.json");
        let mut s = store();
        let t = s.create("客户", TagColor::Cyan).id.clone();
        s.toggle(&frn_key("C", 42), &t);
        save_to(&path, &s).unwrap();
        let back = load_from(&path);
        assert_eq!(back.tags().len(), 1);
        assert_eq!(back.tags_for("C|42").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_snapshot_uses_stable_hash_file_name_and_roundtrips() {
        let old_shared = std::env::var_os("FINDX_TAGS_SHARED_DIR");
        let dir = std::env::temp_dir().join(format!("findx-tags-share-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FINDX_TAGS_SHARED_DIR", &dir);
        let auth = std::path::Path::new(r"C:\Users\tester\AppData\Roaming\FindX\tags.json");

        let mut s = store();
        let tag = s.create("补货", TagColor::Green).id.clone();
        s.toggle(&frn_key("E", 7), &tag);

        let target = publish_shared_snapshot(auth, &s).unwrap();
        assert_eq!(target.parent(), Some(dir.as_path()));
        assert_eq!(target, shared_snapshot_path_for(auth));
        let back = load_from(&target);
        assert_eq!(back.tags_for("E|7").len(), 1);

        match old_shared {
            Some(v) => std::env::set_var("FINDX_TAGS_SHARED_DIR", v),
            None => std::env::remove_var("FINDX_TAGS_SHARED_DIR"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
