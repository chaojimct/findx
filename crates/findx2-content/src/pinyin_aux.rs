//! 拼音辅索引回填：从主倒排直接重建拼音文本，不重读业务文件。
//!
//! 为什么不用重新抽取：主索引的 postings 里已有（term, positions），
//! 按位置拼回原文 CJK 字序 → 转拼音 → 写辅库。只读倒排（顺序 IO），
//! 不碰业务文件：无云 hydration、无权限失败、无解析开销。
//!
//! 代价：同一份 postings 按 shard 读多遍（页缓存命中后是内存速度）。
//! 以 shard=50000 切分，单 shard 常驻约 <150MB。
//!
//! 保真说明（与增量路径的 restrictions 一致）：
//! - RemoveLongFilter(40) 丢掉的超长 token 不参与（多为 URL/哈希，非中文）；
//! - 标点在分词时已丢弃，分块按固定窗口（见 CHUNK_SYLLABLES），增量路径同算法；
//! - 多音字取第一读音（与增量一致）。

use std::collections::{HashMap, HashSet};

// pinyin 换算全部走 findx2-pinyin（见下方 pub use）；本文件不再直接依赖 pinyin crate。
use tantivy::postings::Postings;
use tantivy::schema::Value;
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocAddress, DocSet, TERMINATED};

use crate::{open_or_create, ContentIndex, DocMeta, Error, Result};

/// 辅库目录后缀（主库 `index.bin.content` 旁边）。
pub const AUX_INITIALS_SUFFIX: &str = ".pinyin-initials";
pub const AUX_FULL_SUFFIX: &str = ".pinyin-full";

/// initials 分块：每 N 个音节一切（前缀匹配的粒度）。
// CHUNK_SYLLABLES / MAX_FULL_CHARS 由 findx2-pinyin 定义并再导出（见上）
/// 按 doc 切片的大小（定界内存）。
pub const DOC_SHARD: u32 = 50_000;
/// 全拼单篇上限（字符数；病态大文档截断，构建不爆内存）。
// CHUNK_SYLLABLES / MAX_FULL_CHARS 由 findx2-pinyin 定义并再导出（见上）

pub fn aux_dir_for(index_bin: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut dir = crate::content_dir_for(index_bin).as_os_str().to_owned();
    dir.push(suffix);
    std::path::PathBuf::from(dir)
}

#[derive(Debug, Default)]
pub struct AuxStats {
    pub docs: u64,
    pub terms_cjk: u64,
    pub chars: u64,
    pub docs_ini: u64,
    pub docs_full: u64,
}

/// 打开已建好的辅库（不存在/版本不对 → None，不报错；调用方视为未建）。
pub fn open_aux(index_bin: &std::path::Path) -> (Option<ContentIndex>, Option<ContentIndex>) {
    let ini = aux_dir_for(index_bin, AUX_INITIALS_SUFFIX);
    let full = aux_dir_for(index_bin, AUX_FULL_SUFFIX);
    let open_if_compat = |dir: &std::path::PathBuf, require_word_tokens: bool| -> Option<ContentIndex> {
        if !dir.join("meta.json").is_file() {
            return None;
        }
        // 辅库有两种引擎形态：
        // - 旧 tantivy：`schema_version` 必须等于 SCHEMA_VERSION；
        // - 现役 light：`meta.json` 里 engine=light + format_version=1，另有 light_manifest.json。
        //
        // 这里曾经只认 tantivy（`read_schema_version` 对 light 目录恒为 None），
        // 结果 1.1GB 首字母库 + 1.0GB 全拼库建好后**从未被加载**：
        // 所有拼音查询静默退回主库字面扫描，用户看到的「拼音搜不出来」就是这个。
        if let Some(sv) = crate::index::read_schema_version(dir) {
            if sv != crate::SCHEMA_VERSION {
                return None;
            }
        } else {
            let meta = std::fs::read_to_string(dir.join("meta.json")).ok()?;
            let v: serde_json::Value = serde_json::from_str(&meta).ok()?;
            if v.get("engine")?.as_str()? != "light" {
                return None;
            }
            if v.get("format_version")?.as_u64()? != 1 {
                return None;
            }
            if !dir.join("light_manifest.json").is_file() {
                return None;
            }
        }
        let ci = open_or_create(dir).ok()?;
        if let ContentIndex::Light(l) = &ci {
            if require_word_tokens {
                // 全拼辅库查询走 `TAG_ASCII_WORD` 整词倒排求交（见
                // `LightContentIndex::search_pinyin`）：旧版辅库只有 3-gram、没有
                // 整词 posting，新查询在其上会静默零命中——必须识别并拒挂
                // （日志显示「未建」，由部署/重建流程重建辅库）。
                if l.stats().prints > 0 && !l.has_word_tokens() {
                    return None;
                }
                // 之后经此句柄的写入（增量 upsert）必须继续写整词倒排。
                l.set_word_tokens(true);
            }
        }
        Some(ci)
    };
    (open_if_compat(&ini, false), open_if_compat(&full, true))
}

