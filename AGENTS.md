# AGENTS.md — 仓库任务卫生约（2026-11-24 起执行）

C 盘曾被 `target/` 下几十个历史任务 staging 目录塞满（192GB，只剩 7.5GB）。
以后每个任务遵守：

1. **staging 目录 single-owner**：任务级 `CARGO_TARGET_DIR`、证据转储、大体积
   临时目录必须自命名可识别（如 `target/t<编号>-<事由>`），只能建在仓库
   `target/` 下或仓库外，禁止散落到盘根、`C:\Users\chaoj\AppData\Local\Temp`
   之外的地方（Temp 由系统管）。
2. **任务结束必清**：收尾时删掉自己建的 staging 目录（`Remove-Item -Recurse
   -Force`），只保留要进报告的 evidence（小体积，<500MB）。
3. **兜底**：收尾跑一次（仓库根）：
   `powershell -ExecutionPolicy Bypass -File scripts/clean-stale-target-dirs.ps1 -Force`
   无 `-Force` 只列候选不删；脚本自动保护 `target/debug|release|tmp` 和
   `git worktree list` 已注册的 worktree。
4. **红线**：不删生产数据（`C:\ProgramData\FindX`、系统服务）、不删他人已注册
   worktree、不删 `gui/`（未跟踪但有用，见 .gitignore 约定）。

## 可复用库发版（xdoc-model / xdoc-gpui / findx2-pinyin）

**发版、升级 gpui-kit、版本策略、失败处置，一律照**
`docs/XDOC-RELEASE-RUNBOOK.md` **执行**（AI 可直接按步骤做）。

## 踩坑必读（动手前先翻）

- `docs/pitfalls/{index,search,content,release}.md`：每条「现象 → 根因 → 约定」，改索引/搜索/内容索引/发版前先对照；新坑直接追加。
- 机械护栏：`powershell -File scripts/check_repo.ps1`（分层方向 + 版本三处一致 + CHANGELOG）；按改动挑测试：`scripts/test-scope.ps1 -Execute`。

必须记住的硬约束（校验器会拦）：

- 发布顺序：`findx2-pinyin → xdoc-model → xdoc-gpui`
- 三个库版本**显式 semver 且三者一致**，禁止 `version.workspace = true`
  （库版本独立于 App 版本）
- 内部依赖的 `version` 必须等于库版本，且同时写 `path`
- `xdoc-gpui` 的 `gpui-kit` 必须精确 pin，并与 `src/lib.rs::GPUI_KIT_VERSION` 一致
- 发布前跑：`python scripts/check_xdoc_publish.py` +
  `powershell -File scripts/publish-xdoc.ps1 -DryRun`
- 发布后再打 tag：`git tag xdoc-v<libversion>`