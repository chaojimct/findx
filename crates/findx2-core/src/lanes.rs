//! X6 搜索 lane 隔离。
//!
//! 名字搜索与内容索引构建 / 大查询各自使用独立的有界线程池：
//! - 搜索 lane（本模块）：固定 `FINDX_SEARCH_THREADS` 或 CPU 核数一半（1..=8）个线程，
//!   避免后台内容构建或大查询把全局 rayon 线程池占满后拖慢交互式名字搜索；
//! - 内容构建 lane：由 `findx2-content` 自己的抽取线程池负责（不复用搜索 lane）。
//!
//! 通过 [`run_search_lane`] 把一次完整查询（扫描 / 排序 / 构页）投递到搜索 lane；
//! 在 lane 内部调用的 rayon `par_iter` 会自动落在该 lane 的工作线程上。

use std::sync::OnceLock;

use rayon::ThreadPool;

/// 覆盖搜索 lane 线程数的环境变量（正整数；缺省按 CPU 核数自适应）。
pub const SEARCH_LANE_ENV: &str = "FINDX_SEARCH_THREADS";

/// 搜索 lane 的线程名前缀（便于诊断与测试确认任务确实跑在 lane 上）。
pub const SEARCH_LANE_THREAD_PREFIX: &str = "findx-search-";

fn configured_threads() -> usize {
    if let Ok(raw) = std::env::var(SEARCH_LANE_ENV) {
        if let Ok(n) = raw.trim().parse::<usize>() {
            if n > 0 {
                return n.clamp(1, 32);
            }
        }
    }
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    (cores / 2).clamp(1, 8)
}

/// 搜索 lane 的全局线程池（首次调用时惰性创建）。
pub fn search_pool() -> &'static ThreadPool {
    static POOL: OnceLock<ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = configured_threads();
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("{SEARCH_LANE_THREAD_PREFIX}{i}"))
            .build()
            .expect("创建搜索 lane 线程池失败")
    })
}

/// 搜索 lane 当前线程数。
pub fn search_lane_threads() -> usize {
    search_pool().current_num_threads()
}

/// 在搜索 lane 中执行一个闭包并等待结果。
///
/// 只用于搜索热路径；不要在闭包里再调用 `run_search_lane`（同一线程池重入
/// 会排队等待自己，可能死锁）。查询内部按需使用的 rayon 并行迭代器会继承
/// 当前 lane，不会落到全局线程池。
pub fn run_search_lane<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    search_pool().install(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn search_lane_runs_on_dedicated_threads() {
        let names = run_search_lane(|| {
            rayon::join(
                || std::thread::current().name().map(str::to_owned),
                || std::thread::current().name().map(str::to_owned),
            )
        });
        for name in [names.0, names.1] {
            let name = name.expect("lane worker should have a name");
            assert!(
                name.starts_with(SEARCH_LANE_THREAD_PREFIX),
                "搜索任务应运行在搜索 lane，实际线程：{name}"
            );
        }
        assert_eq!(search_lane_threads(), configured_threads());
        assert!((1..=32).contains(&search_lane_threads()));
    }

    #[test]
    fn search_lane_survives_nested_rayon_and_panics_are_local() {
        use rayon::prelude::*;
        let sum: usize = run_search_lane(|| (0..10_000usize).into_par_iter().sum());
        assert_eq!(sum, 49_995_000);

        let err = std::panic::catch_unwind(|| {
            run_search_lane(|| panic!("boom in lane"));
        });
        assert!(err.is_err());
        // 一次 panic 不影响后续查询进入 lane。
        std::thread::sleep(Duration::from_millis(10));
        let ok = run_search_lane(|| 7usize);
        assert_eq!(ok, 7);
    }
}