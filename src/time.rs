//! 时区配置与运行时时间提供者。
//!
//! 独立于配置解析（`config.rs`）单独成模块，职责仅聚焦「时区」：
//! - [`Timezone`]：配置层的时区声明（`local` / `utc` / `iana` 名称）；
//! - [`TimezoneProvider`]：运行时依据配置时区给出「当前时刻」，供 cron 触发判断；
//! - [`SchedulerTime`]：调度器统一使用的时刻类型（带时区与真实偏移）。

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};

/// 调度器统一使用的时刻类型：**带时区的完整时间点**。
///
/// 为什么不是裸 `Local` 时间：配置了 `timezone = "utc"` 或某个 IANA 时区时，
/// cron 必须按那个时区的墙钟判断，但「瞬时」始终是同一个。`ZonedDateTime`
/// 同时保存瞬时（UTC）、目标时区与真实偏移：
/// - 比较/相等/排序按**瞬时**进行（同一锚点用不同偏移表示视为同一计划）；
/// - `hour()` / `minute()` / `second()` 等取**配置时区**的墙钟字段；
/// - IANA 时区跨夏令时切换时由 jiff 时区库自动给出当时的正确偏移。
pub type SchedulerTime = ZonedDateTime;

/// 时刻加秒数。仅用于调度窗口、抖动延迟、漏触发补跑等有限偏移；
/// 溢出在可预见的运行年限内不可能发生，直接 panic 暴露编程错误。
pub fn add_secs(time: &SchedulerTime, secs: i64) -> SchedulerTime {
    time.checked_add(SignedDuration::from_secs(secs))
        .expect("调度时刻加法溢出")
}

/// 时刻减秒数（见 [`add_secs`]）。
pub fn sub_secs(time: &SchedulerTime, secs: i64) -> SchedulerTime {
    time.checked_sub(SignedDuration::from_secs(secs))
        .expect("调度时刻减法溢出")
}

/// 两个时刻的瞬时差（`later - earlier`，单位秒；两端各自截断到整秒后相减）。
pub fn diff_secs(later: &SchedulerTime, earlier: &SchedulerTime) -> i64 {
    later.timestamp().as_second() - earlier.timestamp().as_second()
}

