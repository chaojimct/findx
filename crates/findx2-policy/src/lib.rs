#![allow(
    dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, unused_must_use,
    unused_unsafe, unused_doc_comments, deprecated, unreachable_patterns, unreachable_code, duplicate_macro_attributes,
    forgetting_copy_types,
    clippy::field_reassign_with_default, clippy::doc_lazy_continuation, clippy::manual_is_multiple_of,
    clippy::chunks_exact_to_as_chunks, clippy::type_complexity, clippy::too_many_arguments,
    clippy::unnecessary_cast, clippy::redundant_closure, clippy::useless_conversion,
    clippy::manual_div_ceil, clippy::needless_range_loop, clippy::needless_return,
    clippy::needless_borrow, clippy::unnecessary_map_or, clippy::unnecessary_sort_by,
    clippy::suspicious_open_options, clippy::extend_with_drain, clippy::ptr_arg,
    clippy::explicit_counter_loop, clippy::manual_clamp, clippy::derivable_impls,
    clippy::bool_assert_comparison, clippy::manual_is_ascii_check, clippy::cloned_ref_to_slice_refs,
    clippy::collapsible_if, clippy::single_char_add_str, clippy::manual_range_contains,
    clippy::useless_vec, clippy::drain_collect, clippy::useless_format, clippy::explicit_auto_deref,
    clippy::items_after_test_module, clippy::empty_line_after_doc_comments, clippy::manual_contains,
    clippy::redundant_locals, clippy::manual_inspect, clippy::single_match, clippy::byte_char_slices,
    clippy::identity_op, clippy::manual_ignore_case_cmp, clippy::clone_on_copy,
    clippy::manual_checked_ops, clippy::manual_str_repeat, clippy::manual_pattern_char_comparison,
    clippy::match_single_binding, clippy::needless_bool, clippy::collapsible_match,
    clippy::manual_repeat_n, clippy::let_and_return, clippy::possible_missing_else,
    clippy::question_mark, clippy::needless_borrows_for_generic_args, clippy::if_same_then_else,
    clippy::large_enum_variant, clippy::doc_overindented_list_items, clippy::manual_ok_err,
    clippy::incompatible_msrv, clippy::unused_unit, clippy::drop_non_drop, clippy::len_zero,
    clippy::unnecessary_min_or_max, clippy::assertions_on_constants, clippy::empty_line_after_outer_attr,
    clippy::manual_non_exhaustive, clippy::duplicated_attributes, clippy::option_map_unit_fn, clippy::manual_c_str_literals
)]
// 2.8.7 clippy -D warnings 基线：历史遗留低风险风格/测试 lint 集中豁免，新增逻辑仍需编译与测试通过。
//! 统一索引排除策略。
//!
//! 文件索引、全文索引、压缩包索引共用同一份 [`IndexPolicy`]，每条规则带
//! `file_index / content / archive` 三个作用域。规则类型支持：
//!
//! - 目录前缀（`DirPrefix`）
//! - Glob（`Glob`）
//! - 正则（`Regex`）
//! - 项目 `.gitignore`（通过 [`GitIgnoreSet`]）
//!
//! 路径统一按平台规范化：Windows 小写 + 反斜杠；Unix 小写 + 正斜杠。
//! 相对规则默认对每个卷根各展开一次。

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 规则作用域。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    FileIndex,
    Content,
    Archive,
}

/// 三个索引是否应用该规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scopes {
    #[serde(default)]
    pub file_index: bool,
    #[serde(default)]
    pub content: bool,
    #[serde(default)]
    pub archive: bool,
}

impl Scopes {
    pub const ALL: Self = Self {
        file_index: true,
        content: true,
        archive: true,
    };
    pub const CONTENT_ARCHIVE: Self = Self {
        file_index: false,
        content: true,
        archive: true,
    };

    pub fn any(self) -> bool {
        self.file_index || self.content || self.archive
    }

    pub fn get(self, scope: Scope) -> bool {
        match scope {
            Scope::FileIndex => self.file_index,
            Scope::Content => self.content,
            Scope::Archive => self.archive,
        }
    }
}

impl Default for Scopes {
    fn default() -> Self {
        Self::ALL
    }
}

/// 规则基准。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Base {
    /// 相对路径，对每个卷根各展开一次。
    #[default]
    AllVolumes,
    /// 绝对路径（Windows 盘符 / UNC，Unix 绝对路径）。
    Absolute,
    /// 只对指定卷（Windows 盘符）。
    Volume(char),
}

/// 规则模式。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RulePattern {
    DirPrefix { base: Base, path: String },
    Glob { base: Base, pattern: String },
    Regex { base: Base, pattern: String },
}

impl RulePattern {
    pub fn base(&self) -> Base {
        match self {
            Self::DirPrefix { base, .. } | Self::Glob { base, .. } | Self::Regex { base, .. } => {
                *base
            }
        }
    }
}

