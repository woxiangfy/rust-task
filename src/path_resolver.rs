//! 可执行程序相对路径自动匹配。
//!
//! 配置中的 `path` 可能是相对路径（如 `tools\\app.exe`、`7-Zip\\7z.exe`），
//! 直接启动时进程当前目录（服务模式固定为 `C:\\Windows\\System32`）下往往不存在该文件。
//! 本模块在原样路径不存在时按以下顺序自动搜寻，尽量让相对路径能够匹配到真实程序：
//!
//! 1. **原样路径**：绝对路径直接检查；相对路径相对进程当前目录检查（保持系统默认搜索行为）；
//! 2. **工作目录**：配置了 `working_dir` 时，检查 `working_dir/path`；
//! 3. **系统默认程序目录**：依次检查 Program Files、Program Files (x86)、
//!    用户级程序目录（`%LOCALAPPDATA%\Programs`，并枚举 `系统盘\Users\*\AppData\Local\Programs`，
//!    兼容服务以 Local System 运行、程序装在其他登录用户目录下的情况）、System32、
//!    Windows 目录以及 PATH 环境变量中的各目录下的 `path`。
//!
//! 候选文件名没有扩展名时，按 PATHEXT（默认 `.com/.exe/.bat/.cmd`）逐个补全后再检查。
//! 纯命令名（不含路径分隔符，如 `ping`）同样可经此模块解析为绝对路径；解析失败时调用方
//! 对纯命令名保留原始字符串交由系统 PATH 兜底，对含路径分隔符的路径按操作路径不存在处理。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::config::PathEnv;

/// 当前可执行文件所在目录。`current_exe()` 的 `parent()` 推导只在这里做，
/// 服务注册、UI 配置探测与相对路径展开共用同一份。
pub(crate) fn exe_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.parent().map(Path::to_path_buf)
}

/// 生产环境的路径能力：把「真实文件系统 + PATH 探测」注入配置校验。
///
/// 依赖方向在此反转——`config` 只定义 [`PathEnv`] 契约，由本模块（依赖环境的实现方）
/// 去实现，配置校验因此可以脱离机器环境做确定性单测。
pub(crate) struct SystemPathEnv;

impl PathEnv for SystemPathEnv {
    fn resolves_program(&self, path: &str, working_dir: Option<&str>) -> bool {
        resolve_program(path, working_dir).is_some()
    }

    fn dir_exists(&self, dir: &str) -> bool {
        Path::new(dir).exists()
    }
}

/// 解析命中的来源（用于日志说明与单元测试断言搜索优先级）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgramSource {
    /// 原样路径直接命中（绝对路径，或相对进程当前目录即存在）
    Literal,
    /// 在 `working_dir` 下命中
    WorkingDir,
    /// 在系统默认程序目录（Program Files/System32/PATH 等）下命中
    SystemDir,
}

impl ProgramSource {
    /// 面向日志的中文来源描述
    pub(crate) fn label(self) -> &'static str {
        match self {
            ProgramSource::Literal => "原样路径",
            ProgramSource::WorkingDir => "工作目录",
            ProgramSource::SystemDir => "系统默认程序目录",
        }
    }
}

/// 程序路径解析结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedProgram {
    /// 解析到的程序路径（非原样命中时为绝对路径）
    pub path: PathBuf,
    /// 命中来源
    pub source: ProgramSource,
}

/// 解析可执行程序路径：原样路径 → working_dir → 系统默认程序目录。
///
/// 返回 `None` 表示所有候选位置均未找到，调用方应保留原始 `path` 交由系统兜底。
/// 获取进程当前目录失败（极少见）时同样返回 `None`。
///
/// 结果按 `(path, working_dir)` 缓存在进程内一小段时间（见 [`CACHE_TTL`]）。
/// 缓存的是**包含失败结论**的完整结果：一次未命中的解析要把几十个候选目录 ×
/// PATHEXT 逐个 `is_file()` 走完，而「每分钟跑一次」的任务会把这个成本重复到最后一次运行。
pub(crate) fn resolve_program(path: &str, working_dir: Option<&str>) -> Option<ResolvedProgram> {
    let key: CacheKey = (path.to_string(), working_dir.map(str::to_string));

    if let Some(hit) = cache_lookup(&key) {
        return hit;
    }

    let resolved = resolve_program_uncached(path, working_dir);
    cache_store(key, resolved.clone());
    resolved
}

/// 不做缓存的解析（真实文件系统探测）。
fn resolve_program_uncached(path: &str, working_dir: Option<&str>) -> Option<ResolvedProgram> {
    let cwd = std::env::current_dir().ok()?;
    let system_dirs = collect_system_dirs();
    let pathext = load_pathext();

    let bases = SearchBases {
        cwd: &cwd,
        working_dir: working_dir.map(Path::new),
        system_dirs,
        pathext,
    };
    resolve_with_bases(path, &bases)
}

