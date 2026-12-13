use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let index = std::env::args().nth(1).unwrap_or_else(|| r"C:\ProgramData\FindX\index.bin".into());
    let want: usize = std::env::args().nth(2).and_then(|v| v.parse().ok()).unwrap_or(400);
    let dir = findx2_content::content_dir_for(Path::new(&index));
    let mut store = findx2_core::load_store_auto(Path::new(&index))?;
    let policy = findx2_core::policy::IndexPolicy::with_defaults();
    store.excluded_dirs = policy.legacy_excluded_dirs();
    store.set_policy(policy).map_err(findx2_core::Error::Platform)?;
    let vols = findx2_content::build_vols(&store);
    let compiled = findx2_content::compiled_policy_for_store(&store);
    let mut st = findx2_content::BuildStats::default();
    let items = findx2_content::plan_range_from_store(&store, &vols, 0, store.entries.len(), &mut st, &compiled);

    let tidx = tantivy::Index::open_in_dir(&dir)?;
    let reader = tidx.reader()?;
    let searcher = reader.searcher();
    println!("num_docs={}", searcher.num_docs());
    let schema = tidx.schema();
    let key = schema.get_field("key")?;

    // 取样本：代码类 <4KB 与文档类，各测一批
    // 均匀抽样（步长），避免只测到「最先处理的那些」
    let step = (items.len() / want.max(1)).max(1);
    let small: Vec<_> = items.iter().step_by(step).take(want).collect();
    let mut hit = 0usize;
    let mut miss_samples: Vec<&str> = Vec::new();
    for it in &small {
        let k = findx2_content::doc_key(&it.volume_key, it.frn);
        let q = tantivy::query::TermQuery::new(
            tantivy::Term::from_field_u64(key, k),
            tantivy::schema::IndexRecordOption::Basic,
        );
        let n = searcher.search(&q, &tantivy::collector::Count)?;
        if n > 0 {
            hit += 1;
        } else if miss_samples.len() < 6 {
            miss_samples.push(it.path.as_str());
        }
    }
    let mut by_class = [0usize; 2];
    let mut by_class_hit = [0usize; 2];
    for it in &small {
        let c = findx2_content::plan_class(&it.path) as usize;
        by_class[c] += 1;
        let k = findx2_content::doc_key(&it.volume_key, it.frn);
        let q = tantivy::query::TermQuery::new(
            tantivy::Term::from_field_u64(key, k),
            tantivy::schema::IndexRecordOption::Basic,
        );
        if searcher.search(&q, &tantivy::collector::Count)? > 0 {
            by_class_hit[c] += 1;
        }
    }
    {
        use std::collections::BTreeMap;
        let mut by_ext: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        let mut by_vol: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        let mut by_size: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
        for it in &small {
            let k = findx2_content::doc_key(&it.volume_key, it.frn);
            let q = tantivy::query::TermQuery::new(
                tantivy::Term::from_field_u64(key, k),
                tantivy::schema::IndexRecordOption::Basic,
            );
            let found = searcher.search(&q, &tantivy::collector::Count)? > 0;
            let ext = it.path.rsplit('.').next().unwrap_or("none").to_ascii_lowercase();
            let ext = if ext.len() > 8 { "none".to_string() } else { ext };
            let e = by_ext.entry(ext).or_default();
            e.1 += 1;
            if found { e.0 += 1; }
            let v = by_vol.entry(it.volume_key.clone()).or_default();
            v.1 += 1;
            if found { v.0 += 1; }
            let b = match it.size {
                0..=4095 => "0-4KB",
                4096..=65535 => "4-64KB",
                65536..=1048575 => "64KB-1MB",
                _ => "1MB+",
            };
            let s = by_size.entry(b).or_default();
            s.1 += 1;
            if found { s.0 += 1; }
        }
        let mut e_dirs: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for it in &small {
            if !it.path.to_ascii_lowercase().starts_with("e:") {
                continue;
            }
            let k = findx2_content::doc_key(&it.volume_key, it.frn);
            let q = tantivy::query::TermQuery::new(
                tantivy::Term::from_field_u64(key, k),
                tantivy::schema::IndexRecordOption::Basic,
            );
            let found = searcher.search(&q, &tantivy::collector::Count)? > 0;
            let parts: Vec<&str> = it.path.split('\\').collect();
            let dir = parts.iter().take(3).cloned().collect::<Vec<_>>().join("\\");
            let e = e_dirs.entry(dir).or_default();
            e.1 += 1;
            if found { e.0 += 1; }
        }
        println!("E: by_dir (worst 10):");
        let mut ev: Vec<_> = e_dirs.iter().filter(|(_, (_, n))| *n >= 5).collect();
        ev.sort_by_key(|(_, (h, n))| h * 1000 / n);
        for (k, (h, n)) in ev.into_iter().take(10) {
            println!("  {k}: {h}/{n}");
        }
        println!("by_volume:");
        for (k, (h, n)) in &by_vol {
            println!("  {k}: {h}/{n}");
        }
        println!("by_size:");
        for (k, (h, n)) in &by_size {
            println!("  {k}: {h}/{n}");
        }
        println!("by_ext (worst 12):");
        let mut ex: Vec<_> = by_ext.iter().filter(|(_, (_, n))| *n >= 20).collect();
        ex.sort_by_key(|(_, (h, n))| h * 1000 / n);
        for (k, (h, n)) in ex.into_iter().take(12) {
            println!("  {k}: {h}/{n}");
        }
    }
    println!(
        "sample={} hit={} miss={} | docs: {}/{} | code: {}/{}",
        small.len(),
        hit,
        small.len() - hit,
        by_class_hit[0],
        by_class[0],
        by_class_hit[1],
        by_class[1]
    );
    for m in miss_samples {
        println!("  miss: {m}");
    }
    Ok(())
}
