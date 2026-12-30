# FindX 对外接口与 AI 能力开放（2026-12，实现记录 v2）

> 状态：**P0–P4 已落地并验证**（2026-12-04）。本文档从设计稿转为实现记录：
> 各节保留原始设计意图，并标注实际实现位置与偏差原因。
>
> 验证口径：工作区 588 + GUI 569 = **1157 个测试全绿**；托盘气泡、MCP 握手、
> 审批闭环、跨会话通知补发均经真机实测。

## 0. 已拍板的四条决策

| # | 决策 | 影响 | 落地情况 |
|---|---|---|---|
| 1 | 首要消费方 = **AI 客户端**（Claude Desktop / Cursor / Codex 等） | 默认外壳是 **stdio MCP**，HTTP 面延后 | ✅ `findx mcp` 子命令，JSON-RPC 2.0 over stdio |
| 2 | 允许 AI 执行，但**对 FindX 的通知必须到位** | 通知子系统是一等公民，不是附属功能（见 §4） | ✅ `findx2-notify`，含跨会话补发 |
| 3 | 能力顺序 = **标签 → 占用 → 整理** | 阶段 P1/P2/P3 的顺序锁死 | ✅ 按序完成 |
| 4 | 跨平台：写操作**先只做 Windows**，mac/Linux 先只读 | 能力注册表带平台门 | ✅ 回收站走 `IFileOperation`，非 Windows 明确报错 |

## 1. 现状盘点：五个「面」，没有一个能给 AI 用

| 面 | 位置 | 能干什么 | 为什么不能给 AI |
|---|---|---|---|
| 自有命名管道 JSON 行 | [`findx2-ipc`](../crates/findx2-ipc/src/lib.rs)、[`pipe_server.rs`](../crates/findx2-service/src/pipe_server.rs) | Search / Status / Usage / Content / Policy | 只读；`tag:` 不通；无审计、无审批 |
| Everything SDK v2 窗口 | [`everything_ipc.rs`](../crates/findx2-service/src/everything_ipc.rs) | `WM_COPYDATA` QUERY/QUERY2 | ABI 冻结、无鉴权、只读，不能扩展 |
| CLI `findx2` / `fx` | [`findx2-cli/src/main.rs`](../crates/findx2-cli/src/main.rs) | index/search/status/compact/content-* | 无搜索服务化分页契约，无 plan/apply |
| Unix socket | `unix_server.rs` | 同管道 | 非 Windows 路径 |
| GUI 内部纯函数 | organizer / batch_rename / usage_scan / tags | 整理、批量改名、物理占用、标签 | 锁在 GUI crate，外部够不着 |

**全仓无 TCP 监听、无 HTTP、无 MCP/JSON-RPC**（已全量检索确认）。唯一网络出口是 `ureq` 打 GitHub API 查更新。

### 1.1 四个会咬人的缺口（必须先修，否则 AI 能力是空中楼阁）

> **2026-12-04 更新**：缺口 1 与 4 已修复；2 与 3 的处理方式见各条说明。

1. **`tag:` 走不通管道。** ✅ **已修复**
   `tag:` 原先只在 GUI 侧从查询串剥掉、对已加载行过滤（[`tag_ui.rs`](../crates/findx2-gui-native/src/tag_ui.rs)），
   core 的 [`query.rs`](../crates/findx2-core/src/query.rs) 里没有这个修饰符。
   按「未知修饰符解析失败」的既有规矩，AI 发 `tag:合同` 会**直接报错**。
   → 现在 `ParsedQuery` 增加 `tag_include`/`tag_exclude`，core 侧解析并下推到
   `SearchOptions::tag_lookup`。**关键顺序陷阱**：`-tag:` 的预检查必须排在
   `try_parse_func` 之前，否则 `-tag:临时` 会被当成未知修饰符 `-tag` 报错。

2. **服务侧读不到用户的 `tags.json`。** ⚠️ **改为不经服务**
   权威数据在 `%APPDATA%\FindX\tags.json`（GUI 写）。
   服务以 `LocalSystem` 跑，其 `APPDATA` 指向 `C:\Windows\System32\config\systemprofile\...`，
   **该文件不存在**。
   → 没有去改服务的读取路径（那会让 LocalSystem 依赖用户 profile，脆弱且引入权限问题）。
   改为：标签过滤由 **GUI 侧**（有用户上下文）在搜索时提供 `TagLookup`；
   MCP 的 `list_tags` 直接读用户 `tags.json`（同样有用户上下文）。
   代价：服务侧内容索引的 `tags` 字段仍为空——这是已知限制，记录在此。

3. **「占用」只有逻辑大小。** ⚠️ **已加通道，但服务端暂不填充**
   IPC `UsageCapabilities` 原先硬编码 `allocated: false`。
   真正的物理分配（`AllocationSize`、稀疏/压缩、128 位文件 ID 去硬链接）在 GUI 的
   [`usage_scan.rs`](../crates/findx2-gui-native/src/usage_scan.rs) / [`disk_usage.rs`](../crates/findx2-gui-native/src/disk_usage.rs) 里。
   → `UsageItemDto` 已加 `allocated: Option<u64>`（`skip_serializing_if`，老客户端无感）；
   service 因 MFT 无簇信息仍返回 `None`。
   **`usage_top` 会明确告知口径**：有物理占用就按它排序并给出 `allocated_bytes`；
   没有则退回逻辑大小并附 `caveat` 说明「稀疏/压缩/硬链接下会高估」。
   AI 因此不会向用户承诺一个删不出来的空间量。

