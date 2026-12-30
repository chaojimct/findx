//! JSON IPC 请求处理（命名管道与 Unix socket 共用）。

use std::sync::{Arc, Mutex, OnceLock, RwLock};

use findx2_core::{QueryParser, SearchEngine, SearchOptions};
use findx2_ipc::{IpcRequest, IpcResponse};

pub(crate) type EngineSlot = Arc<RwLock<Option<Arc<SearchEngine>>>>;

/// 在飞查询的取消注册表（P0-1）：`request_id != 0` 的 Search 登记一个 flag；
/// `SearchCancel{request_id}` 置位；扫描线程每 4096 条查一次，置位即 `Err(Cancelled)`。
/// 完成后（无论 Ok/Cancelled/Err）由 process_request 摘除；Cancel 先于完成到达只置位不摘除。
fn inflight_searches() -> &'static Mutex<std::collections::HashMap<u64, Arc<std::sync::atomic::AtomicBool>>> {
    static SLOT: OnceLock<Mutex<std::collections::HashMap<u64, Arc<std::sync::atomic::AtomicBool>>>> =
        OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn register_search(request_id: u64) -> Option<Arc<std::sync::atomic::AtomicBool>> {
    if request_id == 0 {
        return None;
    }
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    inflight_searches()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(request_id, flag.clone());
    Some(flag)
}

fn cancel_inflight_search(request_id: u64) {
    if request_id == 0 {
        return;
    }
    if let Some(flag) = inflight_searches()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&request_id)
    {
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // 未知/已完成 ID：幂等，无操作（调用方仍回 Cancelled 确认）。
}

fn unregister_search(request_id: u64) {
    if request_id == 0 {
        return;
    }
    inflight_searches()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&request_id);
}

/// `search_ipc` 的失败：取消单独成项（service 回 `Cancelled` 而非 Error，
/// GUI 凭此静默丢弃，不弹错）。`From<String>` 让 `?` 保持可用。
#[derive(Debug)]
pub(crate) enum SearchFail {
    Cancelled,
    Message(String),
}

impl From<String> for SearchFail {
    fn from(s: String) -> Self {
        SearchFail::Message(s)
    }
}

fn resident_index() -> &'static Mutex<Option<crate::everything_status::ResidentIndex>> {
    static SLOT: OnceLock<Mutex<Option<crate::everything_status::ResidentIndex>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

pub(crate) fn checkpoint_error_snapshot() -> Option<String> {
    #[cfg(windows)]
    { crate::run::last_persistence_error() }
    #[cfg(not(windows))]
    { None } // No receipt capability on this platform either; None does not imply durable.
}

#[cfg(windows)]
fn persistence_health_snapshot() -> (u64, Option<u64>) {
    crate::run::persistence_health_snapshot()
}

#[cfg(unix)]
fn persistence_health_snapshot() -> (u64, Option<u64>) {
    (0, None)
}

pub(crate) fn req_kind_label(r: &IpcRequest) -> &'static str {
    match r {
        IpcRequest::PrepareStop{..}|IpcRequest::CommitStop{..}|IpcRequest::CancelStop{..}|IpcRequest::CheckpointIdentity{..}=>"StopManagement",
        IpcRequest::UpgradeCapabilities { .. } => "UpgradeCapabilities",
        IpcRequest::UsageCapabilities => "UsageCapabilities",
        IpcRequest::UsageChildren { .. } => "UsageChildren",
        IpcRequest::Ping => "Ping",
        IpcRequest::Status => "Status",
        IpcRequest::Search { .. } => "Search",
        IpcRequest::SearchCancel { .. } => "SearchCancel",
        IpcRequest::ContentBuild { .. } => "ContentBuild",
        IpcRequest::ContentCancel => "ContentCancel",
        IpcRequest::OcrSet { .. } => "OcrSet",
        IpcRequest::OcrRemove => "OcrRemove",
        IpcRequest::ArchiveSet { .. } => "ArchiveSet",
        IpcRequest::ArchiveBuild { .. } => "ArchiveBuild",
        IpcRequest::RecordOpen { .. } => "RecordOpen",
        IpcRequest::ContentSnippets { .. } => "ContentSnippets",
        IpcRequest::ContentSnippetsAll { .. } => "ContentSnippetsAll",
        IpcRequest::ContentPdfBoxes { .. } => "ContentPdfBoxes",
        IpcRequest::ContentImageBoxes { .. } => "ContentImageBoxes",
        IpcRequest::ContentPdfHitPages { .. } => "ContentPdfHitPages",
        IpcRequest::ContentFullText { .. } => "ContentFullText",
        IpcRequest::PolicyGet => "PolicyGet",
        IpcRequest::PolicySet { .. } => "PolicySet",
        IpcRequest::PolicyTest { .. } => "PolicyTest",
    }
}

pub(crate) fn process_request(slot: &EngineSlot, req: IpcRequest) -> IpcResponse {
    process_request_with_caller(slot, req, None)
}

