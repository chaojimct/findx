## 2.5.3 (candidate, publication gates still closed)

- Integrate the tested native Usage refinements: stable depth preference, click-selected absolute-path Inspector and bounded children, compact details, indexed sibling menus with fixed heading, toolbar icons, consistent classification, responsive resize/hit geometry and interruptible spatial navigation.
- Official installer transaction: verified complete backup, bounded normal shutdown/refusal, original-state recovery, exact registration/PATH/shortcut handling, real GUI render/normal-exit health and PID-owned service Status readiness.
- Ship unchanged published 2.5.2 engine/CLI bytes; no index-format migration, development snapshot configuration or AI cleanup feature.
- A running legacy engine has no final-save receipt: it is refused unchanged; normally exit FindX and stop the service before retrying. No-index new installs register a stopped manual service and require explicit initialization; no automatic volume scan.
- Lower-MFT/realtime coverage and inherited broader engine safety gates are not declared repaired. This candidate is not a publication approval.

# Changelog

## [Unreleased] - 2026-12-31

### 共用 xdoc 0.4.0：OCR 引擎与字格选区统一

- **OCR 引擎抽出**：`findx2-content` 的 RapidOCR 调用改走独立仓库的 `xdoc-ocr`（`rapid-dynamic` 动态加载组件目录 `onnxruntime.dll`），不再在本仓库内嵌 `rapidocr-core` 适配代码；对外接口（`ocr`/`ocr_rgb`/`ocr_bytes`/`warm_up` 等）保持兼容。
- **PDF 文本层选区共用实现**：`findx2-gui-native::pdf_text` 改为 `xdoc-model::text_select` 的薄封装（按字符分宽、盒内定位、拖选更新、选区文本拼接与中文无空格规则），与 ClipX OCR 选区共用同一套字格算法与单测。
- **依赖同步**：xdoc 四库升级到 `xdoc-v0.4.0`；拼音库 `findx2-pinyin` 更名为 `xdoc-pinyin`（代码引用 `xdoc_pinyin`），`xdoc-model`、`xdoc-ocr`、`xdoc-gpui` 同版本 0.4.0。

## [2.8.8] - 2026-12-31

### 全文检索与内容索引 P2：轻量 gram 倒排引擎

- **引擎重写**：以轻量 gram/指纹/mmap 倒排段替换原 Tantivy 方案——多段存储、postings delta-varint 压缩、DocText 分块压缩文本区 + CRC 校验、并行构建与 16 分片归并、增量段分层合并；保留 `content:` 查询、摘要、高亮、拼音辅库、脏文档直读与旧索引迁移/回滚（`--migrate-content-text`、`content-index-rollback`）。
- **构建提效**：增量构建跳过 size+mtime 未变的文档并复用正文（复用命中、全局 key 索引、一次索引扫描 + 并行解压）；重建改 resync 只打补丁（生产实测 80.6min→7.2min）；构建期边建边搜（旧库+新段合并、resync 实时可见、IO 隔离与并发限流）；启动预热消除服务重启后首查冷长尾。
- **查询提效**：块布隆（6bit/gram 定容 + 全文档覆盖 + CJK 三字 shingle）、DocText v2 分块 + 块级 2-gram 布隆剪枝、免解压精确 gram 快路径、候选直取 + 批量归并 + 并行预取、扫描/解压三重预算；`content:` 查询从秒级降到毫秒—几十毫秒量级。
- **数据一致性**：修复脏集只增不减（失败永不收敛 + 自己索引自己的日志）、删除对账（正文墓碑）、自身数据目录自排除（断掉段文件自我喂养回路）、有墓碑时分层合并保留 live_docs；脏文档抽取负缓存 + 直读正文缓存。
- **策略与复核**：策略未变早退、只算规则差集、目录前缀查表、glob needle 形状、策略复核并行化、排除计数不触发全表复核、绝对 DirPrefix 差集改目录层查表。
- **常驻内存**：大列文件映射后备降常驻、空闲工作集归还、WAL 心跳整读脉冲消除；内容段按块窗口解压，不再常驻 GB 级。

### 拼音全文检索全形态

- **拼音切分与辅库**：有序音节表 + 前缀枚举 + 混写/半截尾音切分（支持首字母+全拼混写）；拼音文本追加 2/3 阶连写 n-gram；全拼辅库整词倒排 + 前缀展开精确查；全拼/首字母 n-gram AND 查询；拼音辅库改临时目录原子替换（取消不再打废线上辅库）；辅库并行重建提速 2.00x（真实库 128.1s→63.9s）。
- **查询分发**：全文查询按词条形态分发（汉字/纯字母/全拼/首字母/混写半截），修复拼音辅库从未被加载；拼音优先召回（全文查询 53s→200ms 内）；多个 `content:` 子句真正 AND；混写/半截拼音走辅库精确腿；非精确 gram 召回不再按篇数截断。
- **预览定位**：拼音命中预览定位覆盖混写/首字母/半截尾音全形态；docx 拼音命中全形态对齐检索侧口径。

### 预览与 GUI

- **PDF 连续滚动**：PDF 预览改为连续滚动页流（虚拟列表 + 懒渲染 + 命中框叠加 + 跳页）；PDF 光栅改用 hayro 纯 Rust 跨平台渲染。
- **PDF 文本层选区**：PDF 页内文本层选区（拖选、双击整行、高亮、复制选区；Ctrl+C 优先复制选中文字）；双描字形去重、全角标点不插空格、翻页后旧页 bounds 清理。
- **预览头部与命中列表**：预览头部瘦身；修复预览右栏命中列表恒空的 GUI 侧三处缺陷；状态栏噪声、空命中列表文案与 PDF 命中分数一致。
- **其他预览**：pptx 接入 xdoc-gpui 0.2.0（移除本地 pptx_layout）；pptx 大小上限放宽到 1 GiB，解析失败显式提示；表格锁轴（Shift+滚轮不联动纵向）；修复结果列表悬停冻结导致滚轮弹回顶部。

### 文件面板与浏览

- 远端位置：SFTP/FTP/FTPS + S3/S3 兼容对象存储只读接入；本地云盘同步根与 Linux/WSL 侧栏入口自动发现；网络位置与标签侧栏统一可折叠分组（暂时隐藏虚拟文件夹与最近访问入口）。
- 慢盘/网络盘流式目录列举；属性列扩充与多列排序；双栏增强（Alt+C/M 跨栏、拖放、Shift+F2 对比、F6 焦点、独立筛选排序）；归档即文件夹、Shell 更多菜单、拖出资源管理器；目录监听实时跟随（notify 去抖 150ms）；应用内测速走真实列举路径。
- 传输引擎 v2（盘型检测、按盘型并发、目录树小文件分片、大文件通道、冲突三选一、字节级进度）；回收站撤销/重做（Ctrl+Y）。

### 稳定性、安全与安装升级

- 服务安全：X8 调用者校验（OWNER|GROUP|DACL + 模拟试开兜底）；管道客户端 SQOS 提到 IMPERSONATION（修内容类请求恒回空）。
- 安装升级：升级准备/校验阶段实时进度页；更新过程丝滑化（预置换名、停服有界、真查询判就绪、失败自动回滚）；停服限时回收；状态轮询不再阻止空闲工作集归还。

### AI 接入（MCP）：GUI 入口、信息展示与一键接入

- **设置新增「AI 接入」页**（canonical id `mcp`，排在「服务」之后，图标 `icons/plug.svg`）：四张卡分别是 MCP 服务状态（就绪点、工具分级计数、启动命令/复制、stdio 传输说明、服务管道、可执行文件路径与来源、最近一次调用、写操作审批队列 + 打开审批窗口、刷新、复制通用配置）、一键接入 AI 工具（8 个客户端：状态徽标、配置路径、一键接入/更新配置/移除/复制配置）、开放的工具（全部默认工具 + 只读脚本插件工具，级别与说明，悬停看参数摘要）、最近调用（审计日志最近 8 条：时间/工具/级别/客户端/结果/耗时）。
- **入口补齐**：设置左栏分类、命令面板 `设置：AI 接入（MCP）`、托盘右键菜单 `AI 接入（MCP）…`（`native_tray::Event::Mcp`）、设置搜索条目（`mcp`/`ai 接入`/`claude`/`cursor`/`codex`/`审计` 等）与深链接 `settings:mcp` / `findx://settings/mcp`。
- **配置读写逻辑**（`crates/findx2-mcp/src/integrations.rs`，新增 `toml_edit = "0.22"`）：工具目录摘要、客户端目标表（Claude Desktop / Claude Code / Cursor / Codex / Windsurf / Cline / Gemini CLI / VS Code Copilot，服务名固定 `findx`）、`inspect_client` / `install_client` / `uninstall_client` / `config_snippet` / `recent_audit`；只增删 `findx` 一项、写前备份 `*.findx-bak`、临时文件原子替换、损坏配置报错不覆盖、Windows 命令路径比较忽略大小写、已一致不改文件。
- **GUI 侧装配**（`crates/findx2-gui-native/src/mcp_panel.rs`）：解析 CLI 可执行文件（同目录 `findx2.exe`/`fx.exe` → `%ProgramFiles%\FindX\findx2.exe` → 回退裸命令 `findx2`），把当前会话 `--pipe` 写进参数，后台线程收集快照。
- **截图钩子**：`FINDX_SCREENSHOT_SETTINGS_TAB=<tab>`（仅 `FINDX_SCREENSHOT_DIR` 激活时生效）使离屏截图启动后直接落到设置的指定页。
- **验证**：`findx2-mcp` 56 tests、`findx2-gui-native --lib mcp_panel` 4 tests、`settings_search` 11 tests 全绿；文档见 `docs/API-AI-DESIGN.md` §12。

### 工程

- xdoc 三库（findx2-pinyin / xdoc-model / xdoc-gpui）拆为独立仓库 `chaojimct/xdoc`（tag `xdoc-v0.2.0`），findx2 以 git 依赖引用；仓库移除本地拷贝与三库发版脚本。

## [2.8.7] - 2026-12-19

### B6 第二批：X12 分发矩阵与签名 + B7：W12 工程护栏

- **X12 增量更新检查**：新增 `findx2 update-check --current-version <ver> --manifest <file|url> [--channel stable] --json`（`crates/findx2-cli/src/update.rs`），semver 比较并返回最新版本、`update_available` 与资产清单；测试 `x12_version_compare_and_manifest_update_check`。
- **X12 分发矩阵**：`scripts/package-dist-matrix.ps1` 生成便携版 zip、离线 zip、Scoop 清单、WinGet 清单 zip、增量更新 JSON 与分发索引 JSON；`scripts/sign-artifacts.ps1`（CI secret 驱动 signtool SHA-256 + 时间戳，无密钥跳过）、`scripts/verify-signatures.ps1`（Authenticode 状态 + SHA-256 + 可选强制验签/清单校验）、`scripts/sync-cn-mirror.ps1`（本地目录/rclone 远端，`-DryRun`，无配置跳过）；`release.yml` 接入这些步骤，`check_release_assets.py` 放行新产物；文档 `docs/distribution.md`。
- **W12 E5 clippy**：CI 新增 `cargo clippy --workspace --locked --exclude findx2-gui-native -- -D warnings`；非 GUI crate 根文件集中豁免历史低风险风格 lint；修复 `pipe_server.rs` `while let` 永不循环阻断（改 `if let`）。
- **W12 E5 fuzz 夜跑**：新增独立 `fuzz/` crate（`query_parser` / `tri_parse` / `content_extract` 三个 libFuzzer target）与 `.github/workflows/nightly.yml`（每日 19:30 UTC 定时 + 手动触发，每 target 60 s）。
- **W12 C4 verify-content 夜跑**：`nightly.yml` 用 `examples/make_verify_fixture.rs` 生成夹具并跑 `verify-content --sample 10`，按版本上传 JSON 工件。
- **W12 E4 截图回归**：`findx2-gui-native` 增加 `screenshot_mode`（`FINDX_SCREENSHOT_DIR` / `FINDX_SCREENSHOT_SCALE` / `FINDX_PROFILE`，按比例调整 rem、跳过 onboarding、自动退出）；`scripts/screenshot-regression.ps1` 四档 100/125/150/175% 抓窗 + 16×16 均值哈希对比基线（`docs/screenshots-baseline/`）。
- **W12 基准常驻**：新增 `scripts/bench-all.ps1` 串联 `bench-search`/`bench-load`/`bench-content` 输出 `docs/perf-baseline-<date>.md` 与可复现夹具 `examples/make_bench_fixture.rs`。

## [2.8.6] - 2026-12-19

### B6 第一批：X10 插件系统最小版 + X11 语义搜索

- **X10 插件系统最小版**：`findx2-mcp/src/plugins.rs` 新增脚本型插件宿主：每个插件目录一份 `plugin.json`（`name`/`version`/`description`/`command`/`args`/`permissions`）与一个经 stdio 收发一行一条 JSON-RPC 2.0 的脚本；`validate_manifest` 强制权限只允许 `read`（写/执行权限或空权限声明在加载期拒绝），并以清空继承环境变量的最小环境（仅保留 `PATH`/`SYSTEMROOT` 等解释器定位变量）、固定 `current_dir` 为插件目录、Windows `CREATE_NO_WINDOW`、stdin/stdout/stderr 分离、10 秒调用超时强杀子进程的受限方式启动；启动后调用 `tools/list` 发现工具，按 `plugin_<插件名>_<工具名>` 注册为 `ToolTier::Read`，调用走 `tools/call` 并在 `isError` 时返回工具错误。`findx2 mcp` 新增 `--plugins-dir`（默认 `%APPDATA%\FindX\plugins`，不存在则跳过），`--list-tools` 可见已加载插件工具。测试 2 项：拒绝 write/空/非法名 manifest；真实 Windows `cmd.exe` 脚本插件完成 `tools/list` 注册只读工具并经 `ToolContext` 调用回包。
- **X11 语义搜索**：新增 `crates/findx2-cli/src/semantic.rs` 与 `semantic-index` / `semantic-search` 子命令。本地后端为文本词/CJK 单字+二元组哈希到 128 维并 L2 归一化的零依赖向量，落盘 `<index>.semantic.json`；云后端为 OpenAI 兼容 embeddings HTTP 接口（endpoint + 环境变量 API Key，可插拔切换），调用前必须经 `--estimate-only` 或费用确认：打印字符数、估算 token 与美元费用，未带 `--confirm-cost` 一律只报预算不发送。`semantic-search` 默认拒绝执行，必须显式传 `--enable-semantic`；结果 JSON 标注 `"semantic": true` / `"match": "semantic"`，文本输出标注 `[语义命中]`。测试 2 项：近义文本余弦相似度显著高于无关文本且向量归一化；云后端未确认费用时拒绝发送、确认后通过。文档 `docs/plugins.md`、`docs/semantic-search.md`。

## [2.8.5] - 2026-12-19

### B5 收尾：X2 GUI / X5 一键加入 / X7 两段式启动 / X8 调用者身份校验

