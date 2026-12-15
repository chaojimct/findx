//! 目录局部性探测：把「同目录连续 open」和「跨目录 open」分开计时。
//!
//! 想回答的问题：冷 open 的十几毫秒，是花在**目录树遍历**（每个路径组件一次
//! 目录索引查找），还是每文件固定的其他成本（安全上下文、实时扫描）？
//!
//! - 若同目录明显更快 → 目录遍历主导，那么用 FRN 直读（OpenFileById）绕开
//!   路径解析就是数量级收益。
//! - 若两边一样慢 → 换条路（比如给实时防护加排除），OpenFileById 救不了。
//!
//! 免提权。用法：
//! ```text
//! dir_locality_probe.exe C:\ProgramData\FindX\index.bin E 200 0 4
//! ```

use std::collections::HashMap;
use std::io::Read;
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
    let per_set: usize = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(200);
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
    // 用样本尾部，避开别的探测刚读过的那批（缓存会骗人）。
    let tail = &cand[cand.len() * 4 / 5..];

    let mut by_dir: HashMap<&str, Vec<&str>> = HashMap::new();
    for p in tail {
        let dir = match p.rfind('\\') {
            Some(i) => &p[..i],
            None => continue,
        };
        by_dir.entry(dir).or_default().push(p.as_str());
    }
    let (&hot_dir, hot_items) = match by_dir
        .iter()
        .filter(|(_, v)| v.len() >= per_set)
        .max_by_key(|(_, v)| v.len())
    {
        Some(x) => x,
        None => return Err(format!("尾部样本里没有 ≥{per_set} 个文件的目录").into()),
    };

    // 跨目录组：每目录尽量只取一个文件。
    let mut cross: Vec<&str> = Vec::new();
    let mut taken: HashMap<&str, usize> = HashMap::new();
    'outer: for round in 0..64 {
        for (d, v) in by_dir.iter() {
            if *d == hot_dir {
                continue;
            }
            if let Some(p) = v.get(round) {
                cross.push(p);
                taken.insert(d, round);
                if cross.len() >= per_set {
                    break 'outer;
                }
            }
        }
    }

    let same: Vec<&str> = hot_items.iter().take(per_set).copied().collect();
    eprintln!(
        "[locality] 同目录组 {} 个（目录 {}），跨目录组 {} 个（{} 个目录）",
        same.len(),
        hot_dir,
        cross.len(),
        taken.len()
    );

    let time = |paths: &[&str]| -> (f64, usize) {
        let mut buf = vec![0u8; 1 << 16];
        let mut ok = 0usize;
        let t = Instant::now();
        for p in paths {
            if let Ok(mut f) = std::fs::File::open(*p) {
                ok += 1;
                while let Ok(k) = f.read(&mut buf) {
                    if k == 0 {
                        break;
                    }
                }
            }
        }
        (t.elapsed().as_secs_f64(), ok)
    };

    // 先测跨目录（更容易冷），再测同目录。
    let (tc, okc) = time(&cross);
    let (ts, oks) = time(&same);
    println!(
        "跨目录 : {tc:6.1}s（{:.2}ms/篇，成功{okc}）",
        tc * 1000.0 / okc.max(1) as f64
    );
    println!(
        "同目录 : {ts:6.1}s（{:.2}ms/篇，成功{oks}）",
        ts * 1000.0 / oks.max(1) as f64
    );
    println!(
        "目录遍历省下：{:.2}×（若两组都冷，说明成本不在目录遍历上）",
        tc / ts.max(1e-9)
    );
    Ok(())
}