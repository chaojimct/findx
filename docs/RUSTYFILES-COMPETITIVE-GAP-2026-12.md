# rustyfiles 深度对标：核心竞争力与 FindX 文件面板差距（2026-12）

> 研究对象：<https://github.com/gelenmedya/rustyfiles>（MIT），`main` @ `efb5f6c`，2026-12-16，Cargo 版本 1.3.0-beta.1，GitHub 12.7k stars / 746 forks / 3,680 commits / 589 issues / 164 PR。
> 口径：浅克隆源码逐模块读（`crates/` 16 个 crate、1,025 个 `.rs`、约 44.4 万行、可数 `#[test]` 6,572 个），再逐项核对 `crates/findx2-gui-native` 现行代码（行号以 2026-12-16 工作区为准）。
> 旧文 `RUSTYFILES-BORROWABLES-2026-12.md` / `RUSTYFILES-FILE-PANEL-UX-2026-12.md` 仅作历史记录，结论以本文为准。

## 0. 一句话结论

**rustyfiles 的竞争力不是"功能多"，而是把文件管理器最慢、最容易卡死用户的几件事全部自研重写，每条都配"语义不确定就回退系统引擎"的保险和可复现的测速。**
12-08 那批借鉴主要是 **UI 表层**（QuickLook、剪切褪色、type-ahead、批量重命名、属性列、传输速率表……确实都落了地），但 **引擎层（目录列举、复制/移动、回收站、目录监听、目录大小）几乎原地未动**——这就是"看起来都有、用起来不完善"的来源。
我们的护城河在全盘索引 / 全文 / OCR / 拼音 / Office 版式预览 / AI·MCP；文件面板该补的是 **操作引擎 + 实时性**，不去追他们的桌面壳层和 49 国语言。

## 1. rustyfiles 的核心竞争力（代码级）

### 1.1 硬承诺"永远不等磁盘"：UI 线程零 I/O 是架构不变量

| 机制 | 代码 | 公开实测（README） |
| --- | --- | --- |
| 目录列举流式分批 | `rf-win/src/listing.rs::list_dir(dir, 512/4096, cancel, on_batch)` → `rf-app folder_view.rs` 的 `Msg::Batch` | 10 万项目录 101 ms（后台态）/ 237 ms（冷启）；资源管理器 1.15 s |
| 最终排序在列举线程算好 | `Msg::View(View)`（注释：keeps big sorts off the UI thread） | UI 只做发布 |
| 目录变化实时跟随 | `rf_win::watch::watch_dir_changes(dir, 150 ms, …)` / `DirWatch` | 1000 文件/秒改名时 ~750 ms 跟上；UI 线程每次更新 7–8 ms；选区/光标保持 |
| 帧预算可度量 | `ui_stall.rs` 10 ms tick、`RUSTYFILES_TRACE_LIVE`、`GPUI_FRAME_LOG` | 7.7 s 滚动+改名：帧成本 median 2.1 / p95 4.6 / p99 7.9 ms |
| 网络盘 2 秒判死活 | `rf-win/src/netprobe.rs` | 不等 SMB 21 秒超时 |
| 重预览独立进程 | DirectLook（`rf-app/src/look/` 独立 exe，可被 Explorer 复用） | 重视频不压主进程 |
| GPU 饱和切 CPU 渲染 | 自维护 `gpui-pre-windows` fork | 不闪 |

关键不在单点，而在所有决策都以"UI 线程不做 I/O、大排序不上 UI、分批可见、选区稳定"为准绳。

### 1.2 自研慢路径引擎：只在语义完全一致时用，否则回退系统引擎