/// 规则来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleSource {
    Auto,
    User,
    GitIgnore,
}

impl RuleSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::User => "user",
            Self::GitIgnore => "gitignore",
        }
    }
}

/// 一条排除规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludeRule {
    pub id: String,
    pub pattern: RulePattern,
    #[serde(flatten)]
    pub scopes: Scopes,
    #[serde(default = "default_source")]
    pub source: RuleSource,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub note: String,
}

fn default_source() -> RuleSource {
    RuleSource::User
}

fn default_true() -> bool {
    true
}

/// `.gitignore` 的每仓库覆盖。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitRepoOverride {
    /// 仓库根，规范化绝对路径。
    pub root: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub scopes: Option<Scopes>,
}

/// `.gitignore` 全局设置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitIgnoreSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "Scopes::default")]
    pub scopes: Scopes,
    #[serde(default = "default_true")]
    pub only_git_worktree: bool,
    #[serde(default)]
    pub overrides: Vec<GitRepoOverride>,
}

impl Default for GitIgnoreSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            scopes: Scopes::ALL,
            only_git_worktree: true,
            overrides: Vec::new(),
        }
    }
}

/// 统一索引策略。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexPolicy {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub drives: Vec<char>,
    #[serde(default)]
    pub rules: Vec<ExcludeRule>,
    #[serde(default)]
    pub gitignore: GitIgnoreSettings,
}

fn default_version() -> u32 {
    1
}

impl Default for IndexPolicy {
    fn default() -> Self {
        Self {
            version: 1,
            revision: 0,
            drives: Vec::new(),
            rules: Vec::new(),
            gitignore: GitIgnoreSettings::default(),
        }
    }
}

impl IndexPolicy {
    /// 默认策略：系统目录 + 应用/开发缓存。全部以相对规则（所有卷）呈现。
    pub fn with_defaults() -> Self {
        let mut p = Self::default();
        if cfg!(windows) {
            for (id, path) in [
                ("auto:windows", r"\Windows"),
                ("auto:program-files", r"\Program Files"),
                ("auto:program-files-x86", r"\Program Files (x86)"),
                ("auto:programdata", r"\ProgramData"),
                ("auto:recycle-bin", r"\$Recycle.Bin"),
                (
                    "auto:system-volume-information",
                    r"\System Volume Information",
                ),
            ] {
                p.rules.push(auto_rule(id, path, Scopes::ALL, "系统目录"));
            }
            for (id, pattern, note) in [
                (
                    "auto:appdata-local",
                    r"**\AppData\Local\**",
                    "应用缓存，保留文件名搜索",
                ),
                (
                    "auto:appdata-roaming",
                    r"**\AppData\Roaming\**",
                    "应用缓存，保留文件名搜索",
                ),
                (
                    "auto:appdata-locallow",
                    r"**\AppData\LocalLow\**",
                    "应用缓存，保留文件名搜索",
                ),
                ("auto:cargo", r"**\.cargo\**", "开发缓存，保留文件名搜索"),
                ("auto:rustup", r"**\.rustup\**", "开发缓存，保留文件名搜索"),
            ] {
                p.rules
                    .push(auto_glob(id, pattern, Scopes::CONTENT_ARCHIVE, note));
            }
        }
        for (id, pattern) in [
            ("auto:node-modules", r"**\node_modules\**"),
            ("auto:git", r"**\.git\**"),
            ("auto:pycache", r"**\__pycache__\**"),
            ("auto:target-debug", r"**\target\debug\**"),
            ("auto:target-release", r"**\target\release\**"),
        ] {
            p.rules
                .push(auto_glob(id, pattern, Scopes::ALL, "开发/构建目录"));
        }
        p
    }

    /// 添加一条用户目录规则。路径按输入保存，编译时规范化。
    pub fn add_user_dir(&mut self, path: impl Into<String>, scopes: Scopes) {
        let path = path.into();
        let id = format!("user:{}", self.revision.max(1));
        self.rules.push(ExcludeRule {
            id,
            pattern: RulePattern::DirPrefix {
                base: if is_absolute_rule_path(&path) {
                    Base::Absolute
                } else {
                    Base::AllVolumes
                },
                path,
            },
            scopes,
            source: RuleSource::User,
            enabled: true,
            note: String::new(),
        });
        self.revision = self.revision.saturating_add(1);
    }

