//! 只读工具：搜索、状态、占用。
//!
//! 这些工具是 AI 能力的**入口**——先能查，才谈得上整理。
//! 全部 `ToolTier::Read`，不需要审批，可以放心让 AI 自由调用。
//!
//! ## 输出设计原则
//!
//! 1. **给路径，不只给名字**：AI 要能直接拿路径去操作。
//! 2. **带体积与时间**：AI 判断「该删哪个」需要这些。
//! 3. **分页而不是截断**：静默截断会让 AI 以为「就这么多」。
//! 4. **稳定身份**：带 `volume_serial` + `frn`，后续打标签、整理都靠它定位。

use crate::service_client::ServiceClient;
use crate::tool::{Tool, ToolContext, ToolError, ToolResult, ToolTier};
use serde_json::{json, Value};

/// `search_files`：按 Everything 语法搜索文件。
pub struct SearchFiles;

impl Tool for SearchFiles {
    fn name(&self) -> &'static str {
        "search_files"
    }

    fn description(&self) -> &'static str {
        "在 FindX 索引中搜索文件和目录。支持 Everything 风格语法：\
         空格分隔多个关键词（AND）、`|` 表示 OR、`ext:pdf` 按扩展名、\
         `size:>10mb` 按大小、`dm:today` 按修改时间、`folder:` 只要目录、\
         `tag:合同` 按标签、`-tag:临时` 排除标签、`sort:size` 排序。\
         结果按路径返回，含大小与修改时间。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "查询字符串。空字符串返回全部（配合 limit 使用需谨慎）。"
                },
                "limit": {
                    "type": "integer",
                    "description": "返回条数上限，默认 50，最大 500。",
                    "minimum": 1,
                    "maximum": 500,
                    "default": 50
                },
                "offset": {
                    "type": "integer",
                    "description": "分页偏移，默认 0。配合 limit 翻页。",
                    "minimum": 0,
                    "default": 0
                }
            },
            "required": ["query"]
        })
    }

    fn call(&self, ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::invalid_params("缺少必填参数 query（字符串）"))?;
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(50)
            .clamp(1, 500) as usize;
        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

        let hits = ctx
            .backend
            .search(query, limit, offset)
            .map_err(ToolError::service_unavailable)?;

        let items: Vec<Value> = hits
            .iter()
            .map(|h| {
                json!({
                    "name": h.name,
                    "path": h.path,
                    "size": h.size,
                    "mtime": h.mtime,
                    "is_directory": h.is_directory,
                    // 稳定身份：后续 tag/organize 用它定位，避免路径变了找不到。
                    "entry_idx": h.entry_idx,
                })
            })
            .collect();

        Ok(json!({
            "query": query,
            "count": items.len(),
            "offset": offset,
            "limit": limit,
            // 明确告诉 AI 还有没有更多，避免它以为取完了。
            "has_more": items.len() == limit,
            "results": items,
        }))
    }
}

/// `get_index_status`：索引状态与规模。
pub struct GetIndexStatus;

impl Tool for GetIndexStatus {
    fn name(&self) -> &'static str {
        "get_index_status"
    }

    fn description(&self) -> &'static str {
        "查询 FindX 索引服务的当前状态：是否就绪、索引了多少文件、\
         覆盖哪些卷、是否有加载/压缩在进行。\
         在开始任何批量整理前，先用它确认索引是新鲜的。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "required": []})
    }

    fn call(&self, ctx: &mut ToolContext<'_>, _args: &Value) -> ToolResult {
        let status = ctx
            .backend
            .status()
            .map_err(ToolError::service_unavailable)?;
        Ok(status)
    }
}

/// `usage_top`：查目录占用排行。
///
/// 这是「磁盘清理」的核心工具：AI 用它找出谁占了空间。
pub struct UsageTop;

