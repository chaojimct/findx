//! 局部性 A/B 探测：同一批文件，用两种顺序建内容索引，比较真实读盘速度。
//!
//! 用来验证 `sort_plan_for_locality()` 到底值多少——不需要卷句柄（不用管理员），
//! 直接在一个目录树上枚举可抽取文件，采样后交给 `build_from_plan`。
//!
//! 用法：
//! ```text
//! cargo run --release -p findx2-content --example locality_probe -- E:\Documents --n 800 --order random
//! cargo run --release -p findx2-content --example locality_probe -- E:\Documents --n 800 --order path
//! ```
//! `--order random` 用固定种子洗牌，模拟 MFT 创建序（近似随机读）；
//! `--order path` 走 `sort_plan_for_locality()`，模拟相邻目录连续读。
//! 两次跑同一 `--n` 拿到的是**同一批文件**，只差顺序。

use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64, u64)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(md) = e.metadata() else { continue };
        if md.is_dir() {
            walk(&p, out);
        } else if md.is_file() {
            let mtime = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push((p, md.len(), mtime));
        }
    }
}

/// 确定性洗牌（LCG）：同一 n 每次得到同一顺序，便于复现。
fn shuffle(items: &mut [findx2_content::PlanItem], seed: u64) {
    let mut s = seed | 1;
    for i in (1..items.len()).rev() {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let j = (s >> 33) as usize % (i + 1);
        items.swap(i, j);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("用法: locality_probe <目录> [--n 800] [--order random|path] [--threads N] [--min 8192] [--max 4194304] [--out DIR] [--scan-only]");
        return Ok(());
    }
    let root = PathBuf::from(&args[1]);
    let get = |name: &str| -> Option<String> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let n: usize = get("--n").and_then(|v| v.parse().ok()).unwrap_or(800);
    let order = get("--order").unwrap_or_else(|| "random".into());
    let threads: Option<usize> = get("--threads").and_then(|v| v.parse().ok());
    let min: u64 = get("--min").and_then(|v| v.parse().ok()).unwrap_or(8 * 1024);
    let max: u64 = get("--max").and_then(|v| v.parse().ok()).unwrap_or(4 * 1024 * 1024);
    let seed: u64 = get("--seed").and_then(|v| v.parse().ok()).unwrap_or(0x5EED_1234);
    let scan_only = args.iter().any(|a| a == "--scan-only");

    let t = std::time::Instant::now();
    let mut files = Vec::new();
    walk(&root, &mut files);
    eprintln!(
        "[probe] 枚举 {} 个文件（{:.1}s）",
        files.len(),
        t.elapsed().as_secs_f64()
    );

    let mut items: Vec<findx2_content::PlanItem> = files
        .into_iter()
        .filter(|(p, sz, _)| *sz >= min && *sz <= max && findx2_content::should_extract(p).is_some())
        .enumerate()
        .map(|(i, (p, sz, mt))| findx2_content::PlanItem {
            // 必须给唯一 frn：内容索引按 (volume, frn) 做 upsert，
            // 全填 0 会让 50 篇互相覆盖，最后只剩 1 篇（实测过）。
            frn: i as u64 + 1,
            dir_frn: 0,
            volume_key: "probe".into(),
            path: p.display().to_string(),
            mtime: mt,
            size: sz,
            attrs: 0,
            tags: Vec::new(),
        })
        .collect();
    items.sort_by(|a, b| a.path.cmp(&b.path));
    let total_bytes: u64 = items.iter().map(|i| i.size).sum();
    eprintln!(
        "[probe] 可抽取候选 {} 个，{:.1} MB（{}..{} B 之间）",
        items.len(),
        total_bytes as f64 / 1048576.0,
        min,
        max
    );
    if scan_only || items.is_empty() {
        return Ok(());
    }

    // 等距采样：覆盖整棵树，避免只取某个子目录。
    // `--skip` 用来挑**互不重叠**的另一段候选，保证两组都是冷读（否则第二轮全吃页缓存）。
    let skip: usize = get("--skip").and_then(|v| v.parse().ok()).unwrap_or(0);
    let contig = args.iter().any(|a| a == "--contig");
    let step = (items.len() / n).max(1);
    let mut picked: Vec<findx2_content::PlanItem> = if contig {
        // 连续切片：配合 --skip 划出两段互不重叠的候选，两组都是冷读。
        items.iter().skip(skip).take(n).cloned().collect()
    } else {
        items
            .iter()
            .skip(skip % items.len())
            .step_by(step)
            .take(n)
            .cloned()
            .collect()
    };
    if order == "path" {
        findx2_content::sort_plan_for_locality(&mut picked);
    } else {
        shuffle(&mut picked, seed);
    }
    let picked_bytes: u64 = picked.iter().map(|i| i.size).sum();

    let out = PathBuf::from(get("--out").unwrap_or_else(|| r"D:\fx-test\probe-content".into()));
    if out.exists() {
        let _ = std::fs::remove_dir_all(&out);
    }
    let mut st = findx2_content::BuildStats::default();
    let t = std::time::Instant::now();
    let docs =
        findx2_content::build_from_plan(&picked, &out, true, &mut st, false, threads, |_| true)?;
    let secs = t.elapsed().as_secs_f64();
    // 构建器自报的 num_docs 走的是自己那个 reader；这里重开一个只读句柄复核落盘结果。
    let on_disk = findx2_content::open_reader(&out)
        .map(|c| c.num_docs())
        .unwrap_or(0);
    eprintln!(
        "[probe] order={order} n={} {:.1}MB → {:.1}s = {:.1} docs/s（落盘 {} 篇 / 构建器自报 {}，抽取 {}，跳过 {}，失败 {}，文本 {:.1}MB）",
        picked.len(),
        picked_bytes as f64 / 1048576.0,
        secs,
        picked.len() as f64 / secs,
        on_disk,
        docs,
        st.extracted,
        st.skipped,
        st.failed,
        st.bytes as f64 / 1048576.0
    );
    Ok(())
}