4. **破坏性能力全锁在 GUI。** ✅ **已修复**
   回收站走 `IFileOperation`，整理规则与两阶段改名是纯函数，标签存储在 `tags.rs`。
   服务是**只读**的——这个不变量必须保留。
   → 这些全部下沉到 [`findx2-actions`](../crates/findx2-actions/src/lib.rs)，
   GUI 改为 `pub use` 重导出（调用点零改动），MCP 直接调用同一份实现。
   **服务仍然是只读的**，写操作全在用户会话进程内完成。

### 1.2 另一个必须先钉死的隐患

`docs/research/t123-replan-2026-11-25.md` 记录：Size/时间排序的 tie 可能 run 间不同。
对 GUI 无所谓，**对 AI 的 offset 分页就是跨页重复或漏项**。
→ 分页开放前，比较器必须补 `entry_idx` 决胜。 ✅ **已修复**

实现方式：`select_top_k_then_sort` 的比较器改为 `total_cmp`，
先按业务键、再按 `entry_idx` 决胜，形成**全序**（total order）。
`launch_boosted`、path 排序同样补了 `.then_with(|| a.0.cmp(&b.0))`。
新增测试 `usage_top_ranking_is_stable_across_identical_calls` 守着这条语义。

> **本文与 `ARCHITECTURE-2026-12.md` 的关系**：架构文档是上位文档，冲突以它为准。
> 2026-12-04 的两处修订已同步到本文：
> **① 审批改为队列**（不再是逐个 TaskDialog）；
> **② `findx2-ops` 并入 `findx2-cli`**（不再是独立 exe），下文 `findx2-ops` 指
> 「CLI 中的能力宿主角色」，进程名仍是 `findx2`/`fx`。
>
> **实现落地后新增的两个 crate**（设计稿里没有，是拆出来的）：
> - [`findx2-actions`](../crates/findx2-actions/src/lib.rs)：能力层（标签/整理/改名/回收站/审批队列），
>   GUI 与 MCP 共用同一份实现；
> - [`findx2-notify`](../crates/findx2-notify/src/lib.rs)：统一通知子系统（跨会话补发）。

## 2. 目标架构：一个能力层，三个外壳

```
              ┌─────────── AI 客户端 ───────────┐
              │ Claude Desktop / Cursor / Codex │
              └───────────────┬─────────────────┘
                              │ stdio MCP（默认）
              ┌───────────────▼─────────────────┐
              │  能力宿主（并入 findx2-cli）     │
              │  注册表 / plan-apply / 审批队列  │
              └───┬───────────────────────┬─────┘
        读（快）  │                       │  写（用户权限）
      ┌───────────▼────────┐    ┌─────────▼──────────────┐
      │  findx2-service    │    │  findx2-actions（新）   │
      │  索引/管道/只读    │    │ IFileOperation/移动/标签│
      └────────────────────┘    └────────────────────────┘
                              │
                     ┌────────▼────────┐
                     │ findx2-notify   │  ← 系统通知 + 审批队列 + 审计
                     │ （新，共享）     │
                     └─────────────────┘
```

**核心取舍：写操作不进服务，在用户会话进程里做。**

理由：
- 服务跑在 Session 0 / `LocalSystem`，**看不到用户桌面**，弹不出任何窗口；
- `LocalSystem` 写用户文件会污染 ACL（新建文件属主变 SYSTEM）；
- 回收站、撤销栈、`%APPDATA%` 全部是**用户会话语义**；
- 保持「服务永不改用户文件」这条硬不变量，是 FindX 现有安全模型的地基。

能力宿主与 GUI 同为普通用户进程，读走管道（毫秒级索引），写走用户权限，全程不需要提权。

**三个外壳共用一份注册表**，避免 schema 漂移：

| 外壳 | 命令 | 用途 |
|---|---|---|
| stdio MCP | `findx mcp` | **默认**。零网络面，AI 客户端直接拉起 |
| REST/JSON | `findx serve --http 127.0.0.1:0` | 脚本 / Python / 其他 App（阶段 P6） |
| CLI | `findx do <tool> --json` | 人、脚本、排障；与 MCP 同一条代码路径 |

> **并入 CLI 而非独立 exe 的理由**：少一个要签名、打包、升级的二进制；
> `findx2-cli` 已有多 bin 先例（`pdf-worker`），且天然带 `--json` 输出习惯。


## 3. 进程与权限模型

| 进程 | 身份 | 会话 | 能做什么 | 不能做什么 |
|---|---|---|---|---|
| `findx2-service` | `LocalSystem` | 0 | 索引、USN、管道、Everything 窗口宿主 | **永不改用户文件** |
| `findx2-gui-native` | 用户 | 1 | 展示、审批队列、撤销入口 | 不直接执行 AI 计划 |
| `findx`（CLI，能力宿主角色） | 用户 | 1 | 读管道、执行 plan、投递通知 | 不提权、不碰 `ProgramData\FindX` |

