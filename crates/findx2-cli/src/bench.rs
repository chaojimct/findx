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

// ===== W0 基准与零漏检工具（2.8.0-alpha.0） =====

#[derive(Args)]
pub struct SearchBenchArgs {
    /// index.bin 路径
    #[arg(short, long)]
    pub index: PathBuf,
    /// 基准查询（可重复）；省略时用默认集
    #[arg(long = "query")]
    pub queries: Vec<String>,
    /// 每个查询重复次数（取 P50/P95）
    #[arg(long, default_value_t = 7)]
    pub runs: usize,
    /// 启用拼音（默认开启，与 GUI 一致）
    #[arg(long, default_value_t = true)]
    pub pinyin: bool,
}

#[derive(Args)]
pub struct LoadBenchArgs {
    /// index.bin 路径
    #[arg(short, long)]
    pub index: PathBuf,
    /// 重复加载次数（取 min/median）
    #[arg(long, default_value_t = 3)]
    pub runs: usize,
}

#[derive(Args)]
pub struct ContentBenchArgs {
    /// index.bin 路径
    #[arg(short, long)]
    pub index: PathBuf,
    /// 删除旧内容索引后重建
    #[arg(long, default_value_t = false)]
    pub rebuild: bool,
    /// W4：bulk 直读开关覆盖（on / off；缺省用环境变量/默认值）
    #[arg(long)]
    pub bulk: Option<String>,
}

#[derive(Args)]
pub struct VerifyContentArgs {
    /// index.bin 路径
    #[arg(short, long)]
    pub index: PathBuf,
    /// 抽样文本文件数
    #[arg(long, default_value_t = 100)]
    pub sample: usize,
    /// 校验词（可重复）；省略时用默认集
    #[arg(long = "term")]
    pub terms: Vec<String>,
    /// 文本文件大小上限（字节，默认 1 MiB）
    #[arg(long, default_value_t = 1_048_576)]
    pub max_bytes: u64,
}

/// W0：已加载索引上的名字搜索基准（逐查询 P50/P95 + 峰值 RSS）。
pub fn run_search_bench(a: SearchBenchArgs) -> findx2_core::Result<()> {
    let rss0 = rss_bytes();
    let t_load = Instant::now();
    let store = load_store_auto(&a.index)?;
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
    let entries = store.entries.len();
    let dirs = store.dirs.len();
    drop(store);
    let engine = SearchEngine::new(load_store_auto(&a.index)?);
    let rss1 = rss_bytes();
    let queries: Vec<String> = if a.queries.is_empty() {
        vec!["weixin".into(), "jisuanqi".into(), "startwith:config".into(), "w".into()]
    } else {
        a.queries.clone()
    };
    let opt = SearchOptions { allow_pinyin: a.pinyin, ..SearchOptions::default() };
    let mut results = Vec::new();
    for q in &queries {
        let pq = QueryParser::parse(q)?;
        let mut samples = Vec::new();
        let mut total = 0u32;
        let mut hit_count = 0usize;
        let runs = a.runs.max(1);
        for i in 0..runs {
            let t = Instant::now();
            let (hits, tot) = engine.search(&pq, &opt)?;
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            if i == 0 {
                total = tot;
                hit_count = hits.len();
            }
            samples.push(ms);
        }
        samples.sort_by(|x, y| x.total_cmp(y));
        let s = &samples;
        let p50 = percentile(s, 0.50);
        let p95 = percentile(s, 0.95);
        let min = s[0];
        let max = s[s.len() - 1];
        results.push(serde_json::json!({
            "query": q,
            "runs": runs,
            "total": total,
            "returned": hit_count,
            "p50_ms": p50,
            "p95_ms": p95,
            "min_ms": min,
            "max_ms": max,
        }));
    }
    let rss2 = rss_bytes();
    let report = serde_json::json!({
        "index": a.index.display().to_string(),
        "entries": entries,
        "dirs": dirs,
        "load_ms": load_ms,
        "rss_start_mb": rss0.map(|b| b as f64 / 1048576.0),
        "rss_after_load_mb": rss1.map(|b| b as f64 / 1048576.0),
        "rss_after_search_mb": rss2.map(|b| b as f64 / 1048576.0),
        "queries": results,
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into()));
    Ok(())
}

