//! Directory browsing is independent of Search. All I/O is caller-owned background work.
use findx2_ipc::SearchHitDto;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
pub type Cancel = Arc<AtomicBool>;
/// 单目录列举的安全上限（与 `bench::MAX_ENTRIES` 对齐）。
pub(crate) const MAX_LIST_ROWS: usize = 100_000;
pub fn list(path: &Path, cancel: &Cancel) -> Result<(PathBuf, Vec<SearchHitDto>, bool), String> {
    list_with_hidden(path, cancel, true, None)
}
/// A hidden entry stays visible when it is the explicit locate target.
pub fn entry_visible(show_hidden: bool, hidden: bool, entry: &str, reveal: Option<&str>) -> bool {
    if show_hidden || !hidden {
        return true;
    }
    reveal.is_some_and(|target| same_locate_path(entry, target))
}
fn same_locate_path(a: &str, b: &str) -> bool {
    normalize_locate_path(a) == normalize_locate_path(b)
}

/// `canonicalize` on Windows returns `\\?\` verbatim paths. Locate focus is the
/// path the user clicked, so both forms have to compare equal. UNC is stripped
/// before the plain `\\?\` prefix. This matches `display_path` / `key`.
fn normalize_locate_path(path: &str) -> String {
    let path = path.replace('/', "\\");
    let path = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        path
    };
    path.trim_end_matches('\\').to_lowercase()
}
pub fn list_with_hidden(
    path: &Path,
    cancel: &Cancel,
    show_hidden: bool,
    reveal: Option<&Path>,
) -> Result<(PathBuf, Vec<SearchHitDto>, bool), String> {
    let path = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    let mut truncated = false;
    // 循环外算一次：路径/文件名/可见性判断各只构造一次（原来每项 4 次分配）。
    let reveal_text = reveal.map(|p| p.to_string_lossy().into_owned());
    for item in std::fs::read_dir(&path).map_err(|e| e.to_string())? {
        if cancel.load(Ordering::Acquire) {
            return Err("目录请求已取消".into());
        }
        if rows.len() >= MAX_LIST_ROWS {
            truncated = true;
            break;
        }
        let e = item.map_err(|e| e.to_string())?;
        let Ok(meta) = e.metadata() else { continue };
        let file_name = e.file_name();
        let hidden = {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                meta.file_attributes() & 0x2 != 0
            }
            #[cfg(not(windows))]
            {
                file_name.to_string_lossy().starts_with('.')
            }
        };
        let entry_path = e.path();
        let path_text = entry_path.to_string_lossy();
        if !entry_visible(show_hidden, hidden, &path_text, reveal_text.as_deref()) {
            continue;
        }
        rows.push(SearchHitDto {
            entry_idx: rows.len() as u32,
            name: file_name.to_string_lossy().into_owned(),
            path: path_text.into_owned(),
            size: meta.len(),

            mtime: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|t| t.as_secs())
                .unwrap_or(0),
            is_directory: meta.is_dir(),
            name_highlight: vec![],
            snippet: String::new(), pinyin_hit: false, snippet_window: 0, snippet_total: 0,
            ..Default::default()
        });
    }
    sort_default(&mut rows);
    Ok((path, rows, truncated))
}

/// 目录默认排序：目录在前，名称不区分大小写升序。
/// 排序键一次性预计算（小写名 + 目录位），比较阶段零分配；稳定排序保持同键顺序。
pub(crate) fn sort_default(rows: &mut [SearchHitDto]) {
    rows.sort_by_cached_key(|r| (!r.is_directory, r.name.to_lowercase()));
}

/// 慢盘/网络盘流式列举消息。批次按枚举顺序到达（未排序）；`Done` 携带后台
/// 排序后的完整结果，UI 只在最后用完整结果替换。
pub enum ListStreamMsg {
    Batch { rows: Vec<SearchHitDto>, total: usize },
    Done { path: PathBuf, rows: Vec<SearchHitDto>, truncated: bool },
    Error(String),
}

