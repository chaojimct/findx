//! 按需 snippet（schema v2）：body 不再 STORED，snippet 在展示时回读原文生成。
//!
//! 流程：doc 存 path（STORED 不变）→ `extract_text(path)` 回读 → 按查询词
//! 切窗口（命中前后各约 120 字）→ 高亮 → HTML。结果按
//! `(path, mtime, query)` 缓存（FIFO 上限 500 条，snippet 短文本，常驻可忽略）。
//!
//! 回读失败（删除/改名/云占位/权限）→ 返回 None，调用方回退空串，行本身不受影响。
//! 大文件：extract 已有 20MB 上限；窗口搜索是字节扫描，毫秒级。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crate::extract_text;

const CACHE_CAP: usize = 500;
const WINDOW_CHARS: usize = 120;

/// query → 分词（与索引同一套 HybridTokenizer，保证切分一致）。
/// 过滤纯标点/空白/操作符词（jieba search 模式会吐出 `；`/`：`/`|`/`"`/空格等；
/// 进倒排无意义，进摘要则把每个空格都算一次命中——混合查询曾报出 1/131631）。
/// 保留条件：至少含一个字母或数字（含 CJK）。
pub fn query_terms(query_text: &str, tok: &mut crate::index::HybridTokenizer) -> Vec<String> {
    use tantivy::tokenizer::{TokenStream, Tokenizer};
    let mut stream = tok.token_stream(query_text);
    let mut out = Vec::new();
    while stream.advance() {
        let t = stream.token().text.clone();
        if t.is_empty() || !t.chars().any(|c| c.is_alphanumeric()) {
            continue;
        }
        out.push(t);
    }
    out
}

/// 头部预览（拼音查询等命中词不在原文时用；截前 ~240 字）。
pub fn head_snippet(text: &str) -> Option<String> {
    let mut end = 0usize;
    let mut count = 0usize;
    for (i, _) in text.char_indices() {
        if count >= WINDOW_CHARS {
            break;
        }
        end = i;
        count += 1;
    }
    if end == 0 {
        return None;
    }
    // end 停在最后一个字符起点，向前取到该字符末尾。
    let last_len = text[end..].chars().next().map(|c| c.len_utf8()).unwrap_or(0);
    let end = (end + last_len).min(text.len());
    let mut out = escape(&text[..end]);
    if end < text.len() {
        out.push_str("…");
    }
    Some(out)
}
fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\u{000c}' => o.push(' '),
            _ => o.push(c),
        }
    }
    o
}

/// 拼音查询词 → 「每个汉字一段约束」的序列（与检索侧切分/前缀展开同口径）。
///
/// 词元语义（对齐 service `classify_token` / `light_store::pinyin_full_lookup`）：
/// - 完整音节（`ma` / `chun`）：该字拼音相等（含模糊音）；
/// - 首字母（混写 `mchuntian` 的 `m`、纯首字母串 `mct` 的每个字母）：拼音以该字母开头；
/// - 半截尾音（`machunti` 的 `ti`）：按前缀匹配（`tian` 也命中）；
/// - 多音节查询的末音节即使完整也按前缀（检索侧 k≥2 时末位一律前缀展开）；
/// - 纯英文词（`config` / `rust`）：返回 None，不做拼音对齐。
struct PinyinUnit {
    text: String,
    /// true = 前缀匹配（该字拼音以 text 开头）；false = 整个音节相等（含模糊音）。
    prefix: bool,
}

fn pinyin_query_units(q: &str) -> Option<Vec<PinyinUnit>> {
    use crate::pinyin_aux::{is_pinyin_syllable, split_pinyin_query, split_pinyin_query_loose};
    if q.len() < 2 || !q.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    if is_pinyin_syllable(q) || (q.contains('v') && is_pinyin_syllable(&q.replace('v', "u"))) {
        // 单音节（`ma` / `zang`）：整个音节相等 + 模糊音，不放大成 mai/man/mang。
        // ü 音节在音节表里写作 u（`lue`/`nue`），`pinyin_of` 给的是 v 写法（`lve`/`nve`），
        // 两种写法都按单音节精确对齐（`content:lve` → 略）。
        return Some(vec![PinyinUnit {
            text: q.to_string(),
            prefix: false,
        }]);
    }
    let mut raw: Vec<String> = Vec::new();
    match split_pinyin_query(q).or_else(|| split_pinyin_query_loose(q)) {
        Some((heads, tail)) => {
            raw.extend(heads);
            if !tail.is_empty() {
                split_tail_units(&tail, &mut raw);
            }
        }
        None => {
            // 纯首字母串（`mct` / `bpmf`）：逐字母都按「拼音以该字母开头」。
            if q.len() <= 12 && !q.chars().any(|c| "aeiouv".contains(c)) {
                raw.extend(q.chars().map(|c| c.to_string()));
            } else {
                return None;
            }
        }
    }
    let k = raw.len();
    if k == 0 {
        return None;
    }
    Some(
        raw.into_iter()
            .enumerate()
            .map(|(i, u)| {
                // 单字母（首字母/尾字母）、非音节半截音、以及多音节查询的末音节
                // 都按前缀匹配（检索侧 `pinyin_full_lookup` 对 k≥2 的末位一律前缀展开）。
                let prefix = u.len() == 1 || !is_pinyin_syllable(&u) || (i + 1 == k && k >= 2);
                PinyinUnit { text: u, prefix }
            })
            .collect(),
    )
}

