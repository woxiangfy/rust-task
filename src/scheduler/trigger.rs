//! 触发计划与 cron 解析缓存。
//!
//! 两件事：
//! - 缓存 cron 表达式的编译结果（调度主循环每轮都要用，重复解析纯属浪费）；
//! - 把「cron 锚点」变成「待执行计划」：登记、到期取出、决定下次唤醒时刻。
//!
//! 抖动延迟的取值在 [`super::jitter`]，本模块只接收已算好的延迟秒数。

use crate::cron_expr::{parse_cron, Cron};
use crate::time::{add_secs, diff_secs, sub_secs, SchedulerTime};
use std::collections::HashMap;
use tokio::sync::RwLock;

/// 单个 cron 锚点的一次抖动执行计划
#[derive(Debug, Clone)]
pub(super) struct PendingFire {
    /// cron 精确锚点（同时承担去重职责：同一锚点只生成一次计划）
    pub(super) anchor: SchedulerTime,
    /// 计划实际执行时刻 = anchor + 随机延迟
    pub(super) run_at: SchedulerTime,
    /// 是否已投递执行
    pub(super) fired: bool,
    /// 是否为「漏触发补跑」计划（日志措辞不同：它不是抖动延迟到期）
    pub(super) catchup: bool,
}

impl PendingFire {
    /// 根据锚点与随机延迟秒数创建执行计划
    pub(super) fn new(anchor: SchedulerTime, delay_secs: u64) -> Self {
        let run_at = add_secs(&anchor, delay_secs as i64);
        Self {
            anchor,
            run_at,
            fired: false,
            catchup: false,
        }
    }

    /// 漏触发补跑计划：立即执行，不再叠加抖动延迟。
    ///
    /// 补跑的目的是「尽快补上」，再等 [0, jitter_secs] 秒只会让延迟雪上加霜；
    /// 锚点仍取错过的那个，从而与正常路径共用去重键。
    pub(super) fn immediate(anchor: SchedulerTime, now: SchedulerTime) -> Self {
        Self {
            anchor,
            run_at: now,
            fired: false,
            catchup: true,
        }
    }
}

/// 单个 "任务:cron" 键的锚点推进判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AnchorProgress {
    /// 首次见到该键：只是播种基准，**不补跑**
    /// （程序启动/配置重载前的时间段没有可信的「上次处理到哪」）
    Seed {
        /// 若本轮的锚点正好落在 ±1 秒窗口内，正常投递仍由阶段1负责
        on_time: Option<SchedulerTime>,
    },
    /// 下一个计划点仍在 ±1 秒窗口内，走正常投递
    OnTime(SchedulerTime),
    /// 检测到错过的计划点（严格早于 `now - 1s`，窗口内的锚点不算错过）
    Missed {
        /// 第一个被错过的计划点
        first: SchedulerTime,
        /// 最后一个被错过的计划点（补跑用它，离现在最近，最不陈旧）
        latest: SchedulerTime,
        /// 错过的计划点个数；`capped` 时是「至少这么多」
        missed: usize,
        /// 是否因扫描上限而提前停止计数
        capped: bool,
        /// 本轮的窗口内锚点：补跑与正常投递各执行一次，互不吞并
        on_time: Option<SchedulerTime>,
    },
    /// 无新计划点（还没到下一个触发时刻）
    Idle,
}

/// 单次漏触发扫描的上限：机器休眠一整天 + 每秒触发的 cron 时，
/// 完整计数没有意义（日志只需要「至少 N 次」），循环必须能立刻结束。
pub(super) const MISSED_SCAN_LIMIT: usize = 1000;

