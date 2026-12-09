# 可复用库发版手册（xdoc-model / xdoc-gpui / findx2-pinyin）

> **给 AI / 维护者的执行手册**。照着做即可，不需要另外问人。
> 状态基线（2026-12）：App `2.7.3`，库 `0.1.0`，`gpui-kit = 0.9.1`。
> 相关代码：`crates/findx2-pinyin`、`crates/xdoc-model`、`crates/xdoc-gpui`。

---

## 0. 速查（TL;DR）

```powershell
# ① bump 库版本：改 3 个 manifest 的 version + 2 处内部依赖 version
# ② 更新锁文件
cargo update -p findx2-pinyin -p xdoc-model -p xdoc-gpui
# ③ 提交（发布要求工作区干净）
git add -A; git commit -m "chore(xdoc): release X.Y.Z"; git push
# ④ 校验 + 演练
python scripts/check_xdoc_publish.py
powershell -File scripts/publish-xdoc.ps1 -DryRun
# ⑤ 真发（按依赖顺序，自动等索引）
powershell -File scripts/publish-xdoc.ps1
# ⑥ 打 tag 并推送
git tag -a xdoc-vX.Y.Z -m "xdoc X.Y.Z"; git push origin xdoc-vX.Y.Z
# ⑦ 验收（见 §7）
```

发布顺序是**硬约束**：`findx2-pinyin → xdoc-model → xdoc-gpui`。

---

## 1. 版本策略

| 对象 | 当前版本 | 谁决定 | bump 时机 |
|---|---|---|---|
| FindX App（安装包/服务） | `2.7.3` | `Cargo.toml` 的 `[workspace.package].version` + `installer/FindX.iss` | 每次 App 发版 |
| 三个可复用库 | `0.1.0` | 各自 `Cargo.toml` 的**显式** `version` | 库的公共 API / 行为变化时 |

**为什么分开**：App 每版都 bump，但库 API 可能没变；绑在一起会让下游无意义升级、也无法判断"库是否兼容"。

**Semver 约定（0.x 期间）**：

| 变更 | 版本动作 |
|---|---|
| 只修 bug、渲染效果修正、文档 | `patch`（0.1.0 → 0.1.1） |
| 新增 API、新增格式支持（向后兼容） | `minor`（0.1.1 → 0.2.0） |
| 破坏性：删改公开函数签名、`DocTheme` 字段增减、gpui-kit 大版本 | `minor` +1（0.x 期间 minor 可破坏），并在 README 兼容矩阵标注 |
| 三个库必须**同版本号** | 由 `check_xdoc_publish.py` 强制 |

> App 版本与库版本**没有任何继承关系**。三个库的 `version.workspace = true` 是被校验器**明令禁止**的（防回退）。

---

## 2. 前置条件（一次性）

1. **crates.io 账号**
   - https://crates.io/login 用 GitHub 登录
   - **必须验证邮箱**（https://crates.io/settings/profile），否则发布返回
     `400 Bad Request: A verified email address is required to publish crates to crates.io`
2. **API token**（https://crates.io/settings/tokens → New Token）
   - scope 至少 `publish-new` + `publish-update`
   - 建议把范围限制在 `findx2-pinyin`、`xdoc-model`、`xdoc-gpui` 三个 crate
   - 本地写入：`cargo login <token>` → `%USERPROFILE%\.cargo\credentials.toml`
3. **三个 crate 名所有权**：`findx2-pinyin`、`xdoc-model`、`xdoc-gpui`（当前均归本账号）
4. **工具链**：cargo/rustc ≥ 1.75（实际 1.99.1）、Python 3.11+（`tomllib`）、PowerShell 5.1+

---

## 3. 发版步骤（逐条执行）

### 3.1 bump 版本

需要改 **5 处**（三个 `version` + 两处内部依赖版本，必须保持一致）：

| 文件 | 改什么 |
|---|---|
| `crates/findx2-pinyin/Cargo.toml` | `version = "X.Y.Z"` |
| `crates/xdoc-model/Cargo.toml` | `version = "X.Y.Z"`；`findx2-pinyin = { version = "X.Y.Z", path = "..." }` |
| `crates/xdoc-gpui/Cargo.toml` | `version = "X.Y.Z"`；`xdoc-model = { version = "X.Y.Z", path = "..." }` |

漏改任何一处，`check_xdoc_publish.py` 会直接报错（这是刻意的：发布出去的
`xdoc-model` 若声明依赖旧版 `findx2-pinyin`，下游会解析到错误组合）。

