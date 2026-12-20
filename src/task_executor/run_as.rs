//! 以指定用户身份执行进程（基于 `LogonUserW` + `CreateProcessAsUserW`）。
//!
//! 提供两条路径：
//! - [`execute_as_user`]：启动并等待退出（捕获 stdout/stderr），挂 Job Object 以便超时成组终止；
//! - [`spawn_process_as_user_detached`]：只启动不等待（no_wait），不挂 Job Object，进程独立运行。
//!
//! 两条路径共用的「令牌准备与会话枚举」已独立到 [`token`] 子模块：`show_window=true` 时
//! 优先复用活动会话登录用户的真实令牌（`WTSQueryUserToken`），并负责加载用户配置文件
//! （`LoadUserProfile`）、生成用户环境块（`CreateEnvironmentBlock`），保证 Electron/Chromium
//! 类程序正常启动。

mod token;

use crate::config::{Action, UserConfig};
use crate::logger::TaskLogger;
use crate::win32::cmdline::quote_arg;
use std::os::windows::process::ExitStatusExt;
use std::sync::Arc;
use std::time::Instant;

use super::output::{handle_process_output, write_debug, DebugPaths};
use super::process::{assign_process_to_job, create_kill_on_close_job, JobHandle};
use super::shutdown::terminate_process_with_grace;
use crate::win32::handle::KernelHandle;
use token::{apply_interactive_desktop, creation_flags, prepare_launch_token, EnvBlock};

use {
    std::ptr::null_mut,
    windows_sys::Win32::{
        Storage::FileSystem::ReadFile,
        System::{
            Pipes::CreatePipe,
            Threading::{
                CreateProcessAsUserW, GetExitCodeProcess, WaitForSingleObject, PROCESS_INFORMATION,
                STARTUPINFOW,
            },
        },
    },
};

// 该函数参数较多，均为以指定用户身份执行进程所需，故保留原样并放宽 lint
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_as_user(
    action: &Action,
    task_name: &str,
    action_display_name: &str,
    program_name: &str,
    existing_pids: &[u32],
    user: &UserConfig,
    timeout_duration: u64,
    start_time: &Instant,
    logger: &Arc<TaskLogger>,
    debug_paths: Option<&DebugPaths>,
) -> anyhow::Result<()> {
    let cmdline = build_command_line(&action.path, &action.args);

    let username = user.username.clone();
    let domain = user.domain.clone();
    // 明文直接取、密文走 DPAPI 解密：两者在这里收敛成同一份可用口令，
    // 下游 spawn 路径不再区分凭据来源。解密失败按任务失败处理（不降级、不猜）。
    let password = user.resolve_password()?;
    let working_dir = action.working_dir.clone();

    let (pid_tx, pid_rx) = tokio::sync::oneshot::channel::<(u32, JobHandle)>();

    let cmdline_clone = cmdline.clone();
    let username_clone = username.clone();
    let domain_clone = domain.clone();
    let password_clone = password.clone();
    let show_window = action.show_window;

    log::debug!("准备以用户 {}\\{} 执行命令", domain, username);

    let wait_handle = tokio::task::spawn_blocking(move || {
        spawn_and_wait_as_user(
            &cmdline_clone,
            &username_clone,
            &domain_clone,
            &password_clone,
            working_dir.as_deref(),
            show_window,
            pid_tx,
        )
    });

    let (pid, job_handle) = pid_rx.await.map_err(|e| {
        log::error!("获取进程ID失败: {}", e);
        anyhow::anyhow!("无法获取进程ID，进程可能启动失败: {}", e)
    })?;

    log::debug!("进程已启动，PID: {} (用户: {}\\{})", pid, domain, username);

    if timeout_duration == 0 {
        let output = wait_handle
            .await
            .map_err(|e| anyhow::anyhow!("等待进程失败: {}", e))??;
        if let Some(paths) = debug_paths {
            write_debug(paths, &output.stdout, &output.stderr);
        }
        let duration = start_time.elapsed().as_secs();
        handle_process_output(
            Ok(output),
            task_name,
            action_display_name,
            program_name,
            &action.path,
            existing_pids,
            duration,
            logger,
        )
        .await
    } else {
        tokio::select! {
            result = wait_handle => {
                let duration = start_time.elapsed().as_secs();
                let output = result
                    .map_err(|e| anyhow::anyhow!("等待进程失败: {}", e))??;
                if let Some(paths) = debug_paths {
                    write_debug(paths, &output.stdout, &output.stderr);
                }
                handle_process_output(Ok(output), task_name, action_display_name, program_name, &action.path, existing_pids, duration, logger).await
            },
            _ = tokio::time::sleep(std::time::Duration::from_secs(timeout_duration)) => {
                log::warn!("操作执行超时，尝试终止进程: {}", action.path);
                terminate_process_with_grace(action, Some(pid), &job_handle, program_name, existing_pids).await;

                let err_msg = format!("操作执行超时 ({}秒)", timeout_duration);
                logger.log_action_end(task_name, action_display_name, false, Some(&err_msg));
                Err(anyhow::anyhow!("{}", err_msg))
            }
        }
    }
}

