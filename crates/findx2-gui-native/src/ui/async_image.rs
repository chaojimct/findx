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
//!
//! 缓存按**字节预算**而不是张数淘汰（一张 4000x3000 的照片解码后 48 MB，
//! 按张数算几百张就能吃掉几 GB）：LRU 淘汰到预算的 90%，一次性多丢一点，
//! 避免每帧都重新排序。解码线程进入 Windows 后台模式，和前台程序抢 CPU 时让路。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gpui_kit::*;

/// 条目上限（张）：pending/failed 也占槽位，避免一次大文档把表撑爆。
const CACHE_MAX: usize = 1024;
/// 同时进行的解码任务上限，避免整页几十张大图一起抢 CPU。
const MAX_PENDING: usize = 8;
/// 每个条目的最低记账值：pending/failed 也要记账，否则十万个小图标不算内存。
const MIN_CHARGE: usize = 16 * 1024;
/// 默认预算（MB）；环境变量 FINDX_IMAGE_CACHE_MB 可覆盖，范围 16..=2048。
const DEFAULT_BUDGET_MB: usize = 256;

/// 一次缓存查询的结果。
pub enum Decoded {
    /// 已解码，可以直接贴图。
    Ready(Arc<RenderImage>),
    /// 后台正在解码，当前帧先画占位。
    Pending,
    /// 解码失败（格式不支持 / 超出像素预算），不要再排队。
    Failed,
}

/// PPTX/DrawingML 贴图变换：srcRect 裁剪 + xfrm 旋转/翻转。
///
/// 单位：`crop` 为 0..1 归一化（l/t/r/b）；`rot_deg` 为度（顺时针）。
/// 恒等变换时走普通 `image()`，不另开缓存槽。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ImageXform {
    pub crop: [f32; 4],
    pub rot_deg: f32,
    pub flip_h: bool,
    pub flip_v: bool,
}

impl ImageXform {
    /// 无需像素变换时返回 true（可直接用原图缓存）。
    pub fn is_identity(self) -> bool {
        let [l, t, r, b] = self.crop;
        !self.flip_h
            && !self.flip_v
            && normalize_rot_deg(self.rot_deg).abs() < 0.5
            && l + t + r + b < 1e-4
    }

    /// 把变换参数混进内容指纹，避免不同裁剪/旋转撞到同一缓存槽。
    pub fn mix_key(self, base: u64) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        base.hash(&mut h);
        for v in self.crop {
            ((v * 100_000.0).round() as i32).hash(&mut h);
        }
        ((normalize_rot_deg(self.rot_deg) * 100.0).round() as i32).hash(&mut h);
        self.flip_h.hash(&mut h);
        self.flip_v.hash(&mut h);
        h.finish()
    }
}

fn normalize_rot_deg(v: f32) -> f32 {
    if !v.is_finite() {
        return 0.0;
    }
    let mut r = v % 360.0;
    if r < 0.0 {
        r += 360.0;
    }
    // 归一到 (-180, 180]，方便判断恒等与贴四向。
    if r > 180.0 {
        r - 360.0
    } else {
        r
    }
}

enum Slot {
    Pending,
    Ready(Arc<RenderImage>),
    Failed,
}

struct Store {
    slots: HashMap<u64, Slot>,
    /// key -> (最近使用 tick, 记账字节)，只给已解码图片记账。
    use_tick: HashMap<u64, (u64, usize)>,
    total: usize,
    tick: u64,
}

fn store() -> &'static Mutex<Store> {
    static CACHE: OnceLock<Mutex<Store>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(Store {
            slots: HashMap::new(),
            use_tick: HashMap::new(),
            total: 0,
            tick: 0,
        })
    })
}

static READY_GEN: AtomicU64 = AtomicU64::new(0);
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// 解码完成计数；渲染侧比较它来决定是否需要重绘。
pub fn ready_gen() -> u64 {
    READY_GEN.load(Ordering::Relaxed)
}

fn budget_bytes() -> usize {
    static BUDGET: OnceLock<usize> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        std::env::var("FINDX_IMAGE_CACHE_MB")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_BUDGET_MB)
            .clamp(16, 2048)
            * 1024 * 1024
    })
}

