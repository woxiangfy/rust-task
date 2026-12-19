//! 面板上的操作：是否可执行、执行时调用谁。
//!
//! 这一层刻意不碰任何窗口/绘制代码，好处是「哪些按钮该亮、哪些该灰、灰了给什么
//! 理由」全部可以在单测里断言，不需要开窗口点一遍。
//!
//! 写操作一律转发给 `service.rs` 的既有函数，与 `rust-task server ...` 走同一条
//! 代码路径——面板不实现第二套 SCM 语义。

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::scm::{self, ScmError, ServiceSnapshot, ServiceState};

/// 服务启停后等待 SCM 进入稳定态的上限（轮询 200ms × 40 ≈ 8 秒）。
/// 只是为了刷新出来时别停在「停止中」，不是为了让按钮变慢。
const SETTLE_POLLS: u32 = 40;
const SETTLE_INTERVAL: Duration = Duration::from_millis(200);

/// 面板上的一个操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Install,
    Uninstall,
    Start,
    Stop,
    Restart,
    Refresh,
    Elevate,
    /// 右上角自绘的关闭按钮。系统标题栏已经去掉，必须留一个显式出口
    Close,
}

impl Action {
    /// 主按钮行的顺序（绘制与命中测试共用，避免两处各写一份）
    pub const ROW: [Action; 5] = [
        Self::Install,
        Self::Uninstall,
        Self::Start,
        Self::Stop,
        Self::Restart,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Install => "注册服务",
            Self::Uninstall => "卸载服务",
            Self::Start => "启动服务",
            Self::Stop => "停止服务",
            Self::Restart => "重启服务",
            Self::Refresh => "刷新",
            Self::Elevate => "以管理员重启",
            Self::Close => "关闭",
        }
    }

    /// 会改变服务状态的操作：执行后需要等 SCM 稳定再刷新，且需要管理员权限。
    pub fn mutates(self) -> bool {
        matches!(
            self,
            Self::Install | Self::Uninstall | Self::Start | Self::Stop | Self::Restart
        )
    }

    pub fn requires_elevation(self) -> bool {
        self.mutates()
    }

    /// 当前状态下最该做的那一步，绘制成实心按钮。
    pub fn is_primary(self, status: &Status) -> bool {
        let Some(snapshot) = status.snapshot() else {
            return false;
        };
        if !snapshot.is_installed() {
            return self == Self::Install;
        }
        if snapshot.state.is_pending() {
            return false;
        }
        if snapshot.is_running() {
            self == Self::Restart
        } else {
            self == Self::Start
        }
    }
}

/// 面板持有的最新状态。
///
/// 失败时保留 [`ScmError`] 而不是一句字符串：文案由 SCM 层给出（权限不足 /
/// 其他原始错误），面板只负责显示，不再自己判断错误类型。
#[derive(Debug, Clone)]
pub enum Status {
    /// 面板还没读过服务状态（启动初值，`refresh` 会立刻覆盖）
    Unread,
    Ready(ServiceSnapshot),
    Failed(ScmError),
}

impl Status {
    pub fn snapshot(&self) -> Option<&ServiceSnapshot> {
        match self {
            Self::Ready(snapshot) => Some(snapshot),
            Self::Unread | Self::Failed(_) => None,
        }
    }

    /// 状态区的主文案
    pub fn label(&self) -> String {
        match self {
            Self::Unread => "尚未读取".to_string(),
            Self::Ready(snapshot) => snapshot.state.label().to_string(),
            Self::Failed(error) => format!("无法读取（{}）", error.summary()),
        }
    }
}

