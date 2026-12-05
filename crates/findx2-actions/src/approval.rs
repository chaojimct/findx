//! 审批队列：AI 的写操作必须先经用户点头。
//!
//! ## 为什么是队列而不是弹窗
//!
//! 逐个模态弹窗在 AI 场景下会失控：AI 无人值守时可能连提 5 个计划，
//! 用户回来面对 5 个叠在一起的对话框，只能乱点。
//!
//! 队列的好处：
//! - 用户**主动**去看，不被打断；
//! - 一次看到全部待批项，可以批量处理；
//! - 关掉 GUI 也不丢（落盘 `pending.jsonl`），下次打开还在；
//! - 超时**不等于计划消失**——条目留着，用户回来能看到「AI 想干什么」。
//!
//! ## 跨进程通信
//!
//! MCP 宿主（`findx mcp`）与 GUI 是不同进程，用文件系统做队列：
//!
//! ```text
//! %LOCALAPPDATA%\FindX\approvals\
//!   pending\<id>.json     待审批（MCP 写，GUI 读+删）
//!   decided\<id>.json     审批结果（GUI 写，MCP 读+删）
//! ```
//!
//! 用「两个目录 + 各自写」而不是「一个共享文件 + 加锁」：
//! - 不需要跨进程锁（Windows 文件锁在崩溃时会残留）；
//! - 写入方唯一（pending 只有 MCP 写，decided 只有 GUI 写），无竞争；
//! - 每个条目独立文件，一个坏文件不影响其它。
//!
//! ## 超时语义
//!
//! **超时 = 拒绝**。这是安全默认：AI 不能在用户没看的情况下改文件。
//! 但计划本身留在盘上，用户回来后能看到「AI 曾请求做什么」。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 审批状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// 用户同意。
    Approved,
    /// 用户拒绝。
    Denied,
    /// 超时自动拒绝。
    TimedOut,
    /// 用户取消（关掉了队列，没做决定）。
    Dismissed,
}

impl Decision {
    /// 是否允许执行。
    pub fn allows_execution(self) -> bool {
        matches!(self, Decision::Approved)
    }

    /// 给用户看的中文说明。
    pub fn label(self) -> &'static str {
        match self {
            Decision::Approved => "已批准",
            Decision::Denied => "已拒绝",
            Decision::TimedOut => "已超时（自动拒绝）",
            Decision::Dismissed => "已忽略",
        }
    }
}

/// 一个待审批的写操作计划。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    /// 唯一 id（MCP 生成，用纳秒时间戳 + 进程号避免撞）。
    pub id: String,
    /// 提交时间（Unix 毫秒）。
    pub created_at_ms: u64,
    /// 超时时刻（Unix 毫秒）。到点未决 = 拒绝。
    pub expires_at_ms: u64,
    /// 计划类型（如 `organize` / `tag_apply` / `batch_rename`）。
    pub kind: String,
    /// 给用户看的一句话摘要（如「移动 12 个文件到 D:\Archive」）。
    pub summary: String,
    /// 受影响的文件数。
    pub affected_count: usize,
    /// 详细步骤（JSON，GUI 展开显示）。
    pub plan: serde_json::Value,
    /// 提交者标识（AI 客户端名）。
    pub client: String,
    /// 撤销信息是否可用（GUI 显示「可撤销」徽标）。
    pub undo_available: bool,
}

/// 审批结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalResult {
    /// 对应的请求 id。
    pub id: String,
    /// 决定。
    pub decision: Decision,
    /// 决定时间（Unix 毫秒）。
    pub decided_at_ms: u64,
    /// 用户备注（可选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 默认审批目录：`%LOCALAPPDATA%\FindX\approvals`。
pub fn default_root() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("FindX").join("approvals"))
}

/// 审批队列的文件系统视图。
pub struct ApprovalQueue {
    root: PathBuf,
}

impl ApprovalQueue {
    /// 在 `root` 下使用队列。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 默认位置。
    pub fn default_location() -> Option<Self> {
        default_root().map(Self::new)
    }

    fn pending_dir(&self) -> PathBuf {
        self.root.join("pending")
    }

    fn decided_dir(&self) -> PathBuf {
        self.root.join("decided")
    }

