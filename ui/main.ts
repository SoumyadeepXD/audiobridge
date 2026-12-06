import "@fontsource/inter/400.css";
import "@fontsource/inter/500.css";
import "@fontsource/inter/600.css";
import "@fontsource/inter/700.css";
import "./styles.css";

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  ICON_ALERT,
  ICON_ARROW_RIGHT,
  ICON_CHECK_CIRCLE,
  ICON_CLOSE,
  ICON_PAUSE_CIRCLE,
  ICON_REFRESH_CW,
  ICON_SETTINGS,
  ICON_VOLUME_MUTE,
  ICON_VOLUME_ON,
  ICON_WAVEFORM,
} from "./icons";
import type {
  AppSettings,
  BootstrapPayload,
  CaptureMode,
  DeviceInfo,
  DevicesPayload,
  EqPresetDto,
  OutputFormatOption,
  StatusSnapshot,
} from "./types";

interface EngineEvent {
  kind: "DeviceLost" | "Reconnecting" | "Running" | "Error";
  message?: string;
}

const BAND_LABELS = ["31", "62", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"];
const HALF_BAND_TRACK_PCT = (58 / 132) * 100; // 116px usable travel in 132px track wrap

let bootstrap!: BootstrapPayload;
let settings!: AppSettings;
let status!: StatusSnapshot;
let captures: DeviceInfo[] = [];
let outputs: DeviceInfo[] = [];
let supportedRates: number[] = [];
let hasVirtualLoopback = false;

let activeModal: "devices" | "settings" | null = null;
let lastModalTrigger: HTMLElement | null = null;
let lastAlertSignature = "";
let paramsSaveTimer: number | null = null;
let bufferCommitTimer: number | null = null;

// Modal draft state (only when devices dialog is open)
let modalRates: number[] = [];
let modalExclusiveFormats: OutputFormatOption[] = [];

function qs<T extends HTMLElement>(id: string): T {
  const el = document.getElementById(id);
  if (!el) throw new Error(`Missing element #${id}`);
  return el as T;
}

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function formatKhz(hz: number): string {
  if (!hz || hz <= 0) return "—";
  const khz = hz / 1000;
  return Number.isInteger(khz) ? String(khz) : khz.toFixed(1).replace(/\.0$/, "");
}

function formatSignedDb(db: number): string {
  const rounded = Math.abs(db) < 0.05 ? 0 : db;
  const prefix = rounded > 0 ? "+" : "";
  return `${prefix}${rounded.toFixed(1)}`;
}

function selectedOutputDevice(): DeviceInfo | undefined {
  if (settings.output_device) {
    const exact = outputs.find((d) => d.name === settings.output_device);
    if (exact) return exact;
  }
  return outputs.find((d) => d.is_default) ?? outputs[0];
}

function captureEndpointText(): { name: string; sub: string } {
  if (status.capture_name) {
    return {
      name: status.capture_name,
      sub: "Captures Spotify, YouTube, every app",
    };
  }
  if (bootstrap.platform === "macos" && bootstrap.supports_macos_tap && settings.capture_mode !== "cpal_input") {
    return {
      name: "System Audio (macOS Process Tap)",
      sub: "Captures Spotify, YouTube, every app",
    };
  }
  const cap = settings.capture_device
    ? captures.find((c) => c.name === settings.capture_device)
    : captures[0];
  return {
    name: cap?.name ?? "System Loopback",
    sub: "Captures Spotify, YouTube, every app",
  };
}

function outputEndpointText(): { name: string; sub: string } {
  const dev = selectedOutputDevice();
  const name = status.output_name || dev?.name || "System Default Output";
  const defaultDriver =
    bootstrap.platform === "macos"
      ? "CoreAudio"
      : bootstrap.platform === "windows"
        ? "WASAPI"
        : "ALSA";
  const driver = status.output_driver || defaultDriver;
  const ch = status.out_channels > 0 ? status.out_channels : (dev?.channels ?? 2);
  const rateHz = status.out_rate > 0 ? status.out_rate : (settings.sample_rate ?? dev?.sample_rate ?? 48000);
  return {
    name,
    sub: `${driver} · ${ch} ch · ${formatKhz(rateHz)} kHz`,
  };
}

function renderShell(): void {
  const app = qs<HTMLDivElement>("app");
  app.innerHTML = `
    <div class="app-shell">
      <header class="header">
        <div class="brand">
          <div class="logo-tile" aria-hidden="true">${ICON_WAVEFORM}</div>
          <h1 class="brand-title">AudioBridge</h1>
        </div>
        <div class="header-right">
          <div id="status-pill" class="status-pill idle" role="status" aria-live="polite">
            ${ICON_PAUSE_CIRCLE}
            <span>Idle</span>
          </div>
          <button
            id="open-settings-btn"
            type="button"
            class="icon-btn"
            aria-label="Open settings"
            title="Settings"
          >
            ${ICON_SETTINGS}
          </button>
        </div>
      </header>

      <section class="card route-card" aria-label="Audio route">
        <div class="route-endpoint">
          <span class="eyebrow">FROM · SYSTEM AUDIO</span>
          <span id="route-capture-name" class="endpoint-name">System Audio</span>
          <span id="route-capture-sub" class="endpoint-sub">Captures Spotify, YouTube, every app</span>
        </div>
        <div class="route-arrow" aria-hidden="true">${ICON_ARROW_RIGHT}</div>
        <div class="route-endpoint">
          <span class="eyebrow">TO · OUTPUT</span>
          <span id="route-output-name" class="endpoint-name">Default Output</span>
          <span id="route-output-sub" class="endpoint-sub tabular">CoreAudio · 2 ch · 48 kHz</span>
        </div>
        <button id="change-devices-btn" type="button">Change devices</button>
      </section>

      <div id="alerts-stack" class="alerts-stack" aria-live="polite"></div>

      <main class="main-columns">
        <section class="card left-card" aria-label="Volume and buffer">
          <div class="control-block">
            <div class="control-header">
              <label for="volume-slider" class="control-label">Volume</label>
              <span id="volume-readout" class="big-readout tabular">100%</span>
            </div>
            <div class="h-slider-wrap">
              <div class="h-slider-rail"></div>
              <div id="volume-fill" class="h-slider-fill"></div>
              <input
                id="volume-slider"
                class="h-range"
                type="range"
                min="0"
                max="200"
                step="1"
                value="100"
                aria-label="Volume percentage"
              />
            </div>
            <button id="mute-btn" type="button" aria-pressed="false">
              ${ICON_VOLUME_ON}
              <span>Mute</span>
            </button>
          </div>

          <div class="divider" role="separator"></div>

          <div class="control-block">
            <div class="control-header">
              <label for="buffer-slider" class="control-label">Buffer</label>
              <span id="buffer-readout" class="big-readout tabular">60 ms</span>
            </div>
            <div class="h-slider-wrap">
              <div class="h-slider-rail"></div>
              <div id="buffer-fill" class="h-slider-fill"></div>
              <input
                id="buffer-slider"
                class="h-range"
                type="range"
                min="30"
                max="500"
                step="5"
                value="60"
                aria-label="Buffer latency in milliseconds"
              />
            </div>
            <p class="hint-text">Higher means fewer glitches. Video lags by this amount, so this suits music.</p>
          </div>
        </section>

        <section class="card eq-card" aria-label="Equalizer">
          <div class="eq-top">
            <h2 id="eq-heading" class="eq-title">Equalizer</h2>
            <div class="switch-wrap">
              <span id="eq-switch-text" class="hint-text">On</span>
              <button
                id="eq-switch"
                type="button"
                role="switch"
                aria-checked="true"
                aria-labelledby="eq-heading"
                class="switch-btn"
              >
                <span class="switch-track"><span class="switch-thumb"></span></span>
              </button>
            </div>
          </div>

          <div id="preset-row" class="preset-row" role="group" aria-label="Equalizer presets">
            ${bootstrap.presets
              .map(
                (p) =>
                  `<button type="button" class="chip" data-preset="${escapeHtml(p.name)}">${escapeHtml(p.name)}</button>`,
              )
              .join("")}
          </div>

          <div id="eq-bands" class="eq-bands">
            ${BAND_LABELS.map(
              (freq, i) => `
              <div class="band-col">
                <span id="band-db-${i}" class="band-db tabular">+0.0</span>
                <div class="band-track-wrap">
                  <div class="band-rail"></div>
                  <div class="band-zero-tick"></div>
                  <div id="band-fill-${i}" class="band-fill"></div>
                  <input
                    id="band-slider-${i}"
                    class="band-range"
                    type="range"
                    min="-12"
                    max="12"
                    step="0.5"
                    value="0"
                    aria-label="${freq} Hz equalizer gain in dB"
                  />
                </div>
                <label for="band-slider-${i}" class="band-freq">${freq}</label>
              </div>
            `,
            ).join("")}
          </div>

          <div class="eq-footer">
            <span id="eq-caption" class="hint-text tabular">Gain in dB per band, preamp +0.0 dB</span>
            <div class="preamp-ctrl">
              <label for="preamp-slider" class="band-freq">Preamp</label>
              <div class="h-slider-wrap">
                <div class="h-slider-rail"></div>
                <div id="preamp-fill" class="h-slider-fill"></div>
                <input
                  id="preamp-slider"
                  class="h-range"
                  type="range"
                  min="-12"
                  max="12"
                  step="0.5"
                  value="0"
                  aria-label="Equalizer preamp in decibels"
                />
              </div>
            </div>
          </div>
        </section>
      </main>

      <section class="card stats-strip" aria-label="Audio engine telemetry">
        <div class="stat-cell">
          <span class="stat-label">Sample rate</span>
          <span id="stat-rate" class="stat-value tabular">—</span>
        </div>
        <div class="stat-cell">
          <span class="stat-label">Buffer</span>
          <span id="stat-buffer" class="stat-value tabular">—</span>
        </div>
        <div class="stat-cell">
          <span class="stat-label">Drift correction</span>
          <span id="stat-drift" class="stat-value tabular">—</span>
        </div>
        <div class="stat-cell">
          <span class="stat-label">Underruns</span>
          <span id="stat-underruns" class="stat-value tabular ok">0</span>
        </div>
        <div class="stat-cell">
          <span class="stat-label">Overruns</span>
          <span id="stat-overruns" class="stat-value tabular ok">0</span>
        </div>
      </section>
    </div>

    <div id="modal-root"></div>
  `;
}

function wireMainControls(): void {
  const volSlider = qs<HTMLInputElement>("volume-slider");
  volSlider.addEventListener("input", () => {
    const pct = Number(volSlider.value);
    settings.volume = pct / 100;
    if (settings.muted && pct > 0) {
      settings.muted = false;
      void invoke("set_muted", { muted: false });
    }
    void invoke("set_volume", { volume: settings.volume });
    renderVolumeAndBuffer();
  });
  volSlider.addEventListener("change", () => schedulePersistAudioParams());

  qs<HTMLButtonElement>("mute-btn").addEventListener("click", () => {
    settings.muted = !settings.muted;
    void invoke("set_muted", { muted: settings.muted });
    renderVolumeAndBuffer();
    schedulePersistAudioParams(true);
  });

  const bufSlider = qs<HTMLInputElement>("buffer-slider");
  bufSlider.addEventListener("input", () => {
    settings.latency_ms = Number(bufSlider.value);
    renderVolumeAndBuffer();
    if (bufferCommitTimer !== null) window.clearTimeout(bufferCommitTimer);
    bufferCommitTimer = window.setTimeout(() => {
      bufferCommitTimer = null;
      void commitRoutingConfig();
    }, 240);
  });
  bufSlider.addEventListener("change", () => {
    settings.latency_ms = Number(bufSlider.value);
    if (bufferCommitTimer !== null) {
      window.clearTimeout(bufferCommitTimer);
      bufferCommitTimer = null;
    }
    void commitRoutingConfig();
  });

  qs<HTMLButtonElement>("eq-switch").addEventListener("click", () => {
    settings.eq_enabled = !settings.eq_enabled;
    void invoke("set_eq_enabled", { enabled: settings.eq_enabled });
    renderEq();
    schedulePersistAudioParams(true);
  });

  qs<HTMLDivElement>("preset-row").addEventListener("click", (ev) => {
    const btn = (ev.target as HTMLElement).closest<HTMLButtonElement>("button[data-preset]");
    if (!btn) return;
    const presetName = btn.dataset.preset;
    const preset = bootstrap.presets.find((p: EqPresetDto) => p.name === presetName);
    if (!preset) return;
    settings.eq_preset = preset.name;
    settings.preamp_db = preset.preamp_db;
    settings.eq_bands = [...preset.gains_db];
    void invoke("set_preamp_db", { preampDb: settings.preamp_db });
    void invoke("set_all_eq_bands", { bands: settings.eq_bands });
    renderEq();
    schedulePersistAudioParams(true);
  });

  for (let i = 0; i < 10; i++) {
    const slider = qs<HTMLInputElement>(`band-slider-${i}`);
    slider.addEventListener("input", () => {
      const db = Number(slider.value);
      settings.eq_bands[i] = db;
      settings.eq_preset = "Custom";
      void invoke("set_eq_band", { band: i, db });
      renderEqBand(i, db);
      renderPresetSelection();
    });
    slider.addEventListener("change", () => schedulePersistAudioParams());
  }

  const preampSlider = qs<HTMLInputElement>("preamp-slider");
  preampSlider.addEventListener("input", () => {
    const db = Number(preampSlider.value);
    settings.preamp_db = db;
    settings.eq_preset = "Custom";
    void invoke("set_preamp_db", { preampDb: db });
    renderPreamp(db);
    renderPresetSelection();
  });
  preampSlider.addEventListener("change", () => schedulePersistAudioParams());

  qs<HTMLButtonElement>("change-devices-btn").addEventListener("click", (ev) => {
    lastModalTrigger = ev.currentTarget as HTMLElement;
    void openDevicesModal();
  });

  qs<HTMLButtonElement>("open-settings-btn").addEventListener("click", (ev) => {
    lastModalTrigger = ev.currentTarget as HTMLElement;
    openSettingsModal();
  });

  window.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape" && activeModal !== null) {
      closeModal();
    }
  });
}

