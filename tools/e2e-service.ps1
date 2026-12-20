# 真实 Windows 服务 E2E：用发布包内的 rust-task.exe 走完整 SCM 生命周期。
#
# 用法（需要管理员权限，且**只能**在专用机器 / 一次性 CI runner 上运行）：
#   pwsh -NoProfile -ExecutionPolicy Bypass -File tools/e2e-service.ps1 -ZipPath <发布包.zip>
#
# 断言链路：
#   安装（manual）→ 启动 → 服务态任务每秒触发并采集 debug 输出 → 热重载新增任务
#   → 重启 → 停止（任务起止计数一致、无 FAILED）→ 原地更新为 auto → 卸载并从 SCM 消失。
#
# 安全保护：
#   - 服务名固定为 rust-task。开始前检查 SCM，若已存在同名服务立即中止，
#     绝不覆盖/注销本机正在使用的真实服务；
#   - 仅清理本次运行期间创建的服务（guard 已确认测试前不存在）；
#   - 配置与日志放在独立临时目录，成功时删除、失败时保留供上传排查。

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$ZipPath,

    [string]$WorkDir = "",

    [int]$TimeoutSecs = 30,

    [switch]$KeepWorkDir
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# rust-task.exe 输出 UTF-8 中文；统一子进程输出解码，保证日志与断言可读
$OutputEncoding = [Text.UTF8Encoding]::new($false)
try {
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
} catch {
    # 无控制台句柄时保持默认编码
}
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}

$ServiceName = 'rust-task'

function Invoke-Exe {
    param(
        [Parameter(Mandatory = $true)][string]$Exe,
        [Parameter(Mandatory = $true)][string[]]$Arguments,
        [string]$WorkingDirectory = ""
    )
    if ($WorkingDirectory) {
        Push-Location -LiteralPath $WorkingDirectory
    }
    try {
        $raw = & $Exe @Arguments 2>&1 | ForEach-Object { "$_" }
        $code = $LASTEXITCODE
    } finally {
        if ($WorkingDirectory) {
            Pop-Location
        }
    }
    [pscustomobject]@{
        ExitCode = $code
        Output   = (($raw | Out-String).Trim())
    }
}

function Invoke-ExeOk {
    param(
        [Parameter(Mandatory = $true)][string]$Exe,
        [Parameter(Mandatory = $true)][string[]]$Arguments,
        [Parameter(Mandatory = $true)][string]$What,
        [string]$WorkingDirectory = ""
    )
    $result = Invoke-Exe -Exe $Exe -Arguments $Arguments -WorkingDirectory $WorkingDirectory
    Write-Host "[$What] exit=$($result.ExitCode)"
    if ($result.Output) {
        Write-Host $result.Output
    }
    if ($result.ExitCode -ne 0) {
        throw "$What 失败（exit $($result.ExitCode)）:`n$($result.Output)"
    }
    return $result
}

function Test-ServiceExists {
    param([Parameter(Mandatory = $true)][string]$Name)
    return ($null -ne (Get-Service -Name $Name -ErrorAction SilentlyContinue))
}

function Wait-Until {
    param(
        [Parameter(Mandatory = $true)][string]$Description,
        [Parameter(Mandatory = $true)][scriptblock]$Condition,
        [int]$Seconds = 30,
        [int]$IntervalMs = 300
    )
    $deadline = [DateTime]::UtcNow.AddSeconds($Seconds)
    while ($true) {
        if (& $Condition) {
            return
        }
        if ([DateTime]::UtcNow -ge $deadline) {
            throw "等待超时（${Seconds}s）：$Description"
        }
        Start-Sleep -Milliseconds $IntervalMs
    }
}

function Get-ServiceState {
    param([Parameter(Mandatory = $true)][string]$Name)
    $svc = Get-Service -Name $Name -ErrorAction SilentlyContinue
    if ($null -eq $svc) {
        return ""
    }
    return [string]$svc.Status
}

