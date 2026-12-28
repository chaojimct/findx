//! M1 富格式抽取：OOXML（docx/xlsx/pptx）+ PDF（原生文本）。
//!
//! 策略（纯 Rust，无 Office 依赖）：
//! - docx/xlsx/pptx 本质是 zip 包里的 XML：`zip` 解包 + `quick-xml` 只取文本节点。
//! - pdf 用 `pdf-extract`（排版文本抽取；扫描版图片型 PDF 无文本层，M2 走 OCR）。
//! - 毒文件（zip 炸弹/损坏 XML/加密 pdf）一律返回 `Error::Extract`，调用方计数跳过。

use std::io::{Cursor, Read, Seek};
use std::path::Path;

use crate::{Error, Result};

/// 富格式单文件解压/解析上限（ooxml 解压后可能膨胀 10 倍以上）。
pub const RICH_MAX_XML_BYTES: usize = 256 * 1024 * 1024;

/// 一个 OOXML/ODF 包所有 part 实际解压字节的合计上限。
/// 不信任中央目录声明的大小：按 `Read` 实际读到的字节扣预算。
const PACKAGE_BUDGET: u64 = 1 << 30;

/// `word/document.xml` 的 `<w:t>`、sheet/slide 的 `<t>`/`<a:t>`：后缀匹配即可，
/// 忽略命名空间前缀差异（`w:t` vs 裸 `t`），大小写不敏感。
fn is_text_element(name: &str) -> bool {
    name.eq_ignore_ascii_case("w:t")
        || name.eq_ignore_ascii_case("t")
        || name.eq_ignore_ascii_case("a:t")
}

/// 从 zip 包内的 XML 文件收集所有文本节点（流式，不全量建 DOM）。
fn collect_zip_xml_text(zip_path: &Path, inner_names: &[&str]) -> Result<String> {
    collect_zip_xml_text_any(zip_path, inner_names, &[])
}

/// 固定 part + 按**前缀**匹配的 part 一起收集：
/// 页眉页脚（header4+ 等编号不固定）、脚注尾注、批注、图表/SmartArt 文本。
fn collect_zip_xml_text_any(zip_path: &Path, fixed: &[&str], prefixes: &[&str]) -> Result<String> {
    let f =
        std::fs::File::open(zip_path).map_err(|e| Error::Io(zip_path.display().to_string(), e))?;
    collect_zip_xml_text_any_reader(&zip_path.display().to_string(), f, fixed, prefixes)
}

/// W7：从已打开的只读文件/句柄解析 zip/XML，不再按路径二次打开（消除 TOCTOU）。
fn collect_zip_xml_text_any_reader<R: Read + Seek>(
    tag: &str,
    reader: R,
    fixed: &[&str],
    prefixes: &[&str],
) -> Result<String> {
    let mut zip = zip::ZipArchive::new(reader)
        .map_err(|e| Error::Extract(tag.to_string(), format!("zip 打开失败: {e}")))?;
    let mut names: Vec<String> = fixed.iter().map(|s| (*s).to_string()).collect();
    if !prefixes.is_empty() {
        let mut matched: Vec<String> = zip
            .file_names()
            .filter_map(|n| n.ok())
            .filter(|n| prefixes.iter().any(|p| n.starts_with(p)))
            .map(|s| s.to_string())
            .collect();
        matched.sort();
        for n in matched {
            if !names.iter().any(|x| x == &n) {
                names.push(n);
            }
        }
    }
    let mut out = String::new();
    let mut budget = PACKAGE_BUDGET;
    for inner in &names {
        let entry = match zip.by_name(inner) {
            Ok(e) => e,
            Err(_) => continue, // 缺某个 part（如无 sharedStrings）是合法现象，跳过
        };
        let limit = budget.min(RICH_MAX_XML_BYTES as u64);
        if entry.size() > limit {
            return Err(Error::Extract(
                tag.to_string(),
                format!("{inner} 过大（{}B），超过解压预算", entry.size()),
            ));
        }
        let mut xml = String::new();
        entry
            .take(limit.saturating_add(1))
            .read_to_string(&mut xml)
            .map_err(|e| {
                Error::Extract(tag.to_string(), format!("{inner} 读取失败: {e}"))
            })?;
        if xml.len() as u64 > limit {
            return Err(Error::Extract(
                tag.to_string(),
                format!("{inner} 实际解压超过预算（{}B）", xml.len()),
            ));
        }
        budget = budget.saturating_sub(xml.len() as u64);
        collect_xml_text(&xml, &mut out).map_err(|e| {
            Error::Extract(tag.to_string(), format!("{inner} 解析失败: {e}"))
        })?;
        out.push('\n');
    }
    Ok(out)
}

