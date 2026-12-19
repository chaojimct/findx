//! W4 内容构建侧 bulk 直读调度：类型阈值、灰开关、按卷缓存读取器。
//!
//! 开关：`FINDX_BULK_READ=0|off|false` 关闭；其余（默认，2.8.1 起 A/B 达标后默认开）开启。
//! 阈值：`FINDX_BULK_MAX_MB_CODE`（2）/ `..._DATA`（4）/ `..._WEB`（16）/ `..._DOC`（100）。
//! 拥挤目录：`FINDX_BULK_CROWDED_MIN`（500）/ `FINDX_BULK_CROWDED_RATIO`（90，百分比）。

use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtClass {
    Code,
    Data,
    WebText,
    Document,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
pub struct BulkThresholds {
    pub code_bytes: u64,
    pub data_bytes: u64,
    pub web_bytes: u64,
    pub doc_bytes: u64,
    pub crowded_min: usize,
    pub crowded_pct: u8,
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default)
}

impl BulkThresholds {
    pub fn from_env() -> Self {
        Self {
            code_bytes: env_u64("FINDX_BULK_MAX_MB_CODE", 2) * 1024 * 1024,
            data_bytes: env_u64("FINDX_BULK_MAX_MB_DATA", 4) * 1024 * 1024,
            web_bytes: env_u64("FINDX_BULK_MAX_MB_WEB", 16) * 1024 * 1024,
            doc_bytes: env_u64("FINDX_BULK_MAX_MB_DOC", 100) * 1024 * 1024,
            crowded_min: env_u64("FINDX_BULK_CROWDED_MIN", 500) as usize,
            crowded_pct: env_u64("FINDX_BULK_CROWDED_RATIO", 90).min(100) as u8,
        }
    }

    pub fn limit_for(&self, ext: &str) -> u64 {
        match classify_ext(ext) {
            ExtClass::Code => self.code_bytes,
            ExtClass::Data => self.data_bytes,
            ExtClass::WebText => self.web_bytes,
            ExtClass::Document => self.doc_bytes,
            ExtClass::Unknown => self.code_bytes,
        }
    }
}

pub fn classify_ext(ext_lower: &str) -> ExtClass {
    match ext_lower {
        "rs" | "py" | "pyi" | "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" | "jsx" | "tsx"
        | "go" | "java" | "kt" | "kts" | "c" | "h" | "hpp" | "hxx" | "cpp" | "cc" | "cxx"
        | "cs" | "swift" | "rb" | "php" | "lua" | "r" | "pl" | "pm" | "sh" | "bash" | "zsh"
        | "fish" | "ps1" | "psm1" | "psd1" | "bat" | "cmd" | "scala" | "groovy" | "dart"
        | "hs" | "erl" | "ex" | "exs" | "ml" | "fs" | "fsx" | "jl" | "nim" | "zig" | "v" | "sv"
        | "vue" | "svelte" | "astro" | "css" | "scss" | "less" | "sass" => ExtClass::Code,
        "json" | "json5" | "xml" | "yaml" | "yml" | "toml" | "csv" | "sql" | "proto"
        | "graphql" | "gql" | "ini" | "cfg" | "env" | "properties" | "lock" | "tex" | "bib" => {
            ExtClass::Data
        }
        "txt" | "md" | "markdown" | "text" | "log" | "html" | "htm" | "xhtml" | "rst" | "adoc"
        | "org" | "diff" | "patch" | "makefile" | "dockerfile" => ExtClass::WebText,
        "pdf" | "docx" | "docm" | "dotx" | "dotm" | "xlsx" | "xlsm" | "xltx" | "xltm" | "xls"
        | "xlsb" | "ods" | "odt" | "odp" | "otp" | "pptx" | "pptm" | "potx" | "potm" | "ppsx"
        | "ppsm" | "doc" | "ppt" | "rtf" | "msg" => ExtClass::Document,
        _ => ExtClass::Unknown,
    }
}

/// 是否 bulk 开关开启（默认开；`FINDX_BULK_READ=0/off/false` 关）。
pub fn bulk_enabled() -> bool {
    !matches!(
        std::env::var("FINDX_BULK_READ").as_deref().map(str::trim),
        Ok("0") | Ok("off") | Ok("false") | Ok("OFF") | Ok("FALSE")
    )
}

/// 是否支持「整文件读入内存后直接抽取」的纯文本类型（富格式/图片必须回退路径抽取）。
pub fn bytes_extractable(ext_lower: &str) -> bool {
    !crate::extract::is_rich_ext(ext_lower)
        && !crate::ocr::IMAGE_EXTENSIONS.iter().any(|e| *e == ext_lower)
}

