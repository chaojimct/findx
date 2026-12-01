# ApexDesk PPT/PPTX 版式预览研究：在现有 `pptx_blocks` 上补哪一层

- 日期：2026-12-01
- 对象：<https://github.com/apexdesk/apexdesk>，`main` 提交 `fbaf105`（2026-11-18），workspace `1.2.1`
- 许可：PolyForm Strict 1.0.0，非开源。本文只提炼设计，不复制代码。

> **先纠正上一版报告的错误。**
>
> FindX 并不是“没有 docx/xlsx/pptx 预览”。我们已经有：
>
> - `docx_blocks.rs`：rdocx 解析成 `DocxDoc { blocks, plain, block_starts }`，`rich_view` 渲染标题/段落/run/表格/列表；
> - `xlsx_blocks.rs`：quick-xml 流式读成 `Workbook/Sheet`，`rich_view::render_sheet` 用 `uniform_list` 虚拟滚动渲染网格；
> - `pptx_blocks.rs`：quick-xml 解析成 `Deck { slides, plain, para_starts }`，`rich_view::render_pptx` 按页渲染“标题 + 段落流”，备注页也在里面；
> - `.ppt` 还有 `parse_ppt` 从 OLE `PowerPoint Document` 流里抽文本，复用同一个 `Deck`；
> - 系统版式（`IPreviewHandler`）默认关闭，只有用户点“系统版式”才走 `office_host`。
>
> 所以“给 docx/xlsx 加 `docProps/thumbnail`”是多余的；PPTX 也不是没有预览，而是**只有文字分页，没有版式/形状/图片的绝对定位**。本文只讨论：怎么在现有 `pptx_blocks` + `rich_view` 上补这一层，而不是另起一套预览栈。
>
> Word 内嵌图片渲染和 Office 内嵌图片 OCR 见主报告 `docs/APEXDESK-DOCUMENT-PIPELINE-2026-12.md` 的 §2.14 / P1-7 / P1-8。
>
> **实施状态（2026-12-01）**：P0 已落地在分支 `feat/apexdesk-borrowables`——`pptx_blocks.rs` 已支持尺寸/页序/主题/母版/版式/占位符/形状/图片/表格/组合，`ui/pptx_layout.rs` 已接入预览；图表/SmartArt/公式为占位，旋转/裁剪/精确文本样式仍是近似。

---

## 0. 结论

FindX 的预览架构是统一的“**解析成块模型 → `plain` + 起点做命中映射 → `rich_view` 用 GPUI 渲染**”。docx 是富文本块，xlsx 是网格，pptx 目前是“每页段落流”。

PPTX 缺的正好是 ApexDesk 最强的那部分：

- 幻灯片尺寸/背景；
- 母版、版式、主题、占位符继承；
- 形状、图片、表格、组合的绝对位置；
- 文本在形状框里的换行/对齐/锚点/自动缩小；
- 页面缩略图和版式/大纲切换。

ApexDesk 的 `Deck → Chain → paint_slide` 可以直接映射到 FindX 的 `pptx_blocks::Deck → resolve → rich_view::render_pptx_slide`：

| ApexDesk | FindX 现有/建议 |
|---|---|
| `pptx.rs` 读成 `Deck` | `pptx_blocks::parse` 读成 `Deck` |
| `Master/Layout/Slide/Object` | `Slide` 增加 `layout: Option<SlideLayout>` + `SlideObject` |
| `Chain` 解析继承 | `pptx_blocks::resolve` |
| `paint_slide` | `rich_view::render_pptx_slide` |
| `Xf` 点→像素 | `scale = 容器宽 / deck.width_pt` |
| `TextBody/ParaProps/RunProps` | 复用 `docx_blocks::StyledParagraph/StyledRun`，补字体/框属性 |
| `paint_body` | 复用/扩展 `rich_view::render_paragraph` |
| `Table` | 复用 `docx_blocks::TableBlock` + `render_table` |
| `slide_png` | 首版不需要；版式直接用 GPUI 画 |

建议分阶段：

| 阶段 | 内容 | 成本 |
|---|---|---|
| P0 | `pptx_blocks` 增加尺寸/页序/主题/母版/版式/背景/装饰/占位符 frame；`render_pptx` 增加“版式/大纲”开关，版式先画背景+母版装饰+占位符文本框 | 3–5 天 |
| P1 | 形状（矩形/圆角/椭圆/线）、填充/描边、图片（拉伸/裁剪）、文本样式/自动缩小、组合 | 1–2 周 |
| P2 | 表格、备注跟随页、隐藏页标记、缩略图条、命中定位 | 1 周 |
| P3 | 图表/SmartArt/公式占位、旋转/任意多边形（必要时上 canvas） | 按需 |

