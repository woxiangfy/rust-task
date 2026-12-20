# 项目结构

> 返回 [README](../README.md)

```
├── Cargo.toml           # 依赖与包元数据
├── build.rs             # 构建脚本：把 assets/icon.ico 编成资源链进 exe（缺 rc.exe 时降级）
├── LICENSE              # MIT 许可证
├── README.md            # 项目概览与编译运行说明
├── CHANGELOG.md         # 变更日志（按版本倒序）
├── docs\                # 用户文档（配置参考 / 命令行参考 / 日志说明 / 面板 / 故障排除 / 项目结构）
├── assets\              # icon.ico（多尺寸）、icon-256.png、panel.png、panel-no-service.png（面板截图）
├── tools\               # gen_icon.py 图标生成、bmp_to_png.py 预览图转换；package-release.ps1 / smoke-artifact.ps1 / e2e-service.ps1（打包、制品冒烟、服务 E2E）
├── tasks.toml           # 示例配置文件
├── .github/workflows/   # CI 门禁 / 服务 E2E / Release 流水线（ci.yml、e2e.yml、release.yml）
├── tests\               # 集成测试（端到端：启动 → 触发 → 停机）
│   └── scheduler_lifecycle.rs
└── src\                 # 51 个源文件（约 21k 行，含内联测试）
    ├── main.rs          # 二进制入口（仅调用 app::run_from_cli）
    ├── lib.rs           # 库入口：向集成测试暴露装配代码与配置/日志类型
    ├── app.rs           # 进程级编排：CLI 分发、运行时按需创建、调度器启动与停机收尾
    ├── cli.rs           # 命令行定义（clap）、参数解析与运行参数 Args（含 LoggerConfig 组装）
    ├── cmd.rs           # 本地命令模块根（validate / info / list / user encrypt）
    │   └── local.rs     # 本地命令的终端输出与口令加密
    ├── config.rs        # 配置结构、结构校验、路径告警契约（PathEnv）
    ├── cron_expr.rs     # Cron 表达式解析与触发时刻计算（自实现，Quartz 6 字段 + 可选年份）
    ├── boot.rs          # 开机触发：开机时刻读取、刚开机判定、按「程序启动 + N」排期
    ├── ui\              # 图形面板（无参启动）
    │   ├── mod.rs       # 入口：挂父控制台判断双击/命令行，开面板
    │   ├── window.rs    # 窗口类、消息循环、鼠标键盘事件、异步操作回调
    │   ├── paint.rs     # GDI 双缓冲自绘（后台位图/字体按尺寸+DPI 缓存，含 preview 测试）
    │   ├── style.rs     # 配色与布局矩形（绘制与命中测试共用）
    │   ├── actions.rs   # 操作定义、可用性判定、转发到 service.rs
    │   ├── model.rs     # 面板状态（全局，窗口过程用）
    │   └── scm.rs       # 服务状态查询转发 + 管理员判定/UAC 自提升
    │       ├── query.rs # QueryServiceStatusEx / QueryServiceConfigW 查询封装
    │       └── uac.rs   # ShellExecuteExW("runas") 自提权重启
    ├── scheduler\       # Cron 调度（装配与生命周期）
    │   ├── mod.rs       # Scheduler 结构、启动/停止、开机判定与登记、并发投递
    │   ├── tick.rs      # 一轮调度检查（开机触发 → 漏触发判定 → 锚点登记 → 到期投递）
    │   ├── trigger.rs   # cron 解析缓存、触发点计算、待触发计划、锚点推进（advance_anchor）
    │   ├── jitter.rs    # 抖动随机延迟（SplitMix64）
    │   ├── reload.rs    # 配置文件热重载（mtime + 失败签名，含 [log] 运行时开关）
    │   └── test_support.rs # 仅测试编译的夹具（临时目录、日志器、等待工具）
    ├── logger.rs        # 日志模块（控制台 + 文件 + 轮换 + text/json 行格式 + 事件日志旁路）
    ├── runtime.rs       # 服务/CLI 共用的启动装配与停机收尾（AssemblyObserver）
    ├── service.rs       # 服务管理根：SCM 原始 FFI 封装、服务名/显示名/描述常量
    │   ├── admin.rs     # install / uninstall / start / stop / restart / status
    │   └── runtime.rs   # 服务 dispatcher、SCM 状态上报（含停机 checkpoint 线程）、调度器生命周期
    ├── single_instance.rs # 具名互斥体单实例保护
    ├── path_resolver.rs # 相对路径程序自动匹配（Program Files/Users/PATH，结果缓存 60 秒）与 exe 目录定位
    ├── time.rs          # 时区配置、SchedulerTime（jiff ZonedDateTime）与运行时时间提供者
    ├── wchar.rs         # 宽字符（UTF-16）转换工具
    ├── win32\           # Win32 横切薄封装（与任务编排无关）
    │   ├── flags.rs     # 进程创建标志常量
    │   ├── cmdline.rs   # Windows 命令行引号规则
    │   ├── console.rs   # GUI 子系统挂回父终端（AttachConsole + 重绑标准句柄）
    │   ├── dpapi.rs     # DPAPI 加解密（password_encrypted）+ 自写 base64
    │   ├── event_log.rs # Windows 事件日志通道（RegisterEventSourceW / ReportEventW）
    │   ├── logon.rs     # LogonUserW 登录（凭据校验与 run_as 共用）
    │   ├── handle.rs    # SCM / 服务句柄与内核句柄 RAII（service、scm、task_executor 共用）
    │   ├── scm.rs       # SCM 只读查询（区分「未安装」与「拒绝访问」）
    │   ├── service_config.rs # 服务写入侧：启动类型 / 描述 / 失败恢复 / 延迟启动
    │   └── toolhelp.rs  # 进程/线程快照遍历
    └── task_executor.rs # 任务执行编排（TaskExecutor、超时、并发许可、串行间隔）
        ├── action.rs    # 单操作执行主线（路径解析、目标检查、跳过/超时分支、no_wait 启动）
        ├── process.rs   # 进程启动、PID 查询、进程树与 Job Object 终止
        ├── output.rs    # 输出解码（UTF-8/GBK）与退出结果处理
        ├── shutdown.rs  # 关闭命令/窗口消息优雅关闭编排
        ├── run_as.rs    # 指定用户身份执行（CreateProcessAsUserW，等待/不等待两条路径）
        └── run_as\      # ↑ 的子模块目录
            └── token.rs # 令牌准备、会话枚举、配置文件与环境块
```

