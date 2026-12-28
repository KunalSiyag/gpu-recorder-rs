//! Turns a raw capture into the final video: the cursor-following zoom, the
//! presentation background, cuts, and the output shape are applied in one
//! pass.
//!
//! One FFmpeg decodes, one encodes, and between them several frames are
//! painted at the same time, while the sound (see `sound`) and the camera's
//! pictures (see `webcam`) are prepared beside them. When nothing would
//! change a pixel, the capture is only remuxed, which takes a moment.

use crate::activity::Changes;
use crate::backgrounds::{corner_mask, render_canvas, ContentRect};
use crate::cursor_track::{self, CursorTrack, Placement, PreparedShape};
use crate::backdrop;
use crate::encoder::RecordedZoomEvent;
use crate::ffmpeg::{self, Colors, VideoEncoder};
use crate::framing;
use crate::helper::{self, Helper, Relay, Unreadable};
use crate::resample::{bytes, bytes_mut, Axis, Resized, Sample};
use crate::scene::{self, Pose, Stage};
use crate::settings::{Aspect, BackgroundKind, BackgroundSettings, CameraLayout, ExportFormat, Quality, Region};
use crate::sound::Sound;
use crate::webcam::{self, Picture, WebcamClip, WebcamFeed};
use crate::zoom_plan::{self, Camera, Moment, Pointer};
use anyhow::{anyhow, bail, Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use parking_lot::Mutex;
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct RenderJob {
    /// Raw capture written by the capture helper (fragmented MP4).
    pub capture: PathBuf,
    /// Final MP4 path.
    pub output: PathBuf,
    pub events: Vec<RecordedZoomEvent>,
    pub auto_zoom: bool,
    /// How the zoom looks and what starts it.
    #[serde(default)]
    pub zoom: zoom_plan::Style,
    /// Region of the monitor that was captured; cursor telemetry is relative
    /// to the whole monitor.
    pub region: Option<Region>,
    pub background: BackgroundSettings,
    pub quality: Quality,
    pub fps: u32,
    /// The cursor recorded beside a capture that has none drawn in; it is
    /// drawn on a smoothed path, `cursor_scale` times its size.
    pub cursor: Option<CursorTrack>,
    pub cursor_scale: f32,
    /// Show a ripple where each recorded click happened.
    pub click_ripples: bool,
    /// Video-time ranges `(start, end)` left out of the output: a countdown,
    /// pauses, a trim. `end` may be infinite.
    pub cuts: Vec<(f64, f64)>,
    pub aspect: Aspect,
    pub format: ExportFormat,
    /// The webcam, drawn as its scenes say.
    #[serde(default)]
    pub webcam: Option<crate::webcam::WebcamClip>,
    /// Bring the sound to an even, standard loudness (see `voice`).
    #[serde(default)]
    pub level_voice: bool,
    /// Keeps the capture of a `project` from being deleted while this job, or
    /// one made from it, is still around.
    #[serde(skip)]
    pub held: Option<Arc<std::fs::File>>,
}

/// The parts of a `duration`-second video that `cuts` keep, in order.
pub fn kept_ranges(cuts: &[(f64, f64)], duration: f64) -> Vec<(f64, f64)> {
    let mut cuts: Vec<(f64, f64)> = cuts
        .iter()
        .map(|&(a, b)| (a.max(0.0), b.min(duration)))
        .filter(|(a, b)| b > a)
        .collect();
    cuts.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut kept = Vec::new();
    let mut at = 0.0;
    for (a, b) in cuts {
        if a > at {
            kept.push((at, a));
        }
        at = at.max(b);
    }
    if duration > at {
        kept.push((at, duration));
    }
    kept
}

/// `kept` on whole frames, so the sound of each part is exactly as long as
/// its pictures. Dozens of cuts would otherwise add up to a visible offset.
pub(crate) fn on_frames(kept: Vec<(f64, f64)>, fps: f64) -> Vec<(f64, f64)> {
    let snap = |t: f64| if t.is_finite() { (t * fps).round() / fps } else { t };
    kept.into_iter().map(|(a, b)| (snap(a), snap(b))).filter(|(a, b)| b > a).collect()
}

/// How FFmpeg can be told to do what [`Sound`] does to the cuts, which gets
/// slow with many of them.
///
/// Audio filter that keeps what `kept` keeps (video time; the video's first
/// frame sits at `video_start` in the file) and closes the gaps. Sound is
/// cut in pieces of 1.3 ms and fades over a few at each cut, which would
/// click otherwise.
pub(crate) fn audio_select(kept: &[(f64, f64)], video_start: f64) -> String {
    let (mut keep, mut gain) = (Vec::new(), Vec::new());
    for (a, b) in kept {
        // Half a piece early, so a piece that begins right on a cut is
        // counted on one side of it only.
        let (a, b) = (a + video_start - 0.00067, b.min(1e6) + video_start - 0.00067);
        keep.push(format!("gte(t,{a:.5})*lt(t,{b:.5})"));
        gain.push(format!("clip(min(t-{a:.5},{b:.5}-t)/0.012,0,1)"));
    }
    format!(
        "asetnsamples=n=64:p=0,volume='{}':eval=frame,aselect='{}',asetpts=N/SR/TB",
        gain.join("+"),
        keep.join("+")
    )
}

/// Cursor at each output frame, ready to draw.
struct CursorFrames {
    shapes: Vec<PreparedShape>,
    /// Capture-pixel hotspot and 1-based shape per frame.
    path: Vec<Option<(f32, f32, usize)>>,
    scale: f32,
}

/// Where the capture's top-left corner sits in the stream the cursor track
/// is measured in.
fn cursor_crop(job: &RenderJob, track: &CursorTrack, capture: (usize, usize)) -> (f32, f32) {
    job.region.map_or((0.0, 0.0), |r| {
        r.corner(track.stream_size.map_or(
            (capture.0 as f32 / r.w, capture.1 as f32 / r.h),
            |(w, h)| (w as f32, h as f32),
        ))
    })
}

impl CursorFrames {
    fn new(job: &RenderJob, info_w: usize, info_h: usize, frames: usize) -> Option<Self> {
        let track = job.cursor.as_ref()?;
        let crop = cursor_crop(job, track, (info_w, info_h));
        Some(Self {
            shapes: track.shapes.iter().map(PreparedShape::new).collect(),
            path: track.frames(job.fps, frames, crop),
            scale: job.cursor_scale.clamp(1.0, 2.0),
        })
    }

    fn draw(&self, index: u64, frame: &mut [u16], compositor: &Compositor, cam: Camera) {
        let Some(&Some((x, y, shape))) = self.path.get(index as usize) else { return };
        let Some(shape) = self.shapes.get(shape - 1) else { return };
        let place = compositor.placement(cam);
        cursor_track::draw_nv12(bytes_mut(frame), compositor.w, compositor.h, place, shape, (x, y), self.scale);
    }
}

/// Video time and capture-pixel position of each click to show a ripple
/// for. With a cursor track, the ripple sits on the drawn cursor.
fn click_points(job: &RenderJob, capture: (usize, usize), cursor: Option<&CursorFrames>) -> Vec<(f64, f32, f32)> {
    if !job.click_ripples {
        return Vec::new();
    }
    job.events
        .iter()
        .filter(|e| e.clicked && !e.on_recorder)
        .filter_map(|e| {
            let t = f64::from(e.timestamp_sec);
            let (x, y) = match cursor {
                Some(c) => {
                    let (x, y, _) = (*c.path.get((t * job.fps as f64).round() as usize)?)?;
                    (x, y)
                }
                None => {
                    let (x, y) = on_picture(job, e)?;
                    (x * capture.0 as f32, y * capture.1 as f32)
                }
            };
            Some((t, x, y))
        })
        .collect()
}

/// `at` in parts of the recorded picture, or `None` outside of it. The very
/// edge counts as inside.
fn inside((x, y): (f32, f32)) -> Option<(f32, f32)> {
    let fits = |v: f32| (-0.005..=1.005).contains(&v);
    (fits(x) && fits(y)).then_some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
}

/// Where the screen-wide telemetry has the cursor on the recorded picture.
fn on_picture(job: &RenderJob, e: &RecordedZoomEvent) -> Option<(f32, f32)> {
    let at = job.region.map_or((e.cursor_x, e.cursor_y), |r| r.map_point(e.cursor_x, e.cursor_y));
    inside(at).filter(|_| !e.off_capture)
}

/// The camera path for the `video_sec` seconds recorded in `capture` pixels,
/// or `None` where it never moves in.
fn camera_track(job: &RenderJob, video_sec: f64, capture: (usize, usize)) -> Option<Vec<Camera>> {
    if !job.auto_zoom {
        return None;
    }
    // Read only once the plan asks for it.
    let changes = std::cell::OnceCell::new();
    let busy = |t: f64, view| changes.get_or_init(|| Changes::read(&job.capture)).go_on_in(t, view);
    Telemetry::new(job, video_sec, capture)?.camera_path(&job.cuts, &busy)
}

/// What the zoom of a recording follows, whatever is cut from it.
pub(crate) struct Telemetry {
    moments: Vec<Moment>,
    style: zoom_plan::Style,
    video_sec: f64,
    aspect: f32,
}

impl Telemetry {
    /// For `video_sec` seconds recorded in `capture` pixels, if there is any.
    pub(crate) fn new(job: &RenderJob, video_sec: f64, capture: (usize, usize)) -> Option<Self> {
        let aspect = capture.0 as f32 / capture.1.max(1) as f32;
        (!job.events.is_empty()).then(|| Self { moments: pointer_moments(job, capture), style: job.zoom, video_sec, aspect })
    }

    /// The path without `cuts`, or `None` where it never moves in. `busy`
    /// tells whether something goes on at a moment in a view.
    fn camera_path(&self, cuts: &[(f64, f64)], busy: &dyn Fn(f64, Camera) -> bool) -> Option<Vec<Camera>> {
        let frames = (self.video_sec * zoom_plan::PATH_FPS).ceil() as usize + 2;
        let kept = kept_ranges(cuts, self.video_sec);
        let track = zoom_plan::camera_path(&self.moments, &kept, frames, self.aspect, &self.style, busy);
        track.iter().any(|&(_, _, z)| z > 1.01).then_some(track)
    }
}

/// The pointer on the recorded picture over time. A cursor track knows best
/// where it is, being measured on the recorded stream itself (a window, or
/// the right display); clicks and zooms by hand come from the live telemetry.
fn pointer_moments(job: &RenderJob, capture: (usize, usize)) -> Vec<Moment> {
    let track = job.cursor.as_ref().map(|track| (track, cursor_crop(job, track, capture)));
    let (w, h) = (capture.0.max(1) as f32, capture.1.max(1) as f32);
    let moment = |t: f64, e: &RecordedZoomEvent, lock: f32, clicked: bool| {
        let found = match &track {
            Some((track, crop)) => {
                let shown = track.position_at(t).map(|at| (at, Pointer::Shown));
                shown
                    .or_else(|| Some((track.hidden_at(t)?, Pointer::Hidden)))
                    .and_then(|((x, y), pointer)| Some((inside(((x - crop.0) / w, (y - crop.1) / h))?, pointer)))
            }
            None => on_picture(job, e).map(|at| (at, Pointer::Shown)),
        };
        let ((x, y), pointer) = found.unwrap_or(((0.5, 0.5), Pointer::Away));
        let pointer = if e.on_recorder && pointer == Pointer::Shown { Pointer::OnRecorder } else { pointer };
        Moment { t, x, y, pointer, clicked, lock }
    };
    let mut moments = Vec::new();
    let mut samples = track.iter().flat_map(|(track, _)| &track.samples).map(|s| s.t).peekable();
    for (i, (e, lock)) in job.events.iter().zip(zooms_by_hand(&job.events)).enumerate() {
        let t = f64::from(e.timestamp_sec);
        moments.push(moment(t, e, lock, e.clicked));
        // The telemetry has few entries while the pointer rests, which is
        // when apps hide it. The track says so.
        let next = job.events.get(i + 1).map_or(f64::INFINITY, |e| f64::from(e.timestamp_sec));
        while let Some(at) = samples.next_if(|&at| at < next) {
            if at > t {
                moments.push(moment(at, e, lock, false));
            }
        }
    }
    moments
}

/// The zoom held by hand at each event, 0 where none is. The live camera
/// takes its time to get there; this has it from the first moment on.
fn zooms_by_hand(events: &[RecordedZoomEvent]) -> Vec<f32> {
    const LIVE_LAG_SEC: f32 = 0.6;
    let mut ahead = 0;
    (0..events.len())
        .map(|i| {
            if !events[i].manual_lock {
                return 0.0;
            }
            ahead = ahead.max(i);
            while events.get(ahead + 1).is_some_and(|next| {
                next.manual_lock && next.timestamp_sec <= events[i].timestamp_sec + LIVE_LAG_SEC
            }) {
                ahead += 1;
            }
            events[ahead].zoom.clamp(1.25, 3.5)
        })
        .collect()
}

/// In a render's progress: stop, and leave nothing behind.
pub const CANCELLED: u32 = u32::MAX;

/// Moves `progress` on to `permille`, unless the render was called off.
fn go_on(progress: &AtomicU32, permille: u32) -> Result<()> {
    let mut now = progress.load(Ordering::Relaxed);
    while now != CANCELLED {
        match progress.compare_exchange_weak(now, permille, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Ok(()),
            Err(other) => now = other,
        }
    }
    bail!("cancelled")
}

fn is_wanted(progress: &AtomicU32) -> bool {
    progress.load(Ordering::Relaxed) != CANCELLED
}

/// A finished video.
#[derive(Debug, Clone)]
pub struct Rendered {
    pub video: PathBuf,
    /// What is missing in it, in a sentence for people.
    pub lacks: Option<String>,
}

/// Something that a finished video should have and does not.
struct Lack {
    /// This and why, for people.
    says: String,
    /// It may be there when the video is rendered once more.
    again: bool,
}

impl Lack {
    fn new(what: &str, err: &anyhow::Error) -> Self {
        eprintln!("[HyperGSR] {what} is missing: {err:#}");
        let broken = err.is::<Unreadable>();
        let why = if broken { "the recording cannot be read to its end" } else { "FFmpeg stopped too early" };
        Self { says: format!("{what} is missing, because {why}"), again: !broken }
    }
}

/// Where videos will be that are not finished yet. Two exports can go on at
/// the same time, and each needs a name of its own.
static PROMISED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Keeps `output` for a render that follows, unless something is there or it
/// is promised to another one.
pub fn promise(output: &Path) -> bool {
    let mut promised = PROMISED.lock();
    let free = !output.exists() && !promised.iter().any(|p| p == output);
    if free {
        promised.push(output.to_path_buf());
    }
    free
}

/// Renders `job` to its output. `progress` is updated in permille;
/// [`CANCELLED`] in it calls the render off.
pub fn render(job: &RenderJob, progress: &AtomicU32) -> Result<Rendered> {
    let rendered = render_at_ease(job, progress);
    PROMISED.lock().retain(|p| *p != job.output);
    crate::return_memory(std::time::Duration::ZERO);
    rendered
}

fn render_at_ease(job: &RenderJob, progress: &AtomicU32) -> Result<Rendered> {
    go_on(progress, 0)?;
    std::thread::scope(|s| {
        // On a thread of its own: Linux gives every thread its own priority,
        // which threads and programs started from it inherit.
        let work = s.spawn(|| {
            // Keep the desktop responsive.
            unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
            render_quietly(job, &ffmpeg::capabilities().encoder, progress)
        });
        work.join().unwrap_or_else(|_| bail!("studio render failed: it crashed"))
    })
}

fn render_quietly(job: &RenderJob, encoder: &VideoEncoder, progress: &AtomicU32) -> Result<Rendered> {
    let info = ffmpeg::probe_video(&job.capture)?;
    let video_sec = (info.duration_sec - info.video_start_sec).max(0.0);
    let expected = ((video_sec * job.fps as f64).round() as u64).max(1);
    // Container durations can exceed the video by a few frames (audio tail).
    let slack = (job.fps as u64 / 2).max(3);
    let (src_w, src_h) = (info.width, info.height);
    let (w, h) = job.aspect.output_size((src_w, src_h));
    let kept = if job.cuts.is_empty() {
        vec![(0.0, f64::INFINITY)]
    } else {
        on_frames(kept_ranges(&job.cuts, video_sec + 1.0), job.fps as f64)
    };
    if kept.is_empty() {
        bail!("nothing is left after the cuts");
    }
    if job.format == ExportFormat::WebM && !ffmpeg::writes_webm() {
        bail!("the FFmpeg on this computer cannot write WebM; MP4 works");
    }
    let path = OnceLock::new();
    let path = || path.get_or_init(|| camera_track(job, video_sec, (src_w, src_h)));
    let plain = (w, h) == (src_w, src_h)
        && job.cuts.is_empty()
        && job.format == ExportFormat::Mp4
        && !job.background.is_enabled()
        && job.cursor.is_none()
        && job.webcam.is_none()
        && click_points(job, (src_w, src_h), None).is_empty()
        && path().is_none();
    let sound = |from: f64| {
        if !info.has_audio || job.format == ExportFormat::Gif {
            Audio::None
        } else if job.level_voice || !job.cuts.is_empty() || !info.mp4_audio {
            let parts = kept.iter().map(|&(a, b)| (a + from, b + from)).collect();
            Audio::Made(Sound { file: job.capture.clone(), parts, level: job.level_voice })
        } else {
            Audio::Copied
        }
    };
    let growing = Growing::beside(&job.output, job.format)?;
    if plain {
        // Everything is kept, also sound from before the first picture.
        match remux(job, &sound(0.0), &growing.path, progress) {
            Ok(lacks) => return finished(job, growing, lacks, progress),
            Err(err) => {
                go_on(progress, 0)?;
                // A file from elsewhere can hold what an MP4 cannot.
                eprintln!("[HyperGSR] {err:#}; encoding it again");
            }
        }
    }

    if src_w < 16 || src_h < 16 {
        bail!("its picture is too small, {src_w}x{src_h}");
    }
    let audio = sound(info.video_start_sec);
    let fps = job.fps as f64;
    let first_frame = (kept[0].0 * fps).floor() as u64;
    let end = kept.last().map_or(f64::INFINITY, |r| r.1);
    let last_frame = if end.is_finite() { ((end * fps).ceil() as u64).min(expected) } else { expected };
    let window = DecodeWindow {
        frames: first_frame..last_frame.max(first_frame + 1),
        bounded: end.is_finite(),
        kept: if job.cuts.is_empty() { None } else { Some(kept.clone()) },
    };
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let plan = Plan { job, info: &info, size: (w, h), window: &window, audio: &audio, slack, tmp: &growing.path, painters: (threads / 2).clamp(2, 6) };

    // FFmpeg takes a while to get going, so it starts before the rest is
    // worked out.
    let helpers = plan.start(encoder, false);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.clamp(2, 16))
        .thread_name(|i| format!("hypergsr-render-{i}"))
        .build()
        .context("cannot start render threads")?;
    let (motion, painter) = pool.install(|| {
        rayon::join(
            || {
                let motion = Motion::new(job, &info, path().clone());
                // Looked for now, not while the first frames wait.
                if let Some(clip) = job.webcam.as_ref().filter(|clip| clip.follow) {
                    motion.know_faces(backdrop::face_path(clip));
                }
                motion
            },
            || Painter::new(job, (src_w, src_h), (src_w, src_h), (w, h)),
        )
    });
    let look = (&motion, &painter?);
    let first = helpers.and_then(|helpers| plan.run(helpers, look, progress));
    let was_careful = *encoder == VideoEncoder::X264 && info.colors != Colors::Hd;
    let why = match &first {
        Ok(lacks) => lacks.iter().find(|l| l.again).map(|l| l.says.clone()),
        Err(err) => Some(format!("{err:#}")).filter(|why| !was_careful && !why.contains("No space left")),
    };
    let rendered = match why.filter(|_| go_on(progress, 0).is_ok()) {
        // The graphics card can be out of memory or encoder sessions, and an
        // FFmpeg can lack a filter. This way is slower but always there.
        Some(why) => {
            eprintln!("[HyperGSR] {why}; rendering again without the graphics card");
            plan.start(&VideoEncoder::X264, true).and_then(|helpers| plan.run(helpers, look, progress))
        }
        None => first,
    };
    finished(job, growing, rendered.map_err(|err| anyhow!("studio render failed: {err:#}"))?, progress)
}