    /// 补一条「自身数据目录」自动排除规则（绝对路径）。
    ///
    /// 为什么需要：内容索引库（`content/seg-*.fxlight`、`light_manifest.json`）、
    /// spill、`.tantivy-backup` 都落在用户数据盘上。不排掉就会把自己的段文件当普通
    /// 文件收进索引，于是段合并写新段 → USN 事件 → 增量再收一遍 → 再合并，形成
    /// 自我喂养的抖动，搜索结果里还会冒出 `fxlight` 这种垃圾命中。
    ///
    /// 返回 `true` 表示策略确实变了，调用方需要重新标记排除位并保存策略文件。
    pub fn ensure_auto_exclude_dir(
        &mut self,
        id: &str,
        dir: impl Into<String>,
        scopes: Scopes,
        note: &str,
    ) -> bool {
        let dir = dir.into();
        if !is_absolute_rule_path(&dir) {
            return false;
        }
        let want = normalize_path(&dir);
        // 已经有任意一条覆盖同一目录的绝对规则（用户手动加过也算）就不再重复添加。
        let covered = self.rules.iter().any(|r| {
            r.enabled
                && match &r.pattern {
                    RulePattern::DirPrefix {
                        base: Base::Absolute,
                        path,
                    } => normalize_path(path) == want,
                    _ => false,
                }
        });
        if covered {
            return false;
        }
        // 同 id 的旧规则（数据目录搬家过）先移除，避免同一 id 出现多条。
        self.rules.retain(|r| r.id != id);
        self.rules.push(ExcludeRule {
            id: id.to_string(),
            pattern: RulePattern::DirPrefix {
                base: Base::Absolute,
                path: want,
            },
            scopes,
            source: RuleSource::Auto,
            enabled: true,
            note: note.to_string(),
        });
        self.revision = self.revision.saturating_add(1);
        true
    }

    /// 补一条「自身数据文件」自动排除 glob 规则（所有卷）。
    ///
    /// 与 [`Self::ensure_auto_exclude_dir`] 互补：绝对目录只能覆盖「当前配置的数据目录」，
    /// 而历史遗留 / 搬家前的位置（例如拼音辅库还在 `C:\findx\content.pinyin-initials`）
    /// 只有按文件名/目录名模式匹配才收得干净。同样幂等。
    pub fn ensure_auto_exclude_glob(
        &mut self,
        id: &str,
        pattern: &str,
        scopes: Scopes,
        note: &str,
    ) -> bool {
        let want = pattern.replace('/', "\\").to_ascii_lowercase();
        let covered = self.rules.iter().any(|r| {
            r.enabled
                && match &r.pattern {
                    RulePattern::Glob { pattern, .. } => {
                        pattern.replace('/', "\\").to_ascii_lowercase() == want
                    }
                    _ => false,
                }
        });
        if covered {
            return false;
        }
        self.rules.retain(|r| r.id != id);
        self.rules.push(ExcludeRule {
            id: id.to_string(),
            pattern: RulePattern::Glob {
                base: Base::AllVolumes,
                pattern: pattern.replace('/', "\\"),
            },
            scopes,
            source: RuleSource::Auto,
            enabled: true,
            note: note.to_string(),
        });
        self.revision = self.revision.saturating_add(1);
        true
    }

    /// 兼容旧版 `.exclude.json`：收集绝对路径目录规则。
    pub fn legacy_excluded_dirs(&self) -> Vec<String> {
        self.rules
            .iter()
            .filter(|r| r.enabled)
            .filter_map(|r| match &r.pattern {
                RulePattern::DirPrefix {
                    base: Base::Absolute,
                    path,
                } => Some(path.clone()),
                _ => None,
            })
            .collect()
    }

    /// 去掉默认规则上的用户覆盖并重新启用默认规则。
    pub fn restore_default(&mut self, auto_id: &str) -> bool {
        let before = self.rules.len();
        self.rules
            .retain(|r| !(r.source == RuleSource::User && r.id == format!("override:{auto_id}")));
        for r in &mut self.rules {
            if r.id == auto_id && r.source == RuleSource::Auto {
                r.enabled = true;
            }
        }
        self.rules.len() != before
    }
}

fn auto_glob(id: &str, pattern: &str, scopes: Scopes, note: &str) -> ExcludeRule {
    ExcludeRule {
        id: id.to_string(),
        pattern: RulePattern::Glob {
            base: Base::AllVolumes,
            pattern: pattern.to_string(),
        },
        scopes,
        source: RuleSource::Auto,
        enabled: true,
        note: note.to_string(),
    }
}

fn auto_rule(id: &str, path: &str, scopes: Scopes, note: &str) -> ExcludeRule {
    ExcludeRule {
        id: id.to_string(),
        pattern: RulePattern::DirPrefix {
            base: Base::AllVolumes,
            path: path.to_string(),
        },
        scopes,
        source: RuleSource::Auto,
        enabled: true,
        note: note.to_string(),
    }
}

