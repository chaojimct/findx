# check_repo.ps1 — 仓库级机械护栏（E2）
# 用法: powershell -ExecutionPolicy Bypass -File scripts/check_repo.ps1
# 只做「零假阳性、一跑就懂」的硬规则；发现失败以非零码退出。
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
$fail = @()
function Fail($msg) { $script:fail += $msg; Write-Host "[FAIL] $msg" -ForegroundColor Red }
function Pass($msg) { Write-Host "[ok]   $msg" -ForegroundColor Green }

# 1) 分层方向：findx2-core 不得依赖上层 crate（content/service/gui/windows/cli）
$coreToml = Get-Content 'crates/findx2-core/Cargo.toml' -Raw
$bad = [regex]::Matches($coreToml, 'findx2-(content|service|gui\w*|windows|cli|app)\b')
if ($bad.Count -gt 0) { Fail "findx2-core 依赖了上层 crate: $((($bad | ForEach-Object Value) | Select-Object -Unique) -join ', ')" } else { Pass "findx2-core 分层方向正确" }

# 2) 版本一致性：workspace Cargo.toml == installer/FindX.iss == release/<ver>.md
$ver = $null
if ((Get-Content 'Cargo.toml' -Raw) -match '(?ms)\[workspace\.package\].*?^version\s*=\s*"([^"]+)"') { $ver = $Matches[1] }
$iss = Get-Content 'installer/FindX.iss' -Raw
$issVer = $null
if ($iss -match '#define\s+MyAppVersion\s+"([^"]+)"') { $issVer = $Matches[1] }
if (-not $ver) { Fail "无法解析 workspace 版本" }
elseif ($issVer -ne $ver) { Fail "installer MyAppVersion=$issVer != Cargo.toml=$ver" }
elseif (-not (Test-Path "release/$ver.md")) { Fail "缺 release/$ver.md" }
else { Pass "版本三处一致: $ver" }

# 3) CHANGELOG 顶部包含当前版本
$cl = Get-Content 'CHANGELOG.md' -Raw -Encoding utf8
if ($ver -and $cl -notmatch [regex]::Escape($ver)) { Fail "CHANGELOG.md 未提及当前版本 $ver" } else { Pass "CHANGELOG.md 已含 $ver" }

# 4) 临时目录护栏：仓库根不得出现未忽略的 target\tmp-* 残留提示（仅警告）
if (Test-Path 'target') {
  $stale = Get-ChildItem 'target' -Directory -Filter 'tmp-*' -ErrorAction SilentlyContinue
  if ($stale) { Write-Host "[warn] target/ 下存在临时目录: $($stale.Name -join ', ')（收尾请删除）" -ForegroundColor Yellow }
}

if ($fail.Count -gt 0) { Write-Host "`n$($fail.Count) 项失败" -ForegroundColor Red; exit 1 }
Write-Host "`ncheck_repo: 全部通过" -ForegroundColor Green
exit 0