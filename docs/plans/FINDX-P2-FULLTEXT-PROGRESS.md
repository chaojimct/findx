# FindX P2：全文索引轻量引擎重写进度台账

更新：2026-12-27

目标：对齐 WinShun 的全文索引形态，把全文索引从 Tantivy 全量重写为轻量 gram/指纹/映射段引擎，目标 **本机约 107 万内容文档全量重建 ≤ 3 分钟**，常驻内存保持 **300–400MB 量级**。

## 前置（已完成）

- [x] P0/P1 常驻内存治理、启动压缩持久化、内容搜索死锁修复、空闲工作集归还（`3565356`、`359100b`、`cc70c88`）。
- [x] 现有 Tantivy 内容索引在线增量 worker 保持可用（保存即搜、脏文档直读继续生效）。
- [x] 巡检定调：本文件只跟踪 P2 实现进度；服务健康/内存巡检只在 P2 验收或部署时做，不冒充 P2 进度。

## P2 工作包

- [x] **P2-1 轻量索引格式（100%）**：
  - `light.rs`：不可变段 v2（mmap 只读 + CRC32/zstd 压缩文本区 + 96-bit 指纹按 print 去重）、CJK 单字/相邻字对、ASCII 3-gram + 短词/前缀 token、`candidate_docs_for_grams`、`doc_key_at` 等。
  - `light_store.rs`：多段目录 `LightContentIndex`、原子 `light_manifest.json`（generation / segments / tombstones / live_docs）、段元数据 mmap + 有序 key 表、墓碑（删除按 segment id 隐藏、upsert 由新段胜出）、`reload`、`commit`、`optimize`（≤10 万文档并段清墓碑，大库只做 GC）、孤儿段/墓碑清理，短 ASCII 查询兜底（1–2 字节整词 token 与前缀 token）。
  - `meta.json`/`schema_version.json` 标记与旧目录检查兼容。
- [x] **P2-2 构建与抽取管线（100%，功能接入）**：
  - `ContentIndex` 改为枚举门面：新目录默认走轻量引擎，已有旧 Tantivy 目录继续由旧引擎打开（向后兼容/回退）；`FINDX_CONTENT_ENGINE=tantivy|legacy` 可在新目录强制旧引擎。
  - `build_from_plan` 抽取/排序/bulk 直读/并行入库/续建管线原样复用轻量引擎；轻量模式每 5 万篇或 30 秒 commit 一段（约 21 段/107 万篇），commit 后清空跨批 `dedupe` 表控制构建常驻，构建不再创建任何 Tantivy `IndexWriter`（消除每 writer 8 线程/1536MB 堆）。
  - `doc_count_readonly` 直接读 manifest.live_docs（不打开段）；`open_reader`/partial_content 可读轻量目录；增量 upsert/delete/commit/reload 与后台维护通过同一 `ContentIndex` 接口工作。
- [x] **P2-3 查询、摘要与迁移（100%，语义对齐）**：
  - `search_ids_mode` 支持 Exact/All/Any、`has:`/`signed:`/`encrypted:`/`old_format:`/`partial:`/`tag:`/`-tag:` 过滤与文本组合；支持只过滤无正文查询。
  - 摘要/高亮：`snippets_for_keys(_windowed)`、`all_windows_for_key`、`full_text_for_key` 直接读段内压缩文本（32MB LRU 解压文本缓存，无源文件依赖）；段内文本按唯一 print 存储（W5 去重/源文件删除语义等价）。
  - 拼音辅库：`pinyin_aux::build_aux_from_index` 支持轻量主库直接遍历有效文档文本回填，首字母/全拼/前缀/半截尾音/模糊音/连续音节校验在新引擎查询侧实现（`pinyin_walk` 全绿；同一轻量引擎，不再建 Tantivy 辅库）。
  - 迁移/回退：旧 Tantivy 目录无需转换即可继续打开；重建（删除/替换目录或 service rebuild）自动切到轻量引擎；需要回退时保留的旧目录可直接由旧引擎打开。
  - 旧索引/旧引擎路径保留，`w5_doctext_fingerprint` 按引擎分支验收；`doctext_store()` 在轻量引擎下为空壳缓存（新引擎摘要不再依赖它）。
