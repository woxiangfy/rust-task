//! Cron 表达式解析与触发时刻计算（项目内自实现，不引入外部 cron 依赖）。
//!
//! 对外契约是 Quartz 风格 6 字段（`秒 分 时 日 月 星期`，星期 1=周日 … 7=周六），
//! 并兼容可选的 7 字段（末尾追加年份，供旧配置使用）：
//! - 秒/分/时/日/月/星期字段必填，否则视为非法；
//! - 星期编号 1-7（1=周日 … 7=周六），名称 Sun-Sat 与之一一对应，`0` 明确判为非法；
//! - 日与星期同时给出时按「与」语义，两者都要命中；
//! - 支持 `*`、`-`（范围）、`,`（枚举）、`/`（步长），日/星期额外接受 `?`（等同 `*`）；
//! - 月支持 Jan-Dec，星期支持 Sun-Sat（大小写不敏感）。
//!
//! 之所以自实现：既有 `chrono`/`cron` 组合已停止维护（cargo-audit 告警），
//! 而保留第三方 cron 库仍会把 chrono 的**可选**依赖带进 Cargo.lock 继续触发告警；
//! 本项目只需要这套固定语法，百来行实现即可覆盖，同时符合「依赖克制」约定。

use jiff::civil;
use jiff::ZonedDateTime;
use std::fmt;

/// Cron 表达式解析/计算错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronError(String);

impl CronError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for CronError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CronError {}

const MIN_YEAR: i32 = 1;
const MAX_YEAR: i32 = 9999;

/// 单次查找允许的最大步进次数：足够覆盖公历 400 年周期内任何合法组合，
/// 同时保证「2 月 30 日」这类永不成立的表达式能及时返回错误。
const MAX_SEARCH_STEPS: usize = 1_000_000;

const MONTH_NAMES: &[(&str, i64)] = &[
    ("jan", 1),
    ("feb", 2),
    ("mar", 3),
    ("apr", 4),
    ("may", 5),
    ("jun", 6),
    ("jul", 7),
    ("aug", 8),
    ("sep", 9),
    ("oct", 10),
    ("nov", 11),
    ("dec", 12),
];

const WEEKDAY_NAMES: &[(&str, i64)] = &[
    ("sun", 1),
    ("mon", 2),
    ("tue", 3),
    ("wed", 4),
    ("thu", 5),
    ("fri", 6),
    ("sat", 7),
];

/// 编译后的 Cron 表达式。
///
/// 各字段用位图存储（bit 位置 = 实际取值）：
/// - `seconds`/`minutes`：bit 0-59；
/// - `hours`：bit 0-23；
/// - `days_of_month`：bit 1-31；
/// - `months`：bit 1-12；
/// - `days_of_week`：bit 0-6（0=周日 … 6=周六，由 Quartz 1-7 换算而来）；
/// - `years`：`None` 表示不限年份，否则为升序去重的允许年份列表。
#[derive(Debug, Clone)]
pub struct Cron {
    seconds: u64,
    minutes: u64,
    hours: u32,
    days_of_month: u32,
    months: u16,
    days_of_week: u8,
    years: Option<Vec<i16>>,
}

/// 解析 Cron 表达式为可复用的调度计划。
pub fn parse_cron(expression: &str) -> Result<Cron, CronError> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 6 && fields.len() != 7 {
        return Err(CronError::new(format!(
            "cron '{}' 需要 6 个字段（秒 分 时 日 月 星期）或 7 个字段（追加年份），实际 {} 个",
            expression,
            fields.len()
        )));
    }

    let seconds = parse_field(fields[0], "秒", 0, 59, &[], false)?;
    let minutes = parse_field(fields[1], "分", 0, 59, &[], false)?;
    let hours = parse_field(fields[2], "时", 0, 23, &[], false)? as u32;
    let days_of_month = parse_field(fields[3], "日", 1, 31, &[], true)?;
    let months = parse_field(fields[4], "月", 1, 12, MONTH_NAMES, false)?;
    // 星期按 Quartz 1=周日 … 7=周六 解析：bit (v-1) 正好等于 sunday-zero 偏移
    let days_of_week = parse_field(fields[5], "星期", 1, 7, WEEKDAY_NAMES, true)? as u8;
    let years = if fields.len() == 7 {
        parse_years(fields[6])?
    } else {
        None
    };

    Ok(Cron {
        seconds,
        minutes,
        hours,
        // 日/月字段解析时以 min 为 bit 0，左移一位还原为实际取值位置
        days_of_month: (days_of_month << 1) as u32,
        months: (months << 1) as u16,
        days_of_week,
        years,
    })
}

