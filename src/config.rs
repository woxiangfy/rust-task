use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::Path;

use crate::cron_expr::parse_cron;
use crate::time::diff_secs;
use crate::win32::logon::verify_credentials;

// 时区概念已独立到 `time` 模块，此处 re-export 保持既有 `crate::config::Timezone` 引用不变
pub use crate::time::{Timezone, TimezoneProvider};

// 日志的行格式与事件日志通道是「日志器运行时参数」，其类型定义在 `logger` 模块
// （与 `LogRotation` 同一处），配置层只负责反序列化，故此处 re-export
pub use crate::logger::{EventLogChannel, LogFormat};

/// 日志级别
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum LogLevel {
    Trace,
    Debug,
    #[default]
    Info,
    Warn,
    Error,
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogLevel::Trace => write!(f, "trace"),
            LogLevel::Debug => write!(f, "debug"),
            LogLevel::Info => write!(f, "info"),
            LogLevel::Warn => write!(f, "warn"),
            LogLevel::Error => write!(f, "error"),
        }
    }
}

impl From<&LogLevel> for log::Level {
    /// 配置枚举 → `log` 级别。CLI 与服务模式共用，避免各处重复手写 match。
    fn from(level: &LogLevel) -> Self {
        match level {
            LogLevel::Trace => log::Level::Trace,
            LogLevel::Debug => log::Level::Debug,
            LogLevel::Info => log::Level::Info,
            LogLevel::Warn => log::Level::Warn,
            LogLevel::Error => log::Level::Error,
        }
    }
}

/// 日志配置
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    /// 是否输出到控制台
    #[serde(default = "default_true")]
    pub console: bool,

    /// 是否记录到文件
    #[serde(default = "default_true")]
    pub file: bool,

    /// 日志目录路径
    #[serde(default = "default_log_dir")]
    pub directory: String,

    /// 日志级别
    #[serde(default)]
    pub level: LogLevel,

    /// 单个日志文件的最大大小（MB），默认 10。
    ///
    /// 按字节写入累计到该阈值后归档并清空当前文件；轮换检查在任务执行结束后触发
    /// （两次检查至少间隔 5 分钟），所以单文件实际大小可能略超阈值。
    #[serde(default = "default_log_max_file_size_mb")]
    pub max_file_size_mb: u64,

    /// 保留的归档文件数量，默认 10（不含当前写入的文件）。
    ///
    /// 超出部分按修改时间从旧到新删除；被占用的文件跳过并保留，不影响下一次轮换。
    #[serde(default = "default_log_keep_files")]
    pub keep_files: usize,

    /// 行格式：`text`（默认，人读）/ `json`（每行一个 JSON 对象，供采集器解析）。
    ///
    /// 切换格式不改变文件轮换行为；同一文件里混用两种格式会让解析器错乱，
    /// 因此该字段**不参与热重载**，改了要重启。
    #[serde(default)]
    pub format: LogFormat,

    /// Windows 事件日志通道阈值：`off`（默认）/ `error` / `warn` / `info`。
    ///
    /// 服务形态没有控制台、日志文件也可能打不开，事件日志是管理员唯一一定会看的
    /// 地方；但它全系统共享，`info` 会被高频任务刷满，故默认关闭。可热重载。
    #[serde(default)]
    pub event_log: EventLogChannel,
}

fn default_log_max_file_size_mb() -> u64 {
    10
}

fn default_log_keep_files() -> usize {
    10
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            console: true,
            file: true,
            directory: "logs".to_string(),
            level: LogLevel::Info,
            max_file_size_mb: default_log_max_file_size_mb(),
            keep_files: default_log_keep_files(),
            format: LogFormat::Text,
            event_log: EventLogChannel::Off,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_log_dir() -> String {
    "logs".to_string()
}

/// 运行用户定义
///
/// 口令有两种写法，**由使用者自行选择**，且必须二选一（两者都填或都不填都在结构校验阶段
/// 直接拒绝，避免「以为用的是密文、实际用的是明文」这类静默歧义）：
///
/// - `password`：明文，可读性最好，适合本机测试或配置目录权限已收紧的场景；
/// - `password_encrypted`：DPAPI 密文（base64），只有本机能解开，适合随配置分发的场景。
///
/// 密文由 `rust-task user encrypt` 生成，细节见 [`UserConfig::resolve_password`]。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UserConfig {
    /// 用户名
    pub username: String,
    /// 域名，"." 表示本地用户
    #[serde(default = "default_domain")]
    pub domain: String,
    /// 明文密码（与 `password_encrypted` 二选一）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// DPAPI 密文密码（base64，与 `password` 二选一）
    ///
    /// 由 `rust-task user encrypt` 在本机生成；换机器/重装系统后旧密文无法解密。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_encrypted: Option<String>,
}

/// 用户口令的来源，由 `password` / `password_encrypted` 两个字段的取值组合决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialSource {
    /// 只有明文 `password`
    Plaintext,
    /// 只有密文 `password_encrypted`
    Encrypted,
    /// 两者都没配
    Missing,
    /// 两者都配了
    Ambiguous,
}

impl UserConfig {
    /// 判定口令来源。结构校验与执行路径共用，避免两处各写一遍组合判断。
    pub fn credential_source(&self) -> CredentialSource {
        match (self.password.is_some(), self.password_encrypted.is_some()) {
            (true, false) => CredentialSource::Plaintext,
            (false, true) => CredentialSource::Encrypted,
            (false, false) => CredentialSource::Missing,
            (true, true) => CredentialSource::Ambiguous,
        }
    }

    /// 取出实际用于登录的口令：明文直接返回，密文走 DPAPI 解密。
    ///
    /// **解密失败一律按任务失败处理**，不做「换回明文」之类的隐式降级——那等于把
    /// 一个明确的部署错误变成静默的安全退化。常见失败原因：密文由另一台机器生成、
    /// 本机 DPAPI 主密钥被重置、配置里的密文被手工截断。
    pub fn resolve_password(&self) -> anyhow::Result<String> {
        match self.credential_source() {
            CredentialSource::Plaintext => Ok(self.password.clone().unwrap_or_default()),
            CredentialSource::Encrypted => {
                let cipher = self.password_encrypted.as_deref().unwrap_or_default();
                crate::win32::dpapi::unprotect_from_base64(cipher).map_err(|e| {
                    anyhow::anyhow!(
                        "用户 '{}\\{}' 的 password_encrypted 无法解密: {}",
                        self.domain,
                        self.username,
                        e
                    )
                })
            }
            CredentialSource::Missing => anyhow::bail!(
                "用户 '{}' 未配置口令：请设置 password（明文）或 password_encrypted（DPAPI 密文）",
                self.username
            ),
            CredentialSource::Ambiguous => anyhow::bail!(
                "用户 '{}' 同时配置了 password 与 password_encrypted，请只保留其中一个",
                self.username
            ),
        }
    }
}

fn default_domain() -> String {
    ".".to_string()
}

/// 任务配置根结构
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskConfig {
    /// 时区配置（可选，默认使用系统本地时区）
    #[serde(default)]
    pub timezone: Timezone,

    /// 日志配置（可选）
    #[serde(default)]
    pub log: LogConfig,

    /// 全局并发执行限制（同时运行的任务数上限），默认 10
    #[serde(default = "default_concurrency_limit")]
    pub concurrency_limit: usize,

    /// 判定「刚开机」的窗口（秒），默认 300。
    ///
    /// 程序启动时若「距系统开机」不超过该值，才会参与 `boot_delay_secs` 触发；
    /// 超过则本次运行完全不参与。窗口以**系统开机时刻**为基准，
    /// 而 `boot_delay_secs` 以**本程序启动时刻**为基准，两者不可混用。
    #[serde(default = "default_boot_window_secs")]
    pub boot_window_secs: u64,

    /// 运行用户定义（可选）
    /// 在 action 中通过 run_as 字段引用此处的用户名
    #[serde(default)]
    pub users: HashMap<String, UserConfig>,

    /// 任务列表
    pub tasks: HashMap<String, Task>,
}

fn default_concurrency_limit() -> usize {
    10
}

/// 「刚开机」的默认判定窗口（秒）。
///
/// 覆盖三种常见自启形态的开机到就绪耗时：服务「自动」约 10 秒、
/// 「自动(延迟启动)」约 120 秒、用户态自启（Run 键/登录计划任务）约 60 秒。
///
/// 常量归属配置层（随 `boot_window_secs` 字段定义），`boot` 只读取配置传入的窗口，
/// 避免领域模型反向依赖开机触发策略模块。
pub(crate) const DEFAULT_BOOT_WINDOW_SECS: u64 = 300;

fn default_boot_window_secs() -> u64 {
    DEFAULT_BOOT_WINDOW_SECS
}

