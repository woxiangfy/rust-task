//! 服务/命令行共用的「启动装配 + 停机收尾」。
//!
//! 收敛前 `app::run_scheduler` 与 `service::windows_service::start_scheduler` 各自
//! 维护了一份几乎相同的序列：`validate_for_startup` → 单实例互斥 → `Scheduler::new`
//! → `tokio::spawn(start)` → 停机 `stop` + 宽限期。两份实现的差别只在这些**有意
//! 保留的分叉**上：
//!
//! | 差异 | CLI（`app`） | 服务（`service`） |
//! |------|--------------|-------------------|
//! | `dry_run` | 校验后直接退出 | 不使用（恒为 false） |
//! | 互斥体守卫位置 | 由调用方持有到停机返回 | 移入调度任务，随 `start()` 存活 |
//! | 启动进度上报 | 无 | SCM checkpoint 2/3 |
//! | 日志通道 | `log::*` | `logger.log_server_*` |
//!
//! 这些分叉通过 [`AssemblyObserver`] 与 [`AssembleOptions`] 显式表达，其余步骤
//! 只有这一份实现。

use crate::config::TaskConfig;
use crate::logger::TaskLogger;
use crate::scheduler::Scheduler;
use crate::single_instance::SingleInstance;
use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;

/// 停机时等待调度线程收尾的上限：30 秒任务宽限期 + 进程清理余量。
pub(crate) const SCHEDULER_STOP_TIMEOUT: Duration = Duration::from_secs(35);

/// 装配选项。默认值与 CLI 路径一致。
#[derive(Debug, Clone, Copy)]
pub(crate) struct AssembleOptions {
    /// 只做配置校验，不启动调度器
    pub dry_run: bool,
    /// 是否获取单实例互斥体（集成测试必须置 false，避免抢真实实例）
    pub single_instance: bool,
    /// 守卫归宿：`false` 返回给调用方持有；`true` 移入调度任务
    pub guard_in_task: bool,
}

/// 装配完成后的句柄。
pub(crate) struct RuntimeAssembly {
    pub scheduler: Arc<Scheduler>,
    pub scheduler_handle: tokio::task::JoinHandle<()>,
    /// 仅 `guard_in_task = false` 时返回，调用方须持有到停机完成
    pub instance_guard: Option<SingleInstance>,
}

/// 启动阶段的可观测点。调用方按自己的日志通道/SCM 上报方式实现，
/// 默认实现是空操作，避免为「不需要某个点」的入口写一堆空方法。
pub(crate) trait AssemblyObserver {
    /// 调度器即将 spawn（服务据此上报 checkpoint 3；失败则中止启动）
    fn before_spawn(&self) -> Result<()> {
        Ok(())
    }
    /// 配置结构校验通过
    fn validation_passed(&self) {}
    /// 配置校验失败（`error` 已带「配置验证失败: 」前缀）
    fn validation_failed(&self, _error: &str) {}
    /// 配置已加载（服务写启动日志，CLI 打印任务计数）
    fn config_loaded(&self, _config: &TaskConfig) {}
    /// `dry_run`：只校验，不启动
    fn dry_run(&self) {}
    /// 单实例互斥体已获取
    fn mutex_acquired(&self) {}
    /// 按选项跳过互斥体
    fn mutex_skipped(&self) {}
    /// 互斥体获取失败（调用方记录各自的日志后由本函数返回 Err）
    fn mutex_failed(&self, _error: &anyhow::Error) {}
}

/// 校验配置 → （dry_run 早退）→ 单实例 → 构造调度器 → spawn。
///
/// 返回 `Ok(None)` 表示 `dry_run`：校验已通过，调用方无需再做任何事。
pub(crate) fn assemble(
    config: TaskConfig,
    config_path: &str,
    logger: Arc<TaskLogger>,
    options: AssembleOptions,
    observer: &dyn AssemblyObserver,
) -> Result<Option<RuntimeAssembly>> {
    // 启动阶段只做结构性校验，不检查路径、不调用 LogonUserW：
    // - 路径：程序是否安装会随环境变化，一处路径失效不该让整台机器的所有任务停摆，
    //   改为下面的告警，真正的拦截在任务执行时（起不来即该次任务失败）；
    // - 口令：避免错误口令在每次启动/热重载时产生失败登录记录而触发 AD 账户锁定，
    //   凭据正确性延后到任务实际执行时验证
    if let Err(error) = config.validate_for_startup() {
        let message = format!("配置验证失败: {}", error);
        observer.validation_failed(&message);
        return Err(anyhow::anyhow!(message));
    }
    observer.validation_passed();

    // 路径可用性降级为告警：让管理员在启动日志里就能看到隐患，但不阻断启动
    for warning in config.path_warnings(&crate::path_resolver::SystemPathEnv) {
        log::warn!("{}；服务继续启动，该操作执行时将失败", warning);
    }

    observer.config_loaded(&config);

    if options.dry_run {
        observer.dry_run();
        return Ok(None);
    }

    // 单实例互斥：防止 CLI 与系统服务（或两个 CLI）同时运行导致任务重复触发。
    let instance_guard = if options.single_instance {
        match SingleInstance::acquire() {
            Ok(guard) => {
                observer.mutex_acquired();
                Some(guard)
            }
            Err(error) => {
                observer.mutex_failed(&error);
                return Err(error);
            }
        }
    } else {
        observer.mutex_skipped();
        None
    };

    let concurrency_limit = config.concurrency_limit;
    let scheduler = Arc::new(Scheduler::new(
        config,
        logger,
        concurrency_limit,
        config_path.to_string(),
    ));

    let (scheduler_handle, instance_guard) =
        spawn_with_guard(&scheduler, instance_guard, options.guard_in_task, observer)?;

    Ok(Some(RuntimeAssembly {
        scheduler,
        scheduler_handle,
        instance_guard,
    }))
}