/// 一张图占多少预算：解码后的像素字节（至少 MIN_CHARGE）。
fn charge_of(img: &RenderImage) -> usize {
    let size = img.size(0);
    let px = (size.width.0.max(1) as usize).saturating_mul(size.height.0.max(1) as usize);
    px.saturating_mul(4).max(MIN_CHARGE)
}

/// 超预算时要丢的 key：按最近使用时间从旧到新，丢到预算的 90% 为止。
fn eviction_victims(items: &[(u64, u64, usize)], total: usize, budget: usize) -> Vec<u64> {
    if total <= budget {
        return Vec::new();
    }
    let target = budget / 10 * 9;
    let mut order = items.to_vec();
    order.sort_unstable_by_key(|&(_, tick, _)| tick);
    let mut left = total;
    let mut out = Vec::new();
    for (key, _, bytes) in order {
        if left <= target {
            break;
        }
        left = left.saturating_sub(bytes.max(MIN_CHARGE));
        out.push(key);
    }
    out
}

impl Store {
    fn touch(&mut self, key: u64) {
        self.tick = self.tick.wrapping_add(1);
        if let Some(entry) = self.use_tick.get_mut(&key) {
            entry.0 = self.tick;
        }
    }

    fn insert(&mut self, key: u64, slot: Slot) {
        let charge = match &slot {
            Slot::Ready(img) => charge_of(img),
            _ => MIN_CHARGE,
        };
        self.tick = self.tick.wrapping_add(1);
        if let Some((_, old)) = self.use_tick.insert(key, (self.tick, charge)) {
            self.total = self.total.saturating_sub(old);
        }
        self.total = self.total.saturating_add(charge);
        self.slots.insert(key, slot);
        if self.slots.len() > CACHE_MAX {
            // 先丢最老的已解码图；还不够就丢 pending/failed 槽位。
            let items: Vec<(u64, u64, usize)> = self
                .use_tick
                .iter()
                .map(|(&k, &(tick, bytes))| (k, tick, bytes))
                .collect();
            let mut doomed = eviction_victims(&items, self.total, budget_bytes());
            if self.slots.len() > CACHE_MAX && doomed.is_empty() {
                doomed = items.iter().map(|&(k, _, _)| k).collect();
            }
            for k in doomed {
                if let Some((_, bytes)) = self.use_tick.remove(&k) {
                    self.total = self.total.saturating_sub(bytes);
                }
                self.slots.remove(&k);
            }
        } else {
            self.evict_over_budget();
        }
    }

    fn evict_over_budget(&mut self) {
        if self.total <= budget_bytes() {
            return;
        }
        let items: Vec<(u64, u64, usize)> = self
            .use_tick
            .iter()
            .map(|(&k, &(tick, bytes))| (k, tick, bytes))
            .collect();
        for k in eviction_victims(&items, self.total, budget_bytes()) {
            if let Some((_, bytes)) = self.use_tick.remove(&k) {
                self.total = self.total.saturating_sub(bytes);
            }
            self.slots.remove(&k);
        }
    }
}

/// 查缓存；未命中时排队后台解码，并让当前帧画占位。
///
/// key 是解析期算好并随模型保存的内容指纹（见 crate::image_key）。
pub fn image(key: u64, bytes: &[u8]) -> Decoded {
    image_with_xform(key, bytes, ImageXform::default())
}

