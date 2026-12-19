//! 进程优雅关闭与强制终止。
//!
//! 终止优先级（见 [`terminate_process_with_grace`]）：
//! 1. 配置的 shutdown_cmd 关闭命令；
//! 2. WM_CLOSE / WM_QUIT 窗口/线程消息（3 轮，每轮间隔 5 秒）；
//! 3. Job Object 或 TerminateProcess 强制终止。
//!
//! 所有按进程名的清理都经 process 模块过滤掉启动前已存在的 PID，避免误杀。

use crate::config::Action;

use super::output::decode_windows_output;
use super::process::{
    check_processes_running_filtered, get_new_pids, kill_process_by_name_filtered,
    kill_process_tree_with_job, run_taskkill, JobHandle,
};
use crate::win32::toolhelp::{for_each_process, thread_ids_of};

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
    PostThreadMessageW, WM_CLOSE, WM_QUIT,
};

thread_local! {
    static TARGET_PID: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static CLOSE_MESSAGE: std::cell::Cell<u32> = const { std::cell::Cell::new(WM_CLOSE) };
    static FOUND_VISIBLE_WINDOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FOUND_ANY_WINDOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

unsafe extern "system" fn enum_windows_close_callback(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    let mut window_pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut window_pid);

    TARGET_PID.with(|pid_cell| {
        if window_pid == pid_cell.get() {
            FOUND_ANY_WINDOW.with(|f| f.set(true));
            if IsWindowVisible(hwnd) != 0 {
                FOUND_VISIBLE_WINDOW.with(|f| f.set(true));
            }
            let msg = CLOSE_MESSAGE.with(|m| m.get());
            PostMessageW(hwnd, msg, 0, 0);
        }
    });

    1
}

unsafe extern "system" fn enum_windows_check_visible_callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let mut window_pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut window_pid);

    let target_pid = lparam as u32;
    if window_pid == target_pid && IsWindowVisible(hwnd) != 0 {
        let text_len = GetWindowTextLengthW(hwnd);
        if text_len > 0 {
            return 0;
        }
    }

    1
}

fn has_visible_window(pid: u32) -> bool {
    unsafe {
        let result = EnumWindows(Some(enum_windows_check_visible_callback), pid as LPARAM);
        result == 0
    }
}

unsafe fn send_close_message_to_process(pid: u32, message: u32) -> (bool, bool) {
    TARGET_PID.with(|pid_cell| {
        pid_cell.set(pid);
    });
    CLOSE_MESSAGE.with(|m| {
        m.set(message);
    });
    FOUND_VISIBLE_WINDOW.with(|f| {
        f.set(false);
    });
    FOUND_ANY_WINDOW.with(|f| {
        f.set(false);
    });

    EnumWindows(Some(enum_windows_close_callback), 0);

    (
        FOUND_VISIBLE_WINDOW.with(|f| f.get()),
        FOUND_ANY_WINDOW.with(|f| f.get()),
    )
}

/// 在候选 PID 中识别主进程：优先无父进程在集合内的根进程且有可见窗口者
fn find_main_process(pids: &[u32]) -> Option<u32> {
    if pids.is_empty() {
        return None;
    }

    let mut parent_child_map: std::collections::HashMap<u32, Vec<u32>> =
        std::collections::HashMap::new();
    let mut pid_set = std::collections::HashSet::new();
    for pid in pids {
        pid_set.insert(*pid);
    }

    let snapshot_ok = for_each_process(|pe32| {
        let pid = pe32.th32ProcessID;
        let parent_id = pe32.th32ParentProcessID;
        // 只关心候选集合内部的父子关系，集合外的进程与本任务无关
        if pid_set.contains(&pid) && pid_set.contains(&parent_id) {
            parent_child_map.entry(parent_id).or_default().push(pid);
        }
        true
    });

    // 拿不到进程列表时无法判定父子关系，沿用原实现：直接取候选列表首个
    if !snapshot_ok {
        return pids.first().copied();
    }

    let mut root_pids: Vec<u32> = pids
        .iter()
        .filter(|pid| {
            !parent_child_map
                .values()
                .any(|children| children.contains(pid))
        })
        .copied()
        .collect();

    if root_pids.is_empty() {
        root_pids = pids.to_vec();
    }

    for pid in &root_pids {
        if has_visible_window(*pid) {
            return Some(*pid);
        }
    }

    for pid in pids {
        if has_visible_window(*pid) {
            return Some(*pid);
        }
    }

    root_pids.first().copied()
}

