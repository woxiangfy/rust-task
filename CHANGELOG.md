# 变更日志

> 返回 [README](README.md)


## v0.1.11（当前版本；v0.1.3 之后未打 tag，本节累计 0.1.4 → 0.1.11）

> 版本号以 `Cargo.toml` 为准（0.1.11）。`git tag` 最新只到 v0.1.2，中间的变更全部记在本节。

- **[依赖与安全审计]** **`chrono` / `chrono-tz` / `cron` 全部移除，Cron 引擎改为自实现**：上一版 CI 的 `cargo-audit` 报了 5 条告警——`chrono`（RUSTSEC-2026-0543）与 `chrono-tz`（RUSTSEC-2026-0555）已停止维护（所有版本受影响、无修复版本），`serde` / `serde_core` / `serde_derive 1.0.229` 被 crates.io 撤回（yanked）。处理方式：① 时间与 IANA 时区改用 `jiff 1.1`（推荐替代品，启用 `tzdb-bundle-always` 内置 tzdb，`SchedulerTime` 由 `DateTime<FixedOffset>` 换成 `ZonedDateTime`，跨夏令时偏移自动正确；`src/time.rs` 同时提供 `add_secs`/`sub_secs`/`diff_secs`/`diff_millis`）；② 曾尝试 `croner 5.1`（`jiff` 后端），但它把 `chrono` 声明为**可选依赖**——即使禁用其 chrono feature，Cargo.lock 仍会解析出 chrono 条目并继续触发 unmaintained 告警，故最终删除该依赖，在 `src/cron_expr.rs` 自实现解析与 `find_next_occurrence`（Quartz 风格 6 字段 + 可选第 7 字段年份、星期 1-7=周日-周六且拒绝 0、日与星期「与」语义、`* - , /` 与日/星期 `?`、月份与星期英文名、夏令时回拨顺延），对外契约与文档完全不变；③ `serde` 系列升级至 `1.0.230`（非 yanked）；④ 审计任务从 `rustsec/audit-check@v2` 改为 `taiki-e/install-action@v2` 安装 `cargo-audit` 后直接运行 `cargo audit --deny warnings`：既去掉 `checks: write` 权限，也消除该 action 的 Node.js 20 运行时弃用告警，且今后任何漏洞/未维护/撤回/不健全告警都会直接让 CI 失败。`Cargo.lock` 中 `chrono`/`chrono-tz`/`cron`/`winnow`（cron 传递依赖）已完全消失。新增 10 组 cron 解析/触发测试（含公历跨闰年、可选年份、永不成立表达式限时返回错误等），全套 325 单元 + 6 集成测试通过，`fmt --check` / `clippy -D warnings` 全绿

- **[开源发布准备]** 仓库面向 GitHub 公开（`https://github.com/woxiangfy/rust-task`）：新增 MIT `LICENSE` 与 `Cargo.toml` 包元数据（`description` / `license` / `repository` / `readme` / `keywords` / `categories`）；README 从 96.9KB / 631 行拆分为首页概览 + `docs/` 专题（配置参考、命令行参考、日志说明、面板说明、故障排除、项目结构），变更日志独立为 `CHANGELOG.md`（内容零删减，仅调整标题层级与相对链接）；修正故障排除中「不采集子进程输出」的过期说明（已支持 `debug = true`）；CI 增加只读权限、并发取消与示例配置 `validate` 步骤（`audit` 任务单独授予 `checks: write`，供 `rustsec/audit-check` 创建 check run）；Release 增加 tag 与 `Cargo.toml` 版本一致性校验、发版前全量测试，发布包附带 `README.md`、`CHANGELOG.md`、`docs/` 与 `LICENSE`

- **[可观测]** **`info` 补齐会改变运行行为的字段**：此前 `info` 不显示任务级 `jitter_secs`（配了 1200 秒抖动的任务看起来仍是精确定时器）、操作级 `run_as`（看不出这条操作以谁的身份、在哪个会话里跑）与 `shutdown_cmd`/`shutdown_args`（超时后实际被谁关掉）。现在分别输出「随机抖动: 0~N 秒」「运行身份: …」与「超时关闭命令: …（之后等待 N 秒）」。顺带把超时 `0` 从「0秒」改为「无限制」——`0` 的语义是关闭超时，印成 0 秒会被读成「立刻超时」

- **[健壮性]** **停止信号在锁中毒时不再丢失**：`service/runtime.rs::handle_control` 原来写 `if let Ok(mut tx) = SHUTDOWN_TX.lock()`，持锁线程一旦 panic（互斥体中毒），SCM 发来的 Stop/Shutdown 会被静默吞掉，服务只能等 wait_hint 到期被强杀、正在收尾的任务进程连带被杀。现在与设置通道一侧一致，用 `unwrap_or_else(|e| e.into_inner())` 恢复内部值——这条通道是 SCM 唯一的停机入口，不能有「静默失败」这种分支

- **[文案]** 调度日志里的「并发数」改回它真实的含义「剩余并发许可」：`semaphore.available_permits()` 是**剩余**许可数，不是任务数/并发上限，按「并发数: 0」读会误判成「没有任务在跑」

- **[P2 正确性]** **调度时刻改用「带真实偏移」的 `DateTime<FixedOffset>`（`time.rs::SchedulerTime`）**：历史实现把配置时区的墙钟字段塞进 `DateTime<Local>`，offset 只是本机偏移的占位值——于是 `timezone = "utc"` 在东八区机器上，`now()` 的 `timestamp()` 比真实瞬时**偏 8 小时**，任何与系统时间/文件时间的比较都不可靠；本机时区有夏令时的机器上，「距下次触发还有多久」还会在 DST 边界偏一小时，可能睡过头。现在 `now()` 直接给出配置时区此刻的**真偏移**（UTC 配置即 `+00:00`，`Asia/Kolkata` 即 `+05:30`），cron 锚点按该偏移解释、时刻相减得到真实经过时间、去重键仍按瞬时比较（同一锚点的不同偏移表示不会被登记两次）。改动的只是时间表示，触发口径（±1 秒窗口、`missed_run`、抖动）一律不变。残留限制已写进代码注释：一次计算内的偏移以 `now()` 取到的值为准，若配置时区在「已登记的抖动计划」到期前发生 DST 切换，该计划的绝对时刻会偏一小时；正常路径每轮都用新鲜 `now()` 重算锚点，不受影响。`cron_min_interval_secs` 的软校验起点也改为配置时区（此前用本机时区，本机有 DST 时会凭空多/少一小时）。`info` 头部新增「时区」一行：cron 按该时区墙钟触发、日志时间戳仍按系统本地时间，两者不一致时（`timezone = "utc"` 而机器在东八区）不会再看不懂「18:00 触发了 10:00 的任务」

