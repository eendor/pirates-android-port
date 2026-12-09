Second hotfix on top of v1.0.1. Game data unchanged (1.1.0); existing installs keep their saves and do not re-download.

- Performance: removed the game's 31 ms frame pacing (its delay helpers are bypassed), built with fat LTO and a single codegen unit, deepened the present queue, and pinned the guest and renderer threads to separate big cores. Sailing scenes that previously sat at ~31 fps now measure 47–60 fps depending on scene load.
- Graphics: town NPCs whose normals live in a separate vertex stream rendered as pure-black silhouettes. Models with all-zero normals now fall back to unlit material colour, so their textures show.
- Removed diagnostic logging added while investigating the v1.0.1 audio/intro issues.
- APK bumped to versionCode 5 (0.3.2).

Requires Android 7.0 (API 24)+, arm64-v8a, OpenGL ES 3.0+ and internet access on first launch.