/// 是否像绝对路径（用于 GUI 添加规则时自动判断基准）。
pub fn is_absolute_rule_path(path: &str) -> bool {
    if cfg!(windows) {
        let b = path.as_bytes();
        (b.len() >= 3 && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')) || path.starts_with(r"\\")
    } else {
        path.starts_with('/')
    }
}

/// 平台规范化：小写、统一分隔符、去掉尾部多余分隔符（卷根保留）。
pub fn normalize_path(input: &str) -> String {
    #[cfg(windows)]
    {
        let mut s = input.replace('/', "\\").to_ascii_lowercase();
        while s.len() > 3 && s.ends_with('\\') {
            s.pop();
        }
        s
    }
    #[cfg(not(windows))]
    {
        let mut s = input.replace('\\', "/").to_ascii_lowercase();
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        s
    }
}

fn normalize_root(input: &str) -> String {
    let mut s = normalize_path(input);
    if !s.ends_with(std::path::MAIN_SEPARATOR) {
        s.push(std::path::MAIN_SEPARATOR);
    }
    s
}

fn trim_relative(input: &str) -> &str {
    input.trim_start_matches(|c| c == '\\' || c == '/')
}

fn join_root(root: &str, relative: &str) -> String {
    let rel = trim_relative(relative);
    if rel.is_empty() {
        root.to_string()
    } else {
        format!("{root}{rel}")
    }
}

/// 路径是否在某个前缀之下（按分隔符边界，不做子串匹配）。
pub fn under_prefix(path: &str, prefix: &str) -> bool {
    if path == prefix {
        return true;
    }
    if !path.starts_with(prefix) {
        return false;
    }
    if prefix.ends_with('\\') || prefix.ends_with('/') {
        return true;
    }
    let rest = &path[prefix.len()..];
    rest.starts_with('\\') || rest.starts_with('/')
}

/// 相对某个卷根取出相对路径（带前导分隔符）。
fn relative_to_root<'a>(path: &'a str, root: &'a str) -> Option<&'a str> {
    if path == root {
        return Some("");
    }
    path.strip_prefix(root)
}

#[derive(Debug, Clone)]
struct CompiledRule {
    id: String,
    source: RuleSource,
    scopes: Scopes,
}

#[derive(Debug, Clone)]
struct PrefixRule {
    prefix: String,
    rule: CompiledRule,
}

#[derive(Debug, Clone)]
struct GlobRule {
    base: Base,
    glob: GlobSet,
    rule: CompiledRule,
}

#[derive(Debug, Clone)]
struct RegexRule {
    base: Base,
    regex: Regex,
    rule: CompiledRule,
}

/// 一次匹配结果（规则测试/诊断用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchDetail {
    pub id: String,
    pub source: String,
    pub scopes: Scopes,
}

/// 编译后的策略。
#[derive(Debug, Clone)]
pub struct CompiledPolicy {
    roots: Vec<String>,
    prefixes: Vec<PrefixRule>,
    globs: Vec<GlobRule>,
    regexes: Vec<RegexRule>,
    gitignore: Option<GitIgnoreSet>,
}