`findx mcp` 单实例（命名 Mutex `Local\FindX.McpHost.v1`），由 AI 客户端按需拉起；
首个实例负责常驻（保持通知通道），后续连接复用同一实例的本地控制通道。

> **为什么必须是 `Local\` 而不是 `Global\`**：`Global\` 命名对象要求进程持有
> `SeCreateGlobalPrivilege`，该特权只默认授予管理员与服务账户。能力宿主以普通用户运行，
> 用 `Global\` 会直接 `ERROR_ACCESS_DENIED`。`Local\` 是**会话级**命名空间——
> 对「每个登录会话一个宿主」正是想要的口径，也天然满足多用户隔离。

## 4. 通知子系统（重点：这是「通知必须到位」的落地）

> **实现归属已上移**：通知不再只是 AI 功能的一部分，而是独立的
> `findx2-notify` crate，GUI 与能力宿主共用。
> 事件模型、降级链、持久化队列见
> [`ARCHITECTURE-2026-12.md` §3](ARCHITECTURE-2026-12.md)。
> 本节保留「为什么这样设计」与已核实的实现约束。

### 4.1 现状：FindX **原本没有任何系统级通知能力**（已补齐）

实测结论（2026-12-04 修复前）：

| 能力 | 原状 | 现状 |
|---|---|---|
| 托盘图标 | 有（[`native_tray.rs`](../crates/findx2-gui-native/src/native_tray.rs)） | 不变 |
| 托盘气泡 | **无**。`uFlags = NIF_MESSAGE\|NIF_ICON\|NIF_TIP`，**没有 `NIF_INFO`** | ✅ `findx2-notify` 的 `BalloonNotifier` |
| Windows Toast | **无**。无任何 WinRT `Windows.UI.Notifications` 调用 | 仍无（见下方「为什么不用 Toast」） |
| 应用内提示 | 有，但是静态卡片（[`update_card.rs`](../crates/findx2-gui-native/src/ui/update_card.rs)），非队列式 | 通知队列 `NoticeQueue` 已就绪，GUI 渲染待接 |
| AUMID | 进程内设了 `FindX.FindX`（[`isolation.rs`](../crates/findx2-gui-native/src/isolation.rs#L141)） | 不变 |
| 快捷方式 AUMID | **未写**。Inno `[Icons]` 只建快捷方式，没有 `System.AppUserModel.ID` 属性 | 仍无 |

**这条最关键**：未打包 Win32 应用要弹 Toast，开始菜单快捷方式必须带
`System.AppUserModel.ID = FindX.FindX`。现在没写 → 即使调了 WinRT Toast API，
通知会**静默不显示**。这正是「通知不到位」最典型的失败形态。

**→ 因此选了 `NIF_INFO` 而不是 WinRT Toast**（见 4.3）。
`NIF_INFO` 已真机验证：`cargo run -p findx2-notify --example balloon_smoke`
输出 `RESULT: SHOWN`，托盘气泡实际弹出。

### 4.1.1 实现过程中修掉的一个真实缺陷：跨会话通知丢失

**问题**：GUI 的 spool 在 `%LOCALAPPDATA%\FindX\notify`，
service 的 spool 在 `%ProgramData%\FindX\notify`。
GUI 启动时只读自己的目录 → **service 在 Session 0 攒下的通知永远送不到用户**。
这正是「通知不到位」最隐蔽的形态：写入成功、读取成功、就是没人看到。

**修复**：
- `findx2_notify::service_spool_dir()` 与 `default_spool_dir()` 成为路径的**唯一真相**；
- `resend_source_dirs()` 返回两个目录，GUI 启动时 `resend_from_dirs()` 一并读取；
- service 侧的 `spool_dir()` 改为委托 `service_spool_dir()`（不再各写一份）。

**真机验证**：向 `%ProgramData%\FindX\notify` 写入一条「索引建立完成」，
`cargo run -p findx2-notify --example resend_smoke` 输出：

```
  C:\ProgramData\FindX\notify [存在] 待补发 1 条
== 结果 ==
  成功投递: 1
  RESULT: DELIVERED —— 应能看到托盘气泡
```

投递后 `pending.jsonl` 被清空（成功的不重投）。

### 4.2 三级通知模型

| 级别 | 场景 | 通道 | 是否阻塞 |
|---|---|---|---|
| **N0 静默** | 只读工具调用 | 仅写审计 + GUI 状态栏计数 | 否 |
| **N1 结果通知** | 写操作完成 / 失败 | 系统通知（气泡优先，Toast 兜底） | 否 |
| **N2 审批请求** | 任何 L1/L2 写操作执行前 | **审批队列**（GUI 独立窗口）+ 系统通知 + 托盘红点 | **是**，超时即拒绝 |

**实现对应**（`findx2-notify::NoticeKind`）：

| 级别 | `NoticeKind` | 合并策略 |
|---|---|---|
| N1 | `IndexBuildComplete` / `IndexBuildFailed` / `IndexUpdated` / `OperationComplete` / `OperationFailed` / `UpdateAvailable` | 可合并（30s 窗口内同 `dedupe_key` 折叠） |
| N2 | `ApprovalPending` | **永不合并**（每条审批都要用户单独看） |
| N2 结果 | `ApprovalDecided` | 可合并 |

### 4.3 通道选择与降级链（按可靠性排序）

```
N2 审批：  审批队列条目（GUI 独立窗口，可置顶）
             └─ GUI 未运行 → 条目落盘 pending-approvals.jsonl
                              + 系统通知（点击拉起 GUI 队列）