/// 尾巴切分（与 `light_store::split_tail_into` 同口径）：整段尾巴能作音节前缀就整段收下
/// （`ti` / `t` / `chunti`）；否则把能当单字母首字母的前缀逐字母拆开，余下仍是前缀
/// （`ct` → c + t；`cti` → c + ti）。
fn split_tail_units(tail: &str, out: &mut Vec<String>) {
    use crate::pinyin_aux::syllables_with_prefix;
    let bytes = tail.as_bytes();
    let is_prefix = |s: &str| !syllables_with_prefix(s).is_empty();
    if bytes.is_empty() || !bytes.iter().all(|b| b.is_ascii_lowercase()) || is_prefix(tail) {
        out.push(tail.to_string());
        return;
    }
    for i in 1..bytes.len() {
        let head_ok = bytes[..i]
            .iter()
            .all(|b| is_prefix(&(*b as char).to_string()));
        if head_ok && is_prefix(&tail[i..]) {
            for b in &bytes[..i] {
                out.push((*b as char).to_string());
            }
            out.push(tail[i..].to_string());
            return;
        }
    }
    out.push(tail.to_string());
}

/// 拼音对齐 spans（字节区间，文档序）：ascii 拼音词 → 原文 CJK 字串。
/// 只在字面 spans 为空时调用（辅库拼音命中行）；扫描定界在正文前 1MB，
/// 超界无命中返回空（调用方走头部预览，与过去行为一致）。
/// 覆盖全形态：单音节（`ma`）/ 连写全拼（`machuntian`）/ 混写（`mchuntian` =
/// `m`+`chun`+`tian`、`mctian` = `m`+`c`+`tian`、`mact` = `ma`+`c`+`t`）/
/// 纯首字母（`mct`）/ 半截尾音（`machunti`）。
fn pinyin_spans(text: &str, terms: &[String]) -> Vec<(usize, usize)> {
    use crate::pinyin_aux::{is_cjk, pinyin_of};
    const SCAN_BYTES: usize = 1 << 20;
    let mut scan_end = text.len().min(SCAN_BYTES);
    while scan_end > 0 && !text.is_char_boundary(scan_end) {
        scan_end -= 1;
    }
    let scan = &text[..scan_end];
    struct Item {
        start: usize,
        end: usize,
        plain: &'static str,
    }
    let mut seq: Vec<Item> = Vec::new();
    for (i, ch) in scan.char_indices() {
        if !is_cjk(ch) {
            continue;
        }
        if let Some((plain, _first)) = pinyin_of(ch) {
            seq.push(Item {
                start: i,
                end: i + ch.len_utf8(),
                plain,
            });
        }
    }
    if seq.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<(usize, usize)> = Vec::new();
    for t in terms {
        let q = t.to_ascii_lowercase();
        let Some(units) = pinyin_query_units(&q) else {
            continue;
        };
        let k = units.len();
        if k == 0 || k > seq.len() {
            continue;
        }
        // 每个约束预展开：精确音节带上模糊音变体，前缀约束直接 starts_with。
        let matchers: Vec<(bool, &str, Vec<&'static str>)> = units
            .iter()
            .map(|u| {
                let alts = if u.prefix {
                    Vec::new()
                } else {
                    crate::pinyin_aux::fuzzy_variants(&u.text)
                };
                (u.prefix, u.text.as_str(), alts)
            })
            .collect();
        let mut i = 0usize;
        while i + k <= seq.len() {
            let ok = matchers.iter().enumerate().all(|(j, (prefix, txt, alts))| {
                let plain = seq[i + j].plain;
                if *prefix {
                    plain.starts_with(*txt)
                } else {
                    plain == *txt || alts.contains(&plain)
                }
            });
            if ok {
                hits.push((seq[i].start, seq[i + k - 1].end));
                i += k;
            } else {
                i += 1;
            }
        }
    }
    if hits.is_empty() {
        return Vec::new();
    }
    hits.sort();
    // 去重叠（与 match_spans 同规则：排序首个胜出）。
    let mut out = Vec::with_capacity(hits.len());
    let mut cur = 0usize;
    for (a, b) in hits {
        if a < cur || a >= b {
            continue;
        }
        out.push((a, b.min(text.len())));
        cur = b;
    }
    out
}

/// 命中点前后各 WINDOW_CHARS 个字符的字节窗口（含命中词本身）。
fn char_window(text: &str, pos: usize, term_len: usize) -> (usize, usize) {
    let prefix: Vec<usize> = text[..pos].char_indices().map(|(i, _)| i).collect();
    let start = if prefix.len() > WINDOW_CHARS {
        prefix[prefix.len() - WINDOW_CHARS]
    } else {
        0
    };
    let rest = &text[pos..];
    let mut end_rel = rest.len().max(term_len);
    let mut count = 0usize;
    for (i, _) in rest.char_indices() {
        if count >= WINDOW_CHARS.max(term_len) {
            end_rel = i.max(term_len);
            break;
        }
        count += 1;
    }
    (start, (pos + end_rel).min(text.len()))
}

/// 生成 snippet HTML；无命中返回 None（调用方回退空串）。
/// 首个匹配点（字面或拼音对齐）前后各 WINDOW_CHARS 个字符开窗。
pub fn make_snippet(text: &str, terms: &[String]) -> Option<String> {
    if terms.is_empty() || text.is_empty() {
        return None;
    }
    let spans = match_spans(text, terms);
    let (pos, term_end) = spans.into_iter().next()?;
    let term_len = term_end.saturating_sub(pos).min(64);
    let folded = text.to_ascii_lowercase();
    let (start, mut end) = char_window(text, pos, term_len);
    end = end.min(text.len());
    if start >= end {
        return None;
    }
    render_window(text, &folded, start, end, terms)
}

/// 全文全部非重叠命中（字节区间，文档序；字面优先，字面为空时做拼音对齐，
/// 与 make_snippet 同一收集规则，重叠取排序首个）。上一个/下一个翻页用：
/// 窗口 k 围绕第 k 个命中展开。
pub fn match_spans(text: &str, terms: &[String]) -> Vec<(usize, usize)> {
    if terms.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let folded_terms: Vec<String> = terms
        .iter()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if folded_terms.is_empty() {
        return Vec::new();
    }
    // 快路径：tokenizer 产出的英文词通常已是小写且原文直接包含。此时省掉对 10MB+
    // 正文的整段 `to_ascii_lowercase` 复制（debug/慢机上是摘要延迟主因），直接原文查找。
    let exact_all = folded_terms.iter().all(|n| text.contains(n.as_str()));
    let mut hits: Vec<(usize, usize)> = Vec::new();
    if exact_all {
        for needle in &folded_terms {
            let mut from = 0;
            while let Some(p) = text[from..].find(needle.as_str()) {
                let a = from + p;
                hits.push((a, a + needle.len()));
                from = a + needle.len().max(1);
            }
        }
    } else {
        let folded = text.to_ascii_lowercase();
        for needle in &folded_terms {
            let mut from = 0;
            while let Some(p) = folded[from..].find(needle.as_str()) {
                let a = from + p;
                hits.push((a, a + needle.len()));
                from = a + needle.len().max(1);
            }
        }
    }
    if hits.is_empty() {
        // 拼音辅库命中行：原文是汉字，拼音词字面找不到，做拼音对齐
        // （`machuntian` → “马春田”字串标热，高亮与开窗都用它）。
        hits = pinyin_spans(text, terms);
        if hits.is_empty() {
            return Vec::new();
        }
    }
    hits.sort();
    let mut out = Vec::with_capacity(hits.len());
    let mut cur = 0usize;
    for (a, b) in hits {
        if a < cur || a >= b {
            continue;
        }
        out.push((a, b.min(text.len())));
        cur = b;
    }
    out
}

/// 直接对已持有文本生成全部匹配窗口（轻量索引内嵌压缩文本用，不再回读磁盘）。
/// 语义与 `SnippetPool::all_windows_key` 一致：返回 `(窗口号, HTML)` 列表与总命中数。
pub fn windows_for_text(
    text: &str,
    query_text: &str,
    terms: &[String],
    cap: usize,
) -> Option<(Vec<(usize, String)>, usize)> {
    if terms.is_empty() || cap == 0 {
        return None;
    }
    let spans = match_spans(text, terms);
    if spans.is_empty() {
        if !query_text.is_ascii() {
            return None;
        }
        let html = head_snippet(text)?;
        return Some((vec![(0, html)], 1));
    }
    let total = spans.len();
    let folded = text.to_ascii_lowercase();
    let mut out = Vec::with_capacity(total.min(cap));
    for (k, (pos, term_end)) in spans.iter().enumerate().take(cap) {
        let term_len = term_end.saturating_sub(*pos).min(64);
        let (start, mut end) = char_window(text, *pos, term_len);
        end = end.min(text.len());
        if start >= end {
            continue;
        }
        if let Some(html) = render_window(text, &folded, start, end, terms) {
            out.push((k, html));
        }
    }
    if out.is_empty() {
        return None;
    }
    Some((out, total))
}

/// 第 k 个匹配点的上下文窗口 HTML + 全文共多少个匹配点 + 实际使用的窗口号
/// （k 越界时钳到最后一个；无匹配返回 None）。
pub fn make_snippet_windowed(
    text: &str,
    terms: &[String],
    window_idx: usize,
) -> Option<(String, usize, usize)> {
    let spans = match_spans(text, terms);
    if spans.is_empty() {
        return None;
    }
    let k = window_idx.min(spans.len() - 1);
    let (pos, term_end) = spans[k];
    let term_len = term_end.saturating_sub(pos).min(64);
    let folded = text.to_ascii_lowercase();
    let (start, mut end) = char_window(text, pos, term_len);
    end = end.min(text.len());
    if start >= end {
        return None;
    }
    render_window(text, &folded, start, end, terms)
        .map(|html| (html, spans.len(), k))
}

/// 窗口内全部命中高亮成 HTML（make_snippet 与 windowed 共用；调用方保证字节边界合法）。
fn render_window(
    text: &str,
    folded: &str,
    start: usize,
    end: usize,
    terms: &[String],
) -> Option<String> {
    let window = &text[start..end];
    let wfold = &folded[start..end];
    // 收集窗口内全部命中（按字节序）：字面优先；拼音行（字面为空）用同一
    // 拼音对齐，保证高亮与 match_spans 选窗一致（窗口小，开销可忽略）。
    let mut hits: Vec<(usize, usize)> = Vec::new();
    for t in terms {
        let needle = t.to_ascii_lowercase();
        if needle.is_empty() {
            continue;
        }
        let mut from = 0;
        while let Some(p) = wfold[from..].find(needle.as_str()) {
            let a = from + p;
            hits.push((a, a + needle.len()));
            from = a + needle.len().max(1);
        }
    }
    if hits.is_empty() {
        hits = match_spans(window, terms);
    }
    if hits.is_empty() {
        return None;
    }
    hits.sort();
    let mut out = String::new();
    if start > 0 {
        out.push_str("…");
    }
    let mut cur = 0;
    for (a, b) in hits {
        let b = b.min(window.len());
        let a = a.max(cur);
        if a < cur || a >= b {
            continue;
        }
        out.push_str(&escape(&window[cur..a]));
        out.push_str("<b>");
        out.push_str(&escape(&window[a..b]));
        out.push_str("</b>");
        cur = b;
    }
    out.push_str(&escape(&window[cur..]));
    if end < text.len() {
        out.push_str("…");
    }
    Some(out)
}

struct SnippetCache {
    map: HashMap<(String, u64, String, usize), (String, usize, usize)>,
    order: VecDeque<(String, u64, String, usize)>,
}

impl SnippetCache {
    fn get(&self, k: &(String, u64, String, usize)) -> Option<(String, usize, usize)> {
        self.map.get(k).cloned()
    }

    fn put(&mut self, k: (String, u64, String, usize), v: (String, usize, usize)) {
        if self.map.contains_key(&k) {
            return;
        }
        if self.map.len() >= CACHE_CAP {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        self.order.push_back(k.clone());
        self.map.insert(k, v);
    }
}

pub struct SnippetPool {
    cache: Mutex<SnippetCache>,
    texts: Mutex<TextCache>,
    /// W5：DocText 缓存（按 doc_id 优先命中；缺失回退抽取并异步补写）。
    doctext: Mutex<Option<Arc<crate::doctext::DocTextStore>>>,
}

/// 原文缓存（全文预览 + 摘要回读共用一次抽取）：key 为 (path, mtime)，
/// 失败不缓存（重试语义由调用方决定）；总字节有界，FIFO 逐出最老。
struct TextCache {
    map: HashMap<(String, u64), std::sync::Arc<String>>,
    order: VecDeque<(String, u64)>,
    bytes: usize,
}

/// 全文预览单文档上限（字节）：超出走“命中上下文摘要”通道，不再全文展示。
/// 与列表摘要的 `SNIPPET_LIST_MAX_BYTES`（index.rs）同口径：超限文件两边一致跳过。
pub const FULL_TEXT_MAX_BYTES: u64 = 64 << 20;
/// IPC/预览传输上限：只传开头截断（char 边界），`truncated` 置位明示。
pub const FULL_TEXT_WIRE_CAP: usize = 256 << 10;
const TEXT_CACHE_BYTES: usize = 64 << 20;

impl SnippetPool {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(SnippetCache {
                map: HashMap::new(),
                order: VecDeque::new(),
            }),
            texts: Mutex::new(TextCache {
                map: HashMap::new(),
                order: VecDeque::new(),
                bytes: 0,
            }),
            doctext: Mutex::new(None),
        }
    }

    /// 绑定 DocText 缓存（ContentIndex 打开时调用）。
    pub fn set_doctext(&self, store: Arc<crate::doctext::DocTextStore>) {
        if let Ok(mut g) = self.doctext.lock() {
            *g = Some(store);
        }
    }

    fn doctext_store(&self) -> Option<Arc<crate::doctext::DocTextStore>> {
        self.doctext.lock().ok().and_then(|g| g.clone())
    }

    /// 缓存缺失回退抽取后的异步补写（按原始文件字节指纹去重）。
    fn backfill_doctext(&self, key: Option<u64>, path: &str, text: Arc<String>) {
        let (Some(k), Some(store)) = (key, self.doctext_store()) else {
            return;
        };
        let path_owned = path.to_owned();
        let _ = std::thread::Builder::new()
            .name("findx-doctext-backfill".into())
            .spawn(move || {
                let fp = crate::doctext::fingerprint_path(std::path::Path::new(&path_owned))
                    .unwrap_or_else(|_| crate::doctext::fingerprint_bytes(text.as_bytes()));
                let _ = store.upsert(k, fp, &text);
            });
    }

    /// 回读原文（带缓存）：优先读 W5 DocText 缓存；缺失回退抽取并异步补缓存。
    /// 超大文件（> `FULL_TEXT_MAX_BYTES`）/抽取失败返回 None（调用方降级）。
    pub fn full_text(&self, path: &str, mtime: u64) -> Option<std::sync::Arc<String>> {
        self.full_text_with_key(None, path, mtime)
    }

    /// 同 `full_text`，但可按 doc_id 命中 DocText 缓存。
    pub fn full_text_with_key(
        &self,
        key: Option<u64>,
        path: &str,
        mtime: u64,
    ) -> Option<std::sync::Arc<String>> {
        if let (Some(k), Some(store)) = (key, self.doctext_store()) {
            if let Some(d) = store.get(k) {
                return Some(d.text.clone());
            }
        }
        if let Ok(t) = self.texts.lock() {
            if let Some(hit) = t.map.get(&(path.to_string(), mtime)) {
                return Some(hit.clone());
            }
        }
        // stat 不触发云占位下载；超限直接跳过（不读不解析）。
        let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if len == 0 || len > FULL_TEXT_MAX_BYTES {
            return None;
        }
        let text = crate::extract_text(std::path::Path::new(path)).ok()?.text;
        let text = std::sync::Arc::new(text);
        if let Ok(mut t) = self.texts.lock() {
            let k = (path.to_string(), mtime);
            if !t.map.contains_key(&k) && text.len() <= TEXT_CACHE_BYTES {
                t.bytes += text.len();
                t.order.push_back(k.clone());
                t.map.insert(k, text.clone());
                while t.bytes > TEXT_CACHE_BYTES {
                    let Some(old) = t.order.pop_front() else {
                        break;
                    };
                    if let Some(v) = t.map.remove(&old) {
                        t.bytes = t.bytes.saturating_sub(v.len());
                    }
                }
            }
        }
        self.backfill_doctext(key, path, text.clone());
        Some(text)
    }

    /// 回读原文生成 snippet；失败/无命中返回 None（行不受影响）。
    pub fn for_doc(
        &self,
        path: &str,
        mtime: u64,
        query_text: &str,
        terms: &[String],
    ) -> Option<String> {
        self.for_doc_windowed(path, mtime, query_text, terms, 0)
            .map(|(html, _, _)| html)
    }

    /// 按 doc_id 生成首窗摘要（W5：优先命中 DocText 缓存）。
    pub fn for_doc_key(
        &self,
        key: Option<u64>,
        path: &str,
        mtime: u64,
        query_text: &str,
        terms: &[String],
    ) -> Option<String> {
        self.for_doc_windowed_key(key, path, mtime, query_text, terms, 0)
            .map(|(html, _, _)| html)
    }

    /// 第 window_idx 个匹配点的上下文窗口 + 全文共多少个匹配点（上一个/下一个用）。
    /// 窗口越界钳到最后一个；缓存键带窗口号。
    pub fn for_doc_windowed(
        &self,
        path: &str,
        mtime: u64,
        query_text: &str,
        terms: &[String],
        window_idx: usize,
    ) -> Option<(String, usize, usize)> {
        self.for_doc_windowed_key(None, path, mtime, query_text, terms, window_idx)
    }

    /// 同 `for_doc_windowed`，按 doc_id 优先读 DocText 缓存。
    pub fn for_doc_windowed_key(
        &self,
        key: Option<u64>,
        path: &str,
        mtime: u64,
        query_text: &str,
        terms: &[String],
        window_idx: usize,
    ) -> Option<(String, usize, usize)> {
        let ckey = (
            path.to_string(),
            mtime,
            query_text.to_string(),
            window_idx,
        );
        if let Ok(c) = self.cache.lock() {
            if let Some(hit) = c.get(&ckey) {
                return Some(hit);
            }
        }
        let text = self.full_text_with_key(key, path, mtime)?;
        let (html, total, window_used) = match make_snippet_windowed(&text, terms, window_idx) {
            Some(t) => t,
            None if query_text.is_ascii() && window_idx == 0 => (head_snippet(&text)?, 1, 0),
            None => return None,
        };
        if let Ok(mut c) = self.cache.lock() {
            c.put(ckey, (html.clone(), total, window_used));
        }
        Some((html, total, window_used))
    }

    /// 全窗口摘要（AnyTXT 式编号命中列表用）：一次回读，按匹配点逐窗渲染。
    /// 返回 `(Vec<(实际窗口号, html)>, 全文匹配点总数)`；`cap` 截断返回个数
    /// （总数照实）。无匹配时：ascii 查询回退单条头部预览（与单窗行为一致），
    /// 否则 None。逐窗结果顺手写入单窗缓存（pager 点击直接命中）。
    pub fn all_windows(
        &self,
        path: &str,
        mtime: u64,
        query_text: &str,
        terms: &[String],
        cap: usize,
    ) -> Option<(Vec<(usize, String)>, usize)> {
        self.all_windows_key(None, path, mtime, query_text, terms, cap)
    }

    /// 同 `all_windows`，按 doc_id 优先读 DocText 缓存。
    pub fn all_windows_key(
        &self,
        doc: Option<u64>,
        path: &str,
        mtime: u64,
        query_text: &str,
        terms: &[String],
        cap: usize,
    ) -> Option<(Vec<(usize, String)>, usize)> {
        if terms.is_empty() || cap == 0 {
            return None;
        }
        let text = self.full_text_with_key(doc, path, mtime)?;
        let spans = match_spans(&text, terms);
        if spans.is_empty() {
            if !query_text.is_ascii() {
                return None;
            }
            let html = head_snippet(&text)?;
            let key = (path.to_string(), mtime, query_text.to_string(), 0usize);
            if let Ok(mut c) = self.cache.lock() {
                c.put(key, (html.clone(), 1, 0));
            }
            return Some((vec![(0, html)], 1));
        }
        let total = spans.len();
        let folded = text.to_ascii_lowercase();
        let mut out = Vec::with_capacity(total.min(cap));
        for (k, (pos, term_end)) in spans.iter().enumerate().take(cap) {
            let term_len = term_end.saturating_sub(*pos).min(64);
            let (start, mut end) = char_window(&text, *pos, term_len);
            end = end.min(text.len());
            if start >= end {
                continue;
            }
            if let Some(html) = render_window(&text, &folded, start, end, terms) {
                let key = (
                    path.to_string(),
                    mtime,
                    query_text.to_string(),
                    k,
                );
                if let Ok(mut c) = self.cache.lock() {
                    c.put(key, (html.clone(), total, k));
                }
                out.push((k, html));
            }
        }
        if out.is_empty() {
            return None;
        }
        Some((out, total))
    }
}