/// `boot_delay_secs` 的上限（7 天）：拦住误写成年/月量级的配置
/// （写错的后果是该任务在本次运行内永不触发，且没有任何报错）。
pub(crate) const MAX_BOOT_DELAY_SECS: u64 = 7 * 24 * 60 * 60;

/// 单个任务定义
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    /// 任务名称（唯一标识）
    pub name: String,
    /// 任务描述
    #[serde(default)]
    pub description: Option<String>,
    /// 是否启用
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Cron表达式列表（支持多个触发器）。不再必填：与 `boot_delay_secs` 至少需有一个
    #[serde(default)]
    pub cron: Vec<String>,
    /// 开机触发延时（秒）：判定为「刚开机」时，本程序启动后 N 秒执行一次。
    ///
    /// 存在即启用；`0` 合法（启动后立即执行）。基准是**本程序启动时刻**，
    /// 不是系统开机时刻——系统开机时刻只用于判定"这次启动算不算刚开机"。
    #[serde(default)]
    pub boot_delay_secs: Option<u64>,
    /// 操作列表
    pub actions: Vec<Action>,
    /// 执行模式：parallel（并行）或 sequential（串行）
    #[serde(default = "default_execution_mode")]
    pub execution_mode: ExecutionMode,
    /// 串行执行时相邻两个操作之间的等待间隔（秒），默认 0 = 无间隔
    ///
    /// 仅 `execution_mode = "sequential"` 生效：前一个操作结束后等待 N 秒再启动下一个；
    /// 首个操作之前、最后一个操作之后都不等待。该等待计入任务总耗时，
    /// 因此同样受任务级 `timeout_secs` 约束（全局超时触发时立即放弃等待并进入进程清理）。
    #[serde(default)]
    pub sequential_interval_secs: u64,
    /// 全局超时时间（秒），0表示无限制
    #[serde(default)]
    pub timeout_secs: u64,
    /// 随机抖动延迟（秒，默认 0 = 关闭，保持 cron 精确定时）
    /// cron 精确锚点命中时不立即执行，而是在 [0, jitter_secs] 秒内随机延迟后执行一次；
    /// 随机时刻在锚点命中时一次性确定（同一锚点只掷一次）。该设置对任务的所有 cron 触发器各自独立生效
    #[serde(default)]
    pub jitter_secs: u64,
    /// 错过计划点后的处置策略（默认 `skip`，等价传统 cron 的「错过即丢弃」）
    ///
    /// 只会在三类场景真正「错过」：系统睡眠/休眠期间、服务被挂起（调试器、性能分析），
    /// 或主循环被长时间阻塞。程序重启与配置热重载**不会**补跑——重启前的时间段没有
    /// 可信的「上次处理到哪」，补跑等同于凭空多跑一次。
    #[serde(default)]
    pub missed_run: MissedRunPolicy,
}

/// 操作定义
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    /// 程序路径
    pub path: String,
    /// 操作名称（用于日志显示），未定义则取程序路径的文件名
    #[serde(default)]
    pub name: Option<String>,
    /// 命令行参数
    #[serde(default)]
    pub args: Vec<String>,
    /// 起始目录
    #[serde(default)]
    pub working_dir: Option<String>,
    /// 单独的超时时间（秒），覆盖任务的全局超时
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// 启动后是否不等待进程结束（默认 false）
    /// true 表示"运行后即不管"：进程启动成功即视为操作完成，不等待退出、
    /// 不做超时控制（timeout_secs/shutdown_* 均不生效），服务停止时也不会清理该进程
    #[serde(default)]
    pub no_wait: bool,
    /// 程序已在运行时是否跳过本次执行（默认 false）
    /// 仅按程序名（文件名）检测是否有同名进程在运行，不比对命令行参数；
    /// 检测到已在运行时跳过启动，操作记为"已跳过"（视为成功，不影响任务结果）
    #[serde(default)]
    pub skip_if_running: bool,
    /// 调试输出采集（默认 false = 完全不改变既有行为）
    ///
    /// 开启后：子进程 stdin 接空设备（读即 EOF，避免继承无效句柄导致程序报错），
    /// stdout/stderr 重定向到 `<日志目录>/debug/<任务>/<操作名>-<时间戳>-<序号>.{out,err}.log`，
    /// 并在日志中记录 `[ACTION_OUTPUT]` 路径；失败时错误信息取 stderr 末尾内容，便于排查。
    /// 对 `no_wait = true` 的操作不生效（接管标准流会让常驻进程阻塞或句柄泄漏）。
    #[serde(default)]
    pub debug: bool,
    /// 是否在已登录用户的桌面上显示窗口（默认 false）
    /// 服务运行在 Session 0，普通方式启动的 GUI 程序窗口不可见；
    /// 设为 true 且配置了 run_as 时，会定位该用户登录的交互式会话，将令牌附加到该会话
    /// 并指定桌面 winsta0\default 启动，使窗口显示在登录用户桌面（需服务以本地系统账户运行）
    #[serde(default)]
    pub show_window: bool,
    /// 以指定用户身份运行（引用 [users] 中定义的名称）
    #[serde(default)]
    pub run_as: Option<String>,
    /// 关闭命令（超时后优先执行）
    #[serde(default)]
    pub shutdown_cmd: Option<String>,
    /// 关闭命令参数
    #[serde(default)]
    pub shutdown_args: Vec<String>,
    /// 关闭命令执行后等待时间（秒），默认 10 秒
    #[serde(default = "default_shutdown_wait")]
    pub shutdown_wait_secs: u64,
}

fn default_shutdown_wait() -> u64 {
    10
}

/// 执行模式
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionMode {
    /// 并行执行所有操作
    Parallel,
    /// 串行依次执行
    Sequential,
}

/// 错过计划点后的处置策略。
///
/// 触发判定是「当前时刻落在 cron 锚点 ±1 秒窗口内」。Windows 睡眠期间单调时钟照走，
/// 唤醒后错过的锚点已超出窗口——按传统 cron 语义直接丢弃（`skip`），或立即补跑一次（`catchup`）。
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum MissedRunPolicy {
    /// 丢弃错过的计划点，仅告警
    #[default]
    Skip,
    /// 立即补跑一次（多个计划点连续错过也只补一次，不补齐全部）
    Catchup,
}

impl MissedRunPolicy {
    pub fn label(self) -> &'static str {
        match self {
            Self::Skip => "跳过",
            Self::Catchup => "补跑",
        }
    }
}

fn default_enabled() -> bool {
    true
}

fn default_execution_mode() -> ExecutionMode {
    ExecutionMode::Sequential
}

/// 配置校验所需的环境能力：由调用方注入。
///
/// 这样 `config` 不再直接依赖 `path_resolver` 与真实文件系统——校验逻辑可脱离
/// 「本机装了什么程序」进行确定性单测；生产实现见 `path_resolver::SystemPathEnv`。
pub trait PathEnv {
    /// 操作程序路径是否可解析（原样路径 / 工作目录 / 系统默认程序目录 / PATH）
    fn resolves_program(&self, path: &str, working_dir: Option<&str>) -> bool;
    /// 目录是否存在
    fn dir_exists(&self, dir: &str) -> bool;
}

/// 配置验证错误类型
#[derive(Debug, thiserror::Error)]
pub enum ConfigValidationError {
    #[error("concurrency_limit 必须大于 0（当前配置为 0）：零许可信号量会导致所有任务永久等待")]
    InvalidConcurrencyLimit,

    #[error("用户定义 '{0}' 的 username 不能为空")]
    EmptyUsername(String),

    #[error("任务 '{0}' 没有定义任何操作")]
    NoActions(String),

    #[error("任务名 '{0}' 重复：任务名是触发、日志与运行状态的唯一标识，必须唯一")]
    DuplicateTaskName(String),

    #[error("任务 '{0}' 没有定义任何触发器：cron 与 boot_delay_secs 至少需要一个")]
    NoTriggers(String),

    #[error("任务 '{0}' 的 boot_delay_secs={1} 超出范围（允许 0 ~ {2} 秒）")]
    InvalidBootDelay(String, u64, u64),

    #[error("boot_window_secs 必须大于 0（为 0 时永远不会判定为刚开机）")]
    InvalidBootWindow,

