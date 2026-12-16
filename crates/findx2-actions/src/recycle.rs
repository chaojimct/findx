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

#[cfg(test)]
mod tests {
    use super::*;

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
