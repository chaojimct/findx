//! F1 首启基准：空目录 → 首建（可选）→ 逐段打点 → JSON/Markdown 友好输出。
//!
//! 用法：
//!   findx2 first-run-bench --output <dir>/index.bin -v C:
//!   findx2 first-run-bench --output <已有索引>/index.bin --skip-build
//!
//! 打点：首建墙钟（扫描 + 写 v7 分段 + trigram 边车）、加载耗时、条目/目录数、
//! trigram 是否就绪、若干查询的 P50/P95、进程 RSS（Windows）。

use clap::Args;
use findx2_core::{load_store_auto, ParsedQuery, QueryParser, SearchEngine, SearchOptions, V6Layout};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Args)]
pub struct FirstRunBenchArgs {
    /// 卷，如 `C:`（首建时可用；与 --volumes 二选一）
    #[arg(short, long)]
    pub volume: Option<String>,
    /// 多卷，如 `C:,D:`
    #[arg(long, value_delimiter = ',')]
    pub volumes: Option<Vec<String>>,
    /// index 输出路径（v7 分段目录会落在 `<output>.v6/`）
    #[arg(short, long)]
    pub output: PathBuf,
    /// 跳过首建，只测已有索引的加载与搜索
    #[arg(long, default_value_t = false)]
    pub skip_build: bool,
    /// 基准查询（可重复）；省略时用默认集
    #[arg(long = "query")]
    pub queries: Vec<String>,
    /// 每个查询重复次数（取 P50/P95）
    #[arg(long, default_value_t = 7)]
    pub runs: usize,
    /// 关闭拼音（默认开启，与 GUI 一致）
    #[arg(long, default_value_t = true)]
    pub pinyin: bool,
}

fn dir_size(p: &std::path::Path) -> u64 {
    let mut n = 0u64;
    let Ok(rd) = std::fs::read_dir(p) else { return 0 };
    for ent in rd.flatten() {
        let path = ent.path();
        if path.is_dir() {
            n += dir_size(&path);
        } else if let Ok(m) = ent.metadata() {
            n += m.len();
        }
    }
    n
}

#[cfg(windows)]
fn rss_bytes() -> Option<u64> {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb).is_ok() {
            Some(pmc.WorkingSetSize as u64)
        } else {
            None
        }
    }
}

