//! Stream creation, and lifetime handling for OSS
//!
//! The current approach uses a blocking worker thread to handle
//! the FD, its lifetime cycle for output looks roughly like this:
//!
//! loop {
//!     wait if paused; exit if stopping
//!     zero the buffer (equilibrium)
//!     stamp callback/device tses
//!     call the user supplied data callback
//!     `write()` the whole buffer, handling partial writes and `EINTR`
//!     on error: call the error callback
//!     on a fatal error: call the error callback and stop
//! }

use std::{
    fs::File,
    io::{Read, Write},
    os::fd::AsRawFd,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::{
    BufferSize, CallbackInfo, Data, DuplexCallbackInfo, DuplexStreamConfig, Error,
    ErrorKind, FrameCount, SampleFormat, StreamConfig, StreamInstant, StreamTimestamp,
    host::{equilibrium::fill_equilibrium, oss::DEFAULT_DSP_PATH},
    traits::StreamTrait,
};

use super::{
    clock,
    default::DEFAULT_UNIT,
    error_from_io, formats,
    probe::{Mode, get_xruns, open_dsp},
    syscall::{self, AudioBufInfo, ioctl_int, ioctl_ptr},
};

use libc::c_int;

pub struct Stream {
    pub(super) control: Arc<Control>,
    pub(super) worker: Option<JoinHandle<()>>,
    pub(super) direction: Mode,
}

unsafe impl Send for Stream {}
unsafe impl Sync for Stream {}

impl StreamTrait for Stream {
    /// starts (or resumes) the stream.
    ///
    /// the stream starts paused, starting is non-blocking, and just enables the worker to call the user's
    /// callbacks, and enables the OSS triggers (assuming the device supports `SNDCTL_DSP_SETTRIGGER`).
    /// 
    /// infallible
    fn start(&self) -> Result<(), Error> {
        self.control.start();
        let mask = match self.direction {
            Mode::Read => syscall::PCM_ENABLE_INPUT,
            Mode::Write => syscall::PCM_ENABLE_OUTPUT,
            Mode::ReadWrite => syscall::PCM_ENABLE_INPUT | syscall::PCM_ENABLE_OUTPUT,
        };
        let _ = syscall::ioctl_int_fd(self.control.fd(), syscall::SNDCTL_DSP_SETTRIGGER, mask);
        Ok(())
    }

    /// pauses the stream *without* waiting for any buffered audio to play.
    ///
    /// the worker stops calling any more user callbacks, and pauses via `SNDCTL_DSP_SETTRIGGER`.
    /// 
    /// the stream can be started again
    fn pause(&self) -> Result<(), Error> {
        self.control.pause();
        let _ = syscall::ioctl_int_fd(self.control.fd(), syscall::SNDCTL_DSP_SETTRIGGER, 0);
        Ok(())
    }

    /// stops the stream, optionally draining any buffered audio before stopping.
    ///
    /// input: capture stops immediately, ignoring `timeout`.
    /// output+Some(timeout): uses `SNDCTL_DSP_GETODELAY` to wait for any buffered audio to drain, bounded by `timeout`.
    /// output+None: waits indefinitely for buffered audio to drain.
    /// output+Some(Duration::ZERO): discards any buffered audio and returns immediately.
    ///
    /// the stream can be started again
    /// 
    /// infallible
    fn stop(&self, timeout: Option<Duration>) -> Result<(), Error> {
        let state = self.control.stop();
        if state == StreamState::Stopped {
            return Ok(());
        }

        match self.direction {
            Mode::Read => {
                let _ = syscall::ioctl_int_fd(self.control.fd(), syscall::SNDCTL_DSP_SETTRIGGER, 0);
                let _ = syscall::ioctl_void_fd(self.control.fd(), syscall::SNDCTL_DSP_RESET);
                Ok(())
            }
            Mode::Write | Mode::ReadWrite => {
                if state == StreamState::Paused {
                    let _ = syscall::ioctl_void_fd(self.control.fd(), syscall::SNDCTL_DSP_RESET);
                    return Ok(());
                }
                if timeout == Some(Duration::ZERO) {
                    let _ = syscall::ioctl_void_fd(self.control.fd(), syscall::SNDCTL_DSP_RESET);
                    return Ok(());
                }

                let deadline = timeout.map(|d| Instant::now().checked_add(d)).flatten();
                loop {
                    let result =
                        syscall::ioctl_int_fd(self.control.fd(), syscall::SNDCTL_DSP_GETODELAY, 0);
                    let delay = result.map(|v| v.max(0)).unwrap_or(0);
                    if delay == 0 {
                        break;
                    }
                    if let Some(deadline) = deadline {
                        if Instant::now() >= deadline {
                            let _ = syscall::ioctl_void_fd(
                                self.control.fd(),
                                syscall::SNDCTL_DSP_RESET,
                            );
                            break;
                        }
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        std::thread::sleep(remaining.min(Duration::from_millis(5)));
                    } else {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                let _ = syscall::ioctl_int_fd(self.control.fd(), syscall::SNDCTL_DSP_SETTRIGGER, 0);
                Ok(())
            }
        }
    }

    fn buffer_size(&self) -> Result<FrameCount, Error> {
        Ok(self.control.buffer_size_frames.load(Ordering::Relaxed))
    }

    /// Returns the current time using the same clock
    /// as the stream.
    ///
    /// The clock in question is `CLOCK_MONOTONIC`.
    ///
    /// Infalliable
    fn now(&self) -> StreamInstant {
        clock::now()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.control.drop_stream();
        let _ = syscall::ioctl_int_fd(self.control.fd(), syscall::SNDCTL_DSP_SETTRIGGER, 0);
        let _ = syscall::ioctl_void_fd(self.control.fd(), syscall::SNDCTL_DSP_RESET);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

pub(super) struct Control {
    state: Mutex<StreamState>,
    dropping: AtomicBool,
    fd: AtomicI32,
    cv: Condvar,
    buffer_size_frames: AtomicU32,
}

impl Control {
    pub fn new(buffer_size_frames: u32) -> Self {
        Self {
            state: Mutex::new(StreamState::Paused),
            dropping: AtomicBool::new(false),
            fd: AtomicI32::new(-1),
            cv: Condvar::new(),
            buffer_size_frames: AtomicU32::new(buffer_size_frames),
        }
    }

    fn start(&self) {
        let mut state = self.state.lock().unwrap();
        *state = StreamState::Running;
        self.cv.notify_all();
    }

    fn pause(&self) {
        let mut state = self.state.lock().unwrap();
        *state = StreamState::Paused;
        self.cv.notify_all();
    }

    fn stop(&self) -> StreamState {
        let mut state = self.state.lock().unwrap();
        let previous = *state;
        *state = StreamState::Stopped;
        self.cv.notify_all();
        previous
    }

    fn drop_stream(&self) {
        self.dropping.store(true, Ordering::Release);
        let mut state = self.state.lock().unwrap();
        *state = StreamState::Stopped;
        self.cv.notify_all();
    }

    fn run_callback(&self) -> bool {
        let state = self.state.lock().unwrap();
        if *state == StreamState::Running {
            true
        } else {
            false
        }
    }

    fn wait_for_start(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        while *state == StreamState::Paused || *state == StreamState::Stopped {
            if self.dropping.load(Ordering::Acquire) {
                return false;
            }
            state = self.cv.wait(state).unwrap();
        }
        !self.dropping.load(Ordering::Acquire)
    }

    fn is_running(&self) -> bool {
        *self.state.lock().unwrap() == StreamState::Running
    }

    fn is_dropping(&self) -> bool {
        self.dropping.load(Ordering::Acquire)
    }

    pub(super) fn set_fd(&self, fd: libc::c_int) {
        self.fd.store(fd, Ordering::Release);
    }

    fn fd(&self) -> libc::c_int {
        self.fd.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamState {
    Running,
    Paused,
    Stopped,
}

/// The loop for reading input data
pub(super) fn input_loop<D, E>(
    mut fd: File,
    ctl: Arc<Control>,
    original_period_bytes: usize,
    mut data_callback: D,
    mut error_callback: E,
    sample_format: SampleFormat,
    config: StreamConfig,
    dynamic: bool,
) where
    D: FnMut(&Data, &CallbackInfo) + Send + 'static,
    E: FnMut(Error) + Send + 'static,
{
    #[cfg(feature = "realtime")]
    if let Err(e) = super::realtime::promote_current_thread() {
        error_callback(e)
    }

    let mut period_bytes = original_period_bytes;

    let mut buf = vec![0u8; period_bytes];
    let mut filled = 0;

    let bytes_per_sec =
        config.sample_rate as u64 * config.channels as u64 * sample_format.sample_size() as u64;

    let mut last_seen: i32 = -1;

    loop {
        if !ctl.wait_for_start() {
            break;
        }

        if dynamic {
            let current = DEFAULT_UNIT.load(Ordering::Relaxed);
            // [NOTE] there is a theoretical desync if the default output is changed a microsecond after stream creation,
            // possible but unlikely, and it's fixed at the next default output change.

            // if current is -1, ignore everything as monitor hasnt published a
            // real baseline yet: so last_seen stays as-is
            if current != -1 {
                if last_seen == -1 {
                    // first real detection acts as a baseline
                    last_seen = current;
                } else if last_seen != current {
                    // default unit changed: reopen /dev/dsp to pick up the new unit.

                    // should this close the fd manually first before reopening?
                    fd = match open_dsp(DEFAULT_DSP_PATH, Mode::Read) {
                        Ok(new_fd) => {
                            // old fd gets dropped here closing it
                            ctl.set_fd(new_fd.as_raw_fd());
                            error_callback(Error::new(ErrorKind::DeviceChanged));
                            // [RESEARCH] is it okay per cpal's promises and current hosts to
                            // emit device changed then stream invalidated? or should I only return
                            // device changed when its completely okay to go?
                            new_fd
                        }
                        Err(e) => {
                            error_callback(Error::with_message(
                                ErrorKind::DeviceNotAvailable,
                                format!("Failed to open the default input device: {e}"),
                            ));
                            return;
                        }
                    };

                    match super::stream::configure(&fd, &config, sample_format, true) {
                        Ok((period_size_bytes, buf_size_frames)) => {
                            period_bytes = period_size_bytes;
                            ctl.buffer_size_frames
                                .store(buf_size_frames, Ordering::Relaxed);
                            buf = vec![0u8; period_bytes];
                        }
                        Err(e) => {
                            error_callback(Error::with_message(
                                ErrorKind::StreamInvalidated,
                                format!(
                                    "Default input device auto-rerouting invalidated the stream: {e}"
                                ),
                            ));
                            return;
                        }
                    };

                    filled = 0; // discard partial old-device data
                    last_seen = current; // only commit after successful reopen
                }
            }
        }

        // wait until the device has data to be read
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let r = unsafe { libc::poll(&mut pfd, 1, 50) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            // Any other errors are fatal, so bail out
            error_callback(error_from_io(e));
            break;
        }
        if r == 0 {
            continue; // timeout: loop around and re-check flags
        }
        // if r > 0 then at least one bit in `revents` is set
        if let Err(e) = check_poll_revents(pfd.revents) {
            error_callback(e);
            break;
        }

        // POLLIN must be set
        match (&fd).read(&mut buf[filled..]) {
            Ok(0) => {
                // /dev/dspX returning EOF means the device was removed
                error_callback(Error::new(ErrorKind::DeviceNotAvailable));
                break;
            }
            Ok(n) => {
                filled += n;
                if filled == buf.len() {
                    filled = 0;

                    let callback_ts = clock::now();
                    let device_ts = clock::device_timestamp(&fd, callback_ts, bytes_per_sec, true);

                    let samples = period_bytes / sample_format.sample_size();
                    // SAFETY: `buf` is valid for `period_bytes`, and the callback only
                    // borrows it (via `&Data`) for the duration of this call.
                    let data = unsafe {
                        Data::from_parts(buf.as_mut_ptr() as *mut (), samples, sample_format)
                    };

                    let (_, overruns) = get_xruns(&fd).unwrap_or((0, 0));
                    let info = CallbackInfo::new(
                        StreamTimestamp {
                            callback: callback_ts,
                            device: device_ts,
                        },
                        overruns > 0,
                    );

                    if ctl.run_callback() {
                        data_callback(&data, &info);
                    } else {
                        filled = 0;
                        continue;
                    }
                }
            }
            Err(e) => {
                if e.kind() == std::io::ErrorKind::WouldBlock {
                    continue;
                }
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                // Any other error is fatal, so call the user's error callback and bail out
                error_callback(error_from_io(e));
                break;
            }
        }
    }
}

/// The loop for writing output data
pub(super) fn output_loop<D, E>(
    mut fd: File,
    ctl: Arc<Control>,
    original_period_bytes: usize,
    mut data_callback: D,
    mut error_callback: E,
    sample_format: SampleFormat,
    config: StreamConfig,
    dynamic: bool,
) where
    D: FnMut(&mut Data, &CallbackInfo) + Send + 'static,
    E: FnMut(Error) + Send + 'static,
{
    #[cfg(feature = "realtime")]
    if let Err(e) = super::realtime::promote_current_thread() {
        error_callback(e)
    }

    let mut period_bytes = original_period_bytes;

    let mut buf = vec![0u8; period_bytes];
    let mut filled = 0;

    let bytes_per_sec =
        config.sample_rate as u64 * config.channels as u64 * sample_format.sample_size() as u64;

    let mut last_seen: i32 = -1;

    loop {
        if !ctl.wait_for_start() {
            break;
        }

        // edited copypasta from input_loop
        if dynamic {
            let current = DEFAULT_UNIT.load(Ordering::Relaxed);
            // [NOTE] there is a theoretical desync if the default output is changed a microsecond after stream creation,
            // possible but unlikely, and it's fixed at the next default output change.

            // if current is -1, ignore everything as monitor hasnt published a
            // real baseline yet: so last_seen stays as-is
            if current != -1 {
                if last_seen == -1 {
                    // first real detection acts as a baseline
                    last_seen = current;
                } else if last_seen != current {
                    // default unit changed: reopen /dev/dsp to pick up the new unit.

                    // should this close the fd manually first before reopening?
                    fd = match open_dsp(DEFAULT_DSP_PATH, Mode::Write) {
                        Ok(new_fd) => {
                            // old fd gets dropped here closing it
                            ctl.set_fd(new_fd.as_raw_fd());
                            error_callback(Error::new(ErrorKind::DeviceChanged));
                            // [RESEARCH] is it okay per cpal's promises and current hosts to
                            // emit device changed then stream invalidated? or should I only return
                            // device changed when its completely okay to go?
                            new_fd
                        }
                        Err(e) => {
                            error_callback(Error::with_message(
                                ErrorKind::DeviceNotAvailable,
                                format!("Failed to open the default output device: {e}"),
                            ));
                            return;
                        }
                    };

                    match super::stream::configure(&fd, &config, sample_format, true) {
                        Ok((period_size_bytes, buf_size_frames)) => {
                            period_bytes = period_size_bytes;
                            ctl.buffer_size_frames
                                .store(buf_size_frames, Ordering::Relaxed);
                            buf = vec![0u8; period_bytes];
                        }
                        Err(e) => {
                            error_callback(Error::with_message(
                                ErrorKind::StreamInvalidated,
                                format!(
                                    "Default output device auto-rerouting invalidated the stream: {e}"
                                ),
                            ));
                            return;
                        }
                    };

                    filled = 0; // discard partial old-device data
                    last_seen = current; // only commit after successful reopen
                }
            }
        }

        if filled == 0 {
            let callback_ts = clock::now();
            let device_ts = clock::device_timestamp(&fd, callback_ts, bytes_per_sec, false);
            fill_equilibrium(&mut buf, sample_format);

            // [TODO] safety note
            let samples = period_bytes / sample_format.sample_size();
            let mut data =
                unsafe { Data::from_parts(buf.as_mut_ptr() as *mut (), samples, sample_format) };

            let (underruns, _) = get_xruns(&fd).unwrap_or((0, 0));
            let info = CallbackInfo::new(
                StreamTimestamp {
                    callback: callback_ts,
                    device: device_ts,
                },
                underruns > 0,
            );
            if ctl.run_callback() {
                data_callback(&mut data, &info);
            } else {
                continue;
            }
        }

        // wait untill the device can accept data
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let r = unsafe { libc::poll(&mut pfd, 1, 50) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            // fatal error: error callback, then bail out
            error_callback(error_from_io(e));
            break;
        }
        if r == 0 {
            continue; // timeout: loop around and re-check flags
        }

        // if r > 0 then at least one bit in `revents` is set
        if let Err(e) = check_poll_revents(pfd.revents) {
            error_callback(e);
            break;
        }

        // POLLOUT must be set
        match (&fd).write(&buf[filled..]) {
            Ok(n) => {
                filled += n;
                if filled == buf.len() {
                    filled = 0;
                }
            }
            Err(e) => {
                if e.kind() == std::io::ErrorKind::WouldBlock {
                    continue;
                }
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                // any other error is fatal, error callback, then bail
                error_callback(error_from_io(e));
                break;
            }
        }
    }
}

/// The loop for reading and writing duplex data
/// [TODO] Combine into a single polling FD so whatever is ready first can be handled.
pub(super) fn duplex_loop<D, E>(
    fd: File,
    ctl: Arc<Control>,
    in_period_bytes: usize,
    out_period_bytes: usize,
    mut data_callback: D,
    mut error_callback: E,
    sample_format: SampleFormat,
    config: DuplexStreamConfig,
) where
    D: FnMut(&Data, &mut Data, &DuplexCallbackInfo) + Send + 'static,
    E: FnMut(Error) + Send + 'static,
{
    #[cfg(feature = "realtime")]
    if let Err(e) = super::realtime::promote_current_thread() {
        error_callback(e)
    }

    let mut in_buf = vec![0u8; in_period_bytes];
    let mut in_filled = 0;
    let mut out_buf = vec![0u8; out_period_bytes];

    let input_bytes_per_sec = config.sample_rate as u64
        * config.input_channels as u64
        * sample_format.sample_size() as u64;
    let output_bytes_per_sec = config.sample_rate as u64
        * config.output_channels as u64
        * sample_format.sample_size() as u64;

    // Prime the playback ring with one period of silence. Otherwise the first
    // read + callback delays the first write and the device underruns immediately.
    fill_equilibrium(&mut out_buf, sample_format);
    // FreeBSD buffers will always be atleast 2 fragments deep, and this ensures the buffer is ready before the first callback,
    // so the driver doesn't immediately underrun
    for _ in 0..2 {
        let mut primed = 0;
        while primed < out_buf.len() {
            if ctl.is_dropping() {
                return;
            }

            let mut pfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            let r = unsafe { libc::poll(&mut pfd, 1, 50) };
            if r < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                // fatal error: callback, then bail out. return instead of break to avoid retrying in the next loop
                error_callback(error_from_io(e));
                return;
            }
            if r == 0 {
                continue;
            }
            // if r > 0 then at least one bit in `revents` is set
            if let Err(e) = check_poll_revents(pfd.revents) {
                error_callback(e);
                break;
            }

            // POLLOUT must be set
            match (&fd).write(&out_buf[primed..]) {
                Ok(n) => primed += n,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::WouldBlock {
                        continue;
                    }
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    // fatal error: callback, then bail out. return instead of break to avoid retrying in the next loop
                    error_callback(error_from_io(e));
                    return;
                }
            }
        }
    }

    loop {
        if !ctl.wait_for_start() {
            break;
        }

        // Accumulate a full input period
        while in_filled < in_buf.len() {
            if ctl.is_dropping() || !ctl.is_running() {
                return;
            }

            let mut pfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let r = unsafe { libc::poll(&mut pfd, 1, 50) };
            if r < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                // fatal error: callback, bail
                error_callback(error_from_io(e));
                return;
            }
            if r == 0 {
                continue; // timeout: outer loop re-checks pause/stop next pass
            }
            // if r > 0 then at least one bit in `revents` is set
            if let Err(e) = check_poll_revents(pfd.revents) {
                error_callback(e);
                break;
            }

            // POLLIN must be set
            match (&fd).read(&mut in_buf[in_filled..]) {
                Ok(0) => {
                    error_callback(Error::with_message(
                        ErrorKind::DeviceNotAvailable,
                        "Device disconnected unexpectedly",
                    ));
                    return;
                }
                Ok(n) => in_filled += n,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::WouldBlock {
                        continue;
                    }
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }

                    // fatal error: callback, bail.
                    error_callback(error_from_io(e));
                    return;
                }
            }
        }

        // user callback populates the output period
        let callback_ts = clock::now();
        let capture_ts = clock::device_timestamp(&fd, callback_ts, input_bytes_per_sec, true);
        let render_ts = clock::device_timestamp(&fd, callback_ts, output_bytes_per_sec, false);
        fill_equilibrium(&mut out_buf, sample_format);

        let in_samples = in_period_bytes / sample_format.sample_size();
        let out_samples = out_period_bytes / sample_format.sample_size();

        // SAFETY: Both buffers live across the callback, the callback only borrows them
        // (read-only for input via `&Data`, read-write for output via `&mut Data`)
        let in_data =
            unsafe { Data::from_parts(in_buf.as_ptr() as *mut (), in_samples, sample_format) };
        let mut out_data = unsafe {
            Data::from_parts(out_buf.as_mut_ptr() as *mut (), out_samples, sample_format)
        };
        let (underruns, overruns) = get_xruns(&fd).unwrap_or((0, 0));
        let info = DuplexCallbackInfo::new(
            CallbackInfo::new(
                StreamTimestamp {
                    callback: callback_ts,
                    device: capture_ts,
                },
                overruns > 0,
            ),
            CallbackInfo::new(
                StreamTimestamp {
                    callback: callback_ts,
                    device: render_ts,
                },
                underruns > 0,
            ),
        );

        if ctl.run_callback() {
            data_callback(&in_data, &mut out_data, &info);
        } else {
            in_filled = 0;
            continue;
        }

        in_filled = 0;

        // fully drain the output period
        let mut written = 0;
        while written < out_buf.len() {
            if ctl.is_dropping() {
                return;
            }

            let mut pfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            let r = unsafe { libc::poll(&mut pfd, 1, 50) };
            if r < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }

                // fatal error: callback, bail
                error_callback(error_from_io(e));
                return;
            }
            if r == 0 {
                continue;
            }
            // if r > 0 then at least one bit in `revents` is set
            if let Err(e) = check_poll_revents(pfd.revents) {
                error_callback(e);
                break;
            }

            // POLLOUT must be set
            match (&fd).write(&out_buf[written..]) {
                Ok(n) => written += n,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::WouldBlock {
                        continue;
                    }
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }

                    // fatal error: callback, bail
                    error_callback(error_from_io(e));
                    return;
                }
            }
        }
    }
}