| 子系统 | 做法 | 关键细节 |
| --- | --- | --- |
| fastcopy（110 KB） | CopyFile2 多文件并发（带属性/时间戳/ADS） | 按盘型定并发：HDD/USB 1、网络/未知 2、SATA SSD 4–8、NVMe 16（含 DRAM-less 实测）；小文件分散写不同目录（同目录锁 3,400/s → 6,500/s）；覆盖=先写临时名再原子换入；journal（fsync）+ 恢复 + 重校验；暂停/限速/字节级进度走 CopyFile2 回调；同卷移动=rename、跨卷=复制校验后删源；链接/联接/失败项交回 shell（可提权）。10k 小文件 1.0 s vs 资源管理器 17 s |
| fastrecycle（62 KB） | NTFS 下直接按回收站格式 `$R<6><ext>` rename + `$I` 元数据 | 仅固定 NTFS + 已有 bin + 容量够时走，其余交回 shell；Explorer 可正常列出/还原/清空。README：20k 文件 0.02 s vs 2.3 s（代码注释说旧 shell 引擎要 47 s） |
| fastdelete（11 KB） | 并行永久删除 | 失败项交回 shell |
| foldersize（50 KB） | 共享 worker 池、低于正常 CPU 优先级、round-robin | 小目录不排在巨型目录后面；I/O 不降档；不跟重解析点 |
| duplicates（29 KB） | size → 64 KB BLAKE3 → 全量 BLAKE3 | 云占位不下载；HDD 单读者 / SSD 四读者 |
| nameindex（99 KB） | SoA 9 字节/项 + 名字去重表 | 4.8M 项 / 49 万名字 / 61 MB；搜索先匹配"不同名字"再取条目（全核、ASCII 免分配）；`usn.rs` 用 `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL`（免管理员）启动时只重列变过的目录（C 盘 0.2 s vs 全走 30 s）；删除用 REMOVED 位不回溯 |
| search（15 KB） | rayon 专用池、后台优先级 | 结果分批流式 |
| thumbs / propcols | IShellItemImageFactory + 磁盘缓存；IPropertyStore 任意属性列 | 读完一次性排序，避免边读边跳；thumb 线程进后台模式 |
| 归档 | `rarchive`（自研，RAR 10× UnRAR）+ zip/7z/tar/ISO | ZIP/7z/tar 内可增删改 |

统一公式：**激进重写慢路径 + 语义不确定回退系统引擎 + 内置测速可复现**。

### 1.3 功能面：以 Files 为清单做到"Explorer 替代+"

- **浏览**：标签页可拖排/拖出成窗/钉住/命名/命名会话；双栏 + 双栏比较（含内容比较，Shift+F2）；Details/Grid/List/Column/Photos/紧凑、分组、多列排序；预览栏；颜色标签；Shelf；库/相册/此电脑设备等虚拟文件夹；网络共享 + FTP + SFTP；Git 状态列；目录大小"点一下才算"且跨重启记忆（可显示占用磁盘大小）；treemap + 重复文件。
- **文件操作**：撤销/重做覆盖 rename/copy/move/回收站/扁平化/整理规则整批；批量重命名（查找替换/正则/计数器/大小写/前后缀，预览 + 冲突高亮，两阶段交换）；粘贴文本/图片成文件；完整 Explorer 右键菜单（Send to、打开方式、显示更多选项）；双向拖放（Explorer/桌面/浏览器/Outlook）；快捷键"发送到另一栏"。
- **整理规则**：条件（名称/扩展名/类别/大小/年龄）→ 动作（移动/模板建目录/重命名/回收）；手动运行逐步预览、可撤销；自动运行默认关。
- **Windows 集成**：设为默认文件管理器（Win+E、此电脑、回收站）；接管其他应用打开/保存对话框（带 pin 起始目录）；`/select,` 与 `shell:` 路径；Mica/深色/系统强调色；地址栏直接跑 `cmd`/`powershell`/`code .`。
- **搜索**：全盘名字索引毫秒级；Alt+Space 快速搜索（应用/文件/书签/系统设置，常用优先 + 上次同字母选择优先）。
- **其他**：49 语言（跟系统）、快捷键全可改、RTL；DirectLook 查看器（图片/视频/音频/文本代码/归档/PDF/CSV/字体/hex/邮件/Markdown/对比）；Ferry（QUIC 局域网 AirDrop 式互传，可续传+测速）；HyperDownload 插件；格式转换；HyperGlass + Dock + 桌面（实验）。

