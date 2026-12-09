//! End-to-end tests run the actual GUI executable's isolated document-worker entry.
use findx2_gui_native::preview_worker::{Output, Request};
use std::{
    io::Write,
    process::{Command, Stdio},
};
fn fixture(name: &str) -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
        .to_string_lossy()
        .into_owned()
}
fn worker(req: Request) -> Result<Output, String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_findx2-gui-native"))
        .arg("--document-preview-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut input = child.stdin.take().unwrap();
        input.write_all(&serde_json::to_vec(&req).unwrap()).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    findx2_gui_native::preview_worker::decode_response(&output.stdout)
}
#[cfg(windows)]
#[test]
fn multi_page_pdf_has_distinct_pages_and_clamps_out_of_range() {
    let mut pages = Vec::new();
    for page in [0, 1, 2, 99] {
        let out = worker(Request::Pdf {
            path: fixture("findx-public-three-pages.pdf"),
            page,
            edge: 700,
        })
        .unwrap();
        match out {
            Output::Pdf {
                png,
                count,
                width,
                height,
            } => {
                assert_eq!(count, 3);
                // 尺寸由 `edge` 与页面宽高比决定，不是固定 560x960。
                // edge=700 下 A4 比例（√2）→ 约 420x720（已按像素对齐）。
                assert!(
                    (width - 420.).abs() < 1. && (height - 720.).abs() < 1.,
                    "edge=700 下应约 420x720，实际 {width}x{height}"
                );
                assert!(png.starts_with(b"\x89PNG"));
                pages.push(png);
            }
            _ => panic!("not PDF"),
        }
    }
    assert_ne!(pages[0], pages[1]);
    assert_ne!(pages[1], pages[2]);
    assert_eq!(pages[2], pages[3]);
}
#[test]
fn rtf_text_fallback_still_useful() {
    // RTF 没有结构化模型，文本摘录是唯一路径 —— 这条必须继续可用。
    let Output::Text(text) = worker(Request::Text {
        path: fixture("findx-public-layout.rtf"),
        ext: "rtf".into(),
    })
    .unwrap()
    else {
        panic!("not text")
    };
    assert!(text.len() > 20);
}

#[test]
fn ooxml_is_no_longer_handled_by_text_fallback() {
    // 做减法后的契约：docx/xlsx/pptx 只走结构化模型（xdoc-model），
    // 文本摘录层必须**明确报错**，而不是给出第二套解析结果。
    // 双实现会让同一文件出现两份文本 → 「预览看得到、搜索搜不到」。
    for (ext, name) in [
        ("docx", "findx-public-layout.docx"),
        ("xlsx", "findx-public-layout.xlsx"),
    ] {
        let err = worker(Request::Text {
            path: fixture(name),
            ext: ext.into(),
        })
        .unwrap_err();
        assert!(
            err.contains("结构化解析"),
            "{ext} 的文本摘录应指出正确路径，实际: {err}"
        );
    }
}

#[test]
fn ooxml_structured_parsers_still_cover_the_fixtures() {
    // 摘录层删掉后，结构化模型必须确实接住了这些格式（覆盖没退化）。
    for (ext, name) in [
        ("docx", "findx-public-layout.docx"),
        ("xlsx", "findx-public-layout.xlsx"),
    ] {
        let path = std::path::PathBuf::from(fixture(name));
        let parsed = xdoc_model::parse_structured(&path)
            .unwrap_or_else(|| panic!("{ext} 应能被结构化解析"));
        match parsed {
            xdoc_model::ParsedDoc::Docx(doc) => assert!(!doc.plain.is_empty()),
            xdoc_model::ParsedDoc::Xlsx(wb) => assert!(!wb.sheets.is_empty()),
            other => panic!("{ext} 解析成了意外类型: {other:?}"),
        }
    }
}
#[test]
fn malformed_and_oversized_input_fail_calmly() {
    let dir = std::env::temp_dir().join(format!("findx-document-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bad = dir.join("bad.docx");
    std::fs::write(&bad, b"not ZIP").unwrap();
    assert!(
        worker(Request::Text {
            path: bad.to_string_lossy().into_owned(),
            ext: "docx".into()
        })
        .is_err()
    );
    #[cfg(windows)]
    {
        // 注意：`32 MiB` 是**输出**上限（防止 worker 返回超大 PNG 撑爆管道），
        // 不是输入文件上限。输入是 33 MB 的空文件 → PDF 解析失败，
        // 只要**平静报错**即可，不 panic、不挂死。
        let pdf = dir.join("large.pdf");
        let file = std::fs::File::create(&pdf).unwrap();
        file.set_len(33 * 1024 * 1024).unwrap();
        drop(file);
        let result = worker(Request::Pdf {
            path: pdf.to_string_lossy().into_owned(),
            page: 0,
            edge: 700,
        });
        assert!(result.is_err(), "33MB 非 PDF 应平静报错");
        let msg = result.unwrap_err();
        assert!(!msg.is_empty(), "错误信息不应为空");
        std::fs::write(&pdf, b"%PDF-1.7\ncorrupt\n").unwrap();
        assert!(
            worker(Request::Pdf {
                path: pdf.to_string_lossy().into_owned(),
                page: 0,
                edge: 700
            })
            .is_err()
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(windows)]
#[test]
fn pdf_stream_handles_long_chinese_extended_and_mixed_paths_without_mutating_source() {
    let root =
        std::env::temp_dir().join(format!("findx-pdf-path-regression-{}", std::process::id()));
    let dir = root
        .join("WPS Cloud Files/.282634911/cachedata/D9302413A59146BFBA2D38F810FCE024")
        .join("公开路径回归测试目录".repeat(8));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("{}公开三页.pdf", "长中文文件名".repeat(10)));
    let original = std::fs::read(fixture("findx-public-three-pages.pdf")).unwrap();
    std::fs::write(&file, &original).unwrap();
    let plain = file.to_string_lossy().into_owned();
    assert!(plain.encode_utf16().count() > 260);
    let extended = std::fs::canonicalize(&file)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for path in [plain.clone(), extended, plain.replace('\\', "/")] {
        let Output::Pdf { png, count, .. } = worker(Request::Pdf {
            path,
            page: 1,
            edge: 700,
        })
        .unwrap() else {
            panic!("not PDF")
        };
        assert_eq!(count, 3);
        assert!(png.starts_with(b"\x89PNG"));
    }
    assert_eq!(std::fs::read(&file).unwrap(), original);
    std::fs::remove_dir_all(root).unwrap();
}