    /// 提交一个审批请求（MCP 侧调用）。
    ///
    /// 返回请求 id。写失败返回 Err（调用方应告知 AI「无法提交审批」，
    /// 而不是默默执行）。
    ///
    /// **重复 id 会报错而不是覆盖**：覆盖会让用户只看到一个计划，
    /// 另一个静默消失。
    pub fn submit(&self, req: &ApprovalRequest) -> std::io::Result<()> {
        let dir = self.pending_dir();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.json", sanitize_id(&req.id)));
        if path.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("审批请求 id 已存在: {}", req.id),
            ));
        }
        let body = serde_json::to_string_pretty(req)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        // 原子写：先 .tmp 再 rename，避免 GUI 读到半个文件。
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// 列出全部待审批请求（GUI 侧调用）。
    ///
    /// 已过期的条目也会返回——GUI 需要显示它们并标记「已超时」，
    /// 让用户知道 AI 曾请求过什么（这是审计价值的一部分）。
    pub fn list_pending(&self) -> Vec<ApprovalRequest> {
        read_all(&self.pending_dir())
    }

    /// 取出未过期的待审批请求。
    pub fn list_active(&self, now_ms: u64) -> Vec<ApprovalRequest> {
        let mut v: Vec<ApprovalRequest> = self
            .list_pending()
            .into_iter()
            .filter(|r| r.expires_at_ms > now_ms)
            .collect();
        // 新的在前（用户最关心刚提交的）。
        v.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms));
        v
    }

    /// 记录审批决定（GUI 侧调用），并从 pending 移除。
    pub fn decide(&self, id: &str, decision: Decision, note: Option<String>) -> std::io::Result<()> {
        let result = ApprovalResult {
            id: id.to_string(),
            decision,
            decided_at_ms: now_ms(),
            note,
        };
        let dir = self.decided_dir();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.json", sanitize_id(id)));
        let body = serde_json::to_string_pretty(&result)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &path)?;
        // 从待批里删掉。
        let pending = self.pending_dir().join(format!("{}.json", sanitize_id(id)));
        let _ = std::fs::remove_file(pending);
        Ok(())
    }

    /// 查询某个请求的决定（MCP 侧轮询）。
    ///
    /// - `Some(Ok(decision))`：用户已决定；
    /// - `Some(Err(..))`：读到了但解析失败（当作拒绝处理，安全侧）；
    /// - `None`：还没决定。
    pub fn poll(&self, id: &str) -> Option<Decision> {
        let path = self.decided_dir().join(format!("{}.json", sanitize_id(id)));
        let text = std::fs::read_to_string(&path).ok()?;
        match serde_json::from_str::<ApprovalResult>(&text) {
            Ok(r) => Some(r.decision),
            // 坏文件按拒绝处理：宁可让 AI 失败，也不能在用户没批准时执行。
            Err(_) => Some(Decision::Denied),
        }
    }

    /// 消费掉决定（MCP 读到后删除，避免重复处理）。
    pub fn consume_decision(&self, id: &str) -> Option<Decision> {
        let path = self.decided_dir().join(format!("{}.json", sanitize_id(id)));
        let decision = self.poll(id)?;
        let _ = std::fs::remove_file(path);
        Some(decision)
    }

    /// 清理已过期的待批条目（GUI 启动时调用）。
    ///
    /// 返回清理数量。过期条目的**计划内容**会被保留到 `expired/` 供审计，
    /// 但不再出现在待批列表里。
    pub fn expire_stale(&self, now_ms: u64) -> usize {
        let expired_dir = self.root.join("expired");
        let mut n = 0usize;
        for req in self.list_pending() {
            if req.expires_at_ms <= now_ms {
                let _ = std::fs::create_dir_all(&expired_dir);
                let src = self
                    .pending_dir()
                    .join(format!("{}.json", sanitize_id(&req.id)));
                let dst = expired_dir.join(format!("{}.json", sanitize_id(&req.id)));
                if std::fs::rename(&src, &dst).is_ok() {
                    n += 1;
                }
            }
        }
        n
    }

    /// 队列根目录（测试与诊断用）。
    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// 文件名安全化：id 只允许 `[A-Za-z0-9_-]`，其余替换为 `_`。
///
/// 防止 AI 传来的 id 里带路径分隔符导致写到目录外（路径穿越）。
fn sanitize_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn read_all<T: for<'de> Deserialize<'de>>(dir: &Path) -> Vec<T> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|t| serde_json::from_str::<T>(&t).ok())
        .collect()
}

