//! 内容倒排（tantivy）。schema 版本见 SCHEMA_VERSION；升级 = 版本号 bump + 全量重建。
//!
//! 并发模型：`IndexWriter` 本身线程安全（内部 craving），抽取与入库都在 rayon
//! 池里并行；`commit` 仍由调用方串行触发（分批 commit 定界内存）。
//! reader 每次 search 前 `reload()`，保证读到已 commit 数据。
//!
//! 多卷注意：FRN 只在卷内唯一，upsert/delete 键 = `doc_key(volume_id, frn)`
//!（两卷同 FRN 互不覆盖）。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use parking_lot::RwLock;
use tantivy::collector::TopDocs;
use tantivy::query::QueryParser;
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, FAST, INDEXED, STORED,
};
use tantivy::tokenizer::Tokenizer;
use tantivy::{doc, Index, IndexReader, IndexWriter, ReloadPolicy, Term};
use tantivy_jieba::JiebaTokenizer;

use crate::{Error, Result};
use findx2_core::ContentSearch;

/// 内容 schema 版本。v2：body 去 STORED（体积杀手），snippet 改按需回读；
/// 改字段必须 bump 并全量重建。
/// v4：分词器位置语义改为「词序号」（jieba 词 + ordinal position），
/// 让 PhraseQuery 真正生效（v3 的 bigram 实验作废）。改分词器/位置必须 bump。
/// v6：新增 `tags` 字段（标签名整词索引），支持 `tag:` / `-tag:` 过滤；标签权威数据仍是 tags.json。
pub const SCHEMA_VERSION: u32 = 6;
pub const TOKENIZER_JIEBA: &str = "jieba_findx";

/// 预览/摘要用的「命中词」：只取 `content:"…"` 里的空格分隔词。
///
/// 必须与索引的 per-word phrase 口径一致：不能拿 jieba token 或整条查询
/// 语法（`content:` / `glob:0`）去匹配，否则预览会把 `content`、`glob`、
/// 单字都算命中，跟结果列表对不上。`utf8content:` 同义。
pub fn content_needles(query_text: &str) -> Vec<String> {
    let lower = query_text.to_ascii_lowercase();
    let mut best: Option<(usize, usize)> = None;
    for key in ["content:", "utf8content:"] {
        if let Some(i) = lower.find(key) {
            if best.map_or(true, |(bi, _)| i < bi) {
                best = Some((i, key.len()));
            }
        }
    }
    let inner = match best {
        Some((i, klen)) => {
            let v = query_text[i + klen..].trim_start();
            if let Some(s) = v.strip_prefix('"') {
                s.chars().take_while(|&c| c != '"').collect::<String>()
            } else {
                v.chars().take_while(|c| !c.is_whitespace()).collect()
            }
        }
        None => query_text.to_string(),
    };
    inner
        .split_whitespace()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// 单个查询词 → tantivy 查询。
///
/// 词被切成多个 token 时用 `PhraseQuery`（position 必须连续 = 原文连续出现）。
/// 纯 CJK 词额外 OR 一个「整词前缀」兜底：jieba 在查询/文档上下文里切分可能
/// 不同（如文档把「马春天」当成一个未登录词整体成词），这跟 AnyTXT 建 `prefix=1`
/// 前缀索引是同一个目的。兜底只放宽到「以整词开头的 token」，不会回到单字匹配。
fn content_word_query(
    field: Field,
    tok: &mut HybridTokenizer,
    word: &str,
) -> Option<Box<dyn tantivy::query::Query>> {
    use tantivy::query::{BooleanQuery, Occur, PhrasePrefixQuery, PhraseQuery, Query, TermQuery};
    use tantivy::Term;
    let terms = crate::snippet::query_terms(word, tok);
    match terms.len() {
        0 => None,
        1 => {
            let term = Term::from_field_text(field, &terms[0]);
            // 单个 CJK 字：对齐 AnyTXT 的 `prefix=1` 前缀索引——
            // 单字查询匹配「以该字开头的词」（如 青 → 青松/青岛），
            // 否则 jieba 词索引里根本没有单字 token，搜单字会永远为空。
            if word.chars().count() == 1 && word.chars().all(is_cjk_char) {
                let mut prefix = PhrasePrefixQuery::new(vec![term]);
                prefix.set_max_expansions(1024);
                Some(Box::new(prefix))
            } else {
                Some(Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs)))
            }
        }
        _ => {
            let phrase = PhraseQuery::new(
                terms
                    .iter()
                    .map(|t| Term::from_field_text(field, t))
                    .collect(),
            );
            if word.chars().all(is_cjk_char) {
                let mut prefix = PhrasePrefixQuery::new(vec![Term::from_field_text(field, word)]);
                prefix.set_max_expansions(256);
                Some(Box::new(BooleanQuery::new(vec![
                    (Occur::Should, Box::new(phrase) as Box<dyn Query>),
                    (Occur::Should, Box::new(prefix) as Box<dyn Query>),
                ])))
            } else {
                Some(Box::new(phrase))
            }
        }
    }
}

/// 全文匹配模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatchMode {
    /// 整串：所有词的全部 token 连成一个短语（原文严格连续）——「全匹配」。
    Exact,
    /// 每个空白分隔词都要命中；词内多 token 用短语（默认 AND）。
    All,
    /// 任一空白分隔词命中即可（OR）。
    #[default]
    Any,
}
/// 列表摘要单文件上限（字节）：超过直接缺席、选中后单窗补取。
/// 实测 18MB xlsx 解析 25s、7.6MB js 5s、合版 docx（多 XML + 图）单篇 300ms+，
/// 即使并行，一篇慢文档就能把整页摘要拖到 400ms（`content:zhangsan` format 322ms）。
/// 收到 256KB：文本/小档仍给摘要，大 office 一律跳过——列表要「快」而不是「满」。
pub const SNIPPET_LIST_MAX_BYTES: u64 = 256 << 10;
/// 列表摘要全局预算（毫秒）：单篇耗时超它即拉黑（见 `SNIPPET_SLOW_MS`），
/// 保证搜索 format 阶段不被个别大文档反复拖慢。
pub const SNIPPET_LIST_BUDGET_MS: u64 = 250;

/// 索引目录里的版本标记文件（tantivy 自家 meta.json 之外，我方 schema 版本）。
const SCHEMA_VERSION_FILE: &str = "schema_version.json";

pub(crate) fn read_schema_version(dir: &Path) -> Option<u32> {
    let txt = std::fs::read_to_string(dir.join(SCHEMA_VERSION_FILE)).ok()?;
    txt.trim().parse().ok()
}

fn write_schema_version(dir: &Path) -> Result<()> {
    std::fs::write(dir.join(SCHEMA_VERSION_FILE), SCHEMA_VERSION.to_string())
        .map_err(|e| Error::Io(dir.display().to_string(), e))
}

/// 预生成 token 流（tantivy 0.27 未导出 VecTokenStream）。
pub struct BufTokenStream {
    iter: std::vec::IntoIter<tantivy::tokenizer::Token>,
    current: tantivy::tokenizer::Token,
}

impl tantivy::tokenizer::TokenStream for BufTokenStream {
    fn advance(&mut self) -> bool {
        match self.iter.next() {
            Some(t) => {
                self.current = t;
                true
            }
            None => false,
        }
    }
    fn token(&self) -> &tantivy::tokenizer::Token {
        &self.current
    }
    fn token_mut(&mut self) -> &mut tantivy::tokenizer::Token {
        &mut self.current
    }
}

/// 统一分词器：索引与查询共用同一套规则，保证两侧切分/位置一致。
///
/// 规则（对齐 AnyTXT：中文按 jieba 词，position = **词序号**）：
/// - CJK 连续段（汉字/假名/谚文）→ jieba 切词，position 逐 1 递增；
/// - 拉丁/数字等连续段 → 整词一个 token（小写）；
/// - 空白/标点 → 跳过，不占 position（标点不打断短语）。
///
/// position 必须是「词序号」而不是字符偏移：tantivy 的 PhraseQuery 要求
/// position 连续，用字符偏移会让短语查询永远失效，搜「马春天」就退化成
/// 「马」AND「春天」，命中所有只含单字的文档（用户实测的误召回）。
///
/// `JiebaTokenizer` 背后是全局静态实例，Clone 零成本；tantivy 给每个索引
/// 线程 clone 一份，不存在跨线程争用。
#[derive(Clone)]
pub struct HybridTokenizer {
    jieba: JiebaTokenizer,
}

impl HybridTokenizer {
    pub fn new() -> Self {
        Self {
            // HMM 打开：未登录词/人名能整体成词；position 由本结构自己分配。
            jieba: JiebaTokenizer::new(),
        }
    }
}

impl Default for HybridTokenizer {
    fn default() -> Self {
        Self::new()
    }
}

/// CJK 文字（汉字/假名/谚文），不含标点：标点交给分隔符分支，不占 position。
fn is_cjk_char(c: char) -> bool {
    matches!(c as u32,
        0x3400..=0x4DBF      // 扩展 A
        | 0x4E00..=0x9FFF    // 统一表意
        | 0xF900..=0xFAFF    // 兼容表意
        | 0x3040..=0x30FF    // 日文假名
        | 0x31F0..=0x31FF    // 片假名扩展
        | 0xAC00..=0xD7AF    // 谚文音节
    )
}

fn is_token_char(c: char) -> bool {
    c.is_alphanumeric() || is_cjk_char(c)
}

impl Tokenizer for HybridTokenizer {
    type TokenStream<'a> = BufTokenStream;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> BufTokenStream {
        use tantivy::tokenizer::{Token, TokenStream};
        let mut tokens: Vec<Token> = Vec::new();
        let mut pos = 0usize;
        let mut i = 0usize;
        while i < text.len() {
            let ch = text[i..].chars().next().expect("char boundary");
            let clen = ch.len_utf8();
            if is_cjk_char(ch) {
                // 连续 CJK 段：交给 jieba 切词（标点/空白不属于 CJK，天然断开）。
                let start = i;
                i += clen;
                while i < text.len() {
                    let c = text[i..].chars().next().expect("char boundary");
                    if !is_cjk_char(c) {
                        break;
                    }
                    i += c.len_utf8();
                }
                let mut stream = self.jieba.token_stream(&text[start..i]);
                while stream.advance() {
                    let t = stream.token();
                    // jieba 对未登录的非汉字字符会逐字吐（含标点）：只收有效词。
                    if !t.text.chars().any(|c| c.is_alphanumeric()) {
                        continue;
                    }
                    tokens.push(Token {
                        offset_from: start + t.offset_from,
                        offset_to: start + t.offset_to,
                        position: pos,
                        text: t.text.clone(),
                        position_length: 1,
                    });
                    pos += 1;
                }
            } else if is_token_char(ch) {
                // 非 CJK 的文字/数字（英文、全角字母、带音标字母…）：整段一个词。
                let start = i;
                i += clen;
                while i < text.len() {
                    let c = text[i..].chars().next().expect("char boundary");
                    if is_cjk_char(c) || !is_token_char(c) {
                        break;
                    }
                    i += c.len_utf8();
                }
                let word = text[start..i].to_lowercase();
                if word.len() <= 40 {
                    tokens.push(Token {
                        offset_from: start,
                        offset_to: i,
                        position: pos,
                        text: word,
                        position_length: 1,
                    });
                    pos += 1;
                }
            } else {
                // 空白/标点：不产生 token，也不占 position（短语可跨标点）。
                i += clen;
            }
        }
        BufTokenStream {
            iter: tokens.into_iter(),
            current: Token::default(),
        }
    }
}

