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

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};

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
        let text = extract_one(&pdfium, &line);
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

/// 带块缓存的按需文件读取器。
///
/// pdfium 通过 `FPDF_LoadCustomDocument` 回调逐块读取 PDF；直接把未缓冲的
/// `std::fs::File` 交给 `load_pdf_from_file` 时，每次回调都会单独 seek+read。
/// 实测一个 377MB 扫描版 PDF（无文本层）冷盘会发起 **5.4 万次、累计读取
/// 1.3GB** 的零碎小读（约 3.5× 读放大），在机械盘 8 并发 worker 下单篇
/// 从 29s 恶化到超过 60s 超时；反而不如老的整文件读一次。这里缓存
/// `chunk_size` 大小的对齐块（64KiB～8MiB，随文件大小自适应），
/// 重复访问同一区域直接命中内存，跨块顺序读取合并成大块 read，
/// 同时保留「只读 pdfium 实际访问到的部分」这一按需语义。
struct PdfFileReader {
    file: File,
    len: u64,
    pos: u64,
    chunk_size: usize,
    cache_start: u64,
    cache: Vec<u8>,
}

fn pdf_read_chunk_size(len: u64) -> usize {
    let target = (len / 64).clamp(64 * 1024, 8 * 1024 * 1024);
    (target as usize).next_power_of_two().min(8 * 1024 * 1024)
}

impl PdfFileReader {
    fn open(path: &std::path::Path) -> std::io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            len,
            pos: 0,
            chunk_size: pdf_read_chunk_size(len),
            cache_start: 0,
            cache: Vec::new(),
        })
    }

    fn fill_chunk(&mut self) -> std::io::Result<()> {
        let align = self.chunk_size as u64;
        let start = self.pos / align * align;
        let n = (self.len - start).min(align) as usize;
        self.cache.resize(n, 0);
        self.file.seek(SeekFrom::Start(start))?;
        self.file.read_exact(&mut self.cache)?;
        self.cache_start = start;
        Ok(())
    }
}

impl Read for PdfFileReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(self.len - self.pos) as usize;
        let mut filled = 0;
        while filled < want {
            let cache_end = self.cache_start + self.cache.len() as u64;
            if self.pos < self.cache_start || self.pos >= cache_end {
                self.fill_chunk()?;
            }
            let off = (self.pos - self.cache_start) as usize;
            let take = (self.cache.len() - off).min(want - filled);
            buf[filled..filled + take].copy_from_slice(&self.cache[off..off + take]);
            self.pos += take as u64;
            filled += take;
        }
        Ok(filled)
    }
}

impl Seek for PdfFileReader {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let next = match from {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::End(n) => self.len as i128 + n as i128,
            SeekFrom::Current(n) => self.pos as i128 + n as i128,
        };
        if next < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "attempted to seek before start of PDF",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

/// 用 Rust 打开文件后交给 pdfium 的自定义读取器按需读取，而不是把整个文件
/// 先读成一个 `Vec<u8>`：`FPDF_LoadDocument` 在 Windows 上不接受非 ASCII 路径，
/// 但 `FPDF_LoadCustomDocument` 的文件句柄来自 Rust `File::open`，中文路径和
/// MAX_PATH 都不受影响。读取经过 `PdfFileReader` 块缓存，避免 pdfium 逐块
/// 回调退化成海量随机小读与读放大。
fn load_doc<'a>(
    pdfium: &'a pdfium_render::prelude::Pdfium,
    path: &str,
) -> Option<pdfium_render::prelude::PdfDocument<'a>> {
    let reader = PdfFileReader::open(std::path::Path::new(path)).ok()?;
    pdfium.load_pdf_from_reader(reader, None).ok()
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

fn extract_one(pdfium: &pdfium_render::prelude::Pdfium, raw_path: &[u8]) -> Option<String> {
    use pdfium_render::prelude::*;
    let path = std::str::from_utf8(raw_path).ok()?;
    let document = load_doc(pdfium, path)?;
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
    use std::io::{Read, Seek, SeekFrom};

    #[test]
    fn pdf_read_chunk_size_scales_with_file_and_is_bounded() {
        assert_eq!(pdf_read_chunk_size(0), 64 * 1024);
        assert_eq!(pdf_read_chunk_size(1 << 20), 64 * 1024);
        assert_eq!(pdf_read_chunk_size(64 << 20), 1 << 20);
        assert_eq!(pdf_read_chunk_size(377 << 20), 8 << 20);
        assert_eq!(pdf_read_chunk_size(1 << 30), 8 << 20);
    }

    #[test]
    fn cached_pdf_reader_handles_cross_chunk_reads_and_seeks() {
        let len = 300_000usize;
        let path = std::env::temp_dir().join(format!(
            "findx-pdf-reader-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();

        let mut r = PdfFileReader::open(&path).unwrap();
        assert_eq!(r.chunk_size, 64 * 1024);
        // 跨块读取
        let mut buf = vec![0u8; 150_000];
        r.seek(SeekFrom::Start(12_345)).unwrap();
        r.read_exact(&mut buf).unwrap();
        assert_eq!(buf, data[12_345..162_345]);
        // 回退到已缓存块内，应直接命中缓存
        let mut hit = vec![0u8; 4096];
        r.seek(SeekFrom::Start(70_000)).unwrap();
        r.read_exact(&mut hit).unwrap();
        assert_eq!(hit, data[70_000..74_096]);
        // 越过 EOF 返回 0，Start 相对/FromEnd 行为一致
        r.seek(SeekFrom::End(-10)).unwrap();
        let mut tail = Vec::new();
        r.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, data[len - 10..]);
        r.seek(SeekFrom::Start(len as u64)).unwrap();
        let mut zero = [0u8; 8];
        assert_eq!(r.read(&mut zero).unwrap(), 0);
        let _ = std::fs::remove_file(&path);
    }
}
