# Get the newest release of this port, rebuild from your own copy and install.
param([string]$GameDir)
$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
Set-Location $PSScriptRoot
$latest = (Invoke-RestMethod "https://api.github.com/repos/eendor/pirates-android-port/releases/latest").tag_name
$current = git tag --points-at HEAD
if ($current -contains $latest) { Write-Output "Already on $latest."; return }
Write-Output "Updating to $latest"
git fetch --tags origin
# Translated files are ignored by git, so switching versions leaves them alone.
git checkout --quiet $latest
& "$PSScriptRoot\build.ps1" -GameDir $GameDir -Install