N1 结果：  托盘 NIF_INFO 气泡（零安装器改动，Win10/11 由 Shell 转成 Toast 进通知中心）
             └─ 托盘不可用（GUI 未运行）→ 能力宿主自建隐藏窗口 + 独立图标
                 └─ 仍失败 → 落 %LOCALAPPDATA%\FindX\notify\pending.jsonl
                            GUI/宿主下次启动时补发
```

**为什么首选 `NIF_INFO` 而不是 WinRT Toast：**
`NIF_INFO` 复用现有托盘图标，不需要快捷方式 AUMID，Win10/11 上 Shell 会自动把它
渲染成 Toast 并进通知中心（可回看）。这是**今天就能做到「到位」**的路径。
WinRT Toast 作为升级路径，等安装器补了 AUMID 属性再切（阶段 P6）。

> **已验证的实现约束**（2026-12-04 查 `windows 0.61.3` 源码）：
> - `NOTIFYICONDATAW` 确实带 `szInfo[256]` / `szInfoTitle[64]` / `dwInfoFlags`，
>   `NIF_INFO` 路径无 ABI 障碍。
> - 但 `NIF_INFO` 需要**一个存活的 `HWND`** 持有图标。当前托盘挂在 GUI 主窗口上
>   （[`native_tray.rs`](../crates/findx2-gui-native/src/native_tray.rs) 由 `MainWindow` 创建），
>   **GUI 关掉就没托盘**。所以能力宿主必须自己建一个隐藏消息窗口 + 独立图标实例
>   （`uID` 用不同值，避免与 GUI 的 `uID=1` 冲突），否则「GUI 没开时通知」这条链是断的。
> - WinRT Toast 需要 **`UI_Notifications`** feature（当前未开），另需 `windows` 的
>   WinRT 支持，属 P6 的事。

**为什么审批不依赖 GUI 生命周期：**
GUI 可能没开（用户关了托盘）。审批必须在**不依赖 GUI 生命周期**的前提下工作。

> **2026-12-04 修订：审批改为「队列」，不做逐个模态弹窗。**
> 队列由 GUI 提供界面（独立窗口，可置顶、不打断主搜索）；
> 能力宿主负责投递与等待，**不自己弹窗**。
> 队列条目在 GUI 未运行时落盘（`pending-approvals.jsonl`），GUI 启动后补显。
> 逐个 `TaskDialogIndirect` 的方案已废弃——AI 无人值守时可能连提多个计划，
> 逐个模态会淹没用户。`Win32_UI_Controls` feature 因此不再是必需项。

#### 审批队列的实际实现

**跨进程用文件系统，不用共享内存/命名管道**：

```
%LOCALAPPDATA%\FindX\approvals\
  pending\<id>.json     待审批（MCP 写，GUI 读+删）
  decided\<id>.json     审批结果（GUI 写，MCP 读+删）
  expired\<id>.json     过期归档（审计用，永不删）
```

为什么是「两个目录 + 各自写」而不是「一个共享文件 + 加锁」：
- 不需要跨进程锁（Windows 文件锁崩溃后会残留）；
- **写入方唯一**（pending 只有 MCP 写，decided 只有 GUI 写），无竞争；
- 每条独立文件，一个坏文件不影响其它。

**三个安全细节**（都有测试守着）：
1. **坏文件按拒绝处理**：`poll()` 读到解析失败 → `Decision::Denied`。
   宁可让 AI 失败，也不能在用户没批准时执行。
2. **id 路径穿越防护**：AI 传来的 id 不可信，`sanitize_id()` 把
   `[^A-Za-z0-9_-]` 全替换成 `_`，防止 `../../evil` 写到目录外。
3. **id 必须唯一**：同一毫秒内连续提交会撞 id（时间戳+pid 不够），
   加进程内自增序号；`submit()` 遇重复 id 报错而非覆盖
   （覆盖会让用户只看到一个计划，另一个静默消失）。

**消费语义**：`consume_decision()` 读到即删——同一个批准不能被复用两次
（否则 AI 可能拿一次批准执行两次删除）。

### 4.4 通知必须带「回执」，不能 fire-and-forget

```
AI 调用 apply(plan_id)
  → 宿主投递 N2 审批请求到队列 + 发系统通知（点击可拉起队列）
  → 阻塞等待（实际实现 300s）
      ├─ 用户点「允许一次」 → 执行 → 发 N1 结果通知 → 返回 {ok, undo_id}
      ├─ 用户点「本会话允许同类」 → 记入会话白名单 → 执行
      ├─ 用户点「拒绝」 → 返回 {ok:false, code:"user_denied"}
      └─ 超时 → 返回 {ok:false, code:"approval_timeout"}   ← 超时一律视为拒绝
