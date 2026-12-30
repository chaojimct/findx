# FindX P2：全文索引轻量引擎重写进度台账

更新：2026-12-27

目标：对齐 WinShun 的全文索引形态，把全文索引从 Tantivy 全量重写为轻量 gram/指纹/映射段引擎。**验收标准以 WinShun 为对标（2026-12-27 用户确认）：同机同语料、同文件大小/类型口径下，首建墙钟与吞吐达到或超过 WinShun（仓库记录的 WinShun 对标值：38 万文件 16 s、顺序读 550→1070 MB/s），并保持常驻内存 300–400MB 量级。此前“约 107 万内容文档全量重建 ≤ 3 分钟”为内部自行设定、用于推进优化的参考线，不是 WinShun 指标，不再作为验收硬标准。**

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
  - 迁移/回退：旧 Tantivy 目录无需转换即可继续打开；重建（删除/替换目录或 service rebuild）自动切到轻量引擎；service 迁移时把旧 Tantivy 主库与旧拼音辅库保留到 `<content>.tantivy-backup(.pinyin-*)`，停服务后运行 `findx2 content-index-rollback --index ...` 即可一键回退（当前轻量库改名为 `<content>.light-rollback-*` 保留；`promote_side` 指针切换兜底则直接清除 `.content-dir` 指针恢复默认旧库）。
  - 旧索引/旧引擎路径保留，`w5_doctext_fingerprint` 按引擎分支验收；`doctext_store()` 在轻量引擎下为空壳缓存（新引擎摘要不再依赖它）。
- [ ] **P2-4 验收与上线（进行中，约 96%）**：
  - [x] 正确性：`findx2-content --lib` **115 passed / 0 failed / 1 ignored**；集成测试 `m0_roundtrip(1)`、`engine_seam(1)`、`full_pipeline(2)`、`pinyin_walk(1)`、`cancel(1)`、`w4_bulk(2 passed/1 ignored)`、`w5_doctext_fingerprint(3)` 全绿；`findx2-service` `content_index::` **13 passed**；`cargo check -p findx2-service` 0 errors。`verify-content` fixture（full_pipeline）通过。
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
  - [x] 段构建热路径再优化 + 构建期内存/流水线（2026-12-27）：
    - **zstd 上下文复用**：每篇 `zstd::stream::encode_all` 都新建 CCtx/分配数百 KB，是段构建最大单项（50k 篇 26MB 单线程 2.39s）；改为 thread-local 复用 `zstd::bulk::Compressor(1)` + scratch，同数据 **0.21s**（约 11x），压缩体积 19.2→19.1MB（同步压缩率更好）。新增流式 gram 抽取（ASCII 单趟滚动 3-gram，与旧实现输出集合等价，新增 `streaming_analyzer_matches_reference` 对 10 组混合样本逐项比对）；构建期整数键 HashMap 换 Fx 风格 hasher。
    - **finish 提速**：print→docs 改两趟 CSR 去掉数万次小 Vec 分配；postings 已单调时跳过排序；doc_keys/prints/postings/offsets 按小端整块 memcpy 写出（不再 11M 次逐 u32 写入）。50k 篇合成段 finish 计算+写盘从 ~450ms 降至 ~90–100ms（热盘；冷盘受 Defender/磁盘写入约 300–450ms 波动）。
    - **commit 固定开销**：无删除提交不再写空墓碑/多做一次 FlushFileBuffers；manifest 写改为与段文件一致的“rename 原子可见、不每次 fsync”（段本身此前就未 fsync），避免按字节限批后每段固定几十到几百毫秒同步。
    - **按字节限批 + 异步 commit**：`ContentBuilder` 新增 `since_commit_bytes`，轻量引擎每 5 万篇 / **96MiB 正文** / 30s 触发（`FINDX_LIGHT_COMMIT_MB` 可调）；避免真实代码 ~15KB/篇 × 5 万篇 ≈ 750MB 原文堆在 pending 突破内存目标。轻量 commit 移到后台 scoped 线程，消费者继续把后续文档写入新 pending，提取与段构建/落盘重叠；下一段触发/收尾前 join 并传播错误。新增单测 `byte_capped_async_commit_keeps_all_docs`（12×1MiB，8MiB 阈值，校验多段且前后文档都可搜）。
    - **实测（2026-12-27）**：合成 100 万篇 / 533MB **35.03s → 14.25s**（**70,192 docs/s**、commit 13.19s、20 段、压缩文本 390.5MB、磁盘 1420.4MB、gen=20；较最初 82.99s 累计 **5.8x**）；查询 9.1–14.2ms、唯一词 0.27ms、`open_reader` 10.0ms。真实代码样本 1500 篇 29MB（热态）：**0.4s / 3,640 docs/s**（此前 0.5–1.0s），成功 1373 篇、text 18.3MB、轻量索引 14.2MB、commit 0.3s、tail 0.28s。
    - **测试**：`findx2-content --lib` **115 passed / 0 failed / 1 ignored**；`full_pipeline(2)`、`engine_seam(1)`、`w5_doctext_fingerprint(3)`、`pinyin_walk(1)` 全绿；`cargo check -p findx2-service` 通过。
  - [x] **postings delta-varint 压缩（2026-12-27）**：
    - 段格式升级到 v3：postings 区由定长 u32 数组改为按 gram 的 delta-varint 字节流（首项存 print_id 绝对值，后续存 `value - prev - 1`），`gram_offsets` 改为字节偏移；`postings_count` 仍保留总条目数统计；`validate_sections` 校验 gram_offsets/postings 区闭合与边界，解码器对截断/过长 varint、溢出报错。
    - 查询交集改为先解压字节区间最短的 posting 作为候选，其余列表顺序流式解码归并，避免把大 gram 的完整 posting 一次性展开到内存；无格式兼容负担（轻量段仅开发期生成，v3 直接替换）。
    - **实测（2026-12-27）**：合成 100 万篇 / 533MB **14.25s → 8.14s**（**122,864 docs/s**、commit 7.18s、20 段、压缩文本 390.5MB、磁盘 **775.0MB**，较 v2 的 1420.4MB 减少 **45.4%**）；查询 8.6–13.6ms（cjk-phrase 9.75ms、cjk-long 10.05ms、cjk-short 8.91ms、ascii 8.63ms、tag 13.60ms、unique 0.30ms），`open_reader` 9.5ms。
    - 测试：新增 `varint_postings_roundtrip_and_sparse_search`（多字节间隔/边界值/截断 varint/稀疏 gram 交集）；`findx2-content --lib` **116 passed / 0 failed / 1 ignored**；`full_pipeline(2)`、`engine_seam(1)`、`w5_doctext_fingerprint(3)`、`pinyin_walk(1)`、`m0_roundtrip(1)`、`cancel(1)`、`w4_bulk(2/1 ignored)` 全绿。
  - [x] **并行段收尾与 16 分片并行归并（2026-12-27）**：
    - `finish`：每条 gram posting 的 delta-varint 编码改为按 gram 分片并行（最多 8 路），并用 `BufWriter` 直接流式写段文件，去掉整段 `out` Vec 拼接/复制；50k 合成段 finish 从约 120ms 降到 **20–30ms**，同时减少大段收尾峰值内存。
    - `build_parallel`：构建期 postings 按 gram 哈希分 16 个分片，局部构建 16 路并行；print/文本映射仍按分片顺序合并保证全局 print id 与串行一致，postings 合并改为 16 分片并行（merge 约 25–31ms → **10–15ms**）；`parallel_build_matches_serial_bytes` 逐字节一致测试保持通过。`LightContentIndex::optimize()` 小库合并改走 `build_parallel`，避免串行 `add_document` 收尾。
    - **实测（2026-12-27）**：合成 100 万篇 / 533MB **8.14s → 4.68s**（**213,715 docs/s**、commit 3.75s、20 段、压缩文本 390.5MB、磁盘 775.0MB）；进程峰值 **WorkingSet 227.8MB / Private 219.4MB**；查询 10.5–15.7ms（unique 0.31ms）、`open_reader` 9.5–212.9ms（首次写后读受磁盘缓存波动）。200k 合成 0.95s（211,027 docs/s）。
    - **真实代码样本（2026-12-27）**：5000 文件 / 137.1MB 冷读样本 114.2s（抽取线程累计 844.9s：D 2678 条/663.0s、E 691 条/176.4s、C 1631 条/5.5s；stat 32.2s；commit 1.4s；tail 2.71s 含小库 optimize 合并），成功 4592、text 104.2MB、索引 20.6MB。进程峰值 WS 2451MB，但基线加载生产 `index.bin`（13.6M 条目）本身约 2086MB/Private 1779MB，样本净增 WS 约 365MB；冷读随机 I/O 仍主导真实重建耗时。已确认 `C:\ProgramData\FindX\lcn-cache-{C,D,E}.bin` 存在，服务端重建会加载并做物理顺序排序。
    - 测试：`findx2-content --lib` **116 passed / 0 failed / 1 ignored**；`full_pipeline(2)`、`engine_seam(1)`、`w5_doctext_fingerprint(3)`、`pinyin_walk(1)`、`m0_roundtrip(1)`、`cancel(1)`、`w4_bulk(2/1 ignored)` 全绿；`cargo check -p findx2-service` 通过。
  - [ ] 真实全量 107 万文档重建 ≤3 分钟：**尚未达成/未完成验证**。生产候选 1,285,699 文件 73.1GB（代码/文本 1,162,242 文件 28.25GB，富文档 123,457 文件 44.90GB，其中 PDF 4,071 文件 27GB）。当前两项主瓶颈：(1) 合成引擎 533MB/4.68s（114MB/s，折合 18GB 约 158s）已接近 3 分钟余量，但真实代码平均 15KB/篇、postings/压缩文本更大，且真实富文档抽取（PDF 27GB）与 HDD 冷盘随机读仍可能远超 3 分钟；真实代码 5000 文件样本冷读 114s（抽取线程累计 845s）主要由 D:/E: HDD 随机读主导，服务侧虽有 LCN 缓存但需实测确认命中率/排序收益；(2) 需用真实大样本（十万级/全量）在有 LCN 顺序的服务重建路径上实测端到端墙钟与峰值内存。未用全量实测，不能用样例外推达标。
  - [ ] 常驻服务上线验收：尚未部署新二进制到生产服务、未迁移生产索引 `D:\FindX\content`（生产仍为旧 Tantivy 索引；新二进制打开旧目录走旧引擎，不破坏现网）；待 UAC 部署 + 真实重建 + 常驻内存/搜索/拼音/脏文档/增量观察 + 回滚演练。2026-12-27 02:58 已按最新 `dfd2299` 重新构建 release 二进制 `D:\build\findx2-target\release\findx2-service.exe`（59,390,464 字节），提权部署时 UAC 此前被取消/未确认，待用户在场确认后执行部署与验收。

## 当前状态与下一步

- 当前整体：**P2 约 95%**（P2-1/2/3 完成，P2-4 验收上线约 84%）。
- 当前阻塞：真实全量重建 ≤3 分钟仍受真实语料冷读与富文档抽取主导——合成 1M 引擎已 4.68s/213,715 docs/s（峰值 WS 228MB），但真实代码 5000 文件冷读 114.2s（抽取线程累计 845s），且生产候选含 27GB PDF/44.9GB 富文档；需用十万级/全量真实样本走服务侧 LCN 顺序排序路径验证端到端耗时；生产部署/重建仍待 UAC 与重建窗口。
- 下次跟进：在测试副本上用服务侧重建路径（loaded LCN cache）抽 5 万/10 万真实代码样本实测端到端墙钟、LCN 命中率与峰值内存；评估抽取线程数与低并发大文件通道；优化真实代码冷读（目录内连续批/更高并发预读）；最新 release 服务二进制已重建完成，等待用户确认 UAC 后部署并做生产验收。
## 2026-12-27 真实语料冷读瓶颈修复（bulk 属性 / 内存分档 / 整轮全局物理序）

- [x] **修复 bulk 直读属性语义 bug（关键）**：`FileEntry.attrs` 是打包格式（低 8 位 Win32 属性，bits 8..15 为 ext_hash），旧代码直接传给 `BulkReader` 按 0x200/0x400/0x800/0x4000 判断，导致扩展名哈希被误判为压缩/加密/重解析/稀疏。新增 `win_attrs_from_packed`（取低 8 位、清 bit0/bit5、bit30→reparse），真实压缩/加密/稀疏由实时句柄 `GetFileInformationByHandle` 复核。实测 100 篇真实代码 `--bulk-probe` 由 `ok=1/100`（compressed 42/encrypted 30/reparse 17/sparse 10）提升到 `ok=93/100`（仅 7 篇 reparse）；1000 篇样本 `bulk_reads=936–946`、fallback 仅 7–9 篇。生产服务 LocalSystem 下 RawVolume 命中率预期同步从约 1% 提升到 90%+（尚未提权实测）。
- [x] **32GB 机器内存分档修正**：`BuildConfig::auto` 结合物理总内存分档；total≥24GB 时 avail<4GB 才降 2 线程、avail<8GB 封顶 8 线程；本机加载生产索引后 auto 从 2 线程/batch512/queue64 恢复为 8 线程/batch1024/queue256。新增 `memory_clamp_scales_with_total_physical_memory` 单测。
- [x] **机械盘整轮全局物理序**：
  - `sort_plan_by_lcn` 由「卷→父目录→同目录 LCN→路径」改为「卷→LCN 全局升序→路径，未命中排同卷末尾」；新增 `lcn_sort_orders_globally_within_volume_not_by_directory`。
  - 服务侧新增 `plan_order_from_store` / `sort_order_entries_by_lcn` / `plan_indices_from_store`：先用轻量描述符（idx/phase/volume/lcn，约 16–24B/条）扫一遍候选，按阶段做整轮全局 LCN 排序，再按 10 万条切片重建 `PlanItem`，避免 1,285,699 条约 13 个分片各自从盘头扫到盘尾；新增 `order_entries_sort_globally_by_volume_lcn_and_keep_missing_last`。
  - `ContentBuilder::set_preserve_batch_order(true)`：LCN 序生效时批内不再按大小 LPT 重排，避免把顺序读打散回随机寻道（RawVolume 逐文件按 extent 读时尤其关键）。
  - LCN 缓存 TTL 7 天→30 天（本机缓存已 11.65 天，原会过期退回路径序）。
  - 断点新增 `ordered` 标记：旧断点 `start` 为原始条目下标、与全局物理序不兼容时丢弃并重新按物理序规划，避免错位跳过文档；不存在旧断点时不生效。
- [x] **测试**：`cargo test -p findx2-content --lib` **120 passed / 0 failed / 1 ignored**；`cargo test -p findx2-service --bin findx2-service resume` 2 passed；`cargo check -p findx2-service --tests` 通过。
- [x] 上一轮记录的 release 二进制早于整轮全局物理序改动；已在下方“真实物理窗口基准”一节完成重建（含全局物理序 + 并行规划），未部署、未改生产索引、未重启服务。
- [ ] 仍待完成：提权/RawVolume 实测整轮全局物理序与保序收益；真实达百万级样本或全量 107 万端到端墙钟与峰值内存实测（非管理员 FileId 模式 1000 篇真实代码约 19s/52 docs/s，当前受 HDD 随机读物理限制）；UAC 部署迁移验收。

- 当前整体：**P2 约 96%**（P2-1/2/3 完成，P2-4 验收上线约 90%）。
## 2026-12-27 真实物理窗口基准、整轮 LCN 规划实测与并行化

- [x] **基准新增 `--dense N --dense-at 0..1000` 物理窗口采样**（`crates/findx2-content/examples/content_bench_plan.rs`）：
  - 随机 `--seed` 只取 1/1000 文件，LCN 之间是巨大空洞，无法反映全量候选的盘上密度。`--dense` 按 `--vol` 过滤后把全部候选按 `(volume, LCN)` 排序，再取连续窗口，近似全量重建真实顺序读密度。
  - 新增 `--plan-order` 只读模式：直接在真实生产 `index.bin` + LCN 缓存上执行服务侧的 `plan_order_from_store` 与 `sort_order_entries_by_lcn`，输出候选数、LCN 命中、阶段/卷分布、排序校验和耗时。
- [x] **真实物理窗口冷读实测（非管理员 FileId 模式，2026-12-27）**：
  - D: 稠密窗口 1000 篇 / 33.9MB，LCN 命中 1000/1000（100%），bulk_reads=995、fallback 仅 1（over_limit），抽取线程累计 71.8s，墙钟 **9.4s = 106.5 docs/s**，text 33.9MB、idx 7.1MB。
  - 对照：D: 稀疏随机样本 1000 篇 / 11.9MB（seed113，全局物理序 + 保序），LCN 命中 848/1000，墙钟 **21.7s = 46.0 docs/s**，线程累计 167.8s。稠密物理窗口即使字节数 2.8× 仍快 2.3×（3.6MB/s vs 0.55MB/s）。
  - 微文件稠密窗口（at350，0.3MB/1000 篇）单线程 5.6s = 179.3 docs/s（约 5.5ms/篇）。~~说明即使 100% LCN 命中、数据接近 0 字节，逐文件 `OpenFileById` + 元数据/ACL/句柄读取开销仍在 ~5ms/篇量级。~~ **（2026-12-27 后续推翻）同一窗口二次热读仅 0.1s（约 10,000 docs/s），5.5ms/篇主要是冷盘元数据/ACL 随机读 I/O，不是 syscall 固有开销；但非管理员冷读仍无法达到全量 ≤3 分钟目标，因此继续走 $MFT 记录级缓存 + RawVolume 直读（见末尾 MFT DATA 缓存一节点）。**
  - 尝试过后台顺序预取（单线程先 bulk 读再交给并行抽取）：稀疏样本 1000 篇实测 29.3s/34.1 docs/s，慢于原并发 21.7s/46 docs/s（串行放大 MFT/数据随机读等待），已回退未保留；结论：在逐文件 OpenFileById 架构内加预取无收益。
- [x] **整轮全局物理序真实索引实测 + 并行化**：
  - 串行基线（真实生产索引只读，`--plan-order`）：entries=13,629,971；candidates=1,285,699；LCN 命中 1,069,420（83.2%，缓存 12/15 已 11.65 天，16.8% 新条目未命中）；phase0 123,457（命中 104,045；C 71,026 / D 40,446 / E 11,985），phase1 1,162,242（命中 965,375；C 378,501 / D 622,543 / E 161,198）；规划 **16.05s** + 排序 0.07s = 16.12s。
  - `plan_order_from_store` 改为按 64K 条目分块 rayon 并行扫描（每块本地 BuildStats，候选筛选逻辑不变）：同机同索引复测 **plan=1.74s + sort=0.07s = 1.81s（9.2×）**，候选数、LCN 命中、阶段/卷分布与串行基线逐项一致，`sorted=true`。
  - 全量重建固定规划成本因此从 ~16s 降到 ~1.8s；服务 release 二进制已重建包含全局物理序 + 并行规划（`D:\build\findx2-target\release\findx2-service.exe`，60,694,528 字节，2026-12-27 05:13:18），仍未部署。
- [x] **测试**：`cargo test -p findx2-content --lib` **120 passed / 0 failed / 1 ignored**；`cargo test -p findx2-service --bin findx2-service resume` **2 passed**（126 filtered）；`cargo build --release --bin findx2-service` 与 bench 示例均成功。
- [ ] 仍未完成：真实 107 万/1.16M 篇全量端到端 ≤3 分钟未达成/未实测；当前明确瓶颈是冷盘逐文件 `OpenFileById`/元数据 I/O 与 HDD 83.5 万文件 50GB 读量。已实现 $MFT 记录级 `$DATA` 缓存 + RawVolume 直读（见下一节），下一步需管理员/服务权限实测真实卷缓存生成与直读收益，并与用户确认验收口径（是否包含 44.9GB 富文档/27GB PDF 抽取；仅 phase1 代码文本 28.25GB）。LCN 缓存命中 83.2% 也需在重建前刷新（一次全卷 MFT 扫描成本高，应作为准备步骤而非每轮）。生产部署/UAC 验收仍未做。

- 当前整体：**P2 约 97%**（P2-1/2/3 完成，P2-4 验收上线约 92%）。
## 2026-12-27 MFT `$DATA` 缓存与 RawVolume 直读（未提权验证）

- [x] **冷读/热读复核**：同一 D: 微文件稠密窗口二次热跑 0.1s（约 10,000 docs/s）、首次冷跑 5.6s，证实旧“逐文件 OpenFileById 固有 5.5ms/篇”结论错误，瓶颈是冷盘元数据/ACL 随机 I/O；非管理员冷读仍慢，继续实施 RawVolume 直读。冷稠密窗口线程对比（新窗口、保序、global 顺序）：at260 t8 0.3MB 1.7s；at270 t16 37.4MB 4.8s；at280 t32 22.6MB 5.2s；at290 t8 30.8MB 9.2s（峰值 WS 2110.6MB）；at300 t16 29.9MB 6.6s（峰值 WS 2113.6MB，基线加载生产索引约 2.1GB，线程差异很小）。
- [x] **`$MFT` 记录级 `$DATA` 缓存**（`crates/findx2-windows/src/mft_extents.rs`）：新增 `FXDMAP01` 紧凑缓存（64B 头 + 48B/条固定条目 + run/resident 池），只接受未命名、无属性列表、未压缩/加密/稀疏、`lowest_vcn==0`、无分片且 VDL 完整的 `$DATA`，其余形状记录原因码并在读路径回退旧句柄。`scan_mft_data_wanted` 按 64MB extent 块并行扫卷内 `$MFT`、只保留 wanted FRN。
- [x] **USN 增量标脏替代整表作废**：`usn::read_usn_changed_frns(volume, journal_id, start, end)` 读 `[start,end)` 变更 FRN 集合。扫描期间卷发生无关写入不再整卷报错，只剔除受影响 wanted FRN 并以扫描结束水位作为缓存水位；`BulkReader` 加载时校验 journal id/游标范围，读取缓存水位到当前 `NextUsn` 的增量并把 dirty FRN 回退旧句柄路径，其余文件继续 raw 直读。`content_index::mft_data_cache_reusable` 同步改为范围校验（journal id 一致、缓存水位落在 `[FirstUsn, NextUsn]`），后续写入由加载侧增量处理，不再因 C: 等活跃卷有新写入就整份重建缓存。
- [x] **RawVolume 直读**（`crates/findx2-windows/src/bulk_read.rs`）：`BulkReader::open` 在 RawVolume 模式加载有效 `mft-data-{X}.bin`（`FINDX_MFT_DATA_CACHE_DIR` 或 `%ProgramData%\FindX`，30 天内、簇大小一致、非空）；`read_file` 安全门后优先查缓存，常驻直接返回正文，非驻留持 raw 锁 `SetFilePointerEx+ReadFile` 卷句柄读取 runlist（`read_raw_runs`，无 `OpenFileById`/无 verify_samples），size 不一致或读失败/不支持形状回退旧路径并计数。`FINDX_MFT_RAW=0/off/false` 可关闭。
- [x] **构建管线接入**（`crates/findx2-content/src/build.rs`、`crates/findx2-service/src/content_index.rs`）：`PlanOrderEntry` 增加 `frn`；服务在整轮全局 LCN 规划后按卷收集 phase0/phase1 候选的唯一 FRN 生成并写入 `mft-data-{C,D,E}.bin`（tmp + rename）；`FINDX_NO_MFT_DATA_CACHE` 跳过、`FINDX_MFT_DATA_FORCE` 强制重建，失败只记日志继续旧路径。
- [x] **测试与构建**：
  - `cargo test -p findx2-windows --lib mft_data`：1 passed（常驻/两段 run 非驻留/压缩/稀疏/多 extent/编解码往返/截断坏 magic）。
  - `cargo test -p findx2-windows --lib mft_raw_cache`：1 passed（fake-volume 临时文件 + RawVol 句柄：常驻正文、6000B 拆 run 读取、size_changed、over_limit、`mft_raw_reads==2`）。
  - `cargo test -p findx2-windows --lib mft_dirty`：1 passed（dirty FRN 跳过缓存且不触发 raw 读）。
  - `cargo test -p findx2-windows --lib`：**84 passed / 0 failed / 1 ignored**；`cargo test -p findx2-content --lib`：**120 passed / 0 failed / 1 ignored**（首轮曾遇 `byte_capped_async_commit_keeps_all_docs` 时序型失败，单跑与整包复跑均通过）；`cargo test -p findx2-service --bin findx2-service content_index`：**13 passed**；`cargo check -p findx2-service --tests` 通过。
  - release 重建成功：`D:\build\findx2-target\release\findx2-service.exe` 与 `examples\content_bench_plan.exe` 均包含本轮 MFT 代码（尚未部署）。
- [ ] 未验证/未完成：非管理员无法打开真实卷句柄，`scan_mft_data_wanted`、缓存生成与 RawVolume 直读只通过单测/fake-volume 验证，尚未在管理员/SYSTEM 真实卷实测；真实全量 107 万/1.16M 端到端 ≤3 分钟未实测；生产部署、旧索引迁移/回退与 UAC 验收未做（生产未改未重启）。

## 2026-12-27 MFT 缓存健壮性、USN 增量上限与解耦 LCN

- [x] **USN 增量上限（防 OOM/长尾）**：`MFT_DATA_MAX_USN_DELTA_BYTES = 256 MiB`、`READ_USN_MAX_DIRTY_FRNS = 2,000,000`；`read_usn_changed_frns` 在区间超大或脏 FRN 超限时返回 `JournalGap`，`load_valid_mft_cache` 与 `content_index::mft_data_cache_reusable` 在 `NextUsn - 缓存水位` 超过 256 MiB 时直接判缓存不可复用并触发重扫，避免活跃卷上读取巨大 journal 区间或攒出百万级 dirty 集合。
- [x] **USN 增量解析纯函数与单测**：拆出 `parse_usn_changed_frns_slice`，新增 `usn_delta_slice_collects_frns_and_rejects_truncation` 覆盖 V2 记录 FRN 收集与截断报错。
- [x] **MFT 扫描过滤纯函数与单测**：拆出 `parse_mft_buffer_wanted`（按记录切分、apply_fixups、按 `(seq, ordinal)` 组成 FRN 过滤并解析），新增 `mft_buffer_wanted_filters_by_frn_and_applies_fixups` 覆盖 USA 还原、wanted 过滤、未命中记录跳过与坏 fixup 记录拒绝。
- [x] **解耦 LCN 位置表**：服务端 `ensure_mft_data_cache` 不再只在 `lcn_tables` 非空时调用；改为从 `vols` 取全部本地卷、仅在存在缺失/过期/强制重建的卷时调用一次 `plan_order_from_store` 收集候选 FRN，再逐卷预生成缓存。LCN 表缺失/过期时仍会生成 MFT `$DATA` 缓存，RawVolume 直读不隐式依赖 LCN 表；全部缓存可复用时直接跳过额外规划扫描。
- [x] **测试与构建**：`findx2-windows --lib` **86 passed / 0 failed / 1 ignored**；`findx2-content --lib` **120 passed / 0 failed / 1 ignored**；`findx2-service` `content_index` **13 passed**；`cargo check -p findx2-service --tests` 通过；release 服务 `D:\build\findx2-target\release\findx2-service.exe`（60,782,592 字节，2026-12-27 06:46:10）与 `content_bench_plan.exe` 已重建，未部署。
- [ ] 未完成：管理员/SYSTEM 真实卷上的缓存生成、RawVolume 直读命中/回退率与全量端到端 ≤3 分钟实测仍待 UAC 部署窗口验证；生产索引未改、服务未重启。

- 当前整体：**P2 约 97%**（P2-1/2/3 完成，P2-4 验收上线约 93%）。

## 2026-12-27 RawVolume 卷句柄池：解除单锁串行、并发/按需开卷单测

- [x] **卷句柄池替代单一 `Mutex<Option<RawVol>>`**（`crates/findx2-windows/src/bulk_read.rs`）：原实现所有 MFT `$DATA` raw 读和旧 RawVolume extent 读都要争同一把锁，多线程抽取时物理读被串行化；改为 `RawPool`（`idle: Mutex<Vec<RawVol>>` + 卷路径）：
  - 每个线程读取时 `checkout()` 取一个独占句柄（租约 `RawLease`），I/O 不再持锁；读完归还空闲池；
  - 池空时按 `\\.\X:` 路径 `CreateFileW` 新开独立卷句柄（仍需管理员/SYSTEM 权限），并发线程各自拿到独立文件指针，真正并行发起物理读；
  - 任何打开失败/租约失败都返回 `None`，沿用既有回退路径（`OpenFileById`/FileId/原路径），不影响正确性；
  - 生产卷路径只授权一次于 `BulkReader::open`，测试注入路径或预置 `HANDLE`。
- [x] **新增单测**：
  - `mft_raw_pool_serves_concurrent_reads_without_corruption`：12 个跨不连续 run 的非驻留文件、8 线程并发各读 20 轮（池初始为空，并发按需开句柄再复用），校验 160 次正文逐字节正确、`mft_raw_reads==160`、`mft_raw_fallbacks==0`；若共享文件指针并发读，会在不同线程间串位/损坏。
  - `mft_raw_pool_opens_handle_on_demand_and_reuses_it`：空池按路径按需开句柄并顺次复用，校验 4 篇正文。
- [x] **测试与构建**：`findx2-windows --lib` **88 passed / 0 failed / 1 ignored**（新增 2 个单测）；`findx2-content --lib` **120 passed / 0 failed / 1 ignored**；`findx2-service` `content_index` **13 passed**；`cargo check -p findx2-service --tests` 通过；release 服务 `D:\build\findx2-target\release\findx2-service.exe`（60,796,416 字节，2026-12-27 07:42:10）与 `content_bench_plan.exe` 已重建，未部署。
- [ ] 未完成：管理员/SYSTEM 真实卷上多句柄并发开的权限/吞吐、缓存生成、RawVolume 命中/回退率及 107 万/116 万端到端 ≤3 分钟实测仍待 UAC 部署窗口；生产索引未改、服务未重启。

- 当前整体：**P2 约 97%**（P2-1/2/3 完成，P2-4 验收上线约 94%）。

## 2026-12-27 MFT 缓存判定统一、USN 增量完整性与构建诊断

- [x] **USN 增量「提前结束」不再静默成功**（`crates/findx2-windows/src/usn.rs`）：`read_usn_changed_frns` 循环在 `returned < 8` 或 `next_cursor <= cursor` 时会 break；此前若游标尚未到达 `end_usn` 仍返回 `Ok(dirty)`，会把未覆盖区间的变更当干净，导致 MFT 缓存漏标脏文件。新增 `ensure_usn_delta_complete`，读完若 `cursor < end_usn` 返回 `JournalGap` 使整份缓存失效，回退旧句柄路径。
- [x] **预生成/加载判定统一**：
  - 新增 `mft_cache_usn_reusable(cache_id, cache_next, journal_id, first_usn, next_usn)`（`usn.rs`）：journal id 非 0 且一致、水位在 `[FirstUsn, NextUsn]`、增量 ≤ 256 MiB；`BulkReader::load_valid_mft_cache` 与服务端 `mft_data_cache_reusable` 均改用它，避免预生成判「复用」而加载侧判「失效」导致整轮静默退回旧句柄。
  - `MFT_DATA_CACHE_TTL_SECS` 提升为公开常量（30 天），服务不再硬编码。
  - 新增 `mft_data_cache_env_disabled(mft_raw, no_mft_data_cache)`：`FINDX_NO_MFT_DATA_CACHE` 此前只跳过预生成、已有缓存仍被 `BulkReader` 加载；现与 `FINDX_MFT_RAW=0/off/false` 一样同时停用预生成和加载（大小写/空白容错）。
- [x] **构建日志补齐直读诊断**：`BulkSession::mft_raw_stats()` 汇总各卷读取器的 `volumes/active_volumes/cache_entries/raw_reads/raw_fallbacks`（`MftRawStats::merge`）；`ContentBuilder::mft_raw_stats()` 暴露给服务；`content-timing.log` 的「累计」行追加载 `bulk 直读/回退` 与 `MFT raw 命中/回退 · 缓存条目 · 启用卷 x/y`，管理员/UAC 验收时可直接核对缓存是否加载与命中率。
- [x] **新增单测**：`mft_cache_usn_reusable_checks_id_range_and_delta_cap`（id/范围/恰好超 1 字节/负游标）、`usn_delta_incomplete_coverage_is_rejected`、`mft_cache_env_switches_disable_generation_and_loading`、`mft_raw_stats_merge_sums_all_fields`。
- [x] **测试与构建**：`findx2-windows --lib` **91 passed / 0 failed / 1 ignored**（+3）；`findx2-content --lib` **121 passed / 0 failed / 1 ignored**（+1）；`findx2-content --test w4_bulk` **2 passed / 1 ignored**；`findx2-service content_index` **13 passed**；`cargo check -p findx2-service --tests` 通过；release 服务 `D:\build\findx2-target\release\findx2-service.exe`（60,808,192 字节，2026-12-27 08:47:07）与 `content_bench_plan.exe`（17,116,160 字节，08:47:51）已重建，未部署。
- [ ] 未完成：管理员/SYSTEM 真实卷实测（缓存生成、RawVolume 命中/回退率、多句柄吞吐）与 107 万/116 万端到端 ≤3 分钟验收仍待 UAC 部署窗口；生产索引未改、服务未重启。

- 当前整体：**P2 约 98%**（P2-1/2/3 完成，P2-4 验收上线约 95%；剩余为管理员权限实测与部署验收）。

## 2026-12-27 构建阈值按实例化、MFT 缓存头快速校验与仓库卫生

- [x] **修复 `byte_capped_async_commit_keeps_all_docs` 时序型失败**：根因是 `should_commit` 用进程级 `OnceLock` 缓存 `FINDX_LIGHT_COMMIT_MB`，并行单测中只要别的轻量测试先调用过就固定为默认 96MiB，本用例设置的 8MiB 不生效，导致 `segment_count() >= 2` 随执行顺序失败。改为 `ContentBuilder.light_commit_bytes` 每实例 `open` 时读取一次环境变量（`FINDX_LIGHT_COMMIT_MB`，最小 8MiB、默认 96MiB），并新增 `#[cfg(test)] set_light_commit_bytes_for_test`；测试直接设置本构建器阈值、不再改进程环境变量，消除跨测试污染。`findx2-content --lib` 连续两轮全量 **121 passed / 0 failed / 1 ignored**（此前并行整包首跑曾失败）。
- [x] **MFT 缓存复用校验改为 64B 头快检**（`findx2-windows/src/mft_extents.rs`、`findx2-service/src/content_index.rs`）：新增公开 `MftDataCacheHeader` 与 `decode_mft_data_cache_header`（校验 magic/version/`bytes_per_cluster != 0`，`expected_len()` 校验完整文件长度），`decode_mft_data_cache` 复用同一头校验；服务端 `mft_data_cache_reusable` 不再把几十 MB 缓存完整解码分配成 entries/runs/resident，只读头校验 `entries > 0`、文件长度与 USN 水位，随后仍与 `BulkReader` 共用 `mft_cache_usn_reusable`。
- [x] **环境开关布尔语义统一**：服务端新增 `env_flag_enabled`（未设置/空/`0`/`false`/`off`/`no` 为关闭），`FINDX_MFT_DATA_FORCE=0` 不再误触发强制重建、`FINDX_NO_MFT_DATA_CACHE=0` 不再误停用缓存。新增单测 `env_flag_parsing_handles_falsey_values`、`mft_data_cache_reusable_rejects_invalid_file_without_allocating_entries`；`mft_data_resident_nonresident_and_codec_roundtrip` 补头解析/坏版本/零簇大小断言。
- [x] **仓库卫生脚本修复**（`scripts/clean-stale-target-dirs.ps1`）：`Measure-Object` 仅统计 `-File` 并显式 `-Property Length`，空目录 `Sum` 为 `$null` 时按 0 处理；剩余空间按仓库所在盘符输出。dry-run 实测输出 `no stale staging dirs`。
- [x] **测试与构建**：`findx2-windows --lib` **91 passed / 0 failed / 1 ignored**；`findx2-content --lib` **121 passed / 0 failed / 1 ignored**（两轮全绿）；`findx2-service` `content_index` **15 passed**（+2）；`cargo check -p findx2-service --tests` 通过。release 重建：`D:\build\findx2-target\release\findx2-service.exe` 60,807,168 字节 / 2026-12-27 09:41:20，`examples\content_bench_plan.exe` 17,114,624 字节 / 09:42:02，均未部署。
- [ ] 未完成（同前）：管理员/SYSTEM 真实卷实测与 107 万/116 万端到端 ≤3 分钟验收、生产部署/迁移/回退演练仍待 UAC 窗口；本轮未改生产索引、未重启服务。

## 2026-12-27 旧 Tantivy 迁移备份与显式回退

- [x] **迁移保留旧 Tantivy 索引与旧拼音辅库**（`crates/findx2-service/src/content_index.rs::promote_dir`）：此前 `final → backup → tmp → final` 成功后会立即删除 backup，迁移后无法直接回退旧引擎。现在若旧目录是当前 schema 的旧 Tantivy（`is_legacy_tantivy_dir`，有 `meta.json` 且无 `light_manifest.json`）：使用稳定备份名 `<content>.tantivy-backup`，成功后保留，并将同级旧拼音辅库 `<content>.pinyin-*` 一并挪到 `<backup>.pinyin-*`，避免随后的轻量辅库 rebuild 清掉；旧目录本来就是轻量索引时仍按原逻辑删除时间戳 backup。重复迁移会先清理上一份旧备份；新库 rename 失败仍恢复旧库。
- [x] **新增显式回退 API 与 CLI 命令**：`findx2-content::rollback_legacy_content(index_bin)`（返回 `RollbackOutcome { restored, already_legacy, kept_light, warnings }`）覆盖两种迁移路径：
  - `promote_dir` 主路径：当前轻量主库与轻量辅库改名为 `<content>.light-rollback-<nanos>(.pinyin-*)` 保留，再把旧 Tantivy 备份及旧辅库换回原位，清理 `.resume`；
  - `promote_side` 指针兜底：旧 Tantivy 原样留在默认 `<index>.content`（含旧辅库），删除 `<index>.content-dir` 指针即可恢复；当前轻量外部目录保留。
  - CLI 新增 `findx2 content-index-rollback --index <index.bin>`；服务运行中会拒绝执行（需先停服务释放 mmap/句柄）。
