//! findx2 核心库：索引结构、查询解析、搜索引擎、持久化格式（平台无关）。

/// 统一进度日志：写 stderr，自动加 `[HH:MM:SS.mmm]` 本地时间戳前缀。
///
/// 之前各处用裸 `eprintln!`，没有时间，不利于排查「索引创建很慢、写盘耗时多少」的情况。
/// 注意：本宏走 stderr 而不是 tracing，是为了即便用户没有初始化 `tracing-subscriber`
/// 也能在控制台直接看到进度（CLI 默认就是这样）。
#[macro_export]
macro_rules! progress {
    ($($arg:tt)*) => {{
        ::std::eprintln!(
            "[{}] {}",
            $crate::log_now_local_short(),
            ::std::format_args!($($arg)*)
        );
    }};
}

/// 给 `progress!` 宏使用的本地时间字符串。也可用于其它地方的日志拼接。
pub fn log_now_local_short() -> impl std::fmt::Display {
    chrono::Local::now().format("%H:%M:%S%.3f")
}

pub mod alloc_col;
pub mod build_id;
pub mod checkpoint_fence;
pub mod error;
pub mod index;
pub mod lanes;
pub mod mem;
pub mod meta_overlay;
pub mod parent_wait;
pub mod persist;
pub mod persist_v6;
pub mod persist_tx;
mod persist_zst;
pub mod policy_io;
pub mod wal;

pub use findx2_policy as policy;

pub use persist::{
    exclude_sidecar_path, load_exclude_sidecar, load_index_bin, load_index_bin_with_progress,
    save_exclude_sidecar, save_index_bin, save_index_zst, write_index_bin, LoadPhase,
};
pub use persist_v6::{
    load_store_auto, v6_load, v6_save_full, v6_save_full_at, v6_try_commit, CommitBatch,
    CommitOutcome, V6Layout,
};
pub use persist_tx::{
    clear_persist_fault, generation_dir, generation_disk_bytes, has_published, published_path,
    read_published, set_persist_fault, take_clone_fallbacks, take_commit_physical_bytes,
    take_last_clone_error, PersistFault,
};
pub use wal::{
    pre_lengths, replay_frames_into_store, wal_append, wal_current_tip, wal_file_len,
    wal_read_from, wal_retain_from, wal_truncate_after, wal_truncate_tail_seq, PreLengths,
    ReplayOutcome, WalFrame, WalRead,
};

pub mod platform;
pub mod query;
pub mod search;
pub mod trigram;
pub mod usage;

pub use error::Error;
pub use alloc_col::AllocCol;
pub use index::{
    merge_index_stores, normalize_excluded_dir, FileEntry, IndexBuilder, IndexStore, Mutation,
    PolicyDelta, VolumeState,
};
pub use platform::{
    ChangeEvent, ChangeWatcher, CreateIfMissing, RawEntry, VolumeScanner, WatchCursor,
};
pub use query::{ParsedQuery, QueryParser, SortField};
pub use search::{BackfillProgress, ContentMatchMode, ContentSearch, HeartbeatBatch, HeartbeatOutcome, SearchEngine, SearchHit, SearchOptions, CONTENT_FAST_CAP, volume_key_for};
pub use trigram::{
    build_and_save as build_trigram_sidecar, load_pending_sidecar, pending_sidecar_path,
    save_pending_sidecar, tri_sidecar_path, TrigramIndex,
};

pub type Result<T> = std::result::Result<T, Error>;