/// 解析单个字段为位图（bit 位置 = `value - min`）。
fn parse_field(
    raw: &str,
    field_name: &str,
    min: i64,
    max: i64,
    names: &[(&str, i64)],
    allow_question: bool,
) -> Result<u64, CronError> {
    if raw.is_empty() {
        return Err(CronError::new(format!("{field_name}字段为空")));
    }

    let mut mask = 0u64;
    for part in raw.split(',') {
        if part.is_empty() {
            return Err(CronError::new(format!(
                "{field_name}字段 '{raw}' 含空列表项"
            )));
        }
        let (base, step) = split_step(part, field_name)?;
        let (start, end) = if base == "*" || (allow_question && base == "?") {
            (min, max)
        } else if let Some((left, right)) = base.split_once('-') {
            let start = parse_atom(left, field_name, min, max, names)?;
            let end = parse_atom(right, field_name, min, max, names)?;
            if start > end {
                return Err(CronError::new(format!(
                    "{field_name}字段 '{part}' 范围起点大于终点"
                )));
            }
            (start, end)
        } else {
            let value = parse_atom(base, field_name, min, max, names)?;
            match step {
                // 单值带步长（如 5/15）：从该值起按步长走到上限
                Some(_) => (value, max),
                None => (value, value),
            }
        };

        let step = step.unwrap_or(1);
        let mut value = start;
        while value <= end {
            mask |= 1u64 << (value - min);
            value += step;
        }
    }

    if mask == 0 {
        return Err(CronError::new(format!(
            "{field_name}字段 '{raw}' 没有有效取值"
        )));
    }
    Ok(mask)
}

/// 拆分 `基础部分/步长`，步长必须为正整数。
fn split_step<'a>(part: &'a str, field_name: &str) -> Result<(&'a str, Option<i64>), CronError> {
    match part.split_once('/') {
        Some((base, step_str)) => {
            if step_str.is_empty() || step_str.contains('/') {
                return Err(CronError::new(format!(
                    "{field_name}字段 '{part}' 步长格式无效"
                )));
            }
            let step: i64 = step_str
                .parse()
                .map_err(|_| CronError::new(format!("{field_name}字段 '{part}' 步长不是整数")))?;
            if step <= 0 {
                return Err(CronError::new(format!(
                    "{field_name}字段 '{part}' 步长必须大于 0"
                )));
            }
            Ok((base, Some(step)))
        }
        None => Ok((part, None)),
    }
}

/// 解析单个原子取值（数字或名称），并做范围校验。
fn parse_atom(
    atom: &str,
    field_name: &str,
    min: i64,
    max: i64,
    names: &[(&str, i64)],
) -> Result<i64, CronError> {
    if atom.is_empty() {
        return Err(CronError::new(format!("{field_name}字段缺少取值")));
    }
    let value = if let Ok(value) = atom.parse::<i64>() {
        value
    } else if let Some((_, value)) = names
        .iter()
        .find(|(name, _)| atom.eq_ignore_ascii_case(name))
    {
        *value
    } else {
        return Err(CronError::new(format!(
            "{field_name}字段取值 '{atom}' 无法识别"
        )));
    };
    if !(min..=max).contains(&value) {
        return Err(CronError::new(format!(
            "{field_name}字段取值 {value} 超出允许范围 {min}-{max}"
        )));
    }
    Ok(value)
}

