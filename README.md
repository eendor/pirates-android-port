# Pirates! (2004) on Android: a static recompilation port

An unofficial, work-in-progress port of the PC game *Sid Meier's Pirates!* to
Android. A translator turns the game's x86 program into Rust, and a runtime
stands in for Windows, Direct3D 9, Miles audio and Bink video.

**This repository contains no game files and no game code.** You need your own
copy of the game. The build translates it on your machine, and the result stays
there. Please don't share the APK or the translated sources: they are the game.

Not affiliated with or endorsed by Firaxis Games, 2K or Take-Two.

## Requirements

- Windows with PowerShell 7.4+, Git, Rust, Python 3 with Pillow, ffmpeg
- A JDK, the Android SDK (build-tools and a platform) and the NDK, with
  `JAVA_HOME`, `ANDROID_HOME` and `ANDROID_NDK_HOME` set
- A 64-bit Arm Android phone with USB or wireless debugging
- An installed copy of the game

Developed against one build of `Pirates!.exe`
(SHA-256 `6e88b90e4e2e30248d9e4de747b521cc03822b7ffeb214fd272b8ad1817447c9`).
Other builds, possibly including some store versions, may not work.

## Build and play

```powershell
git clone https://github.com/eendor/pirates-android-port
cd pirates-android-port
./build.ps1 -GameDir "C:\path\to\your\game" -Install
./push_game.ps1
```

The first build takes a while. The scripts have not yet been run from a fresh
clone on a second machine, so expect to fix a path or a tool version.

## Updating

`./update.ps1` checks for a newer release here, then rebuilds from your copy
and installs it. Your saves are kept.

## Controls

- Touch moves the pointer; lifting your finger clicks. A second finger
  right-clicks. Three fingers open the keyboard.
- During sailing, battles, duels and dancing, a larger copy of the game's keypad
  appears in the bottom-right corner.
- The Back gesture sends Escape.

## State of the port

Tested on one phone (Mali-G76). Menus, movies, loading, sailing and ship battles
run. It has not been played through to the end.

Performance is limited by the CPU. Before the latest speed changes, sailing and
battles ran at about 20-30 fps.