### 3.2 更新锁文件

```powershell
cargo update -p findx2-pinyin -p xdoc-model -p xdoc-gpui
git add Cargo.lock
```

不改锁文件会得到：`error: cannot update the lock file ... because --locked was passed`。

### 3.3 提交并推送

发布要求**工作区干净**（`cargo publish` 会检查 git 状态）。脚本也会拒绝脏工作区（`-AllowDirty` 可绕过，不建议）。

### 3.4 静态校验

```powershell
python scripts/check_xdoc_publish.py
```

必须 `exit 0`。它检查：

- 必填清单字段（description / license / repository / readme + README 文件存在）
- keywords ≤ 5、categories 非空（crates.io 硬限制）
- 库版本**显式 semver**、三者一致（禁止继承 workspace）
- 内部依赖同时有 `version` 和 `path`，且 `version` == 库版本
- 依赖方向与发布顺序一致
- `xdoc-gpui` 的 `gpui-kit` 精确 pin，且与 `src/lib.rs::GPUI_KIT_VERSION` 一致
- 库代码里**不得**引用宿主 crate（`findx2-gui-native` / `findx2-service`）

### 3.5 演练

```powershell
powershell -File scripts/publish-xdoc.ps1 -DryRun
```

预期：第一个 crate 走完 `Packaging → Verifying → Finished`；后两个提示
`[DryRun] 跳过：依赖 ... 尚未发布`（正常——crates.io 只按 version 解析，依赖还没发出来）。
**`exit 0` 即通过。**

### 3.6 真发

```powershell
powershell -File scripts/publish-xdoc.ps1
```

脚本行为：静态校验 → 检查 git 干净 → 按序 `cargo publish --locked` →
每个发完轮询 crates.io API 直到该版本可见（30~90 秒）才发下一个。

耗时参考：`findx2-pinyin` ~1 min，`xdoc-model` ~3–6 min（校验编译依赖），
`xdoc-gpui` ~10–20 min（校验编译整个 gpui-stack）。建议后台跑。

### 3.7 打 tag

```powershell
git tag -a xdoc-vX.Y.Z -m "xdoc X.Y.Z"
git push origin xdoc-vX.Y.Z
```

tag 名固定为 `xdoc-v<libversion>`（与 App 的 `v2.7.x` tag 区分开）。
tag 是 git 依赖的固定锚点，**不要重打/强推**（下游可能已 `rev` 固定）。

---

## 4. 验收（发完必须做）

```powershell
# ① 版本与 yank 状态
foreach($n in 'findx2-pinyin','xdoc-model','xdoc-gpui'){
  (Invoke-RestMethod "https://crates.io/api/v1/crates/$n").crate |
    Select-Object name, max_version, newest_version
}

# ② registry 解析验证（不编译，秒级）
#    在新目录建 Cargo.toml： [dependencies] xdoc-gpui = "0.1"
cargo generate-lockfile
#    Cargo.lock 中三个库的 source 必须是 registry+https://github.com/rust-lang/crates.io-index

# ③ 文档站/README 兼容矩阵是否已改成新版本
```

**验收标准**：`max_version` == 新版本；锁文件里三个 crate 来源是 registry；
tag 已推送；README 兼容矩阵已更新。

---

## 5. 失败处置表

| 报错 | 原因 | 处置 |
|---|---|---|
| `A verified email address is required` | crates.io 邮箱未验证 | 去 settings/profile 验证邮箱，通常几分钟生效 |
| `cannot update the lock file ... --locked` | 改了 manifest 没更新 `Cargo.lock` | `cargo update -p …` 后提交锁文件 |
| `no matching package named 'xdoc-model' found` | 依赖还没发出来 / 索引延迟 | 等待 30–90 秒重跑；真发模式脚本已内置等待 |
| `403 Forbidden` / `does not have permission` | token 缺 `publish-new`（首次）/ `publish-update`，或 scope 不含该 crate | 重新签发 token |
| `crate version 0.1.0 is already uploaded` | 该版本已存在 | 不能覆盖；bump 版本重发 |
| `failed to verify package tarball` | 打包内容缺文件 / 构建失败 | 看 verify 阶段日志，修好再发 |
| 工作区不干净 | 有未提交改动 | 提交或用 `-AllowDirty`（不建议） |
| 发布的版本号比线上低（如又发 2.7.3） | 版本策略用错 | `cargo yank --version <v> <crate>` 撤掉（可 `--undo`） |