    #[error("日志配置 {0} 无效: {1}")]
    InvalidLogSetting(&'static str, String),

    #[error("任务 '{0}' 的Cron表达式 '{1}' 无效: {2}")]
    InvalidCronExpression(String, String, String),

    #[error("任务 '{0}' 的操作路径 '{1}' 不存在（已尝试在工作目录与系统默认程序目录中查找）")]
    ActionPathNotFound(String, String),

    #[error("任务 '{0}' 的工作目录 '{1}' 不存在")]
    WorkingDirNotFound(String, String),

    #[error("任务 '{0}' 的操作 run_as '{1}' 在 users 中未定义")]
    UserNotFound(String, String),

    #[error("用户 '{0}' ({1}) 不存在或密码错误")]
    UserNotExist(String, String),

    #[error("用户 '{0}' 未配置口令：请设置 password（明文）或 password_encrypted（DPAPI 密文）")]
    MissingCredential(String),

    #[error("用户 '{0}' 同时配置了 password 与 password_encrypted，请只保留其中一个")]
    AmbiguousCredential(String),

    #[error("用户 '{0}' 的 password_encrypted 不是有效的 DPAPI 密文: {1}")]
    InvalidEncryptedCredential(String, String),

    #[error("{0}")]
    CredentialUnresolvable(String),
}

impl TaskConfig {
    /// 从TOML文件加载配置
    pub fn from_file(path: &str) -> anyhow::Result<Self> {
        let p = Path::new(path);
        if !p.exists() {
            return Err(anyhow::anyhow!(
                "配置文件不存在: {}\n请检查路径是否正确，或使用 `--config <path>` 指定配置文件",
                std::fs::canonicalize(p.parent().unwrap_or_else(|| Path::new(".")))
                    .unwrap_or_default()
                    .join(p.file_name().unwrap_or_default())
                    .display()
            ));
        }
        if !p.is_file() {
            return Err(anyhow::anyhow!("配置文件路径不是一个文件: {}", p.display()));
        }
        let content =
            std::fs::read_to_string(p).context(format!("读取配置文件失败: {}", p.display()))?;
        let config: TaskConfig =
            toml::from_str(&content).context(format!("解析配置文件失败: {}", p.display()))?;
        Ok(config)
    }

    /// 验证配置的有效性（用于 `validate` 命令与单元测试）。
    ///
    /// 依次执行：结构校验 → 路径可用性校验。**默认不做任何真实登录**——`validate` 天然会被
    /// 放进 CI、部署脚本和「改完配置随手跑一下」的日常流程，一旦每次都向域控发登录请求，
    /// 错误口令就会按运行次数累积失败记录，反复调试即可命中 AD 账户锁定策略，把「校验」
    /// 变成「自伤」。
    ///
    /// 需要确认凭据真实可用时，显式调用 [`Self::validate_with_credentials`]
    /// （对应 CLI 的 `validate --verify-credentials`）。
    ///
    /// 路径失效按硬错误处理（「体检」要能查出来）；服务启动/热重载路径请用
    /// [`Self::validate_for_startup`]，后者只做结构校验，连路径都不查。
    pub fn validate(&self, env: &dyn PathEnv) -> Result<(), ConfigValidationError> {
        self.validate_structure()?;
        self.validate_paths(env)?;
        Ok(())
    }

    /// 结构/路径校验 + 逐用户真实登录校验（`validate --verify-credentials`）。
    ///
    /// 登录校验**遇到第一个失败立即返回**：每次运行最多产生一次失败登录尝试，
    /// 不因「配置里有 5 个失效用户」而连打 5 次。
    pub fn validate_with_credentials(
        &self,
        env: &dyn PathEnv,
    ) -> Result<(), ConfigValidationError> {
        self.validate(env)?;
        self.verify_all_credentials()
    }

    /// 逐用户解析口令并真实登录一次，首个失败立即返回。
    ///
    /// 密文用户会先做 DPAPI 解密：解不开时**不尝试登录**（继续登录只会白白产生一次
    /// 失败记录），直接报「口令不可用」。
    pub fn verify_all_credentials(&self) -> Result<(), ConfigValidationError> {
        for (name, user) in &self.users {
            let password = user
                .resolve_password()
                .map_err(|e| ConfigValidationError::CredentialUnresolvable(e.to_string()))?;
            if !verify_credentials(&user.username, &user.domain, &password) {
                return Err(ConfigValidationError::UserNotExist(
                    name.clone(),
                    format!("{}\\{}", user.domain, user.username),
                ));
            }
        }
        Ok(())
    }

    /// 用于启动/热重载的验证：**只做结构校验**，不碰文件系统、不调用 `LogonUserW`。
    ///
    /// 能不能启动只取决于「配置本身是否可理解」（TOML 语法、cron 是否合法、任务名是否
    /// 重复、`run_as` 引用是否存在等）。路径是否可用不属于这个范畴：程序被卸载/升级改名、
    /// 盘符未挂载、服务以 Local System 运行看不到某个用户的安装目录，都会让「启动校验」
    /// 失败——而代价是**一处路径失效导致整台机器上所有任务停摆**，代价与收益完全不成比例。
    ///
    /// 因此路径可用性在这里降级为告警（[`Self::path_warnings`]），真正的拦截发生在任务
    /// 执行时：目标起不来，该次任务记为 FAILED，其余任务照常运行。
    ///
    /// 早期版本在启动/热重载时也做真实登录校验（带 5 秒超时），但错误口令每次启动或
    /// 配置热重载都会产生一次真实的失败登录记录，管理员连续调试配置即可能触发
    /// AD 账户锁定策略。凭据正确性延后到任务实际执行时由 `LogonUserW`/
    /// `CreateProcessAsUserW` 自然验证（失败会记录明确的执行错误日志）。
    pub fn validate_for_startup(&self) -> Result<(), ConfigValidationError> {
        self.validate_structure()
    }

