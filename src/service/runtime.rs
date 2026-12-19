//! 服务形态运行时：`windows-service` dispatcher、SCM 状态上报与调度器生命周期。
//!
//! 装配与停机复用 `crate::runtime`，本模块只负责 SCM 侧的控制处理器、
//! checkpoint 上报和服务日志通道。

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use tokio::runtime::Runtime;
use tokio::sync::oneshot;
use windows_service::{
    define_windows_service,
    service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle},
    service_dispatcher,
};

use crate::cli::Args;
use crate::config::TaskConfig;
use crate::logger::{init_logger, TaskLogger};
use crate::scheduler::Scheduler;

use super::SERVICE_NAME;

/// StartPending 阶段告知 SCM 的预计启动上限：配置加载/互斥获取/调度器 spawn
/// 均为快速操作，30 秒足以覆盖磁盘繁忙与杀毒扫描场景
const START_WAIT_HINT_SECS: u64 = 30;

/// StopPending 阶段告知 SCM 的预计停止上限：停机要等正在运行的任务收尾，
/// 宽限期 30 秒 + 进程清理余量，30 秒的 hint 与之一致。
const STOP_WAIT_HINT_SECS: u64 = 30;

/// 停机期间上报 StopPending 的间隔（毫秒）。
///
/// 不报 checkpoint 的后果是实打实的：`ControlService(STOP)` 之后 SCM 只等
/// 一次 wait_hint 就认定「服务无响应」，随后强杀进程——正在收尾的任务进程
/// 就失去 Job Object 之外的清理机会。2 秒一次 × 30 秒 hint 留足余量。
const STOP_REPORT_INTERVAL_MS: u64 = 2_000;

/// 停止标记的轮询粒度（毫秒）：停机完成后不必再空等一整个上报间隔。
const STOP_FLAG_POLL_MS: u64 = 50;

static SHUTDOWN_TX: Mutex<Option<oneshot::Sender<()>>> = Mutex::new(None);
static SERVICE_ARGS: OnceLock<Args> = OnceLock::new();

define_windows_service!(ffi_service_main, service_main);

pub(crate) fn run_as_service(args: &Args) -> Result<()> {
    SERVICE_ARGS.set(args.clone()).unwrap_or(());
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
        .context("Failed to start service dispatcher")?;
    Ok(())
}

fn service_main(_arguments: Vec<OsString>) {
    if let Err(e) = run_service() {
        eprintln!("Service error: {}", e);
        // stderr 在 Session 0 没有接收方；日志器本身也可能初始化失败
        //（日志目录不可写是本服务最典型的启动失败原因），此时事件日志是唯一出口
        crate::win32::event_log::report(log::Level::Error, &format!("服务运行失败: {:#}", e));
    }
}

/// 向 SCM 上报 StartPending 进度。checkpoint 必须非零并随阶段递增（1→2→3），
/// SCM 据此重置 wait_hint 计时，区分"正在启动"与"进程静默挂死"。
fn report_start_pending(status_handle: &ServiceStatusHandle, checkpoint: u32) -> Result<()> {
    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::StartPending,
        controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint,
        wait_hint: std::time::Duration::from_secs(START_WAIT_HINT_SECS),
        process_id: None,
    })?;
    Ok(())
}

/// 向 SCM 上报 Stopped 并携带非零 Win32 退出码（启动失败路径）。
/// 返回上报本身的结果，调用方忽略即可（失败已无进一步恢复手段）。
fn report_stopped_with_error(status_handle: &ServiceStatusHandle) {
    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        // 非零退出码让 SCM/事件查看器明确呈现"服务启动失败"，
        // 而不是只看到 Running 一闪而过的进程静默死亡
        exit_code: ServiceExitCode::Win32(
            windows_sys::Win32::Foundation::ERROR_EXCEPTION_IN_SERVICE,
        ),
        checkpoint: 0,
        wait_hint: std::time::Duration::default(),
        process_id: None,
    });
}

/// 构造 StopPending 状态（纯函数，便于单测字段）。
///
/// checkpoint 必须**非零且单调递增**：SCM 用它判断「服务还在动」；一旦回退或归零，
/// 有的 Windows 版本会直接判定服务挂死。
fn stop_pending_status(checkpoint: u32) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::StopPending,
        // 停止过程中不再接受 STOP（已收到），但仍接受 SHUTDOWN：关机可能在此之前发生
        controls_accepted: ServiceControlAccept::SHUTDOWN,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint,
        wait_hint: std::time::Duration::from_secs(STOP_WAIT_HINT_SECS),
        process_id: None,
    }
}

