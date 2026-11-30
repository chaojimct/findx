# FindX 设置页整合与排除规则统一（讨论稿 v3）

日期：2026-11-30。范围：GUI 设置信息架构、文件 / 全文 / 压缩包索引的排除规则。

## 0. 已确认的决策

- 「服务」独立成页，不并入索引页。
- AppData / 应用缓存默认**只排除全文与 OCR**，保留文件索引（文件名仍可搜）。
- 排除规则支持 **目录前缀 + Glob + 正则**，并自动读取项目 `.gitignore`。
- `.gitignore` 默认**三个作用域都排除**（文件索引 / 全文 / 压缩包），可按仓库再配置。
- 相对路径规则默认**对所有卷生效**（每个卷根各算一次），同时允许绝对路径。
- 所有规则（包括默认规则）都可以修改、禁用、删除、重新添加；默认规则可一键恢复。

## 1. 目标信息架构

| 页签 | 内容 |
|---|---|
| 搜索 | 启用全文、默认模式、命中摘要、全文拼音、混合上限、结果条数 |
| 索引 | 扫描磁盘、排除规则、文件索引状态、全文索引状态/构建、压缩包、格式/OCR/限额、重建/压缩 |
| 服务 | 运行状态、启动/停止、随 Windows 启动、登录时启动 FindX、备份后重建/压缩、日志、高级命令行 |
| 文件浏览 / 预览 / 外观 / 快捷键 / 诊断 / 关于 | 保持 |

「索引」页：

1. **扫描范围与排除**：磁盘 chips、规则表、Git 忽略、预设、规则测试。
2. **文件索引**：条目数、健康、元数据回填、重建/压缩。
3. **全文索引**：启用、状态/进度、格式、单文件上限、OCR、拼音辅库、构建/取消/重建。
4. **压缩包条目**：开关、进度、重建。
5. 高级折叠。

「服务」页：状态卡、启动/停止、两个自启开关、维护（备份后重建/压缩）、日志、身份详情；原始命令行和“刷新/应用”类按钮收进高级或删除（自动轮询、保存即应用）。

## 2. 规则模型

```rust
enum RulePattern {
    DirPrefix { base: Base, path: String },
    Glob     { base: Base, pattern: String },
    Regex    { base: Base, pattern: String },
}

enum Base {
    Absolute,          // 按完整路径匹配
    AllVolumes,        // 相对路径；对每个卷根各匹配一次
    Volume(char),      // 指定卷根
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
    gitignore_scopes: Scopes,   // 默认三作用域全开
    content: ContentPolicy,     // 格式/大小/OCR，不属于排除
}
```

### 2.1 相对路径 / 绝对路径

