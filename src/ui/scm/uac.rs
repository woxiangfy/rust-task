//! UAC 提权：当前进程权限判定与「以管理员身份重启自身」。
//!
//! 面板保持 `asInvoker`，双击时不弹 UAC，只有用户真的点「注册服务」时才通过
//! `ShellExecuteExW("runas")` 重新拉起自身。

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED, HANDLE};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

fn last_error(code: u32) -> anyhow::Error {
    anyhow::anyhow!(
        "{} (错误码 {})",
        std::io::Error::from_raw_os_error(code as i32),
        code
    )
}

/// 当前进程是否已提权（管理员）。UAC 关闭时普通管理员账户也会返回 true。
pub(crate) fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut TOKEN_ELEVATION as *mut std::ffi::c_void,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// 以管理员身份重新启动自身（UAC 提权），调用方随后应退出当前实例。
///
/// 用 `ShellExecuteExW("runas")` 而不是 `CreateProcess` + manifest：面板保持
/// `asInvoker`，双击时不弹 UAC，只有用户真的点「注册服务」时才弹。
pub(crate) fn relaunch_as_admin() -> Result<()> {
    let exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let file = crate::wchar::to_wide(&exe.to_string_lossy());
    let verb = crate::wchar::to_wide("runas");

    // SHELLEXECUTEINFOW 没有 Default（含裸指针字段），先清零再按字段赋值
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.nShow = SW_SHOWNORMAL;

    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        if code == ERROR_CANCELLED {
            anyhow::bail!("已取消管理员授权");
        }
        return Err(anyhow::anyhow!("请求管理员权限失败：{}", last_error(code)));
    }

    if !info.hProcess.is_null() {
        unsafe { CloseHandle(info.hProcess) };
    }
    Ok(())
}
