//! audiobridge core engine.
//!
//! capture device -> lock-free ring -> drift-compensated resampler
//!   -> channel map -> EQ -> volume -> output device
//!
//! Real-time rules for everything that runs inside an audio callback:
//! no allocation, no locks, no blocking I/O, no logging. Talk to the
//! callbacks only through `Control` (UI -> audio) and `Stats` (audio -> UI).

pub mod capture;
pub mod config;
pub mod control;
pub mod devices;
pub mod dsp;
pub mod engine;
pub mod manager;
pub mod output;
pub mod render;

pub use config::{AppSettings, EqPreset, EQ_PRESETS};
pub use control::{Control, Stats, BAND_FREQS, IDLE_TIMEOUT_MS, MAX_CH, NUM_BANDS};
pub use engine::{
    supported_output_rates, CaptureMode, CaptureSource, Engine, EngineConfig, EngineError,
    ExclusiveFormat,
};
pub use manager::{EngineCommand, EngineEvent, EngineManager, EngineStateKind, StatusSnapshot};
