# 配置参考

> 返回 [README](../README.md) · 相关：[日志说明](logging.md) · [故障排除](troubleshooting.md)

## 配置文件格式

TOML 格式，默认文件 `tasks.toml`。命令行参数优先级高于配置文件。

```toml
# 时区：local（默认）/ utc / { iana = "Asia/Shanghai" }
# cron 按该时区的墙钟触发；日志时间戳仍按系统本地时间（带偏移，便于与系统事件对齐）
timezone = "local"
# timezone = { iana = "Asia/Shanghai" }

# 判定「刚开机」的窗口（秒，默认 300，必须大于 0）
# 程序启动时「距系统开机」不超过该值才认为本次是刚开机，boot_delay_secs 才会生效
boot_window_secs = 300

[log]
console = true          # 控制台输出（默认 true）
file = true             # 文件日志（默认 true）
directory = "logs"      # 日志目录（默认 logs）
level = "info"          # trace/debug/info/warn/error
max_file_size_mb = 10   # 单文件轮换阈值（默认 10，必须大于 0）
keep_files = 10         # 归档保留数量（默认 10，必须大于 0）
format = "text"         # text（默认，人读）/ json（每行一个 JSON 对象）
event_log = "off"       # Windows 事件日志通道：off（默认）/ error / warn / info

# 并发执行的任务数上限（默认 10，必须大于 0；配为 0 会被启动/validate 校验直接拒绝）
concurrency_limit = 10

# 运行用户定义，供 action.run_as 引用（默认注释）
# 口令二选一：password（明文）或 password_encrypted（DPAPI 密文，本机生成、本机可解）
# [users.admin]
# username = "administrator"
# domain = "."            # "." = 本地用户，也可指定域名
# password = "your_password"
# password_encrypted = "AQAAANCMnd8BFdERjHoAwE/..."   # 用 `rust-task user encrypt` 生成

[tasks.backup]
name = "每日备份"                  # 任务名，全局唯一（重复会让开机触发被静默丢弃）
description = "每天凌晨2点执行备份"
enabled = true
cron = ["0 0 2 * * *"]
# boot_delay_secs = 60          # 可选：开机触发延时秒数（判定为刚开机时，本程序启动后执行一次）
execution_mode = "sequential"   # parallel / sequential
sequential_interval_secs = 0    # 可选：串行时相邻操作的间隔秒数，默认 0 = 不等待
timeout_secs = 3600             # 全局超时，0 表示无限制
jitter_secs = 0                 # 可选：随机抖动延迟秒数，默认 0 = 精确定时
missed_run = "skip"             # 可选：错过计划点时 skip（默认）/ catchup（立即补跑一次）

[[tasks.backup.actions]]
path = "C:\\tools\\backup.exe"
args = ["--full"]
working_dir = "C:\\backup"
timeout_secs = 1800             # 单操作超时，覆盖全局超时
no_wait = false                 # 可选：true=启动后不等待退出（运行后即不管），默认 false
skip_if_running = false         # 可选：true=同名程序已在运行则跳过（仅按程序名检测），默认 false
debug = false                   # 可选：true=采集 stdout/stderr 到日志目录 debug/ 下，默认 false
show_window = false             # 可选：true=在登录用户桌面显示窗口（需配合 run_as），默认 false
# run_as = "admin"              # 可选：以指定用户身份运行（需先在上方定义 [users]）
# shutdown_cmd = "taskkill"     # 可选：超时后优先执行的关闭命令
# shutdown_args = ["/IM", "backup.exe"]
# shutdown_wait_secs = 10       # 关闭命令执行后等待秒数（默认 10）
```

> **`[users]` 的口令两种写法**：`password` 明文（可读性好，适合本机测试、或配置文件权限已收紧的场景）与 `password_encrypted` DPAPI 密文（只有本机能解开，适合配置随安装包分发、被备份带走、放在多人可读目录的场景）。**必须二选一**——都填或都不填在结构校验阶段直接报错，不做「优先用哪个」的静默选择，否则最典型的误用（以为改成了密文、其实明文那行还在）不会被发现。密文用 `rust-task user encrypt` 生成：`echo -n '口令' | rust-task user encrypt`，stdout 只输出一行 base64，把它写进 `password_encrypted` 并**删掉同一用户的 `password` 行**。密文按机器范围加密，服务以 Local System 运行也能解开；换机器、重装系统或本机 DPAPI 主密钥被重置后旧密文失效，需在本机重新生成。它防的是「配置文件被拷走」，不防服务进程被攻破后从内存读明文（服务本就要拿明文去 `LogonUserW`），也**未做内存清零**（`zeroize`）