pub struct ContentFields {
    pub key: Field,
    pub frn: Field,
    pub volume: Field,
    pub path: Field,
    pub mtime: Field,
    pub size: Field,
    pub body: Field,
    pub has_macros: Field,
    pub has_external_links: Field,
    pub signed: Field,
    pub encrypted: Field,
    pub old_format: Field,
    pub partial: Field,
    pub partial_reasons: Field,
    pub title: Field,
    pub author: Field,
    pub company: Field,
    pub tags: Field,
    pub has_comments: Field,
    pub has_revisions: Field,
    pub has_hidden_text: Field,
    pub has_embedded: Field,
    pub has_headers: Field,
    pub has_ocr: Field,
    pub ocr_images: Field,
}

/// upsert/delete 键：同一 FRN 在不同卷下必须不同。
pub fn doc_key(volume_id: &str, frn: u64) -> u64 {
    let mut h = DefaultHasher::new();
    volume_id.hash(&mut h);
    frn.hash(&mut h);
    h.finish()
}

/// 标签名归一化：索引与查询两侧共用（去空白 + 小写，与 GUI 标签同名判定一致）。
pub fn tag_term_value(name: &str) -> String {
    name.trim().to_lowercase()
}

pub(crate) fn build_schema() -> (Schema, ContentFields) {
    let mut sb = Schema::builder();
    let key = sb.add_u64_field("key", INDEXED | STORED);
    let frn = sb.add_u64_field("frn", STORED | FAST);
    let volume = sb.add_text_field("volume", STORED);
    let path = sb.add_text_field("path", STORED);
    let mtime = sb.add_u64_field("mtime", FAST | STORED);
    let size = sb.add_u64_field("size", FAST | STORED);
    let body_opts = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(TOKENIZER_JIEBA)
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    // v2：body 不再 STORED（全文原文是体积杀手：v1 体积比 86%）。
    // snippet 改按需回读原文生成（snippet.rs），体积只剩倒排。
    let body = sb.add_text_field("body", body_opts);
    let text_opts = || {
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(TOKENIZER_JIEBA)
                .set_index_option(IndexRecordOption::WithFreqsAndPositions),
        )
    };
    let title = sb.add_text_field("title", text_opts());
    let author = sb.add_text_field("author", text_opts());
    let company = sb.add_text_field("company", text_opts());
    let partial_reasons = sb.add_text_field("partial_reasons", STORED);
    // 标签名整词索引：raw 分词保证一个标签名 = 一个 term，tag: 查询走 TermQuery 精确命中。
    let tags = sb.add_text_field(
        "tags",
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer("raw")
                .set_index_option(IndexRecordOption::Basic),
        ),
    );
    let has_macros = sb.add_u64_field("has_macros", INDEXED | FAST);
    let has_external_links = sb.add_u64_field("has_external_links", INDEXED | FAST);
    let signed = sb.add_u64_field("signed", INDEXED | FAST);
    let encrypted = sb.add_u64_field("encrypted", INDEXED | FAST);
    let old_format = sb.add_u64_field("old_format", INDEXED | FAST);
    let partial = sb.add_u64_field("partial", INDEXED | FAST);
    let has_comments = sb.add_u64_field("has_comments", INDEXED | FAST);
    let has_revisions = sb.add_u64_field("has_revisions", INDEXED | FAST);
    let has_hidden_text = sb.add_u64_field("has_hidden_text", INDEXED | FAST);
    let has_embedded = sb.add_u64_field("has_embedded", INDEXED | FAST);
    let has_headers = sb.add_u64_field("has_headers", INDEXED | FAST);
    let has_ocr = sb.add_u64_field("has_ocr", INDEXED | FAST);
    let ocr_images = sb.add_u64_field("ocr_images", INDEXED | FAST);
    let schema = sb.build();
    (
        schema,
        ContentFields {
            key,
            frn,
            volume,
            path,
            mtime,
            size,
            body,
            has_macros,
            has_external_links,
            signed,
            encrypted,
            old_format,
            partial,
            partial_reasons,
            title,
            author,
            company,
            tags,
            has_comments,
            has_revisions,
            has_hidden_text,
            has_embedded,
            has_headers,
            has_ocr,
            ocr_images,
        },
    )
}

#[derive(Debug, Clone)]
pub struct DocMeta {
    pub frn: u64,
    pub volume_id: String,
    pub path: String,
    pub mtime: u64,
    pub size: u64,
    /// Facts/properties/hidden-content/OCR metadata from the extractor.
    pub meta: crate::extract::ExtractMeta,
    /// 标签名（来自 tags.json，构建规划阶段灌入；空 = 无标签）。
    pub tags: Vec<String>,
    /// W5：原始文件字节指纹（构建期流式哈希）；None 时按 body 字节现算。
    pub fingerprint: Option<crate::doctext::Fingerprint>,
}

pub struct ContentHit {
    pub volume_id: String,
    pub frn: u64,
    pub score: f32,
    pub snippet: String,
}

/// 结果行徽标：从 FAST 列读出，不强制 STORED / schema bump。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContentDocFlags {
    pub has_macros: bool,
    pub encrypted: bool,
    pub partial: bool,
}

pub struct TantivyContentIndex {
    index: Index,
    fields: ContentFields,
    reader: IndexReader,
    /// 读写锁：抽取/写入并发走读锁（writer 内部线程安全），`commit` 走写锁。
    /// commit 由调用方串行触发，写锁永不争用。
    writer: RwLock<Option<IndexWriter>>,
    /// 按需 snippet 池（回读原文 + 缓存）。
    snippets: crate::snippet::SnippetPool,
    /// W5：DocText 压缩文本缓存（按 doc_id / 指纹共享）。
    doctext: Arc<crate::doctext::DocTextStore>,
}

/// 内容索引统一门面：P2 轻量引擎（多段 gram/mmap/压缩文本）与旧 Tantivy 引擎
/// 共存。新目录默认建轻量引擎；已存在的旧 Tantivy 目录继续按旧引擎打开（可回退/
/// 可迁移，重建后自动切到轻量引擎）。
pub enum ContentIndex {
    Light(crate::light_store::LightContentIndex),
    Tantivy(TantivyContentIndex),
}

/// 内容索引目录定位：默认 `<index>.content/`（与 `.bin.v6/` 并列）。
///
/// 全文索引体积可达文本量的 40%（实测 62 GB 文本 ≈ 20 GB+ 索引），系统盘
/// 常常只剩十几 GB。允许用边车文件 `<index>.content-dir`（首行写绝对路径）
/// 把内容索引放到数据盘；文件不存在时行为完全不变。
pub fn content_dir_for(index_bin: &Path) -> std::path::PathBuf {
    let mut side = index_bin.as_os_str().to_owned();
    side.push(".content-dir");
    if let Ok(txt) = std::fs::read_to_string(std::path::PathBuf::from(side)) {
        let txt = txt.trim().trim_start_matches('\u{feff}');
        if !txt.is_empty() {
            return std::path::PathBuf::from(txt);
        }
    }
    default_content_dir_for(index_bin)
}

fn default_content_dir_for(index_bin: &Path) -> std::path::PathBuf {
    append_os_suffix(index_bin, ".content")
}

fn content_dir_pointer_for(index_bin: &Path) -> std::path::PathBuf {
    append_os_suffix(index_bin, ".content-dir")
}

fn append_os_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    std::path::PathBuf::from(s)
}

/// 旧 Tantivy 内容索引迁移到轻量引擎时保留的稳定备份目录后缀。
/// 备份与当前内容索引同级：`<content-dir>.tantivy-backup`。
pub const LEGACY_CONTENT_BACKUP_SUFFIX: &str = ".tantivy-backup";

/// 旧 Tantivy 迁移备份目录路径（无论备份是否存在）。
pub fn legacy_content_backup_dir(content_dir: &Path) -> std::path::PathBuf {
    append_os_suffix(content_dir, LEGACY_CONTENT_BACKUP_SUFFIX)
}

/// 是否为当前 schema 的旧 Tantivy 内容索引目录（没有轻量 manifest）。
pub fn is_legacy_tantivy_dir(dir: &Path) -> bool {
    dir.join("meta.json").is_file()
        && !crate::light_store::is_light_dir(dir)
        && read_schema_version(dir) == Some(SCHEMA_VERSION)
}

/// `rollback_legacy_content` 的结果。
#[derive(Debug, Clone)]
pub struct RollbackOutcome {
    /// 回退后生效的内容索引目录（旧 Tantivy）。
    pub restored: std::path::PathBuf,
    /// 回退前已经是旧 Tantivy，没有做任何移动。
    pub already_legacy: bool,
    /// 回退前生效的轻量索引（可能留在原名外部目录或改名保留）。
    pub kept_light: Option<std::path::PathBuf>,
    /// 辅库等非关键文件迁移失败时的告警（主库已回退成功）。
    pub warnings: Vec<String>,
}

fn unique_rollback_kept_dir(active: &Path) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut n = 0u32;
    loop {
        let suffix = if n == 0 {
            format!(".light-rollback-{nanos}")
        } else {
            format!(".light-rollback-{nanos}-{n}")
        };
        let cand = append_os_suffix(active, &suffix);
        if !cand.exists() {
            return cand;
        }
        n += 1;
    }
}

fn rollback_aux_warning(warnings: &mut Vec<String>, action: &str, from: &Path, to: &Path, e: std::io::Error) {
    warnings.push(format!(
        "拼音辅库{action}失败（{} → {}）：{e}",
        from.display(),
        to.display()
    ));
}

