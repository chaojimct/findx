//! 文件传输引擎（复制 / 移动）：冲突解析、字节级进度、取消/暂停、跨卷目录移动。
//!
//! 设计约束（见 `docs/FILE-PANEL-UPGRADE-PLAN-2026-12.md` T2.1）：
//! 1. **绝不静默覆盖**：需要替换时也必须先写 `*.findx-partial-<pid>`，校验长度与源未变化后
//!    用原子换入（`MoveFileExW(REPLACE_EXISTING)` 或 备份-换入）；失败/取消只留下 partial。
//! 2. **失败不删源**：跨卷目录移动先完整复制并提交，再逐项删源；复制阶段任一失败源保持原样。
//! 3. **可注入 copier**：跨卷/失败路径用 [`run_with`] 注入 mock copier 单测，不碰真坏盘。
//! 4. 零 UI 依赖；GUI 的 `file_transfer.rs` 只做剪贴板/身份核对/进度桥接。
//!
//! 本模块不处理符号链接/重解析点（一律拒绝），与既有 `browser::operate` 口径一致。

use crate::paths::{path_key, same_path};
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// 临时副本/备份文件名里的标记：`<name>.findx-partial-<pid>`。
pub const PARTIAL_TAG: &str = "findx-partial";
/// 替换目录时旧目标的暂存标记：`<name>.findx-old-<pid>`。
pub const OLD_TAG: &str = "findx-old";
/// 目录复制项数上限（沿用旧实现的 500k 安全阀）。
pub const MAX_TREE_ENTRIES: usize = 500_000;
const CHUNK: usize = 1024 * 1024;

// ───────────────────────────── 冲突模型 ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    FileExists,
    DirExists,
    TypeMismatch,
}

impl ConflictKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::FileExists => "同名文件",
            Self::DirExists => "同名文件夹",
            Self::TypeMismatch => "类型不同",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub kind: ConflictKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictAction {
    Replace,
    Skip,
    KeepBoth,
}

impl ConflictAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Replace => "替换",
            Self::Skip => "跳过",
            Self::KeepBoth => "保留两者",
        }
    }
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

fn is_dir_path(p: &Path) -> bool {
    std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

/// 计划阶段（只读、便宜）：列出源在 `dest_dir` 下的同名冲突（只看顶层）。
pub fn detect_conflicts(sources: &[PathBuf], dest_dir: &Path) -> Vec<Conflict> {
    let mut out = Vec::new();
    for src in sources {
        let Some(name) = src.file_name() else {
            continue;
        };
        let dst = dest_dir.join(name);
        let Ok(dm) = std::fs::symlink_metadata(&dst) else {
            continue;
        };
        let src_dir = is_dir_path(src);
        let dst_dir = dm.is_dir();
        let kind = if src_dir != dst_dir {
            ConflictKind::TypeMismatch
        } else if dst_dir {
            ConflictKind::DirExists
        } else {
            ConflictKind::FileExists
        };
        out.push(Conflict {
            src: src.clone(),
            dst,
            kind,
        });
    }
    out
}

/// 「保留两者」的顺延目标：文件 `name (2).ext`，目录 `name (2)`（目录名里的点不拆扩展名）。
/// 从 2 开始找第一个不存在的名字。
pub fn keep_both_destination(dst: &Path, is_dir: bool) -> PathBuf {
    let parent = dst.parent().unwrap_or_else(|| Path::new(""));
    let name = dst
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = if is_dir {
        (name.clone(), String::new())
    } else {
        match name.rfind('.') {
            Some(i) if i > 0 => (name[..i].to_owned(), name[i..].to_owned()),
            _ => (name.clone(), String::new()),
        }
    };
    for n in 2..=9999u32 {
        let candidate = parent.join(format!("{stem} ({n}){ext}"));
        if !exists(&candidate) {
            return candidate;
        }
    }
    parent.join(format!("{stem} (copy){ext}"))
}

/// 一条执行计划：把 `src` 放到 `dst`；`replace=true` 表示用户明确选了「替换」。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub is_dir: bool,
    pub replace: bool,
}

/// 把源列表 + 冲突答案落成执行计划。返回 `(jobs, skipped)`。
/// `answer` 只会对 [`detect_conflicts`] 能检出的冲突调用（每个冲突源一次）。
pub fn plan_jobs(
    sources: &[PathBuf],
    dest_dir: &Path,
    answer: &dyn Fn(&Conflict) -> ConflictAction,
) -> (Vec<Job>, usize) {
    let mut jobs = Vec::new();
    let mut skipped = 0usize;
    for src in sources {
        let Some(name) = src.file_name() else {
            continue;
        };
        let is_dir = is_dir_path(src);
        let mut dst = dest_dir.join(name);
        let mut replace = false;
        if let Ok(dm) = std::fs::symlink_metadata(&dst) {
            let kind = if dm.is_dir() != is_dir {
                ConflictKind::TypeMismatch
            } else if dm.is_dir() {
                ConflictKind::DirExists
            } else {
                ConflictKind::FileExists
            };
            let conflict = Conflict {
                src: src.clone(),
                dst: dst.clone(),
                kind,
            };
            match answer(&conflict) {
                ConflictAction::Skip => {
                    skipped += 1;
                    continue;
                }
                ConflictAction::Replace => replace = true,
                ConflictAction::KeepBoth => {
                    dst = keep_both_destination(&dst, is_dir);
                }
            }
        }
        jobs.push(Job {
            src: src.clone(),
            dst,
            is_dir,
            replace,
        });
    }
    (jobs, skipped)
}

// ───────────────────────────── 进度 / 结果 ─────────────────────────────

/// 字节级 + 条目级进度计数器（后台 worker 写，UI 线程读；多线程安全）。
#[derive(Default, Debug)]
pub struct Counters {
    pub total_bytes: AtomicU64,
    pub done_bytes: AtomicU64,
    /// 已完成（成功/失败/取消前已结束）的顶层条目数。
    pub items_done: AtomicUsize,
    /// 其中失败（或运行时新冲突）的条目数。
    pub items_failed: AtomicUsize,
}

impl Counters {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn add_total(&self, bytes: u64) {
        self.total_bytes.fetch_add(bytes, Ordering::Relaxed);
    }
    pub fn total(&self) -> u64 {
        self.total_bytes.load(Ordering::Relaxed)
    }
    pub fn done(&self) -> u64 {
        self.done_bytes.load(Ordering::Relaxed)
    }
}

/// 传给单文件复制实现的上下文：取消 / 暂停闸门 + 字节进度回报。
pub struct CopyCtl<'a> {
    pub cancel: &'a AtomicBool,
    pub paused: &'a AtomicBool,
    counters: &'a Counters,
    /// 本文件已经累加进 `done_bytes` 的字节数（增量式上报，多文件并发也不丢账）。
    reported: Cell<u64>,
}

impl<'a> CopyCtl<'a> {
    pub fn new(cancel: &'a AtomicBool, paused: &'a AtomicBool, counters: &'a Counters) -> Self {
        Self {
            cancel,
            paused,
            counters,
            reported: Cell::new(0),
        }
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
    /// 报告当前文件已传输字节（绝对值，从该文件 0 起算）；只把增量记入全局计数。
    pub fn report(&self, transferred: u64) {
        let prev = self.reported.replace(transferred);
        if transferred > prev {
            self.counters
                .done_bytes
                .fetch_add(transferred - prev, Ordering::Relaxed);
        }
    }
    /// 当前文件成功收尾：进度记满整文件，后续文件从这里继续累加。
    pub fn finish(&self, total: u64) {
        self.report(total);
    }
    /// 暂停等待（取消优先）。返回 Err 表示期间被取消。
    pub fn wait_if_paused(&self) -> Result<(), String> {
        while self.paused.load(Ordering::Acquire) {
            if self.cancelled() {
                return Err("操作已取消".into());
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        if self.cancelled() {
            return Err("操作已取消".into());
        }
        Ok(())
    }
}

#[derive(Default, Debug)]
pub struct Summary {
    pub completed: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, String)>,
    pub cancelled: bool,
    pub skipped: usize,
}

// ───────────────────────────── 底层原语 ─────────────────────────────

/// 不覆盖的改名/移动：目标已存在时返回 `AlreadyExists`。
pub fn rename_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Storage::FileSystem::MoveFileW;
        use windows::core::PCWSTR;
        let a = src
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let b = dst
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        unsafe { MoveFileW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr())) }
            .map_err(|_| std::io::Error::last_os_error())
    }
    #[cfg(not(windows))]
    {
        if exists(dst) {
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "目标已存在",
            ))
        } else {
            std::fs::rename(src, dst)
        }
    }
}

