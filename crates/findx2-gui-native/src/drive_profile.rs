//! 盘型探测：决定目录列举是否走慢盘/网络盘流式路径。
//!
//! SSD 上全量列举通常几十到一百多毫秒，保持一次性发布；机械盘/移动盘/网络盘
//! 在冷缓存或高延迟下可能几秒到十几秒，需要流式分批让首批结果尽快可见。
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveKind {
    Ssd,
    Hdd,
    Removable,
    Network,
    Unknown,
}

impl DriveKind {
    /// 是否按慢盘处理：HDD、移动盘、网络盘走流式；SSD/未知不改变现有行为。
    pub fn prefers_streaming(self) -> bool {
        matches!(self, DriveKind::Hdd | DriveKind::Removable | DriveKind::Network)
    }

    pub fn label(self) -> &'static str {
        match self {
            DriveKind::Ssd => "ssd",
            DriveKind::Hdd => "hdd",
            DriveKind::Removable => "removable",
            DriveKind::Network => "network",
            DriveKind::Unknown => "unknown",
        }
    }
}

/// 从用户/规范化路径判断网络位置：`\\server\share`、`//server/share`、`\\?\UNC\...`。
pub fn is_network_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let text = text.as_ref();
    if text.starts_with(r"\\?\UNC\") || text.starts_with(r"//?/UNC/") {
        return true;
    }
    if text.starts_with(r"\\") && !text.starts_with(r"\\?\") {
        return true;
    }
    text.starts_with("//") && !text.starts_with("//?/")
}

/// WSL 的 UNC 路径（`\\wsl.localhost\<发行版>` / `\\wsl$\<发行版>`）。
/// 盘型上按网络路径走流式列举，但不做 2s 网络探针：发行版冷启动可能超过
/// 2 秒，探针会误杀首次访问；`read_dir` 自身会等待 WSL 拉起。
pub fn is_wsl_unc_path(path: &Path) -> bool {
    let text = path.to_string_lossy().replace('/', "\\");
    let lower = text.to_lowercase();
    let normalized = if let Some(rest) = lower.strip_prefix("\\\\?\\unc\\") {
        format!("\\\\{rest}")
    } else {
        lower
    };
    normalized.starts_with("\\\\wsl.localhost\\") || normalized.starts_with("\\\\wsl$\\")
}

