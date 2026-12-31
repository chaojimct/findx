//! P2 轻量全文索引格式原型。
//!
//! 目标是把内容索引从 Tantivy 的完整倒排/位置体系里拆出来，先用一条可测试的最小链路
//! 验证 WinShun 风格的核心取舍：
//! - CJK 单字 + 相邻字对 gram；
//! - ASCII 字母小写化、空白折叠后取 3-gram（空格/标点参与）；
//! - 96-bit 内容指纹去重：相同文本只存一份 print，倒排中只出现一次 print id；
//! - 不可变段文件 + mmap 只读打开，查询走 binary search + posting 交集；
//! - v3 postings 改为按 gram 的 delta-varint 编码（内存构建仍用 u32 列表，
//!   落盘和查询解码按需进行），显著减小段文件与磁盘写入量。
//!
//! 短于 3 个 ASCII 字符且无 CJK 的查询在原型中返回空，由旧路径兜底（接入时补齐）。

use crate::{Error, Result};
use memmap2::{Mmap, MmapOptions};
use sha2::{Digest, Sha256};
use rayon::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

const MAGIC: &[u8; 8] = b"FXLIGHT1";
/// v3：postings 区从定长 u32 数组改为 delta-varint 字节流（gram_offsets 为字节偏移）。
const VERSION: u32 = 3;
const HEADER_LEN: usize = 128;
/// 单条文本解压上限，防止损坏/manifest 欺骗导致超大分配。
const MAX_TEXT_RECORD_BYTES: usize = 128 * 1024 * 1024;

thread_local! {
    /// 复用一个 zstd 上下文和输出缓冲。每次 encode_all 都会新建 CCtx 并分配数百 KB，
    /// 源码/日志这类小文档上这项固定开销比压缩本身还大（实测 50k 篇 26MB：
    /// encode_all 2.39s → 复用 0.21s，压缩体积 19.2MB → 19.1MB）。
    static TEXT_COMPRESSOR: RefCell<(zstd::bulk::Compressor<'static>, Vec<u8>)> =
        RefCell::new((
            zstd::bulk::Compressor::new(1).expect("init zstd compressor"),
            Vec::new(),
        ));
    /// 同理复用解压上下文：巨文档逐块校验会连续解压几十个 64KB 块，
    /// 每块新建流式 Decoder 的固定开销会放大成几十毫秒长尾。
    static TEXT_DECOMPRESSOR: RefCell<zstd::bulk::Decompressor<'static>> =
        RefCell::new(zstd::bulk::Decompressor::new().expect("init zstd decompressor"));
}

/// v2 文本记录魔数。旧格式前 4 字节是 raw_len（上限 128MB），不可能等于这个值，
/// 所以新旧格式可以在同一份索引里共存，不需要动 manifest 版本。
const TEXT_RECORD_V2_MAGIC: u32 = 0x4658_5432;
/// 文本分块大小：每块独立 zstd 压缩，配合块级布隆剪枝，只为「可能命中」的块付解压代价。
/// 巨文档（实测最大单篇正文 63.6MB、`content:企业所得税` 45 份正文合计 334MB）是内容
/// 查询慢的唯一根因；分块后一篇 63MB 的文档通常只需解 1–2 个块。
const TEXT_BLOCK_BYTES: usize = 64 * 1024;
/// 块窗口向后多看 64 字节：让「起点在本块、终点跨到下一块」的短语仍能完整匹配。
/// 因此长度不超过 64 字节的查询词可以只靠单块窗口判定。
const TEXT_BLOCK_EXT: usize = 64;
/// 是否给某个块建布隆的阈值：≥ 4KB 的正文（即除空文档/极短摘要外全部）都建。
/// 2026-12-30 实测（D:\FindX\content 真实库，781,341 份正文 23.8GB）：
/// - 只给 ≥1MB 的 2,390 份巨文档建档，`content:企业所得税` 已降到 9–11ms；
///   但 `content:有限公司` 的 4,977 份候选里绝大多数是 5KB–900KB 的普通文档，没布隆
///   → 整篇解压，仍需 67–75ms。
/// - 全量给块建布隆的磁盘代价：按真实块头统计，≥1MB 部分 0.46GB；补上 64KB–1MB 的
///   约 0.17GB；再加上 <64KB 的 75.8 万份小文档按实测密度估算约 +0.9GB，
///   相对 6GB 文本索引约 +15–18%，D: 盘完全放得下，换来全部查询都只解命中块。
const TEXT_BLOOM_MIN_DOC: usize = 4 << 10;
/// 布隆密度：每块实际去重 gram 数 × 6 bit（3 次哈希，填充率约 39%，单 gram 假阳性约 6%）。
/// 实测（2026-12-30，D:\FindX\content 真实库）：
/// - 2 bit/gram（初版）填充率 78%，单 gram 假阳性约 47%；`content:企业所得税` 44 份候选
///   中有 313/5376 个块通过布隆，其中两份 20MB+ 的文档在候选块里没找到词后整篇回退解压，
///   单篇 156ms/130ms —— 这就是改完还没到几十毫秒的真凶。
/// - 6 bit/gram 下单 gram 假阳性约 6%，连续 9 个 gram 的假阳性可忽略；布隆体积从约
///   3KB/块 涨到 9KB/块（64KB 块，正文膨胀约 14%），只给 ≥1MB 正文建。
const TEXT_BLOOM_BITS_PER_GRAM: usize = 6;
const TEXT_BLOOM_HASHES: u64 = 3;
/// `record[4..8]`：高 4 位 = 块布隆格式版本（0=早期迁移的固定 2.7KB 小布隆，
/// 1=2bit/gram 仅 ≥1MB 文档，2=6bit/gram 全文档），低 28 位 = 块数。
/// `text_format_needs_rewrite` 据此判断旧段需要重写。
const TEXT_BLOOM_FORMAT_VERSION: u32 = 3;
const TEXT_RECORD_BLOCK_COUNT_MASK: u32 = 0x0FFF_FFFF;

fn bloom_insert(bloom: &mut [u8], h: u64) {
    let bits = bloom.len() * 8;
    let mut x = h;
    for _ in 0..TEXT_BLOOM_HASHES {
        x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (x >> 29);
        let bit = ((x >> 20) as usize) % bits;
        bloom[bit / 8] |= 1 << (bit % 8);
    }
}

fn bloom_contains(bloom: &[u8], h: u64) -> bool {
    let bits = bloom.len() * 8;
    let mut x = h;
    for _ in 0..TEXT_BLOOM_HASHES {
        x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (x >> 29);
        let bit = ((x >> 20) as usize) % bits;
        if bloom[bit / 8] & (1 << (bit % 8)) == 0 {
            return false;
        }
    }
    true
}

/// 块级剪枝：该块的布隆是否「可能」包含全部给定 gram。布隆没有假阴性，返回 false
/// 的块一定不含该词，可以安全跳过解压。空布隆（小文档/旧格式）一律视为「可能」。
pub fn bloom_may_contain_all(bloom: &[u8], grams: &[u64]) -> bool {
    bloom.is_empty() || grams.is_empty() || grams.iter().all(|g| bloom_contains(bloom, *g))
}

fn encode_text_record(text: &str) -> Result<Vec<u8>> {
    let raw = text.as_bytes();
    // 块边界必须落在 UTF-8 字符边界上，否则切片会 panic。
    let mut bounds: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let mut end = (pos + TEXT_BLOCK_BYTES).min(raw.len());
        while end < raw.len() && !text.is_char_boundary(end) {
            end += 1;
        }
        bounds.push((pos, end));
        pos = end;
    }
    if bounds.is_empty() {
        bounds.push((0, 0));
    }
    let n_blocks = bounds.len();
    let mut header = Vec::with_capacity(8 + n_blocks * 16);
    header.extend_from_slice(&TEXT_RECORD_V2_MAGIC.to_le_bytes());
    // 高 4 位记录块布隆格式版本，低 28 位是块数。早期迁移的 v2 段高 4 位为 0，
    // 靠它识别出来重写，不必重新扫 bloom 长度猜。
    let n_blocks_code = (TEXT_BLOOM_FORMAT_VERSION << 28)
        | (n_blocks as u32 & TEXT_RECORD_BLOCK_COUNT_MASK);
    header.extend_from_slice(&n_blocks_code.to_le_bytes());
    let mut payload: Vec<u8> = Vec::with_capacity(raw.len() / 2 + 1024);
    TEXT_COMPRESSOR.with(|cell| {
        let mut guard = cell.borrow_mut();
        let (compressor, scratch) = &mut *guard;
        for &(start, end) in &bounds {
            let block = &raw[start..end];
            let need = block.len() + block.len() / 8 + 1024;
            scratch.clear();
            if scratch.capacity() < need {
                scratch.reserve(need);
            }
            let z_len = compressor
                .compress_to_buffer(block, scratch)
                .map_err(|e| Error::Index(format!("light: 文本压缩失败: {e}")))?;
            // 布隆按该块实际 gram 数定容（2 bit/gram），小文档不建。
            let mut bloom: Vec<u8> = Vec::new();
            if raw.len() >= TEXT_BLOOM_MIN_DOC {
                let mut win_end = (end + TEXT_BLOCK_EXT).min(raw.len());
                while win_end < raw.len() && !text.is_char_boundary(win_end) {
                    win_end += 1;
                }
                let grams = analyze_grams_inner(&text[start..win_end], true, true, false);
                let bytes = ((grams.len() * TEXT_BLOOM_BITS_PER_GRAM + 7) / 8).max(8);
                bloom = vec![0u8; bytes];
                for g in grams {
                    bloom_insert(&mut bloom, g);
                }
            }
            header.extend_from_slice(&(z_len as u32).to_le_bytes());
            header.extend_from_slice(&(block.len() as u32).to_le_bytes());
            header.extend_from_slice(&crc32fast::hash(block).to_le_bytes());
            header.extend_from_slice(&(bloom.len() as u32).to_le_bytes());
            header.extend_from_slice(&bloom);
            payload.extend_from_slice(&scratch[..z_len]);
        }
        Ok::<(), Error>(())
    })?;
    header.extend_from_slice(&payload);
    Ok(header)
}

#[derive(Clone, Copy)]
struct BlockEntry {
    comp_len: usize,
    raw_len: usize,
    crc: u32,
    bloom_off: usize,
    bloom_len: usize,
    payload_off: usize,
}

/// v2 文本记录读视图（零拷贝）。
struct TextRecordV2<'a> {
    entries: Vec<BlockEntry>,
    record: &'a [u8],
    dense_bloom: bool,
}