/// 拼接命令行字符串（程序路径 + 参数，空格分隔）。
/// 等待路径（spawn_and_wait_as_user）与不等待路径（spawn_process_as_user_detached）共用。
///
/// 该字符串作为 `CreateProcessAsUserW` 的 `lpCommandLine`（`lpApplicationName` 传空），
/// 由 Windows 按空白重新解析，因此程序路径与参数含空格/引号时必须按
/// `CommandLineToArgvW` 的逆规则加引号转义，否则会被错误切分。
fn build_command_line(path: &str, args: &[String]) -> String {
    let mut cmdline = quote_arg(path);
    for arg in args {
        cmdline.push(' ');
        cmdline.push_str(&quote_arg(arg));
    }
    cmdline
}

/// 以指定用户身份"只启动、不等待"地创建进程（no_wait + run_as），成功返回 PID。
///
/// 与 [`spawn_and_wait_as_user`] 的关键区别：
/// 1. 不创建 stdout/stderr 管道、不等待退出，启动后立即关闭进程/线程句柄；
/// 2. 不创建/挂载 Job Object——等待路径的 Job 带有 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`，
///    一旦句柄关闭会连带结束进程，与"运行后即不管"语义冲突；
/// 3. 不显示窗口时 `STARTUPINFOW.dwFlags = 0`，子进程继承父进程标准句柄。
///
/// `show_window=true` 时把令牌附加到目标用户登录的交互式会话（活动会话优先、断开次之）并指定
/// winsta0\default 桌面，使 GUI 窗口显示在已登录用户桌面（需服务以本地系统账户运行）。
pub(super) fn spawn_process_as_user_detached(
    action: &Action,
    user: &UserConfig,
    show_window: bool,
) -> anyhow::Result<u32> {
    let cmdline = build_command_line(&action.path, &action.args);
    let mut cmdline_wide = crate::wchar::to_wide(&cmdline);
    let working_dir_wide = action
        .working_dir
        .as_ref()
        .map(|d| crate::wchar::to_wide(d));

    // 凭据登录统一走 win32::logon，本模块不再直接调用 LogonUserW
    let password = user.resolve_password()?;
    let user_token = match crate::win32::logon::logon_user(&user.username, &user.domain, &password)
    {
        Ok(token) => token,
        Err(error) => {
            log::error!(
                "LogonUserW 失败 (用户: {}\\{}, 错误: {})",
                user.domain,
                user.username,
                error
            );
            return Err(anyhow::anyhow!(
                "LogonUserW 失败 (用户: {}\\{}): {}",
                user.domain,
                user.username,
                error
            ));
        }
    };

    // 准备启动令牌：优先采用活动会话登录用户的真实令牌，回退改会话+加载配置文件
    let launch = prepare_launch_token(user_token, &user.username, show_window);

    // STARTUPINFO 默认（dwFlags=0）：不使用自定义标准句柄，子进程继承父进程句柄
    let mut startup_info: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup_info.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    apply_interactive_desktop(&mut startup_info, launch.desktop.as_ref());

    let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let flags = creation_flags(show_window);

    // 按目标用户生成环境块（USERPROFILE/APPDATA/TEMP 等指向其配置文件目录），
    // 避免沿用 SYSTEM 环境块导致 Electron 等程序启动即崩溃（0x80000003）
    let env_block = EnvBlock::for_user(launch.handle);

    let result = unsafe {
        CreateProcessAsUserW(
            launch.handle,
            std::ptr::null(),
            cmdline_wide.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            flags,
            env_block.as_ptr() as *const _,
            working_dir_wide
                .as_ref()
                .map(|d| d.as_ptr())
                .unwrap_or(std::ptr::null()),
            &startup_info,
            &mut process_info,
        )
    };

    // launch（令牌句柄、配置文件卸载）与 env_block 在函数结束（含错误返回）时自动清理

    if result == 0 {
        let error = std::io::Error::last_os_error();
        log::error!(
            "CreateProcessAsUserW 失败 (用户: {}\\{}, 命令: {}, 错误: {})",
            user.domain,
            user.username,
            cmdline,
            error
        );
        return Err(anyhow::anyhow!(
            "CreateProcessAsUserW 失败 (用户: {}\\{}): {}",
            user.domain,
            user.username,
            error
        ));
    }

    let pid = process_info.dwProcessId;
    log::debug!("CreateProcessAsUserW 成功（不等待退出），PID: {}", pid);

    // 未挂载 Job Object，关闭句柄不会结束进程，子进程独立继续运行
    let _process = KernelHandle::new(process_info.hProcess);
    let _thread = KernelHandle::new(process_info.hThread);

    Ok(pid)
}