/// 从路径提取盘符根（`D:\`）；支持 `\\?\D:\...` 规范化前缀。
fn drive_letter_root(path: &Path) -> Option<(char, String)> {
    let text = path.to_string_lossy();
    let bytes = text.as_bytes();
    let offset = if text.starts_with(r"\\?\") { 4 } else { 0 };
    if bytes.len() >= offset + 2
        && bytes[offset].is_ascii_alphabetic()
        && bytes[offset + 1] == b':'
    {
        let letter = bytes[offset].to_ascii_uppercase() as char;
        return Some((letter, format!("{letter}:\\")));
    }
    None
}

fn classify_drive_type(drive_type: u32, seek_penalty: Option<bool>) -> DriveKind {
    match drive_type {
        // DRIVE_REMOVABLE
        2 => DriveKind::Removable,
        // DRIVE_FIXED
        3 => match seek_penalty {
            Some(true) => DriveKind::Hdd,
            Some(false) => DriveKind::Ssd,
            None => DriveKind::Unknown,
        },
        // DRIVE_REMOTE
        4 => DriveKind::Network,
        // DRIVE_CDROM / DRIVE_RAMDISK 等不按慢盘处理
        _ => DriveKind::Unknown,
    }
}

/// 探测路径所在盘的盘型。只做一次轻量 Win32 查询，可在 UI 线程调用
/// （失败/非 Windows 返回 `Unknown`，不会阻塞）。
pub fn listing_profile(path: &Path) -> DriveKind {
    if is_network_path(path) {
        return DriveKind::Network;
    }
    #[cfg(windows)]
    {
        let Some((letter, root)) = drive_letter_root(path) else {
            return DriveKind::Unknown;
        };
        let drive_type = win::drive_type(&root);
        let seek = if drive_type == 3 {
            win::seek_penalty(letter)
        } else {
            None
        };
        classify_drive_type(drive_type, seek)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        DriveKind::Unknown
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW,
        OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::core::PCWSTR;

    pub fn drive_type(root: &str) -> u32 {
        let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) }
    }

    #[repr(C)]
    struct StoragePropertyQuery {
        property_id: u32,
        query_type: u32,
        additional: [u8; 1],
    }

    #[repr(C)]
    #[derive(Default)]
    struct SeekPenaltyDescriptor {
        version: u32,
        size: u32,
        incurs_seek_penalty: u8,
        _pad: [u8; 3],
    }

    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
    const STORAGE_DEVICE_SEEK_PENALTY_PROPERTY: u32 = 7;
    const PROPERTY_STANDARD_QUERY: u32 = 0;

    /// `IOCTL_STORAGE_QUERY_PROPERTY(StorageDeviceSeekPenaltyProperty)`:
    /// `Some(true)` = 机械盘，`Some(false)` = SSD/no seek penalty，失败 = None。
    pub fn seek_penalty(drive_letter: char) -> Option<bool> {
        let device = format!("\\\\.\\{drive_letter}:");
        let wide: Vec<u16> = device.encode_utf16().chain(std::iter::once(0)).collect();
        let handle: HANDLE = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }
        .ok()?;
        let query = StoragePropertyQuery {
            property_id: STORAGE_DEVICE_SEEK_PENALTY_PROPERTY,
            query_type: PROPERTY_STANDARD_QUERY,
            additional: [0],
        };
        let mut out = SeekPenaltyDescriptor::default();
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                Some(&query as *const _ as *const c_void),
                std::mem::size_of::<StoragePropertyQuery>() as u32,
                Some(&mut out as *mut _ as *mut c_void),
                std::mem::size_of::<SeekPenaltyDescriptor>() as u32,
                Some(&mut returned),
                None,
            )
        }
        .is_ok();
        let _ = unsafe { CloseHandle(handle) };
        if ok && returned >= 9 {
            Some(out.incurs_seek_penalty != 0)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_drive_types_and_seek_penalty() {
        assert_eq!(classify_drive_type(3, Some(true)), DriveKind::Hdd);
        assert_eq!(classify_drive_type(3, Some(false)), DriveKind::Ssd);
        assert_eq!(classify_drive_type(3, None), DriveKind::Unknown);
        assert_eq!(classify_drive_type(2, None), DriveKind::Removable);
        assert_eq!(classify_drive_type(4, None), DriveKind::Network);
        assert_eq!(classify_drive_type(5, None), DriveKind::Unknown);
        assert!(DriveKind::Hdd.prefers_streaming());
        assert!(DriveKind::Removable.prefers_streaming());
        assert!(DriveKind::Network.prefers_streaming());
        assert!(!DriveKind::Ssd.prefers_streaming());
        assert!(!DriveKind::Unknown.prefers_streaming());
    }

    #[test]
    fn recognizes_network_paths_and_drive_roots() {
        assert!(is_network_path(Path::new(r"\\server\share\dir")));
        assert!(is_network_path(Path::new(r"\\?\UNC\server\share")));
        assert!(!is_network_path(Path::new(r"\\?\C:\Users")));
        assert!(!is_network_path(Path::new(r"C:\Users")));
        assert!(is_wsl_unc_path(Path::new(r"\\wsl.localhost\Ubuntu")));
        assert!(is_wsl_unc_path(Path::new(r"\\wsl$\Ubuntu\home")));
        assert!(is_wsl_unc_path(Path::new(r"\\?\UNC\wsl.localhost\Ubuntu")));
        assert!(!is_wsl_unc_path(Path::new(r"\\server\share")));
        assert_eq!(drive_letter_root(Path::new(r"D:\build")).map(|x| x.0), Some('D'));
        assert_eq!(
            drive_letter_root(Path::new(r"\\?\d:\build")).map(|x| x.0),
            Some('D')
        );
        assert!(drive_letter_root(Path::new(r"\\server\share")).is_none());
    }

    #[test]
    #[ignore = "manual drive probe on current machine"]
    fn manual_probe_current_drives() {
        for p in [r"C:\Windows", r"D:\build", r"E:\"] {
            println!("drive {} => {:?}", p, listing_profile(Path::new(p)));
        }
    }
}