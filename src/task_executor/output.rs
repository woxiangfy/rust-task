//! 进程输出处理：Windows 控制台输出解码（UTF-8 优先、GBK 回退）与退出结果落日志，
//! 以及 `debug = true` 时的输出重定向文件管理。

use crate::logger::TaskLogger;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::process::kill_process_by_name_filtered;

/// 调试模式下回读文件的最大字节数（只取末尾，足够覆盖错误堆栈）。
pub(super) const DEBUG_TAIL_BYTES: usize = 64 * 1024;

/// 写进单行日志的错误摘要上限（字符）。完整内容在 debug 输出文件里，
/// 不能让一行 ERROR 被 64 KiB 的 stderr 撑爆。
const MAX_ERROR_DETAIL_CHARS: usize = 1024;

/// 文件名清洗后的最大字符数：任务名 + 操作名 + 时间戳叠加后仍要留在 MAX_PATH 之内。
const MAX_NAME_CHARS: usize = 80;

/// 一次执行的调试输出目标文件。
pub(super) struct DebugPaths {
    pub stdout: PathBuf,
    pub stderr: PathBuf,
}

/// 同一操作被并行派发时毫秒时间戳可能相同，必须再叠一个进程内自增序号，
/// 否则两个子进程会写进同一个文件，输出互相覆盖/交错。
fn debug_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 生成调试输出路径并创建目录：
/// `<日志目录>/debug/<任务>/<操作名>-<时间戳>-<序号>.{out,err}.log`。
pub(super) fn prepare_debug_paths(
    log_dir: &str,
    task_name: &str,
    action_name: &str,
) -> anyhow::Result<DebugPaths> {
    let stamp = jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M%S-%3f");
    let base = format!(
        "{}-{}-{}",
        sanitize_filename(action_name),
        stamp,
        debug_seq()
    );
    let dir = Path::new(log_dir)
        .join("debug")
        .join(sanitize_filename(task_name));
    std::fs::create_dir_all(&dir)?;
    let paths = DebugPaths {
        stdout: dir.join(format!("{}.out.log", base)),
        stderr: dir.join(format!("{}.err.log", base)),
    };

    // 预先建出两个空文件：保证「日志里出现了路径」就一定能找到该文件，
    // 哪怕进程启动失败或超时被杀——那时看到的应是空文件/部分内容，而不是"文件不存在"。
    // 默认用户路径随后还会 File::create 截断一次，幂等。
    for path in [&paths.stdout, &paths.stderr] {
        std::fs::File::create(path)?;
    }

    Ok(paths)
}

