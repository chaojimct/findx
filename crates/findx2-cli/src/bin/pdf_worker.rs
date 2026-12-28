#![allow(
    dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, unused_must_use,
    unused_unsafe, unused_doc_comments, deprecated, unreachable_patterns, unreachable_code, duplicate_macro_attributes,
    forgetting_copy_types,
    clippy::field_reassign_with_default, clippy::doc_lazy_continuation, clippy::manual_is_multiple_of,
    clippy::chunks_exact_to_as_chunks, clippy::type_complexity, clippy::too_many_arguments,
    clippy::unnecessary_cast, clippy::redundant_closure, clippy::useless_conversion,
    clippy::manual_div_ceil, clippy::needless_range_loop, clippy::needless_return,
    clippy::needless_borrow, clippy::unnecessary_map_or, clippy::unnecessary_sort_by,
    clippy::suspicious_open_options, clippy::extend_with_drain, clippy::ptr_arg,
    clippy::explicit_counter_loop, clippy::manual_clamp, clippy::derivable_impls,
    clippy::bool_assert_comparison, clippy::manual_is_ascii_check, clippy::cloned_ref_to_slice_refs,
    clippy::collapsible_if, clippy::single_char_add_str, clippy::manual_range_contains,
    clippy::useless_vec, clippy::drain_collect, clippy::useless_format, clippy::explicit_auto_deref,
    clippy::items_after_test_module, clippy::empty_line_after_doc_comments, clippy::manual_contains,
    clippy::redundant_locals, clippy::manual_inspect, clippy::single_match, clippy::byte_char_slices,
    clippy::identity_op, clippy::manual_ignore_case_cmp, clippy::clone_on_copy,
    clippy::manual_checked_ops, clippy::manual_str_repeat, clippy::manual_pattern_char_comparison,
    clippy::match_single_binding, clippy::needless_bool, clippy::collapsible_match,
    clippy::manual_repeat_n, clippy::let_and_return, clippy::possible_missing_else,
    clippy::question_mark, clippy::needless_borrows_for_generic_args, clippy::if_same_then_else,
    clippy::large_enum_variant, clippy::doc_overindented_list_items, clippy::manual_ok_err,
    clippy::incompatible_msrv, clippy::unused_unit, clippy::drop_non_drop, clippy::len_zero,
    clippy::unnecessary_min_or_max, clippy::assertions_on_constants, clippy::empty_line_after_outer_attr,
    clippy::manual_non_exhaustive, clippy::duplicated_attributes, clippy::option_map_unit_fn, clippy::manual_c_str_literals
)]
// 2.8.7 clippy -D warnings 基线：历史遗留低风险风格/测试 lint 集中豁免，新增逻辑仍需编译与测试通过。
//! pdf-worker：PDF 文本抽取独立进程（被内容索引进程池调用）。
//!
//! 为什么独立进程：pdfium 原生库在多线程进程内并发使用会挂起整个进程
//!（实测：16 worker 首批并发直接 0 CPU 卡死；串行 init 也救不回来）。
//! 独立单线程进程天然免疫：崩/挂只影响单个文件，父进程超时 kill + 重启
//! worker 即可。AnyTXT 的 ATDHelper* 也是同构设计。
//!
//! 协议（stdin/stdout，二进制帧）：
//! - 父 → 子：每行一个 UTF-8 路径（`\n` 分隔）；stdin EOF 则退出。
//! - 子 → 父：u64 LE 长度 + 文本字节；长度为 `u64::MAX` 表示本文件失败。
//! - 子进程启动即绑定 pdfium（exe 旁 `pdfium.dll`，备选系统库）；绑定失败
//!   直接 exit(1)，父进程降级走纯 Rust 兜底。

use std::io::{BufRead, BufReader, Read, Write};

