//! 「AI 接入（MCP）」设置页的纯数据装配与动作辅助（不依赖 GPUI，可单测）。
//!
//! 真正的配置读写逻辑在 `findx2_mcp::integrations`；这里负责把 GUI 侧的
//! 当前位置（可执行文件、当前服务管道）和本机环境拼成一个可直接渲染的
//! [`McpPanelSnapshot`]，并给界面提供审计展示的小工具。

use findx2_mcp::integrations::{self, ClientEnv, ClientState, ServerCommand, ToolCatalog};
use findx2_mcp::AuditEntry;
use std::path::{Path, PathBuf};

/// CLI 可执行文件的解析来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExeSource {
    /// 与 GUI 同目录（安装版 `FindX.exe` 旁边就是 `findx2.exe` / `fx.exe`）。
    Sibling,
    /// 安装目录的兜底探测（`%ProgramFiles%\FindX`）。
    ProgramFiles,
    /// 没找到，配置里回退成裸命令 `findx2`（依赖 PATH）。
    Fallback,
}

impl ExeSource {
    /// 界面上的来源说明。
    pub fn label(self) -> &'static str {
        match self {
            Self::Sibling => "同目录",
            Self::ProgramFiles => "安装目录",
            Self::Fallback => "PATH",
        }
    }
}

/// 「AI 接入」页一次刷新的完整数据。
#[derive(Debug, Clone)]
pub struct McpPanelSnapshot {
    /// 写入客户端配置的启动命令。
    pub command: ServerCommand,
    /// 解析到的 CLI 可执行文件（`None` 表示回退成裸命令）。
    pub exe: Option<PathBuf>,
    /// CLI 可执行文件来源。
    pub exe_source: ExeSource,
    /// 当前服务管道名（写进 `--pipe`）。
    pub pipe: String,
    /// 工具目录（默认注册表 + 只读脚本插件）。
    pub tools: ToolCatalog,
    /// 各 AI 客户端的检测结果。
    pub clients: Vec<ClientState>,
    /// 只读脚本插件目录（`%APPDATA%\FindX\plugins`）。
    pub plugins_dir: Option<PathBuf>,
    /// MCP 审计日志路径。
    pub audit_path: Option<PathBuf>,
    /// 最近调用审计（新的在前）。
    pub recent: Vec<AuditEntry>,
    /// 等待审批的写操作数量。
    pub pending_approvals: usize,
}

impl McpPanelSnapshot {
    /// 按 id 找客户端状态。
    pub fn client(&self, id: &str) -> Option<&ClientState> {
        self.clients.iter().find(|state| state.target.id == id)
    }

    /// 已接入的客户端数量。
    pub fn configured_count(&self) -> usize {
        self.clients.iter().filter(|state| state.is_configured()).count()
    }
}

/// 在同目录与安装目录里找 FindX CLI（`findx2.exe` / `fx.exe`）。
pub fn resolve_cli_exe(
    current_exe: &Path,
    program_files: Option<&Path>,
) -> Option<(PathBuf, ExeSource)> {
    let dir = current_exe.parent()?;
    let names: &[&str] = if cfg!(windows) {
        &["findx2.exe", "fx.exe"]
    } else {
        &["findx2", "fx"]
    };
    for name in names {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some((candidate, ExeSource::Sibling));
        }
    }
    #[cfg(windows)]
    if let Some(program_files) = program_files {
        let candidate = program_files.join("FindX").join("findx2.exe");
        if candidate.is_file() {
            return Some((candidate, ExeSource::ProgramFiles));
        }
    }
    let _ = program_files;
    None
}

/// 读取 `%ProgramFiles%`（非 Windows 返回 None）。
pub fn program_files_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("ProgramFiles")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 组装写进客户端的启动命令：解析到 CLI 就用绝对路径，否则回退 `findx2`。
pub fn server_command(exe: Option<&Path>, pipe: &str) -> ServerCommand {
    let command = exe
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "findx2".to_string());
    ServerCommand::new(command, ["mcp", "--pipe", pipe])
}

