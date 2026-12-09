# xdoc-gpui

用 [GPUI](https://crates.io/crates/gpui-kit) 渲染文档：`docx` / `markdown` / `pptx` / `xlsx`。
数据和命中区间来自 [`xdoc-model`](../xdoc-model)，本库只负责**画**。

零业务依赖 —— 不碰 IPC、搜索、会话、设置。宿主要提供的只有两样：

1. **配色**：[`DocTheme`]（10 个颜色）
2. **图片解码**：[`ImageProvider`]（三态：Ready / Pending / Failed）

其余排版（字号、行高、缩进、表格网格尺寸、幻灯片标题条）都是组件自身的视觉设计，内置常量。

## 快速开始

```bash
# 打开一个 docx（不需要 FindX，也不需要任何业务后端）
cargo run -p xdoc-gpui --example docx_view -- D:\docs\报告.docx
```

```rust
use xdoc_gpui::{render_docx, DocTheme, NoImages};

let theme = DocTheme::default();
let elements = render_docx(&doc, &hit_ranges, None, &theme, &NoImages);
// elements: Vec<AnyElement>，塞进任意滚动容器
```

## 作为依赖使用（三种方式都支持）

```toml
# 1) 同仓 path 依赖（FindX 自己就是这么用的）
xdoc-gpui = { path = "../xdoc-gpui" }

# 2) git 依赖（跨仓库、不发布也能用）
xdoc-gpui = { git = "https://github.com/chaojimct/findx", rev = "<commit>" }

# 3) crates.io（需要 xdoc-model 与 xdoc-gpui 同时发布）
xdoc-gpui = "0.1"
```

> **版本硬约束**：本库把 `gpui-kit` 精确锁在 `=0.9.1`。
> 宿主的 `gpui-kit` 必须**同版本**，否则 `Hsla` / `AnyElement` / `ScrollHandle`
> 会因版本不同被 Rust 视为不同类型，无法混用。

## API

| 函数 | 说明 |
|---|---|
| `render_docx(doc, hits, focus, theme, images) -> Vec<AnyElement>` | 整篇 docx（长文建议按块） |
| `render_docx_block(doc, index, hits, theme, images) -> AnyElement` | 单块（配合虚拟滚动） |
| `render_pptx(deck, hits, theme) -> Vec<AnyElement>` | 幻灯片：每页标题条 + 段落流 |
| `render_sheet(book, theme, selected, vscroll, hscroll, hit_words, popup_close, popup_max_h, on_select_cell) -> AnyElement` | 表格：虚拟滚动 + 选中格 + 命中格子 + 列头菜单 |
| `render_md(doc, hits, theme) -> Vec<AnyElement>` | 整篇 markdown |
| `render_md_block(doc, ix, hits, theme) -> AnyElement` | 单个 markdown 块 |

`hits` 是 `xdoc_model` 的 `plain` 字节区间（`&[Range<usize>]`），由宿主的搜索引擎给出；
本库负责把它映射到块/段落内的文本范围并高亮。

**布局常量**：`SHEET_CELL_W` / `SHEET_GUTTER_W`（表格列宽、行号槽宽）导出，
宿主做"滚动到命中格"时要用它算横向偏移。

## DocTheme 字段

| 字段 | 用途 |
|---|---|
| `text_primary` / `text_secondary` / `text_tertiary` | 正文 / 次要 / 弱化文字 |
| `border` / `border_soft` | 表格外框 / 细分隔线 |
| `surface_raised` | 卡片底（单元格、图片占位背景） |
| `accent` | 链接、列表标记 |
| `hit_bg` / `hit_fg` | 命中底色 / 命中字色 |
| `row_selected` | 表格选中行底色 |

`DocTheme::default()` 是中性的浅色值，方便一行跑起来。

## ImageProvider

```rust
pub enum ImageState {
    Ready(Arc<RenderImage>),  // 已解码，直接贴
    Pending,                  // 后台解码中：画同尺寸占位（避免滚动被大图卡住）
    Failed,                   // 失败/超预算：画占位 + alt 文本
}
pub trait ImageProvider {
    fn image(&self, key: u64, bytes: &[u8]) -> ImageState;
}
```

`bytes` 是文档里内嵌的原始图片字节（PNG/JPEG/WMF/EMF…），`key` 是解析期算好的内容指纹。
**解码与缓存属于宿主资产**：FindX 有自己的异步解码器、像素预算和 Windows 图元栅格化，
所以这层做成 trait 而不是内置。只想先看排版的话用 [`NoImages`]（全部占位）。

## 不在本库范围

- 预览外壳：文件头、系统版式切换、上下页、命中编号列表（与宿主搜索/IPC 强耦合）
- 图片解码调度、缓存、EMF→PNG 栅格化
- 搜索结果联动、滚动同步到选中行
- 分页渲染、文本绕排、图表/SmartArt/公式/动画（`xdoc-model` 也不支持）

## 还原度

渲染口径与 `xdoc-model` 的解析边界一致，详见各模块文档。要点：

- **docx**：标题/粗斜体/下划线/字号颜色/对齐缩进/段前后距/表格/列表/内嵌图片 ✓；分页、文本绕排 ✗
- **markdown**：标题/段落/列表/引用/代码块/表格 ✓
- **pptx**：每页标题条 + 段落流 + 命中 ✓；绝对坐标版式模型在 `xdoc-model` 里，本库暂按流式渲染
- **xlsx**：虚拟滚动表格 + 命中格 + 合并区 ✓（列头/行号固定）

## 迁移历史

渲染器原在 FindX 的 `findx2-gui-native/src/ui/rich_view.rs`（1055 行）。
抽出时**一行布局代码都没改**，只把两个宿主依赖换成注入：`FindxTokens → DocTheme`、
`async_image → ImageProvider`。FindX 侧现在只剩 130 行薄壳（主题映射 + 图片转发），
对外签名保持不变，调用点零改动。
