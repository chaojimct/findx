//! `findx2` / `fx` 命令行薄壳。
//!
//! 逻辑全在 [`findx2_cli::run`]：两个 bin 指向同一个 `main.rs` 会让 cargo 报
//! 「file found to be present in multiple build targets」，而 `fx` 是安装包、
//! PATH 与文档里对用户可见的产品名，不能删。拆出 lib 是唯一能同时保住两者、
//! 又消掉警告的做法。

fn main() {
    findx2_cli::init_logging();
    if let Err(e) = findx2_cli::run() {
        eprintln!("错误: {e}");
        std::process::exit(1);
    }
}