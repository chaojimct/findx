//! Space 快速预览里的压缩包条目状态。
//!
//! 条目预览必须独立于 \`MainWindow.preview_file\` / 工作区命中：浮层里没有
//! 搜索命中可以解析，借用正式预览的命中状态只会得到一张空白卡。这里只持有
//! 条目自身的信息（条目路径、标题、解压出的临时文件、预览状态）。
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::RenderImage;

use crate::preview::{PreviewKind, PreviewState};

/// 条目预览当前处于哪个阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveEntryKind {
    Loading,
    Text,
    Image,
    Pdf,
    /// PDF 以外的文档管线结果（docx/xlsx/pptx/rtf 等，通常为文本摘录）。
    Document,
    Unsupported,
    Error,
}

impl ArchiveEntryKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Loading => "读取中",
            Self::Text => "文本",
            Self::Image => "图片",
            Self::Pdf => "PDF",
            Self::Document => "文档",
            Self::Unsupported => "暂不支持",
            Self::Error => "无法预览",
        }
    }
}

/// 后台读取/解压条目后交给 UI 线程的内容。
pub enum ArchiveEntryContent {
    Text(String),
    Image {
        image: Arc<RenderImage>,
        width: u32,
        height: u32,
    },
    /// 已经解压到临时文件并走完正式预览管线的结果。
    Document {
        preview: PreviewState,
        temp_path: PathBuf,
    },
    /// 没有可渲染内容（加密、二进制、读取失败等）。
    Message {
        text: String,
        unsupported: bool,
    },
}

/// 一个正在浮层中预览的压缩包条目。
pub struct ArchiveEntryPreview {
    /// 压缩包内路径（条目身份）。
    pub entry_path: String,
    /// 浮层标题（条目名）。
    pub title: String,
    pub kind: ArchiveEntryKind,
    /// PDF/Office 条目解压出的临时文件；清理条目时删除。
    pub temp_path: Option<PathBuf>,
    /// 内容渲染状态；条目预览与右侧面板共用同一条渲染链。
    pub preview: PreviewState,
    /// 打开代次：后台结果回来时用于丢弃过期条目。
    pub generation: u64,
    /// PDF 翻页代次：连续翻页时只接受最后一次请求的页面。
    pub page_gen: u64,
}

impl ArchiveEntryPreview {
    pub fn loading(
        entry_path: impl Into<String>,
        title: impl Into<String>,
        generation: u64,
    ) -> Self {
        let mut preview = PreviewState::empty();
        preview.kind = PreviewKind::Loading;
        preview.message = Some("正在读取条目…".into());
        Self {
            entry_path: entry_path.into(),
            title: title.into(),
            kind: ArchiveEntryKind::Loading,
            temp_path: None,
            preview,
            generation,
            page_gen: 0,
        }
    }

    /// 后台结果是否仍属于当前条目（用户在结果回来前已切走则拒绝）。
    pub fn accepts(&self, generation: u64, entry_path: &str) -> bool {
        self.generation == generation && self.entry_path == entry_path
    }

    /// 当前条目是否是可翻页的 PDF：返回 (当前页, 总页数)。
    pub fn pdf_pages(&self) -> Option<(u32, u32)> {
        if self.kind != ArchiveEntryKind::Pdf {
            return None;
        }
        self.preview.pdf.map(|pdf| (pdf.page, pdf.count))
    }

    /// 开始一次翻页请求，返回该请求的代次。
    pub fn begin_page_request(&mut self) -> u64 {
        self.page_gen = self.page_gen.wrapping_add(1);
        self.page_gen
    }

    /// 翻页结果是否仍属于当前条目、且是最新一次翻页。
    pub fn accepts_page(&self, page_gen: u64, generation: u64, entry_path: &str) -> bool {
        self.page_gen == page_gen && self.accepts(generation, entry_path)
    }

