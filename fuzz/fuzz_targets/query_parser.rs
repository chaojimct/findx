#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    if let Ok(q) = findx2_core::QueryParser::parse(&text) {
        // 解析成功后再走一遍规范化/调试路径，确保不会在奇异组合上 panic。
        let _ = format!("{q:?}");
    }
});