/// 从轻量内容索引回退到迁移时保留的旧 Tantivy 索引（需要先停服务）。
///
/// 两种迁移方式都覆盖：
/// 1. 正常 promote：旧 Tantivy 被改名到 `<active>.tantivy-backup`，旧拼音辅库同理；
///    回退时把当前轻量目录改名为 `<active>.light-rollback-<nanos>` 保留，再换回旧库与旧辅库。
/// 2. 指针切换兜底（`promote_side`）：旧 Tantivy 原封不动留在默认 `<index>.content`，
///    删除 `<index>.content-dir` 指针即可立即恢复旧库。
pub fn rollback_legacy_content(index_bin: &Path) -> Result<RollbackOutcome> {
    let pointer = content_dir_pointer_for(index_bin);
    let active = content_dir_for(index_bin);
    let default_dir = default_content_dir_for(index_bin);

    // 指针切换迁移：旧库从未被移动；清掉指针即恢复默认目录。
    if pointer.is_file() && active != default_dir && is_legacy_tantivy_dir(&default_dir) {
        std::fs::remove_file(&pointer).map_err(|e| Error::Io(pointer.display().to_string(), e))?;
        return Ok(RollbackOutcome {
            restored: default_dir,
            already_legacy: false,
            kept_light: Some(active),
            warnings: Vec::new(),
        });
    }

    if is_legacy_tantivy_dir(&active) {
        return Ok(RollbackOutcome {
            restored: active,
            already_legacy: true,
            kept_light: None,
            warnings: Vec::new(),
        });
    }

    let backup = legacy_content_backup_dir(&active);
    if !is_legacy_tantivy_dir(&backup) {
        return Err(Error::Index(format!(
            "未找到可回退的旧 Tantivy 备份（期望 {}）",
            backup.display()
        )));
    }

    let mut warnings = Vec::new();
    let mut kept = None;
    if active.exists() {
        let k = unique_rollback_kept_dir(&active);
        std::fs::rename(&active, &k).map_err(|e| Error::Io(active.display().to_string(), e))?;
        // 轻量辅库在目录外（同级 `<dir>.pinyin-*`），先随当前轻量主库一起挪走，
        // 给即将换回的旧 Tantivy 辅库让位。
        for suffix in [
            crate::pinyin_aux::AUX_INITIALS_SUFFIX,
            crate::pinyin_aux::AUX_FULL_SUFFIX,
        ] {
            let from = append_os_suffix(&active, suffix);
            if !from.exists() {
                continue;
            }
            let to = append_os_suffix(&k, suffix);
            if let Err(e) = std::fs::rename(&from, &to) {
                rollback_aux_warning(&mut warnings, "随轻量库保留", &from, &to, e);
            }
        }
        kept = Some(k);
    }

    if let Err(e) = std::fs::rename(&backup, &active) {
        if let Some(k) = &kept {
            let _ = std::fs::rename(k, &active);
            for suffix in [
                crate::pinyin_aux::AUX_INITIALS_SUFFIX,
                crate::pinyin_aux::AUX_FULL_SUFFIX,
            ] {
                let from = append_os_suffix(k, suffix);
                if from.exists() {
                    let _ = std::fs::rename(&from, append_os_suffix(&active, suffix));
                }
            }
        }
        return Err(Error::Io(backup.display().to_string(), e));
    }

    // 恢复旧 Tantivy 拼音辅库（若迁移时存在）。
    for suffix in [
        crate::pinyin_aux::AUX_INITIALS_SUFFIX,
        crate::pinyin_aux::AUX_FULL_SUFFIX,
    ] {
        let from = append_os_suffix(&backup, suffix);
        if !from.exists() {
            continue;
        }
        let to = append_os_suffix(&active, suffix);
        if to.exists() {
            warnings.push(format!(
                "旧拼音辅库 {} 未恢复：目标已存在 {}",
                from.display(),
                to.display()
            ));
            continue;
        }
        if let Err(e) = std::fs::rename(&from, &to) {
            rollback_aux_warning(&mut warnings, "恢复", &from, &to, e);
        }
    }
    // 轻量构建断点对旧 Tantivy 无意义，顺手清掉。
    let resume = append_os_suffix(&active, ".resume");
    if resume.is_file() {
        let _ = std::fs::remove_file(&resume);
    }
    Ok(RollbackOutcome {
        restored: active,
        already_legacy: false,
        kept_light: kept,
        warnings,
    })
}

/// 目录里有 tantivy 库但 schema 版本对不上（旧版二进制/旧代码建的库）：
/// 调用方应提示重建，而不是当成“未建”。避免新旧二进制混跑时静默走慢路径。
pub fn schema_mismatch(index_bin: &Path) -> bool {
    let dir = content_dir_for(index_bin);
    dir.join("meta.json").is_file() && read_schema_version(&dir) != Some(SCHEMA_VERSION)
}

/// 索引目录已建好才打开（`meta.json` 为 tantivy 建成标志 + 我方 schema 版本一致），
/// 否则 None（调用方走旧慢路径；版本不一致也视为未建，触发重建）。
/// 只读文档数：不创建 writer，可与运行中的 service 并存（`status` 用）。
pub fn doc_count_readonly(index_bin: &Path) -> Option<u64> {
    let dir = content_dir_for(index_bin);
    if !dir.join("meta.json").is_file() || read_schema_version(&dir) != Some(SCHEMA_VERSION) {
        return None;
    }
    if crate::light_store::is_light_dir(&dir) {
        return crate::light_store::manifest_live_docs(&dir);
    }
    let index = tantivy::Index::open_in_dir(&dir).ok()?;
    let reader = index.reader().ok()?;
    Some(reader.searcher().num_docs() as u64)
}

pub fn open_if_exists(index_bin: &Path) -> Option<ContentIndex> {
    let dir = content_dir_for(index_bin);
    if !dir.join("meta.json").is_file() {
        return None;
    }
    if read_schema_version(&dir) != Some(SCHEMA_VERSION) {
        return None;
    }
    open_or_create(&dir).ok()
}

/// 强制使用旧 Tantivy 引擎（新建目录时回退用；默认新建目录走 P2 轻量引擎）。
fn force_tantivy_engine() -> bool {
    matches!(
        std::env::var("FINDX_CONTENT_ENGINE")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("tantivy") | Some("legacy") | Some("old")
    )
}

/// 目录是否应走轻量引擎：已有 light_manifest 或尚无任何索引（且未强制旧引擎）。
/// 已存在的旧 Tantivy 目录继续由旧引擎打开（读兼容 / 可回退，重建后切轻量）。
fn should_use_light(dir: &Path, read_only: bool) -> bool {
    if crate::light_store::is_light_dir(dir) {
        return true;
    }
    if dir.join("meta.json").is_file() {
        return false;
    }
    !read_only && !force_tantivy_engine()
}

pub fn open_or_create(dir: &Path) -> Result<ContentIndex> {
    std::fs::create_dir_all(dir).map_err(|e| Error::Io(dir.display().to_string(), e))?;
    let existed = dir.join("meta.json").is_file();
    if existed && read_schema_version(dir) != Some(SCHEMA_VERSION) {
        return Err(Error::Index(format!(
            "内容索引 schema 版本不匹配（期望 v{SCHEMA_VERSION}），需重建"
        )));
    }
    if should_use_light(dir, false) {
        return Ok(ContentIndex::Light(
            crate::light_store::LightContentIndex::open_or_create(dir)?,
        ));
    }
    let (schema, fields) = build_schema();
    let index = Index::open_or_create(
        tantivy::directory::MmapDirectory::open(dir)
            .map_err(|e| Error::Index(format!("打开内容索引目录失败: {e}")))?,
        schema,
    )?;
    if !existed {
        write_schema_version(dir)?;
    }
    index
        .tokenizers()
        .register(TOKENIZER_JIEBA, HybridTokenizer::new());
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    // 多线程 writer：抽取（rayon）与分词/写入（tantivy 内部线程池）双并行。
    // 线程/堆按机器自适应（低配机保守，见 BuildConfig）。
    let cfg = crate::build::BuildConfig::auto();
    let writer = RwLock::new(Some(
        index.writer_with_num_threads(cfg.index_threads, cfg.heap_bytes)?,
    ));
    let doctext = Arc::new(crate::doctext::DocTextStore::open(dir)?);
    let snippets = crate::snippet::SnippetPool::new();
    snippets.set_doctext(doctext.clone());
    Ok(ContentIndex::Tantivy(TantivyContentIndex {
        index: index.clone(),
        fields,
        reader,
        writer,
        snippets,
        doctext,
    }))
}

impl TantivyContentIndex {
    /// upsert 语义：先删同 key 旧 doc 再加（tantivy doc 不可变）。
    /// `&self` 即可并发调用（writer 内部线程安全）；同一 key 的并发 upsert
    /// 由调用方保证不重叠（规划按批次串行，批内 key 唯一）。
    pub fn index_doc(&self, meta: &DocMeta, body: &str) -> Result<()> {
        let w = self.writer.read();
        let Some(w) = w.as_ref() else {
            return Err(Error::Index(
                "content writer released (build in progress)".into(),
            ));
        };
        w.delete_term(Term::from_field_u64(
            self.fields.key,
            doc_key(&meta.volume_id, meta.frn),
        ));
        let m = &meta.meta;
        let mut document = doc!(
            self.fields.key => doc_key(&meta.volume_id, meta.frn),
            self.fields.frn => meta.frn,
            self.fields.volume => meta.volume_id.clone(),
            self.fields.path => meta.path.clone(),
            self.fields.mtime => meta.mtime,
            self.fields.size => meta.size,
            self.fields.body => body.to_owned(),
            self.fields.has_macros => u64::from(m.facts.macros),
            self.fields.has_external_links => u64::from(m.facts.external_links > 0),
            self.fields.signed => u64::from(m.facts.signatures > 0),
            self.fields.encrypted => u64::from(m.facts.encrypted || m.facts.rights_managed),
            self.fields.old_format => u64::from(m.facts.old_format),
            self.fields.partial => u64::from(m.flags.partial),
            self.fields.partial_reasons => m.flags.partial_reasons.join(","),
            self.fields.title => m.props.title.clone().unwrap_or_default(),
            self.fields.author => m.props.author.clone().unwrap_or_default(),
            self.fields.company => m.props.company.clone().unwrap_or_default(),
            self.fields.has_comments => u64::from(m.flags.has_comments),
            self.fields.has_revisions => u64::from(m.flags.has_revisions),
            self.fields.has_hidden_text => u64::from(m.flags.has_hidden_text),
            self.fields.has_embedded => u64::from(m.flags.has_embedded),
            self.fields.has_headers => u64::from(m.flags.has_headers),
            self.fields.has_ocr => u64::from(m.ocr_images > 0),
            self.fields.ocr_images => m.ocr_images as u64,
        );
        for tag in &meta.tags {
            let value = tag_term_value(tag);
            if !value.is_empty() {
                document.add_text(self.fields.tags, &value);
            }
        }
        w.add_document(document)?;
        // W5：同步写入 DocText 缓存（按指纹共享）；磁盘满等失败降级为按需重抽，不阻断入库。
        let dkey = doc_key(&meta.volume_id, meta.frn);
        let fp = meta
            .fingerprint
            .unwrap_or_else(|| crate::doctext::fingerprint_bytes(body.as_bytes()));
        if let Err(e) = self.doctext.upsert(dkey, fp, body) {
            use std::sync::atomic::{AtomicU64, Ordering};
            static DOCTEXT_FAILS: AtomicU64 = AtomicU64::new(0);
            let n = DOCTEXT_FAILS.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 || n % 1000 == 0 {
                findx2_core::progress!(
                    "[content] DocText 缓存写入跳过（{e}，累计 {n} 次），搜索时按需重抽"
                );
            }
        }
        Ok(())
    }

    /// W5：DocText 缓存访问入口。
    pub fn doctext_store(&self) -> &Arc<crate::doctext::DocTextStore> {
        &self.doctext
    }

    /// W5：显式 GC（重建/维护时用）。
    pub fn gc_doctext(&self) -> Result<crate::doctext::DocTextGcStats> {
        self.doctext.gc()
    }

    pub fn delete_by_frn(&self, volume_id: &str, frn: u64) -> Result<()> {
        let key = doc_key(volume_id, frn);
        let w = self.writer.read();
        let Some(w) = w.as_ref() else {
            return Err(Error::Index(
                "content writer released (build in progress)".into(),
            ));
        };
        w.delete_term(Term::from_field_u64(self.fields.key, key));
        // W5：删除副本只减引用计数（共享文本不立即删，归零后由 GC 回收）。
        if let Err(e) = self.doctext.remove_doc(key) {
            findx2_core::progress!("[content] DocText 引用移除失败（{e}）");
        }
        Ok(())
    }

    pub fn commit(&self) -> Result<()> {
        {
            let mut w = self.writer.write();
            let Some(w) = w.as_mut() else {
                return Err(Error::Index(
                    "content writer released (build in progress)".into(),
                ));
            };
            w.commit()?;
        }
        // W5：文档提交时把 DocText refs 表批量落盘（每 256 条或 commit 刷一次）。
        if let Err(e) = self.doctext.flush() {
            findx2_core::progress!("[content] DocText refs 刷盘失败（{e}）");
        }
        self.reader.reload()?;
        Ok(())
    }

    /// Building needs an exclusive IndexWriter on the same directory: release
    /// the resident writer (reads still work). The caller must have stopped the
    /// incremental worker and later call [`Self::reopen_writer`].
    pub fn release_writer(&self) {
        *self.writer.write() = None;
    }