不建议：

- 新建一套 `PptxPreview` 栈（我们已经有 `pptx_blocks`）；
- 引入新的文本引擎或 `tiny-skia`（首版 GPUI div/img/text 足够）；
- 复刻 ApexDesk 的完整编辑器/动画/图表/公式；
- 把 `docProps/thumbnail` 当主预览（最多做列表/悬停快图）；
- 用 Office 自动化或 LibreOffice 转换替代自渲染。

---

## 1. 我们现在的预览是怎么做的

### 1.1 格式与代码路径

| 格式 | 解析 | 模型 | 渲染 | 命中 |
|---|---|---|---|---|
| docx/doc | `rdocx`（`docx_blocks::parse` / `parse_legacy_doc`） | `DocxDoc { blocks: Vec<DocxBlock>, plain, block_starts }` | `rich_view::render_docx_block` / `render_docx` | `docx_blocks::match_hits_multi` |
| xlsx/xls | quick-xml 流式（`xlsx_blocks::parse_fast/parse_full`）+ calamine 兜底 | `Workbook { sheets: Vec<Sheet> }` | `rich_view::render_sheet`（`uniform_list` 虚拟滚动） | `xlsx_blocks::recompute_hits` |
| pptx | quick-xml（`pptx_blocks::parse`） | `Deck { slides: Vec<Slide>, plain, para_starts }` | `rich_view::render_pptx`（每页标题 + 段落流） | `deck_hits` + `para_starts` |
| ppt | OLE `PowerPoint Document` 流（`pptx_blocks::parse_ppt`） | 同一个 `Deck` | 同上 | 同上 |
| md | pulldown-cmark（`markdown_blocks::parse`） | `MdDoc` | 复用 docx 的块渲染器 | 同上 |
| pdf | pdfium worker | 页图 + 命中框 | PDF surface | `pdf_boxes` |

### 1.2 共同模式

1. **解析在后台线程**：`main_window::fetch_deck` / `fetch_sheet` / `fetch_docx_blocks` 都用 `cx.spawn` + `std::thread::spawn`，结果带 `model_gen` 校验，过期丢弃。
2. **模型是纯数据**：`docx_blocks` / `xlsx_blocks` / `pptx_blocks` 不依赖 GPUI，便于单测和复用。
3. **命中靠 `plain` + 起点数组**：`DocxDoc.block_starts`、`Deck.para_starts`、`Sheet.hits`，渲染时把全局字节范围换算成块内范围。
4. **渲染统一在 `rich_view`**：`div()` 布局、`StyledText` 高亮、`uniform_list`/滚动容器；没有为每种格式起一套独立渲染框架。
5. **系统版式是可选路径**：`system_preview` 默认 `false`；只有用户点“系统版式”才走 `office_host` 的 `IPreviewHandler`。默认始终是自渲染。
6. **失败降级**：解析失败回到纯文本/摘要，不阻塞 UI。

这套模式是对的。PPTX 要补的是第 2 步的模型和第 4 步的渲染，不是整个架子。

### 1.3 `pptx_blocks` 当前的确切状态

```rust
pub struct Slide {
    pub number: usize,
    pub paragraphs: Vec<String>,
    pub notes_of: Option<usize>,   // Some(n): 第 n 页的备注页
}

pub struct Deck {
    pub slides: Vec<Slide>,
    pub plain: String,
    pub para_starts: Vec<usize>,
}
```

`parse` 的行为：

- 文件上限 64 MiB；单页 XML 上限 8 MiB；
- 幻灯片文件名按数字排序（`slide2` 在 `slide10` 前），不是 `presentation.xml` 的 `sldIdLst` 顺序；
- 每页用 `parse_slide_paragraphs` 抽 `<a:p>` 里的 `<a:t>`，拼成 `Vec<String>`；
- **没有文本的页直接 `continue`**，所以纯图片页、纯形状封面会被丢掉；
- 备注页 `notesSlideN.xml` 解析后追加到 `slides` 末尾，`notes_of = Some(n)`；
- 没有读 `slideLayouts` / `slideMasters` / `theme` / 图片 / 表格 / 图表；
- `para_starts` 只记录全局段落在 `plain` 中的起点，没有 `para_slide` 映射；`locate()` 是未使用的占位实现（`i / 1`），不能依赖。

`render_pptx` 的行为：

- 每页一个灰色标题条（`第 N 页` 或 `备注（第 N 页）`）；
- 段落按顺序铺成文本流；
- 第一段按“PowerPoint 习惯”加粗放大，不是按真实 placeholder 类型；
- 命中用 `para_starts` 映射到段内，`StyledText` 高亮。

