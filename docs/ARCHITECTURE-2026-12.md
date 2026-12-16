# FindX 架构梳理与整合（2026-12，v2 实现记录）

> 目标：一次把「对外接口 / AI 能力 / 通知」三件事收敛到同一套架构里，
> 而不是各加各的。本文是 `API-AI-DESIGN.md` 的上位文档，冲突以本文为准。
>
> **2026-12-04 更新：P0–P4 已落地。** 本文档保留原始设计判断（都成立），
> 并在各节标注实现位置与偏差。验证口径：工作区 588 + GUI 569 = **1157 测试全绿**，
> 关键链路（托盘气泡、MCP 握手、审批闭环、跨会话补发）均真机实测。

## 0. 本版结论（先看这个）

| # | 结论 | 理由 | 状态 |
|---|---|---|---|
| 1 | **通知是独立子系统**，不是 AI 功能的附属 | 索引建库完成、服务异常、更新就绪、AI 操作，全都要发通知；只有 AI 通道用会重复造轮子 | ✅ `findx2-notify` |
| 2 | **通知总线 = `findx2-notify` crate**，`findx-ops` 与 GUI 都是它的客户端 | 一处实现、一处降级链、一处去重 | ✅ 已落地 |
| 3 | **审批用队列**，不做逐个弹窗 | 马老师拍板；队列天然支持「一次批准同类」「批量查看」 | ✅ 队列 + GUI 状态层 |
| 4 | **ops 并入 CLI**（`findx mcp` / `findx serve`），不新增 exe | 少一个要签名/打包/升级的二进制 | ✅ `findx mcp` 可用 |
| 5 | **服务保持只读**，写操作全在用户会话进程 | 现有安全模型的地基，不动 | ✅ 不变量保持 |
| 6 | 架构梳理**不推翻现有 crate 划分**，只做「补缺口 + 收敛重复」 | 现有分层是对的（core/windows/service/ipc/policy/content/archive），问题在缺口和重复 | ✅ 无破坏性改动 |

**一句话：这次不是重构，是补全 + 收敛。**

## 1. 现状盘点（代码级）

### 1.1 crate 分层（已是对的，别动）

```
findx2-policy   32KB   1 文件    无依赖            ← 排除策略，叶子
findx2-core    771KB  16 文件    依赖 policy       ← 索引/查询/搜索/持久化/占用
findx2-windows 369KB  15 文件    依赖 core,policy  ← MFT/USN/元数据
findx2-linux    37KB   3 文件    依赖 core,policy
findx2-macos    37KB   3 文件    依赖 core,policy
findx2-content 282KB  15 文件    依赖 core         ← 全文索引（tantivy）
findx2-archive  36KB   2 文件    无依赖            ← 压缩包条目
findx2-ipc      33KB   1 文件    依赖 policy       ← DTO / 协议
findx2-service 637KB  27 文件    依赖全部          ← 常驻服务
findx2-cli      55KB   3 文件    依赖 core/content/ipc/windows
findx2-gui-native 3.1MB 113 文件 依赖 ipc/policy/archive  ← GUI（不依赖 core！）
```

**关键观察：GUI 不依赖 `findx2-core`。** 它只通过 IPC 说话。
这是个好设计——GUI 崩了不影响索引，索引崩了 GUI 还能显示错误。
**本次梳理必须保住这条边界。**

### 1.2 真实问题清单

| # | 问题 | 证据 | 影响 |
|---|---|---|---|
| A | **能力锁在 GUI 里** | `organizer.rs`/`batch_rename.rs`/`tags.rs`/`disk_usage.rs`/`usage_scan.rs` 在 GUI crate | AI/CLI 够不着；想复用只能复制 |
| B | **标签数据在 GUI、消费在服务，路径对不上** | `tags.json` 在 `%APPDATA%`，服务跑 `LocalSystem`，实测该路径不存在 | 已通过 `ProgramData\FindX\tags-snapshots` 多用户发布/合并解决，保留 `FINDX_TAGS_JSON` 覆盖 |
| C | **`tag:` 没有进 core 查询** | `query.rs` 无此修饰符；GUI 侧手动剥离 | 管道发 `tag:` 直接解析失败 |
| D | **通知能力为零** | 托盘无 `NIF_INFO`；无 WinRT；快捷方式无 AUMID | 所有「通知到位」需求无处落地 |
| E | **IPC 是单一枚举，27 个变体，全在一个文件** | `findx2-ipc/src/lib.rs` 33KB | 每加一个能力就膨胀；AI 工具面会更夸张 |
| F | **`StatusResult` 巨型结构** | 一个响应 ~60 字段 | 新旧字段混在一起，无法按能力演进 |
| G | **GUI `main_window.rs` 560KB** | 单文件 | 已经到可维护性极限 |
| H | **分页排序不稳定** | t123 记录 tie 不定 | AI 分页会跨页重复/漏项 |

