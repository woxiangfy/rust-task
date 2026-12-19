//! 命令行入口与运行参数：clap 的 CLI 定义、参数解析，以及 `start` 命令与 Windows
//! 服务两种形态共用的 [`Args`]。
//!
//! 独立于 `config` 的理由（Stage 1 拆分）：`Args` 是**进程启动参数**，不属于任务
//! 配置文件；原先它住在 `config.rs` 里，且日志级别用配置枚举 `LogLevel` 承载，
//! 导致服务启动路径出现 `Level → LogLevel → Level` 的无意义往返。此处直接持有
//! [`log::Level`]。
//!
//! Stage 4 又把 clap 的结构定义（[`Cli`] / [`Commands`] / [`ServerCommand`]）从
//! `main.rs` 搬来：`main.rs` 只保留一行入口调用，CLI 的解析规则因此可以单测。

use crate::config::{EventLogChannel, LogFormat, TaskConfig};
use crate::logger::{LevelOrigin, LogRotation, LoggerConfig};
use clap::{Parser, Subcommand};
use log::Level;

/// 调度器 / 服务的运行参数
#[derive(Debug, Clone)]
pub struct Args {
    /// 配置文件路径（默认 `tasks.toml`）
    pub config: String,
    /// 是否输出到控制台（服务模式默认 false）
    pub console: bool,
    /// 是否记录到日志文件
    pub log_file: bool,
    /// 日志目录路径
    pub log_dir: String,
    /// 日志级别（已是 `log` 的原生类型，无需再转换）
    pub log_level: Level,
    /// 日志文件轮换参数（大小阈值 + 归档保留数，来自配置文件 `[log]`）
    pub log_rotation: LogRotation,
    /// 行格式（来自配置文件 `[log] format`，无命令行开关）
    pub log_format: LogFormat,
    /// 事件日志通道阈值（来自配置文件 `[log] event_log`）
    pub log_event_log: EventLogChannel,
    /// 级别是否由命令行 `--log-level` 显式指定：指定后配置文件的 `[log] level`
    /// 不再参与热重载（命令行优先于配置文件，不能让热重载把手敲的开关关掉）
    pub log_level_from_cli: bool,
}

impl Args {
    pub const DEFAULT_CONFIG: &str = "tasks.toml";
    pub const DEFAULT_LOG_LEVEL: Level = Level::Info;

    /// 服务模式默认值：无控制台、写文件日志
    pub fn default_for_service() -> Self {
        Self {
            config: Self::DEFAULT_CONFIG.to_string(),
            console: false,
            log_file: true,
            log_dir: "logs".to_string(),
            log_level: Self::DEFAULT_LOG_LEVEL,
            log_rotation: LogRotation::DEFAULT,
            log_format: LogFormat::Text,
            log_event_log: EventLogChannel::Off,
            log_level_from_cli: false,
        }
    }

    /// 装配日志器所需的运行参数（四个字段同源，避免调用点拼装出错）
    pub fn logger_config(&self) -> LoggerConfig {
        LoggerConfig {
            enable_console: self.console,
            enable_file: self.log_file,
            directory: self.log_dir.clone(),
            max_file_size: self.log_rotation.max_file_size,
            max_files: self.log_rotation.max_files,
            format: self.log_format,
            ..LoggerConfig::default()
        }
    }

    /// 级别来源：决定热重载能否改写级别
    pub fn level_origin(&self) -> LevelOrigin {
        if self.log_level_from_cli {
            LevelOrigin::Cli
        } else {
            LevelOrigin::Config
        }
    }