/// 关闭等待路径的四个管道端点，返回成功关闭的数量（0..=4）。
fn close_pipe_ends(handles: [KernelHandle; 4]) -> usize {
    let mut closed = 0;
    for handle in handles {
        if handle.close() {
            closed += 1;
        }
    }
    closed
}

/// 测试观测点：登录失败收尾实际关闭的管道端点数。
/// 等待路径的句柄是函数内局部变量，测试无法直接检视，只能通过收尾函数回传。
#[cfg(test)]
static LAST_LOGON_FAILURE_CLOSED_PIPES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(usize::MAX);

/// `LogonUserW` 失败时的收尾：关闭等待路径已创建的四个管道端点，记录日志并构造错误。
///
/// 抽成独立函数让「失败分支一定关管道」可被单测直接断言，而不是散落在分支里
/// 靠人工保证。等待路径成功登录后，句柄所有权才移交给抽空线程/子进程。
fn abandon_pipes_on_logon_failure(
    stdout_read: KernelHandle,
    stdout_write: KernelHandle,
    stderr_read: KernelHandle,
    stderr_write: KernelHandle,
    domain: &str,
    username: &str,
    error: std::io::Error,
) -> anyhow::Error {
    let closed = close_pipe_ends([stdout_read, stdout_write, stderr_read, stderr_write]);
    #[cfg(test)]
    LAST_LOGON_FAILURE_CLOSED_PIPES.store(closed, std::sync::atomic::Ordering::SeqCst);
    #[cfg(not(test))]
    let _ = closed;
    log::error!(
        "LogonUserW 失败 (用户: {}\\{}, 错误: {})",
        domain,
        username,
        error
    );
    anyhow::anyhow!(
        "LogonUserW 失败 (用户: {}\\{}): {}",
        domain,
        username,
        error
    )
}

