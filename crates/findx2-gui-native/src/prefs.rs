//! 隔离目录里的本地偏好与设置。只允许在后台任务里调用这些读写函数。

use crate::isolation::prefs_path;
pub use crate::isolation::settings_path;
use crate::settings_logic::{FindxGuiSettings, UiThemePref};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrowserRecentEntry {
    pub path: String,
    #[serde(default)]
    pub last_visit: i64,
}

fn de_browser_recent<'de, D>(deserializer: D) -> Result<Vec<BrowserRecentEntry>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let items = Vec::<serde_json::Value>::deserialize(deserializer)?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            serde_json::Value::String(path) => out.push(BrowserRecentEntry { path, last_visit: 0 }),
            serde_json::Value::Object(mut obj) => {
                let path = obj.remove("path").and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
                let last_visit = obj.remove("last_visit").and_then(|v| v.as_i64()).unwrap_or(0);
                if !path.is_empty() {
                    out.push(BrowserRecentEntry { path, last_visit });
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

impl BrowserRecentEntry {
    pub fn new(path: String, last_visit: i64) -> Self {
        Self { path, last_visit }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BrowserViewMode {
    #[default]
    List,
    Icons,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalPrefs {
    #[serde(default)]
    pub workspace_resume: crate::legacy_compat::Resume,
    #[serde(flatten)]
    pub compatibility_extra: std::collections::BTreeMap<String,serde_json::Value>,
    #[serde(default)]
    pub usage_reduce_motion: bool,
    /// Global motion kill-switch (page transitions, icon nudges, glides).
    /// Settings UI binding is follow-up work; honored everywhere motion runs.
    #[serde(default)]
    pub reduce_motion: bool,
    #[serde(default = "default_usage_depth")]
    pub usage_preferred_depth: usize,
    #[serde(default)]
    pub browser_favorites: Vec<String>,
    /// 远程位置连接元数据（不含密码；密码在系统凭据库）。
    #[serde(default)]
    pub remote_connections: Vec<crate::remote::RemoteConnection>,
    /// 用户自定义虚拟文件夹（固定路径集合 / 保存查询 / 标签聚合）。
    #[serde(default)]
    pub virtual_folders: Vec<crate::remote::VirtualFolder>,
    #[serde(default, deserialize_with = "de_browser_recent")]
    pub browser_recent: Vec<BrowserRecentEntry>,
    #[serde(default)]
    pub browser_show_hidden: bool,
    #[serde(default)]
    pub browser_column_schema: u8,
    #[serde(default)]
    pub browser_view_mode: BrowserViewMode,
    #[serde(default)]
    pub browser_recursive: bool,
    /// User-defined shortcut overrides: action id -> canonical keystroke.
    #[serde(default)]
    pub key_bindings: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub theme: UiThemePref,
    #[serde(default)]
    pub theme_style: crate::theme::ThemeStyle,
    #[serde(default)]
    pub diag_enabled: bool,
    #[serde(default = "default_true")]
    pub sidebar_open: bool,
    #[serde(default = "default_true")]
    pub preview_open: bool,
    #[serde(default)]
    pub preview_width: Option<f32>,
    #[serde(default)]
    pub sidebar_width: Option<f32>,
    #[serde(default)]
    pub content_translucent: bool,
    #[serde(default)]
    pub column_widths: Option<[f32; 4]>,
    #[serde(default = "default_true")]
    pub search_fit_columns: bool,
    #[serde(default = "default_true")]
    pub browser_fit_columns: bool,
    #[serde(default)]
    pub browser_column_widths: Option<[f32; 4]>,
    /// 目录页属性列（IPropertyStore）：列 id 顺序 + 持久化宽度。
    #[serde(default)]
    pub browser_property_columns: Vec<String>,
    #[serde(default)]
    pub browser_property_widths: Vec<f32>,
    /// 文件颜色标签：归一化路径 -> ColorTag 序号。
    #[serde(default)]
    pub browser_file_tags: std::collections::BTreeMap<String, u8>,
    #[serde(default)]
    pub last_official_update_check_unix: i64,
    #[serde(default)]
    pub window_material: crate::window_material::WindowMaterial,
    /// Chrome translucency for backdrop materials, 0.25..=1.0. Solid ignores it.
    #[serde(default = "default_material_opacity")]
    pub material_opacity: f32,
    /// 引导页版本：0 = 未完成；完成/跳过后写成当前 `ONBOARDING_VERSION`。
    #[serde(default)]
    pub onboarding_version: u32,
    /// 通知设置（类别开关、投递方式、合并窗口）。
    ///
    /// `#[serde(default)]`：旧配置文件没有这一节，解析成默认值即可，
    /// 不能因为新增字段让用户丢全部设置。
    #[serde(default)]
    pub notice: crate::notice_settings::NoticeSettings,
}

fn default_usage_depth()->usize{3}

fn default_true() -> bool {
    true
}

fn default_material_opacity() -> f32 {
    0.7
}

impl Default for LocalPrefs {
    fn default() -> Self {
        Self {
            workspace_resume: Default::default(),
            compatibility_extra: Default::default(),
            usage_reduce_motion: false,
        reduce_motion: false,
            usage_preferred_depth: 3,
            browser_favorites: Vec::new(),
            remote_connections: Vec::new(),
            virtual_folders: Vec::new(),
            browser_recent: Vec::new(),
            browser_show_hidden: false,
            browser_column_schema: 0,
            browser_view_mode: BrowserViewMode::List,
            browser_recursive: false,
            key_bindings: std::collections::BTreeMap::new(),
            theme: UiThemePref::Light,
            theme_style: crate::theme::ThemeStyle::default(),
            diag_enabled: false,
            sidebar_open: true,
            preview_open: true,
            preview_width: None,
            sidebar_width: None,
            content_translucent: false,
            column_widths: None,
            search_fit_columns: true,
            browser_fit_columns: true,
            browser_column_widths: None,
            browser_property_columns: Vec::new(),
            browser_property_widths: Vec::new(),
            browser_file_tags: std::collections::BTreeMap::new(),
            last_official_update_check_unix: 0,
            window_material: crate::window_material::WindowMaterial::default(),
            material_opacity: default_material_opacity(),
            onboarding_version: 0,
            notice: Default::default(),
        }
    }
}

pub fn load_prefs() -> LocalPrefs {
    let path = prefs_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return LocalPrefs::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save_prefs(prefs: &LocalPrefs) -> Result<(), String> {
    let path = prefs_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut value=if path.exists(){let bytes=std::fs::read(&path).map_err(|e|e.to_string())?;let _:LocalPrefs=serde_json::from_slice(&bytes).map_err(|e|format!("existing preferences unsupported; preserved: {e}"))?;serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|e|e.to_string())?}else{serde_json::json!({})};
    let object=value.as_object_mut().ok_or("existing preferences are not an object; preserved")?;
    object.extend(serde_json::to_value(prefs).map_err(|e|e.to_string())?.as_object().ok_or("preferences serialization")?.clone());
    let text=serde_json::to_string_pretty(&value).map_err(|e|e.to_string())?;
    write_atomic(&path, text.as_bytes())
}

pub fn load_settings(pipe_name: &str, default_index: String) -> FindxGuiSettings {
    let path = settings_path();
    let default = FindxGuiSettings::isolated_default(pipe_name, default_index.clone());
    let Ok(text) = std::fs::read_to_string(&path) else {
        return default;
    };
    match serde_json::from_str::<FindxGuiSettings>(&text) {
        Ok(mut s) => {
            // 绝不把隔离客户端的管道名偷偷改回生产默认。
            if crate::isolation::official_storage() {
                // Persisted GUI drafts never redirect an official GUI to dev storage.
                s.pipe_name = "findx2".into();
                s.index_path = default_index;
            } else if crate::isolation::is_production_pipe(&s.pipe_name) {
                s.pipe_name = pipe_name.to_string();
            }
            s
        }
        Err(_) => default,
    }
}

pub fn save_settings(settings: &FindxGuiSettings) -> Result<(), String> {
    if crate::isolation::is_production_pipe(&settings.pipe_name)
        && !crate::isolation::official_storage()
    {
        return Err("拒绝把管道名保存为生产默认 findx2。请使用隔离管道名。".into());
    }
    if crate::isolation::official_storage() && settings.pipe_name != "findx2" {
        return Err("正式 Unix GUI 的连接固定为 findx2；隔离运行请使用显式 --pipe。".into());
    }
    let path = settings_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut value=if path.exists(){let bytes=std::fs::read(&path).map_err(|e|e.to_string())?;let _:FindxGuiSettings=serde_json::from_slice(&bytes).map_err(|e|format!("existing settings unsupported; preserved: {e}"))?;serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|e|e.to_string())?}else{serde_json::json!({})};
    value.as_object_mut().ok_or("existing settings are not an object; preserved")?.extend(serde_json::to_value(settings).map_err(|e|e.to_string())?.as_object().ok_or("settings serialization")?.clone());
    let text=serde_json::to_string_pretty(&value).map_err(|e|e.to_string())?;
    write_atomic(&path, text.as_bytes())
}

/// 在后台线程枚举可能存在的盘符/根路径，供设置页勾选。失败时返回空列表。
/// 已安装的 WSL 发行版（UTF-16LE 输出），返回 `\\wsl.localhost\<名字>`。
#[cfg(windows)]
fn wsl_distro_roots() -> Vec<String> {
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
        .map(|l| l.trim().trim_matches('\u{feff}').trim_end_matches('\0').trim())
        .filter(|l| !l.is_empty())
        .map(|d| format!("\\\\wsl.localhost\\{d}"))
        .collect()
}

#[cfg(not(windows))]
fn wsl_distro_roots() -> Vec<String> {
    Vec::new()
}

/// 服务把 WSL 索引放在 `<ProgramData>\FindX\wsl\<发行版>.index.bin`。
/// 返回 None 表示无法判断（例如非管理员读不到 ProgramData），此时不做过滤。
#[cfg(windows)]
fn wsl_index_marker(distro_root: &str) -> Option<String> {
    let name = distro_root.rsplit('\\').next()?.trim();
    if name.is_empty() {
        return None;
    }
    let program_data = std::env::var_os("ProgramData")?;
    Some(
        std::path::Path::new(&program_data)
            .join("FindX")
            .join("wsl")
            .join(format!("{name}.index.bin"))
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(not(windows))]
fn wsl_index_marker(_distro_root: &str) -> Option<String> {
    None
}

pub fn list_available_roots() -> Vec<String> {
    #[cfg(windows)]
    {
        let mut out = Vec::new();
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            if std::path::Path::new(&root).exists() {
                out.push(root);
            }
        }
        // WSL 发行版也作为“此电脑”里的一个卷根。只列出装了 FindX WSL 索引的
        // 发行版（服务已合并进索引），避免对没索引的发行版发无意义请求。
        for distro in wsl_distro_roots() {
            let marker = wsl_index_marker(&distro);
            if marker.is_none() || marker.as_deref().is_some_and(|p| std::path::Path::new(p).exists()) {
                out.push(distro);
            }
        }
        out
    }
    #[cfg(not(windows))]
    {
        let mut out = Vec::new();
        if std::path::Path::new("/").exists() {
            out.push("/".into());
        }
        if let Ok(home) = std::env::var("HOME") {
            if std::path::Path::new(&home).exists() {
                out.push(home);
            }
        }
        out
    }
}

/// Same-directory atomic replacement keeps the last good JSON intact on interrupted writes.
/// Call only from background I/O. Windows rename does not replace by default.
pub(crate) fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let name = format!(
        ".findx-save-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let temp = path.parent().ok_or("配置文件没有父目录")?.join(name);
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows::Win32::Storage::FileSystem::{
                MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
            };
            let src: Vec<u16> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
            let dst: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            unsafe {
                MoveFileExW(
                    windows::core::PCWSTR(src.as_ptr()),
                    windows::core::PCWSTR(dst.as_ptr()),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
                .map_err(|e| e.to_string())?;
            }
        }
        #[cfg(not(windows))]
        {
            std::fs::rename(&temp, path).map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}
#[cfg(test)]
mod storage_tests {
    use super::*;
    #[test]
    fn atomic_replace_roundtrips_and_failure_keeps_other_files() {
        let root = std::env::temp_dir().join(format!("findx-prefs-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("prefs.json");
        write_atomic(&file, b"old").unwrap();
        write_atomic(&file, b"new").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert!(write_atomic(&root, b"bad").is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]mod usage_depth_preference_tests{#[test]fn default_is_three_and_manual_two_roundtrips_without_available_depth(){let p=super::LocalPrefs::default();assert_eq!(p.usage_preferred_depth,3);let mut p=p;p.usage_preferred_depth=2;let q:super::LocalPrefs=serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();assert_eq!(q.usage_preferred_depth,2);let q:super::LocalPrefs=serde_json::from_str("{}").unwrap();assert_eq!(q.usage_preferred_depth,3);}}

#[cfg(test)]
mod browser_recent_tests {
    use super::{BrowserRecentEntry, LocalPrefs};

    #[test]
    fn browser_recent_deserializes_legacy_strings() {
        let p: LocalPrefs = serde_json::from_str(r#"{"browserRecent":["C:\\a","D:\\b"]}"#).unwrap();
        assert_eq!(p.browser_recent.len(), 2, "got {:?}", p.browser_recent);
        assert_eq!(p.browser_recent[0].path, "C:\\a");
        assert_eq!(p.browser_recent[0].last_visit, 0);
    }

    #[test]
    fn browser_recent_roundtrips_objects() {
        let mut p = LocalPrefs::default();
        p.browser_recent = vec![BrowserRecentEntry::new("C:\\x".into(), 123)];
        let q: LocalPrefs = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(q.browser_recent, p.browser_recent);
    }
}

/// Runs before platform/window creation, never in drawing/input callbacks.
pub fn migrate_legacy()->Result<(),String>{
 if !crate::isolation::official_storage(){return Ok(());}
 #[cfg(windows)]{
  let config=std::path::PathBuf::from(std::env::var_os("APPDATA").ok_or("APPDATA unavailable")?).join("tools.findx.gui").join("findx2-gui-settings.json");
  if !settings_path().exists()&&config.exists(){
   // Validate typed settings BEFORE installing, but retain the complete raw JSON
   // (including unknown keys) and leave the source immutable.
   let _:FindxGuiSettings=serde_json::from_slice(&std::fs::read(&config).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
   crate::legacy_compat::import_settings(&config,&settings_path(),true,"findx2",&crate::isolation::official_index_path().to_string_lossy())?;
  }
  if !prefs_path().exists(){
   let profile=std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA unavailable")?).join("tools.findx.gui/EBWebView/Default/Local Storage/leveldb");
   let values=crate::legacy_compat::webview_values(&profile)?;
   if !values.is_empty(){let value=crate::legacy_compat::map_prefs(&values)?;let _:LocalPrefs=serde_json::from_value(value.clone()).map_err(|e|e.to_string())?;crate::legacy_compat::install_new(&prefs_path(),&value)?;}
  }
 }
 Ok(())
}
enum PrefWrite{Save(LocalPrefs),Barrier(std::sync::mpsc::SyncSender<()>)}
fn writer()->&'static std::sync::mpsc::Sender<PrefWrite>{
 static Q:std::sync::OnceLock<std::sync::mpsc::Sender<PrefWrite>>=std::sync::OnceLock::new();Q.get_or_init(||{let(tx,rx)=std::sync::mpsc::channel();std::thread::spawn(move||{for item in rx{match item{PrefWrite::Save(p)=>{if let Err(e)=save_prefs(&p){eprintln!("FindX preferences save failed: {e}");}},PrefWrite::Barrier(tx)=>{let _=tx.send(());}}}});tx})
}
pub fn enqueue_prefs(prefs:LocalPrefs){let _=writer().send(PrefWrite::Save(prefs));}
/// Called only AFTER the application event loop returns; no render-thread disk IO.
pub fn flush_queued_prefs(){let(tx,rx)=std::sync::mpsc::sync_channel(1);if writer().send(PrefWrite::Barrier(tx)).is_ok(){let _=rx.recv_timeout(std::time::Duration::from_secs(5));}}
