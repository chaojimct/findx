//! PPT/PPTX 版式渲染（P0）：把 `pptx_blocks::Slide.layout/objects` 画成
//! 一张按当前预览宽度缩放的幻灯片卡片。
//!
//! 这是自渲染路径的补充，不改 `render_pptx` 的文字大纲：有 `layout` 的页
//! 走这里，没有的页仍回退到原来的段落流。图表/SmartArt/公式由解析器降级为
//! `Placeholder`，这里画灰色占位框。

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::docx_blocks::{Align, StyledParagraph, StyledRun, TableBlock};
use crate::pptx_blocks::{Deck, Fill, Frame, Geometry, Line, Slide, SlideObject, TextAnchor};
use crate::theme::FindxTokens;

/// Draft mode is used while the slide list is scrolling: no image decode,
/// simplified text and tables. The settled frame renders at full quality.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RenderQuality {
    Draft,
    Full,
}

const IMAGE_CACHE_MAX: usize = 256;
const MAX_PENDING_IMAGES: usize = 8;

enum ImageSlot {
    Pending,
    Ready(Arc<RenderImage>),
    Failed,
}

type ImageCache = Mutex<HashMap<u64, ImageSlot>>;

fn image_cache() -> &'static ImageCache {
    static CACHE: OnceLock<ImageCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

static IMAGE_READY_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PENDING_IMAGES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Bumped whenever a background image decode finishes; the preview polls it
/// and repaints without stalling the scroll on JPEG/PNG decoding.
pub fn image_ready_gen() -> u64 {
    IMAGE_READY_GEN.load(std::sync::atomic::Ordering::Relaxed)
}

