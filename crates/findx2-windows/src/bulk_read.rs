//! W4 全文首建 bulk 直读：按 FRN 直读卷（`OpenFileById` + `$DATA` run 物理簇序读取）。
//!
//! 分层：
//! - **RawVolume**（服务以 SYSTEM/管理员运行时可开卷句柄）：`OpenFileById(FILE_READ_DATA)`
//!   做 ACL 预检与元数据校验 → `FSCTL_GET_RETRIEVAL_POINTERS` 取 extent → 按 LCN 升序
//!   用卷句柄直读物理簇 → 读后与正常句柄首尾抽样比对；任何一步失败回退下一层。
//! - **FileId**（普通用户态）：`OpenFileById(FILE_READ_DATA)` 直读，跳过整条路径解析。
//! - 非 NTFS / 远程（SMB、WebDAV）/ 无法打开：`Disabled`，全部走原逐文件路径。
//!
//! 安全边界：压缩 / 加密 / 重解析点 / 稀疏 / 离线 / 云占位 / 修改时间 <5 分钟 /
//! 超过类型阈值 / VDL 尾未初始化 / 大小变化 / 抽样校验不一致 → 一律回退，不猜测数据。

/// MFT `$DATA` 缓存文件默认按 30 天过期（与 lcn-cache 一致）；预生成与加载侧共用。
pub const MFT_DATA_CACHE_TTL_SECS: u64 = 30 * 86400;

/// 单次批量 MFT 顺序预取的请求字节上限（findx2-content 批次窗口与本值对齐）。
pub const MFT_PREFETCH_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

/// MFT `$DATA` 缓存环境开关（预生成与加载侧共用）：
/// `FINDX_NO_MFT_DATA_CACHE` 任意值或 `FINDX_MFT_RAW=0/off/false` 均完全停用缓存
/// （既不重新生成，也不加载已有文件），全部退回旧句柄路径。
pub fn mft_data_cache_env_disabled(mft_raw: Option<&str>, no_mft_data_cache: bool) -> bool {
    if no_mft_data_cache {
        return true;
    }
    matches!(
        mft_raw.map(str::trim),
        Some(v) if v.eq_ignore_ascii_case("0")
            || v.eq_ignore_ascii_case("off")
            || v.eq_ignore_ascii_case("false")
    )
}

#[cfg(windows)]
mod imp {
    use std::collections::HashSet;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    use crate::mft_extents::{decode_mft_data_cache, MftDataCache};

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, OpenFileById, ReadFile, SetFilePointerEx,
        BY_HANDLE_FILE_INFORMATION, FILE_BEGIN, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_SEQUENTIAL_SCAN,
        FILE_ID_DESCRIPTOR, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FileIdType, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::{
        FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_GET_RETRIEVAL_POINTERS, NTFS_VOLUME_DATA_BUFFER,
        STARTING_VCN_INPUT_BUFFER,
    };

    const FILE_ATTR_COMPRESSED: u32 = 0x800;
    const FILE_ATTR_ENCRYPTED: u32 = 0x4000;
    const FILE_ATTR_REPARSE: u32 = 0x400;
    const FILE_ATTR_SPARSE: u32 = 0x200;
    const FILE_ATTR_OFFLINE: u32 = 0x1000;
    const FILE_ATTR_RECALL_ON_OPEN: u32 = 0x40000;
    const FILE_ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x400000;
    const FILE_ATTR_DIRECTORY: u32 = 0x10;
    /// 5 分钟（FILETIME 100ns 单位）。
    const RECENT_FT: u64 = 5 * 60 * 10_000_000;
    /// `FSCTL_QUERY_ALLOCATED_RANGES`：取 VDL（有效数据长度）覆盖范围。
    const FSCTL_QUERY_ALLOCATED_RANGES: u32 = 0x0009_40CF;
    const READ_CHUNK: usize = 32 * 1024 * 1024;
    use super::MFT_DATA_CACHE_TTL_SECS;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum BulkMode {
        RawVolume,
        FileId,
        Disabled,
    }

    /// 一次 bulk 读取的结果；`Fallback` 携带原因（统计与测试用）。
    pub enum BulkOutcome {
        Read(Vec<u8>),
        Fallback(&'static str),
    }

    /// 批量预取的单个文件请求（`attrs` 为 Win32 原始属性）。
    #[derive(Clone, Copy, Debug)]
    pub struct BulkPrefetchReq {
        pub frn: u64,
        pub size: u64,
        pub attrs: u32,
        pub mtime_ft: u64,
        pub max_bytes: u64,
    }

    /// 纯函数安全判定：属性 / 大小 / 最近修改（不碰 IO，可单测）。
    pub fn check_bulk_safe(
        attrs: u32,
        size: u64,
        mtime_ft: u64,
        now_ft: u64,
        max_bytes: u64,
    ) -> std::result::Result<(), &'static str> {
        if attrs & FILE_ATTR_DIRECTORY != 0 {
            return Err("directory");
        }
        if size == 0 {
            return Err("empty");
        }
        if attrs & FILE_ATTR_COMPRESSED != 0 {
            return Err("compressed");
        }
        if attrs & FILE_ATTR_ENCRYPTED != 0 {
            return Err("encrypted");
        }
        if attrs & FILE_ATTR_REPARSE != 0 {
            return Err("reparse");
        }
        if attrs & FILE_ATTR_SPARSE != 0 {
            return Err("sparse");
        }
        if attrs & (FILE_ATTR_OFFLINE | FILE_ATTR_RECALL_ON_OPEN | FILE_ATTR_RECALL_ON_DATA_ACCESS) != 0
        {
            return Err("offline");
        }
        if now_ft.saturating_sub(mtime_ft) < RECENT_FT {
            return Err("recent");
        }
        if size > max_bytes {
            return Err("over_limit");
        }
        Ok(())
    }

    /// 原始卷句柄的 ReadFile 要求缓冲区按扇区/簇对齐、读取长度与偏移为扇区倍数。
    /// 普通 `Vec<u8>` 只有 1 字节对齐，直接读非驻留文件会失败并退回慢速句柄路径。
    struct AlignedBuf {
        ptr: *mut u8,
        layout: std::alloc::Layout,
    }

    impl AlignedBuf {
        fn zeroed(len: usize, align: usize) -> Option<Self> {
            let layout = std::alloc::Layout::from_size_align(len, align).ok()?;
            let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
            if ptr.is_null() {
                return None;
            }
            Some(Self { ptr, layout })
        }
        fn as_mut(&mut self) -> &mut [u8] {
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
        }
    }

    impl Drop for AlignedBuf {
        fn drop(&mut self) {
            unsafe { std::alloc::dealloc(self.ptr, self.layout) };
        }
    }

    struct RawVol {
        handle: HANDLE,
    }
    unsafe impl Send for RawVol {}

    impl Drop for RawVol {
        fn drop(&mut self) {
            if !self.handle.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }

    /// 卷句柄池：每个线程读写时独占一个句柄，避免单一 raw 锁把所有物理读串行化。
    /// 空闲句柄留在池中复用；池空时按卷路径临时新开一个句柄（仍需管理员/SYSTEM 权限），
    /// 用完后归还。`path=None` 用于单测（只使用预置句柄，不再新开卷）。
    struct RawPool {
        path: Option<String>,
        idle: Mutex<Vec<RawVol>>,
    }

    struct RawLease<'a> {
        pool: &'a RawPool,
        vol: Option<RawVol>,
    }

    impl<'a> RawLease<'a> {
        fn handle(&self) -> HANDLE {
            self.vol.as_ref().map(|v| v.handle).unwrap_or_default()
        }
    }

