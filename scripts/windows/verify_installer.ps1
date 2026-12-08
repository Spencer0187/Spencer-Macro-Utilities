# Run only on a disposable Windows release runner, not a user's existing install.
param(
    [Parameter(Mandatory=$true)][string]$Installer,
    [Parameter(Mandatory=$true)][string]$PayloadDir
)
$ErrorActionPreference = 'Stop'
$installerPath = (Resolve-Path -LiteralPath $Installer).Path
$payload = (Resolve-Path -LiteralPath $PayloadDir).Path
$install = Join-Path $env:TEMP ("smu-install-test-" + [Guid]::NewGuid().ToString("N"))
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
        throw 'Installer changed the existing profile.'
    }
}
function Assert-RuntimeMatches {
    foreach ($file in Get-ChildItem -LiteralPath $payload -File -Recurse) {
        $relative = [IO.Path]::GetRelativePath($payload, $file.FullName)
        $target = Join-Path $install $relative
        if ((Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash -ne
            (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash) {
            throw "Installed payload differs: $relative"
        }
    }
    Assert-SettingsPreserved
}
try {
    foreach ($phase in @('fresh install', 'reinstall')) {
        $process = Start-Process -FilePath $installerPath -ArgumentList @(
            '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART',
            '/NOCLOSEAPPLICATIONS', '/NORESTARTAPPLICATIONS', '/NOICONS',
            ('/DIR="' + $install + '"')
        ) -PassThru -Wait
        if ($process.ExitCode -ne 0) { throw "$phase failed: $($process.ExitCode)" }
        Assert-RuntimeMatches
    }
    $uninstaller = Join-Path $install 'unins000.exe'
    $process = Start-Process -FilePath $uninstaller -ArgumentList @(
        '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART'
    ) -PassThru -Wait
    if ($process.ExitCode -ne 0) { throw "Uninstall failed: $($process.ExitCode)" }
    if (Test-Path -LiteralPath (Join-Path $install 'Spencer-Macro-Utilities.exe')) {
        throw 'Uninstall left the runtime executable behind.'
    }
    Assert-SettingsPreserved
    Write-Host 'Install, reinstall, byte comparison, uninstall and profile preservation passed.'
} finally {
    if ($createdSettings) {
        Remove-Item -LiteralPath $settings -Force -ErrorAction SilentlyContinue
    }
    if ($createdDirectory -and (Test-Path -LiteralPath $settingsDir) -and
        -not @(Get-ChildItem -LiteralPath $settingsDir -Force).Count) {
        Remove-Item -LiteralPath $settingsDir -ErrorAction SilentlyContinue
    }
}
