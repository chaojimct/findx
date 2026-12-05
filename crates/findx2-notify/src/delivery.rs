//! 投递：把 `Notice` 送到用户眼前，失败则落盘等下次补发。
//!
//! ## 降级链
//!
//! ```text
//! 托盘气泡（NIF_INFO）
//!   └─ 失败/无托盘 → 落盘 pending.jsonl（下次启动补发）
//! ```
//!
//! ## 为什么不直接上 WinRT Toast
//!
//! Toast 需要快捷方式带 `System.AppUserModel.ID`，当前安装器没有写这个属性，
//! 调了也静默不显示。而 `NIF_INFO` 复用现有托盘图标，Win10/11 上 Shell 会
//! 自动把它渲染成 Toast 并进通知中心（可回看），**零安装器改动**。
//! Toast 作为后续升级路径，接口已经预留（[`Notifier`]）。
//!
//! ## 为什么不在这里弹窗
//!
//! 审批请求走 GUI 的审批队列（用户可见、可批量处理），不在这里模态打断。

use crate::model::Notice;
use std::io::Write;
use std::path::{Path, PathBuf};

/// 投递结果。调用方据此决定是否落盘。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// 已通过系统通知展示。
    Shown,
    /// 已落盘，等待下次补发（附落盘路径）。
    Deferred {
        /// `pending.jsonl` 的完整路径。
        path: PathBuf,
    },
    /// 展示失败且落盘也失败（磁盘满/无权限）。只记日志，不 panic。
    Dropped {
        /// 失败原因（含展示与落盘两段）。
        reason: String,
    },
}

/// 通知投递器。
///
/// 实现方只关心「怎么把一条 Notice 显示出来」；去重、合并、落盘补发
/// 都在 [`crate::Dispatcher`] 里，与平台无关。
pub trait Notifier: Send + Sync {
    /// 展示一条通知。`Ok(())` 表示已交给系统，不代表用户一定看到了。
    fn show(&self, notice: &Notice) -> Result<(), String>;

    /// 是否有可用的展示通道。没有时 Dispatcher 直接落盘，避免无谓尝试。
    fn available(&self) -> bool;
}

/// 落盘补发队列（`pending.jsonl`）。
///
/// 格式：每行一个 `Notice` 的 JSON。追加写；补发成功后整文件重写（去掉已发的）。
/// 用 JSONL 而不是单个 JSON 数组，是为了「追加不用读全文件」——
/// 通知量小，但崩溃时不会留下半个数组导致整个文件报废。
pub struct Spool {
    path: PathBuf,
}

impl Spool {
    /// 在 `dir` 下创建落盘队列（文件名为 `pending.jsonl`）。
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join("pending.jsonl"),
        }
    }

    /// 落盘文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 追加一条待补发通知。失败不 panic（通知丢了也不能让主流程崩）。
    pub fn append(&self, notice: &Notice) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let line = serde_json::to_string(notice)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(f, "{line}")?;
        f.flush()?;
        Ok(())
    }

    /// 读出全部待补发通知。坏行跳过（不能因为一行坏数据丢掉其余）。
    pub fn load(&self) -> Vec<Notice> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<Notice>(l).ok())
            .collect()
    }

    /// 重写文件，只保留仍待补发的。空列表则删除文件。
    pub fn retain(&self, keep: &[Notice]) -> std::io::Result<()> {
        if keep.is_empty() {
            match std::fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        } else {
            let mut buf = String::new();
            for n in keep {
                let line = serde_json::to_string(n)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                buf.push_str(&line);
                buf.push('\n');
            }
            // 原子写：先写 .tmp 再 rename，避免崩溃留下半个文件。
            let tmp = self.path.with_extension("jsonl.tmp");
            std::fs::write(&tmp, buf)?;
            std::fs::rename(&tmp, &self.path)?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NoticeKind;

    fn tmpdir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "findx2-notify-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&p).expect("create tmpdir");
        p
    }

    #[test]
    fn spool_roundtrips_notices() {
        let dir = tmpdir("roundtrip");
        let spool = Spool::new(&dir);
        let a = Notice::new(NoticeKind::IndexBuildComplete, "建库完成", "C: 120 万");
        let b = Notice::new(NoticeKind::OperationFailed, "失败", "权限不足");
        spool.append(&a).expect("append a");
        spool.append(&b).expect("append b");

        let loaded = spool.load();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0], a);
        assert_eq!(loaded[1], b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_lines_are_skipped_not_fatal() {
        let dir = tmpdir("badline");
        let spool = Spool::new(&dir);
        let good = Notice::new(NoticeKind::Other, "好", "ok");
        spool.append(&good).expect("append");
        // 手工塞一行坏数据。
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(spool.path())
            .expect("open");
        writeln!(f, "{{not json").expect("write bad");
        drop(f);

        let loaded = spool.load();
        assert_eq!(loaded.len(), 1, "坏行应被跳过");
        assert_eq!(loaded[0], good);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retain_rewrites_and_removes_when_empty() {
        let dir = tmpdir("retain");
        let spool = Spool::new(&dir);
        let a = Notice::new(NoticeKind::Other, "a", "1");
        let b = Notice::new(NoticeKind::Other, "b", "2");
        spool.append(&a).expect("append a");
        spool.append(&b).expect("append b");

        spool.retain(std::slice::from_ref(&b)).expect("retain b");
        let loaded = spool.load();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0], b);

        spool.retain(&[]).expect("retain empty");
        assert!(!spool.path().exists(), "清空后应删除文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_loads_as_empty_not_error() {
        let dir = tmpdir("missing");
        let spool = Spool::new(&dir);
        assert!(spool.load().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