- **[P2 可观测]** **日志行格式可切 JSON（`[log] format`）**：`text`（默认，沿用历史格式）或 `json`——每行一个 `{"ts","level","event","msg"}` 对象，供 fluent-bit / Filebeat / `jq` 直接解析，不必再用正则拆列。`ts` 用 RFC 3339 带偏移（纯本地时间没有偏移，跨机器汇总无法排序），`event` 从消息体的 `[TAG]` 前缀提出来单列（普通 `log::info!` 无标签时为 `null`），`msg` 压平换行并按 JSON 规则转义；中文不转 `\uXXXX`（JSON 本身是 UTF-8，保留原文才能 grep）。手写转义（约 20 行，只覆盖一层扁平对象）而不引入 `serde_json`。格式开关**不热重载**：同一文件混两种格式会让解析器错乱

- **[P2 可观测]** **Windows 事件日志通道（`[log] event_log`）**：服务形态没有控制台，日志目录也可能打不开（权限/磁盘满/杀软），此时 `eprintln!` 写进 Session 0 的空设备等于什么都没留下。新增 `src/win32/event_log.rs`（`RegisterEventSourceW` + `ReportEventW`，进程级单例，句柄以 `usize` 存放以满足 `Arc<TaskLogger>` 的 `Send + Sync`），把 WARN/ERROR 旁路投递到 Application 日志（来源 `rust-task`）。默认 `off`——它是全系统共享资源，`info` 会被高频任务刷满；**但服务启动失败必定写一条 ERROR 事件**（与配置无关：配置读不出来时事件日志是唯一出口，否则 SCM 只会报「错误 1053」）。单条消息按字符截到 30000 防事件日志协议上限，登记失败只记 debug、绝不反过来影响任务执行

- **[P2 运维]** **`[log] level` / `event_log` 支持热重载**：改完保存即生效，不必重启服务。`level` 由命令行 `--log-level` 显式指定时拒绝改写并告警——命令行优先于配置，否则「为排障临时开 debug」会被一次无关的配置保存悄悄关掉。切换前先播报再改（把级别调高时，切换后的那条通知自己就会被过滤掉）。`console` / `file` / `directory` / `format` / 轮换参数仍是进程级资源，修改时 WARN 列出具体哪些字段需要重启，任务与 `[users]` 的新配置照常应用

- **[P1 运维]** **服务运维能力补齐（启动类型 / 描述 / 失败自动恢复 / 停机 checkpoint）**：① `server install --start-type`（`auto` 默认 / `delayed` / `manual` / `disabled`），`delayed` 走 `SERVICE_CONFIG_DELAYED_AUTO_START_INFO`，让服务在登录后约 2 分钟才启动、不与开机时的系统服务抢磁盘；原地更新路径同样会应用启动类型（此前只改 binPath，重装也换不掉「延迟启动」标记）。② 安装/更新时写入 `services.msc` 的「描述」列——看到陌生的 `rust-task` 时不必翻文档就知道能不能停。③ 写 `SERVICE_FAILURE_ACTIONS`：异常退出后按 5 / 10 / 30 秒依次重启，24 小时计数清零；并置 `SERVICE_FAILURE_ACTIONS_FLAG=failure_actions_on_non_crash_failures`——默认 SCM 只对「崩溃」恢复，而本服务最典型的故障是「配置校验失败 → 上报非零退出码 → 正常退出」，不开这个开关等于配了不生效。④ 停机期间由独立线程每 2 秒上报一次 `StopPending` 且 **checkpoint 递增**（1,2,3…），`wait_hint` 30 秒：此前只在收到控制码时回一次状态，SCM 的 wait_hint 一到期就认定「服务无响应」并强杀进程，正在收尾的任务进程被连带杀掉、失去 Job Object 之外的清理机会。新增 `src/win32/service_config.rs`（写入侧，与只读的 `win32/scm.rs` 分工），四类设置**互不牵连**：单项失败只打 WARN（服务主体已可用），不让安装整体失败。注意终态前必须先停掉上报线程，否则 SCM 会收到「Stopped 之后又 StopPending」的乱序状态。新增 6 个测试（启动类型解析/`raw()` 映射/延迟标记仅自动启动写/失败动作递增/文案互不相同/checkpoint 递增且回绕跳过 0）

- **[P2 性能]** **路径解析结果缓存**：`resolve_program` 每次都要从「原样路径 → working_dir → 几十个系统候选目录」逐个 `is_file()` 试到底，**未命中**的代价最高（要扫完全部候选 × PATHEXT），而「每分钟跑一次」的任务会把这份成本重复到最后一次运行。现在按 `(path, working_dir)` 缓存结果 60 秒，**包含「确认找不到」这一结论**；上限 256 条，超限先清过期项、仍满则淘汰最早插入的一条（本缓存的 key 集合固定、访问频率恒定，LRU 的额外记账换不来更高命中率）。60 秒而非进程级永久：程序刚装好/刚被卸载时，最多 1 分钟就重新探测，不至于「装好了但任务一直报找不到」直到重启服务。顺带把 `PATHEXT` 也做成 `OnceLock` 缓存——它是进程启动时注入的环境变量，运行期不变，而旧实现每次解析都重读环境变量 + 分配一个 `Vec<String>`。新增 6 个测试（TTL 边界/负结论也能缓存/正结论原样返回/优先清过期项/全新鲜时淘汰最早一条/容量恰好腾一位）

- **[P2 可配置]** **日志轮换参数可配**：`[log]` 新增 `max_file_size_mb`（默认 10）与 `keep_files`（默认 10），此前是写死的 `10 * 1024 * 1024` 与 `10`。两项配 0 会在 `validate` / 启动校验阶段直接拒绝——0 字节阈值等于「每次检查都轮换」，0 份保留等于「轮换后立刻删光」，都会让日志静默消失。运行时参数收成 `LogRotation` 结构体而不是两个相邻的裸参数：`init_logger(level, console, file, dir, size, keep)` 里两个数字极易写反，写反的后果是日志被悄悄删光；`LogRotation::from_mb` 用 `saturating_mul`，避免极大的 MB 回绕成很小的阈值。热重载的 `[log]` 变更告警同步扩到六字段。（JSON 行格式与 Windows 事件日志通道随后已补齐，见上两条）

- **[新功能]** **漏触发处置策略 `missed_run`（`skip` / `catchup`）**：触发判定一直是「当前秒落在 cron 锚点 ±1 秒窗口内」，而 Windows 休眠/睡眠期间单调时钟照走、主循环也可能被调试器或长耗时逻辑挂起——唤醒后错过的锚点已超出窗口，旧实现按传统 cron 语义**静默丢弃，连日志都没有**。现按任务配置处置：`skip`（默认，保持旧语义但补一条 WARN，写明错过几个、覆盖哪段时间）或 `catchup`（立即补跑一次，不叠加 `jitter_secs`）。实现要点：① 每个「任务:cron」维护锚点基准（`last_anchors`），从基准向后数到 `now - 1s`，窗口内的锚点一律交给正常投递，**补跑与准时投递互不吞并**（唤醒时刻恰好又命中锚点时各跑一次）；② 连续错过多个只补一次——休眠一昼夜后补齐全部会把机器打爆；③ 扫描上限 1000 个锚点，封顶时基准直接推到窗口下界，避免下一轮从中断处继续扫、同一段睡眠被反复判为「错过」；④ **重启/热重载一律不补跑**：基准随进程存活，重载时清空并以当前时刻重新播种（没有可信的「上次处理到哪」，补跑等于凭空多跑一次）。`info` 输出每个 cron 任务的处置策略，`missed_run=catchup` 配在纯开机触发任务上会告警（死配置）。新增 7 个测试（播种/准时/±1 秒容差/休眠跨多个锚点/封顶/补跑计划立即到期/策略端到端只补一次）