/// 两个时刻的瞬时差（`later - earlier`，单位毫秒）。
pub fn diff_millis(later: &SchedulerTime, earlier: &SchedulerTime) -> i64 {
    later.timestamp().as_millisecond() - earlier.timestamp().as_millisecond()
}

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
    /// 指定 IANA 时区（TOML 写法 `{ iana = "Asia/Shanghai" }`）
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
    /// 返回值的墙钟字段是**配置时区**的当前时间，偏移是该时区此刻的真实偏移：
    /// 秒/分/时字段对应配置时区的墙钟；瞬时与系统时间一致。
    pub fn now(&self) -> SchedulerTime {
        match &self.timezone {
            Timezone::Local => ZonedDateTime::now(),
            Timezone::Utc => Timestamp::now().to_zoned_datetime(TimeZone::UTC),
            Timezone::Iana(name) => match parse_iana_timezone(name) {
                Some(tz) => Timestamp::now().to_zoned_datetime(tz),
                None => {
                    log::warn!("无效的时区 '{}'，使用本地时区", name);
                    ZonedDateTime::now()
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

/// 解析 IANA 时区名称；非法名称返回 `None`（由调用方决定回退与告警）。
fn parse_iana_timezone(name: &str) -> Option<TimeZone> {
    TimeZone::get(name).ok()
}

/// 固定偏移的时区（供测试构造固定偏移时刻）。
#[cfg(test)]
fn fixed_offset(offset_secs: i32) -> TimeZone {
    TimeZone::fixed(jiff::tz::Offset::from_seconds(offset_secs).expect("固定偏移合法"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::DateTime as CivilDateTime;

    /// 与期望时刻的最大允许偏差（秒）。
    /// `now()` 内部会跨一次系统取时，断言留 2 秒余量避免偶发失败。
    const TOLERANCE_SECS: i64 = 2;

    /// 断言 now() 给出的**瞬时**与 expected 相差在容差内。
    ///
    /// 比较瞬时而不是墙钟：这才是「同一时刻」的判据。旧实现（伪造
    /// `DateTime<Local>` 墙钟）在 UTC 配置 + 东八区机器上会差 8 小时，
    /// 本测试正是那条语义的回归锁。
    fn assert_instant_close(actual: SchedulerTime, expected: &SchedulerTime) {
        let diff = diff_secs(&actual, expected).abs();
        assert!(
            diff <= TOLERANCE_SECS,
            "瞬时偏差过大: 实际 {} (UTC {}) vs 期望 {} (UTC {})（相差 {} 秒）",
            actual,
            actual.timestamp(),
            expected,
            expected.timestamp(),
            diff
        );
    }

    /// 把一个墙钟时间标量化为「把这组字段当作 UTC」的秒数，
    /// 用于比较两个不同时区的墙钟字段差值（不受真实偏移影响）。
    fn wall_secs(dt: CivilDateTime) -> i64 {
        dt.to_zoned_datetime(TimeZone::UTC)
            .expect("civil 时间可转为 UTC 时刻")
            .timestamp()
            .as_second()
    }

    /// 墙钟字段（配置时区看到的时间）
    fn assert_wall_clock_close(actual: SchedulerTime, expected: CivilDateTime) {
        let diff = (wall_secs(actual.datetime()) - wall_secs(expected)).abs();
        assert!(
            diff <= TOLERANCE_SECS,
            "墙钟偏差过大: 实际 {} vs 期望 {}（相差 {} 秒）",
            actual,
            expected,
            diff
        );
    }

    /// 构造固定偏移时刻（测试专用）
    fn at_offset(offset_secs: i32, y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> SchedulerTime {
        jiff::civil::date(y, mo, d)
            .at(h, mi, s, 0)
            .to_zoned_datetime(fixed_offset(offset_secs))
            .expect("测试时刻在固定偏移下唯一")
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
        // 关键回归：UTC 配置下 now() 的**偏移必须是 +00:00**，瞬时等于当前 UTC。
        // 旧实现返回 DateTime<Local>，在东八区机器上瞬时偏 8 小时、
        // 且 `timestamp()` 与文件时间/系统时间无法相互比较。
        let now = TimezoneProvider::new(Timezone::Utc).now();
        assert_eq!(
            now.offset().seconds(),
            0,
            "UTC 配置的偏移必须是 0，实际 {}",
            now
        );
        let expected = Timestamp::now().to_zoned_datetime(TimeZone::UTC);
        assert_instant_close(now.clone(), &expected);
        assert_wall_clock_close(now, expected.datetime());
    }

    #[test]
    fn test_local_now_matches_local_instant() {
        let now = TimezoneProvider::new(Timezone::Local).now();
        let expected = ZonedDateTime::now();
        assert_instant_close(now.clone(), &expected);
        assert_eq!(
            now.offset().seconds(),
            expected.offset().seconds(),
            "本地配置的偏移应等于系统本地偏移"
        );
    }

    #[test]
    fn test_iana_now_matches_target_instant_and_offset() {
        // 固定 IANA 时区：瞬时等于当前时刻，偏移等于该时区此刻的真实偏移
        let tz = TimeZone::get("Asia/Shanghai").unwrap();
        let expected = Timestamp::now().to_zoned_datetime(tz);
        let now = TimezoneProvider::new(Timezone::Iana("Asia/Shanghai".to_string())).now();

        assert_instant_close(now.clone(), &expected);
        assert_wall_clock_close(now.clone(), expected.datetime());
        assert_eq!(
            now.offset().seconds(),
            expected.offset().seconds(),
            "偏移必须是目标时区此刻的真实偏移（+08:00）"
        );
    }

    #[test]
    fn test_half_hour_offset_timezone() {
        // 非整点、非 DST 的时区（印度 +05:30）：验证偏移是真的按时区规则算出来的，
        // 而不是「整数小时」假设
        let tz = TimeZone::get("Asia/Kolkata").unwrap();
        let expected = Timestamp::now().to_zoned_datetime(tz);
        let now = TimezoneProvider::new(Timezone::Iana("Asia/Kolkata".to_string())).now();
        assert_wall_clock_close(now.clone(), expected.datetime());
        assert_eq!(now.offset().seconds(), 5 * 3600 + 1800);
    }

    #[test]
    fn test_invalid_iana_falls_back_to_local_without_panic() {
        // 非法时区名：回退本地当前时刻并告警，不 panic（这是历史修复点）
        let now = TimezoneProvider::new(Timezone::Iana("Invalid/Zone".to_string())).now();
        assert_instant_close(now, &ZonedDateTime::now());
    }

    #[test]
    fn test_different_timezones_share_one_instant() {
        // 语义确认：上海与 UTC 两个 provider 指向**同一瞬时**，只是墙钟与偏移不同。
        let utc_now = TimezoneProvider::new(Timezone::Utc).now();
        let shanghai_now = TimezoneProvider::new(Timezone::Iana("Asia/Shanghai".to_string())).now();

        assert_instant_close(shanghai_now.clone(), &utc_now);
        let wall_gap = wall_secs(shanghai_now.datetime()) - wall_secs(utc_now.datetime());
        assert!(
            (wall_gap - 8 * 3600).abs() <= TOLERANCE_SECS,
            "上海墙钟应比 UTC 快 8 小时，实际相差 {} 秒",
            wall_gap
        );
    }

    #[test]
    fn test_scheduler_time_arithmetic_uses_instants() {
        // 时刻相减得到的是**真实经过时间**，与偏移无关：
        // 东八区 10:00 与 07:00 相差 3 小时，UTC 下同样相差 3 小时
        let a = at_offset(8 * 3600, 2026, 1, 1, 10, 0, 0);
        let b = at_offset(8 * 3600, 2026, 1, 1, 7, 0, 0);
        assert_eq!(diff_secs(&a, &b), 3 * 3600);

        // 同一墙钟、不同偏移 → 瞬时差等于偏移差（而不是 0）：
        // 东八区的 10:00 比 UTC 的 10:00 早 8 小时
        let same_wall_utc = at_offset(0, 2026, 1, 1, 10, 0, 0);
        assert_eq!(diff_secs(&a, &same_wall_utc), -8 * 3600);

        // 加减秒数只改瞬时，不改时区偏移
        let later = add_secs(&a, 90);
        assert_eq!(diff_secs(&later, &a), 90);
        assert_eq!(later.offset().seconds(), 8 * 3600);
        assert_eq!(diff_secs(&sub_secs(&later, 90), &a), 0);
    }
}
