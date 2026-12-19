//! 服务控制管理器（SCM）的**只读**查询：一次打开 SCM、一次打开服务，返回服务快照。
//!
//! 收敛前有两套查询：`service.rs` 的 `query_service_state`（当时经 `winapi`，把「拒绝访问」
//! 与「服务不存在」一起当成未安装）与 `ui::scm::query`（`windows-sys`，能区分但只服务
//! 于面板）。本模块是唯一入口（FFI 现已统一到 `windows-sys`）：
//!
//! - [`query`] 返回 [`ServiceSnapshot`]（是否安装、状态、PID、启动类型、binPath、显示名）；
//! - 服务不存在 → `Ok(installed = false)`（这不是错误，是「未安装」这个正常状态）；
//! - 拒绝访问 → `Err(ScmError::AccessDenied)`，**绝不**降级成「未安装」。
//!
//! 本模块不依赖 `service` / `ui`：服务名由调用方传入，写操作仍在
//! `service/admin.rs`。

use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_ACCESS_DENIED, ERROR_SERVICE_DOES_NOT_EXIST,
};
use windows_sys::Win32::System::Services::{
    OpenSCManagerW, OpenServiceW, QueryServiceConfigW, QueryServiceStatusEx, QUERY_SERVICE_CONFIGW,
    SC_HANDLE, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_AUTO_START, SERVICE_BOOT_START,
    SERVICE_CONTINUE_PENDING, SERVICE_DEMAND_START, SERVICE_DISABLED, SERVICE_PAUSED,
    SERVICE_PAUSE_PENDING, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    SERVICE_START_PENDING, SERVICE_STATUS_PROCESS, SERVICE_STOPPED, SERVICE_STOP_PENDING,
    SERVICE_SYSTEM_START,
};

use super::handle::ScHandle;

/// 服务当前状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServiceState {
    /// SCM 中没有这个服务（未注册）；只出现在 `installed = false` 的快照里
    NotInstalled,
    Stopped,
    StartPending,
    StopPending,
    Running,
    ContinuePending,
    PausePending,
    Paused,
    /// SCM 返回了常量表之外的取值（新系统新增状态时不至于显示错乱）
    Unknown(u32),
}

impl ServiceState {
    pub(crate) fn from_raw(state: u32) -> Self {
        match state {
            SERVICE_STOPPED => Self::Stopped,
            SERVICE_START_PENDING => Self::StartPending,
            SERVICE_STOP_PENDING => Self::StopPending,
            SERVICE_RUNNING => Self::Running,
            SERVICE_CONTINUE_PENDING => Self::ContinuePending,
            SERVICE_PAUSE_PENDING => Self::PausePending,
            SERVICE_PAUSED => Self::Paused,
            other => Self::Unknown(other),
        }
    }

    /// 主文案（中文 + Windows 英文原名，便于对照 `services.msc`）。
    /// CLI 的 `server status` 与面板共用这一份，避免两处措辞漂移。
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::NotInstalled => "未注册 (NotInstalled)",
            Self::Stopped => "已停止 (Stopped)",
            Self::StartPending => "启动中 (StartPending)",
            Self::StopPending => "停止中 (StopPending)",
            Self::Running => "运行中 (Running)",
            Self::ContinuePending => "继续中 (ContinuePending)",
            Self::PausePending => "暂停中 (PausePending)",
            Self::Paused => "已暂停 (Paused)",
            Self::Unknown(_) => "未知 (Unknown)",
        }
    }

    /// 过渡态：SCM 还在处理上一个请求，此时任何新指令都会被拒绝
    pub(crate) fn is_pending(self) -> bool {
        matches!(
            self,
            Self::StartPending | Self::StopPending | Self::ContinuePending | Self::PausePending
        )
    }
}

/// 服务启动类型（`QUERY_SERVICE_CONFIGW.dwStartType`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartType {
    Boot,
    System,
    Auto,
    Manual,
    Disabled,
    /// 配置查询失败或 SCM 返回了未知取值
    Unknown(u32),
}

