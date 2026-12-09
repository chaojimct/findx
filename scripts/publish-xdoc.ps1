# 按依赖顺序发布可复用库到 crates.io。
#
#   powershell -ExecutionPolicy Bypass -File scripts/publish-xdoc.ps1 -DryRun     # 只演练，不真发
#   powershell -ExecutionPolicy Bypass -File scripts/publish-xdoc.ps1            # 真发
#
# 发布顺序（硬性）：findx2-pinyin -> xdoc-model -> xdoc-gpui
#   xdoc-model 依赖 findx2-pinyin，xdoc-gpui 依赖 xdoc-model；
#   crates.io 只按 version 解析，所以被依赖方必须**先**存在。
#
# 前置：
#   1. `cargo login <token>`（或设置 CARGO_REGISTRY_TOKEN）
#   2. 工作区干净（用 -AllowDirty 可跳过，但不建议）
#   3. `python scripts/check_xdoc_publish.py` 通过（本脚本会自动跑）
#   4. 版本已 bump：workspace Cargo.toml 的 [workspace.package].version
param(
    [switch]$DryRun,
    [switch]$AllowDirty
)

# cargo 把进度写到 stderr；Stop 会把它当异常，所以用 Continue + 显式 $LASTEXITCODE 检查
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$order = @('findx2-pinyin', 'xdoc-model', 'xdoc-gpui')

# crates.io 发布后索引约需 30~90 秒才对新请求可见；不等就会在下一个 crate 上
# 报 `no matching package named ...`。真发模式必须逐个等。
function Wait-CrateIndex([string]$name, [string]$version, [int]$timeoutSec = 180) {
    $uri = "https://crates.io/api/v1/crates/$name/$version"
    $deadline = (Get-Date).AddSeconds($timeoutSec)
    while ((Get-Date) -lt $deadline) {
        try {
            $r = Invoke-WebRequest -Uri $uri -UseBasicParsing -TimeoutSec 15 `
                -Headers @{ 'User-Agent' = 'findx-publish-script' }
            if ($r.StatusCode -eq 200) {
                Write-Host "   索引已可见: $name $version" -ForegroundColor Green
                return $true
            }
        } catch { Start-Sleep -Seconds 5; continue }
        Start-Sleep -Seconds 5
    }
    Write-Host "   [warn] 等待 $name $version 索引超时（${timeoutSec}s），后续 crate 可能报依赖解析失败" -ForegroundColor Yellow
    return $false
}

Write-Host '== 1/3 发布前校验 ==' -ForegroundColor Cyan
python scripts/check_xdoc_publish.py
if ($LASTEXITCODE -ne 0) { throw '发布前校验未通过，已中止' }

if (-not $AllowDirty) {
    $dirty = git status --porcelain
    if ($dirty) { throw "工作区不干净，先提交再发布（或加 -AllowDirty）：`n$dirty" }
}

# 库版本独立于 App：取 xdoc-gpui 的显式 version（三个库必须一致，由校验脚本保证）
$version = (Select-String -Path 'crates/xdoc-gpui/Cargo.toml' -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$appVersion = (Select-String -Path 'Cargo.toml' -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
Write-Host "== 2/3 库版本 $version（App $appVersion），顺序 $($order -join ' -> ') ==" -ForegroundColor Cyan
if ($DryRun) { Write-Host '   [DryRun] 只演练，不会真发' -ForegroundColor Yellow }

foreach ($crate in $order) {
    Write-Host "`n== $crate ==" -ForegroundColor Cyan
    # 注意：不做 `cargo package --list` 前置——它同样要解析依赖版本，
    # 依赖未发布时必然失败（和 publish 一样）。清单字段由 check_xdoc_publish.py 静态把关。

    $args = @('publish', '-p', $crate, '--locked')
    if ($DryRun) { $args += '--dry-run' }
    $out = & cargo @args 2>&1
    $out | ForEach-Object { "   $_" }
    if ($LASTEXITCODE -ne 0) {
        $text = ($out | Out-String)
        $internal = @('findx2-pinyin', 'xdoc-model', 'xdoc-gpui')
        $missing = $internal | Where-Object { $text -match "no matching package named ``$_`` found" }
        if ($DryRun -and $missing) {
            # 演练时依赖还没真发出来是**预期**的：crates.io 只按 version 解析。
            # 不当作失败，但要明确告诉人"这个 crate 的 dry-run 被跳过"。
            Write-Host "   [DryRun] 跳过：依赖 $($missing -join ', ') 尚未发布到 crates.io（真发时按顺序即可）" -ForegroundColor Yellow
            continue
        }
        # 按 crates.io 的常见拒绝原因给可操作提示（否则只会看到"失败"）
        $hint = ''
        if ($text -match 'verified email address is required') {
            $hint = "  原因：邮箱未验证 —— crates.io 要求先验证邮箱才能发布。处理：打开 https://crates.io/settings/profile 设置并验证邮箱（点邮件里的链接），页面显示 verified 后重跑本脚本。"
        } elseif ($text -match 'cannot update the lock file') {
            $hint = "  原因：Cargo.lock 与 manifest 版本不一致（bump 库版本后忘了更新锁）。处理：cargo update -p xdoc-gpui -p xdoc-model -p findx2-pinyin，提交 Cargo.lock 后重跑。"
        } elseif ($text -match 'no matching package named') {
            $hint = "  原因：依赖方还没发到 crates.io（索引延迟或顺序错）。真发模式脚本已内置等待，稍后重跑即可。"
        } elseif ($text -match '403|Forbidden|does not have permission') {
            $hint = "  原因：token 权限不足。scope 需含 publish-new（首次发布）+ publish-update，且覆盖这三个 crate。"
        }
        throw "${crate}: cargo publish 失败。`n$hint`n（完整输出见上方）"
    }
    if (-not $DryRun) {
        Wait-CrateIndex -name $crate -version $version | Out-Null
    }
}

Write-Host "`n== 3/3 完成 ==" -ForegroundColor Green
if ($DryRun) {
    Write-Host '   演练通过；去掉 -DryRun 即真发（每个 crate 发布后 crates.io 索引约需 30 秒才可见）' -ForegroundColor Yellow
} else {
    Write-Host "   已发布 $version。别忘了：" -ForegroundColor Green
    Write-Host '   - 更新 xdoc-gpui README 的兼容矩阵（使用方/版本列）'
    Write-Host ''   - git tag xdoc-v$version 并推送''
    Write-Host '   - 通知另一个 FindX 同步版本（gpui-kit pin 必须一致）'
}
