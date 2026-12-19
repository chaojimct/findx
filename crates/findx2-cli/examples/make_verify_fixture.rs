//! 生成 verify-content / bench 用的小型真实索引夹具。
//! 用法: cargo run -p findx2-cli --example make_verify_fixture -- <out_dir>

use findx2_core::{IndexBuilder, RawEntry};
use std::io::Write;
use std::path::PathBuf;

fn raw(file_id: u64, parent_id: u64, name: &str, size: u64, is_dir: bool) -> RawEntry {
    RawEntry {
        file_id,
        file_id_128: None,
        parent_id,
        name: name.to_owned(),
        size,
        allocated: size,
        mtime: 1_700_000_000,
        ctime: 1_700_000_000,
        attrs: 0,
        is_dir,
    }
}

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| "verify-fixture".into());
    let root = PathBuf::from(&out);
    let _ = std::fs::remove_dir_all(&root);
    let vol = root.join("vol");
    std::fs::create_dir_all(&vol).expect("mkdir");
    let docs = [
        ("a.txt", "共享词 alpha 项目计划"),
        ("b.txt", "只有 b 自己的词 beta"),
        ("c.md", "共享词 gamma 文档"),
    ];
    let mut raws = Vec::new();
    for (i, (name, body)) in docs.iter().enumerate() {
        std::fs::File::create(vol.join(name)).expect("write").write_all(body.as_bytes()).expect("body");
        raws.push(raw(3001 + i as u64, 300, name, body.len() as u64, false));
    }
    let rp = vol.display().to_string().replace('\\', "/");
    let store = IndexBuilder::new(0, 1, 1, 1)
        .with_unix_volume("C", rp)
        .build_from_raw(raws, vec![raw(300, 0, "", 0, true)], true)
        .expect("build store");
    let index = root.join("index.bin");
    findx2_core::save_index_bin(&index, &store).expect("save index");
    let store2 = findx2_core::load_store_auto(&index).expect("reload");
    let cdir = findx2_content::content_dir_for(&index);
    findx2_content::build_from_store(&store2, &cdir, false, |_| true).expect("build content");
    println!("{}", index.display());
}