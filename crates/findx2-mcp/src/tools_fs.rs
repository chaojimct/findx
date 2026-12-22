//! X4 文件系统读写/定位工具：给 AI 直接看文件、列目录、查元数据、找最近修改、打开或定位文件。
//!
//! 全部为只读查询（`open_item` / `show_in_folder` 只调用系统壳层打开/定位，不改文件），
//! 参数里的路径必须是已存在的本地路径；不会越过权限直接读无权访问的文件。

use crate::tool::{Tool, ToolContext, ToolError, ToolResult, ToolTier};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn path_arg(args: &Value) -> Result<&str, ToolError> {
    args.get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ToolError::invalid_params("缺少必填参数 path（字符串）"))
}

fn is_hidden(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x2 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

fn entry_json(path: &Path, meta: &fs::Metadata) -> Value {
    let is_dir = meta.is_dir();
    json!({
        "name": path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        "path": path_str(path),
        "is_dir": is_dir,
        "is_file": meta.is_file(),
        "size": if is_dir { Value::Null } else { json!(meta.len()) },
        "mtime": meta.modified().ok().map(unix_secs),
    })
}

/// `read_file_text`：读取文本文件内容（支持分块与 UTF-16 BOM 解码）。
pub struct ReadFileText;

impl Tool for ReadFileText {
    fn name(&self) -> &'static str {
        "read_file_text"
    }

    fn description(&self) -> &'static str {
        "读取本地文本文件内容（UTF-8 / UTF-16 BOM）。适合看配置、日志、代码、txt/md 等；\
         默认最多读 256 KB，可用 start_byte + max_bytes 分块继续读，返回 truncated 表示是否还有剩余。\
         二进制或超大文件会被截断，不会一次读入整个大文件。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "本地文件路径" },
                "max_bytes": { "type": "integer", "description": "最多读取字节数，默认 262144（256 KB），最大 8388608（8 MB）", "minimum": 1, "maximum": 8388608, "default": 262144 },
                "start_byte": { "type": "integer", "description": "起始字节偏移，默认 0（续读时传上次 start_byte + bytes_read）", "minimum": 0, "default": 0 }
            },
            "required": ["path"]
        })
    }

    fn call(&self, _ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let path = PathBuf::from(path_arg(args)?);
        let meta = fs::metadata(&path)
            .map_err(|e| ToolError::invalid_params(format!("无法访问 {}: {e}", path.display())))?;
        if meta.is_dir() {
            return Err(ToolError::invalid_params(format!(
                "{} 是目录；列目录请用 list_folder / list_files",
                path.display()
            )));
        }
        let size = meta.len();
        let max_bytes = args
            .get("max_bytes")
            .and_then(|v| v.as_u64())
            .unwrap_or(262_144)
            .clamp(1, 8 * 1024 * 1024);
        let start = args.get("start_byte").and_then(|v| v.as_u64()).unwrap_or(0);
        let mut file = File::open(&path)
            .map_err(|e| ToolError::invalid_params(format!("打开失败 {}: {e}", path.display())))?;
        if start > 0 {
            file.seek(SeekFrom::Start(start)).map_err(|e| {
                ToolError::invalid_params(format!("定位失败 {}+{start}: {e}", path.display()))
            })?;
        }
        let to_read = size.saturating_sub(start).min(max_bytes);
        let mut buf = vec![0u8; to_read as usize];
        file.read_exact(&mut buf).map_err(|e| {
            ToolError::invalid_params(format!("读取失败 {}+{start}: {e}", path.display()))
        })?;

        let (encoding, text) = if start == 0 && buf.starts_with(&[0xFF, 0xFE]) {
            ("utf-16le", decode_utf16(&buf[2..], true))
        } else if start == 0 && buf.starts_with(&[0xFE, 0xFF]) {
            ("utf-16be", decode_utf16(&buf[2..], false))
        } else {
            ("utf-8", String::from_utf8_lossy(&buf).into_owned())
        };
        let truncated = start + to_read < size;
        Ok(json!({
            "path": path_str(&path),
            "size": size,
            "mtime": meta.modified().ok().map(unix_secs),
            "encoding": encoding,
            "start_byte": start,
            "bytes_read": to_read,
            "truncated": truncated,
            "remaining_bytes": size.saturating_sub(start + to_read),
            "content": text,
        }))
    }
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| {
            if little_endian {
                u16::from_le_bytes([c[0], c[1]])
            } else {
                u16::from_be_bytes([c[0], c[1]])
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

/// `list_folder`：列目录的直接子项（分页、稳定排序）。
pub struct ListFolder;

impl Tool for ListFolder {
    fn name(&self) -> &'static str {
        "list_folder"
    }

    fn description(&self) -> &'static str {
        "列出指定文件夹的直接子文件和子目录（不递归）。返回每项名称、路径、是否目录、大小与修改时间；\
         目录在前、文件在后，各自按名称不区分大小写排序；支持 limit/offset 分页。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "目录路径" },
                "limit": { "type": "integer", "description": "返回条数上限，默认 200，最大 1000", "minimum": 1, "maximum": 1000, "default": 200 },
                "offset": { "type": "integer", "description": "分页偏移，默认 0", "minimum": 0, "default": 0 }
            },
            "required": ["path"]
        })
    }

    fn call(&self, _ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let dir = PathBuf::from(path_arg(args)?);
        let rd = fs::read_dir(&dir).map_err(|e| {
            ToolError::invalid_params(format!("无法读取目录 {}: {e}", dir.display()))
        })?;
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(200)
            .clamp(1, 1000) as usize;
        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

        let mut rows: Vec<(bool, String, PathBuf, fs::Metadata)> = Vec::new();
        for ent in rd.flatten() {
            let p = ent.path();
            let meta = match fs::metadata(&p) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            rows.push((meta.is_dir(), name, p, meta));
        }
        rows.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
                .then_with(|| a.1.cmp(&b.1))
        });
        let total = rows.len();
        let items: Vec<Value> = rows
            .iter()
            .skip(offset)
            .take(limit)
            .map(|(_, _, p, m)| entry_json(p, m))
            .collect();
        Ok(json!({
            "path": path_str(&dir),
            "total": total,
            "count": items.len(),
            "offset": offset,
            "limit": limit,
            "has_more": offset + items.len() < total,
            "entries": items,
        }))
    }
}

