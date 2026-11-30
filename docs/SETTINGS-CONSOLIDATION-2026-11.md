# FindX 设置页整合、统一排除与索引依赖（方案 v6）

日期：2026-11-30。范围：GUI 设置信息架构、文件 / 全文 / 压缩包索引的排除规则、派生索引生命周期。

本版在 v5 基础上做了两件事：

1. **对照当前代码逐项核对**，把方案落到具体文件、函数和数据结构；
2. 把核对中发现的偏差单独列出，避免方案建立在“以为已经这样”的假设上。

---

## 0. 本版结论

- 「服务」独立成页；「索引」页合并文件索引、全文索引、压缩包索引和排除规则；「搜索」页接管查询行为。
- 统一排除模型：`DirPrefix | Glob | Regex` + `.gitignore`，每条规则带 `file_index / content / archive` 三个作用域。
- 相对路径默认对**所有卷**生效，也允许绝对路径和指定卷。
- AppData / 应用缓存默认**只排全文与 OCR、保留文件索引**；系统目录三作用域全排。
- `.gitignore` 默认三作用域全开；主界面只放全局开关和摘要，每仓库覆盖放二级面板。
- 文件索引是主索引；全文 / 压缩包是从文件索引派生的索引，必须记录文件索引的 `build_id`，重建后标记 `stale`。
- `.gitignore` / 规则变更走**子树级增量**，不做全卷重建；影响面过大时才提示重建。

---

## 1. 现状盘点（代码级）

### 1.1 设置页

当前 `SettingsTab`（`crates/findx2-gui-native/src/ui/settings_window.rs`）：

| 枚举 | 侧栏标签 | 当前内容 |
|---|---|---|
| `Appearance` | 外观 | 主题、材质等 |
| `Search` | 搜索 | 默认拼音、结果条数 |
| `Files` | 文件浏览 | 说明页 |
| `Preview` | 预览 | 说明页 |
| `Index` | 索引与服务 | 服务卡 + 索引范围 + 排除目录 textarea + 元数据 + Everything IPC + 落盘间隔 + 维护 |
| `Content` | 全文 | 查询行为 + 全文状态/构建 + OCR + 压缩包 + 范围限额 + 高级 |
| `Shortcuts` | 快捷键 | — |
| `Diagnostics` | 诊断 | — |
| `About` | 关于 | — |

具体函数：

- `render_service_tab`：服务状态、原始命令行、刷新状态、启动/停止、`Auto/Manual`、`GuiAutoOn/GuiAutoOff`、压缩/重建、`ApplyPreferences`。
- `render_index_tab`：磁盘 chips、排除目录 textarea、元数据回填、Everything IPC、落盘间隔。
- `render_content_tab`：`render_content_query`（查询行为）+ `render_content_status` + OCR + 压缩包 + `render_content_scope` + `render_content_advanced`。
- `render_maintenance`：备份后重建/压缩，挂在 `Index` 页。

结论：同一类配置确实被拆在 `Index` 和 `Content` 两页，服务页又把日常开关和高级诊断混在一起。

### 1.2 排除规则

当前有三套独立实现：

| 索引 | 位置 | 形式 | 作用 |
|---|---|---|---|
| 文件索引 | `IndexStore.excluded_dirs: Vec<String>`（`crates/findx2-core/src/index.rs`） | 小写路径前缀 | 全量建库后 `mark_excluded_entries` 打墓碑；USN 增量在 `excluded_for_raw` 跳过 |
| 文件索引持久化 | `<index>.exclude.json` 的 `excluded_dirs`（`persist.rs`） | JSON 数组 | 服务启动加载，CLI `--exclude-dir` 追加 |
| 全文 / OCR | `crates/findx2-content/src/build.rs` 的 `EXCLUDED_PATH_PARTS` | 硬编码 `contains` 片段 | `plan_range_from_store` 规划时跳过 |
| 压缩包 | `crates/findx2-service/src/archive_index.rs` 的 `is_excluded` | 另一份硬编码 `contains` | 压缩包构建时跳过 |

问题：

- 三套规则互不相通，用户在设置页只能编辑文件索引的排除目录；
- 全文的 AppData/缓存排除是硬编码的，用户看不到、改不了；
- 压缩包排除列表比全文短，AppData 下的压缩包仍会被扫描；
- 文件索引排除只支持绝对路径前缀，不支持 Glob/正则/`.gitignore`；
- GUI 里「排除目录」textarea 的说明明确写着“只写 native-dev 草稿，正式重建以 `index.bin.exclude.json` 为准”，也就是说用户在这里改了也不影响正式索引。

### 1.3 索引依赖与状态

当前实际链路：

```text
文件索引 index.bin（v6）
  ├── 全文索引 <index>.content（tantivy）
  └── 压缩包目录 <index>.archive（tantivy）
```

- 全文构建通过 `content_index::run_build` 从 `engine.index_store()` 的条目按 `PLAN_CHUNK = 10_000` 规划，再 `build_from_plan` 抽取入库；
- 压缩包构建通过 `archive_index::run_build` 从文件索引筛 `is_archive_name`，再读压缩包目录；
- 二者都不自己扫盘，方向是对的。

但状态判断有偏差：

- 全文指纹（`content_index.rs` 的 `Fingerprint`）只记 `schema_version + entry_count + volumes`；
- `entry_count()` 是 `entries.len()`，包含墓碑，且 USN 新增文件会追加；
- 因此**全量构建后只要有新文件写入，下次启动就可能被判为 `Stale`**（当前代码的指纹不是稳定 build 身份）；
- 压缩包 `Persisted` 只有 `built_unix`，没有文件索引身份，文件索引重建后无法判断过期；
- `rebuild_volume` 换入新 store 后没有通知全文/压缩包，旧文档仍按旧 FRN 存在，增量 worker 还可能继续把新事件写进旧内容库；
- 维护流程 `service_control.rs` 的 `SUFFIXES` 只备份 `index.bin`、`.v6`、`.exclude.json`、`.tri`、`.tri.pending`，没有 `.content`、`.archive`、策略文件。

### 1.4 发现的偏差与风险

