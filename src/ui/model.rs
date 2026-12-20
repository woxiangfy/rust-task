//! 面板的可变状态：状态快照、当前提示、悬停/按下、是否正在执行。
//!
//! 窗口过程是 `extern "system"` 函数，拿不到 `&mut self`，所以状态放在一个全局
//! `Mutex` 里，[`crate::ui::window`] 与 [`crate::ui::paint`] 都通过 [`with`] 访问。
//! 单线程 UI 下不会有争用，锁只是为了让借用检查器满意。

use std::path::PathBuf;
use std::sync::Mutex;

use super::actions::{self, Action, Status};
use super::scm;
use super::style::{Layout, Rgb, Theme};

/// 底部提示行的内容。
#[derive(Debug, Clone)]
pub enum Message {
    Hint,
    Ok(String),
    Warn(String),
    Error(String),
}

impl Message {
    /// 提示行文案。`Hint` 会按当前状态给出「下一步该点什么」，
    /// 比一句静态的「请选择操作」有用得多。
    pub fn text(&self, app: &App) -> String {
        match self {
            Self::Hint => app.hint(),
            Self::Ok(text) | Self::Warn(text) | Self::Error(text) => text.clone(),
        }
    }

    pub fn color(&self, theme: &Theme) -> Rgb {
        match self {
            Self::Hint => theme.text_dim,
            Self::Ok(_) => theme.ok,
            Self::Warn(_) => theme.warn,
            Self::Error(_) => theme.error,
        }
    }
}

pub struct App {
    pub status: Status,
    pub config: Option<PathBuf>,
    pub elevated: bool,
    pub hover: Option<Action>,
    pub pressed: Option<Action>,
    /// 正在执行的操作名（`Some` 时整排按钮禁用，避免重复下发指令）
    pub busy: Option<&'static str>,
    pub message: Message,
    /// 是否已经请求过 `WM_MOUSELEAVE`（每次进入客户区只需请求一次）
    pub tracking: bool,
    /// 面板的 DPI 比例（100 = 96 DPI）。
    ///
    /// 只在这里存一份：以前每次 `WM_MOUSEMOVE` / `WM_PAINT` 都调一次
    /// `GetDC` + `GetDeviceCaps` + `ReleaseDC`，鼠标划过按钮时每秒几十次系统调用。
    /// 进程是 system-DPI-aware 的，窗口跨屏不会改变这个值，因此可以安全缓存。
    pub scale: i32,
    /// 详情景展示的日志目录，随 exe 位置在面板启动时确定
    pub logs_dir: String,
}

impl App {
    pub fn new() -> Self {
        let logs_dir = crate::path_resolver::exe_dir()
            .map(|dir| dir.join("logs").display().to_string())
            .unwrap_or_else(|| "—".to_string());
        Self {
            status: Status::Unread,
            config: None,
            elevated: false,
            hover: None,
            pressed: None,
            busy: None,
            message: Message::Hint,
            tracking: false,
            scale: 100,
            logs_dir,
        }
    }

    /// 当前 DPI 下的布局。纯计算（无系统调用），命中测试与绘制共用。
    pub fn layout(&self) -> Layout {
        Layout::new(self.scale)
    }

    /// 重新读取服务状态与配置文件位置。
    pub fn refresh(&mut self) {
        self.config = actions::config_path();
        self.apply_result(scm::query());
    }

    /// 把一次 SCM 查询结果落进面板状态。
    ///
    /// 抽成独立函数是为了能单测「失败 → 下一次成功刷新恢复」，不必依赖真实 SCM。
    fn apply_result(&mut self, result: Result<scm::ServiceSnapshot, scm::ScmError>) {
        match result {
            Ok(snapshot) => {
                self.status = Status::Ready(snapshot);
                // 上一次读取失败时写的错误提示不能留到成功之后，否则底部会一直停在错误态
                if matches!(self.message, Message::Error(_)) {
                    self.message = Message::Hint;
                }
            }
            Err(error) => {
                self.message = Message::Error(error.guidance());
                self.status = Status::Failed(error);
            }
        }
    }

