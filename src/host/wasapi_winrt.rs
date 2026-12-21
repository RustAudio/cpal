use self::device::default_id;
use self::device::Kind::Specific;
use self::processing::{FnNewProcessor, FnProcess, make_spawn_error, thread_name};
use self::utils::*;
use crate::ErrorKind::{BackendError, ResourceExhausted, UnsupportedOperation};
use crate::iter::{SupportedSimplexConfigs, SupportedDuplexConfigs};
use crate::traits::*;
use crate::*;
use std::borrow::Cow;
use std::{
    fmt::{self, Debug, Display},
    hash::Hash,
    time::Duration,
    sync::Arc,
    thread,
    vec,
};
use itertools::Itertools;
use parking_lot::Mutex;
use tap::Pipe;
use wasapi::{
    AudioClient, AudioClock, CapabilityProbe, DeviceEnumerator, Direction, StreamMode,
};
use windows::Devices::Enumeration::DeviceInformation;
use windows_core::HSTRING;

#[cfg(feature = "realtime")]
use super::boost_current_thread_priority;

mod processing;
mod device;
mod utils;

pub struct Host;

impl Host {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "required by the `impl_platform_host` macro"
    )]
    pub const fn new() -> Result<Self, CpalError> {
        Ok(Self)
    }

    fn default_device<const INPUT: bool>(&self) -> Option<Device> {
        if device::current_default_id::<INPUT>().ok()?.is_empty() {
            return None;
        }
        Device {
            kind: device::Kind::Default,
            direction: device::direction::<INPUT>()
        }
        .pipe(Some)
    }
}

impl HostTrait for Host {
    type Devices = vec::IntoIter<Device>;
    type Device = Device;

    fn is_available() -> bool {
        true
    }

    fn devices(&self) -> Result<Self::Devices, CpalError> {
        device::all()?
            .into_iter()
            .pipe(Ok)
    }

    fn default_input_device(&self) -> Option<Self::Device> {
        self.default_device::<true>()
    }

    fn default_output_device(&self) -> Option<Self::Device> {
        self.default_device::<false>()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    kind: device::Kind,
    direction: Direction,
}

impl Hash for Device {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.kind.hash(state);
        std::mem::discriminant(&self.direction).hash(state);
    }
}

impl Display for Device {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            device::Kind::Default => {
                let is_input = self.direction == Direction::Capture;
                let prefix   = if is_input { "In" } else { "Out" };
                write!(formatter, "Default {prefix}put (auto-routed)")
            },
            device::Kind::Specific(ref info) => {
                match info.Name() {
                    Ok(hstring) => Display::fmt(&hstring, formatter),
                    Err(error) => {
                        Display::fmt("(name lookup failed - ", formatter)?;
                        Display::fmt(&error, formatter)?;
                        Display::fmt(")", formatter)
                    }
                }
            }
        }
    }
}

impl Device {
    fn info(&self) -> Result<Cow<'_, DeviceInformation>, WindowsError> {
        if let Specific(ref info) = self.kind {
            return Cow::Borrowed(info).pipe(Ok);
        }

