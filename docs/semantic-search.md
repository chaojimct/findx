# FindX 语义搜索（X11）

默认关闭，必须显式开启。

## 本地后端（零网络）

```
findx2 semantic-index --index C:\idx\index.bin --backend local
findx2 semantic-search --index C:\idx\index.bin --query "项目计划" --enable-semantic --json
```

索引写入 `<index>.semantic.json`，对 `txt/md/log/rs/json/...` 等文本文件抽取前 64 KiB 内容做词与 CJK 单字/二元组哈希向量（128 维、L2 归一化），余弦相似度排序。

## 云后端（OpenAI 兼容 embeddings）

```
set FINDX_SEMANTIC_API_KEY=sk-...
findx2 semantic-index --index C:\idx\index.bin --backend cloud --endpoint https://api.example.com/v1/embeddings --estimate-only
findx2 semantic-index --index C:\idx\index.bin --backend cloud --endpoint https://api.example.com/v1/embeddings --confirm-cost
```

- 发送前先输出字符数、估算 token 与费用（`--usd-per-mchar` 可调单价）；未带 `--confirm-cost` 不发送。
- 查询同样按 `--backend cloud --endpoint ... --confirm-cost` 发送 query 并计费。

## 输出标记

JSON 命中含 `"semantic": true` 与 `"match": "semantic"`；文本输出前缀 `[语义命中]`。