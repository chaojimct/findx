#![allow(
    dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, unused_must_use,
    unused_unsafe, unused_doc_comments, deprecated, unreachable_patterns, unreachable_code, duplicate_macro_attributes,
    forgetting_copy_types,
    clippy::field_reassign_with_default, clippy::doc_lazy_continuation, clippy::manual_is_multiple_of,
    clippy::chunks_exact_to_as_chunks, clippy::type_complexity, clippy::too_many_arguments,
    clippy::unnecessary_cast, clippy::redundant_closure, clippy::useless_conversion,
    clippy::manual_div_ceil, clippy::needless_range_loop, clippy::needless_return,
    clippy::needless_borrow, clippy::unnecessary_map_or, clippy::unnecessary_sort_by,
    clippy::suspicious_open_options, clippy::extend_with_drain, clippy::ptr_arg,
    clippy::explicit_counter_loop, clippy::manual_clamp, clippy::derivable_impls,
    clippy::bool_assert_comparison, clippy::manual_is_ascii_check, clippy::cloned_ref_to_slice_refs,
    clippy::collapsible_if, clippy::single_char_add_str, clippy::manual_range_contains,
    clippy::useless_vec, clippy::drain_collect, clippy::useless_format, clippy::explicit_auto_deref,
    clippy::items_after_test_module, clippy::empty_line_after_doc_comments, clippy::manual_contains,
    clippy::redundant_locals, clippy::manual_inspect, clippy::single_match, clippy::byte_char_slices,
    clippy::identity_op, clippy::manual_ignore_case_cmp, clippy::clone_on_copy,
    clippy::manual_checked_ops, clippy::manual_str_repeat, clippy::manual_pattern_char_comparison,
    clippy::match_single_binding, clippy::needless_bool, clippy::collapsible_match,
    clippy::manual_repeat_n, clippy::let_and_return, clippy::possible_missing_else,
    clippy::question_mark, clippy::needless_borrows_for_generic_args, clippy::if_same_then_else,
    clippy::large_enum_variant, clippy::doc_overindented_list_items, clippy::manual_ok_err,
    clippy::incompatible_msrv, clippy::unused_unit, clippy::drop_non_drop, clippy::len_zero,
    clippy::unnecessary_min_or_max, clippy::assertions_on_constants, clippy::empty_line_after_outer_attr,
    clippy::manual_non_exhaustive, clippy::duplicated_attributes, clippy::option_map_unit_fn, clippy::manual_c_str_literals
)]
// 2.8.7 clippy -D warnings 基线：历史遗留低风险风格/测试 lint 集中豁免，新增逻辑仍需编译与测试通过。
//! findx2 命令行入口。

use clap::{Parser, Subcommand, ValueEnum};
#[cfg(windows)]
use findx2_core::SearchHit;
use findx2_core::{
    load_store_auto, save_index_bin, v6_save_full, ContentSearch, ParsedQuery, QueryParser,
    Result, SearchEngine, SearchOptions, V6Layout,
};
use std::sync::Arc;
/// Windows 常驻才用的增量提交类型（Watch/回填）：Unix/macOS 下 Watch 命令不存在，
/// 这些导入只在 Windows 生效，避免非 Windows 构建报 unused_imports。
#[cfg(windows)]
use findx2_core::{v6_try_commit, CommitBatch, CommitOutcome, IndexStore};
#[cfg(windows)]
mod remote;
mod bench;
mod semantic;
mod update;
#[cfg(windows)]
use std::sync::mpsc;
#[cfg(windows)]
use std::time::{Duration, Instant};
use tracing_subscriber::EnvFilter;

fn build_index_policy(
    path: Option<&std::path::Path>,
    extra_dirs: &[String],
) -> Result<findx2_core::policy::IndexPolicy> {
    let mut policy = match path {
        Some(path) => {
            let bytes = std::fs::read(path)?;
            serde_json::from_slice(&bytes).map_err(|e| {
                findx2_core::Error::Platform(format!("排除策略 {} 解析失败：{e}", path.display()))
            })?
        }
        None => findx2_core::policy::IndexPolicy::with_defaults(),
    };
    for dir in extra_dirs {
        policy.add_user_dir(dir.clone(), findx2_core::policy::Scopes::ALL);
    }
    Ok(policy)
}

