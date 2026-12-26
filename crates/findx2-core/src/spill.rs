//! 文件映射后备的大数组（P1 常驻内存治理）。
//!
//! WinShun 的实测表明：把文件索引的大列从私有堆挪到文件映射页，进程私有工作集
//! 可以降到 300–400MB 量级，而列仍然以连续切片形式被现有代码直接索引。
//! `SpillVec<T>` 在小于阈值时保持普通 `Vec<T>`（单测/小索引零开销），超过阈值后
//! 自动落到带 `FILE_FLAG_DELETE_ON_CLOSE` 的临时文件映射上；退出/丢弃映射即由
//! 系统回收临时文件，进程崩溃也不会留下垃圾文件（Windows）。
//!
//! 约束：`T` 必须是可按零字节初始化的 POD 类型，且 `Copy + 'static`（列元素）。
//! 不提供 `Send/Sync` 的额外保证——它和 `Vec<T>` 一样随容器整体移动。

use memmap2::{MmapMut, MmapOptions};
use std::fs::{File, OpenOptions};
use std::io;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// 超过这个字节数才启用文件映射后备。测试里几乎不会触发，服务里每列都会触发。
const SPILL_THRESHOLD: usize = 8 * 1024 * 1024;
/// 映射态首次分配的最小容量（元素数）由调用方 `with_capacity` 决定；增长时按 1.5x。
const GROW_NUM: usize = 3;
const GROW_DEN: usize = 2;

static SPILL_SEQ: AtomicU64 = AtomicU64::new(1);
static MAPPED_BYTES: AtomicU64 = AtomicU64::new(0);
static MAPPED_FILES: AtomicU64 = AtomicU64::new(0);
static SPILL_DIR: OnceLock<PathBuf> = OnceLock::new();

/// 设置临时映射文件目录（服务可在启动时指向数据盘；未设置则用系统临时目录）。
pub fn set_spill_dir(dir: PathBuf) {
    let _ = SPILL_DIR.set(dir);
}

fn spill_dir() -> &'static PathBuf {
    SPILL_DIR.get_or_init(|| {
        if let Some(v) = std::env::var_os("FINDX2_SPILL_DIR") {
            if !v.is_empty() {
                return PathBuf::from(v);
            }
        }
        std::env::temp_dir().join("findx2-spill")
    })
}

/// 当前所有 `SpillVec` 持有的映射字节数与映射文件数（诊断用）。
pub fn mapped_stats() -> (u64, u64) {
    (
        MAPPED_BYTES.load(Ordering::Relaxed),
        MAPPED_FILES.load(Ordering::Relaxed),
    )
}

/// 启动时清理崩溃遗留的映射临时文件（仅非 Windows 需要显式清理；Windows 用
/// `FILE_FLAG_DELETE_ON_CLOSE` 已自动回收）。返回清理数量。
pub fn cleanup_stale_spill_files(max_age_secs: u64) -> usize {
    #[cfg(windows)]
    {
        let _ = max_age_secs;
        0
    }
    #[cfg(not(windows))]
    {
        let dir = spill_dir();
        let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
        let now = std::time::SystemTime::now();
        let mut n = 0;
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("findx2-spill-") {
                continue;
            }
            let stale = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .map(|d| d.as_secs() > max_age_secs)
                .unwrap_or(false);
            if stale && std::fs::remove_file(e.path()).is_ok() {
                n += 1;
            }
        }
        n
    }
}

/// 可作为 `SpillVec` 元素的 POD 类型（全零位模式合法，无 Drop）。
///
/// # Safety
/// 实现者必须保证 `[T; 0]` 的全零字节是合法值，且 `T: Copy + 'static`。
pub unsafe trait SpillElem: Copy + 'static {}
unsafe impl SpillElem for u8 {}
unsafe impl SpillElem for u32 {}
unsafe impl SpillElem for u64 {}
unsafe impl SpillElem for i64 {}
unsafe impl SpillElem for (u32, u32) {}
unsafe impl SpillElem for (u32, u32, u32) {}

fn capacity_overflow<T>() -> std::collections::TryReserveError {
    Vec::<T>::new().try_reserve(usize::MAX).unwrap_err()
}