/// The hidden file beside a video's place that it grows in. It is locked, so
/// that no other render takes it, and gone when this is.
struct Growing {
    path: PathBuf,
    _lock: std::fs::File,
}

impl Growing {
    /// Leftovers of renders that were killed are used again, or removed when
    /// they are old.
    fn beside(output: &Path, format: ExportFormat) -> Result<Self> {
        const MARK: &str = ".rendering.";
        let day = std::time::Duration::from_secs(24 * 3600);
        for file in output.parent().and_then(|dir| dir.read_dir().ok()).into_iter().flatten().flatten() {
            let name = file.file_name();
            let old = || file.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > day));
            if name.to_string_lossy().starts_with('.') && name.to_string_lossy().contains(MARK) && old() {
                let _ = std::fs::remove_file(file.path());
            }
        }
        let stem = output.file_stem().and_then(|s| s.to_str()).unwrap_or("HyperGSR");
        let mut n = 1;
        loop {
            let other = if n == 1 { String::new() } else { format!(".{n}") };
            let path = output.with_file_name(format!(".{stem}{other}{MARK}{}", format.extension()));
            let file = std::fs::File::options().create(true).append(true).open(&path);
            let file = file.with_context(|| format!("cannot write to {}", path.display()))?;
            // A disk that knows no locks has to do without.
            if !matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
                return Ok(Self { path, _lock: file });
            }
            n += 1;
        }
    }

    fn move_to(mut self, output: &Path) -> Result<()> {
        std::fs::rename(&self.path, output).context("cannot save the video")?;
        // From now on another render can have a file with this name.
        self.path = PathBuf::new();
        Ok(())
    }
}

