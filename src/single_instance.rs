//! 单实例互斥：同一台机器上只允许运行一个 rust-task 调度器（CLI `start` 或系统服务）。
//!
//! 基于具名内核互斥体（CreateMutexW）实现：
//! - 优先使用 `Global\` 命名空间，可跨会话互斥（服务位于会话 0，CLI 位于用户会话）；
//! - 普通用户若缺少 SeCreateGlobalPrivilege 导致创建失败，回退 `Local\`（同一会话内仍互斥）；
//! - 互斥体所有权绑定到守卫，守卫 drop（进程正常或异常退出）后由内核自动释放，无需手动 ReleaseMutex。

use crate::wchar::to_wide;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;

/// 正式实例使用的互斥体名称（Global/Local 前缀在获取时拼接）。
const MUTEX_BASENAME: &str = "rust-task-scheduler-singleton-v1";

/// 单实例守卫：持有时其他进程无法获取同名互斥体。
pub struct SingleInstance {
    /// 互斥体内核句柄（Drop 时关闭）。
    handle: HANDLE,
    /// 实际获取成功的命名空间，仅用于日志诊断。
    namespace: &'static str,
}

// 裸 HANDLE 本身非 Send/Sync；本类型对句柄的唯一操作是 Drop 时 CloseHandle，
// 且句柄值不会在其他线程被共享使用，允许在启动线程间移动。
unsafe impl Send for SingleInstance {}

// 便于测试中 expect() 输出；只暴露命名空间，不打印裸指针。
impl std::fmt::Debug for SingleInstance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleInstance")
            .field("namespace", &self.namespace)
            .finish_non_exhaustive()
    }
}

impl SingleInstance {
    /// 获取调度器单实例互斥体。
    ///
    /// 成功返回守卫（需在进程生命周期内持有）；已有实例占用时返回带明确提示的错误。
    pub fn acquire() -> anyhow::Result<Self> {
        Self::acquire_named(MUTEX_BASENAME)
    }

    /// 使用指定基名获取互斥体（生产路径固定使用 [`MUTEX_BASENAME`]；测试用唯一名避免相互干扰）。
    fn acquire_named(base_name: &str) -> anyhow::Result<Self> {
        // (命名空间, 标记)：Global 跨会话；权限不足时回退 Local。
        const NAMESPACES: [&str; 2] = ["Global", "Local"];

        for namespace in NAMESPACES {
            let full_name = format!("{}\\{}", namespace, base_name);
            let wide = to_wide(&full_name);
            // bInitialOwner = FALSE：仅借 ERROR_ALREADY_EXISTS 判定占用，不依赖所有权状态。
            let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
            if handle.is_null() {
                // 典型为 Global 命名空间权限不足，继续尝试 Local。
                log::debug!(
                    "创建互斥体 {} 失败（GetLastError={}），尝试下一命名空间",
                    full_name,
                    unsafe { GetLastError() }
                );
                continue;
            }
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                unsafe { CloseHandle(handle) };
                anyhow::bail!(
                    "另一个 rust-task 调度器实例已在运行（互斥体 {} 被占用）；如为系统服务请先执行 \
                     rust-task server stop，或结束已有的 start 进程",
                    full_name
                );
            }
            log::debug!("已获取单实例互斥体 {}", full_name);
            return Ok(Self { handle, namespace });
        }
        anyhow::bail!("无法创建单实例互斥体：Global 与 Local 命名空间的 CreateMutexW 均失败")
    }

    /// 返回实际获取成功的命名空间（诊断用）。
    #[cfg(test)]
    fn namespace(&self) -> &'static str {
        self.namespace
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        // 关闭最后一个句柄即释放互斥体；进程崩溃时内核同样会回收。
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// 生成进程内唯一的互斥体基名，避免与并行测试/真实实例冲突。
    fn unique_name() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("rust-task-singleton-test-{}-{}", std::process::id(), nanos)
    }

    #[test]
    fn test_acquire_returns_guard_with_valid_namespace() {
        let guard = SingleInstance::acquire_named(&unique_name()).expect("首次获取互斥体应成功");
        assert!(
            guard.namespace() == "Global" || guard.namespace() == "Local",
            "命名空间应为 Global 或 Local，实际为 {}",
            guard.namespace()
        );
    }

    #[test]
    fn test_second_acquire_fails_while_guard_held() {
        let name = unique_name();
        let _guard = SingleInstance::acquire_named(&name).expect("首次获取应成功");
        let err = SingleInstance::acquire_named(&name).expect_err("守卫持有时再次获取应失败");
        assert!(
            err.to_string().contains("已在运行"),
            "错误信息应提示已有实例，实际为: {err}"
        );
    }

    #[test]
    fn test_acquire_succeeds_again_after_guard_dropped() {
        let name = unique_name();
        let guard = SingleInstance::acquire_named(&name).expect("首次获取应成功");
        drop(guard);
        // 释放后同名互斥体应可立即重新获取。
        SingleInstance::acquire_named(&name).expect("释放后再次获取应成功");
    }
}
