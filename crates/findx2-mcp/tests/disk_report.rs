//! `disk_report` 行为测试：物理占用测量与硬链接去重。
//!
//! 这些测试用**真实文件系统**（临时目录），因为要验证的正是
//! 「读真实文件系统得到物理占用」这件事——mock 掉就没意义了。

use findx2_mcp::audit::NullAudit;
use findx2_mcp::tool::{FindxBackend, Tool, ToolContext};
use findx2_mcp::tools_read::DiskReport;
use serde_json::{json, Value};

/// disk_report 不碰后端，用空实现即可。
struct NoBackend;

impl FindxBackend for NoBackend {
    fn search(
        &self,
        _q: &str,
        _l: usize,
        _o: usize,
    ) -> Result<Vec<findx2_ipc::SearchHitDto>, String> {
        Err("unused".into())
    }
    fn status(&self) -> Result<Value, String> {
        Err("unused".into())
    }
    fn usage_capabilities(&self) -> Result<(u32, bool), String> {
        Err("unused".into())
    }
    fn usage_children(
        &self,
        _p: &str,
        _a: Option<u32>,
        _m: usize,
    ) -> Result<findx2_ipc::UsagePageDto, String> {
        Err("unused".into())
    }
}

fn run(args: Value) -> Value {
    let mut notifier = findx2_notify::Dispatcher::new(findx2_notify::DispatcherConfig {
        capacity: 4,
        spool_dir: None,
    });
    let audit = NullAudit;
    let backend = NoBackend;
    let mut ctx = ToolContext {
        backend: &backend,
        notifier: &mut notifier,
        audit: &audit,
    };
    DiskReport.call(&mut ctx, &args).expect("disk_report ok")
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "findx2-diskreport-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&p).expect("mkdir");
    p
}

#[test]
fn measures_a_single_file_and_reports_physical_bytes() {
    let d = tmpdir("single");
    let f = d.join("data.bin");
    std::fs::write(&f, vec![0u8; 32_768]).expect("write");

    let out = run(json!({"paths": [f.to_string_lossy()]}));
    assert_eq!(out["measured_files"], 1);
    assert_eq!(out["unmeasured_count"], 0);
    let alloc = out["total_allocated_bytes"].as_u64().expect("alloc");
    assert!(alloc > 0, "物理占用应大于 0");
    assert!(out["size_basis"].as_str().unwrap().contains("allocated"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn recurses_into_directories_and_ranks_largest_children() {
    let d = tmpdir("recurse");
    std::fs::write(d.join("big.bin"), vec![0u8; 200_000]).expect("write big");
    std::fs::write(d.join("small.bin"), vec![0u8; 1_000]).expect("write small");

    let out = run(json!({"paths": [d.to_string_lossy()], "top": 5}));
    assert_eq!(out["measured_files"], 2);
    let item = &out["items"][0];
    assert_eq!(item["recursive"], true);
    let children = item["largest_children"].as_array().expect("children");
    assert_eq!(children[0]["name"], "big.bin", "应按占用降序");
    assert_eq!(children[1]["name"], "small.bin");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn hardlinks_are_counted_once() {
    // 这是 disk_report 相对 usage_top 的核心价值：
    // 同一文件的两个硬链接路径，删掉只释放一份空间。
    let d = tmpdir("hardlink");
    let a = d.join("orig.bin");
    std::fs::write(&a, vec![0u8; 100_000]).expect("write");
    let b = d.join("link.bin");
    if std::fs::hard_link(&a, &b).is_err() {
        let _ = std::fs::remove_dir_all(&d);
        return; // 环境不支持硬链接则跳过
    }

    let out = run(json!({"paths": [d.to_string_lossy()]}));
    let deduped = out["deduped_hardlinks"].as_u64().expect("deduped");
    assert!(
        deduped > 0,
        "硬链接应被去重（否则占用被算两次），实际 deduped={deduped}"
    );
    // 文件数只算一次。
    assert_eq!(out["measured_files"], 1, "硬链接不应算成两个文件");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn missing_path_is_reported_as_unmeasured_not_zero() {
    // 关键：测不出来 ≠ 0 字节。当成 0 会让「可释放空间」偏小。
    let out = run(json!({"paths": [r"C:\findx2-does-not-exist-xyz\file.bin"]}));
    assert_eq!(out["unmeasured_count"], 1);
    assert!(
        out.get("caveat").is_some(),
        "有测不出来的项时必须给 AI 警告"
    );
    let caveat = out["caveat"].as_str().unwrap();
    assert!(caveat.contains("无法测量"));
}

#[test]
fn logical_much_larger_than_allocated_explains_sparse_or_compressed() {
    // 构造：大量稀疏文件使逻辑 >> 物理，触发提示。
    let d = tmpdir("sparse-note");
    for i in 0..3 {
        let f = d.join(format!("sparse{i}.bin"));
        let fh = std::fs::File::create(&f).expect("create");
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::{Foundation::HANDLE, System::IO::DeviceIoControl};
            let mut returned = 0u32;
            unsafe {
                DeviceIoControl(
                    HANDLE(fh.as_raw_handle()),
                    0x900C4, // FSCTL_SET_SPARSE
                    None,
                    0,
                    None,
                    0,
                    Some(&mut returned),
                    None,
                )
                .expect("set sparse");
            }
        }
        fh.set_len(8 * 1024 * 1024).expect("set_len");
    }

    let out = run(json!({"paths": [d.to_string_lossy()]}));
    let logical = out["total_logical_bytes"].as_u64().unwrap_or(0);
    let allocated = out["total_allocated_bytes"].as_u64().unwrap_or(0);
    if allocated * 2 < logical {
        let note = out["note"].as_str().expect("应有稀疏/压缩提示");
        assert!(note.contains("稀疏") || note.contains("压缩"));
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn recurse_false_measures_only_the_directory_itself() {
    let d = tmpdir("norecurse");
    std::fs::write(d.join("inside.bin"), vec![0u8; 50_000]).expect("write");

    let out = run(json!({"paths": [d.to_string_lossy()], "recurse": false}));
    assert_eq!(out["measured_files"], 0, "不递归时不应统计内部文件");
    assert_eq!(out["measured_directories"], 1);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn empty_paths_is_a_param_error() {
    let mut notifier = findx2_notify::Dispatcher::new(findx2_notify::DispatcherConfig {
        capacity: 4,
        spool_dir: None,
    });
    let audit = NullAudit;
    let backend = NoBackend;
    let mut ctx = ToolContext {
        backend: &backend,
        notifier: &mut notifier,
        audit: &audit,
    };
    let err = DiskReport.call(&mut ctx, &json!({"paths": []})).unwrap_err();
    assert_eq!(err.code, findx2_mcp::jsonrpc::codes::INVALID_PARAMS);
}

#[test]
fn disk_report_is_read_tier_and_needs_no_approval() {
    assert!(!DiskReport.tier().needs_approval());
}
