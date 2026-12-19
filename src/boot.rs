//! 开机触发：判定「本次启动是否发生在刚开机之后」，并按「程序启动后 N 秒」排期。
//!
//! 两个时间量的基准严格分离，这是本模块的全部复杂度来源：
//!
//! | 量 | 基准 | 作用 |
//! |----|------|------|
//! | `boot_window_secs` | 系统开机时刻 | 门控：这次启动算不算「刚开机」 |
//! | `boot_delay_secs` | 本进程启动时刻 | 排期：启动后多久执行 |
//!
//! 因为 deadline 恒等于「进程启动 + N」，它永远落在未来，所以**不存在**
//! 「启动晚了怎么办 / 错过要不要补跑」这类问题——这也是相对「开机后 N 秒」语义的最大简化。
//! 代价是窗口内进程崩溃被重新拉起时会再执行一次（设计文档 §6 方案 A，有意接受）。
//!
//! 判定只在启动时做一次，结果存进 [`BootRegistry`]；热重载不重算，否则改配置就等于
//! 开了一个绕过门控的手动触发入口。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::win32::handle::KernelHandle;
use crate::win32::toolhelp::{exe_name, for_each_process};

/// 「刚开机」的默认判定窗口（秒）。
///
/// 覆盖三种常见自启形态的开机到就绪耗时：服务「自动」约 10 秒、
/// 「自动(延迟启动)」约 120 秒、用户态自启（Run 键/登录计划任务）约 60 秒。
pub(crate) const DEFAULT_BOOT_WINDOW_SECS: u64 = 300;

/// 判定结果：本次启动与「刚开机」的关系。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootDecision {
    /// 配置里没有任何开机触发任务，未做判定（避免无意义地查询系统）
    Disabled,
    /// 拿不到系统开机时刻（`services.exe` 查询失败）
    Unavailable,
    /// 判定为刚开机：参与开机触发
    InWindow {
        boot_unix: i64,
        age_secs: u64,
        /// 开机时刻落在未来（系统时间尚未校准），按刚开机处理
        clock_skew: bool,
    },
    /// 距开机已超过窗口：本次运行完全不参与开机触发
    NotInWindow { boot_unix: i64, age_secs: u64 },
}

/// 纯函数：根据开机时刻、当前时刻与窗口宽度判定。
///
/// 边界取「含等号」：`age == window` 视为刚开机——窗口是"最多容忍多久"，
/// 恰好等于上限时不应被拒。
pub(crate) fn decide(boot_unix: Option<i64>, now_unix: i64, window_secs: u64) -> BootDecision {
    let Some(boot_unix) = boot_unix else {
        return BootDecision::Unavailable;
    };

    match now_unix.checked_sub(boot_unix) {
        // 开机时刻在未来：系统时间可能尚未校准，宁可多跑一次也不要让功能静默失效
        Some(age) if age < 0 => BootDecision::InWindow {
            boot_unix,
            age_secs: 0,
            clock_skew: true,
        },
        Some(age) => {
            let age_secs = age as u64;
            if age_secs <= window_secs {
                BootDecision::InWindow {
                    boot_unix,
                    age_secs,
                    clock_skew: false,
                }
            } else {
                BootDecision::NotInWindow {
                    boot_unix,
                    age_secs,
                }
            }
        }
        // 差值溢出 i64（时钟被设到极端值）：同样按刚开机处理
        None => BootDecision::InWindow {
            boot_unix,
            age_secs: 0,
            clock_skew: true,
        },
    }
}

