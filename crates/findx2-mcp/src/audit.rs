//! 审计日志：AI 的每个工具调用都留痕。
//!
//! ## 为什么必须做
//!
//! AI 能执行写操作时，「谁在什么时候改了什么」不能只靠 AI 自己说。
//! 审计是**事后追责与撤销**的基础，也是用户敢放开权限的前提。
//!
//! ## 格式
//!
//! JSONL，一行一条，追加写。选 JSONL 的理由与通知投递箱一致：
//! 追加不用读全文件，崩溃不会毁掉整个日志。
//!
//! 落点：`%LOCALAPPDATA%\FindX\audit\mcp.jsonl`（用户会话，因为 MCP 宿主跑在用户会话）。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;

/// 一次工具调用的审计记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Unix 毫秒时间戳。
    pub at_ms: u64,
    /// 工具名。
    pub tool: String,
    /// 危险级别（`read` / `plan` / `apply`）。
    ///
    /// 用 `String` 而不是 `&'static str`：审计记录要能从 JSONL 反序列化回来
    /// （用于事后审计查看与测试），`&'static str` 无法从运行期字符串反序列化。
    pub tier: String,
    /// 参数（原样，便于复现）。
    pub args: Value,
    /// 结果摘要：成功为 `{"ok":true}`，失败为 `{"ok":false,"error":"..."}`。
    pub outcome: Value,
    /// 耗时毫秒。
    pub elapsed_ms: u64,
    /// 客户端标识（`initialize` 时上报的 name/version）。
    pub client: String,
}

/// 审计写入接口。
pub trait AuditSink: Send + Sync {
    /// 写一条。失败不抛错——审计写不进去也不能阻断业务。
    fn record(&self, entry: &AuditEntry);
}

/// 什么都不做（测试与只读场景）。
pub struct NullAudit;

impl AuditSink for NullAudit {
    fn record(&self, _entry: &AuditEntry) {}
}

/// 追加到 JSONL 文件的审计。
pub struct FileAudit {
    path: PathBuf,
}

impl FileAudit {
    /// 在 `dir` 下创建 `mcp.jsonl` 审计日志。
    pub fn new(dir: &std::path::Path) -> Self {
        Self {
            path: dir.join("mcp.jsonl"),
        }
    }

    /// 默认位置：`%LOCALAPPDATA%\FindX\audit`。
    pub fn default_location() -> Option<Self> {
        std::env::var_os("LOCALAPPDATA").map(|p| {
            Self::new(&PathBuf::from(p).join("FindX").join("audit"))
        })
    }

    /// 审计文件路径。
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl AuditSink for FileAudit {
    fn record(&self, entry: &AuditEntry) {
        let Ok(line) = serde_json::to_string(entry) else {
            return;
        };
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// 内存审计（测试用，可断言写入了什么）。
#[derive(Default)]
pub struct MemoryAudit {
    entries: std::sync::Mutex<Vec<AuditEntry>>,
}

impl MemoryAudit {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 已记录条目快照。
    pub fn entries(&self) -> Vec<AuditEntry> {
        self.entries.lock().map(|v| v.clone()).unwrap_or_default()
    }
}

impl AuditSink for MemoryAudit {
    fn record(&self, entry: &AuditEntry) {
        if let Ok(mut v) = self.entries.lock() {
            v.push(entry.clone());
        }
    }
}

/// 当前时间（Unix 毫秒）。
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(tool: &str) -> AuditEntry {
        AuditEntry {
            at_ms: now_ms(),
            tool: tool.into(),
            tier: "read".to_string(),
            args: json!({"q":"x"}),
            outcome: json!({"ok":true}),
            elapsed_ms: 3,
            client: "claude-desktop/1.0".into(),
        }
    }

    #[test]
    fn memory_audit_records_entries() {
        let a = MemoryAudit::new();
        a.record(&entry("search_files"));
        a.record(&entry("list_tags"));
        let got = a.entries();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].tool, "search_files");
    }

    #[test]
    fn file_audit_appends_jsonl_and_is_readable() {
        let dir = std::env::temp_dir().join(format!(
            "findx2-audit-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let audit = FileAudit::new(&dir);
        audit.record(&entry("search_files"));
        audit.record(&entry("organize_plan"));

        let text = std::fs::read_to_string(audit.path()).expect("read audit");
        assert_eq!(text.lines().count(), 2, "应为两行 JSONL");
        let first_line = text.lines().next().expect("first line").to_owned();
        let parsed: AuditEntry = serde_json::from_str(&first_line).expect("parse line");
        assert_eq!(parsed.tool, "search_files");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_audit_does_not_panic_on_unwritable_path() {
        // 审计失败不能影响业务：这里指向一个不可能创建的位置。
        let audit = FileAudit::new(std::path::Path::new("\\\\?\\Z:\\nonexistent\\dir"));
        audit.record(&entry("x")); // 不 panic 即通过
    }
}