| # | 现状 | 影响 | 处理 |
|---|---|---|---|
| 1 | `excluded_for_raw` 用 `self.volumes.first()` 拼路径 | 多卷时 D: 的 USN 事件可能按 C: 路径匹配，排除失效 | 改为按事件卷 `volume_letter` 取 `VolumeState` |
| 2 | 全文指纹用 `entries.len()` | 正常新增文件也可能导致 `Stale` | 改用文件索引 `build_id`，`entry_count` 只做展示 |
| 3 | 压缩包排除列表与全文不一致 | AppData/缓存压缩包仍被扫描 | 统一走 `IndexPolicy` 的 `archive` 作用域 |
| 4 | 压缩包没有文件索引身份 | 文件索引重建后压缩包结果 FRN 错位 | `Persisted` 增加 `file_build_id`，不匹配即 `Stale` |
| 5 | 全文 `Stale` 时仍允许 `rebuild=false` 追加构建 | 新旧 FRN 文档混在一起 | `Stale` 时只允许“重建”，禁用“构建” |
| 6 | `replace_index_store` / `rebuild_volume` 后无派生索引通知 | 旧内容/压缩包继续服务，结果跳转可能错位 | 换入后调用 `on_index_rebuilt()`，标记 stale 并暂停增量 |
| 7 | 内容 `apply_job` 遇到墓碑直接跳过 | 规则放行后“复活”的条目不会被重新抽取 | 增加 `revive_entry` + Upsert 路径，允许墓碑条目重新入库 |
| 8 | 硬编码 `contains(":\\windows\\")` | 用户目录里出现同名片段也会被误排除 | 规则引擎按路径边界匹配 |
| 9 | GUI 排除目录只是 native-dev 草稿 | 用户以为改了正式索引，实际没有 | P1 改为服务端策略，GUI 通过 IPC 读写 |
| 10 | 维护 `SUFFIXES` 不含派生索引/策略 | 重建/压缩的备份与回滚不完整 | 补齐 `.content`、`.archive`、`.policy.json`、`.build-id` |

---

## 2. 目标信息架构

### 2.1 页签

| 页签 | 内容 |
|---|---|
| **搜索** | 启用全文、默认模式、命中摘要、全文拼音、混合上限、结果条数 |
| **索引** | 扫描磁盘、排除规则、文件索引状态、全文索引状态/构建、压缩包、格式/OCR/限额、重建/压缩 |
| **服务** | 运行状态、启动/停止、随 Windows 启动、登录时启动 FindX、备份后重建/压缩、日志、高级命令行 |
| 文件浏览 / 预览 / 外观 / 快捷键 / 诊断 / 关于 | 保持 |

`SettingsTab` 调整：

- 新增 `Service`；
- `Index` 标签从「索引与服务」改为「索引」；
- `Content` 从侧栏移除，`from_canonical("content")` 兼容映射到 `Index`，旧的深链接不失效；
- `settings_search.rs` 里 `tab: "content"` 的设置项改到 `"index"` 或 `"search"`，并补充排除规则、Git 忽略、策略测试等条目。

### 2.2 搜索页

从 `render_content_query` 整体迁移：

- 启用全文搜索（保留；首次开启仍触发缺失/过期构建，但状态和构建按钮在索引页）；
- 默认搜索模式（文件名 / 全文 / 混合）；
- 命中摘要；
- 全文拼音首字母 / 全拼；
- 混合模式内容上限；
- 结果条数（现在在 `render_search_tab`）。

搜索页只放“查询行为”，不出现索引目录、构建进度、OCR、压缩包。

### 2.3 索引页

按“用户在做什么”分小节，全部在同一页内折叠/滚动：

1. **扫描范围与排除**
   - 磁盘 chips；
   - 排除规则表（P1）；
   - 预设按钮、规则测试；
   - Git 忽略摘要 + 「管理项目规则…」二级面板（P2）。
2. **文件索引**
   - 条目数、健康状态、元数据回填进度；
   - 备份后重建 / 压缩；
   - 排除规则变更后的“应用到现有索引”进度。
3. **全文索引**
   - 启用开关；
   - 状态、构建进度（扫描/抽取/当前文件/OCR）；
   - 支持格式（Office/PDF/代码与文本）；
   - 单文件上限；
   - OCR；
   - 拼音辅库状态；
   - 构建 / 取消 / 重建。
4. **压缩包条目**
   - 开关、状态、扫描进度、重建。
5. **高级（默认折叠）**
   - schema 版本、索引目录、旧版兼容说明、诊断入口。

### 2.4 服务页

只保留：

- 状态卡：运行中/已停止、PID、索引路径、管道、版本；
- 启动 / 停止；
- 「随 Windows 启动」开关（内部映射 `Auto/Manual`）；
- 「登录时启动 FindX」开关（内部映射 `GuiAutoOn/GuiAutoOff`）；
- 维护：备份后重建、备份后压缩、打开日志目录；
- 「高级」折叠：只读命令行 + 复制、身份校验详情。

删除/合并：

| 现状 | 处理 |
|---|---|
| 「刷新服务状态」 | 删除；页面可见时每 2s 自动轮询 |
| 「应用已保存的服务选项」 | 删除；保存即应用，失败回滚开关并提示 |
| 「服务开机自启」+「服务手动启动」 | 合并为一个开关 |
| 「登录时自动启动 FindX」+「关闭登录自启」 | 合并为一个开关 |
| 原始命令行常驻 | 收进「高级」，默认不显示 |
| Index 页底部的重建/压缩 | 移到服务页「维护」 |

---

## 3. 统一排除模型

### 3.1 规则类型

```rust
enum Base {
    Absolute,          // C:\...、\\server\share\...
    AllVolumes,        // 相对路径，对每个卷根展开
    Volume(char),      // 只对指定卷
}

enum RulePattern {
    DirPrefix { base: Base, path: String },
    Glob      { base: Base, pattern: String },
    Regex     { base: Base, pattern: String },
}

struct ExcludeRule {
    id: String,            // 稳定 ID，如 "auto:windows" / "user:01H..."
    pattern: RulePattern,
    file_index: bool,
    content: bool,
    archive: bool,
    source: RuleSource,    // Auto | User | GitIgnore
    enabled: bool,
    note: String,
}

struct IndexPolicy {
    version: u32,
    drives: Vec<char>,
    rules: Vec<ExcludeRule>,
    gitignore: GitIgnoreSettings,
    revision: u64,
}
```

`GitIgnoreSettings`：

```rust
struct GitIgnoreSettings {
    enabled: bool,
    scopes: Scopes,                 // 默认三作用域全开
    only_git_worktree: bool,        // 默认 true
    overrides: Vec<GitRepoOverride>,
}

struct GitRepoOverride {
    root: String,                   // 仓库根，小写绝对路径
    enabled: bool,
    scopes: Scopes,
}
```

`Scopes` 就是 `{ file_index, content, archive }` 三个 bool。

### 3.2 路径语义

统一规范化：

- 小写；
- 反斜杠；
- 去掉尾部分隔符（卷根除外）；
- 目录规则匹配自身及子路径；
- 路径比较按字符边界，不做 `contains` 子串匹配。

绝对路径：

- `C:\Users\a\AppData`；
- UNC `\\server\share\dir`；
- 只对该路径生效。

相对路径：

