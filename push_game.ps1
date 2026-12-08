# Copy your game files to your own phone over adb (once, after the first install).
# Movies are converted first (needs ffmpeg). Requires PowerShell 7.4 or newer.
#Requires -Version 7.4
param([string]$GameDir)
$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
Set-Location $PSScriptRoot
if (!$GameDir) { $GameDir = (Get-Content build\gamedir.txt -Raw).Trim() }
$App = "com.pirates.recomp"
New-Item -ItemType Directory -Force build\movies\Assets\Bink | Out-Null
python scripts\convert_videos.py (Join-Path $GameDir "Assets\Bink") build\movies\Assets\Bink
adb shell run-as $App mkdir -p files
tar -cf - -C $GameDir "Pirates!.exe" Assets | adb exec-in run-as $App tar -xf - -C files
tar -cf - -C build\movies Assets | adb exec-in run-as $App tar -xf - -C files
Write-Output "Game files copied."