/// 判定本轮锚点推进状态（纯函数）。
///
/// 基准 `last` 是「上次已处置到哪」，可能是锚点，也可能是播种时的当前时刻。
/// 从基准向后数：严格早于 `now - 1s` 的计划点已经无法被 ±1 秒窗口命中，
/// 属于真正错过；落在窗口内的锚点一律交给正常投递，两类互不重叠。
pub(super) fn advance_anchor(
    schedule: &Cron,
    last: Option<SchedulerTime>,
    on_time: Option<SchedulerTime>,
    now: SchedulerTime,
) -> AnchorProgress {
    let Some(last) = last else {
        return AnchorProgress::Seed { on_time };
    };

    // 窗口下界：now-1s 及之后的锚点仍可命中，不算错过
    let cutoff = sub_secs(&now, 1);

    let mut cursor = last.clone();
    let mut first = None;
    let mut latest = last;
    let mut missed = 0usize;
    let mut capped = false;

    while let Ok(next) = schedule.find_next_occurrence(&cursor, false) {
        if next >= cutoff {
            break;
        }
        first.get_or_insert(next.clone());
        latest = next.clone();
        missed += 1;
        cursor = next;
        if missed >= MISSED_SCAN_LIMIT {
            capped = true;
            // 剩余区间不再逐个计数：基准直接推到窗口下界，
            // 否则下一轮会从中断处继续扫，同一个睡眠周期被多次判为「错过」
            latest = cutoff;
            break;
        }
    }

    match first {
        Some(first) => AnchorProgress::Missed {
            first,
            latest,
            missed,
            capped,
            on_time,
        },
        None => match on_time {
            Some(anchor) => AnchorProgress::OnTime(anchor),
            None => AnchorProgress::Idle,
        },
    }
}

/// 每个 "任务名:cron表达式" 的待触发计划列表。
/// 抖动窗口大于 cron 间隔时，同一 key 可能并存多个锚点的计划，各自到期各执行一次。
pub(super) type PendingFires = HashMap<String, Vec<PendingFire>>;

/// 标记并取出所有已到期的待触发计划，并从列表中清除已触发项。
/// 返回的每个计划对应一次应投递的任务执行（纯函数，便于测试）。
pub(super) fn drain_due_fires(
    fires: &mut Vec<PendingFire>,
    now: SchedulerTime,
) -> Vec<PendingFire> {
    let mut due = Vec::new();
    for fire in fires.iter_mut() {
        if !fire.fired && fire.run_at <= now {
            fire.fired = true;
            due.push(fire.clone());
        }
    }
    fires.retain(|fire| !fire.fired);
    due
}

/// 取所有未触发计划中最早的计划执行时刻，用于决定主循环下次唤醒时间（纯函数）。
pub(super) fn earliest_pending_run_at(pending: &PendingFires) -> Option<SchedulerTime> {
    pending
        .values()
        .flatten()
        .filter(|fire| !fire.fired)
        .map(|fire| fire.run_at.clone())
        .min()
}

/// 计算基于给定时间的下一个触发时间（纯函数，便于测试）
fn next_trigger_time(schedule: &Cron, now: SchedulerTime) -> Option<SchedulerTime> {
    schedule.find_next_occurrence(&now, false).ok()
}

/// 判断当前时间是否落在某个触发点的 1 秒窗口内（纯函数，便于测试）
fn current_trigger_time(schedule: &Cron, now: SchedulerTime) -> Option<SchedulerTime> {
    let now_minus_1 = sub_secs(&now, 1);
    if let Ok(trigger) = schedule.find_next_occurrence(&now_minus_1, false) {
        let diff = diff_secs(&now, &trigger).abs();
        if diff <= 1 {
            Some(trigger)
        } else {
            None
        }
    } else {
        None
    }
}

/// 已编译 cron 表达式的进程内缓存。
///
/// 调度主循环每轮都要对每个 "任务:cron" 求下一次/当前触发点，重复解析表达式
/// 纯属浪费；配置热重载后整体清空，新表达式立即生效。
#[derive(Default)]
pub(super) struct ScheduleCache {
    inner: RwLock<HashMap<String, Cron>>,
}

impl ScheduleCache {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 取编译结果，未命中则解析并写入缓存；表达式非法时记 error 并返回 None
    pub(super) async fn get(&self, cron_expr: &str) -> Option<Cron> {
        if let Some(schedule) = self.inner.read().await.get(cron_expr) {
            return Some(schedule.clone());
        }

        let schedule = match parse_cron(cron_expr) {
            Ok(s) => s,
            Err(e) => {
                log::error!("无效的Cron表达式 '{}': {}", cron_expr, e);
                return None;
            }
        };

        self.inner
            .write()
            .await
            .insert(cron_expr.to_string(), schedule.clone());
        Some(schedule)
    }

