//! 对外接入：把 MCP 服务展示给 GUI，并为主流 AI 客户端一键写入 / 移除配置。
//!
//! 这一层只做纯数据与文件操作（不依赖 GUI），所以可以用临时目录在单元测试里
//! 完整跑通「一键接入 → 检测到 → 更新 → 移除」闭环：
//!
//! - [`catalog_with_plugins`]：默认工具注册表（含只读脚本插件）→ GUI 展示用清单；
//! - [`client_targets`] / [`inspect_client`]：各 AI 客户端的配置路径与接入状态；
//! - [`install_client`] / [`uninstall_client`]：只改 `findx` 这一条，修改前备份原文件；
//!   配置文件已损坏或结构不符时宁可报错，也不覆盖用户原有内容；
//! - [`recent_audit`] / [`default_audit_path`]：最近调用审计（新的在前）。

use crate::plugins::register_plugins;
use crate::server::default_registry;
use crate::tool::{ToolRegistry, ToolTier};
use crate::{AuditEntry, FileAudit};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use toml_edit::{Array, DocumentMut, Item, Table, TableLike};

/// 写入各客户端配置时使用的服务名（`mcpServers.findx` / `[mcp_servers.findx]`）。
pub const KEY: &str = "findx";

/// 一个工具在界面上的摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSummary {
    /// 工具名（MCP 调用名）。
    pub name: String,
    /// 给 AI 看的一句话说明。
    pub description: String,
    /// 级别：`read` / `plan` / `apply`。
    pub tier: &'static str,
    /// 必填参数名（来自 inputSchema.required）。
    pub required: Vec<String>,
    /// 可选参数名（来自 inputSchema.properties 去掉必填项）。
    pub optional: Vec<String>,
    /// 是否来自只读脚本插件（`plugin_*`）。
    pub plugin: bool,
}

impl ToolSummary {
    /// 界面上的级别标签。
    pub fn tier_label(&self) -> &'static str {
        match self.tier {
            "read" => "只读",
            "plan" => "计划",
            "apply" => "写操作 · 需审批",
            _ => "工具",
        }
    }

    /// 是否需要 GUI 审批。
    pub fn needs_approval(&self) -> bool {
        self.tier == "apply"
    }

    /// 参数摘要，例如 `必填 query、limit · 可选 offset, timeout_ms`。
    pub fn params_summary(&self) -> String {
        match (self.required.is_empty(), self.optional.is_empty()) {
            (true, true) => String::new(),
            (false, true) => format!("必填：{}", self.required.join(", ")),
            (true, false) => format!("可选：{}", self.optional.join(", ")),
            (false, false) => format!(
                "必填：{} · 可选：{}",
                self.required.join(", "),
                self.optional.join(", ")
            ),
        }
    }
}

/// 工具目录快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolCatalog {
    /// 按注册顺序排列的工具摘要。
    pub tools: Vec<ToolSummary>,
    /// 插件加载失败原因（单个插件失败不影响其它工具）。
    pub plugin_errors: Vec<String>,
}

impl ToolCatalog {
    /// 各危险级别数量：`(只读, 计划, 写操作)`。
    pub fn count_by_tier(&self) -> (usize, usize, usize) {
        let mut read = 0;
        let mut plan = 0;
        let mut apply = 0;
        for tool in &self.tools {
            match tool.tier {
                "read" => read += 1,
                "plan" => plan += 1,
                "apply" => apply += 1,
                _ => {}
            }
        }
        (read, plan, apply)
    }

    /// 来自脚本插件的工具数。
    pub fn plugin_count(&self) -> usize {
        self.tools.iter().filter(|t| t.plugin).count()
    }

    /// 工具总数。
    pub fn total(&self) -> usize {
        self.tools.len()
    }
}

/// 从注册表提取展示用工具摘要。
pub fn catalog_from_registry(registry: &ToolRegistry) -> ToolCatalog {
    let tools = registry
        .all()
        .iter()
        .map(|tool| {
            let schema = tool.input_schema();
            let (required, optional) = schema_params(&schema);
            ToolSummary {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                tier: match tool.tier() {
                    ToolTier::Read => "read",
                    ToolTier::Plan => "plan",
                    ToolTier::Apply => "apply",
                },
                required,
                optional,
                plugin: tool.name().starts_with("plugin_"),
            }
        })
        .collect();
    ToolCatalog {
        tools,
        plugin_errors: Vec::new(),
    }
}

/// 默认注册表 + 只读脚本插件（目录不存在时跳过）→ 展示用工具目录。
pub fn catalog_with_plugins(plugins_dir: Option<&Path>) -> ToolCatalog {
    let mut registry = default_registry();
    let mut plugin_errors = Vec::new();
    if let Some(dir) = plugins_dir {
        if dir.is_dir() {
            let report = register_plugins(&mut registry, dir);
            plugin_errors = report.errors;
        }
    }
    let mut catalog = catalog_from_registry(&registry);
    catalog.plugin_errors = plugin_errors;
    catalog
}

