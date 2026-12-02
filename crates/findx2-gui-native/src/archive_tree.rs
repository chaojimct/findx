//! Archive virtual-path tree: turn flat entry paths into one level of children
//! for a directory, with implicit folders (an entry's parents may not exist as
//! explicit directory records) and per-folder counts.
use findx2_archive::ArchiveEntry;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub name: String,
    /// Full archive path (forward slashes, no leading/trailing slash).
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub encrypted: bool,
    /// Direct/recursive entry count for folders (files = 0).
    pub child_count: usize,
    /// Source listing index for real (non-implicit) entries.
    pub index: Option<usize>,
}

/// Normalize an archive path: forward slashes, no leading/trailing slash.
pub fn normalize(path: &str) -> String {
    path.replace('\\', "/").trim_matches('/').to_string()
}

/// Join a directory and a child name.
pub fn join(dir: &str, name: &str) -> String {
    let dir = normalize(dir);
    if dir.is_empty() {
        normalize(name)
    } else {
        format!("{dir}/{}", normalize(name))
    }
}

/// Breadcrumb components for the current directory (`a/b` → ["a", "b"]).
pub fn crumbs(dir: &str) -> Vec<String> {
    normalize(dir)
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Children of `dir` derived from flat entry paths. Order: folders first, then
/// case-insensitive name. Implicit folders (no explicit directory record) are
/// synthesized, so ZIPs that only list file paths still browse correctly.
pub fn children(entries: &[ArchiveEntry], dir: &str) -> Vec<TreeEntry> {
    let dir = normalize(dir);
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let mut out: Vec<TreeEntry> = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        let path = normalize(&entry.path);
        if path.is_empty() || path == dir {
            continue;
        }
        let Some(rest) = path.strip_prefix(&prefix) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let (segment, nested) = match rest.split_once('/') {
            Some((head, tail)) => (head, !tail.is_empty()),
            None => (rest, false),
        };
        if segment.is_empty() {
            continue;
        }
        let child_path = join(&dir, segment);
        let is_dir = nested || entry.is_dir;
        let pos = out.iter().position(|c| c.name == segment);
        match pos {
            Some(i) => {
                let c = &mut out[i];
                if is_dir {
                    c.is_dir = true;
                }
                c.child_count += 1;
                // Prefer the explicit file record's size/encryption when the
                // same name is not a directory (zip dirs rarely carry sizes).
                if !is_dir {
                    c.size = entry.size;
                    c.encrypted = entry.encrypted;
                    c.index = Some(idx);
                }
            }
            None => out.push(TreeEntry {
                name: segment.to_string(),
                path: child_path,
                is_dir,
                size: if is_dir { 0 } else { entry.size },
                encrypted: entry.encrypted,
                child_count: if is_dir { 1 } else { 0 },
                index: if is_dir { None } else { Some(idx) },
            }),
        }
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn e(path: &str, is_dir: bool) -> ArchiveEntry {
        ArchiveEntry {
            path: path.into(),
            name: path.rsplit('/').next().unwrap_or(path).into(),
            is_dir,
            size: 1,
            ..Default::default()
        }
    }

    #[test]
    fn root_lists_files_and_implicit_folders() {
        let entries = vec![
            e("readme.txt", false),
            e("src/main.rs", false),
            e("src/lib.rs", false),
            e("assets/logo.png", false),
            e("src/", true),
        ];
        let root = children(&entries, "");
        assert_eq!(
            root.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["assets", "src", "readme.txt"]
        );
        let src = children(&entries, "src");
        assert_eq!(
            src.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["lib.rs", "main.rs"]
        );
        assert_eq!(root.iter().find(|c| c.name == "src").unwrap().child_count, 3);
    }

    #[test]
    fn explicit_directory_merges_with_implicit_one() {
        let entries = vec![e("docs/", true), e("docs/a.md", false), e("docs/sub/b.md", false)];
        let root = children(&entries, "");
        assert_eq!(root.len(), 1);
        assert!(root[0].is_dir);
        let docs = children(&entries, "docs");
        assert_eq!(
            docs.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["sub", "a.md"]
        );
    }

    #[test]
    fn breadcrumbs_normalize_separators() {
        assert_eq!(crumbs("/a/b/"), vec!["a", "b"]);
        assert!(crumbs("").is_empty());
        assert_eq!(join("a", "b"), "a/b");
        assert_eq!(join("", "b"), "b");
    }
}
