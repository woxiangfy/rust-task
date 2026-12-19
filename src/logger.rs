//! 统一日志模块：单一写者、单一行格式、单一级别过滤。
//!
//! 所有输出（`log::info!` 等标准宏与 [`TaskLogger`] 的结构化记录）都经过同一个
//! 格式化与写入路径，保证文件/控制台里每一行的形态完全一致：
//!
//! ```text
//! 2026-10-25 01:16:51.123 INFO  [ACTION_END] 任务: 签到 | 程序: trae 签到 | 状态: FAILED
//! └──────── 时间戳（毫秒）──┘ └级别┘ └──────────── 消息体 ────────────┘
//! ```
//!
//! - 时间戳精确到毫秒，**不带中括号**，行首可直接按空白列切分；
//! - 级别列固定 5 字符宽（`INFO ` / `WARN ` / `ERROR` / `DEBUG`），消息体起点对齐；
//! - 结构化事件用 `[TASK_START]` 一类的标签打头，便于 `grep` 单条链路。
//!
//! 级别使用约定（判据是「谁会读这条日志」）：
//!
//! | 级别  | 用途 |
//! |-------|------|
//! | ERROR | 需要人介入的结论：任务/操作失败、配置错误、重载失败 |
//! | WARN  | 可继续但需留意：超时、跳过、配置隐患、保持旧配置 |
//! | INFO  | 使用者关心的「发生了什么」：任务与操作的起止、调度器启停、配置重载 |
//! | DEBUG | 排障用的「怎么做到的」：令牌/会话准备、命令行、PID、终止与清理细节、轮询等待 |
//! | TRACE | 逐项细节：候选目录全量列表、进程 PID 快照、逐任务下次执行时刻 |
//!
//! 判断标准：**INFO 一行只讲一件事，且是用户看日志时想先看到的结论**；
//! 一切「为了完成这件事而做的中间步骤」（准备令牌、拼命令行、关句柄、数进程）
//! 都属于 DEBUG。

use chrono::{DateTime, Local, SecondsFormat};
use log::{Level, LevelFilter};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write as IoWrite;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// 统一时间戳格式：本地时间 + 毫秒。毫秒用于区分同一秒内密集发生的事件
/// （任务起止与操作起止常落在同一秒），秒级精度无法排序。
const TIMESTAMP_FORMAT: &str = "%Y-%m-%d %H:%M:%S%.3f";

/// 级别列固定宽度：最长为 `ERROR`/`DEBUG`/`TRACE`（5 字符），
/// 不足补空格使消息体列在所有级别下对齐。
const LEVEL_WIDTH: usize = 5;

/// 日志行格式（配置 `[log] format`）。
///
/// `Text` 是给人读的（默认，沿用历史格式）；`Json` 每行一个 JSON 对象，
/// 供日志采集器（fluent-bit / Filebeat / jq）直接解析——行内不再有需要
/// 用正则拆的列，字段名即为契约。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// `2026-12-05 20:38:39.123 INFO  [TASK_END] ...`
    #[default]
    Text,
    /// `{"ts":"...","level":"INFO","event":"TASK_END","msg":"..."}`
    Json,
}

/// Windows 事件日志通道阈值（配置 `[log] event_log`）。
///
/// 服务形态没有控制台、日志文件也可能打不开，事件日志是管理员唯一一定会看的地方。
/// 但它是全系统共享的资源，`info` 会让每分钟运行的任务把 Application 日志冲垮，
/// 因此默认 `off`，由使用者显式开启到需要的最低级别。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EventLogChannel {
    /// 关闭（默认）
    #[default]
    Off,
    /// 仅错误
    Error,
    /// 警告及以上
    Warn,
    /// 信息及以上（慎用：任务起止也是 INFO）
    Info,
}

impl EventLogChannel {
    /// 映射为 `log` 的级别阈值；`Off` 为 `None`。
    ///
    /// 复用 `LevelFilter` 而不是自定义比较：`level <= filter` 的语义与
    /// 控制台/文件过滤完全一致，不会出现「同一级别两个通道判断不同」的偏差。
    pub fn level_filter(self) -> Option<LevelFilter> {
        match self {
            Self::Off => None,
            Self::Error => Some(LevelFilter::Error),
            Self::Warn => Some(LevelFilter::Warn),
            Self::Info => Some(LevelFilter::Info),
        }
    }
}

/// 日志级别的来源（决定热重载时能否改写级别）。
///
/// 命令行参数优先于配置文件：`start --log-level debug` 之后，配置文件里把
/// `level` 改成 `info` 不应把这个调试开关悄悄关掉——热重载要据此拒绝改写。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelOrigin {
    /// 来自配置文件 `[log] level`（可热重载）
    Config,
    /// 来自命令行 `--log-level`（进程内锁定，热重载忽略配置变更）
    Cli,
}

/// 文件轮换参数（对应配置 `[log] max_file_size_mb` / `[log] keep_files`）。
///
/// 单独成类型而不是两个裸参数：`init_logger(level, console, file, dir, size, keep)`
/// 里两个数字相邻，调用点极易写反，而「阈值/保留数」写反的后果是日志被悄悄删光。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogRotation {
    /// 单文件大小阈值（字节）
    pub max_file_size: u64,
    /// 归档保留数量（不含当前写入文件）
    pub max_files: usize,
}

impl LogRotation {
    /// 默认 10MB × 保留 10 份（与配置文件默认值、历史行为一致）
    pub const DEFAULT: Self = Self {
        max_file_size: 10 * 1024 * 1024,
        max_files: 10,
    };

    /// 由 MB 与份数构造，便于配置层直接传值
    pub fn from_mb(max_file_size_mb: u64, max_files: usize) -> Self {
        Self {
            max_file_size: max_file_size_mb.saturating_mul(1024 * 1024),
            max_files,
        }
    }
}

