//! Windows：MFT 枚举（`FSCTL_ENUM_USN_DATA`）与 USN 增量。

#[cfg(windows)]
mod full_index_build;
mod bulk_read;
pub mod edge;
pub mod remote;
mod metadata_fill;
mod mft;
mod mft_extents;
mod mft_read;
mod nt_dir_query;
#[cfg(windows)]
mod open_by_id;
#[cfg(windows)]
mod usn;
#[cfg(windows)]
mod volumes;

#[cfg(windows)]
pub use full_index_build::{build_full_disk_index, metadata_is_complete, resolve_volume_list};
pub use bulk_read::{check_bulk_safe, file_frn_of_path, BulkMode, BulkOutcome, BulkReader};
pub use metadata_fill::{fill_metadata_by_id_pooled, MetaUpdate};
pub use mft::{scan_volume, scan_volume_fast, scan_volume_from_frn, MftScanner, SCAN_LIVE_ENTRIES};
pub use mft_extents::{file_lcn_map, open_file_by_id, FileIdOpener, scan_volume_extents};
pub use nt_dir_query::{fetch_dir_meta_batched, DirMetaRec};
#[cfg(windows)]
pub use usn::{
    ensure_usn_journal, get_volume_serial_number, is_path_enumerated_filesystem,
    mft_extent_count, query_journal_state, usn_watch_forever, volume_filesystem_name,
    volume_incurs_seek_penalty, UsnJournalWatcher, UsnResume, UsnState, UsnWatchMsg,
};
#[cfg(windows)]
pub use volumes::{enumerate_local_drive_letters, free_bytes, is_ssd, physical_disk_number};

#[cfg(windows)]
pub use nt_dir_query::DirMetadataReader;

#[cfg(windows)]
pub use open_by_id::metadata_terminal_counts;

mod ntfs_witness;
mod ntfs_namespace;
mod ntfs_identity;

#[cfg(windows)]
pub use ntfs_namespace::{
    is_retryable_namespace_error, NamespaceResolveError, NtfsUnlinkResolver,
};
#[cfg(windows)]
pub use ntfs_namespace::{DiagFileIdError, open_file_by_id_diagnostic_raw};
#[cfg(all(windows, test))]
pub(crate) use ntfs_namespace::inspect_identity_for_test;
