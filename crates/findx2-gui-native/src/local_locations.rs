//! Windows 本地云盘与 WSL 入口发现。
//!
//! 云盘优先读取 Windows Cloud Files 的通用注册表
//! `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager`：
//! OneDrive、WPS 以及遵循 Cloud Files API 的其他客户端都会把当前用户的同步根
//! 登记在 `UserSyncRoots` 下。注册表里没有对应客户端时，再回退到 OneDrive / WPS
//! 自己的用户配置，兼容尚未注册同步根的旧版本。
//!
//! WSL 发行版优先读当前用户的 Lxss 注册表（与资源管理器 Linux 入口同源），
//! 读不到时再回退到隐藏窗口的 `wsl.exe -l -q`。

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalCloudLocation {
    pub label: String,
    pub path: PathBuf,
    pub provider: String,
}

impl LocalCloudLocation {
    pub fn icon(&self) -> &'static str {
        "cloud"
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CloudRoot {
    label: String,
    path: PathBuf,
    provider: String,
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

fn provider_rank(provider: &str) -> u8 {
    match provider {
        "onedrive" => 0,
        "wps" => 1,
        _ => 2,
    }
}

fn normalize_provider_label(resolved: &str, provider: &str) -> String {
    let trimmed = resolved.trim();
    if provider == "onedrive" {
        if let Some(prefix) = trimmed.strip_suffix(" - Personal") {
            return format!("{prefix} - 个人");
        }
    }
    trimmed.to_string()
}

fn expand_env(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            if var.is_empty() {
                out.push_str("%%");
            } else if let Some(value) = std::env::var_os(var) {
                out.push_str(&value.to_string_lossy());
            } else {
                out.push('%');
                out.push_str(var);
                out.push('%');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

fn finalize_cloud_locations(roots: Vec<CloudRoot>) -> Vec<LocalCloudLocation> {
    let mut seen = std::collections::HashSet::new();
    let mut deduped: Vec<LocalCloudLocation> = Vec::new();
    for root in roots {
        let label = normalize_provider_label(&root.label, &root.provider);
        if label.is_empty() || root.path.as_os_str().is_empty() {
            continue;
        }
        if !seen.insert(path_key(&root.path)) {
            continue;
        }
        deduped.push(LocalCloudLocation {
            label,
            path: root.path,
            provider: root.provider,
        });
    }
    let mut totals: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for location in &deduped {
        *totals.entry(location.label.to_lowercase()).or_insert(0) += 1;
    }
    let mut seen_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for location in &mut deduped {
        let key = location.label.to_lowercase();
        let total = totals.get(&key).copied().unwrap_or(1);
        let count = seen_counts.entry(key).or_insert(0);
        *count += 1;
        if total > 1 && *count > 1 {
            location.label = format!("{} ({})", location.label, *count);
        }
    }
    deduped.sort_by(|a, b| {
        provider_rank(&a.provider)
            .cmp(&provider_rank(&b.provider))
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    deduped
}

fn order_wsl_distros(entries: Vec<(String, String)>, default_guid: &str) -> Vec<String> {
    let default_guid = default_guid.trim().to_lowercase();
    let mut default_name: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    for (guid, name) in entries {
        let name = name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        if default_name.is_none()
            && !default_guid.is_empty()
            && guid.trim().to_lowercase() == default_guid
        {
            default_name = Some(name);
        } else {
            rest.push(name);
        }
    }
    rest.sort_by_key(|name| name.to_lowercase());
    let mut out = Vec::new();
    if let Some(default) = default_name {
        out.push(default);
    }
    for name in rest {
        if !out.iter().any(|existing: &String| existing.eq_ignore_ascii_case(&name)) {
            out.push(name);
        }
    }
    out
}

/// 侧栏 `Linux` 分组里显示的名称（UNC 根最后一段）。
pub fn wsl_root_display_name(root: &str) -> String {
    root.trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(root)
        .to_string()
}

pub fn discover_local_cloud_locations() -> Vec<LocalCloudLocation> {
    #[cfg(windows)]
    {
        win::discover_local_cloud_locations()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// 所有已安装 WSL 发行版的 UNC 根：`\\wsl.localhost\<发行版>`。
pub fn wsl_distro_roots() -> Vec<String> {
    #[cfg(windows)]
    {
        win::wsl_distro_roots()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, FreeLibrary, HANDLE,
        HLOCAL, LocalFree,
    };
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_EXPAND_SZ,
        REG_SZ, RegCloseKey, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::{PCSTR, PCWSTR, PWSTR};

    struct RegKey(HKEY);

    impl Drop for RegKey {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open_hkey(root: HKEY, path: &str) -> Option<RegKey> {
        let path = wide(path);
        let mut key = HKEY::default();
        let status = unsafe {
            RegOpenKeyExW(
                root,
                PCWSTR(path.as_ptr()),
                None,
                KEY_READ | KEY_WOW64_64KEY,
                &mut key,
            )
        };
        (status == ERROR_SUCCESS).then_some(RegKey(key))
    }

    fn open_subkey(parent: &RegKey, name: &str) -> Option<RegKey> {
        let name = wide(name);
        let mut key = HKEY::default();
        let status = unsafe {
            RegOpenKeyExW(
                parent.0,
                PCWSTR(name.as_ptr()),
                None,
                KEY_READ | KEY_WOW64_64KEY,
                &mut key,
            )
        };
        (status == ERROR_SUCCESS).then_some(RegKey(key))
    }

    fn reg_subkeys(key: &RegKey) -> Vec<String> {
        let mut out = Vec::new();
        for index in 0..4096u32 {
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            let status = unsafe {
                RegEnumKeyExW(
                    key.0,
                    index,
                    Some(PWSTR(buf.as_mut_ptr())),
                    &mut len,
                    None,
                    None,
                    None,
                    None,
                )
            };
            if status == ERROR_NO_MORE_ITEMS {
                break;
            }
            if status != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        out
    }

    fn reg_string(key: &RegKey, name: &str) -> Option<String> {
        let name = wide(name);
        let mut ty = windows::Win32::System::Registry::REG_VALUE_TYPE(0);
        let mut size = 0u32;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut ty),
                None,
                Some(&mut size),
            )
        };
        if status != ERROR_SUCCESS || size == 0 {
            return None;
        }
        if ty != REG_SZ && ty != REG_EXPAND_SZ {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        let mut actual = size;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr() as *mut u8),
                Some(&mut actual),
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let len = (actual as usize / 2).min(buf.len());
        let mut text = String::from_utf16_lossy(&buf[..len]);
        while text.ends_with('\0') {
            text.pop();
        }
        let text = text.trim().to_string();
        Some(if ty == REG_EXPAND_SZ {
            expand_env(&text)
        } else {
            text
        })
    }

    fn reg_string_values(key: &RegKey) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for index in 0..4096u32 {
            let mut name = [0u16; 512];
            let mut name_len = name.len() as u32;
            let mut ty = 0u32;
            let mut size = 0u32;
            let status = unsafe {
                RegEnumValueW(
                    key.0,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut name_len,
                    None,
                    Some(&mut ty),
                    None,
                    Some(&mut size),
                )
            };
            if status == ERROR_NO_MORE_ITEMS {
                break;
            }
            if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
                break;
            }
            if size > 0
                && size <= 64 * 1024
                && (ty == REG_SZ.0 || ty == REG_EXPAND_SZ.0)
            {
                let mut data = vec![0u16; (size as usize).div_ceil(2)];
                let mut name_len2 = name.len() as u32;
                let mut ty2 = ty;
                let mut actual = size;
                let status2 = unsafe {
                    RegEnumValueW(
                        key.0,
                        index,
                        Some(PWSTR(name.as_mut_ptr())),
                        &mut name_len2,
                        None,
                        Some(&mut ty2),
                        Some(data.as_mut_ptr() as *mut u8),
                        Some(&mut actual),
                    )
                };
                if status2 == ERROR_SUCCESS {
                    let value_name =
                        String::from_utf16_lossy(&name[..name_len2 as usize]);
                    let len = (actual as usize / 2).min(data.len());
                    let mut value = String::from_utf16_lossy(&data[..len]);
                    while value.ends_with('\0') {
                        value.pop();
                    }
                    let value = value.trim().to_string();
                    let value = if ty2 == REG_EXPAND_SZ.0 {
                        expand_env(&value)
                    } else {
                        value
                    };
                    out.push((value_name, value));
                }
            }
        }
        out
    }

    fn current_user_sid() -> Option<String> {
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
            let mut len = 0u32;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
            if len == 0 {
                let _ = CloseHandle(token);
                return None;
            }
            let mut buf = vec![0u8; len as usize];
            let result =
                GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as *mut _), len, &mut len);
            let _ = CloseHandle(token);
            result.ok()?;
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut sid = PWSTR::null();
            ConvertSidToStringSidW(user.User.Sid, &mut sid).ok()?;
            let text = sid.to_string().ok();
            let _ = LocalFree(Some(HLOCAL(sid.0 as *mut _)));
            text
        }
    }

    fn resolve_indirect_string(raw: &str) -> String {
        let raw = raw.trim();
        if raw.is_empty() {
            return String::new();
        }
        if !raw.starts_with('@') {
            return raw.to_string();
        }
        let raw_w = wide(raw);
        let dll_w = wide("shlwapi.dll");
        unsafe {
            let Ok(lib) = LoadLibraryW(PCWSTR(dll_w.as_ptr())) else {
                return String::new();
            };
            let Some(proc) = GetProcAddress(lib, PCSTR(b"SHLoadIndirectString\0".as_ptr())) else {
                let _ = FreeLibrary(lib);
                return String::new();
            };
            let func: unsafe extern "system" fn(
                PCWSTR,
                PWSTR,
                u32,
                *mut core::ffi::c_void,
            ) -> windows::core::HRESULT = std::mem::transmute(proc);
            let mut out = vec![0u16; 512];
            let hr = func(
                PCWSTR(raw_w.as_ptr()),
                PWSTR(out.as_mut_ptr()),
                out.len() as u32,
                std::ptr::null_mut(),
            );
            let _ = FreeLibrary(lib);
            if hr.is_ok() {
                let len = out.iter().position(|&c| c == 0).unwrap_or(out.len());
                String::from_utf16_lossy(&out[..len]).trim().to_string()
            } else {
                String::new()
            }
        }
    }

    fn classify_provider(subkey: &str, provider_value: &str, icon_resource: &str) -> String {
        let probe = format!("{subkey} {provider_value} {icon_resource}").to_lowercase();
        if probe.contains("onedrive") {
            "onedrive".into()
        } else if probe.contains("wpscloud") || probe.contains("wps云盘") || probe.contains("wpsdrive") {
            "wps".into()
        } else if !provider_value.trim().is_empty() {
            provider_value.trim().to_lowercase()
        } else {
            subkey
                .split('!')
                .next()
                .unwrap_or("cloud")
                .trim()
                .to_lowercase()
        }
    }

    fn fallback_sync_label(subkey: &str, provider: &str) -> String {
        match provider {
            "onedrive" => {
                let lower = subkey.to_lowercase();
                if lower.contains("personal") {
                    "OneDrive - 个人".into()
                } else if lower.contains("business") {
                    "OneDrive - 企业".into()
                } else {
                    "OneDrive".into()
                }
            }
            "wps" => "WPS云盘".into(),
            _ => {
                let prefix = subkey.split('!').next().unwrap_or("云盘").trim();
                if prefix.is_empty() {
                    "云盘".into()
                } else {
                    prefix.to_string()
                }
            }
        }
    }

    fn resolve_sync_label(display_name: &str, subkey: &str, provider: &str) -> String {
        let resolved = resolve_indirect_string(display_name);
        if resolved.is_empty() {
            fallback_sync_label(subkey, provider)
        } else {
            normalize_provider_label(&resolved, provider)
        }
    }

    fn discover_sync_root_locations() -> Vec<CloudRoot> {
        let Some(root) = open_hkey(
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager",
        ) else {
            return Vec::new();
        };
        let sid = current_user_sid();
        let mut out = Vec::new();
        for subkey_name in reg_subkeys(&root) {
            let Some(subkey) = open_subkey(&root, &subkey_name) else {
                continue;
            };
            let provider_value = reg_string(&subkey, "Provider").unwrap_or_default();
            let display = reg_string(&subkey, "DisplayNameResource").unwrap_or_default();
            let icon = reg_string(&subkey, "IconResource").unwrap_or_default();
            let provider = classify_provider(&subkey_name, &provider_value, &icon);
            let label = resolve_sync_label(&display, &subkey_name, &provider);
            let Some(user_roots) = open_subkey(&subkey, "UserSyncRoots") else {
                continue;
            };
            for (value_name, raw_path) in reg_string_values(&user_roots) {
                if let Some(expected) = &sid {
                    if !value_name.eq_ignore_ascii_case(expected) {
                        continue;
                    }
                }
                let path = PathBuf::from(raw_path.trim());
                if path.is_dir() {
                    out.push(CloudRoot {
                        label: label.clone(),
                        path,
                        provider: provider.clone(),
                    });
                }
            }
        }
        out
    }

    fn fallback_onedrive_roots() -> Vec<CloudRoot> {
        let mut out = Vec::new();
        for (var, label) in [
            ("OneDriveConsumer", "OneDrive - 个人"),
            ("OneDriveCommercial", "OneDrive - 企业"),
            ("OneDrive", "OneDrive"),
        ] {
            if let Some(value) = std::env::var_os(var) {
                let path = PathBuf::from(value);
                if path.is_dir() {
                    out.push(CloudRoot {
                        label: label.into(),
                        path,
                        provider: "onedrive".into(),
                    });
                }
            }
        }
        if let Some(root) = open_hkey(HKEY_CURRENT_USER, r"Software\Microsoft\OneDrive\Accounts") {
            for name in reg_subkeys(&root) {
                if name.eq_ignore_ascii_case("FileCoAuth") {
                    continue;
                }
                let Some(key) = open_subkey(&root, &name) else {
                    continue;
                };
                let Some(folder) = reg_string(&key, "UserFolder") else {
                    continue;
                };
                let path = PathBuf::from(folder);
                if !path.is_dir() {
                    continue;
                }
                let user_name = reg_string(&key, "UserName").unwrap_or_default();
                let lower = name.to_lowercase();
                let personal = lower.contains("personal");
                let business = lower.contains("business") || reg_string(&key, "Business").as_deref() == Some("1");
                let label = if !user_name.is_empty() {
                    let suffix = if personal {
                        "个人"
                    } else if business {
                        "企业"
                    } else {
                        ""
                    };
                    if suffix.is_empty() {
                        user_name
                    } else {
                        format!("{user_name} - {suffix}")
                    }
                } else if personal {
                    "OneDrive - 个人".into()
                } else if business {
                    "OneDrive - 企业".into()
                } else {
                    "OneDrive".into()
                };
                out.push(CloudRoot {
                    label,
                    path,
                    provider: "onedrive".into(),
                });
            }
        }
        out
    }

    fn fallback_wps_roots() -> Vec<CloudRoot> {
        let Some(root) =
            open_hkey(HKEY_CURRENT_USER, r"Software\Kingsoft\wpscloud\usercenter")
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for name in reg_subkeys(&root) {
            if !name.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let Some(key) = open_subkey(&root, &name) else {
                continue;
            };
            if let Some(folder) = reg_string(&key, "wpsDrivePersonalRoot") {
                let path = PathBuf::from(folder);
                if path.is_dir() {
                    out.push(CloudRoot {
                        label: "WPS云盘".into(),
                        path,
                        provider: "wps".into(),
                    });
                }
            }
        }
        out
    }

    pub fn discover_local_cloud_locations() -> Vec<LocalCloudLocation> {
        let mut roots = discover_sync_root_locations();
        if !roots.iter().any(|root| root.provider == "onedrive") {
            roots.extend(fallback_onedrive_roots());
        }
        if !roots.iter().any(|root| root.provider == "wps") {
            roots.extend(fallback_wps_roots());
        }
        finalize_cloud_locations(roots)
    }

    fn wsl_distros_from_registry(root: HKEY, path: &str) -> Vec<String> {
        let Some(key) = open_hkey(root, path) else {
            return Vec::new();
        };
        let default_guid = reg_string(&key, "DefaultDistribution").unwrap_or_default();
        let mut entries = Vec::new();
        for subkey_name in reg_subkeys(&key) {
            let Some(subkey) = open_subkey(&key, &subkey_name) else {
                continue;
            };
            let Some(name) = reg_string(&subkey, "DistributionName") else {
                continue;
            };
            let name = name.trim();
            if !name.is_empty() {
                entries.push((subkey_name, name.to_string()));
            }
        }
        order_wsl_distros(entries, &default_guid)
    }

    fn wsl_distros_from_command() -> Vec<String> {
        use std::os::windows::process::CommandExt;
        use std::process::Command;
        // GUI 是窗口子系统进程；wsl.exe 是控制台程序，不隐藏窗口时每次启动 GUI
        // 都会先闪出一个黑色 conhost 窗口。
        let mut command = Command::new("wsl.exe");
        command.args(["-l", "-q"]).creation_flags(0x0800_0000);
        let Ok(out) = command.output() else {
            return Vec::new();
        };
        let text = if out.stdout.len() % 2 == 0 && out.stdout.contains(&0) {
            let units: Vec<u16> = out
                .stdout
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        text.lines()
            .map(|line| {
                line.trim()
                    .trim_matches('\u{feff}')
                    .trim_end_matches('\0')
                    .trim()
                    .to_string()
            })
            .filter(|line| !line.is_empty())
            .collect()
    }

    pub fn wsl_distro_roots() -> Vec<String> {
        let mut names = wsl_distros_from_registry(
            HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Lxss",
        );
        if names.is_empty() {
            names = wsl_distros_from_registry(
                HKEY_LOCAL_MACHINE,
                r"SOFTWARE\Microsoft\Windows\CurrentVersion\Lxss",
            );
        }
        if names.is_empty() {
            names = wsl_distros_from_command();
        }
        let mut roots: Vec<String> = Vec::new();
        for name in names {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let root = format!(r"\\wsl.localhost\{name}");
            if !roots
                .iter()
                .any(|existing| existing.to_lowercase() == root.to_lowercase())
            {
                roots.push(root);
            }
        }
        roots
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(label: &str, path: &str, provider: &str) -> CloudRoot {
        CloudRoot {
            label: label.into(),
            path: PathBuf::from(path),
            provider: provider.into(),
        }
    }

    #[test]
    fn dedupes_cloud_paths_and_orders_providers() {
        let out = finalize_cloud_locations(vec![
            root("WPS云盘", r"C:\Users\me\WPSDrive\1\WPS云盘", "wps"),
            root("某个网盘", r"D:\Cloud", "other"),
            root("OneDrive - Personal", r"C:\Users\me\OneDrive", "onedrive"),
            root("重复 OneDrive", r"c:\users\me\onedrive", "onedrive"),
        ]);
        let labels: Vec<&str> = out.iter().map(|l| l.label.as_str()).collect();
        assert_eq!(labels, vec!["OneDrive - 个人", "WPS云盘", "某个网盘"]);
        assert_eq!(out[0].path, PathBuf::from(r"C:\Users\me\OneDrive"));
    }

    #[test]
    fn disambiguates_duplicate_cloud_labels() {
        let out = finalize_cloud_locations(vec![
            root("WPS云盘", r"C:\Users\me\WPSDrive\1\WPS云盘", "wps"),
            root("WPS云盘", r"C:\Users\me\WPSDrive\2\WPS云盘", "wps"),
        ]);
        let labels: Vec<&str> = out.iter().map(|l| l.label.as_str()).collect();
        assert_eq!(labels, vec!["WPS云盘", "WPS云盘 (2)"]);
    }

    #[test]
    fn orders_wsl_distros_with_default_first() {
        let entries = vec![
            ("{bbb}".into(), "docker-desktop".into()),
            ("{aaa}".into(), "Ubuntu".into()),
            ("{aaa}".into(), "Ubuntu".into()),
        ];
        assert_eq!(
            order_wsl_distros(entries, "{aaa}"),
            vec!["Ubuntu".to_string(), "docker-desktop".to_string()]
        );
    }

    #[test]
    #[cfg(windows)]
    fn expands_percent_env_vars() {
        let profile = std::env::var("USERPROFILE").unwrap();
        assert_eq!(
            expand_env("%USERPROFILE%\\Drive"),
            format!("{profile}\\Drive")
        );
        assert_eq!(
            expand_env("%FINDX_DEFINITELY_UNSET_VAR%\\x"),
            "%FINDX_DEFINITELY_UNSET_VAR%\\x"
        );
    }

    #[test]
    #[cfg(windows)]
    fn extracts_wsl_display_name() {
        assert_eq!(wsl_root_display_name(r"\\wsl.localhost\Ubuntu"), "Ubuntu");
        assert_eq!(wsl_root_display_name(r"\\wsl$\docker-desktop\"), "docker-desktop");
    }

    #[test]
    #[ignore = "manual probe on current machine"]
    fn probe_local_locations_snapshot() {
        let clouds = discover_local_cloud_locations();
        println!("clouds = {clouds:#?}");
        let wsl = wsl_distro_roots();
        println!("wsl = {wsl:#?}");
    }
}