        match self.direction {
            Direction::Render  => device::current_default_info::<true >(),
            Direction::Capture => device::current_default_info::<false>()
        }
        .map(Cow::Owned)
    }

    fn native_id(&self) -> Result<HSTRING, WindowsError> {
        match self.kind {
            device::Kind::Default            => default_id(self.direction),
            device::Kind::Specific(ref info) => info.Id()
        }
    }

    fn activate(&self, timeout: Option<Duration>) -> Result<AudioClient, WindowsError> {
        self.native_id()
            .and_then(|id| activate_audio_interface(&id, timeout))
            .map(|client| AudioClient::from_iaudioclient(client, self.direction))
    }

    fn validate_direction<const INPUT: bool>(&self) -> Result<(), CpalError> {
        if self.direction == Direction::Capture && !INPUT {
            return CpalError::with_message(UnsupportedOperation, "cannot render on a capture device").pipe(Err);
        }

        Ok(())
    }

    fn default_config<const INPUT: bool>(&self) -> Result<SupportedStreamConfig, CpalError> {
        self.validate_direction::<INPUT>()?;

        self.activate(None)?
            .get_mixformat()?
            .try_into()
    }

    fn supported_configs<const INPUT: bool>(&self) -> Result<SupportedSimplexConfigs, CpalError> {
        self.validate_direction::<INPUT>()?;

        self.info()?
            .Id()?
            .to_string_lossy()
            .split('#')
            .nth(2)
            .ok_or(CpalError::with_message(BackendError, "malformed device id encountered"))?
            .pipe(|id| DeviceEnumerator::new()?.get_device(id))?
            .pipe_ref(CapabilityProbe::new)?
            .supported_formats_all_rates()
            .into_iter()
            .filter_map(|waveformat| SupportedStreamConfig::try_from(waveformat).ok()) // conversion fails for formats which cpal cannot represent
            .map(|config| {
                let format = config.sample_format();
                let channels = config.channels();
                let rate = config.sample_rate();

                ((format, channels), rate)
            })
            .into_group_map()
            .into_iter()
            .map(|((sample_format, channels), rates)|
                SupportedStreamConfigRange {
                    channels,
                    min_sample_rate: rates.iter().copied().min().unwrap(),
                    max_sample_rate: rates.iter().copied().max().unwrap(),
                    buffer_size: SupportedBufferSize::default(),
                    sample_format,
                }
            )
            .collect::<Vec<_>>()
            .into_iter()
            .pipe(Ok)
    }

    #[expect(clippy::too_many_arguments, reason = "the 2 fn pointers could be replaced with generics once unique function ZSTs are stabilized")]
    fn build_stream_inner<Processor, DataCallback, ErrorCallback, const INPUT: bool, const LOOPBACK: bool>(
        &self,
        config       : StreamConfig,
        sample_format: SampleFormat,
        mut data_cb  : DataCallback,
        error_cb     : ErrorCallback,
        timeout      : Option<Duration>,
        fn_new_proc  : FnNewProcessor<Processor>,
        fn_process   : FnProcess<Processor, DataCallback>
    ) -> Result<Stream, CpalError>
    where
        Processor    : 'static,
        DataCallback : Send + 'static,
        ErrorCallback: FnMut(Error) + Send + 'static
    {
        let requested_direction = device::direction::<INPUT>();

        let direction_matches = requested_direction == self.direction;
        if direction_matches == LOOPBACK {
            return Err(Error::with_message(UnsupportedOperation, "This device does not support the requested stream type"));
        }

        let mut audio_client = self.activate(timeout)?;

        let waveformat = create_waveformat(config, sample_format)?;

        audio_client.initialize_client(
            &waveformat,
            requested_direction,
            StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 }, // https://github.com/HEnquist/wasapi-rs/issues/105
            None
        )?;

        let processor     = audio_client.pipe_ref(fn_new_proc)?.pipe(SendSync);
        let audio_client  = audio_client                       .pipe(SendSync).pipe(Arc::new);
        let audio_clock   = audio_client.get_audioclock()?     .pipe(SendSync).pipe(Arc::new);
        let buffer_event  = audio_client.set_get_eventhandle()?.pipe(SendSync);
        let total_frames  = audio_client.get_buffer_size()?;
        let sample_count  = total_frames as usize * config.channels as usize;
        let mut scratch   = ScratchBuffer::new(sample_count, sample_format);
        let stream_state  = WaitableStreamState::new()?     .pipe(Arc::new);
        let safe_err_cb   = ThreadSafeErrorCb::new(error_cb).pipe(Arc::new);
        let safe_err_cb2  = Arc::clone(&safe_err_cb);
        let audio_client2 = Arc::clone(&audio_client);
        let stream_state2 = Arc::clone(&stream_state);

        let monitor = match self.kind {
            device::Kind::Default     => Some(DefaultDeviceMonitor::<INPUT>::new(safe_err_cb2)?),
            device::Kind::Specific(_) => None
        };

        thread::Builder::new()
            .name(thread_name::<INPUT>().into())
            .spawn(move || {
                let _monitor = monitor; // RAII guard

                #[cfg(feature = "realtime")]
                let _rt_guard = boost_current_thread_priority(0, config.sample_rate) // these parameters are unused on windows
                    .map_err(|error| safe_err_cb.invoke(error));

                _ = processing::run_loop(
                    &buffer_event,
                    &audio_client2,
                    &processor,
                    &stream_state2,
                    &mut scratch,
                    &mut data_cb,
                    fn_process,
                    sample_format,
                    config.channels as _,
                )
                .map_err(|error| safe_err_cb.invoke(error));
            })
            .map_err(make_spawn_error)?;

        StreamInner {
            total_frames,
            audio_client,
            audio_clock,
            stream_state,
            last_hns: u64::MIN,
        }
        .pipe(Stream::from)
        .pipe(Ok)
    }
}

