# 仓库总览与开发约定

> 本文档为仓库全局通用规范（L1 根文档）。执行任务前**必须**优先读取并严格遵循以下约定。

## 一、项目概述

- **项目名称**：rust-task（Windows 定时任务调度器）
- **核心定位**：通过 TOML 配置文件管理定时任务的 Windows 服务 / CLI 工具。支持 6 字段 Cron（Quartz 风格）、开机触发、并行/串行执行、任务与操作级超时、输出采集、指定用户执行（`run_as`）、配置热重载、日志轮换与 JSON 行格式；无参数启动时弹出 Win32 自绘图形面板管理服务（注册/卸载/启停/重启）
- **技术栈**：Rust 2021，**仅支持 Windows**，MSRV 1.88（由依赖的 `rust-version` 决定，已在 `Cargo.toml` 显式声明）；`tokio`（仅 `start` / 服务路径自建运行时）、`windows-sys 0.101`（全部 Win32 FFI 唯一来源，不再使用 `winapi`）、`toml` / `jiff`（时间与内置 IANA 时区库）、`clap 4`、`windows-service`、`serde` / `anyhow` / `thiserror` / `futures` / `log` / `encoding_rs`。Cron 表达式解析与触发时刻计算由 `src/cron_expr.rs` 自实现（Quartz 风格 6 字段 + 可选年份，已替换停止维护的 `chrono` / `chrono-tz` / `cron`）

## 二、仓库结构

| 路径 | 类型 | 说明 |
| --- | --- | --- |
| `src/` | 源码 | 库（`lib.rs`）+ 二进制（`main.rs`，仅一行调用 `app::run_from_cli`）共 51 个 `.rs` 文件 |
| `tests/` | 集成测试 | 端到端测试（`scheduler_lifecycle.rs`：启动 → 触发 → 停机）；单元测试内联在 `src/` 各模块 `#[cfg(test)]` 中 |
| `assets/` | 资源 | `icon.ico`、`icon-256.png`、面板截图 `panel.png` / `panel-no-service.png` |
| `tools/` | 脚本 | `gen_icon.py`（图标生成）、`bmp_to_png.py`（预览图转换），纯 Python 标准库；`package-release.ps1`（发布打包 + SHA256）、`smoke-artifact.ps1`（制品冒烟）、`e2e-service.ps1`（真实服务生命周期 E2E，需管理员且仅限一次性/专用机器），PowerShell 7 |
| `docs/` | 用户文档 | 随仓库公开的专题文档：配置参考、命令行参考、日志说明、面板、故障排除、项目结构 |
| `doc/` | 本地设计文档 | 设计方案与架构审查报告（已列入 `.gitignore`，不随仓库公开） |
| `logs/` | 运行产物 | 默认日志输出目录（已列入 `.gitignore`，勿提交） |
| `.github/workflows/` | CI/CD | `ci.yml`（push/PR/reusable/手动：fmt / clippy / cargo-audit / MSRV 1.88 / validate / build & test / 发布制品打包与冒烟）；`e2e.yml`（PR 路径触发 / 每日 / 手动 / reusable：真实 SCM 服务生命周期 E2E）；`release.yml`（`v*` tag：复用 CI 门禁 → tag/版本/CHANGELOG 校验 → 构建打包 → 制品冒烟与 E2E → 发包） |
| `tasks.toml` | 示例配置 | 随包示例配置，应能直接通过 `validate` |
| `README.md` | 项目首页 | 概览、功能特性、编译与运行、常用命令、面板简介、文档导航、许可证 |
| `CHANGELOG.md` | 变更日志 | 按版本倒序的详细变更记录（当前 v0.1.12），不受体积红线约束 |
| `LICENSE` | 许可证 | MIT（版权行 `rust-task contributors`，年份 2026） |
| `build.rs` | 构建脚本 | 调用系统 `rc.exe` 将 `assets/icon.ico` 编入 exe；缺工具链时降级告警，不让构建失败 |

> **维护规则**：新增、删除或重命名顶层目录时，**必须**同步更新上表。

### `src/` 模块速览

