use anyhow::Result;
use audiobridge::{devices, engine, CaptureMode, Engine, EngineConfig, ExclusiveFormat};
use clap::{Parser, Subcommand};
use cpal::traits::HostTrait;
use std::sync::atomic::{
    AtomicBool,
    Ordering::{Relaxed, SeqCst},
};
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "audiobridge",
    about = "Routes system audio to your chosen output device (3.5 mm jack, USB DAC, ...)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List capture sources and output devices with supported output sample rates
    List,
    /// Start routing
    Run {
        /// Capture source (substring match). Default: Windows = default output via loopback; macOS 14.2+ = Process Tap
        #[arg(long)]
        capture: Option<String>,
        /// Output device (substring match). Default: system default
        #[arg(long)]
        output: Option<String>,
        #[arg(long, default_value_t = 60)]
        latency_ms: u32,
        /// Optional output sample rate in Hz (e.g. 96000). Default: device default
        #[arg(long)]
        sample_rate: Option<u32>,
        #[arg(long, default_value_t = 1.0)]
        volume: f32,
        /// Force cpal virtual loopback input instead of macOS native Process Tap
        #[arg(long, default_value_t = false)]
        no_tap: bool,
        /// Windows: attempt WASAPI exclusive mode output
        #[arg(long, default_value_t = false)]
        exclusive: bool,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::List => {
            let host = cpal::default_host();
            #[cfg(target_os = "macos")]
            println!(
                "macOS Process Tap supported: {} (macOS {})",
                audiobridge::capture::macos_tap::is_supported(),
                audiobridge::capture::macos_tap::macos_version_string()
            );
            println!("Capture sources:");
            for d in devices::list_captures(&host) {
                println!(
                    "  {}{} [{} ch, {} Hz]",
                    d.name,
                    if d.is_default { " (default)" } else { "" },
                    d.channels,
                    d.sample_rate
                );
            }
            println!("Outputs:");
            for d in devices::list_outputs(&host) {
                let rates = engine::supported_output_rates(Some(&d.name))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| format!("{r}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                println!(
                    "  {}{} [{} ch, {} Hz; supported rates: {} Hz]",
                    d.name,
                    if d.is_default { " (default)" } else { "" },
                    d.channels,
                    d.sample_rate,
                    if rates.is_empty() {
                        format!("{}", d.sample_rate)
                    } else {
                        rates
                    }
                );
            }
            let _ = host.default_output_device();
        }
        Cmd::Run {
            capture,
            output,
            latency_ms,
            sample_rate,
            volume,
            no_tap,
            exclusive,
        } => {
            let capture_mode = if no_tap {
                CaptureMode::CpalInput
            } else {
                CaptureMode::Auto
            };
            let engine = Engine::start(&EngineConfig {
                capture_device: capture,
                capture_mode,
                output_device: output,
                latency_ms,
                sample_rate,
                exclusive_mode: exclusive,
                exclusive_format: ExclusiveFormat::default(),
            })?;
            engine.control.set_volume(volume);
            println!(
                "{}  ->  {} ({})   (Ctrl+C to stop)",
                engine.capture_name, engine.output_name, engine.output_driver
            );
            if let Some(reason) = &engine.exclusive_fallback_reason {
                println!("Exclusive mode unavailable ({reason}); running in shared mode.");
            }
            let running = Arc::new(AtomicBool::new(true));
            let r = running.clone();
            ctrlc::set_handler(move || r.store(false, SeqCst))?;
            while running.load(SeqCst) {
                std::thread::sleep(Duration::from_secs(1));
                let s = &engine.stats;
                let idle = s.is_idle();
                println!(
                    "primed={} idle={} fill={}/{} fr  drift={:+} ppm  underruns={} overruns={}  {}Hz->{}Hz",
                    s.primed.load(Relaxed),
                    idle,
                    s.fill_frames.load(Relaxed),
                    s.target_frames.load(Relaxed),
                    s.ratio_ppm.load(Relaxed),
                    s.underruns.load(Relaxed),
                    s.overruns.load(Relaxed),
                    s.in_rate.load(Relaxed),
                    s.out_rate.load(Relaxed),
                );
            }
        }
    }
    Ok(())
}
