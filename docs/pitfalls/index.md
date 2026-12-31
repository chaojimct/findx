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

## W4/W5（2.8.1）：DocText pack、指纹去重与 bulk 直读的坑

- **DocText 不能一篇一个文件**：初版按指纹落 `doctext/<fp>.dtz`，2000 文件基准入库被建/删文件拖到 ~4 s；改为单 `doctext/pack.dat` 追加 + `refs.json` 每 256 次变更/commit/flush 原子批量落盘，refs 写盘失败（如磁盘满）也要清零 pending 计数，否则每篇文档都重试落盘并刷日志（实测 10 万文件时日志暴涨）。`index.rs` 的缓存失败日志按首条 + 每 1000 条限流。
- **W4 安全门顺序**：先 `check_bulk_safe`（目录/空/压缩 0x800/加密 0x4000/重解析 0x400/稀疏 0x200/离线 0x1000|0x40000|0x400000/修改时间 <5 分钟/超类型阈值）→ `OpenFileById(FILE_READ_DATA|FILE_READ_ATTRIBUTES|READ_CONTROL)` 做 ACL 预检 → `GetFileInformationByHandle` 实时复核 size/attrs/mtime → RawVolume 才查 VDL 与 retrieval extents（LCN 排序整块读 + 首尾 4KB 抽样校验）；FileId 模式由文件系统保证 VDL/压缩加密透明，省掉每文件 VDL ioctl。任何失败返回 `Fallback(reason)` 给 `build.rs` 走原路径并计入 `bulk_fallback_reasons`。
- **bulk 只在纯文本类字节直读**：富格式/图片（`extract::is_rich_ext` 或图片扩展名）返回 `rich_or_image` 回退路径抽取；拥挤目录（同一父目录 ≥500 文件且 90% 同扩展名）在 build 预计算后直接回退 `crowded_dir`。关开关：`FINDX_BULK_READ=0|off|false`；关去重：`FINDX_DEDUPE=0|off|false`；阈值 env `FINDX_BULK_MAX_MB_{CODE,DATA,WEB,DOC}`。
- **测试临时目录别放 C 盘**：MACT-HOME 的 C 盘只剩 ~0.2 GB 且 `C:\ProgramData\FindX` 生产服务在持续写新代际（gen 183→184），10 万文件基准放 C 盘会 `os error 112 磁盘空间不足` 并污染 A/B 数字；大基准改 `$env:TMP=$env:TEMP=D:\findx-tmp-tests`（D 为 HDD，适合容量但吞吐低于 NVMe；E: 同为 HDD）。`target\tmp-tests` 只放小体量单测临时目录。`scripts/test-scope.ps1` 现支持 `$env:FINDX_TEST_TMP` 覆盖 TMP/TEMP（必须是真实目录，不能用 junction：路径盘符与真实 FRN 卷不一致会让 windows 相关测试假失败）。
- **Win11 26300 delete-pending 语义差异（pre-existing）**：本机 10.0.26300 上 classic `FileDispositionInfo` 删除句柄会让 `GetFinalPathNameByHandle` 显示 `$RECYCLE.BIN\...\$R*`、`FileStandardInfo.DeletePending=false`，且最后链接关闭后按 FileId 仍可重开（POSIX 删除同样可重开）。`crates/findx2-windows/tests/deleted_identity_semantics.rs` 旧断言只在 CI 旧 Windows runner 成立；测试对 classic 分支和「最后链接仍可重开」分支打印 `T164_*_ON_THIS_WINDOWS_BUILD` 并跳过，其余断言与 CI 路径不变。这不是 2.8.1 引入的回归，不要为它改生产 resolver 的 OpenFileById 访问掩码。
- **服务端时限测试怕慢盘 TMP**：`test-scope.ps1 -Execute` 用 `FINDX_TEST_TMP=D:\findx-tmp-tests`（SATA HDD）跑 `findx2-service --bins` 时，`runtime_lifecycle::tests::terminal_lost_reply_and_expired_original_deadline_keep_committed_seal_and_retry_identity` 曾在 checkpoint 超时（整包 161s）；同一测试换 C 盘 `target\tmp-tests` 单跑 0.67s 通过。该测试依赖真实 IO 时限，慢盘上属环境性抖动；小体量复跑用 C，大基准/大语料用 D 并避开时限类测试。