| 模块 | 职责 |
| --- | --- |
| `app.rs` / `runtime.rs` / `cli.rs` | 进程级编排、CLI 分发、启动装配与停机收尾 |
| `config.rs` | 配置结构（`#[serde(deny_unknown_fields)]`）、结构校验、路径告警 |
| `scheduler/` | Cron 调度：`tick.rs`（轮询）、`trigger.rs`（锚点/漏触发）、`jitter.rs`、`reload.rs`（热重载） |
| `task_executor/` | 执行编排：`action.rs`（单操作执行主线）、`process.rs`（进程树/Job Object）、`output.rs`、`shutdown.rs`、`run_as/`（令牌/会话） |
| `service.rs` / `service/` | Windows 服务：`admin.rs`（install 等）、`runtime.rs`（SCM 上报/停机 checkpoint） |
| `ui/` | 图形面板：`window.rs`、`paint.rs`、`style.rs`、`actions.rs`、`model.rs`、`scm/` |
| `logger.rs` | 单一日志写者：控制台 + 文件、轮换、text/json 行格式、事件日志旁路 |
| `win32/` | Win32 横切薄封装：`console.rs`、`dpapi.rs`、`event_log.rs`、`logon.rs`、`scm.rs`、`service_config.rs`、`toolhelp.rs`、`handle.rs` 等 |
| 其他 | `boot.rs`（开机触发）、`path_resolver.rs`、`time.rs`、`single_instance.rs`、`cmd/`（validate/info/list/user） |

## 三、常用命令

> Agent 在验证修改、运行测试或构建前，优先使用以下标准命令（均需在 Windows 上执行）：

- **环境要求**：Windows + Rust 1.88+（含 `rustfmt` / `clippy` 组件）；图标生成需要 Python 3（仅标准库）
- **构建**：`cargo build`（调试）/ `cargo build --release`
- **运行测试**：`cargo test`（单元 + 集成；不含 `#[ignore]` 手动用例）
- **界面/图标预览（手动）**：`cargo test --lib preview_panel -- --ignored`（另有 `preview_icon`、`preview_surface`）
- **格式检查**：`cargo fmt --all -- --check`（修复用 `cargo fmt --all`）
- **静态检查**：`cargo clippy --all-targets -- -D warnings`
- **验证配置**：`cargo run -- validate`（默认只校验结构与路径；`--verify-credentials` 会真实登录，谨慎使用）
- **生成图标**：`python tools/gen_icon.py`（产物 `assets/icon.ico`、`assets/icon-256.png`）
- **CI 门禁**（`.github/workflows/ci.yml`，提交前应全部通过）：`rustfmt`、`clippy --locked -D warnings`、`cargo-audit` 依赖安全审计、MSRV 1.88 `cargo check --locked --all-targets`、`cargo build` + `validate` + `cargo test` + `cargo build --release`、`tools/package-release.ps1` + `tools/smoke-artifact.ps1` 制品冒烟；提交前本地复现见 `docs/ci.md`
- **真实服务 E2E（手动/CI 专用）**：`pwsh -NoProfile -File tools/e2e-service.ps1 -ZipPath <发布包.zip>`（需管理员，且本机不得已有 `rust-task` 服务；脚本会保护性中止，仅限一次性 runner/专用测试机）

## 四、开发与交付约定

### 4.1 架构优先与变更原则

- **全局视野，拒绝临时凑合**：在修复 Bug 或实现小功能时，**严禁**为了图快而绕过既有架构、强行硬编码或破坏模块分层。
- **边界防御**：修改前必须先理清上下游依赖关系。如需引入跨模块调用、新的公共方法或改变既有数据流向，**必须**遵循既定架构设计，不得私自打破模块隔离。库模块可见性刻意最小化（仅 `app` / `config` / `logger` 对外 `pub`，其余仅供库内部与集成测试经装配路径使用）。
- **单一职责复用**：服务写操作统一走 `service` 模块（图形面板复用同一套管理命令，不存在第二套 SCM 逻辑）；Win32 调用统一经 `win32/` 薄封装，不在业务模块直接写 FFI。
- **重构与修复并重**：若发现现有架构存在明显技术债务导致 Bug 频发，应优先在合理范围内对其进行内聚性修复，或将其标记并列入“待决策问题”中。

### 4.2 工作流与决策机制

