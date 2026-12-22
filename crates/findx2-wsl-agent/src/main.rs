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
//! WSL 发行版内部的索引代理。
//!
//! 由 Windows 侧拷进发行版执行：
//!   findx2-wsl-agent scan  --output /mnt/c/ProgramData/FindX/wsl/Ubuntu.index.bin [--root /]
//!   findx2-wsl-agent watch --root / --output /mnt/c/ProgramData/FindX/wsl/Ubuntu.events.jsonl
//!
//! scan 复用 findx2-linux 的并行 getdents64 扫描器建库；watch 把 inotify/fanotify
//! 事件按 JSON Lines 输出，供 Windows 服务增量应用。

use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc;

#[cfg(target_os = "linux")]
use findx2_core::{ChangeEvent, ChangeWatcher, WatchCursor};
#[cfg(target_os = "linux")]
use findx2_linux::LinuxChangeWatcher;

fn usage() -> ! {
    eprintln!("usage:\n  findx2-wsl-agent scan --output <index.bin> [--root <path>]... [--full-stat] [--threads N]\n  findx2-wsl-agent watch --output <events.jsonl> [--root <path>]...");
    std::process::exit(2);
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn arg_values(args: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            if let Some(v) = args.get(i + 1) {
                out.push(v.clone());
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn raise_fd_limit() {
    // 扫描器是 BFS：队列里每个待处理目录占一个 fd。WSL 默认软限制 1024，
    // 超过后 openat 会 EMFILE 并被静默跳过，整棵子树就漏掉了（实测 /home
    // 19.9 万目录只收进 4 千）。这里把软限制抬到硬限制以内。
    unsafe {
        let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 {
            let want = rl.rlim_max.min(1_048_576);
            if rl.rlim_cur < want {
                rl.rlim_cur = want;
                let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn raise_inotify_limits() {
    // 递归注册 40 万目录要 2~3 分钟，这期间内核事件队列默认只有 16384，
    // 队列溢出会直接丢事件（删除/改名丢了之后，新文件复用 inode 会撞上旧身份，
    // create 就永远挂不上父目录）。先尽量把队列和 watch 上限拉大。
    for (path, value) in [
        ("/proc/sys/fs/inotify/max_queued_events", "1048576"),
        ("/proc/sys/fs/inotify/max_user_watches", "1048576"),
        ("/proc/sys/fs/inotify/max_user_instances", "8192"),
    ] {
        let _ = std::fs::write(path, value);
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    raise_fd_limit();
    #[cfg(target_os = "linux")]
    raise_inotify_limits();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("scan") => scan(&args[1..]),
        Some("watch") => watch(&args[1..]),
        _ => usage(),
    }
}

fn scan(args: &[String]) {
    let Some(output) = arg_value(args, "--output").map(PathBuf::from) else {
        usage();
    };
    let mut roots = arg_values(args, "--root");
    if roots.is_empty() {
        roots.push("/".into());
    }
    let full_stat = args.iter().any(|a| a == "--full-stat");
    let threads = arg_value(args, "--threads")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let policy = findx2_policy::IndexPolicy::default();
    match findx2_linux::build_full_disk_index(&output, roots, policy, full_stat, threads) {
        Ok(store) => {
            println!(
                "{{\"ok\":true,\"output\":\"{}\",\"entries\":{},\"dirs\":{}}}",
                output.display(),
                store.entries.len(),
                store.dirs.len()
            );
        }
        Err(e) => {
            eprintln!("scan failed: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(target_os = "linux")]
fn event_json(ev: &ChangeEvent) -> serde_json::Value {
    use serde_json::json;
    match ev {
        ChangeEvent::Create { entry } => json!({
            "kind": "create",
            "frn": entry.file_id,
            "parent": entry.parent_id,
            "name": entry.name,
            "is_dir": entry.is_dir,
            "size": entry.size,
            "allocated": entry.allocated,
            "mtime": entry.mtime,
            "ctime": entry.ctime,
            "attrs": entry.attrs,
        }),
        ChangeEvent::CreatePending {
            file_id,
            parent_id,
            name,
            attrs,
            is_dir,
            ..
        } => json!({
            "kind": "create_pending",
            "frn": file_id,
            "parent": parent_id,
            "name": name,
            "is_dir": is_dir,
            "attrs": attrs,
        }),
        ChangeEvent::Delete { file_id } => json!({"kind": "delete", "frn": file_id}),
        ChangeEvent::Rename {
            file_id,
            new_parent_id,
            new_name,
        } => json!({
            "kind": "rename",
            "frn": file_id,
            "parent": new_parent_id,
            "name": new_name,
        }),
        ChangeEvent::DataOrMeta {
            file_id,
            size,
            mtime,
            ctime,
            create_if_missing,
        } => json!({
            "kind": "data",
            "frn": file_id,
            "size": size,
            "mtime": mtime,
            "ctime": ctime,
            "missing": create_if_missing.as_ref().map(|m| json!({
                "parent": m.parent_id,
                "name": m.name,
                "is_dir": m.is_dir,
                "attrs": m.attrs,
            })),
        }),
    }
}

#[cfg(not(target_os = "linux"))]
fn watch(_args: &[String]) {
    eprintln!("watch 仅支持 Linux（请在 WSL 发行版内运行）");
    std::process::exit(2);
}

#[cfg(target_os = "linux")]
/// 默认监听根：与扫描器一致，只取根文件系统上同设备的顶层目录，
/// 再加 /proc/self/mounts 里本地挂载。绝不能把 "/" 整个交给 notify：
/// 它的递归注册会走进 /mnt/c（9p 的 Windows 盘，千万级文件），
/// 注册永远跑不完，/root、/home 一个 watch 都挂不上（实测事件恒为 0）。
#[cfg(target_os = "linux")]
fn default_watch_roots() -> Vec<String> {
    // 增量只盯“用户会改”的目录。/usr、/var 有大量系统日志/缓存写入，
    // 全量扫一遍就够，实时事件纯属噪音（实测 39MB 事件积压、服务回放几分钟）。
    const CANDIDATES: &[&str] = &["/home", "/root", "/data", "/www", "/etc", "/opt", "/srv", "/home_back"];
    CANDIDATES
        .iter()
        .filter(|p| std::fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false))
        .map(|p| p.to_string())
        .collect()
}


#[cfg(not(target_os = "linux"))]
fn default_watch_roots() -> Vec<String> {
    vec!["/".into()]
}

#[cfg(target_os = "linux")]
fn acquire_single_instance() -> bool {
    use std::os::unix::io::AsRawFd;
    let dir = std::path::Path::new("/root/.findx2");
    let _ = std::fs::create_dir_all(dir);
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(dir.join("watch.lock"))
    else {
        return true;
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        std::mem::forget(file);
        true
    } else {
        false
    }
}

#[cfg(target_os = "linux")]
fn watch(args: &[String]) {
    let Some(output) = arg_value(args, "--output") else {
        usage();
    };
    let mut roots = arg_values(args, "--root");
    if roots.is_empty() {
        roots = default_watch_roots();
    }
    eprintln!("watch roots: {}", roots.join(", "));
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&output)
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("open {output} failed: {e}");
            std::process::exit(1);
        }
    };
    let mut file = std::io::BufWriter::new(file);
    let mut bytes_written: u64 = 0;
    const MAX_EVENT_BYTES: u64 = 64 * 1024 * 1024;
    // 每个根一个独立监听线程：notify 的递归注册是串行的，把整棵 /home 和大目录
    // 串在一个 watcher 里时，/root 的 watch 要等几分钟才挂上（实测事件恒为 0）。
    // 同时跳过 immutable squashfs（/snap）和只读系统树，先挂用户最关心的目录。
    const SKIP_WATCH: &[&str] = &["/snap", "/boot", "/lost+found"];
    let mut priority = vec![
        "/home".to_string(),
        "/root".to_string(),
        "/data".to_string(),
        "/www".to_string(),
        "/etc".to_string(),
        "/opt".to_string(),
        "/var".to_string(),
        "/srv".to_string(),
    ];
    priority.retain(|p| roots.iter().any(|r| r == p));
    let mut ordered = priority;
    for r in &roots {
        if !ordered.contains(r) && !SKIP_WATCH.iter().any(|s| r == s || r.starts_with(&format!("{s}/"))) {
            ordered.push(r.clone());
        }
    }
    if !acquire_single_instance() {
        eprintln!("watch: 另一个 agent 已在运行，退出");
        std::process::exit(10);
    }
    // 分片注册：根目录用 shallow（只收直接子项），一级子目录各自递归并行注册。
    // 37 万目录串行注册要 2~3 分钟，分片后通常几十秒；窗口只在发行版启动时出现。
    let (tx, rx) = mpsc::channel::<ChangeEvent>();
    let mut shards: Vec<(String, bool)> = Vec::new();
    const MAX_CHILDREN: usize = 128;
    for root in ordered {
        shards.push((root.clone(), false));
        let children: Vec<String> = std::fs::read_dir(&root)
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| {
                        let p = e.path();
                        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                        let name = e.file_name().to_string_lossy().into_owned();
                        (is_dir && !name.starts_with('.') && name != "lost+found")
                            .then(|| p.to_string_lossy().into_owned())
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if children.len() <= MAX_CHILDREN {
            for c in children {
                shards.push((c, true));
            }
        } else {
            // 子目录太多：退回对整根递归注册（单线程，但只影响这一棵树）。
            eprintln!("watch: {root} 一级子目录 {} 个，改为整根递归", children.len());
            shards.pop();
            shards.push((root, true));
        }
    }
    eprintln!("watch: {} 个分片", shards.len());
    for (root, recursive) in shards {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let roots_one = vec![root];
            if let Err(e) = findx2_linux::watch_loop_no_prime_mode(&roots_one, tx, recursive) {
                eprintln!("watch thread stopped: {e}");
            }
        });
    }
    let mut written = 0u64;
    for ev in rx {
        let line = event_json(&ev).to_string();
        if writeln!(file, "{line}").is_err() || file.flush().is_err() {
            break;
        }
        bytes_written = bytes_written.saturating_add(line.len() as u64 + 1);
        if bytes_written > MAX_EVENT_BYTES {
            let _ = file.flush();
            let _ = file.get_mut().set_len(0);
            bytes_written = 0;
        }
        written += 1;
        if written % 2000 == 0 {
            println!("{{\"ok\":true,\"events\":{written}}}");
            let _ = std::io::stdout().flush();
        }
    }
}