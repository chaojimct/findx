# 搜索链路踩坑记录

## 大命中 + 小 k：排序阶段先堆选 Top-K，但结果必须严格等价

- 现象：单字符查询 50 万级命中，`select_nth_unstable_by` + 全量 `sort` 在 finalize 占 ~100 ms。
- 约定（2.7.20 起）：`search.rs::select_top_k_then_sort` 在 `k * 4 < len` 时用大小 k 的最大堆（`sift_down_max`）线性选出 Top-K 再排 K 个；比较必须用 `total_cmp` 严格全序，保证与原 `select_nth_unstable_by` 截断集合完全一致（`top_k_tests` 守门）。
- 注意：只改了排序阶段；rayon 分块内局部 Top-K 归并未做，别在文档里混为一谈。

## ASCII 大小写不敏感匹配不要逐字节复制成小写

- 约定（2.7.20 起）：纯 ASCII needle 在 `fused_scan_par` 走 `contains_ascii_ci`（`memchr2` 找首字母双形态 + `eq_ignore_ascii_case`），免去每次 `to_ascii_lowercase` 分配；非 ASCII 仍走原路径。`ascii_ci_tests` 覆盖大小写、非 ASCII 字节不被误折叠。

## 同音错字改写只能在「0 命中」时触发

- 约定（2.7.17 起）：`homophone_fallback_query` 只有在字面 + 拼音全无命中时才用同音字改写重查，且改写结果必须仍走完整验证链，不能绕过 `policy_excluded` / `deleted` 过滤。`pinyin_fixture_tests` 覆盖 `ü→v`、常见词首字母/全拼、同音改写稳定性、简繁同音（2.7.18 起）。

## `ib-matcher 0.4.5` 不支持 `'` 音节分隔 → 2.7.22 起自行改写

- 实测原版：`xi'an` 不匹配「西安」，`xian` 才匹配。
- 2.7.22 做法：只在 `collect_pinyin_needles`（拼音 matcher 专用串）里把撇号改写成正则 `'?`（`pinyin_separator_pattern`）：`xi'an` → `xi'?an`，实测匹配「西安 / 西岸」、排除单音节「先 / 线」；`xian` 语义不变。字面扫描仍保留原查询串。测试 `search::pinyin_fixture_tests::apostrophe_is_hard_syllable_separator`。
- 多音字：继续用 lita 全读音匹配保召回，不做「常用读音优先」改写（收益未证实，改动大）。

## 拼音候选集只能放大、不能缩小

- 拼音匹配候选超集 = `trigram(needle) ∪ cjk_names`；`cjk_names` 按 UTF-8 首字节 ≥ 0xE2 近似，宁宽勿窄。新加名字必须走 `note_name_change` 进 `tri_pending`，否则改名后的新名字在原 trigram 快照里查不到。

## 性能数据别拿宿主机噪声当结论

- 本机负载波动时同一查询 P50 可漂移 10 倍；A/B 要交替跑多次取中位，且记录测试时的后台负载（cargo build / 服务常驻）。