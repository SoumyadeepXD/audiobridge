use crate::control::{Control, Stats, MAX_CH};
use crate::dsp::{catmull_rom, Equalizer};
use ringbuf::traits::{Consumer, Observer};
use ringbuf::HeapCons;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

/// Max resampler correction (+-0.5% = +-5000 ppm, inaudible; real clock drift is < 200 ppm).
const MAX_ADJ: f64 = 0.005;
/// Closed-loop natural frequency (rad/s) and damping of the buffer-fill controller.
const OMEGA: f64 = 0.2;
const ZETA: f64 = 1.0;
/// Smoothing of measured fill (per callback). Removes callback-interleave jitter.
const FILL_ALPHA: f64 = 0.05;
/// Per-sample volume smoothing (~10 ms at 48 kHz). Avoids zipper noise.
const GAIN_SMOOTH: f32 = 0.002;

/// -3 dB power-preserving downmix coefficient (`1 / sqrt(2)`) per ITU-R BS.775.
const ATTEN_3DB: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Output-side processor. Lives inside the output callback.
///
/// Drift control: capture and output run on different hardware clocks, so the
/// ring fill slowly creeps up or down. A PI controller measures fill vs target
/// and nudges the resampling ratio by a few ppm to hold it steady. No clicks,
/// no periodic drops, no unbounded latency growth.
pub struct Renderer {
    cons: HeapCons<f32>,
    in_ch: usize,
    out_ch: usize,
    base_ratio: f64, // input frames consumed per output frame
    ratio: f64,
    frac: f64,
    hist: [[f32; MAX_CH]; 4],
    primed: bool,
    pending_underrun_capture_ts: Option<u64>,
    target_frames: usize,
    fill_smooth: f64,
    integral: f64,
    kp: f64,
    ki: f64,
    i_max: f64,
    out_rate: f64,
    gain: f32,
    eq: Equalizer,
    eq_version: u32,
    ctl: Arc<Control>,
    stats: Arc<Stats>,
}

