//! 进程底层工具：默认用户进程启动、PID 查询、进程树收集与强制终止。
//!
//! 本模块只提供"与单个进程/进程集合打交道"的原子能力，不关心任务编排；
//! 所有按名称的终止都接受 `existing_pids`（启动前已存在的 PID）以避免误杀。

use super::output::decode_windows_output;
use crate::win32::flags::CREATE_NO_WINDOW;
use crate::win32::handle::KernelHandle;
use crate::win32::toolhelp::{exe_name, for_each_process};
use std::path::Path;

use {
    std::ptr::null_mut,
    windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
            },
            Threading::{
                OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
            },
        },
    },
};

/// Windows Job Object / 进程内核句柄包装，Drop 时自动 CloseHandle。
/// 等待型子进程（默认用户路径与 run_as 路径）启动后挂载到 Job，
/// 任务超时/服务停止时可一次性终止 Job 内整个进程树（含异名子孙进程）。
#[derive(Clone)]
pub(super) struct JobHandle(HANDLE);

unsafe impl Send for JobHandle {}
unsafe impl Sync for JobHandle {}

impl JobHandle {
    /// 包装一个已创建的内核句柄
    pub(super) fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    /// 空句柄（Job 创建失败、或无需成组终止时使用）
    pub(super) fn null() -> Self {
        Self(null_mut())
    }

