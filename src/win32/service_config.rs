//! 服务配置的**写入侧**：启动类型、服务描述、失败自动恢复动作、延迟自动启动。
//!
//! 与 [`super::scm`]（只读查询）分工明确：本模块只在 `server install` 路径出现，
//! 需要 `SERVICE_ALL_ACCESS` 句柄，且每项设置对应各自的 Win32 结构与调用：
//!
//! | 设置项 | Win32 调用 | 目的 |
//! |--------|-----------|------|
//! | 启动类型 | `ChangeServiceConfigW`（与 binPath 更新共用一个调用） | `--start-type` 生效 |
//! | 服务描述 | `ChangeServiceConfig2W` + `SERVICE_DESCRIPTIONW` | `services.msc` 里能读到这是干什么的 |
//! | 失败自动恢复 | `ChangeServiceConfig2W` + `SERVICE_FAILURE_ACTIONSW` | 进程异常退出后被 SCM 拉起 |
//! | 非崩溃失败同样恢复 | `SERVICE_FAILURE_ACTIONS_FLAG` | 配置错误导致 `main` 返回非零时也能恢复 |
//! | 延迟自动启动 | `SERVICE_DELAYED_AUTO_START_INFO` | 开机时不与系统服务抢磁盘 |
//!
//! 各项 2 号设置（描述、失败恢复及其非崩溃标志、延迟启动标记）**互不牵连**：任一项失败只记该项（由调用方打成 WARN），不影响其余项，
//! 也不让安装整体失败——服务已经装好，只因「没权限写描述」就报错退出，只会让人重装一遍，
//! 而重装同样解决不了权限问题。

use std::ffi::c_void;

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SERVICE_AUTO_START,
    SERVICE_CONFIG, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
    SERVICE_DELAYED_AUTO_START_INFO, SERVICE_DEMAND_START, SERVICE_DESCRIPTIONW, SERVICE_DISABLED,
    SERVICE_FAILURE_ACTIONSW, SERVICE_FAILURE_ACTIONS_FLAG,
};

/// 失败恢复的计数器重置周期（秒）：一天内累计的次数不清零。
///
/// SCM 的失败计数是「周期内第几次失败」：周期太短会让持续一轮的故障反复
/// 触发「第一次 5 秒重启」，周期太长则「偶尔挂一次」的计数永久累加、
/// 最终把重启动作耗尽。一天与实际排障节奏吻合。
pub(crate) const FAILURE_RESET_PERIOD_SECS: u32 = 86_400;

/// 失败后重启的等待秒数，按「第 1/2/3 次失败」依次生效；用尽后 SCM 放弃恢复。
///
/// 递增而不是等间隔：首次多半是偶发（立刻拉起），连续失败通常是配置或依赖坏了，
/// 拉起的间隔拉长，给人工发现与修复留时间，也避免日志被刷爆。
pub(crate) const FAILURE_RESTART_DELAYS_SECS: [u32; 3] = [5, 10, 30];

/// `server install --start-type` 的取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServiceStartType {
    /// 自动（默认）
    Auto,
    /// 自动（延迟启动）：登录后约 2 分钟启动，避开开机时的磁盘/CPU 争抢
    DelayedAuto,
    /// 手动
    Manual,
    /// 禁用
    Disabled,
}

impl ServiceStartType {
    pub(crate) const DEFAULT: Self = Self::Auto;

    /// 命令行可选值清单（错误提示原样带出，避免文案与解析两处漂移）
    pub(crate) const CHOICES: &'static str = "auto | delayed | manual | disabled";

    /// 解析命令行取值，无法识别时返回 `None` 由调用方报错。
    ///
    /// 接受 `delayed` / `delayed-auto` / `auto-delayed`：这个词没有公认的写法，
    /// 三个都认比让使用者猜一个更实际。
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "automatic" => Some(Self::Auto),
            "delayed" | "delayed-auto" | "auto-delayed" | "delayed_auto" => Some(Self::DelayedAuto),
            "manual" | "demand" => Some(Self::Manual),
            "disabled" | "disable" => Some(Self::Disabled),
            _ => None,
        }
    }

    /// `CreateServiceW` / `ChangeServiceConfigW` 的 `dwStartType`
    pub(crate) fn raw(self) -> u32 {
        match self {
            Self::Auto | Self::DelayedAuto => SERVICE_AUTO_START,
            Self::Manual => SERVICE_DEMAND_START,
            Self::Disabled => SERVICE_DISABLED,
        }
    }

    /// 「延迟启动」不是独立的启动类型，而是「自动」+ 一个附加标记位
    pub(crate) fn is_delayed(self) -> bool {
        matches!(self, Self::DelayedAuto)
    }

    /// 该类型是否需要写延迟启动标记（手动/禁用写这个标记没有意义）
    pub(crate) fn supports_delayed_flag(self) -> bool {
        matches!(self, Self::Auto | Self::DelayedAuto)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动 (Auto)",
            Self::DelayedAuto => "自动（延迟启动）(Delayed Auto)",
            Self::Manual => "手动 (Manual)",
            Self::Disabled => "禁用 (Disabled)",
        }
    }
}