function schedulePersistAudioParams(immediate = false): void {
  if (paramsSaveTimer !== null) {
    window.clearTimeout(paramsSaveTimer);
    paramsSaveTimer = null;
  }
  const run = () => {
    paramsSaveTimer = null;
    void invoke("update_audio_params", {
      params: {
        volume: settings.volume,
        muted: settings.muted,
        eq_enabled: settings.eq_enabled,
        eq_preset: settings.eq_preset,
        preamp_db: settings.preamp_db,
        eq_bands: settings.eq_bands,
        include_lfe: settings.include_lfe,
      },
    });
  };
  if (immediate) {
    run();
  } else {
    paramsSaveTimer = window.setTimeout(run, 180);
  }
}

async function commitRoutingConfig(): Promise<void> {
  await invoke("update_routing_config", {
    input: {
      capture_device: settings.capture_device,
      capture_mode: settings.capture_mode,
      output_device: settings.output_device,
      latency_ms: settings.latency_ms,
      sample_rate: settings.sample_rate,
      exclusive_mode: settings.exclusive_mode,
      exclusive_format: settings.exclusive_format,
      advanced_capture: settings.advanced_capture,
    },
  });
}

function renderHeaderStatus(): void {
  const pill = qs<HTMLDivElement>("status-pill");
  let cls = "idle";
  let icon = ICON_PAUSE_CIRCLE;
  let text = "Idle";

  switch (status.state) {
    case "running":
      cls = "running";
      icon = ICON_CHECK_CIRCLE;
      text = "Running";
      break;
    case "idle":
      cls = "idle";
      icon = ICON_PAUSE_CIRCLE;
      text = "Idle";
      break;
    case "stopped":
      cls = "stopped";
      icon = ICON_PAUSE_CIRCLE;
      text = "Stopped";
      break;
    case "rebuffering":
      cls = "rebuffering";
      icon = ICON_REFRESH_CW;
      text = "Rebuffering";
      break;
    case "reconnecting":
    case "device_lost":
      cls = "reconnecting";
      icon = ICON_REFRESH_CW;
      text = "Reconnecting";
      break;
    case "error":
      cls = "error";
      icon = ICON_ALERT;
      text = "Error";
      break;
  }

  pill.className = `status-pill ${cls}`;
  pill.innerHTML = `${icon}<span>${text}</span>`;
}

