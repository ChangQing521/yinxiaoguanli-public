$ErrorActionPreference = 'Stop'
$programPath = Join-Path $PSScriptRoot 'target\release\sound-library-native.exe'
$logoBuildPath = Join-Path $PSScriptRoot 'target\release\sound-library-native-logo.exe'
if ((Test-Path -LiteralPath $logoBuildPath) -and
    ((-not (Test-Path -LiteralPath $programPath)) -or
        (Get-Item -LiteralPath $logoBuildPath).LastWriteTimeUtc -gt (Get-Item -LiteralPath $programPath).LastWriteTimeUtc)) {
    $programPath = $logoBuildPath
}
if (-not (Test-Path -LiteralPath $programPath)) {
    throw '请先运行 cargo build -p sound-library-native --release，或提供带 Logo 的 release EXE'
}
Start-Process -FilePath $programPath -WorkingDirectory $PSScriptRoot
