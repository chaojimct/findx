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
//! findx2 常驻服务：Windows 命名管道 / Unix socket；默认前台运行。

mod archive_index;
mod archive_page;
mod caller_access;
mod cli;
mod content_index;
mod everything_status;
mod idle_trim;
mod ipc_dispatch;
mod launch_hist;
mod load_state;
mod log_file;
mod notice;
mod ocr_component;
mod startup_compact;
mod rebuild_health;
mod shutdown;
mod runtime_lifecycle;
mod stat_queue;
mod usage_fixture;
mod usage_lifecycle;
mod watch_health;
#[cfg(windows)]
mod wsl_import;
#[cfg(windows)]
mod wsl_events;

mod backfill;
mod metadata_pipeline;
#[cfg(windows)]
mod everything_ipc;
#[cfg(windows)]
mod pipe_server;
mod policy_watch;
#[cfg(windows)]
mod run;
#[cfg(windows)]
mod session_spawn;
#[cfg(windows)]
mod win_service;

#[cfg(unix)]
mod run_unix;
#[cfg(unix)]
mod unix_server;

use clap::Parser;

/// 与 GUI 超时提示一致：进程启动失败或 run_foreground 返回 Err 时写入，便于无控制台时排查。
pub(crate) const SERVICE_LAST_ERROR_FILENAME: &str = "findx2-service-last-error.txt";

pub(crate) fn parse_failure_is_probe(kind: clap::error::ErrorKind) -> bool {
    matches!(
        kind,
        clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
    )
}

// Isolated foreground fixtures must not write the formal service diagnostic file,
// including parse/startup failures before RunFlags exist.
fn startup_error_path() -> std::path::PathBuf {
    let args: Vec<String> = std::env::args().collect();
    let isolated_pipe=args.windows(2).any(|w|w[0]=="--pipe" && !w[1].eq_ignore_ascii_case("findx2") && !w[1].eq_ignore_ascii_case(r"\\.\pipe\findx2"));
    if isolated_pipe || args.iter().any(|a| a == "--no-watch" || a == "--fixture-root") {
        if let Some(i) = args.iter().position(|a| a == "--index" || a == "-i") {
            if let Some(index) = args.get(i + 1) { return std::path::PathBuf::from(index).with_extension("last-error.txt"); }
        }
        return std::env::temp_dir().join(format!("findx2-fixture-{}-last-error.txt", std::process::id()));
    }
    std::env::temp_dir().join(SERVICE_LAST_ERROR_FILENAME)
}

fn main() {
    if let Err(e) = try_main() {
        let path = startup_error_path();
        let text = format!("{e:#}\n");
        let _ = std::fs::write(&path, &text);
        eprintln!(
            "findx2-service 启动失败: {e:#}\n（详情已写入 {}）",
            path.display()
        );
        std::process::exit(1);
    }
}

struct LocalTimer;
impl tracing_subscriber::fmt::time::FormatTime for LocalTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", chrono::Local::now().format("%H:%M:%S%.3f"))
    }
}

fn env_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::from_default_env()
        .add_directive(tracing::Level::INFO.into())
}

/// 服务模式日志路径：`FINDX_LOG_FILE` 优先（非空才生效），否则 Windows 服务写
/// `<ProgramData>\FindX\service.log`；前台/开发模式返回 None（继续写 stderr）。
#[cfg(windows)]
fn service_log_path(service_mode: bool) -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("FINDX_LOG_FILE") {
        if !p.is_empty() {
            return Some(std::path::PathBuf::from(p));
        }
    }
    if !service_mode {
        return None;
    }
    let base = std::env::var_os("ProgramData")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\ProgramData"));
    Some(base.join("FindX").join("service.log"))
}

/// tracing 输出目标初始化。Windows 服务的 stdout/stderr 没有接收方（此前 tracing 的
/// info/warn 全部蒸发，只剩 `svc_log` 手写的关键节点）；服务模式改写到滚动文件
/// `service.log`（单文件 16MB，超出轮转 1 份到 `service.log.1`），其余模式保持 stderr。
fn init_tracing(service_mode: bool) {
    #[cfg(windows)]
    if let Some(path) = service_log_path(service_mode) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        tracing_subscriber::fmt()
            .with_env_filter(env_filter())
            .with_timer(LocalTimer)
            .with_target(false)
            .with_ansi(false)
            .with_writer(FileLogWriter { path })
            .init();
        return;
    }
    let _ = service_mode;
    tracing_subscriber::fmt()
        .with_env_filter(env_filter())
        .with_timer(LocalTimer)
        .with_target(false)
        .init();
}

#[cfg(windows)]
const LOG_ROTATE_BYTES: u64 = 16 * 1024 * 1024;

/// 每条事件 open-append-write-close：日志低频（info/warn 级），换来进程被强杀时
/// 已写的行也一定在盘上；多线程写入用一把全局锁串行化（含轮转判断）。
#[cfg(windows)]
static LOG_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(windows)]
struct FileLogWriter {
    path: std::path::PathBuf,
}

#[cfg(windows)]
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for FileLogWriter {
    type Writer = FileLogSink;
    fn make_writer(&'a self) -> Self::Writer {
        FileLogSink {
            path: self.path.clone(),
        }
    }
}

#[cfg(windows)]
struct FileLogSink {
    path: std::path::PathBuf,
}

