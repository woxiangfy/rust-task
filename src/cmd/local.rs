//! `validate` / `info` / `list` / `user encrypt` 的实现与终端输出。

use anyhow::Result;

use crate::config::{CredentialSource, ExecutionMode, MissedRunPolicy, TaskConfig};

pub(crate) fn validate_config(config_path: &str, verify_credentials: bool) -> Result<()> {
    log::info!("验证配置文件: {}", config_path);

    let config = TaskConfig::from_file(config_path)?;

    let outcome = if verify_credentials {
        config.validate_with_credentials(&crate::path_resolver::SystemPathEnv)
    } else {
        config.validate(&crate::path_resolver::SystemPathEnv)
    };

    match outcome {
        Ok(_) => {
            log::info!(
                "配置验证通过，任务总数: {}, 已启用任务: {}",
                config.task_count(),
                config.enabled_task_count()
            );
            println!("✅ 配置验证通过");
            println!("   任务总数: {}", config.task_count());
            println!("   已启用任务: {}", config.enabled_task_count());
            if verify_credentials {
                println!("   凭据校验: 已真实登录验证（每个用户一次）");
            } else {
                // 必须显式提示：否则使用者会以为「验证通过」等于「口令也没问题」，
                // 而这正是默认不登录的语义变化最容易造成误解的地方
                println!("   凭据校验: 未验证（默认不登录；需要时加 --verify-credentials）");
                print_credential_hints(&config);
            }
            Ok(())
        }
        Err(e) => {
            log::error!("配置验证失败: {}", e);
            println!("❌ 配置验证失败: {}", e);
            Err(anyhow::anyhow!("配置验证失败: {}", e))
        }
    }
}

/// 列出各用户的口令来源，让使用者一眼看出「这个用户用的是明文还是密文」。
///
/// 不打印任何口令内容（含密文），只报来源与用户名——`validate` 的输出常被贴进工单。
fn print_credential_hints(config: &TaskConfig) {
    if config.users.is_empty() {
        return;
    }
    for (key, user) in &config.users {
        let source = match user.credential_source() {
            CredentialSource::Plaintext => "明文 password",
            CredentialSource::Encrypted => "DPAPI 密文 password_encrypted（未解密，执行时才解）",
            // 这两类已在结构校验阶段报错，此分支只为穷尽匹配
            CredentialSource::Missing => "未配置",
            CredentialSource::Ambiguous => "明文 + 密文同时存在",
        };
        println!(
            "     - {} ({}\\{}): {}",
            key, user.domain, user.username, source
        );
    }
}

/// `user encrypt`：从标准输入读口令，输出 DPAPI 密文（base64）。
///
/// stdout **只有密文一行**，便于 `| clip` 或重定向；所有提示走 stderr。
pub(crate) fn encrypt_password() -> Result<()> {
    use std::io::Read;

    let mut raw = String::new();
    std::io::stdin()
        .read_to_string(&mut raw)
        .map_err(|e| anyhow::anyhow!("读取标准输入失败: {}", e))?;

    // 只去掉行尾换行：口令本身可能含空格，不能整体 trim
    let password = strip_line_ending(&raw);
    if password.is_empty() {
        anyhow::bail!("未从标准输入读到口令（用法: echo -n '口令' | rust-task user encrypt）");
    }

    let cipher = crate::win32::dpapi::protect_to_base64(password)?;

    println!("{}", cipher);
    eprintln!();
    eprintln!("把上面这行写进配置（删除该用户的 password 行）：");
    eprintln!("  password_encrypted = \"{}\"", cipher);
    eprintln!("密文绑定本机，换机器/重装系统后需重新生成。");
    Ok(())
}

/// 超时时间的显示文案：`0` 的语义是「无限制」，直接印成「0秒」会读成「立刻超时」。
fn timeout_label(secs: u64) -> String {
    if secs == 0 {
        "无限制".to_string()
    } else {
        format!("{}秒", secs)
    }
}