struct Mapping {
    map: Option<MmapMut>,
    /// Windows：带 DELETE_ON_CLOSE 的句柄，drop 即自动删文件；其它平台保留路径。
    file: Option<File>,
    #[cfg(not(windows))]
    path: Option<PathBuf>,
    cap: usize,
}

impl Mapping {
    fn empty() -> Self {
        Self {
            map: None,
            file: None,
            #[cfg(not(windows))]
            path: None,
            cap: 0,
        }
    }

    fn new<T>(cap: usize) -> io::Result<Self> {
        debug_assert!(cap > 0);
        let bytes = cap.checked_mul(std::mem::size_of::<T>()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "spill mapping size overflow")
        })?;
        let dir = spill_dir();
        std::fs::create_dir_all(dir)?;
        let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            "findx2-spill-{}-{}-{}.bin",
            std::process::id(),
            seq,
            std::mem::size_of::<T>()
        ));
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_RANDOM_ACCESS
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .attributes(0x0000_0100)
                .custom_flags(0x0400_0000 | 0x1000_0000)
                .open(&path)?
        };
        #[cfg(not(windows))]
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        file.set_len(bytes as u64)?;
        let map = unsafe { MmapOptions::new().len(bytes).map_mut(&file)? };
        #[cfg(not(windows))]
        let path_keep = {
            // Unix 可立即 unlink；映射与打开的 fd 仍有效，崩溃也不会留文件。
            let _ = std::fs::remove_file(&path);
            None
        };
        MAPPED_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
        MAPPED_FILES.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            map: Some(map),
            file: Some(file),
            #[cfg(not(windows))]
            path: path_keep,
            cap,
        })
    }

    fn bytes<T>(&self) -> u64 {
        (self.cap as u64).saturating_mul(std::mem::size_of::<T>() as u64)
    }

    fn release<T>(&mut self) {
        // 先解除映射，再关闭句柄（Windows DELETE_ON_CLOSE 在最后一个句柄关闭后删除）。
        let had = self.map.take();
        if had.is_some() {
            MAPPED_BYTES.fetch_sub(self.bytes::<T>(), Ordering::Relaxed);
            MAPPED_FILES.fetch_sub(1, Ordering::Relaxed);
        }
        self.file.take();
        #[cfg(not(windows))]
        {
            if let Some(p) = self.path.take() {
                let _ = std::fs::remove_file(p);
            }
        }
        self.cap = 0;
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // 类型擦除大小：这里只做映射与句柄释放；字节计数在 SpillVec 的 Drop / 替换路径里扣。
        // 为避免重复扣减，Mapping::drop 不碰 MAPPED_*，由 SpillVec 统一管理。
        self.map.take();
        self.file.take();
        #[cfg(not(windows))]
        {
            if let Some(p) = self.path.take() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

enum Backing<T: SpillElem> {
    Heap(Vec<T>),
    Mapped(Mapping, PhantomData<T>),
}

/// 可增长的大列：小数据走私有堆，大数据自动落到文件映射（不计入进程私有工作集）。
pub struct SpillVec<T: SpillElem> {
    backing: Backing<T>,
    len: usize,
}

impl<T: SpillElem> Default for SpillVec<T> {
    fn default() -> Self {
        Self {
            backing: Backing::Heap(Vec::new()),
            len: 0,
        }
    }
}

impl<T: SpillElem> SpillVec<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(cap: usize) -> Self {
        if cap > 0 && cap.saturating_mul(std::mem::size_of::<T>()) >= SPILL_THRESHOLD {
            if let Ok(m) = Mapping::new::<T>(cap) {
                // len 保持 0：未写入的尾部容量不可被安全切片读取，不需要预清零；
                // 页面在首次写入时由内核按零页/文件扩展惰性分配，避免启动时整列触页写盘。
                return Self {
                    backing: Backing::Mapped(m, PhantomData),
                    len: 0,
                };
            }
        }
        Self {
            backing: Backing::Heap(Vec::with_capacity(cap)),
            len: 0,
        }
    }

    pub fn from_slice(s: &[T]) -> Self {
        let mut v = Self::with_capacity(s.len());
        v.extend_from_slice(s);
        v
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn capacity(&self) -> usize {
        match &self.backing {
            Backing::Heap(v) => v.capacity(),
            Backing::Mapped(m, _) => m.cap,
        }
    }

    /// 映射态占用的「物理/地址容量」字节数（用于诊断与内存统计）。
    pub fn mapped_capacity_bytes(&self) -> usize {
        match &self.backing {
            Backing::Heap(_) => 0,
            Backing::Mapped(m, _) => m.cap.saturating_mul(std::mem::size_of::<T>()),
        }
    }

    pub fn is_mapped(&self) -> bool {
        matches!(self.backing, Backing::Mapped(..))
    }

    pub fn as_slice(&self) -> &[T] {
        match &self.backing {
            Backing::Heap(v) => &v[..self.len],
            Backing::Mapped(m, _) => {
                let map = m.map.as_ref().expect("spill mapping alive");
                unsafe { std::slice::from_raw_parts(map.as_ptr() as *const T, self.len) }
            }
        }
    }

    pub fn as_mut_slice(&mut self) -> &mut [T] {
        match &mut self.backing {
            Backing::Heap(v) => &mut v[..self.len],
            Backing::Mapped(m, _) => {
                let map = m.map.as_mut().expect("spill mapping alive");
                unsafe { std::slice::from_raw_parts_mut(map.as_mut_ptr() as *mut T, self.len) }
            }
        }
    }

    /// 申请额外 `additional` 个元素容量。与 `Vec::reserve` 语义一致（不改变 len）。
    pub fn reserve(&mut self, additional: usize) {
        let target = self.len.checked_add(additional).expect("capacity overflow");
        if target <= self.capacity() {
            return;
        }
        self.grow_to(target, false);
    }

    pub fn try_reserve(&mut self, additional: usize) -> Result<(), std::collections::TryReserveError> {
        let Some(t) = self.len.checked_add(additional) else {
            return Err(capacity_overflow::<T>());
        };
        if t <= self.capacity() {
            return Ok(());
        }
        self.try_grow_to(t, false)
    }

    /// 精确增长（只申请到 target，不做 1.5x 过配）。加载后补 3% 增量余量时用它，
    /// 避免为了 3% 余量把整列按 1.5x 重映射拷贝一遍。
    pub fn try_reserve_exact(&mut self, additional: usize) -> Result<(), std::collections::TryReserveError> {
        let Some(t) = self.len.checked_add(additional) else {
            return Err(capacity_overflow::<T>());
        };
        if t <= self.capacity() {
            return Ok(());
        }
        self.try_grow_to(t, true)
    }

    fn grow_to(&mut self, target: usize, exact: bool) {
        if self.try_grow_to(target, exact).is_err() {
            panic!("spill vector capacity overflow or allocation failure");
        }
    }

    fn try_grow_to(
        &mut self,
        target: usize,
        exact: bool,
    ) -> Result<(), std::collections::TryReserveError> {
        let elem = std::mem::size_of::<T>();
        let current = self.capacity();
        let new_cap = if exact {
            target
        } else {
            let grown = current
                .checked_mul(3)
                .and_then(|v| v.checked_div(2))
                .unwrap_or(usize::MAX)
                .max(current.checked_add(1).unwrap_or(usize::MAX));
            target.max(grown)
        };
        let Some(new_bytes) = new_cap.checked_mul(elem) else {
            return Err(capacity_overflow::<T>());
        };
        let want_mapped = matches!(self.backing, Backing::Mapped(..)) || new_bytes >= SPILL_THRESHOLD;
        if want_mapped {
            match Mapping::new::<T>(new_cap) {
                Ok(mut m) => {
                    if self.len > 0 {
                        let src = self.as_slice();
                        let bytes = self.len * elem;
                        unsafe {
                            let dst = m.map.as_mut().expect("new mapping").as_mut_ptr();
                            std::ptr::copy_nonoverlapping(src.as_ptr() as *const u8, dst, bytes);
                        }
                    }
                    self.replace_backing(Backing::Mapped(m, PhantomData));
                    return Ok(());
                }
                Err(_) => {
                    // 磁盘满/映射失败：回退私有堆，仍走 fallible 路径避免测试与调用方 panic。
                    if let Backing::Mapped(..) = &self.backing {
                        let mut copy = Vec::new();
                        copy.try_reserve_exact(self.len)?;
                        copy.extend_from_slice(self.as_slice());
                        self.replace_backing(Backing::Heap(copy));
                    }
                    if let Backing::Heap(v) = &mut self.backing {
                        if target > v.len() {
                            v.try_reserve(target - v.len())?;
                        }
                        return Ok(());
                    }
                    return Err(capacity_overflow::<T>());
                }
            }
        }
        match &mut self.backing {
            Backing::Heap(v) => {
                if target > v.len() {
                    v.try_reserve(target - v.len())?;
                }
                Ok(())
            }
            Backing::Mapped(..) => Err(capacity_overflow::<T>()),
        }
    }

    fn replace_backing(&mut self, next: Backing<T>) {
        let mut old = std::mem::replace(&mut self.backing, next);
        if let Backing::Mapped(m, _) = &mut old {
            m.release::<T>();
        }
        drop(old);
    }

    pub fn push(&mut self, value: T) {
        if self.len == self.capacity() {
            self.reserve(1);
        }
        self.as_mut_slice_push(value);
    }

    fn as_mut_slice_push(&mut self, value: T) {
        let idx = self.len;
        // 先写槽位再增长 len（写失败会 panic，不破坏长度）。
        match &mut self.backing {
            Backing::Heap(v) => {
                debug_assert_eq!(idx, v.len());
                v.push(value);
                self.len = v.len();
            }
            Backing::Mapped(m, _) => {
                let map = m.map.as_mut().expect("spill mapping alive");
                unsafe {
                    let p = map.as_mut_ptr() as *mut T;
                    p.add(idx).write(value);
                }
                self.len = idx + 1;
            }
        }
    }

    pub fn pop(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        let idx = self.len - 1;
        let v = self.as_slice()[idx];
        self.len -= 1;
        if let Backing::Heap(vec) = &mut self.backing {
            vec.pop();
        }
        Some(v)
    }

    pub fn clear(&mut self) {
        self.len = 0;
        if let Backing::Heap(v) = &mut self.backing {
            v.clear();
        }
    }

    pub fn truncate(&mut self, len: usize) {
        if len < self.len {
            self.len = len;
            if let Backing::Heap(v) = &mut self.backing {
                v.truncate(len);
            }
        }
    }

    pub fn resize(&mut self, new_len: usize, value: T) {
        if new_len > self.len {
            self.reserve(new_len - self.len);
            while self.len < new_len {
                self.as_mut_slice_push(value);
            }
        } else {
            self.truncate(new_len);
        }
    }

    pub fn reserve_exact(&mut self, additional: usize) {
        let target = self.len.checked_add(additional).expect("capacity overflow");
        if target > self.capacity() {
            self.grow_to(target, true);
        }
    }

    pub fn extend_from_slice(&mut self, other: &[T]) {
        if other.is_empty() {
            return;
        }
        self.reserve(other.len());
        for &x in other {
            self.as_mut_slice_push(x);
        }
    }

    pub fn shrink_to_fit(&mut self) {
        // 仅当明显超配时重建；保留一点增长余量（约 3%），与服务端长期运行契合。
        let slack = (self.len / 32).max(1.min(self.len));
        let target = self.len.saturating_add(slack);
        if self.capacity() <= target.saturating_add(slack.saturating_mul(3)) {
            return;
        }
        let mut next = Self::with_capacity(target);
        next.extend_from_slice(self.as_slice());
        *self = next;
    }

    /// 从 `Vec` 接管：大列直接分配带 3% 增量余量的映射并一次拷贝，
/// 避免「先精确容量、再补 headroom」触发两次 500MB 级重映射。
    pub fn from_vec_with_headroom(mut v: Vec<T>) -> Self {
        let len = v.len();
        if len == 0 {
            return Self {
                backing: Backing::Heap(Vec::new()),
                len: 0,
            };
        }
        if v.capacity().saturating_mul(std::mem::size_of::<T>()) < SPILL_THRESHOLD {
            let cap = v.capacity();
            return Self {
                backing: Backing::Heap(v),
                len,
            };
        }
        let slack = (len / 32).max(4096.min(len));
        let cap = len.saturating_add(slack);
        if let Ok(mut m) = Mapping::new::<T>(cap) {
            if len > 0 {
                let bytes = len * std::mem::size_of::<T>();
                unsafe {
                    let dst = m.map.as_mut().expect("new mapping").as_mut_ptr();
                    std::ptr::copy_nonoverlapping(v.as_ptr() as *const u8, dst, bytes);
                }
            }
            v.clear();
            drop(v);
            return Self {
                backing: Backing::Mapped(m, PhantomData),
                len,
            };
        }
        let cap = v.capacity();
        Self {
            backing: Backing::Heap(v),
            len,
        }
    }

    pub fn into_vec(mut self) -> Vec<T> {
        match &mut self.backing {
            Backing::Heap(v) => std::mem::take(v),
            Backing::Mapped(..) => self.as_slice().to_vec(),
        }
    }
}

impl<T: SpillElem> Drop for SpillVec<T> {
    fn drop(&mut self) {
        if let Backing::Mapped(m, _) = &mut self.backing {
            m.release::<T>();
        }
    }
}

impl<T: SpillElem> Deref for SpillVec<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: SpillElem> DerefMut for SpillVec<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        self.as_mut_slice()
    }
}

