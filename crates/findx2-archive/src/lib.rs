#![allow(
    dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, unused_must_use,
    unused_unsafe, unused_doc_comments, deprecated, unreachable_patterns, unreachable_code, duplicate_macro_attributes,
    forgetting_copy_types,
    clippy::field_reassign_with_default, clippy::doc_lazy_continuation, clippy::manual_is_multiple_of,
    clippy::chunks_exact_to_as_chunks, clippy::type_complexity, clippy::too_many_arguments,
    clippy::unnecessary_cast, clippy::redundant_closure, clippy::useless_conversion,
    clippy::manual_div_ceil, clippy::needless_range_loop, clippy::needless_return,
    clippy::needless_borrow, clippy::unnecessary_map_or, clippy::unnecessary_sort_by,
    clippy::suspicious_open_options, clippy::extend_with_drain, clippy::ptr_arg,
    clippy::explicit_counter_loop, clippy::manual_clamp, clippy::derivable_impls,
    clippy::bool_assert_comparison, clippy::manual_is_ascii_check, clippy::cloned_ref_to_slice_refs,
    clippy::collapsible_if, clippy::single_char_add_str, clippy::manual_range_contains,
    clippy::useless_vec, clippy::drain_collect, clippy::useless_format, clippy::explicit_auto_deref,
    clippy::items_after_test_module, clippy::empty_line_after_doc_comments, clippy::manual_contains,
    clippy::redundant_locals, clippy::manual_inspect, clippy::single_match, clippy::byte_char_slices,
    clippy::identity_op, clippy::manual_ignore_case_cmp, clippy::clone_on_copy,
    clippy::manual_checked_ops, clippy::manual_str_repeat, clippy::manual_pattern_char_comparison,
    clippy::match_single_binding, clippy::needless_bool, clippy::collapsible_match,
    clippy::manual_repeat_n, clippy::let_and_return, clippy::possible_missing_else,
    clippy::question_mark, clippy::needless_borrows_for_generic_args, clippy::if_same_then_else,
    clippy::large_enum_variant, clippy::doc_overindented_list_items, clippy::manual_ok_err,
    clippy::incompatible_msrv, clippy::unused_unit, clippy::drop_non_drop, clippy::len_zero,
    clippy::unnecessary_min_or_max, clippy::assertions_on_constants, clippy::empty_line_after_outer_attr,
    clippy::manual_non_exhaustive, clippy::duplicated_attributes, clippy::option_map_unit_fn, clippy::manual_c_str_literals
)]
// 2.8.7 clippy -D warnings 基线：历史遗留低风险风格/测试 lint 集中豁免，新增逻辑仍需编译与测试通过。
//! Archive listing/extraction shared by the file-index service and the native
//! GUI preview.
//!
//! P1 scope: ZIP family (zip/jar/apk/jar/epub/msix/ipa/nupkg/…), TAR and
//! TAR.GZ. No native dependencies; 7z/RAR are a later optional component.
//! All listing is metadata-only (ZIP central directory / TAR headers); entry
//! contents are read only for the preview with hard size limits.

mod metadata;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use zip::ZipArchive;

pub use metadata::ArchiveMetadata;

/// Refuse to open absurdly large archives while bruteforce-scanning a disk.
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
/// Per-entry extraction cap (preview only).
pub const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
/// Listing cap; beyond this the listing is marked truncated.
pub const MAX_ENTRIES: usize = 100_000;
/// Total uncompressed cap for a single listing (a zip-bomb guard).
pub const MAX_TOTAL_UNCOMPRESSED: u64 = 2 * 1024 * 1024 * 1024;