/// `list_files`：列目录下的文件（可递归、可按扩展名/名称过滤）。
pub struct ListFiles;

impl Tool for ListFiles {
    fn name(&self) -> &'static str {
        "list_files"
    }

    fn description(&self) -> &'static str {
        "列出某个文件夹下的文件（默认只列当前层；recursive=true 时最多下探 max_depth 层，不跟随符号链接目录）。\
         可用 pattern 按文件名子串（不区分大小写）过滤或 ext 按扩展名过滤；返回路径、大小、修改时间，分页返回。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "起始目录路径" },
                "recursive": { "type": "boolean", "description": "是否递归子目录，默认 false", "default": false },
                "max_depth": { "type": "integer", "description": "递归最大深度（recursive=true 时生效），默认 4，最大 16", "minimum": 0, "maximum": 16, "default": 4 },
                "pattern": { "type": "string", "description": "可选：文件名子串过滤（不区分大小写）" },
                "ext": { "type": "string", "description": "可选：扩展名过滤（如 pdf / txt，不带点）" },
                "limit": { "type": "integer", "description": "返回条数上限，默认 200，最大 1000", "minimum": 1, "maximum": 1000, "default": 200 },
                "offset": { "type": "integer", "description": "分页偏移，默认 0", "minimum": 0, "default": 0 }
            },
            "required": ["path"]
        })
    }

    fn call(&self, _ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let root = PathBuf::from(path_arg(args)?);
        let meta = fs::metadata(&root).map_err(|e| {
            ToolError::invalid_params(format!("无法访问 {}: {e}", root.display()))
        })?;
        if !meta.is_dir() {
            return Err(ToolError::invalid_params(format!(
                "{} 不是目录",
                root.display()
            )));
        }
        let recursive = args.get("recursive").and_then(|v| v.as_bool()).unwrap_or(false);
        let max_depth = args
            .get("max_depth")
            .and_then(|v| v.as_u64())
            .unwrap_or(4)
            .min(16) as usize;
        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .map(|s| s.to_lowercase());
        let ext_filter = args
            .get("ext")
            .and_then(|v| v.as_str())
            .map(|s| s.trim_start_matches('.').to_lowercase());
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(200)
            .clamp(1, 1000) as usize;
        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

        const MAX_SCANNED: usize = 200_000;
        let mut stack: Vec<(PathBuf, usize)> = vec![(root.clone(), 0)];
        let mut scanned = 0usize;
        let mut truncated_scan = false;
        let mut matched: Vec<(PathBuf, fs::Metadata)> = Vec::new();
        while let Some((dir, depth)) = stack.pop() {
            let rd = match fs::read_dir(&dir) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let mut children: Vec<(PathBuf, bool)> = Vec::new();
            for ent in rd.flatten() {
                scanned += 1;
                if scanned > MAX_SCANNED {
                    truncated_scan = true;
                    break;
                }
                let p = ent.path();
                let ft = match ent.file_type() {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                // 不跟随符号链接/联接点，避免环与越界。
                if ft.is_symlink() {
                    continue;
                }
                children.push((p, ft.is_dir()));
            }
            if truncated_scan {
                break;
            }
            children.sort_by(|a, b| a.0.cmp(&b.0));
            for (p, is_dir) in children.into_iter().rev() {
                if is_dir {
                    if recursive && depth < max_depth {
                        stack.push((p, depth + 1));
                    }
                    continue;
                }
                let name_l = p
                    .file_name()
                    .map(|s| s.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                if let Some(pat) = pattern.as_deref() {
                    if !name_l.contains(pat) {
                        continue;
                    }
                }
                if let Some(ext) = ext_filter.as_deref() {
                    let this_ext = p
                        .extension()
                        .map(|s| s.to_string_lossy().to_lowercase())
                        .unwrap_or_default();
                    if this_ext != ext {
                        continue;
                    }
                }
                let m = match fs::metadata(&p) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                matched.push((p, m));
            }
        }
        let total = matched.len();
        let files: Vec<Value> = matched
            .iter()
            .skip(offset)
            .take(limit)
            .map(|(p, m)| {
                let mut v = entry_json(p, m);
                v["ext"] = json!(p
                    .extension()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default());
                v
            })
            .collect();
        Ok(json!({
            "path": path_str(&root),
            "recursive": recursive,
            "scanned": scanned,
            "scan_truncated": truncated_scan,
            "total": total,
            "count": files.len(),
            "offset": offset,
            "limit": limit,
            "has_more": offset + files.len() < total,
            "files": files,
        }))
    }
}

/// `get_file_info`：文件或目录的元数据。
pub struct GetFileInfo;

impl Tool for GetFileInfo {
    fn name(&self) -> &'static str {
        "get_file_info"
    }

    fn description(&self) -> &'static str {
        "查询一个文件或目录的元数据：是否存在、文件/目录/符号链接、大小（字节）、修改/创建/访问时间（Unix 秒）、\
         只读与隐藏属性、扩展名、父目录。只读不修改。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "文件或目录路径" }
            },
            "required": ["path"]
        })
    }

    fn call(&self, _ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let path = PathBuf::from(path_arg(args)?);
        let sym = fs::symlink_metadata(&path).map_err(|e| {
            ToolError::invalid_params(format!("无法访问 {}: {e}", path.display()))
        })?;
        let meta = if sym.file_type().is_symlink() {
            fs::metadata(&path).unwrap_or(sym.clone())
        } else {
            sym.clone()
        };
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(json!({
            "path": path_str(&path),
            "name": name,
            "extension": path.extension().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default(),
            "parent": path.parent().map(path_str),
            "exists": true,
            "is_dir": meta.is_dir(),
            "is_file": meta.is_file(),
            "is_symlink": sym.file_type().is_symlink(),
            "size": meta.len(),
            "modified": meta.modified().ok().map(unix_secs),
            "created": meta.created().ok().map(unix_secs),
            "accessed": meta.accessed().ok().map(unix_secs),
            "readonly": meta.permissions().readonly(),
            "hidden": is_hidden(&meta),
        }))
    }
}