impl Drop for Growing {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Puts the rendered file in its place.
fn finished(job: &RenderJob, growing: Growing, lacks: Vec<Lack>, progress: &AtomicU32) -> Result<Rendered> {
    go_on(progress, 990)?;
    match job.format {
        ExportFormat::Gif => gif_from(&growing.path, &job.output, progress)?,
        _ => growing.move_to(&job.output)?,
    }
    progress.store(1000, Ordering::Relaxed);
    let lacks = lacks.into_iter().map(|l| l.says).reduce(|a, b| format!("{a}. {b}"));
    Ok(Rendered { video: job.output.clone(), lacks })
}

/// Saves a capture whose pictures stay as they are.
fn remux(job: &RenderJob, audio: &Audio, tmp: &Path, progress: &AtomicU32) -> Result<Vec<Lack>> {
    let mut cmd = ffmpeg::command();
    cmd.args(["-loglevel", "error", "-y", "-i"]).arg(&job.capture);
    let sound = match audio {
        Audio::Made(sound) => Some((sound, sound_input(&mut cmd)?)),
        _ => None,
    };
    match sound {
        Some(_) => cmd.args(["-map", "0:v:0", "-map", "1:a", "-c:v", "copy", "-c:a", "aac", "-b:a", "192k"]),
        None => cmd.args(["-map", "0", "-c", "copy"]),
    };
    cmd.args(["-movflags", "+faststart", "-f", "mp4"]).arg(tmp).stdout(Stdio::null());
    let muxer = Helper::start("encoder", &mut cmd)?;
    drop(cmd);
    let heard = sound.map_or(Ok(()), |(sound, mut pipe)| sound.write(&mut pipe, || {}, || is_wanted(progress)));
    go_on(progress, 990)?;
    match (muxer.finish(), heard) {
        // Another try cannot read more of it, but it may bring back a sound
        // whose decoder was stopped.
        (Err(err), _) if err.is::<Unreadable>() => Ok(vec![Lack::new("A part of the video", &err)]),
        (Ok(()), Err(err)) if err.is::<Unreadable>() => Ok(vec![Lack::new("A part of the sound", &err)]),
        (ended, heard) => ended.and(heard).map(|()| Vec::new()),
    }
}

/// Adds the finished sound as an input of `cmd` and returns the pipe to
/// write it to (see [`Sound::write`]).
fn sound_input(cmd: &mut Command) -> Result<std::io::PipeWriter> {
    let (read, write) = std::io::pipe().context("cannot make a pipe")?;
    ffmpeg::widen_pipe(&write);
    let fd = read.as_raw_fd();
    cmd.args(["-f", "wav", "-ignore_length", "1", "-i", &format!("pipe:{fd}")]);
    // SAFETY: only clears a flag, in the new process, so that this one end
    // of the pipe stays open there. `read` lives as long as `cmd`.
    unsafe {
        cmd.pre_exec(move || match libc::fcntl(read.as_raw_fd(), libc::F_SETFD, 0) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
    Ok(write)
}

/// Turns the GIF intermediate into a GIF: one palette for the whole clip,
/// weighted to what changes, then applied with ordered dithering.
fn gif_from(intermediate: &Path, output: &Path, progress: &AtomicU32) -> Result<()> {
    let (palette, gif) = (intermediate.with_extension("palette.png"), intermediate.with_extension("done.gif"));
    let run = |args: &[&str]| -> Result<()> {
        let mut cmd = ffmpeg::command();
        cmd.args(["-loglevel", "error", "-y"]).args(args);
        let mut maker = Helper::start("GIF maker", &mut cmd)?;
        while maker.child.try_wait()?.is_none() {
            go_on(progress, 990)?;
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        maker.finish()
    };
    let (src, pal, out) = (
        intermediate.display().to_string(),
        palette.display().to_string(),
        gif.display().to_string(),
    );
    let made = run(&["-i", &src, "-vf", "palettegen=stats_mode=diff", &pal]).and_then(|_| {
        run(&[
            "-i", &src, "-i", &pal, "-lavfi", "paletteuse=dither=bayer:bayer_scale=4:diff_mode=rectangle",
            "-loop", "0", "-f", "gif", &out,
        ])
    });
    let _ = std::fs::remove_file(&palette);
    made.and_then(|()| std::fs::rename(&gif, output).context("cannot save the GIF")).inspect_err(|_| {
        let _ = std::fs::remove_file(&gif);
    })
}

/// Which input frames the render reads and which it keeps.
struct DecodeWindow {
    /// The first frame that is kept, and where the last one ends.
    frames: Range<u64>,
    /// Stop there; otherwise the decoder reads to the end, which the
    /// container's duration may understate.
    bounded: bool,
    /// Video-time ranges to keep, or `None` to keep every frame.
    kept: Option<Vec<(f64, f64)>>,
}

impl DecodeWindow {
    fn keeps(&self, t: f64) -> bool {
        // A hair of tolerance: both sides are multiples of a frame.
        self.kept.as_ref().is_none_or(|kept| {
            let next = kept.partition_point(|&(_, b)| b - 1e-6 <= t);
            kept.get(next).is_some_and(|&(a, _)| t >= a - 1e-6)
        })
    }

    /// The frames to decode, without what long cuts leave out.
    fn stretches(&self, fps: f64) -> Vec<Range<u64>> {
        let Range { start, end } = self.frames;
        let kept = self.kept.iter().flatten().map(|&(a, b)| ((a * fps + 1e-3) as u64).max(start)..((b * fps - 1e-3).ceil() as u64).min(end));
        let mut parts = helper::stretches(kept.filter(|part| !part.is_empty()), fps);
        // Whatever the ranges say, the ends are those of the window.
        match parts.last_mut() {
            Some(last) => last.end = end,
            None => parts.push(start..end),
        }
        parts[0].start = start;
        parts
    }
}

/// Where the sound of the video comes from.
enum Audio {
    None,
    /// As it is in the capture.
    Copied,
    Made(Sound),
}

/// The most an MP4's index can take for `frames` pictures and their sound: 32
/// bytes for each picture, and 24 for each of the up to 94 pieces a second
/// that sound is stored in (it is 22 and 8 in practice).
fn index_size(frames: u64, fps: u32) -> u64 {
    (1 << 16) + (frames + 600) * 32 + (frames / u64::from(fps.max(1)) + 10) * 94 * 24
}

/// Encoder arguments for `format` (video, then audio), given raw NV12 input
/// first and the sound second.
fn export_args(format: ExportFormat, encoder: &VideoEncoder, quality: Quality, index_size: Option<u64>, audio: &Audio) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let push = |args: &mut Vec<String>, items: &[&str]| args.extend(items.iter().map(|s| s.to_string()));
    push(&mut args, &["-map", "0:v:0"]);
    if !matches!(audio, Audio::None) {
        push(&mut args, &["-map", "1:a?"]);
    }
    match format {
        ExportFormat::Mp4 => {
            match audio {
                Audio::None => {}
                Audio::Copied => push(&mut args, &["-c:a", "copy"]),
                Audio::Made(_) => push(&mut args, &["-c:a", "aac", "-b:a", "192k"]),
            }
            args.extend(video_args(encoder, quality));
            push(&mut args, ffmpeg::COLOR_TAGS);
            // Players on the web want the index at the front of the file.
            // Moving it there at the end copies the whole file once more, so
            // room is left for it when it is known how large it can get.
            match index_size {
                Some(size) => push(&mut args, &["-moov_size", &size.to_string()]),
                None => push(&mut args, &["-movflags", "+faststart"]),
            }
            push(&mut args, &["-f", "mp4"]);
        }
        ExportFormat::WebM => {
            let crf = match quality {
                Quality::Standard => "36",
                Quality::High => "30",
            };
            push(&mut args, &["-c:a", "libopus", "-b:a", "128k"]);
            push(&mut args, &["-c:v", "libvpx-vp9", "-deadline", "realtime", "-cpu-used", "7", "-row-mt", "1"]);
            push(&mut args, &["-crf", crf, "-b:v", "0", "-pix_fmt", "yuv420p"]);
            push(&mut args, ffmpeg::COLOR_TAGS);
            push(&mut args, &["-f", "webm"]);
        }
        ExportFormat::Gif => {
            // Frames at GIF size and rate in a near-lossless intermediate;
            // `gif_from` then makes one palette and applies it. A one-pass
            // palette would hold every frame in memory until the end.
            push(&mut args, &["-vf", "fps=15,scale='min(960,iw)':-2:flags=lanczos"]);
            push(&mut args, &["-c:v", "libx264", "-preset", "veryfast", "-crf", "10", "-pix_fmt", "yuv444p"]);
            push(&mut args, &["-f", "matroska"]);
        }
    }
    args
}

/// Encoder arguments for the finished pictures: those of a recording, with a
/// faster preset on NVIDIA cards. It looks as good, takes little more than
/// half the time, and makes the file a tenth larger.
fn video_args(encoder: &VideoEncoder, quality: Quality) -> Vec<String> {
    let mut args = ffmpeg::video_encoder_args(encoder, quality, &[]);
    if let (VideoEncoder::Nvenc, Some(preset)) = (encoder, args.iter().position(|a| a == "-preset")) {
        args[preset + 1] = "p3".to_string();
    }
    args
}

/// What is rendered, apart from how it looks.
struct Plan<'a> {
    job: &'a RenderJob,
    info: &'a ffmpeg::VideoInfo,
    /// Size of the finished video.
    size: (usize, usize),
    window: &'a DecodeWindow,
    audio: &'a Audio,
    /// Frames that may be missing at the end without anything being wrong.
    slack: u64,
    tmp: &'a Path,
    /// How many frames are painted at the same time.
    painters: usize,
}

/// What tells FFmpeg to decode the capture to one picture for every frame
/// from number `first` on, in our colors: options before the input, and a
/// filter. Frame `i` shows what the capture shows `i / fps` seconds after its
/// first picture, whatever its own frame rate or gaps are. Being `careful`
/// leaves out what is fast but not everywhere. The end has to be a number of
/// frames: `-t` would count from where the seek lands.
pub(crate) fn frames_from(first: u64, fps: u32, info: &ffmpeg::VideoInfo, careful: bool) -> (Vec<String>, String) {
    let (mut input, mut start) = (ffmpeg::KEEP_FILTERS.map(String::from).to_vec(), info.video_start_sec);
    if first > 0 {
        // A quarter of a frame early, so rounding never skips the first.
        let early = 0.25 / f64::from(fps);
        let at = format!("{:.6}", start + first as f64 / f64::from(fps) - early);
        // An accurate seek drops what began before it, also the picture that
        // is still up; the filter below needs it.
        input.extend(["-noaccurate_seek".into(), "-ss".into(), at]);
        start = early;
    }
    let colors = match info.colors {
        Colors::Ours => "",
        // `scale` goes through 16-bit RGB, which takes many times as long
        // and is less exact, but it knows every format.
        Colors::Hd if !careful => ",colorspace=iall=bt709:irange=tv:all=smpte170m:range=tv:format=yuv420p:fast=1",
        Colors::Stated => ",scale=out_color_matrix=bt601:out_range=tv",
        Colors::Hd | Colors::Unstated => ",scale=in_color_matrix=bt709:out_color_matrix=bt601:out_range=tv",
    };
    (input, format!("fps={fps}:start_time={start:.6},{}{colors}", info.to_shown()))
}

/// The programs of one render, at work.
struct Helpers {
    decoder: Relay,
    /// The frames that come from it.
    stretches: Vec<Range<u64>>,
    encoder: Helper,
    encode: ChildStdin,
    sound: Option<std::io::PipeWriter>,
    webcam: Option<std::thread::JoinHandle<Result<WebcamFeed>>>,
}

impl Plan<'_> {
    /// Being `careful` leaves out what is fast but not everywhere.
    fn start(&self, encoder: &VideoEncoder, careful: bool) -> Result<Helpers> {
        let fps = self.job.fps as f64;
        let stretches = if careful { vec![self.window.frames.clone()] } else { self.window.stretches(fps) };
        let decoder = self.start_decoder(encoder, careful, &stretches)?;
        let (encoding, encode, sound) = self.start_encoder(encoder)?;
        // It may take a moment to look through the webcam, beside everything
        // else.
        let webcam = self.job.webcam.clone().map(|clip| {
            let (moments, size, card) = (self.camera_moments(&clip), self.size, encoder.clone());
            std::thread::spawn(move || WebcamFeed::open(&clip, &moments, size, &card))
        });
        Ok(Helpers { decoder, stretches, encoder: encoding, encode, sound, webcam })
    }

    /// Decodes the capture to one NV12 frame for every frame in `stretches`.
    fn start_decoder(&self, encoder: &VideoEncoder, careful: bool, stretches: &[Range<u64>]) -> Result<Relay> {
        let bytes = (self.info.width * self.info.height * 3 / 2) as u64;
        let command = |(i, stretch): (usize, &Range<u64>)| {
            let frames = stretch.end - stretch.start;
            let mut cmd = ffmpeg::command();
            cmd.args(["-loglevel", "error", "-threads", "0"]);
            if !self.info.joined {
                cmd.args(encoder.decode_args());
            }
            let (input, filter) = frames_from(stretch.start, self.job.fps, self.info, careful);
            cmd.args(input).arg("-i").arg(&self.job.capture).args(["-map", "0:v:0", "-vf", &filter]);
            if self.window.bounded || i + 1 < stretches.len() {
                cmd.args(["-frames:v", &frames.to_string()]);
            }
            cmd.args(ffmpeg::capabilities().passthrough_timing()).args(["-f", "rawvideo", "-pix_fmt", "nv12", "pipe:1"]);
            (cmd, frames * bytes)
        };
        Relay::start("decoder", stretches.iter().enumerate().map(command))
    }

    fn start_encoder(&self, encoder: &VideoEncoder) -> Result<(Helper, ChildStdin, Option<std::io::PipeWriter>)> {
        let (w, h) = self.size;
        let mut cmd = ffmpeg::command();
        cmd.args(["-loglevel", "error", "-y"]);
        if matches!(encoder, VideoEncoder::Nvenc) {
            // The card gets ready while the first pictures are on their way.
            cmd.args(["-init_hw_device", "cuda=gpu"]);
        }
        if matches!(self.audio, Audio::Copied) {
            // The first frame goes back to where it sits in the sound.
            cmd.args(["-itsoffset", &format!("{:.6}", self.info.video_start_sec)]);
        }
        cmd.args(["-f", "rawvideo", "-pix_fmt", "nv12", "-video_size", &format!("{w}x{h}")])
            .args(["-framerate", &self.job.fps.to_string(), "-i", "pipe:0"]);
        let sound = match self.audio {
            Audio::None => None,
            Audio::Copied => {
                cmd.arg("-i").arg(&self.job.capture);
                None
            }
            Audio::Made(_) => Some(sound_input(&mut cmd)?),
        };
        let index_size = (self.window.bounded && !matches!(self.audio, Audio::Copied))
            .then(|| index_size(self.length(), self.job.fps));
        cmd.args(export_args(self.job.format, encoder, self.job.quality, index_size, self.audio))
            .arg(self.tmp)
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        let mut encoder = Helper::start("encoder", &mut cmd)?;
        let encode = encoder.child.stdin.take().context("the encoder has no input")?;
        Ok((encoder, encode, sound))
    }

    /// Frames from the first to the last one that is kept.
    fn length(&self) -> u64 {
        self.window.frames.end - self.window.frames.start
    }

    /// The moments of the camera that the video shows, in order.
    fn camera_moments(&self, clip: &WebcamClip) -> Vec<f64> {
        let (window, stage) = (self.window, clip.stage(self.size.0, self.size.1));
        // The capture may turn out longer than its header says.
        let spare = if window.bounded { 0 } else { self.length() / 4 + 1800 };
        (window.frames.start..window.frames.end + spare)
            .map(|frame| frame as f64 / self.job.fps as f64)
            .filter(|&t| window.keeps(t))
            .filter_map(|t| camera_moment(clip, &stage, t).map(|m| m.0))
            .collect()
    }

    /// Renders with the programs in `helpers` into the temporary file, and
    /// says what is missing in it.
    fn run(&self, helpers: Helpers, look: (&Motion, &Painter), progress: &AtomicU32) -> Result<Vec<Lack>> {
        let Helpers { mut decoder, stretches, encoder, encode, sound, webcam } = helpers;
        let mut lacks = Vec::new();
        let mut webcam = match webcam.map(|opening| opening.join()) {
            Some(Ok(Ok(feed))) => Some(feed),
            Some(failed) => {
                if let Ok(Err(err)) = failed {
                    eprintln!("[HyperGSR] {err:#}");
                }
                lacks.push(Lack { says: "The camera is missing, because its file cannot be read".into(), again: false });
                None
            }
            None => None,
        };
        let (measured, may_run) = bounded::<()>(1);
        let (painted, mut heard) = std::thread::scope(|s| {
            let sounding = match (self.audio, sound) {
                (Audio::Made(made), Some(mut pipe)) => {
                    Some(s.spawn(move || made.write(&mut pipe, || drop(measured), || is_wanted(progress))))
                }
                _ => {
                    drop(measured);
                    None
                }
            };
            let painted = self.paint_all(look, (&mut decoder, &stretches), encode, &mut webcam, may_run, progress);
            (painted, sounding.map_or(Ok(()), |s| s.join().unwrap_or_else(|_| bail!("the sound crashed"))))
        });
        let painted = match painted {
            Ok(painted) => painted,
            // An encoder that gave up knows better why.
            Err(err) => return Err(encoder.finish().err().unwrap_or(err)),
        };
        go_on(progress, 990)?;
        match encoder.finish() {
            // It reads the sound itself if that is only copied.
            Err(err) if err.is::<Unreadable>() => heard = Err(err),
            ended => ended?,
        }
        // The pipe to the encoder pointed into these until now.
        drop(painted.unread);
        // Nobody sees a few frames.
        if painted.stood * 10 > self.job.fps as u64 {
            let sec = painted.stood as f64 / self.job.fps as f64;
            lacks.push(Lack { says: format!("The picture stands still for {sec:.1} s, because it could not be drawn"), again: false });
        }
        // A decoder that read to the end vouches for the frame count (a
        // crashed capture's header overstates its length by up to a keyframe
        // interval). Otherwise anything short means it stopped early.
        let (n, wanted) = (painted.frames, stretches.iter().map(|s| s.end - s.start).sum::<u64>());
        // Behind a stretch that ended early, others are missing.
        let last = wanted - stretches.last().map_or(0, |s| s.end - s.start);
        let decoded = if painted.whole || n < last { decoder.finish() } else { Err(anyhow!("the ffmpeg decoder stopped inside a frame")) };
        match decoded {
            // The sound is in the same file, and stops there as well.
            Err(err) if err.is::<Unreadable>() && n > 0 && (n < wanted || !self.window.bounded) => {
                lacks.push(Lack::new("A part of the video", &err));
                heard = Ok(());
            }
            Err(err) if n + self.slack < wanted || n < last => {
                return Err(err.context(format!("only {n} of {wanted} frames were rendered")));
            }
            _ if n == 0 => bail!("the capture has no pictures"),
            _ => {}
        }
        if let Err(err) = heard {
            lacks.push(Lack::new("A part of the sound", &err));
        }
        if let Some(Err(err)) = webcam.map(WebcamFeed::finish) {
            lacks.push(Lack::new("A part of the camera's picture", &err));
        }
        Ok(lacks)
    }

    /// Takes every frame from the decoder to the encoder. Several are painted
    /// at the same time, each by one thread, and put back in order.
    fn paint_all(
        &self,
        (motion, painter): (&Motion, &Painter),
        (decoder, stretches): (&mut Relay, &[Range<u64>]),
        encode: ChildStdin,
        webcam: &mut Option<WebcamFeed>,
        may_run: Receiver<()>,
        progress: &AtomicU32,
    ) -> Result<Painted> {
        // NV12 frames held as u16 so the interleaved chroma plane is aligned.
        let (src, out) = (painter.compositor.src, self.size);
        let (in_words, out_words) = (src.0 * src.1 * 3 / 4, out.0 * out.1 * 3 / 4);
        let depth = self.painters + 3;
        let (free_in_tx, free_in_rx) = bounded::<Vec<u16>>(depth);
        let (full_in_tx, full_in_rx) = bounded::<Vec<u16>>(depth);
        let (free_out_tx, free_out_rx) = bounded::<Vec<u16>>(depth);
        let (work_tx, work_rx) = bounded::<Frame>(depth);
        let (done_tx, done_rx) = bounded::<(u64, Vec<u16>, bool)>(depth);
        for _ in 0..depth {
            free_in_tx.send(vec![0; in_words]).ok();
            free_out_tx.send(vec![0; out_words]).ok();
        }
        let whole = AtomicBool::new(false);
        let (frames, unread) = std::thread::scope(|s| {
            let whole = &whole;
            s.spawn(move || read_frames(decoder, free_in_rx, full_in_tx, whole));
            let writer = s.spawn(move || write_frames(encode, done_rx, free_out_tx, may_run));
            for _ in 0..self.painters {
                let (work, done, free_in) = (work_rx.clone(), done_tx.clone(), free_in_tx.clone());
                s.spawn(move || {
                    let mut scratch = Vec::new();
                    for Frame { place, number, input, mut output, picture } in work {
                        let painted =
                            painter.paint(self.job, motion, (&input, number), picture.as_deref(), &mut output, &mut scratch);
                        let _ = free_in.send(input);
                        if done.send((place, output, painted)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop((work_rx, done_tx));

            let stage = self.job.webcam.as_ref().map(|clip| (clip, clip.stage(out.0, out.1)));
            let (mut frames, mut place) = (0, 0);
            let wanted: u64 = stretches.iter().map(|s| s.end - s.start).sum();
            // More may come than the capture's header promises.
            let numbers = stretches.iter().cloned().flatten().chain(self.window.frames.end..);
            for (input, number) in full_in_rx.into_iter().zip(numbers) {
                let t = number as f64 / self.job.fps as f64;
                frames += 1;
                if !self.window.keeps(t) {
                    let _ = free_in_tx.send(input);
                    continue;
                }
                // Taken in order, so the frame everyone waits for has one.
                let Ok(output) = free_out_rx.recv() else { break };
                let picture = webcam.as_mut().zip(stage.as_ref()).and_then(|(feed, (clip, stage))| {
                    let (at, hold) = camera_moment(clip, stage, t)?;
                    feed.picture_at(at, hold)
                });
                if work_tx.send(Frame { place, number, input, output, picture }).is_err() {
                    break;
                }
                place += 1;
                if go_on(progress, (frames * 990 / wanted).min(990) as u32).is_err() {
                    break;
                }
            }
            // Everyone else stops when nothing more comes from here.
            drop((work_tx, free_in_tx, free_out_rx));
            (frames, writer.join().unwrap_or_else(|_| bail!("the frame writer crashed")))
        });
        let (unread, stood) = unread?;
        Ok(Painted { frames, whole: whole.into_inner(), stood, unread })
    }
}

/// What came of [`Plan::paint_all`].
struct Painted {
    /// Frames the decoder delivered.
    frames: u64,
    /// The decoder's output ended after a whole frame.
    whole: bool,
    /// Frames that could not be painted and show the one before them.
    stood: u64,
    /// Frames the encoder may not have read yet, see [`write_frames`].
    unread: VecDeque<Vec<u16>>,
}

/// A frame on its way through the painters.
struct Frame {
    /// Its place among the finished frames.
    place: u64,
    /// Its number in the capture.
    number: u64,
    input: Vec<u16>,
    output: Vec<u16>,
    /// What the camera saw at that moment.
    picture: Option<Arc<Picture>>,
}

/// Sets `whole` when the decoder's output ended cleanly on a frame boundary,
/// as opposed to the pipeline shutting the reader down.
fn read_frames(src: &mut impl Read, free: Receiver<Vec<u16>>, full: Sender<Vec<u16>>, whole: &AtomicBool) {
    for mut buf in free.iter() {
        let bytes = bytes_mut(&mut buf);
        // A zero-byte read before any of the frame is a clean end of stream.
        match src.read(&mut bytes[..1]) {
            Ok(0) => {
                whole.store(true, Ordering::Release);
                return;
            }
            Ok(_) => {}
            Err(_) => return,
        }
        if src.read_exact(&mut bytes[1..]).is_err() || full.send(buf).is_err() {
            return;
        }
    }
}

/// Writes the finished frames in order. Only the first second of them goes
/// out before `may_run` is dropped: that is when the sound follows, and
/// FFmpeg would keep the encoded pictures in memory until then.
///
/// The kernel does not copy the frames: the pipe refers to our memory, and
/// the encoder reads from there. That doubles the speed of the pipe, which
/// limits a 4K render. A frame can be used again once a pipe's worth of later
/// ones was taken, because by then it has been read. The last ones, which
/// may still be unread, are returned.
///
/// For a frame that could not be painted, the one before it stays up. How
/// many those are is returned as well; too many are an error.
fn write_frames(
    mut pipe: ChildStdin,
    done: Receiver<(u64, Vec<u16>, bool)>,
    free: Sender<Vec<u16>>,
    may_run: Receiver<()>,
) -> Result<(VecDeque<Vec<u16>>, u64)> {
    let holds = ffmpeg::widen_pipe(&pipe);
    let mut early = BTreeMap::new();
    let (mut next, mut stood) = (0, 0);
    let mut unread: VecDeque<Vec<u16>> = VecDeque::new();
    for (place, frame, painted) in done {
        early.insert(place, (frame, painted));
        while let Some((mut frame, painted)) = early.remove(&next) {
            if next == 60 {
                let _ = may_run.recv();
            }
            next += 1;
            if !painted {
                stood += 1;
                if stood > 30.max(next / 10) {
                    bail!("{stood} of {next} frames could not be painted");
                }
                if let Some(before) = unread.back() {
                    frame.copy_from_slice(before);
                }
            }
            let px = bytes(&frame);
            let taken = if px.len() < holds { pipe.write_all(px) } else { lend(&mut pipe, px) };
            taken.context("the encoder stopped accepting frames")?;
            unread.push_back(frame);
            if unread.len() > 1 {
                let _ = free.send(unread.pop_front().unwrap_or_default());
            }
        }
    }
    Ok((unread, stood))
}

/// Writes `px` to the pipe without copying it, where the system allows that.
fn lend(pipe: &mut ChildStdin, mut px: &[u8]) -> std::io::Result<()> {
    while !px.is_empty() {
        let part = libc::iovec { iov_base: px.as_ptr().cast_mut().cast(), iov_len: px.len() };
        // SAFETY: `part` is readable memory; the caller leaves it alone until
        // the other end has read it.
        let taken = unsafe { libc::vmsplice(pipe.as_raw_fd(), &part, 1, 0) };
        if taken > 0 {
            px = &px[taken as usize..];
            continue;
        }
        let err = std::io::Error::last_os_error();
        match err.kind() {
            std::io::ErrorKind::Interrupted => {}
            std::io::ErrorKind::BrokenPipe => return Err(err),
            _ => return pipe.write_all(px),
        }
    }
    Ok(())
}

/// Places the screen in the split view.
struct SplitView {
    settled: Compositor,
    /// Draws the screen alone at its own size, to be moved as one picture.
    flat: Compositor,
}

/// What a job's telemetry comes to.
pub(crate) struct Motion {
    camera: Option<Vec<Camera>>,
    cursor: Option<CursorFrames>,
    /// From [`click_points`], in time order.
    clicks: Vec<(f64, f32, f32)>,
    /// Where the speaker's face is, once that is known.
    faces: OnceLock<Arc<framing::Path>>,
}

impl Motion {
    /// For the capture that `info` describes and its [`camera_track`].
    pub(crate) fn new(job: &RenderJob, info: &ffmpeg::VideoInfo, camera: Option<Vec<Camera>>) -> Self {
        // A capture can turn out a little longer than its header says.
        let frames = (info.duration_sec * job.fps as f64) as usize + 2 * job.fps as usize;
        let cursor = CursorFrames::new(job, info.width, info.height, frames);
        let clicks = click_points(job, (info.width, info.height), cursor.as_ref());
        Self { camera, cursor, clicks, faces: OnceLock::new() }
    }

    /// Whether the zoom ever closes in.
    pub(crate) fn zooms(&self) -> bool {
        self.camera.is_some()
    }

    /// Follows `telemetry` anew, for other `cuts`, with what is known of what
    /// goes on in the picture.
    pub(crate) fn follow(&mut self, telemetry: &Telemetry, cuts: &[(f64, f64)], changes: Option<&Changes>) {
        self.camera = telemetry.camera_path(cuts, &|t, view| changes.is_some_and(|c| c.go_on_in(t, view)));
    }

    /// Takes where the speaker's face is, which is needed to stay on it.
    pub(crate) fn know_faces(&self, path: Arc<framing::Path>) {
        let _ = self.faces.set(path);
    }

    /// Where the camera's picture has the speaker's face at `t`, if it is to
    /// stay on it.
    fn face(&self, clip: &WebcamClip, t: f64) -> Option<framing::Face> {
        self.faces.get().filter(|_| clip.follow)?.at(clip.camera_sec(t))
    }
}

/// The moment of the camera to show at `t`, if any, and whether the last
/// picture stays up when the camera is late or lost: a scene built around the
/// camera would show the desktop behind it otherwise.
pub(crate) fn camera_moment(clip: &WebcamClip, stage: &Stage, t: f64) -> Option<(f64, bool)> {
    let hold = matches!(scene::layout_at(&clip.scenes, t), CameraLayout::Full | CameraLayout::Split);
    let at = clip.moment(t).or_else(|| hold.then(|| clip.camera_sec(t)))?;
    (stage.pose_at(&clip.scenes, t).alpha > 0.0).then_some((at, hold))
}

/// Paints single frames of a job at any size: the screen with its zoom,
/// clicks, and cursor on the background, and the webcam where the scenes put
/// it. Frames can be painted by several threads at the same time.
pub(crate) struct Painter {
    compositor: Compositor,
    /// Present when a scene uses the split view.
    split: Option<SplitView>,
}

impl Painter {
    /// For decoded pictures of `src` pixels, whatever the size of the
    /// `capture`, painted `out` pixels large. All must be even.
    pub(crate) fn new(job: &RenderJob, capture: (usize, usize), src: (usize, usize), out: (usize, usize)) -> Result<Self> {
        let (w, h) = out;
        // A new shape without a background still needs something around the
        // recording: a quiet dark canvas, edge to edge.
        let quiet = || BackgroundSettings { kind: BackgroundKind::Preset(3), padding: 0.0, radius: 0.0, shadow: false };
        let background = match &job.background.kind {
            BackgroundKind::None if job.aspect.output_size(capture) != capture => quiet(),
            _ => job.background.clone(),
        };
        let rect = if background.is_enabled() {
            ContentRect::fit(w, h, capture.0, capture.1, background.padding, background.radius)
        } else {
            ContentRect::full(w, h)
        };
        let unit = capture.0 as f32 / src.0 as f32;
        let place = |background: &BackgroundSettings, rect: ContentRect| -> Result<Compositor> {
            let canvas = if rect == ContentRect::full(w, h) { Vec::new() } else { render_canvas(background, w, h, &rect)? };
            Ok(Compositor { unit, ..Compositor::new(w, h, src, rect, canvas) })
        };
        let compositor = place(&background, rect)?;
        // The split view has room around both pictures, so it always needs a
        // background.
        let split = match &job.webcam {
            Some(clip) if clip.uses(CameraLayout::Split) => {
                let background = if job.background.is_enabled() { job.background.clone() } else { quiet() };
                let settled = place(&background, clip.stage(w, h).split_screen(capture))?;
                let flat = Compositor::new(src.0, src.1, src, ContentRect::full(src.0, src.1), Vec::new());
                Some(SplitView { settled, flat: Compositor { unit, ..flat } })
            }
            _ => None,
        };
        Ok(Self { compositor, split })
    }

    /// Paints frame `frame` of the capture, `input`, with the camera's
    /// `picture` of that moment. `scratch` holds the screen while it moves.
    /// Returns whether that worked: one frame that nobody thought of must not
    /// cost a whole video its camera and zoom.
    pub(crate) fn paint(
        &self,
        job: &RenderJob,
        motion: &Motion,
        input: (&[u16], u64),
        picture: Option<&Picture>,
        output: &mut [u16],
        scratch: &mut Vec<u16>,
    ) -> bool {
        let paint = AssertUnwindSafe(|| self.paint_or_crash(job, motion, input, picture, output, scratch));
        std::panic::catch_unwind(paint).is_ok()
    }

    fn paint_or_crash(
        &self,
        job: &RenderJob,
        motion: &Motion,
        (input, frame): (&[u16], u64),
        picture: Option<&Picture>,
        output: &mut [u16],
        scratch: &mut Vec<u16>,
    ) {
        let t = frame as f64 / job.fps as f64;
        let screen = |compositor: &Compositor, output: &mut [u16]| {
            self.draw_screen(job, motion, compositor, input, output, (frame, t));
        };
        let Some(clip) = &job.webcam else {
            screen(&self.compositor, output);
            return;
        };
        let (w, h) = (self.compositor.w, self.compositor.h);
        let pose = clip.stage(w, h).pose_at(&clip.scenes, t);
        if picture.is_none() || !pose.covers(w, h) {
            match &self.split {
                Some(split) if pose.split >= 1.0 => screen(&split.settled, output),
                Some(split) if pose.split > 0.0 => {
                    let (sw, sh) = split.flat.src;
                    let mut flat = Picture { w: sw, h: sh, px: std::mem::take(scratch) };
                    flat.px.resize(input.len(), 0);
                    screen(&split.flat, &mut flat.px);
                    self.draw_moving_screen(split, &flat, output, pose.split);
                    *scratch = flat.px;
                }
                _ => screen(&self.compositor, output),
            }
        }
        if let Some(picture) = picture {
            let (luma, chroma) = output.split_at_mut(w * h / 2);
            webcam::draw_camera(bytes_mut(luma), chroma, (w, h), (picture, motion.face(clip, t)), &pose);
        }
    }

    /// Draws the screen as `compositor` places it, with clicks and cursor.
    fn draw_screen(&self, job: &RenderJob, motion: &Motion, compositor: &Compositor, input: &[u16], output: &mut [u16], (frame, t): (u64, f64)) {
        let cam = motion
            .camera
            .as_deref()
            .filter(|_| job.auto_zoom)
            .map(|tr| tr[((t * 60.0).round() as usize).min(tr.len() - 1)])
            .unwrap_or((0.5, 0.5, 1.0));
        compositor.compose(input, output, cam);
        let clicks = if job.click_ripples { &motion.clicks[..] } else { &[] };
        let started = clicks.partition_point(|c| c.0 <= t);
        for &(tc, x, y) in clicks[..started].iter().rev() {
            if t - tc >= cursor_track::RIPPLE_SEC {
                break;
            }
            let place = compositor.placement(cam);
            let progress = ((t - tc) / cursor_track::RIPPLE_SEC) as f32;
            cursor_track::draw_ripple_nv12(bytes_mut(output), compositor.w, compositor.h, place, (x, y), progress);
        }
        if let Some(cursor) = &motion.cursor {
            cursor.draw(frame, output, compositor, cam);
        }
    }

    /// Draws the `screen` on its way between its normal place and the split
    /// view (`k` from 0 to 1).
    fn draw_moving_screen(&self, split: &SplitView, screen: &Picture, output: &mut [u16], k: f32) {
        let (w, h) = (self.compositor.w, self.compositor.h);
        let (from, to) = (self.compositor.luma.rect, split.settled.luma.rect);
        // Edge to edge, the normal place has no background to come from.
        let normal = (from != ContentRect::full(w, h)).then_some((&self.compositor, 1.0 - k));
        split.settled.paint_canvas(output, normal);
        let m = |a: usize, b: usize| a as f32 + (b as f32 - a as f32) * k;
        let pose = Pose {
            x: m(from.x, to.x),
            y: m(from.y, to.y),
            w: m(from.w, to.w),
            h: m(from.h, to.h),
            radius: m(from.radius, to.radius),
            ring: 0.0,
            // Shadows are part of the canvases.
            shadow: 0.0,
            alpha: 1.0,
            split: k,
        };
        let (luma, chroma) = output.split_at_mut(w * h / 2);
        webcam::draw_camera(bytes_mut(luma), chroma, (w, h), (screen, None), &pose);
    }
}

/// One image plane plus the geometry the compositor needs for it.
struct Plane<T> {
    w: usize,
    /// Samples in a row of the recording's plane.
    src_w: usize,
    rect: ContentRect,
    /// What surrounds the recording; empty when nothing does.
    canvas: Vec<T>,
    /// Coverage of the rounded corner, `mask_size` x `mask_size`.
    mask: Vec<u8>,
    mask_size: usize,
}

impl<T: Sample> Plane<T> {
    /// Resizes `src` into the content rectangle, over the canvas. `xs` and
    /// `ys` say which part of it is shown.
    fn compose(&self, src: &[T], dst: &mut [T], xs: &Axis, ys: &Axis) {
        let (w, rect, r) = (self.w, self.rect, self.mask_size);
        let mut screen = Resized::new(src, self.src_w, xs, ys);
        for (y, row) in dst.chunks_exact_mut(w).enumerate() {
            let canvas_row = self.canvas.get(y * w..(y + 1) * w).unwrap_or(&[]);
            if y < rect.y || y >= rect.y + rect.h {
                row.copy_from_slice(canvas_row);
                continue;
            }
            let j = y - rect.y;
            screen.row(j, &mut row[rect.x..rect.x + rect.w]);
            if canvas_row.is_empty() {
                continue;
            }
            row[..rect.x].copy_from_slice(&canvas_row[..rect.x]);
            row[rect.x + rect.w..].copy_from_slice(&canvas_row[rect.x + rect.w..]);

            // Rounded corners: blend the recording into the canvas by coverage.
            let corner_row = if j < r {
                j
            } else if j >= rect.h - r {
                rect.h - 1 - j
            } else {
                continue;
            };
            let out = &mut row[rect.x..rect.x + rect.w];
            for (dx, &cov) in self.mask[corner_row * r..(corner_row + 1) * r].iter().enumerate() {
                if cov == 255 {
                    continue;
                }
                let a = cov as u32 + (cov as u32 >> 7); // 0..=256
                let right = rect.w - 1 - dx;
                out[dx] = T::lerp(canvas_row[rect.x + dx], out[dx], a);
                out[right] = T::lerp(canvas_row[rect.x + right], out[right], a);
            }
        }
    }
}

/// RGB to limited-range BT.601 YCbCr, the matrix the capture encoders use.
pub(crate) fn rgb_to_ycbcr(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    (
        16.0 + 0.256_788 * r + 0.504_129 * g + 0.097_906 * b,
        128.0 - 0.148_223 * r - 0.290_993 * g + 0.439_216 * b,
        128.0 + 0.439_216 * r - 0.367_788 * g - 0.071_427 * b,
    )
}

/// Converts an RGB0 canvas to NV12 planes.
pub(crate) fn canvas_to_nv12(rgb0: &[u8], w: usize, h: usize) -> (Vec<u8>, Vec<u16>) {
    use rayon::prelude::*;
    let px = |x: usize, y: usize| -> [f32; 3] {
        let o = (y * w + x) * 4;
        [rgb0[o] as f32, rgb0[o + 1] as f32, rgb0[o + 2] as f32]
    };
    let byte = |v: f32| v.round().clamp(0.0, 255.0) as u8;
    let mut luma = vec![0u8; w * h];
    luma.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            let [r, g, b] = px(x, y);
            *o = byte(rgb_to_ycbcr(r, g, b).0);
        }
    });
    let mut chroma = vec![0u16; w * h / 4];
    chroma.par_chunks_mut(w / 2).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            // A sample sits on the left one of its two columns, between its
            // two rows.
            let mut mean = [0.0; 3];
            for (x, weight) in [((2 * x).saturating_sub(1), 0.125), (2 * x, 0.25), (2 * x + 1, 0.125)] {
                for y in [2 * y, 2 * y + 1] {
                    for (m, v) in mean.iter_mut().zip(px(x, y)) {
                        *m += v * weight;
                    }
                }
            }
            let (_, u, v) = rgb_to_ycbcr(mean[0], mean[1], mean[2]);
            *o = u16::from_le_bytes([byte(u), byte(v)]);
        }
    });
    (luma, chroma)
}

