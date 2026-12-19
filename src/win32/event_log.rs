//! Windows 事件日志通道（`RegisterEventSourceW` / `ReportEventW`）。
//!
//! 存在的理由：服务形态没有控制台，日志文件也可能**根本打不开**（目录权限、
//! 磁盘满、杀软拦截）。此时 `eprintln!` 写进 Session 0 的空控制台，等于什么都没留下，
//! 用户只能看到「服务启动失败，错误 1053」，无从知道是配置写错了还是路径不存在。
//! 事件日志是管理员真正会去看的地方，因此给它单独一条通道。
//!
//! 三个刻意的设计取舍：
//!
//! - **源名固定 `rust-task`**：`ReportEventW` 的源名决定事件查看器里的「来源」列。
//!   未在注册表登记源时事件仍会落进 Application 日志（内容完整，只是描述字段
//!   显示「找不到该事件 ID 的描述」），因此安装服务时**不**强依赖注册表写入；
//! - **进程级单例**：`RegisterEventSourceW` 每次调用都会建立到事件日志服务的会话，
//!   在日志热路径上反复登记既慢又漏句柄，故 `OnceLock` 登记一次；
//! - **句柄用 `usize` 存放**：`HANDLE` 是裸指针，不满足 `Send + Sync`，而它要挂在
//!   `Arc<TaskLogger>` 里被多线程共享。事件日志句柄本身可跨线程调用
//!   （`ReportEvent` 内部对同一句柄是安全的），转换只发生在本模块的边界上。

use log::Level;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::EventLog::{
    DeregisterEventSource, RegisterEventSourceW, ReportEventW, EVENTLOG_ERROR_TYPE,
    EVENTLOG_INFORMATION_TYPE, EVENTLOG_WARNING_TYPE,
};

/// 服务/程序在事件查看器中的「来源」名称；与服务名保持一致，便于按来源筛选。
pub(crate) const EVENT_SOURCE: &str = "rust-task";

/// 单个事件消息的最大字符数。
///
/// `ReportEventW` 对 `lpStrings` 的单条上限是 32766 个字符（事件日志服务的协议限制），
/// 超长会被截断甚至整条丢弃；这里主动截到 30000，留出前缀与余量，
/// 并避免把一条超长日志（例如拼接了整段子进程输出）变成半条乱码。
const MAX_MESSAGE_CHARS: usize = 30_000;

/// 事件日志句柄的所有权包装：登记失败时不存在（`None`），`Drop` 时注销。
struct EventSource {
    /// `RegisterEventSourceW` 返回的句柄。存 `usize` 而非 `HANDLE`（裸指针不 Send）
    handle: usize,
}

// SAFETY: 事件日志句柄是一份内核对象引用，`ReportEventW` 允许在多线程上用同一句柄
// 上报事件（内部按调用串行化）。本结构只持有该句柄，不做其它共享可变状态。
unsafe impl Send for EventSource {}
unsafe impl Sync for EventSource {}

impl EventSource {
    /// 登记事件源。返回 `None` 表示登记失败（事件日志服务未运行 / 被策略禁用），
    /// 调用方据此退化为「静默跳过」，绝不能因为事件日志不可用而影响主流程。
    fn register(source: &str) -> Option<Self> {
        let source_w = crate::wchar::to_wide(source);
        let handle = unsafe { RegisterEventSourceW(std::ptr::null(), source_w.as_ptr()) };
        if handle.is_null() {
            log::debug!(
                "登记事件日志源 '{}' 失败: {}，事件日志通道停用",
                source,
                std::io::Error::last_os_error()
            );
            return None;
        }
        Some(Self {
            handle: handle as usize,
        })
    }

