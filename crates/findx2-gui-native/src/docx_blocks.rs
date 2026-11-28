//! docx 富文本块模型（管线 A'）：rdocx 解析 → 统一块模型 → GPUI 流式渲染。
//!
//! 与 md（`markdown_blocks`）共用同一套渲染器：块类型、run 样式、对齐、缩进。
//! 零外部进程：不启动 Word，不转 PDF，不转图——纯 Rust 解析，进程内自绘。
//!
//! 还原度边界（实测口径）：标题/段落/粗体/斜体/下划线/字号/颜色/对齐/缩进/
//! 段前后距/表格/列表 ✓；分页、浮动图、文本框、复杂样式继承 ✗。

use rdocx::Document;
use std::io::Read as _;

/// 段落对齐（Word `w:jc`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
    Both,
}

/// 单个文本 run 的样式。
#[derive(Debug, Clone, PartialEq)]
pub struct StyledRun {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    /// 删除线（w:strike）。
    pub strike: bool,
    /// 字号（pt）。Word 内部用半磅，这里换算成 pt。
    pub size_pt: f32,
    /// 文本颜色（RGB），None = 主题默认。
    pub color: Option<u32>,
}

impl StyledRun {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            size_pt: 0.0,
            color: None,
        }
    }
}

/// 表格单元格（内部是段落列表，支持多段）。
#[derive(Debug, Clone, Default)]
pub struct TableCell {
    pub paragraphs: Vec<StyledParagraph>,
    /// 跨列数（gridSpan），1 = 不跨。
    pub colspan: usize,
    /// 单元格底色（RGB），None = 无底纹。
    pub shading: Option<u32>,
}

/// 表格（行列 + 列宽比例）。
#[derive(Debug, Clone, Default)]
pub struct TableBlock {
    pub rows: Vec<Vec<TableCell>>,
    /// 每列相对宽度（按首行或网格列数归一），空 = 均分。
    pub col_weights: Vec<f32>,
}

/// 段落（run 列表 + 版式属性）。
#[derive(Debug, Clone, Default)]
pub struct StyledParagraph {
    pub runs: Vec<StyledRun>,
    pub align: Align,
    /// 左缩进（pt）。
    pub indent_left: f32,
    /// 首行缩进（pt，负值为悬挂缩进）。
    pub indent_first: f32,
    /// 段前距（pt）。
    pub space_before: f32,
    /// 段后距（pt）。
    pub space_after: f32,
    /// 行距倍数（1.0 = 单倍）；0 = 默认。
    pub line_spacing: f32,
    /// 列表层级（Some = 列表项，0 起）。
    pub list_level: Option<u8>,
    /// 列表是否有序（Word 编号 vs 项目符号）。
    pub list_ordered: bool,
    /// 列表项标签（Word 自动编号渲染值，如 "1." / "•"）；None = 无。
    pub list_label: Option<String>,
    /// 标题级别（1..=6，Some = 标题）。
    pub heading: Option<u8>,
}

impl StyledParagraph {
    /// 段落纯文本（用于命中区间计算与空段判断）。
    pub fn text(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }
    pub fn is_empty(&self) -> bool {
        self.runs.iter().all(|r| r.text.trim().is_empty())
    }
}

/// 文档块（段落或表格，按文档顺序）。
#[derive(Debug, Clone)]
pub enum DocxBlock {
    Paragraph(StyledParagraph),
    Table(TableBlock),
    /// 分区标题（页眉/脚注/批注/文本框…），本身不参与命中文本。
    Section(String),
}

/// 解析后的 docx 文档。
#[derive(Debug, Clone, Default)]
pub struct DocxDoc {
    pub blocks: Vec<DocxBlock>,
    /// 全文纯文本（块之间用 `\n` 分隔，供命中区间映射）。
    pub plain: String,
    /// 每块在 `plain` 中的字节起点。
    pub block_starts: Vec<usize>,
}

impl DocxDoc {
    /// plain 字节偏移落在第几个块（命中→块 的滚动定位用）。
    /// 返回 Some(block_index)；越界返回最后一个块。
    pub fn block_of_offset(&self, off: usize) -> Option<usize> {
        if self.blocks.is_empty() {
            return None;
        }
        match self.block_starts.binary_search(&off) {
            Ok(i) => Some(i),
            Err(0) => Some(0),
            Err(i) => Some(i - 1),
        }
    }

    /// 粗略估算平均块高（px），给虚拟列表做「统一高度提示」。
    ///
    /// GPUI 的高变高列表把**未测量**项按 0 高处理，几千块的文档在跳转/滚动条上
    /// 会完全失真（跳到底部变成跳回顶部、滑块比例随渲染不断变化）。给一个接近
    /// 实际均值的提示后：项索引↔像素的换算有据可依，滚动条比例首帧即正确，
    /// 跳转用 `scroll_to(item_ix)` 直接锚定块号，不依赖估算像素。
    ///
    /// 口径：正文宽约 700px、基准字号 16px、中文按 2 个宽度单位。
    pub fn avg_block_height(&self) -> f32 {
        if self.blocks.is_empty() {
            return 40.0;
        }
        const LINE_UNITS: f32 = 80.0;
        let mut total = 0.0f32;
        for b in &self.blocks {
            match b {
                DocxBlock::Paragraph(p) => {
                    let units: f32 = p
                        .text()
                        .chars()
                        .map(|c| if c.is_ascii() { 1.0 } else { 2.0 })
                        .sum();
                    let lines = (units / LINE_UNITS).ceil().max(1.0);
                    let font = match p.heading {
                        Some(1) => 30.0,
                        Some(2) => 25.0,
                        Some(3) => 21.0,
                        Some(4) => 18.5,
                        Some(5) => 17.0,
                        Some(_) => 16.0,
                        None => {
                            let m = p.runs.iter().map(|r| r.size_pt).fold(0.0f32, f32::max);
                            if m > 0.0 {
                                (m * 4.0 / 3.0).clamp(12.0, 36.0)
                            } else {
                                16.0
                            }
                        }
                    };
                    let spacing = (p.space_before + p.space_after) * 4.0 / 3.0;
                    total += lines * font * 1.5 * p.line_spacing.max(1.0) + spacing + 4.0;
                }
                // 表格行普遍比正文行高（内边距 + 单元格多段），按每行 34px 估。
                DocxBlock::Table(t) => total += t.rows.len() as f32 * 34.0 + 8.0,
                DocxBlock::Section(_) => total += 32.0,
            }
        }
        (total / self.blocks.len() as f32).clamp(24.0, 240.0)
    }

}



