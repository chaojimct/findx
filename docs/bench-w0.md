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