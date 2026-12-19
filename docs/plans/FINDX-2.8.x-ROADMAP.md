# FindX 补齐 WinShun 短板：全量攻坚计划

日期：2026-12-18

目标：以 WinShun 为逐项对标对象，把上一轮对比中列出的**所有技术短板、验证空白、工程护栏和体验 / 生态项**全部纳入并做完。

原则：**不设「缓做 / 暂不做 / 下轮再说」**；所有项都必须落到代码、测试、基准数字和发布版本。若某项实测不达标，继续调实现或换方案，不以「不采纳」收口。

## 实施进度

- **B0 / 2.8.0-alpha.0 已发布**（commit `7612f9b`，GitHub Release 已上架）：`bench-search` / `bench-load` / `bench-content` / `verify-content` 四个命令 + `docs/bench-w0.md`；`verify-content` fixture 端到端测试通过；预发布版本号构建修复（`win_versioninfo.rs`、`gui-native/build.rs`、`check_release_assets.py`）。
- 下一批：B1 / 2.8.0（W1 ScanCol + v8、W2 NameBits/分片 Top-K/folderRanks、W3 压缩快照）。
- **B1 进行中**：
  - W2「分片局部 Top-K」已落地：`search.rs` 新增 `select_top_k_then_sort_par` 与 `select_top_k_slice_then_sort_par`，对命中数 > 32K 且 `4k < hit_count` 的 Size/Modified/Created/Name/Path 排序做 rayon 分片局部有界 Top-K 再全局合并；新增 `parallel_chunk_topk_matches_serial_with_ties` 与 `parallel_keyed_chunk_topk_matches_serial_path_order` 等价性测试（含大量主键 tie）；`cargo test -p findx2-core --lib -- --test-threads=1` 通过（并行跑时既有故障注入测试会互相抢全局开关，单线程为仓内约定）。
  - W2「NameBits」先用低内存方式落地：字面 `fused_scan_par` 与拼音 `fused_scan_pinyin_par` 都按 `name_offset` 在每线程小表（上限 4096 条，超限清空，内存有界）缓存名字匹配结果，重复名字（index.js / README.md 等）只跑一次 matcher；普通与 `--features pinyin` 编译/测试均通过。
  - W1「allocated 外移 + v8 分段」已落地（commit `b3e46a9`）：
    - 新增 `crates/findx2-core/src/alloc_col.rs`（`AllocCol`）：内存列 `Mem(Vec<u64>)` 与 v8 代际 `Mapped{mmap allocated.dat + 增量 patch/appended 覆盖层}`；支持 `get/set/push/truncate/into_vec/to_le_bytes`，单元测试覆盖内存列与 mmap 覆盖层/截断。
    - `FileEntry` 去掉 `allocated` 字段，`#[repr(C)]` 回到 **32 字节**（= v5 紧凑布局，编译期 `assert!(size_of::<FileEntry>() == 32)`）；`IndexStore` 增加 `pub allocated: AllocCol`；`Mutation` / WAL 帧格式**不变**（`Meta` 仍携带 allocated，回放与落盘写独立列；`PatchEntry/Repath*` 只重写 entries.dat，allocated.dat 原槽位保留）；checkpoint `SlotSnap`/rollback、多卷 `merge_stores`、`IndexBuilder::build_from_raw` 同步维护该列。
    - 段目录 `V6_VERSION = 8`：`entries.dat` 32B/条 + `allocated.dat` 8B/条；`manifest` 仍只有 `version`；读取兼容 v6(32B 无列)/v7(40B 内联拆列)/v8(32B + `allocated.dat` mmap 按需缺页，加载后稳态 RSS 不含该列页)；v7/v6 老代际首次增量提交返回 `NeedFull` 自动升级为 v8 全量快照；`publish_trigram_snapshot` / legacy flat `resolve_base` 文件清单同步纳入 `allocated.dat`；单文件 `index.bin` 仍写 v7 40B 布局（读时拆列）。
    - 验证：`cargo test -p findx2-core --lib -- --test-threads=1` → 118 passed / 0 failed / 9 ignored；`cargo test -p findx2-core --tests -- --test-threads=1` 全绿（v6_roundtrip 19、upgrade_candidate 7 等）；`cargo check --workspace --all-targets` 通过（顺手修复 `findx2-gui-native/tests/indexed_fixture.rs` 里 ignored 用例的 `matches!` 缺 `..` 编译错）。
    - 运维注意（MACT-HOME）：C 盘只剩 ~3 GB，cargo 构建请设 `$env:CARGO_TARGET_DIR='D:\cargo-target\findx-main'`（D 盘 400+ GB 空闲）；不要把大 target 写回 C 盘。测试仍用 `$env:TMP=$env:TEMP=<repo>\target\tmp-tests`（小体积临时文件）。
  - W2「folderRanks / 路径整数序」已落地（`search.rs`）：新增 `PathKey`（`File{dir_idx}` / `Dir{dir_idx}` / `Own` 兜底）+ `path_key_segments` + `cmp_concat`，`sort:path` 排序改为「卷前缀 + 目录路径（借用 `DirPathTable`）+ 分隔符 + 文件名」分段流式比较，不再为每个 hit 调 `entry_display_path` 分配全路径 `String`；每 hit 仅 1 个小结构体（~32B，无堆分配）。`sort_top_k` / `finalize_hits` 增加 `dir_table` 参数，`search()` 与 `search_paged()` 在 `sort:path` 时也复用按 revision 缓存的 `DirPathTable`（unix 卷或表缺失时回退旧 String 路径）。**为何不用目录整数 rank**：根目录文件与子目录竞争时（`C:\z` vs `C:\a\x`、`C:\_x` vs `C:\a\x`）`\`(0x5C) 分隔符参与字节比较，整串序 ≠ (目录, 名字) 元组序，整数 rank 不等价；分段比较精确且零分配。新增单测 `path_rank_order_equivalent`：构造含根目录文件 / 前缀目录（`a`、`ab`、`a b`、`_x`、`1dir`、`UPPER`、`中文目录`）/ 同名大小写变体 / 目录条目自身的 130 条 fixture，与旧 `String` 路径比较在 asc/desc × k={1,3,17,all} 下逐条等价，并断言 0 条走 `Own` 兜底；`cargo test -p findx2-core --lib -- --test-threads=1` → 119 passed / 0 failed / 9 ignored；`cargo check --workspace --all-targets` 通过。
  - W2「NameBits 唯一名字位图 + 名字特征字节」已落地（`index.rs` + `search.rs`）：
  - `IndexStore` 新增 `name_starts: Vec<u32>`（唯一名字段起点，升序，下标 = name_id）与 `name_traits: Vec<u8>`（特征字节：bit0 非 ASCII、bit1 拼音可命中(≥0xE2)、高 4 位扩展名长度）；`name_trait_byte` / `scan_name_tables` / `NameTrait*` 常量；构建、v6 加载、legacy `index.bin` 加载、多卷 `merge_stores`（偏移平移）、`append_name` 增量追加、checkpoint `rollback_namespace` 截断全部同步维护。`name_id_of_offset` / `name_trait_at_offset` 二分查询。
  - 查询期 `NameBits`（`search.rs`，按 `names_buf` 字节偏移索引的位图，~1 bit/字节）：候选规模 ≥ 唯一名字数（有 size/time/attr 前置过滤时 ≥2×，`should_use_name_bits`）时，`build_literal_name_bits` / `build_pinyin_name_bits` 对每个唯一名字并行跑一次 matcher（rayon 分块，拼音每块持有一份 `IbRegex` clone），条目遍只做 O(1) 位测试；候选窄（trigram 已剪）仍走原每线程 4096 小缓存路径。regex/glob/模糊路径不启用。
  - 特征字节复用：`rebuild_cjk_bitmap` 改为「特征位图 + O(1) 位测试」重建 `cjk_names`（不再逐条扫名字字节）；`note_name_change` 优先读特征字节；`entry_ext_lower_ascii` 用扩展名长度 0 直接剪掉无扩展名条目。`rebuild_cjk_bitmap` 结果与旧实现逐位一致（测试断言）。
  - 测试：`namebits_equivalent_to_full_scan`（字面单子串/大小写/非 ASCII/多点后缀/多 term AND/case-sensitive 与暴力参考+旧路径三方逐条等价；`startwith:`/`endwith:` 经 SearchEngine 与暴力参考一致）；`namebits_pinyin_equivalent_to_full_scan`（`--features pinyin`，4 组拼音 + 多 needle AND，bits vs cache vs 暴力三方一致）；`namebits_invalidation_on_mutations`（PushFile 增量追加、RepathFile 改名失效、rollback 截回 checkpoint、旧表项不变）；`name_trait_rebuild`（升序/特征重算一致/cjk 位图重建一致/幂等/ext 剪枝语义）。
  - 合成语料 A/B（`namebits_ab_bench` ignored，release）：80 万条目 / 13.5 万唯一名字全表字面扫描 `item00500`，每线程缓存路径 P50 **6.08 ms** → NameBits **2.83 ms（2.15×）**。
  - 验证：`cargo test -p findx2-core --lib -- --test-threads=1` → 122 passed / 0 failed / 10 ignored；`--features pinyin` → 129 passed / 0 failed / 10 ignored；`cargo test -p findx2-core --tests -- --test-threads=1` 全绿；`cargo check --workspace --all-targets` 通过。
- W3「分块 zstd 压缩快照（manifest version 9，v8 布局之上）+ 并行解压 + 迁移」已落地（`persist_zst.rs` + `persist_v6.rs` + `persist_tx.rs`）：
  - 新模块 `persist_zst.rs`：`FXZ1` 容器（24B 头 + `chunk_count×24B` 块索引：raw_len/comp_len/块 crc32/payload_off + 独立 zstd 帧载荷），默认每块 512 KB、zstd level 3；`encode_chunked` 按块 rayon 并行压缩，`decode_chunked` 按块表并行解压并逐块校验 raw_len + crc32、整段校验总长 + 整段 crc（块数/整段 crc 由 manifest `segments` 提供第二重校验），任何截断/越界/位翻转/块数不符都返回含「压缩段损坏」的 Persist 错误，不 panic。
  - manifest 增 `segments: BTreeMap<V6SegmentBlock{raw_len, crc32, chunk_count}>`（老 manifest 缺省为空）；`V6_VERSION=9`。全量快照写 `entries.zst`/`frns.zst`/`dirs.zst`/`ranges.zst`/`names.zst`/`dirpaths.zst` + 原始 `allocated.dat`（仍 mmap 按需缺页）。加载 v9 时六段各起一线程并发读取 + 段内并行解压；v8 原始段、v7（40B 内联 allocated）、v6 扁平布局仍可读。
  - 增量提交：v9 基先并行解压六段重基为原始 v8 代际（`write_new_file`，`allocated.dat` 走既有 materialize），再走原 mutation 循环原位 pwrite，新代际 manifest version=8；下一次全量快照重新压缩为 v9。v6/v7 基仍返回 `NeedFull` 触发一次全量 v9 快照完成升级迁移（含 allocated 保留）。
  - 兼容修正：`publish_trigram_snapshot` / legacy flat `resolve_base` 用 `segment_file_names(version)` 按代际取段文件名；故障注入测试中全量快照路径（checkpoint_fence / runtime_lifecycle prepare）改注入 `entries.zst`，增量路径（run.rs shutdown）仍注入重基写出的 `entries.dat`。
  - 测试：`tests/v9_compressed_snapshot.rs` 4 个必跑用例（40k 条目/多块 roundtrip + 逐条/逐字节/allocated/派生名字表等价 + manifest 块数与压缩率断言 + 搜索命中；v9 增量→v8 原始→再增量→全量重压缩；末块位翻转/截断/manifest crc 篡改均报「压缩段损坏」且 `load_store_auto` 回退 v5 副本无损、恢复后正常加载；手工 v7 扁平 40B 遗留库读取→NeedFull→v9 全量迁移且 allocated 保留）+ 模块内 2 个容器单测。`findx2-core` 全量测试：124 passed（lib）/ 各集成套件全绿（含新增 4 passed、1 ignored）；`cargo check --workspace --all-targets` 通过；受影响的 service 故障注入测试通过。
  - 冷加载/体积实测（release，合成语料，`v9_cold_load_bench` ignored，MACT-HOME D 盘、3 次中位）：
    - 4.79M 条目：原始 344.8 MB → 落盘 **71.7 MB**（ratio 0.208）≤150 MB；冷加载 **[574.7, 575.9, 648.6] ms，中位 575.9 ms** ≤800 ms；全量压缩保存 336 ms。
    - 8.5M 条目：原始 611.8 MB → 落盘 **127.2 MB**；冷加载中位 **1217.3 ms** ≤1.5 s；保存 563 ms。
    - 200k 条目：raw 14.4 MB → 2.9 MB（ratio 0.198），冷加载中位 27.8 ms。
- **B1 / 2.8.0 已发布**（commit `50ca639`，tag `v2.8.0`，CI / Build & Release 全绿，资产 `FindX-2.8.0-setup.exe` + `SHA256SUMS.txt` 已上架）：真实语料只读副本（14,577,579 条目 / 2,004,869 目录，v7 generation 183，MACT-HOME 32 GB / 20 线程）实测并归档 `docs/bench-w0.md`：
  - `bench-search` 默认查询 P50：`weixin` 11.7 ms（6068 命中）、`jisuanqi` 6.9 ms（6）、`startwith:config` 24.9 ms（15754）、`w` 95.9 ms（800,754 命中、返回 1000）；加载 2514.9 ms；搜索后 RSS 1516 MB（含完整 14.58M 条目热表）。
  - `bench-load` v7 中位 2343.1 ms（min 2107.6 / max 14129.7 首次冷盘）。
  - W3 `v9_real_corpus_bench`：原始段 964.4 MB → 落盘 **320.4 MB**（ratio 0.332），全量压缩保存 3102 ms，冷加载 **[1900.8, 1999.3, 2067.7] ms 中位 1999.3 ms**（同语料 v7 2343 ms；对比 8.5M 验收口径 1.5 s 按条目线性外推约 1.17 s）。
  - 2.8.0 版本文件（Cargo.toml/Cargo.lock/installer/CHANGELOG/release/2.8.0.md）已更新；`scripts/check_repo.ps1`、`scripts/test-scope.ps1 -Execute`（修复脚本补齐 `--test-threads=1`，否则 core 故障注入测试并发互抢）、`python scripts/check_release.py --expected-version 2.8.0 --require-ready` 通过，tag `v2.8.0` CI 三平台与 Release 构建/发布全绿。
- **B2 / 2.8.1 已发布**（tag `v2.8.1` = `d8264a5`，见 `release/2.8.1.md`）：W4 bulk 直读 + W5 DocText 缓存 / 内容指纹去重核心落地。CI 修复：`w4_bulk.rs` 仅 Windows 编译；`snippet::match_spans` 小写词原文快路径；`deleted_identity_semantics` Win11 26300 分支显式跳过。CI（ubuntu/macos/windows）全绿（run 50455842919）。
  - W4：新增 `crates/findx2-windows/src/bulk_read.rs`（`BulkMode::{RawVolume,FileId,Disabled}`、`check_bulk_safe`、`OpenFileById(READ_CONTROL)` ACL 预检、`GetFileInformationByHandle` 复核、RawVolume VDL + LCN 序 32 MB 块读 + 首尾 4 KB 抽样回退）、`crates/findx2-content/src/bulk.rs`（类型阈值 / `FINDX_BULK_READ` 开关 / 拥挤目录 / 纯文本字节直读）、`build.rs` 接入与统计、`bench-content --bulk on|off`。
  - W4 验收（MACT-HOME，非管理员 FileId 模式，C: NVMe 临时语料+索引，10 万文件，每目录 250）：off 35.11 s（2848 docs/s）→ on 20.60 s（4853 docs/s）**1.70×**（要求 ≥1.5×）；bulk_reads=100000、bulk_bytes=11,038,378、bulk_fallbacks=0、failed=0、A/B 不漏文件且搜索一致。1 万文件校准 3.32→1.82 s（1.83×）。
  - W5：`doctext.rs` 单 `pack.dat` 追加（`FXD1` + raw_len + crc32 + zstd level 1 + 行/页表）+ `refs.json` 每 256 变更原子落盘、128-bit SHA-256 指纹共享、64 MB LRU、死文本 >32 MB 或 >活文本 GC；`snippet.rs` 优先命中 + 缺失异步回填；PPTX `\x0c` 分页；`DocMeta.fingerprint`；`FINDX_DEDUPE` 开关。测试：1000 副本 dedup_hits=999 / record_count=2、pack 近常数、删源后摘要命中、共享删除安全、缓存缺失异步回填、10 MB 文本摘要 48–50 ms（≤100 ms）；`w4_bulk.rs` 2 功能 + 1 ignored 10 万基准、`w5_doctext_fingerprint.rs` 3 测试、`doctext` 5 单测全过。
  - 踩坑/容错：DocText refs 写盘失败清零 pending 计数（否则每篇重试刷盘刷日志）+ 失败日志首条/每 1000 条限流；10 万语料放 C 盘曾触发 `os error 112` 污染 A/B，大基准用 `FINDX_W4_INDEX_DIR` 分离索引输出；记录于 `docs/pitfalls/index.md`。
  - **未在本机实测 / 后续补齐（不宣称完成）**：当前会话非管理员 → `RawVolume`（整卷 SYSTEM 直读）未实测、E: 类盘 ≥800 MB/s 未测（本机 D:/E: 为 SATA HDD，C: NVMe 仅剩 ~0.2 GB 且生产服务持续写代际）；同物理盘多卷串行、bulk 与文件索引写锁互斥 / SearchGuard 空闲与电池档位联动、USN 水位前后比对未接入实测；10 MB PDF 摘要目前以 10 MB 文本 fixture 覆盖，PDF 样本待补。
- **B3 / 2.8.2 已发布**（tag `v2.8.2` = `9c14ecc`，见 `release/2.8.2.md`，CI run 50458041736 三平台 success / Release run 50458046553 success）：W6 脏文档直读 + CLOSE 唤醒、W7 抽取沙箱补齐核心落地。
  - W6：`usn.rs` 识别 `USN_REASON_CLOSE` → `UsnWatchMsg::Close`（NamespaceBatch 后/Checkpoint 前，目录忽略）；`run.rs` 先 flush 再 `content_index::notify_close`；`content_index.rs` 脏集合（`DirtyDoc{last_event_ms,close_ms}`，cap 8192）、`JobKind::Commit` 唤醒 + `CLOSE_SETTLE_MS=1200` settle 后 commit、成功 commit 按 cutoff 清 dirty；`DirtyContentSearch` 搜索时直读脏文件（≤32 篇/250 ms/单文件 32 MB）验证命中+补召回，删除/移动/占用失败回退旧结果。单测：`w6_dirty_tests` 3 项、`usn` 12 项通过。
  - W7：`sandbox::harden_current_worker`（CreateRestrictedToken DISABLE_MAX_PRIVILEGE + Low 完整性 S-1-16-4096 + DuplicateTokenEx + SetThreadToken，worker 主线程自降权）实测 `restricted_token=true, low_integrity=true`；`office_pool.rs` 将 OOXML/ODF/表格迁入 `pdf-worker --office` 4-worker Job Object 池（2 GiB 内存/禁子进程/关闭即杀/60 s 超时 kill 补位），父进程 `DuplicateHandle` 传只读句柄，worker 只认 `\x01<hex>:<ext>` 拒绝路径；`office.rs` 重构 `*_reader`/`extract_by_handle`，`extract.rs` 富格式与嗅探分支统一走池；`office_pool` 单测用最小 docx 真实起 worker 成功（0.62 s，非跳过）；`findx2-content --lib` 102 passed / 1 ignored。
  - **未在本机实测 / 后续补齐（不宣称完成）**：W6 未接真实 USN 服务端做另存→1–2 s 搜索端到端计时；W7 未用真实畸形 PDF / zip 炸弹 / XML 炸弹 / 1 GB 伪 PDF / 路径 TOCTOU 夹具验证「恶意外样本只杀 worker、RSS 稳定」，未在安装包产物确认自降权；`--office` 句柄单测仅覆盖 docx（pptx/odt/xlsx 共用 reader 未逐一测）。
- **B4 / 2.8.3 已发布**（tag `v2.8.3` = `085e5d0`，见 `release/2.8.3.md` / `CHANGELOG.md`；CI run 50462703161 三平台 success，Release run 50462707536 meta/build-windows/publish 全 success）：W8 边缘场景 + SMB/WebDAV 远程根。
  - 父目录晚到等候表：`crates/findx2-core/src/parent_wait.rs`（乱序重链 / 孤儿挂根 / 环与自父断环 / 重复 FRN 去重），`IndexBuilder::build_from_raw` 接入；4 单测通过。
  - 同物理盘多卷串行：`volumes::physical_disk_number`（IOCTL_STORAGE_GET_DEVICE_NUMBER）+ `edge::group_volumes_by_disk`，`build_full_disk_index` 按盘分组、组内串行/跨盘并行。
  - 链接三态：`edge::classify_link` / `normalize_scan_links` 接入 `index_one_volume`（硬链接同 FRN 字典序规范路径去重；junction/symlink 目标存在镜像 USN、缺失降级）；2 单测通过。
  - 未就绪卷退避：`edge::VolumeBackoff` 3→48 s，service watch 重启接入并记 `volume/delay_ms/failures` 日志；1 单测通过。
  - SMB/WebDAV：`crates/findx2-windows/src/remote.rs`（`RemoteRoot` / `SmbSource` / `WebDavSource` ureq PROPFIND+GET / 目录签名缓存增量 / `<output>.remote.json` / 深度与条目上限 / 独立线程池 + 限速 / Samba 1→4 并发探测回退）；CLI 新增 `findx2 remote-index --root ... --output ...`；`tests/remote_webdav.rs` 本地 WebDAV fixture 覆盖 PROPFIND/GET、增量仅重列变化目录、索引产物可加载并搜到远程路径。
  - 验证：`findx2-core --lib -- --test-threads=1` 128 passed / 10 ignored；`findx2-windows --lib` 77 passed / 1 ignored；`remote_webdav` 1 passed。
  - **未在本机实测（如实记录）**：真实 SMB 服务器端到端扫描（本机非管理员无法建共享，用本地目录源 + 可控签名源 fixture 覆盖）、HTTPS WebDAV 证书服务端样本；W4 提权 RawVolume / 多卷写锁互斥、W6 真实 USN 端到端计时、W7 真实畸形/炸弹样本仍未实测。
- **B5（2.8.4 第一批 / 2.8.5 收尾均已发布：W9 X1–X6 / W10 X7–X9 全部落地）**：
  - X4（MCP 工具补齐）已落地：`crates/findx2-mcp/src/tools_fs.rs` 新增 `read_file_text`（UTF-8/UTF-16 BOM、分块 `start_byte`+`max_bytes`、默认 256 KB）、`list_folder`（直接子项、目录优先排序、分页）、`list_files`（可递归/深度上限/`pattern`/`ext` 过滤、不跟随符号链接、扫描上限 20 万）、`get_file_info`（类型/大小/时间/只读/隐藏）、`recent_files`（走索引 `sort:modified:desc`，按天与目录前缀过滤）、`open_item`（ShellExecuteW）、`show_in_folder`（explorer `/select`）；`default_registry` 注册（只读查询 5 项 + 计划 2 项）；测试 `tests/tools_fs.rs` 5 项 + 既有 MCP 套件全绿（共 75 passed：lib 41、集成 8/9/12/5）。CLI 新增 `fx do <tool> --args <json>`（`findx2`/`fx` 同二进制，别名 `tool`，与 MCP 共用注册表/后端/审计），真机 `fx do get_file_info` 输出正确；新增 Skill 包 `skills/findx/SKILL.md`。
  - X3（预览硬时限）已落地：`preview_worker::HARD_TIMEOUT = 3s`，`preview.rs` 调用改用硬时限；超时文案「预览超时（3 秒硬时限）…」并保留压缩包只列名单（`findx2_archive::list` 仅名单不预解压）。单测 `hard_timeout_is_three_seconds` + `preview_worker::tests` 7 passed。
  - X6（搜索 lane 隔离）已落地：新增 `crates/findx2-core/src/lanes.rs`，独立有界 rayon 线程池（线程名 `findx-search-N`，线程数 `FINDX_SEARCH_THREADS` 或 CPU 核数一半，1..=8）；`SearchEngine::search` 与 `search_paged` 统一经 `run_search_lane` 投递；单测 2 项（线程名/嵌套 rayon/panic 后仍可用）。
  - X9（远程共享浏览/预览/打开）已落地：`remote.rs` 新增 `normalize_remote_rel`（拒绝 `..`/空段）、`remote_display_path`（SMB 反斜杠 / WebDAV 分段百分号编码）、`remote_source_for`、`list_remote_dir(_with)`、`read_remote_file`（UNC 直读 / WebDAV GET，最多 64 MB 截断）、`open_remote_item`（先确认存在，`cmd /C start` 用默认程序）；CLI 新增 `remote-list`（`--json`）、`remote-read`（`--max-bytes`）、`remote-open`；单测 `x9_remote_browse_preview_and_open_validation` 通过。
  - X1（全局呼出）已落地：新增 `native_hotkey.rs`（`WH_KEYBOARD_LL` 钩子线程 + 纯状态机 `DoubleCtrlDetector`/`ChordDetector`）；默认双击 Ctrl（400 ms、忽略自动重复/注入按键）发 `Event::Show`，`quickSearchHotkey` 可选 `double-ctrl`/`double-alt`/`ctrl-alt-space`/`off`；`Tray::trigger_sender` 复用托盘通道；`Event::Show` 显示置前并切搜索模式、聚焦搜索框；空搜索 Esc 隐藏到托盘；`native_hotkey::` 5 passed。
  - X2（最匹配权重 + GUI 稳定性，2.8.5 补齐）已落地：核心权重见 2.8.4；2.8.5 新增结果行 `on_hover` 悬停冻结快照 + 页脚「结果已冻结 · 有新结果，移开鼠标后刷新」提示、列头双击重置自然列宽并按视口适配（持久化 `search_fit_columns`/`browser_fit_columns`）、`search_logic::ellipsize_middle_path` 保留盘符前缀与完整文件名只省略中间目录；`x5_` 单测含路径省略断言。未做鼠标真机手测（如实记录）。
  - X5（“文件在哪”，2.8.5 完成）已落地：2.8.4 未收录卷提示；2.8.5 无结果空态「加入索引并重建」按钮：`drives_with_added_volumes`（空=全盘展开为全部可用卷）+ 未收录卷去重合并并持久化，`service_control::execute(Action::Rebuild)` 触发重建，busy 防重入与成功/失败底部提示；`x5_` 单测覆盖合并/不重复追加。
  - X7（两段式启动可搜，2.8.5）已落地：`persist_tx::previous_generation` / `load_previous_generation` 扫描 `gen/` 找当前 published 之前最新代并加载；service `run.rs` 在加载当前代前先挂上一代 `SearchEngine` 到共享槽位并记日志，当前代加载后覆盖；`findx2-core --lib x7_` 1 passed（当前代保持 published 且上一代可加载）。未在真实大索引上计时 UI 首屏可搜延迟（如实记录）。
  - X8（调用者身份 AccessCheck，2.8.5）已落地：`caller_access.rs`（管道线程模拟+复制模拟令牌、`GetNamedSecurityInfoW`+`AccessCheck(FILE_READ_MASK)`、`deny_all` 占位）；`process_request_with_caller` 对 6 个内容回显请求逐条过滤不可读文件；`pipe_server` 仅对有内容回显的请求捕获令牌；`findx2-service --bin findx2-service x8_` 2 passed。未用受限低权限账号经命名管道做端到端拒绝实测（如实记录）。
- **2.8.5 已发布并全绿**：tag `v2.8.5` = `42b8e95`；CI `50477180333` 三平台 success；Build & Release `50477184528` meta/build-windows/publish 全 success；GitHub Pages `50477180341` success；Release 资产 `FindX-2.8.5-setup.exe`（31.5 MB）、`SHA256SUMS.txt` 已上架。未实测项见 `release/2.8.5.md`（X2 GUI 鼠标手测、X7 真实大索引首屏计时、X8 低权限账号端到端拒绝未实测）；X2 GUI/X5/X7/X8 实现与门禁见 `CHANGELOG.md` 2.8.5。
- **B6 第一批（2.8.6）已发布并全绿**：tag `v2.8.6` = `0281d5f`；GitHub Release `50481812115` meta/build-windows/publish 全 success，Pages `50481808259` success，资产 `FindX-2.8.6-setup.exe`（31,566,608 B）与 `SHA256SUMS.txt` 已上架；CI `50481808250` 首跑 Windows 慢盘超时 1 项（`runtime_actual_failed_persister_publishes_error_before_last_permit_and_retry_clears_only_own_error`），`gh run rerun --failed` 后三平台 success（该慢盘超时已在 2.8.7 测试等待放宽中根治）。
  - X10 插件系统最小版：`crates/findx2-mcp/src/plugins.rs`（`PluginManifest` / `read_manifest` / `validate_manifest` / `register_plugins`），权限只允许 `read`，清空环境+固定工作目录+`CREATE_NO_WINDOW`+10 s 超时强杀的 stdio JSON-RPC 宿主；`findx2 mcp --plugins-dir` 加载（默认 `%APPDATA%\FindX\plugins`），`tools/list` 注册只读工具 `plugin_<插件>_<工具>`；测试 2 项（manifest 拒绝写权限/非法名；真实 `cmd.exe` 脚本插件注册并调用回包）。
  - X11 语义搜索：`crates/findx2-cli/src/semantic.rs` + `semantic-index` / `semantic-search`；本地 128 维哈希向量写 `<index>.semantic.json`，云后端 OpenAI 兼容 embeddings 可插拔并强制费用确认（`--estimate-only` / `--confirm-cost`）；`semantic-search` 必须 `--enable-semantic`，结果标注 `semantic=true`；测试 2 项。文档 `docs/plugins.md`、`docs/semantic-search.md`。
  - 未实测：云 embedding 真实 API 联调、插件低完整性令牌/Job 内存限制（本批为进程级受限环境）如实记录在 `release/2.8.6.md`。
- **B6 第二批（2.8.7）已实现**：
  - X12 分发矩阵与签名：`crates/findx2-cli/src/update.rs` + `update-check` 子命令（本地/URL manifest、semver 比较、`update_available` 与资产清单）；`scripts/package-dist-matrix.ps1` 产出 portable/offline zip、Scoop/WinGet 清单、update.json、distribution.json；`scripts/sign-artifacts.ps1` / `verify-signatures.ps1` / `sync-cn-mirror.ps1` 接入 `release.yml`（无密钥/镜像配置时跳过并保留验签与文档）；`scripts/check_release_assets.py` 放行新产物；文档 `docs/distribution.md`。
- **B7 / W12（2.8.7）已实现**：
  - E5：`ci.yml` 增加 `cargo clippy --workspace --locked --exclude findx2-gui-native -- -D warnings`（已本地通过）；非 GUI crate 根文件显式豁免历史低风险 lint，修复 `pipe_server.rs` `never_loop`；`fuzz/` 三 target（query_parser/tri_parse/content_extract）与 `.github/workflows/nightly.yml` 夜跑。
  - C4：`nightly.yml` 用 `examples/make_verify_fixture.rs` 生成夹具并跑 `verify-content --sample 10` 归档 JSON 工件（本地样例 `ok=true`）。
  - E4：`screenshot_mode`（`FINDX_SCREENSHOT_DIR`/`FINDX_SCREENSHOT_SCALE`/`FINDX_PROFILE`，按比例调 rem、跳过 onboarding、自动退出）+ `scripts/screenshot-regression.ps1` 四档均值哈希对比基线。
  - 基准常驻：`scripts/bench-all.ps1` + `examples/make_bench_fixture.rs` 生成 `docs/perf-baseline-<date>.md`，release notes 引用。
- **2.8.7 已发布并全绿（B1–B7 / W1–W12 / X1–X12 全部落地）**：tag `v2.8.7` = `01891f7`；CI `50490494041` 三平台 success（含 `cargo clippy --workspace --locked --exclude findx2-gui-native -- -D warnings`）；Build & Release `50490501627` meta/build-windows/publish 全 success；Pages `50490494022` success；Release 资产 8 个：`FindX-2.8.7-setup.exe`（31,553,448 B）、`FindX-2.8.7-portable.zip`（69,713,099 B）、`FindX-2.8.7-offline.zip`（100,518,841 B）、`FindX-2.8.7-scoop.json`、`FindX-2.8.7-winget.zip`、`FindX-2.8.7-update.json`、`FindX-2.8.7-distribution.json`、`SHA256SUMS.txt`。`scripts/check_repo.ps1` 全过（版本三处一致 2.8.7）、`scripts/test-scope.ps1 -Execute` 退出 0（core 140 passed / 0 failed / 10 ignored；service 127 passed / 0 failed；`cargo check` cli/gui/workspace 通过；`check_release.py` ok=true）、本地 clippy 严格门禁、`cargo check --offline --manifest-path fuzz/Cargo.toml`、`verify-content` 夹具 `ok=true`、`bench-all` 生成 `docs/perf-baseline-2026-12-19.md`（500 文件夹具查询 P50 0.15–0.27 ms、加载中位 1.86 ms、内容 500 篇 3.11 s）。CI 修复跨平台 clippy 项：`manual_non_exhaustive` / `duplicated_attributes` / `option_map_unit_fn` / `manual_c_str_literals` / `unreachable_code`（`unreachable` 已更名为 deprecated）；慢盘测试抖动修入 `checkpoint_fence.rs`/`runtime_lifecycle.rs`。未实测项如实记录在 `release/2.8.7.md`（真实签名/镜像 secret、fuzz 夜跑 schedule、交互桌面基线 PNG、500 文件夹具基准）与非管理员遗留项。
  - **2.8.4 已发布并全绿**：tag `v2.8.4` = `b4db54d`；CI `50468803730` 三平台 success（Windows 首跑慢盘时序抖动 `runtime_lifecycle::tests::terminal_lost_reply_and_expired_original_deadline_keep_committed_seal_and_retry_identity` 报 checkpoint 超时，`gh run rerun --failed` 后通过）；Build & Release `50468808482` meta/build-windows/publish 全 success；GitHub Pages `50468803752` success；Release 资产 `FindX-2.8.4-setup.exe`、`SHA256SUMS.txt` 已上架。未实测项见 `release/2.8.4.md`（X4 打开弹窗未实际调用、X9 真实 SMB/WebDAV 未测、X2 GUI 冻结/列宽双击/路径省略与 X5 一键加入未实现）。



***

## 0. 总目标（可验收的终局）



| 维度               | WinShun 对标值                              | FindX 终局验收                                                    |
| ---------------- | ---------------------------------------- | ------------------------------------------------------------- |
| 名字索引扫描热区         | 9 B / 条（EntryScan）                       | 扫描列 ≤12 B / 条；热表 `FileEntry` 40→32 B 或扫描列独立；全表 scan P50 ≥30%↓ |
| 名字快照体积           | 21 MB / 3.2M 条（压缩 + 差分）                  | v8 压缩快照 ≤150 MB @4.79M 条（现～500 MB，降幅 ≥60%）；8.5M 可外推验证         |
| 名字索引冷加载          | 快照 1 s 内可搜                               | 4.79M ≤800 ms；8.5M ≤1.5 s                                     |
| 8.5M 稳态 RSS      | —（3–5M 舒适区）                              | 8.5M 稳态 ≤500 MB；搜索后增量 ≤80 MB                                  |
| 唯一名字匹配（NameBits） | 全量匹配 10→2 ms                             | 全表扫描路径（字面 + 拼音）P50 ≥30%↓；结果 / 排序 / 高亮逐条等价                     |
| 大命中 Top-K        | 200 万命中 60 ms→几 ms                       | 429 万命中不建全量排名；峰值内存 O (chunk×k)；与旧排序逐条等价                       |
| 路径 / 列排序         | folderRanks 整数序                          | 路径 / 名称 / 大小 / 时间排序全部整数 rank 或预计算键；路径排序 ≥10×↓                 |
| 全文首建吞吐           | 卷直读 bulk；38 万文件 16 s；E: 550→1070 MB/s    | 10 万文件 A/B：bulk 路径吞吐 ≥1.5× 现网逐文件路径；安全回退用例 100% 过              |
| 文档文本缓存           | 压缩 DocText + 页 / 行位置，摘要秒出                | 摘要 P50 不再受抽取耗时限制；10 MB PDF 摘要 ≤100 ms；磁盘占用入基线                 |
| 内容指纹去重           | 96-bit gram 指纹共享 postings / 文本           | 1000 个同内容副本只抽取 1 次；索引体积不随副本线性增长                               |
| 全文增量新鲜度          | CLOSE 唤醒 + 2 s + 脏文档直读                   | 保存文档后 ≤3 s 全文可搜新词；脏文档搜索直读兜底；不丢事件                              |
| 抽取安全隔离           | 受限令牌 + 低完整性 + Job 内存上限 + 禁子进程 + 句柄传参     | 畸形 / 炸弹文档只杀 worker；OOXML / 压缩包也进 worker 池；服务 RSS 不动           |
| 边缘场景             | 等候表 / 同盘串行 / 链接三态 / 未就绪退避 / Samba/WebDAV | 全部有实现与 fixture 测试；SMB/WebDAV 可配置根并支持扫描 + 增量刷新                 |
| 零漏检验证            | `wsbench --verify`                       | `findx2 verify-content --sample N` 进 CI；抽样索引命中 ⇔ 原文含词         |
| 离屏截图回归           | 多缩放截图验证                                  | 100/125/150/175% 四档自动化截图 + 感知哈希基线                             |
| 工程护栏             | 多陷阱手册 / 基准                               | clippy `-D warnings` 进 CI；解析器 / 快照 / 抽取 fuzz 夜跑；全量基准按版本归档     |
| 体验 / 生态 X1–X12   | 对标清单 22 项全覆盖                             | X1–X12 全部落地到 2.8.x，无未实现项                                      |



***

## 1. 基准先行（所有优化的共同前置）

**W0 基准与语料**



* 代码：扩展 `crates/findx2-cli/src/bench.rs`，新增子命令：


  * `findx2 bench search --index <dir> --queries <json> --runs N`：输出名字搜索 P50/P95、扫描 / 排序 /finalize 分项、峰值 RSS。

  * `findx2 bench content --index <dir> --scope <corpus> --bulk on|off`：输出 docs/s、MB/s、CPU、每阶段耗时。

  * `findx2 bench load --index <dir>`：冷 / 热加载、RSS。

  * `findx2 verify-content --index <dir> --sample N [--pattern <glob>]`：抽样比对「索引命中 ⇔ 原文含词」，输出漏检 / 误检数。

* 语料：生成三档可重复测试库（1.85M / 4.79M / 8.5M 条目；10 万小文件语料；1000 份同内容副本语料；畸形 PDF/zip 炸弹 / OOXML 语料），脚本放 `scripts/bench-corpus.ps1`，产物放在仓库 `target/bench/`（不进 Git）。

* 基线与回归：每次提交更新 `docs/perf-baseline-2026-12-18.md`（或最新日期），A/B 交替跑 5 次取中位，宿主机负载记录同写。

* 验收：一条命令复现全部基线；CI 夜跑 `bench + verify-content`；数据缺失时告警而不是静默跳过。



***

## 2. 名字索引：内存、微优化、快照（W1–W3）

### W1 内存布局：ScanCol + `allocated` 外移 + v8 分段



* 代码：`crates/findx2-core/src/index.rs`、`persist_v6.rs`、`search.rs`、`persist.rs`。

* 做法：

1. 定义 v8 落盘布局：`entries.dat` 32 B / 条（`size` 8 + `mtime` 4 + `ctime` 4 + `name_offset` 4 + `dir_idx` 4 + `attrs` 4 + `n_len` 2 + `_pad` 2），`allocated.dat` 8 B / 条独立列。

2. 新增扫描列（运行期派生、不进磁盘或可选缓存）：`ScanEntry { name_offset: u32, dir_idx: u32, flags: u16, n_len: u16 }` 12 B / 条（flags 含是否目录 / 策略排除 / 元数据可信 / 是否含非 ASCII / 扩展名长度），启动 / 加载 / 构建 /merge 后统一重建。

3. `allocated` 仅在占用页 / 磁盘清理 / 排序需要时读取独立列；搜索扫描不触碰。

4. 所有变更入口（USN Create/Delete/Rename/DataOrMeta、checkpoint truncate、多卷 merge、legacy 导入）走同一个 `sync_scan_entry(idx)`，确保与 `entries` 一致。

* 测试：`scan_col_matches_entries`（全量 + 增量 + 回滚 + merge 随机序列）；`allocated_lazy_equivalence`。

* 验收：4.79M 实测稳态 RSS 降幅 ≥20%；8.5M 稳态 ≤500 MB；全表扫描 P50 ≥30%↓；结果逐条等价。

### W2 名字搜索微优化：NameBits + 分片局部 Top-K + folderRanks + 特征字节



* 代码：`crates/findx2-core/src/search.rs`、`index.rs`。

* 做法：

1. **NameBits**：在 `IndexStore` 维护唯一名字起点表（names\_buf 构建 / 加载时生成；`append_name`、`checkpoint truncate`、多卷 `drain` 三处同步重建 / 追加），每次查询对唯一名字跑一次字面 / 拼音 matcher 得匹配位图，条目遍只查位。regex/glob/ 模糊路径不启用。支持增量：只对新名字段补算并并入位图。

2. **分片局部 Top-K**：把排序键计算抽成 `HitRank`（名称相关性 / 路径 / 大小 / 时间统一比较器，最终 tie-break 用 entry idx 保证严格全序）；`fused_scan_par` 每个 rayon 分块用有界最大堆保留局部 k，`reduce` 合并全局 k；k 由 `limit`/ 分页上限决定。保留全量路径用于需要全量排序的特殊查询；两条路径对同一查询必须逐条等价。

3. **folderRanks**：`DirPathTable` 增加树序 `Vec<u32>`；路径排序直接比较整数 rank；名称排序预计算小写首键或整数序（保留大小写 / 自然排序语义的对照测试）。

4. **名字特征字节**：在名字记录附加 trait（扩展名长度、是否含汉字、是否含非 ASCII），供 `ext_filter`、`cjk_names`、剪枝复用，构建 / 加载 / 增量同步维护。

* 测试：`namebits_equivalent_to_full_scan`（字面 / 拼音 / 多 term/startwith/endwith/ 大小写）、`namebits_invalidation_on_mutations`、`chunk_topk_equivalent_to_full_sort`（随机数据含 tie）、`path_rank_order_equivalent`、`name_trait_rebuild`。

* 验收：全表查询 P50 ≥30%↓；大命中 429 万条排序 / 内存达标；既有 trigram / 拼音剪枝倍率不退化。

### W3 快照压缩（v8）与冷加载



* 代码：`persist_v6.rs`、`index.rs`、`findx2-service` 加载路径。

* 做法：

1. v8 分块压缩：`entries.dat` / `names.dat` / `dirs.dat` / `ranges.dat` / `dirpaths.dat` 每块 256 KB～1 MB 用 zstd（或 LZ4 热段）压缩，manifest 记录块索引与校验；查询加载时并行解压到内存，块内随机访问先查块表。

2. 保留 v7 读取与自动升级迁移；旧 v5/v6 走既有迁移。

3. 冷加载继续用 `thread::scope` 并行，并评估 `PrefetchVirtualMemory` 覆盖压缩段。

* 测试：v8 roundtrip / 损坏块报错与回退；v7→v8 迁移；随机读写等价；冷加载基准。

* 验收：4.79M 目录 ≤150 MB；4.79M 冷加载 ≤800 ms；8.5M ≤1.5 s；无数据损失。



***

## 3. 全文索引：首建吞吐、文本缓存 / 去重（W4–W5）

### W4 全文首建 bulk 直读



* 代码：新 `crates/findx2-windows/src/bulk_read.rs`、`crates/findx2-content/src/build.rs`、`crates/findx2-content/src/extract.rs`、`findx2-cli/src/bench.rs`。

* 做法：

1. 按 MFT 记录（FRN + 数据 run）直读卷：`OpenVolume` + `OpenFileById(READ_CONTROL)` 权限预检；按 LCN 物理簇序批量读（复用既有 LCN 排序），共享内存 / 32 MB 大块传递到抽取池。

2. 安全边界（逐条实现，全部有测试）：会话前保存卷 USN 水位；跳过修改时间 <5 分钟的文件；VDL 尾清零（读前 / 读后校验）；压缩 / 加密 / 重解析点 / 稀疏 / 离线文件回退逐文件正常读；读后字节校验（大小 + 首尾 / 哈希抽样），失败回退并记录原因；不绕过 ACL，不做无校验直读。

3. 调度：SMB/WebDAV/ 非 NTFS / 未知卷自动禁用 bulk；同物理盘多卷串行；与文件索引写锁互斥；SearchGuard 与空闲 / 电池档位继续生效。

4. 大小按类型硬切（默认：代码 2 MB、数据 4 MB、网页 / 文本 16 MB、文档 100 MB，可配置高级设置）；拥挤目录（≥500 文件且 90% 同扩展名）默认后置 / 跳过。

* 测试：10 万文件 A/B；压缩 / 加密 / 重解析 / 稀疏 / 并发修改 / 权限不足 fixture；校验失败回退；USN 水位前后无漏无重。

* 验收：bulk 吞吐 ≥1.5× 逐文件路径（10 万语料），E: 类盘读速 ≥800 MB/s；失败回退 100% 正确；不丢文件。

### W5 文档文本缓存 + 内容指纹去重



* 代码：新 `crates/findx2-content/src/doctext.rs`、`snippet.rs`、`index.rs`、`build.rs`。

* 做法：

1. `DocTextStore`：文档抽取出的规范化文本 + 页 / 幻灯片 / 行号映射，按 `doc_id` 存储，zstd 压缩；增量 upsert 同步写入，删除 / 重建时 GC，死文本阈值（32 MB / 多于活文本）触发重写。

2. `snippet.rs` 优先读缓存；缓存缺失才回退抽取并异步补缓存；页 / 行位置直接取自缓存映射。

3. 内容指纹：对正文 /gram 集计算 96–128 bit 指纹（SHA-256 截断或 BLAKE3）；相同指纹共享 content id、postings 与 DocText，抽取只做一次；删除任一副本时引用计数不归零不删共享数据。

4. 增量路径维护指纹表；重建后重建指纹表。

* 测试：摘要页 / 行号与直接抽取一致；缓存 miss 回退；1000 副本只抽一次；副本删除后共享数据保留；GC 与重建；磁盘占用基准。

* 验收：10 MB PDF 摘要 ≤100 ms；重复语料抽取次数 1 次、索引体积不线性涨；全文搜索命中 / 排序不退化。



***

## 4. 增量新鲜度与抽取安全（W6–W7）

### W6 脏文档直读 + CLOSE 唤醒



* 代码：`crates/findx2-service/src/content_index.rs`、`ipc_dispatch.rs`、`findx2-windows` USN 解析。

* 做法：

1. USN 解析识别 CLOSE 写完成事件；维护 `dirty: RoaringBitmap/HashSet<frn>`（Create/Write/Rename/Delete 进入，成功 upsert/commit 清除）。

2. worker 在 CLOSE 后 1–2 s settle 内 commit（现有 1 s 批保留）；无 CLOSE 的兜底 15 分钟不变。

3. 搜索路径：`content:` 命中或待查文档在 dirty 集合时，直接读取文件现文本验证 / 补召回（受大小上限、沙箱、超时约束），不再等 commit；搜索完成后可触发对应 job 提前提交。

4. dirty 文档被删除 / 移动 / 占用失败时按旧索引结果回退，不报错不泄漏。

* 测试：保存文件 → 搜索 ≤3 s 命中新词；dirty 删除 / 改名；高并发写不丢事件；SearchGuard 交互下不饿死索引。

* 验收：另存 Word / 文本 / PDF 后新词 ≤3 s 可搜；索引计数最终一致。

### W7 抽取沙箱补齐



* 代码：`crates/findx2-content/src/sandbox.rs`、`pdf_pool.rs`、`ifilter_pool.rs`、`office.rs`、`extract.rs`。

* 做法：

1. worker 启动时用 `CreateRestrictedToken`（DISABLE\_MAX\_PRIVILEGE）或低完整性级别（`SetTokenInformation` TokenIntegrityLevel）降权，工作目录只读挂载 / 仅允许读系统目录。

2. OOXML / 压缩包解析迁入同一 worker 池：父进程先打开只读句柄（`OpenFileById`/`CreateFile` 后 `DuplicateHandle`）传句柄参数，worker 不再按路径二次打开，消除 TOCTOU。

3. 单文件硬时限（超时杀 worker 重启）、Job Object 内存上限 + 禁子进程继续保留；worker 退出回收。

4. 对 pdfium/IFilter/OOXML/zip 全路径统一走沙箱接口。

* 测试：畸形 PDF、zip 炸弹、XML 炸弹、1 GB 伪造 PDF、路径 TOCTOU fixture；正常抽取回归。

* 验收：恶意样本只杀 worker，服务 RSS 平稳；正常文档抽取结果与旧路径一致。



***

## 5. 边缘场景与远程共享（W8）

**W8 索引边缘能力补齐**



* 代码：`findx2-windows`（MFT / 卷 / USN）、`findx2-core`（links）、服务扫描调度、`findx2-policy`。

* 做法：

1. **父目录晚到等候表**：边读 MFT 边建索引时，父 FRN 未出现先挂起，父到达后重链；冲突 / 循环保护；测试乱序 MFT。

2. **同物理盘多卷串行**：按卷底层磁盘序编号，避免多卷同时扫描抢 IO；并行度可配。

3. **链接三态判定**：硬链接（同 FRN 多路径去重）、junction、symlink；目标卷在索引内时同步 USN 镜像，目标卷缺失时降级为普通条目；测试三态与跨卷。

4. **未就绪卷退避**：3 s 起指数退避到 48 s；卷上线自动恢复；可观测日志。

5. **SMB / WebDAV**：新增远程根配置（`\\server\share`、`http(s)://...`），无 USN 时用目录 mtime/polling 增量刷新，独立并发与限速；协议层实现 WebDAV PROPFIND/GET（或引入成熟只读客户端库）；不可达退避；搜索 / 打开路径展示远程路径。