// ---------------------------------------------------------------------------
// 正文之外的文字（页眉页脚 / 脚注尾注 / 批注 / 文本框）
//
// 索引侧一直收这些 part（内容检索能搜到），预览此前只看正文 → 命中在
// 页眉/脚注里就会出现「结果列表有、正文 0 高亮」。这里把它们作为带分区
// 标题的块追加到模型末尾，命中/跳转/高亮就与正文同一套坐标。
// ---------------------------------------------------------------------------

/// 收集某个 XML part 的段落文本（按 `<w:p>` 分段）。
fn collect_part_paragraphs(
    zip: &mut zip::ZipArchive<std::fs::File>,
    name: &str,
    out: &mut Vec<String>,
) {
    let Ok(mut f) = zip.by_name(name) else { return };
    if f.size() > 256 * 1024 * 1024 {
        return;
    }
    let mut xml = String::new();
    if f.read_to_string(&mut xml).is_err() {
        return;
    }
    drop(f);
    paragraphs_of_xml(&xml, false, out);
}

/// 提取 `<w:p>` 文本；`only_textbox = true` 时只取 `<w:txbxContent>` 内。
fn paragraphs_of_xml(xml: &str, only_textbox: bool, out: &mut Vec<String>) {
    use quick_xml::events::Event;
    use quick_xml::reader::Reader;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut cur = String::new();
    let mut in_text = false;
    let mut box_depth = 0i32;
    let mut in_para = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "txbxContent" => box_depth += 1,
                "p" => {
                    in_para = true;
                    cur.clear();
                }
                "t" => in_text = true,
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "t" => in_text = false,
                "p" => {
                    if in_para {
                        let t = cur.split_whitespace().collect::<Vec<_>>().join(" ");
                        let keep = !only_textbox || box_depth > 0;
                        if keep && !t.is_empty() {
                            out.push(t);
                        }
                        in_para = false;
                    }
                }
                "txbxContent" => {
                    box_depth -= 1;
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_text => {
                let raw = e.into_inner();
                let s = quick_xml::escape::unescape(raw.as_ref())
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| raw.into_owned());
                cur.push_str(&s);
            }
            Ok(Event::GeneralRef(r)) if in_text => {
                let name = r.into_inner();
                let raw = format!("&{};", name);
                if let Ok(s) = quick_xml::escape::unescape(&raw) {
                    cur.push_str(&s);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
}

fn push_section(
    doc: &mut DocxDoc,
    plain: &mut String,
    label: &str,
    paras: &[String],
) {
    if paras.is_empty() {
        return;
    }
    doc.block_starts.push(plain.len());
    doc.blocks.push(DocxBlock::Section(label.to_string()));
    for p in paras {
        let para = StyledParagraph {
            runs: vec![StyledRun::plain(p.clone())],
            ..Default::default()
        };
        doc.block_starts.push(plain.len());
        plain.push_str(p);
        plain.push('\n');
        doc.blocks.push(DocxBlock::Paragraph(para));
    }
}

/// 把 docx 的页眉页脚 / 脚注尾注 / 批注 / 文本框追加到模型末尾。
fn append_extra_sections(doc: &mut DocxDoc, path: &str) {
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return;
    };
    let mut names: Vec<String> = zip
        .file_names()
        .filter_map(|n| n.ok())
        .map(|s| s.to_string())
        .collect();
    names.sort();

    let mut plain = std::mem::take(&mut doc.plain);

    // 页眉页脚：一个分区里按 part 顺序铺开。
    let mut hf: Vec<String> = Vec::new();
    for n in &names {
        if n.starts_with("word/header") || n.starts_with("word/footer") {
            collect_part_paragraphs(&mut zip, n, &mut hf);
        }
    }
    push_section(doc, &mut plain, "页眉 / 页脚", &hf);

    for (label, prefix) in [
        ("脚注", "word/footnotes"),
        ("尾注", "word/endnotes"),
        ("批注", "word/comments"),
    ] {
        let mut v: Vec<String> = Vec::new();
        for n in &names {
            if n.starts_with(prefix) {
                collect_part_paragraphs(&mut zip, n, &mut v);
            }
        }
        push_section(doc, &mut plain, label, &v);
    }

    // 文本框：正文里的 txbxContent（rdocx body_items 不含）。
    let mut tb: Vec<String> = Vec::new();
    if let Some(name) = names.iter().find(|n| n.as_str() == "word/document.xml") {
        if let Ok(mut f) = zip.by_name(name) {
            let mut xml = String::new();
            if f.read_to_string(&mut xml).is_ok() {
                drop(f);
                paragraphs_of_xml(&xml, true, &mut tb);
            }
        }
    }
    push_section(doc, &mut plain, "文本框", &tb);

    doc.plain = plain;
}

/// 解析 docx。失败返回 Err（调用方降级文字摘录）。
pub fn parse(path: &str) -> Result<DocxDoc, String> {
    let doc = Document::open(path).map_err(|e| format!("docx 解析失败: {e}"))?;
    let mut out = parse_document(&doc)?;
    append_extra_sections(&mut out, path);
    Ok(out)
}

/// 从字节解析 docx（供老 .doc 转 docx 后复用同一套块模型）。
pub fn parse_bytes(raw: &[u8]) -> Result<DocxDoc, String> {
    let doc = Document::from_bytes(raw).map_err(|e| format!("docx 解析失败: {e}"))?;
    parse_document(&doc)
}

/// 老式 .doc（Word 97-2003）：rwml 纯 Rust 解析 → 直接把 `DocModel` 映射成
/// 我们的块模型（段落、run 样式、表格、标题、列表），不再绕 `to_docx()` 重新
/// 打包 OOXML 再解一遍（省 ~0.5s / 十几 MB 中间分配）。
pub fn parse_legacy_doc(path: &str) -> Result<DocxDoc, String> {
    let t0 = std::time::Instant::now();
    let raw = std::fs::read(path).map_err(|e| e.to_string())?;
    let legacy = rwml::Document::open(&raw).map_err(|e| format!("doc 解析失败: {e}"))?;
    let model = legacy.model();

    let mut out = DocxDoc::default();
    let mut plain = String::new();
    for block in &model.blocks {
        match block {
            rwml::Block::Paragraph(p) => {
                let para = convert_rwml_paragraph(p);
                if para.is_empty() {
                    continue;
                }
                out.block_starts.push(plain.len());
                plain.push_str(&para.text());
                plain.push('\n');
                out.blocks.push(DocxBlock::Paragraph(para));
            }
            rwml::Block::Table(t) => {
                let table = convert_rwml_table(t);
                if table.rows.is_empty() {
                    continue;
                }
                out.block_starts.push(plain.len());
                for row in &table.rows {
                    for cell in row {
                        for p in &cell.paragraphs {
                            plain.push_str(&p.text());
                            plain.push(' ');
                        }
                    }
                    plain.push('\n');
                }
                out.blocks.push(DocxBlock::Table(table));
            }
            // 图片/图表暂不渲染；分页/分节忽略（连续视图）。
            rwml::Block::Image(_) | rwml::Block::Chart(_) => {}
            rwml::Block::PageBreak | rwml::Block::SectionBreak(_) => {}
        }
    }
    // 正文之外：页眉页脚 / 脚注尾注 / 批注 / 文本框（索引侧已包含，
    // 预览也要能看到，否则命中与正文对不上）。
    let mut hf_texts: Vec<String> = Vec::new();
    for hf in legacy.header_footers() {
        let t = hf.text.trim();
        if !t.is_empty() && !hf_texts.iter().any(|x| x == t) {
            hf_texts.push(t.to_string());
        }
    }
    for (label, text) in [
        ("页眉 / 页脚", hf_texts.join("\n")),
        ("脚注", legacy.footnote_text()),
        ("尾注", legacy.endnote_text()),
        ("批注", legacy.annotation_text()),
        ("文本框", legacy.text_box_text()),
    ] {
        let paras: Vec<String> = text
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        push_section(&mut out, &mut plain, label, &paras);
    }

    if out.blocks.is_empty() {
        return Err("doc 没有可显示的文本".into());
    }
    out.plain = plain;
    {
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "[doc] {} blocks={} plain={}B in {:?}",
            path,
            out.blocks.len(),
            out.plain.len(),
            t0.elapsed()
        );
    }
    Ok(out)
}

