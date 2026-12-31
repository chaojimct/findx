//! 全量构建：文件名索引 → 内容倒排（CLI `content-index` 与 service 共用）。
//!
//! 流水线：`plan_range_from_store`（纯内存规划，service 按 50k 分片循环调用，
//! 扩展名/体积/目录三层预过滤，无路径拼接、无 syscall，被过滤项只计 `skipped`）
//! + `build_from_plan`（**流水线**：专用抽取线程池并行做 IO+解析，结果经
//! 有界队列交给入库线程写 tantivy；抽取与入库重叠，队列满即背压。
//! 跨分片追加到同一 `cdir`）。
//!
//! service 在线构建不能长持 store 读锁（会饿死 USN 增量与 checkpoint），
//! 因此拆成两步：`plan_range_from_store`（store 读锁只拿毫秒级）
//! + `build_from_plan`（无锁抽取入库）。CLI 单线程独占，直接用 `build_from_store`。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use findx2_core::{volume_key_for, IndexStore};
use rayon::prelude::*;

use crate::{
    extract_text, index::ContentIndex, lower_name_supported, max_bytes_for_lower_name,
    open_or_create, should_extract_known, DocMeta, Error, Result,
};

/// W5 去重缓存单条：同指纹只做一次抽取（`OnceLock` 让并发重复文件等待首个完成）。
struct DedupText {
    meta: crate::extract::ExtractMeta,
    text: String,
    raw_bytes: u64,
}

#[derive(Clone)]
enum DedupOutcome {
    Ok { meta: crate::extract::ExtractMeta, text: Arc<String>, raw_bytes: u64 },
    Cloud,
    Err(String),
}

type DedupeSlot = Arc<OnceLock<DedupOutcome>>;
type DedupeMap = HashMap<[u8; 16], DedupeSlot>;

fn ext_lower_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// 抽取诊断用的格式桶：只用于汇总「每格式抽取线程累计耗时/篇数」，
/// 不参与任何收录/失败判定。真实全量构建里 PDF/Office/OLE 走各自进程池，
/// 只看一个总 `extract_us` 无法判断到底卡在哪个池上。
fn ext_kind_of(path: &str) -> &'static str {
    let ext = ext_lower_of(path);
    match ext.as_str() {
        "pdf" => "pdf",
        "doc" | "ppt" | "rtf" | "msg" => "ole",
        "docx" | "docm" | "dotx" | "dotm" => "docx",
        "xls" | "xlsx" | "xlsm" | "xltx" | "xltm" | "xlsb" | "ods" => "xlsx",
        "odt" | "odp" | "otp" | "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm" => "pptx",
        _ => "text",
    }
}

fn parent_dir_key(path: &str) -> String {
    match path.rfind(['\\', '/']) {
        Some(i) => path[..i].to_ascii_lowercase(),
        None => String::new(),
    }
}

/// W4：拥挤目录（≥ `crowded_min` 个文件且 ≥ `crowded_pct`% 同扩展名）默认后置/跳过 bulk。
fn crowded_dirs(items: &[PlanItem], th: &crate::bulk::BulkThresholds) -> HashSet<String> {
    let mut exact: HashMap<String, (usize, HashMap<String, usize>)> = HashMap::new();
    for it in items {
        let e = exact
            .entry(parent_dir_key(&it.path))
            .or_insert_with(|| (0, HashMap::new()));
        e.0 += 1;
        *e.1.entry(ext_lower_of(&it.path)).or_insert(0) += 1;
    }
    exact
        .into_iter()
        .filter(|(_, (total, exts))| {
            if *total < th.crowded_min || *total == 0 {
                return false;
            }
            let top = exts.values().copied().max().unwrap_or(0);
            top * 100 >= *total * th.crowded_pct as usize
        })
        .map(|(k, _)| k)
        .collect()
}

/// 单批的顺序预取请求：只包含可整文件读入的纯文本条目（富文档走 worker，
/// 拥挤目录与超限条目保留原回退路径和统计）。抽出来便于生产者在后台线程里
/// 为下一批做预取，与当前批抽取/入库重叠。
fn prefetch_batch(
    batch: &[PlanItem],
    bulk: &crate::bulk::BulkSession,
    crowded: &HashSet<String>,
    reuse: Option<&ReuseSource>,
) -> HashMap<usize, Vec<u8>> {
    if !bulk.enabled {
        return HashMap::new();
    }
    let mut reqs = Vec::new();
    for (idx, item) in batch.iter().enumerate() {
        if item.size == 0
            || crowded.contains(&parent_dir_key(&item.path))
            || should_extract_known(Path::new(&item.path), item.size, item.attrs).is_none()
        {
            continue;
        }
        // 会用旧库正文的条目根本不会读盘：预取它等于把整篇文件白读一遍。
        if let Some(rs) = reuse {
            if rs.would_hit(&item.volume_key, item.frn, item.size, item.mtime) {
                continue;
            }
        }
        let ext = ext_lower_of(&item.path);
        if !crate::bulk::bytes_extractable(&ext) {
            continue;
        }
        reqs.push(crate::bulk::PrefetchRequest {
            key: idx,
            path: &item.path,
            frn: item.frn,
            size: item.size,
            attrs: item.attrs,
            mtime: item.mtime,
        });
    }
    // 把预取切成按字节封顶的小块（≤4MiB），每块之间让交互搜索先行。
    // 原实现一次最多把 512MiB 顺序读全发出去（大文本文件 16 个一批时很容易
    // 触发），搜索期间无法刹车，查询/摘要回读会被磁盘队列拖到近 1 秒。
    // 超过单块上限的文件不走预取，改由抽取线程按 256KiB 分块读并逐块让路。
    const PREFETCH_GUARD_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
    let mut out = HashMap::new();
    let mut i = 0usize;
    while i < reqs.len() {
        if reqs[i].size > PREFETCH_GUARD_CHUNK_BYTES {
            i += 1;
            continue;
        }
        let mut j = i;
        let mut bytes = 0u64;
        while j < reqs.len() {
            let sz = reqs[j].size;
            if sz > PREFETCH_GUARD_CHUNK_BYTES
                || (j > i && bytes.saturating_add(sz) > PREFETCH_GUARD_CHUNK_BYTES)
            {
                break;
            }
            bytes = bytes.saturating_add(sz);
            j += 1;
        }
        if j == i {
            i += 1;
            continue;
        }
        crate::guard::yield_to_search(3000);
        out.extend(bulk.prefetch(&reqs[i..j]));
        i = j;
    }
    out
}

/// 分块读小文本文件：每次最多 256KiB，读一块就让一次交互搜索，
/// 避免单篇 4–16MiB 的 fallback 整读在查询到来时仍连续占盘。
fn read_plain_file_guarded(path: &std::path::Path, size: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let cap = size.min(32 * 1024 * 1024) as usize;
    let mut out = Vec::with_capacity(cap);
    let mut chunk = vec![0u8; 256 * 1024];
    crate::guard::yield_to_search(2000);
    loop {
        let n = f.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..n]);
        crate::guard::yield_to_search(1500);
    }
    Ok(out)
}

/// 富文档顺序预热：单篇超过这个体积就不预热。大文件在 worker 里本来就是一整篇
/// 顺序读（`WHOLE_READ_PDF_MIN_BYTES = 0`），提前读一遍只会把页缓存挤爆
/// （实测尾段 32 篇大富文档预热读 ~3GB，把交互查询的倒排/摘要页全挤冷，
/// 构建高峰查询从百毫秒抬到秒级；4MiB 以上交给抽取线程按需读）。
const WARM_RICH_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// 预热结果：篇数、字节数、**打开**与**读取**各自耗掉的微秒，外加 PDF 的已开句柄。
///
/// 拆开 open/read 是因为它们指向完全不同的优化：open 大 → 每个文件都要按路径解析
/// 目录项（冷盘每篇 open 数百毫秒，机械盘 MFT 碎片），只能改成按 FRN/LCN 直读或
/// 复用句柄；read 大 → 是真吞吐上限，只能靠减少重复读或换介质。
#[derive(Debug, Default, Clone, Copy)]
struct WarmStats {
    docs: u64,
    bytes: u64,
    open_us: u64,
    read_us: u64,
}

/// 富文档（PDF / Office / IFilter / 图片 OCR）的顺序预热：按批次里的物理序
/// **整篇读一遍再丢弃**，只把内容留在系统页缓存里。
///
/// 为什么需要它：阶段 0 的富文档不是走 bulk 整读，而是把**路径**交给 pdfium /
/// Office worker，worker 各自 open + read。批次按 LCN 排好序也没用——每个 worker
/// 都在自己那一刻去随机寻道，机械盘上实测 8 线程只有约 1.1 路并发（互相把磁头拽
/// 回去），热盘同为 1200 篇 257.6 docs/s，冷盘只有 16.4 docs/s。把读盘收拢到
/// **一条按物理序推进的线程**上，盘上就只有一遍顺序读，worker 的 read 命中页缓存。
///
/// PDF 的句柄会被**留着交出去**（见返回值）：PRE 之后 worker 不用再按路径打开一次，
/// 冷盘上省掉 30 ms/篇 的目录项解析。其它格式仍然只预热不放句柄——Office 池自带
/// 句柄复制，纯文本走 bulk 整读，句柄在那里没有价值。
///
/// 预热只读不解析，失败静默跳过（文件被删/占用交给抽取侧统计）。
fn warm_rich_batch(batch: &[PlanItem], reuse: Option<&ReuseSource>) -> (WarmStats, HashMap<usize, std::fs::File>) {
    let mut buf = vec![0u8; 256 * 1024];
    let mut st = WarmStats::default();
    let mut handle_files: HashMap<usize, std::fs::File> = HashMap::new();
    for (idx, item) in batch.iter().enumerate() {
        if item.size == 0 || item.size > WARM_RICH_MAX_BYTES {
            continue;
        }
        // 走复用的条目 worker 根本不会打开文件：预热它只会白读一遍、挤掉页缓存。
        if let Some(rs) = reuse {
            if rs.would_hit(&item.volume_key, item.frn, item.size, item.mtime) {
                continue;
            }
        }
        // 纯文本走 bulk 整读预取（字节会被真正用上），这里只负责喂 worker 的那些。
        let ext = ext_lower_of(&item.path);
        if crate::bulk::bytes_extractable(&ext) {
            continue;
        }
        if should_extract_known(Path::new(&item.path), item.size, item.attrs).is_none() {
            continue;
        }
        // 搜索活跃/刚结束时先停在文件边界，不再启动新的富文档顺序读。
        crate::guard::yield_to_search(2000);
        let t_open = std::time::Instant::now();
        let opened = std::fs::File::open(&item.path);
        st.open_us += t_open.elapsed().as_micros() as u64;
        let Ok(mut f) = opened else {
            continue;
        };
        crate::guard::yield_to_search(1500);
        use std::io::Read;
        let mut total = 0u64;
        let t_read = std::time::Instant::now();
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => total += n as u64,
                Err(_) => break,
            }
            // 每次 256KiB 读完就检查搜索让路：比 4MiB 边界响应快一个数量级，
            // 查询/摘要回读不必等大文件预读批完成。
            crate::guard::yield_to_search(1500);
        }
        st.read_us += t_read.elapsed().as_micros() as u64;
        st.docs += 1;
        st.bytes += total;
        // 只给「吃句柄」的格式留句柄：PDF 与 Office 走 worker 进程（DuplicateHandle），
        // 纯文本已整读进 pre、IFilter(.doc/.ppt/.rtf) 走 COM 按路径打开。
        if crate::extract::supports_file_handle(&ext) {
            handle_files.insert(idx, f);
        }
    }
    (st, handle_files)
}

/// 把某一分片的预热句柄并入全表。
///
/// 键必须带分片号：预取线程会提前把下一片也预热进同一张表，只用批内下标做键时
/// 两片同一下标会互相覆盖，抽取侧拿到的就是**另一篇文档的句柄**（正文张冠李戴）。
fn merge_warm_handles(
    table: &std::sync::Mutex<HashMap<(usize, usize), std::fs::File>>,
    chunk: usize,
    files: HashMap<usize, std::fs::File>,
) {
    table
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .extend(files.into_iter().map(|(idx, f)| ((chunk, idx), f)));
}

/// PDF 抽取诊断：全盘只有几千个 PDF，却出现「索引里搜得到文件名、搜不到正文」
/// 且失败样本里看不到一条 PDF 的情况，说明它们在某个环节被静默吞掉了。
/// 这里按条数限流打前 30 条，三条路径（跳过/失败/成功）各记一行，一轮构建就能定论。
static PDF_DIAG: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn pdf_diag_on() -> bool {
    PDF_DIAG.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 30
}

fn is_pdf_path(p: &str) -> bool {
    p.len() >= 4 && p.as_bytes()[p.len() - 4..].eq_ignore_ascii_case(b".pdf")
}

/// 诊断输出落文件而不是 stderr：服务进程的 stderr 不进 service-win.log
///（那里只有被显式包装的 panic 行），eprintln 等于扔进黑洞。
fn pdf_diag_log(msg: &str) {
    use std::io::Write;
    let path = std::env::var("FINDX_PDF_DIAG_LOG")
        .unwrap_or_else(|_| r"C:\ProgramData\FindX\pdf-diag.log".to_string());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{msg}");
    }
}

#[derive(Debug, Default, Clone)]
pub struct BuildStats {
    pub scanned: u64,
    pub extracted: u64,
    pub skipped: u64,
    /// 索引残留但磁盘路径已不存在（计入 skipped，单独统计避免冒充抽取失败）。
    pub missing: u64,
    pub failed: u64,
    pub bytes: u64,
    pub docs: u64,
    /// 加密/IRM/扫描件/超限/部分索引/OCR 的计数。
    pub encrypted: u64,
    pub rights_managed: u64,
    pub needs_ocr: u64,
    pub too_large: u64,
    pub damaged: u64,
    pub partial: u64,
    pub ocr_docs: u64,
    pub ocr_images: u64,
    // —— 阶段计时（微秒，仅诊断用，不进断点文件）——
    //
    // 以前只有「单条 >10s」的日志，调 `FINDX_EXTRACT_THREADS` / 批大小 / 排序都靠猜。
    // 有这五个数就能直接归因：`stat` 大 → 预过滤的元数据调用太贵；`extract` 大 → IO 或解析；
    // `send` 大 → 入库侧背压（消费跟不上）；`index` 大 → tantivy 写入饱和；
    // `commit` 大 → fsync / 段合并太重。
    pub stat_us: u64,
    pub extract_us: u64,
    pub send_us: u64,
    pub index_us: u64,
    pub commit_us: u64,
    /// 开库（`open_or_create`：建 tantivy writer + 堆）耗时，微秒。
    /// 分片构建里这是**每片固定成本**，与片内文档数无关。
    pub open_us: u64,
    /// 分片收尾（`finish_chunk`：等后台合并跑完）耗时，微秒。
    pub finish_us: u64,
    /// 收尾段总耗时（最终 commit + 段合并等待 + drop writer），微秒。
    /// 里面已单独计过 `commit_us` / `finish_us`，剩下的差值是 drop 成本。
    pub tail_us: u64,
    /// W5：指纹去重命中数（同内容副本只抽一次）与 bulk（W4）统计。
    pub dedup_hits: u64,
    pub bulk_reads: u64,
    pub bulk_bytes: u64,
    pub bulk_fallbacks: u64,
    /// 按格式（pdf/docx/xlsx/pptx/ole/text）汇总的抽取线程累计耗时与篇数：
    /// `(count, extract_us)`。用于区分「卡在 pdfium 池」「卡在 IFilter 池」还是
    /// 「卡在纯文本读盘」，而不是只有一个笼统的 `extract_us`。
    pub per_ext: BTreeMap<String, (u64, u64)>,
    /// 富文档顺序预热：预取线程按物理序把文档整篇读进页缓存后丢弃字节的篇数与字节数。
    /// 它读盘**一次**（顺序），worker 再读时命中内存；没有它，worker 自己按路径读
    /// 就是每篇一次随机寻道（机械盘实测 16.4 docs/s vs 热盘 88.7 docs/s）。
    pub warm_docs: u64,
    pub warm_bytes: u64,
    /// 预热的耗时拆分：`open_us` 是按路径解析并打开文件的累计（目录/元数据随机读），
    /// `read_us` 是真正读数据的累计。两者对应的优化方向完全不同，不能合并。
    pub warm_open_us: u64,
    pub warm_read_us: u64,
    /// 预热句柄复用命中数：多少次抽取是直接用预热时已打开的句柄完成的（PDF + Office），
    /// 也就是省掉了多少次「worker 按路径二次 open」。这是可直接核对的事实计数，
    /// 不用时间来估。
    pub handle_reused: u64,
    /// 增量构建里因为「(size, mtime) 与已入库记录完全一致」而整篇跳过抽取的篇数。
    /// 这是把重复构建从「再抽一遍全盘」变成分钟级的核心计数，必须能一眼看到。
    pub unchanged_reused: u64,
    /// resync 模式下「命中原库且未变、因此整篇跳过」的篇数。
    /// 正常重建里它应≈总篇数，而已入库/改写的篇数应≈0；两个数一起看才知道
    /// 「这一轮到底重写了多少」。
    pub resync_kept: u64,
    /// bulk 回退原因样本（前 100 条）。
    pub bulk_fallback_reasons: Vec<String>,
    /// 前 100 个失败样本（路径 + 原因），供诊断失败构成用；多了不存。
    pub failed_samples: Vec<String>,
    /// 删除对账实际打墓碑的篇数（文件已被删除、正文从库里清掉）。
    /// 它应该 ≈ 构建日志里「含缺失路径」的数字，两个数差太多就是漏删或多删。
    pub purged: u64,
}

/// 规划项：解析好的待抽取文件（service 分片规划后脱离锁执行）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]pub struct PlanItem {
    pub frn: u64,
    /// 父目录的 FRN。排序用：真正贵的是打开目录（目录项随机读），所以主键是
    /// 目录在卷上的物理位置，文件的物理位置只是次键。
    pub dir_frn: u64,
    pub volume_key: String,
    pub path: String,
    pub mtime: u64,
    pub size: u64,
    /// NTFS 文件属性（来自索引的 USN 记录）。抽取前判云占位要用它——
    /// 有了它就不必再 stat 一次去拿属性（冷盘 13–18ms/篇）。
    pub attrs: u32,
    /// 标签名（规划时从 tags.json 灌入；无标签为空）。
    pub tags: Vec<String>,
}

/// 单文件标签库路径；`FINDX_TAGS_JSON` 是运维显式覆盖。
///
/// 普通服务场景优先读取所有交互用户发布到 ProgramData 的共享快照目录，
/// 避免 LocalSystem 的 `%APPDATA%` 指向 systemprofile 而读不到用户标签。
fn tags_json_path() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("FINDX_TAGS_JSON") {
        let p = std::path::PathBuf::from(p);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    user_tags_json_path()
}

fn user_tags_json_path() -> std::path::PathBuf {
    std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("FindX")
        .join("tags.json")
}

/// 与 `findx2-actions::tags::shared_snapshot_dir()` 保持同一默认布局。
fn shared_tags_dir() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("FINDX_TAGS_SHARED_DIR") {
        let p = std::path::PathBuf::from(p);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    #[cfg(windows)]
    {
        std::env::var_os("PROGRAMDATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\ProgramData"))
            .join("FindX")
            .join("tags-snapshots")
    }
    #[cfg(not(windows))]
    {
        std::path::PathBuf::from("/var/lib/findx/tags-snapshots")
    }
}

/// 返回本次需要合并的标签文件：显式单文件覆盖 > 多用户共享目录 > 当前 APPDATA。
fn tag_snapshot_paths() -> Vec<std::path::PathBuf> {
    if std::env::var_os("FINDX_TAGS_JSON")
        .map(|p| !p.as_os_str().is_empty())
        .unwrap_or(false)
    {
        return vec![tags_json_path()];
    }

    let dir = shared_tags_dir();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut paths: Vec<std::path::PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|x| x.eq_ignore_ascii_case("json"))
            })
            .collect();
        paths.sort();
        if !paths.is_empty() {
            return paths;
        }
    }
    vec![user_tags_json_path()]
}

/// 读不到标签快照时只提醒一次（每篇文档都提醒会把日志刷爆）。
fn warn_missing_tags_once(paths: &[std::path::PathBuf]) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    if WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    let shown = paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join("; ");
    findx2_core::progress!(
        "内容索引：读不到标签快照（{shown}），本次构建 tags 字段为空；GUI 保存标签后会发布到共享目录，也可用 FINDX_TAGS_JSON 显式指定"
    );
}

type TagSnapshotMap = std::collections::HashMap<String, Vec<String>>;
type SnapshotFingerprint = Vec<(std::path::PathBuf, Option<std::time::SystemTime>, u64)>;

fn parse_tag_snapshot(raw: &str) -> TagSnapshotMap {
    let mut by_key: TagSnapshotMap = Default::default();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return by_key;
    };
    // 每个用户快照必须用自己的 tag id→name 映射，不能把不同用户的同 ID 标签互相覆盖。
    let mut names: std::collections::HashMap<String, String> = Default::default();
    if let Some(tags) = value.get("tags").and_then(|v| v.as_array()) {
        for tag in tags {
            if let (Some(id), Some(name)) = (
                tag.get("id").and_then(|v| v.as_str()),
                tag.get("name").and_then(|v| v.as_str()),
            ) {
                names.insert(id.to_string(), name.to_string());
            }
        }
    }
    if let Some(files) = value.get("files").and_then(|v| v.as_object()) {
        for (key, ids) in files {
            let Some(arr) = ids.as_array() else { continue };
            let mut resolved = Vec::new();
            for id in arr.iter().filter_map(|id| id.as_str()) {
                if let Some(name) = names.get(id) {
                    if !resolved.iter().any(|n| n == name) {
                        resolved.push(name.clone());
                    }
                }
            }
            if !resolved.is_empty() {
                by_key.insert(key.clone(), resolved);
            }
        }
    }
    by_key
}

/// 合并多个用户/来源的标签快照；同一文件键上的同名标签去重。
fn merge_tag_snapshots(paths: &[std::path::PathBuf]) -> TagSnapshotMap {
    let mut merged: TagSnapshotMap = Default::default();
    for path in paths {
        let Ok(raw) = std::fs::read_to_string(path) else { continue };
        let snapshot = parse_tag_snapshot(&raw);
        for (key, names) in snapshot {
            let entry = merged.entry(key).or_default();
            for name in names {
                if !entry.iter().any(|n| n == &name) {
                    entry.push(name);
                }
            }
        }
    }
    merged
}

