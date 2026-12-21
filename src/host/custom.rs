//! Custom host backend.
//!
//! Allows user-defined host implementations with the `custom` feature.
//! See `examples/custom.rs` for usage.

use core::time::Duration;
use std::fmt;

use crate::{
    CallbackInfo, Data, DeviceDescription, DeviceId, DuplexCallbackInfo, DuplexStreamConfig, Error,
    ErrorKind, FrameCount, SampleFormat, StreamConfig, StreamInstant,
    SupportedDuplexStreamConfigRange, SupportedStreamConfig, SupportedStreamConfigRange,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

/// A host that can be used to write custom [`HostTrait`] implementations.
///
/// # Usage
///
/// A [`CustomHost`](Host) can be used on its own, but most crates that depend on `cpal` use a [`cpal::Host`](crate::Host) instead.
/// You can turn a `CustomHost` into a `Host` fairly easily:
///
/// ```ignore
/// let custom = cpal::platform::CustomHost::from_host(/* ... */);
/// let host = cpal::Host::from(custom);
/// ```
///
/// Custom hosts are marked as unavailable and will not appear in [`cpal::available_hosts`](crate::available_hosts).
pub struct Host(Box<dyn HostErased>);

impl Host {
    // this only exists for impl_platform_host, which requires it
    pub(crate) fn new() -> Result<Self, Error> {
        Err(Error::new(ErrorKind::HostUnavailable))
    }

    /// Construct a custom host from an arbitrary [`HostTrait`] implementation.
    pub fn from_host<T>(host: T) -> Self
    where
        T: HostTrait + Send + Sync + 'static,
        T::Device: Clone,
        <T::Device as DeviceTrait>::SupportedSimplexConfigs: Clone,
        <T::Device as DeviceTrait>::SupportedDuplexConfigs: Clone,
    {
        Self(Box::new(host))
    }
}

/// A device that can be used to write custom [`DeviceTrait`] implementations.
///
/// # Usage
///
/// A [`CustomDevice`](Device) can be used on its own, but most crates that depend on `cpal` use a [`cpal::Device`](crate::Device) instead.
/// You can turn a `Device` into a `Device` fairly easily:
///
/// ```ignore
/// let custom = cpal::platform::CustomDevice::from_device(/* ... */);
/// let device = cpal::Device::from(custom);
/// ```
///
/// `rodio`, for example, lets you build an `OutputStream` with a [`cpal::Device`](crate::Device):
/// ```ignore
/// let custom = cpal::platform::CustomDevice::from_device(/* ... */);
/// let device = cpal::Device::from(custom);
///
/// let stream_builder = rodio::OutputStreamBuilder::from_device(device).expect("failed to build stream");
/// ```
pub struct Device(Box<dyn DeviceErased>);

impl Device {
    /// Construct a custom device from an arbitrary [`DeviceTrait`] implementation.
    pub fn from_device<T>(device: T) -> Self
    where
        T: DeviceTrait + Clone + 'static,
        T::SupportedSimplexConfigs: Clone,
        T::SupportedDuplexConfigs: Clone,
    {
        Self(Box::new(device))
    }
}

impl Clone for Device {
    fn clone(&self) -> Self {
        self.0.clone()
    }
}

impl PartialEq for Device {
    fn eq(&self, other: &Self) -> bool {
        DeviceTrait::id(self).ok() == DeviceTrait::id(other).ok()
    }
}

impl Eq for Device {}

impl std::hash::Hash for Device {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        DeviceTrait::id(self).ok().hash(state);
    }
}

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let desc = DeviceTrait::description(self).map_err(|_| fmt::Error)?;
        f.write_str(desc.name())
    }
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Device")
            .field(&DeviceTrait::description(self).map(|d| d.name().to_owned()))
            .finish()
    }
}

/// A stream that can be used with custom [`StreamTrait`] implementations.
pub struct Stream(Box<dyn StreamErased>);

impl Stream {
    /// Construct a custom stream from an arbitrary [`StreamTrait`] implementation.
    pub fn from_stream<T>(stream: T) -> Self
    where
        T: StreamTrait + 'static,
    {
        Self(Box::new(stream))
    }
}

// dyn-compatible versions of DeviceTrait, HostTrait, and StreamTrait
// these only accept/return things via trait objects

type Devices = Box<dyn Iterator<Item = Device>>;
trait HostErased: Send + Sync {
    fn devices(&self) -> Result<Devices, Error>;
    fn default_input_device(&self) -> Option<Device>;
    fn default_output_device(&self) -> Option<Device>;
}

pub struct SupportedSimplexConfigs(Box<dyn SupportedSimplexConfigsErased>);

// A trait for supported configs. This only adds a dyn compatible clone function
// This is required because supported simplex config iterators are `Clone`
trait SupportedSimplexConfigsErased: Iterator<Item = SupportedStreamConfigRange> {
    fn clone(&self) -> SupportedSimplexConfigs;
}