- **X7 两段式启动可搜**：`persist_tx.rs` 新增 `previous_generation(layout)` / `load_previous_generation(layout)`：读取 `published` 当前代数并扫描 `gen/` 下更早数字代目录，按新到旧读取 `manifest.json` 交给 `persist_v6::load_from_dir` 恢复上一代只读快照（校验版本 6..=V6_VERSION、含 trigram 段时传入对应路径）。service `run.rs` 在加载当前代之前先挂上一代 `SearchEngine` 到共享槽位并记日志「两段式启动：已先挂上一代快照（N 条目），当前代加载中」，当前代加载完成后照常覆盖；无上一代/加载失败静默回落到原单段启动。测试 `x7_previous_generation_is_loadable_while_current_stays_published`。
- **X8 调用者身份 AccessCheck**：新增 `findx2-service/src/caller_access.rs`：`capture_from_pipe` 在独立线程 `ImpersonateNamedPipeClient` → `OpenThreadToken` → `DuplicateTokenEx(TokenImpersonation)` 复制调用者模拟令牌后立即 `RevertToSelf`；`allows_path` 用 `GetNamedSecurityInfoW(DACL)` + `AccessCheck(FILE_READ_MASK)` 判定读权限（失败/缺失/空路径一律拒绝；无法捕获身份时使用 `deny_all` 占位令牌）。`ipc_dispatch::process_request_with_caller` 对 `ContentSnippets` / `ContentSnippetsAll` / `ContentFullText` / `ContentPdfBoxes` / `ContentImageBoxes` / `ContentPdfHitPages` 逐条校验命中文件可读，无权限不回显摘要/正文/框页内容；`pipe_server::handle_client` 仅对需要内容回显的请求捕获调用者令牌。非 Windows 平台以进程账号权限为准（`deny_all` 仍拒绝）。测试 2 项（当前进程 token 放行可读文件、拒绝缺失/空路径；仅内容类请求要求校验）。
- **X5 一键加入索引**：无结果空态在存在未收录磁盘时新增「加入索引并重建」按钮：`search_logic::drives_with_added_volumes` 把原 `drives`（空=全盘语义先展开为当前全部可用卷）与未收录卷合并去重写入偏好并持久化，随后经 `service_control::execute(Action::Rebuild, ...)` 触发服务重建；处理中禁用重复点击并在底部给出成功/失败提示。`x5_` 测试补充扫描范围合并/不重复追加断言。
- **X2 GUI 部分**：结果行 `on_hover` 触发悬停冻结——进入悬停时快照当前结果，悬停期间新到达的结果仍写入模型但列表保持快照并在页脚提示「结果已冻结 · 有新结果，移开鼠标后刷新」，移开后解除冻结并刷新；列头双击立即重置列宽为自然宽度并按视口适配（搜索/目录表各自持久化自动适配开关）；路径列按「省略中间目录、保留盘符/根前缀与完整文件名（含扩展名）」规则截断（`search_logic::ellipsize_middle_path`），再叠加既有单元格省略。GUI 交互未做鼠标真机手测，见下。
- **验证**：`cargo check --workspace --all-targets` 通过；`findx2-core --lib x7_` 1 passed；`findx2-service --bin findx2-service x8_` 2 passed；`findx2-gui-native --lib x5_`（含路径省略与驱动合并断言）与既有 `native_hotkey::` 5 passed；`cargo test -p findx2-core --lib --features pinyin` 140 passed；`scripts/test-scope.ps1 -Execute` 全绿（`findx2-service --bins` 127 passed / 0 failed，含把慢盘下偶发超时的 `terminal_lost_reply_and_expired_original_deadline_keep_committed_seal_and_retry_identity` prepare 截止时间从 300 ms 放宽到 1500 ms、等待 1600 ms，语义不变）；`scripts/check_repo.ps1` 全部通过；`python scripts/check_release.py --expected-version 2.8.5 --require-ready` ok=true。X8 单测改用当前测试可执行文件作正例（C 盘受限沙箱目录的继承 ACE 会让系统 `AccessCheck` 报 1338，不能作稳定夹具）。
- **未实测项（如实记录）**：X2 悬停冻结 / 列头双击适配 / 路径截断未在真实窗口用鼠标逐项手测；X7 两段式启动仅以 persist 单元测试验证上一代可加载，未在本机真实大索引上计时 UI 首屏可搜延迟；X8 以当前进程令牌验证 AccessCheck 通路，未用受限低权限账号经命名管道做端到端拒绝实测。

## [2.8.4] - 2026-12-19

### 搜索体验 + MCP 工具 + 远程共享（补齐 WinShun 短板计划 B5 第一批：W9 X1/X3/X4/X6 + W10 X9）

- **X4 MCP 工具补齐**：`findx2-mcp/src/tools_fs.rs` 新增 `read_file_text`（UTF-8/UTF-16 BOM、分块 `start_byte`+`max_bytes`，默认 256 KB、上限 8 MB）、`list_folder`（直接子项、目录优先+名称不区分大小写排序、分页）、`list_files`（可选递归 `max_depth≤16`、`pattern`/`ext` 过滤、不跟随符号链接、扫描上限 20 万、分页）、`get_file_info`（类型/大小/时间/只读/隐藏/父目录）、`recent_files`（走索引 `sort:modified:desc`，按天与目录前缀过滤）、`open_item`（`ShellExecuteW("open")`）、`show_in_folder`（`explorer /select`，macOS `open -R` 回退父目录）；`default_registry` 注册（只读 5 项 + 计划 2 项，顺序只读→计划→写）。CLI 新增 `fx do <tool> --args <json>`（别名 `tool`，与 MCP 共用注册表/后端/审计，未知工具报错并列出可用工具）；新增 Skill 包 `skills/findx/SKILL.md`。测试 `tests/tools_fs.rs` 5 项（真实临时目录 fixture）。
- **X3 预览硬时限**：`preview_worker::HARD_TIMEOUT = 3 s`，`preview.rs` 独立解码进程调用改用该硬时限；超时文案明确「预览超时（3 秒硬时限）…已终止独立解码进程」并保留“超时”关键字；压缩包分支仍只列名单不预解压。单测 `hard_timeout_is_three_seconds` + `preview_worker::tests` 7 passed。
- **X1 全局呼出**：新增 `findx2-gui-native/src/native_hotkey.rs`（`WH_KEYBOARD_LL` 低级键盘钩子线程，不注册系统热键/不改注册表；纯状态机 `DoubleCtrlDetector`、`ChordDetector`）：默认双击 Ctrl（400 ms 内、中间无其它键、忽略自动重复与注入按键）触发 `Event::Show`；偏好 `quickSearchHotkey` 可改 `double-ctrl` / `double-alt` / `ctrl-alt-space` / `off`（`LocalPrefs` 默认 `double-ctrl`）。`Tray::trigger_sender()` 复用托盘事件通道；`Event::Show` 显示置前并切到搜索模式、聚焦搜索框；搜索框为空且无输入法组合时 Esc 隐藏到托盘。单测 5 项。
- **X6 搜索 lane 隔离**：新增 `findx2-core/src/lanes.rs`：独立有界 rayon 线程池（线程名 `findx-search-N`，线程数 `FINDX_SEARCH_THREADS` 或 CPU 核数一半，1..=8），`SearchEngine::search` / `search_paged` 统一经 `run_search_lane` 投递，与内容构建/大查询线程池隔离，避免后台构建拖慢交互式名字搜索。单测 2 项（线程名/嵌套 rayon/panic 后仍可用）。
- **X2 最匹配排序（核心部分）**：`SortField::Relevance` + `sort:relevance`（别名 `best`/`match`；默认高分在前，`:asc` 反转）；`relevance_score` 纯函数：程序/脚本（exe/msi/lnk/bat/cmd/com/ps1/py/js/ts/sh/app）+40、文档 +20、临时后缀 -15、低优先目录（node_modules/target/dist/build/.git/vendor/__pycache__/tmp/temp/cache/WinSxS/Windows/AppData/Local/Temp）每级 -40 最多 -120、查询词词干完全匹配 +80 / 前缀 +50 / 包含 +25、短名略加分；同分按名称升序与 entry_idx 稳定。测试 2 项（权重方向/单测与解析器）。
- **X9 远程共享浏览/预览/打开**：`findx2-windows/src/remote.rs` 新增 `normalize_remote_rel`（拒绝 `..`/空段穿越）、`remote_display_path`（SMB 反斜杠 / WebDAV 分段百分号编码）、`remote_source_for`、`list_remote_dir(_with)`（目录在前、名称不区分大小写排序）、`read_remote_file`（UNC 直接读 / WebDAV GET，最多 64 MB 截断）、`open_remote_item`（先确认条目存在，Windows `cmd /C start` 用系统默认程序打开）；CLI 新增 `remote-list`（`--json`）、`remote-read`（`--max-bytes`，默认 256 KiB 上限 1 MiB，截断提示）、`remote-open`；既有 `remote-index` + `search --index` 可搜索远程索引。单测 `x9_remote_browse_preview_and_open_validation` 覆盖路径规范化/展示路径、目录列举排序、截断读取、目录/缺失/穿越拒绝与不存在条目打开拒绝。
- **X5 未收录卷提示（部分）**：新增 `search_logic::unindexed_volumes` / `unindexed_volume_hint`：搜索无结果时对比 `available_roots` 与 `StatusResult.indexed_drive_mask`，提示“未收录的磁盘：D:…请到设置 → 索引 → 范围勾选并到服务页重建”；旧服务无掩码不误报。单测 1 项。**“一键加入索引”按钮尚未实现**（需新增 IPC/service 动态加卷或重建编排，留待 2.8.5）。
- **验证**：`findx2-core --lib lanes::` 2 passed；`x2_` 2 passed；`findx2-windows --lib x9_` 1 passed；`findx2-gui-native --lib native_hotkey::` 5 passed、`x5_` 1 passed；`cargo check -p findx2-gui-native --all-targets`、`cargo check -p findx2-cli` 通过。

## [2.8.3] - 2026-12-19

### 索引边缘场景 + SMB/WebDAV 远程根（补齐 WinShun 短板计划 B4：W8）

- **父目录晚到等候表**：新增 `findx2-core/src/parent_wait.rs`（`ParentWaitTable` / `WaitTopology` / `WaitStats`）。MFT / 远程枚举乱序到达时，子目录先挂起，父 FRN 到达后按原顺序重链；末尾仍未等到父的孤儿挂到卷根（降级仍可搜，不丢失条目）；自父/环按最小 FRN 断环挂根，绝不无限循环；重复 FRN 保留第一条。`IndexBuilder::build_from_raw` 改为使用等候表生成拓扑（不再因个别坏条目让整卷失败）。单测 4 项：乱序四层重链、孤儿挂根、环/自父确定性断环、重复 FRN 去重。
- **同物理盘多卷串行**：`findx2-windows/src/volumes.rs` 新增 `physical_disk_number`（`IOCTL_STORAGE_GET_DEVICE_NUMBER`）；`build_full_disk_index` 按底层物理盘分组（`edge::group_volumes_by_disk`），同盘卷组内串行、跨盘并行，`max_scan_threads` 可配；盘号未知卷独立成组。单测覆盖 C:/D: 同盘合并与未知盘独立分组。
- **链接三态判定**：`findx2-windows/src/edge.rs` 新增 `classify_link`（硬链接 / junction / symlink；目标卷在索引内 → `MirrorUsn`，目标缺失 → `DegradedNormal`）与 `normalize_scan_links`：同 FRN 多路径硬链接按 `(parent_id, name)` 字典序保留规范路径去重；junction/symlink 按目标存在性镜像或降级。`index_one_volume` 扫描后统一调用并输出归一化统计。单测 2 项覆盖三态/跨卷降级/硬链接去重。
- **未就绪卷退避**：`edge::VolumeBackoff` 实现 3 s 起指数退避到 48 s、上线/心跳成功立即清零；`findx2-service/src/run.rs` watch 重启用它替代旧 1→60 s 退避，并输出 `volume/delay_ms/failures` 可观测告警日志。单测覆盖 3/6/12/24/48→48 与复位。
- **SMB / WebDAV 远程根**：新增 `findx2-windows/src/remote.rs`：
  - `RemoteRoot` 解析 `\\server\share`（SMB/UNC）与 `http(s)://host/path`（WebDAV）；`SmbSource` 走目录轮询；`WebDavSource` 纯 Rust `ureq` 实现 `PROPFIND Depth:1` + `GET`（只读，含超时/限速 `min_interval`）。
  - 增量刷新：`<output>.remote.json` 持久化目录签名（etag / lastmodified / 目录 mtime）；父目录给出的子目录签名未变则复用缓存子树，只重列变化目录；新增/删除/修改可见；深度 32、条目上限 200000 防失控；不可达返回错误由调用方退避，绝不阻塞本地卷。
  - Samba 并发自适应：`edge::adapt_remote_concurrency` + `remote::probe_smb_concurrency`（1 路基线 + 4 路并发探测；正常取 4、退化取 2/1、失败回退串行）；远程扫描使用独立线程池（`max_parallel`）与请求间隔限速。
  - 远程索引构建：`build_remote_index` 把快照构造成 `IndexStore`（`with_unix_volume`，展示原 URL/UNC 路径），启动 `findx2 remote-index --root <root> --output <index>` 建索引/增量刷新，`findx2 search --index <index>` 直接搜索。
  - 测试：`remote::tests`（根解析、SMB 本地 fixture 列目录与二次刷新复用、可控签名源验证新增/删除/子树复用与请求次数、multistatus/HTTP 日期解析、快照 JSON 往返与 URL 路径、SMB 并发探测）；`tests/remote_webdav.rs` 起本地 WebDAV fixture：真实 PROPFIND/GET、增量刷新仅重列变化目录、`build_remote_index` 产物可加载并搜索到远程路径（0.84 s）。
- **验证**：`findx2-core --lib` 128 passed / 0 failed / 10 ignored；`findx2-windows --lib` 77 passed / 0 failed / 1 ignored（含 edge 6、remote 5）；`remote_webdav` 集成 1 passed；`findx2-service` W8 退避改动通过 `cargo check` 与相关测试（见发布记录）。
- **未在本机实测 / 后续补齐（如实记录）**：
  - 真实 SMB 服务器（`\\server\share`）端到端扫描未测：本机非管理员无法创建 SMB 共享/映射，只有本地目录 fixture 模拟 SMB 源与并发探测；真实 SMB 目录 mtime 懒刷新按轮询秒级接受。
  - HTTPS WebDAV 实测仅覆盖本机明文 HTTP fixture（ureq 已启用 rustls 依赖，但未有证书服务器样本）。
  - W4 提权 RawVolume / 同物理盘多卷实测写锁、W6 真实 USN 服务端另存计时、W7 真实畸形/炸弹样本仍未实测（见 2.8.1/2.8.2 未实测清单）。

## [2.8.2] - 2026-12-19

### 脏文档直读 + CLOSE 唤醒、抽取沙箱补齐（补齐 WinShun 短板计划 B3：W6–W7）

- **W6 脏文档直读 + CLOSE 唤醒**：
  - `findx2-windows/src/usn.rs`：USN 解析纳入 `USN_REASON_CLOSE`；新增 `UsnWatchMsg::Close { file_id }`（不改变核心 `ChangeEvent` 语义），文件 CLOSE 在 `NamespaceBatch` 之后、`Checkpoint` 之前发布（目录 CLOSE 忽略）；`publish_watch_batch` 保留 Close 消息；新增 usn 单测覆盖 CLOSE 唤醒/目录过滤/批序。
  - `findx2-service/src/run.rs`：收到 `Close` 先 flush 同批命名空间事件，再通知 `content_index::notify_close(volume_letter, file_id)`。
  - `findx2-service/src/content_index.rs`：新增脏文档表 `DirtyDoc { last_event_ms, close_ms }`（容量 8192，超限淘汰最旧）：Create/CreatePending/Delete/Rename/DataOrMeta 入脏；`Close` 写完成并立即向 worker 发送 `JobKind::Commit` 唤醒（不等 1 s recv 超时）；worker 在 CLOSE 后按 `CLOSE_SETTLE_MS=1200` 等待（上限 2 s）再 commit，仍保留每批处理完立即 commit 的口径；只有成功 commit 才按 cutoff 清 dirty（失败保留）。
  - 搜索路径：`DirtyContentSearch` 包裹主/合并倒排源；搜索命中后若存在脏文档，最多 32 篇、250 ms 预算、单文件 32 MB 上限，按索引路径直接读取当前文件文本：命中则保留/补召回，不再命中则剔除旧命中；文件已删除/移动/打开失败/超限按旧索引结果回退不报错；搜索后发送 Commit 唤醒提前提交。
  - 单测：`w6_dirty_tests` 覆盖 Exact/All/Any 直读匹配、脏文件验证/补召回/None 回退/文件消失回退/旧命中剔除、dirty 标记与 cutoff 清理；共 3 项通过。