    /// 统一解析 `start` 与服务两种入口的运行参数。
    ///
    /// 日志级别、控制台、文件日志未在命令行指定时取配置文件值；`log_dir` 无论
    /// 来自命令行还是配置，一律经 [`absolute_under_exe`] 展开为绝对路径。
    /// 此前只有服务路径做这一步，`start --log-dir <相对路径>` 按进程 cwd 落点；
    /// 统一后 `start` 也以 exe 目录为基准（绝对路径不受影响）。
    pub fn resolve(
        config: String,
        console: Option<&String>,
        log_file: Option<&String>,
        log_dir: Option<&String>,
        log_level: Option<&String>,
        task_config: &TaskConfig,
    ) -> anyhow::Result<Self> {
        // 先记下「级别是否来自命令行」，随后的 `let log_level` 会把同名参数遮蔽成 Level
        let log_level_from_cli = log_level.is_some();
        let log_level = log_level
            .map(|s| parse_log_level(s))
            .unwrap_or_else(|| Level::from(&task_config.log.level));
        let enable_console = resolve_bool_option(console, task_config.log.console, "--console")?;
        let enable_file = resolve_bool_option(log_file, task_config.log.file, "--log-file")?;
        let log_dir = absolute_under_exe(
            log_dir
                .map(String::as_str)
                .unwrap_or(task_config.log.directory.as_str()),
        );

        Ok(Self {
            config,
            console: enable_console,
            log_file: enable_file,
            log_dir,
            log_level,
            // 轮换参数没有命令行开关：它属于「这台机器的日志策略」，
            // 应该在配置文件里定好，而不是每次启动手敲
            log_rotation: LogRotation::from_mb(
                task_config.log.max_file_size_mb,
                task_config.log.keep_files,
            ),
            log_format: task_config.log.format,
            log_event_log: task_config.log.event_log,
            log_level_from_cli,
        })
    }
}

impl Default for Args {
    fn default() -> Self {
        Self {
            config: Self::DEFAULT_CONFIG.to_string(),
            console: true,
            log_file: true,
            log_dir: "logs".to_string(),
            log_level: Self::DEFAULT_LOG_LEVEL,
            log_rotation: LogRotation::DEFAULT,
            log_format: LogFormat::Text,
            log_event_log: EventLogChannel::Off,
            log_level_from_cli: false,
        }
    }
}

/// 命令行接口
#[derive(Parser)]
#[command(
    name = "rust-task",
    version,
    about = "Windows定时任务调度服务",
    long_about = "一个基于Rust开发的Windows定时任务服务，通过TOML配置文件管理定时任务，支持Cron表达式、并行/串行执行模式和超时控制。"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// 作为系统服务运行（内部参数，用于服务管理器）
    #[arg(long, hide = true)]
    pub run_as_service: bool,

    /// 配置文件路径（服务模式）
    #[arg(short, long, hide = true)]
    pub config: Option<String>,

    /// 是否输出到控制台（服务模式）
    #[arg(long, hide = true)]
    pub console: Option<String>,

    /// 是否记录到日志文件（服务模式）
    #[arg(long, hide = true)]
    pub log_file: Option<String>,

    /// 日志目录路径（服务模式）
    #[arg(short, long, hide = true)]
    pub log_dir: Option<String>,

    /// 日志级别（服务模式）
    #[arg(short = 'v', long, hide = true)]
    pub log_level: Option<String>,
}

/// 用户可用的子命令
#[derive(Subcommand)]
pub enum Commands {
    /// 启动调度服务
    Start {
        /// 配置文件路径
        #[arg(short, long, default_value = "tasks.toml")]
        config: String,

        /// 是否输出到控制台（true/false，覆盖配置文件）
        #[arg(long)]
        console: Option<String>,

        /// 是否记录到日志文件（true/false，覆盖配置文件）
        #[arg(long)]
        log_file: Option<String>,

        /// 日志目录路径（覆盖配置文件）
        #[arg(short, long)]
        log_dir: Option<String>,

        /// 日志级别: trace, debug, info, warn, error（覆盖配置文件）
        #[arg(short = 'v', long)]
        log_level: Option<String>,

        /// 是否验证配置但不启动
        #[arg(short, long)]
        dry_run: bool,
    },

    /// 验证配置文件
    Validate {
        /// 配置文件路径
        #[arg(short, long, default_value = "tasks.toml")]
        config: String,

        /// 真实登录验证 [users] 中的凭据（每个用户一次真实登录）
        ///
        /// 默认**不登录**：validate 常被放进 CI / 部署脚本 / 反复调试，默认登录会让
        /// 错误口令按运行次数累积失败记录，可能触发 AD 账户锁定策略。
        /// 只有确实要确认「口令现在还能用」时才加此开关。
        #[arg(long)]
        verify_credentials: bool,
    },

    /// 用户凭据工具
    User {
        #[command(subcommand)]
        command: UserCommand,
    },

    /// 显示任务信息
    Info {
        /// 配置文件路径
        #[arg(short, long, default_value = "tasks.toml")]
        config: String,
    },

    /// 列出所有任务
    List {
        /// 配置文件路径
        #[arg(short, long, default_value = "tasks.toml")]
        config: String,

        /// 只显示启用的任务
        #[arg(short, long)]
        enabled_only: bool,
    },