结论：现在的 PPTX 预览是“**可搜索的大纲**”，不是“幻灯片”。这对全文检索是对的，但用户找 PPT 时想看的版式、封面、图片、图表位置都没有。

---

## 2. 为什么 PPTX 是唯一还缺“版式”的格式

- docx：`DocxBlock` 已经是富文本块，标题/段落/run/表格/列表都能画；
- xlsx：`Sheet` + `uniform_list` 已经是网格，列宽/行高/合并/命中都有；
- pptx：`Slide.paragraphs` 只有字符串，没有 frame，没有 z-order，没有图片；
- `.ppt`：`parse_ppt` 只有文本原子，连形状位置都没有。

所以不是“再做一个预览”，而是“**把 `Slide.paragraphs` 升级成 `Slide.blocks`，同时保留 `paragraphs` 作为大纲/命中派生**”。

---

## 3. ApexDesk 的 PPTX 版式架构

### 3.1 分层

```text
pptx/ppt/odp
  └─ apex-io/src/{pptx,ppt,odp}.rs     读包/流
       └─ apex-slides                   Deck / Master / Layout / Slide / Object
            └─ apex-slides::resolve     Chain：母版 → 版式 → 幻灯片，主题色/字体
                 └─ apex-app/slides_view/render.rs   paint_slide
                      ├─ 画布
                      ├─ 左侧缩略图
                      ├─ slide_png
                      └─ print/PDF
```

同一套 `Deck` + `paint_slide` 覆盖 `.pptx/.pptm/.potx/.potm/.ppsx/.ppsm`（`pptx.rs`）、`.ppt`（`ppt.rs`）、`.odp/.otp`（`odp.rs`）。FindX 首版只需要 `.pptx`；`.ppt` 仍保留现有文本大纲。

### 3.2 模型与继承

核心类型（简化）：

```rust
struct Deck { width: f32, height: f32, slides: Vec<Arc<Slide>>, masters: Vec<Arc<Master>> }

struct Master {
    theme: SlideTheme,               // 颜色/字体/格式方案
    map: ClrMap,                     // bg1/tx1/accent1... 映射
    background: Option<Background>,
    objects: Vec<Object>,            // 母版装饰、占位符
    title_style/body_style/other_style: ListStyle,
    layouts: Vec<Layout>,
}

struct Layout {
    objects: Vec<Object>,
    background: Option<Background>,
    map: Option<ClrMap>,
    show_master: bool,
}

struct Slide {
    master: usize, layout: usize,
    objects: Vec<Object>,
    background: Option<Background>,
    map: Option<ClrMap>,
    show_master: bool,
    hidden: bool,
    notes: Option<Notes>,
}

struct Object {
    frame: Option<Frame>,            // 未设置 = 从占位符/母版继承
    ph: Option<Placeholder>,         // 类型 + idx
    geom: Option<Geometry>,
    fill: Option<Fill>,
    line: Option<Line>,
    style: Option<StyleRefs>,        // 主题样式引用
    kind: ObjKind,                   // Shape/Picture/Group/Table/Chart/Diagram/Math/Other
}
```

继承由 `Chain` 完成：

```rust
Chain::for_slide(deck, slide)
  → master = deck.master_of(slide)
  → layout = master.layouts[slide.layout]
  → map = slide.map.or(layout.map).unwrap_or(master.map)
```

关键顺序：

| 方法 | 继承顺序 |
|---|---|
| `frame(o)` | 自身 → 版式占位符 → 母版占位符 → 默认框 |
| `geometry(o)` | 自身 → 版式 → 母版 → `rect` |
| `fill(o)` | 自身 → 版式 → 母版 → 主题样式引用（替换 `phClr`） |
| `line(o)` | 主题样式 → 母版 → 版式 → 自身（逐层 overlay） |
| `background()` | 幻灯片 → 版式 → 母版 → 主题 `bg1` |
| `decoration()` | 母版非占位符对象 → 版式非占位符对象（都在幻灯片对象之下） |

占位符匹配（`find_ph`）：

1. `idx` 相同且类型兼容；
2. `kind` 相同；
3. 标题类再退到任意标题占位符。

这条规则决定了“幻灯片里只有一个空 title 占位符”时，它也能从版式/母版拿到位置和格式。

### 3.3 绘制顺序

```rust
fn paint_slide(p, deck, slide, rect, opts) {
    let ch = Chain::for_slide(deck, slide);
    let xf = Xf::for_slide(deck, rect);

    paint_fill_rect(p, &ch, &ch.background(), rect, xf.sx, opts.wait);

    resolve::memo(|| {
        for (obj, c) in ch.decoration() {
            paint_object(p, &c, obj, xf, xf.sx, opts);
        }
        for obj in &slide.objects {
            paint_object(p, &ch, obj, xf, xf.sx, opts);
        }
    });
}
```

