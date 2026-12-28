# 部署 findx2-service：预置新文件 → 短暂停服 → 原子换名 → 起服务并等到「真正可查询」
#
# 需要管理员（服务目录在 Program Files 下）。用法：
#   Start-Process pwsh -Verb RunAs -ArgumentList '-NoProfile','-File',"$PSScriptRoot\deploy-service.ps1"
#
# 为什么要有这个脚本：手工复制在服务没完全停下时会静默失败（句柄未释放），
# 于是「日志说 copied、实际还是旧 exe」。这里停服务后强制等进程退出，再用
# SHA256 核对，失败就明确报错——别让旧二进制混过验收。
#
# 更新体验（2026-12-28 起）：大文件复制不再放在停服窗口里。
#   1) 服务还在跑时先把新 exe 复制到同名 `.next`（不受文件锁影响）；
#   2) 停服后只做两次同目录 rename（毫秒级）把 `.next` 换上去；
#   3) 起服务后按「真实查询能成功」判定就绪，而不是只看 SCM 的 Running
#      （实测服务在索引加载前就已经在监听管道，Running 不等于可用）。
#   4) 停服有界：默认 20s 优雅等待，超时才清理残留进程；全过程按 PHASE 打点，
#      外层安装器可以据此显示进度，不会出现「安装器卡住不动」。
#   5) 起不来或就绪超时自动回滚到 `.prev`，并把服务恢复到更新前的可用状态。
#
# 日志默认写到 ProgramData 而不是 $env:TEMP：提权进程的 TEMP 可能落在别的
# 账户目录，调用方看不到，曾因此排查了一轮「脚本跑了但没日志」。

