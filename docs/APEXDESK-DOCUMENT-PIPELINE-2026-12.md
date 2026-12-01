# ApexDesk 文档处理架构研究：FindX 可借鉴的设计

- 日期：2026-12-01
- 对象：<https://github.com/apexdesk/apexdesk>（workspace 版本 `1.2.1`；`main` 提交 `fbaf105`，2026-11-18；2026-10 创建，截至当日 141 stars）
- 方法：浅克隆到 `target/t221-apexdesk`，阅读 `crates/apex-io`、`crates/apex-doc`、`crates/apex-app`、`crates/apex-query`、`crates/apex-db` 等；未运行其程序。
- 许可：PolyForm Strict 1.0.0，**不是开源许可**。允许阅读、构建和出于非商业目的使用，但不允许分发、修改或在其上构建新作品。本文只提炼设计思想，不复制代码。

---

## 0. 结论摘要

ApexDesk 是“轻量办公套件”，不是搜索器。它没有跨文件全文索引、没有 OCR、没有文档库检索；这些不是它的缺陷，而是产品定位不同。它真正值得 FindX 看的是**单文件读取层**：

1. **格式识别不只看扩展名**：扩展名 + 内容嗅探，内容优先，能处理“`.doc` 实际是 docx”“`.docm` 实际是 Word 97”这类真实脏文件。
2. **按“文件 / 包 / 操作”三层设资源预算**，且嵌套包共享预算；超限的结果是“截断/明确错误”，不是 OOM 或卡死。
3. **字节级 facts**：不完整解析就能得到“是否含宏、外链、签名、密码、旧格式”，用于安全清单和隐藏内容报告。
4. **抽取完整性信号**：不仅区分“成功/失败”，还检测“解析成功但看到的文本 ≠ 别的程序显示的文本”（`altChunk`、外来命名空间、ODF 计算字段等）。
5. **编码检测覆盖 UTF-16 与旧代码页**，这正是 FindX 当前的一个真实漏索引点。
6. **PPT/PPTX 版式预览**：模型 → 继承 → 绘制三层分离；FindX 已有 `pptx_blocks` 文字大纲，补的是绝对定位的形状/图片/文本，不是从零做预览。
7. **Word/PPT 内嵌图片与 OCR**：图片在文档包里，但预览不画、索引不 OCR；接上 `rdocx`/`rwml` 的图片 API 和现有 OCR 引擎即可，不需要新引擎。

FindX 在跨文件索引、增量、策略、OCR、归档目录、状态治理上明显领先，**不需要**换成 ApexDesk 的解析器或文档模型。值得借的是六类：编码与格式覆盖、facts、完整性信号、预算/错误分类、**PPT 版式渲染**、**内嵌图片渲染/OCR**。

### 0.1 可借鉴总表

| 类别 | 借鉴点 | 优先级 | 成本 | 落点 |
|---|---|---|---|---|
| 正确性 | UTF-16/BOM/旧代码页解码 | P0 | < 1 天 | `extract.rs` |
| 覆盖 | 格式别名 `docm/xlsm/pptm` + `ods/xlsb` | P0 | < 1 天 | `extract.rs` |
| 安全 | content 解压聚合预算 | P0 | 0.5–1 天 | `office.rs` |
| 诊断 | 错误分类（加密/IRM/扫描/超限/损坏） | P1 | 1–2 天 | `error.rs` / status |
| 体验 | Office 锁文件 `~$` 排除 | P1 | 0.5 天 | `build.rs` 规划 |
| 差异化 | 字节级 facts（宏/外链/签名/加密） | P1 | 2–4 天 | `facts.rs` + schema |
| 可信度 | `partial/truncated` 完整性信号 | P1 | 2–3 天 | `extract` / index |
| 搜索 | 文档属性 title/author/company | P1 | 1–2 天 | schema v5 |
| 合规 | 隐藏内容 flags（批注/修订/隐藏文本/嵌入） | P1 | 1–2 天 | 抽取器 |
| 预览 | **PPT/PPTX 版式层（扩展现有 `pptx_blocks`）** | P1（可并行） | 3–5 天起 | `pptx_blocks` / `rich_view` |
| 预览 | **Word 内嵌图片渲染（docx/doc）** | P1（可并行） | 2–3 天 | `docx_blocks` / `rich_view` |
| 搜索 | **Office 内嵌图片 OCR（docx/pptx/xlsx）** | P1（可并行） | 3–5 天 | `office.rs` / `ocr.rs` |
| 覆盖 | ODF 文本 `odt/odp` | P2 | 1 天 | `extract` / `office` |
| 兜底 | 内容嗅探重试（失败/错扩展名） | P2 | 1–2 天 | `extract` |
| 结构化 | PDF 表格抽取 | P2 | 按需 | `pdf` / query |
| 质量 | 抽取器 fuzz 语料与失败分类 | P2 | 按需 | tests |

### 0.2 建议波次：两条线并行

索引线和预览线改的文件基本不重叠（`findx2-content` / `findx2-gui-native`），可以并行：

| 时间 | Track A：索引/内容 | Track B：预览 |
|---|---|---|
| 第 1 周 | 编码、格式别名、解压预算、错误分类、`~$` 排除 | PPT P0：尺寸/页序/主题/母版/版式/背景/装饰/占位符 frame |
| 第 2 周 | facts、`partial`、文档属性、隐藏内容 flags（合并一次 schema v5） | PPT P1：形状/填充/描边、图片/裁剪、文本样式/自动缩小、组合；Word 内嵌图片 |
| 第 3 周 | Office 内嵌图片 OCR（docx/pptx/xlsx），复用现有 OCR 引擎 | Word 图片缓存/裁剪/浮动图降级；PPT 表格 |
| 第 4 周 | ODF、内容嗅探、PDF 表格、fuzz（按需） | PPT 备注/缩略图条/命中定位 |

如果只有一个人做，先做 Track A 的 P0 正确性（编码/覆盖/预算/错误），再做 PPT P0；PPT P0 的成本是 3–5 天，骨架一旦立住，后面只是加对象类型。

PPT 版式不是替代前面那些；它和 facts、partial 一样，都是“把已有数据用得更充分”。

---

## 1. ApexDesk 是什么

### 1.1 基本事实

| 项 | 值 |
|---|---|
| 语言 | Rust 2024，workspace 17 个 crate |
| 版本 | `1.2.1` |
| 发布形态 | 单原生可执行文件，无运行时依赖；Windows/Linux/Android |
| 仓库体积 | 约 8.5 MB（浅克隆后约 1900 个文件） |
| 许可证 | PolyForm Strict 1.0.0（源码可见，非开源） |
| 关键构建选项 | `lto="fat"`、`codegen-units=1`、`panic="unwind"`（为了 `catch_unwind` 接住毒文件） |

### 1.2 模块划分

| crate | 职责 | 对 FindX 的相关性 |
|---|---|---|
| `apex-io` | 所有格式的读写、格式嗅探、ZIP/PDF 解析、编码、隐藏内容检查、安全路径 | **最高** |
| `apex-doc` | 文档内存模型（段落/run/样式/批注/修订/页眉/脚注） | 中：文本完整性参考 |
| `apex-sheet` / `apex-slides` | 表格/演示模型 | 中/高：`apex-slides` 是 PPT 版式预览的主要参考 |
| `apex-pdf` | 自研 PDF 1.7 **写入**器（导出/打印） | 低：FindX 不需要写 PDF |
| `apex-query` | Get Data：从文件/文件夹/网页/数据库读表，M 语言步骤 | 中：PDF 表格抽取参考 |
| `apex-db` | Access/dBase/SQLite 读取 | 低 |
| `apex-app` | GUI、CLI、锁文件、策略、检查器 | 中：CLI/facts/锁文件 |
| `apex-fs` | 桌面 `std::fs` / 浏览器内存文件系统 | 低 |

### 1.3 格式覆盖

- 读写：`.xlsx/.ods/.fods/.csv/.tsv`、`.docx/.odt/.fodt/.rtf/.md/.txt`、`.pptx/.odp`、PDF（读 + 写/导出）。
- 只读：`.xls`（Excel 5.0–2003）、`.xlsb`、`.doc`（Word 97–2003）、`.ppt`、`.mdb/.accdb/.dbf`、`.eml/.msg`。
- 旧格式：Lotus/Works/StarOffice 等可识别并提示转换。
- PDF：读成可编辑文档、逐页渲染、表格抽取；扫描件明确报“需要 OCR”，不伪造空文本。

### 1.4 与 FindX 的定位差异

ApexDesk 一次打开一个文件，追求“读得全、写得像”；FindX 扫描百万文件，追求“索引快、增量准、资源可控”。因此：

