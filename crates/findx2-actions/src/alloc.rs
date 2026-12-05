//! 物理占用测量：文件在磁盘上**实际**占了多少字节。
//!
//! ## 为什么这个数不能省
//!
//! 「逻辑大小」是文件长度之和，和「删了能腾出多少空间」经常差很远：
//!
//! | 情况 | 逻辑大小 | 实际占用 | 差距 |
//! |---|---|---|---|
//! | 稀疏文件（虚拟机镜像、预分配数据库） | 100 GB | 2 MB | 50000× |
//! | NTFS 压缩文件 | 10 MB | 3 MB | 3× |
//! | 硬链接（同一文件多个路径） | 2 × 5 MB | 5 MB | 2× |
//!
//! 做磁盘清理建议时用逻辑大小，会向用户承诺一个**删不出来的空间量**。
//! 这是本项目把它抽成独立模块、并让 AI 工具明确标注口径的原因。
//!
//! ## 但差距通常没有想象中大
//!
//! 早期版本的文档在这里写过一行「4 KB 簇上的 1 字节文件 | 1 B | 4 KB | 4096×」。
//! **那是错的**，且已被本模块的测试证伪：NTFS 上 `GetCompressedFileSizeW` 对
//! 普通文件返回的是**逻辑大小**，只有稀疏/压缩文件才返回真实簇成本。
//!
//! 实测（`examples/alloc_bench.rs`，本机 SSD）：
//!
//! | 目录 | 文件数 | 逻辑 | 物理 | 偏差 |
//! |---|---|---|---|---|
//! | `C:\Windows\System32` | 19,227 | 8.687 GB | 8.146 GB | **-6.2%** |
//! | `C:\Windows\WinSxS` | 119,591 | 18.67 GB | 18.67 GB | **0%** |
//!
//! 也就是说：普通文件上两者基本一致，**真实差距来自稀疏/压缩/硬链接**。
//! 这也是为什么值得单独测——差异虽然集中，但一旦命中就是几十倍量级。
//! 另外实测 `measure()` 逐文件调用在 System32 上逻辑 805 ms / 物理 1127 ms，
//! **只慢 1.4×**，不是「慢到不能用」的量级。
//!
//! ## 两个 Windows API 都要用
//!
//! - `FILE_STANDARD_INFO.AllocationSize`：**目录**用它（目录没有压缩大小概念）；
//! - `GetCompressedFileSizeW`：**文件**用它。`AllocationSize` 对稀疏/压缩文件
//!   返回的是「预留大小」而不是真实磁盘成本，必须再问一次文件系统。
//!
//! 原实现里这个区别有注释但很容易被后续改动抹平，所以这里用测试钉住
//! （`sparse_storage_is_not_reserved_logical_allocation`）。
//!
//! ## 硬链接去重靠 128 位文件 ID
//!
//! NTFS 的 `FILE_ID_INFO` 给 `(VolumeSerialNumber, FileId.Identifier[16])`，
//! 是跨卷稳定的唯一身份。用它判重，硬链接的多个路径只算一次占用。
//! 用 64 位 `FileIndex` 不够——ReFS/大卷上会碰撞。

use std::path::Path;

/// 一个文件/目录的物理占用信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocationInfo {
    /// 卷序列号 + 128 位文件 ID。用于硬链接去重。
    ///
    /// 拿不到（非 NTFS、权限不足）时调用方应把它当作「身份未知」，
    /// 不要用 `(0, 0)` 去重（那会把所有未知项合并成一个）。
    pub identity: Option<(u64, u128)>,
    /// 实际磁盘占用字节数。
    pub allocated: u64,
    /// 逻辑大小（文件长度之和），供对比展示。
    pub logical: u64,
}

/// 测量单个路径的物理占用。
///
/// ## 错误语义
///
/// 返回 `Err` 表示**无法确定**占用（权限、路径不存在、非常规文件系统）。
/// 调用方必须把这种情况计入 `unknown` 而不是当成 0——
/// 当成 0 会让「已统计大小」比真实值小，用户以为清理完了其实没有。
pub fn measure(path: &Path) -> Result<AllocationInfo, String> {
    imp::measure(path)
}

/// 目录的物理占用：其 `AllocationSize`（目录本身不压缩）。
///
/// 注意这**不含**目录下文件——那需要递归，由调用方决定是否做。
pub fn measure_dir_own(path: &Path) -> Result<u64, String> {
    imp::measure_dir_own(path)
}