顺序的含义：

1. 背景（幻灯片 → 版式 → 母版 → 主题）；
2. 母版的非占位符装饰（logo、色块、页脚线）；
3. 版式的非占位符装饰；
4. 幻灯片自己的对象（按 XML 顺序，即 z-order）。

空占位符在预览模式（`opts.edit=false`）直接返回，不会出现“Click to add title”。

### 3.4 对象绘制

`paint_object` 分发：

| `ObjKind` | 处理 |
|---|---|
| `Shape { text }` | 预设/自定义几何 → 填充 → 描边 → 文本（`text_area` 按几何取文本框） |
| `Picture` | 解码、裁剪、旋转、翻转、拉伸；视频/音频画播放角标 |
| `Group` | `Xf::group` 把子对象坐标拉伸到组框，递归绘制 |
| `Table` | 列宽/行高、单元格填充/边框/合并、单元格文本；行高按文本增高 |
| `Chart` | 交给共享图表绘制器 |
| `Diagram` | 有保存图形就画，否则占位框 + 文本 |
| `Math` | 交给共享公式排版器 |
| `Other` | 有预览图就画图，否则灰色占位框 + 类型名 |

`Xf` 只做点→像素映射：

```rust
struct Xf { ox, oy, sx, sy }
Xf::for_slide(deck, rect) => sx = rect.width / deck.width, sy = rect.height / deck.height
Xf::group(parent_frame, child_frame) => 子对象坐标先按 child 缩放，再映射到 parent
```

### 3.5 文本

- `TextBody` + `ParaProps`（对齐/缩进/行距/段前段后/项目符号）+ `RunProps`（字号/粗斜/颜色/字体/大小写/字距/上下标）；
- `bodyPr`：内边距、锚点、换行、自动调整（`noAutofit`/`spAutoFit`/`normAutofit`）、竖排；
- 继承：母版标题/正文/其他样式 → 版式列表样式 → 段落自身；
- 主题字体 token（`+mj-lt`/`+mn-lt`）→ 字体方案；`ea` 东亚字体单独处理；缺字体走 fallback；
- 自动缩小：优先 `normAutofit` 的 `fontScale`/`lnSpcReduction`；没有就测量后迭代缩小，仍放不下裁切。

对 FindX 首版：字号/粗斜/颜色/对齐/换行/内边距/锚点先做；项目符号简单字符；自动缩小用保存的 `fontScale`，没有就估算；竖排/分栏后置。

### 3.6 缩略图、PNG 与 PDF

1. **左侧缩略图**：`ScrollArea::show_rows` 虚拟列表，对可见行直接 `paint_slide` 到约 190 px 宽；没有位图缓存，每帧重画可见项。
2. **PNG**：`slide_png` 用 `print::capture` 收集 `paint_slide` 的 shapes，再按目标宽度光栅化。
3. **PDF/打印**：`print_job_as` 也走 `paint_slide`，四者版式一致。

`render::Opts { wait, edit, typing }` 区分屏幕/打印/编辑；预览用默认值。

### 3.7 健壮性

| 常量 | 值 |
|---|---|
| `MAX_ROOT_CHILDREN` | 256 |
| `MAX_SLIDES` | 10,000 |
| `MAX_OBJECTS` | 10,000 |
| `MAX_PLACEHOLDERS` | 64 |
| `MAX_ANIMS` | 1,000 |
| `MAX_GROUP_DEPTH` | 64 |
| `MAX_COLS` / `MAX_CELLS` | 1,000 / 250,000 |
| `Frame::sanitize` | ±100,000 pt，宽高 ≥ 0，旋转 mod 360 |
| deck size | clamp 72–4000 pt |

这些是“坏文件不能拖死预览”的底线，PPTX 的 FindX 实现也应该照搬数值级的思想。

---

## 4. 映射到 `pptx_blocks`：具体改什么

### 4.1 模型

保持 `paragraphs`/`plain`/`para_starts` 不变，新增版式层：