### 1.4 工程与信任：把"我们更快"变成可复现的事实

- **测试**：可数 `#[test]` 6,572 个（README 自称 4,000+）；`docs/design/` 16 篇设计文档；规则放 `rf-core` 纯函数 + 单测，窗口只渲染；"默认行为一个像素都不变，只加开关"；默认值不写配置。
- **测速**：设置页内置 Speed test，`rf-win/src/bench.rs` 用 `PrintWindow` 抓其他文件管理器窗口画面判"列表静下来"，同法产出官网数字——用户在自己机器上可复现；覆盖打开目录/新标签/搜索/预览/复制/删除/解压。
- **反馈闭环**：修完请报告者验证再关；589 issues / 164 PR。
- **分发与信任**：MIT；无遥测；Velopack 静默更新；SignPath 签名（等待中，公开说明）；winget / Scoop / SourceForge / 便携包 / ARM64 / macOS beta。
- 自述"AI 写大部分代码，人决定什么能上"——竞争力来自验证体系，不是代码量。

### 1.5 规模

`rf-app` 303 文件 / 184,485 行 / 1,911 test；`rf-win` 418 / 142,924 / 2,804；`rf-core` 58 / 22,995 / 585；`rustdecoder` 88 / 29,624 / 327；其余 12 个 crate 合计约 6.4 万行 / 945 test。

## 2. FindX 文件面板：现在到底有什么（2026-12-16 代码核对）

总量：`crates/findx2-gui-native` 约 68,243 行、113 个 `.rs`、524 个 `#[test]`；全仓 18 个 crate 155,151 行、1,326 个 `#[test]`。同源栈：我们 `gpui-kit = "=0.9.1"`，他们 `= "0.9.0"` + 自维护 `gpui-pre-windows` fork（支持 GPU/CPU 切换）。

### 2.1 已接线、能用的（12-08 之后确实落了地）

| 项 | 代码 | 备注 |
| --- | --- | --- |
| 搜索 / 目录 / 占用 三模式 + 标签页 + 工作区恢复 | `ui/workspace.rs` | 路径+活动标签持久化 |
| 双栏 | `ui/dual_pane.rs`（355 行） | 有导航、互发复制/移动；无拖拽、无比较 |
| Space QuickLook 浮层 + Ctrl+I 预览栏 + 命中列表 + 压缩包条目预览 | `main_window_quicklook.rs`、`quicklook_window.rs`、`archive_entry.rs` | Office 版式预览是我们的强项 |
| 剪切褪色 / type-ahead / 批量重命名 / 整理规则 / 撤销 / 回收站删除 / 新建文件夹 | `browser_table.rs`、`typeahead.rs`、`findx2-actions::{batch_rename,organizer}`、`file_actions.rs` | Undo 仅 4 类；无重做 |
| 属性列 5 个（尺寸/时长/比特率/作者/拍摄时间） | `property_columns.rs` + `browser_table.rs` | IPropertyStore 真实现；固定列；有"已读取 N/M" |
| Shell 缩略图 | `shell_thumb.rs` | IShellItemImageFactory；32 px；2048 上限；未命中回退 Lucide 图标 |
| Shelf / 地址栏命令 / 命令面板 / 40 条可改快捷键 | `shelf.rs`、`address_commands.rs`、`command_palette.rs`、`keybindings.rs` | |
| 传输速率三条规则（4 s 窗口 / 1.5 s 停滞 / 100 h ETA） | `transfer_progress.rs` + `file_actions.rs` | 已接状态条 |
| ui 卡顿探针 / 图片缓存字节预算 / 线程后台模式 | `ui_stall.rs`、`async_image.rs`、`shell_thumb.rs` | 12-08 借鉴的三条已落地 |
| 应用内测速 | `bench.rs` + `ui/speed_test.rs` | 只测 `read_dir` 取名字的 枚举/过滤/排序 三段 |
| 拖入外部文件 + 应用内拖拽；列表/图标两视图；目录内筛选（递归、`tag:`、后台防抖 80 ms） | `workspace_pages.rs`、`workspace.rs`、`browser_table.rs` | |

