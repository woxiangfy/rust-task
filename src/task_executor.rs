//! 任务执行器：Cron 触发后的任务/操作编排与进程生命周期管理。
//!
//! 子模块分工：
//! - [`process`]：默认用户进程启动、PID 查询、进程树收集与强制终止；
//! - [`output`]：进程输出解码（UTF-8/GBK）与退出结果处理；
//! - [`shutdown`]：超时/停止时按 关闭命令 → 窗口消息 → 强制终止 清理进程；
//! - [`run_as`]：以指定用户身份（`CreateProcessAsUserW`）启动并等待/分离进程。

mod output;
mod process;
mod run_as;
mod shutdown;

use crate::config::{Action, ExecutionMode, Task, UserConfig};
use crate::logger::TaskLogger;
use output::{handle_process_output, prepare_debug_paths, wait_capturing_tail};
use process::{
    assign_process_to_job, create_kill_on_close_job, get_pids_by_name,
    kill_process_by_name_filtered, pid_matches_program, spawn_process, terminate_job, JobHandle,
};
use run_as::{execute_as_user, spawn_process_as_user_detached};
use shutdown::terminate_process_with_grace;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;

/// 全局超时后等待 action 任务收尾的宽限期。
///
/// 子进程此时已被 Job/按名终止，正常收尾是毫秒级；5 秒只为兜住「进程不响应终止」
/// 的极端情况，超过则中止收尾任务，避免停机路径无限期挂住。
const SETTLE_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

pub struct TaskExecutor {
    logger: Arc<TaskLogger>,
    users: Arc<RwLock<HashMap<String, UserConfig>>>,
    /// 运行中任务的进程信息注册表（用于服务/CLI 停止时清理残留进程）
    running: Arc<RwLock<HashMap<String, RunningTaskInfo>>>,
}

/// 运行中任务的进程快照：任务级 Job Object 句柄 + 程序名列表 + 启动前已存在的 PID
/// （Job 用于成组终止整个进程树；名称/PID 快照用于挂载失败时的兜底终止）
#[derive(Clone)]
struct RunningTaskInfo {
    /// 任务级 Job Object：任务内所有「等待型」默认用户子进程均挂载于此。
    /// 任务全局超时/服务停止时 TerminateJobObject 一次性终止全部进程（含异名子孙）；
    /// 正常结束后最后一个 Arc 句柄关闭，KILL_ON_JOB_CLOSE 兜底回收残留进程
    job: Arc<JobHandle>,
    program_names: Vec<String>,
    existing_pids: HashMap<String, Vec<u32>>,
}

