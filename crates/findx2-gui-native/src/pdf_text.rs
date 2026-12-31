//! PDF 文本层选区（纯逻辑，无 GPUI 依赖）。
//!
//! worker 回传的一页文本行（`PdfTextLineWire`，坐标是相对页面的 0..1 归一化值）
//! 在这里展平成阅读序「字格」：中文一字一格，拉丁词按字符权重切格，
//! 这样拖选可以精确到句中的单个字/字母。落点吸附、双击选行、高亮带合并、
//! 阅读序拼文本全部是纯函数，方便单测；交互在 `ui/main_window_pdf.rs`，
//! 渲染在 `ui/main_window_render.rs::pdf_page_view`。
//!
//! 选区模型与 clipx 的 OCR/PDF 文本层选区同源（`clipx-app/src/logic.rs` 的
//! `flatten_ocr_words` / `ocr_selection_runs` / `ocr_nearest_word` /
//! `ocr_text_in_word_range`），后续会抽到 xdoc 共享。

use crate::preview_worker::PdfTextLineWire;

/// 归一化页面坐标里的一个可命中「字格」。
#[derive(Clone, Debug, PartialEq)]
pub struct PdfChar {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// 视觉行号（来自文本行下标）。
    pub line: u32,
    /// 同一个词拆出来的字共用一个 group：拼文本时同组直接相连，不插空格。
    pub group: u32,
}

/// 页内选区：`anchor` 是按下时的字格，`focus` 是当前拖动落点（都按阅读序下标）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PdfSel {
    pub page: u32,
    pub anchor: usize,
    pub focus: usize,
    pub dragging: bool,
}

impl PdfSel {
    /// 归一化的阅读序区间 `(a, b)`（顺序无关，a <= b）。
    pub fn range(&self) -> (usize, usize) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }
}

/// 把一页文本行展平成阅读序字格表。
///
/// - 行内每个词（CJK 一字一词、拉丁词整词）都按字符权重切成单字格，
///   拖选才能选到词中局部；
/// - 没有 words 的行（极少见）按整行盒切字，避免整行只能整选。
pub fn flatten(lines: &[PdfTextLineWire]) -> Vec<PdfChar> {
    let mut out = Vec::new();
    let mut group = 0u32;
    for (li, l) in lines.iter().enumerate() {
        if l.words.is_empty() {
            push_char_cells(&mut out, &l.t, l.x, l.y, l.w, l.h, li as u32, group);
            group = group.wrapping_add(1);
            continue;
        }
        for w in &l.words {
            push_char_cells(&mut out, &w.t, w.x, w.y, w.w, w.h, li as u32, group);
            group = group.wrapping_add(1);
        }
    }
    out
}