- **同步更新（强约束）**：任何代码或核心逻辑变更，**必须**在同一次任务中同步更新对应的**测试用例**与**相关文档**（`README.md`、`docs/` 对应专题、`CHANGELOG.md`、`tasks.toml` 示例及必要时的 `doc/` 设计文档），禁止只改代码不改测试/文档。
- **延迟汇总决策**：
  - **常规/低风险问题**（如变量命名、局部实现细节、常规边界处理）：按行业最佳实践或默认约定**直接处理**，并在最终汇报中简述处理方式。
  - **高风险/阻塞性决策**（如架构变动、破坏性 API 修改、跨模块依赖调整、需求歧义）：**暂缓执行该分支**，优先完成无阻塞部分；在任务结束时，集中列出「待决策问题」。
- **待决策问题**：若存在待决策，需要分析、提供方案，给出优劣对比和建议。

### 4.3 测试规范

- **单元测试**：内联于对应模块的 `#[cfg(test)]` 中（`cargo test` 自动发现）；涉及真实进程、真实文件的用例须建独立夹具并在结束时清理，测试名唯一标识、不触碰运行中的正式服务或全局具名互斥体。
- **集成测试**：放根目录 `tests/`；测试使用临时目录并在 drop 时递归删除，不向业务源码目录或仓库根目录写日志与产物。
- **零污染原则**：严禁在业务源码目录中生成测试日志、临时文件或中间产物（如已生成，任务结束前必须清理）。`#[ignore]` 的预览用例（`preview_panel` / `preview_icon` / `preview_surface`）仅手动执行。
- **回归必补**：新增功能、核心逻辑变更或 Bug 修复，**必须**补充对应的单元测试或回归测试用例，且确保全部测试通过后再交付。

### 4.4 本项目其他约定

- **平台限定**：仅面向 Windows；Win32 FFI 统一使用 `windows-sys 0.101`，**禁止**重新引入 `winapi`，新增 Win32 功能需在 `Cargo.toml` 补充对应精确 feature。
- **依赖克制**：避免新增第三方依赖；能用手写标准库实现的（如 base64、JSON 行转义、SplitMix64）优先自实现。升级/新增依赖须同步 `Cargo.lock` 并跑通 CI 全部门禁。
- **二进制入口**：`main.rs` 保持仅一行调用，子系统为 `windows`；命令行输出依赖 `win32::console` 挂回父终端，勿改回控制台子系统。`tokio` 运行时只在 `start` / 服务路径按需创建，面板与本地命令走同步路径。
- **配置字段新增**：结构体须维持 `#[serde(deny_unknown_fields)]`，同步更新 `config.rs` 校验逻辑、`validate` / `info` 输出、`tasks.toml` 示例与 `docs/configuration.md` 配置说明；明确标注是否支持热重载。
- **日志约定**：业务日志统一走 `log::*` 宏与结构化事件标签（`TASK_START` / `ACTION_END` 等），不得自行 `println!` 或另建写者；级别遵循 `docs/logging.md` 的级别约定（ERROR 需人介入 / WARN 可继续需留意 / INFO 发生了什么 / DEBUG 怎么做到 / TRACE 逐项细节）。
- **错误与健壮性**：禁止用 `unwrap` 处理外部输入或锁中毒路径；`unsafe` FFI 调用须注释说明前置条件与句柄归属（优先用 `win32::handle` 的 RAII 封装）。
- **文档语言**：注释、日志、文档统一使用中文。
- **示例配置**：`tasks.toml` 中 `[users]` 必须保持注释状态，保证开箱即可通过 `validate`；演示任务尽量保留。

## 五、三级文档体系与管理规范

### 5.1 层级定义

| 层级 | 路径 | 职责范围 |
| --- | --- | --- |
| **L1 根文档** | `AGENTS.md` | 仓库全局规则、工作流约束与通用规范。 |
| **L2 专项文档（公开）** | `docs/<topic>.md`、`CHANGELOG.md` | 随仓库公开的用户向专题文档；`README.md` 为入口概览，变更日志独立在 `CHANGELOG.md`。 |
| **L2 专项文档（本地）** | `doc/<topic>.md` | 设计方案、架构审查等仅供本地工作使用的文档（`.gitignore` 忽略），不作为公开 API 文档。 |
| **L3 子项目文档** | 模块内 `//!` 文档注释 | 单 crate 项目无独立子项目，模块级约定写在对应源文件顶部 `//!` 注释中，与代码同址维护。 |

