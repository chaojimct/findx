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

fn main() {
    #[cfg(target_os = "linux")]
    raise_fd_limit();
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
fn watch(args: &[String]) {
    let Some(output) = arg_value(args, "--output") else {
        usage();
    };
    let mut roots = arg_values(args, "--root");
    if roots.is_empty() {
        roots.push("/".into());
    }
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
    let (tx, rx) = mpsc::channel::<ChangeEvent>();
    let watcher_roots = roots.clone();
    std::thread::spawn(move || {
        let watcher = LinuxChangeWatcher::new(watcher_roots, WatchCursor::default());
        if let Err(e) = watcher.watch(tx) {
            eprintln!("watch stopped: {e}");
        }
    });
    let mut written = 0u64;
    for ev in rx {
        let line = event_json(&ev).to_string();
        if writeln!(file, "{line}").is_err() || file.flush().is_err() {
            break;
        }
        written += 1;
        if written % 2000 == 0 {
            println!("{{\"ok\":true,\"events\":{written}}}");
            let _ = std::io::stdout().flush();
        }
    }
}