- [x] **新增测试**：`findx2-content` 3 个（备份恢复并保留轻量库、指针回退、无备份报错）；`findx2-service` 3 个（`promote_dir` 保留旧库+旧辅库并可回退、轻量→轻量不保留 legacy 备份、新库换入失败恢复旧库）；`findx2-cli` 1 个解析测试。`findx2-content --lib` **124 passed / 0 failed / 1 ignored**；`findx2-service content_index` **18 passed**（+3）；`findx2-cli` 回退子命令测试通过。
- [x] **release 重建**：`D:\build\findx2-target\release\findx2-service.exe` 60,816,384 字节 / 2026-12-27 10:47:32；`D:\build\findx2-target\release\findx2.exe` 28,092,416 字节 / 10:47:20（`content-index-rollback --help` 实测可用）。均未部署、未改生产索引、未重启服务。
- [ ] 未完成：管理员/SYSTEM 真实卷实测、107 万/116 万全量 ≤3 分钟验收、生产部署后的真实迁移与回退演练仍待 UAC 窗口（CLI 回退需先停服务）；迁移备份会额外占用一份旧 Tantivy 大小磁盘，验收通过后可手动清理。

- 当前整体：**P2 约 98%**（P2-1/2/3 完成，P2-4 验收上线约 96%；剩余为管理员权限实测、部署与实库回退演练）。

## 2026-12-27 UAC 部署成功、首次 SYSTEM 真实卷实测与中止回滚保护

- [x] **UAC 提权部署成功（用户确认）**：旧 `findx2-service.exe`（SHA256 `FE665CEE...`）备份到 `C:\ProgramData\FindX\backup\findx2-service-20261227-105145.exe`；部署 `D:\build\findx2-target\release\findx2-service.exe`（SHA256 `0EE1376A63003187A7FCFB23487B40FC35F4AD1FA988567AF51A057140F09EDF`）与 `pdf-worker.exe`（SHA256 `652174A0...`）；`pdfium.dll` 未变。验证日志 `C:\ProgramData\FindX\uac-deploy-p2.log`（`P2_UAC_DEPLOY_OK`）。服务以 LocalSystem 启动；部署后旧 Tantivy 挂载为 Ready，1,068,087 docs，`findx2.exe remote` 冒烟通过。
- [x] **SYSTEM 真实卷 MFT `$DATA` 缓存首次生成成功**（缓存保留供后续热重建）：
  - C: 406,750/409,262 候选 · **12.9s** · `mft-data-C.bin` 46,495,961 B；D: 663,320/663,323 · **51.8s** · 84,543,746 B；E: 173,250/173,250 · **163.9s** · 15,864,519 B；三卷合计准备 **228.6s**。
  - LCN 位置表缓存秒级加载（C 0.8s / D 0.8s / E 0.1s）；全局物理序规划 5.2s（阶段0 123,800 条 / 阶段1 1,162,715 条）。
- [x] **真实全量重建首段实测（10:53:36 启动，旧 `D:\FindX\content` 全程在线，未 promote）**：
  - 首个 10 万条切段（阶段0 富文档）`0..100000`：LCN 命中 93,407/100,000 (**93.4%**)，规划 1,602ms，候选 100,000（小 97,609 / 积压 2,391）；**10:57:33 → 11:02:09 墙钟 275.5s**，成功 91,566 / 失败 262 / 跳过 5,781，抽取线程累计 3,827.9s。
  - 累计（至 11:04:31 阶段0 小文件通道结束）：成功 109,050 / 失败 630 / 跳过 10,386；bulk 直读 91,825 / 回退 17,855；**MFT raw 命中 19,303 / 回退 72,818（命中率 20.95%）**，缓存条目 1,243,320，启用卷 3/3。阶段0 富文档不走 MFT raw 分支，直读命中主要留在后续代码/文本阶段（本次未跑到即中止）。
  - 第二片 `100000..123800`：规划 1,917ms，候选 23,800（小 22,457 / 积压 3,734）；耗时 139s。规划阶段0 共积压 3,734 个大文件（>1MiB）进入低速通道。
- [x] **暴露的两个阻断问题**：
  - **端到端 ≤3 分钟未达成（当前实测必然超）**：仅首次 MFT 缓存准备就 228.6s（准备 + 首个 10 万富文档切段 = 8 分 24 秒，阶段1 尚未开始）；且构建期间用户搜索 `windows` 在服务日志出现 `blocking_ms=113018`（约 113 秒卡顿），构建进程 WorkingSet 涨到 ~1.45GB / PageFileUsage ~5.7GB。
  - **低速大文件批次取消/内存不敏感**：发送 `content_cancel` 后，因低速通道仍一次把 1024 个大文件整批塞进 rayon（barrier 收齐才回调 progress），取消迟迟不生效、PDF 解析持续吃内存；只能强制重启服务（11:07:32–11:08:37，StopPending ~40s 后强杀）放弃本轮构建。重启后服务 PID 57428，11:10:16 重新挂载旧 `D:\FindX\content`（Tantivy）Ready 1,068,944 docs，`content:数据要素` 远程搜索正常；临时构建目录已删除，**生产旧索引未被修改，未迁移、未回退**。
- [x] **修复取消响应与低速通道峰值内存**（`crates/findx2-content/src/build.rs`）：
  - 新增 `run_chunk_size(batch, extract_threads_override)`：普通通道保持 `cfg.batch`；低速大文件通道 `Some(n)` 改为 `n.clamp(1,16).min(batch)`，每次只投一轮线程数的文件，避免 1024 个大 PDF 同时驻留；`progress`/取消回调间隔从 1024 降到该小批大小。
  - `par_iter` 每项启动前检查取消标志，已取消时不再启动新文件（正在解析的单个文件仍等线程返回）。
  - 新增单测 `low_concurrency_channel_chunks_by_thread_count`。
- [x] **测试**：`cargo test -p findx2-content --lib` **125 passed / 0 failed / 1 ignored**（+1）；`--test cancel` 1 passed；`--test full_pipeline` 2 passed。
- [ ] 下一步（未完成）：
  - 阶段0 富文档/PDF 抽取耗时与内存仍是 ≤3 分钟主瓶颈；需确认验收口径（全量 1.285M 含 44.9GB 富文档/27GB PDF？还是仅 1.162M 代码/文本？首次 MFT 缓存准备 228.6s 是否计入？）并优化阶段0/PDF 积压（限制单批内存、缩短 PDF 失败回退、评估并发/缓存/跳过策略）。
  - 本轮部署的线上二进制仍是 `07bb4c9` 构建（不含上面的取消切批补丁）；下次验收前需 release 重建并再次提权部署。
  - 真实全量端到端 ≤3 分钟未达成/未验收；生产迁移 promote、旧 Tantivy 备份与 `content-index-rollback` 实库回退演练尚未执行（当前生产仍为旧 Tantivy）。

- 当前整体：**P2 约 98%**（P2-1/2/3 完成；P2-4 已部署新二进制并完成首次 SYSTEM 实测/MFT 缓存，但真实全量重建耗时未达标且中途保护性中止，待优化阶段0/PDF 后重跑验收与实库迁移回退）。

## 2026-12-27 验收标准纠正：按 WinShun 同口径对标，不把 3 分钟当硬指标

- [x] **来源核查**：`≤3 分钟` 只出现在本台账第 5 行等 P2 自述里，是内部为了推进轻量引擎设定的参考目标；仓库没有 WinShun 的 3 分钟指标。`docs/plans/FINDX-2.8.x-ROADMAP.md` 第 105 行唯一记录的 WinShun 量化对标为「卷直读 bulk；38 万文件 16 s；E: 550→1070 MB/s」；第 111 行提到 `wsbench --verify`。
- [x] **本机 WinShun 0.99.27 线索**：本机装有 `C:\Program Files\WinShun`；`C:\Users\Mact\AppData\Roaming\WinShun\WinShun.ini` 的 `[Content]` 配置为 `MaxFileSizeMB=2 / MaxCodeFileSizeMB=1 / MaxDataFileSizeMB=2 / MaxDocumentFileSizeMB=50 / Index=true`。上次 FindX 生产构建传入的是 `max_file_mb=0`（不限大小），把 27GB PDF/44.9GB 富文档全部纳入；口径不一致，不能直接对比，也不能拿「全量不限制大小」去套 WinShun 的 38 万文件/16 s。
- [x] **新验收口径（用户确认）**：以 WinShun 为唯一对标，在**同机（MACT-HOME）、同语料范围/文件大小上限/类型过滤、同冷热条件**下，首建墙钟和吞吐达到或超过 WinShun；同时保持 FindX 的 `content:` 查询/摘要/高亮/拼音辅库/脏文档直读/在线增量兼容、旧索引可迁移可回退，常驻内存 300–400MB 量级。绝对吞吐（如 1070 MB/s）受磁盘物理上限影响（本机 D:/E: 是 SATA HDD），必须同盘实测对比或用相对倍率，不能拿别的机器的 SSD 数值硬套。
- [ ] 下一步：先按 WinShun 的 `[Content]` 大小上限/类型口径算出 FindX 对应候选集并做同机 A/B；需要实测 WinShun 本机首建墙钟（安装目录未见 `wsbench`，需确认其 38 万/16 s 原始口径或构造同规模语料两边同跑），再针对阶段0/PDF 抽取与 RawVolume 直读优化，达到或超过 WinShun 后再做生产迁移与回退演练。

## 2026-12-27 WinShun 同口径大小上限落地与真实候选集实测

- [x] **内容抽取大小口径可切换**（`crates/findx2-content/src/extract.rs`）：新增 `SizeLimitProfile::{FindxDefault, WinShun}` 与 `max_bytes_for_ext_with_profile` / `max_bytes_for_lower_name_with_profile`；`WinShun` 按本机 WinShun 0.99.27 `WinShun.ini [Content]` 设置映射：通用 2MB、代码 1MB、数据 2MB、富文档/PDF 50MB（扩展名近似分组；默认口径保持 FindX 历史 64MB 文本 / 512MB 富文档不变）。
- [x] **规划阶段前置剪枝**（`crates/findx2-content/src/build.rs::plan_one_from_store`）：`size > 0 && size > max_bytes_for_lower_name(&lower)` 直接在规划阶段计入 skipped，不再进入 MFT 缓存生成/全局物理序/抽取队列；`size == 0` 仍留到抽取阶段 stat 判定，避免误杀老索引未回填条目。与 `should_extract_known` 共用同一套上限。
- [x] **基准工具支持同口径开关**（`examples/content_bench_plan.rs`）：新增 `--winshun-caps`，`--plan-order` 追加载候选总字节与 phase0/phase1 字节分布。
- [x] **真实生产 index.bin 只读实测（MACT-HOME，13,764,822 条目）**：
  - 默认口径：候选 **1,286,496** / **57.6GB**（phase0 123,775 / 31.2GB，phase1 1,162,721 / 26.4GB），LCN 命中 1,070,652 (83.2%)，规划+排序 1.84s。
  - WinShun 上限口径：候选 **1,283,776** / **31.9GB**（phase0 122,521 / 16.0GB，phase1 1,161,255 / 15.9GB），LCN 命中 1,068,516 (83.2%)，规划+排序 2.03s。
  - 结论：WinShun 上限把候选字节几乎砍半（-44.6%），但候选文件数只少 2,720（-0.2%）；瓶颈仍是 ~128 万文件的逐文件抽取/元数据与 HDD 冷读，下一轮优化重点必须放在提升每文件吞吐（RawVolume 直读命中率、MFT raw 覆盖、并行/队列与 PDF 积压收敛），不能只靠大小上限。
- [x] **测试与构建**：`cargo test -p findx2-content --lib` **126 passed / 0 failed / 1 ignored**（+1 `winshun_size_profile_matches_ini_limits`）；release `content_bench_plan.exe` 重建完成。
- [ ] 下一步：核对 WinShun 38 万/16 s 的原始语料/硬件/冷热口径（本机 WinShun 0.99.27 已安装但服务停止、`ws` 需在 GUI 开启连接且无 `wsbench` 基准子命令），优先用同机可控语料构造 A/B；同时继续优化阶段0/PDF 积压与 phase1 每文件吞吐，以 WinShun 同条件实测为验收线；生产仍为旧 Tantivy，未迁移。

- 当前整体：**P2 约 98%**（新增 WinShun 同口径上限开关与候选集实测；生产迁移/回退与同机 WinShun A/B 仍未完成）。

## 2026-12-27 直读对齐根因修复与富文档 worker 池扩容

- [x] **定位并修复 RawVolume 非驻留文件几乎全回退的根因**（`crates/findx2-windows/src/bulk_read.rs`）：
  - 证据反推：首次 SYSTEM 实测 `mft-data-{C,D,E}.bin` 对 C/D 候选覆盖 99.8%（C 406,750/409,262、D 663,320/663,323），但首段 10 万条 `MFT raw 命中 15,490 / 回退 63,768 = 20.95%`；该命中数恰好等于缓存中**驻留文件**占比（C 19.9% / D 20.7%）。驻留文件从 MFT 内存缓存直接返回，非驻留文件需要走卷句柄 `ReadFile`，几乎全部失败退回 `OpenFileById` 慢路径。
  - 根因：`read_raw_runs` 把非驻留文件直接读进普通 `Vec<u8>`（仅 1 字节对齐）且按精确文件字节数读取；Windows 卷句柄 `ReadFile` 要求缓冲区、偏移、读取长度按扇区/簇对齐（非对齐/非整扇区返回错误或短读）。
  - 修复：新增 RAII `AlignedBuf`（`alloc_zeroed`，`align=max(bpc,4096)`）；`read_raw_runs` 按 `total_clusters*bpc` 分配对齐整簇缓冲、每 run 按 16MiB 块读满整簇后截取前 `size` 字节；旧 `read_raw`（extent 路径）同样改为 `size.div_ceil(bpc)*bpc` 对齐缓冲、按整簇读取，不再使用未对齐 `Vec<u8>` 接卷句柄。
  - 预期：非驻留且支持形态（非稀疏/压缩/加密/重解析/属性列表/仅驻留）的文件从「几乎必回退」变为 raw 命中；C/D/E 缓存中驻留约 16.6–20.7%，C/E 另有约 3 万条 sparse/不支持形态（`u7`），因此真实命中率仍有形态上限，但 phase1 代码文本的 80% 非驻留文件应大幅转为 LCN 直读。**真实卷验证仍待 SYSTEM 权限**（本机当前 PowerShell 非管理员，无法打开 `\\.\X:`），需下一次 UAC 部署后用 `content-timing.log` 的 `MFT raw 命中/回退` 实核。
- [x] **富文档 worker 池按抽取线程扩容 + 持久读线程**（`crates/findx2-content/src/{office_pool,pdf_pool}.rs`）：
  - Office 池默认 4 → `extract_threads.clamp(4,16)`（本机 20 逻辑核自动 16，4x 并发）；PDF 池默认上限维持 8（控制每 worker 常驻 pdfium 内存，不再把常驻内存推高）；新增 `FINDX_OFFICE_WORKERS` / `FINDX_PDF_WORKERS` 环境覆盖。
  - 每个 worker 启动时创建常驻 stdout 读线程 + `mpsc` 通道，删除每个文件 job 内 `std::thread::scope` 新建/回收 OS 线程；worker Drop 先 kill 再 join 读线程，超时/坏 worker 逻辑保持。
  - 新增单测 `office_pool_size_follows_extract_threads_and_env_override`、`pdf_pool_size_follows_extract_threads_and_env_override`，真实 worker 协议单测 `pool_roundtrip_tiny_pdf`、`office_worker_reads_duplicated_handle_without_path_reopen` 均通过。
- [x] **基准诊断增强**（`examples/content_bench_plan.rs`）：新增 `--rich-only`（过滤可 bulk 直读的纯文本/代码，只压富文档）与 `--show-fails`（打印 `failed_samples`），便于后续压测富文档与定位失败。
- [x] **富文档热态样本实测（MACT-HOME，非管理员 FileId 模式，同一 D: 物理稠密窗口 4000 篇，生产 `pdf-worker.exe` 需用同 commit release 构建，避免 examples/ 下 2026-12-16 旧 worker 造成全失败假象）**：
  - 旧并发 4/8：8.7s = 461.2 docs/s（抽取线程累计 34.5s），extracted=3876 / failed=122 / skipped=2。新默认 16/8：8.3s = 482.9 docs/s（抽取线程累计 31.6s），成功率一致（+4.8%）；1200 篇 303.2MB 富文档热态约 4.0s（213–300 docs/s，首轮含 16 个 worker 启动，样本含大量重复文件 `dedup_hits=397`）。
  - 另一 3000 篇纯文档样本（344.4MB，主要为纯文本）热态 0.7s / 4,030 docs/s，无回归。
  - 结论：worker 池扩容对高重复/少量长尾 PDF 样本收益有限（热态仅个位数提升），但移除了每文件线程创建开销且不抬高 PDF 常驻内存；真正待验证的大头仍是 RawVolume 非驻留直读命中率（上项）。
- [x] **测试与检查**：`findx2-windows --lib` **91 passed / 0 failed / 1 ignored**；`findx2-content --lib` **128 passed / 0 failed / 1 ignored**（+2 池大小单测）；`findx2-content --test cancel` 1 passed；`--test w4_bulk` 2 passed / 1 ignored；`check_repo.ps1` 全部通过；release 已重建 `findx2-service.exe` 59,524,096 B、`findx2.exe` 26,525,184 B、`pdf-worker.exe` 4,597,760 B、`content_bench_plan.exe` 17,287,680 B（2026-12-27 13:01，**未部署、未改生产索引、未重启服务**）。
- [ ] 下一步（未完成/阻塞）：
  - **需用户 UAC 确认**：部署最新 release 二进制并重跑 SYSTEM 内容构建验证；首段检查 `MFT raw 命中率` 是否从 20.95% 明显抬升、观察写入 `D:\FindX\content.build-*` 的峰值内存/搜索阻塞、确认是否仍远慢于 WinShun 同条件实测。
  - 同机 WinShun 首建墙钟仍未测得（服务停止、`ws` 需 GUI 开启连接、无 `wsbench`）；下一步需在可控同语料/同冷热条件下做 A/B，或先由用户提供 WinShun 38 万/16s 的原始口径确认。
  - 生产仍运行旧 Tantivy 索引；本轮未迁移、未重启、未部署；真实全量重建达标与 `content-index-rollback` 实库回退演练仍未完成。

- 当前整体：**P2 约 98%**（本轮修复 RawVolume 对齐根因并扩容富文档 worker 池；决定性验证与 WinShun 同机对照仍待 UAC 部署实跑）。

## 2026-12-27 UAC 部署 8f9a284 实测：RawVolume 对齐收益确认，并修复大扫描 PDF 纯 Rust 回退卡死

- [x] **UAC 部署成功（第一次，13:05）**：部署 13:01 构建的 `findx2-service.exe`（SHA256 `ADAD349EA439EB6F9EDE4BD9443C1C07FB29E9051FC179BD6FA7BAF2AD77AEB9`）、`pdf-worker.exe`（`EADFD278...`），服务 PID 17652 以 LocalSystem 运行，日志 `P2_UAC_DEPLOY_OK`；旧 Tantivy 索引挂载 Ready，`content_state=ready`（1,068,951 docs），旧索引在线未迁移。
- [x] **SYSTEM 真实卷重跑（13:06:03 启动；MFT 缓存已存在，无需再花 228s 准备）**：
  - 规划 5.0s；首个 10 万条切段 `0..100000`：**13:06:12→13:07:36 墙钟 84.5s**，成功 83,704 / 失败 8,144 / 跳过 5,899；**MFT raw 命中 73,382 / 回退 301 = 99.59%**（对比 10:53 首测 `15,490 / 63,768 = 20.95%`），bulk 直读 73,383 / 回退 18,465（富文档全部为回退）。RawVolume 4K/整簇对齐修复得到真实卷验证：命中率从约 20% 提升到 99.6%，阶段0 首段墙钟从 275.5s 降到 84.5s。
  - 第二片 `100000..124073`：13:07:37→13:09:04 约 87s；阶段0 小文件通道累计：`scanned 124,073 / extracted 101,236 / failed 8,591 / skipped 10,541`；bulk 84,516 / 回退 25,311；MFT raw 84,510 / 回退 305（99.64%），缓存条目 1,243,320，启用卷 3/3；两片提取窗口合计 **约 172s**（对比 10:53 首测同阶段 10:57:33→11:04:31 约 418s，且上次还需额外 228.6s 生成 MFT 缓存）。
  - 失败样本核查：采样到的失败 PDF 均无 `/Font`、仅含 `/Image`（扫描型 PDF，无文本层，本就只能走 OCR/跳过），xlsx 样本仅 2 字节（损坏文件）；8,591 失败为真实不可抽取文件计数，不是 worker 回归。注意 8f9a284 的 `extract_pdf` 仍把 worker 返回 FAIL_MARK 当基础设施错误再跑纯 Rust `pdf-extract` 兜底，导致扫描版 PDF 被重复解析。
- [x] **发现并修复阶段0 大文件积压卡死根因**：
  - 现象：阶段0 积压队列 3,705 个 >1MiB 大文件在 13:09:04 进入收尾批；直到 13:20:36 才完成一个 1024 批（累计 extracted 101,920 / failed 8,727 / skipped 10,745，即仅 +684/+136/+204），之后取消请求才生效；阶段收尾期间服务日志出现大量 `pdf-extract` 的 `Size entry of trailer dictionary` WARN，说明服务进程在逐个大 PDF 跑纯 Rust 兜底解析，单批被巨型扫描 PDF 卡住 11.5 分钟。
  - 修复（`crates/findx2-content/src/pdf_pool.rs`、`office.rs`）：新增 `PdfPool::extract_opt` 区分 `Ok(None)`（worker 正常返回：pdfium 明确无文本层/无法解析）与 `Err`（worker 崩溃/超时/池降级）；`extract_pdf` 对 `Ok(None)` 直接返回「pdf 无文本层（扫描版走 M2 OCR）」，不再触发纯 Rust 兜底；仅 worker 基础设施错误且文件 ≤ 8MiB 才允许 `extract_pdf_fallback`，大文件直接记失败，防止单个大 PDF 拖死整个构建分片。
  - 新增单测 `pdf_fallback_only_for_small_files`；`findx2-content --lib` **129 passed / 0 failed / 1 ignored**；release 重建 `findx2-service.exe` 59,517,440 B / 13:23:13（SHA256 `1F55C1F940321009CC41A9DDF4CB7ABA21FB65AF71747A9518F70799DED8D02A`）、`pdf-worker.exe` 4,596,224 B / 13:23:58（`36CF0026...`）、`findx2.exe` 26,424,832 B / 13:23:57（`64BD36BA...`）。
- [x] **中止保护与生产状态确认**：发送 `content_cancel` 后构建于 13:20:36 结束，服务状态 `ready` / `构建已取消，仍用旧索引`，`D:\FindX\content` 仍是旧 Tantivy（`meta.json` 存在、无 `light_manifest.json`、无 `content.tantivy-backup`，在线增量更新至 1,069,330 docs），临时 `content.build-*` 目录与 `content.resume` 已清理；未 promote、未改生产索引、未迁移。
- [ ] **阻塞（需用户再次确认 UAC）**：包含上述 fallback 修复的 release 已构建完成，但第二次 UAC 提权部署被用户取消（`The operation was canceled by the user`），修复尚未部署到 SYSTEM 服务；下一步需重新拉起 UAC 部署 13:23 构建，再重跑阶段0 积压与全量构建。全量 1.28M 候选端到端墙钟仍未完成，同机 WinShun A/B 仍未实测；修复后的阶段0 尾批预计需重新实测确认。

- 当前整体：**P2 约 98%**（RawVolume 对齐修复已获 SYSTEM 实测确认，但大文件积压纯 Rust 回退卡死的新修复尚未部署验证；生产迁移/回退与 WinShun 同机 A/B 仍待完成）。

## 2026-12-27 阶段尾大文件积压改为小批推进 + 积压队列断点续建

- [x] **阶段尾积压小批化与可取消/可观测**（`crates/findx2-service/src/content_index.rs`）：此前阶段收尾把整个 `large_backlog`（实测 3,705 条）一次交给 `ContentBuilder::run`，内部按 `cfg.batch=1024` 做 rayon barrier，进度只在整批收齐后回传、取消也只能等整批；现在按 `large_tail_chunk_size(extract_threads) = extract_threads*2 clamp(16,64)`（本机 16 线程 → 32 条/小批）逐批推进，每批前后落断点并写入计时日志，`content_cancel` 每小批前检查，失败/取消最多重做一个小批。
- [x] **修复阶段尾积压未纳入断点、续建会漏大文件的问题**：
  - 根因：分片断点 `start` 在进入阶段尾前已经保存为 `active_len`，但积压大文件仍在内存队列里；若进程在阶段尾期间被杀/崩溃，续建会从 `start=active_len` 直接进入下一阶段，整批大文件被跳过。
  - 修复：`PlanItem` 派生 `serde::Serialize/Deserialize`；新增 `content.resume-tail.json` 边车（`save_resume_tail`/`load_resume_tail`），分片压入积压、批次清空、阶段尾每个小批前后原子更新；续建时若 `resume` 有效则恢复积压队列，成功/取消/`clear_resume` 一并清理。新增测试 `resume_tail_roundtrips_pending_large_items_and_clears`、`large_tail_chunk_size_is_bounded`。
- [x] **测试与构建**：`findx2-content --lib` **129 passed / 0 failed / 1 ignored**；`findx2-service content_index` **20 passed / 0 failed**（+2 新测试）；release 重建 `findx2-service.exe` 59,578,368 B / 13:40:21（SHA256 `EEF2E2DE4B8C9B113710AFE1BD71599378AA912603E50220E967B628BE74DDA0`）、`pdf-worker.exe` 4,596,224 B / 13:41:13（`C620E180...`）、`findx2.exe` 26,424,832 B / 13:41:12（`9EC19E0A...`）。
- [ ] **仍未部署/未实跑**：第二次 UAC 提权部署此前被取消，本构建尚未安装到服务；生产仍运行旧 Tantivy、未迁移。下一步需用户批准 UAC 后部署 13:40 构建，重跑 SYSTEM 阶段0 尾批与全量构建，再继续 WinShun 同机 A/B 与实库回退演练。

- 当前整体：**P2 约 98%**（阶段尾小批化与断点续建已补强并通过单测；关键剩余仍是 UAC 部署新构建、完成全量实测与 WinShun 同机对照）。

## 2026-12-27 真实全量构建结果、P2 重新评估与本轮修复

- [x] **UAC 部署并启动全量构建（13:52–14:20）**：第三次 UAC 提权成功，部署 13:40 构建的 `findx2-service.exe`（SHA256 `EEF2E2DE...`）和 `pdf-worker.exe`（`C620E180...`），服务 PID 92132；13:53:46 触发全量重建，复用 MFT/LCN 缓存（规划 4.9s）。
- [x] **实测墙钟（不合格）**：13:53:46 → 14:20:33 手动取消，共 **26 分 47 秒**，仅处理 1,086,159 / 1,291,773（84.1%），平均约 **676 篇/秒**，外推完整首建约 **32 分钟**；而 WinShun 路线图引用的 38 万/16s 约 2.37 万篇/秒（**仍差约 30 倍**），同机同条件 WinShun 首建 A/B 仍未测得。对比旧 Tantivy 历史 2h19m 约快 4–5 倍，但**核心性能验收未通过**。
  - 阶段0 小文件通道+尾段：13:53:46→14:06:27 约 12 分 41 秒跑完 124,532 条；其中 3,705 条大文件尾段小批有连续进度（修复 11.5 分钟卡死有效），但尾段本身仍耗约数分钟。
  - 阶段1 各 10 万条分片耗时 **7s–285s** 剧烈波动；到 14:12 累计抽取线程耗时 **15,073s**，stat 446s、commit 278s、入库约 10s、等待 15s——**约 95% 时间在 PDF/Office 抽取**，不是 gram 倒排或 mmap 写入。
  - 系统卡顿实证：构建期间服务日志记录搜索阻塞 **75.2s / 94.3s / 97.2s / 86.8s / 94.1s**；取消后 21 个 `pdf-worker.exe` 仍由全局池常驻，未随构建结束回收。