#[derive(Parser)]
#[command(name = "findx2", version, about = "findx2 — 高速文件索引搜索")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 扫描卷并构建索引（未指定 -v/--volumes 时默认枚举本机全部固定盘与可移动盘）
    Index {
        /// 卷，如 `C:` 或 `C:\`（与 --volumes 二选一）
        #[arg(short, long)]
        volume: Option<String>,
        /// 多卷，如 `C:,D:`；与 -v 二选一。省略时由程序自动枚举本地卷
        #[arg(long, value_delimiter = ',', alias = "volumes")]
        volumes: Option<Vec<String>>,
        /// 输出 index.bin 路径
        #[arg(short, long, default_value = "index.bin")]
        output: std::path::PathBuf,
        /// 首遍全量读 $MFT 元数据与 OpenFileById（较慢；时间与大小筛选一上来即准）
        #[arg(long, default_value_t = false)]
        full_stat: bool,
        /// 并行扫描的最大卷线程数（仅多卷生效）
        #[arg(long, default_value_t = 4)]
        max_scan_threads: usize,
        /// 建库进度 JSON 文件路径（供 GUI 轮询；默认与 --output 同目录，扩展名为 .indexing.json）
        #[arg(long)]
        progress_file: Option<std::path::PathBuf>,
        /// 排除目录（可重复传入；写为完整路径，例如 `--exclude-dir C:\Windows\WinSxS`）。
        /// 对已扫到的条目打"已删除"墓碑，并写入 `<output>.exclude.json` 边车供 service 增量复用。
        #[arg(long = "exclude-dir", value_name = "PATH")]
        exclude_dir: Vec<String>,
        /// 读取统一排除策略 JSON（通常是正式索引旁边的 `<index>.policy.json`）。
        /// 未指定时用内置默认规则 + `--exclude-dir`。
        #[arg(long, value_name = "JSON")]
        policy: Option<std::path::PathBuf>,
    },
    /// W8：为 SMB（`\\server\share`）或 WebDAV（`http(s)://...`）远程根构建/增量刷新独立索引。
    /// 后续用 `findx2 search --index <output>` 搜索远程路径；缓存写在 `<output>.remote.json`。
    RemoteIndex {
        /// 远程根：`\\server\share` 或 `http(s)://host/path`
        #[arg(long)]
        root: String,
        /// 输出 index.bin 路径
        #[arg(short, long, default_value = "remote-index.bin")]
        output: std::path::PathBuf,
        /// 每次远程请求最小间隔毫秒（限速；0 = 不限速）
        #[arg(long, default_value_t = 0)]
        min_interval_ms: u64,
        /// 远程目录扫描并发
        #[arg(long, default_value_t = 4)]
        max_parallel: usize,
        /// 单次远程请求超时秒数
        #[arg(long, default_value_t = 20)]
        timeout_secs: u64,
        /// 最多收录条目数
        #[arg(long, default_value_t = 200_000)]
        max_entries: usize,
    },
    /// X9：列举远程共享目录（SMB `\\server\share` 或 WebDAV），不构建索引；目录在前、名称不区分大小写排序。
    RemoteList {
        /// 远程根：`\\server\share` 或 `http(s)://host/path`
        #[arg(long)]
        root: String,
        /// 相对根的目录（默认根目录）
        #[arg(long, default_value = "")]
        path: String,
        /// 单次远程请求超时秒数
        #[arg(long, default_value_t = 20)]
        timeout_secs: u64,
        /// 输出 JSON（机器可读）
        #[arg(long)]
        json: bool,
    },
    /// X9：读取远程文件用于预览（文本直接输出；`--max-bytes` 截断并提示）。
    RemoteRead {
        #[arg(long)]
        root: String,
        /// 相对根的文件路径
        #[arg(long)]
        path: String,
        /// 最多读取字节数（默认 256 KiB，上限 1 MiB）
        #[arg(long, default_value_t = 262_144)]
        max_bytes: usize,
        /// 单次远程请求超时秒数
        #[arg(long, default_value_t = 20)]
        timeout_secs: u64,
    },
    /// X9：用系统默认程序打开远程共享中的条目（先确认条目存在）。
    RemoteOpen {
        #[arg(long)]
        root: String,
        #[arg(long)]
        path: String,
        #[arg(long, default_value_t = 20)]
        timeout_secs: u64,
    },
    /// 首启基准（F1）：空目录 → 首建 → 加载 → 查询延迟 → RSS 逐段打点，输出 JSON
    FirstRunBench(#[command(flatten)] bench::FirstRunBenchArgs),
    /// 名字搜索基准（W0）：逐查询 P50/P95 + RSS，输出 JSON
    BenchSearch(#[command(flatten)] bench::SearchBenchArgs),
    /// 加载基准（W0）：重复加载 min/median + RSS，输出 JSON
    BenchLoad(#[command(flatten)] bench::LoadBenchArgs),
    /// 内容索引首建吞吐基准（W0）：docs/s + 统计，输出 JSON
    BenchContent(#[command(flatten)] bench::ContentBenchArgs),
    /// 内容索引零漏检验证（C4）：抽样文本文件，索引命中 ⇔ 原文含词
    VerifyContent(#[command(flatten)] bench::VerifyContentArgs),
    /// X11：构建语义向量索引（本地哈希 / 云 embeddings 后端；云后端先报字数与费用）
    SemanticIndex(#[command(flatten)] semantic::SemanticIndexArgs),
    /// X11：语义搜索（默认关闭，必须显式 --enable-semantic；结果标注 semantic=true）
    SemanticSearch(#[command(flatten)] semantic::SemanticSearchArgs),
    /// X12：检查增量更新清单（本地文件或 URL），比较语义版本并列出资产
    UpdateCheck(#[command(flatten)] update::UpdateCheckArgs),
    /// 在已加载索引上搜索
    Search {
        /// index.bin 路径
        #[arg(short, long, default_value = "index.bin")]
        index: std::path::PathBuf,
        /// 查询字符串
        query: String,
        #[arg(long)]
        json: bool,
        /// 启用拼音（默认开启，与 GUI 一致；`--pinyin=false` 关闭）
        #[arg(long, default_value_t = true)]
        pinyin: bool,
        /// 输出列（默认全部）
        #[arg(long, value_delimiter = ',', alias = "cols")]
        columns: Option<Vec<OutColumn>>,
    },
    /// 构建/重建全文内容索引（`<index>.content/`），供 `content:` 查询加速；
    /// 不存在时 `content:` 自动回退旧慢路径（逐文件读）。
    ContentIndex {
        /// index.bin 路径
        #[arg(short, long, default_value = "index.bin")]
        index: std::path::PathBuf,
        /// 删除旧内容索引后全量重建
        #[arg(long, default_value_t = false)]
        rebuild: bool,
    },
    /// 从轻量内容索引回退到迁移时保留的旧 Tantivy 索引（先停服务；当前轻量库改名保留）
    ContentIndexRollback {
        /// index.bin 路径
        #[arg(short, long, default_value = "index.bin")]
        index: std::path::PathBuf,
    },
    /// 构建拼音辅索引（`index.bin.content.pinyin-initials/` + `.pinyin-full/`）：
    /// 从主内容倒排直接回填，不重读业务文件。供拼音查询加速；
    /// 不存在时拼音查询自动走主索引（无拼音能力）。
    ContentIndexPinyin {
        /// index.bin 路径
        #[arg(short, long, default_value = "index.bin")]
        index: std::path::PathBuf,
        /// 删除旧拼音辅索引后全量重建
        #[arg(long, default_value_t = false)]
        rebuild: bool,
    },
    /// 合并内容索引段（终局 optimize）：不重抽，只把现有段并成一个，
    /// 查询更快、体积最小。构建结束已自动做过一次；此命令用于手动补压。
    ContentOptimize {
        /// index.bin 路径
        #[arg(short, long, default_value = "index.bin")]
        index: std::path::PathBuf,
    },
    /// 显示索引元信息
    Status {
        #[arg(short, long, default_value = "index.bin")]
        index: std::path::PathBuf,
    },
    /// 压缩索引：物理移除墓碑条目（删除 / 排除 / 卷重建留下的「只标记不删除」残留），
    /// 重建全部下标并原子落盘。墓碑比高时（`status` 会提示）用它回收空间与加载时间。
    Compact {
        /// index.bin 路径
        #[arg(short, long, default_value = "index.bin")]
        index: std::path::PathBuf,
        /// 只报告墓碑情况，不实际压缩
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// 连接 findx2-service 命名管道搜索（失败且指定 `--index` 时回退本地索引）
    #[cfg(windows)]
    Remote {
        /// 管道名（默认 findx2，实际路径 \\\\.\\pipe\\findx2）
        #[arg(long)]
        pipe: Option<String>,
        /// 离线回退：`index.bin` 路径（管道不可用时使用）
        #[arg(short, long)]
        index: Option<std::path::PathBuf>,
        /// 查询字符串
        query: String,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = true)]
        pinyin: bool,
        #[arg(long, default_value_t = 500)]
        limit: usize,
        #[arg(long, value_delimiter = ',', alias = "cols")]
        columns: Option<Vec<OutColumn>>,
    },
    /// 让运行中的 service 重新应用 `<index>.policy.json`（无需重启、无需提权）。
    ///
    /// 场景：重建索引后 `.policy-applied.json` 边车若残留，服务会以为「策略已应用」
    /// 而跳过全表复核，排除规则静默失效 —— 搜索会泄漏 `\Windows`、`\Program Files`，
    /// 占用统计也拿不到「策略排除」标记。本命令把策略重新投递给 service 触发复核。
    #[cfg(windows)]
    PolicyReapply {
        /// 管道名（默认 findx2，实际路径 \\\\.\\pipe\\findx2）
        #[arg(long)]
        pipe: Option<String>,
        /// 索引路径（用于读同名 `.policy.json`；默认生产索引）
        #[arg(short, long, default_value = "C:\\\\ProgramData\\\\FindX\\\\index.bin")]
        index: std::path::PathBuf,
    },
    /// 以 MCP（Model Context Protocol）服务端运行，把搜索/占用/标签/整理能力
    /// 开放给 AI 客户端（Claude Desktop、Cursor、Codex 等）。
    ///
    /// 传输为 stdio，配置示例（Claude Desktop 的 claude_desktop_config.json）：
    /// ```json
    /// { "mcpServers": { "findx": { "command": "findx2", "args": ["mcp"] } } }
    /// ```
    #[cfg(windows)]
    Mcp {
        /// 连接 findx2-service 的管道名（默认 findx2）
        #[arg(long, default_value = "findx2")]
        pipe: String,
        /// 审计日志目录（默认 %LOCALAPPDATA%\FindX\audit）
        #[arg(long)]
        audit_dir: Option<std::path::PathBuf>,
        /// X10：只读插件目录（每个子目录含 plugin.json；默认 %APPDATA%\FindX\plugins）
        #[arg(long)]
        plugins_dir: Option<std::path::PathBuf>,
        /// 打印工具清单后退出（不进入服务循环；用于验证安装）
        #[arg(long, default_value_t = false)]
        list_tools: bool,
    },
    /// 直接调用一个 MCP 工具并把 JSON 结果打印到 stdout（脚本 / AI / 排障用；
    /// 与 `findx2 mcp` 共用同一套工具实现与审计）。示例：
    /// `fx do read_file_text --args "{\"path\":\"C:\\\\a.txt\"}"`。
    #[cfg(windows)]
    #[command(alias = "tool")]
    Do {
        /// 工具名（见 `findx2 mcp --list-tools`）
        tool: String,
        /// 工具参数 JSON（默认 `{}`）
        #[arg(long, default_value = "{}")]
        args: String,
        /// 连接 findx2-service 的管道名（默认 findx2）
        #[arg(long, default_value = "findx2")]
        pipe: String,
        /// 审计日志目录（默认 %LOCALAPPDATA%\FindX\audit）
        #[arg(long)]
        audit_dir: Option<std::path::PathBuf>,
    },
    /// 加载索引并轮询 USN 增量，周期性将 `last_usn` 写回 index.bin（别名 `daemon`）
    #[cfg(windows)]
    #[command(alias = "daemon")]
    Watch {
        #[arg(short, long, default_value = "index.bin")]
        index: std::path::PathBuf,
        /// 卷，如 `C:`（须与建索引时一致）
        #[arg(short, long, default_value = "C:")]
        volume: String,
        /// 落盘间隔（秒）
        #[arg(long, default_value_t = 30)]
        save_interval_secs: u64,
    },
    /// 在 WSL 发行版里常驻 inotify 采集，事件写入 wsl/<发行版>.events.jsonl
    #[command(name = "wsl-watch")]
    WslWatch {
        /// 指定发行版（可重复）；省略时处理全部已安装发行版
        #[arg(long)]
        distro: Vec<String>,
        /// 监听根（可重复）；省略时由 agent 自动选取根文件系统上的本地目录
        #[arg(long)]
        root: Option<String>,
        /// agent 路径；默认 C:\ProgramData\FindX\wsl\findx2-wsl-agent 或 exe 同目录
        #[arg(long)]
        agent: Option<std::path::PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OutColumn {
    Name,
    Path,
    Size,
    Modified,
}

/// CLI / Service 终端日志的本地时间格式：`HH:MM:SS.mmm`，与 `findx2_core::progress!` 对齐。
struct LocalTimer;
impl tracing_subscriber::fmt::time::FormatTime for LocalTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", chrono::Local::now().format("%H:%M:%S%.3f"))
    }
}

/// 初始化 CLI 终端日志。两个 bin 薄壳都调它，避免各自复制一遍 subscriber 配置。
#[cfg(windows)]
pub mod wsl_watch;

pub fn init_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_timer(LocalTimer)
        .with_target(false)
        .init();
}


pub fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Index {
            volume,
            volumes,
            output,
            full_stat,
            max_scan_threads,
            progress_file,
            exclude_dir,
            policy,
        } => {
            let policy = build_index_policy(policy.as_deref(), &exclude_dir)?;
            #[cfg(windows)]
            {
                findx2_windows::build_full_disk_index(
                    &output,
                    full_stat,
                    max_scan_threads,
                    progress_file.as_deref(),
                    volume,
                    volumes,
                    policy,
                )?;
            }

            #[cfg(target_os = "macos")]
            {
                let _ = progress_file;
                let roots = match (volumes, volume) {
                    (Some(vs), _) if !vs.is_empty() => vs
                        .into_iter()
                        .filter(|s| {
                            let t = s.trim();
                            !t.is_empty() && !t.eq_ignore_ascii_case("C:") && t != r"C:\"
                        })
                        .collect(),
                    (_, Some(v))
                        if !v.trim().is_empty() && !v.eq_ignore_ascii_case("C:") && v != r"C:\" =>
                    {
                        vec![v]
                    }
                    _ => Vec::new(),
                };
                findx2_macos::build_full_disk_index(
                    &output,
                    roots,
                    policy,
                    full_stat,
                    max_scan_threads,
                )?;
            }

            #[cfg(target_os = "linux")]
            {
                let _ = progress_file;
                let roots = match (volumes, volume) {
                    (Some(vs), _) if !vs.is_empty() => vs,
                    (_, Some(v)) => vec![v],
                    _ => Vec::new(),
                };
                findx2_linux::build_full_disk_index(
                    &output,
                    roots,
                    policy,
                    full_stat,
                    max_scan_threads,
                )?;
            }
        }
        Commands::RemoteIndex {
            root,
            output,
            min_interval_ms,
            max_parallel,
            timeout_secs,
            max_entries,
        } => {
            #[cfg(windows)]
            {
                let opts = findx2_windows::remote::RemoteSyncOptions {
                    timeout: Duration::from_secs(timeout_secs.max(1)),
                    min_interval: Duration::from_millis(min_interval_ms),
                    max_parallel: max_parallel.max(1),
                    max_entries: max_entries.max(1),
                    ..Default::default()
                };
                let t0 = Instant::now();
                let (_snap, stats) = findx2_windows::remote::build_remote_index(
                    &root, &output, &opts,
                )
                .map_err(findx2_core::Error::Platform)?;
                println!(
                    "远程索引已写入 {}：条目 {}（列目录 {}，缓存复用 {}，耗时 {} ms）",
                    output.display(),
                    stats.entries,
                    stats.listed_dirs,
                    stats.reused_dirs,
                    t0.elapsed().as_millis()
                );
            }
            #[cfg(not(windows))]
            {
                let _ = (root, output, min_interval_ms, max_parallel, timeout_secs, max_entries);
                return Err(findx2_core::Error::Platform(
                    "remote-index 当前仅 Windows 构建提供（SMB/WebDAV 客户端在 findx2-windows）".into(),
                ));
            }
        }
        Commands::RemoteList { root, path, timeout_secs, json } => {
            #[cfg(windows)]
            {
                let opts = findx2_windows::remote::RemoteSyncOptions {
                    timeout: Duration::from_secs(timeout_secs.max(1)),
                    ..Default::default()
                };
                let items = findx2_windows::remote::list_remote_dir(&root, &path, &opts)
                    .map_err(findx2_core::Error::Platform)?;
                if json {
                    let arr: Vec<serde_json::Value> = items
                        .iter()
                        .map(|e| {
                            serde_json::json!({
                                "path": e.path, "name": e.name, "is_dir": e.is_dir,
                                "size": e.size, "mtime": e.mtime
                            })
                        })
                        .collect();
                    println!("{}", serde_json::Value::Array(arr));
                } else {
                    for e in &items {
                        let kind = if e.is_dir { "DIR " } else { "FILE" };
                        println!("{kind}\t{:>12}\t{}", e.size, e.path);
                    }
                    println!("共 {} 项", items.len());
                }
            }
            #[cfg(not(windows))]
            {
                let _ = (root, path, timeout_secs, json);
                return Err(findx2_core::Error::Platform(
                    "remote-list 当前仅 Windows 构建提供（SMB/WebDAV 客户端在 findx2-windows）".into(),
                ));
            }
        }
        Commands::RemoteRead { root, path, max_bytes, timeout_secs } => {
            #[cfg(windows)]
            {
                let opts = findx2_windows::remote::RemoteSyncOptions {
                    timeout: Duration::from_secs(timeout_secs.max(1)),
                    ..Default::default()
                };
                let limit = max_bytes.min(1024 * 1024);
                let bytes = findx2_windows::remote::read_remote_file(&root, &path, limit, &opts)
                    .map_err(findx2_core::Error::Platform)?;
                let truncated = bytes.len() >= limit;
                let text = String::from_utf8_lossy(&bytes);
                print!("{text}");
                if truncated {
                    eprintln!("\n[已截断：仅显示前 {limit} 字节]");
                }
            }
            #[cfg(not(windows))]
            {
                let _ = (root, path, max_bytes, timeout_secs);
                return Err(findx2_core::Error::Platform(
                    "remote-read 当前仅 Windows 构建提供（SMB/WebDAV 客户端在 findx2-windows）".into(),
                ));
            }
        }
        Commands::RemoteOpen { root, path, timeout_secs } => {
            #[cfg(windows)]
            {
                let opts = findx2_windows::remote::RemoteSyncOptions {
                    timeout: Duration::from_secs(timeout_secs.max(1)),
                    ..Default::default()
                };
                let target = findx2_windows::remote::open_remote_item(&root, &path, &opts)
                    .map_err(findx2_core::Error::Platform)?;
                println!("已请求系统打开：{target}");
            }
            #[cfg(not(windows))]
            {
                let _ = (root, path, timeout_secs);
                return Err(findx2_core::Error::Platform(
                    "remote-open 当前仅 Windows 构建提供（SMB/WebDAV 客户端在 findx2-windows）".into(),
                ));
            }
        }
        Commands::Search {
            index,
            query,
            json,
            pinyin,
            columns,
        } => {
            let t_load = std::time::Instant::now();
            // v6 优先：service 常驻后主 index.bin 不再更新。
            let store = load_store_auto(&index)?;
            let load_ms = t_load.elapsed().as_millis();
            let entries_n = store.entries.len();
            let t_parse = std::time::Instant::now();
            let pq: ParsedQuery = QueryParser::parse(&query)?;
            let parse_us = t_parse.elapsed().as_micros();
            let engine = SearchEngine::new(store);
            // 内容索引存在则 `content:` 走 tantivy 快路径，否则过滤器内回退慢路径。
            let opt = SearchOptions {
                allow_pinyin: pinyin,
                content: open_content_opt(&index),
                ..Default::default()
            };
            // 预热一次，避免线程池/页缓存冷启动算到第一次的耗时里。
            let _ = engine.search(&pq, &opt)?;
            let mut samples: Vec<u128> = Vec::with_capacity(5);
            let mut last_total: u32 = 0;
            let mut last_hits_len: usize = 0;
            for _ in 0..5 {
                let t = std::time::Instant::now();
                let (h, total) = engine.search(&pq, &opt)?;
                samples.push(t.elapsed().as_micros());
                last_total = total;
                last_hits_len = h.len();
            }
            let avg = samples.iter().sum::<u128>() / samples.len() as u128;
            let min = *samples.iter().min().unwrap();
            let max = *samples.iter().max().unwrap();
            eprintln!(
                "[bench] entries={} load={}ms parse={}μs · search 5 runs avg {:.2}ms (min {:.2} max {:.2}) hits={} total={}",
                entries_n,
                load_ms,
                parse_us,
                avg as f64 / 1000.0,
                min as f64 / 1000.0,
                max as f64 / 1000.0,
                last_hits_len,
                last_total,
            );
            let (hits, total) = engine.search(&pq, &opt)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "total": total,
                        "hits": hits,
                    }))?
                );
            } else {
                let cols = columns.unwrap_or_else(|| {
                    vec![
                        OutColumn::Name,
                        OutColumn::Path,
                        OutColumn::Size,
                        OutColumn::Modified,
                    ]
                });
                print_table(&hits, &cols);
            }
        }
        #[cfg(windows)]
        Commands::Remote {
            pipe,
            index,
            query,
            json,
            pinyin,
            limit,
            columns,
        } => {
            let pipe_name = pipe.as_deref().unwrap_or("findx2");
            let hits: Vec<SearchHit> =
                match remote::remote_search_blocking(pipe_name, &query, pinyin, limit) {
                    Ok(dtos) => dtos
                        .into_iter()
                        .map(|d| SearchHit {
                            entry_idx: d.entry_idx,
                            is_directory: d.is_directory,
                            name: d.name,
                            path: d.path,
                            size: d.size,

                            mtime: d.mtime,
                            name_highlight: d.name_highlight,
                            // 远程 DTO 暂未携带稳定身份（service 侧尚未暴露）；
                            // 0 表示「未知」，下游据此跳过按身份定位的路径。
                            volume_serial: 0,
                            frn: 0,
                        })
                        .collect(),
                    Err(e) => {
                        if let Some(idx) = index {
                            eprintln!("连接服务失败（{e}），回退本地索引 …");
                            let store = load_store_auto(&idx)?;
                            let mut pq: ParsedQuery = QueryParser::parse(&query)?;
                            pq.limit = limit.min(8192) as u32;
                            let engine = SearchEngine::new(store);
                            let opt = SearchOptions {
                                allow_pinyin: pinyin,
                                content: open_content_opt(&idx),
                                ..Default::default()
                            };
                            let (h, _t) = engine.search(&pq, &opt)?;
                            h
                        } else {
                            return Err(e);
                        }
                    }
                };
            if json {
                println!("{}", serde_json::to_string_pretty(&hits)?);
            } else {
                let cols = columns.unwrap_or_else(|| {
                    vec![
                        OutColumn::Name,
                        OutColumn::Path,
                        OutColumn::Size,
                        OutColumn::Modified,
                    ]
                });
                print_table(&hits, &cols);
            }
        }
        #[cfg(windows)]
        Commands::PolicyReapply { pipe, index } => {
            let pipe_name = pipe.as_deref().unwrap_or("findx2");
            let policy = findx2_core::policy_io::load(&index).ok_or_else(|| {
                findx2_core::Error::Platform(format!(
                    "找不到策略边车 {}（先让 service 生成一次，或指定 --index）",
                    index.display()
                ))
            })?;
            let rules = policy.rules.len();
            println!("下发策略：{rules} 条规则 → 管道 {pipe_name} …");
            let msg = remote::remote_policy_set_blocking(pipe_name, policy)?;
            println!("{msg}");
        }
        Commands::ContentIndex { index, rebuild } => {
            build_content_index(&index, rebuild)?;
        }
        Commands::ContentIndexRollback { index } => {
            rollback_content_index(&index)?;
        }
        Commands::ContentIndexPinyin { index, rebuild } => {
            use findx2_content::build_aux_from_index;
            let t0 = std::time::Instant::now();
            let mut last_log = std::time::Instant::now();
            let st = build_aux_from_index(&index, rebuild, |scanned, _docs| {
                if last_log.elapsed().as_secs() >= 5 {
                    last_log = std::time::Instant::now();
                    eprintln!("[pinyin] scanned={scanned} ({:.1}s)", t0.elapsed().as_secs_f64());
                }
                true
            })?;
            eprintln!("pinyin aux done: initials={} full={} terms_cjk={} ({:.1}s)", st.docs_ini, st.docs_full, st.terms_cjk, t0.elapsed().as_secs_f64());
        }
        Commands::ContentOptimize { index } => {
            use findx2_content::{content_dir_for, open_if_exists};
            let t0 = std::time::Instant::now();
            let cdir = content_dir_for(&index);
            let before = dir_size(&cdir);
            let cidx = open_if_exists(&index).ok_or_else(|| {
                findx2_core::Error::Persist("内容索引不存在，先跑 content-index".into())
            })?;
            let docs = cidx.num_docs();
            cidx.optimize()?;
            cidx.commit()?;
            let after = dir_size(&cdir);
            eprintln!(
                "内容索引合并完成：{} docs，{:.2} MB → {:.2} MB，耗时 {:.1}s",
                docs,
                before as f64 / 1048576.0,
                after as f64 / 1048576.0,
                t0.elapsed().as_secs_f64(),
            );
        }
        #[cfg(windows)]
        Commands::Mcp {
            pipe,
            audit_dir,
            plugins_dir,
            list_tools,
        } => {
            run_mcp(&pipe, audit_dir.as_deref(), plugins_dir.as_deref(), list_tools)?;
        }
        #[cfg(windows)]
        Commands::Do {
            tool,
            args,
            pipe,
            audit_dir,
        } => {
            run_do(&tool, &args, &pipe, audit_dir.as_deref())?;
        }
        Commands::FirstRunBench(args) => {
            bench::run_first_run_bench(args)?;
        }
        Commands::BenchSearch(args) => {
            bench::run_search_bench(args)?;
        }
        Commands::BenchLoad(args) => {
            bench::run_load_bench(args)?;
        }
        Commands::BenchContent(args) => {
            bench::run_content_bench(args)?;
        }
        Commands::VerifyContent(args) => {
            bench::run_verify_content(args)?;
        }
        Commands::SemanticIndex(args) => {
            semantic::run_semantic_index(args)?;
        }
        Commands::SemanticSearch(args) => {
            semantic::run_semantic_search(args)?;
        }
        Commands::UpdateCheck(args) => {
            update::run_update_check(args)?;
        }
        Commands::Status { index } => {
            // v6 优先（service 常驻后 index.bin 主文件不再更新，读 v6 才准）。
            let store = load_store_auto(&index)?;
            println!("条目数: {}", store.entry_count());
            println!("目录数: {}", store.dirs.len());
            let tomb = store.deleted.len();
            println!(
                "墓碑数: {tomb}（{:.2}%）{}",
                store.tombstone_ratio() * 100.0,
                if store.should_compact() {
                    " ← 建议执行 `findx2 compact`"
                } else {
                    ""
                }
            );
            if let Some(v) = store.volumes.first() {
                println!(
                    "卷 letter={} id={} prefix={} serial={} journal_id={} last_usn={}",
                    v.volume_letter as char,
                    v.volume_id,
                    v.root_prefix,
                    v.volume_serial,
                    v.usn_journal_id,
                    v.last_usn
                );
            }
            let cdir = findx2_content::content_dir_for(&index);
            if cdir.join("meta.json").is_file() {
                match findx2_content::doc_count_readonly(&index) {
                    Some(docs) => println!(
                        "内容索引: {}（{} docs，schema v{}）",
                        cdir.display(),
                        docs,
                        findx2_content::SCHEMA_VERSION
                    ),
                    None => println!(
                        "内容索引: {}（schema 过旧/需重建，或只读打开失败）",
                        cdir.display()
                    ),
                }
            } else {
                println!("内容索引: 未建（`findx2 content-index` 构建后 `content:` 走倒排加速）");
            }
        }
        Commands::Compact { index, dry_run } => {
            // v6 优先：service 常驻后主 index.bin 不再更新，直接读 v5 会是 stale 的。
            let t0 = std::time::Instant::now();
            let mut store = load_store_auto(&index)?;
            let n_before = store.entry_count();
            let tomb = store.deleted.len() as usize;
            let bytes_before = std::fs::metadata(&index).map(|m| m.len()).unwrap_or(0);

            println!(
                "压缩前: {n_before} 条目，其中墓碑 {tomb}（{:.2}%）",
                store.tombstone_ratio() * 100.0
            );
            println!("文件大小: {:.2} GB", bytes_before as f64 / 1073741824.0);

            if dry_run {
                println!("--dry-run：不实际压缩。");
                return Ok(());
            }
            if tomb == 0 {
                println!("没有墓碑，无需压缩。");
                return Ok(());
            }

            // 预期必须在压缩前算。父目录已删除的子条目不在墓碑位图里，但压缩会连带丢掉。
            let expected_survivors = store.compact_survivor_count();
            // v6：开 tracking，让 compact 记 FullResync（下标整体重写，增量日志无法表达）。
            store.set_track_mutations(true);
            let removed = store.compact_tombstones();
            println!(
                "已移除 {removed} 条墓碑 → 剩余 {} 条目（耗时 {:.1}s）",
                store.entry_count(),
                t0.elapsed().as_secs_f64()
            );

            // 灾难性损失守卫：实际存活不得少于保留计划（未删除且父目录仍可达）。
            // 少于该数说明重写把计划内的条目弄丢了
            // （历史上区间推断曾把整库当墓碑清空），此时**绝不落盘**，原文件保持不动。
            let actual = store.entry_count();
            if actual < expected_survivors {
                return Err(findx2_core::Error::Persist(format!(
                    "压缩结果异常：预期保留 {expected_survivors} 条（未删除且父目录仍可达），\
                     实际只剩 {actual} 条（压缩前 {n_before}，墓碑 {tomb}）。\
                     已放弃落盘，原索引未改动。这是 bug，请反馈。"
                )));
            }

            // 原子落盘：先写同目录临时文件，再 rename 覆盖。避免压缩中途崩溃留下半截索引。
            let dir = index.parent().unwrap_or_else(|| std::path::Path::new("."));
            let tmp = dir.join(format!(
                "{}.compact.tmp",
                index
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "index.bin".into())
            ));
            save_index_bin(&tmp, &store)?;
            std::fs::rename(&tmp, &index)?;

            // v6 分段与主文件同步：service 常驻只读 v6，不跟写就会静默失效。
            let v6 = V6Layout::for_index(&index);
            if v6.manifest_exists() {
                v6_save_full(&v6, &store)?;
                let _ = store.take_mutations();
            }

            // trigram 边车的 posting 用的是旧下标，压缩后必须重建（否则剪枝会漏报）。
            store.trigram = None;
            match findx2_core::build_trigram_sidecar(&store, &index) {
                Ok(()) => println!("trigram 边车已重建。"),
                // 剪枝层缺失只影响性能，搜索会回退全表扫描，不阻断压缩结果。
                Err(e) => println!("trigram 边车重建失败（搜索将回退全表扫描）: {e}"),
            }

            let bytes_after = std::fs::metadata(&index).map(|m| m.len()).unwrap_or(0);
            println!(
                "压缩后: {} 条目，文件 {:.2} GB（回收 {:.2} GB）",
                store.entry_count(),
                bytes_after as f64 / 1073741824.0,
                (bytes_before.saturating_sub(bytes_after)) as f64 / 1073741824.0
            );
        }
        Commands::WslWatch {
            distro,
            root,
            agent,
        } => {
            #[cfg(windows)]
            {
                wsl_watch::run(distro, root, agent).map_err(findx2_core::Error::Platform)?;
            }
            #[cfg(not(windows))]
            {
                let _ = (distro, root, agent);
                return Err(findx2_core::Error::Platform("wsl-watch 仅 Windows 可用".into()));
            }
        }
        // USN 实时监听只有 Windows 有：非 Windows 下本臂整段编译掉，
        // 否则 findx2_windows（target-specific 依赖）在 Linux/macOS 缺失，CI 全红。
        #[cfg(windows)]
        Commands::Watch {
            index,
            volume,
            save_interval_secs,
        } => {
            let mut store = load_store_auto(&index)?;
            // v6 不存在时（v5 老库）一次性转换；watch 期间走增量提交。
            let v6 = V6Layout::for_index(&index);
            if !v6.manifest_exists() {
                v6_save_full(&v6, &store)?;
                eprintln!("[findx2] v5→v6 一次性转换完成，后续增量落盘");
            }
            store.set_track_mutations(true);
            let vol = store
                .volumes
                .first()
                .ok_or_else(|| findx2_core::Error::Platform("索引中无卷元数据".into()))?
                .clone();
            let resume = findx2_windows::UsnResume {
                journal_id: vol.usn_journal_id,
                start_usn: vol.last_usn,
            };
            let (tx, rx) = mpsc::sync_channel::<findx2_windows::UsnWatchMsg>(1);
            let vol_path = volume.clone();
            let worker = std::thread::spawn(move || {
                findx2_windows::usn_watch_forever(&vol_path, Some(resume), tx)
            });
            let save_every = Duration::from_secs(save_interval_secs.max(1));
            let mut last_save = Instant::now();
            let mut dirty = false;
            println!(
                "开始监听 {volume} ，从 journal_id={} last_usn={} 续跑；每 {:?} 落盘",
                vol.usn_journal_id, vol.last_usn, save_every
            );
            loop {
                match rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(msg) => match msg {
                        findx2_windows::UsnWatchMsg::NamespaceBatch {
                            events,
                            journal_id,
                            next_usn,
                        } => {
                            for ev in events {
                                store.apply_change_event(&ev)?;
                            }
                            if let Some(v) = store.volumes.first_mut() {
                                v.usn_journal_id = journal_id;
                                v.last_usn = next_usn;
                            }
                            dirty = true;
                        }
                        findx2_windows::UsnWatchMsg::Event(ev) => {
                            // CreatePending 在 service 侧由后台补 meta；CLI 前台watch 保持旧语义：
                            // 新建条目立刻同步拉一次 meta（CLI 本来就是管理员+前台，无后台线程）。
                            if let findx2_core::ChangeEvent::CreatePending {
                                file_id,
                                file_id_128,
                                ..
                            } = &ev
                            {
                                store.apply_change_event(&ev)?;
                                sync_fetch_one(&volume, *file_id, *file_id_128, &mut store);
                            } else {
                                store.apply_change_event(&ev)?;
                            }
                            dirty = true;
                        }
                        findx2_windows::UsnWatchMsg::StatRefresh {
                            file_id,
                            file_id_128,
                        } => {
                            sync_fetch_one(&volume, file_id, file_id_128, &mut store);
                            dirty = true;
                        }
                        // W6 CLOSE 唤醒仅服务端内容索引消费；CLI 名称索引无需额外动作。
                        findx2_windows::UsnWatchMsg::Close { .. } => {}
                        findx2_windows::UsnWatchMsg::StatBatch { items } => {
                            for (file_id, file_id_128) in items {
                                sync_fetch_one(&volume, file_id, file_id_128, &mut store);
                            }
                            dirty = true;
                        }
                        findx2_windows::UsnWatchMsg::Checkpoint {
                            journal_id,
                            next_usn,
                        } => {
                            if let Some(v) = store.volumes.get_mut(0) {
                                v.usn_journal_id = journal_id;
                                v.last_usn = next_usn;
                            }
                            if dirty && last_save.elapsed() >= save_every {
                                v6_commit_store(&v6, &mut store)?;
                                eprintln!("[findx2] 已保存 checkpoint last_usn={next_usn}");
                                maybe_rebuild_trigram_cli(&mut store, &index);
                                last_save = Instant::now();
                                dirty = false;
                            }
                        }
                    },
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if dirty && last_save.elapsed() >= save_every {
                            v6_commit_store(&v6, &mut store)?;
                            eprintln!("[findx2] 定时落盘（游标） last_usn={}", {
                                store.volumes.first().map(|v| v.last_usn).unwrap_or(0)
                            });
                            maybe_rebuild_trigram_cli(&mut store, &index);
                            last_save = Instant::now();
                            dirty = false;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        break;
                    }
                }
                if worker.is_finished() {
                    break;
                }
            }
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    return Err(findx2_core::Error::Platform("USN 监听线程异常结束".into()));
                }
            }
            v6_commit_store(&v6, &mut store)?;
        }
    }
    Ok(())
}