/// 按键/点击是否真的可以执行。返回 `Err` 时既是按钮置灰的依据，也是底部的提示文案。
pub fn validate(status: &Status, has_config: bool, action: Action) -> Result<(), String> {
    // 只读操作不看服务状态：状态读失败时也必须能刷新/提权重试/关窗口
    if matches!(action, Action::Refresh | Action::Elevate | Action::Close) {
        return Ok(());
    }

    let snapshot = status.snapshot().ok_or_else(|| match status {
        // 读不到状态时把 SCM 给的原因原样带出来，别压成一句笼统的「请以管理员身份」
        Status::Failed(error) => error.guidance(),
        _ => "尚未读取服务状态，请点「刷新」".to_string(),
    })?;

    // 卸载/启停/重启的共同前提：服务已注册且不处于过渡态。
    // 集中在这里判断，避免四个分支各抄一遍、日后改文案时漏掉某一路
    if matches!(
        action,
        Action::Uninstall | Action::Start | Action::Stop | Action::Restart
    ) {
        if !snapshot.is_installed() {
            return Err(if action == Action::Start {
                "服务尚未注册，请先点「注册服务」"
            } else {
                "服务尚未注册"
            }
            .to_string());
        }
        if snapshot.state.is_pending() {
            return Err("服务正在过渡中，稍后点「刷新」".to_string());
        }
    }

    match action {
        // 注册是「从无到有」的一次性动作。已经装了服务就不许再点——
        // 以前这里是原地改写 binPath，用户很容易把正在跑的服务改成别的路径。
        Action::Install => {
            if snapshot.is_installed() {
                return Err("服务已注册，不能重复注册；要换程序路径请先「卸载服务」".to_string());
            }
            if !has_config {
                return Err("未找到 tasks.toml，请先把它放到程序目录".to_string());
            }
            Ok(())
        }
        Action::Uninstall => Ok(()),
        // 重启 = 先停再启。服务本来就停着的时候没有「重启」可言，点它只会得到
        // 一条 SCM 的「服务未启动」错误；这时候该走的是「启动服务」
        Action::Restart => {
            if !snapshot.is_running() {
                return Err("服务当前未运行，点「启动服务」即可".to_string());
            }
            Ok(())
        }
        Action::Start => {
            if snapshot.is_running() {
                return Err("服务已在运行".to_string());
            }
            Ok(())
        }
        Action::Stop => {
            if !snapshot.is_running() {
                return Err("服务当前未运行".to_string());
            }
            Ok(())
        }
        // 已在函数开头提前返回，这里只为让 match 穷尽
        Action::Refresh | Action::Elevate | Action::Close => Ok(()),
    }
}

/// 执行一次状态变更。成功返回 `Ok(())`，失败返回可直接显示的中文原因。
///
/// 这个函数会被放到工作线程里跑（启停最多阻塞 8 秒），所以不允许碰任何 UI 状态。
pub fn perform(action: Action) -> Result<()> {
    let result = match action {
        Action::Install => install(),
        Action::Uninstall => crate::service::uninstall_service(),
        Action::Start => crate::service::start_service(),
        Action::Stop => crate::service::stop_service(),
        Action::Restart => crate::service::restart_service(),
        // 不改变服务状态的动作不会走到这里
        Action::Refresh | Action::Elevate | Action::Close => Ok(()),
    };

    // SCM 的 start/stop 是异步的：接口返回成功只代表请求被接受
    if action.mutates() && result.is_ok() {
        settle(action);
    }
    result
}

fn install() -> Result<()> {
    // 点击前一瞬的状态可能是旧的（比如别的窗口刚装好服务），执行前再问一次 SCM：
    // 已经注册就停下，绝不在用户不知情时覆盖 binPath。
    // 查询失败同样要中止并上报：查不出来不等于「服务不存在」，
    // 静默跳过就可能在没权限/SCM 异常时把别人的 binPath 改掉。
    let snapshot = scm::query()?;
    if snapshot.is_installed() {
        anyhow::bail!("服务已注册，不能重复注册；要换程序路径请先卸载服务");
    }
    let config = config_path().ok_or_else(|| anyhow::anyhow!("未找到 tasks.toml，无法注册服务"))?;
    let args = crate::cli::Args {
        config: config.to_string_lossy().to_string(),
        ..crate::cli::Args::default_for_service()
    };
    // 面板上只有一个「注册服务」按钮，没有启动类型的选项：按历史行为装成「自动」。
    // 需要「延迟启动 / 手动 / 禁用」时走 CLI：`server install --start-type <TYPE>`。
    crate::service::install_service(
        &args,
        crate::win32::service_config::ServiceStartType::DEFAULT,
    )
}

/// 这次操作想要 SCM 最终停在哪。只读操作不改变状态，直接视为已到位。
///
/// 抽成独立函数是为了能单测：真正的等待循环依赖 SCM，没法在测试里跑。
/// 面板在操作完成后也用它复核一次——「已下发」不等于「已生效」。
pub fn settled(action: Action, snapshot: &ServiceSnapshot) -> bool {
    match action {
        Action::Install => snapshot.is_installed(),
        Action::Uninstall => !snapshot.is_installed(),
        Action::Start | Action::Restart => snapshot.is_running(),
        Action::Stop => matches!(snapshot.state, ServiceState::Stopped),
        Action::Refresh | Action::Elevate | Action::Close => true,
    }
}