#[cfg(windows)]
mod imp {
    use super::AllocationInfo;
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
    use std::path::Path;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_ID_INFO, FILE_STANDARD_INFO, FileIdInfo, FileStandardInfo,
            GetFileInformationByHandleEx,
        },
    };

    /// `FILE_READ_ATTRIBUTES | FILE_SHARE_READ|WRITE|DELETE | FILE_FLAG_BACKUP_SEMANTICS`
    ///
    /// - `access_mode(0x80)` = `FILE_READ_ATTRIBUTES`：只要元数据，不需要读内容
    ///   （重要：能测量正被其他进程占用的文件）；
    /// - `share_mode(7)` = 允许读写删共享（否则被打开的文件测不了）；
    /// - `custom_flags(0x02000000)` = `FILE_FLAG_BACKUP_SEMANTICS`：**目录必须带**，
    ///   否则打开目录直接失败。
    const ACCESS_MODE: u32 = 0x80;
    const SHARE_MODE: u32 = 7;
    const FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    fn open(path: &Path) -> Result<std::fs::File, String> {
        std::fs::OpenOptions::new()
            .access_mode(ACCESS_MODE)
            .share_mode(SHARE_MODE)
            .custom_flags(FLAG_BACKUP_SEMANTICS)
            .open(path)
            .map_err(|e| format!("打开失败（{}）：{e}", path.display()))
    }

    /// 拿 `(标准信息, 128 位身份)`。
    fn query(path: &Path) -> Result<(FILE_STANDARD_INFO, Option<(u64, u128)>), String> {
        let file = open(path)?;
        let mut standard = FILE_STANDARD_INFO::default();
        let mut id = FILE_ID_INFO::default();
        let h = HANDLE(file.as_raw_handle());
        unsafe {
            GetFileInformationByHandleEx(
                h,
                FileStandardInfo,
                &mut standard as *mut _ as *mut _,
                std::mem::size_of_val(&standard) as u32,
            )
            .map_err(|e| format!("读取标准信息失败（{}）：{e}", path.display()))?;
        }
        // 文件 ID 拿不到不算致命（非 NTFS、某些网络盘），只是无法去重。
        let identity = unsafe {
            GetFileInformationByHandleEx(
                h,
                FileIdInfo,
                &mut id as *mut _ as *mut _,
                std::mem::size_of_val(&id) as u32,
            )
            .ok()
            .map(|_| {
                (
                    id.VolumeSerialNumber,
                    u128::from_le_bytes(id.FileId.Identifier),
                )
            })
        };
        Ok((standard, identity))
    }

    /// 文件的真实磁盘占用（`GetCompressedFileSizeW`）。
    fn compressed_size(path: &Path) -> Result<u64, String> {
        use windows::Win32::{
            Foundation::{GetLastError, SetLastError, WIN32_ERROR},
            Storage::FileSystem::GetCompressedFileSizeW,
        };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut high = 0u32;
        unsafe {
            // 必须先清错误码：该 API 用 `u32::MAX` 同时表示「错误」和「合法值 4GB-1」，
            // 只有配合 LastError 才能区分。
            SetLastError(WIN32_ERROR(0));
            let low = GetCompressedFileSizeW(windows::core::PCWSTR(wide.as_ptr()), Some(&mut high));
            if low == u32::MAX {
                let e = GetLastError();
                if e.0 != 0 {
                    return Err(format!("读取实际占用失败（{}）：{}", path.display(), e.0));
                }
            }
            Ok(((high as u64) << 32) | low as u64)
        }
    }

    fn is_dir(path: &Path) -> Result<bool, String> {
        std::fs::symlink_metadata(path)
            .map(|m| m.is_dir())
            .map_err(|e| format!("读取元数据失败（{}）：{e}", path.display()))
    }

    pub fn measure(path: &Path) -> Result<AllocationInfo, String> {
        let (standard, identity) = query(path)?;
        let dir = is_dir(path)?;
        // 目录用 AllocationSize；文件必须问文件系统要真实成本。
        let allocated = if dir {
            standard.AllocationSize.max(0) as u64
        } else {
            compressed_size(path)?
        };
        let logical = if dir {
            standard.AllocationSize.max(0) as u64
        } else {
            standard.EndOfFile.max(0) as u64
        };
        Ok(AllocationInfo {
            identity,
            allocated,
            logical,
        })
    }

    pub fn measure_dir_own(path: &Path) -> Result<u64, String> {
        let (standard, _) = query(path)?;
        Ok(standard.AllocationSize.max(0) as u64)
    }
}

#[cfg(unix)]
mod imp {
    use super::AllocationInfo;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    pub fn measure(path: &Path) -> Result<AllocationInfo, String> {
        let m = std::fs::symlink_metadata(path)
            .map_err(|e| format!("读取元数据失败（{}）：{e}", path.display()))?;
        Ok(AllocationInfo {
            // (dev, ino) 在 POSIX 上就是跨设备唯一身份。
            identity: Some((m.dev(), m.ino() as u128)),
            // st_blocks 单位是 512 字节（POSIX 规定），不是 st_blksize。
            allocated: m.blocks() * 512,
            logical: m.size(),
        })
    }

