//! 内嵌图片的内容指纹。
//!
//! 图片字节在解析阶段哈希一次并随模型一起保存（`ImageBlock::key`、
//! `SlideObject::Picture { key, .. }`），渲染帧只读取这个 `u64`。
//! 可见块每帧都会重渲染，若在渲染路径里对几 MB 的 JPEG 重新哈希，
//! 哈希本身就会变成滚动卡顿的来源。

/// 64 位内容指纹：同一段字节序列总是得到同一个键。
pub fn image_key(bytes: &[u8]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // 先混入长度，避免极少数前缀相同、长度不同的碰撞。
    h.write_usize(bytes.len());
    bytes.hash(&mut h);
    h.finish()
}
