use audiobridge::config::{AppSettings, EQ_PRESETS};
use audiobridge::control::{Control, BAND_FREQS, NUM_BANDS};
use audiobridge::devices::{self, DeviceInfo};
use audiobridge::engine::{self, CaptureMode, ExclusiveFormat};
use audiobridge::manager::{
    DevicesCallback, EngineCommand, EngineManager, EventCallback, StatusSnapshot,
};
use audiobridge::output::{self, OutputFormatOption};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, CheckMenuItemBuilder, MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent, Wry};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

#[derive(Clone, Serialize)]
pub struct EqPresetDto {
    pub name: &'static str,
    pub preamp_db: f32,
    pub gains_db: [f32; NUM_BANDS],
}

#[derive(Clone, Serialize)]
pub struct DevicesPayload {
    pub captures: Vec<DeviceInfo>,
    pub outputs: Vec<DeviceInfo>,
    pub has_virtual_loopback: bool,
    pub exclusive_formats: Vec<OutputFormatOption>,
}

#[derive(Clone, Serialize)]
pub struct BootstrapPayload {
    pub platform: &'static str,
    pub macos_version: String,
    pub supports_macos_tap: bool,
    pub has_virtual_loopback: bool,
    pub settings: AppSettings,
    pub presets: Vec<EqPresetDto>,
    pub band_freqs: [f32; NUM_BANDS],
    pub captures: Vec<DeviceInfo>,
    pub outputs: Vec<DeviceInfo>,
    pub supported_rates: Vec<u32>,
    pub exclusive_formats: Vec<OutputFormatOption>,
    pub status: StatusSnapshot,
}

#[derive(Deserialize)]
pub struct AudioParamsInput {
    pub volume: f32,
    pub muted: bool,
    pub eq_enabled: bool,
    pub eq_preset: String,
    pub preamp_db: f32,
    pub eq_bands: [f32; NUM_BANDS],
    pub include_lfe: bool,
}

#[derive(Deserialize)]
pub struct RoutingConfigInput {
    pub capture_device: Option<String>,
    pub capture_mode: CaptureMode,
    pub output_device: Option<String>,
    pub latency_ms: u32,
    pub sample_rate: Option<u32>,
    pub exclusive_mode: bool,
    pub exclusive_format: ExclusiveFormat,
    pub advanced_capture: bool,
}

struct AppState {
    manager: EngineManager,
    control: Arc<Control>,
    settings: Mutex<AppSettings>,
    config_path: PathBuf,
    mute_item: CheckMenuItem<Wry>,
}

fn current_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

fn platform_macos_info() -> (String, bool, bool) {
    let host = cpal::default_host();
    #[cfg(target_os = "macos")]
    {
        (
            audiobridge::capture::macos_tap::macos_version_string(),
            audiobridge::capture::macos_tap::is_supported(),
            devices::has_virtual_loopback(&host),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        #[cfg(not(target_os = "windows"))]
        let has_lb = devices::has_virtual_loopback(&host);
        #[cfg(target_os = "windows")]
        let has_lb = true;
        #[cfg(target_os = "windows")]
        let _ = host;
        (String::new(), false, has_lb)
    }
}

fn toggle_window_visibility(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let visible = win.is_visible().unwrap_or(false);
        if visible {
            let _ = win.hide();
        } else {
            let _ = win.show();
            let _ = win.set_focus();
        }
    }
}

#[tauri::command]
fn get_bootstrap(state: State<'_, AppState>) -> BootstrapPayload {
    let host = cpal::default_host();
    let captures = devices::list_captures(&host);
    let outputs = devices::list_outputs(&host);
    let (macos_version, supports_macos_tap, has_virtual_loopback) = platform_macos_info();
    let settings = state.settings.lock().unwrap().clone();
    let supported_rates =
        engine::supported_output_rates(settings.output_device.as_deref()).unwrap_or_default();
    let exclusive_formats = output::list_exclusive_formats(settings.output_device.as_deref());
    let presets = EQ_PRESETS
        .iter()
        .map(|p| EqPresetDto {
            name: p.name,
            preamp_db: p.preamp_db,
            gains_db: p.gains_db,
        })
        .collect();

    BootstrapPayload {
        platform: current_platform(),
        macos_version,
        supports_macos_tap,
        has_virtual_loopback,
        settings,
        presets,
        band_freqs: BAND_FREQS,
        captures,
        outputs,
        supported_rates,
        exclusive_formats,
        status: state.manager.snapshot(),
    }
}

#[tauri::command]
fn get_status(state: State<'_, AppState>) -> StatusSnapshot {
    state.manager.snapshot()
}