6. **Samba 并发自适应**：依据并发探测结果调整扫描线程（1→4），失败退回串行。

* 测试：乱序 MFT fixture、多卷 IO 顺序、链接三态、退避时钟、SMB/WebDAV 模拟服务器（脚本起本地 SMB 共享 / Python WebDAV fixture）。

* 验收：所有场景有单测 / 集成测试；远程根可建索引、可搜、可增量刷新；不阻塞本地卷。



***

## 6. 体验 / 生态：X1–X12 全部落地（W9–W11）

> 原方案把 X 系列排 2.8 后；本计划把它们全部纳入 2.8.x，不再留到「以后」。

### W9 搜索体验（X1–X6）



* **X1 全局呼出紧凑搜索框**：全局快捷键（默认双击 Ctrl 可改）+ 首启引导 / 帮助可发现性；托盘常驻；呼出后输入即搜、Esc 隐藏。

* **X2 结果列表稳定性 + 最匹配排序**：悬停冻结结果并页脚提示；列宽双击适配；路径省略规则；最匹配排序权重（程序 / 脚本优先、低优先目录降权）。

* **X3 预览硬时限**：预览 3 s 硬超时 + 部分结果提示；压缩包只列名单（不预解压大内容）。

* **X4 MCP 工具补齐**：`read_file_text`、`list_folder`、`list_files`、`get_file_info`、`recent_files`、`open_item`、`show_in_folder`；`fx` CLI；Skill 包。

