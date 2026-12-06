use crate::control::{Control, Stats, MAX_CH};
use crate::devices;
use crate::render::Renderer;
use anyhow::{bail, Context, Result};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use ringbuf::traits::{Observer, Producer, Split};
use ringbuf::{HeapProd, HeapRb};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    PermissionDenied(String),
    FeedbackLoop(String),
    DeviceNotFound(String),
    NoVirtualLoopback(String),
    SampleRateMismatch {
        current_rate: u32,
        requested_rate: u32,
        message: String,
    },
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied(m)
            | Self::FeedbackLoop(m)
            | Self::DeviceNotFound(m)
            | Self::NoVirtualLoopback(m)
            | Self::SampleRateMismatch { message: m, .. } => f.write_str(m),
        }
    }
}

impl std::error::Error for EngineError {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    #[default]
    Auto,
    CpalInput,
    MacOsTap,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusiveFormat {
    pub sample_rate: Option<u32>,
    pub bits_per_sample: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineConfig {
    /// Capture source. None = platform default (Windows: default output device via loopback;
    /// macOS 14.2+: native Process Tap; older macOS: virtual loopback device).
    pub capture_device: Option<String>,
    /// Capture backend selection.
    #[serde(default)]
    pub capture_mode: CaptureMode,
    /// Playback target (e.g. the 3.5 mm jack or a USB DAC). None = system default output.
    pub output_device: Option<String>,
    /// Buffer target in milliseconds. Lower = less delay, higher = safer. 30..=500.
    pub latency_ms: u32,
    /// Optional output sample rate override (None = device default).
    #[serde(default)]
    pub sample_rate: Option<u32>,
    /// Windows: attempt WASAPI exclusive mode output ("bit-perfect" output side).
    #[serde(default)]
    pub exclusive_mode: bool,
    /// Optional preferred exclusive output format (native format used if None).
    #[serde(default)]
    pub exclusive_format: ExclusiveFormat,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            capture_device: None,
            capture_mode: CaptureMode::Auto,
            output_device: None,
            latency_ms: 60,
            sample_rate: None,
            exclusive_mode: false,
            exclusive_format: ExclusiveFormat::default(),
        }
    }
}

pub enum CaptureSource {
    Cpal(Stream),
    #[cfg(target_os = "macos")]
    MacOsTap(crate::capture::macos_tap::MacOsTapStream),
}

impl CaptureSource {
    pub fn start(&mut self) -> Result<()> {
        match self {
            CaptureSource::Cpal(s) => s.play().context("failed to start capture stream"),
            #[cfg(target_os = "macos")]
            CaptureSource::MacOsTap(t) => t.start(),
        }
    }
}

pub enum OutputSink {
    Cpal(Stream),
    #[cfg(target_os = "windows")]
    WasapiExclusive(crate::output::wasapi_exclusive::WasapiExclusiveStream),
}

impl OutputSink {
    pub fn start(&mut self) -> Result<()> {
        match self {
            OutputSink::Cpal(s) => s.play().context("failed to start output stream"),
            #[cfg(target_os = "windows")]
            OutputSink::WasapiExclusive(w) => w.start(),
        }
    }
}

/// Running pipeline. Dropping it stops audio. Keep it on the thread that created it
/// (cpal streams are not Send on every platform).
pub struct Engine {
    _capture: CaptureSource,
    _output: OutputSink,
    pub control: Arc<Control>,
    pub stats: Arc<Stats>,
    pub capture_name: String,
    pub output_name: String,
    pub output_driver: String,
    pub exclusive_active: bool,
    pub exclusive_fallback_reason: Option<String>,
    stream_lost: Arc<AtomicBool>,
}

/// Returns supported output sample rates in Hz for the selected output device (or system default).
pub fn supported_output_rates(output: Option<&str>) -> Result<Vec<u32>> {
    let host = cpal::default_host();
    devices::supported_output_rates(&host, output)
}

macro_rules! dispatch {
    ($fmt:expr, $f:ident, $($arg:expr),+) => {
        match $fmt {
            SampleFormat::F32 => $f::<f32>($($arg),+),
            SampleFormat::I16 => $f::<i16>($($arg),+),
            SampleFormat::I32 => $f::<i32>($($arg),+),
            SampleFormat::U16 => $f::<u16>($($arg),+),
            other => bail!("unsupported sample format: {other:?}"),
        }
    };
}

enum PreparedCapture {
    Cpal {
        dev: cpal::Device,
        sc: cpal::SupportedStreamConfig,
        name: String,
    },
    #[cfg(target_os = "macos")]
    MacOsTap {
        prepared: crate::capture::macos_tap::PreparedMacOsTap,
        name: String,
    },
}

