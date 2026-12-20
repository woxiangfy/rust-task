# 构建发布用 zip 与 SHA256 校验文件。
#
# 用法（在仓库根目录或任意目录执行均可）：
#   pwsh -NoProfile -ExecutionPolicy Bypass -File tools/package-release.ps1 -OutputDir "$env:RUNNER_TEMP\rust-task-dist"
#
# 前置条件：已经执行过 `cargo build --release --locked`，存在
# `target\release\rust-task.exe`（也可用 -ExePath 指定其他路径）。
#
# 产物（均落在 -OutputDir 下）：
#   <包名>-v<版本>-windows-x86_64.zip          发布包（exe + 示例配置 + 文档 + 资源 + LICENSE）
#   <包名>-v<版本>-windows-x86_64.zip.sha256   SHA256 校验文件（`<hash>  <zip 文件名>`）
#
# 在 GitHub Actions 中运行时会自动把 tag / zip / zip_name / checksum / sha256
# 追加写入 $env:GITHUB_OUTPUT；本地运行时只打印摘要。

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$OutputDir,

    [string]$ExePath = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# 子进程（cargo metadata 等）按 UTF-8 输出，统一解码避免中文 description 破坏 JSON
$OutputEncoding = [Text.UTF8Encoding]::new($false)
try {
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
} catch {
    # 无控制台句柄（极少见）时保持默认编码，不影响后续错误显式上抛
}
# 统一由脚本检查 $LASTEXITCODE，避免新版 PowerShell 在原生程序非零退出时直接抛异常
if (Test-Path variable:PSNativeCommandUseErrorActionPreference) {
    $PSNativeCommandUseErrorActionPreference = $false
}

$repoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path

# 读取 Cargo.toml 中的包名与版本：cargo metadata 是官方 JSON 输出，跨机器稳定
$metadataJson = & cargo metadata --locked --format-version 1 --no-deps
if ($LASTEXITCODE -ne 0) {
    throw "cargo metadata 失败（exit $LASTEXITCODE）"
}
$metadata = ($metadataJson | Out-String) | ConvertFrom-Json
$package = $metadata.packages[0]
$packageName = [string]$package.name
$version = [string]$package.version
if (-not $packageName -or -not $version) {
    throw "无法从 cargo metadata 读取包名/版本"
}

if ([string]::IsNullOrWhiteSpace($ExePath)) {
    $ExePath = Join-Path $repoRoot 'target\release\rust-task.exe'
} else {
    $ExePath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ExePath)
}
if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) {
    throw "找不到 release 可执行文件: $ExePath（请先运行 cargo build --release --locked）"
}

$outRoot = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDir)
New-Item -ItemType Directory -Path $outRoot -Force | Out-Null

$tag = "$packageName-v$version-windows-x86_64"
$zipName = "$tag.zip"
$zipPath = Join-Path $outRoot $zipName
$checksumPath = "$zipPath.sha256"
$stage = Join-Path $outRoot $tag

# 只清理本脚本自己生成的暂存目录（位于输出目录内、名称由包名/版本决定）
if (Test-Path -LiteralPath $stage) {
    Remove-Item -LiteralPath $stage -Recurse -Force
}
New-Item -ItemType Directory -Path $stage -Force | Out-Null

try {
    $requiredFiles = @('tasks.toml', 'README.md', 'CHANGELOG.md', 'LICENSE')
    $requiredDirs = @('docs', 'assets')

    foreach ($file in $requiredFiles) {
        $source = Join-Path $repoRoot $file
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
            throw "发布包缺少必需文件: $file"
        }
        Copy-Item -LiteralPath $source -Destination (Join-Path $stage $file)
    }
    foreach ($dir in $requiredDirs) {
        $source = Join-Path $repoRoot $dir
        if (-not (Test-Path -LiteralPath $source -PathType Container)) {
            throw "发布包缺少必需目录: $dir"
        }
        Copy-Item -LiteralPath $source -Destination (Join-Path $stage $dir) -Recurse
    }

    Copy-Item -LiteralPath $ExePath -Destination (Join-Path $stage "$packageName.exe")

    # 打包暂存目录内的顶层内容，解压后 exe 与 tasks.toml 直接位于根目录
    Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zipPath -Force

    $hash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    # 与 sha256sum 输出格式一致：两个空格分隔哈希与文件名，LF 结尾、无 BOM
    [IO.File]::WriteAllText($checksumPath, "$hash  $zipName`n", [Text.UTF8Encoding]::new($false))

    $outputs = [ordered]@{
        tag           = $tag
        zip           = $zipPath
        zip_name      = $zipName
        checksum      = $checksumPath
        checksum_name = "$zipName.sha256"
        sha256        = $hash
    }

    if ($env:GITHUB_OUTPUT) {
        $lines = foreach ($key in $outputs.Keys) { "$key=$($outputs[$key])" }
        [IO.File]::AppendAllText(
            $env:GITHUB_OUTPUT,
            (($lines -join "`n") + "`n"),
            [Text.UTF8Encoding]::new($false)
        )
    }

    Write-Host "发布包已生成: $zipPath"
    Write-Host "SHA256: $hash"
    Write-Host "校验文件: $checksumPath"
} finally {
    if (Test-Path -LiteralPath $stage) {
        Remove-Item -LiteralPath $stage -Recurse -Force
    }
}
