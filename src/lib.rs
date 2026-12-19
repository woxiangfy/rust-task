//! rust-task 库入口：调度器核心逻辑与进程级编排。
//!
//! 拆出库 target 的唯一目的，是让 `tests/` 下的**集成测试能复用与二进制完全相同的
//! 装配代码**。此前 `main.rs` 同时承担「入口 + 编排」，而二进制 crate 无法被集成测试
//! 引用，`start → 触发 → 停机` 这条主链路只能靠真机手测。
//!
//! 模块可见性刻意保持最小：
//! - `app` / `config` / `logger`：集成测试需要的装配入口、配置与日志；
//! - 其余模块仅供库内部使用（`scheduler`、`task_executor`、`service`、`ui` 等），
//!   从外部无法直接构造，避免测试绕过装配路径去访问内部状态。

pub mod app;
pub mod config;
pub mod logger;

mod boot;
mod cli;
mod cmd;
mod cron_expr;
mod path_resolver;
mod runtime;
mod scheduler;
mod service;
mod single_instance;
mod task_executor;
mod time;
mod ui;
mod wchar;
mod win32;