- ApexDesk 可以把整个文件读进内存、建完整编辑模型；FindX 不能。
- ApexDesk 的自研 ZIP/PDF/Office 解析器是它的核心资产；FindX 用成熟 crate + worker 更合理。
- ApexDesk 的“隐藏内容检查”“字节级 facts”“完整性检测”是**与规模无关**的设计，可以迁移。
- ApexDesk 没有跨文件检索；`apex-query` 的“文件夹源”只是把文件夹里的表格读成一张表，`library.rs` 只是扫描共享图片目录，二者都不是搜索索引。

---

## 2. 文档处理流水线

### 2.1 格式识别：扩展名 + 内容嗅探

入口在 `crates/apex-io/src/lib.rs`：

1. `Format::from_path` 按扩展名给出候选。
2. `sniff(&data)` 按内容再给一个候选。
3. 合并规则（大意）：
   - 富格式之间，内容优先（zip 包 / 旧扩展名）。
   - 不可保存的格式（只读）以内容为准。
   - `.docm` 实际上是 Word 97 `.doc` 时，按内容打开。
4. `sniff` 的具体信号：
   - OLE 魔数 `D0 CF 11 E0 A1 B1 1A E1` + 流名：`/WordDocument`、`/Workbook`、`/Book`、`/PowerPoint Document`、`/__properties_version1.0`。
   - ZIP 包内：`xl/workbook.xml`、`xl/workbook.bin`、`word/document.xml`、`ppt/presentation.xml`、`mimetype`。
   - `{\rtf`、前 1 KB 的 `%PDF-`、flat ODF 的 `office:mimetype`。

**可借鉴点**

FindX 目前主要在规划阶段按扩展名白名单过滤（`file_name_supported` / `should_extract`），热路径无 syscall，这是对的。已经有局部嗅探：`.xls` 打开失败时检查 ZIP 魔数并按 Xlsx 重试（`office.rs`）。可以把这个思路扩展成**有边界的兜底**：

- 只对“支持扩展名但解析失败”和“文本类扩展名但内容明显是二进制/富格式”做一次 4 KB 嗅探；
- 不在全量规划热循环里读文件；
- 嗅探结果只用于“换一个抽取器重试”，不改变文件索引的权威性。

这样能覆盖：`.doc` 实为 docx、`.xlsx` 实为 xls、`.txt` 实为 RTF/PDF、`.dat` 实为 OOXML（仅当策略允许未知扩展名时）。成本只发生在失败路径。

### 2.2 读取与统一模型

`apex_io::open_with` 返回：

```rust
pub enum Loaded {
    Sheet(Box<Workbook>),
    Doc(Box<Document>),
    Slides(Box<apex_slides::Deck>),
}
```

所有格式最终落到三种模型之一，再统一交给 UI/CLI。关键边界：

- `open()` 外面包 `catch_unwind`：任何 reader 在损坏文件上 panic，只让“打开这个文件”失败，不拖垮程序。
- `pdf::read` 内部再包一层 `catch_unwind`，因为 PDF 解析最容易 panic。
- release profile 显式 `panic="unwind"`，否则 `catch_unwind` 失效。
- 错误分类不是让调用方匹配任意消息，而是稳定的消息常量 + 判定函数（内部仍是字符串比较，但语义集中）：

```rust
pub fn needs_password(&self) -> bool
pub fn wrong_password(&self) -> bool
pub fn rights_managed(&self) -> bool   // Azure RMS / IRM
pub fn pdf_scanned(&self) -> bool      // 无文本层，需要 OCR
```

**可借鉴点**

FindX 已经有 PDF worker 进程池、IFilter worker、构建线程 `catch_unwind`，隔离层级比 ApexDesk 更彻底。缺口在于：

- `.docx/.xlsx/.pptx` 的进程内抽取（`office.rs`）没有 per-file `catch_unwind`；
- 一个毒文件 panic 会带走一个 rayon worker 或让整批失败；
- 错误只有 `Error::Extract(path, String)`，没有原因码。

建议：在 `extract_text` 的 per-file 边界加 `catch_unwind`，把 panic 转成 `Error::Extract(..., "extractor panic")`，并计入 `failed`；不需要改架构。

### 2.3 资源预算：三层，且嵌套共享

ApexDesk 的预算设计比“单文件大小上限”细得多。

#### ZIP（`crates/apex-io/src/zip.rs`）

| 常量 | 值 | 含义 |
|---|---|---|
| `PART_CAP` | 1 GiB | 单个 part 整读最多解压到多少 |
| `PIECES_CAP` | 4 GiB | 单个 part 分片读最多解压到多少（32 位地址空间上限） |
| `PACKAGE_BUDGET` | 3 GiB | 一个包所有整读 part 的合计上限 |
| `count` 上限 | `data.len() / 46` | 伪造的 entry 数量不能超过物理可能 |

关键设计：

- 预算用 `AtomicUsize`，每次读取前 `saturating_sub`，不信任 header 里的 `size`。
- **嵌套包共享外层预算**：`thread_local` 保存当前包的 `Weak<AtomicUsize>`；文档里再打开一个工作簿时，内层用外层的预算，防止“小包套小包”把总量绕过。
- 支持 Zip64；EOCD 从尾部回扫 64 KB。

#### PDF（`crates/apex-io/src/pdf/mod.rs` + `content.rs`）

| 常量 | 值 | 含义 |
|---|---|---|
| `PIXEL_BUDGET` | 200,000,000 | 每文件解码图片像素总数 |
| `CHAR_BUDGET` | 20,000,000 | 每文件文本字符总数 |
| `CONTENT_BUDGET` | 2 GiB | 每文件解码页面内容字节数 |
| `MAX_OPS` | 4,000,000 | 页面内容操作符上限 |
| `MAX_SHAPES` | 200,000 | 页面图形上限 |

`text_pages()` 把 `pixels` 设为 0：**只取文本，不解码图片**。索引场景应使用这个模式，而不是完整渲染模式。

#### 文档模型（`crates/apex-doc/src/lib.rs`）

| 常量 | 值 | 含义 |
|---|---|---|
| `MAX_PARAGRAPHS` | 500,000 | 单文档保留段落上限；约 650 B/段 |
| `truncated` | bool | 是否因上限丢弃了尾部 |
| docx `MAX_OPEN` | 64 | 同时展开的 `w:sdt` 深度 |
| docx `MAX_REL_TARGET` | 8192 | 关系目标长度上限 |

**可借鉴点**

FindX 的上限是“按文件类型 + 单 part”：

| 位置 | 上限 |
|---|---|
| `extract.rs` 纯文本 | 64 MiB |
| `extract.rs` 富格式 | 512 MiB |
| `office.rs` 单个 XML part | 256 MiB |
| `archive` 单包 / 总量 / 条目数 / 单条目 | 512 MiB / 2 GiB / 100k / 64 MiB |

缺口：

1. `office.rs` 只检查 `entry.size()`（中央目录声明的值），然后 `read_to_string`，没有按**实际解压字节**计数。声明值可以撒谎，且多个 part 可以累加。
2. content 路径没有“整包解压总量”预算；archive 路径有，但 archive 不解析 Office XML。

建议（P1，安全加固；伪代码）：

```rust
// 每次读取 part 时按实际字节扣预算，不信任 header
let mut limited = entry.take(part_budget.min(PACKAGE_BUDGET) + 1);
let mut xml = String::new();
limited.read_to_string(&mut xml)?;
if xml.len() as u64 > part_budget {
    return Err(Error::Extract(path, "part 超过解压上限".into()));
}
package_budget = package_budget.saturating_sub(xml.len() as u64);
if package_budget == 0 {
    return Err(Error::Extract(path, "整包解压超过上限".into()));
}
```

预算值不必照抄 1/3/4 GiB；FindX 的内容构建是后台服务，建议单 part 256 MiB、整包 1–2 GiB，并计入 `BuildStats` 的 `skipped/too_large`。

### 2.4 文本与版面抽取

ApexDesk 的 PDF 读取不是“提字符串”，而是先还原页面：

```rust
pub struct Char {
    pub ch: char,
    pub x: f32, pub y: f32,   // 基线左端
    pub w: f32,               // 前进宽度
    pub size: f32,
    pub font: u16,
    pub color: u32,
    pub upright: bool,
    pub hidden: bool,         // 扫描件的不可见 OCR 文本层
}
```

然后：

- `Seg`：同一基线上的一段字符；
- `Line`：同一基线上的多个 seg，按 x 排序；
- 表格：先找规则网格（`re` 画的线），再找“对齐的文本列”；
- 阅读顺序：递归 X-Y cut，列保持在一起；
- 表格输出 `PdfTable { page, rows }`，可直接变成 `apex-query` 的 `DataTable`。