    /// 是否为空句柄
    pub(super) fn is_null(&self) -> bool {
        self.0.is_null()
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// 创建带 `KILL_ON_JOB_CLOSE` 限制的 Job Object：
/// 最后一个句柄关闭时，Job 内所有进程随之终止，从内核层面杜绝孤儿进程。
///
/// 同时设置 `BREAKAWAY_OK | SILENT_BREAKAWAY_OK`：本服务自身可能已处在系统 Job 中，
/// 允许子进程脱离旧 Job，提高在 Windows 8+ 嵌套 Job 环境下挂载成功的概率。
/// 创建或配置失败时返回空句柄（仅记录警告），调用方回退到按名/进程树终止，
/// 行为与未引入 Job 时一致。
pub(super) fn create_kill_on_close_job() -> JobHandle {
    unsafe {
        let raw_handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw_handle.is_null() {
            log::warn!(
                "创建 Job Object 失败: {}，超时/停止时回退到按名终止",
                std::io::Error::last_os_error()
            );
            return JobHandle::null();
        }

        let mut extended_info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        extended_info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK
            | JOB_OBJECT_LIMIT_BREAKAWAY_OK
            | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        if SetInformationJobObject(
            raw_handle,
            JobObjectExtendedLimitInformation,
            &extended_info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            log::warn!(
                "配置 Job Object 失败: {}，超时/停止时回退到按名终止",
                std::io::Error::last_os_error()
            );
        }

        JobHandle::new(raw_handle)
    }
}

/// 将进程挂载到 Job Object。
///
/// 入参使用标准库 RawHandle（`CreateProcess`/tokio Child 均可直接提供）；
/// `windows-sys` 的 `HANDLE` 与 `RawHandle` 同为 `*mut c_void`，在 FFI 调用处直接转型。
/// 进程已退出或嵌套 Job 受限时会失败，调用方仅记录日志并回退到既有终止逻辑。
/// 空 Job 句柄或空进程句柄直接返回 false。
pub(super) fn assign_process_to_job(
    job: &JobHandle,
    process_handle: std::os::windows::io::RawHandle,
) -> bool {
    if job.is_null() || process_handle.is_null() {
        return false;
    }
    unsafe { AssignProcessToJobObject(job.0, process_handle as HANDLE) != 0 }
}

/// 终止 Job 内全部进程（含子孙进程，与程序名无关）。返回是否成功发起终止。
/// 空 Job 句柄直接返回 false，由调用方回退到按名/进程树终止。
pub(super) fn terminate_job(job: &JobHandle) -> bool {
    if job.is_null() {
        return false;
    }
    unsafe { TerminateJobObject(job.0, 1) != 0 }
}

/// 等待子进程退出并收集其输出。
///
/// 直接消费 `Child`：等待期间该句柄由本 future 独占。原实现用
/// `Arc<Mutex<Option<Child>>>` 共享，是想让 `select!` 的超时分支还能把 `Child`
/// 取回来拿 PID——但那个分支执行时本 future 已被丢弃，`Child` 早已被取走，
/// 取回恒为 `None`（详见 `execute_single_action` 对 PID 的说明）。共享态只为
/// 一个恒失败的分支存在，故去掉。
pub(super) async fn wait_for_output(
    child: tokio::process::Child,
) -> anyhow::Result<std::process::Output> {
    child
        .wait_with_output()
        .await
        .map_err(|e| anyhow::anyhow!("等待进程输出失败: {}", e))
}

/// 以默认用户身份启动进程。
/// 默认带 CREATE_NO_WINDOW（无控制台窗口）；`show_window=true` 时不带该标志，
/// 允许控制台程序弹出窗口（GUI 程序本就不受该标志影响）。
/// 注意：服务 Session 0 中仅去掉该标志无法让 GUI 显示到用户桌面，跨会话显示需 run_as + show_window
///
/// `redirect` 为 `debug = true` 时的输出文件（stdout, stderr）。给出时：
/// stdin 接空设备（有效句柄，读即 EOF，避免继承无效句柄导致程序报错），
/// stdout/stderr 直接写文件——用文件而非管道，既不占内存也不需要抽空线程，
/// 进程被强杀时已经 flush 的内容也已落盘。
pub(super) async fn spawn_process(
    program: &str,
    args: &[String],
    working_dir: Option<&str>,
    show_window: bool,
    redirect: Option<(&Path, &Path)>,
) -> anyhow::Result<tokio::process::Child> {
    use std::process::Stdio;
    use tokio::process::Command;

    let mut cmd = Command::new(program);
    cmd.args(args);

    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }

    if !show_window {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    if let Some((stdout_path, stderr_path)) = redirect {
        // 文件打不开不能让任务失败：debug 只是辅助手段，退回继承标准流即可。
        // create+truncate 让本函数自给自足（正常路径下文件已由 prepare_debug_paths 建好）。
        match (
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(stdout_path),
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(stderr_path),
        ) {
            (Ok(stdout), Ok(stderr)) => {
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::from(stdout))
                    .stderr(Stdio::from(stderr));
            }
            _ => log::warn!(
                "调试输出文件不可写，本次退回继承标准流: {} / {}",
                stdout_path.display(),
                stderr_path.display()
            ),
        }
    }

    // 显式关闭 kill_on_drop（默认即为 false）：no_wait 场景丢弃 Child 时只关闭句柄，不结束子进程
    cmd.kill_on_drop(false);

    let child = cmd.spawn()?;
    Ok(child)
}

/// 校验 `pid` 当前的映像名是否为 `program_name`（大小写不敏感）。
///
/// 用于「只拿得到 PID」的场景（action 级超时）：等待期间进程可能已退出、PID 被系统
/// 复用，直接 TerminateProcess 一个被复用的 PID 会误杀无关进程。按名快照比对是
/// O(进程数) 的轻量检查，只发生在超时/终止路径，不影响常规执行。
pub(super) fn pid_matches_program(pid: u32, program_name: &str) -> bool {
    get_pids_by_name(program_name).contains(&pid)
}

/// 获取任务启动后新增的同名进程 PID（排除启动前已存在的 PID）
pub(super) fn get_new_pids(program_name: &str, existing_pids: &[u32]) -> Vec<u32> {
    let all_pids = get_pids_by_name(program_name);
    // 每次终止都会调用的底层快照比对，只在 TRACE 展开（DEBUG 下噪音远大于信息量）
    log::trace!(
        "get_new_pids({}): 当前 {:?}, 启动前已有 {:?}",
        program_name,
        all_pids,
        existing_pids
    );

    let mut new_pids = Vec::new();

    for pid in all_pids {
        if !existing_pids.contains(&pid) {
            unsafe {
                // 只做存在性探测：QUERY_LIMITED_INFORMATION 对受保护进程也能成功，
                // 且不需要 VM_READ 这类更高权限，避免把真实存在的进程误判为已退出
                let handle =
                    KernelHandle::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid));
                if !handle.is_null() {
                    new_pids.push(pid);
                }
            }
        }
    }

    log::trace!("get_new_pids({}): 新增 {:?}", program_name, new_pids);
    new_pids
}

/// 判断实际进程名是否与目标程序名匹配（精确匹配，避免子串误伤）
/// 兼容带/不带 `.exe` 扩展名两种写法，全部按小写比较
fn process_name_matches(actual: &str, target: &str) -> bool {
    let actual = actual.to_lowercase();
    let target = target.to_lowercase();
    if actual == target {
        return true;
    }
    let actual_stem = std::path::Path::new(&actual)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| actual.clone());
    let target_stem = std::path::Path::new(&target)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| target.clone());
    actual == format!("{}.exe", target_stem) || actual_stem == target || actual_stem == target_stem
}