impl<'a> TextRecordV2<'a> {
    fn parse(record: &'a [u8]) -> Option<TextRecordV2<'a>> {
        if record.len() < 8 {
            return None;
        }
        if u32::from_le_bytes(record[..4].try_into().ok()?) != TEXT_RECORD_V2_MAGIC {
            return None;
        }
        let raw_n_blocks = u32::from_le_bytes(record[4..8].try_into().ok()?);
        let dense_bloom = (raw_n_blocks >> 28) == TEXT_BLOOM_FORMAT_VERSION;
        let n_blocks = (raw_n_blocks & TEXT_RECORD_BLOCK_COUNT_MASK) as usize;
        if n_blocks == 0 || n_blocks > 1 << 20 {
            return None;
        }
        let mut cursor = 8usize;
        let mut payload_off = 0usize;
        let mut entries = Vec::with_capacity(n_blocks);
        for _ in 0..n_blocks {
            if cursor + 16 > record.len() {
                return None;
            }
            let u32_at = |off: usize| u32::from_le_bytes(record[off..off + 4].try_into().unwrap());
            let comp_len = u32_at(cursor) as usize;
            let raw_len = u32_at(cursor + 4) as usize;
            let crc = u32_at(cursor + 8);
            let bloom_len = u32_at(cursor + 12) as usize;
            let bloom_off = cursor + 16;
            if bloom_off + bloom_len > record.len() {
                return None;
            }
            entries.push(BlockEntry {
                comp_len,
                raw_len,
                crc,
                bloom_off,
                bloom_len,
                payload_off,
            });
            payload_off += comp_len;
            cursor = bloom_off + bloom_len;
        }
        if cursor + payload_off > record.len() {
            return None;
        }
        // payload 紧跟在所有块头之后
        for e in entries.iter_mut() {
            e.payload_off += cursor;
        }
        Some(TextRecordV2 {
            entries,
            record,
            dense_bloom,
        })
    }

    fn n_blocks(&self) -> usize {
        self.entries.len()
    }

    fn bloom(&self, block: usize) -> &[u8] {
        let e = self.entries[block];
        &self.record[e.bloom_off..e.bloom_off + e.bloom_len]
    }

    fn block_bytes(&self, block: usize) -> Result<Vec<u8>> {
        let e = self.entries[block];
        let end = e.payload_off + e.comp_len;
        if end > self.record.len() {
            return Err(Error::Index("light: 文本块区间非法".into()));
        }
        let mut raw = vec![0u8; e.raw_len];
        let written = TEXT_DECOMPRESSOR.with(|cell| {
            let mut d = cell.borrow_mut();
            d.decompress_to_buffer(&self.record[e.payload_off..end], &mut raw[..])
                .map_err(|e| Error::Index(format!("light: 文本块解压失败: {e}")))
        })?;
        if written != e.raw_len {
            return Err(Error::Index("light: 文本块长度不符".into()));
        }
        if crc32fast::hash(&raw) != e.crc {
            return Err(Error::Index("light: 文本块 CRC 校验失败".into()));
        }
        Ok(raw)
    }
}

fn decode_text_record(record: &[u8]) -> Result<String> {
    if let Some(v2) = TextRecordV2::parse(record) {
        let mut out: Vec<u8> = Vec::new();
        for i in 0..v2.n_blocks() {
            out.extend_from_slice(&v2.block_bytes(i)?);
        }
        return String::from_utf8(out)
            .map_err(|e| Error::Index(format!("light: 文本不是 UTF-8: {e}")));
    }
    if record.len() < 8 {
        return Err(Error::Index("light: 文本记录过短".into()));
    }
    let raw_len = u32::from_le_bytes(record[..4].try_into().unwrap()) as usize;
    let crc = u32::from_le_bytes(record[4..8].try_into().unwrap());
    if raw_len > MAX_TEXT_RECORD_BYTES {
        return Err(Error::Index(format!("light: 文本记录超限 {raw_len}")));
    }
    let raw = zstd::stream::decode_all(&record[8..])
        .map_err(|e| Error::Index(format!("light: 文本解压失败: {e}")))?;
    if raw.len() != raw_len {
        return Err(Error::Index(format!(
            "light: 文本长度不符 expected={raw_len} actual={}",
            raw.len()
        )));
    }
    if crc32fast::hash(&raw) != crc {
        return Err(Error::Index("light: 文本 CRC 校验失败".into()));
    }
    String::from_utf8(raw).map_err(|e| Error::Index(format!("light: 文本不是 UTF-8: {e}")))
}

const TAG_CJK: u64 = 1 << 62;
const TAG_CJK_PAIR: u64 = 2 << 62;
const TAG_ASCII: u64 = 3 << 62;
/// 1–2 字节 ASCII 整词（短查询兜底；与 3-gram 分开，避免短词退化成全库扫描）。
const TAG_ASCII_SHORT: u64 = 4 << 62;
/// 1–2 字节 ASCII 前缀（拼音辅库前缀查询用；主库短查询不走这里）。
const TAG_ASCII_PREFIX: u64 = 5 << 62;
/// CJK 相邻三字（只进块级布隆，不进倒排，用于压掉「字对分散同块」的假阳性）。
const TAG_CJK_TRI: u64 = 6 << 62;
/// ≥3 字节 ASCII 字母数字**整词**的 62 位哈希（整词 token 倒排）。
///
/// 为什么单独要有它：ASCII 3-gram 在拼音文本这种小字母表语料里严重饱和——64KB 块
/// 里几乎所有三元组都出现过，块布隆与 posting 都筛不掉巨文档（实测 `content:machuntian`
/// 候选 2629 篇里 565 篇 >1MB 巨文档，校验要解压 685MB，热缓存也要 137ms）。
/// 整词倒排让「音节/连写 token 是否存在」直接由 posting 精确回答：查询即求交，零校验。
/// 1–2 字节的短词沿用已有的 `TAG_ASCII_SHORT`（`ascii_token_key` 统一两条路）。
pub const TAG_ASCII_WORD: u64 = 7 << 62;
const CP_BITS: u32 = 21;
const CP_MASK: u64 = (1 << CP_BITS) - 1;

/// 短 ASCII 前缀 token：拼音辅库对 `ma`/`mct` 这类查询做词前缀匹配。
pub fn ascii_prefix_token(word: &str) -> Option<u64> {
    let bytes = word.as_bytes();
    if bytes.is_empty() || bytes.len() > 2 || !bytes.iter().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    // 逐字节左移拼入低 16 位（1 字节: b0；2 字节: b0<<8 | b1）。
    let mut raw = 0u64;
    for b in bytes {
        raw = (raw << 8) | *b as u64;
    }
    Some(TAG_ASCII_PREFIX | ((bytes.len() as u64) << 16) | raw)
}

fn ascii_short_token(bytes: &[u8]) -> u64 {
    let mut raw = 0u64;
    for b in bytes {
        raw = (raw << 8) | *b as u64;
    }
    TAG_ASCII_SHORT | ((bytes.len() as u64) << 16) | raw
}

fn ascii_raw_token(tag: u64, bytes: &[u8]) -> u64 {
    let mut raw = 0u64;
    for b in bytes {
        raw = (raw << 8) | *b as u64;
    }
    tag | ((bytes.len() as u64) << 16) | raw
}

const WORD_FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const WORD_FNV_PRIME: u64 = 0x100_0000_01b3;

#[inline]
fn word_hash_step(h: u64, b: u8) -> u64 {
    (h ^ (b.to_ascii_lowercase() as u64)).wrapping_mul(WORD_FNV_PRIME)
}

/// FNV 之后的 splitmix64 终混：让截断到 62 位的键分布更匀（词表 700 万级也不撞）。
#[inline]
fn word_hash_finish(mut h: u64) -> u64 {
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^= h >> 33;
    h & ((1u64 << 62) - 1)
}

/// ≥3 字节 ASCII 字母数字**整词**的倒排键（`machuntian` / `chun` / `mct`）。
///
/// 建库（`analyze_grams_inner` 的 `include_short_tokens` 分支）与查询必须共用这一条
/// 哈希口径：一旦漂移，整词 posting 永远查不到（且不会报错，只会静默零命中）。
pub fn ascii_word_token(word: &str) -> Option<u64> {
    let bytes = word.as_bytes();
    if bytes.len() < 3 || bytes.len() > 64 || !bytes.iter().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let mut h = WORD_FNV_OFFSET;
    for &b in bytes {
        h = word_hash_step(h, b);
    }
    Some(TAG_ASCII_WORD | word_hash_finish(h))
}

/// 整词倒排键统一入口：1–2 字节短词沿用 `TAG_ASCII_SHORT`（既有短词 token），
/// ≥3 字节走 `TAG_ASCII_WORD`。非 ASCII 字母数字或超长（>64）返回 None。
pub fn ascii_token_key(word: &str) -> Option<u64> {
    let bytes = word.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || !bytes.iter().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    if bytes.len() < 3 {
        let lower: Vec<u8> = bytes.iter().map(|b| b.to_ascii_lowercase()).collect();
        return Some(ascii_short_token(&lower));
    }
    ascii_word_token(word)
}

fn ascii_prefix_tokens(out: &mut Vec<u64>, bytes: &[u8]) {
    // 仅对字母数字片段生成前缀 token；标点/空格不进入短查询 token（与旧分词器
    // 丢弃标点的行为对齐），它们只在长度 >=3 时参与 3-gram。
    let alnum = |b: &u8| (*b as char).is_ascii_alphanumeric();
    if bytes.is_empty() || !alnum(&bytes[0]) {
        return;
    }
    out.push(ascii_raw_token(TAG_ASCII_PREFIX, &bytes[..1]));
    if bytes.len() >= 2 && alnum(&bytes[1]) {
        out.push(ascii_raw_token(TAG_ASCII_PREFIX, &bytes[..2]));
    }
}

/// 拼音辅库前缀查询 gram：>=3 字节走 3-gram（会命中包含该前缀的词），
/// 1–2 字节走专用前缀 token。
pub fn prefix_query_grams(word: &str) -> Vec<u64> {
    let lower = word.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    if bytes.len() < 3 {
        return ascii_prefix_token(&lower).into_iter().collect();
    }
    analyze_query_grams(&lower)
}

/// 内容指纹（SHA-256 前 12 字节 = 96 bit）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentPrint([u8; 12]);

impl ContentPrint {
    pub fn of_text(text: &str) -> Self {
        let digest = Sha256::digest(text.as_bytes());
        let mut bytes = [0u8; 12];
        bytes.copy_from_slice(&digest[..12]);
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 12] {
        &self.0
    }
}

fn is_cjk(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x1100..=0x11FF
            | 0x3040..=0x31FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7AF
            | 0xD7B0..=0xD7FF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2FA1F
    )
}

fn flush_ascii(buf: &mut Vec<u8>, out: &mut Vec<u64>, include_short_tokens: bool, words: bool) {
    if buf.is_empty() {
        return;
    }
    if include_short_tokens {
        // 建库侧：按字母数字单词补短词/前缀 token（空白与标点把单词切开；
        // 它们本身只在长度 >=3 时参与 3-gram）。
        let mut i = 0usize;
        while i < buf.len() {
            if !(buf[i] as char).is_ascii_alphanumeric() {
                i += 1;
                continue;
            }
            let start = i;
            while i < buf.len() && (buf[i] as char).is_ascii_alphanumeric() {
                i += 1;
            }
            let word = &buf[start..i];
            ascii_prefix_tokens(out, word);
            if word.len() < 3 {
                out.push(ascii_short_token(word));
            } else if words {
                if let Ok(w) = std::str::from_utf8(word) {
                    if let Some(tok) = ascii_word_token(w) {
                        out.push(tok);
                    }
                }
            }
        }
    }
    if buf.len() >= 3 {
        for w in buf.windows(3) {
            let key = ((w[0] as u64) << 16) | ((w[1] as u64) << 8) | (w[2] as u64);
            out.push(TAG_ASCII | key);
        }
    }
    buf.clear();
}