- **绝对路径**：`C:\...`、`D:\...`、UNC `\\server\share\...`；只对该路径生效。
- **相对路径**：`Users\chaoj\AppData`、`**\node_modules\**`、`target\debug`；
  - 默认 `Base::AllVolumes`：对 `C:\`、`D:\`… 每个卷根各展开一次；
  - 也可以选择只作用于某个卷（`Base::Volume('D')`）；
  - 相对 DirPrefix 默认锚定卷根；想匹配任意层级请用 Glob（如 `**\target\debug`）。
- **Glob**：相对模式锚定卷根；`**` 显式表示任意层级；大小写不敏感。
- **Regex**：
  - 绝对模式匹配完整路径（`^[A-Z]:\\...`）；
  - 相对模式匹配“卷根之后的相对路径”（不含盘符），对每个卷各执行一次；
  - 默认大小写不敏感，UI 可勾选区分大小写。
- 所有路径统一：反斜杠、小写、去尾 `\`；目录规则匹配自身及子路径。

### 2.2 优先级

1. Auto 默认规则（可禁用、可编辑）。
2. User 规则。
3. GitIgnore 结果（Ignore / Whitelist）。

规则命中即按作用域排除。GitIgnore 的 `!` 只在 GitIgnore 内部反选，不能覆盖显式 Auto/User 排除；用户规则优先于 GitIgnore。

### 2.3 默认规则

- 系统目录（三作用域）：`\Windows`、`\Program Files`、`\Program Files (x86)`、`\ProgramData`、`\$Recycle.Bin`、`\System Volume Information`。
- 开发/应用缓存：
  - `\AppData\Local`、`\AppData\Roaming`、`\AppData\LocalLow`、`\.cargo`、`\.rustup`：**file_index=false，content=true，archive=true**（保留文件名搜索）。
  - `\node_modules`、`\.git`、`\__pycache__`、`\target\debug`、`\target\release`：建议三作用域全排除。
- 默认规则都是 `Base::AllVolumes`，可见、可改、可禁用；“恢复默认”重建 Auto 规则。

### 2.4 GitIgnore

- 从文件索引里发现 `.gitignore`；只对所在目录及子目录生效。
- 用 `ignore` crate 解析：`#`、`!`、`/`、`**`、目录规则、转义全支持。
- 嵌套：按目录深度从深到浅匹配，深优先；`!` 可反选浅层忽略。
- 仅对 Git 工作树（祖先有 `.git`）生效；可在 UI 关闭该限制。
- **默认作用域：文件索引 + 全文 + 压缩包全开**。
- 每个检测到的仓库可单独配置作用域或禁用；也允许“仅此仓库不参与”。
- `.gitignore` 变化：USN 检测到写入后标记“规则已变化，建议重建”；首版不自动增量重扫。
- 性能：只对仓库根下路径求值；根路径前缀二分/索引；先做扩展名/大小预检，再匹配。

### 2.5 文件索引落地

- 目录前缀可直接沿用 `mark_excluded_entries`；Glob/正则/GitIgnore 建议在 `IndexBuilder` 增加 `PathFilter`，组装时跳过。
- 若首版实现成本高，先对已建条目打墓碑，再做构建期过滤优化。
- USN 增量：每个路径用同一 `RuleSet` 判定；`.gitignore` 变化走重建提示。

### 2.6 规则编辑器

- 表格：规则、类型、基准（绝对/所有卷/指定卷）、作用域、来源、启用。
- 添加/编辑：目录 / Glob / 正则；选择基准；勾选文件/全文/压缩包；备注。
- 所有 Auto 规则可编辑：修改后转为 User（标记“已修改”），原 Auto 规则禁用；“恢复默认”还原。
- GitIgnore 小节：开关、仅 Git 仓库、默认作用域、检测到的仓库列表（路径/规则数/修改时间/作用域/禁用）。
- “测试路径”：输入绝对路径，显示命中规则、来源、作用域、最终是否排除。
- 保存时校验 Glob/正则；非法规则拒绝保存。
- 导入/导出 `IndexPolicy` JSON（P3）。

## 3. 全文构建进度

- 显示 `扫描 x/y`、`抽取 a/b`、`失败 n`；进度条以扫描为主，抽取第二行。
- 当前文件（截断显示，tooltip 完整路径）；OCR 开启时单独显示 OCR 阶段和计数，可取消。
- 批次 10,000；设置页完整、状态栏胶囊简短。

## 4. 实施顺序

1. **P0 页面整合**：搜索/索引/服务三页；服务页删重复按钮、原始命令折叠。
2. **P1 统一排除（前缀 + Glob + 正则）**：IndexPolicy、RuleSet、Base 展开、文件/全文/压缩包接入；旧配置迁移；AppData 只排全文；规则编辑器/测试/预设。
3. **P2 GitIgnore**：发现/解析/嵌套/`!`、默认三作用域、按仓库配置、变更提示。
4. **P3 高级**：增量响应、导入导出、按类型/大小规则。

## 5. 细节确认

1. 相对 Glob 锚定卷根，`**` 表示任意层级；相对 Regex 匹配卷根之后的路径。这个语义可以吗？
2. Auto 规则编辑后转为 User、原规则禁用；“恢复默认”还原。可以吗？
3. `.gitignore` 默认三作用域全开，但每个仓库可禁用/改作用域。可以吗？