function renderRouteCard(): void {
  const cap = captureEndpointText();
  const out = outputEndpointText();
  qs<HTMLSpanElement>("route-capture-name").textContent = cap.name;
  qs<HTMLSpanElement>("route-capture-sub").textContent = cap.sub;
  qs<HTMLSpanElement>("route-output-name").textContent = out.name;
  qs<HTMLSpanElement>("route-output-sub").textContent = out.sub;
}

function renderVolumeAndBuffer(): void {
  const pct = Math.round(settings.volume * 100);
  const volSlider = qs<HTMLInputElement>("volume-slider");
  volSlider.value = String(pct);
  qs<HTMLSpanElement>("volume-readout").textContent = settings.muted ? "Muted" : `${pct}%`;
  const volFill = qs<HTMLDivElement>("volume-fill");
  volFill.style.left = "0%";
  volFill.style.width = `${Math.max(0, Math.min(100, (pct / 200) * 100))}%`;

  const muteBtn = qs<HTMLButtonElement>("mute-btn");
  muteBtn.setAttribute("aria-pressed", String(settings.muted));
  muteBtn.className = settings.muted ? "active-mute" : "";
  muteBtn.innerHTML = settings.muted
    ? `${ICON_VOLUME_MUTE}<span>Unmute</span>`
    : `${ICON_VOLUME_ON}<span>Mute</span>`;

  const bufMs = Math.max(30, Math.min(500, settings.latency_ms));
  const bufSlider = qs<HTMLInputElement>("buffer-slider");
  bufSlider.value = String(bufMs);
  qs<HTMLSpanElement>("buffer-readout").textContent = `${bufMs} ms`;
  const bufPct = ((bufMs - 30) / (500 - 30)) * 100;
  const bufFill = qs<HTMLDivElement>("buffer-fill");
  bufFill.style.left = "0%";
  bufFill.style.width = `${Math.max(0, Math.min(100, bufPct))}%`;
}

