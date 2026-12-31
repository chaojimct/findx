//! PDF 文本层选区（findx2 侧薄封装）。
//!
//! 字格模型与选区纯逻辑在 `xdoc_model::text_select`（与 Clipx 的 OCR/PDF 文本层
//! 选区共用同一份实现）；这里只负责把 preview worker 回传的 `PdfTextLineWire`
//! （坐标是相对页面的 0..1 归一化值）转换成共享字格行。
//!
//! 交互在 `ui/main_window_pdf.rs`，渲染在 `ui/main_window_render.rs::pdf_page_view`。

use crate::preview_worker::PdfTextLineWire;
use xdoc_model::text_select::{self, XLine, XWord};

/// 归一化页面坐标里的一个可命中「字格」（共享模型，见 `xdoc_model::text_select`）。
pub type PdfChar = text_select::XChar;
/// 页内选区（共享模型，字段与语义见 `TextSel`）。
pub type PdfSel = text_select::TextSel;

pub use xdoc_model::text_select::{
    drag_update, line_range, nearest_char, press, selection_runs, selection_text,
};

/// 把一页文本行（wire 结构）展平成阅读序字格表。
///
/// 真正的切格/拼字规则在 `xdoc_model::text_select::flatten`：
/// 行内每个词（CJK 一字一词、拉丁词整词）按字符权重切成单字格；
/// 没有 words 的行按整行盒切字。
pub fn flatten(lines: &[PdfTextLineWire]) -> Vec<PdfChar> {
    let xlines: Vec<XLine> = lines
        .iter()
        .map(|l| XLine {
            text: l.t.clone(),
            x: l.x,
            y: l.y,
            w: l.w,
            h: l.h,
            words: l
                .words
                .iter()
                .map(|w| XWord {
                    text: w.t.clone(),
                    x: w.x,
                    y: w.y,
                    w: w.w,
                    h: w.h,
                })
                .collect(),
        })
        .collect();
    text_select::flatten(&xlines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview_worker::{PdfTextLineWire, PdfTextWordWire};

    #[test]
    fn wire_lines_flatten_to_shared_char_cells() {
        let lines = vec![PdfTextLineWire {
            t: "你好 world".into(),
            x: 0.1,
            y: 0.1,
            w: 0.5,
            h: 0.03,
            words: vec![
                PdfTextWordWire {
                    t: "你".into(),
                    x: 0.1,
                    y: 0.1,
                    w: 0.03,
                    h: 0.03,
                },
                PdfTextWordWire {
                    t: "好".into(),
                    x: 0.13,
                    y: 0.1,
                    w: 0.03,
                    h: 0.03,
                },
                PdfTextWordWire {
                    t: "world".into(),
                    x: 0.2,
                    y: 0.1,
                    w: 0.1,
                    h: 0.03,
                },
            ],
        }];
        let chars = flatten(&lines);
        assert_eq!(chars.len(), 7);
        assert_eq!(selection_text(&chars, 0, 6), "你好 world");
        // 落点命中字格 → 双击选整行
        let idx = nearest_char(&chars, 0.205, 0.115).unwrap();
        assert_eq!(chars[idx].text, "w");
        let sel = press(0, &chars, 0.205, 0.115, true).unwrap();
        assert!(!sel.dragging);
        assert_eq!(sel.range(), (0, 6));
    }
}