    /// Restore the resident writer after a failed/cancelled build.
    pub fn reopen_writer(&self) -> Result<()> {
        let mut w = self.writer.write();
        if w.is_none() {
            let cfg = crate::build::BuildConfig::auto();
            *w = Some(
                self.index
                    .writer_with_num_threads(cfg.index_threads, cfg.heap_bytes)?,
            );
        }
        Ok(())
    }

    /// 终局合并：把所有段并成一个（查询更快、体积最小）。
    /// 全量构建结束时调一次（增量构建不调，靠后台自然合并）。
    /// 耗时与体积成正比（GB 级约数分钟），失败也不影响使用（返回 Err 即可忽略）。
    /// 当前可搜索段数。分片构建用它决定何时合并，防止段数无上限增长
    /// （实测：460 片不合并会把 6.1 GB 文本膨胀成 30 GB 的中间目录）。
    pub fn segment_count(&self) -> usize {
        self.index
            .searchable_segment_ids()
            .map(|v| v.len())
            .unwrap_or(0)
    }

    /// 分片收尾：让 tantivy 的后台合并策略**跑完**，再回收旧段文件。
    ///
    /// 这是段数失控的根因修复：`build_from_plan` 每个分片新建一个 writer，
    /// 分片结束直接 drop → tantivy 已排入队列的自动合并被中途丢弃，
    /// 段数只增不减（实测 1247 段）。而 `delete_term` 要扫所有段（upsert 语义），
    /// 段越多每篇文档入库越慢 —— 速度从 5,443 条目/s 掉到 666 条目/s。
    /// 所以每片结束必须显式等合并线程结束。
    pub fn finish_chunk(&self) -> Result<()> {
        let taken = { self.writer.write().take() };
        if let Some(w) = taken {
            // 先把已完成合并留下的孤儿文件收掉……
            let _ = w.garbage_collect_files().wait();
            // ……再等后台合并线程全部结束（消费 writer，之后本对象不再持有）。
            let _ = w.wait_merging_threads();
        }
        self.reader.reload().map_err(Error::from)?;
        Ok(())
    }

    /// 只回收被合并 / 删除掉的段文件，不做合并。
    ///
    /// 分片构建期间用它就够：tantivy 的自动合并策略会负责控制段数，
    /// 但**不会**删除被合并掉的旧段文件 —— 不回收时旧文件持续堆积累，
    /// 实测 6 GB 文本写成 30 GB 目录、把系统盘写满。
    /// 之所以不在每片做全量 `optimize()`：那是把所有段并成一个的 O(n²)，
    /// 460 个分片下来会把构建拖慢一倍以上。
    pub fn garbage_collect(&self) -> Result<()> {
        let w = self.writer.read();
        if let Some(w) = w.as_ref() {
            let _ = w.garbage_collect_files().wait();
        }
        Ok(())
    }

    /// 刷新只读句柄，看到最新提交的段（边建边搜用）。
    pub fn reload(&self) -> Result<()> {
        self.reader.reload().map_err(Error::from)?;
        Ok(())
    }

    pub fn optimize(&self) -> Result<()> {
        // tantivy 自带后台自动合并，会和我们显式合并抢同一批段
        // （`merge` 报 "segments ... could not be found in the SegmentManager"）。
        // 所以：取 id → merge → 失败就重取 id 重试；无论如何都做一次垃圾回收。
        //
        // **垃圾回收才是磁盘膨胀的根治**：合并只生成新段，被合并掉的旧段文件
        // 不会自动消失。实测不回收时 6 GB 文本写成 30 GB 目录、把系统盘写满。
        for attempt in 0..3 {
            let ids = match self.index.searchable_segment_ids() {
                Ok(ids) => ids,
                Err(_) => break,
            };
            if ids.len() <= 1 {
                break;
            }
            let fut = {
                let mut w = self.writer.write();
                let Some(w) = w.as_mut() else {
                    return Err(Error::Index(
                        "content writer released (build in progress)".into(),
                    ));
                };
                w.merge(&ids)
            };
            match fut.wait() {
                Ok(_) => break,
                Err(_) if attempt < 2 => continue, // 竞态：重取 id 再试
                Err(e) => return Err(Error::from(e)),
            }
        }
        {
            let w = self.writer.read();
            if let Some(w) = w.as_ref() {
                let _ = w.garbage_collect_files().wait();
            }
        }
        self.reader.reload().map_err(Error::from)?;
        Ok(())
    }