/// tags.json 标签名查询：键 → 标签名（缓存按路径集合、mtime 与长度失效）。
/// 权威数据在 GUI/MCP 用户库；服务侧读取其发布的共享快照，读不到时返回空，不阻断构建。
fn doc_tags_snapshot() -> std::sync::Arc<TagSnapshotMap> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<(Option<SnapshotFingerprint>, std::sync::Arc<TagSnapshotMap>)>> =
        OnceLock::new();
    let paths = tag_snapshot_paths();
    let fingerprint: SnapshotFingerprint = paths
        .iter()
        .map(|p| {
            let meta = std::fs::metadata(p).ok();
            (
                p.clone(),
                meta.as_ref().and_then(|m| m.modified().ok()),
                meta.map(|m| m.len()).unwrap_or(0),
            )
        })
        .collect();
    if fingerprint
        .iter()
        .all(|(_, mtime, len)| mtime.is_none() && *len == 0)
    {
        warn_missing_tags_once(&paths);
    }
    let cache = CACHE.get_or_init(|| Mutex::new((None, std::sync::Arc::new(Default::default()))));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.0.as_ref() == Some(&fingerprint) {
        return guard.1.clone();
    }
    let by_key = merge_tag_snapshots(&paths);
    guard.0 = Some(fingerprint);
    guard.1 = std::sync::Arc::new(by_key);
    guard.1.clone()
}

/// 按 FRN 键（卷序列号 / 卷键两种口径）与路径兜底键查一个文档的标签名。
pub fn doc_tag_names(volume_serial: u32, volume_key: &str, frn: u64, path: &str) -> Vec<String> {
    let map = doc_tags_snapshot();
    lookup_doc_tags(&map, volume_serial, volume_key, frn, path)
}

fn lookup_doc_tags(
    map: &std::collections::HashMap<String, Vec<String>>,
    volume_serial: u32,
    volume_key: &str,
    frn: u64,
    path: &str,
) -> Vec<String> {
    let keys = [
        format!("{volume_serial}|{frn}"),
        format!("{volume_key}|{frn}"),
        format!("path|{}", path.replace('\\', "/").to_lowercase()),
    ];
    let mut out: Vec<String> = Vec::new();
    for key in &keys {
        if let Some(names) = map.get(key) {
            for name in names {
                if !out.iter().any(|n| n == name) {
                    out.push(name.clone());
                }
            }
        }
    }
    out
}

/// 构建资源配置：按机器自动分档，环境变量可覆盖。
/// 低配机默认保守（AnyTXT 在低配机上直接停实时监控，我们降线程/堆/IO），
/// 高配机放开。`FINDX_INDEX_THREADS` / `FINDX_INDEX_HEAP_MB` /
/// `FINDX_READ_MBPS`（0=不限）/`FINDX_BATCH` 覆盖对应项。
#[derive(Debug, Clone, Copy)]
pub struct BuildConfig {
    /// tantivy 索引线程数。
    pub index_threads: usize,
    /// writer 总堆（字节）。
    pub heap_bytes: usize,
    /// 抽取子批次大小（定界内存）。
    pub batch: usize,
    /// 磁盘读取上限 MB/s，0=不限。低配机默认限速，做后台好公民。
    pub read_mbps: u64,
    /// 抽取线程数（独立线程池，与 tantivy 写入线程分开抢核）。
    pub extract_threads: usize,
    /// 抽取→入库 有界队列深度（背压；太大吃内存，太小空转）。
    pub queue: usize,
}

impl BuildConfig {
    /// F3：按可用物理内存再收一档——`auto()` 原来只看核数，8 核+16G 但只剩 4G 可用的机器
    /// 会按 8 核档开 768MB 堆 + 256 队列 + 8 抽取线程，容易把系统挤到换页。
    ///
    /// 注意要结合**物理总内存**判断：32GB 机器装下 2GB 文件索引后只剩 7–10GB 可用很常见
    /// （其余是 Windows 可回收 standby cache），按 16GB 机器的阈值一刀切会把 16 条抽取线程
    /// 压成 2 条，冷盘构建吞吐直接掉到 1/4（实测 1000 篇代码样本 26s vs 16 线程 15.7s）。
    fn clamp_for_available_mb(&mut self, avail_mb: u64, total_mb: u64) {
        let large_mem = total_mb >= 24 * 1024;
        let low_mb = if large_mem { 4 * 1024 } else { 8 * 1024 };
        let mid_mb = if large_mem { 8 * 1024 } else { 16 * 1024 };
        if avail_mb < low_mb {
            self.index_threads = self.index_threads.min(2);
            self.heap_bytes = self.heap_bytes.min(512 << 20);
            self.batch = self.batch.min(512);
            self.read_mbps = if self.read_mbps == 0 { 40 } else { self.read_mbps.min(40) };
            self.extract_threads = self.extract_threads.min(2);
            self.queue = self.queue.min(64);
        } else if avail_mb < mid_mb {
            self.index_threads = self.index_threads.min(4);
            self.heap_bytes = self.heap_bytes.min(768 << 20);
            self.extract_threads = self.extract_threads.min(8);
            self.queue = self.queue.min(256);
        }
    }

    pub fn auto() -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let mut cfg = if cpus <= 4 {
            // 低配（核少，内存通常也小）：2 线程/512MB/40MB/s。
            Self {
                index_threads: 2,
                heap_bytes: 512 << 20,
                batch: 512,
                read_mbps: 40,
                extract_threads: 2,
                queue: 64,
            }
        } else if cpus <= 8 {
            Self {
                index_threads: 4,
                heap_bytes: 768 << 20,
                batch: 1024,
                read_mbps: 80,
                // 同样是「等盘」为主，抽取线程不跟着核数走（4 核 8 线程实测更划算）。
                extract_threads: 8,
                queue: 256,
            }
        } else {
            // 多核机：抽取阶段是「等盘」而不是「算」，线程在 open/read 上是阻塞的，
            // 所以线程数不该贴着核数走。实测同一批 8000 篇（平均 80KB，E: 机械盘）：
            // 8 线程 376 篇/s、16 线程 466、32 线程 409–476、64 线程 321（退化）。
            // 也就是说 16 上下是甜点，64 已经开始被寻道抖动和线程切换反噬。
            Self {
                index_threads: 8,
                heap_bytes: 1536 << 20,
                batch: 1024,
                read_mbps: 0,
                extract_threads: cpus.saturating_sub(4).clamp(12, 24),
                queue: 512,
            }
        };
        if let Some((avail_mb, total_mb)) = available_physical_mb() {
            // 环境变量覆盖之前先按内存收档；下面的 env 覆盖仍以用户显式设置为准。
            cfg.clamp_for_available_mb(avail_mb, total_mb);
        }
        if let Some(v) = std::env::var("FINDX_EXTRACT_THREADS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        {
            cfg.extract_threads = v.max(1);
        }
        if let Some(v) = std::env::var("FINDX_INDEX_THREADS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        {
            cfg.index_threads = v.max(1);
        }
        if let Some(v) = std::env::var("FINDX_INDEX_HEAP_MB")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        {
            cfg.heap_bytes = v.max(64) << 20;
        }
        if let Some(v) = std::env::var("FINDX_EXTRACT_THREADS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        {
            cfg.extract_threads = v.max(1);
        }
        if let Some(v) = std::env::var("FINDX_READ_MBPS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
        {
            cfg.read_mbps = v;
        }
        if let Some(v) = std::env::var("FINDX_BATCH")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        {
            cfg.batch = v.max(128);
        }
        cfg
    }
}

/// 当前可用/物理总内存（MB）。非 Windows 或调用失败返回 None（不做内存收档）。
fn available_physical_mb() -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct MemoryStatusEx {
            dw_length: u32,
            dw_memory_load: u32,
            ull_total_phys: u64,
            ull_avail_phys: u64,
            ull_total_page_file: u64,
            ull_avail_page_file: u64,
            ull_total_virtual: u64,
            ull_avail_virtual: u64,
            ull_avail_extended_virtual: u64,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
        }
        unsafe {
            let mut st: MemoryStatusEx = std::mem::zeroed();
            st.dw_length = std::mem::size_of::<MemoryStatusEx>() as u32;
            if GlobalMemoryStatusEx(&mut st) != 0 {
                Some((st.ull_avail_phys / (1024 * 1024), st.ull_total_phys / (1024 * 1024)))
            } else {
                None
            }
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 构建线程（调用 `open` 的构建线程、抽取池、预取/预热线程、异步 commit 线程）
/// 各自降为后台模式（CPU + IO 低优先级），但**不降整个进程**：service 的查询
/// 线程与构建线程同进程，必须让查询保持 Normal CPU/IO 优先级。
fn lower_self_priority() {
    crate::guard::lower_current_thread_priority();
}

/// 读盘令牌桶：按秒窗口统计已读字节，超配额 sleep 补齐。开销一次时间检查。
struct IoThrottle {
    mbps: u64,
    window_start: std::time::Instant,
    window_bytes: u64,
}

const SEARCH_ACTIVE_READ_MBPS: u64 = 8;

fn effective_read_mbps(base_mbps: u64, search_active: bool) -> u64 {
    if !search_active {
        return base_mbps;
    }
    // 搜索激活/刚结束静默窗口内，即使构建配置是「不限速」也压到 8MB/s；
    // 原本已经更低的配置（低配机 40MB/s 或显式更小值）取更小者。
    if base_mbps == 0 {
        SEARCH_ACTIVE_READ_MBPS
    } else {
        base_mbps.min(SEARCH_ACTIVE_READ_MBPS)
    }
}

impl IoThrottle {
    fn new(mbps: u64) -> Self {
        Self {
            mbps,
            window_start: std::time::Instant::now(),
            window_bytes: 0,
        }
    }

    fn add(&mut self, bytes: u64) {
        let mbps = effective_read_mbps(self.mbps, crate::guard::priority_search_active());
        if mbps == 0 {
            // 非搜索期不限速：清掉旧窗口，避免下次搜索激活时被陈年字节数误罚睡。
            self.window_start = std::time::Instant::now();
            self.window_bytes = 0;
            return;
        }
        self.window_bytes += bytes;
        let quota = mbps * 1_048_576;
        if self.window_bytes >= quota {
            let el = self.window_start.elapsed();
            if el < std::time::Duration::from_secs(1) {
                std::thread::sleep(std::time::Duration::from_secs(1) - el);
            }
            self.window_start = std::time::Instant::now();
            self.window_bytes = 0;
        }
    }
}

/// commit 带退避重试：Windows 下 Defender 会对新段文件短暂持锁，
/// 直接 commit 可能撞上 Os code 5。3 次退避基本能过去；都失败再报错。
/// 数当前内容索引目录里的分段数（每段一个 `.term` 文件）。
fn count_segments(cdir: &Path) -> usize {
    std::fs::read_dir(cdir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    e.path()
                        .extension()
                        .map(|x| x.eq_ignore_ascii_case("term"))
                        .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0)
}

fn commit_retry(cidx: &ContentIndex) -> Result<()> {
    let mut last = None;
    for wait_ms in [500, 2000, 8000] {
        match cidx.commit() {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(wait_ms));
            }
        }
    }
    Err(last.expect("commit 重试至少执行一次"))
}

/// 卷前缀（小写）→ 归一化卷键：条目按最长前缀归属卷。
pub fn build_vols(store: &IndexStore) -> Vec<(String, String)> {
    store
        .volumes
        .iter()
        .enumerate()
        .map(|(i, v)| {
            (
                v.root_prefix.to_lowercase(),
                volume_key_for(&v.volume_id, i),
            )
        })
        .collect()
}

/// 为 store 取编译后的策略；旧库 / CLI 未注入时按默认策略编译。
pub fn compiled_policy_for_store(store: &IndexStore) -> findx2_core::policy::CompiledPolicy {
    if let Some(m) = &store.matcher {
        return (**m).clone();
    }
    let roots: Vec<String> = store
        .volumes
        .iter()
        .map(|v| v.root_prefix.clone())
        .collect();
    findx2_core::policy::CompiledPolicy::compile(&store.policy, &roots, None).unwrap_or_else(|_| {
        findx2_core::policy::CompiledPolicy::compile(
            &findx2_core::policy::IndexPolicy::default(),
            &roots,
            None,
        )
        .expect("empty policy always compiles")
    })
}

/// 纯内存规划 `[start, end)`：解析路径/卷归属/frn，不读文件。
/// 调用方持读锁（service 按分片短持），`st.scanned/failed` 同步累加，
/// 语义与 `build_from_store` 单遍一致。
///
/// 三层预过滤（全部无 syscall，命中只计 `skipped`）：
/// 1. 扩展名白名单（`file_name_supported`，只看文件名）——全盘 ~99% 的
///    exe/dll/sys 在这里被过滤，连完整路径都不拼；
/// 2. 统一排除策略的 `content` 作用域。
/// 只有候选文件才走 `entry_display_path` 做卷归属。
/// 注意：体积不在规划阶段过滤——store 的 size 可能是陈旧值（0 不代表真空），
/// 超限/空文件由执行阶段 `should_extract` 实测 stat 后判定。
/// 小写文件名的锁文件判断：Office `~$name.ext`，LibreOffice `.~lock.name#`。
/// 依赖/构建缓存目录：内容抽取读它们没有任何检索价值，却占实机候选的六成。
const DEP_DIR_SEGMENTS: &[&str] = &[
    "node_modules",
    ".git",
    ".svn",
    ".hg",
    "__pycache__",
    "site-packages",
    "dist-packages",
    ".venv",
    "venv",
    ".tox",
    "bower_components",
    ".gradle",
    ".cargo",
    ".rustup",
    ".nuget",
    ".m2",
    ".pnpm-store",
    ".yarn",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".parcel-cache",
    ".turbo",
    ".cache",
    ".idea",
    ".vs",
    "obj",
];

/// 路径（小写）是否落在依赖/缓存目录里。按段精确匹配，避免误伤
/// `my-venv-notes`、`objects` 这类正常目录。
fn is_dep_or_cache_path(lower: &str) -> bool {
    lower.split('\\').any(|seg| DEP_DIR_SEGMENTS.contains(&seg))
}

/// 生成物/存根：内容检索价值极低但数量巨大（实机 .pyi 一份就 10.9 万个，
/// 压缩后的 .min.js 更是全无检索语义）。只影响全文索引，文件名索引照旧。
fn is_generated_noise(lower: &[u8]) -> bool {
    const SUFFIXES: &[&[u8]] = &[
        b".min.js", b".min.css", b".min.mjs", b".bundle.js", b".map",
        b".pyi", b".pyc", b".d.ts.map", b".js.map", b".css.map",
    ];
    SUFFIXES.iter().any(|e| lower.ends_with(e))
}

/// 虚拟磁盘/镜像：不是文本，抽取只会把整盘读一遍。
fn is_disk_image_name(lower: &[u8]) -> bool {
    const EXTS: &[&[u8]] = &[
        b".vhd", b".vhdx", b".vmdk", b".vdi", b".qcow2", b".iso", b".img", b".wim", b".esd",
        b".dmg", b".ova", b".ovf", b".vmem", b".avhdx",
    ];
    EXTS.iter().any(|e| lower.ends_with(e))
}

/// 内容构建优先级：0 = 文档（PDF/Office/纯文本），1 = 代码/配置/数据。
/// HDD 上单文件冷读 10~30 ms，先把文档建完，用户一小时内就能全文搜；
/// 代码随后在后台补齐，最终收录范围不变。
pub fn plan_class(path: &str) -> u8 {
    let ext = path
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "pdf" | "doc" | "docx" | "docm" | "dotx" | "dotm" | "xls" | "xlsx" | "xlsm" | "xlsb"
        | "xltx" | "xltm" | "ppt" | "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm" | "odt"
        | "ods" | "odp" | "otp" | "rtf" | "msg" | "txt" | "md" | "markdown" | "csv" | "log"
        | "text" => 0,
        _ => 1,
    }
}

/// 按「文档优先」重排规划项，同类内部保持「卷 → 路径」聚拢。
///
/// 两步都是稳定排序：先按卷/路径排好局部性，再稳定按类别分层，
/// 于是文档段内部、代码段内部各自仍是相邻目录连续读。
pub fn prioritize_plan(items: &mut [PlanItem]) {
    sort_plan_for_locality(items);
    items.sort_by_key(|i| plan_class(&i.path));
}

/// 把规划项按「卷 → 路径字节序」排序，让相邻目录的文件连续读。
///
/// 为什么值得排：本机实测（3 TB 机械盘、400 个冷文件一组）随机顺序每篇 **40–41 ms**，
/// 16 并发也只到 62 篇/秒（32 并发反而更慢），而同一块盘顺序读有 **177 MB/s**；
/// SSD 上每篇只要 0.2–0.9 ms，瓶颈根本不在 IO。所以机械盘那部分唯一有效的方向是
/// 「把随机读变成准顺序读」。同一目录的条目在 NTFS 上通常相邻，按路径排序是最便宜、
/// 零风险的局部性近似；真正按物理位置（$MFT 里 $DATA 的首个 LCN）排序是后续工作。
///
/// 先按卷分组还有一个副作用：SSD 卷的条目不会和机械盘条目交替，读队列不会被慢盘带乱。
pub fn sort_plan_for_locality(items: &mut [PlanItem]) {
    items.sort_by(|a, b| {
        a.volume_key
            .cmp(&b.volume_key)
            .then_with(|| a.path.as_bytes().cmp(b.path.as_bytes()))
    });
}

/// 排序：按卷分组后按文件物理位置（LCN）全局升序，未命中位置表的条目排在同卷末尾。
///
/// 历史版本曾以目录路径为主键、只在同目录内按 LCN 排；那是为旧「逐文件按路径 open」
/// 路径服务的。W4 bulk 读取器改成 `OpenFileById(FRN)` / RawVolume 按 extent 直读后，
/// 不再需要目录分组复用路径缓存；反过来，LSM 风格的 1024 篇抽取批如果还按路径/大小
/// 重排，会把物理相邻的文件打散回随机寻道。全局 LCN 升序（卷内）让原始卷句柄顺序推进，
/// 常驻小文件也在位置表里记录了自身 MFT 记录簇位置，因此对冷 HDD 上大量小代码文件
/// 同样有效。未命中 LCN 的文件保持路径序排在最后，不丢条目。
///
/// `by_volume`：卷首字母（大写 ASCII）→ `frn → 卷内簇号`（含目录的
/// `$INDEX_ALLOCATION` 位置与常驻记录自身的簇位置，供调用方排同目录文件用）。
pub fn sort_plan_by_lcn(
    items: &mut [PlanItem],
    by_volume: &std::collections::HashMap<u8, std::collections::HashMap<u64, u64>>,
) {
    let vol_of = |p: &str| -> u8 {
        p.as_bytes()
            .first()
            .map(|c| c.to_ascii_uppercase())
            .unwrap_or(0)
    };
    let key_of = |vol: u8, frn: u64| -> Option<u64> {
        by_volume.get(&vol).and_then(|m| m.get(&frn)).copied()
    };
    items.sort_by(|a, b| {
        let va = vol_of(&a.path);
        let vb = vol_of(&b.path);
        va.cmp(&vb)
            .then_with(|| {
                let fa = key_of(va, a.frn);
                let fb = key_of(vb, b.frn);
                match (fa, fb) {
                    (Some(p), Some(q)) => p.cmp(&q),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                }
            })
            .then_with(|| a.path.as_bytes().cmp(b.path.as_bytes()))
    });
}

/// 代码/数据类（phase 1）全文抽取的大小下限，单位字节；默认 **0 = 全收**。
///
/// 这个口子只留给「盘太慢、愿意用覆盖率换时间」的人：实机 913k 代码文件里有
/// 613k 是 <4KB（占 67% 条目、只占 4% 字节）。**不要在生产上打开**——小文件
/// 恰恰是搜索命中率最高的那批（配置、片段、短笔记），而实测它们的数据读取几乎
/// 不耗时（`read` 只占 1%，见 `lcn_read_probe`），省不下多少时间却直接丢覆盖率。
pub fn min_code_bytes() -> u64 {
    std::env::var("FINDX_CONTENT_MIN_CODE_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

fn below_size_floor(size: u64, path: &str, floor: u64) -> bool {
    floor > 0 && size < floor && plan_class(path) == 1
}

fn is_office_lock_name(lower: &[u8]) -> bool {
    lower.starts_with(b"~$") || lower.starts_with(b".~lock.")
}

/// PDF 规划诊断：记录 PDF 被哪道闸挡掉（全轮限流 200 条）。
///
/// 计数必须是**全轮共享的原子量**：规划现在按块并行，若每处都给一个本地计数，
/// 「最多 200 条」就退化成「每个条目最多 200 条」，日志会被打爆。
fn pdf_skip_note(reason: &str, store: &IndexStore, idx: usize, n: &std::sync::atomic::AtomicU32) {
    if n.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
        if let Ok(p) = store.entry_display_path(idx) {
            pdf_diag_log(&format!("[pdf-plan] SKIP({reason}) {p}"));
        }
    }
}

/// 全局物理序描述符：不携带路径字符串，全量候选只需约 16–24B/条，
/// 用来在真正抽取前把整轮（而不是单个 10 万条分片）按卷 → LCN 全局排一次。
#[derive(Debug, Clone, Copy)]
pub struct PlanOrderEntry {
    pub idx: usize,
    pub phase: u8,
    pub volume: u8,
    pub lcn: Option<u64>,
    /// 文件 FRN（含序列号）；MFT `$DATA` 缓存预生成时无需回查索引条目。
    pub frn: u64,
}

/// 规划单个条目（原 plan_range_from_store 循环体）。统计写入 `st`；
/// `with_tags=false` 用于全局排序第一遍，只保留分类/物理位置所需字段。
fn plan_one_from_store(
    store: &IndexStore,
    vols: &[(String, String)],
    idx: usize,
    tag_map: &std::collections::HashMap<String, Vec<String>>,
    policy: &findx2_core::policy::CompiledPolicy,
    st: &mut BuildStats,
    pdf_n: &std::sync::atomic::AtomicU32,
    with_tags: bool,
) -> Option<PlanItem> {
    let e = &store.entries[idx];
    if e.is_dir_entry() || e.is_deleted() {
        return None;
    }
    st.scanned += 1;
    let mut lower_buf = [0u8; 256];
    // 1) 扩展名预检：无路径拼接、无 stat、无分配。
    let lower = store.name_lower_into(e, &mut lower_buf);
    let is_pdf = lower.ends_with(b".pdf");
    if is_office_lock_name(&lower) {
        if is_pdf { pdf_skip_note("lock", store, idx, pdf_n); }
        st.skipped += 1;
        return None;
    }
    if !lower_name_supported(&lower) {
        if is_pdf { pdf_skip_note("ext", store, idx, pdf_n); }
        st.skipped += 1;
        return None;
    }
    // 1b) 体积上限在规划阶段就剪掉（与 should_extract_known 同一套上限），
    // 避免超大文件进入 MFT 缓存生成/全局排序/抽取队列后才被逐个跳过。
    // size==0 可能是老索引未回填，保留到抽取阶段 stat 判定，不能误杀。
    let known_size = e.size as u64;
    if known_size > 0 && known_size > max_bytes_for_lower_name(&lower) {
        if is_pdf { pdf_skip_note("large", store, idx, pdf_n); }
        st.skipped += 1;
        return None;
    }
    if is_disk_image_name(&lower) {
        if is_pdf { pdf_skip_note("disk", store, idx, pdf_n); }
        st.skipped += 1;
        return None;
    }
    if is_generated_noise(&lower) {
        if is_pdf { pdf_skip_note("noise", store, idx, pdf_n); }
        st.skipped += 1;
        return None;
    }
    let p = match store.entry_display_path(idx) {
        Ok(p) => p,
        Err(_) => {
            st.failed += 1;
            if st.failed_samples.len() < 100 {
                st.failed_samples
                    .push(format!("规划失败：索引条目路径不可解析 idx={idx}"));
            }
            return None;
        }
    };
    let pl = p.to_lowercase();
    // 2) 依赖/缓存目录：策略之外的最后一道闸。
    if is_dep_or_cache_path(&pl) {
        if is_pdf { pdf_skip_note("dep", store, idx, pdf_n); }
        st.skipped += 1;
        return None;
    }
    // 3) 统一策略的全文作用域。
    if policy.is_excluded(&p, findx2_core::policy::Scope::Content) {
        if is_pdf { pdf_skip_note("policy", store, idx, pdf_n); }
        st.skipped += 1;
        return None;
    }
    // 4) 代码/数据类小文件的大小下限（默认 0 = 不设限）。
    if below_size_floor(e.size as u64, &pl, min_code_bytes()) {
        if is_pdf { pdf_skip_note("floor", store, idx, pdf_n); }
        st.skipped += 1;
        return None;
    }
    let mut slot = 0usize;
    let mut best = 0usize;
    for (i, (pre, _)) in vols.iter().enumerate() {
        if !pre.is_empty() && pl.starts_with(pre) && pre.len() >= best {
            best = pre.len();
            slot = i;
        }
    }
    if slot >= vols.len() {
        if is_pdf { pdf_skip_note("volume", store, idx, pdf_n); }
        st.failed += 1;
        if st.failed_samples.len() < 100 {
            st.failed_samples
                .push(format!("规划失败：路径不匹配任何卷 {p}"));
        }
        return None;
    }
    if vols[slot].0.starts_with("\\\\") {
        st.skipped += 1;
        return None;
    }
    let frn = store.frns.get(idx).copied().unwrap_or(0);
    let volume_serial = store.volumes.get(slot).map(|v| v.volume_serial).unwrap_or(0);
    let tags = if with_tags {
        lookup_doc_tags(tag_map, volume_serial, &vols[slot].1, frn, &p)
    } else {
        Vec::new()
    };
    let dir_frn = store.dirs.get(e.dir_idx as usize).map(|d| d.frn).unwrap_or(0);
    if is_pdf && pdf_n.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
        pdf_diag_log(&format!(
            "[pdf-plan] PLAN {} size={} attrs=0x{:x}",
            p, e.size, e.attrs
        ));
    }
    Some(PlanItem {
        frn,
        dir_frn,
        volume_key: vols[slot].1.clone(),
        path: p,
        mtime: e.mtime as u64,
        size: e.size,
        attrs: e.attrs,
        tags,
    })
}