impl<T> SupportedSimplexConfigsErased for T
where
    T: Iterator<Item = SupportedStreamConfigRange> + Clone + 'static,
{
    fn clone(&self) -> SupportedSimplexConfigs {
        SupportedSimplexConfigs(Box::new(Clone::clone(self)))
    }
}

impl Iterator for SupportedSimplexConfigs {
    type Item = SupportedStreamConfigRange;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }
}

impl Clone for SupportedSimplexConfigs {
    fn clone(&self) -> Self {
        self.0.clone()
    }
}

pub struct SupportedDuplexConfigs(Box<dyn SupportedDuplexConfigsErased>);

trait SupportedDuplexConfigsErased: Iterator<Item = SupportedDuplexStreamConfigRange> {
    fn clone(&self) -> SupportedDuplexConfigs;
}

impl<T> SupportedDuplexConfigsErased for T
where
    T: Iterator<Item = SupportedDuplexStreamConfigRange> + Clone + 'static,
{
    fn clone(&self) -> SupportedDuplexConfigs {
        SupportedDuplexConfigs(Box::new(Clone::clone(self)))
    }
}

impl Iterator for SupportedDuplexConfigs {
    type Item = SupportedDuplexStreamConfigRange;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }
}

impl Clone for SupportedDuplexConfigs {
    fn clone(&self) -> Self {
        self.0.clone()
    }
}

type ErrorCallback = Box<dyn FnMut(Error) + Send + 'static>;
type InputCallback = Box<dyn FnMut(&Data, &CallbackInfo) + Send + 'static>;
type OutputCallback = Box<dyn FnMut(&mut Data, &CallbackInfo) + Send + 'static>;
type DuplexCallback = Box<dyn FnMut(&Data, &mut Data, &DuplexCallbackInfo) + Send + 'static>;

trait DeviceErased: Send + Sync {
    fn description(&self) -> Result<DeviceDescription, Error>;
    fn id(&self) -> Result<DeviceId, Error>;
    fn supports_input(&self) -> bool;
    fn supports_output(&self) -> bool;
    fn supports_loopback(&self) -> bool;
    fn supports_duplex(&self) -> bool;
    fn supported_input_configs(&self) -> Result<SupportedSimplexConfigs, Error>;
    fn supported_output_configs(&self) -> Result<SupportedSimplexConfigs, Error>;
    fn supported_loopback_configs(&self) -> Result<SupportedSimplexConfigs, Error>;
    fn supported_duplex_configs(&self) -> Result<SupportedDuplexConfigs, Error>;
    fn default_input_config(&self) -> Result<SupportedStreamConfig, Error>;
    fn default_output_config(&self) -> Result<SupportedStreamConfig, Error>;
    fn default_loopback_config(&self) -> Result<SupportedStreamConfig, Error>;
    fn default_duplex_config(&self) -> Result<DuplexStreamConfig, Error>;
    fn build_input_stream_raw(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: InputCallback,
        error_callback: ErrorCallback,
        timeout: Option<Duration>,
    ) -> Result<Stream, Error>;
    fn build_output_stream_raw(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: OutputCallback,
        error_callback: ErrorCallback,
        timeout: Option<Duration>,
    ) -> Result<Stream, Error>;
    fn build_loopback_stream_raw(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: InputCallback,
        error_callback: ErrorCallback,
        timeout: Option<Duration>,
    ) -> Result<Stream, Error>;
    fn build_duplex_stream_raw(
        &self,
        config: DuplexStreamConfig,
        input_sample_format: SampleFormat,
        output_sample_format: SampleFormat,
        data_callback: DuplexCallback,
        error_callback: ErrorCallback,
        timeout: Option<Duration>,
    ) -> Result<Stream, Error>;
    // Required because `DeviceInner` is clone
    fn clone(&self) -> Device;
}

trait StreamErased: Send + Sync {
    fn start(&self) -> Result<(), Error>;
    fn pause(&self) -> Result<(), Error>;
    fn stop(&self, timeout: Option<Duration>) -> Result<(), Error>;
    fn now(&self) -> StreamInstant;
    fn buffer_size(&self) -> Result<FrameCount, Error>;
}

fn device_to_erased(d: impl DeviceErased + 'static) -> Device {
    Device(Box::new(d))
}

impl<T> HostErased for T
where
    T: HostTrait + Send + Sync,
    T::Devices: 'static,
    T::Device: DeviceErased + 'static,
{
    fn devices(&self) -> Result<Devices, Error> {
        let iter = <T as HostTrait>::devices(self)?;
        let erased = Box::new(iter.map(device_to_erased));
        Ok(erased)
    }

    fn default_input_device(&self) -> Option<Device> {
        <T as HostTrait>::default_input_device(self).map(device_to_erased)
    }

    fn default_output_device(&self) -> Option<Device> {
        <T as HostTrait>::default_output_device(self).map(device_to_erased)
    }
}

