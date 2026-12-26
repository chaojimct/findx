//! 紧凑回填元数据 overlay：取代原先的 `DashMap<u32, (u64, u64, u64)>`。
//!
//! ## 为什么需要这个？
//!
//! 后台回填线程把"扫描出来的 size/mtime/ctime"写到这里；search 路径读这里——
//! 全程**无锁**，回填永不和 search 抢 IndexStore 的 `RwLock`。
//!
//! ## 为什么不直接用 DashMap？
//!
//! - 内存：DashMap key + value + bucket overhead ≈ 50B/条；8.5M 文件回填高峰 ~430MB。
//! - 速度：DashMap.get 要 hash + cas + bucket walk，约几十 ns；
//!   平铺 `Vec<AtomicU64>` 直接下标访问，~3 ns。
//! - 释放：DashMap 析构按 bucket 释放，几百 MB 时长尾几百 ms。
//! - 用不上 DashMap 的能力：我们的 key 是连续的 entry idx（0..entry_count），
//!   完全可以平铺数组；hashmap 是杀鸡用牛刀。
//!
//! ## 内存占用
//!
//! 每条 entry 固定 16 字节（一个 size u64 + 一个 mtime/ctime 打包 u64）。
//! **按需分配**：`metadata_ready=true` 的稳态启动不会触发回填，overlay 保持未分配
//! （0 字节，`capacity()==0`）；只有真正有回填写入时才一次性分配 entry_count×16B。
//!
//! ## 编码
//!
//! - `sizes[i]`：u64，原值字节数；`u64::MAX` 表示"未回填/无效"（合法 size 不会到 EB 级）。
//! - `mctime[i]`：u64，高 32 位 = mtime 秒（unix epoch），低 32 位 = ctime 秒（unix epoch）。
//!   两个时间戳 0 同时表示"未填"，与 IndexStore::Entry.mtime/ctime 的"0=未知"语义对齐。
//!
//! ## 与 IndexStore 的关系
//!
//! - search 优先看 overlay 的 size：若 ≠ MAX，整条 (size, mtime, ctime) 都用 overlay 的；
//!   否则 fallback 到 IndexStore::Entry 的字段（mft 首遍写入的 USN TimeStamp）。
//! - 持久化时（`save_index_bin` 之前）需要把 overlay flush 进 IndexStore.entries
//!   再落盘——这步是合并到主索引的唯一时机。

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;

/// 表示"槽位未回填"。合法文件 size 永远到不了这个数。
const SIZE_UNSET: u64 = u64::MAX;

struct OverlayData {
    sizes: Box<[AtomicU64]>,
    mctime: Box<[AtomicU64]>,
}

impl OverlayData {
    fn new(entry_count: usize) -> Self {
        let sizes = (0..entry_count)
            .map(|_| AtomicU64::new(SIZE_UNSET))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let mctime = (0..entry_count)
            .map(|_| AtomicU64::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { sizes, mctime }
    }
}

pub struct MetaOverlay {
    /// 逻辑容量（对应 entry_count）；实际数组在第一次 `put` 时才分配。
    /// **注意**：这里的索引是 entry idx（usize），不是 FRN。
    entry_capacity: usize,
    data: OnceLock<OverlayData>,
    /// 已回填条目计数（只增不减；search 用不到，主要是给统计/进度用）。
    filled: AtomicUsize,
}

impl MetaOverlay {
    /// 记录 entry 总数；不分配底层数组（稳态启动省下 entry_count×16B 常驻内存）。
    pub fn new(entry_count: usize) -> Self {
        Self {
            entry_capacity: entry_count,
            data: OnceLock::new(),
            filled: AtomicUsize::new(0),
        }
    }

    /// 已分配容量；未发生回填写入时为 0，调用方可据此跳过整段空扫。
    pub fn capacity(&self) -> usize {
        self.data.get().map_or(0, |d| d.sizes.len())
    }

    /// 已回填条目数；用于回填进度统计 / overlay flush 是否值得。
    pub fn filled_count(&self) -> usize {
        self.filled.load(Ordering::Relaxed)
    }

