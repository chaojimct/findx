# 内容索引（全文 / 压缩包）踩坑记录

## 抽取 worker 必须套 Job Object 沙箱

- 现象：PDF / IFilter 解析库崩溃或吃满内存会把 `findx2-service` 一起带走，甚至拉起子进程失控。
- 约定（2.7.17 起）：`crates/findx2-content/src/sandbox.rs` 把 worker 放进 Job Object：内存上限 + 禁子进程，超限直接杀 worker 由主服务重启；沙箱失败时按「未抽取」降级，不得影响文件索引与搜索主链路。

## 「保存即搜」依赖 1 秒批 + 每批立即 commit

- 约定（2.7.17 起）：内容增量 worker 用 `recv_timeout(1s)` 攒批（原 5 s），每批处理完立刻提交 FTS，不能等 idle 才 flush；忙时仍按 5000 条封顶。改批次参数要同步看 `content_index` 的扫尾/提交测试。

## 交互搜索与后台内容索引会抢锁抢 CPU：SearchGuard 让路

- 现象：搜索进行中遇到内容索引提交/全量构建分片，搜索尾延迟被拉高。
- 约定（2.7.21 起）：
  - `findx2-content/src/guard.rs` 提供进程级探针：`set_priority_probe`、`priority_search_active`、`yield_to_search(cap_ms)`（10 ms 步进，`cap_ms` 封顶）。
  - `findx2-service/src/content_index.rs` 维护 `SEARCH_IN_FLIGHT` + `SEARCH_QUIET_AFTER_MS`，`init()` 注入 `search_priority_active`；`ipc_dispatch.rs` 的 `Search` 分支进出 `note_search_begin / note_search_end`。
  - 让路点：内容 worker 循环顶（100 ms）、批内每 8 个 job（60 ms）、全量分片边界（200 ms）、`findx2-content/src/build.rs` 抽取生产批边界（150 ms）。
  - 单测：`guard::tests::probe_gates_yield`（探针 true 时确实休眠、false 时零等待）。改动这些常量要重跑该测试并观察搜索延迟基线。

## 内容拼音辅库不要阻塞主库就绪

- 现状：`content_index.rs` 在主库就绪前同步跑 `build_aux_from_index`，小索引无感、大索引会推迟首可搜时间（P3 待办：后台化）。别把这段说成已经异步。

## P2 迁移回退：旧 Tantivy 备份与同级拼音辅库

- `promote_dir` 遇到旧 Tantivy 内容索引会保留到 `<content>.tantivy-backup`（不再成功后删除），旧拼音辅库在内容目录同级（`<content>.pinyin-*`），必须一并挪到 `<backup>.pinyin-*`，否则随后 `build_aux_from_index(rebuild=true)` 会清掉旧辅库。
- `promote_side` 指针切换兜底不改旧目录；回退只需删除 `<index>.content-dir` 指针。
- `findx2 content-index-rollback` 需要先停服务（释放 mmap/句柄）；回退后当前轻量库仍在 `<content>.light-rollback-*`，确认无误后再手动清理。

## 低速大文件通道必须按线程数切小批，不能整批 1024 篇塞进 rayon

- 现象（2026-12-27 SYSTEM 真实全量构建）：阶段0 富文档积压 3,734 个大文件走低速通道时，`run` 仍按 `cfg.batch=1024` 一次性把整批大 PDF 送进 `par_iter`，等整批 barrier 收齐才回调 `progress`；取消 `content_cancel` 迟迟不生效，进程 WorkingSet 涨到 ~1.45GB、PageFileUsage ~5.7GB，只能强停服务中止；同批期间搜索请求出现 113 秒阻塞。
- 约定：`extract_threads_override = Some(n)` 的低速/大文件通道用 `run_chunk_size` 把批大小限制为 `n`（上限 16），普通通道保持 `cfg.batch`；`par_iter` 每项启动前检查取消标志，取消后不再启动新文件（已在解析的单个大文件仍等该线程返回）。改这段必须跑 `findx2-content --lib`、`--test cancel`、`--test full_pipeline`。

## RawVolume 卷句柄读取必须 4K 对齐并按簇取整

