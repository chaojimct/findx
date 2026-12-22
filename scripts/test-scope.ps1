# test-scope.ps1 — 按改动范围选择测试范围（E3）
# 用法:
#   powershell -ExecutionPolicy Bypass -File scripts/test-scope.ps1                 # 对比 HEAD~1..HEAD，只打印命令
#   powershell -ExecutionPolicy Bypass -File scripts/test-scope.ps1 -Base origin/main -Execute
#   powershell -ExecutionPolicy Bypass -File scripts/test-scope.ps1 -Files crates/findx2-core/src/search.rs -Execute
param(
  [string]$Base = 'HEAD~1',
  [string[]]$Files = @(),
  [switch]$Execute
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

if ($Files.Count -gt 0) { $Files = @($Files | ForEach-Object { $_ -split ',' } | Where-Object { $_ }) }
if ($Files.Count -eq 0) {
  $Files = @(git diff --name-only $Base..HEAD 2>$null)
  if (-not $Files) { $Files = git diff --name-only 2>$null }
  if (-not $Files) { $Files = git status --porcelain | ForEach-Object { $_.Substring(3).Trim() } }
}

$cmds = New-Object System.Collections.Generic.List[string]
function Add($c) { if (-not $script:cmds.Contains($c)) { $script:cmds.Add($c) } }

foreach ($f in $Files) {
  if (-not $f) { continue }
  $f = $f -replace '\\', '/'
  switch -Regex ($f) {
    '^crates/findx2-core/'      { Add 'cargo test -p findx2-core --lib --features pinyin -- --test-threads=1'; break }
    '^crates/findx2-policy/'    { Add 'cargo test -p findx2-policy --lib -- --test-threads=1'; break }
    '^crates/findx2-pinyin/'    { Add 'cargo test -p findx2-pinyin --lib -- --test-threads=1'; break }
    '^crates/findx2-content/'   { Add 'cargo test -p findx2-content --lib -- --test-threads=1'; break }
    '^crates/findx2-mcp/'       { Add 'cargo test -p findx2-mcp --lib -- --test-threads=1'; break }
    '^crates/findx2-service/'   { Add 'cargo test -p findx2-service --bins -- --test-threads=1'; break }
    '^crates/findx2-windows/'   { Add 'cargo test -p findx2-windows -- --test-threads=1'; break }
    '^crates/findx2-cli/'       { Add 'cargo check -p findx2-cli --bins'; break }
    '^crates/findx2-gui'        { Add 'cargo check -p findx2-gui-native'; break }
    '^Cargo\.(toml|lock)$'      { Add 'cargo check --workspace'; break }
    '^(scripts|installer|release|CHANGELOG\.md)' { Add 'python scripts/check_release.py'; break }
  }
}

if ($cmds.Count -eq 0) {
  Write-Host "改动未命中任何范围映射，建议: cargo check --workspace" -ForegroundColor Yellow
  exit 0
}

$tmpOverride = $env:FINDX_TEST_TMP
if ($tmpOverride) {
  # 系统盘紧张时允许把测试临时目录放到其它卷；注意必须是真实路径（不要用指向其它卷的 junction，
  # 否则 Windows 测试按路径盘符推导卷根会与真实 FRN 所在卷不一致，OpenFileById 会 open_failed）。
  $env:TMP = $tmpOverride
  $env:TEMP = $tmpOverride
} else {
  $env:TMP = Join-Path $root 'target\tmp-tests'
  $env:TEMP = $env:TMP
}
New-Item -ItemType Directory -Force $env:TMP | Out-Null

$failed = @()
foreach ($c in $cmds) {
  Write-Host "==> $c" -ForegroundColor Cyan
  if ($Execute) {
    $exe, $rest = $c -split ' ', 2
    & $exe ($rest -split ' ')
    if ($LASTEXITCODE -ne 0) { $failed += $c }
  }
}
if ($failed.Count -gt 0) { Write-Host "失败: $($failed -join '; ')" -ForegroundColor Red; exit 1 }