/// 解析结果缓存键：`(配置里的 path 原文, working_dir)`。
///
/// 不含进程当前目录：服务形态下 cwd 恒为 `System32`，CLI 形态在进程生命周期内也不会
/// 变更（没有任何代码调用 `set_current_dir`）。若将来出现运行期改 cwd 的需求，
/// 需要把 cwd 加入键。
type CacheKey = (String, Option<String>);

/// 缓存条目的存活时间。
///
/// 60 秒是一个折中：程序装在 `Program Files` 之外的新位置、或刚被卸载，最多 1 分钟
/// 后就会重新探测；而「每分钟/每小时跑一次」的任务在此窗口内命中缓存，省掉全量扫描。
/// 缓存过长（如进程级永久）会让「装好了程序但任务一直报找不到」持续到服务重启。
const CACHE_TTL: Duration = Duration::from_secs(60);

/// 缓存条目上限：超出后先清过期项，仍满则淘汰最早插入的一条。
///
/// 上限按「任务数 × 每个任务的操作数」估：正常配置在几十条量级，256 条足以全放下，
/// 同时又给「几百个任务的超大配置」一个硬边界，不至于无限增长。
const CACHE_CAPACITY: usize = 256;

struct CacheEntry {
    /// 解析结果（None 表示「确认找不到」，同样值得缓存）
    result: Option<ResolvedProgram>,
    inserted: Instant,
}

fn cache() -> &'static Mutex<HashMap<CacheKey, CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 条目是否仍在 TTL 内
fn is_fresh(entry: &CacheEntry, now: Instant) -> bool {
    now.saturating_duration_since(entry.inserted) < CACHE_TTL
}

fn cache_lookup(key: &CacheKey) -> Option<Option<ResolvedProgram>> {
    // 锁中毒（持锁线程 panic）时放弃缓存而非连带 panic：解析本身仍能给出正确结果
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    match guard.get(key) {
        Some(entry) if is_fresh(entry, now) => Some(entry.result.clone()),
        Some(_) => {
            // 过期条目顺手删掉，避免失效条目长期占位
            guard.remove(key);
            None
        }
        None => None,
    }
}

fn cache_store(key: CacheKey, result: Option<ResolvedProgram>) {
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if guard.len() >= CACHE_CAPACITY {
        make_room(&mut guard, now);
    }
    guard.insert(
        key,
        CacheEntry {
            result,
            inserted: now,
        },
    );
}

/// 为插入新条目腾出空间：先清过期项，仍满则淘汰最早插入的一条。
///
/// 「最早插入」而非「最久未用」：本缓存只服务配置里的固定 path 集合，
/// 每条 key 的访问频率基本恒定，LRU 的额外记账换不来更优的命中率。
fn make_room(map: &mut HashMap<CacheKey, CacheEntry>, now: Instant) {
    map.retain(|_, entry| is_fresh(entry, now));
    if map.len() < CACHE_CAPACITY {
        return;
    }
    if let Some(oldest) = map
        .iter()
        .min_by_key(|(_, entry)| entry.inserted)
        .map(|(key, _)| key.clone())
    {
        map.remove(&oldest);
    }
}

/// 搜索基准目录集合（抽成参数便于单元测试，不依赖真实机器环境变量）
struct SearchBases<'a> {
    /// 进程当前目录（相对路径的原样解析基准）
    cwd: &'a Path,
    /// 操作配置的 working_dir
    working_dir: Option<&'a Path>,
    /// 系统默认程序目录列表（已去重、仅保留存在的目录）
    system_dirs: &'a [PathBuf],
    /// 可执行扩展名列表（来自 PATHEXT，小写、含点）
    pathext: &'a [String],
}

