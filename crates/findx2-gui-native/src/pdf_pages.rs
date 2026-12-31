//! PDF 连续滚动页流（类 PPT 预览）：所有页自上而下堆叠成虚拟列表，只渲染可见窗口。
//!
//! 与旧的「单页光栅 + 首/上/下/末页翻页」不同，页面在视觉上是一份连续文档：
//! - 每页一张卡片：宽 = 预览栏可用宽 × 缩放，高按页面 pt 比例；
//! - 页面光栅按可见窗口异步渲染（`preview_worker::Request::Pdf`，一页一个 worker 子进程）；
//! - 只保留视口附近的解码位图（窗口外释放，滚回来时用 worker 的 PNG 缓存秒回）；
//! - 命中框按页异步取（`ContentPdfBoxes`），只对已知含命中的页发请求。
//!
//! 这里只放纯状态与纯逻辑（方便单测）；与窗口相关的取数/渲染在
//! `ui/main_window_pdf.rs`（取数）和 `ui/main_window_render.rs`（渲染）。

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::RenderImage;

use crate::pdf_text::{PdfChar, PdfSel};
use crate::preview_worker::PdfTextLineWire;

/// 页卡片之间的间距（px）；作为 item 的底部内边距，所以 item 顶 == 页顶。
pub const PAGE_GAP: f32 = 10.0;
/// 默认页高宽比（A4 竖版）：首帧还没拿到真实页尺寸前先用它占位。
pub const DEFAULT_ASPECT: f32 = 1.4142;
/// 页面光栅的长边分档：面板宽度/缩放变化时只在跨档才重渲染，
/// 避免拖动分隔条时每一帧都重新光栅化（worker 侧还有 3s 硬超时）。
pub const EDGE_LEVELS: [u32; 5] = [640, 960, 1280, 1600, 2048];

/// 把「想要的长边像素」归到档位（向上取，保证不低于请求）。
pub fn quantize_edge(desired: u32) -> u32 {
    EDGE_LEVELS
        .iter()
        .copied()
        .find(|&e| e >= desired)
        .unwrap_or(EDGE_LEVELS[EDGE_LEVELS.len() - 1])
}

/// 页槽的渲染状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotState {
    /// 没有位图、也没有在途请求（首帧 / 已被回收）。
    Empty,
    /// 有一页在途渲染（`edge` 记在途请求的长边）。
    Loading,
    /// 位图就绪（`edge` 记位图的长边）。
    Ready,
    /// 渲染失败（滚出窗口后回收成 Empty，滚回来会重试）。
    Failed,
}

/// 一页的槽位。
pub struct PdfSlot {
    /// 已解码的页面光栅（Arc 共享给渲染快照）。
    pub image: Option<Arc<RenderImage>>,
    /// 页高宽比（pt 高 / pt 宽）。
    pub aspect: f32,
    /// 当前位图 / 在途请求的长边分辨率。
    pub edge: u32,
    pub state: SlotState,
    /// 本页命中框（pt 坐标，左上原点）。
    pub boxes: Option<Rc<Vec<[f32; 4]>>>,
    /// 命中框对应的页尺寸（pt）。
    pub boxes_page: (f32, f32),
    /// 框对应的 search_gen（None = 还没取过；Some = 已有或在途）。
    pub boxes_gen: Option<u64>,
    /// 本页文本层（选区用，归一化字格；随页图一起回收）。
    pub text: Option<Rc<Vec<PdfChar>>>,
}

impl PdfSlot {
    fn new(aspect: f32) -> Self {
        Self {
            image: None,
            aspect: if aspect > 0.05 { aspect } else { DEFAULT_ASPECT },
            edge: 0,
            state: SlotState::Empty,
            boxes: None,
            boxes_page: (0.0, 0.0),
            boxes_gen: None,
            text: None,
        }
    }
}

/// 待应用的滚动目标：把 `page` 页顶（或页内 `offset` 像素处）滚到视口顶。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PdfScrollTarget {
    pub page: u32,
    /// 页内纵向像素偏移（0 = 页顶）。
    pub offset: Option<f32>,
}