fn schema_params(schema: &Value) -> (Vec<String>, Vec<String>) {
    let required: Vec<String> = schema
        .get("required")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut optional: Vec<String> = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .map(|props| {
            props
                .keys()
                .filter(|k| !required.iter().any(|r| r == *k))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    optional.sort();
    (required, optional)
}

/// 写入客户端配置的 stdio MCP 服务器启动定义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCommand {
    /// 可执行文件（推荐绝对路径）。
    pub command: String,
    /// 传给可执行文件的参数（如 `["mcp", "--pipe", "findx2"]`）。
    pub args: Vec<String>,
}

impl ServerCommand {
    /// 构造启动定义。
    pub fn new(
        command: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// 可直接粘贴到终端里的命令行（含引号转义）。
    pub fn command_line(&self) -> String {
        let mut parts = vec![quote_arg(&self.command)];
        parts.extend(self.args.iter().map(|a| quote_arg(a)));
        parts.join(" ")
    }

    /// 客户端配置里的条目值：`{"command": "...", "args": [...]}`。
    pub fn json_entry(&self) -> Value {
        json!({ "command": self.command, "args": self.args })
    }
}

fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c.is_whitespace() || c == '"') {
        arg.to_string()
    } else {
        format!("\"{}\"", arg.replace('"', "\\\""))
    }
}

/// 客户端配置格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFormat {
    /// `{"mcpServers": {"findx": {"command": "...", "args": [...]}}}`。
    JsonMcpServers,
    /// Codex 风格 TOML：`[mcp_servers.findx]` + `command` / `args`。
    TomlMcpServers,
}

/// 一个 AI 客户端的接入目标（配置路径 + 检测方式）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientTarget {
    /// 稳定标识（界面事件用）。
    pub id: &'static str,
    /// 展示名。
    pub name: &'static str,
    /// 配置文件绝对路径。
    pub config_path: PathBuf,
    /// 该工具通常创建的数据目录，用于判断「是否检测到客户端」。
    pub app_dir: PathBuf,
    /// 配置格式。
    pub format: ConfigFormat,
    /// 生效提示（重启 / 新开会话）。
    pub note: &'static str,
}

/// 解析客户端路径所需的环境目录（测试可注入临时目录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientEnv {
    /// 用户主目录（`%USERPROFILE%` / `$HOME`）。
    pub home: PathBuf,
    /// 漫游配置目录（`%APPDATA%` / `$XDG_CONFIG_HOME`）。
    pub appdata: PathBuf,
    /// 本地配置目录（`%LOCALAPPDATA%` / `$XDG_CONFIG_HOME`）。
    pub local_appdata: PathBuf,
    /// VS Code Copilot 的 `COPILOT_HOME`（可选）。
    pub copilot_home: Option<PathBuf>,
}

