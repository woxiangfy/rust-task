//! 服务管理命令：install / uninstall / start / stop / restart / status。
//!
//! 全部通过 `super::open_scm` / `super::open_service` 打开句柄，不再各自重复
//! `OpenSCManagerW`/`OpenServiceW` 的判空与 RAII 样板；错误文案仍按各命令原有
//! 措辞输出（install/uninstall 额外在 stderr 打一行，start/stop 只在返回值里带
//! 错误）。

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SERVICE_EXISTS};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfigW, ControlService, CreateServiceW, DeleteService, QueryServiceStatus,
    StartServiceW, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE, SERVICE_ALL_ACCESS,
    SERVICE_CONTROL_STOP, SERVICE_ERROR_NORMAL, SERVICE_NO_CHANGE, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING, SERVICE_STOP, SERVICE_STOPPED,
    SERVICE_STOP_PENDING, SERVICE_WIN32_OWN_PROCESS,
};

use crate::win32::cmdline::quote_arg;
use crate::win32::handle::ScHandle;
use crate::win32::service_config::{self, ServiceStartType};

use super::{empty_service_status, open_scm, open_service, SERVICE_DISPLAY_NAME, SERVICE_NAME};

/// 停止/启动等待的轮询参数：每 100ms 查询一次，最多 60 次 ≈ 6 秒
/// （install 更新、uninstall、restart 三条路径统一使用，避免出现 3 秒/6 秒两套上限）
const SERVICE_STATUS_POLL_INTERVAL_MS: u64 = 100;
const SERVICE_STATUS_POLL_ATTEMPTS: u32 = 60;

/// 构造注册到 SCM 的服务命令行（`lpBinaryPathName`）：
/// `[含空格则加引号的 exe] --run-as-service [--config 含空格则加引号的配置绝对路径]`。
///
/// 相对的 config 路径以 `exe_dir`（exe 所在目录）为基准解析为绝对路径（SCM 启动
/// 服务时的工作目录是 `C:\Windows\System32`，不能依赖相对路径）；`config_arg` 为
/// None 表示使用程序内置默认配置（tasks.toml），不附加 --config。抽成纯函数便于
/// 单测引号规则。
fn build_service_bin_path(
    exe_path: &std::path::Path,
    exe_dir: &std::path::Path,
    config_arg: Option<&str>,
) -> Result<String> {
    // 与 run_as 启动路径共用同一份引号规则：含空白/内嵌引号时都能正确转义
    let mut bin_path = quote_arg(&exe_path.to_string_lossy());

    /// 按 Windows 命令行规则追加一个参数（`--config` 这类开关本身无需引号）
    fn push_arg(bin_path: &mut String, arg: &str) {
        bin_path.push(' ');
        bin_path.push_str(&quote_arg(arg));
    }

    push_arg(&mut bin_path, "--run-as-service");

    if let Some(config) = config_arg {
        let config_path = std::path::Path::new(config);
        let abs_config = if config_path.is_absolute() {
            config_path.to_path_buf()
        } else {
            exe_dir.join(config_path)
        };
        push_arg(&mut bin_path, "--config");
        push_arg(&mut bin_path, &abs_config.to_string_lossy());
    }

    Ok(bin_path)
}

