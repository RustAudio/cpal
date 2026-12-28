//! Manages loopback recording (recording system audio output)

use std::{
    ffi::{CStr, c_void},
    mem::MaybeUninit,
    ptr::NonNull,
    sync::atomic::{AtomicU32, Ordering},
};

static AGGREGATE_INSTANCE_COUNTER: AtomicU32 = AtomicU32::new(0);

use objc2::{AnyThread, rc::Retained};
use objc2_core_audio::{
    AudioHardwareCreateAggregateDevice, AudioHardwareDestroyAggregateDevice,
    AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress, CATapDescription,
    CATapMuteBehavior, kAudioAggregateDeviceNameKey, kAudioAggregateDeviceTapAutoStartKey,
    kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey, kAudioDevicePropertyDeviceUID,
    kAudioEndPointDeviceIsPrivateKey, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey,
};
use objc2_core_foundation::{
    CFArray, CFDictionary, CFMutableDictionary, CFRetained, CFString, kCFAllocatorDefault,
    kCFTypeArrayCallBacks, kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks,
};
use objc2_foundation::{NSArray, NSNumber, NSString};

use super::device::Device;
use crate::{
    Error, ErrorKind,
    host::coreaudio::{OSStatus, check_os_status},
};
type CFStringRef = *mut std::os::raw::c_void;

impl Device {
    fn uid(&self) -> Result<Retained<NSString>, Error> {
        let mut cfstring: CFStringRef = std::ptr::null_mut();
        let mut size = std::mem::size_of::<CFStringRef>() as u32;

        let property = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyDeviceUID,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };

        let status = unsafe {
            AudioObjectGetPropertyData(
                self.audio_device_id,
                NonNull::from(&property),
                0,
                std::ptr::null(),
                NonNull::from(&mut size),
                NonNull::from(&mut cfstring).cast(),
            )
        };
        check_os_status(status)?;

        if cfstring.is_null() {
            return Err(ErrorKind::DeviceNotAvailable.into());
        }

        let ns_string: Retained<NSString> = unsafe {
            // unwrap cause cfstring!=null as checked before
            Retained::retain(cfstring as *mut NSString).unwrap()
        };

        Ok(ns_string)
    }
}

type CreateProcessTap =
    unsafe extern "C-unwind" fn(*const CATapDescription, *mut AudioObjectID) -> OSStatus;
type DestroyProcessTap = unsafe extern "C-unwind" fn(AudioObjectID) -> OSStatus;

/// The process tap functions, which only exist from macOS 14.2.
///
/// They are looked up when loopback recording is requested rather than linked, so that
/// applications targeting earlier macOS versions still launch there.
struct ProcessTapApi {
    create: CreateProcessTap,
    destroy: DestroyProcessTap,
}

impl ProcessTapApi {
    fn load() -> Result<Self, Error> {
        Self::load_with(lookup_symbol)
    }

    fn load_with(lookup: impl Fn(&CStr) -> Option<NonNull<c_void>>) -> Result<Self, Error> {
        let find = |name: &CStr| {
            lookup(name).ok_or_else(|| {
                Error::with_message(
                    ErrorKind::UnsupportedOperation,
                    format!(
                        "loopback recording requires macOS 14.2 or later ({} is unavailable)",
                        name.to_string_lossy()
                    ),
                )
            })
        };
        let create = find(c"AudioHardwareCreateProcessTap")?;
        let destroy = find(c"AudioHardwareDestroyProcessTap")?;
        // SAFETY: Both symbols are the CoreAudio functions whose signatures are declared above.
        unsafe {
            Ok(Self {
                create: std::mem::transmute::<*mut c_void, CreateProcessTap>(create.as_ptr()),
                destroy: std::mem::transmute::<*mut c_void, DestroyProcessTap>(destroy.as_ptr()),
            })
        }
    }
}

pub(super) fn require_process_tap_api() -> Result<(), Error> {
    ProcessTapApi::load().map(|_| ())
}

fn lookup_symbol(name: &CStr) -> Option<NonNull<c_void>> {
    #[cfg(test)]
    if tests::HIDE_PROCESS_TAP_API.get() {
        return None;
    }
    // SAFETY: `name` is NUL-terminated and `RTLD_DEFAULT` searches the loaded images.
    NonNull::new(unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) })
}

/// An aggregate device with tap for recording system output.
///
/// Its main difference with [`Device`] is that it's destroyed when dropped.
///
/// It also doesn't implement the [`DeviceTrait`] as users shouldn't be using it. Its
/// main purpose is to destroy the created aggregate device when loopback recording
/// is done.
#[derive(PartialEq, Eq)]
pub struct LoopbackDevice {
    pub tap_id: AudioObjectID,
    pub aggregate_device: Device,
}

