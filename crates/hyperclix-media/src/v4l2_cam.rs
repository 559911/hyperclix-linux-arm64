//! V4L2 output backend for the virtual webcam (`v4l2loopback` sink).
//!
//! Most Linux applications (browsers, conferencing tools, OBS) enumerate cameras
//! through V4L2 `/dev/video*` nodes or the PipeWire Camera portal, not arbitrary
//! PipeWire `Video/Source` client streams. When a `v4l2loopback` device labelled
//! for HyperClix is present (`modprobe v4l2loopback video_nr=10
//! card_label="HyperClix Camera" exclusive_caps=1`), this backend writes decoded
//! NV12/I420 frames into it so those applications see the phone/tablet camera.
//!
//! ABI constants below were verified with the target sysroot's
//! `<linux/videodev2.h>` on aarch64 (glibc 2.39).

use crate::{Result, VideoPixelFormat};
use anyhow::anyhow;
use std::{
    ffi::CString,
    fs::OpenOptions,
    os::fd::{AsRawFd, RawFd},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

// ioctl request codes from <linux/videodev2.h> (aarch64, 64-bit time_t).
const VIDIOC_QUERYCAP: u64 = 0x8068_5600;
const VIDIOC_S_FMT: u64 = 0xc0d0_5605;
const VIDIOC_REQBUFS: u64 = 0xc014_5608;
const VIDIOC_QUERYBUF: u64 = 0xc058_5609;
const VIDIOC_QBUF: u64 = 0xc058_560f;
const VIDIOC_DQBUF: u64 = 0xc058_5611;
const VIDIOC_STREAMON: u64 = 0x4004_5612;
const VIDIOC_STREAMOFF: u64 = 0x4004_5613;

const V4L2_CAP_VIDEO_OUTPUT: u32 = 0x0000_0002;
const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
const V4L2_MEMORY_MMAP: u32 = 1;
const V4L2_PIX_FMT_NV12: u32 = 0x3231_564e;
const V4L2_FIELD_NONE: u32 = 1;
const V4L2_BUF_FLAG_DONE: u32 = 0x0000_0080;

const BUF_COUNT: u32 = 4;
const CARD_LABEL: &[u8] = b"HyperClix Camera";

#[repr(C)]
#[derive(Default)]
struct V4l2Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

/// Matches C `struct v4l2_format`: `u32 type`, 4 bytes padding, then a 200-byte
/// union at offset 8 (aligned to 8 due to pointer members in `v4l2_window`),
/// total 208 bytes. A plain `[u8; 204]` after `type_` would put `fmt` at offset 4
/// with align 4, shifting every `pix` field by 4 bytes on the kernel ABI.
#[repr(C, align(8))]
struct V4l2Format {
    type_: u32,
    _pad: [u8; 4],
    fmt: [u8; 200],
}

impl Default for V4l2Format {
    fn default() -> Self {
        Self {
            type_: 0,
            _pad: [0u8; 4],
            fmt: [0u8; 200],
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct V4l2RequestBuffers {
    count: u32,
    type_: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Default)]
struct V4l2Timeval {
    tv_sec: i64,
    tv_usec: i64,
}

#[repr(C)]
#[derive(Default)]
struct V4l2Timecode {
    type_: u32,
    flags: u32,
    frames: u8,
    seconds: u8,
    minutes: u8,
    hours: u8,
    userbits: [u8; 4],
}

#[repr(C)]
#[derive(Default)]
struct V4l2Buffer {
    index: u32,
    type_: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    timestamp: V4l2Timeval,
    timecode: V4l2Timecode,
    sequence: u32,
    memory: u32,
    m: usize, // union { offset: u32, userptr: usize, planes: *mut ..., fd: i32 }
    length: u32,
    reserved2: u32,
    request_fd: i32,
}

struct Mapping {
    ptr: *mut u8,
    len: usize,
}

unsafe impl Send for Mapping {}

struct Device {
    fd: RawFd,
    mappings: Vec<Mapping>,
    streaming: bool,
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            if self.streaming {
                let mut t = V4L2_BUF_TYPE_VIDEO_OUTPUT;
                libc::ioctl(self.fd, VIDIOC_STREAMOFF, &mut t);
            }
            for m in self.mappings.drain(..) {
                libc::munmap(m.ptr as *mut libc::c_void, m.len);
            }
            libc::close(self.fd);
        }
    }
}

fn cstr_bytes(arr: &[u8]) -> &[u8] {
    let end = arr.iter().position(|&b| b == 0).unwrap_or(arr.len());
    &arr[..end]
}

/// Find a `v4l2loopback` output device whose card label matches HyperClix.
fn find_device() -> Option<String> {
    for idx in 0..64 {
        let path = format!("/dev/video{idx}");
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        let mut cap = V4l2Capability::default();
        // SAFETY: cap is a valid V4l2Capability matching VIDIOC_QUERYCAP ABI.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_QUERYCAP, &mut cap) };
        if rc < 0 {
            continue;
        }
        let driver = cstr_bytes(&cap.driver);
        let card = cstr_bytes(&cap.card);
        let is_loopback = driver == b"v4l2loopback";
        let matches = card.windows(CARD_LABEL.len()).any(|w| w == CARD_LABEL);
        if is_loopback && matches && (cap.capabilities & V4L2_CAP_VIDEO_OUTPUT) != 0 {
            return Some(path);
        }
    }
    None
}

pub(super) struct V4l2Camera {
    pub(super) width: u32,
    pub(super) height: u32,
    streaming: Arc<AtomicBool>,
    latest: Arc<Mutex<FrameSlot>>,
    tx: std::sync::mpsc::SyncSender<Cmd>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct FrameSlot {
    format: Option<VideoPixelFormat>,
    data: Vec<u8>,
}

enum Cmd {
    Frame,
    Quit,
}

impl V4l2Camera {
    /// Returns `None` when no matching `v4l2loopback` device exists (caller falls back to PipeWire).
    pub(super) fn new(name: &str, width: u32, height: u32) -> Option<Self> {
        let _ = name;
        let path = find_device()?;
        let cpath = CString::new(path.as_str()).ok()?;
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
        if fd < 0 {
            return None;
        }
        let mut dev = Device {
            fd,
            mappings: Vec::new(),
            streaming: false,
        };
        if let Err(err) = init_device(&mut dev, width, height) {
            tracing::warn!("[v4l2-cam] init {path} failed: {err:#}");
            return None;
        }
        tracing::info!("[v4l2-cam] virtual camera ready on {path} ({width}x{height} NV12)");

        // Bounded notify queue: `latest` always holds the newest frame, so a
        // pending `Cmd::Frame` notification is enough. A capacity-1 sync channel
        // prevents unbounded growth when the decode input outruns the V4L2 sink.
        let (tx, rx) = std::sync::mpsc::sync_channel::<Cmd>(1);
        let streaming = Arc::new(AtomicBool::new(true));
        let latest = Arc::new(Mutex::new(FrameSlot::default()));
        let st_cb = Arc::clone(&streaming);
        let latest_cb = Arc::clone(&latest);
        let thread = thread::Builder::new()
            .name("hyperclix-v4l2-cam".into())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        Cmd::Frame => {
                            let (fmt, frame) = {
                                let slot = latest_cb.lock().unwrap();
                                (slot.format, slot.data.clone())
                            };
                            if let Some(fmt) = fmt {
                                push_frame(&mut dev, fmt, &frame, width, height);
                            }
                        }
                        Cmd::Quit => break,
                    }
                }
                st_cb.store(false, Ordering::Release);
            })
            .ok()?;
        Some(Self {
            width,
            height,
            streaming,
            latest,
            tx,
            thread: Some(thread),
        })
    }

    pub(super) fn write(&self, format: VideoPixelFormat, packed: &[u8]) {
        if !self.streaming.load(Ordering::Acquire) {
            return;
        }
        {
            let mut slot = self.latest.lock().unwrap();
            slot.format = Some(format);
            slot.data.clear();
            slot.data.extend_from_slice(packed);
        }
        // If a Frame notification is already queued, drop this one: `latest`
        // already holds the newest frame, so the worker will pick it up.
        let _ = self.tx.try_send(Cmd::Frame);
    }
}

