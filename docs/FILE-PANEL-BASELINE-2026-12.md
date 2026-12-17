# 文件面板基线数字（2026-12-17）

测量口径：`crates/findx2-gui-native` 的 `bench::run`（真实 `browser::list` 路径：canonicalize + read_dir + 逐项 metadata + 建行 + 默认排序；"重排"= 逆序后再次默认排序）。D 盘 NVMe、热缓存、本机（Intel i7-14650HX）；每项 3 轮取第 0 轮为代表，三轮差异 < 2%。不含 GUI 侧 `rows.clone()` / 表格发布 / 渲染。

复测命令（`FINDX_BENCH_DIR` 指向目标目录）：

```
FINDX_BENCH_DIR=<dir> cargo test -p findx2-gui-native --lib manual_bench_report -- --ignored --nocapture
```

| 目录 | 条目 | 列举 ms（M0 前） | 列举 ms（M0 后） | 复测列举 ms（M4） | 重排 ms | 行内存 |
| --- | --- | --- | --- | --- | --- | --- |
| `%TEMP%` | 160 | — | 0.8 | 0.6–0.9 | 0.0–0.1 | 39 KB |
| `C:\Windows\System32` | 5,092 | 10.8 | 10.3 | 9.4–11.2 | 1.2 | 1.1 MB |
| `C:\Windows\WinSxS` | 27,721 | 85.4–87.8 | 68.7–69.8 | 70.9–71.7 | 7.7–12.1 | 10.2 MB |
| `D:\…\data100k`（100,000 空文件合成） | 100,000 | 175.7–178.6 | 128.0–129.4 | 127.9–135.3（第 0 轮冷缓存 8,794 ms） | 23.5–26.6 | 24.5 MB |

复测口径（2026-12-17，M4-T4.1）：同一 `bench::run` 真实列举链路（`browser::list_with_hidden`）、同一机器 D 盘 NVMe 热缓存；`%TEMP%` 条目数随环境变化（134 → 160）。100k 目录第 0 轮因闲置后首次访问磁盘出现 8.8 s 冷读，第 1/2 轮 127.9 / 135.3 ms，与 M0 后基线持平（M1 的监听与排序减负主要改善的是 GUI 发布/交互路径，不改变裸列举耗时）。

"前/后"差别来自两处（已在 M1-T1.1 提交）：`list_with_hidden` 每项只构造一次 path/name（原来 4 次分配）、排序键预计算（`sort_by_cached_key`）替代比较期 `to_lowercase`。

结论（与 2026-12-17 对话一致，留档）：

- 5k 以内目录全流程 ≤ 10 ms；2.7 万项 ~70 ms；10 万项 ~130 ms（热缓存、本地 SSD）。
- 流式列举因此降级为 P2（只在慢盘/网络盘/超大目录才有体感收益）。
- 预览 HOLD 300 ms 不做（用户决定）。