    /// 这个操作现在能不能执行。`Err` 既是按钮置灰的依据，也是点击后的提示文案。
    pub fn readiness(&self, action: Action) -> Result<(), String> {
        // 关窗口不受「正在执行」限制：服务操作在工作线程里跑，关掉面板不会中断它，
        // 把它一起锁住只会让用户觉得窗口卡死了
        if action == Action::Close {
            return Ok(());
        }
        if let Some(busy) = self.busy {
            return Err(format!("正在执行「{busy}」，请稍候"));
        }
        actions::validate(&self.status, self.config.is_some(), action)?;
        if action.requires_elevation() && !self.elevated {
            return Err("需要管理员权限：点右下角「以管理员身份重启」".to_string());
        }
        Ok(())
    }

    pub fn is_enabled(&self, action: Action) -> bool {
        self.readiness(action).is_ok()
    }

    /// 根据当前状态推荐下一步操作。
    pub fn hint(&self) -> String {
        if let Some(busy) = self.busy {
            return format!("正在执行「{busy}」，请稍候…");
        }
        if let Status::Failed(error) = &self.status {
            return error.guidance();
        }
        let Some(snapshot) = self.status.snapshot() else {
            return "点「刷新」读取服务状态".to_string();
        };
        if !self.elevated {
            return "当前为普通用户：点右下角「以管理员重启」后才能注册或启停服务".to_string();
        }
        if !snapshot.is_installed() {
            return if self.config.is_some() {
                "点「注册服务」把它安装成开机自启的 Windows 服务".to_string()
            } else {
                "缺少 tasks.toml：先把它放到程序目录，再点「注册服务」".to_string()
            };
        }
        if snapshot.state.is_pending() {
            return "服务正在切换状态，稍后点「刷新」".to_string();
        }
        if snapshot.is_running() {
            return "服务正在运行；改完 tasks.toml 后点「重启服务」生效".to_string();
        }
        "点「启动服务」开始按 tasks.toml 执行任务".to_string()
    }

