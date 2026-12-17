# FindX 文件面板完善计划（2026-12，执行稿）

> 依据：`docs/RUSTYFILES-COMPETITIVE-GAP-2026-12.md`（差距分析）。
> 目标：文件面板从"功能都有、引擎老旧"提升到 **大目录不卡、外部变更实时可见、复制/移动可控可信、半成品补成成品**，且每项提升有可复现数字。
> 范围：`crates/findx2-gui-native` + `crates/findx2-actions`（共享原语，零 UI 依赖）。不碰索引/服务/内容链路。

## 0. 总览

### 0.1 原则

1. **引擎先于表层**：P0 的流式列举 / 目录监听 / 预览 HOLD / 传输引擎先做，再做 P1 的双栏补深、归档虚拟路径等。
2. **先量化再动手**：M0 建基线；每个里程碑用同一套用例复测，不靠体感争论。
3. **不确定就回退系统引擎 / 留开关**：传输、回收站等写路径保留 `IFileOperation` 回退与环境变量开关；默认行为不悄悄变。
4. **纯逻辑可离线测**：规则、diff、冲突计划、排序键、HOLD 状态机写成纯函数；窗口只做渲染与状态机（沿用 `findx2-actions` / GUI 分层的既有约定；GUI 仍不依赖 `findx2-core`）。
5. **每任务收尾**：编译 → `cargo test -p findx2-gui-native --lib` + `cargo test -p findx2-actions` 全绿 → 真机重启一个窗口按"验收"逐条手测 → `git commit`（一个任务一个 commit）。
6. **构建卫生**：`target` 是 `D:\build\findx2-target` 软链（C 盘仅剩 ~2.7 GB，别往 C 盘落构建产物）；收尾跑 `powershell -File scripts/clean-stale-target-dirs.ps1 -Force`。

### 0.2 里程碑

| 里程碑 | 内容 | 任务 | 量级 | 前置 |
| --- | --- | --- | --- | --- |
| **M0 基线** | 测速改真实链路 + 记基线 + 清调试输出 | T0.1–T0.3 | 0.5 天 | — |
| **M1 实时性基座** | 排序/发布去热路径、流式列举、目录监听、预览 HOLD + trace | T1.1–T1.5 | 4–6 天 | M0 |
| **M2 操作引擎** | 传输 v1（冲突/字节进度/跨卷）、v2（并发/盘型）、回收站撤销+重做+快路径 | T2.1–T2.4 | 7–10 天 | M1 |
| **M3 深度补齐** | 属性列 chooser + 多列排序、双栏补深、归档虚拟路径、Shell 右键、拖出 | T3.1–T3.6 | 5–7 天 | M1（可与 M2 交错） |
| **M4 收口** | 基线复测、全量回归、文档回填 | T4.1–T4.3 | 1 天 | 全部 |

预计 3–4 周（单 agent 连续执行口径）。顺序按 §9。

---

## 1. M0 基线（先量化）

### T0.1 应用内测速改走真实链路

- 现状：`bench.rs::run` 只 `read_dir` 取名字 + `to_lowercase().contains` + sort，不反映真实 `list_with_hidden`（metadata / 宽 DTO / 排序 / UI 发布）。
- 改动：
  - `bench.rs` 拆两段：`run_listing(root)` 直接调 `browser::list_with_hidden`（真实枚举 + 行构造 + 排序）；`run_sort_only(rows)` 单独计排序。`BenchReport` 增 `list_ms`、`sort_ms`、`rows_bytes`（name+path 字节 + 固定结构估算）。
  - `FINDX_BENCH_DIR` 环境变量指定已存在的大目录；无则测当前目录。上限保持 200_000。
  - 单测：临时 200 项目录、截断标志、取消。
- 验收：`设置 → 应用内测速` 显示 4 段数字（枚举 / 建行 / 排序 / 合计），与真实目录打开一致。

### T0.2 记录基线

- 新建 `docs/FILE-PANEL-BASELINE-2026-12.md`：空目录 / 1k / 10k / 100k（在 D 盘临时目录用脚本生成）/ 2k 图片；冷、热各 3 次取中位数；进程工作集差；`FINDX_TRACE_STALL=8` 下打开/滚动/排序的 `[stall]` 计数。**具体数字执行时填，不许估。**
- 后续每个里程碑结束用同一脚本复测并把 after 写进同一张表。

### T0.3 清理遗留调试输出

- `ui/main_window_media.rs::request_preview` 顶部无条件 `eprintln!("[req] …")` 删除（或收进 T1.4 的 trace 开关）。

---

## 2. M1 实时性基座

### T1.1 排序与发布去热路径（S）

- 落点：`ui/workspace.rs` 的 `sort_directory_rows`（L181）、`sort_directory_rows_property`、`sort_type_key`、`sort_rows_for_spec`（L1469）、`apply_workspace_rows`（L1701）、`set_workspace_rows`（L1498）。
- 做法：
  1. 三处排序里的 `a.name.to_lowercase().cmp(&b.name.to_lowercase())` 改为**排序前一次构造键**（`Vec<(usize, SortKey)>` 或 `slice::sort_by_cached_key`；键含 `!is_directory`、预计算 lower 名、数值键；属性列把 `(缺失位, 值)` 放进键），去掉每次比较 2 次 String 分配。
  2. `sort_rows_for_spec` 从 UI 线程移到 `background_spawn`（带 `list_generation`/`filter_generation` 校验，过期丢弃后再发布）。
  3. `apply_workspace_rows` 去掉 `self.workspace.rows.clone()` 与全量 `paths: Vec<String>`：`ui/browser_table.rs` 的 `BrowserTable.hits` 改 `Arc<Vec<SearchHitDto>>`（或 `Arc<[SearchHitDto]>`）；`resolve_tag_keys` 改收 `impl Iterator<Item = &str>`。
- 验收：10 万项切换列排序 UI 线程单次 < 8 ms（`FINDX_TRACE_STALL=8` 无新 `[stall]`）；新增 4 个纯函数单测（排序结果与旧实现等价：目录优先、名称大小写、类型、属性缺失值最后）。
- 注意：`ui/async_chrome_tests.rs` 有对源码字符串的断言，改函数签名/位置要同步改断言。

### T1.2 流式目录列举（M）

- 落点：新 `browser/list.rs`（或 `browser/` 目录化，`browser/mod.rs` 保留旧 API）；`ui/workspace.rs::workspace_navigate`（L1829 起，调用点 L2018–2075）。
- 做法：
  1. 新增 `browser::list_stream(path, cancel, show_hidden, reveal, on_batch: impl FnMut(Vec<SearchHitDto>)) -> Result<ListSummary, String>`；**旧 `list_with_hidden` 保留为一次性收集的薄封装**（调用方 `workspace.rs:2018`、`browser_window.rs:140`、`dual_pane.rs:72` 与旧测试零破坏）。
  2. Windows 枚举：`FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)` + `FindNextFileW`（`\\?\` 长路径走 `long_path` 等价函数；新增 `wide.rs` 已存在 `wide` 类似的要复用），一次记录拿全 name/size/attrs/ftCreation/ftLastWrite，免逐项 `metadata()`；非 Windows 保留 `read_dir` 分块。
  3. 分批：512 项/批，首批发满 16 ms 或 ≥ 16 项即发；`std::sync::mpsc` 流到 UI；上限 100_000（常量 `MAX_LIST_ROWS`，保留"达到上限"提示）。
  4. **最终排序在列举线程算好**（携带 `sort_spec` 快照）→ 发 `Done(sorted_rows, truncated)`；流式期间 UI 先按到达顺序追加显示，状态栏"正在读取目录… 已出现 N 项"。
  5. UI 用 `cx.spawn` + channel 逐批消费（取代 `background_spawn(...).await` 一次拿全）；`list_generation` 防串台；缓存只存最终结果（4 目录策略不变）；`announce_locate`/reveal 行为不变。
- 测试：临时目录流式（≥ 2 批、最终有序、取消中断）；Windows 专有（隐藏属性、大小、mtime、reparse 标记）；5 万项性能用例 `#[ignore]`。
- 验收：10 万项目录首屏 200 项 < 100 ms（热）；全量完成 < 1.0 s；UI 每批处理 < 4 ms；打开 10 万目录不再整屏空白等待。