- **[P0 安全]** **`validate` 默认不再做真实登录**：此前 `rust-task validate` 会对 `[users]` 每个用户执行一次真实 `LogonUserW`，而 `validate` 天然会被放进 CI、部署脚本和「改完配置随手跑一下」的日常流程——错误口令按运行次数累积失败记录，反复调试即可命中 AD「N 次失败锁定」策略，把校验变成自伤。现在默认只做**结构 + 路径**校验，凭据校验改为显式 `--verify-credentials`（每用户一次真实登录、首个失败即返回；密文用户先解密，解不开直接报错、不发起登录，避免白送一次失败记录）。输出会写明「凭据校验: 未验证/已真实登录验证」并列出各用户的口令来源（明文/密文，**不打印任何口令内容**），避免「验证通过」被误解为「口令也没问题」

- **[新功能]** **`password_encrypted`：DPAPI 密文口令，`password` 明文保留**：`[users]` 现在支持两种口令写法，由使用者自己选——`password`（明文，可读、适合本机测试）与 `password_encrypted`（DPAPI 密文，只有本机能解，适合配置随包分发或被备份带走）。结构校验强制**二选一**：都缺报「未配置口令」、都给报「请只保留其中一个」，杜绝「以为用密文、实际用明文」的静默歧义；密文只校验 base64 格式（纯计算），能否解开留到执行或 `--verify-credentials` 时暴露——换机器导致解不开属于环境问题，不该让服务起不来。新增 `rust-task user encrypt`：从 **stdin** 读口令（不进命令历史与进程列表）、stdout 只输出一行 base64，提示走 stderr 以便 `| clip` 或重定向；固定使用 `CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN`，因为服务以 Local System 运行、加密命令由管理员在自己的会话执行，两者是不同用户，默认用户 scope 会让服务解不开自己的配置。实现为新增 `src/win32/dpapi.rs`（`CryptProtectData`/`CryptUnprotectData` + `LocalFree` 释放 + 自写 30 行 base64，不新增依赖），`Cargo.toml` 补 `Win32_Security_Cryptography`。**明确边界**：这是静态防护，防「配置文件被拷走」，不防服务进程被攻破后从内存读明文（服务本就要拿明文登录）；未做 `zeroize` 内存清零；换机器/重装系统后旧密文失效，需重新生成

- **[依赖]** 直接依赖全部对齐 crates.io 最新稳定版：`tokio` 1.53.1 → 1.54.1、`toml` 1.1.6 → 1.2.3、`clap` 4.6.7 → 4.6.10、`log` 0.4.34 → 0.4.35、`anyhow` 1.0.104 → 1.0.105、`encoding_rs` 0.8.42 → 0.8.44；`windows-sys` 由 0.61 升到 **0.101**（未使用任何被移除的 feature，零代码改动，先在临时副本验证通过后才落到仓库）。升级后 `cargo fmt --check` / `clippy -D warnings` / 244 单元 + 6 集成测试全绿。说明：`windows-sys` 升级后仍会同时存在 0.61 与 0.101 两份——0.61 来自 `windows-service 0.8.1` 与 `tokio`/`mio` 的传递依赖，属上游未跟进，不是本项目的重复声明

- **[重构]** **Win32 FFI 统一到 `windows-sys`，`winapi` 彻底移除**：此前自有代码用 `winapi 0.3.9`（该库长期冻结），而 `windows-service`/`tokio` 又带入 `windows-sys`，两套绑定栈并存（审查记为 P2-7）。现全部改用 `windows-sys 0.101`：`Cargo.toml` 删掉 `winapi`，补 6 个 feature（`Win32_System_Diagnostics_ToolHelp` / `Environment` / `IO` / `JobObjects` / `Pipes` / `RemoteDesktop`），`Cargo.lock` 里 `winapi` 及其传递依赖已完全消失（`cargo tree -i winapi` 报「不存在该包」）。改动覆盖 13 个源文件、44 处引用：进程/线程快照（`Process32FirstW` + `PROCESSENTRY32W`，`szExeFile` 由 `[i8; 260]` 变为 `[u16; 260]`，取名字收敛为 `toolhelp::exe_name`）、Job Object、匿名管道与 `ReadFile`/`WriteFile`、`LogonUserW`、令牌与 SID（`GetTokenInformation`/`EqualSid`）、`CreateProcessAsUserW`、环境块（`CreateEnvironmentBlock`）、SCM 全部六条命令、`CreateMutexW`、窗口消息（`EnumWindows`/`PostMessageW`）。顺带三处收益：① 删掉 `token.rs` 里两个手写 `extern` 块与自造的 `ProfileInfoW`/`WtsSessionInfoW`（`windows-sys` 已绑定 `LoadUserProfileW` 与全套 WTS 会话 API）；② `win32::handle` 的 `SC_HANDLE` 与内核 `HANDLE` 在 0.101 里同为 `*mut c_void`，`from_void`/`as_void` 那层纯转型适配随之删除；③ `flags::CREATE_*` 改为直接引用 `windows-sys` 常量，不再维护第二份需人工对齐的魔法数字。**同时修掉一个隐性 bug**：`LoadUserProfileW` 原手写声明把它写成返回 `HANDLE`，但 Win32 中它返回 `BOOL`、配置文件句柄只经 `PROFILEINFOW.hProfile` 出参回传——旧代码实际拿到的是 `1`，随后的 `UnloadUserProfile` 必然失败（HKCU 加载本身不受影响，故一直未被发现）；现按出参取句柄。验证：`cargo fmt --check` / `clippy -D warnings` 全通过，**247 单元 + 6 集成测试全绿**（含真实进程启停、Job Object 成组终止、管道抽空、令牌 SID 比对、会话枚举）；实机复核 `validate`、`server status`（只读 SCM）与 `services.exe` 开机时刻读取（`boot_time_unix` 取到真实值）