impl Renderer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cons: HeapCons<f32>,
        in_ch: usize,
        out_ch: usize,
        in_rate: u32,
        out_rate: u32,
        target_ms: u32,
        ctl: Arc<Control>,
        stats: Arc<Stats>,
    ) -> Self {
        let lat_s = target_ms as f64 / 1000.0;
        let target_frames = ((in_rate as f64) * lat_s).round() as usize;
        // Gains scale with latency so the loop dynamics stay the same in seconds.
        let kp = 2.0 * ZETA * OMEGA * lat_s;
        let ki = OMEGA * OMEGA * lat_s;
        stats.in_rate.store(in_rate, Relaxed);
        stats.out_rate.store(out_rate, Relaxed);
        stats.in_channels.store(in_ch as u32, Relaxed);
        stats.out_channels.store(out_ch as u32, Relaxed);
        stats.target_frames.store(target_frames as u32, Relaxed);
        stats.primed.store(false, Relaxed);
        stats.fill_frames.store(0, Relaxed);
        stats.ratio_ppm.store(0, Relaxed);
        let base = in_rate as f64 / out_rate as f64;
        Self {
            cons,
            in_ch,
            out_ch,
            base_ratio: base,
            ratio: base,
            frac: 0.0,
            hist: [[0.0; MAX_CH]; 4],
            primed: false,
            pending_underrun_capture_ts: None,
            target_frames,
            fill_smooth: target_frames as f64,
            integral: 0.0,
            kp,
            ki,
            i_max: MAX_ADJ / ki,
            out_rate: out_rate as f64,
            gain: 0.0, // fade in from silence
            eq: Equalizer::new(out_rate),
            eq_version: u32::MAX,
            ctl,
            stats,
        }
    }

    /// Fill `out` (interleaved, `out_ch` channels) with processed audio.
    pub fn render(&mut self, out: &mut [f32]) {
        let oc = self.out_ch;
        let frames = out.len() / oc;

        let idle = self.stats.is_idle();
        if let Some(ts) = self.pending_underrun_capture_ts {
            if idle {
                // Capture stopped delivering packets (WASAPI idle silence), not a glitch.
                self.pending_underrun_capture_ts = None;
            } else if self.stats.last_capture_ms() != ts {
                // Capture was active and delivered new data after starvation: real underrun.
                self.stats.underruns.fetch_add(1, Relaxed);
                self.pending_underrun_capture_ts = None;
            }
        }

        let v = self.ctl.version();
        if v != self.eq_version {
            let p = self.ctl.eq_snapshot();
            self.eq.update(&p);
            self.eq_version = v;
        }

        if !self.primed && !self.try_prime() {
            out.fill(0.0);
            return;
        }
        self.update_ratio(frames);

        let target_gain = if self.ctl.muted() {
            0.0
        } else {
            self.ctl.volume()
        };
        let include_lfe = self.ctl.include_lfe();
        for i in 0..frames {
            let Some(fr) = self.next_frame() else {
                if !self.stats.is_idle() {
                    let last = self.stats.last_capture_ms();
                    if last == u64::MAX {
                        self.stats.underruns.fetch_add(1, Relaxed);
                    } else {
                        self.pending_underrun_capture_ts = Some(last);
                    }
                }
                self.primed = false;
                self.stats.primed.store(false, Relaxed);
                self.gain = 0.0; // fade back in after rebuffering
                out[i * oc..].fill(0.0);
                return;
            };
            let o = &mut out[i * oc..(i + 1) * oc];
            self.map_channels(&fr, o, include_lfe);
            self.eq.process(o);
            self.gain += (target_gain - self.gain) * GAIN_SMOOTH;
            for s in o.iter_mut() {
                *s = (*s * self.gain).clamp(-1.0, 1.0);
            }
        }
        // Tail of a callback that ended on an exact frame boundary needs no handling.
    }

    /// Wait until the ring holds `target_frames`, then discard any excess so
    /// latency starts exactly at the target, and load resampler history.
    fn try_prime(&mut self) -> bool {
        let avail = self.cons.occupied_len() / self.in_ch;
        if avail < self.target_frames.max(8) {
            return false;
        }
        let excess = (avail - self.target_frames) * self.in_ch;
        self.cons.skip(excess);
        for k in 0..4 {
            let Some(f) = self.pull() else { return false };
            self.hist[k] = f;
        }
        self.frac = 0.0;
        self.integral = 0.0;
        self.fill_smooth = self.target_frames as f64;
        self.ratio = self.base_ratio;
        self.primed = true;
        self.stats.primed.store(true, Relaxed);
        true
    }

    fn update_ratio(&mut self, out_frames: usize) {
        let fill = (self.cons.occupied_len() / self.in_ch) as f64;
        self.fill_smooth += (fill - self.fill_smooth) * FILL_ALPHA;
        let t = self.target_frames as f64;
        let err = (self.fill_smooth - t) / t; // >0: buffer too full -> consume faster
        let dt = out_frames as f64 / self.out_rate;
        self.integral = (self.integral + err * dt).clamp(-self.i_max, self.i_max);
        let adj = (self.kp * err + self.ki * self.integral).clamp(-MAX_ADJ, MAX_ADJ);
        self.ratio = self.base_ratio * (1.0 + adj);
        self.stats
            .fill_frames
            .store(self.fill_smooth as u32, Relaxed);
        self.stats.ratio_ppm.store((adj * 1e6) as i32, Relaxed);
    }

    #[inline]
    fn pull(&mut self) -> Option<[f32; MAX_CH]> {
        if self.cons.occupied_len() < self.in_ch {
            return None;
        }
        let mut f = [0.0f32; MAX_CH];
        self.cons.pop_slice(&mut f[..self.in_ch]);
        Some(f)
    }

    /// Next resampled input-channel frame, or None on underrun.
    #[inline]
    fn next_frame(&mut self) -> Option<[f32; MAX_CH]> {
        while self.frac >= 1.0 {
            self.frac -= 1.0;
            let f = self.pull()?;
            self.hist[0] = self.hist[1];
            self.hist[1] = self.hist[2];
            self.hist[2] = self.hist[3];
            self.hist[3] = f;
        }
        let t = self.frac as f32;
        let mut o = [0.0f32; MAX_CH];
        for c in 0..self.in_ch {
            o[c] = catmull_rom(
                self.hist[0][c],
                self.hist[1][c],
                self.hist[2][c],
                self.hist[3][c],
                t,
            );
        }
        self.frac += self.ratio;
        Some(o)
    }

    #[inline]
    fn map_channels(&self, fr: &[f32; MAX_CH], out: &mut [f32], include_lfe: bool) {
        downmix_frame(fr, self.in_ch, out, include_lfe);
    }
}