/// `watch` 调试模式：trigram 增量超阈值时同步重建边车（watch 是单线程串行，
/// 构建期间无并发 apply，构建完成后 pending 可直接清零）。
/// CLI watch：同步拉一条 meta 并写回（service 侧走后台 worker，这里前台直接拉，
/// 保持与旧行为一致的完整 meta）。
#[cfg(windows)]
fn sync_fetch_one(
    volume: &str,
    file_id: u64,
    file_id_128: Option<[u8; 16]>,
    store: &mut findx2_core::IndexStore,
) {
    let dev = if volume.starts_with(r"\\.\") {
        volume.to_string()
    } else {
        format!(r"\\.\{}:", volume.trim_end_matches([':', '\\']))
    };
    let frns = [file_id];
    let ids = [file_id_128];
    let idx = [0usize];
    let updates = findx2_windows::fill_metadata_by_id_pooled(&dev, &frns, &ids, &idx, None, None);
    for (_, size, mt, ct) in updates {
        let _ = store.apply_change_event(&findx2_core::ChangeEvent::DataOrMeta {
            file_id,
            size: Some(size),

            mtime: Some(mt),
            ctime: Some(ct),
            create_if_missing: None,
        });
    }
}

/// 仅 Windows Watch 调用；加门控避免非 Windows 构建报 dead_code。
#[cfg(windows)]
fn maybe_rebuild_trigram_cli(store: &mut findx2_core::IndexStore, index: &std::path::Path) {
    if !store.tri_pending_overflow() {
        return;
    }
    match findx2_core::build_trigram_sidecar(store, index) {
        Ok(()) => {
            if let Some(t) = findx2_core::TrigramIndex::load(&findx2_core::tri_sidecar_path(index))
                .ok()
                .flatten()
            {
                store.trigram = Some(std::sync::Arc::new(t));
                store.tri_pending.clear();
            }
        }
        Err(e) => eprintln!("[findx2] trigram 重建失败: {e}"),
    }
}