**可借鉴点**

FindX 已经有更好的 PDF 引擎选择：`pdfium` worker（`pdf_boxes`/`pdf_pool`）+ `pdf-extract` 兜底 + OCR。**不要替换**。可借的是三个“语义”：

1. **扫描件不要静默成功**：FindX 当前对空文本返回 `Extract("pdf 无文本层（扫描版 → M2 OCR）")`，这是对的；建议再细分为 `needs_ocr` 原因码，并在状态页单独计数。
2. **区分“原生文本”和“不可见 OCR 层”**：ApexDesk 的 `Char.hidden` 保留了来源。FindX 若做 snippet/高亮，应知道这段文本来自图片文字层，避免把“图片里的隐藏文字”和“正文”混为一谈。
3. **文本模式与渲染模式分离**：索引只取文本（`text_pages`，pixels=0），预览才渲染。FindX 的 pdfium worker 已经按需渲染；建议明确“索引请求不触发图片解码”的契约，避免索引阶段被大图拖慢。

### 2.5 抽取完整性：`fidelity`

`crates/apex-io/src/fidelity.rs` 的目的不是“提取文本”，而是判断：

> 这个文件里是否有别的程序会显示、但本程序没有按同样方式读到的东西？

它检测：

- `w:altChunk`（嵌入的 HTML/RTF 块）；
- 非 WordprocessingML 命名空间里的文本元素；
- ODF 的计算字段、隐藏文本/隐藏段落、数据库显示字段；
- 嵌入对象、替代内容。

它的语义是：如果为真，签名/分享就不应声称“我看到的就是全部”（签名者不能为没看到的内容背书）。

**可借鉴点（被低估）**

FindX 的 `failed` 只覆盖“抽取失败”，不覆盖“抽取成功但漏了内容”。这会造成用户搜不到、但状态显示绿色。建议增加 `partial` 标志与原因：

| 原因 | 检测方式 | 影响 |
|---|---|---|
| `alt_chunk` | docx part 含 `w:altChunk` | 嵌入内容未索引 |
| `embedded_object` | `word/embeddings/*`、`xl/embeddings/*` | 嵌入文档未索引 |
| `text_box_or_shape` | `w:txbxContent`、`a:t` 在 drawing 中 | 可能已索引，视实现 |
| `pdf_no_text` | 文本为空 | 需要 OCR |
| `truncated_chars` | 命中文本字符上限（需新增） | 尾部未索引 |
| `truncated_paragraphs` | 命中段落上限（需新增） | 尾部未索引 |
| `unsupported_part` | 未知 XML part 含文本 | 未索引 |

存储上只需一个 keyword 字段 + 一个 `partial: bool`，UI 在结果行显示“内容可能不完整”，设置页显示计数。这比“再做一个索引”便宜得多，但能显著降低“搜不到”的信任损失。

### 2.6 字节级 facts：`probe`

`crates/apex-io/src/probe.rs` 是全仓库对 FindX 最有启发的一个文件。

```rust
pub struct Facts {
    pub old_format: bool,     // 旧二进制格式，建议转换
    pub macros: bool,         // VBA / ODF Basic
    pub external_links: usize,// 外部工作簿/链接对象/图片/模板
    pub signatures: usize,    // 数字签名数量
    pub password: bool,       // 加密（其他事实未知）
}
```

成本极低：

- 只看 magic、ZIP 中央目录、CFB 目录、PDF 尾部 64 KB 的 `/Encrypt`；
- 签名计数会扫全文（PDF 的 `/ByteRange`）；FindX 若不想二次读大文件，可只对 OOXML 精确计数，PDF 用头/尾近似或标记“未检测”；
- 不解压正文，不建完整模型；
- 宏：`vbaProject.bin`、ODF `basic/*.xml`（排除 `script-lc.xml`/`dialog-lc.xml`）、OLE `_VBA_PROJECT_CUR`/`Macros`；
- 外链：`.rels` 里 `TargetMode="External"` 且非 hyperlink；ODF `table-source`/`section-source`/`dde-source`、外部 `xlink:href`；OLE `LinkInfo`；
- 签名：`_xmlsignatures/sig*.xml`、`META-INF/documentsignatures.xml`、PDF `/ByteRange` 计数、OLE 签名流；
- 密码：OLE `EncryptionInfo` + `EncryptedPackage`，PDF 尾部 `/Encrypt`。

`probe::facts` 的 `signatures` 被 `apexdesk inspect FILE --json` 使用；整套 facts 被 Empresa 的 `inventory` 使用。注意：`inventory` 的实现不在公开仓库（`cli/inventory_free.rs` 只是 stub），但 `probe.rs` 是公开的，机制可以完整阅读。

**可借鉴点（最高价值的功能性借鉴）**

FindX 是搜索工具，用户天然会问：

- “哪些文档带宏？”
- “哪些文档引用了外部文件？”
- “哪些文档有数字签名？”
- “哪些文档加密了，所以搜不到内容？”
- “哪些是老格式，建议转换？”

这些都不需要全文解析，只需要 facts。建议：

1. 在内容抽取时顺手产出 facts（ZIP 目录/rels 已经打开；PDF 尾部已经读过），写入内容索引的新字段。
2. 查询语法：`has:macros`、`has:external_links`、`signed:true`、`encrypted:true`、`old_format:true`。
3. 结果行徽标 + 设置页/诊断页分类计数。
4. `encrypted` 作为终态：不要每轮重建都重试；在状态页显示“加密，未索引 N 个”。
5. `old_format` 可作为“建议转换”提示，但不自动转换。

成本注意：

- facts 需要读文件头/尾 + ZIP 目录；对 16 万文档全量做一次有成本。
- 建议只在**内容抽取已经打开文件时**计算；不要在全量文件索引扫描里增加 IO。
- 对 `.doc/.xls` 这类 OLE 旧格式，如果不想引入 `cfb` 依赖，可以先只覆盖 OOXML + PDF；宏启用的 `.docm/.xlsm/.pptm` 已覆盖绝大多数场景。

### 2.7 隐藏内容检查：`inspect`

`crates/apex-io/src/inspect.rs` + `crates/apex-app/src/cli/inspect.rs` 把“文件里有什么不该被忽略的东西”做成结构化报告：

```rust
pub enum Hidden {
    Macros, ExternalLinks, HiddenSheets, HiddenRows, HiddenCols, HiddenNames,
    Comments, Revisions, Properties, SensitivityLabel, CustomXml, Embedded,
    HiddenText, Headers, Signatures, BookNotes,
}
```

`inspect --json` 输出 `{ file, found: [{ kind, count, items }] }`，`--remove` 逐类清除（一次 undo）。

**可借鉴点**

FindX 不需要“清除”，但需要“分类”：

- 抽取时读到 `word/comments.xml`、`word/footnotes.xml`、`word/header*.xml`、`xl/comments*.xml`、`ppt/notesSlides/*`，顺手置位；
- 读到 `w:vanish`（隐藏文本）、`w:ins/w:del`（修订）、`w:altChunk`、`word/embeddings/*`，置位；
- 存成 keyword 字段，支持 `has:comments`、`has:revisions`、`has:hidden_text`、`has:embedded`。

这几乎是零额外解析，却能直接支撑隐私/合规筛选。ApexDesk 的 `Hidden` 枚举可以作为字段命名的参考，但不必照抄全部类别。

### 2.8 编码检测

`crates/apex-io/src/encoding.rs` 覆盖：

- UTF-8 / UTF-8 BOM
- UTF-16 LE / BE（BOM）
- Windows-1252、CP850、ISO-8859-1、ISO-8859-15
- 无 BOM 的 UTF-16：用前 4 KB 的 NUL 奇偶比例判断
- 最后按字符合理性/上下文打分，在旧代码页里选一个

**FindX 的真实缺陷**

`crates/findx2-content/src/extract.rs` 当前是：

```rust
fn decode_best_effort(raw: &[u8]) -> (String, &'static str) {
    if let Ok(s) = std::str::from_utf8(raw) {
        return (s.to_owned(), "utf-8");
    }
    let (cow, _, had_errors) = encoding_rs::GB18030.decode(raw);
    if !had_errors {
        return (cow.into_owned(), "gb18030");
    }
    (String::from_utf8_lossy(raw).into_owned(), "lossy")
}
```

问题：