impl DeviceTrait for Device {
    type SupportedSimplexConfigs = SupportedSimplexConfigs;
    type SupportedDuplexConfigs  = SupportedDuplexConfigs;
    type Stream = Stream;

    fn description(&self) -> Result<DeviceDescription, CpalError> {
        let info = self.info()?;
        let name = info.Name()?.to_string_lossy();
        
        let mut builder = DeviceDescriptionBuilder
            ::new(name.clone())
            .driver(name)
            .direction(self.direction.into());
        
        if let Ok(props) = info.Properties() {
            let reader = device::PropertyReader(props);
            if let Ok((device_type, interface_type)) = reader.types() {
                builder = builder
                    .device_type(device_type)
                    .interface_type(interface_type)
            }

            if let Ok(Some(physical_location)) = reader.physical_location() {
                builder = builder.address(physical_location);
            }
        }

        Ok(builder.build())
    }

    fn id(&self) -> Result<DeviceId, CpalError> {
        self.info()?
            .Id()?
            .to_string_lossy()
            .into_boxed_str()
            .pipe(|id| DeviceId(HostId::WasapiWinrt, id))
            .pipe(Ok)
    }

    fn host(&self) -> crate::platform::HostId {
        crate::platform::HostId::WasapiWinrt
    }

    fn supports_input(&self) -> bool {
        self.direction == Direction::Capture
    }

    fn supports_output(&self) -> bool {
        self.direction == Direction::Render
    }

    fn supports_loopback(&self) -> bool {
        self.supports_output()
    }

    fn supported_input_configs(&self) -> Result<Self::SupportedSimplexConfigs, CpalError> {
        self.supported_configs::<true>()
    }

    fn supported_output_configs(&self) -> Result<Self::SupportedSimplexConfigs, CpalError> {
        self.supported_configs::<false>()
    }

    fn supported_loopback_configs(&self) -> Result<Self::SupportedSimplexConfigs, CpalError> {
        self.supported_output_configs()
    }

    fn default_input_config(&self) -> Result<SupportedStreamConfig, CpalError> {
        self.default_config::<true>()
    }

    fn default_output_config(&self) -> Result<SupportedStreamConfig, CpalError> {
        self.default_config::<false>()
    }

    fn default_loopback_config(&self) -> Result<SupportedStreamConfig, Error> {
        self.default_output_config()
    }

    fn build_input_stream_raw<DataCallback, ErrorCallback>(
        &self,
        config  : StreamConfig,
        format  : SampleFormat,
        data_cb : DataCallback,
        error_cb: ErrorCallback,
        timeout : Option<Duration>,
    ) -> Result<Self::Stream, CpalError>
    where
        DataCallback : FnMut(&Data, &CallbackInfo) + Send + 'static,
        ErrorCallback: FnMut(CpalError) + Send + 'static
    {
        self.build_stream_inner::<_, _, _, true, false>(
            config,
            format,
            data_cb,
            error_cb,
            timeout,
            AudioClient::get_audiocaptureclient,
            processing::capture
        )
    }

    fn build_output_stream_raw<DataCallback, ErrorCallback>(
        &self,
        config: StreamConfig,
        format: SampleFormat,
        data_cb: DataCallback,
        error_cb: ErrorCallback,
        timeout : Option<Duration>,
    ) -> Result<Self::Stream, CpalError>
    where
        DataCallback: FnMut(&mut Data, &CallbackInfo) + Send + 'static,
        ErrorCallback: FnMut(CpalError) + Send + 'static,
    {
        self.build_stream_inner::<_, _, _, false, false>(
            config,
            format,
            data_cb,
            error_cb,
            timeout,
            AudioClient::get_audiorenderclient,
            processing::render
        )
    }