- 默认 `Base::AllVolumes`；
- 对每个卷根各展开一次：`C:\` + 相对、`D:\` + 相对……；
- 也可选择 `Base::Volume('D')`，只对 D: 生效；
- 相对 DirPrefix 锚定卷根，例如 `Users\chaoj\AppData` 等价于 `C:\Users\chaoj\AppData`、`D:\Users\chaoj\AppData`；
- 想匹配任意层级用 Glob：`**\target\debug`；
- 相对 Regex 匹配“卷根之后的路径”，绝对 Regex 匹配完整路径；
- 默认大小写不敏感。

Linux/macOS：

- 卷根使用挂载点；相对规则同理按挂载点展开；
- 默认规则只放跨平台的开发缓存和系统目录，避免误伤 `/tmp` 等共享目录。

### 3.3 作用域与优先级

作用域：

- `file_index`：文件名/路径索引是否跳过；
- `content`：全文抽取 / OCR 是否跳过；
- `archive`：压缩包条目扫描是否跳过。

同一路径可以只排全文、保留文件索引（AppData 的默认策略）。

优先级：

1. **显式规则（Auto + User）**：命中且对应作用域为 true → 排除；
2. **GitIgnore**：`Ignore` → 排除；`Whitelist`（`!`）→ 不排除，但不能反选显式规则；
3. 显式规则之间没有“包含”语义，只有“排除”，所以 Auto 和 User 是并集；
4. Auto 规则被编辑时转为 User，原 Auto 禁用；「恢复默认」删除对应 User 覆盖并重新启用 Auto。

GitIgnore 的 `!` 只覆盖 GitIgnore 自身的忽略；用户手动加的排除不能被项目文件反选。

### 3.4 默认规则

全部以 `Base::AllVolumes` 的相对规则呈现，可见、可改、可禁用。

**系统目录（三作用域全排）**

| 规则 | file_index | content | archive |
|---|---|---|---|
| `\Windows` | ✓ | ✓ | ✓ |
| `\Program Files` | ✓ | ✓ | ✓ |
| `\Program Files (x86)` | ✓ | ✓ | ✓ |
| `\ProgramData` | ✓ | ✓ | ✓ |
| `\$Recycle.Bin` | ✓ | ✓ | ✓ |
| `\System Volume Information` | ✓ | ✓ | ✓ |

**开发 / 应用缓存**

| 规则 | file_index | content | archive | 说明 |
|---|---|---|---|---|
| `\AppData\Local` | ✗ | ✓ | ✓ | 文件名仍可搜，避免缓存图片 OCR |
| `\AppData\Roaming` | ✗ | ✓ | ✓ | 同上 |
| `\AppData\LocalLow` | ✗ | ✓ | ✓ | 同上 |
| `\.cargo` | ✗ | ✓ | ✓ | 同上 |
| `\.rustup` | ✗ | ✓ | ✓ | 同上 |
| `\node_modules` | ✓ | ✓ | ✓ | 文件搜索里也基本是噪声 |
| `\.git` | ✓ | ✓ | ✓ | 只排 `.git` 内容，不影响仓库根 `.gitignore` |
| `\__pycache__` | ✓ | ✓ | ✓ | — |
| `\target\debug` | ✓ | ✓ | ✓ | — |
| `\target\release` | ✓ | ✓ | ✓ | — |

用户可逐条关闭、改作用域、改成指定卷；`node_modules` / `.git` 如果希望保留文件名搜索，也可以改成 `file_index=false`。

### 3.5 持久化与迁移

新增 `<index>.policy.json`：

```json
{
  "version": 1,
  "revision": 12,
  "drives": ["C", "D"],
  "rules": [
    {
      "id": "auto:appdata-local",
      "pattern": { "kind": "dir_prefix", "base": "all_volumes", "path": "\\AppData\\Local" },
      "file_index": false,
      "content": true,
      "archive": true,
      "source": "auto",
      "enabled": true,
      "note": "应用缓存，保留文件名搜索"
    }
  ],
  "gitignore": {
    "enabled": true,
    "scopes": { "file_index": true, "content": true, "archive": true },
    "only_git_worktree": true,
    "overrides": []
  }
}
```

迁移：

- 启动时先读 `.policy.json`；不存在则读旧 `.exclude.json`；
- 旧 `excluded_dirs` 的每一项转成 `User + Absolute + DirPrefix`，三作用域全开；
- 旧文件保留为 `.exclude.json.migrated`（或原样保留只读），便于回滚；
- 迁移是原子的：先写 `.policy.json.tmp`，rename；
- 如果 `.policy.json` 损坏：不静默使用空规则，状态里报错，阻止重建，提示修复/恢复默认；
- CLI `--exclude-dir` 仍然作为本次构建的追加 User 规则，合并进策略；是否持久化由 CLI 参数决定（默认持久化，`--exclude-dir-transient` 可只本次生效）。

维护流程：

- `service_control.rs` 的 `SUFFIXES` 增加 `.policy.json`、`.build-id`；
- 备份/回滚时把 `.content`、`.archive` 作为派生索引一并复制，确保回滚后与旧文件索引匹配；
- 重建时把新 `.policy.json` 一起 promote，避免重建后规则丢失。

### 3.6 匹配与性能

推荐实现：

- 新建 `crates/findx2-policy`，只依赖 `serde`、`globset`、`regex`、`ignore`；
- `Cargo.lock` 里 `globset 0.4.21`、`ignore 0.4.34` 已作为传递依赖存在，新增直接依赖不会引入新的下载；
- `IndexStore` 增加 `policy: IndexPolicy` 和运行时 `matcher: Option<Arc<CompiledPolicy>>`；`IndexStore` 只 derive `Clone`，新增字段不影响 v6 二进制格式；
- 持久化仍走独立 JSON 边车，不写进 `index.bin`；
- `CompiledPolicy` 预编译：
  - `Vec<(normalized_prefix, RuleId)>`，按前缀长度降序，先走 `starts_with`；
  - `GlobSet` 一次编译多模式；
  - `Vec<(Regex, RuleId)>`；
  - `.gitignore` matcher 按仓库根索引；
- 匹配顺序：DirPrefix → Glob → Regex → GitIgnore；命中即返回，不继续跑更慢的规则；
- 相对规则展开：启动/策略变更时把 `AllVolumes` 展开成具体前缀，避免每条路径循环卷列表；
- 大规则集（>1000 条）在 UI 提示；正则默认只允许少量，并在“测试路径”里显示耗时警告。

### 3.7 规则编辑与测试

规则表列：

- 规则（路径 / 模式）；
- 类型（目录 / Glob / 正则）；
- 基准（绝对 / 所有卷 / 指定卷）；
- 作用域（文件 / 全文 / 压缩包，三个小勾）；
- 来源（默认 / 用户 / Git）；
- 启用；
- 操作（编辑 / 删除 / 恢复默认）。

添加/编辑对话框：

- 类型、基准、路径/模式、备注、三个作用域；
- 保存时编译校验，非法 Glob/正则拒绝保存并定位错误；
- Auto 规则编辑后生成 User 覆盖，原 Auto 标记“已被覆盖”；
- 「恢复默认」只恢复该 Auto 规则。

“测试路径”：

- 输入绝对路径；
- 服务端 `PolicyTest` 返回：命中的规则列表、来源、作用域、最终每个作用域的排除结果；
- 这样 GUI 不需要复制匹配逻辑，避免两边语义漂移。

---

## 4. 文件索引集成

### 4.1 构建

`build_full_disk_index` 当前签名接收 `excluded_dirs: Vec<String>`。P1 改为：

```rust
pub fn build_full_disk_index(
    output: &Path,
    full_stat: bool,
    max_scan_threads: usize,
    progress_file: Option<&Path>,
    volume: Option<String>,
    volumes: Option<Vec<String>>,
    policy: IndexPolicy,
) -> Result<()>
```

流程：

1. MFT/ENUM 扫描仍完整枚举（目录结构必须完整，不能因为排除目录而漏父链）；
2. 合并多卷；
3. `store.set_policy(policy)`；
4. `store.mark_excluded_entries(Scope::FileIndex)`：
   - 遍历条目，命中 `file_index=true` 的规则 → 打墓碑；
   - 目录规则命中时，其子路径也会被前缀命中，不需要额外递归；
5. 写 `.policy.json` 和 `.build-id`。

不在扫描阶段物理过滤的原因：

- MFT 枚举本身已经读了全部记录，物理过滤省不了多少 IO；
- 打墓碑可以保留“规则放行后复活”的能力；
- 与现有 `mark_excluded_entries` 行为一致，风险低。

### 4.2 USN 增量

`IndexStore::excluded_for_raw` 改为：

```rust
fn excluded_for_raw(&self, volume_letter: u8, raw_parent_id: u64, raw_name: &str) -> bool
```

- 按 `volume_letter` 找到对应 `VolumeState`，不再用 `volumes.first()`；
- 用该卷的根前缀/分隔符拼完整路径；
- 只检查 `Scope::FileIndex`；
- 父目录尚未在 `dirs` 中时仍按现有策略放行，等子项事件再判。

### 4.3 规则变更后的“复活”

新增：

```rust
impl IndexStore {
    pub fn set_entry_excluded(&mut self, idx: usize, excluded: bool);
    pub fn revive_entry(&mut self, idx: usize) -> bool;
}
```

- `excluded=true`：设置 `ATTR_DELETED` + `deleted` 位图；
- `excluded=false`：清除墓碑位；
- 复活时不改名字，不需要 `note_name_change`；但如果条目在外部已被删除，USN Delete 会再次打墓碑。

策略变更（用户添加/删除规则、`.gitignore` 变化）走 `policy reconcile`：

1. 记录旧 `CompiledPolicy`；
2. 编译新策略；
3. 扫描现有条目，得到 `newly_excluded` / `newly_included`；
4. 文件索引：分别打墓碑 / 复活；
5. 全文：按 FRN 删除 / Upsert；
6. 压缩包：按外层 FRN 删除 / 补建（见 §6）；
7. 更新 `policy.revision`，写盘。

第一版可以全表扫描（纯内存路径匹配，不做磁盘枚举），并显示进度；后续如果规则很多，再按 DirPrefix 先缩小候选集。

### 4.4 多卷

- 规则展开按卷进行；
- `mark_excluded_entries` 用 `volume_for_entry` 取卷，已经正确；
- `excluded_for_raw` 修复 §1.4 #1；
- 单卷 `rebuild_volume` 后重新套用策略，并 bump `build_id`（见 §7）。

---

## 5. 全文索引集成

### 5.1 规划

`plan_range_from_store` 增加策略参数：

```rust
pub fn plan_range_from_store(
    store: &IndexStore,
    vols: &[(String, String)],
    start: usize,
    end: usize,
    st: &mut BuildStats,
    policy: &CompiledPolicy,
) -> Vec<PlanItem>
```

顺序：

1. 扩展名白名单（不变，先过滤 ~99% 非文本）；
2. 文件索引墓碑（不变，`file_index` 排除的条目已墓碑）；
3. `policy.excluded(path, Scope::Content)` → `skipped`；
4. 卷归属、FRN、路径组装。

删除 `EXCLUDED_PATH_PARTS` 和 `is_excluded_path`，默认值全部来自 `IndexPolicy`。

注意：

- AppData 默认 `file_index=false`，条目没墓碑，所以内容规划必须靠 `Scope::Content` 跳过；
- 不能只依赖文件索引墓碑，否则 AppData 仍会被全文/OCR 扫描。

### 5.2 增量

`content_index::notify_applied` 继续把 `ChangeEvent` 转 `Job`：

- `Create` / `DataOrMeta` / 重命名 → Upsert；
- `Delete` → Delete；
- 构建期间进 `stash`，构建结束再应用（现有逻辑）。

需要调整：

- `apply_job` 遇到墓碑：
  - `Delete`：按现有逻辑删除；
  - `Upsert`：如果墓碑是“规则排除”造成的，不应跳过；先 `revive_entry`，再抽取；
  - 如果条目是真正删除（外部 Delete 已处理），仍跳过；
- 新增 `JobKind::PolicyReconcile` 或在策略变更时直接批量调用 `delete_by_frn` / `index_doc`，避免逐条走 USN 队列；
- `Stale`（build_id 不匹配）时**不启动**增量 worker；等重建完成后再启动，避免旧库继续混入新 FRN 文档。

### 5.3 进度

当前 `BuildProgress`：

```rust
entry_total, scanned, extracted, skipped, failed
```

增加：

```rust
phase: Scan | Extract | Ocr | Commit,
current_path: String,          // 截断显示，tooltip 完整路径
plan_total: u64,               // 本轮规划出的候选数
extract_total: u64,            // 已进入抽取的候选数
ocr_total: u64,
ocr_done: u64,
failed_samples: Vec<FailedSample>, // 最多 20 条
```

展示：

- 设置页：`扫描 x/y（p%）· 抽取 a/b · 跳过 s · 失败 f`；
- 第二行：`当前：...\foo.docx`；
- OCR 开启时：`OCR 图片/扫描页 x/y`；
- 失败样本可展开，显示路径 + 错误；
- 状态栏胶囊只显示 `扫描 p%` 或 `抽取 a/b`，点击进设置页。

批次保持 `PLAN_CHUNK = 10_000`，规划完成立即上报，避免首批抽取慢时进度停在 0。

### 5.4 Stale 与重建

- `content_state == Stale` 时：
  - 搜索入口回退到标题模式（2.5.18 已做）；
  - 底部胶囊显示“文件索引已重建，需重建全文”；
  - 设置页“构建”按钮禁用，只保留“重建”；
- `rebuild=true` 走 tmp 目录 + promote，旧库构建期间继续服务（现有逻辑）；
- 重建完成后写新的 `file_build_id`、`policy_revision`；
- 取消后恢复旧库并保持 `Stale` 状态，允许再次重建。

---

## 6. 压缩包集成

### 6.1 构建

`archive_index::run_build` 的 `is_excluded` 替换为：

```rust
policy.excluded(&path, Scope::Archive)
```

同时：

- `Persisted` 增加 `file_build_id: String`、`entry_count: usize`、`volumes: Vec<String>`、`policy_revision: u64`；
- `init` 时读取并比较：
  - `file_build_id` 缺失（旧版）→ 视为 `Ready` 但提示“旧版无指纹”；
  - 不匹配 → `Stale`；
- `ArchiveStatus` 增加 `stale`/`detail`，GUI 显示“文件索引已重建，需重扫”。

### 6.2 重建策略

- 文件索引重建后，压缩包 `Stale`；
- 如果 `archive_enabled`，后台自动排队重扫（压缩包构建通常比全文快）；
- 如果用户关闭了压缩包，只标记 stale，不自动跑。

### 6.3 增量

P2 目标：

- 当前 generation 目录打开 tantivy writer；
- 策略变更时：
  - 新排除：按外层文件 FRN `delete_term`（一个 FRN 对应包内所有条目，一次删干净）；
  - 新放行：从文件索引找到对应压缩包，`list()` 后 `add_document`；
- 提交后更新 `policy_revision`；
- 如果当前 generation 无法打开 writer（被占用/损坏），回退为“标记 stale + 后台重建”，并在设置页提示。

如果 P2 实现成本高，可以先做“策略变更 → 标记 stale → 后台重建压缩包”，不阻塞文件/全文的增量。

---

## 7. 派生索引生命周期（build_id）

### 7.1 为什么需要 build_id

当前 `entry_count + volumes` 不是稳定身份：

- USN 新增文件会改变 `entries.len()`；
- 压缩会改变条目数；
- 单卷重建会改变 FRN；
- 这些场景有的应该保持全文可用（新增文件），有的必须失效（重建）。

所以需要一个“文件索引命名空间身份”。

### 7.2 方案

新增 `<index>.build-id`：

```json
{
  "build_id": "01J...ULID",
  "created_unix": 1764500000,
  "kind": "full | volume-rebuild | volume-remove",
  "volumes": ["C", "D"]
}
```

写入时机：

| 操作 | build_id |
|---|---|
| 首次全量建库 | 新建 |
| CLI `index` 全量重建 | 新建 |
| 单卷 `rebuild_volume` | 新建（保守：整库失效） |
| 删除卷 / 合并卷 | 新建 |
| 启动自动修复坏索引 | 新建 |
| 压缩 `compact` | 保留 |
| 启动 v5→v6 转换 | 保留（命名空间没变） |
| USN 增量 | 保留 |
| 规则变更（不重建） | 保留 |

读取：

- 服务启动时读 `<index>.build-id`；
- 没有文件（旧版）→ `build_id = ""`，全文/压缩包按旧逻辑兼容，状态里提示“旧版无 build_id”；
- `content_index::Fingerprint` / `archive_index::Persisted` 记录 `file_build_id`；
- 比较不一致 → `Stale`。

为什么用边车而不是直接塞进 v6 manifest：

- 不 bump 二进制格式，风险低；
- 维护/回滚/外部 CLI 都容易读写；
- 后续如果要做 per-volume build_id，可以平滑扩展。

### 7.3 触发矩阵

| 事件 | build_id | 全文 | 压缩包 | 处理 |
|---|---|---|---|---|
| USN 新增/修改/删除 | 不变 | 增量跟随 | 增量/下次重扫 | 正常 |
| 规则变更（排除/放行） | 不变 | 子树/全表 reconcile | 按 FRN 增删或 stale | §4.3 / §5.2 / §6.3 |
| 压缩 compact | 不变 | 保持 Ready | 保持 Ready | entry_idx 变化不影响 FRN key |
| 单卷重建 | 新 | Stale | Stale | 暂停增量，等重建 |
| 全量重建 | 新 | Stale | Stale | 同上 |
| v5→v6 转换 | 不变 | 保持 | 保持 | 命名空间未变 |
| 删除卷 | 新 | Stale | Stale | 保守失效 |

### 7.4 维护与备份

`service_control.rs`：

- `SUFFIXES` 增加 `.policy.json`、`.build-id`；
- `copy_bundle` 增加 `.content`、`.archive`（目录）；
- 重建时备份旧派生索引，promote 新文件索引 + 新策略 + 新 build_id；
- 如果重建失败回滚，旧 `.content` / `.archive` 一起恢复；
- 压缩只备份/保留 `.build-id`，派生索引不需要复制（compact 不改变命名空间）。

---

## 8. GitIgnore

### 8.1 发现

从文件索引里找文件名是 `.gitignore` 的条目：

- 文件索引默认不排除 `.gitignore`（它在仓库根，不在 `.git` 下）；
- 对每个 `.gitignore`，检查其父目录链上是否存在 `.git`（文件或目录）；
- 默认只接受 Git 工作树里的 `.gitignore`，可在 UI 关闭该限制；
- 可选支持 `.git/info/exclude`（读文件系统，不依赖文件索引，因为 `.git` 可能被排除）；
- 全局 gitignore（`core.excludesFile`）暂不支持，P3 再加。

检测结果缓存：

```rust
struct GitRepo {
    root: PathBuf,          // .gitignore 所在目录
    matchers: Vec<Gitignore>, // 支持嵌套
    rule_count: usize,
    mtime: u64,
    override_: Option<GitRepoOverride>,
}
```

### 8.2 语义

使用 `ignore` crate 的 `GitignoreBuilder` / `Gitignore`：

- 支持 `#`、`!`、`/`、`**`、目录规则、转义；
- 嵌套 `.gitignore` 按目录深度从深到浅匹配，深的优先；
- 用 `matched_path_or_any_parents` 处理“父目录被排除时子文件不能反选”的 Git 语义；
- `!` 只在 GitIgnore 内部生效，不覆盖显式 Auto/User 排除。

