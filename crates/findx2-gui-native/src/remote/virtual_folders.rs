//! 虚拟文件夹：只读的路径聚合视图（系统「最近访问」与用户自定义固定路径集合）。
//! 保存的查询 / 标签聚合共用同一数据模型，点击时由面板路由到已有搜索页或标签平铺页。
use serde::{Deserialize, Serialize};

pub const VIRTUAL_PREFIX: &str = "findx-virtual:";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum VirtualFolderSource {
    /// 固定路径集合（目录/文件混合）。
    Paths { paths: Vec<String> },
    /// 最近访问目录（取 prefs.browser_recent 前 N 项）。
    Recent { limit: usize },
    /// 标签聚合：交由标签平铺页展示。
    Tag { tag_id: String },
    /// 保存的搜索：点击后把查询填入搜索框并执行搜索。
    SavedQuery { query: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualFolder {
    pub id: String,
    pub name: String,
    #[serde(flatten)]
    pub source: VirtualFolderSource,
}

fn default_recent_limit() -> usize {
    50
}

/// 内置虚拟文件夹（不出现在用户可删列表中，仅侧栏拼装使用）。
pub fn builtin_recent_folder() -> VirtualFolder {
    VirtualFolder {
        id: "recent".into(),
        name: "最近访问".into(),
        source: VirtualFolderSource::Recent {
            limit: default_recent_limit(),
        },
    }
}

pub fn virtual_location(id: &str) -> String {
    format!("{VIRTUAL_PREFIX}{id}")
}

pub fn is_virtual_path(text: &str) -> bool {
    text.trim().to_ascii_lowercase().starts_with(VIRTUAL_PREFIX)
}

/// 解析 `findx-virtual:<id>`，返回文件夹 id。
pub fn parse_virtual_location(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let rest = trimmed
        .get(..VIRTUAL_PREFIX.len())
        .filter(|p| p.eq_ignore_ascii_case(VIRTUAL_PREFIX))
        .map(|_| &trimmed[VIRTUAL_PREFIX.len()..])?;
    let id = rest.trim_matches('/');
    if id.is_empty() || id.contains('/') {
        None
    } else {
        Some(id.to_string())
    }
}

/// 解析虚拟文件夹当前应平铺展示的本地路径顺序；SavedQuery/Tag 不使用平铺列表。
pub fn resolve_paths(
    folder: &VirtualFolder,
    recent_paths: &[String],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    match &folder.source {
        VirtualFolderSource::Paths { paths } => {
            for p in paths {
                if !p.trim().is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(p)) {
                    out.push(p.clone());
                }
            }
        }
        VirtualFolderSource::Recent { limit } => {
            for p in recent_paths.iter().take(*limit) {
                if !p.trim().is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(p)) {
                    out.push(p.clone());
                }
            }
        }
        VirtualFolderSource::Tag { .. } | VirtualFolderSource::SavedQuery { .. } => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_virtual_locations_case_insensitively() {
        assert_eq!(
            parse_virtual_location("findx-virtual:recent-1").as_deref(),
            Some("recent-1")
        );
        assert_eq!(
            parse_virtual_location("FINDX-VIRTUAL:abc").as_deref(),
            Some("abc")
        );
        assert_eq!(parse_virtual_location("findx-virtual:"), None);
        assert_eq!(parse_virtual_location("findx-virtual:a/b"), None);
        assert_eq!(parse_virtual_location("C:\\Windows"), None);
        assert!(is_virtual_path("findx-virtual:recent"));
        assert!(!is_virtual_path("findx-home"));
    }

    #[test]
    fn resolve_paths_dedupes_and_handles_kinds() {
        let folder = VirtualFolder {
            id: "f1".into(),
            name: "工作".into(),
            source: VirtualFolderSource::Paths {
                paths: vec![
                    r"C:\work".into(),
                    r"c:\WORK".into(),
                    "".into(),
                    r"D:\docs".into(),
                ],
            },
        };
        assert_eq!(resolve_paths(&folder, &[]), vec![r"C:\work", r"D:\docs"]);
        let recent = builtin_recent_folder();
        assert_eq!(
            resolve_paths(
                &recent,
                &[r"C:\a".into(), r"C:\b".into(), r"C:\a".into()]
            ),
            vec![r"C:\a", r"C:\b"]
        );
        let tag = VirtualFolder {
            id: "t".into(),
            name: "标签".into(),
            source: VirtualFolderSource::Tag {
                tag_id: "tag-1".into(),
            },
        };
        assert!(resolve_paths(&tag, &[r"C:\a".into()]).is_empty());
    }

    #[test]
    fn virtual_folder_serde_roundtrip() {
        let folder = VirtualFolder {
            id: "f2".into(),
            name: "固定".into(),
            source: VirtualFolderSource::Paths {
                paths: vec![r"C:\x".into()],
            },
        };
        let text = serde_json::to_string(&folder).unwrap();
        let back: VirtualFolder = serde_json::from_str(&text).unwrap();
        assert_eq!(folder, back);
    }
}