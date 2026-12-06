//! Windows WASAPI exclusive-mode event-driven audio output.
//!
//! Uses `IAudioClient::Initialize` with `AUDCLNT_SHAREMODE_EXCLUSIVE` and
//! `AUDCLNT_STREAMFLAGS_EVENTCALLBACK`. Runs a high-priority MMCSS ("Pro Audio")
//! render thread driving `Renderer` directly. If the device is in use by another
//! application or rejects exclusive mode / format, returns a descriptive error so
//! `Engine::start_with` falls back gracefully to shared mode.

use crate::devices;
use crate::engine::ExclusiveFormat;
use crate::output::OutputFormatOption;
use crate::render::Renderer;
use anyhow::Result;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::{Acquire, Release};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use windows::core::{GUID, PCWSTR, PROPVARIANT};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, PKEY_AudioEngine_DeviceFormat, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_DEVICE_IN_USE,
    AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, AUDCLNT_E_UNSUPPORTED_FORMAT,
    AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE_ACTIVE,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleKind {
    Float32,
    Pcm16,
    Pcm24In32,
    Pcm24Packed,
    Pcm32,
}

#[derive(Clone)]
struct NegotiatedFormat {
    sample_rate: u32,
    channels: u16,
    kind: SampleKind,
    ext: WAVEFORMATEXTENSIBLE,
}

impl NegotiatedFormat {
    fn as_waveformatex_ptr(&self) -> *const WAVEFORMATEX {
        (&self.ext as *const WAVEFORMATEXTENSIBLE).cast()
    }
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(anyhow::anyhow!("COM initialization failed: {hr:?}"))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct OwnedCoMem(*mut c_void);
impl Drop for OwnedCoMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0)) };
        }
    }
}

fn device_prop_string(device: &IMMDevice, key: &PROPERTYKEY) -> Result<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }?;
    let pv: PROPVARIANT = unsafe { store.GetValue(key) }?;
    Ok(pv.to_string())
}

fn find_imm_device(wanted_name: Option<&str>) -> Result<IMMDevice> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?;
    let Some(wanted) = wanted_name else {
        return Ok(unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }?);
    };
    let collection = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }?;
    let count = unsafe { collection.GetCount() }?;
    let mut devs = Vec::with_capacity(count as usize);
    let mut names = Vec::with_capacity(count as usize);
    for i in 0..count {
        if let Ok(dev) = unsafe { collection.Item(i) } {
            if let Ok(name) = device_prop_string(&dev, &PKEY_Device_FriendlyName) {
                names.push(name);
                devs.push(dev);
            }
        }
    }
    let idx = devices::pick_index(&names, wanted)?;
    Ok(devs.swap_remove(idx))
}

fn read_device_native_format(device: &IMMDevice, client: &IAudioClient) -> Option<(u32, u16, u16)> {
    if let Ok(store) = unsafe { device.OpenPropertyStore(STGM_READ) } {
        if let Ok(pv) = unsafe { store.GetValue(&PKEY_AudioEngine_DeviceFormat) } {
            let blob = unsafe { pv.as_raw().Anonymous.Anonymous.Anonymous.blob };
            let parsed =
                if !blob.pBlobData.is_null() && blob.cbSize as usize >= size_of::<WAVEFORMATEX>() {
                    let wfx = unsafe { &*(blob.pBlobData as *const WAVEFORMATEX) };
                    let bits = if wfx.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE
                        && blob.cbSize as usize >= size_of::<WAVEFORMATEXTENSIBLE>()
                    {
                        let ext = unsafe { &*(blob.pBlobData as *const WAVEFORMATEXTENSIBLE) };
                        unsafe { ext.Samples.wValidBitsPerSample }
                    } else {
                        wfx.wBitsPerSample
                    };
                    Some((wfx.nSamplesPerSec, bits, wfx.nChannels))
                } else {
                    None
                };
            if parsed.is_some() {
                return parsed;
            }
        }
    }

    let mix_ptr = unsafe { client.GetMixFormat() }.ok()?;
    let _guard = OwnedCoMem(mix_ptr.cast());
    let wfx = unsafe { &*mix_ptr };
    Some((wfx.nSamplesPerSec, wfx.wBitsPerSample, wfx.nChannels))
}

