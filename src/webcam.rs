//! The webcam. The camera is recorded beside the screen by its own FFmpeg,
//! keeping the kernel's CLOCK_MONOTONIC frame stamps, the clock the capture
//! helper reports video time zero on. The studio render lines the two up and
//! draws the camera wherever the scene puts it (see `scene`).

use crate::backdrop::{self, Backdrop, Turn, Turns};
use crate::ffmpeg::{Colors, VideoEncoder, VideoInfo};
use crate::framing::{self, Face};
use crate::helper::{self, Helper, Relay, Unreadable};
use crate::net::Desk;
use crate::person::Nv12;
use crate::resample::{bytes, bytes_mut, Axis, Resized, Sample};
use crate::scene::{Pose, Scenes, Stage};
use crate::settings::{CameraLayout, RoomBlur, Webcam};
use anyhow::{bail, Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Frame rate the camera is recorded and drawn at.
const FPS: f64 = 30.0;

/// A video capture device.
#[derive(Debug, Clone)]
pub struct Device {
    pub path: PathBuf,
    pub name: String,
}

/// Where a camera stands in the choice: real ones before made-up ones (OBS,
/// a phone), then those for pictures before infrared ones for signing in,
/// then by number.
fn rank(node: &str, made_up: bool, name: &str) -> (bool, bool, u32) {
    let infrared = name.split(|c: char| !c.is_alphanumeric()).any(|w| ["ir", "infrared"].contains(&&*w.to_lowercase()));
    (made_up, infrared, node.trim_start_matches("video").parse().unwrap_or(u32::MAX))
}

/// Cameras, the likeliest first. Each camera also exposes metadata nodes;
/// only the first node of a device (`index` 0) captures video.
pub fn devices() -> Vec<Device> {
    let mut found: Vec<(_, Device)> = std::fs::read_dir("/sys/class/video4linux")
        .map(|dir| {
            dir.filter_map(|e| e.ok())
                .filter(|e| std::fs::read_to_string(e.path().join("index")).is_ok_and(|i| i.trim() == "0"))
                .map(|e| {
                    let name = std::fs::read_to_string(e.path().join("name")).unwrap_or_default().trim().to_string();
                    let made_up = std::fs::canonicalize(e.path()).is_ok_and(|p| p.starts_with("/sys/devices/virtual"));
                    let rank = rank(&e.file_name().to_string_lossy(), made_up, &name);
                    (rank, Device { path: Path::new("/dev").join(e.file_name()), name })
                })
                .filter(|(_, d)| d.path.exists())
                .collect()
        })
        .unwrap_or_default();
    found.sort_by_key(|f| f.0);
    told_apart(found.into_iter().map(|f| f.1).collect())
}

/// Numbers cameras of the same kind.
fn told_apart(mut cameras: Vec<Device>) -> Vec<Device> {
    let names: Vec<String> = cameras.iter().map(|c| c.name.clone()).collect();
    for (i, camera) in cameras.iter_mut().enumerate() {
        let before = names[..i].iter().filter(|n| **n == camera.name).count();
        if before > 0 {
            camera.name += &format!(" ({})", before + 1);
        }
    }
    cameras
}

/// The camera to record: `HYPERGSR_WEBCAM`, or the one called `chosen` while
/// it is there, or the first one.
pub fn device(chosen: Option<&str>) -> Option<Device> {
    if let Some(path) = std::env::var_os("HYPERGSR_WEBCAM") {
        let path = PathBuf::from(path);
        return Some(Device { name: path.display().to_string(), path });
    }
    let mut cameras = devices();
    let i = cameras.iter().position(|c| Some(c.name.as_str()) == chosen).unwrap_or(0);
    (i < cameras.len()).then(|| cameras.swap_remove(i))
}

/// CLOCK_MONOTONIC now, in seconds.
pub fn monotonic_now() -> f64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9
}

/// Where a part of the joined video sits on the monotonic clock: joined
/// time `t` in `shift..shift + last` was captured at `zero + (t - shift)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ClockSpan {
    pub shift: f64,
    pub zero: f64,
    pub last: f64,
}

/// The recorded camera, ready to render.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebcamClip {
    pub path: PathBuf,
    /// CLOCK_MONOTONIC time of the camera's first frame.
    pub start: f64,
    /// How video time maps to the monotonic clock.
    pub clock: Vec<ClockSpan>,
    pub corner: Webcam,
    /// Bubble diameter as a fraction of the output's shorter side.
    pub size: f32,
    /// Layout changes in video time; empty means a bubble throughout.
    #[serde(default)]
    pub scenes: Scenes,
    #[serde(default = "mirrored")]
    pub mirror: bool,
    /// How much the room behind the speaker is blurred.
    #[serde(default)]
    pub blur: RoomBlur,
    /// Keeps the speaker's face in the right place of the picture.
    #[serde(default)]
    pub follow: bool,
}

fn mirrored() -> bool {
    true
}

/// Video time of the monotonic time `at`. A moment between two parts (the
/// screen share was broken) belongs to the start of the next one.
pub fn video_time(clock: &[ClockSpan], at: f64) -> f64 {
    for span in clock {
        let t = at - span.zero;
        if t < 0.0 {
            return span.shift;
        }
        if t <= span.last {
            return span.shift + t;
        }
    }
    clock.last().map_or(0.0, |s| s.shift + s.last.min(1e9))
}

impl WebcamClip {
    /// Video time `t` as seconds since the camera's first picture, if it was
    /// recording then.
    pub fn moment(&self, t: f64) -> Option<f64> {
        let span = self.clock.iter().rev().find(|s| t >= s.shift - 1e-6)?;
        if t > span.shift + span.last {
            return None;
        }
        let at = span.zero + (t - span.shift) - self.start;
        (at >= -0.5 / FPS).then_some(at)
    }

    /// Seconds from the camera's first picture to video time `t`. While the
    /// camera has no picture, the closest moment it has one counts.
    pub fn camera_sec(&self, t: f64) -> f64 {
        let span = self.clock.iter().rev().find(|s| t >= s.shift - 1e-6).or(self.clock.first());
        span.map_or(0.0, |s| s.zero + (t - s.shift).min(s.last).max(0.0) - self.start).max(0.0)
    }

    /// The geometry of this clip's layouts on a `w` x `h` output.
    pub fn stage(&self, w: usize, h: usize) -> Stage {
        Stage { w, h, corner: self.corner, size: self.size }
    }

    /// The size to decode pictures of `own` size in for a video of `out`
    /// pixels: `finer` times as large as they are drawn. Small ones are
    /// blurred and drawn more quickly. `path` is where the speaker's face is,
    /// if the picture stays on it.
    pub(crate) fn decoded_size(
        &self,
        own: (usize, usize),
        out: (usize, usize),
        path: &framing::Path,
        finer: f32,
    ) -> (usize, usize) {
        let share = self.drawn_at_most(own, out, path) * finer;
        let side = |v: usize| if share > 0.75 { v & !1 } else { ((v as f32 * share / 2.0).ceil() as usize * 2).max(2) };
        (side(own.0), side(own.1))
    }

    /// How large pictures of `own` size are drawn at most in a video of
    /// `out` pixels; 1 is pixel for pixel.
    fn drawn_at_most(&self, own: (usize, usize), out: (usize, usize), path: &framing::Path) -> f32 {
        let stage = self.stage(out.0, out.1);
        let own = (own.0 as f32, own.1 as f32);
        let start = self.scenes.is_empty().then_some(CameraLayout::Bubble);
        let shown = self.scenes.iter().map(|s| s.1).chain(start).filter(|l| *l != CameraLayout::Hidden);
        let sizes = shown.flat_map(|layout| {
            let pose = stage.pose(layout);
            let faces = std::iter::once(None).chain(path.faces().map(Some));
            let share = move |face| pose.h / framing::view(own, &pose, out.1 as f32, face).3;
            faces.map(share).collect::<Vec<_>>()
        });
        sizes.fold(0.0, f32::max)
    }

    /// Whether `layout` shows anywhere.
    pub fn uses(&self, layout: CameraLayout) -> bool {
        self.scenes.iter().any(|s| s.1 == layout)
    }
}