    /// 结构性校验：cron 合法性、run_as 引用完整性、全局参数范围等。
    /// 纯逻辑，不触碰文件系统、网络或域控，启动、热重载与显式 validate 三条路径共用。
    fn validate_structure(&self) -> Result<(), ConfigValidationError> {
        // concurrency_limit=0 会构造零许可 Semaphore，acquire().await 永不返回，
        // 所有任务将永久挂起且无任何报错——在入口处直接拒绝
        if self.concurrency_limit == 0 {
            return Err(ConfigValidationError::InvalidConcurrencyLimit);
        }

        // 窗口为 0 时「距开机 <= 0」只在开机瞬间成立，等于永久关闭开机触发——死配置，
        // 与「忘了配」无法区分，直接在入口拒绝
        if self.boot_window_secs == 0 {
            return Err(ConfigValidationError::InvalidBootWindow);
        }

        // 日志轮换参数为 0 是「静默丢弃全部日志」：0 字节阈值等于每次都轮换，
        // 保留 0 份等于轮换后立刻删光。两种都不是使用者想要的结果，直接拒绝。
        if self.log.max_file_size_mb == 0 {
            return Err(ConfigValidationError::InvalidLogSetting(
                "max_file_size_mb",
                "必须大于 0（为 0 会让每次检查都触发轮换）".to_string(),
            ));
        }
        if self.log.keep_files == 0 {
            return Err(ConfigValidationError::InvalidLogSetting(
                "keep_files",
                "必须大于 0（为 0 会在每次轮换后删除全部归档）".to_string(),
            ));
        }

        // 用户定义本身的结构校验：**不做登录**（见 validate_for_startup 文档），
        // 但口令来源必须唯一且格式可解析——这两项都是纯本地判断，配置阶段就该fail fast
        for (name, user) in &self.users {
            if user.username.trim().is_empty() {
                return Err(ConfigValidationError::EmptyUsername(name.clone()));
            }

            // 二选一：都缺 → 永远登不上；都给 → 无法判断使用者意图，静默选一个都算错
            match user.credential_source() {
                CredentialSource::Missing => {
                    return Err(ConfigValidationError::MissingCredential(name.clone()));
                }
                CredentialSource::Ambiguous => {
                    return Err(ConfigValidationError::AmbiguousCredential(name.clone()));
                }
                // 明文不做任何格式约束：空字符串是合法的「无口令账户」场景
                CredentialSource::Plaintext => {}
                CredentialSource::Encrypted => {
                    // 只查 base64 格式（纯计算）；DPAPI 能否解开取决于机器与本机主密钥，
                    // 留到执行 / --verify-credentials 时暴露，避免启动时因换机而无法启动
                    let cipher = user.password_encrypted.as_deref().unwrap_or_default();
                    crate::win32::dpapi::check_encrypted_format(cipher).map_err(|e| {
                        ConfigValidationError::InvalidEncryptedCredential(
                            name.clone(),
                            e.to_string(),
                        )
                    })?;
                }
            }
        }

        // 任务名必须唯一：它是日志、运行状态键与开机触发登记的标识。
        // 同名时开机触发只会登记其中一个（`arm` 按键去重），投递时又按名查找，
        // 结果是另一个任务的开机触发**被静默丢弃**且可能执行到错误的那个任务。
        let mut seen_names = std::collections::HashSet::new();
        for task in self.tasks.values() {
            if !seen_names.insert(task.name.as_str()) {
                return Err(ConfigValidationError::DuplicateTaskName(task.name.clone()));
            }
        }

        for task in self.tasks.values() {
            // 验证至少有一个操作
            if task.actions.is_empty() {
                return Err(ConfigValidationError::NoActions(task.name.clone()));
            }

            // 验证至少有一个触发器：cron 与 boot_delay_secs 至少需要一个
            if task.cron.is_empty() && task.boot_delay_secs.is_none() {
                return Err(ConfigValidationError::NoTriggers(task.name.clone()));
            }

            // 开机触发延时上限：拦住误写成年/月量级（该任务本次运行内将永不触发）
            if let Some(delay) = task.boot_delay_secs {
                if delay > MAX_BOOT_DELAY_SECS {
                    return Err(ConfigValidationError::InvalidBootDelay(
                        task.name.clone(),
                        delay,
                        MAX_BOOT_DELAY_SECS,
                    ));
                }
            }

            // 验证每个Cron表达式
            for cron_expr in &task.cron {
                if let Err(e) = parse_cron(cron_expr) {
                    return Err(ConfigValidationError::InvalidCronExpression(
                        task.name.clone(),
                        cron_expr.clone(),
                        e.to_string(),
                    ));
                }
            }

            // missed_run 软校验：补跑只对 cron 锚点有意义，纯开机触发任务配它是死配置
            if task.missed_run == MissedRunPolicy::Catchup && task.cron.is_empty() {
                log::warn!(
                    "任务 '{}' 配置了 missed_run=\"catchup\" 但只有 boot_delay_secs 触发器，漏触发补跑仅对 cron 生效，该设置被忽略",
                    task.name
                );
            }

            // jitter_secs 软校验：抖动窗口不小于 cron 最小间隔时，
            // 相邻周期的抖动计划会在时间上重叠（功能仍正确，各自到期执行一次），仅告警不阻塞
            if task.jitter_secs > 0 {
                // 抖动只作用于 cron 锚点：只有 boot_delay_secs 时该配置完全无效，
                // 多半是从别处拷配置时漏改了，明确告警
                if task.cron.is_empty() {
                    log::warn!(
                        "任务 '{}' 配置了 jitter_secs={} 但没有 cron 触发器，抖动仅对 cron 生效，该设置被忽略",
                        task.name,
                        task.jitter_secs
                    );
                }
                for cron_expr in &task.cron {
                    if let Some(interval_secs) = cron_min_interval_secs(cron_expr, &self.timezone) {
                        if task.jitter_secs as i64 >= interval_secs {
                            log::warn!(
                                "任务 '{}' 的 jitter_secs={} 不小于 cron '{}' 的最小触发间隔（{} 秒），相邻周期的抖动执行可能重叠",
                                task.name,
                                task.jitter_secs,
                                cron_expr,
                                interval_secs
                            );
                        }
                    }
                }
            }

            // sequential_interval_secs 软校验：间隔只在串行模式、且至少有 2 个操作时
            // 才存在「相邻两个操作之间」。配在并行模式或单操作任务上完全不生效，
            // 多半是从别处拷配置时漏改了模式，明确告警（不阻塞，兼容旧配置）
            if task.sequential_interval_secs > 0 {
                if task.execution_mode == ExecutionMode::Parallel {
                    log::warn!(
                        "任务 '{}' 配置了 sequential_interval_secs={} 但 execution_mode 为 parallel，串行间隔仅在 sequential 模式下生效，该设置被忽略",
                        task.name,
                        task.sequential_interval_secs
                    );
                } else if task.actions.len() < 2 {
                    log::warn!(
                        "任务 '{}' 配置了 sequential_interval_secs={} 但只有 1 个操作，没有相邻操作可间隔，该设置被忽略",
                        task.name,
                        task.sequential_interval_secs
                    );
                }

                // 等待时间计入任务总耗时：有全局超时时，间隔总和逼近/超过超时上限
                // 意味着任务还没跑完操作就已经到期，实际表现为「每次都在某个操作前被强杀」
                if task.timeout_secs > 0 {
                    let total_wait = task
                        .sequential_interval_secs
                        .saturating_mul(task.actions.len().saturating_sub(1) as u64);
                    if total_wait >= task.timeout_secs {
                        log::warn!(
                            "任务 '{}' 的串行间隔总计 {} 秒（{} 秒 × {} 处间隔）不小于全局超时 {} 秒，等待间隔本身就可能耗尽超时预算，任务可能在执行中被强制终止",
                            task.name,
                            total_wait,
                            task.sequential_interval_secs,
                            task.actions.len().saturating_sub(1),
                            task.timeout_secs
                        );
                    }
                }

                // 间隔把任务拉长后，cron 周期可能短于任务实际耗时：上一轮还没跑完就触发新一轮，
                // 同一个任务的多轮并发执行（各自带 Job、各自启动同一批程序），
                // 与 jitter 的重叠检查同一套口径，仅告警
                if task.execution_mode == ExecutionMode::Sequential && task.actions.len() > 1 {
                    let total_wait = task
                        .sequential_interval_secs
                        .saturating_mul(task.actions.len().saturating_sub(1) as u64);
                    for cron_expr in &task.cron {
                        if let Some(interval) = cron_min_interval_secs(cron_expr, &self.timezone) {
                            // 用 i128 比较：total_wait 是 u64，误配成天量级时强转 i64 会回绕成负数
                            if interval > 0 && total_wait as i128 >= interval as i128 {
                                log::warn!(
                                    "任务 '{}' 的串行间隔总计 {} 秒不小于 cron '{}' 的最小触发间隔（{} 秒），上一轮可能还没结束就触发下一轮，同一任务会并发执行多份（可调小间隔/减少操作，或用 skip_if_running 保护）",
                                    task.name,
                                    total_wait,
                                    cron_expr,
                                    interval
                                );
                            }
                        }
                    }
                }
            }

            // 验证 run_as 引用的用户存在（纯结构引用检查，与文件系统无关）
            for action in &task.actions {
                if let Some(run_as) = &action.run_as {
                    if !self.users.contains_key(run_as) {
                        return Err(ConfigValidationError::UserNotFound(
                            task.name.clone(),
                            run_as.clone(),
                        ));
                    }
                }
            }
        }

        Ok(())
    }

    /// 路径可用性校验（硬）：返回第一个不可用的路径，用于显式 `validate` 命令。
    ///
    /// 环境能力由调用方通过 [`PathEnv`] 注入，本模块不直接访问文件系统/PATH。
    fn validate_paths(&self, env: &dyn PathEnv) -> Result<(), ConfigValidationError> {
        match self.collect_path_issues(env).into_iter().next() {
            Some(issue) => Err(issue),
            None => Ok(()),
        }
    }

    /// 路径可用性软校验：把不可用的路径整理成告警清单，**不阻塞**启动/热重载。
    ///
    /// 启动时记一条 WARN 让人能看到隐患，但不因此拒绝启动；是否真的执行失败由任务
    /// 执行阶段的检查决定（见 `task_executor::execute_single_action`）。
    pub fn path_warnings(&self, env: &dyn PathEnv) -> Vec<ConfigValidationError> {
        self.collect_path_issues(env)
    }

    /// 遍历全部操作，收集路径不可用的问题（硬校验与告警共用同一套判定）。
    fn collect_path_issues(&self, env: &dyn PathEnv) -> Vec<ConfigValidationError> {
        let mut issues = Vec::new();

        for task in self.tasks.values() {
            for action in &task.actions {
                // 纯命令名（如 ping、curl 等，不含路径分隔符）交由系统 PATH 在实际启动时解析，
                // 此处不做存在性校验；含分隔符的路径在原样路径不存在时，还会自动尝试
                // working_dir 与系统默认程序目录（Program Files/System32/PATH 等）
                let has_path_separator = action.path.contains('\\') || action.path.contains('/');
                if has_path_separator
                    && !env.resolves_program(&action.path, action.working_dir.as_deref())
                {
                    issues.push(ConfigValidationError::ActionPathNotFound(
                        task.name.clone(),
                        action.path.clone(),
                    ));
                }

                if let Some(working_dir) = &action.working_dir {
                    if !env.dir_exists(working_dir) {
                        issues.push(ConfigValidationError::WorkingDirNotFound(
                            task.name.clone(),
                            working_dir.clone(),
                        ));
                    }
                }
            }
        }

        issues
    }

    /// 获取启用的任务列表
    pub fn enabled_tasks(&self) -> Vec<(&String, &Task)> {
        self.tasks.iter().filter(|(_, task)| task.enabled).collect()
    }

    /// 获取任务数量
    pub fn task_count(&self) -> usize {
        self.tasks.len()
    }

