//! 读盘探测：拆开「目录解析（open）」和「读数据（read）」，再看 LCN 排序的收益。
//!
//! 为什么要拆：机械盘上「每篇一次寻道」如果是发生在 open 的目录解析里，那么按文件
//! 物理位置排序根本拿不到收益——必须先把这两段的耗时分开看。
//!
//! 两种模式：
//! - 默认（需管理员）：建 LCN 表，路径序 vs 物理序 A/B。
//! - `FINDX_PROBE_NO_LCN=1`（免提权）：只测路径序，冷读 + 暖读对照。
//!
//! 用法：
//! ```text
//! lcn_read_probe.exe C:\ProgramData\FindX\index.bin E 1500 0 4     # 小于 4KB
//! lcn_read_probe.exe C:\ProgramData\FindX\index.bin E 1500 4 1024  # 4KB–1MB
//! ```


#[cfg(windows)]
mod imp {
use std::io::Read;
use std::time::Instant;

struct Acc {
    open: f64,
    read: f64,
    bytes: u64,
    ok: usize,
    fail: usize,
    open_fail: usize,
}

impl Acc {
    fn new() -> Self {
        Acc {
            open: 0.0,
            read: 0.0,
            bytes: 0,
            ok: 0,
            fail: 0,
            open_fail: 0,
        }
    }

    fn line(&self, name: &str) -> String {
        let tot = self.open + self.read;
        format!(
            "{name} : 合计 {tot:6.1}s｜open {:5.1}s（{:.2}ms/篇）｜read {:5.1}s（{:.2}ms/篇）｜{:6.1}MB｜成功{}/失败{}(open失败{})｜{:5.1}篇/s",
            self.open,
            self.open * 1000.0 / self.ok.max(1) as f64,
            self.read,
            self.read * 1000.0 / self.ok.max(1) as f64,
            self.bytes as f64 / 1048576.0,
            self.ok,
            self.fail,
            self.open_fail,
            self.ok as f64 / tot.max(1e-9),
        )
    }
}

fn read_all(paths: Vec<&str>) -> Acc {
    let mut acc = Acc::new();
    let mut buf = vec![0u8; 1 << 16];
    for p in paths {
        let t0 = Instant::now();
        let f = std::fs::File::open(p);
        acc.open += t0.elapsed().as_secs_f64();
        match f {
            Ok(mut f) => {
                acc.ok += 1;
                let t1 = Instant::now();
                loop {
                    match f.read(&mut buf) {
                        Ok(0) => break,
                        Ok(k) => acc.bytes += k as u64,
                        Err(_) => {
                            acc.fail += 1;
                            break;
                        }
                    }
                }
                acc.read += t1.elapsed().as_secs_f64();
            }
            Err(_) => {
                acc.fail += 1;
                acc.open_fail += 1;
            }
        }
    }
    acc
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
    let n: usize = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(1500);
    // 以 KB 为单位的大小窗口（左闭右开）。
    let min_kb: u64 = args.get(4).and_then(|v| v.parse().ok()).unwrap_or(0);
    let max_kb: u64 = args.get(5).and_then(|v| v.parse().ok()).unwrap_or(1024);
    let no_lcn = std::env::var("FINDX_PROBE_NO_LCN").is_ok();

    let t = Instant::now();
    let mut store = findx2_core::load_store_auto(&index)?;
    let policy = findx2_core::policy_io::load_or_migrate(&index, &[]);
    store.excluded_dirs = policy.legacy_excluded_dirs();
    store
        .set_policy(policy)
        .map_err(findx2_core::Error::Platform)?;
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
    eprintln!("[probe] 规划候选 {} 条（跳过 {}）", items.len(), st.skipped);

    let mut cand: Vec<_> = items
        .into_iter()
        .filter(|i| {
            i.path.as_bytes().first().map(|c| c.to_ascii_uppercase()) == Some(letter as u8)
                && i.size >= min_kb * 1024
                && i.size < max_kb * 1024
        })
        .collect();
    cand.sort_by(|a, b| a.path.cmp(&b.path));
    if cand.len() < 2 * n {
        return Err(format!("候选只有 {} 个，不足 2×{n}", cand.len()).into());
    }
    let group_a: Vec<_> = cand[..n].to_vec(); // 按路径序读
    let group_b: Vec<_> = cand[n..2 * n].to_vec(); // 按 LCN 序读
    let avg_kb = (group_a.iter().map(|i| i.size).sum::<u64>() / n as u64) / 1024;
    eprintln!("[probe] 样本 2×{n} 个，平均 {avg_kb}KB，窗口 [{min_kb}KB, {max_kb}KB)");

    if no_lcn {
        let a = read_all(group_a.iter().map(|i| i.path.as_str()).collect());
        let a2 = read_all(group_a.iter().map(|i| i.path.as_str()).collect());
        println!("{}", a.line("组A 冷读"));
        println!("{}", a2.line("组A 暖读"));
        let cold = a.open + a.read;
        let warm = a2.open + a2.read;
        println!(
            "open 占冷读总耗时 {:.0}%，暖读比冷读省 {:.2}×",
            a.open / cold.max(1e-9) * 100.0,
            cold / warm.max(1e-9)
        );
        return Ok(());
    }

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

    let a = read_all(group_a.iter().map(|i| i.path.as_str()).collect());
    let b = read_all(b_sorted.iter().map(|(p, _)| *p).collect());

    println!("{}", a.line("组A 路径序"));
    println!("{}", b.line("组B LCN 序"));
    println!(
        "按成功篇数比：{:.2}×　按总耗时比：{:.2}×",
        (b.ok as f64 / (b.open + b.read)) / (a.ok as f64 / (a.open + a.read)),
        (a.open + a.read) / (b.open + b.read)
    );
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