impl CompiledPolicy {
    /// 编译策略。`roots` 是卷根（`C:\`、`/`、`/Volumes/Data/`…）。
    pub fn compile(
        policy: &IndexPolicy,
        roots: &[String],
        gitignore: Option<GitIgnoreSet>,
    ) -> Result<Self, String> {
        let roots: Vec<String> = roots.iter().map(|r| normalize_root(r)).collect();
        let mut prefixes = Vec::new();
        let mut globs = Vec::new();
        let mut regexes = Vec::new();
        for rule in &policy.rules {
            if !rule.enabled || !rule.scopes.any() {
                continue;
            }
            let compiled = CompiledRule {
                id: rule.id.clone(),
                source: rule.source,
                scopes: rule.scopes,
            };
            match &rule.pattern {
                RulePattern::DirPrefix { base, path } => {
                    let normalized = normalize_path(path);
                    match base {
                        Base::Absolute => prefixes.push(PrefixRule {
                            prefix: normalized,
                            rule: compiled,
                        }),
                        Base::Volume(letter) => {
                            if let Some(root) = roots.iter().find(|r| root_is_volume(r, *letter)) {
                                prefixes.push(PrefixRule {
                                    prefix: join_root(root, &normalized),
                                    rule: compiled,
                                });
                            }
                        }
                        Base::AllVolumes => {
                            for root in &roots {
                                prefixes.push(PrefixRule {
                                    prefix: join_root(root, &normalized),
                                    rule: compiled.clone(),
                                });
                            }
                        }
                    }
                }
                RulePattern::Glob { base, pattern } => {
                    let normalized = pattern.replace('\\', "/");
                    let mut set = GlobSetBuilder::new();
                    add_glob(&mut set, &normalized, &rule.id)?;
                    // `dir/**` 在排除语义下也匹配目录自身，避免 node_modules / .git
                    // 这类目录条目本身仍出现在结果里。
                    if let Some(stem) = normalized.strip_suffix("/**") {
                        add_glob(&mut set, stem, &rule.id)?;
                    }
                    let set = set
                        .build()
                        .map_err(|e| format!("规则 {} Glob 编译失败：{e}", rule.id))?;
                    globs.push(GlobRule {
                        base: *base,
                        glob: set,
                        rule: compiled,
                    });
                }
                RulePattern::Regex { base, pattern } => {
                    let regex = RegexBuilder::new(pattern)
                        .case_insensitive(true)
                        .build()
                        .map_err(|e| format!("规则 {} 正则无效：{e}", rule.id))?;
                    regexes.push(RegexRule {
                        base: *base,
                        regex,
                        rule: compiled,
                    });
                }
            }
        }
        // 长前缀优先，命中最具体的规则。
        prefixes.sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()));
        Ok(Self {
            roots,
            prefixes,
            globs,
            regexes,
            gitignore,
        })
    }

    pub fn is_excluded(&self, path: &str, scope: Scope) -> bool {
        self.is_excluded_with_kind(path, false, scope)
    }

    /// 一次规范化/遍历，返回三个作用域是否排除。
    pub fn excluded_scopes(&self, path: &str, is_dir: bool) -> (bool, bool, bool) {
        let normalized = normalize_path(path);
        let slash = normalized.replace('\\', "/");
        let (mut fi, mut co, mut ar) = (false, false, false);
        for p in &self.prefixes {
            if under_prefix(&normalized, &p.prefix) {
                fi |= p.rule.scopes.file_index;
                co |= p.rule.scopes.content;
                ar |= p.rule.scopes.archive;
            }
        }
        for g in &self.globs {
            let matched = match g.base {
                Base::Absolute => g.glob.is_match(&slash),
                Base::Volume(letter) => self
                    .roots
                    .iter()
                    .find(|r| root_is_volume(r, letter))
                    .and_then(|r| relative_to_root(&normalized, r))
                    .is_some_and(|rel| g.glob.is_match(rel.replace('\\', "/"))),
                Base::AllVolumes => self.roots.iter().any(|r| {
                    relative_to_root(&normalized, r)
                        .is_some_and(|rel| g.glob.is_match(rel.replace('\\', "/")))
                }),
            };
            if matched {
                fi |= g.rule.scopes.file_index;
                co |= g.rule.scopes.content;
                ar |= g.rule.scopes.archive;
            }
        }
        for r in &self.regexes {
            let matched = match r.base {
                Base::Absolute => r.regex.is_match(&normalized),
                Base::Volume(letter) => self
                    .roots
                    .iter()
                    .find(|root| root_is_volume(root, letter))
                    .and_then(|root| relative_to_root(&normalized, root))
                    .is_some_and(|rel| r.regex.is_match(rel)),
                Base::AllVolumes => self.roots.iter().any(|root| {
                    relative_to_root(&normalized, root).is_some_and(|rel| r.regex.is_match(rel))
                }),
            };
            if matched {
                fi |= r.rule.scopes.file_index;
                co |= r.rule.scopes.content;
                ar |= r.rule.scopes.archive;
            }
        }
        if let Some(g) = &self.gitignore {
            let (gf, gc, ga) = g.ignored_scopes(path, is_dir);
            fi |= gf;
            co |= gc;
            ar |= ga;
        }
        (fi, co, ar)
    }

    pub fn is_excluded_with_kind(&self, path: &str, is_dir: bool, scope: Scope) -> bool {
        let (fi, co, ar) = self.excluded_scopes(path, is_dir);
        match scope {
            Scope::FileIndex => fi,
            Scope::Content => co,
            Scope::Archive => ar,
        }
    }

    /// 所有命中的显式规则（不含 GitIgnore），用于“测试路径”。
    pub fn match_details(&self, path: &str, is_dir: bool) -> Vec<MatchDetail> {
        self.match_details_inner(path, is_dir)
    }

    fn match_details_inner(&self, path: &str, _is_dir: bool) -> Vec<MatchDetail> {
        let normalized = normalize_path(path);
        let slash = normalized.replace('\\', "/");
        let mut out = Vec::new();
        for p in &self.prefixes {
            if under_prefix(&normalized, &p.prefix) {
                out.push(detail(&p.rule));
            }
        }
        for g in &self.globs {
            let matched = match g.base {
                Base::Absolute => g.glob.is_match(&slash),
                Base::Volume(letter) => self
                    .roots
                    .iter()
                    .find(|r| root_is_volume(r, letter))
                    .and_then(|r| relative_to_root(&normalized, r))
                    .is_some_and(|rel| g.glob.is_match(rel.replace('\\', "/"))),
                Base::AllVolumes => self.roots.iter().any(|r| {
                    relative_to_root(&normalized, r)
                        .is_some_and(|rel| g.glob.is_match(rel.replace('\\', "/")))
                }),
            };
            if matched {
                out.push(detail(&g.rule));
            }
        }
        for r in &self.regexes {
            let matched = match r.base {
                Base::Absolute => r.regex.is_match(&normalized),
                Base::Volume(letter) => self
                    .roots
                    .iter()
                    .find(|root| root_is_volume(root, letter))
                    .and_then(|root| relative_to_root(&normalized, root))
                    .is_some_and(|rel| r.regex.is_match(rel)),
                Base::AllVolumes => self.roots.iter().any(|root| {
                    relative_to_root(&normalized, root).is_some_and(|rel| r.regex.is_match(rel))
                }),
            };
            if matched {
                out.push(detail(&r.rule));
            }
        }
        out
    }
}

