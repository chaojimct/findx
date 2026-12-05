//! 工具层行为测试：用可控后端桩验证「AI 调用 → 结果映射」。
//!
//! ## 为什么不用真实管道
//!
//! 试过起假管道服务端，结果 `ConnectNamedPipe` 在客户端未连接时会阻塞，
//! 测试挂死。管道测试要么需要超时包装，要么需要独立进程，成本高收益低。
//!
//! 真正容易错的地方是**字段映射与语义**（`has_more`、口径说明、错误分类），
//! 这些用桩后端能完整覆盖，且毫秒级、零外部依赖。
//!
//! IPC 序列化形状由 `findx2-ipc` 自己的测试保证（那是协议契约的唯一真相）。

use findx2_mcp::audit::NullAudit;
use findx2_mcp::tool::{FindxBackend, Tool, ToolContext};
use findx2_mcp::tools_read::{GetIndexStatus, SearchFiles, UsageTop};
use findx2_ipc::{SearchHitDto, UsageItemDto, UsagePageDto};
use serde_json::{json, Value};

/// 可配置的测试后端。
struct Stub {
    hits: Vec<SearchHitDto>,
    allocated: bool,
    page: Option<UsagePageDto>,
    fail: bool,
}

impl Default for Stub {
    fn default() -> Self {
        Self {
            hits: Vec::new(),
            allocated: false,
            page: None,
            fail: false,
        }
    }
}

impl FindxBackend for Stub {
    fn search(
        &self,
        _q: &str,
        _limit: usize,
        _offset: usize,
    ) -> Result<Vec<SearchHitDto>, String> {
        if self.fail {
            return Err("服务未运行".into());
        }
        Ok(self.hits.clone())
    }
    fn status(&self) -> Result<Value, String> {
        if self.fail {
            return Err("服务未运行".into());
        }
        Ok(json!({"ready": true, "entries": 123}))
    }
    fn usage_capabilities(&self) -> Result<(u32, bool), String> {
        if self.fail {
            return Err("服务未运行".into());
        }
        Ok((1, self.allocated))
    }
    fn usage_children(
        &self,
        _path: &str,
        _after: Option<u32>,
        _max_bytes: usize,
    ) -> Result<UsagePageDto, String> {
        if self.fail {
            return Err("服务未运行".into());
        }
        self.page
            .clone()
            .ok_or_else(|| "no page configured".to_string())
    }
}