### 2.2 有模块但"半成品"

| 项 | 现状（代码事实） | 差在哪 |
| --- | --- | --- |
| 双栏 | 355 行轻量行列表，只有 navigate + send_from_main/to_main | 无拖拽互发、无 Shift+F2 两栏比较（含内容）、无独立筛选/排序/视图、无每栏状态 |
| 撤销 | `UndoEntry::{Rename,Move,Copy,NewFolder}`，32 条，无 redo | 删除、整理规则整批、回收站还原都不进栈 |
| 属性列 | 固定 5 列 | 无列头右键 chooser（IPropertyStore 通道已通，扩任意 PROPERTYKEY 成本很低） |
| 压缩包 | `archive_tree` 只被 `main_window_media.rs`（Space 预览）使用 | 目录页不能把 zip 当文件夹进出/面包屑；不能改名/删除/添加 |
| 应用内测速 | `bench::run` 只 `read_dir` 名字 + `to_lowercase().contains` + sort | 不测真实 `list_with_hidden`（metadata/DTO/排序/UI 发布），不测复制/删除/预览，无对照 |
| 批量重命名 | find/replace + prefix/suffix + counter + case；两阶段交换正确 | 无正则 |
| 图标视图 | `BrowserViewMode::{List, Icons}` | 无 Details 多列/分组/Column/Photos/紧凑；无多列排序 |

### 2.3 没有的（对标缺项）

- 目录列举流式渐进（等全量 `Vec` 才发布；100,000 项硬截断）
- 目录实时监听（`notify::` 在 GUI 只有通知 crate；无 `ReadDirectoryChangesW`/watcher；目录缓存仅 4 个，外部变更要 F5）
- 真正的复制/移动引擎（见 2.4）
- 重做；撤销删除
- 双栏比较；重复文件查找；Git 状态列；库/相册/此电脑设备等虚拟文件夹；FTP/SFTP
- 完整 Shell 右键菜单（只有自绘 `build_file_context_menu`；无 IContextMenu / 打开方式全量 / 发送到 / 显示更多选项）
- 拖出到资源管理器/其他应用（无 `DoDragDrop`；只有入向 `ExternalPaths` + 应用内 `FileDragPayload`）
- 粘贴文本/图片成文件、格式转换
- 全局 Alt+Space 快速搜索（无 `RegisterHotKey`；`native_tray.rs` 注释明确 "No global hotkey"）
- 默认文件管理器接管（Win+E / 打开保存对话框 / `shell:` 路径 / `/select`）
- 49 语言（中文单语）；命名会话（只有恢复路径+活动标签）
- 预览 300 ms HOLD、preview trace、frame log 入口

### 2.4 引擎层差距（最硬的一条）：我们的复制 / 移动

`browser.rs::operate`（L295–470）代码事实：

- 单线程、1 MB 缓冲 `File::read`/`write_all` 循环；NVMe 上跑不满（对面 16 并发）。
- 目标存在即失败："目标已存在；不会覆盖或合并"——没有替换 / 跳过 / 保留两者；冲突无法一次列全让用户选。
- 跨卷目录移动直接拒绝："跨卷目录移动未执行……请先复制并核对；同卷目录移动可用"。
- 进度按**顶层源条目**记账（`done_bytes.fetch_add(source.stamp.size)`）：4 GB 大文件在完成前没有字节级进度；取消只能在 1 MB 块间生效。
- 只保留 mtime/atime；不带创建时间、属性、ADS；每个文件 `sync_all()` 落盘（正确性取向，10k 小文件会非常慢）。
- 无 shell 回退/提权；无暂停 / 限速 / 校验 / 续传。
- 回收站走 IFileOperation 逐项处理（对面 fastrecycle 20k 文件 0.02 s；代码注释称旧 shell 引擎 20k 约 47 s）。

另外，目录列举侧还有三处 UI 线程成本（`ui/workspace.rs`）：`apply_workspace_rows` 在 UI 线程 `sort_rows_for_spec` + `rows.clone()` + 全量 `paths.clone()`；`browser.rs` 默认排序用 `a.name.to_lowercase().cmp(&b.name.to_lowercase())`（每次比较分配两个 String）；行结构是宽 `SearchHitDto`（带 snippet 等空字段）。

