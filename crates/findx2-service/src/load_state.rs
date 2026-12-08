//! 索引加载阶段的全局观测点。
//!
//! 千万级库（`index.bin` 十几 GB）的 `load_index_bin` 要几十秒到几分钟。此期间
//! service 已把命名管道挂起，`Search` 必然返回「索引加载中」，`Status` 返回
//! `loading=true` —— 上层只看到一个静止的「加载中」，既分不清"正在加载"和"卡死"，
//! 也无法判断还要等多久，用户体验等同卡死。
//!
//! 这里把 `load_index_bin_with_progress` 的阶段回调落成一个进程级快照，供
//! `ipc_dispatch::process_request` 的 `Status` 分支读取，再经 IPC 透出到 GUI 状态栏。
//!
//! 用 `OnceLock` 而非 `lazy_static`：无额外依赖，Rust 1.70+ 标准库即可。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use findx2_core::LoadPhase;

/// 加载阶段快照。仅当加载进行中才会被构造——已结束的加载 `snapshot()` 直接返回 `None`，
/// 所以这里只暴露"进行中"所需的信息，含不带入 `LoadPhase` 本身与其结束时刻。
#[derive(Debug, Clone)]
pub struct LoadSnapshot {
    /// 阶段中文标签（直接进状态栏）
    pub label: &'static str,
    /// 已开始加载的时间点
    pub started: Instant,
    /// 当前是第几个阶段（1 起算，含当前阶段）
    pub phases_done: u32,
    /// 总阶段数
    pub phases_total: u32,
    /// 本次加载的条目总数（读到头之后才有值，之前为 0）
    pub entry_count: u64,
}