fn build_extensible(
    sample_rate: u32,
    channels: u16,
    container_bits: u16,
    valid_bits: u16,
    is_float: bool,
) -> WAVEFORMATEXTENSIBLE {
    let block_align = channels * (container_bits / 8);
    let avg_bytes = sample_rate * block_align as u32;
    let channel_mask = match channels {
        1 => 0x4,
        2 => 0x3,
        4 => 0x33,
        6 => 0x3F,
        8 => 0x63F,
        _ => 0,
    };
    let subformat: GUID = if is_float {
        KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
    } else {
        KSDATAFORMAT_SUBTYPE_PCM
    };
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: avg_bytes,
            nBlockAlign: block_align,
            wBitsPerSample: container_bits,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: valid_bits,
        },
        dwChannelMask: channel_mask,
        SubFormat: subformat,
    }
}

fn build_legacy_pcm(
    sample_rate: u32,
    channels: u16,
    bits: u16,
    is_float: bool,
) -> WAVEFORMATEXTENSIBLE {
    let block_align = channels * (bits / 8);
    let avg_bytes = sample_rate * block_align as u32;
    let tag = if is_float {
        WAVE_FORMAT_IEEE_FLOAT as u16
    } else {
        WAVE_FORMAT_PCM as u16
    };
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: tag,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: avg_bytes,
            nBlockAlign: block_align,
            wBitsPerSample: bits,
            cbSize: 0,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: bits,
        },
        dwChannelMask: 0,
        SubFormat: if is_float {
            KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        } else {
            KSDATAFORMAT_SUBTYPE_PCM
        },
    }
}

fn candidate_formats(
    sample_rate: u32,
    channels: u16,
    preferred_bits: Option<u16>,
) -> Vec<NegotiatedFormat> {
    let mut out = Vec::new();
    let specs: &[(u16, u16, bool, SampleKind)] = match preferred_bits {
        Some(16) => &[(16, 16, false, SampleKind::Pcm16)],
        Some(24) => &[
            (32, 24, false, SampleKind::Pcm24In32),
            (24, 24, false, SampleKind::Pcm24Packed),
        ],
        Some(32) => &[
            (32, 32, true, SampleKind::Float32),
            (32, 32, false, SampleKind::Pcm32),
            (32, 24, false, SampleKind::Pcm24In32),
        ],
        _ => &[
            (32, 32, true, SampleKind::Float32),
            (32, 24, false, SampleKind::Pcm24In32),
            (32, 32, false, SampleKind::Pcm32),
            (24, 24, false, SampleKind::Pcm24Packed),
            (16, 16, false, SampleKind::Pcm16),
        ],
    };
    for &(container, valid, is_float, kind) in specs {
        out.push(NegotiatedFormat {
            sample_rate,
            channels,
            kind,
            ext: build_extensible(sample_rate, channels, container, valid, is_float),
        });
        if container == 16 || (container == 32 && is_float) {
            out.push(NegotiatedFormat {
                sample_rate,
                channels,
                kind,
                ext: build_legacy_pcm(sample_rate, channels, container, is_float),
            });
        }
    }
    out
}

fn probe_supported(client: &IAudioClient, fmt: &NegotiatedFormat) -> bool {
    let hr = unsafe {
        client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, fmt.as_waveformatex_ptr(), None)
    };
    hr.is_ok()
}

