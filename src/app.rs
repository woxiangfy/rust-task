//! 进程级编排：把「配置 → 日志 → 调度器 → 停机」这条链装配起来。
//!
//! 拆出本模块之前，这段编排住在 `main.rs` 里，而 `main.rs` 是二进制 crate ——
//! 集成测试无法复用它，`start → 触发 → 停机` 成了整个项目唯一没有自动化保护的
//! 主链路（只能真机上按 Ctrl+C 手测）。
//!
//! 现在：
//! - [`run_from_cli`] 是二进制入口唯一调用的函数（CLI 解析 + 分发）；
//! - [`run_scheduler`] 把停机信号变成参数，测试可以「任务跑完后主动停机」，
//!   从而断言完整的启动/触发/停机顺序。

use crate::cli::{self, Cli, Commands, ServerCommand};
use crate::config::TaskConfig;
use crate::logger::{init_cli_logger, init_logger, TaskLogger};
use anyhow::Context;
use std::future::Future;
use std::sync::Arc;

/// 调度器装配选项
#[derive(Debug, Clone, Copy)]
pub struct SchedulerOptions {
    /// 只做配置校验，不启动调度器
    pub dry_run: bool,
    /// 是否获取单实例互斥体。
    ///
    /// 集成测试**必须**置 false：互斥体名是进程外全局的（`Global\` 优先），
    /// 否则测试会与真实运行的调度器、或与并行执行的另一个用例互抢。
    pub single_instance: bool,
}

impl Default for SchedulerOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            single_instance: true,
        }
    }
}

/// 运行调度器，直到 `shutdown` future 完成。
///
/// 停机时先置停止标志、等待运行中的任务收尾（最多 30 秒宽限期），再等调度线程
/// 退出（上限见 `runtime::SCHEDULER_STOP_TIMEOUT`）。
///
/// `shutdown` 是参数而不是死等 Ctrl+C，集成测试据此在自己的时机触发停机。
pub async fn run_scheduler<F>(
    config: TaskConfig,
    config_path: &str,
    log_dir: &str,
    logger: Arc<TaskLogger>,
    options: SchedulerOptions,
    shutdown: F,
) -> anyhow::Result<()>
where
    F: Future<Output = ()>,
{
    log::info!("任务调度器启动");
    log::debug!("配置文件: {} | 日志目录: {}", config_path, log_dir);

    // 校验 / dry_run / 互斥 / Scheduler 创建 / spawn 统一由 runtime 装配；
    // CLI 只提供自己的日志通道与「守卫留在调用方」这一差异
    let observer = CliAssemblyObserver;
    let assembled = crate::runtime::assemble(
        config,
        config_path,
        logger,
        crate::runtime::AssembleOptions {
            dry_run: options.dry_run,
            single_instance: options.single_instance,
            guard_in_task: false,
        },
        &observer,
    )?;
    let Some(assembled) = assembled else {
        // dry_run：校验已通过，装配函数已记录退出日志
        return Ok(());
    };

    // CLI 路径的单实例守卫由本函数持有到停机返回（服务路径则移入调度任务）
    let _instance_guard = assembled.instance_guard;

    shutdown.await;

    log::info!("收到停止信号，正在关闭...");
    let finished = crate::runtime::shutdown(&assembled.scheduler, assembled.scheduler_handle).await;
    if finished {
        log::info!("服务已停止");
    } else {
        log::warn!(
            "调度器在 {} 秒内未完成收尾，放弃等待（进程退出后由系统回收）",
            crate::runtime::SCHEDULER_STOP_TIMEOUT.as_secs()
        );
    }

    Ok(())
}

/// CLI 路径的装配日志：全部走 `log::*`，与服务路径的 `logger.log_server_*` 分开。
struct CliAssemblyObserver;

impl crate::runtime::AssemblyObserver for CliAssemblyObserver {
    fn validation_passed(&self) {
        log::debug!("配置结构校验通过（凭据将在任务执行时验证）");
    }

    fn validation_failed(&self, error: &str) {
        log::error!("{}", error);
    }

    fn config_loaded(&self, config: &TaskConfig) {
        log::info!(
            "配置文件加载成功，共 {} 个任务，其中 {} 个已启用",
            config.task_count(),
            config.enabled_task_count()
        );
    }