function renderPresetSelection(): void {
  const buttons = qs<HTMLDivElement>("preset-row").querySelectorAll<HTMLButtonElement>("button[data-preset]");
  for (const btn of buttons) {
    btn.classList.toggle("selected", btn.dataset.preset === settings.eq_preset);
  }
}

function renderPreamp(db: number): void {
  const clamped = Math.max(-12, Math.min(12, db));
  qs<HTMLInputElement>("preamp-slider").value = String(clamped);
  qs<HTMLSpanElement>("eq-caption").textContent = `Gain in dB per band, preamp ${formatSignedDb(clamped)} dB`;

  const fill = qs<HTMLDivElement>("preamp-fill");
  const spanPct = (Math.abs(clamped) / 24) * 100;
  if (clamped >= 0) {
    fill.style.left = "50%";
    fill.style.width = `${spanPct}%`;
  } else {
    fill.style.left = `${50 - spanPct}%`;
    fill.style.width = `${spanPct}%`;
  }
}

function renderEqBand(index: number, db: number): void {
  const clamped = Math.max(-12, Math.min(12, db));
  qs<HTMLInputElement>(`band-slider-${index}`).value = String(clamped);
  qs<HTMLSpanElement>(`band-db-${index}`).textContent = formatSignedDb(clamped);

  const fill = qs<HTMLDivElement>(`band-fill-${index}`);
  const spanPct = (Math.abs(clamped) / 12) * HALF_BAND_TRACK_PCT;
  if (clamped >= 0) {
    fill.style.top = `${50 - spanPct}%`;
    fill.style.height = `${spanPct}%`;
  } else {
    fill.style.top = "50%";
    fill.style.height = `${spanPct}%`;
  }
}

function renderEq(): void {
  const sw = qs<HTMLButtonElement>("eq-switch");
  sw.setAttribute("aria-checked", String(settings.eq_enabled));
  qs<HTMLSpanElement>("eq-switch-text").textContent = settings.eq_enabled ? "On" : "Off";

  const bandsEl = qs<HTMLDivElement>("eq-bands");
  bandsEl.classList.toggle("disabled", !settings.eq_enabled);

  renderPresetSelection();
  for (let i = 0; i < 10; i++) {
    renderEqBand(i, settings.eq_bands[i] ?? 0);
  }
  renderPreamp(settings.preamp_db);
}

function renderStatsStrip(): void {
  const rateEl = qs<HTMLSpanElement>("stat-rate");
  if (status.in_rate > 0 && status.out_rate > 0) {
    rateEl.textContent = `${formatKhz(status.in_rate)} → ${formatKhz(status.out_rate)} kHz`;
  } else {
    rateEl.textContent = "—";
  }

  const bufEl = qs<HTMLSpanElement>("stat-buffer");
  if (status.out_rate > 0 && status.target_frames > 0) {
    const fillMs = Math.round((status.fill_frames * 1000) / status.out_rate);
    const targetMs = Math.round((status.target_frames * 1000) / status.out_rate);
    bufEl.textContent = `${fillMs} / ${targetMs} ms`;
  } else {
    bufEl.textContent = `— / ${settings.latency_ms} ms`;
  }

  const driftEl = qs<HTMLSpanElement>("stat-drift");
  if (status.running && status.primed) {
    const ppm = Math.abs(status.ratio_ppm) < 0.05 ? 0 : status.ratio_ppm;
    const sign = ppm > 0 ? "+" : "";
    driftEl.textContent = `${sign}${ppm.toFixed(1)} ppm`;
  } else {
    driftEl.textContent = "—";
  }

  const underEl = qs<HTMLSpanElement>("stat-underruns");
  underEl.textContent = String(status.underruns);
  underEl.className = `stat-value tabular ${status.underruns === 0 ? "ok" : "warn"}`;

  const overEl = qs<HTMLSpanElement>("stat-overruns");
  overEl.textContent = String(status.overruns);
  overEl.className = `stat-value tabular ${status.overruns === 0 ? "ok" : "warn"}`;
}

