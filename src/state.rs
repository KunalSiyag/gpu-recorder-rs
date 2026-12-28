use crate::capture::{CaptureSourceMode, FrameBuffer, ScreenCapturer};
use crate::compositor::{FrameCompositor, FrameStyleConfig};
use crate::cursor::{CursorConfig, CursorSample, CursorTracker, Keys, KeystrokeOverlay};
use crate::encoder::{
    export_showcase_recording, ActiveEncoderSession, CaptureExit, CaptureOptions,
    FinishedCapture, HardwareEncoderBackend, RecordedZoomEvent,
};
use crate::edit;
use crate::journal::{self, Journal};
use crate::project::Project;
use crate::settings::{CameraLayout, CaptureSource, RecorderSettings, Region, RoomBlur};
use crate::live::Live;
use crate::speech::{self, Pace, Retake, Span};
use crate::studio_render::{self, RenderJob};
use crate::transcribe::{Phrase, Word};
use crate::zoom_engine::{CameraViewport, ZoomComboBinding, ZoomConfig, ZoomEngine, ZoomKeyframe};
use anyhow::Result;
use gio::prelude::ApplicationExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub is_recording: bool,
    /// Why the recording is paused, waiting to be resumed.
    #[serde(default)]
    pub capture_paused: Option<String>,
    pub recording_elapsed_sec: f32,
    pub recorded_frames: u64,
    pub active_encoder: String,
    pub last_saved_file: Option<String>,
    pub cursor: CursorSample,
    pub viewport: CameraViewport,
    pub active_keystrokes: Vec<KeystrokeOverlay>,
    pub keyframes: Vec<ZoomKeyframe>,
    pub zoom_cfg: ZoomConfig,
    pub cursor_cfg: CursorConfig,
    pub style_cfg: FrameStyleConfig,
    pub rss_memory_mb: f32,
}

/// What the recorder is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Idle,
    /// Waiting for the screen share, or for its picker.
    Starting,
    Countdown,
    Recording,
    Paused,
    /// The screen share broke; Resume continues the same video.
    Interrupted,
    Saving,
}

/// A video that was written.
pub struct Finished {
    pub path: PathBuf,
    /// A new recording, not an edit of one.
    pub recording: bool,
    /// What is missing in it.
    pub lacks: Option<String>,
}

pub struct StudioState {
    pub start_instant: Instant,
    pub recording_start: Option<Instant>,
    pub capture_mode: CaptureSourceMode,
    pub encoder_backend: HardwareEncoderBackend,
    pub target_fps: u32,
    pub record_audio: bool,
    pub auto_apply_zoom_on_stop: bool,
    pub zoom_cfg: ZoomConfig,
    pub cursor_cfg: CursorConfig,
    pub style_cfg: FrameStyleConfig,
    pub cursor_tracker: CursorTracker,
    pub zoom_engine: ZoomEngine,
    pub last_viewport: CameraViewport,
    pub last_cursor: CursorSample,
    pub interactive_override: Option<(f32, f32, bool, bool, u64)>,
    /// The pointer is on the recorder's own window.
    pub pointer_on_recorder: bool,
    /// The user is about to press the combination that will zoom.
    pub learning_combo: bool,
    pub encoder_session: Option<ActiveEncoderSession>,
    pub last_saved_file: Option<String>,
    pub output_dir: PathBuf,
    pub videos_dir: PathBuf,
    pub click_count: u64,
    pub settings: RecorderSettings,
    /// Show the portal picker on the next recording instead of reusing the
    /// remembered screen or window.
    pub repick_source: bool,
    /// Settings the running recording was started with; changing the drawer
    /// mid-recording only affects the next one.
    recording_settings: Option<RecorderSettings>,
    /// Finished parts of the running recording. When the screen share breaks,
    /// the capture ends its part and the recording pauses; Resume records
    /// the next part, and Stop joins them.
    recorded_parts: Vec<FinishedCapture>,
    /// Why the running recording is paused, waiting for Resume.
    pub capture_paused: Option<String>,
    /// Recorded time of the finished parts, for the timer.
    parts_elapsed_sec: f32,
    /// The file the joined recording is captured to, and how.
    capture_target: Option<(PathBuf, CaptureOptions)>,
    /// Video-time ranges of the running part to leave out: the countdown
    /// and finished pauses.
    part_cuts: Vec<(f64, f64)>,
    /// Video time of the running part when Pause was pressed.
    paused_at: Option<f64>,
    /// When the recording last went on after a pause or a break, and where
    /// that is in the video time of the running part (0 in a new part).
    resumed_at: Option<std::time::SystemTime>,
    resumed_sec: f64,
    /// Seconds to count down once the first part is running.
    countdown_pending: u32,
    /// When the countdown ends.
    countdown_end: Option<Instant>,
    /// Records the webcam beside the screen.
    webcam: Option<crate::webcam::WebcamRecorder>,
    /// Layout changes of the running recording, by CLOCK_MONOTONIC time.
    scene_log: Vec<(f64, CameraLayout)>,
    /// Why the camera could not start, until it is reported.
    webcam_error: Option<String>,
    /// Lines called again, by CLOCK_MONOTONIC time: the call, and the bad
    /// line's beginning where it is known.
    retakes: Vec<(f64, Option<f64>)>,
    /// Moments marked for editing, by CLOCK_MONOTONIC time.
    marks: Vec<(f64, String)>,
    /// Lets the next start of the recorder finish this recording, should
    /// this one die.
    journal: Option<Journal>,
    /// Set while a finished recording is rendered, with its progress in
    /// permille.
    pub saving: Arc<AtomicBool>,
    pub save_progress: Arc<AtomicU32>,
    /// Why the last recording could not start or be saved.
    pub last_error: Option<String>,
    /// Counts settings changes made outside the panel, which then redraws.
    pub settings_changes: u32,
    /// The video that was just finished, or why there is none, until the
    /// island has shown it.
    pub finished: Arc<Mutex<Option<Result<Finished, String>>>>,
    /// The last recording of this run, as opposed to videos made from it.
    pub last_recording: Option<PathBuf>,
    /// What happens in the running take.
    pub live: Arc<Live>,
    /// The instant-replay buffer, while it runs.
    replay: Option<crate::replay::ReplayBuffer>,
    /// Lazy-allocated buffers used ONLY when `--web` requests a rendered JPEG frame
    lazy_web_buffers: Option<(ScreenCapturer, FrameBuffer, FrameBuffer)>,
}

pub type SharedStudioState = Arc<Mutex<StudioState>>;