### T1.3 目录监听（实时跟随）（S–M）

- 依赖：`notify = "8"`（Cargo.lock 已有 8.2.2），只给 `findx2-gui-native` 加依赖。
- 新 `watcher.rs`（纯逻辑 + 薄封装）：
  - `DirWatcher`：为**当前目录 + 打开中的目录标签页 + 双栏另一栏**各挂一个非递归 watcher（仅本地盘；网络盘不挂）；
  - 后台线程 coalesce 150 ms → `DirEvent { dir }` → UI；
  - 标签切换/关闭/双栏开关时重建注册集合。
- UI：`workspace.rs` 新增 `on_dir_changed(dir)`：
  - 当前目录且非 listing：重新列举（复用 T1.2 流式）→ 按 `path → (size, mtime, is_dir)` **diff**：删消失行、插新行、更新变更行；按路径恢复 `selected`；保持 `sort_spec`；`scroll_to_row` 保选区可见；
  - listing 中收到事件：置 `dirty`，结束后补一次；
  - 其它 tab / 双栏：失效对应 `cache` 与 `recursive_rows`；
  - `Search`/`Usage` 模式忽略。
- 测试：diff 纯函数 6 个单测（增/删/改名/改大小/选区保持/大小写变体）；`watcher.rs` 用 tempdir 做真实建/删/改名集成测试（CI 抖动则 `#[ignore]`，本地必跑）。
- 验收：外部脚本 1000 次/秒改名 5 s → 列表 ≤ 1 s 跟上且选中文件不跳；外部新建/删除 ≤ 1 s 可见；静置时 CPU 增量 ≈ 0。

### T1.4 预览 HOLD 300 ms + trace（S）

- 落点：`ui/workspace.rs::preview_active_selection`（L1249）、`ui/main_window_media.rs::request_preview`（L1080）、新 `preview_trace.rs`。
- 做法：
  1. `preview_hold_gen: u64`：选中变化 `+= 1`；`cx.background_executor().timer(300 ms)` 后若 generation 未变且 stamp 未变且非 QuickLook/强制预览 → `request_preview(cx, true)`；`FINDX_PREVIEW_HOLD_MS` 可调（0 = 关）。QuickLook（Space）与 `preview_force=Show` 直通不等。
  2. `preview_trace.rs`：`FINDX_PREVIEW_TRACE=1` 时逐行 `eprintln!`：`[pv] t+<ms> <event> gen=<n> path=<…>`，事件 `select / hold_start / parse_start / first_content / done`；启动时打一次进程优先级（`GetPriorityClass`）与线程优先级。挂点：`preview_active_selection` 入口、`request_preview` 入口、`preview` 发布点。
  3. 顺手做 T0.3。
- 测试：HOLD 状态机（A→300 ms 内→B：A 取消、B 只触发一次；停留 300 ms 触发；`HOLD=0` 直通）；trace 关闭零开销（`OnceLock<bool>`）。
- 验收：连续按 ↓ 翻 20 项，trace 里 `parse_start` 次数 = 1；关 HOLD 恢复即时；QuickLook 仍即时。

### T1.5 反馈配套（S，可并入 T1.2/T1.3）

- 状态栏"读取目录中… 已出现 N 项 / 共 N 项"；外部变更更新后轻提示（不抢焦点、不打断选择）；保留 10 万上限提示。

---

## 3. M2 操作引擎

### T2.1 传输引擎 v1：冲突策略 / 字节级进度 / 跨卷目录移动（M）

- 落点：新 `findx2-actions/src/transfer.rs`（纯逻辑 + Win32 原语；GUI 的 `file_transfer.rs` 改薄封装）；`ui/file_actions.rs`（冲突弹窗 / 进度 / 撤销）。
- 冲突策略：
  - 计划阶段（后台）：枚举源树与目标树 → `Vec<Conflict { src, dst, kind: FileExists | DirExists | TypeMismatch }>`；
  - UI 一次列全：每项 **替换 / 跳过 / 保留两者**（`name (2).ext` 自动顺延，复用 `safe_name` 思路）+ "全部应用"；无冲突不弹窗；
  - 计划携带答案进执行阶段，执行时不再询问。
- 单文件复制（Windows）：`CopyFile2` + progress routine（字节级回调、取消闸门；带属性/时间戳/ADS）；目标先写 `*.findx-partial-<pid>`，校验长度后 `MoveFileEx` 换入（替换=原子覆盖；跳过/保留两者走分支）；非 Windows 保留 1 MB 分块 + 每块 `done_bytes.fetch_add`。
- 暂停：callback 里 `Condvar` 等 pause 解除（取消优先）；v1 至少保证取消即时。
- 跨卷目录移动：整树复制（保相对路径）→ 全部成功后逐文件删源；任一失败 → 源保持原样、报告失败项与临时副本位置；同卷保持 `MoveFile`（已存在）。
- 失败收尾：`failed: Vec<(path, error)>` 进现有报告弹窗（`file_actions.rs` 的 `report`）；shell 重试放 v2。
- 测试（tempdir 为主）：冲突矩阵（3 答案 × 文件/目录/多选）、取消后 partial 保留且目标不存在、替换不丢旧值（先临时名）、跨卷逻辑用可注入 mock copier 验证"失败不删源"、属性/创建时间保留断言、4 GB 单文件进度 `#[ignore]`。
- 验收：C:→E: 10k 小文件 ≥ 5× 现状；4 GB 文件进度每 ≤ 250 ms 递增；冲突一次列全三选一；跨卷目录移动可用；取消/失败不覆盖目标、不丢源。

### T2.2 传输引擎 v2：并发 + 按盘型线程 + 小文件分散（M）

- `disk_kind.rs`（`findx2-actions::transfer` 内）：Win32 `IOCTL_STORAGE_QUERY_PROPERTY`（总线类型 + seek penalty）判 Hdd / Usb / Network / SataSsd / Nvme / Unknown；失败 = Unknown。
- 线程数：HDD/USB 1、网络/未知 2、SATA SSD 4–8、NVMe 4–16（以 `available_parallelism` 夹取）。
- 小文件分散：任务队列按"目标父目录哈希"分片，同目录不并发（每目录锁），跨目录并行；≥ 8 MB 文件走大文件通道。
- 失败项结束交 `IFileOperation` 重试一次（保留报告）。
- 验收：10k 小文件 ≥ 10× 现状（v1 的 5× 基础上）；HDD/移动盘路径不因并发变慢；取消即时。

### T2.3 回收站：撤销删除 + 重做（M）

- 先做低风险部分：
  1. `findx2-actions::recycle::recycle_paths_mapped(paths) -> Vec<(original, recycled)>`：删除后扫 `X:\$Recycle.Bin\<SID>\$I*`（V2 头：8B 版本 + 8B 大小 + 8B FILETIME + 4B 路径字符数 + UTF-16 原始路径）匹配本次删除项 → 找对应 `$R*`；
  2. `UndoEntry` 加 `Recycle { pairs }` 与 `Organized { … }`（整理规则整批）；`undo_last` 用 `MoveFileEx` 还原（原目录不存在 → 明确失败提示）；
  3. **重做**：`redo: Vec<UndoEntry>`，新操作清空；`Ctrl+Y` + 菜单"重做"；栈上限 50；菜单项启用态跟随两栈。
- 后做高风险部分（真机对照后才默认开）：
  4. `recycle::fast_recycle`：仅"固定 NTFS + 该用户 bin 已存在 + 不超配额（`SHQueryRecycleBin`）"时：写 `$I`（V2 格式）+ 原路径 → `$R<6 随机字符><ext>` 的 `MoveFileEx`（目录整树一次 rename）；任何项失败或条件不满足 → 回退 `IFileOperation`（现有实现）。
