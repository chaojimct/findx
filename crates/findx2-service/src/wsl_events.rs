//! WSL 增量：tail `wsl/<distro>.events.jsonl` 并应用到伪卷。
//!
//! agent 在发行版里跑 `watch`，把 inotify 事件写成 JSON Lines（追加写）。服务在
//! Windows 侧按字节偏移增量读取，转成 `ChangeEvent` 后走与 USN 相同的
//! `apply_volume_change` 路径，占用树/搜索/伪卷命名空间一起更新。
//!
//! 没有 NTFS journal，无法回放“服务停机期间”的事件；启动时从文件末尾开始，
//! 停机窗口由下一次 `wsl-scan.ps1` 全量刷新兜底。

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use findx2_core::{ChangeEvent, CreateIfMissing, RawEntry, SearchEngine};
use serde::Deserialize;

#[derive(Deserialize)]
struct MissingDto {
    parent: u64,
    name: String,
    is_dir: bool,
    #[serde(default)]
    attrs: u32,
}

/// agent 输出的单行事件（见 `findx2-wsl-agent` 的 `event_json`）。
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum EventDto {
    Create {
        frn: u64,
        parent: u64,
        name: String,
        is_dir: bool,
        #[serde(default)]
        size: u64,
        #[serde(default)]
        allocated: u64,
        #[serde(default)]
        mtime: u64,
        #[serde(default)]
        ctime: u64,
        #[serde(default)]
        attrs: u32,
    },
    CreatePending {
        frn: u64,
        parent: u64,
        name: String,
        is_dir: bool,
        #[serde(default)]
        attrs: u32,
    },
    Delete {
        frn: u64,
    },
    Rename {
        frn: u64,
        parent: u64,
        name: String,
    },
    Data {
        frn: u64,
        #[serde(default)]
        size: Option<u64>,
        #[serde(default)]
        mtime: Option<u64>,
        #[serde(default)]
        ctime: Option<u64>,
        #[serde(default)]
        missing: Option<MissingDto>,
    },
}

impl EventDto {
    fn into_change(self) -> ChangeEvent {
        match self {
            EventDto::Create {
                frn,
                parent,
                name,
                is_dir,
                size,
                allocated,
                mtime,
                ctime,
                attrs,
            } => ChangeEvent::Create {
                entry: RawEntry {
                    file_id: frn,
                    file_id_128: None,
                    parent_id: parent,
                    name,
                    size,
                    allocated,
                    mtime,
                    ctime,
                    attrs,
                    is_dir,
                },
            },
            EventDto::CreatePending {
                frn,
                parent,
                name,
                is_dir,
                attrs,
            } => ChangeEvent::CreatePending {
                file_id: frn,
                file_id_128: None,
                parent_id: parent,
                name,
                attrs,
                is_dir,
            },
            EventDto::Delete { frn } => ChangeEvent::Delete { file_id: frn },
            EventDto::Rename { frn, parent, name } => ChangeEvent::Rename {
                file_id: frn,
                new_parent_id: parent,
                new_name: name,
            },
            EventDto::Data {
                frn,
                size,
                mtime,
                ctime,
                missing,
            } => ChangeEvent::DataOrMeta {
                file_id: frn,
                size,
                mtime,
                ctime,
                create_if_missing: missing.map(|m| CreateIfMissing {
                    parent_id: m.parent,
                    name: m.name,
                    attrs: m.attrs,
                    is_dir: m.is_dir,
                }),
            },
        }
    }
}

pub fn wsl_dir(index: &Path) -> PathBuf {
    index
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("wsl")
}

/// 服务启动后调用一次：每秒看一次 events.jsonl，有增量就应用。
pub fn spawn(engine: Arc<SearchEngine>, index: PathBuf, stop: Arc<AtomicBool>) {
    std::thread::Builder::new()
        .name("findx2-wsl-events".into())
        .spawn(move || run(engine, index, stop))
        .ok();
}

fn run(engine: Arc<SearchEngine>, index: PathBuf, stop: Arc<AtomicBool>) {
    let dir = wsl_dir(&index);
    let mut offsets: HashMap<String, u64> = HashMap::new();
    let mut last_error_log = std::time::Instant::now() - Duration::from_secs(3600);
    let mut applied_total: u64 = 0;
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(1000));
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            // 单条坏数据/极端事件不应把整个 tail 线程带走（否则增量永久静默，
            // 只能重启服务）。catch_unwind 后继续下一条。
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                process_entry(
                    &engine,
                    &mut offsets,
                    &mut applied_total,
                    &mut last_error_log,
                    &entry,
                    &stop,
                );
            }));
            if result.is_err() {
                tracing::warn!("WSL 事件处理线程捕获 panic，已跳过该文件本轮");
            }
        }
    }
}

fn process_entry(
    engine: &Arc<SearchEngine>,
    offsets: &mut HashMap<String, u64>,
    applied_total: &mut u64,
    last_error_log: &mut std::time::Instant,
    entry: &std::fs::DirEntry,
    stop: &AtomicBool,
) {
    let path = entry.path();
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let Some(distro) = name.strip_suffix(".events.jsonl") else {
        return;
    };
    let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
    let off = offsets.entry(distro.to_string()).or_insert(len);
    // 重新全量扫描会截断/重写事件文件：从头开始。
    if *off > len {
        *off = 0;
    }
    if *off == len {
        return;
    }
    let Ok(mut f) = std::fs::File::open(&path) else {
        return;
    };
    if f.seek(SeekFrom::Start(*off)).is_err() {
        return;
    }
    let mut buf = String::new();
    if f.read_to_string(&mut buf).is_err() {
        return;
    }
    let mut consumed = *off;
    let mut batch: Vec<ChangeEvent> = Vec::new();
    // 单次最多 4000 条：积压时逐秒推进，避免长时间持有 store 写锁。
    const MAX_BATCH: usize = 4000;
    for line in buf.split_inclusive('\n') {
        if batch.len() >= MAX_BATCH {
            break;
        }
        if !line.ends_with('\n') {
            break; // 半行：等下一轮
        }
        consumed += line.len() as u64;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<EventDto>(line.trim_end()) {
            Ok(dto) => batch.push(dto.into_change()),
            Err(e) => {
                if last_error_log.elapsed() > Duration::from_secs(60) {
                    tracing::warn!("WSL 事件解析失败（{distro}）: {e}");
                    *last_error_log = std::time::Instant::now();
                }
            }
        }
    }
    *off = consumed;
    if batch.is_empty() {
        return;
    }
    let volume_id = format!("wsl:{distro}");
    let letter = {
        let g = engine.index_store();
        g.volumes
            .iter()
            .find(|v| v.volume_id == volume_id)
            .map(|v| v.volume_letter)
    };
    let Some(letter) = letter else {
        return;
    };
    let mut failed = 0usize;
    for ev in &batch {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Err(e) = engine.apply_volume_change(letter, ev) {
            failed += 1;
            if last_error_log.elapsed() > Duration::from_secs(60) {
                tracing::warn!("WSL 事件应用失败（{distro}）: {e}");
                *last_error_log = std::time::Instant::now();
            }
        }
    }
    *applied_total += (batch.len() - failed) as u64;
    if failed == 0 {
        let _ = engine.ensure_scoped_maps();
    }
    if *applied_total % 5000 < batch.len() as u64 {
        tracing::info!(
            applied_total = *applied_total,
            failed,
            distro,
            "WSL 增量事件已应用（累计）"
        );
    }
}
