# X12：发布产物验签 + SHA256 校验。无签名环境报告 unsigned 并成功退出；-RequireSigned 时强制全部有效签名。
# 用法: pwsh -File scripts/verify-signatures.ps1 -Path installer/stage/findx2.exe,dist/FindX-2.8.7-setup.exe [-RequireSigned]
param(
  [Parameter(Mandatory)][string[]]$Path,
  [switch]$RequireSigned,
  [string]$Sha256Sums
)
$ErrorActionPreference = 'Stop'
$failed = 0
$files = @()
foreach ($p in ($Path -join ',' -split ',')) {
  $p = $p.Trim()
  if ($p) { $files += $p }
}
foreach ($f in $files) {
  if (-not (Test-Path -LiteralPath $f)) { Write-Host "[verify][FAIL] 文件不存在: $f" -ForegroundColor Red; $failed++; continue }
  $sig = Get-AuthenticodeSignature -LiteralPath $f
  $h = (Get-FileHash -LiteralPath $f -Algorithm SHA256).Hash.ToLowerInvariant()
  Write-Host "[verify] $([System.IO.Path]::GetFileName($f)) sha256=$h signature=$($sig.Status)"
  if ($RequireSigned -and $sig.Status -ne 'Valid') {
    Write-Host "[verify][FAIL] 需要有效代码签名: $f ($($sig.Status))" -ForegroundColor Red
    $failed++
  }
}
if ($Sha256Sums -and (Test-Path -LiteralPath $Sha256Sums)) {
  $dir = Split-Path -Parent $Sha256Sums
  foreach ($line in Get-Content -LiteralPath $Sha256Sums) {
    if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
      $want = $Matches[1].ToLowerInvariant(); $name = $Matches[2].Trim()
      $fp = Join-Path $dir $name
      if (-not (Test-Path -LiteralPath $fp)) { Write-Host "[verify][FAIL] SHA256SUMS 列出但缺失: $name" -ForegroundColor Red; $failed++; continue }
      $got = (Get-FileHash -LiteralPath $fp -Algorithm SHA256).Hash.ToLowerInvariant()
      if ($got -ne $want) { Write-Host "[verify][FAIL] SHA256 不一致: $name" -ForegroundColor Red; $failed++ }
    }
  }
}
if ($failed -gt 0) { Write-Host "[verify] 失败项: $failed" -ForegroundColor Red; exit 1 }
Write-Host '[verify] 验签/校验通过'