/// 规划分片并行的块大小（条目数）。
///
/// 规划是纯内存只读工作（拼路径 + 策略判定 + 分类），条目之间互不依赖，但服务侧
/// 一直是**单线程**跑：真实 118 万库实测每 10 万条要 2.4–36.7 s（`content-timing.log`
/// 的 `规划 Nms`），12 片加起来 ≈2.6 min，是「全量重建 ≤3 min」里唯一还能靠并行直接
/// 砍掉的串行段。这里按块交给 rayon，块内保持原顺序、块间按 collect 顺序拼回，
/// 输出与串行**逐条等价**（顺序、统计都一样）。
const PLAN_PAR_CHUNK: usize = 16 * 1024;

/// 按块并行规划，结果按输入顺序拼回，并把各块统计合并回 `st`。
///
/// 等价性契约（见 `par_planner_matches_serial_order_and_stats` 单测）：
/// 输出序列 == 串行对同一 indices 序列 `filter_map` 的结果；`st` 的
/// scanned/skipped/failed 之和 == 串行累加值，失败样本仍只保留前 100 条。
fn plan_parallel<F>(
    indices: &[usize],
    st: &mut BuildStats,
    f: F,
) -> Vec<PlanItem>
where
    F: Fn(usize, &mut BuildStats, &std::sync::atomic::AtomicU32) -> Option<PlanItem>
        + Sync
        + Send,
{
    use rayon::prelude::*;
    // PDF 诊断限流计数：全轮共享一个原子量（否则并发下每个块各记 200 条，日志会被打爆）。
    let pdf_n = std::sync::atomic::AtomicU32::new(0);
    let parts: Vec<(Vec<PlanItem>, BuildStats)> = indices
        .par_chunks(PLAN_PAR_CHUNK)
        .map(|chunk| {
            let mut cst = BuildStats::default();
            let mut out = Vec::new();
            for &idx in chunk {
                if let Some(it) = f(idx, &mut cst, &pdf_n) {
                    out.push(it);
                }
            }
            (out, cst)
        })
        .collect();
    let mut out = Vec::with_capacity(parts.iter().map(|(v, _)| v.len()).sum());
    for (mut items, cst) in parts {
        out.append(&mut items);
        st.scanned += cst.scanned;
        st.failed += cst.failed;
        st.skipped += cst.skipped;
        if st.failed_samples.len() < 100 {
            let room = 100 - st.failed_samples.len();
            st.failed_samples
                .extend(cst.failed_samples.into_iter().take(room));
        }
    }
    out
}

pub fn plan_range_from_store(
    store: &IndexStore,
    vols: &[(String, String)],
    start: usize,
    end: usize,
    st: &mut BuildStats,
    policy: &findx2_core::policy::CompiledPolicy,
) -> Vec<PlanItem> {
    let tag_map = doc_tags_snapshot();
    let end = end.min(store.entries.len());
    let start = start.min(end);
    let indices: Vec<usize> = (start..end).collect();
    plan_parallel(&indices, st, |idx, cst, pdf_n| {
        plan_one_from_store(store, vols, idx, &tag_map, policy, cst, pdf_n, true)
    })
}

/// 按给定条目下标列表重新规划（全局物理序分片使用）。索引条目只追加不移动，
/// 第一遍扫描得到的下标在本轮内保持有效；统计只在这里计一次。
///
/// 1440 万条目 × 22 条策略规则在任何单核上都是几百微秒/条，所以这里按块并行、
/// 结果顺序拼回（与串行逐条等价，见 `plan_parallel`）。
pub fn plan_indices_from_store(
    store: &IndexStore,
    vols: &[(String, String)],
    indices: &[usize],
    st: &mut BuildStats,
    policy: &findx2_core::policy::CompiledPolicy,
) -> Vec<PlanItem> {
    let tag_map = doc_tags_snapshot();
    let len = store.entries.len();
    plan_parallel(indices, st, |idx, cst, pdf_n| {
        if idx >= len {
            return None;
        }
        plan_one_from_store(store, vols, idx, &tag_map, policy, cst, pdf_n, true)
    })
}

/// 对 [start,end) 做一遍轻量规划，输出每个候选的 (条目下标, 阶段, 卷, LCN) 描述符，
/// 供调用方做**整轮全局**物理位置排序（而不是逐 10 万条分片各排各的——那会让
/// HDD 每个分片都从盘头扫到盘尾，重复十几次全盘寻道）。
pub fn plan_order_from_store(
    store: &IndexStore,
    vols: &[(String, String)],
    start: usize,
    end: usize,
    policy: &findx2_core::policy::CompiledPolicy,
    lcn_tables: &std::collections::HashMap<u8, std::collections::HashMap<u64, u64>>,
) -> Vec<PlanOrderEntry> {
    let tag_map = doc_tags_snapshot();
    let end = end.min(store.entries.len());
    let start = start.min(end);
    // 全量 13.6M 条目逐条拼路径/过低配策略在单核上约 16s（实测），而抽取前的规划
    // 完全只读、彼此独立；按 64K 条目切块交给 rayon，既保持块内顺序稳定，又把
    // 这段固定成本压到多核并行。每个块用本地 BuildStats/pdf 计数，诊断计数以块
    // 为单位上限 200，不影响候选集合。
    const ORDER_SCAN_CHUNK: usize = 64 * 1024;
    let ranges: Vec<(usize, usize)> = (start..end)
        .step_by(ORDER_SCAN_CHUNK)
        .map(|s| (s, (s + ORDER_SCAN_CHUNK).min(end)))
        .collect();
    let parts: Vec<Vec<PlanOrderEntry>> = ranges
        .into_par_iter()
        .map(|(s, e)| {
            let mut st = BuildStats::default();
            let pdf_n = std::sync::atomic::AtomicU32::new(0);
            let mut out = Vec::new();
            for idx in s..e {
                if let Some(it) =
                    plan_one_from_store(store, vols, idx, &tag_map, policy, &mut st, &pdf_n, false)
                {
                    let volume = it
                        .path
                        .as_bytes()
                        .first()
                        .map(|c| c.to_ascii_uppercase())
                        .unwrap_or(0);
                    let lcn = lcn_tables
                        .get(&volume)
                        .and_then(|m| m.get(&it.frn))
                        .copied();
                    out.push(PlanOrderEntry {
                        idx,
                        phase: plan_class(&it.path),
                        volume,
                        lcn,
                        frn: it.frn,
                    });
                }
            }
            out
        })
        .collect();
    let mut out = Vec::new();
    for mut part in parts {
        out.append(&mut part);
    }
    out
}