/// 替换换入（同卷原子）：`MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)`。
#[cfg(windows)]
fn move_replace_file(src: &Path, dst: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows::core::PCWSTR;
    let a = src
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let b = dst
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    unsafe {
        MoveFileExW(
            PCWSTR(a.as_ptr()),
            PCWSTR(b.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| e.to_string())
}

#[cfg(not(windows))]
fn move_replace_file(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::rename(src, dst).map_err(|e| e.to_string())
}

/// 在 `dst` 同目录下找一个尚未占用的临时名：`<name>.<tag>-<pid>[-n]`。
fn sibling_with_tag(dst: &Path, tag: &str) -> PathBuf {
    let parent = dst.parent().unwrap_or_else(|| Path::new(""));
    let name = dst
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let pid = std::process::id();
    for n in 1..=999u32 {
        let cand = if n == 1 {
            parent.join(format!("{name}.{tag}-{pid}"))
        } else {
            parent.join(format!("{name}.{tag}-{pid}-{n}"))
        };
        if !exists(&cand) {
            return cand;
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    parent.join(format!("{name}.{tag}-{pid}-{nanos}"))
}

fn unique_partial_path(dst: &Path) -> PathBuf {
    sibling_with_tag(dst, PARTIAL_TAG)
}

fn unique_backup_path(dst: &Path) -> PathBuf {
    sibling_with_tag(dst, OLD_TAG)
}

#[cfg(windows)]
fn clear_readonly(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_READONLY, FILE_FLAGS_AND_ATTRIBUTES, GetFileAttributesW, SetFileAttributesW,
    };
    use windows::core::PCWSTR;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs == u32::MAX {
        return;
    }
    if attrs & FILE_ATTRIBUTE_READONLY.0 != 0 {
        let _ = unsafe {
            SetFileAttributesW(
                PCWSTR(wide.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(attrs & !FILE_ATTRIBUTE_READONLY.0),
            )
        };
    }
}

#[cfg(not(windows))]
fn clear_readonly(path: &Path) {
    if let Ok(m) = std::fs::symlink_metadata(path) {
        let mut perms = m.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

/// 尝试保留源文件的属性、创建/修改/访问时间到目标。
/// 失败不致命（返回 Err，由调用方决定是否忽略）。
pub fn preserve_meta(src: &Path, dst: &Path) -> Result<(), String> {
    let sm = std::fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::{FILETIME, HANDLE};
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAGS_AND_ATTRIBUTES, SetFileAttributesW, SetFileTime,
        };
        use windows::core::PCWSTR;
        let ft = |t: u64| FILETIME {
            dwLowDateTime: (t & 0xFFFF_FFFF) as u32,
            dwHighDateTime: (t >> 32) as u32,
        };
        let creation = ft(sm.creation_time());
        let access = ft(sm.last_access_time());
        let write = ft(sm.last_write_time());
        // FILE_WRITE_ATTRIBUTES(0x100) + share all + FILE_FLAG_BACKUP_SEMANTICS(0x02000000) 以支持目录句柄
        if let Ok(f) = std::fs::OpenOptions::new()
            .access_mode(0x100)
            .share_mode(0x7)
            .custom_flags(0x0200_0000)
            .open(dst)
        {
            let h = HANDLE(f.as_raw_handle());
            unsafe { SetFileTime(h, Some(&creation), Some(&access), Some(&write)) }
                .map_err(|e| e.to_string())?;
        }
        let wanted = sm.file_attributes() & (0x1 | 0x2 | 0x4 | 0x20 | 0x2000 | 0x100);
        let wide: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            SetFileAttributesW(
                PCWSTR(wide.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(wanted),
            )
        }
        .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        if let Ok(f) = std::fs::File::options().write(true).open(dst) {
            let mut times = std::fs::FileTimes::new();
            if let Ok(t) = sm.modified() {
                times = times.set_modified(t);
            }
            if let Ok(t) = sm.accessed() {
                times = times.set_accessed(t);
            }
            let _ = f.set_times(times);
        }
        if sm.permissions().readonly() {
            if let Ok(mut dp) = std::fs::metadata(dst).map(|m| m.permissions()) {
                dp.set_readonly(true);
                let _ = std::fs::set_permissions(dst, dp);
            }
        }
        Ok(())
    }
}

/// 递归删除一棵树（先改可写属性、文件后目录自底向上）。用于跨卷移动“删源”和清理替换备份。
fn remove_tree(root: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(root).map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        clear_readonly(root);
        return std::fs::remove_file(root).map_err(|e| e.to_string());
    }
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        dirs.push(dir.clone());
        let items = std::fs::read_dir(&dir).map_err(|e| e.to_string())?;
        for item in items {
            let item = item.map_err(|e| e.to_string())?;
            let p = item.path();
            let m = std::fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
            if m.is_dir() && !m.is_symlink() {
                stack.push(p);
            } else {
                files.push(p);
            }
        }
    }
    for f in files {
        clear_readonly(&f);
        std::fs::remove_file(&f).map_err(|e| format!("{}：{e}", f.display()))?;
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        clear_readonly(&d);
        std::fs::remove_dir(&d).map_err(|e| format!("{}：{e}", d.display()))?;
    }
    Ok(())
}

/// 备份-换入：目标已存在时先把旧目标改名到 `<name>.findx-old-<pid>`，再把 `partial` 换到 `dst`，
/// 成功后清理备份；换入失败则把旧目标恢复回去。适用于文件替换（类型不同的场景）与目录替换。
fn backup_swap_commit(partial: &Path, dst: &Path) -> Result<(), String> {
    if !exists(dst) {
        return rename_no_replace(partial, dst).map_err(|e| {
            format!(
                "目标已被创建或提交失败：{e}；未覆盖，副本在 {}",
                partial.display()
            )
        });
    }
    let backup = unique_backup_path(dst);
    rename_no_replace(dst, &backup).map_err(|e| {
        format!(
            "无法暂存被替换的目标：{e}；原目标未动，副本在 {}",
            partial.display()
        )
    })?;
    match rename_no_replace(partial, dst) {
        Ok(()) => {
            // 清理旧目标失败不影响提交结果（残留的名字一眼可辨）。
            if is_dir_path(&backup) {
                let _ = remove_tree(&backup);
            } else {
                clear_readonly(&backup);
                let _ = std::fs::remove_file(&backup);
            }
            Ok(())
        }
        Err(e) => {
            let _ = rename_no_replace(&backup, dst);
            Err(format!(
                "提交失败：{e}；原目标已恢复，副本在 {}",
                partial.display()
            ))
        }
    }
}

/// 不能把目录复制/移动到它自己内部。
fn ensure_not_inside(src: &Path, dst: &Path) -> Result<(), String> {
    let source = std::fs::canonicalize(src).map_err(|e| e.to_string())?;
    let parent = dst
        .parent()
        .ok_or_else(|| "目标没有父目录".to_string())?;
    let parent = std::fs::canonicalize(parent).map_err(|e| e.to_string())?;
    let sk = path_key(&source);
    let pk = path_key(&parent);
    if pk == sk || pk.starts_with(&format!("{sk}\\")) {
        return Err("不能把目录复制到自身内部".into());
    }
    Ok(())
}

// ───────────────────────────── 盘型检测与并发策略 ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskKind {
    Hdd,
    Usb,
    Network,
    SataSsd,
    Nvme,
    Unknown,
}

/// 按总线类型 + 寻道惩罚把卷归类（纯函数，单测覆盖）。
/// BusType 取值来自 `STORAGE_BUS_TYPE`（Win32）。
pub fn classify_bus(bus_type: Option<u32>, incurs_seek_penalty: Option<bool>) -> DiskKind {
    let Some(bus) = bus_type else {
        return DiskKind::Unknown;
    };
    match bus {
        0x7 => DiskKind::Usb,
        0x11 => DiskKind::Nvme,
        0x1 | 0x2 | 0x3 | 0x8 | 0xA | 0xB => match incurs_seek_penalty {
            Some(true) => DiskKind::Hdd,
            Some(false) => DiskKind::SataSsd,
            None => DiskKind::Unknown,
        },
        0x4 | 0x5 | 0x6 => DiskKind::Hdd,
        0x9 => DiskKind::Network,
        _ => DiskKind::Unknown,
    }
}

/// 检测 `dest_dir` 所在卷的盘型；只识别盘符路径（`C:\...`），UNC/无法查询 → `Unknown`。
#[cfg(windows)]
pub fn detect_disk_kind(dest_dir: &Path) -> DiskKind {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::core::PCWSTR;

    #[repr(C)]
    struct StoragePropertyQuery {
        property_id: u32,
        query_type: u32,
        additional: u32,
    }
    #[repr(C)]
    struct StorageDeviceDescriptor {
        version: u32,
        size: u32,
        device_type: u8,
        device_type_modifier: u8,
        removable_media: u8,
        command_queueing: u8,
        vendor_id_offset: u32,
        product_id_offset: u32,
        product_revision_offset: u32,
        serial_number_offset: u32,
        bus_type: u32,
        raw_properties_length: u32,
    }
    #[repr(C)]
    struct DeviceSeekPenaltyDescriptor {
        version: u32,
        size: u32,
        incurs_seek_penalty: u8,
    }
    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
    const STORAGE_DEVICE_PROPERTY: u32 = 0;
    const STORAGE_DEVICE_SEEK_PENALTY_PROPERTY: u32 = 7;
    const PROPERTY_STANDARD_QUERY: u32 = 0;

    let Some(first) = dest_dir.components().next() else {
        return DiskKind::Unknown;
    };
    let root = first.as_os_str().to_string_lossy().into_owned();
    if root.len() != 2 || !root.ends_with(':') {
        return DiskKind::Unknown;
    }
    let device = format!("\\\\.\\{root}");
    let wide: Vec<u16> = std::ffi::OsStr::new(&device)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    };
    let Ok(handle) = handle else {
        return DiskKind::Unknown;
    };
    let query = StoragePropertyQuery {
        property_id: STORAGE_DEVICE_PROPERTY,
        query_type: PROPERTY_STANDARD_QUERY,
        additional: 0,
    };
    let mut buf = [0u8; 512];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&query as *const _ as *const core::ffi::c_void),
            std::mem::size_of::<StoragePropertyQuery>() as u32,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            buf.len() as u32,
            Some(&mut returned),
            None,
        )
    };
    let bus_type = if ok.is_ok() && returned as usize >= std::mem::size_of::<StorageDeviceDescriptor>()
    {
        Some(unsafe { (*(buf.as_ptr() as *const StorageDeviceDescriptor)).bus_type })
    } else {
        None
    };
    let seek_query = StoragePropertyQuery {
        property_id: STORAGE_DEVICE_SEEK_PENALTY_PROPERTY,
        query_type: PROPERTY_STANDARD_QUERY,
        additional: 0,
    };
    let mut desc = DeviceSeekPenaltyDescriptor {
        version: 0,
        size: 0,
        incurs_seek_penalty: 0,
    };
    let mut returned2 = 0u32;
    let ok2 = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&seek_query as *const _ as *const core::ffi::c_void),
            std::mem::size_of::<StoragePropertyQuery>() as u32,
            Some(&mut desc as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<DeviceSeekPenaltyDescriptor>() as u32,
            Some(&mut returned2),
            None,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    let seek = ok2.is_ok().then_some(desc.incurs_seek_penalty != 0);
    classify_bus(bus_type, seek)
}

