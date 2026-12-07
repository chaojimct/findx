//! 各卷增量监听健康状态（Windows USN / Unix FSEvents·fanotify 共用）。

use std::sync::{Mutex, OnceLock};

fn watch_health() -> &'static Mutex<std::collections::HashMap<String, String>> {
    static HEALTH: OnceLock<Mutex<std::collections::HashMap<String, String>>> = OnceLock::new();
    HEALTH.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

pub(crate) fn set_watch_error(volume_letter: char, err: Option<String>) {
    set_watch_error_id(&volume_letter.to_ascii_uppercase().to_string(), err);
}

pub(crate) fn set_watch_error_id(volume_id: &str, err: Option<String>) {
    if let Ok(mut g) = watch_health().lock() {
        match err {
            Some(msg) => {
                g.insert(volume_id.to_string(), msg);
            }
            None => {
                g.remove(volume_id);
            }
        }
    }
}

pub(crate) fn watch_error_summary() -> Option<String> {
    let g = watch_health().lock().ok()?;
    if g.is_empty() {
        return None;
    }
    let mut items: Vec<String> = g.iter().map(|(k, v)| format!("{k}: {v}")).collect();
    items.sort();
    Some(items.join("; "))
}

/// Shared production/fake-watcher namespace gate. A failed prefix fences all later
/// cursors until explicit watcher reconstruction; it never implies search shutdown.
#[derive(Default)]
pub(crate) struct NamespaceGate { pub blocked: bool }
impl NamespaceGate {
    /// Resolution is an all-or-nothing prefix of apply. Never let a later
    /// checkpoint acknowledge an identity lookup that failed before mutation.
    pub fn prepare(&mut self, volume:u8, prepared:Result<Vec<findx2_core::ChangeEvent>,String>)->Result<Vec<findx2_core::ChangeEvent>,String> {
        if self.blocked {return Err("namespace fenced; explicit restart/recovery required".into());}
        prepared.map_err(|error| {
            self.blocked=true;
            let message=format!("internal namespace resolution failed; cursor retained: {error}");
            set_watch_error(volume as char,Some(message.clone()));message
        })
    }
    pub fn apply(&mut self, engine: &findx2_core::SearchEngine, volume: u8,
        events: &[findx2_core::ChangeEvent], journal_id: u64, next_usn: u64) -> Result<(), String> {
        if self.blocked { return Err("namespace fenced; explicit restart/recovery required".into()); }
        self.apply_bound(engine,volume,events,journal_id,next_usn,None)
    }
    pub fn apply_bound(&mut self,engine:&findx2_core::SearchEngine,volume:u8,events:&[findx2_core::ChangeEvent],journal_id:u64,next_usn:u64,binding:Option<(u64,u32)>)->Result<(),String>{
        if self.blocked{return Err("namespace fenced; explicit restart/recovery required".into());}
        let result=match binding{Some((epoch,serial))=>engine.apply_volume_batch_bound(volume,events,journal_id,next_usn,epoch,serial),None=>engine.apply_volume_batch(volume,events,journal_id,next_usn)};
        match result {
            Ok(()) => {
                // 内容增量跟随（apply 成功后，热路径只做轻量提取）。
                crate::content_index::notify_applied(volume, events);
                // 压缩包条目增量跟随（与 content 同热路径，非压缩包 apply_one 内过滤）。
                crate::archive_index::notify_applied(volume, events);
                set_watch_error(volume as char, engine.has_pending_namespace(volume).then(||
                    format!("missing-parent namespace events pending; durable cursor pinned for restart replay; {}", engine.pending_namespace_diagnostics(volume))));
                Ok(())
            }
            Err(error) => {
                self.blocked = true;
                set_watch_error(volume as char, Some(format!("namespace fenced; cursor retained: {error}")));
                Err(error)
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn test_health_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|p|p.into_inner())
}

/// Exactly one failed prefix is retained. Newer receiver messages/heartbeats must
/// not be consumed until it succeeds or the watcher is explicitly reconstructed.
///
/// 但「永远重试」是错的：`MFT witness unavailable` 这类失败对**已删除的临时目录**
/// 是**永久性**的——USN journal 里残留了它（以及它父目录）的 create 事件，
/// 而那两个 FRN 早已不存在，重试 17 天也不会成功，只会每秒刷一条日志、
/// 让游标永远卡住（生产日志实测累计 2.8 万条）。
///
/// 所以加上尝试上限：超过 `MAX_ATTEMPTS` 就放弃该批次，让调用方走 fence
/// （记录 watch_error + 要求重建），而不是无限重试。
pub(crate) const NAMESPACE_RETRY_LIMIT: u32 = 20;

#[derive(Default)] pub(crate) struct NamespaceRetry<T>{batch:Option<T>,attempts:u32}
impl<T> NamespaceRetry<T>{
 pub fn hold(&mut self,batch:T)->Result<(),String>{if self.batch.is_some(){return Err("retained namespace prefix cannot be overwritten".into());}self.batch=Some(batch);Ok(())}
 pub fn take(&mut self)->Option<T>{self.batch.take()}
 /// 记一次失败尝试；返回 `true` 表示已达上限、应当放弃该批次。
 pub fn record_attempt(&mut self)->bool{self.attempts=self.attempts.saturating_add(1);self.attempts>=NAMESPACE_RETRY_LIMIT}
 /// 成功应用后清空计数，下一批从零开始。
 pub fn reset_attempts(&mut self){self.attempts=0}
 pub fn attempts(&self)->u32{self.attempts}
}
#[cfg(test)] mod namespace_retry_tests{
 use super::*;
 #[test]fn namespace_retry_retains_exact_prefix_and_does_not_consume_newer_cursor(){
  let(tx,rx)=std::sync::mpsc::sync_channel(1);tx.send((vec![3u64],7,30)).unwrap();let mut retry=NamespaceRetry::default();retry.hold((vec![2u64],7,20)).unwrap();
  assert!(retry.hold((vec![99],7,999)).is_err());let first=retry.take().unwrap();assert_eq!(first,(vec![2],7,20));retry.hold(first).unwrap();assert_eq!(retry.take().unwrap(),(vec![2],7,20));assert_eq!(rx.recv().unwrap(),(vec![3],7,30));
 }
 #[test]fn namespace_retry_drops_without_waiting_on_blocked_sender(){
  let(tx,rx)=std::sync::mpsc::sync_channel(1);tx.send(1).unwrap();let w=std::thread::spawn(move||tx.send(2));let mut retry=NamespaceRetry::default();retry.hold(0).unwrap();drop(retry);drop(rx);assert!(w.join().unwrap().is_err());
 }
 /// 永久性失败必须有终点：达到上限后 `record_attempt` 报 true，调用方据此放弃。
 #[test]fn retry_attempts_are_bounded_so_permanent_failures_end(){
  let mut retry:NamespaceRetry<u8>=NamespaceRetry::default();
  for i in 1..NAMESPACE_RETRY_LIMIT{ assert!(!retry.record_attempt(),"第 {i} 次不应达上限"); }
  assert!(retry.record_attempt(),"第 {NAMESPACE_RETRY_LIMIT} 次必须达上限");
  assert_eq!(retry.attempts(),NAMESPACE_RETRY_LIMIT);
 }
 /// 成功应用后计数归零：短暂抖动不该累积成永久放弃。
 #[test]fn successful_apply_resets_attempt_budget(){
  let mut retry:NamespaceRetry<u8>=NamespaceRetry::default();
  for _ in 0..NAMESPACE_RETRY_LIMIT-1{ retry.record_attempt(); }
  retry.reset_attempts();
  assert_eq!(retry.attempts(),0);
  assert!(!retry.record_attempt(),"重置后重新从 1 开始，不该立刻达上限");
 }
}