/// 等 SCM 真的走到「这次操作想要的状态」，最多约 8 秒。
///
/// 以前这里只等「不再是过渡态」，但那是错的：`ControlService(STOP)` 返回成功时
/// SCM 往往还在报 Running（状态切换有几毫秒延迟），此刻刷新读到的仍是旧状态，
/// 面板看上去就像「点了停止服务但界面没反应」，用户只能自己按 F5。
/// 现在必须等到目标状态本身（停止 → Stopped，启动 → Running）。
fn settle(action: Action) {
    for _ in 0..SETTLE_POLLS {
        match scm::query() {
            Ok(snapshot) if settled(action, &snapshot) => return,
            _ => std::thread::sleep(SETTLE_INTERVAL),
        }
    }
}

/// 配置文件位置：优先 `<exe_dir>\tasks.toml`，其次 `<exe_dir>\config\tasks.toml`
/// （发布包两种布局都出现过，按顺序探测比硬编码一个更省用户一次改名）。
pub fn config_path() -> Option<PathBuf> {
    probe_config(&exe_dir()?)
}

/// 程序所在目录。面板里「配置探测」与「日志目录展示」都要用，
/// 而 `current_exe()` 是一次系统调用，不能在每次重绘时重新问一遍。
pub fn exe_dir() -> Option<PathBuf> {
    crate::cli::exe_dir()
}

