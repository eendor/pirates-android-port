First publishable standalone build.

- APK is lean and contains no game data.
- On first launch the app reads `version.json` from this release (or the Hugging Face mirror), downloads `gamefiles.zip` from the mirror into app-private storage, verifies the archive SHA-256 and every packaged file, then boots straight into the game.
- Later launches check for a newer game-data version and update automatically, keeping a working install if the network or a mirror fails.
- Game data mirror: https://huggingface.co/rodnee/pirates-android-gamefiles
- Game data version: 1.0.0, 851,073,464 bytes, SHA-256 `160cdcd43b2df664b15f30acc2f9e69296f08618f9f43983d72200e4beea2c38`.

Requires Android 7.0 (API 24)+, arm64-v8a, OpenGL ES 3.0+ and internet access on first launch.