/// rwml 段落 → 我们自己的段落模型（run 样式、对齐、标题、列表、间距）。
fn convert_rwml_paragraph(p: &rwml::Paragraph) -> StyledParagraph {
    let mut sp = StyledParagraph {
        align: match p.props.align {
            rwml::Align::Left => Align::Left,
            rwml::Align::Center => Align::Center,
            rwml::Align::Right => Align::Right,
            rwml::Align::Justify => Align::Both,
        },
        heading: p.props.heading_level.map(|l| l.clamp(1, 6)),
        ..Default::default()
    };
    if let Some(list) = p.props.list.as_ref() {
        sp.list_level = Some(list.level.min(8));
        sp.list_ordered = list.ordered;
        let label = list.label.trim();
        sp.list_label = Some(if label.is_empty() {
            if list.ordered { String::new() } else { "•".to_string() }
        } else {
            label.to_string()
        });
    }
    if let Some(v) = p.props.spacing.before_pt {
        sp.space_before = v.max(0.0);
    }
    if let Some(v) = p.props.spacing.after_pt {
        sp.space_after = v.max(0.0);
    }
    if let Some(v) = p.props.spacing.line_pct {
        sp.line_spacing = v;
    }
    if let Some(v) = p.props.indent.left_pt {
        sp.indent_left = v;
    }
    if let Some(v) = p.props.indent.first_line_pt {
        sp.indent_first = v;
    }
    sp.runs = p
        .runs
        .iter()
        .filter(|r| !r.text.is_empty())
        .map(|r| StyledRun {
            text: r.text.clone(),
            bold: r.props.bold,
            italic: r.props.italic,
            underline: r.props.underline,
            strike: r.props.strike,
            size_pt: r
                .props
                .size_half_pt
                .map(|h| h as f32 / 2.0)
                .unwrap_or(0.0),
            color: r
                .props
                .color
                .as_ref()
                .map(|c| ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32),
        })
        .collect();
    sp
}

