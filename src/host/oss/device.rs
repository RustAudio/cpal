//! OSS device enumeration via raw text parsing of /dev/sndstat.

use std::{
    fmt,
    fmt::Display,
    fs::File,
    io,
    os::fd::AsRawFd,
    sync::{Arc, atomic::Ordering},
    vec,
};

use crate::{
    CallbackInfo, Data, DeviceDescription, DeviceDescriptionBuilder, DeviceDirection,
    DuplexCallbackInfo, DuplexStreamConfig, Error, ErrorKind, SampleFormat, StreamConfig,
    SupportedStreamConfig,
    duplex::validate_duplex_config,
    host::oss::stream,
    iter::{SupportedInputConfigs, SupportedLoopbackConfigs, SupportedOutputConfigs},
    traits::DeviceTrait,
    validate_stream_config,
};

use super::{
    DEFAULT_DSP_PATH, DEFAULT_MIXER_PATH, default, error_from_io,
    probe::{Mode, blocking_open_dsp, open_dsp, probe_configs},
    stream::Control,
    syscall::{self, OssSysInfo, SNDCTL_SYSINFO, ioctl_int, ioctl_ptr},
};

#[derive(Clone, Debug, Hash)]
pub struct Device {
    /// The full path to the device node to open (e.g. "/dev/dsp0" or "/dev/dsp")
    pub(super) path: String,
    /// Human-readable name from sndstat, (e.g. "Intel 82801I (ICH9) High Definition Audio Controller")
    pub(super) desc: Option<String>, // [TODO]: Maybe not Option?
    pub(super) direction: DeviceDirection,
}

impl Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Falls back to the path if the description is not available, which should never happen in practice.
        write!(
            f,
            "{}",
            self.description()
                .map(|d| d.name().to_string())
                .unwrap_or(self.path.clone())
        )
    }
}

impl PartialEq for Device {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
    }
}

impl Eq for Device {}

fn get_device_name(path: &str) -> Result<String, Error> {
    let fd = open_dsp(path, Mode::Read).map_err(|e| {
        Error::with_message(
            ErrorKind::DeviceNotAvailable,
            format!("Failed to open device {path} for info: {e}"),
        )
    })?;

    let mut audio_info = syscall::OssAudioInfo::current_fd();
    if let Err(e) = syscall::ioctl_ptr(&fd, syscall::SNDCTL_AUDIOINFO, &mut audio_info) {
        return Err(Error::with_message(
            ErrorKind::DeviceNotAvailable,
            format!("Failed to query device {path} for info: {e}"),
        ));
    };

    audio_info.name().ok_or_else(|| {
        Error::with_message(
            ErrorKind::DeviceNotAvailable,
            format!("Device {path} reported no name"),
        )
    })
}

impl DeviceTrait for Device {
    type SupportedInputConfigs = SupportedInputConfigs;
    type SupportedOutputConfigs = SupportedOutputConfigs;
    type SupportedLoopbackConfigs = SupportedLoopbackConfigs;
    type Stream = super::Stream;

    fn description(&self) -> Result<DeviceDescription, Error> {
        // infallible, in this order:
        // audioinfo name
        // desc from sndstat
        // path
        let name = get_device_name(&self.path)
            .unwrap_or_else(|_| self.desc.clone().unwrap_or_else(|| self.path.clone()));

        let builder = DeviceDescriptionBuilder::new(name)
            .address(&self.path)
            .direction(self.direction);
        // .extended(lines); extra lines from /dev/sndstat

        Ok(builder.build())
    }

    fn id(&self) -> Result<crate::DeviceId, Error> {
        // FreeBSD has no persistent device IDs unfortunately.
        // They simply leave the OSS spec for handle empty.
        Ok(crate::DeviceId::new(
            crate::HostId::Oss,
            get_device_name(&self.path)?,
        ))
    }

