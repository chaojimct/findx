//! `findx2 wsl-watch`：在 WSL 发行版里常驻 agent watch。
//!
//! 服务只做 Windows 侧的 tail（wsl/<发行版>.events.jsonl），真正的事件源是发行版里
//! 的 inotify/fanotify。本进程负责：
//! 1) 把静态 musl agent 拷进发行版（/root/.findx2/）；
//! 2) 拉起 `agent watch --output <drvfs 路径>`；
//! 3) agent 退出（发行版重启、更新）后自动重连。
//!
//! 单实例：全局命名互斥量，GUI 重复拉起不会产生两个 watcher 写同一份事件文件。

use std::path::{Path, PathBuf};
use std::time::Duration;

fn wsl_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("FindX")
        .join("wsl")
}

/// `C:\a\b` -> `/mnt/c/a/b`
fn to_wsl_path(p: &Path) -> Result<String, String> {
    let s = p.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() < 3 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return Err(format!("只支持盘符路径: {s}"));
    }
    let drive = (bytes[0] as char).to_ascii_lowercase();
    let rest = s[2..].replace('\\', "/");
    Ok(format!("/mnt/{drive}{rest}"))
}

fn list_distros() -> Result<Vec<String>, String> {
    let out = std::process::Command::new("wsl.exe")
        .args(["-l", "-q"])
        .output()
        .map_err(|e| format!("wsl.exe 启动失败: {e}"))?;
    if !out.status.success() {
        return Err("wsl -l -q 失败（WSL 未安装或未初始化？）".into());
    }
    let raw = out.stdout;
    let text = if raw.len() % 2 == 0 && raw.contains(&0) {
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&raw).into_owned()
    };
    Ok(text
        .lines()
        .map(|l| l.trim().trim_matches('\u{feff}').trim_end_matches('\0').trim())
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect())
}

fn resolve_agent(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!("指定的 agent 不存在: {}", p.display()));
    }
    let mut candidates = vec![wsl_dir().join("findx2-wsl-agent")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("findx2-wsl-agent"));
            candidates.push(dir.join(r"resources\findx2-wsl-agent"));
        }
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| "找不到 findx2-wsl-agent（安装包 resources 或 C:\\ProgramData\\FindX\\wsl）".into())
}

#[cfg(windows)]
fn ensure_single_instance() -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    let name: Vec<u16> = "Global\\FindX2WslWatch\0".encode_utf16().collect();
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
        .map_err(|e| format!("创建互斥量失败: {e}"))?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Err("已有 findx2 wsl-watch 在运行（单实例）".into());
    }
    std::mem::forget(handle);
    Ok(())
}

fn systemd_unit_active(distro: &str) -> bool {
    std::process::Command::new("wsl.exe")
        .args([
            "-d",
            distro,
            "-u",
            "root",
            "-e",
            "systemctl",
            "is-active",
            "findx2-wsl-watch.service",
        ])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "active")
        .unwrap_or(false)
}

fn supervise(distro: String, root: Option<String>, agent: PathBuf) -> Result<(), String> {
    let events = wsl_dir().join(format!("{distro}.events.jsonl"));
    let agent_host = wsl_dir().join("findx2-wsl-agent");
    let _ = std::fs::create_dir_all(wsl_dir());
    if agent != agent_host {
        let tmp = agent_host.with_extension("new");
        std::fs::copy(&agent, &tmp).map_err(|e| format!("拷贝 agent 失败: {e}"))?;
        std::fs::rename(&tmp, &agent_host).map_err(|e| format!("替换 agent 失败: {e}"))?;
    }
    let wsl_agent = to_wsl_path(&agent_host)?;
    let wsl_events = to_wsl_path(&events)?;
    // 发行版里已启用 systemd 常驻服务时，CLI 只做探测，绝不再拷贝/拉起一份：
    // 否则 cp 会撞上正在运行的 agent（Text file busy），退出码不是 10，CLI 会每 5 秒重试。
    if systemd_unit_active(&distro) {
        eprintln!("wsl-watch: {distro} 已由 systemd 常驻，跳过 CLI 拉起");
        return Ok(());
    }
    // docker-desktop 这类系统发行版没有 drvfs（/mnt/c 不存在），事件文件写不出来。
    let probe = std::process::Command::new("wsl.exe")
        .args(["-d", &distro, "-e", "sh", "-c", "test -d /mnt/c"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !probe {
        eprintln!("wsl-watch: {distro} 看不到 /mnt/c（系统发行版？），跳过增量采集");
        return Ok(());
    }
    loop {
        eprintln!(
            "wsl-watch: 启动 {distro} watch（root={}）",
            root.as_deref().unwrap_or("auto")
        );
        let root_arg = root
            .as_ref()
            .map(|r| format!(" --root '{r}'"))
            .unwrap_or_default();
        let cmd = format!(
            "mkdir -p /root/.findx2 && cp '{wsl_agent}' /root/.findx2/findx2-wsl-agent && chmod +x /root/.findx2/findx2-wsl-agent && exec /root/.findx2/findx2-wsl-agent watch --output '{wsl_events}'{root_arg}"
        );
        let status = std::process::Command::new("wsl.exe")
            .args(["-d", &distro, "-u", "root", "-e", "sh", "-c", &cmd])
            .status();
        match status {
            Ok(s) if s.code() == Some(10) => {
                eprintln!("wsl-watch: {distro} 已有常驻 agent（systemd），本进程退出");
                return Ok(());
            }
            Ok(s) => eprintln!("wsl-watch: {distro} agent 退出（{s}），5 秒后重启"),
            Err(e) => eprintln!("wsl-watch: {distro} 启动失败（{e}），5 秒后重试"),
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

pub fn run(
    distros: Vec<String>,
    root: Option<String>,
    agent: Option<PathBuf>,
) -> Result<(), String> {
    #[cfg(not(windows))]
    {
        let _ = (distros, root, agent);
        return Err("wsl-watch 仅在 Windows 上可用".into());
    }
    #[cfg(windows)]
    {
        ensure_single_instance()?;
        let agent = resolve_agent(agent)?;
        let list = if distros.is_empty() {
            list_distros()?
        } else {
            distros
        };
        if list.is_empty() {
            return Err("没有检测到 WSL 发行版".into());
        }
        let mut handles = Vec::new();
        for distro in list {
            let root = root.clone();
            let agent = agent.clone();
            handles.push(std::thread::spawn(move || {
                let _ = supervise(distro, root, agent);
            }));
        }
        for h in handles {
            let _ = h.join();
        }
        Ok(())
    }
}