/// X8：带调用者令牌的请求分发；内容类请求按 `AccessCheck` 过滤无读权限文件的文本回显。
/// `caller == None` 表示进程内/旧路径不附加限制；命名管道会话总是在内容请求上传入
/// 捕获到的 token（捕获失败时传 `CallerToken::deny_all()`）。
pub(crate) fn process_request_with_caller(
    slot: &EngineSlot,
    req: IpcRequest,
    caller: Option<&crate::caller_access::CallerToken>,
) -> IpcResponse {
    // 状态轮询不算“使用中”：GUI 会每隔几秒查 Status，如果这也会 touch，
    // idle_trim 永远不会触发，mmap 索引页会一直挂在进程工作集里（Argus 看起来 1GB+）。
    if !matches!(
        req_kind_label(&req),
        "Status" | "Ping" | "UsageCapabilities" | "PolicyGet"
    ) {
        crate::idle_trim::touch();
    }
    let engine = slot.read().ok().and_then(|g| g.clone());
    match (req, engine) {
        (IpcRequest::PrepareStop{..}|IpcRequest::CommitStop{..}|IpcRequest::CancelStop{..}|IpcRequest::CheckpointIdentity{..},_)=>IpcResponse::Error{message:"requires authenticated elevated Windows pipe transport".into()},
        (IpcRequest::UpgradeCapabilities { protocol_version: 1 }, engine) => IpcResponse::UpgradeCapabilitiesResult {
            protocol_version: 1,
            durable_prepare: false,
            runtime_error: engine.as_deref().and_then(crate::runtime_lifecycle::error_snapshot),
            last_checkpoint_error: checkpoint_error_snapshot(),
            reason: "protocol1 never authorizes service stop; protocol2 requires authenticated elevated Windows transport and a live prepare actor".into(),
        },
        (IpcRequest::UpgradeCapabilities { .. }, _) => IpcResponse::Error {
            message: "unsupported durable-upgrade protocol version; refuse before service stop".into(),
        },
        (IpcRequest::UsageCapabilities, Some(eng)) => {
            match crate::usage_lifecycle::request(&eng) {
                crate::usage_lifecycle::State::Ready => IpcResponse::UsageCapabilitiesResult {
                    logical_tree: 1,
                    allocated: false,
                    reason: None,
                },
                crate::usage_lifecycle::State::Initializing => IpcResponse::UsageCapabilitiesResult {
                    logical_tree: 0,
                    allocated: false,
                    reason: Some("占用统计正在初始化，请稍候…".into()),
                },
                crate::usage_lifecycle::State::Unavailable(error) => IpcResponse::UsageCapabilitiesResult {
                    logical_tree: 0,
                    allocated: false,
                    reason: Some(error),
                },
            }
        }
        (IpcRequest::UsageCapabilities, None) => IpcResponse::UsageCapabilitiesResult {
            logical_tree: 0,
            allocated: false,
            reason: Some("索引加载中，占用统计尚未初始化".into()),
        },
        (
            IpcRequest::UsageChildren {
                path,
                expected,
                after,
                max_bytes,
            },
            Some(eng),
        ) => {
            if !eng.usage_available() {
                match crate::usage_lifecycle::request(&eng) {
                    crate::usage_lifecycle::State::Ready => {}
                    crate::usage_lifecycle::State::Initializing => {
                        return IpcResponse::Error {
                            message: "占用统计正在初始化，请稍候…".into(),
                        };
                    }
                    crate::usage_lifecycle::State::Unavailable(error) => {
                        return IpcResponse::Error { message: error };
                    }
                }
            }
            match eng.usage_page(&path, expected, after, max_bytes) {
            Ok(p) => {
                let item = |n: findx2_core::usage::UsageItem| findx2_ipc::UsageItemDto {
                    id: n.id,
                    name: n.name,
                    directory: n.directory,
                    logical: n.logical,
                    files: n.files,
                    directories: n.directories,
                    unknown: n.unknown,
                    // v7 索引带 `allocated`（建库时从 `$DATA` 非驻留属性 `+0x28` /
                    // `FILE_ID_EXTD_DIR_INFO.AllocationSize` 取），磁盘清理建议直接用它，
                    // 不再需要逐文件 `GetCompressedFileSizeW` 物理扫描。
                    // `None` = 该项物理口径未覆盖（v5/v6 老库，或后代部分缺失）。
                    allocated: n.allocated,
                };
                IpcResponse::UsageChildrenResult {
                    page: findx2_ipc::UsagePageDto {
                        epoch: p.epoch,
                        generation: p.generation,
                        root: item(p.root),
                        children: p.children.into_iter().map(item).collect(),
                        next: p.next,
                        resident_bytes: p.resident_bytes,
                        watch_error: crate::watch_health::watch_error_summary(),
                        metadata_error: eng.backfill_error_snapshot(),
                        state: format!(
                            "{}; watch={}",
                            p.state,
                            crate::watch_health::watch_error_summary().unwrap_or_else(|| {
                                "no reported error (not proof of metadata freshness)".into()
                            })
                        ),
                    },
                }
            }
            Err(message) => IpcResponse::Error { message },
            }
        }
        (IpcRequest::UsageChildren { .. }, None) => IpcResponse::Error {
            message: "index loading; usage initializing".into(),
        },
        (IpcRequest::Ping, _) => IpcResponse::Pong,
        (IpcRequest::Status, None) => {
            // 只取一次快照：分三次取可能在两帧之间跨越阶段切换，导致同一响应里的
            // 阶段名与阶段序号对不上。
            let l = crate::load_state::snapshot();
            let oc = crate::ocr_component::status();
            let ar = crate::archive_index::status();
            IpcResponse::StatusResult {
                entry_count: 0,
                dir_count: 0,
                last_usn: 0,
                journal_id: 0,
                volume_letter: None,
                healthy: false,
                metadata_ready: false,
                backfill_done: 0,
                backfill_total: 0,
                backfill_scanned_dirs: None,
                backfill_total_dirs: None,
                loading: true,
                loading_stage: l.as_ref().map(|s| crate::load_state::progress_line_of(s)),
                loading_elapsed_secs: l.as_ref().map(|s| s.started.elapsed().as_secs()),
                loading_phase_done: l.as_ref().map(|s| s.phases_done),
                loading_phase_total: l.as_ref().map(|s| s.phases_total),
                watch_error: crate::watch_health::watch_error_summary(),
                backfill_error: None,
                tombstone_count: None,
                indexed_drive_mask: 0,
                wal_bytes: 0,
                last_fold_secs_ago: None,
                // 索引还没加载：内容状态未知（GUI 按缺省/未知处理）。
                content_state: String::new(),
                content_docs: 0,
                content_bytes: 0,
                content_scanned: 0,
                content_extracted: 0,
                content_skipped: 0,
                content_failed: 0,
                content_error: None,
                content_detail: String::new(),
                content_entry_total: 0,
                rebuild_failures: 0,
                content_dir: String::new(),
                content_aux_ini_docs: 0,
                content_aux_ini_bytes: 0,
                content_aux_full_docs: 0,
                content_aux_full_bytes: 0,
                ocr_enabled: oc.enabled,
                ocr_state: oc.state.to_string(),
                ocr_detail: oc.detail,
                ocr_progress: oc.progress,
                ocr_bytes: oc.downloaded,
                ocr_total: oc.total,
                ocr_version: oc.version,
                archive_enabled: ar.enabled,
                archive_state: ar.state.to_string(),
                archive_docs: ar.docs,
                archive_archives: ar.archives,
                archive_failed: ar.failed,
                archive_detail: ar.detail,
                archive_error: ar.error,
            }
        }
        (IpcRequest::Search { .. }, None) => IpcResponse::Error {
            message: "索引加载中，请稍候…".into(),
        },
        (
            IpcRequest::Search {
                query,
                pinyin,
                limit,
                offset,
                pinyin_initials,
                pinyin_full,
                request_id,
                session_id,
            },
            Some(eng),
        ) => {
            let flag = register_search(request_id);
            // S4 SearchGuard：交互搜索活跃期间，内容索引在批边界/文件边界让路；
            // RAII 保证错误/提前返回路径也会归还计数。
            let _search_activity = crate::content_index::SearchActivity::enter();
            // 压缩包条目命中排在全部文件命中之后：先取 [0, offset+limit) 的文件命中前缀，
            // 再由 merge_archive_page 按合并序列切出当前页（limit=0 时保持旧的第一页行为）。
            let fetch_limit = if limit == 0 {
                limit
            } else {
                offset.saturating_add(limit)
            };
            let fetch_offset = if limit == 0 { offset } else { 0 };
            let outcome = search_ipc(
                &eng,
                &query,
                pinyin,
                fetch_limit,
                fetch_offset,
                pinyin_initials,
                pinyin_full,
                request_id,
                session_id,
                flag.as_deref(),
            );
            unregister_search(request_id);
            match outcome {
                Ok((hits, total, elapsed_ms)) => {
                    let (hits, total) =
                        merge_archive_page(&eng, &query, hits, total, offset, limit);
                    IpcResponse::SearchResult {
                        hits,
                        total,
                        elapsed_ms,
                        request_id,
                    }
                }
                Err(SearchFail::Cancelled) => IpcResponse::Cancelled { request_id },
                Err(SearchFail::Message(message)) => IpcResponse::Error { message },
            }
        }
        (IpcRequest::SearchCancel { request_id }, _) => {
            cancel_inflight_search(request_id);
            IpcResponse::Cancelled { request_id }
        }
        (IpcRequest::PolicyGet, Some(eng)) => IpcResponse::Policy {
            policy: eng.index_store().policy.clone(),
        },
        (IpcRequest::PolicyGet, None) => IpcResponse::Error {
            message: "索引尚未加载".into(),
        },
        (IpcRequest::PolicySet { policy }, Some(eng)) => {
            let mut policy = policy;
            policy.revision = policy.revision.saturating_add(1);
            // 阶段计时：策略复核（1425 万条目）与边车写入是两个数量级完全不同的开销，
            // 出问题时要能直接从日志分清是哪一段，别再靠猜。
            let t_apply = std::time::Instant::now();
            match eng.update_policy(policy.clone()) {
                Ok(delta) => {
                    let apply_ms = t_apply.elapsed().as_millis();
                    let t_sidecar = std::time::Instant::now();
                    if let Some(index) = crate::rebuild_health::current_index_path() {
                        if let Err(e) = findx2_core::policy_io::save(&index, &policy) {
                            tracing::warn!("排除策略边车写入失败：{e}");
                        }
                        let excluded_count = eng.index_store().policy_excluded.len();
                        findx2_core::policy_io::mark_applied(&index, &policy, excluded_count);
                    }
                    let sidecar_ms = t_sidecar.elapsed().as_millis();
                    tracing::info!(
                        revision = policy.revision,
                        rules = policy.rules.len(),
                        apply_ms,
                        sidecar_ms,
                        file_excl = delta.file_excluded.len(),
                        file_incl = delta.file_included.len(),
                        content_excl = delta.content_excluded.len(),
                        content_incl = delta.content_included.len(),
                        archive_excl = delta.archive_excluded.len(),
                        archive_incl = delta.archive_included.len(),
                        "policy_set 完成"
                    );
                    crate::content_index::spawn_policy_delta(eng.clone(), delta.clone());
                    if !delta.archive_excluded.is_empty() || !delta.archive_included.is_empty() {
                        crate::archive_index::on_policy_changed();
                    }
                    IpcResponse::Policy { policy }
                }
                Err(message) => IpcResponse::Error { message },
            }
        }
        (IpcRequest::PolicySet { .. }, None) => IpcResponse::Error {
            message: "索引尚未加载".into(),
        },
        (IpcRequest::PolicyTest { path }, Some(eng)) => {
            let g = eng.index_store();
            match g.compile_policy() {
                Ok(compiled) => IpcResponse::PolicyTest {
                    matches: compiled.match_details(&path, false),
                    file_index: compiled.is_excluded(&path, findx2_policy::Scope::FileIndex),
                    content: compiled.is_excluded(&path, findx2_policy::Scope::Content),
                    archive: compiled.is_excluded(&path, findx2_policy::Scope::Archive),
                },
                Err(message) => IpcResponse::Error { message },
            }
        }
        (IpcRequest::PolicyTest { .. }, None) => IpcResponse::Error {
            message: "索引尚未加载".into(),
        },
        (IpcRequest::Status, Some(eng)) => {
            let backfill = eng.backfill_progress_snapshot();
            let backfill_error = eng.backfill_error_snapshot();
            // 自动重建期间引擎仍可搜索；用加载阶段文案告诉 GUI“正在重建索引”。
            let rebuild = crate::load_state::snapshot();
            let rebuild_stage = crate::load_state::rebuild_progress_line()
                .or_else(|| rebuild.as_ref().map(crate::load_state::progress_line_of));
            match eng.try_index_store() {
                Some(g) => {
                    let cs = crate::content_index::status_snapshot();
                    let oc = crate::ocr_component::status();
                    let ar = crate::archive_index::status();
                    let vol = g.volumes.first();
                    let (backfill_done, backfill_total) = if g.metadata_ready {
                        (0u64, 0u64)
                    } else {
                        backfill
                    };
                    let (backfill_scanned_dirs, backfill_total_dirs) = {
                        let (scanned, total) = eng.backfill_scan_snapshot();
                        if total == 0 { (None, None) } else { (Some(scanned), Some(total)) }
                    };
                    let volume_letter = vol
                        .filter(|v| v.volume_letter != 0)
                        .map(|v| v.volume_letter as char);
                    let drive_mask = crate::everything_status::drive_mask_from_letters(
                        g.volumes.iter().map(|v| v.volume_letter),
                    );
                    *resident_index().lock().unwrap_or_else(|e| e.into_inner()) = Some(crate::everything_status::ResidentIndex {
                        entry_count: g.entry_count() as u64,
                        dir_count: g.dirs.len() as u64,
                        last_usn: vol.map(|v| v.last_usn).unwrap_or(0),
                        journal_id: vol.map(|v| v.usn_journal_id).unwrap_or(0),
                        volume_letter,
                        metadata_ready: g.metadata_ready,
                        tombstone_count: g.deleted.len() as u64,
                        drive_mask,
                    });
                    let (wal_bytes, last_fold_secs_ago) = persistence_health_snapshot();
                    IpcResponse::StatusResult {
                        entry_count: g.entry_count() as u64,
                        dir_count: g.dirs.len() as u64,
                        last_usn: vol.map(|v| v.last_usn).unwrap_or(0),
                        journal_id: vol.map(|v| v.usn_journal_id).unwrap_or(0),
                        volume_letter,
                        healthy: crate::watch_health::watch_error_summary().is_none(),
                        metadata_ready: g.metadata_ready,
                        backfill_done,
                        backfill_total,
                        backfill_scanned_dirs,
                        backfill_total_dirs,
                        loading: rebuild.is_some(),
                        loading_stage: rebuild_stage,
                        loading_elapsed_secs: rebuild.as_ref().map(|s| s.started.elapsed().as_secs()),
                        loading_phase_done: rebuild.as_ref().map(|s| s.phases_done),
                        loading_phase_total: rebuild.as_ref().map(|s| s.phases_total),
                        watch_error: crate::watch_health::watch_error_summary(),
                        backfill_error: if g.metadata_ready {
                            None
                        } else {
                            backfill_error
                        },
                        tombstone_count: Some(g.deleted.len() as u64),
                        indexed_drive_mask: drive_mask,
                        wal_bytes,
                        last_fold_secs_ago,
                        content_state: cs.state.to_string(),
                        content_docs: cs.docs,
                        content_bytes: cs.bytes,
                        content_scanned: cs.scanned,
                        content_extracted: cs.extracted,
                        content_skipped: cs.skipped,
                        content_failed: cs.failed,
                        content_error: cs.error,
                        content_detail: cs.detail,
                        content_entry_total: cs.entry_total,
                        rebuild_failures: crate::rebuild_health::failures_for_letter(volume_letter),
                        content_dir: cs.content_dir.clone(),
                        content_aux_ini_docs: cs.aux_ini_docs,
                        content_aux_ini_bytes: cs.aux_ini_bytes,
                        content_aux_full_docs: cs.aux_full_docs,
                        content_aux_full_bytes: cs.aux_full_bytes,
                        ocr_enabled: oc.enabled,
                        ocr_state: oc.state.to_string(),
                        ocr_detail: oc.detail,
                        ocr_progress: oc.progress,
                        ocr_bytes: oc.downloaded,
                        ocr_total: oc.total,
                        ocr_version: oc.version,
                        archive_enabled: ar.enabled,
                        archive_state: ar.state.to_string(),
                        archive_docs: ar.docs,
                        archive_archives: ar.archives,
                        archive_failed: ar.failed,
                        archive_detail: ar.detail,
                        archive_error: ar.error,
                    }
                }
                None => {
                    let watch_error = crate::watch_health::watch_error_summary();
                    let locked = crate::everything_status::status_when_index_locked(
                        resident_index().lock().unwrap_or_else(|e| e.into_inner()).as_ref(),
                        backfill.0,
                        backfill.1,
                        watch_error.is_none(),
                    );
                    let l = crate::load_state::snapshot();
                    let loading_now = locked.loading || l.is_some();
                    // WAL depth doesn't need the store lock; report it even on the fallback path.
                    let (wal_bytes, last_fold_secs_ago) = persistence_health_snapshot();
                    let cs = crate::content_index::status_snapshot();
                    let oc = crate::ocr_component::status();
                    let ar = crate::archive_index::status();
                    IpcResponse::StatusResult {
                        entry_count: locked.entry_count,
                        dir_count: locked.dir_count,
                        last_usn: locked.last_usn,
                        journal_id: locked.journal_id,
                        volume_letter: locked.volume_letter,
                        healthy: locked.healthy,
                        metadata_ready: locked.metadata_ready,
                        backfill_done: locked.backfill_done,
                        backfill_total: locked.backfill_total,
                        backfill_scanned_dirs: {
                            let (scanned, total) = eng.backfill_scan_snapshot();
                            if total == 0 { None } else { Some(scanned) }
                        },
                        backfill_total_dirs: {
                            let (_, total) = eng.backfill_scan_snapshot();
                            if total == 0 { None } else { Some(total) }
                        },
                        loading: loading_now,
                        loading_stage: if loading_now { crate::load_state::rebuild_progress_line().or_else(|| l.as_ref().map(|s| crate::load_state::progress_line_of(s))) } else { None },
                        loading_elapsed_secs: if loading_now { l.as_ref().map(|s| s.started.elapsed().as_secs()) } else { None },
                        loading_phase_done: if loading_now { l.as_ref().map(|s| s.phases_done) } else { None },
                        loading_phase_total: if loading_now { l.as_ref().map(|s| s.phases_total) } else { None },
                        watch_error,
                        backfill_error,
                        tombstone_count: locked.tombstone_count,
                        indexed_drive_mask: locked.drive_mask,
                        wal_bytes,
                        last_fold_secs_ago,
                        content_state: cs.state.to_string(),
                        content_docs: cs.docs,
                        content_bytes: cs.bytes,
                        content_scanned: cs.scanned,
                        content_extracted: cs.extracted,
                        content_skipped: cs.skipped,
                        content_failed: cs.failed,
                        content_error: cs.error,
                        content_detail: cs.detail,
                        content_entry_total: cs.entry_total,
                        rebuild_failures: crate::rebuild_health::failures_for_letter(locked.volume_letter),
                        content_dir: cs.content_dir.clone(),
                        content_aux_ini_docs: cs.aux_ini_docs,
                        content_aux_ini_bytes: cs.aux_ini_bytes,
                        content_aux_full_docs: cs.aux_full_docs,
                        content_aux_full_bytes: cs.aux_full_bytes,
                        ocr_enabled: oc.enabled,
                        ocr_state: oc.state.to_string(),
                        ocr_detail: oc.detail,
                        ocr_progress: oc.progress,
                        ocr_bytes: oc.downloaded,
                        ocr_total: oc.total,
                        ocr_version: oc.version,
                        archive_enabled: ar.enabled,
                        archive_state: ar.state.to_string(),
                        archive_docs: ar.docs,
                        archive_archives: ar.archives,
                        archive_failed: ar.failed,
                        archive_detail: ar.detail,
                        archive_error: ar.error,
                    }
                }
            }
        }
        (
            IpcRequest::ContentBuild {
                rebuild,
                max_file_mb,
                index_kinds,
                ocr_only,
            },
            _,
        ) => {
            let result = if ocr_only {
                crate::content_index::start_ocr_backfill()
            } else {
                crate::content_index::start_build(rebuild, max_file_mb, index_kinds)
            };
            match result {
                Ok(_) => IpcResponse::Pong,
                Err(message) => IpcResponse::Error { message },
            }
        }
        (IpcRequest::OcrSet { enabled }, _) => {
            match crate::ocr_component::set_enabled(enabled) {
                Ok(_) => IpcResponse::Pong,
                Err(message) => IpcResponse::Error { message },
            }
        }
        (IpcRequest::OcrRemove, _) => match crate::ocr_component::remove() {
            Ok(_) => IpcResponse::Pong,
            Err(message) => IpcResponse::Error { message },
        },
        (IpcRequest::ArchiveSet { enabled }, _) => {
            match crate::archive_index::set_enabled(enabled) {
                Ok(_) => IpcResponse::Pong,
                Err(message) => IpcResponse::Error { message },
            }
        }
        (IpcRequest::ArchiveBuild { rebuild }, _) => {
            match crate::archive_index::start_build(rebuild) {
                Ok(_) => IpcResponse::Pong,
                Err(message) => IpcResponse::Error { message },
            }
        }
        (IpcRequest::ContentCancel, _) => {
            // 幂等：无构建在跑也是 Pong，GUI 只管轮询 Status 看状态。
            crate::content_index::cancel_build();
            IpcResponse::Pong
        }
        (IpcRequest::RecordOpen { path }, _) => {
            // P1-D：上报打开成功即累计落盘；best-effort，恒回 Pong。
            crate::launch_hist::record_open(&path);
            IpcResponse::Pong
        }
        (IpcRequest::ContentSnippets { query, entry_indices, window }, Some(eng)) => {
            let _search_activity = crate::content_index::SearchActivity::enter();
            // 按需补摘要（选中行场景一次 1 个）：截断防刷，无摘要行缺席。
            // query 取原文，service 侧自行提取 content: 取值（与 Search 一致）。
            const SNIPPET_FETCH_CAP: usize = 64;
            let idxs: Vec<u32> = entry_indices
                .into_iter()
                .take(SNIPPET_FETCH_CAP)
                .filter(|idx| caller_allows_entry(&eng, caller, *idx))
                .collect();
            match QueryParser::parse(&query) {
                Ok(pq) => {
                    let needles = content_needles(&pq);
                    if needles.is_empty() {
                        IpcResponse::ContentSnippets { snippets: vec![] }
                    } else {
                        let map = crate::content_index::snippets_for(
                            &eng,
                            &needles.join(" "),
                            &idxs,
                            SNIPPET_FETCH_CAP,
                            window,
                        );
                        IpcResponse::ContentSnippets {
                            snippets: map
                                .into_iter()
                                .map(|(entry_idx, (html, total, window_used))| {
                                    findx2_ipc::ContentSnippetDto {
                                        entry_idx,
                                        html,
                                        window: window_used,
                                        total: total as u32,
                                    }
                                })
                                .collect(),
                        }
                    }
                }
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            }
        }
        (IpcRequest::ContentSnippets { .. }, None) => IpcResponse::Error {
            message: "索引加载中，请稍候…".into(),
        },
        (
            IpcRequest::ContentSnippetsAll {
                query,
                entry_index,
                cap,
            },
            Some(eng),
        ) => {
            let _search_activity = crate::content_index::SearchActivity::enter();
            // 编号命中列表：单文档全窗一次回读（cap 钳制，逐窗 DTO 复用展示）。
            if !caller_allows_entry(&eng, caller, entry_index) {
                return IpcResponse::ContentSnippets { snippets: vec![] };
            }
            let cap = cap.min(crate::content_index::SNIPPET_ALL_CAP).max(1);
            match QueryParser::parse(&query) {
                Ok(pq) => {
                    let needles = content_needles(&pq);
                    if needles.is_empty() {
                        IpcResponse::ContentSnippets { snippets: vec![] }
                    } else {
                        let snippets = crate::content_index::snippets_all_for(
                            &eng,
                            &needles.join(" "),
                            entry_index,
                            cap,
                        )
                        .map(|(windows, total)| {
                            windows
                                .into_iter()
                                .map(|(window, html)| findx2_ipc::ContentSnippetDto {
                                    entry_idx: entry_index,
                                    html,
                                    window,
                                    total: total as u32,
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                        IpcResponse::ContentSnippets { snippets }
                    }
                }
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            }
        }
        (IpcRequest::ContentSnippetsAll { .. }, None) => IpcResponse::Error {
            message: "索引加载中，请稍候…".into(),
        },
        (
            IpcRequest::ContentPdfBoxes {
                query,
                entry_index,
                page,
            },
            Some(eng),
        ) => {
            let _search_activity = crate::content_index::SearchActivity::enter();
            if !caller_allows_entry(&eng, caller, entry_index) {
                return IpcResponse::ContentPdfBoxes {
                    rects: Vec::new(),
                    page_w: 0.0,
                    page_h: 0.0,
                };
            }
            match QueryParser::parse(&query) {
            Ok(pq) => {
                let needles: Vec<String> =
                    content_needles(&pq).into_iter().map(str::to_string).collect();
                match crate::content_index::pdf_boxes_for(&eng, &needles, entry_index, page) {
                    Some((rects, page_w, page_h)) => IpcResponse::ContentPdfBoxes {
                        rects,
                        page_w,
                        page_h,
                    },
                    None => IpcResponse::ContentPdfBoxes {
                        rects: Vec::new(),
                        page_w: 0.0,
                        page_h: 0.0,
                    },
                }
            }
            Err(_) => IpcResponse::ContentPdfBoxes {
                rects: Vec::new(),
                page_w: 0.0,
                page_h: 0.0,
            },
            }
        }
        (IpcRequest::ContentPdfHitPages { query, entry_index }, Some(eng)) => {
            let _search_activity = crate::content_index::SearchActivity::enter();
            if !caller_allows_entry(&eng, caller, entry_index) {
                return IpcResponse::ContentPdfHitPages { pages: Vec::new() };
            }
            let pages = crate::content_index::pdf_hit_pages_for(&eng, &query, entry_index);
            IpcResponse::ContentPdfHitPages { pages }
        }
        (IpcRequest::ContentPdfHitPages { .. }, None) => {
            IpcResponse::ContentPdfHitPages { pages: Vec::new() }
        }
        (IpcRequest::ContentPdfBoxes { .. }, None) => IpcResponse::ContentPdfBoxes {
            rects: Vec::new(),
            page_w: 0.0,
            page_h: 0.0,
        },
        (
            IpcRequest::ContentImageBoxes {
                query,
                entry_index,
            },
            Some(eng),
        ) => {
            let _search_activity = crate::content_index::SearchActivity::enter();
            if !caller_allows_entry(&eng, caller, entry_index) {
                return IpcResponse::ContentImageBoxes { rects: Vec::new() };
            }
            match QueryParser::parse(&query) {
            Ok(pq) => {
                let needles: Vec<String> =
                    content_needles(&pq).into_iter().map(str::to_string).collect();
                IpcResponse::ContentImageBoxes {
                    rects: crate::content_index::image_boxes_for(&eng, &needles, entry_index)
                        .unwrap_or_default(),
                }
            }
            Err(_) => IpcResponse::ContentImageBoxes { rects: Vec::new() },
            }
        }
        (IpcRequest::ContentImageBoxes { .. }, None) => {
            IpcResponse::ContentImageBoxes { rects: Vec::new() }
        }
        (
            IpcRequest::ContentFullText {
                query,
                entry_index,
            },
            Some(eng),
        ) => {
            let _search_activity = crate::content_index::SearchActivity::enter();
            if !caller_allows_entry(&eng, caller, entry_index) {
                return IpcResponse::ContentFullText {
                    text: String::new(),
                    spans: Vec::new(),
                    total: 0,
                    truncated: false,
                };
            }
            match QueryParser::parse(&query) {
                Ok(pq) => {
                    let needles = content_needles(&pq);
                    if needles.is_empty() {
                        IpcResponse::ContentFullText {
                            text: String::new(),
                            spans: Vec::new(),
                            total: 0,
                            truncated: false,
                        }
                    } else {
                        match crate::content_index::full_text_for(
                            &eng,
                            &needles.join(" "),
                            entry_index,
                        ) {
                            Some((text, spans, total, truncated)) => {
                                IpcResponse::ContentFullText {
                                    text,
                                    spans,
                                    total,
                                    truncated,
                                }
                            }
                            None => IpcResponse::ContentFullText {
                                text: String::new(),
                                spans: Vec::new(),
                                total: 0,
                                truncated: false,
                            },
                        }
                    }
                }
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            }
        }
        (IpcRequest::ContentFullText { .. }, None) => IpcResponse::Error {
            message: "索引加载中，请稍候…".into(),
        },
    }
}

/// 各分支的 `content:`/`utf8content:` 取值（主分支 + 顶层 `|` OR 分支）。
/// X8：检查调用者 token 是否可读取该条目对应的文件；无 caller 表示进程内不限制。
fn caller_allows_entry(
    eng: &findx2_core::SearchEngine,
    caller: Option<&crate::caller_access::CallerToken>,
    entry_index: u32,
) -> bool {
    let Some(token) = caller else { return true };
    let store = eng.index_store();
    let Some(entry) = store.entries.get(entry_index as usize) else {
        return false;
    };
    let _ = entry;
    let path = store.entry_display_path(entry_index as usize).unwrap_or_default();
    !path.is_empty() && token.allows_path(&path)
}
/// snippet 分词与拼音打标只看这些，不看整串 query（操作符名本身不是关键词）。
fn content_needles(pq: &findx2_core::ParsedQuery) -> Vec<&str> {
    let mut out = Vec::new();
    for q in std::iter::once(pq).chain(pq.or_branches.iter()) {
        if let Some(s) = q.content_substring.as_ref() {
            out.push(s.as_str());
        }
        if let Some(s) = q.utf8content_substring.as_ref() {
            out.push(s.as_str());
        }
    }
    out
}

pub(crate) fn search_ipc(
    engine: &SearchEngine,
    query: &str,
    pinyin: bool,
    limit_override: usize,
    offset: usize,
    pinyin_initials: bool,
    pinyin_full: bool,
    _request_id: u64,
    session_id: u64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> std::result::Result<(Vec<findx2_ipc::SearchHitDto>, u32, u32), SearchFail> {
    let started = std::time::Instant::now();
    let t_parse = std::time::Instant::now();
    let pq = QueryParser::parse(query).map_err(|e| e.to_string())?;
    let lim = if limit_override == 0 {
        pq.limit as usize
    } else {
        limit_override
    };
    let parse_ms = t_parse.elapsed().as_micros() as u64;
    let t_search = std::time::Instant::now();
    findx2_core::search::qphase::reset();
    let (hits, total) = engine
        .search_paged(
            query,
            &pq,
            &SearchOptions {
                allow_pinyin: pinyin,
                content: crate::content_index::content_opt_with(pinyin_initials, pinyin_full),
                // 启动历史加权：默认排序时把打开过的文件提到前面（core 侧判定口径）。
                launch_path_scores: {
                    let scores = crate::launch_hist::path_scores();
                    if scores.is_empty() {
                        None
                    } else {
                        Some(std::sync::Arc::new(scores))
                    }
                },
                ..Default::default()
            },
            offset,
            lim,
            cancel,
            session_id.ne(&0).then_some(session_id),
        )
        .map_err(|e| match e {
            findx2_core::Error::Cancelled => SearchFail::Cancelled,
            other => SearchFail::Message(other.to_string()),
        })?;
    let search_us = t_search.elapsed().as_micros() as u64;
    let t_format = std::time::Instant::now();
    let mut dtos: Vec<findx2_ipc::SearchHitDto> = hits
        .iter()
        .map(|h| {
            findx2_ipc::SearchHitDto {
                entry_idx: h.entry_idx,
                name: h.name.clone(),
                path: h.path.clone(),
                size: h.size,

                mtime: h.mtime,
                is_directory: h.is_directory,
                name_highlight: h.name_highlight.clone(),
                snippet: String::new(),
                pinyin_hit: false,
                snippet_window: 0,
                snippet_total: 0,
                ..Default::default()
            }
        })
        .collect();
    // 含 content: 谓词时给当页前 N 个填 snippet（有界成本，超出的行后面懒取）。
    // 拼音辅库命中同时打标（GUI 显示“拼”徽标；主库直命中不标）。
    // 注意：只取各分支的 content: 取值做分词/打标，不拿整串 query
    // （否则操作符名 `content` 本身会被当关键词高亮，见 content:machuntian 误标）。
    let needles = content_needles(&pq);
    let mut snip_ms: u64 = 0;
    let mut aux_ms: u64 = 0;
    if !needles.is_empty() {
        // 徽标判定集只需覆盖当页行（`pinyin_hit` 只打在返回的 dtos 上）：
        // 按 `hits.len()` 取 TopDocs，与合并查询同量级（百级），毫秒级完成。
        // 此前传 `CONTENT_FAST_CAP`（5 万）做 5 万级 TopDocs + 全量 stored 回读，
        // 短拼音串（如 `mct`）首命中即数秒、稍有负载即超 GUI 15 秒超时 → 大面积「搜索失败」。
        // 合并查询已按同量级 limit 顺手喂过打标缓存，多数情况此处直接命中缓存、零查询。
        let aux_limit = hits.len().max(1);
        let t_aux = std::time::Instant::now();
        for needle in &needles {
            if needle.is_ascii() && (pinyin_initials || pinyin_full) {
                let aux_set = crate::content_index::aux_pinyin_keys(
                    needle,
                    pinyin_initials,
                    pinyin_full,
                    aux_limit,
                );
                if !aux_set.is_empty() {
                    // entry_idx → (volume_key, frn)，与 snippets_for 同一映射。
                    let g = engine.index_store();
                    for (h, dto) in hits.iter().zip(dtos.iter_mut()) {
                        let frn = match g.frns.get(h.entry_idx as usize).copied() {
                            Some(f) => f,
                            None => continue,
                        };
                        let mut key: Option<(String, u64)> = None;
                        for (slot, vol) in g.volumes.iter().enumerate() {
                            if g.frn_to_entry.get_scoped(frn, slot as u32) == Some(h.entry_idx) {
                                key = Some((
                                    findx2_core::volume_key_for(&vol.volume_id, slot),
                                    frn,
                                ));
                                break;
                            }
                        }
                        if key.is_some_and(|k| aux_set.contains(&k)) {
                            dto.pinyin_hit = true;
                        }
                    }
                }
            }
        }
        aux_ms = t_aux.elapsed().as_millis() as u64;
        let needle_text = needles.join(" ");
        let idxs: Vec<u32> = hits.iter().map(|h| h.entry_idx).collect();
        let t_snip = std::time::Instant::now();
        let map = crate::content_index::snippets_for(
            &engine,
            &needle_text,
            &idxs,
            crate::content_index::SNIPPET_PER_PAGE,
            0,
        );
        let snip_ms_v = t_snip.elapsed().as_millis() as u64;
        snip_ms = snip_ms_v;
        if !map.is_empty() {
            for (h, dto) in hits.iter().zip(dtos.iter_mut()) {
                if let Some((html, total, window_used)) = map.get(&h.entry_idx) {
                    dto.snippet = html.clone();
                    dto.snippet_window = *window_used;
                    dto.snippet_total = *total as u32;
                }
            }
        }
    }
    // 内容徽标：对当页全部 hits 查 FAST 列（文件名命中也显示宏/加密/不完整）。
    let t_flags = std::time::Instant::now();
    {
        let idxs: Vec<u32> = hits.iter().map(|h| h.entry_idx).collect();
        let flags = crate::content_index::flags_for(&engine, &idxs, idxs.len().max(1));
        if !flags.is_empty() {
            for (h, dto) in hits.iter().zip(dtos.iter_mut()) {
                if let Some(f) = flags.get(&h.entry_idx) {
                    dto.has_macros = f.has_macros;
                    dto.encrypted = f.encrypted;
                    dto.partial = f.partial;
                }
            }
        }
    }
    let flags_ms = t_flags.elapsed().as_millis() as u64;
    let format_us = t_format.elapsed().as_micros() as u64;
    let elapsed_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
    // 慢查询分段：`content_ms` 是内容倒排查询本身，`snip_ms` 列表摘要，
    // `flags_ms` 内容徽标——把"索引侧慢"和"当页装配慢"分开。阈值 120ms。
    if elapsed_ms >= 120 {
        tracing::info!(
            kind = "search_split",
            query = %query,
            hits = dtos.len(),
            total = total,
            parse_ms = parse_ms / 1000,
            core_ms = search_us / 1000,
            content_ms = findx2_core::search::qphase::get(&findx2_core::search::qphase::CONTENT_NS) as f64 / 1e6,
            aux_ms = aux_ms,
            snip_ms = snip_ms,
            flags_ms = flags_ms,
            format_ms = format_us / 1000,
            elapsed_ms = elapsed_ms,
            "搜索分段耗时"
        );
    }
    findx2_core::progress!(
        "search [{}] -> {} hits / total {} : parse {}μs · core {}μs ({:.2}ms) · format {}μs · sum {}ms",
        query,
        dtos.len(),
        total,
        parse_ms,
        search_us,
        (search_us as f64) / 1000.0,
        format_us,
        elapsed_ms
    );
    Ok((dtos, total, elapsed_ms))
}
#[cfg(test)]
mod usage_tests {
    use super::*;
    #[test]
    fn independent_slot_pages_and_rejects_mixed_generations() {
        let root = findx2_core::RawEntry {
            file_id: 1,
            file_id_128: None,
            parent_id: 0,
            name: "fixture".into(),
            size: 0,
             allocated: 0,

            mtime: 0,
            ctime: 0,
            attrs: 0x10,
            is_dir: true,
        };
        let g = findx2_core::IndexBuilder::new(b'F', 1, 1, 0)
            .build_from_raw(vec![], vec![root], true)
            .unwrap();
        let e = Arc::new(SearchEngine::new(g));
        e.enable_usage(1024 * 1024).unwrap();
        let slot: EngineSlot = Arc::new(RwLock::new(Some(e.clone())));
        assert!(matches!(
            process_request(&slot, IpcRequest::UsageCapabilities),
            IpcResponse::UsageCapabilitiesResult {
                logical_tree: 1,
                allocated: false,
                ..
            }
        ));
        let req = |expected| IpcRequest::UsageChildren {
            path: "F:\\".into(),
            expected,
            after: None,
            max_bytes: 4096,
        };
        let (epoch, generation) = match process_request(&slot, req(None)) {
            IpcResponse::UsageChildrenResult { page } => (page.epoch, page.generation),
            _ => panic!("missing actual usage page"),
        };
        e.apply_volume_change(
            b'F',
            &findx2_core::ChangeEvent::CreatePending {
                file_id: 2,
                file_id_128: None,
                parent_id: 1,
                name: "new".into(),
                attrs: 0,
                is_dir: false,
            },
        )
        .unwrap();
        // A data delta advances the generation; paging within the same epoch
        // must survive it (live volumes advance the generation thousands of
        // times per second). The page reports the new generation.
        match process_request(&slot, req(Some((epoch, generation)))) {
            IpcResponse::UsageChildrenResult { page } => {
                assert!(page.generation > generation, "generation must advance with the delta");
            }
            _ => panic!("paging with a pre-delta stamp must survive generation churn"),
        }
        match process_request(&slot, req(None)) {
            IpcResponse::UsageChildrenResult { page } => {
                assert_eq!(page.root.files, 1);
                assert_eq!(page.root.unknown, 1);
                assert_eq!(page.children[0].name, "new");
            }
            _ => panic!("missing updated page"),
        }
        // An epoch change (runtime rebuild) is the real invalidation boundary.
        e.enable_usage(1024 * 1024).unwrap();
        assert!(matches!(
            process_request(&slot, req(Some((epoch, generation)))),
            IpcResponse::Error { .. }
        ));
    }

    #[test]
    fn watch_error_makes_status_unhealthy() {
        let _health = crate::watch_health::test_health_guard();
        let root = findx2_core::RawEntry {
            file_id: 1,
            file_id_128: None,
            parent_id: 0,
            name: "fixture".into(),
            size: 0,
             allocated: 0,

            mtime: 0,
            ctime: 0,
            attrs: 0x10,
            is_dir: true,
        };
        let g = findx2_core::IndexBuilder::new(b'F', 1, 1, 0)
            .build_from_raw(vec![], vec![root], true)
            .unwrap();
        let e = Arc::new(SearchEngine::new(g));
        let slot: EngineSlot = Arc::new(RwLock::new(Some(Arc::clone(&e))));
        crate::watch_health::set_watch_error('Z', Some("parent identity missing; batch not committed".into()));
        match process_request(&slot, IpcRequest::Status) {
            IpcResponse::StatusResult { healthy, watch_error, .. } => {
                assert!(!healthy, "Status.healthy must reflect a visible watch error");
                assert!(watch_error.as_ref().is_some_and(|s| s.contains("parent identity missing")));
            }
            other => panic!("unexpected {other:?}"),
        }
        crate::watch_health::set_watch_error('Z', None);
        let published = match process_request(&slot, IpcRequest::Status) {
            IpcResponse::StatusResult { healthy, watch_error, entry_count, last_usn, journal_id, volume_letter, metadata_ready, .. } => {
                assert!(healthy, "Status.healthy must clear when watch errors are cleared");
                assert!(watch_error.is_none());
                (entry_count, last_usn, journal_id, volume_letter, metadata_ready)
            }
            other => panic!("unexpected {other:?}"),
        };
        let _write = e.index_store_mut();
        match process_request(&slot, IpcRequest::Status) {
            IpcResponse::StatusResult { healthy, loading, entry_count, last_usn, journal_id, volume_letter, metadata_ready, .. } => {
                assert!(healthy, "a held writer is not a watch failure");
                assert!(!loading, "a resident index stays published while its writer is busy");
                assert_eq!((entry_count, last_usn, journal_id, volume_letter, metadata_ready), published);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    #[test]
    fn fake_watcher_fences_failed_prefix_and_recovers_only_after_restart() {
        let _health = crate::watch_health::test_health_guard();
        use findx2_core::{ChangeEvent, RawEntry};
        let raw=|id,parent,dir| RawEntry {file_id:id,file_id_128:None,parent_id:parent,name:"synthetic".into(),size:1, allocated:0, mtime:0,ctime:0,attrs:if dir {0x10}else{0},is_dir:dir};
        let g=findx2_core::IndexBuilder::new(b'F',1,7,10).build_from_raw(vec![],vec![raw(1,0,true)],true).unwrap();
        let e=Arc::new(SearchEngine::new(g)); e.enable_usage(1024*1024).unwrap();
        let slot:EngineSlot=Arc::new(RwLock::new(Some(e.clone())));
        let (tx,rx)=std::sync::mpsc::channel::<(Vec<ChangeEvent>, u64)>();
        let engine=e.clone();
        let worker=std::thread::spawn(move || {
            let mut gate=crate::watch_health::NamespaceGate::default();
            for (events,cursor) in rx {
                let _=gate.apply(&engine,b'F',&events,7,cursor);
            }
            gate.blocked
        });
        tx.send((vec![ChangeEvent::Create{entry:raw(2,1,false)},ChangeEvent::CreatePending{file_id:3,file_id_128:Some([1;16]),parent_id:1,name:"bad".into(),attrs:0,is_dir:false}],20)).unwrap();
        tx.send((vec![ChangeEvent::Create{entry:raw(4,1,false)}],21)).unwrap();
        tx.send((vec![],22)).unwrap(); drop(tx);
        assert!(worker.join().unwrap());
        assert_eq!(e.index_store().volumes[0].last_usn,10);
        assert!(e.index_store().entry_on_volume(b'F',2).is_none());
        assert!(e.index_store().entry_on_volume(b'F',4).is_none());
        assert!(matches!(process_request(&slot,IpcRequest::Status),IpcResponse::StatusResult{healthy:false,watch_error:Some(_),..}));
        assert!(matches!(process_request(&slot,IpcRequest::UsageChildren{path:"F:\\".into(),expected:None,after:None,max_bytes:4096}),IpcResponse::UsageChildrenResult{..}));
        let mut recovered=crate::watch_health::NamespaceGate::default();
        recovered.apply(&e,b'F',&[ChangeEvent::Create{entry:raw(2,1,false)}],7,20).unwrap();
        assert_eq!(e.index_store().volumes[0].last_usn,20);
        assert!(matches!(process_request(&slot,IpcRequest::Status),IpcResponse::StatusResult{healthy:true,watch_error:None,..}));
    }

}

#[cfg(test)] mod search_snapshot_tests {
    #[test] fn content_needles_ignores_operator_name_and_covers_or_branches() {
        let pq = findx2_core::QueryParser::parse("machuntian | content:qw").unwrap();
        assert_eq!(super::content_needles(&pq), vec!["qw"]);
        let pq2 = findx2_core::QueryParser::parse("content:machuntian").unwrap();
        assert_eq!(super::content_needles(&pq2), vec!["machuntian"]);
        let pq3 = findx2_core::QueryParser::parse("报告").unwrap();
        assert!(super::content_needles(&pq3).is_empty());
    }

    #[test] fn directory_kind_is_carried_by_search_snapshot() {
        let raw=|id,parent,name:&str,dir|findx2_core::RawEntry { file_id:id,file_id_128:None,parent_id:parent,name:name.into(),size:if dir {0}else{123}, allocated:0, mtime:0,ctime:0,attrs:if dir{16}else{0},is_dir:dir };
        let store=findx2_core::IndexBuilder::new(b'F',1,7,0).build_from_raw(vec![raw(10,2,"public-file.txt",false)],vec![raw(1,0,"root",true),raw(2,1,"public-folder",true)],true).unwrap();
        let engine=findx2_core::SearchEngine::new(store);
        let (hits,_,_)=super::search_ipc(&engine,"public",false,50,0,true,true,0,0,None).unwrap();
        assert!(hits.iter().any(|h| h.name=="public-folder" && h.is_directory));
        assert!(hits.iter().any(|h| h.name=="public-file.txt" && !h.is_directory));
    }

    #[cfg(test)] mod search_cancel_tests {
        use super::super::*;
        fn tiny_engine() -> SearchEngine {
            let raw=|id,parent,name:&str,dir|findx2_core::RawEntry { file_id:id,file_id_128:None,parent_id:parent,name:name.into(),size:if dir {0}else{123}, allocated:0, mtime:0,ctime:0,attrs:if dir{16}else{0},is_dir:dir };
            let store=findx2_core::IndexBuilder::new(b'F',1,7,0).build_from_raw(vec![raw(10,2,"cancel-me.txt",false)],vec![raw(1,0,"root",true),raw(2,1,"folder",true)],true).unwrap();
            SearchEngine::new(store)
        }
        fn slot_with(engine: SearchEngine) -> EngineSlot {
            Arc::new(RwLock::new(Some(Arc::new(engine))))
        }
        fn search_req(id: u64) -> IpcRequest {
            IpcRequest::Search { query: "cancel-me".into(), pinyin: false, limit: 50, offset: 0, pinyin_initials: false, pinyin_full: false, request_id: id, session_id: 0 }
        }
        #[test] fn search_result_echoes_request_id() {
            let slot = slot_with(tiny_engine());
            match process_request(&slot, search_req(42)) {
                IpcResponse::SearchResult { total, request_id, .. } => {
                    assert_eq!(total, 1);
                    assert_eq!(request_id, 42);
                }
                other => panic!("expected SearchResult, got {other:?}"),
            }
            // request_id=0：老行为，无回显。
            match process_request(&slot, search_req(0)) {
                IpcResponse::SearchResult { total, request_id, .. } => {
                    assert_eq!(total, 1);
                    assert_eq!(request_id, 0);
                }
                other => panic!("expected SearchResult, got {other:?}"),
            }
        }
        #[test] fn search_cancel_unknown_id_is_idempotent() {
            let slot = slot_with(tiny_engine());
            match process_request(&slot, IpcRequest::SearchCancel { request_id: 999 }) {
                IpcResponse::Cancelled { request_id } => assert_eq!(request_id, 999),
                other => panic!("expected Cancelled, got {other:?}"),
            }
        }
        #[test] fn search_ipc_preset_flag_returns_cancelled_not_error() {
            let engine = tiny_engine();
            let flag = std::sync::atomic::AtomicBool::new(true);
            match super::super::search_ipc(&engine, "cancel-me", false, 50, 0, false, false, 77, 0, Some(&flag)) {
                Err(super::super::SearchFail::Cancelled) => {}
                other => panic!("expected Cancelled, got {:?}", other.is_ok()),
            }
        }
    }
}

#[cfg(test)]
mod upgrade_negotiation_tests {
    use super::*;
    #[test]
    fn protocol1_capability_and_unauthenticated_protocol2_never_authorize_stop() {
        let slot: EngineSlot = Arc::new(RwLock::new(None));
        assert!(matches!(process_request(&slot, IpcRequest::UpgradeCapabilities { protocol_version: 1 }), IpcResponse::UpgradeCapabilitiesResult { protocol_version: 1, durable_prepare: false, .. }));
        assert!(matches!(process_request(&slot, IpcRequest::UpgradeCapabilities { protocol_version: 2 }), IpcResponse::Error { .. }));
        assert!(matches!(process_request(&slot, IpcRequest::UpgradeCapabilities { protocol_version: 252 }), IpcResponse::Error { .. }));
    }
}

/// 把压缩包条目命中并进分页结果。外层文件仍是结果本体，条目路径挂在命中上供预览/徽标。
///
/// `prefix_hits` 是文件命中从 0 到本页页尾的前缀（调用方按 offset+limit 取）。
/// 合并序列 = 文件命中（原序）+ 仅条目命中（按组顺序接在末尾），再按 offset/limit 切页，
/// 因此后面的页也能取到仅条目命中，而不是只并进第一页（见 archive_page::merged_page）。
/// 外层文件名本身已字面命中查询词的，认定它已在文件命中全集里：本页前缀里就给它挂条目数，
/// 不在前缀里就不重复追加，避免深翻页时同一外层文件出现两次。
fn merge_archive_page(
    engine: &findx2_core::SearchEngine,
    query: &str,
    mut prefix_hits: Vec<findx2_ipc::SearchHitDto>,
    file_total: u32,
    offset: usize,
    limit: usize,
) -> (Vec<findx2_ipc::SearchHitDto>, u32) {
    if limit == 0 && offset != 0 {
        return (prefix_hits, file_total);
    }
    let want_groups = offset.saturating_add(limit).max(20).min(500);
    let groups = crate::archive_index::search(query, want_groups);
    if groups.is_empty() {
        if limit == 0 {
            return (prefix_hits, file_total);
        }
        let page = prefix_hits.into_iter().skip(offset).take(limit).collect();
        return (page, file_total);
    }
    // 与 archive_index::search 同口径的查询词（忽略 field 谓词），判断外层文件名是否已字面命中。
    let terms: Vec<String> = query
        .split_whitespace()
        .filter(|t| !t.contains(':'))
        .map(|t| t.trim_matches('"').to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let g = engine.index_store();
    let volumes = findx2_content::build_vols(&g);
    let mut archive_only: Vec<findx2_ipc::SearchHitDto> = Vec::new();
    for group in groups {
        let Some(slot) = volumes.iter().position(|(_, key)| key == &group.volume) else {
            continue;
        };
        let Some(idx) = g.frn_to_entry.get_scoped(group.frn, slot as u32) else {
            continue;
        };
        let Some(entry) = g.entries.get(idx as usize) else {
            continue;
        };
        if entry.is_dir_entry() || entry.is_deleted() {
            continue;
        }
        let Ok(path) = g.entry_display_path(idx as usize) else {
            continue;
        };
        let name = path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(path.as_str())
            .to_string();
        let entries: Vec<String> = group
            .matches
            .iter()
            .take(3)
            .map(|m| m.path.clone())
            .collect();
        let count = group.total;
        if let Some(h) = prefix_hits.iter_mut().find(|h| h.entry_idx == idx) {
            h.archive_matches = count;
            h.archive_entries = entries;
            continue;
        }
        // 外层文件名已字面命中：它在文件命中全集里（可能在本页之后），不重复追加。
        let name_lc = name.to_lowercase();
        if !terms.is_empty() && terms.iter().all(|t| name_lc.contains(t)) {
            continue;
        }
        let snippet = format!("压缩包内 {} 项：{}", count, entries.join("、"));
        archive_only.push(findx2_ipc::SearchHitDto {
            entry_idx: idx,
            name,
            path,
            size: entry.size,

            mtime: entry.mtime as u64,
            is_directory: false,
            name_highlight: Vec::new(),
            snippet,
            pinyin_hit: false,
            snippet_window: 0,
            snippet_total: 0,
            archive_matches: count,
            archive_entries: entries,
            ..Default::default()
        });
    }
    if limit == 0 {
        // limit 未指定（老客户端）：保持第一页 enrich + 追加的旧行为。
        let added = archive_only.len() as u32;
        prefix_hits.extend(archive_only);
        return (prefix_hits, file_total.saturating_add(added));
    }
    let file_ids: Vec<u64> = prefix_hits.iter().map(|h| u64::from(h.entry_idx)).collect();
    let archive_ids: Vec<u64> = archive_only.iter().map(|h| u64::from(h.entry_idx)).collect();
    let total = if file_ids.len() >= file_total as usize {
        crate::archive_page::merged_total(&file_ids, &archive_ids) as u32
    } else {
        file_total.saturating_add(archive_ids.len() as u32)
    };
    let page_ids = crate::archive_page::merged_page(&file_ids, &archive_ids, offset, limit);
    let mut by_id: std::collections::HashMap<u32, findx2_ipc::SearchHitDto> = prefix_hits
        .into_iter()
        .chain(archive_only)
        .map(|h| (h.entry_idx, h))
        .collect();
    let page = page_ids
        .iter()
        .filter_map(|id| by_id.remove(&(*id as u32)))
        .collect();
    (page, total)
}