#[cfg(not(windows))]
pub fn detect_disk_kind(_dest_dir: &Path) -> DiskKind {
    DiskKind::Unknown
}

/// 按盘型决定并发文件数：HDD/USB 1（顺序最优）、网络/未知 2、SATA SSD ≤8、NVMe ≤16，
/// 以 `available_parallelism` 为上限夹取。
pub fn threads_for(kind: DiskKind, available_parallelism: usize) -> usize {
    let avail = available_parallelism.max(1);
    match kind {
        DiskKind::Hdd | DiskKind::Usb => 1,
        DiskKind::Network | DiskKind::Unknown => 2.min(avail),
        DiskKind::SataSsd => avail.min(8),
        DiskKind::Nvme => avail.min(16),
    }
}

/// 面向一个目标目录的自动线程数（任务数 ≤1 时恒为 1）。
pub fn threads_for_destination(dest_dir: &Path, job_count: usize) -> usize {
    if job_count <= 1 {
        return 1;
    }
    let avail = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    threads_for(detect_disk_kind(dest_dir), avail)
        .min(job_count)
        .max(1)
}

// ───────────────────────────── 原生单文件复制 ─────────────────────────────

#[cfg(windows)]
fn copy_file_native(src: &Path, dst: &Path, ctl: &CopyCtl<'_>) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::HANDLE;
    use windows::core::BOOL;
    use windows::Win32::Storage::FileSystem::{
        COPY_FILE_FAIL_IF_EXISTS, COPYPROGRESSROUTINE_PROGRESS, CopyFileExW,
        LPPROGRESS_ROUTINE_CALLBACK_REASON, PROGRESS_CANCEL, PROGRESS_CONTINUE,
    };
    use windows::core::PCWSTR;

    struct CbCtx<'a, 'b> {
        ctl: &'a CopyCtl<'b>,
        cancel_flag: *mut BOOL,
    }

    unsafe extern "system" fn progress_cb(
        total_file_size: i64,
        total_bytes_transferred: i64,
        _stream_size: i64,
        stream_bytes_transferred: i64,
        _stream_number: u32,
        _reason: LPPROGRESS_ROUTINE_CALLBACK_REASON,
        _src: HANDLE,
        _dst: HANDLE,
        data: *const core::ffi::c_void,
    ) -> COPYPROGRESSROUTINE_PROGRESS {
        if data.is_null() {
            return PROGRESS_CONTINUE;
        }
        let ctx = unsafe { &*(data as *const CbCtx) };
        while ctx.ctl.paused.load(Ordering::Acquire) {
            if ctx.ctl.cancelled() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        if ctx.ctl.cancelled() {
            unsafe { *ctx.cancel_flag = BOOL(1) };
            return PROGRESS_CANCEL;
        }
        let total = total_file_size.max(0) as u64;
        let n = if stream_bytes_transferred > 0 {
            stream_bytes_transferred as u64
        } else {
            total_bytes_transferred.max(0) as u64
        };
        ctx.ctl.report(n.min(total));
        PROGRESS_CONTINUE
    }

    // 先处理“已暂停”场景：不让 CopyFileExW 先拷一截再停，直接在进入前等。
    ctl.wait_if_paused()?;

    let a: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let b: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut cancel_flag = BOOL(0);
    let ctx = CbCtx {
        ctl,
        cancel_flag: &mut cancel_flag,
    };
    let result = unsafe {
        CopyFileExW(
            PCWSTR(a.as_ptr()),
            PCWSTR(b.as_ptr()),
            Some(progress_cb),
            Some(&ctx as *const CbCtx as *const core::ffi::c_void),
            Some(&mut cancel_flag),
            COPY_FILE_FAIL_IF_EXISTS,
        )
    };
    if let Err(e) = result {
        if ctl.cancelled() || cancel_flag.as_bool() {
            return Err("操作已取消".into());
        }
        return Err(format!("复制失败：{e}（{}）", std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(windows))]
fn copy_file_native(src: &Path, dst: &Path, ctl: &CopyCtl<'_>) -> Result<(), String> {
    use std::io::{Read, Write};
    ctl.wait_if_paused()?;
    let mut input = std::fs::File::open(src).map_err(|e| format!("打开源失败：{e}"))?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .map_err(|e| format!("创建目标失败：{e}"))?;
    let mut buf = vec![0u8; CHUNK];
    let mut written = 0u64;
    loop {
        ctl.wait_if_paused()?;
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        written += n as u64;
        ctl.report(written);
    }
    output.sync_all().map_err(|e| e.to_string())?;
    Ok(())
}

// ───────────────────────────── 单文件 / 目录复制 ─────────────────────────────

/// 单文件复制原语（HRTB 便于注入闭包做跨卷/失败单测；`Sync` 供目录树内多线程并发）。
type Copier<'a> =
    &'a (dyn for<'x> Fn(&Path, &Path, &CopyCtl<'x>) -> Result<(), String> + Sync);

/// 把 `src` 完整复制到 `to`（`to` 必须不存在），校验长度与源未变化，保留属性/时间。
/// 进度经 `ctl` 按字节上报。`from_label` 用于错误信息里指代这个条目。
fn copy_file_contents(
    src: &Path,
    to: &Path,
    cancel: &AtomicBool,
    paused: &AtomicBool,
    counters: &Counters,
    copy_file: Copier<'_>,
) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("操作已取消".into());
    }
    let before = std::fs::symlink_metadata(src).map_err(|e| format!("无法读取源：{e}"))?;
    if !before.is_file() {
        return Err("源不是普通文件".into());
    }
    let len = before.len();
    let ctl = CopyCtl::new(cancel, paused, counters);
    copy_file(src, to, &ctl)?;
    let copied = std::fs::symlink_metadata(to).map_err(|e| e.to_string())?;
    let after = std::fs::metadata(src).map_err(|e| e.to_string())?;
    if copied.len() != len || after.len() != len || after.modified().ok() != before.modified().ok() {
        return Err(format!(
            "源文件在复制期间改变或长度不符（期望 {len} 字节，实际 {} 字节）；未提交",
            copied.len()
        ));
    }
    ctl.finish(len);
    let _ = preserve_meta(src, to);
    Ok(())
}

/// 顶层文件条目：写到 partial → 校验 → 提交（替换=原子覆盖 / 否则不覆盖）→ 若剪切则删源。
fn copy_file_item(
    job: &Job,
    cut: bool,
    cancel: &AtomicBool,
    paused: &AtomicBool,
    counters: &Counters,
    copy_file: Copier<'_>,
) -> Result<(), String> {
    let partial = unique_partial_path(&job.dst);
    if let Err(e) = copy_file_contents(&job.src, &partial, cancel, paused, counters, copy_file) {
        if cancel.load(Ordering::Acquire) {
            return Err(format!(
                "已取消；未覆盖目标。部分副本保留在 {}",
                partial.display()
            ));
        }
        return Err(if exists(&partial) {
            format!("{e}；副本保留在 {}", partial.display())
        } else {
            e
        });
    }
    let committed = if job.replace {
        if is_dir_path(&job.dst) {
            backup_swap_commit(&partial, &job.dst)
        } else {
            move_replace_file(&partial, &job.dst).map_err(|e| {
                format!("提交失败：{e}；副本在 {}", partial.display())
            })
        }
    } else {
        rename_no_replace(&partial, &job.dst).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!("目标被其他程序创建；未覆盖，副本在 {}", partial.display())
            } else {
                format!("提交失败：{e}；副本在 {}", partial.display())
            }
        })
    };
    committed?;
    if cut {
        clear_readonly(&job.src);
        std::fs::remove_file(&job.src)
            .map_err(|e| format!("复制成功但源删除失败（保留两份）：{e}"))?;
    }
    Ok(())
}