    fn build_loopback_stream_raw<DataCallback, ErrorCallback>(
        &self,
        config  : StreamConfig,
        format  : SampleFormat,
        data_cb : DataCallback,
        error_cb: ErrorCallback,
        timeout : Option<Duration>,
    ) -> Result<Self::Stream, CpalError>
    where
        DataCallback : FnMut(&Data, &CallbackInfo) + Send + 'static,
        ErrorCallback: FnMut(CpalError) + Send + 'static
    {
        self.build_stream_inner::<_, _, _, true, true>(
            config,
            format,
            data_cb,
            error_cb,
            timeout,
            AudioClient::get_audiocaptureclient,
            processing::capture
        )
    }
}

#[derive(Debug)]
pub struct Stream(Mutex<StreamInner>);

impl From<StreamInner> for Stream {
    fn from(value: StreamInner) -> Self {
        value
            .pipe(Mutex::new)
            .pipe(Self)
    }
}
impl StreamTrait for Stream {
    fn start(&self) -> Result<(), CpalError> {
        self.0.lock().start()
    }

    fn pause(&self) -> Result<(), CpalError> {
        self.0.lock().pause()
    }

    fn stop(&self, timeout: Option<Duration>) -> Result<(), CpalError> {
        self.0.lock().stop(timeout)
    }

    fn buffer_size(&self) -> Result<FrameCount, CpalError> {
        self.0.lock().buffer_size()
    }

    fn now(&self) -> StreamInstant {
        self.0.lock().now()
    }
}

#[derive(Debug)]
struct StreamInner {
    total_frames : u32,
    audio_client : Arc<SendSync<AudioClient>>,
    audio_clock  : Arc<SendSync<AudioClock>>,
    stream_state : Arc<WaitableStreamState>,
    last_hns     : u64
}

unsafe impl Send for StreamInner {}

impl StreamInner {
    pub fn start(&mut self) -> Result<(), CpalError> {
        if self.stream_state.get() == StreamState::Halted {
            self.audio_client.start_stream()?;
        }

        self.stream_state.set(StreamState::Running, true)?;

        Ok(())
    }

    pub fn pause(&mut self) -> Result<(), CpalError> {
        if self.stream_state.get() != StreamState::Halted {
            self.audio_client.stop_stream()?;
        }

        self.stream_state.set(StreamState::Halted, true)?;

        Ok(())
    }

    pub fn stop(&mut self, timeout: Option<Duration>) -> Result<(), CpalError> {
        if self.stream_state.get() == StreamState::Halted {
            return Ok(());
        }

        self.stream_state.set(StreamState::Draining, false)?;

        let wait_success = self
            .stream_state
            .event()
            .wait_single(timeout)?;

        self.audio_client.stop_stream()?;
        self.audio_client.reset_stream()?;

        // FIXME: use `bool::ok_or()` once MSRV has risen to 1.98
        if !wait_success {
            return Err(CpalError::with_message(ResourceExhausted, "timeout expired"))
        }

        Ok(())
    }

    pub fn buffer_size(&self) -> Result<FrameCount, CpalError> {
        // For regular shared mode streams, WASAPI defaults to a periodicity of 10ms.
        // This is an undocumented implementation detail that may even change in the middle of the stream,
        // e.g. when overridden by another client via `IAudioClient3::InitializeSharedAudioStream`.
        // But that's ok, because this function is explicitly documented to only be an estimate, not a guarantee.
        let sample_rate = self.audio_clock.get_frequency()?;
        let period      = (sample_rate / 100) as u32;
        
        let current_padding    = self.audio_client.get_current_padding()?;
        let next_cycle_padding = current_padding.saturating_sub(period); // in case we're about to xrun
        
        Ok(self.total_frames - next_cycle_padding)
    }

    pub fn now(&mut self) -> StreamInstant {
        self.last_hns = self
            .audio_clock
            .get_position()
            .map_or(u64::MIN, |(_pos, hns)| hns)
            .max(self.last_hns);

        StreamInstant::from_nanos(self.last_hns * 100)
    }
}

impl Drop for StreamInner {
    fn drop(&mut self) {
        _ = self.stream_state.set(StreamState::Exit, false);
    }
}