- **UTF-16LE 无 BOM** 的 ASCII 文本（`h\0e\0l\0l\0o\0`）是合法 UTF-8，会走第一分支，得到带 NUL 的字符串；分词器要么切出单字符 token，要么产生垃圾。
- **UTF-16LE/BE 有 BOM** 时，`0xFF/0xFE` 不是合法 UTF-8，会掉到 GB18030；多半解码失败，最后 lossy，正文变成替换字符。
- Windows 记事本“Unicode”、PowerShell 5.1 的 `>` 重定向、部分财务/导出工具都会产生 UTF-16LE BOM 文件；`.txt/.log/.csv` 都在白名单里。
- 这属于“文件在索引里，但全文搜不到”，比“抽取失败”更隐蔽。

建议（P0，最小改动）：

```rust
fn decode_best_effort(raw: &[u8]) -> (String, &'static str) {
    if let Some(rest) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return (String::from_utf8_lossy(rest).into_owned(), "utf-8-bom");
    }
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        return (decode_utf16(rest, true), "utf-16le");
    }
    if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        return (decode_utf16(rest, false), "utf-16be");
    }
    if let Some(le) = sniff_utf16_without_bom(raw) {
        return (decode_utf16(raw, le), if le { "utf-16le" } else { "utf-16be" });
    }
    if let Ok(s) = std::str::from_utf8(raw) {
        return (s.to_owned(), "utf-8");
    }
    let (cow, _, had_errors) = encoding_rs::GB18030.decode(raw);
    if !had_errors {
        return (cow.into_owned(), "gb18030");
    }
    (String::from_utf8_lossy(raw).into_owned(), "lossy")
}

fn sniff_utf16_without_bom(raw: &[u8]) -> Option<bool> {
    let head = &raw[..raw.len().min(4096) & !1];
    if head.len() < 4 { return None; }
    let pairs = head.len() / 2;
    let odd = head.chunks_exact(2).filter(|c| c[1] == 0 && c[0] != 0).count();
    let even = head.chunks_exact(2).filter(|c| c[0] == 0 && c[1] != 0).count();
    if odd * 10 >= pairs * 3 && even * 10 < pairs { return Some(true); }
    if even * 10 >= pairs * 3 && odd * 10 < pairs { return Some(false); }
    None
}
```

注意：

- CJK 的 UTF-16 文本没有大量零高字节，NUL 启发式不会触发；但这类文件通常带 BOM，BOM 分支已覆盖。
- `decode_utf16` 建议用 `encoding_rs::UTF_16LE/BE` 或 `String::from_utf16_lossy`，不要手写。
- 单测至少覆盖：UTF-8、UTF-8 BOM、UTF-16LE/BE BOM、UTF-16LE/BE 无 BOM（ASCII）、GBK、纯 ASCII、截断的奇数长度。

### 2.9 附件与嵌入对象安全

`crates/apex-io/src/safe_path.rs`：

- `safe_file_name`：只取最后一段、替换控制字符和 `/\:*?"<>|`、去掉前后点和空格、处理 Windows 保留设备名（`CON/PRN/AUX/NUL/COM1...`）、空名回退。
- `join_safe`：保证结果始终是目标目录下的一个文件。
- `private_temp_dir`：`<temp>/<prefix>-<pid>-<random>/<id>`，Unix `0700`，检查目录属主，不跟随别人的符号链接。
- `mark_untrusted`：Windows 写 `Zone.Identifier`（Zone 3），macOS 写 quarantine，Linux 写 `user.xdg.origin.url`。

**可借鉴点**

FindX 现在不把压缩包条目落盘（archive 只存条目名），所以暂时用不上。但如果未来做“压缩包内文档预览/抽取”，必须用同样的三件事：安全文件名、私有临时目录、MOTW。现在只需在设计上预留，不要提前实现。

### 2.10 文件锁互操作

`crates/apex-app/src/lockfile.rs`：

- 识别/写入 LibreOffice `.~lock.NAME#` 和 Office `~$NAME`；
- 用 URL 里的 `#pid=` 判断锁是否僵死（进程还在不在）；
- 支持长文件名的 Office 变体（Word 去掉前 1–2 个字母）。

**可借鉴点**

FindX 当前没有显式的 `~$`/`.~lock.` 排除逻辑（代码里搜不到）。这会带来两个小问题：

- `~$report.docx` 是 Office 的锁文件，扩展名仍是 `.docx`；内容规划只跳过目录/已删除（`plan_range_from_store`），它仍会进入白名单；
- 它不是 ZIP，`extract_docx` 必然失败，于是每轮构建都多一个 `failed`，还可能出现在结果列表里。

建议（P2，很小）：

- 在内容规划阶段跳过 `~$*`（以及 `.~lock.*#`），不计入 `failed`；
- 文件索引是否保留这些条目由产品决定，至少不要把它们当普通文档展示；
- 更进一步的价值是：读锁文件 + 检查 pid，在结果里显示“正在 Word 中打开”。这属于体验增强，不是核心。

### 2.11 文档内查找

`crates/apex-doc/src/find.rs` 支持：

- 普通/整词/大小写；
- 通配符与正则；
- 格式过滤（字体、样式、加粗等）；
- 替换捕获组。

**可借鉴点**

FindX 的预览高亮（当前 `feat/preview-highlight` 分支）主要需要“位置 + 匹配范围”，ApexDesk 的“匹配 + 格式过滤”分层可以借鉴，但实现应继续用 pdfium 的框，不要自研 PDF 版面。P2/仅思路。

### 2.12 QA、fuzz 与安全门

- `scripts/qa.sh`：确定性 UI QA，按无障碍树找控件、真实点击、文件对话框 hook、不触达桌面；截图可做基线。
- `apex-bench fuzz`：对每个 reader 变异真实文件（xlsx/xlsb/xls/ods/csv/docx/doc/odt/rtf/md/txt/VBA/加密文件），限时限内存。
- `cargo audit` + `cargo deny`：advisory、yanked、许可证、来源、通配版本。

**可借鉴点**

FindX 不需要 UI QA。可借的是“每个 reader 都要有变异语料 + 失败分类”的思路：

- 针对 `extract_text` 的包装层做 fuzz（输入 → 预算/超时/panic 行为），而不是 fuzz 第三方 crate 内部；
- 语料覆盖：损坏 ZIP、zip bomb、超大 XML、加密 OOXML、扫描 PDF、UTF-16 文本、超长路径、嵌入对象；
- 断言：不 panic、不 OOM、不无限循环、错误可分类。

### 2.13 PPT/PPTX 版式预览（专题）

先纠正：FindX 已经有自渲染预览，不是“没有预览”。`docx_blocks`（rdocx → 富文本块）、`xlsx_blocks`（quick-xml → 网格 + `uniform_list`）、`pptx_blocks`（quick-xml → 每页段落 + 备注）都通过 `ui/rich_view.rs` 用 GPUI 渲染；系统 `IPreviewHandler`（`office_host`）默认关闭，只有用户点“系统版式”才启用。`.ppt` 也有 `parse_ppt` 从 OLE 流抽文本，复用同一个 `Deck`。

PPTX 真正缺的是**版式层**：`pptx_blocks::Slide` 只有 `paragraphs: Vec<String>`，没有尺寸、母版/版式/主题、形状/图片/表格的绝对位置；`render_pptx` 是“每页标题 + 段落流”，纯图片页还会被 `paragraphs.is_empty()` 丢掉。

ApexDesk 的 `Deck → Chain → paint_slide` 正好对应我们现有架构：

| ApexDesk | FindX 现有/建议 |
|---|---|
| `Deck/Master/Layout/Slide/Object` | `pptx_blocks::Deck` + `Slide.layout: Option<SlideLayout>` + `SlideObject` |
| `Chain` 继承 | `pptx_blocks::resolve`（新增） |
| `paint_slide` | `rich_view::render_pptx_slide`（新增） |
| `TextBody/ParaProps/RunProps` | 复用 `docx_blocks::StyledParagraph/StyledRun` + `render_paragraph` |
| `Table` | 复用 `docx_blocks::TableBlock` + `render_table` |

建议分阶段，不另起一套预览栈：

| 阶段 | 内容 | 成本 |
|---|---|---|
| P0 | `pptx_blocks` 加尺寸/页序/主题/母版/版式/背景/装饰/占位符 frame；`render_pptx` 加“版式/大纲”开关 | 3–5 天 |
| P1 | 形状/填充/描边、图片、文本样式/自动缩小、组合 | 1–2 周 |
| P2 | 表格、备注跟随页、缩略图条、命中定位 | 1 周 |
| P3 | 图表/SmartArt/公式占位；列表/悬停缩略图（可选 `docProps/thumbnail`） | 按需 |

关键借鉴：先模型、再继承、最后绘制；单一绘制路径；静态预览忽略动画；非法坐标/未知对象/超限文本全部降级。不建议复刻完整编辑器，也不建议替换现有自渲染/系统版式路径。