impl Tool for UsageTop {
    fn name(&self) -> &'static str {
        "usage_top"
    }

    fn description(&self) -> &'static str {
        "查询某个目录下各子项的占用大小排行，用于找出「谁占了磁盘」。\
         返回每个子目录/文件的逻辑大小、文件数、子目录数。\
         从盘符开始（如 `C:\\`）可以逐层下钻定位大目录。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "要查看的目录路径，如 `C:\\` 或 `D:\\Games`。"
                },
                "top": {
                    "type": "integer",
                    "description": "返回前 N 个最大的子项，默认 20，最大 200。",
                    "minimum": 1,
                    "maximum": 200,
                    "default": 20
                }
            },
            "required": ["path"]
        })
    }

    fn call(&self, ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::invalid_params("缺少必填参数 path（字符串）"))?;
        let top = args
            .get("top")
            .and_then(|v| v.as_u64())
            .unwrap_or(20)
            .clamp(1, 200) as usize;

        let client = ctx.backend;

        // 先确认服务支持哪种口径，并把「只支持逻辑大小」这件事明确告诉 AI，
        // 否则它会拿逻辑大小当物理占用做清理建议（稀疏/压缩/硬链接下会错）。
        let (_, allocated_supported) = client
            .usage_capabilities()
            .map_err(ToolError::service_unavailable)?;

        // 拉一页足够大的数据再本地排序取 top。
        // max_bytes 是服务端的内存保护上限，这里给足但不过分。
        let page = client
            .usage_children(path, None, 16 * 1024 * 1024)
            .map_err(ToolError::service_unavailable)?;

        let mut children = page.children.clone();
        // 排序口径：任一子项带物理占用就按物理占用排（那才是「占了多少磁盘」），
        // 否则退回逻辑大小。混排会造成「按占用排出来却是按长度」的假象。
        let has_allocated = children.iter().any(|c| c.allocated.is_some());
        if has_allocated {
            children.sort_by(|a, b| {
                b.allocated
                    .unwrap_or(b.logical)
                    .cmp(&a.allocated.unwrap_or(a.logical))
                    // tie 决胜：保证分页/重复调用顺序稳定，否则 AI 两次拿到
                    // 不同顺序会以为数据变了。
                    .then_with(|| b.logical.cmp(&a.logical))
                    .then_with(|| a.id.cmp(&b.id))
            });
        } else {
            children.sort_by(|a, b| {
                b.logical
                    .cmp(&a.logical)
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        children.truncate(top);

        let items: Vec<Value> = children
            .iter()
            .map(|c| {
                let mut v = json!({
                    "name": c.name,
                    "id": c.id,
                    "is_directory": c.directory,
                    "logical_bytes": c.logical,
                    "files": c.files,
                    "directories": c.directories,
                });
                // 有物理占用就一并给出，AI 可以直接对比两者差异
                // （差异大 = 稀疏/压缩/硬链接，这类文件删了省不了多少）。
                if let Some(a) = c.allocated {
                    v["allocated_bytes"] = json!(a);
                }
                v
            })
            .collect();

        let root_allocated = page.root.allocated;
        let mut out = json!({
            "path": path,
            "total_logical_bytes": page.root.logical,
            "total_files": page.root.files,
            "total_directories": page.root.directories,
            "children_count": page.children.len(),
            "state": page.state,
            "items": items,
        });
        if let Some(a) = root_allocated {
            out["total_allocated_bytes"] = json!(a);
        }

        // 关键：口径说明。AI 会据此决定建议是否可靠。
        if has_allocated {
            out["size_basis"] = json!("allocated（物理占用；稀疏/压缩文件的实际磁盘占用）");
            if !allocated_supported {
                // 数据里有 allocated 但服务声明不支持——说明服务端版本不一致，
                // 值得让 AI 知道（它可能在看新旧混合数据）。
                out["capability_note"] = json!(
                    "服务声明不支持物理占用，但返回数据中含 allocated 字段，\
                     可能存在版本不一致。"
                );
            }
        } else if allocated_supported {
            out["size_basis"] = json!("logical（服务声明支持物理占用，但本次返回未含）");
            out["caveat"] = json!(
                "服务声明支持物理占用，但返回数据只有逻辑大小。\
                 可能是该目录元数据尚未就绪，建议稍后重试。"
            );
        } else {
            out["size_basis"] = json!("logical（逻辑大小；服务不支持物理占用，稀疏/压缩/硬链接下会高估）");
            out["caveat"] = json!(
                "当前占用数据是逻辑大小（文件长度之和）。\
                 对稀疏文件、NTFS 压缩、硬链接会高估真实磁盘占用。\
                 清理建议请以相对大小排序为准，不要把它当作精确的磁盘释放量。"
            );
        }
        if let Some(err) = page.watch_error.as_deref() {
            out["watch_error"] = json!(err);
        }
        if let Some(err) = page.metadata_error.as_deref() {
            out["metadata_error"] = json!(err);
        }

        Ok(out)
    }
}

/// `disk_report`：对一组路径做物理占用汇总（磁盘清理入口）。
///
/// 与 `usage_top` 的分工：
/// - `usage_top` 走 **索引**（快，但只有逻辑大小，且只覆盖已索引卷）；
/// - `disk_report` 走 **真实文件系统**（慢，但有精确物理占用 + 硬链接去重）。
///
/// AI 做「清理建议」时应该用 `disk_report`，因为只有它知道删了能腾多少。
pub struct DiskReport;

impl Tool for DiskReport {
    fn name(&self) -> &'static str {
        "disk_report"
    }

    fn description(&self) -> &'static str {
        "测量指定路径的**真实磁盘占用**（物理分配字节数），用于磁盘清理决策。\
         与 usage_top 不同：本工具直接读文件系统，能得到稀疏/压缩文件的真实成本，\
         并按 128 位文件 ID 去重硬链接（同一文件多个路径只算一次）。\
         返回每项的物理占用、逻辑大小、可释放估算，以及无法测量的条目数。\
         注意：会实际遍历目录，大目录较慢。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "paths": {
                    "type": "array",
                    "description": "要测量的路径列表（文件或目录）。",
                    "items": {"type": "string"},
                    "minItems": 1,
                    "maxItems": 64
                },
                "recurse": {
                    "type": "boolean",
                    "description": "目录是否递归统计子项。默认 true。关闭则只测目录自身。",
                    "default": true
                },
                "top": {
                    "type": "integer",
                    "description": "递归时返回占用最大的前 N 个子项（用于定位大户）。默认 20，最大 100。",
                    "minimum": 1,
                    "maximum": 100,
                    "default": 20
                }
            },
            "required": ["paths"]
        })
    }

    fn call(&self, _ctx: &mut ToolContext<'_>, args: &Value) -> ToolResult {
        let paths = args
            .get("paths")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ToolError::invalid_params("缺少 paths 数组"))?;
        if paths.is_empty() {
            return Err(ToolError::invalid_params("paths 为空"));
        }
        let recurse = args
            .get("recurse")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let top = args
            .get("top")
            .and_then(|v| v.as_u64())
            .unwrap_or(20)
            .clamp(1, 100) as usize;

        let mut totals = Totals::default();
        let mut items = Vec::new();

        for p in paths.iter().take(64) {
            let Some(s) = p.as_str() else {
                continue;
            };
            let path = std::path::PathBuf::from(s);
            let entry = if recurse && path.is_dir() {
                measure_tree(&path, top, &mut totals)
            } else {
                measure_single(&path, &mut totals)
            };
            items.push(entry);
        }

        let mut out = json!({
            "total_allocated_bytes": totals.allocated,
            "total_logical_bytes": totals.logical,
            "measured_files": totals.files,
            "measured_directories": totals.directories,
            "unmeasured_count": totals.unmeasured,
            "deduped_hardlinks": totals.deduped,
            "size_basis": "allocated（物理占用，已按 128 位文件 ID 去重硬链接）",
            "items": items,
        });

        // 有测不出来的项时必须告诉 AI：否则「可释放空间」会偏小，
        // 用户会以为清理完了。
        if totals.unmeasured > 0 {
            out["caveat"] = json!(format!(
                "有 {} 个条目无法测量占用（权限不足或非常规文件系统），\
                 实际总占用可能高于本报告。清理建议请留出余量。",
                totals.unmeasured
            ));
        }
        // 逻辑与物理差得远时点明原因，避免 AI 把差异当成 bug。
        if totals.logical > 0 && totals.allocated * 2 < totals.logical {
            out["note"] = json!(
                "物理占用显著小于逻辑大小，通常是稀疏文件、NTFS 压缩或硬链接所致。\
                 删除这些文件释放的空间会远小于其逻辑大小。"
            );
        }

        Ok(out)
    }
}