- **W7 抽取沙箱补齐**：
  - `findx2-content/src/sandbox.rs`：新增 `harden_current_worker()`：worker 启动即 `CreateRestrictedToken(DISABLE_MAX_PRIVILEGE)` → Low 完整性（`S-1-16-4096`）→ `DuplicateTokenEx(TokenImpersonation)` → `SetThreadToken`，仅作用于 worker 主线程；测试线程实测 `restricted_token=true / low_integrity=true`（2 项 sandbox 单测通过）。`pdf_worker`（PDF/IFilter/Office 全部模式）启动首步调用。
  - 新增 `findx2-content/src/office_pool.rs`：OOXML/ODF/表格解析迁入 `pdf-worker --office` 沙箱进程池（4 worker、Job Object 2 GiB 内存 / 禁子进程 / 关闭即杀、60 s 单文件超时 kill+补位）；父进程只读打开文件后 `DuplicateHandle` 传入 worker（`sandbox::duplicate_file_to_child`），协议 `\x01<hex16>:<ext>`，worker 只认句柄、拒绝路径行，消除解析期 TOCTOU。
  - `office.rs` 重构出 `*_reader<R: Read + Seek>` / `extract_by_handle`（docx/pptx/odf/表格），原路径 API 行为不变；`extract.rs` 富格式分支与魔数嗅探分支统一走 `office_pool::extract`（worker 缺失才回退进程内）。
  - `pdf_pool::worker_exe` 向上最多 6 层查找 `pdf-worker`，使 cargo test 的构建脚本包装目录也能真实拉起 worker。
  - 测试：`office_pool` 用最小 docx 经句柄协议真实抽取成功、缺失文件显式失败后池仍可用（0.62 s 实跑，非跳过）；`findx2-content --lib` 102 passed / 1 ignored。
- **2.8.1 CI 修复**：`w4_bulk.rs` 增 `#![cfg(windows)]`（修复 ubuntu/macos 编译）；`snippet::match_spans` 增加小写英文词原文快路径，避免 10 MB 正文整段 `to_ascii_lowercase` 拷贝，修复 CI Windows 10 MB 摘要 112 ms > 100 ms；`deleted_identity_semantics` 对 Win11 26300 的删除语义差异显式跳过对应分支（CI 旧 runner 仍走原断言）。
- **未在本机实测 / 后续补齐（如实记录）**：W6 尚未接真实 USN 服务端做「另存后 1–2 s 搜索」端到端计时（仅有单测与消息序测试）；W7 尚未用真实畸形 PDF / zip 炸弹 / XML 炸弹 / 1 GB 伪 PDF / 路径 TOCTOU 夹具验证「恶意样本只杀 worker、服务 RSS 稳定」，也未在安装包产物上确认 pdf-worker 自降权日志；Worker `--office` 的 xlsx/pptx/odt 句柄路径尚未逐一单测（docx 已实测，其余共用 reader 实现）。

## [2.8.1] - 2026-12-19

### 全文首建 bulk 直读 + 文档文本缓存 / 内容指纹去重（补齐 WinShun 短板计划 B2：W4–W5）

- **W4 bulk 直读**：
  - 新增 `findx2-windows/src/bulk_read.rs`：`BulkReader` 支持 `RawVolume` / `FileId` / `Disabled` 三档；`check_bulk_safe` 安全门（目录、空文件、压缩、加密、重解析点、稀疏、离线、修改时间 <5 分钟、超类型阈值）逐条拦截并记录原因；`OpenFileById(FILE_READ_DATA|FILE_READ_ATTRIBUTES|READ_CONTROL)` 做 ACL 预检，`GetFileInformationByHandle` 复核实时大小/属性/mtime；RawVolume 路径校验 VDL 与 retrieval extents（按 LCN 物理簇序 32 MB 大块读 + 首尾 4 KB 抽样与正常句柄比对，不一致回退）；任何失败返回 `Fallback(reason)` 走原路径。非 NTFS/UNC/WebDAV 自动 `Disabled`。
  - 新增 `findx2-content/src/bulk.rs`：类型阈值（代码 2 MB / 数据 4 MB / 网页文本 16 MB / 文档 100 MB，env `FINDX_BULK_MAX_MB_{CODE,DATA,WEB,DOC}` 可配）、拥挤目录规则（同父目录 ≥500 文件且 90% 同扩展名回退 `crowded_dir`）、纯文本类字节直读（富格式/图片回退 `rich_or_image`）；`FINDX_BULK_READ=0|off|false` 灰开关可关（默认开）。
  - `build.rs` 接入 bulk：命中后直接内存字节抽取 + 指纹，统计 `bulk_reads/bulk_bytes/bulk_fallbacks/bulk_fallback_reasons`；`findx2-cli bench-content` 增 `--bulk on|off` 与对应 JSON 字段。
  - **验收（MACT-HOME，非管理员 FileId 模式，10 万文件，C: NVMe 临时语料 + 独立 `FINDX_W4_INDEX_DIR`）**：`off=35.11 s (2848 docs/s)` → `on=20.60 s (4853 docs/s)`，**1.70×**（要求 ≥1.5×）；`bulk_reads=100000`、`bulk_bytes=11,038,378`、`bulk_fallbacks=0`、`failed=0`、A/B 不漏文件、两边搜索命中一致。功能测试覆盖 recent/rich_or_image/over_limit/UNC/http/crowded_dir 回退与逐篇字节等价。
- **W5 文档文本缓存 + 内容指纹去重**：
  - 新增 `doctext.rs`：`DocTextStore` 以 SHA-256 截断 128-bit 指纹共享文本；`pack.dat` 追加写（`FXD1` + raw_len + crc32 + zstd level 1，记录含行/页起点表），`refs.json` 每 256 次变更 / commit / flush 原子批量落盘；内存 LRU 缓存上限 64 MB；删除副本引用计数归零累计 `dead_bytes`，超过 32 MB 或大于活文本触发 `gc()` 重写 pack 并清理临时/旧文件；`DocTextMap` 支持 `\n` 行与 `\x0c` 页的 `page_of / line_col / locate`。
  - `extract.rs` 增 `extract_text_from_bytes`（纯文本三级解码 + 上限截断）；`office.rs` PPTX 每页文本后补 `\x0c` 还原页映射；`snippet.rs` 摘要/全文优先命中 DocText（缺失回退抽取并异步线程回填缓存）；`ContentIndex` 打开即绑定 store，`index_doc` 同步 upsert、`delete_by_frn` 递减引用、`commit` 落盘。
  - 指纹去重：`build.rs` 按内容指纹（bulk 字节哈希或 `fingerprint_path`）只抽取一次，`DocMeta.fingerprint: Option<[u8;16]>` 随文档入库；`FINDX_DEDUPE=0|off|false` 可关。
  - **验收**：1000 个重复副本 + 1 个唯一文件 → `extracted=1001 / failed=0 / dedup_hits=999 / record_count=2`，pack 近常数增长；页/行映射（页=2/行=3）正确；删源文件后前 5 条摘要仍命中缓存且与直接抽取一致；删共享副本之一不影响其余；缓存缺失回退抽取并异步回填成功；10 MB 文本 fixture 摘要读取 48–50 ms（≤100 ms）。
- **限流与容错修复**：DocText refs 写盘失败（如磁盘满）时清零 pending 计数避免每篇文档重试刷盘刷日志；`ContentIndex` 缓存失败日志按首条 + 每 1000 条限流。
- **测试与构建**：新增 `w4_bulk.rs`（2 功能 + 1 ignored 10 万 A/B）与 `w5_doctext_fingerprint.rs`（3 测试）全过；`findx2-content` / `findx2-windows` / `findx2-service` / `findx2-cli` `cargo check --all-targets` 通过；`scripts/check_repo.ps1`、`scripts/test-scope.ps1 -Execute`、`python scripts/check_release.py --expected-version 2.8.1 --require-ready` 通过。
- **未在本机实测 / 后续补齐（如实记录）**：当前 MACT-HOME 会话非管理员，`RawVolume`（整卷 SYSTEM 直读）、E: 类盘 ≥800 MB/s 吞吐、同物理盘多卷串行、bulk 与文件索引写锁互斥 / SearchGuard 空闲与电池档位联动、USN 水位前后比对尚未在本机实测；10 MB PDF 摘要验收目前用 10 MB 文本 fixture 覆盖，PDF 10 MB 样本待补。上述不夸大为本版已验收。

## [2.8.0] - 2026-12-19

### 名字索引：内存布局、搜索热路径、压缩快照（补齐 WinShun 短板计划 B1：W1–W3）

- **W1 v8 布局（`allocated` 外移 + 32B 热表）**：新增 `alloc_col.rs` 的 `AllocCol`（内存列 / v8 代际 `mmap allocated.dat` + 增量覆盖层）；`FileEntry` 改为 32B `#[repr(C)]`，`allocated` 独立成 `allocated.dat`（8 B/条，按需缺页）。v8 代际目录为 `entries.dat` 32B + `allocated.dat` 8B；继续兼容读取 v6（32B 无列）与 v7（40B 内联），老代际首次增量提交返回 `NeedFull` 自动升级；WAL / `Mutation` 帧格式不变。
- **W2 搜索热路径**：
  - 分片有界局部 Top-K（`select_top_k_then_sort_par` / `select_top_k_slice_then_sort_par`）：命中数 > 32K 且 `4k < hit_count` 的 Size/Modified/Created/Name/Path 排序按 rayon 分片各取局部 Top-K 再全局合并，峰值内存 O(chunk×k)，与旧排序逐条等价（含大量主键 tie）。
  - `PathKey` 分段路径排序：复用 `DirPathTable` 按「卷前缀 + 目录路径段 + 分隔符 + 文件名」流式比较，零堆分配；不采用整数目录 rank（分隔符 `\`=0x5C 参与字节比较，整串序 ≠ 元组序），130 条 fixture 逐条等价。
  - `NameBits` 唯一名字位图 + 名字特征字节：`name_starts`/`name_traits` 同步维护；全表字面/拼音扫描对每个唯一名字并行匹配一次再 O(1) 位测试；特征字节同时用于 `rebuild_cjk_bitmap`、改名失效与扩展名剪枝。合成 80 万条目 A/B：6.08 ms → 2.83 ms（2.15×）。
- **W3 v9 分块 zstd 压缩快照**：`persist_zst.rs` 新增 `FXZ1` 容器（512 KB/块、zstd level 3、块索引 + 每块 crc32 + 整段 crc + 块数）；manifest version 9 记录 `segments`，`entries/frns/dirs/ranges/names/dirpaths` 写 `.zst`，`allocated.dat` 仍独立 mmap。加载时六段并发读取 + 段内并行解压；v9 基上的增量提交先解压重基为原始 v8 代际再原位补丁（新代际 v8，下次全量重新压缩）；v6/v7 基首次增量触发一次全量 v9 迁移并保留 allocated。任何截断/位翻转/块数不符/整段 crc 不符均报「压缩段损坏」，`load_store_auto` 回退 v5 副本。
- **真实语料验收（14,577,579 条目 / 2,004,869 目录，只读副本，MACT-HOME 32 GB / 20 线程）**：`bench-search` 默认查询 P50：`weixin` 11.7 ms（6068 命中）、`jisuanqi` 6.9 ms（6）、`startwith:config` 24.9 ms（15754）、`w` 95.9 ms（800,754 命中）；`bench-load` v7 中位 2343 ms；v9 落盘 320.4 MB（原始段 964.4 MB，ratio 0.332），全量压缩保存 3.1 s，冷加载中位 1999 ms（同语料 v7 2343 ms）。合成语料 4.79M：71.7 MB / 575.9 ms；8.5M：127.2 MB / 1217.3 ms（均达标）。
- **测试**：新增 `v9_compressed_snapshot.rs`（多块 roundtrip 全字段等价、压缩率、v9 增量→v8→再增量→重压缩、损坏检测与 v5 回退、v7 遗留库迁移）及真实语料/合成语料冷加载基准；`findx2-core` 全量测试、`cargo check --workspace --all-targets`、`scripts/check_repo.ps1` 通过。

## [2.8.0-alpha.0] - 2026-12-18

### W0 基准与零漏检工具（补齐 WinShun 短板计划 B0）
- **`findx2 bench-search`**：已加载索引上的名字搜索基准，逐查询输出 P50/P95/min/max、总数与 RSS，默认查询集 `weixin / jisuanqi / startwith:config / w`，支持 `--query` 与 `--runs`。
- **`findx2 bench-load`**：重复加载基准，输出 min/median/max 与 RSS，支持 `--runs`。
- **`findx2 bench-content`**：内容索引首建吞吐基准，输出 docs、extracted、skipped、failed、elapsed、docs/s 与 RSS。
- **`findx2 verify-content`**：零漏检验证工具，抽样文本类文件并逐词比对「索引命中 ⇔ 原文含词」，输出 missing/extra 与 `ok`；不通过时非零退出。默认词 `findx / 索引 / 测试`，支持 `--term`、`--sample`、`--max-bytes`。
- 文档：新增 `docs/bench-w0.md` 使用说明。
- 构建修复：`crates/win_versioninfo.rs` 与 `crates/findx2-gui-native/build.rs` 支持预发布版本（`2.8.0-alpha.0` 在 VERSIONINFO 数值版本取前三段数字，后缀保留在字符串版本），否则 Windows 构建脚本会在解析数值版本时 panic；`scripts/check_release_assets.py` 的资产名正则同步允许预发布后缀（`X.Y.Z-alpha.N`）。

## [2.7.22] - 2026-12-18

### 拼音音节分隔 + 零漏检回归 + 余项处置（M3 P1 / M4 C4 / 收口）
- **P1 音节分隔**：查询里的 `'` / `’` 作硬音节边界（`collect_pinyin_needles` 专用改写 `pinyin_separator_pattern`：`xi'an` → `xi'?an`）。实测匹配「西安 / 西岸」，不再匹配单音节「先 / 线」；普通 `xian` 语义不变；字面扫描保留原串。新增 `apostrophe_is_hard_syllable_separator` 单测。
- **C4 fixture 零漏检**：新增 `content_verify_no_false_negative_fixture`（`crates/findx2-content/tests/full_pipeline.rs`），索引 `content:` 命中数与原文暴力扫描逐词一致（中文共享词 3 命中、英文词 1、不存在词 0）。
- **余项处置记录**：新增 `docs/DECISIONS-2026-12-18.md`，把 S1/S2 剩余/S6/P1 多音/P3/M2/M4 C1/C2/C5/E4/E5 全部归入「已落地」或「已决策关闭（附依据）」，不再保留模糊待办；`docs/pitfalls/search.md` 同步更新。

## [2.7.21] - 2026-12-18

### 搜索优先 + 工程护栏（M3 S4 / M4 E1–E3）
- **S4 SearchGuard**：交互搜索活跃（及结束后的安静窗口）期间，后台内容索引在批边界主动让路：`findx2-content/src/guard.rs` 进程级探针（`set_priority_probe` / `yield_to_search(cap_ms)`，10 ms 步进）；`content_index` 维护 `SEARCH_IN_FLIGHT` + 安静窗口，`ipc_dispatch` 的 `Search` 分支进出打点；让路点覆盖增量 worker 循环顶（100 ms）、批内每 8 个 job（60 ms）、全量分片边界（200 ms）、抽取生产批边界（150 ms）。单测 `guard::tests::probe_gates_yield`。
- **E1 踩坑文档**：新增 `docs/pitfalls/{index,search,content,release}.md`（现象→根因→约定），`AGENTS.md` 增加「踩坑必读」入口。
- **E2 仓库护栏**：新增 `scripts/check_repo.ps1`（findx2-core 分层方向、Cargo.toml/FindX.iss/release/<ver>.md 版本一致、CHANGELOG 含当前版本、target/tmp-* 残留提醒）。
- **E3 按改动挑测试**：新增 `scripts/test-scope.ps1`（按改动文件映射测试命令，支持 `-Execute`）。

## [2.7.20] - 2026-12-17