/// 当前 unix 秒；时钟早于 1970 年时回退 0。
pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 读取系统「本次开机」时刻（unix 秒）。
///
/// **不能用 `GetTickCount64` / WMI `LastBootUpTime` / `systeminfo`**：Win10/11 默认开启
/// 快速启动，关机时内核会话写入 hiberfil、开机直接恢复，这些值都不会重置——按它们判定，
/// 这些机器上「关机→开机」永远算不出「刚开机」，功能静默失效。
///
/// 改用 `services.exe` 的进程创建时间：SCM 每次开机都由 `wininit.exe` 重新拉起，
/// 快速启动只休眠内核会话、用户态服务照常重启，因此它的创建时间天然等于「本次开机」。
/// 与内核开机相差约 1~3 秒，对窗口判定（百秒量级）完全够用。
///
/// 失败时不回退 uptime（uptime 在快速启动机器上本身就是错的，回退等于引入错误判定），
/// 由调用方按「无法确认」处理。
///
/// **匹配到多个同名进程时取创建时间最早的一个**，而不是「快照里第一个」：进程快照只给出
/// 可执行文件名（不含路径），任何人放一个同名 `services.exe` 在别处运行都会被匹配到；
/// 若按枚举顺序取第一个，一个同名进程就可能把「开机时刻」变成「它自己的启动时刻」→
/// `age_secs≈0` → 门控被绕过，任何时刻启动程序都会跑一遍开机任务。SCM 的 `services.exe`
/// 是开机时最早出现的那个，取最小值对枚举顺序与同名进程都不敏感。
pub(crate) fn boot_time_unix() -> Option<i64> {
    let mut matches = 0usize;
    let mut oldest: Option<i64> = None;

    let snapshot_ok = for_each_process(|pe| {
        if exe_name(pe).eq_ignore_ascii_case("services.exe") {
            matches += 1;
            if let Some(created) = process_creation_unix(pe.th32ProcessID) {
                oldest = Some(oldest.map_or(created, |prev| prev.min(created)));
            }
        }
        true
    });

    if !snapshot_ok {
        log::debug!("读取开机时刻失败：进程快照创建失败（权限不足或资源耗尽）");
        return None;
    }
    if matches == 0 {
        log::debug!("读取开机时刻失败：进程列表中没有 services.exe");
        return None;
    }
    if matches > 1 {
        log::debug!(
            "进程列表中有 {} 个 services.exe，取创建时间最早的一个作为开机时刻",
            matches
        );
    }

    match oldest {
        Some(created) => Some(created),
        None => {
            log::debug!(
                "读取开机时刻失败：{} 个 services.exe 的创建时间都取不到",
                matches
            );
            None
        }
    }
}

/// 指定进程的创建时间（unix 秒）。
///
/// `PROCESS_QUERY_LIMITED_INFORMATION` 足以查询 `services.exe` 这类其他账户/SYSTEM 进程的
/// 时间信息，不需要提权。
fn process_creation_unix(pid: u32) -> Option<i64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let handle =
        KernelHandle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) });
    if handle.is_null() {
        log::debug!(
            "读取进程 {} 创建时间失败：OpenProcess 出错 {}",
            pid,
            std::io::Error::last_os_error()
        );
        return None;
    }

    let zeroed = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut creation = zeroed;
    let mut exit = zeroed;
    let mut kernel = zeroed;
    let mut user = zeroed;
    let ok = unsafe {
        GetProcessTimes(
            handle.raw(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok == 0 {
        log::debug!(
            "读取进程 {} 创建时间失败：GetProcessTimes 出错 {}",
            pid,
            std::io::Error::last_os_error()
        );
        return None;
    }

    filetime_to_unix(creation)
        .inspect_err(|reason| {
            log::debug!("读取进程 {} 创建时间失败：{}", pid, reason);
        })
        .ok()
}

/// FILETIME（自 1601-01-01 起的 100ns 计数）→ unix 秒。
fn filetime_to_unix(ft: windows_sys::Win32::Foundation::FILETIME) -> Result<i64, &'static str> {
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600;

    let ticks = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
    let secs = ticks / 10_000_000;
    if secs < EPOCH_DIFF_SECS {
        return Err("FILETIME 早于 1970 年，时间值异常");
    }
    Ok((secs - EPOCH_DIFF_SECS) as i64)
}

/// 热重载后的重算结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RearmOutcome {
    /// 启动时未登记（热重载新增的任务），本次运行不参与开机触发
    NotRegistered,
    /// 延时有变化，deadline 已按新值重算
    Updated,
    /// 延时未变
    Unchanged,
    /// 已执行过，保持不再触发
    Fired,
}

/// 单任务的开机触发状态。
#[derive(Debug, Clone, Copy)]
struct BootEntry {
    deadline: Instant,
    delay_secs: u64,
    fired: bool,
}