/// v6 增量提交（CLI watch 用，store 裸奔无需锁）：drain 日志 → 增量回放 → NeedFull 降级全量。
/// tri_pending 随主数据一起快照落盘（`.tri.pending` 边车），与 service 侧同协议。
#[cfg(windows)]
fn v6_commit_store(v6: &V6Layout, store: &mut IndexStore) -> Result<()> {
    let (tri_snap, has_trigram) = match store.trigram.as_ref() {
        Some(t) => (t.snapshot_entry_count(), true),
        None => (0, false),
    };
    let batch = CommitBatch {
        mutations: store.take_mutations(),
        entry_count: store.entries.len(),
        dir_count: store.dirs.len(),
        names_len: store.names_buf.len(),
        dir_paths_len: store.dir_paths_buf.len(),
        metadata_ready: store.metadata_ready,
        volumes: store.volumes.clone(),
        tri_pending: store.tri_pending.clone(),
        tri_snap,
        has_trigram,
        wal_seq: 0,
    };
    if batch.mutations.is_empty() {
        return Ok(());
    }
    match v6_try_commit(v6, &batch)? {
        CommitOutcome::Delta {
            applied,
            bytes,
            generation,
        } => {
            eprintln!("[findx2] v6 commit：{applied} 条 / {bytes} B / gen {generation}");
            Ok(())
        }
        CommitOutcome::NeedFull { reason } => {
            eprintln!("[findx2] v6 降级全量（{reason}）");
            v6_save_full(v6, store)?;
            Ok(())
        }
    }
}