/// 在显式给定的基准目录集合中执行解析（核心逻辑，与环境变量解耦）
fn resolve_with_bases(path: &str, bases: &SearchBases<'_>) -> Option<ResolvedProgram> {
    let p = Path::new(path);

    // 1. 原样路径：绝对路径直接检查；相对路径相对进程当前目录检查。
    //    相对路径命中时保留原始字符串，维持"由系统按当前目录解析"的既有行为。
    let literal = if p.is_absolute() {
        p.to_path_buf()
    } else {
        bases.cwd.join(p)
    };
    if let Some(found) = existing_executable(&literal, bases.pathext) {
        let path = if p.is_absolute() {
            found
        } else {
            p.to_path_buf()
        };
        return Some(ResolvedProgram {
            path,
            source: ProgramSource::Literal,
        });
    }

    // 绝对路径不存在时，后续拼接仍指向同一位置，无需继续搜索
    if p.is_absolute() {
        return None;
    }

    // 2. 在 working_dir 下寻找
    if let Some(working_dir) = bases.working_dir {
        let candidate = working_dir.join(p);
        if let Some(found) = existing_executable(&candidate, bases.pathext) {
            return Some(ResolvedProgram {
                path: found,
                source: ProgramSource::WorkingDir,
            });
        }
    }

    // 3. 在系统默认程序目录（Program Files/System32/PATH 等）下寻找
    for dir in bases.system_dirs {
        let candidate = dir.join(p);
        if let Some(found) = existing_executable(&candidate, bases.pathext) {
            return Some(ResolvedProgram {
                path: found,
                source: ProgramSource::SystemDir,
            });
        }
    }

    None
}

/// 检查候选路径是否为存在的可执行文件。
///
/// - 文件名已带扩展名：直接按原路径检查；
/// - 文件名没有扩展名：按 PATHEXT 顺序逐个追加扩展名检查（如 `mytool` → `mytool.exe`）。
fn existing_executable(candidate: &Path, pathext: &[String]) -> Option<PathBuf> {
    if candidate.extension().is_some() {
        return if candidate.is_file() {
            Some(candidate.to_path_buf())
        } else {
            None
        };
    }

    for ext in pathext {
        let mut with_ext = candidate.as_os_str().to_owned();
        with_ext.push(ext);
        let with_ext = PathBuf::from(with_ext);
        if with_ext.is_file() {
            return Some(with_ext);
        }
    }
    None
}

/// 读取 PATHEXT 环境变量并规范化（小写、含点、去空项）；
/// 未设置或内容无效时回退 Windows 常见可执行扩展名。
///
/// 与 `collect_system_dirs` 同样进程级缓存：PATHEXT 是进程启动时由系统注入的环境变量，
/// 运行期不会变化；而每次解析都重读一次环境变量 + 分配一个 `Vec<String>`，
/// 对「每分钟跑一次」的任务是纯粹的浪费。
fn load_pathext() -> &'static [String] {
    static CACHE: OnceLock<Vec<String>> = OnceLock::new();
    CACHE.get_or_init(load_pathext_uncached)
}

fn load_pathext_uncached() -> Vec<String> {
    // 与 Windows 默认 PATHEXT 顺序保持一致（.COM 优先于 .EXE）
    const DEFAULT_PATHEXT: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];

    match std::env::var("PATHEXT") {
        Ok(value) => {
            let exts: Vec<String> = value
                .split(';')
                .map(|s| s.trim().to_lowercase())
                .filter(|s| s.starts_with('.'))
                .collect();
            if exts.is_empty() {
                DEFAULT_PATHEXT.iter().map(|s| s.to_string()).collect()
            } else {
                exts
            }
        }
        Err(_) => DEFAULT_PATHEXT.iter().map(|s| s.to_string()).collect(),
    }
}

/// 收集系统默认程序目录（去重、仅保留实际存在的目录），搜索优先级即列表顺序：
/// Program Files → Program Files (x86) → ProgramW6432 → 当前用户 LOCALAPPDATA\Programs →
/// 其他用户 Users\*\AppData\Local\Programs → LOCALAPPDATA → APPDATA →
/// System32 → Windows → PATH 各目录。
///
/// 结果在进程内只探测一次：探测包含若干目录存在性检查、`Users\*` 枚举与 PATH 拆分，
/// 而每个任务启动都会走一遍路径解析。环境变量在进程生命周期内不会变化，故可安全缓存。
/// 已知局限：运行期新出现的用户级 Programs **根目录** 不会进入缓存（已存在的目录
/// 仍会逐次按文件名探测），对常驻调度器而言不影响常规使用。
fn collect_system_dirs() -> &'static [PathBuf] {
    static CACHE: OnceLock<Vec<PathBuf>> = OnceLock::new();
    CACHE.get_or_init(collect_system_dirs_uncached)
}

