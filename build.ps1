# Translate your copy of the game and build the APK.
#   ./build.ps1 -GameDir "C:\Games\Sid Meier's Pirates!"
# Needs: Rust, Python with Pillow, a JDK, and the Android SDK and NDK
# (ANDROID_HOME, ANDROID_NDK_HOME and JAVA_HOME set).
param([string]$GameDir, [switch]$Install)
$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
$Root = $PSScriptRoot
Set-Location $Root

$Saved = Join-Path $Root "build\gamedir.txt"
if (!$GameDir -and (Test-Path $Saved)) { $GameDir = (Get-Content $Saved -Raw).Trim() }
if (!$GameDir) { throw "Pass -GameDir with the folder that holds Pirates!.exe and Assets" }
$GameDir = (Resolve-Path -LiteralPath $GameDir).Path
$Exe = Join-Path $GameDir "Pirates!.exe"
if (!(Test-Path -LiteralPath $Exe)) { throw "No Pirates!.exe in $GameDir" }
foreach ($v in "ANDROID_HOME", "ANDROID_NDK_HOME", "JAVA_HOME") {
    if (![Environment]::GetEnvironmentVariable($v)) { throw "Set the $v environment variable" }
}
New-Item -ItemType Directory -Force build | Out-Null
Set-Content $Saved $GameDir

# 1. Translate. The workspace needs a file in each shard before Cargo will run.
foreach ($i in 0..15) {
    $src = "crates\pirates_lifted_{0:d2}\src" -f $i
    New-Item -ItemType Directory -Force $src | Out-Null
    if (!(Test-Path "$src\lib.rs")) { Set-Content "$src\lib.rs" "" }
}
cargo run --release -p pe_analyzer -- $Exe build\pe_manifest.json
cargo run --release -p recomp_lifter --bin recomp_lifter -- $Exe build\pe_manifest.json

# 2. Compile for the phone.
rustup target add aarch64-linux-android
$Tools = "$env:ANDROID_NDK_HOME\toolchains\llvm\prebuilt\windows-x86_64\bin"
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = "$Tools\aarch64-linux-android24-clang.cmd"
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_AR = "$Tools\llvm-ar.exe"
$env:CARGO_TARGET_DIR = "$Root\target-android"
cargo build --profile android --target aarch64-linux-android -p pirates_runtime
Remove-Item Env:CARGO_TARGET_DIR

# 3. Package.
$BuildTools = (Get-ChildItem "$env:ANDROID_HOME\build-tools" | Sort-Object { [version]($_.Name -replace '-.*') } | Select-Object -Last 1).FullName
$Platform = (Get-ChildItem "$env:ANDROID_HOME\platforms" | Sort-Object { [int]($_.Name -replace '\D') } | Select-Object -Last 1).FullName
$Out = "$Root\build\apk"
New-Item -ItemType Directory -Force "$Out\res", "$Out\stage\lib\arm64-v8a" | Out-Null

$Logo = Join-Path $GameDir "Support\Images\PiratesLogo.gif"
if (!(Test-Path -LiteralPath $Logo)) {
    $Logo = "$Out\placeholder.png"
    python -c "import sys; from PIL import Image, ImageDraw; i = Image.new('RGBA', (256, 256), (10, 26, 54, 255)); ImageDraw.Draw(i).ellipse((48, 48, 208, 208), fill=(212, 175, 55, 255)); i.save(sys.argv[1])" $Logo
}
python "$Root\scripts\gen_icons.py" "$Out\res" $Logo
& "$BuildTools\aapt2.exe" compile --dir "$Out\res" -o "$Out\res.zip"
& "$BuildTools\aapt2.exe" link --manifest "$Root\android_apk\AndroidManifest.xml" -I "$Platform\android.jar" `
    --auto-add-overlay -R "$Out\res.zip" --min-sdk-version 24 --target-sdk-version 35 -o "$Out\unaligned.apk"
$So = "$Root\target-android\aarch64-linux-android\android\libpirates_recomp.so"
python -c "import sys, zipfile; zipfile.ZipFile(sys.argv[1], 'a', zipfile.ZIP_DEFLATED).write(sys.argv[2], 'lib/arm64-v8a/libpirates_recomp.so')" "$Out\unaligned.apk" $So
& "$BuildTools\zipalign.exe" -f -p 4 "$Out\unaligned.apk" "$Out\aligned.apk"
# The key stays in build\. Keep it, or Android will refuse the next update.
$Key = "$Out\debug.keystore"
if (!(Test-Path $Key)) {
    & "$env:JAVA_HOME\bin\keytool.exe" -genkeypair -keystore $Key -storepass android -alias androiddebugkey -keypass android -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=PiratesRecomp"
}
$Apk = "$Out\PiratesRecomp-arm64.apk"
& "$BuildTools\apksigner.bat" sign --ks $Key --ks-pass pass:android --key-pass pass:android --out $Apk "$Out\aligned.apk"
Write-Output "Built $Apk"
if ($Install) { adb install -r $Apk }
