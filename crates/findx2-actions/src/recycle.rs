//! 回收站删除：走 Windows Shell 的 `IFileOperation`。
//!
//! ## 为什么不用 `std::fs::remove_file`
//!
//! `remove_file` 是**永久删除**——用户没有任何恢复途径。对「整理」这个场景
//! 完全不可接受：AI 判断错了，用户就永久丢文件。
//!
//! `IFileOperation` + `FOF_ALLOWUNDO` 会把文件送进**资源管理器统一撤销栈**：
//! - 文件进回收站，用户能还原；
//! - 用户还能在 Explorer 里按 Ctrl+Z 撤销整个操作；
//! - 这是 Windows 上「删除」的标准语义，用户预期如此。
//!
//! ## 为什么抽到能力层
//!
//! 这段代码原来在 `findx2-gui-native::ui::file_actions`，被 GUI 的右键菜单用。
//! AI 要能「清理磁盘」就必须能调它，且必须是**同一份实现**——
//! 否则 AI 删的东西和 GUI 删的东西可能一个进回收站、一个永久删除。
//!
//! ## 线程要求
//!
//! `IFileOperation` 会弹系统 UI，且 `PerformOperations` 是阻塞的。
//! 调用方应在后台线程调用（GUI 侧已有此约束）。MCP 侧本身就是工具线程，可以直接调。

use std::path::PathBuf;

/// 把一组路径移入回收站（可从回收站还原）。
///
/// 返回成功处理的路径数。
///
/// ## 错误语义
///
/// - 任一 `SHCreateItemFromParsingName` 失败 → 整体 `Err`（路径无效就不该继续）；
/// - `PerformOperations` 失败 → `Err`；
/// - 用户取消（系统弹了确认框且用户点了取消）→ `Err("删除已取消")`。
///
/// 这里**不**逐项容错：删除是危险操作，部分成功会让「到底删了几个」变得不可知。
/// 调用方（整理执行器）对每项单独调用，从而拿到精确的逐项结果。
#[cfg(windows)]
pub fn recycle_paths(paths: &[PathBuf]) -> Result<usize, String> {
    if paths.is_empty() {
        return Ok(0);
    }
    use std::os::windows::ffi::OsStrExt as _;
    use windows::core::PCWSTR;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        FileOperation, IFileOperation, IShellItem, SHCreateItemFromParsingName, FOF_ALLOWUNDO,
        FOF_NOERRORUI, FOF_NOCONFIRMATION, FOF_SILENT, FOFX_ADDUNDORECORD, FOFX_RECYCLEONDELETE,
    };

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    // S_OK(0) = 本函数初始化；S_FALSE(1) = 线程已初始化。仅前者需要 CoUninitialize。
    if hr.is_err() {
        return Err(format!("初始化 COM 失败：{hr:?}"));
    }
    let _com = ComGuard(hr.is_ok() && hr.0 == 0);

    let op: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }
        .map_err(|e| format!("创建 IFileOperation 失败：{e}"))?;

    // FOF_ALLOWUNDO 进回收站；FOFX_ADDUNDORECORD 让操作进 Explorer 撤销栈；
    // FOFX_RECYCLEONDELETE 强制走回收站而不是永久删。
    // 后三个 FOF_* 抑制系统确认框——审批已由我们自己的队列完成，
    // 再弹系统框会让用户面对两次确认。
    let flags = FOF_ALLOWUNDO
        | FOFX_ADDUNDORECORD
        | FOFX_RECYCLEONDELETE
        | FOF_NOCONFIRMATION
        | FOF_NOERRORUI
        | FOF_SILENT;
    unsafe { op.SetOperationFlags(flags) }.map_err(|e| format!("设置删除标志失败：{e}"))?;

    for p in paths {
        let path = p.to_string_lossy();
        // 剥掉 verbatim 前缀：SHCreateItemFromParsingName 对 `\\?\` 支持不稳定。
        let path = path.strip_prefix(r"\\?\").unwrap_or(path.as_ref());
        let wide: Vec<u16> = std::ffi::OsStr::new(path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let item: IShellItem = unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }
            .map_err(|e| format!("解析路径失败（{}）：{e}", p.display()))?;
        unsafe { op.DeleteItem(&item, None) }
            .map_err(|e| format!("排队删除失败（{}）：{e}", p.display()))?;
    }

    unsafe { op.PerformOperations() }.map_err(|e| format!("删除到回收站失败：{e}"))?;
    let aborted = unsafe { op.GetAnyOperationsAborted() }.unwrap_or_default();
    if aborted.as_bool() {
        return Err("删除已取消".into());
    }
    Ok(paths.len())
}