/// 按程序名查询系统中匹配的所有进程 PID
pub(super) fn get_pids_by_name(program_name: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    let program_lower = program_name.to_lowercase();

    // 快照创建失败时 pids 保持为空，与原实现的返回值一致
    let _ = for_each_process(|pe32| {
        let name = exe_name(pe32).to_lowercase();

        if process_name_matches(&name, &program_lower) {
            pids.push(pe32.th32ProcessID);
        }

        true
    });

    pids
}

/// 优先用 Job Object 成组终止；失败时回退到进程树递归终止
pub(super) async fn kill_process_tree_with_job(
    pid: u32,
    job_handle: &JobHandle,
    existing_pids: &[u32],
) {
    if terminate_job(job_handle) {
        log::debug!("Job Object 终止成功");
        return;
    }
    if !job_handle.is_null() {
        log::debug!("Job Object 终止失败，回退到进程树终止");
    }
    kill_process_tree_filtered(pid, existing_pids).await;
}

async fn kill_process_tree_filtered(pid: u32, existing_pids: &[u32]) {
    let pids = collect_process_tree_pids(pid, existing_pids);
    terminate_pids(&pids).await;
}

/// 强制终止所有任务启动后新增的同名进程（服务停止/全局超时使用）
pub(super) async fn kill_process_by_name_filtered(program_name: &str, existing_pids: &[u32]) {
    let pids = get_new_pids(program_name, existing_pids);
    log::debug!("强制终止 {} 个新增进程", pids.len());
    terminate_pids(&pids).await;
}

/// 递归收集进程树中的新增 PID（排除启动前已存在的进程）
fn collect_process_tree_pids(pid: u32, existing_pids: &[u32]) -> Vec<u32> {
    let mut pids = Vec::new();

    if !existing_pids.contains(&pid) {
        pids.push(pid);
    }

    for child_pid in get_child_pids(pid) {
        if !existing_pids.contains(&child_pid) {
            pids.extend(collect_process_tree_pids(child_pid, existing_pids));
        }
    }

    pids
}

/// 调用 `taskkill /PID <pid>`，`force=true` 时附 `/F`。
///
/// 统一用 `tokio::process`：`taskkill` 的 spawn + 等待实测约 75ms，同步版本会
/// 独占 worker 线程，期间调度器主循环与其他任务完全不推进。
/// 失败时返回可直接记入日志的 stderr / 错误串，由调用方决定日志级别与措辞
/// （强制终止记 warn，优雅关闭记 debug）。
/// 单次 `taskkill` 携带的 PID 上限。
///
/// `taskkill /PID a /PID b ...` 的命令行上限是 8191 字符，每对 `/PID n` 约 10 字节；
/// 64 个 PID 约 640 字节，既远低于上限、也给其他参数留足余量，同时保证
/// 「一次几十个子孙进程」的常见规模只起一个 taskkill 进程。
const TASKKILL_MAX_PIDS: usize = 64;

/// 构造 taskkill 参数（纯函数，便于测试参数拼装是否合法）
fn taskkill_args(pids: &[u32], force: bool) -> Vec<String> {
    let mut args = Vec::with_capacity(pids.len() * 2 + usize::from(force));
    if force {
        args.push("/F".to_string());
    }
    for pid in pids {
        args.push("/PID".to_string());
        args.push(pid.to_string());
    }
    args
}

/// 单个 PID 的 taskkill（优雅关闭路径用，`force = false`）
pub(super) async fn run_taskkill(pid: u32, force: bool) -> Result<(), String> {
    run_taskkill_many(&[pid], force).await
}

/// 批量 taskkill：一次调用带多个 `/PID`，把「N 个进程 → N 次进程创建」压成一次。
///
/// 进程树终止时若 Job Object 不可用，可能需要兜底几十个 PID；逐个起 taskkill
/// 时每次约 75ms 的进程创建开销会线性叠加，停止服务直接拖到秒级。
pub(super) async fn run_taskkill_many(pids: &[u32], force: bool) -> Result<(), String> {
    if pids.is_empty() {
        return Ok(());
    }

    match tokio::process::Command::new("taskkill")
        .args(taskkill_args(pids, force))
        .output()
        .await
    {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            // 部分 PID 已退出时 taskkill 仍会杀成功的那些，但退出码非 0；
            // 把 stderr 原样交回调用方，由它决定日志级别
            Err(decode_windows_output(&output.stderr))
        }
        Err(e) => Err(e.to_string()),
    }
}

