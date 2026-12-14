//! A/B 探测：「路径序」vs「物理序（LCN）」读同一规模的两组文件，比较吞吐。
//!
//! 为什么单独做这个探测：跑一轮全量重建要几十分钟，而这里只要一两分钟就能回答
//! 「按 LCN 排到底值不值」——两组样本互不重叠、都冷读，避免页缓存骗人。
//!
//! 需要卷句柄（管理员 / SYSTEM）。用法：
//! ```text
//! lcn_read_probe.exe C:\ProgramData\FindX\index.bin E 60
//! ```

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
    let n: usize = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(60);
    // 以 KB 为单位的大小窗口：真实内容索引平均 5.9KB/篇，默认窗口贴着这个分布。
    let min_kb: u64 = args.get(4).and_then(|v| v.parse().ok()).unwrap_or(4);
    let max_kb: u64 = args.get(5).and_then(|v| v.parse().ok()).unwrap_or(1024);

    let t = Instant::now();
    let mut store = findx2_core::load_store_auto(&index)?;
    let policy = findx2_core::policy_io::load_or_migrate(&index, &[]);
    store.excluded_dirs = policy.legacy_excluded_dirs();
    store.set_policy(policy).map_err(findx2_core::Error::Platform)?;
    let vols = findx2_content::build_vols(&store);
    let compiled = findx2_content::compiled_policy_for_store(&store);
    eprintln!(
        "[probe] 索引 {} 条（{:.1}s）",
        store.entries.len(),
        t.elapsed().as_secs_f64()
    );

    let mut st = findx2_content::BuildStats::default();
    let items = findx2_content::plan_range_from_store(
        &store,
        &vols,
        0,
        store.entries.len(),
        &mut st,
        &compiled,
    );
    eprintln!("[probe] 候选 {} 条", items.len());

    // 只取目标卷、落在大小窗口内的文件。
    let mut cand: Vec<_> = items
        .into_iter()
        .filter(|i| {
            i.path
                .as_bytes()
                .first()
                .map(|c| c.to_ascii_uppercase())
                == Some(letter as u8)
                && i.size >= min_kb * 1024
                && i.size <= max_kb * 1024
        })
        .collect();
    cand.sort_by(|a, b| a.path.cmp(&b.path));
    if cand.len() < 2 * n {
        return Err(format!("候选只有 {} 个，不足 2×{n}", cand.len()).into());
    }
    let group_a: Vec<_> = cand[..n].to_vec(); // 按路径序读
    let group_b: Vec<_> = cand[n..2 * n].to_vec(); // 按 LCN 序读

    let t = Instant::now();
    let lcn = findx2_windows::file_lcn_map(&format!("{letter}:\\"))?;
    eprintln!(
        "[probe] LCN 建表 {} 条（{:.1}s）",
        lcn.len(),
        t.elapsed().as_secs_f64()
    );
    let map: std::collections::HashMap<u64, u64> = lcn.into_iter().collect();

    let mut b_sorted: Vec<(&str, u64)> = group_b
        .iter()
        .map(|i| (i.path.as_str(), map.get(&i.frn).copied().unwrap_or(u64::MAX)))
        .collect();
    let hit = b_sorted.iter().filter(|(_, l)| *l != u64::MAX).count();
    eprintln!("[probe] 组B LCN 命中 {hit}/{n}");
    b_sorted.sort_by_key(|(_, l)| *l);

    let read = |paths: Vec<&str>| -> (f64, u64, usize, usize) {
        let mut bytes = 0u64;
        let (mut ok, mut fail) = (0usize, 0usize);
        let mut buf = vec![0u8; 1 << 20];
        let t = Instant::now();
        for p in paths {
            match std::fs::File::open(p) {
                Ok(mut f) => {
                    ok += 1;
                    loop {
                        match f.read(&mut buf) {
                            Ok(0) => break,
                            Ok(k) => bytes += k as u64,
                            Err(_) => {
                                fail += 1;
                                break;
                            }
                        }
                    }
                }
                Err(_) => fail += 1,
            }
        }
        (t.elapsed().as_secs_f64(), bytes, ok, fail)
    };

    let avg_kb = (group_a.iter().map(|i| i.size).sum::<u64>() / n as u64) / 1024;
    eprintln!("[probe] 样本 {n}+{n} 个文件，组A 平均 {avg_kb}KB");

    let (ta, ba, oka, faila) = read(group_a.iter().map(|i| i.path.as_str()).collect());
    let (tb, bb, okb, failb) = read(b_sorted.iter().map(|(p, _)| *p).collect());

    println!("组A 路径序 : {ta:6.1}s {:6.0}MB 成功{oka}/失败{faila} {:5.1}篇/s", ba as f64 / 1048576.0, oka as f64 / ta);
    println!("组B LCN 序 : {tb:6.1}s {:6.0}MB 成功{okb}/失败{failb} {:5.1}篇/s", bb as f64 / 1048576.0, okb as f64 / tb);
    println!(
        "按成功篇数比：{:.2}×　按字节比：{:.2}×",
        (oka as f64 / ta) / (okb as f64 / tb),
        (ba as f64 / ta) / (bb as f64 / tb)
    );
    Ok(())
}