fn hit(idx: u32, name: &str, path: &str, size: u64) -> SearchHitDto {
    SearchHitDto {
        entry_idx: idx,
        name: name.into(),
        path: path.into(),
        size,
        mtime: 1_735_689_600,
        is_directory: false,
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

fn item(name: &str, logical: u64) -> UsageItemDto {
    UsageItemDto {
        id: 0,
        name: name.into(),
        directory: true,
        logical,
        files: 1,
        directories: 1,
        unknown: 0,
        allocated: None,
    }
}

fn item_alloc(name: &str, logical: u64, allocated: u64) -> UsageItemDto {
    UsageItemDto {
        allocated: Some(allocated),
        ..item(name, logical)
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

#[test]
fn search_maps_hits_to_ai_friendly_shape() {
    let backend = Stub {
        hits: vec![
            hit(42, "合同2026.pdf", r"C:\Docs\合同2026.pdf", 20480),
            hit(43, "草稿.docx", r"C:\Docs\草稿.docx", 1024),
        ],
        ..Default::default()
    };
    let out = run(&SearchFiles, &backend, json!({"query":"合同","limit":10})).expect("ok");
    assert_eq!(out["count"], 2);
    assert_eq!(out["results"][0]["name"], "合同2026.pdf");
    assert_eq!(out["results"][0]["path"], r"C:\Docs\合同2026.pdf");
    assert_eq!(out["results"][0]["size"], 20480);
    assert_eq!(out["results"][0]["entry_idx"], 42);
    // 2 < 10 → 没有更多。
    assert_eq!(out["has_more"], false);
}

#[test]
fn has_more_is_true_when_page_is_full() {
    // 这条语义很重要：AI 靠它决定要不要翻页。
    // 若返回条数正好等于 limit，就应告诉 AI「可能还有」。
    let backend = Stub {
        hits: (0..5).map(|i| hit(i, &format!("f{i}.txt"), "C:\\f", 1)).collect(),
        ..Default::default()
    };
    let out = run(&SearchFiles, &backend, json!({"query":"f","limit":5})).expect("ok");
    assert_eq!(out["has_more"], true);
}

#[test]
fn usage_top_sorts_by_logical_size_desc_and_truncates() {
    let backend = Stub {
        page: Some(UsagePageDto {
            epoch: 1,
            generation: 2,
            root: item("C:\\", 1000),
            children: vec![
                item("small", 10),
                item("huge", 900),
                item("mid", 100),
            ],
            next: None,
            resident_bytes: 0,
            state: "ok".into(),
            watch_error: None,
            metadata_error: None,
        }),
        ..Default::default()
    };
    let out = run(&UsageTop, &backend, json!({"path":"C:\\","top":2})).expect("ok");
    let items = out["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["name"], "huge", "应按大小降序");
    assert_eq!(items[1]["name"], "mid");
    assert_eq!(out["total_logical_bytes"], 1000);
}

#[test]
fn usage_top_warns_about_logical_basis_when_allocated_unsupported() {
    // 关键：AI 会拿这些数字做清理建议。若不说明「逻辑大小会高估」，
    // 它会向用户承诺一个删不出来的空间量。
    let backend = Stub {
        allocated: false,
        page: Some(UsagePageDto {
            epoch: 1,
            generation: 2,
            root: item("C:\\", 100),
            children: vec![item("a", 100)],
            next: None,
            resident_bytes: 0,
            state: "ok".into(),
            watch_error: None,
            metadata_error: None,
        }),
        ..Default::default()
    };
    let out = run(&UsageTop, &backend, json!({"path":"C:\\"})).expect("ok");
    let caveat = out["caveat"].as_str().expect("应有口径警告");
    assert!(caveat.contains("逻辑大小"), "警告应说明口径: {caveat}");
    assert!(caveat.contains("硬链接") || caveat.contains("稀疏"));
}

#[test]
fn usage_top_omits_caveat_when_allocated_data_is_present() {
    // 只有「声明支持 + 数据真的有」才算口径可靠，才不给警告。
    let backend = Stub {
        allocated: true,
        page: Some(UsagePageDto {
            epoch: 1,
            generation: 2,
            root: item_alloc("C:\\", 100, 100),
            children: vec![item_alloc("a", 100, 100)],
            next: None,
            resident_bytes: 0,
            state: "ok".into(),
            watch_error: None,
            metadata_error: None,
        }),
        ..Default::default()
    };
    let out = run(&UsageTop, &backend, json!({"path":"C:\\"})).expect("ok");
    // 支持物理占用时不该给「会高估」的警告（那是误导）。
    assert!(out.get("caveat").is_none());
    assert!(out["size_basis"].as_str().unwrap().contains("allocated"));
}

#[test]
fn usage_top_warns_when_capability_claims_allocated_but_data_lacks_it() {
    // 声明支持却拿不到数据 → 元数据可能没就绪。不能假装可靠。
    let backend = Stub {
        allocated: true,
        page: Some(UsagePageDto {
            epoch: 1,
            generation: 2,
            root: item("C:\\", 100),
            children: vec![item("a", 100)],
            next: None,
            resident_bytes: 0,
            state: "ok".into(),
            watch_error: None,
            metadata_error: None,
        }),
        ..Default::default()
    };
    let out = run(&UsageTop, &backend, json!({"path":"C:\\"})).expect("ok");
    let caveat = out["caveat"].as_str().expect("应警告数据缺失");
    assert!(caveat.contains("未含") || caveat.contains("尚未就绪"));
}

#[test]
fn index_status_passes_through_backend_json() {
    let backend = Stub::default();
    let out = run(&GetIndexStatus, &backend, json!({})).expect("ok");
    assert_eq!(out["ready"], true);
    assert_eq!(out["entries"], 123);
}

#[test]
fn backend_failure_maps_to_service_unavailable_with_hint() {
    let backend = Stub {
        fail: true,
        ..Default::default()
    };
    let mut notifier = findx2_notify::Dispatcher::new(findx2_notify::DispatcherConfig {
        capacity: 4,
        spool_dir: None,
    });
    let audit = NullAudit;
    let mut ctx = ToolContext {
        backend: &backend,
        notifier: &mut notifier,
        audit: &audit,
    };
    let err = SearchFiles
        .call(&mut ctx, &json!({"query":"x"}))
        .unwrap_err();
    assert_eq!(err.code, findx2_mcp::jsonrpc::codes::SERVICE_UNAVAILABLE);
    assert!(err.hint.is_some(), "AI 需要知道该提示用户启动服务");
}

#[test]
fn usage_top_surfaces_service_health_errors() {
    let backend = Stub {
        page: Some(UsagePageDto {
            epoch: 1,
            generation: 2,
            root: item("C:\\", 100),
            children: vec![item("a", 100)],
            next: None,
            resident_bytes: 0,
            state: "ok".into(),
            watch_error: Some("USN journal 不可用".into()),
            metadata_error: Some("元数据未就绪".into()),
        }),
        ..Default::default()
    };
    let out = run(&UsageTop, &backend, json!({"path":"C:\\"})).expect("ok");
    // 占用数据不新鲜时，AI 必须知道，否则会基于过期数据建议清理。
    assert_eq!(out["watch_error"], "USN journal 不可用");
    assert_eq!(out["metadata_error"], "元数据未就绪");
}

#[test]
fn usage_top_prefers_allocated_bytes_for_ranking_when_available() {
    // 稀疏文件：逻辑 10GB，实际只占 1MB。按逻辑排会把它排第一，
    // 但删了它根本省不了空间——这正是「清理建议误导用户」的经典陷阱。
    let backend = Stub {
        allocated: true,
        page: Some(UsagePageDto {
            epoch: 1,
            generation: 2,
            root: item_alloc("C:\\", 10_000, 5_000),
            children: vec![
                item_alloc("sparse.iso", 10_000, 1_000),
                item_alloc("real.bin", 4_000, 4_000),
            ],
            next: None,
            resident_bytes: 0,
            state: "ok".into(),
            watch_error: None,
            metadata_error: None,
        }),
        ..Default::default()
    };
    let out = run(&UsageTop, &backend, json!({"path":"C:\\"})).expect("ok");
    let items = out["items"].as_array().expect("items");
    assert_eq!(
        items[0]["name"], "real.bin",
        "应按物理占用排序：real.bin 实际占 4000 > sparse 的 1000"
    );
    assert_eq!(items[1]["name"], "sparse.iso");
    // 两种口径都要给出，AI 才能对比发现稀疏文件。
    assert_eq!(items[0]["logical_bytes"], 4000);
    assert_eq!(items[0]["allocated_bytes"], 4000);
    assert_eq!(items[1]["logical_bytes"], 10_000);
    assert_eq!(items[1]["allocated_bytes"], 1_000);
    // 有物理占用时不该给「会高估」的警告（那是误导）。
    assert!(out.get("caveat").is_none());
    assert!(out["size_basis"].as_str().unwrap().contains("allocated"));
    assert_eq!(out["total_allocated_bytes"], 5_000);
}

#[test]
fn usage_top_ranking_is_stable_across_identical_calls() {
    // 同尺寸子项必须有确定的顺序，否则 AI 两次调用拿到不同顺序会以为数据变了。
    let mk = || UsagePageDto {
        epoch: 1,
        generation: 2,
        root: item("C:\\", 300),
        children: vec![item("a", 100), item("b", 100), item("c", 100)],
        next: None,
        resident_bytes: 0,
        state: "ok".into(),
        watch_error: None,
        metadata_error: None,
    };
    let first = run(
        &UsageTop,
        &Stub {
            page: Some(mk()),
            ..Default::default()
        },
        json!({"path":"C:\\"}),
    )
    .expect("ok");
    let second = run(
        &UsageTop,
        &Stub {
            page: Some(mk()),
            ..Default::default()
        },
        json!({"path":"C:\\"}),
    )
    .expect("ok");
    assert_eq!(
        first["items"], second["items"],
        "相同输入必须给出相同顺序"
    );
}

#[test]
fn usage_top_flags_version_mismatch_when_data_has_allocated_but_capability_says_no() {
    let backend = Stub {
        allocated: false, // 服务声明不支持
        page: Some(UsagePageDto {
            epoch: 1,
            generation: 2,
            root: item_alloc("C:\\", 100, 90),
            children: vec![item_alloc("a", 100, 90)],
            next: None,
            resident_bytes: 0,
            state: "ok".into(),
            watch_error: None,
            metadata_error: None,
        }),
        ..Default::default()
    };
    let out = run(&UsageTop, &backend, json!({"path":"C:\\"})).expect("ok");
    assert!(
        out.get("capability_note").is_some(),
        "数据与声明矛盾时应提示 AI"
    );
}
