//! 并发探测：同一批「每个目录一个文件」的冷样本，用不同线程数去 open+read。
//!
//! 为什么测这个：跨目录冷 open 是 33.7ms/篇，而目录项进缓存后只要 0.15ms。也就是说
//! 成本是「等一次随机读」——这种延迟最适合用并发去藏。单线程 30 篇/s，如果 32 并发能
//! 到几百篇/s，那加速比优化任何单次调用都便宜。
//!
//! 四组样本互不重叠（每组都冷），各组用不同线程数。
//! 免提权。用法：
//! ```text
//! concurrency_probe.exe C:\ProgramData\FindX\index.bin E 400 0 4
//! ```

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let index = std::path::PathBuf::from(
        args.get(1)
            .cloned()
            .unwrap_or_else(|| r"C:\ProgramData\FindX\index.bin".into()),
    );
    let letter = args
        .get(2)
        .and_then(|s| s.chars().next())
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('E');
    let per_set: usize = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(400);
    let min_kb: u64 = args.get(4).and_then(|v| v.parse().ok()).unwrap_or(0);
    let max_kb: u64 = args.get(5).and_then(|v| v.parse().ok()).unwrap_or(4);

    let mut store = findx2_core::load_store_auto(&index)?;
    let policy = findx2_core::policy_io::load_or_migrate(&index, &[]);
    store.excluded_dirs = policy.legacy_excluded_dirs();
    store
        .set_policy(policy)
        .map_err(findx2_core::Error::Platform)?;
    let vols = findx2_content::build_vols(&store);
    let compiled = findx2_content::compiled_policy_for_store(&store);
    let mut st = findx2_content::BuildStats::default();
    let items = findx2_content::plan_range_from_store(
        &store,
        &vols,
        0,
        store.entries.len(),
        &mut st,
        &compiled,
    );

    let mut cand: Vec<String> = items
        .into_iter()
        .filter(|i| {
            i.path.as_bytes().first().map(|c| c.to_ascii_uppercase()) == Some(letter as u8)
                && i.size >= min_kb * 1024
                && i.size < max_kb * 1024
        })
        .map(|i| i.path)
        .collect();
    cand.sort();

    // 每个目录只取一个文件，凑够 4 组互不重叠的样本（全部跨目录、全部冷）。
    let need = per_set * 4;
    let mut seen: HashMap<&str, ()> = HashMap::new();
    let mut cross: Vec<String> = Vec::new();
    for p in cand.iter() {
        let dir = match p.rfind('\\') {
            Some(i) => &p[..i],
            None => continue,
        };
        if seen.insert(dir, ()).is_none() {
            cross.push(p.clone());
            if cross.len() >= need {
                break;
            }
        }
    }
    if cross.len() < need {
        return Err(format!("只凑到 {} 个跨目录样本，需要 {need}", cross.len()).into());
    }
    eprintln!(
        "[conc] 4 组 × {per_set} 个（互不重叠，每组都是跨目录冷读），窗口 [{min_kb}KB, {max_kb}KB)"
    );

    for (gi, threads) in [1usize, 8, 16, 32].into_iter().enumerate() {
        let set: Vec<String> = cross[gi * per_set..(gi + 1) * per_set].to_vec();
        let set = Arc::new(set);
        let cursor = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        let t = Instant::now();
        for _ in 0..threads {
            let set = Arc::clone(&set);
            let cursor = Arc::clone(&cursor);
            handles.push(std::thread::spawn(move || {
                let mut buf = vec![0u8; 1 << 16];
                let mut bytes = 0u64;
                loop {
                    let i = cursor.fetch_add(1, Ordering::Relaxed);
                    if i >= set.len() {
                        break;
                    }
                    if let Ok(mut f) = std::fs::File::open(&set[i]) {
                        while let Ok(k) = f.read(&mut buf) {
                            if k == 0 {
                                break;
                            }
                            bytes += k as u64;
                        }
                    }
                }
                bytes
            }));
        }
        let bytes: u64 = handles.into_iter().filter_map(|h| h.join().ok()).sum();
        let el = t.elapsed().as_secs_f64();
        println!(
            "{threads:2} 线程 : {el:5.2}s｜{:.1} 篇/s｜{:.2}ms/篇｜{}MB",
            per_set as f64 / el,
            el * 1000.0 / per_set as f64,
            bytes / 1048576
        );
    }
    Ok(())
}