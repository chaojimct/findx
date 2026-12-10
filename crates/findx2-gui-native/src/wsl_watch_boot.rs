//! GUI 启动时拉起 `findx2 wsl-watch`（单实例互斥量在 CLI 侧，重复拉起会直接退出）。
//!
//! 只有索引里已经合并了 WSL 卷（roots 里出现 \\wsl.localhost\...）才启动，避免给
//! 没装 WSL 索引的机器凭空拉起 wsl.exe。

pub fn spawn_if_needed(roots: &[String]) {
    #[cfg(windows)]
    {
        // 2.7.5 的 WSL 增量应用会破坏伪卷的 scope 映射（占用页盘符错位），
        // 默认关闭；修好 apply_volume_change 的伪卷身份后再打开。
        // 需要试验时设置 FINDX_WSL_INCREMENTAL=1。
        if std::env::var("FINDX_WSL_INCREMENTAL").as_deref() != Ok("1") {
            return;
        }
        let has_wsl = roots.iter().any(|r| {
            let l = r.to_ascii_lowercase();
            l.starts_with("\\\\wsl.localhost\\") || l.starts_with("\\\\wsl$\\")
        });
        if !has_wsl {
            return;
        }
        let Some(exe) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("findx2.exe")))
            .filter(|p| p.is_file())
        else {
            return;
        };
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new(exe)
            .arg("wsl-watch")
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(not(windows))]
    let _ = roots;
}