fn main() {
    // W7：worker 主线程自降权（受限令牌 + Low 完整性）；失败不致命，父进程 Job Object 仍兜底。
    let _hardening = findx2_content::sandbox::harden_current_worker();
    let mut args = std::env::args();
    let _exe = args.next();
    match args.next().as_deref() {
        Some("--boxes") => {
            if let Err(e) = boxes_run() {
                eprintln!("pdf-worker boxes fatal: {e}");
                std::process::exit(1);
            }
            return;
        }
        Some("--ifilter") => {
            if let Err(e) = ifilter_run() {
                eprintln!("pdf-worker ifilter fatal: {e}");
                std::process::exit(1);
            }
            return;
        }
        Some("--office") => {
            if let Err(e) = office_run() {
                eprintln!("pdf-worker office fatal: {e}");
                std::process::exit(1);
            }
            return;
        }
        _ => {}
    }
    if let Err(e) = run() {
        eprintln!("pdf-worker fatal: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let pdfium = bind().ok_or_else(|| "pdfium 不可用".to_string())?;
    // 可选 OCR：父进程（pdf_pool）通过环境变量选择组件目录与开关。
    findx2_content::ocr::init_from_env();
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("stdin 读取失败: {e}"))?;
        if n == 0 {
            break; // EOF：父进程结束任务，退出。
        }
        while line.last() == Some(&b'\n') || line.last() == Some(&b'\r') {
            line.pop();
        }
        let text = if line.first() == Some(&1) {
            extract_one_handle(&pdfium, &line[1..])
        } else {
            extract_one(&pdfium, &line)
        };
        match text {
            Some(t) => {
                let b = t.into_bytes();
                out.write_all(&(b.len() as u64).to_le_bytes())
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
                out.write_all(&b)
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
            }
            None => {
                out.write_all(&u64::MAX.to_le_bytes())
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
            }
        }
        out.flush()
            .map_err(|e| format!("stdout 刷新失败: {e}"))?;
    }
    Ok(())
}

/// W7 OOXML/ODF/表格模式：只接受父进程复制进来的只读句柄（`\x01<hex>:<ext>`），不再按路径二次打开。
fn office_run() -> Result<(), String> {
    use std::io::{BufRead, BufReader, Write};
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("stdin 读取失败: {e}"))?;
        if n == 0 {
            break;
        }
        while line.last() == Some(&b'\n') || line.last() == Some(&b'\r') {
            line.pop();
        }
        let result: Option<String> = if line.first() == Some(&1) {
            let spec = String::from_utf8_lossy(&line[1..]).to_string();
            let (hex, ext) = spec.split_once(':').unwrap_or(("", ""));
            match u64::from_str_radix(hex, 16) {
                Ok(h) => {
                    #[cfg(windows)]
                    {
                        use std::os::windows::io::FromRawHandle;
                        let file = unsafe {
                            std::fs::File::from_raw_handle(h as usize as std::os::windows::io::RawHandle)
                        };
                        findx2_content::office::extract_by_handle(ext, file).ok()
                    }
                    #[cfg(not(windows))]
                    {
                        let _ = (h, ext);
                        None
                    }
                }
                Err(_) => None,
            }
        } else {
            // 非句柄行（路径）一律拒绝：防止绕过 TOCTOU 防护。
            None
        };
        match result {
            Some(t) => {
                let b = t.into_bytes();
                out.write_all(&(b.len() as u64).to_le_bytes())
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
                out.write_all(&b)
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
            }
            None => {
                out.write_all(&u64::MAX.to_le_bytes())
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
            }
        }
        out.flush()
            .map_err(|e| format!("stdout 刷新失败: {e}"))?;
    }
    Ok(())
}

/// IFilter 模式（老格式 .doc/.ppt/.msg/.rtf）：协议与 PDF 文本模式相同，
/// 路径行 → u64 LE 长度 + UTF-8 文本；失败回 `u64::MAX`。
fn ifilter_run() -> Result<(), String> {
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("stdin 读取失败: {e}"))?;
        if n == 0 {
            break;
        }
        while line.last() == Some(&b'\n') || line.last() == Some(&b'\r') {
            line.pop();
        }
        let raw = String::from_utf8_lossy(&line);
        let path = std::path::Path::new(raw.as_ref());
        let text = findx2_content::ifilter::extract(path).ok();
        match text {
            Some(t) => {
                let b = t.into_bytes();
                out.write_all(&(b.len() as u64).to_le_bytes())
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
                out.write_all(&b)
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
            }
            None => {
                out.write_all(&u64::MAX.to_le_bytes())
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
            }
        }
        out.flush()
            .map_err(|e| format!("stdout 刷新失败: {e}"))?;
    }
    Ok(())
}