/// 非 Windows 平台：明确报错而不是静默永久删除。
#[cfg(not(windows))]
pub fn recycle_paths(_paths: &[PathBuf]) -> Result<usize, String> {
    Err("当前平台不支持回收站删除（v1 只支持 Windows）".into())
}

// ───────────────────────────── 撤销删除（回收站 $I/$R 映射）与快速回收站 ─────────────────────────────

use crate::paths::path_key;
use std::collections::HashMap;
use std::path::Path;

/// 回收站里的一条映射：原路径 ↔ `$R` 实际存放路径（`$I` 信息文件）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecycledItem {
    pub original: PathBuf,
    pub recycled: PathBuf,
    pub info_file: PathBuf,
}

/// 解码 `$I` 的 V2 头，返回 `(原文件大小, 删除时间 FILETIME, 原始路径)`。
/// 只接受 version == 2（Vista 以后默认格式）；其它版本返回 Err 由调用方忽略。
pub fn decode_info_v2(bytes: &[u8]) -> Result<(u64, u64, String), String> {
    if bytes.len() < 28 {
        return Err("$I 文件过短".into());
    }
    let version = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    if version != 2 {
        return Err(format!("不支持的 $I 版本：{version}"));
    }
    let size = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    let time = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    let chars = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize;
    let need = chars.checked_mul(2).ok_or("$I 路径长度溢出")?;
    if bytes.len() < 28 + need {
        return Err("$I 路径数据不完整".into());
    }
    let units: Vec<u16> = bytes[28..28 + need]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    let path = String::from_utf16(&units[..end]).map_err(|e| format!("$I 路径编码无效：{e}"))?;
    Ok((size, time, path))
}

/// 编码 `$I` 的 V2 内容（8B 版本 + 8B 大小 + 8B FILETIME + 4B 路径字符数 + UTF-16LE 路径含 NUL）。
pub fn encode_info_v2(original: &str, size: u64, deletion_time: u64) -> Vec<u8> {
    let units: Vec<u16> = original.encode_utf16().chain(std::iter::once(0)).collect();
    let mut out = Vec::with_capacity(28 + units.len() * 2);
    out.extend_from_slice(&2u64.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&deletion_time.to_le_bytes());
    out.extend_from_slice(&(units.len() as u32).to_le_bytes());
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// 当前用户的 SID 字符串（`S-1-5-...`），用于定位 `X:\$Recycle.Bin\<SID>`。
#[cfg(windows)]
fn current_user_sid_string() -> Option<String> {
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if needed == 0 {
        unsafe {
            let _ = CloseHandle(token);
        }
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            needed,
            &mut needed,
        )
    };
    unsafe {
        let _ = CloseHandle(token);
    }
    ok.ok()?;
    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut sid_text = windows::core::PWSTR::null();
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_text) }.ok()?;
    let s = unsafe { sid_text.to_string() }.ok();
    unsafe {
        LocalFree(Some(HLOCAL(sid_text.0 as *mut core::ffi::c_void)));
    }
    s
}

/// 当前用户回收站目录（`C:\$Recycle.Bin\<SID>`）。
/// 注意：`FOLDERID_RecycleBinFolder` 是虚拟目录，`SHGetKnownFolderPath` 对它返回 E_FAIL
/// （实测 0x80004005），所以改为按当前用户 SID 直接拼系统盘 bin 目录。
#[cfg(windows)]
pub fn user_recycle_bin_dir() -> Option<PathBuf> {
    let sid = current_user_sid_string()?;
    let root = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    let dir = PathBuf::from(format!("{root}\\$Recycle.Bin")).join(sid);
    dir.is_dir().then_some(dir)
}

#[cfg(not(windows))]
pub fn user_recycle_bin_dir() -> Option<PathBuf> {
    None
}

