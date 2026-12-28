use crate::capture::{CaptureSourceMode, FrameBuffer, ScreenCapturer};
use crate::compositor::{FrameCompositor, FrameStyleConfig};
use crate::cursor::{CursorConfig, CursorTracker};
use crate::zoom_engine::{ZoomConfig, ZoomEngine};
use crate::settings::{AudioMode, CaptureSource, Quality, Region};
use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HardwareEncoderBackend {
    /// Zero-copy PipeWire DMA-BUF + GPU VAAPI/NVENC engine (via decompiled GSR binary + host bridge fix)
    GsrZeroCopyGpu,
    NvidiaNvencH264,
    NvidiaNvencHevc,
    NvidiaNvencAv1,
    AmdVaapiH264,
    SoftwareX264Fast,
}

impl HardwareEncoderBackend {
    pub fn label(&self) -> &'static str {
        match self {
            HardwareEncoderBackend::GsrZeroCopyGpu => {
                "Zero-Copy GPU (PipeWire DMA-BUF + VAAPI/NVENC)"
            }
            HardwareEncoderBackend::NvidiaNvencH264 => "NVIDIA NVENC H.264 (Hardware)",
            HardwareEncoderBackend::NvidiaNvencHevc => "NVIDIA NVENC HEVC (Hardware)",
            HardwareEncoderBackend::NvidiaNvencAv1 => "NVIDIA NVENC AV1 (Hardware)",
            HardwareEncoderBackend::AmdVaapiH264 => "AMD Radeon VAAPI H.264 (Hardware)",
            HardwareEncoderBackend::SoftwareX264Fast => "CPU x264 Ultrafast (Fallback)",
        }
    }

    pub fn short_badge(&self) -> &'static str {
        match self {
            HardwareEncoderBackend::GsrZeroCopyGpu => "DMA-BUF GPU",
            HardwareEncoderBackend::NvidiaNvencH264 => "NVENC H.264",
            HardwareEncoderBackend::NvidiaNvencHevc => "NVENC HEVC",
            HardwareEncoderBackend::NvidiaNvencAv1 => "NVENC AV1",
            HardwareEncoderBackend::AmdVaapiH264 => "VAAPI H.264",
            HardwareEncoderBackend::SoftwareX264Fast => "x264 Fast",
        }
    }

    pub fn ffmpeg_codec_name(&self) -> &'static str {
        match self {
            HardwareEncoderBackend::GsrZeroCopyGpu => "h264_vaapi (zero-copy)",
            HardwareEncoderBackend::NvidiaNvencH264 => "h264_nvenc",
            HardwareEncoderBackend::NvidiaNvencHevc => "hevc_nvenc",
            HardwareEncoderBackend::NvidiaNvencAv1 => "av1_nvenc",
            HardwareEncoderBackend::AmdVaapiH264 => "h264_vaapi",
            HardwareEncoderBackend::SoftwareX264Fast => "libx264",
        }
    }
}

/// Recorded cursor & zoom keyframe sample during a live zero-copy GPU recording session
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordedZoomEvent {
    pub timestamp_sec: f32,
    pub center_x: f32,
    pub center_y: f32,
    pub zoom: f32,
    #[serde(default)]
    pub cursor_x: f32,
    #[serde(default)]
    pub cursor_y: f32,
    #[serde(default)]
    pub clicked: bool,
    #[serde(default)]
    pub manual_lock: bool,
    /// The cursor was on a different display than the one being recorded.
    #[serde(default)]
    pub off_capture: bool,
    /// The cursor was on the recorder's own window, to pause or stop.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on_recorder: bool,
}

impl RecordedZoomEvent {
    /// Whether nothing happened between `earlier` and this one. The live
    /// camera's own movement does not count, except where the user leads it.
    fn repeats(&self, earlier: &Self) -> bool {
        let still = |e: &Self| Self {
            timestamp_sec: 0.0,
            center_x: 0.0,
            center_y: 0.0,
            zoom: if e.manual_lock { e.zoom } else { 0.0 },
            ..*e
        };
        !self.clicked && still(self) == still(earlier)
    }
}

/// Adds `event` to `log`. A pointer rests most of the time: of each rest,
/// only the first and last moment are kept.
fn log_zoom_event(log: &mut Vec<RecordedZoomEvent>, event: RecordedZoomEvent) {
    if let [.., before, last] = log.as_mut_slice() {
        if last.repeats(before) && event.repeats(last) {
            *last = event;
            return;
        }
        // Hours of constant movement at 60 Hz are thinned out.
        if log.len() >= 600_000 && !event.clicked && event.timestamp_sec - log[log.len() - 1].timestamp_sec < 0.25 {
            return;
        }
    }
    log.push(event);
}

