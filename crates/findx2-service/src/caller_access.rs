//! X8 调用者身份校验：内容类 IPC 请求按管道客户端 token 做 `AccessCheck`，
//! 无读权限的文件不返回摘要 / 正文 / PDF·图片框等文本内容。

#![allow(non_camel_case_types)]

/// 从命名管道连接捕获的调用者模拟令牌。`AccessCheck` 只读 token，线程安全。
pub struct CallerToken {
    #[cfg(windows)]
    raw: isize,
    #[cfg(not(windows))]
    deny: bool,
}

#[cfg(windows)]
unsafe impl Send for CallerToken {}
#[cfg(windows)]
unsafe impl Sync for CallerToken {}

#[cfg(windows)]
impl Drop for CallerToken {
    fn drop(&mut self) {
        unsafe {
            ffi::CloseHandle(self.raw as *mut std::ffi::c_void);
        }
    }
}

#[cfg(windows)]
mod ffi {
    use std::ffi::c_void;
    #[link(name = "advapi32")]
    unsafe extern "system" {
        pub fn ImpersonateNamedPipeClient(pipe: *mut c_void) -> i32;
        pub fn RevertToSelf() -> i32;
        pub fn SetThreadToken(thread: *mut c_void, token: *mut c_void) -> i32;
        pub fn OpenThreadToken(
            thread: *mut c_void,
            access: u32,
            open_as_self: i32,
            token: *mut *mut c_void,
        ) -> i32;
        pub fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        pub fn DuplicateTokenEx(
            existing: *mut c_void,
            access: u32,
            attrs: *mut c_void,
            level: i32,
            token_type: i32,
            out: *mut *mut c_void,
        ) -> i32;
        pub fn GetNamedSecurityInfoW(
            name: *const u16,
            object_type: i32,
            security_info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            sd: *mut *mut c_void,
        ) -> u32;
        pub fn AccessCheck(
            sd: *mut c_void,
            token: *mut c_void,
            desired: u32,
            map: *mut GENERIC_MAPPING,
            privs: *mut c_void,
            priv_len: *mut u32,
            granted: *mut u32,
            status: *mut i32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CloseHandle(h: *mut c_void) -> i32;
        pub fn GetCurrentThread() -> *mut c_void;
        pub fn GetCurrentProcess() -> *mut c_void;
        pub fn LocalFree(p: *mut c_void) -> *mut c_void;
        pub fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            attrs: *mut c_void,
            disposition: u32,
            flags: u32,
            template: *mut c_void,
        ) -> *mut c_void;
    }
    #[repr(C)]
    pub struct GENERIC_MAPPING {
        pub generic_read: u32,
        pub generic_write: u32,
        pub generic_execute: u32,
        pub generic_all: u32,
    }
}

#[cfg(windows)]
const TOKEN_QUERY: u32 = 0x0008;
#[cfg(windows)]
const TOKEN_DUPLICATE: u32 = 0x0002;
/// 回退通道要 `SetThreadToken` 真模拟调用者去开文件，句柄必须带 TOKEN_IMPERSONATE。
#[cfg(windows)]
const TOKEN_IMPERSONATE: u32 = 0x0004;
#[cfg(windows)]
const SECURITY_IMPERSONATION: i32 = 2;
/// AccessCheck 只接受模拟令牌（TokenImpersonation = 2），不能传主令牌。
#[cfg(windows)]
const TOKEN_IMPERSONATION: i32 = 2;
#[cfg(windows)]
const SE_FILE_OBJECT: i32 = 1;
#[cfg(windows)]
const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
/// 关键：必须 Owner|Group|DACL 一起取。只取 DACL 时，对带 SE_DACL_AUTO_INHERITED 的
/// 继承 ACL 文件（占绝大多数），GetNamedSecurityInfoW 返回的 SD 不带 Owner/Group，
/// AccessCheck 会直接报 1338 ERROR_INVALID_SID（实测 win.ini、ProgramData 日志、
/// WPS 缓存目录等全中招），于是有读权限的调用者被误判为无权限、内容类回包全空。
/// 带上 Owner/Group 后同一批文件 AccessCheck 均正确返回 granted=0x120089。
#[cfg(windows)]
const CALLER_SECURITY_INFO: u32 = 0x0000_0001 | 0x0000_0002 | DACL_SECURITY_INFORMATION;
/// STANDARD_RIGHTS_READ | FILE_READ_DATA | FILE_READ_ATTRIBUTES | FILE_READ_EA | SYNCHRONIZE
#[cfg(windows)]
const FILE_READ_MASK: u32 = 0x0012_0089;