- 测试：`$I` 编码/解码往返单测；快路径条件判定表；撤销/重做栈单测（含清空 redо、失败还原）。
- 验收：20k 文件回收站 ≤ 0.5 s（快路径），回退路径行为不变；Ctrl+Z 能还原删除、Ctrl+Y 重做；Explorer 回收站能正常列出/还原/清空；`%SystemDrive%` 非 NTFS 时自动回退。

---

## 4. M3 深度补齐

### T3.1 属性列 chooser + 多列排序（S–M）

- `property_columns.rs`：加 `PROPERTY_CATALOG`（约 15 个常用 PROPERTYKEY：Title、Subject、Keywords、Company、FileDescription、DateCreated、DateModified、Rating、FrameWidth、FrameHeight、AudioChannels、AudioSampleRate、ItemTypeText 等，保留现有 5 个）；`prefs` 新增 `browser_prop_columns: Vec<String>`。
- 表头右键菜单勾选列 → 动态 `props` 列表（宽高/排序/重启保留）。
- 多列排序：`sort_spec: Option<(usize,bool)>` → `Vec<(usize,bool)>`（上限 3 键），Shift+点列头追加、单击重置；`sort_directory_rows` 多键全序 + 名称兜底。
- 验收：加列后排序/宽度/重启保留；Shift+点两列顺序正确；10 万项多键排序仍在后台线程完成、UI 单次 < 8 ms。

### T3.2 双栏补深（M）

- `ui/dual_pane.rs` + 相关绑定：
  - "复制/移动到另一栏"快捷键 + 菜单（现有 `dual_send_from_main/to_main` 接键）；
  - 拖拽到另一栏：复用 `FileDragPayload`，另一栏作为 drop target；
  - 双栏比较（Shift+F2）：先做**列表标记**（仅左 / 仅右 / 左新 / 右新 / 大小不同），"选中差异项"；内容比较异步后置；
  - 焦点切换（F6 / 点击）与每栏独立筛选、排序。
- 验收：两栏有内容时 Shift+F2 出标记；互发后自动刷新；拖拽跨栏成功；筛选互不影响。

### T3.3 归档即文件夹（M）

- 把 `archive_tree` 从 Space 预览流程（`main_window_media.rs`）抬进目录页：
  - `Workspace` / `PageContext` 加 `archive: Option<ArchiveCtx { archive_path, inner: String }>`（或扩展 location 模型，二选一以改动面小为准）；
  - `workspace_navigate` 对 `.zip` / `.7z` / `.tar` 走 `archive_tree::children` 生成行；面包屑 `a.zip / dir / sub`；双击进入子目录、上移/后退先回 archive 内上级，再回外层目录；预览复用 `archive_entry.rs`；
  - 归档内 `F2` / 删除等写操作先禁用（写回不在本期）。
- 验收：目录页双击 zip → 列条目 → 进子目录 / 返回 → 预览条目 → 退回原目录，历史前进后退正确。

### T3.4 Shell 上下文菜单 IContextMenu（M）

- 新 `ui/shell_menu.rs`（Win32；非 Windows 空实现）：后台线程 `SHCreateItemFromParsingName` → `IShellFolder::GetUIObjectOf` 取 `IContextMenu`（支持多选 + `IDataObject` CF_HDROP）→ `QueryContextMenu` 到隐藏 HMENU → 遍历顶层项 → 追加为自绘菜单里的 **"显示更多选项"** 子菜单；点击用命令 id + `CMINVOKECOMMANDINFOEX` 调 `InvokeCommand`；默认项（粗体）置顶。
- 自绘菜单先弹出（≤ 50 ms），系统项就绪后追加；失败静默降级。
- 验收：右键文件 → 显示更多选项 → 打开方式/发送到/属性/第三方扩展可见可点；多选生效。

### T3.5 拖出到资源管理器（S）

- 新 `ui/os_drag.rs`（Windows）：选中行按下并移动 ≥ 4 px → 后台线程 `OleInitialize` + `IDataObject(CF_HDROP)` + `IDropSource` + `DoDragDrop(DROPEFFECT_COPY | MOVE)`；成功后按 effect 决定是否移动；应用内拖拽保留。
- 风险：与 gpui 内部拖拽事件竞争，需真机矩阵手测；失败回退内部拖拽。
- 验收：从 FindX 拖 3 个文件到 Explorer/桌面可放下（复制语义），不破坏应用内拖拽。

### T3.6 杂项小补（S，穿插）

- 压缩包虚拟路径外的 `publish_listed_rows` 状态提示收口；`FINDX_TRACE_LIST` 打开时打印每批条数与 UI 处理耗时（供 T4 复测）。
- stretch（不进本期验收）：Photos/Column 视图、分组、命名会话、标签页拖动排序。

---

## 5. M4 收口

- **T4.1 基线复测**：跑 T0.2 同一脚本，把 after 写进 `docs/FILE-PANEL-BASELINE-2026-12.md` 对照表。
- **T4.2 全量回归**：`cargo test -p findx2-gui-native --lib`（目标 ≥ 650 passed）、`cargo test -p findx2-actions`、`cargo test --workspace --exclude findx2-gui-native -- --test-threads=1`、`cargo check --locked -p findx2-gui-native`；真机手测清单逐条打勾。
- **T4.3 文档**：`docs/RUSTYFILES-COMPETITIVE-GAP-2026-12.md` 回填状态；README 能力章节；跑 `scripts/clean-stale-target-dirs.ps1 -Force`。

---

## 6. 验收指标总表（Before 等 M0 实测填）

| 指标 | 目标 |
| --- | --- |
| 10 万项目录首屏可见（200 项） | < 100 ms（热） |
| 10 万项目录全量可用 | < 1.0 s（热） |
| UI 线程单次发布 / 排序 | < 8 ms；`FINDX_TRACE_STALL=8` 无 `[stall]` |
| 外部变更跟随 | ≤ 1 s（150 ms 防抖），选区不跳 |
| 预览快翻 20 项 parse 次数 | 1（HOLD 生效） |
| 10k 小文件复制 C:→E: | ≥ 5× 现状（v1）/ ≥ 10×（v2） |
| 4 GB 文件进度粒度 | ≤ 250 ms |
| 冲突处理 | 一次列全 替换 / 跳过 / 保留两者 |
| 跨卷目录移动 | 可用，失败不丢源 |
| 20k 文件回收站 | ≤ 0.5 s（快路径，保持 Explorer 兼容） |
| 撤销 / 重做 | 含回收站还原、规则整批 + redo |
| 双栏 | + 比较 / 拖拽 / 独立筛选排序 |
| Shell 右键菜单 / 拖出 | "显示更多选项"可用；拖到 Explorer 可用 |
| `#[test]`（gui-native） | 524 → ≥ 650 |

---

## 7. 本期不做

- 桌面壳层（Dock / 桌面 / HyperGlass）、Ferry / HyperDownload / 格式转换 / 视频解码 / `rarchive` 类自研解码器。
- 默认文件管理器接管（Win+E、打开/保存对话框 COM 劫持）。
- 多语言 / RTL；归档写回（改名/删除/添加）；Photos/Column 视图、分组、命名会话（stretch）。
- 不新增索引/服务侧协议改动能（本计划全部在 GUI + `findx2-actions` 内完成）。

## 8. 风险与回退

