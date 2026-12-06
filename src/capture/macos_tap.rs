//! macOS 14.2+ native system-audio capture via Core Audio Process Taps.
//!
//! Uses `CATapDescription` (stereo global tap excluding our own process to prevent feedback),
//! `AudioHardwareCreateProcessTap`, and a private aggregate device (`AudioHardwareCreateAggregateDevice`)
//! with an `AudioDeviceCreateIOProcIDWithBlock` callback that pushes interleaved `f32` frames
//! into the shared lock-free ring buffer.
//!
//! Symbols introduced in macOS 14.2 (`CATapDescription`, `AudioHardwareCreateProcessTap`,
//! `AudioHardwareDestroyProcessTap`) are resolved dynamically at runtime so binaries with a
//! macOS 13.0 deployment target still launch cleanly and fall back to BlackHole.

use crate::control::Stats;
use crate::engine::EngineError;
use anyhow::{bail, Context, Result};
use block2::RcBlock;
use core_foundation_sys::base::{CFRelease, CFTypeRef};
use core_foundation_sys::string::{
    kCFStringEncodingUTF8, CFStringGetCString, CFStringGetLength,
    CFStringGetMaximumSizeForEncoding, CFStringRef,
};
use coreaudio_sys::{
    kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceIsStackedKey,
    kAudioAggregateDeviceNameKey, kAudioAggregateDeviceTapAutoStartKey,
    kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey, kAudioDevicePermissionsError,
    kAudioDevicePropertyDeviceIsAlive, kAudioDevicePropertyStreamFormat, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsSignedInteger, kAudioFormatLinearPCM,
    kAudioHardwareBadDeviceError, kAudioHardwareIllegalOperationError, kAudioHardwareNoError,
    kAudioHardwarePropertyServiceRestarted, kAudioHardwarePropertyTranslatePIDToProcessObject,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeInput, kAudioObjectSystemObject, kAudioObjectUnknown,
    kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey, AudioBufferList,
    AudioDeviceCreateIOProcIDWithBlock, AudioDeviceDestroyIOProcID, AudioDeviceIOBlock,
    AudioDeviceIOProcID, AudioDeviceStart, AudioDeviceStop, AudioHardwareCreateAggregateDevice,
    AudioHardwareDestroyAggregateDevice, AudioObjectAddPropertyListener,
    AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectRemovePropertyListener, AudioObjectSetPropertyData, AudioStreamBasicDescription,
    AudioTimeStamp, CFDictionaryRef, OSStatus, UInt32,
};
use objc2::rc::{autoreleasepool, Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{msg_send, Encode, Encoding};
use ringbuf::traits::{Observer, Producer};
use ringbuf::HeapProd;
use std::cell::UnsafeCell;
use std::ffi::{c_void, CStr, CString};
use std::mem::{size_of, zeroed};
use std::ptr;
use std::sync::atomic::{
    AtomicBool, AtomicU64,
    Ordering::{Relaxed, Release},
};
use std::sync::Arc;

const K_AUDIO_TAP_PROPERTY_UID: u32 = u32::from_be_bytes(*b"tuid");
const K_AUDIO_TAP_PROPERTY_DESCRIPTION: u32 = u32::from_be_bytes(*b"tdsc");
const K_AUDIO_TAP_PROPERTY_FORMAT: u32 = u32::from_be_bytes(*b"tfmt");

const CA_TAP_MUTED_WHEN_TAPPED: isize = 2;

static AGGREGATE_UID_SEQ: AtomicU64 = AtomicU64::new(1);

type FnCreateProcessTap = unsafe extern "C" fn(*mut AnyObject, *mut AudioObjectID) -> OSStatus;
type FnDestroyProcessTap = unsafe extern "C" fn(AudioObjectID) -> OSStatus;

/// Wrapper for `NonNull<AudioBufferList>` and `AudioTimeStamp` pointers passed to Objective-C blocks.
#[repr(transparent)]
#[derive(Copy, Clone)]
struct TimestampPtr(*const AudioTimeStamp);
unsafe impl Encode for TimestampPtr {
    const ENCODING: Encoding = Encoding::Pointer(&Encoding::Struct("AudioTimeStamp", &[]));
}

#[repr(transparent)]
#[derive(Copy, Clone)]
struct ConstBufferListPtr(*const AudioBufferList);
unsafe impl Encode for ConstBufferListPtr {
    const ENCODING: Encoding = Encoding::Pointer(&Encoding::Struct("AudioBufferList", &[]));
}

#[repr(transparent)]
#[derive(Copy, Clone)]
struct MutBufferListPtr(*mut AudioBufferList);
unsafe impl Encode for MutBufferListPtr {
    const ENCODING: Encoding = Encoding::Pointer(&Encoding::Struct("AudioBufferList", &[]));
}

/// Returns the macOS product version string (e.g. `"14.2"`, `"15.1"`).
pub fn macos_version_string() -> String {
    let mut buf = [0u8; 64];
    let mut size = buf.len();
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size == 0 {
        return String::new();
    }
    let bytes = &buf[..size.min(buf.len())];
    CStr::from_bytes_until_nul(bytes)
        .ok()
        .and_then(|c| c.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

/// True when running on macOS 14.2+ and Core Audio Process Tap symbols are available.
pub fn is_supported() -> bool {
    if !parse_version_at_least(&macos_version_string(), 14, 2) {
        return false;
    }
    if AnyClass::get(c"CATapDescription").is_none() {
        return false;
    }
    unsafe { resolve_tap_fns().is_some() }
}

pub fn parse_version_at_least(ver: &str, req_major: u32, req_minor: u32) -> bool {
    let mut parts = ver.trim().split('.');
    let major: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    major > req_major || (major == req_major && minor >= req_minor)
}

unsafe fn resolve_tap_fns() -> Option<(FnCreateProcessTap, FnDestroyProcessTap)> {
    let create = libc::dlsym(
        libc::RTLD_DEFAULT,
        c"AudioHardwareCreateProcessTap".as_ptr(),
    );
    let destroy = libc::dlsym(
        libc::RTLD_DEFAULT,
        c"AudioHardwareDestroyProcessTap".as_ptr(),
    );
    if create.is_null() || destroy.is_null() {
        return None;
    }
    Some((
        std::mem::transmute::<*mut c_void, FnCreateProcessTap>(create),
        std::mem::transmute::<*mut c_void, FnDestroyProcessTap>(destroy),
    ))
}

fn translate_self_process_object() -> Option<AudioObjectID> {
    let pid: libc::pid_t = std::process::id() as libc::pid_t;
    let addr = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyTranslatePIDToProcessObject,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut process_obj: AudioObjectID = kAudioObjectUnknown;
    let mut data_size = size_of::<AudioObjectID>() as UInt32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject,
            &addr,
            size_of::<libc::pid_t>() as UInt32,
            (&pid as *const libc::pid_t).cast(),
            &mut data_size,
            (&mut process_obj as *mut AudioObjectID).cast(),
        )
    };
    if status == kAudioHardwareNoError as OSStatus && process_obj != kAudioObjectUnknown {
        Some(process_obj)
    } else {
        None
    }
}

fn nsstring(s: &str) -> Result<Retained<AnyObject>> {
    let cstr = CString::new(s).context("interior nul in NSString")?;
    let cls = AnyClass::get(c"NSString").context("NSString class missing")?;
    let obj: Option<Retained<AnyObject>> =
        unsafe { msg_send![cls, stringWithUTF8String: cstr.as_ptr()] };
    obj.context("failed to allocate NSString")
}

fn nsnumber_u32(v: u32) -> Result<Retained<AnyObject>> {
    let cls = AnyClass::get(c"NSNumber").context("NSNumber class missing")?;
    let obj: Retained<AnyObject> = unsafe { msg_send![cls, numberWithUnsignedInt: v] };
    Ok(obj)
}

fn nsnumber_i32(v: i32) -> Result<Retained<AnyObject>> {
    let cls = AnyClass::get(c"NSNumber").context("NSNumber class missing")?;
    let obj: Retained<AnyObject> = unsafe { msg_send![cls, numberWithInt: v] };
    Ok(obj)
}

fn cfstring_to_string(cf: CFStringRef) -> Result<String> {
    if cf.is_null() {
        bail!("null CFStringRef");
    }
    let len = unsafe { CFStringGetLength(cf) };
    let max = unsafe { CFStringGetMaximumSizeForEncoding(len, kCFStringEncodingUTF8) } + 1;
    let mut buf = vec![0u8; max.max(1) as usize];
    let ok = unsafe {
        CFStringGetCString(
            cf,
            buf.as_mut_ptr().cast(),
            buf.len() as isize,
            kCFStringEncodingUTF8,
        )
    };
    if ok == 0 {
        bail!("CFStringGetCString failed");
    }
    let s = CStr::from_bytes_until_nul(&buf)
        .context("unterminated CFString")?
        .to_str()
        .context("invalid UTF-8 in CFString")?
        .to_string();
    Ok(s)
}

fn get_tap_uid(tap_id: AudioObjectID) -> Result<String> {
    let addr = AudioObjectPropertyAddress {
        mSelector: K_AUDIO_TAP_PROPERTY_UID,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut cf_uid: CFStringRef = ptr::null();
    let mut size = size_of::<CFStringRef>() as UInt32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            tap_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut cf_uid as *mut CFStringRef).cast(),
        )
    };
    if status != kAudioHardwareNoError as OSStatus {
        bail!("failed to read kAudioTapPropertyUID (OSStatus {status})");
    }
    let res = cfstring_to_string(cf_uid);
    if !cf_uid.is_null() {
        unsafe { CFRelease(cf_uid as CFTypeRef) };
    }
    res
}