#[cfg(not(windows))]
fn rss_bytes() -> Option<u64> {
    None
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

pub fn run_first_run_bench(a: FirstRunBenchArgs) -> findx2_core::Result<()> {
    let mut report = serde_json::Map::new();
    report.insert("output".into(), serde_json::json!(a.output.display().to_string()));
    let rss0 = rss_bytes();
    report.insert("rss_start_mb".into(), serde_json::json!(rss0.map(|b| b as f64 / 1048576.0)));

    let mut build_ms: Option<u128> = None;
    if !a.skip_build {
        let policy = findx2_core::policy::IndexPolicy::with_defaults();
        let t0 = Instant::now();
        #[cfg(windows)]
        {
            findx2_windows::build_full_disk_index(
                &a.output,
                false,
                4,
                None,
                a.volume.clone(),
                a.volumes.clone(),
                policy,
            )
            .map_err(|e| findx2_core::Error::Platform(format!("首建失败: {e}")))?;
        }
        #[cfg(not(windows))]
        {
            let _ = policy;
            return Err(findx2_core::Error::Platform("first-run-bench 首建目前仅在 Windows 上实现；其它平台请用 --skip-build".into()));
        }
        let ms = t0.elapsed().as_millis();
        build_ms = Some(ms);
        eprintln!("[first-run-bench] build_total={ms}ms rss={:?}MB", rss_bytes().map(|b| b as f64 / 1048576.0));
    }
    report.insert("build_ms".into(), serde_json::json!(build_ms));
    let rss_build = rss_bytes();
    report.insert("rss_after_build_mb".into(), serde_json::json!(rss_build.map(|b| b as f64 / 1048576.0)));

    let layout = V6Layout::for_index(&a.output);
    let has_v7 = layout.manifest_exists();
    let v5_bytes = std::fs::metadata(&a.output).map(|m| m.len()).unwrap_or(0);
    let v7_bytes = dir_size(&layout.dir);
    report.insert("v7_manifest".into(), serde_json::json!(has_v7));
    report.insert("v5_index_bytes".into(), serde_json::json!(v5_bytes));
    report.insert("v7_dir_bytes".into(), serde_json::json!(v7_bytes));

    let t_load = Instant::now();
    let store = load_store_auto(&a.output)?;
    let load_ms = t_load.elapsed().as_millis();
    let entries = store.entries.len();
    let dirs = store.dirs.len();
    let has_trigram = store.trigram.is_some();
    let pending = store.tri_pending.len();
    report.insert("load_ms".into(), serde_json::json!(load_ms));
    report.insert("entries".into(), serde_json::json!(entries));
    report.insert("dirs".into(), serde_json::json!(dirs));
    report.insert("trigram_ready".into(), serde_json::json!(has_trigram));
    report.insert("tri_pending".into(), serde_json::json!(pending));
    let rss_load = rss_bytes();
    report.insert("rss_after_load_mb".into(), serde_json::json!(rss_load.map(|b| b as f64 / 1048576.0)));

    let engine = SearchEngine::new(store);
    let opt = SearchOptions { allow_pinyin: a.pinyin, ..Default::default() };
    let queries: Vec<String> = if a.queries.is_empty() {
        vec!["kernel32".into(), "weixin".into(), "jisuanqi".into(), "startwith:config".into()]
    } else {
        a.queries.clone()
    };
    let runs = a.runs.max(1);
    let mut q_reports = Vec::new();
    for q in &queries {
        let pq: ParsedQuery = match QueryParser::parse(q) {
            Ok(p) => p,
            Err(e) => {
                q_reports.push(serde_json::json!({"query": q, "error": e.to_string()}));
                continue;
            }
        };
        // 预热一次，避免首次页缓存/线程池冷启动记入样本。
        let _ = engine.search(&pq, &opt);
        let mut samples: Vec<f64> = Vec::with_capacity(runs);
        let mut hits = 0usize;
        let mut total = 0u32;
        for _ in 0..runs {
            let t = Instant::now();
            match engine.search(&pq, &opt) {
                Ok((h, tot)) => {
                    samples.push(t.elapsed().as_secs_f64() * 1000.0);
                    hits = h.len();
                    total = tot;
                }
                Err(e) => {
                    q_reports.push(serde_json::json!({"query": q, "error": e.to_string()}));
                    samples.clear();
                    break;
                }
            }
        }
        if samples.is_empty() {
            continue;
        }
        samples.sort_by(|x, y| x.partial_cmp(y).unwrap());
        q_reports.push(serde_json::json!({
            "query": q,
            "runs": runs,
            "p50_ms": percentile(&samples, 0.5),
            "p95_ms": percentile(&samples, 0.95),
            "min_ms": samples[0],
            "max_ms": samples[samples.len() - 1],
            "hits": hits,
            "total": total,
        }));
    }
    report.insert("queries".into(), serde_json::Value::Array(q_reports));
    let rss_end = rss_bytes();
    report.insert("rss_after_search_mb".into(), serde_json::json!(rss_end.map(|b| b as f64 / 1048576.0)));
    report.insert("timestamp".into(), serde_json::json!(chrono::Local::now().to_rfc3339()));

    let v = serde_json::Value::Object(report);
    println!("{}", serde_json::to_string_pretty(&v)?);
    eprintln!(
        "[first-run-bench] entries={entries} dirs={dirs} build={:?}ms load={load_ms}ms trigram={has_trigram} v7={v7_bytes}B v5={v5_bytes}B",
        build_ms
    );
    Ok(())
}
