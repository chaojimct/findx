//! 在交互用户会话里拉起进程（Session 0 服务看不到 `FindWindow`）。

use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, TokenPrimary, TOKEN_ALL_ACCESS,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
};
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcessId, WaitForSingleObject, CREATE_NO_WINDOW,
    CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

pub(crate) fn current_session_id() -> u32 {
    let mut sid = 0u32;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) }.is_ok() {
        sid
    } else {
        0
    }
}

const RETRY_FAST: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(300);
/// 宿主连续运行超过这个时间后退出，视为稳定运行后的单次退出，不沿用崩溃退避计数。
const STABLE_RUN: Duration = Duration::from_secs(60);

fn retry_delay(failures: u32) -> Duration {
    // 5s, 10s, 20s, ... 封顶 5min；无交互会话/无 token 时避免每 5 秒刷一条 WARN。
    let shift = failures.min(6);
    RETRY_FAST
        .checked_mul(1u32 << shift)
        .unwrap_or(RETRY_MAX)
        .min(RETRY_MAX)
}

fn spawn_error_kind(error: &anyhow::Error) -> &'static str {
    let msg = error.to_string();
    if msg.contains("没有交互用户会话") {
        "no-active-session"
    } else if msg.contains("WTSQueryUserToken") {
        "query-user-token"
    } else if msg.contains("DuplicateTokenEx") {
        "duplicate-token"
    } else if msg.contains("CreateProcessAsUser") {
        "create-process-as-user"
    } else {
        "other"
    }
}

/// Session 0 里不要自己建 Everything 窗口；在活动用户会话循环拉起 `--everything-host`。
pub(crate) fn spawn_everything_host_watchdog(pipe: String) {
    let _ = std::thread::Builder::new()
        .name("everything-host-wd".into())
        .spawn(move || {
            let mut failures = 0u32;
            let mut last_error_kind: Option<&'static str> = None;

            loop {
                let started = Instant::now();
                match spawn_everything_host(&pipe) {
                    Ok(proc) => {
                        if failures > 0 || last_error_kind.is_some() {
                            info!("Everything 兼容宿主拉起已恢复");
                        } else {
                            info!("已在用户会话启动 Everything 兼容宿主");
                        }
                        failures = 0;
                        last_error_kind = None;

                        unsafe {
                            let _ = WaitForSingleObject(proc, u32::MAX);
                            let _ = CloseHandle(proc);
                        }

                        let ran = started.elapsed();
                        let delay = if ran >= STABLE_RUN {
                            failures = 0;
                            RETRY_FAST
                        } else {
                            let delay = retry_delay(failures);
                            failures = failures.saturating_add(1);
                            delay
                        };
                        warn!(
                            ran_secs = ran.as_secs(),
                            retry_secs = delay.as_secs(),
                            "Everything 兼容宿主已退出"
                        );
                        std::thread::sleep(delay);
                    }
                    Err(e) => {
                        let kind = spawn_error_kind(&e);
                        let delay = retry_delay(failures);
                        let first_or_changed = last_error_kind != Some(kind);
                        // 同类持续失败只在首次、错误类型变化和每 10 次提醒时打 WARN；
                        // 其余降为 DEBUG，避免服务日志被同一个会话错误刷满。
                        if first_or_changed || failures % 10 == 0 {
                            warn!(
                                kind,
                                attempt = failures + 1,
                                retry_secs = delay.as_secs(),
                                "拉起 Everything 兼容宿主失败；同类错误将退避重试，恢复后记录一次: {e}"
                            );
                        } else {
                            debug!(
                                kind,
                                attempt = failures + 1,
                                retry_secs = delay.as_secs(),
                                "等待退避后重试拉起 Everything 兼容宿主: {e}"
                            );
                        }
                        last_error_kind = Some(kind);
                        failures = failures.saturating_add(1);
                        std::thread::sleep(delay);
                    }
                }
            }
        });
}