impl TaskExecutor {
    pub fn new(logger: Arc<TaskLogger>, users: Arc<RwLock<HashMap<String, UserConfig>>>) -> Self {
        Self {
            logger,
            users,
            running: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// 终止所有运行中任务的进程（服务/CLI 停止时调用）。
    /// 先终止任务 Job Object 内的整个进程树，再用按名 filtered kill 兜底
    /// （覆盖 Job 创建/挂载失败的场景），只终止任务启动后新增的进程
    pub async fn terminate_all(&self) {
        let infos: Vec<RunningTaskInfo> = self.running.read().await.values().cloned().collect();
        for info in infos {
            if terminate_job(&info.job) {
                log::debug!("服务停止：已终止任务 Job Object 内全部进程");
            }
            for program_name in &info.program_names {
                let existing = info
                    .existing_pids
                    .get(program_name)
                    .cloned()
                    .unwrap_or_default();
                log::debug!("服务停止：按名兜底终止任务进程 {}", program_name);
                kill_process_by_name_filtered(program_name, &existing).await;
            }
        }
        self.running.write().await.clear();
    }

    pub async fn execute_task(&self, task: &Task) -> anyhow::Result<bool> {
        let start_time = Instant::now();
        self.logger.log_task_start(&task.name);

        // 预先收集所有 action 的程序名以及启动前已存在的同名进程 PID。
        // 全局超时时使用 filtered kill，避免误杀系统中不相关的同名进程。
        let program_names: Vec<String> = task
            .actions
            .iter()
            .filter_map(|action| {
                std::path::Path::new(&action.path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_lowercase())
            })
            .collect();

        // 合并所有 action 的 existing_pids（同一个 program_name 可能出现多次）
        let mut existing_pids_map: HashMap<String, Vec<u32>> = HashMap::new();
        for name in &program_names {
            let pids = get_pids_by_name(name);
            existing_pids_map
                .entry(name.clone())
                .or_default()
                .extend(pids);
        }

        // 创建任务级 Job Object：任务内所有「等待型」默认用户子进程挂载于此，
        // 全局超时/服务停止时成组终止整个进程树（含异名子孙），杜绝孤儿进程。
        // 创建失败时为空句柄，下方按名 filtered kill 与 action 级进程树终止仍完整兜底。
        let task_job = Arc::new(create_kill_on_close_job());

        // 注册运行中任务，供服务停止时精确清理。
        // duration_since 仅在系统时钟早于 1970 年时出错，此时回退 0，避免 panic
        let task_key = format!(
            "{}:{}",
            task.name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        self.running.write().await.insert(
            task_key.clone(),
            RunningTaskInfo {
                job: task_job.clone(),
                program_names: program_names.clone(),
                existing_pids: existing_pids_map.clone(),
            },
        );

        // 并行模式的 action 任务由 tokio::spawn 派发，句柄留在本函数手里：
        // 全局超时只丢弃外层 future，被 spawn 的任务不会跟着消失，只有句柄还在
        // 才能在下方的超时分支里等它们收尾（否则 ACTION_END 会落在 TASK_END 之后）
        let mut action_handles: Vec<tokio::task::JoinHandle<anyhow::Result<()>>> = Vec::new();

        let result = if task.timeout_secs == 0 {
            Ok(run_actions(
                task,
                &self.logger,
                &self.users,
                &task_job,
                &mut action_handles,
            )
            .await)
        } else {
            let work = run_actions(
                task,
                &self.logger,
                &self.users,
                &task_job,
                &mut action_handles,
            );
            tokio::time::timeout(std::time::Duration::from_secs(task.timeout_secs), work).await
        };

        let duration = start_time.elapsed().as_secs();

        let (success, error_msg) = match result {
            Ok(inner_result) => {
                let success = inner_result.is_ok();
                let error_msg = inner_result.err().map(|e| e.to_string());
                (success, error_msg)
            }
            Err(_) => {
                // 全局超时：先终止任务 Job 内整个进程树（含异名子孙，同步发起、最快最可靠）；
                // 再用 filtered kill 按名兜底（覆盖 Job 创建/挂载失败的情况），
                // 只终止任务启动后新增的进程，避免误杀
                log::warn!("任务执行超时，尝试终止任务 Job Object 内全部进程");
                if !terminate_job(&task_job) {
                    log::warn!("任务 Job Object 不可用，改用按名精确终止");
                }
                for program_name in &program_names {
                    let existing = existing_pids_map
                        .get(program_name)
                        .cloned()
                        .unwrap_or_default();
                    log::debug!(
                        "按名兜底终止 {} 进程（排除 {} 个预存PID）",
                        program_name,
                        existing.len()
                    );
                    kill_process_by_name_filtered(program_name, &existing).await;
                }
                // 收尾：等被终止的子进程把最后一次 ACTION_END 落完再写 TASK_END，
                // 否则日志顺序会变成「任务已结束」之后又冒操作级记录
                let aborted = settle_action_tasks(&mut action_handles, SETTLE_GRACE).await;
                if aborted > 0 {
                    log::warn!(
                        "{} 个操作在全局超时后仍未返回（进程未响应终止），已中止其收尾任务",
                        aborted
                    );
                }
                let err_msg = format!("任务执行超时 ({}秒)", task.timeout_secs);
                self.logger.log_error(&task.name, &err_msg);
                (false, None)
            }
        };

        if let Some(err) = error_msg {
            self.logger.log_error(&task.name, &err);
        }

        // 任务结束，移除运行注册（无论成功、失败或被终止）
        self.running.write().await.remove(&task_key);

        self.logger.log_task_end(&task.name, success, duration);
        Ok(success)
    }
}

/// 按 execution_mode 执行任务内全部操作（并行模式在内部派发子任务）。
///
/// `action_handles` 由调用方持有：并行模式派发出去的句柄会写回这里，
/// 供全局超时后收尾使用（见 [`settle_action_tasks`]）。
async fn run_actions(
    task: &Task,
    logger: &Arc<TaskLogger>,
    users: &Arc<RwLock<HashMap<String, UserConfig>>>,
    task_job: &Arc<JobHandle>,
    action_handles: &mut Vec<tokio::task::JoinHandle<anyhow::Result<()>>>,
) -> anyhow::Result<()> {
    match task.execution_mode {
        ExecutionMode::Parallel => {
            *action_handles = spawn_actions_parallel(task, logger, users, task_job);
            join_actions(action_handles).await
        }
        ExecutionMode::Sequential => {
            execute_actions_sequential(task, logger, users, task_job).await
        }
    }
}

/// 并行派发：每个 action 一个 tokio 任务，返回句柄由调用方汇合。
///
/// 不在本函数内 join——调用方需要保留句柄，才能在全局超时后等这些任务收尾。
/// 若在此直接 `join_all`，超时发生时句柄随被丢弃的 future 一起消失，子任务就脱管了。
fn spawn_actions_parallel(
    task: &Task,
    logger: &Arc<TaskLogger>,
    users: &Arc<RwLock<HashMap<String, UserConfig>>>,
    task_job: &Arc<JobHandle>,
) -> Vec<tokio::task::JoinHandle<anyhow::Result<()>>> {
    let mut handles = Vec::with_capacity(task.actions.len());

    for action in &task.actions {
        let action = action.clone();
        let task_name = task.name.clone();
        let logger = logger.clone();
        let global_timeout = task.timeout_secs;
        let users = users.clone();
        let task_job = task_job.clone();

        let handle = tokio::spawn(async move {
            execute_single_action(
                &action,
                &task_name,
                logger,
                global_timeout,
                &users,
                &task_job,
            )
            .await
        });
        handles.push(handle);
    }

    handles
}

/// 汇合并行 action 任务：按派发顺序传播 JoinError 与执行错误
async fn join_actions(
    handles: &mut [tokio::task::JoinHandle<anyhow::Result<()>>],
) -> anyhow::Result<()> {
    let results = futures::future::join_all(handles.iter_mut()).await;
    for result in results {
        result??;
    }

    Ok(())
}

/// 全局超时后的收尾：等已派发的 action 任务结束，返回被强制中止的任务数。
///
/// 子进程已被 Job / 按名终止，正常情况下它们的 `wait_with_output` 会立即返回，
/// 这里只是把「最后一次 ACTION_END」等回来，保证日志顺序是 操作 → 任务。
/// 超过 `grace` 仍未结束（进程不响应终止）则中止任务：宁可丢掉该操作的收尾日志，
/// 也不能让调度线程卡在停机路径上。
async fn settle_action_tasks(
    handles: &mut Vec<tokio::task::JoinHandle<anyhow::Result<()>>>,
    grace: std::time::Duration,
) -> usize {
    if handles.is_empty() {
        return 0;
    }

    let mut pending = std::mem::take(handles);
    if tokio::time::timeout(grace, futures::future::join_all(pending.iter_mut()))
        .await
        .is_ok()
    {
        return 0;
    }

    let mut aborted = 0;
    for handle in &pending {
        if !handle.is_finished() {
            handle.abort();
            aborted += 1;
        }
    }
    for handle in pending {
        let _ = handle.await;
    }
    aborted
}

async fn execute_actions_sequential(
    task: &Task,
    logger: &Arc<TaskLogger>,
    users: &Arc<RwLock<HashMap<String, UserConfig>>>,
    task_job: &Arc<JobHandle>,
) -> anyhow::Result<()> {
    let mut has_error = false;
    let interval_secs = task.sequential_interval_secs;

    for (index, action) in task.actions.iter().enumerate() {
        // 间隔只存在于「相邻两个操作之间」：第一个操作不等，最后一个操作后不等。
        // 因此 N 个操作共 N-1 处间隔；单个操作即便配了间隔也不会有任何等待。
        if index > 0 && interval_secs > 0 {
            logger.log_action_interval(&task.name, interval_secs, action_display_name(action));
            // sleep 落在 run_actions 的 future 内：任务级全局超时到来时该 future 被丢弃，
            // 等待立即结束并进入超时清理路径，不会出现「超时后仍睡满再启动下一个操作」
            tokio::time::sleep(std::time::Duration::from_secs(interval_secs)).await;
        }

        match execute_single_action(
            action,
            &task.name,
            logger.clone(),
            task.timeout_secs,
            users,
            task_job,
        )
        .await
        {
            Ok(_) => {}
            Err(e) => {
                log::warn!("操作执行失败，继续执行下一个操作: {}", e);
                has_error = true;
            }
        }
    }

    if has_error {
        Err(anyhow::anyhow!("部分操作执行失败"))
    } else {
        Ok(())
    }
}

/// 执行前的目标可用性检查：`Some(原因)` 表示本次操作注定失败，`None` 表示可以启动。
///
/// 为什么不放在启动阶段：程序是否已安装、路径能否解析会随环境变化（卸载/升级改名、
/// 盘符未挂载、服务以 Local System 运行看不到其他用户的安装目录），让调度服务因此
/// 拒绝启动，等于一处失效连带所有任务停摆。启动只校验配置结构（见
/// `TaskConfig::validate_for_startup`），可执行性在这里按次判定。
///
/// 纯命令名（不含路径分隔符，如 `cmd`、`powershell`）不判存在性：它们由
/// `CreateProcess` 按系统 PATH 解析，解析失败时系统会给出自己的错误。
fn unusable_target(action: &Action, resolved: bool) -> Option<String> {
    let has_path_separator = action.path.contains('\\') || action.path.contains('/');
    if has_path_separator && !resolved {
        // 提前给出可定位的原因：直接起进程只会得到一句笼统的「系统找不到指定的文件」
        return Some(format!(
            "操作路径不存在: '{}'（已尝试原样路径、工作目录与系统默认程序目录）",
            action.path
        ));
    }

    // 工作目录不存在时 CreateProcess 同样会失败，提前给出明确信息
    if let Some(working_dir) = &action.working_dir {
        if !std::path::Path::new(working_dir).is_dir() {
            return Some(format!("工作目录不存在: '{}'", working_dir));
        }
    }

    None
}

/// 操作在日志与提示中的显示名：优先取 `name`，否则取程序路径的文件名。
///
/// 串行间隔日志与实际执行共用同一份推导，两处不会出现「日志里的程序名对不上」。
fn action_display_name(action: &Action) -> &str {
    action.name.as_deref().unwrap_or_else(|| {
        std::path::Path::new(&action.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&action.path)
    })
}

async fn execute_single_action(
    action: &Action,
    task_name: &str,
    logger: Arc<TaskLogger>,
    global_timeout: u64,
    users: &Arc<RwLock<HashMap<String, UserConfig>>>,
    task_job: &Arc<JobHandle>,
) -> anyhow::Result<()> {
    // 相对路径自动匹配：原样路径不存在时，依次在 working_dir、系统默认程序目录
    // （Program Files/System32/PATH 等）中查找。命中后统一替换 action.path，
    // 默认用户启动、run_as、no_wait 三条链路共用解析结果。未命中时：纯命令名保留原值
    // 交给系统 PATH 兜底；含分隔符的路径由下面的 unusable_target 直接判失败。
    let resolved =
        crate::path_resolver::resolve_program(&action.path, action.working_dir.as_deref());
    let action = match &resolved {
        Some(resolved) if resolved.source != crate::path_resolver::ProgramSource::Literal => {
            log::debug!(
                "程序路径自动匹配: '{}' -> '{}'（{}）",
                action.path,
                resolved.path.display(),
                resolved.source.label()
            );
            let mut action_owned = action.clone();
            action_owned.path = resolved.path.to_string_lossy().into_owned();
            Cow::Owned(action_owned)
        }
        _ => Cow::Borrowed(action),
    };
    let action = action.as_ref();

    let action_display_name = action_display_name(action);

    logger.log_action_start(task_name, action_display_name);

    // 执行前校验目标是否可用：启动阶段只校验配置结构（路径失效不阻塞服务启动），
    // 程序缺失/工作目录不存在在这里拦下——记为本次操作失败，其余任务不受影响
    if let Some(reason) = unusable_target(action, resolved.is_some()) {
        logger.log_action_end(task_name, action_display_name, false, Some(&reason));
        return Err(anyhow::anyhow!("{}", reason));
    }

    let timeout_duration = action.timeout_secs.unwrap_or(global_timeout);
    let start_time = Instant::now();

    let program_name = std::path::Path::new(&action.path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_lowercase();

    let existing_pids = get_pids_by_name(&program_name);
    log::debug!(
        "启动前已存在 {} 个 {} 进程",
        existing_pids.len(),
        program_name
    );

    let user_config = {
        let users_map = users.read().await;
        action
            .run_as
            .as_ref()
            .and_then(|name| users_map.get(name).cloned())
    };

    // skip_if_running=true：启动前发现同名进程已在运行则跳过本次执行。
    // 仅按程序名（文件名）判断，不比对命令行参数；跳过视为操作成功，不影响任务结果。
    // 注意：existing_pids 是本操作启动前的快照，并行模式下存在检查/启动竞态（TOCTOU）。
    if action.skip_if_running && !existing_pids.is_empty() {
        let reason = format!(
            "程序 {} 已在运行（PID: {}），按 skip_if_running 配置跳过",
            program_name,
            existing_pids
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
        // 跳过事件由 log_action_skip 以 INFO 记录，这里不再重复一行
        log::debug!("{}", reason);
        logger.log_action_skip(task_name, action_display_name, &reason);
        return Ok(());
    }

    // show_window=true 但未配 no_wait：GUI 程序常驻不退出，等待路径会一直阻塞到
    // timeout_secs（默认会更久），串行任务的后续操作全部无法执行——显式提醒一次
    if action.show_window && !action.no_wait {
        log::warn!(
            "操作 {}: show_window=true 但未设 no_wait=true，调度器会等程序退出（最多 {} 秒）；\
             常驻 GUI 程序将阻塞后续操作，建议配置 no_wait = true",
            action_display_name,
            timeout_duration
        );
    }

    // no_wait=true：进程启动成功即视为操作完成，不等待退出、不做超时控制；
    // 任务随即结束并注销，服务停止时也不会清理该进程（运行后即不管）
    if action.no_wait {
        // 检查必须放在这里：no_wait 在上面就 return 了，写在下面的 debug 分支里是死代码
        if action.debug {
            log::warn!(
                "操作 {}: debug=true 与 no_wait=true 冲突，本次不采集输出\
                 （不等待退出，接管标准流会让常驻进程阻塞或句柄悬挂）",
                action_display_name
            );
        }
        return execute_action_no_wait(
            action,
            task_name,
            action_display_name,
            user_config.as_ref(),
            &logger,
        )
        .await;
    }

    log::debug!("执行命令: {} (超时: {}秒)", action.path, timeout_duration);

    // debug=true：把本次执行的 stdout/stderr 重定向到日志目录下的独立文件。
    // 路径在启动前就写进日志——即使进程随后超时被强杀，也能顺着路径找到已落盘的部分。
    let debug_paths = if action.debug {
        match prepare_debug_paths(logger.log_directory(), task_name, action_display_name) {
            Ok(paths) => {
                logger.log_action_output(
                    task_name,
                    action_display_name,
                    &paths.stdout.display().to_string(),
                    &paths.stderr.display().to_string(),
                );
                Some(paths)
            }
            Err(e) => {
                log::warn!("创建调试输出文件失败，本次不采集输出: {}", e);
                None
            }
        }
    } else {
        None
    };

    if let Some(user) = &user_config {
        log::debug!(
            "以用户 {}\\{} 身份执行命令: {}",
            user.domain,
            user.username,
            action.path
        );
        execute_as_user(
            action,
            task_name,
            action_display_name,
            &program_name,
            &existing_pids,
            user,
            timeout_duration,
            &start_time,
            &logger,
            debug_paths.as_ref(),
        )
        .await
    } else {
        let spawned = spawn_process(
            &action.path,
            &action.args,
            action.working_dir.as_deref(),
            action.show_window,
            debug_paths
                .as_ref()
                .map(|paths| (paths.stdout.as_path(), paths.stderr.as_path())),
        )
        .await?;

        // 默认用户等待型子进程挂载任务级 Job Object：任务全局超时/服务停止时，
        // 由 TerminateJobObject 一次性终止 Job 内整个进程树（含异名子孙进程），
        // 解决此前仅按进程名/父子 PID 清理导致异名孤儿残留的问题。
        // 挂载失败（进程已退出/嵌套 Job 受限）仅 debug 记录：进程可能已正常结束，
        // 且后续仍有按名终止与进程树递归两层兜底。
        // raw_handle() 在进程句柄被取走后为 None；刚 spawn 完成时必然可用
        if let Some(raw_handle) = spawned.raw_handle() {
            if !assign_process_to_job(task_job.as_ref(), raw_handle) {
                log::debug!(
                    "子进程挂载任务 Job Object 失败（进程可能已退出）: {}，错误: {}",
                    action.path,
                    std::io::Error::last_os_error()
                );
            }
        }

        // 必须在交出 Child 之前取 PID：等待型路径会把 Child move 进 `wait_for_output`，
        // 而 select! 选中超时分支时会先丢弃那个 future（连同 Child 句柄），
        // 之后再想从任何共享状态里"取回 Child 拿 PID"都必然拿不到。
        let spawned_pid = spawned.id();

        if timeout_duration == 0 {
            let output = wait_capturing_tail(spawned, debug_paths.as_ref()).await;
            let duration = start_time.elapsed().as_secs();
            handle_process_output(
                output,
                task_name,
                action_display_name,
                &program_name,
                &action.path,
                &existing_pids,
                duration,
                &logger,
            )
            .await
        } else {
            tokio::select! {
                output = wait_capturing_tail(spawned, debug_paths.as_ref()) => {
                    let duration = start_time.elapsed().as_secs();
                    handle_process_output(output, task_name, action_display_name, &program_name, &action.path, &existing_pids, duration, &logger).await
                },
                _ = tokio::time::sleep(std::time::Duration::from_secs(timeout_duration)) => {
                    log::warn!("操作执行超时，尝试终止进程: {}", action.path);

                    // 等待期间进程可能已自行退出、PID 被系统复用，直接按 PID 终止有误杀
                    // 无关进程的风险；先确认该 PID 的映像名仍是本操作的程序名，
                    // 不一致（含进程已退出）就退回按名 filtered 终止
                    let pid = spawned_pid.filter(|pid| pid_matches_program(*pid, &program_name));
                    match (pid, spawned_pid) {
                        (Some(_), _) => {}
                        (None, Some(p)) => log::debug!(
                            "PID {} 已不属于 {}（进程已退出或 PID 被复用），退回按名终止",
                            p,
                            program_name
                        ),
                        (None, None) => log::debug!("未能获取进程 PID，退回按名终止"),
                    }

                    // 注意：action 级超时不直接使用任务级共享 Job（并行模式下
                    // TerminateJobObject 会误杀同一任务的其他并行操作），
                    // 仍按本进程的 PID 进程树精确终止；任务级 Job 在全局超时/服务停止
                    // 以及任务结束句柄关闭（KILL_ON_JOB_CLOSE）时兜底
                    let null_job = JobHandle::null();
                    terminate_process_with_grace(action, pid, &null_job, &program_name, &existing_pids).await;

                    let err_msg = format!("操作执行超时 ({}秒)", timeout_duration);
                    logger.log_action_end(task_name, action_display_name, false, Some(&err_msg));
                    Err(anyhow::anyhow!("{}", err_msg))
                }
            }
        }
    }
}

/// 执行"运行后即不管"（no_wait）的操作：仅负责启动进程，启动成功立即返回成功。
///
/// - 默认用户：tokio 启动后丢弃 `Child`（`kill_on_drop=false`，仅关闭句柄，进程继续运行）；
/// - run_as 用户：`CreateProcessAsUserW` 启动，不挂载带 `KILL_ON_JOB_CLOSE` 的 Job Object，
///   立即关闭进程/线程句柄，进程独立运行。
///
/// 注意：此路径不捕获输出、不等待退出，`timeout_secs`/`shutdown_*` 配置均不生效。
async fn execute_action_no_wait(
    action: &Action,
    task_name: &str,
    action_display_name: &str,
    user: Option<&UserConfig>,
    logger: &TaskLogger,
) -> anyhow::Result<()> {
    log::debug!("执行命令（启动后不等待退出）: {}", action.path);
    log::debug!("no_wait=true：timeout_secs/shutdown_* 不生效，服务停止时不清理该进程");

    // 返回启动进程的 PID（仅用于日志）
    let start_result: anyhow::Result<u32> = if let Some(user) = user {
        log::debug!(
            "以用户 {}\\{} 身份启动命令（不等待退出）: {}",
            user.domain,
            user.username,
            action.path
        );
        spawn_process_as_user_detached(action, user, action.show_window)
    } else {
        spawn_process(
            &action.path,
            &action.args,
            action.working_dir.as_deref(),
            action.show_window,
            // no_wait 不接管标准流：不等待退出，重定向只会让常驻进程阻塞或句柄悬挂
            None,
        )
        .await
        .map(|child| {
            let pid = child.id().unwrap_or(0);
            // 丢弃 Child：kill_on_drop 显式为 false，仅关闭句柄，不会结束子进程
            drop(child);
            pid
        })
    };

    match start_result {
        Ok(pid) => {
            log::debug!("进程已启动（不等待退出），PID: {}", pid);
            logger.log_action_end(
                task_name,
                action_display_name,
                true,
                Some("进程已启动，不等待退出"),
            );
            Ok(())
        }
        Err(e) => {
            let err = anyhow::anyhow!("进程启动失败: {}", e);
            logger.log_action_end(
                task_name,
                action_display_name,
                false,
                Some(&err.to_string()),
            );
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Action, ExecutionMode, MissedRunPolicy, Task};
    use crate::logger::{LoggerConfig, TaskLogger};

    /// 测试用日志目录：构造时创建、drop 时递归删除
    struct TempLogDir {
        path: std::path::PathBuf,
    }

    impl TempLogDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "rust_task_te_{}_{}_{}",
                tag,
                std::process::id(),
                nanos
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        /// 只写文件、不碰全局 logger 的测试日志器
        fn logger(&self) -> Arc<TaskLogger> {
            Arc::new(
                TaskLogger::new_with_config(LoggerConfig {
                    enable_console: false,
                    enable_file: true,
                    directory: self.path.to_string_lossy().to_string(),
                    ..Default::default()
                })
                .unwrap(),
            )
        }

        fn log_text(&self) -> String {
            std::fs::read_to_string(self.path.join("rust_task.log")).unwrap_or_default()
        }
    }

    impl Drop for TempLogDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 两个并行、长时间运行的操作（30 秒 ping，测试中会被超时终止）
    fn task_with_two_long_actions(timeout_secs: u64) -> Task {
        let action: Action = toml::from_str(
            r#"path = "ping"
args = ["-n", "30", "127.0.0.1"]"#,
        )
        .unwrap();
        Task {
            name: "timeout-task".to_string(),
            description: None,
            enabled: true,
            cron: vec!["0 * * * * *".to_string()],
            boot_delay_secs: None,
            actions: vec![action.clone(), action],
            execution_mode: ExecutionMode::Parallel,
            sequential_interval_secs: 0,
            timeout_secs,
            jitter_secs: 0,
            missed_run: MissedRunPolicy::Skip,
        }
    }

    /// 执行前目标检查：解析不到的路径/不存在的工作目录要拦下并给出可定位原因，
    /// 纯命令名则放行给系统 PATH 解析。
    #[test]
    fn test_unusable_target_reports_missing_path_and_workdir() {
        let mut action: Action = toml::from_str(r#"path = "TRAE CN\\TRAE CN.exe""#).unwrap();

        let reason = unusable_target(&action, false).expect("解析不到的路径应被拦下");
        assert!(reason.contains("操作路径不存在"), "{reason}");
        assert!(reason.contains(r"TRAE CN\TRAE CN.exe"), "{reason}");

        // 已解析到真实程序（原样/工作目录/系统默认程序目录）：放行
        assert!(unusable_target(&action, true).is_none());

        // 纯命令名不含分隔符：交给 CreateProcess 按系统 PATH 解析，不判存在性
        let bare: Action = toml::from_str(r#"path = "powershell""#).unwrap();
        assert!(unusable_target(&bare, false).is_none());

        // 工作目录不存在：即使程序能解析到也必须拦下（CreateProcess 会直接失败）
        let missing_wd = std::env::temp_dir().join("rust_task_missing_wd_xyz");
        action.working_dir = Some(missing_wd.to_string_lossy().to_string());
        let reason = unusable_target(&action, true).expect("工作目录不存在应被拦下");
        assert!(reason.contains("工作目录不存在"), "{reason}");
    }

    /// 收尾语义：宽限期内结束的任务原样汇合；超期未结束的强制中止并计数。
    ///
    /// 这是 P1-1 的确定性覆盖——端到端用例（下面的日志顺序断言）能否暴露旧缺陷
    /// 取决于 taskkill 的时序，而这里直接锁定「等不到就必须中止」这一不变量。
    #[tokio::test]
    async fn test_settle_action_tasks_joins_quick_and_aborts_overdue() {
        let mut quick: Vec<tokio::task::JoinHandle<anyhow::Result<()>>> = vec![
            tokio::spawn(async { Ok(()) }),
            tokio::spawn(async { Ok(()) }),
        ];
        assert_eq!(
            settle_action_tasks(&mut quick, std::time::Duration::from_millis(50)).await,
            0,
            "宽限期内结束的任务不应被中止"
        );
        assert!(quick.is_empty(), "句柄应被取走并汇合");

        // 空集合直接返回，不占用宽限期
        let started = std::time::Instant::now();
        assert_eq!(
            settle_action_tasks(&mut Vec::new(), std::time::Duration::from_secs(5)).await,
            0
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));

        // 超期任务：被中止、计数为 1，且不会无限期等待
        let mut slow: Vec<tokio::task::JoinHandle<anyhow::Result<()>>> =
            vec![tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                Ok(())
            })];
        let started = std::time::Instant::now();
        assert_eq!(
            settle_action_tasks(&mut slow, std::time::Duration::from_millis(50)).await,
            1,
            "超期任务应被中止"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "中止后应立刻返回，实际耗时 {:?}",
            started.elapsed()
        );
    }

    /// 回归：action 级超时必须迅速终止进程。
    ///
    /// 该分支靠 spawn 时捕获的 PID 定位进程（等待期间 Child 已被 move 走）。
    /// 拿到 PID 后才会走「优雅关闭」路径，而无窗口进程的 WM_CLOSE/WM_QUIT 无人响应，
    /// 若不做无窗口快速跳过就会白等 3×5 秒。此用例把这两点绑在一起：
    /// 串行单操作 + 操作级超时 1 秒，总耗时必须远小于 15 秒。
    #[tokio::test]
    async fn test_action_timeout_terminates_promptly() {
        let dir = TempLogDir::new("action_timeout");
        let logger = dir.logger();
        let executor = TaskExecutor::new(logger.clone(), Arc::new(RwLock::new(HashMap::new())));

        let mut task = task_with_two_long_actions(0); // 全局超时 0：只让操作级超时生效
        task.execution_mode = ExecutionMode::Sequential;
        task.actions.truncate(1);
        task.actions[0].timeout_secs = Some(1);

        let started = std::time::Instant::now();
        let success = executor.execute_task(&task).await.unwrap();
        let elapsed = started.elapsed();

        assert!(!success, "操作超时应判定任务失败");
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "无窗口进程不应等待消息响应（旧路径会白等 3×5 秒），实际耗时 {:?}",
            elapsed
        );

        let text = dir.log_text();
        assert!(
            text.contains("[ACTION_END]"),
            "超时终止后应写入 ACTION_END:\n{}",
            text
        );
    }

    /// `sequential_interval_secs`：串行模式下相邻操作之间必须等满间隔，
    /// 且 N 个操作只有 N-1 处间隔（首个操作之前、最后一个操作之后都不等）。
    #[tokio::test]
    async fn test_sequential_interval_waits_only_between_actions() {
        let dir = TempLogDir::new("seq_interval");
        let logger = dir.logger();
        let executor = TaskExecutor::new(logger.clone(), Arc::new(RwLock::new(HashMap::new())));

        let action: Action = toml::from_str(
            r#"path = "cmd.exe"
args = ["/C", "exit", "0"]"#,
        )
        .unwrap();
        let task = Task {
            name: "seq-interval".to_string(),
            description: None,
            enabled: true,
            cron: vec![],
            boot_delay_secs: None,
            actions: vec![action.clone(), action.clone(), action],
            execution_mode: ExecutionMode::Sequential,
            sequential_interval_secs: 2,
            timeout_secs: 0,
            jitter_secs: 0,
            missed_run: MissedRunPolicy::Skip,
        };

        let started = std::time::Instant::now();
        assert!(
            executor.execute_task(&task).await.unwrap(),
            "两个快捷操作 + 间隔应正常完成"
        );
        let elapsed = started.elapsed();

        // 3 个操作 = 2 处间隔 = 4 秒起步，同时远小于「每处都等」以外的异常放大
        assert!(
            elapsed >= std::time::Duration::from_secs(4),
            "3 个操作配 2 秒间隔应至少等待 4 秒，实际 {:?}",
            elapsed
        );
        assert!(
            elapsed < std::time::Duration::from_secs(20),
            "间隔不应被重复施加，实际 {:?}",
            elapsed
        );

        let text = dir.log_text();
        assert_eq!(
            text.matches("[ACTION_INTERVAL]").count(),
            2,
            "3 个操作应只有 2 条间隔日志:\n{text}"
        );
        assert!(
            text.find("[ACTION_INTERVAL]").unwrap() > text.find("[ACTION_END]").unwrap(),
            "间隔日志应出现在前一个操作结束之后:\n{text}"
        );
    }

    /// 回归：全局超时后，已派发的 action 任务必须先收尾，再写 TASK_END。
    ///
    /// 旧实现只丢弃 `join_all`，`tokio::spawn` 出的子任务继续运行：
    /// 日志里会出现 TASK_END 之后又冒 ACTION_END 的错乱时序，
    /// 且 `execute_task` 返回时进程清理尚未完成。
    #[tokio::test]
    async fn test_parallel_actions_settle_before_task_end() {
        let dir = TempLogDir::new("settle");
        let logger = dir.logger();
        let executor = TaskExecutor::new(logger.clone(), Arc::new(RwLock::new(HashMap::new())));
        let task = task_with_two_long_actions(1);

        let started = std::time::Instant::now();
        let success = executor.execute_task(&task).await.unwrap();
        assert!(!success, "全局超时应判定任务失败");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "收尾应在宽限期内完成，实际耗时 {:?}",
            started.elapsed()
        );

        let text = dir.log_text();
        let lines: Vec<&str> = text.lines().collect();
        let task_end_pos = lines
            .iter()
            .position(|line| line.contains("[TASK_END]"))
            .expect("应写入 TASK_END");

        let late_actions: Vec<&str> = lines[task_end_pos + 1..]
            .iter()
            .copied()
            .filter(|line| line.contains("[ACTION_START]") || line.contains("[ACTION_END]"))
            .collect();
        assert!(
            late_actions.is_empty(),
            "TASK_END 之后不应再出现操作级日志（说明 action 任务没等到收尾）: {:?}",
            late_actions
        );

        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("[ACTION_END]"))
                .count(),
            2,
            "两个并行操作都应在任务结束前写入 ACTION_END:/n{}",
            text
        );
    }

