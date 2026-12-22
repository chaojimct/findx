# X12：可选代码签名（CI secret 提供 PFX base64；无密钥环境跳过但保留脚本与验签文档）
# 用法: pwsh -File scripts/sign-artifacts.ps1 -Path installer/stage/findx2.exe,dist/FindX-2.8.7-setup.exe
param(
  [Parameter(Mandatory)][string[]]$Path,
  [string]$PfxBase64Env = 'FINDX_SIGNING_PFX_B64',
  [string]$PfxPasswordEnv = 'FINDX_SIGNING_PFX_PASSWORD',
  [string]$TimestampUrl = 'http://timestamp.digicert.com'
)
$ErrorActionPreference = 'Stop'
$b64 = [Environment]::GetEnvironmentVariable($PfxBase64Env)
if ([string]::IsNullOrWhiteSpace($b64)) {
  Write-Host "[sign] 未提供 $PfxBase64Env，跳过代码签名（无密钥环境按计划跳过，验签脚本仍会运行）"
  exit 0
}
$pass = [Environment]::GetEnvironmentVariable($PfxPasswordEnv)
if ($null -eq $pass) { $pass = '' }
$signtool = $null
$candidates = @()
$kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
if (Test-Path $kits) {
  $candidates += Get-ChildItem -Path $kits -Recurse -Filter signtool.exe -ErrorAction SilentlyContinue | Where-Object { $_.FullName -match '\\x64\\' } | Sort-Object FullName -Descending | ForEach-Object { $_.FullName }
}
$cmd = Get-Command signtool.exe -ErrorAction SilentlyContinue
if ($cmd) { $candidates += $cmd.Source }
if ($candidates.Count -gt 0) { $signtool = $candidates[0] }
if (-not $signtool) { throw '[sign] 找不到 signtool.exe（需安装 Windows SDK）' }
$pfx = Join-Path ([System.IO.Path]::GetTempPath()) ("findx-sign-" + [guid]::NewGuid().ToString('N') + '.pfx')
try {
  [System.IO.File]::WriteAllBytes($pfx, [Convert]::FromBase64String($b64))
  foreach ($p in ($Path -join ',' -split ',')) {
    $p = $p.Trim()
    if (-not $p -or -not (Test-Path -LiteralPath $p)) { throw "[sign] 文件不存在: $p" }
    & $signtool sign /fd SHA256 /f $pfx /p $pass /tr $TimestampUrl /td SHA256 $p
    if ($LASTEXITCODE -ne 0) { throw "[sign] signtool 签名失败 ($LASTEXITCODE): $p" }
    Write-Host "[sign] 已签名: $p"
  }
} finally {
  if (Test-Path -LiteralPath $pfx) { Remove-Item -LiteralPath $pfx -Force -ErrorAction SilentlyContinue }
}