fn convert_rwml_table(t: &rwml::Table) -> TableBlock {
    let mut rows = Vec::new();
    for row in &t.rows {
        let mut cells = Vec::new();
        for cell in &row.cells {
            let paragraphs: Vec<StyledParagraph> = cell
                .blocks
                .iter()
                .filter_map(|b| match b {
                    rwml::Block::Paragraph(p) => Some(convert_rwml_paragraph(p)),
                    _ => None,
                })
                .collect();
            cells.push(TableCell {
                paragraphs,
                colspan: cell.col_span.max(1) as usize,
                shading: cell
                    .shading
                    .as_ref()
                    .map(|c| ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32),
            });
        }
        rows.push(cells);
    }
    TableBlock {
        rows,
        col_weights: t.col_widths_pct.clone(),
    }
}

fn parse_document(doc: &Document) -> Result<DocxDoc, String> {
    let mut out = DocxDoc::default();
    let mut plain = String::new();
    // 列表编号计数：不同 numId 各自一套；遇见正文段落清空（编号重新开始）。
    let mut list_counters: std::collections::HashMap<(u32, u32), u32> =
        std::collections::HashMap::new();
    let mut last_num: Option<u32> = None;
    for item in doc.body_items() {
        match item {
            rdocx::BodyItemRef::Paragraph(p) => {
                let para = convert_paragraph(doc, &p, &mut list_counters, &mut last_num);
                if para.is_empty() {
                    continue;
                }
                out.block_starts.push(plain.len());
                plain.push_str(&para.text());
                plain.push('\n');
                out.blocks.push(DocxBlock::Paragraph(para));
            }
            rdocx::BodyItemRef::Table(t) => {
                last_num = None;
                list_counters.clear();
                let table = convert_table(doc, &t);
                if table.rows.is_empty() {
                    continue;
                }
                out.block_starts.push(plain.len());
                for row in &table.rows {
                    for cell in row {
                        for p in &cell.paragraphs {
                            plain.push_str(&p.text());
                            plain.push('\t');
                        }
                    }
                    plain.push('\n');
                }
                out.blocks.push(DocxBlock::Table(table));
            }
            _ => {}
        }
    }
    out.plain = plain;
    Ok(out)
}

fn convert_paragraph(
    doc: &Document,
    p: &rdocx::ParagraphRef<'_>,
    list_counters: &mut std::collections::HashMap<(u32, u32), u32>,
    last_num: &mut Option<u32>,
) -> StyledParagraph {
    let ppr = doc.effective_paragraph_properties(p);
    let mut para = StyledParagraph {
        align: convert_align(ppr.jc),
        indent_left: twips_to_pt(ppr.ind_left),
        indent_first: twips_to_pt(ppr.ind_first_line),
        space_before: twips_to_pt(ppr.space_before),
        space_after: twips_to_pt(ppr.space_after),
        line_spacing: line_spacing_factor(ppr.line_spacing, ppr.line_rule.as_deref()),
        heading: heading_level(ppr.outline_lvl, ppr.style_id.as_deref()),
        list_level: ppr.num_ilvl.map(|v| v as u8),
        list_ordered: false,
        ..Default::default()
    };

    // 自动编号：numId + ilvl → numbering.xml 的层级定义（项目符号/编号）。
    if let (Some(num_id), Some(ilvl)) = (ppr.num_id, ppr.num_ilvl) {
        let level = ilvl as u32;
        if *last_num != Some(num_id) {
            list_counters.retain(|(n, _), _| *n != num_id);
        }
        *last_num = Some(num_id);
        let lvl = doc.numbering_level(num_id, level);
        let is_bullet = matches!(
            lvl.as_ref().map(|l| l.format),
            Some(rdocx::NumberingFormat::Bullet)
        );
        para.list_level = Some(level as u8);
        para.list_ordered = !is_bullet;
        let label = if is_bullet {
            lvl.as_ref()
                .and_then(|l| l.level_text)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "•".to_string())
        } else {
            let start = lvl.as_ref().map(|l| l.start).unwrap_or(1);
            let n = {
                let c = list_counters.entry((num_id, level)).or_insert(start);
                let n = *c;
                *c += 1;
                n
            };
            // 更深层级重新计数
            list_counters.retain(|(nid, l), _| !(*nid == num_id && *l > level));
            match lvl.as_ref().and_then(|l| l.level_text) {
                Some(t) if t.contains('%') => {
                    substitute_level_text(t, num_id, level, n, list_counters, start)
                }
                _ => format!("{n}."),
            }
        };
        para.list_label = Some(label);
    } else {
        *last_num = None;
        list_counters.clear();
    }
    for r in p.runs() {
        let rpr = doc.effective_run_properties(p, &r);
        let text = r.text();
        if text.is_empty() {
            continue;
        }
        para.runs.push(StyledRun {
            text,
            bold: rpr.bold.unwrap_or(false),
            italic: rpr.italic.unwrap_or(false),
            underline: rpr.underline.is_some(),
            strike: rpr.strike.unwrap_or(false),
            size_pt: rpr
                .sz
                .as_ref()
                .map(|h| h.0 as f32 / 2.0)
                .unwrap_or(0.0),
            color: rpr.color.as_deref().and_then(parse_hex_color),
        });
    }
    para
}