/// Map `in_ch` interleaved input channels to `out.len()` output channels.
/// Implements ITU-R BS.775 downmix for multichannel -> stereo (center and surrounds at -3 dB,
/// LFE dropped by default unless `include_lfe` is true).
#[inline]
pub fn downmix_frame(fr: &[f32; MAX_CH], in_ch: usize, out: &mut [f32], include_lfe: bool) {
    let oc = out.len();
    if in_ch == oc {
        out.copy_from_slice(&fr[..in_ch]);
    } else if in_ch == 1 {
        out.fill(fr[0]);
    } else if oc == 1 {
        out[0] = fr[..in_ch].iter().sum::<f32>() / in_ch as f32;
    } else if oc == 2 {
        match in_ch {
            // 3.0 / 2.1 (FL, FR, C)
            3 => {
                out[0] = fr[0] + ATTEN_3DB * fr[2];
                out[1] = fr[1] + ATTEN_3DB * fr[2];
            }
            // Quad (FL, FR, BL, BR)
            4 => {
                out[0] = fr[0] + ATTEN_3DB * fr[2];
                out[1] = fr[1] + ATTEN_3DB * fr[3];
            }
            // 5.0 (FL, FR, C, SL, SR)
            5 => {
                out[0] = fr[0] + ATTEN_3DB * (fr[2] + fr[3]);
                out[1] = fr[1] + ATTEN_3DB * (fr[2] + fr[4]);
            }
            // 5.1 (FL, FR, C, LFE, SL, SR) — ITU-R BS.775
            6 => {
                let lfe = if include_lfe { ATTEN_3DB * fr[3] } else { 0.0 };
                out[0] = fr[0] + ATTEN_3DB * (fr[2] + fr[4]) + lfe;
                out[1] = fr[1] + ATTEN_3DB * (fr[2] + fr[5]) + lfe;
            }
            // 6.1 (FL, FR, C, LFE, BC, SL, SR)
            7 => {
                let lfe = if include_lfe { ATTEN_3DB * fr[3] } else { 0.0 };
                out[0] = fr[0] + ATTEN_3DB * (fr[2] + fr[4] + fr[5]) + lfe;
                out[1] = fr[1] + ATTEN_3DB * (fr[2] + fr[4] + fr[6]) + lfe;
            }
            // 7.1 (FL, FR, C, LFE, BL, BR, SL, SR) — ITU-R BS.775
            8 => {
                let lfe = if include_lfe { ATTEN_3DB * fr[3] } else { 0.0 };
                out[0] = fr[0] + ATTEN_3DB * (fr[2] + fr[4] + fr[6]) + lfe;
                out[1] = fr[1] + ATTEN_3DB * (fr[2] + fr[5] + fr[7]) + lfe;
            }
            _ => {
                let (mut l, mut r, mut nl, mut nr) = (0.0, 0.0, 0.0, 0.0);
                for (c, &sample) in fr[..in_ch].iter().enumerate() {
                    if c % 2 == 0 {
                        l += sample;
                        nl += 1.0;
                    } else {
                        r += sample;
                        nr += 1.0;
                    }
                }
                out[0] = l / nl;
                out[1] = if nr > 0.0 { r / nr } else { l / nl };
            }
        }
    } else {
        for (c, o) in out.iter_mut().enumerate() {
            *o = if c < in_ch { fr[c] } else { 0.0 };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::traits::{Producer, Split};
    use ringbuf::HeapRb;

    /// 44.1k capture -> 48k output with a deliberate +300 ppm clock error:
    /// buffer must stay near target, no underruns, output stays a clean sine.
    #[test]
    fn drift_is_absorbed_without_glitches() {
        let (in_rate, out_rate) = (44100u32, 48000u32);
        let rb = HeapRb::<f32>::new(44100);
        let (mut prod, cons) = rb.split();
        let ctl = Arc::new(Control::new());
        let stats = Arc::new(Stats::default());
        let mut r = Renderer::new(cons, 1, 1, in_rate, out_rate, 60, ctl, stats.clone());

        let real_in_rate = in_rate as f64 * 1.0003;
        let (mut phase_in, mut produced, mut consumed) = (0.0f64, 0.0f64, 0.0f64);
        let step = 2.0 * std::f64::consts::PI * 440.0 / in_rate as f64;
        let mut out = vec![0.0f32; 480];
        let mut prev = 0.0f32;
        let mut max_jump = 0.0f32;
        let mut started = false;

        for iter in 0..3000 {
            // 10 ms of wall-clock time per iteration
            produced += real_in_rate * 0.01;
            while consumed + 1.0 <= produced {
                prod.try_push((phase_in.sin() * 0.5) as f32).ok();
                phase_in += step;
                consumed += 1.0;
            }
            r.render(&mut out);
            if stats.primed.load(Relaxed) && iter > 50 {
                for &s in &out {
                    if started {
                        max_jump = max_jump.max((s - prev).abs());
                    }
                    prev = s;
                    started = true;
                }
            }
        }
        assert_eq!(stats.underruns.load(Relaxed), 0);
        let fill = stats.fill_frames.load(Relaxed) as f32;
        let target = stats.target_frames.load(Relaxed) as f32;
        assert!(
            (fill - target).abs() < target * 0.25,
            "fill {fill} target {target}"
        );
        // max natural slope of 0.5*sin(440Hz @ 48k) is 0.5*2*pi*440/48000 ~= 0.0288
        assert!(max_jump < 0.0288 * 1.5, "jump {max_jump}");
    }

    #[test]
    fn bs775_5_1_downmix_coeffs_and_lfe_setting() {
        let mut out = [0.0f32; 2];

        // FL / FR pass through at unity
        let fl = [0.8, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        downmix_frame(&fl, 6, &mut out, false);
        assert!((out[0] - 0.8).abs() < 1e-6);
        assert!((out[1] - 0.0).abs() < 1e-6);

        // Center mixed equally to L and R at -3 dB
        let c = [0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        downmix_frame(&c, 6, &mut out, false);
        assert!((out[0] - ATTEN_3DB).abs() < 1e-6);
        assert!((out[1] - ATTEN_3DB).abs() < 1e-6);

        // Surrounds SL/SR mixed to L/R at -3 dB
        let surr = [0.0, 0.0, 0.0, 0.0, 0.5, -0.5, 0.0, 0.0];
        downmix_frame(&surr, 6, &mut out, false);
        assert!((out[0] - 0.5 * ATTEN_3DB).abs() < 1e-6);
        assert!((out[1] + 0.5 * ATTEN_3DB).abs() < 1e-6);

        // LFE dropped by default, included at -3 dB when enabled
        let lfe = [0.0, 0.0, 0.0, 0.9, 0.0, 0.0, 0.0, 0.0];
        downmix_frame(&lfe, 6, &mut out, false);
        assert_eq!(out, [0.0, 0.0]);
        downmix_frame(&lfe, 6, &mut out, true);
        assert!((out[0] - 0.9 * ATTEN_3DB).abs() < 1e-6);
        assert!((out[1] - 0.9 * ATTEN_3DB).abs() < 1e-6);
    }

    #[test]
    fn bs775_7_1_downmix_coeffs_and_lfe_setting() {
        let mut out = [0.0f32; 2];
        // 7.1: FL, FR, C, LFE, BL, BR, SL, SR
        let fr = [0.2, 0.3, 0.4, 0.5, 0.6, 0.1, 0.2, 0.4];

        downmix_frame(&fr, 8, &mut out, false);
        let expected_l = 0.2 + ATTEN_3DB * (0.4 + 0.6 + 0.2);
        let expected_r = 0.3 + ATTEN_3DB * (0.4 + 0.1 + 0.4);
        assert!((out[0] - expected_l).abs() < 1e-6);
        assert!((out[1] - expected_r).abs() < 1e-6);

        downmix_frame(&fr, 8, &mut out, true);
        assert!((out[0] - (expected_l + ATTEN_3DB * 0.5)).abs() < 1e-6);
        assert!((out[1] - (expected_r + ATTEN_3DB * 0.5)).abs() < 1e-6);
    }

    #[test]
    fn idle_starvation_does_not_count_as_underrun() {
        let rb = HeapRb::<f32>::new(4800);
        let (mut prod, cons) = rb.split();
        let ctl = Arc::new(Control::new());
        let stats = Arc::new(Stats::new());
        let mut r = Renderer::new(cons, 1, 1, 48000, 48000, 30, ctl, stats.clone());

        // Prime the renderer (30ms @ 48kHz = 1440 frames) and simulate active capture.
        stats.mark_capture_active();
        for _ in 0..1600 {
            prod.try_push(0.1).ok();
        }
        let mut out = vec![0.0f32; 480];
        r.render(&mut out);
        assert!(stats.primed.load(Relaxed));

        // Drain the ring completely without any new capture packets (like WASAPI idle pause).
        for _ in 0..5 {
            r.render(&mut out);
        }
        assert!(!stats.primed.load(Relaxed));

        // Wait past 250ms idle threshold; render should classify starvation as idle, not underrun.
        std::thread::sleep(std::time::Duration::from_millis(270));
        r.render(&mut out);
        assert!(stats.idle.load(Relaxed));
        assert_eq!(stats.underruns.load(Relaxed), 0);
    }

    #[test]
    fn active_capture_starvation_counts_as_underrun() {
        let rb = HeapRb::<f32>::new(4800);
        let (mut prod, cons) = rb.split();
        let ctl = Arc::new(Control::new());
        let stats = Arc::new(Stats::new());
        let mut r = Renderer::new(cons, 1, 1, 48000, 48000, 30, ctl, stats.clone());

        stats.mark_capture_active();
        for _ in 0..1500 {
            prod.try_push(0.1).ok();
        }
        let mut out = vec![0.0f32; 480];
        r.render(&mut out);
        assert!(stats.primed.load(Relaxed));

        // Drain ring -> starvation occurs while capture is active.
        for _ in 0..5 {
            r.render(&mut out);
        }
        assert!(!stats.primed.load(Relaxed));

        // Simulate capture still running (delivering next packet within 250 ms).
        std::thread::sleep(std::time::Duration::from_millis(15));
        stats.mark_capture_active();
        r.render(&mut out);
        assert_eq!(stats.underruns.load(Relaxed), 1);
    }
}
