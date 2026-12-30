//! 离线重建拼音辅库（initials + full）。必须先停服务，否则辅库目录被 writer 占用。
use findx2_content::{build_aux_from_index, pinyin_texts};
use std::time::Instant;

fn main() {
    let index_bin = std::path::Path::new("C:/ProgramData/FindX/index.bin");
    let (i, f) = pinyin_texts("马春田");
    println!("自检 pinyin_texts(马春田): initials=[{i}] full=[{f}]");
    println!("（期望 initials=mct mct，full=ma chun tian machun chuntian machuntian）");
    let t0 = Instant::now();
    let mut last = 0u64;
    let st = build_aux_from_index(index_bin, true, |scanned, docs| {
        if scanned - last >= 200_000 {
            last = scanned;
            println!("  扫描 {scanned} docs, 已写 {docs}");
        }
        true
    })
    .expect("build aux");
    println!(
        "完成: docs={} cjk_terms={} chars={} ini_docs={} full_docs={} 耗时 {:.1}s",
        st.docs,
        st.terms_cjk,
        st.chars,
        st.docs_ini,
        st.docs_full,
        t0.elapsed().as_secs_f64()
    );
}