### 2.5 旧的 9 条"下一步"兑现率（自查）

| # | 项 | 状态 |
| --- | --- | --- |
| 1 | 预览 HOLD 300 ms | ❌ |
| 2 | 预览 trace | ❌ |
| 3 | Shell 缩略图 | ✅ |
| 4 | Windows 属性列 | ◐ 5 个固定列 |
| 5 | 文件操作速率表 | ✅ |
| 6 | 撤销栈 | ◐ 4 类、无重做 |
| 7 | 压缩包当文件夹 | ◐ 只在 Space 预览 |
| 8 | 应用内速度测试 | ◐ 简化版 |
| 9 | 外部 QuickLook 管道 | ❌（未做，也不必优先） |

→ 9 条里 4 条半/全落地，全在 UI 层；引擎层 0。

## 3. 差距分级与行动建议

### P0（决定"卡不卡、敢不敢用"）

| # | 差距 | 对标 | 落点 | 验收 | 量级 |
| --- | --- | --- | --- | --- | --- |
| 1 | 目录打开非流式 + UI 线程整表 | 512/4096 分批 → UI 增量；最终排序在列举线程；行 9 字节 SoA | `browser.rs::list_stream`：首屏 ≤ 50 ms 先见前 200 项（`FindFirstFileExW` Basic+LargeFetch 或保持 read_dir）；分批 channel → `apply_workspace_rows`；`sort_rows_for_spec` 挪后台 + 预计算 lower 键；轻量 `DirRow` 替代宽 DTO；去掉 UI 线程 `rows.clone()`/`paths.clone()` | 5 万项目录首屏 < 100 ms；切目录不再冻结上一屏；10 万项滚动 p99 帧 < 16 ms | M（2–3 天） |
| 2 | 无目录监听 | `watch_dir_changes(dir, 150 ms)`，选区/光标保持 | `ui/workspace.rs` 每目录一个 watcher（150 ms 防抖）；变更后重列该目录并按 name+size+mtime diff，保留 selected 与滚动位置；外部建/改名/删 ≤ 1 s 可见 | 外部 1000 次/秒改名 5 s，列表 ≤ 1 s 跟上、选区不跳 | S–M |
| 3 | 复制/移动引擎 | CopyFile2 并发 + 盘型线程 + 冲突三选一 + journal 续传 + 校验 + shell 回退；跨卷 copy→verify→delete | **v1** 冲突三选一（替换/跳过/保留两者，一次列表）+ 字节级进度 + 跨卷目录移动 + 失败项交 `IFileOperation` 重试；**v2** 按盘型并发（HDD 1 / SSD 4–16）+ 小文件分散；**v3** journal 续传 + 抽样校验 | 10k 小文件 C:→E: ≥ 5× 资源管理器；4 GB 单文件有字节进度可暂停/取消；冲突三选一 | L（v1 M / v2 M / v3 L） |
| 4 | 回收站 / 删除 | fastrecycle `$R/$I` 直改；撤销含回收站还原；redo | 先把 `$R` 路径记入撤销 → 支持撤销删除 + 补 redo；再评估"固定 NTFS + 已有 bin"快路径（严格前置条件 + shell 回退） | 20k 文件回收站 ≤ 0.5 s；Ctrl+Z 还原；Explorer 能清空/还原 | M |
| 5 | 预览 HOLD + trace | 选中后停 300 ms 再解析；trace 打时间线 | `preview_active_selection` 前加 300 ms 定时器（选择变化即重置）；`FINDX_PREVIEW_TRACE` 打点 选中→占位→文本→完成 | 上下键快翻 20 项只解析最后停住的一项；trace 可看 | S |

### P1（把已有模块补深，2–4 周）