> **凭据校验的默认语义**：`validate` 只做结构与路径校验，**默认不登录**。原因是它天然会被放进 CI、部署脚本和反复调试的流程，每次登录都在域控留记录，错误口令按运行次数累积即可触发 AD「N 次失败锁定」策略——校验手段反而成了把账户锁死的手段。确实要确认「口令现在还能用」时加 `--verify-credentials`：每个用户一次真实登录，首个失败即返回；密文用户先做 DPAPI 解密，解不开就直接报错、不发起登录。凭据的真实性最终由任务执行时的 `LogonUserW`/`CreateProcessAsUserW` 兜底，失败会记明确的执行错误日志并让该次任务 `FAILED`，不影响其他任务

> `no_wait = true` 适合常驻程序/界面程序：进程启动成功即视为操作完成，调度器不等待退出、不做超时控制，服务停止时也不会清理该进程；此时 `timeout_secs` 与 `shutdown_*` 配置对该操作不生效。可与 `run_as` 同时使用。

> `jitter_secs = 1200` 用于错峰/避免精确时间点可预测：cron 锚点命中时不立即执行，而是在 `[0, jitter_secs]` 秒区间内掷一次随机延迟，到期后执行一次。例如 `cron = ["0 10 10 * * *"]` + `jitter_secs = 1200` 表示每天 10:10 命中计划点，在 10:10~10:30 之间随机执行一次。随机时刻在锚点命中时一次性确定（同一锚点只掷一次，日志会输出实际计划时刻），任务的多个 cron 触发器各自独立掷随机数；任务仍受 `concurrency_limit` 与 `timeout_secs` 约束。注意：抖动计划为纯内存状态，服务停止/重启期间错过的锚点不补跑；配置热重载会清空尚未到期的计划。若 `jitter_secs` 不小于 cron 的最小触发间隔，相邻周期的抖动执行可能重叠，启动校验会输出警告但不阻止运行。

> `sequential_interval_secs = 10` 用于**串行模式下相邻两个操作之间留出间隔**：前一个操作（正常结束、失败或按 `skip_if_running` 跳过）结束后等待 N 秒再启动下一个。语义边界很明确——N 个操作只有 **N-1 处**间隔，第一个操作之前不等、最后一个操作之后不等，所以给单操作任务配这个字段不会有任何效果（启动校验会告警）。等待期间写一条 `[ACTION_INTERVAL]` 日志（含等待秒数与下一个程序名），任务耗时因此变长属于预期。等待时间**计入任务总耗时**，受任务级 `timeout_secs` 约束：全局超时到来时正在进行的等待立即放弃并进入既有的进程清理流程（不会"睡满再启动下一个操作"）；若 `sequential_interval_secs × (操作数-1) ≥ timeout_secs`，等待本身就吃光超时预算，启动校验会告警提示大概率被执行中被强杀。**三个连带影响需要预判**：① 任务时长被拉长后，cron 周期若短于任务实际耗时，上一轮还没跑完就会触发下一轮，同一任务的多份执行会并发跑（各自带 Job、各自启动同一批程序），若 `间隔总和 ≥ cron 最小间隔` 启动校验会告警，此时应调小间隔/减少操作，或给操作加 `skip_if_running` 做单实例保护；② 服务停止时只等运行中任务 30 秒（见 [故障排除](troubleshooting.md)），间隔比这更长的任务在停机时会被直接强杀进程，本轮剩余操作不再执行、下次触发从头开始；③ 等待期间任务仍占着一个 `concurrency_limit` 并发许可（它是"正在运行的任务"），间隔很长时相当于长期占用一个槽位，槽位紧张就调小间隔或提高上限。典型用途：有先后依赖的程序依次拉起（先服务后客户端）、避免连续重负载操作打满磁盘/CPU。