/// Extensions handled by the archive catalog (Office files are handled by the
/// document index and intentionally excluded).
pub const ARCHIVE_EXTENSIONS: &[&str] = &[
    "zip",
    "jar",
    "war",
    "ear",
    "apk",
    "aab",
    "ipa",
    "xpi",
    "crx",
    "whl",
    "egg",
    "nupkg",
    "vsix",
    "msix",
    "appx",
    "appxbundle",
    "msixbundle",
    "epub",
    "cbz",
    "tar",
    "tgz",
];

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ArchiveEntry {
    /// Zip raw index (0 for tar entries).
    #[serde(default)]
    pub index: u32,
    /// Normalized path inside the archive (forward slashes).
    pub path: String,
    /// Basename (for search/display).
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    #[serde(default)]
    pub compressed: u64,
    /// Unix seconds (0 = unknown).
    #[serde(default)]
    pub mtime: u64,
    #[serde(default)]
    pub encrypted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ArchiveListing {
    /// "APK", "JAR", "EPUB", "MSIX", "IPA", "NUPKG", "ZIP", "TAR", …
    pub format: String,
    pub entries: Vec<ArchiveEntry>,
    /// Number of entries in the archive (before the listing cap).
    #[serde(default)]
    pub total_entries: usize,
    /// Some entries were omitted because of `MAX_ENTRIES`.
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub encrypted_entries: usize,
    #[serde(default)]
    pub metadata: ArchiveMetadata,
}

/// Whether a file name should be scanned for the archive entry catalog.
pub fn is_archive_name(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") {
        return true;
    }
    let ext = lower.rsplit('.').next().unwrap_or("");
    ARCHIVE_EXTENSIONS.contains(&ext)
}

pub fn extension_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Open a ZIP archive, transparently skipping a CRX header.
fn open_zip(path: &Path) -> Result<ZipArchive<File>, String> {
    let mut file = File::open(path).map_err(|e| format!("打开压缩包失败: {e}"))?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic).unwrap_or(0);
    file.seek(SeekFrom::Start(0)).ok();
    let mut offset = 0u64;
    if n == 4 && &magic == b"Cr24" {
        let mut head = [0u8; 12];
        file.seek(SeekFrom::Start(0)).ok();
        file.read_exact(&mut head)
            .map_err(|e| format!("读取 CRX 头失败: {e}"))?;
        let version = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
        let a = u32::from_le_bytes([head[8], head[9], head[10], head[11]]);
        offset = match version {
            3 => 12 + a as u64,
            2 => {
                let mut b = [0u8; 4];
                file.read_exact(&mut b)
                    .map_err(|e| format!("读取 CRX2 头失败: {e}"))?;
                let sig = u32::from_le_bytes(b);
                16 + a as u64 + sig as u64
            }
            _ => return Err(format!("不支持的 CRX 版本 {version}")),
        };
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("定位 CRX 内容失败: {e}"))?;
    }
    ZipArchive::new(file).map_err(|e| format!("解析 ZIP 失败: {e}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Container {
    Zip,
    Tar,
    TarGz,
}

fn sniff(path: &Path) -> Result<Container, String> {
    let mut f = File::open(path).map_err(|e| format!("打开压缩包失败: {e}"))?;
    let mut head = [0u8; 512];
    let n = f.read(&mut head).unwrap_or(0);
    if n >= 4
        && (&head[..4] == b"PK\x03\x04"
            || &head[..4] == b"PK\x05\x06"
            || &head[..4] == b"PK\x07\x08")
    {
        return Ok(Container::Zip);
    }
    if n >= 4 && &head[..4] == b"Cr24" {
        return Ok(Container::Zip);
    }
    if n >= 2 && head[0] == 0x1f && head[1] == 0x8b {
        return Ok(Container::TarGz);
    }
    if n >= 262 && &head[257..262] == b"ustar" {
        return Ok(Container::Tar);
    }
    let ext = extension_of(path);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if name.ends_with(".tar.gz") || ext == "tgz" {
        return Ok(Container::TarGz);
    }
    if ext == "tar" {
        return Ok(Container::Tar);
    }
    Err("不是受支持的压缩包（P1 支持 ZIP 家族 / TAR / TAR.GZ）".into())
}

fn normalize_path(name: &str) -> String {
    let mut s = name.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s.trim_start_matches('/').to_string()
}

fn basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

fn zip_time(dt: zip::DateTime) -> u64 {
    if !dt.is_valid() {
        return 0;
    }
    civil_to_unix(
        dt.year() as u32,
        dt.month() as u32,
        dt.day() as u32,
        dt.hour() as u32,
        dt.minute() as u32,
        dt.second() as u32,
    )
}

/// Howard Hinnant's days-from-civil; avoids a chrono/time dependency here.
fn civil_to_unix(y: u32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> u64 {
    let y = y as i64 - (m <= 2) as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = ((m + 9) % 12) as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe as i64 - 719468;
    (days * 86400 + hh as i64 * 3600 + mm as i64 * 60 + ss as i64).max(0) as u64
}

/// List an archive's entries and basic format metadata. Metadata-only; entry
/// contents are read solely for tiny signature files (mimetype/manifest).
pub fn list(path: &Path, max_entries: usize) -> Result<ArchiveListing, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("读取压缩包属性失败: {e}"))?;
    if meta.len() > MAX_ARCHIVE_BYTES {
        return Err(format!(
            "压缩包过大（{} MB > {} MB），跳过",
            meta.len() / 1_048_576,
            MAX_ARCHIVE_BYTES / 1_048_576
        ));
    }
    let container = sniff(path)?;
    match container {
        Container::Zip => list_zip(path, max_entries),
        Container::Tar => {
            let file = File::open(path).map_err(|e| format!("打开 TAR 失败: {e}"))?;
            list_tar(file, "TAR", max_entries)
        }
        Container::TarGz => {
            let file = File::open(path).map_err(|e| format!("打开 TAR.GZ 失败: {e}"))?;
            list_tar(flate2::read::GzDecoder::new(file), "TAR.GZ", max_entries)
        }
    }
}