pub(crate) fn show_task_info(config_path: &str) -> Result<()> {
    log::info!("显示任务信息: {}", config_path);

    let config = TaskConfig::from_file(config_path)?;

    println!("任务配置信息:");
    println!("────────────────────────────────────────");
    println!("任务总数: {}", config.task_count());
    println!("已启用任务: {}", config.enabled_task_count());
    println!(
        "开机判定窗口: {} 秒（程序启动时距系统开机不超过该值才参与 boot_delay_secs 触发）",
        config.boot_window_secs
    );
    // cron 按配置时区的墙钟触发，日志时间戳按系统本地时间：两者不一致时
    // （如 timezone="utc" 但机器在东八区）会看到「18:00 触发了 10:00 的任务」，
    // 必须在这里点明，否则只能靠翻 README 猜
    println!(
        "时区: {}（cron 按此时区的墙钟触发；日志时间戳仍是系统本地时间）",
        crate::time::TimezoneProvider::new(config.timezone.clone()).name()
    );
    // 轮换参数是「改完不知道该去哪儿看」的典型：不列出来，用户只能翻 README 才知道
    // 配置里写的 10MB/10 份到底有没有生效
    println!(
        "日志轮换: 单文件 {} MB，保留 {} 个归档（目录 {}）",
        config.log.max_file_size_mb, config.log.keep_files, config.log.directory
    );
    println!(
        "日志格式: {}（{}）",
        match config.log.format {
            crate::config::LogFormat::Text => "text",
            crate::config::LogFormat::Json => "json",
        },
        if config.log.format == crate::config::LogFormat::Json {
            "每行一个 JSON 对象，供采集器解析"
        } else {
            "时间戳 + 级别 + 消息，人读"
        }
    );
    println!(
        "事件日志通道: {}",
        match config.log.event_log {
            crate::config::EventLogChannel::Off => "关闭（服务形态下 WARN/ERROR 只在文件日志里）",
            crate::config::EventLogChannel::Error => "仅 ERROR 写入 Windows 事件日志",
            crate::config::EventLogChannel::Warn => "WARN 及以上写入 Windows 事件日志",
            crate::config::EventLogChannel::Info =>
                "INFO 及以上写入 Windows 事件日志（高频任务慎用）",
        }
    );
    println!("────────────────────────────────────────");

    for task in config.tasks.values() {
        println!("\n任务: {}", task.name);
        if let Some(desc) = &task.description {
            println!("  描述: {}", desc);
        }
        println!(
            "  状态: {}",
            if task.enabled {
                "✅ 已启用"
            } else {
                "❌ 已禁用"
            }
        );
        let mode_label = if task.execution_mode == ExecutionMode::Parallel {
            "并行"
        } else {
            "串行"
        };
        // 间隔只对串行 + 多操作有意义，其余情况不打印，避免误导
        let interval_note = if task.execution_mode == ExecutionMode::Sequential
            && task.sequential_interval_secs > 0
            && task.actions.len() > 1
        {
            format!("（相邻操作间隔 {} 秒）", task.sequential_interval_secs)
        } else {
            String::new()
        };
        println!("  执行模式: {}{}", mode_label, interval_note);
        println!("  全局超时: {}", timeout_label(task.timeout_secs));
        // 抖动直接改变「实际执行时刻」，不列出来会让 info 看起来像精确定时器
        if task.jitter_secs > 0 {
            println!(
                "  随机抖动: 命中计划点后 0~{} 秒内随机执行一次（计划为纯内存状态，重启/热重载不补跑）",
                task.jitter_secs
            );
        }
        if let Some(delay) = task.boot_delay_secs {
            println!(
                "  开机触发: 程序启动后 {} 秒执行一次（需判定为刚开机，窗口 {} 秒）",
                delay, config.boot_window_secs
            );
        }
        if task.cron.is_empty() {
            println!("  Cron表达式: 无");
        } else {
            println!("  Cron表达式:");
            for (i, cron) in task.cron.iter().enumerate() {
                println!("    {}: {}", i + 1, cron);
            }
            println!(
                "  漏触发处理: {}（系统睡眠/主循环阻塞错过计划点时{}）",
                task.missed_run.label(),
                match task.missed_run {
                    MissedRunPolicy::Catchup => "立即补跑一次",
                    MissedRunPolicy::Skip => "丢弃并告警",
                }
            );
        }
        println!("  操作:");
        for (i, action) in task.actions.iter().enumerate() {
            println!("    {}: {}", i + 1, action.path);
            if !action.args.is_empty() {
                println!("       参数: {}", action.args.join(" "));
            }
            if let Some(wd) = &action.working_dir {
                println!("       工作目录: {}", wd);
            }
            if let Some(to) = action.timeout_secs {
                println!("       超时: {}（覆盖任务全局超时）", timeout_label(to));
            }
            if action.no_wait {
                println!("       不等待退出: 是（启动后即不管）");
            }
            if action.skip_if_running {
                println!("       已运行则跳过: 是（仅按程序名检测）");
            }
            if action.debug {
                println!("       采集输出: 是（stdout/stderr 落日志目录 debug/ 子目录）");
            }
            if action.show_window {
                println!("       显示窗口: 是（登录用户桌面，需 run_as 且服务为本地系统账户）");
            }
            // 运行身份决定「程序以谁的身份、在哪个会话里跑」，是最容易被漏看的一项
            if let Some(user) = &action.run_as {
                println!("       运行身份: {}（引用 [users] 中的定义）", user);
            }
            if let Some(cmd) = &action.shutdown_cmd {
                let args = if action.shutdown_args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", action.shutdown_args.join(" "))
                };
                println!(
                    "       超时关闭命令: {}{}（之后等待 {} 秒）",
                    cmd, args, action.shutdown_wait_secs
                );
            }
        }
    }

    Ok(())
}