    /// 上报一条事件。返回是否写入成功（失败只记 debug，不重试——
    /// 事件日志不可用时重试只会拖慢日志热路径）。
    fn report(&self, level: Level, message: &str) -> bool {
        let event_type = match level {
            Level::Error => EVENTLOG_ERROR_TYPE,
            Level::Warn => EVENTLOG_WARNING_TYPE,
            // Debug/Trace 不进事件日志：通道的用途是「让人看到故障」，
            // 逐项细节留在文件日志里。调用方本就会按阈值过滤，这里是第二道闸。
            _ => EVENTLOG_INFORMATION_TYPE,
        };

        let body = truncate_chars(message, MAX_MESSAGE_CHARS);
        let body_w = crate::wchar::to_wide(&body);
        // `lpStrings` 是「以 NUL 结尾的字符串数组」，这里只有一条
        let strings: [*const u16; 1] = [body_w.as_ptr()];

        let ok = unsafe {
            ReportEventW(
                self.handle as HANDLE,
                event_type,
                0,                    // 类别：不使用
                0,                    // 事件 ID：不使用消息表，ID 只作占位
                std::ptr::null_mut(), // 不使用 SID
                1,                    // 1 条插入字符串
                0,                    // 无附加二进制数据
                strings.as_ptr(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            log::debug!("写入事件日志失败: {}", std::io::Error::last_os_error());
            return false;
        }
        true
    }
}

impl Drop for EventSource {
    fn drop(&mut self) {
        unsafe { DeregisterEventSource(self.handle as HANDLE) };
    }
}

/// 进程级事件源：首次上报时登记，进程内复用。
///
/// 用 `OnceLock<Option<EventSource>>` 而不是 `OnceLock<EventSource>`：
/// 登记失败也要缓存「失败」这一结论，否则每次上报都会重试登记并在
/// 日志服务不可用时按行刷 debug。
static SOURCE: OnceLock<Option<EventSource>> = OnceLock::new();

/// 取（必要时登记）进程级事件源。
fn source() -> Option<&'static EventSource> {
    SOURCE
        .get_or_init(|| EventSource::register(EVENT_SOURCE))
        .as_ref()
}

/// 向 Windows 事件日志上报一条事件（进程内共享同一事件源）。
///
/// 事件源登记失败时静默返回 `false`——事件日志是**尽力而为**的旁路通道，
/// 它的可用性不允许反过来影响任务执行或日志落盘。
pub(crate) fn report(level: Level, message: &str) -> bool {
    // Debug/Trace 永不进入事件日志：一个每分钟跑一次的任务在 debug 级别下
    // 每天能产生上千条事件，会把系统日志冲垮
    if level > Level::Info {
        return false;
    }
    match source() {
        Some(src) => src.report(level, message),
        None => false,
    }
}

/// 按字符（而非字节）截断，多字节文本不会被切成半个字符。
fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{}…[已截断]", head)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_truncate_chars_keeps_short_message_intact() {
        let text = "短消息 abc";
        assert_eq!(truncate_chars(text, 100), text);
    }

    #[test]
    fn test_truncate_chars_is_char_boundary_safe() {
        // 多字节字符不能被字节截断切碎（否则宽字符转换会得到半个代理对）
        let text = "中".repeat(10);
        let truncated = truncate_chars(&text, 4);
        assert!(truncated.starts_with("中中中中"));
        assert!(truncated.ends_with("[已截断]"));
        assert_eq!(truncated.chars().filter(|c| *c == '中').count(), 4);
    }

    #[test]
    fn test_debug_and_trace_are_never_sent_to_event_log() {
        // 阈值之外的级别必须在进入 FFI 之前就被拦掉：
        // 否则 debug 级别下每个任务的逐项细节都会写进系统日志
        assert!(!report(Level::Debug, "不应写入事件日志"));
        assert!(!report(Level::Trace, "不应写入事件日志"));
    }

    /// 真实写入事件日志（默认跳过：会污染本机 Application 日志）。
    ///
    /// 手动执行：`cargo test --lib event_log_writes_real_event -- --ignored --nocapture`
    /// 之后在事件查看器（或 `Get-WinEvent -LogName Application`）中按来源 `rust-task`
    /// 应能看到一条「rust-task 事件日志探针」的信息事件。
    #[test]
    #[ignore = "会向本机 Application 事件日志写入一条测试事件，默认跳过"]
    fn event_log_writes_real_event() {
        let ok = report(Level::Info, "rust-task 事件日志探针：这是一条测试事件");
        assert!(ok, "写入事件日志失败（事件日志服务是否被禁用？）");
    }
}