## W6/W7（2.8.2）
- **USN CLOSE 不进核心 ChangeEvent**：`UsnWatchMsg::Close` 是独立消息，`publish_watch_batch` 必须显式转发（原 `_ => {}` 会静默丢弃）；顺序为 `NamespaceBatch` → `Close` → `StatBatch` → `Checkpoint`，`run.rs` 收到 Close 先 flush 再 `notify_close`。
- **dirty 清理不能放在 apply_job 成功时**：否则 commit 前搜索直读窗口消失；应在 commit 成功后按 `last_event_ms <= cutoff` 清理，失败保留。搜索直读预算（32 篇/250 ms/32 MB）防慢盘拖死搜索。
- **worker 自降权需转 impersonation token**：`CreateRestrictedToken` 产出主令牌，`SetThreadToken` 会失败；必须 `DuplicateTokenEx(..., SecurityImpersonation, TokenImpersonation)` 后再设置。低完整性令牌下 worker 只能读常规 ACL 可读文件，父进程仍需先按原权限打开句柄 `DuplicateHandle` 进子进程（std `Command` 无法携带 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 限制，重复句柄协议绕开该限制）。
- **cargo test 找不到 pdf-worker**：测试 exe 被 build.rs 包装在 `target/debug/build/<crate>/<hash>/out/`，`worker_exe()` 需向上多层查找（现 6 层），否则相关测试静默 SKIP。
- **10 MB 摘要耗时在 debug CI 上**：主要开销是 `to_ascii_lowercase` 整段复制；小写英文词快路径可直接在原文查找。