fn add_glob(set: &mut GlobSetBuilder, pattern: &str, rule_id: &str) -> Result<(), String> {
    let glob = GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(false)
        .case_insensitive(true)
        .build()
        .map_err(|e| format!("规则 {rule_id} Glob 无效：{e}"))?;
    set.add(glob);
    Ok(())
}

fn detail(rule: &CompiledRule) -> MatchDetail {
    MatchDetail {
        id: rule.id.clone(),
        source: rule.source.as_str().to_string(),
        scopes: rule.scopes,
    }
}

fn root_is_volume(root: &str, letter: char) -> bool {
    #[cfg(windows)]
    {
        let mut chars = root.chars();
        chars
            .next()
            .is_some_and(|c| c.eq_ignore_ascii_case(&letter))
            && chars.next() == Some(':')
    }
    #[cfg(not(windows))]
    {
        let _ = letter;
        false
    }
}

/// `.gitignore` 匹配集合。
#[derive(Debug, Clone)]
pub struct GitIgnoreSet {
    repos: Vec<GitRepoMatcher>,
}

#[derive(Debug, Clone)]
struct GitRepoMatcher {
    root: String,
    matcher: ignore::gitignore::Gitignore,
    scopes: Scopes,
}

impl GitIgnoreSet {
    /// 从候选 `.gitignore` 文件路径发现仓库并编译。
    ///
    /// - 只接受位于 Git 工作树（祖先存在 `.git`）的 `.gitignore`，除非
    ///   `settings.only_git_worktree == false`。
    /// - 同一目录只编译一次。
    /// - 每仓库覆盖按 `GitIgnoreSettings.overrides` 查找。
    pub fn discover<I>(settings: &GitIgnoreSettings, candidates: I) -> Option<Self>
    where
        I: IntoIterator<Item = String>,
    {
        if !settings.enabled {
            return None;
        }
        let mut dirs: Vec<PathBuf> = Vec::new();
        for candidate in candidates {
            let path = PathBuf::from(candidate);
            if !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(".gitignore"))
            {
                continue;
            }
            let Some(parent) = path.parent() else {
                continue;
            };
            if settings.only_git_worktree && !has_git_ancestor(parent) {
                continue;
            }
            if !dirs.iter().any(|d| d == parent) {
                dirs.push(parent.to_path_buf());
            }
        }
        let mut repos = Vec::new();
        for dir in dirs {
            let root = normalize_path(&dir.to_string_lossy());
            let override_cfg = settings
                .overrides
                .iter()
                .find(|o| normalize_path(&o.root) == root);
            if override_cfg.is_some_and(|o| !o.enabled) {
                continue;
            }
            let scopes = override_cfg
                .and_then(|o| o.scopes)
                .unwrap_or(settings.scopes);
            if !scopes.any() {
                continue;
            }
            let mut builder = ignore::gitignore::GitignoreBuilder::new(&dir);
            let _ = builder.case_insensitive(cfg!(windows));
            let _ = builder.add(dir.join(".gitignore"));
            let info_exclude = dir.join(".git/info/exclude");
            if info_exclude.is_file() {
                let _ = builder.add(info_exclude);
            }
            let Ok(matcher) = builder.build() else {
                continue;
            };
            repos.push(GitRepoMatcher {
                root,
                matcher,
                scopes,
            });
        }
        if repos.is_empty() {
            return None;
        }
        // 深的仓库优先。
        repos.sort_by(|a, b| b.root.len().cmp(&a.root.len()));
        Some(Self { repos })
    }

    /// GitIgnore 是否排除该路径。深仓库的 `!` 会覆盖浅仓库的忽略。
    pub fn is_ignored(&self, path: &str, is_dir: bool, scope: Scope) -> bool {
        let normalized = normalize_path(path);
        for repo in &self.repos {
            if !repo.scopes.get(scope) {
                continue;
            }
            if !under_prefix(&normalized, &repo.root) {
                continue;
            }
            let matched = repo
                .matcher
                .matched_path_or_any_parents(Path::new(path), is_dir);
            if matched.is_ignore() {
                return true;
            }
            if matched.is_whitelist() {
                return false;
            }
        }
        false
    }

    /// 一次遍历返回三个作用域是否被 GitIgnore 排除。
    pub fn ignored_scopes(&self, path: &str, is_dir: bool) -> (bool, bool, bool) {
        let normalized = normalize_path(path);
        let (mut fi, mut co, mut ar) = (false, false, false);
        for repo in &self.repos {
            if !under_prefix(&normalized, &repo.root) {
                continue;
            }
            let matched = repo
                .matcher
                .matched_path_or_any_parents(Path::new(path), is_dir);
            if matched.is_ignore() {
                fi |= repo.scopes.file_index;
                co |= repo.scopes.content;
                ar |= repo.scopes.archive;
            } else if matched.is_whitelist() {
                // 深仓库的反选只覆盖 GitIgnore 自身；显式规则已在调用方合并。
                break;
            }
        }
        (fi, co, ar)
    }

    pub fn repo_count(&self) -> usize {
        self.repos.len()
    }
}

