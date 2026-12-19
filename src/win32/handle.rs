//! Win32 句柄的 RAII 包装。
//!
//! 两类句柄的关闭函数不同，必须分开：
//! - [`ScHandle`]：SCM / 服务句柄，用 `CloseServiceHandle` 关闭；
//! - [`KernelHandle`]：进程 / 线程 / 管道 / 令牌等内核对象，用 `CloseHandle` 关闭。
//!
//! `service.rs` 与 [`super::scm`] 打开的是同一组 SCM 句柄（都经 `windows-sys`），
//! 因此 `SC_HANDLE` 与内核 `HANDLE` 在 `windows-sys` 里都是 `*mut c_void`。
//! 这里保留唯一一份包装与 `Drop`，所有调用路径共用，避免释放逻辑各自漂移。

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Services::{CloseServiceHandle, SC_HANDLE};

/// 离开作用域自动 `CloseServiceHandle`；空句柄不重复关闭。
pub(crate) struct ScHandle(pub(crate) SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseServiceHandle(self.0);
            }
        }
    }
}

/// 内核对象句柄（进程 / 线程 / 管道 / 令牌）的 RAII 包装。
///
/// 空句柄与 `INVALID_HANDLE_VALUE` 不参与关闭（对它们调 `CloseHandle` 必然失败）。
/// 句柄是进程级资源，可安全地随所有权跨线程移动。
pub(crate) struct KernelHandle(HANDLE);

impl KernelHandle {
    pub(crate) fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }

    pub(crate) fn is_null(&self) -> bool {
        self.0.is_null()
    }

    /// 立即关闭并返回是否成功；调用后 `Drop` 不会再重复关闭。
    ///
    /// 用于需要按原有时机显式收尾、且需要知道关闭结果的路径（如四管道端点清理）。
    pub(crate) fn close(mut self) -> bool {
        let handle = std::mem::replace(&mut self.0, std::ptr::null_mut());
        unsafe { CloseHandle(handle) != 0 }
    }
}

impl Drop for KernelHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

// 安全前提：句柄是进程级内核对象引用，任何线程都可使用；类型不实现 Clone，
// 所有权唯一，因此不会出现跨线程重复关闭。
unsafe impl Send for KernelHandle {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null_mut;
    use windows_sys::Win32::Storage::FileSystem::WriteFile;
    use windows_sys::Win32::System::Pipes::CreatePipe;

    /// 创建匿名管道，返回 (读端, 写端)
    fn pipe() -> (KernelHandle, KernelHandle) {
        let mut read = null_mut();
        let mut write = null_mut();
        let ok = unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) };
        assert_ne!(ok, 0, "CreatePipe 失败");
        (KernelHandle::new(read), KernelHandle::new(write))
    }

    #[test]
    fn test_drop_closes_kernel_handle() {
        let (read, write) = pipe();
        let raw = write.raw();
        drop(write);
        // 句柄已随 Drop 关闭：再用旧值写必须失败（ERROR_INVALID_HANDLE）
        let mut written = 0u32;
        let ok = unsafe { WriteFile(raw, b"x".as_ptr() as *const _, 1, &mut written, null_mut()) };
        assert_eq!(ok, 0, "Drop 后句柄应已关闭，写入必须失败");
        drop(read);
    }

    #[test]
    fn test_close_returns_result_without_double_close() {
        let (_read, write) = pipe();
        assert!(write.close(), "管道写端应能成功关闭");
        // close() 已消费所有权，离开作用域不会再次 CloseHandle
    }

    #[test]
    fn test_null_and_invalid_handles_are_not_closed() {
        // 空句柄与 INVALID_HANDLE_VALUE 在 Drop 时被跳过：不 panic、不影响其他句柄
        drop(KernelHandle::new(null_mut()));
        drop(KernelHandle::new(INVALID_HANDLE_VALUE));
        assert!(KernelHandle::new(null_mut()).is_null());
    }
}