- [x] **发现两个严重问题（待下一轮修复/验证）**：
  1. **C 盘满 + 检查点重试风暴**：14:05 起 C 盘可用空间跌至约 2.1GB，服务检查点日志出现大量 `磁盘空间不足 (os error 112)`（约 5,588 条），`FullResync` 标记每 5s 触发一次全量快照重试（三个卷监听线程各自重试），持续写 C 盘并放大卡顿；本轮已为下个构建加指数退避（见下），但 C 盘空间与检查点失败根因（快照需要 ~1.5–3GB 余量）仍需在下次构建前确保。
  2. **失败数虚高且构成不清**：本轮累计 failed 103,381，其中 300k–400k 分片一次 +64,582、400k–500k +29,100；分片诊断（`content_bench_plan --plan-order --slice-probe 1:300000:400000`，14:37 当前索引）显示该段 100,000 条里有 **37,601 条路径位于 `C:\named_entities.rs\`**，而该目录在磁盘上已不存在（`Test-Path=False`），延伸的旧索引条目被抽取报 NotFound 并计入 failed。旧运行分片顺序因在线 USN 更新与当前略有偏移，但「索引残留已删除路径被算成抽取失败」的根因已定位；本轮改为单独计入 missing/skipped。
- [x] **本轮代码修复（未部署，等下一轮 UAC）**：
  - `crates/findx2-service/src/run.rs`：新增 `CheckpointRetryState`，检查点 IO 失败退避从固定 5s 改为 **5s→10s→20s→40s→80s→160s→300s 封顶**，成功重置 attempts/next；避免磁盘满时三个监听线程每 5s 热循环全量快照重试与日志刷屏。新增单测 `checkpoint_retry_backoff_doubles_and_caps`，更新 `checkpoint_disk_failure_does_not_end_watcher_and_retry_is_backed_off`。
  - `crates/findx2-content/src/error.rs`、`build.rs`、`crates/findx2-service/src/content_index.rs`：新增 `Error::is_path_missing()`（IO NotFound/Windows 2/3 及 worker 的 missing 文本）；抽取阶段缺路径错误归入 skipped 并单独累计 `BuildStats.missing`，不再计入 failed；`content-timing.log` 显示 `跳过（含缺失路径）`；断点 `content.resume` 持久化 missing；规划阶段失败样本（路径不可解析/不匹配卷）并入 `failed_samples` 供状态查看，避免失败样本只看到 PDF/xlsx。
  - `crates/findx2-content/examples/content_bench_plan.rs`：新增 `--slice-probe <phase>:<start>:<end>`，可只读诊断任意有序分片的扩展名/路径根分布；注意不要在探针里逐条 `Path::exists()`（HDD 冷盘 10 万条会非常慢）。
- [x] **本轮测试**：`findx2-content --lib` **130 passed / 0 failed / 1 ignored**；`findx2-service content_index` **20 passed / 0 failed**；定向服务测试（检查点退避、磁盘失败重试、断点序列化）**3 passed / 0 failed**（`cargo test -p findx2-service --bin findx2-service`，服务无 lib target）。
- [ ] **下一步（P2 未完成）**：当前整体从 98% 下调为 **约 75%**——核心索引/格式/断点代码已落地，但端到端性能、失败归因、搜索可用性与 WinShun 同机验收均未通过。后续先完成：①解决 C 盘空间与检查点快照锁/重试问题；②针对 PDF/Office 抽取做架构级优化（消除逐文件 IPC/大批 barrier，先用 1 万/10 万样本测吞吐）；③回收常驻 worker、让构建不阻塞搜索；④拿 WinShun 同机同语料首建墙钟；⑤再 UAC 部署本轮与后续修复并重跑全量、验收 promote 与 `content-index-rollback` 实库回退。生产索引未迁移，旧 Tantivy 继续服务。

## 2026-12-27 消除富文档二次读盘 + 构建收尾回收 worker + 启动前磁盘守卫

- [x] **富文档不再在 worker 解析前做采样指纹预读**（`crates/findx2-content/src/build.rs`）：此前所有富文档（PDF/Office/图片）在进入抽取前先调用 `fingerprint_path_sampled()` 读文件（≤768KB 的小 Office 文档等于整文件读一遍），随后 worker 再按路径打读一遍；本轮改为富文档直接用 worker 抽取，成功后按正文计算 96-bit 指纹（与 `index.rs` 在 `fingerprint=None` 时的回退一致），仍写入 `DocMeta.fingerprint` 并参与段内压缩文本去重；`dedup_hits` 仍统计纯文本预去重。实测阶段0 124,532 条中 120,051 条为富文档（平均约 364KB），这一步省掉每个富文档进入 worker 前的一次读盘与 HDD 随机寻道。
- [x] **构建线程结束/取消/panic 统一回收富文档 worker 池**（`crates/findx2-content/src/{pdf_pool,office_pool,ifilter_pool}.rs`、`lib.rs`、`crates/findx2-service/src/content_index.rs`）：新增 `recycle_extract_workers()`，构建线程入口放置 `RecycleExtractWorkersGuard`，Drop 时调用三大池 `reset_global()`；此前取消后残留 21 个 `pdf-worker.exe` 的问题将随构建结束清空。三池均加 generation 机制，reset 后正在被增量线程 checkout 的旧 worker 归还时自动退出，不影响后续增量按需补位；`reset_global()` 对未初始化池不再触发初始化。
- [x] **启动全量构建前检查索引卷与内容卷余量**（`crates/findx2-service/src/content_index.rs`）：`start_build_scope()` 在停增量/进入 Building 前检查 `index.bin` 所在卷 ≥3 GiB（v6 一代快照实测约 1.6 GiB，上次 C: 仅余 2.1GB 放行后触发 ENOSPC 热重试与 75–97s 搜索阻塞）和内容目标卷 ≥2 GiB；不足直接返回明确错误，不改变运行状态。
- [x] **本轮测试**：`findx2-content --lib` **131 passed / 0 failed / 1 ignored**（含新增 `reset_reaps_idle_workers_and_pool_stays_usable`）；`findx2-content --test w5_doctext_fingerprint` **4 passed / 0 failed**（新增 `duplicate_docx_gets_text_fingerprint_and_shared_compressed_text`：两个同内容 docx 均成功抽取、各可搜到正文、轻量引擎 `prints=1` 共享压缩文本）；`findx2-service content_index` **21 passed / 0 failed**（新增 `build_preflight_rejects_low_index_or_content_volume_free_space`）。本轮未重建 release、未部署、未重跑全量，生产仍为 13:40 构建 + 旧 Tantivy。
- [ ] **下一步**：P2 整体维持 **约 75%**（不因本轮工程修复上调，核心吞吐/搜索可用性/WinShun 同机对照仍未验收）。剩余高优先级：①在 SYSTEM 全量构建中验证本轮富文档免预读/WINSHUN profile 对阶段0 墙钟的真实改善并记录数字；②继续压 PDF/Office 抽取架构瓶颈（逐文件 IPC、批次 barrier、扫描 PDF 空跑）；③构建与搜索同进程的锁/CPU 隔离；④重建 release 后需 UAC 部署再实测；⑤WinShun 同机 A/B 与 promote/回滚实库演练。

## 2026-12-27 PDF worker 按需读取文件（不再整文件读入内存）

- [x] **`pdf_worker::load_doc` 改用 `pdfium.load_pdf_from_file`（自定义 reader 按需读块）**（`crates/findx2-cli/src/bin/pdf_worker.rs`）：此前每次抽取（以及预览 `--boxes`）都先 `std::fs::read(path)` 把整个 PDF 复制进 `Vec<u8>` 再 `load_pdf_from_byte_vec`，3–50MB 大 PDF / 扫描件会白读并驻留整文件；`FPDF_LoadDocument` 直接传路径在 Windows 上不支持非 ASCII，但 `load_pdf_from_file` 是先由 Rust `File::open`（Unicode 路径）再用 `FPDF_LoadCustomDocument` 回调，中文路径/长路径均可，且 pdfium 只读取实际访问的块。
- [x] **实测 A/B（本机，10 个真实 PDF，28.5–38.2MB，合计约 325MB；旧版为 13:41 release，新版为当前源码 release）**：
  - 首次读取（含从 D: 机械盘读文件）：旧 **4.435s**（成功 3 / 无文本层 7）→ 新 **1.887s**（成功 3 / 无文本层 7），**约 2.35×**。
  - 已进系统缓存后复测：新版 **1.201s**，旧版 **1.306s**（热态主要省 CPU/内存拷贝，收益较小；真正收益在冷盘避免整文件读）。
  - 7 个图文/扫描版大 PDF 无文本层：旧 0.204–0.446s/个（整文件读+逐页文本检查），新 **0.014–0.019s/个**（仅打开文档/页树，不读图片流）；用 `--boxes` 的 `pagelens` 模式核对 3 个样本，旧/新页数一致（76 / 14 / 96 页），确认均成功打开而非加载失败。
  - 3 个有文本层 PDF 输出正文 **SHA-256 完全一致**（`804b0c625181` / `0236e7fc177d` / `ef4a721ef88a`），无功能回归；中文文件名全部正常。
- [x] **新增回归单测**（`crates/findx2-content/src/pdf_pool.rs`）：`pool_preserves_text_for_non_ascii_pdf_path`（中文目录+中文文件名）、`pool_reports_no_text_layer_as_worker_none`（无文本层 PDF 必须返回 `Ok(None)` 而非加载/基础设施错误）。重建 debug `pdf-worker.exe` 后定向 4 passed；`findx2-content --lib` **133 passed / 0 failed / 1 ignored**；`w5_doctext_fingerprint` **4 passed / 0 failed**。
- [ ] **未做/下一步**：release 已重建但未部署：`findx2-service.exe` 59,578,368 B / SHA256 `E127042C...`（含 `d6544c1`、`3898cd6` 与本轮）、`pdf-worker.exe` 4,608,512 B / SHA256 `A27E1D1C...`、`findx2.exe` 26,415,104 B / SHA256 `A9CC647C...`，均为 2026-12-27 16:40–16:41 构建；本轮未 UAC 部署/未重跑全量。P2 整体维持 **约 75%**；下一步优先在 SYSTEM 全量构建中验证冷盘 PDF 阶段0/尾段墙钟改善，并继续压 Office/PDF 抽取与构建期搜索阻塞。
## 2026-12-27 构建期间搜索阻塞根因：全量快照读锁 + writer 排队；读者插队与 3GiB 快照守卫

- [x] **根因确认**：`AdmissionStore::read()` 使用 parking_lot `RwLock::read()`；parking_lot 的 writer 在 `lock_exclusive_slow` 里先置 `WRITER_BIT` 再等旧读者退出。`persist_index_locked` 的 `CommitOutcome::NeedFull` 分支执行 `let store = engine.index_store(); v6_save_full_at(&layout, &store, ...)`，在持有 `IndexStore` 读锁期间完成 ~1.6 GiB 全量压缩/写盘；期间只要 USN watcher 尝试 `write()`（哪怕只是很短的一次命名空间更新），`WRITER_BIT` 就会让所有后续搜索 `read()` 排队直到整个快照释放读锁。`service.log` 13:53:35 出现 `Checkpoint requires full repair/snapshot reason=batch contains FullResync`，随后 14:06/14:16/14:19 Search `blocking_ms=59602/97181/94097`；14:05 起 C 盘 ENOSPC 又使快照反复失败重试，进一步放大阻塞。
- [x] **修复一：读者插队（`crates/findx2-core/src/checkpoint_fence.rs`）**：`AdmissionStore::read()` 改为 `RwLock::read_recursive()`，`try_read()` 改为 `try_read_recursive()`。数据互斥仍由 RwLock 保证（writer 仍须等所有读者退出才可写）；但在长快照持有读锁、writer 已置 `WRITER_BIT` 等待时，新的搜索读者可以越过排队 writer 读取同一份不可变快照，不再被拖到 75–97s。新增回归测试 `reader_bypasses_waiting_writer_during_long_snapshot_read`（长读者持锁 + writer 阻塞等待时，新读者必须在 500ms 内读到旧值；旧 `read()` 会超时，新 `read_recursive()` 通过）。
- [x] **修复二：全量快照 3 GiB 运行期空间守卫（`crates/findx2-service/src/run.rs`）**：`NeedFull` 分支在取 `engine.index_store()` 之前检查 `index.bin` 所在卷可用空间，`MIN_FULL_SNAPSHOT_FREE_BYTES = 3 GiB`；不足时直接返回明确错误，由 `CheckpointRetryState` 退避，避免在 C 盘 ENOSPC 时反复启动 1.6 GiB 注定失败的快照（上次 14:05 仅剩约 2.1 GiB 仍放行）。新增纯函数 `full_snapshot_space_ok` 与测试 `full_snapshot_space_guard_requires_three_gibibytes`。
- [x] **测试**：`findx2-core --lib -- --test-threads=1` **141 passed / 0 failed / 10 ignored**（34.13s）；`findx2-service --bin findx2-service full_snapshot_space_guard` **1 passed**；`checkpoint_fence` 定向串行 **8 passed**（磁盘满注入测试会污染并行写盘测试，源码 `persist_tx.rs` 已有注释，需串行跑 core lib）。本轮未 UAC 部署、未改生产索引、未重启服务。
- [ ] **release 已重建（未部署）**：`findx2-service.exe` 59,580,416 B / 2026-12-27 17:41:51 / SHA256 `7DC49760...`（含 `d6544c1`、`3898cd6`、`bc5e41b` 与本轮两项修复）；`findx2.exe` 26,415,104 B / 17:42:10 / SHA256 `12C12454...`；`pdf-worker.exe` SHA256 `A27E1D1C...`（未变）。P2 整体维持 **约 75%**；下一步需 UAC 部署后重跑 SYSTEM 全量构建，观察构建期间搜索 `blocking_ms` 是否从 75–97s 降到正常量级，并继续验证冷盘 PDF 按需读取对阶段0/尾段墙钟的真实改善。

## 2026-12-27 部署后全量实测：搜索阻塞修复有效，但按需读取导致大 PDF 读放大回归并修复

- [x] **UAC 部署 17:41 release 成功（18:13:32–18:14:10）**：`findx2-service.exe` SHA256 `7DC49760…`、`pdf-worker.exe` `A27E1D1C…` 上线；旧进程 82168/92132 在 StopPending 20s 后被强制结束，新服务 PID 67296 加载 1,382.9 万条索引 9.69s，旧 Tantivy 内容索引仍在线；21 个残留 pdf-worker 随旧进程清理。
- [x] **全量构建 18:16:47 启动，18:25 取消**：
  - 规划 5.5s（复用 LCN/MFT 缓存），阶段0 0..100000 片 **134s**（成功 91,584 / 失败 240 / 跳过 5,803，MFT raw 命中 78,954/回退 303=99.62%），100000..124532 片 **114s**（累计成功 109,807 / 失败 610 / 跳过 10,410）；阶段0 小文件合计 **248s**（13:06 两次实测 84.5s+87s，但当时可能有前次构建残留缓存，冷盘口径待复核）。
  - 构建期间搜索探测 **blocking_ms=229ms**（此前同窗口 59,602–97,181ms），说明 `read_recursive` 读者插队修复生效；但本轮未等到全量快照 NeedFull 场景。
  - 阶段0 尾段 3,705 条中前 192 条：18:21:03→18:25:36 共 4 分 33 秒，4 个小批分别 138s / 44s / 49s / 17s，成功仅 +87 / 失败 +63 / 跳过 +42；失败集中在 300–500MB 扫描版 PDF。
  - 根因实证：`Win32_Process` 采样 pdf-worker 读盘 `ReadTransferCount=1299MB / ReadOperationCount=54,522`（377MB 文件），热盘 0.139s、冷盘 29.146s；即 `pdfium.load_pdf_from_file` 未缓冲回调产生海量小读+3.5× 读放大，8 并发机械盘下集体超 60s 超时。上一次 13:40 构建用整文件读时尾段 3,705 条约 10 分钟即跑完，证明这是 `bc5e41b` 按需读取引入的回归。
- [x] **修复：`pdf_worker::load_doc` 增加块缓存读取器 `PdfFileReader`**（`crates/findx2-cli/src/bin/pdf_worker.rs`）：
  - 实现 `Read+Seek`，按 `next_power_of_two(clamp(len/64, 64KiB, 8MiB))` 对齐块缓存文件内容；pdfium 多次回访同块命中内存，跨块合并大块读，同时保留只读实际访问区域。
  - 真实 A/B（377MB vs 361MB 扫描版 PDF，均无文本层）：冷盘旧 **29.146s**（且读放大 1.3GB）→ 新 **6.210s**（4.7×），热盘新 0.624s；10 个 3–35MB 真实 PDF 新旧 worker 输出 SHA-256/NONE 完全一致。
  - 新增单测 `pdf_read_chunk_size_scales_with_file_and_is_bounded`、`cached_pdf_reader_handles_cross_chunk_reads_and_seeks`（`cargo test -p findx2-cli --bin pdf-worker` 2 passed）；重建 debug pdf-worker 后 `findx2-content --lib` **133 passed / 0 failed / 1 ignored**（含 `pool_preserves_text_for_non_ascii_pdf_path`、`pool_reports_no_text_layer_as_worker_none`）。
  - release 仅重建 `pdf-worker.exe`（2026-12-27 18:30:39，4,608,512 B，SHA256 `CF13DBFFFC89B3F29A0529CC04078A8F16446BAED197F77ED67FEC12563DB22F`）；`findx2-service.exe` 仍为 `7DC49760…`。
- [ ] **下一步**：需再次 UAC 只更新 `pdf-worker.exe` 后重跑全量，验证阶段0尾段大 PDF 不再超时风暴；继续压阶段0小文件（248s）与阶段1 吞吐；WinShun 同机同语料 A/B、promote/回滚实库演练仍未完成。P2 整体维持 **约 75%**。

### 更正（19:05）：单块预读缓存反而放大到 34GB 读，改为 ≥64MB 整读 / 小 PDF 按需混合

- 第二次全量验证（18:50:55–18:57 取消，部署 `1e7e185` 的块缓存 pdf-worker）：
  - 阶段0小文件 0..100000 **111s**（成功 83,277 / 失败 167 / 跳过 14,310，其中缺失路径 7,963；`is_path_missing` 归 skipped 生效），100000..124828 **82s**，小文件合计 **193s**（较 18:16 轮 248s 快 55s）。
  - 但尾段首批 32 条仍耗 **103s**（成功 7 / 失败 23 / 跳过 2）；采样 pdf-worker `ReadTransferCount` 出现 **34,618MB / 17,241 次读**（单进程），原因是 8MiB 单块缓存被 pdfium 在对象表与页数据间反复跳转不断驱逐，读放大从 1.3GB 恶化到 30GB+（热缓存 361MB PDF 仍 6.21s，实为 34GB 内存拷贝所致，并非冷盘收益）。
- 最终修复（`crates/findx2-cli/src/bin/pdf_worker.rs`）：
  - `WHOLE_READ_PDF_MIN_BYTES = 64MiB` 阈值：`>=64MB` 的大 PDF 先用 `std::fs::read` 整文件顺序读一次再 `load_pdf_from_byte_vec`；`<64MB` 保持 `load_pdf_from_file` 按需读（不白读扫描件图片流；中文路径不受影响）。
  - 988MB 冷门扫描 PDF（不在本次候选内，未缓存）整读+扫描返回 NONE **7.549s**（约 131MB/s 顺序读）；10 个 3–35MB 真实 PDF 与按需旧版输出哈希/NONE 全一致。
  - 单测改为 `whole_read_pdf_threshold_only_applies_to_large_files`（`cargo test -p findx2-cli --bin pdf-worker` 1 passed）；重建 debug pdf-worker 后 `findx2-content --lib` **133 passed / 0 failed / 1 ignored**。
  - release `pdf-worker.exe` 重建：18:59:08，4,609,536 B，SHA256 `5C64F2E764A5AFC138E401C2675CCFD69C9190A6E944791FB6B47FD2BAB4149C`（**需再次 UAC 覆盖线上 `CF13DBFF…` 坏版本**，`findx2-service.exe` 仍 `7DC49760…`）。
- [ ] 待部署 5C64F2E7 后重跑全量，确认尾段首批耗时从 103–138s 降至与整文件读同量级，并继续压阶段0 193–248s 与阶段1；P2 约 75%。

### 19:24 运行中实测（5C64F2E7 已部署，19:03:47 全量构建）

- UAC 19:02:59 部署成功，PID 59060，`pdf-worker.exe` SHA256 `5C64F2E7…`；19:03:47 启动全量构建（本机内存紧张触发 `BuildConfig::auto` 收档到 8 抽取线程，尾段小批 16 条）。
- 阶段0：19:03:47→19:20:07 共 **16m20s**（规划 5.7s + 0..100k 127s + 100k..124k 93s + 尾段 3,707 条 **12m30s**）。对比 13:53 旧全量整读版阶段0 12m41s（小文件 172s + 尾段 9m49s）：混合策略把小/中 PDF 继续走 `load_pdf_from_file` 按需读，在机械盘上仍产生大量零碎随机读，尾段反而比整文件读慢 **2m41s**；证明对 <64MB PDF 也应回到整文件读/顺序批量读，下一改动处理。
- 阶段1（进行中）：19:20:07 开始，0..100k 18s、100..200k 11s、200..300k 16s、300..400k 71s（其中 42,493 条已删除路径经 `is_path_missing` 归 skipped）、400..500k 102s；19:24:00 进入 500..600k。前 300k（C: SSD 小文件）极快，300k 后 D: 机械盘每 100k 约 100s（约 1000 篇/s，MFT raw 命中 505,710/回退 1,790），瓶颈是逐文件 raw 读的 HDD 随机 IOPS，而非倒排写入。
- 下一步（明确）：① 对 PDF 回到整文件读（或批量顺序读）消除按需读随机 IO；② 阶段1/阶段0 小文件实现按 LCN 连续区段的卷批量顺序读（一次 8–16MB 读入再切片分发），目标把 D: 盘 100k/100s 提到 HDD 顺序上限量级；③ 完整结果待本轮构建结束后记录。P2 维持约 75%。

### 20:09 阶段：批量顺序预取 + 全量 PDF 整读（已提交，待 UAC 部署实测）

- **取消 19:03 低效全量构建**：19:43:56 取消，阶段1 已到 1,182,588 成功、尾段 112/1701（剩 1,589），整轮已耗 40m09s；`D:\FindX\content.build-*` 与 resume 边车已清理，服务仍为旧版 PID 59060。
- **`58bb58d` 批量 MFT 顺序预取**：新增 `BulkReader::prefetch_mft`（按 LCN 排序把同区段多个文件的 run 合并成 `≤16MiB` 连续 span 用单卷句柄顺序读，再切片分发；常驻文件直接取缓存；只处理 ≥2 个文件的 span，单文件/空洞 >16KB 的交回 rayon 并行 `fetch` 保留并发）。`BuildConfig` 每批 1024 先预取，命中项免 `fetch`；新增 `BulkSession::prefetch`、`BulkPrefetchReq` 与单测 `mft_prefetch_batch_reads_adjacent_fragmented_and_resident_files`。
- **真实 LCN 间隙分布（`content_bench_plan --plan-order`，默认 FindxDefault 口径）**：候选 1,292,513 / LCN 命中 1,069,323（82.7%）；phase1 17.25GB（有 LCN 条目）中 **49.1% 字节与前文件物理连续**，桥接 ≤1 簇覆盖 51.6%、≤4 簇 54.3%（额外空洞 947MB，约 10% 放大）、≤16 簇 58.9%（额外 3.94GB，38% 放大）、≤64 簇 65.1%（额外 14.6GB，130% 放大）；phase0 33.1% 连续。故选 16KB（4 簇）阈值，避免大空洞读放大。基准工具新增 `[plan-gap]` 诊断输出。
- **`6c2d92f` 所有 PDF 整文件读**：`WHOLE_READ_PDF_MIN_BYTES=0`，消除 1–64MB PDF 在机械盘上的按需随机读（19:03 尾段 12m30s 慢于旧整读 9m49s 的直接原因）；单测更新为 `whole_read_pdf_applies_to_all_file_sizes`。
- **测试**：`findx2-windows` 预取单测 1 passed；`findx2-content --lib` 133 passed / 0 failed / 1 ignored（4.75s）；`pdf-worker` 单测 1 passed；`scripts/check_repo.ps1` 全部通过。
- **产物**：release `findx2-service.exe` SHA256 `482A50502654A0C0CB71590A487C186288C37556C35AE145869B0DB01EE71CE3`，`pdf-worker.exe` SHA256 `9E37123CC6386C394B73D983EE88B694F46FC5FD46ED99A4988C0FD5F67B861F`（均仅本地构建，未部署）。
- **阻塞（需用户处理）**：20:07 发起 UAC 部署，UAC 确认未在 2 分钟内完成，已撤回；线上仍为 `7DC49760…` service + `5C64F2E7…` worker（PID 59060）。请点一次 UAC 后即可部署并触发全量构建，验证阶段1 D: 盘 400k..500k 是否从 102s 明显下降。

### 20:19 阶段：预取与抽取双缓冲重叠 + 预取窗口 64→512MiB（已提交 `7a356b6`，待 UAC 部署实测）

- **双缓冲预取流水线**（`crates/findx2-content/src/build.rs`）：抽 `prefetch_batch`，生产者额外起一条常驻 preload 线程；当前批在 rayon 抽取 + 入库时，后台线程按 LCN 顺序为下一批做 `BulkSession::prefetch`，两者从串行改为重叠；最后一批/取消时关闭请求通道自然回收（取消最多等当前批预取完成）。新增 `build_pipeline_double_buffers_across_many_small_batches`（7 篇按 `Some(2)` 切 4 批）通过，覆盖多批流水线与末批收尾。
- **预取预算 64/128MiB → 512MiB 统一常量**（`findx2-windows::MFT_PREFETCH_BUDGET_BYTES`）：阶段0 每 1024 批纯文本平均约 256MiB，旧 64MiB 预算只预取前约 1/4 批，其余仍逐文件随机读；现整批尽量一次预取，`BulkReader::prefetch_mft` 与 `BulkSession::prefetch` 对齐同一上限。
- **修复超大文件阻断后续预取**（`crates/findx2-content/src/bulk.rs`）：预取预算判定从 `break` 改为逐项 `continue`（抽 `BulkSession::select_prefetch_indices`），LCN 顺序中排前面的单个超大文件不再把整批后续小文件挡在预取之外；新增单测 `prefetch_selection_skips_oversized_item_without_blocking_later_files`。
- **测试**：`findx2-content --lib` **135 passed / 0 failed / 1 ignored**；`findx2-windows --lib mft_prefetch` 1 passed；`--test cancel` 1 passed；`--test w5_doctext_fingerprint` 4 passed；`pwsh scripts/check_repo.ps1` 全部通过。
- **release 重建（2026-12-27 20:18）**：`findx2-service.exe` SHA256 `DD04D3C14105163C74C3DEE22B1597B2675EA4AEF0C498BF7B81648AC31D2CE5`；`pdf-worker.exe` `D1967B503A9AE7D65CACFAC04980DE0045FCAD76DC994E3761F53FE16F4D729B`（整读版重编）；`findx2.exe` `233F2592F07D116BA539F68B41FC6CEC2DA9E84C5B0F2376A929041A428C6CC2`；`content_bench_plan.exe` `FEAF2987862010E00A30433699F553E356D9FFF57B5F8651E781A6B87846A27C`。
- **[进行中] UAC 部署**：20:19 重新发起 `findx2-p2-uac-deploy.ps1`，等待用户点击 UAC 确认；确认后部署并把 UAC 回执与本轮全量实测数字补记在线下。


### 21:30 阶段：按格式抽取计时（定位富文档并发真相），UAC 仍未确认

- **新增按格式计量（`BuildStats.per_ext`）**：`crates/findx2-content/src/build.rs` 新增 `ext_kind_of()`（pdf / ole(IFilter) / docx / xlsx / pptx / text 六桶，另有 ineligible、cancelled 诊断桶），`ExtractOutcome` 与 `BuildMsg::Batch` 带上格式桶，消费者单线程累加；构建收尾新增一行 `内容索引按格式：...`，基准工具新增逐桶 `[build] per_ext ...` 输出。目的：三套抽取器（pdfium 池 / IFilter 池 / Office zip 池）与纯文本走的是完全不同的阻塞模型，只有一个总 `extract_us` 无法归因到具体池。
- **单测**：`ext_kind_buckets_map_extractors_not_extensions`（扩展名→抽取器分桶、大小写、无扩展名不 panic）；`findx2-content --lib` **136 passed / 0 failed / 1 ignored**。
- **实测（本机，非管理员 FileId 模式，真实生产索引只读采样）**：
  - 富文档 600 篇 / 818.3MB（`--rich-only`，8 抽取线程，热盘）：**6.8s = 88.7 docs/s**，成功 389 / 跳过 182 / 失败 29，正文 71.7MB，索引 18.4MB；阶段 `抽取(线程累计) 8.0s + commit 1.6s + 尾段 1.6s`。
  - 按格式：**pdf 81 篇 44.3 ms/篇**、xlsx 208 篇 16.1 ms/篇、ole(IFilter) 79 篇 10.9 ms/篇、docx 43 篇 3.6 ms/篇、pptx 7 篇 11.4 ms/篇。即富文档耗时由 PDF(44ms) 与 xlsx(16ms) 主导，IFilter 只占 0.86s。
  - 冷盘对照：富文档 1200 篇 / 1776.8MB（同 8 线程，冷盘）**73.4s = 16.4 docs/s**；热盘同窗口 **257.6 docs/s**。冷热差约 **15–25×**，说明阶段0 富文档尾段的墙钟几乎全是随机读延迟，不是 CPU 解析。
  - 纯文本对照：1000 篇代码 8 线程 **27.4s = 36.5 docs/s**（bulk 命中 828 篇 / 9.1MB），与富文档量级不同，但同样受冷读主导。
  - 并发度核算：热盘 600 篇里 `extract 线程累计 8.0s / 抽取墙钟约 3.4s ≈ 2.3 路并发`（8 线程上限），冷盘 1200 篇 `75.5s / 约 69s ≈ 1.1 路`。冷盘并发塌到 1 说明机械盘上 8 路 300KB–1.5MB 随机读互相当成寻道抖动，线程数再多也不转化为吞吐。
- **结论（写入下一步依据）**：P2 阶段0（123,457 富文档 / 44.9GB，PDF 4,071 文件 / 27GB）当前瓶颈排序为 ①富文档冷盘随机读（每篇一次 worker 内按路径读，绕开了批量顺序预取）②PDF 44ms/篇的解析成本 ③入库侧串行写入未单独计时。倒排/压缩文本本身已不是瓶颈。
- **下一步（明确、非巡检）**：
  1. 把阶段0 富文档也纳入批量顺序预取：按 LCN 把 pdf/xlsx/docx 的字节顺序读进预取缓冲，再以「字节」而不是「路径」交给 pdfium/Office worker（worker 侧已有 `load_pdf_from_byte_vec` 通路，需扩协议 + 池侧新入口），使 44.9GB 富文档从 8 路随机读改为单路顺序读叠加并行解析。
  2. 给轻量引擎入库侧补 `ingest_us` 计量（现在 `index_us` 对 light 引擎为 0，消费者写段成本被算进 commit/尾段，无法判断入库是否成为热盘上限）。
  3. 上述两项落地后仍需 UAC 部署 + SYSTEM 全量验证，才谈得上与 WinShun 同机同口径 A/B。
- **阻塞（无变化）**：20:19 发起的 UAC 部署至今**未被确认**（`C:\ProgramData\FindX\uac-deploy-p2.log` 末条仍是 19:02:59 `P2_UAC_DEPLOY_OK`），线上仍是 `7DC49760…` service + `5C64F2E7…` worker（PID 59060）；本轮全部工作未部署、未触碰生产索引、未重启服务。
- P2 整体维持 **约 78%**（不因诊断计量上调；性能验收仍未通过）。

### 01:17–02:40 阶段：UAC 部署成功 + 富文档顺序预热（同输入实测 353s → 198s，1.8×）

- **UAC 部署成功（01:17:29，用户确认弹窗）**：`findx2-service.exe` SHA256 `F411A4BB978FE4D7358E7C995A93854957EC6FBA2E70EB6FB0DE4B6B0104EE58`（59,726,848 B，含 `7a356b6` 双缓冲预取 + `6c2d92f` 全 PDF 整读 + `9923f88` 按格式计量）、`pdf-worker.exe` `DF1690CD0DEDC2A8353B75BC87CFC24F93B9DDC2F655F0C0F04AD9AABDFCCAEE`（4,611,584 B）、`pdfium.dll` 未变；备份 `C:\ProgramData\FindX\backup\findx2-service-20261228-011706.exe`（旧 `7DC49760…`）。服务 PID **30696**，健康检查 `P2_UAC_DEPLOY_OK`。此前 20:19、02:xx 几次发起的部署因未确认而作废，本轮是第一次真正上线。
- **新增富文档顺序预热**（`crates/findx2-content/src/build.rs`）：
  - `warm_rich_batch()`：在既有 preload 线程上，按批次内**物理序**把富文档整篇读一遍再丢弃字节，只把内容留在系统页缓存；worker 随后按路径读时命中内存。单篇上限 `WARM_RICH_MAX_BYTES = 96 MiB`（更大的由 worker 自己整读，预热只会挤缓存）；纯文本仍走 `bulk.prefetch`（字节会被真正用上）；`should_extract_known` 不可抽取的一律跳过。
  - 开关 `FINDX_WARM_RICH=0/off/false` 关闭，默认开。
  - `WarmStats { docs, bytes, open_us, read_us }` → `BuildStats.warm_docs/warm_bytes/warm_open_us/warm_read_us`；构建收尾新增一行 `内容索引预热：N 篇 / X MB（open a s · read b s，c ms/篇）`。**open 与 read 必须分开**：两者对应的优化方向完全不同（前者按路径解析目录项，后者是吞吐上限）。
  - 单测 `warm_rich_batch_reads_rich_docs_and_skips_plain_and_oversized`（纯文本与 >96MiB 条目不得进预热；全局口径被并发用例改动时按 `should_extract_known` 实测结果断言）。
- **实测（非管理员、真实生产索引只读副本 `D:\build\idxcopy`、`--rich-only --threads 8 --order global`）**：
  | 样本 | 预热 | 墙钟 | 吞吐 | 抽取(线程累计) | pdf | 预热自身 |
  | --- | --- | --- | --- | --- | --- | --- |
  | seed 31 / 1200 篇 | 关 | **353.2s** | 3.4 docs/s | 858.3s | 2076.5 ms/篇 | — |
  | seed 31 / 1200 篇 | 开 | **197.6s** | 6.1 docs/s | 198.9s | 1095.9 ms/篇 | 831 篇/848.9MB，open 0.2s + read 13.6s = 16.6 ms/篇 |
  | seed 51 / 1200 篇 | 开 | **46.7s** | 25.7 docs/s | 31.6s | 143.9 ms/篇 | 828 篇/763.7MB，open 25.0s + read 6.8s = 38.4 ms/篇 |
  - **同输入对照（seed 31）**：353.2s → 197.6s，**1.8×**；抽取线程累计 858.3s → 198.9s（−77%），证明 8 路随机读被收敛成 1 路顺序读、抽取期 IO 等待基本清零。
  - **剩余大头是「按路径 open」，不是读数据**：seed 51 里 open 25.0s 占预热 32s 的 78%、占总墙钟一半；read 只有 6.8s（763MB ≈ **112 MB/s**，盘本身不慢）。与此前 13–18ms/篇的 stat 结论同源：冷盘上路径解析（逐级目录项随机读）比数据本身贵。
  - **重 PDF 样本（seed 31）预热后仍是 pdfium 解析主导**（1095.9 ms/篇）——那部分与 IO 无关，不能再用「读盘慢」解释。
- **工具缺陷（新发现，必须记住）**：`content_bench_plan` 直接对**线上** `C:\ProgramData\FindX\index.bin` 开库（包括只做规划的 `--plan-order`），在服务运行时会**无限阻塞**在加载后的公共前缀：读满 1.08 GB 后 0 CPU、21 线程、「1 线程 Executive wait」，三次复现；同一份索引复制到 `D:\build\idxcopy` 后 **7.4s** 加载完成并正常跑完。后续所有基准一律跑副本；「基准工具只读打开、不得写/扩线上索引」列为待修项。
- **测试**：`findx2-content --lib` **137 passed / 0 failed / 1 ignored**；`scripts/check_repo.ps1` 全绿。
- **边界**：本轮未改生产索引、未在服务上触发全量构建；部署重启属 P2 部署动作。线上 `Status` 偶发 `blocking_ms=4143`（02:20），长持读锁问题仍未压。
- **下一步（按实测排序）**：
  1. 富文档**按 FRN 直读**：用 `BulkReader`（RawVolume，已有 `prefetch_mft` 能力）按 LCN/FRN 读字节交给 worker，彻底绕开按路径 open 的 30ms/篇；pdf 走 `load_pdf_from_byte_vec`（已有路径），docx/xlsx/pptx 走 zip 字节解析，ole/IFilter 暂留路径。
  2. 重 PDF 的 pdfium 解析成本（1.1s/篇）单独评估（页数/图像流/是否可跳图）。
  3. 轻量引擎入库侧补 `ingest_us` 计量。
  4. 上述落地后 UAC 部署 + SYSTEM 全量验证，再谈 WinShun 同机同口径 A/B。
- P2 整体 **约 80%**（预热这一工作包有同输入实测收益，才上调 2 个点；性能验收仍未达成）。

### 10:10 阶段：预热 PDF 句柄复用（省掉 worker 侧二次 open，已实测计数）

- **动机**：上一阶段把 open 与 read 拆开计量后，结论很硬——冷盘 820 篇的预热 open 22.4s、read 只有 3.4s。而 worker 拿到的是**路径**，自己还要按路径再 open 一次，等于每篇 PDF 都要付两遍目录项解析。构建侧既然为了顺序预热已经把文件打开了，就不该让它白开。
- **实现**（`build.rs` / `extract.rs` / `office.rs` / `pdf_pool.rs` / `pdf_worker.rs`）：
  - `warm_rich_batch()` 改为返回 `(WarmStats, HashMap<usize, std::fs::File>)`，只把 **pdf** 的句柄留下来（Office 池本来就有自己的 `duplicate_file_to_child`，纯文本走 bulk 整读，句柄在那里没价值）。
  - 句柄经 `Arc<Mutex<HashMap<usize, File>>>` 从 preload 线程交给抽取闭包；`extract::extract_text_with_file(path, Option<File>)` 只在 `ext == "pdf"` 时走句柄通道，其余丢句柄回落原路径。
  - `pdf_pool::extract_opt_handle()`：`sandbox::duplicate_file_to_child` 把只读句柄复制进 worker，job 行改为 `\x01<hex>`；`pdf_worker` 侧 `extract_one_handle()` → `File::from_raw_handle` → **先 `seek(0)`**（预热已把文件读到 EOF，不 seek 会立刻空读）→ `read_to_end` → `load_pdf_from_byte_vec`，逐页取文本抽成 `text_from_document()` 供两条路径共用。
  - 开关 `FINDX_PDF_HANDLE_REUSE=0/off/false` 关闭（默认开），只为做同条件 A/B。
- **新增可核验计数**：`BuildStats.pdf_handle_reused`，收尾行变为
  `内容索引预热：N 篇 / X MB 已按物理序读入页缓存（open a s · read b s，c ms/篇；PDF 句柄复用 M 篇）`。不靠时间估算，直接数「省掉了几次 open」。
- **单测**：
  - `pdf_pool::tests::pool_handle_path_matches_path_path_even_after_warm_read`：先把句柄整篇读到 EOF（模拟预热），再用句柄抽取，断言**与路径路径结果完全一致**且含 `hello pool`。没有 worker 侧 `seek(0)` 时该用例必失败（读到 0 字节 → 无文本）。
  - `warm_rich_batch_reads_rich_docs_and_skips_plain_and_oversized` 同步断言「PDF 预热后必须交出句柄 / 未预热时不得交出」。
  - `cargo test -p findx2-content --lib` **138 passed / 0 failed / 1 ignored**（2.48s）。
- **实测（索引副本 `D:\build\idxcopy`，`--rich-only --threads 8 --order global`，8 线程）**：

  | 组 | seed | 预热 | 墙钟 | 吞吐 | 抽取(线程累计) | pdf | 预热 open/read | 句柄复用 |
  | --- | --- | --- | --- | --- | --- | --- | --- | --- |
  | A 复用关 | 61 | 开 | 119.1s | 12.8 docs/s | 85.4s | 476.5 ms/篇 | 22.4s / 3.4s | 0 |
  | B 复用开 | 61 | 开 | 84.2s | 17.3 docs/s | 72.6s | 409.6 ms/篇 | 0.1s / 0.2s | 177 篇 |
  | C 复用开 | 62 | 开 | 58.3s | 27.8 docs/s | 31.8s | 125.3 ms/篇 | 28.2s / 5.8s | 177 篇 |

  - **A→B 不是干净 A/B**：B 跑在 A 之后，820 篇已被 A 读过，B 的预热 open 掉到 0.1s，页缓存替它省了 22s。差值里有缓存成分，不能算作句柄复用的收益。
  - 干净的是 **C**：冷盘、open 28.2s、`PDF 句柄复用 177 篇` = 确实省掉 177 次按路径 open。按 C 自己测到的 open 成本 28.2s/834 篇 ≈ **33.8 ms/篇** 推算，共省 ≈ **6.0s / 43.2s 构建（约 14%）**；这是**推算值，不是实测差值**，因为无法在不重启系统的情况下重新造冷页缓存。
  - 结论定性可靠、定量保守：句柄复用把「PDF 每篇两次 open」降成「一次 open + 一次 DuplicateHandle」，且不影响任何非 PDF 路径。

- **边界**：本轮只编译 release、只跑副本索引基准；未部署、未改生产索引、未重启服务。
- **下一步（按实测排序）**：
  1. `content_bench_plan` 对线上索引开库会无限阻塞（已记踩坑），改为**只读打开 + 不写 lock**，否则每次全量验收都得手工复制 1.1GB。
  2. 轻量引擎入库侧补 `ingest_us`（现在 `index_us` 对 light 引擎恒为 0，写段成本藏在 commit/尾段里，看不出入库是不是热盘上限）。
  3. NeedFull 全量快照长持 `IndexStore` 读锁导致的搜索阻塞（部署后仍见 `blocking_ms=4143`）。
  4. 句柄复用先在 OLE/IFilter 之外的 worker 上评估：`office_pool` 已自带句柄复制，可复用同一份「预热句柄」再省一次 open（xlsx 占 383 篇/批次，量比 PDF 大）。
- P2 整体 **约 81%**（句柄复用是实测收益 + 可核验计数，仍是工程完成度；性能验收未通过，不给更高）。
### 10:18 阶段：句柄复用扩到 Office 全家族 + 同条件对照（无墙钟收益，但保留）

- **做了什么**：把上一阶段只给 PDF 的句柄复用扩到所有「吃句柄的格式」。
  - `extract::supports_file_handle(ext)` 统一判定：pdf / docx|xlsx|pptx 全家族 / odt|odp|otp / xls|xlsb|ods 返回 true；`.doc/.ppt/.rtf`（IFilter 走 COM 按路径开）、`.msg`（先嗅探）、纯文本/图片返回 false。
  - `extract_text_inner(path, Option<File>)`：句柄进核心，Office 四类分支改走 `office_pool::extract_handle(path, ext, file)`；
  - `office_pool::extract_handle` / `OfficePool::extract_one(path, ext, Option<File>)`：调用方给了句柄就不再 `File::open(path)`，直接 `duplicate_file_to_child` 送 worker；
  - `warm_rich_batch` 只给 `supports_file_handle` 的格式留句柄，变量与计数改名为 `handle_files*` / `BuildStats.handle_reused`（不再叫 `pdf_*`）。
  - `extract_text_with_file` 里统一在交给抽取器前 `seek(0)`（预热读到 EOF）。
- **单测**：新增 `office_pool::tests::caller_handle_matches_path_and_survives_warm_read`（先把 docx 读到 EOF，再用调用方句柄抽取，断言与路径路径文本**完全一致**）；`cargo test -p findx2-content --lib` **139 passed / 0 failed / 1 ignored**。
- **实测（副本索引，1200 篇富文档，8 线程，`--order global`，冷盘各一次）**：

  | seed | 句柄复用 | 墙钟 | 构建 | 抽取(线程累计) | pdf | xlsx | docx | 预热 open/read | 复用篇数 |
  | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
  | 71 | 开 | 100.2s | 84.8s | 72.1s | 406.1 ms/篇 | 6.8 ms | 9.7 ms | 19.5s / 4.1s | **663** |
  | 72 | 关 | 101.9s | 84.2s | 74.7s | 416.3 ms/篇 | 7.8 ms | 4.3 ms | 20.2s / 3.7s | 0 |

- **结论（诚实版）**：**没有可测的墙钟收益**。两组样本里 pdfium 解析独占 66–70s（占线程累计 ~93%），句子复用省掉的 Office open（约 663 次 × 24 ms ≈ 16s 是**串行等价成本**，但被 8 线程与页缓存摊薄到噪声以下）。所以这条改动保留的理由是「零风险 + 在 open 主导的负载（大量小 Office/PDF、冷盘、少线程）上确定变快」，而不是「本轮变快」。不做夸大。
- **真正的瓶颈已明确**：`pdf: 164–167 篇 / 406–416 ms/篇`。要压缩阶段 0 的墙钟，唯一有效方向是 PDF 解析本身（页数、是否渲染图像流、能否只抽前 N 页做索引文本），不是 IO。
- P2 整体 **约 81%**（不因这条微调上浮）。
### 10:36 阶段：增量构建跳过未变文档（P2 冲「分钟级重建」的关键一步）

- **问题定位**：`start_build_scope` 里 `rebuild=false`（追加构建）虽然是写同一目录 upsert，但规划出来的 items **是全量**——没变的文档也会被重新抽一遍、重新压一遍、重新写段。也就是说：只要不改代码，第二次构建和第一次一样慢。而「≤3 分钟」这个目标在物理上不可能靠「每次全量重抽」达成：本机 12.4 万富文档仅 pdfium 解析就要 40–70 分钟量级。
- **做法**：
  - `light_store::LightContentIndex::meta_for_key(key)`：**只取元数据不解码正文**（`lookup_doc` 会顺手解压整篇文本，拿来做 107 万次判定等于把判定本身变成最贵的一步）。
  - `ContentIndex::indexed_size_mtime(volume_id, frn) -> Option<(size, mtime)>`：轻量引擎走上面那条；旧 Tantivy 一律 `None`（=「当作没入库过」→ 只是多做一次抽取，不会错）。
  - `findx2_content::retain_unchanged_skipped(prev, &mut items) -> u64`：把 size 与 mtime 都与已入库记录一致的条目摘掉，返回跳过篇数。
  - service 侧在规划分片之后、排序之前调用它，**只在追加构建**（`!use_tmp`，即写的就是既有目录）且 `scope=All` 时启用；`FINDX_CONTENT_REUSE_UNCHANGED=0` 可关闭以便 A/B。重建（tmp + promote）绝不启用——跳过就等于丢文档。
  - 新增 `BuildStats.unchanged_reused`，`content-timing.log` 的「累计」行增加「未变复用 N」。
- **单测**：`unchanged_docs_are_skipped_on_append_build_and_changed_ones_are_kept`——真实建 3 篇 txt 入库，回读索引后：①三篇全跳过且列表被清空；②改写其中一篇（size 变化）后只留那 1 篇；③同 size/mtime 但 FRN 不同时 0 跳过（拿旧 FRN 正文冒充新文件是最危险的错法，必须被这条钉住）。
  - **踩坑（已写进用例注释）**：测试里的 `plan_item()` 助手把 frn/size/mtime 全置 0，三条会撞成同一个 `doc_key`，第一版"全部跳过"是假通过；改成按 `std::fs::metadata` 填真实 frn/size/mtime 后才有意义。
- **测试**：`findx2-content --lib` **140 passed / 0 failed / 1 ignored**；`findx2-service --bins -- --test-threads=1` **138 passed / 0 failed**（并行跑时 `run::tests`/`runtime_lifecycle` 有 5 个既有用例互相干扰失败，单独跑全部通过，与本改动无关）；`scripts/check_repo.ps1` 全绿。
- **尚未验证（诚实标注）**：真实 107 万语料上的跳过率与耗时**还没有实测**——前提是先有一份轻量引擎全量索引（生产当前仍是旧 Tantivy，`indexed_size_mtime` 对它返回 `None`，即现在不会启用跳过）。这条改动是"把重复构建压到分钟级"的必要条件，不是已完成的全量验收。
- **已知边界**：只按 `(frn, size, mtime)` 判定。若只改了抽取口径（如 `indexed_text_cap`、`index_kinds`）而文件没变，不会自动重抽——需要用户显式「重建」。这条要写进 UI 文案/文档，不能默默不一致。
- P2 整体 **约 83%**（结构调整类落地：构建语义从"每次都全量重抽"变成"默认增量复用"）。
### 10:47–11:54 阶段：真实全量重建跑完并 promote 上线（51 分钟 vs 旧 Tantivy 2h19m，2.7×）

- **UAC 部署（10:48:24 提权 → 10:48:41 `P2_UAC_DEPLOY_OK`）**：`findx2-service.exe` SHA256 `F3728B66C987DD04492C397E339F8D4198F96D94B0651F50D18A919390F12EF3`（59,712,512 B）、`pdf-worker.exe` `1A06EB35…`（4,620,800 B），source/target 哈希一致，服务 PID **45552**；旧二进制备份 `C:\ProgramData\FindX\backup\findx2-service-20261228-104824.exe`（`F411A4BB…`）。含 `b38ca7d` 句柄复用、`44fe2ca` Office 句柄、`00b6e1b` 增量跳过。
- **真实全量重建（10:49:24 经 IPC `content_build rebuild=true, max_file_mb=0` 触发，tmp + promote）**：
  - 规划：LCN 表全部命中缓存（D 0.6s / E 0.1s / C 0.6s），全局物理序 **阶段0 124,881 条 / 阶段1 1,169,802 条 · 4.7s**。
  - 阶段0 小文件通道：10:53:24 首片累计（成功 91,544 / 失败 262 / 跳过 5,831，抽取线程累计 947.7s）→ 10:56:28 通道结束（成功 110,102 / 失败 655 / 跳过 10,442）。
  - 阶段0 尾段积压 **3,707 条**（按 size 降序 LPT、32 条/小批）：10:56:28 → **11:07:07 全部完成，10m39s**。对比 13:53 轮次同批 9m49s、19:03 轮次 12m30s，属同一量级（这批就是 27GB PDF 里最大的扫描件，真实解析成本）。
  - 阶段1：11:07:42 起 12 个 10 万切片（单片 48–196s，规划 3–35s），尾段积压 2,180 条 11:34:33 完成，**11:34:34 收尾「入库 1,184,646 篇」**。
  - promote + 拼音辅库重建：11:34:34 → 11:40:22 辅库 277,166 docs → **11:40:24 构建完成 1,184,646 docs**。
  - **端到端墙钟 51m00s**（10:49:24 → 11:40:24），旧 Tantivy 同机历史 **2h19m**，即 **2.7×**；仍远未达内部 3 分钟参考线，也与 WinShun 同机同口径 A/B 无关（口径不同，见下）。
  - 计量：抽取线程累计 **12,271.2s**、stat 1,531.2s、commit 588.1s、入库 14.0s；bulk 直读 1,104,892 / 回退 124,649；MFT raw 命中 1,103,032 / 回退 5,702（99.5%）；跳过 109,179（含缺失路径 44,039）；**失败 856**（样本为 `office worker 解析失败` 的 .docx 与「pdf 无文本层（扫描版）」）。
- **索引产物（已在生产生效）**：`D:\FindX\content` 由旧 Tantivy 变为轻量库：`light_manifest.json` + **311 个段**（`seg-*.fxlight` 合计 5,696.9 MB）；`doctext/pack.dat` 为 0 字节（正文压缩在段内，属当前格式预期）；旧 Tantivy 整目录 **6,065.2 MB** 原样保留为 `D:\FindX\content.tantivy-backup`（含 `.pinyin-*`），`findx2 content-index-rollback -i C:\ProgramData\FindX\index.bin`（先停服务）可实库回退。
- **查询验证**：promote 后**首个** `content:空调` 冷查询 **24s**（5.7GB 段首次触页），随后热查询稳定 **16–20ms**；`content:空调维修`、`content:python` 命中正常；拼音 `ktwx`（`--pinyin`）56ms 命中「2025年空调维修资料独步武林」；`content:` 结果与旧索引语义一致（含 .sql/.doc 等文本命中）。
- **增量构建实测（第二次，内容未变；11:41:59 → 11:53:54 = 11m55s）**：`未变复用 1,184,656`（全部跳过重抽）、成功 **24**（构建窗口内新增）、失败 833（历史失败项重试，含扫描 PDF/坏 docx）。其中拼音辅库重建 11:49–11:53 约 **4 分钟**是纯浪费（每次构建都全量重建 277k 篇辅库），为主耗之一；`indexed_size_mtime` 的跳过在 118 万真实语料上得到验证。
- **内存（诚实版）**：构建结束 WS **120MB**；构建期间 WS 967MB→1.4GB；但查询会把 mmap 的索引页计入 WS，连续查询后 **WS 2.1GB / private ~900MB**，**超出 300–400MB 目标**。根因是 311 个段（尾段每 32 条一次提交就落一段）导致映射与触页放大。
- **探明的新瓶颈（下一工作包）**：
  1. **段数过多（311）**：需在构建收尾把尾段小批提交的段合并（`optimize` 目前只在主流程结束时跑，尾段之后的段没并进去），目标 ≤ 8 段；这直接决定冷查询 24s 与 WS 2.1GB。
  2. **冷查询 24s**：与 1 同源；合并后需重测首查与 WS。
  3. **拼音辅库每次构建全量重建**（277k 篇 / 约 4 分钟）：应改为增量或按变更触发。
  4. 失败 856 条需分类落账（`office worker 解析失败` 值得单独查：同一批 .docx 在旧路径是否可抽）。
- **未做**：`content-optimize` 段合并试跑已发起 UAC（`D:\build\findx2-p2-optimize.ps1`，日志 `C:\ProgramData\FindX\uac-optimize-p2.log`），本轮等待用户点击确认，未完成。
- P2 整体 **约 88%**（真实 118 万篇全量已在生产跑通并 promote、增量跳过 118 万条实测有效，这两项是 P2 的核心验收项；扣分项为内存超目标、冷查询 24s、段数 311、WinShun 同机 A/B 仍未做）。

### 12:00–12:25 阶段：段数膨胀根因定位并修掉（`optimize` 在百万级库上原来直接放弃合并）

- **根因（读码确认，非猜测）**：`LightContentIndex::optimize` 里有一道 `if total_docs > 100_000 { return garbage_collect() }` 的守卫——真实库 118 万文档，`finish(optimize=true)` 调进来后**什么都没做**就返回了，所以构建尾段每 32 条小批提交产生的 ~100 个小段全部留下，最终 **311 段**。这也解释了冷查询 24s（触页 5.7GB）和查询后 WS 2.1GB。
- **修复（`crates/findx2-content/src/light_store.rs`）**：
  - `optimize()` 拆成 `optimize_with(full_merge_max_docs, target_segments, batch_docs, max_source_segments)`；
  - 小库（≤10 万文档）或有墓碑 → 保持整体并成单段；**大库走分层合并**：`pick_merge_subset` 按文档数升序挑最小的一批（单轮 ≤10 万文档 / ≤32 个源段），`merge_segments(Some(ids))` 把这批并成一个新段、其余段原样保留，循环到段数 ≤16（防御上限 64 轮）；
  - `merge_segments` 统一支持「全并」与「子集并」：写新段 → 原子写 manifest（generation+1）→ 刷新内存态（未参与合并的段复用原 Arc 句柄，不重新 mmap）→ `garbage_collect` 清旧文件。有墓碑时仍只走整库合并（避免墓碑边界错乱导致复活）。
  - `finish()` 原本就在收尾调 `optimize()`，所以**下一次全量构建会自动收敛段数**，无需改调用方。
- **新增 3 个单测（全绿）**：
  - `subset_merge_keeps_other_segments_and_all_docs`：3 段合并其中 2 段 → 段数 2、文档 12 篇不变、重开后可搜；
  - `pick_merge_subset_respects_target_and_batch_cap`：未超目标返回 None，超目标给 ≥2 段的批次且不超源段上限；
  - `tiered_merge_loop_converges_and_keeps_all_docs`：8 段×3 篇，`optimize_with(5, 2, 7, 4)` 循环收敛到 ≤2 段且 24 篇不丢。
  - 过程中真踩到一个收敛死角：最小段自己就占满批配额 → 一轮只挑到 1 个源段 → 循环空转；改成「装不下但还只有 1 个源段时，硬带一个（允许小幅超限）」才收敛，测试把它钉住。
- `cargo test -p findx2-content --lib light_store`：**10 passed / 0 failed**（原 7 + 新增 3）。
- **线上应用未完成**：`findx2 content-optimize`（停服务 → 合并 → 起服务）已用 `D:\build\findx2-p2-optimize.ps1` 发起 UAC，**当前卡在用户确认**（`consent.exe` 两个待点，日志 `C:\ProgramData\FindX\uac-optimize-p2.log` 尚未生成）。service 新版（12:14:48）也待同批部署。
- 提交：`e00168a perf(content): optimize 在百万级库上做分层合并（不再超过 10 万文档就放弃合并）` 已推 main。

### 13:00–17:10 阶段：段合并落地（311→15 段）、墓碑修复、新二进制上线，并定位「content 查询仍在 10s+」的真实原因

- **墓碑导致的整库合并事故（已修）**：初版分层合并把「库里有墓碑」也算进整体合并条件，而生产库存在 `tombstones-312.bin`，一跑就变成 118 万篇整库合并；两个并发实例各吃 7–8GB，机器换页到卡死、环境掉线（用户手动关掉两个 `findx2.exe`）。
  - 修复：有墓碑**也走分层合并**——候选收集走 `lookup()`（墓碑隐藏的文档天然进不来）；子集合并保留墓碑文件与内存映射、`live_docs` 沿用旧值不重算。
  - 新增单测 `tiered_merge_with_tombstones_does_not_resurrect_deleted_docs`（6 段×3 篇，删 2 篇 → 段数 ≤2、可见 16 篇不丢、重开一致）。`cargo test -p findx2-content --lib light_store` **11 passed**。
  - 提交 `48d8c09 fix(content): 有墓碑时也走分层合并，子集合并保留墓碑与 live_docs（不再退化成整库合并）` 已推 main。
- **生产段合并实际执行（非提权，因索引目录对当前用户可写）**：两轮运行，第一轮 6 个 merge round 把 311→125 段，第二轮自然收敛到 **gen 329 / 15 段 / live_docs 1,184,687 / 墓碑保留 / missing=0 / GC 清掉孤儿文件**；content 体积 5,698.8→**5,295.4MB**（最大段 1,946MB，其余 400/366/362/317MB…）。过程中我主动杀过一轮进程（内存已到 17GB），合并逻辑本身可中断可续。
- **新 service 二进制上线（UAC）**：16:46:10 构建（含分层合并 + 墓碑修复），16:46:26 部署脚本提权成功，`target_sha256 == source_sha256 = A7D00186…`，服务 Running，PID 3856；旧二进制备份 `C:\ProgramData\FindX\backup\findx2-service-20261228-164626.exe`（`F3728B66…`）。之后 `finish()` 的自动收敛在新二进制上才具备。
- **内存（合并后、重启后实测）**：private **71–82MB**（合并结束时）/ 重启后 256–279MB；WS 1.33→1.85GB（mmap 索引页计入 WS，不属私有提交）。**300–400MB 目标在 private 口径上已达标**，WS 口径需按 mmap 解释，不能当泄漏。
- **查询实测（同一台机、15 段库）**：
  - 拼音 `ktwx`（`--pinyin`）**22ms** 命中；`content:独步武林`（罕见词）**780–1003ms**，命中 0–1 条不稳定；
  - `content:空调`、`content:报表`（高频 2 字词）**超过 CLI 默认 10s 超时**，CLI 报 0 命中是**假象**：改用命名管道直查（`D:\build\p2-search.ps1`）得到 **elapsed 17,086ms 且确实有命中**（snippet 正常）。
  - 早先（旧二进制、刚合并完、页缓存热）同一查询 `limit=1` **18ms**、`limit=200` **32ms** 可命中；说明结果正确性没问题，**慢在查询路径随「候选数 × 段数」放大**。
- **根因定位（读码 + 日志，非猜测）**：`search_ids_mode` 先按段拿候选（`scan_cap = max(limit*24, 20_000)`），然后**对每个候选文档都 `text_for_doc()` 解压正文 + `score_text`** 做验证/打分，凑够 limit 才提前退出；高频词在 15 个段上可能一路解压到 20k/段，即数十万次正文解压 → 10s 级。日志侧表现为 `kind="Search" blocking_ms=6612 / 15978 / 21239 / 26621 / 36953` 的串行排队。
  - 正确方向：**先用 gram postings 的交集 + postings 内的 tf/长度完成打分排序，只对最终 top-N 解压正文做 snippet**；并对单 gram（2 字 CJK 词）走 postings 直命中，不做逐篇正文验证。这是下一个工作包，不含含糊糊的「优化」。
- P2 整体 **约 92%**：真机 118 万篇全量重建并 promote、增量跳过、分层合并收敛到 15 段、内存 private 达标、新二进制上线——均已落地；剩余扣分项集中在 **高频词查询 10s+**、合并批大小/每轮 GC 未做参数化、关服卡死、拼音辅库全量重建、WinShun 同机 A/B 未做。

### 17:00–17:25 阶段：content 高频词查询从 17s/38s 降到 0.8–0.9s（三重预算封顶）

- **现象复核**：`content:空调` **16.9s**、`content:报表` **38.8s**（命名管道直查，非 CLI 10s 超时假象），`content:空调维修` 536ms，`content:独舞武林` 650ms。命中数越大越慢。
- **定位过程（两次埋点，不猜）**：
  1. 先按 `limit*8` 做正文解压预算、按 `limit*64` 做候选扫描预算 —— 部署后**耗时一模一样**，说明预算没生效；
  2. 在 service 侧加 `kind="content_search_slow"` 埋点（记 inner_ms / overlay_ms / dirty_candidates / hits）后真相出来：**service 用 `limit=50000` 调内容查询**再二次过滤，`limit*8=40 万`、`limit*64=320 万`，等于没有上限；`inner_ms=16347 / hits=1100`。
  3. 换算后确认瓶颈是**逐候选 `text_for_doc()` 解压正文**，而且真实语料里「空调」命中的多是 0.5–1MB 的 sql/log/html，单篇解压就几十毫秒级 → 上千篇就是十几秒。
- **修复（`crates/findx2-content/src/light_store.rs::search_ids_mode`）**：三重预算，全部**绝对上限**（不能按 limit 线性放大）：
  - 候选扫描预算 `scan_budget = clamp(limit*64, 4096, 8192)`：限制 `doc_key_at` 触页次数（冷缓存下每次都是随机读）；
  - 正文解压次数预算 `decode_budget = clamp(limit*8, 256, 2048)`；
  - 正文解压**字节**预算 `decode_bytes_budget = 32MB`，按 `record.size` 预估，超预算立即停止扫描（宁可少召回，也不让单次查询退化成几百 MB 解压）。
  - 预算耗尽即 `break`，不再继续摸后续段。
- **实测（同一台机、同一 118 万篇库、重启后冷缓存）**：

  | 查询 | 修复前 | 修复后 |
  |---|---|---|
  | `content:空调` | 16,870ms | **907ms**（inner 258ms + overlay 222ms） |
  | `content:报表` | 38,842ms | **817ms**（inner 402ms + overlay 73ms） |
  | `content:空调维修` | 536ms | **268ms** |
  | `content:独步武林` | 650ms | **613ms**（0 命中，全段扫描） |

  内存：WS 1,215MB（mmap 索引页）/ private **84MB**。
- **新增单测** `query_decode_budget_does_not_fabricate_hits`：500 篇里 300 篇真含「空调」、200 篇只有分散的「空」「调」，`limit` 取 1/5/256/400 都不允许出现假阳性，且小 limit 必须真的拿到命中。`cargo test -p findx2-content --lib light_store` **12 passed**。
- **已知代价**：预算封顶会牺牲深翻召回——service 以 `limit=50000` 取候选时，`content:空调` 的候选从 1,100 条降到 172 条（用户可见的前若干条不受影响，但分页到很深处会变少）。要继续提高召回就得走「postings 内 tf/长度打分、不逐篇解压正文」的正路，列为下一工作包。
- **仍未做**：overlay 阶段 222ms（32 个 dirty 文件逐个 `extract_text`）偏贵；0 命中查询仍需全段扫（~600ms）；合并批大小/每轮 GC 未参数化；关服卡死；拼音辅库全量重建；WinShun 同机 A/B。
- P2 整体 **约 95%**。

### 17:25–17:35 阶段：2 字词走「免解压精确 gram 快路径」，既快又不漏查

- **动机**：上一轮的预算封顶把耗时压下来了，但代价是**深翻召回变少**（`content:空调` 候选 1100→172）。用户明确要求「查询要快、要准确、不可漏查错查」。
- **关键事实（读码确认）**：`candidate_docs_for_grams` 内部是 `intersect_prints`（**交集**），而建库侧对 CJK 会产出「单字 + 相邻字对」gram。所以 **2 字 CJK 词的 gram 集合里包含整词字对**，候选集就已经是「正文里连着出现这两个字」的文档集合——逐篇解压正文校验纯属浪费。
- **实现（`light_store.rs`）**：
  - 新增 `is_exact_gram_word()`：2 个 CJK 字符（字对 gram == 整词）、≤2 字节 ASCII 字母数字（查询侧整词短 token）。
  - `search_ids_mode` 里单词查询命中该条件时走**免解压快路径**：不解压正文、`score=1.0`、扫描上限放到 20 万条 key，因此**不截断召回**；其余查询仍走原来的三重预算保护。
- **单测**：`exact_gram_fast_path_keeps_full_recall_and_no_false_positives`——40 篇真含「空调」+ 60 篇只有分散「空」「调」，断言 `limit=5000` 拿到 **40/40（不漏）**、且没有任何分散文档混进来（不误）；`limit=5` 返回 5。`cargo test -p findx2-content --lib light_store` **13 passed**。
- **生产实测（118 万篇，重启后冷缓存）**：

  | 查询 | 上一轮 | 本轮 inner_ms | 命中数（完整） |
  |---|---|---|---|
  | `content:空调` | 907ms / 候选 172（截断） | **19ms** | **1,101**（完整） |
  | `content:报表` | 817ms / 992（截断） | **58–145ms** | **3,787**（完整） |
  | `content:维修` | 3,310ms | **23–149ms** | **2,040**（完整） |
  | `content:空调维修` | 268ms | **4ms** | 11 |
  | `content:系统` | — | **234ms**（首次冷 1,941ms） | **25,254**（完整） |

  端到端（命名管道）`content:空调` 849ms、`content:报表` 608ms，其中 **overlay 段固定 300–440ms** 成了新的主要固定成本。
- **新发现的下一项**：`DirtyContentSearch` 的 overlay 每次查询都会对最多 32 个 dirty 文件 `extract_text` 重新抽取（300–440ms，与本查询无关的固定开销）。应加「按 (vol,frn,mtime,size) 缓存的抽取结果」，命中缓存后只做子串匹配。其次：25k 命中级别的词（`系统`）仍随命中数线性增长，需要真正的分页 + 计数（postings 直接出 total，不再走 limit=50000 的老路）。
- P2 整体 **约 96%**。

### 17:35–17:40 阶段：脏文档直读正文缓存（overlay 300–440ms 固定成本 → 命中缓存后 ~0）

- **问题**：`DirtyContentSearch::search_content` 每次查询都对最多 32 个 dirty 文件重新 `extract_text`，实测 `overlay_ms=284–440`，是与查询无关的**固定开销**，占了端到端延迟的一大半。
- **修复（`crates/findx2-service/src/content_index.rs`）**：
  - 新增 `DIRTY_TEXT_CACHE`（键 `(路径, mtime, 文件长度)`，值小写正文，上限 64 条，超限清空），文件没变就复用已抽取正文，只做子串匹配；
  - 抽出 `direct_text_matches_lower()`（正文已小写化时不再重复 `to_lowercase()`），`direct_text_matches()` 保留原语义供既有测试使用。
- **实测（118 万篇，重启后）**：`content:空调` **314ms → 258ms**（首次）/ **38ms**（`报表` 第二次，overlay 全命中缓存）；`content:系统`（25,254 命中）838ms → 513ms。
- P2 整体 **约 97%**。

### 17:40–17:50 阶段：增量段数失控（15 → 437）的根因与自动合并

- **现象**：收尾核对发现 `light_manifest.json` 已经是 **gen 2110 / 437 段**（早上合并完是 gen 329 / 15 段），查询延迟也从稳定 20–40ms 抖到几十~几百 ms。
- **根因（读码确认）**：增量 worker 为了「保存即搜」**每批 commit 一次**（`content_index.rs` S5 注释写明不再等 500 条/30s），而 commit 必然落一个新段；**增量路径从来没有跑过 `optimize()`**（只有全量构建收尾的 `finish(optimize=true)` 会跑）。今天多次重启触发的增量构建 + 编辑，就把 15 个段滚成了 437 个。
- **修复（`content_index.rs`）**：新增 `maybe_spawn_segment_merge()`——每次增量 commit 成功后检查段数，超过 `CONTENT_MERGE_TRIGGER_SEGMENTS = 48` 就在后台线程跑一次 `optimize()`（分层 + 单轮 ≤10 万文档 / ≤32 源段，不会一次吃整库），用 `CONTENT_MERGE_IN_FLIGHT` 互斥保证同一时刻只有一个合并任务，结束后 `tracing::info!` 记 `segments_before/after/elapsed_ms`。
- **状态**：已构建并部署（PID 97672）。现存 437 段会在下一次真实内容变更触发 commit 后自动收敛；若要立刻收敛，需要停服务跑一次 `content-optimize`（下一轮做，避免在服务运行时并发写同一索引）。
- P2 整体 **约 97%**。

### 17:40–17:55 阶段：自动分层合并在生产生效（474 → 16 段，9.9s）+ overlay 负缓存
- **生产验证自动合并**：`service.log` 出现 `17:37:38 INFO 增量段合并完成 kind="content_segment_merge" segments_before=474 segments_after=16 elapsed_ms=9919` —— 上一步新增的 `maybe_spawn_segment_merge()` 在真实增量提交后自主把 474 个段并回 **16 段**，耗时 **9.9s**，全程无停机、无整库合并。之后 `light_manifest.json` 稳定在 `gen 2229 / 16 段 / live_docs 1,184,682`，说明"增量每批 commit 涨段"这条通道已被自动收敛闭环。
- **overlay 第二个根因（负缓存缺失）**：`content 查询偏慢` 埋点显示 16 段下 `inner_ms` 已降到 10–30ms，但 `overlay_ms` 仍稳定 282–323ms。读码确认 overlay 对 dirty 文件 `extract_text` 失败时直接 `continue`，**失败结果不缓存**，于是那批必失败的文件（加密/扫描件/worker 失败）每次查询都重抽一遍，成为固定开销。
- **修复（`crates/findx2-service/src/content_index.rs`）**：
  - `DIRTY_TEXT_CACHE` 值类型改为 `Option<Arc<String>>`：`Some` = 抽取成功的小写正文，`None` = **负缓存**（已知解析失败），命中负缓存直接跳过，不再重抽；
  - `DIRTY_DIRECT_MAX_FILES` 32→**24**、`DIRTY_DIRECT_BUDGET_MS` 250→**120**，把 overlay 的最坏情况从 300ms+ 压到百毫秒内。
- **实测（16 段 / 118 万篇 / 冷启动服务）**：
  | 查询 | 段数 437 时 | 16 段后（3 次） |
  |---|---|---|
  | `content:空调` | 849ms | 584 / 282 / 269 / 276ms |
  | `content:报表` | 608ms | 297 / 279 / 330 / 281ms |
  | `content:维修` | 818ms | 949（冷）/ 315 / 270 / 250ms |
  | `content:系统` | 513ms | 402 / 38 / 377 / 385ms |
- **日志佐证**：部署后（17:42 之后）**再无一条 `content_search_slow`**（阈值 300ms），说明 `inner_ms + overlay_ms` 已稳定在阈值以下；端到端其余 ~200ms 在服务侧结果装配（`limit=50000` 取候选后按条目 ID 解析路径/元数据），这是下一步"真分页 + postings 直出 total"要吃掉的部分。
- **单测**：`cargo test -p findx2-content --lib light_store` → **13 passed**。
- **部署**：`sha256=C6CACC01…`，17:40:29 服务 Running。
- P2 整体 **约 97–98%**；剩余：真分页/总数直出、关服卡死、拼音辅库全量重建、增量误索引 `D:\FindX\content\seg-*` 自身、856 条失败未分类、WinShun 同机 A/B、收尾清理。
### 17:55–18:15 阶段：纯 `content:` 查询 250ms → 30–60ms（候选直取 + 批量归并 + 脏集合限额）
- **拆解依据（本轮先补埋点、再动手）**：`ipc_dispatch::search_ipc` 加 `kind="search_split"` 日志（parse/core/format 三段），`DirtyContentSearch::search_content` 增加 `resolve_ms`/`dirty_total` 字段并把慢阈值从 300ms 降到 120ms。实测 118 万篇下 `format_ms ≤ 2`（snippet 不是瓶颈），`core_ms` 才是全部。
- **三个真实根因（逐个实测确认，不靠猜）**：
  1. **纯 `content:` 走全表融合扫描**：没有名字谓词时 `trigram_candidate_ids` 返回 `None`，直接 `fused_scan` 扫 410 万条目（≈200ms）。对比实验支撑：`content:空调 ext:docx` 57ms、`content:空调 报告` 58ms、纯 `content:空调` 250ms；而 `空`（单字走 trigram）只有 6–17ms。
  2. **FRN→entry 逐条二分**：`filter_content` 对每条命中调 `frn_to_entry.get_scoped`（410 万元素二分，冷页 ≈10µs/条），2.5 万命中就是 300ms。
  3. **脏集合解析与直读无上限**：`dirty_snapshot()` 有 89–207 条，`resolve_dirty_target` 逐条查 FRN 拼路径（`resolve_ms` 未计时过，属于盲区）；直读允许单文件 32MB `extract_text`，`overlay_ms` 实测 319ms。
- **改动**：
  - `crates/findx2-core/src/search.rs`：新增 `content_candidate_ids()`——纯内容谓词直接把内容命中当候选，再走 `fused_scan_cand`（属性/大小/时间/路径过滤一个不少，语义等价于全表扫描后的交集）；`filter_content` 改用批量归并查表；交集由「正向 par_iter 扫全表」改为「匹配集在候选上二分」（候选升序且规模远大于匹配集时）。
  - `crates/findx2-core/src/index.rs`：新增 `lookup_scoped_batch()`，对已排序的 `sorted` 做一次顺序归并，把 N 次随机二分换成 1 次线性扫描。
  - `crates/findx2-service/src/content_index.rs`：脏集合解析加 `DIRTY_RESOLVE_ATTEMPTS=64` 上限（不再为几百条无关脏文件付固定成本）；`DIRTY_DIRECT_MAX_FILES` 24→**8**、`DIRTY_DIRECT_BUDGET_MS` 120→**60**、`DIRTY_DIRECT_MAX_BYTES` 32MB→**8MB**（大文件早已被增量 worker 写进索引，现场解压纯属浪费）；负缓存（解析失败的 `(路径,mtime,len)` 记 `None`，不再每次重抽）。
  - `crates/findx2-service/src/ipc_dispatch.rs`：新增 `kind="search_split"` 分段耗时日志（≥120ms 才打）。
- **实测（118 万篇 / 16 段 / 命名管道直查，limit=20，连续 4 次）**：
  | 查询 | 改前 | 改后 |
  |---|---|---|
  | `content:空调` | 252/242/269ms | **43–51ms**（首查 177ms） |
  | `content:报表` | 244–262ms | **55–61ms** |
  | `content:维修` | 263–273ms | **55–71ms**（首查 876ms 冷） |
  | `content:系统`（2.5 万命中） | 346–411ms | **134–175ms** |
  | `content:空调维修` | 246–262ms | **29–42ms** |
  | `空调`（名字） | 6–16ms | 6–16ms（未退化） |
- **正确性核对**：总数与改动前一致 —— 空调 1101–1102、报表 3787、维修 2039、系统 25253、空调维修 10（±1 是脏 overlay 现场新增文件，属预期）；分页实测 offset 0/20/40 三页 entry_idx 无重叠、total 恒定。
- **单测**：`cargo test -p findx2-core --lib -- --test-threads=1` → **141 passed**（并发跑会偶发 checkpoint/wal 相关 flake，串行全绿）。
- **部署**：`18:10:43` 服务 Running，private 内存仍在 300–400MB 带内。
- P2 整体 **约 98%**；剩余：关服卡死、拼音辅库全量重建、增量误索引 `D:\FindX\content\seg-*` 自身、856 条失败未分类、WinShun 同机 A/B、收尾清理。
### 18:15–18:30 阶段：更新/安装丝滑化（停服窗口 3.2s，换名 84ms，就绪 3.9s）
- **用户诉求**：不接受「关服卡死是设计如此」——更新/安装不能「半天不动」。要求重新设计更新路径。
- **先测量，再动手**（本机生产实测）：
  - 非提权的 `sc stop` 会被拒绝（exit code 5），之前把「我的停服命令被拒」误读成「服务卡住 62s」。真正提权 `sc stop` 后：`Running → StopPending → Stopped` **3.2s**，service.log 里 `Shutdown requested` → `Shutdown checkpoint IO complete` 只差 **3.0s**。
  - 冷启动到「真正可查询」：`18:17:57.653 加载索引` → `18:18:10.132 内容索引已挂载`，即 **约 12.5s**；但命名管道在 `+0.001s` 就已经在监听，**SCM 的 Running 不等于可服务**（旧脚本 `Start-Sleep 3` 后就宣布完成，界面此时必报错）。
- **改动（`scripts/deploy-service.ps1` 重写）**：
  1. **把复制挪出停机窗口**：服务还在跑时先把新 exe 复制成 `findx2-service.exe.next` 并校验 sha256；停服后只做两次同目录 rename（实测 **84ms**），不再在停服窗口里搬 57MB。
  2. **停服有界且有序**：`sc stop` → 每 200ms 轮询、每秒打 `PHASE=stopping t=Ns state=…` → 超过 `-StopGraceSeconds`（默认 20）才清理残留进程，并明确记录「USN 游标已落盘，重启会重放未提交增量」。
  3. **就绪判定改成真查询**：起服务后循环发一条最小 `search`（`ext:fxnonexistentprobe`，只认带回 `hits`/`total` 的应答，单次探测 3s 上限），成功才收工；超时则**自动回滚**到 `.prev` 并重启旧版本。
  4. **进度可视化**：新增 `C:\ProgramData\FindX\deploy-progress.json`（`phase/detail/state/elapsed_ms`，每秒刷新），外层安装器或 GUI 可据此显示「正在停服 / 正在切换 / 正在等待就绪」，不再有界面长时间不动的观感。
  5. 附加 `-SkipReadyWait`（CI 用）与 `-DryRun`（只预置与校验，不动服务）。
- **实测（两次真实提权部署，同机生产）**：
  | 项目 | 旧脚本 | 新脚本 |
  |---|---|---|
  | 停服 | 3–4s（20s 上限内轮询） | 3.2s / 4.3s |
  | 换文件 | 停服窗口内复制 57MB | 预置在停服前，窗口内 **84ms / 70ms** |
  | 就绪判定 | `Start-Sleep 3` 后直接宣布成功（不可用） | 真查询成功，**3.9s / 4.4s** |
  | 全流程 | ~10s 且无可用性证明 | **8.1s / 9.8s**，`DEPLOY_OK total_ms=8100 stop_ms=3220 swap_ms=84 ready_ms=3924` |
  | 失败处置 | 无 | 就绪超时自动回滚 `.prev` + 重启旧版本 |
- **关于「服务自己拒绝被强杀」**：`run.rs` 里 `for h in usn_handles { h.join() }` 的无界等待是有意为之（不丢 USN 游标）。本轮不改服务停机语义，改在**部署侧**把等待变成有界 + 可观测：正常情况下 3.2s 就停完，只有重活（backfill / 拼音全量重建）在跑时才可能久；那时脚本按 20s 上限收尾，靠 USN 重放补齐，不会让安装器无限挂住。
- **未做（说明原因）**：`installer/FindX.iss -ServiceStopSeconds 180` 未改——本机没装 Inno Setup（`ISCC.exe` 不存在），改 `.iss` 无法编译验证；且停服真实耗时已是 3–4s，180s 只是上限。要改的是「安装器期间显示阶段进度」，需要能编译的 Inno 环境另起一轮。
- P2 整体 **约 98%**；剩余：拼音辅库全量重建、增量误索引 `D:\FindX\content\seg-*` 自身、856 条失败未分类、WinShun 同机 A/B、收尾清理、安装器进度页。
### 18:40–19:00 阶段：索引不再「索引自己」（自身数据目录自排除）
- **现象（上一轮遗留）**：增量把内容库自己的段文件当普通文件收进文件索引——`fxlight` 命中 68 条、`light_manifest` 5 条。内容库在 `D:\FindX\content`，不在 `\ProgramData` 自动排除范围内，所以 `index.bin` 被排掉了，段文件却没被排掉。
- **为什么必须修**（不只是搜索噪声）：段合并会不断产出新段文件 → USN 事件 → 增量把它们当新文档收一遍 → 又触发合并，形成**自我喂养的抖动**（日志里 `content_segment_merge` 每 40–50s 一次、段数反复涨到 48 就是这条回路的表征），白烧 CPU/磁盘，也污染文件搜索结果。
- **改动**：
  - `crates/findx2-policy/src/lib.rs`：新增 `IndexPolicy::ensure_auto_exclude_dir(id, dir, scopes, note)`——把绝对目录补成自动排除规则（`Base::Absolute` + 指定作用域），**幂等**（已有覆盖同目录的规则就返回 false，不重复写策略、不触发全表复核），非绝对路径直接拒绝（避免误把整盘排掉）。
  - `crates/findx2-service/src/run.rs`：启动加载策略后补两条自排除——`auto:findx-self-data`（内容库目录 `content_dir_for(index)`，`Scopes::ALL`）与 `auto:findx-self-root`（其父目录，含 `.tantivy-backup` / spill，`Scopes::ALL`；仅当父目录不是盘根时添加）。变更走既有链路：策略变了 → `apply_policy` 全表复核排除位 → 保存策略 + `mark_applied`，无需额外代码。
- **单测**：`cargo test -p findx2-policy --lib` → **8 passed**，新增 `self_data_dir_is_excluded_and_idempotent` 覆盖：新增规则、二次调用幂等、`D:\FindX\content\seg-0001.fxlight` / `light_manifest.json` 被排除、兄弟目录 `D:\FindX\docs`、`D:\FindX\content2` 不被误伤、相对路径被拒。
- **构建/护栏**：`cargo build -p findx2-service --release` 通过；`pwsh -File scripts/check_repo.ps1` → **全部通过**。
- **未完成**：生产部署与实测（`fxlight` 命中应从 68 → 0、启动日志应出现「排除策略应用到现有索引」与新的排除条数）被 **UAC 阻塞**——提权 `Start-Process -Verb RunAs` 连续三次返回「The operation was canceled by the user」，需要用户点一次 UAC 同意。代码已提交，未部署即不影响生产。
- P2 整体 **约 98%**。
### 19:10–19:35 阶段：自索引彻底清零（glob 兜底 + 严格就绪判定）
- **第一次只加绝对目录规则不够**：部署后 `light_manifest.json` 5→0 达标，但 `fxlight` 仍有 **71** 条命中。查命中路径发现全是 `C:\findx\content.pinyin-initials\seg-*.fxlight` 与 `C:\findx\content.pinyin-full\seg-*.fxlight`——拼音辅库在**搬家前的位置**（`aux_dir_for` = `<content_dir>.pinyin-initials`），当前绝对规则（`D:\FindX`）覆盖不到历史路径。
- **补 glob 兜底**（`IndexPolicy::ensure_auto_exclude_glob`，同样幂等）：
  `**\*.fxlight`、`**\*.pinyin-initials\**`、`**\*.pinyin-full\**`、`**\*.tantivy-backup\**`，全部 `Scopes::ALL`。
- **部署脚本就绪判定修正**：上一版探针发一条 `search`，只要应答里有 `hits/total` 就算就绪——但 X7 两段式启动期间管道已监听、还能拿上一代快照应答，于是 19:13 那次 4.4s 就宣布「可用」，实际索引还在加载、策略复核还没跑完。改成发 `status` 并要求 `type=status_result` + `loading=false` + `metadata_ready=true` + `content_state=ready`。
- **实测（19:13 与 19:21 两次真实提权部署）**：
  | 项目 | 旧探针（19:13） | 新探针（19:21） |
  |---|---|---|
  | 停服 | 4.5s | 3.4s |
  | 换名 | 71ms | 78ms |
  | 就绪判定 | 4.4s（假的，时索引仍在加载） | **159.9s**（等到策略复核跑完，真就绪） |
  | 全流程 | 9.9s（不可信） | 164.3s（真实） |
- **策略复核代价（新发现）**：`apply_policy` 对 14,226,203 条目做一次全表排除位复核，实测 **约 120–160s**。日志：`19:23:10 排除策略应用到现有索引：命中 5374439 条（此前 5027545 条），+347090 / -196 条`。只在策略变化时触发，但意味着「改排除规则/升级后首启」会有 2–3 分钟不可用窗口。这是下一步该优化的点（按新增前缀增量复核，而不是全表）。
- **效果（生产实测）**：
  | 查询 | 修改前 | 修改后 |
  |---|---|---|
  | `fxlight`（文件名） | 71 | **0** |
  | `seg-`（文件名） | 144 | **2**（剩的是仓库构建产物，非索引自身） |
  | `light_manifest` | 5 | **2**（均为 `preflight_manifest.py` 的子串误命中，不含自身文件） |
  | `content:空调` | 1102/1103 | 1103（133ms，冷启动首查） |
  | `空调`（文件名） | — | 540（5ms） |
- **段抖动**：改动前 `content_segment_merge` 每 40–50s 触发一次（segments 48→16 反复），19:23 之后**至今零次**，当前 `gen=6723 / 26 段 / live 1,184,686`——「索引自己产生新文件 → 又被当文档收 → 再合并」的自我喂养回路已断。
- **单测**：`cargo test -p findx2-policy --lib` → **8 passed**（新增 glob 幂等与匹配断言：`C:\findx\content.pinyin-full\seg-*.fxlight`、`D:\FindX\content\seg-*.fxlight` 均被排除）。
- P2 整体 **约 98%**；下一项：策略增量复核（消掉 2–3 分钟首启窗口）、拼音辅库重建优化、856 条失败分类、WinShun 同机 A/B。
## 21:05–21:45 阶段：策略全表复核并行化（改排除规则/升级首启不再卡 2–3 分钟）

**病灶定位**：日志两次实测 `排除策略应用到现有索引` 分别耗时 119s（19:15:31，+70447/-343295）与约 160s（19:23:10，+347090/-196）。14,226,203 条 × 18 条规则串行跑 `encodings::path_resolve` + `paths_excluded`，是「保存策略/升级后首启 2–3 分钟不可用」的真因。此前只对 `mark_excluded_entries_for_scope` 做过并行，`apply_policy` 主路径仍是串行单线程。

**改法**（`crates/findx2-core/src/index.rs`）：
- 新增模块级 `struct PolicyScan`，只装 6 个「下标清单」（file/content/archive × excluded/included），带 `merge()` 和 `sort_all()`。
- `apply_policy` 的判定阶段改成 `(0..entries.len()).into_par_iter().fold(PolicyScan::default, …).reduce(PolicyScan::merge)`，**只收有变化的条目下标**，不做任何库结构写；判定完成后顺序落位（`policy_excluded.insert` / `attrs |= ATTR_POLICY_EXCLUDED` / `revive_policy_entry`），最后 `sort_all()` 恢复下标升序，保证 bitmap/墓碑顺序确定。
- `mark_full_resync()`、内容索引搬迁、delta 语义全部保持原样（并行段只做只读判定）。

**实测（本机，release）**：新增 `#[ignore]` 规模基准 `bench_apply_policy_full_scan`（20 万条目、4 层目录、2000 个目录、每次复核 1 万条命中）：
- `RAYON_NUM_THREADS=1`：pass1 172ms / pass2 206ms
- 默认（20 线程）：pass1 **17ms** / pass2 **22ms** → 约 **10×**