#[cfg(windows)]
fn duplicate_handle(h: *mut std::ffi::c_void) -> Option<CallerToken> {
    unsafe {
        let mut primary: *mut std::ffi::c_void = std::ptr::null_mut();
        let ok = ffi::DuplicateTokenEx(
            h,
            TOKEN_QUERY | TOKEN_IMPERSONATE,
            std::ptr::null_mut(),
            SECURITY_IMPERSONATION,
            TOKEN_IMPERSONATION,
            &mut primary,
        ) != 0;
        if ok && !primary.is_null() {
            Some(CallerToken { raw: primary as isize })
        } else {
            None
        }
    }
}

/// 在独立线程上模拟管道客户端并复制出模拟令牌，随后立即 `RevertToSelf`。
/// 失败返回 `None`（调用方按“无可校验身份”处理：仍可查询元数据，内容不回显）。
pub fn capture_from_pipe(pipe_handle: usize) -> Option<CallerToken> {
    #[cfg(windows)]
    {
        std::thread::spawn(move || unsafe {
            if pipe_handle == 0 || ffi::ImpersonateNamedPipeClient(pipe_handle as *mut _) == 0 {
                return None;
            }
            let mut thread_token: *mut std::ffi::c_void = std::ptr::null_mut();
            let opened = ffi::OpenThreadToken(
                ffi::GetCurrentThread(),
                TOKEN_QUERY | TOKEN_DUPLICATE,
                1,
                &mut thread_token,
            ) != 0;
            let dup = if opened && !thread_token.is_null() {
                duplicate_handle(thread_token)
            } else {
                None
            };
            let reverted = ffi::RevertToSelf() != 0;
            if !thread_token.is_null() {
                ffi::CloseHandle(thread_token);
            }
            if reverted {
                dup
            } else {
                drop(dup);
                None
            }
        })
        .join()
        .ok()
        .flatten()
    }
    #[cfg(not(windows))]
    {
        let _ = pipe_handle;
        // 非 Windows 无 AccessCheck：返回空壳 token（allows_path 恒 true，Unix 权限保持由进程账号约束）。
        Some(CallerToken { deny: false })
    }
}

impl CallerToken {
    /// 无法捕获客户端身份时的“全部拒绝”占位 token：不回显任何内容文本。
    pub fn deny_all() -> Self {
        Self {
            #[cfg(windows)]
            raw: 0,
            #[cfg(not(windows))]
            deny: true,
        }
    }
}

#[cfg(test)]
impl CallerToken {
    /// 当前进程主令牌（测试用，验证 AccessCheck 通路）。
    pub fn current_process() -> Option<Self> {
        #[cfg(windows)]
        unsafe {
            let mut h: *mut std::ffi::c_void = std::ptr::null_mut();
            if ffi::OpenProcessToken(
                ffi::GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE,
                &mut h,
            ) != 0
                && !h.is_null()
            {
                let t = duplicate_handle(h);
                ffi::CloseHandle(h);
                t
            } else {
                None
            }
        }
        #[cfg(not(windows))]
        Some(CallerToken { deny: false })
    }
}

