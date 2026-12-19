//! 配置文件热重载：检测 mtime 变化 → 重新解析/校验 → 原子替换运行配置。
//!
//! 核心不变量：**失败绝不推进成功基准**。旧实现把失败时的 mtime 写进基准，
//! 修复后若写回相同 mtime（部分编辑器/拷贝场景）就会永久漏重载。现在每轮都
//! 重试，失败签名（mtime+大小）只用于抑制重复错误日志。

use super::Scheduler;
use crate::config::{TaskConfig, TimezoneProvider};
use std::path::Path;

impl Scheduler {
    /// 检查配置文件是否被修改，如果是则重新加载
    /// 返回true表示配置已被重新加载
    pub(super) async fn check_and_reload_config_if_modified(&self) -> bool {
        let path = Path::new(&self.config_path);

        // 获取文件当前修改时间与大小（二者组成"坏配置签名"用于日志抑制）
        let (current_modified, current_len) = match path.metadata() {
            Ok(metadata) => {
                let modified = match metadata.modified() {
                    Ok(time) => time,
                    Err(e) => {
                        log::debug!("无法获取配置文件修改时间: {}", e);
                        return false;
                    }
                };
                (modified, metadata.len())
            }
            Err(e) => {
                log::debug!("无法获取配置文件元数据: {}", e);
                return false;
            }
        };

        // 检查是否是首次检查
        {
            let last_modified = self.config_last_modified.read().await;
            if last_modified.is_none() {
                // 首次检查，记录修改时间
                drop(last_modified);
                let mut last_modified = self.config_last_modified.write().await;
                *last_modified = Some(current_modified);
                // SystemTime 的 Debug 输出是 `SystemTime { intervals: 134... }`，
                // 对排障毫无意义，转成本地时间再打
                let stamp = jiff::ZonedDateTime::try_from(current_modified)
                    .map(|dt| dt.strftime("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_else(|_| format!("{:?}", current_modified));
                log::trace!("配置文件修改时间已初始化: {}", stamp);
                return false;
            }
        }

        // 比较修改时间
        {
            let last_modified = self.config_last_modified.read().await;
            if let Some(last_time) = *last_modified {
                if last_time == current_modified {
                    // 文件未修改
                    return false;
                }
            }
        }

        // 是否仍是上一次失败的那份坏配置（mtime 与大小均未变）：
        // 仍照常重试解析（小文件成本可忽略，保证相同 mtime 覆盖修复也能恢复），
        // 但抑制"检测到修改/加载失败"类日志，避免坏配置每秒刷屏。
        let same_failed_file = {
            let failed = self.config_failed_signature.read().await;
            *failed == Some((current_modified, current_len))
        };

        if !same_failed_file {
            // 文件已被修改，重新加载配置
            log::info!("检测到配置文件已修改，正在重新加载...");
        }

        /// 记录一次重载失败签名（解析或校验失败），绝不推进成功基准。
        macro_rules! record_failure {
            () => {{
                let mut failed = self.config_failed_signature.write().await;
                *failed = Some((current_modified, current_len));
            }};
        }

        match TaskConfig::from_file(&self.config_path) {
            Ok(new_config) => {
                // 验证新配置：只做结构性校验，不检查路径、不发起 LogonUserW 登录。
                // 路径失效只告警（服务不该因为某个程序被卸载就拒绝新配置），
                // 真正的失败发生在任务执行时
                if let Err(e) = new_config.validate_for_startup() {
                    if !same_failed_file {
                        log::error!("重新加载的配置验证失败: {}，保持原有配置", e);
                    }
                    record_failure!();
                    return false;
                }

                for warning in new_config.path_warnings(&crate::path_resolver::SystemPathEnv) {
                    log::warn!("配置热重载: {}；配置已应用，该操作执行时将失败", warning);
                }

                // [log] 段要分两类处理：
                //   ① 运行时开关（level / event_log）：立即热切换；
                //   ② 进程级资源（控制台开关、文件开关、目录句柄、轮换阈值、行格式）：
                //      句柄与输出目标在启动时固定，改了必须重启。
                // 旧实现一律 WARN 说「需重启」，连级别都改不动，用户会以为热重载坏了。
                {
                    let old_log = self.config.read().await.log.clone();
                    let new_log = new_config.log.clone();

                    // 级别：命令行 --log-level 优先于配置文件，锁定时拒绝改写并说明原因
                    if old_log.level != new_log.level {
                        // 先播报再切换：把级别调高（日志变少）时，切换后的这条通知
                        // 本身就可能被过滤掉，必须用切换前仍可见的级别播报
                        let locked = self.logger.level_locked_by_cli();
                        if locked {
                            log::warn!(
                                "[log] level 已改为 {}，但启动时命令行 --log-level 显式指定（优先级更高），本次运行忽略；重启并去掉该参数后生效",
                                new_log.level
                            );
                        } else {
                            log::warn!(
                                "[log] level 已热切换: {} → {}（立即生效，无需重启）",
                                old_log.level,
                                new_log.level
                            );
                            self.logger
                                .apply_config_level(log::Level::from(&new_log.level));
                        }
                    }

                    // 事件日志通道阈值：纯运行时开关，同样可热切换
                    if old_log.event_log != new_log.event_log {
                        self.logger
                            .set_event_log_level(new_log.event_log.level_filter());
                        log::info!(
                            "[log] event_log 通道已热切换为 {:?}（立即生效）",
                            new_log.event_log
                        );
                    }

                    // 进程级资源：只告警，不假装生效
                    let mut restart_only: Vec<&str> = Vec::new();
                    if old_log.console != new_log.console {
                        restart_only.push("console");
                    }
                    if old_log.file != new_log.file {
                        restart_only.push("file");
                    }
                    if old_log.directory != new_log.directory {
                        restart_only.push("directory");
                    }
                    if old_log.format != new_log.format {
                        restart_only.push("format");
                    }
                    if old_log.max_file_size_mb != new_log.max_file_size_mb {
                        restart_only.push("max_file_size_mb");
                    }
                    if old_log.keep_files != new_log.keep_files {
                        restart_only.push("keep_files");
                    }
                    if !restart_only.is_empty() {
                        log::warn!(
                            "[log] 的 {} 无法热重载（控制台/文件开关、目录句柄与轮换策略在进程启动时固定；行格式中途切换会让同一文件混两种格式），需重启程序后生效",
                            restart_only.join(" / ")
                        );
                    }
                }

                // 更新配置和修改时间
                {
                    let mut current_config = self.config.write().await;
                    *current_config = new_config;
                }
                {
                    let mut last_modified = self.config_last_modified.write().await;
                    *last_modified = Some(current_modified);
                }
                // 重载成功，清除失败签名
                {
                    let mut failed = self.config_failed_signature.write().await;
                    *failed = None;
                }

                // 同步更新时区提供者与运行用户（配置热重载后保持一致）
                {
                    let latest = self.config.read().await;
                    *self.timezone_provider.write().await =
                        TimezoneProvider::new(latest.timezone.clone());
                    *self.users.write().await = latest.users.clone();
                }
                // 清除编译缓存，让新配置的 Cron 立即生效
                self.schedules.clear().await;
                // 锚点基准随表达式一并作废：新表达式无法继承「上次处理到哪」，
                // 下一轮以最新锚点重新播种，因此重载后不会补跑任何计划点
                self.last_anchors.write().await.clear();

                // 同步开机触发条目：已登记的重算延时、删除的丢弃、新增的不登记
                self.sync_boot_tasks().await;

                log::info!(
                    "配置文件已成功重新加载，共 {} 个任务，其中 {} 个已启用",
                    self.config.read().await.task_count(),
                    self.config.read().await.enabled_task_count()
                );
                true
            }
            Err(e) => {
                if !same_failed_file {
                    log::error!("重新加载配置文件失败: {}，保持原有配置", e);
                }
                // 只记录失败签名，绝不推进成功基准：
                // 旧实现把 current_modified 写入基准，修复后若写回相同 mtime
                // （部分编辑器/拷贝场景）将永久漏重载。现在每轮都重试，
                // 且相同 mtime+大小覆盖修复也能立即恢复。
                record_failure!();
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TaskConfig;
    use crate::scheduler::test_support::*;
    use std::sync::Arc;

    /// 回归：解析失败/校验失败不得推进成功基准，修复后必须能自动重载；
    /// 同一份坏配置每轮仍会重试（保证相同 mtime 覆盖修复也可恢复）。
    #[tokio::test]
    async fn test_reload_failure_keeps_baseline_and_recovers_after_fix() {
        let dir = ReloadTempDir::new();
        let config_path = dir.config_path();
        std::fs::write(&config_path, valid_reload_toml("taskA")).unwrap();

        let config = TaskConfig::from_file(&config_path).unwrap();
        let scheduler = Scheduler::new(
            config,
            Arc::new(reload_test_logger()),
            10,
            config_path.clone(),
        );

        // 首轮只初始化基准
        assert!(!scheduler.check_and_reload_config_if_modified().await);
        let baseline = *scheduler.config_last_modified.read().await;
        assert!(baseline.is_some());

        // 1) 写入语法损坏的配置：重载失败、保持原配置、基准不变
        wait_for_mtime_tick();
        std::fs::write(&config_path, "this is = = not valid toml [[[\n").unwrap();
        assert!(
            !scheduler.check_and_reload_config_if_modified().await,
            "解析失败应返回 false"
        );
        assert_eq!(
            *scheduler.config_last_modified.read().await,
            baseline,
            "解析失败不得推进成功基准（旧实现 bug：会永久漏掉同 mtime 修复）"
        );
        assert!(scheduler.config_failed_signature.read().await.is_some());
        assert!(scheduler.config.read().await.tasks.contains_key("taskA"));

        // 2) 同一份坏配置再来一轮（mtime 未变）：仍失败、基准不变（每轮重试是有意设计）
        assert!(!scheduler.check_and_reload_config_if_modified().await);
        assert_eq!(*scheduler.config_last_modified.read().await, baseline);

        // 3) 修复为合法新配置：重载成功并应用，失败签名清除
        wait_for_mtime_tick();
        std::fs::write(&config_path, valid_reload_toml("taskB")).unwrap();
        assert!(
            scheduler.check_and_reload_config_if_modified().await,
            "修复后应成功重载"
        );
        {
            let current = scheduler.config.read().await;
            assert!(current.tasks.contains_key("taskB"));
            assert!(!current.tasks.contains_key("taskA"));
        }
        assert!(scheduler.config_failed_signature.read().await.is_none());
    }

    /// 回归：合法 TOML 但结构校验失败（concurrency_limit=0）同样不得推进基准，
    /// 修正后可恢复。
    #[tokio::test]
    async fn test_reload_validation_failure_keeps_baseline_and_recovers() {
        let dir = ReloadTempDir::new();
        let config_path = dir.config_path();
        std::fs::write(&config_path, valid_reload_toml("taskA")).unwrap();

        let config = TaskConfig::from_file(&config_path).unwrap();
        let scheduler = Scheduler::new(
            config,
            Arc::new(reload_test_logger()),
            10,
            config_path.clone(),
        );
        assert!(!scheduler.check_and_reload_config_if_modified().await);
        let baseline = *scheduler.config_last_modified.read().await;

        wait_for_mtime_tick();
        // 根级键必须出现在任何表头之前
        let bad = format!("concurrency_limit = 0\n{}", valid_reload_toml("taskA"));
        std::fs::write(&config_path, bad).unwrap();
        assert!(!scheduler.check_and_reload_config_if_modified().await);
        assert_eq!(
            *scheduler.config_last_modified.read().await,
            baseline,
            "校验失败不得推进成功基准"
        );
        assert!(scheduler.config_failed_signature.read().await.is_some());

        wait_for_mtime_tick();
        std::fs::write(&config_path, valid_reload_toml("taskC")).unwrap();
        assert!(scheduler.check_and_reload_config_if_modified().await);
        assert!(scheduler.config.read().await.tasks.contains_key("taskC"));
        assert!(scheduler.config_failed_signature.read().await.is_none());
    }

    /// 回归：失败签名（mtime+大小）与当前文件恰好相同但内容已修复时，    /// 重试仍应解析成功并应用（签名只用于抑制日志，不阻断重试）。
    #[tokio::test]
    async fn test_reload_retries_even_when_failure_signature_matches() {
        let dir = ReloadTempDir::new();
        let config_path = dir.config_path();
        std::fs::write(&config_path, valid_reload_toml("taskA")).unwrap();
        let config = TaskConfig::from_file(&config_path).unwrap();
        let scheduler = Scheduler::new(
            config,
            Arc::new(reload_test_logger()),
            10,
            config_path.clone(),
        );
        assert!(!scheduler.check_and_reload_config_if_modified().await);
        let baseline = scheduler
            .config_last_modified
            .read()
            .await
            .expect("基准已初始化");

        // 写入修复后的新配置，并把失败签名伪造成与当前文件完全一致
        wait_for_mtime_tick();
        std::fs::write(&config_path, valid_reload_toml("taskD")).unwrap();
        let metadata = std::fs::metadata(&config_path).unwrap();
        let mtime = metadata.modified().unwrap();
        assert_ne!(baseline, mtime, "测试前提：新文件 mtime 与基准不同");
        *scheduler.config_failed_signature.write().await = Some((mtime, metadata.len()));

        assert!(
            scheduler.check_and_reload_config_if_modified().await,
            "即使失败签名匹配，内容修复后仍应被重试并成功应用"
        );
        assert!(scheduler.config.read().await.tasks.contains_key("taskD"));
    }

    /// `[log] level` 是运行时开关：热重载必须立即改写级别，而不是要求重启。
    #[tokio::test]
    async fn test_reload_switches_log_level_without_restart() {
        let dir = ReloadTempDir::new();
        let config_path = dir.config_path();
        std::fs::write(
            &config_path,
            format!("[log]\nlevel = \"info\"\n{}", valid_reload_toml("taskA")),
        )
        .unwrap();

        let config = TaskConfig::from_file(&config_path).unwrap();
        let logger = Arc::new(reload_test_logger());
        logger.set_max_level(log::LevelFilter::Info);
        let scheduler = Scheduler::new(config, logger.clone(), 10, config_path.clone());

        assert!(!scheduler.check_and_reload_config_if_modified().await);
        assert_eq!(logger.current_max_level(), log::LevelFilter::Info);

        wait_for_mtime_tick();
        std::fs::write(
            &config_path,
            format!("[log]\nlevel = \"debug\"\n{}", valid_reload_toml("taskA")),
        )
        .unwrap();

        assert!(scheduler.check_and_reload_config_if_modified().await);
        assert_eq!(
            logger.current_max_level(),
            log::LevelFilter::Debug,
            "配置里的 level 变更应热生效"
        );
    }

    /// 命令行 `--log-level` 优先级更高：热重载识别到锁定后必须**拒绝**改写级别，
    /// 否则「为了排障临时开 debug」会被一次无关的配置保存悄悄关掉。
    #[tokio::test]
    async fn test_reload_keeps_cli_level_when_locked() {
        let dir = ReloadTempDir::new();
        let config_path = dir.config_path();
        std::fs::write(
            &config_path,
            format!("[log]\nlevel = \"info\"\n{}", valid_reload_toml("taskA")),
        )
        .unwrap();

        let config = TaskConfig::from_file(&config_path).unwrap();
        let logger = Arc::new(reload_test_logger());
        logger.set_max_level(log::LevelFilter::Debug);
        logger.mark_level_from_cli();
        let scheduler = Scheduler::new(config, logger.clone(), 10, config_path.clone());

        assert!(!scheduler.check_and_reload_config_if_modified().await);

        wait_for_mtime_tick();
        std::fs::write(
            &config_path,
            format!("[log]\nlevel = \"error\"\n{}", valid_reload_toml("taskA")),
        )
        .unwrap();

        assert!(scheduler.check_and_reload_config_if_modified().await);
        assert_eq!(
            logger.current_max_level(),
            log::LevelFilter::Debug,
            "命令行锁定的级别不得被配置文件热重载改写"
        );
        // 配置本身仍然被应用（级别只是运行参数，不影响任务定义）
        assert!(scheduler.config.read().await.tasks.contains_key("taskA"));
    }
}