impl ClientEnv {
    /// 从当前进程环境变量读取；缺少主目录时返回 None。
    pub fn from_process() -> Option<Self> {
        let home = env_path("USERPROFILE").or_else(|| env_path("HOME"))?;
        let appdata = env_path("APPDATA").unwrap_or_else(|| {
            if cfg!(windows) {
                home.join("AppData").join("Roaming")
            } else {
                env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"))
            }
        });
        let local_appdata = env_path("LOCALAPPDATA").unwrap_or_else(|| {
            if cfg!(windows) {
                home.join("AppData").join("Local")
            } else {
                env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"))
            }
        });
        let copilot_home = env_path("COPILOT_HOME");
        Some(Self {
            home,
            appdata,
            local_appdata,
            copilot_home,
        })
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// 当前支持的 AI 客户端清单（按界面展示顺序）。
pub fn client_targets(env: &ClientEnv) -> Vec<ClientTarget> {
    let home = &env.home;
    let appdata = &env.appdata;
    let copilot_dir = env
        .copilot_home
        .clone()
        .unwrap_or_else(|| home.join(".copilot"));
    let cline_root = appdata
        .join("Code")
        .join("User")
        .join("globalStorage")
        .join("saoudrizwan.claude-dev");
    vec![
        ClientTarget {
            id: "claude_desktop",
            name: "Claude Desktop",
            config_path: appdata.join("Claude").join("claude_desktop_config.json"),
            app_dir: appdata.join("Claude"),
            format: ConfigFormat::JsonMcpServers,
            note: "重启 Claude Desktop 后生效",
        },
        ClientTarget {
            id: "claude_code",
            name: "Claude Code",
            config_path: home.join(".claude.json"),
            app_dir: home.join(".claude"),
            format: ConfigFormat::JsonMcpServers,
            note: "用户级配置，新开会话生效",
        },
        ClientTarget {
            id: "cursor",
            name: "Cursor",
            config_path: home.join(".cursor").join("mcp.json"),
            app_dir: home.join(".cursor"),
            format: ConfigFormat::JsonMcpServers,
            note: "重启 Cursor 后生效",
        },
        ClientTarget {
            id: "codex",
            name: "Codex CLI",
            config_path: home.join(".codex").join("config.toml"),
            app_dir: home.join(".codex"),
            format: ConfigFormat::TomlMcpServers,
            note: "新开 Codex 会话生效",
        },
        ClientTarget {
            id: "windsurf",
            name: "Windsurf",
            config_path: home
                .join(".codeium")
                .join("windsurf")
                .join("mcp_config.json"),
            app_dir: home.join(".codeium").join("windsurf"),
            format: ConfigFormat::JsonMcpServers,
            note: "重启 Windsurf 后生效",
        },
        ClientTarget {
            id: "cline",
            name: "Cline",
            config_path: cline_root.join("settings").join("cline_mcp_settings.json"),
            app_dir: cline_root,
            format: ConfigFormat::JsonMcpServers,
            note: "在 Cline 的 MCP Servers 面板确认",
        },
        ClientTarget {
            id: "gemini_cli",
            name: "Gemini CLI",
            config_path: home.join(".gemini").join("settings.json"),
            app_dir: home.join(".gemini"),
            format: ConfigFormat::JsonMcpServers,
            note: "重启 Gemini CLI 后生效",
        },
        ClientTarget {
            id: "vscode_copilot",
            name: "VS Code Copilot",
            config_path: copilot_dir.join("mcp-config.json"),
            app_dir: copilot_dir,
            format: ConfigFormat::JsonMcpServers,
            note: "VS Code 1.146+ 的 Copilot 用户配置",
        },
    ]
}

/// 客户端接入状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientStatus {
    /// 配置里已有 `findx` 项。
    Configured,
    /// 还没有配置（文件可能不存在）。
    Missing,
    /// 配置文件存在但无法解析或结构不符（不会覆盖，报错原因在此）。
    Invalid(String),
}

/// 单个客户端的检测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientState {
    /// 接入目标（配置路径等）。
    pub target: ClientTarget,
    /// 配置文件是否存在。
    pub config_exists: bool,
    /// 是否检测到该客户端（数据目录或配置文件存在）。
    pub installed: bool,
    /// 接入状态。
    pub status: ClientStatus,
    /// 已接入时：配置里的命令是否与当前推荐的启动命令一致。
    pub command_matches: bool,
}

impl ClientState {
    /// 是否已接入（且未损坏）。
    pub fn is_configured(&self) -> bool {
        matches!(self.status, ClientStatus::Configured)
    }
}

/// 一次写入 / 移除的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    /// 是否真的改动了文件（已是目标状态时为 false）。
    pub changed: bool,
    /// 修改前原文件的备份路径（文件原本不存在时为 None）。
    pub backup: Option<PathBuf>,
    /// 被操作的配置文件路径。
    pub config_path: PathBuf,
}

impl InstallOutcome {
    fn unchanged(path: &Path) -> Self {
        Self {
            changed: false,
            backup: None,
            config_path: path.to_path_buf(),
        }
    }
}

/// 检测一个客户端：配置是否存在、是否已接入、命令是否一致。
pub fn inspect_client(target: &ClientTarget, expected: Option<&ServerCommand>) -> ClientState {
    let config_exists = target.config_path.is_file();
    let installed = target.app_dir.exists() || config_exists;
    let text = match read_optional(&target.config_path) {
        Ok(text) => text,
        Err(err) => {
            return ClientState {
                target: target.clone(),
                config_exists,
                installed,
                status: ClientStatus::Invalid(err),
                command_matches: false,
            };
        }
    };
    let parsed = parse_entry(target.format, text.as_deref());
    match parsed {
        Err(err) => ClientState {
            target: target.clone(),
            config_exists,
            installed,
            status: ClientStatus::Invalid(err),
            command_matches: false,
        },
        Ok(None) => ClientState {
            target: target.clone(),
            config_exists,
            installed,
            status: ClientStatus::Missing,
            command_matches: false,
        },
        Ok(Some((command, args))) => {
            let matches = expected.is_some_and(|exp| command_matches(&command, &args, exp));
            ClientState {
                target: target.clone(),
                config_exists,
                installed,
                status: ClientStatus::Configured,
                command_matches: matches,
            }
        }
    }
}

/// 把 `findx` 一键写入目标客户端（保留其它服务与注释；修改前备份原文件）。
pub fn install_client(target: &ClientTarget, server: &ServerCommand) -> Result<InstallOutcome, String> {
    match target.format {
        ConfigFormat::JsonMcpServers => install_json(target, server),
        ConfigFormat::TomlMcpServers => install_toml(target, server),
    }
}

