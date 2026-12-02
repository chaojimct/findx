//! Cross-folder staging list ("Shelf"): collect entries from many folders,
//! then copy/move/delete them together. Pure list logic so ordering and
//! de-duplication are unit tested; file operations stay in the window layer.
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone)]
pub struct Shelf {
    items: Vec<PathBuf>,
}

impl Shelf {
    pub fn items(&self) -> &[PathBuf] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Add paths in order, de-duplicated case-insensitively (Windows rule).
    /// Returns how many new entries were actually added.
    pub fn add(&mut self, paths: impl IntoIterator<Item = PathBuf>) -> usize {
        let mut added = 0;
        for path in paths {
            let key = crate::file_transfer::path_key(&path);
            if self
                .items
                .iter()
                .any(|p| crate::file_transfer::path_key(p) == key)
            {
                continue;
            }
            self.items.push(path);
            added += 1;
        }
        added
    }

    pub fn remove(&mut self, path: &Path) -> bool {
        let key = crate::file_transfer::path_key(path);
        let before = self.items.len();
        self.items.retain(|p| crate::file_transfer::path_key(p) != key);
        self.items.len() != before
    }

    /// Drop items that no longer exist (after a move/delete) and return them.
    pub fn prune_missing(&mut self) -> Vec<PathBuf> {
        let mut removed = Vec::new();
        self.items.retain(|p| {
            if p.exists() {
                true
            } else {
                removed.push(p.clone());
                false
            }
        });
        removed
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn add_dedups_case_insensitively_and_keeps_order() {
        let mut shelf = Shelf::default();
        assert_eq!(
            shelf.add([
                PathBuf::from(r"C:\A\one.txt"),
                PathBuf::from(r"c:\a\ONE.txt"),
                PathBuf::from(r"C:\B\two.txt"),
            ]),
            2
        );
        assert_eq!(shelf.len(), 2);
        assert_eq!(shelf.items()[0], PathBuf::from(r"C:\A\one.txt"));
        assert_eq!(shelf.items()[1], PathBuf::from(r"C:\B\two.txt"));
    }

    #[test]
    fn remove_and_clear() {
        let mut shelf = Shelf::default();
        shelf.add([PathBuf::from(r"C:\A\one.txt")]);
        assert!(shelf.remove(Path::new(r"c:\a\ONE.TXT")));
        assert!(shelf.is_empty());
        shelf.add([PathBuf::from(r"C:\A\x"), PathBuf::from(r"C:\A\y")]);
        shelf.clear();
        assert!(shelf.is_empty());
    }

    #[test]
    fn prune_reports_paths_that_vanished() {
        let mut shelf = Shelf::default();
        let dir = std::env::temp_dir();
        let keep = dir.join(format!("findx-shelf-{}.tmp", std::process::id()));
        std::fs::write(&keep, b"x").unwrap();
        shelf.add([keep.clone(), dir.join("findx-shelf-definitely-missing.tmp")]);
        let removed = shelf.prune_missing();
        assert_eq!(removed.len(), 1);
        assert_eq!(shelf.len(), 1);
        assert_eq!(shelf.items()[0], keep);
        let _ = std::fs::remove_file(keep);
    }
}
