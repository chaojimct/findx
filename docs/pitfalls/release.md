# 发版与仓库护栏踩坑记录

## 改版本号后必须刷新 `Cargo.lock`

- 现象：改了 `Cargo.toml` 版本直接 commit，CI `cargo ... --locked` 失败。
- 约定：改完 workspace 版本先跑 `cargo check -p findx2-core` 刷新 `Cargo.lock`，再提交；若已提交就 `git commit --amend`、`git tag -f`、`git push -f origin main` 与 tag（2.7.19 实际处置）。

## 发布闸门要四处一致

- `python scripts/check_release.py --expected-version <ver> --require-ready` 要求：
  1. workspace `Cargo.toml`（+ `Cargo.lock`）版本 = `<ver>`；
  2. `installer/FindX.iss` 的 `#define MyAppVersion "<ver>"`；
  3. `release/<ver>.md` 存在（格式照 `release/2.7.20.md`：标题、发布日期、本版重点 / 验证 / 升级说明）；
  4. `CHANGELOG.md` 顶部有对应条目。
- 闸门不过不要打 tag；2.7.17 曾因 `FindX.iss` 没改导致失败后重打 tag。

## 本机测试临时目录与清理

- 默认 `%TEMP%` 对 `cargo test` 写入可能 PermissionDenied：把 `$env:TMP` / `$env:TEMP` 指到 `<repo>\target\tmp-tests`，用完删掉。
- 本机 `Remove-Item` / `remove_dir_all` 偶发 os error 145（DirectoryNotEmpty）：与代码改动无关，重跑或忽略该用例，但要在报告里如实说明。
- 不要杀正在运行的正式 `findx2-service.exe`；`scripts/deploy-service.ps1` 是既有未跟踪文件，`git add` 时别带上。

## CI 收口

- 发版后 `gh run list` / `gh run view <id> --json status,conclusion,jobs` 等 `CI` 与 `Build & Release` 都绿；macOS runner 偶发 cancelled，用 `gh run rerun <id> --failed`，不要立刻重推。
- 自动护栏：`powershell -File scripts/check_repo.ps1`（分层方向、版本一致性）；按改动范围跑测试用 `scripts/test-scope.ps1 -Execute`。