- **[新功能]** 任务新增 `sequential_interval_secs`（默认 `0` = 不等待）：串行模式下前一个操作结束后等待 N 秒再启动下一个操作，用于「有先后依赖的程序依次拉起」「避免连续重负载操作打满机器」。边界刻意收窄——**N 个操作只有 N-1 处间隔**，首个操作之前与最后一个操作之后都不等待（单操作任务配了也不生效，校验告警）；等待插在 `execute_actions_sequential` 里以 `tokio::time::sleep` 实现，落在任务全局超时的 future 内，超时到来时等待立即被丢弃并进入既有进程清理流程，不会出现「超时后仍睡满再起下一个操作」。等待计入任务总耗时，故新增三条软校验（仅告警不阻止启动，兼容旧配置）：配在 `parallel`/单操作任务上告警「被忽略」，`sequential_interval_secs × (操作数-1) ≥ timeout_secs` 时告警「等待即耗尽超时预算，任务可能在执行中被强杀」，`间隔总和 ≥ cron 最小间隔` 时告警「上一轮未结束又触发下一轮，同一任务会并发跑多份」（与 `jitter_secs` 的重叠检查同一口径）。同时新增 `[ACTION_INTERVAL]` 日志行（等待秒数 + 下一个程序名，解释任务耗时为何变长）、`info` 命令在串行且间隔>0 时显示间隔、示例配置新增演示任务；`Action` 显示名推导抽成 `action_display_name` 供间隔日志与实际执行共用；README 同步登记该日志标签、INFO 级别归属、故障排除两行（任务耗时变长 / 停服被强杀）与"等待期间仍占用一个 `concurrency_limit` 槽位"的说明。新增 4 个测试（默认值/解析/软校验不阻塞、3 操作×2 秒间隔真实计时并断言只出现 2 条间隔日志）

- **[P0 修复]** **路径失效不再阻断服务启动**：此前启动/热重载的配置校验把「操作路径是否存在」当硬错误——程序被卸载或改名后，服务直接起不来（日志 `配置验证失败: 任务 '启动agent' 的操作路径 'TRAE CN\TRAE CN.exe' 不存在`），一个任务的问题连带全部任务停摆。现在 `validate_for_startup` **只做结构校验**（TOML 语法、cron 合法性、任务名唯一、`run_as` 引用、`concurrency_limit`/`boot_window_secs` 范围等），签名里不再需要 `PathEnv`——「不碰文件系统」从此是类型层面的保证，而不是靠约定。路径可用性改由新增的 `TaskConfig::path_warnings` 输出为启动/热重载日志里的 `WARN`（`…（服务继续启动，该操作执行时将失败）`），真正的拦截移到任务执行时：`execute_single_action` 启动进程前先判定目标，含分隔符的路径在原样/工作目录/系统默认程序目录都找不到、或 `working_dir` 不存在，就把该次操作记为 `FAILED` 并给出可定位原因（`操作路径不存在: '...'`，而不是 `CreateProcess` 那句笼统的「系统找不到指定的文件」），任务随之 `状态: FAILED`，其余任务照常调度。纯命令名（不含分隔符，如 `cmd`）仍交由系统 PATH 解析，不做存在性预判。显式 `validate` 命令保留硬校验（结构 + 路径 + 凭据），管理员主动体检时仍能查出路径问题

- **[新功能]** **开机触发（`boot_delay_secs`）**：任务此前只能靠 cron 触发，「开机后做一次预热」只能用 `@reboot` 式的取巧写法（挂一个每秒 cron + 自己去重）。新增任务级 `boot_delay_secs`：程序启动时读取系统开机时刻，若「距开机」不超过根级 `boot_window_secs`（默认 300 秒）即判定为「刚开机」，则该任务在本程序启动 N 秒后执行一次。**两个时间的基准刻意分开**——窗口以系统开机时刻为基准做门控，延时以本程序启动时刻为基准做排期，因此 deadline 恒在未来，不存在「服务起晚了要补跑/错过」这一整类问题；`boot_delay_secs = 0` 因此合法（上一版设计曾把它判为非法，那是基准取「开机后 N 秒」时的结论）。开机时刻取自 `services.exe` 的进程创建时间而非 `GetTickCount64`：Win10/11 默认开启快速启动，混合关机后内核会话从 hiberfil 恢复、uptime 与 WMI `LastBootUpTime` 都不重置，按 uptime 判定会让「关机→开机」永远不触发；SCM 每次开机都由 `wininit` 重新拉起，其创建时间天然等于本次开机（与内核开机差 1~3 秒）。取不到时不回退 uptime（在快速启动机器上那是错的），直接判「不参与」并告警。判定只在启动时做一次并冻结，热重载不重算——否则改配置就成了绕过门控的手动触发入口；热重载只按新延时重算**已登记**任务，新增的开机任务不登记（否则「启动后 N 秒」的基准早已过去，会立刻执行一次）。`cron` 改为可选，校验错误 `NoCronExpressions` 换成 `NoTriggers`（二者至少一个），另加 `InvalidBootDelay`（上限 7 天）、`InvalidBootWindow`（窗口为 0）；`info` 命令输出窗口与各任务的开机延时。已知代价（已写入 README）：窗口内进程崩溃重启会再执行一次（按设计接受，开机预热类任务幂等），依赖用户登录后启动的程序在长间隔登录场景不会触发

- **[加固]** **开机触发复查修正**：① 进程快照只给可执行文件名（不含路径），任何人把同名 `services.exe` 放到别处运行都会被匹配到；原实现取「快照里第一个」，一个同名进程就能把开机时刻变成它自己的启动时刻（`age≈0`）从而绕过门控。现改为**在全部同名进程中取创建时间最早的一个**（SCM 的 `services.exe` 必然是开机最早的那个）；② 两个不同 key 的任务配同一个 `name` 时，开机触发按键登记只会保留一个、另一个被静默丢弃，投递时按名查找还可能跑到错误的任务上——新增校验 `DuplicateTaskName`；③ 本次运行判过「不是刚开机」时，热重载新增的开机任务原本不会有任何日志反馈，现在补一条「需重启程序后才会生效」

- **[P0 修复]** **Windows 11 双击不再残留控制台窗口**：此前子系统是 `console`（为了 CLI 有 stdout），双击时由系统先建控制台，程序再 `ShowWindow(SW_HIDE)` + `FreeConsole` 把它藏掉。Windows 10 的 conhost 时代这招够用，但 Windows 11 默认终端是 **Windows Terminal**：控制台窗口归 terminal 进程所有、不再是本进程的控制台窗口，`GetConsoleWindow()` 返回的是 ConPTY 的隐藏窗口，`ShowWindow` / `FreeConsole` 都动不了用户眼前那个黑框——双击后就是「一个控制台 + 面板叠在上面」。现改为 `#![cfg_attr(windows, windows_subsystem = "windows")]`（`src/main.rs`）：双击根本不分配控制台，也就没有需要隐藏的窗口。命令行输出改由新增的 `src/win32/console.rs` 负责：带参数启动时 `AttachConsole(ATTACH_PARENT_PROCESS)` 挂回父终端，仅在现有句柄为 NULL / `INVALID_HANDLE_VALUE` 时用 `CreateFileW("CONOUT$"|"CONIN$")` + `SetStdHandle` 重绑（**不覆盖**已有效的句柄，`rust-task list > out.txt` 的重定向因此不受影响）；挂接放在 clap 解析之前，`--help` 与参数错误同样可见。无参数启动不挂控制台：挂得上（从终端跑）说明有人在看输出，只打印一行提示；挂不上（双击、计划任务、SCM）才弹面板。删掉了 `ui::run` 里的 `console_process_count` / `detach_console` 两个为旧方案服务的函数。已知代价：GUI 子系统的进程不被 shell 当前台子进程等待，`cmd` 里敲 `rust-task start` 会立刻回提示符，需要等结果请用 `start /wait rust-task.exe start`

