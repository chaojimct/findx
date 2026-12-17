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