impl LoopbackDevice {
    /// Create a [`LoopbackDevice`] that records the sound
    /// output of `device`.
    pub fn from_device(device: &Device) -> Result<Self, Error> {
        let process_tap = ProcessTapApi::load()?;

        // 1 - Create tap

        let pid = std::process::id();
        let instance = AGGREGATE_INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);

        // Empty list of processes as we want to record all processes
        let processes = NSArray::new();
        let device_uid = device.uid()?;
        let tap_desc = unsafe {
            CATapDescription::initWithProcesses_andDeviceUID_withStream(
                CATapDescription::alloc(),
                &processes,
                device_uid.as_ref(),
                0,
            )
        };
        unsafe {
            tap_desc.setMuteBehavior(CATapMuteBehavior::Unmuted); // captured audio still goes to speakers
            tap_desc.setName(&NSString::from_str(&format!(
                "cpal output recorder {pid}.{instance}"
            )));
            tap_desc.setPrivate(true); // the Aggregate Device would be private
            tap_desc.setExclusive(true); // the process list means exclude them
        };

        let mut tap_obj_id: MaybeUninit<AudioObjectID> = MaybeUninit::uninit();
        let tap_obj_id = unsafe {
            let status = (process_tap.create)(&*tap_desc, tap_obj_id.as_mut_ptr());
            check_os_status(status)?;
            tap_obj_id.assume_init()
        };
        let tap_uid = unsafe { tap_desc.UUID().UUIDString() };

        // 2 - Create aggregate device
        let aggregate_device_properties = create_audio_aggregate_device_properties(
            tap_uid,
            &format!("com.cpal.LoopbackRecordAggregateDevice.{pid}.{instance}"),
            &format!("Cpal loopback aggregate {pid}.{instance}"),
        );
        let mut aggregate_device_id: AudioObjectID = 0;
        let status = unsafe {
            AudioHardwareCreateAggregateDevice(
                aggregate_device_properties.as_ref(),
                NonNull::from(&mut aggregate_device_id),
            )
        };
        check_os_status(status)?;

        Ok(Self {
            tap_id: tap_obj_id,
            aggregate_device: Device::new(aggregate_device_id),
        })
    }
}

impl Drop for LoopbackDevice {
    fn drop(&mut self) {
        unsafe {
            // We don't check status to avoid panic during `drop`
            let _status =
                AudioHardwareDestroyAggregateDevice(self.aggregate_device.audio_device_id);
            if let Ok(process_tap) = ProcessTapApi::load() {
                let _status = (process_tap.destroy)(self.tap_id);
            }
        }
    }
}

fn to_cfstring(cstr: &'static CStr) -> CFRetained<CFString> {
    unsafe {
        CFString::with_c_string(
            kCFAllocatorDefault,
            cstr.as_ptr(),
            0x08000100, // UTF8
        )
    }
    .unwrap()
}