    pub fn num_docs(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    /// 快查询：只要 (volume_id, frn, score)，不生成 snippet（展示页按需取）。
    /// One metadata filter token (`has:macros`, `encrypted:true`, ...).
    fn meta_term(&self, token: &str) -> Option<tantivy::Term> {
        let (key, value) = token.split_once(':')?;
        let field = match (
            key.to_ascii_lowercase().as_str(),
            value.to_ascii_lowercase().as_str(),
        ) {
            ("has", "macros") => self.fields.has_macros,
            ("has", "external_links") => self.fields.has_external_links,
            ("has", "comments") => self.fields.has_comments,
            ("has", "revisions") => self.fields.has_revisions,
            ("has", "hidden_text") => self.fields.has_hidden_text,
            ("has", "embedded") => self.fields.has_embedded,
            ("has", "headers") => self.fields.has_headers,
            ("has", "ocr") => self.fields.has_ocr,
            ("signed" | "encrypted" | "old_format" | "partial", "true" | "1") => match key
                .to_ascii_lowercase()
                .as_str()
            {
                "signed" => self.fields.signed,
                "encrypted" => self.fields.encrypted,
                "old_format" => self.fields.old_format,
                _ => self.fields.partial,
            },
            _ => return None,
        };
        Some(tantivy::Term::from_field_u64(field, 1))
    }

    /// Split metadata filters out of the free-text query. Unknown `key:value`
    /// tokens stay in the text so literal searches still work.
    fn split_filters(
        &self,
        query_text: &str,
    ) -> (String, Vec<(tantivy::query::Occur, tantivy::Term)>) {
        use tantivy::query::Occur;
        let mut text = Vec::new();
        let mut filters = Vec::new();
        for token in query_text.split_whitespace() {
            // tag:名称 / -tag:名称：标签整词过滤（标签名不含空格）。
            let (neg, rest) = match token.strip_prefix('-') {
                Some(r) => (true, r),
                None => (false, token),
            };
            // 用 get 切片：非 ASCII token（中文词）不能按字节硬切，会落在字符中间。
            let tag_name = rest
                .get(..4)
                .filter(|prefix| prefix.eq_ignore_ascii_case("tag:"))
                .map(|_| tag_term_value(&rest[4..]));
            if let Some(name) = tag_name.filter(|n| !n.is_empty()) {
                filters.push((
                    if neg { Occur::MustNot } else { Occur::Must },
                    tantivy::Term::from_field_text(self.fields.tags, &name),
                ));
            } else if !neg {
                if let Some(term) = self.meta_term(token) {
                    filters.push((Occur::Must, term));
                } else {
                    text.push(token);
                }
            } else {
                text.push(token);
            }
        }
        (text.join(" "), filters)
    }

    pub fn search_ids(&self, query_text: &str, limit: usize) -> Result<Vec<(String, u64, f32)>> {
        self.search_ids_mode(query_text, limit, MatchMode::Any)
    }

    /// 全文检索（显式匹配模式）。
    /// - `All`（默认）：每个空白分隔的词都要命中；词内多 token 用短语
    ///   （position 连续 = 原文连续出现）。
    /// - `Any`：任一空白词命中即可（OR 开关）。
    /// - `Exact`（全匹配）：整串所有 token 连成一个短语，原文必须严格连续。
    pub fn search_ids_mode(
        &self,
        query_text: &str,
        limit: usize,
        mode: MatchMode,
    ) -> Result<Vec<(String, u64, f32)>> {
        use tantivy::query::{BooleanQuery, Occur, PhraseQuery, Query, TermQuery};
        use tantivy::schema::IndexRecordOption;
        use tantivy::Term;
        self.reader.reload()?;
        let searcher = self.reader.searcher();
        let field = self.fields.body;
        let mut tok = HybridTokenizer::new();

        let (query_text, filters) = self.split_filters(query_text);
        let body_query: Option<Box<dyn Query>> = if query_text.trim().is_empty() {
            None
        } else {
            Some(match mode {
                MatchMode::All | MatchMode::Any => {
                    let occur = if mode == MatchMode::All {
                        Occur::Must
                    } else {
                        Occur::Should
                    };
                    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
                    for word in query_text.split_whitespace() {
                        let w = word.trim();
                        if w.is_empty() {
                            continue;
                        }
                        if let Some(q) = content_word_query(field, &mut tok, w) {
                            clauses.push((occur, q));
                        }
                    }
                    if clauses.is_empty() {
                        return Ok(Vec::new());
                    }
                    Box::new(BooleanQuery::new(clauses))
                }
                MatchMode::Exact => {
                    // 整串：忽略空白，把所有 token 连成一个短语（要求原文连续）。
                    let mut terms: Vec<Term> = Vec::new();
                    for word in query_text.split_whitespace() {
                        for t in crate::snippet::query_terms(word, &mut tok) {
                            terms.push(Term::from_field_text(field, &t));
                        }
                    }
                    match terms.len() {
                        0 => return Ok(Vec::new()),
                        1 => Box::new(TermQuery::new(
                            terms.pop().expect("one term"),
                            IndexRecordOption::WithFreqs,
                        )),
                        _ => Box::new(PhraseQuery::new(terms)),
                    }
                }
            })
        };

        // Combine the free-text query with metadata filters. A filter-only
        // query (`has:macros`) is valid and returns every matching document.
        let mut clauses: Vec<(Occur, Box<dyn Query>)> =
            Vec::with_capacity(filters.len() + usize::from(body_query.is_some()));
        if let Some(q) = body_query {
            clauses.push((Occur::Must, q));
        }
        for (occur, term) in filters {
            clauses.push((
                occur,
                Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
            ));
        }
        // 只有排除条件（-tag:…）时补一个全集正条件，否则 tantivy 纯 MustNot 查不出结果。
        if clauses.iter().all(|(o, _)| *o == Occur::MustNot) && !clauses.is_empty() {
            clauses.insert(0, (Occur::Must, Box::new(tantivy::query::AllQuery)));
        }
        if clauses.is_empty() {
            return Ok(Vec::new());
        }
        let query: Box<dyn Query> = Box::new(BooleanQuery::new(clauses));

        let top = searcher.search(&query, &TopDocs::with_limit(limit).order_by_score())?;
        let mut out = Vec::with_capacity(top.len());
        for (score, addr) in top {
            let doc: tantivy::TantivyDocument = searcher.doc(addr)?;
            let frn = doc
                .get_first(self.fields.frn)
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let volume_id = doc
                .get_first(self.fields.volume)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            out.push((volume_id, frn, score));
        }
        Ok(out)
    }

    /// 拼音辅索引查询（只接受纯 ASCII 查询；含 CJK 直接返回空，调用方走主索引）。
    ///
    /// 单 token（如 `qw`）：精确 OR 前缀（`^qw.*`，块首匹配）。
    /// `for_full`（全拼侧）连写全拼（如 `quanwen`）：切音节后严格连续
    /// （Phrase），散音节文档不再召回；半个尾音降级 AND + 前缀。
    /// 多 token（如 `quan wen`）：OR 相加，命中越多排名越前（空格写法兼容
    /// “拼音+英文”混合，保持原语义）。
    /// 返回 (volume_id, frn, score)，与 search_ids 同形，方便服务层合并。
    /// `for_full` 区分辅库种类：全拼侧连写查询（`machuntian`）是严格连续语义
    /// （Phrase/AND，打一半不断流）；首字母侧保持“精确 OR 前缀”，音节词不掺入
    /// （音节不可能出现在首字母块里，掺入只会召回噪声）。
    pub fn search_pinyin(
        &self,
        query_text: &str,
        limit: usize,
        for_full: bool,
    ) -> Result<Vec<(String, u64, f32)>> {
        use tantivy::query::{BooleanQuery, Occur, PhraseQuery, RegexQuery, TermQuery};
        use tantivy::Term;
        if !query_text.is_ascii() {
            return Ok(Vec::new());
        }
        let mut tok = HybridTokenizer::new();
        let terms = crate::snippet::query_terms(query_text, &mut tok);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        self.reader.reload()?;
        let searcher = self.reader.searcher();
        let field = self.fields.body;
        // 全拼侧连写（如 `machuntian`）：切音节后严格连续（Phrase），散音节
        // 文档不再召回——“多输一个音节即收窄”，与输入直觉一致；尾部半个音节
        // （如 `quanwe` 的 `we`）按 AND + 前缀，打一半不断流。
        // 模糊音：每音节展开平翘/前后鼻变体，笛卡尔封顶 8 个 phrase 或（超限回落精确）。
        // （空格写法 `ma chun tian` 保持 OR，兼容“拼音+英文”混合查询。）
        if for_full && terms.len() == 1 {
            let t = &terms[0];
            if let Some((heads, tail)) = crate::pinyin_aux::split_pinyin_query(t) {
                if tail.is_empty() && heads.len() >= 2 {
                    let mut lists: Vec<Vec<&str>> = Vec::with_capacity(heads.len());
                    for h in &heads {
                        let mut v = vec![h.as_str()];
                        v.extend(crate::pinyin_aux::fuzzy_variants(h));
                        lists.push(v);
                    }
                    // 笛卡尔积上限，避免长串组合爆炸。
                    let mut combos: Vec<Vec<&str>> = vec![Vec::new()];
                    for opts in &lists {
                        if combos.len() * opts.len() > 8 {
                            combos.clear();
                            break;
                        }
                        let mut next = Vec::with_capacity(combos.len() * opts.len());
                        for prefix in &combos {
                            for o in opts {
                                let mut c = prefix.clone();
                                c.push(o);
                                next.push(c);
                            }
                        }
                        combos = next;
                    }
                    if !combos.is_empty() {
                        let subs: Vec<(Occur, Box<dyn tantivy::query::Query>)> = combos
                            .into_iter()
                            .map(|combo| {
                                let ts: Vec<Term> = combo
                                    .into_iter()
                                    .map(|h| Term::from_field_text(field, h))
                                    .collect();
                                (
                                    Occur::Should,
                                    Box::new(PhraseQuery::new(ts))
                                        as Box<dyn tantivy::query::Query>,
                                )
                            })
                            .collect();
                        return self.top_aux(&searcher, &BooleanQuery::new(subs), limit);
                    }
                    // 超限回落精确 phrase。
                    let phrase_terms: Vec<Term> = heads
                        .iter()
                        .map(|h| Term::from_field_text(field, h))
                        .collect();
                    let query = PhraseQuery::new(phrase_terms);
                    return self.top_aux(&searcher, &query, limit);
                }
                if !tail.is_empty() {
                    let mut subs: Vec<(Occur, Box<dyn tantivy::query::Query>)> =
                        Vec::with_capacity(heads.len() + 1);
                    for h in &heads {
                        subs.push((
                            Occur::Must,
                            Box::new(TermQuery::new(
                                Term::from_field_text(field, h),
                                IndexRecordOption::Basic,
                            )) as Box<dyn tantivy::query::Query>,
                        ));
                    }
                    if let Ok(re) = RegexQuery::from_pattern(&format!("{tail}.*"), field) {
                        subs.push((Occur::Must, Box::new(re) as Box<dyn tantivy::query::Query>));
                    }
                    return self.top_aux(&searcher, &BooleanQuery::new(subs), limit);
                }
            }
        }
        let query: Box<dyn tantivy::query::Query> = if terms.len() == 1 {
            let t = &terms[0];
            // token 已是小写字母数字（simple+lower），无正则元字符，可直接拼 ^t.*
            // （首字母串走这里；全拼侧切分失败的也回落到这里，如单音节 `ma`）。
            let re = RegexQuery::from_pattern(&format!("{t}.*"), field)
                .map_err(|e| Error::Index(format!("拼音正则查询构造失败: {e}")))?;
            Box::new(BooleanQuery::new(vec![
                (
                    Occur::Should,
                    Box::new(TermQuery::new(
                        Term::from_field_text(field, t),
                        IndexRecordOption::Basic,
                    )) as Box<dyn tantivy::query::Query>,
                ),
                (
                    Occur::Should,
                    Box::new(re) as Box<dyn tantivy::query::Query>,
                ),
            ]))
        } else {
            let subs: Vec<(Occur, Box<dyn tantivy::query::Query>)> = terms
                .iter()
                .map(|t| {
                    (
                        Occur::Should,
                        Box::new(TermQuery::new(
                            Term::from_field_text(field, t),
                            IndexRecordOption::Basic,
                        )) as Box<dyn tantivy::query::Query>,
                    )
                })
                .collect();
            Box::new(BooleanQuery::new(subs))
        };
        let top = searcher.search(&*query, &TopDocs::with_limit(limit).order_by_score())?;
        let mut out = Vec::with_capacity(top.len());
        for (score, addr) in top {
            let doc: tantivy::TantivyDocument = searcher.doc(addr)?;
            let frn = doc
                .get_first(self.fields.frn)
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let volume_id = doc
                .get_first(self.fields.volume)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            out.push((volume_id, frn, score));
        }
        Ok(out)
    }

    /// 辅库 TopDocs 收集（phrase/boolean 早退路径共用）。
    fn top_aux(
        &self,
        searcher: &tantivy::Searcher,
        query: &dyn tantivy::query::Query,
        limit: usize,
    ) -> Result<Vec<(String, u64, f32)>> {
        let top = searcher.search(query, &TopDocs::with_limit(limit).order_by_score())?;
        let mut out = Vec::with_capacity(top.len());
        for (score, addr) in top {
            let doc: tantivy::TantivyDocument = searcher.doc(addr)?;
            let frn = doc
                .get_first(self.fields.frn)
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let volume_id = doc
                .get_first(self.fields.volume)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            out.push((volume_id, frn, score));
        }
        Ok(out)
    }
    /// 按 upsert/delete 键批量取 snippet（service 搜索装配用）。
    ///
    /// v2 按需回读：doc 存 path（STORED）→ 回读原文切窗口（snippet.rs）。
    /// 返回 `key → snippet HTML`；找不到/回读失败/无命中的 key 缺席（调用方回退空串）。
    /// `cap` 截断输入规模，防大页 full-scan。
    pub fn snippets_for_keys(
        &self,
        query_text: &str,
        keys: &[u64],
        cap: usize,
    ) -> Result<std::collections::HashMap<u64, String>> {
        Ok(self
            .snippets_for_keys_windowed(query_text, keys, cap, 0)?
            .into_iter()
            .map(|(k, (html, _, _))| (k, html))
            .collect())
    }

    /// 按 key 批量取第 `window_idx` 个匹配窗口的 snippet（上一个/下一个用），
    /// 返回 `key → (html, 全文匹配点总数)`；找不到/回读失败的 key 缺席。
    ///
    /// 列表装配有界成本（搜索超时的主因曾是这里）：
    /// - 超大文件（`> SNIPPET_LIST_MAX_BYTES`，如十几 MB 的 xlsx 解析一次 25 秒）
    ///   直接缺席——行不受影响，选中后按需走单窗补取；
    /// - 全局预算 `SNIPPET_LIST_BUDGET_MS`，超时即停，剩下的行同样懒取。
    pub fn snippets_for_keys_windowed(
        &self,
        query_text: &str,
        keys: &[u64],
        cap: usize,
        window_idx: usize,
    ) -> Result<std::collections::HashMap<u64, (String, usize, usize)>> {
        use std::collections::HashMap;
        let mut out = HashMap::new();
        if keys.is_empty() || cap == 0 {
            return Ok(out);
        }
        let started = std::time::Instant::now();
        self.reader.reload()?;
        let searcher = self.reader.searcher();
        let terms = content_needles(query_text);
        if terms.is_empty() {
            return Ok(out);
        }
        for key in keys.iter().take(cap) {
            if started.elapsed().as_millis() as u64 >= SNIPPET_LIST_BUDGET_MS {
                break;
            }
            let tq = tantivy::query::TermQuery::new(
                Term::from_field_u64(self.fields.key, *key),
                IndexRecordOption::Basic,
            );
            let top = searcher.search(&tq, &TopDocs::with_limit(1).order_by_score())?;
            let Some((_, addr)) = top.first() else {
                continue;
            };
            let doc: tantivy::TantivyDocument = searcher.doc(*addr)?;
            let path = doc
                .get_first(self.fields.path)
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if path.is_empty() {
                continue;
            }
            let mtime = doc
                .get_first(self.fields.mtime)
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            // 超大文件跳过列表摘要（office/大文本解析一次可达数十秒：18MB xlsx
            // 约 25 秒）：行保留（无 snippet），选中后单窗按需补取。
            // 用实时 stat 而不用索引里存的 size（后者在回填期可能为零/过期）；
            // stat 不触发云占位下载，10 个 key 的开销可忽略。
            let too_big = std::fs::metadata(path)
                .map(|m| m.len() > SNIPPET_LIST_MAX_BYTES)
                .unwrap_or(false);
            if too_big {
                continue;
            }
            if let Some((html, total, window_used)) = self
                .snippets
                .for_doc_windowed_key(Some(*key), path, mtime, query_text, &terms, window_idx)
            {
                out.insert(*key, (html, total, window_used));
            }
        }
        Ok(out)
    }

    /// 按 key 批量读内容徽标（宏 / 加密 / 不完整）。
    /// 走 FAST 列，免 STORED、免 schema bump；找不到的 key 缺席。
    pub fn flags_for_keys(
        &self,
        keys: &[u64],
        cap: usize,
    ) -> Result<std::collections::HashMap<u64, ContentDocFlags>> {
        use std::collections::HashMap;
        let mut out = HashMap::new();
        if keys.is_empty() || cap == 0 {
            return Ok(out);
        }
        self.reader.reload()?;
        let searcher = self.reader.searcher();
        for key in keys.iter().take(cap) {
            let tq = tantivy::query::TermQuery::new(
                Term::from_field_u64(self.fields.key, *key),
                IndexRecordOption::Basic,
            );
            let top = searcher.search(&tq, &TopDocs::with_limit(1).order_by_score())?;
            let Some((_, addr)) = top.first() else {
                continue;
            };
            let reader = searcher.segment_reader(addr.segment_ord);
            let ff = reader.fast_fields();
            let macros = ff
                .u64("has_macros")
                .ok()
                .and_then(|c| c.first(addr.doc_id))
                .unwrap_or(0)
                != 0;
            let encrypted = ff
                .u64("encrypted")
                .ok()
                .and_then(|c| c.first(addr.doc_id))
                .unwrap_or(0)
                != 0;
            let partial = ff
                .u64("partial")
                .ok()
                .and_then(|c| c.first(addr.doc_id))
                .unwrap_or(0)
                != 0;
            if macros || encrypted || partial {
                out.insert(
                    *key,
                    ContentDocFlags {
                        has_macros: macros,
                        encrypted,
                        partial,
                    },
                );
            }
        }
        Ok(out)
    }
    /// 按 key 取全部匹配窗口（AnyTXT 式编号列表用）：一次回读，逐窗渲染。
    /// 返回 `(Vec<(实际窗口号, html)>, 全文匹配点总数)`；`cap` 截断返回个数。
    pub fn all_windows_for_key(
        &self,
        query_text: &str,
        key: u64,
        cap: usize,
    ) -> Result<Option<(Vec<(usize, String)>, usize)>> {
        if cap == 0 {
            return Ok(None);
        }
        self.reader.reload()?;
        let searcher = self.reader.searcher();
        let terms = content_needles(query_text);
        if terms.is_empty() {
            return Ok(None);
        }
        let tq = tantivy::query::TermQuery::new(
            Term::from_field_u64(self.fields.key, key),
            IndexRecordOption::Basic,
        );
        let top = searcher.search(&tq, &TopDocs::with_limit(1).order_by_score())?;
        let Some((_, addr)) = top.first() else {
            return Ok(None);
        };
        let doc: tantivy::TantivyDocument = searcher.doc(*addr)?;
        let path = doc
            .get_first(self.fields.path)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if path.is_empty() {
            return Ok(None);
        }
        // 超大文件跳过全窗列表（与 snippets_for_keys_windowed 同口径）：
        // 单窗走按需补取通道，列表不为一个巨文件卡住整个面板。
        if std::fs::metadata(path)
            .map(|m| m.len() > SNIPPET_LIST_MAX_BYTES)
            .unwrap_or(false)
        {
            return Ok(None);
        }
        let mtime = doc
            .get_first(self.fields.mtime)
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        Ok(self
            .snippets
            .all_windows_key(Some(key), path, mtime, query_text, &terms, cap))
    }

    /// 全文文本预览用：一次抽取（缓存）+ 命中 spans；输出截断到 `wire_cap`
    ///（char 边界），`truncated` 明示是否被体积/上限截断；超大文件直接 None
    ///（调用方回退摘要窗）。返回 `(文本, 命中字节区间, 全文匹配点总数, 是否截断)`。
    pub fn full_text_for_key(
        &self,
        query_text: &str,
        key: u64,
        wire_cap: usize,
    ) -> Result<Option<(String, Vec<(usize, usize)>, usize, bool)>> {
        let terms = content_needles(query_text);
        if terms.is_empty() {
            return Ok(None);
        }
        self.reader.reload()?;
        let searcher = self.reader.searcher();
        let tq = tantivy::query::TermQuery::new(
            Term::from_field_u64(self.fields.key, key),
            IndexRecordOption::Basic,
        );
        let top = searcher.search(&tq, &TopDocs::with_limit(1).order_by_score())?;
        let Some((_, addr)) = top.first() else {
            return Ok(None);
        };
        let doc: tantivy::TantivyDocument = searcher.doc(*addr)?;
        let path = doc
            .get_first(self.fields.path)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if path.is_empty() {
            return Ok(None);
        }
        let mtime = doc
            .get_first(self.fields.mtime)
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let text = match self.snippets.full_text_with_key(Some(key), path, mtime) {
            Some(t) => t,
            None => return Ok(None),
        };
        let mut spans = crate::snippet::match_spans(&text, &terms);
        let total = spans.len();
        // 截断到传输上限（char 边界），命中区间同步裁剪，总数照实。
        let mut truncated = false;
        let mut out = text.to_string();
        if out.len() > wire_cap {
            let mut n = wire_cap.min(out.len());
            while !out.is_char_boundary(n) {
                n -= 1;
            }
            out.truncate(n);
            out.push_str("\n[内容过长，仅显示开头部分]");
            truncated = true;
        }
        spans.retain(|(a, _)| *a < out.len());
        Ok(Some((out, spans, total, truncated)))
    }

    /// 返回按 BM25 排序的 (volume_id, frn, score, snippet)。
    pub fn search(&self, query_text: &str, limit: usize) -> Result<Vec<ContentHit>> {
        self.reader.reload()?;
        self.reader.reload()?;
        let searcher = self.reader.searcher();
        let qp = QueryParser::for_index(searcher.index(), vec![self.fields.body]);
        let query = qp.parse_query(query_text).map_err(Error::from)?;
        let top = searcher.search(&query, &TopDocs::with_limit(limit).order_by_score())?;
        let terms = content_needles(query_text);
        // snippet 按需回读原文，贵：只给前 5 个生成，其余空串（展示页按需取）。
        let snippet_cap = top.len().min(5);
        let mut out = Vec::with_capacity(top.len());
        for (i, (score, addr)) in top.into_iter().enumerate() {
            let doc: tantivy::TantivyDocument = searcher.doc(addr)?;
            let frn = doc
                .get_first(self.fields.frn)
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let volume_id = doc
                .get_first(self.fields.volume)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let snippet = if i < snippet_cap && !terms.is_empty() {
                let path = doc
                    .get_first(self.fields.path)
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let mtime = doc
                    .get_first(self.fields.mtime)
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if path.is_empty() {
                    String::new()
                } else {
                    self.snippets
                        .for_doc_key(
                            Some(doc_key(&volume_id, frn)),
                            path,
                            mtime,
                            query_text,
                            &terms,
                        )
                        .unwrap_or_default()
                }
            } else {
                String::new()
            };
            out.push(ContentHit {
                volume_id,
                frn,
                score,
                snippet,
            });
        }
        Ok(out)
    }
}

impl findx2_core::ContentSearch for TantivyContentIndex {
    fn search_content(
        &self,
        query: &str,
        limit: usize,
        mode: findx2_core::ContentMatchMode,
    ) -> std::result::Result<Vec<(String, u64)>, findx2_core::Error> {
        let m = match mode {
            findx2_core::ContentMatchMode::Exact => MatchMode::Exact,
            findx2_core::ContentMatchMode::All => MatchMode::All,
            findx2_core::ContentMatchMode::Any => MatchMode::Any,
        };
        self.search_ids_mode(query, limit, m)
            .map(|hits| {
                hits.into_iter()
                    .map(|(volume_id, frn, _)| (volume_id, frn))
                    .collect()
            })
            .map_err(|e| findx2_core::Error::Persist(format!("内容索引查询失败: {e}")))
    }
}

impl ContentIndex {
    pub fn is_light(&self) -> bool {
        matches!(self, ContentIndex::Light(_))
    }

