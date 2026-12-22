# 截图回归基线（E4）

`scripts/screenshot-regression.ps1` 以 100/125/150/175% 四档（`FINDX_SCREENSHOT_SCALE`）在独立 `FINDX_PROFILE` 下启动 `findx2-gui-native.exe --mock --pipe findx-shot-<scale>-<pid>`，等待窗口渲染后抓窗并用 16×16 灰度均值哈希对比。

生成或更新基线（需在可交互桌面会话、已构建 GUI 可执行文件）：

```powershell
pwsh -File scripts/screenshot-regression.ps1 -Exe D:\cargo-target\findx-main\release\findx2-gui-native.exe -UpdateBaseline
```

基线文件命名为 `scale-100.png/.txt` … `scale-175.png/.txt`。若当前环境无法抓取真实窗口（例如非交互会话），脚本会明确失败，不会伪造基线图片。