### 1.3 缺口（不是重复，是根本没有）

- 无任何系统通知通道
- 无审批/确认机制（除 GUI 自己的 `needs_confirmation`）
- 无操作审计
- 无 plan/apply 两段式（GUI 的 organizer 有 plan，但不对外）
- 无「物理占用」的对外能力（只有 GUI 内部扫描）

## 2. 目标架构

```
┌─────────────────────────────────────────────────────────────┐
│  消费方                                                     │
│  AI 客户端(stdio)   CLI/脚本    GUI(用户会话)                │
└───────┬─────────────────┬──────────────┬────────────────────┘
        │ MCP             │ JSON/CLI     │ IPC
┌───────▼─────────────────▼──────────────▼────────────────────┐
│  findx2-ops（并入 findx2-cli）                              │
│  能力注册表 │ plan/apply │ 审批队列 │ 审计                   │
└───┬──────────────┬──────────────────┬───────────────────────┘
    │              │                  │
┌───▼──────┐  ┌────▼─────────┐  ┌─────▼──────────────────────┐
│  notify  │  │  actions     │  │  IPC → service（只读）      │
│  (新)    │  │  (新, 共享)  │  │  索引/搜索/占用              │
└───┬──────┘  └────┬─────────┘  └────────────────────────────┘
    │              │
┌───▼──────────────▼──────────────────────────────────────────┐
│  系统：托盘气泡 / WinRT Toast / TaskDialog / 审计文件         │
└─────────────────────────────────────────────────────────────┘
```

### 2.1 新增两个 crate

| crate | 职责 | 依赖 | 为什么单独 |
|---|---|---|---|
| **`findx2-notify`** | 通知投递 + 降级链 + 去重 + 回执 | `windows`（仅 Win32） | GUI 和 ops 都要用；GUI 不能依赖 ops |
| **`findx2-actions`** | plan/apply/undo + 文件操作原语（回收站、移动、改名、标签写入） | `core`（仅数据模型）、`windows` | 从 GUI 抽出来，GUI/CLI/AI 共用同一实现 |

**为什么不放进 `findx2-core`**：core 是**平台无关**的纯引擎（README 明确写了），
`findx2-notify` 和 `findx2-actions` 都是平台相关的。放进去会破坏 core 的可移植性。

**为什么不放进 `findx2-ipc`**：ipc 是 DTO 定义，不该有执行逻辑。

### 2.2 `findx2-actions` 抽什么、不抽什么

| 从 GUI 抽出 | 目标位置 | 备注 | 状态 |
|---|---|---|---|
| `organizer.rs`（规则匹配 + plan） | `findx2-actions` | 纯函数，零 gpui 依赖（已验证） | ✅ 已抽（`organizer`） |
| `batch_rename.rs`（两阶段改名） | `findx2-actions` | 纯函数，零 gpui 依赖（已验证） | ✅ 已抽（`batch_rename`） |
| `tags.rs`（TagStore 模型 + 读写） | `findx2-actions` | 仅 1 处 gpui 引用，易剥 | ✅ 已抽（`tags`） |
| `ui/file_actions.rs` 的 `recycle_paths` | `findx2-actions::shell` | Win32 `IFileOperation` | ✅ 已抽（`recycle`，返回成功数） |
| `file_transfer::path_key` | `findx2-actions::paths` | 路径判等的唯一口径 | ✅ 已抽（GUI 转发） |
| `disk_usage.rs` 的物理分配测量 | `findx2-actions::alloc` | 仅 1 处 gpui 引用 | ⏳ 未抽（见 §2.2.1） |
| `usage_scan.rs` 批量扫描 | `findx2-actions::alloc` | 零 gpui 依赖（已验证） | ⏳ 未抽（见 §2.2.1） |

