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

/// 从 `FileEntry.attrs` 打包格式还原 Win32 `FILE_ATTRIBUTE_*` 提示位。
///
/// 索引条目的 attrs 低 8 位是 Windows 属性（已清掉与内部目录/删除位冲突的 bit0/bit5），
/// bits[8..15] 是扩展名哈希，bit30 是内部 `ATTR_REPARSE`。不能把整个 u32 直接交给按
/// 原始 `FILE_ATTRIBUTE_*` 语义检查的 BulkReader，否则扩展名哈希里的 0x200/0x400/0x800/
/// 0x4000 等随机位会让绝大多数普通文件被误判成 compressed/encrypted/sparse/reparse。
/// 压缩/加密/稀疏/离线等位不在打包格式里，由 BulkReader 打开句柄后用实时属性复核。
pub fn win_attrs_from_packed(packed: u32) -> u32 {
    let mut win = packed & 0xFF;
    // 打包格式中 bit0=ATTR_IS_DIR（对应 READONLY 位）、bit5=ATTR_DELETED（对应 ARCHIVE 位），
    // 对活文件都不是真实的 Windows 属性。
    win &= !(0x01 | 0x20);
    if packed & (1 << 30) != 0 {
        win |= 0x400; // FILE_ATTRIBUTE_REPARSE_POINT
    }
    win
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

/// 批量预取请求：`key` 为调用方批次内下标，路径/属性来自索引规划项。
pub struct PrefetchRequest<'a> {
    pub key: usize,
    pub path: &'a str,
    pub frn: u64,
    pub size: u64,
    pub attrs: u32,
    pub mtime: u64,
}

/// 本会话已打开的卷读取器上的 MFT `$DATA` 直读累计统计（验收诊断用）。
/// `active_volumes` 是成功加载 MFT 缓存并启用 raw 直读的卷数；`volumes` 是已打开读取器的卷数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MftRawStats {
    pub volumes: usize,
    pub active_volumes: usize,
    pub cache_entries: usize,
    pub raw_reads: u64,
    pub raw_fallbacks: u64,
}

impl MftRawStats {
    pub fn merge(&mut self, other: MftRawStats) {
        self.volumes += other.volumes;
        self.active_volumes += other.active_volumes;
        self.cache_entries += other.cache_entries;
        self.raw_reads += other.raw_reads;
        self.raw_fallbacks += other.raw_fallbacks;
    }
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

    #[cfg(windows)]
    pub fn mft_raw_stats(&self) -> MftRawStats {
        let guard = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = MftRawStats::default();
        for reader in guard.values().flatten() {
            out.volumes += 1;
            if reader.mft_raw_enabled() {
                out.active_volumes += 1;
            }
            out.cache_entries += reader.mft_cache_entries();
            out.raw_reads += reader.mft_raw_reads();
            out.raw_fallbacks += reader.mft_raw_fallbacks();
        }
        out
    }