/// 解析可选年份字段：`None` 表示不限年份。
fn parse_years(raw: &str) -> Result<Option<Vec<i16>>, CronError> {
    if raw == "*" || raw == "?" {
        return Ok(None);
    }
    if raw.is_empty() {
        return Err(CronError::new("年份字段为空"));
    }

    let mut years = Vec::new();
    for part in raw.split(',') {
        if part.is_empty() {
            return Err(CronError::new(format!("年份字段 '{raw}' 含空列表项")));
        }
        let (base, step) = split_step(part, "年份")?;
        let (start, end) = if base == "*" || base == "?" {
            (MIN_YEAR as i64, MAX_YEAR as i64)
        } else if let Some((left, right)) = base.split_once('-') {
            let start = parse_year_atom(left)?;
            let end = parse_year_atom(right)?;
            if start > end {
                return Err(CronError::new(format!(
                    "年份字段 '{part}' 范围起点大于终点"
                )));
            }
            (start, end)
        } else {
            let value = parse_year_atom(base)?;
            match step {
                Some(_) => (value, MAX_YEAR as i64),
                None => (value, value),
            }
        };

        let step = step.unwrap_or(1);
        let mut value = start;
        while value <= end {
            years.push(value as i16);
            value += step;
        }
    }

    // 去重并保持升序，供 next_allowed_year 二分/分区查找
    years.sort_unstable();
    years.dedup();
    if years.is_empty() {
        return Err(CronError::new(format!("年份字段 '{raw}' 没有有效取值")));
    }
    Ok(Some(years))
}

fn parse_year_atom(atom: &str) -> Result<i64, CronError> {
    let value: i64 = atom
        .parse()
        .map_err(|_| CronError::new(format!("年份字段取值 '{atom}' 不是整数")))?;
    if !(MIN_YEAR as i64..=MAX_YEAR as i64).contains(&value) {
        return Err(CronError::new(format!(
            "年份字段取值 {value} 超出允许范围 {MIN_YEAR}-{MAX_YEAR}"
        )));
    }
    Ok(value)
}

