//! PDF 连续页流（类 PPT 预览）的取数与同步：页光栅按需渲染、命中框按页取、页级滚动目标。
//!
//! 渲染在 `ui/main_window_render.rs::pdf_page_view`；纯状态模型在 `crate::pdf_pages`。
//! 这里的方法里**不得**读取 `self.preview` 的 pdf/meta 字段来做关键判断：
//! 预览面板渲染时 `self.preview` 被 `mem::replace` 临时挪走，渲染路径里读它一定是空。

use super::*;

impl MainWindow {
    /// 连续页流布局：(可用宽, 显示页宽, 渲染长边档位)。
    /// 可用宽 = 预览栏宽 - 滚动条条带(14) - 左右留白(12×2)；页宽 = 可用宽 × 缩放（1.0 = 适宽）；
    /// 长边档位按显示尺寸的 1.25 倍向上取档。
    pub(crate) fn pdf_layout(&self) -> (f32, f32, u32) {
        let avail = (self.actual_preview_width - 14. - 24.).max(120.);
        let zoom = self.pdf_pages.zoom.clamp(0.5, 3.0);
        let page_w = (avail * zoom).max(80.);
        let aspect = self
            .pdf_pages
            .slots
            .first()
            .map(|s| s.aspect)
            .unwrap_or(crate::pdf_pages::DEFAULT_ASPECT)
            .max(0.05);
        let long = page_w.max(page_w * aspect);
        let edge = crate::pdf_pages::quantize_edge((long * 1.25).ceil() as u32);
        (avail, page_w, edge)
    }

    /// 设置连续页流缩放（保持当前阅读页在视口顶）：缩放只改布局宽，
    /// 位图档位不够时可见页自动升档重渲染（旧图先顶着）。
    pub(crate) fn pdf_set_zoom(&mut self, zoom: f32, cx: &mut Context<Self>) {
        let z = zoom.clamp(0.5, 3.0);
        if (z - self.pdf_pages.zoom).abs() < 0.005 {
            return;
        }
        let page = self.pdf_pages.top_page;
        self.pdf_pages.zoom = z;
        self.pdf_pages.jump_page(page);
        self.pdf_hscroll.set_offset(point(px(0.), px(0.)));
        cx.notify();
    }

    /// 预览加载完一帧 PDF（`request_preview` 回包）：
    /// 对齐页流状态（换文档才重建槽位），首屏光栅直接入槽，其余页交给可见窗口。
    pub(crate) fn sync_pdf_pages(&mut self, pdf: crate::preview::PdfMeta, path: &str) {
        let aspect = if pdf.width > 1.0 && pdf.height > 1.0 {
            (pdf.height / pdf.width).clamp(0.05, 20.0)
        } else {
            crate::pdf_pages::DEFAULT_ASPECT
        };
        let (_, page_w, _) = self.pdf_layout();
        let entry = self
            .active_workspace_hit()
            .map(|h| h.entry_idx)
            .unwrap_or(0);
        self.pdf_pages
            .reset(path, entry, pdf.count, aspect, pdf.width, page_w);
        if let Some(image) = self.preview.image.clone() {
            // request_preview 已按 options 渲染好这一页（见 preview.rs::pdf_edge）。
            let edge = crate::preview::pdf_edge(&self.preview_options);
            self.pdf_pages
                .insert_image(pdf.page as usize, image, aspect, edge);
        }
    }