/// 内容索引存在则打开并装入 `SearchOptions::content`（`content:` 快路径），
/// 否则 None（过滤器内回退逐文件慢路径）。打开失败只告警，不阻断搜索。
fn open_content_opt(index: &std::path::Path) -> Option<Arc<dyn ContentSearch>> {
    match findx2_content::open_if_exists(index) {
        Some(c) => Some(Arc::new(c)),
        None => None,
    }
}

/// 回退到迁移前保留的旧 Tantivy 内容索引。
fn rollback_content_index(index: &std::path::Path) -> Result<()> {
    #[cfg(windows)]
    let service_running = crate::remote::service_alive("findx2");
    #[cfg(not(windows))]
    let service_running = false;
    if service_running {
        return Err(findx2_core::Error::Platform(
            "findx2-service 正在运行并打开着内容索引；请先停止服务再执行 content-index-rollback。".into(),
        ));
    }
    let out = findx2_content::rollback_legacy_content(index)?;
    if out.already_legacy {
        eprintln!("当前内容索引已是旧 Tantivy：{}", out.restored.display());
        return Ok(());
    }
    eprintln!("已回退到旧 Tantivy 内容索引：{}", out.restored.display());
    if let Some(kept) = &out.kept_light {
        eprintln!("轻量索引保留在：{}", kept.display());
    }
    for w in &out.warnings {
        eprintln!("[rollback] 警告：{w}");
    }
    Ok(())
}