fn list_zip(path: &Path, max_entries: usize) -> Result<ArchiveListing, String> {
    let mut zip = open_zip(path)?;
    let total = zip.len();
    let cap = max_entries.max(1).min(MAX_ENTRIES);
    let mut entries = Vec::with_capacity(total.min(cap));
    let mut names: Vec<String> = Vec::with_capacity(total.min(cap));
    let mut encrypted_entries = 0usize;
    let mut total_uncompressed = 0u64;
    let mut truncated = false;
    for i in 0..total {
        if entries.len() >= cap {
            truncated = true;
            break;
        }
        let f = match zip.by_index_raw(i) {
            Ok(f) => f,
            Err(e) => {
                if entries.is_empty() {
                    return Err(format!("读取 ZIP 目录失败: {e}"));
                }
                continue;
            }
        };
        let name = match f.name() {
            Ok(n) => n.into_owned(),
            Err(_) => String::from_utf8_lossy(f.name_raw()).into_owned(),
        };
        let path_norm = normalize_path(&name);
        if path_norm.is_empty() {
            continue;
        }
        let is_dir = f.is_dir();
        let enc = f.encrypted();
        if enc {
            encrypted_entries += 1;
        }
        total_uncompressed = total_uncompressed.saturating_add(f.size());
        entries.push(ArchiveEntry {
            index: i as u32,
            name: basename(&path_norm),
            path: path_norm.clone(),
            is_dir,
            size: f.size(),
            compressed: f.compressed_size(),
            mtime: f.last_modified().map(zip_time).unwrap_or(0),
            encrypted: enc,
        });
        names.push(path_norm.to_ascii_lowercase());
    }
    if total_uncompressed > MAX_TOTAL_UNCOMPRESSED {
        truncated = true;
    }

    let ext = extension_of(path);
    let mut format = if ext == "crx" {
        "CRX".to_string()
    } else {
        "ZIP".to_string()
    };
    let has = |n: &str| names.iter().any(|x| x == n);
    let apk = has("androidmanifest.xml") && (has("classes.dex") || has("resources.arsc"));
    let msix = has("appxmanifest.xml");
    let ipa = names
        .iter()
        .any(|n| n.starts_with("payload/") && n.ends_with(".app/info.plist"));
    let nupkg = names.iter().any(|n| n.ends_with(".nuspec"));
    let jar = has("meta-inf/manifest.mf");
    let mut epub = false;
    if let Ok(mut f) = zip.by_name("mimetype") {
        let mut s = String::new();
        let _ = f.by_ref().take(128).read_to_string(&mut s);
        epub = s.trim().eq_ignore_ascii_case("application/epub+zip");
    }
    format = if apk {
        "APK".into()
    } else if msix {
        if ext == "appx" || ext == "appxbundle" {
            "APPX".into()
        } else {
            "MSIX".into()
        }
    } else if ipa {
        "IPA".into()
    } else if epub {
        "EPUB".into()
    } else if nupkg {
        "NUPKG".into()
    } else if jar {
        "JAR".into()
    } else if ext == "jar" || ext == "war" || ext == "ear" {
        "JAR".into()
    } else {
        format
    };

    let metadata = metadata::extract(&mut zip, &format).unwrap_or_default();
    Ok(ArchiveListing {
        format,
        entries,
        total_entries: total,
        truncated,
        encrypted_entries,
        metadata,
    })
}