```rust
pub struct Deck {
    pub width_pt: f32,
    pub height_pt: f32,
    pub slides: Vec<Slide>,
    pub plain: String,
    pub para_starts: Vec<usize>,
    /// 每个全局段落属于第几页（命中→页定位用）
    pub para_slide: Vec<usize>,
}

pub struct Slide {
    pub number: usize,
    pub paragraphs: Vec<String>,      // 派生：大纲/命中/回退
    pub layout: Option<SlideLayout>,  // 新版式；None = 回退文字流
    pub notes_of: Option<usize>,
}

pub struct SlideLayout {
    pub background: Fill,
    pub objects: Vec<SlideObject>,
}

pub enum SlideObject {
    Text {
        frame: Frame,
        paragraphs: Vec<docx_blocks::StyledParagraph>,
        anchor: VAnchor,
        inset: [f32; 4],
        autofit: Option<f32>,         // 保存的 fontScale，0..1
        placeholder: Option<PlaceholderKind>,
    },
    Shape {
        frame: Frame,
        geom: Geometry,
        fill: Option<Fill>,
        line: Option<Line>,
    },
    Picture {
        frame: Frame,
        data: Arc<[u8]>,              // 原始 PNG/JPEG，解码在渲染侧/缓存
        crop: [f32; 4],               // l/t/r/b，千分比归一
        rot: f32,
        flip_h: bool,
        flip_v: bool,
    },
    Table {
        frame: Frame,
        table: docx_blocks::TableBlock,
    },
    Group {
        frame: Frame,
        child: Frame,
        children: Vec<SlideObject>,
    },
    Placeholder {
        frame: Frame,
        label: String,                // 图表/SmartArt/公式/未知对象
    },
}
```

要点：

- `SlideLayout` 是**已解析继承后的显示列表**，渲染端不再关心母版/版式/主题；
- `paragraphs` 从 `Text` 块派生，保证现有 `render_pptx`、`deck_hits`、`deck_block_of_offset` 不破；
- `layout` 解析失败时保持 `None`，`render_pptx` 继续走现在的文字流；
- 图片先存 `Arc<[u8]>`，不要在解析模型里依赖 GPUI；解码/缓存放渲染侧或 `fetch_deck` 后处理。

### 4.2 解析顺序

1. `ppt/presentation.xml`：
   - `p:sldSz` → `width_pt/height_pt`（EMU / 12700，clamp 72–4000）；
   - `p:sldIdLst` + `ppt/_rels/presentation.xml.rels` → 真实页序（替换现在的文件名数字排序）。
2. `ppt/slideMasters/*` + rels → `ppt/theme/*`、`ppt/slideLayouts/*`。
3. `ppt/slideLayouts/*` + rels → master。
4. `ppt/slides/*` + rels → layout、notes、images、charts。
5. `ppt/theme/*`：`clrScheme`、`fontScheme`、`fmtScheme`。
6. 每页对象：`p:sp`、`p:pic`、`p:grpSp`、`p:graphicFrame`（table/chart/diagram）、`p:cxnSp`。
7. 图片：`p:pic/p:blipFill/a:blip/@r:embed` → slide rels → `ppt/media/*`。
8. 备注：`ppt/notesSlides/*` → 挂到对应页的 `notes`（现在追加成独立“页”，版式模式下应该跟随页显示）。

保留现有 `parse_slide_paragraphs` 作为纯文本兜底；版式解析失败时仍返回文字 `Deck`，不要整体报错。

### 4.3 继承解析（伪代码）

```rust
fn resolve_object(slide, layout, master, theme, obj) -> SlideObject {
    let frame = obj.frame
        .or_else(|| placeholder_source(obj, layout).and_then(|o| o.frame))
        .or_else(|| placeholder_source(obj, master).and_then(|o| o.frame))
        .unwrap_or(default_frame(slide));

    let fill = obj.fill
        .or_else(|| placeholder_source(obj, layout).and_then(|o| o.fill))
        .or_else(|| placeholder_source(obj, master).and_then(|o| o.fill))
        .or_else(|| theme_fill(obj.style));

    let geom = obj.geom
        .or_else(|| placeholder_source(obj, layout).and_then(|o| o.geom))
        .or_else(|| placeholder_source(obj, master).and_then(|o| o.geom))
        .unwrap_or(Geometry::rect());

    match &obj.kind {
        Shape(text) => SlideObject::Text {
            frame, geom,
            paragraphs: text.map(|t| resolve_text(t, obj, layout, master, theme)),
            anchor: resolve_anchor(...),
            inset: resolve_inset(...),
            autofit: resolve_autofit(...),
            placeholder: obj.ph.map(|p| p.kind),
        },
        Picture(pic) => SlideObject::Picture { frame, data: load_image(pic), crop: pic.crop, .. },
        Table(t) => SlideObject::Table { frame, table: resolve_table(t, theme) },
        Group(g) => SlideObject::Group {
            frame, child: g.child,
            children: g.children.iter().map(|c| resolve_object(..., c)).collect(),
        },
        _ => SlideObject::Placeholder { frame, label: kind.label() },
    }
}
```

