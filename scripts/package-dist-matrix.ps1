# X12：分发矩阵打包（便携版 / 离线包 / Scoop / WinGet / 更新清单 / 分发索引）
# 用法: pwsh -File scripts/package-dist-matrix.ps1 -Version 2.8.7 -Stage installer/stage -Dist dist
param(
  [Parameter(Mandatory)][string]$Version,
  [string]$Stage = 'installer\stage',
  [string]$Dist = 'dist'
)
$ErrorActionPreference = 'Stop'
$Stage = (Resolve-Path $Stage).Path
if (-not (Test-Path $Dist)) { New-Item -ItemType Directory -Path $Dist | Out-Null }
$Dist = (Resolve-Path $Dist).Path
function Sha256($p) { (Get-FileHash -LiteralPath $p -Algorithm SHA256).Hash.ToLowerInvariant() }
function Write-Utf8($p, $text) { [System.IO.File]::WriteAllText($p, $text + "`n", [System.Text.UTF8Encoding]::new($false)) }

# 1) 便携版：stage 目录全部文件（不含安装脚本生成物）打 zip
$portable = Join-Path $Dist "FindX-$Version-portable.zip"
if (Test-Path $portable) { Remove-Item -LiteralPath $portable -Force }
$stageItems = Get-ChildItem -LiteralPath $Stage -Force | Where-Object { $_.Name -notin @('stage-manifest.json') }
$tmpStage = Join-Path ([System.IO.Path]::GetTempPath()) ("findx-portable-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmpStage | Out-Null
try {
  foreach ($it in $stageItems) { Copy-Item -LiteralPath $it.FullName -Destination $tmpStage -Recurse -Force }
  Compress-Archive -Path (Join-Path $tmpStage '*') -DestinationPath $portable -Force
} finally { Remove-Item -LiteralPath $tmpStage -Recurse -Force -ErrorAction SilentlyContinue }
$portableHash = Sha256 $portable
$portableSize = (Get-Item -LiteralPath $portable).Length

# 2) 安装包（若已生成）
$setup = Join-Path $Dist "FindX-$Version-setup.exe"
$hasSetup = Test-Path $setup
$setupHash = if ($hasSetup) { Sha256 $setup } else { '' }
$setupSize = if ($hasSetup) { (Get-Item -LiteralPath $setup).Length } else { 0 }

# 3) 离线包：安装包 + 便携版 + 使用说明
$offline = Join-Path $Dist "FindX-$Version-offline.zip"
if (Test-Path $offline) { Remove-Item -LiteralPath $offline -Force }
$tmpOffline = Join-Path ([System.IO.Path]::GetTempPath()) ("findx-offline-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmpOffline | Out-Null
try {
  if ($hasSetup) { Copy-Item -LiteralPath $setup -Destination $tmpOffline -Force }
  Copy-Item -LiteralPath $portable -Destination $tmpOffline -Force
  $readme = @"
FindX $Version 离线包
=====================
- 安装版：运行 FindX-$Version-setup.exe（若存在）。
- 便携版：解压 FindX-$Version-portable.zip 到任意目录，直接运行 FindX.exe（GUI）或 findx2.exe（CLI）。
- 校验：PowerShell 运行 Get-FileHash <文件> -Algorithm SHA256 与 SHA256SUMS.txt 比对。
- 国内镜像：见 docs/distribution.md 配置 FINDX_CN_MIRROR_ROOT / 镜像站地址。
"@
  Write-Utf8 (Join-Path $tmpOffline 'README.txt') $readme
  Compress-Archive -Path (Join-Path $tmpOffline '*') -DestinationPath $offline -Force
} finally { Remove-Item -LiteralPath $tmpOffline -Recurse -Force -ErrorAction SilentlyContinue }
$offlineHash = Sha256 $offline
$offlineSize = (Get-Item -LiteralPath $offline).Length

$baseUrl = "https://github.com/chaojimct/findx/releases/download/v$Version"

# 4) Scoop manifest
$scoop = [ordered]@{
  version      = $Version
  description  = 'FindX — 高速本地文件索引与全文搜索'
  homepage     = 'https://github.com/chaojimct/findx'
  license      = 'MIT OR Apache-2.0'
  architecture = [ordered]@{
    '64bit' = [ordered]@{
      url       = "$baseUrl/FindX-$Version-portable.zip"
      hash      = $portableHash
      extract_dir = ''
    }
  }
  bin          = @('FindX.exe', 'findx2.exe', 'fx.exe', 'findx2-service.exe')
  autoupdate   = [ordered]@{
    architecture = [ordered]@{
      '64bit' = [ordered]@{ url = "$baseUrl/FindX-$Version-portable.zip" }
    }
  }
}
Write-Utf8 (Join-Path $Dist "FindX-$Version-scoop.json") ($scoop | ConvertTo-Json -Depth 10)

# 5) WinGet manifest（zip 内 3 个 yaml：version / installer / locale）
$winget = Join-Path $Dist "FindX-$Version-winget.zip"
if (Test-Path $winget) { Remove-Item -LiteralPath $winget -Force }
$tmpWinget = Join-Path ([System.IO.Path]::GetTempPath()) ("findx-winget-" + [guid]::NewGuid().ToString('N'))
$id = 'Chaojimct.FindX'
$verYaml = @"
PackageIdentifier: $id
PackageVersion: $Version
DefaultLocale: zh-CN
ManifestType: version
ManifestVersion: 1.6.0
"@
$installerYaml = @"
PackageIdentifier: $id
PackageVersion: $Version
InstallerLocale: zh-CN
Platform:
- Windows.Desktop
MinimumOSVersion: 10.0.17763.0
InstallerType: inno
Scope: machine
InstallModes:
- interactive
- silent
- silentWithProgress
UpgradeBehavior: install
Installers:
- Architecture: x64
  InstallerUrl: $baseUrl/FindX-$Version-setup.exe
  InstallerSha256: $($setupHash.ToUpperInvariant())
  InstallerSwitches:
    Custom: /DUpgradeGatesApproved=1
ManifestType: installer
ManifestVersion: 1.6.0
"@
$localeYaml = @"
PackageIdentifier: $id
PackageVersion: $Version
PackageLocale: zh-CN
Publisher: Chaojimct
PublisherUrl: https://github.com/chaojimct
PackageName: FindX
PackageUrl: https://github.com/chaojimct/findx
License: MIT OR Apache-2.0
ShortDescription: FindX — 高速本地文件索引与全文搜索
ManifestType: defaultLocale
ManifestVersion: 1.6.0
"@
New-Item -ItemType Directory -Path (Join-Path $tmpWinget "manifests\c\$id\$Version") -Force | Out-Null
Write-Utf8 (Join-Path $tmpWinget "manifests\c\$id\$Version\Chaojimct.FindX.yaml") $verYaml
Write-Utf8 (Join-Path $tmpWinget "manifests\c\$id\$Version\Chaojimct.FindX.installer.yaml") $installerYaml
Write-Utf8 (Join-Path $tmpWinget "manifests\c\$id\$Version\Chaojimct.FindX.locale.zh-CN.yaml") $localeYaml
Compress-Archive -Path (Join-Path $tmpWinget 'manifests') -DestinationPath $winget -Force
Remove-Item -LiteralPath $tmpWinget -Recurse -Force -ErrorAction SilentlyContinue
$wingetHash = Sha256 $winget
$wingetSize = (Get-Item -LiteralPath $winget).Length

# 6) 增量更新清单（列出本版全部可下载资产 + sha256）
$assets = @()
foreach ($item in @(
  @{ n = "FindX-$Version-setup.exe"; h = $setupHash; s = $setupSize; ok = $hasSetup },
  @{ n = "FindX-$Version-portable.zip"; h = $portableHash; s = $portableSize; ok = $true },
  @{ n = "FindX-$Version-offline.zip"; h = $offlineHash; s = $offlineSize; ok = $true },
  @{ n = "FindX-$Version-scoop.json"; h = ''; s = 0; ok = $true },
  @{ n = "FindX-$Version-winget.zip"; h = $wingetHash; s = $wingetSize; ok = $true }
)) {
  if (-not $item.ok) { continue }
  $path = Join-Path $Dist $item.n
  $h = if ($item.h) { $item.h } else { Sha256 $path }
  $assets += [ordered]@{
    name = $item.n
    sha256 = $h
    size = if ($item.s) { $item.s } else { (Get-Item -LiteralPath $path).Length }
    url = "$baseUrl/$($item.n)"
  }
}
$manifest = [ordered]@{
  version = $Version
  channel = 'stable'
  published_at = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
  assets = $assets
}
Write-Utf8 (Join-Path $Dist "FindX-$Version-update.json") ($manifest | ConvertTo-Json -Depth 8)

# 7) 分发索引（镜像同步脚本消费）
$distIndex = [ordered]@{
  version = $Version
  generated_at = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
  mirror = @{
    cn_script = 'scripts/sync-cn-mirror.ps1'
    env = 'FINDX_CN_MIRROR_ROOT'
  }
  artifacts = $assets | ForEach-Object { $_ }
}
Write-Utf8 (Join-Path $Dist "FindX-$Version-distribution.json") ($distIndex | ConvertTo-Json -Depth 8)

Write-Host "X12 分发矩阵已生成: $Dist (portable=$portableHash offline=$offlineHash)"