    pub fn apply(&mut self, content: ArchiveEntryContent) {
        match content {
            ArchiveEntryContent::Text(text) => {
                let mut preview = PreviewState::empty();
                preview.kind = PreviewKind::Text;
                preview.text = Some(text);
                preview.text_encoding = Some("压缩包内文本条目".into());
                self.kind = ArchiveEntryKind::Text;
                self.preview = preview;
            }
            ArchiveEntryContent::Image {
                image,
                width,
                height,
            } => {
                let mut preview = PreviewState::empty();
                preview.kind = PreviewKind::Image;
                preview.image = Some(image);
                preview.image_width = width;
                preview.image_height = height;
                self.kind = ArchiveEntryKind::Image;
                self.preview = preview;
            }
            ArchiveEntryContent::Document { preview, temp_path } => {
                self.kind = match preview.kind {
                    PreviewKind::Image if preview.pdf.is_some() => ArchiveEntryKind::Pdf,
                    PreviewKind::Image => ArchiveEntryKind::Image,
                    PreviewKind::Text => ArchiveEntryKind::Text,
                    PreviewKind::Unsupported => ArchiveEntryKind::Unsupported,
                    PreviewKind::Error => ArchiveEntryKind::Error,
                    _ => ArchiveEntryKind::Document,
                };
                self.temp_path = Some(temp_path);
                self.preview = preview;
            }
            ArchiveEntryContent::Message { text, unsupported } => {
                let mut preview = PreviewState::empty();
                preview.kind = if unsupported {
                    PreviewKind::Unsupported
                } else {
                    PreviewKind::Error
                };
                preview.message = Some(text);
                self.kind = if unsupported {
                    ArchiveEntryKind::Unsupported
                } else {
                    ArchiveEntryKind::Error
                };
                self.preview = preview;
            }
        }
    }

    /// 删除解压出的临时文件（关闭条目/关闭浮层时调用）。
    pub fn discard_temp(&mut self) {
        if let Some(path) = self.temp_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// PDF 页码步进：首/末页夹紧，空文档保持 0。
pub fn pdf_page_step(page: u32, count: u32, delta: i64) -> u32 {
    if count == 0 {
        return 0;
    }
    let last = count as i64 - 1;
    (page.min(last as u32) as i64 + delta).clamp(0, last) as u32
}

/// Esc 应该作用于哪一层（从最内层开始）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuickLookEscape {
    /// 只清条目预览，回到压缩包列表。
    ClearArchiveEntry,
    /// 退出全屏，浮层仍打开。
    ExitFullscreen,
    /// 关闭浮层。
    CloseOverlay,
    /// 浮层没开时收起右侧预览面板。
    DismissPreviewPane,
}

/// 纯状态机：条目 → 全屏 → 浮层 → 面板，逐层退出。
pub fn escape_action(quicklook: bool, fullscreen: bool, archive_entry: bool) -> QuickLookEscape {
    if archive_entry {
        QuickLookEscape::ClearArchiveEntry
    } else if quicklook && fullscreen {
        QuickLookEscape::ExitFullscreen
    } else if quicklook {
        QuickLookEscape::CloseOverlay
    } else {
        QuickLookEscape::DismissPreviewPane
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::{PdfMeta, PreviewState};

    fn unique_temp_file(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "findx-archive-entry-{tag}-{}-{nanos}.txt",
            std::process::id()
        ));
        std::fs::write(&path, b"temp").expect("write temp");
        path
    }

    #[test]
    fn escape_walks_entry_then_overlay() {
        assert_eq!(
            escape_action(true, false, true),
            QuickLookEscape::ClearArchiveEntry
        );
        assert_eq!(
            escape_action(false, false, true),
            QuickLookEscape::ClearArchiveEntry
        );
        assert_eq!(
            escape_action(true, true, false),
            QuickLookEscape::ExitFullscreen
        );
        assert_eq!(
            escape_action(true, false, false),
            QuickLookEscape::CloseOverlay
        );
        assert_eq!(
            escape_action(false, false, false),
            QuickLookEscape::DismissPreviewPane
        );
    }

    #[test]
    fn stale_generation_is_rejected() {
        let entry = ArchiveEntryPreview::loading("a/b.pdf", "b.pdf", 7);
        assert!(entry.accepts(7, "a/b.pdf"));
        assert!(!entry.accepts(8, "a/b.pdf"));
        assert!(!entry.accepts(7, "a/other.pdf"));
    }

