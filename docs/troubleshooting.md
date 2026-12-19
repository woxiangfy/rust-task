# 故障排除

> 返回 [README](../README.md) · 相关：[日志说明](logging.md) · [配置参考](configuration.md)

| 问题 | 解决方案 |
|------|----------|
| 无法启动 | 检查配置文件路径是否正确 |
| 任务不执行 | 使用 `validate` 命令验证配置（默认只查结构与路径） |
| `run_as` 任务报「LogonUserW 失败」 | 口令或账户问题：`validate --verify-credentials` 确认凭据可用；用的是 `password_encrypted` 时，报「无法解密」说明密文不是本机生成，用 `user encrypt` 重新生成 |
| 任务在不预期的日期执行 | 检查 cron 星期字段：取值范围是 `1-7`（1=周日），周一至周五写 `2-6`，写 `0` 会校验失败 |
| 休眠唤醒后任务「少跑了一次」 | 默认语义是错过即丢弃（日志 WARN 会写明错过几个计划点）。需要唤醒后立刻补一次，给该任务配 `missed_run = "catchup"` |
| 程序执行失败 | 检查程序路径和执行权限 |
| 任务超时 | 调整 `timeout_secs` 参数；若配了 `sequential_interval_secs`，间隔等待也计入总耗时 |
| 任务耗时明显变长，或停服时任务被强杀 | 检查是否配了 `sequential_interval_secs`：间隔计入任务总耗时；停服最多等运行中任务 30 秒，超出即强杀进程，本轮剩余操作不执行 |
| 点了「停止服务」，日志里还有任务在启动 | 停机不会取消**已经派发、正在等并发许可**的任务（它们在日志里先计为「未完成」，只是还没真正开跑），会照常执行并计入 30 秒等待；超时未完成即强杀。要减少这种情况就调大 `concurrency_limit`（排队更少）或缩短任务自身耗时 |
| 服务无法安装 | 以管理员权限运行 |
| 日志无输出 | 检查 `[log]` 配置的 `console`/`file` 开关 |
| 日志里看不到任务程序自身的输出 | 默认不采集子进程 stdout/stderr（继承调度器标准流，服务态无控制台）。给该操作配 `debug = true` 即可把 stdout/stderr 分别落到 `<日志目录>/debug/<任务名>/` 并记一行 `[ACTION_OUTPUT]`（与 `no_wait = true` 冲突，此时改记 WARN 且不采集）；也可让程序自行重定向：`path = "cmd"`、`args = ["/c", "prog.exe > out.log 2>&1"]`。详见 [配置参考](configuration.md) 中 `debug` 说明 |