/// checkpoint 递增：跳过 0（0 表示「不使用 checkpoint」），溢出后回到 1。
fn next_checkpoint(current: u32) -> u32 {
    current.wrapping_add(1).max(1)
}

/// 停机期间的 checkpoint 上报线程。
///
/// `windows-service` 的状态句柄是 Copy + Send + Sync 的裸句柄，因此可以用独立线程
/// 周期性上报，而不必把 `runtime::shutdown` 的等待逻辑拆成一堆回调。
/// drop 时停止线程并 join：确保「已上报 Stopped」之前不会再有并发的 StopPending，
/// 否则 SCM 可能收到「Stopped 之后又 StopPending」的乱序状态。
struct StopProgressReporter {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StopProgressReporter {
    /// 启动上报线程：立即报 checkpoint 1，之后每 [`STOP_REPORT_INTERVAL_MS`] 递增一次。
    fn start(status_handle: ServiceStatusHandle) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut checkpoint = 0u32;
            loop {
                checkpoint = next_checkpoint(checkpoint);
                let _ = status_handle.set_service_status(stop_pending_status(checkpoint));
                // 分段轮询停止标记：停机很快结束时不必再等满一个上报间隔
                let mut waited = 0u64;
                while waited < STOP_REPORT_INTERVAL_MS {
                    if stop_flag.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(STOP_FLAG_POLL_MS));
                    waited += STOP_FLAG_POLL_MS;
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    /// 停止上报并等待线程退出（幂等：重复调用只是 handle 已为空）
    fn finish(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StopProgressReporter {
    fn drop(&mut self) {
        // serve_until_shutdown 提前返回（panic/取消）时也要停掉线程
        self.finish();
    }
}

fn run_service() -> Result<()> {
    let args = SERVICE_ARGS
        .get()
        .cloned()
        .unwrap_or_else(Args::default_for_service);

    let log_level = args.log_level;

    let logger = init_logger(
        args.logger_config(),
        log_level,
        args.level_origin(),
        args.log_event_log,
    )?;

    log::info!("Rust Task Service starting...");
    log::debug!(
        "Configuration file: {} | Log directory: {}",
        args.config,
        args.log_dir
    );

    let status_handle = service_control_handler::register(SERVICE_NAME, handle_control)
        .context("Failed to register service control handler")?;

    // checkpoint 1：控制处理器已注册，进入启动流程
    report_start_pending(&status_handle, 1)?;

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    // 毒锁时恢复内部值，保证服务关闭通道总能被设置
    *SHUTDOWN_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(shutdown_tx);

    let runtime = match Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            log::error!("Failed to create Tokio runtime: {}", e);
            report_stopped_with_error(&status_handle);
            return Err(anyhow::anyhow!("Failed to create Tokio runtime: {}", e));
        }
    };

    // 启动阶段：加载/校验配置 → 单实例互斥 → 调度器 spawn。
    // 只有本阶段全部成功才上报 Running；任一失败上报非零退出码后退出，
    // 修复旧实现"先报 Running 再做初始化，配置错误时 SCM 只看到快速死亡"的问题。
    let started = runtime.block_on(start_scheduler(
        &args,
        Arc::new(logger.clone()),
        &status_handle,
    ));

    let (scheduler, scheduler_handle) = match started {
        Ok(pair) => pair,
        Err(e) => {
            log::error!("Rust Task Service failed to start: {:#}", e);
            report_stopped_with_error(&status_handle);
            log::info!("Rust Task Service stopped (startup failed)");
            return Err(e);
        }
    };
    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: std::time::Duration::default(),
        process_id: None,
    })?;

    // 稳态：阻塞至收到停止/关机信号，随后优雅停止调度器并等待任务清理
    runtime.block_on(serve_until_shutdown(
        scheduler,
        scheduler_handle,
        shutdown_rx,
        Arc::new(logger.clone()),
        status_handle,
    ));

    // 停机期间的 StopPending 已由上报线程逐次发出（checkpoint 递增）。
    // 这里**不能**再补一次 checkpoint=0 的 StopPending：checkpoint 回退会被 SCM
    // 当作状态机异常，且此时进程已收尾完毕，只差最后一条 Stopped。
    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: std::time::Duration::default(),
        process_id: None,
    })?;

    log::info!("Rust Task Service stopped");
    Ok(())
}

