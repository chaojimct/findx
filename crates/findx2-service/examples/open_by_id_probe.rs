//! FRN 直读探测：同一批跨目录小文件，走路径 open 与走 `OpenFileById` 对比。
//!
//! 背景：冷 open 的成本 98% 在路径解析（实测跨目录 33.7ms/篇、同目录 5.2ms/篇），
//! 数据读取只占 1–2%。索引里已经存了 FRN，如果 fs 能直接按 FRN 定位文件，
//! 每个路径组件的那次目录索引查找就全省掉了。
//!
//! 免提权：句柄提示用 `E:\` 目录句柄，不需要卷句柄。
//!
//! 用法：
//! ```text
//! open_by_id_probe.exe C:\ProgramData\FindX\index.bin E 200 0 4
//! ```


#[cfg(windows)]
mod imp {
use std::collections::HashMap;
use std::io::Read;
use std::time::Instant;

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
    let n: usize = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(200);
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
                && i.frn != 0
        })
        .map(|i| (i.path, i.frn))
        .collect();
    cand.sort_by(|a, b| a.0.cmp(&b.0));

    // 每组取「每个目录一个文件」，保证都是跨目录冷 open。从中段扫描，避开前面
    // 几次探测刚读过、目录项还在缓存里的那批路径。
    let mut seen: HashMap<String, ()> = HashMap::new();
    let mut cross: Vec<(String, u64)> = Vec::new();
    for (p, frn) in cand.iter().take(cand.len() / 2).rev() {
        let dir = match p.rfind('\\') {
            Some(i) => p[..i].to_string(),
            None => continue,
        };
        if seen.insert(dir, ()).is_none() {
            cross.push((p.clone(), *frn));
            if cross.len() >= n {
                break;
            }
        }
    }
    eprintln!(
        "[probe] 跨目录样本 {} 个，窗口 [{min_kb}KB, {max_kb}KB)",
        cross.len()
    );

    let hint = format!("{letter}:\\");
    let read_by_path = || -> (f64, usize, u64) {
        let mut buf = vec![0u8; 1 << 16];
        let (mut ok, mut bytes) = (0usize, 0u64);
        let t = Instant::now();
        for (p, _) in &cross {
            if let Ok(mut f) = std::fs::File::open(p) {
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
    };

    let read_by_id = || -> (f64, usize, u64, usize) {
        let mut buf = vec![0u8; 1 << 16];
        let (mut ok, mut bytes, mut fail) = (0usize, 0u64, 0usize);
        let opener = match findx2_windows::FileIdOpener::new(&hint) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("[probe] 句柄初始化失败：{e}");
                return (0.0, 0, 0, cross.len());
            }
        };
        let t = Instant::now();
        for (_, frn) in &cross {
            match opener.open(*frn) {
                Ok(mut f) => {
                    ok += 1;
                    while let Ok(k) = f.read(&mut buf) {
                        if k == 0 {
                            break;
                        }
                        bytes += k as u64;
                    }
                }
                Err(_) => fail += 1,
            }
        }
        (t.elapsed().as_secs_f64(), ok, bytes, fail)
    };

    // 先跑 FRN 直读（更冷），再跑路径 open。
    let (ti, oki, bi, fi) = read_by_id();
    let (tp, okp, bp) = read_by_path();
    println!(
        "路径 open : {tp:6.1}s（{:.2}ms/篇，成功{okp}，{}MB）",
        tp * 1000.0 / okp.max(1) as f64,
        bp / 1048576
    );
    println!(
        "FRN 直读  : {ti:6.1}s（{:.2}ms/篇，成功{oki}，失败{fi}，{}MB）",
        ti * 1000.0 / oki.max(1) as f64,
        bi / 1048576
    );
    println!("提速：{:.2}×", tp / ti.max(1e-9));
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