**不抽**：GUI 的渲染、交互、状态机。那些就该在 GUI 里。

抽取后 GUI 改为**薄封装**：调用 `findx2-actions`，自己只管 UI。
这样 GUI 的 organizer 对话框、批量改名对话框、AI 的 `organize_apply` 走**完全同一套代码**——

#### 2.2.1 关于 `alloc`：为什么这次没抽

`disk_usage.rs` / `usage_scan.rs` 依赖 GUI 的 `disktree` 模块（一个带固定线程池、
内存上限、取消标志的扫描器），还依赖 128 位文件 ID 去硬链接、精确簇分配统计。
把它整体搬到 `findx2-actions` 会连带搬走 `disktree`，那是个比 `actions` 本身还大的子系统。

**决定**：本次不抽。物理占用仍由 GUI 精确计算（现状不变），
IPC 侧先把 `allocated` 字段的**契约**加好（`UsageItemDto::allocated: Option<u64>`），
service 暂时返回 `None`。等 `alloc` 真要共享时，只需改 service 的填充逻辑，
**契约不用再变**——这是把「接口先定、实现后补」用在正确的地方。

#### 2.2.2 实际抽取方式：`pub use` 重导出

GUI 里原来的 `organizer.rs` / `batch_rename.rs` / `tags.rs` 被替换成：

```rust
pub use findx2_actions::organizer::*;
```

**为什么不直接删模块、改所有调用点**：GUI 内有几十处 `crate::tags::...` 引用，
逐个改是纯粹的机械劳动，却会放大回归风险（改错一处就是编译错误或行为漂移）。
重导出让**调用点零改动**，而实现已经共享——收益拿到了，风险没有。
`file_transfer::path_key` 同理改成一行转发。

**验证**：GUI 的 569 个测试全绿（含原有 559 个），证明行为零变化。
「看到的和做的不一样」这个 bug 类别直接消失。

### 2.3 IPC 演进：从单枚举到能力分区

当前 27 个变体在一个 `enum IpcRequest` 里，加 AI 工具会翻倍。建议：

```rust
// 保持线格式不变（type 字段仍是 snake_case），只重组 Rust 侧
enum IpcRequest {
    Core(CoreRequest),      // Search/Status/Ping/Cancel
    Content(ContentRequest),// ContentBuild/Snippets/FullText/PdfBoxes
    Usage(UsageRequest),    // UsageCapabilities/UsageChildren
    Policy(PolicyRequest),  // PolicyGet/Set/Test
    Lifecycle(LifecycleRequest), // PrepareStop/CommitStop/...
    Ops(OpsRequest),        // 新增：plan/apply/undo/审批查询
}
```

> **这是低优先级项**（见 §6 的 P5）。线格式不变，纯 Rust 侧重构，
> 收益是可读性，代价是所有 match 要改一遍。**建议等 AI 工具面稳定后再做**，
> 否则每加一个工具都要动一次大枚举。

## 3. 通知子系统（`findx2-notify`）

### 3.1 设计目标

1. **一条通知，多个消费方**：索引建库完成，GUI 要弹、AI 要知道、审计要记。
2. **通道可降级**：托盘气泡 → WinRT Toast → 落盘补发。
3. **失败必须可知**：投递失败返回 `notified: false`，调用方据此决定是否继续。
4. **可关但不静默**：关掉某类通知 ≠ 允许静默执行。

### 3.2 事件模型（统一，不按来源分）