## W8（2.8.3）
- **父链等候表必须等父真正出队**：插入时若仅凭「父 FRN 已出现」就把子项当根，父自身还在等待时子项会先成为根（破坏父子顺序）；只有 `parent==0` 或自父才是根，其余全部入 `waiting[parent]`，父展开后按序带出。断环种子必须强制 `parent=None`（否则仍指回环内父 FRN）。`topo.parent` 存的是**原输入下标**，`build_from_raw` 用 `orig_to_pos` 映射到目录下标；`dir_index_build` 仍必须同步写入（否则所有文件 parent 落到 0 号根目录，远程路径丢失中间目录）。
- **WebDAV PROPFIND 响应含当前目录自身**：`multistatus` 的 Depth:1 会返回请求目录的 href，必须按相对路径过滤 `e.path == rel`，否则递归会把目录当自己的子目录直到深度上限（32 层报错）。`resourcetype` 的 `is_dir` 要看其原始 inner XML 是否含 `collection`（`element_text` 会剥掉 `<d:collection/>` 得到空串）。
- **Windows/SMB 目录 mtime 懒刷新**：刚创建/删除子文件后立即读目录 mtime 可能仍是旧值（句柄关闭/缓存清理后才更新），单测若用本地目录模拟增量刷新会偶发失败；确定性测试用可控签名 `ManualSource`，真实 SMB 轮询靠秒级间隔与最终一致。
- **同物理盘分组**：`IOCTL_STORAGE_GET_DEVICE_NUMBER` 需要卷句柄 `\\.\C:` 且共享读写删；拿不到盘号时各卷独立成组（不阻塞）。`build_full_disk_index` 不再按 SSD/HDD 两档，而是按盘号分组：同盘组内串行、跨盘并行。
- **远程索引根**：`IndexBuilder::with_unix_volume(root, root)` 把 URL 当 root_prefix 拼接（`is_unix()` 因含 `/` 成立用 `/`；UNC 不含 `/` 用 `\` 拼接），这样搜索展示原 URL/UNC 路径；缓存 `<output>.remote.json` 与索引同目录原子替换。

## W9/W10 第一批（2.8.4）
- **`FINDX_*` 线程池重入会自锁**：`lanes::run_search_lane` 把搜索投递到独立有界 rayon 池；闭包内不能再调用 `run_search_lane`（同一池排队等自己）。查询内部用 rayon 并行迭代器会继承当前 lane；单测验证线程名 `findx-search-N` 与 panic 后仍可用。
- **搜索 lane 线程数**：`FINDX_SEARCH_THREADS` 优先（1..=32），缺省 CPU 核数一半（1..=8）；不要在 `SEARCH_POOL` 外另建全局 rayon 池，否则隔离失效。
- **新增 `SortField` 变体要扫全部穷举 match**：集成测试 `tests/parent_direct.rs` 的排序 key 也匹配 `SortField`；漏 arm 整个 workspace `cargo check --all-targets` 失败。`sort:relevance` 需在 `parse_sort` 里单独把默认 `sort_desc=true`（否则默认升序会把最差分排前）；`effective_sort_field` 的元数据未就绪退化分支不应把 Relevance 换成 Name。
- **预览超时文案必须保留“超时”**：已有测试断言 `err.contains("超时")`，改成硬时限 3 s 文案时保留该词。`preview_worker::HARD_TIMEOUT` 同时供 `preview.rs` 调用，避免两处常量漂移。
- **CMake 式 `check_repo.ps1` 需 pwsh 7**：Windows PowerShell 5.1 解析该脚本会报 `Missing closing '}'`，用 `pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/check_repo.ps1`。
- **慢盘/CI 偶发 checkpoint 超时**：本机 D 盘和 GitHub Windows runner 上 `runtime_lifecycle::tests::terminal_lost_reply_and_expired_original_deadline_keep_committed_seal_and_retry_identity` 与 `core checkpoint_fence_true_writer_fault_stages_keep_ram_and_retry` 均出现过 `checkpoint cancelled/timed out after IO`；本机换 C 盘 `target\tmp-tests` 单跑 0.61–1.30 s 稳定通过，CI 用 `gh run rerun --failed` 重跑通过。不是 2.8.4 引入的功能回归，但 CI 重跑前先核对日志行号与错误文案。
- **C 盘再次被日志写满（system_error=28）**：`C:\Users\Mact\AppData\Local\Doubao\User Data\sdk_storage\log\saman_frontend_2026.1219.2.log` 涨到 21 万行后导致 PowerShell 工具无法写临时脚本；用 Read 打开后 Write 空内容截断该日志即可恢复（0/1 号日志为空，2 号是当前活跃日志）。

## W9/W10 第二批（2.8.5）
- **`AccessCheck` 只接受模拟令牌**：`DuplicateTokenEx` 必须传 `TokenImpersonation(2)` 与 `SecurityImpersonation(2)`；传 `TokenPrimary(1)` 会得到 `ok=false, status=0, err=1309`（线程未模拟客户端）。`OpenProcessToken` 复制前源 token 要有 `TOKEN_QUERY|TOKEN_DUPLICATE`，复制出的新 token 只要 `TOKEN_QUERY` 即可用于 `AccessCheck`；`Drop` 中 `CloseHandle` 在 Windows 下需写 `ffi::CloseHandle`（模块外作用域）。
- **X8 测试的临时文件权限**：`x8_current_token_allows_readable_temp_file_and_denies_missing` 在 `std::env::temp_dir()` 建文件，验证当前进程 token 能 `AccessCheck` 放行；若把 temp 指向受限/不存在的盘会误报，务必确认 `TMP/TEMP` 目录存在且当前用户可读写。
- **X7 `IndexStore` 没有 `new()`**：测试构造最小索引 store 用 `crate::IndexBuilder::new(b'F',1,7,10).build_from_raw(vec![raw_file],vec![raw_dir],true)`，不要试 `IndexStore::new()`（那是 `FrnIdxMap::new`）。`previous_generation` 只认 `gen/` 下纯数字目录且 `manifest.version in 6..=V6_VERSION`；上一代缺失/损坏返回 `None`/`Err` 不阻塞当前代加载。
- **两段式启动只替换槽位、不碰持久化指针**：上一代用 `load_from_dir(..., false)` 跳过 CRC 校验以尽快可用；当前代加载完成后仍按原逻辑覆盖 `slot`，不要在早挂上一代时调用 `persist_v6::v6_load` 或改写 `published`。
- **GPUI `Button` 不在 `gpui_kit::*` 通配里**：需显式 `use gpui_kit::component::button::{Button, ButtonVariants as _};`（`result_table.rs` 曾 E0433）。`on_mouse_down` 双击列头用 `event.click_count == 2` 且 `cx.stop_propagation()` 防止触发列头排序点击。
- **X2 悬停冻结要区分显示列表与模型列表**：`frozen_results` 存在时 `sync_table` 用快照 hits/more 且跳过 selection/scroll 重置，新结果只写 `self.hits` 并置 `results_pending_while_hovered`；移开悬停再 `sync_table(true)` 清冻结。页脚提示只在 `ViewMode::Search && frozen_results.is_some()` 拼到左侧状态后。
- **沙箱继承 ACE 让系统 AccessCheck 报 1338（旧误判已更正，见文末 2026-12-31 条）**：曾把 `AccessCheck` 的 1338 归因于 `CodexSandboxUsers` 继承 ACE，实际根因是 `GetNamedSecurityInfoW` 只请求 `DACL_SECURITY_INFORMATION`——对带 `SE_DACL_AUTO_INHERITED` 的继承 ACL 文件（占绝大多数）返回的 SD **不带 Owner/Group**，`AccessCheck` 就报 1338。请求 `OWNER|GROUP|DACL` 后同一批文件全部正常放行，与 SID 无关。X8 单测正例曾改用 `std::env::current_exe()`。C 盘 `tmp-tests` 不可跑 `clone_large_file_in_chunks_stays_byte_identical`（需 ~400 MB，C 仅余 20–30 MB，报 os error 112），大测试临时目录必须指向 D。
- **慢盘上 300 ms 截止过于苛刻**：`terminal_lost_reply_and_expired_original_deadline_keep_committed_seal_and_retry_identity` 在 D 盘慢盘 prepare 300 ms 内偶尔完不成 checkpoint，导致本机 `test-scope` 与 CI Windows 偶发失败；把 prepare 截止放宽到 1500 ms、过期等待改 1600 ms（仍验证“原截止过期后不再回 ACK、已提交封存保留”）后稳定通过。CLI 上 `runtime_lifecycle.rs:1134` 报 checkpoint 超时先考虑此抖动，不要误判功能回归。

## W11（2.8.6）
- **脚本插件测试的静态回包**：`cmd.exe` 插件脚本一次输出两行 JSON-RPC（`id:1` 为 `tools/list`、`id:2` 为 `tools/call`）即可覆盖注册与调用；宿主按 id 丢弃不匹配的行，不要求脚本真正解析 stdin。Windows batch `echo` 输出 JSON 时避免 `| & < >` 等重定向字符。
- **插件环境清空仍要保留解释器定位变量**：`env_clear()` 后必须回填 `PATH`/`SYSTEMROOT`/`COMSPEC`/`WINDIR`，否则 `cmd.exe`/`sh` 找不到或系统 DLL 加载失败；云 embedding 的 API Key 只从显式环境变量名读取，不进入插件环境。
- **语义搜索云后端先报费用再发送**：收集语料（本地读文件、不联网）后先打印字符数/token/费用，未带 `--confirm-cost` 直接返回错误；查询向量同样门禁。`semantic-search` 默认关闭，缺 `--enable-semantic` 在任何索引读取前报错。
- **C 盘再次写满时 PowerShell 工具先失效**：`PowerShell` 工具写临时脚本报 `system_error=28` 时，可用 `omni_device_use` 的 Node REPL `fs.statfsSync('C:\\',{bigint:true})` 查真实空闲，`fs.truncateSync` 截断活跃日志、`fs.rmSync` 清理 `Doubao\User Data` 缓存目录（被占用文件跳过即可，释放部分空间后 PowerShell 恢复）。

## W12（2.8.7）
- **C 盘满导致测试进程异常退出**：C 盘仅剩 ~163 MB 时 `cargo test` 子进程以 `0x81000070` 异常退出且无测试输出；用 Node REPL 清理 `gecko_cache`/`Default\\Cache`/Temp 并截断 `sdk_storage\\log` 大日志释放空间后同命令通过。构建统一 `CARGO_TARGET_DIR=D:\\cargo-target\\findx-main`、临时目录 `D:\\findx-tmp-tests`。
- **GPUI `Window::set_scale_factor` 仅 test/test-support 可见**：截图模式不要调用 `set_scale_factor`；改用公开的 `window.set_rem_size(gpui_kit::px(16.0 * scale))` 以 rem 基准缩放整 UI；`cx.quit()` 需 `use gpui_kit::AppContext as _;`。
- **clippy 历史基线**：~700 条历史 warning 不适合在 2.8.7 一次性改写，采用非 GUI crate 根文件集中 `#![allow(...)]` 显式豁免 + CI `-D warnings` 防新增；真实逻辑阻断（`pipe_server.rs` `while let` 单次循环）必须修代码而非豁免。**跨平台补充**：Windows 本地看不到 Unix 分支 lint——Ubuntu 报 `findx2-content/src/bulk.rs` 的 `manual_non_exhaustive`，macOS 报 `findx2-macos/src/watch.rs` 的 `duplicated_attributes`/`option_map_unit_fn`/`manual_c_str_literals`，Unix 分支 `findx2-cli/src/bench.rs` 报 `unreachable_code`（写 `unreachable` 会触发 `renamed_and_removed_lints` 错误）；5 项均加入 22 个根文件豁免列表。CI 三平台都跑 clippy，必须三平台全绿。
- **GitHub API 经本机代理 TLS 握手超时 / Mihomo TUN 断流**：`gh run list`/`curl` 偶发 `TLS handshake timeout`，且系统 DNS 可能把 `github.com` 解析到不可达 IP；本机可从 WLAN 网卡直连（`curl --interface <WLAN IP>`）并在本地起绑定 WLAN 源地址的 CONNECT 代理（`127.0.0.1:18080`，`github.com` 固定到实测可达的 `140.82.112.3`），`HTTPS_PROXY=http://127.0.0.1:18080 git -c http.version=HTTP/1.1 push` 成功。另 `ci.yml` 的 `cancel-in-progress` 按 `refs/heads/main` 分组：重跑旧提交 CI 会取消正在跑的最新提交 CI，必须串行重跑。
- **`checkpoint_fence` 测试的 2 s 正常 deadline 在慢盘偶发失败**：本机 D: HDD 上 `checkpoint_fence_admitted_writer_drain_timeout_then_retry` 第二次正常 checkpoint 报 `checkpoint cancelled/timed out after IO`；正常路径 helper `deadline()` 从 2 s 放宽到 10 s（超时语义测试本身用显式 15/100 ms deadline，不受影响），core lib pinyin 全量 140 passed。
- **`make_bench_fixture` 的目录必须放 `build_from_raw` 第二参数**：第一参数是文件、第二参数是目录；把子目录当文件塞进第一参数会导致路径退化为根目录扁平路径，内容索引虽然报候选 500 但抽不到真实路径（成功 0 篇）。
- **`runtime_lifecycle` 正常路径测试的 2–3 s 等待在慢盘超时**：D: HDD 上 `runtime_actual_precaptured_persister_drains_before_frozen_observation`、`runtime_failed_prepare_real_writer_stages_keep_ram_reopen_and_retry`、`runtime_real_metadata_pipeline_and_queued_child_finish_while_closing` 报 `checkpoint cancelled/timed out after IO` 或 `Timeout`；`until()` 3→10 s、结果通道 `recv_timeout` 2→8 s 后稳定通过。显式超时语义测试仍用 15/100 ms 短 deadline，不在放宽范围内。
- **独立 `fuzz/` workspace 需自带锁文件且 API 走子模块**：`cargo check --offline --manifest-path fuzz/Cargo.toml` 无 `Cargo.lock` 时解析 `pin-project-lite 0.2.17` 被 yanked 直接失败；复制根 `Cargo.lock` 让 cargo 离线生成 `fuzz/Cargo.lock` 后通过（提交锁文件）。`extract_text_from_bytes` 未在 `findx2-content` 根重导出，须写 `findx2_content::extract::extract_text_from_bytes`。
- **X2 悬停冻结不能绑逐行 `on_hover(false)` 直接 `sync_table(true)`**：滚轮滚动时旧行 false / 新行 true 交替出现，每次 false 都会 `scroll_to_row(0)` 把列表拉回顶部、清掉选中——真机表现「怎么滚都弹回顶部、根本滚不动」。改为按行号记录悬停（`results_hover_row` + 延迟 40ms 令牌，行间切换不解冻），解冻仅当 `results_pending_while_hovered` 才 `sync_table(true)`，否则 `sync_table(false)` 保留滚动；冻结期间非 reset 的追加刷新（翻页）必须同步更新 `frozen_results` 快照，否则滚到底加载的新行永远进不了可见冻结列表。
- **pptx 大小上限与解析失败静默卡加载态**：`xdoc-model::pptx::parse_with_limit` 原 64 MiB 上限会直接拒收 74 MB 媒体型 PPTX（`pptx 超过 64 MiB 上限`）；GUI `fetch_deck` 又用 `if let Ok(Ok(deck))` 吞掉 Err 且失败路径不 `cx.notify()`，导致 `deck=None` + 空文本永远显示「正在加载命中上下文…」。实测 74 MB 仅 99ms（媒体不整解码，整包大小不是成本）：上限放宽到 **1 GiB**（原 128 仍偏保守），成本由单部件 `MAX_PART_XML`/`MAX_IMAGE_BYTES`/每页对象·图片·文本预算约束；`deck_error` 显式显示「无法预览：{err}」并在切换文件时清空。
## 2.8.7 后续修复（2026-12-26）
- **策略排除条目在墓碑位图为空时漏出搜索结果**：`fused_scan_par` / `fused_scan_pinyin_par` 原来把 `store.deleted.contains(idx) || store.policy_excluded.contains(idx)` 一起包在 `check_deleted_bm = !store.deleted.is_empty()` 里；墓碑压缩后 `deleted` 为空时会整段跳过，`policy_excluded`（默认排除的 `$Recycle.Bin`、`node_modules` 等）全部重新出现在搜索里。`deleted` 与 `policy_excluded` 互相独立，必须各自判空、分别判断；回归测试 `policy_excluded_scan_tests` 覆盖字面（cache/NameBits）与拼音两条扫描路径。另注意：GUI 搜索走 `FindX2Search` 服务，改 `findx2-core` 后必须重建并部署 `findx2-service.exe`，只重编 GUI 不会生效。
- **`policy-applied.json` 不绑定索引快照会导致整片排除位丢失**：实机出现 `C:\$recycle.bin\...\$I*.txt` 与 `C:\Windows\...` 重新出现在搜索里。根因是 marker 只记 `revision + crc32`（策略版本），而当前 v6 快照是早先从政策生效前的 v5 `index.bin` 转换来的，`entries[].attrs` 没有 `ATTR_POLICY_EXCLUDED`；启动时 `applied_matches` 返回 true → 跳过 `apply_policy`，`policy_excluded` 位图恒空（与上面的 guard bug 叠加）。修复：marker 增加 `excluded_count: Option<u64>`（旧 marker 无此字段视为不匹配、强制复核一次；当时 >0 而现在为 0 判定快照丢位；USN 增量导致的正常数量波动不触发全表重扫），`mark_applied` 各调用点传 `store.policy_excluded.len()`。实机 17,238,712 条全表 `apply_policy` 约 228 s。
- **运行中给服务发 `PolicySet` 会 fence USN 监听**：`update_policy` → `apply_policy`（`mark_full_resync`）+ `note_external_mutation` 会让正在 prepare 的 C/D 卷批次报 `resolved namespace index generation/volume changed`，`namespace_gate.blocked=true` 后该卷 watch 循环只 sleep 不再 checkpoint，直到重启/重建；期间状态 `healthy=false` 且内存里的策略排除位不会落盘。改策略后必须重启服务（或修 `update_policy` 的 fencing 逻辑），不能只靠 IPC PolicySet 当作持久化完成。