/// `&entity;`（quick-xml 0.42 的 `Event::GeneralRef`）解析成字符串。
fn general_ref(r: quick_xml::events::BytesRef<'_>) -> String {
    let name = r.into_inner();
    let raw = format!("&{};", name.as_ref());
    quick_xml::escape::unescape(&raw)
        .map(|c| c.into_owned())
        .unwrap_or_default()
}

fn collect_xml_text(xml: &str, out: &mut String) -> std::result::Result<(), String> {
    use quick_xml::events::Event;
    use quick_xml::reader::Reader;
    let mut reader = Reader::from_str(xml);
    // 不 trim：实体（&amp;）前后依赖原始空格，trim 掉就成了 "Safe &local"。
    // 以每个 <w:t>/<a:t> 为单位收集，结束时统一压缩空白。
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut in_text = false;
    let mut run = String::new();
    loop {
        match reader
            .read_event_into(&mut buf)
            .map_err(|e| e.to_string())?
        {
            Event::Start(ref e) => {
                if is_text_element(e.name().as_ref()) {
                    in_text = true;
                    run.clear();
                }
            }
            Event::End(ref e) => {
                if in_text && is_text_element(e.name().as_ref()) {
                    let s = run.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !s.is_empty() {
                        out.push_str(&s);
                        out.push(' ');
                    }
                    run.clear();
                    in_text = false;
                }
            }
            Event::Text(e) if in_text => {
                let raw = e.into_inner();
                let unescaped = quick_xml::escape::unescape(raw.as_ref())
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| raw.into_owned());
                run.push_str(&unescaped);
            }
            Event::GeneralRef(r) if in_text => {
                run.push_str(&general_ref(r));
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(())
}

/// Plain text of an OpenDocument package (`.odt`/`.odp`): `content.xml` text
/// nodes, with paragraph/heading/row boundaries and cell tabs. Binary data
/// (embedded images) is skipped.
pub fn extract_odf_text(path: &Path) -> Result<String> {
    let f = std::fs::File::open(path).map_err(|e| Error::Io(path.display().to_string(), e))?;
    extract_odf_reader(&path.display().to_string(), f)
}

fn extract_odf_reader<R: Read + Seek>(tag: &str, reader: R) -> Result<String> {
    let mut zip = zip::ZipArchive::new(reader)
        .map_err(|e| Error::Extract(tag.to_string(), format!("zip 打开失败: {e}")))?;
    let mut entry = zip.by_name("content.xml").map_err(|e| {
        Error::Extract(tag.to_string(), format!("缺少 content.xml: {e}"))
    })?;
    if entry.size() > RICH_MAX_XML_BYTES as u64 {
        return Err(Error::Extract(
            tag.to_string(),
            "content.xml 超过解压上限".into(),
        ));
    }
    let mut xml = String::new();
    entry
        .take(RICH_MAX_XML_BYTES as u64 + 1)
        .read_to_string(&mut xml)
        .map_err(|e| {
            Error::Extract(tag.to_string(), format!("content.xml 读取失败: {e}"))
        })?;
    if xml.len() > RICH_MAX_XML_BYTES {
        return Err(Error::Extract(
            tag.to_string(),
            "content.xml 超过解压上限".into(),
        ));
    }

    use quick_xml::events::Event;
    use quick_xml::Reader;
    let mut r = Reader::from_str(&xml);
    r.config_mut().trim_text(false);
    let mut out = String::new();
    let mut in_binary = 0usize;
    let mut buf = Vec::new();
    loop {
        match r.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name();
                let n = name.as_ref();
                if n == "binary-data" {
                    in_binary += 1;
                } else if in_binary == 0 && matches!(n, "p" | "h" | "table-row") {
                    out.push('\n');
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name();
                let n = name.as_ref();
                if n == "binary-data" {
                    in_binary = in_binary.saturating_sub(1);
                } else if in_binary == 0 && n == "table-cell" {
                    out.push('\t');
                }
            }
            Ok(Event::Text(t)) if in_binary == 0 => {
                let s = t.as_ref();
                out.push_str(
                    &quick_xml::escape::unescape(s)
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| s.to_string()),
                );
            }
            Ok(Event::GeneralRef(r)) if in_binary == 0 => out.push_str(&general_ref(r)),
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let text = out
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return Err(Error::Extract(
            tag.to_string(),
            "odf 无文本（图片型文档走 OCR）".into(),
        ));
    }
    Ok(text)
}

pub fn extract_docx(path: &Path) -> Result<String> {
    let f = std::fs::File::open(path).map_err(|e| Error::Io(path.display().to_string(), e))?;
    extract_docx_reader(&path.display().to_string(), f)
}

fn extract_docx_reader<R: Read + Seek>(tag: &str, reader: R) -> Result<String> {
    // 正文 + **所有**页眉页脚（header4..N 编号不固定）+ 脚注/尾注 + 批注
    // + 图表/SmartArt 文本。此前只收 header1-3/footer1-3，页码靠后的
    // 页眉页脚和脚注尾注都搜不到。
    let t = collect_zip_xml_text_any_reader(
        tag,
        reader,
        &["word/document.xml"],
        &[
            "word/header",
            "word/footer",
            "word/footnotes",
            "word/endnotes",
            "word/comments",
            "word/charts/",
            "word/diagrams/",
        ],
    )?;
    if t.trim().is_empty() {
        return Err(Error::Extract(
            tag.to_string(),
            "docx 无正文文本（图片型/空文档走 M2 OCR）".into(),
        ));
    }
    Ok(t)
}

pub fn extract_xlsx(path: &Path) -> Result<String> {
    extract_sheet_book(path)
}

/// 老二进制 `.xls`（BIFF）：calamine 原生支持，索引/预览与 xlsx 同路。
/// 此前该格式无文本后备，只能走系统预览处理器。
pub fn extract_xls(path: &Path) -> Result<String> {
    extract_sheet_book(path)
}

/// xls/xlsx（乃至 xlsb/ods，白名单只放行 xls/xlsx）统一走 calamine 结构化读：
/// 按行列输出 `{列字母}{行号}: 值`（与旧手写解析同格式，网格预览可直接复用地址），
/// 工作表名追加在末尾（旧行为：表名可搜，1.2.941 修过表名搜不到的教训）。
pub(crate) fn extract_sheet_book(path: &Path) -> Result<String> {
    use calamine::{open_workbook, open_workbook_auto, Data, Reader, Xlsx};
    let mut out = String::new();
    match open_workbook_auto(path) {
        Ok(mut b) => dump_sheet_book(&mut b, &mut out),
        Err(first) => {
            // 扩展名撒谎的常见情形：内容是 OOXML zip 却挂着 .xls 后缀
            //（calamine 按 BIFF 走直接报 Invalid OLE）。嗅探 ZIP 魔数后
            // 按 Xlsx 重试一次；仍失败则报原文（保留首错信息）。
            let is_zip = std::fs::File::open(path)
                .and_then(|mut f| {
                    use std::io::Read;
                    let mut magic = [0u8; 4];
                    f.read_exact(&mut magic).map(|_| magic)
                })
                .map(|m| m == *b"PK\x03\x04")
                .unwrap_or(false);
            if !is_zip {
                return Err(Error::Extract(
                    path.display().to_string(),
                    format!("表格打开失败: {first}"),
                ));
            }
            let mut xb = open_workbook::<Xlsx<_>, _>(path).map_err(|e| {
                Error::Extract(
                    path.display().to_string(),
                    format!("表格打开失败（zip 回退亦失败，首错: {first}；回退错: {e})"),
                )
            })?;
            dump_sheet_book(&mut xb, &mut out);
        }
    }
    // 批注 / 批注线程 / 表内文本框：评审意见常写在批注里，此前完全没索引。
    // 老 BIFF .xls 不是 zip，这里会失败 → 忽略（单元格值已覆盖）。
    if let Ok(extra) = collect_zip_xml_text_any(
        path,
        &[],
        &["xl/comments", "xl/threadedComments/", "xl/drawings/"],
    ) {
        if !extra.trim().is_empty() {
            out.push('\n');
            out.push_str(&extra);
        }
    }
    // 工作表名也可搜（旧行为保留）。
    // 注：表名追加在 dump 之后，避免与单元格同行混淆（旧格式约定）。
    if out.trim().is_empty() {
        return Err(Error::Extract(
            path.display().to_string(),
            "表格无文本（纯空表走跳过）".into(),
        ));
    }
    Ok(out)
}

/// Excel 序列号（1900 日期系统）→ "YYYY-MM-DD"/"HH:MM"。
///
/// calamine 的 `Data::DateTime` Display 只打印序列号（44866），直接入库会让
/// "2022" 搜不到日期格；这里按日历换算成 ISO 文本（预览侧同一套算法）。
fn excel_serial_to_text(serial: f64) -> String {
    if !serial.is_finite() || serial < 0.0 {
        return serial.to_string();
    }
    let days = serial.floor() as i64;
    let frac = serial - days as f64;
    let secs = (frac * 86400.0).round() as i64;
    let whole = secs % 86400;
    let mut day_index = days;
    if day_index > 59 {
        day_index -= 1; // Excel 把 1900-02-29 当闰日
    }
    let (y, m, d) = civil_from_days(day_index + days_from_civil(1899, 12, 31));
    if days == 0 {
        return format!("{:02}:{:02}", whole / 3600, (whole % 3600) / 60);
    }
    let mut out = format!("{y:04}-{m:02}-{d:02}");
    if secs > 0 {
        out.push_str(&format!(" {:02}:{:02}", whole / 3600, (whole % 3600) / 60));
    }
    out
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 工作簿 → `{列字母}{行号}: 值` 文本（与旧手写解析同格式）+ 末尾工作表名。
/// 泛型 over calamine `Reader`：auto 探测的 `Sheets` 枚举与显式 `Xlsx` 共用同一逻辑。
fn dump_sheet_book<RS: std::io::Read + std::io::Seek>(
    book: &mut impl calamine::Reader<RS>,
    out: &mut String,
) {
    use calamine::{Data, Reader};
    for name in book.sheet_names() {
        let range = match book.worksheet_range(&name) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for (ri, row) in range.rows().enumerate() {
            for (ci, cell) in row.iter().enumerate() {
                if matches!(cell, Data::Empty) {
                    continue;
                }
                out.push_str(&col_letters(ci));
                out.push_str(&(ri + 1).to_string());
                out.push_str(": ");
                match cell {
                    // 日期格按 ISO 文本入库（否则存的是 44866，搜 "2022" 搜不到）。
                    Data::DateTime(dt) => out.push_str(&excel_serial_to_text(dt.as_f64())),
                    other => out.push_str(&other.to_string()),
                }
                out.push('\t');
            }
            out.push('\n');
        }
    }
    for name in book.sheet_names() {
        out.push_str(&name);
        out.push(' ');
    }
}

/// 0 基列下标 → A..Z, AA.. 字母（网格预览与索引共用同一地址写法）。
fn col_letters(mut ci: usize) -> String {
    let mut s = Vec::new();
    loop {
        s.push((b'A' + (ci % 26) as u8) as char);
        if ci < 26 {
            break;
        }
        ci = ci / 26 - 1;
    }
    s.iter().rev().collect()
}

pub fn extract_pptx(path: &Path) -> Result<String> {
    let f = std::fs::File::open(path).map_err(|e| Error::Io(path.display().to_string(), e))?;
    extract_pptx_reader(&path.display().to_string(), f)
}

fn extract_pptx_reader<R: Read + Seek>(tag: &str, reader: R) -> Result<String> {
    let mut zip = zip::ZipArchive::new(reader)
        .map_err(|e| Error::Extract(tag.to_string(), format!("zip 打开失败: {e}")))?;
    let slides: Vec<String> = zip
        .file_names()
        .filter_map(|n| n.ok())
        .filter(|n| {
            n.starts_with("ppt/slides/slide")
                || n.starts_with("ppt/notesSlides/notesSlide")
                || n.starts_with("ppt/charts/")
                || n.starts_with("ppt/diagrams/")
        })
        .map(|s| s.into_owned())
        .collect();
    if slides.is_empty() {
        return Err(Error::Extract(
            tag.to_string(),
            "pptx 无幻灯片 part".into(),
        ));
    }
    let mut out = String::new();
    let mut budget = PACKAGE_BUDGET;
    for name in slides {
        let entry = match zip.by_name(&name) {
            Ok(e) => e,
            Err(_) => continue,
        };
        let limit = budget.min(RICH_MAX_XML_BYTES as u64);
        if entry.size() > limit {
            continue;
        }
        let mut xml = String::new();
        if entry
            .take(limit.saturating_add(1))
            .read_to_string(&mut xml)
            .is_err()
            || xml.len() as u64 > limit
        {
            continue;
        }
        budget = budget.saturating_sub(xml.len() as u64);
        let mut tmp = String::new();
        if collect_xml_text(&xml, &mut tmp).is_ok() {
            out.push_str(&tmp);
            // W5 DocText 映射：幻灯片之间用换页符分隔，缓存文本可按 \x0c 还原页码。
            out.push('\u{000c}');
            out.push('\n');
        }
    }
    if out.trim().is_empty() {
        return Err(Error::Extract(
            tag.to_string(),
            "pptx 无文本（图片型幻灯走 M2 OCR）".into(),
        ));
    }
    Ok(out)
}

/// 工作表（xlsx/xls/xlsb/ods）从已打开/已读入的字节解析（W7 worker 句柄路径，不再按路径打开）。
fn extract_sheet_reader<R: Read + Seek>(tag: &str, reader: R) -> Result<String> {
    use calamine::{open_workbook_auto_from_rs, open_workbook_from_rs, Reader, Xlsx};
    let mut bytes = Vec::new();
    let mut limited = reader.take(RICH_MAX_XML_BYTES as u64 * 2 + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| Error::Extract(tag.to_string(), format!("表格读取失败: {e}")))?;
    if bytes.len() as u64 > RICH_MAX_XML_BYTES as u64 * 2 {
        return Err(Error::Extract(
            tag.to_string(),
            "表格文件超过 512MB 上限".into(),
        ));
    }
    let mut out = String::new();
    let first = match open_workbook_auto_from_rs(Cursor::new(bytes.as_slice())) {
        Ok(mut b) => {
            dump_sheet_book(&mut b, &mut out);
            None
        }
        Err(e) => Some(e.to_string()),
    };
    if let Some(first) = first {
        let mut xb = open_workbook_from_rs::<Xlsx<_>, _>(Cursor::new(bytes.as_slice())).map_err(|e| {
            Error::Extract(tag.to_string(), format!("表格打开失败（首错: {first}；zip 回退错: {e}）"))
        })?;
        dump_sheet_book(&mut xb, &mut out);
    }
    if let Ok(extra) = collect_zip_xml_text_any_reader(
        tag,
        Cursor::new(bytes.as_slice()),
        &[],
        &["xl/comments", "xl/threadedComments/", "xl/drawings/"],
    ) {
        if !extra.trim().is_empty() {
            out.push('\n');
            out.push_str(&extra);
        }
    }
    if out.trim().is_empty() {
        return Err(Error::Extract(
            tag.to_string(),
            "表格无文本（纯空表走跳过）".into(),
        ));
    }
    Ok(out)
}

/// W7：按**已打开的文件句柄**（worker 继承/复制句柄）抽取 OOXML/ODF/表格，
/// worker 内不再按路径二次打开，消除解析期 TOCTOU。
pub fn extract_by_handle(ext: &str, file: std::fs::File) -> Result<String> {
    let tag = format!("<handle:{ext}>");
    match ext {
        "docx" | "docm" | "dotx" | "dotm" => extract_docx_reader(&tag, file),
        "xlsx" | "xlsm" | "xltx" | "xltm" | "xls" | "xlsb" | "ods" => {
            extract_sheet_reader(&tag, file)
        }
        "odt" | "odp" | "otp" => extract_odf_reader(&tag, file),
        "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm" => extract_pptx_reader(&tag, file),
        _ => Err(Error::Extract(tag, format!("不支持的 office 扩展名: {ext}"))),
    }
}

/// worker 基础设施错误（崩溃/超时/池降级）时才允许纯 Rust 兜底，且只对
/// 小文件兜底；大 PDF 走纯 Rust 解析可能卡住单个分片数分钟。
const PDF_FALLBACK_MAX_BYTES: u64 = 8 * 1024 * 1024;

fn should_run_pdf_fallback(file_size: u64) -> bool {
    file_size <= PDF_FALLBACK_MAX_BYTES
}

pub fn extract_pdf(path: &Path) -> Result<String> {
    extract_pdf_with_file(path, None)
}

/// 与 [`extract_pdf`] 相同，但可以传入调用方**已打开**的文件句柄：worker 侧
/// 不再按路径二次打开（冷盘上省掉 30 ms/篇 的目录项解析）。
/// 句柄无法复制/worker 不支持句柄时自动回落到路径路径。
pub fn extract_pdf_with_file(path: &Path, file: Option<std::fs::File>) -> Result<String> {
    // 主路径：worker 进程池里的 pdfium（Chrome 同款，又快又不崩 CJK）。
    // `FINDX_PDFIUM=0` 强制走纯 Rust 兜底（hang 二分开关，默认开 pdfium）。
    if std::env::var("FINDX_PDFIUM").as_deref() != Ok("0") {
        if let Some(pool) = crate::pdf_pool::global() {
            let res = match file {
                Some(f) => pool.extract_opt_handle(path, f),
                None => pool.extract_opt(path),
            };
            match res {
                Ok(Some(t)) => return nonempty_or_scan_err(path, t),
                Ok(None) => {
                    // pdfium 明确表示无文本层/解析失败（扫描件、畸形 PDF）：
                    // 直接记失败（NeedsOcr），不再用慢速纯 Rust 解析器重试。
                    return Err(Error::Extract(
                        path.display().to_string(),
                        "pdf 无文本层（扫描版走 M2 OCR）".into(),
                    ));
                }
                Err(_) => {
                    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX);
                    if !should_run_pdf_fallback(size) {
                        return Err(Error::Extract(
                            path.display().to_string(),
                            format!("pdf worker 失败且文件较大（{size} B），跳过纯 Rust 回退"),
                        ));
                    }
                    return extract_pdf_fallback(path).and_then(|t| nonempty_or_scan_err(path, t));
                }
            }
        }
    }
    extract_pdf_fallback(path).and_then(|t| nonempty_or_scan_err(path, t))
}

/// worker 进程不可用/崩溃/超时时，失败直接记失败（调用方计数跳过），
/// 不再回退进程内 pdfium（进程内并发会挂起整个进程，见 pdf_pool 文档）。
fn nonempty_or_scan_err(path: &Path, text: String) -> Result<String> {
    if text.trim().is_empty() {
        return Err(Error::Extract(
            path.display().to_string(),
            "pdf 无文本层（扫描版走 M2 OCR）".into(),
        ));
    }
    Ok(text)
}

/// 纯 Rust 兜底（慢；非常见编码会 panic，已接住转失败计数）。
/// 公开仅供 benchmark 对比主路径；业务代码一律走 [`extract_pdf`]。
#[doc(hidden)]
pub fn extract_pdf_fallback(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).map_err(|e| Error::Io(path.display().to_string(), e))?;
    // pdf-extract 遇到不支持的编码（如中文 PDF 常见的 UniGB-UCS2-H）会直接 panic
    // 而不是返回 Err；一个毒文件不能把整个构建线程（rayon worker）带走，
    // 兜底转成 Extract 错误，由调用方计数跳过。
    // 注意：panic 触发时默认 hook 仍会往 stderr 打一行“thread panicked”，
    // 这是 catch 之前的无害噪音（毒 PDF 越多行数越多），真正的信号看 失败 计数。
    // 不换全局 hook：set_hook 进程级，多线程下会互相覆盖，因小失大。
    let text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pdf_extract::extract_text_from_mem(&bytes)
    }))
    .map_err(|payload| {
        let msg = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_else(|| "pdf 解析器 panic".to_string());
        Error::Extract(
            path.display().to_string(),
            format!("pdf 解析失败（{msg}；加密/损坏/非常见编码走 M2）"),
        )
    })?
    .map_err(|e| {
        Error::Extract(
            path.display().to_string(),
            format!("pdf 解析失败（加密/损坏/图片型走 M2）: {e}"),
        )
    })?;
    if text.trim().is_empty() {
        return Err(Error::Extract(
            path.display().to_string(),
            "pdf 无文本层（扫描版走 M2 OCR）".into(),
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    #[test]
    fn odf_text_skips_binary_data() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.odt");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&p).unwrap());
        let opt = zip::write::SimpleFileOptions::default();
        z.start_file("content.xml", opt).unwrap();
        z.write_all(
            r#"<office:document-content xmlns:office="o" xmlns:text="t" xmlns:table="tb"><office:body><text:h>标题</text:h><text:p>正文 <text:span>粗体</text:span></text:p><table:table><table:table-row><table:table-cell><text:p>甲</text:p></table:table-cell><table:table-cell><text:p>乙</text:p></table:table-cell></table:table-row></table:table><office:binary-data>AAAA</office:binary-data></office:body></office:document-content>"#
                .as_bytes(),
        )
        .unwrap();
        z.finish().unwrap();
        let text = super::extract_odf_text(&p).unwrap();
        assert!(text.contains("标题"));
        assert!(text.contains("正文"));
        assert!(text.contains("粗体"));
        assert!(text.contains("甲"));
        assert!(text.contains("乙"));
        assert!(!text.contains("AAAA"));
    }
    use super::*;
    use std::io::Write;

    /// 内存合成最小 docx（zip + document.xml），不依赖外部样本。
    fn make_docx(dir: &std::path::Path, name: &str, body_xml: &str) -> std::path::PathBuf {
        let p = dir.join(name);
        let f = std::fs::File::create(&p).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        zip.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(
            format!(
                r#"<?xml version="1.0"?><w:document xmlns:w="x"><w:body>{body_xml}</w:body></w:document>"#
            )
            .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();
        p
    }

    #[test]
    fn docx_text_nodes() {
        let d = tempfile::tempdir().unwrap();
        let p = make_docx(
            d.path(),
            "a.docx",
            "<w:p><w:r><w:t>全文搜索</w:t></w:r><w:r><w:t>hello</w:t></w:r></w:p>",
        );
        let t = extract_docx(&p).unwrap();
        assert!(t.contains("全文搜索"), "{t}");
        assert!(t.contains("hello"), "{t}");
    }

    #[test]
    fn docx_empty_is_error() {
        let d = tempfile::tempdir().unwrap();
        let p = make_docx(d.path(), "e.docx", "<w:p></w:p>");
        assert!(extract_docx(&p).is_err());
    }

    /// 页眉页脚编号不固定（header4 起）、脚注/尾注/批注也要进索引。
    #[test]
    fn docx_header_footnote_endnote_comment_indexed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("parts.docx");
        let f = std::fs::File::create(&p).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opt = zip::write::SimpleFileOptions::default();
        let parts = [
            (
                "word/document.xml",
                r#"<?xml version="1.0"?><w:document xmlns:w="x"><w:body><w:p><w:r><w:t>正文</w:t></w:r></w:p></w:body></w:document>"#,
            ),
            (
                "word/header4.xml",
                r#"<?xml version="1.0"?><w:hdr xmlns:w="x"><w:p><w:r><w:t>第四页眉秘密词</w:t></w:r></w:p></w:hdr>"#,
            ),
            (
                "word/footnotes.xml",
                r#"<?xml version="1.0"?><w:footnotes xmlns:w="x"><w:footnote><w:p><w:r><w:t>脚注甲</w:t></w:r></w:p></w:footnote></w:footnotes>"#,
            ),
            (
                "word/endnotes.xml",
                r#"<?xml version="1.0"?><w:endnotes xmlns:w="x"><w:endnote><w:p><w:r><w:t>尾注乙</w:t></w:r></w:p></w:endnote></w:endnotes>"#,
            ),
            (
                "word/comments.xml",
                r#"<?xml version="1.0"?><w:comments xmlns:w="x"><w:comment><w:p><w:r><w:t>批注丙</w:t></w:r></w:p></w:comment></w:comments>"#,
            ),
        ];
        for (n, body) in parts {
            zip.start_file(n, opt).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        let t = extract_docx(&p).unwrap();
        for want in ["正文", "第四页眉秘密词", "脚注甲", "尾注乙", "批注丙"] {
            assert!(t.contains(want), "missing {want}: {t}");
        }
    }

    #[test]
    fn broken_zip_is_error_not_panic() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("bad.docx");
        std::fs::write(&p, b"not a zip at all").unwrap();
        assert!(extract_docx(&p).is_err());
        assert!(extract_xlsx(&p).is_err());
        assert!(extract_pptx(&p).is_err());
    }

    #[test]
    fn col_letters_boundaries() {
        assert_eq!(col_letters(0), "A");
        assert_eq!(col_letters(25), "Z");
        assert_eq!(col_letters(26), "AA");
        assert_eq!(col_letters(27), "AB");
        assert_eq!(col_letters(51), "AZ");
        assert_eq!(col_letters(52), "BA");
    }

    /// 内存合成最小 xlsx（sharedStrings + sheet + workbook），验证 calamine 路：
    /// 共享字符串/数字原样、A1 地址、表名可搜。
    fn make_xlsx(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        make_xlsx_parts(dir, name, &[])
    }

    /// 同 `make_xlsx`，可追加额外 part（批注/绘图等）。
    fn make_xlsx_parts(
        dir: &std::path::Path,
        name: &str,
        extra: &[(&str, &str)],
    ) -> std::path::PathBuf {
        let p = dir.join(name);
        let f = std::fs::File::create(&p).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opt = zip::write::SimpleFileOptions::default();
        let parts = [
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>"#,
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="费用表" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
            ),
            (
                "xl/sharedStrings.xml",
                r#"<?xml version="1.0"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="1" uniqueCount="1"><si><t>全文搜索</t></si></sst>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><v>42</v></c></row></sheetData></worksheet>"#,
            ),
        ];
        for (n, body) in parts {
            zip.start_file(n, opt).unwrap();
            use std::io::Write;
            zip.write_all(body.as_bytes()).unwrap();
        }
        for (n, body) in extra {
            zip.start_file(*n, opt).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        p
    }

    #[test]
    fn xlsx_calamine_addresses_and_sheet_name() {
        let d = tempfile::tempdir().unwrap();
        let p = make_xlsx(d.path(), "a.xlsx");
        let t = extract_xlsx(&p).unwrap();
        assert!(t.contains("A1: 全文搜索"), "{t}");
        assert!(t.contains("B1: 42"), "{t}");
        assert!(t.contains("费用表"), "{t}");
    }

    #[test]
    fn xls_garbage_is_error_not_panic() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("bad.xls");
        std::fs::write(&p, b"not a BIFF stream at all").unwrap();
        assert!(extract_xls(&p).is_err());
    }

    /// xlsx 批注（xl/comments1.xml）也要可搜。
    #[test]
    fn xlsx_comments_indexed() {
        let d = tempfile::tempdir().unwrap();
        let p = make_xlsx_parts(
            d.path(),
            "c.xlsx",
            &[(
                "xl/comments1.xml",
                r#"<?xml version="1.0"?><comments xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><commentList><comment ref="A1"><text><t>批注丁</t></text></comment></commentList></comments>"#,
            )],
        );
        let t = extract_xlsx(&p).unwrap();
        assert!(t.contains("批注丁"), "{t}");
        assert!(t.contains("A1: 全文搜索"), "{t}");
    }

    /// pptx 备注页（notesSlide）也要可搜（此前只索引 slides）。
    #[test]
    fn pptx_notes_indexed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("n.pptx");
        let f = std::fs::File::create(&p).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opt = zip::write::SimpleFileOptions::default();
        let parts = [
            (
                "ppt/slides/slide1.xml",
                r#"<?xml version="1.0"?><p:sld xmlns:p="p" xmlns:a="a"><a:t>幻灯片标题</a:t></p:sld>"#,
            ),
            (
                "ppt/notesSlides/notesSlide1.xml",
                r#"<?xml version="1.0"?><p:notes xmlns:p="p" xmlns:a="a"><a:t>讲稿备注戊</a:t></p:notes>"#,
            ),
        ];
        for (n, body) in parts {
            zip.start_file(n, opt).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        let t = extract_pptx(&p).unwrap();
        assert!(t.contains("幻灯片标题"), "{t}");
        assert!(t.contains("讲稿备注戊"), "{t}");
    }

    #[test]
    fn xls_with_zip_content_falls_back_to_xlsx() {
        // 真实坏案：OOXML 内容挂着 .xls 后缀（calamine 按 BIFF 走直接报 Invalid OLE）。
        let d = tempfile::tempdir().unwrap();
        let p = make_xlsx(d.path(), "mislabeled.xls");
        let t = extract_xls(&p).unwrap();
        assert!(t.contains("A1: 全文搜索"), "{t}");
        assert!(t.contains("费用表"), "{t}");
    }

    #[test]
    fn pdf_fallback_only_for_small_files() {
        assert!(should_run_pdf_fallback(0));
        assert!(should_run_pdf_fallback(PDF_FALLBACK_MAX_BYTES));
        assert!(!should_run_pdf_fallback(PDF_FALLBACK_MAX_BYTES + 1));
    }

    #[test]
    fn malformed_pdf_is_error_not_panic() {
        // 毒文件（非常见编码/损坏）只能 Err（记失败跳过），绝不能 panic
        // 把构建线程带走。回归：UniGB-UCS2-H 中文 PDF 曾崩掉整轮构建。
        let d = tempfile::tempdir().unwrap();
        let cases: &[&[u8]] = &[
            b"not a pdf at all",
            b"%PDF-1.4 truncated",
            b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n",
        ];
        for (i, data) in cases.iter().enumerate() {
            let p = d.path().join(format!("bad{i}.pdf"));
            std::fs::write(&p, data).unwrap();
            assert!(extract_pdf(&p).is_err(), "case {i}");
        }
    }

    #[test]
    fn docx_xml_entities_resolved() {
        let mut out = String::new();
        collect_xml_text(
            "<w:document><w:p><w:r><w:t>Safe &amp; local</w:t></w:r></w:p></w:document>",
            &mut out,
        )
        .unwrap();
        assert_eq!(out.trim(), "Safe & local");
    }

    #[test]
    fn docx_xml_numeric_refs_resolved() {
        let mut out = String::new();
        collect_xml_text("<w:t>&#x4E2D;文</w:t>", &mut out).unwrap();
        assert_eq!(out.trim(), "中文");
    }

    /// 日期格入库为 ISO 文本（calamine 的 DateTime 显示的是序列号）。
    #[test]
    fn xlsx_date_cells_indexed_as_iso_text() {
        use std::io::Write as _;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("dates.xlsx");
        let f = std::fs::File::create(&p).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opt = zip::write::SimpleFileOptions::default();
        let parts = [
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#,
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="表" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
            ),
            (
                "xl/styles.xml",
                r#"<?xml version="1.0"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cellXfs count="1"><xf numFmtId="14"/></cellXfs></styleSheet>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<?xml version="1.0"?><worksheet><sheetData><row r="1"><c r="A1" s="0"><v>44866</v></c></row></sheetData></worksheet>"#,
            ),
        ];
        for (n, body) in parts {
            zip.start_file(n, opt).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();

        let t = extract_xlsx(&p).unwrap();
        assert!(t.contains("A1: 2022-11-01"), "{t}");
    }
}