function buildAlertDescriptor(): { signature: string; html: string } {
  const macNeedsTapPrompt =
    bootstrap.platform === "macos" &&
    bootstrap.supports_macos_tap &&
    settings.capture_mode !== "cpal_input" &&
    !settings.first_run_acknowledged;

  const parts: Array<{ key: string; html: string }> = [];

  if (macNeedsTapPrompt) {
    parts.push({
      key: "mac-first-run",
      html: `
        <div class="banner info">
          <div class="banner-copy">
            <h3 class="banner-title">${ICON_CHECK_CIRCLE}<span>Allow system audio capture</span></h3>
            <p>AudioBridge uses macOS System Audio Recording Only permission (never your microphone) to route system audio cleanly to your output device without BlackHole.</p>
          </div>
          <div class="banner-actions">
            <button type="button" data-action="open-privacy">Open System Settings</button>
            <button type="button" class="primary" data-action="ack-start">Allow &amp; Start Routing</button>
          </div>
        </div>
      `,
    });
  } else if (
    bootstrap.platform === "macos" &&
    !bootstrap.supports_macos_tap &&
    !hasVirtualLoopback
  ) {
    parts.push({
      key: "mac-legacy-loopback",
      html: `
        <div class="banner warn">
          <div class="banner-copy">
            <h3 class="banner-title">${ICON_ALERT}<span>Virtual audio loopback required on macOS ${escapeHtml(bootstrap.macos_version)}</span></h3>
            <p class="muted">Native process taps require macOS 14.2+. Install BlackHole 2ch (Homebrew: <code>brew install blackhole-2ch</code>) and create a Multi-Output Device in Audio MIDI Setup.</p>
          </div>
          <div class="banner-actions">
            <button type="button" data-action="refresh-devices">${ICON_REFRESH_CW}<span>Refresh</span></button>
          </div>
        </div>
      `,
    });
  }

  if (status.error_kind === "permission_denied") {
    parts.push({
      key: `perm-denied:${status.last_error ?? ""}`,
      html: `
        <div class="banner error">
          <div class="banner-copy">
            <h3 class="banner-title">${ICON_ALERT}<span>System audio permission required</span></h3>
            <p>Open System Settings → Privacy &amp; Security → Screen &amp; System Audio Recording → System Audio Recording Only, enable AudioBridge, and retry.</p>
          </div>
          <div class="banner-actions">
            <button type="button" data-action="open-privacy">Open System Settings</button>
            <button type="button" class="primary" data-action="retry-start">Retry</button>
          </div>
        </div>
      `,
    });
  } else if (status.error_kind === "feedback_loop") {
    parts.push({
      key: `feedback:${status.last_error ?? ""}`,
      html: `
        <div class="banner error">
          <div class="banner-copy">
            <h3 class="banner-title">${ICON_ALERT}<span>Capture and output refer to the same device</span></h3>
            <p>${escapeHtml(status.last_error ?? "Select a different output device to avoid an audio feedback loop.")}</p>
          </div>
          <div class="banner-actions">
            <button type="button" class="primary" data-action="open-devices">Change devices</button>
          </div>
        </div>
      `,
    });
  } else if (status.error_kind === "sample_rate_mismatch") {
    parts.push({
      key: `rate-mismatch:${status.last_error ?? ""}`,
      html: `
        <div class="banner error">
          <div class="banner-copy">
            <h3 class="banner-title">${ICON_ALERT}<span>Sample rate requires Windows Sound settings or Exclusive mode</span></h3>
            <p>${escapeHtml(status.last_error ?? "")}</p>
          </div>
          <div class="banner-actions">
            ${bootstrap.platform === "windows" ? `<button type="button" data-action="open-sound">Open Sound settings</button>` : ""}
            ${bootstrap.platform === "windows" && !settings.exclusive_mode ? `<button type="button" class="primary" data-action="enable-exclusive">Use Exclusive mode</button>` : ""}
            <button type="button" data-action="open-devices">Change devices</button>
          </div>
        </div>
      `,
    });
  } else if (status.state === "error" && status.last_error) {
    parts.push({
      key: `err:${status.error_kind ?? "other"}:${status.last_error}`,
      html: `
        <div class="banner error">
          <div class="banner-copy">
            <h3 class="banner-title">${ICON_ALERT}<span>Audio engine stopped</span></h3>
            <p>${escapeHtml(status.last_error)}</p>
          </div>
          <div class="banner-actions">
            <button type="button" data-action="open-devices">Change devices</button>
            <button type="button" class="primary" data-action="retry-start">Retry</button>
          </div>
        </div>
      `,
    });
  } else if (status.state === "device_lost" || status.state === "reconnecting") {
    parts.push({
      key: `reconnecting:${status.state}`,
      html: `
        <div class="banner warn">
          <div class="banner-copy">
            <h3 class="banner-title">${ICON_REFRESH_CW}<span>Device disconnected — reconnecting</span></h3>
            <p class="muted">AudioBridge is watching for your audio hardware and will resume routing automatically.</p>
          </div>
          <div class="banner-actions">
            <button type="button" data-action="open-devices">Change devices</button>
          </div>
        </div>
      `,
    });
  } else if (status.state === "stopped" && !macNeedsTapPrompt) {
    parts.push({
      key: "stopped",
      html: `
        <div class="banner info">
          <div class="banner-copy">
            <h3 class="banner-title">${ICON_PAUSE_CIRCLE}<span>Audio routing is paused</span></h3>
            <p class="muted">System audio will route to your chosen output once started.</p>
          </div>
          <div class="banner-actions">
            <button type="button" class="primary" data-action="retry-start">Start routing</button>
          </div>
        </div>
      `,
    });
  }

  if (status.exclusive_fallback_reason) {
    parts.push({
      key: `excl-fallback:${status.exclusive_fallback_reason}`,
      html: `
        <div class="banner warn">
          <div class="banner-copy">
            <h3 class="banner-title">${ICON_ALERT}<span>Using WASAPI Shared fallback</span></h3>
            <p class="muted">${escapeHtml(status.exclusive_fallback_reason)}</p>
          </div>
        </div>
      `,
    });
  }

  return {
    signature: parts.map((p) => p.key).join("|"),
    html: parts.map((p) => p.html).join(""),
  };
}

