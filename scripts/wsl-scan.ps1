# 在 WSL 发行版内建库，并把索引交给 Windows 服务合并（显示为 \\wsl.localhost\<发行版>）。
#
# 前提：发行版里可执行静态 musl agent（本脚本会拷进去）。agent 由
#   cargo build --release --target x86_64-unknown-linux-musl -p findx2-wsl-agent
# 在 WSL 内构建，产物放到 dist\findx2-wsl-agent。
param(
  [string]$Distro = "",
  [string]$Root = "/",
  [string]$Agent = "",
  [switch]$RestartService
)
$ErrorActionPreference = 'Stop'
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$data = Join-Path $env:ProgramData 'FindX'
$wslDir = Join-Path $data 'wsl'
$null = New-Item -ItemType Directory -Force -Path $wslDir
if (-not $Agent) {
  $candidates = @(
    (Join-Path $repo 'dist\findx2-wsl-agent'),
    (Join-Path $env:ProgramFiles 'FindX\findx2-wsl-agent'),
    (Join-Path $wslDir 'findx2-wsl-agent')
  )
  $Agent = $candidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
}
if (-not (Test-Path $Agent)) {
  throw "找不到 agent：$Agent。请在 WSL 里用 cargo build --release --target x86_64-unknown-linux-musl -p findx2-wsl-agent 构建后拷到 dist\findx2-wsl-agent"
}
$stagedAgent = Join-Path $wslDir 'findx2-wsl-agent'
Copy-Item -LiteralPath $Agent -Destination $stagedAgent -Force

function To-WslPath([string]$p) {
  $full = [IO.Path]::GetFullPath($p)
  if ($full -notmatch '^([A-Za-z]):\\') { throw "只支持本地盘符路径: $p" }
  $drive = $Matches[1].ToLowerInvariant()
  $rest = $full.Substring(2).Replace('\', '/')
  "/mnt/$drive$rest"
}

$distros = if ($Distro) { @($Distro) } else {
  $out = & wsl.exe -l -q
  $text = if (($out -join "`n") -match "`0") {
    (($out -join '') -replace "`0", "`n") -split "`n"
  } else { $out }
  $text | ForEach-Object { $_.Trim() } | Where-Object { $_ }
}
if (-not $distros) { throw '没有检测到 WSL 发行版（wsl -l -q 为空）' }

$winAgent = To-WslPath $stagedAgent
foreach ($d in $distros) {
  $winOut = Join-Path $wslDir ("$d.index.bin")
  # 全量重建后事件历史作废：清掉旧 events，避免服务把旧事件重放到新索引上。
  Remove-Item -Force (Join-Path $wslDir "$d.events.jsonl") -ErrorAction SilentlyContinue
  $wslOut = To-WslPath $winOut
  Write-Host "==> 扫描 $d $Root"
  $cmd = "mkdir -p /root/.findx2 && cp '$winAgent' /root/.findx2/findx2-wsl-agent && chmod +x /root/.findx2/findx2-wsl-agent && /root/.findx2/findx2-wsl-agent scan --output '$wslOut' --root '$Root' --full-stat --threads 16"
  & wsl.exe -d $d -u root -e sh -c $cmd
  if ($LASTEXITCODE -ne 0) { throw "发行版 $d 扫描失败（exit $LASTEXITCODE）" }
}
# 常驻增量：systemd 服务随发行版启动，应用/GUI 重启不再重新注册 inotify。
$unitTemplate = @"
[Unit]
Description=FindX WSL incremental watch (__DISTRO__)
After=local-fs.target

[Service]
Type=simple
ExecStartPre=/bin/sh -c 'mkdir -p /root/.findx2 && cp /mnt/c/ProgramData/FindX/wsl/findx2-wsl-agent /root/.findx2/findx2-wsl-agent.new && chmod +x /root/.findx2/findx2-wsl-agent.new && mv -f /root/.findx2/findx2-wsl-agent.new /root/.findx2/findx2-wsl-agent'
ExecStart=/root/.findx2/findx2-wsl-agent watch --output /mnt/c/ProgramData/FindX/wsl/__DISTRO__.events.jsonl
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
"@
foreach ($d in $distros) {
  $unit = $unitTemplate.Replace('__DISTRO__', $d)
  $unitWin = Join-Path $wslDir ("findx2-wsl-watch-$d.service")
  Set-Content -LiteralPath $unitWin -Value $unit -Encoding utf8
  $wslUnit = To-WslPath $unitWin
  & wsl.exe -d $d -u root -e sh -c "install -m644 '$wslUnit' /etc/systemd/system/findx2-wsl-watch.service && systemctl daemon-reload && systemctl enable --now findx2-wsl-watch.service" 2>&1 | Out-Null
}
if ($RestartService) {
  Restart-Service FindX2Search -Force
  Write-Host '服务已重启，索引已合并。'
} else {
  Write-Host '完成。重启 FindX 服务后生效（服务启动时合并 wsl\*.index.bin）。'
}