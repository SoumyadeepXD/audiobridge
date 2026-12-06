use anyhow::{bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, Host, SupportedStreamConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub name: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub is_default: bool,
}

/// Names that identify virtual loopback devices on platforms with no native loopback.
#[cfg(not(target_os = "windows"))]
pub const LOOPBACK_HINTS: [&str; 6] = [
    "blackhole",
    "soundflower",
    "loopback",
    "monitor",
    "vb-cable",
    "cable output",
];

/// Devices that can be used as a capture source.
/// Windows: every *output* device (WASAPI loopback records what it plays).
/// Others: input devices (virtual loopback such as BlackHole shows up here).
#[cfg(not(target_os = "macos"))]
fn capture_devices(host: &Host) -> Result<Vec<Device>> {
    #[cfg(target_os = "windows")]
    {
        Ok(host.output_devices()?.collect())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(host.input_devices()?.collect())
    }
}

pub fn capture_config(d: &Device) -> Result<SupportedStreamConfig> {
    #[cfg(target_os = "windows")]
    {
        Ok(d.default_output_config()?)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(d.default_input_config()?)
    }
}

#[cfg(not(target_os = "macos"))]
fn info(
    d: &Device,
    cfg: Option<SupportedStreamConfig>,
    default_name: &Option<String>,
) -> Option<DeviceInfo> {
    let name = d.name().ok()?;
    let cfg = cfg?;
    Some(DeviceInfo {
        is_default: default_name.as_deref() == Some(name.as_str()),
        name,
        channels: cfg.channels(),
        sample_rate: cfg.sample_rate().0,
    })
}

pub fn default_output_name(host: &Host) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let _ = host;
        macos_hal::default_output_name()
    }
    #[cfg(not(target_os = "macos"))]
    {
        host.default_output_device().and_then(|d| d.name().ok())
    }
}

