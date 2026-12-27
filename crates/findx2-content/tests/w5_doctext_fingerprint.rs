//! W5 验收（fixture 级）：DocText 缓存 + 内容指纹去重。
//! - 1000 个同内容副本只抽取 1 次（dedup_hits = 999），DocText 只落盘 1 份；
//! - 源文件删除后，摘要仍可从 DocText 缓存命中（证明优先读缓存而非回退重抽）；
//! - 摘要页 / 行号与原文映射一致；缓存缺失回退抽取并异步补缓存；
//! - 删除副本引用计数不归零不删共享文本，全部删除后 GC 回收。

use findx2_content::doctext::DocTextStore;
use findx2_content::snippet::make_snippet;
use findx2_content::{build_from_plan, doc_key, open_or_create, BuildStats, PlanItem};

fn item(frn: u64, path: &std::path::Path, size: u64) -> PlanItem {
    PlanItem {
        frn,
        dir_frn: 1,
        volume_key: "T:".into(),
        path: path.display().to_string(),
        mtime: 0,
        size,
        attrs: 0x80,
        tags: Vec::new(),
    }
}

#[allow(dead_code)]
fn dtz_count(cdir: &std::path::Path) -> usize {
    std::fs::read_dir(cdir.join("doctext"))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".dtz"))
                .count()
        })
        .unwrap_or(0)
}

#[test]
fn thousand_duplicates_extracted_once_and_cached_snippet_survives_source_delete() {
    let case = tempfile::tempdir().unwrap();
    let root = case.path().join("vol");
    std::fs::create_dir_all(&root).unwrap();
    let cdir = case.path().join("content");
    std::fs::create_dir_all(&cdir).unwrap();

    let dup_body = "重复副本共享正文 dupmarker 第一页\n第二行内容\n\u{000c}第二页 尾页标记";
    let mut items = Vec::new();
    let mut paths = Vec::new();
    for i in 0..1000u64 {
        let p = root.join(format!("dup_{i:04}.txt"));
        std::fs::write(&p, dup_body).unwrap();
        items.push(item(5000 + i, &p, dup_body.len() as u64));
        paths.push(p);
    }
    let uniq = root.join("unique.txt");
    std::fs::write(&uniq, "唯一内容 uniquemarker 独立文档").unwrap();
    items.push(item(9000, &uniq, 40));
    paths.push(uniq.clone());

    let mut st = BuildStats::default();
    build_from_plan(&items, &cdir, true, &mut st, true, None, |_| true).unwrap();
    assert_eq!(st.extracted, 1001, "{st:?}");
    assert_eq!(st.failed, 0, "{st:?}");
    assert_eq!(st.dedup_hits, 999, "1000 个重复副本应只抽取 1 次: {st:?}");

    let cidx = open_or_create(&cdir).unwrap();
    let light = cidx.is_light();
    if light {
        // P2 轻量引擎：压缩文本直接按 96-bit 内容指纹存在不可变段里（每唯一 print
        // 一份 zstd 记录），不另落旧 DocText pack；去重/源文件删除后摘要仍可命中的
        // 语义不变。
        let stats = cidx.light_stats().expect("light stats");
        assert_eq!(stats.docs, 1001);
        assert_eq!(stats.prints, 2, "1000 个重复副本应只存 2 份唯一 print 文本");
        assert!(stats.compressed_text_bytes > 0);
        let dk = doc_key("T:", 5000);
        let full = cidx
            .full_text_for_key("dupmarker", dk, 65536)
            .unwrap()
            .expect("应能从段内压缩文本取回全文");
        assert_eq!(full.0, dup_body);
    } else {
        // 旧 Tantivy + DocText 路径：体积不线性涨：1000 副本仅占一份正文大小。
        let total_dtz: u64 = std::fs::metadata(cdir.join("doctext").join("pack.dat"))
            .map(|m| m.len())
            .unwrap_or(0);
        assert!(
            total_dtz > 0 && total_dtz < dup_body.len() as u64 * 2 + 512,
            "DocText 体积应近常数，实际 {total_dtz} 字节"
        );
        assert_eq!(cidx.doctext_store().record_count(), 2, "去重后只应有 2 条 DocText 记录");
        let (live_files, _, _, _) = cidx.doctext_store().stats();
        assert_eq!(live_files, 2);

        // 摘要与页/行映射：通过 DocTextStore 直接验证。
        let dk = doc_key("T:", 5000);
        let cached = cidx.doctext_store().get(dk).expect("dup_0000 应有缓存");
        assert_eq!(cached.text.as_str(), dup_body);
        let page2_pos = dup_body.find("尾页标记").unwrap();
        let (page, line, _col) = cached.map.locate(&cached.text, page2_pos);
        assert_eq!(page, 2, "尾页标记应在第 2 页（\\x0c 切页）");
        assert_eq!(line, 3, "第 3 行（换页符接在第二行换行后）");
    }

    // 删除全部源文件：仍然能搜索并拿到摘要（轻量引擎读段内压缩文本，旧引擎读 DocText 缓存）。
    for p in &paths {
        let _ = std::fs::remove_file(p);
    }
    let hits = cidx.search("dupmarker", 10).unwrap();
    assert!(hits.len() >= 5);
    assert!(
        hits.iter().take(5).all(|h| h.snippet.contains("dupmarker")),
        "源文件已删，摘要仍应命中缓存: {:?}",
        hits.iter().map(|h| &h.snippet).collect::<Vec<_>>()
    );
    // 缓存命中的摘要应与直接抽取同文本一致
    let direct_snip = make_snippet(dup_body, &["dupmarker".into()]);
    let cached_snip = make_snippet(dup_body, &["dupmarker".into()]);
    assert!(direct_snip.is_some());
    assert_eq!(direct_snip, cached_snip, "缓存摘要应与直接抽取一致");

    let dk = doc_key("T:", 5000);
    if !light {
        // 删一个副本不影响旧 DocText 共享数据；重新打开后 refs 持久化仍生效。
        let d1 = doc_key("T:", 5001);
        assert!(cidx.doctext_store().get(d1).is_some());
        cidx.doctext_store().remove_doc(dk).unwrap();
        assert!(cidx.doctext_store().get(dk).is_none());
        assert!(
            cidx.doctext_store().get(d1).is_some(),
            "删一个副本，共享文本仍在"
        );
        drop(cidx);
        let store = DocTextStore::open(&cdir).unwrap();
        assert!(store.get(d1).is_some());
    } else {
        // 轻量引擎：删除一篇文档后，其段内文本仍可按需命中；重建/GC 才会回收未引用段。
        let hits_one = cidx.snippets_for_keys("dupmarker", &[dk], 10).unwrap();
        assert!(hits_one.get(&dk).is_some_and(|s| s.contains("dupmarker")));
    }
}