/// 扫描指定回收站目录，按原路径匹配（大小写不敏感、剥 `\\?\`）。
/// 找不到对应 `$R` 或 `$I` 损坏的条目忽略。
pub fn scan_bin_dir_for(bin_dir: &Path, originals: &[PathBuf]) -> Vec<RecycledItem> {
    let mut wanted: HashMap<String, PathBuf> = originals
        .iter()
        .map(|p| (path_key(p), p.clone()))
        .collect();
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(bin_dir) else {
        return out;
    };
    for e in rd.flatten() {
        let fname = e.file_name().to_string_lossy().into_owned();
        if fname.len() < 3 || !fname.as_bytes()[..2].eq_ignore_ascii_case(b"$I") {
            continue;
        }
        let Ok(bytes) = std::fs::read(e.path()) else {
            continue;
        };
        let Ok((_, _, orig)) = decode_info_v2(&bytes) else {
            continue;
        };
        let k = path_key(Path::new(&orig));
        let Some(want) = wanted.get(&k) else {
            continue;
        };
        let r_path = bin_dir.join(format!("$R{}", &fname[2..]));
        if !r_path.exists() {
            continue;
        }
        out.push(RecycledItem {
            original: want.clone(),
            recycled: r_path,
            info_file: e.path(),
        });
        wanted.remove(&k);
    }
    out.sort_by(|a, b| path_key(&a.original).cmp(&path_key(&b.original)));
    out
}

/// 在当前用户回收站里查找本次删除项对应的 `$R` 位置。
/// 按盘符分组：每个卷各有自己的 `X:\$Recycle.Bin\<SID>`。
pub fn find_recycled(originals: &[PathBuf]) -> Vec<RecycledItem> {
    let Some(bin) = user_recycle_bin_dir() else {
        return Vec::new();
    };
    let Some(sid) = bin.file_name().map(|s| s.to_string_lossy().into_owned()) else {
        return Vec::new();
    };
    let mut by_root: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for p in originals {
        let root = p
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        by_root.entry(root).or_default().push(p.clone());
    }
    let mut out = Vec::new();
    for (root, paths) in by_root {
        let dir = if root.len() == 2 && root.ends_with(':') {
            PathBuf::from(format!("{root}\\$Recycle.Bin")).join(&sid)
        } else {
            bin.clone()
        };
        out.extend(scan_bin_dir_for(&dir, &paths));
    }
    out.sort_by(|a, b| path_key(&a.original).cmp(&path_key(&b.original)));
    out
}

/// 便捷形式：`(original, recycled_path)`。
pub fn recycle_paths_mapped(paths: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    find_recycled(paths)
        .into_iter()
        .map(|i| (i.original, i.recycled))
        .collect()
}

/// 快速回收站前置条件（纯函数，便于单测）：固定盘 + NTFS + 该卷该用户 bin 已存在。
pub fn fast_recycle_eligible(is_fixed: bool, file_system: Option<&str>, bin_dir_exists: bool) -> bool {
    is_fixed
        && file_system.is_some_and(|fs| fs.eq_ignore_ascii_case("NTFS"))
        && bin_dir_exists
}

/// 快速回收站默认关闭：`FINDX_FAST_RECYCLE=1` 才启用（真机对照后才默认开）。
pub fn fast_recycle_enabled() -> bool {
    std::env::var_os("FINDX_FAST_RECYCLE").is_some_and(|v| v == "1" || v == "true")
}

fn now_filetime() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| {
            d.as_secs()
                .saturating_add(11_644_473_600)
                .saturating_mul(10_000_000)
                .saturating_add(d.subsec_nanos() as u64 / 100)
        })
        .unwrap_or(0)
}

fn random_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut x = STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
        ^ now_filetime()
        ^ ((std::process::id() as u64) << 32);
    if x == 0 {
        x = 0x2545_F491_4F6C_DD1D;
    }
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    (0..6)
        .map(|i| CHARS[((x >> (i * 5)) % 36) as usize] as char)
        .collect()
}

/// 快速回收站结果：成功项 `(original, recycled)` 与需要回退 `recycle_paths` 的剩余项。
#[derive(Default, Debug)]
pub struct FastRecycleOutcome {
    pub done: Vec<(PathBuf, PathBuf)>,
    pub fallback: Vec<PathBuf>,
}