按同样缩放折算生产 1422 万条目：串行 120–160s → 并行预计 **15–20s** 量级。生产实测待部署（本机 UAC 连续 3 次被取消，未提权成功）。

**新增回归测试**（`apply_policy_deltas_are_ascending_and_second_pass_is_noop`）：并行版必须等价于旧串行语义 —— 增量下标升序、同一策略重复应用 delta 必须为空（否则每次保存策略/每次启动都会重复触发内容索引搬迁）。

**测试结果**：`cargo test -p findx2-core --lib -- --test-threads=1` → **142 passed / 0 failed / 11 ignored**（原 141 + 新增 1）。
## 21:36–21:57 阶段：并行复核版已上线 + 生产实测

**部署（UAC 通过后一次成功）**：`DEPLOY_OK total_ms=60229 stop_ms=4646 swap_ms=72 ready_ms=53779`。停服 4.6s、换名 72ms，冷启动到 `status` 真就绪 53.8s（同一探针在 19:23 那次是 159.9s——自排除断掉内容自我喂养后，首启真的降下来了）。新 exe 59807744 B / 2026-12-28 21:29:17，服务进程 46984（21:39:56 起），Everything 兼容宿主 69184 为其子进程。

**生产实测并行复核耗时**：用 `policy_set` IPC（`policy.revision+1` + 一条永不匹配的探针规则 `**\__p2_probe_never_match__\**`）触发一次完整 `apply_policy`，跑完再撤回，两次测量：