| # | 项 | 现状 → 目标 | 量级 |
| --- | --- | --- | --- |
| 6 | 双栏补深 | 两栏比较（Shift+F2，先做列表标记，再异步内容比较）；"复制/移动到另一栏"快捷键；拖拽到另一栏；每栏独立筛选/排序 | M |
| 7 | 归档即文件夹 | 把 `archive_tree` 从 Space 流程抬进目录页：虚拟路径（面包屑 `a.zip / dir`）、进出、与预览/搜索路径映射；写回（改名/删除/添加）后置 | M |
| 8 | Shell 右键菜单 | `IContextMenu` 后台加载，挂进自绘菜单"显示更多选项"；Shift+右键经典菜单；保留现有自绘项 | M |
| 9 | 拖出 | 入向 `IDropTarget` 已有；补 `DoDragDrop` 出向（CF_HDROP），可拖到 Explorer/桌面/浏览器 | S |
| 10 | 属性列 chooser | 列头右键 → 任意 Windows 属性列（IPropertyStore 已通；常用 10–15 个即可） | S–M |
| 11 | 视图 | 多列排序（Shift+点列头）；分组（类型/日期/大小）；Photos/紧凑视图按实际需求排期 | M |
| 12 | 重做 + 撤销栈 UI | `UndoEntry` 加 redo 栈 + "历史"列表；整理规则整批入栈 | S |
| 13 | 目录大小按需 | 索引覆盖不到的卷：大小列显示"计算" → 后台 round-robin worker（低 CPU 优先级）→ 跨重启缓存 | M |
| 14 | 速度数字可复现 | bench 升级为真实端到端（`list_with_hidden` + 发布 + 渲染）、冷/热、内存；可存基线 | S–M |

### P2（有余力再做 / 战略取舍）

重复文件查找（三级过滤可借鉴）、Git 状态列、粘贴文本/图片成文件、格式转换、Alt+Space 全局搜（需注册热键 + 常驻托盘）、默认文件管理器接管（COM CLSID 劫持打开/保存对话框，风险高）、FTP/SFTP/虚拟文件夹、多语言。

## 4. 我们比他们强的（补短板时别丢）

1. **全盘索引检索**：MFT/USN 名称索引（整个磁盘毫秒级，不是"选一个根走一遍"）；FAT/无 USN 卷目录扫描；WSL 伪卷；tantivy 全文 + 片段 + PDF 框选；OCR；拼音首字母；`tag:` 进查询语法；布尔修饰符。
2. **Office 版式级预览**：xdoc-model 的 docx/pptx/xlsx 解析（pptx 98 KB、docx 80 KB、xlsx 43 KB）+ xdoc-gpui 原生渲染 + `pptx_layout` 版式；命中列表；PDF/CSV/MD/媒体。
3. **AI / 自动化面**：`findx2-mcp` 10 个工具、文件系统审批队列（超时 300 s、fail-closed、防路径穿越）、`findx2-notify` 通知总线、CLI/服务、`findx2-actions` 共享动作 crate（GUI/AI/CLI 同一份 organizer/rename/tags/recycle）。
4. **占用视图**：disktree 交互式 treemap + 索引分层 + `allocated` 物理占用；对面只有静态 treemap + 重复文件。
5. **跨平台**：linux/macos 后端、WSL agent；对面 Windows 11 only，macOS beta，Linux 计划中。
6. **栈同源**：gpui-kit 0.9.x 家族；他们的 gpui-pre-windows fork（GPU/CPU 切换）可评估照搬 patch。

## 5. 明确不做（避免范围蔓延）

- 桌面壳层：Dock / 桌面 / HyperGlass 背景 / 任务栏隐藏 / 启动盘（`dock/*`、`shell/*`、`rf-glass`）——与搜索器定位无关。
- Ferry / HyperDownload / rustdecoder（视频解码）/ rf-convert（格式转换）/ rf-shellguard 等独立产品线。
- 默认文件管理器接管与接管所有 Open/Save 对话框——注册表/COM 劫持面太大，与 FindX 服务+索引架构不匹配。
- 49 语言、完整 RTL——有真实海外用户后再投入。
- 不抄他们的 740 KB 单文件 `folder_view.rs`；保持我们现有模块拆分。

