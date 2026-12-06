use crate::control::{Control, Stats};
use crate::devices::{self, DeviceInfo};
use crate::engine::{Engine, EngineConfig, EngineError};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(200);
const DEVICE_SCAN_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "message")]
pub enum EngineEvent {
    DeviceLost,
    Reconnecting,
    Running,
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineStateKind {
    Stopped,
    Running,
    Idle,
    Rebuffering,
    DeviceLost,
    Reconnecting,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub running: bool,
    pub state: EngineStateKind,
    pub capture_name: String,
    pub output_name: String,
    pub output_driver: String,
    pub primed: bool,
    pub idle: bool,
    pub capture_active: bool,
    pub fill_frames: u32,
    pub target_frames: u32,
    pub ratio_ppm: i32,
    pub underruns: u64,
    pub overruns: u64,
    pub in_rate: u32,
    pub out_rate: u32,
    pub in_channels: u32,
    pub out_channels: u32,
    pub exclusive_active: bool,
    pub exclusive_fallback_reason: Option<String>,
    pub last_error: Option<String>,
    pub error_kind: Option<String>,
}

#[derive(Clone, Debug)]
pub enum EngineCommand {
    Start(EngineConfig),
    Reconfigure(EngineConfig),
    Stop,
    RefreshDevices,
    Shutdown,
}

pub type EventCallback = Arc<dyn Fn(EngineEvent) + Send + Sync>;
pub type DevicesCallback = Arc<dyn Fn(Vec<DeviceInfo>, Vec<DeviceInfo>) + Send + Sync>;

#[derive(Default)]
struct SharedState {
    desired_running: bool,
    reconnecting: bool,
    device_lost: bool,
    capture_name: String,
    output_name: String,
    output_driver: String,
    exclusive_active: bool,
    exclusive_fallback_reason: Option<String>,
    last_error: Option<String>,
    error_kind: Option<String>,
    captures: Vec<DeviceInfo>,
    outputs: Vec<DeviceInfo>,
}

/// Manages the audio `Engine` on a dedicated thread so `!Send` cpal streams remain pinned
/// while hot-plug recovery, 2s device re-enumeration, and UI commands operate cleanly.
pub struct EngineManager {
    pub control: Arc<Control>,
    pub stats: Arc<Stats>,
    cmd_tx: mpsc::Sender<EngineCommand>,
    shared: Arc<Mutex<SharedState>>,
    thread: Option<JoinHandle<()>>,
}

impl EngineManager {
    pub fn spawn(
        control: Arc<Control>,
        on_event: Option<EventCallback>,
        on_devices: Option<DevicesCallback>,
    ) -> Self {
        let stats = Arc::new(Stats::new());
        let shared = Arc::new(Mutex::new(SharedState::default()));
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let ctl = control.clone();
        let st = stats.clone();
        let sh = shared.clone();

        let thread = std::thread::Builder::new()
            .name("audiobridge-supervisor".into())
            .spawn(move || supervisor_loop(ctl, st, sh, cmd_rx, on_event, on_devices))
            .expect("failed to spawn audiobridge supervisor thread");

        Self {
            control,
            stats,
            cmd_tx,
            shared,
            thread: Some(thread),
        }
    }