/// 按守卫归宿接管实例守卫，并在 `before_spawn` 成功后 spawn 调度任务。
///
/// `before_spawn` 失败时守卫随本函数局部变量释放，不创建任务；成功且
/// `guard_in_task = true` 时守卫移入任务，随 `start()` 存活，任务结束后释放。
/// 泛型只为让测试注入可观测的假守卫，生产路径传入的仍是 `SingleInstance`。
fn spawn_with_guard<G: Send + 'static>(
    scheduler: &Arc<Scheduler>,
    guard: Option<G>,
    guard_in_task: bool,
    observer: &dyn AssemblyObserver,
) -> Result<(tokio::task::JoinHandle<()>, Option<G>)> {
    observer.before_spawn()?;

    // 守卫归宿是两条入口的既有差异：CLI 需要它活到停机返回（服务停机时调度任务
    // 自身就是最后持有者）。这里按选项分配，不改变任何一条路径的持有期。
    let (guard_for_task, guard_for_caller) = if guard_in_task {
        (guard, None)
    } else {
        (None, guard)
    };
    let scheduler_task = Arc::clone(scheduler);
    let scheduler_handle = tokio::spawn(async move {
        let _instance_guard = guard_for_task;
        scheduler_task.start().await;
    });

    Ok((scheduler_handle, guard_for_caller))
}