**不可逆性**：crates.io 的版本**不能删除**，只能 yank（标记为不可被新依赖选中）。
所以"发错版本号"的补救 = yank + 发正确版本 + 更新文档/tag。

---

## 6. 升级 gpui-kit（唯一外部硬依赖）

`xdoc-gpui` 精确 pin `gpui-kit = "=0.9.1"`，并把它暴露的类型集中在
`src/lib.rs::gpui_compat`。升级流程：

1. 改 `crates/xdoc-gpui/Cargo.toml` 的 pin（例如 `=0.10.0`）
2. 只改 `src/lib.rs::gpui_compat`（类型改名/新增/签名变化收口在此）
3. `cargo check -p xdoc-gpui --examples`
4. **视觉回归**：docx 长文 / 表格 / 幻灯片 / markdown 各截一张图比对新旧
5. 跑 `cargo test -p xdoc-gpui`（`compat_layer_exposes_pinned_kit_types` 会先失败提醒）
6. bump 库版本（gpui 类型变化 = 破坏性 → minor +1），更新 README 兼容矩阵
7. 按 §3 发布；下游 FindX 必须同步到同一 pin

**症状识别**：`expected Hsla, found Hsla` 这类错误 = 两边 gpui-kit 版本不一致（有意 fail-fast）。

---

## 7. CI 门禁

`.github/workflows/ci.yml`（Linux job）已包含：

| 步骤 | 作用 |
|---|---|
| `python3 scripts/check_xdoc_publish.py` | 挡元数据 / 依赖链 / 版本漂移 / gpui-kit pin 回归 |
| `cargo check --locked -p xdoc-gpui --examples` | 挡"库能编译但示例挂了" |
| `cargo test --workspace --exclude findx2-gui-native` | 三个库的单测（在 workspace 内） |

CI **不自动发布**（需要 token），发布始终由人工/agent 用 `scripts/publish-xdoc.ps1` 触发。

另：App 自身的发布门禁是 `python scripts/check_release.py --expected-version <app_version> --require-ready`，
它已豁免三个库的"必须继承 workspace 版本"，改为要求显式 semver + 三者一致。

---

## 8. 与下游的契约（改这些就要发版并通知）

- 公开函数签名：`render_docx / render_docx_block / render_pptx / render_sheet / render_md / render_md_block`
- 公开常量：`SHEET_CELL_W`、`SHEET_GUTTER_W`、`GPUI_KIT_VERSION`
- 公开类型：`DocTheme`（10 个颜色字段）、`ImageState`、`ImageProvider`、`NoImages`、`gpui_compat`
- 三个库版本必须一致；`xdoc-gpui` 的 `gpui-kit` pin 决定了下游的 kit 版本

新增文档格式时：`xdoc-model` 加解析 + feature，`xdoc-gpui` 加渲染入口，
同步更新 `crates/xdoc-gpui/README.md` 的「还原度」表。

---

## 9. 发版前 checklist（复制即用）

```
[ ] 库版本三处一致（3 个 manifest + 2 处内部依赖）
[ ] Cargo.lock 已更新并提交
[ ] python scripts/check_xdoc_publish.py → exit 0
[ ] publish-xdoc.ps1 -DryRun → exit 0
[ ] 工作区干净、已 push
[ ] README 兼容矩阵已更新为新版本
[ ] （若升级了 gpui-kit）视觉回归 4 类截图
```

发版后：

```
[ ] 三个 crate 的 max_version == 新版本
[ ] git tag xdoc-v<version> 已推送
[ ] registry 解析验证通过（cargo generate-lockfile）
[ ] 通知下游 FindX 同步（若 gpui-kit pin 变了）
```

---

## 10. 相关文件索引

| 文件 | 作用 |
|---|---|
| `scripts/check_xdoc_publish.py` | 发布前静态校验（不联网） |
| `scripts/publish-xdoc.ps1` | 按序发布 + 等待索引（`-DryRun` 演练） |
| `scripts/check_release.py` | App 发版门禁（含库版本豁免规则） |
| `crates/xdoc-gpui/README.md` | 库的使用文档 + 兼容矩阵 |
| `crates/xdoc-gpui/src/lib.rs` | `DocTheme` / `ImageProvider` / `gpui_compat` |
| `.github/workflows/ci.yml` | 两个库相关 CI 步骤 |