struct TreeEntry {
    rel: PathBuf,
    is_dir: bool,
}

/// 枚举源目录树（不含根自身）；拒绝重解析点/符号链接/特殊文件，限制项数上限。
fn scan_tree(root: &Path) -> Result<(Vec<TreeEntry>, u64), String> {
    let mut entries = Vec::new();
    let mut bytes = 0u64;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&rel)
        };
        let items =
            std::fs::read_dir(&dir).map_err(|e| format!("读取目录失败 {}：{e}", dir.display()))?;
        for item in items {
            let e = item.map_err(|e| e.to_string())?;
            if entries.len() >= MAX_TREE_ENTRIES {
                return Err("目录复制达到 500000 项安全上限".into());
            }
            let p = e.path();
            let m = std::fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if m.file_attributes() & 0x400 != 0 {
                    return Err("目录副本含重解析点；拒绝跟随".into());
                }
            }
            if m.is_symlink() {
                return Err("目录副本含符号链接；拒绝跟随".into());
            }
            let crel = rel.join(e.file_name());
            if m.is_dir() {
                entries.push(TreeEntry {
                    rel: crel.clone(),
                    is_dir: true,
                });
                stack.push(crel);
            } else if m.is_file() {
                bytes = bytes.saturating_add(m.len());
                entries.push(TreeEntry {
                    rel: crel,
                    is_dir: false,
                });
            } else {
                return Err("目录副本含非普通文件；拒绝复制".into());
            }
        }
    }
    Ok((entries, bytes))
}

/// 目录树内的小文件并发复制：按目标子目录分片，同一子目录只由一个 worker 顺序复制
/// （同目录不并发写），不同子目录跨 worker 并行；`threads<=1` 时退化为顺序循环。
fn copy_tree_files(
    entries: &[TreeEntry],
    src_root: &Path,
    partial: &Path,
    cancel: &AtomicBool,
    paused: &AtomicBool,
    counters: &Counters,
    copy_file: Copier<'_>,
    threads: usize,
) -> Result<(), String> {
    let files: Vec<&TreeEntry> = entries.iter().filter(|e| !e.is_dir).collect();
    if files.is_empty() {
        return Ok(());
    }
    if threads <= 1 || files.len() < 2 {
        for f in files {
            if cancel.load(Ordering::Acquire) {
                return Err("操作已取消".into());
            }
            copy_file_contents(
                &src_root.join(&f.rel),
                &partial.join(&f.rel),
                cancel,
                paused,
                counters,
                copy_file,
            )
            .map_err(|e| format!("{}：{e}", f.rel.display()))?;
        }
        return Ok(());
    }
    let mut shards: HashMap<String, Vec<&TreeEntry>> = HashMap::new();
    for f in files {
        let parent = f.rel.parent().map(path_key).unwrap_or_default();
        shards.entry(parent).or_default().push(f);
    }
    let shard_count = shards.len();
    let queue: Mutex<VecDeque<Vec<&TreeEntry>>> = Mutex::new(shards.into_values().collect());
    let first_err: Mutex<Option<String>> = Mutex::new(None);
    let workers = threads.min(shard_count).max(1);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if cancel.load(Ordering::Acquire)
                    || first_err.lock().map(|e| e.is_some()).unwrap_or(true)
                {
                    return;
                }
                let Some(shard) = queue.lock().ok().and_then(|mut q| q.pop_front()) else {
                    return;
                };
                for f in shard {
                    if cancel.load(Ordering::Acquire) {
                        return;
                    }
                    if let Err(e) = copy_file_contents(
                        &src_root.join(&f.rel),
                        &partial.join(&f.rel),
                        cancel,
                        paused,
                        counters,
                        copy_file,
                    ) {
                        if let Ok(mut slot) = first_err.lock() {
                            if slot.is_none() {
                                *slot = Some(format!("{}：{e}", f.rel.display()));
                            }
                        }
                        return;
                    }
                }
            });
        }
    });
    match first_err.into_inner().ok().flatten() {
        Some(e) => Err(e),
        None => {
            if cancel.load(Ordering::Acquire) {
                Err("操作已取消".into())
            } else {
                Ok(())
            }
        }
    }
}

/// 整树复制到 `job.dst` 的临时目录 → 提交（替换=备份换入 / 否则不覆盖）→ 若剪切则删源。
/// 任何失败都保留 partial 目录并报告其位置；源保持原样。
fn copy_dir_item(
    job: &Job,
    cut: bool,
    cancel: &AtomicBool,
    paused: &AtomicBool,
    counters: &Counters,
    copy_file: Copier<'_>,
    threads: usize,
) -> Result<(), String> {
    let (entries, bytes) = scan_tree(&job.src)?;
    counters.add_total(bytes);
    // 目录本身就占目标名额：不存在时创建（已存在说明有并发/残留，避免复用它）
    let partial = unique_partial_path(&job.dst);
    std::fs::create_dir(&partial)
        .map_err(|e| format!("无法创建临时目录 {}：{e}", partial.display()))?;

    let copy_all = |partial: &Path| -> Result<(), String> {
        let mut dirs: Vec<&TreeEntry> = entries.iter().filter(|e| e.is_dir).collect();
        dirs.sort_by_key(|e| e.rel.components().count());
        for d in &dirs {
            let to = partial.join(&d.rel);
            std::fs::create_dir(&to)
                .map_err(|e| format!("创建目录失败 {}：{e}", d.rel.display()))?;
        }
        copy_tree_files(
            &entries,
            &job.src,
            partial,
            cancel,
            paused,
            counters,
            copy_file,
            threads,
        )?;
        // 目录时间/属性在子项全部就位后自底向上恢复，避免被子项创建刷新。
        for d in dirs.iter().rev() {
            let _ = preserve_meta(&job.src.join(&d.rel), &partial.join(&d.rel));
        }
        let _ = preserve_meta(&job.src, partial);
        Ok(())
    };
    if let Err(e) = copy_all(&partial) {
        let head = if cancel.load(Ordering::Acquire) {
            "目录复制已取消".to_string()
        } else {
            e
        };
        return Err(format!(
            "{head}；部分目录副本保留在 {}",
            partial.display()
        ));
    }
    if job.replace {
        backup_swap_commit(&partial, &job.dst)?;
    } else {
        rename_no_replace(&partial, &job.dst).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!(
                    "目标已被创建；未覆盖，副本在 {}",
                    partial.display()
                )
            } else {
                format!("提交失败：{e}；副本在 {}", partial.display())
            }
        })?;
    }
    if cut {
        if let Err(e) = remove_tree(&job.src) {
            return Err(format!(
                "已完整复制到 {}，但删除源失败：{e}（保留两份）",
                job.dst.display()
            ));
        }
    }
    Ok(())
}

