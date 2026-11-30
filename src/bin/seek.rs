//! `seek.exe`：ES.exe 风格的**独立命令行搜索程序**（console 子系统）。
//!
//! 为什么单独做一个 exe：`rust-seek.exe` 是 `/SUBSYSTEM:WINDOWS`（双击不弹黑框），
//! PowerShell/脚本调用它时不会等待、也拿不到退出码；而 console 子系统的 `seek.exe`
//! 会正常被 shell 等待、stdout 可管道/捕获、退出码可判断（0 有结果 / 1 无结果 / 2 出错）。
//!
//! 两个 exe 共用同一份索引与搜索实现（[`rust_seek::cli`] → [`rust_seek::mcp`] 的函数），
//! 所以 GUI / MCP / CLI 的结果口径完全一致。

fn main() {
    match rust_seek::cli::run_if_requested() {
        Some(code) => std::process::exit(code),
        None => {
            eprintln!("{}", rust_seek::cli::usage());
            std::process::exit(2);
        }
    }
}