/// Whether a cursor on a `cursor_output`-sized display can be on the captured
/// monitor of `capture` pixels. Displays of equal size cannot be told apart
/// and count as a match; a rotated display matches either orientation.
pub fn cursor_on_capture(capture: (u32, u32), cursor_output: (f32, f32)) -> bool {
    let (w, h) = (capture.0 as f32, capture.1 as f32);
    let same = |a: f32, b: f32| (a - b).abs() <= 2.0;
    (same(w, cursor_output.0) && same(h, cursor_output.1))
        || (same(w, cursor_output.1) && same(h, cursor_output.0))
}

/// How many displays that are on can have `size`: with more than one, nobody
/// knows which of them the cursor is on.
pub fn displays_of((w, h): (u32, u32)) -> usize {
    displays_in(Path::new("/sys/class/drm"), [format!("{w}x{h}"), format!("{h}x{w}")])
}

fn displays_in(outputs: &Path, sizes: [String; 2]) -> usize {
    let read = |file: PathBuf| std::fs::read_to_string(file).unwrap_or_default();
    std::fs::read_dir(outputs)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|out| read(out.join("enabled")).trim() == "enabled")
        .filter(|out| read(out.join("modes")).lines().any(|mode| sizes.iter().any(|s| s == mode)))
        .count()
}

pub enum RecordingEngineKind {
    /// PipeWire + XDG Desktop Portal capture helper (`hypergsr-pw-capture`)
    /// feeding an FFmpeg hardware encoder.
    ZeroCopyGsr {
        child: Child,
        stdin: Option<ChildStdin>,
        status: Arc<Mutex<CaptureStatus>>,
        /// Parses the helper's stdout; joined once the helper exits so its
        /// last ERROR line is never missed.
        reader: Option<std::thread::JoinHandle<()>>,
    },
    /// Raw frame pipe to FFmpeg hardware encoder (for synthetic/studio showcase rendering)
    FfmpegPipe {
        child: Child,
        stdin: Option<ChildStdin>,
    },
}

/// What the capture helper has reported on stdout so far.
#[derive(Debug, Default)]
pub struct CaptureStatus {
    /// When the first frame reached the encoder: time zero of the video.
    pub ready_at: Option<Instant>,
    /// The same moment on CLOCK_MONOTONIC, in seconds.
    pub ready_mono: Option<f64>,
    pub size: Option<(u32, u32)>,
    pub error: Option<String>,
    /// FFmpeg's pid, which is also its process group.
    pub encoder_pid: Option<i32>,
    /// Since when the helper says that no new image arrives.
    pub stalled: Option<Instant>,
    /// The stream went away mid-recording: the video time worth keeping, and why.
    pub lost: Option<(f64, String)>,
}

/// How a capture that ended on its own ended.
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureExit {
    /// The screen share broke mid-recording; what was captured is intact and
    /// the recording can continue in a new capture.
    Interrupted(String),
    Failed(String),
}

/// How a screen recording is captured.
#[derive(Debug, Clone)]
pub struct CaptureOptions {
    pub fps: u32,
    pub quality: Quality,
    pub audio: AudioMode,
    pub source: CaptureSource,
    pub region: Option<Region>,
    pub show_cursor: bool,
    /// Record the cursor beside the video (see `cursor_track`) so the
    /// studio render can draw it smoothed; needs [`portal_cursor_metadata`].
    pub studio_cursor: bool,
    /// Ignore the remembered portal selection and show the picker again.
    pub repick: bool,
    /// Filter noise out of the microphone.
    pub clean_mic: bool,
}

/// Whether the screen-cast portal can send the cursor as metadata instead
/// of drawing it into the frames. Asked once per run.
pub fn portal_cursor_metadata() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        use gio::prelude::*;
        const METADATA: u32 = 4;
        let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
            return false;
        };
        bus.call_sync(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&("org.freedesktop.portal.ScreenCast", "AvailableCursorModes").to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            3000,
            gio::Cancellable::NONE,
        )
        .ok()
        .and_then(|reply| reply.child_value(0).as_variant())
        .and_then(|modes| modes.get::<u32>())
        .is_some_and(|modes| modes & METADATA != 0)
    })
}

/// Result of stopping a capture.
#[cfg_attr(test, derive(Default))]
pub struct FinishedCapture {
    pub path: PathBuf,
    pub zoom_events: Vec<RecordedZoomEvent>,
    /// Set when the helper reported a failure or exited abnormally.
    pub error: Option<String>,
    /// Video time at which the screen share broke off, if it did. Whatever the
    /// file has after it belongs to no recording.
    pub keep_sec: Option<f64>,
    /// How long it went on by the clock. FFmpeg takes a spot that the disk
    /// cannot read for the end of the file.
    pub recorded_sec: Option<f64>,
    /// The cursor, when it was recorded beside the video.
    pub cursor: Option<crate::cursor_track::CursorTrack>,
    /// Video-time ranges to leave out: the countdown and pauses.
    pub cuts: Vec<(f64, f64)>,
    /// When video time was captured on CLOCK_MONOTONIC, to line up the webcam.
    pub clock: Vec<crate::webcam::ClockSpan>,
}