    /// 管理系统服务
    Server {
        #[command(subcommand)]
        command: ServerCommand,
    },
}

/// 用户凭据子命令
#[derive(Subcommand)]
pub enum UserCommand {
    /// 用 DPAPI 加密口令，输出可写入 password_encrypted 的 base64 密文
    ///
    /// 口令从**标准输入**读取（避免明文进入命令行历史与进程列表）：
    ///
    /// ```text
    /// echo -n 'P@ssw0rd' | rust-task user encrypt
    /// ```
    ///
    /// 密文绑定本机（机器范围），服务以 Local System 运行也能解开；
    /// 换机器或重装系统后失效，需重新生成。
    Encrypt,
}

/// 服务管理子命令
#[derive(Subcommand)]
pub enum ServerCommand {
    /// 安装服务
    Install {
        /// 配置文件路径（默认 tasks.toml）
        #[arg(short, long)]
        config: Option<String>,

        /// 启动类型: auto（默认，开机自动启动）、delayed（自动延迟启动）、
        /// manual（手动）、disabled（禁用）
        ///
        /// delayed 适合「开机就抢磁盘」的任务：SCM 会在登录后约 2 分钟才拉起服务，
        /// 让系统服务与桌面启动先跑完。
        #[arg(long, value_name = "TYPE", default_value = "auto")]
        start_type: String,
    },

    /// 卸载服务
    Uninstall,

    /// 启动服务
    Start,

    /// 停止服务
    Stop,

    /// 重启服务
    Restart,

    /// 查看服务状态
    Status,
}

/// 把 CLI 上的日志级别字符串转成 `log::Level`，无法识别时回退 `Info`。
pub fn parse_log_level(level_str: &str) -> Level {
    match level_str.to_lowercase().as_str() {
        "trace" => Level::Trace,
        "debug" => Level::Debug,
        "info" => Level::Info,
        "warn" => Level::Warn,
        "error" => Level::Error,
        _ => Level::Info,
    }
}

/// 解析布尔值，无效值返回 None 由调用方报错
pub fn parse_bool(bool_str: &str) -> Option<bool> {
    match bool_str.to_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// 解析命令行布尔选项，未指定时使用配置默认值，无效值直接报错
pub fn resolve_bool_option(
    cli_value: Option<&String>,
    config_default: bool,
    option_name: &str,
) -> anyhow::Result<bool> {
    match cli_value {
        Some(s) => parse_bool(s)
            .ok_or_else(|| anyhow::anyhow!("无效的{}值: '{}'，可选值: true/false", option_name, s)),
        None => Ok(config_default),
    }
}

/// 当前可执行文件所在目录。`current_exe()` 的 `parent()` 推导只在这里做，
/// 服务注册、UI 配置探测与相对路径展开共用同一份。
pub fn exe_dir() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.parent().map(std::path::Path::to_path_buf)
}

/// 把相对路径按**可执行文件所在目录**转成绝对路径，绝对路径原样返回。
///
/// 服务运行时工作目录是 `C:\Windows\System32`，服务管理器注册的命令行里若带相对
/// 路径，必须在注册时就展开成绝对路径，否则运行时找不到配置文件/日志目录。
pub fn absolute_under_exe(raw: &str) -> String {
    let path = std::path::Path::new(raw);
    if path.is_absolute() {
        return raw.to_string();
    }
    exe_dir()
        .map(|dir| dir.join(path).to_string_lossy().to_string())
        .unwrap_or_else(|| raw.to_string())
}

impl Cli {
    /// 解析进程命令行参数（封装 clap，调用方无需依赖 clap 的类型）
    pub fn from_env() -> Self {
        Self::parse()
    }

