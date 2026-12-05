//! 文件夹整理规则：按名称/扩展名/大小/年龄筛选，计划移动、重命名或回收。
//! 纯函数，预览与执行共用同一份计划，避免看到的和做的不一样。
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    #[default]
    Move,
    Rename,
    Recycle,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Self::Move => "移动到目标目录",
            Self::Rename => "重命名（加前缀）",
            Self::Recycle => "删除到回收站",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Rule {
    /// 名称包含（大小写不敏感，空 = 不限制）。
    pub name_contains: String,
    /// 扩展名列表（逗号/空格分隔，可带点；空 = 不限制）。
    pub extensions: String,
    /// 最小大小（字节）；0 = 不限制。
    pub min_bytes: u64,
    /// 最老修改时间距今（天）；0 = 不限制。
    pub older_than_days: u64,
    pub action: Action,
    /// Move: 目标目录；Rename: 名称前缀。
    pub target: String,
}

impl Rule {
    pub fn extension_set(&self) -> Vec<String> {
        self.extensions
            .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
            .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// 单个文件的命中判断。mtime 为 Unix 秒；0 表示未知（年龄条件不命中）。
    pub fn matches(&self, name: &str, size: u64, mtime: u64, now: u64) -> bool {
        if !self.name_contains.trim().is_empty()
            && !name
                .to_lowercase()
                .contains(&self.name_contains.trim().to_lowercase())
        {
            return false;
        }
        let exts = self.extension_set();
        if !exts.is_empty() {
            let ext = Path::new(name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !exts.iter().any(|e| *e == ext) {
                return false;
            }
        }
        if self.min_bytes > 0 && size < self.min_bytes {
            return false;
        }
        if self.older_than_days > 0 {
            if mtime == 0 {
                return false;
            }
            let age_days = now.saturating_sub(mtime) / 86_400;
            if age_days < self.older_than_days {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlannedAction {
    pub from: PathBuf,
    pub to: Option<PathBuf>,
    pub action: Action,
}

impl PlannedAction {
    pub fn display_target(&self) -> String {
        match (&self.to, self.action) {
            (Some(to), _) => to.to_string_lossy().into_owned(),
            (None, Action::Recycle) => "回收站".into(),
            _ => "（无目标）".into(),
        }
    }
}

/// 生成计划：目标已存在或同一批里重名的项被跳过（不覆盖）。
pub fn plan(rule: &Rule, files: &[(PathBuf, u64, u64)], now: u64) -> Vec<PlannedAction> {
    let target_dir = PathBuf::from(rule.target.trim());
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (path, size, mtime) in files {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if !rule.matches(&name, *size, *mtime, now) {
            continue;
        }
        let to = match rule.action {
            Action::Recycle => None,
            Action::Move => {
                if rule.target.trim().is_empty() {
                    continue;
                }
                let to = target_dir.join(&name);
                if to == *path || to.exists() {
                    continue;
                }
                Some(to)
            }
            Action::Rename => {
                let prefix = rule.target.trim();
                if prefix.is_empty() {
                    continue;
                }
                let to = path.with_file_name(format!("{prefix}{name}"));
                if to.exists() {
                    continue;
                }
                Some(to)
            }
        };
        if let Some(to) = &to {
            let key = crate::paths::path_key(to);
            if !used.insert(key) {
                continue;
            }
        }
        out.push(PlannedAction {
            from: path.clone(),
            to,
            action: rule.action,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn conditions_combine_name_extension_size_and_age() {
        let rule = Rule {
            name_contains: "IMG".into(),
            extensions: ".JPG, png".into(),
            min_bytes: 100,
            older_than_days: 30,
            ..Default::default()
        };
        let now = 1_700_000_000;
        assert!(rule.matches("img_001.jpg", 200, now - 31 * 86_400, now));
        assert!(!rule.matches("img_001.jpg", 99, now - 31 * 86_400, now));
        assert!(!rule.matches("img_001.gif", 200, now - 31 * 86_400, now));
        assert!(!rule.matches("other.png", 200, now - 31 * 86_400, now));
        assert!(!rule.matches("IMG_old.jpg", 200, now - 10 * 86_400, now));
        assert!(!rule.matches("IMG_unknown.jpg", 200, 0, now));
    }

    #[test]
    fn move_plan_skips_conflicts_and_missing_target() {
        let dir = std::env::temp_dir().join(format!(
            "findx-organizer-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.jpg");
        let b = dir.join("b.jpg");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        let dst = dir.join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("b.jpg"), b"keep").unwrap();

        let rule = Rule {
            extensions: "jpg".into(),
            action: Action::Move,
            target: dst.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let files = vec![(a.clone(), 1, 0), (b.clone(), 1, 0)];
        let planned = plan(&rule, &files, 0);
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].from, a);
        assert_eq!(planned[0].to.as_ref().unwrap(), &dst.join("a.jpg"));

        let empty = Rule {
            extensions: "jpg".into(),
            action: Action::Move,
            target: String::new(),
            ..Default::default()
        };
        assert!(plan(&empty, &files, 0).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_plans_a_prefix_and_recycle_always_targets_the_bin() {
        let dir = std::env::temp_dir().join(format!(
            "findx-organizer2-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        std::fs::write(&a, b"x").unwrap();
        let files = vec![(a.clone(), 1, 0)];

        let rename = Rule {
            action: Action::Rename,
            target: "旧-".into(),
            ..Default::default()
        };
        let planned = plan(&rename, &files, 0);
        assert_eq!(planned[0].to.as_ref().unwrap(), &dir.join("旧-a.txt"));

        let recycle = Rule {
            action: Action::Recycle,
            ..Default::default()
        };
        let planned = plan(&recycle, &files, 0);
        assert_eq!(planned.len(), 1);
        assert!(planned[0].to.is_none());
        assert_eq!(planned[0].display_target(), "回收站");
        let _ = std::fs::remove_dir_all(dir);
    }
}