/// 命中框模式（预览高亮用，常驻单进程，串行服务）：
/// argv `--boxes`；stdin 每行一个 JSON job
/// `{"path":"...","page":0,"needles":["..."]}`；
/// stdout 每 job 回 `u64 LE 长度 + JSON`
/// `{"rects":[[x0,y0,x1,y1]...],"page_w":w,"page_h":h}`（点坐标，左上原点），
/// 长度 `u64::MAX` 表示本 job 失败；stdin EOF 则退出。
fn boxes_run() -> Result<(), String> {
    use std::io::BufRead;
    let pdfium = bind().ok_or_else(|| "pdfium 不可用".to_string())?;
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("stdin 读取失败: {e}"))?;
        if n == 0 {
            break;
        }
        let reply: Option<Vec<u8>> = match serde_json::from_slice::<BoxesJob>(&line) {
            Ok(job) if job.pagelens => page_ends_one(&pdfium, &job.path)
                .and_then(|ends| serde_json::to_vec(&serde_json::json!({ "ends": ends })).ok()),
            Ok(job) => boxes_one(&pdfium, &job).and_then(|r| serde_json::to_vec(&r).ok()),
            Err(_) => None,
        };
        match reply {
            Some(b) => {
                out.write_all(&(b.len() as u64).to_le_bytes())
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
                out.write_all(&b)
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
            }
            None => {
                out.write_all(&u64::MAX.to_le_bytes())
                    .map_err(|e| format!("stdout 写入失败: {e}"))?;
            }
        }
        out.flush()
            .map_err(|e| format!("stdout 刷新失败: {e}"))?;
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct BoxesJob {
    path: String,
    #[serde(default)]
    page: u32,
    #[serde(default)]
    needles: Vec<String>,
    /// true = 本次只取「每页文本在全文中的累计结束字节偏移」（命中跳页用）。
    #[serde(default)]
    pagelens: bool,
}

#[derive(serde::Serialize)]
struct BoxesReply {
    rects: Vec<[f32; 4]>,
    page_w: f32,
    page_h: f32,
}

/// ≥64MB 的大 PDF 整文件一次读入再交给 pdfium；小/中文件继续按需读取。
///
/// `pdfium.load_pdf_from_file` 在 `pdfium-render 0.9.6` 里是
/// `load_pdf_from_reader(File)`，每次 `FPDF_FILEACCESS` 回调直接 seek+read。
/// 对 300–500MB 扫描版 PDF 实测会发起 5 万次零碎小读、读放大 3.5× 以上
///（377MB 文件读出 1.3GB，冷盘单篇 29s，8 并发机械盘下超过 60s 超时）。
/// 整文件读入再解析：`load_pdf_from_file` 每次 pdfium 读取回调都 seek+read，
/// 300–500MB 扫描版 PDF 实测 5 万次零碎小读、读放大 3.5× 以上（377MB 文件
/// 读出 1.3GB，冷盘单篇 29s，8 并发超时）；1–64MB 中小文件在机械盘上同样
/// 受零碎随机读拖累（19:03 全量阶段0 尾段 12m30s，慢于旧整读版 9m49s）。
/// 曾尝试单块预读缓存，但 pdfium 会在对象表与页数据间反复跳转，把读放大
/// 推到 34GB。因此所有 PDF 都先顺序 `std::fs::read` 一次再交给 pdfium。
const WHOLE_READ_PDF_MIN_BYTES: u64 = 0;

fn should_whole_read_pdf(len: u64) -> bool {
    len >= WHOLE_READ_PDF_MIN_BYTES
}

/// 用 Rust 打开文件后交给 pdfium：`FPDF_LoadDocument` 在 Windows 上不接受
/// 非 ASCII 路径，但 `load_pdf_from_file` 的 `FPDF_LoadCustomDocument` 文件句柄
/// 来自 Rust `File::open`，中文路径和 MAX_PATH 都不受影响。
fn load_doc<'a>(
    pdfium: &'a pdfium_render::prelude::Pdfium,
    path: &str,
) -> Option<pdfium_render::prelude::PdfDocument<'a>> {
    let path_ref = std::path::Path::new(path);
    let len = std::fs::metadata(path_ref).map(|m| m.len()).unwrap_or(0);
    if should_whole_read_pdf(len) {
        let bytes = std::fs::read(path_ref).ok()?;
        return pdfium.load_pdf_from_byte_vec(bytes, None).ok();
    }
    pdfium.load_pdf_from_file(path_ref, None).ok()
}