    /// 轻量引擎运行期统计；旧 Tantivy 引擎返回 None。
    pub fn light_stats(&self) -> Option<crate::light_store::LightStats> {
        match self {
            ContentIndex::Light(l) => Some(l.stats()),
            ContentIndex::Tantivy(_) => None,
        }
    }

    pub fn index_doc(&self, meta: &DocMeta, body: &str) -> Result<()> {
        match self {
            ContentIndex::Light(l) => l.index_doc(meta, body),
            ContentIndex::Tantivy(t) => t.index_doc(meta, body),
        }
    }

    pub fn doctext_store(&self) -> &Arc<crate::doctext::DocTextStore> {
        match self {
            ContentIndex::Light(l) => l.doctext_store(),
            ContentIndex::Tantivy(t) => t.doctext_store(),
        }
    }

    pub fn gc_doctext(&self) -> Result<crate::doctext::DocTextGcStats> {
        match self {
            ContentIndex::Light(l) => l.gc_doctext(),
            ContentIndex::Tantivy(t) => t.gc_doctext(),
        }
    }

    pub fn delete_by_frn(&self, volume_id: &str, frn: u64) -> Result<()> {
        match self {
            ContentIndex::Light(l) => l.delete_by_frn(volume_id, frn),
            ContentIndex::Tantivy(t) => t.delete_by_frn(volume_id, frn),
        }
    }

    /// 遍历当前有效文档的键与元数据（不解码正文）。resync 收尾对账用：
    /// 库里存在但本轮计划里没有的条目必须打墓碑，否则「已删除的文件」会一直
    /// 留在内容索引里被搜出来（假命中）。
    pub fn for_each_active_meta(
        &self,
        f: impl FnMut(u64, &crate::light_store::DocMetaRecord) -> Result<()>,
    ) -> Result<u64> {
        match self {
            ContentIndex::Light(l) => l.for_each_active_meta(f),
            ContentIndex::Tantivy(_) => Ok(0),
        }
    }

    /// 已入库文档的 `(size, mtime)`，用于增量构建跳过「完全没变」的文件。
    /// 轻量引擎走 key→record 的元数据查询（不解码正文）；旧 Tantivy 引擎不提供，
    /// 一律返回 `None`（等价于「没入库过」，只会让这次构建多做一次抽取，不会错）。
    pub fn indexed_size_mtime(&self, volume_id: &str, frn: u64) -> Option<(u64, u64)> {
        match self {
            ContentIndex::Light(l) => l
                .meta_for_key(doc_key(volume_id, frn))
                .map(|r| (r.size, r.mtime)),
            ContentIndex::Tantivy(_) => None,
        }
    }

    /// 复用读：取既有库里同一 (卷, frn) 的元数据与正文。
    ///
    /// 重建时的「未变文档搬正文」靠它：命中后不再打开文件、不再走 PDF/Office
    /// 抽取，只需要一次解压。旧 Tantivy 引擎不提供（返回 `None`，退化成重新抽取）。
    pub fn reused_doc(
        &self,
        volume_id: &str,
        frn: u64,
    ) -> Option<(crate::light_store::DocMetaRecord, std::sync::Arc<String>)> {
        match self {
            ContentIndex::Light(l) => l.doc_for_key(doc_key(volume_id, frn)),
            ContentIndex::Tantivy(_) => None,
        }
    }

    pub fn commit(&self) -> Result<()> {
        match self {
            ContentIndex::Light(l) => l.commit(),
            ContentIndex::Tantivy(t) => t.commit(),
        }
    }

    pub fn release_writer(&self) {
        match self {
            ContentIndex::Light(l) => l.release_writer(),
            ContentIndex::Tantivy(t) => t.release_writer(),
        }
    }

    pub fn reopen_writer(&self) -> Result<()> {
        match self {
            ContentIndex::Light(l) => l.reopen_writer(),
            ContentIndex::Tantivy(t) => t.reopen_writer(),
        }
    }

    pub fn segment_count(&self) -> usize {
        match self {
            ContentIndex::Light(l) => l.segment_count(),
            ContentIndex::Tantivy(t) => t.segment_count(),
        }
    }

    pub fn finish_chunk(&self) -> Result<()> {
        match self {
            ContentIndex::Light(l) => l.finish_chunk(),
            ContentIndex::Tantivy(t) => t.finish_chunk(),
        }
    }

    pub fn garbage_collect(&self) -> Result<()> {
        match self {
            ContentIndex::Light(l) => l.garbage_collect(),
            ContentIndex::Tantivy(t) => t.garbage_collect(),
        }
    }

    pub fn reload(&self) -> Result<()> {
        match self {
            ContentIndex::Light(l) => l.reload(),
            ContentIndex::Tantivy(t) => t.reload(),
        }
    }

    pub fn optimize(&self) -> Result<()> {
        match self {
            ContentIndex::Light(l) => l.optimize(),
            ContentIndex::Tantivy(t) => t.optimize(),
        }
    }

    /// 文本仍是旧格式（整篇一条 zstd）的段 id。Tantivy 引擎没有这个概念，恒为空。
    pub fn legacy_text_segment_ids(&self) -> Vec<u64> {
        match self {
            ContentIndex::Light(l) => l.legacy_text_segment_ids(),
            ContentIndex::Tantivy(_) => Vec::new(),
        }
    }

