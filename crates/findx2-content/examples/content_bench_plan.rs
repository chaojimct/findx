use std::collections::BTreeMap;
use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let src = Path::new(&args[1]);
    let mut store = findx2_core::load_store_auto(src)?;
    let mut policy = findx2_core::policy_io::load_or_migrate(src, &[]);
    if std::env::args().any(|a| a == "--defaults") {
        policy = findx2_core::policy::IndexPolicy::with_defaults();
    }
    store.excluded_dirs = policy.legacy_excluded_dirs();
    store.set_policy(policy).map_err(findx2_core::Error::Platform)?;
    let vols = findx2_content::build_vols(&store);
    let compiled = findx2_content::compiled_policy_for_store(&store);
    let mut st = findx2_content::BuildStats::default();
    let items = findx2_content::plan_range_from_store(&store, &vols, 0, store.entries.len(), &mut st, &compiled);

    if let Some(pos) = std::env::args().position(|a| a == "--build") {
        let vol_filter: Option<String> = std::env::args()
            .position(|a| a == "--vol")
            .and_then(|p| std::env::args().nth(p + 1));
        let n: usize = std::env::args().nth(pos + 1).and_then(|v| v.parse().ok()).unwrap_or(1500);
        let out = std::env::args().nth(pos + 2).unwrap_or_else(|| "bench-content-docs".into());
        let klass: u8 = std::env::args()
            .position(|a| a == "--class")
            .and_then(|p| std::env::args().nth(p + 1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut docs: Vec<_> = items
            .iter()
            .filter(|i| findx2_content::plan_class(&i.path) == klass)
            .filter(|i| match &vol_filter {
                Some(v) => i.path.to_ascii_lowercase().starts_with(&v.to_ascii_lowercase()),
                None => true,
            })
            .cloned()
            .collect();
        println!("[build] vol_filter={:?} matching={}", vol_filter, docs.len());
        let step = (docs.len() / n).max(1);
        let shift: usize = std::env::args()
            .position(|a| a == "--shift")
            .and_then(|p| std::env::args().nth(p + 1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        // 旋转步长错开样本，避免后一轮吃到前一轮的文件缓存（HDD 冷读才是真实）。
        let mut it = docs.into_iter().skip(shift % step.max(1)).step_by(step);
        docs = (&mut it).take(n).collect();
        let bytes: u64 = docs.iter().map(|i| i.size).sum();
        println!("\n[build] docs sample n={} bytes={:.1}MB", docs.len(), bytes as f64 / 1048576.0);
        let dir = std::path::PathBuf::from(&out);
        if dir.exists() { let _ = std::fs::remove_dir_all(&dir); }
        let threads = std::env::args()
            .position(|a| a == "--threads")
            .and_then(|p| std::env::args().nth(p + 1))
            .and_then(|v| v.parse::<usize>().ok());
        if let Some(n) = threads {
            // 让批量口吃与真实服务一致：覆盖 rayon 线程数。
            std::env::set_var("FINDX_EXTRACT_THREADS", n.to_string());
        }
        println!("\\n[build] threads={:?}", threads);
        let t = std::time::Instant::now();
        let mut bst = findx2_content::BuildStats::default();
        let docs_built =
            findx2_content::build_from_plan(&docs, &dir, true, &mut bst, true, threads, |_| true)?;
        let secs = t.elapsed().as_secs_f64();
        println!(
            "[build] stages: extract(thread-sum)={:.1}s stat={:.1}s send(wait-index)={:.1}s index={:.1}s commit={:.1}s open={:.2}s finish={:.2}s tail={:.2}s dedup_hits={} bulk_reads={} bulk_MB={:.1} bulk_fallbacks={}",
            bst.extract_us as f64 / 1e6,
            bst.stat_us as f64 / 1e6,
            bst.send_us as f64 / 1e6,
            bst.index_us as f64 / 1e6,
            bst.commit_us as f64 / 1e6,
            bst.open_us as f64 / 1e6,
            bst.finish_us as f64 / 1e6,
            bst.tail_us as f64 / 1e6,
            bst.dedup_hits,
            bst.bulk_reads,
            bst.bulk_bytes as f64 / 1048576.0,
            bst.bulk_fallbacks,
        );
        println!(
            "[build] {:.1}s = {:.1} docs/s; extracted={} skipped={} failed={} docs={} textMB={:.1} idxMB={:.1}",
            secs,
            docs.len() as f64 / secs,
            bst.extracted,
            bst.skipped,
            bst.failed,
            docs_built,
            bst.bytes as f64 / 1048576.0,
            std::fs::read_dir(&dir)
                .map(|rd| {
                    rd.flatten()
                        .filter_map(|e| e.metadata().ok())
                        .map(|m| m.len())
                        .sum::<u64>()
                })
                .unwrap_or(0) as f64
                / 1048576.0
        );
    }
    if std::env::args().any(|a| a == "--dups") {
        use std::collections::HashMap;
        let mut by_key: HashMap<(&str, u64), Vec<&str>> = HashMap::new();
        let mut by_path: HashMap<&str, usize> = HashMap::new();
        let mut zero_frn = 0u64;
        for it in &items {
            if it.frn == 0 {
                zero_frn += 1;
            }
            let g = by_key
                .entry((it.volume_key.as_str(), it.frn))
                .or_default();
            if g.len() < 4 {
                g.push(it.path.as_str());
            }
            *by_path.entry(it.path.as_str()).or_insert(0) += 1;
        }
        let extra_key: u64 = items.len() as u64 - by_key.len() as u64;
        let extra_path: u64 = items.len() as u64 - by_path.len() as u64;
        println!(
            "dup by (vol,frn): extra={} keys={} zero_frn={} | dup by path: extra={} paths={}",
            extra_key,
            by_key.len(),
            zero_frn,
            extra_path,
            by_path.len()
        );
        let mut shown = 0;
        for ((vol, frn), paths) in &by_key {
            if paths.len() > 1 && shown < 6 {
                println!("  key {}:{} -> {:?}", vol, frn, paths);
                shown += 1;
            }
        }
    }

    let total_bytes: u64 = items.iter().map(|i| i.size).sum();
    println!(
        "entries={} candidates={} skipped={} failed={} bytes={:.1}GB",
        store.entries.len(), items.len(), st.skipped, st.failed, total_bytes as f64 / 1073741824.0
    );
    println!("vols={:?}", vols);

    let mut by_ext: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut by_vol: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut by_dir: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut buckets: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    const JUNK: &[&str] = &[
        "vendor", "dist", "build", "site-packages", ".venv", "venv", "obj", ".git", "node_modules",
        "bower_components", "logs", "log", "cache", "caches", "packages", "third_party", "thirdparty",
        "external", "libs", "sdk", "ndk", ".gradle", ".m2", ".nuget", "envs", ".cargo", ".rustup",
        "backup", "backups", "bak", "temp", "tmp", ".tmp", "download", "downloads", ".idea", ".vs",
        "pods", "carthage", "gems", "jre", "jdk", "python", "python3", "lib", "include", "share",
    ];
    for it in &items {
        let ext = it.path.rsplit('.').next().unwrap_or("none").to_ascii_lowercase();
        let ext = if ext.len() > 12 || ext.contains('\\') { "none".to_string() } else { ext };
        let e = by_ext.entry(ext).or_default();
        e.0 += 1;
        e.1 += it.size;
        let v = by_vol.entry(it.volume_key.clone()).or_default();
        v.0 += 1;
        v.1 += it.size;
        let lower = it.path.to_ascii_lowercase();
        let mut hit = String::new();
        for seg in lower.split('\\') {
            if JUNK.contains(&seg) {
                hit = seg.to_string();
                break;
            }
        }
        if !hit.is_empty() {
            let d = by_dir.entry(hit).or_default();
            d.0 += 1;
            d.1 += it.size;
        }
        let b = match it.size {
            0..=4095 => "0-4KB",
            4096..=65535 => "4-64KB",
            65536..=1048575 => "64KB-1MB",
            1048576..=16777215 => "1-16MB",
            _ => "16MB+",
        };
        let bb = buckets.entry(b).or_default();
        bb.0 += 1;
        bb.1 += it.size;
    }
    // 只统计「排除依赖/缓存目录后」的构成
    {
        const DEP: &[&str] = &["node_modules", ".git", ".svn", ".hg", "__pycache__", "site-packages", ".venv", "venv", "bower_components", ".gradle", ".cargo", ".rustup", ".nuget", ".m2", ".pnpm-store", ".yarn", ".next", ".nuxt", ".svelte-kit", ".parcel-cache", ".turbo", ".cache", ".idea", ".vs", "obj", ".tox", "dist-packages"];
        let mut keep: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        let mut kf = 0u64;
        let mut kb = 0u64;
        for it in &items {
            let lower = it.path.to_ascii_lowercase();
            let dep = lower.split('\\').any(|seg| DEP.contains(&seg));
            if dep { continue; }
            let ext = it.path.rsplit('.').next().unwrap_or("none").to_ascii_lowercase();
            let ext = if ext.len() > 12 || ext.contains('\\') { "none".to_string() } else { ext };
            let e = keep.entry(ext).or_default();
            e.0 += 1; e.1 += it.size;
            kf += 1; kb += it.size;
        }
        println!("\n=== 排除依赖/缓存目录后：{kf} files, {:.2}GB ===", kb as f64 / 1073741824.0);
        let mut v: Vec<_> = keep.into_iter().collect();
        v.sort_by(|a, b| b.1 .1.cmp(&a.1 .1));
        let mut cum = 0u64;
        for (k, (n, b)) in v.iter().take(30) {
            cum += *n;
            println!("{k:8} {n:9} files  {:8.2}GB cum={n:9}", b / 1073741824);
        }
    }
    let mut exts: Vec<_> = by_ext.into_iter().collect();
    exts.sort_by(|a, b| b.1 .1.cmp(&a.1 .1));
    println!("\n=== top extensions by bytes ===");
    for (k, (n, b)) in exts.iter().take(25) {
        println!("{k:8} {n:9} files  {:8.2}GB  avg {:8}", b / 1073741824, b / n.max(&1));
    }
    let docs: Vec<_> = items.iter().filter(|i| findx2_content::plan_class(&i.path) == 0).collect();
    let docs_bytes: u64 = docs.iter().map(|i| i.size).sum();
    let code_bytes: u64 = total_bytes - docs_bytes;
    println!(
        "\n=== phases === docs(phase0) {} files {:.2}GB | code(phase1) {} files {:.2}GB",
        docs.len(),
        docs_bytes as f64 / 1073741824.0,
        items.len() - docs.len(),
        code_bytes as f64 / 1073741824.0
    );
    println!("\n=== by volume ===");
    for (k, (n, b)) in &by_vol {
        println!("{k:12} {n:9} files  {:8.2}GB", b / 1073741824);
    }
    println!("\n=== junk-ish parent dirs ===");
    let mut dirs: Vec<_> = by_dir.into_iter().collect();
    dirs.sort_by(|a, b| b.1 .1.cmp(&a.1 .1));
    let mut junk_files = 0u64;
    let mut junk_bytes = 0u64;
    for (k, (n, b)) in dirs.iter().take(20) {
        println!("{k:16} {n:9} files  {:8.2}GB", b / 1073741824);
    }
    for (_, (n, b)) in &dirs {
        junk_files += n;
        junk_bytes += b;
    }
    println!("junk-ish total: {junk_files} files, {:.2}GB", junk_bytes as f64 / 1073741824.0);
    println!("\n=== phase1 (code) size buckets ===");
    for limit in [256u64, 512, 1024, 2048, 4096, 8192, 16384] {
        let n = items
            .iter()
            .filter(|i| findx2_content::plan_class(&i.path) == 1 && i.size < limit)
            .count();
        let b: u64 = items
            .iter()
            .filter(|i| findx2_content::plan_class(&i.path) == 1 && i.size < limit)
            .map(|i| i.size)
            .sum();
        println!("code <{limit:>6}B: {n:8} files  {:.2}GB", b as f64 / 1073741824.0);
    }
    println!("\n=== size buckets ===");
    for (k, (n, b)) in &buckets {
        println!("{k:10} {n:9} files  {:8.2}GB", b / 1073741824);
    }
    Ok(())
}