impl StudioState {
    pub fn new(_width: usize, _height: usize) -> Self {
        let output_dir = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("recordings");

        let settings = RecorderSettings::load();
        crate::ffmpeg::choose_mic(settings.mic.as_deref());
        let videos_dir = settings.recordings_dir();
        std::fs::create_dir_all(&videos_dir).ok();
        let zoom_cfg = settings.zoom_config();

        Self {
            start_instant: Instant::now(),
            recording_start: None,
            capture_mode: CaptureSourceMode::AutoHybrid,
            encoder_backend: HardwareEncoderBackend::GsrZeroCopyGpu,
            target_fps: settings.fps,
            record_audio: settings.audio != crate::settings::AudioMode::Off,
            auto_apply_zoom_on_stop: settings.auto_zoom,
            zoom_cfg,
            cursor_cfg: CursorConfig::default(),
            style_cfg: FrameStyleConfig::default(),
            cursor_tracker: CursorTracker::new(),
            zoom_engine: ZoomEngine::new(),
            last_viewport: CameraViewport::default(),
            last_cursor: CursorSample::default(),
            interactive_override: None,
            pointer_on_recorder: false,
            learning_combo: false,
            encoder_session: None,
            last_saved_file: None,
            output_dir,
            videos_dir,
            click_count: 0,
            settings,
            repick_source: false,
            recording_settings: None,
            recorded_parts: Vec::new(),
            capture_paused: None,
            parts_elapsed_sec: 0.0,
            capture_target: None,
            part_cuts: Vec::new(),
            paused_at: None,
            resumed_at: None,
            resumed_sec: 0.0,
            countdown_pending: 0,
            countdown_end: None,
            webcam: None,
            scene_log: Vec::new(),
            webcam_error: None,
            retakes: Vec::new(),
            marks: Vec::new(),
            journal: None,
            saving: Arc::default(),
            save_progress: Arc::default(),
            last_error: None,
            settings_changes: 0,
            finished: Arc::default(),
            last_recording: None,
            live: Arc::default(),
            replay: None,
            lazy_web_buffers: None,
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.start_instant.elapsed().as_millis() as u64
    }

    /// Recorded time that will be in the video: the countdown and pauses
    /// do not count.
    pub fn recording_elapsed_sec(&self) -> f32 {
        let live = self.live_video_sec().map_or(0.0, |t| (t - self.cut_sec(t)).max(0.0));
        self.parts_elapsed_sec + live as f32
    }

    /// Video time of the running part, once its first frame is captured.
    fn live_video_sec(&self) -> Option<f64> {
        self.recording_start.map(|t| t.elapsed().as_secs_f64())
    }

    /// How much of the running part's first `upto` seconds is cut.
    fn cut_sec(&self, upto: f64) -> f64 {
        cut_total(&self.part_cuts, upto) + self.paused_at.map_or(0.0, |p| (upto - p).max(0.0))
    }

    /// Seconds left before recording starts for real, while counting down.
    pub fn countdown_left(&self) -> Option<f32> {
        self.encoder_session.as_ref()?;
        let left = self.countdown_end?.saturating_duration_since(Instant::now()).as_secs_f32();
        (left > 0.0).then_some(left)
    }

    /// Paused with the Pause button (the capture keeps running; the paused
    /// time is cut from the video).
    pub fn is_paused_by_user(&self) -> bool {
        self.paused_at.is_some()
    }

    /// Paused, broken off, or not yet going again: what the camera and the
    /// screen show now is not for anyone else.
    pub fn is_private(&self) -> bool {
        let starting_again = !self.recorded_parts.is_empty() && self.encoder_session.is_some();
        self.paused_at.is_some() || self.capture_paused.is_some() || starting_again && self.recording_start.is_none()
    }

    /// When it last stopped being private, and where that is in the video
    /// time of the running part.
    pub fn resumed(&self) -> (Option<std::time::SystemTime>, f64) {
        (self.resumed_at, self.resumed_sec)
    }

    /// How much the room is blurred in live pictures: as in the video that is
    /// being recorded, or more if more has been asked for since.
    pub fn live_blur(&self) -> RoomBlur {
        let recorded = self.recording_settings.as_ref().map(|s| s.room_blur);
        recorded.map_or(self.settings.room_blur, |b| b.max(self.settings.room_blur))
    }

    /// A recording with a camera that shows `shot`, as far as pictures of it
    /// are concerned.
    #[cfg(test)]
    pub(crate) fn rehearse(&mut self, blur: RoomBlur, shot: &Path) {
        self.recording_settings = Some(RecorderSettings { room_blur: blur, ..self.settings.clone() });
        self.settings.room_blur = blur;
        self.webcam = Some(crate::webcam::WebcamRecorder::showing(shot));
        self.recorded_parts = vec![FinishedCapture::default()];
        self.recording_start = Some(Instant::now());
    }

    /// The Pause button, without a capture to go with it.
    #[cfg(test)]
    pub(crate) fn pause_for_test(&mut self, on: bool) {
        self.paused_at = on.then_some(1.0);
        if !on {
            (self.resumed_sec, self.resumed_at) = (2.0, Some(std::time::SystemTime::now()));
        }
    }

    /// Pauses or continues the running recording, and returns whether it is
    /// paused now. Does nothing before the countdown is over.
    pub fn toggle_pause(&mut self) -> bool {
        let Some(t) = self.live_video_sec() else {
            return false;
        };
        if self.encoder_session.is_none() || self.countdown_left().is_some() {
            return self.paused_at.is_some();
        }
        let now = self.now_ms();
        match self.paused_at.take() {
            Some(from) => {
                self.part_cuts.push((from, t));
                self.resumed_sec = t;
                self.resumed_at = Some(std::time::SystemTime::now());
                self.cursor_tracker.push_keystroke("● REC Continued", now);
            }
            None => {
                self.paused_at = Some(t);
                self.cursor_tracker.push_keystroke("⏸ Paused", now);
            }
        }
        self.note();
        self.paused_at.is_some()
    }

    /// Writes down what the running recording needs to be finished after a
    /// crash; see `journal`.
    fn note(&self) {
        let Some(journal) = &self.journal else { return };
        let settings = self.recording_settings.as_ref().unwrap_or(&self.settings);
        let mut parts: Vec<journal::Part> = self
            .recorded_parts
            .iter()
            .map(|p| journal::Part::new(&p.path, p.clock.first().map(|c| c.zero), p.keep_sec, &p.cuts))
            .collect();
        if let Some(session) = &self.encoder_session {
            let open = self.paused_at.map(|from| (from, f64::INFINITY));
            let cuts: Vec<Span> = self.part_cuts.iter().copied().chain(open).collect();
            parts.push(journal::Part::new(&session.output_path, session.zero(), None, &cuts));
        }
        journal.note(journal::Take {
            settings: settings.clone(),
            auto_zoom: self.auto_apply_zoom_on_stop && settings.auto_zoom,
            zoom: self.zoom_cfg.style(),
            parts,
            webcam: self.webcam.as_ref().map(|w| w.file()),
            scenes: self.scene_log.clone(),
            retakes: self.retakes.clone(),
            marks: self.marks.clone(),
        });
    }

    /// The same for the cursor telemetry of the running part: what is new
    /// each second, or `all` of it when the part ends.
    fn note_telemetry(&mut self, all: bool) {
        if let (Some(journal), Some(session)) = (&mut self.journal, &self.encoder_session) {
            journal.telemetry(self.recorded_parts.len(), &session.zoom_events, all);
        }
    }

    /// The running part's cuts, with an open pause running to its end.
    fn take_part_cuts(&mut self) -> Vec<(f64, f64)> {
        let mut cuts = std::mem::take(&mut self.part_cuts);
        if let Some(from) = self.paused_at.take() {
            cuts.push((from, f64::INFINITY));
        }
        self.countdown_end = None;
        cuts
    }

    /// A recording is running, possibly paused after a broken screen share.
    pub fn is_recording(&self) -> bool {
        self.encoder_session.is_some() || !self.recorded_parts.is_empty()
    }

    /// Video time zero is the first captured frame, which can be seconds
    /// after Record while the portal starts; telemetry waits for it.
    fn see_start(&mut self) {
        if self.recording_start.is_some() {
            return;
        }
        self.recording_start = self.encoder_session.as_ref().and_then(|s| s.ready_at());
        // The countdown runs on a live capture, so recording starts the
        // moment it ends; the counted seconds are cut from the video.
        if let (Some(start), n @ 1..) = (self.recording_start, self.countdown_pending) {
            self.countdown_pending = 0;
            self.countdown_end = Some(start + std::time::Duration::from_secs(u64::from(n)));
            self.part_cuts.push((0.0, f64::from(n)));
        }
        if self.recording_start.is_some() {
            if !self.recorded_parts.is_empty() {
                self.resumed_at = Some(std::time::SystemTime::now());
            }
            self.note();
        }
    }

    /// Whether the running recording has anything in it yet: the screen is
    /// shared and the countdown over, or there is a part from before a break.
    pub fn has_begun(&mut self) -> bool {
        // One that has not begun is thrown away, so this looks for itself:
        // without a window nobody ticks.
        self.see_start();
        !self.recorded_parts.is_empty() || self.recording_start.is_some() && self.countdown_left().is_none()
    }

    pub fn read_rss_mb() -> f32 {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("RssAnon:") {
                    if let Some(kb_str) = rest.split_whitespace().next() {
                        if let Ok(kb) = kb_str.parse::<u64>() {
                            return kb as f32 / 1024.0;
                        }
                    }
                }
            }
        }
        18.5
    }

    pub fn set_interactive_cursor(&mut self, x: f32, y: f32, left: bool, right: bool) {
        let now = self.now_ms();
        self.interactive_override = Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), left, right, now));
    }

    /// Polls the pointer, moves the live camera, and logs both while a
    /// recording runs.
    pub fn tick(&mut self) {
        let now_ms = self.now_ms();
        // Between recordings nobody follows the cursor. What was clicked then
        // must not lock the zoom of the next video.
        let rested = self.cursor_tracker.latest().is_none_or(|s| now_ms.saturating_sub(s.timestamp_ms) > 250);
        if rested && self.recording_start.is_none() {
            self.cursor_tracker.restart();
        }

        let keys = match self.zoom_cfg.combo_binding {
            _ if self.learning_combo => Keys::Any,
            ZoomComboBinding::Custom { keycode, .. } if keycode != 0 => Keys::Only(keycode),
            _ => Keys::None,
        };
        let (pointer, buttons) = self.cursor_tracker.poll_system_input(keys);
        self.interactive_override = self.interactive_override.filter(|o| now_ms.saturating_sub(o.4) < 1800);
        let ((raw_x, raw_y), sys_inp) = match self.interactive_override {
            Some((x, y, left_down, right_down, _)) => {
                ((x, y), crate::cursor::SystemInputState { left_down, right_down, ..Default::default() })
            }
            None => (pointer.unwrap_or_else(|| self.preview_pointer(now_ms)), buttons),
        };

        let (sample, clicked_now) = self.cursor_tracker.update_with_input(
            now_ms,
            raw_x,
            raw_y,
            sys_inp,
            &self.cursor_cfg,
        );

        if clicked_now {
            self.click_count += 1;
            if self.cursor_cfg.show_keystrokes {
                let label = if sys_inp.right_down {
                    "Right Click · Focus"
                } else {
                    "Click · Spring Zoom"
                };
                self.cursor_tracker.push_keystroke(label, now_ms);
            }
        }

        let dwell_ms = self.cursor_tracker.dwell_duration_ms(now_ms);
        let viewport =
            self.zoom_engine
                .step(now_ms, sample, clicked_now, dwell_ms, &self.zoom_cfg);

        self.last_cursor = sample;
        self.last_viewport = viewport;

        let manual_locked = self.zoom_engine.manual_locked;
        self.see_start();
        let Some(rec_start) = self.recording_start else {
            return;
        };
        let rec_elapsed = rec_start.elapsed().as_secs_f32();
        // With several displays, a cursor on another one must not steer the zoom.
        let records_monitor = self
            .recording_settings
            .as_ref()
            .is_some_and(|s| s.source != CaptureSource::Window);
        let off_capture = records_monitor
            && match (
                self.encoder_session.as_ref().and_then(|s| s.capture_size()),
                self.cursor_tracker.cursor_output_size(),
            ) {
                (Some(capture), Some(output)) => !crate::encoder::cursor_on_capture(capture, output),
                _ => false,
            };
        if let Some(ref mut session) = self.encoder_session {
            // The pointer as it is: the smoothed one is 150 ms late, and what
            // the preview shows without a real one is made up.
            let (cursor_x, cursor_y) = pointer.unwrap_or((0.5, 0.5));
            session.record_zoom_telemetry(RecordedZoomEvent {
                timestamp_sec: rec_elapsed,
                center_x: viewport.center_x,
                center_y: viewport.center_y,
                zoom: viewport.zoom,
                cursor_x,
                cursor_y,
                clicked: clicked_now,
                manual_lock: manual_locked,
                off_capture: off_capture || pointer.is_none(),
                on_recorder: self.pointer_on_recorder,
            });
        }
        self.note_telemetry(false);
        self.detect_frozen_capture(now_ms, off_capture);
    }

    /// Ends the current part when the stream stopped sending images while
    /// the cursor kept moving on the recorded monitor: the portal died
    /// without closing the stream. A still screen with a still cursor is
    /// left alone. A moving cursor shows up in the stream either way: drawn
    /// into the image, or as cursor metadata the helper counts as activity.
    fn detect_frozen_capture(&mut self, now_ms: u64, off_capture: bool) {
        // The helper reports a stall after this long without a new image.
        const STALL_REPORT_MS: u64 = 3_000;
        const FROZEN_AFTER_MS: u64 = 6_000;
        // Motion this soon after the last image may still be in flight.
        const MOTION_GRACE_MS: u64 = 1_500;
        let watch = self
            .recording_settings
            .as_ref()
            .is_some_and(|s| s.source != CaptureSource::Window && s.show_cursor);
        if !watch || off_capture || !self.cursor_tracker.has_live_source() {
            return;
        }
        let Some(last_motion) = self.cursor_tracker.last_motion_ms() else {
            return;
        };
        let Some(session) = self.encoder_session.as_mut() else {
            return;
        };
        let Some(since) = session.stalled() else {
            return;
        };
        let stalled_ms = since.elapsed().as_millis() as u64 + STALL_REPORT_MS;
        let idle_ms = now_ms.saturating_sub(last_motion);
        if stalled_ms >= FROZEN_AFTER_MS && idle_ms < 1_000 && idle_ms + MOTION_GRACE_MS < stalled_ms {
            // The cursor may be on another display that is as large.
            if session.capture_size().is_some_and(|size| crate::encoder::displays_of(size) > 1) {
                return;
            }
            session.interrupt("the screen stopped updating");
        }
    }

    /// Used only by the optional `--web` HTTP server to render a 640x360 preview JPEG.
    pub fn render_web_preview_rgb(&mut self) -> (u32, u32, Vec<u8>) {
        self.tick();
        let now_ms = self.now_ms();
        let (capturer, raw_fb, comp_fb) = self
            .lazy_web_buffers
            .get_or_insert_with(|| (ScreenCapturer::new(640, 360), FrameBuffer::new(640, 360), FrameBuffer::new(640, 360)));

        capturer.capture_frame(CaptureSourceMode::StudioWorkspace, now_ms, raw_fb);
        let trail = self
            .cursor_tracker
            .recent_trail(self.cursor_cfg.trail_length);
        FrameCompositor::render_frame(
            raw_fb,
            &self.last_viewport,
            &self.last_cursor,
            &trail,
            self.cursor_tracker.active_ripples(),
            &self.cursor_cfg,
            &self.style_cfg,
            now_ms,
            comp_fb,
        );
        (comp_fb.width as u32, comp_fb.height as u32, comp_fb.data.clone())
    }

    /// Where the live preview shows the pointer while its position is not
    /// known: where it was last, or wandering about if nothing can tell it.
    fn preview_pointer(&self, now_ms: u64) -> (f32, f32) {
        if self.cursor_tracker.has_live_source() {
            return self.cursor_tracker.latest().map_or((0.5, 0.5), |s| (s.raw_x, s.raw_y));
        }
        let t = now_ms as f32 / 1000.0;
        (0.5 + 0.25 * (t * 0.6).cos(), 0.5 + 0.20 * (t * 0.9).sin())
    }

    /// The layout the camera has now, or starts with.
    pub fn scene(&self) -> CameraLayout {
        self.scene_log.last().map_or(self.settings.camera_layout, |s| s.1)
    }

    /// Has the running recording begin with `layout`, before anything of it
    /// has been seen.
    pub fn begin_with(&mut self, layout: CameraLayout) {
        self.scene_log.truncate(1);
        if let Some(first) = self.scene_log.first_mut() {
            first.1 = layout;
        }
        self.note();
    }

    /// The CLOCK_MONOTONIC moment of the last change to it.
    pub fn scene_since(&self) -> Option<f64> {
        self.scene_log.last().map(|s| s.0)
    }

    /// Whether the running recording has a camera whose layout can change.
    pub fn has_scenes(&self) -> bool {
        self.is_recording() && self.webcam.is_some()
    }

    /// Switches the running recording to `layout` from this moment on.
    pub fn set_scene(&mut self, layout: CameraLayout) {
        self.set_scene_at(layout, crate::webcam::monotonic_now());
    }

    /// The same from the CLOCK_MONOTONIC moment `at` on, but not before the
    /// last change.
    pub fn set_scene_at(&mut self, layout: CameraLayout, at: f64) {
        if self.has_scenes() && self.scene() != layout {
            let last = self.scene_log.last().map_or(0.0, |s| s.0);
            self.scene_log.push((at.max(last), layout));
            self.note();
        }
    }

    /// Fills the picture with the camera, or goes back to the layout before.
    pub fn toggle_camera(&mut self) {
        let back = self
            .scene_log
            .iter()
            .rev()
            .map(|s| s.1)
            .find(|&l| l != CameraLayout::Full)
            .unwrap_or(CameraLayout::Bubble);
        self.set_scene(if self.scene() == CameraLayout::Full { back } else { CameraLayout::Full });
    }

    pub fn phase(&self) -> Phase {
        if !self.is_recording() {
            return if self.saving.load(Ordering::Relaxed) { Phase::Saving } else { Phase::Idle };
        }
        if self.capture_paused.is_some() {
            Phase::Interrupted
        } else if self.recording_start.is_none() {
            Phase::Starting
        } else if self.countdown_left().is_some() {
            Phase::Countdown
        } else if self.is_paused_by_user() {
            Phase::Paused
        } else {
            Phase::Recording
        }
    }

    /// Whether the running recording, or the next one, has a microphone.
    pub fn records_microphone(&self) -> bool {
        self.recording_settings.as_ref().unwrap_or(&self.settings).audio.records_microphone()
    }

    /// Whether windows on the screen, such as the teleprompter, end up in
    /// the video at this moment.
    pub fn screen_is_in_video(&self) -> bool {
        let settings = self.recording_settings.as_ref().unwrap_or(&self.settings);
        let covered = settings.webcam != crate::settings::Webcam::Off && self.scene() == CameraLayout::Full;
        settings.source != CaptureSource::Window && !covered
    }

    /// Take time (see `edit`) of a CLOCK_MONOTONIC moment in the running
    /// part.
    pub fn take_time(&self, at: f64) -> Option<f64> {
        let ago = crate::webcam::monotonic_now() - at;
        let t = (self.live_video_sec()? - ago).max(0.0);
        Some(f64::from(self.parts_elapsed_sec) + (t - self.cut_sec(t)).max(0.0))
    }

    /// The CLOCK_MONOTONIC moment of take time `t`, for a moment since the
    /// last pause.
    pub fn moment(&self, t: f64) -> f64 {
        crate::webcam::monotonic_now() - (f64::from(self.recording_elapsed_sec()) - t).max(0.0)
    }

    /// Drops the line said just before the moment `at`, or since the moment
    /// `from`: it is cut when the recording is saved.
    pub fn retake(&mut self, at: f64, from: Option<f64>) -> bool {
        if !matches!(self.phase(), Phase::Recording | Phase::Paused) {
            return false;
        }
        self.retakes.push((at, from));
        self.note();
        self.cursor_tracker.push_keystroke("↺ Retake", self.now_ms());
        true
    }

    /// Marks this moment for editing.
    pub fn mark(&mut self, label: String) -> bool {
        if !matches!(self.phase(), Phase::Recording | Phase::Paused) {
            return false;
        }
        self.marks.push((crate::webcam::monotonic_now(), label));
        self.note();
        true
    }

    /// The newest picture of the running recording's camera, and the file
    /// its screen is captured to.
    pub fn live_files(&self) -> (Option<PathBuf>, Option<PathBuf>) {
        (
            self.webcam.as_ref().and_then(|w| w.snapshot()),
            self.encoder_session.as_ref().filter(|s| s.ready_at().is_some()).map(|s| s.output_path.clone()),
        )
    }

    /// Whether the running recording has a camera that has not failed.
    pub fn camera_is_recorded(&self) -> bool {
        self.webcam.as_ref().is_some_and(|w| w.is_running())
    }

    /// Why the camera is missing from the running recording, once.
    pub fn poll_webcam_failure(&mut self) -> Option<String> {
        if let Some(reason) = self.webcam_error.take() {
            return Some(reason);
        }
        self.webcam.as_mut()?.poll_failure()
    }

    /// How the next capture records, from the current settings.
    fn capture_options(&self) -> CaptureOptions {
        let settings = &self.settings;
        CaptureOptions {
            fps: settings.fps,
            quality: settings.quality,
            audio: settings.audio,
            source: settings.source,
            region: settings.active_region(),
            show_cursor: settings.show_cursor,
            studio_cursor: crate::encoder::portal_cursor_metadata()
                && std::env::var_os("HYPERGSR_NATIVE_CURSOR").is_none(),
            repick: self.repick_source,
            clean_mic: settings.clean_mic,
        }
    }

    /// Whether an area is still to be chosen. The whole screen in its place
    /// would show what was to stay out.
    pub fn lacks_area(&self) -> bool {
        let none = self.settings.source == CaptureSource::Region && self.settings.region.is_none();
        none || crate::region_select::is_open()
    }

    /// Starts the instant-replay buffer.
    pub fn start_replay(&mut self) -> Result<()> {
        if self.is_recording() || self.replay.is_some() {
            anyhow::bail!("a capture is already running");
        }
        if self.lacks_area() {
            anyhow::bail!(NO_AREA);
        }
        let keep = self.settings.replay_sec.max(5);
        self.replay = Some(crate::replay::ReplayBuffer::start(&self.capture_options(), keep)?);
        self.repick_source = false;
        Ok(())
    }

    /// Whether the video being recorded, or else the next one, is zoomed.
    pub fn zooms(&self) -> bool {
        let s = self.recording_settings.as_ref().unwrap_or(&self.settings);
        // A window is zoomed by its own cursor, which not every desktop sends.
        let followed = s.source != CaptureSource::Window || s.show_cursor && crate::encoder::portal_cursor_metadata();
        self.auto_apply_zoom_on_stop && s.auto_zoom && followed
    }

    /// Where recordings are, or were before the folder was changed.
    pub fn folders(&self) -> Vec<PathBuf> {
        let mut folders = vec![self.videos_dir.clone(), RecorderSettings::default().recordings_dir()];
        folders.dedup();
        folders
    }

    pub fn replay_active(&self) -> bool {
        self.replay.is_some()
    }

    /// Seconds buffered so far (up to what a clip keeps), once capturing.
    pub fn replay_buffered_sec(&self) -> Option<f32> {
        let replay = self.replay.as_ref()?;
        let since = replay.session.ready_at()?.elapsed().as_secs_f32();
        Some(since.min(replay.keep_sec as f32))
    }

    /// A clip of the last seconds, to save with [`crate::replay::ReplayClip::save`].
    pub fn replay_clip(&self) -> Result<crate::replay::ReplayClip> {
        let Some(replay) = self.replay.as_ref() else {
            anyhow::bail!("instant replay is not running");
        };
        if replay.session.ready_at().is_none() {
            anyhow::bail!("the screen share has not started yet");
        }
        replay.clip(&self.videos_dir)
    }

    /// Detaches the replay buffer; [`crate::replay::ReplayBuffer::stop`] it
    /// off the UI thread.
    pub fn take_replay(&mut self) -> Option<crate::replay::ReplayBuffer> {
        self.replay.take()
    }

    /// Why the replay buffer's capture ended on its own, if it did.
    pub fn poll_replay_failure(&mut self) -> Option<String> {
        let exit = self.replay.as_mut()?.session.poll_exit()?;
        if let Some(replay) = self.replay.take() {
            std::thread::spawn(move || replay.stop());
        }
        Some(match exit {
            CaptureExit::Interrupted(reason) | CaptureExit::Failed(reason) => reason,
        })
    }

    pub fn start_recording(&mut self) -> Result<PathBuf> {
        if self.replay.is_some() {
            anyhow::bail!("stop instant replay first");
        }
        if self.is_recording() {
            anyhow::bail!("a recording is already running");
        }
        if self.lacks_area() {
            anyhow::bail!(NO_AREA);
        }
        // A drive may have come or gone since the last recording.
        self.videos_dir = self.settings.recordings_dir();
        let ts = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
        let capture_path = claim_capture_path(&self.videos_dir, &ts)?;
        crate::project::make_room(&capture_path, 2 * MIN_ROOM);
        if let Some(free) = journal::free_space(&self.videos_dir).filter(|&free| free < MIN_ROOM) {
            let _ = std::fs::remove_file(&capture_path);
            anyhow::bail!(
                "only {} MB are free in {}; make room, or choose another folder",
                free >> 20,
                self.videos_dir.display()
            );
        }
        if let Some(missing) = self.settings.save_dir.as_ref().filter(|d| **d != self.videos_dir) {
            tell(News {
                title: format!("{} is not there", missing.display()),
                text: format!("This recording goes to {}", self.videos_dir.display()),
            });
        }
        let options = self.capture_options();
        let settings = &self.settings;
        let session = match ActiveEncoderSession::start_capture(&capture_path, &options) {
            Ok(session) => session,
            Err(err) => {
                let _ = std::fs::remove_file(&capture_path);
                return Err(err);
            }
        };
        self.repick_source = false;
        self.webcam = None;
        self.webcam_error = None;
        self.scene_log = vec![(0.0, settings.camera_layout)];
        self.retakes.clear();
        self.marks.clear();
        self.last_error = None;
        if settings.webcam != crate::settings::Webcam::Off {
            match crate::webcam::device(settings.webcam_name.as_deref()) {
                Some(device) => match crate::webcam::WebcamRecorder::start(
                    &device.path,
                    &webcam_path(&capture_path),
                    self.live.access.lock().allowed(settings.agent_access) == Some(true),
                ) {
                    Ok(cam) => self.webcam = Some(cam),
                    Err(err) => self.webcam_error = Some(format!("{err:#}")),
                },
                None => self.webcam_error = Some("no camera was found".to_string()),
            }
        }
        self.recording_settings = Some(settings.clone());
        self.target_fps = settings.fps;
        self.recording_start = None;
        self.encoder_session = Some(session);
        self.recorded_parts.clear();
        self.capture_paused = None;
        self.parts_elapsed_sec = 0.0;
        self.part_cuts.clear();
        self.paused_at = None;
        self.resumed_at = None;
        self.resumed_sec = 0.0;
        self.countdown_end = None;
        self.countdown_pending = settings.countdown_sec;
        self.capture_target = Some((capture_path.clone(), CaptureOptions { repick: false, ..options }));
        self.journal = Journal::create(&capture_path)
            .map_err(|err| eprintln!("[HyperGSR] {err:#}; this recording could not be finished after a crash"))
            .ok();
        self.note();
        self.cursor_tracker
            .push_keystroke("● REC Started (Zero-Copy GPU)", self.now_ms());
        Ok(capture_path)
    }

    /// Continues a paused recording in a new part, reusing the remembered
    /// screen or window. The portal may show its picker if it forgot it.
    pub fn resume_recording(&mut self) -> Result<()> {
        if self.encoder_session.is_some() || self.capture_paused.is_none() {
            return Ok(());
        }
        let Some((target, options)) = self.capture_target.clone() else {
            anyhow::bail!("there is no paused recording to resume");
        };
        let part = part_path(&target, self.recorded_parts.len() + 1);
        let session = ActiveEncoderSession::start_capture(&part, &options)?;
        self.encoder_session = Some(session);
        self.recording_start = None;
        self.capture_paused = None;
        self.note();
        self.cursor_tracker.push_keystroke("● REC Resumed", self.now_ms());
        Ok(())
    }

    /// `Some(reason)` when the running capture died on its own (for example
    /// the encoder failed) and the recording has to stop. A broken screen
    /// share pauses the recording instead; see [`Self::capture_paused`].
    pub fn poll_capture_failure(&mut self) -> Option<String> {
        let session = self.encoder_session.as_mut()?;
        let exit = session.poll_exit()?;
        let never_started = session.ready_at().is_none();
        match exit {
            CaptureExit::Interrupted(reason) => {
                self.end_part();
                self.capture_paused = Some(reason);
                None
            }
            // A resume that never got a frame (a cancelled picker) leaves the
            // recording paused rather than ending it.
            CaptureExit::Failed(reason) if never_started && !self.recorded_parts.is_empty() => {
                if let Some(session) = self.encoder_session.take() {
                    delete_capture(&session.finish_capture().path);
                }
                self.note();
                self.capture_paused = Some(format!("could not resume: {reason}"));
                None
            }
            CaptureExit::Failed(reason) => {
                let folder = session.output_path.parent().unwrap_or(Path::new("."));
                let full = journal::free_space(folder).is_some_and(|free| free < 8 << 20);
                Some(if full { format!("the disk is full ({})", folder.display()) } else { reason })
            }
        }
    }

    /// Finalizes the capture that just ended as one part of the recording.
    fn end_part(&mut self) {
        self.note_telemetry(true);
        let Some(session) = self.encoder_session.take() else {
            return;
        };
        let live_sec = self.live_video_sec();
        let cuts = self.take_part_cuts();
        self.recording_start = None;
        self.resumed_sec = 0.0;
        let mut done = session.finish_capture();
        let kept = done.keep_sec.or(live_sec).unwrap_or(0.0);
        self.parts_elapsed_sec += (kept - cut_total(&cuts, kept)).max(0.0) as f32;
        done.cuts = cuts;
        self.recorded_parts.push(done);
        self.note();
    }

    /// Detaches the running capture so it can be finalized and rendered on a
    /// worker thread with [`StopJob::complete`], keeping the UI responsive.
    pub fn take_recording(&mut self) -> Option<StopJob> {
        if !self.is_recording() {
            return None;
        }
        let before_start = !self.has_begun();
        // The background is presentation only, so the latest choice applies.
        let settings = RecorderSettings {
            background: self.settings.background.clone(),
            ..self.recording_settings.clone().unwrap_or_else(|| self.settings.clone())
        };
        self.recording_settings = Some(settings.clone());
        self.note_telemetry(true);
        self.note();
        self.recording_settings = None;
        let live_cuts = self.take_part_cuts();
        self.countdown_pending = 0;
        let session = self.encoder_session.take();
        let parts = std::mem::take(&mut self.recorded_parts);
        let capture = self
            .capture_target
            .take()
            .map(|(path, _)| path)
            .or_else(|| session.as_ref().map(|s| s.output_path.clone()))
            .or_else(|| parts.first().map(|p| p.path.clone()))?;
        self.capture_paused = None;
        self.parts_elapsed_sec = 0.0;
        self.recording_start = None;
        self.cursor_tracker
            .push_keystroke("✔ Saved GPU Recording", self.now_ms());
        Some(StopJob {
            parts,
            session,
            webcam: self.webcam.take(),
            scenes: std::mem::take(&mut self.scene_log),
            retakes: std::mem::take(&mut self.retakes),
            marks: std::mem::take(&mut self.marks),
            journal: self.journal.take(),
            ears: self.live.take_ears(),
            live: self.live.clone(),
            live_cuts,
            before_start,
            capture,
            auto_zoom: self.auto_apply_zoom_on_stop && settings.auto_zoom,
            zoom: self.zoom_cfg.style(),
            settings,
        })
    }

    pub fn render_instant_demo_mp4(&mut self) -> Result<(PathBuf, u64, String)> {
        let ts = chrono::Local::now().format("%Y%m%d_%H%M%S");
        std::fs::create_dir_all(&self.output_dir)?;
        let out_path = self.output_dir.join(format!("hypergsr_showcase_{ts}.mp4"));
        let res = export_showcase_recording(
            &out_path,
            1280,
            720,
            60,
            5,
            self.encoder_backend,
            &self.zoom_cfg,
            &self.cursor_cfg,
            &self.style_cfg,
        )?;
        self.last_saved_file = Some(res.0.display().to_string());
        self.cursor_tracker
            .push_keystroke("Exported 60fps Showcase MP4", self.now_ms());
        Ok(res)
    }

    pub fn snapshot(&self) -> TelemetrySnapshot {
        let (recorded_frames, active_encoder) = match &self.encoder_session {
            Some(s) => (s.frames_written, s.active_backend.clone()),
            None => (0, self.encoder_backend.short_badge().to_string()),
        };
        TelemetrySnapshot {
            is_recording: self.is_recording(),
            capture_paused: self.capture_paused.clone(),
            recording_elapsed_sec: self.recording_elapsed_sec(),
            recorded_frames,
            active_encoder,
            last_saved_file: self.last_saved_file.clone(),
            cursor: self.last_cursor,
            viewport: self.last_viewport,
            active_keystrokes: self.cursor_tracker.active_keystrokes().to_vec(),
            keyframes: self.zoom_engine.keyframes.clone(),
            zoom_cfg: self.zoom_cfg.clone(),
            cursor_cfg: self.cursor_cfg.clone(),
            style_cfg: self.style_cfg.clone(),
            rss_memory_mb: Self::read_rss_mb(),
        }
    }
}