fn list_tar(
    mut reader: impl Read,
    format: &str,
    max_entries: usize,
) -> Result<ArchiveListing, String> {
    let cap = max_entries.max(1).min(MAX_ENTRIES);
    let mut archive = tar::Archive::new(&mut reader);
    let mut entries = Vec::new();
    let mut truncated = false;
    let mut total = 0usize;
    let mut total_uncompressed = 0u64;
    let iter = archive
        .entries()
        .map_err(|e| format!("读取 TAR 失败: {e}"))?;
    for ent in iter {
        total += 1;
        if entries.len() >= cap {
            truncated = true;
            break;
        }
        let ent = match ent {
            Ok(e) => e,
            Err(_) => continue,
        };
        let header = ent.header();
        let path = match ent.path() {
            Ok(p) => normalize_path(&p.to_string_lossy()),
            Err(_) => continue,
        };
        if path.is_empty() {
            continue;
        }
        let size = header.size().unwrap_or(0);
        total_uncompressed = total_uncompressed.saturating_add(size);
        entries.push(ArchiveEntry {
            index: 0,
            name: basename(&path),
            path,
            is_dir: header.entry_type().is_dir(),
            size,
            compressed: 0,
            mtime: header.mtime().unwrap_or(0),
            encrypted: false,
        });
    }
    if total_uncompressed > MAX_TOTAL_UNCOMPRESSED {
        truncated = true;
    }
    Ok(ArchiveListing {
        format: format.to_string(),
        entries,
        total_entries: total,
        truncated,
        encrypted_entries: 0,
        metadata: ArchiveMetadata::default(),
    })
}

/// Read one entry with a hard cap (preview only).
pub fn read_entry(path: &Path, entry: &ArchiveEntry, max_bytes: u64) -> Result<Vec<u8>, String> {
    if entry.is_dir {
        return Err("目录没有内容".into());
    }
    if entry.encrypted {
        return Err("该条目已加密，无法读取内容".into());
    }
    if entry.size > max_bytes {
        return Err(format!(
            "条目过大（{} MB > {} MB），不加载预览",
            entry.size / 1_048_576,
            max_bytes / 1_048_576
        ));
    }
    let container = sniff(path)?;
    match container {
        Container::Zip => {
            let mut zip = open_zip(path)?;
            let mut f = zip
                .by_index(entry.index as usize)
                .map_err(|e| format!("定位条目失败: {e}"))?;
            let mut out = Vec::with_capacity(f.size().min(max_bytes) as usize);
            f.by_ref()
                .take(max_bytes.saturating_add(1))
                .read_to_end(&mut out)
                .map_err(|e| format!("读取条目失败: {e}"))?;
            if out.len() as u64 > max_bytes {
                return Err("条目内容超过预览上限".into());
            }
            Ok(out)
        }
        Container::Tar | Container::TarGz => {
            let file = File::open(path).map_err(|e| format!("打开压缩包失败: {e}"))?;
            let reader: Box<dyn Read> = if container == Container::TarGz {
                Box::new(flate2::read::GzDecoder::new(file))
            } else {
                Box::new(file)
            };
            let mut archive = tar::Archive::new(reader);
            let iter = archive
                .entries()
                .map_err(|e| format!("读取 TAR 失败: {e}"))?;
            for ent in iter {
                let mut ent = match ent {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                let p = normalize_path(&ent.path().map_err(|e| e.to_string())?.to_string_lossy());
                if p != entry.path {
                    continue;
                }
                let mut out =
                    Vec::with_capacity(ent.header().size().unwrap_or(0).min(max_bytes) as usize);
                ent.by_ref()
                    .take(max_bytes.saturating_add(1))
                    .read_to_end(&mut out)
                    .map_err(|e| format!("读取条目失败: {e}"))?;
                if out.len() as u64 > max_bytes {
                    return Err("条目内容超过预览上限".into());
                }
                return Ok(out);
            }
            Err(format!("压缩包内找不到条目: {}", entry.path))
        }
    }
}

/// Extract an entry to `dest` with the same limits as [`read_entry`].
pub fn extract_entry(
    path: &Path,
    entry: &ArchiveEntry,
    dest: &Path,
    max_bytes: u64,
) -> Result<(), String> {
    let data = read_entry(path, entry, max_bytes)?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建临时目录失败: {e}"))?;
    }
    let mut f = File::create(dest).map_err(|e| format!("写入临时文件失败: {e}"))?;
    f.write_all(&data)
        .map_err(|e| format!("写入临时文件失败: {e}"))?;
    Ok(())
}