/// If there is an error from a pfd, decide what to do, and return
/// that error. If r > 0 then at least one bit in `revents` is set.
///
/// `POLLERR`/`POLLHUP`/`POLLNVAL` are reported regardless of what
/// is put in `events`, so they can, and will, fire on their own,
/// so they're checked first.
fn check_poll_revents(revents: libc::c_short) -> Result<(), Error> {
    if revents & libc::POLLNVAL != 0 {
        // fd isn't open, this shouldn't really be possible, if this ever occurs,
        // something is deeply wrong.
        return Err(Error::with_message(
            ErrorKind::DeviceNotAvailable,
            "Poll: Invalid file descriptor",
        ));
    }
    if revents & libc::POLLERR != 0 {
        // Device reported some mysterious error:
        return Err(Error::with_message(
            ErrorKind::DeviceNotAvailable,
            "Poll: Device reported an error",
        ));
    }
    if revents & libc::POLLHUP != 0 {
        // This seems to be common when, for example, a USB device gets yanked out,
        // the fd stays open but the poll claims its been hung up.
        //
        // Fatal so once again, we let the user know and then bail.
        return Err(Error::with_message(
            ErrorKind::DeviceNotAvailable,
            "Poll: Device hung up (disconnected?)",
        ));
    }

    // No error bits set, given poll returned > 0, and
    // revents only contains requested bits plus any error bits,
    // at least one of the requested events fired, so hand back gladly.
    // aka POLLIN and/or POLLOUT are set (if they were beforehand)
    Ok(())
}