/// Composites NV12 frames: the camera's view of the recording, placed in the
/// content rectangle over the background canvas.
pub struct Compositor {
    w: usize,
    h: usize,
    /// Size of the recording, which may differ from the output's.
    src: (usize, usize),
    /// Capture pixels per pixel of `src`: more than 1 for a preview.
    unit: f32,
    luma: Plane<u8>,
    chroma: Plane<u16>,
}

impl Compositor {
    /// Places a `src`-sized recording in `rect` of a `w` x `h` output;
    /// `canvas_rgb0` is the background from `render_canvas`, which may be
    /// empty when `rect` leaves nothing of it to see. Sizes and the content
    /// rectangle must be even, as NV12 requires.
    pub fn new(w: usize, h: usize, src: (usize, usize), rect: ContentRect, canvas_rgb0: Vec<u8>) -> Self {
        assert!(w.is_multiple_of(2) && h.is_multiple_of(2) && rect.x.is_multiple_of(2) && rect.y.is_multiple_of(2));
        assert!(src.0.is_multiple_of(2) && src.1.is_multiple_of(2));
        assert!(rect.w.is_multiple_of(2) && rect.h.is_multiple_of(2));
        let hidden = rect == ContentRect::full(w, h);
        let (canvas_y, canvas_uv) = if hidden { (Vec::new(), Vec::new()) } else { canvas_to_nv12(&canvas_rgb0, w, h) };
        let half = ContentRect {
            x: rect.x / 2,
            y: rect.y / 2,
            w: rect.w / 2,
            h: rect.h / 2,
            radius: rect.radius.div_ceil(2),
        };
        Self {
            w,
            h,
            src,
            unit: 1.0,
            luma: Plane {
                w,
                src_w: src.0,
                rect,
                canvas: canvas_y,
                mask: corner_mask(rect.radius, rect.radius as f32),
                mask_size: rect.radius,
            },
            chroma: Plane {
                w: w / 2,
                src_w: src.0 / 2,
                rect: half,
                canvas: canvas_uv,
                mask: corner_mask(half.radius, rect.radius as f32 / 2.0),
                mask_size: half.radius,
            },
        }
    }