/// 一帧渲染快照（列表 item 闭包只读这份，不借用 MainWindow）。
pub struct PdfFlowItem {
    pub w: f32,
    pub h: f32,
    pub image: Option<Arc<RenderImage>>,
    pub boxes: Option<Rc<Vec<[f32; 4]>>>,
    pub boxes_page: (f32, f32),
    /// 本页里当前命中的框序号（橙框）。
    pub active: Option<usize>,
    pub failed: bool,
    /// 本页文字选区的高亮带（归一化 `[x0, y0, x1, y1]`；未选中为空）。
    pub sel_runs: Rc<Vec<[f32; 4]>>,
}

/// PDF 连续页流状态（挂在 MainWindow 上）。
pub struct PdfPages {
    /// 文档代：reset 时自增；异步结果回来按它验票，旧文档的迟到结果直接丢弃。
    pub token: u64,
    pub path: String,
    pub entry: u32,
    pub count: u32,
    /// 第 0 页 pt 宽（「100% 原始大小」的基准）。
    pub base_w: f32,
    pub slots: Vec<PdfSlot>,
    pub list: gpui_kit::ListState,
    /// 缩放倍数：相对「适宽」的倍率（1.0 = 适宽）。范围 0.5..=3.0。
    pub zoom: f32,
    pub scroll_to: Option<PdfScrollTarget>,
    /// 最近一帧的可见窗口 [lo, hi) 与首可见页（0 基，工具栏页码用）。
    pub view: (usize, usize),
    pub top_page: u32,
    /// 最近一帧的显示页宽（px）与渲染长边档位。
    pub layout_w: f32,
    pub edge: u32,
    /// gpui list 的「统一高度提示」是否已补过（首次布局/改宽会把 hint 清成 0）。
    pub hint_restored: bool,
    /// 补提示时的显示页宽：宽度变了要重新补。
    pub hint_w: f32,
    /// 每页卡片的窗口坐标 `[x, y, w, h]`（渲染时由 canvas 记录）：
    /// 鼠标事件是窗口坐标，靠它换算成页面归一化坐标做落点吸附。
    pub bounds: Vec<Option<[f32; 4]>>,
    /// 页流视口（工具栏以下、滚动区）的窗口坐标 `[x, y, w, h]`：
    /// 只有落在视口内的点才算命中页面（页卡被滚出视口/压在工具栏下的部分不算）。
    pub view_bounds: Option<[f32; 4]>,
    /// 当前 PDF 页内文字选区（一次只可能在一页内）。
    pub sel: Option<PdfSel>,
}

impl PdfPages {
    pub fn new() -> Self {
        Self {
            token: 0,
            path: String::new(),
            entry: 0,
            count: 0,
            base_w: 595.0,
            slots: Vec::new(),
            list: gpui_kit::ListState::new(0, gpui_kit::ListAlignment::Top, gpui_kit::px(PAGE_GAP)),
            zoom: 1.0,
            scroll_to: None,
            view: (0, 0),
            top_page: 0,
            layout_w: 0.0,
            edge: 0,
            hint_restored: false,
            hint_w: 0.0,
            bounds: Vec::new(),
            view_bounds: None,
            sel: None,
        }
    }

    pub fn is_fit(&self) -> bool {
        (self.zoom - 1.0).abs() < 0.02
    }

    pub fn slot(&self, ix: u32) -> Option<&PdfSlot> {
        self.slots.get(ix as usize)
    }

    pub fn slot_mut(&mut self, ix: u32) -> Option<&mut PdfSlot> {
        self.slots.get_mut(ix as usize)
    }

    /// 记录一次「滚到某页」的目标（页顶）。
    pub fn jump_page(&mut self, page: u32) {
        self.scroll_to = Some(PdfScrollTarget {
            page,
            offset: None,
        });
    }