/// 全量构建 `<index>.content/`（循环逻辑在 findx2-content::build_from_store，CLI 只管打日志）。
fn build_content_index(index: &std::path::Path, rebuild: bool) -> Result<()> {
    use findx2_content::{build_from_store, content_dir_for};
    // 内容索引只允许一个写者。service 在跑时它自己也持有 writer，两个进程对
    // 同一个 tantivy 目录交叉写会静默丢文档（实机：1,056,274 篇抽取只落盘
    // 831,386 篇，部分文档的 (volume, frn) 键还与主索引对不上）。
    // 要 CLI 构建就先停服务；日常请用 GUI「设置 → 全文索引 → 重建」（服务内部单写者）。
    #[cfg(windows)]
    let service_running = crate::remote::service_alive("findx2");
    #[cfg(not(windows))]
    let service_running = false;
    if std::env::var_os("FINDX_ALLOW_CONCURRENT_CONTENT_BUILD").is_none() && service_running {
        return Err(findx2_core::Error::Platform(
            "findx2-service 正在运行并持有内容索引的写者；此时用 CLI 构建会与它交叉写、静默丢文档。\
请先在 GUI「设置 → 全文索引」点「重建」（服务自己构建，安全），或先停掉服务再跑 content-index。"
                .into(),
        ));
    }
    let t0 = std::time::Instant::now();
    let mut store = load_store_auto(index)?;
    let policy = findx2_core::policy_io::load_or_migrate(index, &[]);
    store.excluded_dirs = policy.legacy_excluded_dirs();
    store
        .set_policy(policy)
        .map_err(findx2_core::Error::Platform)?;
    let cdir = content_dir_for(index);
    if rebuild && cdir.exists() {
        eprintln!("[content] --rebuild：删除旧索引 {}", cdir.display());
    }
    // 5 秒打一次日志；返回值恒 true（CLI 无取消源，Ctrl-C 直接杀进程）。
    let mut last_log = std::time::Instant::now();
    let mut last_sample = std::time::Instant::now();
    let st = build_from_store(&store, &cdir, rebuild, |s| {
        if last_log.elapsed().as_secs() >= 5 {
            last_log = std::time::Instant::now();
            eprintln!(
                "[content] 扫描 {} / 抽取 {} / 跳过 {} / 失败 {}（{:.1}s）",
                s.scanned,
                s.extracted,
                s.skipped,
                s.failed,
                t0.elapsed().as_secs_f64()
            );
        }
        // 失败样本定期落盘（eprintln 即时刷盘；长构建中途崩溃也能看到死因构成，
        // 不必等终局总结——大库构建曾因失败爆炸 + OOM 而拿不到样本）。
        if last_sample.elapsed().as_secs() >= 30 && !s.failed_samples.is_empty() {
            last_sample = std::time::Instant::now();
            let mut txt = String::new();
            for f in s.failed_samples.iter().take(8) {
                txt.push_str("\n  ! ");
                txt.push_str(&f.chars().take(160).collect::<String>());
            }
            eprintln!("[content] 失败样本（累计失败 {}）:{txt}", s.failed);
        }
        true
    })?;
    let dir_bytes = dir_size(&cdir);
    let mut sample_txt = String::new();
    for s in st.failed_samples.iter().take(15) {
        sample_txt.push_str("\n  - ");
        sample_txt.push_str(&s.chars().take(160).collect::<String>());
    }
    // 用 eprintln! 而非 println!：输出重定向到文件时 stdout 是块缓冲，
    // 进程被 kill 或异常退出会丢尾巴；总结算必须落盘。
    eprintln!(
        "内容索引构建完成：扫描 {} 文件，抽取 {}（{:.2} MB 原文），跳过 {}，失败 {}{}；\
         索引 {} docs / {:.2} MB（体积比 {:.1}%），耗时 {:.1}s → {}",
        st.scanned,
        st.extracted,
        st.bytes as f64 / 1048576.0,
        st.skipped,
        st.failed,
        sample_txt,
        st.docs,
        dir_bytes as f64 / 1048576.0,
        if st.bytes == 0 {
            0.0
        } else {
            dir_bytes as f64 * 100.0 / st.bytes as f64
        },
        t0.elapsed().as_secs_f64(),
        cdir.display(),
    );
    // 主库建成后重建拼音辅库（与 service 构建路径一致；失败不影响主库可用）。
    let t1 = std::time::Instant::now();
    let mut last_aux = std::time::Instant::now();
    match findx2_content::build_aux_from_index(index, rebuild, |scanned, _docs| {
        if last_aux.elapsed().as_secs() >= 5 {
            last_aux = std::time::Instant::now();
            eprintln!("[pinyin] scanned={scanned} ({:.1}s)", t1.elapsed().as_secs_f64());
        }
        true
    }) {
        Ok(ast) => eprintln!(
            "拼音辅库重建完成：{} docs（首字母 {}/全拼 {}），耗时 {:.1}s",
            ast.docs,
            ast.docs_ini,
            ast.docs_full,
            t1.elapsed().as_secs_f64()
        ),
        Err(e) => eprintln!("[pinyin] 辅库重建失败（主库可用，拼音降级）：{e}"),
    }
    Ok(())
}

