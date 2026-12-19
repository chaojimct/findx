# W12 基准常驻：在给定索引上跑 bench-search / bench-load / bench-content，
# 合并输出为 docs/perf-baseline-<yyyy-MM-dd>.md（release notes 引用）。
# 用法: pwsh -File scripts/bench-all.ps1 -Exe target/release/findx2.exe -Index D:/tmp/index.bin
param(
  [Parameter(Mandatory)][string]$Exe,
  [Parameter(Mandatory)][string]$Index,
  [string]$Output,
  [int]$Runs = 5
)
$ErrorActionPreference = 'Stop'
if (-not (Test-Path -LiteralPath $Exe)) { throw "findx2 可执行文件不存在: $Exe" }
if (-not (Test-Path -LiteralPath $Index)) { throw "索引不存在: $Index" }
if (-not $Output) { $Output = "docs/perf-baseline-$(Get-Date -Format 'yyyy-MM-dd').md" }
function Run-Json($argsList) {
  $raw = & $Exe @argsList 2>$null | Out-String
  if ($LASTEXITCODE -ne 0) { throw "命令失败: $Exe $($argsList -join ' ')" }
  try { return ($raw | ConvertFrom-Json -Depth 20) } catch { throw "输出不是合法 JSON: $($raw.Substring(0, [Math]::Min(200, $raw.Length)))" }
}
$search = Run-Json @('bench-search', '--index', $Index, '--runs', "$Runs")
$load = Run-Json @('bench-load', '--index', $Index, '--runs', "$($Runs - 2)")
$content = Run-Json @('bench-content', '--index', $Index)
$now = Get-Date -Format 'yyyy-MM-dd HH:mm:ss zzz'
$sb = New-Object System.Text.StringBuilder
[void]$sb.AppendLine("# FindX 性能基线（$now）")
[void]$sb.AppendLine('')
[void]$sb.AppendLine("- 索引：``$Index``")
[void]$sb.AppendLine("- 可执行文件：``$Exe``")
[void]$sb.AppendLine("- 命令：``bench-search --runs $Runs`` / ``bench-load --runs $($Runs - 2)`` / ``bench-content``")
[void]$sb.AppendLine('')
[void]$sb.AppendLine('## 名字搜索（bench-search）')
[void]$sb.AppendLine('')
[void]$sb.AppendLine('```json')
[void]$sb.AppendLine(($search | ConvertTo-Json -Depth 20))
[void]$sb.AppendLine('```')
[void]$sb.AppendLine('')
[void]$sb.AppendLine('## 索引加载（bench-load）')
[void]$sb.AppendLine('')
[void]$sb.AppendLine('```json')
[void]$sb.AppendLine(($load | ConvertTo-Json -Depth 20))
[void]$sb.AppendLine('```')
[void]$sb.AppendLine('')
[void]$sb.AppendLine('## 内容索引（bench-content）')
[void]$sb.AppendLine('')
[void]$sb.AppendLine('```json')
[void]$sb.AppendLine(($content | ConvertTo-Json -Depth 20))
[void]$sb.AppendLine('```')
$dir = Split-Path -Parent $Output
if ($dir -and -not (Test-Path $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }
[System.IO.File]::WriteAllText((Join-Path (Get-Location) $Output), $sb.ToString(), [System.Text.UTF8Encoding]::new($false))
Write-Host "已写入性能基线: $Output"