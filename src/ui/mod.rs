//! 双击入口：一个 600×388 的无边框图形面板，看服务状态并做注册/卸载/启停/重启。
//!
//! 面板是**纯管理者**，不承载调度器、不注册单实例互斥体、不读 tasks.toml（只探测
//! 是否存在）、也不创建 tokio 运行时（见 [`crate::app::run_from_cli`]）。关掉窗口
//! 就是关掉一个窗口 —— 服务是 SCM 里的独立进程，前台任务照常按 cron 执行。
//!
//! 窗口刻意不带系统标题栏（`WS_POPUP`）：没有最小化/最大化，右上角自绘一个关闭
//! 按钮，按住面板空白处（按钮以外的地方）就能拖动整个窗口。
//!
//! 模块分工：
//! - [`scm`]：`windows-sys` 只读查询（状态/PID/启动类型/binPath）与 UAC 提权；
//! - [`actions`]：操作定义、可用性判定、执行转发（复用 `service.rs`，不写第二套 SCM）；
//! - [`style`]：配色与几何布局，绘制和命中测试共用；
//! - [`paint`]：GDI 双缓冲自绘；
//! - [`window`]：窗口类、消息循环、鼠标键盘事件；
//! - [`model`]：窗口过程拿不到 `&mut self`，状态放全局。
//!
//! 子系统是 **windows**（见 `main.rs`），双击时系统根本不建控制台，也就没有需要
//! 隐藏的窗口。反过来，「从终端里启动」要靠 [`crate::win32::console`] 挂父控制台来
//! 识别：挂得上说明背后有人在看输出，此时只打印一行提示、不开窗口，避免把命令行
//! 卡住；挂不上（双击、计划任务、SCM）就弹面板。

mod actions;
mod model;
mod paint;
mod scm;
mod style;
mod window;

use crate::win32::console;
use anyhow::Result;

/// 面板入口。
pub fn run() -> Result<()> {
    // 双击（资源管理器）与计划任务启动时父进程没有控制台；能挂上父控制台说明是从
    // 终端里跑的，此时开窗口会把命令行占住，改为提示一行命令行用法。
    if console::attach_parent_console() {
        println!("双击 rust-task.exe 会打开图形面板。");
        println!("命令行用法请见 rust-task --help。");
        return Ok(());
    }

    window::run_with_dialog()
}
