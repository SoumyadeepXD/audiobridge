# AudioBridge

AudioBridge is a lightweight system-wide audio router for Windows and macOS built in Rust and Tauri 2. It **routes system audio to your chosen output** (such as the 3.5 mm headphone jack or a USB DAC) with drift-compensated resampling, a 10-band graphic EQ, ITU-R BS.775 multichannel downmix, and hot-plug recovery.

> **Important:** AudioBridge is **not a DAC**. It routes system audio to your chosen output; output quality—including the 3.5 mm headphone jack—is set by your selected hardware device.

## Download

Prebuilt installers for **macOS** (Universal `.dmg` for Apple Silicon & Intel) and **Windows** (`.exe` / `.msi` for x64) are published on the [GitHub Releases](https://github.com/SoumyadeepXD/audiobridge/releases/latest) page:

- **macOS:** Download the `.dmg`, drag **AudioBridge.app** into **Applications**. Because release builds use ad-hoc signing (`-`) without an Apple Developer certificate, right-click **AudioBridge.app → Open** (or allow it under **System Settings → Privacy & Security → Open Anyway**) on first launch.
- **Windows:** Download the `-setup.exe` (or `.msi`) installer. If Windows Defender SmartScreen appears on an unsigned build, choose **More info → Run anyway**.

## How Routing Works Per OS

### Windows 10 / 11
- **Capture (WASAPI Loopback):** Captures the stream playing on any output endpoint (default: the system default playback endpoint) using WASAPI loopback (`cpal` input stream on an output device).
- **Idle Detection:** WASAPI loopback delivers zero packets while nothing is playing. AudioBridge detects idle silence (>250 ms without capture packets) and reports **Idle** instead of counting false underruns.
- **Output & Sample Rate Control:** Plays through `cpal` shared mode by default, or optional **WASAPI Exclusive Mode** (event-driven `IAudioClient::Initialize` with `AUDCLNT_SHAREMODE_EXCLUSIVE` in `src/output/wasapi_exclusive.rs`) targeting the chosen sample rate and bit depth.
  - When **Output sample rate** is set to **Auto**, AudioBridge uses the Windows **Default Format** configured for that endpoint.
  - Selecting a specific output rate (e.g., `96 kHz`) switches the DAC hardware rate directly in **WASAPI Exclusive mode** (falling back to Shared mode if another app holds exclusive access or the format is unsupported). In **Shared mode**, Windows fixes the mixer rate to **Default Format**; if it differs, AudioBridge surfaces an inline guide with a shortcut to Windows Sound settings (`ms-settings:sound`).

### macOS 13+ (Apple Silicon & Intel)
- **macOS 14.2+ (Native Core Audio Process Taps):** Uses `CATapDescription` (stereo global mixdown excluding AudioBridge's own process to prevent feedback), `AudioHardwareCreateProcessTap`, and a private aggregate device (`src/capture/macos_tap.rs`)—no third-party virtual driver required. Requires **System Audio Recording Only** permission (`NSAudioCaptureUsageDescription`), not Microphone access.
- **macOS 13.0 – 14.1 (Fallback):** Falls back automatically to a virtual loopback input device (such as [BlackHole 2ch](https://existential.audio/blackhole/), Soundflower, or Loopback). When no virtual loopback device is detected on macOS < 14.2, the UI guides you through installing BlackHole and setting it as your system output.
- **Output Sample Rate Switching:** Queries `kAudioDevicePropertyAvailableNominalSampleRates` and updates `kAudioDevicePropertyNominalSampleRate` via CoreAudio HAL directly, supporting hardware rate switching (e.g., 44.1 / 48 / 88.2 / 96 / 192 kHz) without opening extra `AudioUnit` input instances.

## Features
- **Drift-compensated resampling & rate control:** Catmull-Rom cubic interpolation controlled by a PI buffer-fill loop absorbs clock drift between independent capture and output hardware, and adapts automatically when the output device runs at a custom sample rate (such as `96 kHz`).
- **10-band graphic EQ + Preamp:** RBJ peaking biquads at 31 Hz–16 kHz with presets (`Flat`, `Bass boost`, `Vocal`, `Treble`, `Loudness`).
- **ITU-R BS.775 Downmix:** 5.1 and 7.1 surround inputs downmix to stereo with center and surrounds at -3 dB (`1/sqrt(2)`), with LFE dropped by default and a live setting to include it.
- **Hot-plug & Default-Device Recovery:** Automatically tears down and rebuilds the audio pipeline (preserving volume, EQ, and settings) when an output device is unplugged/replugged or the system default device changes, re-enumerating devices every 2 s.
- **Desktop App & CLI:** Single-window (`1040×720`) Tauri 2 dark-themed UI with bundled Inter typography, live 10 Hz engine telemetry strip, system tray (`Show/Hide`, `Mute`, `Quit`), Start-on-Login, and JSON settings persistence in the OS app-config directory (`AudioBridge/settings.json`).

## Known Limitations
1. **Not a DAC:** AudioBridge only routes system audio to your chosen output; your physical DAC chip or audio interface handles hardware playback.
2. **Sample rate & audible bandwidth:** Selecting `96 kHz` or `192 kHz` switches the output device clock when supported (which can reduce imaging artifacts on some DAC reconstruction filters), but does not extend audible frequency response beyond what was present in the original source audio.
3. **Added latency:** Total audio delay equals your buffer setting (`30–500 ms`, default `60 ms`). Video playback will lag by this amount unless your player adjusts A/V sync; lower the buffer for video, raise it for glitch-free music.
4. **DRM & exclusive capture restrictions:** DRM-protected streams (for example, HDCP video or FairPlay paths) or apps claiming exclusive audio access may block system-wide capture or output silence.
5. **OS mixer / Default Format limits:** On Windows in shared mode, the output sample rate follows Windows Sound settings unless WASAPI Exclusive mode is enabled and the endpoint is free. Shared-mode Windows capture also passes through the OS mixer before routing.

## Build Instructions

### Prerequisites
- Rust stable toolchain (`1.75+`, with `clippy` and `rustfmt`)
- Node.js `20+` and `npm`
- **Windows:** Visual Studio Build Tools (MSVC + Windows SDK) and WebView2 Runtime
- **macOS:** Xcode Command Line Tools (macOS 14.2+ SDK required to build Core Audio Process Tap bindings; universal build requires `aarch64-apple-darwin` and `x86_64-apple-darwin` Rust targets)

### CLI Verification
```bash
# List available capture sources, output devices, and supported output rates
cargo run --release -- list

# Start routing using platform defaults (60 ms buffer)
cargo run --release -- run

# Request a specific output sample rate (e.g. 96 kHz)
cargo run --release -- run --sample-rate 96000

# Specify devices explicitly (substring match)
cargo run --release -- run --capture "BlackHole" --output "External Headphones" --latency-ms 60 --sample-rate 96000
```

### Desktop App (Tauri 2)
```bash
npm install
npm run tauri dev

# Build production installer (.msi / NSIS .exe on Windows, .dmg on macOS)
npm run tauri build
```

For a macOS universal `.dmg` (`arm64` + `x86_64`, ad-hoc signed locally so `Info.plist` and entitlements are bound):
```bash
rustup target add aarch64-apple-darwin x86_64-apple-darwin
APPLE_SIGNING_IDENTITY="-" npm run tauri build -- --target universal-apple-darwin
```

### Tests & Lints
```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## macOS Hardened Runtime, Signing & Notarization

The bundle configuration in `src-tauri/tauri.conf.json` enables `hardenedRuntime: true`, uses `src-tauri/Entitlements.plist` (`com.apple.security.device.audio-input`), and includes `NSAudioCaptureUsageDescription` in `src-tauri/Info.plist`.

To sign and notarize a release outside local development, set these environment variables / GitHub Actions secrets (placeholders—do not commit credentials):
- `APPLE_CERTIFICATE` (base64-encoded `.p12` Developer ID Application certificate)
- `APPLE_CERTIFICATE_PASSWORD`
- `APPLE_SIGNING_IDENTITY` (e.g., `Developer ID Application: Your Name (TEAMID)`)
- `APPLE_ID` (Apple Developer account email)
- `APPLE_PASSWORD` (app-specific password)
- `APPLE_TEAM_ID` (10-character Apple Team ID)

Tauri's bundler automatically codesigns with `APPLE_SIGNING_IDENTITY` and submits to `notarytool` when `APPLE_ID`, `APPLE_PASSWORD`, and `APPLE_TEAM_ID` are provided. For manual notarization of an exported `.dmg`:
```bash
xcrun notarytool submit AudioBridge_0.1.0_universal.dmg \
  --apple-id "<APPLE_ID>" \
  --password "<APPLE_PASSWORD>" \
  --team-id "<APPLE_TEAM_ID>" \
  --wait
xcrun stapler staple AudioBridge_0.1.0_universal.dmg
```

## Troubleshooting

- **Feedback loop error on Windows:**
  - *Symptom:* Engine refuses to start with `capture and output are the same device`.
  - *Fix:* Change the Windows default playback device (Windows Sound Settings) to another endpoint (such as speakers, HDMI, or a virtual cable), then select your headphones or USB DAC as the Output device in AudioBridge.
- **No sound / Silence:**
  - *macOS 14.2+:* Check **System Settings → Privacy & Security → Screen & System Audio Recording** and verify AudioBridge is enabled. Use the in-app **Open System Settings** button if prompted.
  - *macOS < 14.2:* Verify **BlackHole 2ch** is installed and selected as the macOS system Output device, and your headphones/DAC are selected as Output in AudioBridge.
  - *DRM streams:* Protected video/audio streams may output silence due to OS-level DRM capture restrictions.
  - *Check Mute / Volume:* Verify AudioBridge is not muted (also accessible from the system tray menu).
- **Sample rate mismatch error on Windows:**
  - *Symptom:* Engine stops with `Windows shared mode runs at X Hz`.
  - *Fix:* Enable **WASAPI Exclusive output mode** in AudioBridge, set AudioBridge **Output sample rate** to **Auto**, or click **Open Sound settings** (`ms-settings:sound`) and change the device's Windows **Default Format** to match.
- **Crackling or underruns:**
  - Increase the **Buffer** slider (`60 ms` → `100–200 ms`), especially on Bluetooth headphones or systems with uneven CPU scheduling.
  - On Windows, if **Exclusive mode** fails or falls back to shared mode, close other audio apps (DAWs, media players) using exclusive access or verify the selected sample rate/bit depth is supported by the hardware.
