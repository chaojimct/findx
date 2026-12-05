//! Quick Look（Space 浮层预览）的状态查询与生命周期。
//!
//! 从 `main_window.rs` 拆出：这一组函数只读写 `MainWindow` 的 quicklook/archive 字段，
//! 与搜索、表格、侧栏互不依赖，是 god object 里边界最干净的一块。
//!
//! 拆法沿用同目录既有范式（`workspace_navigation.rs`）：`use super::*` + `impl MainWindow`，
//! 私有字段在同一 crate 的模块树内可见，不需要加 accessor。

use super::*;

impl MainWindow {
    pub(crate) fn quicklook_fullscreen(&self) -> bool {
        self.quicklook_fullscreen
    }

    pub(crate) fn quicklook_title(&self) -> Option<String> {
        self.archive_entry
            .as_ref()
            .map(|entry| entry.title.clone())
            .or_else(|| {
                self.preview
                    .meta
                    .as_ref()
                    .map(|meta| meta.name.clone())
            })
    }

    /// 清掉压缩包条目预览（含解压临时文件），浮层本身保持打开。
    pub(crate) fn clear_archive_entry_preview(&mut self, cx: &mut Context<Self>) {
        if let Some(mut entry) = self.archive_entry.take() {
            entry.discard_temp();
        }
        // 保留 esc_to_list 由 quicklook_escape 自行清；其它入口关闭时一并复位。
        cx.notify();
    }

    /// 关闭条目预览但不触发重绘（调用方随后自行 notify）。
    pub(crate) fn drop_archive_entry_preview(&mut self) {
        if let Some(mut entry) = self.archive_entry.take() {
            entry.discard_temp();
        }
        self.archive_entry_esc_to_list = false;
    }

    /// Esc 的逐层退出：条目 → 全屏 → 浮层。返回 true 表示应关闭浮层。
    pub(crate) fn quicklook_escape(&mut self, cx: &mut Context<Self>) -> bool {
        // 侧栏压缩包点开的条目：浮层只为这一条服务，Esc 直接关浮层。
        // Space 已打开压缩包列表后再点条目：Esc 先回列表，再 Esc 才关浮层。
        if self.archive_entry.is_some() {
            let keep_overlay = self.archive_entry_esc_to_list;
            self.clear_archive_entry_preview(cx);
            self.archive_entry_esc_to_list = false;
            // keep → 留在压缩包列表浮层；否则返回 true 由调用方 close_quicklook。
            return !keep_overlay;
        }
        match crate::archive_entry::escape_action(
            self.quicklook,
            self.quicklook_fullscreen,
            false,
        ) {
            QuickLookEscape::ClearArchiveEntry => false, // 无条目时不应走到
            QuickLookEscape::ExitFullscreen => {
                self.quicklook_fullscreen = false;
                cx.notify();
                false
            }
            QuickLookEscape::CloseOverlay => true,
            QuickLookEscape::DismissPreviewPane => false,
        }
    }

    /// 关闭逻辑状态；浮层窗口观察它后自行移除。
    pub(crate) fn close_quicklook(&mut self, cx: &mut Context<Self>) {
        self.quicklook = false;
        self.quicklook_fullscreen = false;
        self.drop_archive_entry_preview();
        self.quicklook_window = false;
        self.quicklook_shared.open.set(false);
        // 浮层窗口正在关闭自己时不要回调它（实体处于 update 租约中）。
        if let Some(popup) = self.quicklook_popup.take() {
            popup.update(cx, |_, cx| cx.notify());
        }
        if self.quicklook_path.take().is_some() {
            self.request_preview(cx, true);
        }
        cx.notify();
    }

    /// 把已装载的预览内容推到 Space 浮层（窗口内或独立窗口）。
    fn present_quicklook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let width = self.quicklook_view.0;
        let body = self.render_quicklook_body(width, cx);
        let shared = self.quicklook_shared.clone();
        shared.body.replace(Some(body));
        shared.title.replace(self.quicklook_title().unwrap_or_default());
        shared.open.set(true);
        shared.fullscreen.set(false);
        let (material, dark) = self.session.read_with(cx, |s, _| {
            (s.prefs.window_material, s.effective_theme().is_dark())
        });
        shared.material.set(material);
        shared.dark.set(dark);
        if self.quicklook_window {
            if let Some(popup) = self.quicklook_popup.as_ref() {
                popup.update(cx, |_, cx| cx.notify());
            }
            return;
        }
        // 独立亚克力窗口在部分机器上会 fail-fast（ucrtbase 0xc0000409），
        // 默认关闭，设置 FINDX_ACRYLIC_POPUP=1 才启用；否则走窗口内浮层。
        if std::env::var_os("FINDX_ACRYLIC_POPUP").is_none() {
            self.quicklook_window = false;
        } else {
            let main = cx.entity();
            match crate::ui::quicklook_window::open(
                main,
                window.window_handle(),
                shared,
                cx,
            ) {
                Some((_, popup)) => {
                    self.quicklook_window = true;
                    self.quicklook_popup = Some(popup);
                }
                None => self.quicklook_window = false,
            }
        }
    }

    /// 单击文件夹预览里的文件：打开现有 Space 浮层看该文件，不改主列表选中项。
    pub(crate) fn open_quicklook_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let path_str = path.to_string_lossy().into_owned();
        self.quicklook_path = Some(path_str.clone());
        self.quicklook = true;
        self.quicklook_fullscreen = false;
        self.drop_archive_entry_preview();
        self.preview_snippet_view = true;
        eprintln!("[ql] open path={path_str}");
        self.request_preview(cx, true);
        self.present_quicklook(window, cx);
        cx.notify();
    }

    /// 浮层窗口已自行关闭：只清状态，不回调窗口实体。
    pub(crate) fn note_quicklook_closed(&mut self, cx: &mut Context<Self>) {
        self.quicklook = false;
        self.quicklook_fullscreen = false;
        self.drop_archive_entry_preview();
        self.quicklook_window = false;
        self.quicklook_shared.open.set(false);
        if self.quicklook_path.take().is_some() {
            self.request_preview(cx, true);
        }
        cx.notify();
    }

    /// 浮层窗口的内容：临时把预览宽度换成窗口内容宽。
    pub(crate) fn render_quicklook_body(
        &mut self,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let old = self.actual_preview_width;
        self.actual_preview_width = width;
        let element = self.render_single_preview(false, cx);
        self.actual_preview_width = old;
        element
    }
}