impl Cron {
    /// 求 `start` 之后（`inclusive=true` 时含 `start` 本身）最近的触发时刻。
    ///
    /// 结果与 `start` 处于同一时区；精度到秒（纳秒清零）。
    /// 表达式永不成立（如 2 月 30 日）或限定年份已全部过期时返回错误。
    pub fn find_next_occurrence(
        &self,
        start: &ZonedDateTime,
        inclusive: bool,
    ) -> Result<ZonedDateTime, CronError> {
        let tz = start.time_zone().clone();
        let dt = start.datetime();
        let mut y = dt.year() as i32;
        let mut mo = dt.month() as i32;
        let mut d = dt.day() as i32;
        let mut h = dt.hour() as i32;
        let mut mi = dt.minute() as i32;
        let mut s = dt.second() as i32;

        // 起点截断到整秒；独占（或起点带亚秒）时至少后移一秒
        if !inclusive || start.subsec_nanosecond() != 0 {
            (y, mo, d, h, mi, s) = add_one_second(y, mo, d, h, mi, s);
        }

        for _ in 0..MAX_SEARCH_STEPS {
            if !(MIN_YEAR..=MAX_YEAR).contains(&y) {
                break;
            }

            // 年：不允许时跳到下一个允许年份的 1 月 1 日
            if !self.year_matches(y) {
                match self.next_allowed_year(y + 1) {
                    Some(next_year) => {
                        y = next_year;
                        mo = 1;
                        d = 1;
                        h = 0;
                        mi = 0;
                        s = 0;
                        continue;
                    }
                    None => break,
                }
            }

            // 月：不允许时跳到同年的下一个允许月份，跨年则换年
            if !self.month_matches(mo) {
                match self.next_allowed_month(mo + 1) {
                    Some(next_month) => {
                        mo = next_month;
                        d = 1;
                        h = 0;
                        mi = 0;
                        s = 0;
                        continue;
                    }
                    None => match self.next_allowed_year(y + 1) {
                        Some(next_year) => {
                            y = next_year;
                            mo = self.first_allowed_month();
                            d = 1;
                            h = 0;
                            mi = 0;
                            s = 0;
                            continue;
                        }
                        None => break,
                    },
                }
            }

            // 日：先保证日期在当月内，再检查「日」与「星期」是否同时命中
            let dim = days_in_month(y, mo);
            if d > dim {
                d = 1;
                mo += 1;
                if mo > 12 {
                    mo = 1;
                    y += 1;
                }
                h = 0;
                mi = 0;
                s = 0;
                continue;
            }
            if !self.day_matches(y, mo, d) {
                d += 1;
                if d > dim {
                    d = 1;
                    mo += 1;
                    if mo > 12 {
                        mo = 1;
                        y += 1;
                    }
                }
                h = 0;
                mi = 0;
                s = 0;
                continue;
            }

            // 时：不允许时跳到当天下一个允许小时，没有则进入下一天
            if !self.hour_matches(h) {
                match self.next_allowed_hour(h + 1) {
                    Some(next_hour) => {
                        h = next_hour;
                        mi = 0;
                        s = 0;
                        continue;
                    }
                    None => {
                        d += 1;
                        if d > dim {
                            d = 1;
                            mo += 1;
                            if mo > 12 {
                                mo = 1;
                                y += 1;
                            }
                        }
                        h = 0;
                        mi = 0;
                        s = 0;
                        continue;
                    }
                }
            }

            // 分：不允许时跳到当前小时下一个允许分钟，没有则进位到下一小时
            if !self.minute_matches(mi) {
                match self.next_allowed_minute(mi + 1) {
                    Some(next_minute) => {
                        mi = next_minute;
                        s = 0;
                        continue;
                    }
                    None => {
                        h += 1;
                        mi = 0;
                        s = 0;
                        if h > 23 {
                            h = 0;
                            d += 1;
                            if d > dim {
                                d = 1;
                                mo += 1;
                                if mo > 12 {
                                    mo = 1;
                                    y += 1;
                                }
                            }
                        }
                        continue;
                    }
                }
            }

            // 秒：不允许时跳到当前分钟下一个允许秒，没有则进位到下一分钟
            if !self.second_matches(s) {
                match self.next_allowed_second(s + 1) {
                    Some(next_second) => {
                        s = next_second;
                        continue;
                    }
                    None => {
                        mi += 1;
                        s = 0;
                        if mi > 59 {
                            mi = 0;
                            h += 1;
                            if h > 23 {
                                h = 0;
                                d += 1;
                                if d > dim {
                                    d = 1;
                                    mo += 1;
                                    if mo > 12 {
                                        mo = 1;
                                        y += 1;
                                    }
                                }
                            }
                        }
                        continue;
                    }
                }
            }

            // 全部字段命中：换算为真实时刻
            let candidate = civil::date(y as i16, mo as i8, d as i8)
                .at(h as i8, mi as i8, s as i8, 0)
                .to_zoned_datetime(tz.clone())
                .map_err(|e| CronError::new(format!("构造触发时刻失败: {e}")))?;
            // 夏令时回拨时同一墙钟可能解析到更早的瞬时：不满足起点约束就顺延一秒
            if candidate < *start || (!inclusive && candidate == *start) {
                (y, mo, d, h, mi, s) = add_one_second(y, mo, d, h, mi, s);
                continue;
            }
            return Ok(candidate);
        }

        Err(CronError::new(
            "表达式在可搜索的时间范围内没有匹配的触发时刻",
        ))
    }

    fn year_matches(&self, year: i32) -> bool {
        if !(MIN_YEAR..=MAX_YEAR).contains(&year) {
            return false;
        }
        match &self.years {
            None => true,
            Some(years) => years.binary_search(&(year as i16)).is_ok(),
        }
    }

    fn next_allowed_year(&self, from: i32) -> Option<i32> {
        let from = from.max(MIN_YEAR);
        match &self.years {
            None => (from <= MAX_YEAR).then_some(from),
            Some(years) => {
                let index = years.partition_point(|&year| (year as i32) < from);
                years.get(index).map(|&year| year as i32)
            }
        }
    }