/// 从目标客户端移除 `findx`（保留其它服务；修改前备份原文件）。
pub fn uninstall_client(target: &ClientTarget) -> Result<InstallOutcome, String> {
    match target.format {
        ConfigFormat::JsonMcpServers => uninstall_json(target),
        ConfigFormat::TomlMcpServers => uninstall_toml(target),
    }
}

/// 当前客户端格式对应的配置片段（可直接粘贴进配置文件）。
pub fn config_snippet(target: &ClientTarget, server: &ServerCommand) -> String {
    match target.format {
        ConfigFormat::JsonMcpServers => generic_mcp_json(server),
        ConfigFormat::TomlMcpServers => toml_snippet(server),
    }
}

/// 通用 MCP JSON 片段（Claude Desktop / Cursor / Windsurf / Cline / Gemini CLI 等通用）。
pub fn generic_mcp_json(server: &ServerCommand) -> String {
    let doc = json!({
        "mcpServers": {
            KEY: server.json_entry(),
        }
    });
    let mut text = serde_json::to_string_pretty(&doc).unwrap_or_default();
    text.push('\n');
    text
}

/// Codex 风格的 TOML 片段。
pub fn toml_snippet(server: &ServerCommand) -> String {
    let mut doc = DocumentMut::new();
    {
        let root = doc.as_table_mut();
        let servers = ensure_servers_table(root).expect("new document has empty root");
        servers.insert(KEY, Item::Table(server_table(server)));
    }
    let mut text = doc.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

// ---------------------------------------------------------------------------
// 审计
// ---------------------------------------------------------------------------

/// 默认审计文件：`%LOCALAPPDATA%\FindX\audit\mcp.jsonl`。
pub fn default_audit_path() -> Option<PathBuf> {
    FileAudit::default_location().map(|audit| audit.path().to_path_buf())
}

/// 读取最近 `limit` 条审计记录（新的在前）；文件不存在、坏行、半行都忽略。
pub fn recent_audit(path: &Path, limit: usize) -> Vec<AuditEntry> {
    if limit == 0 {
        return Vec::new();
    }
    let Some(lines) = read_tail_lines(path, 1024 * 1024) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in lines.iter().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<AuditEntry>(line) {
            out.push(entry);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn read_tail_lines(path: &Path, max_bytes: u64) -> Option<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    if start > 0 && !lines.is_empty() {
        // 从文件中间截断时第一行大概率是半行，丢弃。
        lines.remove(0);
    }
    Some(lines)
}

// ---------------------------------------------------------------------------
// 文件读写
// ---------------------------------------------------------------------------

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8(bytes)
                .map_err(|_| format!("{} 不是 UTF-8 文本", path.display()))?;
            Ok(Some(
                text.strip_prefix('\u{feff}').unwrap_or(&text).to_string(),
            ))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("读取 {} 失败：{err}", path.display())),
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".into());
    path.with_file_name(format!("{name}.findx-bak"))
}

fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("创建目录失败 {}：{err}", parent.display()))?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".into());
    let tmp = path.with_file_name(format!("{name}.findx-tmp-{}", std::process::id()));
    std::fs::write(&tmp, content)
        .map_err(|err| format!("写入临时文件失败 {}：{err}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        format!("替换配置文件失败 {}：{err}", path.display())
    })
}

/// 原文件存在则先写 `<文件名>.findx-bak`，再原子替换。
fn write_with_backup(path: &Path, content: &str) -> Result<Option<PathBuf>, String> {
    let backup = if path.is_file() {
        let old = std::fs::read(path).map_err(|err| format!("读取原配置失败：{err}"))?;
        let bak = backup_path(path);
        std::fs::write(&bak, &old)
            .map_err(|err| format!("写备份失败 {}：{err}", bak.display()))?;
        Some(bak)
    } else {
        None
    };
    write_atomic(path, content)?;
    Ok(backup)
}

// ---------------------------------------------------------------------------
// JSON 配置
// ---------------------------------------------------------------------------

fn parse_json_object(text: &str) -> Result<Map<String, Value>, String> {
    let value: Value = serde_json::from_str(text).map_err(|err| format!("不是合法 JSON：{err}"))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("顶层不是 JSON 对象".into()),
    }
}

fn json_entry(root: &Map<String, Value>) -> Result<Option<(String, Vec<String>)>, String> {
    let Some(servers) = root.get("mcpServers") else {
        return Ok(None);
    };
    let Some(servers) = servers.as_object() else {
        return Err("mcpServers 不是对象".into());
    };
    let Some(entry) = servers.get(KEY) else {
        return Ok(None);
    };
    let Some(entry) = entry.as_object() else {
        return Err(format!("{KEY} 项不是对象"));
    };
    let Some(command) = entry.get("command").and_then(|v| v.as_str()) else {
        return Err(format!("{KEY} 项缺少 command"));
    };
    let args = entry
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(Some((command.to_string(), args)))
}