> `skip_if_running = true` 适合需要保证单实例的任务：操作启动前若已存在同名进程（仅按程序文件名匹配，不比对命令行参数），本次跳过启动并记录 `ACTION_SKIP`，跳过视为操作成功。可与 `no_wait`、`run_as` 组合使用；并行模式下检查与启动之间存在固有竞态，不保证严格互斥。

> `debug = true` 用于排查「进程退出但看不到任何原因」：默认情况下子进程的标准流继承自调度器（服务态无控制台），输出无处可去、也会被直接丢弃。开启后子进程的 `stdin` 接到空设备（有效句柄，读即 EOF，避免继承无效句柄导致程序报错退出），`stdout` / `stderr` 分别重定向到 `<日志目录>/debug/<任务名>/<操作名>-<时间戳>-<序号>.{out,err}.log`，并在日志中写入一行 `[ACTION_OUTPUT] ... stdout: <路径> | stderr: <路径>`——即使随后超时被强杀，已经 flush 出去的内容也在文件里。操作失败时错误信息取 `stderr` 末尾 1024 个字符（完整内容在文件里，而不是只报退出码），`ACTION_END` 的输出摘要同样来自文件末尾。该开关默认关闭，关闭时行为与之前完全一致。三点限制需了解：① 与 `no_wait = true` 冲突（不等待退出，接管标准流会让常驻进程阻塞或留下悬挂句柄），此时不采集并记一条 WARN；② `run_as` 路径的 `stdin` 仍为 `NULL`（该路径本就用 `CreateProcessAsUserW` 的 `STARTF_USESTDHANDLES` 自行建管道，未改其输入侧），`stdout`/`stderr` 采集正常，超过 1 MiB 的部分按既有上限截断；③ 输出改为文件后不再是 TTY，部分工具会自动关掉颜色/进度条（通常更干净），少数只在 TTY 下输出详情的工具会变沉默；进程被强杀时最后一段未 flush 的缓冲仍会丢失。文件不会自动轮转，长期开启需关注 `debug/` 目录体积，输出中若含密钥请谨慎保留。

> `show_window = true` 用于解决服务模式（Session 0 隔离）下 GUI 程序不可见的问题：先枚举所有终端服务会话（`WTSEnumerateSessionsW`，兼容 **RDP 远程桌面**、快速用户切换；活动会话优先、断开会话次之），定位 `run_as` 用户实际登录的会话，再用 `WTSQueryUserToken` 取该会话中**登录用户的真实令牌**（须与 LogonUser 令牌 SID 一致；配置文件已加载、Chromium/Electron 沙箱兼容性最好，psexec `-i` 同款方式）以 `winsta0\default` 桌面启动；取不到真实令牌时回退 `LogonUserW` 令牌 + `SetTokenInformation(TokenSessionId)` 改挂会话 + `LoadUserProfile` 加载配置文件。前提：① 必须配置 `run_as`，且该用户在机器上有登录会话（物理控制台或 RDP 均可）；② 服务以**本地系统账户**安装运行（默认即 LocalSystem，跨会话取令牌需要 SeTcbPrivilege）。用户未登录或权限不足时回退普通启动并记录警告。建议 GUI 程序同时配置 `no_wait = true`。