完整分析见 **`docs/APEXDESK-PPTX-PREVIEW-2026-12.md`**。

### 2.14 Word 内嵌图片与 Office 内嵌图片 OCR

这两块是同一类问题：**图片在文档包里，但我们的预览和索引都没碰它**。

Word 图片：

- `docx_blocks::convert_paragraph` 只取 `r.text()`，`RunItemRef::Drawing` 被忽略；
- `DocxBlock` 没有 Image 变体，`render_docx_block` 没有 `img`；
- legacy `.doc` 的 `rwml::Block::Image` 在 `parse_legacy_doc` 里被明确丢弃。
- `rdocx` 已经提供 `DrawingRef`（关系 ID、宽高、inline/anchor、alt）和 `Document::image_data(rel_id)`；`rwml::Image` 也有 `bytes/mime/width_px/height_px/alt`。所以这是“接上现成 API”，不是从零解析 OOXML。

OCR：

- FindX 已有 OCR 引擎（独立图片、扫描 PDF 页面）；
- 但 `office.rs` 的 docx/pptx/xlsx 抽取只读 XML 文本，`word/media/*`、`ppt/media/*`、`xl/media/*` 完全没进 OCR；
- 纯图片 docx 现在会报“无正文文本”，扫描版 PPT 里的文字也搜不到。
- 缺的是“把 Office 包里的图片交给现有 OCR”，不是 OCR 本身。

共同做法：

1. Word 图片：`DocxBlock::Image(ImageBlock)`；`convert_paragraph` 遍历 `r.items()` 的 `Drawing`；`parse_legacy_doc` 接 `rwml::Block::Image`；`render_docx_block` 用 `img(RenderImage)`，按字节 hash 缓存，单图 24 MiB / 50 MP 上限。
2. OCR：`ocr::ocr_bytes`（内存解码 → `ocr_rgb`）；新增 `office_media` 扫 `*/media/*`，按 SHA-256 去重 + 全局 LRU，限图片数/像素/字符/时间；`extract_docx/pptx/xlsx` 在 `ocr::enabled()` 时追加 `[图片文字]`，正文为空时直接用 OCR 文本。
3. 预览与索引共用同一套图片发现逻辑（关系 ID/part 名），但预览用 `rdocx`/`rwml` 的已解析图片，索引用 zip 媒体扫描；两边都做预算和降级。

详细步骤、代码位置、验收见 §4 的 P1-7 / P1-8。

---

## 3. FindX 现状对照

| 维度 | ApexDesk | FindX 当前 | 结论 |
|---|---|---|---|
| 目标 | 单文件编辑/转换 | 百万文件检索 | 定位不同 |
| 跨文件全文索引 | 无 | 有（tantivy v4） | FindX 领先 |
| 增量/策略/陈旧检测 | 无 | 有（`build_id`、policy、Stale） | FindX 领先 |
| OCR | 无（明确报扫描件） | 有（独立图片/扫描 PDF；Office 内嵌图片未覆盖） | FindX 领先，补内嵌图片 |
| 格式覆盖 | 20+ 格式（部分只读） | 10+ 抽取 + IFilter | ApexDesk 更广 |
| 宏启用 OOXML | `docm/xlsm/pptm` 全支持 | 未在白名单 | **低成本补齐** |
| ODF | `odt/ods/odp` 完整 | 未覆盖 | 中期补齐 |
| 格式识别 | 扩展名 + 内容嗅探 | 扩展名白名单 + 局部 ZIP 嗅探 | 可扩展兜底 |
| 编码 | 8 种 + UTF-16 启发式 | UTF-8/GB18030/lossy | **真实缺陷** |
| 资源上限 | 文件/包/操作三层，嵌套共享 | 文件/单 part/archive 聚合 | content 缺聚合 |
| 加密 | 识别 + 解密 + IRM 分类 | 未区分，计失败 | 可补错误分类 |
| 扫描件 | 明确 `SCANNED` | 空文本错误 + OCR | FindX 更好 |
| 文档属性 | title/author/company/custom | 未索引 | 可补 |
| 隐藏内容 | `inspect` 分类报告 | 无 | 可补 facts/flags |
| 抽取完整性 | `fidelity` 检测 | 只有成功/失败 | **可补 partial** |
| 附件安全 | safe path + 私有临时 + MOTW | 不落盘 | 未来预留 |
| 锁文件 | LO/MSO 互操作 | 未显式排除 `~$` | 低成本 |
| 预览 | 全文档渲染；Word/PPT 图片与版式 | docx 富文本（图片未渲染）/xlsx 网格/pptx 文字大纲；PPT 缺版式 | 补 Word 图片 + PPT 版式 |
| 内嵌图片 | 渲染 + 模型保留 | docx/doc/pptx 图片未渲染；Office 图片未 OCR | **可补** |
| QA | 确定性 UI + fuzz | release gates/CI | 可补 fuzz |

---

## 4. 可借鉴清单（按优先级）

### P0-1 编码检测升级

- 文件：`crates/findx2-content/src/extract.rs`
- 改动：BOM 分支 + UTF-16 无 BOM 启发式 + 保留 GB18030 回退。
- 收益：修复 UTF-16 `.txt/.log/.csv` 的漏索引/垃圾索引。
- 验收：新增 8 个单测；抽 20 个真实 UTF-16 文件，重建后正文可搜。

### P0-2 格式别名与表格格式覆盖

ApexDesk 的 `Format::from_path` 把同一族的扩展名都映射到同一个 reader。FindX 可以照这个思路补：

| 扩展名 | 路由 |
|---|---|
| `docm/dotx/dotm` | `extract_docx` |
| `xlsm/xltx/xltm` | `extract_sheet_book` |
| `pptm/potx/potm/ppsx/ppsm` | `extract_pptx` |
| `ods` | `extract_sheet_book`（calamine 的 `open_workbook_auto` 已支持） |
| `xlsb` | `extract_sheet_book`（同上） |

- 文件：`extract.rs` 的 `SUPPORTED_EXTENSIONS`、`kind_of_ext`、`extract_text` 的 match。
- 成本：约 10 行 + 测试。
- 收益：宏启用文档、LibreOffice 表格直接可搜。
- 注意：已确认 `calamine 0.38` 的 `open_workbook_auto` 支持 `ods`/`xlsb`（`Cargo.toml` 未显式关闭），因此这两个扩展名不需要新依赖；只需把扩展名接进白名单和 match。

### P0-3 文档 facts

- 新文件：`crates/findx2-content/src/facts.rs`
- 数据结构：

```rust
#[derive(Debug, Default, Clone, Copy)]
pub struct DocFacts {
    pub old_format: bool,
    pub macros: bool,
    pub external_links: u32,
    pub signatures: u32,
    pub encrypted: bool,
    pub rights_managed: bool,
}
```

- 采集时机：与 `extract_text` 同一次打开文件；OOXML 读 ZIP 目录 + `.rels`，PDF 读尾部 64 KB。
- 存储：
  - 方案 A（推荐，需 bump schema）：写入内容索引字段，支持过滤/排序。
  - 方案 B（先上，不 bump）：写 sidecar `<index>.facts.jsonl` 或独立小库，GUI 先展示；过滤等功能等下一次 schema bump。
- 查询：`has:macros`、`has:external_links`、`signed:true`、`encrypted:true`、`old_format:true`。
- 诊断：`encrypted` 单独计数，作为终态不重试；`old_format` 只提示，不自动转换。

### P0-4 抽取完整性信号

- `ExtractedText` 增加：

```rust
pub struct ExtractedText {
    pub text: String,
    pub raw_bytes: u64,
    pub partial: bool,
    pub partial_reasons: Vec<PartialReason>, // alt_chunk / embedded / truncated / no_text ...
}
```

- `BuildStats` 增加 `partial` 分类计数；`failed_samples`/状态页展示原因。
- UI：结果行“内容可能不完整”徽标；设置页“部分索引 N 个”。
- 注意：不要因为 `partial` 就把文档排除；它只是提示，搜索仍然返回。

### P1-1 解压聚合预算

- 文件：`crates/findx2-content/src/office.rs`
- 改动：所有 `read_to_string` 改成 `take(remaining + 1)`，按实际字节扣包级预算；不信任 `entry.size()`。
- 预算建议：单 part 256 MiB，整包 1–2 GiB，批次内共享或每文件独立（每文件独立更简单）。
- 错误分类：`too_large`，计入 `skipped` 而非 `failed`。

### P1-2 错误分类与加密终态

- `findx2-content/src/error.rs` 从 `(path, String)` 升级为：

```rust
pub enum ExtractReason {
    Encrypted,
    RightsManaged,
    NeedsOcr,
    TooLarge,
    Damaged,
    UnsupportedFormat,
    Panic,
    Other,
}
```

