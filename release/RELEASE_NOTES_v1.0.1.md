Hotfix for v1.0.0.

- Fixes a crash on first launch in the game-data downloader. The hand-written JNI function table had two layout errors (a misplaced field-function block and a missing `GetObjectArrayElement` slot), which shifted later entries by one, so the exception check actually invoked `DeleteWeakGlobalRef` with an invalid reference and ART aborted the process. The table now matches the NDK `jni.h` layout exactly and is covered by offset assertions.
- Adds an on-screen progress bar for the first-launch game-data download (previously the screen stayed black while downloading).
- Game data 1.0.0 was incomplete: it shipped only the exe and FPK archives, missing the loose `Assets` files the game loads by path — `Sounds` samples (no audio) and `Bink` movies (no intros/cutscenes). Game data is now version 1.1.0 (1,435,560,821 bytes, 1,342 files, SHA-256 `6904191aa1c568bb1c41d220879d364005002d37d8962120a24c9c63a40c45e6`) with the full `Assets` tree, served from https://huggingface.co/rodnee/pirates-android-gamefiles. Existing installs update automatically and keep their saves.
- The updater now preserves the `Saves` folder across game-data updates.
- APK bumped to versionCode 4 (0.3.1) so it installs cleanly over v1.0.0.

Requires Android 7.0 (API 24)+, arm64-v8a, OpenGL ES 3.0+ and internet access on first launch.
