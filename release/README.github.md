# Pirates! (2004) on Android — standalone APK + auto-downloaded game data

[![Platform](https://img.shields.io/badge/Android-ARM64%20(API%2024%2B)-3DDC84?logo=android&logoColor=white)](https://github.com/eendor/pirates-android-port/releases)
[![Game data mirror](https://img.shields.io/badge/Game%20data-Hugging%20Face-FFD21E?logo=huggingface&logoColor=black)](https://huggingface.co/rodnee/pirates-android-gamefiles)
[![Release](https://img.shields.io/github/v/release/eendor/pirates-android-port?include_prereleases)](https://github.com/eendor/pirates-android-port/releases)

An unofficial, work-in-progress port of *Sid Meier's Pirates!* (2004) to Android.
A translator turns the game's x86 program into Rust, and a runtime stands in for
Windows, Direct3D 9, Miles audio and Bink video.

**The APK is standalone.** It ships no game files. On first launch it fetches
the game data from the mirror, verifies every file against the hashed manifest,
and starts the game immediately — no manual folder setup. Subsequent launches
check GitHub releases for a newer game-data version and update automatically.

Not affiliated with or endorsed by Firaxis Games, 2K or Take-Two. You are
responsible for owning a legitimate copy of the game.

## Download and play

1. Install `PiratesRecomp-arm64.apk` from
   [GitHub Releases](https://github.com/eendor/pirates-android-port/releases).
2. Open it. The first run downloads ~851 MB of game data from the mirror and
   then boots straight into the game. Keep the screen on and use Wi-Fi.
3. Later versions of the game data are picked up automatically.

- **Game data mirror (Hugging Face):**
  [gamefiles.zip](https://huggingface.co/rodnee/pirates-android-gamefiles/resolve/main/gamefiles.zip)
  · [version.json](https://huggingface.co/rodnee/pirates-android-gamefiles/resolve/main/version.json)
- **Update manifest:** `version.json` attached to each
  [GitHub release](https://github.com/eendor/pirates-android-port/releases/latest/download/version.json).

## Requirements

- 64-bit Arm Android phone or tablet, API 24+ (Android 7.0+), OpenGL ES 3.0+
- ~1 GB of free internal storage for the game data and saves
- Internet access on first launch (and for game-data updates)

Developed against one build of `Pirates!.exe` (SHA-256
`6e88b90e4e2e30248d9e4de747b521cc03822b7ffeb214fd272b8ad1817447c9`). Other
builds, possibly including some store versions, may not work.

## Controls

- Touch moves the pointer; lifting your finger clicks. A second finger
  right-clicks. Three fingers open the keyboard.
- During sailing, battles, duels and dancing a larger copy of the game's keypad
  appears in the bottom-right corner.
- The Back gesture sends Escape.

## Build from source

```powershell
git clone https://github.com/eendor/pirates-android-port
cd pirates-android-port
./build.ps1 -GameDir "C:\path\to\your\game"
```

Requirements: Windows with PowerShell 7.4+, Git, Rust, Python 3 with Pillow and
ffmpeg, a JDK, the Android SDK (build-tools and a platform) and the NDK, with
`JAVA_HOME`, `ANDROID_HOME` and `ANDROID_NDK_HOME` set.

The packaging used for the published build is reproducible:

```powershell
python scripts/package_release.py   # rebuild release/gamefiles.zip + version.json
pwsh -NoProfile -File build_apk.ps1 # lean APK (no game data bundled)
```

Edit `release/mirrors.json` first to point at your own mirror and GitHub repo;
the script regenerates `crates/pirates_runtime/src/update/config.rs` from it.
Upload `release/gamefiles.zip` and `release/version.json` to the mirror, attach
`version.json` and the APK to a GitHub release, and the auto-update flow is live.

## State of the port

Tested on one phone (Mali-G76). Menus, movies, loading, sailing and ship battles
run. It has not been played through to the end. Performance is CPU-limited:
before the latest speed changes, sailing and battles ran at about 20–30 fps.
