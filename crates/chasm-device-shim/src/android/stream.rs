//! Live frame streaming from Android Emulator `streamScreenshot` into
//! `chasm-device-capture`'s [`FrameSink`](chasm_device_capture::FrameSink).
//!
//! Primary transport is `Transport::MMAP` (`RGBA8888`, top-down, already
//! upright) backed by a canonicalized file under the run directory sized
//! `w * h * 4`, with automatic fallback to gRPC streaming `RGBA8888`.
//!
//! Streaming is strictly on-demand: `streamScreenshot` is only open while
//! `on_wanted` is `true` and the emulator is live, so hidden/idle costs ~0% CPU.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chasm_device_android::controller::Controller;
use chasm_device_android::proto::{ImageFormat, ImageTransport, MMAP, RGBA8888};
use chasm_device_capture::{ExternalFrame, FrameSink, PixelFormat, ScreenState};
use chasm_run::session_dir::new_run_token;
use futures_lite::future::block_on;

use super::convert;
use super::device::{Inner, now};
use crate::clock::lock;

const RETRY: Duration = Duration::from_millis(500);
const RESIZE_BACKOFF: Duration = Duration::from_millis(100);
const MMAP_PREFIX: &str = "screen-";
const MMAP_SUFFIX: &str = ".mmap";

/// Removes any leftover `screen-*.mmap` files in `run_dir` (e.g. after a prior
/// `SIGKILL`), truncating each before unlinking so no raw frame pixels remain.
pub fn sweep_mmap_files(run_dir: &Path) {
    let Ok(entries) = fs::read_dir(run_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(MMAP_PREFIX) && name.ends_with(MMAP_SUFFIX) {
            let path = entry.path();
            if let Ok(file) = OpenOptions::new().write(true).open(&path) {
                let _ = file.set_len(0);
            }
            let _ = fs::remove_file(&path);
        }
    }
}

/// Computes the MMAP buffer size needed for a display frame, respecting any
/// prior resize requirement.
fn mmap_buffer_len(panel_w: u32, panel_h: u32, min_bytes: usize) -> usize {
    let panel_bytes = (panel_w as usize)
        .saturating_mul(panel_h as usize)
        .saturating_mul(4);
    panel_bytes.max(min_bytes).max(4096)
}

/// RAII mmap backing for Emulator `Transport::MMAP`, zeroed and unlinked on drop.
struct MmapRegion {
    path: PathBuf,
    ptr: *mut libc::c_void,
    len: usize,
}

// SAFETY: The mapped region is owned exclusively by this thread and unmapped on drop.
unsafe impl Send for MmapRegion {}

impl MmapRegion {
    fn create(run_dir: &Path, byte_len: usize) -> io::Result<Self> {
        let dir = fs::canonicalize(run_dir).unwrap_or_else(|_| run_dir.to_path_buf());
        let token = new_run_token().map_err(io::Error::other)?;
        let path = dir.join(format!("{MMAP_PREFIX}{token}{MMAP_SUFFIX}"));
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)?;
        let len = byte_len.max(4096);
        file.set_len(len as u64)?;
        // SAFETY: Valid fd, positive length, MAP_SHARED read/write mapping so
        // `Drop` can zero the backing file before unlinking.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            let _ = fs::remove_file(&path);
            return Err(err);
        }
        Ok(Self { path, ptr, len })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `ptr` is valid for `len` bytes for the lifetime of `self`.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }

    fn handle(&self) -> String {
        format!("file://{}", self.path.display())
    }
}

impl Drop for MmapRegion {
    fn drop(&mut self) {
        // Zero the backing file before unmapping and unlinking so raw pixels
        // never remain on disk after teardown or switching off MMAP.
        // SAFETY: `ptr` and `len` came from `libc::mmap(..., PROT_READ | PROT_WRITE, ...)` in `create`.
        unsafe {
            std::ptr::write_bytes(self.ptr.cast::<u8>(), 0, self.len);
            libc::munmap(self.ptr, self.len);
        }
        let _ = fs::remove_file(&self.path);
    }
}