function renderAlerts(): void {
  const { signature, html } = buildAlertDescriptor();
  if (signature === lastAlertSignature) return;
  lastAlertSignature = signature;

  const container = qs<HTMLDivElement>("alerts-stack");
  container.innerHTML = html;

  container.onclick = async (ev) => {
    const btn = (ev.target as HTMLElement).closest<HTMLButtonElement>("button[data-action]");
    if (!btn) return;
    const action = btn.dataset.action;
    if (action === "open-privacy") {
      await invoke("open_privacy_settings");
    } else if (action === "open-sound") {
      await invoke("open_sound_settings");
    } else if (action === "ack-start") {
      settings.first_run_acknowledged = true;
      await invoke("acknowledge_first_run", { autoStart: true });
      await refreshStatus();
    } else if (action === "retry-start") {
      await invoke("start_routing");
      await refreshStatus();
    } else if (action === "open-devices") {
      await openDevicesModal();
    } else if (action === "enable-exclusive") {
      settings.exclusive_mode = true;
      await commitRoutingConfig();
      await refreshStatus();
    } else if (action === "refresh-devices") {
      await refreshDeviceList();
    }
  };
}

function renderAll(): void {
  renderHeaderStatus();
  renderRouteCard();
  renderAlerts();
  renderVolumeAndBuffer();
  renderEq();
  renderStatsStrip();
}

async function openDevicesModal(): Promise<void> {
  activeModal = "devices";
  await refreshDeviceList();
  modalRates = await invoke<number[]>("supported_output_rates", {
    outputDevice: settings.output_device,
  });
  modalExclusiveFormats = await invoke<OutputFormatOption[]>("list_exclusive_formats", {
    outputDevice: settings.output_device,
  });

  renderDevicesModal();
}

function currentCaptureSelectValue(): string {
  if (settings.capture_mode === "mac_os_tap") return "tap";
  if (settings.capture_mode === "cpal_input" && settings.capture_device) {
    return `dev:${settings.capture_device}`;
  }
  return "auto";
}

function captureOptionHtml(selectedValue: string): string {
  const autoLabel =
    bootstrap.platform === "macos" && bootstrap.supports_macos_tap
      ? "Auto (macOS Process Tap — no driver)"
      : "Auto (Default virtual loopback)";
  const options: Array<{ value: string; label: string }> = [
    { value: "auto", label: autoLabel },
  ];

  if (bootstrap.platform === "macos" && bootstrap.supports_macos_tap) {
    options.push({
      value: "tap",
      label: "macOS Process Tap (Native system audio)",
    });
  }

  for (const c of captures) {
    options.push({
      value: `dev:${c.name}`,
      label: `${c.name} (${c.channels} ch · ${formatKhz(c.sample_rate)} kHz)`,
    });
  }

  return options
    .map(
      (opt) =>
        `<option value="${escapeHtml(opt.value)}" ${opt.value === selectedValue ? "selected" : ""}>${escapeHtml(opt.label)}</option>`,
    )
    .join("");
}

function outputOptionHtml(selectedOut: string | null): string {
  const opts = [
    `<option value="" ${!selectedOut ? "selected" : ""}>System Default Output</option>`,
    ...outputs.map((d) => {
      const defTag = d.is_default ? " · Default" : "";
      const sel = selectedOut === d.name ? "selected" : "";
      return `<option value="${escapeHtml(d.name)}" ${sel}>${escapeHtml(d.name)} (${d.channels} ch · ${formatKhz(d.sample_rate)} kHz${defTag})</option>`;
    }),
  ];
  return opts.join("");
}

function sampleRateOptionHtml(rates: number[], selectedRate: number | null): string {
  const opts = [
    `<option value="" ${selectedRate === null ? "selected" : ""}>Auto (device default)</option>`,
    ...rates.map((hz) => {
      const sel = selectedRate === hz ? "selected" : "";
      return `<option value="${hz}" ${sel}>${formatKhz(hz)} kHz (${hz.toLocaleString()} Hz)</option>`;
    }),
  ];
  return opts.join("");
}

