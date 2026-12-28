//! Plays the editor's sound through the desktop's sound server, and knows
//! which moment of it is being heard, so that pictures can keep to it.
//!
//! The sound comes from an FFmpeg process. The sound server's client library
//! is loaded when it is first needed: without it the editor is only silent.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

/// The sound as `Playing::start` expects it: 16-bit stereo.
pub const RATE: usize = 48_000;
const BYTES_PER_SEC: usize = RATE * 4;
/// Handed to the sound server at a time: 10 ms.
const PIECE: usize = BYTES_PER_SEC / 100;
/// How much of it the server keeps ready.
const BUFFER: usize = BYTES_PER_SEC * 8 / 100;

#[repr(C)]
struct SampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct BufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type NewFn = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    c_int,
    *const c_char,
    *const c_char,
    *const SampleSpec,
    *const c_void,
    *const BufferAttr,
    *mut c_int,
) -> *mut c_void;

type WriteFn = unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int;
type LatencyFn = unsafe extern "C" fn(*mut c_void, *mut c_int) -> u64;
type FlushFn = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;
type FreeFn = unsafe extern "C" fn(*mut c_void);

/// The few calls of libpulse-simple that are needed.
struct Library {
    new: NewFn,
    write: WriteFn,
    latency: LatencyFn,
    flush: FlushFn,
    free: FreeFn,
}

fn library() -> Option<&'static Library> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| unsafe {
            let handle = libc::dlopen(c"libpulse-simple.so.0".as_ptr(), libc::RTLD_LAZY);
            if handle.is_null() {
                return None;
            }
            let find = |name: &CStr| {
                let symbol = libc::dlsym(handle, name.as_ptr());
                (!symbol.is_null()).then_some(symbol)
            };
            // The signatures are those of pulse/simple.h, unchanged since 0.9.
            Some(Library {
                new: std::mem::transmute::<*mut c_void, NewFn>(find(c"pa_simple_new")?),
                write: std::mem::transmute::<*mut c_void, WriteFn>(find(c"pa_simple_write")?),
                latency: std::mem::transmute::<*mut c_void, LatencyFn>(find(c"pa_simple_get_latency")?),
                flush: std::mem::transmute::<*mut c_void, FlushFn>(find(c"pa_simple_flush")?),
                free: std::mem::transmute::<*mut c_void, FreeFn>(find(c"pa_simple_free")?),
            })
        })
        .as_ref()
}

/// A connection to the sound server.
struct Output {
    library: &'static Library,
    stream: *mut c_void,
}

impl Output {
    fn open() -> Option<Self> {
        let library = library()?;
        const S16LE: c_int = 3;
        const PLAYBACK: c_int = 1;
        let spec = SampleSpec { format: S16LE, rate: RATE as u32, channels: 2 };
        let default = u32::MAX;
        let buffer = BufferAttr {
            maxlength: default,
            tlength: BUFFER as u32,
            // Starts with the first sound, so the time it took is known.
            prebuf: PIECE as u32,
            minreq: default,
            fragsize: default,
        };
        let stream = unsafe {
            (library.new)(
                std::ptr::null(),
                c"HyperGSR".as_ptr(),
                PLAYBACK,
                std::ptr::null(),
                c"Editor".as_ptr(),
                &spec,
                std::ptr::null(),
                &buffer,
                std::ptr::null_mut(),
            )
        };
        (!stream.is_null()).then_some(Self { library, stream })
    }

    /// Hands over sound, waiting until there is room for it.
    fn write(&mut self, sound: &[u8]) -> bool {
        unsafe { (self.library.write)(self.stream, sound.as_ptr().cast(), sound.len(), std::ptr::null_mut()) >= 0 }
    }

    /// Seconds until what is written next will be heard.
    fn latency(&mut self) -> f64 {
        let mut error = 0;
        let latency = unsafe { (self.library.latency)(self.stream, &mut error) };
        if error == 0 { latency as f64 / 1e6 } else { 0.0 }
    }