/// Rust reimplementation of the following:
/// ```c
/// tap_uid = [[tap_description UUID] UUIDString];
/// taps = @[
///     @{
///         @kAudioSubTapUIDKey : (NSString*)tap_uid,
///         @kAudioSubTapDriftCompensationKey : @YES,
///     },
/// ];
///
/// aggregate_device_properties = @{
///     @kAudioAggregateDeviceNameKey : @"MiniMetersAggregateDevice",
///     @kAudioAggregateDeviceUIDKey :
///         @"com.josephlyncheski.MiniMetersAggregateDevice",
///     @kAudioAggregateDeviceTapListKey : taps,
///     @kAudioAggregateDeviceTapAutoStartKey : @YES,
///     @kAudioAggregateDeviceIsPrivateKey : @YES,
/// };
/// ```
pub fn create_audio_aggregate_device_properties(
    tap_uid: Retained<NSString>,
    agg_uid: &str,
    agg_name: &str,
) -> CFRetained<CFDictionary> {
    let tap_inner = unsafe {
        let dict = CFMutableDictionary::new(
            kCFAllocatorDefault,
            2,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
        .unwrap();

        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioSubTapUIDKey) as *const _ as *const c_void,
            &*tap_uid as *const _ as *const c_void,
        );
        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioSubTapDriftCompensationKey) as *const _ as *const c_void,
            &*NSNumber::initWithBool(NSNumber::alloc(), true) as *const _ as *const c_void,
        );

        dict
    };
    let _taps_list = [tap_inner];
    let taps = unsafe {
        CFArray::new(
            kCFAllocatorDefault,
            _taps_list.as_ptr() as *mut *const c_void,
            _taps_list.len() as _,
            &kCFTypeArrayCallBacks,
        )
        .unwrap()
    };
    unsafe {
        let dict = CFMutableDictionary::new(
            kCFAllocatorDefault,
            5,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
        .unwrap();

        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioAggregateDeviceNameKey) as *const _ as *const c_void,
            &*CFString::from_str(agg_name) as *const _ as *const c_void,
        );
        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioAggregateDeviceUIDKey) as *const _ as *const c_void,
            &*CFString::from_str(agg_uid) as *const _ as *const c_void,
        );
        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioAggregateDeviceTapListKey) as *const _ as *const c_void,
            &*taps as *const _ as *const c_void,
        );
        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioAggregateDeviceTapAutoStartKey) as *const _ as *const c_void,
            &*NSNumber::initWithBool(NSNumber::alloc(), true) as *const _ as *const c_void,
        );
        CFMutableDictionary::set_value(
            Some(dict.as_ref()),
            &*to_cfstring(kAudioEndPointDeviceIsPrivateKey) as *const _ as *const c_void,
            &*NSNumber::initWithBool(NSNumber::alloc(), true) as *const _ as *const c_void,
        );

        CFRetained::cast_unchecked::<CFDictionary>(dict)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::traits::DeviceTrait;

    thread_local! {
        pub(super) static HIDE_PROCESS_TAP_API: Cell<bool> = const { Cell::new(false) };
    }

    fn macos_version() -> (u32, u32) {
        let mut buffer = [0u8; 32];
        let mut size = buffer.len();
        // SAFETY: `buffer` holds `size` bytes, and the name is NUL-terminated.
        let status = unsafe {
            libc::sysctlbyname(
                c"kern.osproductversion".as_ptr(),
                buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        assert_eq!(status, 0, "kern.osproductversion is unreadable");
        let version = CStr::from_bytes_until_nul(&buffer)
            .unwrap()
            .to_str()
            .unwrap();
        let mut parts = version.split('.').map(|part| part.parse::<u32>().unwrap());
        (parts.next().unwrap(), parts.next().unwrap_or(0))
    }

    fn assert_requires_macos_14_2(err: Error) {
        assert_eq!(err.kind(), ErrorKind::UnsupportedOperation);
        assert!(err.to_string().contains("macOS 14.2"), "{err}");
    }

    #[test]
    fn process_tap_api_loads_exactly_from_macos_14_2() {
        assert_eq!(ProcessTapApi::load().is_ok(), macos_version() >= (14, 2));
    }

    #[test]
    fn missing_process_tap_api_is_unsupported() {
        let err = ProcessTapApi::load_with(|_| None).err().unwrap();
        assert_eq!(err.kind(), ErrorKind::UnsupportedOperation);
    }

    #[test]
    fn partially_missing_process_tap_api_is_unsupported() {
        let err = ProcessTapApi::load_with(|name| {
            (name == c"AudioHardwareCreateProcessTap").then(NonNull::dangling)
        })
        .err()
        .unwrap();
        assert_eq!(err.kind(), ErrorKind::UnsupportedOperation);
        assert!(
            err.to_string().contains("AudioHardwareDestroyProcessTap"),
            "{err}"
        );
    }

    #[test]
    fn loopback_capabilities_follow_the_process_tap_api() {
        let Some(device) = super::super::default_output_device() else {
            return;
        };
        HIDE_PROCESS_TAP_API.set(true);
        assert!(!device.supports_loopback());
        assert_requires_macos_14_2(device.supported_loopback_configs().err().unwrap());
        assert_requires_macos_14_2(device.default_loopback_config().err().unwrap());
        HIDE_PROCESS_TAP_API.set(false);
        assert_eq!(
            device.supports_loopback(),
            device.supports_output() && ProcessTapApi::load().is_ok()
        );
    }

    #[test]
    fn loopback_stream_is_refused_before_the_device_is_configured() {
        let Some(device) = super::super::default_output_device() else {
            return;
        };
        if device
            .supported_input_configs()
            .is_ok_and(|mut configs| configs.next().is_some())
        {
            return;
        }
        let unsupported_rate = 1;
        let Ok(mut ranges) = device.supported_output_configs() else {
            return;
        };
        if ranges.any(|range| {
            (range.min_sample_rate()..=range.max_sample_rate()).contains(&unsupported_rate)
        }) {
            return;
        }
        let Ok(config) = device.default_output_config() else {
            return;
        };
        HIDE_PROCESS_TAP_API.set(true);
        let result = device.build_loopback_stream_raw(
            crate::StreamConfig {
                sample_rate: unsupported_rate,
                ..config.config()
            },
            config.sample_format(),
            |_, _| {},
            |_| {},
            None,
        );
        HIDE_PROCESS_TAP_API.set(false);
        assert_requires_macos_14_2(result.err().unwrap());
    }

    #[test]
    fn unknown_symbol_is_not_found() {
        assert!(lookup_symbol(c"cpal_no_such_symbol").is_none());
    }
}