impl Default for LogRotation {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// 运行时日志配置（与 `crate::config::LogConfig` 区分：后者是配置文件 `[log]` 段，
/// 本结构是日志器运行参数，额外含文件前缀/大小/保留数量等运行态字段）
#[derive(Debug, Clone)]
pub struct LoggerConfig {
    /// 是否输出到控制台
    pub enable_console: bool,
    /// 是否记录到文件
    pub enable_file: bool,
    /// 日志目录
    pub directory: String,
    /// 日志文件名前缀
    pub file_prefix: String,
    /// 单个日志文件最大大小（字节），默认10MB
    pub max_file_size: u64,
    /// 保留的日志文件数量
    pub max_files: usize,
    /// 行格式（text / json）
    pub format: LogFormat,
}

impl Default for LoggerConfig {
    fn default() -> Self {
        Self {
            enable_console: true,
            enable_file: true,
            directory: "logs".to_string(),
            file_prefix: "rust_task".to_string(),
            max_file_size: LogRotation::DEFAULT.max_file_size,
            max_files: LogRotation::DEFAULT.max_files,
            format: LogFormat::Text,
        }
    }
}

impl LoggerConfig {
    /// 一次性命令行命令（validate / info / list）用：只打控制台、不落盘。
    ///
    /// 这些命令的输出是「给人看的即时结论」，写进服务日志目录只会在
    /// 每次调试时平白多出几行与任务无关的记录。
    pub fn console_only() -> Self {
        Self {
            enable_console: true,
            enable_file: false,
            ..Self::default()
        }
    }
}

/// 共享的内部状态（TaskLogger 为轻量克隆包装，内部数据唯一）
struct LoggerInner {
    config: LoggerConfig,
    /// 外层 Option 表示是否启用文件日志；内层 Option 持有当前句柄，
    /// None 表示句柄已关闭待重建（外部删除/写失败恢复时先关后建）。
    log_file: Option<Mutex<Option<File>>>,
    /// 上次日志轮换检查时间，用于限流（至少间隔5分钟）
    last_rotation_check: Mutex<Option<Instant>>,
    /// 日志级别过滤
    max_level: Mutex<LevelFilter>,
    /// 事件日志通道阈值（`None` = 关闭）。放在锁里而不是 `config` 里，是为了
    /// 支持热重载——它和级别一样是「运行时开关」，不是进程级资源
    event_log_level: Mutex<Option<LevelFilter>>,
    /// 级别是否由命令行锁定（锁定时配置里的 `[log] level` 不参与热重载）
    level_locked: std::sync::atomic::AtomicBool,
}

/// 任务日志记录器
///
/// 同时实现 `log::Log`，作为全局唯一的日志写者：
/// 结构化任务记录（log_task_* / log_server_*）与 `log::info!` 等标准宏
/// 均通过同一个文件句柄输出，避免双写者、双格式、双句柄的问题。
#[derive(Clone)]
pub struct TaskLogger {
    inner: Arc<LoggerInner>,
}

impl TaskLogger {
    /// 使用自定义配置创建日志记录器
    pub fn new_with_config(config: LoggerConfig) -> anyhow::Result<Self> {
        let file = if config.enable_file {
            fs::create_dir_all(&config.directory)?;
            let log_path = Self::get_current_log_path(&config);
            Some(Mutex::new(Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log_path)?,
            )))
        } else {
            None
        };