/// 把 `text` 在盒 (x, y, w, h) 内切成单字格：按字符类别加权分宽
/// （全角/中文占满格，拉丁/数字约半格，空格更窄），空格只占宽不出格。
fn push_char_cells(
    out: &mut Vec<PdfChar>,
    text: &str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    line: u32,
    group: u32,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() || w <= 0.0 || h <= 0.0 {
        return;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() == 1 {
        out.push(PdfChar {
            text: trimmed.to_string(),
            x: x.clamp(0.0, 1.0),
            y: y.clamp(0.0, 1.0),
            w: w.max(0.0005),
            h: h.max(0.0005),
            line,
            group,
        });
        return;
    }
    let weight = |c: char| -> f32 {
        if c.is_whitespace() {
            0.5
        } else if (c as u32) < 0x2E80 {
            0.55
        } else {
            1.0
        }
    };
    let total: f32 = chars.iter().map(|c| weight(*c)).sum();
    let total = if total > 0.0 { total } else { 1.0 };
    let mut acc = 0.0f32;
    for ch in chars {
        let wk = weight(ch);
        let x0 = x + w * (acc / total);
        acc += wk;
        let x1 = x + w * (acc / total);
        if ch.is_whitespace() {
            continue;
        }
        out.push(PdfChar {
            text: ch.to_string(),
            x: x0.clamp(0.0, 1.0),
            y: y.clamp(0.0, 1.0),
            w: (x1 - x0).max(0.0005),
            h: h.max(0.0005),
            line,
            group,
        });
    }
}

/// 按下：返回新选区。`double_click` 选整行；否则从落点字开始拖选。
/// 落点离所有行都太远时返回 `None`（点空白清空选区）。
pub fn press(page: u32, chars: &[PdfChar], nx: f32, ny: f32, double_click: bool) -> Option<PdfSel> {
    let idx = nearest_char(chars, nx, ny)?;
    if double_click {
        if let Some((a, b)) = line_range(chars, idx) {
            return Some(PdfSel {
                page,
                anchor: a,
                focus: b,
                dragging: false,
            });
        }
    }
    Some(PdfSel {
        page,
        anchor: idx,
        focus: idx,
        dragging: true,
    })
}

/// 拖动：更新 focus。只处理同一页且正在拖动的选区；落点找不到字格保持原样。
pub fn drag_update(sel: PdfSel, page: u32, chars: &[PdfChar], nx: f32, ny: f32) -> PdfSel {
    if !sel.dragging || sel.page != page {
        return sel;
    }
    match nearest_char(chars, nx, ny) {
        Some(idx) => PdfSel {
            focus: idx,
            ..sel
        },
        None => sel,
    }
}

/// 在归一化页坐标下找落点字格：先命中盒内；否则按 Y 行带吸附，行内再按 X 投影。
/// 不必压在字盒上——落在同行上下空白也算命中；离所有行都太远则 `None`。
pub fn nearest_char(chars: &[PdfChar], x: f32, y: f32) -> Option<usize> {
    if chars.is_empty() {
        return None;
    }
    // 1) 严格命中
    for (i, w) in chars.iter().enumerate() {
        if x >= w.x && x <= w.x + w.w && y >= w.y && y <= w.y + w.h {
            return Some(i);
        }
    }
    // 2) 按行聚中心 Y / 行高，用 Y 行带命中（可超出字盒）
    let mut line_stats: Vec<(u32, f32, f32)> = Vec::new(); // (line, cy, h)
    for w in chars {
        match line_stats.iter_mut().find(|(l, _, _)| *l == w.line) {
            Some((_, cy, h)) => {
                *cy = (*cy + w.y + w.h * 0.5) * 0.5;
                *h = h.max(w.h);
            }
            None => line_stats.push((w.line, w.y + w.h * 0.5, w.h.max(0.004))),
        }
    }
    let mut best_line = None;
    let mut best_line_d = f32::MAX;
    for (line, cy, h) in &line_stats {
        let d = (y - cy).abs();
        let thr = h.max(0.006) * 1.05;
        if d <= thr && d < best_line_d {
            best_line_d = d;
            best_line = Some(*line);
        }
    }
    let line = best_line?;
    // 3) 该行内按 X 投影（左/中/右夹到字）
    let mut best = None;
    let mut best_dx = f32::MAX;
    for (i, w) in chars.iter().enumerate() {
        if w.line != line {
            continue;
        }
        let dx = if x < w.x {
            w.x - x
        } else if x > w.x + w.w {
            x - (w.x + w.w)
        } else {
            0.0
        };
        if dx < best_dx {
            best_dx = dx;
            best = Some(i);
            if dx == 0.0 {
                break;
            }
        }
    }
    best
}

/// 给定字格下标，返回其所在视觉行的 `[first, last]`。
pub fn line_range(chars: &[PdfChar], idx: usize) -> Option<(usize, usize)> {
    let w = chars.get(idx)?;
    let line = w.line;
    let mut a = idx;
    let mut b = idx;
    while a > 0 && chars[a - 1].line == line {
        a -= 1;
    }
    while b + 1 < chars.len() && chars[b + 1].line == line {
        b += 1;
    }
    Some((a, b))
}

/// 选区高亮带（归一化矩形 `[x0, y0, x1, y1]`）：同行且水平相邻的字合成一段；
/// 大空隙（左右分栏）拆开。框体严格贴合字盒几何，不做中位数重算。
pub fn selection_runs(chars: &[PdfChar], anchor: usize, focus: usize) -> Vec<[f32; 4]> {
    if chars.is_empty() {
        return Vec::new();
    }
    let last = chars.len() - 1;
    let a = anchor.min(focus).min(last);
    let b = anchor.max(focus).min(last);
    let slice = &chars[a..=b];
    let mut runs = Vec::new();
    let mut i = 0usize;
    while i < slice.len() {
        let line = slice[i].line;
        let mut j = i + 1;
        while j < slice.len() && slice[j].line == line {
            let prev = &slice[j - 1];
            let cur = &slice[j];
            let gap = cur.x - (prev.x + prev.w);
            let limit = (prev.w.max(cur.w).max(0.004) * 2.2).max(0.012);
            if gap > limit {
                break;
            }
            j += 1;
        }
        let run = &slice[i..j];
        let mut x0 = f32::MAX;
        let mut y0 = f32::MAX;
        let mut x1 = 0.0f32;
        let mut y1 = 0.0f32;
        for w in run {
            x0 = x0.min(w.x);
            y0 = y0.min(w.y);
            x1 = x1.max(w.x + w.w);
            y1 = y1.max(w.y + w.h);
        }
        runs.push([x0, y0, x1, y1]);
        i = j;
    }
    runs
}

/// 阅读序区间拼选区文本：换行按 line 下标，行内走 CJK 感知拼接
/// （拉丁词之间插空格、CJK 之间不插空格），同一 group 的字直接相连。
pub fn selection_text(chars: &[PdfChar], anchor: usize, focus: usize) -> String {
    if chars.is_empty() {
        return String::new();
    }
    let last = chars.len() - 1;
    let a = anchor.min(focus).min(last);
    let b = anchor.max(focus).min(last);
    let mut out = String::new();
    let mut cur_line = chars[a].line;
    let mut cur_group = chars[a].group;
    let mut cur_tok = String::new();
    let mut line_buf: Vec<String> = Vec::new();
    let flush = |out: &mut String, buf: &mut Vec<String>| {
        if buf.is_empty() {
            return;
        }
        let refs: Vec<&str> = buf.iter().map(String::as_str).collect();
        let joined = join_words(&refs);
        if !joined.trim().is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&joined);
        }
        buf.clear();
    };
    for w in &chars[a..=b] {
        if w.line != cur_line {
            if !cur_tok.is_empty() {
                line_buf.push(std::mem::take(&mut cur_tok));
            }
            flush(&mut out, &mut line_buf);
            cur_line = w.line;
            cur_group = w.group;
        }
        if w.group != cur_group {
            if !cur_tok.is_empty() {
                line_buf.push(std::mem::take(&mut cur_tok));
            }
            cur_group = w.group;
        }
        cur_tok.push_str(w.text.trim());
    }
    if !cur_tok.is_empty() {
        line_buf.push(cur_tok);
    }
    flush(&mut out, &mut line_buf);
    out
}

