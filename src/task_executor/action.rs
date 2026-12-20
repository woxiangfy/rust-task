//! 单个操作的执行主线：路径解析、目标检查、跳过判定与等待/超时分支。
//!
//! 任务级编排（运行注册表、任务级 Job Object、全局超时、并行/串行调度）留在上级
//! `task_executor`；本模块只负责「一个操作怎么跑完并记账」，不管理任务生命周期。

use crate::config::{Action, UserConfig};
use crate::logger::TaskLogger;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;

use super::output::{handle_process_output, prepare_debug_paths, wait_capturing_tail};
use super::process::{
    assign_process_to_job, get_pids_by_name, pid_matches_program, spawn_process, JobHandle,
};
use super::run_as::{execute_as_user, spawn_process_as_user_detached};
use super::shutdown::terminate_process_with_grace;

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
pub(super) fn action_display_name(action: &Action) -> &str {
    action.name.as_deref().unwrap_or_else(|| {
        std::path::Path::new(&action.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&action.path)
    })
}

pub(super) async fn execute_single_action(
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
}