#[cfg(windows)]
impl std::io::Write for FileLogSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use std::io::Write as _;
        let _guard = LOG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(md) = std::fs::metadata(&self.path) {
            if md.len() >= LOG_ROTATE_BYTES {
                let mut rotated = self.path.clone().into_os_string();
                rotated.push(".1");
                let _ = std::fs::rename(&self.path, std::path::PathBuf::from(rotated));
            }
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        f.write_all(buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn try_main() -> anyhow::Result<()> {
    let cli = match cli::Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            if parse_failure_is_probe(e.kind()) {
                // --version / --help 在参数解析阶段退出，不是启动失败。
                // 写入正式诊断文件会把版本号伪装成上次运行错误。
                e.exit();
            }
            let path = startup_error_path();
            let text = format!("{e}");
            let _ = std::fs::write(&path, &text);
            e.exit();
        }
    };

    init_tracing(cli.service);

    // 离线迁移内容文本格式（v1 整篇 zstd → v2 分块 + 块级布隆）后退出。
    // 服务必须在停止状态：段文件被 mmap 持有，运行中无法替换。
    if let Some(dir) = &cli.migrate_content_text {
        let t0 = std::time::Instant::now();
        let (upgraded, skipped) = findx2_content::light_store::migrate_text_format(dir)?;
        println!(
            "内容文本区格式迁移完成：升级 {upgraded} 段，已是 v2 跳过 {skipped} 段，耗时 {:.1}s（{}）",
            t0.elapsed().as_secs_f64(),
            dir.display()
        );
        return Ok(());
    }

    #[cfg(windows)]
    {
        if matches!(cli.cmd, Some(cli::ServiceCmd::Install)) {
            return win_service::install(
                cli.index.clone(),
                cli.volume.clone(),
                cli.pipe.clone(),
                cli.save_interval_secs,
                cli.fold_size_mb,
                cli.fold_interval_min,
                cli.fold_dirty_entries,
                cli.full_stat,
                cli.max_scan_threads,
                cli.no_everything_ipc,
                cli.no_backfill,
                cli.exclude_dir.clone(),
            );
        }
        if matches!(cli.cmd, Some(cli::ServiceCmd::Uninstall)) {
            return win_service::uninstall();
        }

        if cli.everything_host {
            return everything_ipc::run_everything_host_via_pipe(cli.pipe);
        }

        if cli.service {
            return win_service::dispatch();
        }

        if let Some(root) = &cli.fixture_root {
            if cli.service || !cli.no_watch || !cli.no_backfill || !cli.no_everything_ipc {
                anyhow::bail!(
                    "fixture requires foreground --no-watch --no-backfill --no-everything-ipc"
                );
            }
            usage_fixture::create_index(root, &cli.index)?;
        }
        // Strict fixtures must not clear the formal service's shared diagnostic file.
        if !cli.no_watch {
            let _ = std::fs::remove_file(startup_error_path());
        }

        return run::run_foreground(
            cli.index,
            cli.volume,
            cli.pipe,
            cli.save_interval_secs,
            cli.full_stat,
            cli.max_scan_threads,
            run::RunFlags {
                no_everything_ipc: cli.no_everything_ipc,
                no_backfill: cli.no_backfill,
                no_watch: cli.no_watch,
                usage_memory_mib: cli.usage_memory_mib,
                usage_idle_minutes: cli.usage_idle_minutes,
                shutdown_file: cli.shutdown_file.clone(),
                fixture_events: cli.fixture_events.clone(),
                extra_excluded_dirs: cli.exclude_dir,
                fold_policy: run::FoldPolicy::from_cli(
                    cli.fold_size_mb,
                    cli.fold_interval_min,
                    cli.fold_dirty_entries,
                ),
            },
            // 控制台模式：无 Ctrl+C 优雅停（journal 重放兜底），传永不置位标志对齐签名。
            run::never_stop_flag(),
        );
    }

    #[cfg(unix)]
    {
        if cli.cmd.is_some() {
            anyhow::bail!("install/uninstall 仅支持 Windows 服务");
        }
        // Strict fixtures must not clear the formal service's shared diagnostic file.
        if !cli.no_watch {
            let _ = std::fs::remove_file(startup_error_path());
        }
        return run_unix::run_foreground(
            cli.index,
            run_unix::normalize_unix_volume(&cli.volume),
            cli.pipe,
            cli.save_interval_secs,
            cli.exclude_dir,
            cli.full_stat,
            cli.no_backfill,
            cli.max_scan_threads,
        );
    }

    #[cfg(not(any(windows, unix)))]
    {
        let _ = cli;
        anyhow::bail!("findx2-service 不支持当前平台");
    }
}

#[cfg(all(test, windows))]
mod file_log_tests {
    use super::*;

    /// 服务模式的 tracing 文件 writer：事件应逐行 append 进文件（无 ANSI 转义），
    /// 且轮转后继续写到新文件。
    #[test]
    fn file_log_writer_appends_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service.log");
        let make = || {
            tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
                .with_ansi(false)
                .with_writer(FileLogWriter { path: path.clone() })
                .finish()
        };
        tracing::subscriber::with_default(make(), || {
            tracing::info!("file log probe ok");
        });
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("file log probe ok"), "got: {text}");
        assert!(!text.contains('\u{1b}'), "日志文件不应带 ANSI 转义: {text:?}");

        // 超过 16MB 后轮转到 service.log.1，新事件重新写 service.log。
        std::fs::write(&path, vec![b'x'; LOG_ROTATE_BYTES as usize + 1]).unwrap();
        tracing::subscriber::with_default(make(), || {
            tracing::info!("after rotate probe");
        });
        let rotated = dir.path().join("service.log.1");
        assert!(rotated.exists(), "超出上限应轮转到 .1");
        let fresh = std::fs::read_to_string(&path).unwrap();
        assert!(fresh.contains("after rotate probe"), "got: {fresh}");
    }
}