    impl Drop for RawLease<'_> {
        fn drop(&mut self) {
            if let Some(v) = self.vol.take() {
                if let Ok(mut idle) = self.pool.idle.lock() {
                    idle.push(v);
                }
            }
        }
    }

    fn open_volume_handle(vol_path: &str) -> Option<HANDLE> {
        let wv = wide(vol_path);
        let h = unsafe {
            CreateFileW(
                PCWSTR(wv.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        };
        match h {
            Ok(h) if !h.is_invalid() => Some(h),
            Ok(h) => {
                unsafe {
                    let _ = CloseHandle(h);
                }
                None
            }
            Err(_) => None,
        }
    }

    impl RawPool {
        fn empty() -> Self {
            RawPool {
                path: None,
                idle: Mutex::new(Vec::new()),
            }
        }

        fn from_handle(handle: HANDLE) -> Self {
            RawPool {
                path: None,
                idle: Mutex::new(vec![RawVol { handle }]),
            }
        }

        fn for_volume(vol_path: String, first: HANDLE) -> Self {
            RawPool {
                path: Some(vol_path),
                idle: Mutex::new(vec![RawVol { handle: first }]),
            }
        }

        fn checkout(&self) -> Option<RawLease<'_>> {
            if let Ok(mut idle) = self.idle.lock() {
                if let Some(vol) = idle.pop() {
                    return Some(RawLease {
                        pool: self,
                        vol: Some(vol),
                    });
                }
            }
            let path = self.path.as_deref()?;
            let handle = open_volume_handle(path)?;
            Some(RawLease {
                pool: self,
                vol: Some(RawVol { handle }),
            })
        }
    }

    pub struct BulkReader {
        root: String,
        mode: BulkMode,
        hint: HANDLE,
        raw: RawPool,
        bytes_per_cluster: u64,
        /// 会话前卷 USN 水位（`NextUsn`）；不可用时 None。调用方结束时比对该水位可判「读期间变更」。
        usn_watermark: Option<u64>,
        /// RawVolume 专用的 `$MFT` 记录级 `$DATA` 缓存（无缓存/过期/USN 变化则 None）。
        mft: Option<MftDataCache>,
        /// 缓存快照之后经 USN 增量标脏的 FRN：这些文件必须回退旧句柄路径。
        mft_dirty: HashSet<u64>,
        mft_raw_reads: AtomicU64,
        mft_raw_fallbacks: AtomicU64,
    }

    unsafe impl Send for BulkReader {}
    unsafe impl Sync for BulkReader {}

    impl Drop for BulkReader {
        fn drop(&mut self) {
            if !self.hint.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.hint);
                }
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn normalize_drive(root: &str) -> Option<String> {
        let t = root.trim();
        if t.is_empty() || t.starts_with("\\\\") || t.starts_with("http://") || t.starts_with("https://") {
            return None;
        }
        let b = t.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            Some(format!("{}:", (b[0] as char).to_ascii_uppercase()))
        } else {
            None
        }
    }

    fn mft_raw_enabled() -> bool {
        !crate::mft_data_cache_env_disabled(
            std::env::var("FINDX_MFT_RAW").ok().as_deref(),
            std::env::var_os("FINDX_NO_MFT_DATA_CACHE").is_some(),
        )
    }

    fn mft_cache_path(drive: &str) -> Option<std::path::PathBuf> {
        let letter = drive.chars().next()?.to_ascii_uppercase();
        let dir = match std::env::var_os("FINDX_MFT_DATA_CACHE_DIR") {
            Some(d) if !d.is_empty() => std::path::PathBuf::from(d),
            _ => std::path::PathBuf::from(std::env::var_os("ProgramData")?)
                .join("FindX"),
        };
        Some(dir.join(format!("mft-data-{letter}.bin")))
    }

    /// 加载 `mft-data-X.bin` 并验证：30 天内、卷簇大小一致、USN journal id 与
    /// NextUsn 和当前卷完全相同。任何一条不满足都返回 None，调用方走旧句柄路径。
    fn load_valid_mft_cache(
        drive: &str,
        bytes_per_cluster: u64,
    ) -> Option<(MftDataCache, HashSet<u64>)> {
        if !mft_raw_enabled() {
            return None;
        }
        let path = mft_cache_path(drive)?;
        let md = std::fs::metadata(&path).ok()?;
        let age = md.modified().ok()?.elapsed().ok()?.as_secs();
        if age >= MFT_DATA_CACHE_TTL_SECS {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        let cache = decode_mft_data_cache(&bytes).ok()?;
        if cache.is_empty() || cache.bytes_per_cluster() != bytes_per_cluster {
            return None;
        }
        let (cur_id, cur_first, cur_next) = crate::query_journal_state(drive).ok()?;
        let (cache_id, cache_next) = cache.usn_watermark();
        let cur_next_u = cur_next.max(0) as u64;
        if !crate::mft_cache_usn_reusable(cache_id, cache_next, cur_id, cur_first, cur_next) {
            return None;
        }
        let dirty = if cache_next == cur_next_u {
            HashSet::new()
        } else {
            crate::read_usn_changed_frns(
                drive,
                cur_id,
                cache_next as i64,
                cur_next_u as i64,
            )
            .ok()?
        };
        Some((cache, dirty))
    }

    #[cfg(test)]
    pub(crate) fn test_reader_with_mft_cache(
        handle: HANDLE,
        cache: MftDataCache,
        bytes_per_cluster: u64,
    ) -> BulkReader {
        BulkReader {
            root: "T:".into(),
            mode: BulkMode::RawVolume,
            hint: HANDLE::default(),
            raw: RawPool::from_handle(handle),
            bytes_per_cluster,
            usn_watermark: None,
            mft: Some(cache),
            mft_dirty: HashSet::new(),
            mft_raw_reads: AtomicU64::new(0),
            mft_raw_fallbacks: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_reader_with_mft_cache_path(
        path: &str,
        cache: MftDataCache,
        bytes_per_cluster: u64,
    ) -> BulkReader {
        BulkReader {
            root: "T:".into(),
            mode: BulkMode::RawVolume,
            hint: HANDLE::default(),
            raw: RawPool {
                path: Some(path.to_string()),
                idle: Mutex::new(Vec::new()),
            },
            bytes_per_cluster,
            usn_watermark: None,
            mft: Some(cache),
            mft_dirty: HashSet::new(),
            mft_raw_reads: AtomicU64::new(0),
            mft_raw_fallbacks: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    impl BulkReader {
        pub(super) fn mark_mft_dirty(&mut self, frn: u64) {
            self.mft_dirty.insert(frn);
        }
    }

    impl BulkReader {
        /// 为卷打开 bulk 读取器。非 NTFS / 远程 / 无权限 → `Disabled` 实例（仍可安全调用）。
        pub fn open(root: &str) -> Self {
            let disabled = || BulkReader {
                root: root.to_string(),
                mode: BulkMode::Disabled,
                hint: HANDLE::default(),
                raw: RawPool::empty(),
                bytes_per_cluster: 4096,
                usn_watermark: None,
                mft: None,
                mft_dirty: HashSet::new(),
                mft_raw_reads: AtomicU64::new(0),
                mft_raw_fallbacks: AtomicU64::new(0),
            };
            let Some(drive) = normalize_drive(root) else {
                return disabled();
            };
            // 文件系统：只认 NTFS（FAT/exFAT/ReFS/网络重定向一律禁用）。
            let fs = crate::volume_filesystem_name(&drive).unwrap_or_default();
            if !fs.eq_ignore_ascii_case("NTFS") {
                return disabled();
            }
            let usn_watermark = crate::query_journal_state(&drive).ok().map(|(_, _, next)| next.max(0) as u64);
            // 提示句柄：卷根目录，用于 OpenFileById。
            let hint_path = format!("{drive}\\");
            let wh = wide(&hint_path);
            let hint = unsafe {
                CreateFileW(
                    PCWSTR(wh.as_ptr()),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
            };
            let hint = match hint {
                Ok(h) if !h.is_invalid() => h,
                _ => return disabled(),
            };
            // 尝试开原始卷句柄（SYSTEM / 管理员 + SeBackupPrivilege 时成功）。
            let vol_path = format!(r"\\.\{drive}");
            let wv = wide(&vol_path);
            let vol = unsafe {
                CreateFileW(
                    PCWSTR(wv.as_ptr()),
                    GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
            };
            let mut mode = BulkMode::FileId;
            let mut raw = RawPool::empty();
            let mut bpc = 4096u64;
            if let Ok(h) = vol {
                if !h.is_invalid() {
                    // 查询 NTFS 卷参数拿簇大小；失败则关闭原始句柄退回 FileId。
                    let mut ok = false;
                    unsafe {
                        let mut buf = vec![0u8; size_of::<NTFS_VOLUME_DATA_BUFFER>() + 256];
                        let mut ret: u32 = 0;
                        if DeviceIoControl(
                            h,
                            FSCTL_GET_NTFS_VOLUME_DATA,
                            None,
                            0,
                            Some(buf.as_mut_ptr() as _),
                            buf.len() as u32,
                            Some(&mut ret),
                            None,
                        )
                        .is_ok()
                        {
                            let vd = &*(buf.as_ptr() as *const NTFS_VOLUME_DATA_BUFFER);
                            if vd.BytesPerCluster > 0 {
                                bpc = vd.BytesPerCluster as u64;
                                ok = true;
                            }
                        }
                        if ok {
                            raw = RawPool::for_volume(vol_path.clone(), h);
                            mode = BulkMode::RawVolume;
                        } else {
                            let _ = CloseHandle(h);
                        }
                    }
                }
            }
            let (mft, mft_dirty) = if mode == BulkMode::RawVolume {
                match load_valid_mft_cache(&drive, bpc) {
                    Some((c, d)) => (Some(c), d),
                    None => (None, HashSet::new()),
                }
            } else {
                (None, HashSet::new())
            };
            BulkReader {
                root: drive,
                mode,
                hint,
                raw,
                bytes_per_cluster: bpc,
                usn_watermark,
                mft,
                mft_dirty,
                mft_raw_reads: AtomicU64::new(0),
                mft_raw_fallbacks: AtomicU64::new(0),
            }
        }

        pub fn mode(&self) -> BulkMode {
            self.mode
        }

        pub fn root(&self) -> &str {
            &self.root
        }

        pub fn usn_watermark(&self) -> Option<u64> {
            self.usn_watermark
        }

        /// MFT `$DATA` 缓存直读是否启用（缓存有效且未被环境变量关闭）。
        pub fn mft_raw_enabled(&self) -> bool {
            self.mode == BulkMode::RawVolume && self.mft.is_some() && mft_raw_enabled()
        }

        pub fn mft_cache_entries(&self) -> usize {
            self.mft.as_ref().map(|c| c.len()).unwrap_or(0)
        }

        /// 本读取器通过 MFT 缓存成功直读/回退的次数（诊断用）。
        pub fn mft_raw_reads(&self) -> u64 {
            self.mft_raw_reads.load(Ordering::Relaxed)
        }

        pub fn mft_raw_fallbacks(&self) -> u64 {
            self.mft_raw_fallbacks.load(Ordering::Relaxed)
        }

        /// 读一个文件。`max_bytes` 是类型/大小硬切阈值；任何不满足都 `Fallback`。
        pub fn read_file(
            &self,
            frn: u64,
            size: u64,
            attrs: u32,
            mtime_ft: u64,
            now_ft: u64,
            max_bytes: u64,
        ) -> BulkOutcome {
            if self.mode == BulkMode::Disabled {
                return BulkOutcome::Fallback("disabled");
            }
            if let Err(reason) = check_bulk_safe(attrs, size, mtime_ft, now_ft, max_bytes) {
                return BulkOutcome::Fallback(reason);
            }
            // RawVolume + 有效 MFT `$DATA` 缓存：绕过 OpenFileById / ACL 句柄打开，
            // 常驻小文件直接从缓存取正文，非驻留按记录的 runlist 对卷句柄顺序直读。
            // 缓存与卷 USN 水位绑定（open 时已校验），任何不匹配/不支持形状回退旧路径。
            if self.mode == BulkMode::RawVolume && mft_raw_enabled() {
                if let Some(cache) = self.mft.as_ref() {
                    if let Some(e) = cache.find(frn) {
                        if self.mft_dirty.contains(&frn) {
                            self.mft_raw_fallbacks.fetch_add(1, Ordering::Relaxed);
                        } else if !e.is_unsupported() {
                            if let Err(reason) = check_bulk_safe(
                                e.attrs,
                                e.size,
                                e.mtime_ft,
                                now_ft,
                                max_bytes,
                            ) {
                                self.mft_raw_fallbacks.fetch_add(1, Ordering::Relaxed);
                                return BulkOutcome::Fallback(reason);
                            }
                            if e.size != size {
                                self.mft_raw_fallbacks.fetch_add(1, Ordering::Relaxed);
                                return BulkOutcome::Fallback("size_changed");
                            }
                            let bytes = if e.is_resident() {
                                cache
                                    .resident_bytes(e)
                                    .filter(|b| b.len() as u64 == size)
                                    .map(|b| b.to_vec())
                            } else {
                                cache
                                    .runs_for(e)
                                    .and_then(|runs| self.read_raw_runs(runs, size))
                            };
                            if let Some(buf) = bytes {
                                self.mft_raw_reads.fetch_add(1, Ordering::Relaxed);
                                return BulkOutcome::Read(buf);
                            }
                            self.mft_raw_fallbacks.fetch_add(1, Ordering::Relaxed);
                        }
                        // 形状不支持（属性列表/压缩/稀疏等）或直读失败：走旧句柄路径。
                    }
                }
            }
            // ACL / 存在性预检：OpenFileById(FILE_READ_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL)。
            let h = match self.open_data(frn) {
                Ok(h) => h,
                Err(code) => {
                    return BulkOutcome::Fallback(match code {
                        5 | 0x522 => "access_denied",
                        2 | 3 => "not_found",
                        _ => "open_failed",
                    });
                }
            };
            // 用正常句柄复核实时属性 / 大小 / mtime（索引可能过期）。
            let mut bh = BY_HANDLE_FILE_INFORMATION::default();
            if unsafe { GetFileInformationByHandle(h, &mut bh) }.is_err() {
                unsafe {
                    let _ = CloseHandle(h);
                }
                return BulkOutcome::Fallback("info_failed");
            }
            let cur_size = ((bh.nFileSizeHigh as u64) << 32) | bh.nFileSizeLow as u64;
            let cur_attrs = bh.dwFileAttributes;
            let cur_mtime = ((bh.ftLastWriteTime.dwHighDateTime as u64) << 32)
                | bh.ftLastWriteTime.dwLowDateTime as u64;
            if cur_size != size {
                unsafe {
                    let _ = CloseHandle(h);
                }
                return BulkOutcome::Fallback("size_changed");
            }
            if let Err(reason) = check_bulk_safe(cur_attrs, cur_size, cur_mtime, now_ft, max_bytes) {
                unsafe {
                    let _ = CloseHandle(h);
                }
                return BulkOutcome::Fallback(reason);
            }
            // VDL：仅 RawVolume 物理簇直读需要有效数据覆盖校验（FileId 正常读由文件系统保证
// 不返回未初始化簇）；跳过每次 ioctl 可省约 1/5 系统调用。
            if self.mode == BulkMode::RawVolume {
                if !vdl_covers(h, size) {
                    unsafe {
                        let _ = CloseHandle(h);
                    }
                    return BulkOutcome::Fallback("vdl_incomplete");
                }
            }
            // RawVolume：extent 表 + 物理簇直读 + 抽样校验。
            if self.mode == BulkMode::RawVolume {
                if let Ok(extents) = retrieval_extents(h) {
                    match self.read_raw(&extents, size) {
                        Ok(buf) if buf.len() as u64 == size => {
                            if verify_samples(h, &buf) {
                                unsafe {
                                    let _ = CloseHandle(h);
                                }
                                return BulkOutcome::Read(buf);
                            } else {
                                // 抽样不一致：回退 FileId 正常读（保正确），记录原因。
                                if let Some(buf2) = read_via_handle(h, size) {
                                    unsafe {
                                        let _ = CloseHandle(h);
                                    }
                                    return BulkOutcome::Read(buf2);
                                }
                                unsafe {
                                    let _ = CloseHandle(h);
                                }
                                return BulkOutcome::Fallback("verify_mismatch");
                            }
                        }
                        _ => {
                            // 常驻数据（小文件）/ extent 不可读 → 落到下面的 FileId 直读。
                        }
                    }
                }
            }
            let r = read_via_handle(h, size);
            unsafe {
                let _ = CloseHandle(h);
            }
            match r {
                Some(buf) => BulkOutcome::Read(buf),
                None => BulkOutcome::Fallback("read_failed"),
            }
        }

        /// 批量读取：把一批按 LCN 排序的小文件合并成连续物理区段，用单卷句柄大块顺序读，
        /// 再把字节切回各文件。返回与 `reqs` 等长的槽位：`Some(bytes)` 表示已从 MFT
        /// `$DATA` 缓存直读成功；`None` 表示调用方应回退 `read_file`（原因/统计在那边记）。
        /// 仅处理 RawVolume + 有效 MFT 缓存；常驻小文件直接拷贝；总请求字节上限 128MiB。
        pub fn prefetch_mft(
            &self,
            reqs: &[BulkPrefetchReq],
            now_ft: u64,
        ) -> Vec<Option<Vec<u8>>> {
            let mut out: Vec<Option<Vec<u8>>> = (0..reqs.len()).map(|_| None).collect();
            if reqs.is_empty() || self.mode != BulkMode::RawVolume || !mft_raw_enabled() {
                return out;
            }
            let Some(cache) = self.mft.as_ref() else { return out; };
            let bpc = self.bytes_per_cluster.max(1);
            struct Seg { lcn: u64, len: u64, idx: usize, off: u64 }
            let mut segs: Vec<Seg> = Vec::new();
            let mut pending = vec![false; reqs.len()];
            let mut work: Vec<Option<Vec<u8>>> = (0..reqs.len()).map(|_| None).collect();
            let mut filled = vec![0u64; reqs.len()];
            const PREFETCH_BUDGET: u64 = super::MFT_PREFETCH_BUDGET_BYTES;
            let mut budget_used = 0u64;
            for (i, req) in reqs.iter().enumerate() {
                if check_bulk_safe(req.attrs, req.size, req.mtime_ft, now_ft, req.max_bytes).is_err() {
                    continue;
                }
                let Some(e) = cache.find(req.frn) else { continue; };
                if self.mft_dirty.contains(&req.frn) || e.is_unsupported() {
                    continue;
                }
                if check_bulk_safe(e.attrs, e.size, e.mtime_ft, now_ft, req.max_bytes).is_err() {
                    continue;
                }
                if e.size != req.size {
                    continue;
                }
                if e.is_resident() {
                    if let Some(b) = cache.resident_bytes(e).filter(|b| b.len() as u64 == req.size) {
                        out[i] = Some(b.to_vec());
                        self.mft_raw_reads.fetch_add(1, Ordering::Relaxed);
                    }
                    continue;
                }
                if budget_used.saturating_add(req.size) > PREFETCH_BUDGET {
                    continue;
                }
                let Some(runs) = cache.runs_for(e) else { continue; };
                let total_clusters: u64 = match runs
                    .iter()
                    .try_fold(0u64, |acc, &(_, len)| acc.checked_add(len))
                {
                    Some(v) => v,
                    None => continue,
                };
                if total_clusters.checked_mul(bpc).map_or(true, |b| b < req.size) {
                    continue;
                }
                let mut vcn_clusters = 0u64;
                let before = segs.len();
                for &(lcn, len) in runs {
                    if len == 0 {
                        continue;
                    }
                    let off = match vcn_clusters.checked_mul(bpc) {
                        Some(v) if v < req.size => v,
                        _ => break,
                    };
                    segs.push(Seg { lcn, len, idx: i, off });
                    vcn_clusters = match vcn_clusters.checked_add(len) {
                        Some(v) => v,
                        None => break,
                    };
                }
                if vcn_clusters.checked_mul(bpc).map_or(true, |b| b < req.size)
                    || segs.len() == before
                {
                    segs.truncate(before);
                    continue;
                }
                let Ok(buf_len) = usize::try_from(req.size) else {
                    segs.truncate(before);
                    continue;
                };
                work[i] = Some(vec![0u8; buf_len]);
                pending[i] = true;
                budget_used += req.size;
            }
            if segs.is_empty() {
                return out;
            }
            let mut failed = vec![false; reqs.len()];
            let Some(lease) = self.raw.checkout() else { return out; };
            let handle = lease.handle();
            segs.sort_unstable_by_key(|s| s.lcn);
            let align = usize::try_from(bpc.max(4096)).unwrap_or(4096);
            let max_span_clusters = (16 * 1024 * 1024u64 / bpc).max(1);
            // 只桥接小空洞：按真实全局物理序统计，phase1 约 49% 字节与前文件物理连续，
            // 桥接 ≤16KB 空洞可覆盖约 54% 字节而额外读放大仅约 10%（64KB 阈值会放大 38%，
            // 256KB 阈值放大 130%）。更大的空洞不预取，交给 rayon 并行逐文件读保留并发。
            let max_gap_clusters = (16 * 1024u64 / bpc).max(1);
            let mut pos = 0usize;
            while pos < segs.len() {
                let start = segs[pos].lcn;
                let mut end = start.saturating_add(segs[pos].len);
                let mut next = pos + 1;
                while next < segs.len() {
                    let s = &segs[next];
                    let s_end = s.lcn.saturating_add(s.len);
                    let new_end = end.max(s_end);
                    if s.lcn <= end.saturating_add(max_gap_clusters)
                        && new_end.saturating_sub(start) <= max_span_clusters
                    {
                        end = new_end;
                        next += 1;
                    } else {
                        break;
                    }
                }
                // 只处理真正合并了 ≥2 个文件的区段；单文件区段不在这里串行读，留给调用方
                // 的并行逐文件 fetch（否则会把 8 线程随机读退化成单线程串行读）。
                let mut first_idx = usize::MAX;
                let mut multi_file = false;
                for s in &segs[pos..next] {
                    if first_idx == usize::MAX {
                        first_idx = s.idx;
                    } else if s.idx != first_idx {
                        multi_file = true;
                        break;
                    }
                }
                if !multi_file {
                    pos = next;
                    continue;
                }
                let span_clusters = end.saturating_sub(start);
                let span_bytes = span_clusters
                    .checked_mul(bpc)
                    .and_then(|v| usize::try_from(v).ok())
                    .filter(|&v| v > 0);
                let Some(span_bytes) = span_bytes else {
                    for s in &segs[pos..next] { failed[s.idx] = true; }
                    pos = next;
                    continue;
                };
                let Some(mut tmp) = AlignedBuf::zeroed(span_bytes, align) else {
                    for s in &segs[pos..next] { failed[s.idx] = true; }
                    pos = next;
                    continue;
                };
                let read_buf = tmp.as_mut();
                let file_pos = match start.checked_mul(bpc) {
                    Some(v) => v,
                    None => {
                        for s in &segs[pos..next] { failed[s.idx] = true; }
                        pos = next;
                        continue;
                    }
                };
                let mut seek_ok = true;
                unsafe {
                    let mut np: i64 = 0;
                    if SetFilePointerEx(handle, file_pos as i64, Some(&mut np), FILE_BEGIN).is_err() {
                        seek_ok = false;
                    }
                }
                let mut cur = 0usize;
                let mut ok = seek_ok;
                while ok && cur < span_bytes {
                    let want = (span_bytes - cur).min(16 * 1024 * 1024);
                    let got = unsafe {
                        let mut n: u32 = 0;
                        if ReadFile(handle, Some(&mut read_buf[cur..cur + want]), Some(&mut n), None).is_err() {
                            0
                        } else {
                            n as usize
                        }
                    };
                    if got == 0 || got > want {
                        ok = false;
                        break;
                    }
                    cur += got;
                }
                if ok {
                    for s in &segs[pos..next] {
                        if failed[s.idx] || s.off >= reqs[s.idx].size {
                            continue;
                        }
                        let Some(seg_bytes) = s.len.checked_mul(bpc).and_then(|v| usize::try_from(v).ok()) else {
                            failed[s.idx] = true;
                            continue;
                        };
                        let share = s
                            .lcn
                            .saturating_sub(start)
                            .checked_mul(bpc)
                            .and_then(|v| usize::try_from(v).ok());
                        let Some(share) = share else {
                            failed[s.idx] = true;
                            continue;
                        };
                        let copy_len = (seg_bytes as u64).min(reqs[s.idx].size - s.off) as usize;
                        let Some(share_end) = share.checked_add(copy_len) else {
                            failed[s.idx] = true;
                            continue;
                        };
                        if share_end > read_buf.len() {
                            failed[s.idx] = true;
                            continue;
                        }
                        if let Some(dst) = work[s.idx].as_mut() {
                            let d0 = s.off as usize;
                            let Some(d1) = d0.checked_add(copy_len) else {
                                failed[s.idx] = true;
                                continue;
                            };
                            if d1 > dst.len() {
                                failed[s.idx] = true;
                                continue;
                            }
                            dst[d0..d1].copy_from_slice(&read_buf[share..share_end]);
                            filled[s.idx] += copy_len as u64;
                        }
                    }
                } else {
                    for s in &segs[pos..next] { failed[s.idx] = true; }
                }
                pos = next;
            }
            for i in 0..reqs.len() {
                if pending[i] && !failed[i] && filled[i] == reqs[i].size {
                    if let Some(buf) = work[i].take() {
                        out[i] = Some(buf);
                        self.mft_raw_reads.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            out
        }

        fn open_data(&self, frn: u64) -> std::result::Result<HANDLE, u32> {
            unsafe {
                let mut desc = FILE_ID_DESCRIPTOR::default();
                desc.dwSize = size_of::<FILE_ID_DESCRIPTOR>() as u32;
                desc.Type = FileIdType;
                desc.Anonymous.FileId = frn as i64;
                // FILE_READ_DATA(0x1) | FILE_READ_ATTRIBUTES(0x80) | READ_CONTROL(0x20000)
                match OpenFileById(
                    self.hint,
                    &desc,
                    0x1 | FILE_READ_ATTRIBUTES.0 | 0x20000,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_SEQUENTIAL_SCAN,
                ) {
                    Ok(h) if !h.is_invalid() => Ok(h),
                    Ok(h) => {
                        let _ = CloseHandle(h);
                        Err(0)
                    }
                    Err(e) => Err(e.code().0 as u32 & 0xffff),
                }
            }
        }

        /// 按 MFT 记录里的连续 run 列表 raw 读整个文件（VCN 从 0 开始，无空洞）。
        /// 与 `read_raw` 的区别：不需要逐文件句柄/retrieval ioctl/verify_samples，
        /// 从卷句柄池租一个独立句柄完成读取（不同线程可并行读，不再被单一 raw 锁串行化）；
        /// 调用方只有在缓存与 USN 水位验证通过时才会进入。
        fn read_raw_runs(&self, runs: &[(u64, u64)], size: u64) -> Option<Vec<u8>> {
            let lease = self.raw.checkout()?;
            let handle = lease.handle();
            let bpc = self.bytes_per_cluster.max(1);
            let total_clusters: u64 = runs
                .iter()
                .try_fold(0u64, |acc, &(_, len)| acc.checked_add(len))?;
            let allocated_bytes = total_clusters.checked_mul(bpc)?;
            if allocated_bytes < size || size == 0 {
                return None;
            }
            // 卷句柄的 ReadFile 要求缓冲区与读取长度按扇区/簇对齐。以前直接读进
            // `Vec<u8>` 且按文件精确字节数读：驻留文件不碰卷句柄（命中率高），
            // 非驻留文件几乎全部回退旧句柄路径。这里按簇向上取整分配 4K 对齐的
            // 临时缓冲区，整 run 读完再截取前 `size` 字节。
            let align = usize::try_from(bpc.max(4096)).ok()?;
            let alloc_len = usize::try_from(allocated_bytes).ok()?;
            let mut tmp = AlignedBuf::zeroed(alloc_len, align)?;
            let buf = tmp.as_mut();
            let mut off = 0usize;
            let mut all_ok = true;
            for &(lcn, len) in runs {
                let run_bytes = match len.checked_mul(bpc) {
                    Some(v) => v as usize,
                    None => {
                        all_ok = false;
                        break;
                    }
                };
                let end = match off.checked_add(run_bytes) {
                    Some(v) if v <= buf.len() => v,
                    _ => {
                        all_ok = false;
                        break;
                    }
                };
                let mut pos = match lcn.checked_mul(bpc) {
                    Some(v) => v,
                    None => {
                        all_ok = false;
                        break;
                    }
                };
                unsafe {
                    let mut np: i64 = 0;
                    if SetFilePointerEx(handle, pos as i64, Some(&mut np), FILE_BEGIN).is_err() {
                        all_ok = false;
                        break;
                    }
                }
                let mut cur = off;
                while cur < end {
                    let want = (end - cur).min(16 * 1024 * 1024);
                    let got = unsafe {
                        let mut n: u32 = 0;
                        if ReadFile(handle, Some(&mut buf[cur..cur + want]), Some(&mut n), None)
                            .is_err()
                        {
                            0
                        } else {
                            n as usize
                        }
                    };
                    if got == 0 || got > want {
                        all_ok = false;
                        break;
                    }
                    cur += got;
                    pos += got as u64;
                }
                if !all_ok {
                    break;
                }
                off = end;
            }
            let result = if all_ok && off >= size as usize {
                Some(buf[..size as usize].to_vec())
            } else {
                None
            };
            result
        }

        fn read_raw(
            &self,
            extents: &[(u64, u64, u64)],
            size: u64,
        ) -> std::result::Result<Vec<u8>, ()> {
            let lease = self.raw.checkout().ok_or(())?;
            let handle = lease.handle();
            let bpc = self.bytes_per_cluster.max(1);
            if size == 0 {
                return Err(());
            }
            let need_clusters = size.div_ceil(bpc);
            let alloc_len = usize::try_from(need_clusters.checked_mul(bpc).ok_or(())?).map_err(|_| ())?;
            let align = usize::try_from(bpc.max(4096)).map_err(|_| ())?;
            let mut tmp = AlignedBuf::zeroed(alloc_len, align).ok_or(())?;
            // 按 LCN 物理簇序读（同文件内乱序 extent 也按盘上先后）。
            let mut order: Vec<&(u64, u64, u64)> = extents.iter().collect();
            order.sort_by_key(|&&(_, lcn, _)| lcn);
            let buf = tmp.as_mut();
            let mut covered = 0u64;
            for &&(vcn, lcn, len) in &order {
                let dst = usize::try_from(vcn.checked_mul(bpc).ok_or(())?).map_err(|_| ())?;
                if dst >= alloc_len {
                    continue;
                }
                let want = usize::try_from(len.checked_mul(bpc).ok_or(())?)
                    .map_err(|_| ())?
                    .min(alloc_len - dst);
                let mut done = 0usize;
                let mut pos = lcn.checked_mul(bpc).ok_or(())?;
                while done < want {
                    let n = (want - done).min(READ_CHUNK);
                    unsafe {
                        let mut np: i64 = 0;
                        if SetFilePointerEx(handle, pos as i64, Some(&mut np), FILE_BEGIN).is_err() {
                            return Err(());
                        }
                        let mut got: u32 = 0;
                        if ReadFile(handle, Some(&mut buf[dst + done..dst + done + n]), Some(&mut got), None)
                            .is_err()
                        {
                            return Err(());
                        }
                        if got == 0 || got as usize > n {
                            return Err(());
                        }
                        done += got as usize;
                        pos += got as u64;
                    }
                }
                covered += (want as u64) / bpc;
            }
            if covered < need_clusters && order.iter().map(|e| e.2).sum::<u64>() < need_clusters {
                return Err(());
            }
            Ok(buf[..size as usize].to_vec())
        }
    }

    /// VDL 覆盖校验：`FSCTL_QUERY_ALLOCATED_RANGES` 返回的有效范围必须覆盖 `[0, size)`。
    fn vdl_covers(h: HANDLE, size: u64) -> bool {
        if size == 0 {
            return true;
        }
        #[repr(C)]
        struct Range {
            off: i64,
            len: i64,
        }
        let input = Range {
            off: 0,
            len: size.min(i64::MAX as u64) as i64,
        };
        let mut out = [Range { off: 0, len: 0 }; 1];
        let mut ret: u32 = 0;
        let r = unsafe {
            DeviceIoControl(
                h,
                FSCTL_QUERY_ALLOCATED_RANGES,
                Some(&input as *const _ as _),
                size_of::<Range>() as u32,
                Some(out.as_mut_ptr() as _),
                (size_of::<Range>() * out.len()) as u32,
                Some(&mut ret),
                None,
            )
        };
        if r.is_err() {
            return false;
        }
        if ret as usize >= size_of::<Range>() {
            out[0].off == 0 && out[0].len as u64 >= size
        } else {
            false
        }
    }

    fn read_via_handle(h: HANDLE, size: u64) -> Option<Vec<u8>> {
        // 复制句柄后包成 std::fs::File 读取（不接管原句柄所有权）。
        unsafe {
            let mut np: i64 = 0;
            SetFilePointerEx(h, 0, Some(&mut np), FILE_BEGIN).ok()?;
        }
        let mut buf = vec![0u8; size as usize];
        let mut off = 0usize;
        while off < buf.len() {
            let mut got: u32 = 0;
            let r = unsafe {
                ReadFile(
                    h,
                    Some(&mut buf[off..]),
                    Some(&mut got),
                    None,
                )
            };
            if r.is_err() || got == 0 {
                return None;
            }
            off += got as usize;
        }
        Some(buf)
    }

    /// 读后字节校验：正常句柄读首 4KB 与尾 4KB，与 bulk 缓冲逐字节比对。
    fn verify_samples(h: HANDLE, buf: &[u8]) -> bool {
        let size = buf.len();
        let n = size.min(4096);
        if n == 0 {
            return size == 0;
        }
        let mut head = vec![0u8; n];
        let mut tail = vec![0u8; n];
        unsafe {
            let mut np: i64 = 0;
            if SetFilePointerEx(h, 0, Some(&mut np), FILE_BEGIN).is_err() {
                return false;
            }
            let mut got: u32 = 0;
            if ReadFile(h, Some(&mut head), Some(&mut got), None).is_err() || got as usize != n {
                return false;
            }
            if SetFilePointerEx(h, (size - n) as i64, Some(&mut np), FILE_BEGIN).is_err() {
                return false;
            }
            let mut got2: u32 = 0;
            if ReadFile(h, Some(&mut tail), Some(&mut got2), None).is_err() || got2 as usize != n {
                return false;
            }
        }
        head[..] == buf[..n] && tail[..] == buf[size - n..]
    }

    fn retrieval_extents(h: HANDLE) -> std::result::Result<Vec<(u64, u64, u64)>, ()> {
        let mut extents: Vec<(u64, u64, u64)> = Vec::new();
        let mut start_vcn: i64 = 0;
        let mut ext_buf = vec![0u8; 256 * 1024];
        loop {
            let input = STARTING_VCN_INPUT_BUFFER {
                StartingVcn: start_vcn,
            };
            let mut returned: u32 = 0;
            let r = unsafe {
                DeviceIoControl(
                    h,
                    FSCTL_GET_RETRIEVAL_POINTERS,
                    Some(&input as *const _ as _),
                    size_of::<STARTING_VCN_INPUT_BUFFER>() as u32,
                    Some(ext_buf.as_mut_ptr() as _),
                    ext_buf.len() as u32,
                    Some(&mut returned),
                    None,
                )
            };
            let more = match &r {
                Ok(_) => false,
                Err(e) => {
                    let code = e.code().0 as u32;
                    if code == 234 || code == 0x8007_00EA {
                        true
                    } else {
                        // 常驻数据 / 不支持：无 extent。
                        return Err(());
                    }
                }
            };
            if (returned as usize) <= 16 {
                break;
            }
            let count = u32::from_le_bytes(ext_buf[0..4].try_into().map_err(|_| ())?) as usize;
            if count == 0 {
                break;
            }
            let mut prev_vcn = start_vcn;
            for i in 0..count {
                let base = 16 + i * 16;
                if base + 16 > returned as usize {
                    break;
                }
                let next_vcn =
                    i64::from_le_bytes(ext_buf[base..base + 8].try_into().map_err(|_| ())?);
                let lcn =
                    i64::from_le_bytes(ext_buf[base + 8..base + 16].try_into().map_err(|_| ())?);
                let len = (next_vcn - prev_vcn).max(0) as u64;
                if lcn >= 0 && len > 0 {
                    extents.push((prev_vcn.max(0) as u64, lcn as u64, len));
                }
                prev_vcn = next_vcn;
                start_vcn = next_vcn;
            }
            if !more {
                break;
            }
        }
        if extents.is_empty() {
            return Err(());
        }
        Ok(extents)
    }
}

#[cfg(not(windows))]
mod imp {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum BulkMode {
        RawVolume,
        FileId,
        Disabled,
    }
    pub enum BulkOutcome {
        Read(Vec<u8>),
        Fallback(&'static str),
    }
    #[derive(Clone, Copy, Debug)]
    pub struct BulkPrefetchReq {
        pub frn: u64,
        pub size: u64,
        pub attrs: u32,
        pub mtime_ft: u64,
        pub max_bytes: u64,
    }
    pub fn check_bulk_safe(
        _attrs: u32,
        _size: u64,
        _mtime_ft: u64,
        _now_ft: u64,
        _max_bytes: u64,
    ) -> std::result::Result<(), &'static str> {
        Err("platform")
    }
    pub struct BulkReader;
    impl BulkReader {
        pub fn open(_root: &str) -> Self {
            BulkReader
        }
        pub fn mode(&self) -> BulkMode {
            BulkMode::Disabled
        }
        pub fn root(&self) -> &str {
            ""
        }
        pub fn usn_watermark(&self) -> Option<u64> {
            None
        }
        pub fn mft_raw_enabled(&self) -> bool {
            false
        }
        pub fn mft_cache_entries(&self) -> usize {
            0
        }
        pub fn mft_raw_reads(&self) -> u64 {
            0
        }
        pub fn mft_raw_fallbacks(&self) -> u64 {
            0
        }
        pub fn prefetch_mft(
            &self,
            reqs: &[BulkPrefetchReq],
            _now_ft: u64,
        ) -> Vec<Option<Vec<u8>>> {
            (0..reqs.len()).map(|_| None).collect()
        }
        pub fn read_file(
            &self,
            _frn: u64,
            _size: u64,
            _attrs: u32,
            _mtime_ft: u64,
            _now_ft: u64,
            _max_bytes: u64,
        ) -> BulkOutcome {
            BulkOutcome::Fallback("platform")
        }
    }
}

pub use imp::{check_bulk_safe, BulkMode, BulkOutcome, BulkPrefetchReq, BulkReader};

/// 取真实 NTFS 文件 FRN（64-bit FileId 低 64 位）；测试与夹具生成用。
#[cfg(windows)]
pub fn file_frn_of_path(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
    let f = std::fs::File::open(path).ok()?;
    let mut bh = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut bh).ok()?;
    }
    Some(((bh.nFileIndexHigh as u64) << 32) | bh.nFileIndexLow as u64)
}

#[cfg(not(windows))]
pub fn file_frn_of_path(_path: &std::path::Path) -> Option<u64> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn safe_gate_rules() {
        let now = 100_000_000_000u64;
        let old = now - 10_000_000_000;
        assert!(check_bulk_safe(0x80, 100, old, now, 1024).is_ok());
        assert_eq!(check_bulk_safe(0x800, 100, old, now, 1024).unwrap_err(), "compressed");
        assert_eq!(check_bulk_safe(0x4000, 100, old, now, 1024).unwrap_err(), "encrypted");
        assert_eq!(check_bulk_safe(0x400, 100, old, now, 1024).unwrap_err(), "reparse");
        assert_eq!(check_bulk_safe(0x200, 100, old, now, 1024).unwrap_err(), "sparse");
        assert_eq!(check_bulk_safe(0x1000, 100, old, now, 1024).unwrap_err(), "offline");
        assert_eq!(check_bulk_safe(0x400000, 100, old, now, 1024).unwrap_err(), "offline");
        assert_eq!(check_bulk_safe(0x80, 0, old, now, 1024).unwrap_err(), "empty");
        assert_eq!(check_bulk_safe(0x80, 2000, old, now, 1024).unwrap_err(), "over_limit");
        // 修改时间 <5 分钟（含未来时间）→ recent
        assert_eq!(check_bulk_safe(0x80, 100, now - 1000, now, 1024).unwrap_err(), "recent");
        assert_eq!(check_bulk_safe(0x80, 100, now + 5000, now, 1024).unwrap_err(), "recent");
        assert_eq!(check_bulk_safe(0x10, 100, old, now, 1024).unwrap_err(), "directory");
    }

    #[test]
    fn mft_cache_env_switches_disable_generation_and_loading() {
        assert!(!mft_data_cache_env_disabled(None, false));
        assert!(!mft_data_cache_env_disabled(Some("1"), false));
        assert!(mft_data_cache_env_disabled(None, true));
        assert!(mft_data_cache_env_disabled(Some("1"), true));
        for off in ["0", "off", "OFF", "false", " False "] {
            assert!(mft_data_cache_env_disabled(Some(off), false), "{off}");
        }
    }

    #[test]
    fn disabled_or_unc_never_reads() {
        let r = BulkReader::open(r"\\server\share");
        assert_eq!(r.mode(), BulkMode::Disabled);
        assert!(matches!(
            r.read_file(1, 100, 0x80, 0, 10_000_000_000, 1024),
            BulkOutcome::Fallback("disabled")
        ));
        let r2 = BulkReader::open("http://example.com/webdav");
        assert_eq!(r2.mode(), BulkMode::Disabled);
    }

    #[test]
    fn local_reader_reads_by_frn_or_falls_back_safely() {
        // 用临时目录所在卷的真实文件测试：能拿到 FRN 时走 FileId/RawVolume，读到的内容必须和原文一致；
        // 拿不到 bulk 则必须是 Fallback（绝不返回错误字节）。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bulk_fixture.txt");
        let body = b"findx bulk reader safety fixture payload\n".repeat(200);
        std::fs::write(&path, &body).unwrap();
        let root = dir.path().to_str().unwrap()[..2].to_string();
        let reader = BulkReader::open(&format!("{root}\\"));
        eprintln!("bulk mode for {root}: {:?}", reader.mode());
        if reader.mode() == BulkMode::Disabled {
            return;
        }
        let frn = match file_frn(&path) {
            Some(f) => f,
            None => return,
        };
        let md = std::fs::metadata(&path).unwrap();
        use std::os::windows::fs::MetadataExt;
        let mtime_ft = md.last_write_time();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 11644473600;
        let now_ft = now * 10_000_000;
        // 刚创建的文件 mtime 在 5 分钟内 → 必须回退 "recent"
        match reader.read_file(frn, md.len(), md.file_attributes(), mtime_ft, now_ft, 1 << 20) {
            BulkOutcome::Fallback("recent") => {}
            other => panic!("recent file must fallback recent, got {:?}", match other { BulkOutcome::Read(b) => format!("Read({})", b.len()), BulkOutcome::Fallback(r) => format!("Fallback({r})") }),
        }
        // 把 now 推到 10 分钟后 → 允许读取，内容必须逐字节一致
        match reader.read_file(frn, md.len(), md.file_attributes(), mtime_ft, now_ft + 600 * 10_000_000, 1 << 20) {
            BulkOutcome::Read(got) => assert_eq!(got, body),
            BulkOutcome::Fallback(r) => panic!("expected bulk read, got fallback {r}"),
        }
        // 超过阈值 → over_limit
        assert!(matches!(
            reader.read_file(frn, md.len(), md.file_attributes(), mtime_ft, now_ft + 600 * 10_000_000, 10),
            BulkOutcome::Fallback("over_limit")
        ));
    }

    #[test]
    fn mft_raw_cache_reads_resident_and_nonresident_without_opening_file() {
        use crate::mft_extents::{encode_mft_data_cache, MftDataRecord};
        use crate::decode_mft_data_cache;
        use std::os::windows::io::IntoRawHandle;
        use windows::Win32::Foundation::HANDLE;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 11644473600;
        let now_ft = now * 10_000_000;
        let old_ft = now_ft - 600 * 10_000_000;

        // 用一个临时普通文件充当“卷”：lc 1 簇 + 3 簇两个不连续 run，中间是空洞。
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake_volume.bin");
        let mut vol = vec![0u8; 4 * 4096];
        let payload: Vec<u8> = (0..6000u32).map(|i| (i % 251) as u8).collect();
        vol[4096..4096 + 4096].copy_from_slice(&payload[..4096]);
        vol[3 * 4096..3 * 4096 + 1904].copy_from_slice(&payload[4096..]);
        std::fs::write(&fake, &vol).unwrap();
        let disk = std::fs::read(&fake).unwrap();
        assert_eq!(disk.len(), vol.len());
        assert_eq!(&disk[12288..12291], &payload[4096..4099]);

        let resident_frn = (7u64 << 48) | 42;
        let resident_body = b"resident raw mft payload".to_vec();
        let nonres_frn = (8u64 << 48) | 77;
        let cache_blob = encode_mft_data_cache(
            &[
                MftDataRecord {
                    file_id: resident_frn,
                    size: resident_body.len() as u64,
                    mtime_ft: old_ft,
                    attrs: 0x80,
                    resident: Some(resident_body.clone()),
                    runs: vec![],
                    reason_code: 0,
                },
                MftDataRecord {
                    file_id: nonres_frn,
                    size: payload.len() as u64,
                    mtime_ft: old_ft,
                    attrs: 0x20,
                    resident: None,
                    runs: vec![(1, 1), (3, 1)],
                    reason_code: 0,
                },
            ],
            4096,
            1,
            2,
        )
        .unwrap();
        let cache = decode_mft_data_cache(&cache_blob).unwrap();
        let f = std::fs::File::open(&fake).unwrap();
        let reader = super::imp::test_reader_with_mft_cache(
            HANDLE(f.into_raw_handle()),
            cache,
            4096,
        );
        assert!(reader.mft_raw_enabled());
        assert_eq!(reader.mft_cache_entries(), 2);
        match reader.read_file(
            resident_frn,
            resident_body.len() as u64,
            0x80,
            old_ft,
            now_ft,
            1 << 20,
        ) {
            BulkOutcome::Read(got) => assert_eq!(got, resident_body),
            other => panic!("resident cache must read, got {}", describe_outcome(&other)),
        }
        match reader.read_file(nonres_frn, payload.len() as u64, 0x20, old_ft, now_ft, 1 << 20) {
            BulkOutcome::Read(got) => {
                if got != payload {
                    let idx = got.iter().zip(payload.iter()).position(|(a, b)| a != b);
                    panic!(
                        "payload mismatch at {:?}: gotlen={} wantlen={} got={:?} want={:?}",
                        idx,
                        got.len(),
                        payload.len(),
                        idx.map(|i| got[i]),
                        idx.map(|i| payload[i])
                    );
                }
            }
            other => panic!("nonresident runs must read, got {}", describe_outcome(&other)),
        }
        assert_eq!(reader.mft_raw_reads(), 2);
        assert_eq!(reader.mft_raw_fallbacks(), 0);
        // 缓存 size 与索引 size 不一致：不能读旧 run，直接回退 size_changed。
        assert!(matches!(
            reader.read_file(nonres_frn, payload.len() as u64 + 1, 0x20, old_ft, now_ft, 1 << 20),
            BulkOutcome::Fallback("size_changed")
        ));
        assert_eq!(reader.mft_raw_fallbacks(), 1);
        // 超出缓存大小/阈值：走安全门回退，绝不越界读。
        assert!(matches!(
            reader.read_file(nonres_frn, payload.len() as u64, 0x20, old_ft, now_ft, 100),
            BulkOutcome::Fallback("over_limit")
        ));
    }

    #[test]
    fn mft_dirty_frn_skips_cache_and_does_not_raw_read() {
        use crate::mft_extents::{encode_mft_data_cache, MftDataRecord};
        use crate::decode_mft_data_cache;
        use std::os::windows::io::IntoRawHandle;
        use windows::Win32::Foundation::HANDLE;
        let now_ft = 133_000_000_000_000_000u64;
        let old_ft = now_ft - 600 * 10_000_000;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake_volume.bin");
        std::fs::write(&fake, vec![0u8; 4096]).unwrap();
        let frn = (9u64 << 48) | 123;
        let blob = encode_mft_data_cache(
            &[MftDataRecord {
                file_id: frn,
                size: 12,
                mtime_ft: old_ft,
                attrs: 0x80,
                resident: Some(b"stale bytes!".to_vec()),
                runs: vec![],
                reason_code: 0,
            }],
            4096,
            1,
            1,
        )
        .unwrap();
        let cache = decode_mft_data_cache(&blob).unwrap();
        let f = std::fs::File::open(&fake).unwrap();
        let mut reader = super::imp::test_reader_with_mft_cache(
            HANDLE(f.into_raw_handle()),
            cache,
            4096,
        );
        reader.mark_mft_dirty(frn);
        match reader.read_file(frn, 12, 0x80, old_ft, now_ft, 1 << 20) {
            BulkOutcome::Fallback(_) => {}
            BulkOutcome::Read(b) => panic!("dirty FRN must not return cached bytes: {b:?}"),
        }
        assert_eq!(reader.mft_raw_reads(), 0);
        assert_eq!(reader.mft_raw_fallbacks(), 1);
    }

    #[test]
    fn mft_prefetch_batch_reads_adjacent_fragmented_and_resident_files() {
        use crate::mft_extents::{encode_mft_data_cache, MftDataRecord};
        use crate::decode_mft_data_cache;
        use std::os::windows::io::IntoRawHandle;
        use windows::Win32::Foundation::HANDLE;
        let now_ft = 133_000_000_000_000_000u64;
        let old_ft = now_ft - 600 * 10_000_000;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake_volume_prefetch.bin");
        let mut vol = vec![0u8; 16 * 4096];
        let make = |seed: u32, len: usize| -> Vec<u8> {
            (0..len)
                .map(|j| ((j as u32 * 31 + seed * 17) % 251) as u8)
                .collect()
        };
        let a = make(1, 6000);
        let b = make(2, 3500);
        let c = make(3, 6000);
        let resident = b"resident prefetch payload".to_vec();
        let put = |vol: &mut [u8], cluster: usize, data: &[u8]| {
            let off = cluster * 4096;
            vol[off..off + data.len()].copy_from_slice(data);
        };
        put(&mut vol, 1, &a[..4096]);
        put(&mut vol, 2, &a[4096..]);
        put(&mut vol, 4, &b);
        put(&mut vol, 7, &c[..4096]);
        put(&mut vol, 9, &c[4096..]);
        std::fs::write(&fake, &vol).unwrap();

        let fa = (10u64 << 48) | 1;
        let fb = (11u64 << 48) | 2;
        let fc = (12u64 << 48) | 3;
        let fd = (13u64 << 48) | 4;
        let blob = encode_mft_data_cache(
            &[
                MftDataRecord {
                    file_id: fa,
                    size: a.len() as u64,
                    mtime_ft: old_ft,
                    attrs: 0x20,
                    resident: None,
                    runs: vec![(1, 2)],
                    reason_code: 0,
                },
                MftDataRecord {
                    file_id: fb,
                    size: b.len() as u64,
                    mtime_ft: old_ft,
                    attrs: 0x20,
                    resident: None,
                    runs: vec![(4, 1)],
                    reason_code: 0,
                },
                MftDataRecord {
                    file_id: fc,
                    size: c.len() as u64,
                    mtime_ft: old_ft,
                    attrs: 0x20,
                    resident: None,
                    runs: vec![(7, 1), (9, 1)],
                    reason_code: 0,
                },
                MftDataRecord {
                    file_id: fd,
                    size: resident.len() as u64,
                    mtime_ft: old_ft,
                    attrs: 0x80,
                    resident: Some(resident.clone()),
                    runs: vec![],
                    reason_code: 0,
                },
            ],
            4096,
            1,
            2,
        )
        .unwrap();
        let cache = decode_mft_data_cache(&blob).unwrap();
        let f = std::fs::File::open(&fake).unwrap();
        let reader = super::imp::test_reader_with_mft_cache(HANDLE(f.into_raw_handle()), cache, 4096);
        let req = |frn: u64, size: u64, attrs: u32| super::imp::BulkPrefetchReq {
            frn,
            size,
            attrs,
            mtime_ft: old_ft,
            max_bytes: 1 << 20,
        };
        let reqs = [
            req(fc, c.len() as u64, 0x20),
            req(fd, resident.len() as u64, 0x80),
            req(fb, b.len() as u64 + 1, 0x20),
            req(fa, a.len() as u64, 0x20),
            req(fb, b.len() as u64, 0x20),
        ];
        let got = reader.prefetch_mft(&reqs, now_ft);
        assert_eq!(got.len(), 5);
        assert_eq!(got[0].as_deref(), Some(c.as_slice()));
        assert_eq!(got[1].as_deref(), Some(resident.as_slice()));
        assert!(got[2].is_none(), "size mismatch must fallback");
        assert_eq!(got[3].as_deref(), Some(a.as_slice()));
        assert_eq!(got[4].as_deref(), Some(b.as_slice()));
        assert_eq!(reader.mft_raw_reads(), 4);
        // 超出 max_bytes 的安全门不预取。
        let over = [super::imp::BulkPrefetchReq {
            max_bytes: 100,
            ..req(fb, b.len() as u64, 0x20)
        }];
        assert!(reader.prefetch_mft(&over, now_ft)[0].is_none());
        assert_eq!(reader.mft_raw_reads(), 4);
    }

    struct ConcurrentFixture {
        _dir: tempfile::TempDir,
        path: std::path::PathBuf,
        docs: Vec<(u64, Vec<u8>)>,
        cache: crate::mft_extents::MftDataCache,
        old_ft: u64,
        now_ft: u64,
    }

    fn concurrent_fixture(count: usize) -> ConcurrentFixture {
        use crate::mft_extents::{encode_mft_data_cache, MftDataRecord};
        use crate::decode_mft_data_cache;
        let now_ft = 133_000_000_000_000_000u64;
        let old_ft = now_ft - 600 * 10_000_000;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fake_volume_pool.bin");
        // count 个文件，每个占两个不连续 run（首 1 簇 + 后续 2 簇），数据跨 run 写入。
        let mut vol = vec![0u8; (4 + count * 5 + 4) * 4096];
        let mut docs = Vec::with_capacity(count);
        let mut records = Vec::with_capacity(count);
        for i in 0..count {
            let cap = 3 * 4096usize;
            let len = (cap - 300).min(1800 + (i * 733) % (cap - 1900));
            let payload: Vec<u8> = (0..len)
                .map(|j| ((i * 37 + j * 13 + (j >> 8) * 7) % 251) as u8)
                .collect();
            let start = 1 + i * 5;
            let first = payload.len().min(4096);
            let off1 = start * 4096;
            vol[off1..off1 + first].copy_from_slice(&payload[..first]);
            let off2 = (start + 2) * 4096;
            vol[off2..off2 + payload.len() - first].copy_from_slice(&payload[first..]);
            let frn = ((10u64 + i as u64) << 48) | (i as u64 + 1);
            docs.push((frn, payload.clone()));
            records.push(MftDataRecord {
                file_id: frn,
                size: payload.len() as u64,
                mtime_ft: old_ft,
                attrs: 0x20,
                resident: None,
                runs: vec![(start as u64, 1), (start as u64 + 2, 2)],
                reason_code: 0,
            });
        }
        std::fs::write(&path, &vol).unwrap();
        let blob = encode_mft_data_cache(&records, 4096, 1, 2).unwrap();
        let cache = decode_mft_data_cache(&blob).unwrap();
        ConcurrentFixture {
            _dir: dir,
            path,
            docs,
            cache,
            old_ft,
            now_ft,
        }
    }

    #[test]
    fn mft_raw_pool_serves_concurrent_reads_without_corruption() {
        use std::sync::{Arc, Barrier};
        let fx = concurrent_fixture(12);
        // 池初始为空：8 个线程并发读时按卷路径各自新开独立句柄，归还后复用到空闲池；
        // 每个句柄同一时刻只被一个线程持有，若并发写同一文件指针会互相踩踏。
        let path = fx.path.to_string_lossy().into_owned();
        let reader = Arc::new(super::imp::test_reader_with_mft_cache_path(
            &path, fx.cache, 4096,
        ));
        assert!(reader.mft_raw_enabled());
        let barrier = Arc::new(Barrier::new(8));
        let mut joins = Vec::new();
        for t in 0..8usize {
            let r = Arc::clone(&reader);
            let b = Arc::clone(&barrier);
            let docs = fx.docs.clone();
            let old_ft = fx.old_ft;
            let now_ft = fx.now_ft;
            joins.push(std::thread::spawn(move || {
                b.wait();
                for round in 0..20 {
                    let idx = (round * 8 + t) % docs.len();
                    let (frn, want) = &docs[idx];
                    match r.read_file(*frn, want.len() as u64, 0x20, old_ft, now_ft, 1 << 20) {
                        BulkOutcome::Read(got) if got == *want => {}
                        BulkOutcome::Read(got) => panic!(
                            "thread {t} round {round} doc {idx}: bytes mismatch len {} vs {}",
                            got.len(),
                            want.len()
                        ),
                        other => panic!(
                            "thread {t} round {round} doc {idx}: {}",
                            describe_outcome(&other)
                        ),
                    }
                }
            }));
        }
        for j in joins {
            j.join().unwrap();
        }
        assert_eq!(reader.mft_raw_reads(), 8 * 20);
        assert_eq!(reader.mft_raw_fallbacks(), 0);
    }

    #[test]
    fn mft_raw_pool_opens_handle_on_demand_and_reuses_it() {
        let fx = concurrent_fixture(4);
        let path = fx.path.to_string_lossy().into_owned();
        let reader = super::imp::test_reader_with_mft_cache_path(&path, fx.cache, 4096);
        // 池初始为空：首次读取按路径新开句柄，归还后第二次读取复用空闲句柄。
        for (frn, want) in fx.docs.iter().take(4) {
            match reader.read_file(*frn, want.len() as u64, 0x20, fx.old_ft, fx.now_ft, 1 << 20) {
                BulkOutcome::Read(got) => assert_eq!(&got, want),
                other => panic!("on-demand pool read failed: {}", describe_outcome(&other)),
            }
        }
        assert_eq!(reader.mft_raw_reads(), 4);
        assert_eq!(reader.mft_raw_fallbacks(), 0);
    }

    fn describe_outcome(o: &BulkOutcome) -> String {
        match o {
            BulkOutcome::Read(b) => format!("Read({})", b.len()),
            BulkOutcome::Fallback(r) => format!("Fallback({r})"),
        }
    }

    fn file_frn(path: &std::path::Path) -> Option<u64> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::GetFileInformationByHandleEx;
        use windows::Win32::Storage::FileSystem::FileIdInfo;
        #[repr(C)]
        struct FileIdInfoBuf {
            volume_serial: u64,
            file_id: [u8; 16],
        }
        let f = std::fs::File::open(path).ok()?;
        let mut buf = FileIdInfoBuf { volume_serial: 0, file_id: [0; 16] };
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(f.as_raw_handle()),
                FileIdInfo,
                &mut buf as *mut _ as _,
                size_of::<FileIdInfoBuf>() as u32,
            )
            .ok()?;
        }
        Some(u64::from_le_bytes(buf.file_id[..8].try_into().ok()?))
    }
}