- 保留原字符串用于诊断；新增 `reason` 供统计/重试策略使用。
- `encrypted` 不进入每轮重建的重试集合；状态页显示“加密未索引 N 个”。

### P1-3 文档属性

- 读取 `docProps/core.xml`（title/creator/subject/keywords/description/category/created）、`docProps/app.xml`（Company/Manager）、ODF `meta.xml`。
- 存 `title/author/company` 字段（stored + indexed），支持 `title:`/`author:`/`company:` 查询。
- 成本低，但需要 schema bump；建议与 P0-3/P0-4 合并成一次 v5。

### P1-4 隐藏内容 flags

- 在现有 docx/xlsx/pptx 抽取器中，读到 part 名/标记时置位：
  - `has_comments`：`word/comments*.xml`、`xl/comments*.xml`
  - `has_revisions`：`w:ins`/`w:del` 出现
  - `has_hidden_text`：`w:vanish`
  - `has_embedded`：`word/embeddings/*`、`xl/embeddings/*`
  - `has_headers`：`word/header*.xml`
- 存 keyword 字段，支持 `has:comments` 等。
- 这几乎不增加解析成本，因为相关 part 已经在读。

### P1-5 ODF 文本

- `.odt/.odp`：`content.xml` 里收集文本节点，`text:p`/`text:h`/`table:table-cell` 边界插入空白；跳过 `office:binary-data`。
- `.ods` 已确认 calamine 可用，优先走 `extract_sheet_book`。
- 成本约 1 天；收益是 LibreOffice 用户。

### P1-6 PPT/PPTX 版式层

这一项不是“从零做预览”。FindX 已经有：

- `docx_blocks.rs`：rdocx → 富文本块 → `rich_view::render_docx_block`；
- `xlsx_blocks.rs`：quick-xml → 网格 → `rich_view::render_sheet`（`uniform_list`）；
- `pptx_blocks.rs`：quick-xml → 每页段落 + 备注 → `rich_view::render_pptx`（标题 + 文字流）；
- `system_preview` 默认 `false`，系统 `IPreviewHandler` 只是可选按钮。

PPTX 缺的是**版式层**，不是基本预览：

- `pptx_blocks::Slide` 只有 `paragraphs: Vec<String>`，没有尺寸/母版/版式/主题/形状/图片/绝对位置；
- `parse` 对 `paragraphs.is_empty()` 的页直接 `continue`，纯图片页/纯形状封面会丢；
- 页序按文件名数字排，不是 `presentation.xml` 的 `sldIdLst`；
- 备注被追加到所有页末尾，不是跟随页。

改法（不新建栈）：

1. `Deck` 增加 `width_pt/height_pt/para_slide`；`Slide` 增加 `layout: Option<SlideLayout>`。
2. `SlideLayout { background, objects }`；`SlideObject::{Text, Shape, Picture, Table, Group, Placeholder}`，用 `Frame` 绝对定位。
3. 新增 `pptx_blocks::resolve`：母版 → 版式 → 主题 → 占位符继承；背景/装饰顺序照 ApexDesk 的 `Chain`。
4. `rich_view` 增加 `render_pptx_slide`：绝对定位 `div` + `img` + `StyledText`；复用 `docx_blocks::StyledParagraph/StyledRun`、`TableBlock`、`render_paragraph`。
5. 保留 `paragraphs/plain/para_starts` 作为大纲、命中、解析失败兜底；加“版式/大纲”开关。
6. 顺手修两个现状问题：纯图片页不再丢；页序改用 `sldIdLst`。

阶段：

| 阶段 | 内容 | 成本 |
|---|---|---|
| P0 | 尺寸/页序/主题/母版/版式/背景/装饰/占位符 frame + 绝对定位文本 | 3–5 天 |
| P1 | 形状/填充/描边、图片/裁剪、文本样式/自动缩小、组合 | 1–2 周 |
| P2 | 表格、备注跟随页、缩略图条、命中定位 | 1 周 |
| P3 | 图表/SmartArt/公式占位；旋转/多边形必要时上 `canvas` | 按需 |

详细设计、ApexDesk 的 `Chain`/`paint_slide` 对照、验收语料见 **`docs/APEXDESK-PPTX-PREVIEW-2026-12.md`**。

### P1-7 Word 内嵌图片渲染

现状：`docx_blocks::convert_paragraph` 只遍历 `p.runs()` 的 `r.text()`，完全不看 `RunItemRef::Drawing`；`DocxBlock` 只有 Paragraph/Table/Section，没有 Image；`rich_view::render_docx_block` 也没有 `img`。legacy `.doc` 的 `rwml::Block::Image` 在 `parse_legacy_doc` 里被明确 `=> {}` 丢掉。所以 docx/doc 里的图片一张都不显示。

好消息：`rdocx 0.17` 已经把这层读好了：

- `RunRef::items()` 返回 `RunItemRef::Drawing(DrawingRef)`；
- `DrawingRef::{kind, is_inline, is_anchor, relationship_id, description, width, height}`；
- `Document::image_data(rel_id) -> Option<Vec<u8>>` 取原始图片字节；
- `rwml::Block::Image(Image { bytes, mime, width_px, height_px, alt, rotation_degrees, floating_offset_emu })` 对 `.doc` 也已经有字节和尺寸。

改法：

1. `DocxBlock` 增加：

```rust
pub enum DocxBlock {
    Paragraph(StyledParagraph),
    Table(TableBlock),
    Image(ImageBlock),
    Section(String),
}

pub struct ImageBlock {
    pub data: Arc<[u8]>,
    pub width_px: u32,
    pub height_px: u32,
    pub alt: Option<String>,
    pub anchor: bool,       // 浮动图（v1 先按块级渲染并标注）
}
```

2. `convert_paragraph` 改成同时返回图片：

```rust
for r in p.runs() {
    for item in r.items() {
        match item {
            RunItemRef::Text(t) => { /* 现有 StyledRun */ }
            RunItemRef::Drawing(d) if d.kind() == DrawingKind::Image => {
                if let Some(bytes) = d.relationship_id().and_then(|id| doc.image_data(id)) {
                    images.push(ImageBlock {
                        data: bytes.into(),
                        width_px: emu_to_px(d.width()),
                        height_px: emu_to_px(d.height()),
                        alt: d.description().map(str::to_string),
                        anchor: d.is_anchor(),
                    });
                }
            }
            _ => {}
        }
    }
}
```

3. `parse_document`：即使段落文本为空，只要有图片就推送 `DocxBlock::Image`；`block_starts` 仍按 `plain.len()` 推一条，保证 `blocks` 与 `block_starts` 等长。
4. `parse_legacy_doc`：`rwml::Block::Image(img)` → 同一个 `ImageBlock`（`img.bytes/mime/width_px/height_px/alt/rotation_degrees`）。
5. `render_docx_block`：`DocxBlock::Image` → `img(RenderImage).max_w_full().object_fit(ObjectFit::Contain)`；`alt` 作为 tooltip/说明。
6. 图片解码缓存：按字节 hash 缓存 `Arc<RenderImage>`，避免每帧解码；单图 ≤ 24 MiB / 50 MP，失败画占位框。
7. v1 范围：inline 图片按“段落之后”的块级位置渲染；anchored/浮动图也先块级渲染并标注“浮动图”，v2 再做绝对定位。这比现在完全不显示已经是质变。

验收：

- 纯图片 docx（扫描件/截图集）能显示；
- 段落中 inline PNG/JPEG 能显示，文本不丢；
- legacy `.doc` 图片能显示；
- 图片损坏/超大 → 占位，不崩；
- 现有 docx 文本/表格/命中测试不回归。

### P1-8 Office 内嵌图片 OCR

先澄清：FindX 的 OCR **不是从零**。`crates/findx2-content/src/ocr.rs` 已经有可选组件（ONNX Runtime + PP-OCRv6），支持：

- 独立图片文件（`ocr_image`）；
- 扫描版 PDF 页面（`pdf-worker` 渲染后 `ocr_rgba`）；
- 预览侧的图片命中框（`ocr_image_boxes`）。

缺的是 **Office 文档里内嵌的图片**：`office.rs` 的 docx/pptx/xlsx 抽取只收 XML 文本，`word/media/*`、`ppt/media/*`、`xl/media/*` 里的图片完全没进 OCR。所以：

- 纯图片 docx / 扫描版 docx 现在会报“docx 无正文文本”；
- PPT 里以图片形式存在的文字（截图、扫描页、海报）搜不到；
- xlsx 里贴的截图/扫描表也搜不到。

改法：

1. `ocr.rs` 增加内存版入口：