/// Runs the on-demand frame streaming loop until `device.halt` is set.
pub fn run(device: &Arc<Inner>, sink: FrameSink) {
    sweep_mmap_files(&device.launch.run_dir);
    let mut use_mmap = true;
    let mut min_mmap_bytes = 0usize;
    while !device.halt.is_set() {
        // Sleep until a viewer, recorder, or still wants frames.
        if !wait_until_wanted(device) {
            break;
        }
        let Some(controller) = lock(&device.controller).clone() else {
            sink.set_state(ScreenState::Off);
            device.halt.wait(RETRY);
            continue;
        };

        let (panel_w, panel_h) = device.panel_px();
        let allow_mmap = use_mmap && device.mmap_allowed.load(Ordering::Acquire);

        let result = if allow_mmap {
            stream_mmap(device, &controller, &sink, panel_w, panel_h, min_mmap_bytes)
        } else {
            stream_grpc(device, &controller, &sink, use_mmap)
        };

        match result {
            StreamStop::NotWanted => {}
            StreamStop::SwitchTransport => {}
            StreamStop::Resize(needed) => {
                min_mmap_bytes = min_mmap_bytes.max(needed);
                if !device.halt.is_set() {
                    device.halt.wait(RESIZE_BACKOFF);
                }
            }
            StreamStop::FallbackToGrpc => {
                use_mmap = false;
            }
            StreamStop::Disconnected => {
                if !device.halt.is_set() {
                    device.halt.wait(RETRY);
                }
            }
        }
    }
    sweep_mmap_files(&device.launch.run_dir);
    sink.set_state(ScreenState::Off);
}

enum StreamStop {
    NotWanted,
    SwitchTransport,
    Resize(usize),
    FallbackToGrpc,
    Disconnected,
}

fn wait_until_wanted(device: &Inner) -> bool {
    let mut guard = lock(&device.stream_wake.0);
    while !device.halt.is_set() && !device.frames_wanted.load(Ordering::Acquire) {
        let (g, _) = device
            .stream_wake
            .1
            .wait_timeout(guard, Duration::from_millis(500))
            .unwrap_or_else(|e| e.into_inner());
        guard = g;
    }
    !device.halt.is_set()
}

fn stream_mmap(
    device: &Arc<Inner>,
    controller: &Controller,
    sink: &FrameSink,
    panel_w: u32,
    panel_h: u32,
    min_mmap_bytes: usize,
) -> StreamStop {
    let byte_len = mmap_buffer_len(panel_w, panel_h, min_mmap_bytes);
    let region = match MmapRegion::create(&device.launch.run_dir, byte_len) {
        Ok(r) => r,
        Err(e) => {
            log!("android mmap setup failed, falling back to gRPC: {e}");
            return StreamStop::FallbackToGrpc;
        }
    };

    // Request native dimensions (`0, 0`) so landscape rotations are delivered
    // upright at their rotated resolution rather than scaled into portrait.
    let req = ImageFormat {
        format: RGBA8888,
        width: 0,
        height: 0,
        display: 0,
        rotation: None,
        transport: Some(ImageTransport {
            channel: MMAP,
            handle: region.handle(),
        }),
    };

    let mut responses = match block_on(controller.stream_screenshot(req)) {
        Ok(r) => r,
        Err(e) => {
            log!("android MMAP streamScreenshot failed, falling back to gRPC: {e}");
            return StreamStop::FallbackToGrpc;
        }
    };

    let mut checked_nonzero = false;
    while !device.halt.is_set() && device.frames_wanted.load(Ordering::Acquire) {
        if !device.mmap_allowed.load(Ordering::Acquire) {
            return StreamStop::SwitchTransport;
        }
        let next = block_on(next_or_wake(device, &mut responses, true, true));
        match next {
            NextItem::NotWanted => return StreamStop::NotWanted,
            NextItem::ModeChanged => return StreamStop::SwitchTransport,
            NextItem::End => {
                if !checked_nonzero {
                    log!("android MMAP stream ended before first frame, falling back to gRPC");
                    return StreamStop::FallbackToGrpc;
                }
                return StreamStop::Disconnected;
            }
            NextItem::Frame(image) => {
                if !device.mmap_allowed.load(Ordering::Acquire) {
                    return StreamStop::SwitchTransport;
                }
                let Some(fmt) = image.format else {
                    continue;
                };
                let (w, h) = (fmt.width, fmt.height);
                if w == 0 || h == 0 {
                    continue;
                }
                let needed = (w as usize).saturating_mul(h as usize).saturating_mul(4);
                if needed > region.len {
                    // Display dimensions grew; recreate mmap file at new size.
                    return StreamStop::Resize(needed);
                }
                let pixels = &region.as_slice()[..needed];
                if !checked_nonzero {
                    checked_nonzero = true;
                    // If the first MMAP frame is completely empty, fall back to gRPC.
                    if pixels.iter().all(|&b| b == 0) {
                        log!("android MMAP buffer all-zero on first frame, falling back to gRPC");
                        return StreamStop::FallbackToGrpc;
                    }
                }
                push_image(device, sink, w, h, fmt.rotation.map(|r| r.rotation), pixels);
            }
        }
    }
    StreamStop::NotWanted
}

