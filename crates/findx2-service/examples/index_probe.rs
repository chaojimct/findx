//! 端到端验证一个 PDF 能不能进内容库：抽取 → 入库 → commit → 搜索命中。
//!
//! 用来分清失败到底发生在抽取、入库还是查询。用法：
//!   index_probe <临时库目录> <pdf 路径> <查询词>
use std::path::Path;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.len() < 3 {
        eprintln!("用法：index_probe <临时库目录> <pdf 路径> <查询词>");
        return;
    }
    let dir = Path::new(&a[0]);
    let pdf = Path::new(&a[1]);
    let query = &a[2];

    println!("池可用 = {}", findx2_content::pdf_pool::global().is_some());
    let t = std::time::Instant::now();
    let ex = match findx2_content::extract_text(pdf) {
        Ok(t) => t,
        Err(e) => {
            println!("抽取失败：{e}");
            return;
        }
    };
    println!(
        "抽取：{} 字，{} ms",
        ex.text.chars().count(),
        t.elapsed().as_millis()
    );

    let idx = match findx2_content::open_or_create(dir) {
        Ok(c) => c,
        Err(e) => {
            println!("开库失败：{e}");
            return;
        }
    };
    let meta = findx2_content::DocMeta {
        frn: 1,
        volume_id: "C:".into(),
        path: a[1].clone(),
        mtime: 0,
        size: ex.raw_bytes,
        meta: ex.meta.clone(),
        tags: Vec::new(),
        fingerprint: None,
    };
    match idx.index_doc(&meta, &ex.text) {
        Ok(()) => println!("入库：OK"),
        Err(e) => {
            println!("入库失败：{e}");
            return;
        }
    }
    match idx.commit() {
        Ok(()) => println!("commit：OK"),
        Err(e) => println!("commit 失败：{e}"),
    }
    println!("库内文档数 = {}", idx.num_docs());

    let hits = match idx.search(query, 10) {
        Ok(h) => h,
        Err(e) => {
            println!("搜索失败：{e}");
            return;
        }
    };
    println!("搜索「{query}」命中 {} 条", hits.len());
    for h in hits.iter().take(3) {
        println!(
            "  {} | {}",
            h.frn,
            h.snippet.chars().take(80).collect::<String>()
        );
    }
}