```rust
pub enum Notice {
    // —— 索引生命周期 ——
    IndexBuildStarted { volumes: Vec<char> },
    IndexBuildProgress { done: u64, total: u64 },
    IndexBuildFinished { entries: u64, elapsed_secs: u64 },
    IndexBuildFailed { reason: String },
    IndexLoaded { entries: u64, elapsed_secs: u64 },
    IndexCompacted { reclaimed_bytes: u64 },

    // —— 服务健康 ——
    ServiceStarted, ServiceStopped, ServiceCrashed { reason: String },
    WatchDegraded { volume: char, reason: String },
    BackfillFinished { done: u64 },

    // —— 内容索引 ——
    ContentBuildFinished { docs: u64 },
    ContentBuildFailed { reason: String },
    OcrComponentReady,

    // —— 更新 ——
    UpdateAvailable { version: String },
    UpdateDownloaded { version: String },

    // —— AI 操作 ——
    AiPlanPending { plan_id: String, tool: String, count: u64, bytes: u64 },
    AiPlanApplied { plan_id: String, undo_id: String, count: u64 },
    AiPlanFailed { plan_id: String, reason: String },
}
```

**关键：`Notice` 是数据，不是动作。** 谁发、发给谁、怎么显示，由订阅方决定。

### 3.3 投递通道与降级

```
Level::Info    → 托盘气泡 (NIF_INFO)
                 └ 失败 → 落盘 pending-notices.jsonl，GUI/ops 下次启动补发
Level::Action  → 审批队列 + 托盘气泡（点击打开队列）
                 └ 失败 → 落盘 + 审计告警
Level::Alert   → 托盘气泡 + 闪烁（NIIF_WARNING/NIIF_ERROR）
```

**为什么 `NIF_INFO` 是主通道而不是 WinRT Toast：**

| | `NIF_INFO` | WinRT Toast |
|---|---|---|
| 需要快捷方式 AUMID | **不需要** | **必须** |
| 安装器改动 | 零 | 要写 `System.AppUserModel.ID` |
| Win10/11 表现 | Shell 转成 Toast，进通知中心 | 原生 Toast |
| 跨平台 | 仅 Windows | 仅 Windows |
| 今天能做 | ✅ | 要等安装器改动 |

→ **主通道 `NIF_INFO`，WinRT 作为 P6 的升级项。**

**但 `NIF_INFO` 有个硬约束**：需要一个存活的 `HWND`。当前托盘挂在 GUI 主窗口，
GUI 关了就没了。所以：

- `findx2-ops` 自建隐藏消息窗口 + 独立托盘图标（`uID` 用不同值，避开 GUI 的 `uID=1`）
- GUI 自己的托盘继续负责 GUI 相关通知
- 两者都投递失败 → 落盘补发

**这引出一个重要设计：通知要有「持久化队列」。**

```
%LOCALAPPDATA%\FindX\notify\pending.jsonl   ← 投递失败的通知
%LOCALAPPDATA%\FindX\notify\delivered.jsonl ← 已投递（去重 + 审计用，滚动）
```

GUI/ops 启动时读 `pending.jsonl` 补发，成功则移除。

### 3.4 审批队列（马老师拍板：做队列）

**位置**：GUI 里一个独立页面/抽屉，不是模态弹窗。

**为什么是队列而不是弹窗**：
- AI 可能在无人值守时提交多个计划，逐个弹窗会淹没用户
- 队列支持「一次批准同类」「批量拒绝」
- 用户可以在方便的时候处理，而不是被打断

**队列条目**：
```
[图标] 整理 128 个文件到 D:\整理\2026-12
       计划 #a3f2 · 来自 Cursor · 3 分钟前
       预览: 128 项 / 4.2 GB
       [允许一次] [本会话允许此类] [拒绝] [查看详情]
```

**超时策略**：实际实现 **300s** 无响应 → 视为拒绝（返回 `approval_timeout`）。
**但队列条目保留**，用户事后仍可批准（此时 plan 可能已过期，提示重新生成）。

> **为什么从 120s 改成 300s**：120s 对「用户去接杯水」太短，
> 会导致 AI 频繁失败重试；300s 覆盖「暂时离开又回来」，又不至于挂住会话太久。
> 常量：`tools_write.rs::APPROVAL_TIMEOUT_SECS`。

**这一条很关键**：超时拒绝 ≠ 计划消失。用户回来还能看到「AI 想干什么」。

#### 3.4.1 实现：文件系统队列（跨进程）

```
%LOCALAPPDATA%\FindX\approvals\
  pending\<id>.json     待审批（MCP 写，GUI 读+删）
  decided\<id>.json     审批结果（GUI 写，MCP 读+删）
  expired\<id>.json     过期归档（审计用）
```

