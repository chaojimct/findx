//! findx2 全文内容索引（M0 PoC）。
//!
//! 设计原则（见全文搜索报告）：
//! - 文件名索引保持自研不动；本 crate 是**独立内容倒排**，只通过
//!   `volume_id + frn` 与 `IndexStore` 做关联（Rename 零重抽，Delete 删 doc）。
//! - schema v1 冻结字段，升级走版本号 + 重建，不做在线迁移。

pub mod bulk;
pub mod build;
pub mod doctext;
pub mod error;
pub mod extract;
pub mod facts;
pub mod guard;
pub mod ifilter;
pub mod ifilter_pool;
pub mod index;
pub mod ocr;
pub mod office;
pub mod office_media;
pub mod office_pool;
pub mod pdf_boxes;
pub mod pdf_pool;
pub mod pinyin_aux;
pub mod sandbox;
pub mod snippet;
pub use pinyin_aux::{
    aux_dir_for, build_aux_from_index, plain_ascii, full_text, initials_text, open_aux, pinyin_texts,
    split_pinyin_query, AuxStats, AUX_FULL_SUFFIX, AUX_INITIALS_SUFFIX, CHUNK_SYLLABLES, DOC_SHARD,
    MAX_FULL_CHARS,
};

pub use build::{
    build_from_plan, build_from_store, build_vols, compiled_policy_for_store, doc_tag_names,
    plan_class, plan_range_from_store, prioritize_plan, sort_plan_by_lcn,
    sort_plan_for_locality, BuildConfig, BuildStats, ContentBuilder, PlanItem,
};
pub use error::{Error, ExtractReason};
pub use extract::{
    indexed_text_cap, set_indexed_text_cap, truncate_text, DEFAULT_INDEXED_TEXT_BYTES,
    extract_text, file_name_supported, index_kinds, is_rich_ext, kind_of_ext, lower_name_supported,
    max_bytes_for_ext, max_text_bytes, set_index_kinds, set_max_text_mb, should_extract,
    should_extract_known,
    ExtractMeta, ExtractedText, INDEX_ALL, INDEX_OFFICE, INDEX_PDF, INDEX_TEXT, MAX_EXTRACT_BYTES,
    MAX_RICH_BYTES, SUPPORTED_EXTENSIONS,
};
pub use facts::{ContentFlags, DocFacts, DocProps};
pub use index::{
    open_reader,
    content_dir_for, doc_count_readonly, doc_key, open_if_exists, open_or_create, schema_mismatch,
    ContentDocFlags, ContentFields, ContentHit, ContentIndex, DocMeta, MatchMode, SCHEMA_VERSION,
};

pub type Result<T> = std::result::Result<T, Error>;