> `path` 相对路径自动匹配：当 `path` 为相对路径（含 `\` 或 `/`）且原样路径不存在时，调度器按 ① `working_dir`（配置了的话）→ ② 系统默认程序目录（`Program Files`、`Program Files (x86)`、当前用户的 `%LOCALAPPDATA%\Programs` 用户级安装目录、`System32`、Windows 目录及 `PATH` 各目录）的顺序自动查找，确保相对路径尽量能匹配到真实程序（服务模式当前目录固定为 `C:\Windows\System32`，该机制可避免相对路径找不到文件）。服务以 Local System 运行时 `%LOCALAPPDATA%` 指向 systemprofile，因此还会枚举 `系统盘\Users\*\AppData\Local\Programs`，兼容程序装在其他登录用户目录（如 VS Code、Electron/Squirrel 类应用）下的场景。文件名无扩展名时按 `PATHEXT` 自动补全（默认 `.com/.exe/.bat/.cmd`），例如 `path = "TRAE SOLO CN\\TRAE SOLO CN.exe"` 无需写全 `C:\Users\<用户>\AppData\Local\Programs\TRAE SOLO CN\TRAE SOLO CN.exe`。纯命令名（如 `ping`、`powershell`，不含路径分隔符）同样会尝试解析，但主要仍由系统 PATH 兜底。**路径失效的处置分三档**：① `validate` 命令按硬错误报出（管理员主动体检要能查出问题）；② 服务启动/热重载只在日志里记一条 `WARN`，**照常启动**——程序被卸载/升级改名、盘符未挂载、服务以 Local System 运行看不到某用户的安装目录都会让路径解析失败，若因此拒绝启动，一处失效就连带所有任务停摆；③ 任务实际执行时再判定，含分隔符的路径在所有候选位置都找不到（或 `working_dir` 不存在）则该次操作直接失败并给出可定位原因（`操作路径不存在: '...'`），任务记为 `FAILED`，其他任务与调度器不受影响。解析命中时以 DEBUG 级别记录 `程序路径自动匹配: 原始路径 -> 实际路径（来源）`。

## Cron 表达式

6 字段格式：`秒 分 时 日 月 星期`

| 字段 | 范围 | 说明 |
|------|------|------|
| 秒 | 0-59 | - |
| 分 | 0-59 | - |
| 时 | 0-23 | - |
| 日 | 1-31 | - |
| 月 | 1-12 | 或 Jan-Dec |
| 星期 | 1-7 | 1=周日 … 7=周六，或 Sun-Sat |

支持 `*`（所有值）、`-`（范围）、`,`（枚举）、`/`（步长）。

> 星期字段遵循 Quartz 风格，**取值范围是 1-7**（1=周日，7=周六），名称写法 `Sun`~`Sat` 与之一一对应。
> 注意：**`0` 不是合法取值**，写成 `0 0 0 * * 0` 会被配置校验直接判为无效 cron。
> 周一至周五请写 `2-6`，周六写 `7`，周日写 `1` 或 `Sun`。

| 表达式 | 说明 |
|--------|------|
| `0 * * * * *` | 每分钟 |
| `0 0 * * * *` | 每小时整点 |
| `0 0 2 * * *` | 每天凌晨 2 点 |
| `0 */5 * * * *` | 每 5 分钟 |
| `0 0 9 * * 2-6` | 周一到周五 9 点 |
| `0 0 3 * * Sun` | 每周日凌晨 3 点 |

## 开机触发

给任务配 `boot_delay_secs`，即可在**刚开机**时执行一次（不需要 cron）：

```toml
boot_window_secs = 300      # 根级，默认 300

[tasks.warmup]
name = "开机预热"
boot_delay_secs = 60        # 判定为刚开机时，本程序启动 60 秒后执行