impl PreparedCapture {
    fn channels(&self) -> usize {
        match self {
            PreparedCapture::Cpal { sc, .. } => sc.channels() as usize,
            #[cfg(target_os = "macos")]
            PreparedCapture::MacOsTap { prepared, .. } => prepared.channels(),
        }
    }

    fn sample_rate(&self) -> u32 {
        match self {
            PreparedCapture::Cpal { sc, .. } => sc.sample_rate().0,
            #[cfg(target_os = "macos")]
            PreparedCapture::MacOsTap { prepared, .. } => prepared.sample_rate(),
        }
    }

    fn name(&self) -> &str {
        match self {
            PreparedCapture::Cpal { name, .. } => name,
            #[cfg(target_os = "macos")]
            PreparedCapture::MacOsTap { name, .. } => name,
        }
    }

    fn build(
        self,
        prod: HeapProd<f32>,
        stats: Arc<Stats>,
        stream_lost: Arc<AtomicBool>,
    ) -> Result<CaptureSource> {
        match self {
            PreparedCapture::Cpal { dev, sc, .. } => {
                let cap_cfg: StreamConfig = sc.config();
                let stream = dispatch!(
                    sc.sample_format(),
                    build_capture,
                    &dev,
                    &cap_cfg,
                    prod,
                    stats,
                    stream_lost
                )?;
                Ok(CaptureSource::Cpal(stream))
            }
            #[cfg(target_os = "macos")]
            PreparedCapture::MacOsTap { prepared, .. } => {
                let tap = prepared.start_into_ring(prod, stats, stream_lost)?;
                Ok(CaptureSource::MacOsTap(tap))
            }
        }
    }
}

impl Engine {
    pub fn start(cfg: &EngineConfig) -> Result<Engine> {
        Self::start_with(cfg, Arc::new(Control::new()), Arc::new(Stats::new()))
    }

    pub fn start_with(
        cfg: &EngineConfig,
        control: Arc<Control>,
        stats: Arc<Stats>,
    ) -> Result<Engine> {
        let host = cpal::default_host();
        let out_dev = devices::find_output(&host, cfg.output_device.as_deref())
            .map_err(|e| EngineError::DeviceNotFound(e.to_string()))?;
        let out_name = out_dev
            .name()
            .map_err(|e| EngineError::DeviceNotFound(e.to_string()))?;

        let prepared_cap = prepare_capture(&host, cfg, &out_name)?;
        let cap_name = prepared_cap.name().to_string();

        #[cfg(target_os = "windows")]
        if cap_name == out_name {
            return Err(EngineError::FeedbackLoop(format!(
                "capture and output are the same device ('{out_name}'): that is a feedback loop. \
                 Set the Windows default output to a different device (HDMI, virtual cable, another \
                 endpoint) and route to this device from here."
            ))
            .into());
        }

        let in_ch = prepared_cap.channels();
        let in_rate = prepared_cap.sample_rate();

        let latency_ms = cfg.latency_ms.clamp(30, 500);
        let target_frames = (in_rate as usize * latency_ms as usize) / 1000;
        let ring_frames = (target_frames * 4).max(in_rate as usize / 2);
        let (prod, cons) = HeapRb::<f32>::new(ring_frames * in_ch).split();
        let stream_lost = Arc::new(AtomicBool::new(false));

        #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
        let mut exclusive_active = false;
        #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
        let mut exclusive_fallback_reason: Option<String> = None;

        #[cfg(target_os = "windows")]
        let output: OutputSink = if cfg.exclusive_mode {
            let eff_fmt = ExclusiveFormat {
                sample_rate: cfg.sample_rate.or(cfg.exclusive_format.sample_rate),
                bits_per_sample: cfg.exclusive_format.bits_per_sample,
            };
            match crate::output::wasapi_exclusive::try_prepare_exclusive(
                cfg.output_device.as_deref(),
                &out_name,
                eff_fmt,
                stream_lost.clone(),
            ) {
                Ok(prepared_ex) => {
                    let out_ch = prepared_ex.channels();
                    let out_rate = prepared_ex.sample_rate();
                    if in_ch == 0 || in_ch > MAX_CH || out_ch == 0 || out_ch > MAX_CH {
                        bail!("unsupported channel count (capture {in_ch}, output {out_ch}, max {MAX_CH})");
                    }
                    let renderer = Renderer::new(
                        cons,
                        in_ch,
                        out_ch,
                        in_rate,
                        out_rate,
                        latency_ms,
                        control.clone(),
                        stats.clone(),
                    );
                    let ex_stream = prepared_ex.into_stream(renderer)?;
                    exclusive_active = true;
                    OutputSink::WasapiExclusive(ex_stream)
                }
                Err(reason) => {
                    exclusive_fallback_reason = Some(reason.clone());
                    build_shared_output(
                        &out_dev,
                        cons,
                        in_ch,
                        in_rate,
                        latency_ms,
                        cfg.sample_rate,
                        &control,
                        &stats,
                        &stream_lost,
                    ).map_err(|e| {
                        if let Some(EngineError::SampleRateMismatch { current_rate, requested_rate, .. }) = e.downcast_ref::<EngineError>() {
                            anyhow::Error::new(EngineError::SampleRateMismatch {
                                current_rate: *current_rate,
                                requested_rate: *requested_rate,
                                message: format!(
                                    "Windows is running this device at {current_rate} Hz. Set Default Format to {requested_rate} Hz in Sound settings > Advanced, or use exclusive mode. (Exclusive mode unavailable: {reason})"
                                ),
                            })
                        } else {
                            e
                        }
                    })?
                }
            }
        } else {
            build_shared_output(
                &out_dev,
                cons,
                in_ch,
                in_rate,
                latency_ms,
                cfg.sample_rate,
                &control,
                &stats,
                &stream_lost,
            )?
        };

        #[cfg(not(target_os = "windows"))]
        let mut output = build_shared_output(
            &out_dev,
            cons,
            in_ch,
            in_rate,
            latency_ms,
            cfg.sample_rate,
            &control,
            &stats,
            &stream_lost,
        )?;
        #[cfg(target_os = "windows")]
        let mut output = output;

        let mut capture = prepared_cap.build(prod, stats.clone(), stream_lost.clone())?;

        output.start()?;
        capture.start()?;

        let output_driver = if cfg!(target_os = "macos") {
            "CoreAudio".to_string()
        } else if cfg!(target_os = "windows") {
            if exclusive_active {
                "WASAPI Exclusive".to_string()
            } else {
                "WASAPI Shared".to_string()
            }
        } else {
            "Audio".to_string()
        };

        Ok(Engine {
            _capture: capture,
            _output: output,
            control,
            stats,
            capture_name: cap_name,
            output_name: out_name,
            output_driver,
            exclusive_active,
            exclusive_fallback_reason,
            stream_lost,
        })
    }