pub fn list_outputs(host: &Host) -> Vec<DeviceInfo> {
    #[cfg(target_os = "macos")]
    {
        let _ = host;
        macos_hal::list_devices(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let def = default_output_name(host);
        host.output_devices()
            .map(|it| {
                it.filter_map(|d| info(&d, d.default_output_config().ok(), &def))
                    .collect()
            })
            .unwrap_or_default()
    }
}

pub fn list_captures(host: &Host) -> Vec<DeviceInfo> {
    #[cfg(target_os = "macos")]
    {
        let _ = host;
        macos_hal::list_devices(true)
    }
    #[cfg(not(target_os = "macos"))]
    {
        #[cfg(target_os = "windows")]
        let def = default_output_name(host);
        #[cfg(not(target_os = "windows"))]
        let def: Option<String> = None;
        capture_devices(host)
            .map(|v| {
                v.into_iter()
                    .filter_map(|d| info(&d, capture_config(&d).ok(), &def))
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(not(target_os = "windows"))]
pub fn has_virtual_loopback(host: &Host) -> bool {
    list_captures(host).iter().any(|d| {
        let low = d.name.to_lowercase();
        LOOPBACK_HINTS.iter().any(|h| low.contains(h))
    })
}

pub const STANDARD_SAMPLE_RATES: [u32; 8] =
    [44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000];

/// Filter `STANDARD_SAMPLE_RATES` against device-reported `(min, max)` ranges and merge
/// any discrete/extra rates, returning sorted deduplicated rates in Hz.
pub fn filter_sample_rates(ranges: &[(u32, u32)], extra: &[u32]) -> Vec<u32> {
    let mut set = std::collections::BTreeSet::new();
    for &(min, max) in ranges {
        let (lo, hi) = if min <= max { (min, max) } else { (max, min) };
        if lo == hi && lo > 0 {
            set.insert(lo);
        }
        for &r in &STANDARD_SAMPLE_RATES {
            if r >= lo && r <= hi {
                set.insert(r);
            }
        }
    }
    for &r in extra {
        if r > 0 {
            set.insert(r);
        }
    }
    set.into_iter().collect()
}

pub fn supported_output_rates(host: &Host, output: Option<&str>) -> Result<Vec<u32>> {
    #[cfg(target_os = "macos")]
    {
        let _ = host;
        macos_hal::supported_output_rates(output)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let dev = find_output(host, output)?;
        let mut ranges = Vec::new();
        if let Ok(cfgs) = dev.supported_output_configs() {
            for r in cfgs {
                ranges.push((r.min_sample_rate().0, r.max_sample_rate().0));
            }
        }
        let mut extra = Vec::new();
        if let Ok(def) = dev.default_output_config() {
            extra.push(def.sample_rate().0);
        }
        #[cfg(target_os = "windows")]
        {
            for opt in crate::output::wasapi_exclusive::list_supported_formats(output) {
                extra.push(opt.sample_rate);
            }
        }
        Ok(filter_sample_rates(&ranges, &extra))
    }
}

#[cfg(target_os = "macos")]
pub fn macos_output_stream_config(
    name: &str,
    requested_rate: Option<u32>,
) -> Result<(cpal::StreamConfig, cpal::SampleFormat)> {
    macos_hal::output_stream_config(name, requested_rate)
}

#[cfg(target_os = "macos")]
mod macos_hal {
    use super::{filter_sample_rates, DeviceInfo};
    use anyhow::{bail, Context, Result};
    use core_foundation_sys::base::{CFRelease, CFTypeRef};
    use core_foundation_sys::string::{
        kCFStringEncodingUTF8, CFStringGetCString, CFStringGetLength,
        CFStringGetMaximumSizeForEncoding, CFStringRef,
    };
    use coreaudio_sys::{
        kAudioDevicePropertyAvailableNominalSampleRates, kAudioDevicePropertyDeviceNameCFString,
        kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyStreamConfiguration,
        kAudioHardwareNoError, kAudioHardwarePropertyDefaultOutputDevice,
        kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain,
        kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeInput,
        kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject, kAudioObjectUnknown,
        AudioBufferList, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
        AudioObjectPropertyAddress, AudioObjectSetPropertyData, AudioValueRange, OSStatus, UInt32,
    };
    use cpal::{BufferSize, SampleFormat, SampleRate, StreamConfig};
    use std::ffi::CStr;
    use std::mem::size_of;
    use std::ptr;

    fn device_ids() -> Vec<AudioObjectID> {
        let addr = AudioObjectPropertyAddress {
            mSelector: kAudioHardwarePropertyDevices,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut size: UInt32 = 0;
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                kAudioObjectSystemObject,
                &addr,
                0,
                ptr::null(),
                &mut size,
            )
        };
        if status != kAudioHardwareNoError as OSStatus || size == 0 {
            return Vec::new();
        }
        let count = size as usize / size_of::<AudioObjectID>();
        let mut ids = vec![kAudioObjectUnknown; count];
        let status = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject,
                &addr,
                0,
                ptr::null(),
                &mut size,
                ids.as_mut_ptr().cast(),
            )
        };
        if status != kAudioHardwareNoError as OSStatus {
            return Vec::new();
        }
        ids
    }

    fn default_output_id() -> Option<AudioObjectID> {
        let addr = AudioObjectPropertyAddress {
            mSelector: kAudioHardwarePropertyDefaultOutputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut id: AudioObjectID = kAudioObjectUnknown;
        let mut size = size_of::<AudioObjectID>() as UInt32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut id as *mut AudioObjectID).cast(),
            )
        };
        if status == kAudioHardwareNoError as OSStatus && id != kAudioObjectUnknown {
            Some(id)
        } else {
            None
        }
    }

    fn device_name(id: AudioObjectID) -> Option<String> {
        let addr = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyDeviceNameCFString,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut cf_name: CFStringRef = ptr::null();
        let mut size = size_of::<CFStringRef>() as UInt32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut cf_name as *mut CFStringRef).cast(),
            )
        };
        if status != kAudioHardwareNoError as OSStatus || cf_name.is_null() {
            return None;
        }
        let len = unsafe { CFStringGetLength(cf_name) };
        let max = unsafe { CFStringGetMaximumSizeForEncoding(len, kCFStringEncodingUTF8) } + 1;
        let mut buf = vec![0u8; max.max(1) as usize];
        let ok = unsafe {
            CFStringGetCString(
                cf_name,
                buf.as_mut_ptr().cast(),
                buf.len() as isize,
                kCFStringEncodingUTF8,
            )
        };
        unsafe { CFRelease(cf_name as CFTypeRef) };
        if ok == 0 {
            return None;
        }
        CStr::from_bytes_until_nul(&buf)
            .ok()
            .and_then(|c| c.to_str().ok())
            .map(str::to_string)
    }

    fn scope_channels(id: AudioObjectID, input: bool) -> u16 {
        let addr = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyStreamConfiguration,
            mScope: if input {
                kAudioObjectPropertyScopeInput
            } else {
                kAudioObjectPropertyScopeOutput
            },
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut size: UInt32 = 0;
        let status =
            unsafe { AudioObjectGetPropertyDataSize(id, &addr, 0, ptr::null(), &mut size) };
        if status != kAudioHardwareNoError as OSStatus
            || size < size_of::<AudioBufferList>() as UInt32
        {
            return 0;
        }
        let mut raw = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
        let status = unsafe {
            AudioObjectGetPropertyData(
                id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                raw.as_mut_ptr().cast(),
            )
        };
        if status != kAudioHardwareNoError as OSStatus {
            return 0;
        }
        let abl = unsafe { &*(raw.as_ptr() as *const AudioBufferList) };
        let nbuf = abl.mNumberBuffers as usize;
        if nbuf == 0 {
            return 0;
        }
        let bufs = unsafe { std::slice::from_raw_parts(abl.mBuffers.as_ptr(), nbuf) };
        bufs.iter().map(|b| b.mNumberChannels as u16).sum()
    }

    fn nominal_sample_rate(id: AudioObjectID) -> Option<u32> {
        let addr = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyNominalSampleRate,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut sr: f64 = 0.0;
        let mut size = size_of::<f64>() as UInt32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut sr as *mut f64).cast(),
            )
        };
        if status == kAudioHardwareNoError as OSStatus && sr > 0.0 {
            Some(sr.round() as u32)
        } else {
            None
        }
    }

    fn nominal_rate_ranges(id: AudioObjectID) -> Vec<(u32, u32)> {
        let addr = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyAvailableNominalSampleRates,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut size: UInt32 = 0;
        let status =
            unsafe { AudioObjectGetPropertyDataSize(id, &addr, 0, ptr::null(), &mut size) };
        if status != kAudioHardwareNoError as OSStatus
            || size < size_of::<AudioValueRange>() as UInt32
        {
            return Vec::new();
        }
        let count = size as usize / size_of::<AudioValueRange>();
        let mut ranges = vec![
            AudioValueRange {
                mMinimum: 0.0,
                mMaximum: 0.0
            };
            count
        ];
        let status = unsafe {
            AudioObjectGetPropertyData(
                id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                ranges.as_mut_ptr().cast(),
            )
        };
        if status != kAudioHardwareNoError as OSStatus {
            return Vec::new();
        }
        ranges
            .into_iter()
            .map(|r| {
                (
                    r.mMinimum.round().max(0.0) as u32,
                    r.mMaximum.round().max(0.0) as u32,
                )
            })
            .collect()
    }

    pub fn supported_output_rates(output: Option<&str>) -> Result<Vec<u32>> {
        let id = resolve_output_id(output)?;
        let ranges = nominal_rate_ranges(id);
        let extra: Vec<u32> = nominal_sample_rate(id).into_iter().collect();
        Ok(filter_sample_rates(&ranges, &extra))
    }

    fn resolve_output_id(output: Option<&str>) -> Result<AudioObjectID> {
        let Some(wanted) = output else {
            return default_output_id().context("no default output device");
        };
        let outs = list_devices(false);
        let names: Vec<String> = outs.into_iter().map(|d| d.name).collect();
        let idx = super::pick_index(&names, wanted)?;
        let exact = &names[idx];
        device_ids()
            .into_iter()
            .find(|&id| {
                scope_channels(id, false) > 0 && device_name(id).as_deref() == Some(exact.as_str())
            })
            .context("output device unavailable")
    }

    pub fn default_output_name() -> Option<String> {
        default_output_id().and_then(device_name)
    }

    pub fn list_devices(input: bool) -> Vec<DeviceInfo> {
        let def_id = if input { None } else { default_output_id() };
        device_ids()
            .into_iter()
            .filter_map(|id| {
                let channels = scope_channels(id, input);
                if channels == 0 {
                    return None;
                }
                let name = device_name(id)?;
                // Hide AudioBridge's private process-tap aggregate device from device pickers.
                if name == "AudioBridge Tap Aggregate" {
                    return None;
                }
                let sample_rate = nominal_sample_rate(id).unwrap_or(48000);
                Some(DeviceInfo {
                    name,
                    channels,
                    sample_rate,
                    is_default: def_id == Some(id),
                })
            })
            .collect()
    }

    pub fn output_stream_config(
        name: &str,
        requested_rate: Option<u32>,
    ) -> Result<(StreamConfig, SampleFormat)> {
        let id = device_ids()
            .into_iter()
            .find(|&id| scope_channels(id, false) > 0 && device_name(id).as_deref() == Some(name))
            .or_else(default_output_id)
            .context("output device unavailable")?;
        let channels = scope_channels(id, false).max(2);
        let current_rate = nominal_sample_rate(id).unwrap_or(48000);
        let sample_rate = if let Some(req) = requested_rate {
            if req != current_rate {
                let supported = filter_sample_rates(&nominal_rate_ranges(id), &[current_rate]);
                if !supported.is_empty() && !supported.contains(&req) {
                    bail!("output device '{name}' does not support {req} Hz (supported: {supported:?})");
                }
                let addr = AudioObjectPropertyAddress {
                    mSelector: kAudioDevicePropertyNominalSampleRate,
                    mScope: kAudioObjectPropertyScopeGlobal,
                    mElement: kAudioObjectPropertyElementMain,
                };
                let req_f64 = req as f64;
                let status = unsafe {
                    AudioObjectSetPropertyData(
                        id,
                        &addr,
                        0,
                        ptr::null(),
                        size_of::<f64>() as UInt32,
                        (&req_f64 as *const f64).cast(),
                    )
                };
                if status != kAudioHardwareNoError as OSStatus {
                    bail!("failed to set '{name}' sample rate to {req} Hz (OSStatus {status})");
                }
            }
            req
        } else {
            current_rate
        };
        Ok((
            StreamConfig {
                channels,
                sample_rate: SampleRate(sample_rate),
                buffer_size: BufferSize::Default,
            },
            SampleFormat::F32,
        ))
    }
}