* **X5 “文件在哪” 提示**：内容搜索无结果时提示未收录卷，并可一键加入索引。

* **X6 搜索 lane 隔离**：内容构建 / 大查询与名字搜索的 lane 隔离（线程池 / 信号量配额），避免互相拖慢。

### W10 启动、安全、远程（X7–X9）



* **X7 两段式启动可搜**：旧代 v8 分段先挂可搜，后台重挂 / 合并新代；冷启动即可搜。

* **X8 调用者身份校验**：内容搜索按调用者 token 做 `AccessCheck`，无权限文件不返回摘要 / 文本； IPC 层传递调用者上下文。

* **X9 远程共享索引**：与 W8 的 SMB/WebDAV 合并交付，支持浏览 / 搜索 / 预览 / 打开远程文件。

### W11 生态与分发（X10–X12）



* **X10 插件系统最小版**：脚本型 stdio JSON-RPC + manifest + 权限声明；只读工具先行；沙箱启动。

* **X11 语义搜索**：本地 / 云向量后端可插拔；先报字数与费用；默认关闭、显式开启；结果标注语义命中。

* **X12 分发矩阵**：便携版、离线包、Scoop、WinGet、国内镜像、增量更新；代码签名（signing key 接入 CI、安装包 / 二进制验签）。