/// 逐个终止 PID：先 TerminateProcess，失败者合并成一次 `taskkill /F` 兜底
///
/// `try_terminate_process` 是纯 Win32 API 调用（TerminateProcess），不阻塞，保持同步。
async fn terminate_pids(pids: &[u32]) {
    let mut fallback = Vec::new();
    for pid in pids {
        if !try_terminate_process(*pid) {
            fallback.push(*pid);
        }
    }

    if fallback.is_empty() {
        return;
    }

    for chunk in fallback.chunks(TASKKILL_MAX_PIDS) {
        log::debug!(
            "{} / {} 个进程需 taskkill 兜底，本批 {} 个: {:?}",
            fallback.len(),
            pids.len(),
            chunk.len(),
            chunk
        );
        match run_taskkill_many(chunk, true).await {
            Ok(()) => log::debug!("taskkill 批量终止成功: {:?}", chunk),
            Err(stderr) => log::warn!("taskkill 批量终止 {:?} 失败: {}", chunk, stderr),
        }
    }
}

fn try_terminate_process(pid: u32) -> bool {
    unsafe {
        // TerminateProcess 要求 PROCESS_TERMINATE；旧实现传的是 DELETE|CREATE_THREAD|VM_READ，
        // 缺少必要权限，几乎总会失败并退到 taskkill 兜底
        let handle = KernelHandle::new(OpenProcess(PROCESS_TERMINATE, 0, pid));
        if handle.is_null() {
            let error = std::io::Error::last_os_error();
            log::warn!("OpenProcess 打开进程 {} 失败: {}", pid, error);
            return false;
        }
        if TerminateProcess(handle.raw(), 1) != 0 {
            log::debug!("已终止进程: {}", pid);
            true
        } else {
            let error = std::io::Error::last_os_error();
            log::warn!("TerminateProcess 终止进程 {} 失败: {}", pid, error);
            false
        }
    }
}

/// 是否仍有任务启动后新增的同名进程在运行
pub(super) fn check_processes_running_filtered(program_name: &str, existing_pids: &[u32]) -> bool {
    !get_new_pids(program_name, existing_pids).is_empty()
}