/// W0：冷/热加载基准（重复加载取 min/median + RSS）。
pub fn run_load_bench(a: LoadBenchArgs) -> findx2_core::Result<()> {
    let mut samples = Vec::new();
    let mut entries = 0usize;
    let mut dirs = 0usize;
    for _ in 0..a.runs.max(1) {
        let t = Instant::now();
        let store = load_store_auto(&a.index)?;
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        entries = store.entries.len();
        dirs = store.dirs.len();
        drop(store);
        samples.push(ms);
    }
    samples.sort_by(|x, y| x.total_cmp(y));
    let min = samples[0];
    let median = samples[samples.len() / 2];
    let max = samples[samples.len() - 1];
    let rss = rss_bytes();
    let report = serde_json::json!({
        "index": a.index.display().to_string(),
        "entries": entries,
        "dirs": dirs,
        "runs": a.runs.max(1),
        "min_ms": min,
        "median_ms": median,
        "max_ms": max,
        "rss_mb": rss.map(|b| b as f64 / 1048576.0),
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into()));
    Ok(())
}

/// W0：内容索引首建吞吐基准（docs/s + 阶段统计）。
pub fn run_content_bench(a: ContentBenchArgs) -> findx2_core::Result<()> {
    if let Some(b) = a.bulk.as_deref() {
        let v = match b.trim().to_ascii_lowercase().as_str() {
            "on" | "1" | "true" => "1",
            "off" | "0" | "false" => "0",
            other => {
                eprintln!("--bulk 只接受 on/off，收到 {other}");
                return Err(findx2_core::Error::Platform("invalid --bulk".into()));
            }
        };
        std::env::set_var("FINDX_BULK_READ", v);
    }
    let store = load_store_auto(&a.index)?;
    let cdir = findx2_content::content_dir_for(&a.index);
    let t = Instant::now();
    let stats = findx2_content::build_from_store(&store, &cdir, a.rebuild, |_| true)?;
    let secs = t.elapsed().as_secs_f64();
    let rss = rss_bytes();
    let report = serde_json::json!({
        "index": a.index.display().to_string(),
        "rebuild": a.rebuild,
        "bulk": std::env::var("FINDX_BULK_READ").unwrap_or_else(|_| "default_on".into()),
        "elapsed_s": secs,
        "docs": stats.docs,
        "extracted": stats.extracted,
        "skipped": stats.skipped,
        "failed": stats.failed,
        "dedup_hits": stats.dedup_hits,
        "bulk_reads": stats.bulk_reads,
        "bulk_bytes": stats.bulk_bytes,
        "bulk_fallbacks": stats.bulk_fallbacks,
        "bulk_fallback_reasons": stats.bulk_fallback_reasons,
        "docs_per_s": if secs > 0.0 { stats.docs as f64 / secs } else { 0.0 },
        "rss_mb": rss.map(|b| b as f64 / 1048576.0),
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into()));
    Ok(())
}

