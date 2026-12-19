//! 用户凭据登录：项目内 `LogonUserW` 的统一调用入口。
//!
//! 提供两档接口：
//! - [`logon_user`]：返回用户令牌，**调用方负责 `CloseHandle`**（`run_as` 需要令牌
//!   去创建进程，因此不能在这里关）；
//! - [`verify_credentials`]：只验证凭据，内部立即关闭令牌（配置校验使用）。
//!
//! `run_as` 与配置校验都复用 `logon_user`，业务模块不再直接接触 `LOGON32_*`
//! 常量，也不再各写一份宽字符串转换与错误处理。

use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Security::{
    LogonUserW, LOGON32_LOGON_INTERACTIVE, LOGON32_PROVIDER_DEFAULT,
};

use crate::wchar::to_wide;

/// 以交互式登录方式验证凭据并取得用户令牌。
///
/// 成功返回令牌句柄，**调用方负责 `CloseHandle`**（run_as 需要持有它创建进程）；
/// 失败返回登录当时的系统错误——在 `LogonUserW` 返回后立即读取，避免后续
/// 其他 Win32 调用覆盖 `GetLastError`。
pub(crate) fn logon_user(
    username: &str,
    domain: &str,
    password: &str,
) -> Result<HANDLE, std::io::Error> {
    let username_wide = to_wide(username);
    let domain_wide = to_wide(domain);
    let password_wide = to_wide(password);

    let mut token: HANDLE = null_mut();
    let ok = unsafe {
        LogonUserW(
            username_wide.as_ptr(),
            domain_wide.as_ptr(),
            password_wide.as_ptr(),
            LOGON32_LOGON_INTERACTIVE,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    };

    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(token)
}

/// 只验证凭据是否有效：成功时立即关闭令牌，不向调用方暴露句柄。
///
/// **每次调用都会产生一次真实登录记录。** 显式 `validate` 命令必须在首个失败用户处
/// 立即返回，避免对多个错误用户连续发起失败登录触发 AD 账户锁定策略。
pub(crate) fn verify_credentials(username: &str, domain: &str, password: &str) -> bool {
    match logon_user(username, domain, password) {
        Ok(token) => {
            unsafe {
                CloseHandle(token);
            }
            true
        }
        Err(_) => false,
    }
}