fn probe_config(exe_dir: &Path) -> Option<PathBuf> {
    [
        exe_dir.join("tasks.toml"),
        exe_dir.join("config").join("tasks.toml"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::scm::{ServiceState, StartType};

    fn snapshot(state: ServiceState) -> ServiceSnapshot {
        ServiceSnapshot {
            installed: state != ServiceState::NotInstalled,
            state,
            start_type: StartType::Auto,
            pid: None,
            bin_path: String::new(),
            display_name: String::new(),
        }
    }

    fn ready(state: ServiceState) -> Status {
        Status::Ready(snapshot(state))
    }

    #[test]
    fn test_install_needs_config() {
        let status = ready(ServiceState::NotInstalled);
        assert!(validate(&status, true, Action::Install).is_ok());
        let reason = validate(&status, false, Action::Install).unwrap_err();
        assert!(reason.contains("tasks.toml"), "提示要指明缺什么：{reason}");
    }

    #[test]
    fn test_not_installed_only_allows_install() {
        let status = ready(ServiceState::NotInstalled);
        assert!(validate(&status, true, Action::Install).is_ok());
        for action in [
            Action::Start,
            Action::Stop,
            Action::Restart,
            Action::Uninstall,
        ] {
            assert!(
                validate(&status, true, action).is_err(),
                "{action:?} 在未注册时不该可用"
            );
        }
    }

    #[test]
    fn test_installed_service_cannot_be_registered_again() {
        // 已注册就不许再点「注册服务」——包括运行中、停止中和过渡态
        for state in [
            ServiceState::Stopped,
            ServiceState::Running,
            ServiceState::StartPending,
        ] {
            let reason = validate(&ready(state), true, Action::Install).unwrap_err();
            assert!(
                reason.contains("已注册"),
                "{state:?} 应拒绝重复注册：{reason}"
            );
        }
    }

    fn denied() -> Status {
        Status::Failed(ScmError::AccessDenied {
            service: crate::service::SERVICE_NAME.to_string(),
            code: 5,
        })
    }

    #[test]
    fn test_close_is_always_available() {
        // 没有系统标题栏后，关闭按钮是唯一出口：状态读失败、忙碌时也必须能用
        assert!(validate(&denied(), false, Action::Close).is_ok());
        assert!(validate(&ready(ServiceState::NotInstalled), false, Action::Close).is_ok());
        assert!(!Action::Close.requires_elevation());
        assert!(!Action::Close.mutates());
    }

    #[test]
    fn test_running_allows_stop_restart_but_not_start() {
        let status = ready(ServiceState::Running);
        assert!(validate(&status, true, Action::Stop).is_ok());
        assert!(validate(&status, true, Action::Restart).is_ok());
        assert!(validate(&status, true, Action::Uninstall).is_ok());
        assert_eq!(
            validate(&status, true, Action::Start).unwrap_err(),
            "服务已在运行"
        );
    }

    #[test]
    fn test_stopped_allows_start_but_not_stop_or_restart() {
        let status = ready(ServiceState::Stopped);
        assert!(validate(&status, true, Action::Start).is_ok());
        assert_eq!(
            validate(&status, true, Action::Stop).unwrap_err(),
            "服务当前未运行"
        );
        // 没有运行中的进程可以「重启」：提示要指向真正该点的那个按钮
        let reason = validate(&status, true, Action::Restart).unwrap_err();
        assert!(reason.contains("启动服务"), "提示要指路：{reason}");
    }

    #[test]
    fn test_settle_waits_for_the_state_the_action_asked_for() {
        // 停止后的目标态是 Stopped：这时 SCM 还在报 Running 就不能算「好了」，
        // 否则面板会拿旧状态重绘，看起来像没刷新
        assert!(!settled(Action::Stop, &snapshot(ServiceState::Running)));
        assert!(!settled(Action::Stop, &snapshot(ServiceState::StopPending)));
        assert!(settled(Action::Stop, &snapshot(ServiceState::Stopped)));

        // 启动/重启要等到 Running，停在 Stopped 不算
        assert!(!settled(Action::Start, &snapshot(ServiceState::Stopped)));
        assert!(settled(Action::Start, &snapshot(ServiceState::Running)));
        assert!(!settled(
            Action::Restart,
            &snapshot(ServiceState::StopPending)
        ));
        assert!(settled(Action::Restart, &snapshot(ServiceState::Running)));

        // 注册/卸载看的是「服务在不在」
        assert!(settled(Action::Install, &snapshot(ServiceState::Stopped)));
        assert!(!settled(
            Action::Install,
            &snapshot(ServiceState::NotInstalled)
        ));
        assert!(settled(
            Action::Uninstall,
            &snapshot(ServiceState::NotInstalled)
        ));
        assert!(!settled(
            Action::Uninstall,
            &snapshot(ServiceState::Stopped)
        ));

        // 只读操作不等任何状态
        assert!(settled(Action::Refresh, &snapshot(ServiceState::Running)));
    }

    #[test]
    fn test_pending_blocks_state_changes() {
        let status = ready(ServiceState::StartPending);
        for action in [
            Action::Start,
            Action::Stop,
            Action::Restart,
            Action::Uninstall,
        ] {
            let reason = validate(&status, true, action).unwrap_err();
            assert!(reason.contains("过渡中"), "{action:?}: {reason}");
        }
    }

    #[test]
    fn test_failed_status_blocks_mutations_but_not_refresh() {
        let status = denied();
        let reason = validate(&status, true, Action::Start).unwrap_err();
        assert!(reason.contains("权限不足"), "要指明是权限问题：{reason}");
        assert!(reason.contains("管理员"), "要指路去提权：{reason}");
        assert!(validate(&status, true, Action::Refresh).is_ok());
    }

    #[test]
    fn test_other_query_errors_keep_the_scm_message() {
        // 不是权限问题就不要说成权限问题，也不许压成一句笼统的失败
        let status = Status::Failed(ScmError::QueryStatus(87));
        let reason = validate(&status, true, Action::Start).unwrap_err();
        assert!(!reason.contains("权限不足"), "不能误报成权限不足：{reason}");
        assert!(
            reason.contains("查询服务状态失败"),
            "要保留原始原因：{reason}"
        );
        assert!(reason.contains("错误码 87"), "要保留原始错误码：{reason}");
    }

    #[test]
    fn test_primary_button_follows_state() {
        assert!(Action::Install.is_primary(&ready(ServiceState::NotInstalled)));
        assert!(Action::Start.is_primary(&ready(ServiceState::Stopped)));
        assert!(Action::Restart.is_primary(&ready(ServiceState::Running)));
        // 过渡态没有「主按钮」，避免引导用户重复下发指令
        assert!(!Action::Stop.is_primary(&ready(ServiceState::StopPending)));
    }

    #[test]
    fn test_only_mutations_need_elevation() {
        assert!(Action::Install.requires_elevation());
        assert!(Action::Stop.requires_elevation());
        assert!(!Action::Refresh.requires_elevation());
        assert!(!Action::Elevate.requires_elevation());
    }

    #[test]
    fn test_config_probe_prefers_exe_dir() {
        let dir = std::env::temp_dir().join("rust-task-config-probe");
        let nested = dir.join("config");
        std::fs::create_dir_all(&nested).unwrap();
        let top = dir.join("tasks.toml");
        let inner = nested.join("tasks.toml");
        std::fs::write(&top, "").unwrap();
        assert_eq!(probe_config(&dir).as_deref(), Some(top.as_path()));

        std::fs::remove_file(&top).unwrap();
        std::fs::write(&inner, "").unwrap();
        assert_eq!(probe_config(&dir).as_deref(), Some(inner.as_path()));

        std::fs::remove_dir_all(&dir).unwrap();
        assert!(probe_config(&dir).is_none());
    }
}