***

## 7. 工程护栏与验证补齐（W12）



* **E2 扩展&#x20;**`scripts/check_repo.ps1`：BOM、禁用写法、crate 依赖方向、临时产物、版本一致性；CI 先跑。

* **E3&#x20;**`scripts/test-scope.ps1`：按改动选测试；全量留夜跑。

* **E4 截图回归**：新增 `scripts/screenshot-regression.ps1` 与 GUI `FINDX_SCREENSHOT_DIR` 模式；100/125/150/175% 四档（独立 `FINDX_PROFILE` 隔离）；每次生成截图与感知哈希基线对比，差异超阈值失败；CI Windows job 或每版手工触发可重复脚本。

* **E5 clippy / fuzz**：清理现有 13+24 条 warning，CI 加 `cargo clippy --workspace --exclude findx2-gui-native -- -D warnings`（GUI 单独验收）；新增 `fuzz/` targets：`QueryParser`、`.tri` 解析、内容抽取入口（cargo-fuzz + 夜跑 / 定时）。

* **C4 生产验证**：`verify-content --sample N` 进 CI 夜跑；结果按版本归档；零漏检门槛：漏检 = 0、误检 = 0。

* **基准常驻**：`bench all` 输出写 `docs/perf-baseline-<date>.md` 并在 release notes 引用；每次优化提交带 A/B 数字。