const HELPER_PROTOCOL: &str = "6";
/// The helper's exit code after it reported LOST.
const EXIT_STREAM_LOST: i32 = 6;

pub struct ActiveEncoderSession {
    pub kind: RecordingEngineKind,
    pub output_path: PathBuf,
    pub frames_written: u64,
    pub active_backend: String,
    pub width: usize,
    pub height: usize,
    pub fps: u32,
    pub zoom_events: Vec<RecordedZoomEvent>,
    /// Set when the recorder itself ended a capture whose stream froze.
    interrupted: Option<String>,
    /// Where the helper writes the cursor, in studio-cursor mode.
    cursor_track: Option<PathBuf>,
}

/// Applies one line of the helper's stdout protocol.
fn apply_helper_line(st: &mut CaptureStatus, line: &str) {
    if let Some(rest) = line.strip_prefix("READY ") {
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let num = |i: usize| fields.get(i).and_then(|v| v.parse::<u32>().ok());
        st.size = num(0).zip(num(1));
        st.ready_mono = fields.get(2).and_then(|v| v.parse::<u64>().ok()).map(|ns| ns as f64 / 1e9);
        // The line comes after video time zero: once FFmpeg took the first frame.
        let since = st.ready_mono.map_or(0.0, |zero| crate::webcam::monotonic_now() - zero);
        let since = Duration::try_from_secs_f64(since).ok().filter(|d| d.as_secs() < 60).unwrap_or_default();
        let now = Instant::now();
        st.ready_at.get_or_insert(now.checked_sub(since).unwrap_or(now));
    } else if let Some(msg) = line.strip_prefix("ERROR ") {
        st.error.get_or_insert_with(|| msg.to_string());
    } else if let Some(pid) = line.strip_prefix("ENCODER ") {
        st.encoder_pid = pid.trim().parse().ok().filter(|&p: &i32| p > 0);
    } else if line.starts_with("STALLED ") {
        st.stalled = Some(Instant::now());
    } else if line == "FLOWING" {
        st.stalled = None;
    } else if let Some(rest) = line.strip_prefix("LOST ") {
        let (sec, reason) = rest.split_once(' ').unwrap_or((rest, ""));
        if let Ok(sec) = sec.parse::<f64>() {
            let reason = if reason.is_empty() { "the screen share stopped" } else { reason };
            st.lost = Some((sec, reason.to_string()));
        }
    }
}

impl ActiveEncoderSession {
    /// Starts a portal screen capture through `hypergsr-pw-capture`. The
    /// remembered portal selection is reused, so the picker only appears the
    /// first time (or when `options.repick` is set). Recording time zero is
    /// the first captured frame; see [`Self::ready_at`].
    pub fn start_capture(output_path: impl AsRef<Path>, options: &CaptureOptions) -> Result<Self> {
        let out_path = output_path.as_ref().to_path_buf();
        Self::start_into(&out_path, &crate::ffmpeg::CaptureTarget::File(&out_path), options)
    }

    /// Like [`Self::start_capture`], into a ring of segments in `dir` (see
    /// `replay`). The cursor is drawn into the frames.
    pub fn start_ring(dir: &Path, segment_sec: u32, count: u32, options: &CaptureOptions) -> Result<Self> {
        let options = CaptureOptions { studio_cursor: false, ..options.clone() };
        let target = crate::ffmpeg::CaptureTarget::Ring { dir, segment_sec, count };
        Self::start_into(dir, &target, &options)
    }