pub(crate) fn list_tasks(config_path: &str, enabled_only: bool) -> Result<()> {
    log::info!("列出任务: {}", config_path);

    let config = TaskConfig::from_file(config_path)?;

    let tasks: Vec<_> = if enabled_only {
        config.enabled_tasks()
    } else {
        config.tasks.iter().collect()
    };

    println!("任务列表{}:", if enabled_only { " (仅启用)" } else { "" });
    println!("────────────────────────────────────────");

    for (_task_id, task) in &tasks {
        let status = if task.enabled { "✅" } else { "❌" };
        println!("{} {}", status, task.name);
        if let Some(desc) = &task.description {
            println!("   {}", desc);
        }
    }

    println!("────────────────────────────────────────");
    println!("共 {} 个任务", tasks.len());

    Ok(())
}

/// 去掉 stdin 末尾的行尾换行，但**保留口令内的空格**。
///
/// `echo 'p@ss '` 的尾随空格是口令的一部分，`echo 'p@ss'` 只是多了一个 `\n`。
/// 用 `trim()` 会把前者改坏（登录必然失败，且表现为"口令明明对却登不上"），
/// 所以只削 `\r` / `\n`。
fn strip_line_ending(raw: &str) -> &str {
    raw.trim_end_matches(['\r', '\n'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_line_ending_only_removes_newlines() {
        assert_eq!(strip_line_ending("p@ss\n"), "p@ss");
        assert_eq!(strip_line_ending("p@ss\r\n"), "p@ss");
        assert_eq!(strip_line_ending("p@ss"), "p@ss");
        // 尾随空格属于口令本身，必须保留
        assert_eq!(strip_line_ending("p@ss  \n"), "p@ss  ");
        // 口令内部的换行不会被削掉（只削末尾）
        assert_eq!(strip_line_ending("p@ss\nword\n"), "p@ss\nword");
        assert_eq!(strip_line_ending(""), "");
        assert_eq!(strip_line_ending("\n"), "");
    }

    /// `timeout_secs = 0` 的语义是「关闭超时」，不是「0 秒后超时」。
    /// `info` 直接印数字会把这个区别藏起来，必须按语义渲染。
    #[test]
    fn test_timeout_label_treats_zero_as_unlimited() {
        assert_eq!(timeout_label(0), "无限制");
        assert_eq!(timeout_label(1), "1秒");
        assert_eq!(timeout_label(3600), "3600秒");
    }
}