| 风险 | 影响 | 缓解 |
| --- | --- | --- |
| 流式列举触及发布/筛选/标签/属性列多处 | 回归面大 | `list_with_hidden` 旧 API 薄封装 + 旧测试保留；`FINDX_STREAM_LIST=0` 可回退；逐任务提交 |
| 源码字符串断言测试（`async_chrome_tests.rs`） | 重构后误报 | 改签名/位置时同步改断言；先写单测 |
| 目录监听风暴 / 网络盘抖动 | CPU 高、刷新频繁 | 150 ms 防抖；仅本地盘、仅打开中的目录；dirty 合并 |
| CopyFile2 回调里暂停 | 死锁/卡住 | Condvar + 取消优先；v1 先保证取消；单测超时 |
| 覆盖目标 | 数据丢失 | 永远先写临时名再原子换入；失败/取消不覆盖 |
| 快速回收站 `$I/$R` 不兼容 | Explorer 回收站异常 | 严格前置条件 + 全量回退 + 真机对照；开关可关 |
| Shell 菜单 / DoDragDrop 与 gpui 事件冲突 | 菜单/拖拽异常 | 独立模块 + 失败降级现有菜单/内部拖拽；真机矩阵 |
| C 盘空间（~2.7 GB） | 构建失败 | `CARGO_TARGET_DIR` 固定 D 盘 target；收尾清理脚本 |

## 9. 执行顺序与状态追踪

顺序：**M0 → M1（T1.1 → T1.2 → T1.3 → T1.4 → T1.5）→ M2（T2.1 → T2.2 → T2.3）→ M3（T3.1 → T3.2 → T3.3 → T3.4 → T3.5 → T3.6）→ M4**。
每任务：读现有代码 → 补/改单测 → 实现 → `cargo test -p findx2-gui-native --lib` 全绿 → 编译 release → 真机开一窗逐条验收 → commit（`feat(gui): …` / `feat(actions): …`）→ 在本表打勾并记实测值。