        Ok(Self {
            inner: Arc::new(LoggerInner {
                config,
                log_file: file,
                last_rotation_check: Mutex::new(None),
                max_level: Mutex::new(LevelFilter::Info),
                event_log_level: Mutex::new(None),
                level_locked: std::sync::atomic::AtomicBool::new(false),
            }),
        })
    }

    /// 标记「级别来自命令行」：此后配置文件里的 `[log] level` 变更不再生效。
    /// 只在初始化阶段调用一次。
    pub fn mark_level_from_cli(&self) {
        self.inner
            .level_locked
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// 设置日志级别
    pub fn set_max_level(&self, level: LevelFilter) {
        // 锁中毒（持锁线程曾 panic）时放弃本次设置，避免日志热路径连锁 panic
        if let Ok(mut guard) = self.inner.max_level.lock() {
            *guard = level;
        }
    }

    /// 当前生效的级别阈值（热重载要在切换前决定「这条通知本身能不能被看到」）
    pub fn current_max_level(&self) -> LevelFilter {
        match self.inner.max_level.lock() {
            Ok(guard) => *guard,
            Err(_) => LevelFilter::Trace,
        }
    }

    /// 级别是否被命令行锁定（热重载据此决定「改还是只提示」）
    pub fn level_locked_by_cli(&self) -> bool {
        self.inner
            .level_locked
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 按配置文件的新级别切换（热重载入口）。
    ///
    /// 返回 `false` 表示级别由命令行锁定、本次变更被忽略——调用方据此提示用户，
    /// 而不是让「改完配置没反应」成为一个无从排查的谜。
    pub fn apply_config_level(&self, level: Level) -> bool {
        if self
            .inner
            .level_locked
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return false;
        }
        let filter = level.to_level_filter();
        self.set_max_level(filter);
        // 全局上限也必须同步：`log` 宏在进入写者之前就按全局上限丢弃记录，
        // 只改内部过滤会让 debug!/trace! 根本到不了这里
        log::set_max_level(filter);
        true
    }

    /// 设置事件日志通道阈值（`None` = 关闭）。运行时可调，热重载直接复用。
    pub fn set_event_log_level(&self, filter: Option<LevelFilter>) {
        if let Ok(mut guard) = self.inner.event_log_level.lock() {
            *guard = filter;
        }
    }

    /// 日志目录：调试输出等附属文件与之同级，便于随日志一起归档/清理
    pub fn log_directory(&self) -> &str {
        &self.inner.config.directory
    }

    /// 获取当前日志文件路径
    fn get_current_log_path(config: &LoggerConfig) -> PathBuf {
        PathBuf::from(&config.directory).join(format!("{}.log", config.file_prefix))
    }

    /// 重新打开当前日志文件（文件被外部删除或句柄失效时的恢复手段）。
    ///
    /// Windows 语义：外部 `DeleteFile` 成功后文件进入 pending-delete 状态——旧句柄仍可写，
    /// 但同名文件在旧句柄关闭前既不能打开也不能重建（ERROR_ACCESS_DENIED）。
    /// 因此必须先关闭旧句柄（置 None，drop 立即触发 CloseHandle 完成删除），再建目录、开新文件。
    /// 注意：调用方不得在持有文件锁期间经由 `log` 宏记录日志（宏会重入同一把锁）。
    fn reopen_file(&self) -> std::io::Result<()> {
        if let Some(log_file) = &self.inner.log_file {
            let mut guard = log_file.lock().unwrap_or_else(|e| e.into_inner());
            // 先取走并 drop 旧句柄，释放 pending-delete 占用的文件名，再重建
            *guard = None;
            Self::open_current_file_locked(&self.inner.config, &mut guard)
        } else {
            Ok(())
        }
    }

    /// 探测当前日志文件是否可按路径重新打开。
    ///
    /// 不能用 `Path::exists()`：Windows pending-delete 文件目录项仍可见（exists 为 true），
    /// 但任何 CreateFile 打开都被拒绝；以只读探针打开失败即视为文件已丢失需重开。
    fn current_file_accessible(path: &std::path::Path) -> bool {
        OpenOptions::new().read(true).open(path).is_ok()
    }

    /// 轮换日志文件
    fn rotate_logs(&self) -> anyhow::Result<()> {
        let current_path = Self::get_current_log_path(&self.inner.config);

        // 获取当前时间戳
        let now: DateTime<Local> = Local::now();
        let timestamp = now.format("%Y%m%d_%H%M%S").to_string();

        // 构建归档文件名。归档名仅精确到秒，同秒内已存在同名归档时（连续轮换或
        // 多进程共用日志目录）追加 `_1`/`_2` 序号避让，绝不覆盖已有归档，避免丢档。
        let dir = PathBuf::from(&self.inner.config.directory);
        let mut seq = 1usize;
        let mut archive_path = dir.join(format!(
            "{}_{}.log",
            self.inner.config.file_prefix, timestamp
        ));
        while archive_path.exists() {
            archive_path = dir.join(format!(
                "{}_{}_{}.log",
                self.inner.config.file_prefix, timestamp, seq
            ));
            seq += 1;
        }

        // 复制当前日志到归档文件（目标路径已通过上面的避让保证不冲突）
        fs::copy(&current_path, &archive_path)?;

        // 清空当前日志文件
        // 注意: set_len(0) 在 Windows 上对 append 模式打开的文件会失败（拒绝访问），
        // 因为 SetEndOfFile 需要 FILE_WRITE_DATA 权限，而 append 模式只有 FILE_APPEND_DATA。
        // 改用 File::create 以 truncate 方式打开来清空文件，已打开的 append 句柄仍可正常追加写入。
        std::fs::File::create(&current_path)?;

        // 删除旧的日志文件（清理失败不阻断本次轮换）
        self.cleanup_old_logs();

        log::info!("日志文件已轮换: {}", archive_path.display());
        Ok(())
    }

    /// 清理旧的日志文件
    ///
    /// 仅统计归档文件（`前缀_时间戳.log`），按修改时间保留最新的 `max_files` 个。
    /// 单个文件删除失败（如被杀软/编辑器占用）只记录 debug 日志并继续，
    /// 避免一个文件失败导致更旧的文件永久残留。
    fn cleanup_old_logs(&self) {
        let dir_path = PathBuf::from(&self.inner.config.directory);
        let prefix = format!("{}_", self.inner.config.file_prefix);

        let mut files: Vec<_> = match fs::read_dir(&dir_path) {
            Ok(entries) => entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    let binding = entry.file_name();
                    let file_name = binding.to_string_lossy();
                    file_name.starts_with(&prefix) && file_name.ends_with(".log")
                })
                .collect(),
            Err(e) => {
                log::debug!("读取日志目录失败，跳过旧日志清理: {}", e);
                return;
            }
        };

        // 按修改时间排序（最新的在前）
        files.sort_by(|a, b| {
            let a_time = a
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let b_time = b
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            b_time.cmp(&a_time)
        });

        // 删除超出保留数量的文件；单个失败不中断后续清理
        for file in files.iter().skip(self.inner.config.max_files) {
            let path = file.path();
            match fs::remove_file(&path) {
                Ok(()) => log::debug!("删除旧日志文件: {}", path.display()),
                Err(e) => log::debug!("删除旧日志文件失败: {} ({})", path.display(), e),
            }
        }
    }

    /// 写入日志
    ///
    /// 写失败时（磁盘满/句柄异常）自动重建目录、重开文件并重试一次；
    /// 重试仍失败才降级 stderr 提示。恢复路径不能走 `log` 宏——宏会重入当前持有的
    /// 文件锁造成死锁，因此提示一律直接走 stderr。
    fn write_log(&self, msg: &str) {
        if !self.inner.config.enable_file {
            return;
        }

        let Some(log_file) = &self.inner.log_file else {
            return;
        };
        // 毒锁恢复，保证日志热路径不因持锁线程曾 panic 而丢日志
        let mut guard = log_file.lock().unwrap_or_else(|e| e.into_inner());

        // 无句柄（上次恢复失败遗留）时先尝试重开；随后在句柄上写一次，
        // 写失败再走"关旧句柄→重建→重试"流程。错误已在 open_current_file_locked 内提示 stderr
        if guard.is_none()
            && Self::open_current_file_locked(&self.inner.config, &mut guard).is_err()
        {
            return;
        }

        let first_err = match guard.as_mut() {
            Some(file) => file.write_all(msg.as_bytes()).err(),
            None => return,
        };

        if let Some(first_err) = first_err {
            // 先关闭失效句柄（释放 pending-delete 文件名），再重建并重试一次
            *guard = None;
            if Self::open_current_file_locked(&self.inner.config, &mut guard).is_ok() {
                // 极端情况下首写可能已部分落盘，重试会重复该行，属可接受的尽力而为语义
                if let Some(file) = guard.as_mut() {
                    if let Err(e) = file.write_all(msg.as_bytes()) {
                        eprintln!("写入日志文件失败（重开后仍失败）: {}", e);
                    } else {
                        eprintln!(
                            "日志文件句柄异常，已自动重开恢复（首次写入失败: {}）",
                            first_err
                        );
                    }
                }
            } else {
                eprintln!("写入日志文件失败且重开失败: {}", first_err);
            }
        }
    }

    /// 持锁状态下重建日志目录并打开当前日志文件，成功写入文件槽，失败置 None。
    /// 错误只提示 stderr（持文件锁期间走 log 宏会重入死锁）。
    fn open_current_file_locked(
        config: &LoggerConfig,
        file_slot: &mut Option<File>,
    ) -> std::io::Result<()> {
        if let Err(e) = fs::create_dir_all(&config.directory) {
            eprintln!("重建日志目录失败: {}", e);
            *file_slot = None;
            return Err(e);
        }
        let path = Self::get_current_log_path(config);
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => {
                *file_slot = Some(file);
                Ok(())
            }
            Err(e) => {
                eprintln!("打开日志文件失败: {}", e);
                *file_slot = None;
                Err(e)
            }
        }
    }

    /// 输出到控制台（错误级别走 stderr，其余走 stdout）
    ///
    /// 每次写入后显式 flush：stdout 在终端为行缓冲、被管道/重定向捕获时为块缓冲，
    /// 不 flush 会导致异常退出时尾部日志滞留缓冲丢失。
    fn write_console(&self, msg: &str, is_error: bool) {
        if !self.inner.config.enable_console {
            return;
        }
        if is_error {
            eprint!("{}", msg);
            let _ = std::io::stderr().flush();
        } else {
            print!("{}", msg);
            let _ = std::io::stdout().flush();
        }
    }

    /// 检查是否需要轮换日志
    /// 由调度器在所有任务执行完毕后调用，两次检查间隔至少5分钟
    pub fn check_rotation(&self) {
        if !self.inner.config.enable_file {
            return;
        }

        let now = Instant::now();

        // 限流：距上次检查不足5分钟则跳过
        {
            // 锁中毒时恢复内部时间戳继续判断，避免日志线程 panic
            let last = self
                .inner
                .last_rotation_check
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(last_time) = *last {
                if now.duration_since(last_time) < Duration::from_secs(300) {
                    return;
                }
            }
        }

        // 文件丢失探测：Windows 上文件被外部删除后进入 pending-delete，旧句柄仍可写
        // （数据进入用户不可见的匿名文件、fs::copy 也会失败），仅靠写错误发现不了。
        // 轮换检查前先做只读探针，打不开即重建句柄。
        let current_path = Self::get_current_log_path(&self.inner.config);
        if !Self::current_file_accessible(&current_path) {
            if let Err(e) = self.reopen_file() {
                eprintln!("日志文件丢失且重开失败: {}", e);
                return;
            }
        }

        // 检查文件大小并执行轮换。
        // 注意：必须释放文件锁后再调用 rotate_logs，因为 rotate_logs 内部会通过
        // log::info! 写日志，而日志宏最终会回到本记录器的 write_log（同一把锁），
        // 若持锁调用将造成死锁。
        let should_rotate = self.inner.log_file.as_ref().is_some_and(|log_file| {
            log_file
                .lock()
                .map(|guard| {
                    guard
                        .as_ref()
                        .and_then(|file| file.metadata().map(|m| m.len()).ok())
                        .is_some_and(|len| len >= self.inner.config.max_file_size)
                })
                .unwrap_or(false)
        });

        if should_rotate {
            if let Err(e) = self.rotate_logs() {
                eprintln!("日志轮换失败: {}", e);
            }
        }

        // 记录本次检查时间（锁中毒时放弃更新，最坏只是多触发一次轮转检查）
        if let Ok(mut guard) = self.inner.last_rotation_check.lock() {
            *guard = Some(now);
        }
    }

    /// 统一行格式（按配置选择 text / json），末尾带换行。
    ///
    /// 标准宏与结构化记录共用本函数，是**唯一**的格式定义处——改日志样式只改这里。
    /// 消息体先经 [`Self::flatten`] 压平，保证「一条记录 = 物理一行」
    /// （JSON 模式下更重要：未转义的换行会让一行 JSON 变成两行）。
    fn format_line(&self, level: Level, body: &str) -> String {
        match self.inner.config.format {
            LogFormat::Text => Self::format_text(level, body),
            LogFormat::Json => Self::format_json(level, body),
        }
    }

    /// 文本行：`<时间戳毫秒> <级别补齐> <消息体>\n`
    fn format_text(level: Level, body: &str) -> String {
        format!(
            "{} {:<width$} {}\n",
            Local::now().format(TIMESTAMP_FORMAT),
            level,
            Self::flatten(body),
            width = LEVEL_WIDTH
        )
    }

    /// JSON 行：`{"ts":"…","level":"INFO","event":"TASK_END","msg":"…"}`
    ///
    /// - `ts` 用 RFC 3339 带偏移（`2026-12-05T20:38:39.123+08:00`）：纯本地时间没有
    ///   时区，跨机器汇总时无法排序；RFC 3339 同时是 `jq`/Elastic 的默认可解析格式；
    /// - `event` 从消息体的 `[TAG]` 前缀里提出来单列，便于按事件类型聚合；
    ///   没有标签的普通 `log::info!` 输出为 `null`，而不是空串（空串会被当成
    ///   「有一个叫空字符串的事件」）；
    /// - 不引入 `serde_json`：只有一层扁平对象，手写转义（约 20 行）比多一个依赖更划算，
    ///   且能让「一条记录一行」这条不变量完全由本函数保证。
    fn format_json(level: Level, body: &str) -> String {
        let flat = Self::flatten(body);
        let (event, message) = split_event_tag(&flat);
        let ts = Local::now().to_rfc3339_opts(SecondsFormat::Millis, false);
        let event_json = match event {
            Some(tag) => json_string(tag),
            None => "null".to_string(),
        };
        format!(
            "{{\"ts\":\"{}\",\"level\":\"{}\",\"event\":{},\"msg\":{}}}\n",
            ts,
            level.as_str(),
            event_json,
            json_string(message)
        )
    }

    /// 把消息体内的换行压成行内分隔符 ` / `（CRLF 只算一次换行）。
    ///
    /// 子进程输出天然是多行的，直接拼进 `[ACTION_END]` 会让一条事件在日志文件里
    /// 散成若干条**没有时间戳和级别前缀**的裸行，破坏按列解析与 `grep` 结果；
    /// 压平后仍保留原有信息的可读性。无换行时零分配。
    fn flatten(body: &str) -> std::borrow::Cow<'_, str> {
        use std::borrow::Cow;

        if !body.contains(['\n', '\r']) {
            return Cow::Borrowed(body);
        }

        let mut out = String::with_capacity(body.len() + 8);
        let mut last_was_break = false;
        for ch in body.chars() {
            match ch {
                '\n' | '\r' => {
                    if !last_was_break {
                        out.push_str(" / ");
                    }
                    last_was_break = true;
                }
                _ => {
                    out.push(ch);
                    last_was_break = false;
                }
            }
        }
        Cow::Owned(out)
    }

    /// 按当前级别上限判断是否应输出该级别日志。
    /// 锁中毒（持锁线程曾 panic）时保守放行：宁可多写一行，也不要让日志静默丢失。
    fn level_enabled(&self, level: Level) -> bool {
        match self.inner.max_level.lock() {
            // `Level <= LevelFilter::Off` 在 log crate 的排序里恒为真（Off 排在所有级别之后），
            // 必须单独拦掉，否则"关闭日志"会变成"只关掉宏、结构化记录照写"。
            Ok(g) => match *g {
                LevelFilter::Off => false,
                filter => level <= filter,
            },
            Err(_) => true,
        }
    }

    /// 结构化业务日志的统一出口：级别过滤 → 事件日志旁路 → 统一格式化 → 写文件 + 控制台。
    /// `WARN` 及以上控制台走 stderr，便于把错误与正常输出分流。
    fn emit(&self, level: Level, body: &str) {
        if !self.level_enabled(level) {
            return;
        }
        self.dispatch(level, body);
    }

    /// 过滤之后的统一投递：两侧通道各自取自己需要的形态。
    ///
    /// 事件日志拿「纯文本正文」（它自带时间戳，且管理员要读的是结论本身），
    /// 文件/控制台拿配置指定的行格式（可能是 JSON）。
    fn dispatch(&self, level: Level, body: &str) {
        if self.event_log_enabled(level) {
            // 事件日志是旁路通道：写入失败已在内部记 debug，绝不影响主路径
            crate::win32::event_log::report(level, &Self::flatten(body));
        }
        let msg = self.format_line(level, body);
        self.write_log(&msg);
        self.write_console(&msg, level >= Level::Warn);
    }

    /// 事件日志通道阈值判断（与主过滤同口径：`level <= filter`）。
    fn event_log_enabled(&self, level: Level) -> bool {
        match self.inner.event_log_level.lock() {
            Ok(guard) => match *guard {
                Some(filter) => level <= filter,
                None => false,
            },
            Err(_) => false,
        }
    }

    /// 记录任务开始（INFO：任务链路的第一行，必须能在 INFO 级别下看到）
    pub fn log_task_start(&self, task_name: &str) {
        self.emit(Level::Info, &format!("[TASK_START] 任务: {}", task_name));
    }

    /// 记录任务结束（INFO）
    ///
    /// 失败原因由 [`Self::log_error`] 以 ERROR 级别单独成行——事件记录本身是
    /// INFO（「这个任务结束了」），是否出错看级别列即可，无需把结论塞进事件行。
    pub fn log_task_end(&self, task_name: &str, success: bool, duration_secs: u64) {
        let status = if success { "SUCCESS" } else { "FAILED" };
        self.emit(
            Level::Info,
            &format!(
                "[TASK_END] 任务: {} | 状态: {} | 耗时: {}秒",
                task_name, status, duration_secs
            ),
        );
    }

    /// 记录操作开始（INFO）
    pub fn log_action_start(&self, task_name: &str, action_name: &str) {
        self.emit(
            Level::Info,
            &format!("[ACTION_START] 任务: {} | 程序: {}", task_name, action_name),
        );
    }

    /// 记录操作结束（INFO）
    ///
    /// 输出的摘要长度上限 200 字符，按字符（而非字节）截断，多字节文本不会切碎。
    pub fn log_action_end(
        &self,
        task_name: &str,
        action_name: &str,
        success: bool,
        output: Option<&str>,
    ) {
        let status = if success { "SUCCESS" } else { "FAILED" };
        let output_info = output
            .map(|o| {
                let trimmed = o.trim();
                if trimmed.chars().count() > 200 {
                    let head: String = trimmed.chars().take(200).collect();
                    format!(", 输出: {}...", head)
                } else {
                    format!(", 输出: {}", trimmed)
                }
            })
            .unwrap_or_default();

        self.emit(
            Level::Info,
            &format!(
                "[ACTION_END] 任务: {} | 程序: {} | 状态: {}{}",
                task_name, action_name, status, output_info
            ),
        );
    }

    /// 记录调试输出文件的路径（INFO）
    ///
    /// 在启动子进程后立即写一行：即使随后超时、进程被强杀，也能顺着路径找到
    /// 已经落盘的输出。
    pub fn log_action_output(
        &self,
        task_name: &str,
        action_name: &str,
        stdout: &str,
        stderr: &str,
    ) {
        self.emit(
            Level::Info,
            &format!(
                "[ACTION_OUTPUT] 任务: {} | 程序: {} | stdout: {} | stderr: {}",
                task_name, action_name, stdout, stderr
            ),
        );
    }

    /// 记录操作因程序已在运行而跳过（INFO：跳过是正常结果，不是异常）
    pub fn log_action_skip(&self, task_name: &str, action_name: &str, reason: &str) {
        self.emit(
            Level::Info,
            &format!(
                "[ACTION_SKIP] 任务: {} | 程序: {} | 状态: SKIPPED, 原因: {}",
                task_name, action_name, reason
            ),
        );
    }

    /// 记录串行间隔等待（INFO：插在两条操作记录之间，用于解释任务耗时增长）
    pub fn log_action_interval(&self, task_name: &str, interval_secs: u64, next_action_name: &str) {
        self.emit(
            Level::Info,
            &format!(
                "[ACTION_INTERVAL] 任务: {} | 等待: {}秒 | 下一个程序: {}",
                task_name, interval_secs, next_action_name
            ),
        );
    }

    /// 记录服务启动（INFO）
    pub fn log_server_start(&self, config_path: &str) {
        self.emit(
            Level::Info,
            &format!("[SERVER] 服务启动 | 配置文件: {}", config_path),
        );
    }

    /// 记录服务停止（INFO）
    pub fn log_server_stop(&self) {
        self.emit(Level::Info, "[SERVER] 服务停止");
    }

    /// 记录服务信息（INFO）
    pub fn log_server_info(&self, message: &str) {
        self.emit(Level::Info, &format!("[SERVER] {}", message));
    }

    /// 记录任务错误（ERROR：控制台走 stderr）
    pub fn log_error(&self, task_name: &str, error: &str) {
        self.emit(
            Level::Error,
            &format!("[TASK_ERROR] 任务: {} | 错误: {}", task_name, error),
        );
    }
}