    /// 下一次触发时刻（基于配置时区的 now）
    pub(super) async fn next_trigger_at(
        &self,
        cron_expr: &str,
        now: SchedulerTime,
    ) -> Option<SchedulerTime> {
        self.get(cron_expr)
            .await
            .and_then(|schedule| next_trigger_time(&schedule, now))
    }

    /// 当前时刻是否落在某个触发点的 ±1 秒窗口内
    pub(super) async fn current_trigger_at(
        &self,
        cron_expr: &str,
        now: SchedulerTime,
    ) -> Option<SchedulerTime> {
        self.get(cron_expr)
            .await
            .and_then(|schedule| current_trigger_time(&schedule, now))
    }

    /// 判定本轮锚点推进状态（漏触发检测）
    pub(super) async fn advance(
        &self,
        cron_expr: &str,
        last: Option<SchedulerTime>,
        now: SchedulerTime,
    ) -> AnchorProgress {
        let Some(schedule) = self.get(cron_expr).await else {
            return AnchorProgress::Idle;
        };
        // 窗口内锚点与漏触发判定用同一个 now，保证两者互不重叠
        let on_time = current_trigger_time(&schedule, now.clone());
        advance_anchor(&schedule, last, on_time, now)
    }

    /// 清空缓存（配置热重载后调用）
    pub(super) async fn clear(&self) {
        self.inner.write().await.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::test_support::parse_cron_expression;

    /// 测试统一的时刻构造器：固定偏移 +08:00。
    /// 断言只比较墙钟字段与相对差，具体偏移取什么值不影响结论，
    /// 但必须是**同一**偏移，否则「相差 N 秒」这类断言会被偏移差污染。
    fn at(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> SchedulerTime {
        at_offset(8 * 3600, y, mo, d, h, mi, s)
    }

    /// 指定固定偏移（秒）的时刻构造器
    fn at_offset(offset_secs: i32, y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> SchedulerTime {
        let offset = jiff::tz::Offset::from_seconds(offset_secs).expect("固定偏移合法");
        jiff::civil::date(y, mo, d)
            .at(h, mi, s, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::fixed(offset))
            .expect("测试时刻在固定偏移下唯一")
    }

    /// cron 锚点必须按 `now` 携带的偏移解释，而不是按某个全局时区：
    /// 同一墙钟字段（10:30:45）在 UTC 与东八区代表不同瞬时。
    #[test]
    fn test_cron_anchors_use_the_offset_of_now() {
        let schedule = parse_cron_expression("0 0 * * * *").unwrap();
        let utc_now = at_offset(0, 2026, 1, 1, 10, 30, 45);

        let next = next_trigger_time(&schedule, utc_now).unwrap();
        assert_eq!(
            next.offset().seconds(),
            0,
            "锚点应保持输入时刻的偏移（UTC 配置就得按 UTC 墙钟算）"
        );
        assert_eq!((next.hour(), next.minute()), (11, 0));
    }

    /// 去重键按**瞬时**比较：同一锚点用不同偏移表示时必须视为同一个计划，
    /// 否则同一分钟会被登记两次、执行两遍。
    #[test]
    fn test_anchor_equality_is_instant_based() {
        let utc_anchor = at_offset(0, 2026, 1, 1, 2, 0, 0);
        let plus8_anchor = at(2026, 1, 1, 10, 0, 0);

        assert_eq!(utc_anchor, plus8_anchor, "同一瞬时必须相等");
        let fires = [PendingFire::new(plus8_anchor, 0)];
        assert!(
            fires.iter().any(|fire| fire.anchor == utc_anchor),
            "去重判断必须命中，否则同一次计划点会被重复登记"
        );
    }

    #[test]
    fn test_parse_cron() {
        // 每分钟执行
        let schedule = parse_cron_expression("0 * * * * *");
        assert!(schedule.is_ok());

        // 每小时执行
        let schedule = parse_cron_expression("0 0 * * * *");
        assert!(schedule.is_ok());

        // 每天凌晨2点执行
        let schedule = parse_cron_expression("0 0 2 * * *");
        assert!(schedule.is_ok());
    }

    #[test]
    fn test_parse_cron_invalid() {
        assert!(parse_cron_expression("invalid").is_err());
        assert!(parse_cron_expression("").is_err());
    }

    #[test]
    fn test_next_trigger_time() {
        let schedule = parse_cron_expression("0 * * * * *").unwrap();
        // 10:30:45 之后的下一个触发点应为 10:31:00
        let now = at(2026, 1, 1, 10, 30, 45);
        let next = next_trigger_time(&schedule, now).unwrap();
        assert_eq!((next.hour(), next.minute(), next.second()), (10, 31, 0));
    }

    #[test]
    fn test_current_trigger_time() {
        let schedule = parse_cron_expression("0 * * * * *").unwrap();

        // 正好在触发点（整分 0 秒）
        let at_trigger = at(2026, 1, 1, 10, 30, 0);
        assert!(current_trigger_time(&schedule, at_trigger).is_some());

        // 触发点后 5 秒，超出 1 秒窗口
        let after_trigger = at(2026, 1, 1, 10, 30, 5);
        assert!(current_trigger_time(&schedule, after_trigger).is_none());
    }

    /// 星期字段为 Quartz 风格 1-7（1=周日 .. 7=周六），**不接受 0**。
    /// README/tasks.toml 曾按 0-7（0=周日）描述，导致「每周六」实际落在周五、
    /// 「周一到周五」实际覆盖周日至周四；此测试锁定真实语义，防止文档与实现再次漂移。
    #[test]
    fn test_cron_day_of_week_range_is_one_to_seven() {
        // 0 是非法取值，必须被解析器拒绝
        assert!(parse_cron_expression("0 0 0 * * 0").is_err());

        // 1-7 全部合法
        for dow in 1..=7 {
            let expr = format!("0 0 9 * * {dow}");
            assert!(
                parse_cron_expression(&expr).is_ok(),
                "星期取值 {dow} 应为合法"
            );
        }

        // 2026-10-04 是周日。以此为基准验证数字与名称的映射：1=周日 … 7=周六
        let base = at(2026, 10, 4, 0, 0, 0);
        for (dow, name, expect_weekday) in [
            (1usize, "Sun", 0u32),
            (2, "Mon", 1),
            (3, "Tue", 2),
            (4, "Wed", 3),
            (5, "Thu", 4),
            (6, "Fri", 5),
            (7, "Sat", 6),
        ] {
            let by_num = next_trigger_time(
                &parse_cron_expression(&format!("0 0 9 * * {dow}")).unwrap(),
                base.clone(),
            )
            .unwrap();
            assert_eq!(
                by_num.weekday().to_sunday_zero_offset(),
                expect_weekday as i8,
                "数字 {dow} 应映射到星期{expect_weekday}"
            );

            // 名称写法必须与数字写法落在同一天
            let by_name = next_trigger_time(
                &parse_cron_expression(&format!("0 0 9 * * {name}")).unwrap(),
                base.clone(),
            )
            .unwrap();
            assert_eq!(
                by_num.date(),
                by_name.date(),
                "名称 {name} 与数字 {dow} 应等价"
            );
        }
    }

    /// 周一至周五在 1-7 语义下应写为 2-6（README/tasks.toml 示例约定）。
    /// 断言该区间命中周一至周五，不含周六日。
    #[test]
    fn test_cron_weekdays_range_maps_to_mon_fri() {
        let base = at(2026, 10, 4, 0, 0, 0); // 周日
        let schedule = parse_cron_expression("0 0 9 * * 2-6").unwrap();

        let mut cursor = base;
        let mut fired: Vec<i8> = Vec::new();
        for _ in 0..5 {
            let next = next_trigger_time(&schedule, cursor).unwrap();
            fired.push(next.weekday().to_sunday_zero_offset());
            cursor = next;
        }
        assert_eq!(fired, vec![1, 2, 3, 4, 5], "2-6 应依次命中周一至周五");
    }

    #[test]
    fn test_pending_fire_run_at() {
        let anchor = at(2026, 1, 1, 10, 10, 0);
        let fire = PendingFire::new(anchor.clone(), 443);
        assert_eq!(fire.run_at, at(2026, 1, 1, 10, 17, 23));
        assert!(!fire.fired);

        // delay=0 时 run_at 即锚点本身
        let exact = PendingFire::new(anchor.clone(), 0);
        assert_eq!(exact.run_at, anchor);
    }

    #[test]
    fn test_drain_due_fires_lifecycle() {
        let anchor = at(2026, 1, 1, 10, 10, 0);
        let mut fires = vec![PendingFire::new(anchor.clone(), 443)];

        // 未到 run_at：不投递，计划保留
        let before = at(2026, 1, 1, 10, 17, 22);
        assert!(drain_due_fires(&mut fires, before).is_empty());
        assert_eq!(fires.len(), 1);

        // 恰好到达 run_at：投递一次并清除
        let due_at = at(2026, 1, 1, 10, 17, 23);
        let due = drain_due_fires(&mut fires, due_at.clone());
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].anchor, anchor);
        assert!(fires.is_empty());

        // 再次检查不会重复投递
        assert!(drain_due_fires(&mut fires, due_at).is_empty());
    }

    #[test]
    fn test_drain_due_fires_overlapping_anchors() {
        // 抖动窗口大于 cron 间隔时多个锚点并存：到期时各投递一次
        let t1 = at(2026, 1, 1, 10, 0, 0);
        let t2 = at(2026, 1, 1, 10, 5, 0);
        let mut fires = vec![
            PendingFire::new(t1, 600), // 10:10:00 到期
            PendingFire::new(t2, 300), // 10:10:00 到期
        ];

        // 10:09:59 均未到期
        let early = at(2026, 1, 1, 10, 9, 59);
        assert!(drain_due_fires(&mut fires, early).is_empty());
        assert_eq!(fires.len(), 2);

        // 10:10:00 两个计划同时到期，分别投递
        let now = at(2026, 1, 1, 10, 10, 0);
        let due = drain_due_fires(&mut fires, now);
        assert_eq!(due.len(), 2);
        assert!(fires.is_empty());
    }

    #[test]
    fn test_earliest_pending_run_at() {
        // 空状态返回 None
        let empty: PendingFires = HashMap::new();
        assert!(earliest_pending_run_at(&empty).is_none());

        let t1 = at(2026, 1, 1, 10, 0, 0);
        let t2 = at(2026, 1, 1, 11, 0, 0);
        let mut pending: PendingFires = HashMap::new();
        pending.insert("taskA:cron".to_string(), vec![PendingFire::new(t1, 600)]);
        pending.insert(
            "taskB:cron".to_string(),
            vec![PendingFire::new(t2.clone(), 0)],
        );

        // 取最早的 run_at（t1+600s = 10:10，早于 t2 = 11:00）
        assert_eq!(
            earliest_pending_run_at(&pending),
            Some(at(2026, 1, 1, 10, 10, 0))
        );

        // 已触发（fired）的计划不再参与计算
        pending.get_mut("taskA:cron").unwrap()[0].fired = true;
        assert_eq!(earliest_pending_run_at(&pending), Some(t2));
    }

    #[test]
    fn test_anchor_dedup_simulation() {
        // 模拟 check_and_execute_tasks 阶段1 的锚点去重判断：
        // 同一锚点在 ±1 秒窗口内被多轮检查时只应登记一次计划
        let anchor = at(2026, 1, 1, 10, 10, 0);
        let mut fires: Vec<PendingFire> = Vec::new();

        for _ in 0..3 {
            if !fires.iter().any(|fire| fire.anchor == anchor) {
                fires.push(PendingFire::new(anchor.clone(), 443));
            }
        }
        assert_eq!(fires.len(), 1, "同一锚点只能生成一次抖动计划");
    }

    /// 首次见到键只播种、窗口内锚点按准时处理：两种情况都不得判为「错过」。
    #[test]
    fn test_advance_anchor_seed_and_on_time() {
        let schedule = parse_cron_expression("0 * * * * *").unwrap();
        let base = at(2026, 1, 1, 10, 0, 0);

        // 首次见到（基准为空）：Seed，且把窗口内锚点原样交回正常路径
        assert_eq!(
            advance_anchor(&schedule, None, Some(base.clone()), base.clone()),
            AnchorProgress::Seed {
                on_time: Some(base.clone())
            }
        );

        // 下一个整分正好命中：OnTime
        let next = add_secs(&base, 60);
        assert_eq!(
            advance_anchor(
                &schedule,
                Some(base.clone()),
                Some(next.clone()),
                next.clone()
            ),
            AnchorProgress::OnTime(next.clone())
        );

        // 命中后 1 秒仍在窗口内（±1 秒容差），不算错过
        let late = add_secs(&next, 1);
        assert_eq!(
            advance_anchor(&schedule, Some(base.clone()), Some(next.clone()), late),
            AnchorProgress::OnTime(next)
        );

        // 未到下一个计划点：Idle，基准不推进
        assert_eq!(
            advance_anchor(&schedule, Some(base.clone()), None, add_secs(&base, 10)),
            AnchorProgress::Idle
        );
    }

    /// 休眠唤醒后：中间的计划点判为错过、计数正确，窗口内的锚点单独交给正常投递。
    #[test]
    fn test_advance_anchor_detects_missed_after_sleep() {
        // 每 5 分钟触发
        let schedule = parse_cron_expression("0 */5 * * * *").unwrap();
        let last = at(2026, 1, 1, 10, 0, 0);

        // 睡了 22 分钟：10:05 / 10:10 / 10:15 / 10:20 全部错过，且当前不在窗口内
        let now = at(2026, 1, 1, 10, 22, 0);
        assert_eq!(
            advance_anchor(&schedule, Some(last.clone()), None, now),
            AnchorProgress::Missed {
                first: at(2026, 1, 1, 10, 5, 0),
                latest: at(2026, 1, 1, 10, 20, 0),
                missed: 4,
                capped: false,
                on_time: None,
            }
        );

        // 唤醒时刻恰好又命中一个锚点：补跑与正常投递各算一次，互不吞并
        let now = at(2026, 1, 1, 10, 20, 0);
        let progress = advance_anchor(&schedule, Some(last), Some(at(2026, 1, 1, 10, 20, 0)), now);
        match progress {
            AnchorProgress::Missed {
                missed, on_time, ..
            } => {
                // 10:05 / 10:10 / 10:15 错过；10:20 在窗口内，不算错过
                assert_eq!(missed, 3, "窗口内锚点不得计入错过个数");
                assert!(on_time.is_some(), "窗口内锚点必须交回正常投递");
            }
            other => panic!("应判为错过，实际为 {other:?}"),
        }
    }

    /// 长休眠 + 每秒触发：计数有上限，且基准必须直接推到窗口下界，
    /// 否则下一轮会从中断处继续扫，同一个睡眠周期被反复判为「错过」。
    #[test]
    fn test_advance_anchor_caps_scan_for_huge_gaps() {
        let schedule = parse_cron_expression("* * * * * *").unwrap();
        let now = at(2026, 1, 1, 10, 0, 0);
        let last = sub_secs(&now, 3600);

        match advance_anchor(&schedule, Some(last), None, now.clone()) {
            AnchorProgress::Missed {
                missed,
                capped,
                latest,
                ..
            } => {
                assert_eq!(missed, MISSED_SCAN_LIMIT);
                assert!(capped);
                assert_eq!(
                    latest,
                    sub_secs(&now, 1),
                    "封顶时基准应推到窗口下界，避免下一轮重复判定"
                );
            }
            other => panic!("应判为封顶错过，实际为 {other:?}"),
        }
    }

    /// 补跑计划立即到期、标记 catchup，且不叠加抖动延迟。
    #[test]
    fn test_pending_fire_immediate() {
        let anchor = at(2026, 1, 1, 10, 0, 0);
        let now = at(2026, 1, 1, 10, 7, 0);
        let fire = PendingFire::immediate(anchor, now.clone());
        assert_eq!(fire.run_at, now, "补跑必须立即执行");
        assert!(fire.catchup);
        assert!(!fire.fired);
    }
}