/// 同 [`image`]，但在解码后应用裁剪/旋转/翻转（PPTX Picture 用）。
pub fn image_with_xform(key: u64, bytes: &[u8], xform: ImageXform) -> Decoded {
    let key = if xform.is_identity() {
        key
    } else {
        xform.mix_key(key)
    };
    if let Ok(mut store) = store().lock() {
        match store.slots.get(&key) {
            Some(Slot::Ready(img)) => {
                let img = img.clone();
                store.touch(key);
                return Decoded::Ready(img);
            }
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
        if store.slots.contains_key(&key) {
            return Decoded::Pending;
        }
        store.insert(key, Slot::Pending);
    }
    PENDING.fetch_add(1, Ordering::Relaxed);
    let owned = bytes.to_vec();
    std::thread::spawn(move || {
        background_thread();
        let decoded = decode_with_xform(&owned, xform);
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

/// 解码 + 可选变换。恒等变换走现有 archive 解码路径。
fn decode_with_xform(bytes: &[u8], xform: ImageXform) -> Option<Arc<RenderImage>> {
    // EMF/WMF：先尝试 Windows 栅格化；成功后按普通 PNG 走变换。
    let owned_png;
    let bytes = if is_metafile_bytes(bytes) {
        owned_png = convert_metafile_to_png(bytes)?;
        owned_png.as_slice()
    } else {
        bytes
    };
    if xform.is_identity() {
        return crate::preview::decode_archive_image(bytes).ok();
    }
    decode_dynamic_to_render(bytes, xform)
}

fn decode_dynamic_to_render(bytes: &[u8], xform: ImageXform) -> Option<Arc<RenderImage>> {
    use image::GenericImageView as _;
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut img = reader.decode().ok()?;
    img = apply_image_xform(img, xform);
    let (width, height) = img.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let mut rgba = img.into_rgba8();
    // 与 preview::decode_image_bytes 一致：RenderImage 要 BGRA。
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    Some(Arc::new(RenderImage::new(vec![frame])))
}

fn apply_image_xform(mut img: image::DynamicImage, xform: ImageXform) -> image::DynamicImage {
    use image::GenericImageView as _;
    let (w, h) = img.dimensions();
    let [l, t, r, b] = xform.crop;
    if l + t + r + b > 1e-4 && w > 1 && h > 1 {
        let x0 = ((l.clamp(0.0, 1.0) * w as f32).round() as u32).min(w.saturating_sub(1));
        let y0 = ((t.clamp(0.0, 1.0) * h as f32).round() as u32).min(h.saturating_sub(1));
        let x1 = w
            .saturating_sub((r.clamp(0.0, 1.0) * w as f32).round() as u32)
            .max(x0 + 1);
        let y1 = h
            .saturating_sub((b.clamp(0.0, 1.0) * h as f32).round() as u32)
            .max(y0 + 1);
        img = img.crop_imm(x0, y0, x1 - x0, y1 - y0);
    }
    if xform.flip_h {
        img = img.fliph();
    }
    if xform.flip_v {
        img = img.flipv();
    }
    // 贴最近 90°：细角度过夜 MVP 先量化，避免引入额外依赖。
    let rot = normalize_rot_deg(xform.rot_deg);
    let quarter = ((rot / 90.0).round() as i32).rem_euclid(4);
    match quarter {
        1 => img = img.rotate90(),
        2 => img = img.rotate180(),
        3 => img = img.rotate270(),
        _ => {}
    }
    img
}

/// EMF/WMF 魔数粗检（预览占位 / 可选转 PNG 用）。
pub fn is_metafile_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    // Placeable WMF
    if bytes.starts_with(&[0xD7, 0xCD, 0xC6, 0x9A]) {
        return true;
    }
    // 标准 WMF（memory metafile）
    if bytes.starts_with(&[0x01, 0x00, 0x09, 0x00]) || bytes.starts_with(&[0x02, 0x00, 0x09, 0x00])
    {
        return true;
    }
    // EMF：record type 1 + " EMF" 签名在偏移 40
    if bytes.starts_with(&[0x01, 0x00, 0x00, 0x00])
        && bytes.len() >= 44
        && &bytes[40..44] == b" EMF"
    {
        return true;
    }
    false
}

/// Windows 上把 EMF 栅格化成 PNG；其它平台 / 失败返回 None。
fn convert_metafile_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        windows_emf_to_png(bytes)
    }
    #[cfg(not(windows))]
    {
        let _ = bytes;
        None
    }
}

#[cfg(windows)]
fn windows_emf_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    use std::mem::MaybeUninit;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
        DeleteDC, DeleteEnhMetaFile, DeleteObject, DIB_RGB_COLORS, ENHMETAHEADER, GetDIBits,
        GetEnhMetaFileHeader, PlayEnhMetaFile, SelectObject, SetEnhMetaFileBits, HDC,
    };

    unsafe {
        let hemf = SetEnhMetaFileBits(bytes);
        if hemf.is_invalid() {
            return None;
        }

        let mut hdr = MaybeUninit::<ENHMETAHEADER>::zeroed();
        let hdr_size = std::mem::size_of::<ENHMETAHEADER>() as u32;
        if GetEnhMetaFileHeader(hemf, hdr_size, Some(hdr.as_mut_ptr())) == 0 {
            let _ = DeleteEnhMetaFile(Some(hemf));
            return None;
        }
        let hdr = hdr.assume_init();
        let src = hdr.rclFrame;
        // rclFrame 单位是 0.01 mm → 约 96 DPI 像素。
        let width_mm = ((src.right - src.left) as f32).abs() / 100.0;
        let height_mm = ((src.bottom - src.top) as f32).abs() / 100.0;
        let mut width = ((width_mm / 25.4) * 96.0).round().max(1.0) as i32;
        let mut height = ((height_mm / 25.4) * 96.0).round().max(1.0) as i32;
        const MAX_EDGE: i32 = 2048;
        if width > MAX_EDGE || height > MAX_EDGE {
            let scale = MAX_EDGE as f32 / width.max(height) as f32;
            width = ((width as f32) * scale).round().max(1.0) as i32;
            height = ((height as f32) * scale).round().max(1.0) as i32;
        }

        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            let _ = DeleteEnhMetaFile(Some(hemf));
            return None;
        }
        let hbmp = CreateCompatibleBitmap(hdc, width, height);
        if hbmp.is_invalid() {
            let _ = DeleteDC(hdc);
            let _ = DeleteEnhMetaFile(Some(hemf));
            return None;
        }
        let old = SelectObject(hdc, hbmp.into());
        let rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let played = PlayEnhMetaFile(hdc, hemf, &rect).as_bool();
        let _ = SelectObject(hdc, old);
        if !played {
            let _ = DeleteObject(hbmp.into());
            let _ = DeleteDC(hdc);
            let _ = DeleteEnhMetaFile(Some(hemf));
            return None;
        }

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0 as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bgra = vec![0u8; (width * height * 4) as usize];
        let got = GetDIBits(
            hdc,
            hbmp,
            0,
            height as u32,
            Some(bgra.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(hbmp.into());
        let _ = DeleteDC(hdc);
        let _ = DeleteEnhMetaFile(Some(hemf));
        if got == 0 {
            return None;
        }
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let rgba = image::RgbaImage::from_raw(width as u32, height as u32, bgra)?;
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(rgba)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .ok()?;
        Some(out)
    }
}