    #[cfg(not(windows))]
    pub fn mft_raw_stats(&self) -> MftRawStats {
        MftRawStats::default()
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
    fn reader_for(&self, volume_root: &str) -> Option<std::sync::Arc<findx2_windows::BulkReader>> {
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
        guard.get(&key).cloned().flatten()
    }

    /// 预取预算内挑选请求下标：单个超大文件跳过但不阻塞后续小文件（旧的 `break`
    /// 会让 LCN 顺序里排在前面的一个大文件把整批小文件的预取全部挡掉）。
    fn select_prefetch_indices(
        candidates: impl IntoIterator<Item = (usize, u64)>,
        budget: u64,
    ) -> Vec<usize> {
        let mut selected = Vec::new();
        let mut total = 0u64;
        for (idx, size) in candidates {
            if size == 0 || total.saturating_add(size) > budget {
                continue;
            }
            total += size;
            selected.push(idx);
        }
        selected
    }

    /// 一批纯文本小文件的顺序预取：按卷合并成连续物理区段一次大块读，返回
    /// `key -> bytes`；未命中的条目由调用方走 `fetch`（保留原有回退原因与统计）。
    #[cfg(windows)]
    pub fn prefetch(&self, reqs: &[PrefetchRequest<'_>]) -> HashMap<usize, Vec<u8>> {
        let mut out = HashMap::new();
        if !self.enabled || reqs.is_empty() {
            return out;
        }
        let now_ft = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() * 10_000_000 + 116_444_736_000_000_000)
            .unwrap_or(0);
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, req) in reqs.iter().enumerate() {
            if req.size == 0 {
                continue;
            }
            let ext = std::path::Path::new(req.path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            if !bytes_extractable(&ext) {
                continue;
            }
            if let Some(root) = drive_root(req.path) {
                groups.entry(root.to_ascii_uppercase()).or_default().push(i);
            }
        }
        // 预算从 64MiB 提到 512MiB（与 findx2-windows 的 MFT 预取上限对齐）：
        // 阶段0 1024 批的平均纯文本字节接近 256MiB，旧预算只预取前 1/4 批，
        // 其余文件仍走逐文件随机读；提取与预取现已双缓冲重叠，整批预取的成本
        // 被当前批的抽取/入库掩盖。
        const BATCH_PREFETCH_BUDGET: u64 = findx2_windows::MFT_PREFETCH_BUDGET_BYTES;
        for (root, idxs) in groups {
            let Some(reader) = self.reader_for(&root) else {
                continue;
            };
            let selected = BulkSession::select_prefetch_indices(
                idxs.into_iter().map(|i| (i, reqs[i].size)),
                BATCH_PREFETCH_BUDGET,
            );
            let mut prep = Vec::new();
            let mut keys = Vec::new();
            for i in selected {
                let req = &reqs[i];
                let mtime_ft = if req.mtime == 0 {
                    0
                } else {
                    req.mtime
                        .saturating_mul(10_000_000)
                        .saturating_add(116_444_736_000_000_000)
                };
                prep.push(findx2_windows::BulkPrefetchReq {
                    frn: req.frn,
                    size: req.size,
                    attrs: win_attrs_from_packed(req.attrs),
                    mtime_ft,
                    max_bytes: self.max_bytes_for(req.path),
                });
                keys.push(req.key);
            }
            if prep.is_empty() {
                continue;
            }
            let got = reader.prefetch_mft(&prep, now_ft);
            for (slot, key) in got.into_iter().zip(keys) {
                if let Some(bytes) = slot {
                    out.insert(key, bytes);
                }
            }
        }
        out
    }

    #[cfg(not(windows))]
    pub fn prefetch(&self, _reqs: &[PrefetchRequest<'_>]) -> HashMap<usize, Vec<u8>> {
        HashMap::new()
    }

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
        let Some(reader) = self.reader_for(volume_root) else {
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
    fn mft_raw_stats_merge_sums_all_fields() {
        let mut a = MftRawStats {
            volumes: 1,
            active_volumes: 1,
            cache_entries: 10,
            raw_reads: 7,
            raw_fallbacks: 2,
        };
        let b = MftRawStats {
            volumes: 2,
            active_volumes: 0,
            cache_entries: 3,
            raw_reads: 0,
            raw_fallbacks: 5,
        };
        a.merge(b);
        assert_eq!(
            a,
            MftRawStats {
                volumes: 3,
                active_volumes: 1,
                cache_entries: 13,
                raw_reads: 7,
                raw_fallbacks: 7,
            }
        );
        // 新建会话尚未打开读取器时统计为零。
        assert_eq!(BulkSession::new().mft_raw_stats(), MftRawStats::default());
    }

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

    #[test]
    fn prefetch_selection_skips_oversized_item_without_blocking_later_files() {
        let selected = BulkSession::select_prefetch_indices(
            [
                (0usize, 0u64),
                (1, 60),
                (2, 50),
                (3, 30),
                (4, 10),
            ],
            100,
        );
        // 0 字节不计；1(60) 入选；2(50) 超预算跳过但不能 break，3(30) 和 4(10) 仍应入选。
        assert_eq!(selected, vec![1, 3, 4]);
    }

    #[test]
    fn packed_attrs_maps_only_real_win32_hint_bits() {
        // 0xaf00 / 0x2200 / 0xa00 都是索引打包格式（含 ext_hash），不能带出压缩/加密/稀疏位。
        for packed in [0xaf00u32, 0x2200, 0xa00, 0xff00] {
            let win = win_attrs_from_packed(packed);
            assert_eq!(win & 0x0000_0e00, 0, "ext_hash 不得映射成 sparse/reparse/compressed");
            assert_eq!(win & 0x0000_4000, 0, "ext_hash 不得映射成 encrypted");
        }
        // 0x4000d000 是带内部 REPARSE 位的真实样例（OneDrive 云目录），只应还原 reparse 位。
        assert_eq!(win_attrs_from_packed(0x4000_d000) & 0x400, 0x400);
        // 内部 reparse 位与低字节真实 Windows 位要保留；内部目录/删除位不能伪装成 READONLY/ARCHIVE。
        let win = win_attrs_from_packed((1 << 30) | 0x0012 | 0x01 | 0x20);
        assert_eq!(win & 0x400, 0x400);
        assert_eq!(win & 0x2, 0x2);
        assert_eq!(win & 0x1, 0);
        assert_eq!(win & 0x20, 0);
        assert_eq!(win_attrs_from_packed(0), 0);
    }
}