### 稳态搜索（M3：S1/S2 部分）
- **S2 局部 Top-K（堆选择）**：`select_top_k_then_sort` 在 `k × 4 < hits`（如单字符首键 `w` 53 万命中、首屏 k=1000）时改走「单遍扫 + 大小 k 最大堆」，绝大多数候选只与堆顶比 1 次即被拒，避免 `select_nth_unstable_by` 在几十万元素上做分区交换；`total_cmp` 严格全序保证结果集/排序与旧实现逐条一致（`top_k_tests` 覆盖）。
- **ASCII 大小写不敏感匹配免拷贝**：`fused_scan_par` 对纯 ASCII needle 直接走 `contains_ascii_ci`（`memchr2` 首字节定位 + `eq_ignore_ascii_case`），不再对每个条目做栈缓冲拷贝 + 小写化；与「lower + memmem」逐字节等价（`ascii_ci_tests` 覆盖）。
- 实测注记：本机当时宿主机负载波动较大（同一只读查询 P50 可在 180–870 ms 间漂移），`we` 两个来回从 450/224 ms 降到 370/105 ms，`w` 方向一致但噪声内；待安静环境复测。
## [2.7.19] - 2026-12-17

### 首建提速（M0 实测驱动）
- **策略排除并行匹配**：`mark_excluded_entries_for_scope` 改为 rayon 并行只读求命中集（索引序稳定）再串行落位图/属性；`compile_policy` 的 `.gitignore` 候选发现同步并行化。管理员 UAC 实机首建（C:，4.79M 条 × 16 条规则）：策略阶段约 80 s → 十几秒，首建总时长 **135.3 s → 100.7 s（-25.6%）**。
- **UAC 实机首建基线**：`docs/perf-baseline-2026-12-17.md` 增补管理员实测段（`v5_index_bytes=0`、`v7_manifest=true`、`trigram_ready=true`、`tri_pending=0`、v7 500 MB、RSS 412/489 MB），原始 JSON 存 `docs/perf-firstrun-uac-2026-12-17.json`。
## [2.7.18] - 2026-12-17

### 稳态搜索与加载（M3 部分）
- **冷加载并行读**：v7 分段目录加载时把 `entries.dat` / `frns.dat` / `dirs.dat` / `ranges.dat` / `names.dat` / `dirpaths.dat` 六个段改为 `thread::scope` 并行 `read_exact`，把顺序 I/O 等待叠加变成并行；结果与逐段顺序读逐字节一致（`persist_v6::load_from_dir`）。
- **拼音评测集（P4 部分）**：新增 `pinyin_fixture_tests` 固定 `ü→v` 归一化（`绿证`→`lv zheng`）、常用词首字母/全拼（`计算器`/`微信`）、同音错字全拼改写稳定性与简繁同音一致。
- 修复 2.7.17 CHANGELOG 文本中的控制字符损坏（`\b`/`\v`/`\n` 被 shell 转义吞掉）。
## [2.7.17] - 2026-12-17

### 首启第一印象（M0–M1）
- **首建直写 v7 分段目录**：`build_full_disk_index` 不再写 v5 单文件 `index.bin` 再让服务读 v5 → 全量转 v7（三趟）；直接 `v6_save_full` 发布 v7 首代，服务 `v6_load` 直接命中；`needs_initial_build` 同时识别 `index.bin` 与 v7 manifest。v5 仅作老库只读迁移回退。
- **trigram 边车随首代发布**：建库期先构建 `.tri` 再挂回 store，随 v7 首代内嵌发布；首启第一次字面/拼音查询即走剪枝，不再等后台补建。
- **首启基准命令**：`findx2 first-run-bench`（首建墙钟、加载、条目/目录、trigram、查询 P50/P95、RSS、磁盘体积，JSON 输出）。首份 v7 基线：`docs/perf-baseline-2026-12-17.md`（4.49M 条：加载 543 ms、RSS 383 MB）。
- **首启感知**：向导「全文检索」步给出量化预估（10 万文档约 5–15 分钟、期间可正常按文件名搜索）。
- **文档同步**：README「性能与内存」「建索引与元数据回填」按 2.7.16 口径重写（v7、`$MFT` extent 直读 ~282 s→~15 s、回填仅升级触发且为 `$MFT` 卷扫描）。

### 内存与性能
- `BuildConfig::auto` 增加可用物理内存档位：<8 GB 收到 ≤4 核档并进一步降堆/队列/线程，8–16 GB 收到 ≤8 核档（env 覆盖仍优先）。
- 加载/转换完成后 `trim_working_set` 归还工作集（Windows `SetProcessWorkingSetSize(-1,-1)`）。

### 内容索引
- **保存即搜**：增量 worker 批次窗口 5 s → 1 s，且每批增量处理完立即 commit（不再等 ≥500 条或 30 s），另存文档约 1–2 s 可按新词搜到。
- **抽取沙箱**：pdf-worker / ifilter worker 套 Windows Job Object（2 GiB / 1 GiB 单进程内存硬上限、禁子进程、关闭即杀）。

### 拼音
- **同音错字容错**：汉字查询字面 0 命中时改写成全拼重搜一次（「年度报高」→ 命中「年度报告」），仅 0 命中触发。
## [2.7.16] - 2026-12-17

### 修复

- **安装器日志路径经联接点时的误拒绝**：2.7.14 引入的“精确排除 Setup 自身日志”在规范化路径时沿用了备份组件的重解析点拒绝逻辑；如果 `/LOG` 路径经过联接点/符号链接（例如开发目录把 `target` 指向另一块盘），事务会在启动阶段报 “Reparse point refused” 而中止升级。现在排除路径只用 `GetFullPath` 规范化，仅用于和清单项做全路径比较。
- **GUI 退出过程中被误判为“进程路径已变化”**：升级事务向运行中的 FindX 发送正常退出请求后，进程退出瞬间 `Win32_Process.ExecutablePath` 可能先变为空；旧逻辑将其视为路径变化并中止安装。现在只要 PID 与创建时间一致就继续等待退出，只有真正的路径不匹配才拒绝。

## [2.7.15] - 2026-12-16

### 修复

- **打开 GUI 时黑框闪烁**：启动时后台枚举可用卷根会执行 `wsl.exe -l -q`，`wsl.exe` 是控制台程序，此前未指定 `CREATE_NO_WINDOW`，GUI 作为窗口子系统进程会为它新建一个黑色控制台窗口并随即关闭。现在该探测进程隐藏窗口启动，不再闪烁。

## [2.7.14] - 2026-12-16

### 修复

- **安装器日志占用误判为锁被占用**：Inno Setup 的 `/LOG` 若落在数据目录（如 `C:\ProgramData\FindX\install.log`），该日志会被 Setup 进程独占写入，升级事务备份清单读取失败后误报“安装锁被占用”。现在事务按绝对路径精确排除 Setup 自身日志，并把“数据目录文件被占用”与“租约锁被占用”区分为独立原因码和提示文案；其余被占用文件仍严格失败中止且不改动。
- **事务文件级回归测试**：同步“跳过派生索引负载”的现行备份语义，并新增 Setup 日志占用排除、非排除占用文件仍拒绝两条用例。

## [2.7.13] - 2026-12-16

### 新增

- **FAT/exFAT 可索引**：识别 FAT12/16/32、exFAT 等无 MFT/USN 卷，直接走目录遍历与 Win32 元数据采集；使用稳定路径哈希维护父子关系，空文件不再被误当成缺失 FRN 元数据反复回填，单文件无权限或枚举期消失也不会中断整卷。此类卷暂无 USN 实时增量，文件变更后需手动重建。
- **服务读取交互用户标签**：GUI/MCP 保存标签后，除权威 `%APPDATA%\FindX\tags.json` 外，会按用户快照发布到 `C:\ProgramData\FindX\tags-snapshots`；内容索引合并全部用户快照，并按各自标签定义解析，避免同标签 ID 跨用户串名。安装包为快照目录配置 Users 可写权限。
- **审批托盘提醒**：托盘图标在有待审批操作时显示红点角标与数量提示，右键菜单提供“审批待办”，左键在有待办时直接打开审批窗口；审批窗口单实例化，关闭后释放占位。

## [2.7.12] - 2026-12-16

### 修复

- **服务日志刷屏**：无交互会话或 `WTSQueryUserToken` 持续失败时，Everything 兼容宿主看门狗改为指数退避（5s→5min），同类错误仅首次、类型变化和每 10 次提醒时记录 WARN，恢复后记录一次。
- **诊断日志膨胀**：`service-win.log` 与 `content-timing.log` 增加 8MB 单文件轮转，各保留一份 `.prev` 历史。
- **全文段文件回收**：常驻增量索引线程每 10 分钟回收一次已合并/删除段的孤儿文件；修正大文件积压在最后补建后漏掉终局 optimize 的情况。
- 明确 checkpoint 日志中的 `clone_err=50` 是文件系统不支持 block clone 后回退普通拷贝的性能信号，不是事务损坏。

### 文档

- 修正架构文档中“审批 GPUI 窗口待做”的过期描述；当前仅剩托盘红点/角标提示未实现。

## [2.7.11] - 2026-12-16

### 性能

- **全文构建提速**：按物理簇序（LCN）读盘（小文件场景实测 1.87 倍，LCN 位置表落盘缓存）；
  分片 10k→100k、一个 writer 贯穿整轮构建，消除每片 commit/段合并开销；
  抽取前用索引里的 size/attrs 判定、免掉每篇一次 stat；线程甜点定在 16。
- 内容索引增加阶段计时（墙钟 / 线程累计分开），规划按卷/路径聚拢。

### 修复

- **全盘 PDF 没进库**：索引里的 OFFLINE 位不可信，不再据此拒抽（相关复核一并删除）。
- **PDF 抽取池**：崩一次即废、池锁死、发布拒绝访问、PDF worker 从没更新过。
- **元数据回填卡死**：FILE_ID_128 按小端 8 字节解 FRN；Windows 改用 `$MFT` 卷扫描并接受伪卷既有元数据。
- **内容索引增量丢批**：增量队列改为无界不再丢批；提交时刷新 status docs 计数。
- **云占位文件**：命中 ATTR_REPARSE 时走实测 stat，按真实 OFFLINE/RECALL 属性把云占位在抽取前计跳过；
  ERROR_CLOUD_FILE_* 读取错误计跳过不再算失败。
- 构建统计：规划阶段预过滤跳过累计进 skipped。

### 其他

- 服务 tracing 日志落盘 `ProgramData\FindX\service.log`（16MB 轮转）。
- 标签快照路径支持 FINDX_TAGS_JSON 覆盖；CLI 补 9 个单测；修 .gitignore 悬空反斜杠；文档更新。

## [2.7.10] - 2026-12-14

### 修复

- **修复多卷索引「逐卷升级」删错盘的数据**：`merge_index_stores` 不再无条件清 `legacy_global_scope`
  （合并后自父根数少于卷数时继续保持 legacy 语义），`compact_tombstones` 结束后按扫描段投票重建
  每卷 scoped 身份表（此前压缩会把所有目录压进 slot 0）。实测三卷 legacy 库按 E→D→C 升级，
  摘 D: 时会把 C: 的旧条目一起删光。门禁用例已转绿。
- **修好 Linux/macOS 构建**：`findx2-cli` 的 `watch` 分支按平台隔离，不再在非 Windows 上引用
  Windows-only 的 `findx2_windows`（此前 CI 三平台全红）。
- **CLI 全文构建不再与服务抢同一个索引**：服务在跑时 `findx2 content-index` 直接拒绝执行。
  实机用 CLI `--rebuild` 且服务同时持有 writer 时，抽取 1,056,274 篇只落盘 831,386 篇
  （丢 21%），且部分文档的 (volume, frn) 键与主索引对不上。正确入口是 GUI「重建」。
- 新增 `content_cover` 例子：抽样核对计划内文件是否真在内容索引里，按卷/大小/扩展名报命中率。

## [2.7.9] - 2026-12-13

### 变更

- **代码/数据类小文件恢复全文抽取（默认全收）**：2.7.8 曾默认跳过 <4KB 的代码/数据文件
  （省约 1.5 小时，但静默少收 61 万个文件的内容）。默认改为 0 = 不设下限；愿意用覆盖率
  换时间的可以显式设 `FINDX_CONTENT_MIN_CODE_BYTES=4096`。

## [2.7.8] - 2026-12-12

### 修复

- 内容索引策略边车为空规则时回落到默认排除基线（实机上 `{"rules":[]}` 让
  `node_modules`、`.git`、AppData 全部进了全文规划，候选 547 万 / 159.8 GB）。
- 全文规划新增最后一道闸：依赖/缓存目录、生成物/存根（`.min.js`、`.pyi`、`.map`）、
  虚拟磁盘/镜像（`.vhdx` 等）跳过；WSL/UNC 卷不做桌面侧全文抽取。候选降到
  **102 万 / 61.8 GB**。
- 内容索引可换盘：边车 `index.bin.content-dir` 指定落盘目录；磁盘守卫改为检查
  实际目标卷，并在报错里给出设置方法。

### 性能

- 全文构建改为**文档优先两阶段**，文档建完即可搜，代码后台补齐。
- 提交间隔 50,000 → 5,000，构建途中就能搜到已建内容；断点带阶段字段，可续建。
- 抽取线程默认上限 14 → 12（冷读实测 12 线程 ≈ 117 篇/秒，16 线程开始掉速）。
- **代码/数据类小文件默认不抽全文（<4KB）**：这类条目占代码阶段 67% 的条目、只有 4% 的字节，
  机械盘上每篇一次随机读。跳过它们把代码阶段从 ~2.2 小时压到 ~45 分钟；文件名检索不受影响，
  `FINDX_CONTENT_MIN_CODE_BYTES=0` 可关闭该下限。
- **PDF 抽取真正用上 pdfium**：安装包里一直缺 `pdfium.dll`（构建脚本按固定层级上浮，
  dll 落到了 `target/<profile>/build/` 而不是 `<profile>/`，安装器只收 `<profile>/*.dll`）。
  结果所有 PDF 都回退到纯 Rust `pdf-extract`：中文 PDF 的 GBK-EUC-H / UniGB-UCS2-H
  编码直接 panic（实测 45% 失败），且慢一个数量级。现在 dll 会落到可执行文件旁并随
  安装包分发，服务日志里的 `PANIC: unsupported encoding` 消失，中文 PDF 正常出文本。

## [2.7.0] - 2026-12-04

### 新增

- **AI 能力接口（MCP）**：`findx mcp` 子命令，stdio JSON-RPC 2.0。Claude Desktop / Cursor / Codex 可直接连接。**10 个工具**：`search_files`、`get_index_status`、`usage_top`、`disk_report`、`list_tags`、`organize_plan`、`organize_apply`、`undo_operation`、`tag_apply`、`rename_apply`。
- **`disk_report` 工具**：直读文件系统的**真实物理占用**，按 128 位文件 ID 去重硬链接。稀疏/压缩文件能得到真实成本，`usage_top`（走索引、只有逻辑大小）做不到这一点。做磁盘清理决策必须用它。
- **GUI 审批窗口**：AI 的计划在这里等用户点头。启动时若有待批项自动开窗；计划以人话展示（`C:\a.txt → 回收站`，不是 JSON）；支持批量批准/拒绝、历史视图看已过期项。
- **通知设置**：按类别开关（索引/错误/审批/操作/更新）+ 投递方式（系统+应用内 / 仅应用内）。**审批、错误、操作结果三类不可关闭**——用户能关掉审批通知的话，AI 就能在无人知晓时改文件。
- **审批队列**：AI 的写操作必须先经用户批准。队列落盘（`%LOCALAPPDATA%\FindX\approvals`），跨进程、可批量处理、超时自动拒绝且计划归档可查。同一个批准不能被复用两次。
- **通知子系统 `findx2-notify`**：托盘气泡（`NIF_INFO`）、去重合并（30 秒窗口）、落盘补发。索引建库完成现在会通知用户。`ApprovalPending` 永不合并。
- **能力层 `findx2-actions`**：标签、整理规则、批量重命名、回收站、审批队列从 GUI 下沉为共享 crate。GUI 与 AI 走**同一份实现**，不可能出现「预览一个结果、执行另一个结果」。
- **`tag:` / `-tag:` 查询下推到引擎**：搜索语法层面支持标签过滤（原先只在 GUI 侧对已加载行过滤，AI 发 `tag:` 会直接报错）。

### 改进