/// Exact (case-insensitive) match wins, otherwise first case-insensitive substring match.
pub fn pick_index(names: &[String], wanted: &str) -> Result<usize> {
    let w = wanted.to_lowercase();
    if let Some(i) = names.iter().position(|n| n.to_lowercase() == w) {
        return Ok(i);
    }
    if let Some(i) = names.iter().position(|n| n.to_lowercase().contains(&w)) {
        return Ok(i);
    }
    bail!("no device matches '{wanted}'")
}

/// Exact (case-insensitive) match wins, otherwise unique-or-first substring match.
pub fn pick(devs: Vec<Device>, wanted: &str) -> Result<Device> {
    let mut named: Vec<(String, Device)> = devs
        .into_iter()
        .filter_map(|d| Some((d.name().ok()?, d)))
        .collect();
    let names: Vec<String> = named.iter().map(|(n, _)| n.clone()).collect();
    let idx = pick_index(&names, wanted)?;
    Ok(named.swap_remove(idx).1)
}

pub fn find_output(host: &Host, name: Option<&str>) -> Result<Device> {
    #[cfg(target_os = "macos")]
    {
        let Some(wanted) = name else {
            return host
                .default_output_device()
                .context("no default output device");
        };
        let outs = macos_hal::list_devices(false);
        let names: Vec<String> = outs.into_iter().map(|d| d.name).collect();
        let idx = pick_index(&names, wanted)?;
        let exact_name = &names[idx];
        host.devices()?
            .find(|d| d.name().ok().as_deref() == Some(exact_name.as_str()))
            .with_context(|| format!("output device '{exact_name}' disappeared"))
    }
    #[cfg(not(target_os = "macos"))]
    match name {
        Some(n) => pick(host.output_devices()?.collect(), n),
        None => host
            .default_output_device()
            .context("no default output device"),
    }
}

