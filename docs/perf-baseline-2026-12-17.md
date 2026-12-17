# 首启基准（v7 口径）— 2026-12-17

命令（`findx2 first-run-bench`，F1）：

```
findx2 first-run-bench --skip-build --output C:\Users\chaoj\AppData\Local\FindX-native-dev\index.bin
```

环境：本机开发库（v7 分段目录 `index.bin.v6/`，含内嵌 trigram），Windows，release 构建。

| 指标 | 实测 |
|---|---|
| 条目 / 目录 | 4,493,628 / 622,880 |
| 冷加载（`v6_load` → 可搜） | **543 ms** |
| v7 分段目录体积 | 707.5 MB（另有 v5 旧单文件 263.9 MB 残留） |
| trigram 就绪 | true（pending 0） |
| 进程 RSS（加载后） | **383 MB** |
| 进程 RSS（搜索后） | 456 MB |
| `kernel32` | P50 2.97 ms / P95 3.30 ms（165 hits） |
| `weixin`（拼音剪枝路径） | P50 3.99 ms / P95 4.40 ms（405 hits） |
| `jisuanqi` | P50 1.53 ms / P95 2.48 ms（0 hits） |
| `startwith:config` | P50 17.85 ms / P95 19.69 ms（6,653 hits，截断 1000） |

结论：
- v7 口径下冷加载 543 ms（4.49M 条），远低于旧 README 的 v5 口径 6.4 s；旧数字全部作废，以本表为基线。
- 稳态 RSS 383 MB（4.49M 条）；8.5M 目标 ≤500 MB 待 8.5M 数据集补齐验证。
- 首建完整基线（`build_ms` / 尾段写盘与 trigram）需管理员权限读 `$MFT`，在具备 ≥20 GB 空闲的机器上用
  `findx2 first-run-bench --output <dir>/index.bin -v C:` 复测。

## 管理员 UAC 实机首建（2026-12-17，C:，直写 v7 验证）

命令（管理员令牌，本机 release 构建；输出到独立目录，不碰正式索引）：

```
findx2.exe first-run-bench --output C:\Users\chaoj\findx-firstrun-uac2\index.bin --volume C:
```

| 指标 | 基线（并行策略前） | 并行策略后 |
|---|---|---|
| 条目 / 目录 | 4,709,144 / 612,997 | 4,788,921 / 613,053 |
| 首建墙钟 `build_ms` | 135,282 ms（135.3 s） | **100,666 ms（100.7 s）** |
| 「构建内存结构 → 开始写盘」区间（含策略排除） | 约 87 s | **约 25.8 s** |
| trigram 构建（含在首建内） | 5.65 s（54,418 键 / 182.1 MiB） | 7.90 s（54,405 键 / 179.0 MiB） |
| v7 发布 generation | 1 | 1 |
| `v5_index_bytes` | **0**（不再写 v5 单文件） | **0** |
| `v7_manifest` / `trigram_ready` / `tri_pending` | true / true / 0 | true / true / 0 |
| v7 分段目录体积 | 498.9 MB | 500.2 MB |
| 进程 RSS（加载后 / 搜索后） | 409 MB / 485 MB | 412 MB / 489 MB |
| 加载 `load_ms`（同机、紧邻构建后） | 616 ms | 1,594 ms（当时宿主机负载高，复测 1,366 ms） |
| `kernel32` P50 | 3.75 ms（196 hits） | 该次运行受宿主机负载影响偏高，未能作为干净数字 |

结论：
- **F2 首建直写 v7 实机验证通过**：`v5_index_bytes=0`、`v7_manifest=true`、`trigram_ready=true`、`tri_pending=0`，生成 1 后服务直接 `v6_load` 命中，首次查询即走 trigram 剪枝。
- 首建最大头从「策略排除串行匹配」变更为并行后：`mark_excluded_entries_for_scope` + `compile_policy` 并行化（2.7.19），4.79M 条 × 16 规则从约 80 s 降到约十几秒，首建总时长 135 s → 101 s（**-25.6%**，条数还多了 8 万）。
- 首建剩余结构：trigram 构建约 8 s、v7 写盘约 4 s、扫描+内存结构约 15 s、策略排除约 10–15 s。
- 查询延迟数字受本机当时其它负载干扰较大（同一索引两次运行 P50 相差 10 倍），以安静环境下的 `--skip-build` 读数为准；RSS 口径稳定（加载后约 410 MB / 搜索后约 485 MB @ 4.79M 条）。
- 原始 JSON：`docs/perf-firstrun-uac-2026-12-17.json`。