/// A stopped recording waiting to be finalized and rendered.
pub struct StopJob {
    /// Earlier parts of a recording whose screen share broke.
    parts: Vec<FinishedCapture>,
    session: Option<ActiveEncoderSession>,
    /// Cuts of the running part.
    live_cuts: Vec<(f64, f64)>,
    /// Stopped before the end of the countdown: nothing was recorded yet.
    before_start: bool,
    webcam: Option<crate::webcam::WebcamRecorder>,
    /// Layout changes by CLOCK_MONOTONIC time.
    scenes: Vec<(f64, CameraLayout)>,
    retakes: Vec<(f64, Option<f64>)>,
    marks: Vec<(f64, String)>,
    /// Stays on the disk until the video is saved.
    journal: Option<Journal>,
    /// Still hearing out the last line.
    ears: Option<crate::listen::Listener>,
    live: Arc<Live>,
    /// Where the whole recording's capture goes.
    capture: PathBuf,
    auto_zoom: bool,
    zoom: crate::zoom_plan::Style,
    settings: RecorderSettings,
}

impl StopJob {
    /// Finalizes the capture, applies zoom and background, and returns the
    /// video to show the user. A failed render falls back to the plain
    /// capture. If that fails too, or the disk is full, everything stays on
    /// the disk for [`recover`].
    pub fn complete(mut self, progress: &AtomicU32) -> Result<Finished> {
        let (before_start, journal) = (self.before_start, self.journal.take());
        let footage = self.end();
        if before_start {
            let error = footage.parts.iter().rev().find_map(|p| p.error.clone());
            footage.files().delete();
            Journal::done(journal);
            anyhow::bail!(Nothing(error.unwrap_or_else(|| "the recording stopped before the countdown ended".into())));
        }
        let (path, lacks) = footage.finish(journal, progress)?;
        if let Some(lacks) = &lacks {
            tell(News { title: format!("Saved {}", file_name(&path)), text: lacks.clone() });
        }
        Ok(Finished { path, recording: true, lacks })
    }

