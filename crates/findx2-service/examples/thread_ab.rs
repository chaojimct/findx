//! 线程数 A/B：同一批真实候选，用不同抽取线程数跑完整的「抽取 → 入库」流程。
//!
//! 为什么单独测：并发探测证明了「等盘」的并发收益（1 线程 315 篇/s → 32 线程 1504），
//! 但那是裸 open+read。真实构建还要分词、抽文本、写 tantivy，CPU 会吃掉一部分并发
//! 收益。这里用真负载量一次，别再靠猜。
//!
//! 免提权（不建 LCN 表，只跑路径序）。用法：
//! ```text
//! thread_ab.exe C:\ProgramData\FindX\index.bin D:\fx-ab 20000 8
//! thread_ab.exe C:\ProgramData\FindX\index.bin D:\fx-ab 20000 32
//! ```

use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let index = std::path::PathBuf::from(
        args.get(1)
            .cloned()
            .unwrap_or_else(|| r"C:\ProgramData\FindX\index.bin".into()),
    );
    let out = std::path::PathBuf::from(
        args.get(2)
            .cloned()
            .unwrap_or_else(|| r"D:\fx-ab".into()),
    );
    let n: usize = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(20000);
    let threads: usize = args.get(4).and_then(|v| v.parse().ok()).unwrap_or(8);

    let t = Instant::now();
    let mut store = findx2_core::load_store_auto(&index)?;
    let policy = findx2_core::policy_io::load_or_migrate(&index, &[]);
    store.excluded_dirs = policy.legacy_excluded_dirs();
    store
        .set_policy(policy)
        .map_err(findx2_core::Error::Platform)?;
    let vols = findx2_content::build_vols(&store);
    let compiled = findx2_content::compiled_policy_for_store(&store);
    eprintln!("[ab] 索引载入 {:.1}s", t.elapsed().as_secs_f64());

    // 取一段真实候选（跳过前 20 万条，避开别的探测刚读过、已进缓存的区域）。
    let mut st = findx2_content::BuildStats::default();
    let span = n * 40;
    // 允许手工指定起点：机械盘上「冷/热」差 15 倍，A/B 必须用互不重叠的冷区样本，
    // 否则后跑的组全在 OS 缓存里，得到的只是缓存速度。
    let skip = args
        .get(5)
        .and_then(|v| v.parse().ok())
        .unwrap_or(200_000usize);
    let items_all = findx2_content::plan_range_from_store(
        &store,
        &vols,
        skip,
        skip + span,
        &mut st,
        &compiled,
    );
    let items: Vec<_> = items_all.into_iter().take(n).collect();
    let total_bytes: u64 = items.iter().map(|i| i.size).sum();
    eprintln!(
        "[ab] 样本 {} 篇 / {}MB（平均 {}KB），线程 {threads}",
        items.len(),
        total_bytes / 1048576,
        total_bytes / 1024 / items.len().max(1) as u64
    );

    let mut st2 = findx2_content::BuildStats::default();
    let t = Instant::now();
    let docs = findx2_content::build_from_plan(
        &items,
        &out,
        true,
        &mut st2,
        true,
        Some(threads),
        |_s| true,
    )?;
    let el = t.elapsed().as_secs_f64();
    for s in st2.failed_samples.iter().take(5) {
        eprintln!("[ab] 失败样本: {s}");
    }
    println!(
        "{threads:2} 线程 : {el:6.1}s｜入库 {docs} 篇｜{:.1} 篇/s｜{:.1}MB/s｜抽取(线程累计) {:.0}s｜失败 {}",
        docs as f64 / el,
        total_bytes as f64 / 1048576.0 / el,
        st2.extract_us as f64 / 1e6,
        st2.failed
    );
    Ok(())
}