| 任务 | 状态 | 实测 / 备注 |
| --- | --- | --- |
| T0.1 测速真实链路 | ✅ f00cc9a | `bench.rs` 走 `browser::list` 真实列举 + 逆序重排计时；测速页显示 条目/列举/重排/行内存 |
| T0.2 基线数字 | ✅ f00cc9a | `docs/FILE-PANEL-BASELINE-2026-12.md`：100k 合成目录 列举 128–129 ms（优化前 176–179 ms）、重排 23–24 ms、行内存 24.5 MB；System32 5.1k 项 10.3 ms；WinSxS 27.7k 项 69 ms |
| T0.3 清调试输出 | ✅ f00cc9a | `request_preview` 顶部 `[req]` 删除 |
| T1.1 排序/发布去热路径 | ✅ f00cc9a | `sort_by_cached_key` 单键/属性键（`PropSortKey`）；标签 key 仅在有标签时解析；新增排序等价单测 |
| T1.2 流式目录列举 | ⏸ 降为 P2 | 实测热缓存 100k 全量 128 ms，首屏等待不可感知，ROI 低；保留为慢盘备选（见 §10） |
| T1.3 目录监听 | ✅ f0c7d8c | `watcher.rs`：notify 8 + 150 ms 去抖（实测 20 连写合并为 1 条、延迟 ~170 ms）；当前目录 + 各目录标签页，UNC 不监听；列举中 dirty 补刷；地址编辑/文件操作进行中不插队 |
| T1.4 预览 HOLD + trace | ✗ 不做 | 用户明确取消「预览 HOLD 300 ms」；trace 亦未做 |
| T1.5 反馈配套 | ◐ 部分 | 10 万上限提示已有；「已出现 N 项」随 T1.2 流式一起延后 |
| T2.1 传输引擎 v1 | ✅ | `findx2-actions::transfer`：冲突一次列全（替换/跳过/保留两者 + 全部应用/应用于其余项）；`CopyFileExW` 回调字节级进度（256 MB 实测 52 个中间采样，82 ms，~3.1 GB/s）；取消/暂停闸门；partial 校验后原子换入（替换）/ `MoveFileEx` 不覆盖（默认）；隐藏/属性/创建时间保留；跨卷目录移动 copy→commit→删源，失败不删源不留目标；GUI `file_transfer.rs` 接 `transfer_resolved` |
| T2.2 传输引擎 v2 | ✅ | `DiskKind`（IOCTL_STORAGE_QUERY_PROPERTY：BusType + seek penalty，实测本机 temp 卷=Nvme）；线程数 HDD/USB 1、网络/未知 2、SATA SSD ≤8、NVMe ≤16（夹 `available_parallelism`）；目录树内小文件按目标子目录分片并发（同子目录顺序）、≥8MB 大文件独立通道；`Counters` 增条目计数。实测（debug，C 盘 NVMe，10 子目录 × 400 个 11B 文件）：1 线程 6.30 s（635/s）→ 8 线程 2.30 s（1743/s），**2.75×**。偏差：**失败项自动交 IFileOperation 重试未实现**——失败原因多为权限/磁盘满/占用，Shell 重试绕不过且会破坏 partial 安全语义，保留失败报告由用户决定 |
| T2.3 回收站撤销 + 重做（+快路径） | ✅ | `findx2-actions::recycle`：`$I` V2 编解码（`encode_info_v2`/`decode_info_v2`）；`scan_bin_dir_for`/`find_recycled` 按盘符分组扫 `X:\$Recycle.Bin\<SID>`（`SHGetKnownFolderPath(FOLDERID_RecycleBinFolder)` 实测返回 E_FAIL，改按当前用户 SID 拼路径），`$I` 原始路径大小写不敏感匹配 → 对应 `$R`；`restore_recycled` 用 `MoveFileExW`（不带 REPLACE，不覆盖）；`recycle_with_mapping` 统一入口。`fast_recycle` 默认关（`FINDX_FAST_RECYCLE=1` 开）：固定盘 + NTFS + 该卷 bin 存在 → 写 `$I`（V2，含原路径/大小/时间）+ `MoveFileExW` 到 `$R<6 随机字符><ext>`（目录整树一次 rename）；任一条件不满足或项失败，该项及后续回退 `IFileOperation`。GUI：`UndoEntry::Recycle{pairs}`；撤销栈 50 条 + 新增 redo 栈（新操作清空、上限 50、Ctrl+Y + 菜单「重做」、撤销/重做菜单项启用态跟随两栈）；删除走 `recycle_with_mapping`（后台线程），Ctrl+Z 还原删除（全部失败→放回撤销栈并提示原因；部分失败→还原成功项并提示剩余仍在回收站、放回撤销栈；重做删除走后台上限一致）；删掉 GUI 本地重复的 `recycle_paths`，统一委托 actions。验证：actions 72 passed / 3 ignored（`$I` 往返与拒绝旧版/截断、bin 扫描忽略损坏与无 `$R`、快路径条件表、默认关回退、`restore_recycled` 不覆盖已有目标）；gui lib 543 passed / 9 ignored（撤销栈封顶 50、撤销/重做流转不清 redo、新操作清空 redo、redo 封顶、还原成功/部分/失败）。真机：快路径写出的 `$I/$R` 被 Shell COM 回收站（Namespace(10)）正确识别（原文件名/删除自/大小/`$R` 路径均正常）。**偏差/未做**：① 计划里可选的 `Organized` 整批条目未做（整理计划仍逐项入栈，recycle 走统一入口）；② 未接 `SHQueryRecycleBin` 配额判断（条件仅固定盘 + NTFS + bin 存在）；③ 20k 文件 ≤0.5s 基准未测；④ 本会话受限令牌缺 `$Recycle.Bin` 下文件 DELETE 权限，Explorer 还原/清空需在普通桌面会话验收（快路径 manual 测试改为 `FINDX_FAST_RECYCLE_MANUAL=1` 才跑；bin 里遗留 2 组 `fastrec-test.txt` 测试残件待正常会话清理） |
| T3.1 属性列 chooser + 多列排序 | ✅ | `property_columns`：`PropertyColumn` 加 `group`；`COLUMNS` 扩到 19 项（文档：标题/主题/关键词/备注/作者/公司/文件说明/项目类型；媒体：尺寸/帧宽/帧高/时长/比特率/评分/艺术家/专辑；时间：拍摄/创建/修改），保留原 5 个 id；`windows_read` 补 10 个 PKEY 与 `rating`（0–99 → N 星）。表头右键菜单按组插分隔线勾选，持久化沿用 `prefs.browser_property_columns/widths`。多列排序：`SortField{Name,Size,Type,Mtime,Prop(id)}` + `SortTerm{field,descending}`，`sort_spec: Vec<SortTerm>`（最多 3 键；属性列按 id 记，增删属性列不失效）；`update_sort_spec`：单击单键循环 升→降→清空（多键时点任一列重设为该列单键），Shift+点追加次要键/翻转已有键/满 3 键替换末键；`sort_directory_rows_multi` 每行一次性缓存派生键（目录永远在前、属性缺值永远垫后、末键名称升序兜底）；表头箭头按列定位并显示优先级 1/2/3；属性值到货后按整个多键规格重排；Size 为首键时沿用「目录大小未定先等索引」。验证：gui lib 546 passed / 9 ignored（目录 ≥15 项唯一且保留旧 id、rating 星级表、多列二级键与属性键缺值垫后、Shift 规则状态机）；真机 manual：icon.png 读到 item_type=PNG 图片文件 / date_modified / date_created / dimensions，notepad.exe 读到 file_description / company=Microsoft Corporation / item_type=应用程序。偏差：列头拖动排序未做（仍 `col_movable(false)`）；排序规格未持久化（与原单键一致，会话内有效） |
| T3.2 双栏补深 | ✅ | `ui/dual_pane.rs` 补深：① 跨栏发送：新增动作 `DualCopyToOther`（Alt+C）/`DualMoveToOther`（Alt+M），按当前聚焦栏（`dual.active`，点击即同步）把选中项发往另一栏；主栏右键菜单在双栏打开时新增「复制到另一栏 (Alt+C)」「移动到另一栏 (Alt+M)」（走 `context_action(17/18)` → `dual_send_hits_from_main`）；② 拖拽：右栏行可拖出 `FileDragPayload`（可拖回主栏），右栏根容器/目录行可接收主栏拖入（空白落到右栏当前目录，落到目录行则进入该目录）；③ 对比（Shift+F2 或右栏头部「对比」按钮开关）：`compare_rows` 按小写名称匹配，标记 仅左/仅右/左新/右新/大小不同（同名一侧目录一侧文件、或都是文件且大小不同→大小不同；同大小同时间不算差异；目录不比大小）；右栏行尾徽标 + 主栏名称列徽标；对比条显示五项计数 +「选中差异项」把主栏差异行（`diff_rows` 规范化路径匹配）全部选中并滚动定位；④ 焦点切换 F6（`FocusOtherPane`）：翻转 `dual.active`，非激活栏 0.90 透明度与头部图标变灰提示；⑤ 每栏独立筛选/排序：右栏新增筛选输入框（`InputState`，不区分大小写子串过滤，纳入 `text_edit_active` 防抢键）与 名称/大小/修改时间 三键排序（`cycle_dual_sort`：升→降→默认；`dual_view` 目录永远在前、名称兜底；选择按 `selected_path` 记录，筛选/排序不丢；与主栏互不影响）；⑥ 互发/拖拽/粘贴完成后自动刷新：`start_paste_transfer` 完成时若另一栏是目标目录（收到）或任一完成项的父目录（被移走）则 `dual_navigate` 重载，否则若对比开启则 `recompute_dual_compare`；主栏经 `apply_workspace_rows` 发布新行时对比开启且非加载中自动重算；关闭双栏清空主栏对比徽标；⑦ 键位注册进 `keybindings.rs`（分组「双栏」）与主窗口 `main_key_bindings`。验证：`cargo test -p findx2-gui-native --lib` 550 passed / 10 ignored（新增 `compare_marks_only_left_only_right_newer_and_size_diff`、`compare_treats_dirs_with_same_name_as_type_difference`、`dual_view_filters_case_insensitively_and_sorts_dirs_first`、`dual_sort_header_cycles_asc_desc_none`），`cargo check -p findx2-gui-native --bin findx2-gui-native` Finished。**偏差/未做**：① 右栏仍单选（无 Ctrl/Shift 多选）；② 拖入右栏固定按「移动」处理（与主栏拖放一致），复制请用按钮/Alt+C；③ 内容比较（按字节/哈希）按计划后置未做；④ 未真机开窗验收（仅编译 + 单测） |
| T3.3 归档即文件夹 | ✅ | `archive_tree.rs` 新增 `display_in_archive`/`inner_from_display`/`rows_for_dir`（合成路径 `压缩包路径\内部路径`，目录 size=0 mtime=0）；`workspace.rs` 新增 `ArchiveCtx{archive_path,inner,listing}`、`Route.archive_inner`、`split_archive_location`（物理路径遇真实归档文件前缀转归档内路径）；`workspace_navigate` 遇归档路径转入 `workspace_navigate_archive`（只读浏览、按需 `findx2_archive::list(...,20000)` 复用同包 listing、面包屑显示压缩包名 + 内部段、状态提示只读），`workspace_up` 逐级退内部目录到压缩包再退物理父目录，`workspace_refresh` 清缓存重读，`workspace_open_hit`/`workspace_enter` 双击进入内部目录或压缩包，文件条目走 `open_archive_entry_for`（QuickLook overlay，目录提示双击/回车进入），历史/标签页快照恢复 `archive` 上下文；归档内禁用写操作/Shell 属性/预览选择（右键菜单批量锁定、context_action 拦截 1/2/4–10/13–18、`drop_files_on_directory` 拦截、双栏发送拦截），仅保留打开、复制路径、新标签等只读项。验证：`cargo test -p findx2-gui-native --lib` 555 passed / 11 ignored（新增 `display_paths_roundtrip_inside_archive`、`rows_for_dir_builds_synthetic_hits_with_entry_meta`、`split_archive_location_detects_real_archive_prefix_and_inner_path`）。**偏差/未做**：未真机开窗验收；归档只读（不支持归档内重命名/删除/新建等写操作）。 |
| T3.4 Shell 右键菜单 | ✅ | 新文件 `ui/shell_menu.rs`：Win32 `SHParseDisplayName` + `SHBindToParent::<IShellFolder>` + `IShellFolder::GetUIObjectOf::<IContextMenu>` + `QueryContextMenu` 构造真实系统右键菜单并递归 `GetMenuState/GetMenuStringW/GetMenuSubMenu/GetMenuItemID` 扁平化子菜单（「父 / 子」），去掉 `&` 助记符，顶层默认项置顶、分隔线保留，`InvokeCommand` 用 `CMINVOKECOMMANDINFOEX` 按 id 调用；非 Windows 返回 Err。右键菜单末尾新增「显示更多选项…」（`shell_more_menu_item`），点击在鼠标位置弹出 `render_shell_more_menu` 浮层（loading/error/条目列表、300×440 可滚动、淡分隔线、默认项加粗、禁用项降低透明度、Esc 关闭），执行命令后刷新目录；归档只读时隐藏入口；`Cargo.toml` 补 `Win32_UI_Shell_Common`、`Win32_System_SystemServices` 与 `windows-core = "0.61"`（`#[implement(IDropSource)]` 用）。验证：`cargo test -p findx2-gui-native --lib` 555 passed / 11 ignored；手工 `cargo test -p findx2-gui-native --lib shell_menu -- --ignored --nocapture` 真实查询 `a.txt` 返回 40+ 项，含「打开(O)」默认项、「打开方式」、属性及 WPS/百度网盘/Bandizip 等第三方扩展；`cargo check -p findx2-gui-native --bin findx2-gui-native` Finished。**偏差/未做**：① 子菜单扁平化文案对顶层同名子菜单会出现重复前缀（如「打开方式(H) / 打开方式(H)」），未去重；② 未做真实菜单点击调用的端到端验证；③ 仅 Windows 实现。 |
| T3.5 拖出到资源管理器 | ✅ | 新文件 `ui/os_drag.rs`：`begin_os_drag(paths)`（过滤物理存在路径、`FINDX_DISABLE_OS_DRAG` 环境变量可关闭、全局 `AtomicBool` 防重入）在独立线程调 `OleInitialize` + `SHParseDisplayName`/`SHBindToParent` 取子 PIDL + `SHCreateDataObject` 构造文件数据对象 + 自定义 `IDropSource`（`QueryContinueDrag` Esc 取消/松开左键落放、`GiveFeedback` 返回 USEDEFAULT）+ `DoDragDrop(..., DROPEFFECT_COPY, ...)`，固定复制语义避免误删源；在 `browser_table.rs` 与 `dual_pane.rs` 的 `on_drag` 达阈值时并行调用，实现从文件面板拖出到资源管理器/桌面等外部程序。验证：`cargo test -p findx2-gui-native --lib` 555 passed / 11 ignored；`cargo check -p findx2-gui-native --bin findx2-gui-native` Finished。**偏差/未做**：未做真实拖放行为验证（DoDragDrop 后台线程与 GPUI 内部拖拽可能竞争，已留 `FINDX_DISABLE_OS_DRAG` 开关）；固定 COPY 不支持 Ctrl/Shift 修饰的移动语义；仅 Windows 实现。 |
| T3.6 杂项 + trace | ✅ | 目录列举完成状态收口为 `"N 项"`（保留安全上限提示，去掉「双击目录进入」冗余文案；延迟/索引补全发布路径统一回写项数）；新增 `FINDX_TRACE_LIST` 环境变量开关，开启后在 `publish_listed_rows` 各批次（directory/indexed/deferred）打印 `[findx-list] batch=... rows=N ui_ms=...`（deferred 含等待耗时），便于定位列举与 UI 发布性能。验证：`cargo test -p findx2-gui-native --lib` 555 passed / 11 ignored；`cargo check -p findx2-gui-native --bin findx2-gui-native` Finished。**偏差/未做**：trace 仅输出到 stderr，未落文件。 |
| T4.1–T4.3 复测/回归/文档 | ✅ | T4.1：`bench::run` 同链路复测写入 `docs/FILE-PANEL-BASELINE-2026-12.md`（System32 9.4–11.2 ms、WinSxS 70.9–71.7 ms、100k 127.9–135.3 ms，第 0 轮冷读 8,794 ms 异常值已注明）。T4.2：gui lib 555 passed / 11 ignored（650 目标未达，实有测试数 555）、`findx2-actions` 72 passed / 3 ignored、`cargo check --locked -p findx2-gui-native`（含 `--bin`）通过；`cargo test -j 2 --workspace --exclude findx2-gui-native --offline --no-fail-fast -- --test-threads=1` 仅既有无关用例 `findx2-windows --test deleted_identity_semantics::access_denied_is_not_a_safe_identity_absence_or_hardlink_deletion_proof` 失败（普通拥有者 POSIX `$Deleted` 环境语义，非本次改动范围），其余全部通过。T4.3：`docs/RUSTYFILES-COMPETITIVE-GAP-2026-12.md` §7 已回填状态（文件保持未跟踪）、README 功能概览已补文件面板能力（提交 `74bbb61`）；`scripts/clean-stale-target-dirs.ps1 -Force` 输出 no stale staging dirs，已删除 `D:\build\findx2-target\t-benchgen` 基准目录。**未做**：真机人工点检（归档/Shell 菜单点击/拖放/双栏）待用户开窗验收。 |

