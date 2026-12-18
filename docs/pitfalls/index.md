# 索引构建 / 加载踩坑记录

每条格式：**现象 → 根因 → 约定**。新踩的坑直接往对应文件末尾追加，别只留在 commit message 里。

## 首建不要再「先写 v5 单文件，再转 v7」

- 现象：新用户首次建索引要写完一遍 v5 `index.bin`，再整库读回来转写 v7 目录，写放大一倍，首开慢一大截。
- 根因：`full_index_build.rs` 历史流程先 `save_index_bin` 再 `v6_save_full`。
- 约定（2.7.17 起）：首建直写 v7 —— 建 trigram 边车挂到 store 后直接 `v6_save_full`；`needs_initial_build` 必须同时识别 v7 manifest，否则会误判成「没建过」重复首建。

## 首建策略排除串行是最大热点

- 现象：4.7M 条目首建 135 s，其中 `mark_excluded_entries_for_scope` 占 ~80 s（61%）。
- 根因：条目 × 每条策略规则串行匹配，且 `.gitignore` 候选发现也在主循环里逐个 `read_dir`。
- 约定（2.7.19 起）：匹配阶段 rayon 并行只读求「是否命中/命中哪条规则」，位图落位保持串行或有序合并；`.gitignore` 候选发现同样并行。改完 100.7 s @4.79M 条（`docs/perf-firstrun-uac-2026-12-17.json`）。动这一块必须重跑管理员 UAC 首建 A/B，本机噪音大，看总耗时也看 `mark_excluded` 段耗时。

## 首建元数据口径：`$MFT` extent 直读优先，回填只是老库升级路径

- 现象：文档里「回填」二字容易让人以为首建先空着 size/mtime 再补。
- 根因：历史三遍流程在 v7 后已收敛；新库首建直接读 `$MFT`（v7 卷扫描）拿全量条目、父子关系、size/allocated/时间，`metadata_ready` / `allocated_ready` 一次到位。
- 约定：只有**老库升级**（`allocated_ready=false` 的 v5/v6 老库）才触发「只补 `allocated`、不动 size/mtime」的卷扫描；不要把「无 `$MFT` 权限时 ENUM 同步回退」写成常态。改动此逻辑同步更新 README 与 `docs/perf-baseline-*.md`。

## v7 冷加载可以并行，但段顺序依赖别乱

- 现象：冷加载 6 个段串行读，SSD 上约 1.5–1.6 s。
- 约定（2.7.18 起）：`persist_v6.rs::load_from_dir` 用 `thread::scope` 并行 `read_section_in`；单段校验失败仍要整体报错走旧路径，不能半加载。

## 修改 `names_buf` 的写入点前先看一致性

- `names_buf` 是共享字节池：`append_name`（tail 恒为 true）、checkpoint 回滚 `truncate(ck.names_len)`、多卷 merge `drain` 重拼、persist v6/v5 加载四处会动它。
- 任何基于 `names_buf` 的缓存结构（如唯一名字位图）必须随这四处同步失效/重建，否则搜索会**漏命中**。宁可退回全表扫描，不可带不一致缓存上线。

## 首建实测用管理员 UAC + 独立输出目录

- 命令：`Start-Process pwsh -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File',<ps1>`，内部跑 `findx2 first-run-bench --output <独立目录>\index.bin --volume C:`。
- 不要输出到正式 `C:\ProgramData\FindX`；测得完删掉独立目录（每个 v7 目录 ~500 MB）。