    fn start_into(out_path: &Path, target: &crate::ffmpeg::CaptureTarget, options: &CaptureOptions) -> Result<Self> {
        let out_path = out_path.to_path_buf();
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let caps = crate::ffmpeg::capabilities();
        if !caps.ffmpeg {
            bail!("FFmpeg is not installed; install it from your distribution to record");
        }
        let audio = if caps.pulse { options.audio } else { AudioMode::Off };
        let helper_bin = Self::find_capture_helper()?;
        let token_file = Self::portal_restore_token_file(options.source)?;

        let mut cmd = Command::new(&helper_bin);
        cmd.arg("--token")
            .arg(&token_file)
            .args(["--fps", &options.fps.to_string()])
            .args([
                "--sources",
                if options.source == CaptureSource::Window { "window" } else { "monitor" },
            ]);
        let cursor_track = (options.show_cursor && options.studio_cursor && matches!(target, crate::ffmpeg::CaptureTarget::File(_)))
            .then(|| crate::cursor_track::track_path(&out_path));
        match &cursor_track {
            Some(track) => {
                cmd.args(["--cursor", "metadata", "--cursor-track"]).arg(track);
            }
            None => {
                cmd.args(["--cursor", if options.show_cursor { "embedded" } else { "hidden" }]);
            }
        }
        if options.repick {
            cmd.arg("--reset");
        }
        cmd.arg("--").args(crate::ffmpeg::capture_output_args(
            &caps.encoder,
            options.quality,
            options.fps,
            audio,
            options.clean_mic,
            options.region,
            target,
        ));
        // It ends with its input, and not with a Ctrl+C in the terminal, which
        // would look as if it had failed.
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(capture_log())
            .process_group(0);

        let mut child = cmd
            .spawn()
            .context("Failed to spawn the hypergsr-pw-capture helper")?;
        let stdin = child.stdin.take();
        let status = Arc::new(Mutex::new(CaptureStatus::default()));
        let reader = child.stdout.take().map(|stdout| {
            let status = status.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    apply_helper_line(&mut status.lock(), &line);
                }
            })
        });

        Ok(Self {
            kind: RecordingEngineKind::ZeroCopyGsr { child, stdin, status, reader },
            output_path: out_path,
            frames_written: 0,
            active_backend: format!("PipeWire Portal + {}", caps.encoder.label()),
            width: 0,
            height: 0,
            fps: options.fps,
            zoom_events: Vec::with_capacity(4096),
            interrupted: None,
            cursor_track,
        })
    }

    /// CLOCK_MONOTONIC time of video time zero, once capture is running.
    pub fn zero(&self) -> Option<f64> {
        match &self.kind {
            RecordingEngineKind::ZeroCopyGsr { status, .. } => status.lock().ready_mono,
            RecordingEngineKind::FfmpegPipe { .. } => None,
        }
    }

    /// When the first frame reached the encoder, once capture is running.
    pub fn ready_at(&self) -> Option<Instant> {
        match &self.kind {
            RecordingEngineKind::ZeroCopyGsr { status, .. } => status.lock().ready_at,
            RecordingEngineKind::FfmpegPipe { .. } => None,
        }
    }

    /// Set once the capture process has exited on its own (or after
    /// [`Self::interrupt`]).
    pub fn poll_exit(&mut self) -> Option<CaptureExit> {
        let RecordingEngineKind::ZeroCopyGsr { child, status, reader, .. } = &mut self.kind else {
            return None;
        };
        let exit = child.try_wait().ok().flatten()?;
        if let Some(reader) = reader.take() {
            let _ = reader.join();
        }
        let st = status.lock();
        if let Some(reason) = self.interrupted.as_ref().or(st.lost.as_ref().map(|l| &l.1)) {
            if st.ready_at.is_some() && st.error.is_none() {
                return Some(CaptureExit::Interrupted(explain(reason, &self.output_path)));
            }
        }
        Some(CaptureExit::Failed(match (&st.error, st.ready_at) {
            (Some(msg), _) => explain(msg, &self.output_path),
            (None, None) if exit.success() => "screen sharing was cancelled".to_string(),
            (None, _) => format!("the capture process stopped unexpectedly ({exit})"),
        }))
    }

    /// Since when the stream has sent no new image, as the helper says after
    /// a while. A still screen stalls too.
    pub fn stalled(&self) -> Option<Instant> {
        match &self.kind {
            RecordingEngineKind::ZeroCopyGsr { status, .. } => status.lock().stalled,
            RecordingEngineKind::FfmpegPipe { .. } => None,
        }
    }

    /// Ends a capture whose stream has frozen; [`Self::poll_exit`] then
    /// reports it as interrupted. The still picture stays in the video: the
    /// voice and the camera went on.
    pub fn interrupt(&mut self, reason: &str) {
        if self.interrupted.is_some() {
            return;
        }
        self.interrupted = Some(reason.to_string());
        if let RecordingEngineKind::ZeroCopyGsr { stdin, .. } = &mut self.kind {
            drop(stdin.take());
        }
    }

    fn portal_restore_token_file(source: CaptureSource) -> Result<PathBuf> {
        let config_dir = crate::bundled::config_dir();
        std::fs::create_dir_all(&config_dir)?;
        if source == CaptureSource::Window {
            return Ok(config_dir.join("restore_token_window"));
        }
        let hypergsr_token = config_dir.join("restore_token");
        let legacy_token = crate::bundled::home_dir()
            .join(".var/app/com.dec05eba.gpu_screen_recorder/config/gpu-screen-recorder/restore_token");
        if !hypergsr_token.exists() && legacy_token.exists() {
            let _ = std::fs::copy(&legacy_token, &hypergsr_token);
        }
        Ok(hypergsr_token)
    }

    fn helper_speaks_protocol(path: &Path) -> bool {
        let Ok(mut child) = Command::new(path)
            .arg("--protocol")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = stdout.read_to_string(&mut out);
                }
                return out.trim() == HELPER_PROTOCOL;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
        false
    }

    /// Resolves the capture helper ahead of the first recording, so pressing
    /// Record does not wait for the lookup.
    pub fn warm_up() {
        let _ = Self::find_capture_helper();
    }

    fn find_capture_helper() -> Result<PathBuf> {
        // Only a hit is cached, so a slow first probe or a helper installed
        // later does not disable recording until restart.
        static HELPER: Mutex<Option<PathBuf>> = Mutex::new(None);
        if let Some(found) = HELPER.lock().clone() {
            return Ok(found);
        }
        let found = Self::search_capture_helper().ok();
        *HELPER.lock() = found.clone();
        found.context(
                "No compatible hypergsr-pw-capture helper was found; reinstall HyperGSR \
                 (building from source needs gcc, pkg-config, PipeWire, GLib and libportal)",
            )
    }

    /// Finds a capture helper that matches this build. npm installs it beside
    /// the recorder, system packages under lib/hypergsr, and every build
    /// embeds one; stale copies from older releases are skipped.
    fn search_capture_helper() -> Result<PathBuf> {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        let installed = [
            Some(exe_dir.join("hypergsr-pw-capture")),
            Some(exe_dir.join("../lib/hypergsr/hypergsr-pw-capture")),
            crate::bundled::pw_capture_helper(),
            Some(exe_dir.join("../../bin/hypergsr-pw-capture")),
        ];
        installed
            .into_iter()
            .flatten()
            .find(|cand| cand.exists() && Self::helper_speaks_protocol(cand))
            .context(
                "No compatible hypergsr-pw-capture helper was found; reinstall HyperGSR \
                 (building from source needs gcc, pkg-config, PipeWire, GLib and libportal)",
            )
    }

    pub fn start(
        output_path: impl AsRef<Path>,
        width: usize,
        height: usize,
        fps: u32,
        preferred: HardwareEncoderBackend,
    ) -> Result<Self> {
        let out_path = output_path.as_ref().to_path_buf();
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).ok();
        }

        let size_arg = format!("{width}x{height}");
        let fps_arg = fps.to_string();

        let try_spawn = |backend: HardwareEncoderBackend| -> Result<Child> {
            let mut cmd = crate::ffmpeg::command();
            cmd.args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "-s",
                &size_arg,
                "-r",
                &fps_arg,
                "-i",
                "pipe:0",
            ]);

            match backend {
                HardwareEncoderBackend::NvidiaNvencH264 | HardwareEncoderBackend::GsrZeroCopyGpu => {
                    cmd.args([
                        "-c:v",
                        "h264_nvenc",
                        "-preset",
                        "p4",
                        "-pix_fmt",
                        "yuv420p",
                        "-b:v",
                        "12M",
                    ]);
                }
                HardwareEncoderBackend::NvidiaNvencHevc => {
                    cmd.args([
                        "-c:v",
                        "hevc_nvenc",
                        "-preset",
                        "p4",
                        "-pix_fmt",
                        "yuv420p",
                        "-b:v",
                        "12M",
                    ]);
                }
                HardwareEncoderBackend::NvidiaNvencAv1 => {
                    cmd.args(["-c:v", "av1_nvenc", "-pix_fmt", "yuv420p", "-b:v", "10M"]);
                }
                HardwareEncoderBackend::AmdVaapiH264 => {
                    cmd.args([
                        "-vaapi_device",
                        "/dev/dri/renderD128",
                        "-vf",
                        "format=nv12,hwupload",
                        "-c:v",
                        "h264_vaapi",
                        "-qp",
                        "20",
                    ]);
                }
                HardwareEncoderBackend::SoftwareX264Fast => {
                    cmd.args([
                        "-c:v",
                        "libx264",
                        "-preset",
                        "ultrafast",
                        "-crf",
                        "18",
                        "-pix_fmt",
                        "yuv420p",
                    ]);
                }
            }

            cmd.arg(&out_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("Failed to spawn ffmpeg encoder process")
        };

        let mut child = try_spawn(preferred)?;
        let active_backend = preferred.ffmpeg_codec_name().to_string();
        let stdin = child.stdin.take();

        Ok(Self {
            kind: RecordingEngineKind::FfmpegPipe { child, stdin },
            output_path: out_path,
            frames_written: 0,
            active_backend,
            width,
            height,
            fps,
            zoom_events: Vec::new(),
            interrupted: None,
            cursor_track: None,
        })
    }

    pub fn record_zoom_telemetry(&mut self, event: RecordedZoomEvent) {
        self.frames_written += 1;
        log_zoom_event(&mut self.zoom_events, event);
    }

    /// Raw size of the captured stream (a whole monitor for screen and area
    /// capture), once the first frame arrived.
    pub fn capture_size(&self) -> Option<(u32, u32)> {
        match &self.kind {
            RecordingEngineKind::ZeroCopyGsr { status, .. } => status.lock().size,
            RecordingEngineKind::FfmpegPipe { .. } => None,
        }
    }

    pub fn write_frame(&mut self, frame: &FrameBuffer) -> Result<()> {
        if let RecordingEngineKind::FfmpegPipe {
            ref mut child,
            stdin: Some(ref mut pipe),
        } = self.kind
        {
            if pipe.write_all(&frame.data).is_err() {
                let _ = child.wait();
                let mut fallback = Self::start(
                    &self.output_path,
                    self.width,
                    self.height,
                    self.fps,
                    HardwareEncoderBackend::SoftwareX264Fast,
                )?;
                fallback.write_frame(frame)?;
                *self = fallback;
                return Ok(());
            }
            self.frames_written += 1;
        }
        Ok(())
    }

    /// Stops the capture and waits for the file to be finalized. This can take
    /// a few seconds, so call it off the UI thread.
    pub fn finish_capture(mut self) -> FinishedCapture {
        let mut error = None;
        let mut clock = Vec::new();
        let (mut keep_sec, mut recorded_sec) = (None, None);
        let end = crate::webcam::monotonic_now();
        match self.kind {
            RecordingEngineKind::ZeroCopyGsr {
                ref mut child,
                ref mut stdin,
                ref status,
                ref mut reader,
            } => {
                // Closing stdin is the helper's stop signal.
                drop(stdin.take());
                let exit = wait_with_escalation(child);
                if let Some(reader) = reader.take() {
                    let _ = reader.join();
                }
                // A helper that died or was killed leaves FFmpeg finishing the
                // file on its own; wait for it so nobody reads a half-written file.
                let lost = status.lock().lost.clone();
                let helper_clean = exit.is_some_and(|e| {
                    e.success() || (lost.is_some() && e.code() == Some(EXIT_STREAM_LOST))
                });
                if let (false, Some(pid)) = (helper_clean, status.lock().encoder_pid) {
                    reap_orphaned_encoder(pid);
                }
                let st = status.lock();
                if st.error.iter().chain(lost.iter().map(|l| &l.1)).any(|why| why.contains(ENCODER)) {
                    crate::ffmpeg::probe_again();
                }
                error = st.error.as_ref().map(|msg| explain(msg, &self.output_path));
                if error.is_none() && st.ready_at.is_none() {
                    error = Some("no frames were captured".to_string());
                } else if error.is_none() && !helper_clean {
                    error = Some("the capture process did not exit cleanly".to_string());
                }
                if error.is_some() || lost.is_some() {
                    let _ = crate::ffmpeg::drop_torn_end(&self.output_path);
                }
                keep_sec = lost.map(|l| l.0);
                if error.is_none() {
                    recorded_sec = keep_sec.or(st.ready_mono.map(|zero| end - zero));
                }
                clock.extend(st.ready_mono.map(|zero| crate::webcam::ClockSpan {
                    shift: 0.0,
                    zero,
                    last: keep_sec.unwrap_or(f64::INFINITY),
                }));
            }
            RecordingEngineKind::FfmpegPipe {
                ref mut child,
                ref mut stdin,
            } => {
                drop(stdin.take());
                let _ = child.wait();
            }
        }
        // The track stays beside the capture until the video is saved.
        let cursor = self.cursor_track.and_then(|track| {
            crate::cursor_track::CursorTrack::load(&track)
                .map_err(|err| eprintln!("[HyperGSR] cursor track unusable: {err:#}"))
                .ok()
        });
        FinishedCapture {
            path: self.output_path,
            zoom_events: self.zoom_events,
            error,
            keep_sec,
            recorded_sec,
            cursor,
            cuts: Vec::new(),
            clock,
        }
    }

    pub fn finish(self) -> Result<(PathBuf, Vec<RecordedZoomEvent>)> {
        let done = self.finish_capture();
        Ok((done.path, done.zoom_events))
    }
}