**为什么是「两目录 + 各自写」而不是「一个文件 + 跨进程锁」**：
- Windows 文件锁在进程崩溃后会残留，恢复逻辑复杂；
- **写入方唯一**（pending 只有 MCP 写，decided 只有 GUI 写）→ 天然无竞争；
- 每条独立文件，一个坏文件不影响其它条目。

**三个安全细节**（都有测试）：
1. **坏文件按拒绝**：`poll()` 解析失败 → `Decision::Denied`（fail-closed）；
2. **id 路径穿越防护**：`sanitize_id()` 清洗 `[^A-Za-z0-9_-]`，防 `../../evil`；
3. **id 唯一性**：时间戳+pid+进程内自增序号；重复 id 的 `submit()` 报错不覆盖
   （覆盖会让一个计划静默消失）。

**消费语义**：`consume_decision()` 读到即删——同一个批准不能复用两次
（否则 AI 可能拿一次批准执行两次删除）。

**GUI 侧**：`approval_ui.rs` 提供与渲染解耦的状态机
（刷新节流、选中项、批量批准/拒绝、过期视图、托盘红点判据），10 个测试覆盖；
GPUI 独立审批窗口已落在 `findx2-gui-native/src/ui/approval_window.rs`，启动时可按需开窗；
托盘红点角标、数量提示、菜单入口和点击直达也已接入 `native_tray.rs` 与主窗口轮询。

### 3.5 通知去重与合并

- 同 `plan_id` 只通知一次
- 同类 `Info` **30 秒**窗口合并（实现值；设计稿写 5 秒，
  实测 5s 太短——用户连续操作会看到多条同义通知）
- `Progress` 类通知**不进队列**，只更新状态栏（避免刷屏）
- **`ApprovalPending` 永不合并**：每条审批都必须让用户单独看到

## 4. 能力注册表（`findx2-ops`）

### 4.1 为什么需要注册表

三个外壳（MCP / CLI / HTTP）如果各写各的，schema 必然漂移。
注册表是唯一真相：

```rust
pub struct ToolSpec {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,   // 含查询语法说明！
    pub input_schema: serde_json::Value,
    pub risk: Risk,                  // Read | Reversible | Destructive
    pub platforms: Platforms,        // Win | Unix | All
    pub handler: fn(&Ctx, Value) -> Result<Value, OpsError>,
}
```

### 4.2 工具分级（与 `API-AI-DESIGN.md` 一致）

- **L0 只读**：默认全开，无审批
- **L1 可逆写**：plan → apply，走审批队列
- **L2 高危**：默认关，需显式开启 + 审批

### 4.3 plan/apply 协议（防「预览 3 个、执行 3000 个」）

```
plan  → { plan_id, tool, items_hash, count, bytes, risk, expires_at, preview[] }
apply → { plan_id, idempotency_key }
      → 校验 items_hash 未变 → 入审批队列 → 用户批准 → 执行 → { ok, undo_id }
undo  → { undo_id } → 逆操作 → { ok }
```

`plan_id` 10 分钟过期；`items_hash` 不一致直接 `plan_stale`。

## 5. 数据归属调整（标签问题的根治）