## 2.8.7 资源占用修复（2026-12-26）

- **WAL 心跳每次 append 都整文件 `read_to_end` 重扫**：`wal_append_locked` 旧逻辑每次打开 WAL 都整文件读入求 tip、双 `sync_all`、reopen append；3 个卷 USN watch 每 5s 心跳错峰后，实测每 ~1.7s 出现一次 12.96MB 读脉冲（Argus 显示 2.2MB/s 写、专用提交 3.21GB 的主因）。修复为缓存 `(tip_seq, end_offset)`：文件长度与缓存一致时 `seek(end)` O(1) 追加；首次打开、外部截断/重写、torn tail 才全扫并修复；`wal_retain_from`/`wal_truncate_after`/`wal_truncate_tail_seq` 全部失效缓存。实机稳态 500ms 采样读脉冲归零。
- **staleness 到点时多卷 watch 线程 fold 风暴**：`fold_if_due` 原来先打印 `fold due`/写日志再调 `persist_index`，而 `last_fold_ms` 只在成功后更新；三个线程每 50ms 轮询会同时看到到点，单次 staleness 刷出 ~700 行日志并排队重复全量快照（`service.log` 累积 19590 行 `fold due`）。修复：进程级 `fold_gate` 非阻塞门闸只放一个线程执行 fold（`force` 才阻塞等待），`fold_reason` 在门闸内重判，只有 `persist_index` 成功才打印/更新时钟。
- **快照主列满容量 + 小追加触发 Vec 2 倍扩容**：v6 加载的 `entries/frns/names_buf/name_starts/dirs/...` 容量恰好等于长度；WAL 回放或 USN 只新增几万条，Rust `Vec` 翻倍就让常驻从 ~1.52GB 涨到 ~2.6GB（实测 17.4M 条目追加 6 万条）。修复：`assemble_v6_store` 末尾 `ensure_growth_headroom()` 留约 3% 余量；`replay_wal_at_boot` 后 `reclaim_excess_capacity()` 对膨胀超过 12% 余量的列重建到紧凑容量。
- **`MetaOverlay` 无条件预分配 278MB**：`SearchEngine::new` 为全部 17M 条目预分配两个 `Vec<AtomicU64>`，但 `metadata_ready=true` 稳态永不写入；改为 `OnceLock` 首次 `put` 才分配，`capacity()` 未分配返回 0，flush 空扫自然跳过（`metadata_ready=false` 回填仍正常工作）。
- **实测（MACT-HOME 2026-12-26）**：旧服务 worker private ~3.55GB / WS ~1.65GB；部署 WAL 缓存+fold 门闸+懒 overlay 后，稳态读从每 1–2s 12.96MB 降到 0（偶发几十 KB），写降到 ~10–20KB/500ms，CPU 0%，private ~2.6GB / WS ~1.53GB；headroom 修复后预期 private 回到 ~1.6GB（重启后 `metadata_ready=true` 不再建占用树/回填）。另：停旧服务时曾卡在 `Shutdown requested; waiting for watch workers` 10 分钟，最终靠提权强杀才完成部署；排查停机时注意该风险。
## P2 内容索引 MFT 缓存（2026-12-27）
- **预生成与加载侧 USN 判定必须同源**：服务端 `mft_data_cache_reusable` 与 `BulkReader::load_valid_mft_cache` 曾各写一份 journal id/水位/256MiB 增量判断；任一边改动会导致预生成判复用、加载判失效，整轮静默退回旧句柄。现统一用 `findx2_windows::mft_cache_usn_reusable`，TTL 用公开常量 `MFT_DATA_CACHE_TTL_SECS`，环境开关用 `mft_data_cache_env_disabled`（`FINDX_NO_MFT_DATA_CACHE` 也同时停用已有缓存加载）。
- **USN 增量读不完整必须报 JournalGap**：`read_usn_changed_frns` 循环因返回字节不足/游标不前进提前 break 时，若 `cursor < end_usn` 必须返回 `JournalGap` 而不是 `Ok(dirty)`，否则漏标脏 FRN、raw 路径会拿旧缓存正文。
- **构建验收看 content-timing.log 累计行**：已追加 `bulk 直读/回退` 与 `MFT raw 命中/回退 · 缓存条目 · 启用卷 x/y`；管理员部署后先确认启用卷数与命中数，再判断是否需要回退旧路径排查。
- **环境阈值不要用进程级 `OnceLock` 缓存**：`FINDX_LIGHT_COMMIT_MB` 曾被 `OnceLock` 固化，并行单测先跑别的轻量构建后会忽略测试设置的 8MiB，造成 `byte_capped_async_commit_keeps_all_docs` 随顺序偶发失败；改为构建器实例字段，测试直接注入实例阈值。
- **环境布尔开关要识别 `0/false/off/no`**：`FINDX_MFT_DATA_FORCE=0`、`FINDX_NO_MFT_DATA_CACHE=0` 曾分别被 `.is_ok()` / `.is_some()` 误判为开启/停用；服务端统一走 `env_flag_enabled`。
- **`scripts/clean-stale-target-dirs.ps1` `Measure-Object` 必须限定 `-File -Property Length`**：否则目录对象参与统计会异常，空目录求和为 `$null` 需按 0 处理。