/// 流式 gram 提取：ASCII 语料（代码/日志）按字节单趟滚动生成 3-gram，不再先攒一份
/// 规范化 ASCII 缓冲再二次扫描；短词/前缀 token 在扫描时顺带产生，输出集合与旧实现一致。
/// `words=true` 时额外给 ≥3 字节的 ASCII 整词写 `TAG_ASCII_WORD`（拼音辅库专用）。
fn analyze_grams_inner(
    text: &str,
    include_short_tokens: bool,
    include_cjk_tri: bool,
    words: bool,
) -> Vec<u64> {
    let mut out = Vec::with_capacity(text.len() / 2 + 8);
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut window = [0u8; 3];
    let mut wlen = 0usize;
    let mut last_norm: Option<u8> = None;
    let mut prev_cjk: Option<u64> = None;
    let mut prev2_cjk: Option<u64> = None;
    let mut word = [0u8; 2];
    let mut word_len = 0usize;
    let mut word_hash = WORD_FNV_OFFSET;

    #[inline]
    fn flush_word(
        out: &mut Vec<u64>,
        word: &[u8; 2],
        word_len: usize,
        word_hash: u64,
        words: bool,
    ) {
        if word_len > 0 && word_len < 3 {
            out.push(ascii_short_token(&word[..word_len]));
        } else if words && word_len >= 3 {
            // 整词 token（与 `ascii_word_token` 同一 FNV 口径 + 同一后缀）。
            out.push(TAG_ASCII_WORD | word_hash_finish(word_hash));
        }
    }

    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            i += 1;
            prev_cjk = None;
            prev2_cjk = None;
            let nb = if b.is_ascii_whitespace() {
                b' '
            } else {
                b.to_ascii_lowercase()
            };
            // 任意连续空白折叠成一个空格；空格本身参与 3-gram。
            if nb == b' ' && last_norm == Some(b' ') {
                continue;
            }
            last_norm = Some(nb);
            if wlen < 3 {
                window[wlen] = nb;
                wlen += 1;
            } else {
                window[0] = window[1];
                window[1] = window[2];
                window[2] = nb;
            }
            if wlen == 3 {
                out.push(
                    TAG_ASCII
                        | ((window[0] as u64) << 16)
                        | ((window[1] as u64) << 8)
                        | (window[2] as u64),
                );
            }
            if include_short_tokens {
                if nb.is_ascii_alphanumeric() {
                    if word_len == 0 {
                        word[0] = nb;
                        out.push(ascii_raw_token(TAG_ASCII_PREFIX, &word[..1]));
                        word_hash = WORD_FNV_OFFSET;
                    } else if word_len == 1 {
                        word[1] = nb;
                        out.push(ascii_raw_token(TAG_ASCII_PREFIX, &word[..2]));
                    }
                    word_hash = word_hash_step(word_hash, nb);
                    word_len += 1;
                } else if word_len > 0 {
                    flush_word(&mut out, &word, word_len, word_hash, words);
                    word_len = 0;
                    word_hash = WORD_FNV_OFFSET;
                }
            }
        } else {
            let ch = text[i..].chars().next().expect("utf8 boundary");
            i += ch.len_utf8();
            // 非 ASCII（CJK 或重音/西里尔等）都是 ASCII 段边界。
            wlen = 0;
            last_norm = None;
            if include_short_tokens && word_len > 0 {
                flush_word(&mut out, &word, word_len, word_hash, words);
                word_len = 0;
                word_hash = WORD_FNV_OFFSET;
            }
            if is_cjk(ch) {
                let cp = ch as u64;
                out.push(TAG_CJK | cp);
                if let Some(prev) = prev_cjk {
                    out.push(TAG_CJK_PAIR | (prev << CP_BITS) | cp);
                    if include_cjk_tri {
                        if let Some(p2) = prev2_cjk {
                            let mut h = p2.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                            h ^= prev.wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
                            h ^= cp;
                            h = (h ^ (h >> 31)).wrapping_mul(0x94D0_49BB_1331_11EB);
                            h ^= h >> 29;
                            out.push(TAG_CJK_TRI | (h & ((1u64 << 44) - 1)));
                        }
                    }
                }
                prev2_cjk = prev_cjk;
                prev_cjk = Some(cp);
            } else {
                prev_cjk = None;
                prev2_cjk = None;
            }
        }
    }
    if include_short_tokens && word_len > 0 {
        flush_word(&mut out, &word, word_len, word_hash, words);
    }

    out.sort_unstable();
    out.dedup();
    out
}

/// 旧实现仅保留作等价性测试参考。
#[cfg(test)]
fn analyze_grams_reference(text: &str, include_short_tokens: bool, words: bool) -> Vec<u64> {
    let mut out = Vec::new();
    let mut ascii = Vec::new();
    let mut prev_cjk: Option<u64> = None;
    for ch in text.chars() {
        if is_cjk(ch) {
            flush_ascii(&mut ascii, &mut out, include_short_tokens, words);
            let cp = ch as u64;
            out.push(TAG_CJK | cp);
            if let Some(prev) = prev_cjk {
                out.push(TAG_CJK_PAIR | (prev << CP_BITS) | cp);
            }
            prev_cjk = Some(cp);
        } else if ch.is_ascii() {
            prev_cjk = None;
            let byte = if ch.is_ascii_whitespace() {
                b' '
            } else if ch.is_ascii_uppercase() {
                ch as u8 + 32
            } else {
                ch as u8
            };
            if byte == b' ' {
                if ascii.last().copied() != Some(b' ') {
                    ascii.push(b' ');
                }
            } else {
                ascii.push(byte);
            }
        } else {
            flush_ascii(&mut ascii, &mut out, include_short_tokens, words);
            prev_cjk = None;
        }
    }
    flush_ascii(&mut ascii, &mut out, include_short_tokens, words);
    out.sort_unstable();
    out.dedup();
    out
}

/// 建库侧 gram：CJK 单字/相邻字对、ASCII 3-gram + 短词/前缀 token。
pub fn analyze_grams(text: &str) -> Vec<u64> {
    analyze_grams_inner(text, true, false, false)
}

/// 建库侧 gram（拼音辅库专用）：在 `analyze_grams` 基础上再加 ASCII **整词** 倒排键
/// （`TAG_ASCII_WORD`）。拼音辅库正文是空格分隔的音节/连写 token（`ma chun tian
/// machun chuntian machuntian`），查询只需整词求交；`search_pinyin` 的多音节/单音节
/// 全拼走这条倒排，不再靠 3-gram 候选 + 逐篇解压校验（见 `TAG_ASCII_WORD` 注释）。
pub fn analyze_grams_aux(text: &str) -> Vec<u64> {
    analyze_grams_inner(text, true, false, true)
}

/// 块级布隆判定用 gram（查询侧）：在字/字对之上再加 CJK 三字 shingle。
///
/// 只用于块布隆剪枝、不进倒排：4 字词「税务管理」在块内若只出现分散的
/// 「税务」「管理」「务管」，旧的字/字对布隆会让该块通过（实测巨文档里
/// 13% 块通过 → 单次查询解压 2235 个块），加上「税务管」「务管理」两个三字
/// shingle 后只有真正连续出现才可能通过。
pub fn analyze_block_bloom_grams(text: &str) -> Vec<u64> {
    analyze_grams_inner(text, false, true, false)
}

/// 查询侧 gram：整串只有 1–2 字节 ASCII 单词时走短词 token（Tantivy 整词语义），
/// 其余情况只用 CJK 单字/字对与 ASCII 3-gram（保留「lo wo」命中「hello world」
/// 这类旧原型短语/子串语义）。前缀 token 只服务拼音辅库的 `prefix_query_grams`。
pub fn analyze_query_grams(text: &str) -> Vec<u64> {
    let trimmed = text.trim();
    if trimmed.len() <= 2
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric())
        && !trimmed.is_empty()
    {
        let lower = trimmed.to_ascii_lowercase();
        return vec![ascii_short_token(lower.as_bytes())];
    }
    analyze_grams_inner(text, false, false, false)
}

fn read_u32(bytes: &[u8], off: usize) -> Result<u32> {
    let raw = bytes
        .get(off..off + 4)
        .ok_or_else(|| Error::Index("light: u32 out of bounds".into()))?;
    Ok(u32::from_le_bytes(raw.try_into().unwrap()))
}

fn read_u64(bytes: &[u8], off: usize) -> Result<u64> {
    let raw = bytes
        .get(off..off + 8)
        .ok_or_else(|| Error::Index("light: u64 out of bounds".into()))?;
    Ok(u64::from_le_bytes(raw.try_into().unwrap()))
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

#[inline]
fn encode_varint_u32(mut value: u32, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// 解码一个 gram 的 delta-varint posting 列表：首项存 print_id 绝对值，后续存
/// `value - prev - 1`（严格递增列表的 delta 至少为 1，减 1 后连续文档差分可压成 1 字节）。
struct PostingDecoder<'a> {
    bytes: &'a [u8],
    pos: usize,
    prev: u32,
    first: bool,
}

impl<'a> PostingDecoder<'a> {
    #[inline]
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            prev: 0,
            first: true,
        }
    }

    #[inline]
    fn next_value(&mut self) -> Result<Option<u32>> {
        if self.pos >= self.bytes.len() {
            return Ok(None);
        }
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let b = *self
                .bytes
                .get(self.pos)
                .ok_or_else(|| Error::Index("light: posting varint 不完整".into()))?;
            self.pos += 1;
            value |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift >= 35 {
                return Err(Error::Index("light: posting varint 过长".into()));
            }
        }
        if value > u32::MAX as u64 {
            return Err(Error::Index("light: posting 值超限".into()));
        }
        let v = if self.first {
            self.first = false;
            value as u32
        } else {
            self.prev
                .checked_add(value as u32)
                .and_then(|x| x.checked_add(1))
                .ok_or_else(|| Error::Index("light: posting delta 溢出".into()))?
        };
        self.prev = v;
        Ok(Some(v))
    }
}

#[inline]
fn write_u32_slice_le<W: Write + ?Sized>(out: &mut W, values: &[u32]) -> std::io::Result<()> {
    #[cfg(target_endian = "little")]
    {
        // u32 切片只读、无 padding；小端平台内存布局与段格式一致，直接一次写出。
        let bytes = unsafe {
            std::slice::from_raw_parts(values.as_ptr() as *const u8, std::mem::size_of_val(values))
        };
        out.write_all(bytes)
    }
    #[cfg(not(target_endian = "little"))]
    {
        let mut buf = Vec::with_capacity(values.len() * 4);
        for value in values {
            buf.extend_from_slice(&value.to_le_bytes());
        }
        out.write_all(&buf)
    }
}

#[inline]
fn write_u64_slice_le<W: Write + ?Sized>(out: &mut W, values: &[u64]) -> std::io::Result<()> {
    #[cfg(target_endian = "little")]
    {
        let bytes = unsafe {
            std::slice::from_raw_parts(values.as_ptr() as *const u8, std::mem::size_of_val(values))
        };
        out.write_all(bytes)
    }
    #[cfg(not(target_endian = "little"))]
    {
        let mut buf = Vec::with_capacity(values.len() * 8);
        for value in values {
            buf.extend_from_slice(&value.to_le_bytes());
        }
        out.write_all(&buf)
    }
}

/// 构建期 HashMap 用的是整数键（gram / 96-bit 指纹），SipHash 在这里纯属开销；
/// 用轻量 Fx 风格 hash（不用于持久化哈希或安全边界）。
#[derive(Default, Clone, Copy)]
struct FastHasher(u64);

impl FastHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x517cc1b727220a95);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.add(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rem.len()].copy_from_slice(rem);
            self.add(u64::from_le_bytes(buf));
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
}