/// 单页命中框：逐字重建文本（保证字↔框 1:1，不依赖 `all()` 的 rect 抽取顺序），
/// 命中 spans 复用 `snippet::match_spans`（字面优先 + 拼音对齐，与摘要高亮同口径），
/// 合并重叠命中后取并框；单页上限 2000 框（交互 sanity）。
/// 每页文本在「全文」中的累计结束偏移（与 `extract_one` 的 `page.text().all() + '\n'`
/// 完全一致，索引里的全文就是同一份文本，所以字节偏移可以直接映射到页号）。
fn page_ends_one(
    pdfium: &pdfium_render::prelude::Pdfium,
    path: &str,
) -> Option<Vec<u64>> {
    use pdfium_render::prelude::*;
    let document = load_doc(pdfium, path)?;
    let mut ends: Vec<u64> = Vec::new();
    let mut acc: u64 = 0;
    for page in document.pages().iter() {
        let page = page.text().ok()?;
        acc += page.all().len() as u64 + 1; // + '\n'（extract_one 每页后补一个换行）
        ends.push(acc);
    }
    if ends.is_empty() {
        None
    } else {
        Some(ends)
    }
}

fn boxes_one(
    pdfium: &pdfium_render::prelude::Pdfium,
    job: &BoxesJob,
) -> Option<BoxesReply> {
    use pdfium_render::prelude::*;
    if job.page > 100_000 || job.needles.iter().all(|s| s.is_empty()) {
        return None;
    }
    let document = load_doc(pdfium, &job.path)?;
    let page = document.pages().get(job.page as PdfPageIndex).ok()?;
    let (page_w, page_h) = (page.width().value, page.height().value);
    if !(page_w > 0.0 && page_h > 0.0) {
        return None;
    }
    let text = page.text().ok()?;
    let n = text.len() as usize;
    let chars = text.chars();
    let mut s = String::with_capacity(n);
    let mut boxes: Vec<Option<[f32; 4]>> = Vec::with_capacity(n);
    for i in 0..n {
        let c = chars.get(i as PdfPageTextCharIndex).ok()?;
        s.push(c.unicode_char().unwrap_or('\u{FFFD}'));
        let r = match c.loose_bounds() {
            Ok(b) => Some([b.left().value, page_h - b.top().value, b.right().value, page_h - b.bottom().value]),
            Err(_) => None,
        };
        boxes.push(r);
    }
    // 命中 spans 与「命中上下文」同一套口径（`snippet::match_spans`）：
    // 字面优先；纯拼音查询（如 `machuntian`）按拼音对齐到原文汉字（“马春天”），
    // 否则 PDF 页内永远找不到框——用户实测「全文模式 + 拼音词」高亮缺失的根因。
    let mut spans = findx2_content::snippet::match_spans(&s, &job.needles);
    if spans.is_empty() {
        return Some(BoxesReply { rects: Vec::new(), page_w, page_h });
    }
    // 字节偏移→字下标（char 边界对齐，单遍填充）。
    let mut byte_to_char = vec![0usize; s.len() + 1];
    let mut total_chars = 0usize;
    for (b, ch) in s.char_indices() {
        byte_to_char[b] = total_chars;
        for k in 1..ch.len_utf8() {
            if b + k <= s.len() {
                byte_to_char[b + k] = total_chars;
            }
        }
        total_chars += 1;
    }
    byte_to_char[s.len()] = total_chars;
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (a, b) in spans {
        if let Some(last) = merged.last_mut() {
            if a <= last.1 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        merged.push((a, b));
    }
    let mut rects = Vec::new();
    for (a, b) in merged {
        let (ca, cb) = (byte_to_char[a.min(s.len())], byte_to_char[b.min(s.len())]);
        let mut x0 = f32::INFINITY;
        let mut y0 = f32::INFINITY;
        let mut x1 = f32::NEG_INFINITY;
        let mut y1 = f32::NEG_INFINITY;
        for bb in boxes.iter().take(cb).skip(ca).flatten() {
            x0 = x0.min(bb[0]);
            y0 = y0.min(bb[1]);
            x1 = x1.max(bb[2]);
            y1 = y1.max(bb[3]);
        }
        if x1 > x0 && y1 > y0 {
            rects.push([x0, y0, x1, y1]);
        }
        if rects.len() >= 2000 {
            break;
        }
    }
    Some(BoxesReply { rects, page_w, page_h })
}

fn bind() -> Option<pdfium_render::prelude::Pdfium> {
    use pdfium_render::prelude::Pdfium;
    let dll = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("pdfium.dll")));
    if let Some(d) = dll {
        if d.is_file() {
            if let Ok(b) = Pdfium::bind_to_library(&d) {
                return Some(Pdfium::new(b));
            }
        }
    }
    Pdfium::bind_to_system_library()
        .ok()
        .map(Pdfium::new)
}

