//! Explicit sync for DMA-BUF frames (PipeWire `SPA_META_SyncTimeline`, DRM timeline syncobjs).
//!
//! Without it, the consumer relies on implicit sync (fences attached to the DMA-BUF), which the
//! NVIDIA driver doesn't provide: mutter only flushes its blit/paint into our buffer and queues it,
//! so `glReadPixels` can read a frame the GPU hasn't finished drawing yet (black or stale areas).
//! With it, mutter attaches an acquire point (signaled when its rendering is done) and waits for
//! our release point before reusing the buffer.
//!
//! We wait for the acquire point on the CPU (the readback is synchronous anyway) and signal the
//! release point on the CPU after the readback. `FLUXSHARE_NO_EXPLICIT_SYNC=1` disables it.

use std::fs::File;
use std::os::fd::{AsRawFd, RawFd};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};

unsafe extern "C" {
    fn ioctl(fd: i32, request: std::ffi::c_ulong, ...) -> i32;
    fn clock_gettime(clock: i32, tp: *mut [i64; 2]) -> i32;
}

const CLOCK_MONOTONIC: i32 = 1;

const fn iowr(nr: u64, size: usize) -> std::ffi::c_ulong {
    ((3 << 30) | ((size as u64) << 16) | ((b'd' as u64) << 8) | nr) as std::ffi::c_ulong
}

#[repr(C)]
struct GetCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
struct Destroy {
    handle: u32,
    pad: u32,
}

#[repr(C)]
struct Handle {
    handle: u32,
    flags: u32,
    fd: i32,
    pad: u32,
}

#[repr(C)]
struct TimelineWait {
    handles: u64,
    points: u64,
    timeout_nsec: i64,
    count_handles: u32,
    flags: u32,
    first_signaled: u32,
    pad: u32,
}

#[repr(C)]
struct TimelineArray {
    handles: u64,
    points: u64,
    count_handles: u32,
    flags: u32,
}

const GET_CAP: std::ffi::c_ulong = iowr(0x0c, size_of::<GetCap>());
const DESTROY: std::ffi::c_ulong = iowr(0xC0, size_of::<Destroy>());
const FD_TO_HANDLE: std::ffi::c_ulong = iowr(0xC2, size_of::<Handle>());
const TIMELINE_WAIT: std::ffi::c_ulong = iowr(0xCA, size_of::<TimelineWait>());
const TIMELINE_SIGNAL: std::ffi::c_ulong = iowr(0xCD, size_of::<TimelineArray>());
const CAP_SYNCOBJ_TIMELINE: u64 = 0x14;
const WAIT_FOR_SUBMIT: u32 = 1 << 1;

/// A DRM render node used to wait on / signal syncobj timeline points.
pub(crate) struct SyncObj {
    node: File,
}

fn check(r: i32, what: &str) -> Result<()> {
    if r == 0 {
        Ok(())
    } else {
        Err(anyhow!("{what}: {}", std::io::Error::last_os_error()))
    }
}

impl SyncObj {
    /// Open the first DRM render node; fails if it lacks timeline syncobjs or if
    /// `FLUXSHARE_NO_EXPLICIT_SYNC` is set.
    pub(crate) fn open() -> Result<Self> {
        ensure!(
            !std::env::var_os("FLUXSHARE_NO_EXPLICIT_SYNC").is_some_and(|v| v != "0"),
            "disabled by FLUXSHARE_NO_EXPLICIT_SYNC"
        );
        let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
            .context("/dev/dri")?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("renderD")))
            .collect();
        nodes.sort();
        let path = nodes.first().ok_or_else(|| anyhow!("no DRM render node"))?;
        let node = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("{path:?}"))?;
        let mut cap = GetCap { capability: CAP_SYNCOBJ_TIMELINE, value: 0 };
        // SAFETY: DRM_IOCTL_GET_CAP with a matching struct.
        check(unsafe { ioctl(node.as_raw_fd(), GET_CAP, &raw mut cap) }, "DRM_CAP_SYNCOBJ_TIMELINE")?;
        ensure!(cap.value != 0, "no timeline syncobj support");
        Ok(Self { node })
    }

    /// Run `f` with a handle for the syncobj `fd`, then free the handle.
    fn with_handle<T>(&self, fd: RawFd, f: impl FnOnce(u32) -> Result<T>) -> Result<T> {
        let mut h = Handle { handle: 0, flags: 0, fd, pad: 0 };
        // SAFETY: DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE with a matching struct.
        check(unsafe { ioctl(self.node.as_raw_fd(), FD_TO_HANDLE, &raw mut h) }, "SYNCOBJ_FD_TO_HANDLE")?;
        let r = f(h.handle);
        let mut d = Destroy { handle: h.handle, pad: 0 };
        // SAFETY: as above; the handle was created just now.
        unsafe { ioctl(self.node.as_raw_fd(), DESTROY, &raw mut d) };
        r
    }

    /// Block until `point` of the timeline `fd` is signaled (at most `timeout`).
    pub(crate) fn wait(&self, fd: RawFd, point: u64, timeout: Duration) -> Result<()> {
        self.with_handle(fd, |mut handle| {
            let mut now = [0i64; 2];
            // SAFETY: `now` is a timespec-sized buffer.
            unsafe { clock_gettime(CLOCK_MONOTONIC, &raw mut now) };
            let mut point = point;
            let mut w = TimelineWait {
                handles: (&raw mut handle) as u64,
                points: (&raw mut point) as u64,
                timeout_nsec: now[0] * 1_000_000_000 + now[1] + timeout.as_nanos() as i64,
                count_handles: 1,
                flags: WAIT_FOR_SUBMIT,
                first_signaled: 0,
                pad: 0,
            };
            // SAFETY: DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT; the arrays are live locals of length 1.
            check(unsafe { ioctl(self.node.as_raw_fd(), TIMELINE_WAIT, &raw mut w) }, "SYNCOBJ_TIMELINE_WAIT")
        })
    }

    /// Signal `point` of the timeline `fd` now.
    pub(crate) fn signal(&self, fd: RawFd, point: u64) -> Result<()> {
        self.with_handle(fd, |mut handle| {
            let mut point = point;
            let mut a = TimelineArray {
                handles: (&raw mut handle) as u64,
                points: (&raw mut point) as u64,
                count_handles: 1,
                flags: 0,
            };
            // SAFETY: DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL; the arrays are live locals of length 1.
            check(unsafe { ioctl(self.node.as_raw_fd(), TIMELINE_SIGNAL, &raw mut a) }, "SYNCOBJ_TIMELINE_SIGNAL")
        })
    }
}
