# E4 离屏截图回归：100/125/150/175% 四档独立 FINDX_PROFILE 隔离启动 GUI，
# 用 FindX_SCREENSHOT_DIR 让其跳过引导并定时退出；Win32 PrintWindow 抓主窗口图，
# 与 docs/screenshots-baseline 的感知哈希（16x16 灰度均值哈希，256 bit）对比，汉明距离超阈值失败。
# 用法:
#   pwsh -File scripts/screenshot-regression.ps1 -Exe path\to\findx2-gui-native.exe -UpdateBaseline
#   pwsh -File scripts/screenshot-regression.ps1 -Exe path\to\findx2-gui-native.exe
param(
  [Parameter(Mandatory)][string]$Exe,
  [string]$OutDir = 'artifacts/screenshots',
  [string]$BaselineDir = 'docs/screenshots-baseline',
  [int[]]$Scales = @(100, 125, 150, 175),
  [double]$Threshold = 0.08,
  [int]$WaitSeconds = 8,
  [switch]$UpdateBaseline
)
$ErrorActionPreference = 'Stop'
if (-not (Test-Path -LiteralPath $Exe)) { throw "GUI 可执行文件不存在: $Exe" }
$Exe = (Resolve-Path -LiteralPath $Exe).Path
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
New-Item -ItemType Directory -Force -Path $BaselineDir | Out-Null

if (-not ('FindXWinShot' -as [type])) {
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class FindXWinShot {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT r);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hWnd, IntPtr hdc, uint flags);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int cmd);
}
'@
}
Add-Type -AssemblyName System.Drawing

function Get-PixelHash($bmp) {
  $w = 16; $h = 16
  $small = New-Object System.Drawing.Bitmap $w, $h
  $g = [System.Drawing.Graphics]::FromImage($small)
  $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBilinear
  $g.DrawImage($bmp, 0, 0, $w, $h)
  $g.Dispose()
  $vals = @()
  for ($y = 0; $y -lt $h; $y++) { for ($x = 0; $x -lt $w; $x++) {
    $c = $small.GetPixel($x, $y)
    $vals += (0.299 * $c.R + 0.587 * $c.G + 0.114 * $c.B)
  } }
  $small.Dispose()
  $avg = ($vals | Measure-Object -Average).Average
  $bytes = New-Object byte[] 32
  for ($i = 0; $i -lt 256; $i++) { if ($vals[$i] -gt $avg) { $bytes[[int][math]::Floor($i / 8)] = $bytes[[int][math]::Floor($i / 8)] -bor (1 -shl ($i % 8)) } }
  return [Convert]::ToHexString($bytes)
}
function Get-Hamming([string]$a, [string]$b) {
  $ba = [Convert]::FromHexString($a); $bb = [Convert]::FromHexString($b)
  $d = 0
  for ($i = 0; $i -lt [Math]::Min($ba.Length, $bb.Length); $i++) { $x = $ba[$i] -bxor $bb[$i]; while ($x -ne 0) { $d += ($x -band 1); $x = $x -shr 1 } }
  return $d
}

