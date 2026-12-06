# TASK: Build "AudioBridge", a Windows + macOS desktop app on top of an existing Rust core

## What this app is (and is not)
System-wide audio router. It captures everything the machine is playing (Spotify, browser, any streaming app) and plays it to a user-chosen output device, typically the 3.5 mm jack or a USB DAC. It is NOT a DAC. The DAC chip is hardware. Never describe the app as converting digital to analog in the UI or docs; say "routes system audio to your chosen output".

## What already exists (do not rewrite; extend)
Rust crate `audiobridge` in this folder. Compiles, 3 unit tests pass.

- `src/engine.rs`: `Engine::start(&EngineConfig) -> Engine`. Builds capture + output cpal streams, ring buffer, renderer. Dropping it stops audio. Exposes `control: Arc<Control>` and `stats: Arc<Stats>`.
- `src/render.rs`: output-side processor. Catmull-Rom resampler with a PI controller that holds ring-buffer fill at the latency target by nudging the resample ratio (absorbs clock drift between capture and output hardware). Handles prime/rebuffer on underrun, channel mapping, EQ, smoothed volume, clamp.
- `src/dsp.rs`: 10-band peaking EQ (RBJ biquads) + preamp.
- `src/control.rs`: lock-free UI->audio params (`volume`, `muted`, EQ bands, preamp, EQ enable) and audio->UI `Stats` (fill, drift ppm, underruns, overruns, rates, primed).
- `src/devices.rs`: device listing/selection. Windows: capture = any OUTPUT device via WASAPI loopback (cpal does this when you open an input stream on an output device). macOS/Linux: capture = an input device, auto-picking virtual loopback devices (BlackHole, Soundflower, Loopback, VB-Cable, "monitor").
- `src/main.rs`: CLI (`audiobridge list`, `audiobridge run --capture X --output Y --latency-ms 60`). Use it to verify the engine on real hardware first.

### Hard rules for audio-callback code (render.rs, engine.rs callbacks, dsp.rs)
No allocation, no locks/mutexes, no blocking I/O, no logging, no channel sends that can block. UI talks to audio ONLY via `Control` atomics and reads `Stats` atomics. Do not change the controller constants or resampler logic without keeping `render::tests::drift_is_absorbed_without_glitches` passing and adding a test for whatever you change.

## Tasks (in order)

### 1. Verify the core on real hardware
- Windows 10/11 and macOS 13+ (Apple Silicon and Intel). Run `cargo run --release -- list` and `run`. Report: working loopback, glitch-free over 30 minutes, underruns/overruns stay 0 during playback.
- Known Windows behavior: WASAPI loopback delivers no packets while nothing is playing. That shows up as underruns while idle. Add `capture_active` / idle detection (timestamp atomic updated in the capture callback; Stats exposes `idle: bool` if no capture data for >250 ms) so the UI shows "Idle" instead of "Underrun". Do not count idle as an underrun.

### 2. macOS native capture (no driver install) — new file `src/capture/macos_tap.rs`
Goal: on macOS 14.2+ capture system audio without BlackHole. Keep BlackHole path as fallback for older macOS.
- Use Core Audio process taps: create a `CATapDescription` (global tap, stereo mixdown, exclude our own process so there is no feedback), `AudioHardwareCreateProcessTap`, wrap it in a private aggregate device (`AudioHardwareCreateAggregateDevice` with the tap in `kAudioAggregateDeviceTapListKey`), register an IOProc with `AudioDeviceCreateIOProcIDWithBlock`, start it. Read the tap's stream format (`kAudioTapPropertyFormat`) for rate/channels.
- IOProc must push interleaved f32 into the same `HeapProd<f32>` ring and bump `overruns` the same way `build_capture` in engine.rs does (whole frames only).
- Introduce a `CaptureSource` trait/enum in `engine.rs` so `Engine::start` picks cpal-input or macOS-tap by config; keep the Renderer unchanged.
- Bindings: `objc2` + `objc2-core-audio` / `coreaudio-sys`. Add `NSAudioCaptureUsageDescription` to Info.plist; the first run triggers the system audio-recording permission prompt. Handle "permission denied" with a clear UI state and a button that opens System Settings > Privacy & Security.
- Gate everything with `#[cfg(target_os = "macos")]`; Windows build must not pull these deps.

