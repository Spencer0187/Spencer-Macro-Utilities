# Run only on a disposable Windows release runner, not an existing user installation.
param(
    [Parameter(Mandatory=$true)][string]$Installer,
    [Parameter(Mandatory=$true)][string]$PayloadDir
)
$ErrorActionPreference = 'Stop'
$installerPath = (Resolve-Path -LiteralPath $Installer).Path
$payload = (Resolve-Path -LiteralPath $PayloadDir).Path
$root = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Programs/Spencer Macro Utilities'
$install = Join-Path $root 'Spencer-Macro-Utilities'
$registry = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\SpencerMacroUtilities'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Spencer Macro Utilities.lnk'
if ((Test-Path -LiteralPath $root) -or (Test-Path -LiteralPath $registry) -or (Test-Path -LiteralPath $shortcut)) {
    throw 'Refusing to test against an existing SMU installation.'
}
$settingsDir = Join-Path $env:LOCALAPPDATA 'Spencer Macro Utilities'
$settings = Join-Path $settingsDir 'SMCSettings.json'
$createdSettings = $false
$createdDirectory = -not (Test-Path -LiteralPath $settingsDir)
if (-not (Test-Path -LiteralPath $settings)) {
    New-Item -ItemType Directory -Force $settingsDir | Out-Null
    Set-Content -LiteralPath $settings -Value '{"installer_test":true}' -Encoding UTF8
    $createdSettings = $true
}
$settingsHash = (Get-FileHash -LiteralPath $settings -Algorithm SHA256).Hash
function Assert-SettingsPreserved {
    if ((Get-FileHash -LiteralPath $settings -Algorithm SHA256).Hash -ne $settingsHash) {
        throw 'Launcher changed the existing profile.'
    }
}
function Assert-RuntimeMatches {
    foreach ($file in Get-ChildItem -LiteralPath $payload -File -Recurse) {
        $relative = $file.FullName.Substring($payload.Length + 1)
        $target = Join-Path $install $relative
        if ((Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash -ne
            (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash) {
            throw "Installed payload differs: $relative"
        }
    }
    Assert-SettingsPreserved
}
function Invoke-Launcher([string]$path, [string[]]$arguments) {
    $process = Start-Process -FilePath $path -ArgumentList $arguments -PassThru -Wait
    if ($process.ExitCode -ne 0) { throw "Launcher failed: $($process.ExitCode)" }
}
try {
    Invoke-Launcher $installerPath @('--install-only', '--quiet')
    Assert-RuntimeMatches
    $uninstaller = Join-Path $root 'SMU-Uninstall.exe'
    if ((Get-FileHash $uninstaller).Hash -ne (Get-FileHash $installerPath).Hash) {
        throw 'Installed launcher is not the exact signed release binary.'
    }
    $marker = Join-Path $root 'SMU-Installation.txt'
    $stamp = (Get-Item -LiteralPath $marker).LastWriteTimeUtc
    Invoke-Launcher $installerPath @('--install-only', '--quiet')
    Assert-RuntimeMatches
    if ((Get-Item -LiteralPath $marker).LastWriteTimeUtc -ne $stamp) {
        throw 'Same-version launcher unexpectedly reinstalled SMU.'
    }
    Set-Content -LiteralPath (Join-Path $install 'assets/LSANS.TTF') -Value 'corrupted fixture'
    Invoke-Launcher $installerPath @('--install-only', '--quiet')
    Assert-RuntimeMatches
    if (-not (Test-Path -LiteralPath $registry) -or -not (Test-Path -LiteralPath $shortcut)) {
        throw 'Native Installed Apps or Start Menu registration is missing.'
    }
    Invoke-Launcher $uninstaller @('--uninstall', '--quiet')
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    while ((Test-Path -LiteralPath $root) -and [DateTime]::UtcNow -lt $deadline) {
        Start-Sleep -Milliseconds 100
    }
    if ((Test-Path -LiteralPath $root) -or (Test-Path -LiteralPath $registry) -or (Test-Path -LiteralPath $shortcut)) {
        throw 'Uninstall left the runtime or shell registration behind.'
    }
    Assert-SettingsPreserved
    Write-Host 'Install, same-version relaunch, repair, uninstallation, native registration and profile preservation passed.'
} finally {
    if (Test-Path -LiteralPath (Join-Path $root 'SMU-Installation.txt')) {
        Invoke-Launcher $installerPath @('--uninstall', '--quiet')
    }
    if ($createdSettings) {
        Remove-Item -LiteralPath $settings -Force -ErrorAction SilentlyContinue
    }
    if ($createdDirectory -and (Test-Path -LiteralPath $settingsDir) -and
        -not @(Get-ChildItem -LiteralPath $settingsDir -Force).Count) {
        Remove-Item -LiteralPath $settingsDir -ErrorAction SilentlyContinue
    }
}