pub fn list_supported_formats(output_device: Option<&str>) -> Vec<OutputFormatOption> {
    let Ok(_com) = ComGuard::init() else {
        return Vec::new();
    };
    let Ok(device) = find_imm_device(output_device) else {
        return Vec::new();
    };
    let Ok(client) = (unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }) else {
        return Vec::new();
    };
    let Some((native_sr, native_bits, ch)) = read_device_native_format(&device, &client) else {
        return Vec::new();
    };

    let rates = [native_sr, 44100, 48000, 88200, 96000, 176400, 192000];
    let bits_list = [32u16, 24, 16];
    let mut seen = Vec::new();
    let mut options = Vec::new();
    for &sr in &rates {
        for &bits in &bits_list {
            if seen.contains(&(sr, bits)) {
                continue;
            }
            let cands = candidate_formats(sr, ch, Some(bits));
            if cands.iter().any(|c| probe_supported(&client, c)) {
                seen.push((sr, bits));
                let is_native = sr == native_sr && bits == native_bits;
                let suffix = if is_native { " (Native)" } else { "" };
                options.push(OutputFormatOption {
                    sample_rate: sr,
                    bits_per_sample: bits,
                    channels: ch,
                    label: format!("{sr} Hz / {bits}-bit{suffix}"),
                    is_native,
                });
            }
        }
    }
    options
}

fn map_wasapi_err(hr: windows::core::Error, fallback_msg: &str) -> String {
    let code = hr.code();
    if code == AUDCLNT_E_DEVICE_IN_USE {
        "device in use by another app".to_string()
    } else if code == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
        "exclusive mode disabled for this device in Windows Sound settings".to_string()
    } else if code == AUDCLNT_E_UNSUPPORTED_FORMAT {
        "format unsupported in exclusive mode".to_string()
    } else {
        format!("{fallback_msg} ({code:?})")
    }
}

pub struct PreparedWasapiExclusive {
    sample_rate: u32,
    channels: usize,
    device_name: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    renderer_tx: mpsc::SyncSender<Renderer>,
}

impl PreparedWasapiExclusive {
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn into_stream(mut self, renderer: Renderer) -> Result<WasapiExclusiveStream> {
        self.renderer_tx.send(renderer).map_err(|_| {
            anyhow::anyhow!("WASAPI exclusive output thread stopped before receiving renderer")
        })?;
        Ok(WasapiExclusiveStream {
            stop: self.stop.clone(),
            handle: self.handle.take(),
            _device_name: std::mem::take(&mut self.device_name),
        })
    }
}

impl Drop for PreparedWasapiExclusive {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            self.stop.store(true, Release);
            let _ = h.join();
        }
    }
}

pub fn try_prepare_exclusive(
    output_device: Option<&str>,
    device_name: &str,
    preferred: ExclusiveFormat,
    stream_lost: Arc<AtomicBool>,
) -> std::result::Result<PreparedWasapiExclusive, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let wanted = output_device.map(str::to_string);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<std::result::Result<(u32, usize), String>>(1);
    let (renderer_tx, renderer_rx) = mpsc::sync_channel::<Renderer>(1);

    let handle = std::thread::Builder::new()
        .name("audiobridge-wasapi-ex".into())
        .spawn(move || {
            run_exclusive_thread(
                wanted.as_deref(),
                preferred,
                renderer_rx,
                stop_flag,
                stream_lost,
                ready_tx,
            );
        })
        .map_err(|e| format!("failed to spawn WASAPI exclusive thread: {e}"))?;

    match ready_rx.recv() {
        Ok(Ok((sample_rate, channels))) => Ok(PreparedWasapiExclusive {
            sample_rate,
            channels,
            device_name: device_name.to_string(),
            stop,
            handle: Some(handle),
            renderer_tx,
        }),
        Ok(Err(msg)) => {
            let _ = handle.join();
            Err(msg)
        }
        Err(_) => {
            let _ = handle.join();
            Err("WASAPI exclusive output thread terminated during initialization".to_string())
        }
    }
}

pub struct WasapiExclusiveStream {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    _device_name: String,
}

impl WasapiExclusiveStream {
    pub fn start(&mut self) -> Result<()> {
        Ok(())
    }
}

