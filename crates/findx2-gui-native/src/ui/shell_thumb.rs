//! 结果行 / 目录行的 Shell 缩略图缓存（path 键，非内容 hash）。
//!
//! 渲染帧只查缓存：Ready 贴图，Pending/Failed 回退 Lucide file_icon。
//! 后台线程调 property_columns::read_thumbnail_rgba，进 Windows 后台模式让路。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gpui_kit::*;

use crate::theme::FindxTokens;

const CACHE_MAX: usize = 2048;
const MAX_PENDING: usize = 12;
const DEFAULT_EDGE: u32 = 32;

pub enum Decoded {
    Ready(Arc<RenderImage>),
    Pending,
    Failed,
}

enum Slot {
    Pending,
    Ready(Arc<RenderImage>),
    Failed,
}

struct Store {
    slots: HashMap<u64, Slot>,
    use_tick: HashMap<u64, u64>,
    tick: u64,
}

fn store() -> &'static Mutex<Store> {
    static CACHE: OnceLock<Mutex<Store>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(Store {
            slots: HashMap::new(),
            use_tick: HashMap::new(),
            tick: 0,
        })
    })
}

static READY_GEN: AtomicU64 = AtomicU64::new(0);
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// 缩略图就绪计数；主窗口轮询后刷新表格。
pub fn ready_gen() -> u64 {
    READY_GEN.load(Ordering::Relaxed)
}

fn path_key(path: &str, edge: u32) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    crate::file_transfer::path_key(std::path::Path::new(path)).hash(&mut h);
    edge.hash(&mut h);
    h.finish()
}

impl Store {
    fn touch(&mut self, key: u64) {
        self.tick = self.tick.wrapping_add(1);
        self.use_tick.insert(key, self.tick);
    }

    fn insert(&mut self, key: u64, slot: Slot) {
        self.slots.insert(key, slot);
        self.touch(key);
        self.evict_if_needed();
    }

    fn evict_if_needed(&mut self) {
        if self.slots.len() <= CACHE_MAX {
            return;
        }
        let mut order: Vec<(u64, u64)> = self
            .use_tick
            .iter()
            .map(|(&k, &t)| (k, t))
            .collect();
        order.sort_unstable_by_key(|&(_, t)| t);
        let drop_n = self.slots.len().saturating_sub(CACHE_MAX * 9 / 10);
        for (key, _) in order.into_iter().take(drop_n) {
            self.slots.remove(&key);
            self.use_tick.remove(&key);
        }
    }
}

fn background_thread() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
        }
    }
}

/// 查询 / 排队 path 的 Shell 缩略图。目录直接 Failed（走 folder 图标）。
pub fn thumb(path: &str, is_dir: bool, edge: u32) -> Decoded {
    if is_dir || path.is_empty() {
        return Decoded::Failed;
    }
    let edge = edge.max(16).min(128);
    let key = path_key(path, edge);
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
    if PENDING.load(Ordering::Relaxed) >= MAX_PENDING {
        return Decoded::Pending;
    }
    if let Ok(mut store) = store().lock() {
        if store.slots.contains_key(&key) {
            return Decoded::Pending;
        }
        store.insert(key, Slot::Pending);
    }
    PENDING.fetch_add(1, Ordering::Relaxed);
    let owned = path.to_string();
    std::thread::spawn(move || {
        background_thread();
        let decoded = crate::property_columns::read_thumbnail_rgba(&owned, edge)
            .and_then(|(w, h, rgba)| crate::preview::render_image_from_rgba(w, h, rgba).ok());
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

/// 结果行图标：有缩略图用图，否则回退 Lucide。
pub fn icon_or_fallback(
    path: &str,
    name: &str,
    is_dir: bool,
    tokens: FindxTokens,
    edge_px: f32,
) -> AnyElement {
    let edge = edge_px.round().max(16.) as u32;
    match thumb(path, is_dir, edge) {
        Decoded::Ready(image) => img(image)
            .w(px(edge_px))
            .h(px(edge_px))
            .object_fit(ObjectFit::Contain)
            .flex_shrink_0()
            .into_any_element(),
        Decoded::Pending | Decoded::Failed => {
            super::file_icon::file_icon_sized(name, is_dir, tokens, edge_px)
        }
    }
}

#[allow(dead_code)]
pub fn default_edge() -> u32 {
    DEFAULT_EDGE
}