    /// 发起一页的异步渲染（worker 子进程 + PNG 解码都在后台线程池）。
    pub(crate) fn request_pdf_page(&mut self, page: u32, edge: u32, cx: &mut Context<Self>) {
        let Some(slot) = self.pdf_pages.slot_mut(page) else {
            return;
        };
        if !crate::pdf_pages::needs_render(slot, edge) {
            return;
        }
        slot.state = crate::pdf_pages::SlotState::Loading;
        slot.edge = edge;
        let path = self.pdf_pages.path.clone();
        let token = self.pdf_pages.token;
        cx.spawn(async move |this, cx| {
            let out = cx
                .background_spawn(async move {
                    let cancel: crate::preview_worker::Cancel =
                        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let req = crate::preview_worker::Request::Pdf {
                        path,
                        page,
                        edge,
                    };
                    match crate::preview_worker::run(req, cancel, crate::preview_worker::HARD_TIMEOUT)
                        .await
                    {
                        Ok(crate::preview_worker::Output::Pdf {
                            png,
                            width,
                            height,
                            ..
                        }) => crate::preview::decode_page_png(&png).map(|img| (img, width, height)),
                        Ok(_) => Err("PDF 引擎返回了意外结果".to_string()),
                        Err(e) => Err(e),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.pdf_pages.token != token {
                    return; // 已换文档：迟到结果作废
                }
                this.pdf_pages.finish_page(page as usize, edge, out);
                cx.notify();
            });
        })
        .detach();
    }

    /// 该 PDF 页在页号表里是否含命中（含命中才值得取框）。
    fn pdf_page_has_hits(&self, page: u32) -> bool {
        let Some((entry, g, pages)) = self.pdf_hit_pages.as_ref() else {
            return false;
        };
        if *g != self.search_gen {
            return false;
        }
        let Some(hit) = self.active_workspace_hit() else {
            return false;
        };
        *entry == hit.entry_idx && pages.contains(&page)
    }

    /// 命中页且本查询的框还没取/没在途 → 发一次 `ContentPdfBoxes`（幂等，可每帧调）。
    pub(crate) fn ensure_pdf_boxes(&mut self, page: u32, cx: &mut Context<Self>) {
        if self.pdf_pages.count == 0 || page >= self.pdf_pages.count {
            return;
        }
        let Some(hit) = self.active_workspace_hit() else {
            return;
        };
        let entry_idx = hit.entry_idx;
        {
            let Some(slot) = self.pdf_pages.slot(page) else {
                return;
            };
            if slot.boxes_gen == Some(self.search_gen) {
                return; // 已有或已请求/在途
            }
            if !self.pdf_page_has_hits(page) {
                return; // 非命中页不用取框
            }
        }
        let path = self.pdf_pages.path.clone();
        self.fetch_pdf_boxes(entry_idx, page, path, cx);
    }

    /// 当前命中的框在 (页号, 本页框序号)：`snippet_window` 对应的页号表项，
    /// 减去该页首个命中序号即本页第几个框（页号表按命中顺序一一对应）。
    pub(crate) fn pdf_active_box(&self) -> Option<(u32, usize)> {
        let (entry, g, pages) = self.pdf_hit_pages.as_ref()?;
        if *g != self.search_gen {
            return None;
        }
        if *entry != self.active_workspace_hit()?.entry_idx {
            return None;
        }
        let page = *pages.get(self.snippet_window)?;
        let first = pages.iter().position(|&p| p == page)?;
        Some((page, self.snippet_window.saturating_sub(first)))
    }

    /// 命中 h 的框在页面里的显示位置（页号, 页内纵向像素）。
    /// 框还没回来返回 None（调用方保留待办，下一帧再试）。
    pub(crate) fn pdf_box_target(&self, h: usize) -> Option<(u32, f32)> {
        let (entry, g, pages) = self.pdf_hit_pages.as_ref()?;
        if *g != self.search_gen {
            return None;
        }
        if *entry != self.active_workspace_hit()?.entry_idx {
            return None;
        }
        let page = *pages.get(h)?;
        let slot = self.pdf_pages.slot(page)?;
        if slot.boxes_gen != Some(self.search_gen) {
            return None;
        }
        let boxes = slot.boxes.as_ref()?;
        let first = pages.iter().position(|&p| p == page)?;
        let r = boxes.get(h.saturating_sub(first))?;
        let page_w = self.pdf_pages.layout_w.max(1.0);
        let page_w_pt = if slot.boxes_page.0 > 1.0 {
            slot.boxes_page.0
        } else {
            self.pdf_pages.base_w.max(1.0)
        };
        let scale = page_w / page_w_pt;
        let y = ((r[1] + r[3]) * 0.5) * scale; // 框纵向中点
        Some((page, y))
    }
}
