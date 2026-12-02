//! 地址栏命令：输入 cmd / powershell / code . 时先当路径、再当程序，
//! 在当前目录启动。解析是纯函数，启动只在 Windows 上发生。
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Cmd,
    PowerShell,
    Code,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressCommand {
    pub kind: Kind,
    pub args: Vec<String>,
}

impl AddressCommand {
    /// 用于状态提示的可执行名。
    pub fn program(&self) -> &'static str {
        match self.kind {
            Kind::Cmd => "cmd.exe",
            Kind::PowerShell => "powershell.exe",
            Kind::Code => "code",
        }
    }

    pub fn launch(&self, cwd: &Path) -> Result<(), String> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut command = match self.kind {
                Kind::Cmd => {
                    let mut c = std::process::Command::new("cmd.exe");
                    c.current_dir(cwd);
                    if self.args.is_empty() {
                        c.arg("/K");
                    } else if !self
                        .args
                        .first()
                        .is_some_and(|a| a.eq_ignore_ascii_case("/c") || a.eq_ignore_ascii_case("/k"))
                    {
                        c.arg("/K");
                    }
                    c.args(&self.args);
                    c.creation_flags(CREATE_NEW_CONSOLE);
                    c
                }
                Kind::PowerShell => {
                    let mut c = std::process::Command::new("powershell.exe");
                    c.current_dir(cwd);
                    if self.args.is_empty() {
                        c.arg("-NoExit");
                    }
                    c.args(&self.args);
                    c.creation_flags(CREATE_NEW_CONSOLE);
                    c
                }
                Kind::Code => {
                    // code 在 PATH 上是 code.cmd，交给 cmd /C 解析。
                    let mut c = std::process::Command::new("cmd.exe");
                    c.arg("/C").arg("code");
                    if self.args.is_empty() {
                        c.arg(".");
                    }
                    c.args(&self.args);
                    c.current_dir(cwd);
                    c.creation_flags(CREATE_NO_WINDOW);
                    c
                }
            };
            command
                .spawn()
                .map(|_| ())
                .map_err(|e| format!("启动 {} 失败：{e}", self.program()))
        }
        #[cfg(not(windows))]
        {
            let _ = (self, cwd);
            Err("地址栏命令目前只在 Windows 上可用".into())
        }
    }
}

/// 解析一行地址栏输入；不认识的内容返回 None（继续按路径处理）。
pub fn parse(input: &str) -> Option<AddressCommand> {
    let trimmed = input.trim();
    let mut parts = trimmed.split_whitespace();
    let head = parts.next()?.to_ascii_lowercase();
    let args: Vec<String> = parts.map(str::to_string).collect();
    let kind = match head.as_str() {
        "cmd" | "cmd.exe" => Kind::Cmd,
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe" => Kind::PowerShell,
        "code" | "code.cmd" => Kind::Code,
        _ => return None,
    };
    Some(AddressCommand { kind, args })
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn parses_supported_commands_and_defaults() {
        let cmd = parse(" cmd ").unwrap();
        assert_eq!(cmd.kind, Kind::Cmd);
        assert!(cmd.args.is_empty());
        let ps = parse("powershell -NoProfile").unwrap();
        assert_eq!(ps.kind, Kind::PowerShell);
        assert_eq!(ps.args, ["-NoProfile"]);
        let code = parse("code .").unwrap();
        assert_eq!(code.kind, Kind::Code);
        assert_eq!(code.args, ["."]);
        assert_eq!(parse("pwsh").unwrap().kind, Kind::PowerShell);
    }

    #[test]
    fn ignores_paths_and_unknown_programs() {
        assert!(parse(r"C:\Windows\cmd").is_none());
        assert!(parse("C:/A/B").is_none());
        assert!(parse("notepad").is_none());
        assert!(parse("").is_none());
    }
}