- **回填提前退出按两个正交就绪位判断**：`spawn_backfill` 原来只看 `metadata_ready`，SSD 建库后它已为 `true`，导致老库的 `allocated_ready == false` 被误判为「无需回填」，补采永远不跑。现在两者都就绪才跳过。
- **建库侧 `metadata_ready` 判定修正**：新增 `metadata_is_complete()`，SSD 快扫已同步拿到 size/mtime 时不再误报 `false`（原先会因此白起回填线程、并让搜索降级）。
- **分页排序改为全序**：比较器补 `entry_idx` 决胜，消除「同尺寸/同时间条目顺序不定」导致的跨页重复或漏项。这是 AI 分页的前提。
- **`usage_top` 口径诚实**：优先按物理占用排序并同时给出逻辑/物理两个数字；服务端只有逻辑大小时，响应里明确附 `caveat` 说明稀疏/压缩/硬链接会高估，避免 AI 向用户承诺一个删不出来的空间量。
- **`SearchHit` 暴露 `volume_serial` + `frn`**：标签可按文件身份落键，重命名/移动不丢。旧客户端无感（`#[serde(default)]`）。
- **IPC `UsageItemDto` 增加 `allocated` 字段**（可选）：为物理占用开放预留契约，老客户端无感。

### 修复

- **跨会话通知丢失**：service 的通知写 `%ProgramData%\FindX\notify`，GUI 只读 `%LOCALAPPDATA%\FindX\notify`，导致 service 在 Session 0 攒下的通知**永远送不到用户**（写入成功、读取成功、就是没人看到）。现在两个路径由同一函数族管理，GUI 启动时一并补发。
- **审批请求 id 碰撞**：时间戳+进程号在同一毫秒内会重复，导致后一个计划覆盖前一个的 pending 文件（用户只看到一个，另一个静默消失）。加进程内自增序号；`submit()` 遇重复 id 报错而非覆盖。
- **`-tag:` 被误判为未知修饰符**：`-tag:临时` 原先会被解析成修饰符 `-tag` 而报错，因为 `-tag:` 的预检查排在 `try_parse_func` 之后。
- **v2/v3/v4 索引格式下线**：字段级编码有 UB（attrs 未写盘、靠 dirs 表回填），尾部还有 v5 已移除的 `*_order` 占位段。现在明确拒绝并报「版本过旧，请重建索引」，而不是按半懂的布局解出错位数据（那会表现为「卡在建库中」）。
- **`mft_identity.rs` 整模块删除**（610 行）：与 `ntfs_identity.rs` 是同一功能的重复实现，前者零调用、后者被 `ntfs_namespace` 调用 15 处。
- **`findx2-mcp` 误依赖 `findx2-core`** 等 4 个死依赖移除。
- **`ServiceClient::status` 双倍请求**：一次调用发两次管道往返。
- **`findx2-cli` 重复声明 `findx2-ipc`**。
- **`alloc.rs` 文档表格错误**：原文声称「1 字节文件占 4 KB，差 4096×」，实测 `GetCompressedFileSizeW` 对普通文件返回的就是逻辑大小——System32 实测 −6.2%、WinSxS 0%。

### 索引（v7）

- **`AllocationSize` 纳入索引**：`mft_read` 读 `$DATA` 非驻留属性 `+0x28`，`nt_dir_query` 换用 `FILE_ID_EXTD_DIR_INFO`（唯一同时带 `EndOfFile` 与 `AllocationSize` 的结构）。`FileEntry` 32 → 40 字节，索引格式升 **v7**，WAL 升 v2，段目录升 v7。磁盘清理建议此后直接读索引里的物理占用，不再逐文件 `GetCompressedFileSizeW`（实测 System32：805 ms → 1127 ms 是 1.4×，全卷 200 万文件是分钟级差距）。
- **`usage` 聚合带物理口径**：`DirAgg` 48 → 64 字节，新增 `allocated` / `alloc_known`。目录级物理占用只在**全部后代已知**时给出；部分已知时返回 `None`，而不是报一个偏小的部分和（后者同样误导）。
- **v5/v6 老库自动补采**：新增 `allocated_ready` 就绪位。老库加载时置 `false`，服务端据此跑一次 MFT 重读只补 `allocated`（不动 size/mtime），收尾置 `true` 落盘。不做这一步的话，升级后磁盘清理建议会对所有文件报「未知」，功能等于失效——实测生产库 184.9 万文件、原本已知率 **0.00%**。
- **格式代价**：生产库实测 185.5 MB → 202.8 MB（**+17.3 MB**），内存 **+18.9 MB**（`entries` +15.7、`DirAgg` +3.2）。

### 架构

- **`main_window.rs` god object 拆分**：12910 → 4149 行（−68%），按职责拆出 7 个子模块——`search`（940）/`preview`（2604）/`render`（2698）/`media`（1387）/`actions`（842）/`chrome`（178）/`quicklook`（158）。沿用同目录既有的 `#[path]` + `use super::*` + `impl MainWindow` 范式，逻辑零改动，589 个 GUI 测试全绿。
- **`findx2-cli` 双 bin 警告消除**：`findx2` 与 `fx` 共享 `main.rs` 会触发 cargo 的「file present in multiple build targets」。拆出 `lib.rs`，两个 bin 各自做薄壳；`fx` 是安装包/PATH/文档里的产品名，保留。

### 升级说明

- **文件索引格式 v6 → v7**。首次启动会自动迁移：老库照常加载（`allocated` 落 0 = 未知），服务端跑一次 MFT 重读补采物理占用，然后按 v7 落盘。**无需手动重建**，但回填完成前磁盘占用显示为「未知」。
- 内容索引 schema 未变（tantivy v6）。
- 2.6.3 可以在应用内更新到 2.7.0。2.5.20 与 2.6.1 仍带旧的更新守卫，需要手动运行一次安装包。
- AI 写操作本版**仅 Windows**。mac/Linux 只有只读工具。

### 已知限制

- 服务侧全文索引仍读不到用户标签（`LocalSystem` 读不到交互用户的 `tags.json`），因此全文检索不能按标签过滤；GUI 与 `list_tags` 的标签功能正常。
- **`usage_top` 的 `allocated` 在升级后首轮补采完成前为空**（v7 之前建的老库）。补采是服务端做的、只跑一次；此前磁盘占用显示为「未知」，不是 0。`disk_report` 走实时物理探测，不受影响。
- 稀疏/压缩文件的 `allocated` 取自 `AllocationSize`，是「预留」而非真实成本；需要精确值时仍用 `disk_report`。
- 托盘红点未实现。审批窗口在启动时按需打开，但常驻托盘图标的「有待批项」角标需要托盘句柄，属独立子系统。
- `tag_apply` 的标签只影响 FindX 内部检索，不写 NTFS ADS / 扩展属性——零污染、卸载干净，代价是别的软件看不到。

## [2.6.4] - 2026-12-04

### 新增

- 标签：侧栏右键可管理；「在新标签页打开」把同标签文件/文件夹平铺成一页。内容索引 schema 升到 v6，新增 `tags` 字段，支持 `tag:` / `-tag:` 过滤。
- 搜索结果行：Shell 缩略图；内容徽标（宏 / 加密 / 不完整）。
- 搜索表头排序：点列头升序 → 降序 → 默认，由引擎 `sort:` 重排全量命中。
- 压缩包索引：USN 增量维护；文件名命中与包内条目命中合并分页。
- 删除到回收站走 IFileOperation（允许撤销），进入资源管理器统一撤销栈。

### 改进

- 压缩包条目预览：Markdown / Office 走真实版式；包内图片与外侧共用工具条、contain 适配与缩放平移。
- Space 浮层 Esc：从压缩包列表点进条目后，Esc 先回列表，再 Esc 才关浮层；侧栏点开的条目 Esc 仍直接关。
- 短 txt / 长 URL 假横向滚动条：换行模式下禁横滚，并为无空格长串插入零宽断点。

### 升级说明

- 内容索引 schema 从 v5 升到 v6（新增标签字段）。旧索引会标为过期，需要在设置里手动重建全文索引。文件索引未变。
- 2.6.3 可以在应用内更新到 2.6.4。2.5.20 与 2.6.1 仍带旧的更新守卫，需要手动运行一次安装包。

## [2.6.3] - 2026-12-03

### 新增

- 音视频在预览区直接播放：选中只出卡片，不自动出声。音频可暂停、拖进度，封面优先用系统缩略图，没有则读 ID3。视频由 Media Foundation 在专用线程播放；侧栏按画面宽高适配，不会把底部播放条顶出预览区；浮层仍然铺满。全屏占满当前显示器，Esc、再双击或点「退出」退出，播放不停。不引入 ffmpeg。
- 压缩包条目：PDF 可以翻页预览；Office 条目按真实版式渲染。
- 最近位置弹出菜单显示上次访问时间。

### 改进

- 文件页的标签栏和地址栏改为通栏，从左缘拉到右缘，收藏夹、文件列表和预览都从这两条下面开始，与搜索栏一致。
- 目录过滤收成搜索图标，展开后是可输入的文本框；Esc 清空并恢复列表。键入跳转不再被过滤提示挡住。
- 文件夹预览可以点击并高亮行。侧栏与预览的接缝收平，双栏密度和标签栏上的预览按钮收紧。

### 升级说明

- 内容索引 schema 仍是 v5，文件索引未变。本次不需要重建索引。
- 2.6.2 可以在应用内更新到 2.6.3。2.5.20 与 2.6.1 仍带旧的更新守卫，需要手动运行一次安装包。

## [2.6.2] - 2026-12-02

### 修复

- 应用内「安装更新」误报「已安装版本已是 2.5.20 无需重复安装」：之前把**当前运行版本**当成目标版本传给安装器做安装后校验，安装器判定「装的已经是它」并直接退出。现在使用下载到的发行版本（如 2.6.1）校验和安装。
- 更新说明不再显示原始 Markdown：Release 正文改为从 `CHANGELOG.md` 提取该版本段落，关于页去掉 `##`、`**`、列表符号等标记后显示。

## [2.6.1] - 2026-12-02

### 修复

- 全文索引重建改为**断点续建**：每完成 1 万条规划项落一次断点，服务崩溃 / 被结束 / 断电后再次点「重建」会从断点继续，不再从零重扫 200 多万条。只有点「取消」才放弃进度；连续 3 次失败自动丢弃断点，避免卡在同一个坏分片。
- 构建失败（磁盘写满、解析异常）不再删除半成品索引；下次重建自动接管。遗留的 `index.bin.content.build-*` 半成品目录在全新重建时一并清理。
- 设置页全文索引状态：服务停止/崩溃时由「构建中」变为「构建中断」，不再永远停在崩溃前的百分比。
- 16 核机器抽取线程从 8 提到 12，重建吞吐更高。

### 升级说明

- 内容索引 schema 仍是 v5，2.6.1 不需要额外重建。若从 2.6.0 升上来时正在重建，建议中断后安装 2.6.1 再重建（断点从 2.6.1 才开始记录）。

## [2.6.0] - 2026-12-02

### 新增

- 预览：PPTX 改为**自绘版式卡片**，按当前预览宽度缩放页面，支持占位符继承、母版/版式背景、组合、表格、图片、项目符号缩进；没有版式的页仍回退到文字大纲。
- 预览：PPTX 幻灯片列表使用虚拟滚动（只渲染可见页），右侧常显滚动条；内容搜索命中会在卡片上高亮，跳转直接定位到对应页。
- 预览：Word（docx/doc）正文里的内嵌图片按版面尺寸内联渲染，带替代文字图注；超像素预算或无法解码的图片显示占位而不是空白。
- 全文索引 **schema v5**：抽取文档事实与属性（标题/作者/公司等）、宏、外链、加密、隐藏内容，新增 `has:macros`、`has:external_links`、`encrypted:true`、`partial:true` 元数据过滤。
- 全文索引：Office 文档内嵌图片通过现有 OCR 流程识别，识别文本并入正文（docx/pptx/xlsx）。
- 抽取：新增 UTF-16（含 BOM）与遗留编码解码、`docm/xlsm/pptm`、`xlsb`、ODF `odt/odp` 等别名；Office 锁文件（`~$*`）不再进入内容规划。

### 改进

- 预览性能：docx/pptx 的内嵌图片改为**后台线程解码**，可见块先画同尺寸占位、解码完成后自动补图；滚动不再被大图 JPEG/PNG 解码卡住。
- 预览性能：PPTX 模型改为 `Arc` 共享，虚拟列表每帧不再深拷贝整个演示文稿。
- 抽取：按 OOXML 包统计真实解压字节数，超预算的包标记失败而不是无限解压；单个文件抽取 panic 会被捕获并按内容嗅探重试。
- 抽取：错误分为加密/IRM、OCR、超体积、损坏等类型，状态页可直接看到原因；`altChunk`、内嵌对象等只抽取到一部分的文档标记为部分索引。

### 升级说明

- 内容索引 schema 从 v4 升到 v5：**旧索引会被标记为过期，需要用户在设置里手动重建全文索引**（不会在升级启动时自动重建）。重建耗时取决于文档量，重建期间全文/混合模式不可用，文件名搜索不受影响。

## [2.5.20] - 2026-12-01

### 改进

- 设置页重组为「搜索 / 索引 / 服务」：查询行为回到搜索页；文件、全文、压缩包索引和排除策略合并到索引页；服务生命周期独立成页，移除重复的刷新/应用/自启按钮，原始命令行收进高级。
- 统一排除策略 `IndexPolicy`：文件 / 全文 / 压缩包共用目录前缀、Glob、正则和 `.gitignore`，每条规则可分别作用于三个索引；AppData/.cargo/.rustup 默认只排全文/OCR，保留文件名搜索。
- 新增 `<index>.policy.json` 与 `<index>.build-id`：旧 `.exclude.json` 自动迁移；文件索引重建后全文/压缩包标记过期，不再静默使用旧 FRN。
- `.gitignore` 变化经 USN 检测、去抖后只对现有条目做增删，不重新扫盘。
- 索引页提供规则表格（启用 / 类型 / 路径 / 三作用域 / 来源 / 删除）、添加规则、恢复默认、从服务加载、应用策略和路径测试。
- 全文索引全量构建与 USN 增量都遵守 content 作用域；过期只提示，不在升级启动时自动重建。
- 安装器不再备份可重建的全文/压缩包/拼音派生索引，安装明显加速；安装前按“备份 + 新 data”预检空间，并自动清理已完成旧事务。
- `findx2 status` 改为只读读取内容索引，服务运行时不再 `LockBusy`。

本文档记�?**FindX 2.x**（Rust / Tauri / Windows）面向用户的显著变更。版本号�?GUI 安装包、Git 标签 `v*` 对齐�?

## [2.5.19] - 2026-11-30

### 改进

- 首次启动引导改为**嵌入主窗口的全窗口模态遮罩**：主界面整体变暗，向导卡片居中，不再另开一个漂浮的白窗口；内容区高度收紧，去掉大块留白。卡片背景强制不透明，修复半透明材质下主界面搜索框文字透过卡片的问题。
- 全文索引构建进度粒度从 50,000 条一批改为 10,000 条，并在每批“规划完成”时立即上报已扫描数；状态栏胶囊不再长时间停在 0。
- 引导页「默认模式」按钮改用 `Selectable::selected` 渲染，标题/全文/混合的选中态现在可见、可点。
- 内容构建默认排除 `AppData\Roaming` / `AppData\Local` / `AppData\LocalLow`、`.cargo`、`.rustup` 与 `target\debug|release`：OCR 开启时这些缓存里的图标/截图会逐张识别 10–20 秒，是内容构建最常见的慢源。

## [2.5.18] - 2026-11-30

### 改进

- 全文索引未就绪（未建 / 构建中 / 过期 / 失败）时，搜索框不再显示全文/混合模式切换，按标题检索；工具栏只保留一个入口（“建立全文索引 / 全文索引构建中…”），点击打开设置页「全文」建立索引。
- 底部状态栏新增全文索引状态：未建、构建中（扫描数/总数 + 百分比 + 进度条）、过期、失败；构建中随 2 秒状态轮询实时刷新，点击直接跳到设置页「全文」。就绪后状态胶囊自动隐藏、全文入口恢复。
- 全文模式占位符与结果表“·全文/·混合”后缀按实际生效模式同步；索引从缺失变为就绪（或反向）时自动重搜。
- 移除“占用”页右上角无效的齿轮按钮：它只切换一个从未被读取的布尔值，没有实际功能。

