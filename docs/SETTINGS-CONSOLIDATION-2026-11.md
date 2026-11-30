# FindX 设置页整合与索引依赖（讨论稿 v5）

日期：2026-11-30。范围：GUI 设置信息架构、文件 / 全文 / 压缩包索引的排除规则与依赖关系。

## 0. 已确认的决策

- 「服务」独立成页。
- AppData / 应用缓存默认只排全文/OCR，保留文件索引。
- 规则类型：目录前缀 + Glob + 正则 + `.gitignore`。
- `.gitignore` 默认三作用域全开（文件/全文/压缩包）；支持**每仓库覆盖**，但收进二级弹层，不占主界面。
- 相对路径规则对所有卷生效，也允许绝对路径。
- 所有规则可修改、禁用、删除、添加；默认规则可恢复。
- `.gitignore` 变更走子树级增量，不做全量重建。
- **文件索引是主索引，全文/压缩包索引是派生索引**；派生索引记录文件索引 epoch，文件索引重建后派生索引标记过期。

## 1. 信息架构

| 页签 | 内容 |
|---|---|
| 搜索 | 启用全文、默认模式、命中摘要、全文拼音、混合上限、结果条数 |
| 索引 | 扫描磁盘、排除规则、文件索引、全文索引、压缩包、格式/OCR/限额、重建/压缩 |
| 服务 | 状态、启动/停止、随 Windows 启动、登录启动、备份后重建/压缩、日志、高级命令行 |
| 文件浏览 / 预览 / 外观 / 快捷键 / 诊断 / 关于 | 保持 |

「索引」页：扫描范围与排除 → 文件索引 → 全文索引 → 压缩包 → 高级（折叠）。
「服务」页：状态自动轮询、保存即应用；删除刷新/应用/自启重复按钮；原始命令收进高级。

## 2. 索引依赖与生命周期（回答“是否先建文件索引”）

**是，文件索引必须先行；但不需要等它完全“元数据 100% 完成”再建全文。**

```
文件索引（index.bin / v6）  ← 主索引，权威路径/FRN/大小/时间
      │
      ├── 全文索引（<index>.content）  ← 从文件索引的条目规划、抽取
      └── 压缩包条目（<index>.archive）← 从文件索引里筛出压缩包再读目录
```

规则：

1. **文件索引先加载**：服务启动后先加载 `index.bin`；全文/压缩包 `init` 在引擎挂载后执行。
2. **全文/压缩包不扫盘**：只从文件索引条目规划路径，再按需读文件内容/压缩包目录。
3. **不强制等元数据回填**：文件索引加载完即可开始全文；缺失 size/mtime 时由 `should_extract` 现场 stat，元数据回填可并行。
4. **epoch 依赖**：
   - 文件索引每次全量重建/单卷 `rebuild_volume` 生成新的 `index_epoch`（UUID/代数）；
   - 全文/压缩包索引的 meta 记录 `file_epoch`；
   - 启动时 epoch 不一致 → 状态 `stale`，文案“文件索引已重建，请重建全文/压缩包索引”，全文入口隐藏、底部状态胶囊提示重建；
   - 若功能已启用，可后台自动排队重建（或用户点一下），但不静默使用旧索引。
5. **USN 增量不 bump epoch**：文件增删改由现有增量链路同步；全文/压缩包跟随。
6. **`.gitignore`/规则变更不走全量**：只做 root 子树增量（见 §4）。
7. **并发**：文件索引加载/回填期间可以建全文；全文重建不阻塞文件搜索；压缩包同理。

## 3. 规则模型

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

struct GitIgnoreOverride {
    root: String,          // 仓库根（.gitignore 所在目录）
    enabled: bool,         // 覆盖全局开关
    scopes: Scopes,        // 覆盖全局作用域
}