```

> **等待时长的取舍**：设计稿写 120s，实际用 **300s**。
> 120s 对「用户去接杯水」太短，会导致 AI 频繁失败重试；
> 300s 覆盖「用户暂时离开又回来」的常见情况，又不至于让 AI 会话挂太久。
> 常量在 `tools_write.rs::APPROVAL_TIMEOUT_SECS`，可按需调。

**超时拒绝 ≠ 计划消失**：队列条目保留，用户回来仍能看到「AI 想干什么」，
但此时 plan 多半已过期，点批准会提示重新生成。

返回值里必须带 `notified: true|false` 与 `notification_id`。
`notified: false` 表示所有通道都失败——**此时不得执行写操作**（宁可不做，不能静默做）。

### 4.5 去重、节流、可关

- 同一 `plan_id` 只通知一次；重复 apply 走幂等回执，不再入队。
- N1 结果通知 5 秒窗口内同类合并（「已整理 128 个文件」而不是 128 条）。
- 进度类通知**不进队列**，只更新 GUI 状态栏（避免刷屏）。
- 设置页新增「AI 访问」页：通知开关（全部/仅审批/关闭）、每类工具开关、默认档位（suggest/ask/auto）。
- **关闭通知 ≠ 允许静默执行**：关掉 N1 后，N2 审批仍然强制。

### 4.6 审计

`%LOCALAPPDATA%\FindX\ai-ops\audit.jsonl`，逐行 JSON：
caller（客户端名/PID）、tool、参数摘要、plan 哈希、审批结果、执行结果、undo_id、时间戳。
GUI 设置页给一个可翻阅、可导出的「AI 操作记录」。

## 5. 工具清单与风险分级

> **2026-12-04 实现状态**：本节是完整蓝图，**已实现 10 个工具**（下表标 ✅）。
> 其余为后续阶段，注册表已按分级留好扩展位（`ToolRegistry::register` 一行一个）。

### L0 只读（默认全开，无审批）

`search`（分页/排序/高亮）、`stat`（路径→条目）、`index_status`、
`usage_children`、`usage_top`、`disk_report`、`dupes`、`empty_dirs`、
`big_files`、`old_files`、`recent_changes`、
`tags_list`、`tags_for`、`snippet`、`fulltext`、`archive_entries`。

**已实现（5 个）**：
- ✅ `search_files` — 分页搜索，返回 `has_more` 供 AI 翻页
- ✅ `get_index_status` — 服务状态、条目数、覆盖卷
- ✅ `usage_top` — 占用排行，**带口径说明**（见 §1.1 缺口 3）
- ✅ `disk_report` — **真实物理占用**，硬链接去重，清理决策用它
- ✅ `list_tags` — 标签清单（直读用户 `tags.json`）

### L1 可逆写（默认 dry-run，必须 plan → apply）

`tag_apply` / `tag_remove`、`organize_plan` → `organize_apply`、
`rename_plan` → `rename_apply`、`move_plan` → `move_apply`、
`recycle`（进回收站）。

**已实现（5 个）**：
- ✅ `organize_plan` — 生成计划，**不碰文件**（`ToolTier::Plan`）
- ✅ `organize_apply` — 执行计划，**必须经审批队列**（`ToolTier::Apply`）
- ✅ `undo_operation` — 按 `undo_token` 逆操作（同样要审批）
- ✅ `tag_apply` — 打/取消标签（只改 `tags.json`，不碰文件本身）
- ✅ `rename_apply` — 批量改名（复用 organize 的审批+undo 流程）

> `tag_apply` 只改 FindX 的 `tags.json`，**不写 NTFS ADS / 扩展属性**——
> 零污染、卸载干净，代价是别的软件看不到这些标签。
> 它仍走审批，因为「AI 悄悄给 2000 个文件打标签」也是用户该知道的事，
> 但撤销代价极低（再 toggle 一次），所以不需要 undo 日志。

### L2 高危（默认关，需 GUI/审批窗点确认）

`quarantine`（移到 `.findx-trash\<日期>\`，可一键还原，腾空间需二次确认）、
批量 > 1000 项或 > 10 GB 的任意 L1 操作、修改索引策略。

> **已实现阈值部分**：`organize_apply` / `rename_apply` 在提交审批**之前**
> 检查规模（`tools_write.rs::check_large_operation`）。
> 超过 1000 项或 10 GB 时返回 `APPROVAL_REQUIRED`，要求 AI 先在对话里
> 说明规模，用户确认后带 `confirm_large: true` 重试。
>
> **为什么需要这道闸门**：审批队列的价值在于用户真的会过目。
> 5000 个文件的计划用户根本看不过来，必然直接点「全部允许」——
> 审批就退化成橡皮图章了。所以要求 AI 先把规模说出来。
>
> 体积判断用**物理占用**而非逻辑大小：稀疏文件逻辑上可能 100 GB
> 但实际只占几 MB，按逻辑大小拦是误伤。
>
> `quarantine` 尚未实现。

### 永不给 AI

永久删除、注册表、服务安装/卸载、提权、改 `ProgramData\FindX`、改 `tags.json` 之外的任何配置。

> 实现上由**分层**保证，不是靠 AI 自觉：MCP 工具只有 10 个，
> 没有任何一个能碰注册表/服务/配置。回收站走 `IFileOperation`（可还原），
> 不存在永久删除路径。写操作全部在 **GUI 进程**执行（用户上下文），
> service（LocalSystem/Session 0）永不触碰用户文件——这条不变量是安全模型的基石。

## 6. plan / apply / undo 协议

**plan 是不可变契约**，这是防「预览 3 个、执行 3000 个」的关键：

```
plan   → { plan_id, tool, items_hash, count, bytes, risk, expires_at, preview[] }
apply  → { plan_id, idempotency_key, approval_token? }
       → 服务端校验 items_hash 未变 → 执行 → { ok, undo_id, applied[] }