    /// 写入一条回填结果。`mtime`/`ctime` 单位 unix 秒；与 IndexStore::Entry 字段对齐。
    /// **`size == u64::MAX` 是非法值**，本函数会跳过；正常文件 size 不可能到这个值。
    #[inline]
    pub fn put(&self, idx: usize, size: u64, mtime: u32, ctime: u32) {
        if idx >= self.entry_capacity || size == SIZE_UNSET {
            return;
        }
        let data = self.data.get_or_init(|| OverlayData::new(self.entry_capacity));
        let packed = ((mtime as u64) << 32) | (ctime as u64);
        // 只在第一次填充时计数（避免重复回填导致 filled 虚高）。
        let prev = data.sizes[idx].swap(size, Ordering::Relaxed);
        data.mctime[idx].store(packed, Ordering::Relaxed);
        if prev == SIZE_UNSET {
            self.filled.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 查询：返回 `Some((size, mtime_secs, ctime_secs))` 表示已回填；`None` 表示槽位空。
    #[inline]
    pub fn get(&self, idx: usize) -> Option<(u64, u32, u32)> {
        let data = self.data.get()?;
        if idx >= data.sizes.len() {
            return None;
        }
        let size = data.sizes[idx].load(Ordering::Relaxed);
        if size == SIZE_UNSET {
            return None;
        }
        let packed = data.mctime[idx].load(Ordering::Relaxed);
        Some((size, (packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32))
    }

    /// 清空所有槽位（持久化合并完后或重建索引时调用）。
    /// 不释放底层 Vec 容量——overlay 一旦启用，生命周期跟随当前 SearchEngine。
    pub fn clear(&self) {
        let Some(data) = self.data.get() else {
            self.filled.store(0, Ordering::Relaxed);
            return;
        };
        for s in data.sizes.iter() {
            s.store(SIZE_UNSET, Ordering::Relaxed);
        }
        for m in data.mctime.iter() {
            m.store(0, Ordering::Relaxed);
        }
        self.filled.store(0, Ordering::Relaxed);
    }

    /// Bounded snapshot into reusable caller storage. The caller holds the store
    /// write lock, also used by all production overlay writers.
    pub fn snapshot_range_into(&self, start: usize, end: usize, out: &mut Vec<(usize, u64, u32, u32)>) {
        out.clear();
        let Some(data) = self.data.get() else { return };
        for i in start..end.min(data.sizes.len()) {
            if let Some((size, mtime, ctime)) = self.get(i) {
                out.push((i, size, mtime, ctime));
            }
        }
    }

    /// 遍历所有"已回填"槽位的快照。**不持锁**——并发 put 可能让快照漏掉刚写进来的，
    /// 但回填阶段无关紧要：下一轮 flush 还会再扫一遍。返回 `(idx, size, mtime, ctime)`。
    /// 用于持久化时把 overlay 倒进主索引。
    pub fn snapshot(&self) -> Vec<(usize, u64, u32, u32)> {
        let filled = self.filled_count();
        if filled == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(filled);
        let Some(data) = self.data.get() else { return out };
        for i in 0..data.sizes.len() {
            let size = data.sizes[i].load(Ordering::Relaxed);
            if size == SIZE_UNSET {
                continue;
            }
            let packed = data.mctime[i].load(Ordering::Relaxed);
            out.push((
                i,
                size,
                (packed >> 32) as u32,
                (packed & 0xFFFF_FFFF) as u32,
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_is_lazily_allocated() {
        let o = MetaOverlay::new(1_000_000);
        assert_eq!(o.capacity(), 0);
        assert_eq!(o.filled_count(), 0);
        assert!(o.get(42).is_none());
        assert!(o.snapshot().is_empty());
        o.put(42, 123, 10, 20);
        assert_eq!(o.capacity(), 1_000_000);
        assert_eq!(o.filled_count(), 1);
        assert_eq!(o.get(42), Some((123, 10, 20)));
        assert_eq!(o.snapshot(), vec![(42, 123, 10, 20)]);
        o.clear();
        assert_eq!(o.capacity(), 1_000_000);
        assert_eq!(o.filled_count(), 0);
        assert!(o.get(42).is_none());
        // Out-of-range and sentinel size loads must not allocate.
        let untouched = MetaOverlay::new(2);
        untouched.put(99, 1, 2, 3);
        untouched.put(0, u64::MAX, 1, 2);
        assert_eq!(untouched.capacity(), 0);
    }
}