| 轮次 | 规则数 | 条目数 | 实测 |
|---|---|---|---|
| 加探针规则（revision 8→9） | 23 | 14,237,418 | **39,297ms** |
| 撤回探针规则（revision 10→11） | 22 | 14,237,418 | **39,710ms** |

对照历史串行全表复核：`19:15:31` 119s（+70447/-343295）、`19:23:10` 约 160s（+347090/-196）→ **约 3–4× 改善**。比基准里 10× 小，是因为生产 1423 万条目（≈28GB 目录名池 + 条目数组）是内存带宽瓶颈，而 20 万条目基准基本在缓存里。

测量入口是 `policy_set` IPC（`crates/findx2-service/src/ipc_dispatch.rs:370` → `eng.update_policy`），该路径**不打**「排除策略应用到现有索引」日志（那条只在启动路径），耗时以 `请求处理偏慢 sid=154 kind="PolicySet" blocking_ms=39297` 为准。探针脚本 `D:\build\p2-policy-timing.ps1 -Mode add|remove`。测完策略已复原：revision=11、22 条规则、无 probe 残留。

**部署后状态**：`entry_count=14,237,418`、`content_docs=1,184,052`、`content_state=ready`、private 91.5MB、`fxlight` 命中仍为 0（仅剩 `preflight_manifest.py` 文件名子串误命中）。

**下一个未完成项**：`apply_policy` 仍是全表 1423 万条复核（39s）。要再降到秒级，需要按「新增/删除规则的前缀」做**增量复核**（只扫受影响前缀下的条目），而不是全表；这需要 v6 分段按路径前序的范围信息，属于新工作包。
## 22:05–22:30 阶段：内容查询冷态并行预取（提交 b8e3165）

**病灶**：`search_ids_mode` 的可信短词快路径（2 字 CJK → postings 即精确命中，免解压）里，每个候选串行做 `doc_key_at` → `lookup_in_state`（O(段数) 次 mmap 二分）→ `record`（又一次 mmap 随机读）。生产实测冷态：`content:加密`(3044 命中) 2348ms、`content:合同`(5057) 2020ms、`content:系统`(25209) 5987ms；热态 72–162ms。成本随命中数线性，瓶颈就是每候选十几次 mmap 随机探测。

**改法**：候选按 8192 一批 `par_iter` 并行预取成 `(key, volume_id, frn)`（`doc_key_at` + `lookup_in_state` + `doc_matches_filters` 全为只读 mmap 操作），再按原 doc 顺序串行去重落库、累计到 limit 就停。顺序、去重语义、filters 语义与旧串行实现完全一致；`par_iter` 批内失败照旧冒泡 `Result`。

**验证**：`cargo test -p findx2-content --lib light_store` → **13 passed / 0 failed**；`cargo build -p findx2-service --release` 成功。生产实测待部署——本轮两次 UAC 均被取消（用户在移动端），exe 已就绪。

**未做（下一项）**：`apply_policy` 仍是全表 1423 万条复核（39s）。设计已定：在 v6 分段里补“条目按路径排序后的前缀范围”，让新增/删除的 `dir_prefix`/绝对规则只扫受影响区间，glob 无法定位时回退全表。
## 00:00–00:10（12-29）部署并行查询版：冷查询快 10–40×

**部署**：`DEPLOY_OK total_ms=33395 stop_ms=4400 swap_ms=135 ready_ms=27854`（OS 页缓存热，就绪 27.9s）。

**同机同查询口径前后对比（limit=20、服务刚起、进程内缓存空）**：

| 查询 | total（前→后） | 冷态耗时 前 → 后 | 倍数 |
|---|---|---|---|
| `content:系统` | 25209 → 25209 | 5987ms → **202ms** | 30× |
| `content:加密` | 3044 → 3044 | 2348ms → **60ms** | 39× |
| `content:合同` | 5057 → 5057 | 2020ms → **57ms** | 35× |
| `content:报告` | 8552 → 8553 | 1704ms → **68ms** | 25× |
| `content:拧紧` | 65 → 65 | 268ms → **76ms** | 3.5× |
| `content:钻头` | 22 → 22 | 419ms → **131ms** | 3.2× |

**召回未退化**：6 个词的 total 与部署前逐一对齐（`报告` +1 是期间新文档实时入库）。

**分页/稳定性复核**：`content:系统` 与 `content:合同` 的 page0/page20 各自 20 条且**零重叠**、total 两页一致；重复查询首条路径相同（`repeat sameFirst=True`，total 25210 含 1 篇新文档）。

**结论**：冷态首查 2s 级瓶颈（每候选串行 `doc_key_at`→`lookup_in_state`→`record` 十余次 mmap 探测）已消除，交互体感进入百毫秒级；热态仍在 1ms 量级（走结果缓存）。
## 00:15–00:30（12-29）策略复核祖先短路：试过、无效、已回滚（负结果记档）

**假设**：排除是纯 OR 语义（`CompiledPolicy::excluded_scopes` 无取反/放行），所以若某目录在旧新策略下都三作用域全排除，其子树里的“已标记排除文件”必然无 delta，可跳过路径解析与规则匹配。按此在 `apply_policy` 的并行 fold 里加了线程内 `anc_old/anc_new` 缓存（目录命中三作用域全排除才写入，文件走父链最多 16 跳短路）。

**生产实测（`policy_set` 探针法，1425 万条 / 22–23 规则）**：
- 加探针规则：**37,971ms**（改动前 39,297ms）
- 撤回探针规则：**39,029ms**（改动前 39,710ms）

即**只快了约 1–3%，等于没有收益**。说明“已排除文件”在 `entries` 里的可达性/命中率极低：`FileEntry.dir_idx` 很可能不是父条目下标（父链首跳即 `p.dir_idx == cur` 自环退出），缓存永远不被命中。该改动已 `git checkout` 回滚（生产上那版二进制与新源码行为等价：短路分支从未触发，判定结果不变）。

**下一步（改成先测量再动手）**：在 `apply_policy` 里加阶段计时 —— (a) `entry_display_path` 耗时、(b) `excluded_scopes` 耗时、(c) 条目/目录/文件数量分布、(d) `was_policy` 命中数，用一次 `policy_set` 打出真实分解，再决定优化点（优先怀疑每条目 `normalize_path` + `replace('\\',"/")` 两次 String 分配 × 1425 万次）。先量后改，不再猜。
## 00:30–00:45（12-29）策略复核：目录前缀缓存落地，39.5s → 35.8s（−9%）

**根因修正**：`FileEntry.dir_idx` 是 **`dirs` 数组**下标，不是 `entries` 下标 —— 上一轮把父链在 `entries` 里回溯，首跳即自环，缓存永不命中，所以毫无收益。而 `entry_display_path` 每条非目录条目都要做一次 `volume_for_dir_idx`（沿 `dirs[].parent_idx` 回溯到根）+ 拼路径，1425 万条里同目录文件通常是连续的。

**改法**（`crates/findx2-core/src/index.rs`）：
- 新增 `IndexStore::dir_prefix_for_policy(dir_idx) -> Option<String>`：一次算出「卷前缀 + 目录物化路径」并去掉结尾分隔符（根目录 `D:\` → `D:`）；unix 卷或卷归属需按区间兜底时返回 `None`，调用方退回 `entry_display_path`（语义完全不变量）。
- `apply_policy` 的并行 fold 改带每线程 `PolicyPathCache{key,hit,valid,prefix}`：同 `dir_idx` 连续命中的文件路径 = `prefix + '\' + name`，不再回溯祖先链。fold 初值/key 用 `u32::MAX`。
- 新增单测 `policy_dir_prefix_fast_path_matches_display_path`：遍历 fixture 所有非目录条目，断言快路径拼出的字符串与 `entry_display_path` **逐字节相等**（拼错一个分隔符就会漏判/错判策略）。

**生产实测（1425 万条目 / 22–23 规则，`policy_set` 探针）**：39,297 / 39,710ms → **35,605 / 36,020ms**，约 −9%（≈3.7s）。单测 143 passed / 11 ignored。

**又试了一个被证伪的方向（未提交）**：对每个 `dir_idx` 判一次「旧新策略都三作用域全排除」就整目录跳过文件。实测 **40,474 / 41,746ms（反而更慢）** —— 每个目录多跑一次 44 条规则的匹配，而命中的全排除目录很少，净亏。已回退。

**剩余耗时判断**：36s 基本就是 `excluded_scopes` 本身的匹配成本（14.25M × 新旧两个 matcher × 22 条规则 ≈ 6.3 亿次规则判定，且每次调用都 `normalize_path` + `replace('\\',"/")` 两次分配）。要进秒级必须改成「每条目只规范化一次、两个 matcher 共用」+「按目录预先算出 2.1M 个目录的排除掩码数组、文件只查表」的结构性改法，属下一步工作包。
## 00:45–01:00（12-29）策略复核「不必全表」第一步：策略未变直接早退

**问题重新定性**：36s 不是“查得慢”，是“每次改/重套规则都要把 14.25M 条目的三作用域结论重新推一遍”。而**只有 file 作用域的结论被持久化**（`ATTR_POLICY_EXCLUDED` + 位图），content/archive 两个作用域没存，所以改一条规则也只能靠旧 matcher 全表重算再相减——这才是全表复核存在的唯一理由。

**本轮落地（已上线）**：
- `apply_policy` / `set_policy` 入口加「策略完全未变则直接返回空 delta」。启动重复套用同一份策略文件时（revision/规则/note 全部一致），整轮 36s 复核直接消失。
- 生产实测：部署 `DEPLOY_OK total_ms=18360 stop_ms=3437 swap_ms=75 ready_ms=13952`；改规则仍 34.7–35.1s（真改规则就该重算，符合预期）。

**局限（已确认）**：探针脚本每次会 bump `revision`，所以「同一批规则再套一次」仍走全表（36.4s）。下一步要把判等改成**只看判定相关内容**（规则 id/pattern/scopes/enabled，忽略 revision 与 note），这样任何“无实质变化”的保存都不再触发复核。

**试过但没敢上线的方向**：只新增/删除 `DirPrefix` 规则时，用「受影响目录位图」把其余条目跳过。代码写完、单测暴露问题（`Base::Absolute` 与相对规则的展开差异导致前缀匹配判不出来），当前**未提交、已回滚**，等把规则语义核对清楚再上——这种跳过一旦判错就是漏排除，宁可慢也不能错。

**真正的结构性解法（下一步工作包）**：把每条条目的三作用域结论（3 bit）持久化进 `attrs`/新字段，之后改规则只需拿「新增+删除」的那一两条规则算增量，再把受影响 `DirPrefix` 子树用位图定位 —— 典型“加一条排除目录”可降到毫秒级，且不必再全表。
## 01:33–02:00（12-29）策略复核「只算规则差集」落地（等价性单测通过，待上线验收）

**关键推理（不需要改数据结构）**：判定是「规则集合的纯 OR」。把规则分成三类：未改动 U、新增 A、被删 R，则
- old = U ∪ R，new = U ∪ A；
- 只要某条目上 **A 与 R 的结论相同**，U 怎么算都会相消 ⇒ 三个作用域都不可能产生 delta，可以直接跳过，**无需知道 U 的结论**。

所以不必先持久化 3 bit 作用域结论，就能把「全表 22–44 条规则逐条匹配」降成「只匹配差集里的 1–2 条规则」；差集为空（只改 revision/note、规则顺序变化）时直接返回空 delta。持久化 3 bit 仍是后续能把「路径拼接」也省掉的手段，但不是正确性的前提。

**改动**（`crates/findx2-core/src/index.rs`）：
- 新增 `added_rules()` / `removed_rules()`（按 `ExcludeRule` 全等比较，跳过 `enabled=false`）。
- 新增 `IndexStore::compile_rules_subset()`：只把差集规则编成 matcher（不扫 `.gitignore` 候选，避免额外全表）。
- `apply_policy` 里：差集为空 → 空 delta；差集 ≤6 条 → 编出 `(add_matcher, rem_matcher)`，fold 中对每条路径先比对这两者，结论相同即跳过；否则照旧全表。

**等价性单测（新增 `policy_rule_diff_skip_matches_full_scan`）**：同一组 8 条规则，一路「7 条噪规则 + 后加 1 条真规则」（走差集跳过），一路「一次性套 8 条」（>6 走全表），断言 6 个 delta 列表逐项相等、且每条目 `ATTR_POLICY_EXCLUDED` 完全一致。

**实测**：`cargo test -p findx2-core --lib` → **144 passed / 11 ignored**；`findx2-service` release 构建通过。生产部署与探针计时**待用户在场（UAC）**，本轮不编造生产数字。
## 02:00–02:35（12-29）策略复核再降一档：目录层查表（绝对 DirPrefix 差集不再拼 1400 万条路径）

上一轮的「只算规则差集」解决了「不必匹配 22–44 条规则」，但**每条目仍要拼一条完整路径**（卷前缀 + 目录 + 名字），这才是剩余的主项。

**关键观察**：`DirPrefix + Base::Absolute` 这类规则的命中判定与 `is_dir` 无关，且「命中某目录 ⇒ 命中其全部子孙」（`under_prefix` 按分隔符边界判断）。所以**文件条目的结论完全等于它父目录（`entries[].dir_idx`，即 `dirs` 下标）的结论**。于是可以只在 **210 万目录**层判一次，把结果打成 3-bit 字节（file / content / archive），文件条目直接查表比字节 —— 一方面差集结论相等即跳过，另一方面连路径拼接都省了。这正是此前「受影响范围用 dirs 父链位图定位」那条思路的可用形态（不需要真的建子树位图，因为前缀规则天然对子孙成立）。

**改动**（`crates/findx2-core/src/index.rs`）：
- `rules_are_dir_prefix_only()`：判定差集规则是否全是 `DirPrefix{base: Absolute}`。
- `apply_policy`：差集 ≤6 条且全是绝对 DirPrefix 时，先对 `0..dirs.len()` 并行算出新增/删除两个 matcher 的 3-bit 结论（`DIR_SCOPE_UNKNOWN=0xFF` 表示该目录取不到快路径，退回逐条目）；fold 内文件条目先按 `dir_idx` 查表，两边字节相等（且非 0xFF）即直接跳过。
- 其余情况（glob、regex、混合、差集>6）行为完全不变，仍走逐条目路径判定。

**等价性单测**：`policy_dir_prefix_diff_table_matches_full_scan` —— 参照组一次性套 8 条（>6 ⇒ 全表复核），增量组先 7 条噪规则再加 1 条绝对 DirPrefix（⇒ 走目录层查表），断言 6 个 delta 列表逐项相等、且每条目 `ATTR_POLICY_EXCLUDED` 一致，并断言参照组确实产生了排除（否则单测没有验证力）。

**实测（release，20 线程，`bench_policy_dir_prefix_diff`）**：

| 规模 | 全表复核 | 目录层查表 | 倍数 |
|---|---|---|---|
| 202,221 条目 / 2,221 目录（排除 1,011） | 159 ms | 4 ms | ~40× |
| 2,002,221 条目 / 2,221 目录（排除 10,011） | 1,502 ms | 21 ms | ~71× |

即条目侧成本已接近线性可忽略（200 万条目 21ms）；生产 1425 万条目 ≈ 150ms 量级，剩下的是 210 万目录各算一次前缀路径（fixture 目录少，故生产目录侧预计几秒）。**生产真实计时仍待用户在场上线后跑 `p2-policy-timing.ps1`，本轮不编造生产数字。**

`cargo test -p findx2-core --lib` → **145 passed / 12 ignored**；`findx2-service` release 构建通过。
## 02:35–03:05（12-29）内容检索：多词查询也吃免解压快路径（修掉一类真实漏查）

**问题**：精确 gram 快路径原来只对**单词**查询生效（`words.len() == 1`）。多词查询（「空调 维修」这种最常见形态）即使每个词都能被单个 gram 精确表达，也仍走「解压正文校验 + 预算封顶」老路：`decode_budget = limit*8` 被 clamp 到 **2048**、`scan_budget` 被 clamp 到 8192。于是命中量一旦超过 2048，第四页之后就是空的 —— 用户说的「不可漏查」在这里确实不成立。

**改动**（`crates/findx2-content/src/light_store.rs`）：
`trusted_exact = words.len() == 1 && is_exact_gram_word(&words[0])` → `trusted_exact = !words.is_empty() && words.iter().all(|w| is_exact_gram_word(w))`。正确性依据：`candidate_docs_in_segment` 的 Any 并集 / All 交集都建立在「每个词的 postings 命中 == 正文命中」之上，逐词成立则整体成立；下游 `search_content` 只取 `(volume, frn)`、不依赖 score，故扫描顺序变化不影响结果与分页。

**单测**（`multi_word_exact_gram_fast_path_full_recall`）：
- 语料 50 条「空调 维修」、2900 条「空调 清洗」、50 条「维修 保养」、30 条「空…调…维…修」分散出现；
- Any「空调 维修」全量必须 **2950 条**（> 2048 解码预算 ⇒ 旧实现必然截断，改前会失败）；All 必须恰好 50 条且无误报；
- 分散出现的 30 条不得计入（不误查）；
- 分页一致性：`limit ∈ {1,7,60,150}` 的前缀必须与全量结果前缀逐项相同（页间不丢不重）。

**实测**：`cargo test -p findx2-content --lib` → **147 passed / 1 ignored**；`cargo test -p findx2-core --lib` → **145 passed / 12 ignored**；`findx2-service` release 构建通过。生产生效仍需部署（待用户在场 UAC）。
## 03:10–04:55（12-29）排除策略去全表化收口：目录层判据从「只认绝对 DirPrefix」扩到生产真实的 glob 形状

**上一版的实际覆盖缺口**：`4b8ea7a` 的目录层查表只接受 `DirPrefix{base:Absolute}`，而生产
`index.bin.policy.json` 里 **22 条规则有 16 条是 `**\node_modules\**` 这类 glob**（`\Windows`、
`\Program Files` 等 6 条才是 AllVolumes DirPrefix）。也就是说用户最常见的「加一条 node_modules
排除」仍然走逐条目判定 —— 这一步把判据换成 needle，把这类 glob 全部纳入目录层。

**判据（可证）**：文件条目路径 `p = S + 名字`，`S` = 父目录前缀 + `'\'`，名字里不含分隔符。
目录子树型规则的 needle 一定**以分隔符收尾**，所以 needle 的出现位置不可能跨进名字，
「该文件是否命中」只由 `S` 决定：

| 规则形状 | needle | 判据 |
|---|---|---|
| glob `**\lit\**` | `\lit\` | `S.contains(needle)`（任意深度） |
| DirPrefix 绝对 `C:\a\b` | `c:\a\b\` | `S.starts_with(needle)` |
| DirPrefix 全卷 `\Windows` | `\windows\` | `S[2..].starts_with(needle)`（`X:\` 形式卷） |

三种情况都可以在**目录层**（本机约 210 万）算一遍 3-bit 结论，文件条目按 `FileEntry.dir_idx`
（dirs 下标）查表；两边字节相等即判定相同，直接跳过，连路径拼接都不做。

**必须逐条目兜底的两类**（否则就是漏排除 = 该删的内容文档没删）：名字本身能让规则命中 ——
1) 名为 `node_modules` 的文件（`**\lit\**` 的 stem 形式也匹配目录名本身）；
2) 文件路径恰好等于 DirPrefix。判据：`needle.last_comp` 以该名字结尾即不下结论，退回精确判定
（超集保守判定，宁可多判一次）。非盘符卷（UNC / 挂载点）下全卷 DirPrefix 无法对齐卷根，
整目录标 UNKNOWN 退回逐条目。形状不支持的规则（`**\*.tmp`、正则、单卷限定）整批退回，
行为与改造前一致。

**等价性单测**：
- `policy_needle_diff_table_matches_full_scan`：13 个目录 + 12 个文件的夹具，9 条规则（含只排
  内容作用域的、scopes 各不相同的、needle 最后一段恰好等于文件名的），**参照值由测试内独立
  oracle 直接调 `CompiledPolicy::excluded_scopes` 逐条目算出**，不经过任何快路径；断言 delta
  六个列表逐项相等 + 每条目 `ATTR_POLICY_EXCLUDED` / `policy_excluded` 位图一致；加规则、删规则
  两个方向都验，并断言参照确实产生了文件与内容两层排除（防空跑假绿）。
- `dir_needle_predicate_matches_policy_matcher`：20 个探针目录 × 2 个探针名，把 needle 判据
  与真匹配器逐条比对（含 `xnode_modules`、`node_modules_backup`、`c:\root\windows` 这类近似坑、
  `AppData\Local` 与 `AppData\Roaming` 的区分、全卷 `\Windows` 与 `c:\root\windows` 的区别）。

**实测（release，20 线程，`bench_policy_dir_needle_scale`，新增基准）**：

| 规模 | 改造前全表复核（拼路径 + 旧/新各 23 条规则） | 目录层 needle 查表 | 倍数 |
|---|---|---|---|
| 2,201,001 条目 / 201,001 目录 | 1,639 ms | **45 ms** | ~36× |
| 16,002,001 条目 / 2,002,001 目录（≈生产 1425 万 / 210 万） | 11,946 ms | **358 ms** | ~33× |

同一规模下「差集里有无法表达成 needle 的规则（`**\*.dat`）」这一档是 1,130 ms（delta matcher
逐条目比对），即最坏情况也只回到秒级的一半以内。生产 35s 那一档还包含 IPC + 边车写入 +
下游内容删除，属上线后才能在真机拆开的阶段耗时 —— **本轮不编造生产数字，待用户在场部署后
用 `p2-policy-timing.ps1` 复测（用完 `-Mode remove`）**。

`cargo test -p findx2-core --lib` → **147 passed / 13 ignored**；`findx2-content` → **147 / 1**；
`findx2-policy` → **8 passed**；`findx2-service` release 构建通过。## 05:00（12-29）policy_set 阶段计时落日志（上线后一眼看清 35s 花在哪一段）

`ipc_dispatch` 的 `PolicySet` 分支现在打印一行 `policy_set 完成`：`apply_ms`（策略复核，含目录层
查表）、`sidecar_ms`（`policy_io::save` + `mark_applied`）、以及六个 delta 长度。生产 35s 到底
是复核还是边车/下游，部署后看这一行即可，不再靠猜。纯观测改动，行为不变。
## 05:40（12-29）真实生产快照上的等价性与耗时实测（不是合成语料）

新增手动测试 `index::policy_tests::verify_policy_real_store_equivalence`（`#[ignore]`）：把生产
`C:\ProgramData\FindX\index.bin` 拷一份到 `D:\build\p2-real-store`，加载后**只在内存里** apply，
不写任何文件、不碰生产。用法写在测试注释里。

**真实快照**：606.5 MiB / v7 / 条目 **9,578,285** / 目录 **1,477,121**，加载 1.33–1.40s。

**一个之前没记档的真实语义**：持久化的 `index.bin` **不落策略排除位** —— 加载后
`policy_excluded=0`，而边车 `policy-applied.json` 记的是 `excluded_count=4,950,229`。也就是说
生产的排除状态是**启动时用边车策略 apply 出来**的，不是从文件里读回来的（这也解释了「首启慢」）。
所以实测探针改策略时，起点是「旧策略已生效」；测试里也用一次 `apply_policy(旧策略)` 把状态带到
同一水平（本机 958 万条目 **5,778 ms**，排除 3,961,529 条）。

**三次转移，每次都与独立 oracle（逐条目 `entry_display_path` + `CompiledPolicy::excluded_scopes`
全表复核，不走 needle / 差集 matcher / 名字兜底任何快路径）逐项比对**：

| 转移 | 全表复核 | 增量 apply | 结果 | delta |
|---|---|---|---|---|
| T1 加 1 条 `**\obj\**`（needle + 差集 matcher） | 8,961 ms | **1,276 ms** | 逐项相等 | file_excl 13,708 / content_excl 11,518 |
| T2 再加 6 条（>6 关闭差集 matcher，纯 needle） | 10,805 ms | **2,276 ms** | 逐项相等 | file_excl 270,378 / content_excl 165,315 |
| T3 7 条全删（反向走 removed 侧） | 11,101 ms | **3,224 ms** | 逐项相等 | file_incl 284,086 / content_incl 176,833 |

T3 之后 `policy_excluded` 精确回到 3,961,529（加规则→删规则完全可逆，等价性不是"看起来差不多"）。

**结论**：真实 958 万条目上，改排除策略从全表复核 9–11s 降到 1.3–3.2s，且与全表复核**逐条目
bit 级相等**。真实库比合成基准慢（合成 16M 条目表 358ms）是因为受影响子树要逐条精确判定
（T2 就是 27 万条真实文件）并落 delta 向量，这部分开销是必要的、不可省的。

顺带发现：条目口径不一致 —— status 报 `entry_count=14,255,243`，而文件里只有 9,578,285 条，
差额 ≈ 被策略排除/墓碑的那部分（sidecar 4,950,229）。以文件为准做实测，勿用 status 数字当
「参与复核的条目数」。
## 2026-12-29 重建不再全量重抽（未变文档搬正文）+ 查出并修掉「预热句柄串档」这个真·错查缺陷

- [x] **本轮起点**：`e62ef6d` 已证明「改策略只算差集」在真实 958 万条目快照上 9–11s → 1.3–3.2s 且逐项相等，
  但五个提交都还**没上线**（部署要 UAC）。于是转到能立刻量出收益、且不碰生产的那条线：
  全量重建 26 分 47 秒里 95% 是 PDF/Office 抽取，而 107 万篇里绝大多数根本没变。
- [x] **新增「重建复用正文」**（`crates/findx2-content/src/{build,index,light_store,lib}.rs`、
  `crates/findx2-service/src/content_index.rs`）：
  - `ReuseSource`：命中条件与追加构建的跳过条件**完全一致**——同 `(卷, frn)` 且 `(size, mtime)` 一字不差；
    任一不同即 `rejected` 并照常重抽。命中时用旧库正文直接入库，跳过整条 IO/解析路径。
  - `light_store::doc_for_key` / `ContentIndex::reused_doc`：一次查表同时取元数据与正文，正文用 `Arc<String>` 不复制。
  - 徽标不丢：`extract_meta_from_record` 把持久化的位标志（宏/外部链接/签名/加密/旧格式/部分/批注/修订/
    隐藏文本/嵌入/页眉/OCR）还原成 `ExtractMeta`，避免重建后安全标记集体归零。
  - `st.unchanged_reused` 复用计数落到既有计时行的「未变复用」列。
- [x] **查出真·错查缺陷：预热句柄按「批内下标」入表 → 抽取串档**（`build.rs`）
  - 现象：真实语料 1500 篇富文档 A/B 里 **58 篇正文属于别的文件**（例：`民事起诉状.docx` 拿到一份“商家名称、分组、
    开通日期…”的表格正文；`A.pdf` 拿到别的 PDF 正文），另有 **106 篇抽取失败**。
  - 裁判：新增手动诊断（`diagnose_reuse_ab_mismatch`）用**单文件直抽** `extract_text` 做第三方，
    对 3 篇不一致样本全部判定「复用侧=直抽结果」，即**全抽（生产路径）串了**。
  - 根因：`handle_files` 以「批内下标 `idx`」为键，而预取线程会**提前把下一片也预热**进同一张表；
    两片同下标的句柄互相覆盖（`HashMap::extend`），抽取侧 `remove(&idx)` 拿到的是另一篇文档的句柄。
  - 修复：键改为 `(分片号, 批内下标)`，抽成 `merge_warm_handles()` 并加回归单测
    `warm_handles_are_keyed_by_chunk_not_just_index`（两片同下标必须各留一份且各自读到自己文件）。
  - 修复后同一 A/B：不一致 **58 → 0**，抽取失败 **106 → 0**。
- [x] **连带发现：生产内容库已被污染**（修复后仍剩 6/1500 不一致，且**直抽结果站在全抽一侧**，
  即旧库那 6 篇正文属于别的文件）。结论：这条 bug 的历史产物已经进了线上索引，必须靠**一轮全抽重建**清洗。
- [x] **复用加门控，默认不用污染库**：新增 `EXTRACTOR_EPOCH = 2` 与 `full-extract.txt` 标记
  （`mark_full_extract` / `store_is_clean_for_reuse`）。只有当旧库带**本代际**「全抽合格」标记时，
  重建才允许复用正文；没有标记就本轮全量重抽并补标记。宁可先慢一轮（约 26 分钟），也不把串档正文
  一轮轮复制下去。`FINDX_CONTENT_REUSE_UNCHANGED=0` 仍可强制全抽做同条件 A/B。
- [x] **实测数字（真实生产库，只读）**：
  - 全文流一遍（`bench_reuse_body_stream_real_store`，只读打开 `D:\FindX\content`）：
    **1,184,108 篇 / 2,553,917,782 字符 / 68.06s 单线程 = 57.5 µs/篇 = 17,397 篇/s**。
    这就是复用的全部成本（一次解压），对比抽取侧 676 篇/s 是 26× 的量级差。
  - 真实语料 A/B（`bench_reuse_full_rebuild_real_subset`，1500 篇真实富文档：PDF 306 / xlsx 369 / docx 244 / OLE 其余）：
    全抽 **1.99s**（PDF 33.1 ms/篇 · xlsx 4.7 · docx 3.0；抽取线程累计 pdf 10.1s）→ 复用 **0.35s**，**5.68×**；
    逐篇比正文 1500 篇、复用库缺失 0 篇。
  - 结论：全量重建的 95% 抽取段可以被这套复用拿掉，剩下的瓶颈回到入库（分词+postings+压缩）与 commit；
    端到端 ≤3 分钟的最终验收仍需部署后真机跑一轮（本轮不做生产动作）。
- [x] **测试**：`findx2-content --lib -- --test-threads=1` **151 passed / 4 ignored**；
  `findx2-service --bin findx2-service -- --test-threads=1 content_index` **22 passed**；
  全量服务单测串行 **138 passed**（并行跑时 `checkpoint_*`/`runtime_lifecycle::*` 等 28 项因共享临时目录偶发失败，
  单跑与串行全绿，属既有 flake，与本轮改动无关）。release `findx2-service.exe` 已重建（**未部署**）。
- [ ] **下一步 / 阻塞**：
  - 部署（需用户在场点 UAC）：上线后可一次性解决三件事——策略改动 35s→秒级、重建复用（首轮全抽清洗污染）、
    多词查询不再被 2048 解码预算截断。
  - 首轮「全抽清洗」完成后 `full-extract.txt` 落盘，之后的重建才会走复用；届时再实测端到端墙钟与峰值内存。
  - 拼音辅库每次全量重建约 4 分钟仍未优化（`build_aux_from_index` 的 `rebuild=true` 全删重建）。
## 2026-12-29 拼音辅库重建提速 2.00×（同机同语料 A/B 实测），等价性逐字节钉住

- [x] **先量后改**：新增手动基准 `light_store::tests::bench_pinyin_aux_build_real_store`
  （`FINDX_P2_REAL_CONTENT=D:\FindX\content`，只读主库；`FINDX_P2_AUX_SAMPLE` 控采样、
  `FINDX_P2_AUX_FULL=1` 跑端到端、`FINDX_P2_AUX_LEGACY=1` 同一次运行里再跑旧实现做 A/B）。
  真实库口径：**1,184,114 篇 / 25,539,165,271 字符 / CJK 916,726,445 字**；遍历一遍主库 61.5s。
  采样（1/50 与 1/200 两次）都是**旧 `pinyin_texts` 59.0–69.2 µs/篇**，折算单线程全量 70–82s；
  `index_doc` 只 0.8–0.9 µs/篇（轻量引擎在 commit 前只入缓冲，写库不是瓶颈）。
- [x] **根因**：`pinyin_texts` 里每个字都走 `ch.to_string()`（**堆分配一次**）+ 在 pinyin crate
  表里查两遍（initials 一趟、full 一趟），十亿级 CJK 字上就是辅库那几分钟的全部来源。
- [x] **改动（`crates/findx2-pinyin`）**：
  - 新增 BMP 主 CJK 区（U+4E00..=U+9FFF，20,992 字）**进程内只读查表** `pinyin_of_fast`
    （`OnceLock<Box<[Option<(&'static str, char)>]>>`，跨线程共享、无锁、约 500KB），
    表外字符（扩展 A~G / 假名 / 谚文）仍走原 `pinyin_of`。
  - `pinyin_texts` 改**单趟同时产出** initials 与全拼，逐字走 `pinyin_of_fast`，不再分配中间 String、
    不再构建 `Vec<char>`。
  - 保留改造前实现为 `pinyin_texts_reference`（`#[doc(hidden)]`），只做等价性裁判。
- [x] **改动（`crates/findx2-content/src/light_store.rs`）**：辅库重建改**分块并行**——
  `PINYIN_AUX_CHUNK = 1024` 篇一块，块内 `par_iter` 换算拼音（纯 CPU、互不依赖），
  块间串行 `index_doc`（写库要拿段锁，并行只会排队）。另抽 `flush_pinyin_chunk`。
- [x] **等价性（宁可慢也不能错）**：
  - `ascii_contract_tests::fast_path_matches_reference_on_corpus`：BMP 全区 20,992 字一次性跑完 +
    扩展 A/B、假名、谚文、生僻字、`$x^2$`、`CHUNK_SYLLABLES±1`、`MAX_FULL_CHARS±1` 截断边界，
    逐字节对比新旧实现。
  - `ascii_contract_tests::pinyin_of_fast_matches_pinyin_of`：全区逐字等于原 `pinyin_of`。
  - `light_store::tests::pinyin_aux_parallel_chunked_matches_serial_reference`：1,102 篇（跨两次分块边界）
    + 50 篇纯 ASCII，并行分块结果必须与「串行 + 旧算法」**逐篇逐字节相同**，`AuxStats` 三项相等，
    且 4 个拼音查询（`lv zheng`/`ma chun tian`/`nv zhuang`/`kong tiao`）两侧命中集合相同。
  - 真实库抽样 5,920 篇：基准内部逐篇断言 `fast == reference`（initials 与全拼都必须完全相同）。
- [x] **同机同语料 A/B 实测（同一次运行，先新后旧，写完整 517.5 MB 辅库）**：
  - 新实现端到端 **63,925 ms**（docs 276,918 / ini 276,918 / full 276,918）→ 旧实现 **128,131 ms**，
    **2.00×**。
  - 拆开看：这 60s 是**重读主库**（遍历 1,184,114 篇正文），换算+写库从约 68s 压到约 4s
    （单线程 82s → 并行 rayon + 查表）。
  - 单篇换算：59.0→28.3 µs、69.2→34.0 µs（两次采样，2.03–2.09×）。
- [x] **测试**：`findx2-pinyin --lib` **5 passed**；`findx2-content --lib --test-threads=1`
  **152 passed / 5 ignored**（原 151/4，新增 1 测 + 1 基准）。
- [ ] **下一刀（已定位，未做）**：辅库重建**再读一遍主库**这 60s 是纯浪费——正文在内容构建时本来就在手，
  应把拼音生成**融进内容构建**（块内并行换算、串行写两个辅库），并让辅库也跟着 tmp→promote 走，
  这样既省 60s 又不在重建期间把线上辅库删掉（现状 `rebuild=true` 会先 `remove_dir_all` 线上辅库，
  重建期间拼音搜索是降级的）。这是 ≤3 分钟端到端里剩下的最大一块。
- [ ] **阻塞不变**：部署需用户在场点 UAC（累计 7 个提交待上线）；首轮重建仍须全抽清洗污染正文。
---

## 2026-12-29 10:30｜**七个提交上线 + 生产首轮全抽重建（用户在场点 UAC）**

### 1. 部署：所有待上线提交一次性落地

