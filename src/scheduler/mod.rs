//! Cron 调度器。
//!
//! 子模块各管一件事，本文件只做装配与生命周期：
//!
//! | 子模块 | 职责 |
//! |--------|------|
//! | [`trigger`] | cron 解析缓存、当前/下一次触发点、待触发计划 |
//! | [`jitter`] | 抖动随机延迟（SplitMix64） |
//! | [`tick`] | 一轮调度检查（锚点登记 → 到期投递） |
//! | [`reload`] | 配置文件热重载检测 |
//!
//! 依赖方向：子模块之间不互相依赖，只有 `tick` 组合 `trigger`/`jitter`；
//! 本文件依赖全部子模块，子模块只通过 `super::Scheduler` 使用调度器状态。

mod jitter;
mod reload;
mod tick;
mod trigger;

#[cfg(test)]
mod test_support;

use crate::boot::{self, BootDecision, BootRegistry, RearmOutcome};
use crate::config::{Task, TaskConfig, TimezoneProvider, UserConfig};
use crate::logger::TaskLogger;
use crate::task_executor::TaskExecutor;
use crate::time::SchedulerTime;
use jitter::SplitMix64;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{RwLock, Semaphore};
use tokio::time::sleep;
use trigger::{earliest_pending_run_at, PendingFires, ScheduleCache};

/// Cron调度器
pub struct Scheduler {
    config: Arc<RwLock<TaskConfig>>,
    executor: Arc<TaskExecutor>,
    logger: Arc<TaskLogger>,
    running: Arc<RwLock<bool>>,
    /// 各 cron 锚点已登记、等待随机延迟到期执行的计划
    pending_fires: Arc<RwLock<PendingFires>>,
    /// 抖动延迟随机数生成器（锁内仅做纳秒级整数运算，不跨 await 持有）
    rng: std::sync::Mutex<SplitMix64>,
    /// 并发执行的任务数量限制
    concurrency_limit: usize,
    /// 用于限制并发的信号量
    semaphore: Arc<Semaphore>,
    /// 正在运行的任务ID集合
    running_tasks: Arc<RwLock<std::collections::HashSet<String>>>,
    /// 时区提供者（配置重载后可更新）
    timezone_provider: Arc<RwLock<TimezoneProvider>>,
    /// 运行用户定义（与 executor 共享，配置重载后可更新）
    users: Arc<RwLock<HashMap<String, UserConfig>>>,
    /// cron 解析缓存（见 [`trigger::ScheduleCache`]）
    schedules: ScheduleCache,
    /// 各 "任务:cron" 键最近一次已处理（含主动跳过）的 cron 锚点。
    ///
    /// 只用于漏触发判定：与 `pending_fires` 的区别是「处理过」包含跳过，
    /// 且**不随计划被投递而清除**——否则下一次唤醒就无从判断中间漏了几个锚点。
    /// 配置重载时清空：旧表达式下的锚点基准对新表达式没有意义。
    last_anchors: Arc<RwLock<HashMap<String, SchedulerTime>>>,
    /// 配置文件路径
    config_path: String,
    /// 配置文件上次成功应用的修改时间
    config_last_modified: Arc<RwLock<Option<SystemTime>>>,
    /// 开机触发：启动时一次性判定「是否刚开机」，之后按「程序启动 + N 秒」排期。
    ///
    /// 判定结果在本结构内冻结，热重载不会重算——否则改配置就等于开了一个
    /// 绕过「刚开机」门控的隐式手动触发入口。
    boot: Arc<BootRegistry>,
    /// 最近一次重载失败的配置文件签名：(修改时间, 文件字节数)。
    /// 失败时绝不推进 config_last_modified（否则修复后若写回相同 mtime 将永久漏重载），
    /// 而是保留快速重试：每个检测周期仍重新解析（配置文件很小，成本可忽略），
    /// 仅当签名与上次失败完全一致时抑制重复错误日志，避免坏配置刷屏；
    /// 内容被修复（即使 mtime/大小恰好不变）时重试会直接成功并应用。
    config_failed_signature: Arc<RwLock<Option<(SystemTime, u64)>>>,
    /// 测试用：累计「漏触发补跑」次数。
    ///
    /// 补跑最终表现为一次普通任务执行，与正常触发在工作状态上不可区分；
    /// 想要断言「catchup 确实补跑了一次、skip 一次都没补」，只能单独计数。
    #[cfg(test)]
    catchup_count: std::sync::atomic::AtomicUsize,
}