pub fn find_capture(host: &Host, name: Option<&str>) -> Result<Device> {
    #[cfg(target_os = "macos")]
    {
        let caps = macos_hal::list_devices(true);
        let names: Vec<String> = caps.into_iter().map(|d| d.name).collect();
        let exact_name = if let Some(wanted) = name {
            let idx = pick_index(&names, wanted)?;
            names[idx].clone()
        } else {
            names
                .into_iter()
                .find(|n| {
                    let low = n.to_lowercase();
                    LOOPBACK_HINTS.iter().any(|h| low.contains(h))
                })
                .context(
                    "no virtual loopback device found. Install BlackHole (or pass --capture <name>), \
                     set it as the system output, then pick your 3.5mm jack as the output device.",
                )?
        };
        host.devices()?
            .find(|d| d.name().ok().as_deref() == Some(exact_name.as_str()))
            .with_context(|| format!("capture device '{exact_name}' disappeared"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(n) = name {
            return pick(capture_devices(host)?, n);
        }
        #[cfg(target_os = "windows")]
        {
            host.default_output_device()
                .context("no default output device to loopback from")
        }
        #[cfg(not(target_os = "windows"))]
        {
            let devs = capture_devices(host)?;
            let found = devs.into_iter().find(|d| {
                d.name()
                    .map(|n| LOOPBACK_HINTS.iter().any(|h| n.to_lowercase().contains(h)))
                    .unwrap_or(false)
            });
            found.context(
                "no virtual loopback device found. Install BlackHole (or pass --capture <name>), \
                 set it as the system output, then pick your 3.5mm jack as the output device.",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_exact_wins_over_substring_and_is_case_insensitive() {
        let names = vec![
            "External Headphones Pro".to_string(),
            "External Headphones".to_string(),
            "MacBook Air Speakers".to_string(),
        ];
        assert_eq!(pick_index(&names, "external headphones").unwrap(), 1);
        assert_eq!(pick_index(&names, "EXTERNAL HEADPHONES").unwrap(), 1);
    }

    #[test]
    fn pick_substring_returns_first_match_and_errors_when_missing() {
        let names = vec![
            "USB Audio DAC".to_string(),
            "BlackHole 2ch".to_string(),
            "BlackHole 16ch".to_string(),
        ];
        assert_eq!(pick_index(&names, "blackhole").unwrap(), 1);
        assert_eq!(pick_index(&names, "dac").unwrap(), 0);
        let err = pick_index(&names, "nonexistent").unwrap_err().to_string();
        assert!(err.contains("nonexistent"), "unexpected error: {err}");
    }

    #[test]
    fn sample_rate_filtering_handles_ranges_dedup_and_sorting() {
        // Continuous range covering 44.1..96k plus extra current rate 48k
        assert_eq!(
            filter_sample_rates(&[(44100, 96000)], &[48000]),
            vec![44100, 48000, 88200, 96000]
        );
        // Discrete exact rates out of order, duplicates, zero ignored
        assert_eq!(
            filter_sample_rates(&[(96000, 96000), (44100, 44100)], &[48000, 0, 96000]),
            vec![44100, 48000, 96000]
        );
        // Reversed range bounds still match safely
        assert_eq!(
            filter_sample_rates(&[(192000, 44100)], &[]),
            vec![44100, 48000, 88200, 96000, 176400, 192000]
        );
    }
}
