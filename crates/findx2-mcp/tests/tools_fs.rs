//! X4 文件系统工具测试：临时目录真实文件读写 + 后端桩 recent_files + 注册表清单。

use findx2_ipc::{SearchHitDto, UsagePageDto};
use findx2_mcp::audit::NullAudit;
use findx2_mcp::tool::{FindxBackend, Tool, ToolContext, ToolTier};
use findx2_mcp::tools_fs::{
    GetFileInfo, ListFiles, ListFolder, OpenItem, ReadFileText, RecentFiles, ShowInFolder,
};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

struct Stub {
    hits: Vec<SearchHitDto>,
}

impl FindxBackend for Stub {
    fn search(&self, _q: &str, limit: usize, offset: usize) -> Result<Vec<SearchHitDto>, String> {
        Ok(self.hits.iter().skip(offset).take(limit).cloned().collect())
    }
    fn status(&self) -> Result<Value, String> {
        Ok(json!({"ready": true}))
    }
    fn usage_capabilities(&self) -> Result<(u32, bool), String> {
        Ok((1, false))
    }
    fn usage_children(
        &self,
        _path: &str,
        _after: Option<u32>,
        _max_bytes: usize,
    ) -> Result<UsagePageDto, String> {
        Err("unused".into())
    }
}

fn run(tool: &dyn Tool, backend: &dyn FindxBackend, args: Value) -> Result<Value, String> {
    let mut notifier = findx2_notify::Dispatcher::new(findx2_notify::DispatcherConfig {
        capacity: 4,
        spool_dir: None,
    });
    let audit = NullAudit;
    let mut ctx = ToolContext {
        backend,
        notifier: &mut notifier,
        audit: &audit,
    };
    tool.call(&mut ctx, &args).map_err(|e| e.message)
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("findx-mcp-fs-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture() -> PathBuf {
    let root = unique_dir("fx");
    fs::write(root.join("a.txt"), "hello 世界").unwrap();
    fs::write(root.join("b.log"), "log line").unwrap();
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub").join("c.txt"), "nested text").unwrap();
    // UTF-16LE with BOM：FF FE + "hi"
    fs::write(root.join("u16.txt"), [0xFF, 0xFE, b'h', 0x00, b'i', 0x00]).unwrap();
    root
}

fn hit(idx: u32, name: &str, path: &str, mtime: u64, is_dir: bool) -> SearchHitDto {
    SearchHitDto {
        entry_idx: idx,
        name: name.into(),
        path: path.into(),
        size: 10,
        mtime,
        is_directory: is_dir,
        name_highlight: Vec::new(),
        snippet: String::new(),
        pinyin_hit: false,
        has_macros: false,
        encrypted: false,
        partial: false,
        snippet_window: 0,
        snippet_total: 0,
        archive_matches: 0,
        archive_entries: Vec::new(),
    }
}

#[test]
fn read_file_text_full_chunked_and_utf16() {
    let root = fixture();
    let backend = Stub { hits: vec![] };
    let p = root.join("a.txt");
    let out = run(
        &ReadFileText,
        &backend,
        json!({"path": p.to_string_lossy()}),
    )
    .unwrap();
    assert_eq!(out["content"], "hello 世界");
    assert_eq!(out["encoding"], "utf-8");
    assert_eq!(out["truncated"], false);
    assert_eq!(out["size"], "hello 世界".len());

    let part = run(
        &ReadFileText,
        &backend,
        json!({"path": p.to_string_lossy(), "start_byte": 0, "max_bytes": 5}),
    )
    .unwrap();
    assert_eq!(part["content"], "hello");
    assert_eq!(part["truncated"], true);
    assert_eq!(part["remaining_bytes"], "hello 世界".len() - 5);
    let next = run(
        &ReadFileText,
        &backend,
        json!({"path": p.to_string_lossy(), "start_byte": 5, "max_bytes": 100}),
    )
    .unwrap();
    assert_eq!(next["content"], " 世界");
    assert_eq!(next["truncated"], false);

    let u16p = root.join("u16.txt");
    let out = run(&ReadFileText, &backend, json!({"path": u16p.to_string_lossy()})).unwrap();
    assert_eq!(out["encoding"], "utf-16le");
    assert_eq!(out["content"], "hi");

    // 目录应报错并提示用 list_folder。
    let err = run(&ReadFileText, &backend, json!({"path": root.to_string_lossy()})).unwrap_err();
    assert!(err.contains("目录"), "{err}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn list_folder_sorted_paginated_and_list_files_recursive() {
    let root = fixture();
    let backend = Stub { hits: vec![] };
    let out = run(&ListFolder, &backend, json!({"path": root.to_string_lossy()})).unwrap();
    assert_eq!(out["total"], 4, "a.txt b.log u16.txt sub");
    let entries = out["entries"].as_array().unwrap();
    assert_eq!(entries[0]["name"], "sub");
    assert_eq!(entries[0]["is_dir"], true);
    assert_eq!(entries[0]["size"], Value::Null);
    assert_eq!(entries[1]["name"], "a.txt");
    assert_eq!(entries[1]["is_dir"], false);
    assert_eq!(entries[1]["size"], "hello 世界".len());

    let page = run(
        &ListFolder,
        &backend,
        json!({"path": root.to_string_lossy(), "limit": 2, "offset": 1}),
    )
    .unwrap();
    assert_eq!(page["count"], 2);
    assert_eq!(page["has_more"], true);
    assert_eq!(page["entries"][0]["name"], "a.txt");

    // 非递归：只有根下 3 个文件。
    let flat = run(&ListFiles, &backend, json!({"path": root.to_string_lossy()})).unwrap();
    assert_eq!(flat["total"], 3);
    assert_eq!(flat["scanned"], 4);
    // 递归：4 个文件，含 sub/c.txt。
    let rec = run(
        &ListFiles,
        &backend,
        json!({"path": root.to_string_lossy(), "recursive": true, "max_depth": 2}),
    )
    .unwrap();
    assert_eq!(rec["total"], 4);
    let names: Vec<&str> = rec["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"c.txt"), "{names:?}");
    // 扩展名过滤 + 子串过滤。
    let txt = run(
        &ListFiles,
        &backend,
        json!({"path": root.to_string_lossy(), "recursive": true, "ext": ".txt"}),
    )
    .unwrap();
    assert_eq!(txt["total"], 3);
    let pat = run(
        &ListFiles,
        &backend,
        json!({"path": root.to_string_lossy(), "recursive": true, "pattern": "C.TXT"}),
    )
    .unwrap();
    assert_eq!(pat["total"], 1);
    assert_eq!(pat["files"][0]["name"], "c.txt");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn get_file_info_and_missing_path_errors() {
    let root = fixture();
    let backend = Stub { hits: vec![] };
    let file = root.join("a.txt");
    let out = run(&GetFileInfo, &backend, json!({"path": file.to_string_lossy()})).unwrap();
    assert_eq!(out["exists"], true);
    assert_eq!(out["is_file"], true);
    assert_eq!(out["is_dir"], false);
    assert_eq!(out["extension"], "txt");
    assert_eq!(out["size"], "hello 世界".len());
    assert!(out["modified"].as_u64().unwrap() > 0);
    let dir = run(&GetFileInfo, &backend, json!({"path": root.to_string_lossy()})).unwrap();
    assert_eq!(dir["is_dir"], true);

    let missing = root.join("nope.txt");
    assert!(run(&GetFileInfo, &backend, json!({"path": missing.to_string_lossy()})).is_err());
    assert!(run(&ReadFileText, &backend, json!({"path": missing.to_string_lossy()})).is_err());
    assert!(run(&ListFolder, &backend, json!({"path": missing.to_string_lossy()})).is_err());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn recent_files_filters_days_folder_and_skips_dirs() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let backend = Stub {
        hits: vec![
            hit(1, "new.txt", r"D:\Docs\new.txt", now - 60, false),
            hit(2, "old.txt", r"D:\Docs\old.txt", now - 40 * 86_400, false),
            hit(3, "other.txt", r"D:\Other\other.txt", now - 60, false),
            hit(4, "dir", r"D:\Docs\dir", now - 60, true),
        ],
    };
    let out = run(&RecentFiles, &backend, json!({"days": 7, "limit": 10})).unwrap();
    assert_eq!(out["count"], 2, "目录与超期文件应过滤");
    assert_eq!(out["files"][0]["name"], "new.txt");
    let filtered = run(
        &RecentFiles,
        &backend,
        json!({"days": 7, "folder": r"D:\Docs"}),
    )
    .unwrap();
    assert_eq!(filtered["count"], 1);
    assert_eq!(filtered["files"][0]["path"], r"D:\Docs\new.txt");
    assert_eq!(filtered["files"][0]["entry_idx"], 1);
    let none = run(&RecentFiles, &backend, json!({"days": 1, "folder": "Z:\\"})).unwrap();
    assert_eq!(none["count"], 0);
}

#[test]
fn registry_exposes_x4_tools_and_open_rejects_missing_paths() {
    let reg = findx2_mcp::default_registry();
    for name in [
        "read_file_text",
        "list_folder",
        "list_files",
        "get_file_info",
        "recent_files",
        "open_item",
        "show_in_folder",
    ] {
        assert!(reg.get(name).is_some(), "缺少工具 {name}");
    }
    assert_eq!(reg.get("read_file_text").unwrap().tier(), ToolTier::Read);
    assert_eq!(reg.get("open_item").unwrap().tier(), ToolTier::Plan);
    assert_eq!(reg.get("show_in_folder").unwrap().tier(), ToolTier::Plan);

    // 不存在路径直接拒绝，不会启动壳层程序。
    let backend = Stub { hits: vec![] };
    let missing = "Z:\\definitely-not-exist-findx\\x.txt";
    assert!(run(&OpenItem, &backend, json!({"path": missing})).is_err());
    assert!(run(&ShowInFolder, &backend, json!({"path": missing})).is_err());
}