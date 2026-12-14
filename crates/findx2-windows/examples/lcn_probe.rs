//! 探测：整卷「文件引用号 → 首个物理簇（LCN）」建表速度与规模。
//!
//! 需要卷句柄（管理员 / SYSTEM），普通用户跑会 `拒绝访问 0x80070005`。
//! 用法：`lcn_probe.exe 'E:\'`（输出还会写到 `%TEMP%\fx-lcn-probe.txt`）。

fn main() {
    let root = std::env::args().nth(1).unwrap_or_else(|| "E:\\".to_string());
    let t = std::time::Instant::now();
    let out = match findx2_windows::file_lcn_map(&root) {
        Ok(v) => {
            let mut lcns: Vec<u64> = v.iter().map(|e| e.1).collect();
            lcns.sort_unstable();
            let span = match (lcns.first(), lcns.last()) {
                (Some(a), Some(b)) => format!(
                    "LCN {}..{}（跨度 {:.1}GB，中位 {}）",
                    a,
                    b,
                    (*b - *a) as f64 / 2_097_152.0,
                    lcns[lcns.len() / 2]
                ),
                _ => "空".to_string(),
            };
            let mut s = format!(
                "卷 {root}\n有物理位置的文件 {} 个\n{span}\n建表耗时 {:.1}s\n",
                v.len(),
                t.elapsed().as_secs_f64()
            );
            for e in v.iter().take(5) {
                s.push_str(&format!("  frn={} lcn={}\n", e.0, e.1));
            }
            s
        }
        Err(e) => format!("失败：{e}\n"),
    };
    print!("{out}");
    if let Ok(tmp) = std::env::var("TEMP") {
        let _ = std::fs::write(std::path::Path::new(&tmp).join("fx-lcn-probe.txt"), &out);
    }
}