/// 开机触发的判定结果 + 各任务排期。
///
/// 内部 `Mutex` 只做微秒级的 map 操作，不跨 `await` 持有。
pub(crate) struct BootRegistry {
    decision: BootDecision,
    /// 本进程启动时刻：`boot_delay_secs` 的排期基准
    process_start: Instant,
    entries: Mutex<HashMap<String, BootEntry>>,
}

impl BootRegistry {
    pub(crate) fn new(decision: BootDecision, process_start: Instant) -> Self {
        Self {
            decision,
            process_start,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn decision(&self) -> BootDecision {
        self.decision
    }

    /// 是否参与开机触发（判定为刚开机）。
    pub(crate) fn is_armed(&self) -> bool {
        matches!(self.decision, BootDecision::InWindow { .. })
    }

    /// 启动时登记一个开机触发任务，返回其 deadline；未判定为刚开机时返回 `None`。
    ///
    /// 已登记过的不重复登记（保留原 deadline 与 fired 状态）。
    pub(crate) fn arm(&self, key: &str, delay_secs: u64) -> Option<Instant> {
        if !self.is_armed() {
            return None;
        }

        let mut entries = self.entries();
        if entries.contains_key(key) {
            return None;
        }
        let deadline = self.process_start + Duration::from_secs(delay_secs);
        entries.insert(
            key.to_string(),
            BootEntry {
                deadline,
                delay_secs,
                fired: false,
            },
        );
        Some(deadline)
    }

    /// 热重载后按最新 `boot_delay_secs` 重算 deadline。
    ///
    /// 只更新**已经存在**的条目：热重载新增的任务不登记——否则「程序启动后 N 秒」
    /// 这个基准早已过去，新增配置会立刻执行一次，等于给了个隐式手动触发入口。
    pub(crate) fn rearm(&self, key: &str, delay_secs: u64) -> RearmOutcome {
        let mut entries = self.entries();
        let Some(entry) = entries.get_mut(key) else {
            return RearmOutcome::NotRegistered;
        };
        if entry.fired {
            return RearmOutcome::Fired;
        }
        if entry.delay_secs == delay_secs {
            return RearmOutcome::Unchanged;
        }
        entry.delay_secs = delay_secs;
        entry.deadline = self.process_start + Duration::from_secs(delay_secs);
        RearmOutcome::Updated
    }

    /// 取出已到期的任务（按 deadline、任务名排序，保证每轮投递顺序稳定）。
    ///
    /// 返回即置 `fired`：宁可漏跑一次，也不重复跑。
    pub(crate) fn poll_due(&self, now: Instant) -> Vec<(String, u64)> {
        let mut entries = self.entries();

        let mut due: Vec<(Instant, String, u64)> = entries
            .iter()
            .filter(|(_, entry)| !entry.fired && entry.deadline <= now)
            .map(|(key, entry)| (entry.deadline, key.clone(), entry.delay_secs))
            .collect();

        if due.is_empty() {
            return Vec::new();
        }

        due.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, key, _) in &due {
            if let Some(entry) = entries.get_mut(key) {
                entry.fired = true;
            }
        }
        due.into_iter()
            .map(|(_, key, delay)| (key, delay))
            .collect()
    }

    /// 最近一个未触发的 deadline，用于把调度器的休眠时长压到它之前。
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.entries()
            .values()
            .filter(|entry| !entry.fired)
            .map(|entry| entry.deadline)
            .min()
    }

    /// 只保留仍然存在且启用的任务（热重载删除/禁用时调用）。
    pub(crate) fn retain(&self, alive: &HashSet<String>) {
        let mut entries = self.entries();
        if entries.len() == alive.len() && entries.keys().all(|key| alive.contains(key)) {
            return;
        }
        entries.retain(|key, _| alive.contains(key));
    }