impl CallerToken {
    /// 该 token 是否对 `path` 拥有文件读取权限。
    /// 路径不存在 / 安全描述符不可读 / AccessCheck 明确拒绝 → 无权限。
    /// AccessCheck 自身报错（拿不到结论，不是“被拒绝”）时，用真身判定兜底：
    /// 模拟调用者去 CreateFileW 试开文件，能打开=有权限。
    #[allow(unused_variables)]
    pub fn allows_path(&self, path: &str) -> bool {
        #[cfg(windows)]
        {
            if path.trim().is_empty() || self.raw == 0 {
                return false;
            }
            let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
                let err = ffi::GetNamedSecurityInfoW(
                    wide.as_ptr(),
                    SE_FILE_OBJECT,
                    CALLER_SECURITY_INFO,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut sd,
                );
                if err != 0 || sd.is_null() {
                    return self.open_as_caller(&wide);
                }
                let mut map = ffi::GENERIC_MAPPING {
                    generic_read: FILE_READ_MASK,
                    generic_write: 0x0012_0116,
                    generic_execute: 0x0012_00A0,
                    generic_all: 0x001F_01FF,
                };
                // PRIVILEGE_SET 固定头 + 1 条权限（20 字节），64 字节足够。
                let mut priv_buf = [0u64; 8];
                let mut priv_len = (priv_buf.len() * 8) as u32;
                let mut granted: u32 = 0;
                let mut status: i32 = 0;
                let ok = ffi::AccessCheck(
                    sd,
                    self.raw as *mut _,
                    FILE_READ_MASK,
                    &mut map,
                    priv_buf.as_mut_ptr() as *mut _,
                    &mut priv_len,
                    &mut granted,
                    &mut status,
                ) != 0;
                ffi::LocalFree(sd);
                if ok {
                    return granted != 0;
                }
                // AccessCheck 报错：不是“被拒”而是“评估不了” → 真身试开兜底。
                self.open_as_caller(&wide)
            }
        }
        #[cfg(not(windows))]
        {
            !self.deny && !path.trim().is_empty()
        }
    }

    /// 回退通道：把调用者令牌挂到当前线程上，直接 CreateFileW 试开（只开不读），
    /// 开得到就说明它对该文件确有读取权限；随后立刻 RevertToSelf。
    #[cfg(windows)]
    unsafe fn open_as_caller(&self, wide: &[u16]) -> bool {
        const GENERIC_READ: u32 = 0x8000_0000;
        const FILE_SHARE_ALL: u32 = 0x0000_0007; // READ | WRITE | DELETE
        const OPEN_EXISTING: u32 = 3;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        if ffi::SetThreadToken(std::ptr::null_mut(), self.raw as *mut std::ffi::c_void) == 0 {
            return false;
        }
        let h = ffi::CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_ALL,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        );
        let opened = h as isize != -1; // INVALID_HANDLE_VALUE
        if opened {
            ffi::CloseHandle(h);
        }
        ffi::RevertToSelf();
        opened
    }
}

/// 需要按调用者身份过滤内容回显的请求。
pub fn request_needs_caller_check(req: &findx2_ipc::IpcRequest) -> bool {
    matches!(
        req,
        findx2_ipc::IpcRequest::ContentSnippets { .. }
            | findx2_ipc::IpcRequest::ContentSnippetsAll { .. }
            | findx2_ipc::IpcRequest::ContentFullText { .. }
            | findx2_ipc::IpcRequest::ContentPdfBoxes { .. }
            | findx2_ipc::IpcRequest::ContentImageBoxes { .. }
            | findx2_ipc::IpcRequest::ContentPdfHitPages { .. }
    )
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn x8_current_token_allows_readable_file_and_denies_missing() {
        // 用当前测试可执行文件做正例：它位于构建目录（常规继承 ACL，当前用户可读）。
        let exe = std::env::current_exe().expect("测试可执行文件路径");
        let missing = exe
            .parent()
            .expect("exe 有父目录")
            .join("findx-x8-missing-file.txt");
        let token = CallerToken::current_process().expect("当前进程 token 应可打开");
        assert!(token.allows_path(&exe.to_string_lossy()));
        assert!(!token.allows_path(&missing.to_string_lossy()));
        assert!(!token.allows_path(""));
    }

    #[test]
    fn x8_allows_path_handles_inherited_auto_inherited_dacl() {
        // 回归：带 SE_DACL_AUTO_INHERITED 的继承 ACL 文件（占绝大多数：temp、WPS 缓存、
        // ProgramData 日志…）如果 GetNamedSecurityInfoW 只取 DACL，返回的 SD 不带
        // Owner/Group，AccessCheck 直接报 1338 → 被误判成“无权限”→ 预览全空。
        // 现在必须 OWNER|GROUP|DACL 一起取；AccessCheck 仍有报错时模拟调用者试开兜底。
        let dir = std::env::temp_dir().join(format!("findx-x8-acl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let f = dir.join("probe.txt");
        std::fs::write(&f, b"x").expect("写临时文件");
        let token = CallerToken::current_process().expect("当前进程 token 应可打开");
        assert!(
            token.allows_path(&f.to_string_lossy()),
            "temp 下继承 ACL 的文件应判定为可读"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn x8_only_content_text_requests_require_caller_token() {
        assert!(request_needs_caller_check(&findx2_ipc::IpcRequest::ContentFullText {
            query: "hello".into(),
            entry_index: 0,
        }));
        assert!(request_needs_caller_check(&findx2_ipc::IpcRequest::ContentSnippets {
            query: "a".into(),
            entry_indices: vec![0],
            window: 64,
        }));
        assert!(!request_needs_caller_check(&findx2_ipc::IpcRequest::Status));
        assert!(!request_needs_caller_check(&findx2_ipc::IpcRequest::PolicyGet));
    }
}