enum FastMove {
    Done,
    NeedCopy,
}

/// 同卷快速移动（文件）：先尝试改名；跨卷或其它失败原因返回 `NeedCopy` 走复制+删源。
fn try_fast_move_file(src: &Path, dst: &Path, replace: bool) -> Result<FastMove, String> {
    if !replace {
        match rename_no_replace(src, dst) {
            Ok(()) => Ok(FastMove::Done),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err("目标已存在；不会覆盖或合并".into())
            }
            Err(_) => Ok(FastMove::NeedCopy),
        }
    } else if is_dir_path(dst) {
        // 文件替换同名目录：改名备份目录，再换入；失败则还原走复制路径。
        let backup = unique_backup_path(dst);
        rename_no_replace(dst, &backup).map_err(|e| format!("无法替换目标目录：{e}"))?;
        match rename_no_replace(src, dst) {
            Ok(()) => {
                let _ = remove_tree(&backup);
                Ok(FastMove::Done)
            }
            Err(_) => {
                let _ = rename_no_replace(&backup, dst);
                Ok(FastMove::NeedCopy)
            }
        }
    } else {
        match move_replace_file(src, dst) {
            Ok(()) => Ok(FastMove::Done),
            Err(_) => Ok(FastMove::NeedCopy),
        }
    }
}

/// 同卷快速移动（目录）。
fn try_fast_move_dir(src: &Path, dst: &Path, replace: bool) -> Result<FastMove, String> {
    if !replace {
        match rename_no_replace(src, dst) {
            Ok(()) => Ok(FastMove::Done),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err("目标已存在；不会覆盖或合并".into())
            }
            Err(_) => Ok(FastMove::NeedCopy),
        }
    } else if !exists(dst) {
        match rename_no_replace(src, dst) {
            Ok(()) => Ok(FastMove::Done),
            Err(_) => Ok(FastMove::NeedCopy),
        }
    } else {
        let backup = unique_backup_path(dst);
        rename_no_replace(dst, &backup).map_err(|e| format!("无法替换目标：{e}"))?;
        match rename_no_replace(src, dst) {
            Ok(()) => {
                if is_dir_path(&backup) {
                    let _ = remove_tree(&backup);
                } else {
                    clear_readonly(&backup);
                    let _ = std::fs::remove_file(&backup);
                }
                Ok(FastMove::Done)
            }
            Err(_) => {
                let _ = rename_no_replace(&backup, dst);
                Ok(FastMove::NeedCopy)
            }
        }
    }
}

fn process_job(
    job: &Job,
    cut: bool,
    cancel: &AtomicBool,
    paused: &AtomicBool,
    counters: &Counters,
    copy_file: Copier<'_>,
    threads: usize,
) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("操作已取消".into());
    }
    let meta = std::fs::symlink_metadata(&job.src).map_err(|e| format!("无法读取源：{e}"))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err("文件操作拒绝重解析点/挂载路径".into());
        }
    }
    if meta.is_symlink() {
        return Err("暂不操作符号链接".into());
    }
    let is_dir = meta.is_dir();
    if is_dir != job.is_dir {
        return Err("源类型已变化；未执行".into());
    }
    if !is_dir && !meta.is_file() {
        return Err("只处理普通文件与目录".into());
    }
    if same_path(&job.src, &job.dst) {
        return Err("源与目标相同".into());
    }
    let Some(parent) = job.dst.parent() else {
        return Err("目标没有父目录".into());
    };
    if !parent.is_dir() {
        return Err("目标目录不可用；没有执行此项".into());
    }
    if is_dir {
        ensure_not_inside(&job.src, &job.dst)?;
        if cut {
            match try_fast_move_dir(&job.src, &job.dst, job.replace)? {
                FastMove::Done => return Ok(()),
                FastMove::NeedCopy => {}
            }
        }
        copy_dir_item(job, cut, cancel, paused, counters, copy_file, threads)
    } else {
        if cut {
            match try_fast_move_file(&job.src, &job.dst, job.replace)? {
                FastMove::Done => return Ok(()),
                FastMove::NeedCopy => {}
            }
        }
        copy_file_item(job, cut, cancel, paused, counters, copy_file)
    }
}

/// 按计划执行传输。`cut=true` 表示移动（同卷走改名，跨卷走复制→删源）。
/// `counters.total_bytes` 由调用方预置顶层文件总大小；目录树发现的大小会在开始时追加。
/// 线程数按目标卷的盘型自动选择（见 [`threads_for_destination`]）。
pub fn run(
    jobs: &[Job],
    cut: bool,
    cancel: &AtomicBool,
    paused: &AtomicBool,
    counters: &Counters,
) -> Summary {
    let native = |src: &Path, dst: &Path, ctl: &CopyCtl<'_>| copy_file_native(src, dst, ctl);
    let dest_hint = jobs.first().and_then(|j| j.dst.parent());
    let threads = match dest_hint {
        Some(dest) if jobs.len() > 1 => threads_for_destination(dest, jobs.len()),
        _ => 1,
    };
    run_parallel_with(jobs, cut, cancel, paused, counters, &native, threads)
}

/// 同 [`run`]，但单文件复制原语可注入（跨卷/失败路径的单测用）；单线程顺序执行。
pub fn run_with(
    jobs: &[Job],
    cut: bool,
    cancel: &AtomicBool,
    paused: &AtomicBool,
    counters: &Counters,
    copy_file: Copier<'_>,
) -> Summary {
    run_parallel_with(jobs, cut, cancel, paused, counters, copy_file, 1)
}