/// 累加器。
#[derive(Default)]
struct Totals {
    allocated: u64,
    logical: u64,
    files: u64,
    directories: u64,
    unmeasured: u64,
    /// 因硬链接去重而未重复计入的字节数。
    deduped: u64,
}

/// 已见过的文件身份（硬链接去重）。
type Seen = std::collections::HashSet<(u64, u128)>;

fn measure_single(path: &std::path::Path, totals: &mut Totals) -> Value {
    let mut seen = Seen::new();
    match findx2_actions::alloc::measure(path) {
        Ok(a) => {
            let dedup = a.identity.is_some_and(|id| !seen.insert(id));
            if !dedup {
                totals.allocated += a.allocated;
                totals.logical += a.logical;
            } else {
                totals.deduped += a.allocated;
            }
            if path.is_dir() {
                totals.directories += 1;
            } else {
                totals.files += 1;
            }
            json!({
                "path": path.to_string_lossy(),
                "allocated_bytes": a.allocated,
                "logical_bytes": a.logical,
                "identity_known": a.identity.is_some(),
            })
        }
        Err(e) => {
            totals.unmeasured += 1;
            json!({
                "path": path.to_string_lossy(),
                "error": e,
            })
        }
    }
}

/// 递归测量一棵树，返回汇总 + 最大的若干子项。
fn measure_tree(root: &std::path::Path, top: usize, totals: &mut Totals) -> Value {
    let mut seen = Seen::new();
    let mut children: Vec<(String, u64, u64)> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut dir_alloc = 0u64;
    let mut dir_logical = 0u64;

    while let Some(dir) = stack.pop() {
        // 目录自身也占簇，算进去（小但真实）。
        if let Ok(a) = findx2_actions::alloc::measure(&dir) {
            if !a.identity.is_some_and(|id| !seen.insert(id)) {
                dir_alloc += a.allocated;
                totals.directories += 1;
            }
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            totals.unmeasured += 1;
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(md) = entry.metadata() else {
                totals.unmeasured += 1;
                continue;
            };
            if md.is_dir() {
                stack.push(p);
                continue;
            }
            match findx2_actions::alloc::measure(&p) {
                Ok(a) => {
                    // 硬链接去重：同一身份只算一次。
                    if a.identity.is_some_and(|id| !seen.insert(id)) {
                        totals.deduped += a.allocated;
                        continue;
                    }
                    totals.allocated += a.allocated;
                    totals.logical += a.logical;
                    totals.files += 1;
                    dir_logical += a.logical;
                    // 只记录直接子项用于 top 排序（深层通过递归调用方的汇总体现）。
                    if p.parent() == Some(root) {
                        children.push((
                            p.file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                            a.allocated,
                            a.logical,
                        ));
                    }
                }
                Err(_) => totals.unmeasured += 1,
            }
        }
    }

    totals.allocated += dir_alloc;
    totals.logical += dir_logical;

    // 按物理占用降序，tie 用名字决胜（结果稳定）。
    children.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let total_children = children.len();
    children.truncate(top);

    json!({
        "path": root.to_string_lossy(),
        "recursive": true,
        "children_scanned": total_children,
        "largest_children": children
            .iter()
            .map(|(name, alloc, logical)| json!({
                "name": name,
                "allocated_bytes": alloc,
                "logical_bytes": logical,
            }))
            .collect::<Vec<_>>(),
    })
}