/// 只读脚本插件目录：`%APPDATA%\FindX\plugins`（与 CLI 默认一致）。
pub fn plugins_dir_from_env() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(|base| PathBuf::from(base).join("FindX").join("plugins"))
}

/// 当前等待审批的写操作数量。
pub fn pending_approval_count() -> usize {
    crate::approval_ui::ApprovalUi::default_location()
        .map(|mut ui| {
            ui.refresh(findx2_actions::approval::now_ms(), 0);
            ui.pending_count()
        })
        .unwrap_or(0)
}

/// 在后台线程里收集页面所需的全部数据（会读文件 / 枚举插件 / 读审计）。
pub fn collect_snapshot(current_exe: Option<&Path>, pipe: &str) -> McpPanelSnapshot {
    let resolved = current_exe.and_then(|exe| resolve_cli_exe(exe, program_files_dir().as_deref()));
    let (exe, exe_source) = match resolved {
        Some((path, source)) => (Some(path), source),
        None => (None, ExeSource::Fallback),
    };
    let command = server_command(exe.as_deref(), pipe);
    let plugins_dir = plugins_dir_from_env();
    let tools = integrations::catalog_with_plugins(plugins_dir.as_deref());
    let clients = match ClientEnv::from_process() {
        Some(env) => integrations::client_targets(&env)
            .into_iter()
            .map(|target| integrations::inspect_client(&target, Some(&command)))
            .collect(),
        None => Vec::new(),
    };
    let audit_path = integrations::default_audit_path();
    let recent = audit_path
        .as_deref()
        .map(|path| integrations::recent_audit(path, 8))
        .unwrap_or_default();
    let pending_approvals = pending_approval_count();
    McpPanelSnapshot {
        command,
        exe,
        exe_source,
        pipe: pipe.to_string(),
        tools,
        clients,
        plugins_dir,
        audit_path,
        recent,
        pending_approvals,
    }
}