impl Default for SnippetPool {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::HybridTokenizer;

    fn terms_of(q: &str) -> Vec<String> {
        let mut tok = HybridTokenizer::new();
        query_terms(q, &mut tok)
    }

    #[test]
    fn terms_split_like_index() {
        let t = terms_of("全文搜索 hello");
        assert!(t.iter().any(|x| x.contains("全文") || x.contains("搜索")));
        assert!(t.iter().any(|x| x == "hello"));
    }

    #[test]
    fn terms_drop_junk_punct_and_space() {
        // 混合查询原文（含 |/引号/冒号/空格）进摘要前必须洗掉标点空白词，
        // 否则空格被当成命中词（曾报出 1/131631）。
        let t = terms_of("mct 彩石智能月报 | content:\"mct 彩石智能月报\"");
        assert!(!t.is_empty(), "{t:?}");
        assert!(
            t.iter().all(|x| x.chars().any(|c| c.is_alphanumeric())),
            "残留标点/空白词: {t:?}"
        );
        assert!(t.iter().any(|x| x == "mct"), "{t:?}");
        assert!(t.iter().any(|x| x.contains("彩石")), "{t:?}");
        // 纯标点查询直接无词（调用方走头部预览，不再全空格标热）。
        assert!(terms_of("：； …").is_empty());
    }

