//! 集成测试：`start → 触发 → 停机` 主链路的端到端验证。
//!
//! 这条链路此前完全依赖真机手测（启动、等 cron 命中、按 Ctrl+C、翻日志）。
//! `app::run_scheduler` 把停机信号变成参数后，测试可以在**任务真正执行过之后**
//! 主动触发停机，从而断言那些只有整条链路串起来才会暴露的性质：
//!
//! 1. cron 命中 → 进程启动 → 输出落盘 → `TASK_END`，全流程在真实装配下成立；
//! 2. 停机返回时，所有已启动的任务都已收尾（日志不会出现「任务没有 END」）；
//! 3. `dry_run` / 配置非法两条早退路径不会悄悄启动调度器。
//!
//! 这些用例都**不**获取单实例互斥体（`SchedulerOptions::single_instance = false`）：
//! 互斥体名是进程外全局的，测试若去抢会与真实运行的调度器或并行用例互斥。

use rust_task::app::{run_scheduler, SchedulerOptions};
use rust_task::config::TaskConfig;
use rust_task::logger::{LoggerConfig, TaskLogger};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 临时工作目录：存放 tasks.toml 与日志，drop 时递归删除
struct WorkDir {
    path: PathBuf,
}

impl WorkDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rust_task_it_{}_{}_{}",
            tag,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&path).expect("创建临时目录");
        Self { path }
    }

    fn log_dir(&self) -> PathBuf {
        self.path.join("logs")
    }

    fn log_path(&self) -> PathBuf {
        self.log_dir().join("rust_task.log")
    }

    /// 写入配置内容并返回配置文件的绝对路径
    fn write_config(&self, body: &str) -> String {
        let path = self.path.join("tasks.toml");
        std::fs::write(&path, body).expect("写入配置");
        path.to_string_lossy().to_string()
    }

    /// 只写文件日志的日志器（不注册全局 logger：集成测试进程内可能多次构造）
    fn logger(&self) -> Arc<TaskLogger> {
        Arc::new(
            TaskLogger::new_with_config(LoggerConfig {
                enable_console: false,
                enable_file: true,
                directory: self.log_dir().to_string_lossy().to_string(),
                ..Default::default()
            })
            .expect("创建日志器"),
        )
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(self.log_path()).unwrap_or_default()
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 每秒触发一次、执行 `cmd /c echo` 的任务（进程数十毫秒结束）
const ECHO_TASK: &str = r#"
[tasks.smoke]
name = "smoke"
description = "集成测试：每秒触发，立即结束"
cron = ["* * * * * *"]

[[tasks.smoke.actions]]
path = "cmd"
args = ["/c", "echo", "smoke-fired"]
"#;

/// 每秒触发一次、但单次执行约 4 秒的任务（用于验证停机等待运行中任务）
const SLOW_TASK: &str = r#"
[tasks.slow]
name = "slow"
description = "集成测试：每秒触发，单次约 4 秒"
cron = ["* * * * * *"]

[[tasks.slow.actions]]
path = "ping"
args = ["-n", "5", "127.0.0.1"]
"#;

#[tokio::test]
async fn task_fires_then_shutdown_is_clean() {
    let dir = WorkDir::new("fire");
    let config_path = dir.write_config(ECHO_TASK);
    let config = TaskConfig::from_file(&config_path).expect("配置应可解析");
    let log_dir = dir.log_dir().to_string_lossy().to_string();

    // 停机信号：等任务真正跑完一轮再停（固定 sleep 在慢机器上会误判）
    let poll_dir = dir.path.clone();
    let shutdown = async move {
        let deadline = Instant::now() + Duration::from_secs(20);
        let log = poll_dir.join("logs").join("rust_task.log");
        while Instant::now() < deadline {
            if std::fs::read_to_string(&log)
                .map(|text| text.contains("[TASK_END]"))
                .unwrap_or(false)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };

    let started = Instant::now();
    run_scheduler(
        config,
        &config_path,
        &log_dir,
        dir.logger(),
        SchedulerOptions {
            dry_run: false,
            single_instance: false,
        },
        shutdown,
    )
    .await
    .expect("调度器应正常启动并在收到信号后停机");
    let elapsed = started.elapsed();

    let text = dir.log_text();
    assert!(
        text.contains("[TASK_START] 任务: smoke"),
        "cron 命中后应触发任务，实际日志:\n{text}"
    );
    assert!(
        text.contains("[ACTION_START]") && text.contains("[ACTION_END]"),
        "操作的起止都应落盘，实际日志:\n{text}"
    );
    assert!(
        text.contains("[TASK_END] 任务: smoke | 状态: SUCCESS"),
        "任务应成功结束，实际日志:\n{text}"
    );
    assert!(
        !text.contains("状态: FAILED"),
        "不应出现失败记录，实际日志:\n{text}"
    );

    // P1-1 的顺序不变量在真实链路上同样成立：最后一个 TASK_END 之后不应再有操作日志
    let lines: Vec<&str> = text.lines().collect();
    let last_end = lines
        .iter()
        .rposition(|line| line.contains("[TASK_END]"))
        .expect("日志中应有 TASK_END");
    let stray: Vec<&&str> = lines[last_end + 1..]
        .iter()
        .filter(|line| line.contains("[ACTION_START]") || line.contains("[ACTION_END]"))
        .collect();
    assert!(
        stray.is_empty(),
        "TASK_END 之后不应再出现操作级日志: {:?}\n完整日志:\n{text}",
        stray
    );

    assert!(
        elapsed < Duration::from_secs(30),
        "启动到停机应在秒级完成，实际耗时 {elapsed:?}"
    );
}

/// 停机必须等待已启动的任务收尾：返回时不得留下「有执行记录、无结束记录」的任务。
///
/// 这是此前真实存在的缺陷：`stop()` 若落在调度循环的 1 秒 sleep 期间，循环会从顶部
/// `break` 退出并跳过 `wait_for_running_tasks`，运行中的任务连同其 TASK_END 一起丢失。
#[tokio::test]
async fn shutdown_waits_for_running_task() {
    let dir = WorkDir::new("drain");
    let config_path = dir.write_config(SLOW_TASK);
    let config = TaskConfig::from_file(&config_path).expect("配置应可解析");
    let log_dir = dir.log_dir().to_string_lossy().to_string();

    // 任务刚开始就停机：把停机点压在「任务在飞」的窗口里
    let poll_dir = dir.path.clone();
    let shutdown = async move {
        let deadline = Instant::now() + Duration::from_secs(20);
        let log = poll_dir.join("logs").join("rust_task.log");
        while Instant::now() < deadline {
            if std::fs::read_to_string(&log)
                .map(|text| text.contains("[TASK_START] 任务: slow"))
                .unwrap_or(false)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };

    let started = Instant::now();
    run_scheduler(
        config,
        &config_path,
        &log_dir,
        dir.logger(),
        SchedulerOptions {
            dry_run: false,
            single_instance: false,
        },
        shutdown,
    )
    .await
    .expect("调度器应正常停机");
    let elapsed = started.elapsed();

    // 关键断言：返回瞬间快照，每个已开始的任务都必须已有结束记录
    let text = dir.log_text();
    let starts = text.matches("[TASK_START] 任务: slow").count();
    let ends = text.matches("[TASK_END] 任务: slow").count();
    assert!(starts >= 1, "应至少启动一次任务，实际日志:\n{text}");
    assert_eq!(
        starts, ends,
        "停机返回时仍存在未收尾的任务（start={starts}, end={ends}），说明停机没有等待运行中任务:\n{text}"
    );
    assert!(
        !text.contains("状态: FAILED"),
        "被停机等待的任务应正常完成，实际日志:\n{text}"
    );
    assert!(
        elapsed >= Duration::from_secs(2),
        "任务约需 4 秒，停机应等它跑完（实际耗时 {elapsed:?}）"
    );
}

/// `dry_run` 只校验配置，不得启动调度器、不得执行任何任务
#[tokio::test]
async fn dry_run_does_not_execute_tasks() {
    let dir = WorkDir::new("dryrun");
    let config_path = dir.write_config(ECHO_TASK);
    let config = TaskConfig::from_file(&config_path).expect("配置应可解析");
    let log_dir = dir.log_dir().to_string_lossy().to_string();

    run_scheduler(
        config,
        &config_path,
        &log_dir,
        dir.logger(),
        SchedulerOptions {
            dry_run: true,
            single_instance: false,
        },
        async {},
    )
    .await
    .expect("dry run 应正常返回");

    let text = dir.log_text();
    assert!(
        text.is_empty(),
        "dry run 不应执行任何任务，实际日志:\n{text}"
    );
}

/// 操作路径不存在**不得**阻止服务启动：启动只校验配置结构，路径可用性延后到执行时判定。
///
/// 这是一处刻意的语义选择：程序被卸载/升级改名、盘符未挂载、服务以 Local System 运行
/// 看不到其他用户的安装目录，都会让路径解析失败。若因此拒绝启动，一处失效连带所有
/// 任务停摆。现在服务照常启动，命中的那次任务记为失败，其他任务不受影响。
#[tokio::test]
async fn missing_action_path_does_not_block_start_and_fails_task() {
    let dir = WorkDir::new("badpath");
    let config_path = dir.write_config(
        r#"
[tasks.bad]
name = "bad"
cron = ["* * * * * *"]

[[tasks.bad.actions]]
path = "C:\\definitely_not_exists_xyz123.exe"
"#,
    );
    let config = TaskConfig::from_file(&config_path).expect("配置应可解析");
    let log_dir = dir.log_dir().to_string_lossy().to_string();

    // 等这次执行失败落盘后再停机
    let poll_dir = dir.path.clone();
    let shutdown = async move {
        let deadline = Instant::now() + Duration::from_secs(20);
        let log = poll_dir.join("logs").join("rust_task.log");
        while Instant::now() < deadline {
            if std::fs::read_to_string(&log)
                .map(|text| text.contains("[TASK_END] 任务: bad"))
                .unwrap_or(false)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };

    run_scheduler(
        config,
        &config_path,
        &log_dir,
        dir.logger(),
        SchedulerOptions {
            dry_run: false,
            single_instance: false,
        },
        shutdown,
    )
    .await
    .expect("路径不存在不应阻止调度器启动");

    let text = dir.log_text();
    assert!(
        text.contains("[TASK_START] 任务: bad"),
        "任务应照常被触发，实际日志:\n{text}"
    );
    assert!(
        text.contains("操作路径不存在"),
        "失败原因应指出路径不存在（而不是笼统的启动失败），实际日志:\n{text}"
    );
    assert!(
        text.contains("[TASK_END] 任务: bad | 状态: FAILED"),
        "该次任务应记为失败，实际日志:\n{text}"
    );
}

// ───────────────────────── 开机触发（boot_delay_secs） ─────────────────────────

/// 只配 `boot_delay_secs`、没有 cron 的任务，用于验证开机触发的门控与执行。
///
/// `boot_window_secs` 由参数决定，且必须写在所有表头之前（TOML 根级标量规则）：
/// - 正例给超大窗口，测试机无论已开机多久都判为「刚开机」；
/// - 反例给 1 秒窗口，测试进程必然在开机 1 秒之后才运行，必判为「不是刚开机」。
fn boot_task_config(window_secs: u64) -> String {
    format!(
        r#"boot_window_secs = {window_secs}

[tasks.boot]
name = "boot"
description = "集成测试：开机触发"
boot_delay_secs = 1

[[tasks.boot.actions]]
path = "cmd"
args = ["/c", "echo", "boot-fired"]
"#
    )
}

/// 判定为刚开机 → 启动 1 秒后执行一次，且整条链路（启动/执行/收尾）完整。
#[tokio::test]
async fn boot_trigger_fires_once_within_window() {
    let dir = WorkDir::new("boot-on");
    // 窗口 1 年：把「是否刚开机」的不确定性收到窗口配置上，用例不依赖真实开机时刻
    let config_path = dir.write_config(&boot_task_config(31_536_000));
    let config = TaskConfig::from_file(&config_path).expect("配置应可解析");
    let log_dir = dir.log_dir().to_string_lossy().to_string();

    let poll_dir = dir.path.clone();
    let shutdown = async move {
        let deadline = Instant::now() + Duration::from_secs(20);
        let log = poll_dir.join("logs").join("rust_task.log");
        while Instant::now() < deadline {
            if std::fs::read_to_string(&log)
                .map(|text| text.contains("[TASK_END] 任务: boot"))
                .unwrap_or(false)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };

    let started = Instant::now();
    run_scheduler(
        config,
        &config_path,
        &log_dir,
        dir.logger(),
        SchedulerOptions {
            dry_run: false,
            single_instance: false,
        },
        shutdown,
    )
    .await
    .expect("调度器应正常启动并在任务执行后停机");
    let elapsed = started.elapsed();

    let text = dir.log_text();
    // 说明：调度器自身的 `log::info!` 走全局 logger，测试进程未安装，不会落进文件日志。
    // 因此这里只断言可观测的行为（任务真的执行了几次），判定理由由 scheduler 单测覆盖。
    assert!(
        text.contains("[TASK_START] 任务: boot"),
        "开机触发应真正执行任务，实际日志:\n{text}"
    );
    assert!(
        text.contains("[TASK_END] 任务: boot | 状态: SUCCESS"),
        "任务应成功收尾，实际日志:\n{text}"
    );
    assert_eq!(
        text.matches("[TASK_START] 任务: boot").count(),
        1,
        "开机触发在一个进程内只执行一次，实际日志:\n{text}"
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "boot_delay_secs=1 应在秒级完成，实际耗时 {elapsed:?}"
    );
}

/// 距开机超过窗口 → 完全不参与：不登记、不执行、日志说明原因。
///
/// 这条用例锁住「不是程序一启动就触发」这个核心语义：同一个配置，只因为
/// 判定窗口不同，结果必须从「执行一次」变成「一次都不执行」。
#[tokio::test]
async fn boot_trigger_skipped_outside_window() {
    let dir = WorkDir::new("boot-off");
    // 窗口 1 秒：测试进程必然在开机 1 秒之后才起来，必定落在窗口之外
    let config_path = dir.write_config(&boot_task_config(1));
    let config = TaskConfig::from_file(&config_path).expect("配置应可解析");
    let log_dir = dir.log_dir().to_string_lossy().to_string();

    // 没有任何任务会触发，只能定时停机；5 秒足够走完好几轮 1 秒 tick
    let shutdown = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
    };

    run_scheduler(
        config,
        &config_path,
        &log_dir,
        dir.logger(),
        SchedulerOptions {
            dry_run: false,
            single_instance: false,
        },
        shutdown,
    )
    .await
    .expect("调度器应正常停机");

    let text = dir.log_text();
    assert!(
        !text.contains("[TASK_START]"),
        "窗口之外不得执行任务，实际日志:\n{text}"
    );
}
