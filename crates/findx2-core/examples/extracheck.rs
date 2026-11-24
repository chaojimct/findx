//! 抽样验证 hybrid 多出 FRN：解析出完整路径，看文件在磁盘上是否还存在。
//! 用法：extracheck <hybrid.bin> <extra_frn.txt> [samples=80]
//! 存在=解析口径差（ENUM USN-walk 丢的真文件）；不存在=轮次删除差（已删文件残留）。
use std::path::Path;

/// 与 IndexStore::build_dir_path_lower_owned 同逻辑（该方法是 pub(crate)，此处用公开字段复刻）：
/// 沿 parent_idx 自底向上拼 `\a\b\`（小写），不含盘符。
fn dir_path_lower(store: &findx2_core::IndexStore, dir_idx: u32) -> String {
    let mut cur = dir_idx as usize;
    if cur >= store.dirs.len() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut safety = store.dirs.len().saturating_add(1);
    while safety > 0 {
        safety -= 1;
        let d = &store.dirs[cur];
        if d.name_len == 0 {
            break;
        }
        let end = d.name_offset as usize + d.name_len as usize;
        let bs = store.names_buf.get(d.name_offset as usize..end).unwrap_or(&[]);
        parts.push(String::from_utf8_lossy(bs).to_ascii_lowercase());
        if d.parent_idx == 0 || d.parent_idx as usize == cur {
            break;
        }
        cur = d.parent_idx as usize;
        if cur >= store.dirs.len() {
            break;
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    parts.reverse();
    let mut s = String::from("\\");
    for p in &parts {
        s.push_str(p);
        s.push('\\');
    }
    s
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("用法: extracheck <hybrid.bin> <extra_frn.txt> [samples]");
        std::process::exit(2);
    }
    let store = findx2_core::load_index_bin(Path::new(&args[1]))
        .unwrap_or_else(|e| panic!("加载索引失败: {e:?}"));
    let txt = std::fs::read_to_string(&args[2]).expect("读 extra_frn.txt 失败");
    let mut extras: Vec<u64> = txt
        .lines()
        .filter_map(|l| l.trim().parse::<u64>().ok())
        .collect();
    extras.sort_unstable();
    println!("extra_total={}", extras.len());
    let want: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(80);
    let step = (extras.len() / want).max(1);
    let sample: Vec<u64> = extras.iter().step_by(step).copied().take(want).collect();
    println!("sampled={} step={}", sample.len(), step);
    let mut exist = 0u64;
    let mut gone = 0u64;
    let mut unresolvable = 0u64;
    let mut gone_examples: Vec<String> = Vec::new();
    for f in &sample {
        let Some(&idx) = store.frn_to_entry.get(f) else {
            unresolvable += 1;
            continue;
        };
        let e = &store.entries[idx as usize];
        let name = String::from_utf8_lossy(store.name_bytes(e));
        let dir = dir_path_lower(&store, e.dir_idx);
        let full = format!("C:{}{}", dir, name);
        if Path::new(&full).exists() {
            exist += 1;
        } else {
            gone += 1;
            if gone_examples.len() < 20 {
                gone_examples.push(format!("rec={} seq={} :: {}", f & 0x0000_FFFF_FFFF_FFFF, f >> 48, full));
            }
        }
    }
    println!("sample_exist(真文件,口径差)={} sample_gone(已删,轮次差)={} unresolvable={}", exist, gone, unresolvable);
    // gone 细分：父目录存在=文件真被删；父目录也不存在=整树消失或路径重建失真（需人工看例子）。
    let mut parent_ok = 0u64;
    let mut parent_gone = 0u64;
    for f in &sample {
        let Some(&idx) = store.frn_to_entry.get(f) else { continue; };
        let e = &store.entries[idx as usize];
        let name = String::from_utf8_lossy(store.name_bytes(e));
        let dir = dir_path_lower(&store, e.dir_idx);
        let full = format!("C:{}{}", dir, name);
        if Path::new(&full).exists() {
            continue;
        }
        let parent = if dir.is_empty() { "C:\\".to_string() } else { format!("C:{}", dir.trim_end_matches('\\')) };
        // dir 为空（如 $MFTMirr 这类相对名）时上面 full 本来就拼错，记为失真，不计入。
        if dir.is_empty() {
            parent_gone += 1;
            if gone_examples.len() < 20 {
                gone_examples.push(format!("rec={} seq={} :: {} [ARTIFACT:空目录名]", f & 0x0000_FFFF_FFFF_FFFF, f >> 48, full));
            }
            continue;
        }
        if Path::new(&parent).exists() {
            parent_ok += 1;
        } else {
            parent_gone += 1;
            if gone_examples.len() < 20 {
                gone_examples.push(format!("rec={} seq={} :: {} [父目录亦无]", f & 0x0000_FFFF_FFFF_FFFF, f >> 48, full));
            }
        }
    }
    println!("gone细分: 父在文件无(真删除)={} 父亦无(含失真)={}", parent_ok, parent_gone);
    println!("--- gone examples (max 20) ---");
    for g in &gone_examples {
        println!("  {g}");
    }
    // 外推
    let tot = (exist + gone) as f64;
    if tot > 0.0 {
        println!(
            "extrapolate: 口径差约 {:.0} 条，轮次删除差约 {:.0} 条（共 {} 条多出）",
            extras.len() as f64 * exist as f64 / tot,
            extras.len() as f64 * gone as f64 / tot,
            extras.len()
        );
    }
    println!("DONE_CHECK");
}