    pub fn is_stream_lost(&self) -> bool {
        self.stream_lost.load(Acquire)
    }
}

fn prepare_capture(
    host: &cpal::Host,
    cfg: &EngineConfig,
    _out_name: &str,
) -> Result<PreparedCapture> {
    #[cfg(target_os = "macos")]
    {
        let wants_tap = match cfg.capture_mode {
            crate::engine::CaptureMode::MacOsTap => true,
            crate::engine::CaptureMode::Auto => {
                cfg.capture_device.is_none() && crate::capture::macos_tap::is_supported()
            }
            crate::engine::CaptureMode::CpalInput => false,
        };
        if wants_tap {
            let prepared = crate::capture::macos_tap::PreparedMacOsTap::prepare()?;
            return Ok(PreparedCapture::MacOsTap {
                prepared,
                name: "System Audio (macOS Tap)".to_string(),
            });
        }
    }
    #[cfg(not(target_os = "macos"))]
    if cfg.capture_mode == CaptureMode::MacOsTap {
        bail!("macOS Process Tap is only available on macOS 14.2+");
    }

    let cap_dev = devices::find_capture(host, cfg.capture_device.as_deref()).map_err(|e| {
        #[cfg(not(target_os = "windows"))]
        if cfg.capture_device.is_none() {
            return anyhow::Error::new(EngineError::NoVirtualLoopback(e.to_string()));
        }
        anyhow::Error::new(EngineError::DeviceNotFound(e.to_string()))
    })?;
    let name = cap_dev
        .name()
        .map_err(|e| EngineError::DeviceNotFound(e.to_string()))?;
    let sc = devices::capture_config(&cap_dev).context("capture device has no usable config")?;
    Ok(PreparedCapture::Cpal {
        dev: cap_dev,
        sc,
        name,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_shared_output(
    out_dev: &cpal::Device,
    cons: ringbuf::HeapCons<f32>,
    in_ch: usize,
    in_rate: u32,
    latency_ms: u32,
    requested_rate: Option<u32>,
    control: &Arc<Control>,
    stats: &Arc<Stats>,
    stream_lost: &Arc<AtomicBool>,
) -> Result<OutputSink> {
    #[cfg(target_os = "macos")]
    let (out_cfg, sample_format) = {
        let name = out_dev.name().unwrap_or_default();
        devices::macos_output_stream_config(&name, requested_rate)
            .context("output device has no usable config")?
    };
    #[cfg(not(target_os = "macos"))]
    #[cfg_attr(target_os = "windows", allow(unused_mut))]
    let (mut out_cfg, sample_format) = {
        let out_sc = out_dev
            .default_output_config()
            .context("output device has no usable config")?;
        (out_sc.config(), out_sc.sample_format())
    };
    #[cfg(target_os = "windows")]
    if let Some(req) = requested_rate {
        let current = out_cfg.sample_rate.0;
        if req != current {
            return Err(EngineError::SampleRateMismatch {
                current_rate: current,
                requested_rate: req,
                message: format!(
                    "Windows is running this device at {current} Hz. Set Default Format to {req} Hz in Sound settings > Advanced, or use exclusive mode."
                ),
            }
            .into());
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    if let Some(req) = requested_rate {
        out_cfg.sample_rate = cpal::SampleRate(req);
    }

    let out_ch = out_cfg.channels as usize;
    if in_ch == 0 || in_ch > MAX_CH || out_ch == 0 || out_ch > MAX_CH {
        bail!("unsupported channel count (capture {in_ch}, output {out_ch}, max {MAX_CH})");
    }
    let out_rate = out_cfg.sample_rate.0;
    let renderer = Renderer::new(
        cons,
        in_ch,
        out_ch,
        in_rate,
        out_rate,
        latency_ms,
        control.clone(),
        stats.clone(),
    );
    let stream = dispatch!(
        sample_format,
        build_output,
        out_dev,
        &out_cfg,
        renderer,
        stream_lost.clone()
    );
    #[cfg(target_os = "windows")]
    let stream = match stream {
        Ok(s) => s,
        Err(err) => {
            if let Some(req) = requested_rate {
                let current = out_cfg.sample_rate.0;
                return Err(EngineError::SampleRateMismatch {
                    current_rate: current,
                    requested_rate: req,
                    message: format!(
                        "Windows is running this device at {current} Hz. Set Default Format to {req} Hz in Sound settings > Advanced, or use exclusive mode."
                    ),
                }
                .into());
            }
            return Err(err);
        }
    };
    #[cfg(not(target_os = "windows"))]
    let stream = stream?;
    Ok(OutputSink::Cpal(stream))
}

fn build_capture<T>(
    dev: &cpal::Device,
    cfg: &StreamConfig,
    mut prod: HeapProd<f32>,
    stats: Arc<Stats>,
    stream_lost: Arc<AtomicBool>,
) -> Result<Stream>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let ch = cfg.channels as usize;
    let chunk_len = (4096 / ch) * ch; // whole frames only, so channel alignment never breaks
    let mut scratch = vec![0.0f32; chunk_len];
    Ok(dev.build_input_stream(
        cfg,
        move |data: &[T], _| {
            if data.len() >= ch {
                stats.mark_capture_active();
            }
            for chunk in data.chunks(chunk_len) {
                // Never write partial frames: drop the whole chunk tail if the ring is full.
                let vacant_frames = prod.vacant_len() / ch;
                let frames = (chunk.len() / ch).min(vacant_frames);
                let n = frames * ch;
                for (d, s) in scratch[..n].iter_mut().zip(&chunk[..n]) {
                    *d = f32::from_sample(*s);
                }
                prod.push_slice(&scratch[..n]);
                if n < chunk.len() {
                    stats.overruns.fetch_add(1, Relaxed);
                }
            }
        },
        move |_err| {
            stream_lost.store(true, Release);
        },
        None,
    )?)
}

fn build_output<T>(
    dev: &cpal::Device,
    cfg: &StreamConfig,
    mut r: Renderer,
    stream_lost: Arc<AtomicBool>,
) -> Result<Stream>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
{
    let ch = cfg.channels as usize;
    let chunk_len = (4096 / ch) * ch;
    let mut scratch = vec![0.0f32; chunk_len];
    Ok(dev.build_output_stream(
        cfg,
        move |data: &mut [T], _| {
            for chunk in data.chunks_mut(chunk_len) {
                let s = &mut scratch[..chunk.len()];
                r.render(s);
                for (d, v) in chunk.iter_mut().zip(s.iter()) {
                    *d = T::from_sample(*v);
                }
            }
        },
        move |_err| {
            stream_lost.store(true, Release);
        },
        None,
    )?)
}