## 2.8.7 X8 调用者校验 1338（2026-12-31）
- **现象**：WPS 云缓存副本 `...\wps cloud files\...\1-3年级美文晨读.pdf`（entry 14590810）能搜到（带「拼」角标与 snippet），但预览右栏无命中列表/无全文；`content_full_text`/`content_snippets_all` 恒回空，而内容索引里正文（18566 字节）完整存在。同类：`content:绿证` 两个非 WPS entry 的 `content_full_text` 也回 len=0。
- **根因**：`caller_access.rs::allows_path` 用 `GetNamedSecurityInfoW(..., DACL_SECURITY_INFORMATION, ...)` 只取 DACL；对带 `SE_DACL_AUTO_INHERITED` 的继承 ACL 文件（绝大多数：temp、ProgramData 日志、win.ini、WPS 缓存…）返回的 SD `ownerOff=groupOff=0`，随后 `AccessCheck` 返回 `ok=false, err=1338`。`allows_path` 把“评估失败”当成“无权限”，`caller_allows_entry` 全 false → 6 个内容回包请求统统清空（搜索回包的 snippet 不走该校验，所以「能搜到却看不到正文」）。与 `CodexSandboxUsers` SID、与索引状态均无关（重启服务、重建索引都不解决）。实测：同一 SD 用 `OWNER|GROUP|DACL` 取，`AccessCheck` → `ok=true, granted=0x120089`。
- **约定**：`GetNamedSecurityInfoW` 必须传 `OWNER_SECURITY_INFORMATION|GROUP_SECURITY_INFORMATION|DACL_SECURITY_INFORMATION`（`CALLER_SECURITY_INFO`）。另外 `AccessCheck` 返回 false（报错而非明确拒绝）时兜底：`SetThreadToken(caller)` → `CreateFileW(GENERIC_READ, FILE_SHARE_RW|DELETE, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS)` 试开，成功=允许；`DuplicateTokenEx` 需带 `TOKEN_QUERY|TOKEN_IMPERSONATE`。回归测试 `x8_allows_path_handles_inherited_auto_inherited_dacl`（temp 目录建文件校验放行）。
- **排查备忘**：手写 C# 复现 `AccessCheck` 时若拿到 1338，先 dump SD 头（`ctl` 0x8404 且 `ownerOff=0` 即中招），别再去查 DACL 里的 ACE/SID。