/// 配置里是否存在需要参与开机触发的启用任务。
///
/// 用它避免在"根本没人用开机触发"的配置上做一次进程快照（`services.exe` 查找）。
fn has_boot_tasks(config: &TaskConfig) -> bool {
    config
        .tasks
        .values()
        .any(|task| task.enabled && task.boot_delay_secs.is_some())
}

impl Scheduler {
    /// 创建新的调度器
    ///
    /// 开机时刻从系统读取（`services.exe` 创建时间）。只有配置里真的存在开机触发任务时
    /// 才会去查询，避免无谓的进程快照；测试请用 [`Self::new_with_boot_time`] 注入。
    pub fn new(
        config: TaskConfig,
        logger: Arc<TaskLogger>,
        concurrency_limit: usize,
        config_path: String,
    ) -> Self {
        let boot_unix = if has_boot_tasks(&config) {
            boot::boot_time_unix()
        } else {
            None
        };
        Self::new_with_boot_time(config, logger, concurrency_limit, config_path, boot_unix)
    }

    /// 创建调度器，开机时刻由调用方注入（`None` 表示"取不到"）。
    ///
    /// `boot_unix` 是只读输入：判定在此一次性完成并冻结，运行中不会再次读取系统时间，
    /// 因此测试可以完全脱离真实开机状态。
    pub fn new_with_boot_time(
        config: TaskConfig,
        logger: Arc<TaskLogger>,
        concurrency_limit: usize,
        config_path: String,
        boot_unix: Option<i64>,
    ) -> Self {
        // 开机触发的排期基准：本进程启动时刻。
        // 与真实进程启动相差一次配置加载的耗时（通常远小于 1 秒），对秒级延时无影响。
        let process_start = Instant::now();

        let boot_decision = if has_boot_tasks(&config) {
            boot::decide(boot_unix, boot::now_unix(), config.boot_window_secs)
        } else {
            BootDecision::Disabled
        };

        let timezone_provider =
            Arc::new(RwLock::new(TimezoneProvider::new(config.timezone.clone())));
        let users = Arc::new(RwLock::new(config.users.clone()));

        Self {
            config: Arc::new(RwLock::new(config)),
            executor: Arc::new(TaskExecutor::new(logger.clone(), users.clone())),
            logger,
            running: Arc::new(RwLock::new(false)),
            pending_fires: Arc::new(RwLock::new(HashMap::new())),
            // 以当前系统时间纳秒作为随机种子；时钟早于 1970 年时回退固定种子，避免 panic
            rng: std::sync::Mutex::new(SplitMix64::new(
                SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0x57a5_f00d),
            )),
            concurrency_limit,
            semaphore: Arc::new(Semaphore::new(concurrency_limit)),
            running_tasks: Arc::new(RwLock::new(std::collections::HashSet::new())),
            timezone_provider,
            users,
            schedules: ScheduleCache::new(),
            last_anchors: Arc::new(RwLock::new(HashMap::new())),
            config_path,
            config_last_modified: Arc::new(RwLock::new(None)),
            config_failed_signature: Arc::new(RwLock::new(None)),
            boot: Arc::new(BootRegistry::new(boot_decision, process_start)),
            #[cfg(test)]
            catchup_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// 获取当前未完成的任务数量：已开始执行的 + 已派发但仍在排队等待并发许可的。
    ///
    /// 停机判定依赖这个语义——排队中的任务随时会真正启动，必须计入，
    /// 否则 `wait_for_running_tasks` 会误判"已无任务"而提前返回。
    pub async fn get_running_task_count(&self) -> usize {
        self.running_tasks.read().await.len()
    }

    /// 启动调度器
    pub async fn start(&self) {
        let mut running = self.running.write().await;
        if *running {
            log::warn!("调度器已经在运行");
            return;
        }
        *running = true;
        drop(running);

        log::info!(
            "调度器启动，并发限制: {}，时区: {}",
            self.concurrency_limit,
            self.timezone_provider.read().await.name()
        );

        // 初始化配置文件修改时间
        self.check_and_reload_config_if_modified().await;

        // 开机判定与登记：整个进程生命周期只做这一次
        self.init_boot_triggers().await;

        loop {
            // 检查是否应该停止
            {
                let running = self.running.read().await;
                if !*running {
                    break;
                }
            }

            // 检查配置文件是否被修改
            if self.check_and_reload_config_if_modified().await {
                // 配置已重新加载，清除尚未到期的抖动计划（新锚点才使用新配置）
                self.pending_fires.write().await.clear();
                log::debug!("配置文件已重新加载，待触发计划已清除");
            }

            // 检查并执行任务
            self.check_and_execute_tasks().await;

            // 计算下次检查的等待时间（优化：动态休眠到下一个任务触发时间）
            let wait_duration = self.calculate_next_wait_duration().await;

            // 在等待期间定期检查是否需要停止
            let mut waited = Duration::from_secs(0);
            let check_interval = Duration::from_secs(1);
            // 跟踪任务运行状态，当所有任务完成时触发日志轮换检查
            let mut had_running_tasks = self.get_running_task_count().await > 0;

            while waited < wait_duration {
                // 停止标志一出现就跳出等待循环，收尾统一交给下方的收尾块。
                // 注意不能在这里 `return`：那会导致从外层循环 break 的路径绕过收尾
                // （早前只有本分支等运行中任务，stop() 落在 sleep 期间时任务收尾被跳过）
                if !*self.running.read().await {
                    break;
                }

                let sleep_time = std::cmp::min(check_interval, wait_duration - waited);
                sleep(sleep_time).await;
                waited += sleep_time;

                // 所有任务刚执行完毕时，触发日志轮换检查（内部有5分钟限流）
                let current_running = self.get_running_task_count().await;
                if had_running_tasks && current_running == 0 {
                    self.logger.check_rotation();
                }
                had_running_tasks = current_running > 0;
            }
        }

        // 停机收尾（唯一的退出路径）：等运行中/排队中的任务收尾，
        // 超时（30 秒）后强制终止其进程。
        // 两条退出路径——「循环顶部发现标志」与「等待循环中发现标志」——都必须经过
        // 这里：早前只有等待循环里的分支做了等待，`stop()` 若落在 1 秒 sleep 期间，
        // 任务会被直接丢弃（进程句柄随运行时销毁，日志里留下没有 TASK_END 的任务）。
        log::info!("调度器正在停止，等待正在运行的任务完成...");
        self.wait_for_running_tasks().await;
        log::info!("调度器已停止");
    }

    /// 启动时的一次性开机判定与登记。
    ///
    /// 判定口径：`当前时刻 - 系统开机时刻 <= boot_window_secs` → 刚开机。
    /// 判定通过后，任务在**本进程启动后 `boot_delay_secs` 秒**执行一次；
    /// 不通过则本次运行完全不参与，连 deadline 都不登记。
    async fn init_boot_triggers(&self) {
        let window = self.config.read().await.boot_window_secs;

        match self.boot.decision() {
            // 没有任何开机触发任务：不必刷一条"未参与"的日志
            BootDecision::Disabled => return,
            BootDecision::Unavailable => {
                log::warn!(
                    "无法读取系统开机时刻（services.exe 创建时间），本次运行不参与开机触发；重启服务可重试"
                );
                return;
            }
            BootDecision::NotInWindow {
                boot_unix,
                age_secs,
            } => {
                log::info!(
                    "开机判定：开机于 {}，距现在 {}，超过窗口 {} 秒 → 本次运行不参与开机触发",
                    boot::fmt_ts(boot_unix),
                    boot::fmt_age(age_secs),
                    window
                );
                return;
            }
            BootDecision::InWindow {
                boot_unix,
                age_secs,
                clock_skew,
            } => {
                log::info!(
                    "开机判定：开机于 {}，距现在 {}，在窗口 {} 秒内 → 判定为刚开机",
                    boot::fmt_ts(boot_unix),
                    boot::fmt_age(age_secs),
                    window
                );
                if clock_skew {
                    log::warn!("系统时间早于开机时刻（可能尚未校准时间），按刚开机处理");
                }
            }
        }

        // 先在锁内收集，再在锁外登记：登记会打日志，不必持锁
        let pending: Vec<(String, u64)> = {
            let config = self.config.read().await;
            config
                .tasks
                .values()
                .filter(|task| task.enabled)
                .filter_map(|task| task.boot_delay_secs.map(|delay| (task.name.clone(), delay)))
                .collect()
        };

        for (name, delay) in pending {
            if self.boot.arm(&name, delay).is_some() {
                log::info!(
                    "任务 '{}' 开机触发已登记：程序启动后 {} 秒执行",
                    name,
                    delay
                );
            }
        }
    }

    /// 热重载后同步开机触发条目。
    ///
    /// 只按最新配置重算**已登记**任务的延时；热重载新增的任务不登记——
    /// "程序启动后 N 秒"的基准早已过去，此时登记会立刻执行一次，等同于隐式手动触发。
    async fn sync_boot_tasks(&self) {
        let (alive, current): (HashSet<String>, Vec<(String, u64)>) = {
            let config = self.config.read().await;
            let mut alive = HashSet::new();
            let mut current = Vec::new();
            for task in config.tasks.values() {
                if let Some(delay) = task.boot_delay_secs {
                    if task.enabled {
                        alive.insert(task.name.clone());
                        current.push((task.name.clone(), delay));
                    }
                }
            }
            (alive, current)
        };

        if !self.boot.is_armed() {
            // 本次运行判定未通过（或启动时根本没有开机任务）时，热重载新增的开机任务
            // 一定不会执行。这里必须留一条日志：否则用户改完配置看不到任何反馈，
            // 只能在下次开机时凭运气发现「原来要重启程序」。
            if !current.is_empty() {
                log::info!(
                    "本次运行未参与开机触发（启动时未判定为刚开机或无开机任务），{} 个开机任务需重启程序后才会生效",
                    current.len()
                );
            }
            return;
        }

        for (name, delay) in current {
            match self.boot.rearm(&name, delay) {
                RearmOutcome::NotRegistered => log::info!(
                    "任务 '{}' 是热重载新增的开机触发，本次运行不参与（需重启程序）",
                    name
                ),
                RearmOutcome::Updated => {
                    log::info!("任务 '{}' 的开机触发延时已更新为 {} 秒", name, delay)
                }
                RearmOutcome::Unchanged | RearmOutcome::Fired => {}
            }
        }

        // 删除或禁用掉的任务不再占着 deadline，否则会空转唤醒
        self.boot.retain(&alive);
    }

    /// 等待所有未完成的任务（含排队等待并发许可的）结束，超时后强制终止其进程
    async fn wait_for_running_tasks(&self) {
        let max_wait = Duration::from_secs(30);
        let start = std::time::Instant::now();

        while start.elapsed() < max_wait {
            let count = self.get_running_task_count().await;
            if count == 0 {
                log::debug!("所有任务已完成");
                return;
            }
            log::debug!("等待 {} 个任务完成（含排队等待并发许可的）...", count);
            sleep(Duration::from_secs(1)).await;
        }

        let remaining = self.get_running_task_count().await;
        log::warn!("等待超时，强制终止剩余 {} 个任务的进程", remaining);
        // 只终止任务启动后新增的进程，避免误杀系统中预存的同名进程
        self.executor.terminate_all().await;
    }

    /// 计算下次检查的等待时间
    async fn calculate_next_wait_duration(&self) -> Duration {
        // 使用配置的时区获取当前时间
        let now = self.timezone_provider.read().await.now();
        let config = self.config.read().await;

        let mut min_wait = Duration::from_secs(60); // 默认最小等待60秒

        for task in config.tasks.values() {
            if !task.enabled {
                continue;
            }

            for cron_expr in &task.cron {
                if let Some(next_time) =
                    self.schedules.next_trigger_at(cron_expr, now.clone()).await
                {
                    let diff = crate::time::diff_millis(&next_time, &now);
                    let diff_secs = diff as f64 / 1000.0;

                    // 每轮 tick 都会走一遍，逐任务落 DEBUG 会把日志刷满 → 降到 TRACE
                    log::trace!(
                        "任务 '{}' | Cron: '{}' | 下次执行: {} (约 {:.1} 秒后)",
                        task.name,
                        cron_expr,
                        next_time,
                        diff_secs
                    );

                    if diff > 0 && (diff as u128) < min_wait.as_millis() {
                        min_wait = Duration::from_millis(diff as u64);
                    }
                }
            }
        }

        // 抖动计划的最早到期时刻同样需要唤醒，否则会睡过随机延迟的执行点
        let pending = self.pending_fires.read().await;
        if let Some(run_at) = earliest_pending_run_at(&pending) {
            let diff = crate::time::diff_millis(&run_at, &now);
            log::debug!(
                "最早抖动计划到期: {} (约 {:.1} 秒后)",
                run_at,
                diff as f64 / 1000.0
            );
            if diff <= 0 {
                // 理论上到期计划已在本轮检查中投递；防御性地保证 1 秒内重醒
                min_wait = Duration::from_secs(1);
            } else if (diff as u128) < min_wait.as_millis() {
                min_wait = Duration::from_millis(diff as u64);
            }
        }

        // 开机触发的 deadline 同样需要唤醒：默认 60 秒休眠会把 boot_delay_secs=5
        // 拖成"启动后 60 秒"才执行，延时参数直接失真
        if let Some(deadline) = self.boot.next_deadline() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // 到期未投递（理论上 tick 已处理）：防御性地 1 秒内重醒
                min_wait = Duration::from_secs(1);
            } else if remaining < min_wait {
                min_wait = remaining;
            }
        }