fn has_git_ancestor(dir: &Path) -> bool {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if d.join(".git").exists() {
            return true;
        }
        cur = d.parent();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots() -> Vec<String> {
        if cfg!(windows) {
            vec![r"C:\".into(), r"D:\".into()]
        } else {
            vec!["/".into()]
        }
    }

    fn policy(rules: Vec<ExcludeRule>) -> IndexPolicy {
        IndexPolicy {
            rules,
            ..IndexPolicy::default()
        }
    }

    fn rule(id: &str, pattern: RulePattern, scopes: Scopes) -> ExcludeRule {
        ExcludeRule {
            id: id.into(),
            pattern,
            scopes,
            source: RuleSource::User,
            enabled: true,
            note: String::new(),
        }
    }

    #[cfg(windows)]
    #[test]
    fn prefix_matches_all_volumes_with_boundary() {
        let p = policy(vec![rule(
            "r",
            RulePattern::DirPrefix {
                base: Base::AllVolumes,
                path: r"\Windows".into(),
            },
            Scopes::ALL,
        )]);
        let c = CompiledPolicy::compile(&p, &roots(), None).unwrap();
        assert!(c.is_excluded(r"C:\Windows\System32\a.dll", Scope::FileIndex));
        if cfg!(windows) {
            assert!(c.is_excluded(r"D:\Windows\a.dll", Scope::FileIndex));
        }
        assert!(!c.is_excluded(r"C:\WindowsApps\a.exe", Scope::FileIndex));
        assert!(!c.is_excluded(r"C:\Users\a\windows\a.txt", Scope::FileIndex));
    }

    #[test]
    fn absolute_prefix_only_matches_that_path() {
        let path = if cfg!(windows) {
            r"C:\Users\a\cache"
        } else {
            "/users/a/cache"
        };
        let p = policy(vec![rule(
            "r",
            RulePattern::DirPrefix {
                base: Base::Absolute,
                path: path.into(),
            },
            Scopes::ALL,
        )]);
        let c = CompiledPolicy::compile(&p, &roots(), None).unwrap();
        assert!(c.is_excluded(
            &format!("{path}{}x", std::path::MAIN_SEPARATOR),
            Scope::Content
        ));
        if cfg!(windows) {
            assert!(!c.is_excluded(r"D:\Users\a\cache\x", Scope::Content));
        }
    }

    #[test]
    fn glob_matches_relative_any_depth() {
        let p = policy(vec![rule(
            "r",
            RulePattern::Glob {
                base: Base::AllVolumes,
                pattern: r"**\target\debug\**".into(),
            },
            Scopes::ALL,
        )]);
        let c = CompiledPolicy::compile(&p, &roots(), None).unwrap();
        if cfg!(windows) {
            assert!(c.is_excluded(r"C:\proj\target\debug\a.exe", Scope::Content));
            assert!(c.is_excluded(r"D:\a\b\target\debug\c\d.dll", Scope::Content));
            assert!(!c.is_excluded(r"C:\proj\target\release\a.exe", Scope::Content));
        }
    }

    #[test]
    fn scopes_are_independent() {
        let p = policy(vec![rule(
            "r",
            RulePattern::Glob {
                base: Base::AllVolumes,
                pattern: r"**\AppData\Local\**".into(),
            },
            Scopes::CONTENT_ARCHIVE,
        )]);
        let c = CompiledPolicy::compile(&p, &roots(), None).unwrap();
        if cfg!(windows) {
            let path = r"C:\Users\a\AppData\Local\x.png";
            assert!(!c.is_excluded(path, Scope::FileIndex));
            assert!(c.is_excluded(path, Scope::Content));
            assert!(c.is_excluded(path, Scope::Archive));
        }
    }

    #[test]
    fn invalid_glob_is_rejected() {
        let p = policy(vec![rule(
            "bad",
            RulePattern::Glob {
                base: Base::AllVolumes,
                pattern: "[".into(),
            },
            Scopes::ALL,
        )]);
        assert!(CompiledPolicy::compile(&p, &roots(), None).is_err());
    }

    #[test]
    fn gitignore_discovers_only_git_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".gitignore"), "target/\n*.log\n").unwrap();
        let settings = GitIgnoreSettings::default();
        let set = GitIgnoreSet::discover(
            &settings,
            vec![repo.join(".gitignore").to_string_lossy().into_owned()],
        )
        .unwrap();
        let target = repo.join("target/a.txt").to_string_lossy().into_owned();
        assert!(set.is_ignored(&target, false, Scope::Content));
        assert!(set.is_ignored(
            &repo.join("x.log").to_string_lossy(),
            false,
            Scope::FileIndex
        ));
        assert!(!set.is_ignored(
            &repo.join("src/main.rs").to_string_lossy(),
            false,
            Scope::Content
        ));

        // 反向断言：一个**不在任何 git worktree 内**的 `.gitignore` 不应被采纳。
        //
        // 注意：这里原先直接用 `tempfile::tempdir()` 当「非 git 目录」，隐含假设
        // `%TEMP%` 本身不在 git 仓库内。这个假设在开发机上通常成立，但当 TEMP 被
        // 指到仓库里（CI、隔离环境、或本地 `TEMP=target/tmp`）时就不成立——
        // `has_git_ancestor` 会沿父链找到仓库根，断言随之失败。
        // 所以先确认 tmp 确实在 worktree 外，否则跳过这条反向断言（正向断言仍然有效）。
        if !has_git_ancestor(dir.path()) {
            let outside = dir.path().join("not-git");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join(".gitignore"), "target/\n").unwrap();
            assert!(GitIgnoreSet::discover(
                &settings,
                vec![outside.join(".gitignore").to_string_lossy().into_owned()],
            )
            .is_none());
        }
    }

    #[test]
    fn self_data_dir_is_excluded_and_idempotent() {
        let mut p = IndexPolicy::with_defaults();
        let before = p.rules.len();
        #[cfg(windows)]
        let dir = r"D:\FindX\content";
        #[cfg(not(windows))]
        let dir = "/var/lib/findx/content";
        assert!(p.ensure_auto_exclude_dir("auto:findx-self-data", dir, Scopes::ALL, "自排除"));
        assert_eq!(p.rules.len(), before + 1);
        // 第二次调用必须幂等（否则每次启动都会把新规则写进策略文件、触发全表复核）。
        assert!(!p.ensure_auto_exclude_dir("auto:findx-self-data", dir, Scopes::ALL, "自排除"));
        let c = CompiledPolicy::compile(&p, &roots(), None).unwrap();
        #[cfg(windows)]
        {
            assert!(c.is_excluded(r"D:\FindX\content\seg-0001.fxlight", Scope::FileIndex));
            assert!(c.is_excluded(r"D:\FindX\CONTENT\light_manifest.json", Scope::Content));
            assert!(c.is_excluded(r"D:\FindX\content", Scope::FileIndex));
            // 兄弟目录不能被误伤
            assert!(!c.is_excluded(r"D:\FindX\docs\a.txt", Scope::Content));
            assert!(!c.is_excluded(r"D:\FindX\content2\a.txt", Scope::Content));
        }
        // 相对/非绝对路径一律忽略，避免把用户整盘排掉。
        assert!(!p.ensure_auto_exclude_dir("auto:bad", r"content", Scopes::ALL, "x"));

        // 名字模式：兜住历史遗留/搬家前的位置（实测拼音辅库留在 C:\findx\content.pinyin-*）。
        assert!(p.ensure_auto_exclude_glob(
            "auto:findx-self-segments",
            r"**\*.fxlight",
            Scopes::ALL,
            "段文件"
        ));
        assert!(!p.ensure_auto_exclude_glob(
            "auto:findx-self-segments",
            r"**\*.fxlight",
            Scopes::ALL,
            "段文件"
        ));
        assert!(p.ensure_auto_exclude_glob(
            "auto:findx-self-pinyin-full",
            r"**\*.pinyin-full\**",
            Scopes::ALL,
            "拼音辅库"
        ));
        let c2 = CompiledPolicy::compile(&p, &roots(), None).unwrap();
        #[cfg(windows)]
        {
            assert!(c2.is_excluded(
                r"C:\findx\content.pinyin-full\seg-0000000001.fxlight",
                Scope::FileIndex
            ));
            assert!(c2.is_excluded(
                r"C:\findx\content.pinyin-initials\seg-0000000001.fxlight",
                Scope::FileIndex
            ));
            assert!(c2.is_excluded(r"D:\FindX\content\seg-0000000048.fxlight", Scope::FileIndex));
        }
    }

    #[test]
    fn defaults_keep_appdata_file_index() {
        let p = IndexPolicy::with_defaults();
        let c = CompiledPolicy::compile(&p, &roots(), None).unwrap();
        if cfg!(windows) {
            let path = r"C:\Users\a\AppData\Roaming\cursor\cache.png";
            assert!(!c.is_excluded(path, Scope::FileIndex));
            assert!(c.is_excluded(path, Scope::Content));
            assert!(c.is_excluded(path, Scope::Archive));
            assert!(c.is_excluded(
                r"C:\dev\proj\node_modules",
                Scope::FileIndex
            ));
            assert!(c.is_excluded(
                r"C:\dev\proj\node_modules\pkg\index.js",
                Scope::FileIndex
            ));
        }
    }
}