    /// Stops the capture and deletes everything it wrote (a recording
    /// cancelled before the end of its countdown).
    pub fn discard(mut self) {
        let journal = self.journal.take();
        self.ears = None;
        self.end().files().delete();
        Journal::done(journal);
    }

    /// Ends the capture, the camera, and the listener, all at once: each
    /// takes a moment, and the camera should be free again soon.
    fn end(self) -> Footage {
        let (session, webcam, ears) = (self.session, self.webcam, self.ears);
        let (screen, webcam, heard_all) = std::thread::scope(|s| {
            let screen = s.spawn(move || session.map(ActiveEncoderSession::finish_capture));
            let camera = s.spawn(move || webcam.and_then(|cam| cam.finish()));
            // The last line may still be on its way through the transcriber.
            let heard_all = ears.is_some_and(|ears| ears.finish(Duration::from_secs(8)));
            let screen = screen.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            (screen, camera.join().ok().flatten(), heard_all)
        });
        let mut parts = self.parts;
        parts.extend(screen.map(|live| FinishedCapture { cuts: self.live_cuts, ..live }));
        Footage {
            parts,
            webcam,
            scenes: self.scenes,
            retakes: self.retakes,
            marks: self.marks,
            said: heard_all.then(|| self.live.said()),
            repeats: self.live.repeats(),
            capture: self.capture,
            auto_zoom: self.auto_zoom,
            zoom: self.zoom,
            settings: self.settings,
        }
    }
}

/// There is nothing to make a video of.
#[derive(Debug)]
struct Nothing(String);

impl std::fmt::Display for Nothing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Saving failed, and the footage stays on the disk for another try.
fn waiting(reason: &str) -> anyhow::Error {
    anyhow::anyhow!("{reason}. Nothing is lost: HyperGSR tries again when you start it the next time")
}

/// What people should know about a video, and the bar has no room for.
#[derive(Debug, Serialize, Deserialize)]
pub struct News {
    pub title: String,
    pub text: String,
}

/// Shows it as a notification, or prints it if this is no desktop program
/// (`--record-seconds`). From any thread.
fn tell(news: News) {
    glib::MainContext::default().invoke(move || match gio::Application::default() {
        Some(app) => {
            let note = gio::Notification::new(&news.title);
            note.set_body(Some(&news.text));
            app.send_notification(Some(&news.title), &note);
        }
        None => eprintln!("⚠ {}: {}", news.title, news.text),
    });
}