### 8.3 全局配置 + 每仓库覆盖

主界面（索引页）：

- 「使用项目 .gitignore」总开关；
- 三个作用域复选框，默认全开；
- 摘要：`已发现 12 个仓库 / 86 条规则`；
- 「管理项目规则…」按钮。

二级面板：

- 仓库列表：根路径、`.gitignore` 数量、规则数、修改时间、状态（跟随全局/已覆盖）；
- 每行：
  - 启用/禁用该仓库；
  - 三个作用域复选框；
  - 「恢复跟随全局」；
- 默认不写覆盖；只有改过的仓库才写入 `overrides`；
- 仓库删除、`.gitignore` 删除时清理覆盖项；
- 面板只读展示规则数，不逐条编辑；需要精细控制时用 User 规则。

### 8.4 `.gitignore` 变更：子树增量

触发：

- USN 检测到 `.gitignore` 写入/新增/删除/重命名；
- 去抖约 1 秒，合并同一仓库的连续事件。

处理：

1. `root` = `.gitignore` 所在目录；只处理 root 子树。
2. 编译旧 matcher（内存缓存）和新 matcher（磁盘上的新文件）。
3. 扫描 root 子树内已索引的条目：
   - 第一版可以全表扫描 + 路径前缀过滤（纯内存，不重新枚举磁盘）；
   - 后续如果慢，建立临时 `parent_dir_idx -> children` 邻接表，只遍历子树。