## 10. 2026-12-17 修订

- **T1.2 流式目录列举 → P2（不做本期）**：微基准显示整目录列举已 ≤130 ms（100k 项热缓存），拆批流式的体感收益不足以抵消发布/筛选/标签/属性列多处的回归面。
- **T1.4 预览 HOLD 300 ms → 取消**：用户决定不做。
- 其余任务按原表继续。

---

## 11. 二期计划：慢盘/网络盘流式目录 + FTP/SFTP/虚拟位置 + S3（2026-12-17 增补）

### 11.0 前提与现状

- **本机磁盘实测**：Disk 0 = `TOSHIBA HDWD130` 3 TB SATA **HDD**，分区 `D:`（1 TB）+ `E:`（1.77 TB）；Disk 1 = `ZHITAI Ti600` 1 TB NVMe SSD → `C:`。HDD 测试可直接用 `D:\build\findx2-hdd-bench`（或 E 盘同路径），任务结束清理。
- **为什么 SSD 不做流式、HDD 要做**：一期 100k 热列举 128–135 ms 是 NVMe 数字。现行 `browser::list_with_hidden` 是 `read_dir` 逐项调 `DirEntry::metadata()`（每项一次额外 syscall）+ 全量排序后一次性发布；机械盘随机/元数据开销和网络盘 RTT 会把这个成本放大，不能凭 SSD 数字推断。
- **现有虚拟位置先例**：归档 `ArchiveCtx`、标签平铺 `tag_flat_id`、此电脑 home 与 WSL 伪卷（侧栏 `prefs.rs` 卷根）已经存在，但 `workspace.location` / `SearchHitDto.path` 仍是 `PathBuf`/本地路径假设；FTP/SFTP 需要位置抽象，不直接塞进 `PathBuf`。
- **原则**：SSD 路径零回退；慢盘/远程才走特殊路径；先拿到 HDD 实测数字再决定是否值得上流式。

### 11.1 M5 慢盘 / 网络盘

| 编号 | 任务 | 要点 | 验收 |
| --- | --- | --- | --- |
| T5.1 | HDD 基线 + 瓶颈拆分 | 在 `D:`/`E:` 建 20k / 100k 合成目录（小文件为主 + 混合目录/大文件），用 `bench::run` + `FINDX_TRACE_LIST` 记录冷/热列举；拆出 `canonicalize`、`read_dir`、逐项 `metadata`、排序各自耗时；探测盘型（`IOCTL_STORAGE_QUERY_PROPERTY` 的 seek penalty / `GetDriveTypeW` = `DRIVE_REMOTE`） | 得到 HDD 冷/热基线表写入 `docs/FILE-PANEL-BASELINE-2026-12.md`；若 HDD 100k 全量仍 <100 ms，则 T5.3 不开工并记录结论 |
| T5.2 | 批量枚举快路径 | `browser::list_with_hidden` 增加 Windows 批量路径：`FindFirstFileExW(FIND_EX_INFO_BASIC)` 或 `NtQueryDirectoryFile(FileFullDirectoryInformation)` 一次拿一批 name/size/mtime/attrs，去掉每项 `metadata` 往返；语义与现路径逐字段对齐（hidden、symlink/reparse、长路径、拒绝访问失败项）；非 Windows/失败回退 | 单元测试对比新旧路径结果一致；HDD 100k 列举明显下降；SSD 不回退（≤135 ms） |
| T5.3 | 慢盘/网络盘流式列举（按需触发） | 仅盘型为 HDD/USB/网络（或实测慢）时启用：后台每 512 项或 ~16 ms 时间片发 batch（带 generation/cancel），UI 增量发布并显示「已加载 N 项，读取中…」；首批前 200 项尽快可见；最终排序只在后台线程；批次到达按 path 保留选区/滚动；未完成时筛选基于已到批次，完成后收敛；切目录/取消使旧 generation 失效；watcher 事件合并 dirty 等完成再补刷 | HDD D:/E: 实测首屏前 200 项 ≤300 ms（冷盘记实际值）；全量不卡 UI（`FINDX_TRACE_STALL=8` 无 `[stall]`）；选区/滚动不跳；SSD 不触发、无耗时回退 |
| T5.4 | 网络盘（SMB/UNC）适配 | 进入 `\\server\share` 前 2 s 后台探测（可取消），超时报「网络位置无响应」不卡 21 s；列举/属性读取可取消；网络位置禁用本地 watcher（或改轮询），F5/窗口激活刷新；属性列/缩略图懒加载，禁止列举阶段批量打网络 | 不可达 UNC 2 s 内出错误态；可用 UNC 可浏览/预览/打开；UI 不阻塞 |