    /// Falls silent at once.
    fn silence(&mut self) {
        unsafe {
            (self.library.flush)(self.stream, std::ptr::null_mut());
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        unsafe { (self.library.free)(self.stream) }
    }
}

#[derive(Default)]
struct State {
    /// The first sound is there, or there will be none.
    ready: bool,
    started: Option<Instant>,
    stopped: bool,
    /// When this many seconds of the sound had been heard.
    heard: Option<(Instant, f64)>,
    /// Nothing will be heard; time passes all the same.
    silent: bool,
    /// The sound server cannot be reached.
    refused: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    change: Condvar,
}

/// Sound that is being played. Dropped, it falls silent.
pub struct Playing(Arc<Shared>);

impl Playing {
    /// Gets the sound that `decoder` writes to its output ready, and calls
    /// `ready` when that is done. Each piece of it goes through `finish`.
    pub fn start(
        decoder: Command,
        mut finish: impl FnMut(&mut [u8]) + Send + 'static,
        ready: impl Fn() + Send + 'static,
    ) -> Self {
        let shared = Arc::new(Shared::default());
        let mine = shared.clone();
        std::thread::spawn(move || {
            if !play(decoder, &mut finish, &mine, &ready) {
                mine.state.lock().silent = true;
            }
            mine.state.lock().ready = true;
            ready();
        });
        Self(shared)
    }

    pub fn is_ready(&self) -> bool {
        self.0.state.lock().ready
    }

    /// Whether there is no way to play sound here.
    pub fn is_refused(&self) -> bool {
        self.0.state.lock().refused
    }

    /// Starts it.
    pub fn go(&self) {
        self.0.state.lock().started = Some(Instant::now());
        self.0.change.notify_all();
    }

    /// Seconds of it that were heard until now.
    pub fn position(&self) -> f64 {
        let state = self.0.state.lock();
        match (state.heard, state.started) {
            (Some((when, position)), _) => position + when.elapsed().as_secs_f64(),
            (None, Some(started)) if state.silent => started.elapsed().as_secs_f64(),
            _ => 0.0,
        }
    }
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.0.state.lock().stopped = true;
        self.0.change.notify_all();
    }
}

/// Plays until the sound ends or is stopped. `false` when there is none.
fn play(mut decoder: Command, finish: &mut dyn FnMut(&mut [u8]), shared: &Shared, ready: &dyn Fn()) -> bool {
    let child = decoder.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
    let Ok(mut child) = child else { return false };
    let Some(mut sound) = child.stdout.take() else { return false };
    let mut piece = [0u8; PIECE];
    // Both take a moment, so they do it at once.
    let opening = std::thread::spawn(|| Output::open().map(Sendable));
    let mut got = fill(&mut sound, &mut piece);
    let output = opening.join().ok().flatten().map(|o| o.0);
    shared.state.lock().refused = output.is_none();
    let mut written = 0;
    if let Some(mut output) = output {
        shared.state.lock().ready = true;
        ready();
        let mut state = shared.state.lock();
        while state.started.is_none() && !state.stopped {
            shared.change.wait(&mut state);
        }
        drop(state);
        while got > 0 && !shared.state.lock().stopped {
            finish(&mut piece[..got]);
            if !output.write(&piece[..got]) {
                break;
            }
            written += got;
            let (now, position) = (Instant::now(), written as f64 / BYTES_PER_SEC as f64 - output.latency());
            let mut state = shared.state.lock();
            state.heard = Some(match state.heard {
                // The server knows its latency to a few milliseconds only;
                // pictures that followed every jump would stutter.
                Some((when, before)) => {
                    let expected = before + (now - when).as_secs_f64();
                    let off = position - expected;
                    (now, if off.abs() > 0.08 { position } else { expected + off * 0.05 })
                }
                None => (now, position),
            });
            drop(state);
            got = fill(&mut sound, &mut piece);
        }
        // What was handed over is still to be heard, unless it was stopped.
        let mut state = shared.state.lock();
        let end = Instant::now() + Duration::from_secs_f64(output.latency().min(1.0));
        while !state.stopped && Instant::now() < end {
            shared.change.wait_until(&mut state, end);
        }
        drop(state);
        output.silence();
    }
    let _ = child.kill();
    let _ = child.wait();
    written > 0
}

/// The stream is only ever used by one thread at a time.
struct Sendable(Output);
unsafe impl Send for Sendable {}

/// Reads until `piece` is full or the sound ends; returns how much there was.
fn fill(sound: &mut impl Read, piece: &mut [u8]) -> usize {
    let mut n = 0;
    while n < piece.len() {
        match sound.read(&mut piece[n..]) {
            Ok(0) | Err(_) => break,
            Ok(got) => n += got,
        }
    }
    // Whole samples only.
    n / 4 * 4
}
