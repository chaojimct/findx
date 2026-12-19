//! X10：最小插件系统（脚本型 stdio JSON-RPC + manifest + 权限声明）。
//!
//! 插件目录下每个子目录放一份 `plugin.json` 与一个可执行脚本：
//! 宿主以受限环境（清空继承环境变量、固定工作目录、无窗口、超时强杀）
//! 启动脚本，通过 stdin/stdout 一行一条 JSON-RPC 2.0 通信。
//! 当前阶段只接受 `permissions = ["read"]` 的只读插件，任何写/执行权限在加载期拒绝。

use crate::tool::{Tool, ToolContext, ToolError, ToolRegistry, ToolResult, ToolTier};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PLUGIN_CALL_TIMEOUT: Duration = Duration::from_secs(10);
const ALLOWED_PERMISSIONS: &[&str] = &["read"];

/// 插件清单（`plugin.json`）。
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PluginManifest {
    /// 插件名（仅字母数字、下划线、连字符）。
    pub name: String,
    /// 插件版本号（展示用）。
    #[serde(default)]
    pub version: String,
    /// 插件说明。
    #[serde(default)]
    pub description: String,
    /// 可执行程序（如 `cmd.exe` / `sh` / `python`）。
    pub command: String,
    /// 传给可执行程序的参数。
    #[serde(default)]
    pub args: Vec<String>,
    /// 权限声明：最小版仅允许 `read`。
    #[serde(default)]
    pub permissions: Vec<String>,
}

/// 单个已声明工具。
#[derive(Debug, Clone, serde::Deserialize)]
struct PluginToolDecl {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(rename = "inputSchema", default)]
    input_schema: Value,
}

/// 插件加载结果。
#[derive(Debug, Default)]
pub struct PluginLoadReport {
    /// 成功加载的插件工具名（已注册到注册表）。
    pub loaded: Vec<String>,
    /// 加载失败原因（不阻断其它插件）。
    pub errors: Vec<String>,
}

/// 校验并读取 manifest。
pub fn read_manifest(path: &Path) -> Result<PluginManifest, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("无法读取 {}: {e}", path.display()))?;
    let m: PluginManifest = serde_json::from_str(&text)
        .map_err(|e| format!("{} manifest 解析失败: {e}", path.display()))?;
    validate_manifest(&m)?;
    Ok(m)
}

/// 校验清单：名字安全、权限仅 `read`。
pub fn validate_manifest(m: &PluginManifest) -> Result<(), String> {
    if m.name.is_empty()
        || m.name.len() > 64
        || !m
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!("插件名非法（仅允许字母数字/下划线/连字符）: {:?}", m.name));
    }
    if m.command.trim().is_empty() {
        return Err(format!("插件 {} 缺少 command", m.name));
    }
    if m.permissions.is_empty() {
        return Err(format!("插件 {} 未声明 permissions（至少声明 read）", m.name));
    }
    for p in &m.permissions {
        if !ALLOWED_PERMISSIONS.contains(&p.as_str()) {
            return Err(format!(
                "插件 {} 声明了未允许的权限 {p:?}；只读阶段仅允许 read",
                m.name
            ));
        }
    }
    Ok(())
}

struct PluginProcess {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<String>,
    next_id: u64,
    alive: bool,
}