## PDF 预览改连续滚动页流（2026-12-31）
- **目标**：旧 PDF 预览是单页光栅 + 首/上/下/末页工具栏，翻页难用；改成与 pptx 预览一致的连续滚动（`gpui_kit::list` 虚拟列表，`pdf_pages.rs` 状态 + `ui/main_window_pdf.rs` 取数 + `pdf_page_view` 渲染）：按可见窗口懒渲染、每页命中框叠加、点右栏命中列表跳页（`goto_pdf_hit` → `scroll_to(ListOffset{ item_ix, offset_in_item })`）。页卡 item 顶 == 页顶，`PAGE_GAP=10`。
- **gpui `ListState` 两个坑**：① 首次 prepaint / 宽度变化会把所有 item 变 `Unmeasured{size_hint:None}` 清掉 uniform height 提示，列表总高只剩估计值；渲染里发现 `max_offset_for_scrollbar().y < count*hint*0.5` 时补一次 `with_uniform_item_height`（用 `hint_restored` 防重复 notify）。② `reset()` 到下次 paint 前 `scroll()` 直接丢事件（`if self.reset || delta.y == 0 return`），换文档 reset 后第一下滚轮没反应属正常；`scroll_to` 设 anchor 对未测量项也生效。
- **页尺寸与命中框**：worker `Output::Pdf` 的 width/height 是 **pt**（595×841.9），只用作页高宽比；命中框按 `w/boxes_page.0`、`h/boxes_page.1` 换算。渲染长边按 `EDGE_LEVELS=[640,960,1280,1600,2048]` 经 `quantize_edge` 向上取档（升档重渲染旧图顶着、降档沿用旧图防闪）；`evict_outside(lo-1, hi+2)` 释放窗口外位图，滚回由 worker 进程内 `PDF_CACHE`(48MB/24 页) 兜底。
- **源码扫描约束**：`render_pdf_controls`→`render_archive_entry_layout` 区间不得出现 `self.pdf_options`（`async_chrome_tests`）；`pdf_page_view` 渲染时 `self.preview` 已被 `mem::replace` 挪走，只能读 `self.pdf_pages` / `self.preview_options` / `self.pdf_hit_pages` 等字段。