/// 审计条目是否成功（`outcome.ok == true`）。
pub fn audit_ok(entry: &AuditEntry) -> bool {
    entry
        .outcome
        .get("ok")
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// 审计条目的失败原因（成功时为空串）。
pub fn audit_error(entry: &AuditEntry) -> String {
    entry
        .outcome
        .get("error")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string()
}

/// 审计条目的时间（本地时区 `MM-DD HH:MM`）。
pub fn format_audit_time(at_ms: u64) -> String {
    if at_ms == 0 {
        return "—".into();
    }
    let full = crate::search_logic::format_time(at_ms / 1000);
    full.get(5..).unwrap_or(&full).to_string()
}

/// 审计条目的客户端名称（去掉 `/version` 后缀，空值显示「未知客户端」）。
pub fn audit_client(entry: &AuditEntry) -> String {
    let raw = entry.client.trim();
    if raw.is_empty() {
        return "未知客户端".into();
    }
    raw.split('/').next().unwrap_or(raw).to_string()
}

/// 审计条目的耗时展示。
pub fn format_elapsed(elapsed_ms: u64) -> String {
    if elapsed_ms < 1000 {
        format!("{elapsed_ms} ms")
    } else {
        format!("{:.1} s", elapsed_ms as f64 / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "findx2-mcp-panel-{}-{}-{}",
            name,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolve_cli_exe_prefers_sibling_then_program_files() {
        let dir = temp_dir("exe-sibling");
        let gui = dir.join(if cfg!(windows) { "FindX.exe" } else { "FindX" });
        std::fs::write(&gui, b"gui").unwrap();
        assert_eq!(resolve_cli_exe(&gui, None), None);

        let cli_name = if cfg!(windows) { "findx2.exe" } else { "findx2" };
        let cli = dir.join(cli_name);
        std::fs::write(&cli, b"cli").unwrap();
        let (found, source) = resolve_cli_exe(&gui, None).unwrap();
        assert_eq!(found, cli);
        assert_eq!(source, ExeSource::Sibling);

        // 同目录没有时，Windows 回退到安装目录；其它平台仍为 None。
        let other = temp_dir("exe-programfiles");
        let gui2 = other.join(if cfg!(windows) { "FindX.exe" } else { "FindX" });
        std::fs::write(&gui2, b"gui").unwrap();
        let pf = temp_dir("exe-pf");
        let pf_cli = pf.join("findX").join("findx2.exe");
        let pf_dir = if cfg!(windows) {
            let d = pf.join("FindX");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("findx2.exe"), b"cli").unwrap();
            d
        } else {
            pf.clone()
        };
        let resolved = resolve_cli_exe(&gui2, Some(&pf));
        if cfg!(windows) {
            let (found, source) = resolved.unwrap();
            assert_eq!(found, pf_dir.join("findx2.exe"));
            assert_eq!(source, ExeSource::ProgramFiles);
            let _ = pf_cli;
        } else {
            assert!(resolved.is_none());
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other);
        let _ = std::fs::remove_dir_all(&pf);
    }

    #[test]
    fn server_command_falls_back_to_bare_name() {
        let cmd = server_command(None, "findx2");
        assert_eq!(cmd.command, "findx2");
        assert_eq!(cmd.args, vec!["mcp", "--pipe", "findx2"]);
        let with_path = server_command(Some(Path::new(r"C:\Program Files\FindX\findx2.exe")), "findx2");
        assert_eq!(with_path.command, r"C:\Program Files\FindX\findx2.exe");
        assert_eq!(with_path.args[0], "mcp");
    }

    #[test]
    fn audit_display_helpers() {
        let ok = AuditEntry {
            at_ms: 1_766_851_200_000,
            tool: "search_files".into(),
            tier: "read".into(),
            args: json!({}),
            outcome: json!({"ok": true}),
            elapsed_ms: 12,
            client: "claude-desktop/1.0".into(),
        };
        assert!(audit_ok(&ok));
        assert_eq!(audit_error(&ok), "");
        assert_eq!(audit_client(&ok), "claude-desktop");
        assert_eq!(format_elapsed(12), "12 ms");
        assert_eq!(format_elapsed(1234), "1.2 s");
        assert_eq!(format_audit_time(0), "—");
        let formatted = format_audit_time(ok.at_ms);
        assert_eq!(formatted.len(), 11, "MM-DD HH:MM: {formatted}");
        assert!(formatted.contains(':'));
        let bad = AuditEntry {
            outcome: json!({"ok": false, "error": "服务未运行"}),
            client: String::new(),
            ..ok
        };
        assert!(!audit_ok(&bad));
        assert_eq!(audit_error(&bad), "服务未运行");
        assert_eq!(audit_client(&bad), "未知客户端");
    }

    #[test]
    fn snapshot_client_lookup_and_count() {
        let dir = temp_dir("snapshot-env");
        let env = ClientEnv {
            home: dir.join("home"),
            appdata: dir.join("roaming"),
            local_appdata: dir.join("local"),
            copilot_home: None,
        };
        let targets = integrations::client_targets(&env);
        let command = server_command(None, "findx2");
        let clients: Vec<ClientState> = targets
            .iter()
            .map(|t| integrations::inspect_client(t, Some(&command)))
            .collect();
        let snapshot = McpPanelSnapshot {
            command,
            exe: None,
            exe_source: ExeSource::Fallback,
            pipe: "findx2".into(),
            tools: ToolCatalog::default(),
            clients,
            plugins_dir: None,
            audit_path: None,
            recent: Vec::new(),
            pending_approvals: 0,
        };
        assert_eq!(snapshot.clients.len(), 8);
        assert_eq!(snapshot.configured_count(), 0);
        assert!(snapshot.client("cursor").is_some());
        assert!(snapshot.client("nope").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}