    /// 把一批旧文本格式的段重编码成 v2 分块格式。Tantivy 引擎不支持，直接返回 0。
    pub fn reencode_legacy_text_batch(&self, batch_bytes: u64) -> Result<usize> {
        match self {
            ContentIndex::Light(l) => l.reencode_legacy_text_batch(batch_bytes),
            ContentIndex::Tantivy(_) => Ok(0),
        }
    }

    pub fn num_docs(&self) -> u64 {
        match self {
            ContentIndex::Light(l) => l.num_docs(),
            ContentIndex::Tantivy(t) => t.num_docs(),
        }
    }

    pub fn search_ids(&self, query_text: &str, limit: usize) -> Result<Vec<(String, u64, f32)>> {
        match self {
            ContentIndex::Light(l) => l.search_ids(query_text, limit),
            ContentIndex::Tantivy(t) => t.search_ids(query_text, limit),
        }
    }

    pub fn search_ids_mode(
        &self,
        query_text: &str,
        limit: usize,
        mode: MatchMode,
    ) -> Result<Vec<(String, u64, f32)>> {
        match self {
            ContentIndex::Light(l) => l.search_ids_mode(query_text, limit, mode),
            ContentIndex::Tantivy(t) => t.search_ids_mode(query_text, limit, mode),
        }
    }

    pub fn search_pinyin(
        &self,
        query_text: &str,
        limit: usize,
        for_full: bool,
    ) -> Result<Vec<(String, u64, f32)>> {
        match self {
            ContentIndex::Light(l) => l.search_pinyin(query_text, limit, for_full),
            ContentIndex::Tantivy(t) => t.search_pinyin(query_text, limit, for_full),
        }
    }

    pub fn snippets_for_keys(
        &self,
        query_text: &str,
        keys: &[u64],
        cap: usize,
    ) -> Result<std::collections::HashMap<u64, String>> {
        match self {
            ContentIndex::Light(l) => l.snippets_for_keys(query_text, keys, cap),
            ContentIndex::Tantivy(t) => t.snippets_for_keys(query_text, keys, cap),
        }
    }

    pub fn snippets_for_keys_windowed(
        &self,
        query_text: &str,
        keys: &[u64],
        cap: usize,
        window_idx: usize,
    ) -> Result<std::collections::HashMap<u64, (String, usize, usize)>> {
        match self {
            ContentIndex::Light(l) => {
                l.snippets_for_keys_windowed(query_text, keys, cap, window_idx)
            }
            ContentIndex::Tantivy(t) => {
                t.snippets_for_keys_windowed(query_text, keys, cap, window_idx)
            }
        }
    }

    pub fn flags_for_keys(
        &self,
        keys: &[u64],
        cap: usize,
    ) -> Result<std::collections::HashMap<u64, ContentDocFlags>> {
        match self {
            ContentIndex::Light(l) => l.flags_for_keys(keys, cap),
            ContentIndex::Tantivy(t) => t.flags_for_keys(keys, cap),
        }
    }

    pub fn all_windows_for_key(
        &self,
        query_text: &str,
        key: u64,
        cap: usize,
    ) -> Result<Option<(Vec<(usize, String)>, usize)>> {
        match self {
            ContentIndex::Light(l) => l.all_windows_for_key(query_text, key, cap),
            ContentIndex::Tantivy(t) => t.all_windows_for_key(query_text, key, cap),
        }
    }

    pub fn full_text_for_key(
        &self,
        query_text: &str,
        key: u64,
        wire_cap: usize,
    ) -> Result<Option<(String, Vec<(usize, usize)>, usize, bool)>> {
        match self {
            ContentIndex::Light(l) => l.full_text_for_key(query_text, key, wire_cap),
            ContentIndex::Tantivy(t) => t.full_text_for_key(query_text, key, wire_cap),
        }
    }

    pub fn search(&self, query_text: &str, limit: usize) -> Result<Vec<ContentHit>> {
        match self {
            ContentIndex::Light(l) => l.search(query_text, limit),
            ContentIndex::Tantivy(t) => t.search(query_text, limit),
        }
    }