/// 服务启动阶段：加载/校验配置、获取单实例互斥体、构造调度器并把调度循环
/// spawn 出去。仅当返回 Ok 时调用方才应向 SCM 上报 Running。
///
/// 关键步骤前上报 checkpoint 2（加载配置）与 3（启动调度器），让 SCM 能看到
/// 启动进度。SetServiceStatus 为快速的本地 SCM 管道调用，此处处于多线程
/// runtime，偶发同步调用不影响其他 worker。
async fn start_scheduler(
    args: &Args,
    logger: Arc<TaskLogger>,
    status_handle: &ServiceStatusHandle,
) -> Result<(Arc<Scheduler>, tokio::task::JoinHandle<()>)> {
    // checkpoint 2：开始加载并校验配置
    report_start_pending(status_handle, 2)?;

    let config_path = args.config.clone();

    let task_config = TaskConfig::from_file(&config_path).context("Failed to load task config")?;

    // 校验之后的装配与 CLI `start` 共用同一份实现。服务侧差异通过 observer
    // （日志走服务日志通道、spawn 前上报 checkpoint 3）与 guard_in_task
    // （互斥体守卫移入调度任务）表达，其余步骤不再各写一份。
    let observer = ServiceAssemblyObserver {
        logger: logger.as_ref(),
        status_handle,
        config_path: &config_path,
    };
    let assembled = crate::runtime::assemble(
        task_config,
        &config_path,
        Arc::clone(&logger),
        crate::runtime::AssembleOptions {
            dry_run: false,
            single_instance: true,
            guard_in_task: true,
        },
        &observer,
    )?
    .context("服务启动装配未返回调度器（dry_run 不应出现在服务路径）")?;

    Ok((assembled.scheduler, assembled.scheduler_handle))
}

/// 服务路径的装配日志：启动进度走 SCM checkpoint，文本走服务日志通道，
/// 与 CLI 的 `log::*` 刻意分开。
struct ServiceAssemblyObserver<'a> {
    logger: &'a TaskLogger,
    status_handle: &'a ServiceStatusHandle,
    config_path: &'a str,
}

impl crate::runtime::AssemblyObserver for ServiceAssemblyObserver<'_> {
    fn before_spawn(&self) -> Result<()> {
        // checkpoint 3：资源就绪，启动调度循环
        report_start_pending(self.status_handle, 3)
    }

    fn validation_failed(&self, error: &str) {
        self.logger.log_server_info(error);
    }

    fn config_loaded(&self, _config: &TaskConfig) {
        self.logger.log_server_start(self.config_path);
    }

    fn mutex_acquired(&self) {
        self.logger
            .log_server_info("已获取单实例互斥体，当前为唯一运行的调度器实例");
    }

    fn mutex_failed(&self, error: &anyhow::Error) {
        self.logger.log_server_info(&error.to_string());
    }
}

/// 服务稳态阶段：阻塞等待停止/关机信号，随后优雅停止调度器并等待任务清理
/// （30 秒宽限期 + 进程清理余量）。
///
/// 等待期间必须**持续**向 SCM 上报 StopPending 且 checkpoint 递增：`windows-service`
/// 只在收到控制码时回一次状态，SCM 的 wait_hint 到期后就认为服务挂死并强杀，
/// 正在收尾的任务进程会连带被杀掉。上报交给独立线程（[`StopProgressReporter`]），
/// 停机逻辑本身保持线性。
async fn serve_until_shutdown(
    scheduler: Arc<Scheduler>,
    scheduler_handle: tokio::task::JoinHandle<()>,
    shutdown_rx: oneshot::Receiver<()>,
    logger: Arc<TaskLogger>,
    status_handle: ServiceStatusHandle,
) {
    let _ = shutdown_rx.await;
    logger.log_server_info("收到停止信号，正在关闭服务...");

    // 先起上报线程再等任务收尾：顺序反了就会有一段「既没 checkpoint、又在等任务」的空窗
    let mut progress = StopProgressReporter::start(status_handle);

    // 与 CLI 共用停机实现（stop + 35 秒宽限期）；服务路径历史上不区分是否超时
    let _ = crate::runtime::shutdown(&scheduler, scheduler_handle).await;

    // 必须在最终 Stopped 之前停掉上报线程，否则可能出现「Stopped 之后又 StopPending」
    progress.finish();

    logger.log_server_stop();
}

