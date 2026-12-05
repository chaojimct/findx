//! Bulk rename: a pure naming plan plus a swap-safe two-phase move plan.
//!
//! Naming is applied to the file stem only (extension preserved). Conflicts are
//! computed from the directory snapshot so the dialog can disable Apply before
//! touching the disk. Cycles (A↔B, chains) are staged through unique temp names
//! so no rename can overwrite a file another rename still needs.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaseMode {
    #[default]
    Keep,
    Lower,
    Upper,
}

impl CaseMode {
    pub fn label(self) -> &'static str {
        match self {
            CaseMode::Keep => "保持",
            CaseMode::Lower => "小写",
            CaseMode::Upper => "大写",
        }
    }
    pub fn next(self) -> Self {
        match self {
            CaseMode::Keep => CaseMode::Lower,
            CaseMode::Lower => CaseMode::Upper,
            CaseMode::Upper => CaseMode::Keep,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RenameOptions {
    pub find: String,
    pub replace: String,
    pub prefix: String,
    pub suffix: String,
    pub counter: bool,
    pub counter_start: usize,
    pub counter_pad: usize,
    pub case: CaseMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    /// 新名字为空或含非法字符/保留名。
    Invalid,
    /// 与另一个待改项的目标重名。
    Duplicate,
    /// 目标已存在于目录（且不是本项的纯大小写改名）。
    Exists,
    /// 改完与原名相同（无变化），不视为冲突。
    Unchanged,
}

impl ConflictKind {
    pub fn label(self) -> &'static str {
        match self {
            ConflictKind::Invalid => "名称非法",
            ConflictKind::Duplicate => "目标重名",
            ConflictKind::Exists => "目标已存在",
            ConflictKind::Unchanged => "未变化",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RenameEntry {
    pub from: PathBuf,
    pub to: PathBuf,
    pub new_name: String,
    pub conflict: Option<ConflictKind>,
}

impl RenameEntry {
    pub fn is_blocking(&self) -> bool {
        matches!(
            self.conflict,
            Some(ConflictKind::Invalid | ConflictKind::Duplicate | ConflictKind::Exists)
        )
    }
    pub fn changed(&self) -> bool {
        self.conflict != Some(ConflictKind::Unchanged)
    }
}

/// 单个文件名的纯变换（不含目录，扩展名另外拼回）。
pub fn new_stem(stem: &str, index: usize, opts: &RenameOptions) -> String {
    let mut s = if opts.find.is_empty() {
        stem.to_string()
    } else {
        stem.replace(&opts.find, &opts.replace)
    };
    if opts.counter {
        let n = opts.counter_start.saturating_add(index);
        let digits = opts.counter_pad.clamp(1, 9);
        s.push_str(&format!("{n:0digits$}"));
    }
    let combined = format!("{}{}{}", opts.prefix, s, opts.suffix);
    match opts.case {
        CaseMode::Keep => combined,
        CaseMode::Lower => combined.to_lowercase(),
        CaseMode::Upper => combined.to_uppercase(),
    }
}

fn invalid_name(name: &str) -> bool {
    if name.trim().is_empty() || name == "." || name == ".." {
        return true;
    }
    if name
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 0x20)
    {
        return true;
    }
    // Windows reserves the base name regardless of extension (CON.txt too).
    let base = name.split('.').next().unwrap_or(name);
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    )
}

fn keyed(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").to_lowercase()
}

/// 计划：from → to + 冲突。existing 是目录里当前的文件名（小写）。
pub fn plan(
    paths: &[PathBuf],
    opts: &RenameOptions,
    existing: &std::collections::HashSet<String>,
) -> Vec<RenameEntry> {
    let mut out: Vec<RenameEntry> = Vec::with_capacity(paths.len());
    for (i, from) in paths.iter().enumerate() {
        let stem = from
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = from
            .extension()
            .map(|s| format!(".{}", s.to_string_lossy()))
            .unwrap_or_default();
        let new_name = format!("{}{ext}", new_stem(&stem, i, opts));
        let original = from
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut conflict = None;
        if invalid_name(&new_name) {
            conflict = Some(ConflictKind::Invalid);
        } else if new_name == original {
            conflict = Some(ConflictKind::Unchanged);
        } else {
            let same_path = from
                .parent()
                .map(|p| keyed(&p.join(&new_name)) == keyed(from))
                .unwrap_or(false);
            if !same_path && existing.contains(&new_name.to_lowercase()) {
                conflict = Some(ConflictKind::Exists);
            }
        }
        out.push(RenameEntry {
            from: from.clone(),
            to: from.with_file_name(&new_name),
            new_name,
            conflict,
        });
    }
    // 目标重名：大小写不敏感（Windows 语义）。
    let mut seen: HashMap<String, usize> = HashMap::new();
    for entry in out.iter() {
        *seen.entry(keyed(&entry.to)).or_insert(0) += 1;
    }
    for entry in out.iter_mut() {
        if entry.conflict == Some(ConflictKind::Invalid) {
            continue;
        }
        if seen.get(&keyed(&entry.to)).copied().unwrap_or(0) > 1 {
            entry.conflict = Some(ConflictKind::Duplicate);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMove {
    pub from: PathBuf,
    pub to: PathBuf,
}

/// 两阶段计划：先 stage 到临时名，再落到最终名。交换/链式循环都安全。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TwoPhasePlan {
    pub stage: Vec<FileMove>,
    pub finish: Vec<FileMove>,
}

pub fn two_phase(entries: &[RenameEntry], temp_tag: &str) -> TwoPhasePlan {
    let sources: std::collections::HashSet<String> =
        entries.iter().map(|e| keyed(&e.from)).collect();
    let mut plan = TwoPhasePlan::default();
    let mut stage: HashMap<String, PathBuf> = HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        if entry.conflict == Some(ConflictKind::Unchanged) {
            continue;
        }
        let needs_stage = sources.contains(&keyed(&entry.to));
        if needs_stage {
            let temp = entry
                .from
                .with_file_name(format!(".findx-rename-{temp_tag}-{i}.tmp"));
            stage.insert(keyed(&entry.from), temp.clone());
            plan.stage.push(FileMove {
                from: entry.from.clone(),
                to: temp,
            });
        }
    }
    for entry in entries.iter() {
        if entry.conflict == Some(ConflictKind::Unchanged) {
            continue;
        }
        let from = stage
            .get(&keyed(&entry.from))
            .cloned()
            .unwrap_or_else(|| entry.from.clone());
        plan.finish.push(FileMove {
            from,
            to: entry.to.clone(),
        });
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn p(dir: &str, name: &str) -> PathBuf {
        PathBuf::from(dir).join(name)
    }

    fn opts() -> RenameOptions {
        RenameOptions::default()
    }

    #[test]
    fn find_replace_prefix_suffix_counter_case() {
        let mut o = opts();
        o.find = "IMG".into();
        o.replace = "photo".into();
        o.prefix = "trip_".into();
        o.suffix = "_ok".into();
        o.counter = true;
        o.counter_start = 7;
        o.counter_pad = 3;
        o.case = CaseMode::Upper;
        assert_eq!(new_stem("IMG_001", 0, &o), "TRIP_PHOTO_001007_OK");
        assert_eq!(new_stem("IMG_002", 1, &o), "TRIP_PHOTO_002008_OK");
    }

    #[test]
    fn extension_is_preserved_and_conflicts_are_detected() {
        let dir = r"C:\dir";
        let paths = vec![p(dir, "a.txt"), p(dir, "b.txt"), p(dir, "c.txt")];
        let mut o = opts();
        o.find = "txt".into();
        // find on stem only: no change for a/b/c → unchanged, not an error.
        let entries = plan(&paths, &o, &HashSet::new());
        assert!(entries.iter().all(|e| e.conflict == Some(ConflictKind::Unchanged)));

        o.find = "a".into();
        o.replace = "b".into();
        // b.txt is itself a source (unchanged), so a→b collides with it.
        let existing: HashSet<String> = ["b.txt".to_string()].into_iter().collect();
        let entries = plan(&paths, &o, &existing);
        assert_eq!(entries[0].new_name, "b.txt");
        assert_eq!(entries[0].conflict, Some(ConflictKind::Duplicate));
        // A target that merely exists on disk (no source) is `Exists`.
        let existing: HashSet<String> = ["z.txt".to_string()].into_iter().collect();
        let mut o2 = opts();
        o2.find = "a".into();
        o2.replace = "z".into();
        let entries = plan(&paths[..1], &o2, &existing);
        assert_eq!(entries[0].conflict, Some(ConflictKind::Exists));
    }

    #[test]
    fn duplicate_targets_are_conflicts() {
        let mut o = opts();
        o.find = "x1".into();
        o.replace = "x2".into();
        let both = plan(
            &[p(r"C:\d", "x1.txt"), p(r"C:\d", "x2.txt")],
            &o,
            &HashSet::new(),
        );
        assert_eq!(both[0].new_name, "x2.txt");
        assert_eq!(both[0].conflict, Some(ConflictKind::Duplicate));
    }

    #[test]
    fn swap_a_b_is_staged_then_finished() {
        let a = p(r"C:\d", "a.txt");
        let b = p(r"C:\d", "b.txt");
        let entries = vec![
            RenameEntry { from: a.clone(), to: b.clone(), new_name: "b.txt".into(), conflict: None },
            RenameEntry { from: b.clone(), to: a.clone(), new_name: "a.txt".into(), conflict: None },
        ];
        let plan = two_phase(&entries, "t");
        assert_eq!(plan.stage.len(), 2);
        assert_eq!(plan.finish.len(), 2);
        assert_eq!(plan.stage[0].from, a);
        assert_eq!(plan.stage[1].from, b);
        assert_eq!(plan.finish[0].to, b);
        assert_eq!(plan.finish[1].to, a);
        assert_ne!(plan.stage[0].to, plan.finish[0].to);
    }

    #[test]
    fn chain_a_to_b_b_to_c_c_to_a_is_staged() {
        let paths = [p(r"C:\d", "a"), p(r"C:\d", "b"), p(r"C:\d", "c")];
        let entries = vec![
            RenameEntry { from: paths[0].clone(), to: paths[1].clone(), new_name: "b".into(), conflict: None },
            RenameEntry { from: paths[1].clone(), to: paths[2].clone(), new_name: "c".into(), conflict: None },
            RenameEntry { from: paths[2].clone(), to: paths[0].clone(), new_name: "a".into(), conflict: None },
        ];
        let plan = two_phase(&entries, "g");
        assert_eq!(plan.stage.len(), 3);
        assert_eq!(plan.finish.len(), 3);
    }

    #[test]
    fn independent_renames_skip_staging() {
        let entries = vec![RenameEntry {
            from: p(r"C:\d", "a.txt"),
            to: p(r"C:\d", "b.txt"),
            new_name: "b.txt".into(),
            conflict: None,
        }];
        let plan = two_phase(&entries, "x");
        assert!(plan.stage.is_empty());
        assert_eq!(plan.finish.len(), 1);
    }

    #[test]
    fn unchanged_entries_are_skipped() {
        let entries = vec![RenameEntry {
            from: p(r"C:\d", "a.txt"),
            to: p(r"C:\d", "a.txt"),
            new_name: "a.txt".into(),
            conflict: Some(ConflictKind::Unchanged),
        }];
        let plan = two_phase(&entries, "x");
        assert!(plan.stage.is_empty() && plan.finish.is_empty());
    }

    #[test]
    fn invalid_windows_names_are_rejected() {
        let mut o = opts();
        o.prefix = "a:b".into();
        let entries = plan(&[p(r"C:\d", "x.txt")], &o, &HashSet::new());
        assert_eq!(entries[0].conflict, Some(ConflictKind::Invalid));
        o.prefix = String::new();
        o.find = "x".into();
        o.replace = "CON".into();
        let entries = plan(&[p(r"C:\d", "x.txt")], &o, &HashSet::new());
        assert_eq!(entries[0].conflict, Some(ConflictKind::Invalid));
    }
}
