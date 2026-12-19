//! Win32 横切能力：与任务编排无关的薄封装。
//!
//! 目的是把反复出现的 FFI 样板从业务模块中剥离，使业务代码只表达意图：
//! - [`flags`]：进程创建标志常量（避免同一魔法数字在多处手抄）；
//! - [`toolhelp`]：进程/线程快照遍历（句柄释放收敛到一处）；
//! - [`cmdline`]：Windows 命令行引号规则（服务注册与 run_as 启动共用）；
//! - [`logon`]：`LogonUserW` 登录（配置校验与 run_as 共用）；
//! - [`dpapi`]：DPAPI 口令加解密（`password_encrypted` 字段的唯一实现）；
//! - [`handle`]：SCM / 服务句柄与内核句柄 RAII（service、scm 与 task_executor 共用）；
//! - [`scm`]：SCM 只读查询（CLI `server status` 与面板共用同一份服务快照）；
//! - [`event_log`]：Windows 事件日志通道（服务无控制台时的兜底可见性）；
//! - [`service_config`]：服务配置写入（启动类型/描述/失败恢复，仅 `server install` 使用）；
//! - [`console`]：GUI 子系统进程挂回父终端（命令行输出可见性）。

pub(crate) mod cmdline;
pub(crate) mod console;
pub(crate) mod dpapi;
pub(crate) mod event_log;
pub(crate) mod flags;
pub(crate) mod handle;
pub(crate) mod logon;
pub(crate) mod scm;
pub(crate) mod service_config;
pub(crate) mod toolhelp;