    fn dry_run(&self) {
        log::info!("Dry run模式，退出");
    }

    fn mutex_acquired(&self) {
        log::debug!("已获取单实例互斥体，当前为唯一运行的调度器实例");
    }

    fn mutex_skipped(&self) {
        log::debug!("按选项跳过单实例互斥体（仅集成测试使用）");
    }

    fn mutex_failed(&self, error: &anyhow::Error) {
        log::error!("{}", error);
    }
}

/// 二进制入口：解析命令行并分发。
///
/// 进程是 `windows` 子系统（见 `main.rs`），启动时没有控制台：带参数（命令行用法）
/// 时先挂回父终端，`--help`、`list`、`start` 的输出才有人看得见；无参数即双击，
/// 不挂控制台，直接进图形面板。
///
/// 三条路径的「启动成本」刻意不同：
///
/// | 路径 | 是否建 tokio 运行时 | 原因 |
/// |------|--------------------|------|
/// | 双击（无子命令） | 否 | 纯 Win32 消息循环 + 只读 SCM 查询，用不到异步 |
/// | `validate` / `info` / `list` / `server …` | 否 | 一次性同步动作 |
/// | `start` | 是 | 调度器本身是 async 的（`tokio::spawn` + `tokio::time::sleep`） |
/// | `--run-as-service` | 由 `service` 模块在服务主体里自建 | 需要先注册 SCM 控制处理器 |
///
/// 此前入口是 `#[tokio::main]`，于是「双击看服务状态」也会拉起一个多线程运行时：
/// N 个工作线程（每个 2 MiB 栈）、IOCP 驱动、定时器轮，全部用来空转，而面板本身
/// 一个 `.await` 都没有。现在运行时下沉到真正需要它的地方。
pub fn run_from_cli() -> anyhow::Result<()> {
    // 必须先挂控制台再解析参数：clap 的 `--help`／参数错误是在 `parse` 里直接打印
    // 并退出的，晚一步就会黑屏无输出。服务模式同样走这里，但父进程（services.exe）
    // 没有控制台，挂接失败即是预期结果，不会留下副作用。
    if std::env::args_os().len() > 1 {
        crate::win32::console::attach_parent_console();
    }

    let cli = Cli::from_env();

    if cli.run_as_service {
        return run_service_entry(cli);
    }

    match cli.command {
        // 双击 exe（无子命令）直接进图形面板：看状态、注册/卸载、启停/重启。
        // 命令行用法仍在 `--help` 与各子命令里，不受影响。
        None => crate::ui::run(),
        Some(Commands::Start {
            config,
            console,
            log_file,
            log_dir,
            log_level,
            dry_run,
        }) => run_start(config, console, log_file, log_dir, log_level, dry_run),
        Some(Commands::Validate {
            config,
            verify_credentials,
        }) => {
            let _logger = init_cli_logger()?;
            crate::cmd::validate_config(&config, verify_credentials)
        }
        Some(Commands::User { command }) => match command {
            cli::UserCommand::Encrypt => crate::cmd::encrypt_password(),
        },
        Some(Commands::Info { config }) => {
            let _logger = init_cli_logger()?;
            crate::cmd::show_task_info(&config)
        }
        Some(Commands::List {
            config,
            enabled_only,
        }) => {
            let _logger = init_cli_logger()?;
            crate::cmd::list_tasks(&config, enabled_only)
        }
        Some(Commands::Server { command }) => handle_server_command(command),
    }
}

/// 服务形态入口（`--run-as-service`）。
///
/// 服务运行时工作目录是 `C:\Windows\System32`，配置文件与日志目录的相对路径
/// 必须在启动时就按程序目录展开。
fn run_service_entry(cli: Cli) -> anyhow::Result<()> {
    let result = run_service_entry_inner(cli);
    if let Err(e) = &result {
        // 服务形态没有控制台（stderr 写进 Session 0 的空设备），启动失败若不留痕，
        // 管理员在 SCM 里只看得到「错误 1053」，无从判断是配置写错还是路径不存在。
        // 这条上报与配置里的 [log] event_log 无关：配置本身读不出来时它更必须存在。
        crate::win32::event_log::report(log::Level::Error, &format!("服务启动失败: {:#}", e));
    }
    result
}