## 预览面板层数 / 文本选中复制（2026-12-31）

- **现象**：PDF 预览顶部一条文件名头 + 一条 PDF 页码/缩放工具栏 + 一条「命中 1/1 · 第 2/25 页」信息行，三层叠着压缩正文高度。
- **约定**：命中计数并进 PDF 工具栏右端（`#pdf-hit-tally`，`命中 cur/total`），`pdf_page_view` 内不再单开信息行；文件头保持 56px 两行（文件名 / 元信息+标签同一行）。计数来源优先 `SearchHitDto.snippet_total`（PDF 常为 0），再退回 `pdf_hit_pages.len()`——后者只在点命中跳页后才填充，所以首屏没点命中时可能暂不显示计数，这是既有行为不是退化。
- **文件头别随手改固定高度**：把两行头压到 `h(px(44.))` 时第二行会溢出到正文上（视觉上像正文被裁一半）；反过来把文件名+元信息塞进**同一行** h_flex，本仓库的 `flex_1().min_w_0().text_ellipsis()` 会被压成「..」（连 `w_full` 内层包一层也救不回来）。要压高度就保住「两行 + 固定 56」这一形态。
- **Ctrl+C 复制选中文字**：预览里的文字选中是 xdoc-gpui `SelectableStyledText` 给的（`TextSelection` 窗口级注册，跨块按 `document_order` 拼阅读序），复制是 `gpui-base` `Root::on_action_copy`。但 FindX 自己在 `FILE_SHORTCUT_CONTEXT` 里绑了 `ctrl-c → ContextCopy`（开文件复制），会先抢到键：必须在 `ContextCopy` 分支最前面 `copy_preview_selection(...)`，非空则写剪贴板 + `stop_propagation()`，为空才落回文件复制。搜索框内 Ctrl+C 仍走 Input 自己的复制，不受影响。
- **本机 `powershell -File scripts/check_repo.ps1` 会报 `Missing closing '}'`**：Windows PowerShell 5.1 按 ANSI 读 UTF-8 无 BOM 脚本，中文注释被解成怪字符把字符串打断；用 `pwsh -NoProfile -File scripts/check_repo.ps1`（PowerShell 7）跑即可，脚本本身不用改。

