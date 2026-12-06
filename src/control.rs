use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

pub const MAX_CH: usize = 8;
pub const NUM_BANDS: usize = 10;
pub const BAND_FREQS: [f32; NUM_BANDS] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];
pub const MAX_GAIN_DB: f32 = 12.0;
pub const IDLE_TIMEOUT_MS: u64 = 250;

#[derive(Clone, Copy, Debug)]
pub struct EqParams {
    pub enabled: bool,
    pub preamp_db: f32,
    pub gains_db: [f32; NUM_BANDS],
}

/// UI -> audio thread parameters. Lock-free. EQ changes bump `version`
/// so the audio thread recomputes coefficients only when needed.
pub struct Control {
    volume: AtomicU32,
    muted: AtomicBool,
    eq_enabled: AtomicBool,
    preamp_db: AtomicU32,
    bands: [AtomicU32; NUM_BANDS],
    include_lfe: AtomicBool,
    version: AtomicU32,
}

impl Default for Control {
    fn default() -> Self {
        Self::new()
    }
}

impl Control {
    pub fn new() -> Self {
        Self {
            volume: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
            eq_enabled: AtomicBool::new(false),
            preamp_db: AtomicU32::new(0.0f32.to_bits()),
            bands: std::array::from_fn(|_| AtomicU32::new(0.0f32.to_bits())),
            include_lfe: AtomicBool::new(false),
            version: AtomicU32::new(0),
        }
    }

    /// Linear gain, 0.0..=2.0 (1.0 = unity).
    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 2.0).to_bits(), Relaxed);
    }
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Relaxed))
    }
    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Relaxed);
    }
    pub fn muted(&self) -> bool {
        self.muted.load(Relaxed)
    }
    pub fn set_include_lfe(&self, include: bool) {
        self.include_lfe.store(include, Relaxed);
    }
    pub fn include_lfe(&self) -> bool {
        self.include_lfe.load(Relaxed)
    }
    pub fn set_eq_enabled(&self, on: bool) {
        self.eq_enabled.store(on, Relaxed);
        self.bump();
    }
    pub fn eq_enabled(&self) -> bool {
        self.eq_enabled.load(Relaxed)
    }
    pub fn set_preamp_db(&self, db: f32) {
        self.preamp_db
            .store(db.clamp(-MAX_GAIN_DB, MAX_GAIN_DB).to_bits(), Relaxed);
        self.bump();
    }
    pub fn preamp_db(&self) -> f32 {
        f32::from_bits(self.preamp_db.load(Relaxed))
    }
    pub fn set_band_db(&self, band: usize, db: f32) {
        if band < NUM_BANDS {
            self.bands[band].store(db.clamp(-MAX_GAIN_DB, MAX_GAIN_DB).to_bits(), Relaxed);
            self.bump();
        }
    }
    pub fn set_all_bands_db(&self, gains: &[f32; NUM_BANDS]) {
        for (a, g) in self.bands.iter().zip(gains) {
            a.store(g.clamp(-MAX_GAIN_DB, MAX_GAIN_DB).to_bits(), Relaxed);
        }
        self.bump();
    }
    pub fn eq_snapshot(&self) -> EqParams {
        EqParams {
            enabled: self.eq_enabled.load(Relaxed),
            preamp_db: f32::from_bits(self.preamp_db.load(Relaxed)),
            gains_db: std::array::from_fn(|i| f32::from_bits(self.bands[i].load(Relaxed))),
        }
    }
    pub fn version(&self) -> u32 {
        self.version.load(Relaxed)
    }
    fn bump(&self) {
        self.version.fetch_add(1, Relaxed);
    }
}

/// Audio thread -> UI. Poll these a few times per second.
pub struct Stats {
    /// Output starved while capture was active (capture too slow / glitch).
    pub underruns: AtomicU64,
    /// Capture overflowed the ring (output too slow / stopped).
    pub overruns: AtomicU64,
    /// Smoothed ring fill in input frames.
    pub fill_frames: AtomicU32,
    /// Current resampler correction vs nominal ratio, parts per million.
    pub ratio_ppm: AtomicI32,
    /// True once the buffer reached target and audio is flowing.
    pub primed: AtomicBool,
    /// True while capture callbacks are delivering data within `IDLE_TIMEOUT_MS`.
    pub capture_active: AtomicBool,
    /// True when no capture data has arrived for > `IDLE_TIMEOUT_MS` (250 ms).
    pub idle: AtomicBool,
    pub in_rate: AtomicU32,
    pub out_rate: AtomicU32,
    pub in_channels: AtomicU32,
    pub out_channels: AtomicU32,
    pub target_frames: AtomicU32,
    last_capture_ms: AtomicU64,
    epoch: Instant,
}

impl Default for Stats {
    fn default() -> Self {
        Self::new()
    }
}

impl Stats {
    pub fn new() -> Self {
        Self {
            underruns: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
            fill_frames: AtomicU32::new(0),
            ratio_ppm: AtomicI32::new(0),
            primed: AtomicBool::new(false),
            capture_active: AtomicBool::new(false),
            idle: AtomicBool::new(false),
            in_rate: AtomicU32::new(0),
            out_rate: AtomicU32::new(0),
            in_channels: AtomicU32::new(0),
            out_channels: AtomicU32::new(0),
            target_frames: AtomicU32::new(0),
            last_capture_ms: AtomicU64::new(u64::MAX),
            epoch: Instant::now(),
        }
    }

    #[inline]
    pub fn elapsed_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Called by the capture callback whenever frames arrive. Lock-free and allocation-free.
    #[inline]
    pub fn mark_capture_active(&self) {
        self.mark_capture_at_ms(self.elapsed_ms());
    }

    #[inline]
    pub fn mark_capture_at_ms(&self, ts_ms: u64) {
        self.last_capture_ms.store(ts_ms, Relaxed);
        self.capture_active.store(true, Relaxed);
        self.idle.store(false, Relaxed);
    }

    #[inline]
    pub fn last_capture_ms(&self) -> u64 {
        self.last_capture_ms.load(Relaxed)
    }

    /// Returns true if no capture data has been received for > 250 ms, syncing `idle` and `capture_active`.
    #[inline]
    pub fn is_idle(&self) -> bool {
        self.is_idle_at_ms(self.elapsed_ms())
    }

    #[inline]
    pub fn is_idle_at_ms(&self, now_ms: u64) -> bool {
        let last = self.last_capture_ms.load(Relaxed);
        let idle = if last == u64::MAX {
            now_ms > IDLE_TIMEOUT_MS
        } else {
            now_ms.saturating_sub(last) > IDLE_TIMEOUT_MS
        };
        self.idle.store(idle, Relaxed);
        self.capture_active
            .store(!idle && last != u64::MAX, Relaxed);
        idle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_detection_transitions_after_250ms() {
        let s = Stats::new();
        assert!(!s.is_idle_at_ms(100));
        assert!(s.is_idle_at_ms(251));
        assert!(s.idle.load(Relaxed));
        assert!(!s.capture_active.load(Relaxed));

        s.mark_capture_at_ms(300);
        assert!(!s.is_idle_at_ms(400));
        assert!(!s.is_idle_at_ms(550));
        assert!(!s.idle.load(Relaxed));
        assert!(s.capture_active.load(Relaxed));

        assert!(s.is_idle_at_ms(551));
        assert!(s.idle.load(Relaxed));
        assert!(!s.capture_active.load(Relaxed));
    }
}