// ---- 行内词拼接（CJK 感知空格策略，与 clipx-ocr postprocess::join_words 同口径） ----

fn is_cjk_char(c: char) -> bool {
    matches!(
        c,
        '\u{4E00}'..='\u{9FFF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{3040}'..='\u{309F}'
            | '\u{30A0}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{3130}'..='\u{318F}'
    )
}

fn uses_latin_word_spacing(c: char) -> bool {
    if (c as u32) <= 0x7F {
        c.is_ascii_alphanumeric()
    } else {
        c.is_alphabetic() && !is_cjk_char(c)
    }
}

/// 中英文标点（全角标点、中文标点、通用标点）。标点两侧一律不补空格：
/// 「一年之计在于春，一日之计在于晨」拼出来不能带「春 ， 一日」。
fn is_cjk_punct_char(c: char) -> bool {
    matches!(
        c,
        '\u{3000}'..='\u{303F}'
            | '\u{FF01}'..='\u{FF20}'
            | '\u{FF3B}'..='\u{FF40}'
            | '\u{FF5B}'..='\u{FF65}'
            | '\u{2010}'..='\u{2027}'
            | '\u{2030}'..='\u{205E}'
            | '\u{00B7}'
    ) || matches!(c, '…' | '—' | '～')
}

fn should_insert_space_between_words(previous_word: &str, next_word: &str) -> bool {
    let (Some(a), Some(b)) = (
        previous_word.chars().last(),
        next_word.chars().next(),
    ) else {
        return false;
    };
    if is_cjk_punct_char(a) || is_cjk_punct_char(b) {
        return false;
    }
    let a_cjk = is_cjk_char(a);
    let b_cjk = is_cjk_char(b);
    if a_cjk && b_cjk {
        return false;
    }
    if uses_latin_word_spacing(a) && uses_latin_word_spacing(b) {
        return true;
    }
    a_cjk != b_cjk
}