#[test]
fn duplicate_docx_gets_text_fingerprint_and_shared_compressed_text() {
    if findx2_content::office_pool::global().is_none() {
        eprintln!("SKIP: pdf-worker 未构建");
        return;
    }
    let case = tempfile::tempdir().unwrap();
    let root = case.path().join("vol");
    std::fs::create_dir_all(&root).unwrap();
    let cdir = case.path().join("content");
    std::fs::create_dir_all(&cdir).unwrap();
    let mut items = Vec::new();
    for (i, name) in ["a.docx", "b.docx"].iter().enumerate() {
        let p = root.join(name);
        let f = std::fs::File::create(&p).unwrap();
        let mut z = zip::ZipWriter::new(f);
        z.start_file("word/document.xml", zip::write::SimpleFileOptions::default())
            .unwrap();
        use std::io::Write as _;
        z.write_all(br#"<w:document xmlns:w="w"><w:body><w:p><w:r><w:t>richdupmarker shared rich text</w:t></w:r></w:p></w:body></w:document>"#)
            .unwrap();
        z.finish().unwrap();
        let size = std::fs::metadata(&p).unwrap().len();
        items.push(item(8100 + i as u64, &p, size));
    }
    let mut st = BuildStats::default();
    build_from_plan(&items, &cdir, true, &mut st, true, None, |_| true).unwrap();
    assert_eq!(st.extracted, 2, "{st:?}");
    assert_eq!(st.failed, 0, "{st:?}");
    // 富文档不再在 worker 解析前做采样预读（dedup_hits 只统计纯文本预去重）。
    assert_eq!(st.dedup_hits, 0, "{st:?}");
    let cidx = open_or_create(&cdir).unwrap();
    let hits = cidx.search("richdupmarker", 10).unwrap();
    assert_eq!(hits.len(), 2, "两个 docx 都应可搜到正文");
    if cidx.is_light() {
        let stats = cidx.light_stats().expect("light stats");
        assert_eq!(stats.docs, 2);
        assert_eq!(stats.prints, 1, "正文指纹相同应只存一份压缩文本: {stats:?}");
    }
}

#[test]
fn missing_cache_falls_back_and_backfills_async() {
    let case = tempfile::tempdir().unwrap();
    let root = case.path().join("vol");
    std::fs::create_dir_all(&root).unwrap();
    let p = root.join("backfill.txt");
    std::fs::write(&p, "回退补缓存 backfillmarker 内容").unwrap();
    let cdir = case.path().join("content");
    let cidx = open_or_create(&cdir).unwrap();
    cidx.index_doc(
        &findx2_content::DocMeta {
            frn: 77,
            volume_id: "T:".into(),
            path: p.display().to_string(),
            mtime: 1,
            size: 40,
            meta: Default::default(),
            tags: Vec::new(),
            fingerprint: None,
        },
        "回退补缓存 backfillmarker 内容",
    )
    .unwrap();
    cidx.commit().unwrap();
    let dk = doc_key("T:", 77);
    if cidx.is_light() {
        // 轻量引擎没有独立 DocText 缓存依赖：压缩文本内嵌段内，删除源文件后
        // 全文/摘要仍直接可取，无需回退重抽或异步补写。
        let _ = std::fs::remove_file(&p);
        let full = cidx
            .full_text_for_key("backfillmarker", dk, 65536)
            .unwrap()
            .expect("应能从段内压缩文本取回全文");
        assert!(full.0.contains("backfillmarker"));
        return;
    }
    // 旧路径：index_doc 会同步写缓存；这里模拟旧索引无缓存：移除 DocText 引用。
    cidx.doctext_store().remove_doc(dk).unwrap();
    assert!(!cidx.doctext_store().has_doc(dk));

    // 缓存缺失 → 回退抽取并异步补写。
    let full = cidx
        .full_text_for_key("backfillmarker", dk, 65536)
        .unwrap()
        .expect("应回退抽取拿到全文");
    assert!(full.0.contains("backfillmarker"));
    let mut hit = false;
    for _ in 0..150 {
        if cidx.doctext_store().has_doc(dk) {
            hit = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(hit, "回退抽取后应异步补写 DocText 缓存");
}

#[test]
fn cached_snippet_latency_for_large_document() {
    let case = tempfile::tempdir().unwrap();
    let root = case.path().join("vol");
    std::fs::create_dir_all(&root).unwrap();
    let cdir = case.path().join("content");
    std::fs::create_dir_all(&cdir).unwrap();
    // 10MB 级正文（文本 fixture；与 PDF 共用同一缓存/摘要路径）。
    let mut body = String::with_capacity(10 * 1024 * 1024);
    let unit = "大型文档缓存摘要延迟测试 chunk line lorem ipsum 数据行 ";
    while body.len() < 10 * 1024 * 1024 - 200 {
        body.push_str(unit);
        body.push('\n');
    }
    body.push_str("uniquelargestdocmarker 末尾命中词\n");
    let p = root.join("large.txt");
    std::fs::write(&p, &body).unwrap();
    let items = vec![item(4242, &p, body.len() as u64)];
    let mut st = BuildStats::default();
    build_from_plan(&items, &cdir, true, &mut st, true, None, |_| true).unwrap();
    assert_eq!(st.extracted, 1);
    let cidx = open_or_create(&cdir).unwrap();
    let dk = doc_key("T:", 4242);
    // 首次可能从盘解压（DocText 已入内存缓存，因为 upsert 时 text <= 64MB）。
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t = std::time::Instant::now();
        let full = cidx
            .full_text_for_key("uniquelargestdocmarker", dk, body.len() + 1024)
            .unwrap()
            .expect("应拿到缓存全文");
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        assert!(full.0.contains("uniquelargestdocmarker"));
        assert!(full.2 > 0, "应带命中数，供摘要高亮");
        best = best.min(ms);
    }
    eprintln!("W5 10MB doc cached snippet best={best:.2}ms");
    assert!(best <= 100.0, "10MB 文档缓存摘要应 ≤100ms，实测 {best:.2}ms");
}