fn spawn_everything_host(pipe: &str) -> anyhow::Result<HANDLE> {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == 0 || session == u32::MAX {
        return Err(anyhow::anyhow!("当前没有交互用户会话"));
    }

    let exe = std::env::current_exe()?;
    let mut cmd = OsString::from("\"");
    cmd.push(exe.as_os_str());
    cmd.push("\" --everything-host --pipe ");
    cmd.push(pipe);

    unsafe { create_process_in_session(session, &exe, &cmd) }
}

unsafe fn create_process_in_session(
    session: u32,
    exe: &std::path::Path,
    cmd: &OsString,
) -> anyhow::Result<HANDLE> {
    let mut user = HANDLE::default();
    WTSQueryUserToken(session, &mut user).map_err(|e| anyhow::anyhow!("WTSQueryUserToken: {e}"))?;

    let mut primary = HANDLE::default();
    let dup = DuplicateTokenEx(
        user,
        TOKEN_ALL_ACCESS,
        None,
        SecurityImpersonation,
        TokenPrimary,
        &mut primary,
    );
    let _ = CloseHandle(user);
    dup.map_err(|e| anyhow::anyhow!("DuplicateTokenEx: {e}"))?;

    let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut cmd_w: Vec<u16> = cmd.encode_wide().chain(Some(0)).collect();
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();

    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_HIDE.0 as u16,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();

    let created = CreateProcessAsUserW(
        Some(primary),
        PCWSTR(exe_w.as_ptr()),
        Some(PWSTR(cmd_w.as_mut_ptr())),
        None,
        None,
        false,
        CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
        None,
        None,
        &si,
        &mut pi,
    );
    let _ = CloseHandle(primary);
    created.map_err(|e| anyhow::anyhow!("CreateProcessAsUser: {e}"))?;

    let _ = CloseHandle(pi.hThread);

    // 2.4.5：宿主挂进 KILL_ON_JOB_CLOSE 的 Job。服务进程退出（优雅停止/崩溃/硬杀）时
    // job 句柄由 OS 关闭 → 宿主随之被杀。否则宿主成孤儿：服务每次重启泄漏一个
    // --everything-host 进程，且它锁住服务 exe，阻碍升级时的 exe 替换。
    // job 句柄故意不关——进程存活期间保持打开正是「退出即杀」的开关。
    if let Err(e) = unsafe { assign_kill_on_close(pi.hProcess) } {
        warn!("宿主未挂 kill-on-close Job（泄漏风险）: {e}");
    }

    Ok(pi.hProcess)
}

/// 把进程挂进 kill-on-close Job（失败不阻断——宿主照常工作，只是退出时可能残留）。
unsafe fn assign_kill_on_close(process: HANDLE) -> anyhow::Result<()> {
    let job = CreateJobObjectW(None, PCWSTR::null())
        .map_err(|e| anyhow::anyhow!("CreateJobObjectW: {e}"))?;
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    SetInformationJobObject(
        job,
        JobObjectExtendedLimitInformation,
        &info as *const _ as *const core::ffi::c_void,
        std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
    )
    .map_err(|e| anyhow::anyhow!("SetInformationJobObject: {e}"))?;
    AssignProcessToJobObject(job, process)
        .map_err(|e| anyhow::anyhow!("AssignProcessToJobObject: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_is_exponential_and_capped() {
        assert_eq!(retry_delay(0), Duration::from_secs(5));
        assert_eq!(retry_delay(1), Duration::from_secs(10));
        assert_eq!(retry_delay(2), Duration::from_secs(20));
        assert_eq!(retry_delay(6), Duration::from_secs(300));
        assert_eq!(retry_delay(20), Duration::from_secs(300));
    }

    #[test]
    fn classifies_common_session_spawn_failures() {
        let no_session = anyhow::anyhow!("当前没有交互用户会话");
        assert_eq!(spawn_error_kind(&no_session), "no-active-session");

        let token = anyhow::anyhow!("WTSQueryUserToken: 试图引用不存在的令牌。 (0x800703F0)");
        assert_eq!(spawn_error_kind(&token), "query-user-token");

        let other = anyhow::anyhow!("CreateProcessAsUser: boom");
        assert_eq!(spawn_error_kind(&other), "create-process-as-user");
    }
}