#[tauri::command]
fn list_devices(state: State<'_, AppState>) -> DevicesPayload {
    state.manager.send(EngineCommand::RefreshDevices);
    let host = cpal::default_host();
    let captures = devices::list_captures(&host);
    let outputs = devices::list_outputs(&host);
    let (_, _, has_virtual_loopback) = platform_macos_info();
    let out_dev = state.settings.lock().unwrap().output_device.clone();
    let exclusive_formats = output::list_exclusive_formats(out_dev.as_deref());
    DevicesPayload {
        captures,
        outputs,
        has_virtual_loopback,
        exclusive_formats,
    }
}

#[tauri::command]
fn supported_output_rates(output_device: Option<String>) -> Vec<u32> {
    engine::supported_output_rates(output_device.as_deref()).unwrap_or_default()
}

#[tauri::command]
fn list_exclusive_formats(output_device: Option<String>) -> Vec<OutputFormatOption> {
    output::list_exclusive_formats(output_device.as_deref())
}

#[tauri::command]
fn start_routing(state: State<'_, AppState>) {
    let cfg = state.settings.lock().unwrap().to_engine_config();
    state.manager.send(EngineCommand::Start(cfg));
}

#[tauri::command]
fn stop_routing(state: State<'_, AppState>) {
    state.manager.send(EngineCommand::Stop);
}

#[tauri::command]
fn acknowledge_first_run(auto_start: bool, state: State<'_, AppState>) -> Result<(), String> {
    let cfg = {
        let mut s = state.settings.lock().unwrap();
        s.first_run_acknowledged = true;
        s.save_to_path(&state.config_path)
            .map_err(|e| e.to_string())?;
        s.to_engine_config()
    };
    if auto_start {
        state.manager.send(EngineCommand::Start(cfg));
    }
    Ok(())
}

#[tauri::command]
fn set_volume(volume: f32, state: State<'_, AppState>) {
    state.control.set_volume(volume);
}

#[tauri::command]
fn set_muted(muted: bool, state: State<'_, AppState>) {
    state.control.set_muted(muted);
    let _ = state.mute_item.set_checked(muted);
}

#[tauri::command]
fn set_eq_enabled(enabled: bool, state: State<'_, AppState>) {
    state.control.set_eq_enabled(enabled);
}

#[tauri::command]
fn set_preamp_db(preamp_db: f32, state: State<'_, AppState>) {
    state.control.set_preamp_db(preamp_db);
}

#[tauri::command]
fn set_eq_band(band: usize, db: f32, state: State<'_, AppState>) {
    state.control.set_band_db(band, db);
}

#[tauri::command]
fn set_all_eq_bands(bands: [f32; NUM_BANDS], state: State<'_, AppState>) {
    state.control.set_all_bands_db(&bands);
}

#[tauri::command]
fn set_include_lfe(include_lfe: bool, state: State<'_, AppState>) {
    state.control.set_include_lfe(include_lfe);
}