/// 以指定用户身份创建进程并阻塞等待退出（在 spawn_blocking 线程中调用），
/// 返回进程输出；进程 PID 与 Job Object 句柄通过 oneshot 提前回传给异步调用方。
fn spawn_and_wait_as_user(
    cmdline: &str,
    username: &str,
    domain: &str,
    password: &str,
    working_dir: Option<&str>,
    show_window: bool,
    pid_tx: tokio::sync::oneshot::Sender<(u32, JobHandle)>,
) -> anyhow::Result<std::process::Output> {
    let mut stdout_read = null_mut();
    let mut stdout_write = null_mut();
    let mut stderr_read = null_mut();
    let mut stderr_write = null_mut();

    unsafe {
        if CreatePipe(&mut stdout_read, &mut stdout_write, std::ptr::null(), 0) == 0 {
            return Err(anyhow::anyhow!(
                "创建 stdout 管道失败: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    // 立即接管句柄：后续任何提前返回都由 RAII 关闭，不会漏掉 stdout 管道
    let stdout_read = KernelHandle::new(stdout_read);
    let stdout_write = KernelHandle::new(stdout_write);

    unsafe {
        if CreatePipe(&mut stderr_read, &mut stderr_write, std::ptr::null(), 0) == 0 {
            // stdout 两端的关闭时机与旧实现一致：本分支返回时立即释放
            return Err(anyhow::anyhow!(
                "创建 stderr 管道失败: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    let stderr_read = KernelHandle::new(stderr_read);
    let stderr_write = KernelHandle::new(stderr_write);

    let mut startup_info: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup_info.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    startup_info.dwFlags = 0x00000100;
    startup_info.hStdOutput = stdout_write.raw();
    startup_info.hStdError = stderr_write.raw();
    startup_info.hStdInput = null_mut();

    let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let mut cmdline_wide = crate::wchar::to_wide(cmdline);
    let working_dir_wide = working_dir.map(crate::wchar::to_wide);

    let flags = creation_flags(show_window);

    // 凭据登录统一走 win32::logon；失败时必须先关闭已创建的四个管道端点
    let user_token = match crate::win32::logon::logon_user(username, domain, password) {
        Ok(token) => token,
        Err(error) => {
            return Err(abandon_pipes_on_logon_failure(
                stdout_read,
                stdout_write,
                stderr_read,
                stderr_write,
                domain,
                username,
                error,
            ));
        }
    };

    log::debug!("LogonUserW 成功，用户令牌: {:?}", user_token);

    // 准备启动令牌：优先采用活动会话登录用户的真实令牌，回退改会话+加载配置文件。
    // 注意：等待路径仍重定向 stdout/stderr（STARTF_USESTDHANDLES），桌面标志与其共存。
    let launch = prepare_launch_token(user_token, username, show_window);
    apply_interactive_desktop(&mut startup_info, launch.desktop.as_ref());

    // 按目标用户生成环境块（USERPROFILE/APPDATA/TEMP 等指向其配置文件目录），
    // 避免沿用 SYSTEM 环境块导致 Electron 等程序启动即崩溃（0x80000003）
    let env_block = EnvBlock::for_user(launch.handle);

    let result = unsafe {
        CreateProcessAsUserW(
            launch.handle,
            std::ptr::null(),
            cmdline_wide.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            flags,
            env_block.as_ptr() as *const _,
            working_dir_wide
                .as_ref()
                .map(|d| d.as_ptr())
                .unwrap_or(std::ptr::null()),
            &startup_info,
            &mut process_info,
        )
    };

    // 关闭父进程持有的写端，让子进程退出后读端能看到 EOF（时机与旧实现一致）
    drop(stdout_write);
    drop(stderr_write);
    // launch（令牌句柄、配置文件卸载）与 env_block 在函数结束时自动清理：
    // 等待路径下配置文件会在进程退出后才卸载，符合 MSDN 建议

    if result == 0 {
        let error = std::io::Error::last_os_error();
        log::error!(
            "CreateProcessAsUserW 失败 (用户: {}\\{}, 命令: {}, 错误: {})",
            domain,
            username,
            cmdline,
            error
        );
        return Err(anyhow::anyhow!(
            "CreateProcessAsUserW 失败 (用户: {}\\{}): {}",
            domain,
            username,
            error
        ));
    }

    let pid = process_info.dwProcessId;

    log::debug!("CreateProcessAsUserW 成功，PID: {}", pid);

    // 等待路径挂载 KILL_ON_JOB_CLOSE 的 Job Object，超时时可成组终止整个进程树。
    // 创建/挂载逻辑与默认用户路径共用 process 模块的同一套实现。
    let job_handle = create_kill_on_close_job();
    if !assign_process_to_job(
        &job_handle,
        process_info.hProcess as std::os::windows::io::RawHandle,
    ) {
        log::warn!(
            "AssignProcessToJobObject 失败: {}，超时将回退到进程树终止",
            std::io::Error::last_os_error()
        );
    }

    let _ = pid_tx.send((pid, job_handle));

    // 读端所有权移交给抽空线程：句柄随线程闭包移动，读完由 RAII 关闭
    let stdout_handle = std::thread::spawn(move || drain_pipe_with_cap(stdout_read));
    let stderr_handle = std::thread::spawn(move || drain_pipe_with_cap(stderr_read));

    let process = KernelHandle::new(process_info.hProcess);
    let thread = KernelHandle::new(process_info.hThread);

    unsafe {
        WaitForSingleObject(process.raw(), 0xFFFFFFFF);
    }

    let mut exit_code: u32 = 0;
    unsafe {
        GetExitCodeProcess(process.raw(), &mut exit_code);
    }
    // 与旧实现相同的时机：拿到退出码后立即释放进程/线程句柄
    drop(process);
    drop(thread);

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();

    Ok(std::process::Output {
        status: std::process::ExitStatus::from_raw(exit_code),
        stdout,
        stderr,
    })
}

/// 单路子进程输出（stdout/stderr）最多保留的字节数。
///
/// 超过上限后仍会继续把管道抽空（避免管道缓冲区写满后子进程阻塞），
/// 但超出内容直接丢弃，并在保留内容末尾追加一次截断提示。
/// 防止失控进程无限刷输出导致服务内存无界增长。
const MAX_CAPTURED_OUTPUT_BYTES: usize = 1024 * 1024;

/// 截断提示（英文，避免日志/解码环节对非 ASCII 的处理差异）。
const OUTPUT_TRUNCATED_NOTICE: &[u8] =
    b"\n[rust-task: output truncated, exceeding 1 MiB capture limit]\n";

/// 持续读取匿名管道直到 EOF/出错，由 `KernelHandle` 在返回时关闭管道；最多保留
/// [`MAX_CAPTURED_OUTPUT_BYTES`] 字节，超出部分丢弃但继续抽空。
///
/// 在独立线程中调用（与进程等待并发），避免管道缓冲区写满导致子进程阻塞。
fn drain_pipe_with_cap(pipe: KernelHandle) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut bytes_read: u32 = 0;
    let mut truncated = false;
    unsafe {
        while ReadFile(
            pipe.raw(),
            chunk.as_mut_ptr() as *mut _,
            chunk.len() as u32,
            &mut bytes_read,
            null_mut(),
        ) != 0
        {
            if bytes_read == 0 {
                break;
            }
            let n = bytes_read as usize;
            let remaining = MAX_CAPTURED_OUTPUT_BYTES.saturating_sub(buf.len());
            if remaining > 0 {
                let take = n.min(remaining);
                buf.extend_from_slice(&chunk[..take]);
                // 本批只保留了一部分，标记已发生截断
                if take < n {
                    truncated = true;
                }
            } else {
                // 已达上限：本批全部丢弃（读取本身完成了管道抽空）
                truncated = true;
            }
        }
    }
    // pipe 在此处 drop：关闭时机与旧实现的末尾 CloseHandle 一致
    if truncated {
        buf.extend_from_slice(OUTPUT_TRUNCATED_NOTICE);
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::WriteFile;

    /// 两个用例都会写 `LAST_LOGON_FAILURE_CLOSED_PIPES`，串行化避免并行覆盖。
    static PIPE_FAILURE_COUNTER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 创建匿名管道，返回 (读端, 写端)
    fn create_test_pipe() -> (KernelHandle, KernelHandle) {
        let mut read = null_mut();
        let mut write = null_mut();
        let ok = unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) };
        assert_ne!(
            ok,
            0,
            "CreatePipe 失败: {}",
            std::io::Error::last_os_error()
        );
        (KernelHandle::new(read), KernelHandle::new(write))
    }

    /// 在独立线程向写端写入数据并关闭写端（数据量可能超过管道缓冲，
    /// 必须与 drain 并发，否则 WriteFile 会阻塞）。
    fn write_in_thread_then_close(
        write: KernelHandle,
        data: Vec<u8>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || unsafe {
            let mut written: u32 = 0;
            let ok = WriteFile(
                write.raw(),
                data.as_ptr() as *const _,
                data.len() as u32,
                &mut written,
                null_mut(),
            );
            assert_ne!(ok, 0);
            assert_eq!(written as usize, data.len());
            // 写端在此 drop：与旧实现的显式 CloseHandle 时机相同
        })
    }

    #[test]
    fn test_drain_pipe_returns_all_output_below_cap() {
        let (read, write) = create_test_pipe();
        let payload = b"hello rust-task".to_vec();
        let writer = write_in_thread_then_close(write, payload.clone());
        let out = drain_pipe_with_cap(read);
        writer.join().unwrap();
        assert_eq!(out, payload);
    }

    #[test]
    fn test_drain_pipe_truncates_output_over_cap() {
        let (read, write) = create_test_pipe();
        // 写入 2 MiB（远超 1 MiB 上限，也超过匿名管道默认缓冲，验证并发抽空不死锁）
        let payload = vec![b'x'; 2 * 1024 * 1024];
        let writer = write_in_thread_then_close(write, payload);
        let out = drain_pipe_with_cap(read);
        writer.join().unwrap();

        assert_eq!(
            out.len(),
            MAX_CAPTURED_OUTPUT_BYTES + OUTPUT_TRUNCATED_NOTICE.len(),
            "超出上限后应只保留 1 MiB 正文 + 截断提示"
        );
        assert!(
            out.ends_with(OUTPUT_TRUNCATED_NOTICE),
            "输出应以截断提示结尾"
        );
        assert!(
            out[..MAX_CAPTURED_OUTPUT_BYTES].iter().all(|&b| b == b'x'),
            "保留的正文应为原始数据"
        );
    }

    #[test]
    fn test_drain_pipe_empty_pipe_returns_empty_without_notice() {
        let (read, write) = create_test_pipe();
        // 不写入直接关闭写端 -> 读到 EOF
        drop(write);
        let out = drain_pipe_with_cap(read);
        assert!(out.is_empty());
    }

    #[test]
    fn test_invalid_handle_value_does_not_panic() {
        // 管道句柄无效时 ReadFile 立即失败，函数应返回空内容且不 panic
        let out = drain_pipe_with_cap(KernelHandle::new(INVALID_HANDLE_VALUE));
        // INVALID_HANDLE_VALUE 不是合法管道读端，RAII 也不会对它调 CloseHandle
        assert!(out.is_empty());
    }

    #[test]
    fn test_build_command_line() {
        // 无空格：与原有行为一致（空格分隔）
        assert_eq!(
            build_command_line("ping", &["-n".to_string(), "1".to_string()]),
            "ping -n 1"
        );
        // 路径含空格：路径与参数均需引号包裹
        assert_eq!(
            build_command_line(
                "C:\\Program Files\\app.exe",
                &["--out".to_string(), "a b.txt".to_string()]
            ),
            "\"C:\\Program Files\\app.exe\" --out \"a b.txt\""
        );
    }

    /// 一个确定不存在的本地账户：LogonUserW 立即失败，不会产生有效令牌。
    fn invalid_user() -> UserConfig {
        UserConfig {
            username: "rust-task-no-such-user".to_string(),
            domain: ".".to_string(),
            password: Some("no-such-password".to_string()),
            password_encrypted: None,
        }
    }

    fn test_action() -> Action {
        Action {
            path: "cmd.exe".to_string(),
            name: None,
            args: Vec::new(),
            working_dir: None,
            timeout_secs: None,
            no_wait: false,
            skip_if_running: false,
            debug: false,
            show_window: false,
            run_as: None,
            shutdown_cmd: None,
            shutdown_args: Vec::new(),
            shutdown_wait_secs: 10,
        }
    }

    #[test]
    fn test_logon_failure_closes_all_pipe_handles() {
        let _serial = PIPE_FAILURE_COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 直接断言四个端点都能被关闭（close() 成功即证明该句柄已被收尾）
        let (stdout_read, stdout_write) = create_test_pipe();
        let (stderr_read, stderr_write) = create_test_pipe();
        assert_eq!(
            close_pipe_ends([stdout_read, stdout_write, stderr_read, stderr_write]),
            4,
            "登录失败时必须关闭全部四个管道端点"
        );

        // 走失败收尾分支：错误需带用户名，供日志定位是哪个账户登录失败
        let (stdout_read, stdout_write) = create_test_pipe();
        let (stderr_read, stderr_write) = create_test_pipe();
        let error = abandon_pipes_on_logon_failure(
            stdout_read,
            stdout_write,
            stderr_read,
            stderr_write,
            ".",
            "rust-task-no-such-user",
            std::io::Error::from_raw_os_error(1326),
        );
        assert_eq!(
            LAST_LOGON_FAILURE_CLOSED_PIPES.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "失败收尾应关闭全部四个端点"
        );
        let text = error.to_string();
        assert!(text.contains("LogonUserW 失败"), "{text}");
        assert!(
            text.contains("rust-task-no-such-user"),
            "错误应带用户名：{text}"
        );
    }

    #[test]
    fn test_detached_logon_failure_propagates_error_with_user() {
        let error = spawn_process_as_user_detached(&test_action(), &invalid_user(), false)
            .expect_err("不存在的账户不可能启动进程");
        let text = error.to_string();
        assert!(text.contains("LogonUserW 失败"), "{text}");
        assert!(
            text.contains("rust-task-no-such-user"),
            "错误应带用户名：{text}"
        );
    }

    #[test]
    fn test_wait_path_logon_failure_propagates_error_with_user() {
        let _serial = PIPE_FAILURE_COUNTER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        LAST_LOGON_FAILURE_CLOSED_PIPES.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);

        let (tx, _rx) = tokio::sync::oneshot::channel();
        let error = spawn_and_wait_as_user(
            "cmd.exe",
            "rust-task-no-such-user",
            ".",
            "no-such-password",
            None,
            false,
            tx,
        )
        .expect_err("不存在的账户不可能启动进程");
        let text = error.to_string();
        assert!(text.contains("LogonUserW 失败"), "{text}");
        assert!(
            text.contains("rust-task-no-such-user"),
            "错误应带用户名：{text}"
        );
        // 等待路径失败时必须由收尾函数关闭全部四个管道端点（防止句柄泄漏）
        assert_eq!(
            LAST_LOGON_FAILURE_CLOSED_PIPES.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "登录失败时等待路径应关闭四个管道端点"
        );
    }
}
