#requires -Version 5.1
<#
GeZi 构建脚本 —— Windows 入口
构建 Rust + Tauri 应用（gezi-tauri/app），默认产出可直接运行/分发的执行物。
旧的 .NET WPF 工程（src/）已不再由本脚本构建。
#>

[CmdletBinding()]
param(
    [Alias('t')][string]$Target,
    [Alias('a')][string]$Arch,
    [Alias('c')][string]$Config = 'Release',
    [Alias('h')][switch]$Help
)

$ErrorActionPreference = 'Stop'
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$AppDir = Join-Path $ScriptDir 'gezi-tauri/app'

function Show-Usage {
    @'
用法: .\build.ps1 [选项]

  -t <target>   目标平台: windows | macos | linux（别名 win / osx）
                省略则自动识别当前系统
  -a <arch>     架构: x64 | arm64
                省略则自动识别当前 CPU
  -c <config>   Release（默认）| Debug
  -h            显示本帮助

输出:
  output\build\<target>.<arch>\   中间编译产物（cargo target）
  output\target\<target>.<arch>\  最终执行物（.msi / .exe / .app ...）
'@
}

if ($Help) { Show-Usage; exit 0 }

function Normalize-Target([string]$v) {
    switch -Regex ($v.ToLowerInvariant()) {
        '^(windows|win)$'          { return 'windows' }
        '^(macos|osx|darwin|mac)$' { return 'macos' }
        '^linux$'                  { return 'linux' }
        default                    { return '' }
    }
}

function Normalize-Arch([string]$v) {
    switch -Regex ($v.ToLowerInvariant()) {
        '^(x64|amd64|x86_64)$' { return 'x64' }
        '^(arm64|aarch64)$'    { return 'arm64' }
        default                { return '' }
    }
}

function Detect-Target {
    if ($IsMacOS) { return 'macos' }
    if ($IsLinux) { return 'linux' }
    return 'windows'
}

function Detect-Arch {
    try {
        $oa = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
        switch ($oa.ToString()) {
            'X64'   { return 'x64' }
            'Arm64' { return 'arm64' }
        }
    } catch {}
    switch ($env:PROCESSOR_ARCHITECTURE) {
        'AMD64' { return 'x64' }
        'ARM64' { return 'arm64' }
        default { return '' }
    }
}

if ([string]::IsNullOrWhiteSpace($Target)) {
    $Target = Detect-Target
    Write-Host "自动识别目标平台: $Target"
} else {
    $original = $Target
    $Target = Normalize-Target $Target
    if (-not $Target) { throw "不支持的目标平台 '$original'" }
}

if ([string]::IsNullOrWhiteSpace($Arch)) {
    $Arch = Detect-Arch
    if (-not $Arch) { throw "无法识别当前架构，请用 -a 指定" }
    Write-Host "自动识别架构: $Arch"
} else {
    $original = $Arch
    $Arch = Normalize-Arch $Arch
    if (-not $Arch) { throw "不支持的架构 '$original'" }
}

if ($Config -notin @('Release', 'Debug')) {
    throw "配置只能是 Release 或 Debug（收到 '$Config'）"
}

$RustTarget = switch ("$Target.$Arch") {
    'macos.arm64'   { 'aarch64-apple-darwin' }
    'macos.x64'     { 'x86_64-apple-darwin' }
    'windows.x64'   { 'x86_64-pc-windows-msvc' }
    'windows.arm64' { 'aarch64-pc-windows-msvc' }
    'linux.x64'     { 'x86_64-unknown-linux-gnu' }
    'linux.arm64'   { 'aarch64-unknown-linux-gnu' }
    default         { throw "不支持的组合 $Target.$Arch" }
}

if (-not (Test-Path (Join-Path $AppDir 'package.json'))) {
    throw "未找到 Tauri 工程 $AppDir"
}
if (-not (Get-Command node -ErrorAction SilentlyContinue)) {
    throw "未找到 node，请先安装 Node.js"
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "未找到 cargo，请先安装 Rust 工具链"
}

$BuildDir = Join-Path $ScriptDir "output/build/$Target.$Arch"
$TargetDir = Join-Path $ScriptDir "output/target/$Target.$Arch"
New-Item -ItemType Directory -Force -Path (Join-Path $ScriptDir 'output/build'), $TargetDir | Out-Null

# 复用既有编译缓存：首次把 app\target 迁到约定目录。
$AppTarget = Join-Path $AppDir 'target'
if (-not (Test-Path $BuildDir) -and (Test-Path $AppTarget)) {
    Move-Item -Path $AppTarget -Destination $BuildDir
}
New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null

$CurrentTarget = Detect-Target
$CurrentArch = Detect-Arch
if ($Target -eq $CurrentTarget -and $Arch -eq $CurrentArch) {
    $HostBuild = $true
    $TauriArgs = @()
    $BundleSub = 'release'
} else {
    $HostBuild = $false
    $TauriArgs = @('--target', $RustTarget)
    $BundleSub = "$RustTarget/release"
    if (Get-Command rustup -ErrorAction SilentlyContinue) {
        $installed = & rustup target list --installed
        if (-not ($installed -contains $RustTarget)) {
            throw "未安装 Rust target '$RustTarget'，请运行: rustup target add $RustTarget"
        }
    }
    Write-Warning "跨平台构建: 需要对应平台的交叉工具链（Tauri 不保证可直接交叉）"
}

if ($Config -eq 'Debug') {
    $TauriArgs += '--debug'
    $BundleSub = $BundleSub -replace 'release$', 'debug'
}

Write-Host "目标:     $Target.$Arch  (Rust target: $RustTarget)"
Write-Host "配置:     $Config"
Write-Host "中间产物: $BuildDir"
Write-Host "最终产物: $TargetDir"

Write-Host "开始构建（Tauri）..."
Push-Location $AppDir
try {
    $env:CARGO_TARGET_DIR = $BuildDir
    & npm run tauri -- build @TauriArgs
    if ($LASTEXITCODE -ne 0) { throw "Tauri 构建失败（exit $LASTEXITCODE）" }
} finally {
    Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    Pop-Location
}

$BundleRoot = Join-Path $BuildDir "$BundleSub/bundle"
if (-not (Test-Path $BundleRoot)) {
    throw "未找到打包产物目录 $BundleRoot"
}

$copied = 0
$exts = @('.app', '.dmg', '.msi', '.exe', '.deb', '.rpm', '.AppImage')
foreach ($sub in @('macos', 'dmg', 'msi', 'nsis', 'deb', 'appimage')) {
    $dir = Join-Path $BundleRoot $sub
    if (Test-Path $dir) {
        Get-ChildItem -Path $dir -Force | ForEach-Object {
            if ($exts -contains $_.Extension) {
                $dst = Join-Path $TargetDir $_.Name
                if (Test-Path $dst) { Remove-Item $dst -Recurse -Force }
                Copy-Item -Path $_.FullName -Destination $TargetDir -Recurse -Force
                $copied++
            }
        }
    }
}

Write-Host ""
Write-Host "完成。最终产物（$copied 项）位于: $TargetDir"
Get-ChildItem -Path $TargetDir | Format-Table Name, Length