fn image_key(bytes: &[u8]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn cached_image(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let key = image_key(bytes);
    if let Ok(c) = image_cache().lock() {
        match c.get(&key) {
            Some(ImageSlot::Ready(img)) => return Some(img.clone()),
            Some(ImageSlot::Pending | ImageSlot::Failed) => return None,
            None => {}
        }
    }
    if PENDING_IMAGES.load(std::sync::atomic::Ordering::Relaxed) >= MAX_PENDING_IMAGES {
        return None;
    }
    if let Ok(mut c) = image_cache().lock() {
        if c.len() >= IMAGE_CACHE_MAX {
            c.retain(|_, v| matches!(v, ImageSlot::Ready(_)));
        }
        c.insert(key, ImageSlot::Pending);
    }
    PENDING_IMAGES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let owned = bytes.to_vec();
    std::thread::spawn(move || {
        let decoded = crate::preview::decode_archive_image(&owned).ok();
        if let Ok(mut c) = image_cache().lock() {
            c.insert(
                key,
                match decoded {
                    Some(img) => ImageSlot::Ready(img),
                    None => ImageSlot::Failed,
                },
            );
        }
        PENDING_IMAGES.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        IMAGE_READY_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
    None
}

fn rgb(c: u32) -> Rgba {
    gpui_kit::rgb(c & 0x00FF_FFFF)
}

fn fill_bg(f: Fill) -> Rgba {
    match f {
        Fill::Solid(c) => rgb(c),
        Fill::Gradient { from, .. } => rgb(from),
        Fill::None => rgb(0xFFFFFF),
    }
}

/// 渲染整个 deck。`width` 是预览正文可用宽度（px）。
pub fn render_deck(
    deck: &Deck,
    hits: &[Range<usize>],
    tokens: &FindxTokens,
    width: f32,
) -> Vec<AnyElement> {
    let width = width.max(160.0);
    let attached_notes: HashSet<usize> = deck
        .slides
        .iter()
        .filter(|s| s.notes_of.is_none() && !s.notes.trim().is_empty())
        .map(|s| s.number)
        .collect();
    let mut out = Vec::with_capacity(deck.slides.len() + 2);
    let mut para_idx = 0usize;
    let mut text_cursor = 0usize;

    for slide in &deck.slides {
        if let Some(n) = slide.notes_of {
            // A note slide whose text is already attached to its page is skipped.
            if attached_notes.contains(&n) {
                para_idx += slide.paragraphs.len();
                continue;
            }
            out.push(render_text_slide(
                deck,
                slide,
                hits,
                tokens,
                &mut para_idx,
                RenderQuality::Full,
            ));
            continue;
        }
        if slide.layout.is_some() {
            out.push(render_layout_slide(
                deck,
                slide,
                hits,
                tokens,
                width,
                &mut text_cursor,
                RenderQuality::Full,
            ));
            para_idx += slide.paragraphs.len();
        } else {
            out.push(render_text_slide(
                deck,
                slide,
                hits,
                tokens,
                &mut para_idx,
                RenderQuality::Full,
            ));
        }
    }
    out
}

/// Deck 里真正要显示的页（备注页作为尾部幻灯片存在时跳过）。
pub fn visible_slides(deck: &Deck) -> Vec<usize> {
    let out: Vec<usize> = deck
        .slides
        .iter()
        .enumerate()
        .filter(|(_, s)| s.notes_of.is_none())
        .map(|(i, _)| i)
        .collect();
    if out.is_empty() {
        (0..deck.slides.len()).collect()
    } else {
        out
    }
}

/// 渲染单页（`deck.slides[i]`），高度固定为当前宽度的幻灯片比例；
/// 供 `uniform_list` 逐页调用。
pub fn render_slide(
    deck: &Deck,
    i: usize,
    hits: &[Range<usize>],
    tokens: &FindxTokens,
    width: f32,
    quality: RenderQuality,
) -> AnyElement {
    let width = width.max(160.0);
    let Some(slide) = deck.slides.get(i) else {
        return div().into_any_element();
    };
    let first_para = if deck.para_slide.is_empty() {
        deck.slides[..i].iter().map(|s| s.paragraphs.len()).sum()
    } else {
        deck.para_slide
            .iter()
            .position(|&s| s == i)
            .unwrap_or(deck.para_starts.len())
    };
    let mut cursor = deck.para_starts.get(first_para).copied().unwrap_or(0);
    if slide.layout.is_some() {
        render_layout_slide(deck, slide, hits, tokens, width, &mut cursor, quality)
    } else {
        let aspect = (deck.width_pt / deck.height_pt.max(1.0)).max(0.1);
        let h = width / aspect;
        let mut para_idx = first_para;
        div()
            .w(px(width))
            .h(px(h))
            .overflow_hidden()
            .mb(px(14.))
            .border_1()
            .border_color(tokens.border_soft)
            .bg(tokens.surface)
            .child(render_text_slide(
                deck,
                slide,
                hits,
                tokens,
                &mut para_idx,
                quality,
            ))
            .into_any_element()
    }
}

fn render_text_slide(
    deck: &Deck,
    slide: &Slide,
    hits: &[Range<usize>],
    tokens: &FindxTokens,
    para_idx: &mut usize,
    quality: RenderQuality,
) -> AnyElement {
    let mut body = v_flex().w_full().pt(px(10.)).pb(px(4.)).gap(px(2.)).child(
        div()
            .w_full()
            .pb(px(4.))
            .border_b_1()
            .border_color(tokens.border_soft)
            .text_xs()
            .text_color(tokens.text_tertiary)
            .child(match slide.notes_of {
                Some(n) => format!("备注（第 {n} 页）"),
                None => format!("第 {} 页", slide.number),
            }),
    );
    for (k, para) in slide.paragraphs.iter().enumerate() {
        if quality == RenderQuality::Draft {
            body = body.child(
                div()
                    .w_full()
                    .text_size(px(if k == 0 { 20.0 } else { 16.0 }))
                    .line_height(px(if k == 0 { 26.0 } else { 21.0 }))
                    .text_color(tokens.text_primary)
                    .child(para.clone()),
            );
            continue;
        }
        let start = deck.para_starts.get(*para_idx + k).copied().unwrap_or(0);
        let ranges = local_hits(para, start, hits);
        let title = k == 0;
        let mut text = StyledText::new(para.clone());
        if !ranges.is_empty() {
            text = text.with_highlights(ranges);
        }
        body = body.child(
            div()
                .w_full()
                .py(px(2.))
                .text_size(px(if title { 20.0 } else { 16.0 }))
                .line_height(px(if title { 30.0 } else { 24.0 }))
                .when(title, |d| d.font_weight(FontWeight::BOLD))
                .text_color(tokens.text_primary)
                .child(text),
        );
    }
    *para_idx += slide.paragraphs.len();
    body.into_any_element()
}

fn render_layout_slide(
    deck: &Deck,
    slide: &Slide,
    hits: &[Range<usize>],
    tokens: &FindxTokens,
    width: f32,
    text_cursor: &mut usize,
    quality: RenderQuality,
) -> AnyElement {
    let layout = slide.layout.as_ref().expect("checked");
    let aspect = (deck.width_pt / deck.height_pt.max(1.0)).max(0.1);
    let h = width / aspect;
    let scale = width / deck.width_pt.max(1.0);

    let mut card = div()
        .relative()
        .w(px(width))
        .h(px(h))
        .overflow_hidden()
        .mb(px(14.))
        .border_1()
        .border_color(tokens.border_soft)
        .bg(fill_bg(layout.background));

    for obj in &layout.objects {
        card = card.child(render_obj(
            deck,
            obj,
            scale,
            hits,
            tokens,
            &deck.plain,
            text_cursor,
            quality,
            0,
        ));
    }
    for obj in &slide.objects {
        card = card.child(render_obj(
            deck,
            obj,
            scale,
            hits,
            tokens,
            &deck.plain,
            text_cursor,
            quality,
            0,
        ));
    }

    // Notes are an overlay inside the card so every list item keeps the same
    // height; uniform_list can then virtualize without measuring each slide.
    if !slide.notes.trim().is_empty() {
        card = card.child(
            div()
                .absolute()
                .left(px(8.))
                .right(px(8.))
                .bottom(px(8.))
                .max_h(px((h * 0.25).clamp(24.0, 120.0)))
                .overflow_hidden()
                .px(px(6.))
                .py(px(3.))
                .rounded_sm()
                .border_1()
                .border_color(tokens.border_soft)
                .bg(tokens.surface_raised)
                .text_xs()
                .text_color(tokens.text_secondary)
                .child(slide.notes.clone()),
        );
    }
    v_flex().w_full().child(card).into_any_element()
}

fn object_frame(o: &SlideObject) -> Frame {
    match o {
        SlideObject::Text { frame, .. }
        | SlideObject::Shape { frame, .. }
        | SlideObject::Picture { frame, .. }
        | SlideObject::Table { frame, .. }
        | SlideObject::Group { frame, .. }
        | SlideObject::Placeholder { frame, .. } => *frame,
    }
}

fn render_obj(
    deck: &Deck,
    o: &SlideObject,
    scale: f32,
    hits: &[Range<usize>],
    tokens: &FindxTokens,
    plain: &str,
    text_cursor: &mut usize,
    quality: RenderQuality,
    depth: usize,
) -> AnyElement {
    if depth > 32 {
        return div().into_any_element();
    }
    let f = object_frame(o);
    if !f.x.is_finite() || !f.y.is_finite() || !f.w.is_finite() || !f.h.is_finite() {
        return div().into_any_element();
    }
    let left = f.x * scale;
    let top = f.y * scale;
    let w = (f.w * scale).max(1.0);
    let h = (f.h * scale).max(1.0);
    let base = div()
        .absolute()
        .left(px(left))
        .top(px(top))
        .w(px(w))
        .h(px(h));

    match o {
        SlideObject::Shape {
            geom, fill, line, ..
        } => shape(base, geom, *fill, *line, w, h),
        SlideObject::Text {
            paragraphs,
            anchor,
            inset,
            autofit,
            placeholder,
            ..
        } => {
            let default_pt = match placeholder.as_deref() {
                Some("title" | "ctrTitle") => 32.0,
                Some("body" | "obj" | "subTitle") => 18.0,
                _ => 18.0,
            };
            let body = text_box(
                paragraphs,
                *anchor,
                *inset,
                *autofit,
                scale,
                hits,
                tokens,
                plain,
                text_cursor,
                quality,
                default_pt,
            );
            base.overflow_hidden().child(body).into_any_element()
        }
        SlideObject::Picture {
            data,
            crop,
            rot,
            flip_h,
            flip_v,
            ..
        } => {
            if quality == RenderQuality::Draft {
                return base
                    .border_1()
                    .border_color(tokens.border_soft)
                    .bg(tokens.surface_raised)
                    .into_any_element();
            }
            let Some(img_data) = cached_image(data) else {
                return base
                    .border_1()
                    .border_color(tokens.border_soft)
                    .bg(tokens.surface_raised)
                    .into_any_element();
            };
            // P0：裁剪/旋转先只做模型保留；显示用 Fill，至少版式位置正确。
            let _ = (crop, rot, flip_h, flip_v);
            base.child(img(img_data).w(px(w)).h(px(h)).object_fit(ObjectFit::Fill))
                .into_any_element()
        }
        SlideObject::Table { table, .. } => {
            if quality == RenderQuality::Draft {
                base.border_1()
                    .border_color(tokens.border_soft)
                    .bg(tokens.surface_raised)
                    .into_any_element()
            } else {
                table_box(base, table, scale, tokens)
            }
        }
        SlideObject::Group {
            child, children, ..
        } => {
            let kx = if child.w.abs() > 0.01 {
                f.w / child.w
            } else {
                1.0
            };
            let ky = if child.h.abs() > 0.01 {
                f.h / child.h
            } else {
                1.0
            };
            let mut group = base;
            for c in children {
                let mut cf = object_frame(c);
                cf.x = f.x + (cf.x - child.x) * kx;
                cf.y = f.y + (cf.y - child.y) * ky;
                cf.w *= kx;
                cf.h *= ky;
                group = group.child(render_obj_with_frame(
                    deck,
                    c,
                    cf,
                    scale,
                    hits,
                    tokens,
                    plain,
                    text_cursor,
                    quality,
                    depth + 1,
                ));
            }
            group.into_any_element()
        }
        SlideObject::Placeholder { label, .. } => base
            .border_1()
            .border_color(tokens.border_soft)
            .bg(tokens.surface_raised)
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .text_color(tokens.text_tertiary)
            .child(label.clone())
            .into_any_element(),
    }
}

fn render_obj_with_frame(
    deck: &Deck,
    o: &SlideObject,
    f: Frame,
    scale: f32,
    hits: &[Range<usize>],
    tokens: &FindxTokens,
    plain: &str,
    text_cursor: &mut usize,
    quality: RenderQuality,
    depth: usize,
) -> AnyElement {
    // Reuse render_obj by temporarily dispatching on a frame-overridden clone.
    // Cloning objects is cheap for the small number of group children.
    let mut o = o.clone();
    match &mut o {
        SlideObject::Text { frame, .. }
        | SlideObject::Shape { frame, .. }
        | SlideObject::Picture { frame, .. }
        | SlideObject::Table { frame, .. }
        | SlideObject::Group { frame, .. }
        | SlideObject::Placeholder { frame, .. } => *frame = f,
    }
    render_obj(
        deck,
        &o,
        scale,
        hits,
        tokens,
        plain,
        text_cursor,
        quality,
        depth,
    )
}

fn shape(base: Div, geom: &Geometry, fill: Fill, line: Option<Line>, w: f32, h: f32) -> AnyElement {
    if matches!(geom, Geometry::Line) {
        return base
            .h(px(line.map_or(1.5, |l| l.width.max(0.75))))
            .bg(rgb(line.map_or(0x808080, |l| l.color)))
            .into_any_element();
    }
    let mut d = base.bg(fill_bg(fill));
    match geom {
        Geometry::RoundRect => d = d.rounded(px((w.min(h) * 0.12).max(2.0))),
        Geometry::Ellipse => d = d.rounded_full(),
        _ => {}
    }
    if let Some(l) = line {
        d = d.border_1().border_color(rgb(l.color));
    }
    d.into_any_element()
}

fn text_box(
    paragraphs: &[StyledParagraph],
    anchor: TextAnchor,
    inset: [f32; 4],
    autofit: Option<f32>,
    scale: f32,
    hits: &[Range<usize>],
    tokens: &FindxTokens,
    plain: &str,
    text_cursor: &mut usize,
    quality: RenderQuality,
    default_pt: f32,
) -> AnyElement {
    let k = autofit
        .filter(|v| v.is_finite() && *v > 0.05 && *v <= 1.0)
        .unwrap_or(1.0);
    let mut body = v_flex()
        .w_full()
        .h_full()
        .px(px(inset[0].max(0.0) * scale))
        .py(px(inset[1].max(0.0) * scale))
        .gap(px(2.0 * scale));
    body = match anchor {
        TextAnchor::Top => body.justify_start(),
        TextAnchor::Center => body.justify_center(),
        TextAnchor::Bottom => body.justify_end(),
    };
    for p in paragraphs {
        let text = p.text();
        if text.trim().is_empty() {
            body = body.child(div().h(px(8.0 * scale)));
            continue;
        }
        if quality == RenderQuality::Draft {
            let size = (default_pt * k * scale * 4.0 / 3.0).clamp(6.0, 80.0);
            body = body.child(
                div()
                    .w_full()
                    .text_size(px(size))
                    .line_height(px(size * 1.2))
                    .text_color(tokens.text_primary)
                    .child(text),
            );
            continue;
        }
        // Locate this paragraph in the deck's plain text with a forward-only
        // cursor: the parser keeps paragraph order, so hits map without a
        // second paragraph index.
        let from = (*text_cursor).min(plain.len());
        // `plain` stores trimmed paragraph text; map the trimmed key back into
        // the styled paragraph so hits apply at the right byte offset.
        let key = text.trim();
        let lead = text.len().saturating_sub(text.trim_start().len());
        let start = plain[from..].find(key).map(|i| from + i).unwrap_or(from);
        let mut next = start.saturating_add(key.len()).min(plain.len());
        while next > 0 && !plain.is_char_boundary(next) {
            next -= 1;
        }
        *text_cursor = next;
        let hit_ranges: Vec<Range<usize>> = hits
            .iter()
            .filter_map(|h| {
                let a = h.start.checked_sub(start)?;
                let b = h.end.checked_sub(start)?;
                if b > a && b <= key.len() {
                    let a = a + lead;
                    let b = b + lead;
                    (text.is_char_boundary(a) && text.is_char_boundary(b)).then_some(a..b)
                } else {
                    None
                }
            })
            .collect();

        let max_pt = p
            .runs
            .iter()
            .map(|r| r.size_pt)
            .fold(0.0f32, f32::max);
        let size_pt = if max_pt > 0.0 { max_pt } else { default_pt };
        let px_size = (size_pt * k * scale * 4.0 / 3.0).clamp(6.0, 400.0);
        let bold = p.runs.iter().any(|r| r.bold);
        let align = p.align;
        let line_spacing = if p.line_spacing > 0.0 {
            p.line_spacing
        } else {
            1.2
        };

        let mut spans = Vec::new();
        let mut cursor = 0usize;
        for r in &p.runs {
            let len = r.text.len();
            if len == 0 {
                continue;
            }
            let run_start = cursor;
            let run_end = cursor + len;
            cursor = run_end;
            let base = run_style(r);
            let mut cuts = vec![run_start, run_end];
            for h in &hit_ranges {
                let a = h.start.max(run_start);
                let b = h.end.min(run_end);
                if b > a {
                    cuts.push(a);
                    cuts.push(b);
                }
            }
            cuts.sort_unstable();
            cuts.dedup();
            for w in cuts.windows(2) {
                let (a, b) = (w[0], w[1]);
                if b <= a {
                    continue;
                }
                let mut st = base.clone();
                if hit_ranges.iter().any(|h| h.start <= a && h.end >= b) {
                    st.background_color = Some(tokens.hit_bg);
                    st.color = Some(tokens.hit_fg);
                }
                spans.push((a..b, st));
            }
        }
        let mut t = StyledText::new(text.clone());
        if !spans.is_empty() {
            t = t.with_highlights(spans);
        }
        let mut line = div()
            .w_full()
            .text_size(px(px_size))
            .line_height(px(px_size * line_spacing))
            .text_color(tokens.text_primary)
            .when(bold, |d| d.font_weight(FontWeight::BOLD))
            .when(p.space_before > 0.0, |d| d.pt(px(p.space_before * scale * 4.0 / 3.0)))
            .child(t);
        line = match align {
            Align::Center => line.flex().justify_center(),
            Align::Right => line.flex().justify_end(),
            _ => line,
        };
        body = body.child(line);
    }
    body.into_any_element()
}

fn run_style(r: &StyledRun) -> HighlightStyle {
    let mut s = HighlightStyle::default();
    if r.bold {
        s.font_weight = Some(FontWeight::BOLD);
    }
    if r.italic {
        s.font_style = Some(FontStyle::Italic);
    }
    if r.underline {
        s.underline = Some(UnderlineStyle {
            color: None,
            thickness: px(1.0),
            wavy: false,
        });
    }
    if let Some(c) = r.color {
        let rr = ((c >> 16) & 0xFF) as f32 / 255.0;
        let gg = ((c >> 8) & 0xFF) as f32 / 255.0;
        let bb = (c & 0xFF) as f32 / 255.0;
        s.color = Some(gpui_kit::hsla(rr, gg, bb, 1.0));
    }
    s
}

fn table_box(base: Div, table: &TableBlock, scale: f32, tokens: &FindxTokens) -> AnyElement {
    let cols = table.rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if cols == 0 {
        return base.into_any_element();
    }
    let mut body = v_flex().w_full().h_full();
    for row in &table.rows {
        let mut line = h_flex().w_full().flex_1();
        for c in 0..cols {
            let text = row
                .get(c)
                .map(|cell| {
                    cell.paragraphs
                        .iter()
                        .map(|p| p.text())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            line = line.child(
                div()
                    .flex_1()
                    .h_full()
                    .border_1()
                    .border_color(tokens.border_soft)
                    .px(px(4.0 * scale))
                    .py(px(2.0 * scale))
                    .text_size(px((12.0 * scale * 4.0 / 3.0).clamp(6.0, 40.0)))
                    .text_color(tokens.text_primary)
                    .child(text),
            );
        }
        body = body.child(line);
    }
    base.child(body).into_any_element()
}

fn local_hits(
    text: &str,
    start: usize,
    hits: &[Range<usize>],
) -> Vec<(Range<usize>, HighlightStyle)> {
    hits.iter()
        .filter_map(|h| {
            let a = h.start.checked_sub(start)?;
            let b = h.end.checked_sub(start)?;
            if b > a && b <= text.len() && text.is_char_boundary(a) && text.is_char_boundary(b) {
                Some((a..b, HighlightStyle::default()))
            } else {
                None
            }
        })
        .collect()
}