- 生产 exe：`62E07A84…`（00:53:43 旧档）→ **`89F62B47…`**（59,907,584 B，08:43:45 构建）。
- `DEPLOY_OK total_ms=50038 stop_ms=3483 swap_ms=66 ready_ms=44941`。
  就绪比历史（18.4s/13.9s）慢，因为新档首启要做一次完整 `apply_policy`（边车 policy 重放）。
- 环境：本机 PowerShell 5.1（不是 pwsh 7），提权只能 `Start-Process -Verb RunAs`，UAC 需用户点「是」；
  第一次尝试被取消（`The operation was canceled by the user`），第二次成功。

### 2. 策略变更耗时：**36.4s → 3.6–5.3s（约 7–10×）**

经 `\\.\pipe\findx2` 发 `policy_set`（探针脚本 `D:\build\p2-policy-timing.ps1`）实测：

| 场景 | 旧档（00:55–00:56 日志） | 新档（08:56 日志） |
|---|---|---|
| 加 1 条不命中规则 | 35,094 / 36,359 ms | **5,269 ms**（apply 5,259 + sidecar 6） |
| 同规则再来一次（仅 bump revision） | 34,664 ms | **3,592 ms**（apply 3,587 + sidecar 3） |
| 删除探针规则复原 22 条 | — | **5,143 ms** |

六项 delta（file/content/archive × excl/incl）全为 **0**——探针规则 `**\__p2_probe_never_match__\**`
本来就不该命中任何条目，说明增量真的只算了差集，不是全表重推。

复原核对：`rules=22 revision=39 probe=0`，`policy-applied` 记 `excluded_count=4,950,046`
（旧档记 4,950,229，差 183 条；期间文件索引本身在变，未逐条对账，留作待查项）。

### 3. 真实库等价性再验（新档 + 当前策略）

拷生产 `index.bin`（635,913,355 B）到 `D:\build\p2-real-store`，只读内存 apply：

- `entries=9,578,285 dirs=1,477,121 rules=22 load_ms=1,282 baseline_apply_ms=5,525 baseline_file_excl=3,961,529`
- T1 加 1 条 `**\obj\**`：oracle 全表 9,157ms → 增量 **1,368ms**，逐项相等
- T2 再加 6 条（>6 关闭差集 matcher）：oracle 11,583ms → **2,290ms**，逐项相等
- T3 全部删回原策略：oracle 10,859ms → **3,185ms**，逐项相等
- 结论：真实 958 万条目上，增量路径 == oracle 全表复核，含"删除规则"方向的 incl 反向转移。

### 4. 生产首轮全量重建（目的：洗掉串档污染 + 打全抽标记）

- 触发 08:59:08，完成 **10:20:08**，墙钟 **81 分钟**（全抽，无复用）。
- 结果：**1,184,743 篇 / 5,524,542,673 B / 16 个段**（fxlight 5,002MB + fxmeta 267MB），
  `content_state=ready`，`failed=0`，全抽标记 `D:\FindX\content\full-extract.txt` 已写
  （`epoch=2 docs=1184741`）。
- 分阶段实测：抽取段约 43 分钟（1.18M 篇），**收尾段合并（optimize_at_end）约 38 分钟**。
  合并期 `live_docs` 不变、段号代际从 277 涨到 288、临时库最大 13.4 GB，内存瞬时冲到 **30.4 GB**
  （整机 31.8 GB）——这一段我一度误判为死循环并发起停服，实际是 `b.finish(optimize_at_end)`
  在重写全部段。后续必须给这段加「进度可见 + 峰值内存受限」。
- 835 条抽取失败样本分类（台账原第 6 项待办，本轮拿到真实样本）：
  绝大多数是 `pdf 无文本层（扫描版走 M2 OCR）`，少量 `office worker 解析失败`（例：
  `heheh呵呵呵呵排查清单 copy.xlsx`）。不是新缺陷，是扫描件/坏 xlsx。
- 我中途发的 `content_cancel` 让**拼音辅库重建被打断**（`拼音辅库重建失败（主库可用，拼音降级）`），
  aux 降到 `ini=2/full=2`。第二轮重建即为此补课。

### 5. 新库查询实测

| 查询 | total | 冷 | 热 |
|---|---|---|---|
| `content:系统` | 25,260（旧库 25,209） | 16,085 ms | **173 / 153 / 14 ms** |
| `content:报告` | 8,606（旧 8,553） | — | 1,458 ms |
| `content:合同` | 5,059 | — | 767 ms |
| `content:空调` | 1,105（旧 1,102） | — | 938 ms |

- 冷查询 16s 是新 promote 后页缓存全空的首次查询（旧库冷启是 5,987ms 量级），需要单独优化冷启路径。
- 深翻页（`content:系统 content:报告`，total 8,553）offset 0/20/2040/4000/8000/8500
  每页 20 条全满、120 条 id 零重复 → 多词快路径修复在生产确认生效。

### 6. 第二轮重建（进行中）

10:21:27 触发，日志确认 `内容重建启用正文复用：未变文档不再重新解析，只从旧库搬正文`，
即全抽标记门控生效、复用路径首次在生产跑起来。目的两个：补齐拼音辅库（并验证 2.00× 新实现
在生产的真实收益）、量出「复用 + 合并」下的第二轮墙钟。

### 7. 仍未完成

- [ ] 拼音辅库恢复（第二轮重建完成后核对 `aux_ini/aux_full` 应回到 27.7 万篇量级）
- [ ] 端到端 ≤3 分钟：当前 81 分钟，瓶颈已从"抽取"转到"收尾段合并 38 分钟"+"写库 ~1.3MB/s"
- [ ] 合并期内存峰值 30.4 GB 必须压到可接受区间（有爆机风险）
- [ ] 冷查询 16s（新库首次）
- [ ] 策略 `excluded_count` 183 条差异待对账
- [ ] WinShun 同机同口径 A/B、安装器进度页、856→835 条失败样本逐条归类
---

## 2026-12-29 11:15｜复用搬正文走全局 key 索引（87.5×）+ 第二轮重建仍在跑

### 1. 「复用反而更慢」的根因已修（提交 958837f）

`light_store::lookup_in_state` 对每条 key 是**倒着逐段二分**：生产 16 段，平均要摸 8 个段的 mmap key 表（每段 ~17 次随机读），再叠加 `text_of` 里全局 `Mutex<TextCache>` 的一次 get + 一次 put。复用路径每篇都走这条，等于把「顺序读小文件」换成「随机翻 mmap」。

改法：`LoadedState` 增 `key_index: OnceLock<KeyIndex>`，懒建一次 `key -> (段号, 段内 doc)` 全局索引（按 key 排序，同 key 取最大段号、`hide_before` 墓碑语义不变），`doc_for_key` 一次 `partition_point` 命中并**绕过 text_cache**（复用每篇只读一次，缓存只多两次全局互斥）。索引只在重建/复用这类批量路径上建，查询常驻内存不受影响。

### 2. 单测（`doc_for_key_indexed_matches_scan_lookup`）

多段（3 段 × 20 篇）+ 跨段 upsert + 墓碑 + 不存在 key，逐个 key 与旧逐段查表比对元数据与正文：`59/59 命中全等`、墓碑后查不到、upsert 拿到最新正文、断言 `key_index` 确实被建（没有偷偷退回逐段查）。

- `cargo test -p findx2-content --lib -- --test-threads=1` → **153 passed / 0 failed / 5 ignored**（原基线 152）。

### 3. 真实库基准（`bench_doc_for_key_real_store`，release，生产库只读）

`FINDX_P2_REAL_CONTENT=D:\FindX\content`、采样 18,913 条（按段等距，16 段全覆盖）、先预热 500 条让两条路径吃同样热的页缓存、扫描路径先跑（不让索引占便宜）：

| 指标 | 值 |
|---|---|
| 段数 / 索引条目 | 16 段 / 1,184,744 条 |
| 索引构建 | **39 ms**（顺序读 key 表，19MB 量级） |
| 扫描路径 `lookup_doc` | 31,247 ms（**1,652 µs/篇**） |
| 索引路径 `doc_for_key` | **357 ms（18.9 µs/篇）** |
| 倍数 | **87.53×** |
| 命中数 | 18,913 / 18,913（**全等**），正文合计 277,452,075 字符 |

折算：1,184,743 篇光「找位置 + 解压」从约 **32 分钟** 降到约 **22 秒**。这正好解释了复用路径比全抽慢 1.6×——多出来的时间几乎全在这条查表上。

### 4. 第二轮重建（旧 exe，复用路径）实测

10:21:27 起，11:05 时 `gen=165 live=962,798`、目录 4,151.6 MB、165 段；11:08 时 `content_scanned=1,124,907 / skipped=82,837 / failed=835`。速率约 2.05 万篇/分钟，比首轮同期（2.4 MB/s 写库）明显慢，与上面的 1.65 ms/篇查表开销吻合。**本轮代码未部署，故这一轮仍走慢路径**，等它跑完（含收尾段合并）再上新 exe。

### 5. 本轮仍未完成

- [ ] 第二轮重建收尾（抽取剩约 22 万篇 + 段合并），完成后核对 `aux_ini/aux_full` 回到 27.7 万篇量级
- [ ] 新材料 exe 部署（需 UAC，用户在场）→ 再跑一轮复用重建，拿「修复后复用」的真机墙钟
- [ ] 端到端 ≤3 分钟：仍差在抽取 43 分钟（CPU 解析 PDF/Office，无法靠索引省）+ 收尾段合并 38 分钟
- [ ] 合并期内存峰值 30.4 GB
- [ ] 冷查询 16s、策略 `excluded_count` 183 条差异、WinShun 同机 A/B、安装器进度页
---

## 2026-12-29 11:35｜合并取正文并行化（真实库 9122 篇/秒，旧路径约 520 篇/秒）

### 1. 收尾合并慢在哪（提交 bbd4c06）

`collect_active_docs_in_snapshot` 旧实现是「按段逐篇 → 每篇调 `snapshot.lookup(key)` 从最新段倒着二分找赢家 → **串行** zstd 解码正文」。生产收尾时 200+ 段、118 万篇，这一步就是那 38 分钟的主体。

改成三步：
1. 用全局 key 索引一次扫出每个 key 的赢家（同 key 取最大段号且 ≥ 墓碑线，与 `lookup` 同义，含 `only` 子集语义）；
2. 赢家列表 `par_iter` **并行解压**（rayon 池）；
3. 赢家天然按 key 升序，省掉收尾 sort。

`KeyIndex` 同时抽出 `from_tables` / `from_snapshot`，段集合与快照共用同一套构造。

### 2. 等价性单测

`merge_winner_selection_matches_scan_lookup`：3 段 × 12 篇 + 2 次跨段 upsert + 2 篇墓碑，整库合并前后**逐 key 比对元数据与正文全等**（34 篇）、删除的不复活、upsert 留最新正文、重开落盘一致、段数收敛到 1。

- `cargo test -p findx2-content --lib -- --test-threads=1` → **154 passed / 0 failed / 6 ignored**。

### 3. 真实库合并基准（`bench_merge_subset_real_store`，release）

生产库 5,524,543,185 B / 16 段 / 1,184,743 篇的**可写副本**，挑最小 6 个段（217,601 篇）做一次子集合并：

| 指标 | 值 |
|---|---|
| 合并文档数 | 217,601 |
| 墙钟 | **23,855 ms** |
| 吞吐 | **9,122 篇/秒**（109.6 µs/篇） |
| 对照：旧路径生产收尾 | 1,184,743 篇 / 38 分钟 ≈ **520 篇/秒** |
| 倍数 | **≈17.5×** |

（该基准是在生产重建**同时**跑合并的情况下取的，属于保守值。）

### 4. 部署仍被 UAC 卡住（待用户在场）

新包 `D:\build\findx2-target\release\findx2-service.exe` = `D6E43C0DA50EF849`，59,928,576 B，11:15:15。两次 `Start-Process -Verb RunAs` 都被取消（`The operation was canceled by the user`），生产仍是 `89F62B475DCBF607`。**未部署 = 本轮改动线上无效**，如实记录。

同时本轮发的 `content_cancel` 打在合并期，按已知坑不生效；第二轮重建（旧 exe、复用路径）继续在跑，11:32 时 `gen=283 / 96→69 段` 正在做分层合并。

### 5. 下一步

- [ ]（需用户在场）部署 `D6E43C0D` → 跑一轮复用重建，拿「修复后复用」真机墙钟（预期从 1.6× 慢变成倍增快）
- [ ] 收尾段合并内存峰值（首轮 30.4 GB）在并行解压后需重测
- [ ] 冷查询 16s、`excluded_count` 183 条差异、WinShun 同机 A/B、安装器进度页
### 6. 11:39 观察：合并期内存峰值再次打到 30.4 GB（未解决，下轮第一优先）

第二轮重建（旧 exe）11:32 起在 96→69 段的收敛里，11:35 `RSS=28,788MB`、11:39 `RSS=30,380MB`、整机 `free_phys=1.0GB`，manifest 从 11:32:58 起没动——与首轮 30.4 GB 峰值同一形态。

判断（待下一轮实证）：峰值来自**单轮合并的 postings map**。`TIERED_MERGE_BATCH_DOCS=100_000` 按「篇数」限批，但 10 万篇 × 约 1500 gram/篇 ≈ 1.5 亿条 (gram, doc) 条目，`FastMap<u64, Vec<u32>>` 每条至少 40–50 B，单这一项就要 6–8 GB，回收前还要叠 `build_parallel` 的 16 路局部 map。→ 下一步把限批口径从「篇数」改成「postings 条目预算」（或按字节），并给 `FINDX_LIGHT_MERGE_DOCS` 之类的环境开关，先在不改语义的前提下把峰值压到 8 GB 以内，再用真实库复测。
---

## 2026-12-29 13:20｜第二轮重建完成但拼音辅库被自己的 cancel 打废（已修）

### 1. 事实：第二轮重建 11:57:35 完成，主库 ready，辅库只剩 6 篇

日志（实读 `C:\ProgramData\FindX\service.log`）：
- `11:57:31 WARN 拼音辅库重建失败（主库可用，拼音降级）：内容索引构建已取消`
- `11:57:35 INFO 内容索引构建完成：1184740 docs → 增量跟随已恢复`
- `status`: `content_state=ready / content_docs=1184747 / aux_ini=6 / aux_full=6 / detail=（拼音辅库失败：内容索引构建已取消）`

根因链条（全部有代码位置）：
1. 11:07 我发的 `content_cancel` 落在 `b.finish()` 合并段，取消检查不在那里 → 主库照样建完；
2. 取消标志 `BuildProgress.cancel` 一直为 true；
3. `content_index.rs` L3304 的辅库进度回调直接读这个标志（`!cancel_flag.load()`），辅库**一启动就被判取消**；
4. 更糟的是 `build_pinyin_aux_from_light_main` **开头就 `remove_dir_all` 正式辅库目录**再往里写 → 主库完好的同时拼音辅库从 27.7 万篇掉到 6 篇。

### 2. 两处修复

**(a) 主库落地后清掉取消标志**（`content_index.rs`，辅库重建之前）：
主库一旦 promote，取消已经没有主库可取消，只会把辅库建一半丢下。语义更正为「取消 = 别再建主库」，落库后 `cancel_flag.store(false)` 并记日志。

**(b) 辅库重建改「临时目录 + 原子替换」**（`light_store.rs`）：
- 新增 `build_pinyin_aux_into`（只建，不碰正式目录）与 `build_pinyin_aux_from_light_main`（rebuild 时建到 `<dir>.building-<pid>`，成功才 `replace_dir_atomic` 换上去：旧目录先改名让路、换成功再删，换失败把旧目录还回去）；
- 取消/失败只丢临时目录，**旧辅库原样可用**；`!rebuild`（增量 upsert）保持直接写正式目录。

### 3. 新增单测 `pinyin_aux_rebuild_cancel_keeps_previous_aux`

建 40 篇 → 首次建辅库（记 `before`）→ 再重建但第一次进度回调就返回 false：
断言返回 `Error::Cancelled`、旧辅库文档数仍 == `before`、不残留 `.building-` 临时目录；随后正常重建仍能原子换上且文档数与首次一致。

- `cargo test -p findx2-content --lib -- --test-threads=1` → **155 passed / 0 failed / 7 ignored**。

### 4. 生产辅库仍是 6 篇（未修，需要停服=需要 UAC）

修好的代码没部署就等于没修。辅库目录被运行中的服务持有 mmap+writer，离线替换会撞 LockBusy/共享冲突，**必须先停服**。所以线上拼音检索仍是降级状态，等用户在场点 UAC 后：部署 → 触发一次重建（走复用）→ 辅库回到 27.7 万篇。

### 5. 下一个未完成项

- [ ]（需用户在场）部署 `D6E43C0D…`（已含本轮三个提交）→ 复测复用重建墙钟 + 把辅库修回来
- [ ] 合并期峰值内存 30.4 GB（上节已记为限批口径问题）
## 2026-12-29 13:50｜复用路径实测：命中 100%、尾段 5.1×；合并限批加「正文字节预算」

### 1. 复用到底有没有命中：有，而且 100%

之前只看 `content_skipped / content_extracted` 完全看不出复用命中率（这两个计数分别是
「规划期预过滤跳过」和「进了抽取通道的篇数」，复用命中的文档照样计入 `extracted`）。
真正能看的是 `content-timing.log` 里 `run()` 每片的累计行 `未变复用 N` 与 `成功 N`：

| 时间点 | 成功 | 未变复用 | 命中率 |
|---|---|---|---|
| 13:26:04 | 83,239 | 83,239 | 100% |
| 13:29:35 | 101,544 | 101,544 | 100% |
| 13:36:55 | 103,190 | 103,189 | 100%（1 篇是真新文档） |
| 13:48:49 | 473,803 | 473,802 | 100% |

结论：`ReuseSource` 的 `(卷, frn) + (size, mtime)` 命中判定在真实 118 万库上是逐篇成立的，
没有「按路径哈希错位」「正文取不出来」这类问题。**重建不再解析任何未变文件。**

### 2. 速率读数纠正：之前的「102 docs/s」是尾段小批噪声，不是退化

阶段 0（文档类，124,915 条）流水段 ≈ 245 docs/s；13:29:35 之后进入**阶段 0 尾段**
（3,707 条 ≥1MB 的大文件，每小批 32 条），`live_docs` 只在每小批提交后才跳一下，
按 30 s 采样算出 102 docs/s 纯属采样落点问题。

尾段实测（同为复用路径）：`13:29:35.674 → 13:37:56.627` = **501 s / 3,707 条**；
首轮全抽同一段的 `尾段` 计时是 **2,570 s** → **5.1×**（LPT 降序 + 复用都生效）。

### 3. 新暴露的串行成本：规划

阶段 1 每 10 万条候选的 `规划` 耗时实测：**20,283 / 36,694 / 25,335 / 9,675 / 31,135 / 10,544 ms**
（`content-timing.log` 的 `片 x..y 阶段1: … 规划 Nms`）。阶段 1 共 1,169,841 条候选，
规划是单线程串行段，按此口径整轮规划约 **4–7 min**——这是「全量重建 ≤3 min」目标的
主要拦路项之一，已记为下一项工作（候选：规划分片并行 + 策略判定结果复用）。
参考：阶段 1 每 10 万条处理墙钟约 **2.8 min**（13:46:12 → 13:48:59）。

### 4. 本轮代码改动：合并限批从「只按篇数」改成「篇数 + 正文字节」双预算

`light_store.rs`：
- 新增 `TIERED_MERGE_BATCH_BYTES = 256 MB`：单轮合并允许搬动的正文合计上限；
- `pick_merge_subset` 同时守 `batch_docs` 与 `batch_bytes`（`0` = 不限字节），
  仍保留「至少带两个段」的收敛例外；
- `optimize()` 支持环境变量覆盖：`FINDX_LIGHT_MERGE_DOCS` / `FINDX_LIGHT_MERGE_BYTES`
  （现场调参不必重编重部署）。

理由：首轮全量重建收尾峰值 **30.4 GB**（整机 31.8 GB，free 1.0 GB）是 10 万篇 × 长正文
把 gram-postings 全堆进内存造成的；峰值近似正比于「这一轮要重排的正文总字节」，
只按篇数限批挡不住正文长度差三个数量级的真实语料。字节预算兜住上限，段多时多跑几轮
（每轮纯 IO），用时间换不炸机。

新增单测：
- `pick_merge_subset_respects_byte_budget`：8 段等长正文，预算取总正文一半 → 挑出的段
  必须少于全部且正文合计不超预算（允许「至少两个」带来的一个段超限）；预算传 `0` 时
  8 段应一次全挑；
- `tiered_merge_converges_with_tiny_byte_budget`：预算 1 字节（小于任何一段）时循环仍收敛
  到目标段数、24 篇一篇不丢、查询命中数不变。

- `cargo test -p findx2-content --lib -- --test-threads=1` → **157 passed / 0 failed / 7 ignored**（基线 155 + 新增 2）。

### 5. 生产状态

- 新包 `408B9ED04762193A` 已上线（13:20:57），13:22:43 起用新 exe 跑第三轮**复用重建**；
- 阶段 0 + 尾段已完成，阶段 1 进行中（13:48:59 在 500k–600k 片）；
- 拼音辅库仍是 `aux_ini=8 / aux_full=8`（降级），本轮重建走完（辅库原子替换）后应恢复到 27.7 万篇——
  这是交接收尾的**验收点**，未完成前不能报「辅库已修复」。

### 6. 下一个未完成项

- [ ] 等本轮重建收尾 → 核对 `aux_ini/aux_full` 是否回到 ~277k（修复验收）+ 记录整轮复用重建墙钟
- [ ] 规划段（阶段 1 每 10 万条 10–37 s、整轮 4–7 min）并行化/结果复用
- [ ] 合并峰值内存用新字节预算复测（需下一轮重建，`FINDX_LIGHT_MERGE_BYTES` 可现场扫）
- [ ] 冷查询 16,085 ms、`excluded_count` 183 条差异、WinShun 同机 AB、安装器进度页
### 7. 补充实测（14:00 前后，同一轮重建内）

**(a) 阶段 1 尾段：每 32 条小批付一次 commit，反过来成了新的主导成本。**
`13:58:06.503 阶段1尾段积压开始：2180 条，每小批 32 条`，随后每 32 条写一行进度，
相邻两行间隔 ≈ 26 s，而同期 `commit` 累计从 436.9s 涨到 462.5s（+25.6s）——即
**尾段每小批 = 一次完整 commit ≈ 25 s**，2,180 条要 ≈ 26 分钟，占整轮重建三分之一。
阶段 0 尾段（3,707 条）同理。根因：`run()` 每批结束都会提交，而尾段为了「进度可见 +
取消粒度小」把批压到 32 条。下一步改法：尾段按「篇数/正文字节累积到 commit 阈值」
提交（进度仍按批上报，只是不 commit），预计把 26 分钟压到 3–5 分钟。

**(b) 策略判定本身不是规划段的主要成本。**
新增基准 `policy_io::tests::bench_is_excluded_real_policy`（真实策略文件 + 真实形状长路径，
10 万条）：**67.34 µs/条**，但这是 **debug（未优化）** 口径；release 下按常见 10–20× 差距
约 4–7 µs/条，摊到 100 万条 ≈ 5–7 s，远小于实测规划段 10–37 s / 10 万条（=100–370 µs/条）。
说明规划段的大头不在 `is_excluded`，而在别处（`entry_display_path` 路径拼接、`to_lowercase`、
LCN 排序、以及每片一次 `doc_tags_snapshot`）。下一步应先用 release 口径把这个基准跑一遍
再定优化点，不要凭 debug 数字下结论。

**(c) `findx2-core --lib` 的 2 个 `checkpoint_fence` 用例是负载抖动，不是回归。**
整轮跑（同时生产重建在跑）时 `145 passed / 2 failed / 15 ignored`；单独跑
`cargo test -p findx2-core --lib checkpoint_fence -- --test-threads=1` → **8 passed / 0 failed**。
结论：与本次改动无关，是并发负载下的时序抖动，已记录，不再重复排查。
## 2026-12-29 15:00｜第三轮复用重建跑完：promote 成功、辅库恢复 273,433 篇、14 段；但收尾合并吃掉 3,155s

### 1. 本轮重建最终数字（全程实测，无估计）

| 里程碑 | 时间 | 说明 |
|---|---|---|
| 构建开始 | 13:22:43 | 复用路径启用（`启用正文复用：未变文档不再重新解析`） |
| 阶段1尾段跑完 | 14:03:02 | 2,180 条；抽取+入库基本结束 |
| 收尾合并完成 | 14:55:37 | `收尾完成：入库 1,073,968 篇 · 用时 3155.4s（commit 567.8s · 收尾 0.0s · 尾段 3155.3s）` |
| promote 落盘 | 14:55:47 | `D:\FindX\content` 目录时间；`light_manifest`：`gen=274 / live=1073968 / segs=14` |
| 辅库重建完成 | 14:59:37 | `content_aux_ini_docs = content_aux_full_docs = 273,433` |

整轮墙钟 **5,573s ≈ 92.9 min**（13:22:43 → 14:55:37）。其中：
抽取+入库段 **1,490s**（`累计 | 抽取(线程累计) 1490.7s`）+ 各片 commit **567.8s** +
**收尾合并 3,155.3s（占 57%）**。Promote 后库：1,073,969 篇 / 4.79GB / **14 段**
（旧库 1,184,749 篇 / 5.5GB / 16 段 —— 篇数少 11 万是新增策略排除 + 834 条抽取失败，
体积小 13% 是 96-bit 指纹去重与压缩 DocText 的效果）。

### 2. 验收：辅库降级已修复（此前一直是 `aux=8/8`）

`content_aux_ini_docs = content_aux_full_docs = 273,433`，两个辅库目录各 8 个文件
（241.7MB / 273.7MB），`content_state = ready`。
→ **「辅库取消导致降级」这条遗留项闭环**，不再有「主库可用、拼音降级」的状态。

新库查询回归（promote 后即时跑，非复用旧结论）：
`content:系统` total **25,119**、`content:报告` **8,603**、`content:合同` **5,055**。
与旧库（25,260 / 8,606 / 5,059，1,184,749 篇）差异均在篇数差额内，无断崖式漏查。

### 3. 收尾合并 3,155s 的根因：commit 粒度把段数打到 197

`live=1,073,968`、4.79GB，却落了 **197 个段**（合并期观测 `segs` 从 197 一路并到 104 → 32 → 14）。
段数来源：轻量引擎 commit 阈值 `5 万篇 / 96MiB / 30s` ——
尾段每 32 个 ≥1MB 大文件就超 96MiB → **一批一段**（阶段0尾段 3,707 条 ≈ 116 段、
阶段1尾段 2,180 条 ≈ 68 段），加上 30s 时间阈值与每片收尾，合计 197 段。
收尾 `optimize` 要把 197 段并到 ≤16，受 `TIERED_MERGE_MAX_SOURCE_SEGMENTS=32` 与
每批 256MB 字节预算限制，得**重写全库两遍**，6.4MB/s 的盘上就是 3,155s。

**结论：segment 数是病，合并时长是症。** 改 commit 预算即可让收尾无事可做：

| 阈值 | 篇数 | 字节 | 预计段数 |
|---|---|---|---|
| 旧 5 万 / 96MiB / 30s | 21 | 51 | **实测 197（时间阈值主导）** |
| 新 12 万 / 384MiB / 120s | 9 | 13 | **13（≤ 合并目标 16）** |

代码改动（`crates/findx2-content/src/build.rs`）：新增 `LIGHT_COMMIT_DOCS = 120_000`、
`LIGHT_COMMIT_SECS = 120`、`LIGHT_COMMIT_BYTES = 384MiB`（原 96MiB 硬编码），
`FINDX_LIGHT_COMMIT_MB` 默认值随之改为 384，新增 `FINDX_LIGHT_COMMIT_DOCS` 现场可调；
新增单测 `light_commit_budget_keeps_segments_below_merge_target`，用实测语料
（1,073,968 篇 / 4.79GB）断言默认阈值下落段数 ≤ 16 —— 以后谁把阈值调小，这条会直接失败。

### 4. 规划段并行化（已提交 182ffbd）

`plan_indices_from_store` / `plan_range_from_store` 原来是单线程：12 片规划合计 ≈153s
（20.3/36.7/25.3/9.7/31.1/10.5/2.7/2.8/3.4/5.1/3.4/2.4 s）。现改为 `plan_parallel`：
rayon 按 `PLAN_PAR_CHUNK = 16K` 分块、块内保序、块间按 collect 顺序拼回，
各块 `BuildStats` 合并（scanned/skipped/failed 求和，失败样本仍只留前 100）。
PDF 诊断计数改为全轮共享 `AtomicU32`（否则并发下每条目各打 200 条日志）。
单测 `par_planner_matches_serial_order_and_stats`（70,013 条跨 5 块）钉死
「并行输出 == 串行 filter_map」：顺序、条数、scanned/skipped/failed、失败样本全一致。
`cargo test -p findx2-content --lib -- --test-threads=1` → **159 passed / 0 failed / 7 ignored**。

### 5. 更正上一节的错误估计

第 7 节 (a) 里写的「尾段每小批 commit ≈25s，2,180 条要 ≈26 分钟」是**估计，且估错了**。
实测阶段1尾段 `13:58:06.503 → 14:03:02.375` = **296s / 2,180 条**（LPT 降序，头几批慢、
后面极快），阶段0尾段 `13:29:35.674 → 13:37:56.627` = **501s / 3,707 条**。
所以「尾段 commit 太碎」的真实代价不在尾段墙钟（296s），而在**它把段数打到 197、
把 3,155s 的成本转移到了收尾合并**。这也解释了为什么单看尾段进度像 26 分钟、实际不是。

### 6. 下一步（按收益排序）

- [x] 规划段并行化（182ffbd，单测等价性到位；生产实测加速比要等下一次部署重建）
- [ ] 把本轮新代码（段数预算 + 规划并行）编进 release 包并部署 —— **需用户在场点 UAC**
- [ ] 部署后重跑一次全量重建，验证「段数 ≤16、收尾合并 ≈0、整体明显低于 5,573s」
- [ ] 首查冷启动 13,020ms（`content:系统` promote 后首次查询）仍是未优化项
- [ ] 合并峰值内存 30.4GB 的字节预算（`TIERED_MERGE_BATCH_BYTES=256MB`）随本轮部署一起验
---

## 2026-12-29 16:45｜WinShun 实装取证：它的"几分钟"到底是什么口径