impl StartType {
    fn from_raw(value: u32) -> Self {
        match value {
            SERVICE_BOOT_START => Self::Boot,
            SERVICE_SYSTEM_START => Self::System,
            SERVICE_AUTO_START => Self::Auto,
            SERVICE_DEMAND_START => Self::Manual,
            SERVICE_DISABLED => Self::Disabled,
            other => Self::Unknown(other),
        }
    }

    /// 面板使用的启动类型文案
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Boot => "引导启动 (Boot)",
            Self::System => "系统启动 (System)",
            Self::Auto => "自动 (Auto)",
            Self::Manual => "手动 (Manual)",
            Self::Disabled => "禁用 (Disabled)",
            Self::Unknown(_) => "未知 (Unknown)",
        }
    }

    /// CLI `server status` 使用的文案：未知时沿用历史的简短「未知」，
    /// 保持命令输出与收敛前逐字节一致
    pub(crate) fn cli_label(self) -> &'static str {
        match self {
            Self::Unknown(_) => "未知",
            other => other.label(),
        }
    }

    /// 只有自动启动才会「开机即跑」，面板用它渲染开机自启标记
    pub(crate) fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// 一次查询得到的服务快照。字段都是调用方要直接显示的，不做二次加工。
#[derive(Debug, Clone)]
pub(crate) struct ServiceSnapshot {
    /// 服务是否已注册。`false` 时其余字段均为空值/未知
    pub(crate) installed: bool,
    pub(crate) state: ServiceState,
    pub(crate) start_type: StartType,
    /// 仅运行态有有意义的进程号
    pub(crate) pid: Option<u32>,
    pub(crate) bin_path: String,
    pub(crate) display_name: String,
}

impl ServiceSnapshot {
    fn not_installed() -> Self {
        Self {
            installed: false,
            state: ServiceState::NotInstalled,
            start_type: StartType::Unknown(u32::MAX),
            pid: None,
            bin_path: String::new(),
            display_name: String::new(),
        }
    }

    pub(crate) fn is_installed(&self) -> bool {
        self.installed
    }

    pub(crate) fn is_running(&self) -> bool {
        self.state == ServiceState::Running
    }

    /// 由 SCM 的状态结构 + 可选配置组装快照。抽成纯函数便于单测字段解析：
    /// PID 只在运行态有意义（停止态 SCM 返回 0），配置缺失时降级为空值。
    fn from_status(status: &SERVICE_STATUS_PROCESS, config: Option<ServiceConfig>) -> Self {
        let state = ServiceState::from_raw(status.dwCurrentState);
        let mut snapshot = Self {
            installed: true,
            state,
            start_type: StartType::Unknown(u32::MAX),
            pid: (state == ServiceState::Running).then_some(status.dwProcessId),
            bin_path: String::new(),
            display_name: String::new(),
        };
        if let Some(config) = config {
            snapshot.start_type = config.start_type;
            snapshot.bin_path = config.bin_path;
            snapshot.display_name = config.display_name;
        }
        snapshot
    }
}

/// 查询失败原因。刻意把「拒绝访问」独立成变体：调用方据此给出「请以管理员身份
/// 运行」而非「服务未安装」的提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScmError {
    /// 打开服务控制管理器失败（通常是权限不足或 RPC 不可用）
    OpenManager(u32),
    /// 打开目标服务被拒绝：服务可能已注册，但当前用户无权查询
    AccessDenied { service: String, code: u32 },
    /// 打开目标服务失败（既不是「不存在」也不是「拒绝访问」）
    OpenService(u32),
    /// 已拿到服务句柄，但查询运行状态失败
    QueryStatus(u32),
}

impl ScmError {
    /// 状态卡上的短文案：只有「权限不足」单独归类（P1 已区分），
    /// 其余错误保留 SCM 的原始信息，不压成一句笼统的失败。
    pub(crate) fn summary(&self) -> String {
        match self {
            Self::AccessDenied { .. } => "权限不足".to_string(),
            other => other.to_string(),
        }
    }

