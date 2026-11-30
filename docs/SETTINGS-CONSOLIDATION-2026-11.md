# FindX 设置页整合与排除规则统一（讨论稿 v2）

日期：2026-11-30。范围：GUI 设置信息架构、文件 / 全文 / 压缩包索引的排除规则。

## 0. 已确认的决策

- 「服务」独立成页，不并入索引页。
- AppData / 应用缓存默认**只排除全文与 OCR**，保留文件索引（文件名仍可搜）。
- 排除规则首版不只做目录前缀：支持 **目录前缀 + Glob + 正则**；并自动读取项目里的 `.gitignore`。
- 全文构建的排除必须与文件索引共用同一套规则，不再维护三份硬编码。

## 1. 目标信息架构

| 页签 | 内容 |
|---|---|
| 搜索 | 启用全文、默认模式、命中摘要、全文拼音、混合上限、结果条数 |
| 索引 | 扫描磁盘、排除规则、文件索引状态、全文索引状态/构建、压缩包、格式/OCR/限额、重建/压缩 |
| 服务 | 运行状态、启动/停止、随 Windows 启动、登录时启动 FindX、备份后重建/压缩、日志、高级命令行 |
| 文件浏览 / 预览 / 外观 / 快捷键 / 诊断 / 关于 | 保持 |

「索引」页小节顺序：

1. **扫描范围与排除**：磁盘 chips、规则表、Git 忽略、预设、规则测试。
2. **文件索引**：条目数、健康状态、元数据回填、重建/压缩。
3. **全文索引**：启用、状态/进度、格式（Office/PDF/代码）、单文件上限、OCR、拼音辅库、构建/取消/重建。
4. **压缩包条目**：开关、扫描进度、重建。
5. 高级项默认折叠。

「服务」页只保留：状态、启动/停止、随 Windows 启动、登录启动、备份后重建/压缩、日志、身份校验详情；原始命令行与“刷新/应用”类按钮收进高级或直接删除（状态自动轮询、保存即应用）。

## 2. 统一排除模型

```rust
enum RulePattern {
    DirPrefix(String),   // 规范化小写绝对路径，匹配自身或子路径
    Glob { base: String, pattern: String }, // globset；base 可为卷根/项目根
    Regex(String),       // 完整路径正则，默认大小写不敏感
}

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
    gitignore_scopes: Scopes, // 默认 content + archive，file_index 可选
    content: ContentPolicy,   // 格式/大小/OCR，不属于排除
}
```

### 2.1 匹配优先级

1. **Auto 默认规则**（可逐条关闭）：系统目录、开发缓存。
2. **User 规则**：用户添加的目录/Glob/正则。
3. **GitIgnore**：`.gitignore` 的 Ignore/Whitelist 结果。

规则命中即按作用域排除；GitIgnore 的 `!` 只覆盖 GitIgnore 自身的忽略，不覆盖显式 User/Auto 排除。显式 User 规则优先于 GitIgnore（用户手动加的排除不能被项目文件反选）。

### 2.2 默认规则

- 系统目录（三作用域）：`C:\Windows`、`Program Files`、`Program Files (x86)`、`ProgramData`、`$Recycle.Bin`、`System Volume Information`。
- 开发/应用缓存：
  - `AppData\Local`、`AppData\Roaming`、`AppData\LocalLow`、`.cargo`、`.rustup`：**file_index=false，content=true，archive=true**。
  - `node_modules`、`.git`、`__pycache__`、`target\debug`、`target\release`：建议三作用域全排除（文件搜索里这些也基本是噪声；可逐条关闭）。

### 2.3 GitIgnore 读取

- 从文件索引里找 `.gitignore`（以及可选的 `.git/info/exclude`），读取并解析；只对**其所在目录及子目录**生效。
- 解析用 `ignore` crate 的 `GitignoreBuilder`/`Gitignore`，完整支持 `#`、`!`、`/`、`**`、目录规则、转义。
- 嵌套 `.gitignore`：按目录深度从深到浅匹配，深的优先；`!` 可反选浅层忽略。
- 仅对位于 Git 工作树（祖先存在 `.git` 目录）的 `.gitignore` 生效，避免把随机文本文件当规则；可在 UI 关闭“仅 Git 仓库”限制。
- 默认作用域：**content + archive**；文件索引默认不排除（保留文件名搜索），可勾选“同时用于文件索引”。
- `.gitignore` 变更：USN 检测到 `.gitignore` 写入时，标记所属项目“全文/压缩包规则已变化”，提示重建；首版不做自动增量重扫，P2 再做。