/// How the helper names FFmpeg's video encoder when it reports a problem.
const ENCODER: &str = "the video encoder";
/// And how it says that the sound no longer fits the picture.
pub const SLEPT: &str = "the computer slept";

/// What to tell the user when the helper reports `problem` for a recording to
/// `output`.
fn explain(problem: &str, output: &Path) -> String {
    if !problem.contains(ENCODER) {
        problem.to_string()
    } else if output.parent().and_then(crate::journal::free_space).is_some_and(|bytes| bytes < 16 << 20) {
        "the disk is full".to_string()
    } else {
        format!("{problem}; try again")
    }
}

/// Waits for `child`, escalating from a polite wait to SIGTERM and SIGKILL.
fn wait_with_escalation(child: &mut Child) -> Option<std::process::ExitStatus> {
    let steps = [(0, 20_000u64), (libc::SIGTERM, 10_000), (libc::SIGKILL, 2_000)];
    for (signal, wait_ms) in steps {
        if signal != 0 {
            unsafe {
                libc::kill(child.id() as i32, signal);
            }
        }
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => return None,
            }
        }
    }
    None
}

/// Waits for an FFmpeg that outlived its helper, then stops its process group.
fn reap_orphaned_encoder(pid: i32) {
    let alive = || unsafe { libc::kill(pid, 0) == 0 };
    for (signal, wait_ms) in [(0, 10_000u64), (libc::SIGINT, 5_000), (libc::SIGKILL, 1_000)] {
        if !alive() {
            return;
        }
        if signal != 0 {
            unsafe {
                libc::kill(-pid, signal);
            }
        }
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        while alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Helper and FFmpeg diagnostics go to a log in the cache directory instead
/// of being discarded, so failed recordings can be explained.
fn capture_log() -> Stdio {
    let dir = crate::bundled::cache_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("capture.log");
    // Keep the log from growing without bound across many sessions.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = std::fs::rename(&path, dir.join("capture.log.1"));
    }
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut file) => {
            let _ = writeln!(file, "--- {} ---", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
            Stdio::from(file)
        }
        Err(_) => Stdio::null(),
    }
}