function renderDevicesModal(): void {
  const root = qs<HTMLDivElement>("modal-root");
  const showCaptureField = bootstrap.platform !== "windows" || settings.advanced_capture;
  const selectedCap = currentCaptureSelectValue();
  const sampleRateHint =
    bootstrap.platform === "windows"
      ? "Auto uses the Windows Default Format. Selecting another rate applies in WASAPI Exclusive mode, or guides you to Windows Sound settings in Shared mode. Higher sample rates do not extend audible frequency response beyond the source."
      : "Auto uses the device's current nominal rate. Selecting a rate switches CoreAudio hardware when supported. Routing at 96 kHz or higher reduces DAC filter imaging but does not extend audible frequency response beyond the source.";

  root.innerHTML = `
    <div id="modal-backdrop" class="modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="devices-modal-title">
      <div class="modal-card">
        <div class="modal-header">
          <h2 id="devices-modal-title" class="modal-title">Change devices</h2>
          <button id="modal-close-btn" type="button" class="icon-btn" aria-label="Close dialog">${ICON_CLOSE}</button>
        </div>

        ${
          showCaptureField
            ? `
          <div class="form-field">
            <label for="modal-capture-select">Capture source</label>
            <select id="modal-capture-select">
              ${captureOptionHtml(selectedCap)}
            </select>
          </div>
        `
            : `
          <div class="form-field">
            <span class="eyebrow">Capture source</span>
            <p class="hint-text">Windows captures system audio from the selected output automatically via WASAPI loopback (custom capture override can be enabled in Settings).</p>
          </div>
        `
        }

        <div class="form-field">
          <label for="modal-output-select">Output device (3.5 mm jack / USB DAC)</label>
          <div class="select-row">
            <select id="modal-output-select">
              ${outputOptionHtml(settings.output_device)}
            </select>
            <button id="modal-refresh-btn" type="button" aria-label="Refresh audio devices">
              ${ICON_REFRESH_CW}
              <span>Refresh</span>
            </button>
          </div>
        </div>

        <div class="form-field">
          <label for="modal-rate-select">Output sample rate</label>
          <select id="modal-rate-select">
            ${sampleRateOptionHtml(modalRates, settings.sample_rate)}
          </select>
          <p class="hint-text">${sampleRateHint}</p>
        </div>

        ${
          bootstrap.platform === "windows"
            ? `
          <label class="check-label">
            <input id="modal-exclusive-check" type="checkbox" ${settings.exclusive_mode ? "checked" : ""} />
            <span>Use WASAPI Exclusive output mode (bit-exact hardware rate; falls back to Shared if busy)</span>
          </label>
        `
            : ""
        }

        <div class="modal-footer">
          <button id="modal-cancel-btn" type="button">Cancel</button>
          <button id="modal-apply-btn" type="button" class="primary">Apply &amp; Route</button>
        </div>
      </div>
    </div>
  `;

  qs<HTMLDivElement>("modal-backdrop").addEventListener("click", (ev) => {
    if (ev.target === qs<HTMLDivElement>("modal-backdrop")) closeModal();
  });
  qs<HTMLButtonElement>("modal-close-btn").addEventListener("click", closeModal);
  qs<HTMLButtonElement>("modal-cancel-btn").addEventListener("click", closeModal);

  const outSelect = qs<HTMLSelectElement>("modal-output-select");
  const rateSelect = qs<HTMLSelectElement>("modal-rate-select");

  outSelect.addEventListener("change", async () => {
    const outDev = outSelect.value ? outSelect.value : null;
    const prevRate = rateSelect.value ? Number(rateSelect.value) : null;
    modalRates = await invoke<number[]>("supported_output_rates", { outputDevice: outDev });
    modalExclusiveFormats = await invoke<OutputFormatOption[]>("list_exclusive_formats", {
      outputDevice: outDev,
    });
    const nextRate = prevRate !== null && modalRates.includes(prevRate) ? prevRate : null;
    rateSelect.innerHTML = sampleRateOptionHtml(modalRates, nextRate);
  });

  qs<HTMLButtonElement>("modal-refresh-btn").addEventListener("click", async () => {
    const curCap = showCaptureField
      ? qs<HTMLSelectElement>("modal-capture-select").value
      : selectedCap;
    const curOut = outSelect.value ? outSelect.value : null;
    const curRate = rateSelect.value ? Number(rateSelect.value) : null;

    await refreshDeviceList();
    modalRates = await invoke<number[]>("supported_output_rates", { outputDevice: curOut });

    if (showCaptureField) {
      qs<HTMLSelectElement>("modal-capture-select").innerHTML = captureOptionHtml(curCap);
    }
    outSelect.innerHTML = outputOptionHtml(curOut);
    const nextRate = curRate !== null && modalRates.includes(curRate) ? curRate : null;
    rateSelect.innerHTML = sampleRateOptionHtml(modalRates, nextRate);
  });

  qs<HTMLButtonElement>("modal-apply-btn").addEventListener("click", async () => {
    if (showCaptureField) {
      const capChoice = qs<HTMLSelectElement>("modal-capture-select").value;
      if (capChoice === "tap") {
        settings.capture_mode = "mac_os_tap";
        settings.capture_device = null;
      } else if (capChoice.startsWith("dev:")) {
        settings.capture_mode = "cpal_input";
        settings.capture_device = capChoice.slice(4);
      } else {
        settings.capture_mode = "auto";
        settings.capture_device = null;
      }
    }

    settings.output_device = outSelect.value ? outSelect.value : null;
    settings.sample_rate = rateSelect.value ? Number(rateSelect.value) : null;

    if (bootstrap.platform === "windows") {
      settings.exclusive_mode = qs<HTMLInputElement>("modal-exclusive-check").checked;
      // Keep matching ExclusiveFormat rate synchronized when user picks a rate
      settings.exclusive_format = {
        sample_rate: settings.sample_rate,
        bits_per_sample: settings.exclusive_format.bits_per_sample ?? modalExclusiveFormats[0]?.bits_per_sample ?? null,
      };
    }

    supportedRates = [...modalRates];
    closeModal();
    await commitRoutingConfig();
    await refreshStatus();
  });

  qs<HTMLSelectElement>("modal-output-select").focus();
}