    #[test]
    fn snippet_window_and_highlight() {
        let pad1 = "很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长";
        let pad = format!("{pad1}{pad1}{pad1}{pad1}");
        let text = format!("前言{pad}。核心是全文搜索功能很好用。后记{pad}。");
        let terms = terms_of("全文搜索");
        let html = make_snippet(&text, &terms).expect("应命中");
        assert!(html.contains("<b>"), "{html}");
        assert!(html.contains("全文"), "{html}");
        // 窗口截断标记（前后都有省略号）。
        assert!(html.starts_with("…") && html.ends_with("…"), "{html}");
    }

    #[test]
    fn snippet_no_hit_is_none() {
        assert!(make_snippet("hello world", &terms_of("全文搜索")).is_none());
        assert!(make_snippet("", &terms_of("hello")).is_none());
        assert!(make_snippet("hello", &Vec::new()).is_none());
    }

    #[test]
    fn snippet_escapes_html() {
        let text = "a <script>alert(1)</script> 全文搜索 b";
        let html = make_snippet(text, &terms_of("全文搜索")).unwrap();
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
    }

    #[test]
    fn match_spans_collects_doc_order_and_dedups_overlap() {
        let terms = vec!["qw".to_string(), "quanw".to_string()];
        let spans = match_spans("xxqwyyquanwenz", &terms);
        assert_eq!(spans.len(), 2, "{spans:?}");
        assert!(spans[0].0 < spans[1].0);
        // 重叠取排序首个（与 make_snippet 窗口内规则一致）。
        let terms2 = vec!["全文".to_string(), "全文搜索".to_string()];
        let spans2 = match_spans("全文搜索好", &terms2);
        assert_eq!(spans2.len(), 1, "{spans2:?}");
    }