```rust
pub fn ocr_bytes(bytes: &[u8]) -> Result<String> {
    let img = image::load_from_memory(bytes).map_err(|e| ...)?;
    let (w, h) = (img.width(), img.height());
    if w as u64 * h as u64 > OCR_MAX_PIXELS { return Err(...); }
    ocr_rgb(&img.to_rgb8())
}
```

2. 新增 `findx2-content/src/office_media.rs`：

```rust
pub struct MediaLimits {
    pub max_images: usize,      // 单文档 50
    pub max_image_bytes: u64,   // 24 MiB
    pub max_pixels: u64,        // 50 MP
    pub max_ocr_chars: usize,   // 50k
}

pub fn ocr_zip_media(path: &Path, prefixes: &[&str], limits: &MediaLimits) -> (String, u32);
```

- 只扫 `word/media/`、`ppt/media/`、`xl/media/`；
- 只认 png/jpeg/gif/bmp/webp/tiff；跳过 emf/wmf/svg（或后续用系统渲染）；
- 跳过 < 8 KiB / < 64×64 的图标；
- 按 SHA-256 去重，全局 LRU 缓存 OCR 结果（同一 logo/模板不重复识别）；`findx2-content` 目前没有 `sha2`，可复用 workspace 已有的 `sha2 0.10`；
- 单文档图片数/像素/字符/时间上限；超限返回已识别部分并计数。

3. 接入 `extract_docx` / `extract_pptx` / `extract_xlsx`：

- `ocr::enabled()` 才做；未启用保持当前行为；
- 正文为空但有 OCR 文本时，**用 OCR 文本作为正文**（修“纯图片 docx 打不开”）；
- 正文非空时，追加到正文末尾，带分隔标记：

```text
[图片文字]
<ocr text>
```

- 后续（schema v5）可改为独立 `ocr` 字段 + `has_ocr`，snippet 标注“图片文字”，避免正文被图标噪声污染。v1 先追加，查询无需改。

4. `ExtractedText` / `BuildStats`：

```rust
pub struct ExtractedText {
    pub text: String,
    pub raw_bytes: u64,
    pub ocr_images: u32,   // 新
    pub ocr_chars: u32,    // 新
}
```

`BuildStats` 增加 `ocr_docs/ocr_images/ocr_skipped/ocr_chars`；设置页/诊断页显示“OCR 图片 N 张 / 文字 M 字”。

5. 跳过策略（避免把 logo/图标当正文）：

- 图片 < 8 KiB 或 < 64×64；
- OCR 结果 < 2 个字符；
- 同一 hash 已识别过；
- 图片在 `word/media` 但只被页眉/页脚引用（可选：只 OCR 正文 rels 引用的图片，先全量再优化）；
- 策略排除的文档不做 OCR。

6. 与预览的关系：

- Word 图片渲染（P1-7）让用户看到图片；
- OCR 让图片里的文字可搜；
- 可选：预览图片下方显示“图片文字”折叠块，复用 OCR 结果缓存；首版不做。

验收：

- 纯图片 docx（扫描件）能搜到 OCR 文字；
- 带 logo 的正常 docx 不被 logo 噪声污染；
- OCR 关闭时行为与现在完全一致；
- 构建时间增幅可控（只对含 `*/media/*` 的文档，且有上限/去重）；
- 独立图片/扫描 PDF 的现有 OCR 路径不回归。

如果用户群里扫描件/图片型文档占比高，P1-8 可以和 Wave 1 并行提前；OCR 引擎已经存在，接入成本主要在“媒体发现 + 去重 + 预算”，不在模型。

### P2 其他

- 内容嗅探兜底（未知/失败扩展名重试）。
- PDF 表格抽取（仅当产品需要“发票号/金额”结构化搜索）。
- 锁文件感知（“正在 Word 中打开”）。
- 抽取器 fuzz 语料与失败分类。
- xlsx/ODF 内嵌图片渲染（可选；Word/PPT 先做）。
- 附件落盘安全（safe path/MOTW/private temp，未来功能）。

---

## 5. 不建议借鉴

1. **自研 ZIP/PDF/Office 解析器**
   ApexDesk 的 `zip.rs` 约 28 KB、`pdf/` 目录 600 KB+、`docx.rs` 165 KB。这是办公套件的核心资产，FindX 用成熟 crate + worker 更合理。只借“预算/边界/错误分类”，不要借实现。

2. **编辑器文档模型**
   ApexDesk 的 `Document` 包含样式、编号、分节、批注、修订、书签、域、嵌入字体等。FindX 只需要“文本 + 位置 + 元数据”，不需要完整模型。

3. **全文件读入内存**
   ApexDesk 单文件场景可接受；FindX 必须流式/限流/分片。ApexDesk 的预算思想可以借，但“整个文件 `read()` 再解析”不能借。

4. **全局 `panic="unwind"`**
   FindX 的 worker 进程隔离更彻底；不要为了 `catch_unwind` 改 release profile。per-file catch 只作为最后一道边界。

5. **PolyForm 代码**
   许可证禁止分发、修改、衍生。只读参考，不复制代码、常量命名或结构；设计思想不受版权保护，但表达受。

6. **`inventory` 命令**
   Empresa 商业功能，公开仓库只有 stub；可读的是 `probe.rs` 的机制。

7. **“没有 OCR / 没有跨文件索引”**
   这是定位差异，不是优点。FindX 不应回退。

8. **自研 PDF 阅读顺序/表格**
   中文/复杂 PDF 的质量不一定优于 pdfium；FindX 已有 `pdf_boxes`，不要换引擎。表格抽取可作为独立可选功能。

---

## 6. 落地设计草案

### 6.1 Schema 变更打包

如果决定做 P0-3/P0-4/P1-3/P1-4，建议**一次**把字段加齐，只 bump 一次 `SCHEMA_VERSION`（v4 → v5），避免用户多次重建。

新增字段建议：

```text
has_macros: u64 (INDEXED | FAST)
has_external_links: u64 (INDEXED | FAST)
signed: u64 (INDEXED | FAST)
encrypted: u64 (INDEXED | FAST)
old_format: u64 (INDEXED | FAST)
partial: u64 (INDEXED | FAST)
partial_reasons: text (STORED only)
title: text (STORED | INDEXED, jieba)
author: text (STORED | INDEXED, jieba)
company: text (STORED | INDEXED, jieba)
has_comments: u64 (INDEXED | FAST)
has_revisions: u64 (INDEXED | FAST)
has_hidden_text: u64 (INDEXED | FAST)
has_embedded: u64 (INDEXED | FAST)
has_headers: u64 (INDEXED | FAST)
```

注意：

- `FAST` 用于排序/聚合，`INDEXED` 用于 `TermQuery` 过滤；布尔/计数两者都要，索引体积可忽略。
- `partial_reasons` 只 STORED，不索引；用于展示。
- `title/author/company` 建议复用 body 的 jieba 分词器，避免中文只能整词匹配。
- 现有 `body` 不 STORED 的设计（v2 的体积优化）保持不变。

### 6.2 查询语法

在 `index.rs` 的查询解析里增加前缀：

| 语法 | 含义 |
|---|---|
| `has:macros` | `has_macros = 1` |
| `has:external_links` | `has_external_links > 0` |
| `signed:true` | `signed > 0` |
| `encrypted:true` | `encrypted = 1` |
| `old_format:true` | `old_format = 1` |
| `partial:true` | `partial = 1` |
| `author:张三` | `author` 字段匹配 |
| `title:报告` | `title` 字段匹配 |

GUI 侧可用过滤器 chips，不必让用户记语法。

### 6.3 状态与诊断

`BuildStats` 增加：

```rust
pub encrypted: u64,
pub rights_managed: u64,
pub needs_ocr: u64,
pub too_large: u64,
pub partial: u64,
pub partial_samples: Vec<String>, // 最多 20
```

设置页显示：

```text
扫描 x/y · 抽取 a/b · 跳过 s · 失败 f
加密 e · 需 OCR o · 部分 p · 超限 t
```

失败/部分样本可展开，显示路径 + 原因码 + 原始消息。这与现有 `failed_samples`（路径 + 原因字符串）的设计一致，只是增加结构化分类。

### 6.4 验收

**单测**

- 编码：UTF-8、UTF-8 BOM、UTF-16LE/BE BOM、UTF-16LE/BE 无 BOM、GBK、ASCII、奇数长度截断。
- facts：含宏 docm、普通 docx、带外链 xlsx、签名 PDF、加密 PDF/OOXML、旧格式 xls。
- partial：含 `altChunk`、含嵌入对象、超段落/字符上限（需新增）、PDF 无文本。

**集成**

