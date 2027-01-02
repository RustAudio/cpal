//! Background real-time thread promotion.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{self, JoinHandle, Thread},
};

use crate::{
    Error, ErrorKind, FrameCount, SampleRate,
    host::{ErrorCallbackArc, emit_error},
};

#[derive(Clone)]
pub(crate) struct RtPromoteRequester {
    pending_frames: Arc<AtomicU32>,
    handle: Thread,
}

pub(crate) struct RtPromoter {
    requester: RtPromoteRequester,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl RtPromoteRequester {
    /// Hands a promotion request to the background thread; never blocks.
    pub(crate) fn request(&self, frames: FrameCount) {
        self.pending_frames.store(frames, Ordering::Relaxed);
        self.handle.unpark();
    }
}

impl RtPromoter {
    /// Must be called on the thread that will run the audio callbacks: `get_current_thread_info`
    /// captures the calling thread's identity, to promote later from the background thread.
    pub(crate) fn spawn(error_callback: ErrorCallbackArc, rate: SampleRate) -> Option<Self> {
        let thread_info = match audio_thread_priority::get_current_thread_info() {
            Ok(info) => info,
            Err(e) => {
                emit_error(&error_callback, Error::from(e));
                return None;
            }
        };

        let pending_frames = Arc::new(AtomicU32::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let pending_frames_bg = pending_frames.clone();
        let shutdown_bg = shutdown.clone();
        let error_callback_bg = error_callback.clone();

        let join = thread::Builder::new()
            .name("cpal_pw_rt_prom".to_owned())
            .spawn(move || {
                let mut promoted = false;
                loop {
                    if shutdown_bg.load(Ordering::Relaxed) {
                        // Demote before pw::deinit() to prevent spurious SIGXCPU signals.
                        if promoted {
                            if let Err(e) =
                                audio_thread_priority::demote_thread_from_real_time(thread_info)
                            {
                                emit_error(&error_callback_bg, Error::from(e));
                            }
                        }
                        return;
                    }
                    let frames = pending_frames_bg.swap(0, Ordering::Relaxed);
                    if frames != 0 {
                        match audio_thread_priority::promote_thread_to_real_time(
                            thread_info,
                            frames,
                            rate,
                        ) {
                            Ok(_) => promoted = true,
                            Err(e) => emit_error(&error_callback_bg, Error::from(e)),
                        }
                        continue;
                    }
                    thread::park();
                }
            });
        let join = match join {
            Ok(j) => j,
            Err(e) => {
                emit_error(
                    &error_callback,
                    Error::with_message(
                        ErrorKind::ResourceExhausted,
                        format!("failed to create real-time promotion thread: {e}"),
                    ),
                );
                return None;
            }
        };

        let requester = RtPromoteRequester {
            pending_frames,
            handle: join.thread().clone(),
        };

        Some(Self {
            requester,
            shutdown,
            join: Some(join),
        })
    }

    pub(crate) fn requester(&self) -> RtPromoteRequester {
        self.requester.clone()
    }
}

impl Drop for RtPromoter {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.requester.handle.unpark();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