/// 单项设置的名称与结果。失败时带 Win32 错误码，调用方据此打印可诊断的 WARN。
#[derive(Debug)]
pub(crate) struct SettingOutcome {
    pub(crate) name: &'static str,
    pub(crate) result: Result<(), u32>,
}

/// 构造失败恢复动作数组：三次重启，延迟取自 [`FAILURE_RESTART_DELAYS_SECS`]。
fn restart_actions() -> [SC_ACTION; FAILURE_RESTART_DELAYS_SECS.len()] {
    FAILURE_RESTART_DELAYS_SECS.map(|delay| SC_ACTION {
        Type: SC_ACTION_RESTART,
        Delay: delay,
    })
}

/// 调 `ChangeServiceConfig2W`，失败时把 `GetLastError` 作为错误码返回。
///
/// # Safety
/// `info` 必须指向与 `level` 匹配的结构体，且其内部指针在调用期间保持有效。
unsafe fn set_config2(
    service: SC_HANDLE,
    level: SERVICE_CONFIG,
    info: *const c_void,
) -> Result<(), u32> {
    if ChangeServiceConfig2W(service, level, info) == 0 {
        Err(GetLastError())
    } else {
        Ok(())
    }
}

/// 写入描述、失败恢复动作与延迟启动标记；启动类型本身由 `ChangeServiceConfigW` 一并更新。
///
/// # Safety
/// `service` 必须是已打开、具 `SERVICE_CHANGE_CONFIG` 权限（`SERVICE_ALL_ACCESS` 已含）的服务句柄。
pub(crate) unsafe fn apply_extended(
    service: SC_HANDLE,
    start_type: ServiceStartType,
    description: &str,
) -> Vec<SettingOutcome> {
    let mut outcomes = Vec::with_capacity(3);

    // 1. 服务描述：services.msc 的「描述」列
    let mut description_w = crate::wchar::to_wide(description);
    let desc = SERVICE_DESCRIPTIONW {
        lpDescription: description_w.as_mut_ptr(),
    };
    outcomes.push(SettingOutcome {
        name: "服务描述",
        result: set_config2(
            service,
            SERVICE_CONFIG_DESCRIPTION,
            &desc as *const SERVICE_DESCRIPTIONW as *const c_void,
        ),
    });

    // 2. 失败恢复：SCM 在服务异常退出后按延迟重启
    let mut actions = restart_actions();
    let failure = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: FAILURE_RESET_PERIOD_SECS,
        // 不重启整机、不跑自定义命令：只做「把这个服务重新拉起来」这一件事
        lpRebootMsg: std::ptr::null_mut(),
        lpCommand: std::ptr::null_mut(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    outcomes.push(SettingOutcome {
        name: "失败自动恢复",
        result: set_config2(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            &failure as *const SERVICE_FAILURE_ACTIONSW as *const c_void,
        ),
    });

    // 3. 让失败动作对「非崩溃退出」同样生效。
    //    默认 SCM 只在进程崩溃（未处理异常）时触发恢复动作；本服务的典型故障是
    //    「配置校验失败 → 上报非零退出码 → 正常退出」，不开这个开关就等于配了不生效。
    let flag = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: 1,
    };
    outcomes.push(SettingOutcome {
        name: "非崩溃失败恢复",
        result: set_config2(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            &flag as *const SERVICE_FAILURE_ACTIONS_FLAG as *const c_void,
        ),
    });

    // 4. 延迟启动标记：显式写 0/1，否则「延迟启动 → 自动」的改写不会撤销旧标记。
    //    手动/禁用下这个标记无意义（SCM 只认自动启动时的值），跳过以免留下无解释的失败项。
    if start_type.supports_delayed_flag() {
        let delayed = SERVICE_DELAYED_AUTO_START_INFO {
            fDelayedAutostart: if start_type.is_delayed() { 1 } else { 0 },
        };
        outcomes.push(SettingOutcome {
            name: "延迟自动启动",
            result: set_config2(
                service,
                SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
                &delayed as *const SERVICE_DELAYED_AUTO_START_INFO as *const c_void,
            ),
        });
    }

    outcomes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_start_type_accepts_documented_spellings() {
        assert_eq!(
            ServiceStartType::parse("auto"),
            Some(ServiceStartType::Auto)
        );
        assert_eq!(
            ServiceStartType::parse("AUTOMATIC"),
            Some(ServiceStartType::Auto)
        );
        // 「延迟启动」有多种写法，三个都认
        for spelling in ["delayed", "delayed-auto", "auto-delayed", "delayed_auto"] {
            assert_eq!(
                ServiceStartType::parse(spelling),
                Some(ServiceStartType::DelayedAuto),
                "{spelling} 应解析为延迟启动"
            );
        }
        assert_eq!(
            ServiceStartType::parse(" manual "),
            Some(ServiceStartType::Manual)
        );
        assert_eq!(
            ServiceStartType::parse("disable"),
            Some(ServiceStartType::Disabled)
        );
        assert_eq!(ServiceStartType::parse("boot"), None);
        assert_eq!(ServiceStartType::parse(""), None);
    }

    #[test]
    fn test_start_type_raw_values_match_win32_constants() {
        // 延迟启动与普通自动共用 SERVICE_AUTO_START，差异只在附加标记
        assert_eq!(ServiceStartType::Auto.raw(), SERVICE_AUTO_START);
        assert_eq!(ServiceStartType::DelayedAuto.raw(), SERVICE_AUTO_START);
        assert_eq!(ServiceStartType::Manual.raw(), SERVICE_DEMAND_START);
        assert_eq!(ServiceStartType::Disabled.raw(), SERVICE_DISABLED);

        assert!(ServiceStartType::DelayedAuto.is_delayed());
        assert!(!ServiceStartType::Auto.is_delayed());
        assert!(!ServiceStartType::Manual.is_delayed());
    }

    #[test]
    fn test_delayed_flag_only_written_for_auto_start_types() {
        // 手动/禁用下写延迟标记没有意义，必须跳过（否则 install 会多出一项
        // 「延迟自动启动失败」，让人以为是权限问题）
        assert!(ServiceStartType::Auto.supports_delayed_flag());
        assert!(ServiceStartType::DelayedAuto.supports_delayed_flag());
        assert!(!ServiceStartType::Manual.supports_delayed_flag());
        assert!(!ServiceStartType::Disabled.supports_delayed_flag());
    }

    #[test]
    fn test_restart_actions_are_restart_with_increasing_delay() {
        let actions = restart_actions();
        assert_eq!(actions.len(), FAILURE_RESTART_DELAYS_SECS.len());
        for (action, expected_delay) in actions.iter().zip(FAILURE_RESTART_DELAYS_SECS) {
            assert_eq!(action.Type, SC_ACTION_RESTART, "只允许「重启服务」动作");
            assert_eq!(action.Delay, expected_delay);
        }
        // 延迟必须递增：连续失败时逐步拉长，避免快速重启把日志刷爆
        assert!(actions[0].Delay < actions[1].Delay);
        assert!(actions[1].Delay < actions[2].Delay);
    }

    #[test]
    fn test_start_type_labels_are_distinguishable() {
        // 安装输出会直接打印这行文案：四种取值必须互不重复，否则用户看不出装成了哪种
        let labels = [
            ServiceStartType::Auto.label(),
            ServiceStartType::DelayedAuto.label(),
            ServiceStartType::Manual.label(),
            ServiceStartType::Disabled.label(),
        ];
        for (i, a) in labels.iter().enumerate() {
            for b in &labels[i + 1..] {
                assert_ne!(a, b, "启动类型文案重复: {a}");
            }
        }
        assert_eq!(
            ServiceStartType::DEFAULT,
            ServiceStartType::Auto,
            "不指定 --start-type 时必须装成「自动」，与历史行为一致"
        );
    }
}