#[tauri::command]
fn update_audio_params(params: AudioParamsInput, state: State<'_, AppState>) -> Result<(), String> {
    let mut s = state.settings.lock().unwrap();
    s.volume = params.volume.clamp(0.0, 2.0);
    s.muted = params.muted;
    s.eq_enabled = params.eq_enabled;
    s.eq_preset = params.eq_preset;
    s.preamp_db = params.preamp_db;
    s.eq_bands = params.eq_bands;
    s.include_lfe = params.include_lfe;
    *s = s.clone().sanitized();
    s.apply_to_control(&state.control);
    let _ = state.mute_item.set_checked(s.muted);
    s.save_to_path(&state.config_path)
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn update_routing_config(
    input: RoutingConfigInput,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let cfg = {
        let mut s = state.settings.lock().unwrap();
        s.capture_device = input.capture_device;
        s.capture_mode = input.capture_mode;
        s.output_device = input.output_device;
        s.latency_ms = input.latency_ms.clamp(30, 500);
        s.sample_rate = input.sample_rate;
        s.exclusive_mode = input.exclusive_mode;
        s.exclusive_format = input.exclusive_format;
        s.advanced_capture = input.advanced_capture;
        *s = s.clone().sanitized();
        s.save_to_path(&state.config_path)
            .map_err(|e| e.to_string())?;
        s.to_engine_config()
    };
    state.manager.send(EngineCommand::Reconfigure(cfg));
    Ok(())
}

#[tauri::command]
fn set_start_on_login(
    enabled: bool,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let autolaunch = app.autolaunch();
    let res = if enabled {
        autolaunch.enable()
    } else {
        autolaunch.disable()
    };
    let actual = match res {
        Ok(()) => enabled,
        Err(err) => return Err(format!("Could not update Start on Login: {err}")),
    };
    let mut s = state.settings.lock().unwrap();
    s.start_on_login = actual;
    s.save_to_path(&state.config_path)
        .map_err(|e| e.to_string())?;
    Ok(actual)
}

#[tauri::command]
fn open_privacy_settings() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        audiobridge::capture::macos_tap::open_privacy_settings().map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

#[tauri::command]
fn open_sound_settings() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", "ms-settings:sound"])
            .status()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let urls = [
            "x-apple.systempreferences:com.apple.Sound-Settings.extension",
            "x-apple.systempreferences:com.apple.preference.sound",
        ];
        for u in urls {
            if let Ok(st) = std::process::Command::new("open").arg(u).status() {
                if st.success() {
                    return Ok(());
                }
            }
        }
        Err("could not open Sound settings".to_string())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Ok(())
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .setup(|app| {
            let handle = app.handle().clone();
            let config_path = app
                .path()
                .app_config_dir()
                .map(|d| d.join("settings.json"))
                .unwrap_or_else(|_| AppSettings::default_config_path());

            let mut settings = AppSettings::load_from_path(&config_path).unwrap_or_default();
            if let Ok(auto_enabled) = app.autolaunch().is_enabled() {
                settings.start_on_login = auto_enabled;
            }

            let control = Arc::new(Control::new());
            settings.apply_to_control(&control);

            let ev_handle = handle.clone();
            let on_event: EventCallback = Arc::new(move |ev| {
                let _ = ev_handle.emit("engine-event", ev);
            });

            let dev_handle = handle.clone();
            let on_devices: DevicesCallback = Arc::new(move |captures, outputs| {
                let (_, _, has_virtual_loopback) = platform_macos_info();
                let payload = DevicesPayload {
                    captures,
                    outputs,
                    has_virtual_loopback,
                    exclusive_formats: Vec::new(),
                };
                let _ = dev_handle.emit("devices-changed", payload);
            });

            let manager = EngineManager::spawn(control.clone(), Some(on_event), Some(on_devices));

            // Tray icon menu: Show/Hide, Mute, Quit.
            let show_item =
                MenuItemBuilder::with_id("show_hide", "Show / Hide AudioBridge").build(app)?;
            let mute_item = CheckMenuItemBuilder::with_id("mute", "Mute")
                .checked(settings.muted)
                .build(app)?;
            let quit_item = MenuItemBuilder::with_id("quit", "Quit AudioBridge").build(app)?;

            let tray_menu = MenuBuilder::new(app)
                .items(&[&show_item, &mute_item, &quit_item])
                .build()?;

            let tray_icon = Image::from_bytes(include_bytes!("../icons/tray.png"))?;
            let tray_builder = TrayIconBuilder::with_id("main-tray")
                .icon_templated(tray_icon)
                .tooltip("AudioBridge — Routes system audio")
                .menu(&tray_menu)
                .show_menu_on_left_click(false);

            tray_builder
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show_hide" => toggle_window_visibility(app),
                    "mute" => {
                        let state = app.state::<AppState>();
                        let new_muted = !state.control.muted();
                        state.control.set_muted(new_muted);
                        let _ = state.mute_item.set_checked(new_muted);
                        {
                            let mut s = state.settings.lock().unwrap();
                            s.muted = new_muted;
                            let _ = s.save_to_path(&state.config_path);
                        }
                        let _ = app.emit("mute-changed", new_muted);
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_window_visibility(tray.app_handle());
                    }
                })
                .build(app)?;

            // Auto-start routing on launch (on macOS 14.2+, wait until first-run explanation
            // is acknowledged before triggering the system audio-recording permission prompt).
            let (_, supports_tap, has_lb) = platform_macos_info();
            let should_auto_start = if cfg!(target_os = "macos") {
                if supports_tap {
                    settings.first_run_acknowledged
                } else {
                    has_lb || settings.capture_device.is_some()
                }
            } else {
                true
            };
            if should_auto_start {
                manager.send(EngineCommand::Start(settings.to_engine_config()));
            }

            app.manage(AppState {
                manager,
                control,
                settings: Mutex::new(settings),
                config_path,
                mute_item,
            });
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.show();
                let _ = win.set_focus();
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_bootstrap,
            get_status,
            list_devices,
            supported_output_rates,
            list_exclusive_formats,
            start_routing,
            stop_routing,
            acknowledge_first_run,
            set_volume,
            set_muted,
            set_eq_enabled,
            set_preamp_db,
            set_eq_band,
            set_all_eq_bands,
            set_include_lfe,
            update_audio_params,
            update_routing_config,
            set_start_on_login,
            open_privacy_settings,
            open_sound_settings,
        ])
        .run(tauri::generate_context!())
        .expect("error while running AudioBridge");
}