function Wait-ServiceState {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][string]$Expected,
        [int]$Seconds = 30
    )
    $deadline = [DateTime]::UtcNow.AddSeconds($Seconds)
    while ($true) {
        $state = Get-ServiceState -Name $Name
        if ($state -eq $Expected) {
            return
        }
        if ([DateTime]::UtcNow -ge $deadline) {
            throw "等待服务 $Name 进入 $Expected 超时（当前状态: '$state'）"
        }
        Start-Sleep -Milliseconds 250
    }
}

$script:logFile = ""

function Read-SharedText {
    param([Parameter(Mandatory = $true)][string]$Path)
    # 服务日志/输出文件可能正被写句柄持有：默认 FileShare.Read 会发生共享冲突，
    # 显式允许读写与删除共享，确保轮询能读到最新内容
    $stream = [IO.FileStream]::new(
        $Path,
        [IO.FileMode]::Open,
        [IO.FileAccess]::Read,
        ([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete)
    )
    try {
        $reader = [IO.StreamReader]::new($stream, [Text.UTF8Encoding]::new($false), $true)
        try {
            return $reader.ReadToEnd()
        } finally {
            $reader.Dispose()
        }
    } finally {
        $stream.Dispose()
    }
}

function Get-LogText {
    if (-not $script:logFile -or -not (Test-Path -LiteralPath $script:logFile -PathType Leaf)) {
        return ""
    }
    try {
        return Read-SharedText -Path $script:logFile
    } catch {
        # 日志写者可能恰好在打开/截断文件，下一轮轮询重试
        return ""
    }
}

function Count-LogRegex {
    param([Parameter(Mandatory = $true)][string]$Pattern)
    $text = Get-LogText
    if (-not $text) {
        return 0
    }
    return [regex]::Matches(
        $text,
        $Pattern,
        [Text.RegularExpressions.RegexOptions]::Multiline
    ).Count
}

function Wait-LogRegex {
    param(
        [Parameter(Mandatory = $true)][string]$Description,
        [Parameter(Mandatory = $true)][string]$Pattern,
        [int]$Seconds = 30
    )
    Wait-Until -Description $Description -Seconds $Seconds -Condition {
        return ((Get-LogText) -match $Pattern)
    }
}

function New-TestConfig {
    param(
        [Parameter(Mandatory = $true)][string]$LogDir,
        [bool]$IncludeReload = $false
    )
    # TOML 基本字符串：反斜杠与引号需转义
    $escapedLogDir = $LogDir.Replace('\', '\\').Replace('"', '\"')
    $body = @"
[log]
console = false
file = true
directory = "$escapedLogDir"
level = "debug"
max_file_size_mb = 10
keep_files = 10
format = "text"
event_log = "off"

[tasks.e2e]
name = "e2e"
description = "E2E 服务实测：每秒触发并采集输出"
cron = ["* * * * * *"]
timeout_secs = 30

[[tasks.e2e.actions]]
path = "cmd"
args = ["/c", "echo", "e2e-ok"]
debug = true
"@
    if ($IncludeReload) {
        $body += @"

[tasks.e2e_reload]
name = "e2e_reload"
description = "E2E 热重载：运行中新增任务"
cron = ["* * * * * *"]
timeout_secs = 30

[[tasks.e2e_reload.actions]]
path = "cmd"
args = ["/c", "echo", "reload-ok"]
"@
    }
    return $body
}

function Remove-TestService {
    param([string]$Exe)

    $errors = @()
    if (-not (Test-ServiceExists -Name $ServiceName)) {
        return @()
    }

    Write-Host "[清理] 检测到残留的 $ServiceName 服务，尝试停止并卸载"
    if ($Exe -and (Test-Path -LiteralPath $Exe -PathType Leaf)) {
        $null = Invoke-Exe -Exe $Exe -Arguments @('server', 'stop')
    } else {
        try {
            Stop-Service -Name $ServiceName -Force -ErrorAction SilentlyContinue
        } catch {
            # 清理阶段尽力而为，下面会等待/校验最终状态
        }
    }
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    while ([DateTime]::UtcNow -lt $deadline) {
        $state = Get-ServiceState -Name $ServiceName
        if ($state -eq '' -or $state -eq 'Stopped') {
            break
        }
        Start-Sleep -Milliseconds 250
    }

    if ($Exe -and (Test-Path -LiteralPath $Exe -PathType Leaf)) {
        $null = Invoke-Exe -Exe $Exe -Arguments @('server', 'uninstall')
    } elseif (Get-Command Remove-Service -ErrorAction SilentlyContinue) {
        try {
            Remove-Service -Name $ServiceName -ErrorAction SilentlyContinue
        } catch {
            # 兜底分支：失败由下方存在性检查报告
        }
    } else {
        & sc.exe delete $ServiceName *> $null
    }
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (-not (Test-ServiceExists -Name $ServiceName)) {
            return @()
        }
        Start-Sleep -Milliseconds 250
    }

    # 兜底：guard 已确认测试前不存在同名服务，因此可安全删除本测试创建的服务
    if (Get-Command Remove-Service -ErrorAction SilentlyContinue) {
        try {
            Stop-Service -Name $ServiceName -Force -ErrorAction SilentlyContinue
        } catch { }
        try {
            Remove-Service -Name $ServiceName -ErrorAction SilentlyContinue
        } catch { }
    } else {
        & sc.exe delete $ServiceName *> $null
    }
    Start-Sleep -Milliseconds 800
    if (Test-ServiceExists -Name $ServiceName) {
        $errors += "清理临时服务失败：服务 $ServiceName 仍存在于 SCM"
    }
    return $errors
}

$zipFull = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ZipPath)
if (-not (Test-Path -LiteralPath $zipFull -PathType Leaf)) {
    throw "找不到发布包: $zipFull"
}