impl Drop for WasapiExclusiveStream {
    fn drop(&mut self) {
        self.stop.store(true, Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn initialize_exclusive_client(
    device: &IMMDevice,
    fmt: &NegotiatedFormat,
) -> std::result::Result<(IAudioClient, u32), String> {
    let mut client = unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
        .map_err(|e| map_wasapi_err(e, "failed to activate IAudioClient"))?;

    let mut default_period: i64 = 0;
    let mut min_period: i64 = 0;
    unsafe { client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period)) }
        .map_err(|e| map_wasapi_err(e, "GetDevicePeriod failed"))?;
    let mut period = default_period.max(min_period).max(100_000); // >= 10 ms default exclusive period

    let res = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            period,
            period,
            fmt.as_waveformatex_ptr(),
            None,
        )
    };

    if let Err(err) = res {
        if err.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
            let aligned_frames = unsafe { client.GetBufferSize() }
                .map_err(|e| map_wasapi_err(e, "GetBufferSize failed"))?;
            period = ((10_000_000.0 * aligned_frames as f64) / fmt.sample_rate as f64 + 0.5) as i64;
            drop(client);
            client = unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
                .map_err(|e| map_wasapi_err(e, "re-activate IAudioClient failed"))?;
            unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    period,
                    period,
                    fmt.as_waveformatex_ptr(),
                    None,
                )
            }
            .map_err(|e| map_wasapi_err(e, "exclusive Initialize retry failed"))?;
        } else {
            return Err(map_wasapi_err(err, "exclusive Initialize failed"));
        }
    }

    let buffer_frames =
        unsafe { client.GetBufferSize() }.map_err(|e| map_wasapi_err(e, "GetBufferSize failed"))?;
    Ok((client, buffer_frames))
}

struct EventHandle(HANDLE);
impl Drop for EventHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct MmcssGuard(HANDLE);
impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
        }
    }
}

