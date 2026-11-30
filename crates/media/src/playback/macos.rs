use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use super::*;

const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
const SAMPLES: usize = (RATE / 100 * CHANNELS) as usize;
const MAX_SAMPLES: usize = SAMPLES * 20;

type Queue = *mut c_void;

#[repr(C)]
struct StreamDescription {
    sample_rate: f64,
    format: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct Buffer {
    capacity: u32,
    data: *mut c_void,
    size: u32,
    user_data: *mut c_void,
    packet_capacity: u32,
    packets: *mut c_void,
    packet_count: u32,
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewOutput(
        format: *const StreamDescription,
        callback: unsafe extern "C" fn(*mut c_void, Queue, *mut Buffer),
        context: *mut c_void,
        run_loop: *const c_void,
        run_loop_mode: *const c_void,
        flags: u32,
        queue: *mut Queue,
    ) -> i32;
    fn AudioQueueAllocateBuffer(queue: Queue, size: u32, buffer: *mut *mut Buffer) -> i32;
    fn AudioQueueEnqueueBuffer(queue: Queue, buffer: *mut Buffer, packet_count: u32, packets: *const c_void) -> i32;
    fn AudioQueueStart(queue: Queue, start_time: *const c_void) -> i32;
    fn AudioQueueDispose(queue: Queue, immediate: u8) -> i32;
}

struct State {
    samples: Mutex<VecDeque<i16>>,
    volume: Arc<AtomicU32>,
}

pub(crate) struct Player {
    queue: Queue,
    state: *mut State,
}

// Audio Queue Services owns the callback thread. The state is heap-allocated for a
// stable address and shared through a mutex and an atomic. Only Drop disposes the queue.
unsafe impl Send for Player {}
unsafe impl Sync for Player {}

impl Player {
    pub(crate) fn new(volume: Arc<AtomicU32>) -> Result<Self> {
        let state = Box::into_raw(Box::new(State {
            samples: Mutex::new(VecDeque::with_capacity(MAX_SAMPLES)),
            volume,
        }));
        let format = StreamDescription {
            sample_rate: f64::from(RATE),
            format: u32::from_be_bytes(*b"lpcm"),
            flags: (1 << 2) | (1 << 3), // signed integer, packed
            bytes_per_packet: CHANNELS * 2,
            frames_per_packet: 1,
            bytes_per_frame: CHANNELS * 2,
            channels: CHANNELS,
            bits_per_channel: 16,
            reserved: 0,
        };
        let mut queue = ptr::null_mut();
        // SAFETY: the context stays alive until the queue is disposed.
        let result = unsafe {
            AudioQueueNewOutput(&format, refill, state.cast(),
                ptr::null(), ptr::null(), 0, &mut queue)
        };
        if let Err(error) = check(result, "create") {
            // SAFETY: no queue was created, so nothing owns the callback context.
            drop(unsafe { Box::from_raw(state) });
            return Err(error);
        }
        let player = Self { queue, state };
        let size = (SAMPLES * size_of::<i16>()) as u32;
        // SAFETY: all buffers are allocated by the live queue and initialized before enqueue.
        unsafe {
            for _ in 0..3 {
                let mut buffer = ptr::null_mut();
                check(AudioQueueAllocateBuffer(queue, size, &mut buffer), "allocate buffer")?;
                ptr::write_bytes((*buffer).data.cast::<u8>(), 0, size as usize);
                (*buffer).size = size;
                check(AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null()), "enqueue buffer")?;
            }
            check(AudioQueueStart(queue, ptr::null()), "start")?;
        }
        Ok(player)
    }

    pub(crate) fn push(&self, pcm: &[i16]) {
        // SAFETY: this player owns the context and cannot be dropped during this call.
        let state = unsafe { &*self.state };
        let Ok(mut samples) = state.samples.lock() else { return };
        let incoming = &pcm[pcm.len().saturating_sub(MAX_SAMPLES)..];
        let excess = (samples.len() + incoming.len()).saturating_sub(MAX_SAMPLES);
        samples.drain(..excess);
        samples.extend(incoming);
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // SAFETY: immediate disposal stops callbacks before returning successfully.
        let result = unsafe { AudioQueueDispose(self.queue, 1) };
        if result == 0 {
            // SAFETY: this is the unique owner of the context and callbacks have stopped.
            drop(unsafe { Box::from_raw(self.state) });
        } else {
            // Keep the context alive if the OS could not stop the callbacks.
            tracing::debug!(result, "could not dispose of the audio queue");
        }
    }
}

unsafe extern "C" fn refill(context: *mut c_void, queue: Queue, buffer: *mut Buffer) {
    // SAFETY: the queue returns the original context and one of its own buffers.
    unsafe {
        let state = &*context.cast::<State>();
        let data = std::slice::from_raw_parts_mut((*buffer).data.cast::<i16>(), SAMPLES);
        data.fill(0);
        if let Ok(mut input) = state.samples.try_lock() {
            let gain = f32::from_bits(state.volume.load(Ordering::Relaxed));
            let count = data.len().min(input.len());
            for (dest, sample) in data.iter_mut().zip(input.drain(..count)) {
                *dest = (f32::from(sample) * gain) as i16;
            }
        }
        (*buffer).size = size_of_val(data) as u32;
        AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null());
    }
}

fn check(status: i32, operation: &str) -> Result<()> {
    anyhow::ensure!(status == 0, "AudioQueue: could not {operation} (OSStatus {status})");
    Ok(())
}
