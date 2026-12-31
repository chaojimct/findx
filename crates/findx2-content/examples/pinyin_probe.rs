//! 拼音辅库查询探针：对辅库目录（只读）跑 `search_pinyin`，打印命中数与耗时。
//! 用法：cargo run --release -p findx2-content --example pinyin_probe -- <full_aux_dir> <ini_aux_dir>
use findx2_content::light_store::LightContentIndex;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let full_dir = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "D:/build/probe-aux/content.pinyin-full".to_string());
    let ini_dir = args
        .get(2)
        .cloned()
        .unwrap_or_else(|| "D:/build/probe-aux/content.pinyin-initials".to_string());

    let t = Instant::now();
    let full = LightContentIndex::open_reader(std::path::Path::new(&full_dir)).expect("open full aux");
    println!(
        "open full aux: {} ms, docs={}",
        t.elapsed().as_millis(),
        full.num_docs()
    );
    let ini = LightContentIndex::open_reader(std::path::Path::new(&ini_dir)).expect("open ini aux");
    println!("open ini aux: docs={}", ini.num_docs());

    if args.iter().any(|a| a == "--stats") {
        for (name, store) in [("full", &full), ("ini", &ini)] {
            let (prints, big, raw, bloom) = store.text_bloom_stats();
            println!(
                "{name}: prints={prints} prints>1MB={big} raw_bytes={raw} bloom_bytes={bloom} bloom/raw={:.2}",
                bloom as f64 / raw.max(1) as f64
            );
        }
        return;
    }

    if args.iter().any(|a| a == "--tokstats") {
        // 估算「整词倒排」的体量：全量词次数、distinct (词, print) 对、全局 distinct 词。
        fn fnv(s: &[u8]) -> u64 {
            let mut h: u64 = 0xcbf29ce484222325;
            for &b in s {
                h ^= b as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
            h
        }
        let t = std::time::Instant::now();
        let mut global: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut docs = 0u64;
        let mut occ = 0u64;
        let mut pairs = 0u64;
        let mut pairs_big = 0u64;
        let mut occ_big = 0u64;
        let mut docs_big = 0u64;
        let mut local: std::collections::HashSet<u64> = std::collections::HashSet::new();
        full.for_each_active_doc(|_m, text| {
            docs += 1;
            local.clear();
            let mut n = 0u64;
            for tok in text.split_ascii_whitespace() {
                n += 1;
                if tok.len() >= 3 {
                    local.insert(fnv(tok.as_bytes()));
                } else {
                    local.insert(fnv(tok.as_bytes()) ^ 0x5555);
                }
            }
            occ += n;
            pairs += local.len() as u64;
            for h in &local {
                global.insert(*h);
            }
            if text.len() > 1_000_000 {
                docs_big += 1;
                occ_big += n;
                pairs_big += local.len() as u64;
            }
            Ok(())
        })
        .expect("iterate aux docs");
        println!(
            "--tokstats docs={docs} occ={occ} distinct_pairs={pairs} global_distinct={} big_docs={docs_big} big_occ={occ_big} big_pairs={pairs_big} elapsed={}ms",
            global.len(),
            t.elapsed().as_millis()
        );
        println!(
            "  估算：postings 体量 ≈ distinct_pairs×1.2B = {:.0} MB；词表 ≈ global_distinct×16B = {:.0} MB",
            pairs as f64 * 1.2 / 1e6,
            global.len() as f64 * 16.0 / 1e6
        );
        return;
    }

    // 自定义查询：`--q f:ma chun tian:3000`（f=全拼辅库，i=首字母辅库），可多次。
    let mut custom: Vec<(bool, String, usize)> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--q" && i + 1 < args.len() {
            let spec = &args[i + 1];
            let mut it = spec.splitn(3, ':');
            let kind = it.next().unwrap_or("f");
            let q = it.next().unwrap_or("").to_string();
            let lim = it.next().and_then(|s| s.parse().ok()).unwrap_or(200);
            custom.push((kind == "f", q, lim));
            i += 2;
            continue;
        }
        i += 1;
    }
    if !custom.is_empty() {
        for (for_full, q, limit) in custom {
            let store = if for_full { &full } else { &ini };
            for round in 0..2 {
                let t = Instant::now();
                let hits = store.search_pinyin(&q, limit, for_full).unwrap_or_default();
                println!(
                    "for_full={for_full} q={q:?} limit={limit} round={round} hits={} elapsed={} ms",
                    hits.len(),
                    t.elapsed().as_millis()
                );
            }
        }
        return;
    }

    let queries: Vec<(bool, &str, usize)> = vec![
        (true, "ma chun tian", 200),
        (true, "ma chun tian", 50),
        (true, "zhan san", 200),
        (true, "zhong guo", 50),
        (false, "mct", 200),
        (false, "mct", 50),
    ];
    for (for_full, q, limit) in queries {
        let store = if for_full { &full } else { &ini };
        for round in 0..2 {
            let t = Instant::now();
            let hits = store.search_pinyin(q, limit, for_full).unwrap_or_default();
            println!(
                "for_full={for_full} q={q:?} limit={limit} round={round} hits={} elapsed={} ms",
                hits.len(),
                t.elapsed().as_millis()
            );
        }
    }
}
