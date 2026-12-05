//! 实测 `alloc::measure` 的吞吐，回答「物理扫描到底多慢」。
use std::time::Instant;

fn main() {
    let roots: Vec<String> = std::env::args().skip(1).collect();
    if roots.is_empty() {
        eprintln!("用法: alloc_bench <目录>...");
        return;
    }
    for root in &roots {
        let mut files = Vec::new();
        let mut stack = vec![std::path::PathBuf::from(root)];
        let walk = Instant::now();
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let Ok(md) = e.metadata() else { continue };
                if md.is_dir() { stack.push(e.path()); } else { files.push(e.path()); }
            }
        }
        let walk_ms = walk.elapsed().as_millis();

        // 逻辑大小（只读 metadata，不碰文件）
        let t = Instant::now();
        let mut logical = 0u64;
        for f in &files {
            if let Ok(md) = std::fs::symlink_metadata(f) { logical += md.len(); }
        }
        let logical_ms = t.elapsed().as_millis();

        // 物理占用（走我们的 measure：开句柄 + 两个 API）
        let t = Instant::now();
        let mut phys = 0u64;
        let mut fail = 0usize;
        for f in &files {
            match findx2_actions::alloc::measure(f) {
                Ok(i) => phys += i.allocated,
                Err(_) => fail += 1,
            }
        }
        let phys_ms = t.elapsed().as_millis();

        println!("{root}");
        println!("  文件数 {}  目录遍历 {}ms", files.len(), walk_ms);
        println!("  逻辑 {} GB  耗时 {}ms", logical as f64 / 1e9, logical_ms);
        println!("  物理 {} GB  耗时 {}ms  失败 {fail}", phys as f64 / 1e9, phys_ms);
        if logical > 0 {
            println!("  物理/逻辑 {:.2}%   物理比逻辑慢 {:.1}x",
                phys as f64 / logical as f64 * 100.0,
                phys_ms as f64 / (logical_ms.max(1)) as f64);
        }
    }
}