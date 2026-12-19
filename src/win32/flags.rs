//! 进程创建标志（`CREATE_*` 常量）。
//!
//! 集中定义的理由：这些值原先以裸魔法数字散落在默认用户路径、`run_as` 路径
//! 以及各自的测试中，一旦手抄错位（`0x08000000` 与 `0x00000400` 极容易看混），
//! 表现是"窗口莫名弹出"或"环境块乱码"这类难以定位的问题。
//!
//! 数值现在直接取自 `windows-sys`（不再有第二份需人工对齐的字面量），本模块只做
//! 「统一导入点 + 类型收敛为 u32」，调用方仍写 `flags::CREATE_*`，不必关心模块路径。

/// 子进程不创建控制台窗口（`CREATE_NO_WINDOW`）。
///
/// 注意：它只影响控制台窗口。服务运行在 Session 0 时，去掉该标志也无法把
/// GUI 显示到用户桌面，跨会话显示需要 `run_as` 配合交互式桌面。
pub(crate) const CREATE_NO_WINDOW: u32 = windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

/// `lpEnvironment` 指向 Unicode 环境块（`CREATE_UNICODE_ENVIRONMENT`）。
///
/// `CreateProcessAsUserW` 传入的环境块由我们自行构造为 UTF-16，
/// 必须带此标志，否则系统会把它当成 ANSI 解析而出现乱码。
pub(crate) const CREATE_UNICODE_ENVIRONMENT: u32 =
    windows_sys::Win32::System::Threading::CREATE_UNICODE_ENVIRONMENT;