    /// 提示行文案：在原始原因后面给出下一步该做什么。
    pub(crate) fn guidance(&self) -> String {
        match self {
            Self::AccessDenied { .. } => {
                format!("权限不足：{self}；请以管理员身份重启面板后重试")
            }
            other => format!("{other}；点「刷新」重试"),
        }
    }
}

impl std::fmt::Display for ScmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let os_error = |code: u32| std::io::Error::from_raw_os_error(code as i32);
        match self {
            Self::OpenManager(code) => {
                write!(
                    f,
                    "打开服务控制管理器失败：{} (错误码 {})",
                    os_error(*code),
                    code
                )
            }
            Self::AccessDenied { service, code } => write!(
                f,
                "无权读取服务 {} 的状态（拒绝访问，错误码 {}）；请以管理员身份运行",
                service, code
            ),
            Self::OpenService(code) => {
                write!(f, "打开服务失败：{} (错误码 {})", os_error(*code), code)
            }
            Self::QueryStatus(code) => {
                write!(f, "查询服务状态失败：{} (错误码 {})", os_error(*code), code)
            }
        }
    }
}

impl std::error::Error for ScmError {}

/// 首次 `OpenServiceW` 失败后的处置方式。抽成纯函数，拒绝访问与「不存在」的区分
/// 才能在不依赖真实 SCM 权限的情况下被测到。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenFailure {
    /// 服务确实不存在
    NotFound,
    /// 当前用户无权打开服务
    AccessDenied,
    /// 其他错误（可能只是 QUERY_CONFIG 被拒，可降级为只查状态）
    Other,
}

fn classify_open_service_error(code: u32) -> OpenFailure {
    match code {
        ERROR_SERVICE_DOES_NOT_EXIST => OpenFailure::NotFound,
        ERROR_ACCESS_DENIED => OpenFailure::AccessDenied,
        _ => OpenFailure::Other,
    }
}

fn open_scm() -> std::result::Result<ScHandle, ScmError> {
    let handle = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    if handle.is_null() {
        return Err(ScmError::OpenManager(unsafe { GetLastError() }));
    }
    Ok(ScHandle(handle))
}

