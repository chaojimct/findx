//! `fx` —— `findx2` 的短别名。
//!
//! 安装包、PATH 与文档都用这个名字，所以保留独立 bin；
//! 逻辑与 `findx2` 完全一致，都走 [`findx2_cli::run`]。

fn main() {
    findx2_cli::init_logging();
    if let Err(e) = findx2_cli::run() {
        eprintln!("错误: {e}");
        std::process::exit(1);
    }
}