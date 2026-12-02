# 文件面板下一批（2026-12，已定稿）

按顺序执行，每批：编译 → GUI 单测 → 重启一个窗口 → 提交。

## P1 Space 浮层（Quick Look）

- 交互：`Space` = 居中浮层预览（Esc/Space 关闭，Ctrl+I 仍是右侧预览栏）。
- 入口：`native_focus::FileKey::parse("space")` 现在派发 `PreviewSelected`，改为新 action `ToggleQuickLook`。
- 状态：`MainWindow.quicklook: bool` + 打开时 `preview_active_selection(cx)` 装载当前选中项。
- 渲染：主窗口根节点加一层 `absolute().inset_0()`：半透明背板 + 居中卡片（约 900×620，宽高随窗口 clamp），
  卡片内容复用 `render_single_preview`。
- 关闭：Space/Esc/点背板；切换选中项时默认关闭（后续可加"跟随"开关）。
- 验收：预览栏关闭状态下按 Space 能看 PPTX/Word/PDF/图片；Esc 关闭后列表布局不变。

## P2 剪切褪色

- `FileActions::cut_paths() -> HashSet<String>`（`clipboard.cut` 为真时取 sources）。
- `ResultsTable` / `BrowserTable` 各加 `cut: HashSet<String>`，构造时传入；`render_tr` 命中则 `.opacity(0.55)`。
- 粘贴完成、剪贴板被替换、Ctrl+X 新内容 → 集合自然更新（每次构造重新取）。
- 验收：Ctrl+X 后两处列表都褪色；粘贴或复制别的内容后恢复。

## P3 type-ahead（复用本地拼音匹配器）

- 复用 `directory_filter::filter_rows` 的 ib-matcher 配置（Ascii + AsciiFirstLetter），
  在**已加载行**上做前缀匹配，不做 IPC。
- 600ms 输入缓冲；命中即选中并滚动；同一前缀重复按键跳到下一个；Backspace 编辑；Esc 取消。
- 连续 3 字符无本地命中：列表底部出现建议行「在当前目录中搜索 "xxx"」，回车走 `begin_scoped_search`。
- 输入框聚焦时不拦截字符。

## P4 图标式搜索栏（目录页）

- 目录页默认只显示放大镜图标；点击或 Ctrl+F 展开（宽 0→280px，180–220ms，`motion::ease_out_cubic`），
  动画结束再 focus；Esc/失焦且为空则收起，有内容保持展开。
- 搜索页保持常驻输入框（搜索是主行为，不能藏）。
- 抖动兜底：退化为两帧切换。

## P5 状态中心速度 / 剩余时间 / 取消

- 4s 滑动窗口算速度，1.5s 无样本判停滞，ETA 上限 100h，暂停不计入平均；
- 接到现有批处理进度条 + 取消按钮。

## P6 批量重命名

- 移植两阶段交换安全的重命名计划（纯函数 + 单测：A↔B、大小写反转、链式交换）；
- 卡片：查找替换（纯文本/正则）、计数器、大小写、前后缀；
- 实时预览 + 冲突高亮，有冲突禁用 Apply；应用后刷新并记入撤销栈。

## P7 属性列

- `IPropertyStore` 读系统属性（尺寸/时长/作者/拍摄时间/比特率…）；
- 列头右键添加，异步读取，状态栏「已读取 N/M」，读完一次性排序；
- 列宽与选择写进 prefs。

## P8 压缩包内连续浏览

- 条目列表升级成虚拟路径：面包屑（archive.zip / dir / subdir）、进入子目录、返回上级；
- 与现有预览/搜索的路径映射保持兼容（条目键 = 归档内路径）。