/// 从消息体中拆出 `[TAG]` 事件标签（纯函数，便于测试）。
///
/// 只认 **大写标签**（`[TASK_END]`、`[ACTION_INTERVAL]`）：结构化事件全都长这样，
/// 而普通 `log::info!("[1] 重试")` 这类以方括号开头的自由文本不会被误判成事件名。
/// 标签长度上限 40，防止把一整段被方括号包住的输出当成标签。
fn split_event_tag(body: &str) -> (Option<&str>, &str) {
    let Some(rest) = body.strip_prefix('[') else {
        return (None, body);
    };
    let Some(end) = rest.find(']') else {
        return (None, body);
    };
    let tag = &rest[..end];
    // 必须含至少一个大写字母：`[1]`、`[x]` 这类普通文本里的方括号不是事件标签，
    // 而结构化事件（`[TASK_END]`、`[ACTION_SKIP]`）一定有大写
    if tag.is_empty()
        || tag.len() > 40
        || !tag.chars().any(|c| c.is_ascii_uppercase())
        || !tag
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        return (None, body);
    }
    // 标签后的空格是分隔符，不属于消息正文
    let message = rest[end + 1..]
        .strip_prefix(' ')
        .unwrap_or(&rest[end + 1..]);
    (Some(tag), message)
}