/// Read a small zip entry by name (metadata helpers).
pub(crate) fn read_zip_name(
    zip: &mut ZipArchive<File>,
    name: &str,
    max: u64,
) -> Result<Vec<u8>, String> {
    let mut f = zip.by_name(name).map_err(|_| format!("缺少 {name}"))?;
    let mut out = Vec::new();
    f.by_ref()
        .take(max.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| format!("读取 {name} 失败: {e}"))?;
    if out.len() as u64 > max {
        return Err(format!("{name} 超过读取上限"));
    }
    Ok(out)
}

/// Decode text bytes (UTF-8 → GB18030 → lossy) for entry previews.
pub fn decode_text(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let (cow, _, _) = encoding_rs::GB18030.decode(bytes);
    cow.into_owned()
}

/// Candidate extensions for the text preview (used by the GUI).
pub fn is_text_entry(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "txt"
            | "md"
            | "markdown"
            | "csv"
            | "log"
            | "ini"
            | "cfg"
            | "conf"
            | "json"
            | "json5"
            | "xml"
            | "yaml"
            | "yml"
            | "toml"
            | "html"
            | "htm"
            | "css"
            | "js"
            | "mjs"
            | "cjs"
            | "ts"
            | "jsx"
            | "tsx"
            | "rs"
            | "py"
            | "go"
            | "java"
            | "kt"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cs"
            | "swift"
            | "rb"
            | "php"
            | "lua"
            | "sh"
            | "bat"
            | "cmd"
            | "ps1"
            | "sql"
            | "gradle"
            | "properties"
            | "pro"
            | "plist"
            | "mf"
            | "nuspec"
    ) || name.eq_ignore_ascii_case("mimetype")
}

/// Candidate extensions for the image preview (used by the GUI).
pub fn is_image_entry(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "bmp" | "gif" | "webp" | "ico"
    )
}

/// A safe temp file name for an extracted entry (no path traversal).
pub fn temp_file_name(entry: &ArchiveEntry) -> String {
    let mut name: String = entry
        .name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    if name.is_empty() {
        name = "entry".into();
    }
    if name.len() > 120 {
        name.truncate(120);
    }
    name
}

/// Return a path-like display string for the archive entry.
pub fn entry_display(archive: &Path, entry: &ArchiveEntry) -> PathBuf {
    archive.join(&entry.path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_zip(path: &Path, names: &[&str]) {
        let mut z = zip::ZipWriter::new(File::create(path).unwrap());
        for n in names {
            z.start_file(*n, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(b"hello archive").unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn lists_and_reads_a_zip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.zip");
        make_zip(&p, &["docs/readme.txt", "img/logo.png"]);
        assert!(is_archive_name("a.zip"));
        assert!(is_archive_name("A.APK"));
        assert!(is_archive_name("x.tar.gz"));
        assert!(!is_archive_name("a.docx"));
        let l = list(&p, 100).unwrap();
        assert_eq!(l.format, "ZIP");
        assert_eq!(l.entries.len(), 2);
        assert!(l.entries.iter().any(|e| e.path == "docs/readme.txt"));
        let e = l.entries.iter().find(|e| e.name == "readme.txt").unwrap();
        assert_eq!(read_entry(&p, e, 1024).unwrap(), b"hello archive");
    }

    #[test]
    fn detects_apk_by_manifest_and_dex() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("app.apk");
        make_zip(&p, &["AndroidManifest.xml", "classes.dex", "res/x.png"]);
        let l = list(&p, 100).unwrap();
        assert_eq!(l.format, "APK");
    }

    #[test]
    fn text_and_image_helpers() {
        assert!(is_text_entry("a/README.MD"));
        assert!(is_image_entry("a/logo.PNG"));
        assert!(!is_text_entry("a/classes.dex"));
        let e = ArchiveEntry {
            name: "a:b?.txt".into(),
            ..Default::default()
        };
        assert_eq!(temp_file_name(&e), "a_b_.txt");
    }
}
