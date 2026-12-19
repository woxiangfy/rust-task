//! 本地一次性命令：`validate` / `info` / `list` / `user encrypt` 的终端输出。
//!
//! 这些命令只读配置文件并打印结果，不参与调度器装配；从 `app.rs` 移出后，
//! `app` 只保留分发与启动装配。

mod local;

pub(crate) use local::{encrypt_password, list_tasks, show_task_info, validate_config};
