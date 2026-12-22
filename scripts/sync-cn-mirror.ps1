# X12：国内镜像同步（把 dist 产物与 update/distribution 清单同步到配置的镜像根/Rclone 远端）
# 用法:
#   pwsh -File scripts/sync-cn-mirror.ps1 -Dist dist -Version 2.8.7 -DryRun
#   设置 FINDX_CN_MIRROR_ROOT=D:\mirror\findx 或 rclone:remote:findx 后执行（无环境变量时跳过并提示）
param(
  [string]$Dist = 'dist',
  [Parameter(Mandatory)][string]$Version,
  [string]$MirrorRoot = $env:FINDX_CN_MIRROR_ROOT,
  [switch]$DryRun
)
$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($MirrorRoot)) {
  Write-Host '[mirror] 未配置 FINDX_CN_MIRROR_ROOT，跳过国内镜像同步（配置后可用本脚本同步或接入 CI secret）'
  exit 0
}
if (-not (Test-Path -LiteralPath $Dist)) { throw "[mirror] dist 目录不存在: $Dist" }
$files = Get-ChildItem -LiteralPath $Dist -File | Where-Object { $_.Name -match "^FindX-$([regex]::Escape($Version))-(setup\.exe|portable\.zip|offline\.zip|scoop\.json|winget\.zip|update\.json|distribution\.json)$" }
if (-not $files) { throw "[mirror] dist 下没有 $Version 的分发产物" }
$target = Join-Path $MirrorRoot "v$Version"
if ($DryRun) {
  Write-Host "[mirror][dry-run] 将同步 $($files.Count) 个文件到 $target"
  $files | ForEach-Object { Write-Host "  $($_.Name) ($($_.Length) B)" }
  exit 0
}
if ($MirrorRoot -match '^rclone:') {
  $remote = $MirrorRoot.Substring('rclone:'.Length)
  $rclone = Get-Command rclone -ErrorAction SilentlyContinue
  if (-not $rclone) { throw '[mirror] 未找到 rclone 命令' }
  foreach ($f in $files) {
    & rclone copyto $f.FullName "${remote}/v$Version/$($f.Name)"
    if ($LASTEXITCODE -ne 0) { throw "[mirror] rclone 上传失败: $($f.Name)" }
  }
} else {
  New-Item -ItemType Directory -Path $target -Force | Out-Null
  foreach ($f in $files) { Copy-Item -LiteralPath $f.FullName -Destination $target -Force }
  # 简单索引页，便于镜像站直接浏览
  $list = ($files | ForEach-Object { "<li><a href=`"$($_.Name)`">$($_.Name)</a> ($($_.Length) B)</li>" }) -join "`n"
  $html = "<!doctype html><meta charset=`"utf-8`"><title>FindX $Version 镜像</title><h1>FindX $Version</h1><ul>`n$list`n</ul>"
  [System.IO.File]::WriteAllText((Join-Path $target 'index.html'), $html, [System.Text.UTF8Encoding]::new($false))
}
Write-Host "[mirror] 已同步 $($files.Count) 个文件到 $target"