当前：`tags.json` 在 `%APPDATA%\FindX\`（GUI 写），服务读不到。

**方案 A（推荐）：标签数据归 `findx2-actions`，服务通过 IPC 被动接收**
- `findx2-actions::tags` 成为唯一读写入口（文件锁保护）
- 服务需要标签时，向 ops/GUI 请求快照，而不是自己读文件
- 好处：单一写者，无并发问题

**方案 B：服务按用户 SID 解析 `%APPDATA%`**
- 服务仍 `LocalSystem`，但要能定位到登录用户
- 需要 `WTSQueryUserToken` + `GetUserProfileDirectory`，复杂度高
- 好处：服务自给自足

→ **选 A**。服务保持无状态，标签是「用户数据」，本就该由用户会话进程管。

## 6. 分阶段路线（修订版）

| 阶段 | 内容 | 验收 | 风险 | 状态 |
|---|---|---|---|---|
| **P0** | `findx2-notify` crate（托盘气泡 + 落盘补发 + 去重）+ 索引建库完成通知 | 建库完成能弹出通知；GUI 关闭时落盘，重开后补发 | 低 | ✅ 气泡真机 `SHOWN`；跨会话补发真机 `DELIVERED` |
| **P1** | `findx mcp` + 注册表 + 只读工具 + 审计 | Claude/Cursor 连上，真实提问可用 | 低 | ✅ 4 个只读工具；握手/审计实测 |
| **P2** | `findx2-actions` 抽离（organizer/rename/tags/recycle/paths）+ GUI 改薄封装 | GUI 行为零变化，但代码走共享 crate | **中**（改动大，必须 GUI 回归） | ✅ GUI 569 测试全绿 |
| **P3** | 审批队列 + L1 写操作（整理）+ `tag:` 进 core | 一次真实整理全流程可回滚，每步有通知 | 中 | ✅ 审批闭环真机验证 |
| **P4** | 物理占用对外（`allocated` 契约）+ 分页排序修复 | 数字口径明确；分页无重复 | 低 | ✅ 2.7.0 起 v7 索引带 `allocated`，服务端 IPC 已填充（`ipc_dispatch.rs`），老库由 `allocated_ready` 触发一次 MFT 补采；分页已改全序 |
| **P5** | IPC 按能力分区重构（纯 Rust 侧） | 线格式不变，测试全绿 | 低（但工作量大） | 待做 |
| **P6** | HTTP/OpenAPI + WinRT Toast + 安装器 AUMID | 端口可关；Toast 原生显示 | 低 | 待做 |

**顺序理由**：
- P0 先做通知，因为它是所有后续阶段的观测基础——没有通知，AI 操作是否生效、索引是否建好都看不见
- P1 先上只读 MCP，最快验证「AI 能连上」
- P2 抽 actions 是 P3 的前置，也是**风险最高的一步**（要动 GUI）
- P4 独立，可并行
- P5/P6 收尾

**实际执行中的两个偏离**：

1. **P2 比预估更顺**。§9 盘点的结论成立：20 个测试整体搬走，
   GUI 用 `pub use` 重导出 → 调用点零改动 → 569 测试全绿。
   唯一额外发现是 `file_transfer::path_key` 也该下沉（路径判等口径必须唯一），
   一并抽到 `findx2-actions::paths`。
2. **P4 没有做到「数字正确」**，只做到「契约正确 + 口径诚实」。
   `alloc` 的抽取连带 `disktree`（固定线程池/内存上限/取消标志的扫描器），
   工程量超出本次范围。改为先定 IPC 契约、service 返回 `None`、
   `usage_top` 明确告知口径——AI 不会被误导，后续补实现不用改契约。

## 7. 阻塞项（必须先修）

| # | 项 | 阻塞 | 修法 | 状态 |
|---|---|---|---|---|
| 1 | 排序 tie 不定 | AI 分页 | 比较器补 `entry_idx` 决胜 | ✅ 全序比较器 |
| 2 | `tag:` 未进 core | 标签能力 | `query.rs` 加修饰符，GUI 侧剥离逻辑删除 | ✅ 含 `-tag:` 顺序陷阱修复 |
| 3 | 标签数据归属 | 标签可搜 | §5 方案 A | ✅ `findx2-actions` 单写者 |
| 4 | `SearchHit` 无 `volume_serial + frn` | 标签按身份落键 | DTO 加字段（`#[serde(default)]` 兼容） | ✅ 已加 |
| 5 | 托盘无 `NIF_INFO` | 所有通知 | P0 一并做 | ✅ 真机验证 |
| 6 | `Win32_UI_Controls` feature 未开 | 审批窗 | Cargo.toml 加 feature | ✅ **不再需要**（审批改队列，不用 TaskDialog） |

## 8. 明确不做（防止范围蔓延）

- ❌ 不重构 `findx2-core` 的搜索/索引算法
- ❌ 不改 `index.bin` 格式
- ❌ 不动 Everything IPC 兼容层
- ❌ 不把 GUI 拆成多个 crate（113 文件虽大，但拆了收益不抵成本）
- ❌ 不做跨平台写操作（P6 之后再说）
- ❌ 不改安装器（除了 P6 的 AUMID 一行）