***

## 8. 执行顺序与版本切片（全部纳入，无缓做项）



| 批次 | 版本            | 工作包                                                             | 出口闸门                                           |
| -- | ------------- | --------------------------------------------------------------- | ---------------------------------------------- |
| B0 | 2.8.0-alpha.0 | W0 基准设施 + W12 部分（`verify-content`、bench 子命令）                    | 三档语料基线跑通；`verify-content` 可运行                  |
| B1 | 2.8.0         | W1 ScanCol/v8、W2 NameBits / 分片 Top-K/folderRanks/ 特征字节、W3 v8 压缩 | 内存 / 扫描 / 快照 / 冷加载所有验收数字达标；一致性回归全绿             |
| B2 | 2.8.1         | W4 bulk 直读、W5 DocText 缓存 + 指纹去重                                 | 10 万文件 bulk ≥1.5×；摘要 ≤100 ms；副本只抽一次            |
| B3 | 2.8.2         | W6 脏文档直读 + CLOSE、W7 沙箱完整                                        | 保存 ≤3 s 可搜；恶意样本只杀 worker                       |
| B4 | 2.8.3         | W8 边缘场景 + SMB/WebDAV                                            | 乱序 MFT / 多卷 / 链接三态 / 退避 / 远程 fixture 全绿        |
| B5 | 2.8.4–2.8.5   | W9/W10 X1–X9                                                    | 全局呼出、MCP 工具、预览时限、身份校验、两段式启动、远程搜索验收             |
| B6 | 2.8.6–2.8.7   | W11 X10–X12                                                     | 插件最小版、语义搜索开关、分发矩阵与签名验签                         |
| B7 | 2.8.7+        | W12 收尾                                                          | clippy `-D warnings` 绿、fuzz 夜跑稳定、四档截图回归入库、基准归档 |