/// 查询指定父进程的直接子进程 PID
fn get_child_pids(parent_pid: u32) -> Vec<u32> {
    let mut child_pids = Vec::new();
    // 快照创建失败时返回空列表，与原实现一致
    let _ = for_each_process(|pe32| {
        if pe32.th32ParentProcessID == parent_pid {
            child_pids.push(pe32.th32ProcessID);
        }
        true
    });
    child_pids
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    // 隐藏窗口启动夹具进程，避免测试时闪屏（CREATE_NO_WINDOW 由模块级导入提供）

    #[test]
    fn test_process_name_matches_exact() {
        // 精确匹配
        assert!(process_name_matches("ping.exe", "ping.exe"));
        assert!(process_name_matches("PING.EXE", "ping.exe"));
        // 目标不带 .exe，实际进程带 .exe
        assert!(process_name_matches("ping.exe", "ping"));
        assert!(process_name_matches("notepad.exe", "notepad"));
        // 目标带 .exe，实际进程不带（理论上不会出现，但保持兼容）
        assert!(process_name_matches("notepad", "notepad.exe"));
    }

    #[test]
    fn test_process_name_matches_no_false_positive() {
        // 子串不能误匹配
        assert!(!process_name_matches("pinger.exe", "ping"));
        assert!(!process_name_matches("spingmonitor.exe", "ping"));
        assert!(!process_name_matches("ping2.exe", "ping"));
        assert!(!process_name_matches("mspaint.exe", "paint"));
        assert!(!process_name_matches("cmd.exe", "cmd.exe.bak"));
    }

    // ===== 以下为真实进程测试：验证 filtered kill「不误杀预存进程」这一 P0 安全语义 =====

    /// 被测夹具：把 `ping.exe` 复制成唯一文件名后启动，长期存活。
    ///
    /// 为何复制 `ping.exe` 而非其他来源：
    /// - **长期存活**：`ping -n 60 127.0.0.1` 会持续约 60 秒，足够完成 kill 与存活断言；
    ///   早期版本复制测试二进制自身，其子进程会立刻因参数无效退出，导致存活断言出现竞态。
    /// - **进程名唯一**：复制后重命名，进程名带计数器/时间戳，既不会与机器上真实运行的
    ///   ping 冲突（避免误杀无关进程），也保证并发测试之间互不干扰。
    /// - **零外部依赖**：`ping.exe` 是 Windows 标配（CI 与本机均存在），不依赖仓库内其他文件。
    struct SpawnedProbe {
        /// 唯一化的可执行文件名（含 .exe），作为匹配用的 program_name
        name: String,
        pid: u32,
        _dir: TempDir,
    }

    /// 临时目录，drop 时递归删除
    struct TempDir(std::path::PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 系统自带 ping.exe 的候选路径（不同机器 PATH 位置不同）
    fn system_ping_path() -> Option<std::path::PathBuf> {
        let candidates = [
            r"C:\Windows\System32\PING.EXE",
            r"C:\Windows\SysWOW64\PING.EXE",
        ];
        // 优先用 SystemRoot，兼容非标准安装目录
        if let Ok(root) = std::env::var("SystemRoot") {
            for sub in ["System32", "SysWOW64"] {
                let p = std::path::Path::new(&root).join(sub).join("PING.EXE");
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        candidates
            .iter()
            .map(std::path::PathBuf::from)
            .find(|p| p.is_file())
    }

    /// 进程级计数器：同一测试二进制内多次调用也不会重名
    fn probe_seq() -> usize {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        SEQ.fetch_add(1, Ordering::Relaxed)
    }

    impl SpawnedProbe {
        /// 启动一个**进程名恰好为 `name`**（含 .exe）的 ping 副本，长期存活。
        /// 显式指定名字是为了让「同名兄弟」测试能让两个进程共享同一程序名。
        fn start_named(name: &str) -> Option<Self> {
            let ping = system_ping_path()?;
            let dir = std::env::temp_dir().join(format!(
                "rust_task_procprobe_{}_{}_{}",
                std::process::id(),
                probe_seq(),
                name
            ));
            std::fs::create_dir_all(&dir).ok()?;
            let exe_path = dir.join(name);
            std::fs::copy(&ping, &exe_path).ok()?;

            // -n 60 ⇒ 约 60 秒存活；隐藏窗口 + 丢弃 stdout 防止测试输出被刷屏
            let child = std::process::Command::new(&exe_path)
                .args(["-n", "60", "127.0.0.1"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()?;

            Some(Self {
                name: name.to_string(),
                pid: child.id(),
                _dir: TempDir(dir),
            })
        }

        /// 以 `tag` 派生唯一进程名启动（各调用互不重名）
        fn start(tag: &str) -> Option<Self> {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            Self::start_named(&format!("rtp{tag}{}_{}.exe", std::process::id(), nanos))
        }

        fn program_name(&self) -> &str {
            &self.name
        }

        /// 轮询等待进程被系统回收（TerminateProcess 异步生效，需要等待）
        fn wait_until_gone(&self, timeout: Duration) -> bool {
            let start = Instant::now();
            while start.elapsed() < timeout {
                if !pid_alive(self.pid) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            !pid_alive(self.pid)
        }
    }

    /// PID 是否仍存活。用 OpenProcess 探测，句柄打不开视为已退出。
    fn pid_alive(pid: u32) -> bool {
        unsafe {
            let handle = KernelHandle::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid));
            !handle.is_null()
        }
    }

    #[test]
    fn test_get_pids_by_name_finds_real_process() {
        // 按唯一名查找真实进程，应能命中自己启动的那个
        let Some(probe) = SpawnedProbe::start("findme") else {
            return; // 本机无 ping.exe（极少见），跳过
        };
        let pids = get_pids_by_name(probe.program_name());
        assert!(
            pids.contains(&probe.pid),
            "按唯一名 {:?} 应查到 PID {}，实际查到 {:?}",
            probe.program_name(),
            probe.pid,
            pids
        );
    }

    #[test]
    fn test_get_pids_by_name_unknown_name_returns_empty() {
        // 不存在的程序名返回空列表，不应误报其他进程
        let pids = get_pids_by_name("definitely_no_such_probe_xyz123.exe");
        assert!(pids.is_empty(), "不存在的程序名应返回空列表");
    }

    #[test]
    fn test_get_new_pids_uses_limited_query_probe() {
        // `skip_if_running` 依赖 get_new_pids 的存在性探测；
        // PROCESS_QUERY_LIMITED_INFORMATION 对同用户进程必须能打开，判定结论不变
        let Some(probe) = SpawnedProbe::start("probeperm") else {
            return; // 本机无 ping.exe（极少见），跳过
        };
        assert!(
            get_new_pids(probe.program_name(), &[]).contains(&probe.pid),
            "存在性探测应能命中同用户进程，否则 skip_if_running 会漏判"
        );
        assert!(
            get_new_pids(probe.program_name(), &[probe.pid]).is_empty(),
            "列入 existing_pids 后不得再算作新增（filtered 语义不变）"
        );
        let _ = try_terminate_process(probe.pid);
    }

    #[test]
    fn test_try_terminate_process_succeeds_without_fallback() {
        // 直接调用 Win32 路径（不经过 terminate_pids，因此绝不会走 taskkill）：
        // 返回 true 才说明 PROCESS_TERMINATE 权限正确、TerminateProcess 真的生效
        let Some(probe) = SpawnedProbe::start("termapi") else {
            return; // 本机无 ping.exe（极少见），跳过
        };
        assert!(
            try_terminate_process(probe.pid),
            "PROCESS_TERMINATE 应能直接终止同用户进程，而不是依赖 taskkill 兜底"
        );
        assert!(
            probe.wait_until_gone(Duration::from_secs(5)),
            "内核 API 终止后进程应退出"
        );
    }

    #[test]
    fn test_try_terminate_process_denied_returns_false() {
        // PID 0（System Idle）无法 OpenProcess：内核 API 返回 false，
        // taskkill 兜底仍有意义（跨用户/受保护进程拿不到 PROCESS_TERMINATE）
        assert!(
            !try_terminate_process(0),
            "打不开的 PID 应返回 false 而非 panic"
        );
    }

    #[tokio::test]
    async fn test_kill_by_name_filtered_terminates_new_process() {
        // existing_pids 为空 ⇒ 目标属于「任务启动后新增」，应被终止
        let Some(probe) = SpawnedProbe::start("killnew") else {
            return; // 本机无 ping.exe（极少见），跳过
        };
        assert!(
            check_processes_running_filtered(probe.program_name(), &[]),
            "新进程应被判定为运行中"
        );

        kill_process_by_name_filtered(probe.program_name(), &[]).await;

        assert!(
            probe.wait_until_gone(Duration::from_secs(5)),
            "PID {} 应被强制终止",
            probe.pid
        );
    }

    #[tokio::test]
    async fn test_kill_by_name_filtered_spares_existing_process() {
        // **P0 安全语义**：把目标 PID 列入 existing_pids（模拟「任务启动前就存在的同名进程」），
        // filtered kill 必须放过它。回归本项目此前的全系统 taskkill /IM 误杀问题。
        let Some(probe) = SpawnedProbe::start("safekeep") else {
            return; // 本机无 ping.exe（极少见），跳过
        };
        let existing = vec![probe.pid];

        kill_process_by_name_filtered(probe.program_name(), &existing).await;

        // 给一点时间，确保若有误杀行为也已发生
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            pid_alive(probe.pid),
            "预存进程 PID {} 不应被 filtered kill 终止",
            probe.pid
        );
        // 收尾：测试结束前清理，避免残留进程
        let _ = try_terminate_process(probe.pid);
    }

    #[tokio::test]
    async fn test_kill_by_name_filtered_spares_existing_but_kills_sibling() {
        // 同名两个进程：一个在 existing_pids（预存）、一个不在（新增）。
        // 只应终止新增那个，预存那个必须存活 —— 这是 filtered kill 的核心判别能力。
        // 两者必须**程序名完全相同**才能被同一次调用覆盖，故显式指定同一 name。
        let shared_name = format!("rtpsib{}.exe", probe_seq());
        let (Some(pre_existing), Some(newly_started)) = (
            SpawnedProbe::start_named(&shared_name),
            SpawnedProbe::start_named(&shared_name),
        ) else {
            return; // 本机无 ping.exe（极少见），跳过
        };

        let existing = vec![pre_existing.pid];
        kill_process_by_name_filtered(&shared_name, &existing).await;

        assert!(
            newly_started.wait_until_gone(Duration::from_secs(5)),
            "新增进程 {} 应被终止",
            newly_started.pid
        );
        assert!(
            pid_alive(pre_existing.pid),
            "预存进程 {} 不应被终止",
            pre_existing.pid
        );
        let _ = try_terminate_process(pre_existing.pid);
    }

    #[tokio::test]
    async fn test_terminate_pids_does_not_block_async_regression() {
        // **回归**：`terminate_pids` 曾用同步 `std::process::Command` 执行 taskkill，
        // 在 async 上下文中会独占 worker 线程。断言：调用期间 tokio 仍能推进其他任务。
        //
        // 用已不存在的 PID 触发 taskkill 兜底路径（每次约 75ms，足够形成可观测的空窗）。
        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = ticks.clone();
        let heartbeat = tokio::spawn(async move {
            loop {
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        // 构造一批几乎不可能存在的 PID，强制走 taskkill 兜底分支
        terminate_pids(&[0x7FFF_FF00, 0x7FFF_FF01, 0x7FFF_FF02]).await;
        heartbeat.abort();

        assert!(
            ticks.load(Ordering::Relaxed) > 0,
            "terminate_pids 期间 tokio worker 必须仍能调度其他任务（实际推进 {} 次）",
            ticks.load(Ordering::Relaxed)
        );
    }

    /// 批量 taskkill 的参数拼装：`/F` 必须在最前，每个 PID 各自一组 `/PID`。
    /// 拼错（比如把多个 PID 塞进一个 `/PID`）会让 taskkill 只杀掉一个或直接失败。
    #[test]
    fn test_taskkill_args_batches_multiple_pids() {
        assert_eq!(
            taskkill_args(&[123, 456], true),
            vec!["/F", "/PID", "123", "/PID", "456"]
        );
        // 优雅关闭路径不带 /F
        assert_eq!(taskkill_args(&[7], false), vec!["/PID", "7"]);
        // 空列表只剩强制开关；真正的空调用在 run_taskkill_many 已提前返回
        assert_eq!(taskkill_args(&[], true), vec!["/F"]);
    }

    #[tokio::test]
    async fn test_kill_process_tree_with_job_null_handle_falls_back() {
        // 空 JobHandle 时回退到进程树终止路径，不应 panic
        let Some(probe) = SpawnedProbe::start("treefall") else {
            return; // 本机无 ping.exe（极少见），跳过
        };
        let null_job = JobHandle::null();
        kill_process_tree_with_job(probe.pid, &null_job, &[probe.pid]).await;
        // 预存 PID 被排除，目标应存活；无论存活与否都不应 panic
        let _ = try_terminate_process(probe.pid);
    }

    // ===== Job Object 测试：验证「任务级 Job 成组终止、防止孤儿进程」这一 P0 语义 =====

    #[test]
    fn test_create_kill_on_close_job_is_valid() {
        // Job Object 可正常创建（用户态测试进程同样有权限创建匿名 Job）
        let job = create_kill_on_close_job();
        assert!(!job.is_null(), "应成功创建 Job Object");
    }

    #[test]
    fn test_assign_to_null_job_returns_false() {
        // 空 Job 句柄必须安全返回 false，让调用方回退到按名终止
        let null_job = JobHandle::null();
        assert!(!assign_process_to_job(
            &null_job,
            0x1 as std::os::windows::io::RawHandle
        ));
        assert!(!terminate_job(&null_job));
    }

    #[tokio::test]
    async fn test_job_terminate_kills_assigned_child() {
        // 核心语义：默认用户路径 spawn 的子进程挂载 Job 后，
        // terminate_job 必须能终止它（模拟任务超时/服务停止时的成组终止）
        let Some(ping) = system_ping_path() else {
            return; // 本机无 ping.exe（极少见），跳过
        };

        let job = create_kill_on_close_job();
        assert!(!job.is_null());

        let child = spawn_process(
            &ping.to_string_lossy(),
            &["-n".to_string(), "60".to_string(), "127.0.0.1".to_string()],
            None,
            false,
            None,
        )
        .await
        .expect("spawn ping 应成功");
        let pid = child.id().unwrap();

        assert!(
            assign_process_to_job(&job, child.raw_handle().expect("刚 spawn 的进程句柄应可用")),
            "子进程应能挂载到 Job Object（Windows 8+ 支持嵌套 Job）"
        );

        assert!(terminate_job(&job), "TerminateJobObject 应返回成功");

        // 释放 tokio Child 持有的进程句柄：否则被终止的进程可能停留在 zombie 状态，
        // OpenProcess 仍成功导致存活误判（kill_on_drop=false，drop 不会结束进程）
        drop(child);

        // TerminateJobObject 异步生效，轮询等待进程被内核回收
        let start = Instant::now();
        let mut terminated = false;
        while start.elapsed() < Duration::from_secs(5) {
            if !pid_alive(pid) {
                terminated = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(terminated, "挂载到 Job 的子进程 PID {} 应被终止", pid);
    }

    #[tokio::test]
    async fn test_kill_on_job_close_reaps_child() {
        // KILL_ON_JOB_CLOSE 语义：最后一个 Job 句柄关闭时，Job 内进程必须被内核回收，
        // 即使本进程未来得及（或已经崩溃无法）执行显式终止
        let Some(ping) = system_ping_path() else {
            return;
        };

        let pid = {
            let job = create_kill_on_close_job();
            let child = spawn_process(
                &ping.to_string_lossy(),
                &["-n".to_string(), "60".to_string(), "127.0.0.1".to_string()],
                None,
                false,
                None,
            )
            .await
            .expect("spawn ping 应成功");
            let pid = child.id().unwrap();
            assert!(assign_process_to_job(
                &job,
                child.raw_handle().expect("刚 spawn 的进程句柄应可用")
            ));
            assert!(pid_alive(pid), "挂载后子进程应仍在运行");
            pid
            // job 与 child 在此处 drop：Job 句柄关闭 → KILL_ON_JOB_CLOSE 生效
        };

        // 轮询等待内核回收
        let start = Instant::now();
        let mut reaped = false;
        while start.elapsed() < Duration::from_secs(5) {
            if !pid_alive(pid) {
                reaped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(reaped, "Job 句柄关闭后子进程 PID {} 应被自动回收", pid);
    }

    /// 回归：`debug = true` 的输出重定向。
    ///
    /// 断言三件事：stdout 与 stderr 各自落到自己的文件（不混流）、退出码原样透传、
    /// 运行结束后文件内容可读。用 .bat 而非一长串 `cmd /C` 内联命令，
    /// 避免引号/`&` 在测试里被 Windows 命令行解析规则改写。
    #[tokio::test]
    async fn test_spawn_process_redirects_output_to_files() {
        let dir = std::env::temp_dir().join(format!(
            "rust_task_debug_out_{}_{}",
            std::process::id(),
            probe_seq()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let script = dir.join("emit.bat");
        std::fs::write(
            &script,
            "@echo off\r\necho out-text\r\necho err-text 1>&2\r\nexit /b 3\r\n",
        )
        .unwrap();

        let out_path = dir.join("o.log");
        let err_path = dir.join("e.log");

        let mut child = spawn_process(
            "cmd.exe",
            &["/C".to_string(), script.to_string_lossy().to_string()],
            None,
            false,
            Some((out_path.as_path(), err_path.as_path())),
        )
        .await
        .expect("spawn cmd 应成功");

        let status = child.wait().await.expect("等待 cmd 退出");
        assert_eq!(status.code(), Some(3), "退出码应原样透传");

        let stdout = String::from_utf8_lossy(&std::fs::read(&out_path).unwrap()).to_string();
        let stderr = String::from_utf8_lossy(&std::fs::read(&err_path).unwrap()).to_string();
        assert!(stdout.contains("out-text"), "stdout 未落盘: {stdout:?}");
        assert!(stderr.contains("err-text"), "stderr 未落盘: {stderr:?}");
        assert!(
            !stdout.contains("err-text"),
            "两股流必须分开，stdout 里不应出现 stderr: {stdout:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 不变式：调试输出只应「尽力而为」，文件写不了也必须照常启动进程。
    ///
    /// 这里把 stdout 指到不存在的目录（打开必失败），断言子进程照常运行、退出码正常——
    /// 否则 debug 开关会变成一种新的任务失败原因。
    #[tokio::test]
    async fn test_spawn_process_keeps_running_when_debug_file_unwritable() {
        let dir = std::env::temp_dir().join(format!(
            "rust_task_dbg_unwritable_{}_{}",
            std::process::id(),
            probe_seq()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let bad_stdout = dir.join("no_such_dir").join("o.log");
        let err_path = dir.join("e.log");

        let mut child = spawn_process(
            "cmd.exe",
            &["/C".to_string(), "exit".to_string(), "0".to_string()],
            None,
            false,
            Some((bad_stdout.as_path(), err_path.as_path())),
        )
        .await
        .expect("调试文件不可写不应阻断启动");

        let status = child.wait().await.expect("等待 cmd 退出");
        assert_eq!(status.code(), Some(0), "子进程应正常退出");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