fn supported_simplex_configs_to_erased(
    i: impl Iterator<Item = SupportedStreamConfigRange> + Clone + 'static,
) -> SupportedSimplexConfigs {
    SupportedSimplexConfigs(Box::new(i))
}

fn supported_duplex_configs_to_erased(
    i: impl Iterator<Item = SupportedDuplexStreamConfigRange> + Clone + 'static,
) -> SupportedDuplexConfigs {
    SupportedDuplexConfigs(Box::new(i))
}

fn stream_to_erased(s: impl StreamTrait + 'static) -> Stream {
    Stream(Box::new(s))
}

impl<T> DeviceErased for T
where
    T: DeviceTrait + Send + Sync + Clone + 'static,
    T::SupportedSimplexConfigs: Clone + 'static,
    T::SupportedDuplexConfigs: Clone + 'static,
    T::Stream: Send + Sync + 'static,
{
    fn description(&self) -> Result<DeviceDescription, Error> {
        <T as DeviceTrait>::description(self)
    }

    fn id(&self) -> Result<DeviceId, Error> {
        <T as DeviceTrait>::id(self)
    }

    fn supports_input(&self) -> bool {
        <T as DeviceTrait>::supports_input(self)
    }

    fn supports_output(&self) -> bool {
        <T as DeviceTrait>::supports_output(self)
    }

    fn supports_loopback(&self) -> bool {
        <T as DeviceTrait>::supports_loopback(self)
    }

    fn supports_duplex(&self) -> bool {
        <T as DeviceTrait>::supports_duplex(self)
    }

    fn supported_input_configs(&self) -> Result<SupportedSimplexConfigs, Error> {
        <T as DeviceTrait>::supported_input_configs(self).map(supported_simplex_configs_to_erased)
    }

    fn supported_output_configs(&self) -> Result<SupportedSimplexConfigs, Error> {
        <T as DeviceTrait>::supported_output_configs(self).map(supported_simplex_configs_to_erased)
    }

    fn supported_loopback_configs(&self) -> Result<SupportedSimplexConfigs, Error> {
        <T as DeviceTrait>::supported_loopback_configs(self)
            .map(supported_simplex_configs_to_erased)
    }

    fn supported_duplex_configs(&self) -> Result<SupportedDuplexConfigs, Error> {
        <T as DeviceTrait>::supported_duplex_configs(self).map(supported_duplex_configs_to_erased)
    }

    fn default_input_config(&self) -> Result<SupportedStreamConfig, Error> {
        <T as DeviceTrait>::default_input_config(self)
    }

    fn default_output_config(&self) -> Result<SupportedStreamConfig, Error> {
        <T as DeviceTrait>::default_output_config(self)
    }

    fn default_loopback_config(&self) -> Result<SupportedStreamConfig, Error> {
        <T as DeviceTrait>::default_loopback_config(self)
    }

    fn default_duplex_config(&self) -> Result<DuplexStreamConfig, Error> {
        <T as DeviceTrait>::default_duplex_config(self)
    }

    fn build_input_stream_raw(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: InputCallback,
        error_callback: ErrorCallback,
        timeout: Option<Duration>,
    ) -> Result<Stream, Error> {
        <T as DeviceTrait>::build_input_stream_raw(
            self,
            config,
            sample_format,
            data_callback,
            error_callback,
            timeout,
        )
        .map(stream_to_erased)
    }

    fn build_output_stream_raw(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: OutputCallback,
        error_callback: ErrorCallback,
        timeout: Option<Duration>,
    ) -> Result<Stream, Error> {
        <T as DeviceTrait>::build_output_stream_raw(
            self,
            config,
            sample_format,
            data_callback,
            error_callback,
            timeout,
        )
        .map(stream_to_erased)
    }

    fn build_loopback_stream_raw(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: InputCallback,
        error_callback: ErrorCallback,
        timeout: Option<Duration>,
    ) -> Result<Stream, Error> {
        <T as DeviceTrait>::build_loopback_stream_raw(
            self,
            config,
            sample_format,
            data_callback,
            error_callback,
            timeout,
        )
        .map(stream_to_erased)
    }

    fn build_duplex_stream_raw(
        &self,
        config: DuplexStreamConfig,
        input_sample_format: SampleFormat,
        output_sample_format: SampleFormat,
        data_callback: DuplexCallback,
        error_callback: ErrorCallback,
        timeout: Option<Duration>,
    ) -> Result<Stream, Error> {
        <T as DeviceTrait>::build_duplex_stream_raw(
            self,
            config,
            input_sample_format,
            output_sample_format,
            data_callback,
            error_callback,
            timeout,
        )
        .map(stream_to_erased)
    }

    fn clone(&self) -> Device {
        device_to_erased(Clone::clone(self))
    }
}