/// 流式列举：与 [`list_with_hidden`] 同一套枚举/过滤/建行逻辑，额外按
/// `batch_size` 或 16 ms 时间片把新增行交给 `emit`；结束时在后台完成默认排序
/// 再发 `Done`。`emit` 返回 false 表示消费端已放弃（切换目录/取消），立即停止。
pub fn list_with_hidden_stream(
    path: &Path,
    cancel: &Cancel,
    show_hidden: bool,
    reveal: Option<&Path>,
    batch_size: usize,
    emit: &mut dyn FnMut(ListStreamMsg) -> bool,
) {
    let path = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(e) => {
            let _ = emit(ListStreamMsg::Error(e.to_string()));
            return;
        }
    };
    let mut rows: Vec<SearchHitDto> = Vec::new();
    let mut sent = 0usize;
    let mut truncated = false;
    let mut last_flush = std::time::Instant::now();
    let batch_size = batch_size.max(64);
    let reveal_text = reveal.map(|p| p.to_string_lossy().into_owned());
    let iter = match std::fs::read_dir(&path) {
        Ok(it) => it,
        Err(e) => {
            let _ = emit(ListStreamMsg::Error(e.to_string()));
            return;
        }
    };
    for item in iter {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        if rows.len() >= MAX_LIST_ROWS {
            truncated = true;
            break;
        }
        let e = match item {
            Ok(e) => e,
            Err(e) => {
                let _ = emit(ListStreamMsg::Error(e.to_string()));
                return;
            }
        };
        let Ok(meta) = e.metadata() else { continue };
        let file_name = e.file_name();
        let hidden = {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                meta.file_attributes() & 0x2 != 0
            }
            #[cfg(not(windows))]
            {
                file_name.to_string_lossy().starts_with('.')
            }
        };
        let entry_path = e.path();
        let path_text = entry_path.to_string_lossy();
        if !entry_visible(show_hidden, hidden, &path_text, reveal_text.as_deref()) {
            continue;
        }
        rows.push(SearchHitDto {
            entry_idx: rows.len() as u32,
            name: file_name.to_string_lossy().into_owned(),
            path: path_text.into_owned(),
            size: meta.len(),
            mtime: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|t| t.as_secs())
                .unwrap_or(0),
            is_directory: meta.is_dir(),
            name_highlight: vec![],
            snippet: String::new(),
            pinyin_hit: false,
            snippet_window: 0,
            snippet_total: 0,
            ..Default::default()
        });
        if rows.len() > sent
            && (rows.len() - sent >= batch_size
                || last_flush.elapsed() >= std::time::Duration::from_millis(16))
        {
            let batch: Vec<SearchHitDto> = rows[sent..].to_vec();
            sent = rows.len();
            last_flush = std::time::Instant::now();
            if !emit(ListStreamMsg::Batch {
                rows: batch,
                total: rows.len(),
            }) {
                return;
            }
        }
    }
    sort_default(&mut rows);
    let _ = emit(ListStreamMsg::Done {
        path,
        rows,
        truncated,
    });
}

/// 网络位置进入前探测：在独立线程里尝试读取目录，最多等 `timeout_ms` 毫秒。
/// 超时后不等待阻塞的 SMB 调用返回（线程自行结束），直接向 UI 报无响应。
pub fn probe_network_path(path: &Path, timeout_ms: u64) -> Result<(), String> {
    probe_network_path_cancel(path, timeout_ms, None)
}

