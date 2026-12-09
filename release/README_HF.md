---
license: other
library_name: other
tags:
- game-data
- android
- sid-meiers-pirates
- static-recompilation
---

# Sid Meier's Pirates! (2004) — Android game data mirror

Game-data payload for the lean, standalone APK of
[eendor/pirates-android-port](https://github.com/eendor/pirates-android-port).

The APK contains no game files. On first launch it reads `version.json` from
GitHub releases (this repo is the fallback), downloads `gamefiles.zip` from
here into app-private storage, verifies its SHA-256 and every packaged file,
then boots straight into the game. Later launches check for a newer version
and update the data the same way.

## Files

| File | Purpose |
| --- | --- |
| `gamefiles.zip` | `Pirates!.exe` + `Assets/Pak0.FPK` … `Pak8.FPK`, `Assets/lang0.FPK` (ZIP_STORED, ~851 MB) |
| `version.json` | Update manifest: version, byte sizes and SHA-256 of the archive and each file, plus mirror URLs |

Direct links:

- https://huggingface.co/rodnee/pirates-android-gamefiles/resolve/main/gamefiles.zip
- https://huggingface.co/rodnee/pirates-android-gamefiles/resolve/main/version.json

Not affiliated with or endorsed by Firaxis Games, 2K or Take-Two. You are
responsible for owning a legitimate copy of the game.