/// 停机：先置停止标志、等待运行中的任务收尾（最多 30 秒宽限期），再等调度线程
/// 退出（上限 [`SCHEDULER_STOP_TIMEOUT`]）。返回调度线程是否在时限内收尾；
/// 日志文案与宽限期告警由调用方各自决定。
pub(crate) async fn shutdown(
    scheduler: &Arc<Scheduler>,
    scheduler_handle: tokio::task::JoinHandle<()>,
) -> bool {
    scheduler.stop().await;
    tokio::time::timeout(SCHEDULER_STOP_TIMEOUT, scheduler_handle)
        .await
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logger::LoggerConfig;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    /// 记录装配过程中按顺序发生的可观测点，用来断言早退路径没有走后续步骤。
    #[derive(Default)]
    struct RecordingObserver {
        events: Mutex<Vec<&'static str>>,
        /// 模拟服务路径 checkpoint 上报失败
        fail_before_spawn: bool,
    }

    impl RecordingObserver {
        fn push(&self, event: &'static str) {
            self.events.lock().unwrap().push(event);
        }

        fn events(&self) -> Vec<&'static str> {
            self.events.lock().unwrap().clone()
        }
    }

    impl AssemblyObserver for RecordingObserver {
        fn before_spawn(&self) -> Result<()> {
            self.push("before_spawn");
            if self.fail_before_spawn {
                return Err(anyhow::anyhow!("模拟 before_spawn 失败"));
            }
            Ok(())
        }
        fn validation_passed(&self) {
            self.push("validation_passed");
        }
        fn validation_failed(&self, _error: &str) {
            self.push("validation_failed");
        }
        fn config_loaded(&self, _config: &TaskConfig) {
            self.push("config_loaded");
        }
        fn dry_run(&self) {
            self.push("dry_run");
        }
        fn mutex_acquired(&self) {
            self.push("mutex_acquired");
        }
        fn mutex_skipped(&self) {
            self.push("mutex_skipped");
        }
        fn mutex_failed(&self, _error: &anyhow::Error) {
            self.push("mutex_failed");
        }
    }

    fn logger() -> Arc<TaskLogger> {
        Arc::new(
            TaskLogger::new_with_config(LoggerConfig {
                enable_console: false,
                enable_file: false,
                ..Default::default()
            })
            .expect("创建测试日志器"),
        )
    }

    /// 只有 `[tasks]` 的空配置：结构校验可通过，且不会真的触发任何任务。
    fn empty_config() -> TaskConfig {
        toml::from_str("[tasks]\n").expect("空配置应可解析")
    }

    fn options(dry_run: bool) -> AssembleOptions {
        AssembleOptions {
            dry_run,
            // 测试统一跳过全局互斥体，避免与真实实例/并行用例互抢
            single_instance: false,
            guard_in_task: false,
        }
    }

    /// 可观测 Drop 的假守卫：验证 `guard_in_task` 的两条归宿。
    #[derive(Debug)]
    struct FakeGuard(Arc<AtomicBool>);

    impl Drop for FakeGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn scheduler() -> Arc<Scheduler> {
        let config = empty_config();
        let concurrency_limit = config.concurrency_limit;
        Arc::new(Scheduler::new(
            config,
            logger(),
            concurrency_limit,
            "tasks.toml".to_string(),
        ))
    }

    #[tokio::test]
    async fn guard_in_task_lives_until_scheduler_stops() {
        let scheduler = scheduler();
        let dropped = Arc::new(AtomicBool::new(false));
        let observer = RecordingObserver::default();

        let (handle, caller_guard) = spawn_with_guard(
            &scheduler,
            Some(FakeGuard(Arc::clone(&dropped))),
            true,
            &observer,
        )
        .expect("before_spawn 应通过");
        assert!(
            caller_guard.is_none(),
            "guard_in_task=true 时守卫不得留给调用方"
        );

        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!dropped.load(Ordering::SeqCst), "守卫应随调度任务存活");

        scheduler.stop().await;
        handle.await.expect("调度任务应正常结束");
        assert!(dropped.load(Ordering::SeqCst), "调度任务结束后守卫应被释放");
    }

    #[tokio::test]
    async fn before_spawn_error_releases_guard_without_spawn() {
        let scheduler = scheduler();
        let dropped = Arc::new(AtomicBool::new(false));
        let observer = RecordingObserver {
            fail_before_spawn: true,
            ..Default::default()
        };

        let result = spawn_with_guard(
            &scheduler,
            Some(FakeGuard(Arc::clone(&dropped))),
            true,
            &observer,
        );
        let error = result.expect_err("before_spawn 失败时装配必须中止");
        assert!(error.to_string().contains("模拟 before_spawn 失败"));

        // 守卫在 spawn 之前就随局部变量释放；若错误地先 spawn 再上报，守卫会
        // 留在任务里，这里会读到 false，且调用方也拿不到任务句柄（result 为 Err）
        assert!(
            dropped.load(Ordering::SeqCst),
            "before_spawn 失败后守卫必须立即释放"
        );
        assert_eq!(observer.events(), vec!["before_spawn"]);
    }

    #[tokio::test]
    async fn dry_run_stops_before_mutex_and_spawn() {
        let observer = RecordingObserver::default();
        let assembled = assemble(
            empty_config(),
            "tasks.toml",
            logger(),
            options(true),
            &observer,
        )
        .expect("dry run 应正常返回");

        assert!(assembled.is_none(), "dry run 不得返回调度器句柄");
        // 关键差异：dry run 在校验后立即退出，不碰互斥体、不 spawn
        assert_eq!(
            observer.events(),
            vec!["validation_passed", "config_loaded", "dry_run"]
        );
    }

    #[tokio::test]
    async fn invalid_config_fails_before_mutex_and_spawn() {
        let config: TaskConfig =
            toml::from_str("concurrency_limit = 0\n[tasks]\n").expect("配置应可解析");
        let observer = RecordingObserver::default();
        let result = assemble(config, "tasks.toml", logger(), options(false), &observer);
        assert!(result.is_err(), "非法配置必须在装配阶段失败");
        let error = result.err().expect("已断言为 Err");

        assert!(
            error.to_string().contains("配置验证失败"),
            "错误应带统一前缀：{error}"
        );
        assert_eq!(observer.events(), vec!["validation_failed"]);
    }

    #[tokio::test]
    async fn normal_path_reaches_spawn_and_shutdown_completes() {
        let observer = RecordingObserver::default();
        let assembled = assemble(
            empty_config(),
            "tasks.toml",
            logger(),
            options(false),
            &observer,
        )
        .expect("正常配置应完成装配")
        .expect("非 dry run 应返回调度器句柄");

        // 互斥体跳过与 spawn 前的可观测点都发生了，说明走的是完整装配
        assert_eq!(
            observer.events(),
            vec![
                "validation_passed",
                "config_loaded",
                "mutex_skipped",
                "before_spawn"
            ]
        );
        // CLI 路径的守卫归调用方（此处未启用互斥体，因此为 None）
        assert!(assembled.instance_guard.is_none());

        // 让 spawn 的调度循环先跑起来，再走共享停机路径
        tokio::time::sleep(Duration::from_millis(10)).await;
        let finished = shutdown(&assembled.scheduler, assembled.scheduler_handle).await;
        assert!(finished, "空配置的调度器应在宽限期内退出");
    }
}