/// 只读读取 `service_name` 的服务快照。
///
/// 全流程只打开一次 SCM：状态、启动类型与 binPath 都来自同一个服务句柄，
/// 不再出现「查询状态一次、查询启动类型又重开一次」的重复。
pub(crate) fn query(service_name: &str) -> std::result::Result<ServiceSnapshot, ScmError> {
    let scm = open_scm()?;
    let name = crate::wchar::to_wide(service_name);

    // QUERY_CONFIG 在极少数加固过的机器上会被拒；此时降级为「只知道状态」，
    // 面板仍可用，只是启动类型与 binPath 显示为空
    let mut service = unsafe {
        OpenServiceW(
            scm.0,
            name.as_ptr(),
            SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
        )
    };
    if service.is_null() {
        let code = unsafe { GetLastError() };
        match classify_open_service_error(code) {
            OpenFailure::NotFound => return Ok(ServiceSnapshot::not_installed()),
            OpenFailure::AccessDenied => {
                return Err(ScmError::AccessDenied {
                    service: service_name.to_string(),
                    code,
                })
            }
            OpenFailure::Other => {
                service = unsafe { OpenServiceW(scm.0, name.as_ptr(), SERVICE_QUERY_STATUS) };
                if service.is_null() {
                    let retry = unsafe { GetLastError() };
                    return match classify_open_service_error(retry) {
                        OpenFailure::NotFound => Ok(ServiceSnapshot::not_installed()),
                        OpenFailure::AccessDenied => Err(ScmError::AccessDenied {
                            service: service_name.to_string(),
                            code: retry,
                        }),
                        OpenFailure::Other => Err(ScmError::OpenService(retry)),
                    };
                }
            }
        }
    }
    let service = ScHandle(service);

    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0u32;
    let ok = unsafe {
        QueryServiceStatusEx(
            service.0,
            SC_STATUS_PROCESS_INFO,
            &mut status as *mut SERVICE_STATUS_PROCESS as *mut u8,
            std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(ScmError::QueryStatus(unsafe { GetLastError() }));
    }

    Ok(ServiceSnapshot::from_status(
        &status,
        query_config(service.0),
    ))
}

/// 从 `QUERY_SERVICE_CONFIGW` 里摘出的面板要显示的内容。
/// 结构体中的字符串指针指向查询缓冲区内部，必须先拷贝再释放缓冲区。
struct ServiceConfig {
    start_type: StartType,
    bin_path: String,
    display_name: String,
}

/// 读取服务配置（两段式：先问长度再取数据）。
/// 失败返回 None 由调用方降级，不把错误往上抛——状态本身已经拿到了。
fn query_config(service: SC_HANDLE) -> Option<ServiceConfig> {
    let mut needed = 0u32;
    unsafe { QueryServiceConfigW(service, std::ptr::null_mut(), 0, &mut needed) };
    if needed == 0 {
        return None;
    }

    let mut buffer = vec![0u8; needed as usize];
    let ok = unsafe {
        QueryServiceConfigW(
            service,
            buffer.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW,
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }

    let config = unsafe { &*(buffer.as_ptr() as *const QUERY_SERVICE_CONFIGW) };
    Some(ServiceConfig {
        start_type: StartType::from_raw(config.dwStartType),
        bin_path: unsafe { wide_ptr_to_string(config.lpBinaryPathName) },
        display_name: unsafe { wide_ptr_to_string(config.lpDisplayName) },
    })
}

/// 读取 UTF-16 字符串（调用方保证指针非空时指向 NUL 结尾的合法缓冲区）。
unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(state: u32, pid: u32) -> SERVICE_STATUS_PROCESS {
        SERVICE_STATUS_PROCESS {
            dwCurrentState: state,
            dwProcessId: pid,
            ..Default::default()
        }
    }

    fn config(start_type: u32) -> ServiceConfig {
        ServiceConfig {
            start_type: StartType::from_raw(start_type),
            bin_path: r#""C:\pf\rust-task\rust-task.exe" --run-as-service"#.to_string(),
            display_name: "Rust Task Scheduler".to_string(),
        }
    }

    #[test]
    fn test_access_denied_is_distinct_from_not_found() {
        // 核心回归：过去任何 OpenService 失败都被当成「未安装」，
        // 普通用户看到「未注册」而实际只是没权限。
        assert_eq!(
            classify_open_service_error(ERROR_SERVICE_DOES_NOT_EXIST),
            OpenFailure::NotFound
        );
        assert_eq!(
            classify_open_service_error(ERROR_ACCESS_DENIED),
            OpenFailure::AccessDenied
        );
        assert_eq!(classify_open_service_error(87), OpenFailure::Other);
    }

    #[test]
    fn test_access_denied_error_message_names_service_and_permission() {
        let error = ScmError::AccessDenied {
            service: "rust-task".to_string(),
            code: ERROR_ACCESS_DENIED,
        };
        let text = error.to_string();
        assert!(text.contains("rust-task"), "要指明是哪个服务：{text}");
        assert!(text.contains("无权"), "不能把权限问题说成未安装：{text}");
        assert!(!text.contains("未安装"), "拒绝访问不得表述成未安装：{text}");
    }

    #[test]
    fn test_state_from_raw_covers_all_documented_states() {
        assert_eq!(ServiceState::from_raw(0x1), ServiceState::Stopped);
        assert_eq!(ServiceState::from_raw(0x2), ServiceState::StartPending);
        assert_eq!(ServiceState::from_raw(0x3), ServiceState::StopPending);
        assert_eq!(ServiceState::from_raw(0x4), ServiceState::Running);
        assert_eq!(ServiceState::from_raw(0x5), ServiceState::ContinuePending);
        assert_eq!(ServiceState::from_raw(0x6), ServiceState::PausePending);
        assert_eq!(ServiceState::from_raw(0x7), ServiceState::Paused);
        assert_eq!(ServiceState::from_raw(0x99), ServiceState::Unknown(0x99));
    }

    #[test]
    fn test_state_labels_cover_documented_states() {
        // 状态码 → 文案只有这一份映射：CLI / 面板 / uninstall 调试日志共用。
        assert!(ServiceState::Stopped.label().contains("Stopped"));
        assert!(ServiceState::StartPending.label().contains("StartPending"));
        assert!(ServiceState::StopPending.label().contains("StopPending"));
        assert!(ServiceState::Running.label().contains("Running"));
        assert_eq!(ServiceState::from_raw(999).label(), "未知 (Unknown)");
    }

    #[test]
    fn test_pending_states_gate_new_commands() {
        // 过渡态的按键必须被拦下，否则 SCM 直接拒绝，面板只会表现为「没反应」
        assert!(ServiceState::StartPending.is_pending());
        assert!(ServiceState::StopPending.is_pending());
        assert!(ServiceState::ContinuePending.is_pending());
        assert!(ServiceState::PausePending.is_pending());
        assert!(!ServiceState::Running.is_pending());
        assert!(!ServiceState::Stopped.is_pending());
        assert!(!ServiceState::NotInstalled.is_pending());
    }

    #[test]
    fn test_start_type_labels_and_auto_flag() {
        assert_eq!(StartType::from_raw(2), StartType::Auto);
        assert!(StartType::from_raw(2).is_auto());
        assert!(!StartType::from_raw(3).is_auto());
        assert_eq!(StartType::from_raw(4), StartType::Disabled);
        assert_eq!(StartType::from_raw(42), StartType::Unknown(42));
        assert!(StartType::Auto.label().contains("Auto"));
        // 配置查询失败时的降级文案与 CLI 旧行为一致
        assert_eq!(StartType::Unknown(u32::MAX).label(), "未知 (Unknown)");
    }

    #[test]
    fn test_snapshot_only_reports_pid_while_running() {
        let running = ServiceSnapshot::from_status(&status(0x4, 1234), None);
        assert_eq!(running.state, ServiceState::Running);
        assert_eq!(running.pid, Some(1234));
        assert!(running.is_running());

        let stopped = ServiceSnapshot::from_status(&status(0x1, 0), None);
        assert_eq!(stopped.state, ServiceState::Stopped);
        assert_eq!(stopped.pid, None);
        assert!(!stopped.is_running());

        // 过渡态即使 SCM 残留了进程号也不对外暴露
        let pending = ServiceSnapshot::from_status(&status(0x2, 999), None);
        assert_eq!(pending.pid, None);
    }

    #[test]
    fn test_snapshot_parses_config_fields_and_degrades_without_config() {
        let with_config = ServiceSnapshot::from_status(&status(0x4, 1), Some(config(2)));
        assert!(with_config.is_installed());
        assert_eq!(with_config.start_type, StartType::Auto);
        assert!(with_config.start_type.is_auto());
        assert!(with_config.bin_path.contains("--run-as-service"));
        assert_eq!(with_config.display_name, "Rust Task Scheduler");

        // QUERY_CONFIG 被拒时仍能给出状态/PID，只是配置字段为空
        let without_config = ServiceSnapshot::from_status(&status(0x4, 1), None);
        assert_eq!(without_config.start_type, StartType::Unknown(u32::MAX));
        assert!(without_config.bin_path.is_empty());
        assert!(without_config.display_name.is_empty());
    }

    #[test]
    fn test_not_installed_snapshot_is_not_installed_and_not_running() {
        let snapshot = ServiceSnapshot::not_installed();
        assert!(!snapshot.is_installed());
        assert!(!snapshot.is_running());
        assert_eq!(snapshot.state, ServiceState::NotInstalled);
        assert!(snapshot.pid.is_none());
        assert!(snapshot.bin_path.is_empty());
    }

    #[test]
    fn test_query_missing_service_is_not_installed_not_error() {
        // 真实 SCM：不存在的服务名必须返回「未安装」快照，而不是退化成错误
        let name = format!("rust-task-scm-probe-{}", std::process::id());
        let snapshot = query(&name).expect("查询不存在的服务不应报错");
        assert!(!snapshot.is_installed());
        assert_eq!(snapshot.state, ServiceState::NotInstalled);
    }
}
