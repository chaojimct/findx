//! FRN 级 diff：对比两个 index.bin 的 FRN 集合，定位 hybrid 相对 ENUM 缺失的记录。
//! 用法：frndiff <hybrid.bin> <enum.bin>
use std::collections::HashSet;
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("用法: frndiff <a.bin> <b.bin>  （输出 B 有但 A 没有的 FRN 分布）");
        std::process::exit(2);
    }
    let load = |p: &str| {
        let store = findx2_core::load_index_bin(std::path::Path::new(p))
            .unwrap_or_else(|e| panic!("加载 {p} 失败: {e:?}"));
        let mut set = HashSet::with_capacity(store.frns.len());
        for &f in &store.frns {
            if f != 0 {
                set.insert(f);
            }
        }
        (store.entries.len(), set)
    };
    let (na, a) = load(&args[1]);
    let (nb, b) = load(&args[2]);
    println!("A entries={} distinct_frn={}", na, a.len());
    println!("B entries={} distinct_frn={}", nb, b.len());
    let only_b: Vec<u64> = b.difference(&a).copied().collect();
    let only_a: Vec<u64> = a.difference(&b).copied().collect();
    println!("only_in_B(缺失)={} only_in_A(多出)={}", only_b.len(), only_a.len());
    // 按 MFT 记录号区间直方图（每 50 万一条）
    const BUCKET: u64 = 500_000;
    let mut hist = std::collections::BTreeMap::new();
    for &f in &only_b {
        let rec = f & 0x0000_FFFF_FFFF_FFFF;
        *hist.entry(rec / BUCKET).or_insert(0u64) += 1;
    }
    println!("--- B独有 FRN 按记录号区间分布（每50万） ---");
    for (k, v) in &hist {
        println!("  rec [{}, {}): {}", k * BUCKET, (k + 1) * BUCKET, v);
    }
    // 序列号分布：seq==0 或异常 seq 暗示已删除/复用槽位
    let mut seq0 = 0u64;
    for &f in &only_b {
        if f >> 48 == 0 {
            seq0 += 1;
        }
    }
    println!("B独有中 seq==0 的数量: {seq0}");
    // 打印前 30 个缺失 FRN（记录号 + seq）
    println!("--- 前 30 个缺失 FRN（recno, seq) ---");
    let mut sorted = only_b.clone();
    sorted.sort_unstable();
    for f in sorted.iter().take(30) {
        println!("  rec={} seq={}", f & 0x0000_FFFF_FFFF_FFFF, f >> 48);
    }
    // 落盘全量缺失/多余 FRN 供进一步分析
    {
        use std::io::Write;
        let mut f = std::fs::File::create("missing_frn.txt").unwrap();
        for x in &sorted {
            writeln!(f, "{x}").unwrap();
        }
        let mut g = std::fs::File::create("extra_frn.txt").unwrap();
        let mut extra: Vec<u64> = only_a.into_iter().collect();
        extra.sort_unstable();
        for x in &extra {
            writeln!(g, "{x}").unwrap();
        }
    }
    println!("DONE_DUMP");
    // 缺失按记录号区间统计（每 10 万），对照 run 覆盖
    let mut per100k = std::collections::BTreeMap::new();
    for &f in &sorted {
        let rec = f & 0x0000_FFFF_FFFF_FFFF;
        *per100k.entry(rec / 100_000).or_insert(0u64) += 1;
    }
    println!("--- 缺失按记录号区间（每 10 万） ---");
    for (k, v) in &per100k {
        println!("bucket {} count {}", k, v);
    }
    let _ = PathBuf::from("x");
}