### 11.2 M6 FTP / SFTP / 虚拟文件夹

| 编号 | 任务 | 要点 | 验收 |
| --- | --- | --- | --- |
| T6.1 | 位置提供者抽象 + 虚拟文件夹 | 在 `ui/workspace.rs` 引入统一位置类型（本地 `PathBuf` 快路径保留；归档复用 `ArchiveCtx`；新增 `RemoteCtx` / `VirtualCtx`），统一 dispatch：列举、进入/返回、面包屑、历史、标签页快照、刷新、预览选择；提供者先只读（`list` + `stat`/`read`），写操作显式返回只读错误。虚拟文件夹范围：系统虚拟位置（此电脑、WSL 伪卷、最近/收藏、保存的搜索/标签集合）+ 用户自定义虚拟文件夹（保存的查询/标签聚合/固定路径集合），侧栏统一入口、只读展示 | 现有本地/归档/此电脑/WSL 全部行为与单测不回退；mock provider 单测覆盖进出/快照/只读拒绝 |
| T6.2 | SFTP 后端 | 对比 `russh`/`russh-sftp`（纯 Rust、无 OpenSSL 运行时）与 `ssh2`（成熟、需 libssh2/OpenSSL 构建），按 Windows 打包体积/构建复杂度拍板；支持密码 + 私钥、host key 校验；后台 executor 阻塞 IO + cancel 断连；目录列表 TTL 缓存；文件预览下载到临时缓存并限制大小 | 本地 loopback SFTP 测试服务可连接、列目录、进出目录、预览文本/图片；鉴权失败/超时提示清晰不卡 UI；凭据不落明文 |
| T6.3 | FTP / FTPS 后端 | 被动模式、二进制传输、UTF-8 路径、MLSD 优先回退 LIST；显式/隐式 TLS 可选；连接/读写超时；地址栏支持 `ftp://host/path` 直接打开 | 本地 loopback FTP 测试服务可浏览/进出/预览；断线重连提示；上传/改名/删除后置不做 |
| T6.4 | 连接管理与凭据 | 侧栏「网络位置」分组 + 连接管理器（协议/主机/端口/用户名/密码或私钥/TLS/根路径/备注/测试连接）；凭据存 Windows Credential Manager（prefs 只存元数据）；支持编辑/删除/快速连接；主机指纹变更警告 | 重启后连接保留；凭据不明文落盘；删除连接清理凭据 |
| T6.5 | 与现有面板联动（只读首期） | 双栏可一侧本地一侧远端（跨栏复制/移动后续接传输引擎，先禁用写）；预览走临时缓存；搜索限当前远端目录、不混入本地索引；远端隐藏本地专属右键项（Shell 属性、拖出、归档等） | 远端只读浏览/预览/复制路径可用；本地专属动作明确禁用或提示 |

### 11.3 顺序与依赖

`T5.1 → T5.2 →（HDD 实测证明有必要才做）T5.3 → T5.4 → T6.1 → T6.2/T6.3 → T6.4/T6.5`

- T5.1 是闸门：HDD 实测若不慢，直接关闭 T5.3，避免为流式而流式。
- T6.1 是 FTP/SFTP/虚拟文件夹的共同前置；先做只读，写回/上传/回收站等远端写操作留到下一阶段。
- 测试数据统一放仓库外 `D:\build\findx2-hdd-bench`（或 E 盘），跑完删除，遵守仓库 staging 清理约定。

### 11.4 二期进度追踪

| 任务 | 状态 | 说明 |
| --- | --- | --- |
| T5.1 HDD 基线 | ✅ | D20k/D100k 冷/热与瓶颈拆分已写入 `FILE-PANEL-BASELINE-2026-12.md`；冷态瓶颈是 NTFS 大目录首次索引扫描，热态 HDD 与 SSD 同量级 |
| T5.2 批量枚举快路径 | ✅ | 已实现自定义 Win32 批量枚举并等价单测；release 实测无收益（100k 91.40 vs 90.96 ms），已回退，保留结论不再引入 |
| T5.3 慢盘/网络流式列举 | ✅ | 仅 HDD/可移动/网络或环境变量强开；HDD 100k 热态首批 2048 项 11.7 ms（全量 102 ms），冷态首批 17.5 s（`read_dir` 首次打开阻塞，非流式能破）；SSD 零回退 |
| T5.4 网络盘/UNC 适配 | ✅ | 2 s 可取消探测；流式分批；跳过网络路径 Shell 属性批量读取；watcher 不监听 UNC；真实 SMB 共享现场验证待有可达环境时补 |
| T6.1 位置提供者 + 虚拟文件夹 | ✅（首期只读） | `remote/virtual_folders.rs` 模型 + `findx-virtual:` 地址；内置「最近访问」+「保存当前本地目录」固定路径集合 + 标签/保存查询路由模型；侧栏分组、地址栏单级面包屑、历史/上下级/刷新/标签页快照复用 Directory 分发；只读写闸门拦截。局限：自定义集合的编辑/多选增删 UI 未做（目前一键保存当前目录为单品集合），标签/保存查询仅路由骨架（侧栏标签可打开平铺、保存查询写入搜索框）；此电脑/WSL 等系统位置沿用既有侧栏入口 |
| T6.2 SFTP 后端 | ✅（核心可用） | `russh`（ring）+ `russh-sftp`；密码 / 私钥（含口令），超时包裹整会话；主机指纹 TOFU 写 `%LOCALAPPDATA%\findx2\known_hosts`，指纹变更拒绝并提示；目录 8 秒 TTL 缓存、刷新显式失效；预览下载到 `%TEMP%\findx-remote-cache`（预览 32 MB / 打开 256 MB 上限，原子落盘）；后台线程不阻塞 UI。验证：超时单测 + `test.rebex.net` 公共只读账号联网冒烟通过（ignored 手动测试）；未做独立可取消句柄（超时即取消关闭会话） |
| T6.3 FTP/FTPS 后端 | ✅ | 被动模式、二进制、UTF-8、`MLSD` 优先回退 `LIST`（POSIX/MLSD/DOS 解析）；`ftp://` 与显式 TLS `ftps://`（默认 21，公共 CA 根，不支持自签名/隐式 990）；连接/读写超时；地址栏和远程对话框均可直连；回环 FTP 集成测试覆盖列目录/进出子目录/读文件/上限拒绝。局限：FTPS 回环 TLS 握手未自动化（无本地证书夹具），断线自动重连提示未做（失败信息原样展示） |
| T6.4 连接管理与凭据 | ✅ | 侧栏「网络位置」分组（点击打开、⋯编辑、＋新增）、620px 连接对话框（协议/主机/端口/用户名/密码或私钥/根路径/测试连接/保存并打开/删除）；prefs 只存元数据；密码/私钥口令写 Windows Credential Manager（keyring `findx2-remote`），删除连接清理凭据；空密码编辑保留旧凭据；主机指纹变更警告；地址栏快速连接。局限：仅显式 TLS，未提供自定义 CA/指纹手动比对界面 |
| T6.5 面板联动（只读） | ✅（首期只读） | 远端/虚拟位置进入/上级/历史/刷新/面包屑/地址栏；顶部搜索只筛选当前只读列表、不进入本地索引；预览走临时缓存并跳过本地全文/PDF/docx/表格预取，打开远端文件下载到缓存后交系统；复制路径等只读动作可用；修改/删除/新建/粘贴/拖入/双栏发送/Undo/QuickLook 本地专属项均按只读拦截提示；双栏可在主栏打开远端后开启双栏得到「一侧本地一侧远端」，副栏支持远端列表/进出/刷新/TTL 缓存，不支持副栏独立搜索/虚拟文件夹。验证：`cargo test -p findx2-gui-native --lib --offline` 572 通过 / 15 ignored（含手动联网 SFTP 冒烟）、`cargo check --bin` 通过 |
| T7.1 S3 协议模型与依赖接入 | ✅ | `RemoteProtocol::S3`（`s3://bucket/prefix`）；`RemoteConnection` 新增 `s3Endpoint` / `s3Region` / `s3PathStyle`（serde default 兼容旧 prefs，Access Key ID 存 username 元数据，不写入 URL）；Secret Access Key 与可选 Session Token 分存 Windows Credential Manager（`connection:<id>` 与 `connection:<id>:session-token`）；依赖 `aws-sdk-s3 = 1.166.0`（`default-features = false`, `rt-tokio` + `rustls`），工作区 `rust-version` 随 SDK 要求升至 `1.94.1` |
| T7.2 S3 只读后端 | ✅ | `remote/s3_backend.rs`：ListObjectsV2（prefix + delimiter 模拟目录、CommonPrefixes/Contents、ContinuationToken 分页，上限 200 页）；过滤目录占位对象/`key == prefix`；HeadObject 校验大小上限后再 GetObject；独立 tokio runtime + SDK TimeoutConfig + 外层硬超时；403/NoSuchBucket/InvalidAccessKeyId/SignatureDoesNotMatch/Region/时钟偏差/连接失败/超时均映射中文提示；目录 8 秒 TTL 缓存与预览/打开缓存复用既有 `remote` 管线 |
| T7.3 S3 面板联动与配置 UI | ✅ | 网络位置对话框新增「SFTP / FTP / FTPS」与「S3 / 兼容对象存储」模式切换；S3 字段：地址 `s3://bucket/prefix`、Endpoint（留空 AWS）、Region、Access Key ID、Secret Access Key、Session Token（可选，编辑时预填掩码，留空保存即清除）、Path-style 开关；测试连接携带 Session Token；侧栏显示 S3 标记；只读闸门、当前前缀筛选、预览临时缓存（32 MB）、打开下载（256 MB）、双栏远端侧与远端面包屑全部复用既有远端管线 |
| T7.4 S3 测试、文档与提交 | ✅ | 回环 S3 兼容 mock 覆盖：ListObjectsV2 分页/CommonPrefixes/占位对象过滤、HeadObject 超限拒绝且不触发 GetObject、403 映射、请求超时、SigV4 Authorization 与 Session Token 头、公开 `list_directory_cached`/`read_file`/`download_to_cache`/`test_connection_with_token` 管线与缓存命中；验证：`cargo test -p findx2-gui-native --lib --offline` 580 通过 / 15 ignored、`cargo check --bin` 通过 |
| T8.1 本地云盘同步根发现 | ✅ | 新增 `local_locations.rs`：通用读取 `HKLM\...\Explorer\SyncRootManager`（按当前用户 SID 过滤 `UserSyncRoots`，解析 `DisplayNameResource` 间接字符串），自动覆盖 OneDrive、WPS 及其他 Cloud Files 客户端；OneDrive/WPS 未注册时回退各自用户配置；路径去重、同名标号、OneDrive/WPS 排序；侧栏新增「云盘」分组，本地云盘根直接走现有本地目录/预览/只读链路 |
| T8.2 WSL / Linux 侧栏入口 | ✅ | WSL 发行版优先读 Lxss 注册表（默认发行版置前，缺失回退 `wsl.exe -l -q`）；侧栏新增「Linux」分组，列出全部已安装发行版（含未建 FindX 索引的），「此电脑」不再重复显示 WSL；WSL UNC 跳过 2s 网络探针，冷启动交给 `read_dir` 等待与流式列举 |

