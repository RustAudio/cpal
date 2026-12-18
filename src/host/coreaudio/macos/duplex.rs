use std::{
    ffi::c_void,
    mem::ManuallyDrop,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use coreaudio::audio_unit::{AudioUnit, Element, Scope};
use objc2_audio_toolbox::{
    AURenderCallbackStruct, AudioUnitRender, AudioUnitRenderActionFlags,
    kAudioOutputUnitProperty_CurrentDevice, kAudioOutputUnitProperty_EnableIO,
    kAudioUnitProperty_SetRenderCallback, kAudioUnitProperty_StreamFormat,
};
use objc2_core_audio::kAudioDevicePropertyBufferFrameSize;
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, AudioTimeStamp, kAudio_ParamError};

use super::{
    DisconnectManager, DuplexCallbackPtr, Monitor, Stream, StreamInner, asbd_from_config,
    device::{
        Device, DropoutTracker, estimate_capture_instant, estimate_playback_instant,
        get_device_buffer_frame_size, get_io_buffer_frame_size_range,
    },
    format::set_sample_rate,
    host_time_to_stream_instant,
};
use crate::{
    BufferSize, CallbackInfo, Data, DuplexCallbackInfo, DuplexStreamConfig, Error, ErrorKind,
    FrameCount, SampleFormat, StreamConfig, StreamInstant, StreamTimestamp, SupportedBufferSize,
    duplex::validate_duplex_config,
    host::{ErrorCallbackArc, equilibrium::fill_equilibrium, frames_to_duration, try_emit_error},
    traits::DeviceTrait,
};

type DuplexProcFn = dyn FnMut(
    NonNull<AudioUnitRenderActionFlags>,
    NonNull<AudioTimeStamp>,
    u32, // bus_number
    u32, // num_frames
    *mut AudioBufferList,
) -> i32;

pub(crate) struct DuplexProcWrapper {
    callback: Box<DuplexProcFn>,
}

// SAFETY: the callback is `Send`, and the render thread and `StreamInner::drop` never access
// the wrapper at the same time (see `DuplexCallbackPtr`).
unsafe impl Send for DuplexProcWrapper {}

// `catch_unwind` keeps panics from unwinding into CoreAudio.
extern "C-unwind" fn duplex_input_proc(
    in_ref_con: NonNull<c_void>,
    io_action_flags: NonNull<AudioUnitRenderActionFlags>,
    in_time_stamp: NonNull<AudioTimeStamp>,
    in_bus_number: u32,
    in_number_frames: u32,
    io_data: *mut AudioBufferList,
) -> i32 {
    // SAFETY: `in_ref_con` is the live `DuplexCallbackPtr`, used only by this render thread.
    let wrapper = unsafe { in_ref_con.cast::<DuplexProcWrapper>().as_mut() };
    match catch_unwind(AssertUnwindSafe(|| {
        (wrapper.callback)(
            io_action_flags,
            in_time_stamp,
            in_bus_number,
            in_number_frames,
            io_data,
        )
    })) {
        Ok(result) => result,
        Err(_) => kAudio_ParamError,
    }
}

/// Calls `f` for each consecutive piece of at most `max_frames` frames, with the piece's input
/// bytes, output bytes and frame offset. Input and output can differ in channels and sample
/// format, so each comes with its own bytes per frame.
fn for_each_piece(
    frames: usize,
    max_frames: usize,
    (input, input_frame_bytes): (&mut [u8], usize),
    (output, output_frame_bytes): (&mut [u8], usize),
    mut f: impl FnMut(&mut [u8], &mut [u8], usize),
) {
    // A zero limit would step one frame at a time while every piece stayed empty.
    let max_frames = max_frames.max(1);
    for start in (0..frames).step_by(max_frames) {
        let end = (start + max_frames).min(frames);
        f(
            &mut input[start * input_frame_bytes..end * input_frame_bytes],
            &mut output[start * output_frame_bytes..end * output_frame_bytes],
            start,
        );
    }
}