// ── 拼音字母表：已抽到 `findx2-pinyin`（全仓唯一实现）────────────────────────
//
// 这段（pinyin_of / plain_ascii / split_pinyin_query / full_text / initials_text
// / fuzzy_variants / is_pinyin_syllable / pinyin_texts）原先只在这里，导致 GUI
// 为了预览高亮又复制了一份 `pinyin::ToPinyin` 调用，两边字母表漂移：
// `plain()` 对 ü 返回 "lü"，而用户输入与索引都是 "lv" → 绿/女/吕/律/旅/略 全族
// 「搜索能搜到、预览不高亮」。现在只有 `findx2-pinyin` 一份实现，两处共用。
pub use findx2_pinyin::{
    full_text, fuzzy_variants, initials_text, is_cjk, is_pinyin_syllable, pinyin_of,
    pinyin_of_fast, pinyin_texts, pinyin_texts_reference, plain_ascii, split_pinyin_query,
    split_pinyin_query_loose, syllables_with_prefix, CHUNK_SYLLABLES, MAX_FULL_CHARS,
};

/// 从主索引倒排回填拼音辅库（initials + full 一次走完）。
/// `progress(scanned_docs, aux_docs)` 返回 false 即中止。
pub fn build_aux_from_index(
    index_bin: &std::path::Path,
    rebuild: bool,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> Result<AuxStats> {
    let main_cdir = crate::content_dir_for(index_bin);
    let ini_dir = aux_dir_for(index_bin, AUX_INITIALS_SUFFIX);
    let full_dir = aux_dir_for(index_bin, AUX_FULL_SUFFIX);
    if crate::light_store::is_light_dir(&main_cdir) {
        // P2 轻量主库：文本直接存于压缩区（无需从 postings 重建 CJK 字序），
        // 遍历有效文档后写入同一轻量引擎的拼音辅库。
        //
        // rebuild 必须原样交给轻量实现：它内部先建到 `.building-<pid>` 临时目录、
        // 完成后原子替换，重建期间/取消/失败时旧辅库始终在线。不能在这里先删正式目录，
        // 否则原子替换永远走不到，线上拼音搜索会在重建一开始就降级。
        return crate::light_store::build_pinyin_aux_from_light_main(
            &main_cdir,
            &ini_dir,
            &full_dir,
            rebuild,
            &mut progress,
        );
    }
    if rebuild {
        for d in [&ini_dir, &full_dir] {
            if d.exists() {
                std::fs::remove_dir_all(d).map_err(|e| Error::Io(d.display().to_string(), e))?;
            }
        }
    }
    // 旧 Tantivy 主库：只读打开主库（不建 writer，不抢服务持有的写锁）。
    let main_index = tantivy::Index::open_in_dir(&main_cdir)
        .map_err(|e| Error::Index(format!("打开主内容索引失败: {e}")))?;
    if crate::index::read_schema_version(&main_cdir) != Some(crate::SCHEMA_VERSION) {
        return Err(Error::Index("主内容索引版本不匹配，先重建主库".into()));
    }
    let reader = main_index
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()
        .map_err(Error::from)?;
    let searcher = reader.searcher();
    let body_field: Field = main_index
        .schema()
        .get_field("body")
        .map_err(|e| Error::Index(format!("主索引缺 body 字段: {e}")))?;
    // 存储字段 ID：与 build_schema() 同构（同版本 schema，ID 一致）。
    let (_, store_fields) = crate::index::build_schema();
    let aux_ini = open_or_create(&ini_dir)?;
    let aux_full = open_or_create(&full_dir)?;
    let mut st = AuxStats {
        docs: 0,
        terms_cjk: 0,
        chars: 0,
        docs_ini: 0,
        docs_full: 0,
    };
    let mut scanned: u64 = 0;
    for (ord, seg) in searcher.segment_readers().iter().enumerate() {
        let segment_ord = ord as u32;
        let alive: HashSet<u32> = seg.doc_ids_alive().collect();
        let inv = seg
            .inverted_index(body_field)
            .map_err(|e| Error::Index(format!("打开倒排失败: {e}")))?;
        let max_doc = seg.max_doc();
        let mut shard_start = 0u32;
        while shard_start < max_doc {
            let shard_end = (shard_start + DOC_SHARD).min(max_doc);
            let n = walk_shard(
                &inv,
                body_field,
                &searcher,
                segment_ord,
                &alive,
                &store_fields,
                shard_start,
                shard_end,
                &aux_ini,
                &aux_full,
                &mut st,
            )?;
            st.docs += n;
            scanned += (shard_end - shard_start) as u64;
            if !progress(scanned, st.docs) {
                return Err(Error::Cancelled);
            }
            shard_start = shard_end;
        }
    }
    for aux in [&aux_ini, &aux_full] {
        let _ = aux.commit();
        // 终局合并尽力而为（小库，很快）；失败不影响使用。
        let _ = aux.optimize();
        let _ = aux.commit();
    }
    Ok(st)
}

/// 单个 shard：收集该 doc 范围内所有 CJK token (pos, term)，重建字序，写辅库。
/// 返回本 shard 写入的 aux doc 数。
#[allow(clippy::too_many_arguments)]
fn walk_shard(
    inv: &tantivy::index::InvertedIndexReader,
    body_field: Field,
    searcher: &tantivy::Searcher,
    segment_ord: u32,
    alive: &HashSet<u32>,
    fields: &crate::index::ContentFields,
    shard_start: u32,
    shard_end: u32,
    aux_ini: &ContentIndex,
    aux_full: &ContentIndex,
    st: &mut AuxStats,
) -> Result<u64> {
    use rayon::prelude::*;
    // 1) 串行扫 term 字典：只收集 CJK 词（快，纯 FST 遍历）。
    let mut terms: Vec<Vec<u8>> = Vec::new();
    {
        let mut stream = inv
            .terms()
            .stream()
            .map_err(|e| Error::Index(format!("term 流打开失败: {e}")))?;
        while stream.advance() {
            let tb = stream.key();
            // CJK 预检：无 >=0x80 字节则必为纯 ASCII（拼音无关），跳过。
            if !tb.iter().any(|&b| b >= 0x80) {
                continue;
            }
            // 顺手 UTF-8 校验 + 确认含 CJK，避免无效 postings 打开。
            let ok = std::str::from_utf8(tb)
                .map(|t| t.chars().any(is_cjk))
                .unwrap_or(false);
            if ok {
                terms.push(tb.to_vec());
            }
        }
    }
    if terms.is_empty() {
        return Ok(0);
    }
    st.terms_cjk += terms.len() as u64;
    // 2) 并行扫 postings：每个线程攒自己分片内的 (doc,pos,term_idx)，
    // fold/reduce 合并。shard 范围过滤在读时完成（postings 有序，超界即停）。
    let term_strs: Vec<String> = terms
        .iter()
        .map(|t| String::from_utf8_lossy(t).into_owned())
        .collect();
    let per_doc: HashMap<u32, Vec<(u32, u32)>> = terms
        .par_iter()
        .enumerate()
        .fold(
            HashMap::new,
            |mut acc: HashMap<u32, Vec<(u32, u32)>>, (ti, tb)| {
                let term = tantivy::Term::from_field_bytes(body_field, tb);
                let postings =
                    match inv.read_postings(&term, IndexRecordOption::WithFreqsAndPositions) {
                        Ok(Some(p)) => p,
                        _ => return acc,
                    };
                let mut postings = postings;
                let mut positions: Vec<u32> = Vec::new();
                let mut doc = postings.doc();
                while doc != TERMINATED {
                    if doc >= shard_end {
                        break;
                    }
                    if doc >= shard_start && alive.contains(&doc) {
                        positions.clear();
                        postings.positions(&mut positions);
                        let entry = acc.entry(doc).or_default();
                        for &p in positions.iter() {
                            entry.push((p, ti as u32));
                        }
                    }
                    doc = postings.advance();
                }
                acc
            },
        )
        .reduce(HashMap::new, |mut a, b| {
            for (k, mut v) in b {
                a.entry(k).or_default().append(&mut v);
            }
            a
        });
    if per_doc.is_empty() {
        return Ok(0);
    }
    // 3) 重建字序 → 拼音文本 → 写入辅库（并行重建，串行写入）。
    let items: Vec<(DocMeta, String, String)> = per_doc
        .par_iter()
        .filter_map(|(&doc_id, tokpos)| {
            let chars = match rebuild_chars(tokpos, &term_strs) {
                Some(c) if !c.is_empty() => c,
                _ => return None,
            };
            let doc: tantivy::TantivyDocument =
                searcher.doc(DocAddress::new(segment_ord, doc_id)).ok()?;
            let meta = DocMeta {
                frn: doc
                    .get_first(fields.frn)
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                volume_id: doc
                    .get_first(fields.volume)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned(),
                path: doc
                    .get_first(fields.path)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned(),
                mtime: doc
                    .get_first(fields.mtime)
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                size: doc
                    .get_first(fields.size)
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                meta: Default::default(),
                tags: Vec::new(),
                fingerprint: None,
            };
            // 空路径的脏 doc 跳过（不污染辅库）。
            if meta.path.is_empty() {
                return None;
            }
            let ini = initials_text(&chars);
            if ini.is_empty() {
                return None;
            }
            let full = full_text(&chars);
            Some((meta, ini, full))
        })
        .collect();
    st.chars += items.len() as u64;
    let mut n_ini = 0u64;
    let mut n_full = 0u64;
    for (meta, ini, full) in &items {
        if aux_ini.index_doc(meta, ini).is_ok() {
            n_ini += 1;
        }
        if !full.is_empty() && aux_full.index_doc(meta, full).is_ok() {
            n_full += 1;
        }
    }
    st.docs_ini += n_ini;
    st.docs_full += n_full;
    Ok(n_ini)
}

/// 按字符偏移贪心覆盖，还原原文 CJK 字序（重叠 token 取最长）。
/// 单位警告：postings positions 对 jieba token 即 `jieba_rs::Token.start`
///（字符偏移，见 tantivy-jieba 非 ordinal 模式），`covered` 必须同为字符数；
/// 若误用字节长度比较，多字 CJK 词会吞掉后续全部 token（辅库只剩首词）。
fn rebuild_chars(tokpos: &[(u32, u32)], terms: &[String]) -> Option<Vec<char>> {
    if tokpos.is_empty() {
        return None;
    }
    // v4 之后 postings 里的 position 是**序号**（0,1,2…），不是字符偏移。
    // 旧实现按“字符偏移 + 覆盖区间”去重，会把每隔一个 token 丢掉
    //（全文搜索测试文档 → 只剩 全文/测试），拼音辅库因此漏词。
    let mut v: Vec<(u32, u32)> = tokpos.to_vec();
    v.sort_by_key(|(pos, ti)| {
        (
            *pos,
            // 同序号理论上不会出现两个 token；若出现取更长者，保持稳定。
            std::cmp::Reverse(
                terms
                    .get(*ti as usize)
                    .map(|s| s.chars().count())
                    .unwrap_or(0),
            ),
        )
    });
    v.dedup_by_key(|(pos, _)| *pos);
    let mut out = String::new();
    for (_, ti) in v {
        let t = terms.get(ti as usize)?;
        out.push_str(t);
    }
    let chars: Vec<char> = out.chars().filter(|c| is_cjk(*c)).collect();
    if chars.is_empty() {
        None
    } else {
        Some(chars)
    }
}

#[cfg(test)]
mod split_tests {
    use super::split_pinyin_query;

    #[test]
    fn concatenated_splits_like_spaced() {
        let (heads, tail) = split_pinyin_query("quanwen").expect("quanwen 应切分");
        assert_eq!(heads, vec!["quan".to_string(), "wen".to_string()]);
        assert!(tail.is_empty());
        let (heads, tail) = split_pinyin_query("machuntian").expect("machuntian 应切分");
        assert_eq!(
            heads,
            vec!["ma".to_string(), "chun".to_string(), "tian".to_string()]
        );
        assert!(tail.is_empty());
    }

    #[test]
    fn partial_tail_degrades_to_prefix() {
        let (heads, tail) = split_pinyin_query("quanw").expect("quanw 应部分切分");
        assert_eq!(heads, vec!["quan".to_string()]);
        assert_eq!(tail, "w");
    }

    #[test]
    fn initials_and_single_syllable_keep_old_path() {
        assert!(split_pinyin_query("qw").is_none(), "qw 是首字母串，不切分");
        assert!(split_pinyin_query("ma").is_none(), "单音节走原单 token 路");
        assert!(split_pinyin_query("").is_none());
        assert!(split_pinyin_query("QuanWen").is_none(), "非全小写不切分");
    }

    /// v4 的 position 是 token 序号：同一条文档的每个 token 都必须参与重建，
    /// 不能像旧的“字符偏移 + 覆盖”逻辑那样隔一个丢一个。
    #[test]
    fn rebuild_chars_keeps_every_token() {
        let terms = vec![
            "全文".to_string(),
            "搜索".to_string(),
            "测试".to_string(),
            "文档".to_string(),
        ];
        let tokpos = vec![(0u32, 0u32), (1, 1), (2, 2), (3, 3)];
        let chars = super::rebuild_chars(&tokpos, &terms).expect("chars");
        let text: String = chars.into_iter().collect();
        assert_eq!(text, "全文搜索测试文档");
        // 乱序输入也按序号排好
        let shuffled = vec![(2u32, 2u32), (0, 0), (3, 3), (1, 1)];
        let chars = super::rebuild_chars(&shuffled, &terms).expect("chars");
        assert_eq!(chars.into_iter().collect::<String>(), "全文搜索测试文档");
    }

    #[test]
    fn fuzzy_variants_cover_pingqiao_and_qianhou() {
        use super::fuzzy_variants;
        assert!(fuzzy_variants("sou").contains(&"shou"), "sou↔shou");
        assert!(fuzzy_variants("shou").contains(&"sou"), "反向 shou↔sou");
        assert!(fuzzy_variants("zhang").contains(&"zang"), "zhang↔zang");
        assert!(fuzzy_variants("lin").contains(&"ling"), "lin↔ling");
        assert!(fuzzy_variants("fen").contains(&"feng"), "fen↔feng");
        assert!(fuzzy_variants("man").contains(&"mang"), "man↔mang");
        assert!(fuzzy_variants("ma").is_empty(), "精确音节无变体");
        assert!(fuzzy_variants("xyz").is_empty(), "非法串无变体");
    }
}
#[cfg(test)]
mod umlaut_tests {
    use super::*;

    /// ü 必须归一化成 ASCII 的 v，否则带 ü 的字拼音永远搜不到。
    ///
    /// 实测事故：索引侧 `pinyin_texts("绿证")` 返回 "lü zheng"，
    /// 而查询侧 `split_pinyin_query("lvzheng")` 只能切出 ["lv","zheng"]
    /// （用户键盘打不出 ü，且查询入口只接受 ASCII）→ 绿/女/吕/律 全族失效。
    #[test]
    fn full_pinyin_normalizes_umlaut_to_v() {
        // 末段 `lvzheng` 是 2 阶连写 n-gram（表达「相邻出现」，见 pinyin_texts）。
        assert_eq!(pinyin_texts("绿证").1, "lv zheng lvzheng");
        assert_eq!(pinyin_texts("女").1, "nv");
        for text in ["绿", "女", "吕", "律", "率", "旅", "铝", "略"] {
            let (_, full) = pinyin_texts(text);
            assert!(
                full.is_ascii(),
                "{text} 的拼音 {full:?} 含非 ASCII 字母（ü 未归一化）"
            );
        }
    }

    /// 查询侧与索引侧必须能对上：索引存什么，用户输入什么就能切出什么。
    #[test]
    fn query_syllables_match_index_tokens() {
        let (_, full) = pinyin_texts("绿证");
        let (heads, tail) = split_pinyin_query("lvzheng").expect("应能切分");
        let toks: Vec<&str> = full.split(' ').collect();
        for h in &heads {
            assert!(toks.contains(&h.as_str()), "{h} 不在索引 token {toks:?} 里");
        }
        assert!(tail.is_empty());
    }
}