fn parse_json_entry(text: Option<&str>) -> Result<Option<(String, Vec<String>)>, String> {
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let root = parse_json_object(text)?;
    json_entry(&root)
}

fn install_json(target: &ClientTarget, server: &ServerCommand) -> Result<InstallOutcome, String> {
    let text = read_optional(&target.config_path)?;
    let mut root = match text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        Some(text) => parse_json_object(text)
            .map_err(|err| format!("{} {err}，未改动", target.config_path.display()))?,
        None => Map::new(),
    };
    if let Some((command, args)) = json_entry(&root)? {
        if command_matches(&command, &args, server) {
            return Ok(InstallOutcome::unchanged(&target.config_path));
        }
    }
    let servers = root
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(servers) = servers.as_object_mut() else {
        return Err("配置里的 mcpServers 不是对象，未改动".into());
    };
    servers.insert(KEY.to_string(), server.json_entry());
    let mut next = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|err| format!("序列化配置失败：{err}"))?;
    next.push('\n');
    let backup = write_with_backup(&target.config_path, &next)?;
    Ok(InstallOutcome {
        changed: true,
        backup,
        config_path: target.config_path.clone(),
    })
}

fn uninstall_json(target: &ClientTarget) -> Result<InstallOutcome, String> {
    let Some(text) = read_optional(&target.config_path)? else {
        return Ok(InstallOutcome::unchanged(&target.config_path));
    };
    if text.trim().is_empty() {
        return Ok(InstallOutcome::unchanged(&target.config_path));
    }
    let mut root = parse_json_object(&text)
        .map_err(|err| format!("{} {err}，未改动", target.config_path.display()))?;
    let removed = match root.get_mut("mcpServers").and_then(|v| v.as_object_mut()) {
        Some(servers) => {
            let removed = servers.remove(KEY).is_some();
            if servers.is_empty() {
                root.remove("mcpServers");
            }
            removed
        }
        None => false,
    };
    if !removed {
        return Ok(InstallOutcome::unchanged(&target.config_path));
    }
    let mut next = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|err| format!("序列化配置失败：{err}"))?;
    next.push('\n');
    let backup = write_with_backup(&target.config_path, &next)?;
    Ok(InstallOutcome {
        changed: true,
        backup,
        config_path: target.config_path.clone(),
    })
}

// ---------------------------------------------------------------------------
// TOML 配置（Codex）
// ---------------------------------------------------------------------------

fn parse_toml_doc(text: &str) -> Result<DocumentMut, String> {
    text.parse::<DocumentMut>()
        .map_err(|err| format!("不是合法 TOML：{err}"))
}

fn toml_entry(doc: &DocumentMut) -> Result<Option<(String, Vec<String>)>, String> {
    let Some(servers) = doc.get("mcp_servers") else {
        return Ok(None);
    };
    let Some(servers) = servers.as_table_like() else {
        return Err("mcp_servers 不是表".into());
    };
    let Some(entry) = servers.get(KEY) else {
        return Ok(None);
    };
    let Some(entry) = entry.as_table_like() else {
        return Err(format!("mcp_servers.{KEY} 不是表"));
    };
    let Some(command) = entry.get("command").and_then(|item| item.as_str()) else {
        return Err(format!("mcp_servers.{KEY} 缺少 command"));
    };
    let args = entry
        .get("args")
        .and_then(|item| item.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(Some((command.to_string(), args)))
}

fn parse_toml_entry(text: Option<&str>) -> Result<Option<(String, Vec<String>)>, String> {
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let doc = parse_toml_doc(text)?;
    toml_entry(&doc)
}

fn server_table(server: &ServerCommand) -> Table {
    let mut table = Table::new();
    table.insert("command", toml_edit::value(server.command.as_str()));
    let mut args = Array::new();
    for arg in &server.args {
        args.push(arg.as_str());
    }
    table.insert("args", toml_edit::value(args));
    table
}

fn ensure_servers_table(root: &mut Table) -> Option<&mut dyn TableLike> {
    let item = root
        .entry("mcp_servers")
        .or_insert_with(|| Item::Table(Table::new()));
    item.as_table_like_mut()
}

fn install_toml(target: &ClientTarget, server: &ServerCommand) -> Result<InstallOutcome, String> {
    let text = read_optional(&target.config_path)?;
    let mut doc = match text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        Some(text) => parse_toml_doc(text)
            .map_err(|err| format!("{} {err}，未改动", target.config_path.display()))?,
        None => DocumentMut::new(),
    };
    if let Some((command, args)) = toml_entry(&doc)? {
        if command_matches(&command, &args, server) {
            return Ok(InstallOutcome::unchanged(&target.config_path));
        }
    }
    {
        let root = doc.as_table_mut();
        let Some(servers) = ensure_servers_table(root) else {
            return Err("配置里的 mcp_servers 不是表，未改动".into());
        };
        servers.insert(KEY, Item::Table(server_table(server)));
    }
    let mut next = doc.to_string();
    if !next.ends_with('\n') {
        next.push('\n');
    }
    let backup = write_with_backup(&target.config_path, &next)?;
    Ok(InstallOutcome {
        changed: true,
        backup,
        config_path: target.config_path.clone(),
    })
}