/// 用父进程复制进来的只读句柄抽取（`\x01<hex>`），不再按路径二次打开。
///
/// 冷盘上按路径打开要逐级解析目录项（实测 30 ms/篇，比读数据本身还贵 3.7×），
/// 构建侧为了顺序预热本来就要打开一次，把同一个句柄复制进来即可省掉一半握手成本。
/// 整篇读入后交给 `load_pdf_from_byte_vec`（与路径主路径同一解析口径）。
fn extract_one_handle(pdfium: &pdfium_render::prelude::Pdfium, raw: &[u8]) -> Option<String> {
    let spec = std::str::from_utf8(raw).ok()?;
    let handle = u64::from_str_radix(spec.trim(), 16).ok()?;
    #[cfg(windows)]
    {
        use std::io::{Read, Seek};
        use std::os::windows::io::FromRawHandle;
        let mut file = unsafe {
            std::fs::File::from_raw_handle(
                handle as usize as std::os::windows::io::RawHandle,
            )
        };
        // 句柄是 DuplicateHandle 出来的，与父进程共享同一个文件位置；预热已经把文件
        // 顺序读到末尾，这里必须显式回到 0，否则 read_to_end 立刻 EOF（拿到空字节）。
        file.seek(std::io::SeekFrom::Start(0)).ok()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        // 句柄归本进程所有（DuplicateHandle 出来的），读完立即关闭。
        drop(file);
        let document = pdfium.load_pdf_from_byte_vec(bytes, None).ok()?;
        return text_from_document(&document);
    }
    #[cfg(not(windows))]
    {
        let _ = (pdfium, handle);
        None
    }
}

fn extract_one(pdfium: &pdfium_render::prelude::Pdfium, raw_path: &[u8]) -> Option<String> {
    use pdfium_render::prelude::*;
    let path = std::str::from_utf8(raw_path).ok()?;
    let document = load_doc(pdfium, path)?;
    text_from_document(&document)
}

/// 逐页取文本（+ 可选 OCR），两条加载路径共用同一口径。
fn text_from_document(
    document: &pdfium_render::prelude::PdfDocument<'_>,
) -> Option<String> {
    let mut out = String::new();
    let ocr = findx2_content::ocr::enabled();
    for page in document.pages().iter() {
        let mut text = page.text().map(|t| t.all()).unwrap_or_default();
        // 只对「几乎没有文本层」的页做 OCR：数字版 PDF 不该白烧 CPU。
        if ocr && text.trim().chars().count() < 32 {
            if let Some(recognized) = ocr_page(&page) {
                if !recognized.trim().is_empty() {
                    if !text.trim().is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&recognized);
                }
            }
        }
        out.push_str(&text);
        out.push('\n');
    }
    if out.trim().is_empty() {
        return None;
    }
    Some(out)
}

/// 把一页渲染成约 2000px 宽的位图再做 OCR（扫描件/图片型 PDF）。
fn ocr_page(page: &pdfium_render::prelude::PdfPage) -> Option<String> {
    use pdfium_render::prelude::*;
    let config = PdfRenderConfig::new()
        .set_target_width(2000)
        .set_maximum_height(3000);
    let bitmap = page.render_with_config(&config).ok()?;
    let (w, h) = (bitmap.width(), bitmap.height());
    if w == 0 || h == 0 {
        return None;
    }
    let rgba = bitmap.as_rgba_bytes();
    findx2_content::ocr::ocr_rgba(w as u32, h as u32, &rgba).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_read_pdf_applies_to_all_file_sizes() {
        assert!(should_whole_read_pdf(0));
        assert!(should_whole_read_pdf(1));
        assert!(should_whole_read_pdf(50 << 20));
        assert!(should_whole_read_pdf(377 << 20));
        assert!(should_whole_read_pdf(512 << 20));
    }
}
