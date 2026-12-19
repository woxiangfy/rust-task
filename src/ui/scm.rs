//! 面板侧的 SCM 辅助，按职责分两个子模块：
//!
//! - [`query`]：只读查询转发（实际查询在 [`crate::win32::scm`]）；
//! - [`uac`]：权限判定与 UAC 自提升（`ShellExecuteExW`）。
//!
//! 服务快照类型在这里重新导出，让 `model` / `actions` / `paint` 继续以
//! `super::scm::...` 引用，不必为搬家改无关文件。写操作（install / uninstall /
//! start / stop / restart）仍然全部转发到 `service.rs`，面板不实现第二套 SCM 语义。

pub(crate) use crate::win32::scm::{ScmError, ServiceSnapshot, ServiceState};
// 面板的非测试代码只读 `snapshot.start_type` 的字段/方法，不显式命名类型；
// 各类测试里的快照构造需要它，因此仅测试构建导出。
#[cfg(test)]
pub(crate) use crate::win32::scm::StartType;

mod query;
mod uac;

pub(crate) use query::query;
pub(crate) use uac::{is_elevated, relaunch_as_admin};
