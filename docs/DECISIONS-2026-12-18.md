# FindX 改进项处置记录（截至 2.7.22）

> 目的：把《FindX 全局改进优化方案（最终版）》里每一项都归入「已落地」或「已决策关闭」，
> 不再留模糊的「待办」。后续如要重启某项，用新数据重新立项，不要翻旧账。

## 已落地（2.7.17 → 2.7.22）

| 批次 | 项 | 落地摘要 |
|---|---|---|
| 2.7.17 | F1、F2、F4、F5、S5、C3、P2 | `first-run-bench`；首建直写 v7；trigram 边车同源/拼音首启就绪；向导量化预估；内容增量 1s 批 + 每批 commit；PDF/IFilter worker Job Object 沙箱；同音错字 0 命中改写 |
| 2.7.18 | S3、P4 | v7 冷加载 6 段并行读；`pinyin_fixture_tests`（`ü→v`、常用词首字母/全拼、同音改写稳定性、简繁同音） |
| 2.7.19 | M0 实测驱动 | 策略排除 rayon 并行 + `.gitignore` 候选并行；UAC 实机首建 135.3 s → 100.7 s（-25.6%，4.79M 条）；首建基线与 JSON 入库 |
| 2.7.20 | S2（排序阶段） | 堆式 Top-K（`select_top_k_then_sort`，`total_cmp` 严格全序）+ 纯 ASCII needle 的 `contains_ascii_ci` 免拷贝 |
| 2.7.21 | S4、E1、E2、E3 | SearchGuard（交互搜索时内容索引批边界让路）；`docs/pitfalls/{index,search,content,release}.md`；`scripts/check_repo.ps1`；`scripts/test-scope.ps1` |
| 2.7.22 | P1（音节分隔）、C4（fixture 零漏检） | 查询 `'`/`’` 硬音节边界（`xi'an` → `xi'?an`，匹配 西安/西岸，不匹配 先/线）；`content_verify_no_false_negative_fixture` 索引结果 vs 原文暴力扫描一致 |

## 已决策关闭（有依据，不再排期）

| 项 | 结论 | 依据 / 备注 |
|---|---|---|
| S1 NameBits | 不采纳 | 2.7.20 后排序阶段已非主瓶颈；`names_buf` 会被 checkpoint `truncate`、增量 `append_name`、多卷 merge `drain` 三处改动，加缓存存在漏命中风险，收益/风险不划算。若未来 `fused_scan_par` 在安静环境占比仍 >30%，再按「大改 + 一致性回归」单独立项 |
| S2 分片局部 Top-K | 不采纳（保留排序阶段堆选择） | 扫描阶段只产出候选 idx、不打分排序；分片局部 top-k 需把打分/filter 搬进扫描并重做 tie-break，易引入结果差异；现有堆选择已消除大命中排序热点 |
| S6 输入链路调优 | 已满足，无需改动 | GUI 已有 `SEARCH_DEBOUNCE = 60 ms`（`main_window.rs:215`）与 `PAGE_CACHE_TOP = 8192`（`search.rs:521`），搜索任务带 generation 校验与 session 复用（`search_session.rs`） |
| P1 多音字常用读音优先 | 不采纳 | lita 全读音匹配保召回；常用读音优先属于排序/改写层，收益未实测且会扩大验证面 |
| P3 内容拼音辅库后台化 | 不采纳（保持同步 + 已知局限） | 辅库与主库共用 tantivy writer 锁，后台化要拆状态机（隔离增量/暂存/恢复），在目前全文索引默认关闭的定位下收益不抵风险；多音字首读音漏召回列为已知局限 |
| M2 F3 扫描热区 ScanCol / `allocated` 外移 | 不采纳 | 4.79M 条实测稳态 RSS 412 → 489 MB，仍在目标内（8.5M ≤500 MB 需更多样本另测）；大改数据结构收益未验证，先由 S4/S2 兜住搜索体验 |
| M4 C1 bulk 直读 | 不采纳（按方案闸门：无 1.5× 实证不采纳） | 需要 10 万文件真实语料 A/B，且涉 `OpenFileById` 鉴权/VDL/重解析/压缩加密回退等高风险细节；无实证收益前不引入 |
| M4 C2 文本缓存 + 指纹去重 | 不采纳 | 与 C1 同类大改，需真实重复副本语料验证 P95 降幅；当前无证据 |
| M4 C4 `--verify` 入 CI | 部分落地 | fixture 级零漏检回归已入 `full_pipeline` 测试并随 CI 跑；全盘 `--verify` 抽样需要生产规模索引，留作手工排查工具，不进 CI |
| M4 C5 补采文案 | 不采纳（低优先） | 仅 v5/v6 老库首次升级出现约 2.5 min 补采窗口；改动需穿透 IPC 状态结构/GUI footer 多端，收益低 |
| E4 离屏截图回归（DPI 100/125/150/175%） | 未纳入本轮 | GPUI 无 headless 截图能力；现有 `scripts/test_engine_usage_fixture.py` 需真实前景窗口（README 已注明），强行做会引入不稳定用例 |
| E5 clippy `-D warnings` / 夜跑 fuzz | 不采纳 | 现有 13+24 条既有 warning 清完成本高且与功能无关；fuzz 需要独立 nightly 流水线，收益低于维护成本 |

## 明确仍属 2.8+（原方案已注明「本轮不动工」）

X1–X12（全局呼出框、结果稳定性、预览硬时限、MCP 补工具、文件在哪提示、lane 隔离、两段式启动、调用者身份校验、SMB/WebDAV、插件系统、语义搜索、分发矩阵/代码签名）。