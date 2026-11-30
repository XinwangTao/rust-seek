//! Rust Seek 库：GUI（rust-seek.exe）、MCP server（`--mcp`）、命令行（seek.exe）
//! 共用的搜索/索引核心。拆成 lib 是为了让 console 子系统的 `seek.exe` 能复用
//! 同一套实现，同时保持 `rust-seek.exe` 仍是 GUI 子系统（双击不弹黑框）。

pub mod app;
pub mod clipboard;
pub mod cli;
pub mod fastwalk;
pub mod icon;
pub mod index;
pub mod integration;
mod lease;
pub mod mcp;
pub mod mcp_install;
pub mod mcp_output;
pub mod ql;
pub mod qos;
pub mod rank;
pub mod searcher;
pub mod telemetry;
pub mod updater;
#[allow(dead_code)]
mod usn;
