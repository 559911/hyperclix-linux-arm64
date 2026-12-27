//! PulseAudio full-duplex 16 kHz / 16-bit mono PCM I/O for cross-device voice calls.
//!
//! The host (Kylin V10) owns the real microphone and speakers through PulseAudio
//! 13.99.1; its PipeWire 0.3.19 daemon only exposes a `Dummy` node and no audio
//! devices. Using PipeWire streams for call audio therefore silently connects to
//! the dummy sink/source (no sound in either direction). We talk to PulseAudio
//! directly via `libpulse-simple` over the host's Unix socket instead.

use super::codec::{CALL_FRAME_BYTES, CALL_SAMPLE_RATE};
use crate::Result;
use anyhow::{Context, anyhow};
use std::{
    collections::VecDeque,
    ffi::c_void,
    os::raw::c_char,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    thread,
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

const MAX_PLAYBACK_BUFFER_BYTES: usize = CALL_FRAME_BYTES * 8; // ~160 ms ceiling

// libpulse-simple C ABI (pa_simple opaque handle + pa_sample_spec).
#[repr(C)]
#[derive(Clone, Copy)]
struct PaSampleSpec {
    format: u32, // PA_SAMPLE_S16LE = 2
    rate: u32,
    channels: u8,
}

const PA_SAMPLE_S16LE: u32 = 2;
const PA_STREAM_PLAYBACK: i32 = 1;
const PA_STREAM_RECORD: i32 = 2;

#[link(name = "pulse-simple")]
unsafe extern "C" {
    fn pa_simple_new(
        server: *const c_char,
        name: *const c_char,
        dir: i32,
        dev: *const c_char,
        stream_name: *const c_char,
        ss: *const PaSampleSpec,
        map: *const c_void,
        attr: *const c_void,
        error: *mut i32,
    ) -> *mut c_void;
    fn pa_simple_write(
        s: *mut c_void,
        data: *const c_void,
        bytes: usize,
        error: *mut i32,
    ) -> i32;
    fn pa_simple_read(s: *mut c_void, data: *mut c_void, bytes: usize, error: *mut i32) -> i32;
    fn pa_simple_free(s: *mut c_void);
}

fn pa_error(err: i32) -> String {
    // libpulse error code -> symbolic name (pa_strerror is in libpulse, avoid extra link).
    match err {
        -1 => "PA_ERR_ACCESS".into(),
        -2 => "PA_ERR_COMMAND".into(),
        -3 => "PA_ERR_INVALID".into(),
        -4 => "PA_ERR_UNKNOWN".into(),
        -5 => "PA_ERR_NOENTITY".into(),
        -6 => "PA_ERR_CONNECTIONREFUSED".into(),
        -7 => "PA_ERR_PROTOCOL".into(),
        -8 => "PA_ERR_TIMEOUT".into(),
        -9 => "PA_ERR_AUTHKEY".into(),
        -11 => "PA_ERR_INTERNAL".into(),
        -12 => "PA_ERR_CONNECTIONTERMINATED".into(),
        -13 => "PA_ERR_KILLED".into(),
        -14 => "PA_ERR_INVALIDSERVER".into(),
        -15 => "PA_ERR_MODINITFAILED".into(),
        -16 => "PA_ERR_BADSTATE".into(),
        -17 => "PA_ERR_NODATA".into(),
        -20 => "PA_ERR_TOOLARGE".into(),
        -24 => "PA_ERR_NOTSUPPORTED".into(),
        other => format!("PA_ERR({other})"),
    }
}

fn open_pa_stream(dir: i32, stream_name: *const c_char) -> Result<*mut c_void> {
    let ss = PaSampleSpec {
        format: PA_SAMPLE_S16LE,
        rate: CALL_SAMPLE_RATE,
        channels: 1,
    };
    let mut err = 0i32;
    // SAFETY: all pointers are valid for the call; server/dev/map/attr are NULL (defaults).
    let handle = unsafe {
        pa_simple_new(
            std::ptr::null(),
            b"HyperClix Call\0".as_ptr() as *const c_char,
            dir,
            std::ptr::null(),
            stream_name,
            &ss,
            std::ptr::null(),
            std::ptr::null(),
            &mut err,
        )
    };
    if handle.is_null() {
        return Err(anyhow!("PulseAudio pa_simple_new failed: {}", pa_error(err)));
    }
    Ok(handle)
}

struct PaStreamHandle {
    stopped: Arc<AtomicBool>,
    done: std_mpsc::Receiver<()>,
}

impl Drop for PaStreamHandle {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        // Wait with a bound: normally the reader/writer observes `stopped` within
        // one 20 ms frame and signals `done`. If PulseAudio is hung, an unbounded
        // `join()` here would permanently block a tokio worker when dropped from an
        // aborted call task; time out and detach instead.
        let _ = self.done.recv_timeout(Duration::from_millis(500));
    }
}