    #[test]
    fn pinyin_spans_highlight_cjk_for_concatenated_full() {
        // 连写全拼 `machuntian` 对齐到“马春田”三字并标热。
        let terms = vec!["machuntian".to_string()];
        let text = "核心是马春田负责的模块";
        let spans = match_spans(text, &terms);
        assert_eq!(spans.len(), 1, "{spans:?}");
        assert_eq!(&text[spans[0].0..spans[0].1], "马春田");
        let html = make_snippet(text, &terms).expect("拼音命中应有 snippet");
        assert!(html.contains("<b>马春田</b>"), "{html}");
    }

    #[test]
    fn pinyin_spans_cover_initials_and_single_syllable() {
        // 首字母 `mct` 同样对齐到“马春田”。
        let spans = match_spans("马春田在此", &vec!["mct".to_string()]);
        assert_eq!(spans.len(), 1, "{spans:?}");
        // 单音节 `ma` 命中“马”。
        let spans2 = match_spans("马春田在此", &vec!["ma".to_string()]);
        assert!(!spans2.is_empty(), "{spans2:?}");
        // 半截尾巴 `quanw`（wen 只打了 w）仍对齐“全文”。
        let spans3 = match_spans("这是全文检索", &vec!["quanw".to_string()]);
        assert_eq!(spans3.len(), 1, "{spans3:?}");
        assert_eq!(&"这是全文检索"[spans3[0].0..spans3[0].1], "全文");
        // 纯拉丁无 CJK：拼音对齐不产出，不掩盖字面逻辑。
        assert!(match_spans("nothing here", &vec!["qw".to_string()]).is_empty());
    }

