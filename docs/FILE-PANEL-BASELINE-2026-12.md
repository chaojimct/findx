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

## 二期补充：机械硬盘基线、T5.2 结论与流式实测（2026-12-17）

机器除 NVMe `C:`（ZHITAI Ti600）外，Disk 0 为 `TOSHIBA HDWD130` 3 TB SATA 机械盘，分区 `D:`/`E:`。测试目录 `D:\build\findx2-hdd-bench\d20k`（20,000 个空文件）与 `d100k`（100,000 个空文件），跑完已删除。
拆解命令：`FINDX_BENCH_DIR=<dir> cargo test -p findx2-gui-native --lib manual_list_breakdown -- --ignored --nocapture`（debug；打印 canonicalize / read_dir names / read_dir+meta / list_with_hidden / 盘型）。

### T5.1 HDD 基线（debug，冷/热差异极大）

| 目录 | 口径 | 第 0 轮（冷） | 热缓存 |
| --- | --- | --- | --- |
| `d20k`（20,000） | `bench::run` 全链路 | 527.8 ms | 25.1 / 24.8 ms |
| `d20k` | read_dir 仅取 names | 7,456 ms | 7.2 ms |
| `d20k` | read_dir + 逐项 meta | — | 5.9–7.5 ms |
| `d100k`（100,000） | `bench::run` 全链路 | 9,185 ms | 127.9 / 156.8 ms |
| `d100k` | read_dir 仅取 names | 19,332 ms | 35.7–40.3 ms |
| `d100k` | read_dir + 逐项 meta | — | 31.0–36.1 ms |
| `d100k` | list_with_hidden（debug） | — | 147–160 ms |

- 冷态耗时几乎全在 NTFS 大目录索引的首次扫描/寻道（仅 `read_dir` 取名字就要 7–19 s），不是逐项 `metadata` 的额外开销；热态 HDD 100k 与 SSD 同量级。
- Release 下 `list_with_hidden`：`d100k` 91 ms、`C:\Windows\System32` 5.6 ms、`WinSxS` 44 ms。
- 盘型探测 `drive_profile::listing_profile` 实测：`C:\Windows => Ssd`、`D:\build => Hdd`、`E:\ => Hdd`（Fixed 卷经 `IOCTL_STORAGE_QUERY_PROPERTY(StorageDeviceSeekPenaltyProperty)` 判定）。

### T5.2 批量枚举快路径：实测无收益，已回退

曾实现自定义 Win32 `FindFirstFileExW(FIND_EX_INFO_BASIC + LARGE_FETCH)` 批量枚举（含等价性单测），release 对比 std `read_dir` 路径：

| 目录 | 自定义批量路径 | std `read_dir` |
| --- | --- | --- |
| `d20k` | 19.19 ms | 19.27 ms |
| `d100k` | 91.40 ms | 90.96 ms |
| `WinSxS` | 44.29 ms | 47.80 ms |
| `System32` | 5.63 ms | 5.37 ms |

结论：Rust std `read_dir` 在 Windows 上已走批量目录枚举，手写 unsafe 路径没有可测收益、只增复杂度，已完整回退，不再引入。

### T5.3 流式列举（release，`manual_stream_report`，`d100k`）

| 状态 | 首批可见 | 全量 Done | 一次性全量（热） |
| --- | --- | --- | --- |
| 冷盘（首次访问，`read_dir` 打开阻塞 ~17.5 s） | 17,487 ms（1 项） | 19,784.7 ms | — |
| 热缓存 | 2,048 项 @ 11.7 ms | 119.1 ms（111 批中的接口汇总） | 102.1 ms |

- 热态：首批 2,048 项 11.7 ms，相比等全量 102 ms 约 9 倍更早可见；debug 热态首批 12.3 ms、全量 127 ms。
- 冷态：真正阻塞的是首次 `read_dir()` 打开 10 万项大目录索引本身（17.5 s 才吐出第 1 项），流式只能把尾部 ~2.3 s 摊开，无法突破这个冷启动墙；冷盘首批真实值即 17.5 s，符合 T5.3「冷盘记实际值」。
- 触发条件：仅 `DriveKind::Hdd / Removable / Network` 或 `FINDX_STREAM_LIST=1` 强制；SSD 路径完全不走流式。`FINDX_DISABLE_STREAM_LIST=1` 可关闭。
- 网络盘：进入 UNC 前独立线程探测 + 2 s 超时（可取消），成功后流式分批；网络路径自动跳过列举后的 Shell 属性批量读取，watcher 不监听 UNC，靠 F5/窗口激活刷新。真实 SMB 共享现场验证待有可达共享环境时补做。