/// Stops the background OS thread if an async `start()` is cancelled before it
/// hands ownership of `stopped` to a `PaStreamHandle`.
struct CancelStop {
    stopped: Arc<AtomicBool>,
    armed: bool,
}
impl Drop for CancelStop {
    fn drop(&mut self) {
        if self.armed {
            self.stopped.store(true, Ordering::Release);
        }
    }
}

/// PulseAudio voice call playback stream (S16LE 16 kHz mono -> host default sink).
pub struct CallAudioOutput {
    ring: Arc<Mutex<VecDeque<u8>>>,
    _handle: PaStreamHandle,
}

impl CallAudioOutput {
    pub async fn start() -> Result<Self> {
        let ring = Arc::new(Mutex::new(VecDeque::with_capacity(
            MAX_PLAYBACK_BUFFER_BYTES,
        )));
        let ring_cb = Arc::clone(&ring);
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_cb = Arc::clone(&stopped);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
        let (done_tx, done_rx) = std_mpsc::channel();
        let mut cancel = CancelStop {
            stopped: Arc::clone(&stopped),
            armed: true,
        };

        let thread = thread::Builder::new()
            .name("hyperclix-call-out".into())
            .spawn(move || {
                let _done = done_tx;
                let mut ready = Some(ready_tx);
                let handle = match open_pa_stream(PA_STREAM_PLAYBACK, b"HyperClix Call Speaker\0".as_ptr()) {
                    Ok(h) => h,
                    Err(err) => {
                        if let Some(tx) = ready.take() {
                            let _ = tx.send(Err(err));
                        }
                        return;
                    }
                };
                if let Some(tx) = ready.take() {
                    let _ = tx.send(Ok(()));
                }
                while !stopped_cb.load(Ordering::Acquire) {
                    // Zero-filled frame acts as silence during underrun, keeping the audio clock running.
                    let mut frame = [0u8; CALL_FRAME_BYTES];
                    {
                        let mut q = ring_cb.lock().unwrap();
                        let avail = q.len().min(CALL_FRAME_BYTES);
                        for b in &mut frame[..avail] {
                            *b = q.pop_front().unwrap_or(0);
                        }
                    }
                    let mut err = 0i32;
                    // SAFETY: `handle` is a live pa_simple pointer owned by this thread.
                    let rc = unsafe {
                        pa_simple_write(
                            handle,
                            frame.as_ptr() as *const c_void,
                            frame.len(),
                            &mut err,
                        )
                    };
                    if rc < 0 {
                        tracing::warn!(
                            "[call-audio] PulseAudio playback write failed: {}",
                            pa_error(err)
                        );
                        break;
                    }
                }
                // SAFETY: no other thread touches `handle` after join.
                unsafe { pa_simple_free(handle) };
            })
            .context("spawn PulseAudio playback thread")?;

        ready_rx
            .await
            .context("PulseAudio playback init interrupted")??;
        cancel.armed = false;
        drop(thread);
        Ok(Self {
            ring,
            _handle: PaStreamHandle {
                stopped,
                done: done_rx,
            },
        })
    }

