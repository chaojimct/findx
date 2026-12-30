---
name: findx
description: 用 FindX 本地索引搜索文件、列出目录、读取文本、查看元数据、查找最近修改文件，以及在资源管理器中定位/打开文件。需要在本机快速找文件或让 AI 读取本地文件时使用。
---

# FindX Skill（X4）

FindX 提供本地索引搜索 + 文件系统只读工具。两种接入方式，共用同一份工具实现与审计日志：

- **MCP（推荐给 AI 客户端）**：`findx2 mcp --pipe findx2`（stdio JSON-RPC 2.0）
- **CLI（脚本 / 排障）**：`fx do <tool> --args '<json>' [--pipe findx2]`（`fx` 与 `findx2` 同一可执行文件）

## MCP 配置（Claude Desktop / Cursor / Codex）

最省事：打开 FindX → 设置 → 「AI 接入」页，对已安装的客户端点「一键接入」即可自动写入下面这段配置（原配置备份为 `*.findx-bak`）。也可手动写入：

```json
{
  "mcpServers": {
    "findx": {
      "command": "C:\\Program Files\\FindX\\fx.exe",
      "args": ["mcp", "--pipe", "findx2"]
    }
  }
}
```

`findx2 mcp --list-tools` 可打印完整工具清单（含 JSON Schema）。

## 工具清单

| 工具 | 级别 | 作用 |
|---|---|---|
| `search_files` | 只读 | Everything 风格语法搜索索引（`ext:pdf`、`size:>10mb`、`dm:today`、`sort:size` 等） |
| `get_index_status` | 只读 | 服务是否就绪、索引条目数、覆盖卷 |
| `usage_top` / `disk_report` | 只读 | 目录占用排行 / 磁盘占用报告 |
| `list_tags` | 只读 | 列出标签 |
| `read_file_text` | 只读 | 读文本文件（UTF-8 / UTF-16 BOM；`start_byte` + `max_bytes` 分块，默认 256 KB） |
| `list_folder` | 只读 | 列出目录直接子项（目录在前、分页） |
| `list_files` | 只读 | 列出目录下文件（可递归、按 `pattern` / `ext` 过滤） |
| `get_file_info` | 只读 | 文件/目录元数据（存在性、类型、大小、时间、只读/隐藏） |
| `recent_files` | 只读 | 按修改时间倒序列出最近 N 天文件（走索引，`folder` 限定前缀） |
| `open_item` | 计划 | 用系统默认程序打开已存在文件/目录 |
| `show_in_folder` | 计划 | 在资源管理器 `/select` 中定位该文件 |
| `organize_plan` / `organize_apply` / `undo_operation` | 计划/写 | 整理计划、执行（需 GUI 审批）、撤销 |
| `tag_apply` / `rename_apply` | 写 | 打标签 / 批量改名（需 GUI 审批） |

## 常见用法

找最近改过的合同：

```json
{"tool": "recent_files", "args": {"days": 7, "folder": "C:\\Users\\me\\Documents", "limit": 20}}
```

看文件前 64 KB：

```json
{"tool": "read_file_text", "args": {"path": "C:\\work\\notes.md", "max_bytes": 65536}}
```

搜索并定位：

1. `search_files {"query": "报价单 ext:xlsx"}` 拿到 `path`
2. `get_file_info {"path": "..."}` 确认存在与时间
3. `show_in_folder {"path": "..."}` 或 `open_item {"path": "..."}`

CLI 等价：

```powershell
fx do search_files --args '{"query":"报价单 ext:xlsx","limit":10}'
fx do read_file_text --args '{"path":"C:\\work\\notes.md","max_bytes":65536}'
```

## 注意

- `open_item` / `show_in_folder` 只启动系统壳层，不改文件；路径必须已存在，否则报错。
- 写操作（`organize_apply` 等）会进入 FindX GUI 审批队列，等待用户确认后才执行。
- 所有调用写入审计日志 `%LOCALAPPDATA%\FindX\audit\mcp.jsonl`（`--audit-dir` 可改）。