- **[P0 修复]** **停止服务后面板不再"停在旧状态"**：`actions::settle` 原来只等「不再处于过渡态」（`!is_pending`），而 `ControlService(SERVICE_CONTROL_STOP)` 返回成功时 SCM 往往还报 `Running`——于是工作线程立刻刷新，读到的仍是 `运行中`，界面看起来就是"点了停止服务但没刷新"，只能手动按 `F5`。现在等待条件改成**这次操作的目标状态**（`Stop` → `Stopped`，`Start`/`Restart` → `Running`，`Install` → 已注册，`Uninstall` → 已注销），并把 `stop_service` 改成与 `uninstall` 同一条"停止 + 轮询等 `STOPPED`"的路径（同一把 6 秒上限）。另外补了两层兜底：操作完成后若仍处在过渡态，用 `WM_TIMER`（400ms，最多 15 秒）自动追平并重绘；切回面板（`WM_ACTIVATE`）时重读一次 SCM，覆盖"在 `services.msc` 里刚动过服务"的场景。实测（Windows 11 / 200% DPI / 本机 `rust-task` 服务）：点「停止服务」后状态卡自动变 `已停止 (Stopped)`、按钮切到「启动服务」高亮、提示行显示"停止服务完成"，无需按 `F5`
- **[P1 修复]** **「重启服务」不再对已停止的服务可点**：`validate` 只校验"已注册 + 非过渡态"，服务停着时按钮照样能点，点下去得到的是 SCM 的 1052（服务未启动）。现在停止态直接置灰并提示"服务当前未运行，点「启动服务」即可"。同时 `restart_service` 加了容错：**发现服务已停止就直接启动**（`[INFO] Service is already stopped, starting it directly`），`server restart` 与面板共用这一条路径，避免"界面显示在跑、实际已停"时重启反而失败
- **[P2 健壮性]** **操作线程 panic 不再让面板卡死**：工作线程里 `catch_unwind` 兜住 `actions::perform`，panic 转成一条"操作线程异常退出"的提示；此前线程一旦 panic，`OUTCOME` 永远不会被填、`WM_OPERATION_DONE` 也不会发出，整排按钮会永久停在「正在执行」，用户只能杀进程
- **[P1 性能]** **窗口模式不再创建异步运行时**：入口此前是 `#[tokio::main]`，于是「双击看服务状态」也会先拉起一个多线程 tokio 运行时——按 CPU 核数开工作线程（每个 2 MiB 栈）、初始化 IOCP 与定时器轮，而面板本身一个 `.await` 都没有，这些线程要一直空转到窗口关闭。现在 `main` 是同步入口，运行时下沉到唯一需要它的 `start` 子命令（`Builder::new_multi_thread` + `block_on`）；`validate` / `info` / `list` / `server …` 与双击面板全部走同步路径，`--run-as-service` 仍由服务主体自建运行时（要先注册 SCM 控制处理器）。实测双击后的面板进程 **3~4 个线程 / 私有内存 3.4 MB / 223 句柄**（本机 4 逻辑核：旧实现的运行时至少多常驻 4 个工作线程 + IO/定时器驱动），关窗口即进程退出——面板不持有任何服务句柄、不注册单实例互斥体、不解析 `tasks.toml`，退出只是关一个窗口，正在跑的任务属于服务进程
- **[P1 性能]** **面板绘制不再逐帧重建 GDI 资源**：`WM_PAINT` 原先每帧 `CreateCompatibleDC` + `CreateCompatibleBitmap`（600×388×4 ≈ 930 KiB）+ 6 个 `CreateFontW` + `LoadImageW` 取图标，画完全部销毁——鼠标在按钮间滑动时每次悬停变化都整屏重绘。现按「客户区尺寸 + DPI」缓存在 `Surface` 里复用（`WM_DESTROY` 释放），创建失败自动退化为直画窗口 DC（闪一下而不是白屏）。同时去掉两处每帧系统调用：DPI 比例（`GetDC` + `GetDeviceCaps` + `ReleaseDC`，原先 `WM_MOUSEMOVE` **每次移动**都问一次）改为 `App::scale` 缓存（进程是 system-DPI-aware，跨屏不变），日志目录（`current_exe()`）在面板启动时算一次；版本号改为编译期常量，不再每帧 `format!`。新增 2 个测试：`needs_rebuild` 纯函数单测（尺寸/DPI 未变→复用），`preview_surface`（`#[ignore]`，`cargo test --lib preview_surface -- --ignored`）真实建 DIB 验证「第二次取用复用同一块后台位图 + 后台位图与 BitBlt 目标都被画上背景色」（顺带记下一个坑：`CreateCompatibleDC(NULL)` 派生的位图是 1bpp 单色，测试里必须用 32bpp DIB 顶替窗口 DC）
- **[P3 已知限制 → 已修复]** **双击仍有一帧控制台**：旧方案（`console` 子系统 + `ShowWindow(SW_HIDE)` + `FreeConsole`）在 Windows 10 上能藏掉 conhost，但 Windows 11 默认终端是 Windows Terminal，黑框归 terminal 进程、藏不掉。已改为 `windows` 子系统 + `AttachConsole(ATTACH_PARENT_PROCESS)`，见上方 P0 条目与 `src/win32/console.rs`
- **[改进]** **面板收成无边框小窗，注册只允许一次**：窗口 720×484 → 600×388，去掉系统标题栏（`WS_POPUP`），不再有最小化/最大化/系统关闭按钮；右上角改为自绘「刷新」与「×」（悬停变红），按住按钮以外的空白处即可拖动整个窗口（`WM_LBUTTONDOWN` → `ReleaseCapture` + `WM_NCLBUTTONDOWN/HTCAPTION`，移动与吸附仍由系统负责），`Esc` 照旧可关。服务已注册时「注册服务」立即置灰并提示"服务已注册……要换程序路径请先「卸载服务」"——此前是原地改写 binPath，很容易把正在跑的服务指到别的路径；`actions::install` 执行前还会再查一次 SCM 兜底。关闭面板不打断进行中的服务操作。
- **[新功能]** **双击打开图形面板（服务状态 + 注册/卸载/启停/重启）**：此前不带子命令启动只打印一句"使用 --help"，而"刚解压、服务还没装"的用户必须先开管理员命令行敲 `server install`。现无参数启动直接弹出一个小窗口：状态卡给出是否注册、运行状态、PID、启动类型与开机自启，详情卡给出服务名、binPath、配置文件与日志目录，底排五个按钮做注册/卸载/启动/停止/重启，当前状态下最该点的那一步是实心青色按钮。**第一版曾做成终端框线面板**（键盘 `1~5`），双击会先闪一个黑底控制台，观感与"装个服务"的预期不符，故整个换成 Win32 自绘窗口。实现只用 `windows-sys`（新增 `Win32_Graphics_Gdi` / `Win32_Graphics_Dwm`）：双缓冲 + `RoundRect` 自绘，`DrawTextW` 排版，`DwmSetWindowAttribute` 做圆角与深色边框，`TrackMouseEvent` 做悬停、`WM_LBUTTONUP` 做点击命中；只读查询与提权仍是 `QueryServiceStatusEx` / `QueryServiceConfigW` / `ShellExecuteExW("runas")`，**写操作直接复用 `service.rs`，不存在第二套 SCM 逻辑**。服务操作放工作线程 + `PostMessage` 回主线程重绘，点「重启服务」时窗口不假死。面板保持 `asInvoker`，双击不弹 UAC；未提权时写操作置灰、右下角常驻「以管理员重启」。子系统原为 console，双击时程序启动第一件事就 `ShowWindow(SW_HIDE)` + `FreeConsole`（**该做法在 Windows 11 的 Windows Terminal 下已失效，现改为 `windows` 子系统 + 挂父终端**，见上方 P0 条目）；从终端无参数启动则只打印一行提示、不开窗口
- **[P1 测试]** **面板排版可回归**：布局矩形（按钮等宽铺满、卡片不重叠、顶栏控件不互相压）与鼠标命中测试（含 150% DPI 换算、关闭按钮）共 6 个布局/命中单测；`preview_panel` / `preview_icon` 两个 `#[ignore]` 用例把界面与 exe 图标渲染成图片（`cargo test --lib preview_panel -- --ignored`），排版改动可以直接看图核对
- **[新功能]** **应用图标 + 构建期资源嵌入**：新增 `assets/icon.ico`（16/24/32/48/64/128/256 七个尺寸）与可复现的生成脚本 `tools/gen_icon.py`（纯标准库、4x 超采样），`build.rs` 调 Windows SDK 的 `rc.exe` 编成资源链进 exe，资源管理器与任务栏不再是默认占位图标；找不到 `rc.exe` 时只发 `cargo:warning` 跳过，**不会让构建失败**。图形取「深炭圆角底 + 青柠沙漏」——沙漏直接对应定时/倒计时，纯色剪影在两片实心三角的轮廓里就能读懂，不需要齿轮那种细节；底色沿用面板的近黑暖灰 `#18181B`，强调色 `#A3E635`，全图不含蓝色。小尺寸（≤32）单独一套参数：沙漏放大 1.08 倍 + 腰身垫一段粗胶囊，否则 16px 下细腰只剩半个像素、会糊成「工」字形

