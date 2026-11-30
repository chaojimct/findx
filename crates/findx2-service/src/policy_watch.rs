//! `.gitignore` 变更监听：去抖后重新编译策略，并对现有索引做子树增删。
//!
//! 这里不重新扫盘：`SearchEngine::update_policy` 会对比旧/新 matcher，
//! 只对现有条目打墓碑/复活，并返回全文/压缩包需要增删的条目。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use findx2_core::{ChangeEvent, SearchEngine};

static GENERATION: AtomicU64 = AtomicU64::new(0);

/// USN 批量 apply 后调用；命中 `.gitignore` 时启动/唤醒去抖线程。
pub(crate) fn notify_applied(engine: Arc<SearchEngine>, events: &[ChangeEvent]) {
    let touched = events.iter().any(|ev| match ev {
        ChangeEvent::Create { entry } => entry.name.eq_ignore_ascii_case(".gitignore"),
        ChangeEvent::CreatePending { name, .. } => name.eq_ignore_ascii_case(".gitignore"),
        ChangeEvent::Rename { new_name, .. } => new_name.eq_ignore_ascii_case(".gitignore"),
        ChangeEvent::DataOrMeta { .. } | ChangeEvent::Delete { .. } => false,
    });
    // DataOrMeta/Delete 没有名字：按 FRN 反查仍在索引里的条目。
    let touched = touched
        || events.iter().any(|ev| {
            let frn = match ev {
                ChangeEvent::Delete { file_id } | ChangeEvent::DataOrMeta { file_id, .. } => {
                    Some(*file_id)
                }
                _ => None,
            };
            let Some(frn) = frn else {
                return false;
            };
            let g = engine.index_store();
            g.frn_to_entry
                .get(&frn)
                .and_then(|idx| g.entries.get(*idx as usize))
                .and_then(|e| g.name_str(e).ok())
                .is_some_and(|name| name.eq_ignore_ascii_case(".gitignore"))
        });
    if !touched {
        return;
    }
    let gen = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    std::thread::Builder::new()
        .name("findx2-policy-debounce".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(900));
            // 期间又有变更：让最后一次的线程处理。
            if GENERATION.load(Ordering::Relaxed) != gen {
                return;
            }
            let policy = engine.index_store().policy.clone();
            match engine.update_policy(policy) {
                Ok(delta) => {
                    tracing::info!(
                        "`.gitignore` 变更已应用：文件 +{}/-{}，全文 +{}/-{}，压缩包 +{}/-{}",
                        delta.file_included.len(),
                        delta.file_excluded.len(),
                        delta.content_included.len(),
                        delta.content_excluded.len(),
                        delta.archive_included.len(),
                        delta.archive_excluded.len()
                    );
                    crate::content_index::spawn_policy_delta(engine.clone(), delta.clone());
                    if !delta.archive_excluded.is_empty() || !delta.archive_included.is_empty() {
                        crate::archive_index::on_policy_changed();
                    }
                }
                Err(e) => tracing::warn!("`.gitignore` 变更应用失败：{e}"),
            }
        })
        .ok();
}
