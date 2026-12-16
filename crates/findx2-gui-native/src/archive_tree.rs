//! Archive virtual-path tree: turn flat entry paths into one level of children
//! for a directory, with implicit folders (an entry's parents may not exist as
//! explicit directory records) and per-folder counts.
use findx2_archive::ArchiveEntry;
use findx2_ipc::SearchHitDto;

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

/// 合成显示路径：`a.zip` + `dir/sub` → `C:\dl\a.zip\dir\sub`（空 inner 返回压缩包本身）。
pub fn display_in_archive(archive_display: &str, inner: &str) -> String {
    let base = archive_display.trim_end_matches(['\\', '/']);
    let inner = normalize(inner);
    if inner.is_empty() {
        base.to_string()
    } else {
        format!("{base}\\{}", inner.replace('/', "\\"))
    }
}

/// 从合成路径反推归档内路径：`C:\dl\a.zip\dir\sub` → `dir/sub`。
/// 前缀匹配不区分大小写（Windows 盘符/目录大小写不敏感）；不属于该归档返回 None。
pub fn inner_from_display(archive_display: &str, synthetic: &str) -> Option<String> {
    let base = archive_display
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\");
    let syn = synthetic.trim_end_matches(['\\', '/']).replace('/', "\\");
    if syn.len() < base.len() || !syn[..base.len()].eq_ignore_ascii_case(&base) {
        return None;
    }
    let rest = syn[base.len()..].trim_start_matches('\\');
    if rest.is_empty() {
        Some(String::new())
    } else {
        Some(rest.replace('\\', "/"))
    }
}

/// 把归档某目录下的子项转成目录页行（合成路径 `archive_display\dir\file`）：
/// 目录 size=0（与文件系统目录一致，不参与大小比较），文件带 size 与 mtime。
pub fn rows_for_dir(
    archive_display: &str,
    listing: &findx2_archive::ArchiveListing,
    inner: &str,
) -> Vec<SearchHitDto> {
    children(&listing.entries, inner)
        .into_iter()
        .map(|c| {
            let mtime = if c.is_dir {
                0
            } else {
                c.index
                    .and_then(|i| listing.entries.get(i))
                    .map(|e| e.mtime)
                    .unwrap_or(0)
            };
            SearchHitDto {
                name: c.name,
                path: display_in_archive(archive_display, &c.path),
                size: if c.is_dir { 0 } else { c.size },
                mtime,
                is_directory: c.is_dir,
                ..Default::default()
            }
        })
        .collect()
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

    #[test]
    fn display_paths_roundtrip_inside_archive() {
        let base = r"C:\dl\a.zip";
        assert_eq!(display_in_archive(base, ""), base);
        assert_eq!(
            display_in_archive(base, "dir/sub"),
            r"C:\dl\a.zip\dir\sub"
        );
        assert_eq!(
            inner_from_display(base, r"c:\DL\A.ZIP\dir\sub").as_deref(),
            Some("dir/sub")
        );
        assert_eq!(
            inner_from_display(base, r"C:\dl\a.zip").as_deref(),
            Some("")
        );
        assert_eq!(inner_from_display(base, r"C:\dl\b.zip\x"), None);
        assert_eq!(inner_from_display(base, r"D:\dl\a.zip"), None);
    }

    #[test]
    fn rows_for_dir_builds_synthetic_hits_with_entry_meta() {
        let mut f = e("dir/file.txt", false);
        f.size = 42;
        f.mtime = 1234;
        let mut d = e("dir/", true);
        d.encrypted = false;
        let listing = findx2_archive::ArchiveListing {
            format: "ZIP".into(),
            entries: vec![d, f],
            total_entries: 2,
            ..Default::default()
        };
        let root = rows_for_dir(r"C:\dl\a.zip", &listing, "");
        assert_eq!(root.len(), 1);
        assert!(root[0].is_directory);
        assert_eq!(root[0].name, "dir");
        assert_eq!(root[0].path, r"C:\dl\a.zip\dir");
        assert_eq!(root[0].size, 0);
        let rows = rows_for_dir(r"C:\dl\a.zip", &listing, "dir");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "file.txt");
        assert_eq!(rows[0].path, r"C:\dl\a.zip\dir\file.txt");
        assert_eq!(rows[0].size, 42);
        assert_eq!(rows[0].mtime, 1234);
        assert!(!rows[0].is_directory);
    }
}
