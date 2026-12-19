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