    /// 当前距系统开机的秒数（仅判定为刚开机时有意义），用于日志。
    pub(crate) fn boot_age_secs(&self, now: Instant) -> Option<u64> {
        match self.decision {
            BootDecision::InWindow { age_secs, .. } => {
                Some(age_secs + now.saturating_duration_since(self.process_start).as_secs())
            }
            _ => None,
        }
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<String, BootEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 人类可读的时长：「3 小时 12 分」。
pub(crate) fn fmt_age(secs: u64) -> String {
    match secs {
        0..=59 => format!("{} 秒", secs),
        60..=3599 => format!("{} 分 {} 秒", secs / 60, secs % 60),
        _ => format!("{} 小时 {} 分", secs / 3600, (secs % 3600) / 60),
    }
}

/// unix 秒 → 本地时间字符串，用于日志。
pub(crate) fn fmt_ts(unix: i64) -> String {
    jiff::Timestamp::from_second(unix)
        .map(|ts| {
            ts.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|_| format!("<非法时间戳 {}>", unix))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: u64 = 300;

    #[test]
    fn test_decide_inside_window() {
        // 开机 10 秒后启动：参与开机触发
        assert_eq!(
            decide(Some(1000), 1010, WINDOW),
            BootDecision::InWindow {
                boot_unix: 1000,
                age_secs: 10,
                clock_skew: false
            }
        );
    }

    #[test]
    fn test_decide_window_boundary_is_inclusive() {
        // 恰好等于窗口上限：视为刚开机（窗口语义是"最多容忍多久"）
        assert_eq!(
            decide(Some(1000), 1000 + WINDOW as i64, WINDOW),
            BootDecision::InWindow {
                boot_unix: 1000,
                age_secs: WINDOW,
                clock_skew: false
            }
        );
    }

    #[test]
    fn test_decide_outside_window() {
        // 开机 1 小时后启动：不参与
        assert_eq!(
            decide(Some(1000), 1000 + 3600, WINDOW),
            BootDecision::NotInWindow {
                boot_unix: 1000,
                age_secs: 3600
            }
        );
    }

    #[test]
    fn test_decide_clock_skew_treated_as_just_booted() {
        // 开机时刻在未来（时间未校准）：按刚开机处理并标记 clock_skew
        assert_eq!(
            decide(Some(2000), 1000, WINDOW),
            BootDecision::InWindow {
                boot_unix: 2000,
                age_secs: 0,
                clock_skew: true
            }
        );
    }

    #[test]
    fn test_decide_without_boot_time_is_unavailable() {
        assert_eq!(decide(None, 1000, WINDOW), BootDecision::Unavailable);
    }

    #[test]
    fn test_arm_respects_gate() {
        // 未判定为刚开机时，arm 必须拒绝登记
        let registry = BootRegistry::new(
            BootDecision::NotInWindow {
                boot_unix: 1000,
                age_secs: 3600,
            },
            Instant::now(),
        );
        assert!(registry.arm("t", 5).is_none());
        assert!(registry.next_deadline().is_none());
        assert!(registry.poll_due(Instant::now()).is_empty());
    }

    #[test]
    fn test_poll_due_fires_once() {
        let now = Instant::now();
        let registry = BootRegistry::new(
            BootDecision::InWindow {
                boot_unix: 1000,
                age_secs: 10,
                clock_skew: false,
            },
            now - Duration::from_secs(10),
        );
        // 进程"启动"于 10 秒前，延时 5 秒 → deadline 已过
        assert!(registry.arm("warmup", 5).is_some());

        let due = registry.poll_due(now);
        assert_eq!(due, vec![("warmup".to_string(), 5)]);
        assert!(registry.poll_due(now).is_empty(), "同一任务一生只投递一次");
        assert!(registry.next_deadline().is_none(), "已触发的不再参与唤醒");
    }

    #[test]
    fn test_next_deadline_picks_earliest() {
        let now = Instant::now();
        let registry = BootRegistry::new(
            BootDecision::InWindow {
                boot_unix: 1000,
                age_secs: 10,
                clock_skew: false,
            },
            now,
        );
        registry.arm("late", 60).unwrap();
        let early = registry.arm("early", 10).unwrap();

        assert_eq!(registry.next_deadline(), Some(early));
        assert!(registry.poll_due(now).is_empty(), "未到点不应投递");
    }

    #[test]
    fn test_rearm_updates_deadline_and_keeps_fired() {
        let now = Instant::now();
        let registry = BootRegistry::new(
            BootDecision::InWindow {
                boot_unix: 1000,
                age_secs: 10,
                clock_skew: false,
            },
            now,
        );
        registry.arm("t", 100).unwrap();

        assert_eq!(registry.rearm("t", 100), RearmOutcome::Unchanged);
        assert_eq!(registry.rearm("t", 5), RearmOutcome::Updated);
        // 改了延时后 deadline 提前到 now+5s
        assert_eq!(registry.next_deadline(), Some(now + Duration::from_secs(5)));

        // 已触发的任务不再被热重载重新拉起来
        let _ = registry.poll_due(now + Duration::from_secs(10));
        assert_eq!(registry.rearm("t", 999), RearmOutcome::Fired);
    }

    #[test]
    fn test_rearm_does_not_register_new_task() {
        // 热重载新增的任务不能被登记，否则「启动后 N 秒」的基准早已过去，会立刻执行
        let registry = BootRegistry::new(
            BootDecision::InWindow {
                boot_unix: 1000,
                age_secs: 10,
                clock_skew: false,
            },
            Instant::now(),
        );
        assert_eq!(registry.rearm("brand-new", 5), RearmOutcome::NotRegistered);
        assert!(registry.next_deadline().is_none());
    }

    #[test]
    fn test_retain_drops_removed_tasks() {
        let registry = BootRegistry::new(
            BootDecision::InWindow {
                boot_unix: 1000,
                age_secs: 10,
                clock_skew: false,
            },
            Instant::now(),
        );
        registry.arm("keep", 5).unwrap();
        registry.arm("drop", 5).unwrap();

        let alive: HashSet<String> = ["keep".to_string()].into_iter().collect();
        registry.retain(&alive);

        let due = registry.poll_due(Instant::now() + Duration::from_secs(10));
        assert_eq!(due, vec![("keep".to_string(), 5)]);
    }

    #[test]
    fn test_boot_age_grows_with_process_uptime() {
        let now = Instant::now();
        let registry = BootRegistry::new(
            BootDecision::InWindow {
                boot_unix: 1000,
                age_secs: 10,
                clock_skew: false,
            },
            now,
        );
        assert_eq!(registry.boot_age_secs(now), Some(10));
        assert_eq!(
            registry.boot_age_secs(now + Duration::from_secs(60)),
            Some(70)
        );
    }

    #[test]
    fn test_fmt_age() {
        assert_eq!(fmt_age(0), "0 秒");
        assert_eq!(fmt_age(59), "59 秒");
        assert_eq!(fmt_age(60), "1 分 0 秒");
        assert_eq!(fmt_age(3599), "59 分 59 秒");
        assert_eq!(fmt_age(3600), "1 小时 0 分");
        assert_eq!(fmt_age(11_520), "3 小时 12 分");
    }

    #[test]
    fn test_exe_name_match_is_case_insensitive_and_stops_at_nul() {
        // 走 boot_time_unix 的同一条判定路径：快照条目 → 名称 → 忽略大小写比对
        let mut entry =
            windows_sys::Win32::System::Diagnostics::ToolHelp::PROCESSENTRY32W::default();
        for (slot, unit) in entry
            .szExeFile
            .iter_mut()
            .zip("Services.EXE".encode_utf16())
        {
            *slot = unit;
        }
        let name = exe_name(&entry);
        assert!(name.eq_ignore_ascii_case("services.exe"));
        assert!(!name.eq_ignore_ascii_case("wininit.exe"));
    }

    /// 真机手工验证：打印读到的开机时刻，便于与 `Get-Process services` 的 StartTime 对照。
    #[test]
    #[ignore = "读取真实系统开机时刻，手动执行 cargo test --lib manual_boot_time -- --ignored --nocapture"]
    fn manual_boot_time() {
        let boot = boot_time_unix().expect("应能读到 services.exe 创建时间");
        println!("boot_time_unix = {} ({})", boot, fmt_ts(boot));
        println!("now_unix       = {} ({})", now_unix(), fmt_ts(now_unix()));
        println!("距开机         = {}", fmt_age((now_unix() - boot) as u64));

        assert!(boot > 0, "开机时刻必须是正整数");
        assert!(boot <= now_unix() + 60, "开机时刻不应明显晚于当前时间");
    }
}
