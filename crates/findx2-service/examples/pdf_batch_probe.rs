//! 批量并发抽取探针：模拟服务里 16 个抽取线程抢 8 个 worker 的真实场景。
//!
//! 单条串行抽取成功不代表构建里也成功——池打满、超时、worker 崩溃在并发下
//! 才暴露。用法：pdf_batch_probe <目录> [最大文件数] [线程数]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

fn collect(dir: &Path, out: &mut Vec<PathBuf>, cap: usize) {
    if out.len() >= cap {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        if out.len() >= cap {
            return;
        }
        let p = e.path();
        if p.is_dir() {
            collect(&p, out, cap);
        } else if p
            .extension()
            .map(|x| x.eq_ignore_ascii_case("pdf"))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = args.first().cloned().unwrap_or_else(|| "D:\\".to_string());
    let cap: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(200);
    let threads: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(16);

    let mut files = Vec::new();
    collect(Path::new(&dir), &mut files, cap);
    println!(
        "目录 {} → 收集 {} 个 PDF，线程 {}，池可用 = {}",
        dir,
        files.len(),
        threads,
        findx2_content::pdf_pool::global().is_some()
    );

    let idx = AtomicUsize::new(0);
    let ok = AtomicUsize::new(0);
    let fail = AtomicUsize::new(0);
    let worst = AtomicUsize::new(0);
    let errs: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let t0 = std::time::Instant::now();

    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let i = idx.fetch_add(1, Ordering::Relaxed);
                if i >= files.len() {
                    break;
                }
                let p = &files[i];
                let t = std::time::Instant::now();
                let r = findx2_content::extract_text(p);
                let ms = t.elapsed().as_millis() as usize;
                worst.fetch_max(ms, Ordering::Relaxed);
                match r {
                    Ok(t) if !t.text.trim().is_empty() => {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(_) => {
                        fail.fetch_add(1, Ordering::Relaxed);
                        let mut g = errs.lock().unwrap();
                        if g.len() < 25 {
                            g.push(format!("{}ms 空文本 | {}", ms, p.display()));
                        }
                    }
                    Err(e) => {
                        fail.fetch_add(1, Ordering::Relaxed);
                        let mut g = errs.lock().unwrap();
                        if g.len() < 25 {
                            g.push(format!("{}ms | {} | {}", ms, p.display(), e));
                        }
                    }
                }
            });
        }
    });

    let total = ok.load(Ordering::Relaxed) + fail.load(Ordering::Relaxed);
    println!(
        "耗时 {:.1}s  成功 {}  失败 {}  单篇最慢 {}ms",
        t0.elapsed().as_secs_f64(),
        ok.load(Ordering::Relaxed),
        fail.load(Ordering::Relaxed),
        worst.load(Ordering::Relaxed)
    );
    if total > 0 {
        println!(
            "失败率 {:.1}%",
            fail.load(Ordering::Relaxed) as f64 * 100.0 / total as f64
        );
    }
    for e in errs.lock().unwrap().iter() {
        println!("  {e}");
    }
}