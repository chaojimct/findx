//! 交互搜索优先（S4 / SearchGuard）：内容索引在批边界给交互搜索让路。
//!
//! service 在启动时注入一个探测函数（"当前是否有交互搜索刚发生/正在进行"），
//! 本 crate 不依赖 service，未注入时 `priority_search_active()` 恒为 `false`。
//! 增量 worker 与全量构建的生产者都在批边界调用 `yield_to_search(cap_ms)`：
//! 搜索活跃时小步休眠，搜索静默后自动恢复；`cap_ms` 封顶避免用户持续键入把索引饿死。

use std::sync::OnceLock;
use std::time::{Duration, Instant};

type Probe = Box<dyn Fn() -> bool + Send + Sync + 'static>;

static PRIORITY_PROBE: OnceLock<Probe> = OnceLock::new();

/// 注入（或替换语义上首次注入）交互搜索探测函数；重复调用忽略。
pub fn set_priority_probe(f: impl Fn() -> bool + Send + Sync + 'static) {
    let _ = PRIORITY_PROBE.set(Box::new(f));
}

/// 当前是否应给交互搜索让路（未注入探测函数时恒 `false`）。
#[inline]
pub fn priority_search_active() -> bool {
    PRIORITY_PROBE.get().map(|f| f()).unwrap_or(false)
}

/// 批边界让路：搜索活跃时每 10 ms 复查一次，最多让 `cap_ms`。
///
/// `cap_ms` 要覆盖一次完整的交互查询（含冷查询/宽查询），不能只给几十毫秒：
/// 以前批边界只让 150–200 ms，长查询还在跑时构建线程已经恢复抢盘，导致
/// 构建高峰期查询出现秒级长尾。调用方重载IO处用 1500–3000 ms；持续键入时
/// 每个工作项最多等 cap 后只做一个工作项，再检查再让路，不会把构建永久饿死。
pub fn yield_to_search(cap_ms: u64) {
    if !priority_search_active() {
        return;
    }
    let t0 = Instant::now();
    let cap = Duration::from_millis(cap_ms);
    while priority_search_active() && t0.elapsed() < cap {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 把当前线程降为 Windows 后台模式（`THREAD_MODE_BACKGROUND_BEGIN`）：
/// 同时降低该线程自己的 CPU 优先级与磁盘 I/O 优先级，但**不改变整个进程**的
/// 优先级类。service 的 IPC/查询线程和构建线程在同一进程里，旧实现调用
/// `SetPriorityClass(BELOW_NORMAL_PRIORITY_CLASS)` 把整个服务（连同查询线程）
/// 一起降级，构建高峰期查询反而被自己的构建线程压住。
#[cfg(windows)]
pub fn lower_current_thread_priority() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThread() -> *mut std::ffi::c_void;
        fn SetThreadPriority(h_thread: *mut std::ffi::c_void, n_priority: i32) -> i32;
    }
    // WinBase.h: THREAD_MODE_BACKGROUND_BEGIN = 0x00010000
    const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

#[cfg(not(windows))]
pub fn lower_current_thread_priority() {}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn probe_gates_yield() {
        assert!(!priority_search_active(), "未注入探针时应恒为 false");
        let flag = Arc::new(AtomicBool::new(true));
        let f = flag.clone();
        set_priority_probe(move || f.load(Ordering::Relaxed));
        assert!(priority_search_active());
        let t0 = Instant::now();
        yield_to_search(40);
        let waited = t0.elapsed();
        assert!(waited.as_millis() >= 25 && waited.as_millis() < 250, "让路等待异常: {waited:?}");
        flag.store(false, Ordering::Relaxed);
        assert!(!priority_search_active());
        let t1 = Instant::now();
        yield_to_search(40);
        assert!(t1.elapsed().as_millis() < 20, "探针为 false 时不得休眠");
    }
}