/// Why there is no video.
enum Unsaved {
    Nothing(String),
    /// Nothing for a video, but somebody may still want what there is.
    Remains(String),
    /// Saving it failed.
    Failed(anyhow::Error),
}

/// A video that was made of a recording.
struct Saved {
    video: PathBuf,
    /// Why it is not what was asked for.
    lacks: Option<String>,
    /// The original is kept for the editor.
    original_kept: bool,
}

impl From<anyhow::Error> for Unsaved {
    fn from(err: anyhow::Error) -> Self {
        Unsaved::Failed(err)
    }
}

/// A recording that has ended, with all it takes to make its video.
struct Footage {
    parts: Vec<FinishedCapture>,
    /// The camera's file, and when its first picture was taken.
    webcam: Option<(PathBuf, f64)>,
    /// These three are by CLOCK_MONOTONIC time.
    scenes: Vec<(f64, CameraLayout)>,
    retakes: Vec<(f64, Option<f64>)>,
    marks: Vec<(f64, String)>,
    /// All that was said, if every line of it was transcribed.
    said: Option<Vec<crate::listen::Said>>,
    /// What to drop because it was said again.
    repeats: Vec<Span>,
    /// Where the whole recording's capture was to go; the other files are
    /// named after it.
    capture: PathBuf,
    auto_zoom: bool,
    zoom: crate::zoom_plan::Style,
    settings: RecorderSettings,
}

impl Footage {
    fn files(&self) -> Files {
        Files {
            captures: self.parts.iter().map(|p| p.path.clone()).collect(),
            joined: named(&self.capture, "joined"),
            webcam: webcam_path(&self.capture),
        }
    }

    /// Makes the video, and clears up once it is safe. What cannot be saved
    /// now stays on the disk with its journal; see [`recover`]. Returns the
    /// video, and what it lacks if anything went wrong.
    fn finish(self, journal: Option<Journal>, progress: &AtomicU32) -> Result<(PathBuf, Option<String>)> {
        let files = self.files();
        crate::project::make_room(&self.capture, files.need());
        let result = match self.save(&files, progress) {
            Ok(Saved { video, lacks, original_kept }) => {
                let lacks = match lacks {
                    // What this video lacks must not be lost.
                    Some(lacks) if !original_kept => Some(format!("{lacks}. {}", files.hand_over())),
                    lacks => {
                        if !original_kept {
                            // A power cut now must not cost both.
                            let _ = std::fs::File::open(&video).and_then(|video| video.sync_all());
                        }
                        files.delete();
                        lacks
                    }
                };
                Ok((video, lacks))
            }
            Err(Unsaved::Nothing(reason)) => {
                files.delete();
                Err(anyhow::anyhow!(Nothing(reason)))
            }
            Err(Unsaved::Remains(reason)) => {
                let reason = if files.fit() { reason } else { files.full() };
                Err(anyhow::anyhow!("{reason}. {}", files.hand_over()))
            }
            Err(Unsaved::Failed(err)) => {
                eprintln!("[HyperGSR] could not save the recording: {err:#}");
                let fits = files.fit();
                let reason = if fits { format!("{err:#}") } else { files.full() };
                if let Some(journal) = journal {
                    if !fits {
                        journal.no_room();
                    }
                    return Err(waiting(&reason));
                }
                Err(anyhow::anyhow!("{reason}. {}", files.hand_over()))
            }
        };
        Journal::done(journal);
        result
    }

    fn save(self, files: &Files, progress: &AtomicU32) -> Result<Saved, Unsaved> {
        let output = final_path(&self.capture);
        let error = self.parts.iter().rev().find_map(|p| p.error.clone());
        let mut parts = self.parts;
        if !parts.is_empty() && !parts.iter().any(|p| p.path.exists()) {
            // A drive that was pulled out has everything up to then.
            return Err(Unsaved::Failed(anyhow::anyhow!("{} is not there any more", files.folder().display())));
        }
        // The power went in the middle of a write: FFmpeg opens no such file.
        for part in &parts {
            let _ = crate::ffmpeg::drop_torn_end(&part.path);
        }
        // A capture that ended at once has no picture, only the file's header.
        parts.retain(|p| match std::fs::metadata(&p.path).map_or(0, |m| m.len()) {
            0 => false,
            size => size > 64 << 10 || crate::ffmpeg::probe_video(&p.path).is_ok(),
        });
        if parts.is_empty() {
            let reason = error.unwrap_or_else(|| "nothing was recorded".to_string());
            return Err(if self.webcam.is_some() { Unsaved::Remains(reason) } else { Unsaved::Nothing(reason) });
        }
        if let Some(err) = &error {
            eprintln!("[HyperGSR] capture ended with an error: {err}; keeping what was recorded");
        }
        let damaged = set_aside_damaged(&mut parts);
        let unreadable = unreadable_sec(&parts);
        let done = join_parts(parts, &files.joined, self.settings.active_region())?;
        let webcam = self.webcam.filter(|_| !done.clock.is_empty()).map(|(path, start)| {
            let scenes = self.scenes.iter().map(|&(at, l)| (crate::webcam::video_time(&done.clock, at), l)).collect();
            crate::webcam::WebcamClip {
                path,
                start,
                clock: done.clock.clone(),
                corner: self.settings.webcam,
                size: self.settings.webcam_size,
                scenes: crate::scene::normalized(scenes),
                mirror: self.settings.webcam_mirror,
                blur: self.settings.room_blur,
                follow: self.settings.follow_face,
            }
        });
        // It takes a moment, and what comes next leaves the processor time for it.
        webcam.iter().for_each(crate::backdrop::get_to_know);
        let capture = done.path;
        save_telemetry(&output, &done.zoom_events);

        // Moments of the take, before its clock is lost.
        let timeline = edit::Timeline::new(&done.cuts);
        let take = |at: f64| timeline.take(crate::webcam::video_time(&done.clock, at));
        let retakes: Vec<Retake> =
            self.retakes.iter().map(|&(at, from)| Retake { at: take(at), from: from.map(take) }).collect();
        let marks: Vec<(f64, String)> = self.marks.into_iter().map(|(at, label)| (take(at), label)).collect();
        let phrase = |s: crate::listen::Said| Phrase { from: s.from, to: s.to, text: s.text, words: s.words };
        let transcript = self.said.map(|said| said_in_take(said.into_iter().map(phrase), take));
        let to = |at: f64| if at.is_finite() { take(at) } else { at };
        let repeats: Vec<Span> = self.repeats.into_iter().map(|(a, b)| (take(a), to(b))).collect();
        // All of these need to hear where the words are.
        let hears = self.settings.audio.records_microphone();
        let pace = if hears { self.settings.cut_pauses } else { Pace::Off };
        let hears = hears && !(pace == Pace::Off && retakes.is_empty() && repeats.is_empty());
        let info = if hears || !done.cuts.is_empty() { Some(crate::ffmpeg::probe_video(&capture)?) } else { None };
        let video_sec = info.map_or(0.0, |i| (i.duration_sec - i.video_start_sec).max(0.0));
        let left = |cuts: &[Span]| studio_render::kept_ranges(cuts, video_sec).iter().map(|(a, b)| b - a).sum::<f64>();
        if info.is_some() && left(&done.cuts) < 0.1 {
            // Somebody may have forgotten to continue.
            return Err(if video_sec > f64::from(self.settings.countdown_sec) + 1.0 {
                Unsaved::Remains("the recording was paused all the time".to_string())
            } else {
                Unsaved::Nothing("the recording stopped before the countdown ended".to_string())
            });
        }
        let (mut dropped, mut edits) = (Vec::new(), Vec::new());
        if let Some(info) = info.filter(|_| hears) {
            let speech = edit::speech_in(&capture, info.video_start_sec, &timeline);
            dropped = speech::retake_cuts(&speech, &retakes);
            dropped.extend(speech::repeat_cuts(&speech, &repeats));
            dropped = edit::merged(dropped);
            edits = timeline.cuts(&edit::automatic(&speech, timeline.take(video_sec), &dropped, pace));
        }
        let mut cuts: Vec<Span> = done.cuts.iter().chain(&edits).copied().collect();
        if info.is_some() && left(&cuts) < 0.1 {
            // Everything was called again and nothing said since.
            (cuts, dropped, edits) = (done.cuts.clone(), Vec::new(), Vec::new());
        }

        let cursor = done.cursor.filter(|c| c.is_useful());
        // Live telemetry is screen-wide, so a window is only zoomed by its
        // own cursor track.
        let zoomable = self.settings.source != CaptureSource::Window || cursor.is_some();
        let auto_zoom = self.auto_zoom && zoomable;
        let job = RenderJob {
            capture: capture.clone(),
            output: output.clone(),
            events: done.zoom_events,
            auto_zoom,
            zoom: self.zoom,
            region: self.settings.active_region(),
            background: self.settings.background.clone(),
            quality: self.settings.quality,
            fps: self.settings.fps,
            // Screen-wide click positions mean nothing inside a window.
            click_ripples: self.settings.click_ripples
                && (self.settings.source != CaptureSource::Window || cursor.is_some()),
            cursor,
            cursor_scale: self.settings.cursor_scale,
            cuts,
            aspect: Default::default(),
            format: Default::default(),
            webcam,
            level_voice: self.settings.level_voice && self.settings.audio.records_microphone(),
            held: None,
        };
        let lacks = match studio_render::render(&job, progress) {
            Ok(rendered) => rendered.lacks,
            // With room on the disk again, all of it can be saved.
            Err(err) if !files.fit() => return Err(Unsaved::Failed(err)),
            Err(err) => {
                eprintln!("[HyperGSR] {err:#}; saving the recording without effects");
                let half = files.half_done();
                let plain = match info {
                    // Paused or counted-down footage must not reach the video.
                    Some(info) if !job.cuts.is_empty() => {
                        let kept = studio_render::on_frames(studio_render::kept_ranges(&job.cuts, video_sec), job.fps as f64);
                        crate::ffmpeg::cut_to_mp4(&capture, &half, &kept, info.video_start_sec)
                    }
                    _ => crate::ffmpeg::remux_to_mp4(&capture, &half, None),
                };
                if let Err(plain) = plain.and_then(|()| Ok(std::fs::rename(&half, &output)?)) {
                    let _ = std::fs::remove_file(&half);
                    return Err(Unsaved::Failed(err.context(plain)));
                }
                let missing = if job.webcam.is_some() { "the camera and the effects" } else { "effects" };
                Some(format!("Saved without {missing}, because: {err:#}"))
            }
        };
        let damaged = damaged.map(|files| format!("A part that cannot be read is missing. It is kept as {files}"));
        let unreadable = (unreadable > 0.0)
            .then(|| format!("{unreadable:.0} seconds are missing, because the recording cannot be read to its end"));
        // What can be read is not enough to edit it again.
        let whole = unreadable.is_none();
        let lacks = damaged.into_iter().chain(unreadable).chain(lacks).reduce(|a, b| format!("{a}. {b}"));
        // The capture stays editable for a while; see `project`.
        let original_kept = whole && crate::project::keep(&Project {
            job,
            zoomable,
            removed: Some(done.cuts),
            edits,
            dropped,
            pace,
            marks,
            transcript,
        });
        Ok(Saved { video: output, lacks, original_kept })
    }
}