4. 对每个条目比较旧/新匹配结果，得到：
   - `newly_excluded`：旧不排、新排；
   - `newly_included`：旧排、新不排。
5. 文件索引：
   - 新排除：`set_entry_excluded(true)`；
   - 新放行：`revive_entry(idx)`；如果条目在构建时被物理过滤（当前实现不会，保留兜底），对 root 子树做一次局部枚举补回。
6. 全文：
   - 新排除：`delete_by_frn(volume, frn)`；
   - 新放行：构造 `JobKind::Upsert`，走现有增量队列（或直接 `extract_text` + `index_doc`）；
   - 构建中：进 `stash`，构建结束应用；如果构建期间规则变化，构建结束后再跑一次 reconcile。
7. 压缩包：
   - 新排除：按外层 FRN 删除；
   - 新放行：重新 `list()` 后写入；
   - 失败/不支持增量：标记 `Stale`，后台重建。
8. 更新 `policy.revision`，写盘。

阈值：

- root 子树受影响条目 > 20 万；
- 或 `.gitignore` 位于卷根；
- → 不强行全量，提示“规则变化较大，建议重建全文/压缩包”，用户确认后后台重建。

### 8.5 已知限制

- `!` 不能把“被显式规则排除的父目录”下的文件重新包含；
- 只支持仓库内 `.gitignore`，不支持全局 gitignore（P3）；
- `.gitignore` 规则变化不会触发文件索引的磁盘重扫，只做现有条目的增删；如果文件索引本身漏了某个新文件，仍依赖 USN/下次重建；
- 正则规则比前缀/Glob 慢，UI 会提示。

