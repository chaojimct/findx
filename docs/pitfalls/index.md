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
## v8 布局：`allocated` 独立列 + C 盘空间（MACT-HOME）

- 现象（2026-12-18）：MACT-HOME 的 C 盘长期只剩 0.1–3 GB；`cargo check --workspace --all-targets` 往默认 `target/` 写 1 GB 后，连 PowerShell 命令通道都因「磁盘空间不足」失败（`system_error=28/112`）；test 报 `StorageFull`。
- 约定：在这台机器上跑 cargo 一律 `$env:CARGO_TARGET_DIR='D:\cargo-target\findx-main'`（D 盘 400+ GB 空闲）。真的要清 C 盘时只清 `target\tmp-tests`、`$env:LOCALAPPDATA\Temp` 下可再生的缓存与构建产物；不要动 `C:\ProgramData\FindX` 生产数据。
- v8 数据约定：`FileEntry` 32B（`#[repr(C)]`，同 v5 布局），`allocated` 在 `IndexStore.allocated: AllocCol`；落盘 `entries.dat`（32B/条）+ `allocated.dat`（8B/条，加载后 mmap 按需缺页）。`Mutation` / WAL 帧格式不变：`Mutation::Meta` 仍携带 allocated，`PatchEntry/Repath*` 不改 allocated.dat 槽位（语义与旧版保留原值一致）。
- 改 `allocated` 必须同步的地方：`IndexStore` 构造点（~20 处，全部要带 `allocated`）、`replay_mutation` 的 PushFile/PushDir（要 `allocated.push(0)`）、checkpoint/rollback（`SlotSnap.allocated` + `truncate`）、`merge_stores`（列拼接）、`persist_v6::parse_entries`/`load_from_dir`、`persist_tx::save_full_generation`/`commit_delta_into`/`publish_trigram_snapshot`/legacy flat `resolve_base`、单文件 `persist.rs`。新增/删除索引条目而漏同步该列，搜索表现正常但磁盘清理/占用页会错位或 panic。
- 老代际（v6/v7）加载可读但不原地打增量：`commit_delta_into` 遇 `base.manifest.version < 8` 返回 `NeedFull`，由上层写一次 v8 全量快照完成迁移。

## v9 分块 zstd 压缩快照：增量重基与 Windows 目录锁

- 现象（2026-12-19）：W3 把全量快照升到 manifest version 9（`.zst` 分块容器）后，旧测试里两处需要跟着改：
  1. 直接按 `entries.dat`/`names.dat` 读活代际或注入写盘故障的测试，全量快照路径要改看 `entries.zst`（`checkpoint_fence`、`runtime_lifecycle` prepare）；而 `persist_shutdown_checkpoint` 是「v9 基上的增量提交」，会先把六段解压重基为原始 v8，再写 `entries.dat`，所以 `run.rs` 的 shutdown 故障注入仍应指向 `entries.dat`。
  2. `upgrade_candidate` 的 legacy flat 测试把旧原始段文件拷走后要 `drop(working)` 释放旧代际 `allocated.dat` 的 mmap，Windows 才允许 `rename(gen)`；并且扁平遗留目录还需要从代际目录复制 `manifest.json`。需要原始 v8 代际时，最省事是从 v9 全量快照后做一次增量提交（产物即原始 v8）。
- 设计约定：v9 只压缩全量快照的六个只读段；`allocated.dat` 保持原始文件继续 mmap；增量提交落在原始 v8 代际（不保留 `.zst`），下次全量快照重新压缩。改 `segment_file_names`/manifest `segments` 时同步检查 `publish_trigram_snapshot`、legacy flat `resolve_base` 与 `load_from_dir` 的 v8/v9 分支。
- 基准：`v9_cold_load_bench`（ignored，release，合成语料）：4.79M 条目 344.8 MB→71.7 MB、冷加载中位 575.9 ms；8.5M 条目 611.8 MB→127.2 MB、中位 1217.3 ms。