### 11.5 M7 S3 / S3 兼容对象存储（只读首期）

- **覆盖范围**：AWS S3、MinIO、Cloudflare R2、Backblaze B2 及阿里 OSS / 腾讯 COS 等提供 S3 兼容 Endpoint 的服务；通过 Endpoint + Region + Path-style 开关接入。
- **模型**：地址 `s3://bucket/prefix`；连接元数据保存 endpoint/region/path-style/bucket+prefix；Access Key ID 属于非敏感标识存 prefs 的 `username` 字段，Secret Access Key / Session Token 仅存系统凭据库；支持临时凭据（Session Token）。
- **只读限制**：首期不支持上传/删除/改名/新建目录/Multipart 分片上传；不支持匿名（未签名）访问公共 bucket；不自动探测 Region；不提供自定义 CA/忽略证书校验（本地 MinIO 可用 `http://` 或受信任证书的 `https://`）；虚拟主机风格 Endpoint 仅按 SDK 规则生成；大前缀目录会一次性拉完分页（最多 200 页）后排序展示，尚未接入流式目录列举。
- **验证记录**：`cargo test -p findx2-gui-native --lib --offline` → **580 passed / 0 failed / 15 ignored**；`cargo test ... remote::` → 20 passed / 1 ignored；`cargo check -p findx2-gui-native --bin findx2-gui-native --offline` 通过。未使用真实云账号做联网实测（无凭据），以本地回环 S3 兼容 mock 验证 SDK 请求/签名/分页/错误路径。
- **后续可选**：对象存储写入/上传（Multipart、进度与取消）、匿名公共桶、S3 流式分页列举、WebDAV、OneDrive/WPS 本地同步目录自动发现与占位文件保护。

### 11.6 M8 本地云盘与 WSL / Linux 入口（2026-12-17 补齐）

- **通用机制**：Windows 本地「云盘」本质是 Cloud Files API 注册的同步根（目录可能带云占位符/ReparsePoint）。`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager` 统一登记提供方、显示名与按 SID 存储的本地根路径；FindX 直接读取它，因此 OneDrive、WPS云盘以及后续安装的其他 Cloud Files 客户端会自动出现在侧栏「云盘」分组，无需逐个写死。
- **回退发现**：未写入 `SyncRootManager` 的旧客户端，OneDrive 回退环境变量 + `HKCU\Software\Microsoft\OneDrive\Accounts`；WPS 回退 `HKCU\Software\Kingsoft\wpscloud\usercenter\*` 的 `wpsDrivePersonalRoot`。只展示真实存在且当前用户可访问的目录，按规范化路径去重；多个同名账号显示 `名称 (2)`。
- **浏览语义**：云盘根直接作为本地目录进入现有文件面板，读取列表/属性走 `FindDirInfo` 元数据，不会主动读取占位文件内容；目录根为 ReparsePoint 时 `canonicalize` 保持原路径（已在真机 OneDrive/WPS 根验证）。需要下载占位文件时由系统 Cloud Files 客户端按访问触发，与资源管理器一致。
- **WSL / Linux**：读取当前用户 `Lxss` 注册表（默认发行版优先），失败回退隐藏窗口 `wsl.exe -l -q`；侧栏「Linux」分组列出全部发行版（含未建 FindX 索引的 Ubuntu、docker-desktop 等），「此电脑」自动过滤 WSL 避免重复；WSL UNC 沿用网络流式列举但跳过 2s 网络探针，冷启动由 `read_dir` 等待。
- **验证**：`cargo test -p findx2-gui-native --lib --offline` → **585 passed / 0 failed / 16 ignored**；`cargo check -p findx2-gui-native --bin findx2-gui-native --offline` 通过。真机（MACT-HOME）探测到 `OneDrive - 个人`、`OneDrive - 飞鸟科技`、`WPS云盘`、`\\wsl.localhost\Ubuntu`、`\\wsl.localhost\docker-desktop`；截图机（MZ）确认 `SyncRootManager` 的 OneDrive/WPS 注册与 Lxss 两项发行版，OneDrive/WPS 根目录 `GetFinalPathNameByHandleW` 返回原路径且列举不触发下载。
- **边界/未做**：不支持仅以 COM Shell 命名空间暴露且没有本地目录的云位置（无真实目录无法复用本地预览/复制/搜索链路）；不主动维护占位文件（离线可用性、固定/释放空间、右键菜单仍由原云盘客户端负责）；未做云盘账号切换/隐藏入口设置，也未做连接建立后的运行中热刷新（当前启动时发现，重启后更新）。