    fn supports_input(&self) -> bool {
        matches!(
            self.direction,
            DeviceDirection::Input | DeviceDirection::Duplex
        )
    }

    fn supports_output(&self) -> bool {
        matches!(
            self.direction,
            DeviceDirection::Output | DeviceDirection::Duplex
        )
    }

    /// Whether or whether not the driver reports true native duplex for this device.
    /// Any failure to open or query means returns false.
    fn supports_duplex(&self) -> bool {
        let Ok(fd) = open_dsp(&self.path, Mode::ReadWrite) else {
            return false;
        };
        let Ok(caps) = ioctl_int(&fd, syscall::SNDCTL_DSP_GETCAPS, 0) else {
            return false;
        };
        caps & syscall::PCM_CAP_DUPLEX != 0
    }

    fn supported_input_configs(&self) -> Result<Self::SupportedInputConfigs, Error> {
        if self.supports_input() {
            match probe_configs(&self.path, Mode::Read) {
                Ok(ranges) => Ok(ranges.into_iter()),
                Err(e) => Err(error_from_io(e)),
            }
        } else {
            Err(Error::new(ErrorKind::UnsupportedOperation))
        }
    }

    fn supported_output_configs(&self) -> Result<Self::SupportedOutputConfigs, Error> {
        if self.supports_output() {
            match probe_configs(&self.path, Mode::Write) {
                Ok(ranges) => Ok(ranges.into_iter()),
                Err(e) => Err(error_from_io(e)),
            }
        } else {
            Err(Error::new(ErrorKind::UnsupportedOperation))
        }
    }

    // OSS doesn't really have a concept of default stream formats, so we sort all supported ones
    // with `SupportedStreamConfigRange::cmp_default_heuristics`.
    fn default_input_config(&self) -> Result<SupportedStreamConfig, Error> {
        if self.supports_input() {
            self.supported_input_configs()?
                .max_by(|a, b| a.cmp_default_heuristics(b))
                .map(|f| {
                    f.try_with_standard_sample_rate()
                        .unwrap_or_else(|| f.with_max_sample_rate())
                })
                .ok_or(Error::new(ErrorKind::UnsupportedConfig))
        } else {
            Err(Error::new(ErrorKind::UnsupportedOperation))
        }
    }

    // OSS doesn't really have a concept of default stream formats, so we sort all supported ones
    // with `SupportedStreamConfigRange::cmp_default_heuristics`.
    fn default_output_config(&self) -> Result<SupportedStreamConfig, Error> {
        if self.supports_output() {
            self.supported_output_configs()?
                .max_by(|a, b| a.cmp_default_heuristics(b))
                .map(|f| {
                    f.try_with_standard_sample_rate()
                        .unwrap_or_else(|| f.with_max_sample_rate())
                })
                .ok_or(Error::new(ErrorKind::UnsupportedConfig))
        } else {
            Err(Error::new(ErrorKind::UnsupportedOperation))
        }
    }

    // Leaving this here as a reminder for me to look into this,
    // havent read through the default fn in DeviceTrait, but I
    // doubt it will work properly due to OSS duplex limitations
    // fn default_duplex_config(&self) -> Result<DuplexStreamConfig, Error> {
    //     Err(Error::from(ErrorKind::HostUnavailable))
    // }

    fn build_input_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        timeout: Option<std::time::Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        validate_stream_config(&config)?;
        let initial_default_unit = if self.path == DEFAULT_DSP_PATH {
            default::start_monitor()?;
            Some(default::DEFAULT_UNIT.load(Ordering::Acquire))
        } else {
            None
        };

        // Open and configure first, before dispatching to the worker thread, so errors can be returned here
        let fd = blocking_open_dsp(&self.path, Mode::Read, timeout)?;
        let (period_bytes, buf_size) = stream::configure(&fd, &config, sample_format, true)?;

