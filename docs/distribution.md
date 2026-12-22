# FindX 分发矩阵（X12）

每个 tag `v<ver>` 的 Build & Release 工作流除官方安装包 `FindX-<ver>-setup.exe` 外，还产出：

| 产物 | 用途 |
|---|---|
| `FindX-<ver>-portable.zip` | 便携版：解压即用（`FindX.exe` / `findx2.exe` / `fx.exe` / `findx2-service.exe`） |
| `FindX-<ver>-offline.zip` | 离线包：安装包 + 便携版 + `README.txt` |
| `FindX-<ver>-scoop.json` | Scoop 清单（64bit，指向便携版 zip 与 SHA-256） |
| `FindX-<ver>-winget.zip` | WinGet 清单（version / installer / locale 三个 YAML） |
| `FindX-<ver>-update.json` | 增量更新清单（version/channel/资产 name+sha256+size+url） |
| `FindX-<ver>-distribution.json` | 分发索引（镜像同步脚本消费） |
| `SHA256SUMS.txt` | 全部产物 SHA-256 |

## 本地生成与校验

```powershell
pwsh -File scripts/package-dist-matrix.ps1 -Version 2.8.7 -Stage installer/stage -Dist dist
pwsh -File scripts/verify-signatures.ps1 -Path dist/FindX-2.8.7-setup.exe -Sha256Sums dist/SHA256SUMS.txt
findx2 update-check --current-version 2.8.6 --manifest dist/FindX-2.8.7-update.json --json
```

## 国内镜像

- 设置 `FINDX_CN_MIRROR_ROOT` 为本地镜像目录（如 `D:\mirror\findx`）或 `rclone:remote:findx`；
- `pwsh -File scripts/sync-cn-mirror.ps1 -Dist dist -Version 2.8.7`（可加 `-DryRun`）；
- CI 中配置同名 secret 后自动同步，未配置时跳过并打印提示。

## 代码签名与验签

- `scripts/sign-artifacts.ps1` 读取 CI secret `FINDX_SIGNING_PFX_B64`（PFX base64）与 `FINDX_SIGNING_PFX_PASSWORD`，用 Windows SDK `signtool` 以 SHA-256 + RFC3161 时间戳签名 stage 二进制与安装包；无密钥环境跳过签名。
- `scripts/verify-signatures.ps1` 始终运行：打印每个文件的 Authenticode 状态与 SHA-256；带 secret 的 CI 以 `-RequireSigned` 强制全部 `Valid`，并用 `-Sha256Sums` 校验清单。无密钥环境报告 unsigned 但保留验签路径与文档。