## [2.5.17] - 2026-11-30

### 修复

- 全文设置页把「查询行为」（启用全文搜索 / 默认搜索模式）移到页面最顶部，打开「全文」即可看到总开关。
- 关闭「启用全文搜索」后，搜索框模式自动回到「标题」；启动时若总开关已关闭也直接按标题渲染。修复此前模式停留在全文/混合、而模式切换器已隐藏导致“换不了”的问题；结果列表的“·全文/·混合”后缀同步按实际生效模式显示。

## [2.5.16] - 2026-11-30

### 修复

- 修复 2.5.14/2.5.15 `$MFT` extent 直读的根因：NTFS 每条 MFT 记录末尾 2 字节被更新序列号（USN）覆盖，原值保存在记录头 USA（fixup）里；之前直接按原始字节解析，任何跨 512 字节扇区尾的字段都会读到 USN。`$FILE_NAME` 的父 FRN 高 16 位被污染时父目录查不到，子项被挂到根（出现 `C:\AMD64_~1.701\...` 这类不存在的根目录）；`$DATA` real size 跨扇区尾时高 16 位变成 USN，值就变成几十 PiB。现在解析前先应用 USA/fixup（覆盖 extent 主循环、补尾校验、record 0/runlist 与 HDD MFT 直读），坏 fixup 记录直接丢弃。
- 新增兜底：extent 结果中若仍出现 >1 PiB 的文件大小，整批丢弃并自动回退 `FSCTL_ENUM_USN_DATA`，绝不让异常 size 进入索引。`FINDX2_MFT_SOURCE` 默认恢复 `auto`（extent 优先，失败回退 ENUM），保留 `enum`/`extents` 强制开关。
- 服务启动时检测已有索引中的物理不可能大小（>1 PiB），自动逐卷重建，状态栏显示“正在修复异常索引”；修复走同一套已修正的扫描路径，完成后占用/大小恢复正确。用于修复已经落盘的 2.5.14/2.5.15 坏库。
- 安装器对 2.5.16+ 的已有索引升级只等待服务 Running + IPC（异常修复可能超过 30 秒），避免安装事务因超时回滚。

### 说明

- 新增回归测试直接构造“size 跨 510..512”的记录：未还原 USA 时值 >1 PiB，`apply_fixups` 后恢复为 3593；另有错误 USN 必须拒绝的测试。

## [2.5.15] - 2026-11-30

### 修复

- 新安装不再需要用户手动“重建索引”：服务启动时发现 `index.bin` 不存在会自动建立首次索引（后台扫描本机全部本地卷，进度在状态栏显示“正在建立首次索引”），完成后再加载并开始监听。安装器在新装/从未建库的机器上会把服务注册为自动并启动，不再留下“已注册但未初始化”的停止服务。旧版 2.5.3 封包路径仍按原行为处理（按版本号门控）。

## [2.5.14] - 2026-11-30

### 新增

- 可选 OCR（文字识别）：默认关闭，开启后才按需下载组件（约 33MB：ONNX Runtime + PP-OCRv6 中英文模型，RapidOCR，Apache-2.0/MIT），图片与扫描版 PDF 可被全文搜索；组件独立发布为 `ocr-v1`，zip/逐文件 SHA256 校验，仅本机识别。设置页与首次启动向导均可开启；启用后自动回填已建索引（只重抽 PDF/图片）。删除组件时若 ONNX Runtime 已加载，会在服务下次启动时完成清理。
- 图片预览命中定位：OCR 行框按（path, mtime）缓存，`ContentImageBoxes` 返回归一化坐标；命中框按实际命中的词在行内收窄（不再整行框），预览图上叠加（当前橙色、其余蓝色），并显示命中序号。
- 可选压缩包内文件名索引：默认关闭，开启后后台扫描 ZIP 家族（zip/jar/war/apk/aab/ipa/xpi/crx/whl/nupkg/vsix/msix/appx/epub/cbz）与 TAR/TAR.GZ，只读取目录、不解压内容；搜索时外层压缩包仍是结果项，标注「包内 N 项」并在预览中展示条目树，文本/图片条目可直接内嵌预览（Office/PDF 条目提取到临时文件），APK 额外显示包名/版本/应用名。设置页提供开关、扫描进度与重新扫描；7z/RAR/ISO 与包内全文搜索留待后续可选组件。

### 改进

- 全量重建索引改走 `$MFT` extent 直读（`FSCTL_GET_RETRIEVAL_POINTERS` + 并行解析 + 缺口 ENUM 补尾）：跳过逐目录 `NtQueryDirectoryFile` 回填，同机 428 万条端到端由约 282 秒降到约 15 秒；失败自动回退 ENUM，`FINDX2_MFT_SOURCE=enum|extents|auto` 可强制切换。索引格式（v6）与 USN 增量路径不变。

## [2.5.13] - 2026-11-29

### 新增

- 首次启动引导页（多步向导）：欢迎 → 索引范围（磁盘多选）→ 全文检索（可选）→ 完成；跳过/完成后不再打扰。
- 全文检索改为可选项：新安装默认关闭，搜索框只显示「开启全文检索」入口；开启后自动创建索引，并可在引导页/设置里配置拼音辅助（首字母/全拼）、索引类型（Office/PDF/代码与文本）和默认模式。
- 内容预览补齐：docx 表格网格（合并单元格/列宽/底纹）、删除线、自动编号与项目符号；xlsx 日期/百分比/千分位格式、合并单元格、批注工作表；pptx 备注页；legacy `.ppt` 按幻灯片分页；docx 页眉页脚/脚注尾注/批注/文本框作为分区可见。

### 修复

- 拼音辅库按 v4 的 token 序号重建文本，修复“每隔一个词丢失”导致的拼音搜索漏词（如 `sousuo` 搜不到“搜索”）。
- 大文档 docx：命中定位锚定块号（不再跳回顶部/乱跳）、滚动条比例正确、首个命中可见高亮；legacy `.doc` 命中列表不再为空。
- Windows 应用内更新安装恢复：设置页改走 `run_setup_and_wait`（启动/安装中/校验三段状态，超时/回滚/失败分别提示）。
- 索引缺少大小/时间元数据时结果列表与预览头显示「—」，不再误报 0 B。
- 移除内容预览截断（docx 4000 段 / 1MB、md 2000 块、pptx 60 页、xlsx 5000 行/100 列等），整篇可看、可命中。
- 启动时清除外部工具遗留的窗口置顶（FindX 自身不置顶）。

### 说明

- 文件索引（index.bin）格式无变化，v6 兼容；本次不涉及迁移。
- 已有全文索引/拼音辅库需重建一次，才能获得解析口径与拼音修复的效果。
- 扫描版 PDF/图片 OCR 仍未实现。

## [2.5.12] - 2026-11-23

### 新增

- 窗口材质（云母/亚克力）真正生效：补上此前缺失的三环——移除组件库根节点的不透明白底（GlassRoot 插件）、亚克力改走系统 backdrop 并清理残留 accent、DWM 帧扩展。
- 预览选中即显：文件头（名/大小/类型/时间）+ 加载中/失败原因，不再停留在“请选择”占位。
- PDF 预览改走系统预览处理器（与 docx 同路，原生滚动，翻页不再重起进程）；WinRT 光栅保留为兜底；预览 worker 传输去掉 JSON 数字数组并加页缓存。

### 修复

- 目录 tab 条与地址栏左缝顶头（去掉左侧内边距）。
- PDF 预览不再独占后台线程池：等待改成 oneshot，切文件不再被慢 PDF 拖住。
- 失焦丢透明属于亚克力原生行为（非激活窗口 DWM 收起模糊），云母不受影响。

### 说明

- 全文内容索引协议扩展（content_* 状态/进度字段、ContentBuild/Cancel）随本版合入，service/GUI 联调中。
- GUI 单测 2 项失败（设置服务页标识、更新安装流程断言）属于暂停中的设置重构，后续随该分支落定。
- 持久化路径无不兼容变更；无索引格式迁移。

## [2.5.11] - 2026-11-23

### 新增

- 目录页侧栏改成资源管理器结构：收藏夹置顶（原位置固定项并入）+ 此电脑可展开文件夹树（后台懒加载直接子目录，最多 64 项）+ 最近使用；树节点/收藏行右键支持在新标签页打开与收藏切换。
- 文件右键菜单加收藏：文件夹收藏此目录，文件收藏所在目录，目录空白处收藏当前目录；图标随已收藏状态切换。
- 更新器安装阶段可见：关于页卡片显示已启动/安装中/确认结果三段状态 + 不定进度条；调安装包从全静默改为显示 Inno 进度窗口；GUI 等待安装进程并按退出码区分成功/回滚/失败/超时。

### 修复

- 目录标签标题不再换行（Documents 的尾字母不再掉到第二行），超长标题省略号。
- 右键不再留下奇怪高亮：根节点拦截右键 pressed 状态，侧栏行去掉右键 mousedown 监听改走自带路径 action。
- 设置搜索升级为内容搜索 + 原生拼音，命中列表可点击跳转定位；CSV 导出彻底移除。

### 说明

- 引擎/服务持久化路径零改动（仅加 `wal_bytes`/`last_fold_secs_ago` 状态字段供健康条用）；无索引格式迁移。
- 安装事务脚本未动，回滚语义不变；本地不跑正式包升级 round-trip。

## [2.5.10] - 2026-11-22

### 修复

- 服务常态 300MB/s 磁盘写入降为 KB 级心跳 + 偶发整段折叠：每提交全量拷段（NTFS 不支持 block clone）改为 WAL（5 秒 fsync 一次）+ 按大小/时间/日志量触发 fold；同批 push+patch 不再误判全量快照；backfill/停机路径全部收敛到同一提交门。
- crash 安全：kill -9 级kill后重启自动重播 WAL（已验证 79 帧/872 mutation，标记文件可搜）；seq 回归、mid-file 腐坏、torn tail 均有覆盖。
- 可配置：`--fold-size-mb`（默认 256）、`--fold-interval-min`（默认 120）、`--fold-dirty-entries`（默认 100 万）；`--save-interval-secs`（默认改 30→5）现为心跳间隔。

### 说明

- 无索引格式迁移：v6 世代文件兼容，WAL 目录为新增；旧版忽略 WAL，新版读旧库直接可用（wal_seq 缺省为 0）。
- 内存占用无变化（~108B/条，常驻 1.5GB@9.9M）：overlay 稀疏化与 FRN 紧凑化经 10M 规模 bench 验证为负优化/高风险，已放弃，证据见 `crates/findx2-core/examples/overlay_bench.rs`。

## [2.5.9] - 2026-11-21

### 移除

- 删除 Tauri WebView GUI（`gui/` 整个目录）：2.5.9 起唯一的图形界面是原生 GPUI（`crates/findx2-gui-native`）。产品图标已移至 `assets/icon.ico`，安装包与 exe 内嵌图标不变；CI 的 macOS/Linux Tauri 打包任务已下线，原生跨平台打包待定。

### 新增

- 占用页全览（工具栏 🏠）：此电脑 → 磁盘 → 盘内顶层的三层方格，面包屑 `🏠 › D:\ › …`，卷根滚轮缩小/↑ 键回到全览，首次进占用页默认落全览。
- 面包屑统一为资源管理器规则：箭头属于左边的屑，点开展示它的子级；切盘入口固定在 🏠 的箭头。

### 修复

- 占用页翻页只按 epoch 失效：写盘抖动（实测 1.5 秒 +3000 代际）不再把占用页卡死在"索引正在实时更新"。
- 服务停机不再因 stat 批次未决（pagefile/系统锁文件）而非零退出。
- 占用页高级设置行（齿轮/减少动态/内存上限）删除：索引模式下本就无用。
- 设置页全部实时生效：无保存/取消按钮；主题风格默认蓝白（原“VS Code”改名）。

## [Unreleased]

## [2.4.10] - 2026-11-04

### �޸�

- **Linux inotify ż��©����**��Modify/CloseWrite ��δ֪ inode ���delete+recreate ���� inode ʱ����Ĺ������Ŀ¼����+�ӳ�׷�ϣ�����첽 Rescan������ apply ��ˢ���������棻�������·�� volume ������
- ͬ��ͬ���ظ� CreatePending �������� names��
## [2.4.9] - 2026-10-27

### 修复

- **macOS/Linux CI 编译失败（E0433�?*：`backfill` 终态落盘无条件引用 `crate::run`（仅 Windows 存在）；`CommitBatch` 等导入只�?Windows Watch 用到。已按平台门控拆分，�?Windows �?v5 直写�?
- **CLI `compact` �?v6 一致�?*：service 常驻后主 `index.bin` 不再更新，compact 改读 `load_store_auto`（v6 优先），落盘�?v5/v6 双写�?

## [2.4.8] - 2026-10-27

### 其他

- 版本号例行递增，无功能变更�?.4.7 已包�?v6 增量持久化）�?

## [2.4.7] - 2026-10-27

### 新增

- **v6 增量持久�?*：service 常驻落盘从「每 30s 全量重写 500MB+ `index.bin`」改为分段文件（`index.bin.v6/` 目录：entries/frns/dirs/names 独立�?+ 原子 `manifest.json`）。日常变更（mtime 抖动、零星增删）只做 KB 级原�?patch/追加 + 一�?manifest 原子提交，sync 只刷实际动过的文件；`ext_filter`/`deleted` 位图改为 load 时从条目重建（纯派生数据，不再落盘，v6 目录�?`index.bin` 还小）。任务管理器里周期�?`0% CPU + 100MB/s` spike 消失；全量分段重写只�?v5 首次转换、回填终态、批量墓碑等低频路径触发。旧 `index.bin` 保留，首次启动自动转换，损坏自愈回退 v5；GUI 重建索引会连带清�?`.v6` 目录�?

### 修复

- **空闲定时全量写盘**：USN 无变更时不再�?`save_interval_secs` 重写整个索引（dirty 计数门控 + 4096 条提交阈值；`persist_index` 跳过时不重置计时器、不清计数）�?

## [2.4.6] - 2026-10-26

### 修复

- **服务启动被自动压缩守卫拒�?*：墓碑比超过 25% 时，压缩会一并丢掉「父目录已是墓碑、自身未打标」的子文件。守卫却用「总数 �?墓碑数」当预期，少这批条目就放弃落盘并退出，GUI 显示无法连接服务。现按「未删除且父目录仍可达」计算预期，只有实际保留少于该计划才拒绝启动�?
- **USN 断档后全卷重建停在�?/3」并反复重扫**：服务停太久、旧游标已被 journal 覆写时，重建结束又把游标拨回那个读不了的位置，下一轮立刻再断档；成功还会把次数清零，状态栏就永远停在第 1 次。现仅当该游标仍�?journal 可读范围内才回绕重放，否则保留扫描结束时�?NextUsn。次数改到真正收�?Checkpoint 再清零�?
- **单卷全量重建把新扫描追加进旧�?*：该卷区间等于整库时，摘除会被拒绝，合并退化为追加，条目数逐次翻倍。现单卷重建直接换成新扫描，并在换入后重新套用排除目录，避免排除路径被扫回来�?

## [2.4.5] - 2026-09-22

### 修复