    /// Writes the background alone, or on its way to `other`'s by a factor
    /// of 0 to 1.
    fn paint_canvas(&self, dst: &mut [u16], other: Option<(&Compositor, f32)>) {
        fn fill<T: Sample>(dst: &mut [T], from: &[T], to: Option<(&[T], u32)>) {
            match to {
                None => dst.copy_from_slice(from),
                Some((to, k)) => {
                    for ((o, &a), &b) in dst.iter_mut().zip(from).zip(to) {
                        *o = T::lerp(a, b, k);
                    }
                }
            }
        }
        let k = |k: f32| (k.clamp(0.0, 1.0) * 256.0).round() as u32;
        let (luma, chroma) = dst.split_at_mut(self.w * self.h / 2);
        fill(bytes_mut(luma), &self.luma.canvas, other.map(|(o, f)| (&o.luma.canvas[..], k(f))));
        fill(chroma, &self.chroma.canvas, other.map(|(o, f)| (&o.chroma.canvas[..], k(f))));
    }

    /// Part of the capture `(x0, y0, w, h)` the camera shows.
    fn view(&self, (cx, cy, zoom): Camera) -> (f32, f32, f32, f32) {
        let (w, h) = (self.src.0 as f32, self.src.1 as f32);
        let zoom = zoom.clamp(1.0, 4.0);
        let (view_w, view_h) = (w / zoom, h / zoom);
        let x0 = (cx * w - view_w * 0.5).clamp(0.0, w - view_w);
        let y0 = (cy * h - view_h * 0.5).clamp(0.0, h - view_h);
        (x0, y0, view_w, view_h)
    }

    /// Where capture pixels land in the output for the camera.
    fn placement(&self, cam: Camera) -> Placement {
        let (r, k, (x, y, w, h)) = (self.luma.rect, self.unit, self.view(cam));
        Placement { rect: (r.x, r.y, r.w, r.h), view: (x * k, y * k, w * k, h * k) }
    }