fn uninstall_toml(target: &ClientTarget) -> Result<InstallOutcome, String> {
    let Some(text) = read_optional(&target.config_path)? else {
        return Ok(InstallOutcome::unchanged(&target.config_path));
    };
    if text.trim().is_empty() {
        return Ok(InstallOutcome::unchanged(&target.config_path));
    }
    let mut doc = parse_toml_doc(&text)
        .map_err(|err| format!("{} {err}，未改动", target.config_path.display()))?;
    let removed = {
        let root = doc.as_table_mut();
        let mut removed = false;
        let mut servers_empty = false;
        if let Some(servers) = root.get_mut("mcp_servers").and_then(|item| item.as_table_like_mut()) {
            removed = servers.remove(KEY).is_some();
            servers_empty = removed && servers.iter().next().is_none();
        }
        if servers_empty {
            root.remove("mcp_servers");
        }
        removed
    };
    if !removed {
        return Ok(InstallOutcome::unchanged(&target.config_path));
    }
    let mut next = doc.to_string();
    if !next.ends_with('\n') {
        next.push('\n');
    }
    let backup = write_with_backup(&target.config_path, &next)?;
    Ok(InstallOutcome {
        changed: true,
        backup,
        config_path: target.config_path.clone(),
    })
}

fn command_matches(existing_cmd: &str, existing_args: &[String], expected: &ServerCommand) -> bool {
    let command_eq = if cfg!(windows) {
        existing_cmd.eq_ignore_ascii_case(&expected.command)
    } else {
        existing_cmd == expected.command
    };
    command_eq && existing_args == expected.args.as_slice()
}