impl<T: SpillElem> Clone for SpillVec<T> {
    fn clone(&self) -> Self {
        let mut next = Self::with_capacity(self.len().saturating_add((self.len() / 32).max(4096.min(self.len()))));
        next.extend_from_slice(self.as_slice());
        next
    }
}

impl<T: SpillElem + std::fmt::Debug> std::fmt::Debug for SpillVec<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_slice().fmt(f)
    }
}

impl<T: SpillElem + PartialEq> PartialEq for SpillVec<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}
impl<T: SpillElem + Eq> Eq for SpillVec<T> {}

impl<T: SpillElem + PartialEq> PartialEq<Vec<T>> for SpillVec<T> {
    fn eq(&self, other: &Vec<T>) -> bool {
        self.as_slice() == other.as_slice()
    }
}
impl<T: SpillElem + PartialEq> PartialEq<[T]> for SpillVec<T> {
    fn eq(&self, other: &[T]) -> bool {
        self.as_slice() == other
    }
}

impl<T: SpillElem> From<Vec<T>> for SpillVec<T> {
    fn from(v: Vec<T>) -> Self {
        Self::from_vec_with_headroom(v)
    }
}

impl<T: SpillElem> From<&[T]> for SpillVec<T> {
    fn from(s: &[T]) -> Self {
        Self::from_slice(s)
    }
}