---

## 9. 设置页交互细节

### 9.1 索引页布局

```text
[扫描范围与排除]
  磁盘 chips
  规则表（可滚动，最多 8 行后内部滚动）
  [预设：系统目录] [开发缓存] [AppData 仅全文] [恢复默认]
  [测试路径...]
  Git 忽略：☑ 使用项目 .gitignore   文件☑ 全文☑ 压缩包☑
  已发现 12 个仓库 / 86 条规则        [管理项目规则…]

[文件索引]
  条目 / 健康 / 元数据回填
  [备份后重建] [备份后压缩]

[全文索引]
  启用全文 ☑
  状态 / 进度 / 当前文件
  格式：Office☑ PDF☑ 代码与文本☑
  单文件上限 [64] MB
  OCR：启用 / 下载 / 回填 / 删除
  拼音辅库状态
  [构建] [取消] [重建]

[压缩包条目]
  启用 / 状态 / [重新扫描]

[高级]（折叠）
  schema / 索引目录 / 诊断
```

### 9.2 规则编辑器

- 表格行高紧凑，作用域用三个小勾选，避免三列过宽；
- 规则多时表格内部滚动，页面不整体滚动；
- 编辑 Auto 规则时弹确认：“将创建用户覆盖并禁用默认规则”；
- 删除 User 规则后，如果对应 Auto 规则存在且被覆盖，提示“可恢复默认”；
- 「测试路径」结果按作用域分三行显示：文件 / 全文 / 压缩包，每行列出命中规则。

### 9.3 Git 面板

- 用现有设置页的二级覆盖层/模态，不新开窗口；
- 列表按仓库根排序；
- 每行右侧「跟随全局 / 已覆盖」状态；
- 底部：「全部恢复跟随全局」；
- 关闭面板时如果有未保存修改，提示保存/放弃。

### 9.4 服务页

- 状态卡每 2s 轮询；
- 开关切换立即调用 `service_control`，成功后更新快照；失败回滚并提示；
- 维护按钮点击后显示进度/禁用，完成后刷新状态；
- 原始命令行折叠区提供“复制”；
- 身份校验详情只在高级区展示。

### 9.5 搜索页

- 「启用全文搜索」放在最上面；
- 旁边显示当前状态（未建/构建中/就绪/需重建），点击跳索引页；
- 默认模式按钮保持选中态；
- 其余查询开关不涉及索引构建。

---

## 10. 实施顺序与验收

### P0：页面整合（纯 UI，可独立发布）

改动：

- `settings_window.rs`：新增 `SettingsTab::Service`；`Index` 标签改「索引」；`Content` 从侧栏移除并映射到 `Index`；
- `render_service_tab` 移到服务页；
- `render_content_query` 移到搜索页；
- `render_content_status` / OCR / 压缩包 / 范围 / 高级移到索引页；
- 服务页删除刷新/应用/自启重复按钮，原始命令折叠；
- `settings_search.rs` 更新 tab 映射和标签；
- 保留排除 textarea 但移到索引页「高级」，文案明确“P1 起由服务端策略管理”。

验收：

- 侧栏 9 项，服务独立；
- 搜索页不再出现索引构建/OCR/压缩包；
- 索引页能看到文件、全文、压缩包三块；
- 服务页只有状态、启停、两个自启开关、维护、高级；
- 设置搜索能定位到新页面。

### P1：统一排除（前缀 + Glob + 正则）

改动：

- 新增 `crates/findx2-policy`；
- `findx2-core` 的 `IndexStore` 增加 `policy` + `matcher`；`mark_excluded_entries` 改为按作用域；
- `findx2-windows/src/full_index_build.rs` 接收 `IndexPolicy`；
- `findx2-content/src/build.rs` 删除 `EXCLUDED_PATH_PARTS`，规划时用策略；
- `findx2-service/src/archive_index.rs` 用策略；
- `findx2-service/src/run.rs` 启动时加载/迁移策略，`--exclude-dir` 合并；
- `findx2-ipc` 增加 `PolicyGet / PolicySet / PolicyTest / PolicyApply`；
- GUI 规则表、预设、测试路径；
- 维护 `SUFFIXES` 增加 `.policy.json`。

验收：

- 旧 `.exclude.json` 自动迁移；
- AppData 默认保留文件索引、跳过全文/OCR；
- 自定义 Glob/正则/相对路径对所有卷生效；
- 规则变更后无需重建，能对现有条目增删；
- 多卷 USN 排除正确；
- 规则测试结果与服务端一致。

### P1.5：build_id 与派生索引 stale

改动：