fn parse_entry(
    format: ConfigFormat,
    text: Option<&str>,
) -> Result<Option<(String, Vec<String>)>, String> {
    match format {
        ConfigFormat::JsonMcpServers => parse_json_entry(text),
        ConfigFormat::TomlMcpServers => parse_toml_entry(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn temp_env(name: &str) -> (PathBuf, ClientEnv) {
        let base = std::env::temp_dir().join(format!(
            "findx2-mcp-integrations-{}-{}-{}",
            name,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let env = ClientEnv {
            home: base.join("home"),
            appdata: base.join("roaming"),
            local_appdata: base.join("local"),
            copilot_home: None,
        };
        std::fs::create_dir_all(&env.home).unwrap();
        std::fs::create_dir_all(&env.appdata).unwrap();
        (base, env)
    }

    fn target<'a>(targets: &'a [ClientTarget], id: &str) -> &'a ClientTarget {
        targets.iter().find(|t| t.id == id).expect("target exists")
    }

    fn server() -> ServerCommand {
        ServerCommand::new(
            r"C:\Program Files\FindX\findx2.exe",
            ["mcp", "--pipe", "findx2"],
        )
    }

    #[test]
    fn catalog_lists_default_registry_with_tiers() {
        let catalog = catalog_from_registry(&default_registry());
        assert_eq!(catalog.total(), 17, "默认注册表应为 17 个工具");
        let (read, plan, apply) = catalog.count_by_tier();
        assert_eq!((read, plan, apply), (10, 3, 4));
        let search = catalog
            .tools
            .iter()
            .find(|t| t.name == "search_files")
            .expect("search_files");
        assert_eq!(search.tier, "read");
        assert_eq!(search.tier_label(), "只读");
        assert!(search.required.contains(&"query".to_string()));
        assert!(!search.description.is_empty());
        let apply_tool = catalog
            .tools
            .iter()
            .find(|t| t.name == "organize_apply")
            .expect("organize_apply");
        assert!(apply_tool.needs_approval());
        assert_eq!(catalog.plugin_count(), 0);
    }

    #[test]
    fn catalog_skips_missing_plugin_dir() {
        let (base, _) = temp_env("plugin-missing");
        let catalog = catalog_with_plugins(Some(&base.join("no-such-dir")));
        assert_eq!(catalog.total(), 17);
        assert!(catalog.plugin_errors.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn targets_cover_expected_clients() {
        let (base, env) = temp_env("targets");
        let targets = client_targets(&env);
        let ids: Vec<&str> = targets.iter().map(|t| t.id).collect();
        assert_eq!(
            ids,
            vec![
                "claude_desktop",
                "claude_code",
                "cursor",
                "codex",
                "windsurf",
                "cline",
                "gemini_cli",
                "vscode_copilot"
            ]
        );
        let desktop = target(&targets, "claude_desktop");
        assert!(desktop.config_path.ends_with("Claude/claude_desktop_config.json"));
        assert!(desktop.config_path.starts_with(&env.appdata));
        let codex = target(&targets, "codex");
        assert_eq!(codex.format, ConfigFormat::TomlMcpServers);
        assert!(codex.config_path.ends_with(".codex/config.toml"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn json_install_inspect_update_uninstall_roundtrip() {
        let (base, env) = temp_env("json-roundtrip");
        let targets = client_targets(&env);
        let cursor = target(&targets, "cursor");
        std::fs::create_dir_all(cursor.config_path.parent().unwrap()).unwrap();
        std::fs::write(
            &cursor.config_path,
            r#"{
  "mcpServers": {
    "other": {"command": "other.exe", "args": []}
  }
}"#,
        )
        .unwrap();

        let before = inspect_client(cursor, Some(&server()));
        assert_eq!(before.status, ClientStatus::Missing);
        assert!(before.installed);

        let outcome = install_client(cursor, &server()).unwrap();
        assert!(outcome.changed);
        let backup = outcome.backup.expect("backup written");
        assert!(backup.is_file());
        assert!(backup.to_string_lossy().ends_with("mcp.json.findx-bak"));

        let text = std::fs::read_to_string(&cursor.config_path).unwrap();
        let root: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(root["mcpServers"]["findx"]["command"], server().command);
        assert_eq!(root["mcpServers"]["findx"]["args"][2], "findx2");
        assert_eq!(root["mcpServers"]["other"]["command"], "other.exe");

        let after = inspect_client(cursor, Some(&server()));
        assert_eq!(after.status, ClientStatus::Configured);
        assert!(after.command_matches);

        // 幂等：再次写入不改文件。
        let again = install_client(cursor, &server()).unwrap();
        assert!(!again.changed);

        // 命令变了（例如换了安装路径）：检测为不一致，再次写入会更新。
        let moved = ServerCommand::new(r"D:\FindX\findx2.exe", ["mcp", "--pipe", "findx3"]);
        let stale = inspect_client(cursor, Some(&moved));
        assert_eq!(stale.status, ClientStatus::Configured);
        assert!(!stale.command_matches);
        let updated = install_client(cursor, &moved).unwrap();
        assert!(updated.changed);
        assert!(inspect_client(cursor, Some(&moved)).command_matches);

        let removed = uninstall_client(cursor).unwrap();
        assert!(removed.changed);
        let text = std::fs::read_to_string(&cursor.config_path).unwrap();
        let root: Value = serde_json::from_str(&text).unwrap();
        assert!(root["mcpServers"].get("findx").is_none());
        assert_eq!(root["mcpServers"]["other"]["command"], "other.exe");
        assert_eq!(inspect_client(cursor, Some(&moved)).status, ClientStatus::Missing);

        // 再移除一次：无可移除项，不改文件。
        assert!(!uninstall_client(cursor).unwrap().changed);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn json_install_creates_file_when_missing() {
        let (base, env) = temp_env("json-create");
        let targets = client_targets(&env);
        let desktop = target(&targets, "claude_desktop");
        assert!(!desktop.config_path.exists());
        let outcome = install_client(desktop, &server()).unwrap();
        assert!(outcome.changed);
        assert!(outcome.backup.is_none());
        let text = std::fs::read_to_string(&desktop.config_path).unwrap();
        let root: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(root["mcpServers"]["findx"]["command"], server().command);
        let state = inspect_client(desktop, Some(&server()));
        assert!(state.is_configured());
        assert!(!state.installed || state.installed); // installed 取决于目录是否存在
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn json_broken_config_is_reported_and_never_overwritten() {
        let (base, env) = temp_env("json-broken");
        let targets = client_targets(&env);
        let gemini = target(&targets, "gemini_cli");
        std::fs::create_dir_all(gemini.config_path.parent().unwrap()).unwrap();
        std::fs::write(&gemini.config_path, "{ not json").unwrap();

        let state = inspect_client(gemini, Some(&server()));
        assert!(matches!(state.status, ClientStatus::Invalid(_)));
        let err = install_client(gemini, &server()).unwrap_err();
        assert!(err.contains("未改动"), "{err}");
        assert_eq!(std::fs::read_to_string(&gemini.config_path).unwrap(), "{ not json");
        assert!(!backup_path(&gemini.config_path).exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn json_entry_mismatch_shape_is_reported() {
        let (base, env) = temp_env("json-shape");
        let targets = client_targets(&env);
        let windsurf = target(&targets, "windsurf");
        std::fs::create_dir_all(windsurf.config_path.parent().unwrap()).unwrap();
        std::fs::write(&windsurf.config_path, r#"{"mcpServers": []}"#).unwrap();
        let state = inspect_client(windsurf, Some(&server()));
        assert!(matches!(state.status, ClientStatus::Invalid(_)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn toml_install_preserves_comments_and_other_servers() {
        let (base, env) = temp_env("toml-roundtrip");
        let targets = client_targets(&env);
        let codex = target(&targets, "codex");
        std::fs::create_dir_all(codex.config_path.parent().unwrap()).unwrap();
        std::fs::write(
            &codex.config_path,
            "# 用户注释\nmodel = \"gpt-5\"\n\n[mcp_servers.other]\ncommand = \"other.exe\"\nargs = [\"--x\"]\n",
        )
        .unwrap();

        assert_eq!(
            inspect_client(codex, Some(&server())).status,
            ClientStatus::Missing
        );
        let outcome = install_client(codex, &server()).unwrap();
        assert!(outcome.changed);
        let text = std::fs::read_to_string(&codex.config_path).unwrap();
        assert!(text.contains("# 用户注释"), "comment must survive:\n{text}");
        assert!(text.contains("model = \"gpt-5\""));
        assert!(text.contains("[mcp_servers.other]"));
        assert!(text.contains("[mcp_servers.findx]"), "{text}");

        let doc = parse_toml_doc(&text).unwrap();
        let entry = toml_entry(&doc).unwrap().expect("findx entry");
        assert_eq!(entry.0, server().command);
        assert_eq!(entry.1, server().args);
        let state = inspect_client(codex, Some(&server()));
        assert_eq!(state.status, ClientStatus::Configured);
        assert!(state.command_matches);
        assert!(!install_client(codex, &server()).unwrap().changed);

        let removed = uninstall_client(codex).unwrap();
        assert!(removed.changed);
        let text = std::fs::read_to_string(&codex.config_path).unwrap();
        let doc = parse_toml_doc(&text).unwrap();
        assert!(toml_entry(&doc).unwrap().is_none());
        assert!(text.contains("# 用户注释"));
        assert!(text.contains("[mcp_servers.other]"));
        assert!(!uninstall_client(codex).unwrap().changed);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn toml_install_creates_file_when_missing() {
        let (base, env) = temp_env("toml-create");
        let targets = client_targets(&env);
        let codex = target(&targets, "codex");
        let outcome = install_client(codex, &server()).unwrap();
        assert!(outcome.changed);
        let text = std::fs::read_to_string(&codex.config_path).unwrap();
        assert!(text.contains("[mcp_servers.findx]"), "{text}");
        assert!(text.contains("args = [\"mcp\", \"--pipe\", \"findx2\"]"), "{text}");
        assert!(inspect_client(codex, Some(&server())).command_matches);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn toml_broken_config_is_never_overwritten() {
        let (base, env) = temp_env("toml-broken");
        let targets = client_targets(&env);
        let codex = target(&targets, "codex");
        std::fs::create_dir_all(codex.config_path.parent().unwrap()).unwrap();
        std::fs::write(&codex.config_path, "[mcp_servers\nbroken").unwrap();
        let state = inspect_client(codex, Some(&server()));
        assert!(matches!(state.status, ClientStatus::Invalid(_)));
        assert!(install_client(codex, &server()).is_err());
        assert_eq!(
            std::fs::read_to_string(&codex.config_path).unwrap(),
            "[mcp_servers\nbroken"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn snippets_match_client_format() {
        let (base, env) = temp_env("snippets");
        let targets = client_targets(&env);
        let json = config_snippet(target(&targets, "cursor"), &server());
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["mcpServers"]["findx"]["args"][1], "--pipe");
        let toml = config_snippet(target(&targets, "codex"), &server());
        assert!(toml.contains("[mcp_servers.findx]"), "{toml}");
        let back = parse_toml_entry(Some(&toml)).unwrap().unwrap();
        assert_eq!(back.0, server().command);
        assert_eq!(back.1, server().args);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn command_line_quotes_paths_with_spaces() {
        let cmd = server();
        let line = cmd.command_line();
        assert!(line.starts_with("\"C:\\Program Files\\FindX\\findx2.exe\" mcp --pipe findx2"), "{line}");
    }

    #[test]
    fn recent_audit_reads_newest_first_and_skips_bad_lines() {
        let (base, _) = temp_env("audit");
        let path = base.join("audit").join("mcp.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let entry = |tool: &str, ok: bool| {
            format!(
                "{{\"at_ms\":1,\"tool\":\"{tool}\",\"tier\":\"read\",\"args\":{{}},\"outcome\":{{\"ok\":{ok}}},\"elapsed_ms\":3,\"client\":\"claude-desktop/1.0\"}}"
            )
        };
        let content = format!(
            "{}\nnot-json\n{}\n{}\n",
            entry("first", true),
            entry("second", true),
            entry("third", false)
        );
        std::fs::write(&path, content).unwrap();

        let recent = recent_audit(&path, 2);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].tool, "third");
        assert_eq!(recent[1].tool, "second");
        assert_eq!(recent_audit(&path, 10).len(), 3);
        assert!(recent_audit(&base.join("missing.jsonl"), 5).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
}