/// C4：零漏检验证（抽样文本文件：索引命中 ⇔ 原文含词）。
pub fn run_verify_content(a: VerifyContentArgs) -> findx2_core::Result<()> {
    use std::collections::HashSet;
    let store = load_store_auto(&a.index)?;
    let cidx = findx2_content::open_if_exists(&a.index).ok_or_else(|| {
        findx2_core::Error::Persist("内容索引不存在，先跑 content-index".into())
    })?;
    let terms: Vec<String> = if a.terms.is_empty() {
        vec!["findx".into(), "索引".into(), "测试".into()]
    } else {
        a.terms.clone()
    };
    // 抽样：按条目顺序确定性地挑文本类文件（扩展名白名单，跳过目录/过大文件）。
    let mut files: Vec<(String, String)> = Vec::new();
    let text_exts = ["txt", "md", "log", "rs", "toml", "json", "csv", "xml", "html", "htm", "yml", "yaml"];
    let n = store.entries.len();
    for i in 0..n {
        if files.len() >= a.sample {
            break;
        }
        let Ok(path) = store.entry_display_path(i) else { continue };
        let ext = std::path::Path::new(&path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !text_exts.contains(&ext.as_str()) {
            continue;
        }
        let Ok(md) = std::fs::metadata(&path) else { continue };
        if !md.is_file() || md.len() > a.max_bytes {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else { continue };
        files.push((path, String::from_utf8_lossy(&bytes).into_owned()));
    }
    let engine = SearchEngine::new(load_store_auto(&a.index)?);
    let opt = SearchOptions {
        allow_pinyin: false,
        content: Some(std::sync::Arc::new(cidx)),
        ..SearchOptions::default()
    };
    let mut term_reports = Vec::new();
    let mut total_missing = 0usize;
    let mut total_extra = 0usize;
    for term in &terms {
        let expected: HashSet<&str> = files
            .iter()
            .filter(|(_, body)| body.contains(term.as_str()))
            .map(|(p, _)| p.as_str())
            .collect();
        let pq = QueryParser::parse(&format!("content:{term}"))?;
        let (hits, _total) = engine.search(&pq, &opt)?;
        let indexed: HashSet<&str> = hits
            .iter()
            .map(|h| h.path.as_str())
            .filter(|p| files.iter().any(|(fp, _)| fp == p))
            .collect();
        let missing: Vec<&str> = expected.difference(&indexed).copied().collect();
        let extra: Vec<&str> = indexed.difference(&expected).copied().collect();
        total_missing += missing.len();
        total_extra += extra.len();
        term_reports.push(serde_json::json!({
            "term": term,
            "expected": expected.len(),
            "indexed_in_sample": indexed.len(),
            "missing": missing,
            "extra": extra,
        }));
    }
    let report = serde_json::json!({
        "index": a.index.display().to_string(),
        "files_sampled": files.len(),
        "terms": term_reports,
        "missing_total": total_missing,
        "extra_total": total_extra,
        "ok": total_missing == 0 && total_extra == 0,
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into()));
    if total_missing > 0 || total_extra > 0 {
        return Err(findx2_core::Error::Platform(format!(
            "verify-content 发现漏检 {total_missing} / 误检 {total_extra}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod w0_tests {
    use super::*;
    use findx2_core::{IndexBuilder, RawEntry};
    use std::io::Write;

    fn raw(file_id: u64, parent_id: u64, name: &str, is_dir: bool) -> RawEntry {
        RawEntry {
            file_id, file_id_128: None, parent_id, name: name.to_owned(),
            size: 0, allocated: 0, mtime: 0, ctime: 0, attrs: 0, is_dir,
        }
    }

    #[test]
    fn verify_content_cli_fixture_ok() {
        let case = tempfile::tempdir().unwrap();
        let root = case.path().join("vol");
        std::fs::create_dir(&root).unwrap();
        let docs = [("a.txt", "共享词 alpha"), ("b.txt", "只有 b 自己的词")];
        let mut raws = Vec::new();
        for (i, (name, body)) in docs.iter().enumerate() {
            std::fs::File::create(root.join(name)).unwrap().write_all(body.as_bytes()).unwrap();
            raws.push(raw(3001 + i as u64, 300, name, false));
        }
        let rp = root.display().to_string().replace('\\', "/");
        let store = IndexBuilder::new(0, 1, 1, 1)
            .with_unix_volume("C", rp)
            .build_from_raw(raws, vec![raw(300, 0, "", true)], true)
            .unwrap();
        let index = case.path().join("index.bin");
        findx2_core::save_index_bin(&index, &store).unwrap();
        let store2 = load_store_auto(&index).unwrap();
        let cdir = findx2_content::content_dir_for(&index);
        findx2_content::build_from_store(&store2, &cdir, false, |_| true).unwrap();
        let res = run_verify_content(VerifyContentArgs {
            index,
            sample: 10,
            terms: vec!["共享词".into(), "不存在的词".into()],
            max_bytes: 1_048_576,
        });
        assert!(res.is_ok(), "verify-content 应通过: {res:?}");
    }
}