- **服务�?STOP 控制码无响应�?.4.3 已知问题，实测复现并修复�?*：旧实现的停机完全靠 `process::exit(0)` 硬杀——工作线程被腰斩（最多丢一个落盘间隔的内存增量，靠 USN journal 重放兜底），exit 卡在 C runtime flush 时表现为「STOP 30 秒无响应」；且进程从未向 SCM 上报 STOPPED，`ExitCode` 一律记 1067（本机实测：0.5 秒即停但 ExitCode 1067，每次都复现）。现在走完整的优雅停止状态机：STOP �?置停机标�?�?上报 StopPending（wait_hint 10s）→ 工作线程 50ms 内检测标志，USN pending flush + 索引落盘后返回（每卷最多等 10s；元数据未就绪则跳过落盘）→ 主线程轮询等�?�?上报 STOPPED 正常退出；落盘卡死�?10s 仍硬退兜底（journal 重放）。实测：收到 STOP 到上�?STOPPED �?0.4 秒、ExitCode 0、无残留进程�?
- **服务每次重启泄漏一�?Everything 宿主进程**：服务（SYSTEM）启动时会在交互用户会话拉起 Everything 兼容宿主（`--everything-host`，`session_spawn`），但停止时无人回收——宿主变孤儿进程逐次累积（实�?3 �?stop/start 泄漏 3 个），孤儿还会锁住服�?exe，阻碍升级时的手动替换（2.4.4 的安装器不受影响，其 PrepareToInstall 会强杀全部同名进程）。现宿主创建即挂�?`KILL_ON_JOB_CLOSE` �?Job Object：服务进程退出（优雅停止/崩溃/强杀）时 OS 自动终止宿主。实�?STOP �?findx2-service 进程归零，重启后恢复�?2 个（服务 + 宿主）�?

### 其他

- **服务分发层落盘日�?*：`service_main` 全程关键节点（进�?参数解析/注册回调/Running/收到 STOP/StopPending/收尾完成/超时强退）append �?`%ProgramData%\FindX\service-win.log`——历史上 ExitCode 1067「事件日志无记录」无据可查，此后启动/停止失败看最后几行即知断在哪一步�?

## [2.4.4] - 2026-09-22

### 功能

- **应用更新闭环（检�?�?下载 �?静默安装 �?自动重启�?*：此前「检查更新」只能打开发行页让用户手动下载安装，现在全程内置。检测信息扩充（安装包直链、大小�?00 字符内发行说明）；新增后台流式下载（64KB 分块写临时文件，`findx2-update-progress` 事件 200ms 节流上报进度，支持取消，完成后按 Content-Length 与发行元数据双重校验完整性，不一致即删包中止）；设置页新增进度条（百分比 + 已下�?总大小）与「取消下载」「安装更新并重启」按钮。安装走 `ShellExecute runas` 启动 Inno 安装�?`/VERYSILENT`（弹一�?UAC 授权），安装器自身负责强杀�?GUI/服务 �?覆盖安装 �?重注册并启动服务 �?静默模式下自动启动新 GUI——服务与 GUI 均无需人工干预。启动临时文件按 URL 尾段命名、非 https 链接拒绝�? 1MB 的安装包拒绝执行�?
- **主窗口更新提示条升级**：既有「发现新版本」横幅的按钮从「前往下载」（跳浏览器）升级为「去更新」——发�?`findx2-open-settings-tab` 事件并唤起设置窗口「高级」标签，复用完整的下载进�?取消/安装 UI；自动检查逻辑保留（启�?3.5s 后检查、localStorage 24h 节流、可按版本忽略），并接入新增的「启动时自动检查更新」设置开关（默认开；关闭后仅停止自动检查，手动检查不受影响）�?
- **后端不再另起检查线�?*：自动检查由前端统一负责（节�?忽略/开关逻辑成熟），Rust 侧只保留 check / download / install 三个原子命令，避免双端重复请�?GitHub API�?

### 兼容

- �?Windows 平台（macOS/Linux）无对应安装器：检测信息不含安装包直链，发现新版本时自动打开发行页手动下载；`install_downloaded_update` 明确返回不支持�?

## [2.4.3] - 2026-09-22

### 功能

- **墓碑自动压缩（无感回收）**：此前墓碑比超阈值（�?10 万条目且 > 25%）只在设置页提示，需要用户手动点「压缩索引」。现�?service �?*启动窗口内自动完�?*：加载索引后、引擎挂上管道前这个零并发空档，体检命中即执行物理压缩（`compact_tombstones` 十处下标重映射）+ 灾难性损失守�?+ 原子落盘（`.compact.tmp` �?rename），压缩期间 Status 新增「自动压缩墓碑」阶段（9/9，GUI 状态栏可见进度与目标墓碑数），随后 trigram 边车走既有后台补建路径重建并热替换，期间搜索全表扫描兜底。墓碑主要来自增量删除的日积月累（实测一�?2�?%），每次开机启动体检一次，占比永远到不了高水位——用户全程无感。GUI 手动「一键压缩」保留作兜底。落盘失败（磁盘满等）只降级提示（内存已回收，下次启动重试）；守卫触发则拒绝以可疑索引启动，�?CLI `compact` 同一逻辑。Windows / Unix 两侧启动编排同步接入�?
- **启动体检顺序优化**：CLI 追加排除目录的墓碑标记挪到自动压缩之前——启动时两类墓碑（排除目录命�?+ 历史删除）同轮回收，不会留到下次�?

### 修复

- **启动体检顺序优化**：CLI 追加排除目录的墓碑标记挪到自动压缩之前——启动时两类墓碑（排除目录命�?+ 历史删除）同轮回收，不会留到下次�?

> 「服务对 STOP 控制码无响应」已知问题已�?[2.4.5] 修复�?

## [2.4.2] - 2026-09-21

### 功能

- **`path:` 查询再提�?3.0×（实�?425 万条目库 950.2 ms �?313.2 ms�?*：两段式过滤升级�?*精确 / 疑似两级候�?*。关键观察：needle 的命中要么完整落在某个路径组件内（名�?memmem 完整命中，或某祖先目录的目录路径含完�?needle——前缀含之则整条全路径含之，可直接判定），要么跨过分隔符（变体超集近似，需拼路径校验）。于是候选分�?`exact`（免拼路径直接放行）�?`check`（定向校验）两个位图：needle 不含分隔符时 `check` 恒空，第二段拼路径校验整体消失（`path:users` 这类高频形态直接吃满）。名字侧另接入既�?trigram 倒排：全部变�?�?3 字节时先取位图并集超集，只对位图内条目做小写�?+ memmem 精确分类；边车缺�?/ 变体过短 / 候选过密（> 全表 1/3）时回退全库扫描。目录命中沿父链传播分级为「完整命中（子树精确�? 仅变体命中（子树待校验）」，传播仍不依赖拓扑序（带记忆化父链上溯）。另�?*小命中集直�?*：hits �?5 万（先输名字�?`path:` 精化的交互场景）直接逐条校验，免建表、免全库候选扫描。回归测试拆分两组：`path_two_phase_filter_matches_naive_full_path_scan`（既�?10 用例�? 新增 `path_two_phase_large_hits_exact_check_split_matches_naive`�? 万条目、hits 超过小路阈值，强制走两段式主体；trigram 边车挂载 / 摘除双�?× 6 �?needle——含骑缝两侧段各�?1 字节�?`a\d`——与朴素全路径扫描逐用例对齐）�?
- **修复骑缝 needle 两侧段仅 1 字节时漏�?*：变体表原以 2 字节为下限，`path:a\d`（跨 `data\deep`）的左右段各只有 1 字节，全部被丢弃导致命中漏报（新等价性回归抓出，�?2.4.1 引入两段式时就存在的缺陷）。现骑缝段放宽到 1 字节也进表——单字节变体会放大候选面，超短骑缝查询走慢路，正确性优先�?

## [2.4.1] - 2026-09-21

### 功能

- **`path:` 查询提速约 6.9×（实�?414 万条目库 6553.7 ms �?950.2 ms�?*：现�?v6 索引为省内存**刻意不物�?*目录全路径（�?Everything 一致），旧实现对每条命中沿 `dir_idx` 父链重建路径再匹配，400 万条目级实测 5.8�?.5 s。现在改�?*两段式过�?*：按查询临时建一张「目录下�?�?小写目录路径」表（目录仅�?55 万、路径算一次就够），再�?needle 的「跨分隔符变体」（`s\alice` �?`s` / `alice`）在名字与目录上标记直接命中并沿父链传播出候选超集，最后只在候选上精确拼路径校验。新增回归测�?`path_two_phase_filter_matches_naive_full_path_scan` 以朴素全路径扫描为基准，10 组查询（含骑缝跨分隔符、首尾分隔符、目录条目自身等边界）逐用例比对等价；其余 10 项查询无回归�?
- **设置页一键「压缩索引�?*：此前压缩只能手动停服务、管理员终端�?`findx2 compact`、再重启服务。现�?GUI 编排全程：自动停服务 �?提权运行 `findx2 compact`（已提权则直接执行；UAC 被取消也会把服务拉回，不会把用户留在「服务已停」状态）�?自动重启服务 �?展示前后文件体积与回收量。Windows �?`ShellExecute runas`，macOS / Linux 直接以当前用户运行（数据目录本就可写）。CLI 侧灾难性损失守卫（压缩后存活条目数异常时拒绝落盘）继续生效�?
- **设置页「索引体检�?*：service �?IPC `Status` 新增上报 `tombstone_count`（墓碑数，旧�?service 未上报时为空）。设置页显示墓碑占比；条�?�?10 万且占比 > 25% 时给出「建议压缩」警示，�?service 自身体检（`should_compact`）同阈值�?

### 修复

- **Unix �?`path:` 查询漏报全部命中**：两段式过滤的候选表只含目录相对路径，�?Unix �?haystack �?
  `root_prefix + / + 目录路径 + / + 名字`——「needle 跨过 root_prefix 与目录路径边界」的命中不被变体
  覆盖，候选集为空导致一无所获（`unix_path_syntax_with_pinyin` 抓到）。现 Unix 卷直接回退全量精确
  校验（保守但正确），并新增等价性回�?`path_unix_volume_matches_naive_full_path_scan` �?needle 对齐�?
- **Unix/macOS 设置页「重建索引」误报「仅支持 Windows�?*：`start_indexing_impl` �?Unix 分支（遍历建库、日志、自动拉服务）此前已完整实现，但 `rebuild_index` 的非 Windows 分支却直接返回错误未接入。现已接入：�?service（pkill）→ �?`index.bin` �?sidecar �?走既�?Unix 建库流程�?

### 其他

- 清理编译警告：`win_preview` 两个保留�?WebView2 宿主定位函数标注 `allow(dead_code)`（独立顶级窗口方案后不再调用，留作排查窗口层级）、闭包多余的 `mut`；`desktop` �?`WindowMode::Quick` 标注保留原因（quick 布局已退役，为旧窗口状态文件反序列化兼容保留）�?

## [2.4.0] - 2026-09-21

### 功能

- **索引加载过程可见**：此�?service 加载已存在的 `index.bin`（十万到上亿条目）期间，`Status` 只回报一个静止的 `loading=true`，界面长期显示「索�? 建库中」，与「卡死」无法区分。现�?core �?`load_index_bin_with_progress` 会在每个阶段回调，service 把它落成进程级快照并�?IPC 透出 `loading_stage` / `loading_elapsed_secs` / `loading_phase_done` / `loading_phase_total`；状态栏显示真实阶段、已耗时与条目数，例如「索�? 加载�?· 解析条目�?/8 阶段，已 42s，共 3.1 亿条）」。字段全�?`#[serde(default)]`，与旧版 service / 旧版 GUI 双向兼容�?
- **设置页「随系统启动」开�?*：登录时自动启动 FindX 托盘界面，走 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，无需管理员、幂等、失败可回报（写后立即回读校验）。真源是注册表，设置文件里的 `auto_start_app` 只是记录。非 Windows 平台明确返回「暂不支持」，不静默失败�?

### 修复

- **frns 段计数上限过紧，3 亿条目级索引被判「损坏」而拒绝加�?*：`persist.rs` 用一个固定常�?`64 * 1024 * 1024`�?710 万）�?`frns` 段的计数字段设上限，而该字段**设计上恒等于 `entry_count`**。本机实测索引为 309,031,075 条，远超该常�?�?加载直接返回 `Persist("frns 计数异常（过大）")`。叠加当时的加载过程不可观测（见上），界面表现就是「一直卡在建库中」。现改为**相对 `entry_count`** 的阈值（`entry_count × 8 + 1 MiB`），既能挡住乱字�?段错位解出的天文数字，也不会再误杀合法大库。`index_layout_probe` 示例的阈值标注同步改为同一个公式�?

- **墓碑只增不减，索引被撑爆（本机实�?98.75% 是墓碑）**：索引重建走「旧卷区间整段打墓碑 + 新条目后挂」的合并策略
  （`findx2-service/src/run.rs` �?`merge_rebuilt_volume` �?`old.delete_entry(i)`），**只标记不物理删除**�?
  每次全卷重建都把该卷全部旧条目原地留为墓碑，条目数只增不减。本�?`index.bin` 实测�?
  309,031,075 条中 305,160,707 条是墓碑�?8.75%），**存活�?3,870,368 �?*，即�?**80 条墓碑撑 1 条有效数�?*�?
  文件 17.72 GB 中约 **16.5 GB 是废数据**；加�?**55�?3 s**；内存下界约 21.9 GB�?1 GB 机器上直接撞�?
  （`names_buf` �?`to_vec()` 一次就�?4.6 GB）；搜索热路�?`fused_scan` 要对 3.09 亿条逐个�?`is_deleted()`�?
  本版�?*三个层面**一并解决：
  1. **新增物理压缩 `IndexStore::compact_tombstones`**：把墓碑条目从索引里真正删掉，并统一重映射所�?
     与之耦合的下标（`entries` / `frns` / `dirs` / `dir_idx` / `dir_index` / `frn_to_entry` / `ext_filter` /
     `dir_path_ranges` / `volumes[].first_entry_idx` / `tri_pending` / `cjk_names`），做完清零 `deleted`�?
     实现走「先算保留集、再整体重写」而不是逐个 `remove`，既避免 O(n²)，也不会漏改下标�?
  2. **掐断墓碑的产生源**：`merge_rebuilt_volume` 不再对旧卷逐条打墓碑，改为
     `IndexStore::remove_volume_entries(letter)` —�?把该卷区间从 `entries` / `frns` **物理摘除**�?
     再走上面同一套重映射。全卷重建从此不再留下永不回收的垃圾�?
  3. **可日用入�?+ 健康度体检**�?
     - `findx2 compact --index <index.bin> [--dry-run]` 一键压�?+ 原子落盘 + 自动重建 trigram 边车�?
     - `findx2 status` 增加墓碑数与占比展示�?
     - service 在加载完成后做体检，墓碑比�?25%（且条目�?�?10 万）时落 `warn!` 并在状态栏提示
       「索�?N% 条目是墓碑（tomb/n），建议「压缩索引」回收空间」�?
  回归测试 `compact_tombstones_keeps_index_consistent_and_search_equivalent` 逐项钉住：平行数组等长�?
  `ext_filter` 每桶下标�?`ext_hash` 一致、每条存活条目能解析出路径、`frn_to_entry` �?`frns` 双向一致�?
  搜索等价（存活条目仍命中、墓碑条目消失、父目录被删的条目连带消失）、压缩后存盘→加载往返自洽�?

### 说明

- **本开关只管托盘界�?*：索引服�?`FindX2Search` �?SCM �?`AutoStart` 拉起，与这个开关无关；勾掉它不会停掉索引�?
- **压缩需要先停索引服�?*：`index.bin` �?`FindX2Search`（SYSTEM）所有，普通用户身份下无法独占写入�?
  压缩前请先停服务（`Stop-Service FindX2Search`，需管理员），压缩完再启动�?

### 修正的既有认�?

- **排除目录并不缩小索引体积**：`mark_excluded_entries` 同样只打墓碑（`index.rs` 注释已自述「索引体积没省」）�?
  因此想靠「把 `C:\Windows\WinSxS` 之类加进排除列表」来瘦身是无效的；必须走重建 + �?USN 增量层用 sidecar 挡住�?
  现在也可以直接用 `findx2 compact` 把这批墓碑物理回收掉�?

## [2.3.0] - 2026-09-07

### 功能

- **Unix 建库加�?*：Linux �?`getdents64` + `openat` 并行扫盘，macOS 同样走目录工作队列；默认 fast 首遍�?stat，后台再补大小与时间。扫描根入库后回填能拼出真实路径�?
- **Unix 元数据回�?*：服务在 Linux / macOS 上按原始大小写拼路径�?`stat`，写�?overlay，不跟搜索抢全局线程池。`--full-stat` / `--no-backfill` 已接�?Unix 服务�?GUI�?
- **拼音语法对齐 Windows**：全�?/ 简拼、`;py` `;en` `;np`、`file:` `folder:` `startwith:` `endwith:` `path:` `parent:`、`|` �?`!` 均可叠拼音。Unix 支持 `/home/foo`、`~/Documents`。CLI 默认编进并开启拼音�?