        let control = Arc::new(Control::new(buf_size));
        let fd_id = fd.as_raw_fd();
        control.set_fd(fd_id);
        let _ = syscall::ioctl_int_fd(fd_id, syscall::SNDCTL_DSP_SETTRIGGER, 0);
        let worker_ctl = control.clone();

        let worker = std::thread::Builder::new()
            .name("cpal_oss_in".into())
            .spawn(move || {
                stream::input_loop(
                    fd,
                    worker_ctl,
                    period_bytes,
                    data_callback,
                    error_callback,
                    sample_format,
                    config,
                    initial_default_unit,
                );
            })
            .map_err(|e| {
                Error::with_message(
                    ErrorKind::ResourceExhausted,
                    format!("Failed to create OSS input worker thread: {e}"),
                )
            })?;

        Ok(super::Stream {
            control,
            worker: Some(worker),
            direction: Mode::Read,
        })
    }

    fn build_output_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        timeout: Option<std::time::Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&mut Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        validate_stream_config(&config)?;
        let initial_default_unit = if self.path == DEFAULT_DSP_PATH {
            default::start_monitor()?;
            Some(default::DEFAULT_UNIT.load(Ordering::Acquire))
        } else {
            None
        };

        // Open and configure first, before dispatching to the worker thread, so errors can be returned here
        let fd = blocking_open_dsp(&self.path, Mode::Write, timeout)?;
        let (period_bytes, buf_size) = stream::configure(&fd, &config, sample_format, false)?;

        let control = Arc::new(Control::new(buf_size));
        let fd_id = fd.as_raw_fd();
        control.set_fd(fd_id);
        let _ = syscall::ioctl_int_fd(fd_id, syscall::SNDCTL_DSP_SETTRIGGER, 0);
        let worker_ctl = control.clone();

        let worker = std::thread::Builder::new()
            .name("cpal_oss_out".into())
            .spawn(move || {
                stream::output_loop(
                    fd,
                    worker_ctl,
                    period_bytes,
                    data_callback,
                    error_callback,
                    sample_format,
                    config,
                    initial_default_unit,
                );
            })
            .map_err(|e| {
                Error::with_message(
                    ErrorKind::ResourceExhausted,
                    format!("Failed to create OSS output worker thread: {e}"),
                )
            })?;

        Ok(super::Stream {
            control,
            worker: Some(worker),
            direction: Mode::Write,
        })
    }

    // [NOTE]: OSS duplex streams must have the same input and output sample format,
    // this is a limitation of the host itself.
    fn build_duplex_stream_raw<D, E>(
        &self,
        config: DuplexStreamConfig,
        input_sample_format: SampleFormat,
        output_sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        timeout: Option<std::time::Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&Data, &mut Data, &DuplexCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        validate_duplex_config(&config)?;
        let sample_format = if input_sample_format == output_sample_format {
            input_sample_format
        } else {
            return Err(Error::with_message(
                ErrorKind::UnsupportedConfig,
                "OSS duplex must share the same sample format between input and output",
            ));
        };

        // Open and configure first, before dispatching to the worker thread, so errors can be returned here
        let fd = blocking_open_dsp(&self.path, Mode::ReadWrite, timeout)?;
        // [RESEARCH] Should these be allowed to differ?
        let (in_period_bytes, out_period_bytes, buf_size) =
            stream::configure_duplex(&fd, &config, sample_format)?;

        let control = Arc::new(Control::new(buf_size));
        let fd_id = fd.as_raw_fd();
        control.set_fd(fd_id);
        let _ = syscall::ioctl_int_fd(fd_id, syscall::SNDCTL_DSP_SETTRIGGER, 0);
        let worker_ctl = control.clone();

        let worker = std::thread::Builder::new()
            .name("cpal_oss_dup".into())
            .spawn(move || {
                stream::duplex_loop(
                    fd,
                    worker_ctl,
                    in_period_bytes,
                    out_period_bytes,
                    data_callback,
                    error_callback,
                    sample_format,
                    config,
                );
            })
            .map_err(|e| {
                Error::with_message(
                    ErrorKind::ResourceExhausted,
                    format!("Failed to create OSS duplex worker thread: {e}"),
                )
            })?;

        Ok(super::Stream {
            control,
            worker: Some(worker),
            direction: Mode::ReadWrite,
        })
    }
}