- **[P1 可观测性]** **日志模块统一重构（行格式 + 级别分层）**：此前 `log::` 宏与结构化任务记录走两套格式——宏输出 `[时间 级别] 消息`（秒级精度），结构化记录为 `[时间] [事件] ...`，**完全没有级别、也不参与 `level` 过滤**（把级别设成 `error` 仍会写满 INFO 事件）。现全部收敛到唯一的行格式化函数：时间戳精确到毫秒且去掉中括号（`2026-10-25 01:16:51.123`），级别列固定 5 字符宽使消息体对齐；结构化记录带上级别（`TASK_END`/`ACTION_END`/`ACTION_SKIP` 为 INFO，失败原因走新增的 `[TASK_ERROR]` ERROR 行）并统一受级别过滤与 stderr 分流约束。同时按「谁会读这条日志」重划级别：令牌/会话准备、解析后的命令行与 PID、路径自动匹配、进程终止与清理细节、逐秒轮询降到 DEBUG；候选目录全量列表（单行上千字符）、进程 PID 快照、逐任务下次执行时刻降到 TRACE。`SystemTime { intervals: 134... }` 这类无意义 Debug 输出改为可读时间；重复的「执行命令 / 进程已启动」与 `[ACTION_START]`/`[ACTION_END]` 事件不再双份落盘。`info` 级别下一轮任务只留事件行，排障用 `--log-level debug` 展开中间步骤；消息体内的换行统一压成 ` / `，多行子进程输出也始终保持「一条记录 = 物理一行」

- **[P3 已知限制]** **普通任务的子进程 stdout/stderr 不进入日志**：普通启动路径（`process::spawn_process`）未设置 `Stdio::piped()`，`wait_with_output()` 只能拿到空输出，因此 `[ACTION_END]` 里没有程序自身的输出；同时子进程继承父控制台，`start` 模式下输出直接打到终端、不受 `[log] console = false` 约束。而 `run_as` 路径（`CreatePipe` + `STARTF_USESTDHANDLES`）有管道，故"以指定用户运行"的任务能看到输出、普通任务看不到。**不影响**调度、超时控制、退出码判定与进程树终止（失败判定依靠 `ExitStatus`）。需要留存输出时让程序自行重定向：`path = "cmd"`、`args = ["/c", "prog.exe > out.log 2>&1"]`。暂不修复：改成管道会翻转 CLI 可见行为（实时输出 → 结束时汇总），属产品语义决策，且还需定超长输出截断策略