- 现象（2026-12-27 首次 SYSTEM 实测日志反推）：MFT `$DATA` 缓存覆盖了 C/D 候选的 99.8%，但首段 10 万条里 raw 命中仅 15,490 / 78,961（20.95%），且 15,490 恰好等于缓存中驻留文件所占比例（C 19.9% / D 20.7%）。原因是 `read_raw_runs` 把非驻留文件直接读进普通 `Vec<u8>`（1 字节对齐）且按精确文件字节数读取，卷句柄 `ReadFile` 要求缓冲区和读取长度/偏移按扇区对齐，非驻留文件几乎全部失败退回 `OpenFileById` 慢路径；驻留文件不碰卷句柄所以命中。
- 约定：`read_raw_runs`/`read_raw` 统一用 `AlignedBuf::zeroed(clusters * bpc, max(bpc, 4096))`，偏移按 LCN×bpc，读取长度按整簇（不超过 16MB/次）向上取整，读完整 run 后再截取前 `size` 字节。不要用普通 `Vec<u8>` 直接接卷句柄 `ReadFile`。SYSTEM 验收时先看 `content-timing.log` 的 `MFT raw 命中 / 回退` 是否从 20% 提升至支持形态的 80%+。

## 基准环境残留旧 `pdf-worker.exe` 会静默让所有富文档解析失败

- 现象（2026-12-27）：`content_bench_plan.exe` 放在 `target/release/examples/` 时，`worker_exe()` 会先命中同目录里 2026-12-16 的旧 `pdf-worker.exe`，结果 office worker 对所有 docx/xlsx 都返回 `office worker 解析失败`，被误判为池改造回归。生产布局（exe 同目录一个 `pdf-worker.exe`）不会遇到。
- 约定：跑真实富文档基准前先确认基准目录（含 `examples/`）没有陈旧 `pdf-worker.exe`，或每次重建后把它删掉/替换为同 commit 的 release worker。

## pdf-worker 返回 FAIL_MARK 时不要再用纯 Rust `pdf-extract` 兜底

- 现象（2026-12-27 SYSTEM 实测）：阶段0 积压 3,705 个 >1MiB 大文件收尾时，单批 1024 个文件耗时 11.5 分钟（`content_extract` 完成后仅 +684 成功/+136 失败/+204 跳过）；服务日志出现 `pdf-extract` 的 `Size entry of trailer dictionary` WARN，CPU 长时间被纯 Rust PDF 解析占用。根因是 `PdfPool` 把 worker 返回的 `Ok(None)`（FAIL_MARK：扫描版无文本层/畸形 PDF）和 worker 崩溃/超时/池降级都折叠成同一种 `Err`，`extract_pdf` 对两者都回退到慢速纯 Rust `pdf-extract`；大扫描版 PDF 重复解析会拖死整个分片。
- 约定：`PdfPool::extract_opt` 保留 `Result<Option<String>>`，`Ok(None)` 直接返回无文本层错误（走 NeedsOcr），不得再触发纯 Rust 回退；只有 worker 基础设施错误且文件 ≤ 8MiB 才允许 `extract_pdf_fallback`。改这段需跑 `findx2-content --lib`（含 `pdf_fallback_only_for_small_files`）。
- 附带事实：阶段0 前两片扫描 PDF 被记为失败（8,591/124,073）是扫描型 PDF 仅含 `/Image` 无 `/Font` 的正常结果，不要误判成 worker 回归；但 `ContentBuilder::run` 仍按 `cfg.batch`（1024）整批 barrier 后才回传进度，阶段尾大文件收尾可能长时间无日志、取消只能在批边界生效，诊断时需结合服务日志与 CPU 判断，而不是直接判死锁。
- 约定（2026-12-27 后续）：阶段尾 `large_backlog` 在服务层按 `large_tail_chunk_size(extract_threads)`（16 线程→32 条）切小批，每批前后落 `content.resume-tail.json` 边车；只保存分片 `start` 不会保存内存积压队列，续建必须复用该边车，否则阶段尾崩溃会漏掉整批大文件。`PlanItem` 已派生 serde。

## 全量构建期间 C 盘满会触发检查点 5s 全量快照热循环