undo   → { undo_id } → 逆操作 → { ok }
```

- `plan_id` 10 分钟过期，过期即拒绝。
- `apply` 时重算 `items_hash`，不一致直接 `plan_stale`。
- 移动/改名记逆操作日志；回收站不依赖 Explorer 撤销栈（后台进程不在那条链上），
  **优先用 quarantine 目录**——简单可靠，代价是空间要用户二次确认才释放。

### 6.1 实际实现（与上面蓝图的差异）

蓝图假设 `plan` 与 `apply` 都在**同一进程**内、由服务端持有 plan 状态。
实际实现里 AI 宿主是独立进程，所以：

| 蓝图 | 实际 | 原因 |
|---|---|---|
| 服务端存 `plan_id` | AI 把 `organize_plan` 返回的 `items` 原样回传 | MCP 是无状态协议；让服务端存 plan 会引入状态同步问题 |
| `items_hash` 校验 | `apply` 重新校验每项 `action`/`to` 一致性 | 计划内容本身就是契约；语义矛盾直接拒绝 |
| `approval_token` | **审批队列**（文件系统，跨进程） | 见 §4.2：用户拍板要队列不要弹窗 |
| 10 分钟过期 | `APPROVAL_TIMEOUT_SECS = 300`（5 分钟） | 覆盖「用户暂时离开又回来」 |
| `undo_id` | `undo_token`（指向 `%LOCALAPPDATA%\FindX\undo\<token>.json`） | 逆操作日志落盘，GUI 重启后仍可撤销 |

**超时 = 拒绝**（fail-closed）：AI 不能在用户没看的情况下改文件。
但计划本身归档到 `expired/`，用户回来仍能看到「AI 曾请求做什么」。

## 7. 安全约束

**本地 HTTP 面（阶段 P6）必须堵的洞：**
只绑 `127.0.0.1`；校验 `Host`（防 DNS rebinding）；拒绝带 `Origin` 的请求；
强制 `Content-Type: application/json`；不开 CORS；token 每次启动轮换，
写 `%LOCALAPPDATA%\FindX\api.json`（仅本用户可读）。

**护栏：** 单次条目上限、字节上限、受保护路径
（系统目录、`Program Files`、`ProgramData\FindX`、`.git`、正在索引的目录）、速率限制。

**错误要机器可读**：`index_loading` / `service_unavailable` / `plan_expired` /
`policy_denied` / `user_denied` / `approval_timeout` + `hint`。
否则模型会瞎编或无限重试。

**查询语法必须写进 tool description**，否则模型会自造 `size:>1G` 这类不存在的写法。

## 8. 分阶段路线

> 阶段编号以 [`ARCHITECTURE-2026-12.md` §6](ARCHITECTURE-2026-12.md) 为准（那是上位文档）。
> 本表是同一路线的 AI 视角摘要。
>
> **2026-12-04 状态：P0–P4 已完成并验证。**

| 阶段 | 内容 | 验收 | 状态 |
|---|---|---|---|
| **P0** | `findx2-notify` crate + 索引建库完成通知 + 托盘 `NIF_INFO` + 落盘补发 | 建库完成能弹通知；GUI 关着也落盘，重开补发 | ✅ 气泡真机 `SHOWN`；跨会话补发真机 `DELIVERED` |
| **P1** | `findx mcp` + 注册表 + 审计 + 只读工具 | Claude/Cursor 连上，真实提问可用，无任何写路径 | ✅ 4 个只读工具；握手与审计落盘实测 |
| **P2** | `findx2-actions` 抽离（organizer/rename/tags/alloc）+ GUI 改薄封装 | GUI 行为零变化；既有测试全绿 | ✅ GUI 569 测试全绿（原 559 + 10 新增） |
| **P3** | 审批队列 + L1 写操作（整理）+ `tag:` 进 core | 一次真实整理全流程可回滚，每步有通知 | ✅ 审批闭环真机验证；6 个 e2e 测试 |
| **P4** | 物理占用对外（`allocated` 字段 + 口径说明）+ 分页排序修复 | 数字口径明确；分页无重复 | ⚠️ 通道已通，service 暂不填 `allocated`（MFT 无簇信息） |
| **P5** | IPC 按能力分区重构（纯 Rust 侧，线格式不变） | 测试全绿 | 待做 |
| **P6** | HTTP/OpenAPI + WinRT Toast + 安装器 AUMID | 端口可关；Toast 原生显示 | 待做 |

**P4 的实际收敛方式**：物理占用的精确计算在 GUI 的 `usage_scan.rs`（依赖 disktree，
含 128 位文件 ID 去硬链接、簇分配精确统计）。把它搬进 service 是较大工程，
且 service 的索引本来只存逻辑大小（MFT 里没有分配簇信息）。
因此选择：**IPC 契约先加好字段**（`UsageItemDto::allocated`，老客户端无感），
service 返回 `None`，`usage_top` 明确告知口径。
等 GUI 的精确扫描结果能喂给 IPC 时，只改 service 的填充逻辑，**契约不用再变**。

## 9. 前置修复清单（阻塞项）

| # | 项 | 阻塞谁 | 状态 |
|---|---|---|---|
| 1 | 排序 tie 补 `entry_idx` 决胜 | 分页给 AI | ✅ 已完成（全序比较器） |
| 2 | `tag:` 进 core 查询解析 | P3 全部标签能力 | ✅ 已完成（含 `-tag:` 顺序陷阱） |
| 3 | 标签数据归属改「`findx2-actions` 单写者」 | P3 标签可搜 | ✅ 已完成（GUI/MCP 共用） |
| 4 | `SearchHit` 暴露 `volume_serial + frn` | 标签按身份落键 | ✅ 已完成（`#[serde(default)]` 向后兼容） |
| 5 | 托盘加 `NIF_INFO` | P0 所有通知 | ✅ 已完成（真机验证） |
| 6 | 安装器给快捷方式写 `System.AppUserModel.ID` | P6 WinRT Toast | 待做（P6） |