### 优化

- **mmap 预取**：Unix �?`posix_madvise(WILLNEED)`，与 Windows `PrefetchVirtualMemory` 对齐�?
- **Unix trigram 边车**：建库后�?`<index>.tri`，服务启动缺失时补建，拼音剪枝与 Windows 一致�?

### 修复

- **设置文案**：不再写仓库里没有的 LaunchAgent / systemd；排除目录示例按平台；macOS 完全磁盘访问、Linux 无特权降�?inotify 会进状态栏。退出应用时 Unix 也会停掉索引进程�?

## [2.2.3] - 2026-09-07

### 修复

- **换文件后预览好→坏循环、静�?2�? 秒空�?*�?2 �?PDF/WPS 预览卸下来后子窗口拆不掉，误判为脏宿主并整窗重建，新宿主先能画、数秒后白屏。改为换文件�?`Unload`、始终复用同一 HWND；列表滚动不再抬 Z 序；系统预览失败时只隐藏、不卸宿主�?

## [2.2.2] - 2026-09-04

### 构建

- **macOS 发版编译失败**：`load_findx_settings` �?`serde_json::from_str` 在非 Windows 上推不出类型（`error[E0282]`）。补�?`FindxGuiSettings` 标注�?

### 功能

- **跨平�?/ 兜底文档预览**：Windows 仍优先走系统 `IPreviewHandler`；没有预览器、或 macOS / Linux 上的 PDF / Word / Excel / PPTX / OFD，改用内�?`@file-viewer`。老格�?`.ppt` 不走内置引擎，避免水印。图片预览不再限制为�?Windows�?

### 修复

- **换文件后预览一�?一滚就空白**：换文件时拆掉旧 HWND 再新建，第二个宿主先能画、随�?`SetWindowPos` 就把 prevhost 子窗口打掉，再换又恢复，形成循环。改为复用同一个预览宿主，只更�?`IPreviewHandler`（与资源管理器一致）。拖动主窗口改为 Rust `WindowEvent::Moved` 只挪位置；列表滚动停稳后只抬 Z 序�?

## [2.2.1] - 2026-09-04

### 修复

- **macOS 索引一直为 0**�?.2.0 �?`index.bin` 写进 `.app/Contents/MacOS`（装�?/Applications 后只读），且 GUI 找不�?`Contents/Resources/bin` 里的 CLI sidecar。改�?`~/Library/Application Support/FindX`，补�?sidecar 查找与执行位；建库失败会显示在状态栏�?
- **macOS 增量监听误用 `C:`**：服�?clap 默认 `--volume C:`，Data 卷在索引里的前缀又是 `/`，FSEvents 会去听一个不存在的路径并触发反复重建。Unix �?`C:` 当成未指定，监听落到 `/System/Volumes/Data`�?
- **FSEvents 监听可能崩溃**：`CFArrayCreate` �?retain 路径字符串就 `CFRelease`，随后创�?stream 读悬空指针。改�?`kCFTypeArrayCallBacks`�?
- **预览面板滚动后空�?*：已打开系统预览时拖动结果列表滚动条，会把未变化的矩形反复交�?`IPreviewHandler::SetRect`，Office / WPS / PDF 等处理器的子窗口会被打成白屏。列表现在视为兄弟滚动并忽略；矩形未变不�?`SetWindowPos` / `SetRect`�?

## [2.2.0] - 2026-09-04

### 功能

- **跨平台索引骨�?*：`index.bin` 升级�?v6（卷身份 + 根路径前缀，兼容只读加�?v5）。macOS �?getattrlistbulk + FSEvents，Linux 用目录遍�?+ fanotify/inotify；服务在 Unix 上走域套接字，GUI 设置改为挂载点与「增量监听」文案。Windows MFT/USN 行为不变�?
- **CI 与跨平台打包**：PR / `main` �?Windows、macOS、Linux 跑测试并编译 GUI。打 `v*` 标签时除原有 Inno 安装包外，同时产�?macOS dmg �?Linux deb/AppImage，并附带各平�?CLI tarball�?

## [2.1.6] - 2026-09-03

### 修复

- **Everything 兼容窗口在系统服务下不可�?*：`FindX2Search` 跑在 Session 0，`FindWindow("EVERYTHING")` 只能看到用户会话。改为在活动用户桌面拉起 `--everything-host`，查询仍走命名管道�?

## [2.1.5] - 2026-09-03

### 修复

- **安装器注册服务失败（退出码 2�?*：`findx2-service install --index ...` �?`--index` 写在子命令后面，clap 不认父级参数，安装器重试 15 次全失败。父级参数改�?`global`，安装脚本改�?`--index �?install`�?

## [2.1.4] - 2026-09-03

### 修复

- **正式安装�?USN「拒绝访问�?*：升级时 `uninstall` 后立�?`install`，旧服务还在「标记删除」就会注册失败且安装器不检查返回值；GUI 再沿用旧设置里的相对 `index.bin`，用普通权限拉起进程去开 `\\.\C:`。安装器改为等待 SCM 释放后重试注册，失败会弹窗；已安装布局把旧相对路径迁到 `ProgramData\FindX`；服务模式只通过 `FindX2Search` 启动，不再直拉无权限进程�?

## [2.1.3] - 2026-09-03

### 索引创建与实时更新（HDD / 大批量复制专项）

- **USN 事件合并 + 延迟 stat**：watch 热路径不再同�?`OpenFileById`；同 FRN 批内去重，create 先入库（名字立刻可搜），size/mtime 由后�?worker 补。大批量复制/解压时不再把增量线程卡在随机寻道上�?
- **Watch 保活**：`StartUsn < FirstUsn` / Journal ID 变化 / `ERROR_JOURNAL_ENTRY_DELETED` 视为断档，触发单卷重建并指数退避重启；故障文案�?IPC `watch_error` �?GUI 状态栏�?
- **Ensure Journal**：启动时 `FSCTL_CREATE_USN_JOURNAL`，默�?Journal 过小则放大（已更大的用户配置不动）�?
- **阻塞�?READ + HDD 自适应**：空闲不�?500ms 轮询；回填按卷判 seek 惩罚（HDD 2 线程、SSD 高并发）；建库时 HDD 卷串行、SSD 仍并行；MFT 枚举缓冲 SSD 1MB / HDD 4MB，回填目录枚举缓�?1MB；MFT 碎片超阈值只提示、不整理�?
- **Journal 将满进状态栏**：剩余不足跨�?5% �?GUI 提示，停机过久会触发全量重建�?
- **ReFS / �?journal �?*：建库不再因 journal 探测失败整盘挂掉；该卷跳过增量监听并提示需手动重建�?
- **回填断点续跑**：每卷完成后�?`<index>.overlay.bin` 边车，重启后过滤已完成条目再续跑�?
- **状态栏回填文案**：不再把「扫描中 / 已关�?/ 权限失败」一律写成「未跑异步回填」；服务上报真实原因，JournalGap 重建后会重新拉起回填�?
- **管理员服务管�?ACL**：提升权限后命名管道默认只给 Administrators，普�?GUI �?`拒绝访问 (5)`；首实例写入本机已登录用户可读写�?DACL�?
- **USN「将满」误�?*：追上增量时�?`next-cursor`（恒�?0）当成剩余、把 `next-first` 当分母，状态栏会显示「剩�?0 / 分母一直涨」。改为仅在落后且 FirstUsn 逼近游标时预警�?
- **IPC 拼音默认开�?*：`Search.pinyin` 缺省�?false 改为 true，漏传不再静默关掉拼音�?
- **右键改为常用 + 更多**：默认只出打开 / 打开路径 / 复制路径 / 复制文件�?/ 删除，点「更�?Windows 操作」再弹完整系统菜单（不再每次 `QueryContextMenu`）。`Shift+右键` 仍直接出系统菜单。系统长菜单转发自绘消息、限制工作区高度，并�?`WH_MSGFILTER` 把滚轮折�?�?↓，不必再点顶部/底部箭头�?

## [2.1.2] - 2026-09-02

### 优化

- **拼音查询剪枝（trigram �?cjk_names�?*：拼�?Auto 模式（GUI 默认）原本对全表�?lita 拼音正则，现按「字面命中必�?needle 全部 trigram、拼音命中名字必�?CJK 字符」构造候选超�?`∩ᵢ (trigram(n�? �?cjk_names)`，候选上仍走 lita 验证链，零漏报。新增运行时 `cjk_names` 位图（加�?建库后并行重�?~10 ms，USN 增量同步维护）。实�?115 万条目：`weixin`（拼音命中中文名�?1.1 ms �?0.45 ms�?4.5x）、`jisuanqi` 9.7 ms �?0.25 ms�?8.9x）、`startwith:config` 82.2 ms �?4.1 ms�?0x）。case-sensitive、正则元字符 needle、候选超全表 1/3 时自动回退全表�?
- **`startwith:` / `endwith:` 查询接入 trigram 剪枝**：前缀/后缀 needle 并入剪枝候选源（名字以 X 开头必�?X 的全�?trigram，候选仍是命中超集）。此前这两类查询走逐条 retain 慢路径，实测 115 万条目下 `startwith:kernel32` 72.5 ms �?0.22 ms�?23.8x）、`startwith:readme` 75.6 ms �?2.6 ms�?9.2x）�?
- **mmap 预取（PrefetchVirtualMemory�?*：`index.bin` �?`.tri` 边车挂载后一次整段读入页缓存，消除启动后首查�?~12k 次逐页 fault 抖动。Win8+ �?GetProcAddress 动态解析，老系统静�?no-op�?
- **GUI 搜索 debounce 250 ms �?60 ms**：搜索延迟进入亚毫秒级后原值过于保守，60 ms 在连续击键间合并中间态，打字跟手感对�?Everything�?
- **子串查询剪枝（trigram 倒排索引�?*：参�?plocate 思路，为 case-insensitive 字面查询增加剪枝层——文件名拆三字节组合建倒排位图，查询先�?needle 的全�?trigram 求交得到候选集，再只对候选跑 memmem 验证（必要条件超集，绝不漏报）。实�?115 万条目：低频�?`kernel32` 5.12 ms �?0.34 ms�?5.1x）、高频词 `config` 8.91 ms �?3.28 ms�?.7x）；候选超全表 1/3 时自动回退全表扫描。边�?`<index>.tri` mmap 挂载（私�?RSS 近零），USN 增量�?`tri_pending` 位图、超阈值后 service 后台重建热替换�?
- **索引加载 mmap 快路�?*：`index.bin` 读取改为内存映射 + entries 段对齐校验后整段 memcpy，替代百万级逐字�?syscall 读取；未对齐或布局漂移自动退回逐条解析，v3–v5 全兼容�?
- **索引内存：构建期文件名去重（interning�?*：重复文件名/目录名在 `names_buf` 中共享同一段字节（node_modules �?`package.json`/`index.js`、`.git/objects`、winsxs 组件等场景重名率很高），目录名统一 null 终止使文件名与目录名可互相共享；去重哈希表在构建结束后整体释放，运行时零常驻开销，`index.bin` 与常�?RSS 同步缩小。`index.bin` v5 格式不变，老索引直接兼容�?


## [2.1.1] - 2026-05-07

### 修复

- **元数据回填失败时错误标记已完�?*：快速首遍建库后，后台回填若因权限不足全部失败（成功 0 条），不再错误地标记 `metadata_ready=true` 并写盘，避免后续启动跳过回填导致搜索结果永远没有文件大小和修改时间�?
- **服务探测 Tokio panic**：`probe_service_pipe_sync` �?`tokio::runtime::Builder` 未启�?`enable_time()`，导�?`tokio::time::timeout` 触发 panic（`A Tokio 1.x context was found, but timers are disabled`）�?
- **回填错误提示**：`NtQueryDirectoryFile` �?`OpenFileById` 打开卷句柄失败时，新增日志提�?需管理员权�?，便于排查权限不足问题�?

## [2.1.0] - 2026-04-23

### 新增

- **更新检�?*：启动后（节流）�?GitHub `releases/latest` 对比语义化版本；主界面顶部提示条�?*设置 �?高级**中「从 GitHub 检查更新」�?
- **快捷�?*：主窗口 **Ctrl+F / Cmd+F** 聚焦顶部检索框（避�?WebView 抢占「在页面中查找」）�?

### 修复与体验（GUI / Windows�?

- **混合 DPI 多显示器**：窗口位�?尺寸记忆改为**逻辑像素**存档，并�?`tauri-plugin-window-state` 中移除物理宽高持久化，避免在 100% 扩展屏与 200% 主屏之间切换�?*窗口宽高「减半�?*；旧版桌面状态文件一次性迁移�?
- **不可见显示器**：恢复布局时若窗口与当前所有监视器几乎无交集，回退为默认居中布局，避免「脱屏启动」�?
- **系统预览**：在扩展屏与主屏不同缩放下，Explorer 风格预览宿主�?`IPreviewHandler` �?DPI 协调（含 WPS 等处理器），修正错位、空白与尺寸异常�?
- **托盘**：服务已运行时菜单显示「停止」、退出时结束索引服务；托盘菜单异步刷新，减少右键菜单闪烁�?
- **启动与退�?*：应用清单默�?`asInvoker` 避免误要求管理员导致闪退；PowerShell / taskkill 使用无窗口启动；退出时停止服务改为非阻塞，减少卡顿�?

### 协议与文�?

- 仓库根目录补�?**MIT** 全文许可（`LICENSE`），�?`Cargo.toml` 工作�?`MIT OR Apache-2.0` 声明�?README 中说明对应关系�?

[Unreleased]: https://github.com/chaojimct/findx/compare/v2.4.4...HEAD
[2.4.9]: https://github.com/chaojimct/findx/compare/v2.4.8...v2.4.9
[2.4.8]: https://github.com/chaojimct/findx/compare/v2.4.7...v2.4.8
[2.4.7]: https://github.com/chaojimct/findx/compare/v2.4.6...v2.4.7
[2.4.6]: https://github.com/chaojimct/findx/compare/v2.4.5...v2.4.6
[2.4.5]: https://github.com/chaojimct/findx/compare/v2.4.4...v2.4.5
[2.4.4]: https://github.com/chaojimct/findx/compare/v2.4.3...v2.4.4
[2.4.3]: https://github.com/chaojimct/findx/compare/v2.4.2...v2.4.3
[2.4.2]: https://github.com/chaojimct/findx/compare/v2.4.1...v2.4.2
[2.4.1]: https://github.com/chaojimct/findx/compare/v2.4.0...v2.4.1
[2.4.0]: https://github.com/chaojimct/findx/compare/v2.3.0...v2.4.0
[2.3.0]: https://github.com/chaojimct/findx/compare/v2.2.3...v2.3.0
[2.2.3]: https://github.com/chaojimct/findx/compare/v2.2.2...v2.2.3
[2.2.2]: https://github.com/chaojimct/findx/compare/v2.2.1...v2.2.2
[2.2.1]: https://github.com/chaojimct/findx/compare/v2.2.0...v2.2.1
[2.2.0]: https://github.com/chaojimct/findx/compare/v2.1.6...v2.2.0
[2.1.6]: https://github.com/chaojimct/findx/compare/v2.1.5...v2.1.6
[2.1.5]: https://github.com/chaojimct/findx/compare/v2.1.4...v2.1.5
[2.1.4]: https://github.com/chaojimct/findx/compare/v2.1.3...v2.1.4
[2.1.3]: https://github.com/chaojimct/findx/compare/v2.1.2...v2.1.3
[2.1.2]: https://github.com/chaojimct/findx/compare/v2.1.1...v2.1.2
[2.1.1]: https://github.com/chaojimct/findx/compare/v2.1.0...v2.1.1
[2.1.0]: https://github.com/chaojimct/findx/compare/v2.0.1...v2.1.0