    pub fn send(&self, cmd: EngineCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn devices(&self) -> (Vec<DeviceInfo>, Vec<DeviceInfo>) {
        let g = self.shared.lock().unwrap();
        (g.captures.clone(), g.outputs.clone())
    }

    pub fn snapshot(&self) -> StatusSnapshot {
        let g = self.shared.lock().unwrap();
        let idle = self.stats.is_idle();
        let primed = self.stats.primed.load(Relaxed);
        let capture_active = self.stats.capture_active.load(Relaxed);

        let state = if g.last_error.is_some() {
            EngineStateKind::Error
        } else if g.device_lost {
            EngineStateKind::DeviceLost
        } else if g.reconnecting {
            EngineStateKind::Reconnecting
        } else if !g.desired_running {
            EngineStateKind::Stopped
        } else if idle {
            EngineStateKind::Idle
        } else if !primed {
            EngineStateKind::Rebuffering
        } else {
            EngineStateKind::Running
        };

        StatusSnapshot {
            running: g.desired_running && g.last_error.is_none(),
            state,
            capture_name: g.capture_name.clone(),
            output_name: g.output_name.clone(),
            output_driver: g.output_driver.clone(),
            primed,
            idle,
            capture_active,
            fill_frames: self.stats.fill_frames.load(Relaxed),
            target_frames: self.stats.target_frames.load(Relaxed),
            ratio_ppm: self.stats.ratio_ppm.load(Relaxed),
            underruns: self.stats.underruns.load(Relaxed),
            overruns: self.stats.overruns.load(Relaxed),
            in_rate: self.stats.in_rate.load(Relaxed),
            out_rate: self.stats.out_rate.load(Relaxed),
            in_channels: self.stats.in_channels.load(Relaxed),
            out_channels: self.stats.out_channels.load(Relaxed),
            exclusive_active: g.exclusive_active,
            exclusive_fallback_reason: g.exclusive_fallback_reason.clone(),
            last_error: g.last_error.clone(),
            error_kind: g.error_kind.clone(),
        }
    }
}

impl Drop for EngineManager {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(EngineCommand::Shutdown);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn classify_error(err: &anyhow::Error) -> (&'static str, bool) {
    if let Some(e) = err.downcast_ref::<EngineError>() {
        match e {
            EngineError::PermissionDenied(_) => ("permission_denied", false),
            EngineError::FeedbackLoop(_) => ("feedback_loop", false),
            EngineError::NoVirtualLoopback(_) => ("no_virtual_loopback", false),
            EngineError::SampleRateMismatch { .. } => ("sample_rate_mismatch", false),
            EngineError::DeviceNotFound(_) => ("device_not_found", true),
        }
    } else {
        ("other", true)
    }
}

fn supervisor_loop(
    control: Arc<Control>,
    stats: Arc<Stats>,
    shared: Arc<Mutex<SharedState>>,
    cmd_rx: mpsc::Receiver<EngineCommand>,
    on_event: Option<EventCallback>,
    on_devices: Option<DevicesCallback>,
) {
    let emit = |ev: EngineEvent| {
        if let Some(cb) = &on_event {
            cb(ev);
        }
    };

    let mut active_engine: Option<Engine> = None;
    let mut cfg = EngineConfig::default();
    let mut desired_running = false;
    let mut should_retry = false;
    let mut active_default_output: Option<String> = None;
    let mut last_scan = Instant::now() - DEVICE_SCAN_INTERVAL;

    let refresh_devices = |shared: &Arc<Mutex<SharedState>>| {
        let host = cpal::default_host();
        let captures = devices::list_captures(&host);
        let outputs = devices::list_outputs(&host);
        let def_out = devices::default_output_name(&host);
        let changed = {
            let mut g = shared.lock().unwrap();
            let diff = g.captures != captures || g.outputs != outputs;
            g.captures = captures.clone();
            g.outputs = outputs.clone();
            diff
        };
        if changed {
            if let Some(cb) = &on_devices {
                cb(captures, outputs);
            }
        }
        def_out
    };

    let start_engine = |cfg: &EngineConfig,
                        shared: &Arc<Mutex<SharedState>>,
                        active_engine: &mut Option<Engine>,
                        active_default_output: &mut Option<String>,
                        should_retry: &mut bool| {
        *active_engine = None;
        stats.primed.store(false, Relaxed);
        match Engine::start_with(cfg, control.clone(), stats.clone()) {
            Ok(eng) => {
                let host = cpal::default_host();
                *active_default_output = devices::default_output_name(&host);
                *should_retry = false;
                {
                    let mut g = shared.lock().unwrap();
                    g.desired_running = true;
                    g.reconnecting = false;
                    g.device_lost = false;
                    g.capture_name = eng.capture_name.clone();
                    g.output_name = eng.output_name.clone();
                    g.output_driver = eng.output_driver.clone();
                    g.exclusive_active = eng.exclusive_active;
                    g.exclusive_fallback_reason = eng.exclusive_fallback_reason.clone();
                    g.last_error = None;
                    g.error_kind = None;
                }
                *active_engine = Some(eng);
                emit(EngineEvent::Running);
            }
            Err(err) => {
                let msg = err.to_string();
                let (kind, retryable) = classify_error(&err);
                *should_retry = retryable;
                {
                    let mut g = shared.lock().unwrap();
                    g.desired_running = retryable;
                    g.reconnecting = retryable;
                    g.device_lost = false;
                    g.exclusive_active = false;
                    g.last_error = if retryable { None } else { Some(msg.clone()) };
                    g.error_kind = Some(kind.to_string());
                }
                if retryable {
                    emit(EngineEvent::Reconnecting);
                } else {
                    emit(EngineEvent::Error(msg));
                }
            }
        }
    };

    loop {
        if last_scan.elapsed() >= DEVICE_SCAN_INTERVAL {
            let current_default_out = refresh_devices(&shared);
            last_scan = Instant::now();

            if desired_running {
                let default_changed = active_engine.is_some()
                    && ((cfg.output_device.is_none()
                        && current_default_out != active_default_output)
                        || (cfg!(target_os = "windows")
                            && cfg.capture_device.is_none()
                            && current_default_out != active_default_output));

                if default_changed {
                    emit(EngineEvent::Reconnecting);
                    {
                        let mut g = shared.lock().unwrap();
                        g.reconnecting = true;
                    }
                    start_engine(
                        &cfg,
                        &shared,
                        &mut active_engine,
                        &mut active_default_output,
                        &mut should_retry,
                    );
                } else if active_engine.is_none() && should_retry {
                    emit(EngineEvent::Reconnecting);
                    start_engine(
                        &cfg,
                        &shared,
                        &mut active_engine,
                        &mut active_default_output,
                        &mut should_retry,
                    );
                }
            }
        }

        if let Some(eng) = active_engine.as_ref() {
            if eng.is_stream_lost() {
                active_engine = None;
                should_retry = true;
                {
                    let mut g = shared.lock().unwrap();
                    g.device_lost = true;
                    g.reconnecting = true;
                }
                emit(EngineEvent::DeviceLost);
                emit(EngineEvent::Reconnecting);
                std::thread::sleep(Duration::from_millis(250));
                start_engine(
                    &cfg,
                    &shared,
                    &mut active_engine,
                    &mut active_default_output,
                    &mut should_retry,
                );
            }
        }

        match cmd_rx.recv_timeout(POLL_INTERVAL) {
            Ok(EngineCommand::Start(new_cfg)) | Ok(EngineCommand::Reconfigure(new_cfg)) => {
                cfg = new_cfg;
                desired_running = true;
                should_retry = false;
                start_engine(
                    &cfg,
                    &shared,
                    &mut active_engine,
                    &mut active_default_output,
                    &mut should_retry,
                );
            }
            Ok(EngineCommand::Stop) => {
                desired_running = false;
                should_retry = false;
                active_engine = None;
                stats.primed.store(false, Relaxed);
                let mut g = shared.lock().unwrap();
                g.desired_running = false;
                g.reconnecting = false;
                g.device_lost = false;
                g.exclusive_active = false;
                g.last_error = None;
                g.error_kind = None;
            }
            Ok(EngineCommand::RefreshDevices) => {
                let _ = refresh_devices(&shared);
                last_scan = Instant::now();
            }
            Ok(EngineCommand::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                drop(active_engine);
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_classification_distinguishes_fatal_vs_retryable() {
        let perm = anyhow::Error::new(EngineError::PermissionDenied("denied".into()));
        assert_eq!(classify_error(&perm), ("permission_denied", false));

        let fb = anyhow::Error::new(EngineError::FeedbackLoop("loop".into()));
        assert_eq!(classify_error(&fb), ("feedback_loop", false));

        let lb = anyhow::Error::new(EngineError::NoVirtualLoopback("missing".into()));
        assert_eq!(classify_error(&lb), ("no_virtual_loopback", false));

        let dev = anyhow::Error::new(EngineError::DeviceNotFound("unplugged".into()));
        assert_eq!(classify_error(&dev), ("device_not_found", true));

        let rate = anyhow::Error::new(EngineError::SampleRateMismatch {
            current_rate: 48000,
            requested_rate: 96000,
            message: "mismatch".into(),
        });
        assert_eq!(classify_error(&rate), ("sample_rate_mismatch", false));
    }

    #[test]
    fn engine_event_serializes_cleanly() {
        let ev = EngineEvent::Error("feedback".into());
        let json = serde_json::to_string(&ev).unwrap();
        assert!(json.contains("Error"));
        assert!(json.contains("feedback"));

        let lost = serde_json::to_string(&EngineEvent::DeviceLost).unwrap();
        assert!(lost.contains("DeviceLost"));
    }
}