    pub fn push_pcm(&self, pcm: &[u8]) {
        let mut q = self.ring.lock().unwrap();
        if q.len() + pcm.len() > MAX_PLAYBACK_BUFFER_BYTES {
            let overflow = (q.len() + pcm.len() - MAX_PLAYBACK_BUFFER_BYTES) & !1;
            let drop_bytes = overflow.min(q.len());
            q.drain(..drop_bytes);
        }
        q.extend(pcm);
    }
}

/// PulseAudio voice call microphone capture emitting fixed 640-byte (20 ms) S16LE frames.
pub struct CallAudioInput {
    _handle: PaStreamHandle,
}

impl CallAudioInput {
    pub async fn start(muted: Arc<AtomicBool>) -> Result<(Self, mpsc::Receiver<Vec<u8>>)> {
        let (frame_tx, frame_rx) = mpsc::channel::<Vec<u8>>(32);
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_cb = Arc::clone(&stopped);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
        let (done_tx, done_rx) = std_mpsc::channel();
        let mut cancel = CancelStop {
            stopped: Arc::clone(&stopped),
            armed: true,
        };

        let thread = thread::Builder::new()
            .name("hyperclix-call-in".into())
            .spawn(move || {
                let _done = done_tx;
                let mut ready = Some(ready_tx);
                let handle = match open_pa_stream(PA_STREAM_RECORD, b"HyperClix Call Microphone\0".as_ptr()) {
                    Ok(h) => h,
                    Err(err) => {
                        if let Some(tx) = ready.take() {
                            let _ = tx.send(Err(err));
                        }
                        return;
                    }
                };
                if let Some(tx) = ready.take() {
                    let _ = tx.send(Ok(()));
                }
                let mut frame = [0u8; CALL_FRAME_BYTES];
                while !stopped_cb.load(Ordering::Acquire) {
                    let mut err = 0i32;
                    // SAFETY: `handle` is a live pa_simple pointer owned by this thread;
                    // pa_simple_read blocks until exactly CALL_FRAME_BYTES are read (~20 ms).
                    let rc = unsafe {
                        pa_simple_read(
                            handle,
                            frame.as_mut_ptr() as *mut c_void,
                            frame.len(),
                            &mut err,
                        )
                    };
                    if rc < 0 {
                        tracing::warn!("[call-audio] PulseAudio capture read failed: {}", pa_error(err));
                        break;
                    }
                    let mut out = frame.to_vec();
                    if muted.load(Ordering::Acquire) {
                        out.fill(0);
                    }
                    if frame_tx.try_send(out).is_err() {
                        // Consumer gone; keep draining to avoid blocking PulseAudio.
                    }
                }
                // SAFETY: no other thread touches `handle` after join.
                unsafe { pa_simple_free(handle) };
            })
            .context("spawn PulseAudio capture thread")?;

        ready_rx
            .await
            .context("PulseAudio capture init interrupted")??;
        cancel.armed = false;
        drop(thread);
        Ok((
            Self {
                _handle: PaStreamHandle {
                    stopped,
                    done: done_rx,
                },
            },
            frame_rx,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live diagnostic against the host PulseAudio server. Run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn pulseaudio_call_io_live() {
        let h_in = open_pa_stream(PA_STREAM_RECORD, b"HyperClix Call Microphone\0".as_ptr())
            .expect("open PulseAudio capture");
        let mut buf = [0u8; CALL_FRAME_BYTES];
        let mut err = 0i32;
        let rc = unsafe { pa_simple_read(h_in, buf.as_mut_ptr() as *mut c_void, buf.len(), &mut err) };
        eprintln!("[diag] capture read rc={rc} err={err} ({})", pa_error(err));
        unsafe { pa_simple_free(h_in) };
        assert_eq!(rc, 0);

        let h_out = open_pa_stream(PA_STREAM_PLAYBACK, b"HyperClix Call Speaker\0".as_ptr())
            .expect("open PulseAudio playback");
        let mut err = 0i32;
        let rc = unsafe { pa_simple_write(h_out, buf.as_ptr() as *const c_void, buf.len(), &mut err) };
        eprintln!("[diag] playback write rc={rc} err={err} ({})", pa_error(err));
        unsafe { pa_simple_free(h_out) };
        assert_eq!(rc, 0);
    }
}
