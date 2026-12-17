//! C3 抽取沙箱：给外部抽取 worker（pdf-worker / ifilter worker）套 Windows Job Object。
//!
//! 约束（对照 WinShun `WinShunExtract.exe` 的作业对象做法）：
//! - `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`：主进程/worker 句柄关闭时内核连带杀掉 worker 树，
//!   服务崩溃不会留下孤儿 worker；
//! - `JOB_OBJECT_LIMIT_PROCESS_MEMORY`：单进程内存硬上限，畸形 PDF/解压炸弹超限即被内核拒绝分配
//!   （worker 内分配失败 → 该文件记失败/崩溃，由进程池重启补位，不拖垮服务）；
//! - `JOB_OBJECT_LIMIT_ACTIVE_PROCESS = 1`：worker 不能再拉起子进程（限制逃逸面）。
//!
//! 失败（老系统不支持嵌套 Job / 句柄不可用）静默返回 None：纯加固，不影响抽取功能。

#[cfg(windows)]
pub type JobHandle = std::os::windows::io::OwnedHandle;
#[cfg(not(windows))]
#[derive(Debug)]
pub struct JobHandle;

/// 给 `child` 套一个带内存上限的 Job Object。返回 Job 句柄（由调用方持有；Drop 即杀 worker）。
#[cfg(windows)]
pub fn attach_job(child: &std::process::Child, memory_limit_mb: usize) -> Option<JobHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimit {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        _pad0: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        _pad1: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }
    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimit {
        basic: BasicLimit,
        io: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            info_class: u32,
            info: *mut c_void,
            info_len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }

    const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
    const JOB_OBJECT_LIMIT_PROCESS_MEMORY: u32 = 0x0000_0100;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;

    unsafe {
        let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info = ExtendedLimit::default();
        info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        info.basic.active_process_limit = 1;
        info.process_memory_limit = memory_limit_mb.max(64) * 1024 * 1024;
        let ok = SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            &mut info as *mut ExtendedLimit as *mut c_void,
            std::mem::size_of::<ExtendedLimit>() as u32,
        );
        if ok == 0 {
            CloseHandle(job);
            return None;
        }
        // Windows 8+ 支持嵌套 Job；若父进程本身已在某个不允许嵌套的 Job 里会失败 → 放弃加固。
        if AssignProcessToJobObject(job, child.as_raw_handle() as *mut c_void) == 0 {
            CloseHandle(job);
            return None;
        }
        Some(OwnedHandle::from_raw_handle(job))
    }
}

#[cfg(not(windows))]
pub fn attach_job(_child: &std::process::Child, _memory_limit_mb: usize) -> Option<JobHandle> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// 真实起一个 `cmd /c exit 0` 子进程并用 Job 托管：应成功拿到句柄，子进程正常退出。
    #[test]
    fn attach_job_smoke() {
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "exit", "0"])
            .spawn()
            .unwrap();
        let job = attach_job(&child, 128);
        assert!(job.is_some(), "嵌套 Job 应可用（Windows 8+）");
        let _ = child.wait();
    }
}