- [ ] **P2-4 验收与上线（进行中，约 62%）**：
  - [x] 正确性：`findx2-content --lib` **113 passed / 0 failed / 1 ignored**；集成测试 `m0_roundtrip(1)`、`engine_seam(1)`、`full_pipeline(2)`、`pinyin_walk(1)`、`cancel(1)`、`w4_bulk(2 passed/1 ignored)`、`w5_doctext_fingerprint(3)` 全绿；`findx2-service` `content_index::` **13 passed**；`cargo check -p findx2-service` 0 errors。`verify-content` fixture（full_pipeline）通过。
  - [x] 引擎性能（合成基准 `crates/findx2-content/examples/p2_light_bench.rs`，release，冷启）：
    - 100 万篇 / 533MB 文本：**82.99s**（12,050 docs/s，commit 76.4s），20 段，打印 100 万，压缩文本 392.9MB，磁盘 1422.9MB（1.4GB）；进程峰值 **WorkingSet 241.5MB / Private 255.5MB**；`open_reader` 12ms；查询命中 1000 条时 6.3–12.1ms，唯一词 0.29ms。
    - 20 万篇：17.93s，峰值 WS 191.4MB / Private 216.5MB；5 万篇：3.83s。
    - 引擎本体已达到「107 万篇 ≤3 分钟 + 常驻百 MB 级」目标余量；旧 Tantivy 历史全量构建为 2h19m。
  - [x] 抽取管线 IO 优化（2026-12-27）：定位到构建期 `fingerprint_path` 对富格式/大文件把整份文件再读一遍（PDF 27GB 被读两次），且 bulk 回退时纯文本也会读两次。新增 `doctext::fingerprint_path_sampled`（≤768KiB 整读，大文件 头/中/尾各 256KiB + 长度采样），构建期不再全量二次读盘；bulk 回退的纯文本 ≤16MiB 改为一次读入同时算指纹+解码抽取。
    - 同一 1500 篇真实样本（468.4MB，D:/E:/C: 混合）：内容索引阶段墙钟 **32.0s → 6.5s**，抽取线程累计 **207.7s → 39.9s**（D: 134.9→24.4s、E: 57.3→13.0s、C: 15.5→2.5s），stat 18.3→0.9s，成功 1348 篇，入库/commit 0.0s，轻量段 19.5MB；样例整轮 build 8.6s（174.8 docs/s，含样例载入/规划）。
    - 测试：新增 `sampled_fingerprint_stable_and_sensitive_to_head_mid_tail`；`findx2-content --lib` 112 passed；`w5_doctext_fingerprint(3)`、`full_pipeline(2)`、`engine_seam(1)` 复跑通过。
  - [x] 段构建并行化 + LPT 大文件优先（2026-12-27）：
    - `LightIndexBuilder::build_parallel`：每段按连续分片最多 8 路并行做指纹/zstd/gram/局部倒排，再按分片顺序合并（print id 保持首次出现顺序，输出与串行逐字节一致，单测 `parallel_build_matches_serial_bytes` 校验）；postings 由 `BTreeMap` 改 `HashMap`，`finish` 写出前按 gram 排序并对 posting 排序去重保证二分单调性。`LightContentIndex::commit` 接入并行构建。
    - 构建批内按 size 降序（LPT）投入 rayon，避免大 PDF/大文件压在批尾拖长 barrier；service 阶段末大文件积压由升序改降序，避免 38GB 巨型文档留到最后单线程收尾。
    - 合成基准：100 万篇 / 533MB **82.99s → 35.03s**（28,549 docs/s、commit 34.05s、20 段、压缩文本 392.9MB、磁盘 1422.9MB）；20 万篇 17.93s → **6.32–6.69s**（8 路最优，16 路反而 6.96s）；查询 12–17ms，`open_reader` 9.6ms。
    - 真实样本（生产 `pdf-worker.exe`/`pdfium.dll` 放到基准 exe 同目录后）：文档 1500 篇 613.2MB **1.6s（933 docs/s）**，成功 1237、text 48.3MB、轻量索引 21.5MB（此前 207 docs/s 的低估来自基准目录无 worker 走了慢/会 panic 的纯 Rust PDF 回退）；代码 1500 篇 29MB：冷盘 44.2s（29MB 随机读主导，批量内存索引仅 0.4s 抽取累计），热态 **0.5–1.0s（1,429–2,840 docs/s）**，text 18.3MB、索引 14.3MB、commit 0.4–0.7s。
    - 测试：`findx2-content --lib` 113 passed；`full_pipeline`/`engine_seam`/`w5_doctext_fingerprint`/`pinyin_walk` 全绿。
  - [ ] 真实全量 107 万文档重建 ≤3 分钟：**尚未达成/未完成验证**。生产候选 1,285,699 文件 73.1GB（代码/文本 1,162,242 文件 28.25GB，富文档 123,457 文件 44.90GB，其中 PDF 4,071 文件 27GB）。新发现两项主瓶颈：(1) 第一阶段代码/文本约 18GB 文本的段构建在真实代码语料上约 18MB/0.4–0.7s（单段并行后仍约 25–45MB/s），全量约 6–10 分钟量级；(2) 代码文件冷盘随机读极慢（29MB/1500 文件冷读 44s，热读 0.8s），需在 service 构建用更大范围物理局部性/顺序批量读取（LCN 默认关闭）或并行预读/缓存。未用全量实测，不能用样例外推达标。
  - [ ] 常驻服务上线验收：尚未部署新二进制到生产服务、未迁移生产索引 `D:\FindX\content`（生产仍为旧 Tantivy 索引；新二进制打开旧目录走旧引擎，不破坏现网）；待 UAC 部署 + 真实重建 + 常驻内存/搜索/拼音/脏文档/增量观察 + 回滚演练。2026-12-26 已构建 release 二进制 `D:\build\findx2-target\release\findx2-service.exe`，提权部署时 UAC 被取消/未确认，待用户在场确认后再次执行。

## 当前状态与下一步

- 当前整体：**P2 约 89%**（P2-1/2/3 完成，P2-4 验收上线约 62%）。
- 当前阻塞：真实全量重建 ≤3 分钟仍受两件事主导——代码/文本约 18GB 的段构建 CPU（当前并行后 25–45MB/s，约 6–10 分钟）以及 HDD 冷盘随机读（29MB 文件冷读 44s vs 热读 0.8s）；生产部署/重建需要 UAC 与后续全量重建窗口。
- 下次跟进：继续压缩代码段构建时间（segment 构建与抽取/落盘流水线重叠、降低每 doc 分配/哈希与 posting 合并开销，评估大文本分段索引但不得静默截断），并解决冷读局部性（service 分片内 LCN 物理序或按目录批量顺序读）；用生产 worker 实测更大规模样本；同时等待用户确认 UAC 完成部署与生产验收。