    /// Writes one NV12 output frame for the camera `(center_x, center_y, zoom)`.
    pub fn compose(&self, src: &[u16], dst: &mut [u16], cam: Camera) {
        let (w, h) = (self.w, self.h);
        let rect = self.luma.rect;
        if cam.2 <= 1.001 && self.src == (w, h) && rect == ContentRect::full(w, h) {
            dst.copy_from_slice(src);
            return;
        }
        let (x0, y0, view_w, view_h) = self.view(cam);
        let [luma_xs, chroma_xs] = Axis::columns(x0, view_w, rect.w, self.src.0);
        let [luma_ys, chroma_ys] = Axis::rows(y0, view_h, rect.h, self.src.1);
        let (src_y, src_uv) = src.split_at(self.src.0 * self.src.1 / 2);
        let (dst_y, dst_uv) = dst.split_at_mut(w * h / 2);
        self.luma.compose(bytes(src_y), bytes_mut(dst_y), &luma_xs, &luma_ys);
        self.chroma.compose(src_uv, dst_uv, &chroma_xs, &chroma_ys);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{RoomBlur, Webcam};
    use rayon::prelude::*;

    /// A solid NV12 frame.
    fn frame(w: usize, h: usize, y: u8, u: u8, v: u8) -> Vec<u16> {
        let mut f = vec![0u16; w * h * 3 / 4];
        let split = w * h / 2;
        bytes_mut(&mut f[..split]).fill(y);
        f[split..].fill(u as u16 | ((v as u16) << 8));
        f
    }

    fn luma(f: &[u16], w: usize, x: usize, y: usize) -> u8 {
        bytes(f)[y * w + x]
    }

    #[test]
    fn lerp_blends_with_rounding() {
        assert_eq!(<u8 as Sample>::lerp(0, 255, 0), 0);
        assert_eq!(<u8 as Sample>::lerp(0, 255, 256), 255);
        assert_eq!(<u8 as Sample>::lerp(100, 200, 128), 150);
        let a = 10u16 | (200 << 8);
        let b = 250u16 | (100 << 8);
        assert_eq!(<u16 as Sample>::lerp(a, b, 0), a);
        assert_eq!(<u16 as Sample>::lerp(a, b, 256), b);
        assert_eq!(<u16 as Sample>::lerp(a, b, 128), 130 | (150 << 8));
    }

    #[test]
    fn identity_frame_is_copied_bit_exact() {
        let (w, h) = (8, 4);
        let mut src = frame(w, h, 0, 0, 0);
        for (i, b) in bytes_mut(&mut src).iter_mut().enumerate() {
            *b = i as u8;
        }
        let comp = Compositor::new(w, h, (w, h), ContentRect::full(w, h), vec![0; w * h * 4]);
        let mut dst = frame(w, h, 0, 0, 0);
        comp.compose(&src, &mut dst, (0.5, 0.5, 1.0));
        assert_eq!(dst, src);
    }

    #[test]
    fn framed_frame_keeps_canvas_outside_and_content_inside() {
        let (w, h) = (40, 20);
        let src = frame(w, h, 200, 90, 160);
        let rect = ContentRect { x: 4, y: 2, w: 32, h: 16, radius: 4 };
        // Mid-grey canvas: Y = 126 for RGB 128.
        let canvas: Vec<u8> = std::iter::repeat_n([128u8, 128, 128, 255], w * h).flatten().collect();
        let comp = Compositor::new(w, h, (w, h), rect, canvas);
        let mut dst = frame(w, h, 0, 0, 0);
        comp.compose(&src, &mut dst, (0.5, 0.5, 1.0));
        assert_eq!(luma(&dst, w, 0, 0), 126);
        assert_eq!(luma(&dst, w, 20, 10), 200);
        // The outermost corner pixel of the content is mostly canvas.
        assert!(luma(&dst, w, 4, 2) < 160, "corner {}", luma(&dst, w, 4, 2));
        let uv = dst[w * h / 2 + 5 * (w / 2) + 10];
        assert_eq!(uv, 90 | (160 << 8));
    }

    #[test]
    fn zoom_samples_the_region_around_the_camera_center() {
        let (w, h) = (64, 32);
        let mut src = frame(w, h, 0, 128, 128);
        // Left half dark, right half bright.
        for (i, b) in bytes_mut(&mut src[..w * h / 2]).iter_mut().enumerate() {
            *b = if i % w < w / 2 { 16 } else { 235 };
        }
        let comp = Compositor::new(w, h, (w, h), ContentRect::full(w, h), vec![0; w * h * 4]);
        let mut dst = frame(w, h, 0, 0, 0);
        comp.compose(&src, &mut dst, (0.9, 0.5, 2.0));
        // The view is the bright right half; only the first column may blend
        // with the dark sample just left of it.
        for y in 0..h {
            for x in 0..w {
                let min = if x == 0 { 150 } else { 230 };
                assert!(luma(&dst, w, x, y) >= min, "({x}, {y}) = {}", luma(&dst, w, x, y));
            }
        }
    }

    fn job_with(events: Vec<RecordedZoomEvent>) -> RenderJob {
        RenderJob {
            capture: PathBuf::new(),
            output: PathBuf::new(),
            events,
            auto_zoom: true,
            zoom: Default::default(),
            region: None,
            background: BackgroundSettings::default(),
            quality: Quality::High,
            fps: 60,
            cursor: None,
            cursor_scale: 1.0,
            click_ripples: true,
            cuts: Vec::new(),
            aspect: Aspect::Original,
            format: ExportFormat::Mp4,
            webcam: None,
            level_voice: false,
            held: None,
        }
    }

    fn clicking(off_capture: bool) -> Vec<RecordedZoomEvent> {
        (0..400)
            .map(|i| RecordedZoomEvent {
                timestamp_sec: i as f32 * 0.02,
                center_x: 0.3,
                center_y: 0.3,
                zoom: 2.0,
                cursor_x: 0.3,
                cursor_y: 0.3,
                clicked: i % 100 == 10,
                manual_lock: false,
                off_capture,
                on_recorder: false,
            })
            .collect()
    }

    #[test]
    fn clicks_on_the_recorded_display_zoom_but_other_displays_do_not() {
        assert!(camera_track(&job_with(clicking(false)), 8.0, (1920, 1080)).is_some());
        assert!(camera_track(&job_with(clicking(true)), 8.0, (1920, 1080)).is_none());
    }

    fn track_at(x: f32, y: f32, visible: bool) -> CursorTrack {
        let shape = crate::cursor_track::Shape { w: 1, h: 1, hot_x: 0.0, hot_y: 0.0, rgba: vec![0, 0, 0, 255] };
        CursorTrack {
            stream_size: Some((1920, 1080)),
            shapes: vec![shape],
            samples: vec![crate::cursor_track::Sample { t: 0.0, x, y, shape: usize::from(visible) }],
        }
    }

    #[test]
    fn a_cursor_track_steers_the_zoom_instead_of_screen_telemetry() {
        // Screen telemetry says (0.3, 0.3); the recorded stream's own cursor
        // is at (0.75, 0.75).
        let mut job = job_with(clicking(false));
        job.cursor = Some(track_at(1440.0, 810.0, true));
        let track = camera_track(&job, 8.0, (1920, 1080)).expect("zooms");
        let (cx, cy, z) = track[3 * 60];
        assert!(z > 1.3 && cx > 0.6 && cy > 0.6, "camera {cx} {cy} {z}");

        // A cursor that is never over the recording leaves it wide.
        job.cursor = Some(track_at(1440.0, 810.0, false));
        assert!(camera_track(&job, 8.0, (1920, 1080)).is_none());
    }

    #[test]
    fn clicks_outside_the_area_or_on_the_recorder_do_not_count() {
        let counts = |job: &RenderJob| {
            (camera_track(job, 8.0, (960, 540)).is_some(), click_points(job, (960, 540), None).len())
        };
        let mut job = job_with(clicking(false));
        job.click_ripples = true;
        job.region = Some(Region { x: 0.2, y: 0.2, w: 0.5, h: 0.5 });
        assert_eq!(counts(&job), (true, 4));
        job.region = Some(Region { x: 0.4, y: 0.4, w: 0.5, h: 0.5 });
        assert_eq!(counts(&job), (false, 0));
        job.region = None;
        job.events.iter_mut().for_each(|e| e.on_recorder = true);
        assert_eq!(counts(&job), (false, 0));
    }

    #[test]
    fn typing_that_hides_the_cursor_keeps_the_zoom() {
        let event = |t: f32| RecordedZoomEvent { timestamp_sec: t, clicked: t == 2.0, ..Default::default() };
        let mut job = job_with([0.0, 2.0, 2.1, 9.9].map(event).to_vec());
        let mut zoom_at_8 = |track: CursorTrack| {
            job.cursor = Some(track);
            camera_track(&job, 12.0, (1920, 1080)).expect("zooms")[8 * 60].2
        };
        let mut track = track_at(960.0, 540.0, true);
        assert!(zoom_at_8(track.clone()) < 1.1);
        for (t, shape) in [(2.5, 0), (9.0, 1)] {
            track.samples.push(crate::cursor_track::Sample { t, x: 960.0, y: 540.0, shape });
        }
        assert!(zoom_at_8(track) > 1.9);
    }

    #[test]
    fn a_zoom_by_hand_counts_from_its_first_moment() {
        let live = |i: usize| RecordedZoomEvent {
            timestamp_sec: i as f32 * 0.016,
            manual_lock: (20..80).contains(&i),
            // The live camera needs half a second.
            zoom: 1.0 + 1.5 * ((i as f32 - 20.0) / 30.0).clamp(0.0, 1.0),
            ..Default::default()
        };
        let zoom = zooms_by_hand(&(0..100).map(live).collect::<Vec<_>>());
        assert_eq!((zoom[19], zoom[20], zoom[79], zoom[80]), (0.0, 2.5, 2.5, 0.0));
    }

    #[test]
    fn a_frame_that_cannot_be_painted_shows_the_one_before_it() {
        // Small frames go through the pipe, large ones are lent to it.
        for words in [8, 1 << 20] {
            let written = |frames: &[(u16, bool)]| {
                let mut cat = Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
                let (pipe, mut out) = (cat.stdin.take().unwrap(), cat.stdout.take().unwrap());
                let ((done_tx, done), (free, _again), (_, may_run)) = (bounded(200), bounded(200), bounded(1));
                // They come from several painters, so not quite in order.
                for (i, &(value, painted)) in frames.iter().enumerate().rev() {
                    done_tx.send((i as u64, vec![value; words], painted)).unwrap();
                }
                drop(done_tx);
                std::thread::scope(|s| {
                    let seen = s.spawn(move || {
                        let mut all = Vec::new();
                        out.read_to_end(&mut all).unwrap();
                        all.chunks(words * 2).map(|f| u16::from_ne_bytes([f[0], f[1]])).collect::<Vec<_>>()
                    });
                    let stood = write_frames(pipe, done, free, may_run).map(|(_unread, stood)| stood);
                    cat.wait().unwrap();
                    (stood, seen.join().unwrap())
                })
            };
            let (stood, seen) = written(&[(1, true), (2, true), (7, false), (7, false), (3, true), (7, false)]);
            assert_eq!((stood.unwrap(), seen), (3, vec![1, 2, 2, 2, 3, 3]));
            assert!(written(&[(7, false); 40]).0.is_err(), "nothing of it can be painted");
        }
    }

    #[test]
    fn every_frame_can_be_painted_whatever_the_job() {
        let seconds = 4.0;
        (0..if cfg!(debug_assertions) { 60 } else { 600u64 }).into_par_iter().for_each(|seed| {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut any = |most: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 20) as usize % most
            };
            let sizes = [(320, 180), (256, 160), (182, 324), (238, 238), (342, 192), (66, 50)];
            let (capture, camera) = (sizes[any(6)], [(160, 90), (128, 96), (90, 160), (178, 100), (32, 18)][any(5)]);
            let click = |t: f32, x: usize, y: usize| RecordedZoomEvent {
                timestamp_sec: t,
                cursor_x: x as f32 / 10.0,
                cursor_y: y as f32 / 10.0,
                clicked: true,
                ..Default::default()
            };
            let mut job = job_with((0..6).map(|i| click(0.3 + i as f32 * 0.6, any(11), any(11))).collect());
            job.fps = [30, 60][any(2)];
            job.click_ripples = true;
            job.aspect = [Aspect::Original, Aspect::Wide, Aspect::Vertical, Aspect::Square][any(4)];
            job.background.kind = if any(2) == 0 { BackgroundKind::None } else { BackgroundKind::Preset(any(4)) };
            job.background.padding = any(20) as f32 / 100.0;
            let layouts = [CameraLayout::Bubble, CameraLayout::Card, CameraLayout::Split, CameraLayout::Full, CameraLayout::Hidden];
            // Some begin while the one before is still under way.
            let scenes = (0..7).map(|i| (i as f64 * 0.55 + any(50) as f64 / 100.0, layouts[any(5)])).collect();
            job.webcam = Some(WebcamClip {
                path: PathBuf::new(),
                start: 0.0,
                clock: vec![webcam::ClockSpan { shift: 0.0, zero: 0.0, last: f64::INFINITY }],
                corner: [Webcam::Left, Webcam::Right][any(2)],
                size: 0.1 + any(31) as f32 / 100.0,
                scenes: scene::normalized(scenes),
                mirror: any(2) == 0,
                blur: RoomBlur::Off,
                follow: true,
            });
            let info = ffmpeg::VideoInfo {
                width: capture.0,
                height: capture.1,
                decoded: capture,
                duration_sec: seconds,
                has_audio: false,
                video_start_sec: 0.0,
                fps: None,
                mp4_audio: false,
                joined: false,
                colors: Colors::Ours,
            };
            let zooms: Vec<Camera> = (0..500).map(|i| ((i % 11) as f32 / 10.0, (i % 7) as f32 / 6.0, 1.0 + (i % 31) as f32 / 10.0)).collect();
            job.auto_zoom = any(3) > 0;
            let motion = Motion::new(&job, &info, job.auto_zoom.then_some(zooms));
            let height = 0.05 + any(90) as f32 / 100.0;
            let mut seen = |t| (t, vec![(framing::Face { x: any(11) as f32 / 10.0, y: any(11) as f32 / 10.0, h: height }, 0.9)]);
            motion.know_faces(Arc::new(framing::Path::new(&(0..8).map(|i| seen(f64::from(i) * 0.5)).collect::<Vec<_>>())));
            let out = job.aspect.output_size(capture);
            let painter = Painter::new(&job, capture, capture, out).unwrap();
            let input = vec![0x5050u16; capture.0 * capture.1 * 3 / 4];
            let picture = Picture { w: camera.0, h: camera.1, px: vec![0x9090; camera.0 * camera.1 * 3 / 4] };
            let (mut output, mut scratch) = (vec![0; out.0 * out.1 * 3 / 4], Vec::new());
            for frame in 0..(seconds * f64::from(job.fps)) as u64 {
                let painted = painter.paint(&job, &motion, (&input, frame), Some(&picture), &mut output, &mut scratch);
                assert!(painted, "job {seed}, frame {frame}");
            }
        });
    }

    #[test]
    fn projects_from_before_the_zoom_was_kept_still_open() {
        let mut json = serde_json::to_value(job_with(clicking(false))).unwrap();
        json.as_object_mut().unwrap().remove("zoom").expect("saved");
        assert_eq!(serde_json::from_value::<RenderJob>(json).unwrap().zoom, zoom_plan::Style::default());
    }

    #[test]
    fn cuts_leave_the_ranges_between_them() {
        assert_eq!(kept_ranges(&[], 10.0), vec![(0.0, 10.0)]);
        // Countdown, a pause, and a trim after 8 s; overlaps merge.
        let kept = kept_ranges(&[(0.0, 3.0), (5.0, 6.0), (5.5, 6.5), (8.0, f64::INFINITY)], 10.0);
        assert_eq!(kept, vec![(3.0, 5.0), (6.5, 8.0)]);
        assert!(kept_ranges(&[(0.0, f64::INFINITY)], 10.0).is_empty());
    }

    #[test]
    fn sound_stays_as_long_as_the_picture_over_many_cuts() {
        let dir = std::env::temp_dir().join(format!("hypergsr-cuts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("tone.m4a");
        // A tone that rises by 10 Hz a second tells where a piece is from.
        let made = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .arg("aevalsrc=0.5*sin(2*PI*(400*t+5*t*t)):s=48000:d=60")
            .args(["-c:a", "aac"])
            .arg(&file)
            .status()
            .unwrap();
        assert!(made.success());
        // Eighty cuts of odd lengths at odd places.
        let cuts: Vec<(f64, f64)> = (0..80).map(|i| (i as f64 * 0.7137 + 0.311, i as f64 * 0.7137 + 0.4437)).collect();
        let kept = on_frames(kept_ranges(&cuts, 60.0), 60.0);
        let out = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&file)
            .args(["-af", &audio_select(&kept, 0.0), "-ac", "1", "-ar", "48000", "-f", "s16le", "pipe:1"])
            .output()
            .unwrap();
        let samples: Vec<f32> =
            out.stdout.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b) as f32 / 32768.0).collect();
        // The picture: whole frames, exactly.
        let frames: f64 = kept.iter().map(|(a, b)| ((b - a) * 60.0).round()).sum();
        let (picture, sound) = (frames / 60.0, samples.len() as f64 / 48000.0);
        assert!((picture - sound).abs() < 0.012, "picture {picture:.4} s, sound {sound:.4} s");
        // No clicks: a cut never jumps more than the tone itself does.
        let jump = samples.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
        assert!(jump < 0.13, "a jump of {jump}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_wide_recording_is_letterboxed_into_a_vertical_frame() {
        let (sw, sh) = (32, 16);
        let src = frame(sw, sh, 200, 90, 160);
        let (w, h) = (16, 32);
        let rect = ContentRect::fit(w, h, sw, sh, 0.0, 0.0);
        assert_eq!((rect.x, rect.y, rect.w, rect.h), (0, 12, 16, 8));
        let canvas: Vec<u8> = std::iter::repeat_n([0u8, 0, 0, 255], w * h).flatten().collect();
        let comp = Compositor::new(w, h, (sw, sh), rect, canvas);
        let mut dst = frame(w, h, 0, 0, 0);
        comp.compose(&src, &mut dst, (0.5, 0.5, 1.0));
        assert_eq!(luma(&dst, w, 8, 2), 16, "canvas above");
        assert_eq!(luma(&dst, w, 8, 16), 200, "recording in the middle");
        assert_eq!(luma(&dst, w, 8, 30), 16, "canvas below");
    }

    /// A folder with a capture of `sec` seconds, as the recorder writes it.
    fn recorded(name: &str, sec: &str, sound: bool) -> (PathBuf, RenderJob) {
        let dir = std::env::temp_dir().join(format!("hypergsr-render-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let capture = dir.join("capture.mp4");
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x180:r=60"]);
        if sound {
            cmd.args(["-f", "lavfi", "-i", "sine=f=440:r=48000", "-c:a", "aac"]);
        }
        cmd.args(["-t", sec, "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-g", "120", "-f", "mp4"])
            .args(["-movflags", "+frag_keyframe+empty_moov+default_base_moof+delay_moov"])
            .arg(&capture);
        assert!(cmd.status().unwrap().success());
        let output = dir.join("video.mp4");
        (dir, RenderJob { capture, output, ..job_with(Vec::new()) })
    }

    #[test]
    fn the_index_is_at_the_front_and_has_room_to_spare() {
        let (dir, job) = recorded("index", "9", true);
        let job = RenderJob { cuts: vec![(0.0, 1.0), (4.0, 5.5)], ..job };
        let file = std::fs::read(render(&job, &AtomicU32::new(0)).unwrap().video).unwrap();
        let (mut boxes, mut at) = (Vec::new(), 0);
        while at + 8 <= file.len() {
            let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
            boxes.push((String::from_utf8_lossy(&file[at + 4..at + 8]).into_owned(), u64::from(size)));
            at += (size as usize).max(8);
        }
        let place = |name: &str| boxes.iter().position(|b| b.0 == name).unwrap_or_else(|| panic!("no {name} in {boxes:?}"));
        assert!(place("moov") < place("mdat"), "{boxes:?}");
        // FFmpeg gives up at the very end when the index does not fit.
        let index = boxes[place("moov")].1;
        assert!(index * 3 < index_size(480, 60), "an index of {index} bytes, room for {}", index_size(480, 60));
        assert!(index_size(480, 60) < 200_000);
        let info = ffmpeg::probe_video(&job.output).unwrap();
        assert!((info.duration_sec - 6.5).abs() < 0.03 && info.has_audio, "{:.3} s", info.duration_sec);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A video in which each picture carries its number: ten bars, bright for
    /// every bit that is set.
    fn numbered(file: &Path, rate: u32, sec: u32) {
        let mut made = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "gray", "-video_size", "320x180"])
            .args(["-framerate", &rate.to_string(), "-i", "pipe:0", "-c:v", "libx264", "-preset", "ultrafast"])
            .args(["-pix_fmt", "yuv420p", "-g", "120"])
            .args(ffmpeg::COLOR_TAGS)
            .arg(file)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = made.stdin.take().unwrap();
        for n in 0..rate * sec {
            let row: Vec<u8> = (0..320).map(|x| if n >> (x / 32) & 1 == 1 { 220 } else { 30 }).collect();
            pipe.write_all(&row.repeat(180)).unwrap();
        }
        drop(pipe);
        assert!(made.wait().unwrap().success());
    }

    /// The numbers that a video of [`numbered`] pictures shows.
    fn numbers(file: &Path) -> Vec<u64> {
        let out = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(file)
            .args(["-vf", "scale=320:180,format=gray", "-f", "rawvideo", "pipe:1"])
            .output()
            .unwrap();
        let number = |p: &[u8; 320 * 180]| (0..10).map(|bit| u64::from(p[90 * 320 + bit * 32 + 16] > 125) << bit).sum();
        out.stdout.as_chunks().0.iter().map(number).collect()
    }

    #[test]
    fn long_cuts_are_skipped_to_the_frame() {
        let dir = std::env::temp_dir().join(format!("hypergsr-render-skip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (capture, camera) = (dir.join("capture.mp4"), dir.join("webcam.mkv"));
        numbered(&capture, 60, 16);
        numbered(&camera, 30, 16);
        let cuts = vec![(0.0, 1.0), (3.0, 7.5), (8.0, 8.5), (9.5, 14.0)];
        let kept: Vec<u64> = [60..180, 450..480, 510..570, 840..960].into_iter().flatten().collect();
        let window = DecodeWindow { frames: 60..960, bounded: false, kept: Some(on_frames(kept_ranges(&cuts, 17.0), 60.0)) };
        assert_eq!(window.stretches(60.0), [60..180, 450..570, 840..960]);

        let screen = RenderJob { capture, output: dir.join("video.mp4"), cuts, ..job_with(Vec::new()) };
        let clip = WebcamClip {
            path: camera,
            start: 0.0,
            clock: vec![webcam::ClockSpan { shift: 0.0, zero: 0.0, last: f64::INFINITY }],
            corner: Default::default(),
            size: 0.2,
            scenes: vec![(0.0, CameraLayout::Full)],
            mirror: false,
            blur: Default::default(),
            follow: false,
        };
        let filmed = RenderJob { webcam: Some(clip), ..screen.clone() };
        for encoder in [&VideoEncoder::X264, &ffmpeg::capabilities().encoder] {
            render_quietly(&screen, encoder, &AtomicU32::new(0)).unwrap();
            assert_eq!(numbers(&screen.output), kept, "{encoder:?}");
            render_quietly(&filmed, encoder, &AtomicU32::new(0)).unwrap();
            let seen = numbers(&filmed.output);
            // Every other frame lies in the middle between two pictures.
            let right = |(seen, frame): (&u64, &u64)| (frame / 2..=frame.div_ceil(2)).contains(seen);
            assert!(seen.len() == kept.len() && seen.iter().zip(&kept).all(right), "{encoder:?}: {seen:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_picture_that_stands_still_is_there_after_a_cut() {
        let dir = std::env::temp_dir().join(format!("hypergsr-render-still-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (all, capture) = (dir.join("all.mp4"), dir.join("capture.mkv"));
        numbered(&all, 60, 12);
        // A new one only every 1.5 seconds, as browsers and others record.
        let made = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&all)
            .args(["-vf", "select='not(mod(n,90))'", "-c:v", "libx264", "-preset", "ultrafast", "-g", "3"])
            .args(ffmpeg::capabilities().passthrough_timing())
            .arg(&capture)
            .status();
        assert!(made.unwrap().success());
        let cuts = vec![(0.0, 2.0), (2.5, 6.8), (9.8, f64::INFINITY)];
        let job = RenderJob { capture, output: dir.join("video.mp4"), cuts, ..job_with(Vec::new()) };
        let wanted: Vec<u64> = (120..150).chain(408..588).map(|frame| frame / 90 * 90).collect();
        for encoder in [&VideoEncoder::X264, &ffmpeg::capabilities().encoder] {
            render_quietly(&job, encoder, &AtomicU32::new(0)).unwrap();
            assert_eq!(numbers(&job.output), wanted, "{encoder:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_video_can_change_its_size_on_the_way() {
        let dir = std::env::temp_dir().join(format!("hypergsr-render-resized-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (all, capture) = (dir.join("all.mp4"), dir.join("capture.mkv"));
        numbered(&all, 60, 6);
        let parts = [("0", "320:180", dir.join("a.ts")), ("2", "480:270", dir.join("b.ts")), ("4", "180:320", dir.join("c.ts"))];
        for (from, size, part) in &parts {
            let mut make = Command::new("ffmpeg");
            make.args(["-hide_banner", "-loglevel", "error", "-y", "-ss", from, "-t", "2", "-i"]).arg(&all);
            make.args(["-vf", &format!("scale={size}:flags=neighbor"), "-c:v", "libx264", "-preset", "ultrafast"]);
            make.args(["-output_ts_offset", from, "-muxdelay", "0", "-muxpreload", "0"]).arg(part);
            assert!(make.status().unwrap().success());
        }
        let mut join = Command::new("ffmpeg");
        join.args(["-hide_banner", "-loglevel", "error", "-y", "-i"]);
        join.arg(format!("concat:{}", parts.map(|(_, _, part)| part.display().to_string()).join("|")));
        assert!(join.args(["-c", "copy"]).arg(&capture).status().unwrap().success());

        let whole = RenderJob { capture, output: dir.join("video.mp4"), ..job_with(Vec::new()) };
        let cut = RenderJob { cuts: vec![(0.0, 1.0), (4.5, 5.0)], ..whole.clone() };
        for (job, wanted) in [(whole, (0..360).collect::<Vec<u64>>()), (cut, (60..270).chain(300..360).collect())] {
            for encoder in [&VideoEncoder::X264, &ffmpeg::capabilities().encoder] {
                render_quietly(&job, encoder, &AtomicU32::new(0)).unwrap();
                assert_eq!(numbers(&job.output), wanted, "{encoder:?}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn opened_videos_are_saved_the_way_they_are_shown() {
        let dir = std::env::temp_dir().join(format!("hypergsr-render-shown-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // How bright the four quarters are, as players show them.
        let quarters = |file: &Path| {
            let mut look = Command::new("ffmpeg");
            look.args(["-hide_banner", "-loglevel", "error", "-i"]).arg(file);
            look.args(["-frames:v", "1", "-vf", "scale=2:2:flags=area,format=gray", "-f", "rawvideo", "pipe:1"]);
            look.output().unwrap().stdout.iter().map(|&v| f32::from(v)).collect::<Vec<_>>()
        };
        let files = [
            ("320x180", "1", "0", (320, 180)),
            ("320x180", "1", "90", (180, 320)),
            ("320x180", "1", "180", (320, 180)),
            ("320x180", "1", "270", (180, 320)),
            ("180x144", "16/11", "0", (262, 144)),
            ("180x144", "16/11", "90", (144, 262)),
            ("321x181", "1", "0", (320, 180)),
        ];
        for (size, pixels, turned, shown) in files {
            let (flat, capture) = (dir.join("flat.mp4"), dir.join("opened.mp4"));
            let picture = format!("color=black:s={size}:r=30:d=1,drawbox=w=iw/2:h=ih/2:color=white:t=fill,setsar={pixels}");
            let mut make = Command::new("ffmpeg");
            make.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", &picture]);
            assert!(make.args(["-c:v", "mpeg4", "-q:v", "2"]).arg(&flat).status().unwrap().success());
            let mut turn = Command::new("ffmpeg");
            turn.args(["-hide_banner", "-loglevel", "error", "-y", "-display_rotation", turned, "-i"]).arg(&flat);
            assert!(turn.args(["-c", "copy"]).arg(&capture).status().unwrap().success());

            let whole = RenderJob { capture, output: dir.join("video.mp4"), fps: 30, ..job_with(Vec::new()) };
            let cut = RenderJob { cuts: vec![(0.0, 0.5)], ..whole.clone() };
            for job in [whole, cut] {
                let about = format!("{size} with {pixels} pixels, turned by {turned}, cut: {:?}", job.cuts);
                render(&job, &AtomicU32::new(0)).unwrap();
                let saved = ffmpeg::probe_video(&job.output).unwrap();
                assert_eq!((saved.width, saved.height), shown, "{about}");
                let (was, is) = (quarters(&job.capture), quarters(&job.output));
                assert!(is.len() == 4 && was.iter().zip(&is).all(|(a, b)| (a - b).abs() < 6.0), "{about}: {was:?} {is:?}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_broken_graphics_card_costs_time_but_no_effects() {
        let (dir, job) = recorded("card", "2", true);
        let background = BackgroundSettings { kind: BackgroundKind::Preset(0), ..Default::default() };
        let job = RenderJob { background, cuts: vec![(0.0, 0.5)], ..job };
        let broken = VideoEncoder::Vaapi { device: "/dev/dri/hypergsr-no-such-card".into() };
        render_quietly(&job, &broken, &AtomicU32::new(0)).unwrap();
        // Not the capture's blue corner, but the background.
        let canvas = render_canvas(&job.background, 320, 180, &ContentRect::framed(320, 180, 0.06, 0.018)).unwrap();
        let wanted = rgb_to_ycbcr(canvas[0].into(), canvas[1].into(), canvas[2].into()).into();
        let corner = sample(&job.output, (320, 180), (0, 0));
        assert!(far(corner, wanted) < 6.0, "{corner:?}, not {wanted:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Luma and chroma at `(x, y)` of the finished video's first picture.
    fn sample(file: &Path, (w, h): (usize, usize), (x, y): (usize, usize)) -> [f32; 3] {
        let out = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(file)
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "yuv420p", "pipe:1"])
            .output();
        let px = out.unwrap().stdout;
        let chroma = w * h + y / 2 * (w / 2) + x / 2;
        [px[y * w + x], px[chroma], px[chroma + w * h / 4]].map(f32::from)
    }

    fn far(a: [f32; 3], b: [f32; 3]) -> f32 {
        a.iter().zip(b).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max)
    }

    #[test]
    fn opened_videos_keep_their_colors() {
        let dir = std::env::temp_dir().join(format!("hypergsr-render-colors-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The luma of this green is 18 levels apart between BT.601 and BT.709.
        let (r, g, b) = (30.0, 200.0, 60.0);
        let wanted = <[f32; 3]>::from(rgb_to_ycbcr(r, g, b));
        // What red and blue count for in the luma.
        let (hd, uhd, sd) = ((0.2126, 0.0722), (0.2627, 0.0593), (0.299, 0.114));
        // How a file stores its colours, what it says about that, and what
        // that is taken for.
        let files = [
            ("yuv420p", hd, false, ("unknown", "unknown"), Colors::Hd),
            ("yuv420p", hd, false, ("bt709", "tv"), Colors::Hd),
            ("yuv420p", hd, true, ("bt709", "pc"), Colors::Stated),
            ("yuv444p", hd, false, ("bt709", "tv"), Colors::Stated),
            ("yuv420p10le", hd, false, ("unknown", "unknown"), Colors::Unstated),
            ("yuv420p10le", uhd, false, ("bt2020nc", "tv"), Colors::Stated),
            ("yuv420p", sd, false, ("smpte170m", "tv"), Colors::Ours),
        ];
        for (format, (kr, kb), full, (matrix, range), colors) in files {
            let y = kr * r + (1.0 - kr - kb) * g + kb * b;
            let (u, v) = ((b - y) / (2.0 - 2.0 * kb), (r - y) / (2.0 - 2.0 * kr));
            let (floor, luma, chroma) = if full { (0.0, 1.0, 1.0) } else { (16.0, 219.0 / 255.0, 224.0 / 255.0) };
            let wide = if format == "yuv444p" { 1280 * 720 } else { 640 * 360 };
            let mut raw = Vec::new();
            for (value, count) in [(floor + y * luma, 1280 * 720), (128.0 + u * chroma, wide), (128.0 + v * chroma, wide)] {
                if format.ends_with("10le") {
                    raw.extend(((value * 4.0).round() as u16).to_le_bytes().repeat(count));
                } else {
                    raw.extend(std::iter::repeat_n(value.round() as u8, count));
                }
            }
            let (frame, capture) = (dir.join("frame.yuv"), dir.join("opened.mkv"));
            std::fs::write(&frame, raw).unwrap();
            let made = Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", format])
                .args(["-video_size", "1280x720", "-framerate", "60", "-stream_loop", "17", "-i"])
                .arg(&frame)
                .args(["-vf", &format!("setparams=colorspace={matrix}:range={range}")])
                .args(["-c:v", "ffv1", "-colorspace", matrix, "-color_range", range])
                .arg(&capture)
                .status();
            assert!(made.unwrap().success());
            let about = format!("{format}, said to be {matrix} {range}");
            assert_eq!(ffmpeg::probe_video(&capture).unwrap().colors, colors, "{about}");

            let job = RenderJob { capture, output: dir.join("video.mp4"), cuts: vec![(0.0, 0.1)], ..job_with(Vec::new()) };
            let off = |encoder: &VideoEncoder| {
                render_quietly(&job, encoder, &AtomicU32::new(0)).unwrap();
                far(sample(&job.output, (1280, 720), (640, 360)), wanted)
            };
            // FFmpeg's `scale` is a few levels off by itself.
            let scaled = !matches!(colors, Colors::Hd | Colors::Ours);
            let by = off(&VideoEncoder::X264);
            assert!(by <= if scaled { 5.0 } else { 2.0 }, "{about}: {by} levels off");
            if colors == Colors::Hd {
                // This fails at first and goes on with what every FFmpeg has.
                let by = off(&VideoEncoder::Vaapi { device: "/dev/dri/hypergsr-no-such-card".into() });
                assert!(by <= 5.0, "{about}: {by} levels off at the second try");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_shortest_takes_are_saved_too() {
        for (sec, sound, cuts) in [("0.05", true, vec![]), ("0.05", false, vec![]), ("0.5", true, vec![(0.0, 0.48)]), ("1", true, vec![(0.02, 9.0)])] {
            let (dir, job) = recorded(&format!("short-{sec}-{sound}"), sec, sound);
            let job = RenderJob { cuts, level_voice: true, ..job };
            let progress = AtomicU32::new(0);
            let saved = render(&job, &progress).unwrap_or_else(|err| panic!("{sec} s, cut {:?}: {err:#}", job.cuts));
            assert!(saved.lacks.is_none() && ffmpeg::probe_video(&saved.video).unwrap().duration_sec > 0.01);
            assert_eq!(progress.into_inner(), 1000);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn a_video_says_what_it_lacks() {
        let (dir, job) = recorded("lacks", "4", false);
        let camera = dir.join("webcam.mkv");
        let clip = WebcamClip {
            path: camera.clone(),
            start: 0.0,
            clock: vec![webcam::ClockSpan { shift: 0.0, zero: 0.0, last: f64::INFINITY }],
            corner: Default::default(),
            size: 0.2,
            scenes: vec![(0.0, CameraLayout::Bubble)],
            mirror: false,
            blur: Default::default(),
            follow: false,
        };
        let job = RenderJob { webcam: Some(clip), ..job };
        let lacks = || {
            let rendered = render(&job, &AtomicU32::new(0)).unwrap();
            assert!(ffmpeg::probe_video(&rendered.video).unwrap().duration_sec > 3.9);
            rendered.lacks.unwrap_or_default()
        };
        assert_eq!(lacks(), "The camera is missing, because its file cannot be read");
        numbered(&camera, 30, 4);
        assert_eq!(lacks(), "");
        // Half of it is gone.
        let whole = std::fs::read(&camera).unwrap();
        std::fs::write(&camera, &whole[..whole.len() / 2]).unwrap();
        assert_eq!(lacks(), "A part of the camera's picture is missing, because the recording cannot be read to its end");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_exports_at_once_do_not_meet() {
        let (dir, job) = recorded("two", "2", false);
        // Both begin at the same time, and would like the same name.
        let export = |cut: f64| RenderJob {
            output: crate::edit::export_path(&dir.join("take.mp4"), Aspect::Original, ExportFormat::Mp4),
            cuts: vec![(0.0, cut)],
            ..job.clone()
        };
        let jobs = [export(0.5), export(1.0)];
        std::thread::scope(|s| {
            for job in &jobs {
                s.spawn(|| render(job, &AtomicU32::new(0)).unwrap());
            }
        });
        let length = |job: &RenderJob| (ffmpeg::probe_video(&job.output).unwrap().duration_sec * 10.0).round();
        assert_eq!((length(&jobs[0]), length(&jobs[1])), (15.0, 10.0));
        // A name is free again when nothing came of it.
        let failed = RenderJob { capture: dir.join("gone.mp4"), ..export(0.0) };
        render(&failed, &AtomicU32::new(0)).unwrap_err();
        assert_eq!(export(0.0).output, failed.output);
        // Also not where they grow, not even for the same place.
        let [one, two] = [(); 2].map(|()| Growing::beside(&job.output, ExportFormat::Mp4).unwrap());
        assert_ne!(one.path, two.path);
        drop(one);
        assert!(two.path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_render_says_why_and_leaves_nothing_behind() {
        let (dir, job) = recorded("fail", "1", true);
        let missing = RenderJob { output: dir.join("gone").join("video.mp4"), cuts: vec![(0.0, 0.5)], ..job.clone() };
        let err = format!("{:#}", render(&missing, &AtomicU32::new(0)).unwrap_err());
        assert!(err.contains("No such file or directory"), "{err}");

        // A render that was killed long ago, and one that is still going on.
        let (old, new) = (dir.join(".old.rendering.mp4"), dir.join(".new.rendering.mp4"));
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 24 * 3600);
        std::fs::File::create(&old).unwrap().set_modified(long_ago).unwrap();
        std::fs::write(&new, "x").unwrap();
        render(&RenderJob { cuts: vec![(0.0, 0.5)], ..job }, &AtomicU32::new(0)).unwrap();
        assert!(!old.exists() && new.exists());
        let mut left: Vec<_> = dir.read_dir().unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, [".new.rendering.mp4", "capture.mp4", "video.mp4"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn canvas_converts_to_limited_range_bt601() {
        let rgb: Vec<u8> = [[255u8, 255, 255, 255], [0, 0, 0, 255]]
            .iter()
            .cycle()
            .take(4)
            .flatten()
            .copied()
            .collect();
        let (y, uv) = canvas_to_nv12(&rgb, 2, 2);
        assert_eq!(y, vec![235, 16, 235, 16]);
        assert_eq!(uv, vec![128 | (128 << 8)]);
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    #[test]
    #[ignore = "benchmark; run with --ignored --nocapture"]
    fn compose_1080p_throughput() {
        let (w, h) = (1920, 1080);
        let src: Vec<u16> = (0..w * h * 3 / 4).map(|i| (i as u32).wrapping_mul(2654435761) as u16).collect();
        let settings = crate::settings::BackgroundSettings {
            kind: crate::settings::BackgroundKind::Preset(0),
            ..Default::default()
        };
        let rect = ContentRect::framed(w, h, 0.06, 0.018);
        let t = std::time::Instant::now();
        let canvas = render_canvas(&settings, w, h, &rect).unwrap();
        println!("canvas render: {:?}", t.elapsed());
        let comp = Compositor::new(w, h, (w, h), rect, canvas);
        let mut dst = vec![0u16; w * h * 3 / 4];
        for (label, zoom) in [("framed 1.0x", 1.0), ("framed 2.0x", 2.0)] {
            let t = std::time::Instant::now();
            for i in 0..300 {
                comp.compose(&src, &mut dst, (0.4 + i as f32 * 0.0005, 0.5, zoom));
            }
            println!("{label}: {:.0} fps", 300.0 / t.elapsed().as_secs_f64());
        }
    }

    fn ffmpeg(args: &[&str]) {
        let status = Command::new("ffmpeg").args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).status();
        assert!(status.unwrap().success(), "{args:?}");
    }

    /// A capture as the recorder writes it, of `sec` seconds: this file
    /// scrolling in two windows, fine lines, and a flash with a beep on
    /// every second. Made once.
    fn capture(dir: &Path, (w, h): (usize, usize), sec: u32) -> PathBuf {
        let file = dir.join(format!("{w}x{h}-{sec}s.capture.mp4"));
        if file.exists() {
            return file;
        }
        let text = |x: &str, color: &str, size: usize, speed: usize| {
            format!(
                "drawtext=textfile={}/src/studio_render.rs:font=monospace:expansion=none:fontsize={size}:fontcolor={color}:\
                 x={x}:y=h/20-floor(t/2)*{speed}-min(1\\,mod(t\\,2))*{speed}",
                env!("CARGO_MANIFEST_DIR")
            )
        };
        let picture = format!(
            "color=c=0x3a3a80:s={w}x{h}:r=60,drawgrid=x=0:y=0:w=2:h=ih:t=1:c=white@0.5,\
             drawbox=x=0:y=0:w=iw/2-20:h=ih*0.9:color=0x18191f:t=fill,{},\
             drawbox=x=iw/2:y=0:w=iw/2:h=ih*0.9:color=0xfafafc:t=fill,{},\
             drawbox=x=0:y=ih*0.9:w=iw*0.7:h=ih*0.1:color=0x3a3a80:t=fill,\
             drawbox=x=iw*0.4:y=ih*0.92:w=iw*0.2:h=ih*0.06:color=white:t=fill:enable='lt(mod(t,1),0.05)'",
            text("20", "0xd6d6e0", h / 72, h / 2),
            text("w/2+20", "0x1e1e24", h / 72, h / 5),
        );
        let sound = "aevalsrc='0.5*sin(2*PI*1000*t)*lt(mod(t,1),0.05)+0.05*sin(2*PI*220*t)':s=48000";
        let sec = sec.to_string();
        let mut args = vec!["-f", "lavfi", "-i", &picture, "-f", "lavfi", "-i", sound, "-t", &sec, "-pix_fmt", "yuv420p"];
        let video = ffmpeg::video_encoder_args(&ffmpeg::capabilities().encoder, Quality::High, &[]);
        args.extend(video.iter().map(String::as_str));
        args.extend(ffmpeg::COLOR_TAGS);
        args.extend(["-g", "120", "-c:a", "aac", "-b:a", "192k", "-f", "mp4"]);
        args.extend(["-movflags", "+frag_keyframe+empty_moov+default_base_moof+delay_moov"]);
        let out = file.display().to_string();
        args.push(&out);
        super::bench::ffmpeg(&args);
        file
    }

    /// Someone in front of a camera, as far as an encoder can tell.
    fn camera(dir: &Path, sec: u32) -> PathBuf {
        let file = dir.join(format!("{sec}s.webcam.mkv"));
        if !file.exists() {
            let (len, out) = (sec.to_string(), file.display().to_string());
            let picture = "testsrc2=s=1280x720:r=30,gblur=sigma=3,noise=alls=3:allf=t";
            ffmpeg(&["-f", "lavfi", "-i", picture, "-t", &len, "-c:v", "libx264", "-preset", "superfast", "-crf", "18",
                "-pix_fmt", "yuv420p", "-g", "60", &out]);
        }
        file
    }

    /// A cursor that travels and rests, clicking where it stops.
    fn pointer(sec: u32, (w, h): (usize, usize)) -> (CursorTrack, Vec<RecordedZoomEvent>) {
        let rgba = (0..24 * 24).flat_map(|i| if i % 24 <= i / 24 { [255, 255, 255, 255] } else { [0; 4] }).collect();
        let mut track = CursorTrack {
            stream_size: Some((w as u32, h as u32)),
            shapes: vec![crate::cursor_track::Shape { w: 24, h: 24, hot_x: 0.0, hot_y: 0.0, rgba }],
            samples: Vec::new(),
        };
        let stops = [(0.2f32, 0.3f32), (0.7, 0.4), (0.6, 0.8), (0.25, 0.65)];
        let mut events = Vec::new();
        for i in 0..sec * 60 {
            let t = i as f32 / 60.0;
            let (n, k) = ((t / 4.0) as usize, ((t % 4.0) / 0.8).min(1.0));
            let (a, b, k) = (stops[n % 4], stops[(n + 1) % 4], k * k * (3.0 - 2.0 * k));
            let (x, y) = (a.0 + (b.0 - a.0) * k, a.1 + (b.1 - a.1) * k);
            let clicked = i % 240 == 60;
            events.push(RecordedZoomEvent {
                timestamp_sec: t,
                center_x: x,
                center_y: y,
                zoom: if t % 4.0 > 1.0 { 2.0 } else { 1.0 },
                cursor_x: x,
                cursor_y: y,
                clicked,
                on_recorder: false,
                manual_lock: false,
                off_capture: false,
            });
            track.samples.push(crate::cursor_track::Sample { t: t.into(), x: x * w as f32, y: y * h as f32, shape: 1 });
        }
        (track, events)
    }

    /// Times whole renders of made-up recordings, from the stopped capture to
    /// the finished file. `HYPERGSR_BENCH=<dir>` keeps the material and the
    /// videos; `HYPERGSR_BENCH_SIZE=1920x1080`, `_SEC=12`, `_ONLY=<name>`,
    /// and `_CAPTURE=<file>` choose what is rendered.
    #[test]
    #[ignore = "benchmark; run with --ignored --nocapture"]
    fn render_speed() {
        use crate::settings::Webcam;
        let var = |name: &str| std::env::var(format!("HYPERGSR_BENCH{name}")).ok();
        let kept = var("").map(PathBuf::from);
        let dir = kept.clone().unwrap_or_else(|| std::env::temp_dir().join(format!("hypergsr-bench-{}", std::process::id())));
        std::fs::create_dir_all(&dir).unwrap();
        let sec: u32 = var("_SEC").and_then(|v| v.parse().ok()).unwrap_or(12);
        let sizes = var("_SIZE").unwrap_or_else(|| "1920x1080,2560x1440,3840x2160".into());
        ffmpeg::capabilities();
        for size in sizes.split(',') {
            let (w, h) = size.split_once('x').map(|(w, h)| (w.parse().unwrap(), h.parse().unwrap())).unwrap();
            let capture = var("_CAPTURE").map_or_else(|| capture(&dir, (w, h), sec), PathBuf::from);
            let (track, events) = pointer(sec, (w, h));
            let framed = BackgroundSettings { kind: BackgroundKind::Preset(0), ..Default::default() };
            let cam = |scenes: &[(f64, CameraLayout)]| {
                Some(crate::webcam::WebcamClip {
                    path: camera(&dir, sec),
                    start: 0.0,
                    clock: vec![crate::webcam::ClockSpan { shift: 0.0, zero: 0.0, last: f64::INFINITY }],
                    corner: Webcam::Right,
                    size: 0.24,
                    scenes: scenes.to_vec(),
                    mirror: true,
                    blur: Default::default(),
                    follow: false,
                })
            };
            let plain = RenderJob {
                capture: capture.clone(),
                output: PathBuf::new(),
                events: Vec::new(),
                auto_zoom: true,
                zoom: Default::default(),
                region: None,
                background: BackgroundSettings::default(),
                quality: Quality::High,
                fps: 60,
                cursor: None,
                cursor_scale: 1.0,
                click_ripples: true,
                cuts: Vec::new(),
                aspect: Aspect::Original,
                format: ExportFormat::Mp4,
                webcam: None,
                level_voice: true,
                held: None,
            };
            let cut = RenderJob { cuts: vec![(0.0, 3.0)], ..plain.clone() };
            let usual = RenderJob { cursor: Some(track), events, ..cut.clone() };
            let scenes = [(0.0, CameraLayout::Full), (4.0, CameraLayout::Split), (7.0, CameraLayout::Bubble), (10.0, CameraLayout::Card)];
            let jobs = [
                ("plain", plain),
                ("countdown", cut.clone()),
                ("usual", usual.clone()),
                ("framed", RenderJob { background: framed.clone(), ..usual.clone() }),
                ("bubble", RenderJob { webcam: cam(&[(0.0, CameraLayout::Bubble)]), ..usual.clone() }),
                ("camera", RenderJob { webcam: cam(&[(0.0, CameraLayout::Full)]), ..usual.clone() }),
                ("scenes", RenderJob { webcam: cam(&scenes), background: framed.clone(), ..usual.clone() }),
                ("vertical", RenderJob { webcam: cam(&[(0.0, CameraLayout::Split)]), aspect: Aspect::Vertical, ..usual.clone() }),
                ("webm", RenderJob { format: ExportFormat::WebM, ..usual.clone() }),
                ("gif", RenderJob { format: ExportFormat::Gif, ..usual }),
            ];
            for (name, job) in jobs {
                if var("_ONLY").is_some_and(|only| !only.split(',').any(|o| o == name)) {
                    continue;
                }
                let output = dir.join(format!("{w}x{h}-{name}.{}", job.format.extension()));
                let job = RenderJob { output: output.clone(), ..job };
                let t = std::time::Instant::now();
                render(&job, &AtomicU32::new(0)).unwrap();
                let took = t.elapsed().as_secs_f64();
                let length = ffmpeg::probe_video(&output).unwrap().duration_sec;
                let mb = std::fs::metadata(&output).unwrap().len() as f64 / 1e6;
                println!("{w}x{h} {name:<9} {took:6.2} s for {length:.2} s, {:4.0} fps, {mb:.1} MB", length * 60.0 / took);
            }
        }
        if kept.is_none() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