/// `%1.` 之类的编号模板 → 实际标签（`%k` 用第 k 层计数，缺省 start）。
fn substitute_level_text(
    template: &str,
    num_id: u32,
    level: u32,
    current: u32,
    counters: &std::collections::HashMap<(u32, u32), u32>,
    start: u32,
) -> String {
    let mut out = String::with_capacity(template.len() + 4);
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            if let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                chars.next();
                let idx = d.saturating_sub(1);
                let v = if idx == level {
                    current
                } else {
                    counters.get(&(num_id, idx)).copied().unwrap_or(start)
                };
                out.push_str(&v.to_string());
                continue;
            }
        }
        out.push(c);
    }
    out
}

fn convert_table(doc: &Document, t: &rdocx::TableRef<'_>) -> TableBlock {
    let rows_n = t.row_count();
    let grid_cols = t.column_count().max(1);
    let mut rows: Vec<Vec<TableCell>> = Vec::with_capacity(rows_n);
    let mut cell_counters: std::collections::HashMap<(u32, u32), u32> =
        std::collections::HashMap::new();
    let mut cell_last_num: Option<u32> = None;
    // 列宽（twips，按网格列取每行最大值）：Word 的 tblGrid 不直接暴露，
    // 用每个 cell 的 width 按 gridSpan 均摊回各列。
    let mut widths: Vec<f32> = vec![0.0; grid_cols];
    for r in 0..rows_n {
        let Some(row) = t.row(r) else { continue };
        let mut cells: Vec<TableCell> = Vec::with_capacity(row.cell_count());
        let mut col = 0usize;
        for ci in 0..row.cell_count() {
            let Some(cell) = row.cell(ci) else { continue };
            let span = cell.grid_span().unwrap_or(1).max(1) as usize;
            // 纵向合并的后续格在 Word 里不出内容，跳过（文本保留在起始行）。
            let cont = matches!(cell.v_merge(), Some(rdocx::VMerge::Continue));
            if !cont {
                let mut paragraphs = Vec::new();
                for cp in cell.paragraphs() {
                    let para =
                        convert_paragraph(doc, &cp, &mut cell_counters, &mut cell_last_num);
                    if !para.is_empty() {
                        paragraphs.push(para);
                    }
                }
                cells.push(TableCell {
                    paragraphs,
                    colspan: span,
                    shading: cell.shading_fill().and_then(parse_hex_color),
                });
            }
            if let Some(w) = cell.width() {
                let tw = w.to_twips() as f32;
                if tw > 0.0 {
                    let per = tw / span as f32;
                    for k in 0..span {
                        if let Some(slot) = widths.get_mut(col + k) {
                            *slot = slot.max(per);
                        }
                    }
                }
            }
            col += span;
        }
        if !cells.is_empty() {
            rows.push(cells);
        }
    }
    let total: f32 = widths.iter().sum();
    let col_weights = if total > 0.0 {
        widths.iter().map(|w| w / total).collect()
    } else {
        Vec::new()
    };
    TableBlock { rows, col_weights }
}

fn convert_align(jc: Option<rdocx_oxml::ST_Jc>) -> Align {
    match jc {
        Some(rdocx_oxml::ST_Jc::Center) => Align::Center,
        Some(rdocx_oxml::ST_Jc::Right) | Some(rdocx_oxml::ST_Jc::End) => Align::Right,
        Some(rdocx_oxml::ST_Jc::Both) | Some(rdocx_oxml::ST_Jc::Distribute) => Align::Both,
        _ => Align::Left,
    }
}

/// twips（1/20 pt）→ pt。
fn twips_to_pt(v: Option<rdocx_oxml::Twips>) -> f32 {
    v.map(|t| t.0 as f32 / 20.0).unwrap_or(0.0)
}

/// 行距：`line_rule=auto` 时 twips/240 = 倍数；exact/atLeast 时按 pt 处理。
fn line_spacing_factor(spacing: Option<rdocx_oxml::Twips>, rule: Option<&str>) -> f32 {
    let Some(s) = spacing else { return 0.0 };
    match rule {
        Some("auto") | None => {
            let f = s.0 as f32 / 240.0;
            if (0.8..=3.0).contains(&f) { f } else { 0.0 }
        }
        _ => 0.0,
    }
}

/// 标题级别：优先大纲级别（outlineLvl 0..8 → 1..9），其次样式名 Heading N。
fn heading_level(outline: Option<u32>, style_id: Option<&str>) -> Option<u8> {
    if let Some(l) = outline {
        if l < 9 {
            return Some((l + 1) as u8);
        }
    }
    let s = style_id?;
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("heading") {
        let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u8>() {
            if (1..=6).contains(&n) {
                return Some(n);
            }
        }
    }
    None
}

