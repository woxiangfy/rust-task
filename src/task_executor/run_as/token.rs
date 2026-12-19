//! 令牌准备与会话枚举：为 `CreateProcessAsUserW` 准备启动令牌及其生命周期资源。
//!
//! 职责聚焦「用户令牌」这一共享层，被 [`super::run_as`] 的两条进程路径共用：
//! - 会话枚举：定位 `run_as` 用户实际登录的终端服务会话（`WTSEnumerateSessionsW`，
//!   兼容 RDP/快速用户切换），并用 `WTSQueryUserToken` 取登录用户真实令牌；
//! - 用户配置文件：`LoadUserProfileW` 加载 HKCU（Electron/Chromium 启动必需）；
//! - 环境块：`CreateEnvironmentBlock` 按目标用户令牌生成（USERPROFILE/APPDATA/TEMP
//!   指向其配置目录，避免沿用 SYSTEM 环境块导致崩溃）；
//! - 桌面与创建标志：`show_window=true` 时附加交互式桌面、禁用 `CREATE_NO_WINDOW`。

use crate::win32::flags::{CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT};

use {
    std::ffi::c_void,
    std::ptr::null_mut,
    windows_sys::{
        core::PWSTR,
        Win32::{
            Foundation::{CloseHandle, HANDLE},
            Security::{
                EqualSid, GetTokenInformation, SetTokenInformation, TokenSessionId, TokenUser,
                PSID, TOKEN_USER,
            },
            System::{
                Environment::{
                    CreateEnvironmentBlock, DestroyEnvironmentBlock, FreeEnvironmentStringsW,
                    GetEnvironmentStringsW,
                },
                RemoteDesktop::{
                    WTSActive, WTSDisconnected, WTSEnumerateSessionsW, WTSFreeMemory,
                    WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW, WTSQueryUserToken,
                    WTSUserName, WTS_CURRENT_SERVER_HANDLE, WTS_SESSION_INFOW,
                },
                Threading::{STARTF_USESHOWWINDOW, STARTUPINFOW},
            },
            UI::{
                Shell::{LoadUserProfileW, UnloadUserProfile, PROFILEINFOW},
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
    },
};

/// 活动控制台会话不存在时 WTSGetActiveConsoleSessionId 的返回值
const INVALID_SESSION_ID: u32 = 0xFFFF_FFFF;

/// 加载配置文件时禁止弹出"配置文件服务"错误对话框（`PI_NOUI`）
const PI_NOUI: u32 = 0x0000_0001;

/// 交互式桌面名（宽字符、NUL 结尾）
fn desktop_wide() -> Vec<u16> {
    crate::wchar::to_wide("winsta0\\default")
}

/// 把令牌改挂到指定会话（需要 SeTcbPrivilege，仅本地系统账户服务具备）
fn set_token_session(token: HANDLE, session_id: u32) -> bool {
    let ok = unsafe {
        SetTokenInformation(
            token,
            TokenSessionId,
            &session_id as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    if ok == 0 {
        log::warn!(
            "SetTokenInformation(TokenSessionId={}) 失败: {}（服务需以本地系统账户运行），窗口可能无法显示",
            session_id,
            std::io::Error::last_os_error()
        );
        false
    } else {
        log::debug!("用户令牌已附加到活动控制台会话 {}", session_id);
        true
    }
}

/// GetTokenInformation(TokenUser) 的结果缓冲；Vec 保证 SID 指针在使用期间有效
struct TokenUserInfo(Vec<u8>);

impl TokenUserInfo {
    /// 查询令牌关联用户的 SID
    fn query(token: HANDLE) -> Option<Self> {
        let mut len: u32 = 0;
        unsafe {
            GetTokenInformation(token, TokenUser, null_mut(), 0, &mut len);
        }
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr() as *mut c_void,
                len,
                &mut len,
            )
        };
        if ok == 0 {
            return None;
        }
        Some(Self(buf))
    }

    fn sid(&self) -> PSID {
        unsafe { (*(self.0.as_ptr() as *const TOKEN_USER)).User.Sid }
    }
}

/// 两个令牌是否属于同一用户（按 SID 比对）
fn tokens_same_user(a: HANDLE, b: HANDLE) -> bool {
    match (TokenUserInfo::query(a), TokenUserInfo::query(b)) {
        (Some(x), Some(y)) => unsafe { EqualSid(x.sid(), y.sid()) != 0 },
        _ => false,
    }
}

/// 加载用户配置文件（加载 HKCU 配置单元），成功返回 `PROFILEINFOW.hProfile`。
///
/// MSDN 明确：`CreateProcessAsUserW` 不会加载目标用户的配置文件到 HKEY_USERS，
/// 访问 HKCU 前必须先 `LoadUserProfile`。Electron/Chromium 启动早期读写 HKCU，
/// 缺失时会断言失败（退出码 0x80000003）。需要 SeRestore/SeBackup 特权
/// （本地系统账户默认具备）；失败仅告警，进程仍尝试启动。
///
/// 注意返回值语义：`LoadUserProfileW` 本身返回 `BOOL`，配置文件句柄只从
/// `lpProfileInfo->hProfile` 回传。必须按出参取句柄——把 BOOL 当句柄会拿到 1，
/// 之后的 `UnloadUserProfile` 必然失败（旧的手写声明正是错在这里）。
fn load_user_profile(token: HANDLE, username: &str) -> HANDLE {
    // PROFILEINFOW 的字段需要可写指针，故此处要求 mut 绑定
    let mut username_wide: Vec<u16> = crate::wchar::to_wide(username);
    let mut info = PROFILEINFOW {
        dwSize: std::mem::size_of::<PROFILEINFOW>() as u32,
        dwFlags: PI_NOUI,
        lpUserName: username_wide.as_mut_ptr(),
        lpProfilePath: null_mut(),
        lpDefaultPath: null_mut(),
        lpServerName: null_mut(),
        lpPolicyPath: null_mut(),
        hProfile: null_mut(),
    };
    let ok = unsafe { LoadUserProfileW(token, &mut info) };
    if ok == 0 {
        log::warn!(
            "LoadUserProfileW 失败: {}（服务需以本地系统账户运行），HKCU 将不可用",
            std::io::Error::last_os_error()
        );
        null_mut()
    } else {
        log::debug!("已加载用户 {} 的配置文件", username);
        info.hProfile
    }
}

/// 查询指定会话的登录用户名（不含域），无用户登录返回 None
fn query_session_username(session_id: u32) -> Option<String> {
    let mut buffer: PWSTR = null_mut();
    let mut bytes: u32 = 0;
    let ok = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            session_id,
            WTSUserName,
            &mut buffer,
            &mut bytes,
        )
    };
    if ok == 0 || buffer.is_null() || bytes < 2 {
        return None;
    }
    let wide = unsafe { std::slice::from_raw_parts(buffer, bytes as usize / 2) };
    let name = String::from_utf16_lossy(wide)
        .trim_end_matches('\0')
        .trim()
        .to_string();
    unsafe {
        WTSFreeMemory(buffer as *mut c_void);
    }
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// 枚举全部终端服务会话，找到指定用户已登录的会话 ID。
///
/// 选择顺序：`WTSActive` 优先，其次 `WTSDisconnected`（用户重新连接即可见到窗口）。
/// 不能只靠 `WTSGetActiveConsoleSessionId`：RDP 远程登录、快速用户切换等场景下，
/// 物理控制台会话可能停留在登录界面（对其 `WTSQueryUserToken` 返回 ERROR_NO_TOKEN 1008），
/// 而用户实际运行在另一个活动会话中。
fn find_user_session(username: &str) -> Option<u32> {
    let mut sessions: *mut WTS_SESSION_INFOW = null_mut();
    let mut count: u32 = 0;
    let ok = unsafe {
        WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut sessions, &mut count)
    };
    if ok == 0 || sessions.is_null() || count == 0 {
        log::warn!(
            "WTSEnumerateSessionsW 失败: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }

    let slice = unsafe { std::slice::from_raw_parts(sessions, count as usize) };
    let mut disconnected: Option<u32> = None;
    let mut matched = false;

    for info in slice {
        let is_target = query_session_username(info.SessionId)
            .map(|name| name.eq_ignore_ascii_case(username))
            .unwrap_or(false);
        if !is_target {
            continue;
        }
        matched = true;
        if info.State == WTSActive {
            unsafe {
                WTSFreeMemory(sessions as *mut c_void);
            }
            return Some(info.SessionId);
        }
        if info.State == WTSDisconnected && disconnected.is_none() {
            disconnected = Some(info.SessionId);
        }
    }

    unsafe {
        WTSFreeMemory(sessions as *mut c_void);
    }
    match disconnected {
        Some(id) => {
            log::debug!(
                "用户 {} 无活动会话，使用其断开的会话 {}（重新连接后可见窗口）",
                username,
                id
            );
            Some(id)
        }
        None => {
            if matched {
                log::warn!(
                    "用户 {} 存在登录会话但状态不可用（非活动/断开），进程将运行在服务会话",
                    username
                );
            } else {
                log::warn!(
                    "枚举的 {} 个会话中没有用户 {} 的登录会话（用户可能尚未登录）",
                    count,
                    username
                );
            }
            None
        }
    }
}

/// 进程启动令牌及其生命周期内的附加资源（用户配置文件、桌面名）。
/// Drop 时先卸载配置文件、再关闭令牌句柄。
pub(super) struct LaunchToken {
    /// 供 CreateProcessAsUserW 使用的主令牌
    pub(super) handle: HANDLE,
    /// LoadUserProfile 返回的配置文件句柄；NULL 表示无需卸载（会话真实令牌）
    profile: HANDLE,
    /// Some 时进程创建在交互式桌面 winsta0\default
    pub(super) desktop: Option<Vec<u16>>,
}

impl Drop for LaunchToken {
    fn drop(&mut self) {
        unsafe {
            if !self.profile.is_null() {
                UnloadUserProfile(self.handle, self.profile);
            }
            CloseHandle(self.handle);
        }
    }
}

/// 准备 `CreateProcessAsUserW` 用的启动令牌。`logon_token` 所有权转移进来。
///
/// `show_window=true` 时的选择顺序：
/// 1. 枚举会话定位 `run_as` 用户实际登录的会话（Active 优先、Disconnected 次之；
///    兼容 RDP 远程登录，物理控制台会话可能停留在登录界面）；
/// 2. 对该会话 `WTSQueryUserToken` 取**已登录用户的真实令牌**，SID 与
///    LogonUser 令牌一致才采用：配置文件已由系统加载、UAC 链接令牌完整、会话天然正确，
///    是 Chromium/Electron 沙箱兼容性最好的方式（psexec -i、任务计划程序同款）；
/// 3. 取不到真实令牌时回退 LogonUser 令牌：`SetTokenInformation` 改挂会话 +
///    `LoadUserProfile` 加载配置；
/// 4. 用户没有任何会话时，仅 `LoadUserProfile`，进程留在服务会话（窗口不可见）。
///
/// `show_window=false` 时不做跨会话处理，但仍加载用户配置文件（HKCU 对非 GUI 程序同样需要）。
pub(super) fn prepare_launch_token(
    logon_token: HANDLE,
    username: &str,
    show_window: bool,
) -> LaunchToken {
    if show_window {
        // 先按用户名枚举会话；枚举不到时退回物理控制台会话作为兜底
        let target_session = find_user_session(username).or_else(|| {
            let console = unsafe { WTSGetActiveConsoleSessionId() };
            if console == INVALID_SESSION_ID {
                None
            } else {
                Some(console)
            }
        });

        if let Some(session_id) = target_session {
            let mut session_token: HANDLE = null_mut();
            let queried = unsafe { WTSQueryUserToken(session_id, &mut session_token) } != 0
                && !session_token.is_null();

            if queried && tokens_same_user(logon_token, session_token) {
                log::debug!(
                    "已采用会话 {} 中登录用户的真实令牌（配置文件已加载）",
                    session_id
                );
                drop(crate::win32::handle::KernelHandle::new(logon_token));
                return LaunchToken {
                    handle: session_token,
                    profile: null_mut(),
                    desktop: Some(desktop_wide()),
                };
            }

            if queried {
                log::warn!(
                    "会话 {} 的登录用户与 run_as 用户 {} 的 SID 不一致，回退 LogonUser 令牌",
                    session_id,
                    username
                );
                drop(crate::win32::handle::KernelHandle::new(session_token));
            } else {
                log::warn!(
                    "WTSQueryUserToken({}) 失败: {}（该会话可能停留在登录界面），回退令牌改会话方式",
                    session_id,
                    std::io::Error::last_os_error()
                );
            }

            // 回退：把 LogonUser 令牌改挂到目标会话，并加载该用户配置文件
            if set_token_session(logon_token, session_id) {
                let profile = load_user_profile(logon_token, username);
                return LaunchToken {
                    handle: logon_token,
                    profile,
                    desktop: Some(desktop_wide()),
                };
            }
        } else {
            log::warn!(
                "用户 {} 没有已登录的会话，进程将运行在服务会话，窗口不可见",
                username
            );
        }
    }

    // 无桌面场景（或桌面附加失败）：仅加载配置文件，进程留在令牌原会话
    let profile = load_user_profile(logon_token, username);
    LaunchToken {
        handle: logon_token,
        profile,
        desktop: None,
    }
}

/// 按 show_window 配置 STARTUPINFO 的桌面与窗口显示方式
pub(super) fn apply_interactive_desktop(
    startup_info: &mut STARTUPINFOW,
    desktop_wide: Option<&Vec<u16>>,
) {
    if let Some(desktop) = desktop_wide {
        startup_info.lpDesktop = desktop.as_ptr() as *mut u16;
        startup_info.dwFlags |= STARTF_USESHOWWINDOW;
        startup_info.wShowWindow = SW_SHOWNORMAL as u16;
    }
}

/// 按 show_window 决定进程创建标志：显示窗口时不能带 CREATE_NO_WINDOW
pub(super) fn creation_flags(show_window: bool) -> u32 {
    if show_window {
        CREATE_UNICODE_ENVIRONMENT
    } else {
        CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT
    }
}

/// 子进程的 Unicode 环境块，按生成方式在 Drop 时用对应 API 释放。
///
/// 优先使用 `CreateEnvironmentBlock` 依据目标用户令牌生成：其中 USERPROFILE、APPDATA、
/// LOCALAPPDATA、TEMP、HOMEDRIVE/HOMEPATH 等指向该用户的配置文件目录。
/// 服务进程自身的环境块（`GetEnvironmentStringsW`）指向 systemprofile，Electron 等程序
/// 据此初始化用户目录时会立即崩溃（0x80000003），故不能直接沿用。
pub(super) struct EnvBlock(*mut c_void, bool);

impl EnvBlock {
    /// 为目标用户令牌创建环境块；失败时回退到当前（服务）进程环境块并告警
    pub(super) fn for_user(user_token: HANDLE) -> Self {
        let mut block: *mut c_void = null_mut();
        let ok = unsafe { CreateEnvironmentBlock(&mut block, user_token, 1) };
        if ok != 0 && !block.is_null() {
            log::debug!("已按目标用户令牌生成环境块");
            return Self(block, true);
        }

        log::warn!(
            "CreateEnvironmentBlock 失败: {}，回退到服务进程环境块（依赖用户配置目录的程序可能启动异常）",
            std::io::Error::last_os_error()
        );
        Self(unsafe { GetEnvironmentStringsW() } as *mut c_void, false)
    }

    pub(super) fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for EnvBlock {
    fn drop(&mut self) {
        if self.0.is_null() {
            return;
        }
        unsafe {
            if self.1 {
                DestroyEnvironmentBlock(self.0);
            } else {
                FreeEnvironmentStringsW(self.0 as *const u16);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 空令牌时：CreateEnvironmentBlock(NULL, TRUE) 按当前进程环境生成，
    /// 即使失败也会走 GetEnvironmentStringsW 回退；两种路径均应得到非空块且可安全释放。
    #[test]
    fn test_env_block_null_token_is_usable() {
        let env_block = EnvBlock::for_user(null_mut());
        assert!(!env_block.as_ptr().is_null());
        // drop 时按来源调用对应释放 API，不应出现未定义行为
        drop(env_block);
    }

    /// show_window=true 不得带 CREATE_NO_WINDOW；false 必须带
    #[test]
    fn test_creation_flags_follow_show_window() {
        assert_eq!(creation_flags(true) & CREATE_NO_WINDOW, 0);
        assert_ne!(creation_flags(false) & CREATE_NO_WINDOW, 0);
        // 两条路径都必须请求 Unicode 环境块，否则环境块按 ANSI 解析而乱码
        assert_ne!(creation_flags(true) & CREATE_UNICODE_ENVIRONMENT, 0);
        assert_ne!(creation_flags(false) & CREATE_UNICODE_ENVIRONMENT, 0);
    }

    /// 当前进程令牌应能查到用户 SID，且与自身按 SID 比对为同一用户
    #[test]
    fn test_tokens_same_user_self() {
        use windows_sys::Win32::Security::TOKEN_QUERY;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut token = null_mut();
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        assert_ne!(ok, 0, "OpenProcessToken 应成功");
        assert!(!token.is_null());
        let token = crate::win32::handle::KernelHandle::new(token);
        assert!(TokenUserInfo::query(token.raw()).is_some());
        assert!(tokens_same_user(token.raw(), token.raw()));
    }

    /// 交互运行测试时，当前登录用户必然能在会话枚举中找到
    #[test]
    fn test_find_user_session_finds_current_user() {
        let current = std::env::var("USERNAME").unwrap_or_default();
        if !current.is_empty() {
            assert!(
                find_user_session(&current).is_some(),
                "应能枚举到当前用户 {} 的会话",
                current
            );
        }
    }
}