/// `recent_files`：按索引的修改时间倒序列出最近修改的文件。
pub struct RecentFiles;

impl Tool for RecentFiles {
    fn name(&self) -> &'static str {
        "recent_files"
    }

    fn description(&self) -> &'static str {
        "按修改时间倒序列出最近 N 天内修改过的文件（走 FindX 索引，速度快）。\
         可用 folder 限定目录前缀，days 默认 7，limit 默认 50（最大 500）。如索引服务未运行会返回服务不可用错误。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "days": { "type": "integer", "description": "最近多少天，默认 7，最大 3650", "minimum": 1, "maximum": 3650, "default": 7 },
                "limit": { "type": "integer", "description": "返回条数上限，默认 50，最大 500", "minimum": 1, "maximum": 500, "default": 50 },
                "offset": { "type": "integer", "description": "分页偏移，默认 0", "minimum": 0, "default": 0 },
                "folder": { "type": "string", "description": "可选：只返回该目录前缀下的文件" }
            },
            "required": []
        })
    }

    fn call(&self, ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let days = args
            .get("days")
            .and_then(|v| v.as_u64())
            .unwrap_or(7)
            .clamp(1, 3650);
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(50)
            .clamp(1, 500) as usize;
        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let folder = args
            .get("folder")
            .and_then(|v| v.as_str())
            .map(|s| s.trim_end_matches(['\\', '/']).to_lowercase());
        let now = unix_secs(SystemTime::now());
        let cutoff = now.saturating_sub(days.saturating_mul(86_400));
        let fetch = (offset + limit).saturating_mul(4).clamp(limit, 500);
        let hits = ctx
            .backend
            .search("sort:modified:desc", fetch, 0)
            .map_err(ToolError::service_unavailable)?;
        let mut items: Vec<Value> = Vec::new();
        let mut total = 0usize;
        for h in hits.iter().filter(|h| !h.is_directory) {
            if h.mtime < cutoff {
                continue;
            }
            if let Some(prefix) = folder.as_deref() {
                if !h.path.to_lowercase().starts_with(prefix) {
                    continue;
                }
            }
            total += 1;
            if total > offset && items.len() < limit {
                items.push(json!({
                    "name": h.name,
                    "path": h.path,
                    "size": h.size,
                    "mtime": h.mtime,
                    "age_seconds": now.saturating_sub(h.mtime),
                    "entry_idx": h.entry_idx,
                }));
            }
        }
        Ok(json!({
            "days": days,
            "cutoff_unix": cutoff,
            "folder": folder,
            "count": items.len(),
            "offset": offset,
            "limit": limit,
            "has_more": items.len() == limit,
            "total": total,
            "files": items,
        }))
    }
}