fn get_asbd(
    object_id: AudioObjectID,
    selector: u32,
    scope: u32,
) -> Result<AudioStreamBasicDescription> {
    let addr = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut asbd: AudioStreamBasicDescription = unsafe { zeroed() };
    let mut size = size_of::<AudioStreamBasicDescription>() as UInt32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut asbd as *mut AudioStreamBasicDescription).cast(),
        )
    };
    if status != kAudioHardwareNoError as OSStatus {
        bail!("failed to read stream format (selector {selector:#x}, OSStatus {status})");
    }
    Ok(asbd)
}

fn map_tap_osstatus(op: &str, status: OSStatus) -> anyhow::Error {
    if status == kAudioDevicePermissionsError as OSStatus
        || status == kAudioHardwareIllegalOperationError as OSStatus
        || status == -66748
        || status == -1
    {
        return EngineError::PermissionDenied(format!(
            "macOS denied System Audio Recording permission during {op} (OSStatus {status}). \
             Enable AudioBridge in System Settings > Privacy & Security > Screen & System Audio Recording."
        ))
        .into();
    }
    anyhow::anyhow!("{op} failed with OSStatus {status} ({})", fourcc(status))
}

fn fourcc(code: OSStatus) -> String {
    let bytes = (code as u32).to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        String::from_utf8_lossy(&bytes).to_string()
    } else {
        format!("{code}")
    }
}