- 用现有约 167k 文档的库做一次重建，记录 `docs/bytes/skipped/failed/encrypted/partial`。
- 抽样 100 个 UTF-16 文件，确认正文可搜（修复前/后对比）。
- 抽样 50 个 `docm/xlsm/pptm/ods/xlsb`，确认进入索引。
- 构建时间增幅目标：< 3%（facts 只对已抽取文件；编码检测是 O(n) 内存扫描，可接受）。

**回滚**

- schema bump 后旧库标记 `Stale`，按现有策略提示用户重建；重建失败回滚 `.content`。
- facts 若走 sidecar（方案 B），删除 sidecar 不影响搜索。

### 6.5 预览与 OCR 验收

- **Word 图片**：inline PNG/JPEG、纯图片 docx、legacy `.doc` 图片、损坏/超大图；现有 docx 文本/表格/命中不回归。
- **OCR**：纯图片 docx 可搜；logo/图标不污染正文；OCR 关闭时行为与现在完全一致；独立图片/扫描 PDF 不回归；构建时间/内存有上限。
- **PPT 版式**：纯图片封面不再丢；4:3/16:9；母版 logo；版式/大纲切换；命中定位；现有 `render_pptx` 大纲不回归。
- **缓存**：图片按 hash 缓存、OCR 结果 LRU、缩略图虚拟列表；缓存目录不进入备份/安装包。

---

## 7. 开放问题

1. facts 是否覆盖“未抽取”的文件（策略排除/超限/加密）？
   建议不覆盖，保持“内容索引的副产物”；加密文件是例外，应记录 `encrypted` 以便解释“为什么搜不到”。
2. `partial` 是否默认参与搜索？
   建议默认参与，结果行加徽标；不要默认过滤，否则用户会以为文件消失了。
3. 文档属性是否单独字段，还是拼进 body？
   建议单独存 `title/author/company`，支持排序/过滤；body 仍只放正文。
4. 是否要做“含宏/外链/签名”的安全报告页？
   可作为 facts 之上的后续功能，不必和索引一起做。
5. PDF 表格抽取是否有真实需求？
   先不做；如果做，用 pdfium 的文本+框，不要自研 PDF 版面。
6. ODF 是否值得投入？
   如果用户群里 LibreOffice 占比低，可先只加 `ods`（calamine 零成本）；`odt/odp` 排后。
7. Word 图片 v1 做块级还是 run 级内联？
   建议 v1 块级（段落之后），先让图片可见；v2 再做 run 级内联/浮动定位。
8. OCR 文本放 body 还是独立字段？
   建议 v1 追加到 body（带 `[图片文字]` 标记），v2 改为独立 `ocr` 字段 + snippet 标签 + `has_ocr` 徽标。
9. OCR 默认开还是跟随现有开关？
   跟随现有 OCR 开关，不新增默认；未安装组件时静默跳过并计数。

---

## 8. 附：关键代码位置

| 主题 | ApexDesk | FindX 对应 |
|---|---|---|
| 格式入口/嗅探 | `crates/apex-io/src/lib.rs`（`open_with`、`sniff`、`capped`） | `crates/findx2-content/src/extract.rs` |
| 字节级 facts | `crates/apex-io/src/probe.rs` | 无（建议新增 `facts.rs`） |
| ZIP 预算 | `crates/apex-io/src/zip.rs` | `crates/findx2-content/src/office.rs` |
| PDF 页面/预算 | `crates/apex-io/src/pdf/{mod.rs,content.rs,layout.rs,build.rs,tables.rs}` | `crates/findx2-content/src/{pdf_pool.rs,pdf_boxes.rs,office.rs}` |
| 编码 | `crates/apex-io/src/encoding.rs` | `crates/findx2-content/src/extract.rs` |
| 隐藏内容 | `crates/apex-io/src/inspect.rs`、`crates/apex-app/src/cli/inspect.rs` | 无（建议加 flags） |
| 完整性 | `crates/apex-io/src/fidelity.rs` | 无（建议加 `partial`） |
| 文档模型/截断 | `crates/apex-doc/src/lib.rs`（`MAX_PARAGRAPHS`、`to_plain_text`） | `crates/findx2-content/src/office.rs` |
| 安全路径 | `crates/apex-io/src/safe_path.rs` | 无（未来附件落盘时用） |
| 锁文件 | `crates/apex-app/src/lockfile.rs` | 文件索引/内容规划（建议加 `~$` 排除） |
| 文档内查找 | `crates/apex-doc/src/find.rs` | `crates/findx2-gui-native/src/` 预览高亮 |
| PPTX 预览 | `crates/apex-app/src/slides_view/{render,text,handouts}.rs`、`crates/apex-slides` | `crates/findx2-gui-native/src/{pptx_blocks.rs,ui/rich_view.rs}`（自渲染）；`office_host.rs`（可选系统版式） |
| Word 图片 | `apex-doc` 的文档模型/图片 | `docx_blocks.rs`（`rdocx` Drawing / `rwml::Image`）+ `ui/rich_view.rs` |
| Office 图片 OCR | 无（ApexDesk 不做 OCR） | `crates/findx2-content/src/{ocr.rs,office.rs}` + 新增 `office_media.rs` |
| fuzz/QA | `scripts/qa.sh`、`crates/apex-bench`、`docs/security.md`、`docs/qa.md` | `scripts/check_release.py`、CI |

---

## 9. 实施状态（2026-12-01）

已落地（分支 `feat/apexdesk-borrowables`，未提交）：

| 项 | 状态 | 代码 |
|---|---|---|
| UTF-16/BOM/旧代码页解码 | ✅ | `findx2-content/src/extract.rs` |
| 格式别名 `docm/xlsm/pptm` + `ods/xlsb` | ✅ | `extract.rs` |
| ODF 文本 `odt/odp` | ✅ | `office.rs::extract_odf_text` |
| content 解压聚合预算 | ✅ | `office.rs`（`PACKAGE_BUDGET`，按实际读取字节） |
| 错误分类 | ✅ | `error.rs`（`ExtractReason`）+ `BuildStats` 计数 |
| `~$`/`.~lock.` 排除 | ✅ | `build.rs` |
| facts / 属性 / 隐藏 flags | ✅ | `facts.rs`；schema v5 字段 |
| facts/partial 查询过滤 | ✅ | `has:macros`/`encrypted:true`/`partial:true` 等 |
| `partial` 信号 | ✅ | `altChunk`/嵌入对象 + stats |
| per-file panic 边界 | ✅ | `extract_text` catch_unwind |
| 失败后的内容嗅探重试 | ✅ | `sniff_retry`（PK/PDF/OLE/RTF） |
| Office 内嵌图片 OCR | ✅ | `ocr.rs::ocr_bytes` + `office_media.rs`；docx/pptx/xlsx |
| Word 内嵌图片 | ✅ | `docx_blocks.rs` + `rich_view.rs`（块级；纯图片页保留） |
| PPTX 版式模型/继承 | ✅ | `pptx_blocks.rs`（尺寸/页序/主题/母版/版式/形状/图片/表格/组合） |
| PPTX 版式渲染 | ✅ | `ui/pptx_layout.rs` + `main_window` 接入 |
| schema v5 | ✅ | `index.rs`（旧库提示重建，不自动重建） |

已知未完成/后续：

- facts/partial 的 **结果行 badge / 诊断页 UI** 尚未接；查询语法已经可用。
- PPTX：图表/SmartArt/公式为占位；文本 run 的母版默认样式、旋转/裁剪/精确自动缩小仍是近似；版式卡片内已能按命中区间高亮。
- Word：图片按块级放在段落之后，浮动图/旋转/裁剪/单元格内图片定位仍是近似。
- PDF 表格抽取、抽取器 fuzz 未做（P2）。

验证：

- `cargo test -p findx2-content --lib`：60 passed / 1 ignored。
- `cargo test -p findx2-gui-native --lib`：468 passed / 6 ignored（含 PPTX 14 项、Word 图片 18 项）。
- `cargo check -p findx2-service`：通过。

---

## 10. 参考

- 仓库：<https://github.com/apexdesk/apexdesk>
- `README.md`：产品定位、格式覆盖、构建方式
- `Cargo.toml`：workspace 版本、`panic="unwind"`
- `LICENSE` / `NOTICE`：PolyForm Strict 1.0.0
- `docs/security.md`：`cargo audit`、`cargo deny`、`apex-bench fuzz`
- `docs/qa.md`：确定性 UI QA 与截图基线
- `crates/apex-io`：本文主要证据来源
- `crates/apex-app/src/cli/inspect.rs`：`inspect --json` 报告形态
- `crates/apex-query/src/sources/pdf.rs`：PDF 表格到 DataTable
