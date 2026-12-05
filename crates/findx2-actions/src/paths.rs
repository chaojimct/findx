//! 路径规范化：整个能力层共用的「同一个文件」判定口径。
//!
//! ## 为什么要统一
//!
//! 同一个文件在 Windows 上可能有多种写法：
//! - `C:\Foo\Bar.txt`
//! - `c:/foo/bar.txt`
//! - `\\?\C:\Foo\Bar.txt`（verbatim 前缀）
//! - `\\?\UNC\server\share\x` vs `\\server\share\x`
//!
//! 如果用字符串直接比较，就会出现「同一个文件被判成两个」——
//! 在整理计划里表现为重复处理，在标签里表现为标签「丢了」。
//!
//! 所以所有需要「按路径判等」的地方（计划去重、标签键、剪贴板淡出）**必须**
//! 用这里的同一个函数。抽到能力层后，GUI 与 MCP 不可能再各写一份而漂移。

use std::path::Path;

/// 规范化路径为可比较的键。
///
/// 规则（与 GUI 原有 `file_transfer::path_key` 完全一致，保证行为不变）：
/// 1. 剥掉 verbatim 前缀 `\\?\`（UNC 形式转回 `\\server\share`）；
/// 2. 正斜杠统一成反斜杠；
/// 3. 去掉结尾多余的反斜杠（但保留根 `C:\` 的语义——见下）；
/// 4. 全部小写（NTFS 默认大小写不敏感）。
///
/// **注意**：`C:\` 会被规范成 `c:`（结尾反斜杠被去掉）。
/// 这是原有行为，调用方若需要区分根目录请自行判断。
pub fn path_key(path: &Path) -> String {
    let s = path.to_string_lossy();
    let s = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
    };
    s.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// 同 [`path_key`]，但直接接受字符串。
pub fn path_key_str(path: &str) -> String {
    path_key(Path::new(path))
}

/// 两个路径是否指向同一位置（按 [`path_key`] 口径）。
pub fn same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

/// 把路径转成展示用形式：剥 verbatim 前缀、反斜杠统一，但**保留大小写**。
///
/// 用于给用户/AI 看的输出——小写路径看起来像 bug。
pub fn display_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
    }
    .replace('/', "\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_case_and_separators() {
        assert_eq!(path_key_str(r"C:\Users\A\B.TXT"), r"c:\users\a\b.txt");
        assert_eq!(path_key_str("C:/Users/A/B.txt"), r"c:\users\a\b.txt");
    }

    #[test]
    fn strips_verbatim_prefix() {
        assert_eq!(path_key_str(r"\\?\C:\x\y.txt"), r"c:\x\y.txt");
    }

    #[test]
    fn converts_verbatim_unc_to_plain_unc() {
        assert_eq!(
            path_key_str(r"\\?\UNC\server\share\file.txt"),
            r"\\server\share\file.txt"
        );
    }

    #[test]
    fn trailing_separator_is_ignored() {
        // 目录带不带尾斜杠必须判等，否则整理计划会把同一目录当成两个。
        assert_eq!(path_key_str(r"C:\Foo\"), path_key_str(r"C:\Foo"));
        assert_eq!(path_key_str(r"C:\Foo\\"), path_key_str(r"C:\Foo"));
    }

    #[test]
    fn different_paths_are_not_equal() {
        assert!(!same_path(Path::new(r"C:\a"), Path::new(r"C:\b")));
        assert!(same_path(Path::new(r"C:\A"), Path::new(r"c:\a")));
    }

    #[test]
    fn display_path_preserves_case_but_strips_verbatim() {
        assert_eq!(display_path(Path::new(r"\\?\C:\Users\A\B.txt")), r"C:\Users\A\B.txt");
        assert_eq!(display_path(Path::new("C:/Users/A/B.txt")), r"C:\Users\A\B.txt");
    }
}