fn collect_system_dirs_uncached() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();

    // 32 位进程中 ProgramFiles 会被重定向到 x86 目录，ProgramW6432 始终指向 64 位目录
    push_env_dir(&mut dirs, "ProgramFiles", None);
    push_env_dir(&mut dirs, "ProgramFiles(x86)", None);
    push_env_dir(&mut dirs, "ProgramW6432", None);

    // 用户级程序安装目录：VS Code、Electron/Squirrel 类应用（如 TRAE、Discord）等
    // 装在 %LOCALAPPDATA%\Programs 下，先按当前进程用户的环境变量加入
    push_env_dir(&mut dirs, "LOCALAPPDATA", Some("Programs"));

    // 服务以 Local System 运行时 LOCALAPPDATA 指向 systemprofile，取不到真实登录用户目录；
    // 再枚举 系统盘\Users\*\AppData\Local\Programs（无权限访问/不存在的目录会被自动跳过）
    if let Ok(system_drive) = std::env::var("SystemDrive") {
        let users_root = users_root_from_system_drive(&system_drive);
        push_user_program_dirs(&mut dirs, &users_root);
    }

    // 部分应用直接装在 %LOCALAPPDATA% 或 %APPDATA%（Roaming）下，作为补充兜底
    push_env_dir(&mut dirs, "LOCALAPPDATA", None);
    push_env_dir(&mut dirs, "APPDATA", None);

    push_env_dir(&mut dirs, "SystemRoot", Some("System32"));
    push_env_dir(&mut dirs, "SystemRoot", None);

    // PATH 目录是系统默认可执行搜索路径的一部分，补充兜底
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            push_unique_dir(&mut dirs, dir);
        }
    }

    // 目录列表可能多达几十项、单行上千字符，只在 TRACE 展开；DEBUG 仅给数量
    log::debug!("程序自动匹配候选目录: {} 个", dirs.len());
    log::trace!("程序自动匹配候选目录明细: {:?}", dirs);

    dirs
}

/// 由 SystemDrive 环境变量构造 Users 根目录。
///
/// SystemDrive 的标准值形如 `"C:"`（**不带**根分隔符）。Windows 上 `C:foo` 是
/// 盘符相对路径（相对该盘的进程当前目录，服务中即 `C:\Windows\System32\foo`），
/// 并非 `C:\foo`；因此必须补一个分隔符得到 `C:\Users`，否则枚举 Users 目录会
/// 静默失败（Local System 服务下曾因此找不到其他登录用户安装的程序）。
fn users_root_from_system_drive(system_drive: &str) -> PathBuf {
    if system_drive.ends_with('\\') || system_drive.ends_with('/') {
        PathBuf::from(system_drive).join("Users")
    } else {
        PathBuf::from(format!("{system_drive}\\Users"))
    }
}

/// 枚举 `Users 根目录\*\AppData\Local\Programs`，将存在的用户级程序目录去重加入。
/// 抽成独立函数并显式传入 users 根目录，便于用临时目录编写确定性单元测试。
fn push_user_program_dirs(dirs: &mut Vec<PathBuf>, users_root: &Path) {
    let Ok(entries) = std::fs::read_dir(users_root) else {
        // 用户目录不存在或无权列出（如普通用户枚举其他用户配置文件）：直接跳过
        return;
    };

    for entry in entries.flatten() {
        let programs = entry.path().join("AppData").join("Local").join("Programs");
        push_unique_dir(dirs, programs);
    }
}

/// 读取环境变量指向的目录（可拼接下级子目录），存在则去重加入
fn push_env_dir(dirs: &mut Vec<PathBuf>, env_key: &str, sub_dir: Option<&str>) {
    if let Ok(value) = std::env::var(env_key) {
        let dir = match sub_dir {
            Some(sub) => PathBuf::from(value).join(sub),
            None => PathBuf::from(value),
        };
        push_unique_dir(dirs, dir);
    }
}

