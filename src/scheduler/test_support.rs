//! 调度器测试的共享夹具（仅在测试构建中编译）。
//!
//! `Scheduler` 的私有字段对本模块可见（Rust 的可见性覆盖子模块），
//! 因此夹具可以直接读写内部状态来构造时序，无需为测试放宽生产代码的可见性。

use crate::logger::TaskLogger;
use cron::Schedule;
use std::str::FromStr;
use std::time::SystemTime;

/// 解析 Cron 表达式（仅测试使用；生产路径经 `ScheduleCache::get` 走缓存）
pub(super) fn parse_cron_expression(expr: &str) -> anyhow::Result<Schedule> {
    Schedule::from_str(expr).map_err(|e| anyhow::anyhow!("无效的Cron表达式: {}", e))
}

/// 热重载测试专用临时目录：构造时创建、drop 时递归删除。
pub(super) struct ReloadTempDir {
    pub(super) path: std::path::PathBuf,
}

impl ReloadTempDir {
    pub(super) fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rust_task_reload_test_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    pub(super) fn config_path(&self) -> String {
        self.path.join("tasks.toml").to_string_lossy().to_string()
    }
}

impl Drop for ReloadTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 构造不写文件、不注册全局 logger 的测试日志器（避免并行测试争抢全局 logger）。
pub(super) fn reload_test_logger() -> TaskLogger {
    crate::logger::TaskLogger::new_with_config(crate::logger::LoggerConfig {
        enable_console: false,
        enable_file: false,
        directory: String::new(),
        ..Default::default()
    })
    .unwrap()
}

/// 生成含单个任务的合法配置 TOML（路径用可解析的 ping）。
pub(super) fn valid_reload_toml(task_name: &str) -> String {
    format!(
            "[tasks.{task_name}]\nname = \"{task_name}\"\ncron = [\"0 * * * * *\"]\n[[tasks.{task_name}.actions]]\npath = \"ping\"\n"
        )
}

/// 等待足够长时间，保证后续写入的 mtime 与前一次不同（兼容低分辨率文件系统）。
pub(super) fn wait_for_mtime_tick() {
    std::thread::sleep(std::time::Duration::from_millis(50));
}

/// 不等待退出的任务 TOML：启动 whoami 后立即返回，用于并发/运行登记的快速用例
pub(super) fn no_wait_task_toml() -> String {
    "[tasks.t]\nname = \"t\"\ncron = [\"0 * * * * *\"]\n[[tasks.t.actions]]\npath = \"whoami\"\nno_wait = true\n"
        .to_string()
}