## 10. 已定（原「待定」两条已拍板）

- ✅ **能力宿主并入 `findx2-cli`**，不新增 exe。
- ✅ **审批做队列**，不做逐个模态弹窗；队列界面在 GUI（独立窗口）。

## 11. 仍未定 / 已知限制

**已在本轮解决（原为待办）：**

| 原待办 | 状态 | 落地位置 |
|---|---|---|
| 审批队列窗口入口 | ✅ 已定：**启动时若有待批项自动开窗** | `ui/mod.rs::open_approval_window_if_pending` |
| 通知设置放哪 | ✅ 已定：**独立 `NoticeSettings`，持久化到 prefs** | `notice_settings.rs` + `prefs.rs::notice` |
| mac/Linux 通知形态 | ✅ v1 只做 Windows，其他平台落盘 + 应用内 | `findx2-notify` |
| `allocated` 未填充 | ✅ 已解决：抽出 `alloc` 原语，`disk_report` 直读文件系统 | `findx2-actions/src/alloc.rs` |
| L2 高危阈值 | ✅ 已实现：>1000 项 / >10 GB 需 `confirm_large` | `tools_write.rs::check_large_operation` |
| GUI 审批窗口渲染 | ✅ 已实现：完整窗口 + 计划人话预览 + 历史视图 | `ui/approval_window.rs` |
| `tag_apply`/`rename_apply` | ✅ 已注册，工具总数 **10** | `tools_meta.rs` |

**仍未解决（明确记录，不是遗漏）：**

1. **service 侧内容索引的 `tags` 字段恒空。**
   service 是 `LocalSystem`，读不到用户 `%APPDATA%\FindX\tags.json`。
   已通过「标签过滤在 GUI 侧做、`list_tags` 直读用户文件」绕开，
   但**全文检索里按标签过滤**仍不可用。彻底修复需要 service 能定位到
   「当前交互用户」的 profile（多用户场景下还有歧义），属独立课题。

2. **`usage_top` 的 `allocated` 仍是 `None`。**
   这是**设计选择**而非缺陷：`usage_top` 走索引（快），
   物理占用走 `disk_report`（准但慢）。两个工具分工明确，
   AI 做清理决策时应调 `disk_report`。`usage_top` 会返回
   `size_basis`/`caveat` 明确告知口径。

3. **托盘红点未实现。**
   审批窗口会在启动时按需打开，但常驻托盘图标上的「有待批项」红点
   需要托盘图标句柄，属 GUI 托盘子系统（当前托盘由 gpui-kit 管理）。
   用户重新打开 FindX 即可看到待批项。

4. **`tag_apply` 的标签只影响 FindX 内部检索，不改文件系统元数据。**
   不会写 NTFS ADS 或扩展属性——好处是零污染、卸载干净，
   代价是别的软件看不到这些标签。

## 12. AI 接入（MCP）GUI 面板（2026-12-27）

> 在此之前，`findx2 mcp` 只有 CLI 子命令，GUI 里没有任何入口、没有工具/状态展示，
> 也没有给 AI 客户端写配置的一键接入——能力在，但用户几乎摸不到。本节记录补齐的闭环。

**入口**（三个都能到同一页）：

