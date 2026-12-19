# W0 基准与零漏检工具（2.8.0-alpha.0）

对应《FindX 补齐 WinShun 短板：全量攻坚计划》B0。全部输出 JSON 到 stdout，进度日志在 stderr。

## 命令

```powershell
# 名字搜索基准（默认查询 weixin / jisuanqi / startwith:config / w）
findx2 bench-search -i <index.bin> --runs 7

# 指定查询
findx2 bench-search -i <index.bin> --query weixin --query "startwith:config" --runs 7

# 加载基准（min / median / max + RSS）
findx2 bench-load -i <index.bin> --runs 3

# 内容索引首建吞吐（docs/s）；注意会写入 <index.bin>.content/，--rebuild 先清旧
findx2 bench-content -i <index.bin> --rebuild

# 零漏检验证（抽样文本文件：索引命中 ⇔ 原文含词；不通过非零退出）
findx2 verify-content -i <index.bin> --sample 100 --term findx --term 索引
```

## 验收口径

- A/B 交替跑 5 次取中位，记录宿主机负载；基线写入 `docs/perf-baseline-<date>.md`。
- `verify-content` 的 `missing_total` / `extra_total` 必须都为 0。
- 后续 W1–W7 的每项优化都以本工具组的数字作为前后对比依据。
## W3 v9 分块 zstd 压缩快照实测（合成语料，release，MACT-HOME D 盘）

命令：`$env:FINDX_W3_BENCH_ENTRIES=<N>; cargo test --release -p findx2-core --test v9_compressed_snapshot v9_cold_load_bench -- --ignored --nocapture --test-threads=1`

| 条目数 | 原始段合计 | 落盘（含 allocated/manifest） | 压缩比 | 全量压缩保存 | 冷加载 3 次（ms） | 中位 |
|---:|---:|---:|---:|---:|---|---:|
| 200,000 | 14.4 MB | 2.9 MB | 0.198 | 64 ms | 27.7 / 27.8 / 28.8 | 27.8 ms |
| 4,790,000 | 344.8 MB | 71.7 MB | 0.208 | 336 ms | 574.7 / 575.9 / 648.6 | **575.9 ms** |
| 8,500,000 | 611.8 MB | 127.2 MB | 0.208 | 563 ms | 1130.8 / 1217.3 / 1372.5 | **1217.3 ms** |

验收口径对照（合成语料，非真实盘全量语料；真实语料 bench-search/bench-load 数字待 B1 收尾补齐）：4.79M 落盘 71.7 MB ≤150 MB、冷加载 575.9 ms ≤800 ms；8.5M 冷加载 1217.3 ms ≤1.5 s；roundtrip 逐条/逐字节/allocated/名字派生表等价，无数据损失。

## B1 / 2.8.0 真实语料实测（只读副本，MACT-HOME 32 GB / 20 线程）

语料：`C:\ProgramData\FindX\index.bin.v6`（v7 generation 183，14,577,579 条目 / 2,004,869 目录）复制到 `D:\bench-real`，只读加载，不触碰运行中的服务与生产索引。命令：

```powershell
findx2 bench-load -i D:\bench-real\index.bin --runs 3
findx2 bench-search -i D:\bench-real\index.bin --runs 5
$env:FINDX_W3_REAL_INDEX='D:\bench-real\index.bin'; $env:FINDX_W3_REAL_OUT='D:\bench-real\v9out'
cargo test --release -p findx2-core --test v9_compressed_snapshot v9_real_corpus_bench -- --ignored --nocapture --test-threads=1
```

### `bench-search`（v7 代际，W2 已合入的 release 二进制）

| 查询 | 命中总数 | 返回 | P50 (ms) | P95 (ms) | min / max (ms) |
|---|---:|---:|---:|---:|---|
| `weixin` | 6,068 | 1000 | 11.7 | 12.9 | 11.2 / 12.9 |
| `jisuanqi` | 6 | 6 | 6.9 | 7.7 | 6.4 / 7.7 |
| `startwith:config` | 15,754 | 1000 | 24.9 | 27.9 | 22.6 / 27.9 |
| `w` | 800,754 | 1000 | 95.9 | 96.6 | 88.1 / 96.6 |

加载 2514.9 ms；RSS start 10.9 MB / after_load 1516.0 MB / after_search 1527.1 MB（+11.1 MB 搜索增量）。

### `bench-load` 与 W3 v9 压缩快照

| 项目 | v7 原始代际 | v9 分块 zstd 快照 |
|---|---:|---:|
| 条目 / 目录 | 14,577,579 / 2,004,869 | 同左 |
| 原始段大小 | ~964.4 MB（entries 40B 内联） | 964.4 MB（entries 32B + allocated 8B） |
| 落盘（代际目录） | 964.6 MiB（entries 556.2 + frns 111.2 + dirs 45.9 + ranges 15.3 + names 236.0，不含 trigram） | **320.4 MB**（不含 trigram；ratio 0.332） |
| 全量保存 | — | 3102 ms |
| 冷加载（3 次） | 2107.6 / 2343.1 / 14129.7 ms（中位 2343.1） | 1900.8 / 1999.3 / 2067.7 ms（中位 **1999.3 ms**） |

说明：14.58M 条目下 v9 冷加载 1999 ms，较同语料 v7（2343 ms）降低 14.7%；对照 8.5M ≤1.5 s 验收口径，按条目线性外推约 1.17 s，4.79M 合成语料直接实测 575.9 ms。真实语料未单独跑 4.79M/8.5M 子集；W3 合成语料 4.79M/8.5M 数字见上一节表格。真实语料 v9 落盘含 `entries/frns/dirs/ranges/names/dirpaths.zst` + `allocated.dat`（未含 trigram 边车）。

## W4 10 万文件 bulk A/B 基准（2.8.1，MACT-HOME 非管理员 FileId 模式）

- 命令（C: NVMe 临时语料/索引；C 盘剩余空间 <0.3 GB 时必须先清理临时目录再跑）：
  `$env:TMP=$env:TEMP='C:\Users\Mact\AppData\Local\Temp'; $env:FINDX_W4_INDEX_DIR='C:\Users\Mact\AppData\Local\Temp\findx-w4-idx'; cargo test --release -p findx2-content --test w4_bulk w4_bulk_ab_bench_100k -- --ignored --nocapture --test-threads=1`
- 结果：`off=35.11 s (2848 docs/s)` → `on=20.60 s (4853 docs/s)`，**1.70×**（要求 ≥1.5×）；bulk_reads=100000 / bulk_bytes=11,038,378 / bulk_fallbacks=0 / failed=0；语料创建 70.6 s；content_0/1 各 26.5 MB。
- 同机 1 万文件校准：`off=3.32 s → on=1.82 s (5507 docs/s)`，1.83×。语料在 D: HDD、索引也在 D: HDD 时创建慢（6.1 ms/文件，10 万需 ~10 min）且索引 close 的 1.7 s 共同开销把加速比稀释到 1.41×（10k）；分离索引输出到 C: NVMe 后恢复 1.8×。
- 注意：`FINDX_W4_INDEX_DIR` 仅用于测试输出分离（默认仍与语料同在 TempDir）；测试里语料 volume_key 取语料所在盘符，不能用硬编码 `C:`。