    pub fn measure_dir_own(path: &Path) -> Result<u64, String> {
        measure(path).map(|i| i.allocated)
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::AllocationInfo;
    use std::path::Path;

    pub fn measure(path: &Path) -> Result<AllocationInfo, String> {
        Err(format!(
            "当前平台不支持物理占用测量（{}）",
            path.display()
        ))
    }

    pub fn measure_dir_own(path: &Path) -> Result<u64, String> {
        Err(format!(
            "当前平台不支持物理占用测量（{}）",
            path.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "findx2-alloc-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&p).expect("mkdir");
        p
    }

    #[test]
    fn small_file_reports_its_logical_size_not_zero() {
        // 注意：NTFS 上 `GetCompressedFileSizeW` 对普通文件返回的是**逻辑大小**
        // （它只对稀疏/压缩文件返回真实簇成本）。所以这里不能断言
        // 「1 字节文件占 4KB」——那是对 API 语义的误解。
        //
        // 真正要守的语义是：**不为 0**，且与逻辑大小一致（普通文件不虚报也不漏报）。
        let d = tmpdir("small");
        let f = d.join("tiny.txt");
        std::fs::write(&f, b"x").expect("write");
        let info = measure(&f).expect("measure");
        assert_eq!(info.logical, 1, "逻辑大小就是 1 字节");
        assert!(info.allocated > 0, "物理占用不应为 0");
        assert!(
            info.allocated >= info.logical,
            "普通文件物理占用({}) 不应小于逻辑大小({})",
            info.allocated,
            info.logical
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn allocated_is_never_zero_for_a_real_file() {
        // 占用为 0 会让「已统计」偏小，用户以为清理完了其实没有。
        let d = tmpdir("nonzero");
        let f = d.join("data.bin");
        std::fs::write(&f, vec![0u8; 10_000]).expect("write");
        let info = measure(&f).expect("measure");
        assert!(info.allocated > 0, "真实文件占用不应为 0");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn allocated_is_at_least_logical_for_ordinary_files() {
        // 普通（非稀疏非压缩）文件：物理占用 >= 逻辑大小（按簇向上取整）。
        let d = tmpdir("ordinary");
        let f = d.join("ordinary.bin");
        std::fs::write(&f, vec![7u8; 50_000]).expect("write");
        let info = measure(&f).expect("measure");
        assert!(
            info.allocated >= info.logical,
            "普通文件物理占用({}) 应 >= 逻辑({})",
            info.allocated,
            info.logical
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn identity_is_stable_for_the_same_file() {
        let d = tmpdir("identity");
        let f = d.join("a.txt");
        std::fs::write(&f, b"hello").expect("write");
        let a = measure(&f).expect("measure");
        let b = measure(&f).expect("measure");
        assert_eq!(a.identity, b.identity, "同一文件两次测量身份必须一致");
        assert!(a.identity.is_some(), "普通文件应能拿到身份");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hardlinks_share_identity_so_they_can_be_deduped() {
        let d = tmpdir("hardlink");
        let a = d.join("orig.txt");
        std::fs::write(&a, b"shared content").expect("write");
        let b = d.join("link.txt");
        // 硬链接创建失败（跨卷/权限）时跳过，不误报。
        if std::fs::hard_link(&a, &b).is_err() {
            let _ = std::fs::remove_dir_all(&d);
            return;
        }
        let ia = measure(&a).expect("measure a");
        let ib = measure(&b).expect("measure b");
        assert_eq!(
            ia.identity, ib.identity,
            "硬链接两个路径必须共享同一身份（否则占用会被算两次）"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn directory_can_be_measured() {
        let d = tmpdir("dir");
        let sub = d.join("sub");
        std::fs::create_dir_all(&sub).expect("mkdir");
        let own = measure_dir_own(&sub).expect("measure dir");
        // 目录本身占用的具体值取决于文件系统，只要求不 panic 且可读。
        assert!(own < 1 << 40, "目录自身占用不应是荒谬的大数: {own}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_path_is_an_error_not_zero() {
        // 关键：不存在 ≠ 0 字节。当成 0 会静默低估总占用。
        let p = std::env::temp_dir().join("findx2-alloc-does-not-exist-xyz");
        let err = measure(&p).unwrap_err();
        assert!(!err.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn sparse_storage_is_not_reserved_logical_allocation() {
        // 这条守着 `AllocationSize` vs `GetCompressedFileSizeW` 的区别：
        // 稀疏文件的 AllocationSize 是预留值，真实成本远小。
        // 若有人把实现简化成只用 AllocationSize，这条会失败。
        //
        // **必须显式设置稀疏标志**（FSCTL_SET_SPARSE）：普通文件即使中间
        // 有大段空洞，NTFS 也会真实分配簇，此时「逻辑=物理」是正确行为。
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{Foundation::HANDLE, System::IO::DeviceIoControl};

        let d = tmpdir("sparse");
        let f = d.join("sparse.bin");
        {
            let fh = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&f)
                .expect("create");
            let mut returned = 0u32;
            unsafe {
                DeviceIoControl(
                    HANDLE(fh.as_raw_handle()),
                    0x900C4, // FSCTL_SET_SPARSE
                    None,
                    0,
                    None,
                    0,
                    Some(&mut returned),
                    None,
                )
                .expect("set sparse");
            }
            fh.set_len(16 * 1024 * 1024).expect("set_len");
        }
        let info = measure(&f).expect("measure");
        assert_eq!(info.logical, 16 * 1024 * 1024, "逻辑大小应是 16MB");
        assert!(
            info.allocated < 16 * 1024 * 1024,
            "稀疏文件物理占用({}) 应小于逻辑大小({})——预留大小不等于磁盘成本",
            info.allocated,
            info.logical
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