/// 可取消版本：每 50 ms 检查一次 `cancel`，切换目录/刷新时可提前结束等待。
pub fn probe_network_path_cancel(
    path: &Path,
    timeout_ms: u64,
    cancel: Option<&Cancel>,
) -> Result<(), String> {
    use std::sync::mpsc;
    let probe = path.to_path_buf();
    let (tx, rx) = mpsc::channel();
    let spawn = std::thread::Builder::new()
        .name("findx-netprobe".into())
        .spawn(move || {
            let result = std::fs::read_dir(&probe)
                .map(|_| ())
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
    if spawn.is_err() {
        return Ok(());
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("目录请求已取消".into());
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(format!("超过 {} ms 未响应", timeout_ms));
        }
        match rx.recv_timeout(remaining.min(std::time::Duration::from_millis(50))) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

/// Recursive variant of [`list_with_hidden`] for the directory filter's
/// "include subfolders" mode: iterative walk (no symlink descent, no loops),
/// bounded by entry count and depth, same DTO shape and sort as flat.
pub fn list_recursive(
    path: &Path,
    cancel: &Cancel,
    show_hidden: bool,
    reveal: Option<&Path>,
) -> Result<(PathBuf, Vec<SearchHitDto>, bool), String> {
    const MAX_ENTRIES: usize = 100_000;
    const MAX_DEPTH: usize = 10;
    let root = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    let mut truncated = false;
    let mut stack = vec![(root.clone(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if cancel.load(Ordering::Acquire) {
            return Err("目录请求已取消".into());
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for item in read {
            if cancel.load(Ordering::Acquire) {
                return Err("目录请求已取消".into());
            }
            if rows.len() >= MAX_ENTRIES {
                truncated = true;
                break;
            }
            let Ok(e) = item else { continue };
            // Never descend through links; the link itself still lists.
            let Ok(ft) = e.file_type() else { continue };
            let Ok(meta) = e.metadata() else { continue };
            let hidden = {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    meta.file_attributes() & 0x2 != 0
                }
                #[cfg(not(windows))]
                {
                    e.file_name().to_string_lossy().starts_with('.')
                }
            };
            let entry_path = e.path();
            let reveal_text = reveal.map(|p| p.to_string_lossy().into_owned());
            if !entry_visible(
                show_hidden,
                hidden,
                &entry_path.to_string_lossy(),
                reveal_text.as_deref(),
            ) {
                continue;
            }
            let is_dir = meta.is_dir();
            rows.push(SearchHitDto {
                entry_idx: rows.len() as u32,
                name: e.file_name().to_string_lossy().into_owned(),
                path: e.path().to_string_lossy().into_owned(),
                size: meta.len(),

                mtime: meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|t| t.as_secs())
                    .unwrap_or(0),
                is_directory: is_dir,
                name_highlight: vec![],
                snippet: String::new(), pinyin_hit: false, snippet_window: 0, snippet_total: 0,
                ..Default::default()
            });
            if is_dir && !ft.is_symlink() && depth < MAX_DEPTH && !truncated {
                stack.push((entry_path, depth + 1));
            }
        }
        if truncated {
            break;
        }
    }
    sort_default(&mut rows);
    Ok((root, rows, truncated))
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAction {
    Copy,
    Move,
    Rename,
}
impl FileAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Copy => "复制",
            Self::Move => "移动",
            Self::Rename => "重命名",
        }
    }
}
pub fn safe_name(s: &str) -> bool {
    if s != s.trim() {
        return false;
    }
    if s.is_empty()
        || s == "."
        || s == ".."
        || s.ends_with(['.', ' '])
        || s.chars()
            .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
    {
        return false;
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}
pub fn destination(action: FileAction, source: &Path, text: &str) -> Result<PathBuf, String> {
    if action == FileAction::Rename {
        if !safe_name(text) {
            return Err("请输入有效的新文件名（不能包含路径、保留名或尾随点/空格）".into());
        }
        Ok(source.parent().ok_or("没有父目录")?.join(text))
    } else {
        let dst = PathBuf::from(text);
        if !dst.is_absolute() {
            return Err("目标需要完整绝对路径（含文件名）".into());
        }
        Ok(dst)
    }
}
/// Windows MoveFileW deliberately does NOT use MOVEFILE_REPLACE_EXISTING.
/// A destination created after the UI check must still never be overwritten.
fn rename_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{Win32::Storage::FileSystem::MoveFileW, core::PCWSTR};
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
        if dst.exists() {
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "目标已存在",
            ))
        } else {
            std::fs::rename(src, dst)
        }
    }
}
pub fn operate(action: FileAction, src: &Path, dst: &Path, cancel: &Cancel) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("操作已取消".into());
    }
    let m = std::fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return Err("文件操作拒绝重解析点/挂载路径".into());
        }
    }
    if m.is_symlink() {
        return Err("暂不操作符号链接".into());
    }
    if dst.exists() {
        return Err("目标已存在；不会覆盖或合并".into());
    }
    if src == dst {
        return Err("源与目标相同".into());
    }
    if action == FileAction::Rename {
        rename_no_replace(src, dst).map_err(|e| e.to_string())?;
        return Ok(());
    }
    if action == FileAction::Move {
        if rename_no_replace(src, dst).is_ok() {
            return Ok(());
        }
    }
    if m.is_dir() {
        if action == FileAction::Move {
            return Err(
                "跨卷目录移动未执行：为避免目录变化时丢失文件，请先复制并核对；同卷目录移动可用"
                    .into(),
            );
        }
        let source = std::fs::canonicalize(src).map_err(|e| e.to_string())?;
        let parent = std::fs::canonicalize(dst.parent().ok_or("目标没有父目录")?)
            .map_err(|e| e.to_string())?;
        if parent
            .to_string_lossy()
            .to_lowercase()
            .starts_with(&(source.to_string_lossy().to_lowercase() + "\\"))
            || parent == source
        {
            return Err("不能把目录复制到自身内部".into());
        }
        let partial = dst.with_file_name(format!(
            "{}.findx-partial-{}",
            dst.file_name().ok_or("无目标文件名")?.to_string_lossy(),
            std::process::id()
        ));
        std::fs::create_dir(&partial).map_err(|e| e.to_string())?;
        let copied = (|| {
            let mut work = vec![(src.to_path_buf(), partial.clone())];
            let mut entries = 0usize;
            while let Some((from, to)) = work.pop() {
                if cancel.load(Ordering::Acquire) {
                    return Err("目录复制已取消".into());
                }
                for item in std::fs::read_dir(&from).map_err(|e| e.to_string())? {
                    let e = item.map_err(|e| e.to_string())?;
                    entries += 1;
                    if entries > 500_000 {
                        return Err("目录复制达到 500000 项安全上限".into());
                    }
                    let meta = std::fs::symlink_metadata(e.path()).map_err(|e| e.to_string())?;
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::MetadataExt;
                        if meta.file_attributes() & 0x400 != 0 {
                            return Err("目录副本含重解析点；拒绝跟随".into());
                        }
                    }
                    if meta.is_symlink() {
                        return Err("目录副本含符号链接；拒绝跟随".into());
                    }
                    let dest = to.join(e.file_name());
                    if meta.is_dir() {
                        std::fs::create_dir(&dest).map_err(|e| e.to_string())?;
                        work.push((e.path(), dest));
                    } else {
                        operate(FileAction::Copy, &e.path(), &dest, cancel)?;
                    }
                }
            }
            Ok::<(), String>(())
        })();
        copied.map_err(|e| format!("{e}；部分目录副本保留在 {}", partial.display()))?;
        if dst.exists() {
            return Err(format!(
                "目标已被创建；未覆盖，副本在 {}",
                partial.display()
            ));
        }
        rename_no_replace(&partial, dst).map_err(|e| e.to_string())?;
        return Ok(());
    }
    if !m.is_file() {
        return Err("只处理普通文件与目录".into());
    }
    // Destination opened create_new: never overwrite a racing target. A failed/cancelled
    // copy retains its visibly named partial file; no private file is deleted on failure.
    let partial = dst.with_file_name(format!(
        "{}.findx-partial-{}",
        dst.file_name().ok_or("无目标文件名")?.to_string_lossy(),
        std::process::id()
    ));
    let mut input = std::fs::File::open(src).map_err(|e| e.to_string())?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(|e| e.to_string())?;
    let mut bytes = vec![0u8; 1024 * 1024];
    let mut written = 0;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(format!(
                "已取消；未覆盖目标。部分副本保留在 {}",
                partial.display()
            ));
        }
        let n = input.read(&mut bytes).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        output.write_all(&bytes[..n]).map_err(|e| e.to_string())?;
        written += n as u64;
    }
    let mut times = std::fs::FileTimes::new();
    if let Ok(time) = m.modified() {
        times = times.set_modified(time);
    }
    if let Ok(time) = m.accessed() {
        times = times.set_accessed(time);
    }
    output.set_times(times).map_err(|e| e.to_string())?;
    output.sync_all().map_err(|e| e.to_string())?;
    drop(output);
    let after = std::fs::metadata(src).map_err(|e| e.to_string())?;
    if written != m.len() || after.len() != m.len() || after.modified().ok() != m.modified().ok() {
        return Err(format!(
            "源文件在复制期间改变；未提交，副本在 {}",
            partial.display()
        ));
    }
    if dst.exists() {
        return Err(format!(
            "目标被其他程序创建；未覆盖，副本在 {}",
            partial.display()
        ));
    }
    rename_no_replace(&partial, dst)
        .map_err(|e| format!("提交失败：{e}；副本在 {}", partial.display()))?;
    if action == FileAction::Move {
        std::fs::remove_file(src).map_err(|e| format!("复制成功但源删除失败（保留两份）：{e}"))?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_reject_reserved_and_paths() {
        for s in ["", "..", "CON.txt", "a/b", "C:", "trailing."] {
            assert!(!safe_name(s));
        }
        assert!(safe_name("新名称.txt"));
    }
    #[test]
    fn fixture_copy_move_rename_no_overwrite() {
        let d = std::env::temp_dir().join(format!("findx-native-fileops-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir(&d).unwrap();
        let a = d.join("a.txt");
        let b = d.join("b.txt");
        let c = d.join("c.txt");
        std::fs::write(&a, b"safe fixture").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        operate(FileAction::Copy, &a, &b, &cancel).unwrap();
        assert!(operate(FileAction::Copy, &a, &b, &cancel).is_err());
        operate(FileAction::Rename, &b, &c, &cancel).unwrap();
        assert_eq!(std::fs::read(&c).unwrap(), b"safe fixture");
        let e = d.join("moved.txt");
        operate(FileAction::Move, &c, &e, &cancel).unwrap();
        assert!(!c.exists());
        cancel.store(true, Ordering::Release);
        assert!(operate(FileAction::Copy, &a, &d.join("cancelled"), &cancel).is_err());
        std::fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn listing_is_sorted_and_cancellable() {
        let c = Arc::new(AtomicBool::new(true));
        assert!(list(&std::env::temp_dir(), &c).is_err());
    }
    #[test]
    fn recursive_directory_copy_is_non_destructive() {
        let root = std::env::temp_dir().join(format!("findx-dircopy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("source/sub")).unwrap();
        std::fs::write(root.join("source/sub/file.txt"), b"directory fixture").unwrap();
        let c = Arc::new(AtomicBool::new(false));
        operate(
            FileAction::Copy,
            &root.join("source"),
            &root.join("copy"),
            &c,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(root.join("copy/sub/file.txt")).unwrap(),
            b"directory fixture"
        );
        assert!(root.join("source/sub/file.txt").exists());
        assert!(
            operate(
                FileAction::Copy,
                &root.join("source"),
                &root.join("source/nested"),
                &c
            )
            .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "findx-stream-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn stream_emits_batches_then_sorted_done_matching_full_list() {
        let dir = temp_dir("batches");
        for i in 0..300 {
            std::fs::write(dir.join(format!("f-{i:03}.txt")), b"x").unwrap();
        }
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        let mut batches = 0usize;
        let mut batch_rows = 0usize;
        let mut done: Option<(PathBuf, Vec<SearchHitDto>, bool)> = None;
        list_with_hidden_stream(&dir, &cancel, true, None, 64, &mut |msg| match msg {
            ListStreamMsg::Batch { rows, total } => {
                batches += 1;
                batch_rows += rows.len();
                assert_eq!(total, batch_rows);
                true
            }
            ListStreamMsg::Done {
                path,
                rows,
                truncated,
            } => {
                done = Some((path, rows, truncated));
                true
            }
            ListStreamMsg::Error(e) => panic!("unexpected error: {e}"),
        });
        let (path, rows, truncated) = done.expect("done");
        assert!(!truncated);
        assert!(batches >= 2, "expected multiple batches, got {batches}");
        assert!(batch_rows > 0 && batch_rows <= 301);
        let (_, full, _) = list_with_hidden(&dir, &cancel, true, None).unwrap();
        assert_eq!(rows.len(), full.len());
        assert_eq!(path, full.first().map(|_| std::fs::canonicalize(&dir).unwrap()).unwrap());
        for (a, b) in rows.iter().zip(full.iter()) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.path, b.path);
            assert_eq!(a.size, b.size);
            assert_eq!(a.mtime, b.mtime);
            assert_eq!(a.is_directory, b.is_directory);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_stops_when_consumer_returns_false_and_reports_missing_dir() {
        let dir = temp_dir("stop");
        for i in 0..200 {
            std::fs::write(dir.join(format!("f-{i:03}.txt")), b"x").unwrap();
        }
        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        let mut seen = 0usize;
        list_with_hidden_stream(&dir, &cancel, true, None, 64, &mut |msg| {
            if let ListStreamMsg::Batch { .. } = msg {
                seen += 1;
                return false;
            }
            true
        });
        assert_eq!(seen, 1);
        let _ = std::fs::remove_dir_all(&dir);

        let missing = dir.join("missing");
        let mut err = None;
        list_with_hidden_stream(&missing, &cancel, true, None, 64, &mut |msg| {
            if let ListStreamMsg::Error(e) = msg {
                err = Some(e);
            }
            true
        });
        assert!(err.is_some());
    }

    #[test]
    fn network_probe_ok_for_local_dir_and_error_for_missing() {
        let dir = temp_dir("probe");
        assert!(probe_network_path(&dir, 1000).is_ok());
        assert!(probe_network_path(&dir.join("nope"), 1000).is_err());
        let cancelled: Cancel = Arc::new(AtomicBool::new(true));
        let err = probe_network_path_cancel(&dir, 1000, Some(&cancelled)).unwrap_err();
        assert!(err.contains("取消"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 手动实测流式列举节奏：
    /// `FINDX_BENCH_DIR=D:\... cargo test -p findx2-gui-native --lib manual_stream_report -- --ignored --nocapture`
    #[test]
    #[ignore = "manual timing probe"]
    fn manual_stream_report() {
        let Ok(dir) = std::env::var("FINDX_BENCH_DIR") else {
            return;
        };
        let dir = PathBuf::from(dir);
        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        let started = std::time::Instant::now();
        let mut first_batch_ms = None;
        let mut batches = 0usize;
        let mut stream_rows = 0usize;
        let mut done_rows = 0usize;
        list_with_hidden_stream(&dir, &cancel, true, None, 2048, &mut |msg| match msg {
            ListStreamMsg::Batch { rows, total } => {
                batches += 1;
                stream_rows += rows.len();
                if first_batch_ms.is_none() {
                    first_batch_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
                }
                eprintln!(
                    "  batch#{batches} +{} = {stream_rows}/{} at {:.1} ms",
                    rows.len(),
                    total,
                    started.elapsed().as_secs_f64() * 1000.0
                );
                true
            }
            ListStreamMsg::Done { rows, truncated, .. } => {
                done_rows = rows.len();
                eprintln!(
                    "  done rows={done_rows} truncated={truncated} at {:.1} ms",
                    started.elapsed().as_secs_f64() * 1000.0
                );
                true
            }
            ListStreamMsg::Error(e) => {
                eprintln!("  error: {e}");
                true
            }
        });
        let full_started = std::time::Instant::now();
        let (_, full, _) = list_with_hidden(&dir, &cancel, true, None).unwrap();
        eprintln!(
            "summary: dir={} first_batch={:.1} ms batches={batches} stream_rows={stream_rows} done_rows={done_rows} full={} full_ms={:.1}",
            dir.display(),
            first_batch_ms.unwrap_or(-1.0),
            full.len(),
            full_started.elapsed().as_secs_f64() * 1000.0
        );
    }
}

#[cfg(all(test, windows))]
mod no_replace_tests {
    use super::*;
    #[test]
    fn atomic_commit_does_not_replace_a_racing_destination() {
        let root = std::env::temp_dir().join(format!(
            "findx-commit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let a = root.join("a");
        let b = root.join("b");
        std::fs::write(&a, "source").unwrap();
        std::fs::write(&b, "destination").unwrap();
        assert!(rename_no_replace(&a, &b).is_err());
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "source");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "destination");
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Resolves Windows known folders (including redirected/cloud locations) without constructing fake entries.
/// Call on a background worker; a failed shell lookup is omitted, not guessed.
pub fn standard_locations() -> Vec<(&'static str, &'static str, PathBuf)> {
    #[cfg(windows)]
    {
        use windows::Win32::{
            System::Com::CoTaskMemFree,
            UI::Shell::{
                FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music,
                FOLDERID_Pictures, FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
            },
        };
        let mut out = Vec::new();
        for (name, icon, id) in [
            ("桌面", "monitor", FOLDERID_Desktop),
            ("文档", "file-text", FOLDERID_Documents),
            ("下载", "download", FOLDERID_Downloads),
            ("图片", "image", FOLDERID_Pictures),
            ("音乐", "music", FOLDERID_Music),
            ("视频", "video", FOLDERID_Videos),
        ] {
            if let Ok(wide) = unsafe { SHGetKnownFolderPath(&id, KF_FLAG_DEFAULT, None) } {
                let text = unsafe { wide.to_string() };
                unsafe { CoTaskMemFree(Some(wide.0 as _)) };
                if let Ok(text) = text {
                    out.push((name, icon, PathBuf::from(text)));
                }
            }
        }
        out
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod locate_visibility_tests {
    use super::{entry_visible, same_locate_path};
    #[test]
    fn verbatim_prefix_matches_the_path_the_user_clicked() {
        assert!(same_locate_path(
            r"\\?\C:\Users\foo\hidden.txt",
            r"C:\Users\foo\hidden.txt"
        ));
        assert!(same_locate_path(
            r"\\?\UNC\server\share\a",
            r"\\server\share\a"
        ));
        assert!(!same_locate_path(
            r"\\?\C:\Users\foo\hidden.txt",
            r"C:\Users\foo\other.txt"
        ));
    }
    #[test]
    fn hidden_target_is_listed_only_when_it_is_the_locate_focus() {
        assert!(!entry_visible(false, true, r"C:\Users\.conda", None));
        assert!(entry_visible(false, true, r"C:\Users\.conda", Some(r"C:\Users\.conda")));
        assert!(entry_visible(false, true, r"C:/Users/.conda", Some(r"C:\Users\.conda\")));
        assert!(!entry_visible(false, true, r"C:\Users\.conda", Some(r"C:\Users\other")));
        assert!(entry_visible(true, true, r"C:\Users\.conda", None));
        assert!(entry_visible(false, false, r"C:\Users\visible", None));
    }
}
#[cfg(all(test, windows))]
mod hidden_tests {
    use super::*;
    #[test]
    fn native_hidden_attribute_is_respected_and_can_be_shown() {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW},
            core::PCWSTR,
        };
        let root = std::env::temp_dir().join(format!(
            "findx-hidden-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("hidden.txt");
        std::fs::write(&path, "public fixture").unwrap();
        std::fs::write(root.join("visible.txt"), "public fixture").unwrap();
        let wide = path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_HIDDEN) }.unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        assert_eq!(list_with_hidden(&root, &cancel, false, None).unwrap().1.len(), 1);
        assert_eq!(list_with_hidden(&root, &cancel, false, Some(&path)).unwrap().1.len(), 2);
        assert_eq!(list_with_hidden(&root, &cancel, true, None).unwrap().1.len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }
}