/// 同 [`run`]，可注入复制原语并显式指定并发线程数。
pub fn run_parallel_with(
    jobs: &[Job],
    cut: bool,
    cancel: &AtomicBool,
    paused: &AtomicBool,
    counters: &Counters,
    copy_file: Copier<'_>,
    threads: usize,
) -> Summary {
    let threads = threads.max(1);
    let mut out = Summary::default();
    if jobs.is_empty() {
        return out;
    }
    if threads <= 1 || jobs.len() <= 1 {
        for job in jobs {
            if cancel.load(Ordering::Acquire) {
                out.cancelled = true;
                break;
            }
            match process_job(job, cut, cancel, paused, counters, copy_file, 1) {
                Ok(()) => {
                    counters.items_done.fetch_add(1, Ordering::Relaxed);
                    out.completed.push(job.src.clone());
                }
                Err(e) => {
                    if cancel.load(Ordering::Acquire) {
                        out.cancelled = true;
                        break;
                    }
                    counters.items_done.fetch_add(1, Ordering::Relaxed);
                    counters.items_failed.fetch_add(1, Ordering::Relaxed);
                    out.failed.push((job.src.clone(), e));
                }
            }
        }
        out.cancelled |= cancel.load(Ordering::Acquire);
        return out;
    }
    // 分组：小文件/目录按目标父目录分片（同目录不并发）；≥8MB 的大文件走独立通道。
    const BIG_FILE: u64 = 8 * 1024 * 1024;
    let mut groups: HashMap<String, Vec<(usize, Job)>> = HashMap::new();
    let mut big: VecDeque<(usize, Job)> = VecDeque::new();
    for (idx, job) in jobs.iter().enumerate() {
        let is_big = !job.is_dir
            && std::fs::symlink_metadata(&job.src)
                .map(|m| m.len() >= BIG_FILE)
                .unwrap_or(false);
        if is_big {
            big.push_back((idx, job.clone()));
        } else {
            let parent_key = job
                .dst
                .parent()
                .map(path_key)
                .unwrap_or_else(|| format!("#{idx}"));
            groups.entry(parent_key).or_default().push((idx, job.clone()));
        }
    }
    let tasks: VecDeque<Task> = groups.into_values().map(Task::Group).collect();
    let work: Mutex<(VecDeque<Task>, VecDeque<(usize, Job)>)> = Mutex::new((tasks, big));
    let results: Mutex<Vec<(usize, Result<(), String>)>> = Mutex::new(Vec::new());
    let workers = threads.min(jobs.len()).max(1);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let next: Option<Task> = match work.lock() {
                    Ok(mut w) => {
                        if let Some(b) = w.1.pop_front() {
                            Some(Task::Big(b))
                        } else {
                            w.0.pop_front()
                        }
                    }
                    Err(_) => None,
                };
                let Some(task) = next else {
                    return;
                };
                match task {
                    Task::Big((idx, job)) => {
                        if cancel.load(Ordering::Acquire) {
                            return;
                        }
                        let r = process_job(&job, cut, cancel, paused, counters, copy_file, 1);
                        finish_task(idx, r, cancel, counters, &results);
                    }
                    Task::Group(items) => {
                        for (idx, job) in items {
                            if cancel.load(Ordering::Acquire) {
                                return;
                            }
                            let r = process_job(
                                &job, cut, cancel, paused, counters, copy_file, threads,
                            );
                            let stop = r.is_err() && cancel.load(Ordering::Acquire);
                            finish_task(idx, r, cancel, counters, &results);
                            if stop {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    let mut collected = results.into_inner().unwrap_or_default();
    collected.sort_by_key(|(idx, _)| *idx);
    out.cancelled = cancel.load(Ordering::Acquire);
    for (idx, r) in collected {
        let src = jobs.get(idx).map(|j| j.src.clone()).unwrap_or_default();
        match r {
            Ok(()) => out.completed.push(src),
            Err(e) => out.failed.push((src, e)),
        }
    }
    out
}

enum Task {
    Group(Vec<(usize, Job)>),
    Big((usize, Job)),
}

fn finish_task(
    idx: usize,
    r: Result<(), String>,
    cancel: &AtomicBool,
    counters: &Counters,
    results: &Mutex<Vec<(usize, Result<(), String>)>>,
) {
    if r.is_err() && cancel.load(Ordering::Acquire) {
        return;
    }
    counters.items_done.fetch_add(1, Ordering::Relaxed);
    if r.is_err() {
        counters.items_failed.fetch_add(1, Ordering::Relaxed);
    }
    if let Ok(mut slot) = results.lock() {
        slot.push((idx, r));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "findx-xfer-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn job(src: &Path, dst: &Path, is_dir: bool, replace: bool) -> Job {
        Job {
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            is_dir,
            replace,
        }
    }

    fn no_flags() -> (AtomicBool, AtomicBool, Counters) {
        (AtomicBool::new(false), AtomicBool::new(false), Counters::new())
    }

    #[test]
    fn detect_conflicts_matrix() {
        let root = temp_root("conflict");
        let dest = root.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        // 源
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("b.txt"), "b").unwrap();
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("f"), "f").unwrap();
        // 目标
        std::fs::write(dest.join("a.txt"), "old").unwrap();
        std::fs::create_dir_all(dest.join("d")).unwrap();
        std::fs::write(dest.join("e"), "file").unwrap();
        std::fs::create_dir_all(dest.join("f")).unwrap();

        let sources: Vec<PathBuf> = ["a.txt", "b.txt", "d", "e", "f"]
            .iter()
            .map(|n| root.join(n))
            .collect();
        let conflicts = detect_conflicts(&sources, &dest);
        assert_eq!(conflicts.len(), 4);
        assert_eq!(conflicts[0].kind, ConflictKind::FileExists);
        assert_eq!(conflicts[1].dst, dest.join("d"));
        assert_eq!(conflicts[1].kind, ConflictKind::DirExists);
        assert_eq!(conflicts[2].kind, ConflictKind::TypeMismatch);
        assert_eq!(conflicts[3].kind, ConflictKind::TypeMismatch);
        assert!(conflicts.iter().all(|c| c.src != root.join("b.txt")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn keep_both_extends_name_with_extension() {
        let root = temp_root("keepboth");
        let dst = root.join("报告.txt");
        assert_eq!(keep_both_destination(&dst, false), root.join("报告 (2).txt"));
        std::fs::write(&dst, "x").unwrap();
        std::fs::write(root.join("报告 (2).txt"), "x").unwrap();
        assert_eq!(keep_both_destination(&dst, false), root.join("报告 (3).txt"));
        // 目录名里的点不拆扩展名
        let dir = root.join("v1.2");
        assert_eq!(keep_both_destination(&dir, true), root.join("v1.2 (2)"));
        // dotfile 不拆
        let dot = root.join(".env");
        assert_eq!(keep_both_destination(&dot, false), root.join(".env (2)"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn plan_jobs_answers_matrix() {
        let root = temp_root("plan");
        let dest = root.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("b.txt"), "b").unwrap();
        std::fs::write(dest.join("a.txt"), "old").unwrap();
        let sources = vec![root.join("a.txt"), root.join("b.txt")];

        let (jobs, skipped) = plan_jobs(&sources, &dest, &|_| ConflictAction::Skip);
        assert_eq!(skipped, 1);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].dst, dest.join("b.txt"));
        assert!(!jobs[0].replace);

        let (jobs, skipped) = plan_jobs(&sources, &dest, &|_| ConflictAction::Replace);
        assert_eq!((skipped, jobs.len()), (0, 2));
        assert!(jobs[0].replace);
        assert!(!jobs[1].replace);

        let (jobs, skipped) = plan_jobs(&sources, &dest, &|_| ConflictAction::KeepBoth);
        assert_eq!((skipped, jobs.len()), (0, 2));
        assert_eq!(jobs[0].dst, dest.join("a (2).txt"));
        assert!(!jobs[0].replace);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_file_replaces_atomically_and_leaves_no_partial() {
        let root = temp_root("replace");
        let src = root.join("new.txt");
        let dst = root.join("old.txt");
        std::fs::write(&src, "new content").unwrap();
        std::fs::write(&dst, "old content").unwrap();
        let (cancel, paused, counters) = no_flags();
        counters.add_total(11);
        let s = run(&[job(&src, &dst, false, true)], false, &cancel, &paused, &counters);
        assert_eq!(s.completed.len(), 1, "{:?}", s.failed);
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "new content");
        assert!(src.exists());
        assert_eq!(counters.done(), 11);
        let leftover: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(PARTIAL_TAG))
            .collect();
        assert!(leftover.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_replace_never_overwrites_destination() {
        let root = temp_root("noreplace");
        let src = root.join("a.txt");
        let dst = root.join("b.txt");
        std::fs::write(&src, "source").unwrap();
        std::fs::write(&dst, "keep").unwrap();
        let (cancel, paused, counters) = no_flags();
        let s = run(&[job(&src, &dst, false, false)], false, &cancel, &paused, &counters);
        assert!(s.completed.is_empty());
        assert_eq!(s.failed.len(), 1);
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "keep");
        assert!(src.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelled_copy_keeps_partial_and_creates_no_destination() {
        let root = temp_root("cancel");
        let src = root.join("big.bin");
        let dst = root.join("out.bin");
        std::fs::write(&src, vec![7u8; 4096]).unwrap();
        let cancel = AtomicBool::new(false);
        let paused = AtomicBool::new(false);
        let counters = Counters::new();
        let mock = |_src: &Path, partial: &Path, ctl: &CopyCtl<'_>| -> Result<(), String> {
            use std::io::Write;
            let mut f = std::fs::File::create(partial).map_err(|e| e.to_string())?;
            f.write_all(&[1u8; 128]).map_err(|e| e.to_string())?;
            ctl.report(128);
            ctl.cancel.store(true, Ordering::Release);
            Err("操作已取消".into())
        };
        let s = run_with(
            &[job(&src, &dst, false, false)],
            false,
            &cancel,
            &paused,
            &counters,
            &mock,
        );
        assert!(s.cancelled);
        assert!(s.failed.is_empty());
        assert!(s.completed.is_empty());
        assert!(!dst.exists(), "取消不得留下目标文件");
        let partials: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(PARTIAL_TAG))
            .collect();
        assert_eq!(partials.len(), 1, "部分副本应保留且可见");
        assert_eq!(std::fs::metadata(partials[0].path()).unwrap().len(), 128);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cross_volume_dir_move_failure_keeps_source_and_no_dest() {
        let root = temp_root("xvolfail");
        let src_dir = root.join("tree");
        std::fs::create_dir_all(src_dir.join("sub")).unwrap();
        std::fs::write(src_dir.join("a.txt"), "aaa").unwrap();
        std::fs::write(src_dir.join("sub/b.txt"), "bbb").unwrap();
        std::fs::write(src_dir.join("sub/c.txt"), "ccc").unwrap();
        let dst_dir = root.join("moved");
        let cancel = AtomicBool::new(false);
        let paused = AtomicBool::new(false);
        let counters = Counters::new();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let mock = |src: &Path, dst: &Path, _ctl: &CopyCtl<'_>| -> Result<(), String> {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if n == 2 {
                return Err("磁盘已满".into());
            }
            std::fs::copy(src, dst).map(|_| ()).map_err(|e| e.to_string())
        };
        let err = copy_dir_item(
            &job(&src_dir, &dst_dir, true, false),
            true,
            &cancel,
            &paused,
            &counters,
            &mock,
            1,
        )
        .expect_err("第三个文件失败应中止整个目录移动");
        let msg = &err;
        assert!(msg.contains("磁盘已满"), "{msg}");
        assert!(msg.contains(PARTIAL_TAG), "消息应指明临时副本位置：{msg}");
        // 源完整保留
        assert_eq!(std::fs::read_to_string(src_dir.join("a.txt")).unwrap(), "aaa");
        assert_eq!(std::fs::read_to_string(src_dir.join("sub/b.txt")).unwrap(), "bbb");
        assert_eq!(std::fs::read_to_string(src_dir.join("sub/c.txt")).unwrap(), "ccc");
        // 目标不存在，partial 保留
        assert!(!dst_dir.exists());
        let partials = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(PARTIAL_TAG))
            .count();
        assert_eq!(partials, 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_dir_then_delete_source_for_cross_volume_move() {
        let root = temp_root("xvolok");
        let src_dir = root.join("tree");
        std::fs::create_dir_all(src_dir.join("sub")).unwrap();
        std::fs::write(src_dir.join("a.txt"), "aaa").unwrap();
        std::fs::write(src_dir.join("sub/b.txt"), "bbb").unwrap();
        let dst_dir = root.join("moved");
        let (cancel, paused, counters) = no_flags();
        let native = |s: &Path, d: &Path, c: &CopyCtl<'_>| copy_file_native(s, d, c);
        // 直接走 copy_dir_item(cut=true)，模拟跨卷（跳过同卷 rename）
        copy_dir_item(
            &job(&src_dir, &dst_dir, true, false),
            true,
            &cancel,
            &paused,
            &counters,
            &native,
            1,
        )
        .unwrap();
        assert!(!src_dir.exists(), "提交后应删源");
        assert_eq!(std::fs::read_to_string(dst_dir.join("a.txt")).unwrap(), "aaa");
        assert_eq!(std::fs::read_to_string(dst_dir.join("sub/b.txt")).unwrap(), "bbb");
        assert_eq!(counters.done(), 6);
        assert_eq!(counters.total(), 6);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dir_replace_swaps_and_cleans_backup() {
        let root = temp_root("dirreplace");
        let src = root.join("newdir");
        let dst = root.join("newdir"); // 同名 → 用 parent 区分
        let parent_a = root.join("a");
        let parent_b = root.join("b");
        std::fs::create_dir_all(parent_a.join("newdir")).unwrap();
        std::fs::create_dir_all(parent_b.join("newdir/old_sub")).unwrap();
        std::fs::write(parent_a.join("newdir/fresh.txt"), "fresh").unwrap();
        std::fs::write(parent_b.join("newdir/old_sub/stale.txt"), "stale").unwrap();
        let _ = (src, dst);
        let (cancel, paused, counters) = no_flags();
        let s = run(
            &[job(
                &parent_a.join("newdir"),
                &parent_b.join("newdir"),
                true,
                true,
            )],
            false,
            &cancel,
            &paused,
            &counters,
        );
        assert_eq!(s.completed.len(), 1, "{:?}", s.failed);
        assert!(parent_b.join("newdir/fresh.txt").exists());
        assert!(!parent_b.join("newdir/old_sub").exists());
        let leftovers = std::fs::read_dir(&parent_b)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(OLD_TAG))
            .count();
        assert_eq!(leftovers, 0, "替换后应清理备份");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_cannot_be_copied_into_itself() {
        let root = temp_root("inside");
        let src = root.join("tree");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("x.txt"), "x").unwrap();
        let (cancel, paused, counters) = no_flags();
        let s = run(
            &[job(&src, &src.join("sub/tree"), true, false)],
            false,
            &cancel,
            &paused,
            &counters,
        );
        assert_eq!(s.failed.len(), 1);
        assert!(s.failed[0].1.contains("自身内部"), "{}", s.failed[0].1);
        assert!(!src.join("sub/tree").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn paused_copy_waits_then_resumes() {
        let root = temp_root("pause");
        let src = root.join("src.bin");
        let dst = root.join("dst.bin");
        std::fs::write(&src, vec![9u8; 64 * 1024]).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(true));
        let counters = Arc::new(Counters::new());
        let c2 = cancel.clone();
        let p2 = paused.clone();
        let n2 = counters.clone();
        let s_path = src.clone();
        let d_path = dst.clone();
        let handle = std::thread::spawn(move || {
            run(
                &[job(&s_path, &d_path, false, false)],
                false,
                &c2,
                &p2,
                &n2,
            )
        });
        std::thread::sleep(Duration::from_millis(120));
        assert!(!dst.exists(), "暂停期间不应产出目标文件");
        paused.store(false, Ordering::Release);
        let s = handle.join().unwrap();
        assert_eq!(s.completed.len(), 1, "{:?}", s.failed);
        assert_eq!(std::fs::metadata(&dst).unwrap().len(), 64 * 1024);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "manual: 真实大文件字节级进度（CopyFileExW 回调）"]
    fn manual_progress_callback_advances_during_copy() {
        let root = temp_root("bigprog");
        let src = root.join("big.bin");
        let dst = root.join("out.bin");
        let len = 256u64 * 1024 * 1024;
        {
            let f = std::fs::File::create(&src).unwrap();
            f.set_len(len).unwrap(); // NTFS 预分配零填充，创建快
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(Counters::new());
        counters.add_total(len);
        let (c2, p2, n2, s2, d2) = (
            cancel.clone(),
            paused.clone(),
            counters.clone(),
            src.clone(),
            dst.clone(),
        );
        let started = std::time::Instant::now();
        let handle = std::thread::spawn(move || {
            run(&[job(&s2, &d2, false, false)], false, &c2, &p2, &n2)
        });
        let mut intermediate = 0usize;
        let mut max_seen = 0u64;
        loop {
            let done = counters.done();
            if done > 0 && done < len {
                intermediate += 1;
                max_seen = max_seen.max(done);
            }
            if handle.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let s = handle.join().unwrap();
        let elapsed = started.elapsed();
        println!(
            "256MB copy in {elapsed:?}, intermediate samples={intermediate}, max intermediate={max_seen}"
        );
        assert_eq!(s.completed.len(), 1, "{:?}", s.failed);
        assert_eq!(std::fs::metadata(&dst).unwrap().len(), len);
        assert!(intermediate > 0, "复制过程中应能观察到中间字节进度（CopyFileExW 回调）");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn copy_preserves_attributes_and_timestamps() {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, FILE_WRITE_ATTRIBUTES, SetFileAttributesW, SetFileTime,
        };
        use windows::core::PCWSTR;
        let root = temp_root("meta");
        let src = root.join("meta.txt");
        let dst = root.join("copy.txt");
        std::fs::write(&src, "metadata fixture").unwrap();
        // 设定一个可辨识的创建时间（2001-09-09T01:46:40Z FILETIME）与隐藏属性
        let creation = FILETIME {
            dwLowDateTime: 0x1B2_0000,
            dwHighDateTime: 0x01C9_D000,
        };
        let wide: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_HIDDEN).unwrap();
        }
        {
            use std::os::windows::io::AsRawHandle;
            let f = std::fs::OpenOptions::new()
                .access_mode(FILE_WRITE_ATTRIBUTES.0)
                .share_mode(7)
                .open(&src)
                .unwrap();
            unsafe {
                SetFileTime(
                    windows::Win32::Foundation::HANDLE(f.as_raw_handle()),
                    Some(&creation),
                    None,
                    None,
                )
                .unwrap();
            }
        }
        let (cancel, paused, counters) = no_flags();
        let s = run(&[job(&src, &dst, false, false)], false, &cancel, &paused, &counters);
        assert_eq!(s.completed.len(), 1, "{:?}", s.failed);
        let sm = std::fs::symlink_metadata(&src).unwrap();
        let dm = std::fs::symlink_metadata(&dst).unwrap();
        assert_eq!(
            dm.creation_time(),
            creation.dwLowDateTime as u64 | ((creation.dwHighDateTime as u64) << 32)
        );
        assert_eq!(dm.last_write_time(), sm.last_write_time());
        assert_eq!(dm.file_attributes() & 0x2, 0x2, "隐藏属性应保留");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn threads_for_disk_kind_table() {
        assert_eq!(threads_for(DiskKind::Hdd, 16), 1);
        assert_eq!(threads_for(DiskKind::Usb, 16), 1);
        assert_eq!(threads_for(DiskKind::Network, 16), 2);
        assert_eq!(threads_for(DiskKind::Unknown, 1), 1);
        assert_eq!(threads_for(DiskKind::SataSsd, 16), 8);
        assert_eq!(threads_for(DiskKind::SataSsd, 6), 6);
        assert_eq!(threads_for(DiskKind::Nvme, 32), 16);
        assert_eq!(threads_for(DiskKind::Nvme, 10), 10);
        assert_eq!(threads_for(DiskKind::Nvme, 2), 2);
    }

    #[test]
    fn classify_bus_covers_nvme_usb_network_and_seek_penalty() {
        assert_eq!(classify_bus(None, Some(false)), DiskKind::Unknown);
        assert_eq!(classify_bus(Some(0x11), None), DiskKind::Nvme);
        assert_eq!(classify_bus(Some(0x7), Some(false)), DiskKind::Usb);
        assert_eq!(classify_bus(Some(0x9), None), DiskKind::Network);
        assert_eq!(classify_bus(Some(0xB), Some(true)), DiskKind::Hdd);
        assert_eq!(classify_bus(Some(0xB), Some(false)), DiskKind::SataSsd);
        assert_eq!(classify_bus(Some(0xB), None), DiskKind::Unknown);
        assert_eq!(classify_bus(Some(0xFF), Some(false)), DiskKind::Unknown);
    }

    #[test]
    #[ignore = "manual: 小文件并发复制吞吐对比（1 线程 vs 8 线程）"]
    fn manual_bench_small_files_parallel_speedup() {
        let root = temp_root("sbench");
        let src = root.join("src");
        for d in 0..10 {
            let dir = src.join(format!("d{d}"));
            std::fs::create_dir_all(&dir).unwrap();
            for i in 0..400 {
                std::fs::write(dir.join(format!("f{i}.txt")), b"hello world").unwrap();
            }
        }
        let (cancel, paused, counters) = no_flags();
        let native = |s: &Path, d: &Path, c: &CopyCtl<'_>| copy_file_native(s, d, c);
        let t0 = std::time::Instant::now();
        copy_dir_item(
            &job(&src, &root.join("out1"), true, false),
            false,
            &cancel,
            &paused,
            &counters,
            &native,
            1,
        )
        .unwrap();
        let seq = t0.elapsed();
        let counters8 = Counters::new();
        let t0 = std::time::Instant::now();
        copy_dir_item(
            &job(&src, &root.join("out8"), true, false),
            false,
            &cancel,
            &paused,
            &counters8,
            &native,
            8,
        )
        .unwrap();
        let par = t0.elapsed();
        println!(
            "4000 files: seq={seq:?} ({:.0}/s) par8={par:?} ({:.0}/s) speedup={:.2}x",
            4000.0 / seq.as_secs_f64(),
            4000.0 / par.as_secs_f64(),
            seq.as_secs_f64() / par.as_secs_f64()
        );
        assert_eq!(counters8.done(), counters.done());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disk_kind_detection_is_safe_for_temp_and_unc() {
        let root = temp_root("diskkind");
        let kind = detect_disk_kind(&root);
        println!("temp dir disk kind = {kind:?}");
        assert_eq!(
            detect_disk_kind(Path::new(r"\\server\share\folder")),
            DiskKind::Unknown
        );
        assert_eq!(threads_for_destination(&root, 1), 1);
        assert!(threads_for_destination(&root, 8) >= 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parallel_groups_copy_all_files_and_count_items() {
        let root = temp_root("parallel");
        let mut jobs = Vec::new();
        for d in 0..4 {
            let dest = root.join(format!("dest{d}"));
            std::fs::create_dir_all(&dest).unwrap();
            for i in 0..10 {
                let src = root.join(format!("s{d}_{i}.txt"));
                std::fs::write(&src, format!("{d}-{i}")).unwrap();
                jobs.push(job(&src, &dest.join(format!("s{d}_{i}.txt")), false, false));
            }
        }
        let (cancel, paused, counters) = no_flags();
        counters.add_total(4 * 10 * 3);
        let native = |s: &Path, d: &Path, c: &CopyCtl<'_>| copy_file_native(s, d, c);
        let s = run_parallel_with(&jobs, false, &cancel, &paused, &counters, &native, 4);
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(s.completed.len(), 40);
        assert_eq!(counters.items_done.load(Ordering::Relaxed), 40);
        assert_eq!(counters.items_failed.load(Ordering::Relaxed), 0);
        assert_eq!(counters.done(), 120);
        // 结果按原始 job 顺序返回
        assert_eq!(s.completed[0], jobs[0].src);
        assert_eq!(s.completed[39], jobs[39].src);
        for (d, job) in jobs.iter().enumerate() {
            let _ = d;
            assert!(job.dst.exists(), "{:?} 应已复制", job.dst);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parallel_cancel_before_start_copies_nothing() {
        let root = temp_root("parallelcancel");
        let dest = root.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let mut jobs = Vec::new();
        for i in 0..8 {
            let src = root.join(format!("{i}.txt"));
            std::fs::write(&src, "x").unwrap();
            jobs.push(job(&src, &dest.join(format!("{i}.txt")), false, false));
        }
        let cancel = AtomicBool::new(true);
        let paused = AtomicBool::new(false);
        let counters = Counters::new();
        let native = |s: &Path, d: &Path, c: &CopyCtl<'_>| copy_file_native(s, d, c);
        let s = run_parallel_with(&jobs, false, &cancel, &paused, &counters, &native, 4);
        assert!(s.cancelled);
        assert!(s.completed.is_empty());
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dir_tree_copy_parallel_shards_match_sequential_result() {
        let root = temp_root("treeparallel");
        let src = root.join("tree");
        for sub in 0..5 {
            let dir = src.join(format!("sub{sub}"));
            std::fs::create_dir_all(&dir).unwrap();
            for i in 0..20 {
                std::fs::write(dir.join(format!("f{i}.txt")), format!("{sub}:{i}")).unwrap();
            }
        }
        let dst = root.join("copy");
        let (cancel, paused, counters) = no_flags();
        let native = |s: &Path, d: &Path, c: &CopyCtl<'_>| copy_file_native(s, d, c);
        copy_dir_item(
            &job(&src, &dst, true, false),
            false,
            &cancel,
            &paused,
            &counters,
            &native,
            4,
        )
        .unwrap();
        for sub in 0..5 {
            for i in 0..20 {
                assert_eq!(
                    std::fs::read_to_string(dst.join(format!("sub{sub}/f{i}.txt"))).unwrap(),
                    format!("{sub}:{i}")
                );
            }
        }
        let expected: u64 = (0..5)
            .flat_map(|s| (0..20).map(move |i| format!("{s}:{i}").len() as u64))
            .sum();
        assert_eq!(counters.total(), expected);
        assert_eq!(counters.done(), expected, "并发分片后字节计数应精确合计一次");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn large_file_jobs_use_big_channel_in_parallel_run() {
        let root = temp_root("bigchan");
        let dest = root.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let big = root.join("big.bin");
        // 9 MB（稀疏文件不占实际空间但读出来仍是 9 MB 零字节）
        {
            let f = std::fs::File::create(&big).unwrap();
            f.set_len(9 * 1024 * 1024).unwrap();
        }
        let small = root.join("small.txt");
        std::fs::write(&small, "hi").unwrap();
        let jobs = vec![
            job(&big, &dest.join("big.bin"), false, false),
            job(&small, &dest.join("small.txt"), false, false),
        ];
        let (cancel, paused, counters) = no_flags();
        let native = |s: &Path, d: &Path, c: &CopyCtl<'_>| copy_file_native(s, d, c);
        let s = run_parallel_with(&jobs, false, &cancel, &paused, &counters, &native, 2);
        assert!(s.failed.is_empty(), "{:?}", s.failed);
        assert_eq!(s.completed.len(), 2);
        assert_eq!(std::fs::metadata(dest.join("big.bin")).unwrap().len(), 9 * 1024 * 1024);
        std::fs::remove_dir_all(root).unwrap();
    }
}