    /// 端到端：`debug = true` 时 stdout/stderr 分别落到日志目录 `debug/` 下，
    /// 日志里出现 `[ACTION_OUTPUT]` 路径行，`ACTION_END` 的输出摘要来自文件回读。
    ///
    /// 用外部脚本而非内联 `cmd /C` 命令，避开 Windows 命令行引号/`&` 的解析差异；
    /// 脚本以 0 退出，避免失败路径触发按名终止（测试机上可能有无关的同名进程）。
    #[tokio::test]
    async fn test_debug_action_captures_output_to_files() {
        let dir = TempLogDir::new("dbg");
        let logger = dir.logger();

        let script = dir.path.join("emit.bat");
        std::fs::write(
            &script,
            "@echo off\r\necho out-text\r\necho err-text 1>&2\r\nexit /b 0\r\n",
        )
        .unwrap();

        let action: Action = toml::from_str(&format!(
            "path = \"cmd.exe\"\nargs = [\"/C\", {:?}]\ndebug = true",
            script.to_string_lossy()
        ))
        .unwrap();
        assert!(action.debug, "TOML 中的 debug 字段应被解析");

        let task = Task {
            name: "dbg-task".to_string(),
            description: None,
            enabled: true,
            cron: vec![],
            boot_delay_secs: None,
            actions: vec![action],
            execution_mode: ExecutionMode::Sequential,
            sequential_interval_secs: 0,
            timeout_secs: 0,
            jitter_secs: 0,
            missed_run: MissedRunPolicy::Skip,
        };

        let users = Arc::new(RwLock::new(HashMap::new()));
        let executor = TaskExecutor::new(logger.clone(), users);
        assert!(
            executor.execute_task(&task).await.unwrap(),
            "脚本以 0 退出，任务应成功"
        );

        let text = dir.log_text();
        assert!(
            text.contains("[ACTION_OUTPUT]"),
            "缺少输出路径日志:\n{text}"
        );

        // 调试文件落在 <日志目录>/debug/<任务名>/ 下，两股流各一个文件
        let debug_dir = dir.path.join("debug").join("dbg-task");
        let mut out_files = Vec::new();
        let mut err_files = Vec::new();
        for entry in std::fs::read_dir(&debug_dir).expect("debug 目录应存在") {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if name.ends_with(".out.log") {
                out_files.push(path);
            } else if name.ends_with(".err.log") {
                err_files.push(path);
            }
        }
        assert_eq!(out_files.len(), 1, "应只有一个 stdout 文件: {out_files:?}");
        assert_eq!(err_files.len(), 1, "应只有一个 stderr 文件: {err_files:?}");

        let stdout = std::fs::read_to_string(&out_files[0]).unwrap();
        let stderr = std::fs::read_to_string(&err_files[0]).unwrap();
        assert!(
            stdout.contains("out-text"),
            "stdout 文件内容不对: {stdout:?}"
        );
        assert!(
            stderr.contains("err-text"),
            "stderr 文件内容不对: {stderr:?}"
        );
        assert!(!stdout.contains("err-text"), "两股流不应混流: {stdout:?}");

        // ACTION_END 的输出摘要来自文件回读（不是空串）
        assert!(
            text.contains("out-text"),
            "ACTION_END 未带上输出摘要:\n{text}"
        );
    }