/// 文件名清洗：替换 Windows 非法字符与控制字符，避免任务名里的 `\` `/` `:` 破坏路径；
/// 并按 [`MAX_NAME_CHARS`] 截断，防止长名字把全路径顶出 MAX_PATH。
fn sanitize_filename(name: &str) -> String {
    const ILLEGAL: &[char] = &['\\', '/', ':', '*', '?', '"', '<', '>', '|'];
    let cleaned: String = name
        .chars()
        .take(MAX_NAME_CHARS)
        .map(|c| {
            if c.is_control() || ILLEGAL.contains(&c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.').to_string();
    if trimmed.is_empty() {
        "unnamed".to_string()
    } else {
        trimmed
    }
}

/// 取文本末尾最多 `max_chars` 个字符（按字符而非字节，多字节文本不会被切碎），
/// 发生截断时以 `…` 开头标记。
fn tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let tail: String = text.chars().skip(total - max_chars).collect();
    format!("…{}", tail)
}

/// 读取文件末尾最多 `max_bytes` 字节；发生截断时丢弃首个（可能不完整的）行，
/// 避免从多字节字符中间切开导致后续解码错乱。
pub(super) fn read_tail(path: &Path, max_bytes: usize) -> Vec<u8> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    // 32 位目标上 u64 → usize 会回绕，先夹紧再算偏移，避免 seek 到错误位置
    let len = usize::try_from(len).unwrap_or(usize::MAX);
    let skip = len.saturating_sub(max_bytes);
    if skip > 0 && file.seek(SeekFrom::Start(skip as u64)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    if skip > 0 {
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            buf.drain(..=pos);
        }
    }
    buf
}

/// 把已采集到的输出写入调试文件（run_as 路径在内存里已持有输出，直接落盘）。
pub(super) fn write_debug(paths: &DebugPaths, stdout: &[u8], stderr: &[u8]) {
    for (path, bytes) in [(&paths.stdout, stdout), (&paths.stderr, stderr)] {
        if let Err(e) = std::fs::write(path, bytes) {
            log::warn!("写入调试输出文件失败 {}: {}", path.display(), e);
        }
    }
}

/// 等待进程退出；`debug` 模式下输出已被重定向到文件（不是管道），
/// 这里把文件末尾回读进 `Output`，让下游的退出码/错误摘要逻辑照常工作。
pub(super) async fn wait_capturing_tail(
    child: tokio::process::Child,
    debug_paths: Option<&DebugPaths>,
) -> anyhow::Result<std::process::Output> {
    let mut output = super::process::wait_for_output(child).await?;
    if let Some(paths) = debug_paths {
        output.stdout = read_tail(&paths.stdout, DEBUG_TAIL_BYTES);
        output.stderr = read_tail(&paths.stderr, DEBUG_TAIL_BYTES);
    }
    Ok(output)
}

/// 解码 Windows 进程控制台输出
///
/// 优先按 UTF-8 解码；失败时回退 GBK（中文 Windows 默认控制台编码）。
/// 这样既能正确处理 UTF-8 输出的程序，也能正确显示 GBK 输出的中文程序。
pub(super) fn decode_windows_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    let (decoded, _, _) = encoding_rs::GBK.decode(bytes);
    decoded.into_owned()
}

