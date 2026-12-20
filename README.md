# rust-task（任务调度器）

一个基于 Rust 开发的 Windows 定时任务服务，通过 TOML 配置文件管理定时任务，支持 Cron 表达式、并行/串行执行模式、超时控制、配置热重载与系统服务运行。

[![CI](https://github.com/woxiangfy/rust-task/actions/workflows/ci.yml/badge.svg)](https://github.com/woxiangfy/rust-task/actions/workflows/ci.yml) ![platform](https://img.shields.io/badge/platform-Windows%20x86__64-blue) ![rust](https://img.shields.io/badge/rust-1.85%2B-orange) ![license](https://img.shields.io/badge/license-MIT-green)

## 功能特性

- 任务管理：多个任务，每个任务可配置多个 Cron 触发器与多个操作
- 开机触发：任务可只配 `boot_delay_secs`（或与 cron 共存），程序启动时若距系统开机不超过 `boot_window_secs`（默认 300 秒），则在本程序启动 N 秒后执行一次
- 执行模式：并行（`parallel`）与串行（`sequential`）执行；串行可配 `sequential_interval_secs`，相邻两个操作之间间隔指定秒数
- 错峰执行：任务可配置 `jitter_secs`，cron 命中后在 `[0, jitter_secs]` 秒内随机延迟执行一次
- 漏触发处理：任务可配置 `missed_run`（默认 `"skip"`），系统休眠/主循环停摆后错过的计划点可选择「告警丢弃」或「立即补跑一次」
- 超时控制：全局超时 + 单操作超时，超时后按 关闭命令 → WM_CLOSE 优雅关闭 → 强制终止 的优先级清理进程
- 即启即走：操作可配置 `no_wait = true`，进程启动后不等待退出（运行后即不管），超时与关闭命令对该操作不生效
- 单实例保护：操作可配置 `skip_if_running = true`，触发时同名程序已在运行则跳过（仅按程序名检测，不比对参数）
- 输出采集：操作可配置 `debug = true`，把子进程 `stdout`/`stderr` 分别落到日志目录 `debug/` 下的独立文件，失败/超时的错误原因不再只剩一个退出码
- 桌面窗口：服务（Session 0）中以 `run_as` 启动 GUI 程序时，可配置 `show_window = true` 将进程附加到登录用户所在的交互式会话，窗口显示在登录用户桌面
- 多用户运行：`run_as` 以指定用户身份执行（基于 `LogonUserW`）
- 配置热重载：配置文件修改后自动重新加载，无需重启；`[log] level` 与 `[log] event_log` 是运行时开关，保存即生效（`--log-level` 显式指定时以命令行为准）
- 时区：`timezone` 可配 `"local"`（默认）/ `"utc"` / `{ iana = "Asia/Shanghai" }`（IANA 名称），cron 按该时区的墙钟触发；日志时间戳仍按系统本地时间
- 日志系统：控制台 + 文件双输出，`[log] format` 可选 `text` / `json`（每行一个对象，供采集器解析）；按 `[log] max_file_size_mb`（默认 10MB）自动轮换，按 `[log] keep_files`（默认 10）保留归档；`[log] event_log` 可按阈值把日志旁路写入 Windows 事件日志（默认关闭；服务形态下日志文件打不开时的唯一出口）
- 系统服务：安装 / 卸载 / 启动 / 停止 / 重启 / 状态查询；安装时可指定启动类型（`auto` / `delayed` / `manual` / `disabled`），并写入服务描述与失败自动恢复（5 / 10 / 30 秒依次重启，配置错误导致的非零退出同样触发）
- 图形面板：双击 exe（无子命令）直接打开一个窗口，显示服务是否注册、运行状态、PID、启动类型与命令行，鼠标点按钮完成注册 / 卸载 / 启动 / 停止 / 重启；面板自身不提权，需要时点「以管理员重启」走 UAC

## 编译与运行

需要 Windows 与 Rust 1.85+（MSRV 由依赖决定，已在 `Cargo.toml` 声明）。

```powershell
git clone https://github.com/woxiangfy/rust-task.git
cd rust-task
cargo build --release
.\target\release\rust-task.exe --help
```

> 发布页的 Windows 压缩包包含 `rust-task.exe`、示例配置 `tasks.toml`、`README.md`、`CHANGELOG.md`、`docs/`、`assets/` 与 `LICENSE`。首次使用建议先复制 `tasks.toml` 修改任务，再执行 `rust-task.exe validate` 校验。

自动化门禁、发布包冒烟与真实 Windows 服务 E2E 见 [CI 与 E2E](docs/ci.md)。

## 命令一览

| 命令 | 说明 |
|------|------|
| *（无参数）* | 双击打开**图形面板**：看服务状态并注册 / 卸载 / 启停 / 重启 |
| `start` | 启动调度服务（前台，Ctrl+C 停止） |
| `validate` | 验证配置文件（默认**不做真实登录**，加 `--verify-credentials` 才校验凭据） |
| `info` | 显示任务详细信息 |
| `list` | 列出所有任务 |
| `user encrypt` | 用 DPAPI 加密口令，生成 `password_encrypted` 字段值 |
| `server` | 管理系统服务（install/uninstall/start/stop/restart/status） |

## 常用命令示例

```powershell
# 启动调度（默认读取 tasks.toml）
rust-task start

# 指定配置文件与日志目录
rust-task start -c my_tasks.toml -l ./logs

# 只验证配置，不启动
rust-task start -d

# 验证配置合法性（结构 + 路径，不登录）
rust-task validate

# 额外验证 [users] 里的口令真能登录（每个用户一次真实登录，谨慎使用）
rust-task validate --verify-credentials

# 把口令加密成可写入 password_encrypted 的密文（从 stdin 读，避免进入命令历史）
echo -n 'P@ssw0rd' | rust-task user encrypt

# 列出任务（-e 仅启用）
rust-task list -e

# 安装 / 卸载 / 启动 / 停止 / 重启 / 查询服务（需管理员权限）
rust-task server install -c tasks.toml
# 装成「自动（延迟启动）」：登录后约 2 分钟才拉起，避开开机时的磁盘争抢
rust-task server install --start-type delayed
rust-task server status
```

`start` 选项、`server` 子命令与单实例 / 热重载行为见 [命令行参考](docs/cli-reference.md)。

## 面板

不带参数启动（资源管理器里双击 exe）即打开窗口：先看清服务现状，再点按钮完成注册与启停，无需记命令。

![面板](assets/panel.png)

- 无标题栏自绘窗口（600×388，按系统 DPI 缩放），拖拽非按钮区域移动窗口，`F5` / 「刷新」重查 SCM，`Esc` 或右上角「×」关闭
- 当前状态下最该执行的操作高亮为实心按钮，不可用的操作置灰并在提示行说明原因；未提权时写操作置灰，右下角「以管理员重启」走 UAC
- 纯管理者：不创建异步运行时、不占用调度器单实例互斥体、不解析 `tasks.toml`；关闭面板不影响服务与正在运行的任务
- 面板自身以 `asInvoker` 运行，双击不弹 UAC；详细交互、权限与实现说明见 [面板说明](docs/panel.md)

## 文档导航

| 文档 | 内容 |
|------|------|
| [配置参考](docs/configuration.md) | 配置文件格式、Cron 表达式、开机触发、漏触发处理（`missed_run`） |
| [命令行参考](docs/cli-reference.md) | `start` 选项、`server` 子命令、单实例与热重载行为 |
| [日志说明](docs/logging.md) | 轮换策略、行格式、JSON 日志、Windows 事件日志通道、级别约定 |
| [面板说明](docs/panel.md) | 图形面板交互细节、权限模型、设计取舍与模块划分 |
| [故障排除](docs/troubleshooting.md) | 常见问题与处置 |
| [项目结构](docs/project-structure.md) | 目录结构与源码模块速览 |
| [CI 与 E2E](docs/ci.md) | 质量门禁、发布包冒烟、真实服务 E2E 与发版链路 |
| [变更日志](CHANGELOG.md) | 版本变更记录（当前 v0.1.12） |

## 版本信息

- 版本：0.1.12
- 开发语言：Rust 2021（Windows only）
- 最低 Rust 版本（MSRV）：1.85（由 `tokio` / `windows-sys` / `toml` / `clap` 的 `rust-version` 决定，已在 `Cargo.toml` 显式声明）
- 许可证：[MIT](LICENSE)