占位符匹配：

```rust
fn placeholder_source<'a>(obj: &Object, objs: &'a [Object]) -> Option<&'a Object> {
    let ph = obj.ph?;
    objs.iter()
        .find(|o| o.ph.is_some_and(|p| p.idx == ph.idx && compatible(p.kind, ph.kind)))
        .or_else(|| objs.iter().find(|o| o.ph.is_some_and(|p| p.kind == ph.kind)))
        .or_else(|| if ph.kind.is_title() {
            objs.iter().find(|o| o.ph.is_some_and(|p| p.kind.is_title()))
        } else { None })
}
```

背景和装饰：

```rust
let bg = slide.background.or(layout.background).or(master.background)
    .unwrap_or(Fill::Solid(theme.color("bg1")));

let mut objects = vec![];
if slide.show_master && layout.show_master {
    objects.extend(master.objects.iter().filter(|o| o.ph.is_none()).map(resolve));
}
objects.extend(layout.objects.iter().filter(|o| o.ph.is_none()).map(resolve));
objects.extend(slide.objects.iter().map(resolve));
```

### 4.4 渲染：先 div，后 canvas

首版用 GPUI 的绝对定位 `div` + `img` + `StyledText`，因为 `rich_view` 已经在用这些：

```rust
pub fn render_pptx_slide(
    deck: &crate::pptx_blocks::Deck,
    slide_idx: usize,
    hits: &[Range<usize>],
    tokens: &FindxTokens,
    width: f32,
) -> AnyElement {
    let slide = &deck.slides[slide_idx];
    let Some(layout) = slide.layout.as_ref() else {
        return render_pptx_fallback(deck, slide_idx, hits, tokens);
    };
    let scale = width / deck.width_pt;
    let height = deck.height_pt * scale;

    let mut root = div()
        .relative()
        .w(px(width))
        .h(px(height))
        .overflow_hidden()
        .bg(fill_color(&layout.background, tokens));

    for obj in &layout.objects {
        root = root.child(render_slide_object(obj, deck, slide, scale, hits, tokens));
    }
    root.into_any_element()
}
```

对象渲染：

| 对象 | 首版做法 |
|---|---|
| `Text` | `div().absolute().left/top().w/h().overflow_hidden()`，里面用扩展后的 `render_paragraph`（见 4.5） |
| `Shape` | `div().absolute().left/top().w/h().bg(...).border_1()`；`rounded` 用 `rounded_*`；线用高度/宽度 1–2px 的 div |
| `Picture` | `img(RenderImage).w/h().object_fit(ObjectFit::Fill)`；裁剪先忽略，后续用 wrapper/overflow |
| `Table` | 复用 `rich_view::render_table`，放在 sized 容器里；列宽按 slide 比例 |
| `Group` | 递归，子坐标按 `child` 框缩放 |
| `Placeholder` | 灰色框 + 类型名（与 ApexDesk 的 `placeholder_box` 同理） |

z-order 就是 `layout.objects` 的顺序；背景/母版/版式装饰在前，幻灯片对象在后。

**为什么先 div**：

- 现有 `rich_view` 全是 div + `StyledText`，复用成本最低；
- 矩形/圆角/椭圆/线/图片/文本都能覆盖；
- 旋转、任意多边形、箭头、裁剪需要时，再把 shape 层换成 `canvas`（FindX 已有 `canvas(...)` 用法），文本仍可用 div 叠在上面。

### 4.5 文本复用与必要扩展

不要另写一套文本排版。复用 `docx_blocks::StyledParagraph/StyledRun` 和 `rich_view` 的 span/高亮逻辑，但要做两处小扩展：

1. **`StyledRun` 加 `font: Option<Arc<str>>`**（docx 可忽略；PPT 主题字体需要）；
2. **`render_paragraph` 增加一个带样式的变体**：

```rust
pub struct ParagraphBoxStyle {
    pub base_px: f32,      // 该框的基准字号（PPT 按 pt*scale）
    pub max_px: f32,       // 不再套 docx 的 2.2*BASE_PX 上限
    pub width: f32,
    pub line_height: f32,
    pub align: Align,
    pub clip: bool,
}

fn render_paragraph_with(
    p: &StyledParagraph,
    plain_start: usize,
    hits: &[Range<usize>],
    tokens: &FindxTokens,
    style: ParagraphBoxStyle,
) -> AnyElement
```

docx 继续用默认值；PPT 文本用 `size_pt * scale * 4/3` 作为 `base_px`，不套 docx 的标题字号映射。这样标题 40pt 不会被压成 35px。

文本换行/锚点：