impl<T: SpillElem> Extend<T> for SpillVec<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        let it = iter.into_iter();
        let (lower, _) = it.size_hint();
        if lower > 0 {
            self.reserve(lower);
        }
        for x in it {
            self.push(x);
        }
    }
}

impl<'a, T: SpillElem> Extend<&'a T> for SpillVec<T> {
    fn extend<I: IntoIterator<Item = &'a T>>(&mut self, iter: I) {
        let it = iter.into_iter();
        let (lower, _) = it.size_hint();
        if lower > 0 {
            self.reserve(lower);
        }
        for &x in it {
            self.push(x);
        }
    }
}

impl<T: SpillElem> IntoIterator for SpillVec<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}

impl<'a, T: SpillElem> IntoIterator for &'a SpillVec<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

impl<'a, T: SpillElem> IntoIterator for &'a mut SpillVec<T> {
    type Item = &'a mut T;
    type IntoIter = std::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.as_mut_slice().iter_mut()
    }
}

// 常用 Vec 专有方法（切片方法通过 Deref 自动可用）。
impl<T: SpillElem> SpillVec<T> {
    pub fn retain<F: FnMut(&T) -> bool>(&mut self, mut f: F) {
        let mut write = 0usize;
        for read in 0..self.len {
            let v = self.as_slice()[read];
            if f(&v) {
                if write != read {
                    self.as_mut_slice()[write] = v;
                }
                write += 1;
            }
        }
        self.truncate(write);
    }