/// The driver may round the rate by a Hz or so (e.g. 48000 -> 47999).
///
/// [NOTE]: This only exists because in my own testing, whenever I tried to
/// open a 48kHz stream, it always gave me 47999Hz.
const RATE_TOLERANCE_HZ: c_int = 2;

pub(super) fn rate_close_enough(asked: c_int, got: c_int) -> bool {
    (asked - got).abs() <= RATE_TOLERANCE_HZ
}

pub(super) fn configure(
    fd: &File,
    config: &StreamConfig,
    fmt: SampleFormat,
    input: bool, // a bool here as it should only be input/output, use `configure_duplex` otherwise. [TODO] unify them?
) -> Result<(usize, FrameCount), Error> {
    // (period_bytes, period_frames)
    let Some(afmt) = formats::afmt_from_sample_format(fmt) else {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!("OSS does not support {fmt}"),
        ));
    };
    let ch = config.channels as c_int;
    let rate = config.sample_rate as c_int;

    // Fragment size first: classic OSS sizes the buffer when the format is fixed.
    if let BufferSize::Fixed(frames) = config.buffer_size {
        let bytes = frames as usize * config.channels as usize * fmt.sample_size();
        let log2 = bytes.next_power_of_two().trailing_zeros() as c_int;
        let arg = (2 << 16) | log2; // 2 fragments, 2^log2 bytes each
        let _ = ioctl_int(fd, syscall::SNDCTL_DSP_SETFRAGMENT, arg); // a hint, so ignore failure
    }

    // Each call writes back what the driver actually chose: reject mismatches.
    if ioctl_int(fd, syscall::SNDCTL_DSP_SETFMT, afmt).map_err(error_from_io)? != afmt {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!("Format: {fmt}/{afmt} was rejected"),
        ));
    }
    if ioctl_int(fd, syscall::SNDCTL_DSP_CHANNELS, ch).map_err(error_from_io)? != ch {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!("Channels: {ch} was rejected"),
        ));
    }
    // if ioctl_int(fd, consts::SNDCTL_DSP_SPEED, rate).map_err(error_from_io)? != rate {
    //     return Err(Error::with_message(ErrorKind::UnsupportedConfig, format!("Sample Rate: {rate} was rejected")));
    // }
    let got = ioctl_int(fd, syscall::SNDCTL_DSP_SPEED, rate).map_err(error_from_io)?;
    if !rate_close_enough(rate, got) {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!("Sample Rate: asked for {rate}, driver gave {got}"),
        ));
    }

    // Read back the real block size
    let mut info = AudioBufInfo::default();
    let req = match input {
        true => syscall::SNDCTL_DSP_GETISPACE,
        false => syscall::SNDCTL_DSP_GETOSPACE,
    };
    ioctl_ptr(fd, req, &mut info).map_err(error_from_io)?;

    let frame_bytes = config.channels as usize * fmt.sample_size();
    let period_frames = (info.fragsize as usize / frame_bytes) as FrameCount;

    Ok((info.fragsize.max(1) as usize, period_frames)) // not a good idea to .max(1)?
}

