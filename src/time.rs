//! 时区配置与运行时时间提供者。
//!
//! 独立于配置解析（`config.rs`）单独成模块，职责仅聚焦「时区」：
//! - [`Timezone`]：配置层的时区声明（local / utc / IANA 名称）；
//! - [`TimezoneProvider`]：运行时依据配置时区给出「当前时刻」，供 cron 触发判断；
//! - [`SchedulerTime`]：调度器统一使用的时刻类型（带真实偏移）。

use chrono::{DateTime, FixedOffset, Local, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::str::FromStr;

/// 调度器统一使用的时刻类型：**带真实偏移**的时间点。
///
/// 为什么不是 `DateTime<Local>`：配置了 `timezone = "utc"` 或某个 IANA 时区时，
/// cron 必须按那个时区的墙钟判断，但「瞬时」始终是同一个。历史实现把配置时区的
/// 墙钟字段塞进 `DateTime<Local>`（offset 是本机偏移，只当占位），于是
/// `timestamp()` 与任何跨时区的瞬时比较都会偏出一个时区差（UTC 配置 + 东八区
/// 机器 = 偏 8 小时），本机时区有夏令时的机器上「距下次触发还有多久」也会在
/// 边界处偏一小时。改为 `DateTime<FixedOffset>` 后 offset 是**算出来的真值**，
/// 墙钟字段与瞬时算术同时正确。
///
/// 残留限制：一次计算内的偏移以 `now()` 取到的值为准、不再变化。若配置时区在
/// 「已登记的抖动计划」到期之前发生夏令时切换，该计划的绝对时刻会偏一小时；
/// 正常路径每轮都用新鲜的 `now()` 重算锚点，不受影响。
pub type SchedulerTime = DateTime<FixedOffset>;

/// 时区配置
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum Timezone {
    /// 使用系统本地时区
    #[default]
    Local,
    /// 使用UTC时区
    Utc,
    /// 指定IANA时区（如 "Asia/Shanghai", "America/New_York"）
    Iana(String),
}

/// 时区处理包装器
#[derive(Debug, Clone)]
pub struct TimezoneProvider {
    timezone: Timezone,
}

impl TimezoneProvider {
    /// 创建时区提供者
    pub fn new(timezone: Timezone) -> Self {
        Self { timezone }
    }

    /// 获取当前时刻（基于配置时区）。
    ///
    /// 返回值的墙钟字段是**配置时区**的当前时间，offset 是该时区此刻的真实偏移，
    /// 因此 cron 按配置时区触发、瞬时算术（`-`/`timestamp()`）与系统时间一致。
    pub fn now(&self) -> SchedulerTime {
        match &self.timezone {
            Timezone::Local => Local::now().fixed_offset(),
            Timezone::Utc => Utc::now().fixed_offset(),
            // 先换到目标时区取「此刻的真偏移」，再固化成 `DateTime<FixedOffset>`：
            // 统一类型才能让调度器的锚点、计划、去重键共用一套比较
            Timezone::Iana(name) => match Tz::from_str(name) {
                Ok(tz) => Utc::now().with_timezone(&tz).fixed_offset(),
                Err(_) => {
                    log::warn!("无效的时区 '{}'，使用本地时区", name);
                    Local::now().fixed_offset()
                }
            },
        }
    }

    /// 获取时区名称
    pub fn name(&self) -> String {
        match &self.timezone {
            Timezone::Local => "local".to_string(),
            Timezone::Utc => "UTC".to_string(),
            Timezone::Iana(name) => name.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, TimeZone};

    /// 与期望时刻的最大允许偏差（秒）。
    /// `now()` 内部会跨一次系统取时，断言留 2 秒余量避免偶发失败。
    const TOLERANCE_SECS: i64 = 2;

    /// 断言 now() 给出的**瞬时**与 expected 相差在容差内。
    ///
    /// 比较 naive_utc 而不是墙钟：这才是「同一时刻」的判据。旧实现（伪造
    /// `DateTime<Local>` 墙钟）在 UTC 配置 + 东八区机器上会差 8 小时，
    /// 本测试正是那条语义的回归锁。
    fn assert_instant_close<Tz2>(actual: SchedulerTime, expected: DateTime<Tz2>)
    where
        Tz2: TimeZone,
    {
        let diff = actual.naive_utc() - expected.naive_utc();
        assert!(
            diff.num_seconds().abs() <= TOLERANCE_SECS,
            "瞬时偏差过大: 实际 {} (UTC {}) vs 期望 UTC {}（相差 {} 秒）",
            actual,
            actual.naive_utc(),
            expected.naive_utc(),
            diff.num_seconds()
        );
    }

    /// 墙钟字段（配置时区看到的时间）
    fn assert_wall_clock_close<Tz2>(actual: SchedulerTime, expected: DateTime<Tz2>)
    where
        Tz2: TimeZone,
    {
        let diff = actual.naive_local() - expected.naive_local();
        assert!(
            diff.num_seconds().abs() <= TOLERANCE_SECS,
            "墙钟偏差过大: 实际 {} vs 期望 {}（相差 {} 秒）",
            actual.naive_local(),
            expected.naive_local(),
            diff.num_seconds()
        );
    }

    #[test]
    fn test_name_reflects_configured_timezone() {
        assert_eq!(TimezoneProvider::new(Timezone::Local).name(), "local");
        assert_eq!(TimezoneProvider::new(Timezone::Utc).name(), "UTC");
        assert_eq!(
            TimezoneProvider::new(Timezone::Iana("Asia/Shanghai".to_string())).name(),
            "Asia/Shanghai"
        );
        // 非法 IANA 名称原样返回（解析失败只在 now() 时回退，name() 不隐藏配置原值）
        assert_eq!(
            TimezoneProvider::new(Timezone::Iana("Not/AZone".to_string())).name(),
            "Not/AZone"
        );
    }

    #[test]
    fn test_utc_now_is_real_utc_instant() {
        // 关键回归：UTC 配置下 now() 的**偏移必须是 +00:00**，瞬时等于 Utc::now()。
        // 旧实现返回 DateTime<Local>，在东八区机器上瞬时偏 8 小时、
        // 且 `timestamp()` 与文件时间/系统时间无法相互比较。
        let now = TimezoneProvider::new(Timezone::Utc).now();
        assert_eq!(
            now.offset().local_minus_utc(),
            0,
            "UTC 配置的偏移必须是 0，实际 {}",
            now
        );
        assert_instant_close(now, Utc::now());
        assert_wall_clock_close(now, Utc::now());
    }

    #[test]
    fn test_local_now_matches_local_instant() {
        let now = TimezoneProvider::new(Timezone::Local).now();
        assert_instant_close(now, Local::now());
        assert_eq!(
            now.offset().local_minus_utc(),
            Local::now().offset().local_minus_utc(),
            "本地配置的偏移应等于系统本地偏移"
        );
    }

    #[test]
    fn test_iana_now_matches_target_instant_and_offset() {
        // 固定 IANA 时区：瞬时等于 Utc::now()，偏移等于该时区此刻的真实偏移
        let tz: Tz = Tz::from_str("Asia/Shanghai").unwrap();
        let expected = Utc::now().with_timezone(&tz);

        let now = TimezoneProvider::new(Timezone::Iana("Asia/Shanghai".to_string())).now();
        assert_instant_close(now, Utc::now());
        assert_wall_clock_close(now, expected);
        assert_eq!(
            now.offset().local_minus_utc(),
            expected.fixed_offset().offset().local_minus_utc(),
            "偏移必须是目标时区此刻的真实偏移（+08:00）"
        );
    }

    #[test]
    fn test_half_hour_offset_timezone() {
        // 非整点、非 DST 的时区（印度 +05:30）：验证偏移是真的按时区规则算出来的，
        // 而不是「整数小时」假设
        let tz: Tz = Tz::from_str("Asia/Kolkata").unwrap();
        let now = TimezoneProvider::new(Timezone::Iana("Asia/Kolkata".to_string())).now();
        assert_wall_clock_close(now, Utc::now().with_timezone(&tz));
        assert_eq!(now.offset().local_minus_utc(), 5 * 3600 + 1800);
    }

    #[test]
    fn test_invalid_iana_falls_back_to_local_without_panic() {
        // 非法时区名：回退 Local::now() 并告警，不 panic（这是历史修复点）
        let now = TimezoneProvider::new(Timezone::Iana("Invalid/Zone".to_string())).now();
        assert_instant_close(now, Local::now());
        assert_eq!(
            now.offset().local_minus_utc(),
            Local::now().offset().local_minus_utc()
        );
    }

    #[test]
    fn test_different_timezones_share_one_instant() {
        // 语义确认：上海与 UTC 两个 provider 指向**同一瞬时**，只是墙钟与偏移不同。
        // 旧实现（伪造墙钟）下两者瞬时相差 8 小时——这正是 P2-3 要修的问题。
        let utc_now = TimezoneProvider::new(Timezone::Utc).now();
        let shanghai_now = TimezoneProvider::new(Timezone::Iana("Asia/Shanghai".to_string())).now();

        assert_instant_close(shanghai_now, utc_now);
        let wall_gap = shanghai_now.naive_local() - utc_now.naive_local();
        assert!(
            (wall_gap - chrono::Duration::hours(8)).num_seconds().abs() <= TOLERANCE_SECS,
            "上海墙钟应比 UTC 快 8 小时，实际相差 {}",
            wall_gap
        );
    }

    #[test]
    fn test_scheduler_time_arithmetic_uses_instants() {
        // 时刻相减得到的是**真实经过时间**，与偏移无关：
        // 东八区 10:00 与 07:00 相差 3 小时，UTC 下同样相差 3 小时
        let plus8 = FixedOffset::east_opt(8 * 3600).unwrap();
        let a = plus8.with_ymd_and_hms(2026, 1, 1, 10, 0, 0).unwrap();
        let b = plus8.with_ymd_and_hms(2026, 1, 1, 7, 0, 0).unwrap();
        assert_eq!((a - b).num_hours(), 3);

        // 同一墙钟、不同偏移 → 瞬时差等于偏移差（而不是 0）：
        // 东八区的 10:00 比 UTC 的 10:00 早 8 小时
        let utc = FixedOffset::east_opt(0).unwrap();
        let same_wall_utc = utc.with_ymd_and_hms(2026, 1, 1, 10, 0, 0).unwrap();
        assert_eq!((a - same_wall_utc).num_hours(), -8);
    }
}