> 以上六条全部遵守。新增的 `findx2-actions` / `findx2-notify` / `findx2-mcp`
> 都是**新增 crate**，没有拆 GUI，没有动 core 算法，没有改 index.bin 格式。

## 9. 待确认 / 已知限制

1. **`findx2-notify` 的跨平台形态**：Windows 用托盘气泡，mac/Linux 用什么？
   建议 v1 只做 Windows，其他平台 `Notice` 落盘 + GUI 内提示，不阻塞。
   → **已按此实现**：`default_dispatcher()` 在非 Windows 返回纯落盘 dispatcher。
2. **审批队列放哪个窗口**：主窗口侧栏？独立窗口？设置页 tab？
   建议独立窗口（可置顶、不打断主搜索）。
   → **已采用独立窗口**：状态层在 `approval_ui.rs`，GPUI 渲染在
   `findx2-gui-native/src/ui/approval_window.rs`；托盘红点/角标与点击入口也已完成。
3. **`findx2-actions` 抽离时 GUI 的回归范围**：现有 GUI 测试有多少覆盖 organizer/batch_rename？
   需要先盘一遍，否则抽完不知道有没有破坏。

   > **已盘（2026-12-04）**：`organizer.rs` 3 个 `#[test]`、`batch_rename.rs` 8 个、`tags.rs` 9 个，共 20 个。
   > 调用点极少：`organizer` 只被 `ui/organizer_dialog.rs` 调用（1 处），
   > `batch_rename` 集中在 `ui/main_window.rs`（6 处）。
   > **结论：P2 风险比预估低。** 抽离时可把这 20 个测试整体搬到新 crate，
   > GUI 侧只改 import 路径，`main_window.rs` 的 6 处是机械替换。
   > **实际结果**：26 个测试在 `findx2-actions` 通过（20 搬移 + 6 新增 paths），
   > GUI 569 全绿，比预估还顺。

**已知限制**（2026-12-14 按代码逐条复核，原表 5 条里 4 条已在前几版修掉）：

| # | 限制 | 影响 | 状态 |
|---|---|---|---|
| 1 | service 侧内容索引 `tags` 读不到交互用户快照 | 全文检索不能按标签过滤 | **已解决（2.7.13 候选）**。GUI/MCP 保存后发布到 `C:\ProgramData\FindX\tags-snapshots\<用户库哈希>.json`，内容构建合并全部用户快照；`FINDX_TAGS_JSON` 仍作为单文件运维覆盖。多用户同名标签按各自快照内的 ID→名称映射解析 |
| 2 | `allocated` service 不填充 | 占用数字是逻辑大小 | **已解决**：2.7.0 起 v7 索引带 `AllocationSize`，`ipc_dispatch.rs` 填 `allocated: n.allocated`；老库 `allocated_ready=false` 触发一次只补该列的 MFT 重读 |
| 3 | L2 高危阈值未实施 | `organize_apply` 无条目/字节上限 | **已解决**：`tools_write.rs` 已有 L2 闸门（超过条目/字节阈值需额外确认） |
| 4 | GUI 审批窗口 GPUI 渲染未做 | 用户只能手动处理队列文件 | **已解决**：`ui/approval_window.rs` 已有 `render()`，启动时按需开窗；托盘红点/菜单/点击直达已补齐 |
| 5 | `tag_apply` / `rename_apply` 未注册 | AI 不能打标签/批量改名 | **已解决**：`tools_meta.rs` 注册，工具面共 10 个 |
| 6 | FAT/exFAT 等无 MFT/USN 卷不能建库 | 移动盘/存储卡无法索引 | **目录扫描已解决（2.7.13 候选）**：按文件系统分派到路径身份遍历；无 USN 实时游标，文件变更后需手动重建，目录变更监听/轮询增量仍是后续项 |

仍未做（P5 / P6，不是缺陷而是排期）：

- **IPC 仍是单个大枚举**（约 28 个请求变体在 `findx2-ipc/src/lib.rs`），按能力分区的重构没做——线格式不变、纯 Rust 侧，收益是可读性。
- **HTTP/OpenAPI 外壳**未做；**WinRT Toast** 未做（当前主通道是 `NIF_INFO` 托盘气泡，不需要 AUMID）。