    #[test]
    fn pinyin_spans_cover_mixed_and_initials_forms() {
        // 全形态都要在中文正文里定位到「马春天」：全拼 / 混写 / 全拼+首字母 /
        // 纯首字母 / 半截尾音（`machunti` 的 `ti` 按前缀命中 `tian`）。
        let text = "负责人马春天，负责模块";
        for q in [
            "machuntian",
            "mchuntian",
            "mctian",
            "mact",
            "mct",
            "machunti",
            "machunt",
            "mchunt",
            "mchunti",
        ] {
            let spans = match_spans(text, &[q.to_string()]);
            let got: Vec<&str> = spans.iter().map(|&(a, b)| &text[a..b]).collect();
            assert!(got.contains(&"马春天"), "{q} 未定位到马春天: {got:?}");
        }
        // 只打了两个字（`mchun`）定位到前两字「马春」。
        let s1 = match_spans(text, &["mchun".to_string()]);
        let g1: Vec<&str> = s1.iter().map(|&(a, b)| &text[a..b]).collect();
        assert!(g1.contains(&"马春"), "{g1:?}");
        // 英文词不做拼音对齐（不能把 `config` 之类硬凑成首字母序列）。
        assert!(match_spans(text, &["config".to_string()]).is_empty());
        assert!(match_spans(text, &["rust".to_string()]).is_empty());
        // 单音节仍按精确音节，不放大成前缀（`ma` 只命中「马」，不命中「买」）。
        let s2 = match_spans("买春天", &["ma".to_string()]);
        assert!(s2.is_empty(), "{s2:?}");
    }