impl Drop for V4l2Camera {
    fn drop(&mut self) {
        self.streaming.store(false, Ordering::Release);
        // Never block on a full bounded channel; dropping `self.tx` at the end of
        // `drop` closes the channel so the worker exits even if Quit was not queued.
        let _ = self.tx.try_send(Cmd::Quit);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn init_device(dev: &mut Device, width: u32, height: u32) -> Result<()> {
    let size = yuv420_frame_size(width, height);
    let mut fmt = V4l2Format {
        type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
        ..Default::default()
    };
    // SAFETY: first 48 bytes of fmt.fmt overlay a V4l2PixFormat; layout verified against videodev2.h.
    let pix = unsafe { &mut *(fmt.fmt.as_mut_ptr() as *mut V4l2PixFormat) };
    pix.width = width;
    pix.height = height;
    pix.pixelformat = V4L2_PIX_FMT_NV12;
    pix.field = V4L2_FIELD_NONE;
    pix.bytesperline = width;
    pix.sizeimage = size as u32;
    // SAFETY: fmt matches VIDIOC_S_FMT ABI (208 bytes).
    let rc = unsafe { libc::ioctl(dev.fd, VIDIOC_S_FMT, &mut fmt) };
    if rc < 0 {
        return Err(anyhow!("VIDIOC_S_FMT failed: {}", std::io::Error::last_os_error()));
    }
    let actual = unsafe { *(fmt.fmt.as_ptr() as *const V4l2PixFormat) };
    if actual.pixelformat != V4L2_PIX_FMT_NV12 || actual.width != width || actual.height != height {
        return Err(anyhow!(
            "v4l2loopback rejected NV12 {width}x{height}: got {:#x} {}x{}",
            actual.pixelformat, actual.width, actual.height
        ));
    }

    let mut req = V4l2RequestBuffers {
        count: BUF_COUNT,
        type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
        memory: V4L2_MEMORY_MMAP,
        ..Default::default()
    };
    // SAFETY: req matches VIDIOC_REQBUFS ABI (20 bytes).
    let rc = unsafe { libc::ioctl(dev.fd, VIDIOC_REQBUFS, &mut req) };
    if rc < 0 {
        return Err(anyhow!("VIDIOC_REQBUFS failed: {}", std::io::Error::last_os_error()));
    }
    for i in 0..req.count {
        let mut buf = V4l2Buffer {
            index: i,
            type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
            memory: V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        // SAFETY: buf matches VIDIOC_QUERYBUF ABI (88 bytes).
        let rc = unsafe { libc::ioctl(dev.fd, VIDIOC_QUERYBUF, &mut buf) };
        if rc < 0 {
            return Err(anyhow!("VIDIOC_QUERYBUF failed: {}", std::io::Error::last_os_error()));
        }
        let len = buf.length as usize;
        // SAFETY: mmap a kernel-exported buffer of `len` bytes.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                dev.fd,
                buf.m as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(anyhow!("mmap failed: {}", std::io::Error::last_os_error()));
        }
        dev.mappings.push(Mapping {
            ptr: ptr as *mut u8,
            len,
        });
        // SAFETY: buf offset from QUERYBUF, queue all buffers before STREAMON.
        let rc = unsafe { libc::ioctl(dev.fd, VIDIOC_QBUF, &mut buf) };
        if rc < 0 {
            return Err(anyhow!("VIDIOC_QBUF failed: {}", std::io::Error::last_os_error()));
        }
    }
    let mut t = V4L2_BUF_TYPE_VIDEO_OUTPUT;
    // SAFETY: t is an int buf type for VIDIOC_STREAMON.
    let rc = unsafe { libc::ioctl(dev.fd, VIDIOC_STREAMON, &mut t) };
    if rc < 0 {
        return Err(anyhow!("VIDIOC_STREAMON failed: {}", std::io::Error::last_os_error()));
    }
    dev.streaming = true;
    Ok(())
}

fn push_frame(dev: &mut Device, fmt: VideoPixelFormat, src: &[u8], width: u32, height: u32) {
    let mut buf = V4l2Buffer {
        type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
        memory: V4L2_MEMORY_MMAP,
        ..Default::default()
    };
    // SAFETY: buf matches VIDIOC_DQBUF ABI (88 bytes).
    let rc = unsafe { libc::ioctl(dev.fd, VIDIOC_DQBUF, &mut buf) };
    if rc < 0 {
        return;
    }
    let idx = buf.index as usize;
    if let Some(m) = dev.mappings.get(idx) {
        unsafe {
            let dst = std::slice::from_raw_parts_mut(m.ptr, m.len);
            let size = yuv420_frame_size(width, height).min(dst.len());
            write_nv12(&mut dst[..size], src, fmt, width, height);
            buf.bytesused = size as u32;
            buf.flags &= !V4L2_BUF_FLAG_DONE;
        }
    }
    // SAFETY: re-queue the filled buffer for the next frame.
    let rc = unsafe { libc::ioctl(dev.fd, VIDIOC_QBUF, &mut buf) };
    if rc < 0 {
        tracing::debug!("[v4l2-cam] VIDIOC_QBUF failed: {}", std::io::Error::last_os_error());
    }
}

fn yuv420_frame_size(width: u32, height: u32) -> usize {
    let w = width as usize;
    let h = height as usize;
    w * h + w.div_ceil(2) * h.div_ceil(2) * 2
}

/// Convert packed NV12 or I420 into NV12 (Y plane + interleaved UV).
fn write_nv12(dst: &mut [u8], src: &[u8], fmt: VideoPixelFormat, width: u32, height: u32) {
    let y_len = (width as usize) * (height as usize);
    let chroma = width.div_ceil(2) as usize * height.div_ceil(2) as usize;
    if dst.len() < y_len + chroma * 2 || src.len() < y_len + chroma * 2 {
        dst.fill(0);
        return;
    }
    match fmt {
        VideoPixelFormat::Nv12 => {
            dst[..y_len + chroma * 2].copy_from_slice(&src[..y_len + chroma * 2]);
        }
        VideoPixelFormat::Yuv420p => {
            dst[..y_len].copy_from_slice(&src[..y_len]);
            let (u, v) = src[y_len..].split_at(chroma);
            for i in 0..chroma {
                dst[y_len + i * 2] = u[i];
                dst[y_len + i * 2 + 1] = v[i];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v4l2_struct_sizes_match_abi() {
        assert_eq!(std::mem::size_of::<V4l2Capability>(), 104);
        assert_eq!(std::mem::size_of::<V4l2PixFormat>(), 48);
        assert_eq!(std::mem::size_of::<V4l2Format>(), 208);
        assert_eq!(std::mem::align_of::<V4l2Format>(), 8);
        assert_eq!(std::mem::offset_of!(V4l2Format, fmt), 8);
        assert_eq!(std::mem::size_of::<V4l2RequestBuffers>(), 20);
        assert_eq!(std::mem::size_of::<V4l2Buffer>(), 88);
    }

    #[test]
    fn i420_to_nv12_conversion() {
        let w = 4u32;
        let h = 2u32;
        // I420: 8 Y + 2 U + 2 V
        let src = [10, 11, 12, 13, 14, 15, 16, 17, 100, 200, 101, 201];
        let mut dst = vec![0u8; 12];
        write_nv12(&mut dst, &src, VideoPixelFormat::Yuv420p, w, h);
        // U=[100,200], V=[101,201] -> NV12 interleaved UV=[100,101,200,201]
        assert_eq!(dst, [10, 11, 12, 13, 14, 15, 16, 17, 100, 101, 200, 201]);
    }
}