impl<T> StreamErased for T
where
    T: StreamTrait,
{
    fn start(&self) -> Result<(), Error> {
        <T as StreamTrait>::start(self)
    }

    fn pause(&self) -> Result<(), Error> {
        <T as StreamTrait>::pause(self)
    }

    fn stop(&self, timeout: Option<Duration>) -> Result<(), Error> {
        <T as StreamTrait>::stop(self, timeout)
    }

    fn now(&self) -> StreamInstant {
        <T as StreamTrait>::now(self)
    }

    fn buffer_size(&self) -> Result<FrameCount, Error> {
        <T as StreamTrait>::buffer_size(self)
    }
}

// implementations of HostTrait, DeviceTrait, and StreamTrait for custom versions

impl HostTrait for Host {
    type Devices = Devices;
    type Device = Device;

    fn is_available() -> bool {
        false
    }

    fn devices(&self) -> Result<Self::Devices, Error> {
        self.0.devices()
    }

    fn default_input_device(&self) -> Option<Self::Device> {
        self.0.default_input_device()
    }

    fn default_output_device(&self) -> Option<Self::Device> {
        self.0.default_output_device()
    }
}

impl DeviceTrait for Device {
    type SupportedSimplexConfigs = SupportedSimplexConfigs;
    type SupportedDuplexConfigs = SupportedDuplexConfigs;

    type Stream = Stream;

    fn description(&self) -> Result<DeviceDescription, Error> {
        self.0.description()
    }

    fn id(&self) -> Result<DeviceId, Error> {
        self.0.id()
    }

    fn host(&self) -> crate::platform::HostId {
        crate::platform::HostId::Custom
    }

    fn supports_input(&self) -> bool {
        self.0.supports_input()
    }

    fn supports_output(&self) -> bool {
        self.0.supports_output()
    }

    fn supports_loopback(&self) -> bool {
        self.0.supports_loopback()
    }

    fn supports_duplex(&self) -> bool {
        self.0.supports_duplex()
    }

    fn supported_input_configs(&self) -> Result<Self::SupportedSimplexConfigs, Error> {
        self.0.supported_input_configs()
    }

    fn supported_output_configs(&self) -> Result<Self::SupportedSimplexConfigs, Error> {
        self.0.supported_output_configs()
    }

    fn supported_loopback_configs(&self) -> Result<Self::SupportedSimplexConfigs, Error> {
        self.0.supported_loopback_configs()
    }

    fn supported_duplex_configs(&self) -> Result<Self::SupportedDuplexConfigs, Error> {
        self.0.supported_duplex_configs()
    }

    fn default_input_config(&self) -> Result<SupportedStreamConfig, Error> {
        self.0.default_input_config()
    }

    fn default_output_config(&self) -> Result<SupportedStreamConfig, Error> {
        self.0.default_output_config()
    }

    fn default_loopback_config(&self) -> Result<SupportedStreamConfig, Error> {
        self.0.default_loopback_config()
    }

    fn default_duplex_config(&self) -> Result<DuplexStreamConfig, Error> {
        self.0.default_duplex_config()
    }

    fn build_input_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        timeout: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        self.0.build_input_stream_raw(
            config,
            sample_format,
            Box::new(data_callback),
            Box::new(error_callback),
            timeout,
        )
    }

    fn build_output_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        timeout: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&mut Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        self.0.build_output_stream_raw(
            config,
            sample_format,
            Box::new(data_callback),
            Box::new(error_callback),
            timeout,
        )
    }

    fn build_loopback_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        timeout: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        self.0.build_loopback_stream_raw(
            config,
            sample_format,
            Box::new(data_callback),
            Box::new(error_callback),
            timeout,
        )
    }

    fn build_duplex_stream_raw<D, E>(
        &self,
        config: DuplexStreamConfig,
        input_sample_format: SampleFormat,
        output_sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        timeout: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&Data, &mut Data, &DuplexCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        self.0.build_duplex_stream_raw(
            config,
            input_sample_format,
            output_sample_format,
            Box::new(data_callback),
            Box::new(error_callback),
            timeout,
        )
    }
}

impl StreamTrait for Stream {
    fn start(&self) -> Result<(), Error> {
        self.0.start()
    }

    fn pause(&self) -> Result<(), Error> {
        self.0.pause()
    }

    fn stop(&self, timeout: Option<Duration>) -> Result<(), Error> {
        self.0.stop(timeout)
    }

    fn now(&self) -> StreamInstant {
        self.0.now()
    }

    fn buffer_size(&self) -> Result<FrameCount, Error> {
        self.0.buffer_size()
    }
}