    #[test]
    fn pinyin_spans_align_fuzzy_variants() {
        // 模糊音 `shousuo`（shou/sou）对齐“搜索”并标热。
        let terms = vec!["shousuo".to_string()];
        let text = "核心是搜索引擎模块";
        let spans = match_spans(text, &terms);
        assert_eq!(spans.len(), 1, "{spans:?}");
        assert_eq!(&text[spans[0].0..spans[0].1], "搜索");
        let html = make_snippet(text, &terms).expect("模糊命中应有 snippet");
        assert!(html.contains("<b>搜索</b>"), "{html}");
    }

    #[test]
    fn windowed_snippet_pages_through_matches() {
        // 两处匹配间隔拉开（>120 字窗口），保证窗口内容不同。
        let pad: String = "垫".repeat(150);
        let text = format!("前马春天后{pad}左马春天右");
        let terms = terms_of("马春天");
        assert!(!terms.is_empty());
        let spans = match_spans(&text, &terms);
        assert!(spans.len() >= 2, "{spans:?}");
        let total = spans.len();
        let (h0, total0, w0) = make_snippet_windowed(&text, &terms, 0).unwrap();
        let (hlast, total1, wlast) =
            make_snippet_windowed(&text, &terms, total - 1).unwrap();
        assert_eq!((total0, total1), (total, total));
        assert_eq!((w0, wlast), (0, total - 1));
        assert_ne!(h0, hlast, "首尾窗口应切到不同上下文");
        assert!(h0.contains("<b>"), "{h0}");
        assert!(hlast.contains("<b>"), "{hlast}");
        // 越界钳到最后一个（返回实际窗口号）。
        let (hclamp, _, wclamp) = make_snippet_windowed(&text, &terms, total + 99).unwrap();
        assert_eq!(hclamp, hlast);
        assert_eq!(wclamp, total - 1);
        // 无匹配返回 None。
        assert!(make_snippet_windowed("hello world", &terms, 0).is_none());
    }
}
#[cfg(test)]
#[cfg(test)]
mod pinyin_span_tests {
    use super::pinyin_spans;