struct LoadState {
    phase: Mutex<Option<LoadPhase>>,
    started: Mutex<Option<Instant>>,
    finished: Mutex<Option<Instant>>,
    entry_count: AtomicU64,
    /// 首次建库 / 异常索引修复（service 自动触发）：与“加载”共用 Status 进度。
    initial_build: Mutex<Option<(&'static str, Instant, u64)>>,
    /// 启动自动压缩窗口（见 [`crate::startup_compact`]）：`(开始时刻, 目标墓碑数)`。
    /// 加载收尾后引擎尚未挂上 EngineSlot，压缩就在这个空档跑 —— 对 Status 而言
    /// 它是「第 9/9 阶段」，GUI 状态栏因此显示推进而不是静默。
    compaction: Mutex<Option<(Instant, u64)>>,
    /// 批量重建进度（按卷）。与 custom 并存：custom 只负责“是否有加载状态”，
    /// 这里提供百分比、当前卷和预计剩余时间。
    rebuild: Mutex<Option<RebuildState>>,

    /// v6/v7 分片索引没有 v5 那套 `LoadPhase` 回调；用自由文案单独上报，
    /// 避免大索引加载的几分钟里 Status 只有一个无阶段的 `loading=true`。
    custom: Mutex<Option<(&'static str, Instant)>>,
}

#[derive(Clone, Copy)]
struct RebuildState {
    label: &'static str,
    started: Instant,
    /// 已完成的卷数（正在扫描第 done+1 卷）。
    done: u32,
    total: u32,
}

fn state() -> &'static LoadState {
    static S: OnceLock<LoadState> = OnceLock::new();
    S.get_or_init(|| LoadState {
        phase: Mutex::new(None),
        started: Mutex::new(None),
        finished: Mutex::new(None),
        entry_count: AtomicU64::new(0),
        initial_build: Mutex::new(None),
        compaction: Mutex::new(None),
        custom: Mutex::new(None),
        rebuild: Mutex::new(None),
    })
}

/// `LoadPhase` 的全量有序列表——用于计算「第几/共几阶段」。
pub const LOAD_PHASES: [LoadPhase; 8] = [
    LoadPhase::Open,
    LoadPhase::Header,
    LoadPhase::Entries,
    LoadPhase::Dirs,
    LoadPhase::Frns,
    LoadPhase::Indexes,
    LoadPhase::Filters,
    LoadPhase::CjkBitmap,
];

fn phase_ordinal(p: LoadPhase) -> u32 {
    LOAD_PHASES
        .iter()
        .position(|x| *x == p)
        .map(|i| i as u32 + 1)
        .unwrap_or(0)
}

/// 记录一次加载阶段的进入。由 `load_index_bin_with_progress` 的回调直接调用。
pub fn note_phase(p: LoadPhase) {
    let s = state();
    if let Ok(mut g) = s.phase.lock() {
        // 「打开索引文件」总是第一站；再次见到它说明是新一轮加载，重置状态。
        if p == LoadPhase::Open {
            s.entry_count.store(0, Ordering::Relaxed);
            if let Ok(mut f) = s.finished.lock() {
                *f = None;
            }
            if let Ok(mut st) = s.started.lock() {
                *st = Some(Instant::now());
            }
        }
        *g = Some(p);
    }
}

/// 记录条目总数（解析完文件头即可知）。
pub fn note_entry_count(n: u64) {
    state().entry_count.store(n, Ordering::Relaxed);
}

/// 加载收尾（成功或失败都调）。此后 `phase` 不再对外暴露。
pub fn note_finished() {
    let s = state();
    if let Ok(mut g) = s.phase.lock() {
        *g = None;
    }
    if let Ok(mut f) = s.finished.lock() {
        *f = Some(Instant::now());
    }
}

/// 首次建库开始（`index.bin` 不存在时 service 自动全量扫描）。
pub fn note_initial_build_started() {
    if let Ok(mut g) = state().initial_build.lock() {
        *g = Some(("建立首次索引", Instant::now(), 0));
    }
}

/// 检测到异常索引（2.5.15 extent 扫描留下的 phantom 路径/超大 size）后自动重建。
pub fn note_index_repair_started() {
    if let Ok(mut g) = state().initial_build.lock() {
        *g = Some(("修复异常索引", Instant::now(), 0));
    }
}

/// 首次建库的已扫描条目数（MFT 扫描阶段实时更新）。
pub fn note_initial_build_entries(entries: u64) {
    if let Ok(mut g) = state().initial_build.lock() {
        if let Some((label, started, _)) = *g {
            *g = Some((label, started, entries));
        }
    }
}

/// 首次建库结束（成功或失败都调；随后进入正常加载/退出）。
pub fn note_initial_build_finished() {
    if let Ok(mut g) = state().initial_build.lock() {
        *g = None;
    }
}

/// v6/v7 分片索引的加载阶段（自由文案）。首次调用记录开始时间，
/// 后续阶段沿用同一开始时间，直到 [`note_custom_finished`]。
pub fn note_custom_phase(label: &'static str) {
    let mut g = state().custom.lock().unwrap_or_else(|e| e.into_inner());
    let started = g.map(|(_, started)| started).unwrap_or_else(Instant::now);
    *g = Some((label, started));
}

/// 结束 v6/v7 自定义加载阶段。
pub fn note_custom_finished() {
    *state().custom.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// 批量重建开始（自动重建 / 旧拓扑升级）。total = 卷数。
pub fn note_rebuild_started(label: &'static str, total: u32) {
    *state().rebuild.lock().unwrap_or_else(|e| e.into_inner()) = Some(RebuildState {
        label,
        started: Instant::now(),
        done: 0,
        total: total.max(1),
    });
}

/// 开始扫描下一卷；done = 已完成的卷数。
pub fn note_rebuild_volume(done: u32) {
    if let Some(r) = state().rebuild.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        r.done = done;
    }
}

/// 批量重建结束。
pub fn note_rebuild_finished() {
    *state().rebuild.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// 重建进度文案（底栏/Status 用）：百分比 + 当前卷 + 预计剩余。
/// 至少完成一卷后才给 ETA；第一卷只显示已用时间，避免用零样本外推。
pub fn rebuild_progress_line() -> Option<String> {
    let guard = state().rebuild.lock().ok()?;
    let r = (*guard)?;
    let secs = r.started.elapsed().as_secs();
    let pct = (r.done.saturating_mul(100) / r.total.max(1)).min(100);
    let ago = if secs < 60 { format!("已 {secs}s") } else { format!("已 {}m{}s", secs / 60, secs % 60) };
    let eta = if r.done > 0 && r.done < r.total {
        let per = secs as f64 / r.done as f64;
        let remain = (per * (r.total - r.done) as f64).round() as u64;
        if remain >= 60 { format!("，剩余约 {}m{}s", remain / 60, remain % 60) } else { format!("，剩余约 {remain}s") }
    } else if r.done >= r.total {
        "，即将完成".to_string()
    } else {
        String::new()
    };
    Some(format!(
        "{} {}%（第 {}/{} 卷，{}{}）",
        r.label,
        pct,
        (r.done + 1).min(r.total),
        r.total,
        ago,
        eta
    ))
}

/// 进入启动自动压缩窗口（加载收尾后、引擎挂上 EngineSlot 前）。
pub fn note_compaction_started(tombstones: u64) {
    if let Ok(mut g) = state().compaction.lock() {
        *g = Some((Instant::now(), tombstones));
    }
}

/// 离开压缩窗口（压缩完成、守卫失败或落盘异常收尾都调）。
pub fn note_compaction_finished() {
    if let Ok(mut g) = state().compaction.lock() {
        *g = None;
    }
}

/// 取当前快照；仍在加载中或压缩中返回 `Some`，其余返回 `None`。
///
/// 两个锁分开取会留下一个并发窗口：可能在读到 `phase` 之后、读 `finished` 之前，
/// 加载刚好收尾。此时按"已结束"处理——宁可漏报一次进行中，也不要把一个已经不再
/// 推进的加载当成进行中报给上层（那正是用户看到的"卡死"）。
pub fn snapshot() -> Option<LoadSnapshot> {
    let s = state();
    // 首次建库：索引尚未落盘，加载阶段还没开始。优先于其它状态上报。
    if let Some((label, started, entries)) = s.initial_build.lock().ok().and_then(|g| *g) {
        return Some(LoadSnapshot {
            label,
            started,
            phases_done: 1,
            phases_total: 1,
            entry_count: entries,
        });
    }
    // v6/v7 分片加载/迁移：没有 LoadPhase 序号，但至少给阶段名和耗时。
    if let Some((label, started)) = *s.custom.lock().unwrap_or_else(|e| e.into_inner()) {
        return Some(LoadSnapshot {
            label,
            started,
            phases_done: 1,
            phases_total: 1,
            entry_count: 0,
        });
    }
    // 压缩窗口：加载已收尾（phase 已清空）、压缩进行中。压缩排在加载收尾之后，
    // 所以 finished 有值 + compaction 有值 = 用户此刻在等压缩而不是在等加载。
    if s.finished.lock().ok().and_then(|g| *g).is_some() {
        let (started, tomb) = s.compaction.lock().ok().and_then(|g| *g)?;
        return Some(LoadSnapshot {
            label: "自动压缩墓碑",
            started,
            phases_done: LOAD_PHASES.len() as u32 + 1,
            phases_total: LOAD_PHASES.len() as u32 + 1,
            entry_count: tomb,
        });
    }
    let phase = s.phase.lock().ok().and_then(|g| *g)?;
    if s.finished.lock().ok().and_then(|g| *g).is_some() {
        return None;
    }
    let started = s
        .started
        .lock()
        .ok()
        .and_then(|g| *g)
        .unwrap_or_else(Instant::now);
    Some(LoadSnapshot {
        label: phase.label(),
        started,
        // 以 `phase` 为准现算序号，而不是读一个由回调自增的计数器——
        // 后者若某轮加载漏调一次就会与真实阶段错位。
        phases_done: phase_ordinal(phase),
        phases_total: LOAD_PHASES.len() as u32,
        entry_count: s.entry_count.load(Ordering::Relaxed),
    })
}

/// 拼一行可读文案：`解析条目（5/8 阶段，已 12s，共 3.1 亿条）`。
///
/// 调用方先取一次 [`snapshot`]，再把引用递进来 —— 同一次 `Status` 里还要取耗时与
/// 阶段号，共用一个快照才不会出现字段跨帧不一致。
pub fn progress_line_of(snap: &LoadSnapshot) -> String {
    let secs = snap.started.elapsed().as_secs();
    let mut s = format!(
        "{}（{}/{} 阶段",
        snap.label, snap.phases_done, snap.phases_total
    );
    if secs >= 1 {
        s.push_str(&format!("，已 {secs}s"));
    }
    if snap.entry_count > 0 {
        s.push_str(&format!("，共 {} 条", snap.entry_count));
    }
    s.push('）');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    // 三个用例共享进程级快照状态，并行执行会互相污染（CI 默认并行）。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn initial_build_snapshot_lifecycle() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        note_initial_build_finished();
        note_compaction_finished();
        note_finished();
        assert!(snapshot().is_none(), "首次建库未开始时不得报快照");

        note_initial_build_started();
        note_initial_build_entries(123_456);
        let snap = snapshot().expect("首次建库进行中必须有快照");
        assert_eq!(snap.label, "建立首次索引");
        assert_eq!(snap.phases_done, 1);
        assert_eq!(snap.phases_total, 1);
        assert_eq!(snap.entry_count, 123_456);
        assert!(progress_line_of(&snap).contains("建立首次索引"));

        note_initial_build_finished();
        assert!(snapshot().is_none(), "首次建库结束后不得再报快照");

        note_index_repair_started();
        note_initial_build_entries(7);
        let repair = snapshot().expect("修复进行中必须有快照");
        assert_eq!(repair.label, "修复异常索引");
        assert_eq!(repair.entry_count, 7);
        note_initial_build_finished();
    }

    #[test]
    fn custom_v6_phases_are_visible_and_clearable() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        note_initial_build_finished();
        note_custom_finished();
        note_compaction_finished();
        note_finished();
        assert!(snapshot().is_none());

        note_custom_phase("正在加载索引分片");
        let snap = snapshot().expect("v6 加载期间必须有快照");
        assert_eq!(snap.label, "正在加载索引分片");
        assert_eq!(snap.phases_done, 1);

        note_custom_phase("正在回放变更日志");
        assert_eq!(snapshot().unwrap().label, "正在回放变更日志");

        note_custom_finished();
        assert!(snapshot().is_none());
    }

    #[test]
    fn compaction_snapshot_lifecycle() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 压缩窗口只在「加载已收尾 + 压缩进行中」出现；结束后回到 None。
        note_finished();
        note_compaction_finished(); // 确保无残留
        assert!(snapshot().is_none(), "压缩未开始时不得报快照");

        note_compaction_started(123_456);
        let snap = snapshot().expect("压缩进行中必须有快照");
        assert_eq!(snap.label, "自动压缩墓碑");
        assert_eq!(snap.phases_done, LOAD_PHASES.len() as u32 + 1);
        assert_eq!(snap.phases_total, LOAD_PHASES.len() as u32 + 1);
        assert_eq!(snap.entry_count, 123_456);
        let line = progress_line_of(&snap);
        assert!(line.contains("自动压缩墓碑"), "状态栏文案要含标签: {line}");

        note_compaction_finished();
        assert!(snapshot().is_none(), "压缩结束后不得再报快照");
    }
}