type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;

/// 构建期 postings 按 gram 哈希分 16 个分片：局部构建与并行合并都按分片并行，
/// 避免 8 路局部倒排合并回主线程时成为单线程瓶颈。
const POSTING_SHARDS: usize = 16;

struct PostingShards(Vec<FastMap<u64, Vec<u32>>>);

impl Default for PostingShards {
    fn default() -> Self {
        Self((0..POSTING_SHARDS).map(|_| FastMap::default()).collect())
    }
}

impl PostingShards {
    #[inline]
    fn shard_for(gram: u64) -> usize {
        // 混合高位 tag 与低位编码后再取模，确保 CJK/ASCII 各类 gram 均匀分布。
        ((gram.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 60) as usize) & (POSTING_SHARDS - 1)
    }

    #[inline]
    fn list_for(&mut self, gram: u64) -> &mut Vec<u32> {
        self.0[Self::shard_for(gram)].entry(gram).or_default()
    }

    fn len(&self) -> usize {
        self.0.iter().map(|shard| shard.len()).sum()
    }

    fn into_shards(self) -> Vec<FastMap<u64, Vec<u32>>> {
        self.0
    }
}

/// 构建一个不可变轻量段。
#[derive(Default)]
pub struct LightIndexBuilder {
    prints: Vec<ContentPrint>,
    print_ids: FastMap<ContentPrint, u32>,
    doc_keys: Vec<u64>,
    doc_prints: Vec<u32>,
    postings: PostingShards,
    /// 每个唯一 print 一份压缩文本记录（raw_len + crc32 + zstd）。
    print_texts: Vec<Vec<u8>>,
    /// 是否为 ASCII 整词写 `TAG_ASCII_WORD` 倒排键（见该常量注释）。
    ///
    /// 只有拼音辅库需要（正文是空格分隔的音节/连写 token，查询全是整词求交）；
    /// 主内容库不开——它多 30GB 源码/日志正文，整词倒排会白涨 1–2GB 而查询用不上。
    word_tokens: bool,
}

impl LightIndexBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// 构建带整词倒排的段（拼音辅库专用，见 `word_tokens` 字段）。
    pub fn new_with_word_tokens() -> Self {
        Self {
            word_tokens: true,
            ..Self::default()
        }
    }

    pub fn doc_count(&self) -> u32 {
        self.doc_keys.len() as u32
    }

    pub fn print_count(&self) -> u32 {
        self.prints.len() as u32
    }

    /// 加入一篇文档；返回该文档映射到的 print id。相同 96-bit 内容指纹共享同一 print 与文本。
    pub fn add_document(&mut self, doc_key: u64, text: &str) -> Result<u32> {
        let print = ContentPrint::of_text(text);
        let (print_id, is_new) = match self.print_ids.get(&print).copied() {
            Some(id) => (id, false),
            None => {
                let id = self.prints.len() as u32;
                self.prints.push(print);
                self.print_ids.insert(print, id);
                self.print_texts.push(encode_text_record(text)?);
                (id, true)
            }
        };

        self.doc_keys.push(doc_key);
        self.doc_prints.push(print_id);

        if is_new {
            let words = self.word_tokens;
            for gram in if words {
                analyze_grams_aux(text)
            } else {
                analyze_grams(text)
            } {
                let list = self.postings.list_for(gram);
                // 同一 print 的 doc 可能重复出现；倒排只记录 print 一次。
                if list.last().copied() != Some(print_id) {
                    list.push(print_id);
                }
            }
        }
        Ok(print_id)
    }

    /// 并行构建一个段（P2 性能关键路径）。
    ///
    /// 真实代码/文档语料里每篇文本的指纹、zstd 压缩和 gram 生成占据 segment build
    /// 的绝大部分 CPU；这里按输入顺序切连续分片并行构建局部倒排，再按分片顺序
    /// 原样合并（print id 按首次出现顺序分配，doc_keys 保持输入顺序），结果与串行
    /// `add_document` 完全一致（单测按输出字节比对）。倒排表在 `finish` 写出前
    /// 统一排序去重，保证二分查询对 posting 单调性的要求。
    pub fn build_parallel(docs: &[(u64, &str)]) -> Result<Self> {
        Self::build_parallel_with(docs, false)
    }

    /// 同 `build_parallel`，`word_tokens=true` 时给每个 print 额外写整词倒排
    /// （拼音辅库专用，见 `analyze_grams_aux`）。
    pub fn build_parallel_with(docs: &[(u64, &str)], word_tokens: bool) -> Result<Self> {
        let new_builder = || {
            if word_tokens {
                Self::new_with_word_tokens()
            } else {
                Self::new()
            }
        };
        // 16 路局部构建 + 16 个 postings 分片并行归并：相比 8 路，局部构建再降约
        // 1/4，同时保留 4 个逻辑核给服务/抽取 IO；20 路收益很小（4.64s vs 4.73s）且
        // 更容易和前台/抽取线程抢 CPU，默认封顶 16。
        let workers = rayon::current_num_threads().clamp(1, 16);
        if docs.len() < 256 || workers <= 1 {
            let mut b = new_builder();
            for &(key, text) in docs {
                b.add_document(key, text)?;
            }
            return Ok(b);
        }
        let chunk = docs.len().div_ceil(workers);
        let locals: Vec<Result<Self>> = docs
            .par_chunks(chunk)
            .map(|part| {
                let mut b = new_builder();
                for &(key, text) in part {
                    b.add_document(key, text)?;
                }
                Ok(b)
            })
            .collect();
        // 先按局部顺序合并 print/文本映射（保证全局 print id 与串行完全一致），
        // 再把各局部 postings 按分片并行合并；输出在 finish 还会按 gram 排序编码。
        let mut out = new_builder();
        let mut remaps: Vec<Vec<u32>> = Vec::with_capacity(locals.len());
        let mut shards_to_merge: Vec<Vec<(usize, FastMap<u64, Vec<u32>>)>> = (0..POSTING_SHARDS)
            .map(|_| Vec::with_capacity(locals.len()))
            .collect();
        for (local_idx, local) in locals.into_iter().enumerate() {
            let local = local?;
            let LightIndexBuilder {
                prints,
                doc_keys,
                doc_prints,
                postings,
                print_texts,
                ..
            } = local;
            let mut text_iter = print_texts.into_iter();
            let mut remap = Vec::with_capacity(prints.len());
            for print in prints {
                let blob = text_iter.next();
                if let Some(&gid) = out.print_ids.get(&print) {
                    remap.push(gid);
                } else {
                    let gid = out.prints.len() as u32;
                    out.prints.push(print);
                    out.print_ids.insert(print, gid);
                    if let Some(b) = blob {
                        out.print_texts.push(b);
                    }
                    remap.push(gid);
                }
            }
            out.doc_keys.extend(doc_keys);
            out.doc_prints
                .extend(doc_prints.into_iter().map(|p| remap[p as usize]));
            remaps.push(remap);
            for (shard_idx, shard_map) in postings.into_shards().into_iter().enumerate() {
                if !shard_map.is_empty() {
                    shards_to_merge[shard_idx].push((local_idx, shard_map));
                }
            }
        }
        let merged_shards: Vec<FastMap<u64, Vec<u32>>> = shards_to_merge
            .into_par_iter()
            .map(|inputs| {
                let mut merged: FastMap<u64, Vec<u32>> = FastMap::default();
                for (local_idx, map) in inputs {
                    let remap = &remaps[local_idx];
                    for (gram, list) in map {
                        let dst = merged.entry(gram).or_default();
                        for p in list {
                            let gid = remap[p as usize];
                            if dst.last().copied() != Some(gid) {
                                dst.push(gid);
                            }
                        }
                    }
                }
                merged
            })
            .collect();
        out.postings = PostingShards(merged_shards);
        Ok(out)
    }

    pub fn finish(self, path: &Path) -> Result<()> {
        let print_count = self.prints.len() as u32;
        let doc_count = self.doc_keys.len() as u32;
        let gram_count = self.postings.len() as u32;
        let mut posting_pairs: Vec<(u64, Vec<u32>)> = Vec::with_capacity(gram_count as usize);
        for shard in self.postings.into_shards() {
            posting_pairs.extend(shard);
        }

        // 两趟 CSR 构造 print -> doc_ids，避免为每个 print 建一个 Vec（5 万篇段上
        // 会多出数万次小分配）。
        let mut print_counts = vec![0u32; self.prints.len()];
        for &print_id in &self.doc_prints {
            print_counts[print_id as usize] += 1;
        }
        let mut print_offsets = Vec::with_capacity(self.prints.len() + 1);
        let mut running = 0u64;
        print_offsets.push(0u64);
        let mut print_cursors = Vec::with_capacity(self.prints.len());
        for c in &print_counts {
            print_cursors.push(running as usize);
            running += *c as u64;
            print_offsets.push(running);
        }
        let mut print_docs = vec![0u32; self.doc_prints.len()];
        for (doc_id, &print_id) in self.doc_prints.iter().enumerate() {
            let slot = &mut print_cursors[print_id as usize];
            print_docs[*slot] = doc_id as u32;
            *slot += 1;
        }

        // HashMap 迭代无序：写出前按 gram 排序；并行合并可能让局部 posting
        // 段之间的 print id 不单调，出现逆序时再排序去重（串行/无跨分片重复的
        // 并行段已经单调，可跳过排序，查询仍依赖单调性）。
        posting_pairs.sort_unstable_by_key(|(gram, _)| *gram);
        // 先把每条 posting 列表整理成严格递增（并行合并可能让局部段之间出现逆序）；
        // 再按 gram 分片并行编码成 delta-varint，保持输出字节顺序与串行一致。
        posting_pairs.par_iter_mut().for_each(|(_, list)| {
            let monotonic = list.windows(2).all(|w| w[0] < w[1]);
            if !monotonic {
                list.sort_unstable();
                list.dedup();
            }
            debug_assert!(list.windows(2).all(|w| w[0] < w[1]));
        });
        let encode_workers = rayon::current_num_threads().clamp(1, 8);
        let encode_chunk = posting_pairs.len().div_ceil(encode_workers).max(1);
        let encoded_chunks: Vec<(Vec<u64>, Vec<u64>, Vec<u8>, u64)> = posting_pairs
            .par_chunks(encode_chunk)
            .map(|chunk| {
                let mut keys = Vec::with_capacity(chunk.len());
                let mut offsets = Vec::with_capacity(chunk.len() + 1);
                offsets.push(0u64);
                let mut entries = 0u64;
                let mut bytes = Vec::new();
                for (gram, list) in chunk {
                    keys.push(*gram);
                    let mut prev = 0u32;
                    for (i, &value) in list.iter().enumerate() {
                        let delta = if i == 0 { value } else { value - prev - 1 };
                        encode_varint_u32(delta, &mut bytes);
                        prev = value;
                    }
                    entries += list.len() as u64;
                    offsets.push(bytes.len() as u64);
                }
                (keys, offsets, bytes, entries)
            })
            .collect();
        let mut gram_keys = Vec::with_capacity(posting_pairs.len());
        let mut gram_offsets = Vec::with_capacity(posting_pairs.len() + 1);
        gram_offsets.push(0u64);
        let mut postings_count = 0u64;
        let mut postings_bytes = 0u64;
        for (keys, offsets, bytes, entries) in &encoded_chunks {
            let base = postings_bytes;
            gram_keys.extend_from_slice(keys);
            for &offset in &offsets[1..] {
                gram_offsets.push(base + offset);
            }
            postings_bytes += bytes.len() as u64;
            postings_count += *entries;
        }
        drop(posting_pairs);

        let off_doc_keys = HEADER_LEN as u64;
        let off_doc_prints = off_doc_keys + 8 * doc_count as u64;
        let off_prints = off_doc_prints + 4 * doc_count as u64;
        let off_print_offsets = off_prints + 12 * print_count as u64;
        let off_print_docs = off_print_offsets + 8 * (print_count as u64 + 1);
        let off_gram_keys = off_print_docs + 4 * doc_count as u64;
        let off_gram_offsets = off_gram_keys + 8 * gram_count as u64;
        let off_postings = off_gram_offsets + 8 * (gram_count as u64 + 1);
        let off_text_offsets = off_postings + postings_bytes;
        let off_text_data = off_text_offsets + 8 * (print_count as u64 + 1);
        let mut text_offsets = Vec::with_capacity(self.print_texts.len() + 1);
        let mut cursor = off_text_data;
        text_offsets.push(cursor);
        for blob in &self.print_texts {
            cursor += blob.len() as u64;
            text_offsets.push(cursor);
        }
        let total_len = cursor;
        debug_assert_eq!(gram_offsets.len(), gram_keys.len() + 1);
        debug_assert_eq!(gram_offsets.last().copied().unwrap_or(0), postings_bytes);
        debug_assert_eq!(gram_offsets.len(), gram_count as usize + 1);

        let mut header = Vec::with_capacity(HEADER_LEN);
        header.extend_from_slice(MAGIC);
        push_u32(&mut header, VERSION);
        push_u32(&mut header, 0); // flags
        push_u32(&mut header, print_count);
        push_u32(&mut header, doc_count);
        push_u32(&mut header, gram_count);
        push_u32(&mut header, 0); // reserved
        push_u64(&mut header, postings_count);
        push_u64(&mut header, off_doc_keys);
        push_u64(&mut header, off_doc_prints);
        push_u64(&mut header, off_prints);
        push_u64(&mut header, off_print_offsets);
        push_u64(&mut header, off_print_docs);
        push_u64(&mut header, off_gram_keys);
        push_u64(&mut header, off_gram_offsets);
        push_u64(&mut header, off_postings);
        push_u64(&mut header, total_len);
        push_u64(&mut header, off_text_offsets);
        push_u64(&mut header, off_text_data);
        debug_assert_eq!(header.len(), HEADER_LEN);

        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        {
            let file = File::create(&tmp).map_err(|e| Error::Io(tmp.display().to_string(), e))?;
            // 直接流式写段文件：不再额外拼一份整个段大小的 Vec（百万级真实段可达
            // 几十到上百 MB），同时用 1MiB 缓冲承接大量小 print/文本记录。
            let mut writer = std::io::BufWriter::with_capacity(1 << 20, file);
            let io_err = |e: std::io::Error| Error::Io(tmp.display().to_string(), e);
            writer.write_all(&header).map_err(io_err)?;
            write_u64_slice_le(&mut writer, &self.doc_keys).map_err(io_err)?;
            write_u32_slice_le(&mut writer, &self.doc_prints).map_err(io_err)?;
            for print in &self.prints {
                writer.write_all(print.as_bytes()).map_err(io_err)?;
            }
            write_u64_slice_le(&mut writer, &print_offsets).map_err(io_err)?;
            write_u32_slice_le(&mut writer, &print_docs).map_err(io_err)?;
            write_u64_slice_le(&mut writer, &gram_keys).map_err(io_err)?;
            write_u64_slice_le(&mut writer, &gram_offsets).map_err(io_err)?;
            for (_, _, bytes, _) in &encoded_chunks {
                writer.write_all(bytes).map_err(io_err)?;
            }
            write_u64_slice_le(&mut writer, &text_offsets).map_err(io_err)?;
            for blob in &self.print_texts {
                writer.write_all(blob).map_err(io_err)?;
            }
            writer.flush().map_err(io_err)?;
            // 不在每次 commit 做 FlushFileBuffers：rename 已保证读者看到的原子性，
            // 崩溃后未刷盘段只需回退到旧 manifest/重建，避免百万级重建被磁盘
            // fsync 拖到分钟级。收尾（optimize/manifest）负责最终清单落盘。
        }
        fs::rename(&tmp, path).map_err(|e| Error::Io(path.display().to_string(), e))?;
        Ok(())
    }
}