- 设置 → 左侧「AI 接入」（canonical tab id `mcp`，图标 `icons/plug.svg`，排在「服务」之后）；
- 命令面板：`设置：AI 接入（MCP）`；
- 托盘右键菜单：`AI 接入（MCP）…`（`native_tray::Event::Mcp`，主窗口激活后打开嵌入式设置页到 `mcp`）；
- 设置搜索：`mcp` / `ai 接入` / `claude` / `cursor` / `codex` / `审计` 等都能命中该页条目；
  深链接 `settings:mcp`、`findx://settings/mcp` 同样可用。

**页面四张卡**（`crates/findx2-gui-native/src/ui/settings_window.rs::render_mcp_tab`）：

| 卡片 | 内容 |
|---|---|
| MCP 服务 | 就绪状态点（找到/未找到 `findx2.exe`）、工具分级计数、启动命令（可复制）、传输方式（本机 stdio，不监听端口）、服务管道、可执行文件路径与来源（同目录 / 安装目录 / PATH 回退）、最近一次调用、写操作审批队列数量 + 「打开审批窗口」、刷新、复制通用 JSON 配置 |
| 一键接入 AI 工具 | 8 个客户端逐行展示：状态徽标、配置文件路径、一键接入 / 更新配置（命令不一致时）/ 移除 / 复制配置 |
| 开放的工具 | 默认注册表 + 只读脚本插件的全部工具（名称、级别、说明；悬停看参数摘要），插件加载错误与插件目录 |
| 最近调用 | 审计日志 `%LOCALAPPDATA%\FindX\audit\mcp.jsonl` 最近 8 条（时间、工具、级别、客户端、成功/失败原因、耗时） |

**数据装配与动作**：

- 纯逻辑在 `crates/findx2-mcp/src/integrations.rs`（不依赖 GUI，可单测）：
  `ToolCatalog` / `ClientTarget` / `ClientEnv` / `ClientState` / `inspect_client` /
  `install_client` / `uninstall_client` / `config_snippet` / `recent_audit`。
- GUI 侧装配在 `crates/findx2-gui-native/src/mcp_panel.rs`：解析 CLI 可执行文件
  （GUI 同目录 `findx2.exe`/`fx.exe` → `%ProgramFiles%\FindX\findx2.exe` → 回退裸命令 `findx2`），
  把当前会话的 `--pipe` 写进 `args`，并在后台线程收集快照（读文件/枚举插件/读审计，不卡 UI 线程）。

**支持的客户端与落盘位置**（服务名 key 固定为 `findx`，只增删这一项，不动其它 MCP 服务）：

| id | 客户端 | 配置文件 | 格式 |
|---|---|---|---|
| `claude_desktop` | Claude Desktop | `%APPDATA%\Claude\claude_desktop_config.json` | `mcpServers.findx` |
| `claude_code` | Claude Code | `%USERPROFILE%\.claude.json` | 顶层 `mcpServers.findx` |
| `cursor` | Cursor | `%USERPROFILE%\.cursor\mcp.json` | `mcpServers.findx` |
| `codex` | Codex CLI | `%USERPROFILE%\.codex\config.toml` | `[mcp_servers.findx]`（`toml_edit` 保留注释/格式） |
| `windsurf` | Windsurf | `%USERPROFILE%\.codeium\windsurf\mcp_config.json` | `mcpServers.findx` |
| `cline` | Cline（VS Code） | `%APPDATA%\Code\User\globalStorage\saoudrizwan.claude-dev\settings\cline_mcp_settings.json` | `mcpServers.findx` |
| `gemini_cli` | Gemini CLI | `%USERPROFILE%\.gemini\settings.json` | `mcpServers.findx` |
| `vscode_copilot` | VS Code Copilot | `COPILOT_HOME` 或 `%USERPROFILE%\.copilot` 下的 `mcp-config.json` | `mcpServers.findx` |

**写入安全**：

- 修改前把原配置备份为同目录 `<文件名>.findx-bak`；写入走临时文件 + 原子替换；
- 损坏/无法解析的配置**报错不覆盖**（界面显示「配置异常」，禁用写入）；
- 已一致则不改文件（提示「已是最新配置」）；Windows 上命令路径比较忽略大小写；
- 恢复客户端默认配置后可点「移除」，只删 `findx` 这一项。

**验证**：

- `cargo test -p findx2-mcp --lib -- --test-threads=1` 56 passed（含 `integrations` 的 JSON/TOML
  增删改、备份、损坏不覆盖、命令比较、审计尾部读取等）；
- `findx2-gui-native --lib mcp_panel` 4 passed；`settings_search` 11 passed；
- 离屏截图模式新增 `FINDX_SCREENSHOT_SETTINGS_TAB=<tab>`（仅 `FINDX_SCREENSHOT_DIR` 激活时生效），
  用于无人值守抓设置页截图（见 `scripts/screenshot-regression.ps1` 同一套主窗口 PrintWindow 流程）。
- release 版实拍（默认窗口 1100×720，隔离 `--mock` 管道，真实用户目录只读）：[`docs/screenshots/mcp-access-page.png`](screenshots/mcp-access-page.png)；
  另用临时夹具目录核对过「已接入 / 已接入·命令待更新 / 未接入 / 未检测到该工具 / 配置异常」五种行状态、
  17 个工具清单（含计划/写操作分色）与审计列表渲染。


