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
/// 默认监听根：与扫描器一致，只取根文件系统上同设备的顶层目录，
/// 再加 /proc/self/mounts 里本地挂载。绝不能把 "/" 整个交给 notify：
/// 它的递归注册会走进 /mnt/c（9p 的 Windows 盘，千万级文件），
/// 注册永远跑不完，/root、/home 一个 watch 都挂不上（实测事件恒为 0）。
#[cfg(target_os = "linux")]
fn default_watch_roots() -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    let root_dev = std::fs::metadata("/").map(|m| m.dev()).unwrap_or(0);
    if let Ok(rd) = std::fs::read_dir("/") {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if matches!(name.as_str(), "mnt" | "proc" | "sys" | "dev" | "run" | "tmp" | "boot") {
                continue;
            }
            let path = ent.path();
            if std::fs::symlink_metadata(&path).map(|m| m.is_dir()).unwrap_or(false)
                && std::fs::metadata(&path).map(|m| m.dev() == root_dev).unwrap_or(false)
            {
                out.push(path.to_string_lossy().into_owned());
            }
        }
    }
    // 单独挂载的本地文件系统（例如把 /data 放在另一块盘）。
    if let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") {
        for line in mounts.lines() {
            let mut it = line.split_whitespace();
            let _spec = it.next();
            let Some(dir) = it.next() else { continue };
            let Some(fstype) = it.next() else { continue };
            if matches!(
                fstype,
                "proc" | "sysfs" | "devtmpfs" | "devpts" | "tmpfs" | "cgroup" | "cgroup2"
                    | "overlay" | "squashfs" | "9p" | "drvfs" | "nfs" | "nfs4" | "fuse.portal"
                    | "rpc_pipefs" | "debugfs" | "tracefs" | "securityfs" | "pstore" | "bpf"
                    | "configfs" | "nsfs" | "autofs"
            ) {
                continue;
            }
            if dir == "/" || dir.starts_with("/mnt") || dir.starts_with("/proc") || dir.starts_with("/sys")
                || dir.starts_with("/dev") || dir.starts_with("/run")
            {
                continue;
            }
            if std::fs::metadata(dir).map(|m| m.is_dir()).unwrap_or(false) {
                out.push(dir.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(not(target_os = "linux"))]
fn default_watch_roots() -> Vec<String> {
    vec!["/".into()]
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
    let (tx, rx) = mpsc::channel::<ChangeEvent>();
    for root in ordered {
        let tx = tx.clone();
        std::thread::spawn(move || {
            eprintln!("watch: registering {root}");
            let roots_one = vec![root];
            if let Err(e) = findx2_linux::watch_loop_no_prime(&roots_one, tx) {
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
        written += 1;
        if written % 2000 == 0 {
            println!("{{\"ok\":true,\"events\":{written}}}");
            let _ = std::io::stdout().flush();
        }
    }
}