/// 全局物理序：卷升序 → 有 LCN 的按簇号升序排在前、未命中的排同卷末尾 → 条目下标。
/// 与 `sort_plan_by_lcn` 语义一致，但作用在轻量描述符上。
pub fn sort_order_entries_by_lcn(v: &mut [PlanOrderEntry]) {
    v.sort_by(|a, b| {
        a.volume
            .cmp(&b.volume)
            .then_with(|| match (a.lcn, b.lcn) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then_with(|| a.idx.cmp(&b.idx))
    });
}

/// 长生命周期构建器：**一个 writer 贯穿整轮构建**。
///
/// 为什么需要它：旧实现每片都 `open_or_create` → 写入 → commit →
/// `finish_chunk`（等段合并）→ drop writer。实机测（13.5M 条目 / 831k 篇 /
/// 内容索引在 E: 机械盘）每片的固定成本是 **commit 5.5–8s + 段合并收尾 1–2s**，
/// 而一片里真正抽取的常常只有几十篇。10k 一片时 1350 片，光固定开销就是 2 小时；
/// 即使把片调到 100k，commit 仍占墙钟 55–67%。
///
/// 所以真正的解法是**别每片开关一次**：
/// - writer、抽取线程池、配置只建一次（`open`）；
/// - 中途 commit 由「条数 或 时间」节流，不再每片一次；
/// - 段合并交给 tantivy 后台线程边跑边合并，只在 `finish` 时等一次收敛；
/// - `drop(writer)` 也只有一次。
///
/// 搜索侧不受影响：构建期间的可见性本来就靠 `partial_content` 的只读快照
/// （它只看到已 commit 的段），所以「少 commit」只影响搜索能看到多少新文档，
/// 不影响正确性。
pub struct ContentBuilder {
    cidx: ContentIndex,
    cfg: BuildConfig,
    pool: rayon::ThreadPool,
    pool_threads: usize,
    cdir: std::path::PathBuf,
    /// 目录是本轮新建的（`rebuild` 或原本不存在）：出错时可以整目录删掉。
    fresh: bool,
    since_commit: std::cell::Cell<u64>,
    /// 自上次 commit 以来累计入队的正文字节数（轻量引擎按字节限批，避免 5 万篇
    /// 长代码文件把几百 MB 原文常驻在 pending 里）。
    since_commit_bytes: std::cell::Cell<u64>,
    /// 轻量引擎按字节限批的阈值（`FINDX_LIGHT_COMMIT_MB`，最小 8MiB，默认 96MiB）。
    /// 每个 `ContentBuilder` 打开时读取一次，避免进程级 `OnceLock` 让测试/多会话互相污染。
    light_commit_bytes: u64,
    /// 轻量引擎按篇数限批的阈值（`FINDX_LIGHT_COMMIT_DOCS`，最小 1000，默认 12 万）。
    /// 与字节阈值一起构成「段数预算」，见 `LIGHT_COMMIT_DOCS` 的注释。
    light_commit_docs: u64,
    /// 首个段是否已经提交过。首个段单独走很小的阈值，让 fresh build 在几秒内
    /// 就有已提交段可供「边建边搜」，不必等 12 万篇/120s。
    first_commit_done: std::cell::Cell<bool>,
    last_commit: std::cell::Cell<std::time::Instant>,
    /// W5：内容指纹 → 一次性抽取结果（跨批次/并发共享）。
    dedupe: Mutex<DedupeMap>,
    /// W4：bulk 直读会话（开关 / 阈值 / 按卷读取器缓存）。
    bulk: crate::bulk::BulkSession,
    /// 上游已按物理位置（LCN/路径）排好序时，保持批内顺序交给抽取线程，
    /// 避免按大小 LPT 重排把顺序读打散回随机寻道（service 在 LCN 顺序生效时打开）。
    preserve_batch_order: bool,
    /// 重建时的正文复用源（`None` = 全部重新抽取）。
    reuse: Option<Arc<ReuseSource>>,
    /// resync 模式：命中原库且 (size, mtime) 未变的文档**整篇跳过**（不抽、不搬、不写），
    /// 只抽取新增/变化的条目。配合「构建前不清空目录」，就把「重建 = 从零重写
    /// 4.66GB」变成「只打补丁」，这是对齐 WinShun（只增量、从不整库重写）的关键。
    resync: bool,
    /// 「索引里还有、磁盘上已经不存在」的文档键 `(卷, frn)`。
    /// 收尾时对它们 `delete_by_frn` 打墓碑——否则已删除文件仍会被 `content:` 搜出来，
    /// 点开却打不开，就是用户嘴里的「错查」。只记键，14.8 万条约 3.5MB。
    stale_keys: Mutex<Vec<(String, u64)>>,
    /// 本轮**至少成功入库过一篇**的卷。只有这些卷的 stale_keys 才会被真删：
    /// 整块盘离线/未挂载时，全部条目都会报「找不到文件」，那种情况一篇都成功不了，
    /// 于是全部保留，不会因为拔了个移动硬盘就把那盘正文清空。
    vol_ok: Mutex<std::collections::HashSet<String>>,
}

/// 全量重建（tmp + promote）时的正文复用源。
///
/// 重建语义是「从零写一份新库」，但 107 万篇里绝大多数根本没变；把它们已有的
/// 正文从旧库搬过来，等于把整轮构建 95% 的 PDF/Office 抽取开销换成一次解压。
///
/// 命中条件与追加构建的跳过条件**完全一致**：同一 (卷, frn) 且 `(size, mtime)`
/// 一字不差。任一不同都必须重新抽取——用旧正文就是「错查」。
pub struct ReuseSource {
    prev: Arc<ContentIndex>,
    reused: std::sync::atomic::AtomicU64,
    rejected: std::sync::atomic::AtomicU64,
    /// 命中/未命中各自的**累计耗时（纳秒）**，用于把「复用根本没省钱」这类问题
    /// 直接量出来：命中耗时该是几十微秒/篇，未命中才是真读盘。
    hit_ns: std::sync::atomic::AtomicU64,
    miss_ns: std::sync::atomic::AtomicU64,
}

impl ReuseSource {
    pub fn new(prev: Arc<ContentIndex>) -> Arc<Self> {
        Arc::new(Self {
            prev,
            reused: std::sync::atomic::AtomicU64::new(0),
            rejected: std::sync::atomic::AtomicU64::new(0),
            hit_ns: std::sync::atomic::AtomicU64::new(0),
            miss_ns: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// 命中则返回（抽取元数据、正文）；未命中返回 `None`，调用方照常抽取。
    pub fn take(
        &self,
        volume_key: &str,
        frn: u64,
        size: u64,
        mtime: u64,
    ) -> Option<(crate::extract::ExtractMeta, Arc<String>)> {
        let t0 = std::time::Instant::now();
        let hit = self.prev.reused_doc(volume_key, frn);
        let Some((rec, text)) = hit else {
            self.miss_ns
                .fetch_add(t0.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            return None;
        };
        if rec.size != size || rec.mtime != mtime {
            // 文件变了：绝不能用旧正文，必须重抽。
            self.rejected
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.miss_ns
                .fetch_add(t0.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        self.reused
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.hit_ns
            .fetch_add(t0.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        Some((extract_meta_from_record(&rec), text))
    }

    pub fn reused(&self) -> u64 {
        self.reused.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 构建期诊断：`(命中数, 拒绝数, 命中耗时秒, 未命中耗时秒)`。
    /// 用来把「复用到底省了多少」量出来，而不是只看命中率。
    pub fn timing(&self) -> (u64, u64, f64, f64) {
        (
            self.reused(),
            self.rejected(),
            self.hit_secs(),
            self.miss_secs(),
        )
    }

    /// 预判这条会不会命中复用（只查 key/size/mtime，不搬正文）。
    ///
    /// 用途：**预取与预热必须能跳过「反正会用旧正文」的条目**。重建时 86% 以上
    /// 的文档走复用，正文根本不会从盘上读；但预取线程仍然把这一批里每个纯文本
    /// 文件整篇读一遍、预热线程仍然把每个 PDF/Office 整篇读一遍再丢掉——这些读
    /// 完全白费，还会把抽取阶段挤在一条盘上。真实 118 万库实测：预取+预热在单线程
    /// 上把 1.07M 个文件读了一遍，重建墙钟 2,419s，而所有被计时的环节
    /// （抽取+stat+入库+commit）加起来正好也是 2,361s——线程累计 ≈ 墙钟，说明
    /// 「十几个抽取线程等于只有一条在干活」，时间全花在这层没人计时的读盘上。
    pub fn would_hit(&self, volume_key: &str, frn: u64, size: u64, mtime: u64) -> bool {
        match self.prev.reused_doc(volume_key, frn) {
            Some((rec, _text)) => rec.size == size && rec.mtime == mtime,
            None => false,
        }
    }

    pub fn rejected(&self) -> u64 {
        self.rejected.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 命中侧累计耗时（秒，线程累计口径）。
    pub fn hit_secs(&self) -> f64 {
        self.hit_ns.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e9
    }

    /// 未命中侧累计耗时（秒，线程累计口径，含 size/mtime 不符的拒绝）。
    pub fn miss_secs(&self) -> f64 {
        self.miss_ns.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e9
    }
}

/// 把持久化的位标志还原成抽取元数据。
///
/// 复用正文时不重新打开文件，但「含宏 / 加密 / 批注 / 隐藏内容」这些徽标必须
/// 原样带过去，否则重建一轮之后安全标记会集体丢失（用户看到的就是错数据）。
fn extract_meta_from_record(rec: &crate::light_store::DocMetaRecord) -> crate::extract::ExtractMeta {
    let bit = |n: u32| rec.flags & (1u64 << n) != 0;
    let mut facts = crate::facts::DocFacts::default();
    facts.macros = bit(0);
    facts.external_links = u32::from(bit(1));
    facts.signatures = u32::from(bit(2));
    facts.encrypted = bit(3);
    facts.old_format = bit(4);
    let mut flags = crate::facts::ContentFlags::default();
    flags.partial = bit(5);
    flags.has_comments = bit(6);
    flags.has_revisions = bit(7);
    flags.has_hidden_text = bit(8);
    flags.has_embedded = bit(9);
    flags.has_headers = bit(10);
    let ocr = u32::from(bit(11));
    crate::extract::ExtractMeta {
        facts,
        props: Default::default(),
        flags,
        ocr_images: ocr,
        ocr_chars: 0,
    }
}


/// 中途 commit 阈值：入库篇数到这个数就提交一次。
/// 这只是「搜索能看到多少新东西」的粒度，和正确性无关；数据在 writer 内存段里，
/// 正常收尾的 `finish` 一定会提交，崩溃时最多丢这一段（下次增量会补）。
const COMMIT_DOCS: u64 = 100_000;
/// 中途 commit 节流：距上次提交超过这么多秒、且确实写了新东西，才提交。
/// 实测本机一次 commit 要 5.5–8s（4.3GB 索引 + 机械盘），所以绝不能频繁提交。
const COMMIT_SECS: u64 = 60;

/// P2 轻量引擎的段数预算（默认值；可用 `FINDX_LIGHT_COMMIT_DOCS` /
/// `FINDX_LIGHT_COMMIT_MB` 现场覆盖）。
///
/// 为什么是「120k 篇 / 1GiB / 120s」而不是更小的值：这三个阈值决定整轮构建落多少段，
/// 段数决定收尾 optimize 要重写几遍全库。实测（1,073,968 篇 / 4.79GB）：
/// 5 万篇 + 96MiB + 30s → **197 段** → 收尾合并 3,155s（整轮 5,573s 的 57%）。
///
/// **字节阈值算的是「未压缩正文」而不是落盘体积**（`since_commit_bytes` 累加
/// `body.len()`）。2026-12-29 第四轮实测把这个口径差暴露了：阈值 384MiB 按压缩后
/// 体积算「≈13 段」，实际却落了 **35 段、平均每段仅 2–4 万篇**——因为 1.07M 篇的
/// 未压缩正文约 12–13 KB/篇（合计约 13GB），384MiB 只够装 3 万篇。段数没降下来，
/// 收尾又去合并 35 段（100k 篇 / 256MB 的批预算比单个段还小，只能两两并），
/// 变回了「重写全库好几遍」的老问题。
/// 因此按未压缩口径把预算提到 1GiB（≈8 万篇/段，1.07M 篇 ≈ 14 段 ≤ 合并目标 16），
/// 峰值多缓冲约 700MB，换掉整轮收尾合并。
const LIGHT_COMMIT_DOCS: u64 = 120_000;
const LIGHT_COMMIT_SECS: u64 = 120;
const LIGHT_COMMIT_BYTES: u64 = 1024 << 20;
/// 首个轻量段的小阈值：让构建开始几秒内就能在构建期搜索里看到第一批文档。
/// 只多落一个很小的段（整轮末尾 optimize 会合并），不改变后续 12 万篇/1GiB/120s
/// 的段数预算。
const LIGHT_FIRST_COMMIT_DOCS: u64 = 1_024;
const LIGHT_FIRST_COMMIT_BYTES: u64 = 8 << 20;
const LIGHT_FIRST_COMMIT_SECS: u64 = 5;
/// 删除对账的待删键上限：14.8 万条实测约 3.5MB，给到 60 万条留足余量又不至于失控。
const STALE_KEYS_CAP: usize = 600_000;

impl ContentBuilder {
    /// 打开（或按 `rebuild` 重建）构建目录，建好 writer 与抽取线程池。
    /// 开库耗时记进 `st.open_us`，方便和 commit / 抽取对比。
    pub fn open(cdir: &Path, rebuild: bool, st: &mut BuildStats) -> Result<Self> {
        let existed = cdir.exists();
        if rebuild && existed {
            std::fs::remove_dir_all(cdir)
                .map_err(|e| Error::Io(cdir.display().to_string(), e))?;
        }
        let fresh = rebuild || !existed;
        lower_self_priority();
        let t_open = std::time::Instant::now();
        let cidx = open_or_create(cdir)?;
        st.open_us += t_open.elapsed().as_micros() as u64;
        let cfg = BuildConfig::auto();
        let pool_threads = cfg.extract_threads.max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(pool_threads)
            .thread_name(|i| format!("findx-extract-{i}"))
            .start_handler(|_| lower_self_priority())
            .build()
            .map_err(|e| Error::Index(format!("抽取线程池创建失败: {e}")))?;
        let light_commit_bytes = std::env::var("FINDX_LIGHT_COMMIT_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v >= 8)
            .map(|v| v * 1024 * 1024)
            .unwrap_or(LIGHT_COMMIT_BYTES);
        let light_commit_docs = std::env::var("FINDX_LIGHT_COMMIT_DOCS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v >= 1_000)
            .unwrap_or(LIGHT_COMMIT_DOCS);
        Ok(Self {
            cidx,
            cfg,
            pool,
            pool_threads,
            cdir: cdir.to_path_buf(),
            fresh,
            since_commit: std::cell::Cell::new(0),
            since_commit_bytes: std::cell::Cell::new(0),
            light_commit_bytes,
            light_commit_docs,
            first_commit_done: std::cell::Cell::new(false),
            last_commit: std::cell::Cell::new(std::time::Instant::now()),
            dedupe: Mutex::new(HashMap::new()),
            bulk: crate::bulk::BulkSession::new(),
            preserve_batch_order: false,
            reuse: None,
            resync: false,
            stale_keys: Mutex::new(Vec::new()),
            vol_ok: Mutex::new(std::collections::HashSet::new()),
        })
    }

    pub fn cdir(&self) -> &Path {
        &self.cdir
    }

    /// 打开 resync 模式：命中原库且未变的文档整篇跳过（不抽、不搬、不写）。
    ///
    /// 前提是构建目录**就是原库**（不清空、不换 tmp），否则跳过的文档在新库里
    /// 根本不存在——那会变成「静默丢文档」。所以这里只在增量语义下开启。
    pub fn set_resync(&mut self, on: bool) {
        self.resync = on;
    }

    /// 设置正文复用源：没变（同卷同 frn、size 与 mtime 一字不差）的文档直接搬
    /// 旧库正文，跳过整条 IO/解析路径。重建（tmp + promote）时打开。
    pub fn set_reuse_source(&mut self, src: Arc<ReuseSource>) {
        self.reuse = Some(src);
    }

    pub fn is_fresh(&self) -> bool {
        self.fresh
    }

    /// 保持传入 items 的批内顺序（不按大小 LPT 重排）。用于上游已做 LCN/局部性排序的
    /// 机械盘重建，让抽取线程按物理顺序读取。
    pub fn set_preserve_batch_order(&mut self, yes: bool) {
        self.preserve_batch_order = yes;
    }

    /// 测试用：直接指定轻量引擎按字节限批阈值，避免测试修改进程级环境变量
    /// 与其他并行单测互相影响。
    #[cfg(test)]
    pub(crate) fn set_light_commit_bytes_for_test(&mut self, bytes: u64) {
        self.light_commit_bytes = bytes;
    }

    /// 当前 `ContentBuilder` 会话内 MFT `$DATA` 缓存直读/回退累计（用于构建日志验收）。
    pub fn mft_raw_stats(&self) -> crate::bulk::MftRawStats {
        self.bulk.mft_raw_stats()
    }

    /// 构建期诊断：抽取线程池线程数（并行度上限）。
    pub fn pool_threads(&self) -> usize {
        self.pool_threads
    }

    /// 构建期诊断：复用源的 `(命中数, 拒绝数, 命中耗时秒, 未命中耗时秒)`；
    /// 没启用复用时返回 `None`。命中耗时该是几十微秒/篇——若它跟墙钟同量级，
    /// 说明「复用」这条路才是瓶颈，而不是抽取。
    pub fn reuse_timing(&self) -> Option<(u64, u64, f64, f64)> {
        self.reuse.as_ref().map(|r| r.timing())
    }

    /// 中途 commit 的时机：够多篇，或者够久且确实有新东西。
    fn should_commit(&self) -> bool {
        let n = self.since_commit.get();
        if self.cidx.is_light() && !self.first_commit_done.get() && n > 0 {
            // 首段小阈值：1,024 篇 / 8MiB 正文 / 5 秒任一满足就提交，让 fresh build
            // 立即可搜；之后恢复常规段数预算。
            if n >= LIGHT_FIRST_COMMIT_DOCS
                || self.since_commit_bytes.get() >= LIGHT_FIRST_COMMIT_BYTES
                || self.last_commit.get().elapsed().as_secs() >= LIGHT_FIRST_COMMIT_SECS
            {
                return true;
            }
        }
        // P2 轻量引擎：每 12 万篇 / 384MiB 正文 / 120 秒落一个不可变段。
        //
        // 这三个阈值是**段数预算**，不是「搜索能看到多少新东西」的问题：整轮构建落多少
        // 段，直接决定收尾 optimize 要重写几遍全库。真实 118 万库实测（2026-12-29 第三轮）：
        // 旧阈值 5 万篇/96MiB/30s 在 1,073,968 篇、4.79GB 上落了 **197 段**，收尾
        // optimize 把 197 → 14 段重写了两遍全库，机械盘上耗 **3,155s**，占整轮 92.9 分钟
        // 的 57%（抽取+入库本身只有 1,490s）。
        //
        // 改成 12 万篇/384MiB/120s 后，同一语料约 1,074k/120k = 9 段、4.79GB/384MB ≈ 13 段，
        // 段数直接落在合并目标 16 以内，收尾那次「终局合并」基本无事可做。
        // 峰值内存代价约 +300MB（pending 正文缓冲变大），相对 31.8GB 机器可接受；
        // 现场仍可用 FINDX_LIGHT_COMMIT_MB / FINDX_LIGHT_COMMIT_DOCS 调。
        let (docs_limit, secs_limit) = if self.cidx.is_light() {
            (self.light_commit_docs, LIGHT_COMMIT_SECS)
        } else {
            (COMMIT_DOCS, COMMIT_SECS)
        };
        let bytes_limit = if self.cidx.is_light() {
            self.light_commit_bytes
        } else {
            u64::MAX
        };
        n >= docs_limit
            || self.since_commit_bytes.get() >= bytes_limit
            || (n > 0 && self.last_commit.get().elapsed().as_secs() >= secs_limit)
    }

    /// 跑一片：抽取 + 入库。**不** commit、**不**等段合并、**不**关 writer，
    /// 所以同一片之后可以继续跑下一片，固定开销只在 `open` / `finish` 各付一次。
    ///
    /// 普通通道每批 `cfg.batch`（默认 ~1024）回调一次；低速大文件通道按线程数切小批，
    /// 使峰值内存与取消延迟都受线程数约束。`progress` 返回 false 即中止（`Err(Error::Cancelled)`）。
    /// `st` 跨分片累加（调用方持有）。
    pub fn run(
        &self,
        items: &[PlanItem],
        st: &mut BuildStats,
        // 抽取线程覆盖：不同通道（大文件/特定格式）用它调整并发，避免抢资源。
        extract_threads_override: Option<usize>,
        mut progress: impl FnMut(&BuildStats) -> bool,
    ) -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    enum BuildMsg {
        Doc(DocMeta, String, u64, bool),
        Batch {
            skipped: u64,
            missing: u64,
            failed: u64,
            samples: Vec<String>,
            encrypted: u64,
            rights_managed: u64,
            needs_ocr: u64,
            too_large: u64,
            damaged: u64,
            /// 本批阶段计时（微秒）：预过滤 stat、抽取、阻塞在入队上的等待。
            stat_us: u64,
            extract_us: u64,
            send_us: u64,
            /// W5：本批去重命中数（复用已有抽取结果，未重复抽取）。
            dedup_hits: u64,
            /// W4：本批 bulk 直读成功次数 / 字节数 / 回退次数与原因样本。
            bulk_reads: u64,
            bulk_bytes: u64,
            bulk_fallbacks: u64,
            bulk_reasons: Vec<String>,
            /// 本批按卷汇总：`(卷键, 尝试数, 抽取微秒)`。
            per_volume: Vec<(String, u64, u64)>,
            /// 本批按格式汇总：`(格式桶, 篇数, 抽取微秒)`，用于定位具体阻塞的进程池。
            per_ext: Vec<(&'static str, u64, u64)>,
        },
    }

    /// 单项抽取结果 + 该项自己的阶段计时。
    ///
    /// 计时随结果一起回传，汇总统一在单线程消费者侧做——抽取跑在 12 个 rayon 线程上，
    /// 百万级条目用原子/锁累加反而会污染测量本身。
    struct ExtractOutcome {
        outcome: Option<std::result::Result<(DocMeta, String, u64), Error>>,
        stat_us: u64,
        extract_us: u64,
        volume: String,
        /// 文件引用号。删除对账要靠它定位库里的旧文档（`delete_by_frn`）。
        frn: u64,
        dedup_hit: bool,
        bulk_read_bytes: u64,
        bulk_fallback: Option<&'static str>,
        /// 格式桶（pdf/docx/xlsx/pptx/ole/text），仅诊断汇总用。
        kind: &'static str,
    }

    const SAMPLE_PER_BATCH: usize = 16;

    let cfg = self.cfg;
    // 墙钟基准：各阶段计时是**线程累计**（12 个抽取线程各记各的），
    // 不加这行就会把 271s 的线程累计当成 23s 的实际耗时来读。
    let t_build = std::time::Instant::now();
    let cidx = &self.cidx;
    // 删除对账的收集器：只能借引用进 producer 闭包（self 带 Cell，不是 Sync）。
    let stale_keys_ref = &self.stale_keys;
    let vol_ok_ref = &self.vol_ok;
    // 重建复用源（`None` 时就等价于原来的「全部重新抽取」）。
    let reuse_ref = self.reuse.as_deref();
    let mut cancelled = false;
    let mut fatal: Option<Error> = None;

    // 抽取线程池：常态复用 `open` 建好的那个（避免每片重建 12 条线程），
    // 只有低并发通道（大文件）传入不同线程数时才临时建一个。
    let tmp_pool;
    let extract_pool: &rayon::ThreadPool = match extract_threads_override {
        Some(n) if n.max(1) != self.pool_threads => {
            tmp_pool = rayon::ThreadPoolBuilder::new()
                .num_threads(n.max(1))
                .thread_name(|i| format!("findx-extract-low-{i}"))
                .start_handler(|_| lower_self_priority())
                .build()
                .map_err(|e| Error::Index(format!("抽取线程池创建失败: {e}")))?;
            &tmp_pool
        }
        _ => &self.pool,
    };

    let cancel = AtomicBool::new(false);
    // 有界队列：抽取快于入库时阻塞生产者（背压），不会把整盘文本堆内存。
    let (tx, rx) = mpsc::sync_channel::<BuildMsg>(cfg.queue.max(16));
    // 按卷累计：(尝试数, 抽取微秒, 入库微秒)。生产者在抽取侧只带回单批数据，
    // 汇总一律在单线程消费者做——机械盘与 SSD 的差距要靠这个拆开看。
    let mut vol_time: std::collections::HashMap<String, (u64, u64, u64)> =
        std::collections::HashMap::new();

    // 启动即回调一次，让调用方（service）第一时间看到状态、也让“取消”在抽取前生效。
    if !progress(st) {
        cancelled = true;
        cancel.store(true, Ordering::Relaxed);
    }
    // W4：拥挤目录整批预计算（只在 bulk 开关开启时需要）。
    let crowded = if self.bulk.enabled {
        crowded_dirs(items, &self.bulk.thresholds)
    } else {
        HashSet::new()
    };
    let crowded_ref = &crowded;
    let dedupe_ref = &self.dedupe;
    let bulk_ref = &self.bulk;
    let preserve_batch_order = self.preserve_batch_order;
    let dedupe_on = !matches!(
        std::env::var("FINDX_DEDUPE").as_deref().map(str::trim),
        Ok("0") | Ok("off") | Ok("false")
    );
    // 富文档顺序预热开关：默认开。热盘上它只是多一遍页缓存命中，冷盘/机械盘上
    // 它把「每篇一次随机寻道」换成「一遍顺序读」，实测冷热差 15–25×。
    let warm_rich = !matches!(
        std::env::var("FINDX_WARM_RICH").as_deref().map(str::trim),
        Ok("0") | Ok("off") | Ok("false")
    );
    // 预热句柄复用开关（默认开）：预热时打开的句柄（PDF/Office）直接交给 worker，
    // 省掉 worker 侧按路径二次 open。留这个开关只为做同条件的 A/B 基准。
    let pdf_handle_reuse = !matches!(
        std::env::var("FINDX_PDF_HANDLE_REUSE").as_deref().map(str::trim),
        Ok("0") | Ok("off") | Ok("false")
    );
    let warm_docs = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let warm_bytes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let handle_reused = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let warm_open_us = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let warm_read_us = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    // resync 模式：未变文档**整篇跳过**（既不抽也不搬），计数用于对外说明
    // 「这一轮到底重写了多少篇」——resync 的理想值是 0。
    let resync = self.resync;
    let resync_kept = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let resync_kept_ref = resync_kept.clone();
    let warm_docs_pf = warm_docs.clone();
    let warm_bytes_pf = warm_bytes.clone();
    let warm_open_us_pf = warm_open_us.clone();
    let warm_read_us_pf = warm_read_us.clone();
    // 预热留下的富文档句柄：抽取侧取走后直接交给 worker，不再二次按路径打开。
    //
    // 键必须是 **（分片号, 批内下标）**。预取线程会提前把下一片也预热并塞进同一张表，
    // 只用批内下标做键时两片同一下标的句柄会互相覆盖——交给 worker 的就是**另一篇
    // 文档的句柄**，抽取结果张冠李戴（实测 1500 篇里 58 篇正文串了别人的内容）。
    let handle_files: std::sync::Arc<std::sync::Mutex<HashMap<(usize, usize), std::fs::File>>> =
        std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
    let handle_files_pf = handle_files.clone();
    let handle_files_extract = handle_files.clone();
    let handle_reused_cnt = handle_reused.clone();

    std::thread::scope(|scope| {
        // 生产者：分批并行抽取，结果入队。
        // 注意必须 move：tx 的所有权随闭包一起结束，消费者才能看到通道关闭；
        // 否则 tx 活到 scope 结束，消费者会永远等不到 EOF（实测卡死）。
        let cancel_ref = &cancel;
        let chunk_size = run_chunk_size(cfg.batch, extract_threads_override);
        let producer = scope.spawn(move || {
            lower_self_priority();
            let mut throttle = IoThrottle::new(cfg.read_mbps);
            let chunks: Vec<&[PlanItem]> = items.chunks(chunk_size).collect();
            if chunks.is_empty() {
                return;
            }
            let (pf_req_tx, pf_req_rx) = mpsc::sync_channel::<usize>(0);
            let (pf_res_tx, pf_res_rx) = mpsc::sync_channel::<(usize, HashMap<usize, Vec<u8>>)>(0);
            // 双缓冲预取：后台线程在当前批抽取/入库期间按 LCN 顺序预取下一批。
            // 此前预取、抽取、入库串行，机械盘大块读时 CPU 全池空等；重叠后
            // 下一批的顺序读成本由当前批的抽取时间掩盖，取消则靠关闭请求通道退出。
            std::thread::scope(|pf| {
                let chunks_for_pf = &chunks;
                let bulk_for_pf = bulk_ref;
                let crowded_for_pf = crowded_ref;
                // 预取/预热线程也要看得到复用源：会用旧正文的条目一律不读盘。
                let reuse_for_pf = if std::env::var_os("FINDX_PREFETCH_SKIP_REUSE").is_some() {
                    None
                } else {
                    reuse_ref
                };
                let pf_handle = pf.spawn(move || {
                    lower_self_priority();
                    for ci in pf_req_rx {
                        let map = prefetch_batch(
                            chunks_for_pf[ci],
                            bulk_for_pf,
                            crowded_for_pf,
                            reuse_for_pf,
                        );
                        // 同一批里先把富文档按物理序读进页缓存，再交批次给生产者。
                        // 顺序必须与 prefetch_batch 一致地按 batch 顺序推进，才等于
                        // 盘上的 LCN 升序；两者都在同一线程上，不会互相抢磁头。
                        if warm_rich {
                            let (w, files) = warm_rich_batch(chunks_for_pf[ci], reuse_for_pf);
                            if w.docs > 0 {
                                warm_docs_pf.fetch_add(w.docs, Ordering::Relaxed);
                                warm_bytes_pf.fetch_add(w.bytes, Ordering::Relaxed);
                                warm_open_us_pf.fetch_add(w.open_us, Ordering::Relaxed);
                                warm_read_us_pf.fetch_add(w.read_us, Ordering::Relaxed);
                            }
                            if !files.is_empty() {
                                merge_warm_handles(&handle_files_pf, ci, files);
                            }
                        }
                        if pf_res_tx.send((ci, map)).is_err() {
                            break;
                        }
                    }
                });
                let mut pending_prefetch: HashMap<usize, Vec<u8>> = if pf_req_tx.send(0).is_ok() {
                    pf_res_rx.recv().map(|(_, m)| m).unwrap_or_default()
                } else {
                    HashMap::new()
                };
                for (ci, &batch) in chunks.iter().enumerate() {
                    if cancel_ref.load(Ordering::Relaxed) {
                        break;
                    }
                    // S4：交互搜索活跃时在批边界让路（最多 1500 ms），搜索静默后自动继续。
                    crate::guard::yield_to_search(1500);
                    let next_requested = if ci + 1 < chunks.len() {
                        pf_req_tx.send(ci + 1).is_ok()
                    } else {
                        false
                    };
                // LPT 调度：当前批按文件大小降序投入 rayon，大文件/大 PDF 先跑，
            // 避免 1024 篇一批里最后一篇巨型文档拖住整批 barrier 形成长尾。
            let mut cost_order: Vec<usize> = (0..batch.len()).collect();
            // 诊断/调优开关：上游已按物理位置（LCN/路径）排序时，批量内再按大小 LPT
            // 重排会把相邻文件打散成随机读；保留原顺序让 rayon 连续切片顺序读取。
            if !preserve_batch_order && std::env::var_os("FINDX_BUILD_PRESERVE_ORDER").is_none() {
                cost_order.sort_unstable_by(|&a, &b| batch[b].size.cmp(&batch[a].size));
            }
            // 当前批的预取结果由后台线程提前备好（首批为同步等待，避免额外线程空转）。
            let prefetched = Mutex::new(std::mem::take(&mut pending_prefetch));
            let prefetched_ref = &prefetched;
            let extracted: Vec<ExtractOutcome> =
                    extract_pool.install(|| {
                        cost_order
                            .par_iter()
                            .map(|&idx| {
                                let item = &batch[idx];
                                if cancel_ref.load(Ordering::Relaxed) {
                                    // 取消后不再启动新文件；正在解析的单个大文件仍等其线程返回。
                                    return ExtractOutcome {
                                        outcome: None,
                                        stat_us: 0,
                                        extract_us: 0,
                                        volume: item.volume_key.clone(),
                                        frn: item.frn,
                                        dedup_hit: false,
                                        bulk_read_bytes: 0,
                                        bulk_fallback: None,
                                        kind: "cancelled",
                                    };
                                }
                                let path = Path::new(&item.path);
                                // 重建复用：没变的文档（同卷同 frn、size 与 mtime 一字不差）
                                // 直接搬旧库正文，跳过本来最贵的 PDF/Office 抽取。
                                // 命中判定必须在 IO 之前，否则省下来的只是解析、读盘照旧。
                                if let Some(rs) = reuse_ref {
                                    if let Some((meta, text)) =
                                        rs.take(&item.volume_key, item.frn, item.size, item.mtime)
                                    {
                                        // resync 模式：这篇在旧库里已经是最新的，
                                        // 既不用抽也不用搬——直接什么都不做。
                                        // 这是「重建」能压进分钟级的唯一原因：
                                        // 不变的文档**不产生任何写放大**。
                                        if resync {
                                            resync_kept_ref.fetch_add(1, Ordering::Relaxed);
                                            return ExtractOutcome {
                                                outcome: None,
                                                stat_us: 0,
                                                extract_us: 0,
                                                volume: item.volume_key.clone(),
                                        frn: item.frn,
                                                dedup_hit: false,
                                                bulk_read_bytes: 0,
                                                bulk_fallback: None,
                                                kind: "unchanged",
                                            };
                                        }
                                        let fp = crate::doctext::fingerprint_bytes(text.as_bytes());
                                        return ExtractOutcome {
                                            outcome: Some(Ok((
                                                DocMeta {
                                                    frn: item.frn,
                                                    volume_id: item.volume_key.clone(),
                                                    path: item.path.clone(),
                                                    mtime: item.mtime,
                                                    size: item.size,
                                                    meta,
                                                    tags: item.tags.clone(),
                                                    fingerprint: Some(fp),
                                                },
                                                text.as_str().to_owned(),
                                                // 没有读盘，别把它记成读取字节（否则限速会误判）。
                                                0u64,
                                            ))),
                                            stat_us: 0,
                                            extract_us: 0,
                                            volume: item.volume_key.clone(),
                                        frn: item.frn,
                                            dedup_hit: false,
                                            bulk_read_bytes: 0,
                                            bulk_fallback: None,
                                            kind: "reused",
                                        };
                                    }
                                }
                                // 交互搜索优先：每个文件开始读盘前检查一次，搜索活跃时先让路
                                // （16 个抽取线程都会停在这里，只保留已在解析的那几个文件）。
                                crate::guard::yield_to_search(3000);
                                // 用索引里的 size/attrs 判定，免掉这次 stat：
                                // 冷盘上 metadata() 13–18ms/篇，10 万篇就是 1800s
                                // 线程累计（占 42%），而它要的信息索引里全有。
                                let t_stat = std::time::Instant::now();
                                let eligible =
                                    should_extract_known(path, item.size, item.attrs).is_some();
                                let stat_us = t_stat.elapsed().as_micros() as u64;
                                if !eligible {
                                    if is_pdf_path(&item.path) && pdf_diag_on() {
                                        pdf_diag_log(&format!(
                                            "[pdf-diag] SKIP {} size={} attrs=0x{:x}",
                                            item.path, item.size, item.attrs
                                        ));
                                    }
                                    return ExtractOutcome {
                                        outcome: None,
                                        stat_us,
                                        extract_us: 0,
                                        volume: item.volume_key.clone(),
                                        frn: item.frn,
                                        dedup_hit: false,
                                        bulk_read_bytes: 0,
                                        bulk_fallback: None,
                                        kind: "ineligible",
                                    };
                                }
                                let ext = ext_lower_of(&item.path);
                                let plain_bytes = crate::bulk::bytes_extractable(&ext);
                                let mut fp: Option<[u8; 16]> = None;
                                let mut pre: Option<Vec<u8>> = None;
                                let mut bulk_read_bytes = 0u64;
                                let mut bulk_fallback: Option<&'static str> = None;
                                let t0 = std::time::Instant::now();
                                let prefetched_bytes = if bulk_ref.enabled {
                                    prefetched_ref
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .remove(&idx)
                                } else {
                                    None
                                };
                                if let Some(bytes) = prefetched_bytes {
                                    bulk_read_bytes = bytes.len() as u64;
                                    fp = Some(crate::doctext::fingerprint_bytes(&bytes));
                                    pre = Some(bytes);
                                } else if bulk_ref.enabled {
                                    if !plain_bytes {
                                        bulk_fallback = Some("rich_or_image");
                                    } else if crowded_ref.contains(&parent_dir_key(&item.path)) {
                                        bulk_fallback = Some("crowded_dir");
                                    } else if let Some(root) = crate::bulk::drive_root(&item.path) {
                                        match bulk_ref.fetch(
                                            &root,
                                            item.frn,
                                            &item.path,
                                            item.size,
                                            crate::bulk::win_attrs_from_packed(item.attrs),
                                            item.mtime,
                                        ) {
                                            crate::bulk::BulkFetch::Read(bytes) => {
                                                bulk_read_bytes = bytes.len() as u64;
                                                fp = Some(crate::doctext::fingerprint_bytes(&bytes));
                                                pre = Some(bytes);
                                            }
                                            crate::bulk::BulkFetch::Fallback(r) => {
                                                bulk_fallback = Some(r)
                                            }
                                        }
                                    } else {
                                        bulk_fallback = Some("non_drive");
                                    }
                                }
                                // 单次读取：bulk 回退（拥挤目录/超过阈值/不支持卷）时，
                                // 纯文本 ≤16MiB 直接一次读入完成指纹+解码，避免旧路径
                                // fingerprint_path 与 extract_plain 两次全量读盘。
                                const SINGLE_READ_MAX_BYTES: u64 = 16 * 1024 * 1024;
                                if pre.is_none()
                                    && plain_bytes
                                    && item.size > 0
                                    && item.size <= SINGLE_READ_MAX_BYTES
                                {
                                    if let Ok(bytes) = read_plain_file_guarded(path, item.size) {
                                        fp = Some(crate::doctext::fingerprint_bytes(&bytes));
                                        pre = Some(bytes);
                                    }
                                }
                                let t0 = t0;
                                let mut dedup_hit = false;
                                // 预热留下的 PDF 句柄：同一篇文件不再按路径打开第二次。
                                // 用 RefCell 是因为下面 `extracted_one` 在多个互斥分支里
                                // 各调用一次（去重槽 get_or_init / 直抽），闭包必须是 Fn。
                                let warm_file = std::cell::RefCell::new(
                                    handle_files_extract
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .remove(&(ci, idx)),
                                );
                                let extracted_one = |pre: &Option<Vec<u8>>| match pre {
                                    Some(b) => crate::extract::extract_text_from_bytes(path, b),
                                    None => {
                                        let h = if pdf_handle_reuse {
                                            warm_file.borrow_mut().take()
                                        } else {
                                            None
                                        };
                                        if h.is_some() {
                                            handle_reused_cnt
                                                .fetch_add(1, Ordering::Relaxed);
                                        }
                                        crate::extract::extract_text_with_file(path, h)
                                    }
                                };
                                // W5 内容指纹去重：同指纹只抽取一次（并发重复等待首个结果）。
                                // 纯文本已在上面的单次读取里拿到 bytes，可直接算指纹；富文档
                                // （PDF/Office/图片）之前用 fingerprint_path_sampled 在 worker
                                // 解析前把文件再读一遍——小 Office 文档会整文件读两次，机械盘上
                                // 把阶段 0 拖慢数分钟。改为抽取成功后按正文算指纹（与 index 层
                                // fingerprint=None 时的回退一致），文档仍有 96-bit 指纹并可去重
                                // 存储；重复富文档的提取不在预去重阶段拦截。
                                let outcome: Option<std::result::Result<DedupOutcome, Error>> =
                                    if dedupe_on {
                                        let fp_opt = match fp {
                                            Some(f) => Some(f),
                                            None if plain_bytes => {
                                                crate::doctext::fingerprint_path_sampled(path).ok()
                                            }
                                            None => None,
                                        };
                                        if let Some(f) = fp_opt {
                                            let slot = {
                                                let mut map = dedupe_ref
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner());
                                                map.entry(f)
                                                    .or_insert_with(|| Arc::new(OnceLock::new()))
                                                    .clone()
                                            };
                                            let mut init = false;
                                            let out = slot
                                                .get_or_init(|| {
                                                    init = true;
                                                    match extracted_one(&pre) {
                                                        Ok(t) => DedupOutcome::Ok {
                                                            meta: t.meta,
                                                            text: Arc::new(t.text),
                                                            raw_bytes: t.raw_bytes,
                                                        },
                                                        Err(e) if e.is_cloud_unavailable() => {
                                                            DedupOutcome::Cloud
                                                        }
                                                        Err(e) => DedupOutcome::Err(e.to_string()),
                                                    }
                                                })
                                                .clone();
                                            dedup_hit = !init;
                                            fp = Some(f);
                                            Some(match out {
                                                DedupOutcome::Err(msg) => {
                                                    Err(Error::Extract(item.path.clone(), msg))
                                                }
                                                other => Ok(other),
                                            })
                                        } else {
                                            Some(extracted_one(&pre).map(|t| DedupOutcome::Ok {
                                                meta: t.meta,
                                                text: Arc::new(t.text),
                                                raw_bytes: t.raw_bytes,
                                            }))
                                        }
                                    } else {
                                        Some(extracted_one(&pre).map(|t| DedupOutcome::Ok {
                                            meta: t.meta,
                                            text: Arc::new(t.text),
                                            raw_bytes: t.raw_bytes,
                                        }))
                                    };
                                if fp.is_none() {
                                    if let Some(Ok(DedupOutcome::Ok { text, .. })) = outcome.as_ref() {
                                        fp = Some(crate::doctext::fingerprint_bytes(text.as_bytes()));
                                    }
                                }
                                let dt = t0.elapsed();
                                let extract_us = dt.as_micros() as u64;
                                if dt.as_secs() >= 10 {
                                    eprintln!("[content] slow extract {:?} {}", dt, item.path);
                                }
                                if is_pdf_path(&item.path) && pdf_diag_on() {
                                    match &outcome {
                                        Some(Ok(DedupOutcome::Ok { text, .. })) => pdf_diag_log(&format!(
                                            "[pdf-diag] OK {} chars={}",
                                            item.path,
                                            text.chars().count()
                                        )),
                                        Some(Err(e)) => {
                                            pdf_diag_log(&format!("[pdf-diag] FAIL {} -> {e}", item.path))
                                        }
                                        _ => {}
                                    }
                                }
                                ExtractOutcome {
                                    outcome: match outcome {
                                        None => None,
                                        Some(Err(e)) => Some(Err(e)),
                                        Some(Ok(DedupOutcome::Cloud)) => None,
                                        Some(Ok(DedupOutcome::Err(msg))) => {
                                            Some(Err(Error::Extract(item.path.clone(), msg)))
                                        }
                                        Some(Ok(DedupOutcome::Ok {
                                            meta,
                                            text,
                                            raw_bytes,
                                        })) => Some(Ok((
                                            DocMeta {
                                                frn: item.frn,
                                                volume_id: item.volume_key.clone(),
                                                path: item.path.clone(),
                                                mtime: item.mtime,
                                                size: item.size,
                                                meta,
                                                tags: item.tags.clone(),
                                                fingerprint: fp,
                                            },
                                            (*text).clone(),
                                            raw_bytes,
                                        ))),
                                    },
                                    stat_us,
                                    extract_us,
                                    volume: item.volume_key.clone(),
                                        frn: item.frn,
                                    dedup_hit,
                                    bulk_read_bytes,
                                    bulk_fallback,
                                    kind: ext_kind_of(&item.path),
                                }
                            })
                            .collect()
                    });

                let mut skipped = 0u64;
                let mut missing = 0u64;
                let mut failed = 0u64;
                let mut encrypted = 0u64;
                let mut rights_managed = 0u64;
                let mut needs_ocr = 0u64;
                let mut too_large = 0u64;
                let mut damaged = 0u64;
                let mut samples: Vec<String> = Vec::new();
                let mut dedup_hits = 0u64;
                let mut bulk_reads = 0u64;
                let mut bulk_bytes = 0u64;
                let mut bulk_fallbacks = 0u64;
                let mut bulk_reasons: Vec<String> = Vec::new();
                // 本批计时：随 Batch 消息回传，消费者单线程累加进 BuildStats。
                let (mut stat_us, mut extract_us, mut send_us) = (0u64, 0u64, 0u64);
                let mut per_volume: std::collections::HashMap<String, (u64, u64)> =
                    std::collections::HashMap::new();
                // 按格式汇总：(篇数, 抽取微秒)。PDF/Office/OLE 各自走不同进程池，
                // 只有分开计才能看出到底哪个池在串行拖尾。
                let mut per_ext: std::collections::HashMap<&'static str, (u64, u64)> =
                    std::collections::HashMap::new();
                for item in extracted {
                    let ke = per_ext.entry(item.kind).or_default();
                    ke.0 += 1;
                    ke.1 += item.extract_us;
                    stat_us += item.stat_us;
                    extract_us += item.extract_us;
                    dedup_hits += u64::from(item.dedup_hit);
                    if item.bulk_read_bytes > 0 {
                        bulk_reads += 1;
                        bulk_bytes += item.bulk_read_bytes;
                    }
                    if let Some(reason) = item.bulk_fallback {
                        bulk_fallbacks += 1;
                        if bulk_reasons.len() < SAMPLE_PER_BATCH {
                            bulk_reasons.push(reason.to_string());
                        }
                    }
                    let vol = per_volume.entry(item.volume.clone()).or_default();
                    vol.0 += 1;
                    vol.1 += item.extract_us;
                    match item.outcome {
                        None => {
                            skipped += 1;
                            // 跳过也证明这条路径是活的（resync 命中 / 直接复用旧正文 /
                            // 类型不抽取）：只要不是"找不到文件"，这个卷就是可读的。
                            if matches!(item.kind, "unchanged" | "reused") {
                                if let Ok(mut ok) = vol_ok_ref.lock() {
                                    if !ok.contains(&item.volume) {
                                        ok.insert(item.volume.clone());
                                    }
                                }
                            }
                        }
                        Some(Err(e)) if e.is_path_missing() => {
                            skipped += 1;
                            missing += 1;
                            // 索引里还有、磁盘上已经没了：库里若还留着它的正文，
                            // 用户会搜到一篇打不开的文档（假命中）。收尾统一打墓碑。
                            if let Ok(mut v) = stale_keys_ref.lock() {
                                if v.len() < STALE_KEYS_CAP {
                                    v.push((item.volume.clone(), item.frn));
                                }
                            }
                        }
                        Some(Err(e)) => {
                            failed += 1;
                            match e.reason() {
                                Some(crate::error::ExtractReason::Encrypted) => encrypted += 1,
                                Some(crate::error::ExtractReason::RightsManaged) => {
                                    rights_managed += 1
                                }
                                Some(crate::error::ExtractReason::NeedsOcr) => needs_ocr += 1,
                                Some(crate::error::ExtractReason::TooLarge) => too_large += 1,
                                Some(crate::error::ExtractReason::Damaged) => damaged += 1,
                                _ => {}
                            }
                            if samples.len() < SAMPLE_PER_BATCH {
                                samples.push(format!("{e}"));
                            }
                        }
                        Some(Ok((meta, text, raw_bytes))) => {
                            throttle.add(raw_bytes);
                            if let Ok(mut ok) = vol_ok_ref.lock() {
                                if !ok.contains(&item.volume) {
                                    ok.insert(item.volume.clone());
                                }
                            }
                            // 阻塞在这里 = 入库侧跟不上（队列满），这正是要量出来的背压。
                            let t_send = std::time::Instant::now();
                            let sent = tx.send(BuildMsg::Doc(meta, text, raw_bytes, item.dedup_hit));
                            send_us += t_send.elapsed().as_micros() as u64;
                            if sent.is_err() {
                                return; // 消费者已退出（取消）
                            }
                        }
                    }
                }
                if tx
                    .send(BuildMsg::Batch {
                        skipped,
                        missing,
                        failed,
                        samples,
                        encrypted,
                        rights_managed,
                        needs_ocr,
                        too_large,
                        damaged,
                        stat_us,
                        extract_us,
                        send_us,
                        dedup_hits,
                        bulk_reads,
                        bulk_bytes,
                        bulk_fallbacks,
                        bulk_reasons,
                        per_volume: per_volume
                            .into_iter()
                            .map(|(k, (n, us))| (k, n, us))
                            .collect(),
                        per_ext: per_ext
                            .into_iter()
                            .map(|(k, (n, us))| (k, n, us))
                            .collect(),
                    })
                    .is_err()
                {
                    return;
                }
                if next_requested {
                    pending_prefetch = pf_res_rx
                        .recv()
                        .map(|(_, map)| map)
                        .unwrap_or_default();
                }
                }
                drop(pf_req_tx);
                let _ = pf_handle.join();
            });
        });

        // 消费者（主线程）：写倒排 + 汇报进度。抽取在别的线程并行推进。
        // 轻量引擎的 commit 只做纯段构建/落盘，不依赖 writer 状态；放到后台线程后
        // 消费者可以继续把后续文档写进新的 pending 缓冲，提取与段构建/磁盘写入重叠，
        // 不再每 5 万篇把整条流水线停住几百毫秒。下一次触发 commit 前先 join 上一次。
        let light_engine = cidx.is_light();
        let mut async_commit: Option<
            std::thread::ScopedJoinHandle<'_, (Result<()>, u64)>,
        > = None;
        for msg in rx {
            match msg {
                BuildMsg::Doc(mut meta, text, raw_bytes, _dedup_hit) => {
                    // 入库消费者也定期让路：搜索活跃时暂停继续压入倒排/CPU，
                    // 而不是在队头继续消化 512 篇积压把查询 CPU 挤掉。
                    if self.since_commit.get() % 64 == 0 {
                        crate::guard::yield_to_search(1500);
                    }
                    let t0 = std::time::Instant::now();
                    st.encrypted += u64::from(meta.meta.facts.encrypted);
                    st.rights_managed += u64::from(meta.meta.facts.rights_managed);
                    st.partial += u64::from(meta.meta.flags.partial);
                    if meta.meta.ocr_images > 0 {
                        st.ocr_docs += 1;
                        st.ocr_images += meta.meta.ocr_images as u64;
                    }
                    // 单文档入库文本上限：超限按**字符边界**截断，并**显式标注 partial**。
                    // 大文件只占候选的 0.4%，却贡献 68% 的字节量；不截断构建慢 2.9 倍。
                    // 关键是不能静默：命中截断的文档带 `partial_reasons`，
                    // 搜索结果能看出「只索引了前 N MB」，而不是假装搜不到就是没有。
                    let cap = crate::extract::indexed_text_cap()
                        .min(crate::extract::max_text_bytes());
                    let body = crate::extract::truncate_text(&text, cap);
                    if body.len() < text.len() {
                        meta.meta.flags.partial = true;
                        st.partial += 1;
                        let reason = format!("content_truncated_{}mb", cap / (1024 * 1024));
                        if !meta.meta.flags.partial_reasons.iter().any(|r| r == &reason) {
                            meta.meta.flags.partial_reasons.push(reason);
                        }
                    }
                    let t_index = std::time::Instant::now();
                    let indexed = cidx.index_doc(&meta, body);
                    let index_us = t_index.elapsed().as_micros() as u64;
                    st.index_us += index_us;
                    vol_time.entry(meta.volume_id.clone()).or_default().2 += index_us;
                    match indexed {
                        Ok(()) => {
                            st.extracted += 1;
                            st.bytes += raw_bytes;
                        }
                        Err(e) => {
                            st.failed += 1;
                            if st.failed_samples.len() < 100 {
                                st.failed_samples
                                    .push(format!("入库失败 {}: {e}", meta.path));
                            }
                        }
                    }
                    let dt = t0.elapsed();
                    if dt.as_secs() >= 10 {
                        eprintln!("[content] slow index {:?} {}", dt, meta.path);
                    }
                    self.since_commit.set(self.since_commit.get() + 1);
                    self.since_commit_bytes
                        .set(self.since_commit_bytes.get() + body.len() as u64);
                    if self.should_commit() {
                        // 段构建/落盘是整轮构建里最重的写 IO 之一；搜索活跃时
                        // 先等查询/静默窗口过去再提交，避免提交把查询盘面占满。
                        crate::guard::yield_to_search(3000);
                        let mut committed: Result<()> = Ok(());
                        if light_engine {
                            if let Some(handle) = async_commit.take() {
                                match handle.join() {
                                    Ok((res, us)) => {
                                        st.commit_us += us;
                                        committed = res;
                                    }
                                    Err(_) => {
                                        committed = Err(Error::Index(
                                            "轻量段后台提交线程异常退出".into(),
                                        ));
                                    }
                                }
                            }
                            if committed.is_ok() {
                                self.last_commit.set(std::time::Instant::now());
                                self.since_commit.set(0);
                                self.since_commit_bytes.set(0);
                                self.first_commit_done.set(true);
                                // 段已落盘（文本去重由段内 96-bit print 完成），清空
                                // 跨批去重表，避免百万文档构建期间常驻上百万条 DedupeSlot。
                                self.dedupe
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clear();
                                let cidx_ref = cidx;
                                async_commit = Some(scope.spawn(move || {
                                    lower_self_priority();
                                    let t_commit = std::time::Instant::now();
                                    let r = commit_retry(cidx_ref);
                                    (r, t_commit.elapsed().as_micros() as u64)
                                }));
                            }
                        } else {
                            let t_commit = std::time::Instant::now();
                            committed = commit_retry(cidx);
                            st.commit_us += t_commit.elapsed().as_micros() as u64;
                            self.last_commit.set(std::time::Instant::now());
                            self.since_commit.set(0);
                            self.since_commit_bytes.set(0);
                        }
                        if let Err(e) = committed {
                            fatal = Some(e);
                            cancel.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
                BuildMsg::Batch {
                    skipped,
                    missing,
                    failed,
                    samples,
                    encrypted,
                    rights_managed,
                    needs_ocr,
                    too_large,
                    damaged,
                    stat_us,
                    extract_us,
                    send_us,
                    dedup_hits,
                    bulk_reads,
                    bulk_bytes,
                    bulk_fallbacks,
                    bulk_reasons,
                    per_volume,
                    per_ext,
                } => {
                    st.stat_us += stat_us;
                    st.extract_us += extract_us;
                    st.send_us += send_us;
                    st.dedup_hits += dedup_hits;
                    st.bulk_reads += bulk_reads;
                    st.bulk_bytes += bulk_bytes;
                    st.bulk_fallbacks += bulk_fallbacks;
                    for (kind, n, us) in per_ext {
                        let e = st.per_ext.entry(kind.to_string()).or_default();
                        e.0 += n;
                        e.1 += us;
                    }
                    if st.bulk_fallback_reasons.len() < 100 {
                        let room = 100 - st.bulk_fallback_reasons.len();
                        st.bulk_fallback_reasons
                            .extend(bulk_reasons.into_iter().take(room));
                    }
                    for (vol, attempts, us) in per_volume {
                        let e = vol_time.entry(vol).or_default();
                        e.0 += attempts;
                        e.1 += us;
                    }
                    st.skipped += skipped;
                    st.missing += missing;
                    st.failed += failed;
                    st.encrypted += encrypted;
                    st.rights_managed += rights_managed;
                    st.needs_ocr += needs_ocr;
                    st.too_large += too_large;
                    st.damaged += damaged;
                    if st.failed_samples.len() < 100 {
                        let room = 100 - st.failed_samples.len();
                        st.failed_samples.extend(samples.into_iter().take(room));
                    }
                    if !progress(st) {
                        cancel.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }
        // 收尾：等最后一次后台 commit 真正结束；失败同样按致命错误返回。
        if let Some(handle) = async_commit.take() {
            match handle.join() {
                Ok((res, us)) => {
                    st.commit_us += us;
                    if let Err(e) = res {
                        if fatal.is_none() {
                            fatal = Some(e);
                        }
                    }
                }
                Err(_) => {
                    if fatal.is_none() {
                        fatal = Some(Error::Index("轻量段后台提交线程异常退出".into()));
                    }
                }
            }
        }
        // 主线程退出接收（正常结束/取消/致命错误）→ 生产者 send 失败并退出。
        let _ = producer.join();
    });

    st.warm_docs = warm_docs.load(Ordering::Relaxed);
    st.warm_bytes = warm_bytes.load(Ordering::Relaxed);
    st.warm_open_us = warm_open_us.load(Ordering::Relaxed);
    st.warm_read_us = warm_read_us.load(Ordering::Relaxed);
    st.handle_reused = handle_reused.load(Ordering::Relaxed);
    st.resync_kept = resync_kept.load(Ordering::Relaxed);
    // 重建复用计数由复用源自己累计（跨分片持续累加，取总数即可）。
    if let Some(rs) = reuse_ref {
        st.unchanged_reused = rs.reused();
    }

    // 阶段耗时汇总：调并发 / 批大小 / 排序顺序之前先看这两行，别再盲调。
    if st.stat_us + st.extract_us + st.send_us + st.index_us + st.commit_us + st.open_us > 0 {
        let s = |us: u64| us as f64 / 1e6;
        findx2_core::progress!(
            "内容索引阶段（墙钟 {:.1}s，抽取/入库为线程累计）：抽取 {:.1}s · stat {:.1}s · 等入库 {:.1}s · 入库 {:.1}s · commit {:.1}s · 开库 {:.1}s · 收尾 {:.1}s · 尾段 {:.1}s（成功 {} 篇）",
            t_build.elapsed().as_secs_f64(),
            s(st.extract_us),
            s(st.stat_us),
            s(st.send_us),
            s(st.index_us),
            s(st.commit_us),
            s(st.open_us),
            s(st.finish_us),
            s(st.tail_us),
            st.extracted
        );
        if !vol_time.is_empty() {
            let mut rows: Vec<(&String, &(u64, u64, u64))> = vol_time.iter().collect();
            rows.sort_by_key(|(_, (_, ex, _))| std::cmp::Reverse(*ex));
            let line = rows
                .iter()
                .map(|(vol, (n, ex, ix))| {
                    format!("{}: {} 条目/抽取 {:.1}s/入库 {:.1}s", vol, n, s(*ex), s(*ix))
                })
                .collect::<Vec<_>>()
                .join(" · ");
            findx2_core::progress!("内容索引按卷：{line}");
        }
        // 富文档顺序预热：给了篇数/字节，就能和 `per_ext` 的抽取耗时对照——
        // 预热覆盖到的格式（pdf/office）若仍慢，说明慢在解析不在读盘。
        if st.warm_docs > 0 {
            findx2_core::progress!(
                "内容索引预热：{} 篇 / {:.1} MB 已按物理序读入页缓存（open {:.1}s · read {:.1}s，{:.1} ms/篇；句柄复用 {} 篇）",
                st.warm_docs,
                st.warm_bytes as f64 / (1024.0 * 1024.0),
                st.warm_open_us as f64 / 1e6,
                st.warm_read_us as f64 / 1e6,
                (st.warm_open_us + st.warm_read_us) as f64 / 1000.0 / st.warm_docs as f64,
                st.handle_reused
            );
        }
        // 按格式：一眼看出是 pdfium 池、IFilter 池还是纯文本读盘在吃掉墙钟。
        if !st.per_ext.is_empty() {
            let mut rows: Vec<(&String, &(u64, u64))> = st.per_ext.iter().collect();
            rows.sort_by_key(|(_, (_, us))| std::cmp::Reverse(*us));
            let line = rows
                .iter()
                .map(|(kind, (n, us))| {
                    let ms = if *n > 0 { *us as f64 / 1000.0 / *n as f64 } else { 0.0 };
                    format!("{kind}: {n} 篇/抽取 {:.1}s/{ms:.1} ms/篇", s(*us))
                })
                .collect::<Vec<_>>()
                .join(" · ");
            findx2_core::progress!("内容索引按格式：{line}");
        }
    }

    // 出错/取消：不在这里 commit，也不删目录——交给调用方决定。
    // 目录是本轮新建的（`fresh`）时可以整目录丢掉（wrapper / 服务各自处理）。
    if let Some(e) = fatal {
        return Err(e);
    }
    if cancelled {
        return Err(Error::Cancelled);
    }
    Ok(())
}

    /// 收尾：最后一次 commit + （可选）终局合并 / 等后台合并收敛 + 关 writer。
    ///
    /// `optimize = true` 把所有段并成单段（查询最省、体积最小，但 O(n²) 很贵，
    /// 只该在整轮最后一刻用一次）；否则只等后台合并把段数收敛到个位数。
    pub fn finish(self, optimize: bool, st: &mut BuildStats) -> Result<u64> {
        let t_tail = std::time::Instant::now();
        // 删除对账必须排在 commit 之前：墓碑要跟这一轮一起落盘。
        st.purged += self.purge_stale();
        crate::guard::yield_to_search(3000);
        let t_commit = std::time::Instant::now();
        let committed = commit_retry(&self.cidx);
        st.commit_us += t_commit.elapsed().as_micros() as u64;
        committed?;
        if optimize {
            crate::guard::yield_to_search(3000);
            if let Err(e) = self.cidx.optimize() {
                eprintln!("[content] 终局合并跳过（不影响使用）: {e}");
            }
        } else {
            // 等 tantivy 后台合并**跑完**：不显式 wait 的话，一个 writer 被 drop 时
            // 已排队的自动合并会被丢掉，段数只增不减（实测 1247 段）。
            // 段越多 upsert 的 delete_term 越慢（5,443 条目/s 掉到 666 条目/s）。
            let t_finish = std::time::Instant::now();
            if let Err(e) = self.cidx.finish_chunk() {
                eprintln!("[content] 分片收尾跳过: {e}");
            }
            st.finish_us += t_finish.elapsed().as_micros() as u64;
        }
        let docs = self.cidx.num_docs();
        // 显式 drop 并计时：writer 析构会等后台线程收摊，这段耗时否则会
        // 落在「墙钟和计数对不上账」的黑洞里。
        let Self { cidx, .. } = self;
        drop(cidx);
        st.tail_us += t_tail.elapsed().as_micros() as u64;
        Ok(docs)
    }

    /// 删除对账：把「索引里还有、磁盘上已经没了」的文档打墓碑。
    ///
    /// 这是「不能错查」的兜底：文件被删掉后，正文若还留在库里，`content:` 会把它
    /// 搜出来，点开却打不开，用户就是在被错查。判定信号来自本轮抽取时的
    /// `NotFound`（`Error::is_path_missing`），不需要再扫一遍全库。
    ///
    /// 只删「本轮至少成功入库过一篇」的卷：整块盘离线时所有条目都会报找不到，
    /// 这种全盘级信号不能拿来清正文。
    fn purge_stale(&self) -> u64 {
        let stale = match self.stale_keys.lock() {
            Ok(mut v) => std::mem::take(&mut *v),
            Err(_) => return 0,
        };
        if stale.is_empty() {
            return 0;
        }
        let ok = match self.vol_ok.lock() {
            Ok(g) => g.clone(),
            Err(_) => return 0,
        };
        let mut deleted = 0u64;
        for (vol, frn) in &stale {
            if !ok.contains(vol) {
                continue;
            }
            // 库里本来就没有这篇（上一轮已经没写进去）时不要打空墓碑：
            // 14.8 万条空墓碑只是白写一遍段、白占空间。
            if self.cidx.indexed_size_mtime(vol, *frn).is_none() {
                continue;
            }
            if self.cidx.delete_by_frn(vol, *frn).is_ok() {
                deleted += 1;
            }
        }
        deleted
    }
}

/// 一次性构建（CLI / 测试 / 单片调用）：开 → 跑 → 收尾。
///
/// 服务侧的**分片**构建不要用它——那样每片都要重开 writer、重 commit、重等合并，
/// 实测每片固定成本 6–8s。服务请用 [`ContentBuilder`] 贯穿整轮。
///
/// 流水线：自适应子批次 × rayon 并行抽取（stat + 解码 + Office/PDF 解析，
/// IO 与 CPU 混合主导）→ 同批并行入库（ASCII 快道/结巴分词/写入，纯 CPU 主导，
/// tantivy 多线程 writer）。子批次定界内存；入库顺序不保证（doc id 仅内部使用，
/// 搜索按分排序）。低配机自动降线程/堆/读盘速率，并把进程降为后台优先级。
/// 增量复用：把「已经入库且 (size, mtime) 一字不差」的条目从待抽取列表里去掉，
/// 返回被跳过的篇数。
///
/// 为什么要这一步：追加构建会在**同一目录**上 upsert，没变的文档本来就有正文和
/// 倒排，重新抽一遍等于把同一段文本再解析、再压缩、再写一遍段。1.07M 文档里
/// 每天真正变化的通常只有千分之几，所以「第二次之后的构建」能直接从小时级降到
/// 分钟级，瓶颈回到规划与 commit。
///
/// 只在**追加**语义下安全：重建会走 tmp 目录 + promote，跳过就等于丢文档，因此
/// 调用方必须先确认这次构建写的就是既有目录。
pub fn retain_unchanged_skipped(
    prev: &crate::index::ContentIndex,
    items: &mut Vec<PlanItem>,
) -> u64 {
    let before = items.len();
    items.retain(|it| {
        !matches!(
            prev.indexed_size_mtime(&it.volume_key, it.frn),
            Some((size, mtime)) if size == it.size && mtime == it.mtime
        )
    });
    (before - items.len()) as u64
}

pub fn build_from_plan(
    items: &[PlanItem],
    cdir: &Path,
    rebuild: bool,
    st: &mut BuildStats,
    // 结束是否做终局段合并（O(n²)，只该在整轮最后一片传 true）。
    optimize_at_end: bool,
    extract_threads_override: Option<usize>,
    progress: impl FnMut(&BuildStats) -> bool,
) -> Result<u64> {
    let b = ContentBuilder::open(cdir, rebuild, st)?;
    let fresh = b.is_fresh();
    match b.run(items, st, extract_threads_override, progress) {
        Ok(()) => b.finish(optimize_at_end, st),
        Err(e) => {
            // 未 commit 的半成品段不会被下次打开看见，但文件会占盘。
            drop(b);
            if fresh {
                let _ = std::fs::remove_dir_all(cdir);
            }
            Err(e)
        }
    }
}

/// CLI 独占路径：规划 + 执行一遍（持锁全程，调用方保证无并发写）。
/// `progress` 透传给 `build_from_plan`（启动 + 每 1024 回调，false 即中止）；
/// 结束时再回调一次（返回值忽略）。时间节流（如 5 秒打一次日志）由调用方
/// 闭包内部完成，库侧不代劳（否则会把取消信号也节流掉）。
pub fn build_from_store(
    store: &IndexStore,
    cdir: &Path,
    rebuild: bool,
    mut progress: impl FnMut(&BuildStats) -> bool,
) -> Result<BuildStats> {
    eprintln!("[content] plan start entries={}", store.entries.len());
    let vols = build_vols(store);
    let policy = compiled_policy_for_store(store);
    let mut st = BuildStats::default();
    let mut items = plan_range_from_store(store, &vols, 0, store.entries.len(), &mut st, &policy);
    prioritize_plan(&mut items);
    eprintln!(
        "[content] plan done candidates={} skipped={}",
        items.len(),
        st.skipped
    );
    let docs = build_from_plan(&items, cdir, rebuild, &mut st, true, None, |s| progress(s))?;
    st.docs = docs;
    progress(&st);
    Ok(st)
}

/// `run` 的批大小：低速大文件通道（ `extract_threads_override = Some(n)` ）把整批大文件
/// 一次性全部送进 rayon；大 PDF 会让 1024 篇批同时驻留数十亿字节文本，且取消/进度要等
/// 整批 barrier 才生效。改为每次只投一轮线程数（上限 16）的文件，控内存并缩短取消延迟。
fn run_chunk_size(batch: usize, extract_threads_override: Option<usize>) -> usize {
    let batch = batch.max(1);
    match extract_threads_override {
        Some(n) => n.clamp(1, 16).min(batch),
        None => batch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 并行规划必须与串行**逐条等价**：顺序一致、scanned/skipped/failed 一致、
    /// 失败样本仍只留前 100 条。
    ///
    /// 这是「规划并行化」唯一的正确性风险点：块间 collect 顺序、统计合并、
    /// 诊断限流计数。任何一处错都会让候选集合或统计口径变样，而候选集合错了
    /// 就是漏抽/多抽文件——宁可慢也不能错，所以用等价性单测钉死。
    #[test]
    fn par_planner_matches_serial_order_and_stats() {
        // 跨多个 PLAN_PAR_CHUNK（16K），覆盖「尾部不足一块」的情形。
        let indices: Vec<usize> = (0..70_013usize).collect();

        // 串行参照实现（就是并行前的原逻辑）。
        let mut serial_st = BuildStats::default();
        let mut serial: Vec<PlanItem> = Vec::new();
        for &idx in &indices {
            let mut cst = BuildStats::default();
            let item = fake_plan_one(idx, &mut cst);
            serial_st.scanned += cst.scanned;
            serial_st.failed += cst.failed;
            serial_st.skipped += cst.skipped;
            if serial_st.failed_samples.len() < 100 {
                let room = 100 - serial_st.failed_samples.len();
                serial_st
                    .failed_samples
                    .extend(cst.failed_samples.into_iter().take(room));
            }
            if let Some(it) = item {
                serial.push(it);
            }
        }

        // 并行实现
        let mut par_st = BuildStats::default();
        let par = plan_parallel(&indices, &mut par_st, |idx, cst, _pdf| {
            fake_plan_one(idx, cst)
        });

        assert_eq!(par.len(), serial.len(), "候选条数必须与串行一致");
        for (a, b) in par.iter().zip(serial.iter()) {
            assert_eq!(a.path, b.path, "顺序必须与串行一致（否则 LCN 顺序读会被打乱）");
            assert_eq!(a.frn, b.frn);
        }
        assert_eq!(par_st.scanned, serial_st.scanned, "scanned 必须一致");
        assert_eq!(par_st.skipped, serial_st.skipped, "skipped 必须一致");
        assert_eq!(par_st.failed, serial_st.failed, "failed 必须一致");
        assert_eq!(
            par_st.failed_samples, serial_st.failed_samples,
            "失败样本的内容与 100 条上限都必须与串行一致"
        );
    }

    /// 测试用的确定性「规划单条」：每 7 条跳过一条、每 997 条失败一条，其余产出。
    fn fake_plan_one(idx: usize, st: &mut BuildStats) -> Option<PlanItem> {
        st.scanned += 1;
        if idx % 997 == 0 {
            st.failed += 1;
            if st.failed_samples.len() < 100 {
                st.failed_samples.push(format!("fake fail {idx}"));
            }
            return None;
        }
        if idx % 7 == 0 {
            st.skipped += 1;
            return None;
        }
        Some(PlanItem {
            frn: idx as u64,
            dir_frn: (idx / 100) as u64,
            volume_key: "D".to_string(),
            path: format!("D:\\t\\{idx}.txt"),
            mtime: idx as u64,
            size: 16,
            attrs: 0x20,
            tags: Vec::new(),
        })
    }

    /// 段数预算不变式：在真实 118 万库的实测规模上，默认 commit 阈值必须让整轮
    /// 构建落下的段数 ≤ 合并目标（16），否则收尾 optimize 又要重写全库两遍
    /// ——2026-12-29 第三轮全量重建就因此多花了 3,155s（占整轮 57%）。
    ///
    /// 这条测试是「按实测语料校准常量」的护栏：以后谁再把阈值调小，
    /// 段数一超标就会在这里失败，而不是等到一次 90 分钟的重建跑完才发现。
    #[test]
    fn light_commit_budget_keeps_segments_below_merge_target() {
        // 实测语料：1,073,968 篇 / 4.79GB（第三轮 promote 后的库）。
        //
        // 关键：`FINDX_LIGHT_COMMIT_MB` 的字节计数是**未压缩正文**长度
        // （`since_commit_bytes += body.len()`），不是落盘体积。第四轮实测反推：
        // 1,073,968 篇在 384MiB 阈值下落了 35 段 → 每段 ≈ 33.6 万篇? 不，是
        // 每段 2–4 万篇 → 每篇未压缩正文约 12–13 KB。这里按 13 KB/篇 建模，
        // 并断言「按未压缩口径算出来的段数也必须 ≤ 合并目标」。
        let docs = 1_073_968u64;
        let raw_per_doc_kb = 13u64; // 第四轮 35 段 × 384MiB ÷ 1.074M 篇反推
        let raw_bytes = docs * raw_per_doc_kb * 1024;
        let compressed_bytes = 4_790_000_000u64; // 落盘 4.79GB，仅作对照
        let by_docs = docs.div_ceil(LIGHT_COMMIT_DOCS);
        let by_raw = raw_bytes.div_ceil(LIGHT_COMMIT_BYTES);
        let by_compressed = compressed_bytes.div_ceil(LIGHT_COMMIT_BYTES);
        let segs = by_docs.max(by_raw);
        assert!(
            segs <= 16,
            "默认 commit 阈值按未压缩口径会落 {segs} 段（篇数 {by_docs} / 未压缩 {by_raw} \
             / 压缩后 {by_compressed}），超过合并目标 16，收尾要重写全库多遍"
        );
        assert!(LIGHT_COMMIT_SECS >= 60, "时间阈值太小会把段数打成时间驱动");
    }

    /// 「边建边搜」fresh build 专用：首个轻量段必须在几秒/千余篇内提交，
    /// 否则没有旧库时搜索要等到 12 万篇/120s 才有第一批可见结果。
    #[test]
    fn light_first_commit_triggers_early_then_returns_to_budget() {
        let case = tempfile::tempdir().unwrap();
        let mut st = BuildStats::default();
        let b = ContentBuilder::open(&case.path().join("c1"), true, &mut st).unwrap();
        assert!(!b.should_commit(), "no docs -> no commit");
        b.since_commit.set(1);
        assert!(!b.should_commit(), "1 tiny doc just written -> wait briefly");
        b.last_commit.set(
            std::time::Instant::now() - std::time::Duration::from_secs(LIGHT_FIRST_COMMIT_SECS + 1),
        );
        assert!(b.should_commit(), "first commit must trigger by elapsed time");
        // 模拟首段已提交：之后 1 篇不再触发，只有回到常规预算才提交。
        b.since_commit.set(0);
        b.since_commit_bytes.set(0);
        b.last_commit.set(std::time::Instant::now());
        b.first_commit_done.set(true);
        b.since_commit.set(1);
        assert!(!b.should_commit(), "after first commit, tiny batches must not commit");
        b.since_commit.set(LIGHT_COMMIT_DOCS);
        assert!(b.should_commit(), "normal docs budget still applies");

        let mut st2 = BuildStats::default();
        let b2 = ContentBuilder::open(&case.path().join("c2"), true, &mut st2).unwrap();
        b2.since_commit.set(LIGHT_FIRST_COMMIT_DOCS);
        assert!(b2.should_commit(), "first commit must trigger by docs count");
    }

    /// 实测抽取流水线的**真实并发度**（`(抽取+入库线程累计) / 墙钟`）。
    ///
    /// 为什么需要它：生产重建 1,073,968 篇（86% 复用命中）花了 2,419s 墙钟，而
    /// 抽取+stat+入库+commit 的线程累计合计 2,361s——两者几乎相等，意味着
    /// **十六个抽取线程只跑出了一条核的吞吐**。这个基准就是把这个比值打出来：
    /// 正常应接近线程数（例如 8），接近 1 就是串行化。
    ///
    /// 跑法：`cargo test -p findx2-content --lib -- --ignored --nocapture --exact build::tests::bench_pipeline_concurrency`
    #[test]
    #[ignore]
    fn bench_pipeline_concurrency() {
        for threads in [1usize, 4, 8] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("docs");
            std::fs::create_dir_all(&src).unwrap();
            let body = "x".repeat(2048);
            let mut items = Vec::new();
            for i in 0..3000usize {
                let p = src.join(format!("d{i}.txt"));
                std::fs::write(&p, format!("{body}{i}")).unwrap();
                let m = std::fs::metadata(&p).unwrap();
                let mut it = plan_item("c", &p.display().to_string());
                it.frn = i as u64 + 1;
                it.size = m.len();
                it.mtime = 7;
                items.push(it);
            }
            let cdir = dir.path().join("c.content");
            let mut st = BuildStats::default();
            let t0 = std::time::Instant::now();
            build_from_plan(&items, &cdir, true, &mut st, false, Some(threads), |_| true).unwrap();
            let wall = t0.elapsed().as_secs_f64();
            let busy = (st.extract_us + st.index_us) as f64 / 1e6;
            eprintln!(
                "threads={threads} 墙钟={wall:.2}s 线程累计={busy:.2}s 并发度={:.2} 抽取={:.2}s 入库={:.2}s 成功={}",
                busy / wall,
                st.extract_us as f64 / 1e6,
                st.index_us as f64 / 1e6,
                st.extracted
            );
        }
    }

    #[test]
    fn low_concurrency_channel_chunks_by_thread_count() {        assert_eq!(run_chunk_size(1024, None), 1024);
        assert_eq!(run_chunk_size(1024, Some(2)), 2);
        assert_eq!(run_chunk_size(1024, Some(8)), 8);
        assert_eq!(run_chunk_size(4, Some(8)), 4);
        assert_eq!(run_chunk_size(0, None), 1);
        assert_eq!(run_chunk_size(1024, Some(0)), 1);
        assert_eq!(run_chunk_size(1024, Some(64)), 16);
    }

    /// 按格式分桶只用于诊断：必须把三套抽取器（pdfium / IFilter / Office zip）
    /// 和纯文本分开，否则同一个 `extract_us` 无法归因到具体进程池。
    #[test]
    fn ext_kind_buckets_map_extractors_not_extensions() {
        assert_eq!(ext_kind_of(r"D:\a\b.pdf"), "pdf");
        assert_eq!(ext_kind_of(r"D:\a\b.PDF"), "pdf");
        assert_eq!(ext_kind_of(r"D:\a\old.doc"), "ole");
        assert_eq!(ext_kind_of(r"D:\a\old.ppt"), "ole");
        assert_eq!(ext_kind_of(r"D:\a\mail.msg"), "ole");
        assert_eq!(ext_kind_of(r"D:\a\doc.docx"), "docx");
        assert_eq!(ext_kind_of(r"D:\a\book.xls"), "xlsx");
        assert_eq!(ext_kind_of(r"D:\a\deck.pptx"), "pptx");
        assert_eq!(ext_kind_of(r"D:\a\notes.txt"), "text");
        // 无扩展名/未知扩展名不能 panic，一律落 text 桶。
        assert_eq!(ext_kind_of(r"D:\a\README"), "text");
    }

    /// 预热只吃富文档：纯文本走 bulk 整读预取（字节会被真正用上），超限大文件
    /// 由 worker 自己整读。这条单测锁的是「别把 44.9GB 富文档再读第二遍」。
    #[test]
    fn warm_rich_batch_reads_rich_docs_and_skips_plain_and_oversized() {
        // 同进程里别的用例会改全局索引口径（`set_index_kinds` / 大小上限），
        // 不先钉回全量就会随用例执行顺序偶发失配。
        crate::extract::set_index_kinds(0);
        crate::extract::set_size_limit_profile(crate::extract::SizeLimitProfile::FindxDefault);
        let dir = std::env::temp_dir().join(format!(
            "findx2-warm-rich-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pdf = dir.join("a.pdf");
        let txt = dir.join("b.txt");
        std::fs::write(&pdf, b"%PDF-1.4 warm me").unwrap();
        std::fs::write(&txt, b"plain text goes through bulk prefetch").unwrap();

        let mk = |path: &std::path::Path, size: u64| {
            let mut it = plan_item("C:", &path.to_string_lossy());
            it.size = size;
            it
        };
        let pdf_size = std::fs::metadata(&pdf).unwrap().len();
        let batch = vec![
            mk(&pdf, pdf_size),
            mk(&txt, 40),
            // 超过 96MiB 的门槛但文件不存在：既不预热也不报错
            mk(&dir.join("huge.pdf"), WARM_RICH_MAX_BYTES + 1),
        ];
        let pdf_eligible = crate::extract::should_extract_known(&pdf, pdf_size, 0).is_some();
        let (warm, files) = warm_rich_batch(&batch, None);
        // 纯文本与超限条目**任何情况下**都不该被预热（这两条不受全局口径影响）。
        assert!(warm.docs <= 1, "纯文本/超限条目不该进预热: docs={}", warm.docs);
        if pdf_eligible {
            assert_eq!(warm.docs, 1, "富文档必须被预热");
            assert_eq!(warm.bytes, pdf_size);
            assert!(warm.read_us > 0, "预热必须真的读了一次数据");
            // 富文档里的 PDF 必须留下已打开的句柄，供抽取侧直接复用（省一次按路径 open）。
            assert_eq!(files.len(), 1, "PDF 预热后必须交出句柄");
        } else {
            assert!(files.is_empty(), "未预热时不该交出句柄");
        }
        drop(files);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn plan_item(volume: &str, path: &str) -> PlanItem {
        PlanItem {
            frn: 0,
            dir_frn: 0,
            volume_key: volume.to_string(),
            path: path.to_string(),
            mtime: 0,
            size: 0,
            attrs: 0,
            tags: Vec::new(),
        }
    }

    #[test]
    fn locality_sort_groups_by_volume_then_path() {
        let mut items = vec![
            plan_item(r"\\?\Volume{d}\", r"d:\zzz\b.pdf"),
            plan_item(r"\\?\Volume{c}\", r"c:\b\a.pdf"),
            plan_item(r"\\?\Volume{d}\", r"d:\aaa\c.pdf"),
            plan_item(r"\\?\Volume{c}\", r"c:\a\z.pdf"),
        ];
        sort_plan_for_locality(&mut items);
        let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        // 卷内相邻目录聚在一起，卷间不交叉（机械盘上少来回寻道）
        assert_eq!(
            paths,
            vec![r"c:\a\z.pdf", r"c:\b\a.pdf", r"d:\aaa\c.pdf", r"d:\zzz\b.pdf"]
        );
    }

    #[test]
    fn lcn_sort_orders_globally_within_volume_not_by_directory() {
        let mut items = vec![
            plan_item("d", r"d:\zzz\a.rs"),
            plan_item("d", r"d:\aaa\b.rs"),
            plan_item("d", r"d:\mmm\c.rs"),
            plan_item("d", r"d:\aaa\missing.rs"),
            plan_item("c", r"c:\x\y.rs"),
        ];
        items[0].frn = 10; // d:\zzz\a.rs  -> LCN 300
        items[1].frn = 20; // d:\aaa\b.rs  -> LCN 100
        items[2].frn = 30; // d:\mmm\c.rs  -> LCN 200
        items[3].frn = 40; // 未命中 -> 同卷末尾
        items[4].frn = 50; // c: LCN 50
        let mut d = HashMap::new();
        d.insert(10u64, 300u64);
        d.insert(20, 100);
        d.insert(30, 200);
        let mut c = HashMap::new();
        c.insert(50u64, 50u64);
        c.insert(40, 999); // 40 属于 d: 卷，查 volume d 不命中，应排在 d: 末尾
        let mut by_vol = HashMap::new();
        by_vol.insert(b'D', d);
        by_vol.insert(b'C', c);
        sort_plan_by_lcn(&mut items, &by_vol);
        let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                r"c:\x\y.rs",
                r"d:\aaa\b.rs",
                r"d:\mmm\c.rs",
                r"d:\zzz\a.rs",
                r"d:\aaa\missing.rs",
            ]
        );
    }

    #[test]
    fn order_entries_sort_globally_by_volume_lcn_and_keep_missing_last() {
        let e = |idx, phase, volume, lcn| PlanOrderEntry { idx, phase, volume, lcn, frn: idx as u64 };
        let mut v = vec![
            e(9, 1, b'D', Some(300)),
            e(2, 1, b'D', None),
            e(5, 1, b'D', Some(100)),
            e(7, 1, b'C', Some(900)),
            e(1, 1, b'D', Some(200)),
            e(8, 1, b'D', None),
        ];
        sort_order_entries_by_lcn(&mut v);
        let got: Vec<(usize, u8, Option<u64>)> = v.iter().map(|x| (x.idx, x.volume, x.lcn)).collect();
        assert_eq!(
            got,
            vec![
                (7, b'C', Some(900)),
                (5, b'D', Some(100)),
                (1, b'D', Some(200)),
                (9, b'D', Some(300)),
                (2, b'D', None),
                (8, b'D', None),
            ]
        );
    }

    #[test]
    fn prioritize_keeps_locality_inside_each_phase() {
        let mut items = vec![
            plan_item("d", r"d:\zzz\a.rs"),
            plan_item("d", r"d:\aaa\b.ps1"),
            plan_item("d", r"d:\zzz\c.pdf"),
            plan_item("d", r"d:\aaa\d.docx"),
        ];
        prioritize_plan(&mut items);
        let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        // 文档段（pdf/docx）在前，代码段在后，且两段内部各自按路径聚拢
        assert_eq!(
            paths,
            vec![r"d:\aaa\d.docx", r"d:\zzz\c.pdf", r"d:\aaa\b.ps1", r"d:\zzz\a.rs"]
        );
    }

    #[test]
    fn build_stats_default_has_zero_timings() {
        let st = BuildStats::default();
        assert_eq!(st.stat_us + st.extract_us + st.send_us + st.index_us + st.commit_us, 0);
    }

    #[test]
    fn memory_clamp_scales_with_total_physical_memory() {
        let base = || BuildConfig {
            index_threads: 8,
            heap_bytes: 1536 << 20,
            batch: 1024,
            read_mbps: 0,
            extract_threads: 16,
            queue: 512,
        };
        // 32GB 机器：装下索引后剩 7GB 可用不应被当成 16GB 小内存机压成 2 线程。
        let mut c = base();
        c.clamp_for_available_mb(7 * 1024, 32 * 1024);
        assert_eq!(c.extract_threads, 8);
        assert_eq!(c.batch, 1024);
        // 32GB 机器仍有 10GB 可用：保持满线程；真正只剩 3GB 时才降到 2 线程。
        let mut c = base();
        c.clamp_for_available_mb(10 * 1024, 32 * 1024);
        assert_eq!(c.extract_threads, 16);
        let mut c = base();
        c.clamp_for_available_mb(3 * 1024, 32 * 1024);
        assert_eq!(c.extract_threads, 2);
        assert_eq!(c.batch, 512);
        assert_eq!(c.queue, 64);
        // 16GB 机器沿用原档位：<8GB 降到 2 线程，<16GB 封顶 8 线程。
        let mut c = base();
        c.clamp_for_available_mb(7 * 1024, 16 * 1024);
        assert_eq!(c.extract_threads, 2);
        let mut c = base();
        c.clamp_for_available_mb(12 * 1024, 16 * 1024);
        assert_eq!(c.extract_threads, 8);
    }

    #[test]
    fn build_from_plan_records_stage_timings() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        std::fs::create_dir_all(&src).unwrap();
        let mut items = Vec::new();
        for i in 0..3 {
            let p = src.join(format!("a{i}.txt"));
            std::fs::write(&p, format!("stage timing sample {i}\n")).unwrap();
            items.push(plan_item("c", &p.display().to_string()));
        }
        let cdir = dir.path().join("c.content");
        let mut st = BuildStats::default();
        build_from_plan(&items, &cdir, true, &mut st, false, Some(2), |_| true).unwrap();
        assert_eq!(st.extracted, 3, "三篇 txt 都应入库");
        // 真正跑完一轮构建，抽取与入库必须计到时间（断点续建才归零）。
        assert!(st.extract_us > 0, "抽取阶段没计到时间：{}", st.extract_us);
        assert!(st.index_us > 0, "入库阶段没计到时间：{}", st.index_us);
    }

    #[test]
    fn unchanged_docs_are_skipped_on_append_build_and_changed_ones_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        std::fs::create_dir_all(&src).unwrap();
        // 规划项必须带真实的 frn / size / mtime：跳过判定就是按这三者比对，
        // 沿用 `plan_item` 的 0/0/0 会让三个文件撞成同一个 doc_key（测试假通过）。
        let mk = |p: &std::path::Path, frn: u64| {
            let m = std::fs::metadata(p).unwrap();
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let mut it = plan_item("c", &p.display().to_string());
            it.frn = frn;
            it.size = m.len();
            it.mtime = mtime;
            it
        };
        let mut paths = Vec::new();
        let mut items = Vec::new();
        for i in 0..3u64 {
            let p = src.join(format!("u{i}.txt"));
            std::fs::write(&p, format!("unchanged reuse sample {i}\n")).unwrap();
            items.push(mk(&p, i + 1));
            paths.push(p);
        }
        let cdir = dir.path().join("c.content");
        let mut st = BuildStats::default();
        build_from_plan(&items, &cdir, true, &mut st, false, Some(2), |_| true).unwrap();
        assert_eq!(st.extracted, 3, "首轮三篇都应入库");

        let idx = crate::index::open_or_create(&cdir).expect("回读刚建好的内容索引");
        // 第一轮全部未变 → 全部跳过，一条都不用抽。
        let mut again = items.clone();
        assert_eq!(
            retain_unchanged_skipped(&idx, &mut again),
            3,
            "完全没变的文档必须全部跳过"
        );
        assert!(again.is_empty(), "跳过的条目不该留在待抽取列表里");

        // 改一篇的内容（size 变了）→ 只有它要重抽。模拟「重新规划后的新 PlanItem」。
        std::fs::write(&paths[1], "changed content, definitely longer than before\n").unwrap();
        let mut changed_items = items.clone();
        changed_items[1] = mk(&paths[1], 2);
        assert_ne!(
            changed_items[1].size, items[1].size,
            "测试前提：改写后大小必须变化"
        );
        let mut changed = changed_items.clone();
        let skipped = retain_unchanged_skipped(&idx, &mut changed);
        assert_eq!(skipped, 2, "只有被改的那一篇要重抽");
        assert_eq!(changed.len(), 1);
        assert!(
            changed[0].path.ends_with("u1.txt"),
            "重抽的必须是被改动的那篇：{:?}",
            changed[0].path
        );

        // 同 size + 同 mtime 但换了 FRN（文件被删后重建）：不命中，必须重抽，
        // 否则会拿旧 FRN 的正文冒充新文件。
        let mut other_frn = items.clone();
        for it in other_frn.iter_mut() {
            it.frn += 900_000;
        }
        assert_eq!(
            retain_unchanged_skipped(&idx, &mut other_frn),
            0,
            "FRN 不同不能算「没变」"
        );
    }

    /// 真实语料端到端 A/B（手动运行）：同一批真实文档，全抽一遍 vs 复用正文，
    /// 比墙钟并逐篇比正文——复用省下来的到底是哪一段，必须用真文件量出来。
    ///
    /// `FINDX_P2_REAL_CONTENT=D:\FindX\content FINDX_P2_BENCH_OUT=D:\build\p2-reuse-ab
    /// FINDX_P2_BENCH_DOCS=20000 cargo test -p findx2-content --release --lib --
    /// --ignored --nocapture --exact build::tests::bench_reuse_full_rebuild_real_subset`
    #[test]
    #[ignore]
    fn bench_reuse_full_rebuild_real_subset() {
        let (Ok(src), Ok(out)) = (
            std::env::var("FINDX_P2_REAL_CONTENT"),
            std::env::var("FINDX_P2_BENCH_OUT"),
        ) else {
            return;
        };
        let limit: usize = std::env::var("FINDX_P2_BENCH_DOCS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20_000);
        let idx = Arc::new(crate::index::open_reader(Path::new(&src)).expect("打开真实内容库"));
        // 采样只收「文件还在、size/mtime 与库内一致」的条目：变了的不该命中复用，
        // 混进样本只会把复用命中率算低，测不出真实收益。
        //
        // 且必须收**富文档**：纯文本 0.3ms/篇，抽不抽都看不出差别；真实构建 95% 的时间
        // 在 PDF/Office 上，样本里没有它们等于什么都没测。
        let rich = ["pdf", "docx", "xlsx", "pptx", "doc", "xls", "ppt", "msg", "epub"];
        let mut items: Vec<PlanItem> = Vec::new();
        let mut stale = 0u64;
        let mut missing = 0u64;
        let _ = idx.for_each_light_doc(&mut |rec, _t| {
            if items.len() >= limit {
                return Err(Error::Extract(String::new(), "enough".into()));
            }
            let ext = std::path::Path::new(&rec.path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            if !rich.contains(&ext.as_str()) {
                return Ok(());
            }
            let p = std::path::Path::new(&rec.path);
            let Ok(m) = std::fs::metadata(p) else {
                missing += 1;
                return Ok(());
            };
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if m.len() != rec.size || mtime != rec.mtime {
                stale += 1;
                return Ok(());
            }
            items.push(PlanItem {
                frn: rec.frn,
                dir_frn: 0,
                volume_key: rec.volume_id.clone(),
                path: rec.path.clone(),
                mtime: rec.mtime,
                size: rec.size,
                attrs: 0,
                tags: rec.tags.clone(),
            });
            Ok(())
        });
        println!(
            "[reuse-ab] 采样完成 items={} 文件已消失={} 已变更={}",
            items.len(),
            missing,
            stale
        );
        if items.is_empty() {
            return;
        }
        let root = Path::new(&out);
        let _ = std::fs::remove_dir_all(root);
        std::fs::create_dir_all(root).unwrap();

        // A：全抽（现状语义）
        let cdir_a = root.join("a.content");
        let mut st_a = BuildStats::default();
        let t_a = std::time::Instant::now();
        build_from_plan(&items, &cdir_a, true, &mut st_a, false, None, |_| true).unwrap();
        let secs_a = t_a.elapsed().as_secs_f64();

        // B：重建 + 复用正文
        let cdir_b = root.join("b.content");
        let mut st_b = BuildStats::default();
        let rs = ReuseSource::new(idx.clone());
        let t_b = std::time::Instant::now();
        {
            let mut builder = ContentBuilder::open(&cdir_b, true, &mut st_b).unwrap();
            builder.set_reuse_source(rs.clone());
            builder.run(&items, &mut st_b, None, |_| true).unwrap();
            builder.finish(false, &mut st_b).unwrap();
        }
        let secs_b = t_b.elapsed().as_secs_f64();
        println!(
            "[reuse-ab] 全抽 {secs_a:.2}s（成功 {} 失败 {}）→ 复用 {secs_b:.2}s（复用 {} 拒绝 {}），提速 {:.2}×",
            st_a.extracted,
            st_a.failed,
            rs.reused(),
            rs.rejected(),
            secs_a / secs_b.max(0.001)
        );

        // 等价性：A 收进去的每一篇，B 都必须有且正文逐字相同。
        //
        // B 可能比 A **多**几篇：有些文件抽取现在失败（扫描版无文本层等），但旧库里
        // 有它当年抽成功的正文；复用保留这些带正文的文档（召回更好，不是错查）。
        // 反过来少一篇都是 bug——那是复用在丢文档。
        let ia = crate::index::open_reader(&cdir_a).unwrap();
        let ib = crate::index::open_reader(&cdir_b).unwrap();
        println!(
            "[reuse-ab] 文档数：全抽 {} / 复用 {}（抽取失败 {}，失败样本 {:?}）",
            ia.num_docs(),
            ib.num_docs(),
            st_a.failed,
            st_a.failed_samples.iter().take(3).collect::<Vec<_>>()
        );
        let mut checked = 0usize;
        let mut differ = 0usize;
        let mut missing_in_b = 0usize;
        for it in items.iter() {
            let ta = ia.reused_doc(&it.volume_key, it.frn);
            let tb = ib.reused_doc(&it.volume_key, it.frn);
            let ta = ta.map(|(_, t)| t.as_str().to_owned());
            let tb = tb.map(|(_, t)| t.as_str().to_owned());
            match (ta, tb) {
                (None, _) => continue, // A 本就没收进去，没什么可比
                (Some(_), None) => {
                    missing_in_b += 1;
                    if missing_in_b <= 3 {
                        println!("[reuse-ab] 复用库丢了文档：{}", it.path);
                    }
                }
                (Some(a), Some(b)) => {
                    checked += 1;
                    if a != b {
                        differ += 1;
                        if differ <= 3 {
                            println!(
                                "[reuse-ab] 正文不一致 {} 全抽={:?} 复用={:?}",
                                it.path,
                                a.chars().take(40).collect::<String>(),
                                b.chars().take(40).collect::<String>()
                            );
                        }
                    }
                }
            }
        }
        println!(
            "[reuse-ab] 逐篇比对 {checked} 篇，不一致 {differ} 篇，复用库缺失 {missing_in_b} 篇"
        );
        assert_eq!(missing_in_b, 0, "复用的库绝不能比全抽少文档");
        assert_eq!(differ, 0, "复用库与全抽库正文必须逐篇一致");
        let _ = std::fs::remove_dir_all(root);
    }

    /// 诊断（手动运行）：A/B 里正文不一致的那几篇，到底是「复用拿到旧正文」还是
    /// 「全抽抽错了」？用**单文件直抽**做第三个独立裁判。
    #[test]
    #[ignore]
    fn diagnose_reuse_ab_mismatch() {
        let Ok(store) = std::env::var("FINDX_P2_REAL_CONTENT") else {
            return;
        };
        let Ok(list) = std::env::var("FINDX_P2_DIAG_PATHS") else {
            return;
        };
        let idx = crate::index::open_reader(Path::new(&store)).unwrap();
        for p in list.split('|').filter(|s| !s.is_empty()) {
            let path = Path::new(p);
            let direct = match crate::extract_text(path) {
                Ok(t) => format!(
                    "{} chars: {:?}",
                    t.text.chars().count(),
                    t.text.chars().take(40).collect::<String>()
                ),
                Err(e) => format!("ERR {e}"),
            };
            // 库里同一路径的正文（按路径找 doc_key 需要 frn，这里退化成按内容前缀比对）
            println!("[diag] {p}\n  直抽 → {direct}");
        }
        let _ = idx;
    }

    /// 真实库测量（手动运行）：把整份正文流一遍的代价，就是重建复用要付的钱。
    ///
    /// 用法：`FINDX_P2_REAL_CONTENT=D:\FindX\content cargo test -p findx2-content
    /// --release --lib -- --ignored --nocapture --exact
    /// build::tests::bench_reuse_body_stream_real_store`
    /// 只读打开，不写、不改、不锁生产索引。
    #[test]
    #[ignore]
    fn bench_reuse_body_stream_real_store() {
        let Ok(dir) = std::env::var("FINDX_P2_REAL_CONTENT") else {
            return;
        };
        let idx = crate::index::open_reader(Path::new(&dir)).expect("只读打开内容库");
        let (mut docs, mut chars) = (0u64, 0u64);
        let t = std::time::Instant::now();
        idx.for_each_light_doc(&mut |_rec, text| {
            docs += 1;
            chars += text.chars().count() as u64;
            Ok(())
        })
        .expect("遍历正文");
        let secs = t.elapsed().as_secs_f64();
        if docs == 0 {
            println!("[reuse-bench] 库里没有文档，跳过");
            return;
        }
        println!(
            "[reuse-bench] docs={docs} chars={chars} 墙钟={secs:.2}s 单篇={:.1}µs 吞吐={:.0} 篇/s",
            secs * 1e6 / docs as f64,
            docs as f64 / secs
        );
    }

    /// 规划项带真实 frn / size / mtime：复用与跳过判定都按这三者比对，
    /// 用 `plan_item` 的 0/0/0 会让不同文件撞成同一个 doc_key（测试假通过）。
    fn plan_item_real(volume: &str, p: &std::path::Path, frn: u64) -> PlanItem {
        let m = std::fs::metadata(p).unwrap();
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut it = plan_item(volume, &p.display().to_string());
        it.frn = frn;
        it.size = m.len();
        it.mtime = mtime;
        it
    }

    /// 重建（tmp + promote）时的正文复用，必须与「从零重抽一遍」逐项等价。
    ///
    /// 这是这条优化的正确性红线：复用判错就是拿旧正文冒充新文件（错查），
    /// 所以参照值来自**另一条完全独立的构建路径**（不给复用源、全量重抽），
    /// 逐篇比正文、逐词比命中集合，而不是拿复用结果自我对照。
    #[test]
    fn full_rebuild_reuse_is_equivalent_to_scratch_build() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        std::fs::create_dir_all(&src).unwrap();
        let words = ["alphaword", "bravoword", "charlieword"];
        let mut items = Vec::new();
        for (i, w) in words.iter().enumerate() {
            let p = src.join(format!("r{i}.txt"));
            std::fs::write(&p, format!("reuse equivalence {w}\n")).unwrap();
            items.push(plan_item_real("c", &p, i as u64 + 1));
        }
        // A：旧库（这次全抽出来的）
        let cdir_a = dir.path().join("a.content");
        let mut st_a = BuildStats::default();
        build_from_plan(&items, &cdir_a, true, &mut st_a, false, Some(2), |_| true).unwrap();
        assert_eq!(st_a.extracted, 3);
        let prev = Arc::new(crate::index::open_reader(&cdir_a).unwrap());

        // B：重建 + 复用正文（三篇都没变，一条都不该重新解析）
        let cdir_b = dir.path().join("b.content");
        let mut st_b = BuildStats::default();
        let mut builder = ContentBuilder::open(&cdir_b, true, &mut st_b).unwrap();
        builder.set_reuse_source(ReuseSource::new(prev.clone()));
        builder.run(&items, &mut st_b, Some(2), |_| true).unwrap();
        builder.finish(false, &mut st_b).unwrap();
        assert_eq!(st_b.unchanged_reused, 3, "三篇都没变，必须全部走复用");

        // C：参照库，从零重抽（不给复用源）
        let cdir_c = dir.path().join("c.content");
        let mut st_c = BuildStats::default();
        build_from_plan(&items, &cdir_c, true, &mut st_c, false, Some(2), |_| true).unwrap();
        assert_eq!(st_c.unchanged_reused, 0, "参照路径不该有任何复用");

        let idx_b = crate::index::open_reader(&cdir_b).unwrap();
        let idx_c = crate::index::open_reader(&cdir_c).unwrap();
        for (i, w) in words.iter().enumerate() {
            let frn = i as u64 + 1;
            let text_b = idx_b.reused_doc("c", frn).map(|(_, t)| t.as_str().to_owned()).expect("复用库必须有正文");
            let text_c = idx_c.reused_doc("c", frn).map(|(_, t)| t.as_str().to_owned()).expect("参照库必须有正文");
            assert_eq!(text_b, text_c, "第 {i} 篇复用正文与重抽正文必须逐字节相同");
            let hits_b = idx_b.search_ids(w, 10).unwrap();
            let hits_c = idx_c.search_ids(w, 10).unwrap();
            assert_eq!(
                hits_b
                    .iter()
                    .map(|(v, f, _)| (v.clone(), *f))
                    .collect::<Vec<_>>(),
                hits_c
                    .iter()
                    .map(|(v, f, _)| (v.clone(), *f))
                    .collect::<Vec<_>>(),
                "查询 {w} 的命中集合必须与全抽参照完全一致"
            );
            assert!(
                hits_b.iter().any(|(_, f, _)| *f == frn),
                "复用库里必须能搜到 {w}"
            );
        }
        // 复用不能把文档「多算一份」：条目数必须与参照库一致。
        assert_eq!(idx_b.num_docs(), idx_c.num_docs(), "复用库文档数必须与参照一致");
    }

    /// resync 语义：**未变文档一篇都不写**，但库必须还是完整的。
    ///
    /// 这是「重建压进几分钟」的关键约束：老库 1.07M 篇里 99.9% 没变，如果重建还要
    /// 把它们逐篇解压、重新编码写回新库，光写放大就 4.66GB（实测尾段 2,180 个大文件
    /// 就吃掉 3,002s）。resync 的等价物是「打开旧库 + 只打补丁」。
    ///
    /// 这条测试同时钉三件事：
    /// 1. 全未变时 `resync_kept == 全部`，且 `extracted == 0`（真的没重写）；
    /// 2. 跳过后旧库仍能按 key 取到正文、仍能搜到（跳过 ≠ 丢文档）；
    /// 3. 删除的文件能靠 `for_each_active_meta` 找出来并打墓碑（跳过 ≠ 留垃圾）。
    #[test]
    fn resync_skips_unchanged_docs_and_never_loses_documents() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        std::fs::create_dir_all(&src).unwrap();
        let words = ["resyncone", "resynctwo", "resyncthree"];
        let mut items = Vec::new();
        for (i, w) in words.iter().enumerate() {
            let p = src.join(format!("k{i}.txt"));
            std::fs::write(&p, format!("resync body {w}\n")).unwrap();
            items.push(plan_item_real("c", &p, i as u64 + 1));
        }
        let cdir = dir.path().join("live.content");
        let mut st0 = BuildStats::default();
        build_from_plan(&items, &cdir, true, &mut st0, false, Some(2), |_| true).unwrap();
        assert_eq!(st0.extracted, 3);

        // 先记下段数与文档数：resync 全未变时这两个数都不该变。
        let before = crate::index::open_reader(&cdir).unwrap();
        let docs_before = before.num_docs();
        drop(before);

        // ---- resync（全未变）----
        let prev = Arc::new(crate::index::open_reader(&cdir).unwrap());
        let mut st = BuildStats::default();
        let mut builder = ContentBuilder::open(&cdir, false, &mut st).unwrap();
        builder.set_resync(true);
        builder.set_reuse_source(ReuseSource::new(prev));
        builder.run(&items, &mut st, Some(2), |_| true).unwrap();
        builder.finish(false, &mut st).unwrap();
        assert_eq!(st.resync_kept, 3, "三篇都没变，必须整篇跳过");
        assert_eq!(st.extracted, 0, "跳过就不该有任何重写");

        let idx = crate::index::open_reader(&cdir).unwrap();
        assert_eq!(idx.num_docs(), docs_before, "跳过不能把文档弄丢");
        for (i, w) in words.iter().enumerate() {
            let frn = i as u64 + 1;
            let text = idx
                .reused_doc("c", frn)
                .map(|(_, t)| t.as_str().to_owned())
                .expect("跳过后旧库正文必须还在");
            assert!(text.contains(w), "正文 {w} 必须还在库里");
            let hits = idx.search_ids(w, 10).unwrap();
            assert!(
                hits.iter().any(|(_, f, _)| *f == frn),
                "跳过后仍然必须能搜到 {w}"
            );
        }

        // ---- 删除对账：计划里只剩前两篇，第三篇必须能被找出来并打墓碑 ----
        let keep: std::collections::HashSet<u64> = [1u64, 2u64].into_iter().collect();
        let mut stale = Vec::new();
        idx.for_each_active_meta(|_key, rec| {
            if !keep.contains(&rec.frn) {
                stale.push(rec.frn);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(stale, vec![3], "计划外的第 3 篇必须被识别出来");
        drop(idx);
        // 删除必须走可写句柄（读句柄明确拒绝写，返回「light reader 不可写」）。
        let w = crate::index::open_or_create(&cdir).unwrap();
        for frn in stale {
            w.delete_by_frn("c", frn).unwrap();
        }
        w.commit().unwrap();
        drop(w);
        let idx2 = crate::index::open_reader(&cdir).unwrap();
        assert_eq!(idx2.num_docs(), 2, "打墓碑后只剩两篇");
        assert!(
            idx2.search_ids("resyncthree", 10).unwrap().is_empty(),
            "删掉的文件不能还被搜出来（否则就是假命中）"
        );
        assert_eq!(
            idx2.search_ids("resyncone", 10).unwrap().len(),
            1,
            "没被删的文档必须照旧可搜"
        );
    }

    /// 文件被删除后必须从内容库里消失。
    ///
    /// 这是「不能错查」的硬要求：正文若还留着，用户搜到的是一条点开就打不开的结果。
    /// 判定信号是抽取时拿到的 `NotFound`（`is_path_missing`），不额外扫全库。
    #[test]
    fn path_missing_document_is_purged_and_can_no_longer_be_found() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        std::fs::create_dir_all(&src).unwrap();
        let p1 = src.join("gone.txt");
        let p2 = src.join("kept.txt");
        std::fs::write(&p1, "purgecandidate stays until deleted\n").unwrap();
        std::fs::write(&p2, "purgekeeper must remain searchable\n").unwrap();
        let items = vec![plan_item_real("c", &p1, 1), plan_item_real("c", &p2, 2)];
        let cdir = dir.path().join("live.content");
        let mut st0 = BuildStats::default();
        build_from_plan(&items, &cdir, true, &mut st0, false, Some(2), |_| true).unwrap();
        assert_eq!(st0.extracted, 2);

        // 文件被删，索引条目与库里正文都还在：这一轮的抽取必然报「找不到文件」。
        std::fs::remove_file(&p1).unwrap();
        let mut st = BuildStats::default();
        let builder = ContentBuilder::open(&cdir, false, &mut st).unwrap();
        builder.run(&items, &mut st, Some(2), |_| true).unwrap();
        assert_eq!(st.missing, 1, "被删除的那篇必须识别成「路径已不存在」");
        let docs = builder.finish(false, &mut st).unwrap();
        assert_eq!(st.purged, 1, "路径已消失的文档必须打墓碑");
        assert_eq!(docs, 1, "库里只剩还活着的那篇");

        let idx = crate::index::open_reader(&cdir).unwrap();
        assert!(
            idx.search_ids("purgecandidate", 10).unwrap().is_empty(),
            "已删除文件不许再被搜出来（那就是错查）"
        );
        assert_eq!(
            idx.search_ids("purgekeeper", 10).unwrap().len(),
            1,
            "没被删的文档必须照旧可搜"
        );
    }

    /// 整块盘离线（全盘都报找不到）时绝不能清正文。
    ///
    /// 拔掉移动硬盘会得到一堆 `NotFound`；若照删，用户插回去就发现整盘搜不到了。
    #[test]
    fn offline_volume_never_wipes_documents() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        std::fs::create_dir_all(&src).unwrap();
        let p1 = src.join("e1.txt");
        std::fs::write(&p1, "offlinevolume body one\n").unwrap();
        let items = vec![plan_item_real("e", &p1, 11)];
        let cdir = dir.path().join("live.content");
        let mut st0 = BuildStats::default();
        build_from_plan(&items, &cdir, true, &mut st0, false, Some(2), |_| true).unwrap();
        assert_eq!(st0.extracted, 1);

        // 模拟整盘拔掉：路径全部找不到，且这一轮该卷没有任何成功入库。
        std::fs::remove_file(&p1).unwrap();
        let mut st = BuildStats::default();
        let builder = ContentBuilder::open(&cdir, false, &mut st).unwrap();
        builder.run(&items, &mut st, Some(2), |_| true).unwrap();
        assert_eq!(st.missing, 1);
        let docs = builder.finish(false, &mut st).unwrap();
        assert_eq!(st.purged, 0, "该卷这轮零成功 = 整盘离线，绝不允许清正文");
        assert_eq!(docs, 1, "正文必须原样保留");
        let idx = crate::index::open_reader(&cdir).unwrap();
        assert_eq!(idx.search_ids("offlinevolume", 10).unwrap().len(), 1);
    }

    /// 复用只对「一字未变」成立：内容变了 / 只改 mtime，都必须重新抽取。
    /// 这两种情况一旦被复用命中，用户搜到的就是旧正文——即「错查」，
    /// 所以这里既断言正文，也断言旧正文从倒排里彻底消失。
    #[test]
    fn reuse_never_serves_stale_text_for_changed_or_retimed_docs() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("docs");
        std::fs::create_dir_all(&src).unwrap();
        let p1 = src.join("s1.txt");
        let p2 = src.join("s2.txt");
        std::fs::write(&p1, "staleorigin one keeps this line\n").unwrap();
        std::fs::write(&p2, "untouched two stays identical\n").unwrap();
        let items = vec![plan_item_real("c", &p1, 1), plan_item_real("c", &p2, 2)];

        let cdir_a = dir.path().join("a.content");
        let mut st_a = BuildStats::default();
        build_from_plan(&items, &cdir_a, true, &mut st_a, false, Some(2), |_| true).unwrap();
        let prev = Arc::new(crate::index::open_reader(&cdir_a).unwrap());

        // s1 内容变了（size 变）；s2 文件没动，但规划里的 mtime 变了（模拟「被碰过」）。
        std::fs::write(&p1, "freshcontent one is much longer than before here\n").unwrap();
        let mut next = vec![plan_item_real("c", &p1, 1), plan_item_real("c", &p2, 2)];
        assert_ne!(next[0].size, items[0].size, "测试前提：改写后大小必须变化");
        next[1].mtime += 1;

        let cdir_b = dir.path().join("b.content");
        let mut st_b = BuildStats::default();
        let rs = ReuseSource::new(prev.clone());
        let mut builder = ContentBuilder::open(&cdir_b, true, &mut st_b).unwrap();
        builder.set_reuse_source(rs.clone());
        builder.run(&next, &mut st_b, Some(2), |_| true).unwrap();
        builder.finish(false, &mut st_b).unwrap();

        assert_eq!(rs.reused(), 0, "两篇都不能复用：一篇内容变了、一篇 mtime 变了");
        assert_eq!(rs.rejected(), 2, "两篇都必须被判成「变了，要重抽」");

        let idx_b = crate::index::open_reader(&cdir_b).unwrap();
        let t = idx_b
            .reused_doc("c", 1)
            .map(|(_, t)| t.as_str().to_owned())
            .expect("重抽后的正文必须存在");
        assert!(t.contains("freshcontent"), "改过的文档必须用新正文：{t}");
        assert!(
            !idx_b
                .search_ids("staleorigin", 10)
                .unwrap()
                .iter()
                .any(|(_, f, _)| *f == 1),
            "旧正文绝不能在倒排里残留"
        );
    }

    /// 复用正文时徽标不能丢：沿用的位标志必须能还原成抽取元数据。
    #[test]
    fn reuse_meta_restores_badges_from_persisted_bits() {
        let rec = crate::light_store::DocMetaRecord {
            frn: 1,
            volume_id: "c".into(),
            path: r"c:\a.docx".into(),
            mtime: 0,
            size: 1,
            flags: (1 << 0) | (1 << 3) | (1 << 6) | (1 << 11),
            tags: Vec::new(),
        };
        let m = extract_meta_from_record(&rec);
        assert!(m.facts.macros, "含宏位必须还原");
        assert!(m.facts.encrypted, "加密位必须还原");
        assert!(m.flags.has_comments, "批注位必须还原");
        assert_eq!(m.ocr_images, 1, "OCR 位必须还原");
        assert!(!m.facts.old_format);
        assert!(!m.flags.partial);
        assert!(!m.flags.has_hidden_text);
    }

    /// 预热句柄必须按（分片, 批内下标）存：只用批内下标时，后一片会把前一片同下标的
    /// 句柄覆盖掉，抽取侧拿着「同号不同片」的句柄去解析，正文就串到别的文档上了。
    ///
    /// 回归点：两片各有一个 idx=0 的 docx，合并后两条都必须还在，且各自指向自己的文件。
    #[test]
    fn warm_handles_are_keyed_by_chunk_not_just_index() {
        use std::io::{Read, Seek, SeekFrom};
        let dir = tempfile::tempdir().unwrap();
        let mk = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::create_dir_all(dir.path()).unwrap();
            std::fs::write(&p, body).unwrap();
            p
        };
        let p0 = mk("first.docx", "first document body");
        let p1 = mk("second.docx", "second document body");
        let table: std::sync::Mutex<HashMap<(usize, usize), std::fs::File>> =
            std::sync::Mutex::new(HashMap::new());
        for (ci, p) in [&p0, &p1].into_iter().enumerate() {
            let mut one = HashMap::new();
            one.insert(0usize, std::fs::File::open(p).unwrap());
            merge_warm_handles(&table, ci, one);
        }
        let mut table = table.into_inner().unwrap();
        assert_eq!(table.len(), 2, "两片同下标的句柄必须各留一份，不能互相覆盖");
        for (ci, expect) in [(0usize, "first document body"), (1usize, "second document body")] {
            let mut f = table.remove(&(ci, 0)).expect("该片的句柄必须还在");
            f.seek(SeekFrom::Start(0)).unwrap();
            let mut s = String::new();
            f.read_to_string(&mut s).unwrap();
            assert_eq!(s, expect, "第 {ci} 片拿到的必须是它自己的文件");
        }
    }

    #[test]
    fn dep_and_cache_dirs_are_skipped_by_segments() {
        assert!(is_dep_or_cache_path(r"d:\proj\node_modules\pkg\index.js"));
        assert!(is_dep_or_cache_path(r"c:\users\m\proj\.venv\lib\a.py"));
        assert!(is_dep_or_cache_path(r"e:\work\site-packages\a.py"));
        // 只按整段匹配，不能误伤名字里带 venv 的正常目录
        assert!(!is_dep_or_cache_path(r"d:\proj\my-venv-notes\a.txt"));
        assert!(!is_dep_or_cache_path(r"d:\proj\objects\a.txt"));
    }

    #[test]
    fn generated_noise_is_not_content() {
        assert!(is_generated_noise(b"jquery.min.js"));
        assert!(is_generated_noise(b"app.js.map"));
        assert!(is_generated_noise(b"typing.pyi"));
        assert!(!is_generated_noise(b"main.js"));
        assert!(!is_generated_noise(b"minify.txt"));
    }

    #[test]
    fn disk_images_are_not_content() {
        assert!(is_disk_image_name(b"ext4.vhdx"));
        assert!(is_disk_image_name(b"disk.vhd"));
        assert!(is_disk_image_name(b"win11.iso"));
        assert!(!is_disk_image_name(b"readme.txt"));
        assert!(!is_disk_image_name(b"vhd"));
    }

    #[test]
    fn size_floor_is_opt_in_and_docs_are_never_filtered() {
        // 默认 0：不设下限时，小代码文件照样收
        assert_eq!(min_code_bytes(), 0);
        assert!(!below_size_floor(100, r"d:\p\a.rs", min_code_bytes()));
        assert!(below_size_floor(100, r"d:\p\a.rs", 4096));
        assert!(below_size_floor(4095, r"d:\p\a.json", 4096));
        assert!(!below_size_floor(4096, r"d:\p\a.rs", 4096));
        // 文档类（phase 0）不受下限影响：一页 txt/md 也要收
        assert!(!below_size_floor(100, r"d:\p\a.pdf", 4096));
        assert!(!below_size_floor(100, r"d:\p\a.txt", 4096));
        // 0 = 关闭过滤
        assert!(!below_size_floor(1, r"d:\p\a.rs", 0));
    }

    #[test]
    fn documents_come_before_code() {
        assert_eq!(plan_class(r"c:\a\b.pdf"), 0);
        assert_eq!(plan_class(r"c:\a\b.docx"), 0);
        assert_eq!(plan_class(r"c:\a\b.md"), 0);
        assert_eq!(plan_class(r"d:\a\b.rs"), 1);
        assert_eq!(plan_class(r"d:\a\b.js"), 1);
    }

    #[test]
    fn office_lock_files_are_not_documents() {
        assert!(is_office_lock_name(b"~$report.docx"));
        assert!(is_office_lock_name(b".~lock.report.docx#"));
        assert!(!is_office_lock_name(b"report.docx"));
        assert!(!is_office_lock_name(b"~report.docx"));
    }

    #[cfg(windows)]
    #[test]
    fn excluded_system_dirs_by_default_policy() {
        let policy = findx2_core::policy::IndexPolicy::with_defaults();
        let roots = vec![r"C:\".to_string(), r"D:\".to_string()];
        let compiled = findx2_core::policy::CompiledPolicy::compile(&policy, &roots, None).unwrap();
        assert!(compiled.is_excluded(
            "c:\\windows\\system32\\a.txt",
            findx2_core::policy::Scope::Content
        ));
        assert!(compiled.is_excluded(
            "d:\\proj\\node_modules\\x\\a.txt",
            findx2_core::policy::Scope::Content
        ));
        assert!(!compiled.is_excluded(
            "c:\\users\\chaoj\\docs\\report.docx",
            findx2_core::policy::Scope::Content
        ));
    }

    // —— 标签快照（tags.json）：路径解析 + 键匹配 ——
    //
    // 服务以 LocalSystem 运行时读不到交互用户的 tags.json，是已知限制；
    // 下面钉住「覆盖项能指到别处」和「键匹配口径」，避免以后改坏这两条。

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    struct RestoreEnv(Option<std::ffi::OsString>);
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            match self.0.take() {
                Some(v) => std::env::set_var("FINDX_TAGS_JSON", v),
                None => std::env::remove_var("FINDX_TAGS_JSON"),
            }
        }
    }

    #[test]
    fn tags_json_path_honors_env_override() {
        let _guard = env_lock();
        let _restore = RestoreEnv(std::env::var_os("FINDX_TAGS_JSON"));

        std::env::set_var("FINDX_TAGS_JSON", r"D:\share\FindX\tags-user.json");
        assert_eq!(
            super::tags_json_path(),
            std::path::PathBuf::from(r"D:\share\FindX\tags-user.json")
        );

        // 空值不算覆盖，回落到 %APPDATA%\FindX\tags.json
        std::env::set_var("FINDX_TAGS_JSON", "");
        let fallback = super::tags_json_path();
        assert!(
            fallback.ends_with("FindX/tags.json"),
            "fallback 应指向 FindX/tags.json，实际 {}",
            fallback.display()
        );
    }

    #[test]
    fn lookup_doc_tags_merges_serial_and_path_keys_without_duplicates() {
        let mut map: std::collections::HashMap<String, Vec<String>> = Default::default();
        map.insert("1234|42".into(), vec!["重要".into(), "合同".into()]);
        // 路径兜底键：小写 + 正斜杠（与 findx2-actions::tags 的写入口径一致）
        map.insert("path|c:/docs/a.txt".into(), vec!["合同".into(), "归档".into()]);

        assert_eq!(
            super::lookup_doc_tags(&map, 1234, "v1", 42, r"C:\Docs\A.txt"),
            vec!["重要", "合同", "归档"],
            "同一标签跨键命中应去重"
        );

        // 卷键口径（serial 未知时仍可按卷键命中）
        let mut by_key: std::collections::HashMap<String, Vec<String>> = Default::default();
        by_key.insert("v1|42".into(), vec!["待办".into()]);
        assert_eq!(
            super::lookup_doc_tags(&by_key, 9999, "v1", 42, r"C:\x.txt"),
            vec!["待办"]
        );

        // 完全没有标签：空，不 panic
        let empty: std::collections::HashMap<String, Vec<String>> = Default::default();
        assert!(super::lookup_doc_tags(&empty, 1, "v", 2, r"C:\y.txt").is_empty());
    }

    #[test]
    fn doc_tag_names_reads_snapshot_behind_override() {
        let _guard = env_lock();
        let _restore = RestoreEnv(std::env::var_os("FINDX_TAGS_JSON"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tags.json");
        std::fs::write(
            &path,
            r#"{"tags":[{"id":"t1","name":"合同"}],"files":{"1234|42":["t1"]}}"#,
        )
        .unwrap();
        std::env::set_var("FINDX_TAGS_JSON", &path);

        assert_eq!(super::doc_tag_names(1234, "v1", 42, r"C:\a.txt"), vec!["合同"]);
        // 键不匹配的文档不该被灌标签
        assert!(super::doc_tag_names(1234, "v1", 43, r"C:\b.txt").is_empty());
    }

    #[test]
    fn merges_per_user_tag_definitions_without_id_crosswalk() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.json");
        let b = dir.path().join("b.json");
        std::fs::write(
            &a,
            r#"{"tags":[{"id":"same-id","name":"工作"}],"files":{"1|2":["same-id"]}}"#,
        )
        .unwrap();
        std::fs::write(
            &b,
            r#"{"tags":[{"id":"same-id","name":"合同"}],"files":{"1|2":["same-id"]}}"#,
        )
        .unwrap();

        let merged = super::merge_tag_snapshots(&[a, b]);
        assert_eq!(merged["1|2"], vec!["工作", "合同"]);
    }

    #[test]
    fn shared_snapshot_directory_is_merged_by_doc_tag_lookup() {
        let _guard = env_lock();
        let _restore_json = RestoreEnv(std::env::var_os("FINDX_TAGS_JSON"));
        let _restore_dir = RestoreEnv(std::env::var_os("FINDX_TAGS_SHARED_DIR"));
        std::env::remove_var("FINDX_TAGS_JSON");

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("user-a.json"),
            r#"{"tags":[{"id":"t1","name":"妈妈"}],"files":{"9|7":["t1"]}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("user-b.json"),
            r#"{"tags":[{"id":"t2","name":"补货"}],"files":{"9|7":["t2"]}}"#,
        )
        .unwrap();
        std::env::set_var("FINDX_TAGS_SHARED_DIR", dir.path());

        let names = super::doc_tag_names(9, "v9", 7, r"E:\orders\a.xlsx");
        assert!(names.contains(&"妈妈".to_string()));
        assert!(names.contains(&"补货".to_string()));
    }

    #[test]
    fn search_active_throttle_caps_read_budget() {
        // 非搜索期：尊重用户/档位配置（0 = 不限速）；搜索激活后：不限速也要
        // 压到 8MB/s，原本就低于 8MB/s 的配置不动。
        assert_eq!(super::effective_read_mbps(0, false), 0);
        assert_eq!(super::effective_read_mbps(0, true), super::SEARCH_ACTIVE_READ_MBPS);
        assert_eq!(super::effective_read_mbps(40, true), super::SEARCH_ACTIVE_READ_MBPS);
        assert_eq!(super::effective_read_mbps(40, false), 40);
        assert_eq!(super::effective_read_mbps(4, true), 4);
        assert_eq!(super::effective_read_mbps(4, false), 4);
    }

    #[cfg(windows)]
    #[test]
    fn background_thread_priority_does_not_downgrade_process_class() {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetPriorityClass(h: isize) -> u32;
        }
        let before = unsafe { GetPriorityClass(GetCurrentProcess()) };
        crate::guard::lower_current_thread_priority();
        let after = unsafe { GetPriorityClass(GetCurrentProcess()) };
        assert_eq!(before, after, "线程后台化不得改写整个进程优先级（会拖慢查询线程）");
        assert!(after > 0, "GetPriorityClass 查询有效");
    }
}

#[cfg(test)]
mod mem_tier_tests {
    use super::*;

    fn big() -> BuildConfig {
        BuildConfig { index_threads: 8, heap_bytes: 1536 << 20, batch: 1024, read_mbps: 0, extract_threads: 20, queue: 512 }
    }

    #[test]
    fn low_memory_clamps_to_conservative_tier() {
        let mut c = big();
        c.clamp_for_available_mb(4 * 1024, 16 * 1024);
        assert_eq!(c.index_threads, 2);
        assert_eq!(c.heap_bytes, 512 << 20);
        assert_eq!(c.batch, 512);
        assert_eq!(c.read_mbps, 40);
        assert_eq!(c.extract_threads, 2);
        assert_eq!(c.queue, 64);
    }

    #[test]
    fn mid_memory_clamps_to_8core_tier() {
        let mut c = big();
        c.clamp_for_available_mb(12 * 1024, 16 * 1024);
        assert_eq!(c.index_threads, 4);
        assert_eq!(c.heap_bytes, 768 << 20);
        assert_eq!(c.extract_threads, 8);
        assert_eq!(c.queue, 256);
        assert_eq!(c.read_mbps, 0);
    }

    #[test]
    fn plenty_of_memory_keeps_tier() {
        let mut c = big();
        c.clamp_for_available_mb(64 * 1024, 16 * 1024);
        assert_eq!(c.index_threads, 8);
        assert_eq!(c.heap_bytes, 1536 << 20);
        assert_eq!(c.extract_threads, 20);
        assert_eq!(c.queue, 512);
    }
}