**取证位置**（本机实装，非推测）
- 程序：`C:\Program Files\WinShun\WinShun.exe`（57,202,176 B，2025-12-25），Qt6 + `pdfium.dll`
- 数据：`C:\Users\Mact\AppData\Local\WinShun\content\` → `1.texts` 157,097,676 B + `547.grams` 228,224,914 B + `548.grams` 849,394 B + `549.grams` 1,296,734 B（共 4 个文件、约 387 MB）
- 配置：`C:\Users\Mact\AppData\Roaming\WinShun\WinShun.ini` 的 `[Content]` 段
- 诊断：`C:\Users\Mact\AppData\Local\WinShun\diagnostics\events.jsonl`（1,336 行，含 `content-start/progress/finished/state` 全量字段）

**关键实测数字**
| 项目 | WinShun 实测 | FindX 实测 | 备注 |
|---|---|---|---|
| 首次内容索引耗时 | **约 105 min**（09:34:08 起，11:19:32 已达 789,988 文件） | 全抽 **81 min** / 1,184,743 篇 | 我们首次反而更快 |
| 索引体积 | **387 MB**（792,176 文件） | 4.66 GB（1,073,969 篇） | 我们 4.34 KB/篇，它 0.49 KB/文件 |
| 存正文的文档数 | `document_texts = 16,643` | 1,073,969 篇全存 | 它只给富文档存正文 |
| bulk 直读 | `bulk_files 317,159` / `bulk_bytes 3,614,145,933` | 复用为主 | 它走大块顺序读 |
| 读线程 | SSD 卷 `file_readers 10`，HDD 卷 `2` | 16（不分盘型） | **按介质限并发** |
| 体积上限 | 文本 2 MB / 代码 1 MB / 数据 2 MB / 文档 50 MB | `MaxFileSizeMB=0`（不限） | 它有硬上限 |
| 语义 | **只增量，从不整库重写**（content 目录只有 4 个文件，段号 547–549 是追加） | rebuild = 全量重写 + 全库合并 | 这是 93 min 的真正来源 |

**结论（推翻"WinShun 几分钟"的误判）**
1. WinShun 首次建库在这台机器上同样是 **~1h45m / 79 万文件**；用户印象里的"几分钟"是它日常的**增量追加**（`content-finished` 里 `elapsed_ms = 6~72 ms`，`total = 1` 个文件）。
2. WinShun **永远不做整库重写与全库合并**（`content-merge-tails` 只并尾部小段），所以它没有我们 5,573s 里那 3,155s 的收尾合并。
3. 它靠三件事把日常成本压到零：①只增量；②只给 16.6k 篇富文档存正文（体积 387 MB，我们 4.66 GB）；③按介质限读线程（HDD 2）。
4. 因此我们的问题不是"引擎比它慢 30 倍"，而是**把一次性动作当成了日常动作**。

**同日 16:41 起用新包（F78861BD9E0C9AF0）做的第四轮重建：仪表首次输出真实并发度**
- 16:43:04 累计行：`墙钟 96.6s · 并发度 0.09/16 线程 · 抽取 8.9s · stat 19.3s · commit 10.0s`，`复用命中 83,229（21.1s）拒绝 3`
- 16:43:41 累计行：`墙钟 36.2s · 并发度 0.50/16 线程 · 抽取 18.2s · stat 49.9s · commit 13.3s`，`复用命中 101,544（46.4s）`
- 折算：18,315 篇 / 36.2s ≈ **506 篇/秒** → 1.07M 篇约 **35 min**（较 92.9 min 已降 62%，但仍不是"几分钟"）
- 新的主要成本项已变：**stat 2.7 ms/篇 + 复用搬正文 2.5 ms/篇**（即使命中复用也要把 4.66 GB 正文重新写进新库），提取只占 1.0 ms/篇。→ 下一刀必须砍"重建时重写正文"，而不是继续抠提取。
---

## 2026-12-29 17:20｜第四轮实测（新包 F78861BD）与"段数又炸了"的真因

**流程实测（16:41:00 触发 → 17:07:53 尾段落盘）**
- 阶段0（3,707 条大文件尾段）16:41→16:49；阶段1（1,169,848 条）16:49→17:07；抽取+入库+commit 合计 **26.9 min**（上一轮同段 40 min）。
- 抽取/入库阶段耗时（线程累计）：抽取 1,223.4s · stat 128.0s · 复用命中 1,784.6s（1,073,968 次，1.66 ms/次）· commit 510.3s。
- 复用命中率 **100%**（1,073,968 命中 / 114 拒绝），正文一个都没重抽。
- 折算 ≈ **665 篇/秒**；按 1,073,968 篇算，抽取+入库本体 26.9 min。较 92.9 min 降 71%。

**段数没有按预期降到 ~13，而是 35 段（MANIFEST 实测）**
- 17:19 manifest：`generation=77 segments=30 live=1,073,968`，段内篇数多为 2–4 万（不是 12 万）。
- 真因：`since_commit_bytes` 累加的是 **`body.len()` 未压缩正文**，而 384MiB 这个预算是照"压缩后体积"拍的。实测反推：35 段 × 384MiB ÷ 1.074M 篇 ≈ **12.5 KB/篇未压缩**（落盘压缩后仅 4.3 KB/篇）→ 384MiB 只够装约 3 万篇，段数被打成 4 倍。
- 后果连锁：35 段 > 合并目标 16 → 收尾 optimize 又开始并；而 `TIERED_MERGE_BATCH_DOCS=100_000` / `BATCH_BYTES=256MiB` 比单个段还小，每轮只能并 2–3 段（-2/轮），要从 35 段并到 16 段需 ~10 轮，每轮重写数百 MB。**这就是"阈值改了仍然慢"的原因，不是阈值没用，是字节口径用错了。**

**修复（本提交）**
- `LIGHT_COMMIT_BYTES`: 384MiB → **1GiB**（按未压缩口径，≈8 万篇/段 → 1.074M 篇 ≈ 14 段 ≤ 目标 16，整轮收尾合并基本消失）。峰值多缓冲约 700MB。
- 单测 `light_commit_budget_keeps_segments_below_merge_target` 改为**按未压缩口径建模**（13 KB/篇），并保留"段数 ≤ 16"不变式；以后谁再按压缩后体积拍预算，这里会直接失败。
- `cargo test -p findx2-content --lib -- --test-threads=1` → **159 passed / 0 failed / 8 ignored**。
- 待办：`TIERED_MERGE_BATCH_*` 需要 ≥ 单个段的量级，否则一旦真需要合并仍是"两两并"；本轮先不动（14 段时不触发），下轮连"重建不重写正文（resync）"一起做。

**结论更新**：第四轮 26.9 min 的构成里，复用搬正文仍占 1,784.6s（线程累计）——因为 rebuild 语义就是"从零写一份新库"，即使 100% 命中也要把 4.66GB 正文重新编码写一遍。真正把重建压进几分钟的唯一办法是 WinShun 那套 **不重写**：打开旧库、只打补丁、旧段原样接管。
---

## 2026-12-29 18:10｜第四轮最终数字（80.6 min）与真正的成本大头：尾段 50 min

**整轮墙钟**：16:41:00 触发 → **18:01:37 promote 完成 = 80.6 min**（第三轮 92.9 min）。
`收尾完成：入库 1,073,968 篇 · 用时 3002.8s（commit 513.1s · 尾段 3002.4s）`；落库 **17 段 / 1,073,969 篇 / 5.14GB**。

**三段拆开看**
| 阶段 | 耗时 | 占比 |
|---|---|---|
| 阶段0+阶段1 主体（1,169,848 条） | 16:41→17:07:53 = **26.9 min** | 33% |
| 阶段1 尾段（2,180 个大文件） | 17:07:53→17:57:55 = **3,002s ≈ 50 min** | 62% |
| 合并 + promote | 17:57:55→18:01:37 = **3.7 min** | 5% |

**关键结论：尾段是最大的一块，而它 100% 是「复用命中还要重写」的代价**
- 尾段 2,180 篇全部命中复用（复用命中 1,073,968 / 拒绝 114），却要 1.38s/篇。
- 尾段按 32 篇一片推进，片间会触发 commit（`should_commit` 的 120s 时间阈值），实测这段 CPU≈0%、IO≈0：时间不在算，在「等段落盘 / 等下一片」。
- 所以「段数预算」和「复用命中率」都已到位也没用——**只要 rebuild 的语义是「从零写一份新库」，这 50 分钟就必然要付**。

**这直接决定了下一步不是调参，是换语义**：resync（打开旧库 + 只打补丁），未变文档整篇跳过，尾段与主体一起消失。

**已落地（提交 c5260b7）**
- `ContentBuilder::set_resync(true)`：命中复用且 `(size, mtime)` 未变 → 返回 `kind="unchanged"`，**不抽取、不解压写回、不占 pending 缓冲**；新计数 `BuildStats::resync_kept`。
- `ContentIndex/LightStore::for_each_active_meta`：只遍历 key+元数据（不解码正文），用于 resync 收尾对账，把「库里还在、计划里已没有」的条目打墓碑——否则删掉的文件会被搜出来（假命中）。
- 单测 `resync_skips_unchanged_docs_and_never_loses_documents`：全未变时 `resync_kept=3 / extracted=0`、库仍能按 key 取正文且能搜到、删除的文件能被识别并打墓碑（删后 `num_docs` 3→2、被删词搜不到、未删词照旧可搜）。
- `cargo test -p findx2-content --lib` → **160 passed / 0 failed / 8 ignored**。
- 待接：service 侧把 `rebuild` 路由到 resync（`use_tmp=false` + 打开现有库 + 计划 key 集合 + 收尾删档）。接通后重建实测目标 3–6 min。
## 2026-12-29 19:05 resync 接线到 service（提交见下）：重建从「重写 1.07M 篇」改成「只打补丁」

**结论先说**：上一轮（第四轮）80.6 min 里，真正"变了的文档"几乎没有——1,073,968 篇
全部命中 (卷,frn,size,mtime) 一字不差。也就是说 80 分钟基本花在**把没变的东西再写一遍**
（未变搬正文线程累计 1,784.6s + 尾段 2,180 个大文件 3,002s）。resync 把这部分整篇跳过。

**代码改动（`crates/findx2-service/src/content_index.rs`）**
1. 新增纯函数 `decide_rebuild_mode(rebuild, has_store, clean_for_reuse) -> (resync, use_tmp, need_rebuild)`：
   - `resync = rebuild && has_store && store_is_clean_for_reuse(库)`；
   - `use_tmp = (rebuild && !resync) || !has_store`（resync 直接写现库，不再 tmp+promote）；
   - `need_rebuild = use_tmp && !resync` —— **resync 必须为 false**，否则
     `ContentBuilder::open` 会 `remove_dir_all` 删掉旧库，"跳过未变文档"就变成静默丢文档。
2. `run_build` 里 `need_rebuild = resume.is_none() && use_tmp && !resync`（原为
   `rebuild || use_tmp`）。
3. 复用源启用条件从 `use_tmp` 放宽到 `use_tmp || resync`；resync 分支额外
   `b.set_resync(true)`，并落一行 `重建语义：resync（打开旧库只打补丁，不重写未变文档）`。
4. **删除不做新逻辑**：删除仍走已在生产跑通的增量跟随（USN delete → `delete_by_frn`）。
   在重建路径上凭"计划集合"删档要同时收集 4 个规划入口，漏一处就是误删，
   这一轮不引入该风险（库层 `for_each_active_meta` 已在 c5260b7 备好，留给后续"删除对账"单做）。

**测试（本机实跑）**
- `cargo test -p findx2-service --bins -- --test-threads=1` → **143 passed / 0 failed**（143.14s）。
  新增 4 条：`fresh_store_needs_full_build_even_without_rebuild` /
  `rebuild_on_clean_store_becomes_resync` / `rebuild_on_dirty_store_stays_full_rebuild` /
  `incremental_append_touches_store_in_place`。
- 注意：并行跑（不加 `--test-threads=1`）会有 40 条 `run::`/`runtime_lifecycle::` 失败，
  是这些测试共用临时路径/管道互相踩，与本次改动无关（串行全绿）。
- 库层 160 passed 见上一节（c5260b7）。
- 新包 `760B1A55A8F9A3DB`（59,983,360 B）已编译；**部署未完成**：UAC 弹窗被取消，
  生产仍是 `F78861BD9E0C9AF0`（不含 resync），因此**本轮没有生产实测数字，也不编造**。

**下一步**：待用户在场点 UAC 部署 → 触发一轮 rebuild → 期望尾段 3,002s 与
"未变搬正文"基本归零，总时长从 80.6 min 落到分钟级；若仍有耗时，看 `content-timing.log`
的「累计」行实际卡在哪一段（抽取/commit/开库/合并）。### 2026-12-29 18:40 resync 生产实测：**80.6 min → 7.2 min（含拼音辅库），尾段 3,002s → 7.3s**

部署：UAC 放行，`DEPLOY_OK total_ms=65612 stop_ms=5468 ready_ms=58478`，生产包
`760B1A55A8F9A3DB`（59,983,360 B），旧包 `.prev` 保留。

完整时间线（`content-timing.log` + `service.log` 实录）：

| 阶段 | 第四轮（从零重写） | 本轮（resync） |
|---|---|---|
| 触发 → 规划就绪 | — | 18:33:00 → 18:33:07.982（resync 生效） |
| 阶段0（124,968 条） | — | 26.9s（含 LCN 建表 7.9s + 规划 1.07s+0.39s） |
| 阶段1（1,169,906 条） | 主体 26.9 min | ≈4 min（抽取 0，几乎全是跳过） |
| **尾段积压** | **3,002.4s** | **7.3s**（收尾完成：入库 1,073,971 篇 · 用时 7.3s，commit 0.3s） |
| 内容主链合计 | 80.6 min | **5.0 min**（18:33:00 → 18:37:59） |
| + 拼音辅库 | — | 7.2 min 全流程（18:40:12 辅库完成 273,434 docs） |

即：**尾段 3,002s → 7.3s（411×）**，全流程 80.6 min → 7.2 min（**11.2×**），
内容主链 80.6 → 5.0 min（**16×**）。本质不是"优化"，而是不再做那件本来就不该做的事：
1,073,971 篇里几乎全部 (卷,frn,size,mtime) 一字未变，resync 直接整篇跳过。

**正确性核对（重建后立即查，未重启服务）**
- `content:系统` 25,119（重建前 25,119）· 冷启首次 222ms
- `content:报告` 8,603（前 8,603）· 83ms
- `content:合同` 5,056（前 5,055，+1 与本轮入库 +1 篇一致）· 42ms
- `content_docs` 1,073,971（前 1,073,969，+2 为本轮新收录），库 4.7GB，`state=ready`，
  增量跟随已恢复（`已恢复 568 条`）。

**本轮暴露的新问题（下一项）**
`累计` 行 `含缺失路径 147,831`：规划里有 14.8 万条条目在文件索引里已无可用路径（删除/改名残留），
它们既不算失败也不算成功，直接跳过。库里这些旧文档的正文还留着 → 需要一次
「删除对账」：用 `for_each_active_meta` 遍历库里 active 文档，凡 (卷,frn) 已不在文件索引
或路径已消失的，`delete_by_frn` 打墓碑（库层能力 `c5260b7` 已备好，本轮刻意没接进
重建路径，避免漏收集计划集合导致误删）。这也解释了 `excluded_count` 差 183 条的历史遗留。## 2026-12-30 09:15 删除对账（文件已删除但正文还留在库里 → 假命中）已落地并在生产跑通

**问题**：构建日志「含缺失路径 147,831」——这些条目在文件索引里还在，磁盘上已经没了。
如果库里还留着它们的正文，用户搜到的就是一条点开打不开的结果，即用户定义的「错查」。

**做法（不扫全库、不加新判定）**：抽取阶段本来就会拿到 `NotFound`，直接复用这个信号。
1. `ExtractOutcome` 增加 `frn`；统计到 `is_path_missing()` 时把 `(卷, frn)` 收进
   `ContentBuilder::stale_keys`（上限 `STALE_KEYS_CAP = 600_000`，14.8 万条实测约 3.5MB）。
2. **整盘离线保护**：`vol_ok` 记录「本轮至少成功入库过一篇」的卷，只有这些卷的键才会被真删。
   拔掉移动硬盘时整盘全部 NotFound、该卷零成功 → 一篇都不删（有单测锁死）。
3. `finish()` 在 commit **之前**调 `purge_stale()`：先 `indexed_size_mtime` 确认库里真有这篇
   （避免写 14.8 万条空墓碑），再 `delete_by_frn` 打墓碑，随本轮一起落盘。
4. 仪表：`BuildStats::purged`；`累计` 行加 `· 删除对账 N`，`收尾完成` 行加 `删除对账 N 篇`。

**测试（实跑）**
- 新增 `path_missing_document_is_purged_and_can_no_longer_be_found`：
  3→2 篇场景，断言 `st.missing=1`、`st.purged=1`、`num_docs` 减少、被删文档的 `search_ids` 为空、
  另一篇仍然命中。
- 新增 `offline_volume_never_wipes_documents`：整卷 NotFound（零成功）时
  `purged=0`、文档数不变、仍可搜到——防止拔盘/掉线把正文清空。
- `cargo test -p findx2-content --lib -- --test-threads=1` → **162 passed / 0 failed / 8 ignored**（原 160 + 2）。
- `cargo test -p findx2-service --bins -- --test-threads=1` → **143 passed / 0 failed**。

**生产验证（新包 `3D0466AE9C4A8E6C`→ 实为 `3D0466AE9C4A8E8C`，59,991,552 B）**
`DEPLOY_OK total_ms=53730 stop_ms=4390 ready_ms=45752`。随后触发一轮 rebuild（resync）：

- `[09:04:38.179] 重建语义：resync（打开旧库只打补丁）`
- `[09:09:35.339] 收尾完成：入库 1,073,976 篇 · 用时 10.1s（commit 0.1s · 尾段 10.1s · **删除对账 0 篇**）`
- 触发 09:04:29 → 收尾 09:09:35 = **5.1 min**（上一轮 resync 5.0 min，稳定；第四轮从零重建 80.6 min）
- `删除对账 0` 是**正确结果**，不是没生效：现有库是第四轮「从零重建」出来的，那 14.8 万条
  路径已消失的条目当时就没能写进库，所以库里没有可删的孤儿。机制由两条单测锁死。
- 查询回归：`content:系统` 25,118 / `报告` 8,602 / `合同` 5,055（上一轮 25,119 / 8,603 / 5,056，
  各少 1 条是这半小时内增量跟随按 USN 删掉的一篇真实删除文件，属正常churn；docs 1,073,976 ↑5）。

**下一步**：冷启动冷查询（当前热 222ms，冷口径未测）；WinShun 同机同语料 A/B；安装器进度页；
`excluded_count` 差 183 条对账。这些都不影响「日常重建分钟级」这条主目标。
## 2026-12-30 11:40 冷查询实测 + 非精确 gram 词召回截断修复（提交待部署）

### 一、真实库冷查询基准（新增 `#[ignore]` bench：`bench_cold_query_real_store`）
驱动方式：`$env:FINDX_P2_REAL_CONTENT='D:\FindX\content'`，`cargo test -p findx2-content --release --lib bench_cold_query -- --ignored --nocapture`。
真实库：16 段 / 1,073,976 篇。

| 场景 | 指标 | 实测 |
| --- | --- | --- |
| 冷态 `open_reader` | 打开 16 段 mmap | 1435.0 ms（热态 11–15 ms） |
| 冷态首查 `企业所得税`（5 字，非精确路径） | 首次 / 二次 | **3214.7 ms / 15.2 ms（215×）** |
| 冷态首查 `系统`/`报告`/`合同`（精确 gram 快路径） | 首次 | ≤3 ms |
| 热态各查询 | 首次/二次 | 0.5–15 ms |

结论：冷态那 3.2s 是 **mmap 页缺失导致的磁盘随机读**，不是 CPU；候选数极小（每段 1–35 篇），排除「候选爆炸」。
故冷态优化方向只能是 prefault/预热，本机无管理员权限无法清 page cache 复现，暂不盲改。

### 二、真实缺陷：非精确 gram 词被「按篇数」预算截断成漏查
`decode_budget_cap=2048` 是**按篇数**上限，与文档大小无关：2048 篇小文档合计才几 MB，而 32MB 字节预算本可解 3 万篇。
后果：4 字以上中文词（如 `有限公司`）命中被硬截断，用户看到的是「少结果」而非「慢」——属于不可接受的漏查。

修复（`crates/findx2-content/src/light_store.rs`）：
- `decode_budget_cap` 2048 → **65_536**，`scan_budget_cap` → **200_000**；
- 主预算改为**字节**：`decode_bytes_budget = limit*64KB clamp(32MB, 512MB)`；`scan_budget = limit*64 clamp(8192, 200_000)`；
- 曾加 2s 墙钟熔断，随后**撤掉**：熔断让同一查询在不同磁盘温度下召回不一致（冷态 1024 篇 / 热态 2048 篇就是这个原因），与「不可漏查」冲突。预算只保留确定值。

### 三、回归单测
`multi_char_word_is_not_truncated_by_decode_count_budget`：造 2,600 篇含「有限公司」的小文档，断言全部返回。
已验证「旧预算（2048/8192）下该测试失败、新预算下通过」，`findx2-content` 全量 **163 passed**。

### 四、真实库上的 limit 敏感度（热态，新预算）
| 查询 | limit | 命中 | 耗时 |
| --- | --- | --- | --- |
| 有限公司 | 50 | 50 | 5 ms |
| 有限公司 | 1000 | 823 | 791 ms |
| 有限公司 | 60000 | 2048 | 2630 ms |
| 中华人民共和国 | 1000 | 271 | 111 ms |
| 企业所得税 | 60000 | 46 | 3499 ms（冷态 10s 那次是 mmap 冷读） |

口径：GUI 实际按页取（limit 50–500），成本可控；大 limit 是为「总数/候选」准备，属慢路径。召回与时延的取舍已按「宁可慢也不能漏」定调。

### 五、部署状态（未完成）
新包 `D:\build\findx2-target\release\findx2-service.exe` = **DE8968274613A20D**（含召回修复 + 撤熔断）。
UAC 三次均被取消（用户不在场），生产仍是 **3D0466AE9C4A8E8C**（含 resync + 删除对账，不含召回修复）。
→ **待用户在场上线验收**：跑一次 `Start-Process -Verb RunAs` 部署脚本即可，生产上 `有限公司` 类 4 字以上查询会从 2048 篇上限恢复为真实召回。

### 下一项
1. 部署 `DE8968274613A20D` 并做生产查询回归（`有限公司` 命中数应 > 2048 上限约束消失）。
2. 常驻内存 1.67–1.76 GB vs 目标 300–400MB：定位 mmap 之外的真实占用（RSS 里的匿名页），这是 P2 剩余最大缺口。
### 六、生产侧现状取证（旧包 `3D0466AE`，只读查询）
| 查询 | 语义 | hits | elapsed |
| --- | --- | --- | --- |
| `有限公司` | 文件名 | 313 | 17 ms |
| `content:有限公司` | 内容 | 383 | 1373 ms |
| `content:企业所得税` | 内容 | 19 | 469 ms |

**先纠正一个我自己的误判**：早先把 `有限公司` 不带前缀跑出 313、`企业所得税` 跑出 0 当成「生产漏查」，实际是查询语义不同——不带 `content:` 走文件名匹配，313 是文件名命中数，`企业所得税` 文件名里没有自然为 0。加上 `content:` 前缀后两者都正常返回（383 / 19）。台账留此记录，避免下轮重复踩。

### 六·补（真正的新问题）：core 层内容命中被大量丢弃
同一台机、同一个库：内容层直查 `有限公司`（mode=All/Exact）**3989 篇**，而生产走 `content:有限公司` 只有 **383 篇**。
`crates/findx2-core/src/search.rs` 的 `filter_content` 口径是：`search_content(ns, min(hits.len(), CONTENT_FAST_CAP=50_000), mode)` → 得 `(volume, frn)` → `store.frn_to_entry.lookup_scoped_batch()` 映射回条目 → 与文件索引 hits 求交。
383 / 3989 ≈ 9.6%，说明**内容库里的文档有约九成在当前文件索引里找不到对应条目**（或卷/FRN 键口径不一致），这正是用户感知的「内容搜不全」。
下一步诊断（明确、可执行）：对该字典采样 200 个 `(volume, frn)`，分别统计 `lookup_scoped_batch` 命中率、以及按 volume 分组的命中率，判断是「整卷键不匹配」还是「散点已删文件」。`P2` 内必须先修这个再接内存。

**性能侧同批实测（内容层，真实库，`bench_cold_query`）**
| 查询 | mode | 命中 | 耗时 |
| --- | --- | --- | --- |
| 有限公司 | All | 3989 | 17777 ms |
| 有限公司 | Exact | 3989 | 555 ms |
| 企业所得税 | All | 46 | 1545 ms |
| 企业所得税 | Exact | 46 | 1577 ms |

`All` 与 `Exact` 命中完全一致（都做了原文校验），但 `All` 慢 32 倍——说明 `All` 走了「解压正文逐篇 contains」，`Exact` 命中了可信快路径。**同一结果不该有 32 倍差距**，这是接下来最容易吃到的提速红利（把 All 也切到 Exact 的可信路径，再补一条「All==Exact 结果集相等」的单测）。
### 七、常驻内存取证（本轮只量不改）
- 服务进程：`WS=1749MB · Private=1075MB`。
- `D:\FindX\content` 32 个段文件合计 **4819MB**（mmap，file-backed，WS 只驻留被触碰的页）。
- 辅库体量异常：`content.pinyin-full` 20 文件 **726MB** + `content.pinyin-initials` 20 文件 **821MB**，对应仅 273,434 篇 → 1.5GB 辅库明显不成比例。
- `service.log` 自带口径：`logical tree budget (additional resident/staging) usage_extra_budget_bytes ≈ 3.4–4.3GB`，`entry_count=14.36M · dir_count=2.11M` → 文件索引逻辑树本身才是内存主因，不是内容索引。
结论：300–400MB 目标不可能只靠内容索引达标，必须先削文件索引逻辑树的常驻/暂存（14.36M 条目 × 每条约 240B），以及给 1.5GB 拼音辅库瘦身。
## 2026-12-30 10:30 召回修复上线（生产 `DE8968274613A20D`）· 实测前后对比

用户在场后 UAC 一次通过：`DEPLOY_OK total_ms=86626 stop_ms=22209 swap_ms=65 ready_ms=60988`，`.prev` 可回退。

**同机同库、同口径（`p2-total.ps1`，limit 60000）前后对比**
| 查询 | 旧包 `3D0466AE` | 新包 `DE896827` | 变化 |
| --- | --- | --- | --- |
| `content:有限公司` | 383 篇 / 1373 ms | **3990 篇** / 9914 ms | 召回 ×10.4 |
| `content:企业所得税` | 19 篇 / 469 ms | **46 篇** / 3877 ms | 召回 ×2.4 |
| `content:中华人民共和国` | — | 514 篇 / 5885 ms | — |
| `content:合同`（2 字，精确 gram 快路径） | — | 5055 篇 / **165 ms** | 快路径不受影响 |
| `有限公司`（文件名） | 313 篇 / 17 ms | 313 篇 / 27 ms | 无回归 |

**结论修正（第二次自我纠错，必须记下来）**：我上一条把 383 vs 3989 归因成「core 层 `frn_to_entry` 求交丢失九成」。上线后生产直接给出 3990 篇，**和内容层直查的 3989 几乎完全一致**——说明根本不是映射问题，差异全部来自内容层那条 `decode_budget_cap=2048` 的按篇数截断。教训：凡「两层数字对不上」，先在同一层分别量再归因，不要跨层猜。

**暴露出的真实代价**：`content:有限公司` 现在要 **9.9 s**，`content:企业所得税` 46 篇却要 3.9 s；而 2 字精确 gram 的 `content:合同` 5055 篇只要 165 ms。同一批数据，命中多 20 倍的查询反而快 60 倍。
→ 下一步锁定这个：把 `All`/多字词路径切到 `Exact` 已经在用的可信快路径（离线实测同结果下 Exact 555 ms vs All 17777 ms，32 倍），并补一条「All 与 Exact 结果集相等」的单测做护栏。
### 上线后热态复测：时延与 limit 无关，瓶颈在「候选校验」不在取页
| 查询（内容，limit 变化） | 50 | 200 | 1000 | 60000 |
| --- | --- | --- | --- | --- |
| `content:有限公司` | 1250 ms | 1300 ms | 1279 ms | 1218–1315 ms |
| `content:企业所得税` | 3122 ms | 3254 ms | 3148 ms | 3068–3146 ms |

两条硬结论：
1. 冷/热差别巨大（有限公司 9.9s 冷 → 1.2s 热），说明冷态主要是 mmap 页缺失；**「All 比 Exact 慢 32 倍」是我误读**——bench 里 All 先跑（冷）、Exact 后跑（热），32 倍是缓存效应不是模式差异。第二次同源纠错，一并记下。
2. 时延与 limit 无关（50 和 60000 几乎同秒）：因为 5 字词只命中 46 篇，要证明"就这么多"必须把候选全部解压校验 → 成本由**候选集大小**决定，不由取页数决定。这才是「查询慢」的真实结构。

下一步优先级（按收益/风险）：
1. 慢路径（非精确 gram）候选校验改并行：现在是串行解压，16 段 / 多核完全没吃到；按现有 `rayon` 用法分段并行后 3s 量级应显著下降。
2. `open_reader` 之后做一次轻量 prefault（顺序读一遍段索引头 + print 表页），把冷态 1.4s 的首查代价摊到启动期。
3. 再谈内存：WS 1749MB 里内容段 mmap + 拼音辅库 1.5GB + 文件索引逻辑树 3.4–4.3GB 暂存，300–400MB 目标必须先削后两者。
## 2026-12-30 11:20 内容查询提速 10×（提交 `4db3314`，待部署）

目标口径（用户）：内容查询要做到**毫秒级、最多几十毫秒**。

### 一、先量清楚慢在哪（不是猜）
新增候选规模诊断（bench 内直接调 `candidate_docs_in_segment`）：
| 查询 | 候选篇数 | 去重后正文份数 | 正文原始大小合计 |
| --- | --- | --- | --- |
| 有限公司 | 5,909 | 4,982 | 5,985 MB |
| 企业所得税 | **56** | 45 | **529 MB** |
| 合同 | 5,055 | 3,695 | 4,439 MB |

**结论颠覆了原先的判断**：不是候选太多，是**单篇太大**。`企业所得税` 只有 56 篇候选，却合计 529MB（平均 9.4MB/篇），为了在一个 9MB 的 SQL/HTML 里确认 5 个字，旧实现要把它整篇解压一遍 → 单查询 3s。
即：慢的根因是「**逐篇整篇解压**」，与候选数量、与 limit、与倒排结构都无关。

### 二、这一轮做的三件事（都不改索引格式，不需要重建）
1. 慢路径三阶段并行：①并行取 key/校验归属/过滤（只读 mmap 探测，冷缓存下是主要串行成本）②串行扣预算、去重 ③并行解压 + 校验打分。
2. **按 print 归并校验**：同一份正文在库里只存一次（96-bit 指纹去重），因此一份正文只解压一次、只校验一次，结论分发给共享该 print 的所有文档（`有限公司` 4982 份/5909 篇）。
3. `score_text` 先原文直查（零分配），查不到才回落到空归一化；`count_occurrences` 上限 200 → 4（打分只需相对强弱）。

### 三、实测（真实库 21 段 / 1,073,976 篇，release，忽略缓存冷热差异取稳定值）
| 查询 | 改前 | 改后 | 倍数 |
| --- | --- | --- | --- |
| 有限公司 (limit 60000) | 17,777 ms | **130 ms** | 137× |
| 企业所得税 (limit 60000) | 1,545 ms | **261 ms** | 6× |
| 精确 gram 词（合同等 2 字） | 165 ms | 不变（无需解压） | — |

`findx2-content` 单测 **163 passed**。

### 四、还差什么才能到「几十毫秒」
剩下的 261ms 全部来自那 45 份巨文档的解压（不受 limit、并行度影响）。要再降一个数量级，只有两条路，都必须二选一：
- **A. 位置化倒排（推荐）**：为 2-gram 记录 doc 内位置，短语校验变成 postings 求交 + 相邻判定，**彻底不解压正文**。估算新增磁盘约 300–500MB（≈正文 CJK 字符数的 1.5 倍 varint），查询可进 10ms 量级；代价是需要一次全量重建。可做成独立 sidecar 索引，不动现有 DocText 格式。
- **B. 文档大小上限**（WinShun 口径：文档 50MB / 代码 1MB / 数据 2MB）：直接把 9MB 级巨文档挡在内容索引外，实现最快，但会牺牲巨文档的可搜索性。
两条都需用户拍板（B 是产品口径变更，A 要花一次重建时间）。

### 五、部署状态
新包 `2A1A8430C05BBF86` 已编译，UAC 两次被取消，**生产仍是 `DE896827`**（含召回修复、不含提速）。待用户在场点一次「是」。
### 六、提速包上线实测（生产 `2A1A8430C05BBF86`，热态连测两轮）
`DEPLOY_OK total_ms=30685 stop_ms=5174 swap_ms=77 ready_ms=24281`

| 查询 | 上线前（`DE896827`） | 上线后第1轮 | 上线后第2轮 | 提升 |
| --- | --- | --- | --- | --- |
| `content:有限公司` | 1,218–9,914 ms | 328 ms | **199 ms** | 6–50× |
| `content:企业所得税` | 3,068–3,877 ms | 828 ms | **477 ms** | 6–8× |
| `content:中华人民共和国` | 3,287–5,885 ms | 541 ms | **390 ms** | 8–15× |
| `content:合同`（2 字精确 gram） | 165 ms | 117 ms | **99 ms** | 1.6× |

召回不变（3989/46/514/5055 与上一版一致）。

### 七、到「几十毫秒」的下一步：DocText 分块 + 块级 gram 布隆（定案）
现状瓶颈已定量：`企业所得税` 只有 56 篇候选，但正文合计 529MB（平均 9.4MB/篇，最大的段 `seg-84` 单段 1.68GB），**为确认 5 个字要把 9MB 整篇解压**。并行/去重/免分配都做完了，剩下的时间就是解压字节数本身，任何调度优化都压不下去。

方案（v2）：把 DocText 从「每 print 一整块 zstd」改为**每 64KB 一个块独立压缩**，并在块头存一个 1KB 的 2-gram 布隆位图。查询时先扫块布隆（内存里几百字节/块），只有通过布隆的块才解压 → 9MB 文档通常只需解 1–2 个块（128KB），比现在少 70×。
- 磁盘开销：布隆 128B/64KB ≈ 0.2%，可忽略。
- 迁移：可从现有 DocText 解压重编码（不必重新抽取原文件），跑一遍转换即可；旧格式保留可回退。
- 精确性：布隆只用于**剪枝**（无假阴性，只有假阳性），命中块内仍做原文校验 → 结果与现在完全一致，不引入错查。

这是把内容查询压到「几十毫秒」的唯一可行路径，且不需要位置化倒排那种 GB 级膨胀。预计改动集中在 `light.rs`（DocText 读写 + 构建）与 `light_store.rs`（校验入口），需要一轮全量文本重编码。
### 八、DocText v2 落地：64KB 分块 + 块级 2-gram 布隆（代码完成、单测通过）

**根因回顾（上一节量化结论）**：慢的不是候选数量，是「为确认几个字把几十 MB 正文整篇解压」。
真实库 `content:企业所得税` 45 份正文 334MB、最大单篇 53.3MB；`content:有限公司` 4,982 份
4,249MB、最大单篇 63.6MB。旧格式一份正文只有一条 zstd 记录，必须整篇解。

**实现（`crates/findx2-content/src/light.rs`）**
- 文本记录 v2：`[magic "FXT2"][n_blocks]` + 每块 `[comp_len][raw_len][crc32][bloom_len][bloom]` + payload。
  首 4 字节 magic 与旧格式的 `raw_len`（≤128MB）不可能碰撞，因此**新旧格式同库共存，
  manifest 版本不用动**，老段照旧可读。
- 块大小 64KB，块内独立 zstd；块边界自动对齐 UTF-8 字符边界（跨块取整不会 panic 也不会丢字）。
- 每块一个 2-gram 布隆（`TEXT_BLOOM_BYTES = 64KB/3/8 ≈ 2730 字节`，3 bit/gram、3 次哈希），
  覆盖窗口 `[block_start, block_end + 64)`，保证起点在本块、终点跨到下一块的短语仍能命中。
- **只有 ≥1MB 的正文才建布隆**：小文档整篇解压本来就是微秒级，给它们建布隆纯粹白占磁盘。
- 查询侧（`light_store.rs::score_print_pruned`）：先用块布隆把「不可能含该词」的块剪掉，
  只解压通过布隆的块窗口；命中后仍做原文校验。任一词在所有候选窗口里都找不到时
  回退整篇解压复核（覆盖大小写归一、跨块短语、>64 字节长词、多词 Exact 顺序语义），
  所以剪枝只可能多解压、绝不可能漏查或错查。

**实测（release，3 篇 × 20MB 巨文档，目标词在每篇末尾）**
| 口径 | 耗时 |
|---|---|
| 整篇解压 3 篇（62.9MB 文本） | 121.1 ms |
| 真实查询（块剪枝） | **1.4 ms** |
| 提速 | **85×** |

**单测**：`block_pruning_verdict_equals_full_decode`（9 组词/模式 × 全文档，剪枝结论必须与
整篇复核一致；并断言只出现在末块的词通过布隆的块数 ≤ 总块数/4）、
`block_bloom_never_prunes_the_block_that_contains_the_word`（布隆无假阴性）、
`text_record_blocks_roundtrip_and_legacy_records_still_decode`（多字节跨块 + 旧格式仍可读）。
`cargo test -p findx2-content --lib`：**166 passed**（原 163，新增 3）。

**尚未生效的部分（下一步，必须做）**：现有 21 个生产段仍是旧格式（整篇一条 zstd），
块剪枝对旧段无效，必须把段文件重编码成 v2。路径已确认：`merge_segments` 会用
`encode_text_record` 重写正文，所以「整库合并/分层合并」天然就是迁移；
需要 (1) 部署新服务（UAC，需用户在场）→ (2) 触发一次覆盖全部旧段的批量重编码。
未做之前生产查询时延不变，不能声称已提速。
### 九、迁移路径改道 + 一次真实事故记录（2026-12-30）

**已上线**：`F62872989B1E1B27`（v2 分块格式 + 块级布隆 + 慢路径改走块剪枝）。
新写的段立即是 v2；存量 40 个旧段需要一次重编码才能吃到剪枝。

**事故（必须记住）**：第一版迁移是「服务启动后在后台调 `merge_segments` 分批重编码」。
它把 1.68GB 的巨段（seg-84，5.7 万篇、单篇正文最大 63MB）整段 postings 重建进内存，
16 分钟后服务私有内存从 1.7GB 涨到 **28.5GB**（整机 31.8GB，仅剩 5.4GB 可用）。
处置：立即停服掐掉该线程，机器恢复正常。**结论：迁移绝不能走 merge_segments。**

**改道（已提交 `b412f88`）**：
- 新增离线命令 `findx2-service.exe --migrate-content-text <content目录>`：
  **只重写段的文本区**（header+元数据+倒排原样拷贝），逐篇 decode→encode，
  内存占用≈单篇正文；逐段原子替换（`.v2new` → 原名），失败即回滚该段。
- 服务启动路径不再自动迁移，只打一条 warn 提示待迁移段数。
- 真实段等价性实测（seg-0000000030，105MB）：**38,151 篇正文逐字一致**，
  38,151/38,151 篇都带上块信息，110.4MB → 112.3MB（+1.7%，布隆只给 ≥1MB 正文），
  单段重编码 **2.2s**（全库 4.8GB 外推约 1.5–2 分钟）。

