//! Toolhelp32 快照遍历：进程/线程枚举的唯一入口。
//!
//! 项目中曾有三处各自重复「CreateToolhelp32Snapshot → Process32FirstW →
//! loop Process32NextW → CloseHandle」的样板代码（按名查 PID、查子进程、
//! 识别主进程窗口），任一处漏写 CloseHandle 都是句柄泄漏。收敛到这里后，
//! 调用方只需写筛选逻辑。

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, Thread32First, Thread32Next,
    PROCESSENTRY32W, TH32CS_SNAPPROCESS, TH32CS_SNAPTHREAD, THREADENTRY32,
};

/// 进程快照里的可执行文件名（UTF-16 → `String`，截断到首个 NUL）。
///
/// 快照给出的是定长 `[u16; 260]` 缓冲区，不含路径；内核保证有 NUL 结尾，
/// 但这里仍按「找不到 NUL 就取全长」处理，避免依赖未文档化的保证。
pub(crate) fn exe_name(entry: &PROCESSENTRY32W) -> String {
    let len = entry
        .szExeFile
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(entry.szExeFile.len());
    String::from_utf16_lossy(&entry.szExeFile[..len])
}

/// 遍历系统进程快照：对每个进程调用一次 `f`，`f` 返回 `false` 时提前结束。
///
/// 返回快照是否成功创建：`false` 表示拿不到进程列表（权限不足或资源耗尽），
/// 需要区分"没有进程"与"查不到"的调用方据此兜底。快照句柄在本函数内统一关闭。
pub(crate) fn for_each_process(mut f: impl FnMut(&PROCESSENTRY32W) -> bool) -> bool {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() {
            return false;
        }

        let mut pe32 = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        if Process32FirstW(snapshot, &mut pe32) != 0 {
            loop {
                if !f(&pe32) {
                    break;
                }
                if Process32NextW(snapshot, &mut pe32) == 0 {
                    break;
                }
            }
        }

        CloseHandle(snapshot);
        true
    }
}

/// 收集指定进程的所有线程 ID；快照创建失败时返回空列表。
pub(crate) fn thread_ids_of(pid: u32) -> Vec<u32> {
    let mut thread_ids = Vec::new();

    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot.is_null() {
            return thread_ids;
        }

        let mut te32 = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };

        if Thread32First(snapshot, &mut te32) != 0 {
            loop {
                if te32.th32OwnerProcessID == pid {
                    thread_ids.push(te32.th32ThreadID);
                }
                if Thread32Next(snapshot, &mut te32) == 0 {
                    break;
                }
            }
        }

        CloseHandle(snapshot);
    }

    thread_ids
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个只填了映像名的快照条目（其余字段为零，与内核写入后可读的部分一致）
    fn entry(name: &str) -> PROCESSENTRY32W {
        let mut entry = PROCESSENTRY32W::default();
        for (slot, unit) in entry.szExeFile.iter_mut().zip(name.encode_utf16()) {
            *slot = unit;
        }
        entry
    }

    #[test]
    fn test_exe_name_stops_at_nul() {
        // 定长 260 的缓冲区只有前段有效：NUL 之后必须丢弃，不能带进 \0 与垃圾字节
        let name = exe_name(&entry("services.exe"));
        assert_eq!(name, "services.exe");
        assert!(!name.contains('\0'), "不得包含 NUL：{name:?}");
    }

    #[test]
    fn test_exe_name_full_buffer_without_nul_is_safe() {
        // 找不到 NUL（满 260 个字符）时按全长解析，不越界、不 panic
        let full = "a".repeat(260);
        assert_eq!(exe_name(&entry(&full)).len(), 260);
    }

    #[test]
    fn test_exe_name_empty_entry_is_empty_string() {
        assert_eq!(exe_name(&PROCESSENTRY32W::default()), "");
    }
}