fn handle_control(control: ServiceControl) -> ServiceControlHandlerResult {
    match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            log::info!(
                "Received {} control signal",
                if control == ServiceControl::Stop {
                    "stop"
                } else {
                    "shutdown"
                }
            );
            // 毒锁时恢复内部值：控制处理器是 SCM 唯一的停机入口，若在这里静默失败，
            // 服务会一直等到 SCM 的 wait_hint 到期被强杀，正在收尾的任务进程被连带杀掉。
            // 这与 `run_service` 设置通道时的处理保持一致。
            let mut tx = SHUTDOWN_TX.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sender) = tx.take() {
                let _ = sender.send(());
            }
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 控制处理器的契约：
    /// - Stop/Shutdown 必须把关闭信号送出去，并**取走**通道（第二次 Stop 不能再发，
    ///   否则调度器的 shutdown 接收端会被重复触发）；
    /// - Interrogate 回 NoError（SCM 询问状态必须立刻应答）；
    /// - Pause/Continue 等未实现的控制码必须回 NotImplemented，让 SCM 知道本服务
    ///   不支持，而不是假装接受后状态永远不变。
    ///
    /// 两个通道用例合并在一个测试里：`SHUTDOWN_TX` 是进程级静态量，
    /// 拆成两个并行测试会互相覆盖对方的发送端。
    #[test]
    fn test_handle_control_semantics() {
        // 1) Stop：送出关闭信号并取走通道
        let (tx, mut rx) = oneshot::channel();
        *SHUTDOWN_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);

        assert!(matches!(
            handle_control(ServiceControl::Stop),
            ServiceControlHandlerResult::NoError
        ));
        assert!(rx.try_recv().is_ok(), "Stop 必须向稳态等待方发送关闭信号");

        // 通道已被取走：重复 Stop 不得 panic，也不再有可发的信号
        assert!(matches!(
            handle_control(ServiceControl::Stop),
            ServiceControlHandlerResult::NoError
        ));

        // 2) Interrogate 必须立刻应答；未实现的控制码必须明确拒绝
        assert!(matches!(
            handle_control(ServiceControl::Interrogate),
            ServiceControlHandlerResult::NoError
        ));
        assert!(matches!(
            handle_control(ServiceControl::Pause),
            ServiceControlHandlerResult::NotImplemented
        ));

        // 3) Shutdown（关机）与 Stop 走同一路径：关机时也必须优雅停机，
        //    否则任务进程会被系统直接杀掉、失去 Job Object 之外的清理机会
        let (tx, mut rx) = oneshot::channel();
        *SHUTDOWN_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        assert!(matches!(
            handle_control(ServiceControl::Shutdown),
            ServiceControlHandlerResult::NoError
        ));
        assert!(rx.try_recv().is_ok(), "Shutdown 必须送出关闭信号");
    }

    #[test]
    fn test_stop_pending_status_carries_increasing_checkpoint() {
        // SCM 的判据：StopPending 必须带非零 checkpoint 且单调递增，
        // 否则 wait_hint 只被读一次，到期就强杀进程
        let first = stop_pending_status(next_checkpoint(0));
        assert_eq!(first.current_state, ServiceState::StopPending);
        assert_eq!(first.checkpoint, 1, "首次上报必须是 checkpoint 1 而非 0");
        assert_eq!(
            first.wait_hint,
            std::time::Duration::from_secs(STOP_WAIT_HINT_SECS),
            "wait_hint 必须覆盖任务收尾宽限期"
        );
        // 停机中不再接受 STOP（已在停），但仍接受 SHUTDOWN
        assert!(!first.controls_accepted.contains(ServiceControlAccept::STOP));
        assert!(first
            .controls_accepted
            .contains(ServiceControlAccept::SHUTDOWN));

        let mut checkpoint = 1u32;
        for expected in 2..=5 {
            checkpoint = next_checkpoint(checkpoint);
            assert_eq!(checkpoint, expected, "checkpoint 必须严格递增");
        }
    }

    #[test]
    fn test_next_checkpoint_skips_zero_after_overflow() {
        // 0 在 SCM 语义里表示「不使用 checkpoint」，回绕后必须跳过它
        assert_eq!(next_checkpoint(0), 1);
        assert_eq!(next_checkpoint(u32::MAX), 1);
        assert_eq!(next_checkpoint(1), 2);
    }
}