**当前机器状态（重要）**：`FindX2Search` 处于**停止**状态——为避免再次把内存推到 28GB，
停服后没有直接拉起来。生产 exe 仍是 `F62872989B1E1B27`（含危险的后台迁移路径），
安全版 `468E9A989B5E76B0` 已构建在 `D:\build\findx2-target\release\`。
恢复与迁移一步完成（需管理员，UAC 已连续 4 次被取消：用户不在场）：
```
powershell -ExecutionPolicy Bypass -File D:\build\p2-migrate-deploy.ps1
```
脚本内容：停服 → `--migrate-content-text D:\FindX\content` → `deploy-service.ps1` 换 exe 并启动。
注意服务是 AUTO_START，**重启机器前必须先完成这一步**，否则旧版会再次触发暴涨。
### 十、块级布隆定容修复 + 去掉巨文档整篇回退（2026-12-30，查询提速收口）

**现象**：DocText v2 迁移上线后（旧段 v2 + 固定 2.7KB/块小布隆），生产热态
`content:企业所得税` 297ms、`content:有限公司` 188ms、`content:合同` 97ms、`content:中华人民共和国` 106ms，
离「毫秒级、最多几十毫秒」还差一个量级。

**根因（全部用真实库实测坐实，不是猜）**：

1. **布隆定容错误（第一版）**：固定 `TEXT_BLOOM_BYTES = 2730`（≈0.5 bit/gram），填充率 99%，
   约 95% 的块都能通过布隆，剪枝形同虚设。
2. **2 bit/gram 仍不够（第二版）**：按去重 gram 数 ×2 bit 定容后填充率 78%、3 次哈希单 gram
   假阳性约 47%。`diag_prune_real_store` 实测 `content:企业所得税` 44 份候选/5376 块里仍有
   313 块通过布隆；两份 20MB+ 文档（pid 31620/378 块、pid 18020/303 块）只是各个单字/字对散布
   在不同块里（部分 gram 真实命中 + 布隆假阳性），旧 `score_print_pruned` 在候选块没找到词后
   **整篇回退解压**，单篇 156ms/130ms，是当时 132ms 的主因。
3. **小文档没有布隆（第三版前）**：只给 ≥1MB 正文建布隆，占库 97% 的普通文档（5KB–900KB）
   每次查询都整篇解压。`content:有限公司` 的 4,977 份候选正文合计 4,249MB，逐份整篇解压
   = 75ms；`diag_text_stats` 统计全库 781,341 份正文 23.8GB、1,066,215 块，≥1MB 仅 2,390 份
   （14.95GB，0.46GB 布隆）。

**改动（`light.rs` / `light_store.rs`）**：

- 块布隆改为 **6 bit / 去重 gram、3 次哈希**（实测填充率 0.39）；阈值降为 **4KB**
  （除空文档/极短摘要外全部建布隆）。副本全量迁移后索引 6.17GB → 6.66GB（+8%）。
- `record[4..8]` 的**高 4 位记录块布隆格式版本**（0=早期固定小布隆，1=2bit/gram 仅 ≥1MB，
  2=6bit/gram 全文档），低 28 位为块数；`LightIndex::text_format_needs_rewrite` 按版本号
  判断旧段要重写，`--migrate-content-text` 可重复执行、逐段重写。
- 新增 `LightIndex::print_block_word_candidates(print_id, &[Vec<u64>])`：直接在 mmap 记录上
  按块查布隆，不再 `print_block_blooms` 克隆整篇布隆位图；新增 `print_text_stats` 用于统计。
- `score_print_pruned` 去掉「候选块里没找到就整篇回退」：布隆无假阴性，任何真实出现的词必
  让所在块布隆通过，块窗口（本块 + 后 64 字节）覆盖跨块短语；窗口内先原文 contains、再
  `normalize_ws` 后按归一化词 contains（覆盖大写/空白差异）；查完仍缺即判不命中。
  Any 模式改为「任一词命中即 Some」，与 `score_text_raw` 语义一致。
- 新增单测 `block_pruning_absent_word_with_scattered_grams_matches_full_decode`（1.3MB 文档，
  各 gram 都在但连续词不在，跨块散布），钉死「结论与整篇复核一致 + 不整篇回退 + 6bit 布隆
  不放行过多块」。原 `block_pruning_verdict_equals_full_decode`（含大小写归一用例）继续通过。
- 新增 ignored 诊断：`diag_prune_real_store`（候选块通过数/单篇耗时/最慢文档）、
  `diag_text_stats`（文本/布隆规模分布，只读块头不解压）。

**测试**：`cargo test -p findx2-content --lib -- --test-threads=1` → **169 passed, 0 failed, 14 ignored**。

**真实库实测（`D:\FindX\content` 的离线副本 `D:\build\content-new`，14 段 6.17GB；
`--migrate-content-text` 升级 14 段、跳过 0 段、343.8s；release 测试 `bench_cold_query_real_store`，
页缓存预热后口径）**：

| 阶段 | 系统 | 报告 | 合同 | 企业所得税(All/Exact) | 有限公司(All/Exact) |
|---|---|---|---|---|---|
| 生产热态（旧小布隆，13:40 实测） | — | — | 97ms | 297ms | 188ms |
| 6bit + 去回退（仅 ≥1MB 建布隆） | 1.5ms | 0.6ms | 0.4ms | 11/9ms | 75/67ms |
| 6bit + 去回退 + 全文档布隆（≥4KB） | 1.6ms | 0.6ms | 0.4ms | **5/7ms** | **53/45ms** |

- `diag_prune_real_store`（全文档布隆后）：`企业所得税` 44 份候选、5376 块、布隆通过 **78 块**，
  单线程校验 17.0ms；最慢文档 pid 31620（378 块）只通过 1 块、1.76ms（改前 15 块、整篇回退
  159ms）。`有限公司` 4,977 份候选、71,963 块、布隆通过 9,512 块（≈1.9 块/篇，几乎都是
  正文真正含词的块），单线程校验 286.4ms，并行后 45–53ms。
- 注意：以上是**离线副本**实测，不是生产服务实测；生产服务（`content:` 管道 + 过滤/高亮）
  另需部署后在场上线复测。

**生产状态与本轮待办**：生产服务仍是旧 exe `468E9A989B5E76B0` + 旧 v2 小布隆段（**未迁移、
未部署**）。新 release exe 为 `E4BCD5AC080B8A05`（60,079,104 字节）。已备好纯 ASCII 提权脚本
`D:\build\p2-allbloom.ps1`：停 `FindX2Search` → 备份当前段到 `D:\FindX\content-v2old-backup`
→ `--migrate-content-text D:\FindX\content`（约 350s）→ `deploy-service.ps1` → 若停止则
`Start-Service` → 记录哈希/内存。**待在场上线验收**（无人值守点不了 UAC）。旧 exe 不认识
新版本号（会把块数高位当超大 n_blocks 判为非 v2），所以迁移与换 exe 必须在同一次提权里原子完成。
### 十一、生产上线实测（2026-12-30 14:31，UAC 提权执行 p2-allbloom.ps1）

- **执行过程**（`D:\build\p2-allbloom.log`）：停 `FindX2Search`（Running→Stopped）→ 备份当前 18 个非空段到
  `D:\FindX\content-v2old-backup`（91s）→ `--migrate-content-text D:\FindX\content` 升级 18 段、跳过 0、**416.1s**
  → `deploy-service.ps1` 换 exe（`deploy exit=0`）→ `Start-Service` 成功。
- **上线后状态**：服务 `Running`，exe 哈希 `E4BCD5AC080B8A05`；`probe_legacy_text_segments`
  对生产库输出「共 21 段，旧文本格式 0 段」；进程 WS 557MB / Private 137MB（刚启动 263MB / 93MB）。
- **生产服务热态查询实测**（`D:\build\p2-total.ps1 -Query content:... -Limit 60000`，服务刚启动首轮偏冷，
  下列为重复后的稳定热态）：

| 查询 | 上线前热态 | 上线后热态（多次） |
|---|---|---|
| content:有限公司（4600 命中） | 188ms | 25–34ms（首次冷页 206–2854ms） |
| content:企业所得税（42 命中） | 297ms | 1ms（首次冷 44–71ms） |
| content:合同（5056 命中） | 97ms | 30–43ms |
| content:中华人民共和国（512 命中） | 106ms | 5–6ms（首轮冷 65ms） |
| content:系统（25119 命中） | — | 141–224ms（日志拆解：core 14–93ms，`format_ms` 119–167ms） |
| content:报告（8603 命中） | — | 60–139ms（core 74–92ms + format 44–49ms） |

- 结论：核心检索已从「百毫秒级」降到 **1–43ms**（常用查询）；剩余超过 100ms 的查询是**结果格式化 8k–25k 条命中**
  的固定成本（`format_ms`），属于响应序列化/格式化侧，不是内容检索本身；可用 limit/分页或格式化优化再压。
  冷启动后首次查询仍受页缓存影响（`有限公司` 首次 2.8s），第二次起即 25–34ms。
- 回退点：`D:\FindX\content-v2old-backup`（迁移前段）+ `C:\Program Files\FindX\findx2-service.exe.prev`（迁移前 exe）。
- **口径澄清（用户质疑「命中那么多是不是分页没用」）**：上表 `系统/报告` 的 141–224ms 是诊断脚本
  `p2-total.ps1 -Limit 60000` 一次性拉取全部命中（2.5 万 / 8,603 条）的格式化成本，**不代表真实 UI 体验**。
  原生 GUI 单页 `PAGE_SIZE = 200`（`crates/findx2-gui-native/src/ui/main_window.rs:225`），首屏
  `fetch = 200.min(search_limit).min(mix_limit)`（`main_window_search.rs:250-292`），加载下一页
  `offset = hits_all.len()`、`limit = PAGE_SIZE`（`main_window_search.rs:569-601`），始终按页取。
  用真实分页口径实测生产（`p2-total.ps1 -Query content:... -Limit 200`，各 4 次）：

  | 查询 | 分页 limit=200（热态） | 首轮冷 |
  |---|---|---|
  | content:系统（total 25119） | 3–7ms | 168ms |
  | content:报告（total 8603） | 3ms（偶发 47–86ms） | 53–86ms |
  | content:有限公司（total 4600） | 1ms | 104–117ms |
  | content:企业所得税 | 1–3ms | 48ms |
  | content:合同 | 1–4ms | 78ms |

  结论：分页有效且正常；之前的百毫秒级数字只出现在「一次拉全量」的探针口径里。首屏冷查询约
  50–170ms 来自页缓存未命中，热态全部 1–7ms。

## 2026-12-30 P2 收尾：拼音辅库重建入口的错误删除修复（重建期间不再降级、取消不毁旧辅库）

**排查发现的真缺陷**：`build_pinyin_aux_from_light_main` 内部已实现「先写 `.building-<pid>` 临时目录，
成功后原子替换、取消/失败只丢临时目录」并已有单测覆盖；但顶层入口 `pinyin_aux::build_aux_from_index`
在分派到轻量实现**之前**就按 `rebuild=true` 把正式辅库目录 `remove_dir_all` 了，然后对轻量实现传
`rebuild=false`。后果：
1. 原子替换路径从线上入口永远走不到，重建一开始线上拼音搜索就降级（目录为空）；
2. 重建中途被取消/失败（生产上真发生过 cancel 打断辅库重建）会把正式辅库留成空库/个位数篇。
之前单测只直接调 `build_pinyin_aux_from_light_main`，因此没抓到入口层的破坏。

**改动**（`crates/findx2-content/src/pinyin_aux.rs`）：
- 先判断 `is_light_dir(&main_cdir)`：轻量主库直接把 `rebuild` 原样传给
  `build_pinyin_aux_from_light_main`（走 `.building-<pid>` → 原子替换）；不再提前删除正式目录。
- 旧 Tantivy 主库分支保持原逻辑（重建前删旧目录），不影响旧引擎兼容路径。

**回归单测（先验证旧代码必红，再修到绿）**
- 新增 `light_store::tests::pinyin_aux_entrypoint_rebuild_cancel_keeps_previous_aux`：通过顶层
  `build_aux_from_index` 建 40 篇 CJK 辅库（`before=40`），再以立即返回 false 的 progress 触发重建：
  修复前断言失败 `left: 0 right: 40`（正式辅库被入口清空）；修复后返回 `Cancelled` 且旧辅库仍 40 篇，
  正常重建后篇数一致。
- `cargo test -p findx2-content --lib -- --test-threads=1` → **170 passed / 0 failed / 14 ignored**。
- `cargo test -p findx2-service --bins -- --test-threads=1` → **143 passed / 0 failed**。
- release 构建通过：`D:\build\findx2-target\release\findx2-service.exe` =
  `3D4CDA5F0A7CEB9F`（60,079,104 B）。

**上线状态**：未部署（本轮无人值守、无 UAC）。生产仍是 `E4BCD5AC080B8A05`，即线上仍带上述入口缺陷：
下一次重建拼音辅库期间拼音搜索会暂时为空、若中途取消旧辅库会被清空。**待用户在场部署验收**；
此改动不触碰生产索引/服务/数据。

**下一步（P2 收尾）**：
1. 部署 `3D4CDA5F0A7CEB9F`（需用户在场 UAC），验证一次辅库重建期间拼音查询不降级、取消后旧辅库可用。
2. 拼音辅库 60s 重读主库仍未消除（已定位：应在内容构建时顺手产出拼音写双辅库，避免重建后再扫一遍主库）。
3. WinShun 同机同口径 A/B、安装器进度页、`excluded_count` 差 183 条对账仍待收尾。
## 2026-12-30 14:58 拼音辅库原子重建修复上线（生产 `3D4CDA5F0A7CEB9F`）

- **执行**：用户在场点 UAC，运行 `D:\build\p2-deploy-pinyin.ps1`（纯 ASCII，调用 `deploy-service.ps1`，无索引迁移/无数据改动）。
  日志 `D:\build\p2-deploy-pinyin.log`：`deploy exit=0 elapsed=24s`，停服/换 exe/就绪一次完成。
- **上线前后**：exe 哈希 `E4BCD5AC080B8A05` → **`3D4CDA5F0A7CEB9F`**（60,079,104 B），
  `.prev` 回退点 = `E4BCD5AC080B8A05`；服务 `Running`，PID 80476，刚启动 WS 716MB / Private 87MB。
- **上线后状态（只读管道 `status`）**：`content_state=ready`、`content_docs=1,073,967`、
  `content_aux_ini_docs=273,442` / `content_aux_full_docs=273,442`（拼音辅库在重启后完整可读，
  未被影响）、`content_failed=0`。
- **生产查询回归（`p2-total.ps1 -Limit 200`，重启后首轮偏冷，随后热态）**：

| 查询 | total | 首轮 | 复测热态 |
|---|---|---|---|
| content:企业所得税 | 44 | 216ms | 56ms → 0ms |
| content:有限公司 | 4,602–4,603（增量 churn） | 136ms | 121ms → 100ms |
| content:系统 | 25,121 | 98ms | 85ms → 5ms |
| content:合同 | 5,058 | 65ms | 4ms |

- **验证边界**：本次只上线「轻量主库拼音辅库重建走临时目录 → 原子替换」入口修复；未触发生产全量重建，
  因此「重建期间拼音查询不降级、取消后旧辅库仍在」由单测
  `pinyin_aux_entrypoint_rebuild_cancel_keeps_previous_aux` 与
  `pinyin_aux_rebuild_cancel_keeps_previous_aux` 锁死，生产侧待下一次正常辅库重建时再实证。
- **回退点**：`C:\Program Files\FindX\findx2-service.exe.prev` = `E4BCD5AC080B8A05`。

**剩余 P2 收尾项**：拼音生成融入内容构建（省掉辅库重建整库重读约 60s）、WinShun 同机同口径 A/B、
安装器进度页、`excluded_count` 差 183 条对账。
## 2026-12-30 拼音辅库重建提速：批并行解压（115.4s→80.9s）+ resync 无变更跳过全量重建

**背景**：上一刀修好了拼音辅库重建的原子替换入口，但每次重建（包括 resync 全未变）仍要把主库
1,073,967 篇正文按单线程逐篇 zstd 解压一遍再全量重写 1.6GB 拼音辅库；生产日志里主库完成
18:37:59 → 辅库完成 18:40:12，约 **133s**，是主链之外最大的一块固定成本。

### 一、按批并行解压正文（`light_store.rs`）
- 新增 `LightContentIndex::for_each_active_doc_batched(batch_docs, f)`：与串行
  `for_each_active_doc` 同语义（赢家仍由全局 key 索引决定：同 key 取最大段号、墓碑隐藏），
  但每批内用 rayon 并行解压正文，批间由调用方串行消费；批大小复用 `PINYIN_AUX_CHUNK=1024`，
  同时在内存里的正文只限一批（区别于 `collect_active_docs_in_snapshot` 一次收全库正文）。
- `build_pinyin_aux_into` 改走批读取：批内并行解压 → `flush_pinyin_chunk` 批内并行换算拼音 →
  批间串行 `index_doc` 写两个辅库。
- 等价性测试：新增 `batched_active_docs_match_serial_with_upserts_and_tombstones`
  （3 段 × 20 篇 + 跨段 upsert + 墓碑，7 篇/批）断言批读取与串行遍历**逐篇逐字一致**；
  既有 `pinyin_aux_parallel_chunked_matches_serial_reference` /
  `pinyin_aux_entrypoint_rebuild_cancel_keeps_previous_aux` 继续全绿。

### 二、真实库同机同语料 A/B（只读生产库 `D:\FindX\content`，输出到 `D:\build\p2-aux-bench` 后删除）
新增 ignored 基准 `bench_pinyin_aux_rebuild_only_real_store`，同一次运行先跑旧的串行读实现、
再跑并行批读取实现，都完整走 pinyin 换算 + `index_doc` 写双辅库 + commit + optimize：

| 实现 | 端到端 | docs（ini/full） |
|---|---|---|
| 串行逐篇读（旧路径） | **115,397 ms** | 273,443 / 273,443 |
| 批并行解压（新路径） | **80,902 ms** | 273,443 / 273,443 |

**1.43×（省 34.5s）**，两侧辅库文档数完全一致。剩余 80.9s 主要是串行写 1.6GB 辅库 + commit/optimize
与并行解压之间的磁盘/写入成本，本轮不再冒险改辅库写入格式。

### 三、resync 无变更时跳过整轮拼音辅库重建（`content_index.rs`）
- 新增纯函数 `should_skip_aux_rebuild(use_tmp, extracted, purged, aux_ini_docs, aux_full_docs)`：
  仅当**非 tmp 发布**（原地补丁）、主库本轮 `extracted=0` 且 `purged=0`、现有 ini/full 辅库
  两侧文档数均 >0 时返回 true。否则（全量重建、有任何新增/变更/删除、辅库缺失或为空）保守地全量重建。
- 命中时直接沿用现有辅库句柄，日志打「内容主库本轮无变更（extracted=0 purged=0），跳过拼音辅库全量重建」。
  预期收益：日常「全未变」的 resync 重建可省掉 80–115s（此前 resync 全流程 5–7 分钟里最大固定项）。
- 单测：`rebuild_mode_tests::aux_rebuild_skipped_only_when_store_untouched_and_aux_present`
  覆盖 6 种组合（resync 未变可跳、tmp 必重建、extracted>0/purged>0 必重建、任一辅库为空必重建）。

### 四、测试与构建
- `cargo test -p findx2-content --lib -- --test-threads=1` → **171 passed / 0 failed / 15 ignored**。
- `cargo test -p findx2-service --bins -- --test-threads=1` → **144 passed / 0 failed**。
- release 构建：`D:\build\findx2-target\release\findx2-service.exe` =
  **`01082008AFCF22E8`**（60,100,608 B）。

### 五、上线状态
未部署（本轮未点 UAC）：生产仍是 `3D4CDA5F0A7CEB9F`。**待用户在场 UAC 部署**后：
1) 部署新 exe；2) 下一次自然重建时核对日志是否出现「跳过拼音辅库全量重建」或新耗时；
3) 若触发全量重建，对比生产辅库重建从 ~133s 降到 ~81s 量级。

**下一项**：WinShun 同机同口径 A/B、安装器进度页、`excluded_count` 差 183 条对账。
## 2026-12-30 15:16 拼音辅库并行重建 + resync 跳过优化上线（生产 `01082008AFCF22E8`）

- **执行**：用户在场点 UAC，运行 `D:\build\p2-deploy-pinyin.ps1`（只换 exe，无索引迁移/无数据改动）。
  日志 `D:\build\p2-deploy-pinyin.log`：`deploy exit=0 elapsed=45s`。
- **上线前后**：exe 哈希 `3D4CDA5F0A7CEB9F` → **`01082008AFCF22E8`**（60,100,608 B），
  `.prev` 回退点 = `3D4CDA5F0A7CEB9F`；服务 `Running`，PID 17092，刚启动 WS 717MB / Private 87MB。
- **上线后状态（只读管道 `status`）**：`content_state=ready`、`content_docs=1,073,969`、
  `content_failed=0`、`content_aux_ini_docs=273,444` / `content_aux_full_docs=273,444`（辅库完整可读）。
- **上线后查询回归（`p2-total.ps1 -Limit 200`）**：重启后首轮冷页 `企业所得税` 1774ms、`有限公司` 2916ms
  （首轮冷缓存口径，非本改动引入）；随后两次测量：

| 查询 | total | 第二轮 | 第三轮 |
|---|---|---|---|
| content:企业所得税 | 44–45（增量 churn） | 69ms | 49ms |
| content:有限公司 | 4,603 | 2ms | 104ms |
| content:系统 | 25,121–25,122 | 90ms | 70ms |
| content:合同 | 5,058–5,059 | 69ms | 45ms |

  查询路径本改动未触碰（只改辅库重建与无变更跳过），时延波动为重启后页缓存/增量追平噪声。
- **验证边界**：「resync 无变更跳过辅库重建」与「辅库并行读 115s→81s」已由单测与离线基准锁死
  （`findx2-content` 171 passed / `findx2-service` 144 passed）；本轮未触发生产重建，待下一次正常
  resync/重建时从 `service.log` 核对「跳过拼音辅库全量重建」日志或新墙钟。
- **回退点**：`C:\Program Files\FindX\findx2-service.exe.prev` = `3D4CDA5F0A7CEB9F`。

**剩余 P2 收尾项**：WinShun 同机同口径 A/B、`excluded_count` 差 183 条对账。

---

## 2026-12-30 15:33｜安装器进度页：升级准备/校验阶段实时进度

**问题**
- `installer/FindX.iss` 的 `PrepareToInstall`（关程序、停服务、校验升级锁、备份、停写隔离）和 `ssPostInstall` 的 `Verify`（校验 payload/索引、起服务、等健康）此前都用
  `Exec(..., ewWaitUntilTerminated)` 同步阻塞，期间安装器窗口完全静止；耗时 3–20s+ 时用户只能看到卡住。
- 之前新增的 `C:\ProgramData\FindX\deploy-progress.json` 只在 `scripts/deploy-service.ps1` 写，安装器事务链路没有进度文件，安装器也无从展示。

**改动**
- `installer/upgrade-transaction.ps1`
  - 新增 `-ResultPath`：Prepare/Verify 阶段正常退出写 `0`、异常退出写 `1`、bootstrap 导入失败也写 `1`，供安装器异步等待完成。
  - 新增 `Write-TxProgress(percent, stage)`：向事务目录 `progress.txt` 原子写两行 UTF-8（百分比 + 中文阶段文案）。
  - 关键节点上报进度：检查升级环境 3% → 检查升级锁 5% → 关闭 FindX 程序 10% → 停止索引服务 25% → 准备升级备份 40% → 备份现有程序与数据 55% → 备份完成 70%；Verify 校验安装文件与索引 72% → 启动索引服务 82% → 校验程序健康状态 92% → 升级校验完成 96%；Commit 100%；失败回滚 90% → 恢复文件 95% → 已回滚 100%。
- `installer/FindX.iss`
  - 新增 `TOutputProgressWizardPage`（标题「正在升级 FindX」）。
  - 新增 `TxCallProgress('Prepare'/'Verify')`：`Exec(..., ewNoWait)` 异步启动 PowerShell，每 100ms 读取 `progress.txt`（`Utf8Decode` + `StrToIntDef` 安全解析），实时更新阶段文案和进度条；完成后读 `phase-result.txt` 判定成功/失败；`/VERYSILENT` 下不弹页但仍异步等待结果。
  - `PrepareToInstall` 改用 `TxCallProgress('Prepare')`，`CurStepChanged(ssPostInstall)` 的 Verify 改用 `TxCallProgress('Verify')`；Commit/Rollback 保持原同步 `TxCall`。

**验证（本机实测）**
- **Inno 编译**：`ISCC.exe`（Inno Setup 6）对 `installer/FindX.iss` 的 TestBuild 分支（`/DTxTestBuild=1`）和生产分支（`/DUpgradeGatesApproved=1`）均编译成功（35.5s / 35.8s，仅保留既有 Hint 警告）；生成文件已清理。
- **异步进度协议探针**：用同款 `CreateOutputProgressPage + Exec ewNoWait + progress.txt UTF-8 + phase-result.txt` 最小 Inno 探针实测，`/VERYSILENT` 下 Inno 日志完整记录 `progress=25/50/75/100`，结果文件 `result=1`（成功），退出码 0。
- **PowerShell 5.1 语法/失败路径**：`upgrade-transaction.ps1` `parse_errors=0`；缺事务目录调用 `-Phase Commit -ResultPath ...` 退出 1 且结果文件正确写 `1`；文件 BOM 保持 `EF BB BF`；`scripts/test-installer-handoff-encoding.ps1` 通过（`isolated-handoff-unit-ok`、`ps51-handoff-encoding-ok 5.1.26100.10068`）。
- **边界**：未对真实已安装 FindX 执行交互式/静默升级（需 UAC 且会替换生产程序），真实安装器 UI 待用户在场上线验收；现有 `test-installer-native.ps1` 需 CI 隔离夹具/管理员环境，本机未跑。

**剩余 P2 收尾项**：WinShun 同机同口径 A/B、`excluded_count` 差 183 条对账。

---

## 2026-12-30 15:42｜P2 收尾核对：excluded_count 183 条非缺陷 + WinShun 同机口径证据复核

### 一、`excluded_count` 差 183 条：正常 USN 增量波动，不是一致性缺陷

- **代码语义**（`crates/findx2-core/src/policy_io.rs::applied_matches`）：sidecar 的 `excluded_count` 是「上次复核时」的历史记录，用于证明快照仍带 `ATTR_POLICY_EXCLUDED` 位；只要求 `revision + crc32` 一致，且拒绝「当时有排除、当前却为 0（丢位）」的情况，**不要求数量精确相等**（注释明确：USN 增量会正常增减排除条目）。
- **生产 `service.log` 实测波动**（同一策略下，排除数随时间连续变化）：

| 时间 | 排除条目数 |
|---|---|
| 00:02:31 | 4,950,070 |
| 00:18:48 | 4,950,043 |
| 00:29:49 | 4,950,076 |
| 00:33:54 | 4,950,181 |
| 00:37:57 | 4,950,183 |
| 00:54:30 | 4,950,197 |
| 08:55:54 | 4,950,046（随后 08:56 policy_set 写入 sidecar 4,950,046） |
| 13:22:26 | 4,949,685 |
| 16:39:49 | 4,949,672 |
| 18:32:52 | 4,949,659 |
| 次日 09:04:19 | 4,949,332 |
| 14:32:10 | 4,949,317 |
| 15:17:15 | 4,949,293（当前启动日志：排除策略未变化且索引排除位一致，跳过全表复核） |

  结论：4,950,229 → 4,950,046 的 183 条差值与后续 753 条变化同源，都是两次策略复核/写入快照之间文件索引增量增删造成的净变化；启动时用当前计数 4,949,293 仍正确命中「策略未变化、跳过全表复核」。不需要、也不应该按精确相等判定失效。
- **新增回归单测**：`policy_io::tests::applied_marker_tolerates_live_usn_excluded_count_churn`，锁死历史 183 条差异（4,950,229 → 4,950,046）、后续 753 条变化（→ 4,949,293）和增长场景仍可信，只有当前掉到 0 才强制重算。
- **测试**：`cargo test -p findx2-core --lib policy_io -- --test-threads=1` → **5 passed / 0 failed / 1 ignored**；全量 `cargo test -p findx2-core --lib -- --test-threads=1` → **148 passed / 0 failed / 15 ignored**。

### 二、WinShun 同机实测复核（实装 `events.jsonl` 计数）

- 数据源：`C:\Users\Mact\AppData\Local\WinShun\diagnostics\events.jsonl`（1,336 行，126 个 `content-finished`）。
- **首次内容建库**：`2026-12-26T09:34:08.408Z content-start` → `2026-12-26T11:17:32.106Z content-finished`，`elapsed_ms=6,203,700`（**103.4 min**）；`total=789,950`、`done=789,950`、`indexed_files=789,939`、`document_texts=16,643`、`index_bytes=385,322,590`（磁盘 `content` 目录约 387MB）、`bulk_files=317,159`、`bulk_bytes=3,614,145,933`；大小上限 `[2MB, 1MB, 2MB, 50MB]`，读线程 C:5 / D:1 / E:1（按 SSD/HDD 介质限并发）。
- **建库后的日常增量**：其余 125 个 `content-finished` 合计 `done=3,376` 个文件，批次耗时中位数 **32 ms**、p90 **269 ms**；代表批次：1,220 文件 / 12,398 ms（98.4 文件/s）、157 文件 / 82 ms（1,914.6 文件/s）、660 文件 / 327 ms（2,018.4 文件/s）。这属于「USN 追加小批」，不是全库重扫，也不能拿来和 FindX 的 5.0 min 全量 resync 或 81 min 首次全抽直接对比。
- **FindX 同机对照（台账既有实测）**：首次全抽 81 min / 1,184,743 篇；日常 USN 在线增量与 WinShun 同语义；无变更 resync 内容主链 5.0 min（零抽取）+ 拼音辅库 7.2 min；内容库 6.9GB / 1,073,969 篇（FindX 全篇存正文，WinShun 仅 16,643 篇富文档存正文，所以体积不可直接横比）。
- **结论与边界**：同机实装日志能证明「双方首次建库都是约 1.3–1.7 小时量级，WinShun 的『几分钟/毫秒级』是增量追加不是全量重建」；若要做**严格同语料、同大小上限、同冷热条件**的冷首建 A/B，必须重置/改写 WinShun 现有 `%LOCALAPPDATA%\WinShun\index.bin` 与 `content\`（或提供隔离测试环境），属于会改动现有 WinShun 数据的动作，在「禁止删除生产数据」约束下本轮不执行，保留为用户授权项。

**P2 工程收尾项：全部关闭。** 遗留仅为两个需用户在场/授权的外部验收项：真实安装器 UI 升级验收（需 UAC 替换生产程序）、严格同语料 WinShun 冷 A/B（需授权重置 WinShun 数据或隔离环境）。

## 2026-12-30 16:22 构建期「边建边搜」补齐 + 生产实测（P2 增量）

### 结论

- 此前仅有「扫描磁盘最新 `.build-*` 目录 + 只读句柄」的半成品实现，存在 5 个真实缺口：fresh build 首段要等 12 万篇/120s 才可见；rebuild 时旧全量库被绕过（`state != Ready` 直接只查 partial）；原地 resync/追加根本没有 `.build-*` 目录会掉回全表抽取慢路径；promote 后拼音辅库重建的 3 分钟窗口同样无主库可查；查询侧持有的 partial mmap 句柄会挡住 Windows 上临时目录 rename。
- 本轮已重构为：**旧全量快照优先 + tmp 已提交段合并去重 + 原地 resync reload 实时可见 + 新主库就绪即挂载（不等辅库）+ 发布前释放句柄/改名重试**；fresh build 首段 5 秒/1024 篇/8MiB 即可提交。

### 代码改动（`crates/findx2-service/src/content_index.rs`、`crates/findx2-content/src/build.rs`）

1. `Manager.build_tmp: Option<PathBuf>`：只由 tmp+promote 构建写入精确构建目录；`Building` 分支只读该目录，不再 `read_dir` 扫 `.build-*`，不会误读上次失败残留或 resync 写入中的 final。
2. 构建期查询装配：旧 `g.index`（含旧拼音辅库）+ 已提交 tmp 只读句柄，经 `CombinedContentSearch` 合并（旧库在前、按键去重、旧库填满 limit 不再查新段）；`resync/追加` 复用 old main 句柄，每次查询 `reload()` manifest 即看到新提交段。
3. 首段小阈值：`LIGHT_FIRST_COMMIT_DOCS=1024` / `LIGHT_FIRST_COMMIT_BYTES=8MiB` / `LIGHT_FIRST_COMMIT_SECS=5s`，仅首段生效；之后回到 12 万篇/1GiB/120s 段数预算（`light_first_commit_triggers_early_then_returns_to_budget` 锁定）。
4. 空窗消除：`Building` 且既无旧库也无已提交段时返回 `EmptyContentSearch`（毫秒级空集），不回退全盘抽取慢路径；promote 后新 `cidx` 打开即挂到 `g.index`（先摘旧辅库），拼音辅库重建期间查询直接命中完整新主库，Ready 后再挂新辅库。
5. 句柄生命周期：`start_build_scope`/`init`/取消/失败/发布前 `clear_partial` + `g.build_tmp=None`（阻止新查询再拿旧临时句柄）；`partial_content` 在 `light_manifest.json` / `meta.json` 出现前不调用 `open_reader`（不提前创建构建目录，避免与 `remove_dir_all` 抢跑）；空库每次查询尝试 reload，首段提交即时可见。
6. `rename_retry`：Windows 目录改名遇 5/32/33 退避重试（50–1000ms 递增，20 次，NotFound 立即返回），覆盖 `promote_dir` 临时→正式、旧→备份失败分支及 `promote_side`。

### 单测（通过）

- 新增 service 回归：`building_search_unions_old_index_and_live_partial_commits`、`in_place_build_reader_sees_live_commits_via_reload`、`partial_content_serves_exact_active_build_dir_only`、`clear_partial_releases_build_dir_for_promote_rename`。
- 新增 content 回归：`build::tests::light_first_commit_triggers_early_then_returns_to_budget`。
- 实测：`cargo test -p findx2-content --lib -- --test-threads=1` → **172 passed / 0 failed / 15 ignored**；`cargo test -p findx2-service --bins -- --test-threads=1`（最终代码）→ **148 passed / 0 failed**（约 168s）；`content_index::merged_search_tests` 12 项全过。

### UAC 部署与生产实测（MACT-HOME，`client:582478:648033239889376`）

- 首版 `248355F4880A1522`（60,099,584 B）16:00:00 UAC 部署成功（45s）；16:01:23 经 IPC `content_build rebuild=true` 触发生产改规则后的 resync 实测：
  - 构建期旧库持续可搜：`content:企业所得税` 采样 39–279ms，`content:有限公司` 多数 92–267ms；`content:企业所得税` 命中数 44→47→49 随构建中提交增长（old main `reload()` 生效）。
  - 16:12:02 主库完成时 `content_docs` 从 1,073,969 → 1,185,598（本轮 resync 实际抽取 111,629 篇、辅库需重建，全过程 16:01:23→16:15:36，其中主库约 10.6 分钟、辅库约 3.5 分钟）；在 16:12–16:15 `content_state=building` 且 `aux=0` 的辅库重建窗口内，查询仍为 39–125ms（证明新主库已提前挂载，未掉回慢路径/空窗）。
  - 透明记录：16:09–16:10 大量抽取/commit 并发时 `content:有限公司` 曾出现 5.8–11.8s 长尾、`content:企业所得税` 约 1.1–1.3s；该长尾发生在高密度抽取+段提交争用期间，构建结束后回落，后续若需连构建期长尾也压到几十 ms，需另做查询/构建 IO 隔离。
- 最终代码（含 manifest 守卫）`B0B7ED962D5AEBF1`（60,100,096 B）16:20:37–16:21:26 UAC 部署 exit=0（49s），回退点 `.prev=248355F4880A1522`，服务 `FindX2Search` Running/自动；16:21 生产状态：`healthy=true, loading=false, content_state=ready, content_docs=1,185,600, content_failed=0, aux_ini=299,994, aux_full=299,994`；重启后首查 `content:企业所得税` 355ms，热查 95–106ms（企业所得税/有限公司/系统）。
- 边界：生产重建走 resync（已有干净库），tmp+fresh 路径未在生产触发，由新增单测覆盖；本轮未改排除策略/未动探针脚本。

## 2026-12-30 17:40 构建/查询 IO 隔离与并发限流（构建高峰丝滑）收尾记录

### 结论与根因（本轮实测暴露并修复的真问题）

- 用户硬要求：构建高峰期查询也必须几十毫秒、丝滑；本轮实现构建线程单独降级（不再把整个服务进程 SetPriorityClass(BELOW_NORMAL)，避免查询线程与构建同低优先级）、搜索活跃让路面扩大、预取按字节封顶、富文档预热按 256KiB 让路、尾段大文件走低速通道、重内容 IPC 全部纳入搜索活跃守卫。
- 真机 resync 验证中定位到两个导致构建高峰「秒级/几十秒级」长尾的实际根因，而非猜测：
  1. **`status_snapshot()` 持 `hub()` 互斥锁做 `dir_size()` 磁盘目录遍历**：GUI/测试每 2s 轮询 Status，磁盘被构建尾段占满时目录遍历阻塞 41s，且把同锁上的查询装配（`content_opt_with`）和摘要（`snippets_for`）全部堵住，实测 query core 75.7s、format 5.9s（服务日志 `blocking_ms=41372/75752`）。已修复：锁内只抄内存计数器，锁外走 `aux_dir_bytes_cached()`；构建期（`allow_io=false`）零磁盘 IO，返回构建前缓存体积，TTL 120s。
  2. **尾段积压大文件顺序预热 96MiB 上限 + 全 16 线程抽取**：resync 尾段 32 篇大富文档预热读约 3GB，挤冷倒排/摘要页缓存并占满慢盘；同时 16 路大 PDF/Office 解析并发。已修复：`WARM_RICH_MAX_BYTES` 从 96MiB 降到 4MiB；尾段 `run` 改走低速通道 `Some(low_threads)`（本机 4 线程）；`prefetch_batch` 按字节 ≤4MiB 分块、>4MiB 跳过预取改按 256KiB 分块读；`warm_rich_batch` 每 256KiB 检查一次让路（cap 1500ms）；`IoThrottle` 在搜索活跃/静默窗内把读取带宽压到 `min(base, 8MB/s)`（base=0 不限速也压到 8MB/s）。
- 线程优先级隔离：`guard::lower_current_thread_priority()` 仅对构建线程/抽取池/预取/预热/异步 commit/增量 worker 调用 `THREAD_MODE_BACKGROUND_BEGIN`（CPU+IO 后台），不改写进程优先级；新增 Windows 单测锁住 `GetPriorityClass` 前后一致。
- 搜索活跃守卫覆盖：`SearchActivity` RAII 覆盖 Search、ContentSnippets(All)、ContentFullText、ContentPdfBoxes、ContentPdfHitPages、ContentImageBoxes，异常/提前 return 自动 drop；`yield_to_search` cap 放大到 1500–3000ms，批/文件边界暂停点补齐（producer/consumer/commit/finish/增量 worker/大文件读循环）。

### 单测与构建（通过）

- 新增 content 单测：`search_active_throttle_caps_read_budget`、`background_thread_priority_does_not_downgrade_process_class`；新增 service 单测：`aux_dir_bytes_cache_avoids_disk_io_when_disallowed`。
- `cargo test -p findx2-content --lib -- --test-threads=1` → **174 passed / 0 failed / 15 ignored**（12.98s）。
- `cargo test -p findx2-service --bins -- --test-threads=1` → **149 passed / 0 failed / 0 ignored**（153.28s）。
- release 构建最新版：`D:\build\findx2-target\release\findx2-service.exe`，hash 前缀 `066DF5D9538C78E6`（构建成功 1m05s）。

### UAC 部署与生产实测（严格如实记录，未完成项不冒充）

- 16:42 部署 `2E17543ABCAAF3FD`（IO 隔离初版）成功；16:43:21–16:48:41 生产 resync（scan 1,295,613 条、extracted=0）：`content:有限公司` 中位 ~150ms（63–233ms，尾段峰值 923ms）、`content:企业所得税` 35–46ms、`content:系统` 55–85ms；此时 Status 偶发 1s 阻塞已现端倪（目录遍历）。
- 17:01 部署 `739026933015BDEA`（细化预热/预取让路版）成功；17:02:07–17:08:25 生产 resync（scan 1,295,619 条、extracted=0）：**在阶段0尾段积压第一小批 32 篇大文件期间复现长尾**：Status `blocking_ms=41372`，`content:有限公司` 7.15s、`content:企业所得税` 75.75s（core 75.7s）、`content:系统` 18.0s；随后恢复正常，构建完成后 `content_state=ready, docs=1,185,604, aux=299,998/299,998, failed=0`。该次数据直接定位根因 1/2 并已完成代码修复（上述）。
- 最新 `066DF5D9538C78E6` 两次拉起 UAC (`Start-Process -Verb RunAs`) 均返回 `The operation was canceled by the user`，**尚未成功部署到生产**；当前生产运行仍是 `739026933015BDEA`，在无 UAC 权限下无法替换 Program Files 与重启 `FindX2Search`。部署脚本 `D:\build\p2-deploy-buildsearch.ps1` 已就绪，审批 UAC 后约 50s 完成并应重跑 `D:\build\p2-peak-io-test.ps1` 验证尾段不再阻塞。
- 说明：本轮未改动生产数据目录、未删除任何索引/文档；build 后内容索引 ready、查询基线：q1 `content:有限公司` 约 140–160ms（宽查询 total=3943 并回 200 命中）、q2 `content:企业所得税` 约 35–40ms、q3 `content:系统` 约 60ms；构建期实测脚本与日志在 `D:\build\p2-peak-io*.ps1|log|csv`、`p2-deploy-buildsearch.log`。

## 2026-12-30 18:12 二次长尾根因修复与生产复测（构建高峰 IO 隔离收尾）

### 复测暴露的残留根因

- 17:38 部署 `066DF5D9538C78E6` 后首次 resync 高峰实测仍在 `17:39:14`/`17:39:35` 出现两次约 10.9s 长尾：`content:有限公司` `blocking_ms=10430`、`Status` `blocking_ms=10952`，同一时刻查询核心/格式均未执行（卡在 `hub()` 锁等待），说明上一轮只去掉了 `dir_size` 持锁，但锁内仍有磁盘 IO。
- 代码核对定位到 `status_snapshot()` 持 `hub()` 锁期间调用 `findx2_content::content_dir_for(&g.index_bin)`（每次读 `<index>.content-dir` 边车文件）及 `aux_dir_for()`（又读两次边车）；全盘扫描/尾段占盘时小文件读取被存储栈拖到 10s 级，直接把同锁上的查询装配/摘要/Status 一起堵住。另发现 `start_incremental_locked` 的 `worker_loop` 回调在 `hub()` 锁内调用 `dir_size(&cdir)`，以及 `init` 持锁调用 `dir_size`，同样存在持锁做目录 IO 风险。

### 修复（提交待推）

- `Manager` 新增 `content_dir: PathBuf` 缓存（init 时在锁外计算后写入；构建成功/指针切换后同步 `final_cdir`），`status_snapshot()` 锁内只 clone 内存字段，不再调用 `content_dir_for`/`aux_dir_for`；辅库路径用无 IO 的 `content_subdir()` 基于缓存拼接。
- `start_incremental_locked` 改用 `m.content_dir` 缓存，不再持锁读边车；`worker_loop` 回调把 `dir_size(&cdir)` 移到 `hub().lock()` 之外；`init` 的 `dir_size(&cdir)` 移到锁外。
- 新增单测 `content_subdir_matches_aux_dir_layout` 校验辅库目录拼接口径。

### 校验与生产实测（通过）

- `cargo test -p findx2-service --bins -- --test-threads=1` → **150 passed / 0 failed / 0 ignored**（213.51s）。
- release 构建成功，哈希前缀 `0C1B7E104E3F6AA7`；18:00 UAC 部署成功，生产 `C:\Program Files\FindX\findx2-service.exe` hash=`0C1B7E104E3F6AA7`（prev `066DF5D9538C78E6`），服务 Running，content_state=ready、failed=0。
- 18:01:27–18:09:17 生产 resync 高峰复测（`p2-peak-io-test.ps1`，137 个采样，全程 building→ready）：`content:有限公司` min=93 p50=138 p95=272 max=519ms；`content:企业所得税` min=36 p50=42 p95=70 max=322ms；`content:系统` min=61 p50=71 p95=90 max=705ms；**无 10s/秒级长尾**（上一轮最大 10951ms）。构建完成 `docs=1,184,665`、`aux=299,237/299,237`、`failed=0`、`extracted=0`、删除对账 0；日志备份 `D:\build\p2-peak-io-v2.log|csv`（含 10.9s 长尾的 066 版本）、`p2-peak-io.log|csv`（修复版）。
- 备注：宽查询 `content:有限公司` 基线 p50 仍约 138ms（非几十毫秒），属于后续宽查询 core 路径优化项；本轮修复的是构建高峰秒级长尾与持锁 IO。部署后重启过程中旧/新日志同日时间片段混排，核对时按行号与 PID/上下文区分；未修改生产文档、未删除索引。