- 框 `div` 设置 `w/h`、`overflow_hidden`、`px/py`（从 `inset` 换算）；
- 锚点用 `flex` 的 `justify_content`/`items_*` 或上下 padding；
- 自动缩小：优先 `autofit` 保存的 `fontScale`；没有就按文本长度/框高估算一次；
- 竖排、分栏首版不做。

### 4.6 命中与导航

- 保留 `plain`/`para_starts`；
- 新增 `para_slide: Vec<usize>`，`deck_block_of_offset` 不再每次遍历所有页；
- 版式模式下，`Text` 对象里每个 `StyledParagraph` 仍对应全局段落，`render_paragraph_with` 接收 `plain_start`，高亮照旧；
- “大纲/版式”开关：`layout: Some` 时默认版式，按钮切回 `render_pptx` 文字流；`None` 时直接文字流；
- 备注：`notes_of` 不再作为独立页插到末尾，版式模式下显示在当前页下方（或右侧），大纲模式保持现状。

---

## 5. 分阶段落地

### P0（3–5 天）：骨架与继承

- `Deck` 加 `width_pt/height_pt/para_slide`；
- `Slide` 加 `layout: Option<SlideLayout>`；
- 解析 `presentation.xml` 的 `sldSz`/`sldIdLst`；
- 解析 `slideMasters`/`slideLayouts`/`theme`，实现 `Chain` 的 `frame/fill/line/background/decoration`；
- `SlideObject` 先只做 `Text`/`Shape`（矩形/圆角/椭圆/线）/`Placeholder`；
- `render_pptx_slide` 用绝对定位 div 画背景、母版/版式装饰、占位符文本框；
- 保留 `render_pptx` 作为“大纲”模式；解析失败自动回退。

验收：4:3/16:9 封面页能看出背景色、logo、标题位置；纯文字大纲不回归；命中仍可跳转。

### P1（1–2 周）：形状、图片、文本

- 形状填充/描边/虚线/箭头（常用预设）；
- 图片 `ppt/media` + `srcRect` 裁剪 + 旋转/翻转（旋转可先跳过或用 canvas）；
- 文本 run 样式/字体/主题色/自动缩小/项目符号；
- 组合 `p:grpSp`；
- 隐藏页标记；
- 页级懒解析：只解析当前页依赖，避免大 deck 卡首屏。

验收：母版带 logo、图片封面、中文标题、两栏正文的 deck 能“一眼认出”。

### P2（1 周）：表格、备注、缩略图

- 表格 `a:tbl` → `TableBlock` + `render_table`；
- 备注跟随页；
- 左侧/底部缩略图条：`uniform_list` 只画可见页，直接 `render_pptx_slide` 缩到 160–200px；
- 命中定位/滚动；
- “版式/大纲”按钮。

### P3（按需）：复杂对象

- 图表：灰色占位 + 标题/类型（先不做数据绘制）；
- SmartArt：占位 + 文本；
- 公式：占位/纯文本；
- 旋转/任意多边形/箭头：必要时把 shape 层换 `canvas`；
- 列表/悬停缩略图：可选读 `docProps/thumbnail.jpeg`（仅快图，不是主预览；docx/xlsx 已有完整预览，不需要）。

---

## 6. 预算、安全、性能

| 项 | 建议 |
|---|---|
| 文件上限 | 沿用 64 MiB；超过回退文字/系统版式 |
| 单页 XML | 8 MiB（现状），版式解析可单独设 16 MiB |
| 对象数 | 每页 ≤ 2,000（预览），超过截断并标记 |
| 组合深度 | ≤ 32 |
| 图片 | 单张 ≤ 24 MiB / 50 MP；解码失败占位 |
| 文本 | 单页 ≤ 200,000 字符；超过截断 |
| frame | `sanitize`：非有限值归零，±100,000 pt，宽高 ≥ 0，旋转 mod 360 |
| 页数 | 预览只解析当前页依赖；大纲可全量 |
| 线程 | 解析在 `fetch_deck` 的后台线程；渲染在 UI 线程但只画当前页/可见缩略图 |
| 安全 | 不执行宏、不解析外链、不自动播放媒体、不启动 Office；zip/图片/文本都有上限 |

性能目标：

- 首屏解析 + 渲染 p50 < 80 ms（960px 宽）；
- p95 < 250 ms；
- 100 页 deck 打开不解析全部页；
- 缩略图条只画可见项，滚动不掉帧。

---

## 7. 验收

### 7.1 不回归