    /// `no_wait = true` 与 `debug = true` 冲突时不得采集：不等待退出，
    /// 接管标准流只会让常驻进程阻塞或留下悬挂句柄，因此连 debug 目录都不该建。
    #[tokio::test]
    async fn test_no_wait_with_debug_does_not_capture() {
        let dir = TempLogDir::new("nwdbg");
        let logger = dir.logger();

        let action: Action = toml::from_str(
            r#"path = "cmd.exe"
args = ["/C", "exit", "0"]
no_wait = true
debug = true"#,
        )
        .unwrap();

        let task = Task {
            name: "nw-task".to_string(),
            description: None,
            enabled: true,
            cron: vec![],
            boot_delay_secs: None,
            actions: vec![action],
            execution_mode: ExecutionMode::Sequential,
            sequential_interval_secs: 0,
            timeout_secs: 0,
            jitter_secs: 0,
            missed_run: MissedRunPolicy::Skip,
        };

        let users = Arc::new(RwLock::new(HashMap::new()));
        let executor = TaskExecutor::new(logger.clone(), users);
        assert!(executor.execute_task(&task).await.unwrap());

        assert!(
            !dir.path.join("debug").exists(),
            "no_wait 操作不应创建调试输出目录"
        );
        assert!(
            !dir.log_text().contains("[ACTION_OUTPUT]"),
            "no_wait 操作不应写输出路径日志"
        );
    }
}