/// 段文件字节承载：默认 mmap；内存模式把整段读入私有内存，避免查询时随机
/// 访问触发 Windows mmap 页错误（工作集锁串行化后冷查询可达秒级）。
enum SegmentBytes {
    Mmap(Mmap),
    Owned(std::sync::Arc<[u8]>),
}

impl std::ops::Deref for SegmentBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            SegmentBytes::Mmap(m) => m,
            SegmentBytes::Owned(v) => v,
        }
    }
}

/// 只读打开的轻量段（mmap 或整段常驻内存）。
pub struct LightIndex {
    mmap: SegmentBytes,
    print_count: u32,
    doc_count: u32,
    gram_count: u32,
    postings_count: u64,
    off_doc_keys: u64,
    off_doc_prints: u64,
    off_prints: u64,
    off_print_offsets: u64,
    off_print_docs: u64,
    off_gram_keys: u64,
    off_gram_offsets: u64,
    off_postings: u64,
    off_text_offsets: u64,
    off_text_data: u64,
}

impl std::fmt::Debug for LightIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LightIndex")
            .field("print_count", &self.print_count)
            .field("doc_count", &self.doc_count)
            .field("gram_count", &self.gram_count)
            .finish()
    }
}

impl LightIndex {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| Error::Io(path.display().to_string(), e))?;
        let len = file
            .metadata()
            .map_err(|e| Error::Io(path.display().to_string(), e))?
            .len();
        if len < HEADER_LEN as u64 {
            return Err(Error::Index("light: 段文件过短".into()));
        }
        let mmap = unsafe { MmapOptions::new().map(&file) }
            .map_err(|e| Error::Io(path.display().to_string(), e))?;
        Self::from_bytes(path, SegmentBytes::Mmap(mmap), len)
    }

    /// 整段读入进程私有内存（绕过 mmap 随机页错误）。
    pub fn open_owned(path: &Path) -> Result<Self> {
        let data = std::fs::read(path).map_err(|e| Error::Io(path.display().to_string(), e))?;
        let len = data.len() as u64;
        if len < HEADER_LEN as u64 {
            return Err(Error::Index("light: 段文件过短".into()));
        }
        Self::from_bytes(path, SegmentBytes::Owned(data.into()), len)
    }

    fn from_bytes(path: &Path, mmap: SegmentBytes, len: u64) -> Result<Self> {
        let bytes: &[u8] = &mmap;
        if &bytes[..8] != MAGIC {
            return Err(Error::Index("light: magic 不匹配".into()));
        }
        let version = read_u32(bytes, 8)?;
        if version != VERSION {
            return Err(Error::Index(format!("light: 不支持的 version {version}")));
        }
        let print_count = read_u32(bytes, 16)?;
        let doc_count = read_u32(bytes, 20)?;
        let gram_count = read_u32(bytes, 24)?;
        let postings_count = read_u64(bytes, 32)?;
        let off_doc_keys = read_u64(bytes, 40)?;
        let off_doc_prints = read_u64(bytes, 48)?;
        let off_prints = read_u64(bytes, 56)?;
        let off_print_offsets = read_u64(bytes, 64)?;
        let off_print_docs = read_u64(bytes, 72)?;
        let off_gram_keys = read_u64(bytes, 80)?;
        let off_gram_offsets = read_u64(bytes, 88)?;
        let off_postings = read_u64(bytes, 96)?;
        let total_len = read_u64(bytes, 104)?;
        let off_text_offsets = read_u64(bytes, 112)?;
        let off_text_data = read_u64(bytes, 120)?;
        if total_len != len {
            return Err(Error::Index(format!(
                "light: 文件长度不匹配 header={total_len} actual={len}"
            )));
        }

        let index = Self {
            mmap,
            print_count,
            doc_count,
            gram_count,
            postings_count,
            off_doc_keys,
            off_doc_prints,
            off_prints,
            off_print_offsets,
            off_print_docs,
            off_gram_keys,
            off_gram_offsets,
            off_postings,
            off_text_offsets,
            off_text_data,
        };
        index.validate_sections()?;
        Ok(index)
    }

    pub fn doc_count(&self) -> u32 {
        self.doc_count
    }

    pub fn print_count(&self) -> u32 {
        self.print_count
    }

    pub fn gram_count(&self) -> u32 {
        self.gram_count
    }

    pub fn postings_count(&self) -> u64 {
        self.postings_count
    }

    fn postings_bytes(&self) -> u64 {
        self.off_text_offsets - self.off_postings
    }

    fn validate_sections(&self) -> Result<()> {
        let gram_offsets_end = self
            .off_gram_offsets
            .checked_add((self.gram_count as u64 + 1).checked_mul(8).ok_or_else(|| Error::Index("light: gram offsets 溢出".into()))?)
            .ok_or_else(|| Error::Index("light: 段偏移溢出".into()))?;
        if gram_offsets_end != self.off_postings {
            return Err(Error::Index("light: gram_offsets 与 postings 区不衔接".into()));
        }
        if self.off_postings > self.off_text_offsets {
            return Err(Error::Index("light: postings 区间非法".into()));
        }
        let text_offsets_end = self
            .off_text_offsets
            .checked_add((self.print_count as u64 + 1).checked_mul(8).ok_or_else(|| Error::Index("light: text offsets 溢出".into()))?)
            .ok_or_else(|| Error::Index("light: 段偏移溢出".into()))?;
        if text_offsets_end != self.off_text_data {
            return Err(Error::Index("light: text_offsets 与文本区不衔接".into()));
        }
        if self.off_text_data > self.mmap.len() as u64 {
            return Err(Error::Index("light: 文本区偏移越界".into()));
        }
        // 首个和最后一个 offset 必须闭合，防止截断/越界段进入查询。
        let print_end = self.u64_at(self.off_print_offsets + 8 * self.print_count as u64)?;
        if print_end != self.doc_count as u64 {
            return Err(Error::Index("light: print_offsets 闭合失败".into()));
        }
        let gram_end = self.u64_at(self.off_gram_offsets + 8 * self.gram_count as u64)?;
        if gram_end != self.postings_bytes() {
            return Err(Error::Index("light: gram_offsets 闭合失败".into()));
        }
        if self.gram_count > 0 && self.u64_at(self.off_gram_offsets)? != 0 {
            return Err(Error::Index("light: gram_offsets 起点不匹配".into()));
        }
        let text_start = self.u64_at(self.off_text_offsets)?;
        if text_start != self.off_text_data {
            return Err(Error::Index("light: text_offsets 起点不匹配".into()));
        }
        let mut prev = text_start;
        for i in 1..=self.print_count as u64 {
            let next = self.u64_at(self.off_text_offsets + 8 * i)?;
            if next < prev || next > self.mmap.len() as u64 {
                return Err(Error::Index("light: text_offsets 越界".into()));
            }
            prev = next;
        }
        if prev != self.mmap.len() as u64 {
            return Err(Error::Index("light: text_offsets 闭合失败".into()));
        }
        Ok(())
    }

    fn bytes_at(&self, off: u64, len: usize) -> Result<&[u8]> {
        let end = off
            .checked_add(len as u64)
            .ok_or_else(|| Error::Index("light: 读取偏移溢出".into()))?;
        if end > self.mmap.len() as u64 {
            return Err(Error::Index("light: 读取越界".into()));
        }
        Ok(&self.mmap[off as usize..end as usize])
    }

    fn u64_at(&self, off: u64) -> Result<u64> {
        let raw = self.bytes_at(off, 8)?;
        Ok(u64::from_le_bytes(raw.try_into().unwrap()))
    }

    fn doc_key(&self, doc_id: u32) -> Result<u64> {
        if doc_id >= self.doc_count {
            return Err(Error::Index("light: doc_id 越界".into()));
        }
        self.u64_at(self.off_doc_keys + 8 * doc_id as u64)
    }

    fn doc_print(&self, doc_id: u32) -> Result<u32> {
        if doc_id >= self.doc_count {
            return Err(Error::Index("light: doc_id 越界".into()));
        }
        let raw = self.bytes_at(self.off_doc_prints + 4 * doc_id as u64, 4)?;
        Ok(u32::from_le_bytes(raw.try_into().unwrap()))
    }

    pub fn print_for_doc(&self, doc_id: u32) -> Result<ContentPrint> {
        let print_id = self.doc_print(doc_id)?;
        if print_id >= self.print_count {
            return Err(Error::Index("light: print_id 越界".into()));
        }
        let raw = self.bytes_at(self.off_prints + 12 * print_id as u64, 12)?;
        let mut out = [0u8; 12];
        out.copy_from_slice(raw);
        Ok(ContentPrint(out))
    }

    /// 压缩文本区的总字节数（用于内存/磁盘占用统计）。
    pub fn compressed_text_bytes(&self) -> u64 {
        self.mmap.len() as u64 - self.off_text_data
    }

    /// 按唯一 print 读取并校验解压文本；相同内容指纹的文档共享这一份文本。
    pub fn text_for_print(&self, print_id: u32) -> Result<String> {
        decode_text_record(self.print_text_record(print_id)?)
    }

    fn print_text_record(&self, print_id: u32) -> Result<&[u8]> {
        if print_id >= self.print_count {
            return Err(Error::Index("light: print_id 越界".into()));
        }
        let start = self.u64_at(self.off_text_offsets + 8 * print_id as u64)?;
        let end = self.u64_at(self.off_text_offsets + 8 * (print_id as u64 + 1))?;
        if start > end || end > self.mmap.len() as u64 {
            return Err(Error::Index("light: 文本区间非法".into()));
        }
        self.bytes_at(start, (end - start) as usize)
    }

    /// 该 print 的文本记录是不是 v2（分块 + 块级布隆）格式。只看魔数，用于判断
    /// 某个段是否还需要一次「旧文本格式重编码」迁移。
    pub fn print_text_has_v2_magic(&self, print_id: u32) -> Result<bool> {
        let record = self.print_text_record(print_id)?;
        Ok(record.len() >= 8
            && u32::from_le_bytes(record[..4].try_into().unwrap()) == TEXT_RECORD_V2_MAGIC)
    }

    /// v2 文本的块数；返回 0 表示旧格式（整篇一块），调用方应回退整篇解压。
    pub fn print_block_count(&self, print_id: u32) -> Result<u32> {
        Ok(TextRecordV2::parse(self.print_text_record(print_id)?)
            .map(|v| v.n_blocks() as u32)
            .unwrap_or(0))
    }

    /// 读一条文本记录的块级统计（不解压）：(块数, 原文字节数, 布隆字节数)。
    pub fn print_text_stats(&self, print_id: u32) -> Result<(u32, u64, u64)> {
        let record = self.print_text_record(print_id)?;
        if let Some(v2) = TextRecordV2::parse(record) {
            let mut raw = 0u64;
            let mut bloom = 0u64;
            for b in 0..v2.n_blocks() {
                raw += v2.entries[b].raw_len as u64;
                bloom += v2.entries[b].bloom_len as u64;
            }
            return Ok((v2.n_blocks() as u32, raw, bloom));
        }
        if record.len() >= 8 {
            let raw_len = u32::from_le_bytes(record[..4].try_into().unwrap()) as u64;
            return Ok((0, raw_len, 0));
        }
        Ok((0, 0, 0))
    }

    /// 直接按块布隆筛出「可能命中」的块，不拷贝布隆位图。
    /// 返回 `None` 表示该 print 不是 v2 记录（调用方应整篇解压）。
    /// 返回 `Some((n_blocks, hits))`，`hits` 是 `(块号, 该块通过布隆的词下标)`。
    pub fn print_block_word_candidates(
        &self,
        print_id: u32,
        word_grams: &[Vec<u64>],
        word_grams_tri: &[Vec<u64>],
    ) -> Result<Option<(u32, Vec<(u32, Vec<usize>)>)>> {
        let record = self.print_text_record(print_id)?;
        let Some(v2) = TextRecordV2::parse(record) else {
            return Ok(None);
        };
        // 只有当前版本（含 CJK 三字 shingle）的布隆才能用 tri gram 判定；
        // 旧版本布隆里没有 tri，拿它判定会产生假阴性（漏查）。
        let use_tri = v2.dense_bloom && !word_grams_tri.is_empty();
        let mut hits: Vec<(u32, Vec<usize>)> = Vec::new();
        for b in 0..v2.n_blocks() {
            let bloom = v2.bloom(b);
            let mut words: Vec<usize> = Vec::new();
            for wi in 0..word_grams.len() {
                let grams = if use_tri {
                    &word_grams_tri[wi]
                } else {
                    &word_grams[wi]
                };
                if bloom_may_contain_all(bloom, grams) {
                    words.push(wi);
                }
            }
            if !words.is_empty() {
                hits.push((b as u32, words));
            }
        }
        Ok(Some((v2.n_blocks() as u32, hits)))
    }

    /// 该 print 每块的布隆（小文档为空 vec，表示该块没有布隆、只能直接解压）。
    pub fn print_block_blooms(&self, print_id: u32) -> Result<Option<Vec<Vec<u8>>>> {
        let record = self.print_text_record(print_id)?;
        let Some(v2) = TextRecordV2::parse(record) else {
            return Ok(None);
        };
        Ok(Some(
            (0..v2.n_blocks()).map(|i| v2.bloom(i).to_vec()).collect(),
        ))
    }

    /// 读某块的校验窗口：本块全文 + 后续 64 字节（保证跨块短语能被完整匹配）。
    pub fn print_block_window(&self, print_id: u32, block: u32) -> Result<String> {
        let record = self.print_text_record(print_id)?;
        let v2 = TextRecordV2::parse(record)
            .ok_or_else(|| Error::Index("light: 非 v2 文本块".into()))?;
        let block = block as usize;
        if block >= v2.n_blocks() {
            return Err(Error::Index("light: 文本块越界".into()));
        }
        let mut raw = v2.block_bytes(block)?;
        if block + 1 < v2.n_blocks() {
            let next = v2.block_bytes(block + 1)?;
            let take = next.len().min(TEXT_BLOCK_EXT);
            raw.extend_from_slice(&next[..take]);
        }
        // 窗口尾部可能切断多字节字符：用 lossy 解码即可，替换字符不可能凑成命中。
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }

    /// 批量读取若干块的校验窗口：只解析一次 v2 元数据，同一块（含被当作下一块
    /// 截取 64 字节的相邻块）只解压一次，避免巨文档逐块校验时反复解析 500+ 块头。
    pub fn print_block_windows(&self, print_id: u32, blocks: &[u32]) -> Result<Vec<String>> {
        let record = self.print_text_record(print_id)?;
        let v2 = TextRecordV2::parse(record)
            .ok_or_else(|| Error::Index("light: 非 v2 文本块".into()))?;
        let n = v2.n_blocks();
        let mut cache: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut out = Vec::with_capacity(blocks.len());
        for &b in blocks {
            let bi = b as usize;
            if bi >= n {
                return Err(Error::Index("light: 文本块越界".into()));
            }
            if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(bi) {
                let raw = v2.block_bytes(bi)?;
                e.insert(raw);
            }
            let mut window = cache.get(&bi).unwrap().clone();
            if bi + 1 < n {
                if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(bi + 1) {
                    let next = v2.block_bytes(bi + 1)?;
                    e.insert(next);
                }
                let next = cache.get(&(bi + 1)).unwrap();
                let take = next.len().min(TEXT_BLOCK_EXT);
                window.extend_from_slice(&next[..take]);
            }
            out.push(String::from_utf8_lossy(&window).into_owned());
        }
        Ok(out)
    }

    /// 把文本区整体重写成 v2（64KB 分块 + 块级布隆），其余区段与倒排字节原样保留。
    /// 返回 false 表示这个段已经是 v2，无需重写。
    ///
    /// 只解压/重压**单篇**正文，不重建倒排，所以内存占用≈单篇正文大小（几十 MB 级），
    /// 可以安全地跑在几 GB 的巨段上。这一点很关键：走 `merge_segments` 迁移时要在
    /// 内存里重建整段 postings，实测 1.68GB 的巨段把服务私有内存推到 28GB。
    /// 该段文本区是否需要重编码为当前的「v2 + 定容布隆」：旧格式，或早期 v2（固定
    /// 2.7KB/块小布隆，没有 `TEXT_RECORD_DENSE_BLOOM_FLAG` 位）。
    pub fn text_format_needs_rewrite(&self) -> Result<bool> {
        if self.print_count == 0 {
            return Ok(false);
        }
        if !self.print_text_has_v2_magic(0)? {
            return Ok(true);
        }
        for pid in 0..self.print_count {
            let record = self.print_text_record(pid)?;
            match TextRecordV2::parse(record) {
                Some(v2) if v2.dense_bloom => {}
                _ => return Ok(true),
            }
        }
        Ok(false)
    }

    pub fn reencode_text_section_to(&self, out: &Path) -> Result<bool> {
        if self.print_count == 0 || !self.text_format_needs_rewrite()? {
            return Ok(false);
        }
        let prefix_len = self.off_text_offsets;
        let table_len = 8 * (self.print_count as u64 + 1);
        if self.off_text_data != prefix_len + table_len {
            return Err(Error::Index("light: 文本偏移表与文本区起点不一致".into()));
        }
        let tmp = out.with_extension(format!("tmp-{}", std::process::id()));
        {
            let file =
                File::create(&tmp).map_err(|e| Error::Io(tmp.display().to_string(), e))?;
            let mut w = std::io::BufWriter::with_capacity(1 << 20, file);
            let io_err = |e: std::io::Error| Error::Io(tmp.display().to_string(), e);
            // 1) header + 元数据 + 倒排，逐块拷贝（不整段进内存）
            let mut copied = 0u64;
            while copied < prefix_len {
                let n = ((prefix_len - copied) as usize).min(8 << 20);
                w.write_all(&self.mmap[copied as usize..copied as usize + n])
                    .map_err(io_err)?;
                copied += n as u64;
            }
            // 2) 文本偏移表占位，稍后回填
            w.write_all(&vec![0u8; table_len as usize]).map_err(io_err)?;
            // 3) 逐篇重编码 + 记录新偏移
            let mut offsets: Vec<u64> = Vec::with_capacity(self.print_count as usize + 1);
            let mut cursor = self.off_text_data;
            offsets.push(cursor);
            for pid in 0..self.print_count {
                let text = self.text_for_print(pid)?;
                let rec = encode_text_record(&text)?;
                w.write_all(&rec).map_err(io_err)?;
                cursor += rec.len() as u64;
                offsets.push(cursor);
            }
            w.flush().map_err(io_err)?;
            let mut file = w
                .into_inner()
                .map_err(|e| Error::Io(tmp.display().to_string(), e.into_error()))?;
            // 4) 回填偏移表与 header.total_len（header 内第 10 个 u64，偏移 104）
            let mut table = Vec::with_capacity(table_len as usize);
            for v in &offsets {
                table.extend_from_slice(&v.to_le_bytes());
            }
            file.seek(SeekFrom::Start(self.off_text_offsets))
                .map_err(io_err)?;
            file.write_all(&table).map_err(io_err)?;
            file.seek(SeekFrom::Start(104)).map_err(io_err)?;
            file.write_all(&cursor.to_le_bytes()).map_err(io_err)?;
            file.flush().map_err(io_err)?;
            file.sync_all().map_err(io_err)?;
        }
        fs::rename(&tmp, out).map_err(|e| Error::Io(out.display().to_string(), e))?;
        Ok(true)
    }

    pub fn text_for_doc(&self, doc_id: u32) -> Result<String> {
        let print_id = self.doc_print(doc_id)?;
        self.text_for_print(print_id)
    }

    fn print_doc_range(&self, print_id: u32) -> Result<(u64, u64)> {
        if print_id >= self.print_count {
            return Err(Error::Index("light: print_id 越界".into()));
        }
        let start = self.u64_at(self.off_print_offsets + 8 * print_id as u64)?;
        let end = self.u64_at(self.off_print_offsets + 8 * (print_id as u64 + 1))?;
        if start > end || end > self.doc_count as u64 {
            return Err(Error::Index("light: print_docs 区间非法".into()));
        }
        Ok((start, end))
    }

    fn print_doc_at(&self, index_in_flat: u64) -> Result<u32> {
        let raw = self.bytes_at(self.off_print_docs + 4 * index_in_flat, 4)?;
        Ok(u32::from_le_bytes(raw.try_into().unwrap()))
    }

    fn posting_range(&self, gram: u64) -> Result<Option<(u64, u64)>> {
        let mut lo = 0usize;
        let mut hi = self.gram_count as usize;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let key = self.u64_at(self.off_gram_keys + 8 * mid as u64)?;
            if key < gram {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo >= self.gram_count as usize {
            return Ok(None);
        }
        if self.u64_at(self.off_gram_keys + 8 * lo as u64)? != gram {
            return Ok(None);
        }
        let start = self.u64_at(self.off_gram_offsets + 8 * lo as u64)?;
        let end = self.u64_at(self.off_gram_offsets + 8 * (lo as u64 + 1))?;
        if start > end || end > self.postings_bytes() {
            return Err(Error::Index("light: posting 区间非法".into()));
        }
        Ok(Some((start, end)))
    }

    #[inline]
    fn posting_bytes(&self, start: u64, end: u64) -> Result<&[u8]> {
        if start > end || end > self.postings_bytes() {
            return Err(Error::Index("light: posting 区间非法".into()));
        }
        self.bytes_at(self.off_postings + start, (end - start) as usize)
    }

    fn decode_postings(&self, start: u64, end: u64) -> Result<Vec<u32>> {
        let bytes = self.posting_bytes(start, end)?;
        let mut decoder = PostingDecoder::new(bytes);
        let mut out = Vec::with_capacity((end - start).min(4096) as usize);
        while let Some(value) = decoder.next_value()? {
            out.push(value);
        }
        Ok(out)
    }

    pub fn doc_key_at(&self, doc_id: u32) -> Result<u64> {
        self.doc_key(doc_id)
    }

    pub fn doc_print_id(&self, doc_id: u32) -> Result<u32> {
        self.doc_print(doc_id)
    }

    fn intersect_prints(&self, grams: &[u64]) -> Result<Vec<u32>> {
        if grams.is_empty() {
            return Ok(Vec::new());
        }
        let mut ranges = Vec::with_capacity(grams.len());
        for &gram in grams {
            match self.posting_range(gram)? {
                Some((start, end)) if end > start => ranges.push((start, end)),
                _ => return Ok(Vec::new()),
            }
        }
        // 先解压字节区间最短的 postings 作为候选集，其余列表顺序流式解码做归并交集；
        // 避免把大 gram 的完整 posting 一次性展开到内存。
        ranges.sort_by_key(|(start, end)| end - start);
        let (cur_start, cur_end) = ranges[0];
        let mut candidates = self.decode_postings(cur_start, cur_end)?;
        for &(other_start, other_end) in &ranges[1..] {
            if candidates.is_empty() {
                return Ok(Vec::new());
            }
            let bytes = self.posting_bytes(other_start, other_end)?;
            let mut decoder = PostingDecoder::new(bytes);
            let mut next = Vec::with_capacity(candidates.len().min((other_end - other_start) as usize));
            let mut ci = 0usize;
            while let Some(v) = decoder.next_value()? {
                while ci < candidates.len() && candidates[ci] < v {
                    ci += 1;
                }
                if ci >= candidates.len() {
                    break;
                }
                if candidates[ci] == v {
                    next.push(v);
                    ci += 1;
                }
            }
            candidates = next;
        }
        Ok(candidates)
    }

    /// 倒排字典里是否存在属于 `tag` 段的键（`key` 的高位 tag == `tag`）。
    ///
    /// 用来识别旧版拼音辅库（没有 `TAG_ASCII_WORD` 整词倒排）：新查询走整词求交
    /// 在旧库上会静默零命中，打开辅库时必须能查出来。
    pub fn has_gram_tag(&self, tag: u64) -> bool {
        let low_mask = (1u64 << 62) - 1;
        let mut lo = 0usize;
        let mut hi = self.gram_count as usize;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let Ok(key) = self.u64_at(self.off_gram_keys + 8 * mid as u64) else {
                return false;
            };
            if key < tag {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo >= self.gram_count as usize {
            return false;
        }
        matches!(self.u64_at(self.off_gram_keys + 8 * lo as u64), Ok(key) if key <= (tag | low_mask))
    }

    /// 满足全部 gram（AND）的候选 print 所对应的 doc_id（段内局部 doc id）。
    pub fn candidate_docs_for_grams(&self, grams: &[u64], limit: usize) -> Result<Vec<u32>> {
        if limit == 0 || grams.is_empty() {
            return Ok(Vec::new());
        }
        let prints = self.intersect_prints(grams)?;
        let mut out = Vec::new();
        for print_id in prints {
            let (ps, pe) = self.print_doc_range(print_id)?;
            for pos in ps..pe {
                out.push(self.print_doc_at(pos)?);
                if out.len() >= limit {
                    return Ok(out);
                }
            }
        }
        Ok(out)
    }

    /// 所有 query gram 都必须出现在文档中（All 语义）；返回 doc_key 列表。
    pub fn search_all(&self, query: &str, limit: usize) -> Result<Vec<u64>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let grams = analyze_query_grams(query);
        if grams.is_empty() {
            return Ok(Vec::new());
        }
        let docs = self.candidate_docs_for_grams(&grams, limit)?;
        let mut out = Vec::with_capacity(docs.len());
        for doc_id in docs {
            out.push(self.doc_key(doc_id)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn analyzes_cjk_single_and_pairs() {
        let grams = analyze_grams("青松数赋");
        assert!(grams.contains(&(TAG_CJK | ('青' as u64))));
        assert!(grams.contains(&(TAG_CJK_PAIR | (('青' as u64) << CP_BITS) | ('松' as u64))));
        assert!(grams.contains(&(TAG_CJK_PAIR | (('数' as u64) << CP_BITS) | ('赋' as u64))));
        let joined = analyze_grams("青松，数赋");
        assert!(!joined.contains(&(TAG_CJK_PAIR | (('松' as u64) << CP_BITS) | ('数' as u64))));
    }

    #[test]
    fn roundtrip_cjk_ascii_dedup_and_mmap() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.fxlight");
        let mut builder = LightIndexBuilder::new();
        builder.add_document(11, "青松数赋教育平台").unwrap();
        builder.add_document(12, "青松教育数字化平台").unwrap();
        builder.add_document(13, "青松数赋教育平台").unwrap();
        builder.add_document(21, "Hello   World").unwrap();
        builder.add_document(22, "hello world").unwrap();
        builder.add_document(23, "other text").unwrap();
        assert_eq!(builder.doc_count(), 6);
        assert_eq!(builder.print_count(), 5); // 11/13 文本完全一致共享 print；大小写/空白差异保留独立指纹
        builder.finish(&path).unwrap();

        let index = LightIndex::open(&path).unwrap();
        assert_eq!(index.doc_count(), 6);
        assert_eq!(index.print_count(), 5);
        assert_eq!(index.search_all("青松数赋", 10).unwrap(), vec![11, 13]);
        // 连续短语的 CJK 字对要求连续出现："青松数赋教育平台" 不含「松教」字对。
        assert_eq!(index.search_all("青松教育", 10).unwrap(), vec![12]);
        // 空格把短语拆成两个 CJK 段，不再产生跨段字对。
        let mut split_hits = index.search_all("青松 教育", 10).unwrap();
        split_hits.sort_unstable();
        assert_eq!(split_hits, vec![11, 12, 13]);
        assert!(index.search_all("岛", 10).unwrap().is_empty());
        assert!(index.search_all("WORLD", 10).unwrap().contains(&21));
        assert!(index.search_all("lo wo", 10).unwrap().contains(&22));
        assert!(index.search_all("xyz", 10).unwrap().is_empty());
        assert_eq!(index.print_for_doc(0).unwrap(), index.print_for_doc(2).unwrap());
        assert_eq!(index.text_for_doc(0).unwrap(), "青松数赋教育平台");
        assert_eq!(index.text_for_doc(2).unwrap(), "青松数赋教育平台");
        assert_eq!(index.text_for_doc(3).unwrap(), "Hello   World");
        assert_eq!(index.text_for_doc(4).unwrap(), "hello world");
        assert_eq!(index.text_for_doc(5).unwrap(), "other text");
        assert!(index.text_for_doc(99).is_err());
    }

    #[test]
    fn parallel_build_matches_serial_bytes() {
        let dir = tempdir().unwrap();
        let docs: Vec<(u64, String)> = (0..600u64)
            .map(|i| {
                let text = if i % 17 == 0 {
                    "shared duplicate 青松数赋教育平台 alpha beta".to_string()
                } else {
                    format!(
                        "文档 {i} findx_parallel_build unique_token_{i} return value_{} 青松数赋 {}",
                        i * 7 % 1000,
                        "hello world ".repeat((i % 5) as usize)
                    )
                };
                (i + 10, text)
            })
            .collect();
        let refs: Vec<(u64, &str)> = docs.iter().map(|(k, t)| (*k, t.as_str())).collect();

        let mut serial = LightIndexBuilder::new();
        for &(k, t) in &refs {
            serial.add_document(k, t).unwrap();
        }
        let parallel = LightIndexBuilder::build_parallel(&refs).unwrap();
        assert_eq!(serial.doc_count(), parallel.doc_count());
        assert_eq!(serial.print_count(), parallel.print_count());

        let p1 = dir.path().join("serial.fxlight");
        let p2 = dir.path().join("parallel.fxlight");
        serial.finish(&p1).unwrap();
        parallel.finish(&p2).unwrap();
        assert_eq!(fs::read(&p1).unwrap(), fs::read(&p2).unwrap());

        let index = LightIndex::open(&p2).unwrap();
        let mut hits = index.search_all("findx_parallel_build", 1000).unwrap();
        hits.sort_unstable();
        let mut expect: Vec<u64> = docs
            .iter()
            .filter(|(_, t)| t.contains("findx_parallel_build"))
            .map(|(k, _)| *k)
            .collect();
        expect.sort_unstable();
        assert_eq!(hits, expect);
    }

    #[test]
    fn compress_text_and_detect_corruption() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("compressed.fxlight");
        let text = "青松数赋教育平台 ".repeat(2000);
        let mut builder = LightIndexBuilder::new();
        builder.add_document(1, &text).unwrap();
        builder.finish(&path).unwrap();

        let index = LightIndex::open(&path).unwrap();
        assert_eq!(index.text_for_doc(0).unwrap(), text);
        assert!(
            index.compressed_text_bytes() < text.len() as u64,
            "repetitive text should compress (raw={} compressed={})",
            text.len(),
            index.compressed_text_bytes()
        );

        // 改动文本区任一字节应被 CRC/解压校验发现，而不是返回脏文本。
        let mut bytes = fs::read(&path).unwrap();
        let pos = index.off_text_data as usize + index.compressed_text_bytes() as usize / 2;
        bytes[pos] ^= 0xFF;
        let corrupt = dir.path().join("corrupt.fxlight");
        fs::write(&corrupt, bytes).unwrap();
        let index = LightIndex::open(&corrupt).unwrap();
        assert!(index.text_for_doc(0).is_err());
    }

    #[test]
    fn rejects_truncated_and_bad_magic() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.fxlight");
        let mut builder = LightIndexBuilder::new();
        builder.add_document(1, "hello world").unwrap();
        builder.finish(&path).unwrap();
        let bad = dir.path().join("bad.fxlight");
        fs::write(&bad, b"not-an-index").unwrap();
        assert!(LightIndex::open(&bad).is_err());
        let bytes = fs::read(&path).unwrap();
        fs::write(&path, &bytes[..HEADER_LEN + 3]).unwrap();
        assert!(LightIndex::open(&path).is_err());
    }

    #[test]
    fn varint_postings_roundtrip_and_sparse_search() {
        // 直接校验 delta-varint 编解码（含多字节首项/大间隔/边界值）。
        let values = vec![0u32, 1, 127, 128, 129, 1000, 70_000, 5_000_000, u32::MAX];
        let mut bytes = Vec::new();
        let mut prev = 0u32;
        for (i, &value) in values.iter().enumerate() {
            let delta = if i == 0 { value } else { value - prev - 1 };
            encode_varint_u32(delta, &mut bytes);
            prev = value;
        }
        let mut decoder = PostingDecoder::new(&bytes);
        let mut decoded = Vec::new();
        while let Some(value) = decoder.next_value().unwrap() {
            decoded.push(value);
        }
        assert_eq!(decoded, values);

        // 稀疏 gram 的 posting 列表存在 >127 的 print_id 间隔，验证段内查询交集正确。
        let dir = tempdir().unwrap();
        let path = dir.path().join("varint.fxlight");
        let mut builder = LightIndexBuilder::new();
        for i in 0..500u64 {
            let text = if i % 200 == 0 {
                format!("raregram 标记{i} 青松")
            } else {
                format!("common filler {i}")
            };
            builder.add_document(1000 + i, &text).unwrap();
        }
        builder.finish(&path).unwrap();
        let index = LightIndex::open(&path).unwrap();
        assert_eq!(index.search_all("raregram", 1000).unwrap(), vec![1000, 1200, 1400]);
        assert_eq!(index.search_all("common", 1000).unwrap().len(), 497);
        assert_eq!(index.search_all("raregram 青松", 1000).unwrap(), vec![1000, 1200, 1400]);

        // 截断的 varint（高位仍置位但无后续字节）必须报错而非静默返回截断结果。
        let mut trunc = PostingDecoder::new(&[0x80]);
        assert!(trunc.next_value().is_err());
        let mut overlong = PostingDecoder::new(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x00]);
        assert!(overlong.next_value().is_err());
    }

    /// 校验「文本区重编码」在真实段上的等价性：把旧段重编码后，逐篇比对正文、
    /// 文档数、print 数必须完全一致，且新段每篇都带块信息。
    ///
    /// `FINDX_MIG_SRC=<旧段> FINDX_MIG_DST=<新段>` +
    /// `cargo test -p findx2-content --release --lib check_text_migration_equivalence -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn check_text_migration_equivalence() {
        let (Ok(src), Ok(dst)) = (
            std::env::var("FINDX_MIG_SRC"),
            std::env::var("FINDX_MIG_DST"),
        ) else {
            println!("跳过：未设 FINDX_MIG_SRC / FINDX_MIG_DST");
            return;
        };
        let a = LightIndex::open(Path::new(&src)).unwrap();
        let b = LightIndex::open(Path::new(&dst)).unwrap();
        assert_eq!(a.doc_count(), b.doc_count(), "文档数必须一致");
        assert_eq!(a.print_count(), b.print_count(), "print 数必须一致");
        let n = a.print_count();
        let mut same = 0usize;
        let mut blocked = 0usize;
        for pid in 0..n {
            let ta = a.text_for_print(pid).unwrap();
            let tb = b.text_for_print(pid).unwrap();
            assert_eq!(ta, tb, "print {pid} 正文不一致");
            same += 1;
            if b.print_block_count(pid).unwrap() > 0 {
                blocked += 1;
            }
        }
        println!(
            "[迁移等价] {} 篇正文逐字一致；新段带块信息 {}/{} 篇；旧段 {} 字节 → 新段 {} 字节",
            same,
            blocked,
            n,
            std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0),
            std::fs::metadata(&dst).map(|m| m.len()).unwrap_or(0)
        );
        assert_eq!(blocked, n as usize, "重编码后每篇都应是 v2 分块格式");
    }

    #[test]
    fn streaming_analyzer_matches_reference() {
        let samples = [
            "",
            "a",
            "ab",
            "abc",
            "Hello, WORLD!  foo\t\nbar  baz",
            "fn resolve_dirty_target(&mut self) -> Result<()> { /* 脏文档直读 */ }",
            "青松集团 FindX 全文索引 v2: 混合 English/中文 与AbC，短词 x yz 12345!!",
            "café résumé naïve — 带重音边界",
            "Привет мир 混合中文 tail",
            "ALL_CAPS camelCase snake_case kebab-case 中文ABCdef中文",
        ];
        for text in samples {
            for include_short in [false, true] {
                for words in [false, true] {
                    assert_eq!(
                        analyze_grams_inner(text, include_short, false, words),
                        analyze_grams_reference(text, include_short, words),
                        "streaming analyzer diverged for {text:?} include_short={include_short} words={words}"
                    );
                }
            }
        }
    }

    /// 分块编码必须无损，且块边界跨在 UTF-8 字符中间时不能 panic、也不能丢字。
    #[test]
    fn text_record_blocks_roundtrip_and_legacy_records_still_decode() {
        // 构造一段正文，让 64KB 块边界正好落在多字节字符内部（'青' 的 3 个字节中间）。
        let mut text = "a".repeat(TEXT_BLOCK_BYTES - 2);
        text.push_str("青松数赋跨块短语");
        text.push_str(&"b".repeat(TEXT_BLOCK_BYTES + 4096));
        let record = encode_text_record(&text).unwrap();
        let v2 = TextRecordV2::parse(&record).unwrap();
        assert!(v2.n_blocks() >= 2, "多块编码，实际 {}", v2.n_blocks());
        assert_eq!(decode_text_record(&record).unwrap(), text);

        // 大文档才带块级布隆；小文档不建布隆（省磁盘）。
        let big_bloom = encode_text_record(&"x".repeat(TEXT_BLOOM_MIN_DOC + 1)).unwrap();
        let big = TextRecordV2::parse(&big_bloom).unwrap();
        assert!(!big.bloom(0).is_empty(), "≥1MB 正文应带块布隆");
        let small_bloom = encode_text_record("青松数赋").unwrap();
        let small = TextRecordV2::parse(&small_bloom).unwrap();
        assert!(small.bloom(0).is_empty(), "小文档不该建布隆");

        // 旧格式（raw_len + crc + 整篇 zstd）必须继续可读，否则老段全部失效。
        let raw = "旧格式正文 青松数赋".as_bytes();
        let mut legacy = Vec::new();
        legacy.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        legacy.extend_from_slice(&crc32fast::hash(raw).to_le_bytes());
        legacy.extend_from_slice(&zstd::stream::encode_all(raw, 1).unwrap());
        assert_eq!(decode_text_record(&legacy).unwrap(), "旧格式正文 青松数赋");
    }

    /// 块级布隆不能有假阴性：正文里真实出现的词，至少有一个块会通过布隆判定。
    #[test]
    fn block_bloom_never_prunes_the_block_that_contains_the_word() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bloom.fxlight");
        // 1MB 以上正文（才有块级布隆），目标词放在开头、中部、结尾三个位置。
        let mut text = String::from("开头命中词甲\n");
        while text.len() < 400_000 {
            text.push_str("填充内容。");
        }
        text.push_str("\n边界命中词乙\n");
        while text.len() < 1_100_000 {
            text.push_str("填充内容。");
        }
        text.push_str("\n结尾命中词丙\n");
        let mut builder = LightIndexBuilder::new();
        builder.add_document(1, &text).unwrap();
        builder.finish(&path).unwrap();
        let index = LightIndex::open(&path).unwrap();
        let pid = index.doc_print_id(0).unwrap();
        let n = index.print_block_count(pid).unwrap();
        assert!(n >= 3, "2MB 正文应切成多块，实际 {n}");
        let blooms = index.print_block_blooms(pid).unwrap().unwrap();
        assert_eq!(blooms.len(), n as usize);
        for word in ["开头命中词甲", "边界命中词乙", "结尾命中词丙"] {
            let grams = analyze_query_grams(word);
            let hit_blocks: Vec<usize> = (0..n as usize)
                .filter(|&b| bloom_may_contain_all(&blooms[b], &grams))
                .collect();
            assert!(!hit_blocks.is_empty(), "{word} 被布隆全部剪掉了（假阴性）");
            // 通过布隆的块窗口里必须真的能找到该词，证明剪枝不误判。
            let found = hit_blocks.iter().any(|&b| {
                index
                    .print_block_window(pid, b as u32)
                    .unwrap()
                    .contains(word)
            });
            assert!(found, "{word} 布隆通过但窗口里找不到");
        }
        assert!(blooms.iter().filter(|b| {
            !b.is_empty()
        })
        .count()
            == n as usize);
        let all: Vec<u32> = (0..n).collect();
        let batch = index.print_block_windows(pid, &all).unwrap();
        for b in all {
            assert_eq!(
                batch[b as usize],
                index.print_block_window(pid, b).unwrap(),
                "批量窗口与单块窗口必须逐字节一致（块 {b}）"
            );
        }
        let odd = index.print_block_windows(pid, &[0, n - 1, 0]).unwrap();
        assert_eq!(odd[0], batch[0]);
        assert_eq!(odd[1], batch[(n - 1) as usize]);
        assert_eq!(odd[2], batch[0]);
    }
}