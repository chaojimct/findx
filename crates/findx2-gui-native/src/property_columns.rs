//! Shell property columns backed by IPropertyStore (Windows). Values are read
//! on a worker thread and rendered by the browser table; the pure formatting
//! helpers are shared with tests on every platform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PropertyColumn {
    pub id: &'static str,
    pub label: &'static str,
    pub default_width: f32,
    /// 表头右键菜单的分组名（同组相邻显示，组间插分隔线）。
    pub group: &'static str,
}

/// 属性列目录（表头右键勾选）。id 写入 `prefs.browser_property_columns`，
/// 读值时由 `windows_read` 映射到对应 PKEY；不要改已有 id。
pub const COLUMNS: &[PropertyColumn] = &[
    // 文档信息（FMTID_SummaryInformation / DocSummaryInformation）
    PropertyColumn { id: "title", label: "标题", default_width: 160.0, group: "文档" },
    PropertyColumn { id: "subject", label: "主题", default_width: 140.0, group: "文档" },
    PropertyColumn { id: "keywords", label: "关键词", default_width: 140.0, group: "文档" },
    PropertyColumn { id: "comments", label: "备注", default_width: 160.0, group: "文档" },
    PropertyColumn { id: "authors", label: "作者", default_width: 140.0, group: "文档" },
    PropertyColumn { id: "company", label: "公司", default_width: 120.0, group: "文档" },
    PropertyColumn { id: "file_description", label: "文件说明", default_width: 160.0, group: "文档" },
    PropertyColumn { id: "item_type", label: "项目类型", default_width: 110.0, group: "文档" },
    // 媒体信息
    PropertyColumn { id: "dimensions", label: "尺寸", default_width: 96.0, group: "媒体" },
    PropertyColumn { id: "frame_width", label: "帧宽", default_width: 72.0, group: "媒体" },
    PropertyColumn { id: "frame_height", label: "帧高", default_width: 72.0, group: "媒体" },
    PropertyColumn { id: "duration", label: "时长", default_width: 84.0, group: "媒体" },
    PropertyColumn { id: "bitrate", label: "比特率", default_width: 96.0, group: "媒体" },
    PropertyColumn { id: "rating", label: "评分", default_width: 72.0, group: "媒体" },
    PropertyColumn { id: "artist", label: "艺术家", default_width: 120.0, group: "媒体" },
    PropertyColumn { id: "album", label: "专辑", default_width: 120.0, group: "媒体" },
    // 时间
    PropertyColumn { id: "date_taken", label: "拍摄时间", default_width: 132.0, group: "时间" },
    PropertyColumn { id: "date_created", label: "创建时间", default_width: 132.0, group: "时间" },
    PropertyColumn { id: "date_modified", label: "修改时间", default_width: 132.0, group: "时间" },
];

/// Windows 评分（0–99，0 = 未评分）→ "N 星"（每 20 分一星，四舍五入，1–5 星）。
pub fn format_rating(raw: u64) -> Option<String> {
    if raw == 0 {
        return None;
    }
    let stars = ((raw.min(99) + 10) / 20).clamp(1, 5);
    Some(format!("{stars} 星"))
}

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

/// 属性值的排序键：把 "1:02:05" / "1920 x 1080" / "8.0 Mbps" 归一为数字，
/// 其余（作者、日期文本）保持大小写不敏感字符串比较。
pub(crate) fn numeric_sort_value(text: &str) -> Option<f64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    // YYYY-MM-DD 开头的日期按字符串（零填充 ISO 字典序 = 时间序）。
    let bytes = t.as_bytes();
    if bytes.len() >= 10 && bytes[4] == b'-' && bytes[7] == b'-' {
        return None;
    }
    // h:mm:ss / m:ss
    if t.contains(':') && t.chars().all(|c| c.is_ascii_digit() || c == ':') {
        let mut secs = 0.0;
        for part in t.split(':') {
            secs = secs * 60.0 + part.parse::<f64>().ok()?;
        }
        return Some(secs);
    }
    // "1920 x 1080" → 1920；"8.0 Mbps" → 8e6；"192 kbps" → 192e3。
    let mut num = String::new();
    for ch in t.chars() {
        if ch.is_ascii_digit() || (ch == '.' && !num.contains('.')) {
            num.push(ch);
        } else if !num.is_empty() {
            break;
        }
    }
    let value = num.parse::<f64>().ok()?;
    let lowered = t.to_ascii_lowercase();
    if lowered.contains("mbps") || lowered.contains("mbit") {
        Some(value * 1_000_000.0)
    } else if lowered.contains("kbps") || lowered.contains("kbit") {
        Some(value * 1_000.0)
    } else {
        Some(value)
    }
}