    /// 拼音查询必须能在中文正文里定位到命中区间。
    ///
    /// 实测事故：`pinyin_of` 曾返回 "lü"（`full_text` 另做归一化后索引可搜），
    /// 但本函数直接用 `pinyin_of` 拼正文拼音 → "lü zheng" != "lv zheng"
    /// → 拿不到区间 → 摘要无 `<b>`、文档预览无高亮。
    /// 绿/女/吕/律/旅/略 全族中招；马/春/田 这类纯 ASCII 拼音正常，
    /// 所以表现为「有的拼音能搜到、但预览里不高亮」。
    #[test]
    fn pinyin_query_locates_spans_in_chinese_text() {
        let text = "青海水网工程绿证系列报告，专家评审意见回复函。";
        let spans = pinyin_spans(text, &["lvzheng".to_string()]);
        assert!(!spans.is_empty(), "lvzheng 应能在正文中定位到「绿证」");
        let got: Vec<&str> = spans.iter().map(|&(a, b)| &text[a..b]).collect();
        assert!(got.contains(&"绿证"), "实际定位: {got:?}");
    }

    #[test]
    fn umlaut_syllables_all_locate() {
        for (text, term, expect) in [
            ("项目女装展示", "nvzhuang", "女装"),
            ("战略规划文档", "lve", "略"),
            ("旅行记录整理", "lvxing", "旅行"),
            ("马春田的工作", "machuntian", "马春田"),
        ] {
            let spans = pinyin_spans(text, &[term.to_string()]);
            let got: Vec<&str> = spans.iter().map(|&(a, b)| &text[a..b]).collect();
            assert!(
                got.contains(&expect),
                "{term:?} 在 {text:?} 中未定位到 {expect:?}，实际 {got:?}"
            );
        }
    }
}
