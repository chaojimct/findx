//! 生成可复现的基准夹具（默认 500 个文本文件 / 20 目录）：
//! `cargo run -p findx2-cli --example make_bench_fixture -- <out_dir> [file_count]`

use findx2_core::{IndexBuilder, RawEntry};
use std::path::PathBuf;

fn raw(file_id: u64, parent_id: u64, name: &str, size: u64, is_dir: bool) -> RawEntry {
    RawEntry {
        file_id,
        file_id_128: None,
        parent_id,
        name: name.to_owned(),
        size: size,
        allocated: size,
        mtime: 1_700_000_000,
        ctime: 1_700_000_000,
        attrs: 0,
        is_dir,
    }
}

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| "bench-fixture".into());
    let count: usize = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(500);
    let root = PathBuf::from(&out);
    let _ = std::fs::remove_dir_all(&root);
    let vol = root.join("vol");
    std::fs::create_dir_all(&vol).unwrap();
    let dirs_count = 20usize;
    let mut raws = Vec::new();
    let mut dirs = vec![raw(300, 0, "", 0, true)];
    for d in 0..dirs_count {
        let dir_name = format!("dir{d:02}");
        std::fs::create_dir_all(vol.join(&dir_name)).unwrap();
        dirs.push(raw(1000 + d as u64, 300, &dir_name, 0, true));
    }
    for i in 0..count {
        let d = i % dirs_count;
        let name = format!("report_{i:05}.txt");
        let body = format!(
            "FindX baseline document {i} in dir{d:02} shared token alpha beta gamma project roadmap 索引 搜索 基准\n"
        );
        std::fs::write(vol.join(format!("dir{d:02}")).join(&name), &body).unwrap();
        raws.push(raw(5000 + i as u64, 1000 + d as u64, &name, body.len() as u64, false));
    }
    let rp = vol.display().to_string().replace('\\', "/");
    let store = IndexBuilder::new(0, 1, 1, 1)
        .with_unix_volume("C", rp)
        .build_from_raw(raws, dirs, true)
        .unwrap();
    let index = root.join("index.bin");
    findx2_core::save_index_bin(&index, &store).unwrap();
    let store2 = findx2_core::load_store_auto(&index).unwrap();
    let cdir = findx2_content::content_dir_for(&index);
    let stats = findx2_content::build_from_store(&store2, &cdir, false, |_| true).unwrap();
    println!("{} files={count} content_docs={}", index.display(), stats.docs);
}