/// 按属性列值排序：数字优先，文本其次，空值永远最后（与升降序无关）。
pub fn compare_values(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (a, b) = (a.filter(|s| !s.is_empty()), b.filter(|s| !s.is_empty()));
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => match (numeric_sort_value(a), numeric_sort_value(b)) {
            (Some(a), Some(b)) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => a.to_lowercase().cmp(&b.to_lowercase()),
        },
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
        // System.Video.FrameWidth / FrameHeight / Orientation。手机竖屏常把像素横着存，再用角度标出怎么显示。
        "frame_width" => key(
            GUID::from_u128(0x64440491_4c8b_11d1_8b70_080036b11a03),
            3,
        ),
        "frame_height" => key(
            GUID::from_u128(0x64440491_4c8b_11d1_8b70_080036b11a03),
            4,
        ),
        "video_orientation" => key(
            GUID::from_u128(0x64440491_4c8b_11d1_8b70_080036b11a03),
            99,
        ),
        "authors" => key(
            GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
            4,
        ),
        "artist" => key(
            GUID::from_u128(0x56a3372e_ce9c_11d2_9f0e_006097c686f6),
            2,
        ),
        "album" => key(
            GUID::from_u128(0x56a3372e_ce9c_11d2_9f0e_006097c686f6),
            4,
        ),
        "date_taken" => key(
            GUID::from_u128(0x14b81da1_0135_4d31_96d9_6cbfc9671a99),
            36867,
        ),
        // FMTID_SummaryInformation：标题/主题/关键词/备注（System.Title/Subject/Keywords/Comment）。
        "title" => key(
            GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
            2,
        ),
        "subject" => key(
            GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
            3,
        ),
        "keywords" => key(
            GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
            5,
        ),
        "comments" => key(
            GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
            6,
        ),
        // FMTID_DocSummaryInformation：System.Company（PIDDSI_COMPANY = 15）。
        "company" => key(
            GUID::from_u128(0xd5cdd502_2e9c_101b_9397_08002b2cf9ae),
            15,
        ),
        // System.FileDescription。
        "file_description" => key(
            GUID::from_u128(0x0cef7d53_fa64_11d1_a203_0000f81fedee),
            6,
        ),
        // System.ItemTypeText / DateCreated / DateModified（B725F130-…）。
        "item_type" => key(
            GUID::from_u128(0xb725f130_47ef_101a_a5f1_02608c9eebac),
            4,
        ),
        "date_created" => key(
            GUID::from_u128(0xb725f130_47ef_101a_a5f1_02608c9eebac),
            15,
        ),
        "date_modified" => key(
            GUID::from_u128(0xb725f130_47ef_101a_a5f1_02608c9eebac),
            14,
        ),
        // System.Rating（VT_UI4，0–99）。
        "rating" => key(
            GUID::from_u128(0x64440492_4c8b_11d1_8b70_080036b11a03),
            9,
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
        } else if id == "rating" && (vt == 19 || vt == 3) {
            let raw = if vt == 19 {
                inner.Anonymous.ulVal as u64
            } else {
                inner.Anonymous.lVal.max(0) as u64
            };
            format_rating(raw)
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

/// Shell thumbnail / first frame via IShellItemImageFactory. Returns BGRA? No: RGBA
/// bytes in top-down order, 4 bytes per pixel. None if the shell has no image.
#[cfg(windows)]
pub fn read_thumbnail_rgba(path: &str, edge: u32) -> Option<(u32, u32, Vec<u8>)> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows::core::{Interface as _, PCWSTR};
    use windows::Win32::Foundation::{HWND, SIZE};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, BITMAPINFO,
        BITMAPINFOHEADER, DIB_RGB_COLORS, BI_RGB,
    };
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::{
        IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK,
        SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY,
    };

    struct Com(bool);
    impl Com {
        fn new() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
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
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let wide: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let item: IShellItem =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }.ok()?;
    let factory: IShellItemImageFactory = item.cast().ok()?;
    let size = SIZE {
        cx: edge.max(32) as i32,
        cy: edge.max(32) as i32,
    };
    let hbmp = unsafe {
        factory
            .GetImage(size, SIIGBF_RESIZETOFIT | SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK)
            .or_else(|_| factory.GetImage(size, SIIGBF_RESIZETOFIT | SIIGBF_BIGGERSIZEOK))
    }
    .ok()?;

    unsafe {
        let hdc_screen = GetDC(Some(HWND::default()));
        if hdc_screen.0.is_null() {
            let _ = DeleteObject(hbmp.into());
            return None;
        }
        let hdc = CreateCompatibleDC(Some(hdc_screen));
        // Query size with GetDIBits and a header only.
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 0,
                biHeight: 0,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0 as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let ok = GetDIBits(hdc, hbmp, 0, 0, None, &mut info, DIB_RGB_COLORS);
        let w = info.bmiHeader.biWidth;
        let h_signed = info.bmiHeader.biHeight;
        let h = h_signed.unsigned_abs() as i32;
        if ok == 0 || w <= 0 || h <= 0 {
            let _ = DeleteDC(hdc);
            let _ = ReleaseDC(Some(HWND::default()), hdc_screen);
            let _ = DeleteObject(hbmp.into());
            return None;
        }
        // Request a top-down 32bpp buffer (negative height).
        info.bmiHeader.biHeight = -h;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB.0 as u32;
        info.bmiHeader.biSizeImage = 0;
        let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
        let ok = GetDIBits(
            hdc,
            hbmp,
            0,
            h as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(hdc);
        let _ = ReleaseDC(Some(HWND::default()), hdc_screen);
        let _ = DeleteObject(hbmp.into());
        if ok == 0 {
            return None;
        }
        // GetDIBits 32bpp is BGRA; swap to RGBA for the image crate / RenderImage path.
        for px in pixels.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Some((w as u32, h as u32, pixels))
    }
}

#[cfg(not(windows))]
pub fn read_thumbnail_rgba(_path: &str, _edge: u32) -> Option<(u32, u32, Vec<u8>)> {
    None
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
    #[ignore = "manual: 真实 IPropertyStore 读取新目录里的 PKEY（图标 png + notepad.exe）"]
    fn manual_new_catalog_keys_really_read() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/icon.png")
            .canonicalize()
            .expect("fixture path");
        let text_path = path.to_string_lossy();
        let p = text_path.strip_prefix(r"\\?\").unwrap_or(&text_path);
        for id in [
            "item_type",
            "date_modified",
            "date_created",
            "dimensions",
            "title",
            "rating",
        ] {
            println!("icon.png {id} = {:?}", read(p, id));
        }
        assert!(read(p, "item_type").is_some(), "item_type 应读到");
        assert!(read(p, "date_modified").is_some(), "date_modified 应读到");
        let exe = std::path::Path::new(r"C:\Windows\System32\notepad.exe");
        if exe.exists() {
            let s = exe.to_string_lossy();
            println!("notepad file_description = {:?}", read(&s, "file_description"));
            println!("notepad company = {:?}", read(&s, "company"));
            println!("notepad item_type = {:?}", read(&s, "item_type"));
            assert!(read(&s, "item_type").is_some());
        }
    }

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
    fn values_sort_numerically_and_blanks_stay_last() {
        use std::cmp::Ordering;
        assert_eq!(compare_values(Some("1920 x 1080"), Some("1280 x 720")), Ordering::Greater);
        assert_eq!(compare_values(Some("1:02:05"), Some("5:00")), Ordering::Greater);
        assert_eq!(compare_values(Some("8.0 Mbps"), Some("192 kbps")), Ordering::Greater);
        assert_eq!(compare_values(Some("2024-01-02 03:04"), Some("2023-12-31 23:59")), Ordering::Greater);
        assert_eq!(compare_values(None, Some("x")), Ordering::Greater);
        assert_eq!(compare_values(Some("x"), None), Ordering::Less);
        assert_eq!(compare_values(None, None), Ordering::Equal);
        assert_eq!(compare_values(Some(""), Some("x")), Ordering::Greater);
        assert_eq!(compare_values(Some("abc"), Some("ABD")), Ordering::Less);
    }

    #[test]
    fn known_columns_round_trip() {
        for c in COLUMNS {
            assert_eq!(by_id(c.id).map(|x| x.label), Some(c.label));
        }
        assert!(by_id("nope").is_none());
    }

    #[test]
    fn catalog_has_at_least_15_unique_grouped_columns() {
        use std::collections::HashSet;
        assert!(COLUMNS.len() >= 15, "{}", COLUMNS.len());
        let ids: HashSet<&str> = COLUMNS.iter().map(|c| c.id).collect();
        assert_eq!(ids.len(), COLUMNS.len(), "属性列 id 不能重复");
        for c in COLUMNS {
            assert!(!c.label.is_empty() && c.default_width >= 64.0, "{}", c.id);
            assert!(!c.group.is_empty(), "{}", c.id);
        }
        // 原有 5 个 id 必须保留（老配置仍能读）
        for legacy in ["dimensions", "duration", "bitrate", "authors", "date_taken"] {
            assert!(by_id(legacy).is_some(), "缺少旧 id {legacy}");
        }
    }

    #[test]
    fn rating_formats_to_stars_and_unrated_is_none() {
        assert_eq!(format_rating(0), None);
        assert_eq!(format_rating(1).as_deref(), Some("1 星"));
        assert_eq!(format_rating(49).as_deref(), Some("2 星"));
        assert_eq!(format_rating(50).as_deref(), Some("3 星"));
        assert_eq!(format_rating(80).as_deref(), Some("4 星"));
        assert_eq!(format_rating(99).as_deref(), Some("5 星"));
    }
}
