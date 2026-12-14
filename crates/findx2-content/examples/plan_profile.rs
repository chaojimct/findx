//! 规划阶段开销剖析：`plan_range_from_store` 每条约 0.5ms，单线程跑 300 万条
//! 就是半小时——这比读盘和分词加起来还贵。这里把单条成本拆成
//! 「拼路径 / 转小写 / 策略匹配」，找出真正的热项。
//!
//! 用法：
//! ```text
//! cargo run --release -p findx2-content --example plan_profile -- C:\ProgramData\FindX\index.bin 500000
//! ```

use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let index = std::path::PathBuf::from(
        args.get(1)
            .cloned()
            .unwrap_or_else(|| r"C:\ProgramData\FindX\index.bin".into()),
    );
    let limit: usize = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(500_000);

    let t = Instant::now();
    let mut store = findx2_core::load_store_auto(&index)?;
    eprintln!(
        "[profile] 载入索引 {} 条 / {} 目录（{:.1}s）",
        store.entries.len(),
        store.dirs.len(),
        t.elapsed().as_secs_f64()
    );
    let policy = findx2_core::policy_io::load_or_migrate(&index, &[]);
    store.excluded_dirs = policy.legacy_excluded_dirs();
    store.set_policy(policy).map_err(findx2_core::Error::Platform)?;
    let vols = findx2_content::build_vols(&store);
    let compiled = findx2_content::compiled_policy_for_store(&store);
    eprintln!("[profile] 卷: {:?}", vols);

    let n = limit.min(store.entries.len());

    // 1) 端到端：整段规划
    let mut st = findx2_content::BuildStats::default();
    let t = Instant::now();
    let items = findx2_content::plan_range_from_store(&store, &vols, 0, n, &mut st, &compiled);
    let total = t.elapsed();
    eprintln!(
        "[profile] plan_range_from_store {} 条 → 产出 {} 条（跳过 {}），合计 {:.2}s = {:.1} µs/条 = {:.0} 条/s",
        n,
        items.len(),
        st.skipped,
        total.as_secs_f64(),
        total.as_secs_f64() * 1e6 / n as f64,
        n as f64 / total.as_secs_f64()
    );

    // 2) 分步：只统计会进入候选的那些条目（跳过的不值得优化）
    let (mut t_path, mut t_lower, mut t_policy, mut t_vol) = (0f64, 0f64, 0f64, 0f64);
    let mut acc = 0usize;
    for idx in 0..n {
        let Ok(p) = store.entry_display_path(idx) else { continue };
        let t0 = Instant::now();
        let _ = &p;
        t_path += t0.elapsed().as_secs_f64();

        let t0 = Instant::now();
        let pl = p.to_lowercase();
        t_lower += t0.elapsed().as_secs_f64();

        let t0 = Instant::now();
        let _ = compiled.is_excluded(&p, findx2_core::policy::Scope::Content);
        t_policy += t0.elapsed().as_secs_f64();

        let t0 = Instant::now();
        let mut best = 0usize;
        for (pre, _) in vols.iter() {
            if !pre.is_empty() && pl.starts_with(pre) && pre.len() >= best {
                best = pre.len();
            }
        }
        t_vol += t0.elapsed().as_secs_f64();
        acc += 1;
    }
    let per = |v: f64| v * 1e6 / acc.max(1) as f64;
    eprintln!(
        "[profile] 分步（{} 条有路径的条目）：拼路径 {:.2} µs · to_lowercase {:.2} µs · 策略匹配 {:.2} µs · 卷前缀扫描 {:.2} µs",
        acc,
        per(t_path),
        per(t_lower),
        per(t_policy),
        per(t_vol)
    );
    Ok(())
}