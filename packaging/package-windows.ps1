# Usage:  .\packaging\package-windows.ps1 [-Profile local|prod]
# Settings:   packaging\profiles\<profile>.psd1  (URLs, committed)
# Paths:      -OcctToolDir/-DllDirs, else SPIXORD_OCCT_TOOL_DIR/SPIXORD_DLL_DIRS (';'-separated,
#             for CI), else packaging\paths.local.psd1 (gitignored).
param(
    [Alias("Profile")][ValidateSet("local","prod")]$BuildProfile = "local",
    [string]$OcctToolDir,
    [string[]]$DllDirs
)

$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot -Parent
$dist = Join-Path $root "dist"
$stage = Join-Path $dist "stage"

function Assert-LastExit($step) {
    if ($LASTEXITCODE -ne 0) { throw "$step failed with exit code $LASTEXITCODE" }
}

$settings = Import-PowerShellDataFile (Join-Path $PSScriptRoot "profiles\$BuildProfile.psd1")
foreach ($name in "AuthUrl", "AllowedOrigins") {
    if (-not $settings[$name] -or $settings[$name] -like "REPLACE_ME*") {
        throw "Set $name in packaging\profiles\$BuildProfile.psd1"
    }
}

$pathsFile = Join-Path $PSScriptRoot "paths.local.psd1"
$local = if (Test-Path $pathsFile) { Import-PowerShellDataFile $pathsFile } else { @{} }
if (-not $OcctToolDir) { $OcctToolDir = if ($env:SPIXORD_OCCT_TOOL_DIR) { $env:SPIXORD_OCCT_TOOL_DIR } else { $local.OcctToolDir } }
if (-not $DllDirs) {
    $DllDirs = if ($env:SPIXORD_DLL_DIRS) { $env:SPIXORD_DLL_DIRS -split ";" } else { @($local.DllDirs) }
}
if (-not $OcctToolDir) { throw "OcctToolDir not set: use packaging\paths.local.psd1 or SPIXORD_OCCT_TOOL_DIR" }
$OcctToolDir = (Resolve-Path $OcctToolDir).Path
$DllDirs = @($DllDirs | Where-Object { $_ } | ForEach-Object { (Resolve-Path $_).Path })

# The VC++ runtime DLLs the OCCT tool needs, from the installed Visual Studio.
$vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
if (Test-Path $vswhere) {
    $vs = & $vswhere -latest -products * -property installationPath
    $crt = Get-ChildItem (Join-Path $vs "VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT") -Directory -ErrorAction SilentlyContinue |
            Sort-Object FullName | Select-Object -Last 1
    if ($crt) { $DllDirs += $crt.FullName }
}

if (Test-Path $dist) { Remove-Item $dist -Recurse -Force }
New-Item -ItemType Directory -Force (Join-Path $stage "tools") | Out-Null

Push-Location $root # cargo reads .cargo\config.toml from here
try {
    # Baked into the executable through option_env!.
    $env:SPIXORD_AUTH_URL = $settings.AuthUrl
    $env:SPIXORD_ALLOWED_ORIGINS = $settings.AllowedOrigins
    cargo build --release --locked -p spixord-desktop
    Assert-LastExit "cargo build"

    Copy-Item "target\release\spixord-desktop.exe" (Join-Path $stage "Spixord.exe")
    Copy-Item "packaging\tools.json", "LICENSE-MIT", "LICENSE-APACHE" $stage

    cargo about generate --locked --fail -m "apps\desktop\Cargo.toml" `
        -c "packaging\about.toml" -o (Join-Path $stage "THIRD-PARTY.html") "packaging\about.hbs"
    Assert-LastExit "cargo about"

    $tools = Join-Path $stage "tools"
    Copy-Item (Join-Path $OcctToolDir "occt-step-translate.exe") $tools
    foreach ($dir in @($OcctToolDir) + $DllDirs) {
        Copy-Item (Join-Path $dir "*.dll") $tools -Force
    }

    # Smoke test: the staged tool must load without help from PATH.
    $savedPath = $env:Path
    $env:Path = "$env:SystemRoot\System32"
    try {
        $probe = Start-Process (Join-Path $tools "occt-step-translate.exe") -NoNewWindow -Wait -PassThru
    }
    finally { $env:Path = $savedPath }
    if ($probe.ExitCode -eq -1073741515) { # 0xC0000135, DLL not found
        throw "occt-step-translate.exe is missing DLLs; add their folders to DllDirs"
    }

    $metadata = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
    Assert-LastExit "cargo metadata"
    $version = ($metadata.packages | Where-Object name -eq "spixord-desktop").version

    $makensis = Join-Path ${env:ProgramFiles(x86)} "NSIS\makensis.exe"
    $setup = Join-Path $dist "SpixordSetup-$version.exe"
    & $makensis "/DVERSION=$version" "/DSTAGE=$stage" "/DOUTFILE=$setup" "packaging\installer.nsi"
    Assert-LastExit "makensis"

    Write-Host "Profile: $BuildProfile   Auth: $($settings.AuthUrl)"
    Write-Host "Installer: $setup"
    Write-Host "SHA256: $((Get-FileHash $setup -Algorithm SHA256).Hash)"
}
finally {
    Remove-Item Env:SPIXORD_AUTH_URL, Env:SPIXORD_ALLOWED_ORIGINS -ErrorAction SilentlyContinue
    Pop-Location
}