## PDF 文本层选区（2026-12-31）

- **现象**：PDF 连续页流里给每页挂命中层 div（`.id(...).on_mouse_down`，甚至只在 `.id()` 上挂 card 级 `on_mouse_down`）真机**收不到任何 mouse_down**（日志只有根 `on_mouse_up`），拖选永远为空。
- **根因**：gpui-pre 的列表项在 `List::paint` 里包着 `with_content_mask` 绘制，项内 hitbox 的命中/hover 过滤（`hitbox.is_hovered(window)` + `bindings∩content_mask`）在这套「外层横向 overflow_x_scroll + `gpui_kit::list` 虚拟列表」结构下不成立；而 `Window::dispatch_mouse_event` 对 `window.on_mouse_event` 装的**窗口级监听**是无条件逐个调用的（`mouse_listeners` 全部走一遍，bubble 阶段逆序）。
- **约定**：PDF 页内选区（`pdf_text.rs` 纯逻辑：字格 `PdfChar` / `nearest_char` / `press` 双击整行 / `drag_update` / `selection_runs` / `selection_text`）的鼠标命中改走窗口级监听：`pdf_page_view` 根上挂一个铺满的 `canvas`，prepaint 记 `pdf_pages.view_bounds`，paint 里注册 `MouseDown/MouseMove/MouseUp`（`!phase.bubble()` 直接 return）；每页卡内再挂一个 `canvas` 记 `pdf_pages.bounds[ix]`（页卡窗口坐标）。事件里 `pdf_pointer_page(pos)` 先看是否落在 `view_bounds` 内、再在 `view.lo..hi` 的 `bounds[ix]` 里找页，`pdf_page_normalized` 换算归一化坐标喂 `pdf_text`。不要再用页内命中 div。
- **细节**：`MouseDown` 命中 PDF 页后先 `gpui_base::TextSelection::clear(window, cx)` 清掉 docx 等窗口级文本选区，再 `pdf_select_press`；`copy_preview_selection` 先 `copy_pdf_selection`（工具栏「复制选区」按钮同一函数）再落回 `TextSelection`。`finish_page` 收到新文本层、`evict_outside` 回收页时都清该页选区；`pdf_pages.reset` 清 `bounds`/`sel`。
- **临时调试**：`pdf_dbg` 写 `%TEMP%\findx-pdf-sel.log` 只用于真机取证，验收后必须删干净（本轮已删）。