- `docx_blocks`/`xlsx_blocks` 现有测试全绿；
- `pptx_blocks::parse` 现有文本/备注/命中测试全绿；
- `render_pptx` 大纲模式输出不变；
- `.ppt` 仍走 `parse_ppt` 文本大纲；
- `system_preview` 仍默认关闭，按钮可切系统版式。

### 7.2 新版式

语料至少 30 份：

- 4:3/16:9；
- 纯图片封面（当前会被 `paragraphs.is_empty()` 丢掉，必须能显示）；
- 母版 logo/色块/页脚；
- 中文主题字体 + 中英混排；
- 图片/表格/两栏/项目符号；
- 隐藏页/备注；
- 损坏/超大/加密（回退，不崩）。

视觉检查：

- 背景色、主色、logo 位置、标题位置与 PowerPoint 截图一致或接近；
- 图片区域覆盖正确；
- 文本不溢出框（允许裁切）；
- 图表/SmartArt/公式有占位，不空白。

### 7.3 命中

- 版式模式下，搜索结果仍能定位到页/段并高亮；
- “大纲/版式”切换后滚动位置合理；
- 备注命中能跳到对应页。

---

## 8. 不建议做的事

1. **新建 `PptxPreview` 栈**：`pptx_blocks` 已经是模型层，扩展它，不要复制一套。
2. **换文本引擎/引入 `tiny-skia`**：首版 GPUI div/img/`StyledText` 足够；需要旋转/多边形再上 `canvas`。
3. **复刻 ApexDesk 完整编辑器**：动画、切换、媒体、图表、SmartArt、公式、编辑、保存都不需要。
4. **Office 自动化 / LibreOffice 转换**：默认路径是自渲染；系统版式已是可选按钮。
5. **把 `docProps/thumbnail` 当主预览**：最多做列表/悬停快图；docx/xlsx 已有完整预览，更不需要。
6. **复制 PolyForm 代码**：只读参考，按 OOXML 规范重写。
7. **丢掉文字大纲**：它仍然是搜索命中、纯文字页、解析失败时的可靠兜底。

---

## 9. 代码位置

| 主题 | ApexDesk | FindX |
|---|---|---|
| PPTX 读取 | `crates/apex-io/src/pptx.rs`、`pptx_shape.rs`、`pptx_text.rs`、`pptx_fill.rs` | `crates/findx2-gui-native/src/pptx_blocks.rs` |
| 幻灯片模型 | `crates/apex-slides/src/{lib,object,text,fill,table,color}.rs` | `pptx_blocks::{Deck,Slide,SlideLayout,SlideObject}`（新增） |
| 继承解析 | `crates/apex-slides/src/resolve.rs` | `pptx_blocks::resolve`（新增） |
| 绘制 | `crates/apex-app/src/slides_view/render.rs` | `crates/findx2-gui-native/src/ui/rich_view.rs`（新增 `render_pptx_slide`） |
| 文本 | `crates/apex-app/src/slides_view/text.rs` | `docx_blocks::{StyledParagraph,StyledRun}` + `rich_view::render_paragraph`（扩展） |
| 表格 | `crates/apex-slides/src/table.rs` | `docx_blocks::TableBlock` + `rich_view::render_table` |
| 缩略图 | `crates/apex-app/src/slides_view/handouts.rs` 的 `slide_png` | 版式模式直接缩到 160–200px 画；PNG 导出后续 |
| 系统版式 | 无（自渲染） | `office_host.rs`（保留为可选按钮） |
| 预览调度 | `apex-app` | `main_window::{fetch_deck, deck_hits, deck_block_of_offset}` |
| 命中 | `HitTarget::Slide`（新框架预留） | `Deck.para_starts` + 新增 `para_slide` |

---

## 10. 一页结论

- 我们已经有 docx/xlsx/pptx 的自渲染预览；PPTX 缺的不是“预览”，是“版式”。
- 正确做法不是另起 `PptxPreview` 或加文件缩略图，而是：**扩展 `pptx_blocks::Slide`，加 `layout: SlideLayout`，在 `rich_view` 加 `render_pptx_slide`，复用 `StyledParagraph`/`TableBlock`/`render_paragraph`。**
- ApexDesk 的可借点：模型→继承→绘制的分层、`Chain` 的占位符/主题/母版解析、`paint_slide` 的顺序、`Xf` 缩放、缩略图虚拟列表、`Frame::sanitize`/对象上限、未知对象降级。
- 不借：完整编辑器、动画/图表/公式实现、Office 自动化、PolyForm 代码。
- 首版先做骨架（P0）：尺寸/页序/主题/母版/版式/背景/装饰/占位符 frame + 绝对定位文本；形状/图片/表格随后。这样风险最低，也最符合我们现有 `*_blocks` + `rich_view` 的做法。
