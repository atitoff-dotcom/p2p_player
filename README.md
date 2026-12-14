# AudioBook P2P Player

Cross-platform audiobook player written in Rust with a [Slint](https://slint.dev/) UI, supporting **Desktop (Windows / Linux / macOS)** and **Android (API 26+)**.

## Features

- **Audio Engine**: Built on `symphonia` and `opus-rs` (MP3, AAC/M4B, Ogg/Vorbis, Opus) with pitch-preserving time-stretching (`timestretch.rs`), loudness normalization (`loudnorm.rs`), and lock-free ring-buffer playback (`cpal` on desktop, `AAudio` on Android).
- **Library Scanner & Persistence**: Smart folder/tag grouping (`scanner.rs`), chapter extraction, and automatic playback progress tracking (`storage.rs`).
- **Signed Offline Catalog**: Memory-mapped, Zstd-compressed, Ed25519-verified `.abidx.zst` catalog with fast SIMD substring search (`catalog.rs`).
- **Built-in P2P Downloads**: Integrated BitTorrent engine powered by `librqbit` (`p2p.rs`, `p2p_engine.rs`, `net_probe.rs`).
- **Android Integration**: Foreground `PlaybackService`, media notifications, and headset/Bluetooth media button controls (`android_media.rs`, `android/src/`).

## Project Structure

```text
├── src/
│   ├── lib.rs              # Shared GUI/application logic (cdylib + rlib)
│   ├── gui_main.rs         # Desktop GUI entry point (audiobook-gui)
│   ├── main.rs             # CLI scanner & catalog benchmark (audiobook-cli)
│   ├── audio.rs            # Audio playback & decoding pipeline
│   ├── loudnorm.rs         # Loudness normalization
│   ├── timestretch.rs      # Playback speed control
│   ├── opus_meta.rs        # Opus/Ogg metadata & chapters
│   ├── drivers/            # Platform audio backends (cpal, AAudio)
│   ├── catalog.rs          # .abidx.zst catalog loader & search
│   ├── scanner.rs          # Local audiobook library scanner
│   ├── storage.rs          # Config, library cache & progress persistence
│   ├── p2p.rs              # P2P manager & UI bridge
│   ├── p2p_engine.rs       # librqbit session & download engine
│   ├── net_probe.rs        # Network / tracker diagnostics
│   └── android_media.rs    # JNI bridge for Android PlaybackService
├── ui/app.slint            # Slint UI definition
├── android/                # Android resources & Java PlaybackService
├── pics/                   # App icons (PNG, ICO, RC)
├── tests/                  # Integration tests
├── build_android.ps1       # Unified Android APK build script (debug/release)
└── setup_android.ps1       # Windows Android SDK/NDK/JDK 17 bootstrap script
```

## Building

### Prerequisites

- Rust toolchain (`rustup`, Edition 2021)
- On Linux: `libasound2-dev` and `pkg-config` (for `cpal`)

### Desktop (GUI & CLI)

```bash
# Run desktop GUI
cargo run --release --bin audiobook-gui

# Run CLI library scanner
cargo run --release --bin audiobook-cli -- /path/to/audiobooks

# Run catalog search test (uses AUDIOBOOK_CATALOG env var or path argument)
cargo run --release --bin audiobook-cli -- --test-real-catalog /path/to/catalog.abidx.zst
```

### Android APK (Windows PowerShell)

1. Install JDK 17, Android SDK (API 34, build-tools 34.0.0), and NDK 27 (or run `.\setup_android.ps1`).
2. Add the Rust Android target and `cargo-apk`:
   ```powershell
   rustup target add aarch64-linux-android
   cargo install cargo-apk
   ```
3. Generate a signing keystore (keep it out of git):
   ```powershell
   keytool -genkey -v -keystore audiobook-release.keystore -alias audiobook -keyalg RSA -keysize 2048 -validity 10000
   ```
4. Build and sign the APK:
   ```powershell
   $env:KEYSTORE_PASSWORD = "your_password"
   # Optional: $env:KEYSTORE_PATH, $env:KEY_PASSWORD, $env:ANDROID_HOME, $env:JAVA_HOME, $env:ANDROID_NDK_HOME
   .\build_android_release.ps1
   # or .\build_android_debug.ps1
## GitHub Actions (CI & Releases)

- **CI** (`.github/workflows/ci.yml`): runs `cargo check --all-targets` and `cargo test` on Ubuntu and Windows for every push and PR.
- **Releases** (`.github/workflows/release.yml`): builds **Windows x86_64**, **Linux x86_64**, **macOS arm64/x86_64**, and **Android arm64-v8a APK** on any `v*` tag (or manual `workflow_dispatch`) and attaches them to a GitHub Release.

To sign Android release APKs in GitHub Actions, add repository secrets under **Settings → Secrets and variables → Actions**:
- `ANDROID_KEYSTORE_BASE64`: base64-encoded keystore (`[Convert]::ToBase64String([IO.File]::ReadAllBytes("audiobook-release.keystore"))`)
- `ANDROID_KEYSTORE_PASSWORD`: keystore password
- `ANDROID_KEY_PASSWORD`: key password (optional, defaults to `ANDROID_KEYSTORE_PASSWORD`)

If those secrets are not configured, the workflow falls back to an ephemeral debug keystore so test builds still succeed.

## Testing

```bash
cargo test
```

## License

[MIT](LICENSE)