    fn month_matches(&self, month: i32) -> bool {
        (1..=12).contains(&month) && self.months & (1u16 << month) != 0
    }

    fn next_allowed_month(&self, from: i32) -> Option<i32> {
        (from.max(1)..=12).find(|&month| self.month_matches(month))
    }

    fn first_allowed_month(&self) -> i32 {
        self.next_allowed_month(1).unwrap_or(1)
    }

    fn hour_matches(&self, hour: i32) -> bool {
        (0..=23).contains(&hour) && self.hours & (1u32 << hour) != 0
    }

    fn next_allowed_hour(&self, from: i32) -> Option<i32> {
        (from.max(0)..=23).find(|&hour| self.hour_matches(hour))
    }

    fn minute_matches(&self, minute: i32) -> bool {
        (0..=59).contains(&minute) && self.minutes & (1u64 << minute) != 0
    }

    fn next_allowed_minute(&self, from: i32) -> Option<i32> {
        (from.max(0)..=59).find(|&minute| self.minute_matches(minute))
    }

    fn second_matches(&self, second: i32) -> bool {
        (0..=59).contains(&second) && self.seconds & (1u64 << second) != 0
    }

    fn next_allowed_second(&self, from: i32) -> Option<i32> {
        (from.max(0)..=59).find(|&second| self.second_matches(second))
    }

