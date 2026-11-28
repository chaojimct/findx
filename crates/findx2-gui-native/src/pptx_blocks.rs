//! pptx 幻灯片模型：quick-xml 解析 slide XML → 每页段落 → GPUI 自绘。
//!
//! 第一版只做「按页分组的文本段落 + 命中高亮」（保留页边界与段落结构），
//! 不做形状绝对定位/图表/动画。文本按 `<a:p>` 分段，`<a:t>` 拼接。

use quick_xml::events::Event;
use quick_xml::Reader;
use std::io::Read;

/// `&entity;`（quick-xml 0.42 的 `Event::GeneralRef`）解析成字符串。
fn general_ref(r: quick_xml::events::BytesRef<'_>) -> String {
    let name = r.into_inner();
    let raw = format!("&{};", name.as_ref());
    quick_xml::escape::unescape(&raw)
        .map(|c| c.into_owned())
        .unwrap_or_default()
}


#[derive(Debug, Clone, Default)]
pub struct Slide {
    /// 1-based 页码（与 PowerPoint 显示一致）；备注页为 0。
    pub number: usize,
    /// 段落文本（按文档顺序）。
    pub paragraphs: Vec<String>,
    /// Some(n) = 这是第 n 页的备注页（索引里已收，预览要能看到）。
    pub notes_of: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct Deck {
    pub slides: Vec<Slide>,
    /// 全文纯文本（页之间 `\n`），供命中映射。
    pub plain: String,
    /// 每段在 plain 中的字节起点（与 (slide, para) 展开顺序一致）。
    pub para_starts: Vec<usize>,
}

/// 老式 .ppt（PowerPoint 97-2003）：从 OLE 的 "PowerPoint Document" 流里
/// 递归扫描 TextCharsAtom(0x0FA0) / TextBytesAtom(0x0FA8)，取出文本；
/// 暂时按段落组成一页，复用 pptx 的幻灯片视图（没有形状/版式）。
pub fn parse_ppt(path: &str) -> Result<Deck, String> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len > 128 * 1024 * 1024 {
        return Err("ppt 超过 128 MiB 上限".into());
    }
    let mut comp = cfb::CompoundFile::open(file).map_err(|e| format!("ppt 打开失败: {e}"))?;
    let mut stream = comp
        .open_stream("PowerPoint Document")
        .map_err(|e| format!("缺少 PowerPoint Document 流: {e}"))?;
    let mut data = Vec::new();
    stream
        .read_to_end(&mut data)
        .map_err(|e| format!("读取 ppt 流失败: {e}"))?;

    // 先按 SlideListWithText 分组（每张幻灯片一组文本）；老文件没有该结构时
    // 退回整篇扫描（原来的一页展示）。
    let mut groups: Vec<Vec<String>> = Vec::new();
    collect_slide_groups(&data, &mut groups);
    if groups.is_empty() {
        let mut raw: Vec<String> = Vec::new();
        walk_ppt_records(&data, &mut raw);
        groups.push(raw);
    }

    let mut deck = Deck::default();
    let mut plain = String::new();
    for (i, group) in groups.into_iter().enumerate() {
        let mut paragraphs: Vec<String> = Vec::new();
        for p in group {
            for line in p.split(['\r', '\u{0b}']) {
                let t = line.trim();
                if !t.is_empty() {
                    paragraphs.push(t.to_string());
                }
            }
        }
        if paragraphs.is_empty() {
            continue;
        }
        let mut slide = Slide {
            number: i + 1,
            paragraphs: Vec::new(),
            notes_of: None,
        };
        for p in paragraphs {
            deck.para_starts.push(plain.len());
            plain.push_str(&p);
            plain.push('\n');
            slide.paragraphs.push(p);
        }
        deck.slides.push(slide);
    }
    if deck.slides.is_empty() {
        return Err("ppt 没有可显示的文本".into());
    }
    // 编号按实际有文本的页重排
    for (i, s) in deck.slides.iter_mut().enumerate() {
        s.number = i + 1;
    }
    deck.plain = plain;
    Ok(deck)
}