[[tasks.warmup.actions]]
path = "C:\\tools\\warmup.exe"
no_wait = true
```

语义分两段，**两个时间量的基准不同**，这是理解该功能的关键：

| 参数 | 基准 | 作用 |
|------|------|------|
| `boot_window_secs`（根级） | **系统开机时刻** | 门控：程序启动时若「距系统开机 ≤ 窗口」，才判定为「刚开机」 |
| `boot_delay_secs`（任务级） | **本程序启动时刻** | 排期：判定通过后，在本程序启动 N 秒后执行一次 |

| 场景 | 结果 |
|------|------|
| 服务设为「自动」，开机后约 10 秒启动 | 判定刚开机 → 启动 N 秒后执行一次 |
| 服务设为「自动(延迟启动)」，开机后约 120 秒启动 | 仍 ≤ 300 秒 → 执行一次 |
| 开机 1 小时后手动 `rust_task.exe start` | 超过窗口 → **不执行**（日志说明距开机多久） |
| 同一台机器上重复启动程序 | 每次启动都会重新判定；开机很久后启动不执行 |
| 运行中热重载新增的开机任务 | 不执行（判定只在程序启动时做一次），需重启程序 |
| 快速启动（混合关机）关机→开机 | 正常触发 |
| 休眠/睡眠唤醒 | 不触发（`services.exe` 未重启，距开机时间照常增长） |

注意事项：

- **「刚开机」的时刻取自 `services.exe` 的进程创建时间**，而不是 `GetTickCount64` / `systeminfo`：Win10/11 默认开启快速启动，混合关机时内核会话从 hiberfil 恢复，那几个值都不会重置，按其判定会导致「关机→开机」永远不触发。
- **`boot_delay_secs` 可以写 0**（判定通过后立即执行），上限 604800（7 天）；`boot_window_secs` 必须大于 0。
- **窗口要大于「开机到程序就绪」的耗时**。默认 300 秒覆盖服务「自动」（约 10 秒）、「自动(延迟启动)」（约 120 秒）与用户态自启（约 60 秒）。程序起得更晚就需调大窗口，否则每次开机都会被判成「不是刚开机」——日志会明确写出「距开机 X 秒、超过窗口 Y 秒」。
- **依赖用户登录后才启动的程序**（Run 键、登录计划任务）：若用户开机后很久才登录（锁屏过夜、远程桌面），距开机早已超出窗口，不会触发。这类场景不适合开机触发。
- **窗口内进程崩溃被重新拉起会再执行一次**（同一开机内可能跑两次）。请让开机任务保持幂等，或把 `boot_delay_secs` 设得足够小以减少窗口。
- 与 cron 可共存：`boot_delay_secs` + `cron` 表示「开机跑一次，之后按 cron 跑」。

## 漏触发处理（`missed_run`）

触发判定是「当前时刻落在 cron 锚点的 ±1 秒窗口内」。Windows 休眠/睡眠期间单调时钟照走，唤醒后错过的锚点已超出窗口，传统 cron 语义是**直接丢弃且不告警**。任务级 `missed_run` 用来改变这个处置：

| 取值 | 行为 |
|------|------|
| `"skip"`（默认） | 丢弃错过的计划点，写一条 WARN 说明错过了几个、覆盖哪个时间段 |
| `"catchup"` | 立即补跑**一次**（不叠加 `jitter_secs` 抖动），同样写 WARN |

```toml
[tasks.sync]
name = "数据同步"
cron = ["0 */10 * * * *"]
missed_run = "catchup"          # 休眠唤醒后发现错过 10:20 的计划点 → 立刻补跑一次
```

边界（这些是刻意设计的，不是遗漏）：

- **连续错过多个计划点也只补一次**。`catchup` 的语义是「尽快补上」，不是「把欠的执行全部补齐」——后者在休眠一昼夜后会瞬间拉起上百次执行，反而把机器打爆。
- **程序重启、配置热重载都不补跑**。重启前的时间段没有可信的「上次处理到哪」，补跑等于凭空多跑一次。因此 `catchup` 只对「进程一直活着、但主循环停摆」的情况生效（休眠唤醒、被调试器/性能分析器挂起、主循环被长时间阻塞）。
- **补跑会让本轮多跑一次**：若唤醒时刻恰好也命中一个新锚点，补跑与正常投递各执行一次（两次是两条独立记录，锚点不同）。日志里补跑那条带 `missed_run=catchup` 字样，正常那条是 `触发任务`。
- **休眠前已登记的抖动计划不会被丢弃**：命中锚点、抖动延时还没到期就进入休眠时，该计划仍留在内存里，唤醒后照常补发（它没被「错过」，只是晚到）。此时若同一任务还配了 `catchup`，这次补发与本轮补跑各执行一次——两条记录都带明确的计划时刻，便于核对。
- 一个任务配多个 cron 时，各表达式**独立**记录锚点基准；`missed_run` 对它们统一生效。
- 只配 `boot_delay_secs` 的任务配 `catchup` 是死配置，启动校验会告警。
- 基准为纯内存状态：服务重启后从「当前时刻」重新播种。若需要「错过的也必须补」，应改用开机触发（`boot_delay_secs = 0`）或把 cron 间隔缩短。

