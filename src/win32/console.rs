//! 控制台挂接：让 `windows` 子系统的进程在终端里也能正常输出。
//!
//! 二进制声明了 `windows_subsystem = "windows"`（见 `main.rs`）：双击不再分配
//! 控制台窗口。代价是进程启动时**没有** stdout/stderr —— `--help`、`list`、
//! `server status`、`start` 这些终端用法会静默无输出。因此命令行路径在解析参数
//! 之前调用 [`attach_parent_console`]：挂到父进程的控制台上，并按需重绑标准句柄。
//!
//! 为什么不再用「console 子系统 + 隐藏窗口」（旧方案）：Windows 11 的默认终端是
//! Windows Terminal，控制台窗口归 terminal 进程所有、不再由本进程创建，
//! `GetConsoleWindow()` 拿到的是 ConPTY 的隐藏窗口，`ShowWindow(SW_HIDE)` 与
//! `FreeConsole()` 都关不掉用户眼前那个窗口，双击就会残留一个黑框。

use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_ACCESS_DENIED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{
    AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_HANDLE,
    STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};

/// 挂到父进程的控制台，返回「当前进程是否拥有可写的控制台」。
///
/// 返回 false 说明父进程没有控制台（资源管理器双击、计划任务、SCM 启动服务），
/// 调用方据此判断自己是不是从终端里启动的。
pub(crate) fn attach_parent_console() -> bool {
    // SAFETY: AttachConsole 只有整型参数，不涉及指针。
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
        // ERROR_ACCESS_DENIED：本进程已经挂在某个控制台上（重复调用、或调试版继承
        // 了终端），同样算「有控制台」；ERROR_INVALID_HANDLE 等其余错误才是真的没有。
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }

    // 挂接成功后标准句柄不会自动指向新控制台，需显式重绑。
    rebind(STD_OUTPUT_HANDLE, "CONOUT$");
    rebind(STD_ERROR_HANDLE, "CONOUT$");
    rebind(STD_INPUT_HANDLE, "CONIN$");
    true
}

/// 把 `name` 对应的控制台设备接到 `slot` 上。
///
/// 已有可用句柄时**不覆盖**：`rust-task list > out.txt` 这类重定向在进程启动时就
/// 把 stdout 换成了文件句柄，覆盖会静默丢掉重定向输出。
fn rebind(slot: STD_HANDLE, name: &str) {
    // SAFETY: 纯查询调用，无指针参数。
    if usable(unsafe { GetStdHandle(slot) }) {
        return;
    }

    let wide = crate::wchar::to_wide(name);
    // SAFETY: wide 以 NUL 结尾且在本函数内始终存活；其余参数为字面常量或空指针。
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if usable(handle) {
        // SAFETY: handle 是刚打开的有效控制台设备句柄，句柄本身随进程退出关闭。
        unsafe { SetStdHandle(slot, handle) };
    }
}

/// 句柄是否可用于读写：NULL 与 `INVALID_HANDLE_VALUE` 都不算。
fn usable(handle: HANDLE) -> bool {
    !handle.is_null() && handle != INVALID_HANDLE_VALUE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_usable_rejects_null_and_invalid_handle() {
        assert!(!usable(std::ptr::null_mut()));
        assert!(!usable(INVALID_HANDLE_VALUE));
        assert!(usable(1 as HANDLE));
    }

    #[test]
    fn test_attach_is_idempotent() {
        // 测试进程可能自带控制台（终端里跑 cargo test）也可能没有（输出被重定向到
        // 管道），两种情况都不能断言具体返回值；但第二次调用必须与第一次一致：
        // 首次挂接成功后的重复调用走「已挂接」分支，不能把状态翻回 false。
        let first = attach_parent_console();
        assert_eq!(first, attach_parent_console());
    }
}
