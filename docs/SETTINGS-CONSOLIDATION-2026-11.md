# FindX 设置页整合与排除规则统一（讨论稿 v4）

日期：2026-11-30。范围：GUI 设置信息架构、文件 / 全文 / 压缩包索引的排除规则。

## 0. 已确认的决策

- 「服务」独立成页。
- AppData / 应用缓存默认只排除全文与 OCR，保留文件索引。
- 规则类型：**目录前缀 + Glob + 正则 + `.gitignore`**。
- `.gitignore` 默认三个作用域全开（文件/全文/压缩包），**全局配置**；不做每仓库单独配置。
- 相对路径规则对所有卷生效，也允许绝对路径。
- 所有规则（含默认规则）可修改、禁用、删除、添加；默认规则可恢复。
- `.gitignore` 变更走**子树级增量增删**，不做全卷重建。

## 1. 信息架构

| 页签 | 内容 |
|---|---|
| 搜索 | 启用全文、默认模式、命中摘要、全文拼音、混合上限、结果条数 |
| 索引 | 扫描磁盘、排除规则、文件索引、全文索引、压缩包、格式/OCR/限额、重建/压缩 |
| 服务 | 状态、启动/停止、随 Windows 启动、登录启动、备份后重建/压缩、日志、高级命令行 |
| 文件浏览 / 预览 / 外观 / 快捷键 / 诊断 / 关于 | 保持 |

「索引」页：扫描范围与排除 → 文件索引 → 全文索引 → 压缩包 → 高级（折叠）。
「服务」页：删掉刷新/应用/自启重复按钮；原始命令收进高级；状态自动轮询、保存即应用。

## 2. 规则模型

```rust
enum RulePattern {
    DirPrefix { base: Base, path: String },
    Glob     { base: Base, pattern: String },
    Regex    { base: Base, pattern: String },
}

enum Base { Absolute, AllVolumes, Volume(char) }

struct ExcludeRule {
    id: u64,
    pattern: RulePattern,
    file_index: bool,
    content: bool,
    archive: bool,
    source: Auto | User | GitIgnore,
    enabled: bool,
    note: String,
}

struct IndexPolicy {
    drives: Vec<char>,
    rules: Vec<ExcludeRule>,
    use_gitignore: bool,
    gitignore_scopes: Scopes,   // 全局，默认三作用域全开
    content: ContentPolicy,
}
```

### 2.1 相对 / 绝对

- 绝对：`C:\...`、UNC，只对该路径生效。
- 相对：`Users\chaoj\AppData`、`**\node_modules\**`、`target\debug`；
  - 默认对每个卷根各展开一次（`C:\`、`D:\`…）；
  - 可选择只作用于某个卷。
- 相对 DirPrefix 锚定卷根；任意层级用 Glob 的 `**`。
- 相对 Glob 锚定卷根；相对 Regex 匹配卷根之后的路径；绝对 Regex 匹配完整路径；默认大小写不敏感。
- 统一：反斜杠、小写、去尾 `\`；目录规则匹配自身及子路径。

### 2.2 优先级

Auto 默认 → User → GitIgnore。命中即按作用域排除；GitIgnore 的 `!` 不反选 Auto/User 显式规则。

### 2.3 默认规则

- 系统目录（三作用域）：Windows、Program Files、Program Files (x86)、ProgramData、$Recycle.Bin、System Volume Information。
- AppData\Local / Roaming / LocalLow、.cargo、.rustup：**file_index=false，content=true，archive=true**。
- node_modules、.git、__pycache__、target\debug、target\release：建议三作用域全排。
- 全部以相对规则（所有卷）呈现，可改、可禁用；“恢复默认”重置。

### 2.4 GitIgnore（全局配置）

- 从文件索引里发现 `.gitignore`，只对所在目录及子目录生效。
- `ignore` crate 解析：`#`、`!`、`/`、`**`、目录规则、转义；嵌套按深度从深到浅，深优先。
- 只认 Git 工作树（祖先有 `.git`），可在 UI 关闭该限制。
- **全局作用域默认三开**；设置页只有一个“使用项目 .gitignore”开关和三个作用域复选框。
- 不提供每仓库禁用/改作用域；需要精细控制时，用 User 规则覆盖（例如对某个仓库加 `Regex`/`DirPrefix`）。
- 检测到的 `.gitignore` 列表只读展示（仓库路径、规则数、修改时间），用于诊断。