fn parse_hex_color(s: &str) -> Option<u32> {
    let s = s.trim_start_matches('#');
    if s.len() == 6 {
        u32::from_str_radix(s, 16).ok()
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// 命中匹配（docx 侧自算，不依赖 service 的提取器）
// ---------------------------------------------------------------------------

/// 从查询串里取 `content:` / `utf8content:` 的**查询词列表**。
/// `content:"马春天 我与青松" glob:0` → ["马春天", "我与青松"]
/// `content:青松` → ["青松"]
pub fn content_needles_of(query: &str) -> Vec<String> {
    let lower = query.to_ascii_lowercase();
    for key in ["content:", "utf8content:"] {
        if let Some(i) = lower.find(key) {
            let rest = &query[i + key.len()..];
            let v = rest.trim_start();
            let inner: String = if let Some(stripped) = v.strip_prefix('"') {
                stripped.chars().take_while(|&c| c != '"').collect()
            } else {
                v.chars().take_while(|c| !c.is_whitespace()).collect()
            };
            let mut out: Vec<String> = inner
                .split_whitespace()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && s.len() <= 64 && !s.contains(':'))
                .collect();
            if out.is_empty() {
                let t = inner.trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
            return out;
        }
    }
    let q = query.trim();
    if q.is_empty() {
        Vec::new()
    } else {
        vec![q.to_string()]
    }
}

/// 多词命中：每个查询词分别匹配后合并（与 service 的 AND 语义一致）。
/// 用户输入 `马春天 我与青松` → 两个词各自在文中定位，
/// 而不是拿整串「马春天 我与青松」当子串找（那样永远不命中）。
pub fn match_hits_multi(text: &str, needles: &[String]) -> Vec<std::ops::Range<usize>> {
    let mut all: Vec<std::ops::Range<usize>> = Vec::new();
    for n in needles {
        all.extend(match_hits(text, n));
    }
    all.sort_by_key(|r| r.start);
    let mut merged: Vec<std::ops::Range<usize>> = Vec::with_capacity(all.len());
    for r in all {
        if let Some(last) = merged.last_mut() {
            if r.start <= last.end {
                last.end = last.end.max(r.end);
                continue;
            }
        }
        merged.push(r);
    }
    merged
}

/// 在文本里查查询词的命中区间：先字面（ASCII 小写），失败再走拼音对齐。
/// 为什么要自算：service 用 `document_preview::xml_text`、文档侧用 rdocx，
/// 两套提取器的空白/表格顺序不同，跨提取器按字节定位会失败。
pub fn match_hits(text: &str, needle: &str) -> Vec<std::ops::Range<usize>> {
    let needle = needle.trim();
    if needle.is_empty() || text.is_empty() {
        return Vec::new();
    }
    // 1) 字面（大小写不敏感；中文大小写无影响）。
    let low = text.to_ascii_lowercase();
    let nl = needle.to_ascii_lowercase();
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    let mut from = 0usize;
    while let Some(p) = low[from..].find(&nl) {
        let a = from + p;
        let b = a + nl.len();
        if text.is_char_boundary(a) && text.is_char_boundary(b) {
            out.push(a..b);
        }
        from = b.max(a + 1);
    }
    if !out.is_empty() {
        return out;
    }
    // 2) 拼音对齐（仅纯 ASCII 查询，如 `machuntian` → 马春天）。
    if needle.is_ascii() && needle.len() >= 2 {
        return pinyin_hits(text, &nl);
    }
    out
}

/// 逐字拼音对齐：`machuntian` → `马春天`、`mct` → `马春天`（首字母）。
/// 逐字尝试「全拼」或「首字母」两种消费方式，命中连续区间。
fn pinyin_hits(text: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    use pinyin::ToPinyin;
    struct Item {
        start: usize,
        end: usize,
        full: String,
        first: u8,
    }
    let mut seq: Vec<Item> = Vec::new();
    for (i, ch) in text.char_indices() {
        if let Some(py) = ch.to_pinyin() {
            let full = py.plain();
            let first = full.as_bytes().first().copied().unwrap_or(b' ');
            seq.push(Item {
                start: i,
                end: i + ch.len_utf8(),
                full: full.to_string(),
                first,
            });
        }
    }
    if seq.is_empty() {
        return Vec::new();
    }
    let qb = query.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < seq.len() {
        let mut qi = 0usize;
        let mut j = i;
        while j < seq.len() && qi < qb.len() {
            let it = &seq[j];
            if qb[qi..].starts_with(it.full.as_bytes()) {
                qi += it.full.len();
                j += 1;
                continue;
            }
            if qb[qi] == it.first {
                qi += 1;
                j += 1;
                continue;
            }
            break;
        }
        if qi == qb.len() && j > i {
            out.push(seq[i].start..seq[j - 1].end);
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heading_and_align_mapping() {
        assert_eq!(heading_level(Some(0), None), Some(1));
        assert_eq!(heading_level(None, Some("Heading2")), Some(2));
        assert_eq!(heading_level(None, Some("Normal")), None);
        assert_eq!(convert_align(Some(rdocx_oxml::ST_Jc::Center)), Align::Center);
        assert_eq!(convert_align(Some(rdocx_oxml::ST_Jc::Both)), Align::Both);
    }

    #[test]
    fn twips_and_color() {
        assert_eq!(twips_to_pt(None), 0.0);
        assert_eq!(parse_hex_color("FF0000"), Some(0xFF0000));
        assert_eq!(parse_hex_color("#00ff00"), Some(0x00FF00));
        assert_eq!(parse_hex_color("bad"), None);
    }

    #[test]
    fn paragraph_text_join() {
        let p = StyledParagraph {
            runs: vec![StyledRun::plain("abc"), StyledRun::plain("def")],
            ..Default::default()
        };
        assert_eq!(p.text(), "abcdef");
    }

    #[test]
    fn literal_hits_case_insensitive() {
        let t = "Hello 马春天 World 马春天";
        let hits = match_hits(t, "马春天");
        assert_eq!(hits.len(), 2);
        assert_eq!(&t[hits[0].clone()], "马春天");
    }

    #[test]
    fn pinyin_hits_full_and_initials() {
        let t = "我与青松——马春天采访文稿";
        // 全拼
        let hits = match_hits(t, "machuntian");
        assert_eq!(hits.len(), 1, "全拼应命中马春天");
        assert_eq!(&t[hits[0].clone()], "马春天");
        // 首字母
        let hits2 = match_hits(t, "mct");
        assert_eq!(hits2.len(), 1, "首字母应命中马春天");
        assert_eq!(&t[hits2[0].clone()], "马春天");
    }

    #[test]
    fn needles_from_query_forms() {
        // 全文模式：search_logic 会把多词包成引号
        assert_eq!(
            content_needles_of("content:\"马春天 我与青松\" glob:0"),
            vec!["马春天".to_string(), "我与青松".to_string()]
        );
        // 单词
        assert_eq!(
            content_needles_of("content:青松 glob:0"),
            vec!["青松".to_string()]
        );
        // utf8content
        assert_eq!(
            content_needles_of("utf8content:马春天"),
            vec!["马春天".to_string()]
        );
        // 无 content: 前缀 → 整串
        assert_eq!(
            content_needles_of("马春天 我与青松"),
            vec!["马春天 我与青松".to_string()]
        );
    }

    #[test]
    fn multi_needles_merge() {
        let t = "我与青松——马春天文案。开头：轻松工作，马春天加入青松。";
        let hits = match_hits_multi(t, &["马春天".into(), "青松".into()]);
        // 马春天×2 + 青松×2
        assert!(hits.len() >= 4, "got {}", hits.len());
        // 区间不重叠且有序
        for w in hits.windows(2) {
            assert!(w[0].end <= w[1].start);
        }
    }

    #[test]
    fn parse_legacy_doc_smoke_env() {
        let Ok(path) = std::env::var("FINDX_DOC_SMOKE") else {
            return;
        };
        let doc = parse_legacy_doc(&path).expect("parse_legacy_doc");
        assert!(!doc.blocks.is_empty());
        assert!(!doc.plain.trim().is_empty());
    }

    #[test]
    fn block_of_offset_maps_back() {
        let mut d = DocxDoc::default();
        d.plain = "aaa\nbbb\nccc\n".into();
        d.block_starts = vec![0, 4, 8];
        d.blocks = vec![
            DocxBlock::Paragraph(StyledParagraph::default()),
            DocxBlock::Paragraph(StyledParagraph::default()),
            DocxBlock::Paragraph(StyledParagraph::default()),
        ];
        assert_eq!(d.block_of_offset(0), Some(0));
        assert_eq!(d.block_of_offset(5), Some(1));
        assert_eq!(d.block_of_offset(9), Some(2));
    }

    /// 虚拟列表没有段数上限：4000 段以上的文档必须整篇解析，不截断。
    #[test]
    fn huge_docx_parses_every_block() {
        use std::io::Write as _;
        const N: usize = 4200;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.docx");
        let f = std::fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opt = zip::write::SimpleFileOptions::default();
        // rdocx 走 OPC 包解析：[Content_Types].xml + _rels/.rels 必须有。
        zip.start_file("[Content_Types].xml", opt).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
        )
        .unwrap();
        zip.start_file("_rels/.rels", opt).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
        )
        .unwrap();
        zip.start_file("word/document.xml", opt).unwrap();
        let mut body = String::with_capacity(N * 80);
        for i in 0..N {
            body.push_str(&format!(
                "<w:p><w:r><w:t>段{i}</w:t></w:r></w:p>"
            ));
        }
        zip.write_all(
            format!(
                r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>"#
            )
            .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();

        let doc = parse(path.to_str().unwrap()).unwrap();
        assert_eq!(doc.blocks.len(), N);
        assert!(doc.plain.contains(&format!("段{}", N - 1)));
    }

    /// 表格还原：gridSpan（跨列）、vMerge（纵向合并跳过续格）、列宽比例、底纹。
    #[test]
    fn docx_table_grid_span_vmerge_width_shading() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("table.docx");
        let f = std::fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opt = zip::write::SimpleFileOptions::default();
        zip.start_file("[Content_Types].xml", opt).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
        )
        .unwrap();
        zip.start_file("_rels/.rels", opt).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
        )
        .unwrap();
        zip.start_file("word/document.xml", opt).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl>
<w:tblPr><w:tblW w:w="5000" w:type="pct"/></w:tblPr>
<w:tblGrid><w:gridCol w:w="3000"/><w:gridCol w:w="1000"/></w:tblGrid>
<w:tr><w:tc><w:tcPr><w:gridSpan w:val="2"/><w:shd w:val="clear" w:fill="FFEE00"/></w:tcPr><w:p><w:r><w:t>合并表头</w:t></w:r></w:p></w:tc></w:tr>
<w:tr><w:tc><w:tcPr><w:tcW w:w="3000" w:type="dxa"/><w:vMerge w:val="restart"/></w:tcPr><w:p><w:r><w:t>甲</w:t></w:r></w:p></w:tc>
<w:tc><w:tcPr><w:tcW w:w="1000" w:type="dxa"/></w:tcPr><w:p><w:r><w:t>乙</w:t></w:r></w:p></w:tc></w:tr>
<w:tr><w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p></w:p></w:tc>
<w:tc><w:tcPr><w:tcW w:w="1000" w:type="dxa"/></w:tcPr><w:p><w:r><w:t>丙</w:t></w:r></w:p></w:tc></w:tr>
</w:tbl></w:body></w:document>"#
                .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();

        let doc = parse(path.to_str().unwrap()).unwrap();
        let table = doc
            .blocks
            .iter()
            .find_map(|b| match b {
                DocxBlock::Table(t) => Some(t),
                _ => None,
            })
            .expect("table block");
        assert_eq!(table.rows.len(), 3);
        // 第一行：跨 2 列 + 底纹
        assert_eq!(table.rows[0].len(), 1);
        assert_eq!(table.rows[0][0].colspan, 2);
        assert_eq!(table.rows[0][0].shading, Some(0xFFEE00));
        // 第三行：vMerge 续格被跳过，只剩「丙」
        assert_eq!(table.rows[2].len(), 1);
        assert_eq!(table.rows[2][0].paragraphs[0].text(), "丙");
        // 列宽比例 ≈ 3:1
        assert_eq!(table.col_weights.len(), 2);
        assert!((table.col_weights[0] - 0.75).abs() < 0.01, "{:?}", table.col_weights);
        assert!((table.col_weights[1] - 0.25).abs() < 0.01, "{:?}", table.col_weights);
    }

    /// 页眉/脚注/批注/文本框要进预览模型（索引里已有，否则命中对不上）。
    #[test]
    fn docx_extra_parts_are_in_preview_model() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("extra.docx");
        let f = std::fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opt = zip::write::SimpleFileOptions::default();
        zip.start_file("[Content_Types].xml", opt).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
        )
        .unwrap();
        zip.start_file("_rels/.rels", opt).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
        )
        .unwrap();
        let parts = [
            (
                "word/document.xml",
                r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>正文甲</w:t></w:r></w:p><w:p><w:r><w:drawing><w:txbxContent><w:p><w:r><w:t>文本框乙</w:t></w:r></w:p></w:txbxContent></w:drawing></w:r></w:p></w:body></w:document>"#,
            ),
            (
                "word/header1.xml",
                r#"<?xml version="1.0"?><w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:r><w:t>页眉丙</w:t></w:r></w:p></w:hdr>"#,
            ),
            (
                "word/footnotes.xml",
                r#"<?xml version="1.0"?><w:footnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:footnote w:id="1"><w:p><w:r><w:t>脚注丁</w:t></w:r></w:p></w:footnote></w:footnotes>"#,
            ),
            (
                "word/comments.xml",
                r#"<?xml version="1.0"?><w:comments xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:comment w:id="0"><w:p><w:r><w:t>批注戊</w:t></w:r></w:p></w:comment></w:comments>"#,
            ),
        ];
        for (n, body) in parts {
            zip.start_file(n, opt).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();

        let doc = parse(path.to_str().unwrap()).unwrap();
        for want in ["正文甲", "文本框乙", "页眉丙", "脚注丁", "批注戊"] {
            assert!(doc.plain.contains(want), "plain missing {want}: {}", doc.plain);
        }
        let sections: Vec<&str> = doc
            .blocks
            .iter()
            .filter_map(|b| match b {
                DocxBlock::Section(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert!(sections.contains(&"页眉 / 页脚"), "{sections:?}");
        assert!(sections.contains(&"脚注"), "{sections:?}");
        assert!(sections.contains(&"批注"), "{sections:?}");
        assert!(sections.contains(&"文本框"), "{sections:?}");
        // 命中能映射到对应块
        let hits = match_hits_multi(&doc.plain, &["脚注丁".to_string()]);
        assert_eq!(hits.len(), 1);
        let bi = doc.block_of_offset(hits[0].start).expect("block");
        match &doc.blocks[bi] {
            DocxBlock::Paragraph(p) => assert_eq!(p.text(), "脚注丁"),
            other => panic!("unexpected block {other:?}"),
        }
    }

    /// 自动编号：numbering.xml 的 decimal/bullet + %1. 模板 → 列表标签。
    #[test]
    fn docx_numbering_labels() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("num.docx");
        let f = std::fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opt = zip::write::SimpleFileOptions::default();
        zip.start_file("[Content_Types].xml", opt).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/numbering.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml"/></Types>"#,
        )
        .unwrap();
        zip.start_file("_rels/.rels", opt).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
        )
        .unwrap();
        zip.start_file("word/_rels/document.xml.rels", opt).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/></Relationships>"#,
        )
        .unwrap();
        zip.start_file("word/numbering.xml", opt).unwrap();
        zip.write_all(
            br#"<?xml version="1.0"?><w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/><w:suff w:val="space"/></w:lvl></w:abstractNum><w:abstractNum w:abstractNumId="1"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="bullet"/><w:lvlText w:val="&#x2022;"/><w:suff w:val="space"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num><w:num w:numId="2"><w:abstractNumId w:val="1"/></w:num></w:numbering>"#,
        )
        .unwrap();
        zip.start_file("word/document.xml", opt).unwrap();
        let item = |num: u32, text: &str| {
            format!(
                r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="{num}"/></w:numPr></w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>"#
            )
        };
        let body = format!(
            r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{}{}{}{}</w:body></w:document>"#,
            item(1, "甲"),
            item(1, "乙"),
            item(2, "丙"),
            item(2, "丁"),
        );
        zip.write_all(body.as_bytes()).unwrap();
        zip.finish().unwrap();

        let doc = parse(path.to_str().unwrap()).unwrap();
        let labels: Vec<(Option<String>, bool, String)> = doc
            .blocks
            .iter()
            .filter_map(|b| match b {
                DocxBlock::Paragraph(p) => {
                    Some((p.list_label.clone(), p.list_ordered, p.text()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(labels.len(), 4, "{labels:?}");
        assert_eq!(labels[0].0.as_deref(), Some("1."), "{labels:?}");
        assert!(labels[0].1);
        assert_eq!(labels[1].0.as_deref(), Some("2."), "{labels:?}");
        assert_eq!(labels[2].0.as_deref(), Some("•"), "{labels:?}");
        assert!(!labels[2].1);
    }
}