- 新增 `<index>.build-id` 读写；
- `content_index::Fingerprint` 增加 `file_build_id`，替换 `entry_count` 判断；
- `archive_index::Persisted` 增加 `file_build_id`；
- `rebuild_volume` / `replace_index_store` 后调用 `content_index::on_index_rebuilt` / `archive_index::on_index_rebuilt`；
- `Stale` 时暂停内容增量，禁用追加构建；
- 维护 bundle 增加派生索引和 build-id。

验收：

- USN 新增文件后重启，全文仍 `Ready`；
- compact 后全文仍 `Ready`；
- 单卷/全量重建后全文/压缩包 `Stale`，旧文档不再被查询；
- 重建后搜索结果跳转正确；
- 备份/回滚包含派生索引。

### P2：GitIgnore + 子树增量

改动：

- `findx2-policy` 增加 `ignore` 解析、仓库发现、覆盖；
- 服务启动加载 `.gitignore`；
- USN 检测 `.gitignore` 变化，去抖，子树 reconcile；
- 压缩包增量（按外层 FRN 增删）或 stale 回退；
- GUI Git 摘要 + 二级面板。

验收：

- 嵌套 `.gitignore`、`!`、`/`、`**` 语义正确；
- 只认 Git 工作树；
- 每仓库可禁用/改作用域，默认跟随全局；
- `.gitignore` 改动只影响该仓库，不全量重建；
- 超大子树提示重建而不是卡死；
- 压缩包结果与规则一致。

### P3：高级

- 导入/导出 `IndexPolicy` JSON；
- 按类型/大小规则；
- `.git/info/exclude`、全局 gitignore；
- 规则增量性能优化（目录邻接表、前缀索引）；
- 每卷 build_id（只失效受影响卷的派生索引）；
- 正则超时/复杂度保护。

---

## 11. 测试计划

### 单元测试（`findx2-policy`）

- 绝对路径、相对路径、指定卷、UNC；
- 大小写、尾分隔符、路径边界（`C:\Windows` 不误伤 `C:\WindowsApps`）；
- Glob `**`、目录规则、正则；
- Auto/User 并集、GitIgnore `!` 不反选显式规则；
- 嵌套 `.gitignore` 深浅优先级；
- 非法 Glob/正则拒绝。

### core 测试

- `mark_excluded_entries` 只作用于指定 scope；
- `revive_entry` 清除墓碑且不影响其他条目；
- `excluded_for_raw` 多卷使用正确卷根；
- `IndexStore` clone 后 matcher 共享。

### service 测试

- 旧 `.exclude.json` 迁移；
- 策略变更 reconcile：文件墓碑/复活、内容删除/Upsert；
- 内容指纹：USN 新增后仍 Ready，重建后 Stale；
- 压缩包指纹：重建后 Stale，重扫后 Ready；
- `.gitignore` 变更：只处理 root 子树，构建中进 stash；
- 维护备份/回滚包含 `.content`、`.archive`、`.policy.json`、`.build-id`。

### GUI 测试

- 侧栏页面顺序和标签；
- 搜索页无索引配置；
- 索引页三块状态；
- 服务页开关立即生效、失败回滚；
- 规则表编辑/预设/测试路径；
- Git 二级面板默认跟随全局，只有改过的仓库落配置。

### 手工验收

- 新装：自动建文件索引，全文未启用时不显示全文入口；
- 开启全文：构建进度显示扫描/抽取/当前文件；
- OCR 开启：AppData 缓存不再逐张识别；
- 规则添加 AppData 仅全文：文件名仍可搜，全文不抽；
- `.gitignore` 增加 `target/`：该项目 target 下条目从文件/全文/压缩包消失，其他项目不受影响；
- 文件索引重建：全文/压缩包显示 stale，重建后恢复。

---

## 12. 风险与待确认

### 已确定

- 服务独立成页；
- AppData 默认只排全文/OCR，保留文件索引；
- 规则支持目录前缀 + Glob + 正则 + `.gitignore`；
- 相对路径对所有卷生效，也允许绝对路径；
- 所有规则可修改、禁用、删除、恢复默认；
- `.gitignore` 默认三作用域全开，每仓库可覆盖但收进二级面板；
- `.gitignore` 变更走子树增量；
- 文件索引 build_id 变化时派生索引标记 stale，不静默使用旧索引。

### 需要拍板

1. **build_id 存边车 `<index>.build-id`，不塞进 v6 manifest**（推荐，风险低；后续可升级为 manifest 字段）。
2. **规则变更立即后台 reconcile**（推荐），还是只对后续构建生效、现有条目等下次重建？立即 reconcile 体验好，但大规则可能跑几十秒，需要进度和取消。
3. **`.gitignore` 的 `!` 不反选显式排除、也不反选被排除父目录下的文件**（与 Git 语义一致），可以吗？
4. **压缩包策略变更首版允许“标记 stale + 后台重建”兜底**，不强行做增量 writer，可以吗？

确认后按 **P0 → P1 → P1.5 → P2 → P3** 推进。

---

## 13. 实施进度（2026-11-30）

### 已完成

- 新增 `crates/findx2-policy`：`DirPrefix / Glob / Regex` + 三作用域；绝对/所有卷/指定卷；`.gitignore` 发现、嵌套匹配、per-repo 覆盖；默认规则（系统目录三作用域，AppData/.cargo/.rustup 只排全文/压缩包，node_modules/.git 等三作用域）。
- `findx2-core`：`IndexStore.policy / matcher`；`apply_policy` 增量墓碑/复活并返回 `PolicyDelta`；`ATTR_POLICY_EXCLUDED` 区分规则墓碑与真实删除；`excluded_for_raw` 按目录所属卷匹配；`policy_io` 迁移/读写；`build_id` 边车。
- `findx2-windows / macos / linux`：全盘建库接收 `IndexPolicy`，写策略边车、旧兼容边车和 build id。
- `findx2-service`：启动加载/迁移策略并应用；全文/压缩包使用统一作用域；派生索引指纹记录 `file_build_id`；重建后 stale 并通知；`PolicyGet / PolicySet / PolicyTest` IPC；`.gitignore` USN 变化去抖后增量应用。
- `findx2-gui-native`：搜索 / 索引 / 服务三页；查询行为移到搜索页；全文/OCR/压缩包并入索引页；服务页删重复按钮；索引页规则表格（启用、类型、路径、三作用域、来源、删除）、添加规则、恢复默认、加载/应用、测试路径；维护备份包含策略、build id、内容/压缩包索引。

### 仍待完成

- 规则逐条编辑路径/模式（当前可删除后重新添加，作用域和启用可直接改）。
- 全文进度“当前文件 / OCR 子阶段”尚未接入 `ContentStatus`。
- 压缩包策略变更目前“标记 stale + 后台重扫”，未做按外层 FRN 的增量 writer。
- 服务页 2 秒自动轮询尚未加定时器（打开页面/操作后刷新）。
- P3：导入导出、按类型/大小规则、全局 gitignore、每卷 build id。

---

## 14. 端到端安装验证（2026-11-30，2.5.20 candidate）