/// 从 `PowerPoint Document` 流里按 `SlideListWithText` 分组提取文本。
fn collect_slide_groups(data: &[u8], out: &mut Vec<Vec<String>>) {
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let ver_inst = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let rtype = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        let len = u32::from_le_bytes([
            data[pos + 4],
            data[pos + 5],
            data[pos + 6],
            data[pos + 7],
        ]) as usize;
        pos += 8;
        if pos + len > data.len() {
            break;
        }
        let payload = &data[pos..pos + len];
        if ver_inst & 0x000F == 0x000F {
            if rtype == 0x0FF0 {
                // SlideListWithText：SlidePersistAtom 开始一组，文本原子跟随。
                let mut cur: Vec<String> = Vec::new();
                let mut p2 = 0usize;
                while p2 + 8 <= payload.len() {
                    let rt = u16::from_le_bytes([payload[p2 + 2], payload[p2 + 3]]);
                    let l = u32::from_le_bytes([
                        payload[p2 + 4],
                        payload[p2 + 5],
                        payload[p2 + 6],
                        payload[p2 + 7],
                    ]) as usize;
                    p2 += 8;
                    if p2 + l > payload.len() {
                        break;
                    }
                    let body = &payload[p2..p2 + l];
                    match rt {
                        0x03F3 => {
                            // SlidePersistAtom：上一组结束
                            if !cur.is_empty() {
                                out.push(std::mem::take(&mut cur));
                            }
                        }
                        0x0FA0 => cur.push(decode_utf16(body)),
                        0x0FA8 => cur.push(decode_ansi(body)),
                        _ => {}
                    }
                    p2 += l;
                }
                if !cur.is_empty() {
                    out.push(cur);
                }
            } else {
                collect_slide_groups(payload, out);
            }
        }
        pos += len;
    }
}

fn walk_ppt_records(data: &[u8], out: &mut Vec<String>) {
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let ver_inst = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let rtype = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        let len = u32::from_le_bytes([
            data[pos + 4],
            data[pos + 5],
            data[pos + 6],
            data[pos + 7],
        ]) as usize;
        pos += 8;
        if pos + len > data.len() {
            break;
        }
        let payload = &data[pos..pos + len];
        if ver_inst & 0x000F == 0x000F {
            walk_ppt_records(payload, out);
        } else if rtype == 0x0FA0 {
            out.push(decode_utf16(payload));
        } else if rtype == 0x0FA8 {
            out.push(decode_ansi(payload));
        }
        pos += len;
    }
}

fn decode_utf16(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn decode_ansi(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::GBK.decode(bytes).0.into_owned(),
    }
}

impl Deck {
    /// 命中偏移 → (页码, 段落下标)，用于跳转与页签定位。
pub fn locate(&self, off: usize) -> Option<(usize, usize)> {
        match self.para_starts.binary_search(&off) {
            Ok(i) => Some((i / 1, i)), // 占位：下面用真实映射修正
            Err(0) => Some((0, 0)),
            Err(i) => Some((0, i - 1)),
        }
    }
}


/// 解析 pptx。失败返回 Err（调用方降级文字摘录）。
pub fn parse(path: &str) -> Result<Deck, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len > 64 * 1024 * 1024 {
        return Err("pptx 超过 64 MiB 上限".into());
    }
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("pptx 打开失败: {e}"))?;

    // slide 文件名按数字排序（slide2 在 slide10 前）
    let mut names: Vec<String> = zip
        .file_names()
        .filter_map(|n| n.ok())
        .filter(|n| {
            n.starts_with("ppt/slides/slide") && n.ends_with(".xml") && !n.contains("/_rels/")
        })
        .map(|s| s.into_owned())
        .collect();
    names.sort_by_key(|s| {
        s.trim_start_matches("ppt/slides/slide")
            .trim_end_matches(".xml")
            .parse::<u32>()
            .unwrap_or(0)
    });
    if names.is_empty() {
        return Err("pptx 没有幻灯片".into());
    }

    let mut deck = Deck::default();
    let mut plain = String::new();
    for (i, name) in names.iter().enumerate() {
        let mut xml = String::new();
        {
            let mut f = zip
                .by_name(name)
                .map_err(|e| format!("读取 {name} 失败: {e}"))?;
            if f.size() > 8 * 1024 * 1024 {
                continue;
            }
            f.take(8 * 1024 * 1024)
                .read_to_string(&mut xml)
                .map_err(|e| e.to_string())?;
        }
        let paragraphs = parse_slide_paragraphs(&xml);
        if paragraphs.is_empty() {
            continue;
        }
        let mut slide = Slide {
            number: i + 1,
            paragraphs: Vec::new(),
            notes_of: None,
        };
        for p in paragraphs {
            let t = p;
            if t.trim().is_empty() {
                continue;
            }
            deck.para_starts.push(plain.len());
            plain.push_str(&t);
            plain.push('\n');
            slide.paragraphs.push(t);
        }
        if !slide.paragraphs.is_empty() {
            deck.slides.push(slide);
        }
    }
    if deck.slides.is_empty() {
        return Err("pptx 没有可显示的文本".into());
    }

    // 备注页（notesSlide）：索引侧已收，预览也作为「备注」块显示。
    let mut notes: Vec<String> = zip
        .file_names()
        .filter_map(|n| n.ok())
        .filter(|n| {
            n.starts_with("ppt/notesSlides/notesSlide")
                && n.ends_with(".xml")
                && !n.contains("/_rels/")
        })
        .map(|s| s.into_owned())
        .collect();
    notes.sort_by_key(|s| {
        s.trim_start_matches("ppt/notesSlides/notesSlide")
            .trim_end_matches(".xml")
            .parse::<u32>()
            .unwrap_or(0)
    });
    for name in notes {
        let num = name
            .trim_start_matches("ppt/notesSlides/notesSlide")
            .trim_end_matches(".xml")
            .parse::<usize>()
            .unwrap_or(0);
        let mut xml = String::new();
        {
            let Ok(mut f) = zip.by_name(&name) else { continue };
            if f.size() > 8 * 1024 * 1024 {
                continue;
            }
            if f.take(8 * 1024 * 1024).read_to_string(&mut xml).is_err() {
                continue;
            }
        }
        let paragraphs = parse_slide_paragraphs(&xml);
        let mut slide = Slide {
            number: 0,
            paragraphs: Vec::new(),
            notes_of: Some(num),
        };
        for t in paragraphs {
            if t.trim().is_empty() {
                continue;
            }
            deck.para_starts.push(plain.len());
            plain.push_str(&t);
            plain.push('\n');
            slide.paragraphs.push(t);
        }
        if !slide.paragraphs.is_empty() {
            deck.slides.push(slide);
        }
    }

    deck.plain = plain;
    Ok(deck)
}