    pub fn dedup(&mut self)
    where
        T: PartialEq,
    {
        let mut write = 0usize;
        for read in 0..self.len {
            let v = self.as_slice()[read];
            if write == 0 || self.as_slice()[write - 1] != v {
                if write != read {
                    self.as_mut_slice()[write] = v;
                }
                write += 1;
            }
        }
        self.truncate(write);
    }

    pub fn insert(&mut self, index: usize, value: T) {
        assert!(index <= self.len, "insertion index out of bounds");
        self.reserve(1);
        let len = self.len;
        let sl = self.as_mut_slice();
        unsafe {
            let p = sl.as_mut_ptr().add(index);
            std::ptr::copy(p, p.add(1), len - index);
            p.write(value);
        }
        self.len = len + 1;
    }

    pub fn remove(&mut self, index: usize) -> T {
        assert!(index < self.len, "removal index out of bounds");
        let len = self.len;
        let v = self.as_slice()[index];
        let sl = self.as_mut_slice();
        unsafe {
            let p = sl.as_mut_ptr().add(index);
            std::ptr::copy(p.add(1), p, len - index - 1);
        }
        self.len = len - 1;
        v
    }

    pub fn swap_remove(&mut self, index: usize) -> T {
        assert!(index < self.len, "swap_remove index out of bounds");
        let last = self.len - 1;
        let v = self.as_slice()[index];
        if index != last {
            let last_v = self.as_slice()[last];
            self.as_mut_slice()[index] = last_v;
        }
        self.len = last;
        v
    }

