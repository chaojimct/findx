//! 占用树的生命周期：懒加载 + 空闲释放。
//!
//! 千万级索引的占用树约 300-400MB。只有用户打开“占用”页时才需要；
//! 启动时若元数据已就绪，就不建；首次 UsageCapabilities 触发后台构建；
//! 最后 N 分钟没有任何占用请求后释放，下次进入再重建。
//!
//! 注意：元数据回填依赖占用树（freshness/coverage）。metadata_ready=false
//! 或 allocated_ready=false 时仍由启动流程立即构建，不走懒加载。

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use findx2_core::SearchEngine;

static LAST_ACCESS_UNIX: AtomicU64 = AtomicU64::new(0);
static INITIALIZING: AtomicBool = AtomicBool::new(false);
static BUDGET: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone)]
pub enum State {
    Ready,
    Initializing,
    Unavailable(String),
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 启动时计算好的占用树预算；懒加载首次构建使用。
pub fn set_budget(bytes: usize) {
    BUDGET.store(bytes, Ordering::Relaxed);
}

pub fn budget() -> usize {
    BUDGET.load(Ordering::Relaxed)
}

pub fn touch() {
    LAST_ACCESS_UNIX.store(now_unix(), Ordering::Relaxed);
}

pub fn mark_active() {
    touch();
}

/// 请求占用树；首次请求会在后台构建，返回 Initializing。
pub fn request(engine: &Arc<SearchEngine>) -> State {
    touch();
    if engine.usage_available() {
        return State::Ready;
    }
    if !INITIALIZING.swap(true, Ordering::AcqRel) {
        let e = engine.clone();
        let spawned = std::thread::Builder::new()
            .name("findx2-usage-init".into())
            .spawn(move || {
                let budget = budget().max(e.usage_budget());
                if let Err(err) = e.enable_usage(budget) {
                    let msg = format!(
                        "占用树按需构建失败（budget={budget}）：{err}"
                    );
                    tracing::error!("{msg}");
                    #[cfg(windows)]
                    crate::win_service::append_service_log(&msg);
                }
                INITIALIZING.store(false, Ordering::Release);
            });
        if let Err(e) = spawned {
            INITIALIZING.store(false, Ordering::Release);
            return State::Unavailable(format!("无法启动占用树构建线程：{e}"));
        }
    }
    if engine.usage_available() {
        State::Ready
    } else if INITIALIZING.load(Ordering::Acquire) {
        State::Initializing
    } else {
        State::Unavailable(
            engine
                .usage_error_snapshot()
                .unwrap_or_else(|| "占用统计不可用".into()),
        )
    }
}

/// 启动空闲释放看门狗。idle_minutes=0 表示不释放。
pub fn start_janitor(engine: Arc<SearchEngine>, idle_minutes: u64) {
    if idle_minutes == 0 {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("findx2-usage-idle".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_secs(60));
            if INITIALIZING.load(Ordering::Acquire) || !engine.usage_available() {
                continue;
            }
            let (meta_ok, alloc_ok) = {
                let g = engine.index_store();
                (g.metadata_ready, g.allocated_ready)
            };
            // 回填/元数据未就绪时绝不释放：回填依赖占用树。
            if !meta_ok || !alloc_ok {
                continue;
            }
            let last = LAST_ACCESS_UNIX.load(Ordering::Relaxed);
            if last == 0 {
                continue;
            }
            let idle = now_unix().saturating_sub(last);
            if idle >= idle_minutes.saturating_mul(60) {
                engine.release_usage();
                LAST_ACCESS_UNIX.store(0, Ordering::Relaxed);
                let msg = format!(
                    "占用树空闲 {} 分钟，已释放（下次打开占用页自动重建）",
                    idle_minutes
                );
                tracing::info!("{msg}");
                #[cfg(windows)]
                crate::win_service::append_service_log(&msg);
            }
        });
}

/// 从环境变量读取空闲释放分钟数；默认 10。
pub fn configured_idle_minutes() -> u64 {
    std::env::var("FINDX_USAGE_IDLE_MINUTES")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(10)
}