    /// 换文档（路径或页数变了）：重建槽位与列表，旧页图全部释放。
    /// 同一文档重载（同 path 同页数）保留已渲染的页图，不清空。
    pub fn reset(
        &mut self,
        path: &str,
        entry: u32,
        count: u32,
        aspect: f32,
        base_w: f32,
        page_w: f32,
    ) {
        let same = self.path == path && self.count == count;
        if !same {
            self.token = self.token.wrapping_add(1);
            self.path = path.to_string();
            self.count = count;
            self.slots = (0..count as usize)
                .map(|_| PdfSlot::new(aspect))
                .collect();
            self.bounds = vec![None; count as usize];
            self.sel = None;
            self.view = (0, 0);
            self.top_page = 0;
            self.scroll_to = None;
            let hint = (page_w.max(1.0) * aspect.max(0.05) + PAGE_GAP).max(1.0);
            self.list
                .reset_with_uniform_height(count as usize, gpui_kit::px(hint));
            self.hint_w = page_w;
            self.hint_restored = false;
        }
        self.entry = entry;
        if base_w > 1.0 {
            self.base_w = base_w;
        }
    }

    /// 首屏页图（request_preview 已渲染的那页）直接入槽，避免重复渲染。
    /// `lines` 是同一页的文本层（选区用）。
    pub fn insert_image(
        &mut self,
        ix: usize,
        image: Arc<RenderImage>,
        aspect: f32,
        edge: u32,
        lines: &[PdfTextLineWire],
    ) {
        if let Some(slot) = self.slots.get_mut(ix) {
            slot.image = Some(image);
            if aspect > 0.05 {
                slot.aspect = aspect;
            }
            slot.edge = edge;
            slot.state = SlotState::Ready;
            slot.text = Some(Rc::new(crate::pdf_text::flatten(lines)));
        }
    }

    /// 一页的异步渲染结果落地。
    pub fn finish_page(
        &mut self,
        ix: usize,
        edge: u32,
        result: Result<(Arc<RenderImage>, f32, f32, Vec<PdfTextLineWire>), String>,
    ) {
        let Some(slot) = self.slots.get_mut(ix) else {
            return;
        };
        match result {
            Ok((image, w, h, lines)) => {
                slot.image = Some(image);
                if w > 1.0 && h > 1.0 {
                    slot.aspect = (h / w).clamp(0.05, 20.0);
                }
                slot.edge = edge;
                slot.state = SlotState::Ready;
                slot.text = Some(Rc::new(crate::pdf_text::flatten(&lines)));
                // 同一页文本层换新（升档重渲染）：旧选区下标可能越界/错位，清掉。
                if self.sel.is_some_and(|s| s.page as usize == ix) {
                    self.sel = None;
                }
            }
            Err(_) => {
                // 已有旧图（升档重渲染失败）就继续用旧图，没有才标失败。
                if slot.image.is_none() {
                    slot.state = SlotState::Failed;
                } else {
                    slot.state = SlotState::Ready;
                }
            }
        }
    }

    /// 写入一页的命中框。
    pub fn set_boxes(
        &mut self,
        page: u32,
        rects: Vec<[f32; 4]>,
        page_size: (f32, f32),
        search_gen: u64,
    ) {
        if let Some(slot) = self.slots.get_mut(page as usize) {
            slot.boxes = Some(Rc::new(rects));
            slot.boxes_page = page_size;
            slot.boxes_gen = Some(search_gen);
        }
    }

    /// 回收视口窗口 [lo, hi) 之外的页图 / 文本层 / 失败标记（长边 1600 的页约 7MB）。
    pub fn evict_outside(&mut self, lo: usize, hi: usize) {
        for (ix, slot) in self.slots.iter_mut().enumerate() {
            if ix >= lo && ix < hi {
                continue;
            }
            slot.text = None;
            if slot.state == SlotState::Ready && slot.image.is_some() {
                slot.image = None;
                slot.state = SlotState::Empty;
            } else if slot.state == SlotState::Failed {
                slot.state = SlotState::Empty;
            }
        }
        // 选区所在页被回收：清掉选区，避免「看不见的选区」抢走 Ctrl+C。
        if let Some(sel) = self.sel {
            let ix = sel.page as usize;
            if ix < lo || ix >= hi {
                self.sel = None;
            }
        }
    }

