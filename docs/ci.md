# CI 与 E2E

> 返回 [README](../README.md) · 相关：[项目结构](project-structure.md) · [命令行参考](cli-reference.md)

仓库使用三条 GitHub Actions 流水线，把「日常门禁 → 真机服务实测 → 发版」串成一条链，尽量把问题拦在发布之前。

## 流水线概览

| 工作流 | 触发 | 作用 |
| --- | --- | --- |
| `ci.yml` | push/main、pull_request、`workflow_call`、手动 | 格式、Clippy、依赖安全审计、MSRV、构建、测试、发布制品冒烟 |
| `e2e.yml` | 涉及源码/构建脚本/工具脚本/工作流的 PR、每日定时（UTC 18:00）、手动、`workflow_call` | 对发布包做真实 Windows 服务生命周期实测（SCM） |
| `release.yml` | `v*` tag | 复用 `ci.yml` 全部门禁 → 构建/打包 → 制品冒烟 → 服务 E2E → 创建 GitHub Release |

所有工作流只授予最小权限：`ci.yml` 与 `e2e.yml` 为 `contents: read`，`release.yml` 仅在发布 job 使用 `contents: write`。

## `ci.yml` 检查项

| Job | 内容 |
| --- | --- |
| `fmt` | `cargo fmt --all -- --check`（Rust stable + rustfmt） |
| `clippy` | `cargo clippy --locked --all-targets -- -D warnings` |
| `audit` | `cargo audit --deny warnings`（漏洞、未维护、撤回、不健全依赖） |
| `msrv` | 用 Rust 1.85.0 执行 `cargo check --locked --all-targets`，守住 `Cargo.toml` 的 `rust-version` |
| `build_test` | `cargo build --locked`、`validate --config tasks.toml`、`cargo test --locked`、`cargo build --release --locked`，再打包发布制品并做冒烟 |

`build_test` 末尾的两个脚本与发版使用同一套逻辑，避免「CI 能跑、发出来的 zip 却不一样」：

- `tools/package-release.ps1`：组装 `<包名>-v<版本>-windows-x86_64.zip`（`rust-task.exe`、`tasks.toml`、`README.md`、`CHANGELOG.md`、`LICENSE`、`docs/`、`assets/`）及相邻 `.zip.sha256`。
- `tools/smoke-artifact.ps1`：校验 zip 条目录、SHA256；在解压后的发布包上运行 `--version` / `--help` / `validate` / `info` / `list`，并用一份非法 cron 配置确认 `validate` 返回非零退出码。

## `e2e.yml`：真实服务生命周期

`tools/e2e-service.ps1` 针对解压后的发布包 exe 执行：

1. **安装**：`server install --config <绝对路径> --start-type manual`，检查 `server status` 显示手动启动；
2. **启动与触发**：`server start` 后等待服务 `Running`，任务每秒触发并成功结束；校验日志出现 `[TASK_END] ... SUCCESS`、`[ACTION_OUTPUT]`，且 `debug = true` 的 stdout 文件包含 `e2e-ok`；
3. **服务态热重载**：修改配置新增一个每秒任务，不重启服务等待新任务执行成功；
4. **重启**：`server restart` 后服务重新启动且任务继续执行；
5. **停止**：`server stop` 后服务进入 `Stopped`，日志中无 `FAILED`，每个任务的 `TASK_START` 与 `TASK_END` 计数一致（停机等待运行中任务收尾）；
6. **原地更新**：服务已存在时再次按 `--start-type auto` 安装，必须走原地更新并保持停止状态；
7. **卸载**：`server uninstall` 后服务从 SCM 完全消失。

### 安全保护

- 服务名固定为 `rust-task`。脚本在**任何写操作之前**用 `Get-Service` 检查；若本机已存在同名服务立即中止，绝不覆盖或注销正在使用的真实服务。
- 仅清理本次运行自己创建的服务（清理前已确认不存在）；无论成功失败都在 `finally` 中尝试停止并卸载。
- 配置与日志写在独立临时目录；成功时删除，失败时保留，并由工作流上传为失败附件（`e2e-logs-*` / `release-e2e-logs-*`）。
- 因此 `e2e-service.ps1` **只能**在一次性 Windows runner 或专用测试机上运行；本机已安装 `rust-task` 服务时只会触发保护性中止。

### 覆盖边界

GitHub 托管 `windows-latest` 能真实验证 SCM、服务会话 0、单实例互斥体、配置热重载、进程/Job Object 清理、输出采集与本地文件/事件日志路径。以下项目仍无法由托管 runner 完整覆盖，需在发版前按人工清单在 Windows 10/11 真机或专用 VM 上复核：

- 图形面板绘制、DPI 缩放、鼠标交互与 UAC 自提权；
- `run_as` 指定用户、登录会话与 `show_window` 桌面显示；
- 快速启动/混合关机、真实重启后的 `boot_delay_secs` 触发与睡眠唤醒；
- Windows Terminal 下双击无控制台窗口、图标资源在资源管理器中的显示；
- 自托管 runner 仅建议用于专用、可重置的测试 VM，且只绑定 `workflow_dispatch` / tag；**不要**把自托管 runner 接到公开仓库的 PR 工作流。

## `release.yml` 发版链路

1. `ci` job 复用 `ci.yml`；任何门禁失败都不进入发布；
2. 校验 tag 必须等于 `Cargo.toml` 的 `v<version>`，且 `CHANGELOG.md` 存在 `## v<version>` 小节；
3. `cargo build --release --locked` → `tools/package-release.ps1`（输出到 `target\dist`）；
4. 对**同一份 zip** 运行 `tools/smoke-artifact.ps1` 与 `tools/e2e-service.ps1`；E2E 任一步失败都不会创建 Release；
5. 上传 zip 与 `.sha256`，创建 GitHub Release（说明中带 SHA256）。

## 本地复现

需要 Windows + PowerShell 7（`pwsh`）：

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked

# 打包与制品冒烟（临时目录，不污染仓库）
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/package-release.ps1 -OutputDir "$env:TEMP\rust-task-dist"
$zip = (Get-ChildItem "$env:TEMP\rust-task-dist\*.zip" | Select-Object -First 1).FullName
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/smoke-artifact.ps1 -ZipPath $zip

# 真实服务 E2E（需管理员；确认本机没有 rust-task 服务或在一次性测试机执行）
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/e2e-service.ps1 -ZipPath $zip -WorkDir "$env:TEMP\rust-task-e2e"
```

`cargo audit` 需先安装 `cargo-audit`（`cargo install cargo-audit`）。脚本输出中的 `tag` / `zip` / `sha256` 等键在 CI 中通过 `$env:GITHUB_OUTPUT` 传递给后续步骤。