/// `list_tags`：列出全部标签。
pub struct ListTags;

impl Tool for ListTags {
    fn name(&self) -> &'static str {
        "list_tags"
    }

    fn description(&self) -> &'static str {
        "列出用户在 FindX 中定义的全部标签（含名称、颜色、关联文件数）。\
         在给文件打标签前先用它看现有标签，避免造出重复语义的新标签。"
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "required": []})
    }

    fn call(&self, ctx: &mut ToolContext<'_>, _args: &Value) -> ToolResult {
        // 标签库是用户数据（tags.json），不在 service 的只读索引里。
        // 用 `findx2-actions::tags`——与 GUI 完全同一份实现与文件格式，
        // 不会出现「GUI 能看到、AI 说没有」的漂移。
        let store = findx2_actions::tags::load_user();
        let mut out = Vec::new();
        for tag in store.tags() {
            out.push(json!({
                "name": tag.name,
                "id": tag.id,
                "color": tag.color.label(),
                "files": store.count_for_tag(&tag.id),
            }));
        }
        Ok(json!({
            "count": out.len(),
            "tags": out,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::NullAudit;
    use findx2_notify::{Dispatcher, DispatcherConfig};

    /// 总是失败的后端：验证「服务不可达」错误分支，不碰真实 IPC。
    struct FailingBackend;

    impl crate::tool::FindxBackend for FailingBackend {
        fn search(
            &self,
            _q: &str,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<findx2_ipc::SearchHitDto>, String> {
            Err("连接 FindX 服务失败：服务未运行".into())
        }
        fn status(&self) -> Result<Value, String> {
            Err("连接 FindX 服务失败：服务未运行".into())
        }
        fn usage_capabilities(&self) -> Result<(u32, bool), String> {
            Err("连接 FindX 服务失败：服务未运行".into())
        }
        fn usage_children(
            &self,
            _path: &str,
            _after: Option<u32>,
            _max_bytes: usize,
        ) -> Result<findx2_ipc::UsagePageDto, String> {
            Err("连接 FindX 服务失败：服务未运行".into())
        }
    }

    fn run_tool(tool: &dyn Tool, args: Value) -> ToolResult {
        let mut notifier = Dispatcher::new(DispatcherConfig {
            capacity: 4,
            spool_dir: None,
        });
        let audit = NullAudit;
        let backend = FailingBackend;
        let mut ctx = ToolContext {
            backend: &backend,
            notifier: &mut notifier,
            audit: &audit,
        };
        tool.call(&mut ctx, &args)
    }

    #[test]
    fn search_files_requires_query_param() {
        let err = run_tool(&SearchFiles, json!({})).unwrap_err();
        assert_eq!(err.code, crate::jsonrpc::codes::INVALID_PARAMS);
        assert!(err.message.contains("query"));
    }

    #[test]
    fn search_files_reports_service_unavailable_not_param_error() {
        // 关键区分：服务没开 ≠ 参数错。AI 对这两者的反应完全不同。
        let err = run_tool(&SearchFiles, json!({"query": "test"})).unwrap_err();
        assert_eq!(
            err.code,
            crate::jsonrpc::codes::SERVICE_UNAVAILABLE,
            "应为服务不可达: {}",
            err.message
        );
        assert!(err.hint.is_some(), "应给 AI 纠正建议");
    }

    #[test]
    fn usage_top_requires_path() {
        let err = run_tool(&UsageTop, json!({})).unwrap_err();
        assert_eq!(err.code, crate::jsonrpc::codes::INVALID_PARAMS);
    }

    #[test]
    fn limits_are_clamped_to_safe_range() {
        // 通过 schema 声明 + 代码 clamp 双重保证，防止 AI 传 limit=999999 拖垮服务。
        let schema = SearchFiles.input_schema();
        let max = schema["properties"]["limit"]["maximum"].as_u64().unwrap();
        assert_eq!(max, 500);
    }

    #[test]
    fn all_read_tools_are_tier_read() {
        assert_eq!(SearchFiles.tier(), ToolTier::Read);
        assert_eq!(GetIndexStatus.tier(), ToolTier::Read);
        assert_eq!(UsageTop.tier(), ToolTier::Read);
        assert_eq!(ListTags.tier(), ToolTier::Read);
        // 只读工具绝不能需要审批，否则 AI 每查一次都要人点。
        assert!(!SearchFiles.tier().needs_approval());
    }
}