/// 服务入口的实际装配：配置 → 运行参数 → 交给 dispatcher。
fn run_service_entry_inner(cli: Cli) -> anyhow::Result<()> {
    let raw_config_path = cli
        .config
        .clone()
        .unwrap_or_else(|| cli::Args::DEFAULT_CONFIG.to_string());
    let config_path = cli::absolute_under_exe(&raw_config_path);
    let task_config = TaskConfig::from_file(&config_path)?;
    let args = cli.service_args(&config_path, &task_config)?;
    crate::service::run_as_service(&args)
}

/// `start` 子命令：唯一需要异步运行时的前台路径。
///
/// 运行时只在这里创建一次，`block_on` 覆盖「加载配置 → 调度 → 停机」整段生命周期；
/// 函数返回时运行时随之销毁，工作线程一并回收。
fn run_start(
    config: String,
    console: Option<String>,
    log_file: Option<String>,
    log_dir: Option<String>,
    log_level: Option<String>,
    dry_run: bool,
) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("rust-task-worker")
        .build()
        .context("创建异步运行时失败")?;

    runtime.block_on(start_command(
        config, console, log_file, log_dir, log_level, dry_run,
    ))
}

/// `start` 子命令的异步主体。
async fn start_command(
    config: String,
    console: Option<String>,
    log_file: Option<String>,
    log_dir: Option<String>,
    log_level: Option<String>,
    dry_run: bool,
) -> anyhow::Result<()> {
    let task_config = TaskConfig::from_file(&config)?;

    // 四项运行参数与 `--run-as-service` 共用同一份解析（含 log_dir 的 exe 目录展开）
    let args = cli::Args::resolve(
        config,
        console.as_ref(),
        log_file.as_ref(),
        log_dir.as_ref(),
        log_level.as_ref(),
        &task_config,
    )?;

    let logger = init_logger(
        args.logger_config(),
        args.log_level,
        args.level_origin(),
        args.log_event_log,
    )?;
    log::debug!(
        "控制台输出: {} | 文件日志: {} | 日志级别: {}",
        if args.console { "启用" } else { "禁用" },
        if args.log_file { "启用" } else { "禁用" },
        args.log_level
    );

    run_scheduler(
        task_config,
        &args.config,
        &args.log_dir,
        Arc::new(logger),
        SchedulerOptions {
            dry_run,
            single_instance: true,
        },
        wait_for_ctrl_c(),
    )
    .await
}

/// Ctrl+C 停机信号。
///
/// 监听失败（极少见：无控制台的会话）时立即返回，即立刻走停机流程 ——
/// 不能让进程因为拿不到信号处理能力而彻底失去停止手段。
async fn wait_for_ctrl_c() {
    log::info!("按 Ctrl+C 停止服务");
    if let Err(e) = tokio::signal::ctrl_c().await {
        log::error!("无法监听Ctrl+C信号: {}，将立即停机", e);
    }
}

fn handle_server_command(command: ServerCommand) -> anyhow::Result<()> {
    match command {
        ServerCommand::Install { config, start_type } => {
            let options = crate::service::InstallOptions::new(
                config
                    .unwrap_or_else(|| crate::service::InstallOptions::DEFAULT_CONFIG.to_string()),
            );
            // 启动类型在进入服务层之前解析：非法取值属于命令行错误，
            // 不该等到打开 SCM 之后才报出来
            let start_type = crate::win32::service_config::ServiceStartType::parse(&start_type)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "无效的 --start-type '{}'，可选值: {}",
                        start_type,
                        crate::win32::service_config::ServiceStartType::CHOICES
                    )
                })?;
            crate::service::install_service(&options, start_type)
        }
        ServerCommand::Uninstall => crate::service::uninstall_service(),
        ServerCommand::Start => crate::service::start_service(),
        ServerCommand::Stop => crate::service::stop_service(),
        ServerCommand::Restart => crate::service::restart_service(),
        ServerCommand::Status => crate::service::check_service_status(),
    }
}