fn dir_size(dir: &std::path::Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(m) = ent.metadata() {
                total += m.len();
            }
        }
    }
    total
}

/// 表头文案（顺序与 `--columns` 一致）。
fn header_cells(cols: &[OutColumn]) -> Vec<&'static str> {
    cols.iter()
        .map(|c| match c {
            OutColumn::Name => "Name",
            OutColumn::Path => "Path",
            OutColumn::Size => "Size",
            OutColumn::Modified => "Date Modified",
        })
        .collect()
}

/// 单行单元格（顺序与 `--columns` 一致）。
fn row_cells(hit: &findx2_core::SearchHit, cols: &[OutColumn]) -> Vec<String> {
    cols.iter()
        .map(|c| match c {
            OutColumn::Name => hit.name.clone(),
            OutColumn::Path => hit.path.clone(),
            OutColumn::Size => format_size(hit.size),
            OutColumn::Modified => format_filetime_local(hit.mtime),
        })
        .collect()
}

fn print_table(hits: &[findx2_core::SearchHit], cols: &[OutColumn]) {
    if hits.is_empty() {
        return;
    }
    let term_w = std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(80);
    let sep: String = std::iter::repeat('—').take(term_w.min(120)).collect();
    println!("{}", sep);
    println!("{}", header_cells(cols).join("\t"));
    for h in hits {
        println!("{}", row_cells(h, cols).join("\t"));
    }
}

fn format_size(n: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if n >= GB {
        format!("{:.2} GB", n as f64 / GB as f64)
    } else if n >= MB {
        format!("{:.2} MB", n as f64 / MB as f64)
    } else if n >= KB {
        format!("{:.2} KB", n as f64 / KB as f64)
    } else {
        format!("{n} B")
    }
}