        log::debug!("下次调度检查: {:.1} 秒后", min_wait.as_secs_f64());

        // 确保至少等待1秒，避免忙等待
        std::cmp::max(min_wait, Duration::from_secs(1))
    }

    /// 停止调度器
    pub async fn stop(&self) {
        let mut running = self.running.write().await;
        *running = false;
    }

    /// 异步执行任务（带并发控制和状态追踪）
    ///
    /// `trigger` 是触发来源标签：cron 传表达式本身，开机触发传 `"@boot"`。
    /// 它只用于任务键与日志，不参与执行逻辑。
    fn execute_task_async(&self, task: Task, trigger: String) {
        let executor = self.executor.clone();
        let logger = self.logger.clone();
        let semaphore = self.semaphore.clone();
        let running_tasks = self.running_tasks.clone();

        // 生成唯一任务ID（系统时钟早于 1970 年时回退 0，避免 panic）
        let task_key = format!(
            "{}:{}:{}",
            task.name,
            trigger,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );

        tokio::spawn(async move {
            // 先登记再排队：等待并发许可期间任务同样处于"在飞"状态。
            // 旧实现先 acquire 再登记，排队窗口内对 wait_for_running_tasks 完全不可见，
            // 停机时会读到 0 直接返回，已排队的任务在"调度器已停止"之后才开始执行。
            {
                let mut tasks = running_tasks.write().await;
                tasks.insert(task_key.clone());
            }

            // 获取信号量许可
            let permit = match semaphore.acquire().await {
                Ok(p) => p,
                Err(e) => {
                    log::error!("获取并发许可失败: {}", e);
                    running_tasks.write().await.remove(&task_key);
                    return;
                }
            };

            log::debug!(
                "任务开始执行: {} (剩余并发许可: {})",
                task.name,
                semaphore.available_permits()
            );

            // 执行任务
            let result = executor.execute_task(&task).await;

            if let Err(e) = result {
                logger.log_error(&task.name, &format!("任务执行失败: {}", e));
            }

            // 取消注册任务
            {
                let mut tasks = running_tasks.write().await;
                tasks.remove(&task_key);
            }

            // 释放信号量许可
            drop(permit);

            log::debug!(
                "任务执行完成: {} (剩余并发许可: {})",
                task.name,
                semaphore.available_permits()
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TaskConfig;
    use crate::scheduler::test_support::{no_wait_task_toml, reload_test_logger, ReloadTempDir};

    /// 回归：等待并发许可的任务必须立刻计入"未完成"，不能等到拿到许可才登记。
    ///
    /// 旧实现先 `semaphore.acquire()` 再写 `running_tasks`，排队窗口内对
    /// `wait_for_running_tasks` 完全不可见 → 停机时读到 0 直接返回，
    /// 已排队的任务会在"调度器已停止"之后才开始执行。
    #[tokio::test]
    async fn test_queued_task_counted_before_permit() {
        let dir = ReloadTempDir::new();
        let config_path = dir.config_path();
        std::fs::write(&config_path, no_wait_task_toml()).unwrap();
        let config = TaskConfig::from_file(&config_path).unwrap();
        let scheduler = Scheduler::new(
            config,
            Arc::new(reload_test_logger()),
            1,
            config_path.clone(),
        );

        let task = scheduler
            .config
            .read()
            .await
            .tasks
            .values()
            .next()
            .cloned()
            .expect("配置里应有一个任务");

        // 占住唯一的并发许可：随后派发的任务只能排队
        let permit = scheduler.semaphore.acquire().await.unwrap();
        scheduler.execute_task_async(task, "0 * * * * *".to_string());

        let mut queued = 0;
        for _ in 0..100 {
            queued = scheduler.get_running_task_count().await;
            if queued > 0 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            queued, 1,
            "排队等待并发许可的任务应计入未完成任务数，否则停机时会漏算"
        );

        // 释放许可后任务跑完并注销
        drop(permit);
        let mut idle = false;
        for _ in 0..200 {
            if scheduler.get_running_task_count().await == 0 {
                idle = true;
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert!(idle, "任务完成后应注销运行登记");
    }

    /// 只配开机触发（无 cron）的最小配置
    fn boot_only_config(delay_secs: u64) -> TaskConfig {
        toml::from_str(&format!(
            r#"
[tasks.warmup]
name = "warmup"
boot_delay_secs = {delay_secs}

[[tasks.warmup.actions]]
path = "ping"
"#
        ))
        .expect("开机触发配置应可解析")
    }

    /// 门控：判定结果决定"要不要登记"，而不是"登记了再判断"。
    ///
    /// 判定只在启动时做一次（`init_boot_triggers`），热重载不会翻案——这是
    /// "不是程序一启动就触发"这条语义的唯一防线。
    #[tokio::test]
    async fn test_boot_gate_decides_whether_to_arm() {
        let logger = Arc::new(reload_test_logger());

        // 开机 10 秒后启动：判定为刚开机 → 登记 deadline
        let scheduler = Scheduler::new_with_boot_time(
            boot_only_config(5),
            logger.clone(),
            10,
            "unused".to_string(),
            Some(crate::boot::now_unix() - 10),
        );
        scheduler.init_boot_triggers().await;
        assert!(scheduler.boot.is_armed(), "开机 10 秒后应判定为刚开机");
        assert!(
            scheduler.boot.next_deadline().is_some(),
            "判定通过后必须登记 deadline，否则 calculate_next_wait_duration 无法提前唤醒"
        );

        // 开机 1 小时前启动：不参与 → 一个 deadline 都不登记
        let scheduler = Scheduler::new_with_boot_time(
            boot_only_config(5),
            logger.clone(),
            10,
            "unused".to_string(),
            Some(crate::boot::now_unix() - 3600),
        );
        scheduler.init_boot_triggers().await;
        assert!(
            !scheduler.boot.is_armed(),
            "开机 1 小时后应判定为不是刚开机"
        );
        assert!(
            scheduler.boot.next_deadline().is_none(),
            "门控不通过时不得留下任何 deadline"
        );

        // 取不到开机时刻：同样不参与（不回退 uptime，避免快速启动机器上误判）
        let scheduler = Scheduler::new_with_boot_time(
            boot_only_config(5),
            logger,
            10,
            "unused".to_string(),
            None,
        );
        scheduler.init_boot_triggers().await;
        assert!(!scheduler.boot.is_armed());
        assert!(scheduler.boot.next_deadline().is_none());
    }

    /// 配置里没有开机触发任务时不查询系统开机时刻（`Disabled`），也不留 deadline。
    #[tokio::test]
    async fn test_no_boot_task_means_disabled() {
        let config: TaskConfig = toml::from_str(
            r#"
[tasks.plain]
name = "plain"
cron = ["0 * * * * *"]

[[tasks.plain.actions]]
path = "ping"
"#,
        )
        .unwrap();
        let scheduler = Scheduler::new_with_boot_time(
            config,
            Arc::new(reload_test_logger()),
            10,
            "unused".to_string(),
            Some(crate::boot::now_unix()),
        );
        scheduler.init_boot_triggers().await;

        assert_eq!(scheduler.boot.decision(), BootDecision::Disabled);
        assert!(!scheduler.boot.is_armed());
    }

    /// 漏触发处置的端到端行为：skip 一次都不补跑，catchup 恰好补跑一次；
    /// 两种策略都必须推进锚点基准，否则每一轮都会把同一段区间重复判为「错过」。
    #[tokio::test]
    async fn test_missed_run_policy_controls_catchup() {
        for (policy, expect_catchup) in [("skip", 0usize), ("catchup", 1)] {
            let config: TaskConfig = toml::from_str(&format!(
                "[tasks.t]\n\
                 name = \"t\"\n\
                 cron = [\"0 0 * * * *\"]\n\
                 missed_run = \"{policy}\"\n\
                 [[tasks.t.actions]]\n\
                 path = \"whoami\"\n\
                 no_wait = true\n"
            ))
            .expect("漏触发测试配置应可解析");

            let scheduler = Scheduler::new_with_boot_time(
                config,
                Arc::new(reload_test_logger()),
                10,
                "unused".to_string(),
                None,
            );

            // 基准拨到 2 小时前，模拟「主循环停摆 / 系统休眠」后唤醒
            let key = "t:0 0 * * * *".to_string();
            let stale =
                crate::time::sub_secs(&scheduler.timezone_provider.read().await.now(), 2 * 3600);
            scheduler
                .last_anchors
                .write()
                .await
                .insert(key.clone(), stale.clone());

            scheduler.check_and_execute_tasks().await;

            assert_eq!(
                scheduler
                    .catchup_count
                    .load(std::sync::atomic::Ordering::Relaxed),
                expect_catchup,
                "missed_run={policy} 时补跑次数不符"
            );
            let baseline = scheduler
                .last_anchors
                .read()
                .await
                .get(&key)
                .cloned()
                .expect("基准必须存在");
            assert!(
                baseline > stale,
                "missed_run={policy} 也必须推进基准，否则每轮重复判定同一段错过"
            );
        }
    }

    /// 启动/重载后的第一轮只播种基准：程序没运行的时段不属于「错过」。
    #[tokio::test]
    async fn test_startup_seeds_baseline_without_catchup() {
        let config: TaskConfig = toml::from_str(
            "[tasks.t]\n\
             name = \"t\"\n\
             cron = [\"0 0 * * * *\"]\n\
             missed_run = \"catchup\"\n\
             [[tasks.t.actions]]\n\
             path = \"whoami\"\n\
             no_wait = true\n",
        )
        .unwrap();

        let scheduler = Scheduler::new_with_boot_time(
            config,
            Arc::new(reload_test_logger()),
            10,
            "unused".to_string(),
            None,
        );

        scheduler.check_and_execute_tasks().await;

        assert_eq!(
            scheduler
                .catchup_count
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "首次见到该键时只播种，不得补跑"
        );
        assert!(
            scheduler
                .last_anchors
                .read()
                .await
                .contains_key("t:0 0 * * * *"),
            "首轮必须写入播种后的基准"
        );
    }
}