/// Takes the parts that cannot be read out of a recording that has others, and
/// says under which names their files are kept.
fn set_aside_damaged(parts: &mut Vec<FinishedCapture>) -> Option<String> {
    if parts.len() < 2 {
        return None;
    }
    let fine: Vec<bool> = parts.iter().map(|p| crate::ffmpeg::probe_video(&p.path).is_ok()).collect();
    let mut kept_as = Vec::new();
    if fine.contains(&true) {
        let mut fine = fine.into_iter();
        parts.retain(|part| {
            let fine = fine.next() == Some(true);
            if !fine {
                let aside = shown(&named(&part.path, "damaged"));
                let moved = std::fs::rename(&part.path, &aside).is_ok();
                kept_as.push(file_name(if moved { &aside } else { &part.path }));
            }
            fine
        });
    }
    (!kept_as.is_empty()).then(|| kept_as.join(", "))
}

/// With less room than this on the disk, nothing is recorded or saved.
const MIN_ROOM: u64 = 200 << 20;
/// Why nothing starts while an area is still to be chosen.
pub const NO_AREA: &str = "choose an area first";

/// What a recording wrote besides its video.
struct Files {
    captures: Vec<PathBuf>,
    joined: PathBuf,
    webcam: PathBuf,
}

impl Files {
    fn folder(&self) -> &Path {
        self.joined.parent().unwrap_or(Path::new("."))
    }

    /// Room on the disk to make the video, which gets about as large as what
    /// it is made from.
    fn need(&self) -> u64 {
        let size = |f: &PathBuf| std::fs::metadata(f).map_or(0, |m| m.len());
        let screen: u64 = self.captures.iter().map(size).sum();
        let copies = if self.captures.len() > 1 { 2 } else { 1 };
        screen * copies + size(&self.webcam) + MIN_ROOM
    }

    fn fit(&self) -> bool {
        journal::free_space(self.folder()).is_none_or(|free| free >= self.need())
    }

    /// What to say if not.
    fn full(&self) -> String {
        format!("the disk is full: saving takes {} MB in {}", self.need() >> 20, self.folder().display())
    }

    /// Where a video is written until it is complete.
    fn half_done(&self) -> PathBuf {
        let name = file_name(&self.joined).replace(".joined.capture", ".rendering");
        self.joined.with_file_name(format!(".{}", name.trim_start_matches('.')))
    }

    fn delete(&self) {
        for capture in self.captures.iter().chain([&self.joined]) {
            delete_capture(capture);
            // Of a recorder that was killed while it joined them.
            let _ = std::fs::remove_file(named(capture, "fitted"));
        }
        let _ = std::fs::remove_file(&self.webcam);
    }

    /// Leaves the footage to the user, under names that say what it is, and
    /// tells where it is. Not named like a video: it still holds the
    /// countdown and the pauses.
    fn hand_over(&self) -> String {
        let mut names = Vec::new();
        for capture in &self.captures {
            if std::fs::metadata(capture).is_ok_and(|m| m.len() > 0) {
                let uncut = shown(&named(capture, "uncut"));
                let kept_at = if std::fs::rename(capture, &uncut).is_ok() { &uncut } else { capture };
                names.push(file_name(kept_at));
            } else {
                let _ = std::fs::remove_file(capture);
            }
            let _ = std::fs::remove_file(crate::cursor_track::track_path(capture));
        }
        delete_capture(&self.joined);
        if self.webcam.is_file() {
            let kept_at = shown(&self.webcam);
            let moved = std::fs::rename(&self.webcam, &kept_at).is_ok();
            names.push(file_name(if moved { &kept_at } else { &self.webcam }));
        }
        format!("What was recorded, with countdown and pauses, is in {}: {}", self.folder().display(), names.join(", "))
    }
}

/// Deletes a raw capture and the cursor beside it.
fn delete_capture(capture: &Path) {
    let _ = std::fs::remove_file(capture);
    let _ = std::fs::remove_file(crate::cursor_track::track_path(capture));
}

/// Saves the recordings in `folders` that never were: the recorder crashed,
/// the computer went down, or the disk was full. Tells `each` what became of
/// them; there is nothing to tell of one that was saved or thrown away.
pub fn finish_all(folders: &[PathBuf], mut each: impl FnMut(Result<News, News>)) {
    for found in folders.iter().flat_map(|f| journal::all_in(f)) {
        let Some(left) = journal::claim(&found, Duration::from_secs(60)) else { continue };
        let name = file_name(&final_path(&left.capture));
        let saved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| finish_one(left)))
            .unwrap_or_else(|_| Err(waiting("the recorder hit an internal error")));
        match saved {
            Ok((video, lacks)) => {
                let more = lacks.map(|l| format!(". {l}")).unwrap_or_default();
                let text = format!("It was interrupted, and is finished now{more}");
                each(Ok(News { title: format!("Saved {}", file_name(&video)), text }));
            }
            Err(err) if err.is::<Nothing>() => {}
            Err(err) => {
                let title = format!("{name} was interrupted, and is not saved");
                each(Err(News { title, text: format!("Reason: {err:#}") }));
            }
        }
    }
}

fn finish_one(left: journal::Unfinished) -> Result<(PathBuf, Option<String>)> {
    let footage = Footage {
        webcam: left.webcam.as_ref().and_then(|(path, started)| {
            Some((path.clone(), crate::webcam::first_picture(path, *started)?))
        }),
        parts: left.parts,
        scenes: left.scenes,
        retakes: left.retakes,
        marks: left.marks,
        said: None,
        repeats: Vec::new(),
        capture: left.capture,
        auto_zoom: left.auto_zoom,
        zoom: left.zoom,
        settings: left.settings,
    };
    let files = footage.files();
    let there = files.captures.iter().filter(|c| c.exists()).count();
    let complete = there == files.captures.len() && left.webcam.is_none_or(|(path, _)| path.exists());
    if there == 0 || (!complete && crate::ffmpeg::probe_video(&final_path(&footage.capture)).is_ok()) {
        // Taken away by somebody, or saved: only clearing up was left.
        if there > 0 {
            files.delete();
        }
        Journal::done(Some(left.journal));
        anyhow::bail!(Nothing("it was saved before, or its footage is gone".to_string()));
    }
    if left.hopeless {
        let handed = files.hand_over();
        Journal::done(Some(left.journal));
        anyhow::bail!("it could not be finished. {handed}");
    }
    // Waiting for room does not count as a try.
    crate::project::make_room(&footage.capture, files.need());
    if journal::free_space(files.folder()).is_some_and(|free| free < MIN_ROOM) {
        return Err(waiting(&files.full()));
    }
    left.journal.trying();
    footage.finish(Some(left.journal), &AtomicU32::new(0))
}

/// Has another process save what never was, with [`finish_all`]: one of the
/// recordings may be what crashed the recorder, and nobody should have to
/// wait for them before recording again.
pub fn recover(state: &SharedStudioState) {
    let state = state.clone();
    std::thread::spawn(move || {
        let folders = state.lock().folders();
        if folders.iter().all(|f| journal::all_in(f).is_empty()) {
            return;
        }
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap_or_else(|_| "hypergsr".into()));
        cmd.args(["--recover", "--json"]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped());
        unsafe {
            cmd.pre_exec(|| {
                libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                // Goes on by itself should this recorder end while it is held.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGCONT);
                Ok(())
            });
        }
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => return eprintln!("[HyperGSR] cannot finish interrupted recordings: {err}"),
        };
        let told = child.stdout.take();
        let telling = std::thread::spawn(move || {
            for line in told.into_iter().flat_map(|out| BufReader::new(out).lines()).map_while(Result::ok) {
                if let Ok(news) = serde_json::from_str(&line) {
                    tell(news);
                }
            }
        });
        // It is held while the recorder needs the computer for itself.
        let mut held = false;
        while let Ok(None) = child.try_wait() {
            let busy = {
                let g = state.lock();
                g.is_recording() || g.saving.load(Ordering::Relaxed)
            };
            if busy != held {
                unsafe { libc::kill(child.id() as i32, if busy { libc::SIGSTOP } else { libc::SIGCONT }) };
                held = busy;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = telling.join();
    });
}

/// Suffix of the raw capture next to where the final MP4 will go.
const CAPTURE_SUFFIX: &str = ".capture.mp4";

/// Creates the raw capture file of a recording started at `stamp`, so that
/// two recordings in one second do not share files; FFmpeg may not create it
/// for a while. It is hidden, and so is all that is named after it: a file
/// manager would make previews of files that still grow and are soon deleted,
/// and COSMIC's never ends when they are.
fn claim_capture_path(dir: &Path, stamp: &str) -> Result<PathBuf> {
    let _ = std::fs::create_dir_all(dir);
    let mut n = 1;
    loop {
        let suffix = if n == 1 { String::new() } else { format!("-{n}") };
        let path = dir.join(format!(".HyperGSR_{stamp}{suffix}{CAPTURE_SUFFIX}"));
        n += 1;
        if final_path(&path).exists() {
            continue;
        }
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => anyhow::bail!("cannot save to {} ({err}); choose another folder", dir.display()),
        }
    }
}

/// `HyperGSR_<time>.capture.mp4` records its second part to
/// `HyperGSR_<time>.part2.capture.mp4`.
fn part_path(capture: &Path, n: usize) -> PathBuf {
    named(capture, &format!("part{n}"))
}