fn stream_grpc(
    device: &Arc<Inner>,
    controller: &Controller,
    sink: &FrameSink,
    can_use_mmap: bool,
) -> StreamStop {
    let req = ImageFormat {
        format: RGBA8888,
        width: 0,
        height: 0,
        display: 0,
        rotation: None,
        transport: None,
    };
    let mut responses = match block_on(controller.stream_screenshot(req)) {
        Ok(r) => r,
        Err(_) => return StreamStop::Disconnected,
    };

    while !device.halt.is_set() && device.frames_wanted.load(Ordering::Acquire) {
        if can_use_mmap && device.mmap_allowed.load(Ordering::Acquire) {
            return StreamStop::SwitchTransport;
        }
        let next = block_on(next_or_wake(device, &mut responses, false, can_use_mmap));
        match next {
            NextItem::NotWanted => return StreamStop::NotWanted,
            NextItem::ModeChanged => return StreamStop::SwitchTransport,
            NextItem::End => return StreamStop::Disconnected,
            NextItem::Frame(image) => {
                let Some(fmt) = image.format else {
                    continue;
                };
                let (w, h) = (fmt.width, fmt.height);
                let needed = (w as usize).saturating_mul(h as usize).saturating_mul(4);
                if w == 0 || h == 0 || image.image.len() < needed {
                    continue;
                }
                push_image(
                    device,
                    sink,
                    w,
                    h,
                    fmt.rotation.map(|r| r.rotation),
                    &image.image[..needed],
                );
            }
        }
    }
    StreamStop::NotWanted
}

fn push_image(
    device: &Inner,
    sink: &FrameSink,
    width: u32,
    height: u32,
    raw_rotation: Option<i32>,
    pixels: &[u8],
) {
    let android_ori = convert::proto_to_android_orientation(raw_rotation.unwrap_or(0));
    if device.set_orientation(android_ori) {
        lock(&device.guard).invalidate(now());
    }
    sink.set_state(ScreenState::Live);
    let _ = sink.push_frame(ExternalFrame {
        screen: 0,
        width,
        height,
        stride: (width as usize) * 4,
        format: PixelFormat::Rgba8,
        orientation: convert::android_to_capture_orientation(android_ori),
        already_upright: true,
        pixels,
        captured_ns: None,
    });
}

enum NextItem {
    Frame(chasm_device_android::proto::Image),
    NotWanted,
    ModeChanged,
    End,
}

async fn next_or_wake(
    device: &Inner,
    responses: &mut chasm_device_android::controller::Responses<chasm_device_android::proto::Image>,
    in_mmap: bool,
    can_use_mmap: bool,
) -> NextItem {
    let read = async {
        match responses.next().await {
            Ok(Some(img)) => NextItem::Frame(img),
            _ => NextItem::End,
        }
    };
    let poll_cancel = async {
        loop {
            async_io::Timer::after(Duration::from_millis(50)).await;
            if device.halt.is_set() || !device.frames_wanted.load(Ordering::Acquire) {
                return NextItem::NotWanted;
            }
            let want_mmap = can_use_mmap && device.mmap_allowed.load(Ordering::Acquire);
            if want_mmap != in_mmap {
                return NextItem::ModeChanged;
            }
        }
    };
    futures_lite::future::or(read, poll_cancel).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mmap_region_zeroes_and_unlinks_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let region = MmapRegion::create(dir.path(), 4096).expect("create mmap");
        let path = region.path.clone();
        assert!(path.exists());
        // Keep an extra open fd to verify the backing bytes are zeroed on drop.
        let verify_file = fs::File::open(&path).expect("open backing file");
        unsafe {
            std::ptr::write_bytes(region.ptr.cast::<u8>(), 0xAB, 4096);
        }
        drop(region);
        assert!(!path.exists(), "screen-*.mmap must be unlinked on drop");
        let mut buf = vec![0u8; 4096];
        use std::io::Read;
        (&verify_file).read_exact(&mut buf).expect("read zeroed");
        assert!(buf.iter().all(|&b| b == 0), "mmap backing must be zeroed");
    }

    #[test]
    fn sweep_mmap_files_removes_only_screen_mmaps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let leftover = dir.path().join("screen-abc123.mmap");
        let other = dir.path().join("journal.log");
        fs::write(&leftover, b"secret-frame-bytes").unwrap();
        fs::write(&other, b"keep-me").unwrap();
        sweep_mmap_files(dir.path());
        assert!(!leftover.exists());
        assert_eq!(fs::read(&other).unwrap(), b"keep-me");
    }

    #[test]
    fn mmap_buffer_len_handles_rotation_and_resize() {
        let portrait = mmap_buffer_len(1080, 2400, 0);
        let landscape = mmap_buffer_len(2400, 1080, 0);
        assert_eq!(portrait, landscape);
        assert_eq!(portrait, 1080 * 2400 * 4);
        let resized = mmap_buffer_len(1080, 2400, 16_000_000);
        assert_eq!(resized, 16_000_000);
    }
}