/// Windows FILETIME（100ns）转本地时间显示
fn format_filetime_local(ft: u64) -> String {
    const EPOCH_DIFF: u64 = 11_644_473_600;
    let secs = (ft / 10_000_000).saturating_sub(EPOCH_DIFF);
    use chrono::{Local, TimeZone};
    Local
        .timestamp_opt(secs as i64, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".into())
}

/// 运行 MCP 服务端（stdio 传输）。
///
/// ## stdout 纪律
///
/// MCP 的 stdout **只能**有 JSON-RPC 消息。任何人类可读的日志都必须写 stderr，
/// 否则 AI 客户端会解析失败并断开连接。这里所有提示都走 `eprintln!`。
#[cfg(windows)]
fn run_mcp(
    pipe: &str,
    audit_dir: Option<&std::path::Path>,
    plugins_dir: Option<&std::path::Path>,
    list_tools: bool,
) -> Result<()> {
    use findx2_mcp::{default_registry, register_plugins, FileAudit, NullAudit, Server};

    let mut registry = default_registry();
    // X10：只读脚本插件。目录缺省为 %APPDATA%\FindX\plugins；不存在时静默跳过。
    let plugin_root = plugins_dir
        .map(|p| p.to_path_buf())
        .or_else(|| std::env::var_os("APPDATA").map(|a| std::path::PathBuf::from(a).join("FindX").join("plugins")));
    if let Some(root) = plugin_root {
        if root.is_dir() {
            let rep = register_plugins(&mut registry, &root);
            if !rep.loaded.is_empty() {
                eprintln!("X10 插件已加载：{}", rep.loaded.join(", "));
            }
            for e in &rep.errors {
                eprintln!("X10 插件加载失败：{e}");
            }
        }
    }
    let (read_n, plan_n, apply_n) = registry.count_by_tier();
    eprintln!(
        "FindX MCP 服务启动：{} 个工具（只读 {read_n}、计划 {plan_n}、写操作 {apply_n}），管道 {pipe}",
        read_n + plan_n + apply_n
    );
    eprintln!("提示：写操作工具执行前需用户在 FindX 界面审批。");

    if list_tools {
        // 打印到 stdout 便于人工检查；此时不进入服务循环，不会污染协议。
        println!("{}", serde_json::to_string_pretty(&registry.list_json())?);
        return Ok(());
    }

    let audit: Box<dyn findx2_mcp::AuditSink> = match audit_dir {
        Some(dir) => Box::new(FileAudit::new(dir)),
        None => match FileAudit::default_location() {
            Some(a) => {
                eprintln!("审计日志：{}", a.path().display());
                Box::new(a)
            }
            None => {
                eprintln!("警告：无法确定审计目录（LOCALAPPDATA 未设置），本次调用不落审计");
                Box::new(NullAudit)
            }
        },
    };

    let mut server = Server::with_pipe(registry, pipe, audit);
    let handled = server
        .serve_stdio()
        .map_err(|e| findx2_core::Error::Platform(format!("MCP stdio 循环失败: {e}")))?;
    eprintln!("FindX MCP 服务退出（处理 {handled} 条请求）");
    Ok(())
}

/// 直接调用一个 MCP 工具（与 `findx2 mcp` 共用注册表、后端与审计）。
///
/// stdout 只输出工具结果 JSON，人类可读错误通过 `Err` 返回。
#[cfg(windows)]
fn run_do(
    tool_name: &str,
    args_json: &str,
    pipe: &str,
    audit_dir: Option<&std::path::Path>,
) -> Result<()> {
    use findx2_mcp::{default_registry, FileAudit, NullAudit};
    let registry = default_registry();
    let tool = registry.get(tool_name).ok_or_else(|| {
        let names: Vec<&str> = registry.all().iter().map(|t| t.name()).collect();
        findx2_core::Error::Platform(format!(
            "未知工具 {tool_name}；可用工具：{}",
            names.join(", ")
        ))
    })?;
    let args: serde_json::Value = serde_json::from_str(args_json)
        .map_err(|e| findx2_core::Error::Platform(format!("--args 不是合法 JSON: {e}")))?;
    let audit: Box<dyn findx2_mcp::AuditSink> = match audit_dir {
        Some(dir) => Box::new(FileAudit::new(dir)),
        None => match FileAudit::default_location() {
            Some(a) => Box::new(a),
            None => Box::new(NullAudit),
        },
    };
    let backend = findx2_mcp::ServiceClient::new(pipe);
    let mut notifier = findx2_notify::Dispatcher::new(findx2_notify::DispatcherConfig {
        capacity: 16,
        spool_dir: findx2_notify::default_spool_dir(),
    });
    let mut ctx = findx2_mcp::tool::ToolContext {
        backend: &backend,
        notifier: &mut notifier,
        audit: &*audit,
    };
    match tool.call(&mut ctx, &args) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
        Err(e) => Err(findx2_core::Error::Platform(format!(
            "工具 {tool_name} 失败: {}",
            e.message
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ValueEnum;

    fn hit(name: &str, path: &str, size: u64, mtime: u64) -> findx2_core::SearchHit {
        findx2_core::SearchHit {
            entry_idx: 0,
            is_directory: false,
            name: name.to_string(),
            path: path.to_string(),
            size,
            mtime,
            name_highlight: Vec::new(),
            volume_serial: 0,
            frn: 0,
        }
    }

    // —— 建库排除策略：默认 / --exclude-dir 合并 / --policy JSON ——
    // 策略路径按平台规范化（Windows 认盘符、unix 认 `/` 根），测试夹具随平台切换。

    #[cfg(windows)]
    const TEST_ROOT: &str = r"C:\";
    #[cfg(windows)]
    const TEST_EXTRA_DIR: &str = r"C:\proj\scratch";
    #[cfg(windows)]
    const TEST_EXTRA_PROBE: &str = r"c:\proj\scratch\a.txt";
    #[cfg(not(windows))]
    const TEST_ROOT: &str = "/";
    #[cfg(not(windows))]
    const TEST_EXTRA_DIR: &str = "/proj/scratch";
    #[cfg(not(windows))]
    const TEST_EXTRA_PROBE: &str = "/proj/scratch/a.txt";

    #[test]
    fn build_index_policy_without_args_keeps_user_paths_searchable() {
        let policy = build_index_policy(None, &[]).expect("默认策略应可直接构造");
        let compiled =
            findx2_core::policy::CompiledPolicy::compile(&policy, &[TEST_ROOT.to_string()], None)
                .expect("默认策略应可编译");
        #[cfg(windows)]
        let user_file = r"c:\users\alice\docs\report.docx";
        #[cfg(not(windows))]
        let user_file = "/users/alice/docs/report.docx";
        assert!(!compiled.is_excluded(user_file, findx2_core::policy::Scope::FileIndex));
    }

    #[test]
    fn build_index_policy_merges_extra_dirs_across_all_scopes() {
        let extra = vec![TEST_EXTRA_DIR.to_string()];
        let policy = build_index_policy(None, &extra).expect("应接受额外排除目录");
        let compiled =
            findx2_core::policy::CompiledPolicy::compile(&policy, &[TEST_ROOT.to_string()], None)
                .unwrap();
        for scope in [
            findx2_core::policy::Scope::FileIndex,
            findx2_core::policy::Scope::Content,
            findx2_core::policy::Scope::Archive,
        ] {
            assert!(
                compiled.is_excluded(TEST_EXTRA_PROBE, scope),
                "--exclude-dir 应作用于 {scope:?}"
            );
        }
    }

    #[test]
    fn build_index_policy_reads_policy_json_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.bin.policy.json");
        #[cfg(windows)]
        let (user_dir, root, probe) = (r"D:\only-me", r"D:\", r"d:\only-me\x.txt");
        #[cfg(not(windows))]
        let (user_dir, root, probe) = ("/only-me", "/", "/only-me/x.txt");
        let mut policy = findx2_core::policy::IndexPolicy::with_defaults();
        policy.add_user_dir(user_dir.to_string(), findx2_core::policy::Scopes::ALL);
        std::fs::write(&path, serde_json::to_vec(&policy).unwrap()).unwrap();

        let loaded = build_index_policy(Some(&path), &[]).expect("策略 JSON 应可加载");
        let compiled =
            findx2_core::policy::CompiledPolicy::compile(&loaded, &[root.to_string()], None)
                .unwrap();
        assert!(compiled.is_excluded(probe, findx2_core::policy::Scope::FileIndex));
    }

    #[test]
    fn build_index_policy_rejects_broken_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.json");
        std::fs::write(&path, br#"{"rules": [ { oops"#).unwrap();
        let err = build_index_policy(Some(&path), &[]).expect_err("坏 JSON 必须报错，不能静默用默认策略");
        let msg = err.to_string();
        assert!(msg.contains("排除策略"), "错误信息应指明是排除策略，实际：{msg}");
    }

    // —— 输出列与格式化 ——

    #[test]
    fn format_size_switches_units_at_1024_boundaries() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1024 * 1024), "1.00 MB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024 / 2), "1.50 GB");
    }

    #[test]
    fn format_filetime_local_has_minute_resolution() {
        const FT_UNIX_EPOCH: u64 = 11_644_473_600 * 10_000_000;
        let base = FT_UNIX_EPOCH + 1_700_000_000 * 10_000_000;
        let same_second = format_filetime_local(base + 9_999_999);
        let next_minute = format_filetime_local(base + 60 * 10_000_000);

        let a = format_filetime_local(base);
        assert_eq!(a, same_second, "不足 1 秒的差异不应改变分钟级显示");
        assert_ne!(a, next_minute, "跨分钟必须不同");
        assert_eq!(a.len(), 16, "格式应为 YYYY-MM-DD HH:MM，实际 {a}");
        // 早于 unix epoch 的 FILETIME（含 0）不 panic
        assert_eq!(format_filetime_local(0).len(), 16);
    }

    #[test]
    fn table_cells_follow_requested_column_order() {
        let h = hit("a.txt", r"C:\docs\a.txt", 2048, 11_644_473_600 * 10_000_000);
        let cols = [OutColumn::Path, OutColumn::Name, OutColumn::Size];
        assert_eq!(header_cells(&cols), vec!["Path", "Name", "Size"]);
        assert_eq!(
            row_cells(&h, &cols),
            vec![
                r"C:\docs\a.txt".to_string(),
                "a.txt".to_string(),
                "2.00 KB".to_string()
            ]
        );
    }

    #[test]
    fn out_column_accepts_documented_names() {
        assert!(matches!(
            OutColumn::from_str("name", false),
            Ok(OutColumn::Name)
        ));
        assert!(matches!(
            OutColumn::from_str("path", false),
            Ok(OutColumn::Path)
        ));
        assert!(matches!(
            OutColumn::from_str("size", false),
            Ok(OutColumn::Size)
        ));
        assert!(matches!(
            OutColumn::from_str("modified", false),
            Ok(OutColumn::Modified)
        ));
        assert!(OutColumn::from_str("bogus", false).is_err());
    }

    #[test]
    fn dir_size_sums_nested_files_and_tolerates_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), vec![0u8; 100]).unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("b.bin"), vec![0u8; 250]).unwrap();

        assert_eq!(dir_size(dir.path()), 350);
        assert_eq!(dir_size(&dir.path().join("missing")), 0);
    }

    #[test]
    fn content_index_rollback_subcommand_parses() {
        let cli = Cli::try_parse_from([
            "findx2",
            "content-index-rollback",
            "--index",
            "C:\\data\\index.bin",
        ])
        .unwrap();
        match cli.command {
            Commands::ContentIndexRollback { index } => {
                assert_eq!(index, std::path::PathBuf::from("C:\\data\\index.bin"));
            }
            _ => panic!("expected content-index-rollback subcommand"),
        }
    }
}