fn join_words(words: &[&str]) -> String {
    let mut sb = String::new();
    let mut last_word: Option<&str> = None;
    for word in words {
        if word.trim().is_empty() {
            continue;
        }
        if let Some(prev) = last_word
            && should_insert_space_between_words(prev, word)
        {
            sb.push(' ');
        }
        sb.push_str(word);
        last_word = Some(word);
    }
    sb
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, x: f32, y: f32, w: f32, h: f32) -> crate::preview_worker::PdfTextWordWire {
        crate::preview_worker::PdfTextWordWire {
            t: text.to_string(),
            x,
            y,
            w,
            h,
        }
    }

    fn line(
        text: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        words: Vec<crate::preview_worker::PdfTextWordWire>,
    ) -> PdfTextLineWire {
        PdfTextLineWire {
            t: text.to_string(),
            x,
            y,
            w,
            h,
            words,
        }
    }

    /// 两行：第一行「你好 world」（CJK 一字一词 + 拉丁整词），第二行「abc」。
    fn sample() -> Vec<PdfTextLineWire> {
        vec![
            line(
                "你好 world",
                0.10,
                0.10,
                0.50,
                0.03,
                vec![
                    word("你", 0.10, 0.10, 0.03, 0.03),
                    word("好", 0.13, 0.10, 0.03, 0.03),
                    word("world", 0.20, 0.10, 0.10, 0.03),
                ],
            ),
            line(
                "abc",
                0.10,
                0.20,
                0.09,
                0.03,
                vec![word("abc", 0.10, 0.20, 0.09, 0.03)],
            ),
        ]
    }

    #[test]
    fn flatten_splits_cjk_chars_and_latin_word_cells() {
        let chars = flatten(&sample());
        // 你 好 + w o r l d + a b c
        assert_eq!(chars.len(), 10);
        assert_eq!(chars[0].text, "你");
        assert_eq!(chars[1].text, "好");
        let w: Vec<&str> = chars[2..7].iter().map(|c| c.text.as_str()).collect();
        assert_eq!(w, vec!["w", "o", "r", "l", "d"]);
        // 同一个拉丁词拆出的字共用一个 group，且各字格宽度之和≈原词宽
        assert!(chars[2..7].iter().all(|c| c.group == chars[2].group));
        let sum: f32 = chars[2..7].iter().map(|c| c.w).sum();
        assert!((sum - 0.10).abs() < 1e-3, "字格宽度之和应覆盖原词盒: {sum}");
        // 第二行独立 line 号
        assert!(chars[7..].iter().all(|c| c.line == 1));
    }

    #[test]
    fn flatten_falls_back_to_line_box_when_words_missing() {
        let chars = flatten(&[line("整行", 0.1, 0.1, 0.08, 0.03, vec![])]);
        assert_eq!(chars.len(), 2);
        assert_eq!(chars[0].text, "整");
        assert_eq!(chars[1].text, "行");
        assert_eq!(chars[0].line, 0);
    }

    #[test]
    fn flatten_skips_empty_or_degenerate_input() {
        assert!(flatten(&[]).is_empty());
        assert!(flatten(&[line("  ", 0.1, 0.1, 0.05, 0.02, vec![])]).is_empty());
        assert!(flatten(&[line("x", 0.1, 0.1, 0.0, 0.02, vec![])]).is_empty());
    }

    #[test]
    fn nearest_char_hits_inside_box_and_row_band() {
        let chars = flatten(&sample());
        // 盒内命中：world 的 w 起点附近
        let hit = nearest_char(&chars, 0.205, 0.115).unwrap();
        assert_eq!(chars[hit].text, "w");
        // 行带内、横向落在字与字之间：吸附到最近的「你」/「好」
        let hit = nearest_char(&chars, 0.128, 0.10).unwrap();
        assert!(matches!(chars[hit].text.as_str(), "你" | "好"));
        // 落在第二行的空白处（行带内）
        let hit = nearest_char(&chars, 0.5, 0.215).unwrap();
        assert_eq!(chars[hit].text, "c");
        // 离所有行都太远：无命中（点空白清空选区）
        assert_eq!(nearest_char(&chars, 0.5, 0.9), None);
        assert_eq!(nearest_char(&[], 0.5, 0.5), None);
    }

    #[test]
    fn press_and_drag_select_across_lines_in_reading_order() {
        let chars = flatten(&sample());
        // 按下第二行末尾（后）→ 拖回第一行开头：选区按阅读序归一化（anchor/focus 保持方向）
        let sel = press(3, &chars, 0.18, 0.21, false).unwrap();
        assert_eq!(sel.page, 3);
        assert!(sel.dragging);
        assert_eq!(chars[sel.anchor].text, "c");
        let sel = drag_update(sel, 3, &chars, 0.105, 0.105);
        assert_eq!(sel.page, 3);
        let (a, b) = sel.range();
        assert!(a < b);
        assert_eq!(chars[a].text, "你");
        assert_eq!(chars[b].text, "c");
        let text = selection_text(&chars, sel.anchor, sel.focus);
        assert_eq!(text, "你好 world\nabc");
        // 拖到别的页不改变选区
        let other = drag_update(sel, 4, &chars, 0.2, 0.2);
        assert_eq!(other, sel);
    }

    #[test]
    fn double_click_selects_whole_line() {
        let chars = flatten(&sample());
        let sel = press(0, &chars, 0.205, 0.115, true).unwrap();
        assert!(!sel.dragging);
        assert_eq!(sel.range(), (0, 6));
        assert_eq!(selection_text(&chars, sel.anchor, sel.focus), "你好 world");
        // 点页面空白：没有落点，返回 None（调用方清空选区）
        assert!(press(0, &chars, 0.9, 0.9, false).is_none());
    }

    #[test]
    fn partial_word_selection_keeps_latin_chars_together() {
        let chars = flatten(&sample());
        // 只选 world 里的 "or"（下标 3..=4）
        let text = selection_text(&chars, 3, 4);
        assert_eq!(text, "or");
        // 同一 group 的字不插空格；跨词才按 CJK 策略插空格
        let text = selection_text(&chars, 1, 2);
        assert_eq!(text, "好 w");
    }

    #[test]
    fn selection_runs_merge_adjacent_cells_and_split_on_line_break() {
        let chars = flatten(&sample());
        // 「好 world」：同行相邻 → 一段；换行第二行 → 另一段
        let runs = selection_runs(&chars, 1, 8);
        assert_eq!(runs.len(), 2);
        let (r0, r1) = (runs[0], runs[1]);
        assert!((r0[0] - 0.13).abs() < 1e-4);
        assert!((r0[2] - 0.30).abs() < 1e-4);
        assert!((r0[1] - 0.10).abs() < 1e-4);
        assert!((r1[0] - 0.10).abs() < 1e-4);
        assert!(r1[2] <= 0.191);
        // 单字选区：高亮带贴字盒
        let runs = selection_runs(&chars, 0, 0);
        assert_eq!(runs.len(), 1);
        assert!((runs[0][2] - runs[0][0] - 0.03).abs() < 1e-4);
        assert!(selection_runs(&[], 0, 0).is_empty());
    }

    #[test]
    fn selection_runs_split_on_wide_gap_within_same_line() {
        // 同一行左右两栏：中间大空隙应拆成两段高亮
        let chars = flatten(&[line(
            "左 右",
            0.05,
            0.10,
            0.80,
            0.03,
            vec![
                word("左", 0.05, 0.10, 0.03, 0.03),
                word("右", 0.65, 0.10, 0.03, 0.03),
            ],
        )]);
        let runs = selection_runs(&chars, 0, 1);
        assert_eq!(runs.len(), 2);
    }

    #[test]
    fn text_join_rules() {
        assert_eq!(join_words(&["hello", "world"]), "hello world");
        assert_eq!(join_words(&["你", "好", "世", "界"]), "你好世界");
        assert_eq!(join_words(&["部署", "dev", "环境"]), "部署 dev 环境");
        assert_eq!(join_words(&[" ", ""]), "");
        // 全角/中文标点两侧不补空格（PDF 常把每个字拆成一个 word）
        assert_eq!(join_words(&["春", "，", "一日"]), "春，一日");
        assert_eq!(join_words(&["好", "。"]), "好。");
        assert_eq!(join_words(&["《", "书", "》"]), "《书》");
    }
}