/// 请求服务停止并轮询等待至 STOPPED。
///
/// 每 100ms 查询一次状态，最多等待约 6 秒。对 StartPending 状态会持续重试停止
/// 控制（服务刚启动尚未接受 STOP 时 SCM 返回 ERROR_SERVICE_CANNOT_ACCEPT_CTRL）；
/// StopPending 状态只等待、不重复发信号；已经 STOPPED 立即返回。查询本身失败时
/// 提前返回 false，由调用方决定是否继续（如卸载时强删）。
///
/// # Safety
/// 调用方必须保证 `service` 是有效的、尚未关闭的 SCM 服务句柄。
unsafe fn stop_and_wait_service(service: SC_HANDLE) -> bool {
    let mut status = empty_service_status();
    for _ in 0..SERVICE_STATUS_POLL_ATTEMPTS {
        if QueryServiceStatus(service, &mut status) == 0 {
            return false;
        }
        match status.dwCurrentState {
            SERVICE_STOPPED => return true,
            SERVICE_STOP_PENDING => {
                // 停止流程已在 SCM 侧进行，只等待终态，不重复发信号
            }
            // RUNNING / START_PENDING / 其他活动态：尝试发停止信号；失败（如尚未
            // 接受控制、服务刚好已退出）下一轮继续
            _ => {
                ControlService(service, SERVICE_CONTROL_STOP, &mut status);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(
            SERVICE_STATUS_POLL_INTERVAL_MS,
        ));
    }
    // 最后一次 sleep 后可能恰好停止，补查一次
    QueryServiceStatus(service, &mut status) != 0 && status.dwCurrentState == SERVICE_STOPPED
}

/// 一次性描述「要装成什么服务」：创建与原地更新共用同一份参数。
///
/// 收成一个结构体而非逐一加参数：`ensure_service_configured` 已有 5 个参数，
/// 再加描述与启动类型就会让调用点无法看出实参对应关系。
struct ServiceSpec<'a> {
    /// 服务名（SCM 内部标识）
    service_name: &'a str,
    /// 显示名称（services.msc 的「名称」列）
    display_name: &'a str,
    /// 描述（services.msc 的「描述」列）
    description: &'a str,
    /// 服务命令行（`lpBinaryPathName`）
    bin_path: &'a str,
    /// 启动类型
    start_type: ServiceStartType,
}

/// 把描述/失败恢复/延迟启动写入已打开的服务句柄，并把失败项打成 WARN。
///
/// 抽取出来是为了让「创建」和「原地更新」两条路径共用：过去它们只差在是否新建，
/// 附加配置则一处都没有——重装服务后失败恢复动作会静默丢失。
fn apply_extended_config(service: SC_HANDLE, start_type: ServiceStartType, description: &str) {
    for outcome in unsafe { service_config::apply_extended(service, start_type, description) } {
        match outcome.result {
            Ok(()) => log::debug!("服务设置已应用: {}", outcome.name),
            Err(code) => {
                // 单项失败不阻断安装：服务主体已经可用，这里只是少了一项增强。
                // 仍要打出来——静默丢弃会让人以为「配了失败恢复」，实际没有。
                eprintln!(
                    "[WARNING] {} 设置失败: {} (code: {})",
                    outcome.name,
                    std::io::Error::from_raw_os_error(code as i32),
                    code
                );
            }
        }
    }
}

