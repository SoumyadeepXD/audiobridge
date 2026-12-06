use crate::control::{EqParams, BAND_FREQS, MAX_CH, NUM_BANDS};
use std::f32::consts::PI;

const Q: f32 = 1.41; // ~1 octave bandwidth
const ACTIVE_EPS_DB: f32 = 0.01;

#[derive(Clone, Copy)]
struct Coeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl Coeffs {
    const IDENTITY: Coeffs = Coeffs {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    /// RBJ peaking EQ.
    fn peaking(sr: f32, f0: f32, q: f32, gain_db: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * f0 / sr;
        let alpha = w0.sin() / (2.0 * q);
        let cw = w0.cos();
        let a0 = 1.0 + alpha / a;
        Coeffs {
            b0: (1.0 + alpha * a) / a0,
            b1: (-2.0 * cw) / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: (-2.0 * cw) / a0,
            a2: (1.0 - alpha / a) / a0,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct State {
    z1: f32,
    z2: f32,
}

#[inline]
fn tick(c: &Coeffs, s: &mut State, x: f32) -> f32 {
    // transposed direct form II
    let y = c.b0 * x + s.z1;
    s.z1 = c.b1 * x - c.a1 * y + s.z2;
    s.z2 = c.b2 * x - c.a2 * y;
    y
}

/// 10-band graphic EQ + preamp. Allocation-free after construction.
pub struct Equalizer {
    sr: f32,
    coeffs: [Coeffs; NUM_BANDS],
    active: [bool; NUM_BANDS],
    state: [[State; NUM_BANDS]; MAX_CH],
    preamp: f32,
    enabled: bool,
}

impl Equalizer {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sr: sample_rate as f32,
            coeffs: [Coeffs::IDENTITY; NUM_BANDS],
            active: [false; NUM_BANDS],
            state: [[State::default(); NUM_BANDS]; MAX_CH],
            preamp: 1.0,
            enabled: false,
        }
    }

    pub fn update(&mut self, p: &EqParams) {
        self.enabled = p.enabled;
        self.preamp = 10f32.powf(p.preamp_db / 20.0);
        for i in 0..NUM_BANDS {
            let g = p.gains_db[i];
            let f = BAND_FREQS[i];
            self.active[i] = g.abs() > ACTIVE_EPS_DB && f < self.sr * 0.45;
            self.coeffs[i] = if self.active[i] {
                Coeffs::peaking(self.sr, f, Q, g)
            } else {
                Coeffs::IDENTITY
            };
        }
    }

    /// Process one interleaved frame (len <= MAX_CH) in place.
    #[inline]
    pub fn process(&mut self, frame: &mut [f32]) {
        if !self.enabled {
            return;
        }
        for (ch, x) in frame.iter_mut().enumerate() {
            let mut v = *x * self.preamp;
            for b in 0..NUM_BANDS {
                if self.active[b] {
                    v = tick(&self.coeffs[b], &mut self.state[ch][b], v);
                }
            }
            *x = v;
        }
    }
}

/// 4-point Catmull-Rom interpolation between p1 and p2, t in [0,1).
#[inline]
pub fn catmull_rom(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let a = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
    let b = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
    let c = -0.5 * p0 + 0.5 * p2;
    ((a * t + b) * t + c) * t + p1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms_after(eq: &mut Equalizer, freq: f32, sr: f32) -> f32 {
        let n = (sr * 0.5) as usize;
        let mut sum = 0.0f64;
        let mut cnt = 0usize;
        for i in 0..n {
            let mut f = [(2.0 * PI * freq * i as f32 / sr).sin()];
            eq.process(&mut f);
            if i > n / 2 {
                sum += (f[0] as f64).powi(2);
                cnt += 1;
            }
        }
        (sum / cnt as f64).sqrt() as f32
    }

    #[test]
    fn eq_boost_at_center_is_about_6db() {
        let mut eq = Equalizer::new(48000);
        let mut gains = [0.0; NUM_BANDS];
        gains[5] = 6.0; // 1 kHz
        eq.update(&EqParams {
            enabled: true,
            preamp_db: 0.0,
            gains_db: gains,
        });
        let ratio = rms_after(&mut eq, 1000.0, 48000.0) / (1.0 / 2f32.sqrt());
        assert!((ratio - 1.995).abs() < 0.06, "ratio {ratio}");
    }

    #[test]
    fn eq_flat_is_transparent() {
        let mut eq = Equalizer::new(44100);
        eq.update(&EqParams {
            enabled: true,
            preamp_db: 0.0,
            gains_db: [0.0; NUM_BANDS],
        });
        let mut f = [0.3, -0.7];
        eq.process(&mut f);
        assert_eq!(f, [0.3, -0.7]);
    }
}
