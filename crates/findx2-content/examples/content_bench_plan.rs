use std::collections::{BTreeMap, HashMap};
use std::path::Path;

fn vol_of_path(p: &str) -> u8 {
    p.as_bytes()
        .first()
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or(0)
}

fn load_lcn_tables() -> HashMap<u8, HashMap<u64, u64>> {
    let cache_dir = std::path::PathBuf::from(
        std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into()),
    )
    .join("FindX");
    let mut tables: HashMap<u8, HashMap<u64, u64>> = HashMap::new();
    for letter in [b'C', b'D', b'E'] {
        let p = cache_dir.join(format!("lcn-cache-{}.bin", letter as char));
        if let Ok(bytes) = std::fs::read(&p) {
            if bytes.len() > 16 && &bytes[0..8] == b"FXLNMAP1" {
                let cnt = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
                if bytes.len() == 16 + cnt * 16 {
                    let mut m = HashMap::with_capacity(cnt);
                    for k in 0..cnt {
                        let off = 16 + k * 16;
                        let frn = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
                        let lcn = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
                        m.insert(frn, lcn);
                    }
                    tables.insert(letter, m);
                }
            }
        }
    }
    tables
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--winshun-caps") {
        findx2_content::set_size_limit_profile(findx2_content::SizeLimitProfile::WinShun);
        println!("[limits] profile=winshun (general=2MB code=1MB data=2MB document=50MB)");
    }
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
    if std::env::args().any(|a| a == "--plan-order") {
        // 直接跑服务侧重建使用的两段函数：plan_order_from_store + sort_order_entries_by_lcn。
        // 只读生产 index.bin 与 LCN 缓存，验证整轮全局物理序在 13.6M 条目真实索引上的
        // 候选规模、阶段分布、命中率、排序前后结果与耗时。
        let tables = load_lcn_tables();
        let t_plan = std::time::Instant::now();
        let desc = findx2_content::plan_order_from_store(
            &store,
            &vols,
            0,
            store.entries.len(),
            &compiled,
            &tables,
        );
        let plan_secs = t_plan.elapsed().as_secs_f64();
        let total = desc.len();
        let raw_hits = desc
            .iter()
            .filter(|e| e.lcn.is_some())
            .count();
        let mut p0 = Vec::new();
        let mut p1 = Vec::new();
        for &e in &desc {
            if e.phase == 0 {
                p0.push(e);
            } else {
                p1.push(e);
            }
        }
        let t_sort = std::time::Instant::now();
        findx2_content::sort_order_entries_by_lcn(&mut p0);
        findx2_content::sort_order_entries_by_lcn(&mut p1);
        let sort_secs = t_sort.elapsed().as_secs_f64();
        let phase_stats = |v: &[findx2_content::PlanOrderEntry]| {
            let hits = v.iter().filter(|e| e.lcn.is_some()).count();
            let mut vols: BTreeMap<char, usize> = BTreeMap::new();
            for e in v {
                *vols.entry(e.volume as char).or_default() += 1;
            }
            let strictly_sorted = v.windows(2).all(|w| {
                (w[0].volume, w[0].lcn.unwrap_or(u64::MAX), w[0].idx)
                    <= (w[1].volume, w[1].lcn.unwrap_or(u64::MAX), w[1].idx)
            });
            (v.len(), hits, vols, strictly_sorted)
        };
        let (n0, h0, v0, s0) = phase_stats(&p0);
        let (n1, h1, v1, s1) = phase_stats(&p1);
        if let Some(probe_pos) = args.iter().position(|a| a == "--slice-probe") {
            // 诊断指定有序分片的候选构成，区分规划阶段失败与真正抽取失败。
            // 用法：--slice-probe <phase>:<start>:<end>（如 1:300000:400000）
            let spec = args
                .get(probe_pos + 1)
                .map(String::as_str)
                .unwrap_or("1:300000:400000");
            let mut parts = spec.split(':');
            let phase: usize = parts.next().and_then(|v| v.parse().ok()).unwrap_or(1);
            let start: usize = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            let end: usize = parts.next().and_then(|v| v.parse().ok()).unwrap_or(start + 100_000);
            let list = if phase == 0 { &p0 } else { &p1 };
            let start = start.min(list.len());
            let end = end.min(list.len());
            let indices: Vec<usize> = list[start..end].iter().map(|e| e.idx).collect();
            let mut probe_st = findx2_content::BuildStats::default();
            let items = findx2_content::plan_indices_from_store(
                &store, &vols, &indices, &mut probe_st, &compiled,
            );
            println!(
                "[slice-probe] phase={} range={}..{} indices={} plan_scanned={} plan_skipped={} plan_failed={} items={}",
                phase, start, end, indices.len(),
                probe_st.scanned, probe_st.skipped, probe_st.failed, items.len(),
            );
            let mut raw_path_err = 0usize;
            let mut raw_vol_miss = 0usize;
            let mut raw_dirs = 0usize;
            let mut roots: BTreeMap<String, usize> = BTreeMap::new();
            let mut exts: BTreeMap<String, usize> = BTreeMap::new();
            let mut miss_samples = Vec::new();
            for &idx in &indices {
                if idx >= store.entries.len() { continue; }
                let e = &store.entries[idx];
                if e.is_dir_entry() || e.is_deleted() { raw_dirs += 1; continue; }
                match store.entry_display_path(idx) {
                    Err(_) => raw_path_err += 1,
                    Ok(p) => {
                        let pl = p.to_lowercase();
                        let matched = vols.iter().any(|(pre, _)| !pre.is_empty() && pl.starts_with(pre));
                        if !matched {
                            raw_vol_miss += 1;
                            if miss_samples.len() < 3 { miss_samples.push(p.clone()); }
                        }
                        let mut segs = pl.split(['\\', '/']);
                        let root = format!("{}/{}/{}",
                            segs.next().unwrap_or(""),
                            segs.next().unwrap_or(""),
                            segs.next().unwrap_or(""));
                        *roots.entry(root.clone()).or_default() += 1;
                        let ext = Path::new(&pl).extension().and_then(|s| s.to_str()).unwrap_or("(none)").to_string();
                        *exts.entry(ext).or_default() += 1;
                    }
                }
            }
            let mut top = |m: BTreeMap<String, usize>| {
                let mut v: Vec<_> = m.into_iter().collect();
                v.sort_by(|a, b| b.1.cmp(&a.1));
                v.into_iter().take(8).collect::<Vec<_>>()
            };
            println!(
                "[slice-probe] raw path_err={} vol_miss={} dirs/deleted={} miss_samples={:?}",
                raw_path_err, raw_vol_miss, raw_dirs, miss_samples,
            );
            println!("[slice-probe] top_roots={:?}", top(roots));
            println!("[slice-probe] top_exts={:?}", top(exts));
        }
        let total_bytes: u64 = desc.iter().map(|e| store.entries[e.idx].size as u64).sum();
        let p0_bytes: u64 = desc
            .iter()
            .filter(|e| e.phase == 0)
            .map(|e| store.entries[e.idx].size as u64)
            .sum();
        let p1_bytes = total_bytes.saturating_sub(p0_bytes);
        println!(
            "[plan-order] bytes={:.1}GB phase0={:.1}GB phase1={:.1}GB",
            total_bytes as f64 / 1073741824.0,
            p0_bytes as f64 / 1073741824.0,
            p1_bytes as f64 / 1073741824.0
        );
        println!(
            "[plan-order] entries={} candidates={} lcn_hits={} ({:.1}%) plan={:.2}s sort={:.2}s total={:.2}s",
            store.entries.len(),
            total,
            raw_hits,
            raw_hits as f64 * 100.0 / total.max(1) as f64,
            plan_secs,
            sort_secs,
            plan_secs + sort_secs,
        );
        println!(
            "[plan-order] phase0={} hits={} vols={:?} sorted={} | phase1={} hits={} vols={:?} sorted={}",
            n0, h0, v0, s0, n1, h1, v1, s1
        );
        // 相邻候选文件起点 LCN 间距分布（4K 簇）：预取合并读只桥接小间隙，
        // 用真实分布决定 gap 阈值，避免为小文件读出几十倍空洞。
        for (label, list) in [("phase0", &p0), ("phase1", &p1)] {
            let thresholds = [0u64, 1, 4, 16, 64, 256];
            let mut bridged = [0u64; 6];
            let mut gap_bytes = [0u64; 6];
            let mut total_bytes = 0u64;
            let mut prev: Option<(u8, u64, u64)> = None;
            for e in list.iter() {
                let Some(lcn) = e.lcn else {
                    prev = None;
                    continue;
                };
                let size = store.entries[e.idx].size as u64;
                total_bytes += size;
                if let Some((pv, pl, pe)) = prev {
                    if pv == e.volume && lcn >= pe {
                        let gap = lcn - pe;
                        for (ti, &t) in thresholds.iter().enumerate() {
                            if gap <= t {
                                bridged[ti] += size;
                                gap_bytes[ti] += gap * 4096;
                            }
                        }
                    }
                }
                let clusters_est = size.div_ceil(4096).max(1);
                prev = Some((e.volume, lcn, lcn.saturating_add(clusters_est)));
            }
            let pct = |v: u64| if total_bytes == 0 { 0.0 } else { v as f64 * 100.0 / total_bytes as f64 };
            println!(
                "[plan-gap] {} total={:.1}MB bridged_bytes by gap clusters {:?}: {:?}",
                label,
                total_bytes as f64 / 1048576.0,
                thresholds,
                thresholds.iter().zip(bridged.iter()).map(|(t, b)| (*t, format!("{:.1}%", pct(*b)))).collect::<Vec<_>>()
            );
            println!(
                "[plan-gap] {} extra_gap_MB by threshold: {:?}",
                label,
                thresholds.iter().zip(gap_bytes.iter()).map(|(t, g)| (*t, g / 1048576)).collect::<Vec<_>>()
            );
        }
        println!(
            "[plan-order] tables={:?}",
            tables
                .iter()
                .map(|(k, m)| (*k as char, m.len()))
                .collect::<Vec<_>>()
        );
        return Ok(());
    }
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
        if std::env::args().any(|a| a == "--rich-only") {
            docs.retain(|i| {
                let ext = Path::new(&i.path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default();
                !findx2_content::bulk::bytes_extractable(&ext)
            });
        }
        println!("[build] vol_filter={:?} matching={}", vol_filter, docs.len());
        let dense_n: Option<usize> = std::env::args()
            .position(|a| a == "--dense")
            .and_then(|p| std::env::args().nth(p + 1))
            .and_then(|v| v.parse().ok());
        if let Some(dense_n) = dense_n.filter(|&v| v > 0) {
            // 稠密物理窗口：真实全量重建候选占磁盘文件的大头，相邻候选的 LCN
            // 接近连续；随机抽样（seed）只取千分之一，LCN 之间仍是巨大空洞，
            // 无法反映全量重建的顺序读收益。这里按整卷 LCN 排序后取连续窗口，
            // 可在非管理员 FileId 模式下近似测真实全量密度下的冷读吞吐。
            let tables = load_lcn_tables();
            docs.sort_by_cached_key(|i| {
                let v = vol_of_path(&i.path);
                let lcn = tables
                    .get(&v)
                    .and_then(|m| m.get(&i.frn))
                    .copied()
                    .unwrap_or(u64::MAX);
                (v, lcn)
            });
            let at: usize = std::env::args()
                .position(|a| a == "--dense-at")
                .and_then(|p| std::env::args().nth(p + 1))
                .and_then(|v| v.parse().ok())
                .unwrap_or(500)
                .min(1000);
            let max_start = docs.len().saturating_sub(dense_n);
            let start = max_start * at / 1000;
            let end = (start + dense_n).min(docs.len());
            let first_key = docs.get(start).map(|i| {
                let v = vol_of_path(&i.path);
                (v, tables.get(&v).and_then(|m| m.get(&i.frn)).copied())
            });
            let last_key = docs.get(end.saturating_sub(1)).map(|i| {
                let v = vol_of_path(&i.path);
                (v, tables.get(&v).and_then(|m| m.get(&i.frn)).copied())
            });
            println!(
                "[build] dense_window n={} at={} start={}..{} max_start={} first={:?} last={:?}",
                end - start,
                at,
                start,
                end,
                max_start,
                first_key,
                last_key
            );
            docs = docs.into_iter().skip(start).take(dense_n).collect();
        }
        let step = (docs.len() / n).max(1);
        let shift: usize = std::env::args()
            .position(|a| a == "--shift")
            .and_then(|p| std::env::args().nth(p + 1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let seed: Option<u64> = std::env::args()
            .position(|a| a == "--seed")
            .and_then(|p| std::env::args().nth(p + 1))
            .and_then(|v| v.parse().ok());
        if dense_n.is_some() {
            // 已按物理窗口选好样本，不再随机抽样。
        } else if let Some(seed) = seed {
            // 确定性随机抽样：不同 seed 得到互不重叠的冷样本，避免上轮文件缓存干扰。
            fn hash_path(path: &str, seed: u64) -> u64 {
                let mut h = seed ^ 0xcbf29ce484222325;
                for &b in path.as_bytes() {
                    h ^= b as u64;
                    h = h.wrapping_mul(0x100000001b3);
                }
                h
            }
            docs.sort_by_key(|i| hash_path(&i.path, seed));
            docs.truncate(n);
        } else {
            // 旋转步长错开样本，避免后一轮吃到前一轮的文件缓存（HDD 冷读才是真实）。
            let mut it = docs.into_iter().skip(shift % step.max(1)).step_by(step);
            docs = (&mut it).take(n).collect();
        }
        let order: String = std::env::args()
            .position(|a| a == "--order")
            .and_then(|p| std::env::args().nth(p + 1))
            .unwrap_or_else(|| "none".into());
        if order != "none" {
            if order == "path" {
                findx2_content::sort_plan_for_locality(&mut docs);
            } else {
                let tables = load_lcn_tables();
                let hit = docs
                    .iter()
                    .filter(|i| {
                        let l = vol_of_path(&i.path);
                        tables.get(&l).map(|m| m.contains_key(&i.frn)).unwrap_or(false)
                    })
                    .count();
                println!(
                    "[build] order={order} lcn_tables={:?} hit={}/{} ({:.1}%)",
                    tables.iter().map(|(k, v)| (*k as char, v.len())).collect::<Vec<_>>(),
                    hit,
                    docs.len(),
                    hit as f64 * 100.0 / docs.len().max(1) as f64
                );
                if order == "global" {
                    docs.sort_by_key(|i| {
                        let v = vol_of_path(&i.path);
                        let lcn = tables.get(&v).and_then(|m| m.get(&i.frn)).copied();
                        (v, lcn.unwrap_or(u64::MAX), i.path.clone())
                    });
                } else {
                    findx2_content::sort_plan_by_lcn(&mut docs, &tables);
                }
            }
        }
        let bytes: u64 = docs.iter().map(|i| i.size).sum();
        println!("\n[build] docs sample n={} bytes={:.1}MB", docs.len(), bytes as f64 / 1048576.0);
        if std::env::args().any(|a| a == "--bulk-probe") {
            let session = findx2_content::bulk::BulkSession::new();
            let mut ok = 0usize;
            let mut reasons: std::collections::BTreeMap<String, usize> =
                std::collections::BTreeMap::new();
            let mut ok_bytes = 0u64;
            let t_probe = std::time::Instant::now();
            for (idx, d) in docs.iter().enumerate() {
                if idx < 5 {
                    println!(
                        "[build] probe sample path={} frn={} size={} attrs=0x{:x} mtime={}",
                        d.path, d.frn, d.size, d.attrs, d.mtime
                    );
                }
                let Some(root) = findx2_content::bulk::drive_root(&d.path) else {
                    *reasons.entry("non_drive".into()).or_default() += 1;
                    continue;
                };
                match session.fetch(
                    &root,
                    d.frn,
                    &d.path,
                    d.size,
                    findx2_content::bulk::win_attrs_from_packed(d.attrs),
                    d.mtime,
                ) {
                    findx2_content::bulk::BulkFetch::Read(b) => {
                        ok += 1;
                        ok_bytes += b.len() as u64;
                    }
                    findx2_content::bulk::BulkFetch::Fallback(r) => {
                        *reasons.entry(r.to_string()).or_default() += 1;
                    }
                }
            }
            println!(
                "[build] bulk_probe ok={}/{} bytes={:.1}MB elapsed={:.1}s reasons={:?}",
                ok,
                docs.len(),
                ok_bytes as f64 / 1048576.0,
                t_probe.elapsed().as_secs_f64(),
                reasons
            );
        }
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
        let auto = findx2_content::BuildConfig::auto();
        println!(
            "[build] auto_extract_threads={} batch={} queue={}",
            auto.extract_threads,
            auto.batch,
            auto.queue
        );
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
        // 按格式拆开：判断卡在 pdfium 池 / IFilter 池 / 纯文本读盘。
        let mut per_ext: Vec<(&String, &(u64, u64))> = bst.per_ext.iter().collect();
        per_ext.sort_by_key(|(_, (_, us))| std::cmp::Reverse(*us));
        for (kind, (n, us)) in per_ext {
            println!(
                "[build] per_ext {kind}: {} 篇 · 线程累计 {:.2}s · {:.1} ms/篇",
                n,
                *us as f64 / 1e6,
                if *n > 0 { *us as f64 / 1000.0 / *n as f64 } else { 0.0 }
            );
        }
        let mut reasons: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for r in &bst.bulk_fallback_reasons {
            *reasons.entry(r.as_str()).or_default() += 1;
        }
        if !reasons.is_empty() {
            println!("[build] bulk_fallback_reasons(sample)={:?}", reasons);
        }
        if std::env::args().any(|a| a == "--show-fails") {
            for s in bst.failed_samples.iter().take(40) {
                println!("[fail] {s}");
            }
        }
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