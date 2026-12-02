//! Shell property columns backed by IPropertyStore (Windows). Values are read
//! on a worker thread and rendered by the browser table; the pure formatting
//! helpers are shared with tests on every platform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PropertyColumn {
    pub id: &'static str,
    pub label: &'static str,
    pub default_width: f32,
}

pub const COLUMNS: &[PropertyColumn] = &[
    PropertyColumn { id: "dimensions", label: "尺寸", default_width: 96.0 },
    PropertyColumn { id: "duration", label: "时长", default_width: 84.0 },
    PropertyColumn { id: "bitrate", label: "比特率", default_width: 96.0 },
    PropertyColumn { id: "authors", label: "作者", default_width: 140.0 },
    PropertyColumn { id: "date_taken", label: "拍摄时间", default_width: 132.0 },
];

pub fn by_id(id: &str) -> Option<PropertyColumn> {
    COLUMNS.iter().copied().find(|c| c.id == id)
}

/// 100ns 时长 → h:mm:ss / m:ss。
pub fn format_duration_100ns(raw: u64) -> String {
    let secs = raw / 10_000_000;
    if secs == 0 {
        return String::new();
    }
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// 比特率（bps）→ Mbps / kbps。
pub fn format_bitrate(bps: u64) -> String {
    if bps == 0 {
        String::new()
    } else if bps >= 1_000_000 {
        format!("{:.1} Mbps", bps as f64 / 1_000_000.0)
    } else {
        format!("{} kbps", bps / 1000)
    }
}

/// 读一个属性列。Non-Windows 或没有 store 时返回 None（显示占位符）。
pub fn read(path: &str, id: &str) -> Option<String> {
    #[cfg(windows)]
    {
        windows_read(path, id)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, id);
        None
    }
}

#[cfg(windows)]
fn windows_read(path: &str, id: &str) -> Option<String> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows::core::{GUID, Interface as _, PCWSTR};
    use windows::Win32::Foundation::{FILETIME, PROPERTYKEY};
    use windows::Win32::System::Com::StructuredStorage::{
        PROPVARIANT, PropVariantClear, PropVariantToStringAlloc,
    };
    use windows::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{IShellItem2, SHCreateItemFromParsingName};

    const VT_UI8: u16 = 21;
    const VT_FILETIME: u16 = 64;

    fn key(fmtid: GUID, pid: u32) -> PROPERTYKEY {
        PROPERTYKEY {
            fmtid,
            pid,
        }
    }
    // 属性键（Windows SDK propsys 的常用 PKEY，常量未在 windows crate 生成）。
    let pkey = match id {
        "dimensions" => key(
            GUID::from_u128(0x6444048f_4c8b_11d1_8b70_080036b11a03),
            13,
        ),
        "duration" => key(
            GUID::from_u128(0x64440490_4c8b_11d1_8b70_080036b11a03),
            3,
        ),
        "bitrate" => key(
            GUID::from_u128(0x64440491_4c8b_11d1_8b70_080036b11a03),
            19,
        ),
        "authors" => key(
            GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
            4,
        ),
        "date_taken" => key(
            GUID::from_u128(0x14b81da1_0135_4d31_96d9_6cbfc9671a99),
            36867,
        ),
        _ => return None,
    };

    struct Com(bool);
    impl Com {
        fn new() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            // S_FALSE / RPC_E_CHANGED_MODE still permit COM calls; only the
            // initial S_OK call must be balanced with CoUninitialize.
            Self(hr.is_ok() && hr.0 == 0)
        }
    }
    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    let _com = Com::new();
    // Verbatim prefixes are rejected by the shell parser.
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let wide: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let item: IShellItem2 =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }.ok()?;
    let store: windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore = unsafe {
        item.GetPropertyStore(
            windows::Win32::UI::Shell::PropertiesSystem::GETPROPERTYSTOREFLAGS(0),
        )
    }
    .ok()?;
    let mut pv: PROPVARIANT = unsafe { store.GetValue(&pkey) }.ok()?;
    let result = unsafe {
        let inner = &*pv.Anonymous.Anonymous;
        let vt = inner.vt.0;
        if vt == VT_UI8 && id == "duration" {
            Some(format_duration_100ns(inner.Anonymous.uhVal))
        } else if vt == VT_FILETIME {
            let ft: FILETIME = inner.Anonymous.filetime;
            if ft.dwHighDateTime == 0 && ft.dwLowDateTime == 0 {
                None
            } else {
                let raw = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
                Some(crate::search_logic::format_time(raw))
            }
        } else if (vt == 19 || vt == VT_UI8) && id == "bitrate" {
            let raw = if vt == 19 {
                inner.Anonymous.ulVal as u64
            } else {
                inner.Anonymous.uhVal
            };
            Some(format_bitrate(raw))
        } else {
            PropVariantToStringAlloc(&pv).ok().and_then(|pw| {
                let text = pw.to_string().ok().filter(|s| !s.is_empty());
                CoTaskMemFree(Some(pw.0 as _));
                text
            })
        }
    };
    unsafe {
        let _ = PropVariantClear(&mut pv);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_formats_hours_and_minutes() {
        assert_eq!(format_duration_100ns(0), "");
        assert_eq!(format_duration_100ns(10_000_000 * 5), "0:05");
        assert_eq!(format_duration_100ns(10_000_000 * 65), "1:05");
        assert_eq!(format_duration_100ns(10_000_000 * 3725), "1:02:05");
    }

    #[test]
    fn bitrate_units_and_empty() {
        assert_eq!(format_bitrate(0), "");
        assert_eq!(format_bitrate(192_000), "192 kbps");
        assert_eq!(format_bitrate(8_000_000), "8.0 Mbps");
    }

    /// 真实 IPropertyStore 读取（需要 Shell 属性系统；离线 CI 默认忽略）。
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn reads_image_dimensions_from_the_public_icon() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/icon.png")
            .canonicalize()
            .expect("fixture path");
        let text_path = path.to_string_lossy();
        let text_path = text_path.strip_prefix(r"\\?\").unwrap_or(&text_path);
        let text = read(text_path, "dimensions").expect("dimensions");
        assert!(text.contains('x'), "{text}");
    }

    #[test]
    fn known_columns_round_trip() {
        for c in COLUMNS {
            assert_eq!(by_id(c.id).map(|x| x.label), Some(c.label));
        }
        assert!(by_id("nope").is_none());
    }
}