fn post_quit_to_main_thread(pid: u32) -> bool {
    let thread_ids = thread_ids_of(pid);
    if thread_ids.is_empty() {
        log::debug!("进程 {} 没有找到任何线程", pid);
        return false;
    }

    let mut success_count = 0u32;
    for thread_id in &thread_ids {
        unsafe {
            let result = PostThreadMessageW(*thread_id, WM_QUIT, 0, 0);
            if result != 0 {
                success_count += 1;
            }
        }
    }

    if success_count > 0 {
        log::debug!(
            "已向进程 {} 的 {}/{} 个线程发送 WM_QUIT 消息",
            pid,
            success_count,
            thread_ids.len()
        );
        true
    } else {
        log::debug!(
            "PostThreadMessageW 全部失败 (进程 {}，共 {} 个线程)",
            pid,
            thread_ids.len()
        );
        false
    }
}

/// 用 `taskkill /PID`（不带 `/F`）请求进程优雅退出，成功后等待 `wait_secs` 秒。
///
/// 走 [`run_taskkill`] 的 async 实现：原先这里是同步 `std::process::Command`，
/// 调用方必须包一层 `spawn_blocking` 才不至于阻塞运行时；统一后直接 await。
async fn try_taskkill_pid_graceful(pid: u32, wait_secs: u64) -> bool {
    log::debug!("尝试使用 taskkill 优雅关闭进程 PID: {}", pid);

    match run_taskkill(pid, false).await {
        Ok(()) => {
            log::debug!(
                "taskkill /PID {} 优雅关闭请求已发送，等待 {} 秒",
                pid,
                wait_secs
            );
            tokio::time::sleep(std::time::Duration::from_secs(wait_secs)).await;
            true
        }
        Err(stderr) => {
            log::debug!("taskkill /PID {} 优雅关闭失败: {}", pid, stderr);
            false
        }
    }
}

/// 尝试通过窗口/线程消息优雅关闭进程，3 轮策略全部失败后返回 false
async fn shutdown_process_gracefully(pid: u32, program_name: &str, existing_pids: &[u32]) -> bool {
    log::debug!("尝试优雅关闭进程: {} (程序名: {})", pid, program_name);

    let active_pids = get_new_pids(program_name, existing_pids);

    if active_pids.is_empty() {
        log::debug!("作业中的进程已全部退出");
        return true;
    }

    log::debug!(
        "作业中仍有 {} 个活跃进程: {:?}",
        active_pids.len(),
        active_pids
    );

    let main_pid = find_main_process(&active_pids).unwrap_or(pid);
    log::debug!("识别到主进程: {}", main_pid);

    let (has_visible_window, has_any_window) =
        unsafe { send_close_message_to_process(main_pid, WM_CLOSE) };

    if has_visible_window {
        log::debug!("已向主进程 {} 发送 WM_CLOSE 消息（有可见窗口）", main_pid);
    } else if has_any_window {
        log::debug!("已向主进程 {} 发送 WM_CLOSE 消息（有隐藏窗口）", main_pid);
    } else {
        // 无任何顶层窗口（可见或隐藏）：WM_CLOSE/WM_QUIT 需要目标进程有消息循环，
        // 控制台程序不会处理，原实现会白等 3×5 秒才强杀。这里直接交回调用方强制终止，
        // 把「等 15 秒」换成「立即强杀」。
        // 已知局限：EnumWindows 不枚举消息-only 窗口（HWND_MESSAGE），这类进程本可
        // 响应 WM_QUIT，现在会被直接强杀——以罕见场景换掉常见场景的 15 秒无谓等待。
        log::debug!("主进程 {} 无窗口，跳过消息等待直接强制终止", main_pid);
        return false;
    }

    for attempt in 1..=3 {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;

        let active_pids = get_new_pids(program_name, existing_pids);

        if active_pids.is_empty() {
            log::debug!("作业中的进程已全部退出");
            return true;
        }

        log::debug!(
            "第 {} 次检查，仍有 {} 个活跃进程: {:?}",
            attempt,
            active_pids.len(),
            active_pids
        );

        let current_main = find_main_process(&active_pids).unwrap_or(main_pid);

        match attempt {
            1 => {
                log::debug!(
                    "策略1：向主进程 {} 发送 WM_QUIT 消息（窗口+线程）",
                    current_main
                );
                unsafe {
                    let (_, has_win) = send_close_message_to_process(current_main, WM_QUIT);
                    if !has_win {
                        log::debug!("主进程无窗口，仅通过 PostThreadMessage 发送 WM_QUIT");
                    }
                    let _ = post_quit_to_main_thread(current_main);
                }
            }
            2 => {
                log::debug!("策略2：使用 taskkill /PID {} 优雅关闭主进程", current_main);
                if try_taskkill_pid_graceful(current_main, 0).await {
                    log::debug!("taskkill /PID 请求已发送");
                }
            }
            3 => {
                log::debug!("策略3：向所有活跃进程广播 WM_CLOSE + WM_QUIT");
                for active_pid in &active_pids {
                    unsafe {
                        send_close_message_to_process(*active_pid, WM_CLOSE);
                        send_close_message_to_process(*active_pid, WM_QUIT);
                    }
                    let _ = post_quit_to_main_thread(*active_pid);
                }
            }
            _ => {}
        }
    }

    log::warn!("进程 {} 优雅关闭失败，将强制终止", pid);
    false
}