使用 `installer/FindX-isolated-fixture.iss` 打包并实际安装到 checkout 内的隔离目录，未触碰正式 `C:\Program Files\FindX` 和正式服务。

通过：

- 打包 `FindX-2.5.20-isolated-fixture-setup.exe`，静默安装退出码 0；
- 安装目录包含 `FindX.exe`、`findx2.exe`、`fx.exe`、`findx2-service.exe`、`pdfium.dll`、`FindX.installed`；
- 安装版 `FindX.exe` 可正常启动并保持响应；
- 卸载 `unins000.exe /SILENT` 退出码 0，安装目录被清理；
- 安装版 service 用 `--fixture-root` 建临时索引，启动成功，写出 `<index>.policy.json`、`<index>.build-id`；
- 通过命名管道查询正常；
- 修改策略加入绝对路径规则后重启，`node_modules` 条目从文件索引消失，其他文件保留；
- 安装版 `findx2 content-index` 能建立内容索引目录；service 重启后补写 `findx-content.json`，记录匹配的 `file_build_id`。

发现并修复：

- isolated fixture 安装脚本漏了 `pdf-worker.exe`，已补上；
- `.policy.json` 若被记事本保存为 UTF-8 BOM，`serde_json` 会解析失败并回退默认规则。`policy_io` 已增加 BOM 跳过，并补单测；
- fixture 合成索引的显示路径是 `F:\...`，而 `volume.root_prefix` 是 fixture 目录，导致内置相对规则在 fixture 下不匹配；这是测试夹具限制，正式索引的 `root_prefix` 是 `C:\`，不受影响。

未覆盖：

- 正式安装包覆盖 `C:\Program Files\FindX` 的升级事务（会停生产服务、改正式索引，未在本次自动验证中执行）；
- 真实磁盘上的全文抽取/OCR（fixture 路径不对应真实文件，CLI 能建库但抽取 0 文档）；
- GUI 视觉检查（本轮只验证进程可启动/响应，未做截图级验收）。

---

## 15. 正式安装包升级验证（2026-11-30，2.5.20）

在开发机上实际执行了 `dist\FindX-2.5.20-setup.exe` 覆盖安装；用户已明确本机可随意折腾。

### 通过

- 安装退出码 0，`C:\Program Files\FindX` 全部更新到 2.5.20（含 `pdf-worker.exe` / `pdfium.dll`）；
- 服务 `FindX2Search` 自动恢复 Running，版本 2.5.20；
- 首次启动生成：
  - `C:\ProgramData\FindX\index.bin.policy.json`
  - `index.bin.build-id`
  - `index.bin.policy-applied.json`
- 策略生效：
  - `node_modules` 目录条目不再出现在搜索结果；
  - `target\debug` 目录条目不再出现；
  - `C:\Windows` / `Program Files` 不再出现；
  - AppData 下文件名仍可搜（仅排全文/OCR）。
- 第二次覆盖安装（同版本）成功，策略 marker 保留，服务重启后约 3 秒可查询，不再重复全表策略复核。
- 安装版 GUI 可启动并保持响应。

### 发现的问题

1. **升级事务失败后的恢复不足**
   - 一次失败（磁盘空间不足）后，`C:\ProgramData\FindX` 被移到事务目录，`active.json`/`active.lock` 留在 `FindX-upgrades`；
   - 后续安装报 `Graceful stop timeout` / `Concurrent destination while building`，不会自动恢复或提示清理；
   - 本次手动恢复数据并清理旧事务后才成功。建议：安装器增加“上次事务未完成”检测、自动恢复/明确清理入口、预检磁盘空间。

2. **磁盘空间预检不足**
   - 升级需要备份 app + data + 复制新 data；本次 content 8GB，系统盘一度只剩 59MB，导致备份/回滚失败；
   - 旧 `FindX-upgrades` 目录累计 55GB 未被清理。
   - 建议：安装前检查 data 大小 × 2 + 余量；清理已完成的旧事务；失败信息明确提示释放空间。

3. **内容索引 schema 升级后不自动重建**
   - 升级后 `findx2 status` 显示内容索引 schema 不匹配，需要手动重建；
   - 这是设计选择（避免升级时长时间占用磁盘/CPU），但 GUI 应在状态栏明确提示。

4. **默认排除规则的目录自身匹配**
   - `**\node_modules\**` 只排除了子项，目录本身仍可搜；
   - 已改为 `dir/**` 同时匹配目录自身，并补单测。

---

## 16. 2.5.20 正式索引全文重建（2026-12-01）

- `findx2 content-index --rebuild` 完成：
  - 规划 171,636 个候选；
  - 抽取 167,137 篇；
  - 7.18GB，耗时约 291s；
  - schema v4。
- service 重启后挂载内容库，写入 `findx-content.json`，`file_build_id` 与 `index.bin.build-id` 一致；
- `content:` 查询可用。

发现并修复：

- **USN 增量绕过 content 作用域**：全量构建在 `plan_range_from_store` 过滤，但增量 `apply_job` 没有检查策略，导致新建的 AppData 缓存仍会被抽取/OCR。已在 `apply_job` 的 Upsert 分支加入 content 策略检查，并验证：
  - 新建 `AppData\Local\findx-content-policy-test2.txt`；
  - 文件名搜索可命中；
  - `content:` 搜索不命中。
- 内容索引 schema 升级不会自动重建，需要手动重建；状态栏/GUI 应明确提示。

---

## 17. 安装速度与收尾修复（2026-12-01）

- 安装器不再把派生索引纳入备份：
  - 跳过 `index.bin.content`、两个拼音辅库、`index.bin.archive`、`index.bin.archive.json`；
  - 回滚后这些派生库缺失/过期，由用户在 GUI 一键重建（不自动读盘）；
  - 覆盖安装实测约 **49.5 秒**（此前 7GB content 备份 + 校验明显更慢）。
- 安装器自动清理已完成事务：
  - `Remove-CompletedTransactions` 只删除 state 为 `committed` / `rolled_back` 的旧目录；
  - 保留最新 2 个作为现场；
  - 避免 `FindX-upgrades` 累积几十 GB。
- 磁盘预检改为 `备份 + 新 data`，不再只按 app payload 估算。
- 内容索引过期**不自动重建**：
  - 正常覆盖安装会保留 `.content` 和 `file_build_id`，不会触发重建；
  - 只有 schema 升级 / 文件索引重建导致 `stale` 时才提示；
  - service 只标记 stale，由 GUI 底部状态胶囊提示，用户点“重建”才启动全文重建（避免升级后突然读大量文件/OCR）。
- `findx2 status` 改为只读读取内容索引文档数：
  - 不再创建 tantivy writer；
  - 服务运行时不再报 `LockBusy`。
- 安装脚本保持 UTF-8 BOM：Windows PowerShell 5 解析中文提示所必需。

