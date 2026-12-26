# 部署 findx2-service：停服务 → 覆盖 exe → 校验哈希 → 起服务
#
# 需要管理员（服务目录在 Program Files 下）。用法：
#   Start-Process pwsh -Verb RunAs -ArgumentList '-NoProfile','-File',"$PSScriptRoot\deploy-service.ps1"
#
# 为什么要有这个脚本：手工复制在服务没完全停下时会静默失败（句柄未释放），
# 于是「日志说 copied、实际还是旧 exe」。这里停服务后强制等进程退出，再用
# SHA256 核对，失败就明确报错——别让旧二进制混过验收。
#
# 日志默认写到 ProgramData 而不是 $env:TEMP：提权进程的 TEMP 可能落在别的
# 账户目录，调用方看不到，曾因此排查了一轮「脚本跑了但没日志」。

param(
    [string]$Source = '',
    [string]$Target = 'C:\Program Files\FindX\findx2-service.exe',
    [string]$ServiceName = 'FindX2Search',
    [string]$LogPath = 'C:\ProgramData\FindX\deploy.log',
    # 必须跟 service.exe 一起部署的同目录文件。曾经只换 service.exe：
    # 服务目录里的 pdf-worker.exe 还是旧版（缺 pdfium 绑定），于是 PDF 全部
    # 掉回会 panic 的纯 Rust 解析器，四万篇 PDF 静默失败，日志里只有 PANIC。
    [string[]]$ExtraFiles = @('pdf-worker.exe', 'pdfium.dll')
)

$ErrorActionPreference = 'Stop'

function Log([string]$msg) {
    $line = "[{0}] {1}" -f (Get-Date -Format 'HH:mm:ss'), $msg
    Write-Host $line
    try { Add-Content -LiteralPath $LogPath -Value $line -ErrorAction Stop } catch { }
}

try {
    Set-Content -LiteralPath $LogPath -Value "== deploy $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss') ==" -ErrorAction Stop
} catch {
    $LogPath = 'C:\Windows\Temp\findx2-deploy.log'
    Set-Content -LiteralPath $LogPath -Value "== deploy $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss') =="
}

Log "身份=$([Security.Principal.WindowsIdentity]::GetCurrent().Name) 提权=$((New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator))"
Log "TEMP=$env:TEMP PSScriptRoot=$PSScriptRoot"

if (-not $Source) {
    $Source = Join-Path (Split-Path -Parent $PSScriptRoot) 'target\release\findx2-service.exe'
}
Log "源=$Source 存在=$(Test-Path -LiteralPath $Source)"
Log "目标=$Target 存在=$(Test-Path -LiteralPath $Target)"

if (-not (Test-Path -LiteralPath $Source)) {
    Log "源文件不存在，退出"
    exit 1
}

try {
    $svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
    if ($svc) {
        if ($svc.Status -ne 'Stopped') {
            Log "停止服务 $ServiceName（当前 $($svc.Status)）"
            # 用 sc.exe 发停止请求后限时轮询：Stop-Service 会一直等到 worker 退出，
            # 而旧 worker 曾卡在 “waiting for watch workers” 让部署无限挂起。
            & sc.exe stop $ServiceName | Out-Null
            $deadline = (Get-Date).AddSeconds(20)
            while ((Get-Date) -lt $deadline) {
                $st = (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue).Status
                if ($st -eq 'Stopped' -or -not $st) { break }
                Start-Sleep -Milliseconds 500
            }
            $st = (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue).Status
            if ($st -eq 'Stopped' -or -not $st) { Log "服务已停止" }
            else { Log "服务 20s 未退出（当前 $st），强制结束残留进程" }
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

    # 同目录配套文件（worker / pdfium.dll）一并同步，逐个核对哈希。
    $srcDir = Split-Path -Parent $Source
    foreach ($name in $ExtraFiles) {
        $from = Join-Path $srcDir $name
        $to = Join-Path (Split-Path -Parent $Target) $name
        if (-not (Test-Path -LiteralPath $from)) {
            Log "跳过（源目录没有）：$name"
            continue
        }
        $old = if (Test-Path -LiteralPath $to) { (Get-FileHash -LiteralPath $to -Algorithm SHA256).Hash } else { '(无)' }
        Copy-Item -LiteralPath $from -Destination $to -Force
        $a = (Get-FileHash -LiteralPath $from -Algorithm SHA256).Hash
        $b = (Get-FileHash -LiteralPath $to -Algorithm SHA256).Hash
        if ($a -ne $b) {
            Log "配套文件校验失败：$name src=$a dst=$b"
            exit 2
        }
        $changed = if ($old -eq $a) { '未变' } else { "已更新（旧 $($old.Substring(0,[Math]::Min(12,$old.Length)))…）" }
        Log "配套文件 $name：$changed sha256=$a"
    }

    if ($svc) {
        Start-Service -Name $ServiceName
        Start-Sleep -Seconds 3
        Log "服务状态：$((Get-Service -Name $ServiceName).Status)"
    }
    Log "完成"
} catch {
    Log "失败：$($_.Exception.Message) @ $($_.InvocationInfo.ScriptLineNumber)"
    exit 3
}