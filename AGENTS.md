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

## 可复用库（xdoc：独立仓库）

`xdoc-model` / `xdoc-gpui` / `findx2-pinyin` 已拆到独立仓库
**https://github.com/chaojimct/xdoc**；本仓库以 git tag `xdoc-v<libversion>` 依赖它们
（`Cargo.toml` 里 `git = "https://github.com/chaojimct/xdoc", tag = "xdoc-v0.2.0"`）。

- 发版、升级 gpui-kit、版本策略、失败处置：照 xdoc 仓库的 `docs/XDOC-RELEASE-RUNBOOK.md`（脚本 `scripts/check_xdoc_publish.py` / `scripts/publish-xdoc.ps1` 也在那边）。
- 改这三个库要去 xdoc 仓库改 → 发版/打 `xdoc-v*` tag → 回本仓库把依赖的 `tag` 升上去并更新 `Cargo.lock`。
- 本仓库不再包含这三个 crate 的源码与发布校验。

## 踩坑必读（动手前先翻）

- `docs/pitfalls/{index,search,content,release}.md`：每条「现象 → 根因 → 约定」，改索引/搜索/内容索引/发版前先对照；新坑直接追加。
- 机械护栏：`powershell -File scripts/check_repo.ps1`（分层方向 + 版本三处一致 + CHANGELOG）；按改动挑测试：`scripts/test-scope.ps1 -Execute`。