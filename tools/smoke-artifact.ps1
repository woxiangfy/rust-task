# 发布包制品冒烟：验证 zip 结构、校验和，并直接运行包内 rust-task.exe。
#
# 用法：
#   pwsh -NoProfile -ExecutionPolicy Bypass -File tools/smoke-artifact.ps1 -ZipPath <发布包.zip>
#
# 覆盖内容（不需要管理员权限，不触碰 SCM）：
#   1. zip 内包含 exe、示例配置、README / CHANGELOG / LICENSE、docs 与 assets；
#   2. 相邻 `<zip>.sha256`（存在或显式指定时）与实际哈希、包名一致；
#   3. `--version` / `--help` / `validate` / `info` / `list` 在发布 exe 上可用；
#   4. 坏配置下 `validate` 返回非零退出码，确保失败不会静默成功。

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$ZipPath,

    [string]$ChecksumPath = "",

    [switch]$KeepExtract
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# rust-task.exe 输出 UTF-8 中文；统一子进程输出解码，保证断言与日志可读
$OutputEncoding = [Text.UTF8Encoding]::new($false)
try {
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
} catch {
    # 无控制台句柄时保持默认编码
}
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}

function Invoke-Tool {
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

function Assert-ExitZero {
    param(
        [Parameter(Mandatory = $true)]$Result,
        [Parameter(Mandatory = $true)][string]$What
    )
    if ($Result.ExitCode -ne 0) {
        throw "$What 失败（exit $($Result.ExitCode)）:`n$($Result.Output)"
    }
}

$zipFull = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ZipPath)
if (-not (Test-Path -LiteralPath $zipFull -PathType Leaf)) {
    throw "找不到发布包: $zipFull"
}
$zipLeaf = [IO.Path]::GetFileName($zipFull)

# 校验和：显式指定时必须存在；默认查找相邻 `<zip>.sha256`，不存在则警告跳过
$checksumFull = ""
if ([string]::IsNullOrWhiteSpace($ChecksumPath)) {
    $candidate = "$zipFull.sha256"
    if (Test-Path -LiteralPath $candidate -PathType Leaf) {
        $checksumFull = $candidate
    } else {
        Write-Warning "未找到校验文件 $zipLeaf.sha256，跳过校验和比对"
    }
} else {
    $checksumFull = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ChecksumPath)
    if (-not (Test-Path -LiteralPath $checksumFull -PathType Leaf)) {
        throw "找不到校验文件: $checksumFull"
    }
}

if ($checksumFull) {
    $actualHash = (Get-FileHash -LiteralPath $zipFull -Algorithm SHA256).Hash.ToLowerInvariant()
    $line = (Get-Content -LiteralPath $checksumFull -Raw).Trim()
    $parts = @($line -split '\s+' | Where-Object { $_ -ne '' })
    if ($parts.Count -lt 2) {
        throw "校验文件格式无效（应形如 `<sha256>  <zip 文件名>`）: $checksumFull"
    }
    $expectedHash = $parts[0].ToLowerInvariant()
    if ($expectedHash -ne $actualHash) {
        throw "SHA256 不匹配: 期望 $expectedHash，实际 $actualHash"
    }
    if ($parts[1] -ne $zipLeaf) {
        throw "校验文件中的文件名与发布包不一致: 期望 $zipLeaf，实际 $($parts[1])"
    }
    Write-Host "SHA256 校验通过: $actualHash"
}

$tempBase = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { [IO.Path]::GetTempPath() }
$extractRoot = Join-Path $tempBase ("rust-task-smoke-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $extractRoot -Force | Out-Null
$passed = $false

try {
    Expand-Archive -LiteralPath $zipFull -DestinationPath $extractRoot -Force

    $requiredEntries = @(
        'rust-task.exe',
        'tasks.toml',
        'README.md',
        'CHANGELOG.md',
        'LICENSE',
        'docs/configuration.md',
        'docs/cli-reference.md',
        'docs/logging.md',
        'docs/panel.md',
        'docs/troubleshooting.md',
        'docs/project-structure.md',
        'assets/icon.ico',
        'assets/icon-256.png',
        'assets/panel.png',
        'assets/panel-no-service.png'
    )
    foreach ($entry in $requiredEntries) {
        $full = Join-Path $extractRoot ($entry.Replace('/', '\'))
        if (-not (Test-Path -LiteralPath $full)) {
            throw "发布包缺少条目: $entry"
        }
    }

    $exe = Join-Path $extractRoot 'rust-task.exe'
    $pkgWorkDir = $extractRoot

    $version = Invoke-Tool -Exe $exe -Arguments @('--version')
    Assert-ExitZero -Result $version -What 'rust-task --version'
    if ($version.Output -notmatch 'rust-task\s+\d+\.\d+\.\d+') {
        throw "版本输出格式不符合预期:`n$($version.Output)"
    }

    $help = Invoke-Tool -Exe $exe -Arguments @('--help')
    Assert-ExitZero -Result $help -What 'rust-task --help'
    foreach ($keyword in @('validate', 'info', 'list', 'server')) {
        if ($help.Output -notmatch [regex]::Escape($keyword)) {
            throw "--help 输出缺少子命令 ${keyword}:`n$($help.Output)"
        }
    }

    $validate = Invoke-Tool -Exe $exe -Arguments @('validate', '--config', 'tasks.toml') -WorkingDirectory $pkgWorkDir
    Assert-ExitZero -Result $validate -What 'validate 示例配置'
    if ($validate.Output -notmatch '配置验证通过') {
        throw "validate 未输出通过信息:`n$($validate.Output)"
    }

    $info = Invoke-Tool -Exe $exe -Arguments @('info', '--config', 'tasks.toml') -WorkingDirectory $pkgWorkDir
    Assert-ExitZero -Result $info -What 'info 示例配置'
    if ([string]::IsNullOrWhiteSpace($info.Output)) {
        throw 'info 未产生任何输出'
    }

    $list = Invoke-Tool -Exe $exe -Arguments @('list', '--config', 'tasks.toml') -WorkingDirectory $pkgWorkDir
    Assert-ExitZero -Result $list -What 'list 示例配置'
    if ([string]::IsNullOrWhiteSpace($list.Output)) {
        throw 'list 未产生任何输出'
    }

    # 负例：非法 cron 必须让 validate 以非零退出，供脚本/流水线判定发布包不会静默成功
    $badConfig = Join-Path $extractRoot 'bad.tasks.toml'
    $badBody = @"
[tasks.bad]
name = "bad"
cron = ["not-a-cron"]

[[tasks.bad.actions]]
path = "cmd"
"@
    [IO.File]::WriteAllText($badConfig, $badBody, [Text.UTF8Encoding]::new($false))
    $bad = Invoke-Tool -Exe $exe -Arguments @('validate', '--config', $badConfig)
    if ($bad.ExitCode -eq 0) {
        throw "坏配置的 validate 不应返回 0:`n$($bad.Output)"
    }
    if ([string]::IsNullOrWhiteSpace($bad.Output)) {
        throw '坏配置的 validate 未输出任何错误信息'
    }

    $passed = $true
    Write-Host "制品冒烟通过: $($version.Output)"
    Write-Host "  validate: 通过；info/list: 通过；坏配置退出码: $($bad.ExitCode)"
} finally {
    if (-not $passed) {
        Write-Host "制品冒烟失败，保留解压目录便于排查: $extractRoot"
    } elseif (-not $KeepExtract -and (Test-Path -LiteralPath $extractRoot)) {
        Remove-Item -LiteralPath $extractRoot -Recurse -Force
    }
}
