# SPDX-License-Identifier: GPL-2.0-or-later
#
# Innkeep installer for Windows. Builds from source.
#
#   irm https://raw.githubusercontent.com/AdmittingHen/Innkeep/main/install.ps1 | iex
#   .\install.ps1               (from a checkout: builds that checkout)
#   .\install.ps1 -Uninstall
#
# What it does:
#   1. Installs Git, the Microsoft C++ Build Tools and Rust with winget, if missing.
#      (Rust on Windows needs Microsoft's linker. The Build Tools need a
#      Visual Studio licence; Community is free for individuals and open source.)
#   2. Gets the source (this checkout, or clones/updates %LOCALAPPDATA%\Innkeep\src).
#   3. Builds and installs the `innkeep` command into %USERPROFILE%\.cargo\bin.
#   4. Downloads the UEFI firmware (for Windows and other UEFI guests) from
#      the latest release into %APPDATA%\Innkeep\firmware.
#
# Options and environment:
#   -Yes              answer yes to every question   (or $env:INNKEEP_YES = 1)
#   -Uninstall        remove the `innkeep` command   (or $env:INNKEEP_UNINSTALL = 1)
#   -Agent            inside a VM: install only the guest agent and start it
#                     at login (x86: needs the virtio-win vioserial driver)
#   -NoFirmware       leave the firmware alone
#   $env:INNKEEP_SRC  where to clone the source
#   $env:INNKEEP_REF  branch or tag to build (default main)

[CmdletBinding()]
param(
    [switch]$Yes,
    [switch]$Uninstall,
    [switch]$Agent,
    [switch]$NoFirmware
)

$ErrorActionPreference = 'Stop'
$RepoUrl = 'https://github.com/AdmittingHen/Innkeep.git'
$SrcDir = if ($env:INNKEEP_SRC) { $env:INNKEEP_SRC } else { Join-Path $env:LOCALAPPDATA 'Innkeep\src' }
$Ref = if ($env:INNKEEP_REF) { $env:INNKEEP_REF } else { 'main' }
if ($env:INNKEEP_YES -eq '1') { $Yes = $true }
if ($env:INNKEEP_UNINSTALL -eq '1') { $Uninstall = $true }

function Say($msg)  { Write-Host "==> $msg" -ForegroundColor Cyan }
function Warn($msg) { Write-Host "warning: $msg" -ForegroundColor Yellow }
function Die($msg)  { Write-Host "error: $msg" -ForegroundColor Red; throw $msg }
function Have($cmd) { [bool](Get-Command $cmd -ErrorAction SilentlyContinue) }

function Ask($question) {
    if ($Yes) { return $true }
    $reply = Read-Host "$question [y/N]"
    return $reply -match '^(y|yes)$'
}

# Reload PATH from the registry so tools installed by winget are visible now.
function Update-SessionPath {
    $machine = [Environment]::GetEnvironmentVariable('Path', 'Machine')
    $user = [Environment]::GetEnvironmentVariable('Path', 'User')
    $env:Path = "$machine;$user"
    $cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    if ((Test-Path $cargoBin) -and ($env:Path -notlike "*$cargoBin*")) { $env:Path = "$cargoBin;$env:Path" }
}

function Winget-Install($id, $extra = @()) {
    if (-not (Have winget)) {
        Die "winget is not available. Install 'App Installer' from the Microsoft Store, or install $id yourself."
    }
    Say "Installing $id with winget"
    & winget install --id $id --exact --source winget --accept-package-agreements --accept-source-agreements @extra
    if ($LASTEXITCODE -ne 0) { Die "winget could not install $id (exit code $LASTEXITCODE)" }
    Update-SessionPath
}

function Test-MsvcTools {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path $vswhere)) { return $false }
    $found = & $vswhere -products * -latest -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    return [bool]$found
}

Update-SessionPath

if ($Uninstall) {
    if ((Have cargo) -and ((cargo install --list) -match '^innkeep-cli ')) {
        cargo uninstall innkeep-cli
        if ((cargo install --list) -match '^innkeep-manager ') { cargo uninstall innkeep-manager }
        Say "innkeep removed. The source in $SrcDir was left in place."
    } else {
        Say 'innkeep is not installed through cargo; nothing to do.'
    }
    return
}

# ---- 1. Tools ------------------------------------------------------------------

if (-not (Have git)) {
    if (Ask 'Git is missing. Install it with winget?') { Winget-Install 'Git.Git' } else { Die 'Git is required.' }
}

if (-not (Test-MsvcTools)) {
    Warn 'The Microsoft C++ Build Tools are missing. Rust needs them to link programs on Windows.'
    Warn 'This is a large download (several GB) and Windows will ask for administrator approval.'
    if (Ask 'Install Visual Studio Build Tools with the C++ workload using winget?') {
        Winget-Install 'Microsoft.VisualStudio.2022.BuildTools' @(
            '--override', '--passive --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended'
        )
        if (-not (Test-MsvcTools)) { Die 'The C++ Build Tools still were not found. Restart and run this again.' }
    } else {
        Die 'The C++ Build Tools are required. See https://rust-lang.github.io/rustup/installation/windows-msvc.html'
    }
}