fn run_exclusive_thread(
    output_device: Option<&str>,
    preferred: ExclusiveFormat,
    renderer_rx: mpsc::Receiver<Renderer>,
    stop: Arc<AtomicBool>,
    stream_lost: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<std::result::Result<(u32, usize), String>>,
) {
    let init_res = (|| -> std::result::Result<_, String> {
        let com = ComGuard::init().map_err(|e| e.to_string())?;
        let device = find_imm_device(output_device).map_err(|e| e.to_string())?;
        let probe_client = unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
            .map_err(|e| map_wasapi_err(e, "activate failed"))?;
        let (native_sr, native_bits, ch) = read_device_native_format(&device, &probe_client)
            .ok_or_else(|| "missing device native format".to_string())?;
        let sr = preferred.sample_rate.unwrap_or(native_sr);
        let bits = preferred.bits_per_sample.or(Some(native_bits));
        let mut cands = candidate_formats(sr, ch, bits);
        if bits.is_some() {
            cands.extend(candidate_formats(sr, ch, None));
        }
        let fmt = cands
            .into_iter()
            .find(|c| probe_supported(&probe_client, c))
            .ok_or_else(|| "device in use by another app / format unsupported".to_string())?;
        drop(probe_client);

        let (client, buffer_frames) = initialize_exclusive_client(&device, &fmt)?;
        let event = unsafe { CreateEventW(None, false, false, None) }
            .map_err(|e| format!("CreateEventW failed: {e}"))?;
        let event_guard = EventHandle(event);
        unsafe { client.SetEventHandle(event) }
            .map_err(|e| map_wasapi_err(e, "SetEventHandle failed"))?;
        let render_client = unsafe { client.GetService::<IAudioRenderClient>() }
            .map_err(|e| map_wasapi_err(e, "GetService IAudioRenderClient failed"))?;

        // Prime initial silent buffer before starting.
        let init_ptr = unsafe { render_client.GetBuffer(buffer_frames) }
            .map_err(|e| map_wasapi_err(e, "initial GetBuffer failed"))?;
        unsafe {
            ptr::write_bytes(
                init_ptr,
                0,
                buffer_frames as usize * fmt.ext.Format.nBlockAlign as usize,
            );
            render_client.ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
        }
        .map_err(|e| map_wasapi_err(e, "initial ReleaseBuffer failed"))?;

        Ok((com, client, render_client, event_guard, fmt, buffer_frames))
    })();

    let (_com, client, render_client, event_guard, fmt, buffer_frames) = match init_res {
        Ok(parts) => {
            let _ = ready_tx.send(Ok((parts.4.sample_rate, parts.4.channels as usize)));
            parts
        }
        Err(msg) => {
            let _ = ready_tx.send(Err(msg));
            return;
        }
    };

    let Ok(mut renderer) = renderer_rx.recv() else {
        return;
    };
    if stop.load(Acquire) {
        return;
    }

    let mut task_idx: u32 = 0;
    let pro_audio: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
    let _mmcss =
        unsafe { AvSetMmThreadCharacteristicsW(PCWSTR(pro_audio.as_ptr()), &mut task_idx) }
            .map(MmcssGuard)
            .ok();

    if unsafe { client.Start() }.is_err() {
        stream_lost.store(true, Release);
        return;
    }

    let ch = fmt.channels as usize;
    let mut scratch = vec![0.0f32; buffer_frames as usize * ch];

    while !stop.load(Acquire) {
        let wait = unsafe { WaitForSingleObject(event_guard.0, 100) };
        if stop.load(Acquire) {
            break;
        }
        if wait != WAIT_OBJECT_0 {
            continue;
        }
        let buf_ptr = match unsafe { render_client.GetBuffer(buffer_frames) } {
            Ok(p) => p,
            Err(_) => {
                stream_lost.store(true, Release);
                break;
            }
        };

        let samples_len = buffer_frames as usize * ch;
        let slice = &mut scratch[..samples_len];
        renderer.render(slice);
        write_converted(slice, buf_ptr, fmt.kind);

        if let Err(_e) = unsafe { render_client.ReleaseBuffer(buffer_frames, 0) } {
            stream_lost.store(true, Release);
            break;
        }
    }

    let _ = unsafe { client.Stop() };
    let _ = unsafe { SetEvent(event_guard.0) };
}

#[inline]
fn write_converted(src: &[f32], dst: *mut u8, kind: SampleKind) {
    match kind {
        SampleKind::Float32 => {
            let out = unsafe { std::slice::from_raw_parts_mut(dst.cast::<f32>(), src.len()) };
            out.copy_from_slice(src);
        }
        SampleKind::Pcm16 => {
            let out = unsafe { std::slice::from_raw_parts_mut(dst.cast::<i16>(), src.len()) };
            for (d, &s) in out.iter_mut().zip(src) {
                *d = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            }
        }
        SampleKind::Pcm24In32 => {
            let out = unsafe { std::slice::from_raw_parts_mut(dst.cast::<i32>(), src.len()) };
            for (d, &s) in out.iter_mut().zip(src) {
                let v = (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                *d = v << 8;
            }
        }
        SampleKind::Pcm24Packed => {
            let out = unsafe { std::slice::from_raw_parts_mut(dst, src.len() * 3) };
            for (i, &s) in src.iter().enumerate() {
                let v = (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                let bytes = v.to_le_bytes();
                out[i * 3] = bytes[0];
                out[i * 3 + 1] = bytes[1];
                out[i * 3 + 2] = bytes[2];
            }
        }
        SampleKind::Pcm32 => {
            let out = unsafe { std::slice::from_raw_parts_mut(dst.cast::<i32>(), src.len()) };
            for (d, &s) in out.iter_mut().zip(src) {
                *d = (s.clamp(-1.0, 1.0) as f64 * 2_147_483_647.0).round() as i32;
            }
        }
    }
}
