//! 面板侧的只读 SCM 查询转发。
//!
//! 查询本身在 [`crate::win32::scm`]：本模块只负责把面板唯一认识的服务名
//! （`service::SERVICE_NAME`）传进去，避免 UI 各处再各自拼服务名。

use crate::win32::scm::{ScmError, ServiceSnapshot};

/// 读取本程序注册的服务快照（服务名只在 `service.rs` 维护一份）。
///
/// 保留 `ScmError` 具体类型而不是包成 `anyhow::Error`：面板要按「权限不足」
/// 与其他原因给出不同提示，分类只由 [`crate::win32::scm`] 负责。
pub(crate) fn query() -> std::result::Result<ServiceSnapshot, ScmError> {
    crate::win32::scm::query(crate::service::SERVICE_NAME)
}
