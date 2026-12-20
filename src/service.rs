//! 服务管理入口。
//!
//! 本文件只放 SCM 的原始 FFI 封装（打开 SCM/服务、状态结构初始化；句柄 RAII 在
//! [`crate::win32::handle`]）；六个管理命令在 [`admin`]，服务形态的 dispatcher 在
//! [`runtime`]。图形面板与 `server ...` 子命令都经由同一组函数，不各写一套 SCM 语义。

use windows_sys::Win32::System::Services::{
    OpenSCManagerW, OpenServiceW, SC_HANDLE, SERVICE_STATUS,
};

use crate::win32::handle::ScHandle;

/// 服务名与显示名：图形面板（`win32::scm`）查询 SCM 时必须用同一个名字，
/// 因此对 crate 内可见，而不是各写一份字符串。
pub(crate) const SERVICE_NAME: &str = "rust-task";
pub(crate) const SERVICE_DISPLAY_NAME: &str = "Rust Task Scheduler";

/// 服务描述（`services.msc` 的「描述」列）。
///
/// 一句话讲清「这是干什么的、配置在哪」：SCM 里看到一个陌生的 `rust-task` 时，
/// 管理员不必回头翻部署文档就能判断能不能停掉它。
pub(crate) const SERVICE_DESCRIPTION: &str =
    "Rust 定时任务调度服务：按 cron 表达式与开机延时执行 tasks.toml 中配置的操作，并将运行日志写入日志目录。";

mod admin;
mod runtime;

pub(crate) use admin::{
    check_service_status, install_service, restart_service, start_service, stop_service,
    uninstall_service, InstallOptions,
};
pub(crate) use runtime::run_as_service;

/// 构造一个全零的 SERVICE_STATUS（SCM 查询输出参数，调用前无需初始化字段）
fn empty_service_status() -> SERVICE_STATUS {
    SERVICE_STATUS {
        dwServiceType: 0,
        dwCurrentState: 0,
        dwControlsAccepted: 0,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    }
}

/// 打开 SCM。失败时返回最后一次 Win32 错误，报错文案由调用方决定
/// （install/uninstall 需要在 stderr 额外打印一行，start/stop 不需要）。
fn open_scm(access: u32) -> std::io::Result<ScHandle> {
    let handle = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), access) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    Ok(ScHandle(handle))
}

/// 打开指定服务。失败时返回最后一次 Win32 错误，报错文案由调用方决定。
fn open_service(
    sc_manager: SC_HANDLE,
    service_name: &str,
    access: u32,
) -> std::io::Result<ScHandle> {
    let service_name_w = crate::wchar::to_wide(service_name);
    let handle = unsafe { OpenServiceW(sc_manager, service_name_w.as_ptr(), access) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    Ok(ScHandle(handle))
}