/// `open_item`：用系统默认程序打开文件/目录。
pub struct OpenItem;

impl Tool for OpenItem {
    fn name(&self) -> &'static str {
        "open_item"
    }

    fn description(&self) -> &'static str {
        "用系统默认程序打开一个已存在的文件或文件夹（只读查看，不修改文件内容）。\
         仅在用户明确要求打开/查看某个文件时调用；路径不存在会报错。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Plan
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "要打开的文件或目录路径" }
            },
            "required": ["path"]
        })
    }

    fn call(&self, _ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let path = PathBuf::from(path_arg(args)?);
        shell_open(&path)?;
        Ok(json!({ "opened": true, "path": path_str(&path) }))
    }
}

/// `show_in_folder`：在资源管理器（或平台文件管理器）中定位并选中该文件。
pub struct ShowInFolder;

impl Tool for ShowInFolder {
    fn name(&self) -> &'static str {
        "show_in_folder"
    }

    fn description(&self) -> &'static str {
        "在系统文件管理器中打开所在文件夹并选中该文件（Windows 资源管理器 /select）。\
         只定位选中，不修改文件。路径不存在会报错。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Plan
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "要在文件夹中定位的文件或目录路径" }
            },
            "required": ["path"]
        })
    }

    fn call(&self, _ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let path = PathBuf::from(path_arg(args)?);
        shell_show_in_folder(&path)?;
        Ok(json!({ "shown": true, "path": path_str(&path) }))
    }
}

fn ensure_exists(path: &Path) -> Result<(), ToolError> {
    if !path.exists() {
        return Err(ToolError::invalid_params(format!(
            "路径不存在：{}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn shell_open(path: &Path) -> Result<(), ToolError> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    ensure_exists(path)?;
    let wide: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let r = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if r.0 as isize <= 32 {
        return Err(ToolError::new(
            -32000,
            format!("ShellExecuteW 打开失败（返回 {}）：{}", r.0 as isize, path.display()),
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn shell_open(path: &Path) -> Result<(), ToolError> {
    ensure_exists(path)?;
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    std::process::Command::new(opener)
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| ToolError::new(-32000, format!("无法启动 {opener}: {e}")))
}

#[cfg(windows)]
fn shell_show_in_folder(path: &Path) -> Result<(), ToolError> {
    ensure_exists(path)?;
    let arg = format!("/select,\"{}\"", path.display());
    std::process::Command::new("explorer.exe")
        .arg(arg)
        .spawn()
        .map(|_| ())
        .map_err(|e| ToolError::new(-32000, format!("无法启动资源管理器: {e}")))
}

#[cfg(target_os = "macos")]
fn shell_show_in_folder(path: &Path) -> Result<(), ToolError> {
    ensure_exists(path)?;
    std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| ToolError::new(-32000, format!("无法启动 Finder: {e}")))
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn shell_show_in_folder(path: &Path) -> Result<(), ToolError> {
    ensure_exists(path)?;
    let parent = path.parent().unwrap_or(path);
    shell_open(parent)
}