# rustyfiles 可借鉴清单（2026-12）

研究对象：<https://github.com/gelenmedya/rustyfiles>（MIT，2.7k stars）

- Windows / macOS 文件管理器，**同样是 GPUI 栈**（`gpui_kit`），所以它踩过的坑和我们高度重合。
- 分层：`rf-core`（纯规则、无窗口、可单测）/ `rf-win`（Win32 + COM + 线程池）/ `rf-app`（GPUI 界面）/ `rf-archive` / `rf-nearby`。
- 每个功能在 `docs/design/*.md` 有一篇设计说明，固定写法是「默认行为一个像素都不变，只加开关」+「规则放 rf-core 纯函数并单测」。

## 一、本轮已借鉴并落地

| 借鉴点 | 上游位置 | 我们的落点 |
| --- | --- | --- |
| UI 线程卡顿探针：10ms tick 的迟到量 = UI 被占用时长 | `crates/rf-app/src/ui_stall.rs` | `crates/findx2-gui-native/src/ui/ui_stall.rs`，`FINDX_TRACE_STALL=30` 打开 |
| 图片缓存按**字节预算** + LRU 淘汰到 90%（张数上限挡不住 4K 照片） | `crates/rf-core/src/thumbcache.rs`、`rf-app/src/image_cache.rs` | `ui/async_image.rs`：预算 256 MB（`FINDX_IMAGE_CACHE_MB` 可调），每张按 `像素字节` 记账、最低 16 KB |
| 缩略图线程进入 Windows 后台模式（CPU/IO 一起降档） | `crates/rf-win/src/thumbs.rs`（`THREAD_MODE_BACKGROUND_BEGIN`） | `ui/async_image.rs` 的解码线程 |

使用方式：

```powershell
$env:FINDX_TRACE_STALL = "30"      # UI 被卡超过 30ms 就打印 [stall] 行
$env:FINDX_IMAGE_CACHE_MB = "512"  # 大文档预览多的机器可以调大
```

## 二、值得下一步做（按收益排序）

1. **预览停留（HOLD 300ms）** — `rf-app/src/preview.rs`
   选中项变了先不启动解析，停 300ms 再开始；快速按上下键翻结果时不会为中转文件白解析一遍。
   我们现在每次选中都会立刻全文/版式解析（有 generation 取消，但解析已经开始）。

2. **预览阶段打点** — `rf-app/src/preview_trace.rs`
   `RUSTYFILES_PREVIEW_TRACE` 把「选中 → 占位 → 文本 → 图片 → 完成」逐条写时间线，还打印进程优先级与电源节流状态（被 Windows 降频时一眼看出来）。我们的 PPTX/Word 预览正缺这种证据。

3. **Shell 缩略图** — `rf-win/src/thumbs.rs`
   `IShellItemImageFactory`（COM，STA，必须工作线程）拿真实缩略图：PDF 首页、Word 首页、视频首帧。
   搜索结果列表现在只有类型图标，接上它观感提升最直接；缓存直接复用上面的字节预算缓存。

4. **Windows 属性列** — `rf-core/src/propcols.rs`、`rf-app/src/folder_view/prop_cols.rs`
   `IPropertyStore` 读「尺寸/时长/作者/拍摄时间/比特率」等系统属性，列头右键添加，异步读取时状态栏显示 `已读取 1234 / 5000`，读完一次性排序（避免边读边跳）。

5. **文件操作速率表** — `rf-core/src/transfer.rs`
   4 秒滑动窗口算速度、1.5 秒没新样本判停滞、ETA 超过 100 小时不显示、暂停时间不计入平均。我们的复制/移动条可以直接照抄这套规则（纯函数，好测）。

6. **撤销栈** — `rf-app/src/undo.rs`
   重命名/移动/删除入栈，Ctrl+Z 撤销；比"确认对话框"更符合文件管理器习惯。

7. **压缩包当文件夹** — `crates/rf-archive`
   zip/7z/rar/iso 以虚拟路径浏览、可写回。我们现在只有条目列表 + 单条预览，做到"像目录一样进出"是下一步。

8. **应用内速度测试** — `rf-app/src/bench.rs`、`rf-win/src/bench.rs`
   把「打开 10 万文件目录 / 搜索 / 缩略图」的基准做进设置页，用户能自己复现宣传数字。我们也应该有一个，省得每次靠体感争论"卡不卡"。

9. **外部预览器管道** — `rf-app/src/quicklook.rs`
   空格预览委托给 QuickLook（`\\.\pipe\QuickLook.App.Pipe.<SID>`，一行 `Message|path|`），省一个预览栈。可选，不作为默认。

## 三、不适用

- `rustdecoder`：自研 D3D11 视频解码（DXVA + 自己的 MP4/MKV/TS/MXF 解析）。FindX 不做播放器，最多借它的"帧留 GPU、不回拷"思路。
- Dock / 任务栏 / 桌面壳层（`dock/*`、`shell/*`）：替换 Explorer 的外壳工程，和搜索器无关。
- HyperGlass 背景：纯观感。

## 四、工程习惯（比代码更值得学）

- **默认值不写进设置文件**：`setting_for()` 只在非默认时返回 `Some`，配置不会随版本膨胀。
- **规则与界面分离**：所有判定（淘汰、排序、分组、ETA）都是 `rf-core` 里的纯函数 + 单测，窗口只做渲染。
- **调试设施默认零开销**：trace 用环境变量开关，关的时候只有一次缓存布尔判断。
- **有界队列 + 背压 + urgent 标记**：缩略图请求分"可见优先/普通"，离开目录时 `cancel_pending()`，避免为已经翻过去的页面干活。