- **[P1 健壮性]** **服务安装改为原地更新，消除"删除→重建"中间窗口**：`install` 发现同名服务已存在时，旧实现执行"停止→`DeleteService`→重新 `CreateServiceW`"，任一步失败都会留下无服务窗口，且重建会丢失服务描述等附加配置。现改为 `OpenServiceW` + `ChangeServiceConfigW`（仅更新命令行，其余字段 `SERVICE_NO_CHANGE`），服务在 SCM 中始终存在；更新前若服务处于运行态先停止并等待 STOPPED，更新成功后自动恢复启动（旧实现更新后服务静默留在停止态）。命令行构造抽为纯函数 `build_service_bin_path`（exe/参数含空格的引号规则 + 相对配置按 exe 目录解析为绝对路径），新增 5 个单测锁定引号边界
- **[P1 健壮性]** **服务启动 checkpoint 与失败退出码**：旧流程向 SCM 上报 Running 后才加载配置/获取单实例互斥，配置错误时 SCM 只看到"Running 一闪即 Stopped"的静默死亡。现 StartPending 阶段按 1（处理器就绪）→2（加载配置）→3（调度器启动）递增非零 checkpoint 并给出 30 秒 wait_hint；只有配置校验、互斥获取、调度器 spawn 全部成功才上报 Running，启动失败上报 Stopped + 非零 Win32 退出码（1064 `ERROR_EXCEPTION_IN_SERVICE`），事件查看器可直接定位启动失败
- **[P1 健壮性]** 服务停止等待统一为"轮询至 STOPPED、上限 6 秒"：修复 `restart` 仅等 3 秒且把 StopPending 误判为已停止、立即 `StartServiceW` 可能被 SCM 拒绝的问题（install 更新/uninstall/restart 三条路径共用同一 helper，并对 StartPending 持续重试停止控制）；SCM 句柄全部改为 RAII（`ScHandle`）自动关闭，消除各错误分支的泄漏隐患
- **[P1 修复]** **`server status` 启动类型恒显示"未知"**：`QueryServiceConfigW` 需要 `SERVICE_QUERY_CONFIG` 权限，旧代码仅以 `SERVICE_QUERY_STATUS` 打开句柄导致访问被拒；同时缓冲区探测的错误码误判为 234（`ERROR_MORE_DATA`），实际 Win32 返回 122（`ERROR_INSUFFICIENT_BUFFER`）。修复后启动类型正常显示"自动 (Auto)"
- **[P1 测试]** service 模块新增 6 个常规测试 + 1 个 `#[ignore]` SCM 集成测试（测试总数 145 → 151，另有 1 个需管理员手动执行的 ignored 用例）：覆盖 binPath 引号/相对路径解析五种组合、状态文本映射；ignored 用例以独立临时服务名（`rust-task-test-<pid>`，不触碰正式服务、全程不启动）真实验证"已存在→原地更新不删除、binPath 生效且显示名保留、自动清理"，`cargo test ensure_service_configured_in_place_update -- --ignored` 手动执行
- **[P1 修复]** **无单实例保护，CLI 与服务可同时运行导致任务重复触发**：调度器启动时获取全局具名互斥体（`Global\rust-task-scheduler-singleton-v1`，普通用户权限不足时回退 `Local\`），第二个 `start`/服务实例立即报错退出；句柄随进程生命周期持有，正常退出或崩溃后由内核自动释放
- **[P1 修复]** **热重载解析/校验失败仍推进 mtime 基准**：修复保存若写回相同 mtime（部分编辑器/拷贝场景）会永久漏重载。现失败时绝不推进成功基准，每个检测周期静默重试（小文件成本可忽略），修复后立即恢复；同时以"(mtime, 文件大小) 失败签名"抑制同一份坏配置的重复错误日志，避免每秒刷屏
- **[P1 健壮性]** 全部配置结构启用 `#[serde(deny_unknown_fields)]`（根/`[log]`/`[users]`/任务/操作五层）：拼写错误的字段（如 `tiemout_secs`、`noweight`）此前被静默忽略、用户误以为生效，现解析阶段直接报错并提示合法字段列表
- **[P1 健壮性]** **run_as 子进程 stdout/stderr 无界缓存风险**：失控进程无限刷输出可撑爆服务内存。现每路输出最多保留 1 MiB，超出后继续抽空管道（避免子进程写阻塞）但丢弃内容，并在末尾追加截断提示
- **[P2 文档]** 版本信息一节由 0.1.3 更正为 0.1.4
- **[P1 测试]** 新增 11 个回归测试（测试总数 112 → 123）：单实例互斥（占用拒绝/释放后可重获/命名空间）、未知字段五层拒绝、热重载失败基准不推进+修复恢复+同签名重试、管道输出 1 MiB 截断（真实匿名管道、2 MiB 写入验证并发抽空不死锁）
- **[P0 修复]** **`concurrency_limit = 0` 导致所有任务永久挂起**：零许可 `Semaphore` 上 `acquire().await` 永不返回，任务既不执行也无任何报错。新增配置校验 `InvalidConcurrencyLimit`，`validate` 与服务/CLI 启动（含热重载）在入口直接拒绝该配置并给出明确错误
- **[P0 修复]** **默认用户子进程不挂 Job Object，超时/停服后异名子孙进程成孤儿**：等待型默认用户子进程现在挂载到任务级 Job Object（`KILL_ON_JOB_CLOSE` + `BREAKAWAY_OK`），任务全局超时与服务停止先 `TerminateJobObject` 成组终止整个进程树（与程序名无关），再以按名 filtered kill 兜底；即使服务进程被强杀，最后一个 Job 句柄关闭也会由内核回收全部子进程。run_as 路径原有 Job 创建逻辑收敛为 `process` 模块共用实现；action 级超时仍按 PID 进程树精确终止，避免并行模式误杀同任务的其他操作；`no_wait` 进程不挂载（保持"运行后即不管"语义）
- **[P0 安全]** **run_as 错误口令可触发 AD 账户锁定**：服务启动/配置热重载此前都会对 `[users]` 每个用户发起真实 `LogonUserW` 登录（即使仅 5 秒超时降级），错误口令每次启动或热重载都累积一次失败登录，连续调试即可能命中 AD 锁定阈值。现启动/热重载只做结构性校验（含用户名非空），不再发起任何登录请求，凭据正确性延后到任务实际执行时验证；显式 `validate` 命令保留真实登录校验，但遇到首个失败用户立即返回（每次运行最多一次失败登录尝试）
- **[P1 测试]** 新增 8 个回归测试（测试总数 104 → 112）：config 侧覆盖 `concurrency_limit=0` 双路径拒绝、空用户名拒绝、启动校验不做登录验证、严格 validate 仍拦截错误凭据；process 侧以真实进程覆盖 Job 创建、空句柄安全回退、`TerminateJobObject` 终止挂载子进程、`KILL_ON_JOB_CLOSE` 句柄关闭自动回收子进程
- **[P0 修复]** **Cron 星期字段语义文档错误**：实际取值为 `1-7`（1=周日 … 7=周六），**`0` 为非法值**（解析器直接拒绝）。此前 README 与 `tasks.toml` 均按 `0-7`（0=周日）描述，且示例 `0 0 1 * * 6`（声称「每周六」）实际命中**周五**、`0 0 9 * * 1-5`（声称「周一到周五」）实际覆盖**周日至周四**——属静默错误调度。已修正全部文档与示例，并新增 2 个回归测试锁定数字/名称映射与 `2-6 = 周一至周五` 约定
- **[P1 修复]** 进程终止链路的**同步阻塞**：`terminate_pids` 用 `std::process::Command` 执行 `taskkill`（实测单次约 75ms），而调用方（`handle_process_output` / `terminate_all` / `terminate_process_with_grace`）全部位于 tokio async 上下文，会**独占整个 worker 线程**。实测同一 worker 上的并发任务在 203ms 内推进 **0 次**；改用 `tokio::process::Command` 后推进 **36 次**。现整条 kill 链路（`terminate_pids` / `kill_process_by_name_filtered` / `kill_process_tree_with_job` / `handle_process_output`）已异步化，终止语义与行为不变
- **[P1 测试]** `process.rs` 新增 7 个**真实进程**测试（此前该模块零测试，而「filtered kill 不误杀预存进程」是全项目最高风险逻辑）：以唯一名副本启动真实进程，覆盖按名查找、未知名返回空、终止新增进程、**放过预存进程**、同名兄弟中「只杀新增那个」、空 JobHandle 回退。夹具复制 `ping.exe`（长期存活、进程名唯一、不误杀无关进程、零外部依赖），测试结束自动清理，连跑 5 次稳定且无残留进程
- **[P1 测试]** 异步化回归测试 `test_terminate_pids_does_not_block_async_regression`：断言调用 `terminate_pids` 期间 tokio 仍能调度其他任务，防止同步阻塞写法回流
- **[P1 修复]** 随包示例配置 `tasks.toml` 无法通过校验：`[users.admin]` 原为启用状态且口令为占位符 `your_password`，`rust-task validate` 的严格校验（LogonUserW）必然失败。已改为注释状态并补充说明，示例现可直接 `validate` 通过
- **[P1 测试]** `time.rs` 补齐 7 个单元测试（此前零覆盖，而 `TimezoneProvider::now()` 含 UTC/IANA 换算与 DST 间隙回退等非平凡逻辑）：覆盖 `name()`、UTC/Local/IANA 墙钟正确性、半小时偏移时区（`Asia/Kolkata`）、非法时区回退、IANA 与 UTC 的 8 小时墙钟差
- **[P1 修复]** CI `fmt` 门禁此前处于**失败**状态：`logger.rs`、`path_resolver.rs`、`task_executor.rs`、`run_as.rs`、`scheduler.rs` 共 5 个文件不符合 `cargo fmt`（main 分支 fmt job 一直是红的）。已执行 `cargo fmt --all` 修复（纯排版，零行为变更），门禁现已通过
- **[P2 重构]** 消除 `LogLevel` ↔ `log::Level` 转换的 3 处重复 match（`main.rs` ×2、`service.rs` ×1），改为在 `config.rs` 实现 `From` 双向转换，并新增往返一致性测试
- **[P2 重构]** `run_as/token.rs` 的 `desktop_wide()` 与 `load_user_profile()` 各自重复实现了 `wchar::to_wide` 的宽字符转换，统一收敛到 `wchar::to_wide`（连带移除 `OsStrExt` 导入）
- **[P2 清理]** `enabled_task_count()` 改为直接 `filter().count()`，不再为「取长度」分配 `Vec`；`scheduler.rs` 消除 `run_at` 的重复推导（改取 `PendingFire` 实例值）；`shutdown.rs` 移除 `find_main_process` 的未使用参数 `_program_name`；`service.rs` 删除多余的 `use log;` 及其 lint 豁免；`main.rs` 的 `clone().unwrap_or()` 改为 `unwrap_or_else`
- **[测试]** 测试总数 87 → 104；三项 CI 门禁（`fmt` / `clippy -D warnings` / `test`）与 release 构建全部通过