- 现象（2026-12-27 SYSTEM 全量构建）：C 盘可用空间降到 ~2.1GB 后，服务日志从 14:05 起刷出约 5,588 条 `write generation file: 磁盘空间不足 (os error 112)`；失败批次被 `restore_persistence_batch` 补上 `FullResync`，各卷监听线程的心跳每 5s 看到 `ForceFold` 又触发全量快照，持续写 C 盘、放大系统卡顿。同时构建本身读 16 线程+21 个常驻 pdf-worker，搜索请求出现 75–97s 阻塞。
- 约定：检查点 IO 失败必须走指数退避（`CheckpointRetryState`：5s→300s 封顶，成功清零），不能固定 5s 重试全量快照；下次全量构建前确认 C 盘（index.bin 所在盘）有足够余量（快照可能需要数 GB 临时空间），并优先把构建与搜索锁/worker 资源隔离验证。

## 构建 failed 计数混入已删除索引残留路径

- 现象（2026-12-27 全量构建 300k–400k / 400k–500k 分片 failed 分别 +64,582 / +29,100）：`content_bench_plan --slice-probe` 显示 300k–400k 段 100,000 条里 37,601 条在 `C:\named_entities.rs\` 下，而该目录已从磁盘删除；索引残留条目在抽取时返回 NotFound，旧代码把它计入 `failed`，让失败数虚高且掩盖真实 PDF/Office 失败。规划阶段的 `entry_display_path` 失败/不匹配卷也没有样本。
- 约定：`Error::is_path_missing()` 识别 IO NotFound（2/3）及 worker 的 missing 文本，归入 `skipped` 并单独累计 `BuildStats.missing`（断点也持久化，日志显示「含缺失路径」）；规划失败样本并入 `failed_samples`。不要把缺失路径算成抽取失败；诊断分片用 `--slice-probe`，不要在探针里逐条 `Path::exists()`（冷 HDD 十万条极慢）。

## 富文档不要在 worker 前做采样指纹预读

- 现象（2026-12-27 全量构建）：富文档（PDF/Office/图片）在进入 `pdf-worker` 前先调用 `fingerprint_path_sampled()` 做预去重；≤768KB 的小 Office 文档因此被整文件读一遍，随后 worker 再次读同一文件，阶段0 的 120,051 个富文档在机械盘上白白多一轮随机读与寻道。
- 约定：预去重只对已经单次读入内存的纯文本计算 `fingerprint_bytes`；富文档抽取成功后再用正文 `fingerprint_bytes(text.as_bytes())` 作为 96-bit 指纹（与 `index.rs` 缺省回退一致），仍会在 `DocMeta.fingerprint` 与压缩文本段内去重。`dedup_hits` 只反映纯文本预去重，富文档重复样本会重复抽取但共享压缩文本。

## 构建收尾必须回收富文档 worker，池 reset 要带 generation

- 现象（2026-12-27 全量构建取消后）：全局 `PdfPool`/`OfficePool`/`IfilterPool` 持有空闲 worker 直到进程退出，一次构建留下 21 个常驻 `pdf-worker.exe`。
- 约定：构建线程用 Drop guard 调用 `content::recycle_extract_workers()`；所有池 reset 时必须递增 generation，checkout 跨越 reset 的 worker 归还时按 generation 丢弃并扣减 `spawned`，不能塞回池或漏计数（否则增量线程借用期间会误杀/多拉 worker）。`reset_global()` 用 `GLOBAL.get()`，池未初始化不触发初始化。

## 全量构建启动前要检查 index.bin 所在卷余量

- 现象（2026-12-27）：内容索引写 D:，但 `index.bin` 的 v6 代际快照写在 C:（一代约 1.6GB，失败重试走 full_snapshot）；C: 仅余 2.1GB 时允许构建，触发约 5,588 条 ENOSPC、快照 5s 热重试和 75–97s 搜索阻塞。
- 约定：`start_build_scope()` 进入 Building 前检查索引卷 ≥3GiB、内容目标卷 ≥2GiB，不足直接报错并保持增量运行；不要只在构建循环里检查最终内容目录所在卷。

## PDF worker 不要先 `std::fs::read` 整个文件再交给 pdfium

- 现象（2026-12-27 实测）：`pdf_worker::load_doc` 用 `std::fs::read` + `load_pdf_from_byte_vec` 规避中文路径，但每次抽取和预览都把 3–50MB PDF 整文件读入并驻留；10 个 28–38MB 真实 PDF 首次读取 4.435s，其中 7 个无文本层扫描/图册仅逐页查文本也要 0.2–0.44s/个。
- 约定：`pdfium.load_pdf_from_file(path, None)` 是先由 Rust `File::open`（Unicode 路径 OK）再走 `FPDF_LoadCustomDocument` 回调按需读块，不是直传路径的 `FPDF_LoadDocument`，中文文件名/长路径不受影响；无文本层大 PDF 不再读图片流（实测降到 0.014–0.019s/个），有文本层输出逐字节一致（SHA-256 一致）。新增 `pdf_pool` 中文路径与无文本层 `Ok(None)` 回归单测；不要把「扫描件变快」误当成加载失败——可用 `--boxes` 的 `pagelens` 核对页数。
## 构建期间全量快照持锁 + parking_lot writer 排队会卡死搜索

- 现象：构建期间 `service.log` 出现 Search `blocking_ms=59602/97181/94097`，系统卡顿；同一窗口有 `Checkpoint requires full repair/snapshot` / `Checkpoint full snapshot`。
- 根因：`AdmissionStore::read()` 用 `parking_lot::RwLock::read()`；parking_lot writer 在 `lock_exclusive_slow` 先置 `WRITER_BIT` 再等旧读者退出。`persist_index_locked` 的 `NeedFull` 分支 `let store = engine.index_store(); v6_save_full_at(...)` 持 IndexStore 读锁做 1.6 GiB 压缩写盘，期间任一 USN watcher `write()` 置 `WRITER_BIT` 后，后续搜索 `read()` 全部排队到快照结束。
- 约定：只读搜索/快照用 `read_recursive()` / `try_read_recursive()`（允许新读者越过等待中的 writer，数据互斥不变）；全量快照取锁前必须检查索引卷余量 ≥3 GiB（`MIN_FULL_SNAPSHOT_FREE_BYTES`），不足交给检查点退避，不要在 ENOSPC 盘上反复启动 1.6 GiB 快照。
- 注意：`findx2-core` 的磁盘满注入测试会污染并行写盘测试，跑 core lib 用 `-- --test-threads=1`。

## 大 PDF 不要直接按需读（读放大 3.5×/5 万次零碎读），也不要单块预读缓存

- 现象（2026-12-27 全量构建实测）：`pdfium.load_pdf_from_file` 在 `pdfium-render 0.9.6` 里是 `load_pdf_from_reader(File)`，每次 `FPDF_FILEACCESS` 回调直接 `seek+read`。阶段0尾段前 32 个条目是 300–500MB 扫描版 PDF，一个 377MB PDF 冷盘被读出 **1,299MB / 54,522 次读**（约 3.5× 读放大、平均 24KB/次），单篇冷盘 29.146s、热盘 0.139s；8 并发 worker 在机械盘上超过 60s 超时，每 32 条尾段小批 17–138s（前 4 批 128 条耗 248s），而 13:40 旧版整文件读尾段 3,705 条约 10 分钟。
- 曾试错：给 `load_pdf_from_reader` 套单块对齐预读缓存（8MiB）——pdfium 在对象表与页数据间反复跳转，单块缓存不断换入换出，8 个 worker 一度把 `ReadTransferCount` 推高到 **34GB / 17,241 次读**（热缓存也耗 6s+/篇），比直接按需读更糟，已放弃。
- 约定（最终方案）：`pdf_worker::load_doc` 以 `WHOLE_READ_PDF_MIN_BYTES = 64MiB` 为界混合：**≥64MB 大 PDF 先 `std::fs::read` 整文件一次顺序读入再 `load_pdf_from_byte_vec`**（机械盘顺序读 180–200MB/s，988MB 冷门扫描 PDF 实测 7.549s 返回 NONE）；**<64MB 小/中 PDF 继续 `load_pdf_from_file` 按需读**（扫描件不白读图片流；中文路径/长路径仍走 Rust `File::open` 的 custom document 回调）。10 个 3–35MB 真实 PDF 输出哈希/NONE 与旧版一致，`findx2-content --lib` 133 passed。不要单块大预读、也不要对 ≤50MB 扫描件无脑整读。
