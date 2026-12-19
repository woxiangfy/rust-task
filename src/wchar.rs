//! 宽字符（UTF-16）转换工具：`&str` → 以 NUL 结尾的 `Vec<u16>`。
//!
//! Windows FFI（`LogonUserW`、`CreateProcessAsUserW`、`CreateServiceW` 等）的字符串参数
//! 均需要 LPWSTR，本项目多处重复实现同一转换，此处统一收敛。

use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;

/// 将 `&str` 编码为以 NUL 结尾的 UTF-16 宽字符序列（供 Windows `*W` API 使用）。
pub(crate) fn to_wide(s: &str) -> Vec<u16> {
    OsString::from(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}