/// 把字符串转成合法 JSON 字符串字面量（含引号）。
///
/// 只做 RFC 8259 要求的转义：`"`、`\` 与所有 < 0x20 的控制字符；
/// 其余字符（含中文）原样保留为 UTF-8 —— JSON 本身是 UTF-8 编码，
/// 把中文转成 `\uXXXX` 只会让日志变大且无法直接 grep。
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // 其余控制字符必须转成 \u00XX，否则不是合法 JSON
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl log::Log for TaskLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        self.level_enabled(metadata.level())
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }

        // 与结构化记录共用同一投递路径：格式、事件日志旁路、控制台分流全部一致
        self.dispatch(record.level(), &record.args().to_string());
    }

    fn flush(&self) {
        if let Some(log_file) = &self.inner.log_file {
            if let Ok(mut guard) = log_file.lock() {
                if let Some(file) = guard.as_mut() {
                    let _ = file.flush();
                }
            }
        }
        // 控制台在管道/重定向场景为块缓冲，显式 flush 一并落盘
        if self.inner.config.enable_console {
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
        }
    }
}

/// 初始化日志系统（控制台 + 文件 + 可选的事件日志旁路），并注册为全局 `log` 写者
///
/// 统一使用 TaskLogger 作为唯一日志输出实现：
/// - 文件句柄仅在初始化时打开一次，后续所有日志（含 log::info! 宏与结构化任务记录）
///   都通过同一句柄写入，避免双写者与轮换不一致；
/// - 返回 TaskLogger 实例，调用方与调度器共享同一内部状态。
///
/// 参数说明：
/// - `config`：输出目标、行格式、轮换参数（来自配置文件 + 命令行开关）；
/// - `level`：级别上限；
/// - `origin`：级别来源，决定热重载能否改写它（命令行优先于配置文件）；
/// - `event_log`：Windows 事件日志通道阈值（来自配置文件 `[log] event_log`）。
pub fn init_logger(
    config: LoggerConfig,
    level: Level,
    origin: LevelOrigin,
    event_log: EventLogChannel,
) -> anyhow::Result<TaskLogger> {
    let logger = TaskLogger::new_with_config(config)?;
    let max_level = level.to_level_filter();
    logger.set_max_level(max_level);
    logger.set_event_log_level(event_log.level_filter());
    if origin == LevelOrigin::Cli {
        logger.mark_level_from_cli();
    }

    // 注册为全局日志器；Box 一个克隆，原实例返回给调用方继续使用
    log::set_boxed_logger(Box::new(logger.clone()))?;
    log::set_max_level(max_level);

    Ok(logger)
}

