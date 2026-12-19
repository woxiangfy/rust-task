//! 二进制入口。
//!
//! 真正的编排在库的 `app` 模块（`src/app.rs`）：`main.rs` 保持一行调用，
//! 既让 `tests/` 的集成测试能复用同一套「配置 → 日志 → 调度器 → 停机」装配代码，
//! 也避免入口文件随时间重新长成第二个 `main`。
//!
//! 这里刻意**不是** `#[tokio::main]`：双击打开的图形面板是一段 Win32 消息循环，
//! 与异步运行时无关。把运行时下沉到真正需要它的 `start` / 服务路径，面板才能
//! 以「一个窗口 + 一个线程」的规模启动。
//!
//! 子系统声明为 `windows`：双击时系统**不**创建控制台，因此不会残留黑框。
//! 在 Windows 11 上（默认终端是 Windows Terminal）「console 子系统 + 隐藏窗口」
//! 已经失效——控制台窗口由 terminal 进程持有，本进程的 `ShowWindow(SW_HIDE)`
//! 与 `FreeConsole()` 都关不掉它。代价是进程启动时没有 stdout/stderr，
//! 命令行用法需要先挂回父终端，见 `win32::console::attach_parent_console`
//! （由 `app::run_from_cli` 在解析参数前调用）。

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> anyhow::Result<()> {
    rust_task::app::run_from_cli()
}
