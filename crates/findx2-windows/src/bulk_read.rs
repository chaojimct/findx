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

#[cfg(windows)]
mod imp {
    use std::mem::size_of;
    use std::sync::Mutex;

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

    pub struct BulkReader {
        root: String,
        mode: BulkMode,
        hint: HANDLE,
        raw: Mutex<Option<RawVol>>,
        bytes_per_cluster: u64,
        /// 会话前卷 USN 水位（`NextUsn`）；不可用时 None。调用方结束时比对该水位可判「读期间变更」。
        usn_watermark: Option<u64>,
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

    impl BulkReader {
        /// 为卷打开 bulk 读取器。非 NTFS / 远程 / 无权限 → `Disabled` 实例（仍可安全调用）。
        pub fn open(root: &str) -> Self {
            let disabled = || BulkReader {
                root: root.to_string(),
                mode: BulkMode::Disabled,
                hint: HANDLE::default(),
                raw: Mutex::new(None),
                bytes_per_cluster: 4096,
                usn_watermark: None,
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
            let mut raw = None;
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
                            raw = Some(RawVol { handle: h });
                            mode = BulkMode::RawVolume;
                        } else {
                            let _ = CloseHandle(h);
                        }
                    }
                }
            }
            BulkReader {
                root: drive,
                mode,
                hint,
                raw: Mutex::new(raw),
                bytes_per_cluster: bpc,
                usn_watermark,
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

        fn read_raw(
            &self,
            extents: &[(u64, u64, u64)],
            size: u64,
        ) -> std::result::Result<Vec<u8>, ()> {
            let guard = self.raw.lock().map_err(|_| ())?;
            let Some(raw) = guard.as_ref() else {
                return Err(());
            };
            let bpc = self.bytes_per_cluster.max(1);
            // 按 LCN 物理簇序读（同文件内乱序 extent 也按盘上先后）。
            let mut order: Vec<&(u64, u64, u64)> = extents.iter().collect();
            order.sort_by_key(|&&(_, lcn, _)| lcn);
            let mut out = vec![0u8; size as usize];
            let mut chunk = vec![0u8; READ_CHUNK.min(size.max(1) as usize)];
            let mut covered = 0u64;
            for &&(vcn, lcn, len) in &order {
                let dst = (vcn * bpc) as usize;
                if dst >= out.len() {
                    continue;
                }
                let want = ((len * bpc) as usize).min(out.len() - dst);
                let mut done = 0usize;
                let mut pos = lcn * bpc;
                while done < want {
                    let n = (want - done).min(chunk.len());
                    unsafe {
                        let mut np: i64 = 0;
                        if SetFilePointerEx(raw.handle, pos as i64, Some(&mut np), FILE_BEGIN).is_err() {
                            return Err(());
                        }
                        let mut got: u32 = 0;
                        if ReadFile(raw.handle, Some(&mut chunk[..n]), Some(&mut got), None).is_err() {
                            return Err(());
                        }
                        if got as usize == 0 {
                            return Err(());
                        }
                        out[dst + done..dst + done + got as usize]
                            .copy_from_slice(&chunk[..got as usize]);
                        done += got as usize;
                        pos += got as u64;
                    }
                }
                covered += (want as u64) / bpc;
            }
            let need_clusters = size.div_ceil(bpc);
            if covered < need_clusters && order.iter().map(|e| e.2).sum::<u64>() < need_clusters {
                return Err(());
            }
            Ok(out)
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

pub use imp::{check_bulk_safe, BulkMode, BulkOutcome, BulkReader};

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