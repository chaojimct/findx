//! 直接测 PDF 抽取链路：pdfium worker 池是否生效，还是掉到会 panic 的 pdf-extract。
//!
//! 用法：pdf_probe <pdf 路径>...
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("用法：pdf_probe <pdf 路径>...");
        return;
    }
    println!("pool 可用 = {}", findx2_content::pdf_pool::global().is_some());
    for a in &args {
        let p = Path::new(a);
        let t = std::time::Instant::now();
        let r = findx2_content::extract_text(p);
        let dt = t.elapsed();
        match r {
            Ok(txt) => println!(
                "{:>7.0}ms  字符 {:<6}  {}  | 首 60 字：{}",
                dt.as_secs_f64() * 1000.0,
                txt.text.chars().count(),
                a,
                txt.text.chars().take(60).collect::<String>().replace('\n', " ")
            ),
            Err(e) => println!(
                "{:>7.0}ms  失败  {}  | {}",
                dt.as_secs_f64() * 1000.0,
                a,
                e
            ),
        }
    }
}