/// Prepared macOS Core Audio Process Tap + Private Aggregate Device.
/// Knows the exact sample rate and channel count before the ring buffer and `Renderer` are created.
pub struct PreparedMacOsTap {
    tap_id: AudioObjectID,
    agg_device_id: AudioObjectID,
    asbd: AudioStreamBasicDescription,
    destroy_tap: FnDestroyProcessTap,
}

impl PreparedMacOsTap {
    pub fn prepare() -> Result<Self> {
        if !parse_version_at_least(&macos_version_string(), 14, 2) {
            bail!("Core Audio Process Taps require macOS 14.2 or later");
        }
        let tap_cls = AnyClass::get(c"CATapDescription")
            .context("CATapDescription unavailable on this macOS version")?;
        let (create_tap, destroy_tap) = unsafe { resolve_tap_fns() }
            .context("AudioHardwareCreateProcessTap unavailable on this macOS version")?;

        let mut tap_id: AudioObjectID = kAudioObjectUnknown;
        let mut agg_device_id: AudioObjectID = kAudioObjectUnknown;

        let setup_res = autoreleasepool(
            |_| -> Result<(AudioObjectID, AudioObjectID, AudioStreamBasicDescription)> {
                let array_cls = AnyClass::get(c"NSArray").context("NSArray missing")?;
                let exclude_arr: Retained<AnyObject> =
                    if let Some(self_obj) = translate_self_process_object() {
                        let num = nsnumber_u32(self_obj)?;
                        unsafe { msg_send![array_cls, arrayWithObject: &*num] }
                    } else {
                        unsafe { msg_send![array_cls, array] }
                    };

                let alloc: Allocated<AnyObject> = unsafe { msg_send![tap_cls, alloc] };
                let desc: Option<Retained<AnyObject>> = unsafe {
                    msg_send![alloc, initStereoGlobalTapButExcludeProcesses: &*exclude_arr]
                };
                let desc =
                    desc.context("CATapDescription initStereoGlobalTapButExcludeProcesses failed")?;

                let tap_name = nsstring("AudioBridge System Tap")?;
                unsafe {
                    let _: () = msg_send![&*desc, setName: &*tap_name];
                    let _: () = msg_send![&*desc, setPrivate: Bool::YES];
                    let _: () = msg_send![&*desc, setMuteBehavior: CA_TAP_MUTED_WHEN_TAPPED];
                }

                let status = unsafe { create_tap(Retained::as_ptr(&desc).cast_mut(), &mut tap_id) };
                if status != kAudioHardwareNoError as OSStatus || tap_id == kAudioObjectUnknown {
                    return Err(map_tap_osstatus("AudioHardwareCreateProcessTap", status));
                }

                let tap_uid = get_tap_uid(tap_id)?;
                let tap_asbd = get_asbd(
                    tap_id,
                    K_AUDIO_TAP_PROPERTY_FORMAT,
                    kAudioObjectPropertyScopeGlobal,
                )?;

                // Build private aggregate device wrapping the process tap.
                let dict_cls =
                    AnyClass::get(c"NSMutableDictionary").context("NSMutableDictionary missing")?;
                let sub_tap: Retained<AnyObject> = unsafe { msg_send![dict_cls, dictionary] };
                let key_sub_uid =
                    nsstring(&CStr::from_bytes_with_nul(kAudioSubTapUIDKey)?.to_string_lossy())?;
                let val_sub_uid = nsstring(&tap_uid)?;
                let key_drift = nsstring(
                    &CStr::from_bytes_with_nul(kAudioSubTapDriftCompensationKey)?.to_string_lossy(),
                )?;
                let val_one = nsnumber_i32(1)?;
                let val_zero = nsnumber_i32(0)?;
                unsafe {
                    let _: () =
                        msg_send![&*sub_tap, setObject: &*val_sub_uid, forKey: &*key_sub_uid];
                    let _: () = msg_send![&*sub_tap, setObject: &*val_one, forKey: &*key_drift];
                }
                let tap_list: Retained<AnyObject> =
                    unsafe { msg_send![array_cls, arrayWithObject: &*sub_tap] };

                let agg_desc: Retained<AnyObject> = unsafe { msg_send![dict_cls, dictionary] };
                let seq = AGGREGATE_UID_SEQ.fetch_add(1, Relaxed);
                let agg_uid_str = format!("com.audiobridge.tap.{}.{}", std::process::id(), seq);
                let k_name = nsstring(
                    &CStr::from_bytes_with_nul(kAudioAggregateDeviceNameKey)?.to_string_lossy(),
                )?;
                let v_name = nsstring("AudioBridge Tap Aggregate")?;
                let k_uid = nsstring(
                    &CStr::from_bytes_with_nul(kAudioAggregateDeviceUIDKey)?.to_string_lossy(),
                )?;
                let v_uid = nsstring(&agg_uid_str)?;
                let k_priv = nsstring(
                    &CStr::from_bytes_with_nul(kAudioAggregateDeviceIsPrivateKey)?
                        .to_string_lossy(),
                )?;
                let k_stacked = nsstring(
                    &CStr::from_bytes_with_nul(kAudioAggregateDeviceIsStackedKey)?
                        .to_string_lossy(),
                )?;
                let k_taps = nsstring(
                    &CStr::from_bytes_with_nul(kAudioAggregateDeviceTapListKey)?.to_string_lossy(),
                )?;
                let k_auto = nsstring(
                    &CStr::from_bytes_with_nul(kAudioAggregateDeviceTapAutoStartKey)?
                        .to_string_lossy(),
                )?;

                unsafe {
                    let _: () = msg_send![&*agg_desc, setObject: &*v_name, forKey: &*k_name];
                    let _: () = msg_send![&*agg_desc, setObject: &*v_uid, forKey: &*k_uid];
                    let _: () = msg_send![&*agg_desc, setObject: &*val_one, forKey: &*k_priv];
                    let _: () = msg_send![&*agg_desc, setObject: &*val_zero, forKey: &*k_stacked];
                    let _: () = msg_send![&*agg_desc, setObject: &*tap_list, forKey: &*k_taps];
                    let _: () = msg_send![&*agg_desc, setObject: &*val_one, forKey: &*k_auto];
                }

                let cf_dict = Retained::as_ptr(&agg_desc) as CFDictionaryRef;
                let status =
                    unsafe { AudioHardwareCreateAggregateDevice(cf_dict, &mut agg_device_id) };
                if status != kAudioHardwareNoError as OSStatus
                    || agg_device_id == kAudioObjectUnknown
                {
                    return Err(map_tap_osstatus(
                        "AudioHardwareCreateAggregateDevice",
                        status,
                    ));
                }

                let agg_asbd = get_asbd(
                    agg_device_id,
                    kAudioDevicePropertyStreamFormat,
                    kAudioObjectPropertyScopeInput,
                )
                .unwrap_or(tap_asbd);

                Ok((tap_id, agg_device_id, agg_asbd))
            },
        );

        match setup_res {
            Ok((tap_id, agg_device_id, asbd)) => Ok(Self {
                tap_id,
                agg_device_id,
                asbd,
                destroy_tap,
            }),
            Err(err) => {
                if agg_device_id != kAudioObjectUnknown {
                    unsafe { AudioHardwareDestroyAggregateDevice(agg_device_id) };
                }
                if tap_id != kAudioObjectUnknown {
                    unsafe { destroy_tap(tap_id) };
                }
                Err(err)
            }
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.asbd.mSampleRate.round().max(1.0) as u32
    }

    pub fn channels(&self) -> usize {
        self.asbd.mChannelsPerFrame.max(1) as usize
    }

    pub fn start_into_ring(
        mut self,
        prod: HeapProd<f32>,
        stats: Arc<Stats>,
        stream_lost: Arc<AtomicBool>,
    ) -> Result<MacOsTapStream> {
        let asbd = self.asbd;
        if asbd.mFormatID != kAudioFormatLinearPCM {
            bail!("unsupported tap format ID: {:#x}", asbd.mFormatID);
        }
        let ch = self.channels();
        let is_float = (asbd.mFormatFlags & kAudioFormatFlagIsFloat) != 0;
        let is_signed_int = (asbd.mFormatFlags & kAudioFormatFlagIsSignedInteger) != 0;
        let is_non_interleaved = (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
        if !is_float && !is_signed_int {
            bail!(
                "unsupported tap PCM sample format flags: {:#x}",
                asbd.mFormatFlags
            );
        }

        let chunk_len = (4096 / ch) * ch;
        let state = Arc::new(TapIoState {
            inner: UnsafeCell::new(TapCallbackBuf {
                prod,
                scratch: vec![0.0f32; chunk_len],
                stats,
                ch,
                chunk_len,
                is_non_interleaved,
                is_float,
                bits_per_channel: asbd.mBitsPerChannel,
            }),
            stream_lost,
        });

        let cb_state = state.clone();
        let block = RcBlock::new(
            move |_now: TimestampPtr,
                  in_data: ConstBufferListPtr,
                  _in_time: TimestampPtr,
                  _out_data: MutBufferListPtr,
                  _out_time: TimestampPtr| {
                // SAFETY: CoreAudio serializes calls to a single AudioDeviceIOProcID on its RT IO thread.
                let buf = unsafe { &mut *cb_state.inner.get() };
                if in_data.0.is_null() {
                    return;
                }
                let abl = unsafe { &*in_data.0 };
                push_audio_buffer_list(buf, abl);
            },
        );

        let block_ptr = (&*block as *const block2::Block<_>) as AudioDeviceIOBlock;
        let mut ioproc_id: AudioDeviceIOProcID = None;
        let status = unsafe {
            AudioDeviceCreateIOProcIDWithBlock(
                &mut ioproc_id,
                self.agg_device_id,
                ptr::null_mut(),
                block_ptr,
            )
        };
        if status != kAudioHardwareNoError as OSStatus || ioproc_id.is_none() {
            return Err(map_tap_osstatus(
                "AudioDeviceCreateIOProcIDWithBlock",
                status,
            ));
        }

        let listener_ptr = Arc::into_raw(state.stream_lost.clone()) as *mut c_void;
        let alive_addr = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyDeviceIsAlive,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let restart_addr = AudioObjectPropertyAddress {
            mSelector: kAudioHardwarePropertyServiceRestarted,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let alive_registered = unsafe {
            AudioObjectAddPropertyListener(
                self.agg_device_id,
                &alive_addr,
                Some(hal_lost_listener),
                listener_ptr,
            ) == kAudioHardwareNoError as OSStatus
        };
        let restart_registered = unsafe {
            AudioObjectAddPropertyListener(
                kAudioObjectSystemObject,
                &restart_addr,
                Some(hal_lost_listener),
                listener_ptr,
            ) == kAudioHardwareNoError as OSStatus
        };

        let tap_id = self.tap_id;
        let agg_device_id = self.agg_device_id;
        let destroy_tap = self.destroy_tap;
        // Ownership transferred to MacOsTapStream; disarm PreparedMacOsTap Drop.
        self.tap_id = kAudioObjectUnknown;
        self.agg_device_id = kAudioObjectUnknown;

        Ok(MacOsTapStream {
            tap_id,
            agg_device_id,
            ioproc_id,
            started: false,
            _block: block,
            _state: state,
            listener_ptr,
            alive_registered,
            restart_registered,
            destroy_tap,
        })
    }
}

impl Drop for PreparedMacOsTap {
    fn drop(&mut self) {
        if self.agg_device_id != kAudioObjectUnknown {
            unsafe { AudioHardwareDestroyAggregateDevice(self.agg_device_id) };
        }
        if self.tap_id != kAudioObjectUnknown {
            unsafe { (self.destroy_tap)(self.tap_id) };
        }
    }
}

struct TapCallbackBuf {
    prod: HeapProd<f32>,
    scratch: Vec<f32>,
    stats: Arc<Stats>,
    ch: usize,
    chunk_len: usize,
    is_non_interleaved: bool,
    is_float: bool,
    bits_per_channel: u32,
}

struct TapIoState {
    inner: UnsafeCell<TapCallbackBuf>,
    stream_lost: Arc<AtomicBool>,
}

// SAFETY: `inner` is mutated solely by the Core Audio IOProc callback thread (serialized by HAL)
// while `AudioDeviceStop` + `AudioDeviceDestroyIOProcID` complete before `TapIoState` drops.
unsafe impl Send for TapIoState {}
unsafe impl Sync for TapIoState {}

unsafe extern "C" fn hal_lost_listener(
    object_id: AudioObjectID,
    num_addresses: UInt32,
    addresses: *const AudioObjectPropertyAddress,
    client_data: *mut c_void,
) -> OSStatus {
    if client_data.is_null() || addresses.is_null() || num_addresses == 0 {
        return kAudioHardwareNoError as OSStatus;
    }
    let flag = &*(client_data as *const AtomicBool);
    let addrs = std::slice::from_raw_parts(addresses, num_addresses as usize);
    for a in addrs {
        if a.mSelector == kAudioDevicePropertyDeviceIsAlive {
            let mut alive: UInt32 = 1;
            let mut sz = size_of::<UInt32>() as UInt32;
            let st = AudioObjectGetPropertyData(
                object_id,
                a,
                0,
                ptr::null(),
                &mut sz,
                (&mut alive as *mut UInt32).cast(),
            );
            if st != kAudioHardwareNoError as OSStatus || alive == 0 {
                flag.store(true, Release);
            }
        } else if a.mSelector == kAudioHardwarePropertyServiceRestarted {
            flag.store(true, Release);
        }
    }
    kAudioHardwareNoError as OSStatus
}

fn refresh_tap_self_exclusion(tap_id: AudioObjectID) {
    let Some(self_obj) = translate_self_process_object() else {
        return;
    };
    autoreleasepool(|_| {
        let Some(tap_cls) = AnyClass::get(c"CATapDescription") else {
            return;
        };
        let Some(arr_cls) = AnyClass::get(c"NSArray") else {
            return;
        };
        let Ok(num) = nsnumber_u32(self_obj) else {
            return;
        };
        let Ok(tap_name) = nsstring("AudioBridge System Tap") else {
            return;
        };
        let exclude_arr: Retained<AnyObject> =
            unsafe { msg_send![arr_cls, arrayWithObject: &*num] };
        let alloc: Allocated<AnyObject> = unsafe { msg_send![tap_cls, alloc] };
        let desc: Option<Retained<AnyObject>> =
            unsafe { msg_send![alloc, initStereoGlobalTapButExcludeProcesses: &*exclude_arr] };
        let Some(desc) = desc else {
            return;
        };
        unsafe {
            let _: () = msg_send![&*desc, setName: &*tap_name];
            let _: () = msg_send![&*desc, setPrivate: Bool::YES];
            let _: () = msg_send![&*desc, setMuteBehavior: CA_TAP_MUTED_WHEN_TAPPED];
        }
        let addr = AudioObjectPropertyAddress {
            mSelector: K_AUDIO_TAP_PROPERTY_DESCRIPTION,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let ptr = Retained::as_ptr(&desc);
        let _ = unsafe {
            AudioObjectSetPropertyData(
                tap_id,
                &addr,
                0,
                ptr::null(),
                size_of::<*const AnyObject>() as UInt32,
                (&ptr as *const *const AnyObject).cast(),
            )
        };
    });
}

type TapIoBlock = RcBlock<
    dyn Fn(TimestampPtr, ConstBufferListPtr, TimestampPtr, MutBufferListPtr, TimestampPtr)
        + 'static,
>;

pub struct MacOsTapStream {
    tap_id: AudioObjectID,
    agg_device_id: AudioObjectID,
    ioproc_id: AudioDeviceIOProcID,
    started: bool,
    _block: TapIoBlock,
    _state: Arc<TapIoState>,
    listener_ptr: *mut c_void,
    alive_registered: bool,
    restart_registered: bool,
    destroy_tap: FnDestroyProcessTap,
}

impl MacOsTapStream {
    pub fn start(&mut self) -> Result<()> {
        if self.started {
            return Ok(());
        }
        refresh_tap_self_exclusion(self.tap_id);
        let status = unsafe { AudioDeviceStart(self.agg_device_id, self.ioproc_id) };
        if status != kAudioHardwareNoError as OSStatus {
            if status == kAudioHardwareBadDeviceError as OSStatus {
                return Err(EngineError::DeviceNotFound(
                    "macOS process tap aggregate device unavailable".to_string(),
                )
                .into());
            }
            return Err(map_tap_osstatus("AudioDeviceStart", status));
        }
        self.started = true;
        Ok(())
    }
}

impl Drop for MacOsTapStream {
    fn drop(&mut self) {
        if self.alive_registered && self.agg_device_id != kAudioObjectUnknown {
            let alive_addr = AudioObjectPropertyAddress {
                mSelector: kAudioDevicePropertyDeviceIsAlive,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain,
            };
            unsafe {
                AudioObjectRemovePropertyListener(
                    self.agg_device_id,
                    &alive_addr,
                    Some(hal_lost_listener),
                    self.listener_ptr,
                );
            }
        }
        if self.restart_registered {
            let restart_addr = AudioObjectPropertyAddress {
                mSelector: kAudioHardwarePropertyServiceRestarted,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain,
            };
            unsafe {
                AudioObjectRemovePropertyListener(
                    kAudioObjectSystemObject,
                    &restart_addr,
                    Some(hal_lost_listener),
                    self.listener_ptr,
                );
            }
        }
        if !self.listener_ptr.is_null() {
            unsafe { drop(Arc::from_raw(self.listener_ptr as *const AtomicBool)) };
            self.listener_ptr = ptr::null_mut();
        }
        if self.started && self.agg_device_id != kAudioObjectUnknown {
            unsafe { AudioDeviceStop(self.agg_device_id, self.ioproc_id) };
        }
        if self.ioproc_id.is_some() && self.agg_device_id != kAudioObjectUnknown {
            unsafe { AudioDeviceDestroyIOProcID(self.agg_device_id, self.ioproc_id) };
        }
        if self.agg_device_id != kAudioObjectUnknown {
            unsafe { AudioHardwareDestroyAggregateDevice(self.agg_device_id) };
        }
        if self.tap_id != kAudioObjectUnknown {
            unsafe { (self.destroy_tap)(self.tap_id) };
        }
    }
}

/// Real-time audio callback body: zero allocations, zero locks, zero I/O, zero logging.
#[inline]
fn push_audio_buffer_list(state: &mut TapCallbackBuf, abl: &AudioBufferList) {
    let nbuf = abl.mNumberBuffers as usize;
    if nbuf == 0 {
        return;
    }
    let bufs = unsafe { std::slice::from_raw_parts(abl.mBuffers.as_ptr(), nbuf) };
    let ch = state.ch;

    if !state.is_non_interleaved && state.is_float && state.bits_per_channel == 32 {
        for buf in bufs {
            if buf.mData.is_null() || buf.mDataByteSize == 0 {
                continue;
            }
            let sample_count = buf.mDataByteSize as usize / size_of::<f32>();
            let samples =
                unsafe { std::slice::from_raw_parts(buf.mData as *const f32, sample_count) };
            push_interleaved_f32(&mut state.prod, &state.stats, samples, ch);
        }
        return;
    }

    if state.is_non_interleaved && state.is_float && state.bits_per_channel == 32 && nbuf >= ch {
        let frames_total = bufs[0].mDataByteSize as usize / size_of::<f32>();
        if frames_total == 0 {
            return;
        }
        state.stats.mark_capture_active();
        let max_chunk_frames = state.chunk_len / ch;
        let mut offset = 0usize;
        while offset < frames_total {
            let chunk_frames = (frames_total - offset).min(max_chunk_frames);
            let vacant_frames = state.prod.vacant_len() / ch;
            let write_frames = chunk_frames.min(vacant_frames);
            for f in 0..write_frames {
                for c in 0..ch {
                    let b = &bufs[c];
                    let sample = if b.mData.is_null()
                        || (offset + f) * size_of::<f32>() >= b.mDataByteSize as usize
                    {
                        0.0
                    } else {
                        unsafe { *(b.mData as *const f32).add(offset + f) }
                    };
                    state.scratch[f * ch + c] = sample;
                }
            }
            let n = write_frames * ch;
            if n > 0 {
                state.prod.push_slice(&state.scratch[..n]);
            }
            if write_frames < chunk_frames {
                state.stats.overruns.fetch_add(1, Relaxed);
            }
            offset += chunk_frames;
        }
        return;
    }

    // Fallback: interleaved signed 16-bit or 32-bit PCM -> scratch f32 buffer.
    if !state.is_non_interleaved && !state.is_float {
        let max_chunk_frames = state.chunk_len / ch;
        for buf in bufs {
            if buf.mData.is_null() || buf.mDataByteSize == 0 {
                continue;
            }
            let bytes_per_sample = (state.bits_per_channel as usize / 8).max(1);
            let frames_total = buf.mDataByteSize as usize / (bytes_per_sample * ch);
            if frames_total == 0 {
                continue;
            }
            state.stats.mark_capture_active();
            let mut offset = 0usize;
            while offset < frames_total {
                let chunk_frames = (frames_total - offset).min(max_chunk_frames);
                let vacant_frames = state.prod.vacant_len() / ch;
                let write_frames = chunk_frames.min(vacant_frames);
                let n = write_frames * ch;
                if state.bits_per_channel == 16 {
                    let s16 = unsafe {
                        std::slice::from_raw_parts((buf.mData as *const i16).add(offset * ch), n)
                    };
                    for (d, &s) in state.scratch[..n].iter_mut().zip(s16) {
                        *d = s as f32 / 32768.0;
                    }
                } else if state.bits_per_channel == 32 {
                    let s32 = unsafe {
                        std::slice::from_raw_parts((buf.mData as *const i32).add(offset * ch), n)
                    };
                    for (d, &s) in state.scratch[..n].iter_mut().zip(s32) {
                        *d = (s as f64 / 2147483648.0) as f32;
                    }
                }
                if n > 0 {
                    state.prod.push_slice(&state.scratch[..n]);
                }
                if write_frames < chunk_frames {
                    state.stats.overruns.fetch_add(1, Relaxed);
                }
                offset += chunk_frames;
            }
        }
    }
}

#[inline]
fn push_interleaved_f32(prod: &mut HeapProd<f32>, stats: &Stats, samples: &[f32], ch: usize) {
    if samples.len() < ch {
        return;
    }
    stats.mark_capture_active();
    let chunk_len = (4096 / ch) * ch;
    for chunk in samples.chunks(chunk_len) {
        let vacant_frames = prod.vacant_len() / ch;
        let frames = (chunk.len() / ch).min(vacant_frames);
        let n = frames * ch;
        if n > 0 {
            prod.push_slice(&chunk[..n]);
        }
        if n < (chunk.len() / ch) * ch {
            stats.overruns.fetch_add(1, Relaxed);
        }
    }
}

/// Open macOS System Settings -> Privacy & Security (Screen & System Audio Recording).
pub fn open_privacy_settings() -> Result<()> {
    let urls = [
        "x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture",
        "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
        "x-apple.systempreferences:com.apple.preference.security",
    ];
    for url in urls {
        if let Ok(status) = std::process::Command::new("open").arg(url).status() {
            if status.success() {
                return Ok(());
            }
        }
    }
    bail!("could not open System Settings")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_versions_correctly() {
        assert!(!parse_version_at_least("13.6.9", 14, 2));
        assert!(!parse_version_at_least("14.1", 14, 2));
        assert!(parse_version_at_least("14.2", 14, 2));
        assert!(parse_version_at_least("14.2.1", 14, 2));
        assert!(parse_version_at_least("15.0", 14, 2));
        assert!(parse_version_at_least("27.0.1", 14, 2));
        assert!(!parse_version_at_least("", 14, 2));
    }

    #[test]
    #[ignore = "requires macOS 14.2+ audio hardware and Audio Capture permission"]
    fn hardware_tap_captures_system_audio_live() {
        use ringbuf::traits::{Consumer, Split};
        use ringbuf::HeapRb;

        assert!(is_supported());
        let prep = PreparedMacOsTap::prepare().expect("prepare tap");
        let ch = prep.channels();
        let rb = HeapRb::<f32>::new(48000 * ch * 2);
        let (prod, mut cons) = rb.split();
        let stats = Arc::new(Stats::new());
        let lost = Arc::new(AtomicBool::new(false));
        let mut stream = prep
            .start_into_ring(prod, stats.clone(), lost)
            .expect("start_into_ring");
        stream.start().expect("AudioDeviceStart");

        // Trigger silent external playback so CoreAudio wakes the global process tap
        // even when no music app is playing.
        let mut child = std::process::Command::new("afplay")
            .args(["-v", "0", "/System/Library/Sounds/Glass.aiff"])
            .spawn()
            .ok();

        std::thread::sleep(std::time::Duration::from_millis(600));
        if let Some(ref mut c) = child {
            let _ = c.wait();
        }

        let mut samples = vec![0.0f32; 48000 * ch];
        let n = cons.pop_slice(&mut samples);
        assert!(n > 0, "expected tap frames, got {n}");
        assert!(stats.capture_active.load(Relaxed));
    }
}