/// 从 slide XML 提取段落文本（`<a:p>` 内所有 `<a:t>` 拼接）。
fn parse_slide_paragraphs(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_p = false;
    let mut in_t = false;
    let mut depth_p = 0usize;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                let name = local.as_ref();
                if name == "p" {
                    in_p = true;
                    depth_p += 1;
                    cur.clear();
                } else if name == "t" && in_p {
                    in_t = true;
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "p" => {
                        depth_p = depth_p.saturating_sub(1);
                        if depth_p == 0 {
                            in_p = false;
                            let t = cur.trim().to_string();
                            if !t.is_empty() {
                                out.push(t);
                            }
                            cur.clear();
                        }
                    }
                    "t" => in_t = false,
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => {
                if in_t {
                    let raw = t.into_inner();
                    if let Ok(s) = quick_xml::escape::unescape(raw.as_ref()) {
                        cur.push_str(&s);
                    }
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if in_t {
                    cur.push_str(&general_ref(r));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {

    #[test]
    fn parse_ppt_smoke_env() {
        let Ok(path) = std::env::var("FINDX_PPT_SMOKE") else {
            return;
        };
        let deck = parse_ppt(&path).expect("parse_ppt");
        assert!(!deck.slides.is_empty());
        assert!(!deck.plain.trim().is_empty());
    }
    use super::*;

    #[test]
    fn extracts_paragraphs_in_order() {
        let xml = r#"<p:sld xmlns:a="a" xmlns:p="p"><p:cSld><p:spTree>
            <p:sp><p:txBody>
              <a:p><a:r><a:t>标题一</a:t></a:r></a:p>
              <a:p><a:r><a:t>正文</a:t></a:r><a:r><a:t>续</a:t></a:r></a:p>
            </p:txBody></p:sp>
        </p:spTree></p:cSld></p:sld>"#;
        let ps = parse_slide_paragraphs(xml);
        assert_eq!(ps, vec!["标题一".to_string(), "正文续".to_string()]);
    }

    #[test]
    fn skips_empty_paragraphs() {
        let xml = r#"<a:p><a:t>  </a:t></a:p><a:p><a:t>x</a:t></a:p>"#;
        assert_eq!(parse_slide_paragraphs(xml), vec!["x".to_string()]);
    }

    #[test]
    fn slide_groups_from_slide_list_with_text() {
        fn rec(ver_inst: u16, ty: u16, payload: &[u8]) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(&ver_inst.to_le_bytes());
            v.extend_from_slice(&ty.to_le_bytes());
            v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            v.extend_from_slice(payload);
            v
        }
        let text = |s: &str| -> Vec<u8> {
            let mut v = Vec::new();
            for u in s.encode_utf16() {
                v.extend_from_slice(&u.to_le_bytes());
            }
            v
        };
        // SlideListWithText: atom + 文本 + atom + 文本
        let mut payload = Vec::new();
        payload.extend(rec(0x0000, 0x03F3, &[0u8; 20])); // SlidePersistAtom
        payload.extend(rec(0x0000, 0x0FA0, &text("第一页文本")));
        payload.extend(rec(0x0000, 0x03F3, &[0u8; 20]));
        payload.extend(rec(0x0000, 0x0FA0, &text("第二页文本")));
        let data = rec(0x000F, 0x0FF0, &payload);

        let mut groups = Vec::new();
        collect_slide_groups(&data, &mut groups);
        assert_eq!(groups.len(), 2, "{groups:?}");
        assert!(groups[0][0].contains("第一页文本"));
        assert!(groups[1][0].contains("第二页文本"));
    }
}
