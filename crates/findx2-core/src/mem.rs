//! 进程内存辅助（F3）：加载/建库完成后把工作集还给系统。
//!
//! Windows 的 `SetProcessWorkingSetSize(h, -1, -1)` 语义即"尽可能修剪工作集"：
//! 热页被换出到 standby list，下次访问仍在内存里、不产生磁盘 IO；任务管理器里的
//! 工作集（私有字节不变）会立刻下降。对刚完成全量加载/写盘、随后长时间空闲的
//! 服务进程有效，不影响正在进行的搜索（热路径页会在需要时取回）。

/// 修剪当前进程工作集。失败静默（纯优化，不影响功能）。
pub fn trim_working_set() {
    #[cfg(windows)]
    unsafe {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> *mut core::ffi::c_void;
            fn SetProcessWorkingSetSize(
                h_process: *mut core::ffi::c_void,
                min: usize,
                max: usize,
            ) -> i32;
        }
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn trim_is_noop_safe() {
        super::trim_working_set();
    }
}