    /// 日与星期按「与」语义同时命中；任一字段为通配时其位图全为 1，自然退化为单条件。
    fn day_matches(&self, year: i32, month: i32, day: i32) -> bool {
        if self.days_of_month & (1u32 << day) == 0 {
            return false;
        }
        let weekday = civil::date(year as i16, month as i8, day as i8)
            .weekday()
            .to_sunday_zero_offset();
        self.days_of_week & (1u8 << weekday) != 0
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: i32) -> i32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// 公历日期时间 +1 秒（按日历进位，适合作为查找游标）。
fn add_one_second(
    year: i32,
    mut month: i32,
    mut day: i32,
    mut hour: i32,
    mut minute: i32,
    mut second: i32,
) -> (i32, i32, i32, i32, i32, i32) {
    second += 1;
    if second < 60 {
        return (year, month, day, hour, minute, second);
    }
    second = 0;
    minute += 1;
    if minute < 60 {
        return (year, month, day, hour, minute, second);
    }
    minute = 0;
    hour += 1;
    if hour < 24 {
        return (year, month, day, hour, minute, second);
    }
    hour = 0;
    day += 1;
    if day <= days_in_month(year, month) {
        return (year, month, day, hour, minute, second);
    }
    day = 1;
    month += 1;
    if month <= 12 {
        return (year, month, day, hour, minute, second);
    }
    (year + 1, 1, day, hour, minute, second)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::tz::{Offset, TimeZone};

    fn at(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> ZonedDateTime {
        jiff::civil::date(y, mo, d)
            .at(h, mi, s, 0)
            .to_zoned_datetime(TimeZone::fixed(Offset::from_seconds(8 * 3600).unwrap()))
            .unwrap()
    }

    #[test]
    fn test_seconds_field_is_required() {
        // 5 字段（无秒）必须被拒绝：项目契约是 6 字段 Quartz 风格
        assert!(parse_cron("0 * * * *").is_err());
        assert!(parse_cron("0 * * * * *").is_ok());
    }

    #[test]
    fn test_quartz_weekday_one_to_seven() {
        // 星期 0 非法，1-7 合法
        assert!(parse_cron("0 0 0 * * 0").is_err(), "星期 0 必须判为无效");
        for dow in 1..=7 {
            assert!(
                parse_cron(&format!("0 0 0 * * {dow}")).is_ok(),
                "星期取值 {dow} 应为合法"
            );
        }
    }

    #[test]
    fn test_quartz_weekday_mapping_matches_calendar() {
        // 2026-10-04 是周日：1=周日 应命中当天 09:00；7=周六 应命中 2026-10-10 09:00
        let base = at(2026, 10, 4, 0, 0, 0);
        let sunday = parse_cron("0 0 9 * * 1").unwrap();
        assert_eq!(
            sunday.find_next_occurrence(&base, false).unwrap(),
            at(2026, 10, 4, 9, 0, 0)
        );
        let saturday = parse_cron("0 0 9 * * 7").unwrap();
        assert_eq!(
            saturday.find_next_occurrence(&base, false).unwrap(),
            at(2026, 10, 10, 9, 0, 0)
        );

        // 名称写法与数字等价：Sun == 1
        let by_name = parse_cron("0 0 9 * * Sun").unwrap();
        assert_eq!(
            by_name.find_next_occurrence(&base, false).unwrap(),
            at(2026, 10, 4, 9, 0, 0)
        );
    }

    #[test]
    fn test_inclusive_and_exclusive_at_exact_match() {
        let schedule = parse_cron("0 0 10 * * *").unwrap();
        let exact = at(2026, 1, 1, 10, 0, 0);
        assert_eq!(
            schedule.find_next_occurrence(&exact, true).unwrap(),
            exact,
            "inclusive 应包含起点本身"
        );
        assert_eq!(
            schedule.find_next_occurrence(&exact, false).unwrap(),
            at(2026, 1, 2, 10, 0, 0),
            "exclusive 必须严格晚于起点"
        );

        // 起点带亚秒：即使 inclusive 也不能退回到更早的整秒
        let with_subsec = exact.with().subsec_nanosecond(500_000_000).build().unwrap();
        assert_eq!(
            schedule.find_next_occurrence(&with_subsec, true).unwrap(),
            at(2026, 1, 2, 10, 0, 0)
        );
    }

    #[test]
    fn test_lists_ranges_and_steps() {
        // 列表：每小时 15/45 分
        let list = parse_cron("0 15,45 10 * * *").unwrap();
        assert_eq!(
            list.find_next_occurrence(&at(2026, 1, 1, 10, 0, 0), false)
                .unwrap(),
            at(2026, 1, 1, 10, 15, 0)
        );

        // 步长：每 20 秒
        let step = parse_cron("*/20 * * * * *").unwrap();
        assert_eq!(
            step.find_next_occurrence(&at(2026, 1, 1, 10, 0, 0), false)
                .unwrap(),
            at(2026, 1, 1, 10, 0, 20)
        );

        // 范围 + 步长：8-18 点每 5 小时，并在 18 点收尾
        let range_step = parse_cron("0 0 8-18/5 * * *").unwrap();
        assert_eq!(
            range_step
                .find_next_occurrence(&at(2026, 1, 1, 12, 0, 0), false)
                .unwrap(),
            at(2026, 1, 1, 13, 0, 0)
        );
        assert_eq!(
            range_step
                .find_next_occurrence(&at(2026, 1, 1, 13, 0, 0), false)
                .unwrap(),
            at(2026, 1, 1, 18, 0, 0)
        );
        assert_eq!(
            range_step
                .find_next_occurrence(&at(2026, 1, 1, 18, 0, 0), false)
                .unwrap(),
            at(2026, 1, 2, 8, 0, 0)
        );

        // 单值带步长：从第 10 秒起每 15 秒
        let single_step = parse_cron("10/15 * * * * *").unwrap();
        assert_eq!(
            single_step
                .find_next_occurrence(&at(2026, 1, 1, 10, 0, 0), false)
                .unwrap(),
            at(2026, 1, 1, 10, 0, 10)
        );
        assert_eq!(
            single_step
                .find_next_occurrence(&at(2026, 1, 1, 10, 0, 10), false)
                .unwrap(),
            at(2026, 1, 1, 10, 0, 25)
        );
    }

    #[test]
    fn test_month_and_weekday_names_case_insensitive() {
        let base = at(2026, 1, 15, 0, 0, 0);
        let by_name = parse_cron("0 0 9 * jan mon").unwrap();
        assert_eq!(
            by_name.find_next_occurrence(&base, false).unwrap(),
            at(2026, 1, 19, 9, 0, 0),
            "2026-01-19 是 1 月的周一"
        );
        let by_number = parse_cron("0 0 9 * 1 2").unwrap();
        assert_eq!(
            by_number.find_next_occurrence(&base, false).unwrap(),
            at(2026, 1, 19, 9, 0, 0)
        );
    }

    #[test]
    fn test_dom_and_dow_both_must_match() {
        // 每月 1 日且必须是周一（「与」语义）
        let schedule = parse_cron("0 0 9 1 * 2").unwrap();
        let base = at(2026, 1, 2, 0, 0, 0);
        let next = schedule.find_next_occurrence(&base, false).unwrap();
        assert_eq!(next.day(), 1);
        assert_eq!(next.weekday().to_sunday_zero_offset(), 1);
        assert!(next > base);

        // 通配日时只受星期约束：周五
        let friday = parse_cron("0 0 9 * * 6").unwrap();
        let next = friday
            .find_next_occurrence(&at(2026, 1, 1, 0, 0, 0), false)
            .unwrap();
        assert_eq!(next.weekday().to_sunday_zero_offset(), 5);
        assert_eq!(next, at(2026, 1, 2, 9, 0, 0));
    }

    #[test]
    fn test_optional_year_field() {
        let schedule = parse_cron("0 0 0 1 1 * 2030").unwrap();
        assert_eq!(
            schedule
                .find_next_occurrence(&at(2026, 6, 1, 0, 0, 0), false)
                .unwrap(),
            at(2030, 1, 1, 0, 0, 0)
        );

        // 限定年份已过期：返回错误而不是无限向后找
        assert!(schedule
            .find_next_occurrence(&at(2031, 1, 1, 0, 0, 0), false)
            .is_err());

        // 年份范围/步长与通配
        let ranged = parse_cron("0 0 0 1 1 * 2028-2032/2").unwrap();
        assert_eq!(
            ranged
                .find_next_occurrence(&at(2026, 1, 1, 0, 0, 0), false)
                .unwrap(),
            at(2028, 1, 1, 0, 0, 0)
        );
        assert!(parse_cron("0 0 0 1 1 * *").is_ok());
    }

    #[test]
    fn test_impossible_date_returns_error() {
        // 2 月 30 日永不成立：必须限时返回错误，不能死循环
        let schedule = parse_cron("0 0 0 30 2 *").unwrap();
        assert!(schedule
            .find_next_occurrence(&at(2026, 1, 1, 0, 0, 0), false)
            .is_err());
    }

    #[test]
    fn test_invalid_expressions_are_rejected() {
        for expr in [
            "",
            "invalid",
            "0 * * * *",             // 只有 5 字段
            "0 0 0 * * * * *",       // 8 字段
            "60 * * * * *",          // 秒越界
            "* 60 * * * *",          // 分越界
            "* * 24 * * *",          // 时越界
            "* * * 0 * *",           // 日越界
            "* * * 32 * *",          // 日越界
            "* * * * 13 *",          // 月越界
            "* * * * * 8",           // 星期越界
            "* * * * * 0",           // 星期 0 非法
            "*/0 * * * * *",         // 步长为 0
            "1/ * * * * *",          // 步长缺失
            "10-5 * * * * *",        // 范围起点大于终点
            "0 0 0 * foo *",         // 非法月份名称
            "0 0 0 * * funday",      // 非法星期名称
            "? * * * * *",           // 问号只允许用于日/星期
            "0 0 0 * * * 0",         // 年份越界
            "0 0 0 1 1 * 2030,",     // 空列表项
            "0 0 0 1 1 * 2030/",     // 步长缺失
            "0 0 0 1 1 * 2030-2020", // 年份范围倒置
        ] {
            assert!(parse_cron(expr).is_err(), "表达式 '{expr}' 应判为非法");
        }

        // 日/星期允许 `?`（等同 `*`）
        assert!(parse_cron("0 0 0 ? * 1").is_ok());
        assert!(parse_cron("0 0 0 15 * ?").is_ok());
    }
}