    /// 服务模式的运行参数：配置路径由调用方先行解析（需绝对路径才能读文件），
    /// 其余项与 `start` 共用 [`Args::resolve`]。
    pub fn service_args(
        &self,
        config_path: &str,
        task_config: &TaskConfig,
    ) -> anyhow::Result<Args> {
        Args::resolve(
            config_path.to_string(),
            self.console.as_ref(),
            self.log_file.as_ref(),
            self.log_dir.as_ref(),
            self.log_level.as_ref(),
            task_config,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_args_are_console_and_file() {
        let args = Args::default();
        assert_eq!(args.config, "tasks.toml");
        assert!(args.console);
        assert!(args.log_file);
        assert_eq!(args.log_dir, "logs");
        assert_eq!(args.log_level, Level::Info);
        // 轮换参数跟随配置默认值（10MB × 10 份），不因「没写 [log]」而不同
        assert_eq!(args.log_rotation, LogRotation::DEFAULT);
    }

    #[test]
    fn test_server_install_start_type_defaults_to_auto() {
        // 不指定 --start-type 时必须保持历史行为（自动启动），
        // 否则升级后重装服务会把「开机自启」悄悄变成「手动」
        let cli = Cli::try_parse_from(["rust-task", "server", "install"]).unwrap();
        match cli.command {
            Some(Commands::Server {
                command: ServerCommand::Install { start_type, .. },
            }) => assert_eq!(start_type, "auto"),
            _ => panic!("应解析为 server install 子命令"),
        }
    }

    #[test]
    fn test_server_install_accepts_start_type() {
        let cli = Cli::try_parse_from([
            "rust-task",
            "server",
            "install",
            "--start-type",
            "delayed",
            "-c",
            "conf/tasks.toml",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Server {
                command:
                    ServerCommand::Install {
                        config, start_type, ..
                    },
            }) => {
                assert_eq!(start_type, "delayed");
                assert_eq!(config.as_deref(), Some("conf/tasks.toml"));
            }
            _ => panic!("应解析为 server install 子命令"),
        }
    }

    #[test]
    fn test_service_args_disable_console() {
        // 服务运行在 Session 0，控制台输出无人可见，默认必须关闭
        let args = Args::default_for_service();
        assert!(!args.console);
        assert!(args.log_file);
        assert_eq!(args.log_level, Level::Info);
    }

    #[test]
    fn test_validate_verify_credentials_defaults_off() {
        // 默认不登录：这是 P0-3 的核心语义，必须由测试固化，不能被后续改动悄悄翻掉
        let cli = Cli::try_parse_from(["rust-task", "validate"]).unwrap();
        match cli.command {
            Some(Commands::Validate {
                verify_credentials, ..
            }) => assert!(!verify_credentials, "默认必须为 false"),
            _ => panic!("应解析为 validate 子命令"),
        }
    }

    #[test]
    fn test_validate_accepts_verify_credentials_flag() {
        let cli = Cli::try_parse_from([
            "rust-task",
            "validate",
            "--verify-credentials",
            "-c",
            "custom.toml",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Validate {
                config,
                verify_credentials,
            }) => {
                assert!(verify_credentials);
                assert_eq!(config, "custom.toml");
            }
            _ => panic!("应解析为 validate 子命令"),
        }
    }

    #[test]
    fn test_user_encrypt_subcommand_parses() {
        let cli = Cli::try_parse_from(["rust-task", "user", "encrypt"]).unwrap();
        match cli.command {
            Some(Commands::User {
                command: UserCommand::Encrypt,
            }) => {}
            _ => panic!("应解析为 user encrypt 子命令"),
        }
    }

    #[test]
    fn test_parse_log_level() {
        assert_eq!(parse_log_level("trace"), Level::Trace);
        assert_eq!(parse_log_level("DEBUG"), Level::Debug);
        assert_eq!(parse_log_level("info"), Level::Info);
        assert_eq!(parse_log_level("warn"), Level::Warn);
        assert_eq!(parse_log_level("error"), Level::Error);
        // 未知值回退到 Info
        assert_eq!(parse_log_level("unknown"), Level::Info);
    }

    #[test]
    fn test_parse_bool() {
        assert_eq!(parse_bool("true"), Some(true));
        assert_eq!(parse_bool("false"), Some(false));
        assert_eq!(parse_bool("1"), Some(true));
        assert_eq!(parse_bool("0"), Some(false));
        assert_eq!(parse_bool("yes"), Some(true));
        assert_eq!(parse_bool("no"), Some(false));
        assert_eq!(parse_bool("on"), Some(true));
        assert_eq!(parse_bool("off"), Some(false));
        // 无效值返回 None，由调用方报错
        assert_eq!(parse_bool("garbage"), None);
        assert_eq!(parse_bool(""), None);
    }

    #[test]
    fn test_resolve_bool_option() {
        // 未指定时使用配置默认值
        assert!(resolve_bool_option(None, true, "--console").unwrap());
        assert!(!resolve_bool_option(None, false, "--log-file").unwrap());
        // 指定有效值时以命令行优先
        assert!(!resolve_bool_option(Some(&"false".to_string()), true, "--console").unwrap());
        // 无效值报错
        assert!(resolve_bool_option(Some(&"garbage".to_string()), true, "--console").is_err());
    }

    #[test]
    fn test_absolute_under_exe_keeps_absolute_and_expands_relative() {
        // 绝对路径原样返回
        let abs = if cfg!(windows) {
            r"C:\Windows\tasks.toml"
        } else {
            "/etc/tasks.toml"
        };
        assert_eq!(absolute_under_exe(abs), abs);

        // 相对路径必须变成绝对路径（服务运行时 cwd 是 System32，不能依赖它）
        let expanded = absolute_under_exe("tasks.toml");
        assert!(
            std::path::Path::new(&expanded).is_absolute(),
            "相对路径应展开为绝对路径，实际: {expanded}"
        );
        assert!(expanded.ends_with("tasks.toml"));
    }

    /// 解析一个最小的合法配置（仅用默认值，不碰文件系统）
    fn sample_config() -> TaskConfig {
        toml::from_str(
            r#"
[log]
console = false
file = false
directory = "cfg-logs"
level = "debug"

[tasks.t]
name = "t"
cron = ["0 * * * * *"]

[[tasks.t.actions]]
path = "cmd"
"#,
        )
        .expect("示例配置应能解析")
    }

    #[test]
    fn test_service_args_take_defaults_from_config() {
        // 命令行未指定时，控制台/文件/日志目录/级别全部取配置文件
        let cli = Cli::parse_from(["rust-task", "--run-as-service"]);
        let args = cli
            .service_args(r"C:\app\tasks.toml", &sample_config())
            .unwrap();

        assert_eq!(args.config, r"C:\app\tasks.toml");
        assert!(!args.console);
        assert!(!args.log_file);
        assert_eq!(args.log_level, Level::Debug);
        assert!(
            std::path::Path::new(&args.log_dir).is_absolute(),
            "日志目录同样需展开为绝对路径，实际: {}",
            args.log_dir
        );
    }

    #[test]
    fn test_service_args_cli_overrides_config() {
        let cli = Cli::parse_from([
            "rust-task",
            "--run-as-service",
            "--console",
            "yes",
            "--log-file",
            "no",
            "--log-level",
            "warn",
        ]);
        let args = cli
            .service_args(r"C:\app\tasks.toml", &sample_config())
            .unwrap();

        assert!(args.console);
        assert!(!args.log_file);
        assert_eq!(args.log_level, Level::Warn);
    }

    #[test]
    fn test_service_args_reject_invalid_bool() {
        let cli = Cli::parse_from(["rust-task", "--run-as-service", "--console", "maybe"]);
        let err = cli
            .service_args(r"C:\app\tasks.toml", &sample_config())
            .expect_err("无效布尔值应报错");
        assert!(err.to_string().contains("--console"));
    }

    #[test]
    fn test_resolve_expands_relative_log_dir_from_cli() {
        // 统一后 `start --log-dir <相对路径>` 也以 exe 目录为基准展开
        let args = Args::resolve(
            "tasks.toml".to_string(),
            None,
            None,
            Some(&"cli-logs".to_string()),
            None,
            &sample_config(),
        )
        .unwrap();
        let expected = exe_dir()
            .expect("测试进程应能取到 exe 目录")
            .join("cli-logs");
        assert_eq!(
            std::path::PathBuf::from(&args.log_dir),
            expected,
            "命令行给出的相对日志目录应落在 exe 目录之下"
        );
    }

    #[test]
    fn test_resolve_keeps_absolute_log_dir() {
        // 绝对日志目录不受 exe 目录展开影响
        let abs = if cfg!(windows) {
            r"C:\logs"
        } else {
            "/var/log"
        };
        let args = Args::resolve(
            "tasks.toml".to_string(),
            None,
            None,
            Some(&abs.to_string()),
            None,
            &sample_config(),
        )
        .unwrap();
        assert_eq!(args.log_dir, abs);
    }

    #[test]
    fn test_resolve_rejects_invalid_log_file() {
        let err = Args::resolve(
            "tasks.toml".to_string(),
            None,
            Some(&"garbage".to_string()),
            None,
            None,
            &sample_config(),
        )
        .expect_err("无效的文件日志开关应报错");
        assert!(err.to_string().contains("--log-file"));
    }
}