    pub fn append(&mut self, other: &mut Vec<T>) {
        self.extend_from_slice(other.as_slice());
        other.clear();
    }

    /// 移除并返回 `range` 内的元素（与 `Vec::drain` 语义一致，立即缩容）。
    pub fn drain<R: std::ops::RangeBounds<usize>>(&mut self, range: R) -> std::vec::IntoIter<T> {
        use std::ops::Bound;
        let start = match range.start_bound() {
            Bound::Included(&n) => n,
            Bound::Excluded(&n) => n + 1,
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(&n) => n + 1,
            Bound::Excluded(&n) => n,
            Bound::Unbounded => self.len,
        };
        assert!(start <= end && end <= self.len, "drain range out of bounds");
        let out: Vec<T> = self.as_slice()[start..end].to_vec();
        if end < self.len {
            let len = self.len;
            let src = unsafe { self.as_slice().as_ptr().add(end) };
            let dst = unsafe { self.as_mut_slice().as_mut_ptr().add(start) };
            unsafe {
                std::ptr::copy(src, dst, len - end);
            }
        }
        self.truncate(self.len - (end - start));
        out.into_iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_small_vector_behaves_like_vec() {
        let mut v: SpillVec<u32> = SpillVec::new();
        v.push(1);
        v.extend_from_slice(&[2, 3, 4]);
        assert_eq!(&v[..], &[1, 2, 3, 4]);
        assert!(!v.is_mapped());
        assert_eq!(v.pop(), Some(4));
        v.truncate(2);
        assert_eq!(v.len(), 2);
        v.retain(|x| *x == 2);
        assert_eq!(v.as_slice(), &[2]);
        assert_eq!(v.remove(0), 2);
        assert!(v.is_empty());
    }

    #[test]
    fn large_vector_spills_to_mapping_and_survives_growth() {
        // 2M u64 = 16MB，超过 8MB 阈值。
        let n = 2_000_000usize;
        let mut v: SpillVec<u64> = SpillVec::with_capacity(n);
        assert!(v.is_mapped());
        for i in 0..n {
            v.push(i as u64);
        }
        // 触发一次跨映射增长。
        v.push(42);
        assert!(v.is_mapped());
        assert_eq!(v.len(), n + 1);
        assert_eq!(v[0], 0);
        assert_eq!(v[n - 1], (n - 1) as u64);
        assert_eq!(v[n], 42);
        assert_eq!(v.iter().sum::<u64>(), (n as u64) * ((n - 1) as u64) / 2 + 42);

        let cloned = v.clone();
        assert_eq!(cloned.len(), v.len());
        assert_eq!(cloned[n], 42);
        let mut v2 = v;
        v2.truncate(10);
        assert_eq!(v2.len(), 10);
        let after = mapped_stats();
        let _ = after;
    }

    #[test]
    fn spill_write_read_roundtrip_without_touching_unused_capacity() {
        let mut v: SpillVec<u32> = SpillVec::with_capacity(3_000_000);
        assert!(v.is_mapped());
        assert_eq!(v.len(), 0);
        v.extend_from_slice(&[7, 8, 9]);
        assert_eq!(&v[..], &[7, 8, 9]);
    }
}