    /// 当前选区文本（选区页没有文本层 / 选区为空时 None）。
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.sel?;
        let chars = self.slots.get(sel.page as usize)?.text.as_ref()?;
        let text = crate::pdf_text::selection_text(chars, sel.anchor, sel.focus);
        (!text.trim().is_empty()).then_some(text)
    }
}

impl Default for PdfPages {
    fn default() -> Self {
        Self::new()
    }
}

/// 该页现在要不要发起渲染。
pub fn needs_render(slot: &PdfSlot, edge: u32) -> bool {
    match slot.state {
        SlotState::Empty => true,
        SlotState::Loading => false,
        SlotState::Failed => false,
        // 图已就绪但分辨率比当前档位低（放大/拉宽面板）：升档重渲染，旧图先顶着。
        SlotState::Ready => slot.edge < edge,
    }
}

/// 可见窗口 [lo, hi)：首可见页 `top`、页内已滚过 `off` 像素、视口高 `vp_h`，
/// 四周各多算一页（提前量）。还没布局（vp_h <= 1）时先给前两页。
pub fn visible_window(
    count: usize,
    top: usize,
    off: f32,
    vp_h: f32,
    page_height: impl Fn(usize) -> f32,
) -> (usize, usize) {
    if count == 0 {
        return (0, 0);
    }
    let top = top.min(count - 1);
    let lo = top.saturating_sub(1);
    let mut end = top;
    if vp_h <= 1.0 {
        end = (top + 2).min(count);
    } else {
        let mut acc = -off.max(0.0);
        while end < count && acc < vp_h {
            acc += page_height(end).max(1.0);
            end += 1;
        }
        if end == top {
            end = (top + 1).min(count);
        }
    }
    let hi = (end + 1).min(count);
    (lo, hi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_quantizes_up_to_a_level() {
        assert_eq!(quantize_edge(1), 640);
        assert_eq!(quantize_edge(640), 640);
        assert_eq!(quantize_edge(641), 960);
        assert_eq!(quantize_edge(1601), 2048);
        assert_eq!(quantize_edge(9999), 2048);
    }

    #[test]
    fn visible_window_covers_viewport_with_margin() {
        let h = |_ix: usize| 1000.0;
        // 视口 1500 高、在顶：能看到第 0、1 页 → end=2，hi=3（+1 提前量）
        assert_eq!(visible_window(10, 0, 0.0, 1500.0, h), (0, 3));
        // 第 4 页中部：lo=3，从 4 开始能看到 4、5 → end=6，hi=7
        assert_eq!(visible_window(10, 4, 400.0, 1500.0, h), (3, 7));
        // 还没布局：首帧给 0..3
        assert_eq!(visible_window(10, 0, 0.0, 0.0, h), (0, 3));
        // 空文档
        assert_eq!(visible_window(0, 0, 0.0, 1500.0, h), (0, 0));
        // 末尾不越界
        assert_eq!(visible_window(3, 2, 0.0, 5000.0, h), (1, 3));
    }

    #[test]
    fn needs_render_tracks_state_and_edge() {
        let mut s = PdfSlot::new(1.5);
        assert!(needs_render(&s, 960));
        s.state = SlotState::Loading;
        s.edge = 960;
        assert!(!needs_render(&s, 1280), "在途请求不重复发");
        s.state = SlotState::Ready;
        s.edge = 960;
        assert!(!needs_render(&s, 960));
        assert!(needs_render(&s, 1280), "升档要重渲染");
        assert!(!needs_render(&s, 640), "降档沿用更清晰的旧图");
        s.state = SlotState::Failed;
        assert!(!needs_render(&s, 960));
    }

    #[test]
    fn finish_page_and_evict() {
        let mut pages = PdfPages::new();
        pages.reset("a.pdf", 7, 3, 1.41, 595.0, 400.0);
        assert_eq!(pages.slots.len(), 3);
        let img = Arc::new(RenderImage::new(Vec::new()));
        pages.finish_page(1, 960, Ok((img.clone(), 595.0, 842.0, Vec::new())));
        assert_eq!(pages.slots[1].state, SlotState::Ready);
        assert!((pages.slots[1].aspect - 842.0 / 595.0).abs() < 1e-4);
        // 失败不覆盖已有位图
        pages.finish_page(1, 1280, Err("boom".into()));
        assert_eq!(pages.slots[1].state, SlotState::Ready);
        assert!(pages.slots[1].image.is_some());
        // 失败且无位图 → Failed
        pages.finish_page(2, 960, Err("boom".into()));
        assert_eq!(pages.slots[2].state, SlotState::Failed);
        // 回收窗口外：位图释放，滚回来能重新渲染
        pages.evict_outside(1, 2);
        assert!(pages.slots[0].state == SlotState::Empty);
        assert_eq!(pages.slots[2].state, SlotState::Empty);
        assert_eq!(pages.slots[1].state, SlotState::Ready);
        assert!(needs_render(&pages.slots[0], 960));
        // 换文档：token 变、槽位重建
        let t0 = pages.token;
        pages.reset("b.pdf", 8, 2, 1.41, 595.0, 400.0);
        assert_ne!(pages.token, t0);
        assert_eq!(pages.slots.len(), 2);
        assert_eq!(pages.bounds.len(), 2);
        assert!(pages.slots.iter().all(|s| s.state == SlotState::Empty));
        // 同文档重载：保留已渲染页图
        pages.finish_page(0, 960, Ok((img, 595.0, 842.0, Vec::new())));
        let t1 = pages.token;
        pages.reset("b.pdf", 8, 2, 1.41, 595.0, 400.0);
        assert_eq!(pages.token, t1);
        assert!(pages.slots[0].image.is_some());
    }

    #[test]
    fn text_layer_and_selection_follow_page_lifecycle() {
        use crate::preview_worker::{PdfTextLineWire, PdfTextWordWire};
        let mut pages = PdfPages::new();
        pages.reset("a.pdf", 1, 3, 1.41, 595.0, 400.0);
        let img = Arc::new(RenderImage::new(Vec::new()));
        let lines = vec![PdfTextLineWire {
            t: "你好世界".into(),
            x: 0.1,
            y: 0.1,
            w: 0.4,
            h: 0.04,
            words: vec![
                PdfTextWordWire { t: "你".into(), x: 0.1, y: 0.1, w: 0.1, h: 0.04 },
                PdfTextWordWire { t: "好".into(), x: 0.2, y: 0.1, w: 0.1, h: 0.04 },
                PdfTextWordWire { t: "世".into(), x: 0.3, y: 0.1, w: 0.1, h: 0.04 },
                PdfTextWordWire { t: "界".into(), x: 0.4, y: 0.1, w: 0.1, h: 0.04 },
            ],
        }];
        pages.insert_image(0, img.clone(), 1.41, 960, &lines);
        let chars = pages.slots[0].text.clone().expect("文本层随首屏页图入槽");
        assert_eq!(chars.len(), 4);
        // 拖选「好世」：锚点 1 → 焦点 2
        pages.sel = Some(PdfSel { page: 0, anchor: 1, focus: 2, dragging: false });
        assert_eq!(pages.selected_text().as_deref(), Some("好世"));
        // 升档重渲染落地 → 文本层刷新，旧选区清掉
        pages.finish_page(0, 1280, Ok((img.clone(), 595.0, 842.0, lines.clone())));
        assert!(pages.sel.is_none());
        assert_eq!(pages.selected_text(), None);
        // 重新选区后把页滚出窗口：文本层/选区一起回收
        pages.sel = Some(PdfSel { page: 0, anchor: 0, focus: 3, dragging: false });
        assert_eq!(pages.selected_text().as_deref(), Some("你好世界"));
        pages.evict_outside(1, 3);
        assert!(pages.slots[0].text.is_none());
        assert!(pages.sel.is_none());
        assert_eq!(pages.selected_text(), None);
    }
}