struct IndexPolicy {
    drives: Vec<char>,
    rules: Vec<ExcludeRule>,
    use_gitignore: bool,
    gitignore_scopes: Scopes, // 全局默认：三作用域全开
    gitignore_overrides: Vec<GitIgnoreOverride>,
    content: ContentPolicy,
}
```

### 3.1 相对 / 绝对

- 绝对：`C:\...`、UNC，只对该路径生效。
- 相对：`Users\chaoj\AppData`、`**\node_modules\**`、`target\debug`；
  - 默认每个卷根各展开一次；
  - 可选择只作用于某个卷。
- 相对 DirPrefix 锚定卷根；任意层级用 Glob 的 `**`。
- 相对 Glob 锚定卷根；相对 Regex 匹配卷根之后路径；绝对 Regex 匹配完整路径；默认大小写不敏感。
- 统一反斜杠、小写、去尾 `\`；目录规则匹配自身及子路径。

### 3.2 优先级

Auto 默认 → User → GitIgnore。命中即按作用域排除；GitIgnore 的 `!` 不反选 Auto/User 显式规则。

### 3.3 默认规则

- 系统目录（三作用域）：Windows、Program Files、Program Files (x86)、ProgramData、$Recycle.Bin、System Volume Information。
- AppData\Local / Roaming / LocalLow、.cargo、.rustup：file_index=false，content=true，archive=true。
- node_modules、.git、__pycache__、target\debug、target\release：三作用域全排。
- 全部相对规则（所有卷），可改、可禁用；“恢复默认”重置。

## 4. GitIgnore（全局 + 二级每仓库覆盖）

### 4.1 主界面

- 一个全局开关「使用项目 .gitignore」；
- 三个作用域复选框（文件/全文/压缩包），默认全开；
- 一行摘要：“已发现 N 个仓库 / M 条规则”，右侧「管理项目规则…」按钮；
- 不直接铺开每仓库配置。

### 4.2 二级弹层（按需打开）

- 列表：仓库根、`.gitignore` 数量、规则数、修改时间、当前状态（跟随全局 / 已覆盖）；
- 每行可：
  - 启用/禁用该仓库的 .gitignore；
  - 三个作用域复选框（默认跟随全局）；
  - “恢复跟随全局”；
- 只保存有改动的覆盖项（`GitIgnoreOverride`），未改动的仓库不落配置；
- 仓库 `.gitignore` 删除/仓库移除时清理覆盖项；
- 弹层只读展示规则数，不逐条编辑（需要精细控制用 User 规则）。

### 4.3 解析与语义

- `ignore` crate：`#`、`!`、`/`、`**`、目录规则、转义；嵌套按深度从深到浅，深优先。
- 只认 Git 工作树（祖先有 `.git`），可在全局关闭该限制。
- 默认三作用域全开。

### 4.4 `.gitignore` 变更：root 子树增量

触发：USN 写入/新增/删除/重命名，去抖 ~1s。

1. `root` = `.gitignore` 所在目录，只处理 root 子树。
2. 旧 matcher vs 新 matcher 求值 root 子树，得到 newly_excluded / newly_included。
3. 文件索引：新排除打 deleted；新放行复活墓碑；物理过滤过的条目对 root 子树局部枚举补回。
4. 全文索引：新排除删除 root 子树文档；新放行只对 root 做 `ContentBuild { scope: root }`；构建中进 stash。
5. 压缩包：只删/重建 root 子树下的压缩包条目。
6. `.gitignore` 在卷根或子树 > 20 万条：提示“规则已变化，建议重建”，不强行全量。

## 5. 规则编辑器（主界面）

- 表格：规则、类型、基准（绝对/所有卷/指定卷）、作用域、来源、启用。
- 所有 Auto 规则可编辑：修改转 User、原 Auto 禁用；“恢复默认”还原。
- 添加目录/Glob/正则；选择基准与作用域；“测试路径”显示命中规则、来源、作用域、最终结果。
- 校验 Glob/正则；非法拒绝保存；导入导出 P3。

## 6. 全文构建进度

- `扫描 x/y`、`抽取 a/b`、`失败 n`；进度条以扫描为主，抽取第二行。
- 当前文件（截断 + tooltip 全路径）；OCR 阶段单独显示，可取消。
- 批次 10,000；设置页完整、状态栏胶囊简短。

## 7. 实施顺序

1. **P0**：搜索/索引/服务三页；服务页清理。
2. **P1**：RuleSet（前缀/Glob/正则）+ Base 展开 + 三索引接入 + 旧配置迁移 + 规则编辑器/测试。
3. **P1.5**：文件索引 epoch 与派生索引 stale 检测（全文/压缩包 meta 记录 file_epoch；重建后标记过期/后台重建）。
4. **P2**：GitIgnore 全局 + 二级每仓库覆盖 + root 子树增量。
5. **P3**：导入导出、按类型/大小规则、增量性能优化。

## 8. 待确认

1. 相对 Glob 锚定卷根、`**` 任意层级；相对 Regex 匹配卷根之后路径——可以吗？
2. Auto 规则编辑后转 User 并禁用原规则，“恢复默认”还原——可以吗？
3. 文件索引 epoch 变化时，全文/压缩包标记 stale 并按需后台重建（不静默用旧索引）——可以吗？