// 该函数参数较多，均为处理进程输出所需（含任务名、程序名、预存PID、耗时等），故放宽 lint
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_process_output(
    output: anyhow::Result<std::process::Output>,
    task_name: &str,
    action_display_name: &str,
    program_name: &str,
    action_path: &str,
    existing_pids: &[u32],
    duration: u64,
    logger: &TaskLogger,
) -> anyhow::Result<()> {
    match output {
        Ok(output) => {
            let exit_code = output.status.code().unwrap_or(1) as u32;
            let stdout = decode_windows_output(&output.stdout);
            let stderr = decode_windows_output(&output.stderr);

            let success = exit_code == 0;
            let output_str = if stdout.is_empty() && stderr.is_empty() {
                None
            } else {
                let combined = format!("{}{}", stdout, stderr);
                let trimmed = combined.trim();
                Some(trimmed.to_string())
            };
            logger.log_action_end(
                task_name,
                action_display_name,
                success,
                output_str.as_deref(),
            );

            if !success {
                // 只终止本次任务启动后新增的同名进程，避免误杀系统中预存的同名进程
                log::warn!("进程退出但失败，尝试终止新增进程树: {}", program_name);
                kill_process_by_name_filtered(program_name, existing_pids).await;

                let err_msg = if !stderr.is_empty() {
                    // 只把末尾一小段写进单行日志：完整内容在 debug 输出文件里，
                    // 64 KiB 的 stderr 整段塞进一行会让日志不可读、也撑大文件
                    tail_chars(stderr.trim(), MAX_ERROR_DETAIL_CHARS)
                } else {
                    format!("进程退出码: {}", exit_code)
                };
                return Err(anyhow::anyhow!("程序执行失败: {}", err_msg));
            }

            log::debug!(
                "操作执行完成 - 任务: {}, 程序: {}, 耗时: {}秒",
                task_name,
                action_path,
                duration
            );
            Ok(())
        }
        Err(e) => {
            log::warn!("进程执行出错，尝试终止新增进程树: {}", program_name);
            kill_process_by_name_filtered(program_name, existing_pids).await;
            logger.log_action_end(task_name, action_display_name, false, Some(&e.to_string()));
            Err(anyhow::anyhow!("程序执行错误: {}", e))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_windows_output_utf8() {
        // 合法 UTF-8 直接原样返回（不经过 GBK 转码）
        let text = "hello 中文";
        assert_eq!(decode_windows_output(text.as_bytes()), text);
        assert_eq!(decode_windows_output(b""), "");
    }

    #[test]
    fn test_decode_windows_output_gbk_fallback() {
        // GBK 编码的字节流（如中文 Windows 控制台输出）能正确解码
        let original = "中文测试输出";
        let (gbk_bytes, _, _) = encoding_rs::GBK.encode(original);
        let decoded = decode_windows_output(&gbk_bytes);
        assert_eq!(decoded, original);
    }

    /// 任务名/程序名里的路径分隔符、冒号等非法字符必须被替换，否则会创建出错误路径
    #[test]
    fn test_debug_paths_sanitize_illegal_chars() {
        let dir = std::env::temp_dir().join(format!(
            "rust_task_dbg_paths_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let base = dir.to_string_lossy().to_string();
        let paths = prepare_debug_paths(&base, "夜间:备份/任务", r"C:\tools\x.exe").unwrap();

        let name = paths
            .stdout
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(
            !name.contains(':') && !name.contains('\\'),
            "文件名未清洗: {name}"
        );
        // 任务名作为目录名保留一层，且非法字符被替换
        let task_dir = paths.stdout.parent().unwrap().file_name().unwrap();
        assert_eq!(task_dir.to_string_lossy(), "夜间_备份_任务");
        assert!(paths.stdout.to_string_lossy().ends_with(".out.log"));
        assert!(paths.stderr.to_string_lossy().ends_with(".err.log"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 尾部回读：超出上限时只保留末尾，并丢弃被切开的半行，避免解码出乱码
    #[test]
    fn test_read_tail_drops_partial_first_line() {
        let path = std::env::temp_dir().join(format!(
            "rust_task_tail_{}_{}.log",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, b"aaa\nbbb\nccc\n").unwrap();

        // 上限小于文件：截断后首行不完整，应整行丢弃
        assert_eq!(read_tail(&path, 7), b"ccc\n");
        // 上限大于文件：原样返回
        assert_eq!(read_tail(&path, 100), b"aaa\nbbb\nccc\n");
        // 文件不存在：空，不 panic
        assert!(read_tail(&path.with_extension("missing"), 10).is_empty());

        let _ = std::fs::remove_file(&path);
    }

    /// 回归：并行派发同一操作时毫秒时间戳会重复，路径仍必须两两不同
    #[test]
    fn test_debug_paths_are_unique_under_same_millisecond() {
        let dir = std::env::temp_dir().join(format!(
            "rust_task_dbg_uniq_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let base = dir.to_string_lossy().to_string();

        let mut seen = std::collections::HashSet::new();
        for _ in 0..100 {
            let paths = prepare_debug_paths(&base, "t", "same.exe").unwrap();
            assert!(
                seen.insert(paths.stdout.clone()),
                "同一毫秒内生成的路径重复: {:?}",
                paths.stdout
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 错误摘要按字符截断（不切碎多字节），且保留的是末尾而非开头
    #[test]
    fn test_tail_chars_keeps_tail_by_char() {
        assert_eq!(tail_chars("short", 100), "short");
        let text = "开头".to_string() + &"x".repeat(20) + "结尾";
        let out = tail_chars(&text, 4);
        assert!(out.starts_with('…'), "截断应带省略标记: {out}");
        assert!(out.ends_with("结尾"), "应保留末尾: {out}");
        assert_eq!(out.chars().count(), 5, "省略号 + 4 个字符: {out}");
    }
}