### 2.4 性能

- 目录前缀用规范化字符串 `starts_with`，4.5M 条也只需毫秒级到秒级。
- Glob 用 `globset` 一次编译多模式；只在未命中前缀时执行。
- 正则默认只允许少量，编译一次；UI 提示正则比前缀/Glob 慢。
- GitIgnore：只对位于仓库根下的路径求值；按根路径二分/前缀定位，避免每条路径全表扫描。
- 内容构建的 `plan_range_from_store` 先做扩展名/大小预检，再执行排除匹配；扫描阶段即跳过，不进入抽取/OCR。

### 2.5 文件索引的落地方式

- 现有 `index.bin.exclude.json` 迁移为 `index.policy.json` 的 User DirPrefix 规则（三作用域）。
- 文件索引构建时：目录前缀在组装前过滤；Glob/正则/GitIgnore 量较大，建议在 `IndexBuilder` 增加一个 `PathFilter` 回调，按路径判定后跳过；若实现成本高，可先对已建条目 `mark_excluded_entries` 打墓碑，后续再优化。
- USN 增量：文件路径到达时用同一 `RuleSet` 判定；`.gitignore` 变化走 P2 的“规则变化→重建”提示。
- 全文/压缩包：构建时直接使用同一 `RuleSet`，不读取硬编码常量。

### 2.6 设置页规则编辑器

- 表格列：规则（路径/模式）、类型（目录/Glob/正则）、作用域（文件/全文/压缩包）、来源（默认/用户/Git）、启用。
- 添加规则对话框：类型、路径/模式、作用域、备注；“测试路径”输入框即时显示命中规则与作用域。
- 预设按钮：系统目录、开发缓存、AppData 仅全文、恢复默认。
- Git 忽略小节：开关、仅 Git 仓库开关、作用域、检测到的 `.gitignore` 列表（路径/规则数/修改时间）与“重新加载”。
- 保存时校验 Glob/正则；非法规则拒绝保存并提示。
- 导入/导出 `IndexPolicy` JSON（P3）。

## 3. 全文构建进度

- 显示 `扫描 x/y`、`抽取 a/b`、`失败 n`；进度条以扫描为主，抽取为第二行。
- 记录当前文件（截断显示，tooltip 完整路径）；OCR 开启时单独显示 OCR 阶段与计数，可取消。
- `PlanItem` 批次保持 10,000；当前 2.5.19 已实现 10K 粒度与规划后立即上报。
- 失败样本保留前 N 条，可在设置页展开。

## 4. 实施顺序

1. **P0 页面整合**：搜索页接管查询行为；索引页合并文件/全文/压缩包；服务页独立并删重复按钮/原始命令。纯 UI。
2. **P1 统一排除（前缀 + Glob + 正则）**：IndexPolicy、RuleSet、内容/压缩包接入；旧配置迁移；AppData 只排全文；规则表/预设/测试路径。
3. **P2 GitIgnore**：自动发现/解析、嵌套与 `!`、仅 Git 仓库、变更提示；`.gitignore` 作用域开关。
4. **P3 高级**：增量响应 `.gitignore`/规则变化、导入导出、按卷/类型规则。

## 5. 待确认

1. `.gitignore` 默认是否也用于**文件索引**？我建议默认只用于全文+压缩包，文件索引保留（与 AppData 的策略一致），需要时勾选。
2. 默认是否只认 Git 工作树里的 `.gitignore`（祖先有 `.git`）？我建议是，避免误读普通文本文件。
3. Glob 基准：用户规则默认相对卷根（`C:\`），也允许写绝对路径；测试框会显示实际匹配。是否接受？