    #[test]
    fn text_transition_replaces_loading_state() {
        let mut entry = ArchiveEntryPreview::loading("a/readme.md", "readme.md", 1);
        assert_eq!(entry.kind, ArchiveEntryKind::Loading);
        entry.apply(ArchiveEntryContent::Text("# hi".into()));
        assert_eq!(entry.kind, ArchiveEntryKind::Text);
        assert_eq!(entry.preview.kind, PreviewKind::Text);
        assert_eq!(entry.preview.text.as_deref(), Some("# hi"));
        assert!(entry.temp_path.is_none());
    }

    #[test]
    fn document_transition_records_temp_and_pdf_kind() {
        let mut entry = ArchiveEntryPreview::loading("a/doc.pdf", "doc.pdf", 2);
        let mut preview = PreviewState::empty();
        preview.kind = PreviewKind::Image;
        preview.pdf = Some(PdfMeta {
            page: 0,
            count: 3,
            width: 800.0,
            height: 1000.0,
        });
        let path = unique_temp_file("pdf");
        entry.apply(ArchiveEntryContent::Document {
            preview,
            temp_path: path.clone(),
        });
        assert_eq!(entry.kind, ArchiveEntryKind::Pdf);
        assert_eq!(entry.temp_path.as_deref(), Some(path.as_path()));
        // 清理条目必须真的删掉临时文件。
        entry.discard_temp();
        assert!(entry.temp_path.is_none());
        assert!(!path.exists(), "temp file must be deleted");
    }

    #[test]
    fn pdf_page_step_clamps_at_first_and_last_page() {
        // 首页再向前 / 末页再向后都停在边界。
        assert_eq!(pdf_page_step(0, 5, -1), 0);
        assert_eq!(pdf_page_step(4, 5, 1), 4);
        // 正常步进。
        assert_eq!(pdf_page_step(2, 5, 1), 3);
        assert_eq!(pdf_page_step(2, 5, -1), 1);
        // 单页文档两边都不动。
        assert_eq!(pdf_page_step(0, 1, -1), 0);
        assert_eq!(pdf_page_step(0, 1, 1), 0);
        // 没有页面（解析中/失败）保持 0，且超界页码先夹紧。
        assert_eq!(pdf_page_step(0, 0, 1), 0);
        assert_eq!(pdf_page_step(99, 5, 0), 4);
    }

    #[test]
    fn pdf_pages_only_exposed_for_pdf_entries() {
        let mut entry = ArchiveEntryPreview::loading("a/doc.pdf", "doc.pdf", 12);
        assert!(entry.pdf_pages().is_none());
        let mut preview = PreviewState::empty();
        preview.kind = PreviewKind::Image;
        preview.pdf = Some(PdfMeta {
            page: 0,
            count: 4,
            width: 800.0,
            height: 1000.0,
        });
        let path = unique_temp_file("pdf-pages");
        entry.apply(ArchiveEntryContent::Document {
            preview,
            temp_path: path.clone(),
        });
        assert_eq!(entry.pdf_pages(), Some((0, 4)));
        // 翻页代次单调递增，旧请求不再被接受。
        let first = entry.begin_page_request();
        let second = entry.begin_page_request();
        assert!(entry.accepts_page(second, 12, "a/doc.pdf"));
        assert!(!entry.accepts_page(first, 12, "a/doc.pdf"));
        entry.discard_temp();
    }

    #[test]
    fn unsupported_message_keeps_no_temp_file() {
        let mut entry = ArchiveEntryPreview::loading("a/blob.bin", "blob.bin", 3);
        entry.apply(ArchiveEntryContent::Message {
            text: "此条目的格式暂不支持预览".into(),
            unsupported: true,
        });
        assert_eq!(entry.kind, ArchiveEntryKind::Unsupported);
        assert_eq!(entry.preview.kind, PreviewKind::Unsupported);
        assert!(entry.temp_path.is_none());
    }
}
