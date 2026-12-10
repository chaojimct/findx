# WSL 文件索引（2.7.4 开发中）

目标：把 WSL 发行版里的文件也索引进 FindX，并在“此电脑”里作为一个卷根显示，
路径形如 `\\wsl.localhost\Ubuntu\home\user\...`，可以直接搜索、预览、打开。

## 为什么不在 Windows 侧直接扫

Windows 只能通过 9P 访问 WSL（`\\wsl.localhost\<发行版>`）。实测：

- 枚举约 **1.8k 条/秒**，300 万条目 ≈ 30 分钟；
- 没有 NTFS USN，增量只能轮询；
- 拿不到稳定 inode，身份只能用路径。

所以正式路径是**在发行版内部跑一个静态 Linux agent**：

- 复用 `findx2-linux` 的并行 `getdents64` 扫描器 + 原生 inode；
- 实测 300 万条目 **37 秒**（16 线程，/root 84GB + /home 58GB + /usr 9GB）；
- 增量走 inotify/fanotify（agent 的 `watch` 子命令，输出 JSON Lines）。

## 组成

| 组件 | 位置 | 作用 |
|---|---|---|
| agent | `crates/findx2-wsl-agent`（musl 静态二进制） | 在发行版内 `scan` / `watch` |
| 导入 | `crates/findx2-service/src/wsl_import.rs` | 服务启动时把 `wsl\*.index.bin` 作为伪卷合并 |
| 侧栏 | `findx2-gui-native/src/prefs.rs` | “此电脑”里列出 `\\wsl.localhost\<发行版>` |

伪卷约定：

- `volume_letter = 0xC0 + n`（非 A-Z，Everything 掩码/USN 盘符逻辑自动忽略）；
- `root_prefix = \\wsl.localhost\<发行版>`，`compose_volume_dir_path` 优先按它拼路径；
- 不参与 USN watch（没有 NTFS journal）。

## 使用

1. 在 WSL 里构建 agent（一次性）：

   ```bash
   cd /mnt/c/Users/<你>/dev/tools/findx2
   cargo build --release --target x86_64-unknown-linux-musl -p findx2-wsl-agent
   cp target/x86_64-unknown-linux-musl/release/findx2-wsl-agent dist/
   ```

2. 在 Windows 侧扫描并导入：

   ```powershell
   powershell -File scripts/wsl-scan.ps1 -RestartService
   ```

   默认扫全部发行版的 `/`；也可以 `-Distro Ubuntu -Root /home` 只扫用户目录。

3. 打开 GUI → 占用/浏览的“此电脑”，会多出一个 WSL 卷。

## 增量状态（2.7.5）

- `findx2 wsl-watch` 默认**不启动**（GUI 也不再自启）：实测把 WSL 事件应用到伪卷会
  破坏卷 scope，占用页出现盘符错位（C: 显示 E: 内容）。重启服务即恢复。
- 需要试验时设置环境变量 `FINDX_WSL_INCREMENTAL=1` 再启动 GUI。
- WSL 内容变化后目前用「重扫 + 干净重建」刷新（见下）。

## 限制 / 后续

- 增量：agent `watch` 已能把 inotify 事件写成 JSON Lines（`create/delete/rename/data`），
  但 Windows 侧还没有消费通道；目前靠重跑 `wsl-scan.ps1` 全量刷新。
- 大小写：Linux 区分大小写，而索引路径按 NTFS 语义小写归一；`/Foo` 与 `/foo`
  会被合并。后续给 `VolumeState` 加 `case_sensitive` 再改 `resolve_dir_path_lower`。
- `/mnt/c` 等 9p 挂载已在扫描器里跳过，不会把 Windows 盘再索引一遍。
- agent 需要 root（默认 `wsl -u root`）才能扫 `/root`；只扫 `/home` 时可用普通用户。
- 安装器暂未内置 agent；后续会把 musl 二进制放进 `resources\` 并在安装时放到
  `C:\ProgramData\FindX\wsl\`。