/// What a camera offers, asked once per device.
type Mode = Option<(u32, u32)>;

/// The largest MJPEG size up to 1080p, preferring widescreen: raw modes this
/// large rarely reach 30 frames per second over USB. `None` leaves the
/// choice to the driver.
pub fn best_mode(device: &Path) -> Mode {
    static KNOWN: std::sync::Mutex<Vec<(PathBuf, Mode)>> = std::sync::Mutex::new(Vec::new());
    if let Some((_, mode)) = KNOWN.lock().ok().and_then(|k| k.iter().find(|(d, _)| d == device).cloned()) {
        return mode;
    }
    let probe = crate::ffmpeg::command()
        .args(["-f", "v4l2", "-list_formats", "all", "-i"])
        .arg(device)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    let Ok(mut probe) = probe else { return None };
    // A wedged camera can block opening forever.
    let deadline = Instant::now() + Duration::from_secs(2);
    while probe.try_wait().ok().flatten().is_none() {
        if Instant::now() > deadline {
            let _ = probe.kill();
            let _ = probe.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut text = String::new();
    if let Some(mut err) = probe.stderr.take() {
        let _ = err.read_to_string(&mut text);
    }
    let mode = pick_mode(&text);
    // A camera that is not ready lists nothing; ask again next time.
    let answered = ["Compressed:", "Raw "].iter().any(|kind| text.contains(kind));
    if let (true, Ok(mut known)) = (answered, KNOWN.lock()) {
        known.push((device.to_path_buf(), mode));
    }
    mode
}

fn pick_mode(listing: &str) -> Mode {
    listing
        .lines()
        .filter(|l| l.contains("mjpeg"))
        .flat_map(|l| l.split_whitespace())
        .filter_map(|tok| {
            let (w, h) = tok.split_once('x')?;
            Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
        })
        .filter(|&(w, h)| (160..=1920).contains(&w) && (120..=1080).contains(&h) && w % 2 == 0 && h % 2 == 0)
        .max_by_key(|&(w, h)| (h.min(720), u32::from(w * 9 >= h * 16), w * h))
}

/// FFmpeg input arguments that open `device` at its best size. A video file
/// plays in a loop in place of a camera, for testing.
pub fn input_args(device: &Path) -> Vec<String> {
    if device.is_file() {
        // Stamped with the monotonic clock, as a camera driver does it.
        let now = format!("{:.3}", monotonic_now());
        let mut args: Vec<String> = ["-re", "-stream_loop", "-1", "-itsoffset", &now, "-i"].map(String::from).to_vec();
        args.push(device.display().to_string());
        return args;
    }
    let mut args: Vec<String> = ["-f", "v4l2"].map(String::from).to_vec();
    if let Some((w, h)) = best_mode(device) {
        args.extend(["-input_format", "mjpeg", "-framerate", "30", "-video_size"].map(String::from));
        args.push(format!("{w}x{h}"));
    }
    args.push("-i".into());
    args.push(device.display().to_string());
    args
}

/// Learns the formats of the camera that will be recorded, ahead of that.
pub fn warm_up(chosen: Option<&str>) {
    if let Some(device) = device(chosen) {
        best_mode(&device.path);
    }
}

/// Records a camera to a file while the screen is recorded.
pub struct WebcamRecorder {
    /// Taken when stopped; a recorder dropped while running kills it.
    child: Option<Child>,
    /// Reads what FFmpeg complains about, which would wait for ever once the
    /// pipe is full, and keeps the end of it.
    said: Option<std::thread::JoinHandle<String>>,
    path: PathBuf,
    /// CLOCK_MONOTONIC when FFmpeg was started, to sanity-check its stamps.
    spawned: f64,
    /// A small picture of now, renewed every second.
    snapshot: Option<PathBuf>,
    /// The file's size when it last grew, and when that was; nothing once
    /// it was said that it stopped.
    grown: Option<(u64, Instant)>,
}

/// Pictures reach the file every few seconds, even slow ones. After this
/// long without any, the camera hangs.
const STALLED: Duration = Duration::from_secs(12);

impl WebcamRecorder {
    /// Records `device` to `output`. With `snapshots`, a small current
    /// picture is kept for [`Self::snapshot`].
    pub fn start(device: &Path, output: &Path, snapshots: bool) -> Result<Self> {
        // The camera check window may still hold the camera.
        crate::camera_check::release();
        let mut cmd = crate::ffmpeg::command();
        cmd.args(["-loglevel", "error", "-y"])
            .args(input_args(device))
            .args(["-map", "0:v:0", "-c:v", "libx264", "-preset", "superfast", "-crf", "18"])
            // MJPEG is full range; everything after this expects video range.
            .args(["-vf", "scale=out_range=tv:out_color_matrix=bt601,format=yuv420p", "-g", "30"])
            .args(crate::ffmpeg::COLOR_TAGS)
            // Should the recorder die, this FFmpeg gets one signal for each
            // of its threads, and gives up on the second without writing
            // what it still holds. So it holds nothing for long.
            .args(["-flush_packets", "1", "-cluster_time_limit", "1000"])
            // Keep the driver's monotonic stamps, to the millisecond.
            .args(["-copyts", "-enc_time_base", "1:1000", "-f", "matroska"])
            .arg(output);
        let snapshot = snapshots.then(crate::agent::runtime_dir).flatten().map(|d| d.join("camera.jpg"));
        if let Some(path) = &snapshot {
            let _ = std::fs::remove_file(path);
            cmd.args(["-map", "0:v:0", "-vf", "fps=1,scale=640:-2", "-q:v", "4", "-f", "image2"])
                .args(["-update", "1", "-atomic_writing", "1"])
                .arg(path);
        }
        cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // The camera must never outlive the recorder, even if it is killed.
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let spawned = monotonic_now();
        let mut child = cmd.spawn().context("cannot start FFmpeg for the webcam")?;
        let said = child.stderr.take().map(|pipe| std::thread::spawn(move || last_words(pipe)));
        let grown = Some((0, Instant::now()));
        Ok(Self { child: Some(child), said, path: output.to_path_buf(), spawned, snapshot, grown })
    }

    /// One that records nothing and has `shot` as its picture of now.
    #[cfg(test)]
    pub(crate) fn showing(shot: &Path) -> Self {
        let snapshot = Some(shot.to_path_buf());
        Self { child: None, said: None, path: PathBuf::new(), spawned: 0.0, snapshot, grown: None }
    }

    /// Where the camera is recorded to, and when it was started.
    pub fn file(&self) -> (PathBuf, f64) {
        (self.path.clone(), self.spawned)
    }

    /// The camera's picture of the last second.
    pub fn snapshot(&self) -> Option<PathBuf> {
        self.snapshot.clone().filter(|p| p.is_file())
    }

    /// Whether it still records, as far as [`Self::poll_failure`] has seen.
    pub fn is_running(&self) -> bool {
        self.child.is_some()
    }

    /// Why the camera stopped on its own (unplugged, in use by another app,
    /// or hanging), once.
    pub fn poll_failure(&mut self) -> Option<String> {
        if self.child.as_mut()?.try_wait().ok().flatten().is_none() {
            let size = std::fs::metadata(&self.path).map_or(0, |m| m.len());
            let (last, since) = self.grown.as_mut()?;
            if size > *last {
                (*last, *since) = (size, Instant::now());
            } else if since.elapsed() > STALLED {
                // It is left running: it may come back.
                self.grown = None;
                return Some("the camera stopped sending pictures".to_string());
            }
            return None;
        }
        self.child = None;
        let log = self.said.take().and_then(|said| said.join().ok()).unwrap_or_default();
        Some(if log.contains("busy") {
            "another app is using the camera".to_string()
        } else if log.contains("No such") {
            "the camera was unplugged".to_string()
        } else {
            "the camera stopped sending pictures".to_string()
        })
    }

    /// Stops recording; returns the file and when its first frame was taken.
    pub fn finish(mut self) -> Option<(PathBuf, f64)> {
        if let Some(mut child) = self.child.take() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(b"q");
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while child.try_wait().ok().flatten().is_none() {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let Some(start) = first_picture(&self.path, self.spawned) else {
            // A camera that sent no frames leaves nothing worth keeping.
            let _ = std::fs::remove_file(&self.path);
            return None;
        };
        Some((std::mem::take(&mut self.path), start))
    }

    /// Stops recording and deletes the file.
    pub fn discard(self) {
        if let Some((path, _)) = self.finish() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for WebcamRecorder {
    fn drop(&mut self) {
        if let Some(path) = &self.snapshot {
            let _ = std::fs::remove_file(path);
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Reads all of `pipe`, and returns the last few kilobytes.
fn last_words(mut pipe: impl Read) -> String {
    let (mut kept, mut more) = (Vec::new(), [0; 4096]);
    while let Ok(n @ 1..) = pipe.read(&mut more) {
        kept.drain(..kept.len().saturating_sub(4096));
        kept.extend_from_slice(&more[..n]);
    }
    String::from_utf8_lossy(&kept).into_owned()
}

/// When the first picture in `path` was taken, by CLOCK_MONOTONIC, for a
/// camera started at `spawned`. `None` if there is no picture.
pub fn first_picture(path: &Path, spawned: f64) -> Option<f64> {
    let about = spawned + 0.5;
    match first_stamp(path) {
        Some(start) if (start - spawned).abs() < 15.0 => Some(start),
        // A camera stamping another clock is placed by when it started.
        Some(_) => Some(about),
        // There are pictures, but it cannot be read, or not right now. That is
        // for the render to find out, which says so.
        None => std::fs::metadata(path).is_ok_and(|m| m.len() > 64 << 10).then_some(about),
    }
}

/// The first frame's timestamp, from FFmpeg's `start:`.
fn first_stamp(path: &Path) -> Option<f64> {
    let out = crate::ffmpeg::command()
        .args(["-copyts", "-i"])
        .arg(path)
        .stdout(Stdio::null())
        .output()
        .ok()?;
    parse_start(&String::from_utf8_lossy(&out.stderr))
}

fn parse_start(banner: &str) -> Option<f64> {
    let rest = &banner[banner.find("start: ")? + "start: ".len()..];
    rest.split(',').next()?.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

/// One picture as an NV12 frame: the luma bytes, then the chroma pairs.
pub struct Picture {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u16>,
}

impl Picture {
    pub fn from_nv12(nv12: &[u8], w: usize, h: usize) -> Self {
        let mut px = vec![0; w * h * 3 / 4];
        bytes_mut(&mut px).copy_from_slice(&nv12[..w * h * 3 / 2]);
        Self { w, h, px }
    }

    pub fn nv12(&self) -> Nv12<'_> {
        let (luma, chroma) = self.px.split_at(self.w * self.h / 2);
        Nv12 { w: self.w, h: self.h, luma: bytes(luma), chroma }
    }

    /// The luma bytes and the chroma pairs.
    pub fn planes_mut(&mut self) -> (&mut [u8], &mut [u16]) {
        let (luma, chroma) = self.px.split_at_mut(self.w * self.h / 2);
        (bytes_mut(luma), chroma)
    }
}

/// Pictures of a known size that FFmpeg decodes, one after the other as NV12.
struct Decoded<R> {
    src: R,
    size: (usize, usize),
}

impl<R: Read> Decoded<R> {
    /// Reads the next picture into `raw`, or says that there is none.
    fn next(&mut self, raw: &mut Vec<u8>) -> Result<bool> {
        raw.resize(self.size.0 * self.size.1 * 3 / 2, 0);
        match self.src.read_exact(raw) {
            Err(end) if end.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
            read => Ok(read.map(|()| true)?),
        }
    }
}

/// What `look` makes of the camera's key pictures, one or two seconds apart
/// (but at least `apart`), each with its time in the recording. It gets their
/// numbers too, and looks at several at the same time. Says too whether those
/// were all of them.
pub fn glance<T: Send>(
    clip: &WebcamClip,
    info: &VideoInfo,
    apart: f64,
    look: impl Fn(usize, &Picture, &mut Desk) -> T + Sync,
) -> Result<(Vec<(f64, T)>, bool)> {
    let size = (640, ((640 * info.height / info.width.max(1) + 1) & !1).max(2));
    let filter = format!(
        "select='isnan(prev_selected_t)+gte(t-prev_selected_t,{apart:.3})',showinfo=checksum=0,\
         scale={}:{}:out_range=tv:out_color_matrix=bt601,format=nv12",
        size.0, size.1
    );
    let mut child = crate::ffmpeg::command()
        .args(["-nostats", "-skip_frame", "nokey", "-i"])
        .arg(&clip.path)
        .args(["-map", "0:v:0", "-vf", &filter])
        .args(crate::ffmpeg::capabilities().passthrough_timing())
        .args(["-f", "rawvideo", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot decode the webcam")?;
    let (out, log) = (child.stdout.take(), child.stderr.take());
    let seen = std::thread::scope(|s| {
        let times = s.spawn(move || {
            let (mut times, mut to_the_end) = (Vec::new(), true);
            for line in BufReader::new(log?).lines().map_while(Result::ok) {
                to_the_end &= !helper::cannot_read_on(&line);
                let time = || line.split_once("pts_time:")?.1.split_whitespace().next()?.parse::<f64>().ok();
                times.extend(time());
            }
            Some((times, to_the_end))
        });
        let mut pictures = Decoded { src: out.context("webcam decoder has no stdout")?, size };
        let (work, jobs) = bounded::<(usize, Vec<u8>)>(LOOKERS);
        let lookers: Vec<_> = (0..LOOKERS)
            .map(|_| {
                let (jobs, look) = (jobs.clone(), &look);
                s.spawn(move || {
                    let mut desk = Desk::default();
                    jobs.iter()
                        .map(|(n, raw)| (n, look(n, &prepare(&raw, size, clip.mirror), &mut desk)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        drop(jobs);
        for n in 0.. {
            let mut raw = Vec::new();
            // A damaged end does not spoil what was seen before it.
            if !pictures.next(&mut raw).unwrap_or(false) || work.send((n, raw)).is_err() {
                break;
            }
        }
        drop(work);
        // It ends by itself now, if it has not.
        drop(pictures);
        let mut seen: Vec<_> = lookers.into_iter().flat_map(|l| l.join().unwrap_or_default()).collect();
        seen.sort_by_key(|s| s.0);
        let (times, to_the_end) = times.join().ok().flatten().unwrap_or_default();
        anyhow::Ok((seen.into_iter().filter_map(|(n, what)| Some((*times.get(n)?, what))).collect(), to_the_end))
    });
    let ended = child.wait()?;
    seen.map(|(seen, to_the_end)| (seen, to_the_end && ended.success()))
}

/// How many pictures [`glance`] looks at at the same time.
const LOOKERS: usize = 6;

/// Makes a decoded picture (NV12) ready to draw. Several pictures are prepared
/// at the same time and ahead of the drawing, so work on whole pictures
/// belongs here.
pub(crate) fn prepare(raw: &[u8], (w, h): (usize, usize), mirror: bool) -> Picture {
    if !mirror {
        return Picture::from_nv12(raw, w, h);
    }
    let mut picture = Picture { w, h, px: vec![0; w * h * 3 / 4] };
    let (luma, chroma) = picture.planes_mut();
    let (y, uv) = raw.split_at(w * h);
    for (out, row) in luma.chunks_mut(w).zip(y.chunks(w)) {
        for (o, &v) in out.iter_mut().rev().zip(row) {
            *o = v;
        }
    }
    let half = w / 2;
    for (out, row) in chroma.chunks_mut(half).zip(uv.chunks(w)) {
        // Mirrored, a chroma sample sits on the right one of its two pixels.
        // The mean of two neighbours is on the left one again.
        let row = row.as_chunks::<2>().0;
        let at = |i: usize| u16::from_le_bytes(row[i]);
        out[0] = at(half - 1);
        for (o, i) in out[1..].iter_mut().zip((0..half - 1).rev()) {
            *o = <u16 as Sample>::lerp(at(i), at(i + 1), 128);
        }
    }
    picture
}

/// Pictures kept ready ahead of the drawing.
const AHEAD: usize = 8;
/// How many are prepared at the same time, and with a blurred room.
const PREPARERS: usize = 4;
const BLURRERS: usize = 6;

/// When each picture in `path` was taken, in seconds since the first one, in
/// the order they are shown; and whether the file can be read to its end.
fn stamps(path: &Path) -> (Vec<f64>, bool) {
    let out = crate::ffmpeg::command()
        .args(["-loglevel", "error", "-copyts", "-i"])
        .arg(path)
        .args(["-map", "0:v:0", "-c", "copy", "-f", "framecrc", "pipe:1"])
        .output();
    let Ok(out) = out else { return Default::default() };
    let broke_off = String::from_utf8_lossy(&out.stderr).lines().any(helper::cannot_read_on);
    (parse_stamps(&String::from_utf8_lossy(&out.stdout)), !broke_off)
}

/// Reads FFmpeg's list of packets: `#tb 0: 1/1000`, then for each
/// `0, decoded at, shown at, duration, size, checksum`.
fn parse_stamps(list: &str) -> Vec<f64> {
    let unit = list.lines().find_map(|l| {
        let (a, b) = l.strip_prefix("#tb 0:")?.trim().split_once('/')?;
        Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?)
    });
    let shown = |l: &str| l.split(',').nth(2)?.trim().parse::<f64>().ok();
    let mut times: Vec<f64> = list.lines().filter(|l| !l.starts_with('#')).filter_map(shown).collect();
    times.sort_by(f64::total_cmp);
    let first = times.first().copied().unwrap_or(0.0);
    times.iter().map(|t| (t - first) * unit.unwrap_or(0.001)).collect()
}

/// Cameras take pictures evenly, but the time each one arrives wavers by some
/// milliseconds. Followed to the letter, a few pictures would be skipped and
/// others stay up twice as long. Each time becomes the mean of those around
/// it, as far as they are evenly apart to both sides.
fn steady(times: &[f64]) -> Vec<f64> {
    let step = |i: usize| times[i + 1] - times[i];
    let even = |a: usize, b: usize| (step(a) - step(b)).abs() < 0.4 * step(a).min(step(b));
    let around = |i: usize| {
        let reach = (1..=15).take_while(|&k| k <= i && i + k < times.len() && even(i - k, i) && even(i, i + k - 1)).count();
        &times[i - reach..=i + reach]
    };
    (0..times.len()).map(|i| around(i).iter().sum::<f64>() / around(i).len() as f64).collect()
}

/// Which of the pictures `taken` at these times to show at `at`: the nearest,
/// but one that comes after a gap is not up long before its time.
fn nearest(taken: &[f64], at: f64) -> usize {
    let next = taken.partition_point(|&t| t <= at);
    let Some(before) = next.checked_sub(1) else { return 0 };
    let soon = taken.get(next).is_some_and(|t| t - at <= ((t - taken[before]) / 2.0).min(0.05));
    if soon { next } else { before }
}

/// A camera recording, and when each of its pictures was taken.
pub(crate) struct Reel {
    path: PathBuf,
    /// In seconds since the first picture, as the file has it.
    stamps: Vec<f64>,
    /// The same without the waver.
    taken: Vec<f64>,
    /// The file does not say, so the pictures are made evenly apart.
    made_even: bool,
    /// It has all that was recorded.
    whole: bool,
    info: VideoInfo,
}

impl Reel {
    /// Reads the times of all pictures in `path`, of which `info` is known.
    pub fn open(path: &Path, info: VideoInfo) -> Self {
        let (mut stamps, readable) = stamps(path);
        // The file may say that it was longer once.
        let whole = readable && stamps.last().is_none_or(|last| last + 1.0 > info.duration_sec);
        let made_even = stamps.is_empty();
        if made_even {
            stamps = (0..=(info.duration_sec * FPS) as usize).map(|i| i as f64 / FPS).collect();
        }
        Self { path: path.to_path_buf(), taken: steady(&stamps), stamps, made_even, whole, info }
    }

    /// How many pictures there are; at least one.
    pub fn len(&self) -> usize {
        self.taken.len()
    }

    /// The number of the picture for the moment `at` (see
    /// [`WebcamClip::moment`]).
    pub fn number(&self, at: f64) -> usize {
        nearest(&self.taken, at)
    }

    /// Whether picture `number` is up at the moment `at`. When the camera is
    /// over, the last one stays for another half second, or as long as there
    /// is `hold`.
    pub fn is_up(&self, number: usize, at: f64, hold: bool) -> bool {
        let over = number < self.number(at) || number + 1 == self.len();
        hold || !over || at <= self.taken[number] + 0.5
    }

    /// The pictures to decode so that all of `wanted`, which are in order,
    /// are among them.
    fn runs(&self, wanted: &[usize]) -> Vec<Range<usize>> {
        let mut runs = helper::stretches(wanted.iter().map(|&n| n as u64..n as u64 + 1), FPS);
        if self.made_even || runs.is_empty() {
            runs = std::iter::once(0..self.len() as u64).collect();
        }
        runs.into_iter().map(|run| run.start as usize..run.end as usize).collect()
    }

    /// An FFmpeg command that hands over the pictures one by one from number
    /// `first` on, `count` of them or all, `size` pixels large and as NV12,
    /// and the number it really begins with. The graphics card that `card` is
    /// about decodes them if it can, with a sixth of the work.
    pub fn decoder(
        &self,
        first: usize,
        count: Option<usize>,
        (w, h): (usize, usize),
        card: &VideoEncoder,
    ) -> (Command, usize) {
        let first = if self.made_even { 0 } else { first.min(self.len() - 1) };
        let mut filters = Vec::new();
        if self.made_even {
            filters.push(format!("fps={FPS}"));
        }
        // The colors of the recorder's own files are right, and `scale` takes
        // its time even if there is nothing to do.
        if self.info.colors != Colors::Ours {
            // From NV12 to NV12 with nothing to convert, it loses all color.
            filters.push(format!("format=yuv420p,scale={w}:{h}:out_range=tv:out_color_matrix=bt601"));
        } else if self.info.decoded != (w, h) {
            filters.push(format!("scale={w}:{h}"));
        }
        filters.push("format=nv12".to_string());
        // The way to a late picture is short from the key picture before it.
        let seek = first.checked_sub(1).map(|n| format!("{:.4}", (self.stamps[n] + self.stamps[first]) / 2.0));
        let mut cmd = crate::ffmpeg::command();
        // More threads only begin later: each one takes a picture first.
        cmd.args(["-loglevel", "error", "-threads", "4"])
            .args(card.decode_args())
            .args(seek.iter().flat_map(|at| ["-ss", at]))
            .arg("-i")
            .arg(&self.path)
            .args(["-map", "0:v:0", "-vf", &filters.join(",")])
            .args(count.iter().flat_map(|n| ["-frames:v".to_string(), n.to_string()]))
            .args(crate::ffmpeg::capabilities().passthrough_timing())
            // Counted in whole pictures, times that waver would meet, and
            // FFmpeg complains about each one.
            .args(["-enc_time_base", "1:1000000", "-f", "rawvideo", "pipe:1"])
            .stdout(Stdio::piped());
        (cmd, first)
    }
}

/// Decodes the camera's pictures as they were recorded, ahead of the drawing,
/// and gives the one for each moment.
pub struct WebcamFeed {
    reel: Reel,
    /// The pictures in order, by number. Each is promised once it is decoded
    /// and arrives once it is prepared.
    pictures: Receiver<(usize, Receiver<Picture>)>,
    current: Option<(usize, Arc<Picture>)>,
    /// Ends when nobody waits for its pictures any more.
    reader: std::thread::JoinHandle<Result<()>>,
}

impl WebcamFeed {
    /// Opens the clip to show it at these moments (see
    /// [`WebcamClip::moment`]), which are in order, in a video of `out`
    /// pixels, decoded by the graphics card of `card` if possible. Looks
    /// through the clip first if its speaker is followed.
    pub fn open(clip: &WebcamClip, moments: &[f64], out: (usize, usize), card: &VideoEncoder) -> Result<Self> {
        let info = crate::ffmpeg::probe_video(&clip.path)?;
        let path = if clip.follow { backdrop::face_path(clip) } else { Default::default() };
        // Half as large again as they are drawn, nothing is lost.
        let size = clip.decoded_size((info.width, info.height), out, &path, 1.5);
        let reel = Reel::open(&clip.path, info);
        let mut wanted: Vec<usize> = moments.iter().map(|&at| reel.number(at)).collect();
        wanted.dedup();
        let runs = reel.runs(&wanted);
        let decoders = runs.iter().enumerate().map(|(i, run)| {
            let count = (i + 1 < runs.len()).then_some(run.len());
            (reel.decoder(run.start, count, size, card).0, (run.len() * size.0 * size.1 * 3 / 2) as u64)
        });
        let src = Relay::start("webcam decoder", decoders)?;
        let (promise, pictures) = bounded(AHEAD);
        let clip = clip.clone();
        let reader = std::thread::spawn(move || decode_ahead(Decoded { src, size }, &runs, &wanted, &clip, &promise));
        Ok(Self { reel, pictures, current: None, reader })
    }

    /// Stops it, and says what went wrong if pictures were missing.
    pub fn finish(self) -> Result<()> {
        drop(self.pictures);
        self.reader.join().unwrap_or_else(|_| bail!("the reader of the webcam crashed"))?;
        if !self.reel.whole {
            return Err(Unreadable("the webcam's file cannot be read to its end".into()).into());
        }
        Ok(())
    }

    /// The picture for the moment `at`, if one is up then (see
    /// [`Reel::is_up`]). Pictures before the current one are gone.
    pub fn picture_at(&mut self, at: f64, hold: bool) -> Option<Arc<Picture>> {
        let n = self.reel.number(at);
        while self.current.as_ref().is_none_or(|c| c.0 < n) {
            let Ok((number, picture)) = self.pictures.recv() else { break };
            if let Ok(picture) = picture.recv() {
                self.current = Some((number, Arc::new(picture)));
            }
        }
        let (number, picture) = self.current.as_ref()?;
        self.reel.is_up(*number, at, hold).then(|| picture.clone())
    }
}

/// A picture to prepare, and where it is waited for.
struct Job {
    raw: Vec<u8>,
    number: usize,
    /// If the room is blurred.
    turn: Option<Turn>,
    done: Sender<Picture>,
}

/// Reads the pictures in `runs`, hands those in `wanted` to the threads that
/// prepare them, and promises them in order. The last picture of the camera
/// follows in any case; it may have to stay up. Says what went wrong if more
/// than a few are missing.
fn decode_ahead(
    mut pictures: Decoded<Relay>,
    runs: &[Range<usize>],
    wanted: &[usize],
    clip: &WebcamClip,
    promise: &Sender<(usize, Receiver<Picture>)>,
) -> Result<()> {
    let (size, mirror) = (pictures.size, clip.mirror);
    let backdrop = Backdrop::new(clip).map(Arc::new);
    let preparers = if backdrop.is_some() { BLURRERS } else { PREPARERS };
    let (work, jobs) = bounded::<Job>(preparers);
    let (give_back, spare) = bounded::<Vec<u8>>(AHEAD + preparers);
    for _ in 0..preparers {
        let (jobs, give_back, backdrop) = (jobs.clone(), give_back.clone(), backdrop.clone());
        std::thread::spawn(move || {
            let mut desk = Desk::default();
            for Job { raw, number, turn, done } in jobs {
                let mut picture = prepare(&raw, size, mirror);
                let _ = give_back.try_send(raw);
                if let Some((backdrop, turn)) = backdrop.as_ref().zip(turn) {
                    backdrop.blur_next(&mut picture, number, turn, &mut desk);
                }
                let _ = done.send(picture);
            }
        });
    }
    let mut turns = Turns::default();
    let mut hand_over = |number: usize, raw: Vec<u8>| {
        let (done, picture) = bounded(1);
        let turn = backdrop.is_some().then(|| turns.deal());
        promise.send((number, picture)).is_ok() && work.send(Job { raw, number, turn, done }).is_ok()
    };
    let mut wanted = wanted.iter().copied().peekable();
    // Cuts skip over many pictures, one after the other in this buffer.
    let mut passed: Option<(usize, Vec<u8>)> = None;
    let mut gap = Ok(());
    let stopped = || anyhow::anyhow!("the ffmpeg webcam decoder stopped early");
    for (i, run) in runs.iter().enumerate() {
        let last_run = i + 1 == runs.len();
        for number in run.start.. {
            if wanted.peek().is_none() {
                return gap;
            }
            if number == run.end && !last_run {
                break;
            }
            let mut raw = spare.try_recv().unwrap_or_default();
            if !pictures.next(&mut raw)? {
                // A damaged picture may be missing, but not half a second.
                let early = number + 15 < run.end;
                if last_run {
                    if let Some((last, raw)) = passed {
                        hand_over(last, raw);
                    }
                    return if early { gap.and(pictures.src.finish()).and(Err(stopped())) } else { gap };
                }
                // The numbers are right again with the next run.
                let before = pictures.src.advance()?;
                if early {
                    gap = gap.and(before.map_or(Ok(()), Helper::finish)).and(Err(stopped()));
                }
                break;
            }
            let mut shown = false;
            while let Some(n) = wanted.next_if(|&n| n <= number) {
                shown |= n == number;
            }
            if !shown {
                if let Some((_, raw)) = passed.replace((number, raw)) {
                    let _ = give_back.try_send(raw);
                }
                continue;
            }
            passed = None;
            if !hand_over(number, raw) {
                return gap;
            }
        }
    }
    gap
}

/// Signed distance from `(px, py)` to the edge of a rounded box given by its
/// center, half size, and corner radius; negative inside.
fn box_distance(px: f32, py: f32, (cx, cy): (f32, f32), (hw, hh): (f32, f32), r: f32) -> f32 {
    let (qx, qy) = ((px - cx).abs() - hw + r, (py - cy).abs() - hh + r);
    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r
}

/// One plane of a picture on its way into the output.
struct PlaneDraw<'a, T> {
    picture: Resized<'a, T>,
    /// Output pixels per sample of this plane: 1 for luma, 2 for chroma.
    step: usize,
    black: T,
    white: T,
}

impl<T: Sample> PlaneDraw<'_, T> {
    /// Draws rows of `dst` (`w` samples wide) for output box `x0..x1`, `y0..y1`.
    fn draw(mut self, dst: &mut [T], w: usize, (x0, y0, x1, y1): (usize, usize, usize, usize), pose: &Pose) {
        let step = self.step;
        let half = (pose.w / 2.0, pose.h / 2.0);
        let center = (pose.x + half.0, pose.y + half.1);
        let short = pose.w.min(pose.h);
        let (blur, drop) = (short * 0.09, short * 0.03);
        let r = pose.radius.min(half.0).min(half.1);
        let fraction = |v: f32| (v.clamp(0.0, 1.0) * 256.0).round() as u32;
        // Where column `i` of the box is in the output, and back. The frame's
        // first column has nothing on its left to share its chroma with.
        let across = |i: usize| ((x0 + i * step) as f32 + 0.5).max(step as f32 / 2.0);
        let column = |x: f32| (((x - 0.5 - x0 as f32) / step as f32).ceil().max(0.0) as usize).min((x1 - x0) / step);
        let mut camera = vec![T::default(); (x1 - x0) / step];
        for (j, row) in dst[y0 / step * w..y1 / step * w].chunks_exact_mut(w).enumerate() {
            let row = &mut row[x0 / step..x1 / step];
            let py = (y0 + j * step) as f32 + step as f32 / 2.0;
            let off = (py - center.1).abs();
            if off < half.1 + step as f32 {
                self.picture.row(j, &mut camera);
            }
            // Between the corners, away from the edges, the camera covers
            // every sample completely.
            let inset = if pose.alpha < 1.0 || off >= half.1 - 1.0 {
                f32::INFINITY
            } else if off < half.1 - r - 1.0 {
                1.5
            } else {
                r + 1.5
            };
            let solid = if inset < half.0 {
                column(center.0 - half.0 + inset)..column(center.0 + half.0 - inset)
            } else {
                0..0
            };
            row[solid.clone()].copy_from_slice(&camera[solid.clone()]);
            for i in (0..solid.start).chain(solid.end..row.len()) {
                let px = across(i);
                let d = box_distance(px, py, center, half, r);
                let mut v = row[i];
                if pose.shadow > 0.0 && d > -1.0 {
                    let away = box_distance(px, py - drop, center, half, r) - pose.ring;
                    let shade = 0.32 * pose.shadow * pose.alpha * ((blur - away) / blur).clamp(0.0, 1.0);
                    v = T::lerp(v, self.black, fraction(shade));
                }
                // Edges soften over one output pixel at either plane.
                let coverage = |edge: f32| (edge / step as f32 + 0.5).clamp(0.0, 1.0);
                if pose.ring > 0.0 {
                    v = T::lerp(v, self.white, fraction(coverage(pose.ring - d) * pose.alpha));
                }
                let inside = coverage(-d);
                if inside > 0.0 {
                    v = T::lerp(v, camera[i], fraction(inside * pose.alpha));
                }
                row[i] = v;
            }
        }
    }
}

/// Draws a picture at `pose` over a `w` x `h` NV12 frame given as its luma
/// bytes and chroma pairs. Where it does not fit, it shows the middle, or the
/// `face` in it.
pub fn draw_camera(
    luma: &mut [u8],
    chroma: &mut [u16],
    (w, h): (usize, usize),
    (picture, face): (&Picture, Option<Face>),
    pose: &Pose,
) {
    if pose.alpha <= 0.002 || pose.w < 2.0 || pose.h < 2.0 {
        return;
    }
    let (vx, vy, vw, vh) = framing::view((picture.w as f32, picture.h as f32), pose, h as f32, face);

    // The box touched, shadow and ring included, on whole chroma samples.
    let short = pose.w.min(pose.h);
    let reach = if pose.shadow > 0.0 { short * 0.12 } else { 0.0 } + pose.ring + 1.0;
    let lo = |v: f32| (v.floor().max(0.0) as usize) & !1;
    let hi = |v: f32, max: usize| ((v.ceil().max(0.0) as usize + 1) & !1).min(max & !1);
    let (x0, y0) = (lo(pose.x - reach), lo(pose.y - reach));
    let (x1, y1) = (hi(pose.x + pose.w + reach, w), hi(pose.y + pose.h + reach, h));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    // Which part of the picture the box shows.
    let (kx, ky) = (vw / pose.w, vh / pose.h);
    let [luma_xs, chroma_xs] = Axis::columns(vx + (x0 as f32 - pose.x) * kx, (x1 - x0) as f32 * kx, x1 - x0, picture.w);
    let [luma_ys, chroma_ys] = Axis::rows(vy + (y0 as f32 - pose.y) * ky, (y1 - y0) as f32 * ky, y1 - y0, picture.h);
    let boxed = (x0, y0, x1, y1);
    let planes = picture.nv12();
    let resized = Resized::new(planes.luma, picture.w, &luma_xs, &luma_ys);
    PlaneDraw { picture: resized, step: 1, black: 16, white: 233 }.draw(luma, w, boxed, pose);
    let neutral = 128 | (128 << 8);
    let resized = Resized::new(planes.chroma, picture.w / 2, &chroma_xs, &chroma_ys);
    PlaneDraw { picture: resized, step: 2, black: neutral, white: neutral }.draw(chroma, w / 2, boxed, pose);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(clock: Vec<ClockSpan>) -> WebcamClip {
        WebcamClip {
            path: PathBuf::new(),
            start: 100.0,
            clock,
            corner: Webcam::Right,
            size: 0.2,
            scenes: Vec::new(),
            mirror: true,
            blur: RoomBlur::Off,
            follow: false,
        }
    }

    #[test]
    fn cameras_of_the_same_kind_have_names_of_their_own() {
        let camera = |name: &str| Device { path: PathBuf::from("/dev/video0"), name: name.to_string() };
        let names: Vec<String> =
            told_apart(["HD Cam", "Other", "HD Cam", "HD Cam"].map(camera).to_vec()).into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["HD Cam", "Other", "HD Cam (2)", "HD Cam (3)"]);
    }

    #[test]
    fn video_time_maps_to_camera_frames_across_parts() {
        let picture = |c: &WebcamClip, t| c.moment(t).map(|at| (at * FPS).round() as i64);
        // Part 1 began at monotonic 101 s; part 2 (joined at 10 s) at 130 s.
        let c = clip(vec![
            ClockSpan { shift: 0.0, zero: 101.0, last: 10.0 },
            ClockSpan { shift: 10.0, zero: 130.0, last: f64::INFINITY },
        ]);
        assert_eq!(picture(&c, 0.0), Some(30));
        assert_eq!(picture(&c, 1.0), Some(60));
        assert_eq!(picture(&c, 10.5), Some(915));
        // A camera that started after the screen shows nothing at first.
        let late = WebcamClip { start: 102.0, ..clip(vec![ClockSpan { shift: 0.0, zero: 101.0, last: 5.0 }]) };
        assert_eq!(picture(&late, 0.5), None);
        assert_eq!(picture(&late, 1.5), Some(15));
        assert_eq!(picture(&late, 6.0), None);
    }

    #[test]
    fn a_real_colour_camera_is_chosen_first() {
        let mut found = [
            ("video10", false, "USB Camera"),
            ("video0", true, "OBS Virtual Camera"),
            ("video2", false, "Integrated IR Camera: Integrate"),
            ("video4", false, "First Mirror Cam"),
        ];
        found.sort_by_key(|(node, made_up, name)| rank(node, *made_up, name));
        assert_eq!(found.map(|f| f.0), ["video4", "video10", "video2", "video0"]);
    }

    #[test]
    fn the_times_pictures_were_taken_are_known_and_even() {
        // Written out of order, as the encoder does it.
        let list = "#software: x\n#tb 0: 1/1000\n0, 0, 500, 33, 9, 0x1\n0, 9, 566, 33, 9, 0x1\n0, 9, 533, 33, 9, 0x1\n";
        assert!(parse_stamps(list).iter().zip([0.0, 0.033, 0.066]).all(|(a, b)| (a - b).abs() < 1e-9));

        // Arriving a little early and late, then after a second without any,
        // and at half the rate in the dark.
        let wavers = |n: usize| ((n * 7) % 5) as f64 * 0.002 - 0.004;
        let truth: Vec<f64> = (0..90).map(|n| (n + n.max(60) - 60) as f64 / 30.0 + f64::from(u8::from(n >= 40))).collect();
        let smooth = steady(&truth.iter().enumerate().map(|(n, t)| t + wavers(n)).collect::<Vec<_>>());
        for (n, (a, b)) in smooth.iter().zip(&truth).enumerate() {
            let edge = [0usize, 40, 60, 90].iter().any(|e| n.abs_diff(*e) < 4);
            assert!((a - b).abs() < if edge { 0.0045 } else { 0.0012 }, "{n}: {a} for {b}");
        }

        let shown = |at| nearest(&[0.0, 0.03, 0.06, 1.0], at);
        assert_eq!([-0.01, 0.0, 0.014, 0.016, 0.05, 0.9, 0.96, 1.0, 9.0].map(shown), [0, 0, 0, 1, 2, 2, 3, 3, 3]);
        assert_eq!(nearest(&[], 1.0), 0);
    }

    #[test]
    fn each_moment_shows_the_picture_taken_nearest_to_it() {
        // Picture `n` is as bright as `n`. They come unevenly, and the camera
        // stops for a second.
        let path = std::env::temp_dir().join(format!("hypergsr-uneven-{}.mkv", std::process::id()));
        let uneven = "nullsrc=s=64x64:r=30:d=1,geq=lum=40+N*5:cb=128:cr=128,settb=1/1000,\
                      setpts=PTS+mod(N\\,3)*9+gte(N\\,20)*1000";
        let made = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", uneven])
            .args(["-c:v", "libx264", "-preset", "superfast", "-qp", "1", "-pix_fmt", "yuv420p"])
            .args(["-enc_time_base", "1:1000", "-f", "matroska"])
            .arg(&path)
            .status();
        assert!(made.is_ok_and(|s| s.success()));
        let clock = vec![ClockSpan { shift: 0.0, zero: 100.0, last: f64::INFINITY }];
        let scenes = vec![(0.0, CameraLayout::Full)];
        let clip = WebcamClip { path: path.clone(), mirror: false, scenes, ..clip(clock) };
        let times = steady(&stamps(&path).0);
        assert_eq!(times.len(), 30);
        // From the beginning, and from the middle on.
        for (fps, from) in [(60.0, 0.0), (24.0, 0.0), (60.0, 0.41), (30.0, 1.83)] {
            let moments: Vec<f64> = (0..).map(|i| from + i as f64 / fps).take_while(|t| *t < 2.0).collect();
            let mut feed = WebcamFeed::open(&clip, &moments, (64, 64), &VideoEncoder::X264).unwrap();
            for t in moments {
                let picture = feed.picture_at(clip.moment(t).unwrap(), false).unwrap();
                let n = (f64::from(picture.nv12().luma[2080]) - 40.0) / 5.0;
                assert!((n - n.round()).abs() < 0.3, "{n} at {t}");
                let off = times[n.round() as usize] - t;
                let closest = times.iter().map(|x| (x - t).abs()).fold(f64::INFINITY, f64::min);
                assert!(off.abs() < closest + 0.002 || (0.7..1.7).contains(&t) && off < 0.0, "at {t}: off by {off}");
            }
            assert!(feed.picture_at(2.7, false).is_none());
            assert!(feed.picture_at(2.7, true).is_some());
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_camera_that_records_nothing_leaves_no_file() {
        let out = std::env::temp_dir().join(format!("hypergsr-cam-{}.webcam.mkv", std::process::id()));
        let missing = Path::new("/dev/hypergsr-no-such-camera");
        let cam = WebcamRecorder::start(missing, &out, false).expect("FFmpeg starts");
        assert!(cam.finish().is_none());
        assert!(!out.exists());
        // Dropped while running: stopped, and its file removed.
        let cam = WebcamRecorder::start(missing, &out, false).expect("FFmpeg starts");
        drop(cam);
        assert!(!out.exists());
    }

    #[test]
    fn pictures_that_cannot_be_read_are_not_thrown_away() {
        let file = std::env::temp_dir().join(format!("hypergsr-broken-camera-{}.mkv", std::process::id()));
        std::fs::write(&file, vec![0; 2000]).unwrap();
        assert_eq!(first_picture(&file, 100.0), None, "no more than a header");
        std::fs::write(&file, vec![0; 200_000]).unwrap();
        assert_eq!(first_picture(&file, 100.0), Some(100.5));
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn reads_the_first_stamp() {
        let banner = "Input #0, matroska,webm, from 'a.mkv':\n  Duration: 00:00:02.03, start: 12345.678000, bitrate: 10 kb/s\n";
        assert_eq!(parse_start(banner), Some(12345.678));
    }

    #[test]
    fn takes_the_largest_widescreen_mode_up_to_1080p() {
        let line = "[v4l2] Compressed:       mjpeg :          Motion-JPEG : 1280x720 800x600 640x480 352x288";
        let raw = "\n[v4l2] Raw       :     yuyv422 :           YUYV 4:2:2 : 640x480 1920x1080";
        assert_eq!(pick_mode(&format!("{line}{raw}")), Some((1280, 720)));
        assert_eq!(pick_mode("mjpeg : x : 640x480 3840x2160 1920x1080 1280x720 1280x960"), Some((1920, 1080)));
        assert_eq!(pick_mode("mjpeg : x : 640x480 320x240"), Some((640, 480)));
        assert_eq!(pick_mode(raw), None);
    }

    #[test]
    fn scene_changes_land_on_the_joined_timeline() {
        let clock = [
            ClockSpan { shift: 0.0, zero: 101.0, last: 10.0 },
            ClockSpan { shift: 10.0, zero: 130.0, last: f64::INFINITY },
        ];
        assert_eq!(video_time(&clock, 100.0), 0.0);
        assert_eq!(video_time(&clock, 105.0), 4.0);
        // While the screen share was broken: when the next part starts.
        assert_eq!(video_time(&clock, 120.0), 10.0);
        assert_eq!(video_time(&clock, 131.0), 11.0);
    }

    /// A gray frame with room for a camera, and a red picture.
    fn canvas(w: usize, h: usize) -> (Vec<u8>, Vec<u16>) {
        (vec![126; w * h], vec![128 | (128 << 8); w * h / 4])
    }

    fn red(w: usize, h: usize) -> Picture {
        let mut bytes = vec![81u8; w * h];
        bytes.extend([90u8, 240].iter().cycle().take(w * h / 2));
        Picture::from_nv12(&bytes, w, h)
    }

    #[test]
    fn the_bubble_is_round_with_a_ring_and_stays_in_frame() {
        let (w, h) = (640, 480);
        let (mut luma, mut chroma) = canvas(w, h);
        let pose = clip(Vec::new()).stage(w, h).pose(CameraLayout::Bubble);
        draw_camera(&mut luma, &mut chroma, (w, h), (&red(1280, 720), None), &pose);
        let (cx, cy, r) = (pose.x + pose.w / 2.0, pose.y + pose.h / 2.0, pose.w / 2.0);
        let at = |x: f32, y: f32| luma[y as usize * w + x as usize];
        assert_eq!(at(cx, cy), 81);
        assert_eq!(chroma[(cy as usize / 2) * (w / 2) + cx as usize / 2], 90 | (240 << 8));
        assert!(at(cx + r + 1.0, cy) > 190, "ring {}", at(cx + r + 1.0, cy));
        // The box's corner is outside the circle: background, if shaded.
        let corner = at(pose.x + 3.0, pose.y + 3.0);
        assert!((90..=126).contains(&corner), "corner {corner}");
        assert_eq!(at(10.0, 10.0), 126);
    }

    #[test]
    fn a_full_camera_covers_every_pixel_and_a_hidden_one_none() {
        let (w, h) = (320, 180);
        let stage = clip(Vec::new()).stage(w, h);
        let (mut luma, mut chroma) = canvas(w, h);
        draw_camera(&mut luma, &mut chroma, (w, h), (&red(640, 480), None), &stage.pose(CameraLayout::Hidden));
        assert!(luma.iter().all(|&v| v == 126));
        draw_camera(&mut luma, &mut chroma, (w, h), (&red(640, 480), None), &stage.pose(CameraLayout::Full));
        assert!(luma.iter().all(|&v| v == 81), "{:?}", luma.iter().position(|&v| v != 81));
        assert!(chroma.iter().all(|&v| v == 90 | (240 << 8)));
    }

    #[test]
    fn a_small_camera_is_averaged_not_skipped_over() {
        // One-pixel stripes average to gray instead of flickering.
        let (sw, sh) = (1280, 720);
        let mut bytes: Vec<u8> = (0..sw * sh).map(|i| if i % 2 == 0 { 40 } else { 200 }).collect();
        bytes.extend(std::iter::repeat_n(128u8, sw * sh / 2));
        let (w, h) = (640, 360);
        let (mut luma, mut chroma) = canvas(w, h);
        let pose = clip(Vec::new()).stage(w, h).pose(CameraLayout::Bubble);
        draw_camera(&mut luma, &mut chroma, (w, h), (&Picture::from_nv12(&bytes, sw, sh), None), &pose);
        let (cx, cy) = ((pose.x + pose.w / 2.0) as usize, (pose.y + pose.h / 2.0) as usize);
        for x in cx - 10..cx + 10 {
            assert!((luma[cy * w + x] as i32 - 120).abs() <= 2, "{}", luma[cy * w + x]);
        }
    }

    #[test]
    fn a_camera_that_dies_says_so_once() {
        let out = std::env::temp_dir().join(format!("hypergsr-dead-{}.webcam.mkv", std::process::id()));
        let mut cam = WebcamRecorder::start(Path::new("/dev/hypergsr-no-such-camera"), &out, false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let reason = loop {
            if let Some(reason) = cam.poll_failure() {
                break reason;
            }
            assert!(Instant::now() < deadline, "no failure reported");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(reason.contains("unplugged"), "{reason}");
        assert_eq!(cam.poll_failure(), None);
        assert!(cam.finish().is_none());
    }

    /// 45 pictures of grey stripes, brighter from one to the next, starting
    /// again after eight. Key pictures are a second apart.
    fn striped_clip(name: &str) -> WebcamClip {
        let path = std::env::temp_dir().join(format!("hgsr_test_{name}_{}.mkv", std::process::id()));
        let stripes = "color=gray:s=320x180:r=30:d=1.5,format=yuv420p,\
                       geq=lum='if(mod(floor(X/2),2),60,140)+mod(N,8)*8':cb=128:cr=128";
        let made = Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", stripes])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-crf", "4", "-g", "30", "-sc_threshold", "0"])
            .arg(&path)
            .status();
        assert!(made.is_ok_and(|s| s.success()));
        let scenes = vec![(0.0, CameraLayout::Full)];
        WebcamClip { path, start: 0.0, scenes, ..clip(vec![ClockSpan { shift: 0.0, zero: 0.0, last: 1.5 }]) }
    }

    /// Brightness of a picture's middle row, and how much that varies.
    fn brightness(picture: &Picture) -> (f32, f32) {
        let row = &picture.nv12().luma[picture.h / 2 * picture.w..][..picture.w];
        let mean = row.iter().map(|v| *v as f32).sum::<f32>() / row.len() as f32;
        (mean, row.iter().map(|v| (*v as f32 - mean).abs()).sum::<f32>() / row.len() as f32)
    }

    #[test]
    fn blurred_pictures_arrive_in_order_also_across_a_cut() {
        let sharp = striped_clip("feed");
        let blurred = WebcamClip { blur: RoomBlur::Strong, ..sharp.clone() };
        // Pictures 12 to 29 are cut out, and nothing is there after 44.
        let wanted: Vec<u32> = (3..12).chain(30..60).collect();
        let moments: Vec<f64> = wanted.iter().map(|&k| f64::from(k) / FPS).collect();
        for (clip, contrast) in [(&sharp, 35.0..45.0), (&blurred, 0.0..8.0)] {
            let mut feed = WebcamFeed::open(clip, &moments, (640, 360), &VideoEncoder::X264).unwrap();
            for (&k, &at) in wanted.iter().zip(&moments) {
                let picture = feed.picture_at(at, true).expect("a picture");
                let (mean, varies) = brightness(&picture);
                // Blurred in linear light, stripes come out a bit brighter.
                let expected = 100.0 + (k.min(44) % 8) as f32 * 8.0;
                assert!((-2.0..9.0).contains(&(mean - expected)), "picture {k}: {mean} instead of {expected}");
                assert!(contrast.contains(&varies), "picture {k}: {varies}");
            }
            assert!(feed.picture_at(80.0 / FPS, false).is_none());
        }
        let _ = std::fs::remove_file(sharp.path);
    }

    #[test]
    fn pictures_keep_their_colors_however_they_are_decoded() {
        // Graphics cards decode to NV12, and so does this without one.
        for (stated, size) in [("unknown", (1280, 720)), ("smpte170m", (1280, 720)), ("unknown", (640, 360)), ("smpte170m", (640, 360))] {
            let path = std::env::temp_dir().join(format!("hypergsr-camera-colors-{}.mkv", std::process::id()));
            let range = if stated == "unknown" { stated } else { "tv" };
            let say = format!("scale=out_range=tv:out_color_matrix=bt601,format=nv12,setparams=colorspace={stated}:range={range}");
            let made = Command::new("ffmpeg")
                .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "color=0x1EC83C:s=1280x720:r=30:d=0.1"])
                .args(["-vf", &say, "-c:v", "rawvideo", "-colorspace", stated, "-color_range", range])
                .arg(&path)
                .status();
            assert!(made.unwrap().success());
            let reel = Reel::open(&path, crate::ffmpeg::probe_video(&path).unwrap());
            assert_eq!(reel.info.colors == Colors::Ours, stated != "unknown");
            let out = reel.decoder(0, None, size, &VideoEncoder::X264).0.output().unwrap();
            assert!(out.stderr.is_empty() && out.stdout.len() == reel.len() * size.0 * size.1 * 3 / 2);
            let picture = Picture::from_nv12(&out.stdout, size.0, size.1);
            let green = (picture.nv12().luma[0], picture.nv12().chroma[0].to_le_bytes());
            let off = [(green.0, 130), (green.1[0], 92), (green.1[1], 63)].map(|(is, wanted): (u8, u8)| is.abs_diff(wanted));
            assert!(off.iter().all(|&d| d <= 3), "{stated} {size:?}: {green:?}");
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn key_pictures_come_with_their_times() {
        let clip = striped_clip("glance");
        let info = crate::ffmpeg::probe_video(&clip.path).unwrap();
        let (seen, all) = glance(&clip, &info, 0.0, |n, picture, _| (n, brightness(picture).0)).unwrap();
        assert!(all && seen.len() == 2, "{seen:?}");
        assert!(seen[0].0.abs() < 0.001 && (seen[1].0 - 1.0).abs() < 0.001, "{seen:?}");
        // Picture 0, and picture 30 of the pattern.
        let [(0, first), (1, second)] = [seen[0].1, seen[1].1] else { panic!("{seen:?}") };
        assert!((first - 100.0).abs() < 2.0 && (second - 148.0).abs() < 2.0, "{seen:?}");
        assert_eq!(glance(&clip, &info, 5.0, |_, _, _| ()).unwrap().0.len(), 1);
        let _ = std::fs::remove_file(&clip.path);
        assert_eq!(glance(&clip, &info, 0.0, |_, _, _| ()).unwrap(), (Vec::new(), false));
    }

    #[test]
    fn camera_seconds_follow_the_clock_and_stay_within_it() {
        let c = clip(vec![
            ClockSpan { shift: 0.0, zero: 101.0, last: 5.0 },
            ClockSpan { shift: 5.0, zero: 120.0, last: 3.0 },
        ]);
        // The camera started a second before the video.
        assert_eq!([0.0, 2.5, 5.0, 7.0, 99.0].map(|t| c.camera_sec(t)), [1.0, 3.5, 20.0, 22.0, 23.0]);
        let late = WebcamClip { start: 102.0, ..c };
        assert_eq!(late.camera_sec(0.5), 0.0);
        assert_eq!(WebcamClip { clock: Vec::new(), ..late }.camera_sec(3.0), 0.0);
    }

    #[test]
    fn small_places_need_only_small_pictures() {
        let at = |layout, out| {
            let c = WebcamClip { scenes: vec![(0.0, layout)], ..clip(Vec::new()) };
            c.drawn_at_most((1920, 1080), out, &Default::default())
        };
        // A bubble a fifth as high as the video, and the camera alone.
        assert!((at(CameraLayout::Bubble, (1920, 1080)) - 0.2).abs() < 0.01);
        assert_eq!(at(CameraLayout::Full, (1920, 1080)), 1.0);
        assert_eq!(at(CameraLayout::Full, (3840, 2160)), 2.0);
        assert_eq!(at(CameraLayout::Hidden, (1920, 1080)), 0.0);
    }

    #[test]
    fn projects_from_before_keep_their_look() {
        let mut saved = serde_json::to_value(clip(Vec::new())).unwrap();
        for new in ["blur", "follow"] {
            assert!(saved.as_object_mut().unwrap().remove(new).is_some());
        }
        let read: WebcamClip = serde_json::from_value(saved).unwrap();
        assert_eq!((read.blur, read.follow), (RoomBlur::Off, false));
    }
}