<details>
<summary>更早的历史记录（0.1.x 早期，具体归属版本待补）</summary>

- **[新功能]** 任务新增 `jitter_secs` 配置项（默认 `0` = 精确定时）：cron 锚点命中时在 `[0, jitter_secs]` 秒闭区间内随机延迟后执行一次，用于错峰、避免执行时刻可预测。随机时刻在锚点命中时一次性确定并记录日志，多个 cron 触发器各自独立；调度器休眠时间同步纳入抖动到期时刻。计划为纯内存状态，停机/重启错过的锚点不补跑，热重载清空未到期计划；`jitter_secs` 不小于 cron 最小间隔时仅告警不阻止。内置 SplitMix64 生成随机数，无新增依赖
- **[新功能]** 操作新增 `no_wait`（启动后不等待退出）、`skip_if_running`（同名程序已运行则跳过）、`show_window`（在登录用户桌面显示窗口）三个配置项
- **[新功能]** `path` 相对路径自动匹配：原样路径不存在时依次在 ① `working_dir` → ② 系统默认程序目录查找，并枚举 `系统盘\Users\*\AppData\Local\Programs` 兼容 Local System 下程序装在其他用户目录的场景；文件名无扩展名时按 `PATHEXT` 自动补全；配置校验与实际执行统一生效
- **[修复]** `run_as` 启动链路增强，修复 Electron/Chromium 类程序以登录用户身份启动即崩溃（`0x80000003`）：环境块改用 `CreateEnvironmentBlock`、会话枚举兼容 RDP/快速用户切换、`LoadUserProfile` 加载 HKCU
- **[修复]** Local System 下用户级程序目录枚举失效：`SystemDrive` 为 `"C:"` 时 `join("Users")` 得到盘符相对路径，修正为 `C:\Users`
- **[健壮性]** 日志文件被外部删除（Windows pending-delete）后自愈；归档文件名冲突改为序号避让；旧日志清理单个失败不中断整体
- **[健壮性]** 消除 7 处潜在 panic：日志器 4 处毒锁恢复、服务关闭通道毒锁恢复、时区 DST 间隙回退、2 处时间戳 `unwrap_or_default()`
- **[P2 架构]** 合并 `env_logger` 与 `TaskLogger` 双日志体系为单一写者；拆分 1600+ 行的 `task_executor.rs` 为 `process`/`output`/`shutdown`/`run_as` 模块

</details>

## v0.1.3 (2026-09-21)

- **[P0 安全]** 进程匹配改为精确匹配（原为子串匹配，`ping` 可能误匹配 `pinger.exe` 等），避免误杀无关进程
- **[P0 安全]** 操作失败路径的进程清理改为 filtered kill（只终止任务启动后新增的进程，此前会全系统 `taskkill /IM` 误杀同名进程）
- **[P1 健壮性]** 服务/CLI 停止时，运行中任务超宽限期（30 秒）后会被强制终止，不再残留孤儿进程
- **[P1 健壮性]** 宽松模式下用户验证警告改走日志系统（同时落控制台与日志文件，此前仅 eprintln）
- **[P1 性能]** `start` 命令不再重复加载配置文件
- **[P2 健壮性]** `--console/--log-file` 参数值非法时明确报错（此前静默按 true 处理）
- **[P2 架构]** 合并 env_logger 与 TaskLogger 双日志体系为单一写者：`TaskLogger` 实现 `log::Log` 并注册为全局日志器，控制台与文件同句柄、同格式，消除双写者与轮换不一致问题（移除 env_logger 依赖）
- **[P2 健壮性]** 进程输出解码改为 UTF-8 优先、GBK 回退（此前强制 GBK，UTF-8 输出的程序会乱码）
- **[P2 清理]** 移除 7 处无引用 dead code（`to_file`、`to_local`、`TaskIdMismatch`、`reload_config`、`get_next_run_times`、`log_info`、`log_warning` 及未过滤的 `kill_process_by_name`）
- **[P2 一致性]** CLI 命令名由 `task_scheduler` 对齐为二进制名 `rust-task`；Cron 触发窗口注释与实现（±1 秒）一致化
- **[文档]** 修正 README 中二进制名、删除 server install 不存在的选项、补充 `server status` 命令

## v0.1.2 (2026-09-20)

- 日志文件句柄启动时一次打开（修复每次 format 重复 open 的性能缺陷）
- 用户验证（LogonUserW）宽松模式：启动/热重载时 5 秒超时降级，避免域控不可达卡住
- 全局超时进程清理改为精确 filtered kill，避免误杀同名进程
- 全局并发限制改为可配置（`concurrency_limit`，默认 10）
- 配置文件缺失/非文件时提供友好错误提示
- service.rs 调试日志 `println!` 改为 `log::debug!`
- 修正 README 日志文件名与实际 `rust_task.log` 不一致

## v0.1.0 / v0.1.1

初始版本：Cron 调度、并行/串行执行、超时控制、Windows 服务、`run_as` 用户执行等。