/// 目录去重追加：不存在的目录跳过；路径按小写比较，避免环境变量重复指向同一目录
fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dir.is_dir() {
        return;
    }
    let key = dir.to_string_lossy().to_lowercase();
    if !dirs
        .iter()
        .any(|existing| existing.to_string_lossy().to_lowercase() == key)
    {
        dirs.push(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 创建进程级唯一的临时目录（避免并行测试相互干扰）
    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rust_task_pathres_{}_{}_{}",
            tag,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 在指定路径创建空文件（自动创建父目录）
    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"").unwrap();
    }

    /// 用临时目录构造搜索基准
    fn bases<'a>(
        cwd: &'a Path,
        working_dir: Option<&'a Path>,
        system_dirs: &'a [PathBuf],
        pathext: &'a [String],
    ) -> SearchBases<'a> {
        SearchBases {
            cwd,
            working_dir,
            system_dirs,
            pathext,
        }
    }

    fn test_pathext() -> Vec<String> {
        vec![
            ".com".to_string(),
            ".exe".to_string(),
            ".bat".to_string(),
            ".cmd".to_string(),
        ]
    }

    #[test]
    fn test_exe_dir_is_existing_absolute_directory() {
        let dir = exe_dir().expect("测试进程应能取到 exe 目录");
        assert!(dir.is_absolute(), "exe 目录应为绝对路径: {}", dir.display());
        assert!(dir.is_dir(), "exe 目录应实际存在: {}", dir.display());
    }

    #[test]
    fn test_resolve_absolute_path_literal() {
        // 绝对路径存在：原样命中，返回规范化前的原路径
        let dir = unique_temp_dir("abs");
        let exe = dir.join("app.exe");
        touch(&exe);

        let system_dirs: Vec<PathBuf> = vec![];
        let result = resolve_with_bases(
            &exe.to_string_lossy(),
            &bases(&dir, None, &system_dirs, &test_pathext()),
        )
        .unwrap();
        assert_eq!(result.source, ProgramSource::Literal);
        assert_eq!(result.path, exe);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_resolve_absolute_missing_returns_none() {
        // 绝对路径不存在：直接判定未找到，不再搜索其他目录
        let cwd = unique_temp_dir("abs_missing_cwd");
        let wd = unique_temp_dir("abs_missing_wd");
        let missing = cwd.join("definitely_missing_xyz.exe");
        let system_dirs: Vec<PathBuf> = vec![];

        let result = resolve_with_bases(
            &missing.to_string_lossy(),
            &bases(&cwd, Some(&wd), &system_dirs, &test_pathext()),
        );
        assert!(result.is_none());

        std::fs::remove_dir_all(&cwd).ok();
        std::fs::remove_dir_all(&wd).ok();
    }

    #[test]
    fn test_resolve_relative_in_cwd_literal() {
        // 相对路径相对进程当前目录即存在：原样命中，保留原始相对路径字符串
        let cwd = unique_temp_dir("cwd_literal");
        touch(&cwd.join("tools").join("app.exe"));
        let system_dirs: Vec<PathBuf> = vec![];

        let result = resolve_with_bases(
            r"tools\app.exe",
            &bases(&cwd, None, &system_dirs, &test_pathext()),
        )
        .unwrap();
        assert_eq!(result.source, ProgramSource::Literal);
        assert_eq!(result.path, PathBuf::from(r"tools\app.exe"));

        std::fs::remove_dir_all(&cwd).ok();
    }

    #[test]
    fn test_resolve_working_dir_precedes_system_dir() {
        // working_dir 与系统目录同时存在目标：working_dir 优先
        let cwd = unique_temp_dir("prec_cwd");
        let wd = unique_temp_dir("prec_wd");
        let sys = unique_temp_dir("prec_sys");
        touch(&wd.join("sub").join("app.exe"));
        touch(&sys.join("sub").join("app.exe"));
        let system_dirs = vec![sys.clone()];

        let result = resolve_with_bases(
            r"sub\app.exe",
            &bases(&cwd, Some(&wd), &system_dirs, &test_pathext()),
        )
        .unwrap();
        assert_eq!(result.source, ProgramSource::WorkingDir);
        assert_eq!(result.path, wd.join("sub").join("app.exe"));

        std::fs::remove_dir_all(&cwd).ok();
        std::fs::remove_dir_all(&wd).ok();
        std::fs::remove_dir_all(&sys).ok();
    }

    #[test]
    fn test_resolve_in_system_dir() {
        // 原样与 working_dir 均未命中：在系统默认程序目录中命中
        let cwd = unique_temp_dir("sys_cwd");
        let wd = unique_temp_dir("sys_wd");
        let program_files = unique_temp_dir("sys_pf");
        touch(&program_files.join("7-Zip").join("7z.exe"));
        let system_dirs = vec![program_files.clone()];

        let result = resolve_with_bases(
            r"7-Zip\7z.exe",
            &bases(&cwd, Some(&wd), &system_dirs, &test_pathext()),
        )
        .unwrap();
        assert_eq!(result.source, ProgramSource::SystemDir);
        assert_eq!(result.path, program_files.join("7-Zip").join("7z.exe"));

        std::fs::remove_dir_all(&cwd).ok();
        std::fs::remove_dir_all(&wd).ok();
        std::fs::remove_dir_all(&program_files).ok();
    }

    #[test]
    fn test_resolve_system_dir_order() {
        // 多个系统目录都命中时，取列表中靠前的目录（模拟 ProgramFiles 优先于 PATH）
        let cwd = unique_temp_dir("order_cwd");
        let first = unique_temp_dir("order_first");
        let second = unique_temp_dir("order_second");
        touch(&first.join("vendor").join("tool.exe"));
        touch(&second.join("vendor").join("tool.exe"));
        let system_dirs = vec![first.clone(), second.clone()];

        let result = resolve_with_bases(
            r"vendor\tool.exe",
            &bases(&cwd, None, &system_dirs, &test_pathext()),
        )
        .unwrap();
        assert_eq!(result.source, ProgramSource::SystemDir);
        assert_eq!(result.path, first.join("vendor").join("tool.exe"));

        std::fs::remove_dir_all(&cwd).ok();
        std::fs::remove_dir_all(&first).ok();
        std::fs::remove_dir_all(&second).ok();
    }

    #[test]
    fn test_resolve_pathext_completion() {
        // 文件名无扩展名时按 PATHEXT 补全：mytool -> mytool.exe
        let wd = unique_temp_dir("pathext_wd");
        touch(&wd.join("mytool.exe"));
        let cwd = unique_temp_dir("pathext_cwd");
        let system_dirs: Vec<PathBuf> = vec![];

        let result = resolve_with_bases(
            "mytool",
            &bases(&cwd, Some(&wd), &system_dirs, &test_pathext()),
        )
        .unwrap();
        assert_eq!(result.source, ProgramSource::WorkingDir);
        assert_eq!(result.path, wd.join("mytool.exe"));

        std::fs::remove_dir_all(&cwd).ok();
        std::fs::remove_dir_all(&wd).ok();
    }

    #[test]
    fn test_resolve_pathext_respects_order() {
        // 多种扩展名同时存在时，严格按 PATHEXT 顺序取第一个（显式让 .com 排在最前）
        let wd = unique_temp_dir("pathext_order_wd");
        touch(&wd.join("tool.com"));
        touch(&wd.join("tool.exe"));
        let cwd = unique_temp_dir("pathext_order_cwd");
        let system_dirs: Vec<PathBuf> = vec![];
        // 模拟真实 Windows PATHEXT：.COM 在 .EXE 之前
        let pathext = vec![".com".to_string(), ".exe".to_string()];

        let result =
            resolve_with_bases("tool", &bases(&cwd, Some(&wd), &system_dirs, &pathext)).unwrap();
        assert_eq!(result.path, wd.join("tool.com"));

        // 调换顺序后应取 .exe
        let pathext_reversed = vec![".exe".to_string(), ".com".to_string()];
        let result = resolve_with_bases(
            "tool",
            &bases(&cwd, Some(&wd), &system_dirs, &pathext_reversed),
        )
        .unwrap();
        assert_eq!(result.path, wd.join("tool.exe"));

        std::fs::remove_dir_all(&cwd).ok();
        std::fs::remove_dir_all(&wd).ok();
    }

    #[test]
    fn test_resolve_explicit_extension_not_replaced() {
        // 已显式给出扩展名时不做替换：只有 app.exe，查询 app.com 应失败
        let wd = unique_temp_dir("ext_wd");
        touch(&wd.join("app.exe"));
        let cwd = unique_temp_dir("ext_cwd");
        let system_dirs: Vec<PathBuf> = vec![];

        let result = resolve_with_bases(
            "app.com",
            &bases(&cwd, Some(&wd), &system_dirs, &test_pathext()),
        );
        assert!(result.is_none());

        std::fs::remove_dir_all(&cwd).ok();
        std::fs::remove_dir_all(&wd).ok();
    }

    #[test]
    fn test_resolve_no_match_returns_none() {
        // 所有位置都不存在：返回 None，由调用方保留原值交给系统兜底
        let cwd = unique_temp_dir("none_cwd");
        let wd = unique_temp_dir("none_wd");
        let sys = unique_temp_dir("none_sys");
        let system_dirs = vec![sys.clone()];

        let result = resolve_with_bases(
            r"vendor\missing.exe",
            &bases(&cwd, Some(&wd), &system_dirs, &test_pathext()),
        );
        assert!(result.is_none());

        std::fs::remove_dir_all(&cwd).ok();
        std::fs::remove_dir_all(&wd).ok();
        std::fs::remove_dir_all(&sys).ok();
    }

    #[test]
    fn test_collect_system_dirs_contains_known_windows_dirs() {
        // Windows 环境下至少应收集到 System32 目录（CI 使用 windows runner）
        let dirs = collect_system_dirs();
        let system32 = std::env::var("SystemRoot")
            .map(|root| PathBuf::from(root).join("System32"))
            .unwrap();
        assert!(
            dirs.iter()
                .any(|d| d.to_string_lossy().to_lowercase()
                    == system32.to_string_lossy().to_lowercase()),
            "系统目录列表应包含 System32: {:?}",
            dirs
        );
    }

    #[test]
    fn test_collect_system_dirs_contains_localappdata_programs() {
        // 仅当本机确实存在 %LOCALAPPDATA%\Programs 时断言（全新机器/CI 可能不存在，避免脆弱测试）
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let programs = PathBuf::from(local).join("Programs");
            if programs.is_dir() {
                let dirs = collect_system_dirs();
                assert!(
                    dirs.iter().any(|d| d.to_string_lossy().to_lowercase()
                        == programs.to_string_lossy().to_lowercase()),
                    "系统目录列表应包含 %LOCALAPPDATA%\\Programs: {:?}",
                    dirs
                );
            }
        }
    }

    #[test]
    fn test_push_user_program_dirs_enumerates_profiles() {
        // 构造模拟的 Users 目录：
        // alice/bob 有 AppData\Local\Programs；charlie 没有；david 是文件（不是用户目录）
        let root = unique_temp_dir("users_root");
        let alice_programs = root
            .join("alice")
            .join("AppData")
            .join("Local")
            .join("Programs");
        let bob_programs = root
            .join("bob")
            .join("AppData")
            .join("Local")
            .join("Programs");
        std::fs::create_dir_all(&alice_programs).unwrap();
        std::fs::create_dir_all(&bob_programs).unwrap();
        std::fs::create_dir_all(root.join("charlie")).unwrap();
        std::fs::write(root.join("david"), b"").unwrap();

        let mut dirs: Vec<PathBuf> = Vec::new();
        push_user_program_dirs(&mut dirs, &root);

        assert_eq!(dirs.len(), 2, "只应收集 alice/bob 两个 Programs 目录");
        assert!(dirs.contains(&alice_programs));
        assert!(dirs.contains(&bob_programs));

        // 再次枚举：已存在的目录去重，不重复追加
        push_user_program_dirs(&mut dirs, &root);
        assert_eq!(dirs.len(), 2);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn test_push_user_program_dirs_missing_root_is_noop() {
        // Users 根目录不存在（或无权列出）：静默跳过，不 panic
        let root = unique_temp_dir("users_missing");
        let missing = root.join("definitely_missing_users_xyz");
        let mut dirs: Vec<PathBuf> = Vec::new();
        push_user_program_dirs(&mut dirs, &missing);
        assert!(dirs.is_empty());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn test_users_root_from_system_drive() {
        // 回归：SystemDrive 标准值 "C:" 不带分隔符，直接 join 会得到盘符相对路径
        // "C:Users"（服务中解析为 C:\Windows\System32\Users），必须补成分隔符
        assert_eq!(
            users_root_from_system_drive("C:"),
            PathBuf::from(r"C:\Users")
        );
        // 已带尾部分隔符时不重复添加
        assert_eq!(
            users_root_from_system_drive(r"C:\"),
            PathBuf::from(r"C:\Users")
        );
        assert_eq!(
            users_root_from_system_drive("C:/"),
            PathBuf::from(r"C:/Users")
        );
    }

    #[test]
    fn test_resolve_per_user_program_path_with_spaces() {
        // 复现用户场景：程序装在用户级 Programs 目录、路径含空格
        // （%LOCALAPPDATA%\Programs\TRAE SOLO CN\TRAE SOLO CN.exe）
        let cwd = unique_temp_dir("userprog_cwd");
        let programs = unique_temp_dir("userprog_programs");
        let exe = programs.join("TRAE SOLO CN").join("TRAE SOLO CN.exe");
        touch(&exe);
        let system_dirs = vec![programs.clone()];

        let result = resolve_with_bases(
            r"TRAE SOLO CN\TRAE SOLO CN.exe",
            &bases(&cwd, None, &system_dirs, &test_pathext()),
        )
        .unwrap();
        assert_eq!(result.source, ProgramSource::SystemDir);
        assert_eq!(result.path, exe);

        std::fs::remove_dir_all(&cwd).ok();
        std::fs::remove_dir_all(&programs).ok();
    }

    #[test]
    fn test_public_resolve_real_per_user_program() {
        // 公共入口真机回归：TRAE SOLO CN 装在 %LOCALAPPDATA%\Programs 下时必须能解析到。
        // 该文件不存在的机器（如 CI）上不做断言，保证测试可移植。
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let exe = PathBuf::from(local)
                .join("Programs")
                .join("TRAE SOLO CN")
                .join("TRAE SOLO CN.exe");
            if exe.is_file() {
                let result = resolve_program(r"TRAE SOLO CN\TRAE SOLO CN.exe", None)
                    .expect("用户级 Programs 目录下的程序应被自动匹配");
                assert_eq!(result.source, ProgramSource::SystemDir);
                assert_eq!(
                    result.path.to_string_lossy().to_lowercase(),
                    exe.to_string_lossy().to_lowercase()
                );
            }
        }
    }

    #[test]
    fn test_push_unique_dir_dedup_and_skip_missing() {
        let dir = unique_temp_dir("dedup");
        let mut dirs = vec![dir.clone()];

        // 已存在（大小写不同）：去重
        push_unique_dir(
            &mut dirs,
            PathBuf::from(dir.to_string_lossy().to_uppercase()),
        );
        assert_eq!(dirs.len(), 1);

        // 不存在的目录：跳过
        push_unique_dir(&mut dirs, dir.join("definitely_missing_xyz"));
        assert_eq!(dirs.len(), 1);

        // 新存在目录：加入
        let other = unique_temp_dir("dedup_other");
        push_unique_dir(&mut dirs, other.clone());
        assert_eq!(dirs.len(), 2);

        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&other).ok();
    }

    #[test]
    fn test_public_resolve_system_command() {
        // 公共入口：纯命令名 ping 应能在 System32/PATH 中解析到 ping.exe
        // （Windows 标配命令，CI 与本机均存在）
        let result = resolve_program("ping", None);
        assert!(result.is_some(), "ping 应可通过系统目录解析");
        let resolved = result.unwrap();
        assert_eq!(
            resolved
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_lowercase(),
            "ping.exe"
        );
    }

    #[test]
    fn test_program_source_label() {
        assert_eq!(ProgramSource::Literal.label(), "原样路径");
        assert_eq!(ProgramSource::WorkingDir.label(), "工作目录");
        assert_eq!(ProgramSource::SystemDir.label(), "系统默认程序目录");
    }

    /// 构造一条缓存条目，`age` 表示「插入时刻距今多久」
    fn cache_entry(result: Option<ResolvedProgram>, age: Duration) -> CacheEntry {
        CacheEntry {
            result,
            // Instant 只能往前推，不能直接给一个过去的时刻
            inserted: Instant::now().checked_sub(age).unwrap_or_else(Instant::now),
        }
    }

    #[test]
    fn test_cache_entry_expires_after_ttl() {
        let now = Instant::now();
        assert!(is_fresh(&cache_entry(None, Duration::from_secs(1)), now));
        assert!(!is_fresh(
            &cache_entry(None, CACHE_TTL + Duration::from_secs(1)),
            now
        ));
    }

    #[test]
    fn test_cache_caches_negative_result() {
        // 「确认找不到」是最贵的结论（要扫完所有候选目录），必须同样被缓存
        let key = ("rust_task_cache_probe_missing".to_string(), None);
        assert_eq!(cache_lookup(&key), None, "初始状态应无缓存");

        cache_store(key.clone(), None);
        assert_eq!(
            cache_lookup(&key),
            Some(None),
            "未命中（None）也要缓存：否则每次执行都重扫一遍全部候选目录"
        );
    }

    #[test]
    fn test_cache_round_trips_positive_result() {
        let hit = ResolvedProgram {
            path: PathBuf::from(r"C:\tools\app.exe"),
            source: ProgramSource::SystemDir,
        };
        let key = ("app".to_string(), Some(r"C:\tools".to_string()));

        cache_store(key.clone(), Some(hit.clone()));
        assert_eq!(cache_lookup(&key), Some(Some(hit)));
    }

    #[test]
    fn test_make_room_purges_expired_entries_first() {
        // 过期项优先清掉，而不是去淘汰仍然有效的条目
        let mut map: HashMap<CacheKey, CacheEntry> = HashMap::new();
        map.insert(
            ("expired".to_string(), None),
            cache_entry(None, CACHE_TTL + Duration::from_secs(30)),
        );
        map.insert(
            ("fresh".to_string(), None),
            cache_entry(None, Duration::from_secs(1)),
        );

        make_room(&mut map, Instant::now());
        assert!(!map.contains_key(&("expired".to_string(), None)));
        assert!(map.contains_key(&("fresh".to_string(), None)));
    }

    #[test]
    fn test_make_room_evicts_oldest_when_all_fresh() {
        let mut map: HashMap<CacheKey, CacheEntry> = HashMap::new();
        for i in 0..CACHE_CAPACITY {
            // i 越小 → 年龄越大 → 插入越早
            let age = Duration::from_millis(1 + (CACHE_CAPACITY - i) as u64);
            map.insert((format!("k{i}"), None), cache_entry(None, age));
        }
        assert_eq!(map.len(), CACHE_CAPACITY);

        make_room(&mut map, Instant::now());
        assert_eq!(
            map.len(),
            CACHE_CAPACITY - 1,
            "全部新鲜时应恰好腾出一个位置"
        );
        assert!(
            !map.contains_key(&("k0".to_string(), None)),
            "应淘汰最早插入的那条，而不是随机一条"
        );
    }
}