# 保护性检查必须在任何写操作之前：只允许在「测试前不存在 rust-task 服务」的机器上跑
if (Test-ServiceExists -Name $ServiceName) {
    throw "检测到本机已存在服务 '$ServiceName'。为避免覆盖/注销正在使用的真实服务，E2E 中止；请在一次性 Windows runner 或专用测试机运行。"
}

$tempBase = if ($WorkDir) {
    $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($WorkDir)
} elseif ($env:RUNNER_TEMP) {
    $env:RUNNER_TEMP
} else {
    [IO.Path]::GetTempPath()
}
New-Item -ItemType Directory -Path $tempBase -Force | Out-Null
$runDir = Join-Path $tempBase ("run-" + [DateTime]::UtcNow.ToString('yyyyMMdd-HHmmss') + "-" + [guid]::NewGuid().ToString('N').Substring(0, 6))
$pkgDir = Join-Path $runDir 'pkg'
$workDir = Join-Path $runDir 'work'
$logDir = Join-Path $runDir 'logs'
$configPath = Join-Path $workDir 'tasks.toml'
$exe = Join-Path $pkgDir 'rust-task.exe'

$failure = $null
$cleanupErrors = @()
$startedAt = [DateTime]::UtcNow

try {
    New-Item -ItemType Directory -Path $runDir, $workDir, $logDir -Force | Out-Null
    Expand-Archive -LiteralPath $zipFull -DestinationPath $pkgDir -Force
    if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
        throw "发布包解压后找不到 rust-task.exe: $exe"
    }
    $script:logFile = Join-Path $logDir 'rust_task.log'

    [IO.File]::WriteAllText(
        $configPath,
        (New-TestConfig -LogDir $logDir -IncludeReload $false),
        [Text.UTF8Encoding]::new($false)
    )

    # 1) 安装（manual，方便后面显式验证 start/stop 和原地更新）
    $install = Invoke-ExeOk -Exe $exe -Arguments @('server', 'install', '--config', $configPath, '--start-type', 'manual') -What '安装服务'
    if ($install.Output -notmatch 'Service installed successfully') {
        throw "安装服务输出缺少成功标记:`n$($install.Output)"
    }
    $status = Invoke-ExeOk -Exe $exe -Arguments @('server', 'status') -What '查询安装后状态'
    if ($status.Output -notmatch '\(Manual\)') {
        throw "安装后启动类型应为 Manual:`n$($status.Output)"
    }

    # 2) 启动并等待服务态任务真实执行 + debug 输出落盘
    $null = Invoke-ExeOk -Exe $exe -Arguments @('server', 'start') -What '启动服务'
    Wait-ServiceState -Name $ServiceName -Expected 'Running' -Seconds $TimeoutSecs
    Wait-LogRegex -Description '任务 e2e 成功结束' -Pattern '\[TASK_END\] 任务: e2e \| 状态: SUCCESS' -Seconds $TimeoutSecs
    Wait-LogRegex -Description '采集输出路径日志' -Pattern '\[ACTION_OUTPUT\] 任务: e2e' -Seconds $TimeoutSecs
    Wait-Until -Description 'debug stdout 文件包含 e2e-ok' -Seconds $TimeoutSecs -Condition {
        $debugDir = Join-Path $logDir 'debug\e2e'
        if (-not (Test-Path -LiteralPath $debugDir -PathType Container)) {
            return $false
        }
        $files = @(Get-ChildItem -LiteralPath $debugDir -Filter '*.out.log' -File -ErrorAction SilentlyContinue)
        foreach ($file in $files) {
            try {
                if ((Read-SharedText -Path $file.FullName) -match 'e2e-ok') {
                    return $true
                }
            } catch {
                # 文件可能仍在写入，下一轮重试
            }
        }
        return $false
    }

    # 3) 服务态热重载：新增每秒任务，无需重启即开始执行
    Start-Sleep -Milliseconds 1100
    $tmpConfig = "$configPath.tmp"
    [IO.File]::WriteAllText(
        $tmpConfig,
        (New-TestConfig -LogDir $logDir -IncludeReload $true),
        [Text.UTF8Encoding]::new($false)
    )
    Copy-Item -LiteralPath $tmpConfig -Destination $configPath -Force
    Remove-Item -LiteralPath $tmpConfig -Force
    Wait-LogRegex -Description '热重载新增任务 e2e_reload 成功结束' -Pattern '\[TASK_END\] 任务: e2e_reload \| 状态: SUCCESS' -Seconds $TimeoutSecs

    # 4) 重启：任务继续执行且产生新一轮服务启动日志
    $reloadEndsBefore = Count-LogRegex -Pattern '\[TASK_END\] 任务: e2e_reload \| 状态: SUCCESS'
    $serverStartsBefore = Count-LogRegex -Pattern '\[SERVER\] 服务启动'
    $null = Invoke-ExeOk -Exe $exe -Arguments @('server', 'restart') -What '重启服务'
    Wait-ServiceState -Name $ServiceName -Expected 'Running' -Seconds $TimeoutSecs
    Wait-Until -Description '重启后服务重新启动并继续执行 e2e_reload' -Seconds $TimeoutSecs -Condition {
        $startsNow = Count-LogRegex -Pattern '\[SERVER\] 服务启动'
        $endsNow = Count-LogRegex -Pattern '\[TASK_END\] 任务: e2e_reload \| 状态: SUCCESS'
        return ($startsNow -gt $serverStartsBefore) -and ($endsNow -gt $reloadEndsBefore)
    }

    # 5) 停止：检查服务进入 STOPPED，且每个任务的起止计数一致（停机等待运行中任务收尾）
    $null = Invoke-ExeOk -Exe $exe -Arguments @('server', 'stop') -What '停止服务'
    Wait-ServiceState -Name $ServiceName -Expected 'Stopped' -Seconds $TimeoutSecs
    Wait-LogRegex -Description '服务停止日志' -Pattern '\[SERVER\] 服务停止' -Seconds $TimeoutSecs
    $logText = Get-LogText
    if ($logText -match '状态: FAILED') {
        throw "日志中出现 FAILED，E2E 任务不应失败:`n$logText"
    }
    foreach ($task in @('e2e', 'e2e_reload')) {
        $escapedTask = [regex]::Escape($task)
        $starts = Count-LogRegex -Pattern ("\[TASK_START\] 任务: $escapedTask\r?$")
        $ends = Count-LogRegex -Pattern ("\[TASK_END\] 任务: $escapedTask \| 状态: SUCCESS")
        if ($starts -lt 1) {
            throw "任务 $task 从未开始执行（日志:`n$logText）"
        }
        if ($starts -ne $ends) {
            throw "停机后任务 $task 起止计数不一致（start=$starts, end=$ends），可能存在未收尾任务:`n$logText"
        }
    }

    # 6) 原地更新：服务已存在时 install 必须更新而非删除重建，并应用新的启动类型
    $reinstall = Invoke-ExeOk -Exe $exe -Arguments @('server', 'install', '--config', $configPath, '--start-type', 'auto') -What '原地更新服务'
    if ($reinstall.Output -notmatch 'updated in place successfully') {
        throw "原地更新输出缺少 updated in place 标记:`n$($reinstall.Output)"
    }
    $status2 = Invoke-ExeOk -Exe $exe -Arguments @('server', 'status') -What '查询更新后状态'
    if ($status2.Output -notmatch '\(Auto\)') {
        throw "原地更新后启动类型应为 Auto:`n$($status2.Output)"
    }
    if ($status2.Output -notmatch '\(Stopped\)') {
        throw "原地更新后服务应保持停止状态:`n$($status2.Output)"
    }

    # 7) 卸载：服务必须从 SCM 完全消失
    $uninstall = Invoke-ExeOk -Exe $exe -Arguments @('server', 'uninstall') -What '卸载服务'
    if ($uninstall.Output -notmatch 'Service uninstalled successfully') {
        throw "卸载服务输出缺少成功标记:`n$($uninstall.Output)"
    }
    Wait-Until -Description '服务从 SCM 注销' -Seconds $TimeoutSecs -Condition {
        return (-not (Test-ServiceExists -Name $ServiceName))
    }
} catch {
    $failure = $_
    Write-Host "E2E 失败: $($_.Exception.Message)"
    if ($script:logFile -and (Test-Path -LiteralPath $script:logFile -PathType Leaf)) {
        try {
            $tail = @(Get-Content -LiteralPath $script:logFile -Tail 40 -ErrorAction SilentlyContinue) -join "`n"
            if ($tail) {
                Write-Host "服务日志末尾（最多 40 行）:`n$tail"
            }
        } catch {
            # 仅用于诊断，读取失败不覆盖原始异常
        }
    }
} finally {
    try {
        $cleanupErrors = @(Remove-TestService -Exe $exe)
    } catch {
        $cleanupErrors += "清理异常: $($_.Exception.Message)"
    }

    $keep = $KeepWorkDir -or ($null -ne $failure) -or ($cleanupErrors.Count -gt 0)
    if ($keep) {
        Write-Host "保留 E2E 工作目录: $runDir"
    } elseif (Test-Path -LiteralPath $runDir) {
        Remove-Item -LiteralPath $runDir -Recurse -Force
    }
}

if ($null -ne $failure) {
    if ($cleanupErrors.Count -gt 0) {
        Write-Host ("清理错误:`n" + ($cleanupErrors -join "`n"))
    }
    throw $failure
}
if ($cleanupErrors.Count -gt 0) {
    throw ("E2E 清理失败:`n" + ($cleanupErrors -join "`n"))
}

$elapsed = [math]::Round(([DateTime]::UtcNow - $startedAt).TotalSeconds, 1)
Write-Host "E2E 服务生命周期测试通过（耗时 ${elapsed}s）: 安装 → 启动/触发/采集 → 热重载 → 重启 → 停止 → 原地更新 → 卸载"
