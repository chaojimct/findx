//! 验证 PDF worker 池在崩溃后能否自愈。
//!
//! 曾经的 bug：checkin 收到坏 worker 只加 consecutive_crashes、不减 spawned，
//! 于是崩一次之后 workers 空而 spawned 仍等于 POOL_SIZE，checkout 再也补不了
//! worker，每个后续 PDF 都要白等 60 秒超时再掉到会 panic 的纯 Rust 解析器。
//!
//! 本探针把 worker 全部 kill 掉模拟 pdfium 崩溃，然后连抽一批，看是否秒级恢复。
//!
//! 用法：pool_resilience <pdf 路径>...
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("用法：pool_resilience <pdf 路径>...");
        return;
    }
    let pool = match findx2_content::pdf_pool::global() {
        Some(p) => p,
        None => {
            println!("池不可用（缺 pdf-worker.exe），退出");
            return;
        }
    };
    let first = Path::new(&args[0]);

    let t = std::time::Instant::now();
    match pool.extract(first) {
        Ok(s) => println!(
            "[1] 预热：成功 {} 字符 {:.0}ms",
            s.chars().count(),
            t.elapsed().as_secs_f64() * 1000.0
        ),
        Err(e) => println!("[1] 预热：失败 {:.0}ms {e}", t.elapsed().as_secs_f64() * 1000.0),
    }

    // 模拟 pdfium 在畸形 PDF 上崩溃：把常驻 worker 全杀掉。
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/IM", "pdf-worker.exe"])
        .output();
    std::thread::sleep(std::time::Duration::from_millis(400));

    let t = std::time::Instant::now();
    match pool.extract(first) {
        Ok(_) => println!(
            "[2] 崩溃后首抽：成功（拿到了别的活 worker）{:.0}ms",
            t.elapsed().as_secs_f64() * 1000.0
        ),
        Err(e) => println!(
            "[2] 崩溃后首抽：失败（预期，死 worker 被检出）{:.0}ms {e}",
            t.elapsed().as_secs_f64() * 1000.0
        ),
    }

    // 关键观测点：之后必须立刻恢复。旧代码这里每个文件要白等 60 秒。
    let (mut ok, mut fail) = (0u32, 0u32);
    let t0 = std::time::Instant::now();
    for a in &args {
        let t = std::time::Instant::now();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        match pool.extract(Path::new(a)) {
            Ok(s) => {
                ok += 1;
                println!(
                    "    成功 {:>7.0}ms {:>6} 字符  {a}",
                    t.elapsed().as_secs_f64() * 1000.0,
                    s.chars().count()
                );
                let _ = ms;
            }
            Err(e) => {
                fail += 1;
                println!(
                    "    失败 {:>7.0}ms  {a}  {e}",
                    t.elapsed().as_secs_f64() * 1000.0
                );
            }
        }
    }
    println!(
        "[3] 恢复后 {ok} 成功 / {fail} 失败，总耗时 {:.1}s",
        t0.elapsed().as_secs_f64()
    );
}