# Windows desktop dev helper. Run in a new PowerShell process (-File).
# All build settings are process-local. Never replace an existing drive.
[CmdletBinding()]
param(
    [string] $StorageRoot,
    [string] $IsolatedHome,
    [switch] $NoWatch,
    [switch] $CheckOnly
)

$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath (Split-Path $PSScriptRoot -Parent)
if ($env:OS -ne 'Windows_NT') { throw 'Use pnpm dev on macOS / Linux.' }
Get-PSDrive D -ErrorAction SilentlyContinue | Select-Object Name, @{n='FreeGB';e={[math]::Round($_.Free/1GB,2)}} | Out-Host

# Optional, explicit subst for a workstation without E:. Re-running this
# command after a reboot restores the mapping, not a permanent system change.
if ($StorageRoot) {
    $dir = Get-Item -LiteralPath $StorageRoot
    if (!$dir.PSIsContainer -or $dir.FullName -notmatch '^[a-z]:\\.' -or
        $dir.FullName -match '^[DE]:' -or ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'Choose an existing local build directory outside D: and E:.'
    }
    if (!(Get-PSDrive E -ErrorAction SilentlyContinue)) {
        subst.exe E: $dir.FullName
        if ($LASTEXITCODE) { throw 'Could not map build storage to E:.' }
    }
    $mapping = @(subst.exe) | Where-Object { $_ -match '^E:\\: => ' }
    if (!$mapping -or ($mapping -replace '^E:\\: => ', '') -ne $dir.FullName) {
        throw 'E: is already in use by a different drive. It was not changed.'
    }
}
$drive = Get-PSDrive E -ErrorAction SilentlyContinue
if (!$drive -or $drive.Free -lt 10GB) {
    throw 'E: needs 10 GiB free. If absent, pass -StorageRoot with an existing directory on a roomy drive.'
}
if ((subst.exe) -match '^E:\\: => D:') { throw 'Refusing an E: mapping backed by D:.' }
$env:CARGO_TARGET_DIR = 'E:\cargo-target\chimera-plusplus'
foreach ($dir in @('E:\cargo-target', $env:CARGO_TARGET_DIR)) {
    if ((Test-Path -LiteralPath $dir) -and ((Get-Item -LiteralPath $dir).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Choose a build folder without junctions: $dir"
    }
}
Write-Host ("Cargo: {0} ({1:N1} GiB free)" -f $env:CARGO_TARGET_DIR, ($drive.Free/1GB))
if (!$env:CARGO_BUILD_JOBS) { $env:CARGO_BUILD_JOBS = '2' }
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:CARGO_INCREMENTAL = '1'
$env:Path = "$HOME\.cargo\bin;$env:APPDATA\npm;$env:Path"

# Prefer an existing CMake; the VS component is not always on PATH.
if (!(Get-Command cmake.exe -ErrorAction SilentlyContinue)) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path -LiteralPath $vswhere) {
        $cmake = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -find 'Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe' | Select-Object -First 1
        if ($cmake) { $env:Path = "$(Split-Path $cmake);$env:Path" }
    }
}
foreach ($tool in @('node.exe', 'pnpm.cmd', 'cargo.exe', 'rustc.exe', 'cmake.exe')) {
    $path = (Get-Command $tool -CommandType Application | Select-Object -First 1).Source
    Write-Host "$tool -> $path"
}
if (!(Test-Path -LiteralPath 'node_modules\.bin\tauri.cmd')) {
    throw 'Install frontend dependencies first: pnpm install --frozen-lockfile'
}

if ($IsolatedHome) {
    $homePath = [IO.Path]::GetFullPath($IsolatedHome)
    if ($homePath -eq $HOME -or $homePath -eq [IO.Path]::GetPathRoot($homePath)) {
        throw 'Use a separate dev directory, not the normal user profile or drive root.'
    }
    # Some tools check explicit data directories before the test home.
    # Drop inherited overrides in this process only, so they use the
    # isolated defaults rather than editing the user's normal profiles.
    foreach ($name in @(
        'CODEBUDDY_CONFIG_DIR', 'WORKBUDDY_CONFIG_DIR', 'KIMI_CODE_HOME',
        'MINIMAX_DATA_DIR', 'MAVIS_DATA_DIR', 'HERMES_HOME', 'DSH_HOME',
        'PI_CONFIG_DIR', 'PI_CODING_AGENT_DIR', 'PI_CODING_AGENT_SESSION_DIR',
        'COPILOT_HOME', 'OPENCODE_DB', 'XDG_DATA_HOME'
    )) {
        [Environment]::SetEnvironmentVariable($name, $null, 'Process')
    }
    $env:CC_SWITCH_TEST_HOME = $homePath
    $env:CLAUDE_CONFIG_DIR = Join-Path $homePath '.claude'
    $env:CODEX_HOME = Join-Path $homePath '.codex'
    $env:WEBVIEW2_USER_DATA_FOLDER = Join-Path $homePath 'WebView'
    Write-Host "Development home: $homePath"
    if (!$CheckOnly) { [void][IO.Directory]::CreateDirectory($homePath) }
}
if ($CheckOnly) { return }
if (Get-NetTCPConnection -State Listen -LocalPort 3000 -ErrorAction SilentlyContinue) {
    throw 'Dev port 3000 is already in use. Close the other dev server first.'
}
$flags = @()
if ($NoWatch) { $flags += '--no-watch' }
& pnpm.cmd tauri dev @flags
exit $LASTEXITCODE