/// Renders a complete, self-contained Studio Demo MP4 showcasing cursor smoothing,
/// click ripples, and spring-physics automatic zoom-ins.
#[allow(clippy::too_many_arguments)]
pub fn export_showcase_recording(
    output_path: impl AsRef<Path>,
    width: usize,
    height: usize,
    fps: u32,
    duration_secs: u32,
    backend: HardwareEncoderBackend,
    zoom_cfg: &ZoomConfig,
    cursor_cfg: &CursorConfig,
    style_cfg: &FrameStyleConfig,
) -> Result<(PathBuf, u64, String)> {
    let hw_backend = if backend == HardwareEncoderBackend::GsrZeroCopyGpu {
        HardwareEncoderBackend::NvidiaNvencH264
    } else {
        backend
    };
    let mut capturer = ScreenCapturer::new(width, height);
    let mut raw_fb = FrameBuffer::new(width, height);
    let mut comp_fb = FrameBuffer::new(width, height);
    let mut cursor_tracker = CursorTracker::new();
    let mut zoom_engine = ZoomEngine::new();

    let mut session = ActiveEncoderSession::start(&output_path, width, height, fps, hw_backend)?;
    let total_frames = fps * duration_secs;
    let dt_ms = (1000 / fps.max(1)) as u64;

    for frame_idx in 0..total_frames {
        let now_ms = frame_idx as u64 * dt_ms;
        let t_sec = now_ms as f32 / 1000.0;

        let (raw_x, raw_y, left_down, right_down) = if t_sec < 1.2 {
            let p = (t_sec / 1.2).clamp(0.0, 1.0);
            (
                0.50 - 0.22 * p,
                0.50 - 0.16 * p,
                (0.35..0.42).contains(&t_sec),
                false,
            )
        } else if t_sec < 2.6 {
            let p = ((t_sec - 1.2) / 1.4).clamp(0.0, 1.0);
            (
                0.28 + 0.46 * p,
                0.34 - 0.06 * p,
                (1.45..1.52).contains(&t_sec),
                false,
            )
        } else if t_sec < 3.9 {
            let p = ((t_sec - 2.6) / 1.3).clamp(0.0, 1.0);
            (
                0.74 - 0.06 * p,
                0.28 + 0.44 * p,
                false,
                (2.75..2.82).contains(&t_sec),
            )
        } else {
            let p = ((t_sec - 3.9) / 1.1).clamp(0.0, 1.0);
            (0.68 - 0.18 * p, 0.72 - 0.22 * p, false, false)
        };

        capturer.capture_frame(CaptureSourceMode::StudioWorkspace, now_ms, &mut raw_fb);

        let (sample, clicked) = cursor_tracker.update(
            now_ms,
            raw_x,
            raw_y,
            left_down,
            right_down,
            cursor_cfg,
        );
        if clicked && cursor_cfg.show_keystrokes {
            let label = if right_down {
                "Right Click · Context"
            } else {
                "Left Click · Auto-Zoom"
            };
            cursor_tracker.push_keystroke(label, now_ms);
        }

        let dwell = cursor_tracker.dwell_duration_ms(now_ms);
        let viewport = zoom_engine.step(now_ms, sample, clicked, dwell, zoom_cfg);
        let trail = cursor_tracker.recent_trail(cursor_cfg.trail_length);

        FrameCompositor::render_frame(
            &raw_fb,
            &viewport,
            &sample,
            &trail,
            cursor_tracker.active_ripples(),
            cursor_cfg,
            style_cfg,
            now_ms,
            &mut comp_fb,
        );

        session.write_frame(&comp_fb)?;
    }

    let (saved_path, _) = session.finish()?;
    let active_codec = hw_backend.ffmpeg_codec_name().to_string();
    Ok((saved_path, total_frames as u64, active_codec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_of_one_size_are_counted_while_they_are_on() {
        let dir = std::env::temp_dir().join(format!("hypergsr-drm-{}", std::process::id()));
        for (name, enabled, modes) in [
            ("card1-eDP-1", "enabled", "1920x1080\n1280x720\n"),
            ("card1-HDMI-A-1", "enabled", "3840x2160\n1920x1080\n"),
            ("card1-DP-1", "disabled", "1920x1080\n"),
            ("card1-DP-2", "enabled", "1080x1920\n"),
        ] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("enabled"), format!("{enabled}\n")).unwrap();
            std::fs::write(dir.join(name).join("modes"), modes).unwrap();
        }
        // The card itself, which is no display.
        std::fs::create_dir_all(dir.join("card1")).unwrap();
        let count = |w: u32, h: u32| displays_in(&dir, [format!("{w}x{h}"), format!("{h}x{w}")]);
        assert_eq!((count(1920, 1080), count(3840, 2160), count(1, 1)), (3, 1, 0));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(displays_in(&dir, ["".into(), "".into()]), 0);
    }

    #[test]
    fn recording_time_counts_from_video_time_zero() {
        let mut st = CaptureStatus::default();
        let zero = crate::webcam::monotonic_now() - 0.4;
        apply_helper_line(&mut st, &format!("READY 1920 1080 {}", (zero * 1e9) as u64));
        let elapsed = st.ready_at.unwrap().elapsed().as_secs_f64();
        assert!((0.4..0.6).contains(&elapsed), "{elapsed}");
        // A time from another clock is not believed.
        let mut st = CaptureStatus::default();
        apply_helper_line(&mut st, "READY 1920 1080 1");
        assert!(st.ready_at.unwrap().elapsed().as_secs_f64() < 0.2);
    }

    #[test]
    fn says_what_stopped_the_encoder() {
        let video = Path::new("/nonexistent/a.mp4");
        assert_eq!(explain("the sound server stopped", video), "the sound server stopped");
        assert_eq!(explain("the video encoder stopped", video), "the video encoder stopped; try again");
    }

    #[test]
    fn parses_stall_and_loss_reports() {
        let mut st = CaptureStatus::default();
        apply_helper_line(&mut st, "READY 1920 1080 12345678900000");
        assert_eq!(st.size, Some((1920, 1080)));
        assert_eq!(st.ready_mono, Some(12345.6789));
        apply_helper_line(&mut st, "STALLED 64.900");
        assert!(st.stalled.is_some());
        apply_helper_line(&mut st, "FLOWING");
        assert!(st.stalled.is_none());
        apply_helper_line(&mut st, "LOST 65.250 the screen-cast source went away");
        assert_eq!(st.lost, Some((65.25, "the screen-cast source went away".to_string())));
        apply_helper_line(&mut st, "LOST nope");
        assert_eq!(st.lost.as_ref().map(|l| l.0), Some(65.25));
    }

    #[test]
    fn a_resting_pointer_takes_no_room_in_the_log() {
        let mut log = Vec::new();
        // The live camera may still be on its way (`zoom`) while it rests.
        let at = |i: i32, x: f32| RecordedZoomEvent {
            timestamp_sec: i as f32 * 0.016,
            cursor_x: x,
            zoom: 1.0 + i as f32 * 0.001,
            ..Default::default()
        };
        for i in 0..1000 {
            log_zoom_event(&mut log, at(i, 0.2 + (i - 500).clamp(0, 10) as f32 * 0.01));
        }
        assert!(log.len() < 16, "{} entries", log.len());
        // It rests until the moment it moves.
        assert_eq!((log[1].timestamp_sec, log[1].cursor_x), (500.0 * 0.016, 0.2));
        assert_eq!(log.last().map(|e| e.timestamp_sec), Some(999.0 * 0.016));
        log_zoom_event(&mut log, RecordedZoomEvent { clicked: true, ..at(1000, 0.3) });
        log_zoom_event(&mut log, at(1001, 0.3));
        assert!(log[log.len() - 2].clicked);
    }

    #[test]
    fn cursor_display_matching_handles_rotation_and_other_sizes() {
        assert!(cursor_on_capture((1920, 1080), (1920.0, 1080.0)));
        assert!(cursor_on_capture((1080, 1920), (1920.0, 1080.0)));
        assert!(!cursor_on_capture((2560, 1440), (1920.0, 1080.0)));
    }
}