    /// 获取启用的任务数量
    /// 直接计数，不走 enabled_tasks()，避免为「取个长度」分配一个 Vec
    pub fn enabled_task_count(&self) -> usize {
        self.tasks.values().filter(|task| task.enabled).count()
    }
}

/// 计算 cron 表达式相邻两次触发的最小间隔（秒）。
/// 取当前时刻之后最近两次触发的时间差；表达式已预先校验为合法。
/// 极稀疏的调度（如 2 月 29 日）在当前时刻之后可能不足两次触发，此时返回 None。
fn cron_min_interval_secs(cron_expr: &str, timezone: &Timezone) -> Option<i64> {
    let schedule = parse_cron(cron_expr).ok()?;
    // 用**配置时区**的当前时刻做起点：cron 的周期本来就是按配置时区的墙钟算的，
    // 拿本机时区当起点，遇到本机夏令时会凭空多/少一小时
    let now = TimezoneProvider::new(timezone.clone()).now();
    let first = schedule.find_next_occurrence(&now, false).ok()?;
    let second = schedule.find_next_occurrence(&first, false).ok()?;
    Some(diff_secs(&second, &first))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 路径能力桩：所有路径都可用。校验测试只关心结构逻辑，不该依赖本机装了什么
    struct AllPathsOk;

    impl PathEnv for AllPathsOk {
        fn resolves_program(&self, _path: &str, _working_dir: Option<&str>) -> bool {
            true
        }
        fn dir_exists(&self, _dir: &str) -> bool {
            true
        }
    }

    /// 路径能力桩：任何路径都解析不到/不存在
    struct NoPaths;

    impl PathEnv for NoPaths {
        fn resolves_program(&self, _path: &str, _working_dir: Option<&str>) -> bool {
            false
        }
        fn dir_exists(&self, _dir: &str) -> bool {
            false
        }
    }

    #[test]
    fn test_parse_config() {
        let toml_str = r#"
[tasks.backup]
name = "backup"
cron = ["0 0 2 * * *"]
enabled = true
execution_mode = "sequential"
timeout_secs = 3600

[[tasks.backup.actions]]
path = "C:\\backup.exe"
args = ["--full"]
working_dir = "C:\\backup"

[tasks.cleanup]
name = "cleanup"
cron = ["0 30 3 * * *", "0 30 15 * * *"]
execution_mode = "parallel"

[[tasks.cleanup.actions]]
path = "C:\\cleanup.exe"
"#;
        let config: TaskConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.tasks.len(), 2);
        assert!(config.tasks.contains_key("backup"));
        assert!(config.tasks.contains_key("cleanup"));
    }

    /// 最小可解析配置片段（仅断言解析行为，路径可解析即可）。
    const MINIMAL_CONFIG: &str = r#"
[tasks.demo]
name = "demo"
cron = ["0 * * * * *"]

[[tasks.demo.actions]]
path = "ping"
"#;

    /// 未知字段必须在解析阶段直接报错：此前拼写错误（如 tiemout_secs）会被静默忽略，
    /// 用户以为配置生效实则未生效。deny_unknown_fields 覆盖根/日志/用户/任务/操作五层。
    #[test]
    fn test_unknown_fields_are_rejected_at_all_levels() {
        // 基线：最小配置本身可解析
        toml::from_str::<TaskConfig>(MINIMAL_CONFIG).expect("最小合法配置应解析成功");

        // 每个用例都是完整 TOML（避免重复表定义等与目的无关的解析错误），
        // 仅在对应层引入一个拼写错误的未知键。
        let cases: [(&str, &str); 5] = [
            (
                "根级未知键",
                "concurrency_limmit = 5\n[tasks.demo]\nname = \"demo\"\ncron = [\"0 * * * * *\"]\n[[tasks.demo.actions]]\npath = \"ping\"\n",
            ),
            (
                "[log] 未知键",
                "[log]\nlevvel = \"info\"\n[tasks.demo]\nname = \"demo\"\ncron = [\"0 * * * * *\"]\n[[tasks.demo.actions]]\npath = \"ping\"\n",
            ),
            (
                "[users] 未知键",
                "[users.bob]\nusername = \"bob\"\npasswrod = \"x\"\n[tasks.demo]\nname = \"demo\"\ncron = [\"0 * * * * *\"]\n[[tasks.demo.actions]]\npath = \"ping\"\n",
            ),
            (
                "任务级未知键",
                "[tasks.demo]\nname = \"demo\"\ncron = [\"0 * * * * *\"]\ntiemout_secs = 60\n[[tasks.demo.actions]]\npath = \"ping\"\n",
            ),
            (
                "操作级未知键",
                "[tasks.demo]\nname = \"demo\"\ncron = [\"0 * * * * *\"]\n[[tasks.demo.actions]]\npath = \"ping\"\n[[tasks.demo.actions]]\npath = \"ping\"\nnoweight = true\n",
            ),
        ];

        for (desc, bad_toml) in cases {
            let result = toml::from_str::<TaskConfig>(bad_toml);
            assert!(
                result.is_err(),
                "{desc}：未知字段应被解析器拒绝，却解析成功"
            );
            let msg = format!("{}", result.unwrap_err());
            assert!(
                msg.contains("unknown field"),
                "{desc}：错误应指向 unknown field，实际为: {msg}"
            );
        }
    }

    /// 构造一个最小 TaskConfig 用于校验类测试
    fn build_config(tasks: HashMap<String, Task>) -> TaskConfig {
        TaskConfig {
            timezone: Timezone::Local,
            log: LogConfig::default(),
            concurrency_limit: 10,
            boot_window_secs: default_boot_window_secs(),
            users: HashMap::new(),
            tasks,
        }
    }

    /// 构造一个合法的默认 action（路径不含分隔符，避免触发路径存在性校验）
    fn valid_action() -> Action {
        Action {
            path: "ping".to_string(),
            name: None,
            args: vec![],
            working_dir: None,
            timeout_secs: None,
            no_wait: false,
            skip_if_running: false,
            debug: false,
            show_window: false,
            run_as: None,
            shutdown_cmd: None,
            shutdown_args: vec![],
            shutdown_wait_secs: 10,
        }
    }

    fn valid_task(name: &str, cron: &str) -> Task {
        Task {
            name: name.to_string(),
            description: None,
            enabled: true,
            cron: vec![cron.to_string()],
            boot_delay_secs: None,
            actions: vec![valid_action()],
            execution_mode: ExecutionMode::Sequential,
            sequential_interval_secs: 0,
            timeout_secs: 0,
            jitter_secs: 0,
            missed_run: MissedRunPolicy::Skip,
        }
    }

