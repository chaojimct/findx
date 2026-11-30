# FindX 压缩包条目索引（P1）

日期：2026-11-30。目标：让“压缩包里的文件名”可被搜索，同时保持文件索引（`index.bin`）
格式不变、默认关闭、只读目录不解压。

## 1. 范围与取舍

| 项 | P1 决定 |
|---|---|
| 支持的包 | ZIP 家族（zip/jar/war/apk/aab/ipa/xpi/crx/whl/nupkg/vsix/msix/appx/epub/cbz）与 TAR/TAR.GZ |
| 7z / RAR / ISO | 不做原生解析；后续以可选组件（类似 OCR）接入 |
| 索引内容 | 只存条目路径/名称/大小/时间/是否目录/是否加密；**不做包内全文索引** |
| 结果形态 | 外层压缩包仍是唯一结果行，附 `archive_matches` 与首几个命中路径 |
| 预览 | 压缩包条目树；文本/图片条目内嵌预览，其余提取到临时文件 |
| 默认状态 | 关闭；开启后后台构建，可取消/重建 |

排除系统与开发噪声目录（`Windows`、`Program Files`、`ProgramData`、`$Recycle.Bin`、
`System Volume Information`、`node_modules`、`.git`、`__pycache__`、Temp、AppData\Local\Microsoft）。

## 2. 实现结构

- **解析/预览 crate**：`crates/findx2-archive`
  - 纯 Rust：`zip`、`tar`、`flate2`；条目列表来自 ZIP 中央目录 / TAR 头，不读内容。
  - 元数据：APK/AAB 用 `abxml` 读二进制 `AndroidManifest.xml`；JAR/EPUB/MSIX/IPA/NUPKG
    用 `quick-xml`/`plist` 读清单（包名、版本、应用名等）。
  - 安全限额：包 ≤512MB、单条目读出 ≤64MB、总解压上限 2GB、条目数 ≤100k；
    条目只写入按名称净化的临时路径，绝不自动执行。
- **service 目录**：`crates/findx2-service/src/archive_index.rs`
  - 独立 tantivy 索引 `<index>.archive/gen-<ts>/`，指针与计数在 `<index>.archive.json`；
    每次重建写新代目录，成功后原子替换指针（旧代清理），避免覆盖内存映射中的索引。
  - 字段：`ngram`（2–3 字 n-gram，小写路径+名称）、`path`、`name`、`volume`、`frn`、
    `size`、`mtime`、`is_dir`、`encrypted`、`format`。
  - 构建线程按 `BUILD_BATCH` 扫描文件索引中 `is_archive_name` 的条目；每 1 万条提交一次；
    取消即删除半成品代目录。`Init` 时恢复用户选择，缺索引则后台补建。
- **IPC**：`ArchiveSet { enabled }`、`ArchiveBuild { rebuild }`；
  `StatusResult` 增加 `archive_enabled/state/docs/archives/failed/detail/error`。
- **搜索合并**（`ipc_dispatch.rs`）：第一页搜索额外查条目目录，按 `(volume, frn)` 解析回
  外层 `entry_idx`；同一条目合并计数，未在文件名结果中的压缩包补一行，`total` 同步增加。
  查询里的 `glob:`/`ext:` 等谓词只描述外层文件，条目匹配时忽略；含 `content:` 时不查条目。
- **GUI**：
  - `PreviewClass::Archive` / `PreviewKind::Archive`；打开压缩包即列目录（最多 2000 条）。
  - 结果行显示「包内 N 项」徽标；预览打开后自动选中第一个命中条目。
  - 条目预览：文本（≤16MB，含 NUL 视为二进制）、图片（≤24MB）、其他提取到
    `%TEMP%\FindX\archive-preview\`（≤64MB）。
  - 设置页「压缩包内文件名」卡片：开关、构建进度（包数/条目数/失败数）、重新扫描。

## 3. 验证

- `crates/findx2-archive`：5 个单元测试（ZIP/TAR/TAR.GZ 列表与解包、格式识别、
  APK AXML、JAR/EPUB/MSIX/IPA/NUPKG 元数据）。
- 合成索引（4 个演示包）实测：
  - `archive_set` 后构建完成：11 条目、4 个压缩包、0 失败；
  - `main.rs` / `readme` / `AndroidManifest` / `strings.xml` / `com/demo` / `tool`
    均返回外层包 + `archive_matches=1` 与条目路径；
  - GUI 预览显示 `ZIP · 3 个条目`、条目树与 `src/main.rs` 内容。
- 回归：content 49、service 97（需 `--test-threads=1`，并行时既有用例共用临时目录会互相干扰）、
  ipc 5、GUI lib 451。

## 4. 后续（未做）

- 7z/RAR/ISO：可选组件（与 OCR 相同的下载/校验/卸载模型）。
- 增量：随 USN 变化更新条目目录，而不是全量重建。
- 包内全文：对可提取文本的条目做内容索引（需独立的条目级文档与限额）。
- 结果分页：当前只合并第一页，后续页不追加条目命中。