### 2.5 `.gitignore` 变更：子树级增量，不做全量重建

触发：USN 检测到 `.gitignore` 写入/新增/删除/重命名，去抖 ~1s。

处理：

1. `root` = `.gitignore` 所在目录；只处理 root 子树。
2. 用旧 matcher 与磁盘上的新 matcher 分别求值 root 子树内的条目；得到 `newly_excluded` / `newly_included`。
3. 文件索引：
   - 新排除：标记条目 deleted；
   - 新放行：若条目仍在索引（墓碑可复活）则恢复；若构建时被物理过滤，则对 root 子树做一次 `NtQueryDirectoryFile` 局部枚举补回（不是全卷）。
4. 全文索引：
   - 新排除：按路径/FRN 删除 root 子树下的内容文档；
   - 新放行：只对 root 子树做一次**范围内容构建**（`ContentBuild { scope: root }`），不重建全卷；
   - 构建中收到变更：进现有 stash，当前构建结束后应用。
5. 压缩包索引：删除/重建 root 子树下的压缩包条目（按外层路径过滤，不扫全卷）。
6. 若 root 子树条目数超过阈值（例如 20 万）或 `.gitignore` 位于卷根，提示“规则已变化，建议重建内容索引”，不强行全量。

### 2.6 文件索引落地

- 目录前缀沿用现有打墓碑；Glob/正则/GitIgnore 建议 `IndexBuilder` 增加 `PathFilter`，构建时跳过。
- 为了支持“新放行”，物理过滤的条目需要能局部枚举回来；首版可先保留墓碑策略，后续优化空间。
- USN 增量路径使用同一 RuleSet；`.gitignore` 变化走 2.5 的子树增量。

### 2.7 规则编辑器

- 表格：规则、类型、基准（绝对/所有卷/指定卷）、作用域、来源、启用。
- 所有 Auto 规则可编辑：修改转为 User，原 Auto 禁用；“恢复默认”还原。
- 添加：目录 / Glob / 正则；选择基准；勾选文件/全文/压缩包。
- “测试路径”显示命中规则、来源、作用域、最终结果。
- Git 忽略：全局开关 + 三个作用域 + 只读检测列表。
- 校验 Glob/正则；导入导出 P3。

## 3. 全文构建进度

- `扫描 x/y`、`抽取 a/b`、`失败 n`；进度条以扫描为主，抽取第二行。
- 当前文件（截断 + tooltip 全路径）；OCR 阶段单独显示，可取消。
- 批次 10,000；设置页完整、状态栏胶囊简短。

## 4. 实施顺序

1. **P0**：搜索/索引/服务三页；服务页清理。
2. **P1**：RuleSet（前缀 + Glob + 正则）、Base 展开、三索引接入、旧配置迁移、规则编辑器/测试。
3. **P2**：GitIgnore 全局解析 + `.gitignore` 子树增量增删（文件墓碑/复活、内容范围构建、压缩包局部重建）。
4. **P3**：导入导出、按类型/大小规则、增量性能优化。

## 5. 待确认

1. 相对 Glob 锚定卷根、`**` 任意层级；相对 Regex 匹配卷根之后路径——可以吗？
2. Auto 规则编辑后转 User 并禁用原规则，“恢复默认”还原——可以吗？
3. `.gitignore` 全局配置（不做每仓库），变更走 root 子树增量；子树过大时提示重建——可以吗？
