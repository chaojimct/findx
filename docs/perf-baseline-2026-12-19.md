# FindX 性能基线（2026-12-19 19:53:31 +08:00）

- 索引：`D:\findx-tmp-tests\bench-fixture\index.bin`
- 可执行文件：`D:\cargo-target\findx-main\release\findx2.exe`
- 命令：`bench-search --runs 5` / `bench-load --runs 3` / `bench-content`

## 名字搜索（bench-search）

```json
{
  "dirs": 21,
  "entries": 521,
  "index": "D:\\findx-tmp-tests\\bench-fixture\\index.bin",
  "load_ms": 3.0021,
  "queries": [
    {
      "max_ms": 0.9794999999999999,
      "min_ms": 0.2619,
      "p50_ms": 0.26990000000000003,
      "p95_ms": 0.9794999999999999,
      "query": "weixin",
      "returned": 0,
      "runs": 5,
      "total": 0
    },
    {
      "max_ms": 0.3246,
      "min_ms": 0.215,
      "p50_ms": 0.2362,
      "p95_ms": 0.3246,
      "query": "jisuanqi",
      "returned": 0,
      "runs": 5,
      "total": 0
    },
    {
      "max_ms": 0.17650000000000002,
      "min_ms": 0.1305,
      "p50_ms": 0.1485,
      "p95_ms": 0.17650000000000002,
      "query": "startwith:config",
      "returned": 0,
      "runs": 5,
      "total": 0
    },
    {
      "max_ms": 0.2257,
      "min_ms": 0.1831,
      "p50_ms": 0.224,
      "p95_ms": 0.2257,
      "query": "w",
      "returned": 0,
      "runs": 5,
      "total": 0
    }
  ],
  "rss_after_load_mb": 13.05859375,
  "rss_after_search_mb": 14.80859375,
  "rss_start_mb": 11.40625
}
```

## 索引加载（bench-load）

```json
{
  "dirs": 21,
  "entries": 521,
  "index": "D:\\findx-tmp-tests\\bench-fixture\\index.bin",
  "max_ms": 3.3852,
  "median_ms": 1.8607,
  "min_ms": 1.2221,
  "rss_mb": 13.0625,
  "runs": 3
}
```

## 内容索引（bench-content）

```json
{
  "bulk": "default_on",
  "bulk_bytes": 0,
  "bulk_fallback_reasons": [
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed",
    "compressed"
  ],
  "bulk_fallbacks": 500,
  "bulk_reads": 0,
  "dedup_hits": 0,
  "docs": 500,
  "docs_per_s": 160.9439711547202,
  "elapsed_s": 3.1066712,
  "extracted": 500,
  "failed": 0,
  "index": "D:\\findx-tmp-tests\\bench-fixture\\index.bin",
  "rebuild": false,
  "rss_mb": 49.44140625,
  "skipped": 0
}
```