$failed = 0
foreach ($scale in $Scales) {
  $profile = Join-Path ([System.IO.Path]::GetTempPath()) ("findx-shot-profile-$scale-" + [guid]::NewGuid().ToString('N'))
  $shotDir = Join-Path ([System.IO.Path]::GetTempPath()) ("findx-shot-dir-$scale-" + [guid]::NewGuid().ToString('N'))
  New-Item -ItemType Directory -Force -Path $profile, $shotDir | Out-Null
  $psi = New-Object System.Diagnostics.ProcessStartInfo
  $psi.FileName = $Exe
  $psi.Arguments = "--mock --pipe findx-shot-$scale-$PID"
  $psi.UseShellExecute = $false
  $psi.EnvironmentVariables['FINDX_PROFILE'] = $profile
  $psi.EnvironmentVariables['FINDX_SCREENSHOT_DIR'] = $shotDir
  $psi.EnvironmentVariables['FINDX_SCREENSHOT_SCALE'] = "$scale"
  $psi.EnvironmentVariables['FINDX_SCREENSHOT_EXIT_SECS'] = "$([Math]::Max(15, $WaitSeconds + 8))"
  $psi.EnvironmentVariables['FINDX_NATIVE_SKIP_ONBOARDING'] = '1'
  $proc = [System.Diagnostics.Process]::Start($psi)
  try {
    $hwnd = [IntPtr]::Zero
    for ($i = 0; $i -lt 60; $i++) {
      Start-Sleep -Milliseconds 250
      $proc.Refresh()
      if ($proc.HasExited) { break }
      if ($proc.MainWindowHandle -ne [IntPtr]::Zero) { $hwnd = $proc.MainWindowHandle; if ($i -ge [Math]::Floor($WaitSeconds * 4)) { break } }
    }
    Start-Sleep -Seconds $WaitSeconds
    if ($hwnd -eq [IntPtr]::Zero) { throw "未找到 GUI 主窗口 (scale=$scale)" }
    [void][FindXWinShot]::ShowWindow($hwnd, 9)
    [void][FindXWinShot]::SetForegroundWindow($hwnd)
    Start-Sleep -Milliseconds 400
    $r = New-Object FindXWinShot+RECT
    [void][FindXWinShot]::GetWindowRect($hwnd, [ref]$r)
    $w = [Math]::Max(1, $r.Right - $r.Left); $h = [Math]::Max(1, $r.Bottom - $r.Top)
    $bmp = New-Object System.Drawing.Bitmap $w, $h
    $gfx = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $gfx.GetHdc()
    $ok = [FindXWinShot]::PrintWindow($hwnd, $hdc, 2)
    $gfx.ReleaseHdc($hdc); $gfx.Dispose()
    if (-not $ok) { $gfx = [System.Drawing.Graphics]::FromImage($bmp); $gfx.CopyFromScreen($r.Left, $r.Top, 0, 0, (New-Object System.Drawing.Size $w, $h)); $gfx.Dispose() }
    $outPng = Join-Path $OutDir "scale-$scale.png"
    $bmp.Save($outPng, [System.Drawing.Imaging.ImageFormat]::Png)
    $hash = Get-PixelHash $bmp
    $bmp.Dispose()
    [System.IO.File]::WriteAllText((Join-Path $OutDir "scale-$scale.hash.txt"), "$hash`n")
    $basePng = Join-Path $BaselineDir "scale-$scale.png"
    if ($UpdateBaseline -or -not (Test-Path -LiteralPath $basePng)) {
      Copy-Item -LiteralPath $outPng -Destination $basePng -Force
      [System.IO.File]::WriteAllText((Join-Path $BaselineDir "scale-$scale.hash.txt"), "$hash`n")
      Write-Host "[shots] scale=$scale 基线已写入 $basePng ($hash)"
    } else {
      $baseHash = [System.IO.File]::ReadAllText((Join-Path $BaselineDir "scale-$scale.hash.txt")).Trim()
      $dist = Get-Hamming $hash $baseHash
      $ratio = $dist / 256.0
      Write-Host "[shots] scale=$scale hamming=$dist/256 ($([Math]::Round($ratio * 100, 2))%) threshold=$([Math]::Round($Threshold * 100, 2))%"
      if ($ratio -gt $Threshold) { Write-Host "[shots][FAIL] scale=$scale 感知哈希差异超阈值" -ForegroundColor Red; $failed++ }
    }
  } catch {
    Write-Host "[shots][FAIL] scale=$scale : $($_.Exception.Message)" -ForegroundColor Red
    $failed++
  } finally {
    try { if (-not $proc.HasExited) { $proc.Kill() } } catch {}
    Remove-Item -LiteralPath $profile, $shotDir -Recurse -Force -ErrorAction SilentlyContinue
  }
}
if ($failed -gt 0) { Write-Host "[shots] 失败 $failed 档" -ForegroundColor Red; exit 1 }
Write-Host '[shots] 四档截图回归通过'