/// Return the default device.
/// If the /dev/dsp virtual node is available, always return that,
/// otherwise fallback to the first device, otherwise, None.
pub fn default_device() -> Option<Device> {
    if std::path::Path::new(DEFAULT_DSP_PATH).exists() {
        Some(Device {
            path: DEFAULT_DSP_PATH.to_owned(),
            desc: Some("Default Audio Device".to_owned()),
            direction: detect_direction(DEFAULT_DSP_PATH),
        })
    } else {
        // [todo] enumerate devices and return the first one, if any
        None
    }
}

/// **Note**: This could fail when the device is busy, which is suboptimal.
///
/// The alternative is a full `AudioInfo` parsing, which also raises the minimum
/// version floor to the latest.
///
/// this also isn't very idiomatic or cheap
fn detect_direction(path: &str) -> DeviceDirection {
    match (open_dsp(path, Mode::Read), open_dsp(path, Mode::Write)) {
        (Ok(_), Ok(_)) => DeviceDirection::Duplex,
        (Ok(_), Err(_)) => DeviceDirection::Input,
        (Err(_), Ok(_)) => DeviceDirection::Output,
        _ => DeviceDirection::Unknown,
    }
}

pub struct Devices {
    inner: vec::IntoIter<Device>,
}

impl Devices {
    /// Calls `SNDCTL_SYSINFO` to get the number of devices, then calls `SNDCTL_AUDIOINFO` for each device to get its name and direction.
    ///
    /// There is a chocie of files to open this on, /dev/mixer seems the best, as it is cheap to call (calling an ioctl on /dev/dsp opens
    /// the device, whereas /dev/mixer is simply a control node), and it is always present when there is atleast one soundcard present.
    pub fn new() -> Result<Self, Error> {
        // these unfortunately can be sparsely populated, but it is very unlikely, and not be much
        let max_dev_unit = device_count()?;

        if max_dev_unit <= 0 {
            return Err(Error::with_message(
                ErrorKind::BackendError,
                "OssSysInfo reported a bogus device count",
            ));
        }

        let devices: Vec<Device> = (0..max_dev_unit)
            .filter_map(|unit| {
                let path = format!("/dev/dsp{unit}");
                if std::path::Path::new(&path).exists() {
                    let desc = get_device_name(&path).ok();
                    let direction = detect_direction(&path);
                    Some(Device {
                        path,
                        desc,
                        direction,
                    })
                } else {
                    None
                }
            })
            .collect();

        Ok(Self {
            inner: devices.into_iter(),
        })
    }
}

impl Iterator for Devices {
    type Item = Device;

    fn next(&mut self) -> Option<Device> {
        self.inner.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

pub fn device_count() -> Result<i32, Error> {
    let f = match File::open(DEFAULT_MIXER_PATH) {
        Ok(f) => f,
        Err(e) => {
            if e.kind() == io::ErrorKind::NotFound {
                return Ok(0);
            }

            if e.kind() == io::ErrorKind::PermissionDenied {
                return Err(Error::new(ErrorKind::PermissionDenied));
            }

            return Err(error_from_io(e)); // catchall, could have odd results, but should be rare
        }
    };

    let mut info: OssSysInfo = unsafe { std::mem::zeroed() };
    let r = ioctl_ptr(&f, SNDCTL_SYSINFO, &mut info);

    match r {
        Ok(_) => Ok(info.numaudios),
        Err(e) => {
            if e.kind() == io::ErrorKind::PermissionDenied {
                return Err(Error::new(ErrorKind::PermissionDenied));
            } // I don't think this can happen
            return Err(error_from_io(e));
        }
    }
}