impl Device {
    // See: https://developer.apple.com/library/archive/technotes/tn2091/_index.html
    pub(crate) fn build_duplex_stream_raw<D, E>(
        &self,
        config: DuplexStreamConfig,
        input_sample_format: SampleFormat,
        output_sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        timeout: Option<Duration>,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&Data, &mut Data, &DuplexCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        validate_duplex_config(&config)?;

        if !self.supports_duplex() {
            return Err(Error::with_message(
                ErrorKind::UnsupportedOperation,
                "device does not support both input and output",
            ));
        }

        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        set_sample_rate(self.audio_device_id, config.sample_rate, deadline)?;

        let mut audio_unit =
            AudioUnit::new_uninitialized(coreaudio::audio_unit::IOType::HalOutput)?;

        const ENABLED: u32 = 1;
        audio_unit.set_property(
            kAudioOutputUnitProperty_EnableIO,
            Scope::Input,
            Element::Input,
            Some(&ENABLED),
        )?;

        audio_unit.set_property(
            kAudioOutputUnitProperty_EnableIO,
            Scope::Output,
            Element::Output,
            Some(&ENABLED),
        )?;

        audio_unit.set_property(
            kAudioOutputUnitProperty_CurrentDevice,
            Scope::Global,
            Element::Output,
            Some(&self.audio_device_id),
        )?;

        let input_stream_config = StreamConfig {
            channels: config.input_channels,
            sample_rate: config.sample_rate,
            buffer_size: config.buffer_size,
        };

        let output_stream_config = StreamConfig {
            channels: config.output_channels,
            sample_rate: config.sample_rate,
            buffer_size: config.buffer_size,
        };

        // Client-side format: Scope::Output for input bus, Scope::Input for output bus.
        let input_asbd = asbd_from_config(input_stream_config, input_sample_format);
        audio_unit.set_property(
            kAudioUnitProperty_StreamFormat,
            Scope::Output,
            Element::Input,
            Some(&input_asbd),
        )?;

        let output_asbd = asbd_from_config(output_stream_config, output_sample_format);
        audio_unit.set_property(
            kAudioUnitProperty_StreamFormat,
            Scope::Input,
            Element::Output,
            Some(&output_asbd),
        )?;

        if let BufferSize::Fixed(buffer_size) = &config.buffer_size {
            audio_unit.set_property(
                kAudioDevicePropertyBufferFrameSize,
                Scope::Global,
                Element::Output,
                Some(buffer_size),
            )?;
        }

        audio_unit.initialize()?;

        let current_buffer_size = get_device_buffer_frame_size(&audio_unit).map_err(|e| {
            Error::with_message(
                ErrorKind::BackendError,
                format!("failed to query device buffer size: {e}"),
            )
        })?;

        // AudioUnitRender can't pull part of a cycle, so size for the largest cycle the device
        // allows: a buffer-size change then never reallocates on the audio thread.
        let max_cycle_frames = match get_io_buffer_frame_size_range(self.audio_device_id) {
            Ok(SupportedBufferSize::Range { max, .. }) => max as usize,
            _ => 0,
        }
        .max(current_buffer_size);

        // Larger cycles are delivered over several calls.
        let max_callback_frames = current_buffer_size.max(1);

        let sample_rate = config.sample_rate;
        let raw_audio_unit = *audio_unit.as_ref();
        let input_channels = config.input_channels as usize;
        let output_channels = config.output_channels as usize;
        let input_sample_bytes = input_sample_format.sample_size();
        let output_sample_bytes = output_sample_format.sample_size();
        let input_frame_bytes = input_channels * input_sample_bytes;
        let output_frame_bytes = output_channels * output_sample_bytes;

        let mut input_buffer: Box<[u8]> =
            vec![0u8; max_cycle_frames * input_frame_bytes].into_boxed_slice();

        let error_callback: ErrorCallbackArc = Arc::new(Mutex::new(error_callback));
        let error_callback_for_callback = error_callback.clone();

        let pending_xrun = Arc::new(AtomicBool::new(false));
        let pending_xrun_overload = pending_xrun.clone();
        let draining = Arc::new(AtomicBool::new(false));
        let draining_render = draining.clone();

        // Buffer depth for timestamps and `stop()`, updated by the callback every cycle.
        let latency_frames = Arc::new(AtomicUsize::new(current_buffer_size));
        let callback_latency_frames = latency_frames.clone();
        let drain_frames = latency_frames.clone();

        let clock_reset = Arc::new(AtomicBool::new(false));
        let mut dropouts = DropoutTracker::new(clock_reset.clone());

        let mut data_callback = data_callback;

        let duplex_proc: Box<DuplexProcFn> = Box::new(
            move |io_action_flags: NonNull<AudioUnitRenderActionFlags>,
                  in_time_stamp: NonNull<AudioTimeStamp>,
                  _in_bus_number: u32,
                  in_number_frames: u32,
                  io_data: *mut AudioBufferList|
                  -> i32 {
                if io_data.is_null() {
                    return kAudio_ParamError;
                }
                // SAFETY: io_data validated as non-null above.
                let buffer_list = unsafe { &mut *io_data };
                if buffer_list.mNumberBuffers == 0 {
                    return kAudio_ParamError;
                }

                let buffer = &mut buffer_list.mBuffers[0];
                if buffer.mData.is_null() {
                    return kAudio_ParamError;
                }
                let output_byte_len = buffer.mDataByteSize as usize;

                // Silence first, so every early return below plays silence.
                // SAFETY: mData is non-null and holds mDataByteSize bytes.
                unsafe {
                    let bytes =
                        std::slice::from_raw_parts_mut(buffer.mData as *mut u8, output_byte_len);
                    fill_equilibrium(bytes, output_sample_format);
                }

                // SAFETY: in_time_stamp is valid per CoreAudio callback contract.
                let timestamp: &AudioTimeStamp = unsafe { in_time_stamp.as_ref() };
                let num_frames = in_number_frames as usize;
                dropouts.observe(timestamp, num_frames);

                if draining_render.load(Ordering::Relaxed) {
                    return 0;
                }

                let input_bytes = num_frames * input_frame_bytes;
                if input_bytes > input_buffer.len() {
                    // Larger than the device's own maximum: drop the cycle, keep the stream.
                    dropouts.mark_lost();
                    let _ = try_emit_error(
                        &error_callback_for_callback,
                        Error::with_message(
                            ErrorKind::BackendError,
                            format!(
                                "I/O cycle of {num_frames} frames exceeds the device maximum of \
                                 {max_cycle_frames}"
                            ),
                        ),
                    );
                    return 0;
                }

                let callback_instant = match host_time_to_stream_instant(timestamp.mHostTime) {
                    Err(err) => {
                        dropouts.mark_lost();
                        let _ = try_emit_error(&error_callback_for_callback, err);
                        return 0;
                    }
                    Ok(cb) => cb,
                };

                let mut input_buffer_list = AudioBufferList {
                    mNumberBuffers: 1,
                    mBuffers: [AudioBuffer {
                        mNumberChannels: input_channels as u32,
                        mDataByteSize: input_bytes as u32,
                        mData: input_buffer.as_mut_ptr() as *mut c_void,
                    }],
                };

                // SAFETY: raw_audio_unit is valid for the callback duration,
                // input_buffer_list points to bounds-checked input_buffer.
                let status = unsafe {
                    AudioUnitRender(
                        raw_audio_unit,
                        io_action_flags.as_ptr(),
                        in_time_stamp,
                        1, // Element 1 = input
                        in_number_frames,
                        NonNull::new_unchecked(&mut input_buffer_list),
                    )
                };

                if status != 0 {
                    dropouts.mark_lost();
                    let _ = try_emit_error(
                        &error_callback_for_callback,
                        Error::with_message(
                            ErrorKind::BackendError,
                            format!("AudioUnitRender failed for input: OSStatus {status}"),
                        ),
                    );
                    input_buffer[..input_bytes].fill(0);
                }

                callback_latency_frames.store(num_frames, Ordering::Relaxed);
                let delay = frames_to_duration(num_frames as FrameCount, sample_rate);
                let capture =
                    estimate_capture_instant(callback_instant, delay, &error_callback_for_callback);
                let playback = estimate_playback_instant(
                    callback_instant,
                    delay,
                    &error_callback_for_callback,
                );

                // Neither source says which direction glitched, so report both.
                let xrun = pending_xrun.swap(false, Ordering::Relaxed) | dropouts.take_lost();

                let frames = num_frames.min(output_byte_len / output_frame_bytes.max(1));
                // SAFETY: buffer.mData is non-null and holds `output_byte_len` bytes, and
                // `frames * output_frame_bytes <= output_byte_len`.
                let output_bytes = unsafe {
                    std::slice::from_raw_parts_mut(
                        buffer.mData as *mut u8,
                        frames * output_frame_bytes,
                    )
                };
                // `frames <= num_frames`, which fits in input_buffer (checked above).
                let input_bytes = &mut input_buffer[..frames * input_frame_bytes];

                for_each_piece(
                    frames,
                    max_callback_frames,
                    (input_bytes, input_frame_bytes),
                    (output_bytes, output_frame_bytes),
                    |input_piece, output_piece, offset| {
                        let offset_time = frames_to_duration(offset as FrameCount, sample_rate);
                        let info = |device: StreamInstant| CallbackInfo {
                            timestamp: StreamTimestamp {
                                callback: callback_instant,
                                device: device.checked_add(offset_time).unwrap_or(device),
                            },
                            xrun: xrun && offset == 0,
                        };

                        // SAFETY: each piece is an initialized, exclusively borrowed slice of
                        // whole frames.
                        let input_data = unsafe {
                            Data::from_parts(
                                input_piece.as_mut_ptr().cast(),
                                input_piece.len() / input_sample_bytes,
                                input_sample_format,
                            )
                        };
                        let mut output_data = unsafe {
                            Data::from_parts(
                                output_piece.as_mut_ptr().cast(),
                                output_piece.len() / output_sample_bytes,
                                output_sample_format,
                            )
                        };

                        let callback_info = DuplexCallbackInfo::new(info(capture), info(playback));
                        data_callback(&input_data, &mut output_data, &callback_info);
                    },
                );

                0
            },
        );

        let wrapper = Box::new(DuplexProcWrapper {
            callback: duplex_proc,
        });
        let wrapper_ptr = Box::into_raw(wrapper);

        let render_callback = AURenderCallbackStruct {
            inputProc: Some(duplex_input_proc),
            inputProcRefCon: wrapper_ptr as *mut c_void,
        };

        audio_unit.set_property(
            kAudioUnitProperty_SetRenderCallback,
            Scope::Global,
            Element::Output,
            Some(&render_callback),
        )?;

        let inner_arc = Arc::new(Mutex::new(StreamInner {
            playing: false,
            audio_unit: ManuallyDrop::new(audio_unit),
            _device_id: self.audio_device_id,
            _loopback_device: None,
            duplex_callback_ptr: Some(DuplexCallbackPtr(wrapper_ptr)),
        }));
        let weak_inner = Arc::downgrade(&inner_arc);
        // The callback tracks its own depth, so the monitor's refresh target is unused.
        let monitor: Box<dyn Monitor> = Box::new(DisconnectManager::new(
            self.audio_device_id,
            weak_inner,
            error_callback,
            (Arc::new(AtomicUsize::new(0)), Scope::Output),
            pending_xrun_overload,
        )?);

        let stream = Stream::new(
            inner_arc,
            monitor,
            draining,
            drain_frames,
            sample_rate,
            clock_reset,
        );
        stream.signal_ready();
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::for_each_piece;

    /// Runs `for_each_piece` and returns each piece's (offset, input bytes, output bytes).
    fn pieces(
        frames: usize,
        max_frames: usize,
        input_frame_bytes: usize,
        output_frame_bytes: usize,
    ) -> Vec<(usize, usize, usize)> {
        let mut input = vec![0u8; frames * input_frame_bytes];
        let mut output = vec![0u8; frames * output_frame_bytes];
        let mut seen = Vec::new();
        for_each_piece(
            frames,
            max_frames,
            (&mut input, input_frame_bytes),
            (&mut output, output_frame_bytes),
            |input, output, offset| seen.push((offset, input.len(), output.len())),
        );
        seen
    }

    #[test]
    fn a_cycle_within_the_limit_is_one_piece() {
        assert_eq!(pieces(512, 512, 4, 8), vec![(0, 2048, 4096)]);
        assert_eq!(pieces(256, 512, 4, 8), vec![(0, 1024, 2048)]);
    }

    #[test]
    fn a_larger_cycle_is_split_with_a_short_last_piece() {
        assert_eq!(
            pieces(1200, 512, 4, 8),
            vec![(0, 2048, 4096), (512, 2048, 4096), (1024, 704, 1408)]
        );
    }

    #[test]
    fn input_without_channels_still_delivers_output() {
        assert_eq!(pieces(1024, 512, 0, 8), vec![(0, 0, 4096), (512, 0, 4096)]);
    }

    #[test]
    fn a_zero_limit_is_treated_as_one_frame() {
        assert_eq!(pieces(3, 0, 4, 8), vec![(0, 4, 8), (1, 4, 8), (2, 4, 8)]);
    }

    #[test]
    fn an_empty_cycle_delivers_nothing() {
        assert_eq!(pieces(0, 512, 4, 8), vec![]);
    }
}