/// 一次性命令行命令的日志初始化：控制台、`info` 级别、级别来自配置（无锁定）、
/// 不开事件日志通道（交互式命令的结论直接在屏幕上）。
pub fn init_cli_logger() -> anyhow::Result<TaskLogger> {
    init_logger(
        LoggerConfig::console_only(),
        Level::Info,
        LevelOrigin::Config,
        EventLogChannel::Off,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 临时目录序号，保证并行测试目录名唯一
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    /// 临时日志目录测试夹具：构造时创建、drop 时递归删除，避免测试间污染
    struct TempLogDir {
        path: PathBuf,
    }

    impl TempLogDir {
        fn new(test_name: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "rust_task_logger_test_{}_{}_{}",
                test_name, seq, nanos
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path_str(&self) -> String {
            self.path.to_string_lossy().to_string()
        }
    }

    impl Drop for TempLogDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// 构造仅文件输出的测试日志器（关闭控制台，避免污染测试输出）
    fn test_logger(dir: &TempLogDir, max_file_size: u64, max_files: usize) -> TaskLogger {
        TaskLogger::new_with_config(LoggerConfig {
            enable_console: false,
            enable_file: true,
            directory: dir.path_str(),
            file_prefix: "rust_task".to_string(),
            max_file_size,
            max_files,
            format: LogFormat::Text,
        })
        .unwrap()
    }

    /// 统计目录中的归档日志数量（前缀_时间戳.log）
    fn count_archives(dir: &PathBuf) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                name.starts_with("rust_task_") && name.ends_with(".log")
            })
            .count()
    }

    #[test]
    fn test_default_config_values() {
        // 默认值契约：10MB 切分、保留 10 个归档、目录 logs
        let config = LoggerConfig::default();
        assert!(config.enable_console);
        assert!(config.enable_file);
        assert_eq!(config.directory, "logs");
        assert_eq!(config.max_file_size, 10 * 1024 * 1024);
        assert_eq!(config.max_files, 10);
        // 运行时默认值必须与配置层默认值一致，否则「不写 [log]」与「写默认值」
        // 会得到两种不同的轮换行为
        assert_eq!(config.max_file_size, LogRotation::DEFAULT.max_file_size);
        assert_eq!(config.max_files, LogRotation::DEFAULT.max_files);
    }

    #[test]
    fn test_log_rotation_from_mb_converts_to_bytes() {
        let rotation = LogRotation::from_mb(50, 3);
        assert_eq!(rotation.max_file_size, 50 * 1024 * 1024);
        assert_eq!(rotation.max_files, 3);
        // 默认构造与显式写 10 MB / 10 份等价
        assert_eq!(LogRotation::from_mb(10, 10), LogRotation::DEFAULT);
        // 极大的 MB 不能因乘法溢出回绕成很小的阈值（否则日志会被立刻轮换/删光）
        assert_eq!(
            LogRotation::from_mb(u64::MAX, 1).max_file_size,
            u64::MAX,
            "溢出必须饱和到 u64::MAX，而不是回绕"
        );
    }

    #[test]
    fn test_write_structured_log_to_file() {
        // 结构化日志写入当前文件且内容完整（含时间戳前缀与任务名）
        let dir = TempLogDir::new("write");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);

        logger.log_task_start("测试任务A");
        logger.log_task_end("测试任务A", true, 42);

        let current_path = TaskLogger::get_current_log_path(&LoggerConfig {
            directory: dir.path_str(),
            ..LoggerConfig::default()
        });
        let content = fs::read_to_string(&current_path).unwrap();
        assert!(content.contains("[TASK_START] 任务: 测试任务A"));
        assert!(content.contains("[TASK_END] 任务: 测试任务A | 状态: SUCCESS | 耗时: 42秒"));
    }

    #[test]
    fn test_line_format_timestamp_has_millis_and_level_column() {
        // 行格式契约：时间戳精确到毫秒、不带中括号、级别列紧跟其后
        // 形如 `2026-10-25 01:16:51.123 INFO  [ACTION_END] ...`
        let dir = TempLogDir::new("format");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);

        logger.log_action_end("任务F", "程序F", true, None);

        let content = fs::read_to_string(dir.path.join("rust_task.log")).unwrap();
        let line = content.lines().next().unwrap();

        // 行首不得出现 '['（时间戳不再被中括号包裹）
        assert!(!line.starts_with('['), "时间戳不应带中括号: {line}");
        // `YYYY-MM-DD HH:MM:SS.mmm` 共 23 字符
        let (stamp, rest) = line.split_at(23);
        assert!(
            chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d %H:%M:%S%.3f").is_ok(),
            "时间戳应精确到毫秒: {stamp}"
        );
        // 毫秒位数恰好 3 位（`.123`），不是秒级也不是微秒级
        assert_eq!(stamp.rsplit('.').next().unwrap().len(), 3);
        // 级别列在时间戳之后，且 INFO 后补空格使消息体列对齐
        assert!(
            rest.starts_with(" INFO  [ACTION_END]"),
            "级别列不符: {rest}"
        );
    }

    #[test]
    fn test_structural_logs_respect_level_filter() {
        // 结构化记录与 log 宏共用同一级别过滤：Warn 上限下 INFO 事件不落盘、ERROR 仍落盘
        let dir = TempLogDir::new("struct_level");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);
        logger.set_max_level(LevelFilter::Warn);

        logger.log_task_start("不应出现");
        logger.log_action_end("不应出现", "程序", true, None);
        logger.log_error("应当出现", "出错了");

        let content = fs::read_to_string(dir.path.join("rust_task.log")).unwrap();
        assert!(
            !content.contains("不应出现"),
            "INFO 事件应被过滤: {content}"
        );
        assert!(content.contains("ERROR [TASK_ERROR] 任务: 应当出现"));
    }

    #[test]
    fn test_off_filter_suppresses_all_structural_logs() {
        // `Level <= LevelFilter::Off` 恒为真，必须单独拦掉；否则「关闭日志」只关掉了宏路径
        let dir = TempLogDir::new("off_level");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);
        logger.set_max_level(LevelFilter::Off);

        logger.log_task_start("任务O");
        logger.log_error("任务O", "也不应出现");

        let content = fs::read_to_string(dir.path.join("rust_task.log")).unwrap();
        assert!(
            content.is_empty(),
            "Off 级别应关闭全部结构化输出: {content}"
        );
    }

    #[test]
    fn test_multiline_output_flattened_to_single_line() {
        // 子进程输出天然多行：直接拼进 ACTION_END 会散出没有前缀的裸行，必须压平成一行
        let dir = TempLogDir::new("multiline");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);

        logger.log_action_end("任务M", "程序M", false, Some("line1\r\nline2\nline3"));

        let content = fs::read_to_string(dir.path.join("rust_task.log")).unwrap();
        assert_eq!(
            content.lines().count(),
            1,
            "一条记录应只占一个物理行: {content}"
        );
        // CRLF 只产生一次分隔符，不会出现 ` /  / `
        assert!(
            content.contains("line1 / line2 / line3"),
            "压平结果不符: {content}"
        );
    }

    #[test]
    fn test_file_disabled_creates_no_dir_and_writes_nothing() {
        // 关闭文件日志时不创建目录、写日志为 no-op
        let dir = TempLogDir::new("disabled");
        let missing = dir.path.join("no_such_subdir");
        let logger = TaskLogger::new_with_config(LoggerConfig {
            enable_console: false,
            enable_file: false,
            directory: missing.to_string_lossy().to_string(),
            ..LoggerConfig::default()
        })
        .unwrap();

        logger.log_task_start("不应落盘");
        assert!(!missing.exists());
    }

    #[test]
    fn test_rotate_creates_archive_and_truncates_current() {
        // 超限时轮换：旧内容进入归档，当前文件被清空
        let dir = TempLogDir::new("rotate");
        let logger = test_logger(&dir, 100, 10);

        logger.log_task_start("轮换前内容");
        logger.rotate_logs().unwrap();

        // 恰好产生 1 个归档，且归档包含旧内容
        assert_eq!(count_archives(&dir.path), 1);
        let archived = fs::read_dir(&dir.path)
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().starts_with("rust_task_"))
            .unwrap();
        assert!(fs::read_to_string(archived.path())
            .unwrap()
            .contains("轮换前内容"));

        // 当前文件已被清空（log::info! 在未注册全局 logger 时为 no-op）
        let current_path = dir.path.join("rust_task.log");
        assert_eq!(fs::read_to_string(&current_path).unwrap(), "");
    }

    #[test]
    fn test_rotate_same_second_archives_get_sequence_suffix() {
        // 同秒内两次轮换：第二个归档追加序号后缀避让，两个归档都保留且内容各自完整
        let dir = TempLogDir::new("rotate_twice");
        let logger = test_logger(&dir, 100, 10);

        logger.log_task_start("第一次内容");
        logger.rotate_logs().unwrap();
        logger.log_task_start("第二次内容");
        logger.rotate_logs().unwrap();

        assert_eq!(count_archives(&dir.path), 2);
        let mut names: Vec<String> = fs::read_dir(&dir.path)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("rust_task_") && n.ends_with(".log"))
            .collect();
        names.sort();
        // 基础名归档 + _1 序号归档
        assert_eq!(names.len(), 2);
        assert!(names[0].ends_with(".log") && !names[0].contains("_1.log"));
        assert!(names[1].ends_with("_1.log"));

        // 两个归档内容分别对应两次轮换前的数据，互不覆盖
        let first = fs::read_to_string(dir.path.join(&names[0])).unwrap();
        let second = fs::read_to_string(dir.path.join(&names[1])).unwrap();
        assert!(first.contains("第一次内容"));
        assert!(!first.contains("第二次内容"));
        assert!(second.contains("第二次内容"));
    }

    #[test]
    fn test_reopen_file_recreates_deleted_log_file() {
        // 直接验证恢复原语：外部删除使文件进入 pending-delete（按名打不开），
        // reopen_file 关旧句柄、同名重建，后续写入落回新文件
        let dir = TempLogDir::new("reopen_direct");
        let logger = test_logger(&dir, 100, 10);
        let current = dir.path.join("rust_task.log");

        logger.log_task_start("删除前内容");
        fs::remove_file(&current).unwrap();
        // pending-delete 文件目录项可能仍可见，但按名 CreateFile 必被拒
        assert!(!TaskLogger::current_file_accessible(&current));

        logger.reopen_file().unwrap();
        assert!(TaskLogger::current_file_accessible(&current));
        logger.log_task_start("重开后内容");

        let content = fs::read_to_string(&current).unwrap();
        assert!(content.contains("重开后内容"));
        // 重建产生的是新文件，不含删除前已随旧句柄丢弃的内容
        assert!(!content.contains("删除前内容"));
    }

    #[test]
    fn test_check_rotation_recovers_after_log_file_deleted() {
        // Windows 场景：文件被外部删除进入 pending-delete，旧句柄仍可写但数据进入
        // 匿名文件；check_rotation 只读探针应探测到并自动重开，后续写入在新文件可见
        let dir = TempLogDir::new("recover_file");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);
        let current = dir.path.join("rust_task.log");

        logger.log_task_start("删除前内容");
        fs::remove_file(&current).unwrap();
        assert!(!TaskLogger::current_file_accessible(&current));

        // 旧句柄写入不报错但数据进入匿名文件
        logger.log_task_start("孤儿句柄内容");

        logger.check_rotation();
        assert!(
            TaskLogger::current_file_accessible(&current),
            "check_rotation 应重开被删除的日志文件"
        );

        logger.log_task_start("恢复后内容");
        let content = fs::read_to_string(&current).unwrap();
        assert!(content.contains("恢复后内容"));
    }

    #[test]
    fn test_cleanup_keeps_newest_max_files() {
        // 造 5 个归档，max_files=2，清理后保留最新的 2 个
        let dir = TempLogDir::new("cleanup");
        let logger = test_logger(&dir, 100, 2);

        for i in 0..5u64 {
            let archive = dir
                .path
                .join(format!("rust_task_20260101_1000{:02}.log", i));
            fs::write(&archive, format!("archive-{}", i)).unwrap();
            // 保证修改时间严格递增（不依赖文件系统时间精度）
            std::thread::sleep(Duration::from_millis(15));
        }

        // 新文件可能被杀软实时扫描短暂锁定导致单次删除失败；清理本身容错并继续，
        // 重试直到锁定释放，验证最终保留数量收敛为 max_files。
        // 只统计归档文件（当前日志 rust_task.log 不参与保留计数）。
        let mut remaining: Vec<String> = Vec::new();
        for _ in 0..50 {
            logger.cleanup_old_logs();
            remaining = fs::read_dir(&dir.path)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.starts_with("rust_task_") && n.ends_with(".log"))
                .collect();
            if remaining.len() == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        remaining.sort();
        assert_eq!(remaining.len(), 2);
        // 最后创建的 i=3、i=4（mtime 最新）被保留
        assert!(remaining.iter().any(|n| n.contains("100003")));
        assert!(remaining.iter().any(|n| n.contains("100004")));
    }

    #[test]
    fn test_check_rotation_skips_when_under_limit() {
        // 未超过大小阈值时不轮换
        let dir = TempLogDir::new("under_limit");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);

        logger.log_task_start("少量日志");
        logger.check_rotation();
        assert_eq!(count_archives(&dir.path), 0);
    }

    #[test]
    fn test_check_rotation_throttled_within_five_minutes() {
        // 超限立即轮换一次；5 分钟限流窗口内的第二次检查不产生新归档
        let dir = TempLogDir::new("throttled");
        let logger = test_logger(&dir, 1, 10);

        logger.log_task_start("触发轮换");
        logger.check_rotation();
        assert_eq!(count_archives(&dir.path), 1);

        logger.check_rotation();
        assert_eq!(count_archives(&dir.path), 1);
    }

    #[test]
    fn test_action_end_short_output_not_truncated() {
        // 短输出原样记录，不追加省略号
        let dir = TempLogDir::new("short_output");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);

        logger.log_action_end("任务X", "程序X", true, Some("  ok  "));
        let content = fs::read_to_string(dir.path.join("rust_task.log")).unwrap();
        assert!(content.contains(", 输出: ok"));
        assert!(!content.contains("..."));
    }

    #[test]
    fn test_action_end_long_output_truncated_to_200_chars() {
        // 超 200 字符截断并加省略号；200 字符整不截断；按字符截断对多字节文本安全
        let dir = TempLogDir::new("long_output");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);

        // ASCII 300 字符：只保留 200 个
        logger.log_action_end("任务Y", "程序Y", false, Some(&"A".repeat(300)));
        // 恰好 200 个多字节字符：不截断
        logger.log_action_end("任务Z", "程序Z", true, Some(&"中".repeat(200)));

        let content = fs::read_to_string(dir.path.join("rust_task.log")).unwrap();
        assert!(content.contains("..."));
        assert!(!content.contains(&"A".repeat(201)));
        // 200 个中文字符完整保留（600 字节）
        assert!(content.contains(&"中".repeat(200)));
    }

    #[test]
    fn test_action_end_none_output_omits_section() {
        // None 输出时不拼接输出段
        let dir = TempLogDir::new("none_output");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);

        logger.log_action_end("任务N", "程序N", true, None);
        let content = fs::read_to_string(dir.path.join("rust_task.log")).unwrap();
        assert!(content.contains("| 状态: SUCCESS\n"));
        assert!(!content.contains("输出"));
    }

    #[test]
    fn test_level_filter_blocks_and_allows_records() {
        // 内部级别过滤：Warn 级别过滤掉 Info、放行 Warn/Error（毒锁无关，正常路径）
        let dir = TempLogDir::new("level");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);
        logger.set_max_level(LevelFilter::Warn);

        let info_meta = log::Metadata::builder()
            .level(Level::Info)
            .target("test")
            .build();
        let warn_meta = log::Metadata::builder()
            .level(Level::Warn)
            .target("test")
            .build();
        assert!(!log::Log::enabled(&logger, &info_meta));
        assert!(log::Log::enabled(&logger, &warn_meta));
    }

    #[test]
    fn test_error_log_goes_to_stderr_flag() {
        // log_error 的 is_error 路径：文件内容与级别标签正确（stderr 由 write_console 保证）
        let dir = TempLogDir::new("error_flag");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);

        logger.log_error("任务E", "出错了");
        let content = fs::read_to_string(dir.path.join("rust_task.log")).unwrap();
        assert!(content.contains("ERROR [TASK_ERROR] 任务: 任务E | 错误: 出错了"));
    }

    /// 构造 JSON 格式的文件日志器
    fn json_logger(dir: &TempLogDir) -> TaskLogger {
        TaskLogger::new_with_config(LoggerConfig {
            enable_console: false,
            enable_file: true,
            directory: dir.path_str(),
            file_prefix: "rust_task".to_string(),
            max_file_size: 10 * 1024 * 1024,
            max_files: 10,
            format: LogFormat::Json,
        })
        .unwrap()
    }

    #[test]
    fn test_json_format_emits_one_object_per_line() {
        // 契约：一条记录 = 一行 = 一个 JSON 对象；ts 是带偏移的 RFC 3339；
        // 结构化事件的标签被提成独立的 event 字段
        let dir = TempLogDir::new("json_basic");
        let logger = json_logger(&dir);

        logger.log_task_start("任务J");
        logger.log_error("任务J", "出错了");

        let content = fs::read_to_string(dir.path.join("rust_task.log")).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "每条记录必须独占一行: {content}");

        assert!(lines[0].starts_with("{\"ts\":\""));
        assert!(lines[0].ends_with('}'));
        assert!(lines[0].contains("\"level\":\"INFO\""));
        assert!(lines[0].contains("\"event\":\"TASK_START\""));
        assert!(lines[0].contains("\"msg\":\"任务: 任务J\""));
        assert!(lines[1].contains("\"level\":\"ERROR\""));
        assert!(lines[1].contains("\"event\":\"TASK_ERROR\""));

        // ts 必须能被 RFC 3339 解析（带时区偏移，跨机器可排序）
        let ts = lines[0]
            .split("\"ts\":\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert!(
            chrono::DateTime::parse_from_rfc3339(ts).is_ok(),
            "ts 应为 RFC 3339 且带偏移: {ts}"
        );
    }

    #[test]
    fn test_json_format_escapes_special_characters() {
        // 引号/反斜杠必须转义，否则一条日志会把整行 JSON 撞坏
        let dir = TempLogDir::new("json_escape");
        let logger = json_logger(&dir);

        logger.log_error("任务Q", "路径 C:\\temp\\ 与 \"引号\"");
        let content = fs::read_to_string(dir.path.join("rust_task.log")).unwrap();
        assert!(content.contains(r"C:\\temp\\"), "反斜杠应转义: {content}");
        assert!(content.contains(r#"\""#), "引号应转义: {content}");
    }

    #[test]
    fn test_json_format_without_event_tag_uses_null() {
        // 普通 log::info! 没有 [TAG] 前缀 → event 为 null（不是空串）
        let dir = TempLogDir::new("json_no_tag");
        let logger = json_logger(&dir);

        logger.emit(Level::Info, "没有标签的一条消息");
        let content = fs::read_to_string(dir.path.join("rust_task.log")).unwrap();
        assert!(
            content.contains("\"event\":null"),
            "无标签应为 null: {content}"
        );
        assert!(content.contains("\"msg\":\"没有标签的一条消息\""));
    }

    #[test]
    fn test_split_event_tag_extracts_uppercase_tag() {
        assert_eq!(
            split_event_tag("[TASK_END] 任务: A | 状态: SUCCESS"),
            (Some("TASK_END"), "任务: A | 状态: SUCCESS")
        );
        // 标签后无空格：整段都是正文，不能丢字符
        assert_eq!(
            split_event_tag("[SERVER]服务停止"),
            (Some("SERVER"), "服务停止")
        );
        // 没有标签
        assert_eq!(split_event_tag("普通消息"), (None, "普通消息"));
        // 小写方括号、纯数字方括号都不是事件标签（普通文本里的括号）
        assert_eq!(split_event_tag("[todo] 待办"), (None, "[todo] 待办"));
        assert_eq!(split_event_tag("[1] 重试"), (None, "[1] 重试"));
        // 未闭合的方括号
        assert_eq!(
            split_event_tag("[TASK_END 缺少右括号"),
            (None, "[TASK_END 缺少右括号")
        );
    }

    #[test]
    fn test_json_string_escapes_control_characters() {
        assert_eq!(json_string("a\"b"), r#""a\"b""#);
        assert_eq!(json_string("a\\b"), r#""a\\b""#);
        assert_eq!(json_string("a\nb\tc"), r#""a\nb\tc""#);
        // 其余控制字符必须写成 \u00XX，否则不是合法 JSON
        assert_eq!(json_string("\u{1}"), r#""\u0001""#);
        // 中文原样保留（JSON 本身是 UTF-8，转 \uXXXX 只会让日志无法 grep）
        assert_eq!(json_string("中文"), r#""中文""#);
    }

    #[test]
    fn test_event_log_channel_level_filter_mapping() {
        assert_eq!(EventLogChannel::Off.level_filter(), None);
        assert_eq!(
            EventLogChannel::Error.level_filter(),
            Some(LevelFilter::Error)
        );
        assert_eq!(
            EventLogChannel::Warn.level_filter(),
            Some(LevelFilter::Warn)
        );
        assert_eq!(
            EventLogChannel::Info.level_filter(),
            Some(LevelFilter::Info)
        );
    }

    #[test]
    fn test_event_log_threshold_only_lets_through_matching_levels() {
        // 通道阈值与主过滤同口径：warn 档下 INFO 不进事件日志、ERROR/WARN 进
        let dir = TempLogDir::new("event_log_gate");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);

        // 默认关闭
        assert!(!logger.event_log_enabled(Level::Error));
        logger.set_event_log_level(EventLogChannel::Warn.level_filter());
        assert!(!logger.event_log_enabled(Level::Info));
        assert!(logger.event_log_enabled(Level::Warn));
        assert!(logger.event_log_enabled(Level::Error));
        // 关回去
        logger.set_event_log_level(None);
        assert!(!logger.event_log_enabled(Level::Error));
    }

    #[test]
    fn test_apply_config_level_applies_when_unlocked() {
        let dir = TempLogDir::new("level_reload");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);
        logger.set_max_level(LevelFilter::Info);

        assert!(logger.apply_config_level(Level::Debug));
        assert_eq!(logger.current_max_level(), LevelFilter::Debug);
    }

    #[test]
    fn test_apply_config_level_is_ignored_when_cli_locked() {
        // 命令行 --log-level 优先：热重载不得把手敲的调试开关悄悄关掉
        let dir = TempLogDir::new("level_locked");
        let logger = test_logger(&dir, 10 * 1024 * 1024, 10);
        logger.set_max_level(LevelFilter::Debug);
        logger.mark_level_from_cli();

        assert!(logger.level_locked_by_cli());
        assert!(!logger.apply_config_level(Level::Error));
        assert_eq!(
            logger.current_max_level(),
            LevelFilter::Debug,
            "锁定后级别必须保持不变"
        );
    }

    #[test]
    fn test_console_only_config_disables_file() {
        let config = LoggerConfig::console_only();
        assert!(config.enable_console);
        assert!(!config.enable_file);
        assert_eq!(config.format, LogFormat::Text);
    }
}
