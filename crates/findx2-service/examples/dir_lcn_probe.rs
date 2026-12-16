//! 目录位置 A/B：同一批跨目录文件，一组按路径序读，一组按**父目录物理位置**读。
//!
//! 成本模型已经清楚了：冷 open 98% 的时间在路径解析，跨目录 33.7ms/篇、同目录 5.2ms/篇。
//! 那么把「目录」按它在卷上的簇号排一遍，目录项读取就该从随机变成顺序。
//! 这个探针就是在真盘上验证这个假设，而不是等跑完一轮 40 分钟的全量构建。
//!
//! 需要卷句柄（管理员 / SYSTEM）。用法：
//! ```text
//! dir_lcn_probe.exe C:\ProgramData\FindX\index.bin E 400 0 4
//! ```


#[cfg(windows)]
mod imp {
use std::collections::HashMap;
use std::io::Read;
use std::time::Instant;

fn run(paths: &[&str]) -> (f64, usize, u64) {
    let mut buf = vec![0u8; 1 << 16];
    let (mut ok, mut bytes) = (0usize, 0u64);
    let t = Instant::now();
    for p in paths {
        if let Ok(mut f) = std::fs::File::open(*p) {
            ok += 1;
            while let Ok(k) = f.read(&mut buf) {
                if k == 0 {
                    break;
                }
                bytes += k as u64;
            }
        }
    }
    (t.elapsed().as_secs_f64(), ok, bytes)
}

pub fn main() -> Result<(), Box<dyn std::error::Error>> {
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
    let n: usize = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(400);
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

    let mut cand: Vec<(String, u64)> = items
        .into_iter()
        .filter(|i| {
            i.path.as_bytes().first().map(|c| c.to_ascii_uppercase()) == Some(letter as u8)
                && i.size >= min_kb * 1024
                && i.size < max_kb * 1024
                && i.dir_frn != 0
        })
        .map(|i| (i.path, i.dir_frn))
        .collect();
    cand.sort_by(|a, b| a.0.cmp(&b.0));

    // 每个目录一个文件（跨目录），并用「路径哈希」打散后取样本：按字母序取样本会
// 集中在少数几个目录树里，那些目录项早被前面的探测读进缓存，测出来全是热的
// （实测 1.73ms/篇，根本区分不出排序收益）。
    let mut shuffled = cand.clone();
    shuffled.sort_by_key(|(p, _)| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        p.hash(&mut h);
        h.finish()
    });
    let mut seen: HashMap<u64, ()> = HashMap::new();
    let mut cross: Vec<(String, u64)> = Vec::new();
    for (p, dfrn) in shuffled.iter() {
        if seen.insert(*dfrn, ()).is_none() {
            cross.push((p.clone(), *dfrn));
            if cross.len() >= n * 2 {
                break;
            }
        }
    }
    if cross.len() < n * 2 {
        return Err(format!("跨目录样本只凑到 {} 个（需要 {}）", cross.len(), n * 2).into());
    }
    // 两组各取一半，互不重叠：A 组按路径序，B 组按目录位置序。
    let group_a: Vec<(String, u64)> = cross[..n].to_vec();
    let group_b: Vec<(String, u64)> = cross[n..n * 2].to_vec();
    eprintln!("[dir-lcn] 两组各 {n} 个，跨目录、互不重叠");

    let ap: Vec<&str> = group_a.iter().map(|(p, _)| p.as_str()).collect();

    // 免提权模式：不建位置表，直接用**父目录的 FRN** 当排序键。
    // MFT 记录是按分配顺序线性增长的，FRN 序 ≈ 记录在 $MFT 内的物理序，
    // 而目录的索引导出簇通常也紧邻它创建时的位置——所以这可能已经拿到大部分收益，
    // 而且零建表成本、不需要管理员。
    if std::env::var("FINDX_PROBE_FRN_ORDER").is_ok() {
        let mut b: Vec<(&str, u64)> = group_b.iter().map(|(p, d)| (p.as_str(), *d)).collect();
        b.sort_by_key(|(_, d)| *d);
        let bp: Vec<&str> = b.iter().map(|(p, _)| *p).collect();
        let (ta, oka, ba) = run(&ap);
        let (tb, okb, bb) = run(&bp);
        println!(
            "A 路径序   : {ta:6.2}s（{:.2}ms/篇，成功{oka}，{}MB）",
            ta * 1000.0 / oka.max(1) as f64,
            ba / 1048576
        );
        println!(
            "B 目录FRN序: {tb:6.2}s（{:.2}ms/篇，成功{okb}，{}MB）",
            tb * 1000.0 / okb.max(1) as f64,
            bb / 1048576
        );
        println!("提速：{:.2}×（FRN 序，免建表）", ta / tb.max(1e-9));
        return Ok(());
    }

    let t = Instant::now();
    let lcn = findx2_windows::file_lcn_map(&format!("{letter}:\\"))?;
    eprintln!(
        "[dir-lcn] 位置表 {} 条（{:.1}s）",
        lcn.len(),
        t.elapsed().as_secs_f64()
    );
    let map: HashMap<u64, u64> = lcn.into_iter().collect();

    let hit_a = group_a.iter().filter(|(_, d)| map.contains_key(d)).count();
    let mut b: Vec<(&str, u64)> = group_b
        .iter()
        .map(|(p, d)| (p.as_str(), map.get(d).copied().unwrap_or(u64::MAX)))
        .collect();
    let hit_b = b.iter().filter(|(_, l)| *l != u64::MAX).count();
    b.sort_by_key(|(_, l)| *l);
    eprintln!("[dir-lcn] 目录命中：A {hit_a}/{n}，B {hit_b}/{n}");

    let ap: Vec<&str> = group_a.iter().map(|(p, _)| p.as_str()).collect();
    let bp: Vec<&str> = b.iter().map(|(p, _)| *p).collect();
    let (ta, oka, ba) = run(&ap);
    let (tb, okb, bb) = run(&bp);
    println!(
        "A 路径序   : {ta:6.2}s（{:.2}ms/篇，成功{oka}，{}MB）",
        ta * 1000.0 / oka.max(1) as f64,
        ba / 1048576
    );
    println!(
        "B 目录位置 : {tb:6.2}s（{:.2}ms/篇，成功{okb}，{}MB）",
        tb * 1000.0 / okb.max(1) as f64,
        bb / 1048576
    );
    println!("提速：{:.2}×", ta / tb.max(1e-9));
    Ok(())
}
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::main()
}

#[cfg(not(windows))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    eprintln!("此示例为 Windows 专属探测，当前平台跳过");
    Ok(())
}
