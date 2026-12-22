#![no_main]
use libfuzzer_sys::fuzz_target;
use std::path::Path;

fuzz_target!(|data: &[u8]| {
    // 纯文本抽取入口：任意字节（含 NUL/截断 UTF-8/非法编码）只返回 Ok/Err，不得 panic。
    let _ = findx2_content::extract::extract_text_from_bytes(Path::new("fuzz.bin"), data);
});