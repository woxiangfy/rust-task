//! 一轮调度检查：把 cron 锚点变成实际投递。
//!
//! 两个阶段（每个 "任务:cron" key）：锚点登记 → 到期投递。
//! 命中 cron 触发点的锚点登记为 `PendingFire`（可能带随机抖动延迟），
//! `run_at <= now` 时投递给执行器；错过的计划点按任务 `missed_run` 策略丢弃告警或立即补跑一次。

use super::jitter::random_delay_secs;
use super::trigger::{drain_due_fires, AnchorProgress, PendingFire};
use super::Scheduler;
use crate::config::{MissedRunPolicy, Task};

impl Scheduler {
    /// 检查并执行任务
    ///
    /// 每轮三个阶段（每个 "任务:cron" key）：
    /// 0. 漏触发检测：对比「上次处理的锚点」与「当前最新锚点」，中间的计划点已无法按
    ///    ±1 秒窗口命中，按任务 `missed_run` 策略丢弃（告警）或立即补跑一次；
    /// 1. 锚点登记：当前秒命中 cron 触发点（±1 秒窗口）时，若该锚点尚未登记，
    ///    掷一次随机延迟生成 `PendingFire`，此刻并不执行；
    /// 2. 到期投递：`run_at <= now` 的计划立即投递执行，并从状态中清除。
    pub(super) async fn check_and_execute_tasks(&self) {
        // 阶段 0：开机触发。deadline 相对本进程启动、与 cron 无关，先于 cron 处理；
        // 若排在 cron 之后，一个耗时长的 cron 循环会把 boot 延时一并推迟。
        self.fire_boot_triggers().await;

        // 使用配置的时区获取当前时间
        let now = self.timezone_provider.read().await.now();
        let now_without_nanos = now
            .with()
            .subsec_nanosecond(0)
            .build()
            .expect("清零纳秒不会失败");

        let config = self.config.read().await;
        let mut pending = self.pending_fires.write().await;
        // 本轮到期、需在锁外投递的任务（每个到期计划对应一次执行）
        let mut due_tasks: Vec<(Task, String, PendingFire)> = Vec::new();

        for task in config.tasks.values() {
            if !task.enabled {
                continue;
            }

            for cron_expr in &task.cron {
                let task_key = format!("{}:{}", task.name, cron_expr);

                // 阶段0：漏触发检测。必须在锚点登记之前——
                // 最新锚点仍落在 ±1 秒窗口内时属于「准时」，交给阶段1，
                // 否则同一次计划点会被补跑与正常投递各执行一遍。
                let last = self.last_anchors.read().await.get(&task_key).cloned();
                match self
                    .schedules
                    .advance(cron_expr, last, now_without_nanos.clone())
                    .await
                {
                    // 无新计划点：不推进基准
                    AnchorProgress::Idle => {}
                    // 首次见到该 key（启动/重载后的第一轮）：只播种，不补跑——
                    // 程序未运行期间的计划点不属于「错过」，补跑等于凭空多跑一次
                    AnchorProgress::Seed { on_time } => {
                        let baseline = on_time.unwrap_or_else(|| now_without_nanos.clone());
                        self.last_anchors
                            .write()
                            .await
                            .insert(task_key.clone(), baseline);
                    }
                    AnchorProgress::OnTime(anchor) => {
                        self.last_anchors
                            .write()
                            .await
                            .insert(task_key.clone(), anchor);
                    }
                    AnchorProgress::Missed {
                        first,
                        latest,
                        missed,
                        capped,
                        on_time,
                    } => {
                        // 基准推进到「本轮窗口内锚点」或「最后一个错过的锚点」：
                        // 这段区间已处置完毕，不推进会在下一轮被重复判为「错过」
                        let baseline = on_time.unwrap_or_else(|| latest.clone());
                        self.last_anchors
                            .write()
                            .await
                            .insert(task_key.clone(), baseline);
                        let count_label = if capped {
                            format!("至少 {} 个计划点", missed)
                        } else {
                            format!("{} 个计划点", missed)
                        };
                        match task.missed_run {
                            MissedRunPolicy::Catchup => {
                                log::warn!(
                                    "任务 '{}' 错过 {}（{} ~ {}），按 missed_run=catchup 立即补跑一次 (Cron: {})",
                                    task.name,
                                    count_label,
                                    first,
                                    latest,
                                    cron_expr
                                );
                                pending.entry(task_key.clone()).or_default().push(
                                    PendingFire::immediate(latest, now_without_nanos.clone()),
                                );
                                #[cfg(test)]
                                self.catchup_count
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            MissedRunPolicy::Skip => {
                                log::warn!(
                                    "任务 '{}' 错过 {}（{} ~ {}），按 missed_run=skip 丢弃，等待下一个计划点 (Cron: {})",
                                    task.name,
                                    count_label,
                                    first,
                                    latest,
                                    cron_expr
                                );
                            }
                        }
                    }
                }

                // 阶段1：命中新锚点时登记抖动计划（同一锚点只掷一次随机数）
                if let Some(anchor) = self
                    .schedules
                    .current_trigger_at(cron_expr, now_without_nanos.clone())
                    .await
                {
                    let fires = pending.entry(task_key.clone()).or_default();
                    if !fires.iter().any(|fire| fire.anchor == anchor) {
                        let delay_secs = {
                            let mut rng = self
                                .rng
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            random_delay_secs(task.jitter_secs, &mut rng)
                        };
                        // run_at 由 PendingFire::new 统一计算，此处直接取实例值，避免重复推导
                        let fire = PendingFire::new(anchor.clone(), delay_secs);
                        if delay_secs > 0 {
                            log::info!(
                                "任务 '{}' 命中计划点 {}，随机延迟 {} 秒，实际将于 {} 执行 (Cron: {})",
                                task.name,
                                anchor,
                                delay_secs,
                                fire.run_at,
                                cron_expr
                            );
                        } else {
                            log::info!("触发任务: {} (Cron: {})", task.name, cron_expr);
                        }
                        fires.push(fire);
                    }
                }

                // 阶段2：取出到期计划投递，并清除已空的 key
                let mut remove_key = false;
                if let Some(fires) = pending.get_mut(&task_key) {
                    for fire in drain_due_fires(fires, now_without_nanos.clone()) {
                        // delay=0 的正常计划本轮登记本轮投递，"触发任务" 日志已在登记时输出；
                        // 补跑的告警同样已在阶段0输出，这里只补一条抖动延迟到期的说明
                        if !fire.catchup && fire.run_at > fire.anchor {
                            log::info!(
                                "抖动延迟结束，执行任务: {} (Cron: {}, 计划时刻 {})",
                                task.name,
                                cron_expr,
                                fire.run_at
                            );
                        }
                        due_tasks.push((task.clone(), cron_expr.clone(), fire));
                    }
                    remove_key = fires.is_empty();
                }
                if remove_key {
                    pending.remove(&task_key);
                }
            }
        }

        drop(pending);
        drop(config);

        // 在锁外投递执行（并发信号量与运行状态追踪完全复用既有逻辑）
        for (task, cron_expr, _fire) in due_tasks {
            self.execute_task_async(task, cron_expr);
        }
    }

    /// 投递已到期的开机触发任务。
    ///
    /// `poll_due` 返回时即已置 `fired`：任务若刚好被热重载删除，宁可漏跑一次，
    /// 也不在后续轮次里重复投递。
    async fn fire_boot_triggers(&self) {
        let now = std::time::Instant::now();
        let due = self.boot.poll_due(now);
        if due.is_empty() {
            return;
        }

        // 距系统开机的秒数，仅用于日志；判定未通过时 registry 里本就不会有条目
        let os_age = self.boot.boot_age_secs(now);

        let ready: Vec<(Task, u64)> = {
            let config = self.config.read().await;
            due.into_iter()
                .filter_map(|(key, delay)| {
                    match config
                        .tasks
                        .values()
                        .find(|task| task.enabled && task.name == key)
                    {
                        Some(task) => Some((task.clone(), delay)),
                        None => {
                            log::info!(
                                "任务 '{}' 的开机触发已到期，但任务已不存在或已禁用，跳过",
                                key
                            );
                            None
                        }
                    }
                })
                .collect()
        };

        for (task, delay) in ready {
            match os_age {
                Some(age) => log::info!(
                    "任务 '{}' 开机触发执行（程序启动后 {} 秒，距开机 {} 秒）",
                    task.name,
                    delay,
                    age
                ),
                None => log::info!(
                    "任务 '{}' 开机触发执行（程序启动后 {} 秒）",
                    task.name,
                    delay
                ),
            }
            self.execute_task_async(task, "@boot".to_string());
        }
    }
}