    /// 拼音辅库回填：仅轻量主库支持遍历有效文档文本；旧 Tantivy 主库由
    /// `pinyin_aux::build_aux_from_index` 走旧倒排扫描路径。
    pub(crate) fn for_each_light_doc(
        &self,
        f: &mut dyn FnMut(&crate::light_store::DocMetaRecord, &str) -> Result<()>,
    ) -> Result<u64> {
        match self {
            ContentIndex::Light(l) => l.for_each_active_doc(f),
            ContentIndex::Tantivy(_) => Err(Error::Index(
                "for_each_light_doc 只支持 light 主库".into(),
            )),
        }
    }
}

impl findx2_core::ContentSearch for ContentIndex {
    fn search_content(
        &self,
        query: &str,
        limit: usize,
        mode: findx2_core::ContentMatchMode,
    ) -> std::result::Result<Vec<(String, u64)>, findx2_core::Error> {
        match self {
            ContentIndex::Light(l) => l.search_content(query, limit, mode),
            ContentIndex::Tantivy(t) => t.search_content(query, limit, mode),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::tokenizer::{TokenStream, Tokenizer};

    fn tokens_of(text: &str) -> Vec<String> {
        let mut t = HybridTokenizer::new();
        let mut stream = t.token_stream(text);
        let mut out = Vec::new();
        while stream.advance() {
            out.push(stream.token().text.clone());
        }
        out
    }

    #[test]
    fn content_dir_honours_sidecar_override() {
        let dir = std::env::temp_dir().join(format!(
            "findx-content-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let index = dir.join("index.bin");
        assert!(content_dir_for(&index)
            .to_string_lossy()
            .ends_with("index.bin.content"));
        let mut side = index.as_os_str().to_owned();
        side.push(".content-dir");
        std::fs::write(std::path::PathBuf::from(side), "E:\\FindX\\content\r\n").unwrap();
        assert_eq!(
            content_dir_for(&index),
            std::path::PathBuf::from("E:\\FindX\\content")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rollback_restores_legacy_backup_and_keeps_light_index() {
        let root = std::env::temp_dir().join(format!(
            "findx-rollback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let index = root.join("index.bin");
        let active = root.join("index.bin.content");
        let light_aux = active.with_file_name("index.bin.content.pinyin-initials");
        std::fs::create_dir_all(&active).unwrap();
        std::fs::create_dir_all(&light_aux).unwrap();
        std::fs::write(active.join("meta.json"), "{}").unwrap();
        std::fs::write(active.join("schema_version.json"), SCHEMA_VERSION.to_string()).unwrap();
        std::fs::write(active.join("light_manifest.json"), "{}").unwrap();
        std::fs::write(active.join("light.marker"), "new").unwrap();
        std::fs::write(light_aux.join("aux.marker"), "light-aux").unwrap();
        std::fs::write(active.with_file_name("index.bin.content.resume"), "{}").unwrap();

        let backup = legacy_content_backup_dir(&active);
        let backup_aux = backup.with_file_name(format!(
            "index.bin.content{}.pinyin-initials",
            LEGACY_CONTENT_BACKUP_SUFFIX
        ));
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::create_dir_all(&backup_aux).unwrap();
        std::fs::write(backup.join("meta.json"), "{}").unwrap();
        std::fs::write(backup.join("schema_version.json"), SCHEMA_VERSION.to_string()).unwrap();
        std::fs::write(backup.join("legacy.marker"), "old").unwrap();
        std::fs::write(backup_aux.join("aux.marker"), "old-aux").unwrap();
        assert!(is_legacy_tantivy_dir(&backup));

        let out = rollback_legacy_content(&index).unwrap();
        assert!(!out.already_legacy);
        assert_eq!(out.restored, active);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert_eq!(std::fs::read_to_string(active.join("legacy.marker")).unwrap(), "old");
        assert!(!active.join("light_manifest.json").exists());
        assert!(!active.join("light.marker").exists());
        assert_eq!(
            std::fs::read_to_string(active.with_file_name("index.bin.content.pinyin-initials").join("aux.marker")).unwrap(),
            "old-aux"
        );
        assert!(!backup.exists());
        assert!(!active.with_file_name("index.bin.content.resume").exists());
        let kept = out.kept_light.expect("轻量索引应改名保留");
        assert_eq!(std::fs::read_to_string(kept.join("light.marker")).unwrap(), "new");
        assert!(kept.join("light_manifest.json").is_file());
        assert_eq!(
            std::fs::read_to_string(kept.with_file_name(format!(
                "{}.pinyin-initials",
                kept.file_name().unwrap().to_string_lossy()
            )).join("aux.marker")).unwrap(),
            "light-aux"
        );
        let again = rollback_legacy_content(&index).unwrap();
        assert!(again.already_legacy);
        assert!(again.kept_light.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_clears_pointer_when_default_dir_is_legacy() {
        let root = std::env::temp_dir().join(format!(
            "findx-rollback-ptr-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let index = root.join("index.bin");
        let default_dir = root.join("index.bin.content");
        let light_dir = root.join("content-123");
        std::fs::create_dir_all(&default_dir).unwrap();
        std::fs::create_dir_all(&light_dir).unwrap();
        std::fs::write(default_dir.join("meta.json"), "{}").unwrap();
        std::fs::write(default_dir.join("schema_version.json"), SCHEMA_VERSION.to_string()).unwrap();
        std::fs::write(default_dir.join("legacy.marker"), "old").unwrap();
        std::fs::write(light_dir.join("light_manifest.json"), "{}").unwrap();
        std::fs::write(light_dir.join("light.marker"), "new").unwrap();
        let pointer = root.join("index.bin.content-dir");
        std::fs::write(&pointer, light_dir.to_string_lossy().as_ref()).unwrap();
        assert_eq!(content_dir_for(&index), light_dir);

        let out = rollback_legacy_content(&index).unwrap();
        assert_eq!(out.restored, default_dir);
        assert_eq!(out.kept_light.as_deref(), Some(light_dir.as_path()));
        assert!(!pointer.exists());
        assert_eq!(content_dir_for(&index), default_dir);
        assert_eq!(std::fs::read_to_string(default_dir.join("legacy.marker")).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(light_dir.join("light.marker")).unwrap(), "new");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_errors_when_light_has_no_legacy_backup() {
        let root = std::env::temp_dir().join(format!(
            "findx-rollback-none-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let index = root.join("index.bin");
        let active = root.join("index.bin.content");
        std::fs::create_dir_all(&active).unwrap();
        std::fs::write(active.join("meta.json"), "{}").unwrap();
        std::fs::write(active.join("schema_version.json"), SCHEMA_VERSION.to_string()).unwrap();
        std::fs::write(active.join("light_manifest.json"), "{}").unwrap();
        assert!(rollback_legacy_content(&index).is_err());
        assert!(active.join("light_manifest.json").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ascii_fast_path_tokenizes() {
        // ASCII 快道：切分 + 小写 + 去超长（和 AnyTXT FoldCase 对齐）。
        let toks = tokens_of("Hello World foo 123");
        assert!(toks.iter().any(|t| t == "hello"));
        assert!(toks.iter().any(|t| t == "foo"));
        assert!(!toks.is_empty());
        // 40 字符以上 token 被丢弃（minified/哈希行不进索引）。
        let long = "a".repeat(41);
        assert!(tokens_of(&long).is_empty());
    }

    #[test]
    fn positions_are_ordinal() {
        // position 必须是词序号 0,1,2...（不是字符偏移），PhraseQuery 才有效。
        let mut t = HybridTokenizer::new();
        let mut st = t.token_stream("马春天加入青松");
        let mut out = Vec::new();
        while st.advance() {
            out.push(st.token().position);
        }
        assert_eq!(
            out,
            (0..out.len()).collect::<Vec<_>>(),
            "position 必须连续无跳号"
        );
        assert!(out.len() >= 3);

        // 标点/空白不占 position：短语可以跨标点。
        let mut t2 = HybridTokenizer::new();
        let mut st2 = t2.token_stream("马春天，。加入");
        let mut out2 = Vec::new();
        while st2.advance() {
            out2.push(st2.token().position);
        }
        assert_eq!(out2, (0..out2.len()).collect::<Vec<_>>());
    }

    #[test]
    fn ascii_runs_are_whole_words() {
        // 中文文档里夹的英文/数字必须整词入索引（旧实现会逐字符切）。
        let toks = tokens_of("hello world 2024年度报告");
        assert!(toks.iter().any(|t| t == "hello"), "{toks:?}");
        assert!(toks.iter().any(|t| t == "world"), "{toks:?}");
        assert!(toks.iter().any(|t| t == "2024"), "{toks:?}");
        assert!(toks.iter().any(|t| t == "年度"), "{toks:?}");
    }

    #[test]
    fn phrase_matches_contiguous_only() {
        use tantivy::collector::TopDocs;
        use tantivy::doc;
        use tantivy::query::BooleanQuery;
        use tantivy::query::Occur;
        use tantivy::{Index, Term};

        let (schema, fields) = build_schema();
        let index = Index::create_in_ram(schema);
        index
            .tokenizers()
            .register(TOKENIZER_JIEBA, HybridTokenizer::new());
        let mut w = index
            .writer::<tantivy::TantivyDocument>(50_000_000)
            .unwrap();
        w.add_document(doc!(fields.key => 1u64, fields.body => "我与青松——马春天采访文稿"))
            .unwrap();
        w.add_document(doc!(fields.key => 2u64, fields.body => "马加入春天"))
            .unwrap();
        w.add_document(doc!(fields.key => 3u64, fields.body => "山东哈尔滨理工大学"))
            .unwrap();
        w.commit().unwrap();

        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        let mut tok = HybridTokenizer::new();

        // 「马春天」只应命中连续出现的那一篇；「马加入春天」不算；无关文档不算。
        let q1 = content_word_query(fields.body, &mut tok, "马春天").unwrap();
        let top = searcher
            .search(q1.as_ref(), &TopDocs::with_limit(10).order_by_score())
            .unwrap();
        assert_eq!(top.len(), 1, "马春天 误召回：只应命中连续出现的一篇");

        let q2 = content_word_query(fields.body, &mut tok, "我与青松").unwrap();
        let top2 = searcher
            .search(q2.as_ref(), &TopDocs::with_limit(10).order_by_score())
            .unwrap();
        assert_eq!(top2.len(), 1);

        // 两个词 AND：都连续出现才命中。
        let both = BooleanQuery::new(vec![(Occur::Must, q1), (Occur::Must, q2)]);
        let top3 = searcher
            .search(&both, &TopDocs::with_limit(10).order_by_score())
            .unwrap();
        assert_eq!(top3.len(), 1);
    }

    #[test]
    fn cjk_still_segments() {
        // 含 CJK 走结巴： smoke 级断言不断言具体切分（词典版本相关）。
        let toks = tokens_of("全文搜索 hello world");
        assert!(toks.len() >= 2);
        assert!(toks
            .iter()
            .any(|t| t.contains("全文") || t.contains("搜索")));
    }

    /// 端到端：建库 → 索引进倒排 → 三种模式检索。
    /// 直接覆盖用户实测的误召回：搜「马春天」不能命中「马加入春天」。
    #[test]
    fn search_modes_end_to_end() {
        let dir = std::env::temp_dir().join(format!("findx2-content-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let idx = open_or_create(&dir).unwrap();
        let meta = |frn: u64| DocMeta {
            frn,
            volume_id: "v".into(),
            path: format!("f{frn}.txt"),
            mtime: 0,
            size: 0,
            meta: Default::default(),
            tags: Vec::new(),
            fingerprint: None,
        };
        idx.index_doc(&meta(1), "我与青松——马春天采访文稿").unwrap();
        idx.index_doc(&meta(2), "马加入春天").unwrap();
        idx.index_doc(&meta(3), "山东哈尔滨理工大学").unwrap();
        idx.index_doc(&meta(4), "青松测评学校").unwrap();
        idx.commit().unwrap();

        // 单词短语：只命中连续出现的那一篇（「马加入春天」不算）。
        let hit = idx.search_ids_mode("马春天", 10, MatchMode::All).unwrap();
        assert_eq!(hit.len(), 1, "马春天 误召回：{hit:?}");
        assert_eq!(hit[0].1, 1);

        // 两个词的 AND：两段都连续出现才命中。
        let both = idx
            .search_ids_mode("马春天 我与青松", 10, MatchMode::All)
            .unwrap();
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].1, 1);

        // 全匹配（整串）：查询顺序是「马春天 我与青松」，原文顺序相反 → 不命中。
        let exact = idx
            .search_ids_mode("马春天 我与青松", 10, MatchMode::Exact)
            .unwrap();
        assert!(exact.is_empty(), "整串模式要求严格连续：{exact:?}");

        // OR：任一词命中即可，三篇里至少命中前两篇相邻词中的一篇。
        let any = idx
            .search_ids_mode("马春天 山东", 10, MatchMode::Any)
            .unwrap();
        assert_eq!(any.len(), 2, "OR 应命中 马春天 与 山东 两篇：{any:?}");

        // 单字：前缀命中以该字开头的词（对齐 AnyTXT 的 prefix=1）。
        let one = idx.search_ids_mode("青", 10, MatchMode::All).unwrap();
        assert!(
            one.iter().any(|(_, frn, _)| *frn == 4),
            "单字『青』应命中『青松测评学校』：{one:?}"
        );
        let miss = idx.search_ids_mode("岛", 10, MatchMode::All).unwrap();
        assert!(miss.is_empty(), "『岛』不应命中任何文档：{miss:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_v4_is_reported_as_stale() {
        let root = std::env::temp_dir().join(format!("findx2-content-schema-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let index_bin = root.join("index.bin");
        let cdir = content_dir_for(&index_bin);
        std::fs::create_dir_all(&cdir).unwrap();
        std::fs::write(cdir.join("meta.json"), "{}").unwrap();
        std::fs::write(cdir.join("schema_version.json"), "4").unwrap();
        assert!(schema_mismatch(&index_bin));
        assert!(open_if_exists(&index_bin).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn metadata_filters_combine_with_text() {
        let dir = std::env::temp_dir().join(format!("findx2-content-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let idx = open_or_create(&dir).unwrap();
        let mut meta = DocMeta {
            frn: 1,
            volume_id: "v".into(),
            path: "macro.docx".into(),
            mtime: 0,
            size: 0,
            meta: Default::default(),
            tags: Vec::new(),
            fingerprint: None,
        };
        meta.meta.facts.macros = true;
        meta.meta.facts.encrypted = false;
        idx.index_doc(&meta, "季度报告 青松").unwrap();
        let mut plain = meta.clone();
        plain.frn = 2;
        plain.path = "plain.docx".into();
        plain.meta = Default::default();
        idx.index_doc(&plain, "季度报告 青松").unwrap();
        idx.commit().unwrap();

        let only_macro = idx.search_ids("has:macros", 10).unwrap();
        assert_eq!(only_macro.len(), 1);
        assert_eq!(only_macro[0].1, 1);

        let macro_and_text = idx.search_ids("has:macros 青松", 10).unwrap();
        assert_eq!(macro_and_text.len(), 1);
        assert_eq!(macro_and_text[0].1, 1);

        let none = idx.search_ids("has:macros 不存在", 10).unwrap();
        assert!(none.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tag_filters_match_whole_tag_names() {
        let dir = std::env::temp_dir().join(format!("findx2-content-tags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let idx = open_or_create(&dir).unwrap();
        let meta = |frn: u64, tags: &[&str]| DocMeta {
            frn,
            volume_id: "v".into(),
            path: format!("f{frn}.txt"),
            mtime: 0,
            size: 0,
            meta: Default::default(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
            fingerprint: None,
        };
        idx.index_doc(&meta(1, &["合同", "2026"]), "季度报告 青松").unwrap();
        idx.index_doc(&meta(2, &["合同归档"]), "季度报告 青松").unwrap();
        idx.index_doc(&meta(3, &[]), "季度报告 青松").unwrap();
        idx.commit().unwrap();
        // 整词命中：tag:合同 只命中标签恰为「合同」的，不命中「合同归档」。
        let hit = idx.search_ids("tag:合同", 10).unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].1, 1);
        // 与正文组合。
        let both = idx.search_ids("tag:合同 青松", 10).unwrap();
        assert_eq!(both.len(), 1);
        // 排除：-tag:合同 后剩两篇。
        let excluded = idx.search_ids("青松 -tag:合同", 10).unwrap();
        assert_eq!(excluded.len(), 2);
        // 纯排除也能查。
        let only_neg = idx.search_ids("-tag:合同", 10).unwrap();
        assert_eq!(only_neg.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_needles_are_phrases_not_tokens() {
        let q = "content:\"马春天 我与青松\" glob:0";
        assert_eq!(content_needles(q), vec!["马春天", "我与青松"]);
        // 预览只标两段短语，不能把单字/二元组也算命中。
        let text = "x 马春天 y 我与青松 z 与 w 青松";
        let spans = crate::snippet::match_spans(text, &content_needles(q));
        assert_eq!(spans.len(), 2, "spans={spans:?}");
        // mix 查询（含 | 分支）同样只取 content: 的值。
        assert_eq!(
            content_needles("马春天 我与青松 | content:\"马春天 我与青松\" glob:0"),
            vec!["马春天", "我与青松"]
        );
        // 没有 content: 时整串作为词（文件名/拼音查询走不到预览）。
        assert_eq!(content_needles("青松"), vec!["青松"]);
    }
}
/// 只读打开一个内容索引目录（**不创建 writer**，不会抢目录锁）。
///
/// 用于「边建边搜」：构建线程持有 writer，查询侧另开一个只读句柄 +
/// `reload()` 就能看到**已提交**的段，不必等整轮建完，也不会互相阻塞。
pub fn open_reader(dir: &Path) -> Result<ContentIndex> {
    std::fs::create_dir_all(dir).map_err(|e| Error::Io(dir.display().to_string(), e))?;
    if crate::light_store::is_light_dir(dir)
        || (!dir.join("meta.json").is_file() && !force_tantivy_engine())
    {
        return Ok(ContentIndex::Light(
            crate::light_store::LightContentIndex::open_reader(dir)?,
        ));
    }
    let (schema, fields) = build_schema();
    let mmap = tantivy::directory::MmapDirectory::open(dir)
        .map_err(|e| Error::Index(format!("打开内容索引目录失败: {e}")))?;
    let index = Index::open_or_create(mmap, schema)?;
    index
        .tokenizers()
        .register(TOKENIZER_JIEBA, HybridTokenizer::new());
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    let doctext = Arc::new(crate::doctext::DocTextStore::open(dir)?);
    let snippets = crate::snippet::SnippetPool::new();
    snippets.set_doctext(doctext.clone());
    Ok(ContentIndex::Tantivy(TantivyContentIndex {
        index,
        fields,
        reader,
        writer: RwLock::new(None),
        snippets,
        doctext,
    }))
}