### 5.2 编写与拆分硬性限制

- **命名规范**：所有文档文件与目录统一使用**小写字母 + 中划线**（如 `docs/cli-reference.md`、`doc/design-boot-trigger.md`、`doc/architecture-review.md`）。
- **精简原则**：保持内容高密度、易读，发现过期或冗余信息时**主动清理**。
- **体积红线（触发即拆分）**：单份 Markdown 文档**不得超过 30KB** 且**总行数不得超过 500 行**，`CHANGELOG.md` 例外。
- **拆分方式**：当文档触及红线时，建立同名目录存放子文档，原文件降级为目录索引。
  - *示例*：`doc/pro-abc.md` 超限 → 新建 `doc/pro-abc/` 存放细节文档，并将 `doc/pro-abc.md` 改写为子文档导航索引。
- **文档链接**：`docs/` 内文档使用相对路径互相引用（图片用 `../assets/...`），保证迁移后 GitHub 与 Release 包内均可点击。
- **状态注记**：`doc/` 中的审查报告为历史快照，若与当前实现不一致，保留原文并追加「状态注记」说明，不直接篡改历史结论。

## 六、文档索引

| 文档名称 | 相对路径 | 说明 |
| --- | --- | --- |
| 项目首页 | `README.md` | 概览、功能特性、编译与运行、命令一览、面板简介、文档导航 |
| 配置参考 | `docs/configuration.md` | 配置文件格式、Cron 表达式、开机触发、漏触发处理 |
| 命令行参考 | `docs/cli-reference.md` | `start` 选项、`server` 子命令、单实例与热重载行为 |
| 日志说明 | `docs/logging.md` | 轮换策略、行格式、JSON 日志、Windows 事件日志通道、级别约定 |
| 面板说明 | `docs/panel.md` | 图形面板交互细节、权限模型、设计取舍与模块划分 |
| 故障排除 | `docs/troubleshooting.md` | 常见问题与处置 |
| 项目结构 | `docs/project-structure.md` | 目录结构与 51 个源文件速览 |
| CI 与 E2E | `docs/ci.md` | 工作流门禁、发布包冒烟、真实服务 E2E 范围与本地复现 |
| 变更日志 | `CHANGELOG.md` | 按版本倒序的详细变更记录（当前 v0.1.12） |
| 许可证 | `LICENSE` | MIT |
| 开机触发设计 | `doc/design-boot-trigger.md` | `boot_delay_secs` / `boot_window_secs` 语义与实现方案（已实现，本地） |
| 控制面设计 | `doc/design-control-plane.md` | 图形面板 / 服务管理控制面设计（本地） |
| 架构审查报告（本轮） | `doc/architecture-review-2026-12-19.md` | v0.1.11 架构与组织结构审查（本地） |
| 架构审查报告（上轮） | `doc/architecture-review.md` | v0.1.4 审查快照 + 2026-12-05 再复核（含状态注记，本地） |
| 早期审查归档 | `doc/architecture-review-2026-10-26.md`、`doc/architecture-review-2026-10-26-r2.md` | 历史审查快照（本地） |
| 研究报告 | `doc/rust-task-research/rust-task-research.html` | 项目 HTML 版研究报告及配套资源（本地） |
| 示例配置 | `tasks.toml` | 随包配置示例，所有新增字段须在此演示 |

> **维护规则**：新增或移动全局文档时，**必须**同步登记至上表并修正相互链接。`docs/` 随仓库公开；`doc/` 已列入 `.gitignore`，为本地工作文档。

## 七、变更记录规范

- 变更记录统一写入根目录 `CHANGELOG.md`（独立文件，不再放在 `README.md` 内），按版本倒序组织，版本号以 `Cargo.toml` 的 `version` 为准（当前 `0.1.12`）。
- 完成实质性代码修改、重构或配置变更后，**必须**在 `CHANGELOG.md` 顶部当前版本条目（`## vX.Y.Z ...`）下补充记录（标注 `[P0 修复]` / `[新功能]` / `[健壮性]` 等类别，说明影响与验证结果）；同步更新 `Cargo.toml` 版本号（如需发版），并保持 `README.md` 与 `docs/` 对应章节与实现一致。
- 变更记录不受体积红线约束。