/// The name under which a hidden working file is left to the user.
fn shown(path: &Path) -> PathBuf {
    let name = file_name(path);
    path.with_file_name(name.strip_prefix('.').unwrap_or(&name))
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// `HyperGSR_<time>.capture.mp4` becomes `HyperGSR_<time>.<what>.capture.mp4`.
fn named(capture: &Path, what: &str) -> PathBuf {
    let name = file_name(capture);
    let stem = name.strip_suffix(CAPTURE_SUFFIX).unwrap_or(&name);
    capture.with_file_name(format!("{stem}.{what}{CAPTURE_SUFFIX}"))
}

/// Where a part sits in the joined video: the file time its first frame
/// has, and the file time it is kept up to.
#[derive(Clone, Copy)]
struct PartSpan {
    video_start: f64,
    kept: f64,
}

/// For each part, how far its telemetry (timed from its own first frame)
/// moves on the joined video's timeline, which is timed from the first
/// part's first frame, and the last of its own time that was kept.
fn part_shifts(spans: &[PartSpan]) -> Vec<(f64, f64)> {
    let base = spans.first().map_or(0.0, |s| s.video_start);
    let mut offset = 0.0f64;
    spans
        .iter()
        .map(|span| {
            let shift = offset + span.video_start - base;
            offset += span.kept;
            (shift, (span.kept - span.video_start).max(0.0))
        })
        .collect()
}

/// Moves each part's telemetry onto the joined video's timeline.
fn merge_part_events(parts: &[(PartSpan, Vec<RecordedZoomEvent>)]) -> Vec<RecordedZoomEvent> {
    let spans: Vec<PartSpan> = parts.iter().map(|(s, _)| *s).collect();
    let mut merged = Vec::new();
    for ((shift, last), (_, events)) in part_shifts(&spans).into_iter().zip(parts) {
        merged.extend(
            events
                .iter()
                .filter(|e| f64::from(e.timestamp_sec) <= last)
                .map(|e| RecordedZoomEvent {
                    timestamp_sec: (shift + f64::from(e.timestamp_sec)) as f32,
                    ..*e
                }),
        );
    }
    merged
}

/// The parts' files, all with pictures of one size: a window or a screen chosen
/// after an interruption can have another one. The size most of the recording
/// has stays. FFmpeg would begin its count of the frames anew where the size
/// changes, and everything after it would come too late.
fn fit_parts(
    parts: &mut [FinishedCapture],
    region: Option<Region>,
) -> Result<Vec<(PathBuf, crate::ffmpeg::VideoInfo)>> {
    let probed = |path: PathBuf| crate::ffmpeg::probe_video(&path).map(|info| (path, info));
    let mut files = parts.iter().map(|p| probed(p.path.clone())).collect::<Result<Vec<_>>>()?;
    let size = |i: usize, files: &[(PathBuf, crate::ffmpeg::VideoInfo)]| (files[i].1.width, files[i].1.height);
    let seconds = |i: usize| -> f64 {
        (0..parts.len())
            .filter(|&j| size(j, &files) == size(i, &files))
            .map(|j| parts[j].keep_sec.unwrap_or(files[j].1.duration_sec))
            .sum()
    };
    let Some(model) = (0..parts.len()).rev().max_by(|&a, &b| seconds(a).total_cmp(&seconds(b))) else {
        return Ok(files);
    };
    let frame = size(model, &files);
    let whole = Region { x: 0.0, y: 0.0, w: 1.0, h: 1.0 };
    let area = region.unwrap_or(whole);
    // The stream that a part's cursor is measured in.
    let stream = |part: &FinishedCapture, (w, h): (usize, usize)| {
        let stated = part.cursor.as_ref().and_then(|c| c.stream_size).map(|(w, h)| (w as f32, h as f32));
        stated.unwrap_or((w as f32 / area.w, h as f32 / area.h))
    };
    let model_stream = stream(&parts[model], frame);
    for (i, part) in parts.iter_mut().enumerate() {
        let from = size(i, &files);
        if from == frame {
            continue;
        }
        let fit = crate::ffmpeg::Fit::new(from, frame);
        let path = named(&part.path, "fitted");
        crate::ffmpeg::refit(&part.path, &path, &fit)?;
        files[i] = probed(path)?;
        let (corner, model_corner) = (area.corner(stream(part, from)), area.corner(model_stream));
        if let Some(track) = &mut part.cursor {
            track.stream_size = Some((model_stream.0 as u32, model_stream.1 as u32));
            for s in &mut track.samples {
                let at = ((s.x - corner.0) / from.0 as f32, (s.y - corner.1) / from.1 as f32);
                let (x, y) = fit.point(at);
                (s.x, s.y) = (x * frame.0 as f32 + model_corner.0, y * frame.1 as f32 + model_corner.1);
            }
        }
        let on_screen = |x: f32, y: f32| {
            let (x, y) = fit.point(area.map_point(x, y));
            area.unmap_point(x, y)
        };
        for e in &mut part.zoom_events {
            (e.cursor_x, e.cursor_y) = on_screen(e.cursor_x, e.cursor_y);
            (e.center_x, e.center_y) = on_screen(e.center_x, e.center_y);
        }
    }
    Ok(files)
}

/// Turns the recording's parts into one capture, written to `joined` if it
/// takes more than one. What a part has after its screen share broke off is
/// left out like a pause. The parts stay as they are.
fn join_parts(mut parts: Vec<FinishedCapture>, joined: &Path, region: Option<Region>) -> Result<FinishedCapture> {
    for part in &mut parts {
        part.cuts.extend(part.keep_sec.map(|end| (end, f64::INFINITY)));
    }
    if parts.len() == 1 {
        return Ok(FinishedCapture { keep_sec: None, ..parts.remove(0) });
    }
    let fitted = fit_parts(&mut parts, region)?;
    let mut spans = Vec::with_capacity(parts.len());
    let mut segments = Vec::with_capacity(parts.len());
    for (part, (path, info)) in parts.iter().zip(fitted) {
        // After a night asleep it can have silence for long. FFmpeg ends it at
        // the first picture or sound past the end, and in the file the sound
        // comes up to two seconds behind the picture.
        let end = part.keep_sec.map(|k| (info.video_start_sec + k + 5.0).min(info.duration_sec));
        spans.push(PartSpan {
            video_start: info.video_start_sec,
            kept: end.unwrap_or(info.duration_sec),
        });
        segments.push(crate::ffmpeg::Segment { path, end_sec: end });
    }
    let written = crate::ffmpeg::concat_segments(&segments, joined);
    for part in &parts {
        let _ = std::fs::remove_file(named(&part.path, "fitted"));
    }
    written?;
    let mut cursor: Option<crate::cursor_track::CursorTrack> = None;
    let mut cuts = Vec::new();
    let mut clock = Vec::new();
    for ((shift, last), part) in part_shifts(&spans).into_iter().zip(parts.iter_mut()) {
        if let Some(track) = part.cursor.take() {
            cursor.get_or_insert_with(Default::default).append_shifted(track, shift, last);
        }
        cuts.extend(shift_cuts(&part.cuts, shift, last));
        clock.extend(part.clock.iter().map(|s| crate::webcam::ClockSpan {
            shift: shift + s.shift,
            zero: s.zero,
            last: s.last.min(last),
        }));
    }
    let error = parts.iter().rev().find_map(|p| p.error.clone());
    let events: Vec<_> = spans.into_iter().zip(parts.into_iter().map(|p| p.zoom_events)).collect();
    Ok(FinishedCapture {
        path: joined.to_path_buf(),
        zoom_events: merge_part_events(&events),
        error,
        keep_sec: None,
        recorded_sec: None,
        cursor,
        cuts,
        clock,
    })
}

/// Seconds that were recorded but cannot be read: more than a crash costs, or
/// the last pictures on their way through the encoder.
fn unreadable_sec(parts: &[FinishedCapture]) -> f64 {
    let missing = |part: &FinishedCapture| {
        let info = crate::ffmpeg::probe_video(&part.path).ok()?;
        Some(part.recorded_sec? - (info.duration_sec - info.video_start_sec))
    };
    parts.iter().filter_map(missing).filter(|&sec| sec > 5.0).sum()
}

/// What was said, by the time `take` gives, without what was said in a pause.
pub fn said_in_take(said: impl IntoIterator<Item = Phrase>, take: impl Fn(f64) -> f64) -> Vec<Phrase> {
    // Take time stands still in a pause.
    let kept = |w: &&Word| take(w.to + 0.02) - take(w.from - 0.02) > (w.to - w.from + 0.04) / 2.0;
    let phrase = |s: Phrase| {
        let words: Vec<Word> = s.words.iter().filter(kept).cloned().collect();
        let text = if words.len() == s.words.len() {
            s.text
        } else {
            words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ")
        };
        let gone = words.is_empty() && !s.words.is_empty();
        let words = words.into_iter().map(|w| Word { from: take(w.from), to: take(w.to), ..w }).collect();
        (!gone).then(|| Phrase { from: take(s.from), to: take(s.to), text, words })
    };
    said.into_iter().filter_map(phrase).filter(|p| p.to - p.from > 0.05).collect()
}

/// How much of the first `upto` seconds `cuts` leave out.
fn cut_total(cuts: &[(f64, f64)], upto: f64) -> f64 {
    cuts.iter().map(|&(a, b)| (b.min(upto) - a).max(0.0)).sum()
}

/// Moves a part's cuts onto the joined timeline, dropping what lies past
/// the part's kept end.
fn shift_cuts(cuts: &[(f64, f64)], shift: f64, last: f64) -> Vec<(f64, f64)> {
    cuts.iter()
        .filter(|(a, _)| *a < last)
        .map(|&(a, b)| (shift + a, shift + b.min(last)))
        .collect()
}

/// `HyperGSR_<time>.capture.mp4` records the webcam to
/// `HyperGSR_<time>.webcam.mkv`.
fn webcam_path(capture: &Path) -> PathBuf {
    let name = capture.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = name.strip_suffix(CAPTURE_SUFFIX).unwrap_or(&name);
    capture.with_file_name(format!("{stem}.webcam.mkv"))
}

/// `.HyperGSR_<time>.capture.mp4` becomes `HyperGSR_<time>.mp4`.
fn final_path(capture: &std::path::Path) -> PathBuf {
    let name = capture.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = name.strip_suffix(CAPTURE_SUFFIX).unwrap_or(&name);
    shown(&capture.with_file_name(format!("{}.mp4", stem.trim_end_matches(".mp4"))))
}

/// Keeps the cursor telemetry of recent recordings for debugging and re-renders.
fn save_telemetry(output: &Path, events: &[RecordedZoomEvent]) {
    let dir = crate::bundled::cache_dir().join("telemetry");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let name = output
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "recording".to_string());
    if let Ok(json) = serde_json::to_string(events) {
        let _ = std::fs::write(dir.join(format!("{name}.json")), json);
    }
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .map(|d| d.filter_map(|e| e.ok()).collect())
        .unwrap_or_default();
    if files.len() > 20 {
        files.sort_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
        for old in &files[..files.len() - 20] {
            let _ = std::fs::remove_file(old.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(t: f32) -> RecordedZoomEvent {
        RecordedZoomEvent {
            timestamp_sec: t,
            center_x: 0.5,
            center_y: 0.5,
            zoom: 1.0,
            cursor_x: 0.5,
            cursor_y: 0.5,
            clicked: false,
            manual_lock: false,
            off_capture: false,
            on_recorder: false,
        }
    }

    #[test]
    fn parts_are_named_after_the_capture() {
        let p = std::path::Path::new("/v/HyperGSR_2026-10-25_12-31-38.capture.mp4");
        assert_eq!(
            part_path(p, 2),
            PathBuf::from("/v/HyperGSR_2026-10-25_12-31-38.part2.capture.mp4")
        );
    }

    #[test]
    fn part_telemetry_follows_the_joined_timeline() {
        let parts = vec![
            // Audio started 0.2 s before the first frame; frozen after 64.9 s.
            (PartSpan { video_start: 0.2, kept: 65.1 }, vec![event(0.0), event(64.0), event(70.0)]),
            (PartSpan { video_start: 0.1, kept: 10.0 }, vec![event(0.0), event(5.0)]),
        ];
        let times: Vec<f32> = merge_part_events(&parts).iter().map(|e| e.timestamp_sec).collect();
        let expected = [0.0, 64.0, 65.0, 70.0];
        assert_eq!(times.len(), expected.len());
        for (t, want) in times.iter().zip(expected) {
            assert!((t - want).abs() < 1e-3, "{times:?}");
        }
    }

    #[test]
    fn a_part_of_another_size_is_fitted_with_all_that_belongs_to_it() {
        let dir = std::env::temp_dir().join(format!("hypergsr-fit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = |name: &str, size: &str, sec: u32| {
            let path = dir.join(format!("{name}.capture.mp4"));
            let made = std::process::Command::new("ffmpeg")
                .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i"])
                .arg(format!("color=white:size={size}:rate=30:duration={sec}"))
                .args(["-pix_fmt", "yuv420p"])
                .arg(&path)
                .status();
            assert!(made.unwrap().success());
            path
        };
        // Half of the screen is recorded, from its middle on. The second screen
        // is as high as wide.
        let region = Some(Region { x: 0.5, y: 0.0, w: 0.5, h: 1.0 });
        let track = |w: u32, h: u32, x: f32, y: f32| crate::cursor_track::CursorTrack {
            stream_size: Some((w, h)),
            shapes: Vec::new(),
            samples: vec![crate::cursor_track::Sample { t: 0.5, x, y, shape: 0 }],
        };
        let finished = |path: PathBuf, cursor| FinishedCapture {
            path,
            zoom_events: vec![RecordedZoomEvent { cursor_x: 1.0, cursor_y: 0.5, ..Default::default() }],
            error: None,
            keep_sec: None,
            recorded_sec: None,
            cursor: Some(cursor),
            cuts: Vec::new(),
            clock: Vec::new(),
        };
        let mut parts = vec![
            finished(part("a", "160x320", 1), track(320, 320, 160.0, 320.0)),
            finished(part("b", "640x360", 3), track(1280, 360, 640.0, 0.0)),
        ];
        let files = fit_parts(&mut parts, region).unwrap();
        assert_eq!(files[0].0, dir.join("a.fitted.capture.mp4"));
        assert_eq!((files[0].1.width, files[0].1.height), (640, 360));
        assert!((files[0].1.duration_sec - 1.0).abs() < 0.05);
        // 180 wide, with 230 to the left; its bottom left corner is still the
        // cursor's, and the right edge the click's.
        let cursor = parts[0].cursor.as_ref().unwrap();
        assert_eq!(cursor.stream_size, Some((1280, 360)));
        assert_eq!((cursor.samples[0].x, cursor.samples[0].y), (640.0 + 230.0, 360.0));
        let click = parts[0].zoom_events[0];
        assert!((click.cursor_x - (0.5 + 0.5 * 410.0 / 640.0)).abs() < 1e-4 && click.cursor_y == 0.5, "{click:?}");
        // The size most of it has stays as it is.
        assert_eq!(files[1].0, dir.join("b.capture.mp4"));
        assert_eq!(parts[1].zoom_events[0].cursor_x, 1.0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_part_that_broke_off_keeps_its_sound_to_the_end() {
        let dir = std::env::temp_dir().join(format!("hypergsr-broke-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Written as the capture is: pictures and sound in turns of two
        // seconds. The helper went on for a while after the share was gone.
        let part = |name: &str, sec: f64, keep_sec: Option<f64>| {
            let path = dir.join(format!("{name}.capture.mp4"));
            let made = std::process::Command::new("ffmpeg")
                .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=60", "-f", "lavfi"])
                .args(["-i", "sine=frequency=440:sample_rate=48000", "-t", &sec.to_string(), "-g", "120"])
                .args(["-pix_fmt", "yuv420p", "-c:a", "aac", "-movflags", "+frag_keyframe+empty_moov+default_base_moof"])
                .arg(&path)
                .status();
            assert!(made.unwrap().success());
            FinishedCapture {
                path,
                zoom_events: Vec::new(),
                error: None,
                keep_sec,
                recorded_sec: Some(sec),
                cursor: None,
                cuts: Vec::new(),
                clock: Vec::new(),
            }
        };
        let joined = dir.join("joined.capture.mp4");
        // One alone stays as it is, the end is only left out of the video.
        let one = join_parts(vec![part("one", 9.0, Some(7.5))], &joined, None).unwrap();
        assert!(!joined.exists() && one.cuts == [(7.5, f64::INFINITY)] && one.keep_sec.is_none(), "{:?}", one.cuts);

        let two = join_parts(vec![part("a", 20.0, Some(7.5)), part("b", 4.0, None)], &joined, None).unwrap();
        let [(from, to)] = two.cuts[..] else { panic!("{:?}", two.cuts) };
        assert!((from - 7.5).abs() < 0.05 && (12.0..13.0).contains(&to), "{:?}", two.cuts);
        // No hole in the tone before or after what is left out.
        let heard = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-nostats", "-i"])
            .arg(&two.path)
            .args(["-af", &format!("aselect='not(between(t,{from},{to}))',asetpts=N/SR/TB,silencedetect=n=-40dB:d=0.05")])
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&heard.stderr).into_owned();
        assert!(!log.contains("silence_start"), "{log}");
        let left = crate::ffmpeg::probe_video(&two.path).unwrap().duration_sec - (to - from);
        assert!((left - 11.5).abs() < 0.1, "{left} s are left");

        // A disk that cannot read on is taken for the end of the file.
        let part = part("c", 20.0, None);
        assert_eq!(unreadable_sec(std::slice::from_ref(&part)), 0.0);
        let file = std::fs::OpenOptions::new().write(true).open(&part.path).unwrap();
        file.set_len(file.metadata().unwrap().len() / 2).unwrap();
        let missing = unreadable_sec(&[part]);
        assert!((8.0..13.0).contains(&missing), "{missing} s are missing");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn part_cuts_follow_the_joined_timeline() {
        let spans = [PartSpan { video_start: 0.2, kept: 65.1 }, PartSpan { video_start: 0.1, kept: 10.0 }];
        let shifts = part_shifts(&spans);
        // A countdown in the first part; a pause left open in the second.
        assert_eq!(shift_cuts(&[(0.0, 3.0)], shifts[0].0, shifts[0].1), vec![(0.0, 3.0)]);
        let (shift, last) = shifts[1];
        let cut = shift_cuts(&[(4.0, f64::INFINITY), (20.0, 30.0)], shift, last);
        assert_eq!(cut.len(), 1);
        assert!((cut[0].0 - 69.0).abs() < 1e-9 && (cut[0].1 - 74.9).abs() < 1e-9, "{cut:?}");
    }

    #[test]
    fn live_time_and_saved_time_agree() {
        // Two parts, five hours in all, whose sound began a little before the
        // picture; a countdown, pauses, and one that was still open.
        let spans = [PartSpan { video_start: 0.2, kept: 65.1 }, PartSpan { video_start: 0.1, kept: 18_000.1 }];
        let cuts = [vec![(0.0, 3.0), (10.0, 12.5)], vec![(100.0, 160.0), (7200.0, 7300.5), (17_990.0, f64::INFINITY)]];
        let shifts = part_shifts(&spans);
        let joined: Vec<Span> =
            shifts.iter().zip(&cuts).flat_map(|(&(shift, last), cuts)| shift_cuts(cuts, shift, last)).collect();
        let timeline = edit::Timeline::new(&joined);
        let zero = [1000.0, 2000.0];
        let clock: Vec<_> = (0..2)
            .map(|i| crate::webcam::ClockSpan { shift: shifts[i].0, zero: zero[i], last: shifts[i].1 })
            .collect();
        let before = [0.0, shifts[0].1 - cut_total(&cuts[0], shifts[0].1)];
        for (part, t) in [(0, 5.0), (0, 11.0), (0, 60.0), (1, 1.0), (1, 130.0), (1, 9000.0), (1, 17_995.0)] {
            let live = before[part] + t - cut_total(&cuts[part], t);
            let saved = timeline.take(crate::webcam::video_time(&clock, zero[part] + t));
            // The sound before the second part's picture is not known live.
            assert!((saved - live - [0.0, 0.1][part]).abs() < 1e-6, "part {part}, {t} s: live {live}, saved {saved}");
        }
    }

    #[test]
    fn words_said_in_a_pause_are_not_in_the_transcript() {
        let timeline = edit::Timeline::new(&[(0.0, 3.0), (10.0, 20.0)]);
        let said = |text: &str, from: f64, sec: f64| {
            let word = |(i, w): (usize, &str)| Word {
                from: from + i as f64 * sec,
                to: from + (i as f64 + 1.0) * sec,
                text: w.to_string(),
            };
            let words: Vec<Word> = text.split(' ').enumerate().map(word).collect();
            let to = words.last().unwrap().to;
            Phrase { from, to, text: text.to_string(), words }
        };
        let all = [
            said("three two one", 0.0, 1.0),
            said("that is it now what was my password", 8.0, 0.5),
            said("only for me", 14.0, 0.5),
            said("and here we go again", 19.0, 0.5),
        ];
        let kept = said_in_take(all, |t| timeline.take(t));
        let texts: Vec<&str> = kept.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts, ["that is it now", "we go again"]);
        assert_eq!((kept[0].from, kept[0].to, kept[1].from), (5.0, 7.0, 7.0));
        assert!(kept.iter().flat_map(|p| &p.words).all(|w| w.to - w.from > 0.4), "{kept:?}");
    }

    #[test]
    fn a_capture_never_shares_a_name_or_waits_for_a_folder() {
        let dir = std::env::temp_dir().join(format!("hgsr-claim-{}", std::process::id()));
        let name = |p: PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(name(claim_capture_path(&dir, "now").unwrap()), ".HyperGSR_now.capture.mp4");
        assert_eq!(name(claim_capture_path(&dir, "now").unwrap()), ".HyperGSR_now-2.capture.mp4");
        std::fs::write(dir.join("HyperGSR_now-3.mp4"), "").unwrap();
        assert_eq!(name(claim_capture_path(&dir, "now").unwrap()), ".HyperGSR_now-4.capture.mp4");
        // A folder that cannot be made (a drive that is not there) is an error.
        let gone = dir.join("HyperGSR_now-3.mp4").join("folder");
        assert!(claim_capture_path(&gone, "now").unwrap_err().to_string().contains("choose another folder"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn capture_files_map_to_their_final_name() {
        let p = std::path::Path::new("/v/HyperGSR_2026-10-23_01-02-03.capture.mp4");
        assert_eq!(final_path(p), PathBuf::from("/v/HyperGSR_2026-10-23_01-02-03.mp4"));
        assert_eq!(final_path(std::path::Path::new("/v/a.mp4")), PathBuf::from("/v/a.mp4"));
        let hidden = std::path::Path::new("/v/.HyperGSR_2026-10-23_01-02-03.capture.mp4");
        assert_eq!(final_path(hidden), PathBuf::from("/v/HyperGSR_2026-10-23_01-02-03.mp4"));
    }

    /// Nothing a file manager could make a preview of appears while recording;
    /// footage that cannot be saved does.
    #[test]
    fn working_files_are_hidden_until_they_are_left_to_the_user() {
        let dir = std::env::temp_dir().join(format!("hgsr-hidden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let names = || {
            let mut all: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| file_name(&e.path())).collect();
            all.sort();
            all
        };
        let capture = claim_capture_path(&dir, "now").unwrap();
        let part = part_path(&capture, 2);
        let files = Files {
            captures: vec![capture.clone(), part.clone()],
            joined: named(&capture, "joined"),
            webcam: webcam_path(&capture),
        };
        let track = crate::cursor_track::track_path(&capture);
        for file in [&capture, &part, &files.joined, &files.webcam, &files.half_done(), &track] {
            std::fs::write(file, "x").unwrap();
        }
        let journal = Journal::create(&capture).unwrap();
        assert!(names().iter().all(|n| n.starts_with(".HyperGSR_now.")), "{:?}", names());
        assert_eq!(journal::all_in(&dir).len(), 1, "a crashed recording is found again");
        drop(journal);

        let _ = std::fs::remove_file(files.half_done());
        let told = files.hand_over();
        let seen: Vec<String> = names().into_iter().filter(|n| !n.starts_with('.')).collect();
        assert_eq!(seen, ["HyperGSR_now.part2.uncut.capture.mp4", "HyperGSR_now.uncut.capture.mp4", "HyperGSR_now.webcam.mkv"]);
        assert!(seen.iter().all(|n| told.contains(n.as_str())) && !told.contains(" .Hyper"), "{told}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