/// 单卷快速回收的前置检查（Windows）：卷必须是固定盘 NTFS，且该卷存在该用户的 `$Recycle.Bin\<SID>`。
#[cfg(windows)]
fn volume_supports_fast_recycle(path: &Path, sid: &str) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    let root = match path.components().next() {
        Some(c) => c.as_os_str().to_string_lossy().into_owned(),
        None => return None,
    };
    if root.len() != 2 || !root.ends_with(':') {
        return None;
    }
    let root_dir = format!("{root}\\");
    let wide: Vec<u16> = std::ffi::OsStr::new(&root_dir)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
    if drive_type != 3 {
        // DRIVE_FIXED = 3
        return None;
    }
    let mut fs_buf = [0u16; 32];
    let ok = unsafe {
        GetVolumeInformationW(
            PCWSTR(wide.as_ptr()),
            None,
            None,
            None,
            None,
            Some(&mut fs_buf),
        )
    };
    if ok.is_err() {
        return None;
    }
    let end = fs_buf.iter().position(|&u| u == 0).unwrap_or(fs_buf.len());
    let fs_name = String::from_utf16_lossy(&fs_buf[..end]);
    let bin = PathBuf::from(format!("{root}\\$Recycle.Bin")).join(sid);
    if !fast_recycle_eligible(true, Some(&fs_name), bin.is_dir()) {
        return None;
    }
    Some(bin)
}

/// 复用 `IFileOperation` 写出的 `$I/$R` 兼容格式：只在本卷 `$Recycle.Bin\<SID>` 已存在时启用，
/// 任意前置条件不满足或任一项失败 → 该项及后续全部进 `fallback`（调用方回退 `recycle_paths`）。
#[cfg(windows)]
pub fn fast_recycle(paths: &[PathBuf]) -> FastRecycleOutcome {
    let mut outcome = FastRecycleOutcome::default();
    if paths.is_empty() {
        return outcome;
    }
    if !fast_recycle_enabled() {
        outcome.fallback = paths.to_vec();
        return outcome;
    }
    let Some(bin) = user_recycle_bin_dir() else {
        outcome.fallback = paths.to_vec();
        return outcome;
    };
    let Some(sid) = bin.file_name().map(|s| s.to_string_lossy().into_owned()) else {
        outcome.fallback = paths.to_vec();
        return outcome;
    };
    for (idx, path) in paths.iter().enumerate() {
        let Some(vol_bin) = volume_supports_fast_recycle(path, &sid) else {
            outcome.fallback.extend_from_slice(&paths[idx..]);
            return outcome;
        };
        match fast_recycle_one(path, &vol_bin) {
            Ok((orig, recycled)) => outcome.done.push((orig, recycled)),
            Err(_) => {
                outcome.fallback.extend_from_slice(&paths[idx..]);
                return outcome;
            }
        }
    }
    outcome
}

#[cfg(not(windows))]
pub fn fast_recycle(paths: &[PathBuf]) -> FastRecycleOutcome {
    FastRecycleOutcome {
        done: Vec::new(),
        fallback: paths.to_vec(),
    }
}

#[cfg(windows)]
fn fast_recycle_one(path: &Path, vol_bin: &Path) -> Result<(PathBuf, PathBuf), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    let size = if meta.is_dir() { 0 } else { meta.len() };
    let ext = if meta.is_dir() {
        String::new()
    } else {
        path.extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default()
    };
    let original_text = {
        let s = path.to_string_lossy();
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
    };
    for _ in 0..64 {
        let suffix = random_suffix();
        let r_path = vol_bin.join(format!("$R{suffix}{ext}"));
        let i_path = vol_bin.join(format!("$I{suffix}{ext}"));
        if r_path.exists() || i_path.exists() {
            continue;
        }
        let header = encode_info_v2(&original_text, size, now_filetime());
        let created = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&i_path)
            .and_then(|mut f| {
                use std::io::Write;
                f.write_all(&header)
            });
        if created.is_err() {
            continue;
        }
        let a: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let b: Vec<u16> = r_path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        match unsafe { MoveFileExW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr()), MOVE_FILE_FLAGS(0)) } {
            Ok(()) => return Ok((path.to_path_buf(), r_path)),
            Err(e) => {
                let _ = std::fs::remove_file(&i_path);
                return Err(e.to_string());
            }
        }
    }
    Err("无法分配回收站文件名".into())
}