/// 执行配置的自定义关闭命令，成功后等待指定秒数
async fn execute_shutdown_cmd(cmd: &str, args: &[String], wait_secs: u64) -> bool {
    log::debug!("执行关闭命令: {} {:?}", cmd, args);

    let output = match tokio::process::Command::new(cmd).args(args).output().await {
        Ok(o) => o,
        Err(e) => {
            log::warn!("执行关闭命令失败: {}", e);
            return false;
        }
    };

    if output.status.success() {
        log::debug!("关闭命令执行成功");
        tokio::time::sleep(std::time::Duration::from_secs(wait_secs)).await;
        true
    } else {
        let stderr = decode_windows_output(&output.stderr);
        log::warn!("关闭命令执行失败: {}", stderr);
        false
    }
}

/// 超时/停止时终止进程的统一入口，按 关闭命令 → 优雅关闭 → 强制终止 的优先级执行
pub(super) async fn terminate_process_with_grace(
    action: &Action,
    pid: Option<u32>,
    job_handle: &JobHandle,
    program_name: &str,
    existing_pids: &[u32],
) {
    if let Some(ref shutdown_cmd) = action.shutdown_cmd {
        log::debug!("使用配置的关闭命令终止进程");
        if !execute_shutdown_cmd(
            shutdown_cmd,
            &action.shutdown_args,
            action.shutdown_wait_secs,
        )
        .await
        {
            log::warn!("关闭命令执行失败，尝试优雅关闭");
            if let Some(pid) = pid {
                if !shutdown_process_gracefully(pid, program_name, existing_pids).await {
                    log::warn!("优雅关闭失败，强制终止进程");
                    kill_process_tree_with_job(pid, job_handle, existing_pids).await;
                }
            } else {
                log::warn!("无法获取PID，使用进程名强制终止");
                kill_process_by_name_filtered(program_name, existing_pids).await;
            }
        } else if check_processes_running_filtered(program_name, existing_pids) {
            log::warn!("关闭命令执行成功但仍有进程运行，强制终止");
            kill_process_tree_with_job(pid.unwrap_or(0), job_handle, existing_pids).await;
        }
    } else if let Some(pid) = pid {
        log::debug!("未配置关闭命令，尝试优雅关闭进程");
        if !shutdown_process_gracefully(pid, program_name, existing_pids).await {
            log::warn!("优雅关闭失败，强制终止进程");
            kill_process_tree_with_job(pid, job_handle, existing_pids).await;
        }
    } else {
        log::warn!("无法获取PID，使用进程名强制终止");
        kill_process_by_name_filtered(program_name, existing_pids).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 不存在的 PID 不应被误判为「有可见窗口」或「有线程」：
    /// 优雅关闭的三轮策略全建立在这两个判定上，误判会让超时清理白等 15 秒。
    #[test]
    fn test_window_and_thread_probes_reject_missing_pid() {
        let missing = 0x7FFF_FF00u32;
        assert!(!has_visible_window(missing));
        assert!(!post_quit_to_main_thread(missing));
    }

    /// 主进程识别：候选为空时返回 None；快照里找不到父子关系的候选
    /// 按原实现回退为首个 PID（不能返回 None，否则调用方会退回父进程 PID）。
    #[test]
    fn test_find_main_process_fallbacks() {
        assert_eq!(find_main_process(&[]), None);
        assert_eq!(
            find_main_process(&[0x7FFF_FF00, 0x7FFF_FF01]),
            Some(0x7FFF_FF00)
        );
    }

    /// taskkill 优雅关闭对不存在的 PID 必须返回 false（而不是误报成功、
    /// 让上层跳过强制终止，留下一个还在跑的进程）。
    #[tokio::test]
    async fn test_graceful_taskkill_reports_failure_for_missing_pid() {
        assert!(!try_taskkill_pid_graceful(0x7FFF_FF00, 0).await);
    }
}