/// 在给定 SCM 句柄上确保服务存在、命令行与 `spec` 一致，并写入附加配置。
///
/// - 服务不存在：按 `spec.start_type` 启动类型创建（OWN_PROCESS / 常规错误控制），返回 `true`。
/// - 服务已存在：**原地**调用 `ChangeServiceConfigW` 更新命令行与启动类型（其余配置传
///   `SERVICE_NO_CHANGE`），返回 `false`。不再走"停止→DeleteService→重建"——
///   旧路径在中间任一步失败会留下无服务窗口，且会丢失服务描述等附加配置。
///   更新前若服务处于活动态（RUNNING/StartPending）则先停止并等待 STOPPED，
///   更新后恢复启动（binPath 变更对已运行进程不生效，必须重启进程才能换新二进制）。
///
/// 两条路径都会在句柄有效期内写入描述 / 失败恢复 / 延迟启动标记。
fn ensure_service_configured(sc_manager: SC_HANDLE, spec: &ServiceSpec<'_>) -> Result<bool> {
    let service_name_w = crate::wchar::to_wide(spec.service_name);
    let display_name_w = crate::wchar::to_wide(spec.display_name);
    let bin_path_w = crate::wchar::to_wide(spec.bin_path);

    let service = unsafe {
        CreateServiceW(
            sc_manager,
            service_name_w.as_ptr(),
            display_name_w.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            spec.start_type.raw(),
            SERVICE_ERROR_NORMAL,
            bin_path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };

    if !service.is_null() {
        // 新建成功后句柄仍需用于写附加配置，写完再交给 RAII 关闭
        apply_extended_config(service, spec.start_type, spec.description);
        drop(ScHandle(service));
        return Ok(true);
    }

    let create_err = std::io::Error::last_os_error();
    let create_code = create_err.raw_os_error().unwrap_or(0);
    if create_code != ERROR_SERVICE_EXISTS as i32 {
        return Err(anyhow::anyhow!(
            "创建服务失败: {} (code: {})",
            create_err,
            create_code
        ));
    }

    println!("[INFO] 服务已存在，正在原地更新命令行配置（不删除服务）...");

    let service = open_service(sc_manager, spec.service_name, SERVICE_ALL_ACCESS)
        .map_err(|err| anyhow::anyhow!("打开已存在的服务失败: {}", err))?;

    // 记录更新前是否应处于运行态（StartPending 也视为"应运行"，更新后一并恢复）
    let mut status = empty_service_status();
    let was_active = unsafe {
        if QueryServiceStatus(service.0, &mut status) == 0 {
            return Err(anyhow::anyhow!(
                "查询已存在服务的状态失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        matches!(
            status.dwCurrentState,
            SERVICE_RUNNING | SERVICE_START_PENDING
        )
    };

    if was_active {
        println!("[INFO] 服务正在运行，先停止以应用新命令行...");
        if !unsafe { stop_and_wait_service(service.0) } {
            return Err(anyhow::anyhow!(
                "服务未能在 {} 秒内停止，已取消原地更新；请手动停止服务后重试",
                SERVICE_STATUS_POLL_ATTEMPTS as u64 * SERVICE_STATUS_POLL_INTERVAL_MS / 1000
            ));
        }
    }

    let changed = unsafe {
        ChangeServiceConfigW(
            service.0,
            SERVICE_NO_CHANGE,
            // 启动类型按 `--start-type` 重写（未指定时为 Auto）：
            // 原地更新不再是「只改命令行」，重装时的启动类型选择也必须生效
            spec.start_type.raw(),
            SERVICE_NO_CHANGE,
            bin_path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if changed == 0 {
        return Err(anyhow::anyhow!(
            "原地更新服务配置失败: {}",
            std::io::Error::last_os_error()
        ));
    }

    // 命令行与启动类型已生效，附加配置（描述/失败恢复/延迟启动）随后写入。
    // 放在停止→更新→重启的窗口之外：这几项与进程无关，不需要服务处于停止态。
    apply_extended_config(service.0, spec.start_type, spec.description);

    if was_active {
        println!("[INFO] 命令行已更新，重新启动服务...");
        let started = unsafe { StartServiceW(service.0, 0, std::ptr::null()) };
        if started == 0 {
            // 配置本身已更新成功，仅启动失败：报错提示手动启动，不回滚已生效的配置
            return Err(anyhow::anyhow!(
                "服务命令行已更新，但自动重新启动失败（请手动启动服务）: {}",
                std::io::Error::last_os_error()
            ));
        }
    }

    Ok(false)
}

/// 注册（或原地更新）服务所需的最小参数集。
///
/// 与 [`crate::cli::Args`] 解耦：安装只关心配置文件路径与日志目录（回显用），
/// 面板与 `server install` 都直接构造本结构，不再伪造一整套运行参数。
pub(crate) struct InstallOptions {
    /// 配置文件路径（非默认值时写入服务命令行 `--config`）
    pub config: String,
    /// 日志目录（仅用于安装完成后的回显）
    pub log_dir: String,
}

impl InstallOptions {
    /// 默认配置文件路径（与 CLI 默认值一致，不写入服务命令行）
    pub(crate) const DEFAULT_CONFIG: &'static str = "tasks.toml";
    /// 服务默认日志目录（仅回显用）
    pub(crate) const DEFAULT_LOG_DIR: &'static str = "logs";

    pub(crate) fn new(config: impl Into<String>) -> Self {
        Self {
            config: config.into(),
            log_dir: Self::DEFAULT_LOG_DIR.to_string(),
        }
    }
}

pub(crate) fn install_service(
    options: &InstallOptions,
    start_type: ServiceStartType,
) -> Result<()> {
    let exe_path = std::env::current_exe().context("Failed to get current executable path")?;
    let exe_dir = crate::path_resolver::exe_dir().context("无法获取当前可执行文件的所在目录")?;
    log::debug!("Executable path: {}", exe_path.to_string_lossy());

    // 仅当用户显式指定了非默认配置时才把 --config 写入服务命令行
    let config_arg = if options.config != InstallOptions::DEFAULT_CONFIG {
        Some(options.config.as_str())
    } else {
        None
    };
    let bin_path = build_service_bin_path(&exe_path, &exe_dir, config_arg)?;
    log::debug!("Service binPath: {}", bin_path);

    let sc_manager = match open_scm(SC_MANAGER_CREATE_SERVICE) {
        Ok(guard) => guard,
        Err(err) => {
            let code = err.raw_os_error().unwrap_or(0);
            eprintln!("[ERROR] OpenSCManagerW failed: {} (code: {})", err, code);
            return Err(anyhow::anyhow!(
                "Failed to open SC Manager: {} (code: {})",
                err,
                code
            ));
        }
    };

    let spec = ServiceSpec {
        service_name: SERVICE_NAME,
        display_name: SERVICE_DISPLAY_NAME,
        description: super::SERVICE_DESCRIPTION,
        bin_path: &bin_path,
        start_type,
    };
    let created = ensure_service_configured(sc_manager.0, &spec)?;

    if created {
        println!("Service installed successfully: {}", SERVICE_NAME);
    } else {
        println!("Service updated in place successfully: {}", SERVICE_NAME);
    }
    println!("Start type: {}", start_type.label());
    println!("Configuration file: {}", options.config);
    println!("Log directory: {}", options.log_dir);
    Ok(())
}

pub(crate) fn uninstall_service() -> Result<()> {
    let sc_manager = match open_scm(SC_MANAGER_CONNECT) {
        Ok(guard) => guard,
        Err(err) => {
            let code = err.raw_os_error().unwrap_or(0);
            eprintln!("[ERROR] OpenSCManagerW failed: {} (code: {})", err, code);
            return Err(anyhow::anyhow!(
                "Failed to open SC Manager: {} (code: {})",
                err,
                code
            ));
        }
    };

    let service = match open_service(sc_manager.0, SERVICE_NAME, SERVICE_ALL_ACCESS) {
        Ok(guard) => guard,
        Err(err) => {
            let code = err.raw_os_error().unwrap_or(0);
            eprintln!("[ERROR] OpenServiceW failed: {} (code: {})", err, code);
            return Err(anyhow::anyhow!(
                "Failed to open service: {} (code: {})",
                err,
                code
            ));
        }
    };

    let mut status = empty_service_status();
    let success = unsafe { QueryServiceStatus(service.0, &mut status) };
    if success != 0 {
        let status_text = crate::win32::scm::ServiceState::from_raw(status.dwCurrentState).label();
        log::debug!("Current service state: {}", status_text);
    }

    if status.dwCurrentState == SERVICE_RUNNING {
        println!("[INFO] Service is running, sending stop signal...");
    }

    // 统一走"停止 + 等待 STOPPED"：覆盖 RUNNING/StartPending/StopPending 各状态，
    // 已停止时立即返回，不再依赖单次 ControlService 是否成功
    println!("[INFO] Waiting for service to stop...");
    let stopped = unsafe { stop_and_wait_service(service.0) };
    if stopped {
        log::debug!("Service is stopped");
    } else {
        eprintln!(
            "[WARNING] Service did not fully stop after {} seconds, trying to delete anyway...",
            SERVICE_STATUS_POLL_ATTEMPTS as u64 * SERVICE_STATUS_POLL_INTERVAL_MS / 1000
        );
    }

    log::debug!("Attempting to delete service...");
    let success = unsafe { DeleteService(service.0) };

    if success == 0 {
        let err = std::io::Error::last_os_error();
        let err_code = err.raw_os_error().unwrap_or(0);
        eprintln!("[ERROR] DeleteService failed: {} (code: {})", err, err_code);

        if err_code == ERROR_ACCESS_DENIED as i32 {
            eprintln!("[INFO] Access denied. Possible reasons:");
            eprintln!("  1. You need to run this as Administrator");
            eprintln!("  2. The service may still be running");
            eprintln!("  3. Another process may be holding a handle to the service");
        }

        return Err(anyhow::anyhow!(
            "Failed to delete service: {} (code: {})",
            err,
            err_code
        ));
    }

    log::debug!("DeleteService succeeded");
    println!("Service uninstalled successfully");
    Ok(())
}

/// `server start` / `server stop` 共用：打开 SCM 与目标服务，错误文案保持一致。
///
/// SCM 句柄也一并返回，由调用方持有到函数结束——服务句柄在 SCM 关闭后依然有效，
/// 但保持与收敛前相同的存活期，避免任何行为差异。
fn open_scm_and_service(access: u32) -> Result<(ScHandle, ScHandle)> {
    let sc_manager = open_scm(SC_MANAGER_CONNECT)
        .map_err(|err| anyhow::anyhow!("Failed to open SC Manager: {}", err))?;
    let service = open_service(sc_manager.0, SERVICE_NAME, access)
        .map_err(|err| anyhow::anyhow!("Failed to open service: {}", err))?;
    Ok((sc_manager, service))
}

pub(crate) fn start_service() -> Result<()> {
    let (_sc_manager, service) = open_scm_and_service(SERVICE_START)?;

    let success = unsafe { StartServiceW(service.0, 0, std::ptr::null()) };

    if success == 0 {
        return Err(anyhow::anyhow!(
            "Failed to start service: {}",
            std::io::Error::last_os_error()
        ));
    }

    println!("Service started successfully");
    Ok(())
}

pub(crate) fn stop_service() -> Result<()> {
    // 除了 STOP，还要 QUERY_STATUS：`stop_and_wait_service` 靠轮询状态判断是否到位
    let (_sc_manager, service) = open_scm_and_service(SERVICE_STOP | SERVICE_QUERY_STATUS)?;

    // 只发 ControlService 就返回是不够的：调用方（图形面板）紧接着会刷新状态，
    // 而这一刻 SCM 往往还在报 Running/StopPending，界面就会停在旧状态上。
    // 与 uninstall 走同一条「停止 + 等 STOPPED」的路径，语义保持一致。
    let stopped = unsafe { stop_and_wait_service(service.0) };
    if !stopped {
        return Err(anyhow::anyhow!(
            "Failed to stop service: 服务未在 {} ms 内进入 STOPPED",
            SERVICE_STATUS_POLL_ATTEMPTS as u64 * SERVICE_STATUS_POLL_INTERVAL_MS
        ));
    }

    println!("Service stopped successfully");
    Ok(())
}

pub(crate) fn restart_service() -> Result<()> {
    // 已经停着的服务没有「重启」可言：这时再发停止指令，SCM 会回 1052
    // (ERROR_SERVICE_NOT_ACTIVE)，用户看到的是「重启失败」，而他的意图只是
    // 「让它按最新配置跑起来」。这种情况直接启动即可。
    //
    // 查询走统一快照：服务不存在与「拒绝访问」不再混为一谈——后者会带着
    // 「请以管理员身份运行」的错误直接上抛，而不是被说成「未注册」。
    let snapshot = crate::win32::scm::query(SERVICE_NAME)?;
    if !snapshot.is_installed() {
        anyhow::bail!("服务未注册，无法重启");
    }
    if snapshot.state == crate::win32::scm::ServiceState::Stopped {
        println!("[INFO] Service is already stopped, starting it directly");
        return start_service();
    }
    // RUNNING / START_PENDING：stop_service 内部会把 StartPending 也停下来并等到 STOPPED

    stop_service()?;
    start_service()?;
    println!("Service restarted successfully");
    Ok(())
}

pub(crate) fn check_service_status() -> Result<()> {
    // 一次查询同时拿到状态与启动类型：不再是「先查状态、再重开 SCM 查启动类型」
    let snapshot = crate::win32::scm::query(SERVICE_NAME)?;
    if !snapshot.is_installed() {
        println!("服务状态: 未安装");
        return Ok(());
    }

    println!("服务名称: {}", SERVICE_NAME);
    println!("显示名称: {}", SERVICE_DISPLAY_NAME);
    println!("服务状态: {}", snapshot.state.label());
    println!("启动类型: {}", snapshot.start_type.cli_label());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows_sys::Win32::System::Services::{QueryServiceConfigW, QUERY_SERVICE_CONFIGW};

    #[test]
    fn test_install_options_new_uses_default_log_dir() {
        let options = InstallOptions::new("conf/tasks.toml");
        assert_eq!(options.config, "conf/tasks.toml");
        assert_eq!(options.log_dir, InstallOptions::DEFAULT_LOG_DIR);
        assert_eq!(InstallOptions::DEFAULT_CONFIG, "tasks.toml");
    }

    #[test]
    fn test_build_bin_path_no_spaces_no_config() {
        // 无空格 exe + 默认配置：仅附加 --run-as-service，整体不加引号
        let exe = PathBuf::from(r"C:\pf\rust-task\rust-task.exe");
        let dir = PathBuf::from(r"C:\pf\rust-task");
        let bin_path = build_service_bin_path(&exe, &dir, None).unwrap();
        assert_eq!(bin_path, r"C:\pf\rust-task\rust-task.exe --run-as-service");
    }

    #[test]
    fn test_build_bin_path_exe_with_spaces_is_quoted() {
        // exe 路径含空格时必须整体加引号，否则 SCM 按空格拆分可执行文件路径
        let exe = PathBuf::from(r"C:\Program Files\rust task\rust-task.exe");
        let dir = PathBuf::from(r"C:\Program Files\rust task");
        let bin_path = build_service_bin_path(&exe, &dir, None).unwrap();
        assert_eq!(
            bin_path,
            r#""C:\Program Files\rust task\rust-task.exe" --run-as-service"#
        );
    }

    #[test]
    fn test_build_bin_path_relative_config_resolved_against_exe_dir() {
        // 相对配置路径必须按 exe 所在目录解析为绝对路径（SCM 工作目录是 System32）
        let exe = PathBuf::from(r"C:\pf\rust-task\rust-task.exe");
        let dir = PathBuf::from(r"C:\pf\rust-task");
        let bin_path = build_service_bin_path(&exe, &dir, Some(r"conf\tasks.toml")).unwrap();
        assert_eq!(
            bin_path,
            r"C:\pf\rust-task\rust-task.exe --run-as-service --config C:\pf\rust-task\conf\tasks.toml"
        );
    }

    #[test]
    fn test_build_bin_path_absolute_config_without_spaces_not_quoted() {
        let exe = PathBuf::from(r"C:\pf\rt.exe");
        let dir = PathBuf::from(r"C:\pf");
        let bin_path = build_service_bin_path(&exe, &dir, Some(r"C:\conf\tasks.toml")).unwrap();
        assert_eq!(
            bin_path,
            r"C:\pf\rt.exe --run-as-service --config C:\conf\tasks.toml"
        );
    }

    #[test]
    fn test_build_bin_path_config_with_spaces_is_quoted() {
        // 配置参数含空格时仅该参数加引号，--config 开关本身不加
        let exe = PathBuf::from(r"C:\pf\rust-task\rust-task.exe");
        let dir = PathBuf::from(r"C:\pf\rust-task");
        let bin_path = build_service_bin_path(&exe, &dir, Some(r"C:\some dir\tasks.toml")).unwrap();
        assert_eq!(
            bin_path,
            r#"C:\pf\rust-task\rust-task.exe --run-as-service --config "C:\some dir\tasks.toml""#
        );
    }

    /// 读取 QUERY_SERVICE_CONFIGW 返回结构中的宽字符串字段（调用方保证指针有效）
    ///
    /// # Safety
    /// `ptr` 必须指向以 NUL 结尾的 UTF-16 字符串，或为空指针。
    unsafe fn wide_config_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }

    /// 查询测试服务的当前 binPath、显示名称与启动类型
    /// （断言 ChangeServiceConfig 只改了该改的字段，其余配置被保留）
    unsafe fn query_test_service_config(service: SC_HANDLE) -> (String, String, u32) {
        let mut bytes_needed: u32 = 0;
        let rc = QueryServiceConfigW(service, std::ptr::null_mut(), 0, &mut bytes_needed);
        // 缓冲区探测调用按 Win32 约定返回 0，last_error 为 ERROR_INSUFFICIENT_BUFFER(122)
        assert_eq!(rc, 0, "探测调用应返回 0");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(ERROR_INSUFFICIENT_BUFFER as i32),
            "探测调用应给出 ERROR_INSUFFICIENT_BUFFER"
        );
        assert!(bytes_needed > 0);

        let mut config_buf: Vec<u8> = vec![0; bytes_needed as usize];
        let rc = QueryServiceConfigW(
            service,
            config_buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW,
            config_buf.len() as u32,
            &mut bytes_needed,
        );
        assert_ne!(rc, 0, "二次 QueryServiceConfigW 失败");

        let config = &*(config_buf.as_ptr() as *const QUERY_SERVICE_CONFIGW);
        (
            wide_config_string(config.lpBinaryPathName),
            wide_config_string(config.lpDisplayName),
            config.dwStartType,
        )
    }

    /// 查询服务描述（`QueryServiceConfig2W` + `SERVICE_CONFIG_DESCRIPTION`）
    unsafe fn query_test_service_description(service: SC_HANDLE) -> String {
        use windows_sys::Win32::System::Services::{
            QueryServiceConfig2W, SERVICE_CONFIG_DESCRIPTION, SERVICE_DESCRIPTIONW,
        };

        let mut bytes_needed: u32 = 0;
        let rc = QueryServiceConfig2W(
            service,
            SERVICE_CONFIG_DESCRIPTION,
            std::ptr::null_mut(),
            0,
            &mut bytes_needed,
        );
        assert_eq!(rc, 0, "描述探测调用应返回 0");
        assert!(bytes_needed > 0, "描述探测应给出缓冲区长度");

        let mut buf: Vec<u8> = vec![0; bytes_needed as usize];
        let rc = QueryServiceConfig2W(
            service,
            SERVICE_CONFIG_DESCRIPTION,
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut bytes_needed,
        );
        assert_ne!(rc, 0, "二次 QueryServiceConfig2W 失败");

        let desc = &*(buf.as_ptr() as *const SERVICE_DESCRIPTIONW);
        wide_config_string(desc.lpDescription)
    }

    /// SCM 端到端：验证服务已存在时走"原地更新"而非删除重建，且附加配置真实写入。
    ///
    /// 默认 `#[ignore]`：需要管理员权限且会真实创建/删除一个**独立命名**的临时服务
    /// （`rust-task-test-<pid>`，不触碰正式的 `rust-task` 服务，测试全程不启动它）。
    /// 手动执行：`cargo test ensure_service_configured_in_place_update -- --ignored --nocapture`
    #[test]
    #[ignore = "需要管理员权限并操作 SCM（创建/删除临时测试服务），默认跳过"]
    fn ensure_service_configured_in_place_update() {
        let sc_manager =
            open_scm(SC_MANAGER_CREATE_SERVICE).expect("OpenSCManagerW 失败（需管理员权限）");

        let service_name = format!("rust-task-test-{}", std::process::id());
        let display_name = format!("Rust Task SCM Test {}", std::process::id());
        // 两条互不相同、永不启动的占位命令行（测试服务全程保持 STOPPED）
        let bin_path_v1 = r"C:\Windows\System32\cmd.exe /c exit 1";
        let bin_path_v2 = r"C:\Windows\System32\cmd.exe /c exit 2";
        let description = "临时 SCM 测试服务（由 cargo test 自动清理）";

        let spec_v1 = ServiceSpec {
            service_name: &service_name,
            display_name: &display_name,
            description,
            bin_path: bin_path_v1,
            start_type: ServiceStartType::Auto,
        };

        // 首次：不存在 → 创建
        let created =
            ensure_service_configured(sc_manager.0, &spec_v1).expect("首次创建测试服务失败");
        assert!(created, "首次 ensure 应返回 created=true");

        let cleanup = |sc_manager: SC_HANDLE| {
            let svc = open_service(sc_manager, &service_name, SERVICE_ALL_ACCESS)
                .expect("清理：无法重新打开测试服务");
            let deleted = unsafe { DeleteService(svc.0) };
            assert_ne!(
                deleted, 0,
                "清理：DeleteService 失败，请手动 sc delete {}",
                service_name
            );
        };

        let service = open_service(sc_manager.0, &service_name, SERVICE_ALL_ACCESS)
            .expect("创建后应能立即打开服务");

        let (bp_after_create, name_after_create, start_after_create) =
            unsafe { query_test_service_config(service.0) };
        assert_eq!(bp_after_create, bin_path_v1);
        assert_eq!(name_after_create, display_name);
        assert_eq!(
            start_after_create,
            ServiceStartType::Auto.raw(),
            "创建时应按 --start-type 装成自动启动"
        );
        assert_eq!(
            unsafe { query_test_service_description(service.0) },
            description,
            "创建路径必须写入服务描述（services.msc 的「描述」列）"
        );

        // 再次：已存在 → 原地更新（不删除）；同一打开的句柄应在更新后依然有效，
        // 且读回新 binPath、启动类型，显示名称等其余配置保持不变
        let spec_v2 = ServiceSpec {
            bin_path: bin_path_v2,
            start_type: ServiceStartType::Manual,
            // 其余字段（服务名/显示名/描述）沿用首次的取值
            ..spec_v1
        };
        let created_again =
            ensure_service_configured(sc_manager.0, &spec_v2).expect("原地更新测试服务失败");
        assert!(
            !created_again,
            "第二次 ensure 应返回 created=false（原地更新）"
        );

        let (bp_after_update, name_after_update, start_after_update) =
            unsafe { query_test_service_config(service.0) };
        assert_eq!(bp_after_update, bin_path_v2, "binPath 应已原地更新为 v2");
        assert_eq!(
            start_after_update,
            ServiceStartType::Manual.raw(),
            "原地更新必须同时应用新的启动类型"
        );
        assert_eq!(
            name_after_update, display_name,
            "ChangeServiceConfig 只改 binPath 与启动类型，显示名称必须保留"
        );

        cleanup(sc_manager.0);
    }
}
