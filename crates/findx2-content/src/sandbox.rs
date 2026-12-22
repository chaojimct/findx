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

/// W7：worker 自身的降权结果（启动时调用，失败不致命，由父进程 Job Object 兜底）。
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkerHardening {
    /// CreateRestrictedToken(DISABLE_MAX_PRIVILEGE) 成功并生效到当前线程。
    pub restricted_token: bool,
    /// 线程令牌完整性级别降到 Low（S-1-16-4096）。
    pub low_integrity: bool,
}

impl WorkerHardening {
    pub fn applied(&self) -> bool {
        self.restricted_token || self.low_integrity
    }
}

/// W7：在外部抽取 worker 启动时把当前线程切到「受限令牌（去权限 + 尽量 Low 完整性）」。
///
/// 用 `SetThreadToken` 只影响 worker 主线程（抽取全在该线程执行），不需要管理员权限，
/// 也不会干扰 stdio 管道；低完整性写不了用户目录/ProgramData，读仍是常规 ACL 判定。
/// 任何一步失败都静默降级，父进程的 Job Object（内存上限/禁子进程/关闭即杀）照常生效。
#[cfg(windows)]
pub fn harden_current_worker() -> WorkerHardening {
    use std::ffi::c_void;
    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }
    #[repr(C)]
    struct MandatoryLabel {
        label: SidAndAttributes,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn CreateRestrictedToken(
            existing: *mut c_void,
            flags: u32,
            disable_sid_count: u32,
            sids_to_disable: *mut c_void,
            delete_privilege_count: u32,
            privileges_to_delete: *mut c_void,
            restricted_sid_count: u32,
            sids_to_restrict: *mut c_void,
            new_token: *mut *mut c_void,
        ) -> i32;
        fn SetTokenInformation(
            token: *mut c_void,
            class: u32,
            info: *mut c_void,
            len: u32,
        ) -> i32;
        fn ConvertStringSidToSidW(s: *const u16, sid: *mut *mut c_void) -> i32;
        fn GetLengthSid(sid: *mut c_void) -> u32;
        fn SetThreadToken(thread: *mut c_void, token: *mut c_void) -> i32;
        fn DuplicateTokenEx(
            existing: *mut c_void,
            access: u32,
            attrs: *mut c_void,
            impersonation_level: u32,
            token_type: u32,
            new_token: *mut *mut c_void,
        ) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn LocalFree(h: *mut c_void) -> *mut c_void;
    }
    const TOKEN_ALL_ACCESS: u32 = 0x000F_01FF;
    const DISABLE_MAX_PRIVILEGE: u32 = 0x0000_0001;
    const TOKEN_INTEGRITY_LEVEL: u32 = 25;
    const SE_GROUP_INTEGRITY: u32 = 0x0000_0020;
    const SECURITY_IMPERSONATION: u32 = 2;
    const TOKEN_IMPERSONATION: u32 = 2;

    let mut result = WorkerHardening::default();
    unsafe {
        let mut base: *mut c_void = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut base) == 0 {
            return result;
        }
        let mut restricted: *mut c_void = std::ptr::null_mut();
        let ok = CreateRestrictedToken(
            base,
            DISABLE_MAX_PRIVILEGE,
            0,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut restricted,
        );
        if ok == 0 || restricted.is_null() {
            CloseHandle(base);
            return result;
        }
        // 低完整性 SID（S-1-16-4096），失败则保留受限令牌继续。
        let sid_text: Vec<u16> = "S-1-16-4096\0".encode_utf16().collect();
        let mut low_sid: *mut c_void = std::ptr::null_mut();
        let mut low_ok = false;
        if ConvertStringSidToSidW(sid_text.as_ptr(), &mut low_sid) != 0 && !low_sid.is_null() {
            let mut label = MandatoryLabel {
                label: SidAndAttributes {
                    sid: low_sid,
                    attributes: SE_GROUP_INTEGRITY,
                },
            };
            let len = std::mem::size_of::<MandatoryLabel>() as u32 + GetLengthSid(low_sid);
            if SetTokenInformation(
                restricted,
                TOKEN_INTEGRITY_LEVEL,
                &mut label as *mut MandatoryLabel as *mut c_void,
                len,
            ) != 0
            {
                low_ok = true;
            }
            LocalFree(low_sid);
        }
        // SetThreadToken 只接受模拟令牌（impersonation token），受限主令牌需再转一次。
        let mut imp: *mut c_void = std::ptr::null_mut();
        if DuplicateTokenEx(
            restricted,
            TOKEN_ALL_ACCESS,
            std::ptr::null_mut(),
            SECURITY_IMPERSONATION,
            TOKEN_IMPERSONATION,
            &mut imp,
        ) != 0
            && !imp.is_null()
        {
            if SetThreadToken(std::ptr::null_mut(), imp) != 0 {
                result.restricted_token = true;
                result.low_integrity = low_ok;
            }
            CloseHandle(imp);
        }
        CloseHandle(restricted);
        CloseHandle(base);
    }
    result
}

#[cfg(not(windows))]
pub fn harden_current_worker() -> WorkerHardening {
    WorkerHardening::default()
}

/// W7：把父进程已打开的只读文件句柄复制进 worker 进程，返回于子进程内有效的句柄数值。
/// 配合 worker 的 `\x01<hex>:<ext>` 协议，OOXML/zip 解析不再按路径二次打开（消除 TOCTOU）。
#[cfg(windows)]
pub fn duplicate_file_to_child(
    child: &std::process::Child,
    file: &std::fs::File,
) -> std::io::Result<u64> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn DuplicateHandle(
            src_process: *mut c_void,
            src_handle: *mut c_void,
            target_process: *mut c_void,
            target_handle: *mut *mut c_void,
            desired_access: u32,
            inherit: i32,
            options: u32,
        ) -> i32;
    }
    const DUPLICATE_SAME_ACCESS: u32 = 0x0000_0002;
    let mut out: *mut c_void = std::ptr::null_mut();
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            file.as_raw_handle() as *mut c_void,
            child.as_raw_handle() as *mut c_void,
            &mut out,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(out as usize as u64)
}

#[cfg(not(windows))]
pub fn duplicate_file_to_child(
    _child: &std::process::Child,
    _file: &std::fs::File,
) -> std::io::Result<u64> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "handle passing only on windows",
    ))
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

    /// W7：在独立线程里验证 worker 自降权确实能生效（不影响测试主线程）。
    #[test]
    fn worker_hardening_applies_restricted_low_integrity_token() {
        let r = std::thread::spawn(harden_current_worker).join().unwrap();
        eprintln!("WorkerHardening={r:?}");
        assert!(r.applied(), "受限令牌/低完整性至少一项应可生效: {r:?}");
        assert!(r.restricted_token, "CreateRestrictedToken + SetThreadToken 应成功: {r:?}");
    }
}