    #[test]
    fn test_jitter_secs_defaults_zero() {
        // 未配置 jitter_secs 时默认为 0（精确定时，行为与旧版本一致）
        let toml_str = r#"
[tasks.t1]
name = "t1"
cron = ["0 * * * * *"]

[[tasks.t1.actions]]
path = "ping"
"#;
        let config: TaskConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.tasks.get("t1").unwrap().jitter_secs, 0);
    }

    #[test]
    fn test_jitter_secs_can_be_set() {
        // 显式配置 jitter_secs 能正确解析
        let toml_str = r#"
[tasks.t1]
name = "t1"
cron = ["0 * * * * *"]
jitter_secs = 1200

[[tasks.t1.actions]]
path = "ping"
"#;
        let config: TaskConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.tasks.get("t1").unwrap().jitter_secs, 1200);
    }

    #[test]
    fn test_sequential_interval_secs_defaults_zero() {
        // 未配置 sequential_interval_secs 时默认为 0（相邻操作不间断，行为与旧版本一致）
        let toml_str = r#"
[tasks.t1]
name = "t1"
cron = ["0 * * * * *"]
execution_mode = "sequential"

[[tasks.t1.actions]]
path = "ping"

[[tasks.t1.actions]]
path = "ping"
"#;
        let config: TaskConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.tasks.get("t1").unwrap().sequential_interval_secs, 0);
    }

    #[test]
    fn test_sequential_interval_secs_can_be_set() {
        // 显式配置串行间隔能正确解析
        let toml_str = r#"
[tasks.t1]
name = "t1"
cron = ["0 * * * * *"]
execution_mode = "sequential"
sequential_interval_secs = 30

[[tasks.t1.actions]]
path = "ping"

[[tasks.t1.actions]]
path = "ping"
"#;
        let config: TaskConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.tasks.get("t1").unwrap().sequential_interval_secs, 30);
    }

    #[test]
    fn test_sequential_interval_secs_not_blocking_validation() {
        // 间隔配在并行模式/单操作任务上只是无效，不是配置错误：照常通过校验
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                execution_mode: ExecutionMode::Parallel,
                sequential_interval_secs: 60,
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);
        assert!(config.validate(&AllPathsOk).is_ok());

        let mut tasks = HashMap::new();
        tasks.insert(
            "t2".to_string(),
            Task {
                sequential_interval_secs: 60,
                ..valid_task("t2", "0 * * * * *")
            },
        );
        let config = build_config(tasks);
        assert!(config.validate(&AllPathsOk).is_ok());
    }

    #[test]
    fn test_cron_min_interval_secs() {
        // 每 5 分钟一次 → 间隔 300 秒；每天一次 → 86400 秒
        assert_eq!(
            cron_min_interval_secs("0 */5 * * * *", &Timezone::Local),
            Some(300)
        );
        assert_eq!(
            cron_min_interval_secs("0 0 3 * * *", &Timezone::Local),
            Some(86400)
        );
        // 非法表达式返回 None（正式校验会先拦截）
        assert!(cron_min_interval_secs("invalid", &Timezone::Local).is_none());
    }

    #[test]
    fn test_default_timezone_is_local() {
        let toml_str = r#"
[tasks.t1]
name = "t1"
cron = ["0 * * * * *"]

[[tasks.t1.actions]]
path = "ping"
"#;
        let config: TaskConfig = toml::from_str(toml_str).unwrap();
        assert!(matches!(config.timezone, Timezone::Local));
    }

    #[test]
    fn test_action_no_wait_defaults_false() {
        // 未配置 no_wait 时默认为 false（保持等待退出的既有行为）
        let action: Action = toml::from_str(r#"path = "ping""#).unwrap();
        assert!(!action.no_wait);
    }

    #[test]
    fn test_action_debug_defaults_false() {
        // 未配置 debug 时默认为 false：不接管标准流、不落调试文件，行为与之前一致
        let action: Action = toml::from_str(r#"path = "ping""#).unwrap();
        assert!(!action.debug);
    }

    #[test]
    fn test_action_no_wait_can_be_enabled() {
        // 显式配置 no_wait = true 能正确解析
        let toml_str = r#"
[tasks.t1]
name = "t1"
cron = ["0 * * * * *"]

[[tasks.t1.actions]]
path = "notepad.exe"
no_wait = true
"#;
        let config: TaskConfig = toml::from_str(toml_str).unwrap();
        let task = config.tasks.get("t1").unwrap();
        assert!(task.actions[0].no_wait);
    }

    #[test]
    fn test_action_skip_if_running_defaults_false() {
        // 未配置 skip_if_running 时默认为 false（保持重复运行的既有行为）
        let action: Action = toml::from_str(r#"path = "ping""#).unwrap();
        assert!(!action.skip_if_running);
    }

    #[test]
    fn test_action_skip_if_running_can_be_enabled() {
        // 显式配置 skip_if_running = true 能正确解析
        let toml_str = r#"
[tasks.t1]
name = "t1"
cron = ["0 * * * * *"]

[[tasks.t1.actions]]
path = "notepad.exe"
skip_if_running = true
"#;
        let config: TaskConfig = toml::from_str(toml_str).unwrap();
        let task = config.tasks.get("t1").unwrap();
        assert!(task.actions[0].skip_if_running);
    }

    #[test]
    fn test_action_show_window_defaults_false() {
        // 未配置 show_window 时默认为 false（保持无窗口的既有服务行为）
        let action: Action = toml::from_str(r#"path = "notepad.exe""#).unwrap();
        assert!(!action.show_window);
    }

    #[test]
    fn test_action_show_window_can_be_enabled() {
        // 显式配置 show_window = true 能正确解析
        let toml_str = r#"
[tasks.t1]
name = "t1"
cron = ["0 * * * * *"]

[[tasks.t1.actions]]
path = "notepad.exe"
run_as = "admin"
show_window = true
"#;
        let config: TaskConfig = toml::from_str(toml_str).unwrap();
        let task = config.tasks.get("t1").unwrap();
        assert!(task.actions[0].show_window);
    }

    #[test]
    fn test_default_log_config() {
        let default = LogConfig::default();
        assert!(default.console);
        assert!(default.file);
        assert_eq!(default.directory, "logs");
        assert_eq!(default.level, LogLevel::Info);
    }

    #[test]
    fn test_log_level_display() {
        assert_eq!(LogLevel::Trace.to_string(), "trace");
        assert_eq!(LogLevel::Debug.to_string(), "debug");
        assert_eq!(LogLevel::Info.to_string(), "info");
        assert_eq!(LogLevel::Warn.to_string(), "warn");
        assert_eq!(LogLevel::Error.to_string(), "error");
    }

    #[test]
    fn test_timezone_provider_name() {
        assert_eq!(TimezoneProvider::new(Timezone::Local).name(), "local");
        assert_eq!(TimezoneProvider::new(Timezone::Utc).name(), "UTC");
        assert_eq!(
            TimezoneProvider::new(Timezone::Iana("Asia/Shanghai".to_string())).name(),
            "Asia/Shanghai"
        );
    }

    #[test]
    fn test_validate_ok() {
        let mut tasks = HashMap::new();
        tasks.insert("t1".to_string(), valid_task("t1", "0 * * * * *"));
        let config = build_config(tasks);
        assert!(config.validate(&AllPathsOk).is_ok());
    }

    #[test]
    fn test_validate_missing_actions() {
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                actions: vec![],
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);
        assert!(matches!(
            config.validate(&AllPathsOk),
            Err(ConfigValidationError::NoActions(_))
        ));
    }

    #[test]
    fn test_validate_no_triggers() {
        // 两者皆无：任务永远不会执行，属于配置错误
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                cron: vec![],
                boot_delay_secs: None,
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);
        assert!(matches!(
            config.validate(&AllPathsOk),
            Err(ConfigValidationError::NoTriggers(_))
        ));
    }

    #[test]
    fn test_validate_duplicate_task_name_rejected() {
        // 两个不同 key 的任务用同一个 name：开机触发按键登记，只会有一个被登记，
        // 另一个被静默丢弃；投递时按名查找还可能跑到错误的任务上——入口直接拒绝
        let mut tasks = HashMap::new();
        tasks.insert("a".to_string(), valid_task("same", "0 * * * * *"));
        tasks.insert("b".to_string(), {
            let mut task = valid_task("same", "0 * * * * *");
            task.boot_delay_secs = Some(10);
            task
        });
        let config = build_config(tasks);
        assert!(matches!(
            config.validate(&AllPathsOk),
            Err(ConfigValidationError::DuplicateTaskName(ref name)) if name == "same"
        ));
        assert!(matches!(
            config.validate_for_startup(),
            Err(ConfigValidationError::DuplicateTaskName(_))
        ));
    }

    #[test]
    fn test_validate_boot_delay_only_is_valid() {
        // 只有 boot_delay_secs、没有 cron：合法
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                cron: vec![],
                boot_delay_secs: Some(60),
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);
        assert!(config.validate(&AllPathsOk).is_ok());
    }

    #[test]
    fn test_validate_boot_delay_zero_is_valid() {
        // 0 合法：判定为刚开机后立即执行（基准是程序启动，不存在"必然错过"的问题）
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                cron: vec![],
                boot_delay_secs: Some(0),
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);
        assert!(config.validate(&AllPathsOk).is_ok());
    }

    #[test]
    fn test_validate_boot_delay_over_limit() {
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                cron: vec![],
                boot_delay_secs: Some(MAX_BOOT_DELAY_SECS + 1),
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);
        assert!(matches!(
            config.validate(&AllPathsOk),
            Err(ConfigValidationError::InvalidBootDelay(_, _, _))
        ));
    }

    #[test]
    fn test_validate_zero_boot_window_rejected() {
        // 窗口为 0：永远判不出刚开机，与"忘了配"无法区分，直接拒绝
        let mut tasks = HashMap::new();
        tasks.insert("t1".to_string(), valid_task("t1", "0 * * * * *"));
        let mut config = build_config(tasks);
        config.boot_window_secs = 0;
        assert!(matches!(
            config.validate(&AllPathsOk),
            Err(ConfigValidationError::InvalidBootWindow)
        ));
        assert!(matches!(
            config.validate_for_startup(),
            Err(ConfigValidationError::InvalidBootWindow)
        ));
    }

    #[test]
    fn test_boot_window_defaults_to_300() {
        let config: TaskConfig = toml::from_str(MINIMAL_CONFIG).unwrap();
        assert_eq!(config.boot_window_secs, DEFAULT_BOOT_WINDOW_SECS);
        assert_eq!(DEFAULT_BOOT_WINDOW_SECS, 300);
    }

    #[test]
    fn test_log_rotation_defaults_match_historical_hardcoded_values() {
        // 新增字段必须有默认值，且默认值等于收敛前硬编码的 10MB × 10 份：
        // 否则升级后「什么都没改」的老配置会静默改变轮换行为
        let config: TaskConfig = toml::from_str(MINIMAL_CONFIG).unwrap();
        assert_eq!(config.log.max_file_size_mb, 10);
        assert_eq!(config.log.keep_files, 10);
        assert_eq!(
            config.log.max_file_size_mb,
            LogConfig::default().max_file_size_mb
        );
        assert_eq!(config.log.keep_files, LogConfig::default().keep_files);
    }

    #[test]
    fn test_log_rotation_settings_parse_from_config() {
        let toml_str = format!("{MINIMAL_CONFIG}\n[log]\nmax_file_size_mb = 2\nkeep_files = 3\n");
        let config: TaskConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(config.log.max_file_size_mb, 2);
        assert_eq!(config.log.keep_files, 3);
    }

    #[test]
    fn test_log_format_and_event_log_default_to_off_and_text() {
        // 升级友好：老配置没有这两个字段时必须保持历史行为
        //（文本格式、不写系统事件日志）
        let config: TaskConfig = toml::from_str(MINIMAL_CONFIG).unwrap();
        assert_eq!(config.log.format, LogFormat::Text);
        assert_eq!(config.log.event_log, EventLogChannel::Off);
        assert_eq!(LogConfig::default().format, LogFormat::Text);
        assert_eq!(LogConfig::default().event_log, EventLogChannel::Off);
    }

    #[test]
    fn test_log_format_and_event_log_parse_from_config() {
        let toml_str =
            format!("{MINIMAL_CONFIG}\n[log]\nformat = \"json\"\nevent_log = \"warn\"\n");
        let config: TaskConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(config.log.format, LogFormat::Json);
        assert_eq!(config.log.event_log, EventLogChannel::Warn);

        let toml_str =
            format!("{MINIMAL_CONFIG}\n[log]\nformat = \"text\"\nevent_log = \"error\"\n");
        let config: TaskConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(config.log.format, LogFormat::Text);
        assert_eq!(config.log.event_log, EventLogChannel::Error);
    }

    #[test]
    fn test_log_format_and_event_log_reject_unknown_values() {
        // 枚举取值写错时必须报错而不是静默回退默认值：
        // 静默回退会让「我想写 json 结果还是 text」变成一个查不出来的谜
        let bad_format = format!("{MINIMAL_CONFIG}\n[log]\nformat = \"yaml\"\n");
        assert!(toml::from_str::<TaskConfig>(&bad_format).is_err());

        let bad_channel = format!("{MINIMAL_CONFIG}\n[log]\nevent_log = \"verbose\"\n");
        assert!(toml::from_str::<TaskConfig>(&bad_channel).is_err());
    }

    #[test]
    fn test_validate_rejects_zero_log_rotation_settings() {
        // 0 字节阈值 = 每次检查都轮换；0 份保留 = 每次轮换后删光归档。
        // 两者都会让日志静默消失，必须在配置阶段拒绝
        let mut tasks = HashMap::new();
        tasks.insert("t1".to_string(), valid_task("t1", "0 * * * * *"));

        let mut config = build_config(tasks.clone());
        config.log.max_file_size_mb = 0;
        assert!(matches!(
            config.validate_for_startup(),
            Err(ConfigValidationError::InvalidLogSetting(
                "max_file_size_mb",
                _
            ))
        ));

        let mut config = build_config(tasks);
        config.log.keep_files = 0;
        assert!(matches!(
            config.validate_for_startup(),
            Err(ConfigValidationError::InvalidLogSetting("keep_files", _))
        ));
    }

    #[test]
    fn test_boot_trigger_config_parses() {
        // 只有 boot_delay_secs，cron 完全省略；根级窗口可覆盖
        let toml_str = r#"
boot_window_secs = 60

[tasks.warmup]
name = "warmup"
boot_delay_secs = 30

[[tasks.warmup.actions]]
path = "ping"
"#;
        let config: TaskConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.boot_window_secs, 60);
        let task = config.tasks.get("warmup").unwrap();
        assert_eq!(task.boot_delay_secs, Some(30));
        assert!(task.cron.is_empty(), "cron 应可省略");
    }

    #[test]
    fn test_validate_invalid_cron() {
        let mut tasks = HashMap::new();
        tasks.insert("t1".to_string(), valid_task("t1", "not-a-valid-cron"));
        let config = build_config(tasks);
        assert!(matches!(
            config.validate(&AllPathsOk),
            Err(ConfigValidationError::InvalidCronExpression(_, _, _))
        ));
    }

    #[test]
    fn test_validate_action_path_not_found() {
        let mut action = valid_action();
        action.path = "C:\\definitely_not_exists_xyz123.exe".to_string();
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                actions: vec![action],
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);
        assert!(matches!(
            config.validate(&NoPaths),
            Err(ConfigValidationError::ActionPathNotFound(_, _))
        ));
    }

    #[test]
    fn test_validate_working_dir_not_found() {
        // 工作目录不存在是路径类校验，与结构校验分离
        let mut action = valid_action();
        action.working_dir = Some(r"C:\no_such_workdir_xyz".to_string());
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                actions: vec![action],
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);
        assert!(matches!(
            config.validate(&NoPaths),
            Err(ConfigValidationError::WorkingDirNotFound(_, _))
        ));
    }

    #[test]
    fn test_validate_structure_does_not_touch_filesystem() {
        // 结构校验必须与文件系统解耦：路径明显不存在时，结构校验仍应通过，
        // 错误只由 validate_paths 报出（这正是 config 不再依赖 path_resolver 的验证点）
        let mut action = valid_action();
        action.path = r"C:\definitely_not_exists_xyz123.exe".to_string();
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                actions: vec![action],
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);

        assert!(config.validate_structure().is_ok());
        assert!(matches!(
            config.validate_paths(&NoPaths),
            Err(ConfigValidationError::ActionPathNotFound(_, _))
        ));
    }

    /// 路径能力桩：记录调用参数，用于验证 config 把 path/working_dir 原样透传
    struct RecordingPaths {
        expected_path: &'static str,
        expected_working_dir: Option<&'static str>,
    }

    impl PathEnv for RecordingPaths {
        fn resolves_program(&self, path: &str, working_dir: Option<&str>) -> bool {
            assert_eq!(path, self.expected_path, "应透传原始 path");
            assert_eq!(working_dir, self.expected_working_dir, "应透传 working_dir");
            true
        }
        fn dir_exists(&self, dir: &str) -> bool {
            if let Some(working_dir) = self.expected_working_dir {
                assert_eq!(dir, working_dir, "应透传 working_dir");
            }
            true
        }
    }

    #[test]
    fn test_validate_relative_path_passes_working_dir_to_resolver() {
        // 相对路径 + working_dir：校验必须把两者一并交给解析能力（原先靠临时目录验证，
        // 现在注入桩即可断言透传关系，且不再依赖真实文件系统）
        let mut action = valid_action();
        action.path = r"tools\app.exe".to_string();
        action.working_dir = Some(r"C:\apps".to_string());
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                actions: vec![action],
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);

        let env = RecordingPaths {
            expected_path: r"tools\app.exe",
            expected_working_dir: Some(r"C:\apps"),
        };
        assert!(config.validate(&env).is_ok());
    }

    #[test]
    fn test_validate_run_as_unknown_user() {
        let mut action = valid_action();
        action.run_as = Some("admin".to_string());
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                actions: vec![action],
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);
        assert!(matches!(
            config.validate(&AllPathsOk),
            Err(ConfigValidationError::UserNotFound(_, _))
        ));
    }

    /// 构造含单个 run_as action 的配置，可自定义 users 表内容与 concurrency_limit
    fn build_run_as_config(
        user_key: &str,
        user: UserConfig,
        concurrency_limit: usize,
    ) -> TaskConfig {
        let mut action = valid_action();
        action.run_as = Some(user_key.to_string());
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                actions: vec![action],
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let mut config = build_config(tasks);
        config.concurrency_limit = concurrency_limit;
        config.users.insert(user_key.to_string(), user);
        config
    }

    /// 不存在的本地用户夹具：domain="." 走本地 SAM 查询，失败快、不涉及任何真实账户，
    /// 不会因失败登录导致账户锁定
    fn nonexistent_user() -> UserConfig {
        UserConfig {
            username: "rust_task_no_such_user_xyz".to_string(),
            domain: ".".to_string(),
            password: Some("definitely_wrong_password".to_string()),
            password_encrypted: None,
        }
    }

    #[test]
    fn test_validate_zero_concurrency_limit_rejected() {
        // concurrency_limit=0 会构造零许可 Semaphore，acquire().await 永不返回，
        // 所有任务永久挂起——严格校验与启动校验都必须在入口拒绝
        let mut tasks = HashMap::new();
        tasks.insert("t1".to_string(), valid_task("t1", "0 * * * * *"));
        let mut config = build_config(tasks);
        config.concurrency_limit = 0;
        assert!(matches!(
            config.validate(&AllPathsOk),
            Err(ConfigValidationError::InvalidConcurrencyLimit)
        ));
        assert!(matches!(
            config.validate_for_startup(),
            Err(ConfigValidationError::InvalidConcurrencyLimit)
        ));
    }

    #[test]
    fn test_validate_empty_username_rejected() {
        // 用户定义存在但 username 为空白：结构性错误，启动校验直接拒绝
        let config = build_run_as_config(
            "svc",
            UserConfig {
                username: "   ".to_string(),
                domain: ".".to_string(),
                password: Some("x".to_string()),
                password_encrypted: None,
            },
            10,
        );
        assert!(matches!(
            config.validate_for_startup(),
            Err(ConfigValidationError::EmptyUsername(_))
        ));
    }

    #[test]
    fn test_validate_for_startup_skips_credential_logon() {
        // 不存在的用户 + 错误口令：启动/热重载校验只做结构检查，必须通过。
        // 关键语义：该路径不得调用 LogonUserW，否则错误口令会在每次服务启动/热重载时
        // 累积一次失败登录，连续调试即可能触发 AD 账户锁定策略
        let config = build_run_as_config("svc", nonexistent_user(), 10);
        assert!(
            config.validate_for_startup().is_ok(),
            "启动校验不应进行凭据登录验证"
        );
    }

    /// 默认 `validate` 同样不得登录：它是 CI / 部署脚本 / 反复调试的常规入口，
    /// 每次登录都会在域控留记录，错误口令按运行次数累积即可触发锁定策略。
    /// 与启动校验的区别只在「查不查路径」，不在「登不登录」。
    #[test]
    fn test_validate_does_not_logon_by_default() {
        let config = build_run_as_config("svc", nonexistent_user(), 10);
        assert!(
            config.validate(&AllPathsOk).is_ok(),
            "默认 validate 不应进行凭据登录验证"
        );
    }

    /// 口令来源的四种组合判定（结构校验与执行路径共用同一份逻辑）
    #[test]
    fn test_credential_source_variants() {
        let mut user = nonexistent_user();
        assert_eq!(user.credential_source(), CredentialSource::Plaintext);

        user.password = None;
        user.password_encrypted = Some("Zm9v".to_string());
        assert_eq!(user.credential_source(), CredentialSource::Encrypted);

        user.password = Some("x".to_string());
        assert_eq!(user.credential_source(), CredentialSource::Ambiguous);

        user.password = None;
        user.password_encrypted = None;
        assert_eq!(user.credential_source(), CredentialSource::Missing);
    }

    #[test]
    fn test_validate_rejects_missing_credential() {
        // 两个字段都没写：以前是反序列化直接报「missing field `password`」，
        // 现在解析通过、由结构校验给出可操作的中文错误
        let mut user = nonexistent_user();
        user.password = None;
        let config = build_run_as_config("svc", user, 10);
        assert!(matches!(
            config.validate_for_startup(),
            Err(ConfigValidationError::MissingCredential(_))
        ));
    }

    #[test]
    fn test_validate_rejects_ambiguous_credential() {
        // 明文与密文同时存在：无法判断使用者意图，静默选一个都算错
        let mut user = nonexistent_user();
        user.password_encrypted = Some("Zm9v".to_string());
        let config = build_run_as_config("svc", user, 10);
        assert!(matches!(
            config.validate_for_startup(),
            Err(ConfigValidationError::AmbiguousCredential(_))
        ));
    }

    #[test]
    fn test_validate_rejects_invalid_encrypted_base64() {
        // 只查格式（纯计算），不在启动路径上做 DPAPI 解密——换机器后密文解不开
        // 属于运行环境问题，不该让服务起不来
        let mut user = nonexistent_user();
        user.password = None;
        user.password_encrypted = Some("这不是 base64!".to_string());
        let config = build_run_as_config("svc", user, 10);
        assert!(matches!(
            config.validate_for_startup(),
            Err(ConfigValidationError::InvalidEncryptedCredential(_, _))
        ));
    }

    /// 旧配置（只写 `password`）必须仍可解析：新增字段不能破坏向后兼容
    #[test]
    fn test_user_config_plaintext_only_backward_compatible() {
        let user: UserConfig = toml::from_str(
            r#"
username = "administrator"
password = "P@ssw0rd"
"#,
        )
        .expect("旧的纯明文写法应可解析");
        assert_eq!(user.domain, "."); // 域名缺省为本地
        assert_eq!(user.credential_source(), CredentialSource::Plaintext);
        assert_eq!(user.resolve_password().unwrap(), "P@ssw0rd");
    }

    /// 密文写法：解析阶段不做解密，`resolve_password` 才真正走 DPAPI
    #[test]
    fn test_user_config_encrypted_only_resolves_via_dpapi() {
        let cipher = crate::win32::dpapi::protect_to_base64("secret-42").unwrap();
        let user: UserConfig = toml::from_str(&format!(
            r#"
username = "administrator"
password_encrypted = "{}"
"#,
            cipher
        ))
        .expect("密文写法应可解析");

        assert_eq!(user.credential_source(), CredentialSource::Encrypted);
        assert!(
            user.password.is_none(),
            "密文用户的明文槽位必须保持为空，避免误用"
        );
        assert_eq!(user.resolve_password().unwrap(), "secret-42");
    }

    /// 解密失败必须是明确错误，而不是「空口令」之类的静默降级
    #[test]
    fn test_resolve_password_reports_undecryptable_ciphertext() {
        let mut user = nonexistent_user();
        user.password = None;
        // 合法 base64、但不是 DPAPI 密文
        user.password_encrypted = Some("aGVsbG8gd29ybGQ=".to_string());
        let err = user.resolve_password().unwrap_err().to_string();
        assert!(
            err.contains("无法解密"),
            "错误信息应说明解密失败，实际: {err}"
        );
    }

    /// 启动校验不得因路径失效而失败：路径可用性随时间/环境变化（程序被卸载、盘符未挂载、
    /// 服务以 Local System 运行看不到某用户的安装目录），一处失效不应让所有任务停摆。
    /// 失效信息通过 `path_warnings` 以告警形式给出，硬拦截留给显式 `validate` 与任务执行。
    #[test]
    fn test_validate_for_startup_ignores_missing_paths() {
        let mut action = valid_action();
        action.path = r"C:\definitely_not_exists_xyz123.exe".to_string();
        action.working_dir = Some(r"C:\no_such_workdir_xyz".to_string());
        let mut tasks = HashMap::new();
        tasks.insert(
            "t1".to_string(),
            Task {
                actions: vec![action],
                ..valid_task("t1", "0 * * * * *")
            },
        );
        let config = build_config(tasks);

        // 启动校验（不接收 PathEnv，结构上就不碰文件系统）
        assert!(
            config.validate_for_startup().is_ok(),
            "路径不存在不应阻塞服务启动"
        );

        // 同一份配置在软校验里应给出两条告警，供启动日志提示
        let warnings = config.path_warnings(&NoPaths);
        assert_eq!(warnings.len(), 2, "路径与工作目录各一条告警: {warnings:?}");
        assert!(matches!(
            warnings[0],
            ConfigValidationError::ActionPathNotFound(_, _)
        ));
        assert!(matches!(
            warnings[1],
            ConfigValidationError::WorkingDirNotFound(_, _)
        ));

        // 显式 validate 仍然硬失败（管理员主动体检要能查出问题）
        assert!(config.validate(&NoPaths).is_err());
    }

    /// `path_warnings` 只告警不改判定：全部路径可用时返回空清单
    #[test]
    fn test_path_warnings_empty_when_paths_resolve() {
        let mut tasks = HashMap::new();
        tasks.insert("t1".to_string(), valid_task("t1", "0 * * * * *"));
        let config = build_config(tasks);
        assert!(config.path_warnings(&AllPathsOk).is_empty());
    }

    #[test]
    fn test_validate_strict_rejects_bad_credentials() {
        // 只有显式要求校验凭据时（`validate --verify-credentials`）才真实登录：
        // 不存在的用户/错误口令返回 UserNotExist。默认 `validate` 不做登录，
        // 对应 `test_validate_does_not_logon_by_default`
        let config = build_run_as_config("svc", nonexistent_user(), 10);
        assert!(matches!(
            config.validate_with_credentials(&AllPathsOk),
            Err(ConfigValidationError::UserNotExist(_, _))
        ));
    }

    #[test]
    fn test_enabled_tasks_filter() {
        let mut tasks = HashMap::new();
        tasks.insert("a".to_string(), valid_task("a", "0 * * * * *"));
        let mut disabled = valid_task("b", "0 * * * * *");
        disabled.enabled = false;
        tasks.insert("b".to_string(), disabled);
        let config = build_config(tasks);

        assert_eq!(config.task_count(), 2);
        assert_eq!(config.enabled_task_count(), 1);
        assert_eq!(config.enabled_tasks().len(), 1);
    }

    /// 配置枚举 → `log` 级别：CLI 未指定 `--log-level` 时，全局日志器就靠这条映射，
    /// 五个级别逐一覆盖（此前这条断言住在 main.rs，随入口收薄迁回实现所在处）。
    #[test]
    fn test_log_level_maps_to_log_crate_level() {
        assert_eq!(log::Level::from(&LogLevel::Trace), log::Level::Trace);
        assert_eq!(log::Level::from(&LogLevel::Debug), log::Level::Debug);
        assert_eq!(log::Level::from(&LogLevel::Info), log::Level::Info);
        assert_eq!(log::Level::from(&LogLevel::Warn), log::Level::Warn);
        assert_eq!(log::Level::from(&LogLevel::Error), log::Level::Error);
    }
}
