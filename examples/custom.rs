use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use cpal::{
    CallbackInfo, ChannelCount, Data, DeviceDescription, DeviceDescriptionBuilder,
    DeviceId, Error, ErrorKind, FrameCount, SampleFormat, SampleRate,
    StreamConfig, StreamInstant, StreamTimestamp, SupportedBufferSize,
    SupportedDuplexStreamConfigRange, SupportedStreamConfig, SupportedStreamConfigRange,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

#[derive(Clone)] // Clone, Send+Sync are required
struct MyHost;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MyDevice;

// Needs to be Send+Sync
struct MyStream {
    controls: Arc<StreamControls>,
    // The instant the audio thread was started; shared with now() so that
    // callback timestamps and now() are on the same time base.
    start: Instant,
    // Option is needed since joining a thread takes ownership,
    // and we want to do that on drop (gives us &mut self, not self)
    handle: Option<std::thread::JoinHandle<()>>,
}

struct StreamControls {
    exit: AtomicBool,
    pause: AtomicBool,
}

const CHANNEL_COUNT: ChannelCount = 2;
const BUFFER_SIZE: FrameCount = 4096;
const SAMPLE_RATE: SampleRate = 48_000;

impl HostTrait for MyHost {
    type Device = MyDevice;
    type Devices = std::iter::Once<MyDevice>;

    fn is_available() -> bool {
        true
    }

    fn devices(&self) -> Result<Self::Devices, Error> {
        Ok(std::iter::once(MyDevice))
    }

    fn default_input_device(&self) -> Option<Self::Device> {
        None
    }

    fn default_output_device(&self) -> Option<Self::Device> {
        Some(MyDevice)
    }
}

impl DeviceTrait for MyDevice {
    type SupportedSimplexConfigs = std::iter::Once<SupportedStreamConfigRange>;
    type SupportedDuplexConfigs = std::iter::Empty<SupportedDuplexStreamConfigRange>;
    type Stream = MyStream;

    fn description(&self) -> Result<DeviceDescription, Error> {
        Ok(DeviceDescriptionBuilder::new("Custom Device").build())
    }

    fn id(&self) -> Result<DeviceId, Error> {
        Err(Error::new(ErrorKind::UnsupportedOperation))
    }

    fn supports_input(&self) -> bool {
        false
    }

    fn supports_output(&self) -> bool {
        true
    }

    fn supported_input_configs(&self) -> Result<Self::SupportedSimplexConfigs, Error> {
        Err(Error::new(ErrorKind::UnsupportedOperation))
    }

    fn supported_output_configs(&self) -> Result<Self::SupportedSimplexConfigs, Error> {
        Ok(std::iter::once(SupportedStreamConfigRange::new(
            CHANNEL_COUNT,
            SAMPLE_RATE,
            SAMPLE_RATE,
            SupportedBufferSize::Range {
                min: BUFFER_SIZE,
                max: BUFFER_SIZE,
            },
            SampleFormat::F32,
        )))
    }

    fn default_input_config(&self) -> Result<SupportedStreamConfig, Error> {
        Err(Error::new(ErrorKind::UnsupportedConfig))
    }

    fn default_output_config(&self) -> Result<SupportedStreamConfig, Error> {
        Ok(SupportedStreamConfig::new(
            CHANNEL_COUNT,
            SAMPLE_RATE,
            SupportedBufferSize::Range {
                min: BUFFER_SIZE,
                max: BUFFER_SIZE,
            },
            SampleFormat::I16,
        ))
    }

    fn build_input_stream_raw<D, E>(
        &self,
        _: StreamConfig,
        _: SampleFormat,
        _: D,
        _: E,
        _: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        Err(Error::new(ErrorKind::UnsupportedConfig))
    }

    // this is the meat of a custom device impl.
    // you're expected to repeatedly call `data_callback` and provide it with a buffer of samples,
    // as well as a stream timestamp.
    // a proper impl would also check the stream config and sample format, as well as handle errors
    fn build_output_stream_raw<D, E>(
        &self,
        _: StreamConfig,
        _: SampleFormat,
        mut data_callback: D,
        _: E,
        _: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&mut Data, &CallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        let controls = Arc::new(StreamControls {
            exit: AtomicBool::new(false),
            pause: AtomicBool::new(true), // streams are expected to start out paused by default
        });

        let start = Instant::now();
        let thread_controls = controls.clone();
        let handle = std::thread::spawn(move || {
            let mut buffer = [0.0_f32; BUFFER_SIZE as usize * CHANNEL_COUNT as usize];
            while !thread_controls.exit.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_secs_f32(
                    buffer.len() as f32 / SAMPLE_RATE as f32,
                ));
                // continue if paused
                if thread_controls.pause.load(Ordering::Relaxed) {
                    continue;
                }

                // data is cpal's way of having a type erased buffer.
                // you're expected to provide a raw pointer, the amount of samples, and the sample format of the buffer
                let mut data = unsafe {
                    Data::from_parts(buffer.as_mut_ptr().cast(), buffer.len(), SampleFormat::F32)
                };

                let duration = Instant::now().duration_since(start);
                let secs = duration.as_nanos() / 1_000_000_000;
                let subsec_nanos = duration.as_nanos() - secs * 1_000_000_000;
                let stream_instant = StreamInstant::new(secs as _, subsec_nanos as _);
                let timestamp = StreamTimestamp {
                    callback: stream_instant,
                    device: stream_instant,
                };
                data_callback(&mut data, &CallbackInfo::new(timestamp, false));

                let avg = buffer.iter().sum::<f32>() / buffer.len() as f32;
                println!("avg: {avg}");
            }
        });

        Ok(MyStream {
            controls,
            start,
            handle: Some(handle),
        })
    }
}

impl fmt::Display for MyDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let desc = self.description().map_err(|_| fmt::Error)?;
        f.write_str(desc.name())
    }
}

impl StreamTrait for MyStream {
    fn start(&self) -> Result<(), Error> {
        self.controls.pause.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn pause(&self) -> Result<(), Error> {
        self.controls.pause.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn stop(&self, _timeout: Option<std::time::Duration>) -> Result<(), Error> {
        // This example has no audio buffered outside the callback, so stop is an immediate halt.
        self.controls.pause.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn now(&self) -> StreamInstant {
        let elapsed = self.start.elapsed();
        StreamInstant::new(elapsed.as_secs(), elapsed.subsec_nanos())
    }

    fn buffer_size(&self) -> Result<FrameCount, Error> {
        Ok(BUFFER_SIZE)
    }
}

// streams are expected to stop when dropped
impl Drop for MyStream {
    fn drop(&mut self) {
        self.controls.exit.store(true, Ordering::Relaxed);
        let _ = self.handle.take().unwrap().join();
    }
}

fn main() -> Result<(), cpal::Error> {
    let custom_host = cpal::platform::CustomHost::from_host(MyHost);
    // alternatively, use cpal::platform::CustomDevice and skip enumerating devices
    let host = cpal::Host::from(custom_host); // this host can be passed to rodio or any other crate that uses cpal

    let device = host.default_output_device().unwrap();
    let config = device.default_output_config()?;

    let stream = device.build_output_stream(
        config.into(),
        |_data: &mut [f32], _info| {
            // the user-supplied would write audio samples to `data` here
        },
        |err| {
            eprintln!("An error occured mid stream: {err}")
        },
        None
    )?;

    stream.start()?;

    std::thread::sleep(std::time::Duration::from_secs(3));
    stream.stop(None)?;

    Ok(())
}