### 3. Windows exclusive-mode output (optional "bit-perfect" mode) — new file `src/output/wasapi_exclusive.rs`
- Use the `windows` crate: `IAudioClient::Initialize` with `AUDCLNT_SHAREMODE_EXCLUSIVE`, event-driven. Let the user pick the device's native format; if the capture rate differs, the existing resampler already converts (ratio = in/out).
- Must fail gracefully ("device in use by another app / format unsupported") back to shared mode. Same ring/Renderer; only the output stream builder differs.

### 4. Better multichannel handling
`Renderer::map_channels` currently does a crude downmix. Implement ITU-R BS.775 downmix for 5.1/7.1 -> stereo (center and surrounds at -3 dB, LFE dropped by default, setting to include). Add unit tests.

### 5. Device hot-plug and recovery
`err_fn` in engine.rs only prints. Add: detect device lost / default-device change, tear down and rebuild the Engine automatically (keep the same `Control` and settings), expose `EngineEvent` (DeviceLost, Reconnecting, Running, Error(String)) to the UI. Re-enumerate devices on a 2 s timer.

### 6. Desktop UI (Tauri 2 + a small frontend, TypeScript)
Wrap the crate in Tauri commands. Keep the Engine on a dedicated thread (cpal streams may be !Send); commands talk to it via a channel; stats are polled by the frontend at ~10 Hz.
Screens (single window, clean/minimal):
- Header: status pill (Running / Idle / Rebuffering / Error), current path "Capture -> Output".
- Device pickers: Capture source (hidden on Windows unless "advanced"; default = default output loopback), Output device with refresh. On Windows, if the user picks the same device for capture and output, show the exact explanation from the engine's error and what to change.
- Master volume slider (0-200%), mute, 10-band EQ with presets (Flat, Bass Boost, Vocal, Treble, Loudness) and preamp.
- Latency/buffer slider 30-500 ms (default 60) with a short hint: "Higher = fewer glitches. Video will lag by this amount; use for music."
- Stats drawer: sample rates in/out, fill vs target, drift ppm, underruns, overruns.
- Tray icon: show/hide, mute, quit. Start-on-login option. Remember settings and last devices (JSON in the OS app-config dir). Auto-start routing on launch.
- First-run macOS: explain the permission prompt before triggering it. If macOS < 14.2 and no virtual device: guided BlackHole install screen.
- Honest copy: first-run note that DRM-protected streams may output silence and that the 3.5 mm jack quality is set by the machine's own DAC.

### 7. Packaging and CI
- GitHub Actions matrix (windows-latest, macos-latest arm64 + x64): `cargo test`, `cargo clippy -D warnings`, `cargo fmt --check`, then `tauri build`.
- Windows: MSI/NSIS installer. macOS: universal .dmg, hardened runtime, entitlements for audio capture, notarization steps documented (leave signing secrets as placeholders).

### 8. Tests and docs
- Keep all existing tests green. Add tests for: downmix, idle detection, config persistence, device-name matching in `devices::pick`.
- README: what it does, how routing works per OS, limitations (below), build instructions, troubleshooting (feedback loop, no sound, crackling -> raise latency).

## Known limitations to document, not hide
- Not a DAC. Output quality = whatever the selected hardware provides.
- Added latency equals the buffer setting; video sync drifts. No fix, only a lower buffer.
- DRM streams may capture as silence.
- Shared-mode "bit-perfect" is impossible: the OS mixer has already mixed/resampled before capture. Exclusive mode (task 3) avoids resampling on the output side only.
- If one device is both default output and the chosen output on Windows, that is a feedback loop; the engine refuses to start.

## Definition of done
`cargo test` green on Windows + macOS CI; app installs, routes Spotify/YouTube to a selected output with <1 underrun/hour, UI controls (volume, EQ, latency, device switch) take effect live without restart, and survives unplugging/replugging the output device.
