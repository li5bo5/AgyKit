# AgyKit 纯 Rust + Slint 单文件便携版打包脚本
# 流程：强杀 AgyKit 旧进程 -> 零警告 clippy -> cargo test -> cargo build --release -> 归档唯一单文件 exe

$ErrorActionPreference = "Stop"

$RustRoot = Split-Path -Parent $PSScriptRoot
$CargoToml = Join-Path $RustRoot "Cargo.toml"

# 从 Cargo.toml 提取版本号
$VersionMatch = Select-String -Path $CargoToml -Pattern '^\s*version\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $VersionMatch) {
    throw "[打包] 无法从 Cargo.toml 读取版本号"
}
$Version = $VersionMatch.Matches[0].Groups[1].Value.Trim()
Write-Host "[打包] 目标版本: v$Version"

# 1. 终结可能占用输出文件的 AgyKit 旧进程
Write-Host "[打包] 检查并终结可能运行中的 AgyKit 旧进程..."
Stop-Process -Name "AgyKit*" -Force -ErrorAction SilentlyContinue

# 2. 零警告硬门禁：clippy + 全量单元测试
$prevRustFlags = $env:RUSTFLAGS
$env:RUSTFLAGS = "-D warnings"
try {
    Write-Host "[打包] 执行 cargo clippy (零警告门禁)..."
    cargo clippy --manifest-path $CargoToml --all-targets
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[打包] 执行 cargo test..."
    cargo test --manifest-path $CargoToml
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    # 3. 构建 Release 单文件版本
    Write-Host "[打包] 开始构建 AgyKit v$Version Release 版本..."
    cargo build --release --manifest-path $CargoToml
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally {
    if ($null -eq $prevRustFlags) {
        Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
    } else {
        $env:RUSTFLAGS = $prevRustFlags
    }
}

# 4. 清空 release-portable 并归档唯一带版本号 exe
$ReleaseExe = Join-Path $RustRoot "target\release\AgyKit.exe"
if (-not (Test-Path $ReleaseExe)) {
    throw "[打包] 未找到 Release 产物: $ReleaseExe"
}

$PortableDir = Join-Path $RustRoot "release-portable"
New-Item -ItemType Directory -Force -Path $PortableDir | Out-Null
Get-ChildItem -Path $PortableDir -Force | Remove-Item -Recurse -Force

$PortableExe = Join-Path $PortableDir "AgyKit-v$Version.exe"
Copy-Item -Path $ReleaseExe -Destination $PortableExe -Force

$Info = Get-Item $PortableExe
$SizeMb = [Math]::Round($Info.Length / 1MB, 2)
Write-Host "[打包] 单文件便携版已生成: $($Info.FullName)"
Write-Host "[打包] 文件大小: $SizeMb MB ($($Info.Length) 字节)"
Write-Host "[打包] 更新时间: $($Info.LastWriteTime)"