impl Drop for PluginProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl PluginProcess {
    fn spawn(manifest: &PluginManifest, dir: &Path) -> Result<Self, String> {
        let mut cmd = Command::new(&manifest.command);
        cmd.args(&manifest.args)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear();
        // 最小环境：脚本解释器定位所需变量；不继承用户令牌/代理/密钥类变量。
        #[cfg(windows)]
        for k in ["PATH", "SYSTEMROOT", "COMSPEC", "WINDIR"] {
            if let Ok(v) = std::env::var(k) {
                cmd.env(k, v);
            }
        }
        #[cfg(not(windows))]
        for k in ["PATH", "HOME", "LANG"] {
            if let Ok(v) = std::env::var(k) {
                cmd.env(k, v);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动插件 {} 失败: {e}", manifest.name))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("插件 {} 无 stdin", manifest.name))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("插件 {} 无 stdout", manifest.name))?;
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name(format!("plugin-{}", manifest.name))
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    match line {
                        Ok(l) if !l.trim().is_empty() => {
                            if tx.send(l).is_err() {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("启动插件读取线程失败: {e}"))?;
        Ok(Self {
            child,
            stdin,
            rx,
            next_id: 1,
            alive: true,
        })
    }

    fn kill(&mut self) {
        if self.alive {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.alive = false;
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        if !self.alive {
            return Err("插件进程已退出（可能执行了被禁止的操作或超时）".into());
        }
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let line = serde_json::to_string(&msg).map_err(|e| format!("请求序列化失败: {e}"))?;
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("写入插件 stdin 失败: {e}"))?;
        let deadline = std::time::Instant::now() + PLUGIN_CALL_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                self.kill();
                return Err(format!("插件调用超时（{} 秒），已终止进程", PLUGIN_CALL_TIMEOUT.as_secs()));
            }
            let raw = match self.rx.recv_timeout(left) {
                Ok(l) => l,
                Err(_) => {
                    self.kill();
                    return Err(format!("插件调用超时（{} 秒）或进程退出，已终止", PLUGIN_CALL_TIMEOUT.as_secs()));
                }
            };
            let v: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if v.get("id").and_then(|x| x.as_u64()) != Some(id) {
                continue;
            }
            if let Some(err) = v.get("error") {
                return Err(format!(
                    "插件错误: {}",
                    err.get("message").and_then(|m| m.as_str()).unwrap_or("未知错误")
                ));
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

/// 插件工具注册代理。
struct PluginTool {
    name: String,
    description: String,
    schema: Value,
    remote_name: String,
    process: Arc<Mutex<PluginProcess>>,
}

impl Tool for PluginTool {
    fn name(&self) -> &'static str {
        Box::leak(self.name.clone().into_boxed_str())
    }
    fn description(&self) -> &'static str {
        Box::leak(self.description.clone().into_boxed_str())
    }
    fn tier(&self) -> ToolTier {
        // 只读插件只能暴露只读工具；写权限插件在加载期已拒绝。
        ToolTier::Read
    }
    fn input_schema(&self) -> Value {
        if self.schema.is_object() {
            self.schema.clone()
        } else {
            json!({"type":"object","properties":{}})
        }
    }
    fn call(&self, _ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let mut proc = self
            .process
            .lock()
            .map_err(|_| ToolError::service_unavailable("插件进程锁损坏"))?;
        let params = json!({"name": self.remote_name, "arguments": args});
        let result = proc
            .request("tools/call", params)
            .map_err(|e| ToolError::new(crate::jsonrpc::codes::INTERNAL_ERROR, e))?;
        if result.get("isError").and_then(|v| v.as_bool()) == Some(true) {
            let msg = result
                .get("content")
                .and_then(|c| c.get(0))
                .and_then(|c| c.get("text"))
                .and_then(|t| t.as_str())
                .unwrap_or("插件工具返回错误");
            return Err(ToolError::new(crate::jsonrpc::codes::INTERNAL_ERROR, msg));
        }
        // 常见约定：{content:[{type:"text",text:"..."}]} → 解包为文本；否则原样返回 JSON。
        if let Some(text) = result
            .get("content")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("text"))
            .and_then(|t| t.as_str())
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                return Ok(parsed);
            }
            return Ok(json!({ "text": text }));
        }
        Ok(result)
    }
}

/// 从 `dir` 加载全部插件子目录并注册工具。
///
/// 目录不存在返回空报告；单个插件失败只记录 errors，不影响其它插件。
pub fn register_plugins(registry: &mut ToolRegistry, dir: &Path) -> PluginLoadReport {
    let mut report = PluginLoadReport::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return report,
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for d in dirs {
        let manifest_path = d.join("plugin.json");
        if !manifest_path.is_file() {
            continue;
        }
        match load_one(&d, &manifest_path) {
            Ok((manifest, mut proc)) => {
                let listed = match proc.request("tools/list", json!({})) {
                    Ok(v) => v,
                    Err(e) => {
                        report.errors.push(format!("{}: tools/list 失败: {e}", manifest.name));
                        continue;
                    }
                };
                let decls: Vec<PluginToolDecl> =
                    serde_json::from_value(listed.get("tools").cloned().unwrap_or(json!([])))
                        .unwrap_or_default();
                let proc = Arc::new(Mutex::new(proc));
                for dcl in decls {
                    if dcl.name.trim().is_empty() {
                        continue;
                    }
                    let reg_name = format!("plugin_{}_{}", manifest.name, dcl.name);
                    let desc = if dcl.description.trim().is_empty() {
                        format!("插件 {} 提供的只读工具", manifest.name)
                    } else {
                        format!("[插件 {}] {}", manifest.name, dcl.description)
                    };
                    report.loaded.push(reg_name.clone());
                    registry.register(Box::new(PluginTool {
                        name: reg_name,
                        description: desc,
                        schema: dcl.input_schema,
                        remote_name: dcl.name,
                        process: proc.clone(),
                    }));
                }
            }
            Err(e) => report.errors.push(e),
        }
    }
    report
}

fn load_one(dir: &Path, manifest_path: &Path) -> Result<(PluginManifest, PluginProcess), String> {
    let manifest = read_manifest(manifest_path)?;
    let proc = PluginProcess::spawn(&manifest, dir).map_err(|e| format!("{}: {e}", manifest.name))?;
    Ok((manifest, proc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_manifest(dir: &Path, v: Value) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("plugin.json"), v.to_string()).unwrap();
    }

    #[test]
    fn x10_manifest_rejects_write_or_missing_permissions() {
        let base = std::env::temp_dir().join(format!("findx-x10-{}", std::process::id()));
        let d1 = base.join("badperm");
        write_manifest(
            &d1,
            json!({"name":"badperm","command":"x","permissions":["read","write"]}),
        );
        let err = read_manifest(&d1.join("plugin.json")).unwrap_err();
        assert!(err.contains("未允许的权限"), "{err}");
        let d2 = base.join("noperm");
        write_manifest(&d2, json!({"name":"noperm","command":"x","permissions":[]}));
        assert!(read_manifest(&d2.join("plugin.json")).is_err());
        let d3 = base.join("badname");
        write_manifest(
            &d3,
            json!({"name":"../evil","command":"x","permissions":["read"]}),
        );
        assert!(read_manifest(&d3.join("plugin.json")).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn x10_script_plugin_registers_read_only_tool_and_calls_it() {
        use crate::audit::NullAudit;
        struct B;
        impl crate::tool::FindxBackend for B {
            fn search(&self, _q: &str, _l: usize, _o: usize) -> Result<Vec<findx2_ipc::SearchHitDto>, String> {
                Ok(vec![])
            }
            fn status(&self) -> Result<Value, String> {
                Ok(Value::Null)
            }
            fn usage_capabilities(&self) -> Result<(u32, bool), String> {
                Ok((1, false))
            }
            fn usage_children(&self, _p: &str, _a: Option<u32>, _m: usize) -> Result<findx2_ipc::UsagePageDto, String> {
                Err("unused".into())
            }
        }
        let base = std::env::temp_dir().join(format!("findx-x10-spawn-{}", std::process::id()));
        let pdir = base.join("demo");
        std::fs::create_dir_all(&pdir).unwrap();
        write_manifest(
            &pdir,
            json!({"name":"demo","version":"1.0.0","command":"cmd.exe","args":["/C","plugin.cmd"],"permissions":["read"]}),
        );
        let list_line = json!({"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"echo","description":"回显","inputSchema":{"type":"object"}}]}});
        let call_line = json!({"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"{\"hello\":\"world\"}"}]}});
        let script = format!(
            "@echo off\r\necho {}\r\necho {}\r\n",
            list_line, call_line
        );
        std::fs::write(pdir.join("plugin.cmd"), script).unwrap();
        let mut reg = ToolRegistry::new();
        let report = register_plugins(&mut reg, &base);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.loaded, vec!["plugin_demo_echo".to_string()]);
        let tool = reg.get("plugin_demo_echo").expect("tool registered");
        assert_eq!(tool.tier(), ToolTier::Read);
        let backend = B;
        let mut notifier = findx2_notify::Dispatcher::new(findx2_notify::DispatcherConfig {
            capacity: 4,
            spool_dir: None,
        });
        let audit = NullAudit;
        let mut ctx = ToolContext {
            backend: &backend,
            notifier: &mut notifier,
            audit: &audit,
        };
        let out = tool.call(&mut ctx, &json!({"x":"y"})).expect("plugin call");
        assert_eq!(out, json!({"hello":"world"}));
        let _ = std::fs::remove_dir_all(&base);
    }
}