function openSettingsModal(): void {
  activeModal = "settings";
  const root = qs<HTMLDivElement>("modal-root");
  const isStopped = status.state === "stopped";

  root.innerHTML = `
    <div id="modal-backdrop" class="modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="settings-modal-title">
      <div class="modal-card">
        <div class="modal-header">
          <h2 id="settings-modal-title" class="modal-title">Settings</h2>
          <button id="modal-close-btn" type="button" class="icon-btn" aria-label="Close settings">${ICON_CLOSE}</button>
        </div>

        <div class="modal-header">
          <div>
            <div class="control-label">Audio routing engine</div>
            <span class="hint-text">Routes system audio to your chosen output device. AudioBridge is not a DAC.</span>
          </div>
          <button id="settings-toggle-routing-btn" type="button" class="${isStopped ? "primary" : ""}">
            ${isStopped ? "Start routing" : "Stop routing"}
          </button>
        </div>

        <div class="divider" role="separator"></div>

        <label class="check-label">
          <input id="settings-autostart" type="checkbox" ${settings.start_on_login ? "checked" : ""} />
          <span>Start AudioBridge at login</span>
        </label>

        <label class="check-label">
          <input id="settings-lfe" type="checkbox" ${settings.include_lfe ? "checked" : ""} />
          <span>Include LFE (.1) channel in 5.1 / 7.1 surround downmix</span>
        </label>

        ${
          bootstrap.platform === "windows"
            ? `
          <label class="check-label">
            <input id="settings-exclusive" type="checkbox" ${settings.exclusive_mode ? "checked" : ""} />
            <span>Prefer WASAPI Exclusive output mode</span>
          </label>
          <label class="check-label">
            <input id="settings-advanced-capture" type="checkbox" ${settings.advanced_capture ? "checked" : ""} />
            <span>Advanced: show manual capture loopback picker</span>
          </label>
        `
            : ""
        }

        ${
          bootstrap.platform === "macos"
            ? `<button id="settings-os-btn" type="button">Open Privacy &amp; Security Settings</button>`
            : bootstrap.platform === "windows"
              ? `<button id="settings-os-btn" type="button">Open Windows Sound Settings</button>`
              : ""
        }

        <div class="divider" role="separator"></div>

        <div class="form-field">
          <span class="eyebrow">Limitations</span>
          <ol class="limitations-list">
            <li>AudioBridge routes system audio to your chosen output; it is a software audio router, not a DAC.</li>
            <li>Selecting 96 kHz or 192 kHz changes the hardware output rate (reducing imaging artifacts on some DACs), but does not extend frequency response beyond the original audio.</li>
            <li>The 30–500 ms buffer keeps independent clocks glitch-free, so video lags behind audio playback by that buffer — best suited for music listening.</li>
            <li>Protected DRM media (HDCP/FairPlay) or exclusive-mode apps may prevent system-wide capture on macOS and Windows.</li>
            <li>On Windows in shared mode, the output rate follows Windows Sound settings unless WASAPI Exclusive mode is active.</li>
          </ol>
        </div>

        <div class="modal-footer">
          <button id="settings-done-btn" type="button" class="primary">Done</button>
        </div>
      </div>
    </div>
  `;

  qs<HTMLDivElement>("modal-backdrop").addEventListener("click", (ev) => {
    if (ev.target === qs<HTMLDivElement>("modal-backdrop")) closeModal();
  });
  qs<HTMLButtonElement>("modal-close-btn").addEventListener("click", closeModal);
  qs<HTMLButtonElement>("settings-done-btn").addEventListener("click", closeModal);

  qs<HTMLButtonElement>("settings-toggle-routing-btn").addEventListener("click", async () => {
    const btn = qs<HTMLButtonElement>("settings-toggle-routing-btn");
    btn.disabled = true;
    if (status.state === "stopped") {
      await invoke("start_routing");
    } else {
      await invoke("stop_routing");
    }
    window.setTimeout(async () => {
      await refreshStatus();
      if (activeModal === "settings") openSettingsModal();
    }, 120);
  });

  const autostart = qs<HTMLInputElement>("settings-autostart");
  autostart.addEventListener("change", async () => {
    try {
      settings.start_on_login = await invoke<boolean>("set_start_on_login", {
        enabled: autostart.checked,
      });
    } catch {
      autostart.checked = settings.start_on_login;
    }
  });

  const lfe = qs<HTMLInputElement>("settings-lfe");
  lfe.addEventListener("change", () => {
    settings.include_lfe = lfe.checked;
    void invoke("set_include_lfe", { includeLfe: settings.include_lfe });
    schedulePersistAudioParams(true);
  });

  if (bootstrap.platform === "windows") {
    qs<HTMLInputElement>("settings-exclusive").addEventListener("change", async (ev) => {
      settings.exclusive_mode = (ev.target as HTMLInputElement).checked;
      await commitRoutingConfig();
      await refreshStatus();
    });
    qs<HTMLInputElement>("settings-advanced-capture").addEventListener("change", async (ev) => {
      settings.advanced_capture = (ev.target as HTMLInputElement).checked;
      await commitRoutingConfig();
    });
  }

  const osBtn = document.getElementById("settings-os-btn");
  if (osBtn) {
    osBtn.addEventListener("click", async () => {
      if (bootstrap.platform === "macos") {
        await invoke("open_privacy_settings");
      } else if (bootstrap.platform === "windows") {
        await invoke("open_sound_settings");
      }
    });
  }

  qs<HTMLButtonElement>("settings-done-btn").focus();
}

function closeModal(): void {
  activeModal = null;
  qs<HTMLDivElement>("modal-root").innerHTML = "";
  lastModalTrigger?.focus();
  lastModalTrigger = null;
}

async function refreshDeviceList(): Promise<void> {
  const payload = await invoke<DevicesPayload>("list_devices");
  captures = payload.captures;
  outputs = payload.outputs;
  hasVirtualLoopback = payload.has_virtual_loopback;
  renderRouteCard();
  renderAlerts();
}

async function refreshStatus(): Promise<void> {
  status = await invoke<StatusSnapshot>("get_status");
  renderHeaderStatus();
  renderRouteCard();
  renderAlerts();
  renderStatsStrip();
}

async function init(): Promise<void> {
  bootstrap = await invoke<BootstrapPayload>("get_bootstrap");
  settings = bootstrap.settings;
  status = bootstrap.status;
  captures = bootstrap.captures;
  outputs = bootstrap.outputs;
  supportedRates = bootstrap.supported_rates;
  hasVirtualLoopback = bootstrap.has_virtual_loopback;

  renderShell();
  wireMainControls();
  renderAll();

  await listen<EngineEvent>("engine-event", async () => {
    await refreshStatus();
  });

  await listen<DevicesPayload>("devices-changed", (ev) => {
    captures = ev.payload.captures;
    outputs = ev.payload.outputs;
    hasVirtualLoopback = ev.payload.has_virtual_loopback;
    renderRouteCard();
    renderAlerts();
  });

  await listen<boolean>("mute-changed", (ev) => {
    settings.muted = ev.payload;
    renderVolumeAndBuffer();
  });

  // Poll engine/ring-buffer telemetry at ~10 Hz
  window.setInterval(() => {
    void refreshStatus();
  }, 100);

  // Cleanly consume supportedRates state for debugging if needed
  void supportedRates;
  void (0 as unknown as CaptureMode);
}

void init();