/// Configure an open device file descriptor for a duplex stream.
///
/// [TODO]: hoist away some duplication between this and `configure`.
///
/// In an ideal world, there wouldn't be a difference between input and output here,
/// and there would be no need to try to squash different input and output buffer sizes
/// into one FrameCount, unfortunately, due to OSS' `COOKED_MODE` (disabling COOKED mode
/// leads to OSS not resampling automatically, which it should), the fragment sizes for
/// input and output can differ due to resampling and asymmetries, to give a single buffer
/// size value for stream.buffer_size(), I use the smallest of input/output, to prevent overruns,
/// but it is only a rough suggestion anyways, it holds no promise. I believe RtAudio/cubeb hit similar
/// roadblocks.
pub(super) fn configure_duplex(
    fd: &File,
    config: &DuplexStreamConfig,
    fmt: SampleFormat,
) -> Result<(usize, usize, FrameCount), Error> {
    let Some(afmt) = formats::afmt_from_sample_format(fmt) else {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!("OSS does not support {fmt}"),
        ));
    };
    if config.input_channels != config.output_channels {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            "OSS duplex requires input_channels == output_channels",
        ));
    }

    let ch = config.output_channels as c_int;
    let rate = config.sample_rate as c_int;

    if let BufferSize::Fixed(frames) = config.buffer_size {
        let bytes = frames as usize * config.output_channels as usize * fmt.sample_size();
        let log2 = bytes.next_power_of_two().trailing_zeros() as c_int;
        let arg = (2 << 16) | log2;
        let _ = ioctl_int(fd, syscall::SNDCTL_DSP_SETFRAGMENT, arg);
    }

    if ioctl_int(fd, syscall::SNDCTL_DSP_SETFMT, afmt).map_err(error_from_io)? != afmt {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!("Format: {fmt}/{afmt} was rejected"),
        ));
    }
    if ioctl_int(fd, syscall::SNDCTL_DSP_CHANNELS, ch).map_err(error_from_io)? != ch {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!("Channels: {ch} was rejected"),
        ));
    }
    let got = ioctl_int(fd, syscall::SNDCTL_DSP_SPEED, rate).map_err(error_from_io)?;
    if !rate_close_enough(rate, got) {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!("Sample Rate: asked for {rate}, driver gave {got}"),
        ));
    }

    let mut in_info = AudioBufInfo::default();
    ioctl_ptr(fd, syscall::SNDCTL_DSP_GETISPACE, &mut in_info).map_err(error_from_io)?;

    let mut out_info = AudioBufInfo::default();
    ioctl_ptr(fd, syscall::SNDCTL_DSP_GETOSPACE, &mut out_info).map_err(error_from_io)?;

    // I assume .max(1) would never cause an issues
    let in_bytes = in_info.fragsize.max(1) as usize;
    let out_bytes = out_info.fragsize.max(1) as usize;

    // one divisor because input and output share both their format and number of channels.
    let frame_bytes = config.output_channels as usize * fmt.sample_size();
    // Cooked mode lets the input and output fragment sizes differ (resampling, asymmetric ring geometry, etc.?).
    // We can't express that through a single .buffer_size() frame count,
    // so report the smaller of the two to avoid overrunning either direction.
    // For a (slightly more detailed) rant on this, see above.
    let period_frames = (in_bytes / frame_bytes).min(out_bytes / frame_bytes) as FrameCount;

    Ok((in_bytes, out_bytes, period_frames))
}