    /// 点击了一个按钮：要么执行，要么把「为什么不行」写到提示行。
    ///
    /// 返回 `Some(action)` 表示调用方需要真的去执行它（可能耗时，走工作线程）。
    pub fn activate(&mut self, action: Action) -> Option<Action> {
        match self.readiness(action) {
            Ok(()) => Some(action),
            Err(reason) => {
                self.message = Message::Warn(reason);
                None
            }
        }
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

/// `App::new` 不是 `const fn`（里面带 `String`），所以用 `Option` 延迟初始化。
static APP: Mutex<Option<App>> = Mutex::new(None);

/// 在持有全局状态的情况下执行一段代码。中毒的锁直接恢复使用——
/// 面板挂掉比 panic 更糟，而且 UI 线程本身不会 panic。
pub fn with<R>(f: impl FnOnce(&mut App) -> R) -> R {
    let mut guard = APP.lock().unwrap_or_else(|poison| poison.into_inner());
    f(guard.get_or_insert_with(App::new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::scm::{ScmError, ServiceSnapshot, ServiceState, StartType};

    fn snapshot_for(state: ServiceState) -> ServiceSnapshot {
        ServiceSnapshot {
            installed: state != ServiceState::NotInstalled,
            state,
            start_type: StartType::Auto,
            pid: None,
            bin_path: String::new(),
            display_name: String::new(),
        }
    }

    fn app_with(state: ServiceState, elevated: bool) -> App {
        let mut app = App::new();
        app.status = Status::Ready(snapshot_for(state));
        app.config = Some(PathBuf::from("tasks.toml"));
        app.elevated = elevated;
        app
    }

    #[test]
    fn test_unelevated_mutations_are_disabled_with_reason() {
        let app = app_with(ServiceState::Stopped, false);
        assert!(!app.is_enabled(Action::Start));
        let reason = app.readiness(Action::Start).unwrap_err();
        assert!(
            reason.contains("管理员"),
            "提示要告诉用户缺什么权限：{reason}"
        );
        // 只读操作不受权限影响
        assert!(app.is_enabled(Action::Refresh));
    }

    #[test]
    fn test_elevated_running_service_enables_stop() {
        let app = app_with(ServiceState::Running, true);
        assert!(app.is_enabled(Action::Stop));
        assert!(app.is_enabled(Action::Restart));
        assert!(!app.is_enabled(Action::Start));
    }

    #[test]
    fn test_busy_blocks_everything_except_close() {
        let mut app = app_with(ServiceState::Running, true);
        app.busy = Some("重启服务");
        assert!(app.readiness(Action::Stop).is_err());
        assert!(app.readiness(Action::Refresh).is_err());
    }

    #[test]
    fn test_activate_records_reason_instead_of_failing_silently() {
        let mut app = app_with(ServiceState::Stopped, false);
        assert_eq!(app.activate(Action::Start), None);
        assert!(matches!(app.message, Message::Warn(_)));
        assert_eq!(app.activate(Action::Refresh), Some(Action::Refresh));
    }

    #[test]
    fn test_hint_points_at_the_next_step() {
        // 未提权时先指路去提权，否则用户点什么都点不动
        assert!(app_with(ServiceState::Stopped, false)
            .hint()
            .contains("管理员"));
        // 已提权 + 未注册 → 引导注册
        assert!(app_with(ServiceState::NotInstalled, true)
            .hint()
            .contains("注册服务"));
        // 已提权 + 已停止 → 引导启动
        assert!(app_with(ServiceState::Stopped, true)
            .hint()
            .contains("启动服务"));
        // 运行中 → 引导重启
        assert!(app_with(ServiceState::Running, true)
            .hint()
            .contains("重启服务"));
    }

    #[test]
    fn test_access_denied_is_shown_as_permission_problem() {
        let mut app = App::new();
        // 即使面板已提权，服务 ACL 也可能拒绝读取：提示仍要说清是权限问题
        app.elevated = true;
        app.apply_result(Err(ScmError::AccessDenied {
            service: crate::service::SERVICE_NAME.to_string(),
            code: 5,
        }));

        assert!(matches!(app.status, Status::Failed(_)));
        assert_eq!(app.status.label(), "无法读取（权限不足）");
        assert!(matches!(app.message, Message::Error(_)), "失败要写进提示行");
        let hint = app.hint();
        assert!(hint.contains("权限不足"), "要指明是权限问题：{hint}");
        assert!(hint.contains("管理员"), "要指路去提权：{hint}");
        // 读失败时只读操作仍可用，写操作必须拦住
        assert!(app.is_enabled(Action::Refresh));
        assert!(!app.is_enabled(Action::Start));
    }

    #[test]
    fn test_missing_service_is_a_normal_state_not_a_query_error() {
        // P1 已把「服务不存在」留在查询结果里（`installed = false`），面板不该报错
        let mut app = App::new();
        app.config = Some(PathBuf::from("tasks.toml"));
        app.elevated = true;
        app.apply_result(Ok(snapshot_for(ServiceState::NotInstalled)));

        assert!(matches!(app.status, Status::Ready(_)));
        assert_eq!(app.status.label(), "未注册 (NotInstalled)");
        let hint = app.hint();
        assert!(hint.contains("注册服务"), "要引导去注册：{hint}");
        assert!(!app.status.label().contains("无法读取"));
    }

    #[test]
    fn test_other_errors_keep_the_original_scm_information() {
        let mut app = App::new();
        app.apply_result(Err(ScmError::QueryStatus(87)));

        let label = app.status.label();
        assert!(!label.contains("权限不足"), "不能误报成权限不足：{label}");
        assert!(
            label.contains("查询服务状态失败"),
            "要保留原始原因：{label}"
        );
        assert!(label.contains("错误码 87"), "要保留原始错误码：{label}");
        let hint = app.hint();
        assert!(
            hint.contains("查询服务状态失败") && hint.contains("错误码 87"),
            "提示行同样不能压成笼统的失败：{hint}"
        );
    }

    #[test]
    fn test_successful_refresh_recovers_after_failure() {
        let mut app = App::new();
        app.elevated = true;
        app.apply_result(Err(ScmError::AccessDenied {
            service: crate::service::SERVICE_NAME.to_string(),
            code: 5,
        }));
        assert!(matches!(app.message, Message::Error(_)));

        // 下一次刷新成功：状态与提示都要回到正常，不能停在错误态
        app.apply_result(Ok(snapshot_for(ServiceState::Stopped)));
        assert!(matches!(app.status, Status::Ready(_)));
        assert_eq!(app.status.label(), "已停止 (Stopped)");
        assert!(matches!(app.message, Message::Hint));
        assert!(app.hint().contains("启动服务"), "{}", app.hint());
        assert!(app.is_enabled(Action::Start));
    }

    #[test]
    fn test_layout_follows_cached_scale() {
        // 命中测试与绘制都靠 `App::layout`，它必须只读缓存、不再问系统 DPI
        let mut app = App::new();
        assert_eq!(app.layout().scale, 100);
        assert_eq!(app.layout().client_size(), (600, 388));

        app.scale = 150;
        assert_eq!(app.layout().scale, 150);
        assert_eq!(app.layout().client_size(), (900, 582));
    }
}