param(
    [string]$Source = '',
    [string]$Target = 'C:\Program Files\FindX\findx2-service.exe',
    [string]$ServiceName = 'FindX2Search',
    [string]$PipeName = 'findx2',
    [string]$LogPath = 'C:\ProgramData\FindX\deploy.log',
    # 机器可读进度（供安装器/GUI 轮询显示阶段，避免「界面不动」）。
    [string]$ProgressPath = 'C:\ProgramData\FindX\deploy-progress.json',
    # 必须跟 service.exe 一起部署的同目录文件。曾经只换 service.exe：
    # 服务目录里的 pdf-worker.exe 还是旧版（缺 pdfium 绑定），于是 PDF 全部
    # 掉回会 panic 的纯 Rust 解析器，四万篇 PDF 静默失败，日志里只有 PANIC。
    [string[]]$ExtraFiles = @('pdf-worker.exe', 'pdfium.dll'),
    # 优雅停服的等待上限；超过就清理残留进程（USN 游标已落盘，重启会重放）。
    [int]$StopGraceSeconds = 20,
    # 起服务后等待「首次查询成功」的上限。
    [int]$ReadyTimeoutSeconds = 90,
    # 只换文件不等待就绪（CI 里用）。
    [switch]$SkipReadyWait,
    # 只做预置与校验，不动服务、不换名（自检/演练用）。
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'

function Log([string]$msg) {
    $line = "[{0}] {1}" -f (Get-Date -Format 'HH:mm:ss'), $msg
    Write-Host $line
    try { Add-Content -LiteralPath $LogPath -Value $line -ErrorAction Stop } catch { }
}

function LogPhase([string]$phase, [string]$detail = '') {
    Log ("PHASE={0}{1}" -f $phase, $(if ($detail) { " $detail" } else { '' }))
    # 机器可读进度：提权进程的窗口通常是隐藏的，外层安装器/GUI 只能靠这个文件
    # 显示「正在停服 / 正在切换 / 正在等待就绪」，避免用户看到界面长时间不动。
    try {
        $obj = [ordered]@{
            schema     = 1
            phase      = $phase
            detail     = $detail
            service    = $ServiceName
            state      = (Get-ServiceState)
            elapsed_ms = [int]$totalSw.Elapsed.TotalMilliseconds
            at         = (Get-Date -Format 'yyyy-MM-dd HH:mm:ss')
        }
        $obj | ConvertTo-Json -Compress | Set-Content -LiteralPath $ProgressPath -Encoding UTF8 -ErrorAction Stop
    } catch { }
}

function Get-ServiceState {
    $svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
    if (-not $svc) { return 'Missing' }
    return [string]$svc.Status
}

function Get-ServicePid {
    $c = Get-CimInstance Win32_Service -Filter ("Name='" + $ServiceName + "'") -ErrorAction SilentlyContinue
    if (-not $c) { return 0 }
    return [int]$c.ProcessId
}

# 真实可用性探针：只认「加载完成 + 元数据就绪 + 内容索引用」的状态回报。
# 不能只看管道能连上：X7 两段式启动期间管道已经在监听、还能用上一代快照应答，
# 此时 status.loading 仍为 true——按「能查询」判就绪会让安装器提前收工。
function Test-PipeQueryReady([int]$connectMs = 1500) {
    try {
        $pipe = New-Object System.IO.Pipes.NamedPipeClientStream('.', $PipeName, [System.IO.Pipes.PipeDirection]::InOut)
        try {
            $pipe.Connect($connectMs)
            $w = New-Object System.IO.StreamWriter($pipe)
            $w.AutoFlush = $true
            $w.WriteLine('{"type":"status"}')
            $r = New-Object System.IO.StreamReader($pipe)
            $task = $r.ReadLineAsync()
            $line = if ($task.Wait(3000)) { $task.Result } else { $null }
        } finally { $pipe.Dispose() }
        if (-not $line) { return $false }
        $o = $line | ConvertFrom-Json
        $names = @($o.PSObject.Properties.Name)
        if ($names -notcontains 'type' -or $o.type -ne 'status_result') { return $false }
        if ($names -contains 'loading' -and $o.loading -eq $true) { return $false }
        if ($names -contains 'metadata_ready' -and $o.metadata_ready -ne $true) { return $false }
        if ($names -contains 'content_state' -and $o.content_state -and $o.content_state -ne 'ready') { return $false }
        return $true
    } catch { return $false }
}

function Stop-TargetService {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $state = Get-ServiceState
    if ($state -eq 'Missing' -or $state -eq 'Stopped') { return 0 }
    LogPhase 'stopping' "state=$state"
    & sc.exe stop $ServiceName | Out-Null
    $lastReport = -1
    while ($sw.Elapsed.TotalSeconds -lt $StopGraceSeconds) {
        $st = Get-ServiceState
        if ($st -eq 'Stopped' -or $st -eq 'Missing') { break }
        $sec = [int][math]::Floor($sw.Elapsed.TotalSeconds)
        if ($sec -ne $lastReport) { LogPhase 'stopping' "t=${sec}s state=$st"; $lastReport = $sec }
        Start-Sleep -Milliseconds 200
    }
    $st = Get-ServiceState
    if ($st -eq 'Stopped' -or $st -eq 'Missing') {
        Log ("服务已优雅停止，耗时 {0:N1}s" -f $sw.Elapsed.TotalSeconds)
        return [int]$sw.Elapsed.TotalMilliseconds
    }
    Log ("服务 {0}s 未退出（当前 {1}），清理残留进程；USN 游标已落盘，重启会重放未提交增量" -f $StopGraceSeconds, $st)
    $pid2 = Get-ServicePid
    Get-Process -Name ([IO.Path]::GetFileNameWithoutExtension($Target)) -ErrorAction SilentlyContinue |
        ForEach-Object {
            Log "  结束残留进程 pid=$($_.Id)"
            try { $_.Kill(); $_.WaitForExit(8000) | Out-Null } catch { Log "  结束失败：$($_.Exception.Message)" }
        }
    $null = $pid2
    for ($i = 0; $i -lt 50; $i++) {
        if ((Get-ServiceState) -eq 'Stopped' -or (Get-ServiceState) -eq 'Missing') { break }
        Start-Sleep -Milliseconds 200
    }
    Log ("停服收尾完成，耗时 {0:N1}s state={1}" -f $sw.Elapsed.TotalSeconds, (Get-ServiceState))
    return [int]$sw.Elapsed.TotalMilliseconds
}

# 句柄没释放就换名会失败，重试几次。
function Move-WithRetry([string]$From, [string]$To, [int]$Attempts = 10) {
    for ($i = 1; $i -le $Attempts; $i++) {
        try {
            Move-Item -LiteralPath $From -Destination $To -Force -ErrorAction Stop
            return
        } catch {
            if ($i -eq $Attempts) { throw }
            Log "  换名重试 $i/$Attempts：$($_.Exception.Message)"
            Start-Sleep -Milliseconds 300
        }
    }
}

try {
    Set-Content -LiteralPath $LogPath -Value "== deploy $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss') ==" -ErrorAction Stop
} catch {
    $LogPath = 'C:\Windows\Temp\findx2-deploy.log'
    Set-Content -LiteralPath $LogPath -Value "== deploy $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss') =="
}

$totalSw = [Diagnostics.Stopwatch]::StartNew()
LogPhase 'start'
Log "身份=$([Security.Principal.WindowsIdentity]::GetCurrent().Name) 提权=$((New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator))"
Log "TEMP=$env:TEMP PSScriptRoot=$PSScriptRoot"

if (-not $Source) {
    $Source = Join-Path (Split-Path -Parent $PSScriptRoot) 'target\release\findx2-service.exe'
}
Log "源=$Source 存在=$(Test-Path -LiteralPath $Source)"
Log "目标=$Target 存在=$(Test-Path -LiteralPath $Target)"

if (-not (Test-Path -LiteralPath $Source)) {
    LogPhase 'failed' 'source-missing'
    Log "源文件不存在，退出"
    exit 1
}

$srcHash = (Get-FileHash -LiteralPath $Source -Algorithm SHA256).Hash
$dstHash = if (Test-Path -LiteralPath $Target) { (Get-FileHash -LiteralPath $Target -Algorithm SHA256).Hash } else { '' }
Log "源 sha256=$($srcHash.Substring(0,16))… 现网=$(if ($dstHash) { $dstHash.Substring(0,16) + '…' } else { '(无)' })"

# ── 阶段 1：服务还在跑的时候预置新文件，把复制挪出停机窗口 ────────────────
LogPhase 'staging'
$staged = "$Target.next"
Copy-Item -LiteralPath $Source -Destination $staged -Force
$stagedHash = (Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash
if ($stagedHash -ne $srcHash) {
    Log "预置文件校验失败：staged=$stagedHash src=$srcHash"
    Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
    exit 2
}
Log "预置完成：$staged sha256=$($stagedHash.Substring(0,16))…"

$srcDir = Split-Path -Parent $Source
$tgtDir = Split-Path -Parent $Target
$stagedExtras = @()
foreach ($name in $ExtraFiles) {
    $from = Join-Path $srcDir $name
    if (-not (Test-Path -LiteralPath $from)) { Log "跳过（源目录没有）：$name"; continue }
    $to = Join-Path $tgtDir $name
    $a = (Get-FileHash -LiteralPath $from -Algorithm SHA256).Hash
    $b = if (Test-Path -LiteralPath $to) { (Get-FileHash -LiteralPath $to -Algorithm SHA256).Hash } else { '' }
    if ($a -eq $b) { Log "配套文件 $name：未变，跳过"; continue }
    $st = "$to.next"
    Copy-Item -LiteralPath $from -Destination $st -Force
    if ((Get-FileHash -LiteralPath $st -Algorithm SHA256).Hash -ne $a) { Log "配套文件预置校验失败：$name"; exit 2 }
    $stagedExtras += [pscustomobject]@{ Name = $name; Staged = $st; Final = $to; Hash = $a }
    Log "配套文件 $name：已预置（旧 $(if ($b) { $b.Substring(0,12) + '…' } else { '(无)' })，新 $($a.Substring(0,12))…）"
}

# ── 阶段 2：停服 ────────────────────────────────────────────────────────────
$svcExisted = (Get-ServiceState) -ne 'Missing'
$wasRunning = (Get-ServiceState) -eq 'Running'

if ($DryRun) {
    LogPhase 'dry-run-ok'
    Log ("DRY_RUN_OK staged={0} src_sha256={1} service_state={2}" -f $staged, $srcHash, (Get-ServiceState))
    Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
    exit 0
}

$stopMs = Stop-TargetService

# ── 阶段 3：短窗口换名（毫秒级），失败自动复原 ──────────────────────────────
LogPhase 'swapping'
$swapSw = [Diagnostics.Stopwatch]::StartNew()
$prev = "$Target.prev"
$backupMade = $false
try {
    if (Test-Path -LiteralPath $Target) {
        if (Test-Path -LiteralPath $prev) { Remove-Item -LiteralPath $prev -Force -ErrorAction SilentlyContinue }
        Move-WithRetry $Target $prev
        $backupMade = $true
    }
    Move-WithRetry $staged $Target
    $newHash = (Get-FileHash -LiteralPath $Target -Algorithm SHA256).Hash
    if ($newHash -ne $srcHash) { throw "换名后哈希不一致：$newHash != $srcHash" }
    foreach ($e in $stagedExtras) {
        if (Test-Path -LiteralPath $e.Final) { Move-WithRetry $e.Final "$($e.Final).prev" }
        Move-WithRetry $e.Staged $e.Final
        if ((Get-FileHash -LiteralPath $e.Final -Algorithm SHA256).Hash -ne $e.Hash) { throw "配套文件换名后哈希不一致：$($e.Name)" }
        Log "配套文件 $($e.Name)：已更新"
    }
} catch {
    Log "换名失败：$($_.Exception.Message)"
    if ($backupMade -and -not (Test-Path -LiteralPath $Target)) {
        Log "  回滚 exe"
        try { Move-WithRetry $prev $Target } catch { Log "  回滚失败：$($_.Exception.Message)" }
    }
    if ($wasRunning -and -not (Get-Process -Name ([IO.Path]::GetFileNameWithoutExtension($Target)) -ErrorAction SilentlyContinue)) {
        try { Start-Service -Name $ServiceName } catch { Log "  恢复起服务失败：$($_.Exception.Message)" }
    }
    LogPhase 'failed' 'swap'
    exit 2
}
$swapMs = [int]$swapSw.Elapsed.TotalMilliseconds
$dstInfo = Get-Item -LiteralPath $Target
Log "已切换：size=$($dstInfo.Length) mtime=$($dstInfo.LastWriteTime) sha256=$((Get-FileHash -LiteralPath $Target -Algorithm SHA256).Hash) 换名耗时=${swapMs}ms"

# ── 阶段 4：起服务并等到真的能查询 ──────────────────────────────────────────
$readyMs = -1
if ($svcExisted -and $wasRunning) {
    LogPhase 'starting'
    $startSw = [Diagnostics.Stopwatch]::StartNew()
    Start-Service -Name $ServiceName
    if ($SkipReadyWait) {
        Log "已跳过就绪等待（-SkipReadyWait）"
    } else {
        while ($startSw.Elapsed.TotalSeconds -lt $ReadyTimeoutSeconds) {
            if (Test-PipeQueryReady) { $readyMs = [int]$startSw.Elapsed.TotalMilliseconds; break }
            $sec = [int][math]::Floor($startSw.Elapsed.TotalSeconds)
            if ($sec % 3 -eq 0 -and $sec -gt 0 -and $sec -ne $script:lastReadyReport) {
                LogPhase 'starting' "t=${sec}s state=$(Get-ServiceState)"
                $script:lastReadyReport = $sec
            }
            Start-Sleep -Milliseconds 300
        }
        if ($readyMs -ge 0) {
            Log "服务可用（首次查询成功），冷启动就绪耗时 ${readyMs}ms"
        } else {
            Log "就绪超时 ${ReadyTimeoutSeconds}s（state=$(Get-ServiceState)），回滚到更新前版本"
            LogPhase 'rollback'
            try {
                $null = Stop-TargetService
                if ($backupMade) {
                    if (Test-Path -LiteralPath $Target) { Remove-Item -LiteralPath $Target -Force }
                    Move-WithRetry $prev $Target
                }
                foreach ($e in $stagedExtras) {
                    $old = "$($e.Final).prev"
                    if (Test-Path -LiteralPath $old) {
                        Remove-Item -LiteralPath $e.Final -Force -ErrorAction SilentlyContinue
                        Move-WithRetry $old $e.Final
                    }
                }
                Start-Service -Name $ServiceName
                Log "已回滚到更新前版本，服务状态=$(Get-ServiceState)"
            } catch { Log "回滚失败：$($_.Exception.Message)" }
            LogPhase 'failed' 'not-ready'
            exit 4
        }
    }
} else {
    Log "服务未注册或更新前即处于停止状态，保持停止"
}

if ($backupMade -and (Test-Path -LiteralPath $prev)) {
    Log "旧版本保留在 $prev（可回退），下次部署会被覆盖"
}
$totalMs = [int]$totalSw.Elapsed.TotalMilliseconds
Log ("DEPLOY_OK total_ms={0} stop_ms={1} swap_ms={2} ready_ms={3}" -f $totalMs, $stopMs, $swapMs, $readyMs)
LogPhase 'done'
exit 0
