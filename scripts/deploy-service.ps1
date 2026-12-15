# 部署 findx2-service：停服务 → 覆盖 exe → 校验哈希 → 起服务
#
# 需要管理员（服务目录在 Program Files 下）。用法：
#   Start-Process pwsh -Verb RunAs -ArgumentList '-NoProfile','-File',"$PSScriptRoot\deploy-service.ps1"
#
# 为什么要有这个脚本：手工复制在服务没完全停下时会静默失败（句柄未释放），
# 于是「日志说 copied、实际还是旧 exe」。这里停服务后强制等进程退出，再用
# SHA256 核对，失败就明确报错——别让旧二进制混过验收。

param(
    [string]$Source = '',
    [string]$Target = 'C:\Program Files\FindX\findx2-service.exe',
    [string]$ServiceName = 'FindX2Search',
    [string]$LogPath = "$env:TEMP\findx2-deploy.log"
)

$ErrorActionPreference = 'Stop'
if (-not $Source) {
    $Source = Join-Path (Split-Path -Parent $PSScriptRoot) 'target\release\findx2-service.exe'
}

function Log([string]$msg) {
    $line = "[{0}] {1}" -f (Get-Date -Format 'HH:mm:ss'), $msg
    Write-Host $line
    Add-Content -LiteralPath $LogPath -Value $line
}

Set-Content -LiteralPath $LogPath -Value "== deploy $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss') =="

if (-not (Test-Path -LiteralPath $Source)) {
    Log "源文件不存在：$Source"
    exit 1
}

$svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if ($svc) {
    if ($svc.Status -ne 'Stopped') {
        Log "停止服务 $ServiceName（当前 $($svc.Status)）"
        Stop-Service -Name $ServiceName -Force
        $svc.WaitForStatus('Stopped', '00:02:00')
    }
    # 句柄没释放就复制会失败或被跳过，先把残留进程收干净。
    Get-Process -Name ([IO.Path]::GetFileNameWithoutExtension($Target)) -ErrorAction SilentlyContinue |
        ForEach-Object {
            Log "结束残留进程 pid=$($_.Id)"
            try { $_.Kill(); $_.WaitForExit(10000) } catch { Log "结束失败：$_" }
        }
    Start-Sleep -Seconds 2
}

Copy-Item -LiteralPath $Source -Destination $Target -Force
$srcHash = (Get-FileHash -LiteralPath $Source -Algorithm SHA256).Hash
$dstHash = (Get-FileHash -LiteralPath $Target -Algorithm SHA256).Hash
$dstInfo = Get-Item -LiteralPath $Target
if ($srcHash -ne $dstHash) {
    Log "校验失败：src=$srcHash dst=$dstHash"
    exit 2
}
Log "已覆盖：size=$($dstInfo.Length) mtime=$($dstInfo.LastWriteTime) sha256=$dstHash"

if ($svc) {
    Start-Service -Name $ServiceName
    Start-Sleep -Seconds 3
    Log "服务状态：$((Get-Service -Name $ServiceName).Status)"
}
Log "完成"