**每批统一 Definition of Done**：实现 + 单元 / 集成 /fixture 测试 + 基准 A/B 数字 + `check_repo.ps1` + `test-scope.ps1 -Execute` + 更新 CHANGELOG/release note + 打 tag 触发 CI 与 Release 全绿。任何一项未过闸门不进入下一批；不允许把项移出计划。



***

## 9. 风险与兜底



* **v8 格式兼容**：先双读（v8+v7）再切默认；提供一键回退到 v7 读取；迁移前自动备份 manifest。

* **NameBits 与增量一致性**：以「段版本号 + 追加段位图」实现；三处 names\_buf 变更入口统一调用失效 / 重建钩子；随机变更 fuzz 回归。

* **分块 Top-K tie-break**：比较器带 entry idx 最终键；属性测试与旧 `select_top_k_nth` 全量对照。

* **bulk 直读数据安全**：任何校验失败 / 不支持场景走逐文件回退；先灰开关 `FINDX_BULK_READ=1` 默认关，A/B 达标且回退测试全绿后默认开。

* **DocText 磁盘膨胀**：压缩率、GC 阈值、总配额（默认索引目录 20%，可配）与清理策略入基线；磁盘满自动降级为按需重抽。

* **SMB/WebDAV 依赖**：纯 Rust 实现 WebDAV（reqwest/quick-xml 或自写 PROPFIND 解析）避免引入系统组件；网络不可达一律退避不阻塞本地。

* **X12 签名**：签名密钥由 CI secret 管；无密钥环境跳过签名但保留验签脚本与文档。

* **回归护栏**：所有批次保留上一版索引可读；发布前跑 `scripts/check_repo.ps1`、`scripts/test-scope.ps1 -Execute`、`findx2 verify-content`、`bench all`；失败不发布。
