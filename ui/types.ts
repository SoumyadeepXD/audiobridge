export type CaptureMode = "auto" | "cpal_input" | "mac_os_tap";

export type EngineStateKind =
  | "stopped"
  | "running"
  | "idle"
  | "rebuffering"
  | "device_lost"
  | "reconnecting"
  | "error";

export interface DeviceInfo {
  name: string;
  channels: number;
  sample_rate: number;
  is_default: boolean;
}

export interface OutputFormatOption {
  sample_rate: number;
  bits_per_sample: number;
  channels: number;
  label: string;
  is_native: boolean;
}

export interface ExclusiveFormat {
  sample_rate: number | null;
  bits_per_sample: number | null;
}

export interface EqPresetDto {
  name: string;
  preamp_db: number;
  gains_db: number[];
}

export interface AppSettings {
  capture_device: string | null;
  capture_mode: CaptureMode;
  output_device: string | null;
  latency_ms: number;
  sample_rate: number | null;
  volume: number;
  muted: boolean;
  eq_enabled: boolean;
  eq_preset: string;
  preamp_db: number;
  eq_bands: number[];
  include_lfe: boolean;
  exclusive_mode: boolean;
  exclusive_format: ExclusiveFormat;
  advanced_capture: boolean;
  start_on_login: boolean;
  first_run_acknowledged: boolean;
}

export interface StatusSnapshot {
  running: boolean;
  state: EngineStateKind;
  capture_name: string;
  output_name: string;
  output_driver: string;
  primed: boolean;
  idle: boolean;
  capture_active: boolean;
  fill_frames: number;
  target_frames: number;
  ratio_ppm: number;
  underruns: number;
  overruns: number;
  in_rate: number;
  out_rate: number;
  in_channels: number;
  out_channels: number;
  exclusive_active: boolean;
  exclusive_fallback_reason: string | null;
  last_error: string | null;
  error_kind: string | null;
}

export interface BootstrapPayload {
  platform: "macos" | "windows" | "linux";
  macos_version: string;
  supports_macos_tap: boolean;
  has_virtual_loopback: boolean;
  settings: AppSettings;
  presets: EqPresetDto[];
  band_freqs: number[];
  captures: DeviceInfo[];
  outputs: DeviceInfo[];
  supported_rates: number[];
  exclusive_formats: OutputFormatOption[];
  status: StatusSnapshot;
}

export interface DevicesPayload {
  captures: DeviceInfo[];
  outputs: DeviceInfo[];
  has_virtual_loopback: boolean;
  exclusive_formats: OutputFormatOption[];
}
