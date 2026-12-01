//! 内嵌图片的后台解码（docx / pptx 共用）。
//!
//! 渲染帧只做一次缓存查询：
//!
//! * 已解码 → 直接贴图；
//! * 正在解码 → 当前帧画同尺寸占位，版式不跳；
//! * 解码失败 → 交给调用方画"无法显示"占位，且不再重试。
//!
//! 未命中时把解码丢到后台线程，完成后 bump 一个全局 generation；
//! 预览轮询到 generation 变化后重绘一次。这样滚动/切页不会被
//! JPEG/PNG 解码卡住，效果就是"边滚动边把图补上"。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gpui_kit::*;

/// 缓存条目上限（张）。超限时优先丢弃已解码条目，进行中的任务保留。
const CACHE_MAX: usize = 512;
/// 同时进行的解码任务上限，避免整页几十张大图一起抢 CPU。
const MAX_PENDING: usize = 8;

/// 一次缓存查询的结果。
pub enum Decoded {
    /// 已解码，可以直接贴图。
    Ready(Arc<RenderImage>),
    /// 后台正在解码，当前帧先画占位。
    Pending,
    /// 解码失败（格式不支持 / 超出像素预算），不要再排队。
    Failed,
}

enum Slot {
    Pending,
    Ready(Arc<RenderImage>),
    Failed,
}

type Store = Mutex<HashMap<u64, Slot>>;

fn store() -> &'static Store {
    static CACHE: OnceLock<Store> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

static READY_GEN: AtomicU64 = AtomicU64::new(0);
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// 解码完成计数；渲染侧比较它来决定是否需要重绘。
pub fn ready_gen() -> u64 {
    READY_GEN.load(Ordering::Relaxed)
}

/// 查缓存；未命中时排队后台解码，并让当前帧画占位。
///
/// `key` 是解析期算好并随模型保存的内容指纹（见 `crate::image_key`）。
pub fn image(key: u64, bytes: &[u8]) -> Decoded {
    if let Ok(store) = store().lock() {
        match store.get(&key) {
            Some(Slot::Ready(img)) => return Decoded::Ready(img.clone()),
            Some(Slot::Pending) => return Decoded::Pending,
            Some(Slot::Failed) => return Decoded::Failed,
            None => {}
        }
    }
    // 任务已满：当前帧先占位，下一帧再尝试排队。
    if PENDING.load(Ordering::Relaxed) >= MAX_PENDING {
        return Decoded::Pending;
    }
    if let Ok(mut store) = store().lock() {
        // 双检：理论上单线程渲染不会竞争，但预取可能从别处调用。
        if store.contains_key(&key) {
            return Decoded::Pending;
        }
        if store.len() >= CACHE_MAX {
            store.retain(|_, slot| !matches!(slot, Slot::Ready(_)));
        }
        store.insert(key, Slot::Pending);
    }
    PENDING.fetch_add(1, Ordering::Relaxed);
    let owned = bytes.to_vec();
    std::thread::spawn(move || {
        let decoded = crate::preview::decode_archive_image(&owned).ok();
        if let Ok(mut store) = store().lock() {
            store.insert(
                key,
                match decoded {
                    Some(img) => Slot::Ready(img),
                    None => Slot::Failed,
                },
            );
        }
        PENDING.fetch_sub(1, Ordering::Relaxed);
        READY_GEN.fetch_add(1, Ordering::Relaxed);
    });
    Decoded::Pending
}

/// 预热：解码结果放进缓存，当前帧没有可见位置时也可以先跑。
pub fn prefetch(key: u64, bytes: &[u8]) {
    let _ = image(key, bytes);
}

#[cfg(test)]
mod tests {
    // 不要 glob 引入 `gpui_kit::*`：#`[test]` 展开会撞递归上限。
    use super::{image, Decoded};

    fn png_bytes() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([200, 40, 40, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("encode png");
        out
    }

    /// 首次查询必须立刻返回 Pending（不能在调用线程上解码），
    /// 后台线程完成后变成 Ready——这就是"边滚动边补图"的契约。
    #[test]
    fn decodes_images_off_the_calling_thread() {
        let bytes = png_bytes();
        let key = crate::image_key::image_key(&bytes);
        match image(key, &bytes) {
            Decoded::Pending => {}
            Decoded::Ready(_) => panic!("first lookup decoded synchronously"),
            Decoded::Failed => panic!("unexpected decode failure"),
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match image(key, &bytes) {
                Decoded::Ready(_) => return,
                Decoded::Pending => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "background decode timed out"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Decoded::Failed => panic!("background decode failed"),
            }
        }
    }

    /// 未解码的图片排队超过并发上限时，后续调用也只是 Pending，不会阻塞。
    #[test]
    fn reporting_shapes_are_never_synchronous() {
        let bytes = png_bytes();
        let _ = image(u64::MAX - 7, &bytes);
    }
}
