#![no_main]
use libfuzzer_sys::fuzz_target;
use std::io::Write;

fuzz_target!(|data: &[u8]| {
    let dir = std::env::temp_dir().join(format!("findx-fuzz-tri-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("index.bin.tri");
    if let Ok(mut f) = std::fs::File::create(&path) {
        if f.write_all(data).is_ok() {
            drop(f);
            // 损坏/截断/越界输入必须返回 Err/None，不能 panic。
            let _ = findx2_core::TrigramIndex::load(&path);
        }
    }
});