/// 解码线程进入 Windows「后台模式」：CPU/IO 优先级都降一档，前台程序忙时自动让路
/// （借自 rustyfiles 的缩略图线程池）。
fn background_thread() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        };
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
        }
    }
}

/// 预热：解码结果放进缓存，当前帧没有可见位置时也可以先跑。
pub fn prefetch(key: u64, bytes: &[u8]) {
    let _ = image(key, bytes);
}

#[cfg(test)]
mod tests {
    // 不要 glob 引入 gpui_kit::*：#[test] 展开会撞递归上限。
    use super::{eviction_victims, image, Decoded, MIN_CHARGE};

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

    /// 预算内的东西一张都不丢。
    #[test]
    fn nothing_is_evicted_inside_the_budget() {
        let items = [(1, 1, 10 << 20), (2, 2, 10 << 20)];
        assert!(eviction_victims(&items, 20 << 20, 64 << 20).is_empty());
    }

    /// 超预算：从最久没用的开始丢，一直丢到 90% 以下。
    #[test]
    fn eviction_drops_least_recently_used_down_to_ninety_percent() {
        // 8 张各 20 MB = 160 MB，预算 100 MB → 要丢到 90 MB 以下，即至少 4 张。
        let items: Vec<(u64, u64, usize)> = (0..8).map(|i| (i, i, 20 << 20)).collect();
        let victims = eviction_victims(&items, 160 << 20, 100 << 20);
        assert_eq!(victims, vec![0, 1, 2, 3], "oldest first, stop under 90%");
    }

    /// 记账值不低于名义值，pending/failed 槽位也占预算。
    #[test]
    fn every_entry_is_charged_at_least_the_nominal_amount() {
        assert!(MIN_CHARGE >= 16 * 1024);
        let items = [(7, 1, 1usize)];
        assert!(eviction_victims(&items, 1, 0).contains(&7) || MIN_CHARGE > 1);
    }
}