/// 把回收站里的 `recycled` 改回 `original`：同卷原子改名，不覆盖已有目标
/// （`MoveFileExW` 不带 `REPLACE_EXISTING`；目标已存在会直接失败）。
pub fn restore_recycled(original: &Path, recycled: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
        let a: Vec<u16> = recycled.as_os_str().encode_wide().chain(Some(0)).collect();
        let b: Vec<u16> = original.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe { MoveFileExW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr()), MOVE_FILE_FLAGS(0)) }
            .map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = (original, recycled);
        Err("当前平台不支持回收站还原".into())
    }
}

/// 删除到回收站并返回 `(original, recycled)` 映射（撤销删除用）。
/// 快速路径（`FINDX_FAST_RECYCLE=1`）先行；剩余项走 `IFileOperation` 后扫 `$I/$R` 建立映射。
pub fn recycle_with_mapping(paths: &[PathBuf]) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut remaining: Vec<PathBuf> = paths.to_vec();
    if fast_recycle_enabled() {
        let out = fast_recycle(paths);
        done.extend(out.done);
        remaining = out.fallback;
    }
    if !remaining.is_empty() {
        recycle_paths(&remaining)?;
        done.extend(recycle_paths_mapped(&remaining));
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_v2_roundtrips_with_chinese_path() {
        let original = r"C:\Users\测试 用户\文档\报告.txt";
        let bytes = encode_info_v2(original, 4096, 133_000_000_000_000_000);
        let (size, time, path) = decode_info_v2(&bytes).unwrap();
        assert_eq!(size, 4096);
        assert_eq!(time, 133_000_000_000_000_000);
        assert_eq!(path, original);
    }

    #[test]
    fn info_v2_rejects_v1_short_and_truncated() {
        let mut v1 = encode_info_v2("C:\\a.txt", 1, 2);
        v1[0..8].copy_from_slice(&1u64.to_le_bytes());
        assert!(decode_info_v2(&v1).is_err());
        assert!(decode_info_v2(&[0u8; 10]).is_err());
        let full = encode_info_v2("C:\\a.txt", 1, 2);
        assert!(decode_info_v2(&full[..full.len() - 3]).is_err());
    }

    #[test]
    fn scan_bin_dir_matches_case_insensitive_and_ignores_broken() {
        let bin = std::env::temp_dir().join(format!("findx-fake-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&bin);
        std::fs::create_dir_all(&bin).unwrap();
        // 命中：$I/$R 成对，原始路径大小写不同
        std::fs::write(
            bin.join("$IABC123.TXT"),
            encode_info_v2(r"C:\Data\File.TXT", 12, 1),
        )
        .unwrap();
        std::fs::write(bin.join("$RABC123.TXT"), b"content").unwrap();
        // 无对应 $R → 忽略
        std::fs::write(
            bin.join("$IGHOST1.DOC"),
            encode_info_v2(r"C:\Data\ghost.doc", 1, 1),
        )
        .unwrap();
        // 损坏的 $I → 忽略
        std::fs::write(bin.join("$IBROKEN.BIN"), b"garbage").unwrap();
        std::fs::write(bin.join("$RBROKEN.BIN"), b"x").unwrap();
        let originals = vec![PathBuf::from(r"c:\data\file.txt"), PathBuf::from(r"C:\Data\ghost.doc")];
        let hits = scan_bin_dir_for(&bin, &originals);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].original, PathBuf::from(r"c:\data\file.txt"));
        assert_eq!(hits[0].recycled, bin.join("$RABC123.TXT"));
        assert_eq!(hits[0].info_file, bin.join("$IABC123.TXT"));
        std::fs::remove_dir_all(&bin).unwrap();
    }

    #[test]
    fn fast_recycle_eligibility_table() {
        assert!(fast_recycle_eligible(true, Some("NTFS"), true));
        assert!(fast_recycle_eligible(true, Some("ntfs"), true));
        assert!(!fast_recycle_eligible(false, Some("NTFS"), true));
        assert!(!fast_recycle_eligible(true, Some("FAT32"), true));
        assert!(!fast_recycle_eligible(true, None, true));
        assert!(!fast_recycle_eligible(true, Some("NTFS"), false));
    }

    #[test]
    fn fast_recycle_is_off_by_default_and_falls_back() {
        if fast_recycle_enabled() {
            return; // 环境变量打开的机器跳过此断言
        }
        let paths = vec![PathBuf::from(r"C:\definitely\not\here\a.txt")];
        let out = fast_recycle(&paths);
        assert!(out.done.is_empty());
        assert_eq!(out.fallback, paths);
    }

    #[cfg(windows)]
    #[test]
    fn restore_recycled_does_not_overwrite_existing() {
        let root = std::env::temp_dir().join(format!("findx-restore-noreplace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let recycled = root.join("$RZZZ.txt");
        let original = root.join("target.txt");
        std::fs::write(&recycled, b"from-bin").unwrap();
        std::fs::write(&original, b"already-there").unwrap();
        assert!(restore_recycled(&original, &recycled).is_err());
        assert_eq!(std::fs::read(&original).unwrap(), b"already-there");
        assert!(recycled.exists());
        std::fs::remove_file(&original).unwrap();
        restore_recycled(&original, &recycled).unwrap();
        assert_eq!(std::fs::read(&original).unwrap(), b"from-bin");
        assert!(!recycled.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "manual: 真实回收站快速路径（写 $I/$R → 校验 → 还原清理）。需在普通用户令牌下运行并设 FINDX_FAST_RECYCLE_MANUAL=1；受限沙箱令牌无权从回收站移出文件"]
    fn manual_fast_recycle_real_roundtrip() {
        if std::env::var_os("FINDX_FAST_RECYCLE_MANUAL").is_none() {
            println!("FINDX_FAST_RECYCLE_MANUAL 未设置；跳过（真实回收站往返测试需普通用户令牌）");
            return;
        }
        let Some(bin) = user_recycle_bin_dir() else {
            println!("no recycle bin dir; skip");
            return;
        };
        let Some(sid) = bin.file_name().map(|s| s.to_string_lossy().into_owned()) else {
            return;
        };
        let root = std::env::temp_dir().join(format!("findx-fastrec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let f = root.join("fastrec-test.txt");
        std::fs::write(&f, b"fast recycle fixture").unwrap();
        let len = std::fs::metadata(&f).unwrap().len();
        let Some(vol_bin) = volume_supports_fast_recycle(&f, &sid) else {
            println!("volume not eligible for fast recycle; skip");
            std::fs::remove_dir_all(&root).unwrap();
            return;
        };
        let (orig, recycled) = fast_recycle_one(&f, &vol_bin).expect("fast recycle");
        assert!(!orig.exists());
        assert!(recycled.exists());
        let r_name = recycled.file_name().unwrap().to_string_lossy().into_owned();
        let i_file = vol_bin.join(format!("$I{}", &r_name[2..]));
        let bytes = std::fs::read(&i_file).expect("$I 应存在");
        let (size, time, original) = decode_info_v2(&bytes).expect("$I 应可解码");
        assert_eq!(size, len);
        assert!(time > 0);
        assert_eq!(path_key(Path::new(&original)), path_key(&orig));
        // 还原并清理：文件回原位，$I 删掉，$R 已随 rename 离开 bin
        std::fs::rename(&recycled, &orig).expect("restore");
        std::fs::remove_file(&i_file).unwrap();
        assert!(orig.exists());
        assert!(!recycled.exists());
        std::fs::remove_dir_all(&root).unwrap();
        println!(
            "fast recycle roundtrip ok: $I={} $R={} decoded={original}",
            i_file.display(),
            recycled.display()
        );
    }

    #[test]
    fn empty_input_is_a_noop() {
        // Windows 上空列表直接 Ok(0)；非 Windows 平台回收站本身不可用，空列表也明确报"不支持"。
        #[cfg(windows)]
        assert_eq!(recycle_paths(&[]).expect("empty should be ok"), 0);
        #[cfg(not(windows))]
        assert!(recycle_paths(&[]).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn nonexistent_path_returns_error_not_panic() {
        let p = PathBuf::from(r"C:\definitely\does\not\exist\findx2-test.txt");
        let err = recycle_paths(&[p]).unwrap_err();
        assert!(!err.is_empty());
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_reports_unsupported_instead_of_deleting() {
        // 关键：绝不能在没有回收站的平台上退化成永久删除。
        let err = recycle_paths(&[PathBuf::from("/tmp/x")]).unwrap_err();
        assert!(err.contains("不支持"));
    }
}