## 6. 核对口径

- 上游：`git clone --depth 1 https://github.com/gelenmedya/rustyfiles` @ `efb5f6c`（2026-12-16）；统计 `Select-String '#\[test\]'` / `Measure-Object -Line`。
- 我方：`crates/findx2-gui-native`、`crates/findx2-actions` 现行代码；行号以 2026-12-16 工作区为准。
- 临时克隆已删（`target/t-rustyfiles-research`）。

## 7. 落地状态回填（2026-12-17，按 `docs/FILE-PANEL-UPGRADE-PLAN-2026-12.md`）

| 计划项 | 状态 | 说明 |
| --- | --- | --- |
| T0 基线测速（真实 `browser::list_with_hidden`） | ✅ | `bench.rs` 真实链路；基线数字见 `docs/FILE-PANEL-BASELINE-2026-12.md` |
| T1.1 排序键预计算 / 分配收敛 | ✅ | `list_with_hidden` 单次构造 path/name + `sort_by_cached_key`；100k 128–129 ms |
| T1.2 目录列举流式分批 | ☐ P2 | 实测 100k 热列举 ~130 ms、5k ≤10 ms，收益仅慢盘/网络盘/超大目录，按用户决定降 P2 不做 |
| T1.3 目录监听实时跟随 | ✅ | 150 ms 防抖 watcher，外部变更自动刷新，选区/滚动保持 |
| T1.4 预览 HOLD 300 ms | ☐ 取消 | 用户明确说“这个不用搞” |
| T1.5 发布减负 | ✅ | 发布/排序移出重复成本 |
| T2.1 传输引擎 v1 | ✅ | 冲突三选一（替换/跳过/保留两者一次列全）、字节级进度、跨卷目录移动（复制校验后删源） |
| T2.2 传输引擎 v2 | ✅ | 按盘型并发（HDD 1 / SSD 4–16 等）、小文件分片/分散写、失败项处理 |
| T2.3 回收站撤销 + 重做 | ✅ | `UndoEntry` 接回收站还原、redo 栈；fastrecycle 直写 `$R/$I` 快路径未做（仍走 IFileOperation） |
| T3.1 属性列 chooser + 多列排序 | ✅ | 19 项属性列（按组勾选）、最多 3 键多列排序（Shift+点追加） |
| T3.2 双栏补深 | ✅ | 跨栏 Alt+C/M、拖放互发、Shift+F2 列表对比（名称/大小/时间，非内容哈希）、F6 焦点、独立筛选排序；右栏仍单选 |
| T3.3 归档即文件夹 | ✅ | zip 等压缩包内虚拟路径面包屑只读浏览 + 条目 QuickLook 预览；归档内写操作拦截，未做归档内增删改 |
| T3.4 Shell 右键菜单 | ✅ | 自绘菜单末尾「显示更多选项…」→ 真实 `IContextMenu` 扁平列出并可执行；子菜单文案去重与端到端点击验证未做 |
| T3.5 拖出到资源管理器 | ✅ | `DoDragDrop` + `SHCreateDataObject`（COPY 语义），`FINDX_DISABLE_OS_DRAG` 可关；真实拖放行为待手测 |
| T3.6 杂项 + `FINDX_TRACE_LIST` | ✅ | 列举状态收口为「N 项」，trace 打印各批条数与 UI 耗时 |
| 目录大小按需（P1 #13）/ 分组 / 重复文件 / 全局 Alt+Space 等 | ☐ 后置 | 未进本期范围 |
| M4 收尾 | ✅ | 基线复测已回填；`findx2-gui-native` lib 555 passed / 11 ignored、`findx2-actions` 72 passed / 3 ignored 等见提交记录；`#[test]` 650 目标未达（555），测试覆盖以功能单测为主 |
| 未兑现的旧 P0/P1 项 | ◐ | 流式列举、fastrecycle 直写、预览 HOLD 按用户决定不做；其余 P0/P1 功能项（监听、传输引擎、双栏、归档、Shell 菜单、拖出、属性列、重做等）已落地 |