if (-not (Have cargo)) {
    if (Ask 'Rust is missing. Install it (rustup) with winget?') {
        Winget-Install 'Rustlang.Rustup'
        if (-not (Have cargo)) { & rustup default stable; Update-SessionPath }
    } else {
        Die 'Rust is required. Install it from https://rustup.rs and run this again.'
    }
}
if (-not (Have cargo)) { Die 'cargo still was not found. Open a new terminal and run this again.' }
Say "Using $(cargo --version)"

# ---- 2. Source -------------------------------------------------------------------

$scriptDir = if ($PSCommandPath) { Split-Path -Parent $PSCommandPath } else { $null }
if ($scriptDir -and (Test-Path (Join-Path $scriptDir 'crates\innkeep-cli\Cargo.toml'))) {
    $Src = $scriptDir
    Say "Building the checkout in $Src"
} else {
    $Src = $SrcDir
    if (Test-Path (Join-Path $Src '.git')) {
        Say "Updating $Src"
        git -C $Src fetch --depth 1 origin $Ref
        if ($LASTEXITCODE -ne 0) { Die 'git fetch failed' }
        git -C $Src checkout -q FETCH_HEAD
    } else {
        Say "Downloading the source to $Src"
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Src) | Out-Null
        git clone --depth 1 --branch $Ref $RepoUrl $Src
        if ($LASTEXITCODE -ne 0) { Die 'git clone failed' }
    }
}

# ---- 3. Build and install ---------------------------------------------------------

if ($Agent) {
    Say 'Building the Innkeep guest agent'
    cargo install --locked --path (Join-Path $Src 'crates\innkeep-agent') --force
    if ($LASTEXITCODE -ne 0) { Die 'the agent failed to build' }
    $agentExe = Join-Path $env:USERPROFILE '.cargo\bin\innkeep-agent.exe'
    $startup = [Environment]::GetFolderPath('Startup')
    $lnk = (New-Object -ComObject WScript.Shell).CreateShortcut((Join-Path $startup 'Innkeep agent.lnk'))
    $lnk.TargetPath = $agentExe
    $lnk.WindowStyle = 7
    $lnk.Save()
    Start-Process $agentExe -WindowStyle Hidden
    Say 'Done: the agent runs now and at every login. On x86 VMs it needs the vioserial driver from virtio-win; on Windows on Arm VMs it uses the USB serial port.'
    exit 0
}

Say 'Building Innkeep (the first build takes a few minutes)'
cargo install --locked --path (Join-Path $Src 'crates\innkeep-cli') --force
if ($LASTEXITCODE -ne 0) { Die 'the build failed' }
Say 'Building the Innkeep manager app'
cargo install --locked --path (Join-Path $Src 'crates\innkeep-manager') --force
if ($LASTEXITCODE -ne 0) { Die 'the manager app failed to build' }

$bin = Join-Path $env:USERPROFILE '.cargo\bin\innkeep.exe'
if (-not (Test-Path $bin)) { Die 'build finished but innkeep.exe was not found' }

Say "Installed: $bin"
if (-not $NoFirmware) {
    $data = if ($env:INNKEEP_HOME) { $env:INNKEEP_HOME } else { Join-Path $env:APPDATA 'Innkeep' }
    $fw = Join-Path $data 'firmware'
    if ((Test-Path (Join-Path $fw 'CLOUDHV.fd')) -and (Test-Path (Join-Path $fw 'arm64\AAVMF_CODE.fd'))) {
        Say "UEFI firmware already in $fw"
    } else {
        Say 'Downloading the UEFI firmware from the latest release'
        $tgz = Join-Path $env:TEMP 'innkeep-firmware.tar.gz'
        try {
            Invoke-WebRequest -UseBasicParsing -OutFile $tgz `
                'https://github.com/AdmittingHen/Innkeep/releases/latest/download/innkeep-firmware.tar.gz'
            New-Item -ItemType Directory -Force -Path $fw | Out-Null
            tar -xzf $tgz -C $fw
            if ($LASTEXITCODE -ne 0) { throw 'tar failed' }
            Remove-Item $tgz -ErrorAction SilentlyContinue
            Say "UEFI firmware: $fw"
        } catch {
            Warn "no firmware download yet ($_). UEFI guests need it: build it on Linux with tools/firmware/build-ovmf.sh and build-aavmf.sh, and copy it to $fw"
        }
    }
}
& $bin backends
$hvp = Get-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform -ErrorAction SilentlyContinue
if ($hvp -and $hvp.State -ne 'Enabled') {
    Warn 'For full-speed VMs, turn on the Windows Hypervisor Platform (as administrator), then restart:'
    Warn '  Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform'
}
Say 'Try it:  innkeep run --demo, or open the app: innkeep-manager   (open a new terminal first if they are not found)'