/// 当前时间（Unix 毫秒）。
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 生成一个唯一请求 id。
///
/// ## 为什么不能只用「时间戳 + 进程号」
///
/// 同一毫秒内连续调用会生成**相同 id**（同一进程、同一毫秒）。
/// 后果：后一个计划覆盖前一个的 pending 文件，用户只看到一个，
/// 另一个静默消失——这是数据丢失级别的 bug，且只在快速连续提交时出现，
/// 测试里表现为「偶发失败」。
///
/// 加一个进程内自增序号即可保证唯一（进程内单调；跨进程由 pid 区分）。
pub fn new_request_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}-{}", now_ms(), std::process::id(), seq)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_queue(tag: &str) -> ApprovalQueue {
        let p = std::env::temp_dir().join(format!(
            "findx2-approvals-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&p).expect("mkdir");
        ApprovalQueue::new(p)
    }

    fn req(id: &str, expires_in_ms: u64) -> ApprovalRequest {
        let now = now_ms();
        ApprovalRequest {
            id: id.into(),
            created_at_ms: now,
            expires_at_ms: now + expires_in_ms,
            kind: "organize".into(),
            summary: "移动 12 个文件到 D:\\Archive".into(),
            affected_count: 12,
            plan: serde_json::json!([{"from":"C:\\a.txt","to":"D:\\Archive\\a.txt"}]),
            client: "claude-desktop/1.0".into(),
            undo_available: true,
        }
    }

    #[test]
    fn submit_then_list_roundtrip() {
        let q = tmp_queue("roundtrip");
        let r = req("r1", 60_000);
        q.submit(&r).expect("submit");
        let pending = q.list_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].summary, "移动 12 个文件到 D:\\Archive");
        assert_eq!(pending[0].affected_count, 12);
        let _ = std::fs::remove_dir_all(q.root());
    }

    #[test]
    fn decide_writes_result_and_removes_pending() {
        let q = tmp_queue("decide");
        q.submit(&req("r1", 60_000)).expect("submit");
        q.decide("r1", Decision::Approved, Some("可以".into()))
            .expect("decide");
        assert!(q.list_pending().is_empty(), "待批应被移除");
        assert_eq!(q.poll("r1"), Some(Decision::Approved));
        let _ = std::fs::remove_dir_all(q.root());
    }

    #[test]
    fn poll_returns_none_until_decided() {
        let q = tmp_queue("poll");
        q.submit(&req("r1", 60_000)).expect("submit");
        assert_eq!(q.poll("r1"), None, "未决定时 poll 应为 None");
        let _ = std::fs::remove_dir_all(q.root());
    }

    #[test]
    fn consume_decision_removes_it_so_it_is_handled_once() {
        let q = tmp_queue("consume");
        q.submit(&req("r1", 60_000)).expect("submit");
        q.decide("r1", Decision::Denied, None).expect("decide");
        assert_eq!(q.consume_decision("r1"), Some(Decision::Denied));
        assert_eq!(q.consume_decision("r1"), None, "第二次应已消费");
        let _ = std::fs::remove_dir_all(q.root());
    }

    #[test]
    fn corrupt_decision_file_is_treated_as_denied() {
        // 安全侧默认：读不懂的决定 = 不批准。
        let q = tmp_queue("corrupt");
        q.submit(&req("r1", 60_000)).expect("submit");
        let dir = q.root().join("decided");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("r1.json"), "{broken").expect("write");
        assert_eq!(q.poll("r1"), Some(Decision::Denied));
        let _ = std::fs::remove_dir_all(q.root());
    }

    #[test]
    fn list_active_filters_expired_and_sorts_newest_first() {
        let q = tmp_queue("active");
        let mut old = req("old", 60_000);
        old.created_at_ms = now_ms() - 10_000;
        let mut new = req("new", 60_000);
        new.created_at_ms = now_ms();
        let expired = req("expired", 0);
        q.submit(&old).expect("submit old");
        q.submit(&new).expect("submit new");
        q.submit(&expired).expect("submit expired");

        let active = q.list_active(now_ms());
        assert_eq!(active.len(), 2, "过期的不应出现在活跃列表");
        assert_eq!(active[0].id, "new", "最新的在前");
        let _ = std::fs::remove_dir_all(q.root());
    }

    #[test]
    fn expire_stale_moves_entries_to_expired_dir() {
        let q = tmp_queue("expire");
        q.submit(&req("e1", 0)).expect("submit");
        assert_eq!(q.expire_stale(now_ms()), 1);
        assert!(q.list_pending().is_empty());
        assert!(q.root().join("expired").join("e1.json").exists());
        let _ = std::fs::remove_dir_all(q.root());
    }

    #[test]
    fn ids_with_path_separators_cannot_escape_the_directory() {
        // 路径穿越防护：AI 传来的 id 不可信。
        let q = tmp_queue("traversal");
        let mut r = req("../../evil", 60_000);
        r.id = "../../evil".into();
        q.submit(&r).expect("submit");
        // 文件必须落在 pending 目录内。
        let pending = q.pending_dir();
        let files: Vec<_> = std::fs::read_dir(&pending)
            .expect("read pending")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files.len(), 1);
        assert!(!files[0].contains(".."), "文件名不应含 ..: {files:?}");
        assert!(!files[0].contains('/') && !files[0].contains('\\'));
        let _ = std::fs::remove_dir_all(q.root());
    }

    #[test]
    fn decision_semantics_are_fail_closed() {
        // 只有 Approved 允许执行——这是安全模型的地基。
        assert!(Decision::Approved.allows_execution());
        assert!(!Decision::Denied.allows_execution());
        assert!(!Decision::TimedOut.allows_execution());
        assert!(!Decision::Dismissed.allows_execution());
    }

    #[test]
    fn missing_directory_lists_as_empty_not_error() {
        let q = ApprovalQueue::new(std::env::temp_dir().join("findx2-approvals-does-not-exist"));
        assert!(q.list_pending().is_empty());
        assert_eq!(q.poll("x"), None);
    }
}
