//! 空闲工作集归还（对齐 WinShun IdleTrim 思路）。
//!
//! 文件索引/占用树的大列现在落在文件映射页上（不计私有工作集），但被访问过的
//! 页仍留在进程工作集里。服务连续 30 秒没有 IPC 活动后调用 `EmptyWorkingSet`，
//! 把这些页转入 standby（系统内存紧张时可立即回收，下次搜索按需缺页再读），
//! 让 Argus/任务管理器看到的常驻内存回落到几十 MB 量级；随后有请求立刻 `touch()`
//! 取消空闲态，最多每 60 秒归还一次，避免和后台工作线程反复抢页。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const IDLE_BEFORE_TRIM_MS: u64 = 30_000;
const MIN_TRIM_INTERVAL_MS: u64 = 60_000;

static LAST_ACTIVITY_MS: AtomicU64 = AtomicU64::new(0);
static LAST_TRIM_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 记录一次外部（IPC/GUI）活动。轻量：单个 Relaxed 原子写。
pub fn touch() {
    LAST_ACTIVITY_MS.store(now_ms(), Ordering::Relaxed);
}

/// 启动空闲归还看门狗（服务进程生命周期内常驻）。
pub fn start_janitor() {
    let _ = std::thread::Builder::new()
        .name("findx2-idle-trim".into())
        .spawn(move || {
            // 启动后先给加载/回填留出窗口，不立即回收。
            touch();
            loop {
                std::thread::sleep(Duration::from_secs(15));
                let now = now_ms();
                let last = LAST_ACTIVITY_MS.load(Ordering::Relaxed);
                if last == 0 || now.saturating_sub(last) < IDLE_BEFORE_TRIM_MS {
                    continue;
                }
                let last_trim = LAST_TRIM_MS.load(Ordering::Relaxed);
                if last_trim != 0 && now.saturating_sub(last_trim) < MIN_TRIM_INTERVAL_MS {
                    continue;
                }
                if findx2_content::guard::priority_search_active() {
                    continue;
                }
                // 内容段常驻内存模式下，EmptyWorkingSet 会把 7GB 私有热页刷回
                // pagefile/standby，下一次查询重新缺页（正是秒级长尾的来源）；跳过回收。
                if findx2_content::content_memory_cache_active() {
                    continue;
                }
                LAST_TRIM_MS.store(now, Ordering::Relaxed);
                findx2_core::mem::trim_working_set();
            }
        });
}