/// 从路径取盘符根（如 `D:\`）；非盘符路径返回 None（UNC/Unix 自动禁用 bulk）。
pub fn drive_root(path: &str) -> Option<String> {
    let b = path.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
    {
        Some(format!("{}:\\", (b[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

pub enum BulkFetch {
    Read(Vec<u8>),
    Fallback(&'static str),
}

pub struct BulkSession {
    pub enabled: bool,
    pub thresholds: BulkThresholds,
    #[cfg(windows)]
    readers: Mutex<HashMap<String, Option<std::sync::Arc<findx2_windows::BulkReader>>>>,
    #[cfg(not(windows))]
    _p: (),
}

impl BulkSession {
    pub fn new() -> Self {
        Self {
            enabled: bulk_enabled(),
            thresholds: BulkThresholds::from_env(),
            #[cfg(windows)]
            readers: Mutex::new(HashMap::new()),
            #[cfg(not(windows))]
            _p: (),
        }
    }

    pub fn max_bytes_for(&self, path: &str) -> u64 {
        let ext = std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        self.thresholds.limit_for(&ext)
    }

    /// 尝试 bulk 直读。任何不受支持场景返回 `Fallback(reason)`，由调用方走原路径。
    #[cfg(windows)]
    pub fn fetch(
        &self,
        volume_root: &str,
        frn: u64,
        path: &str,
        size: u64,
        attrs: u32,
        mtime: u64,
    ) -> BulkFetch {
        if !self.enabled {
            return BulkFetch::Fallback("switch_off");
        }
        let ext = std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !bytes_extractable(&ext) {
            return BulkFetch::Fallback("rich_or_image");
        }
        let reader = {
            let mut guard = self.readers.lock().unwrap_or_else(|e| e.into_inner());
            let key = volume_root.to_ascii_uppercase();
            if !guard.contains_key(&key) {
                let r = std::sync::Arc::new(findx2_windows::BulkReader::open(volume_root));
                let r = if r.mode() == findx2_windows::BulkMode::Disabled {
                    None
                } else {
                    Some(r)
                };
                guard.insert(key.clone(), r);
            }
            guard.get(&key).cloned()
        };
        let Some(reader) = reader.flatten() else {
            return BulkFetch::Fallback("volume_disabled");
        };
        // 索引/PlanItem 的 mtime 是 Unix 秒；bulk 安全门用 FILETIME（100ns）。
        let mtime_ft = if mtime == 0 {
            0
        } else {
            mtime.saturating_mul(10_000_000).saturating_add(116_444_736_000_000_000)
        };
        let now_ft = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() * 10_000_000 + 116_444_736_000_000_000)
            .unwrap_or(0);
        let max_bytes = self.max_bytes_for(path);
        match reader.read_file(frn, size, attrs, mtime_ft, now_ft, max_bytes) {
            findx2_windows::BulkOutcome::Read(buf) => BulkFetch::Read(buf),
            findx2_windows::BulkOutcome::Fallback(r) => BulkFetch::Fallback(r),
        }
    }

    #[cfg(not(windows))]
    pub fn fetch(
        &self,
        _volume_root: &str,
        _frn: u64,
        _path: &str,
        _size: u64,
        _attrs: u32,
        _mtime: u64,
    ) -> BulkFetch {
        BulkFetch::Fallback("platform")
    }
}

impl Default for BulkSession {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_by_class_and_configurable() {
        let th = BulkThresholds::from_env();
        assert_eq!(th.limit_for("rs"), th.code_bytes);
        assert_eq!(th.limit_for("json"), th.data_bytes);
        assert_eq!(th.limit_for("md"), th.web_bytes);
        assert_eq!(th.limit_for("pdf"), th.doc_bytes);
        assert_eq!(classify_ext("RS"), ExtClass::Unknown, "扩展名由调用方保证小写");
        assert!(bytes_extractable("rs"));
        assert!(bytes_extractable("md"));
        assert!(!bytes_extractable("pdf"));
        assert!(!bytes_extractable("docx"));
        assert!(!bytes_extractable("png"));
    }

    #[test]
    fn drive_root_only_for_drive_letters() {
        assert_eq!(drive_root(r"D:\a\b.txt").as_deref(), Some("D:\\"));
        assert_eq!(drive_root(r"c:/x").as_deref(), Some("C:\\"));
        assert!(drive_root(r"\\server\share\a.txt").is_none());
        assert!(drive_root("/home/a").is_none());
    }
}