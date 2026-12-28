//! Recorder settings chosen in the island, persisted as JSON in the config
//! directory so the next launch records the same way.

use crate::speech::Pace;
use crate::zoom_engine::{AutoZoomMode, ComboActionMode, ZoomComboBinding, ZoomConfig};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureSource {
    Screen,
    Window,
    /// A rectangle of a screen, chosen with the region overlay.
    Region,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioMode {
    Off,
    System,
    Microphone,
    Both,
}

impl AudioMode {
    pub fn records_system(self) -> bool {
        matches!(self, AudioMode::System | AudioMode::Both)
    }

    pub fn records_microphone(self) -> bool {
        matches!(self, AudioMode::Microphone | AudioMode::Both)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    /// Smaller files, still sharp text.
    Standard,
    /// Near-transparent quality for editing and presenting.
    High,
}

/// Where the webcam bubble goes, if anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Webcam {
    #[default]
    Off,
    Left,
    Right,
}

/// How much the room behind the speaker is blurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, PartialOrd, Ord)]
pub enum RoomBlur {
    #[default]
    Off,
    Soft,
    Strong,
}

/// How the camera and the screen share the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CameraLayout {
    /// A round bubble in a bottom corner.
    #[default]
    Bubble,
    /// A rounded 4:3 card in a bottom corner.
    Card,
    /// Side by side; screen above camera in square and vertical videos.
    Split,
    /// The camera fills the picture.
    Full,
    /// Only the screen.
    Hidden,
}

impl CameraLayout {
    pub const ALL: [CameraLayout; 5] =
        [CameraLayout::Bubble, CameraLayout::Card, CameraLayout::Split, CameraLayout::Full, CameraLayout::Hidden];

    /// Name shown to people.
    pub fn label(self) -> &'static str {
        match self {
            CameraLayout::Bubble => "Bubble",
            CameraLayout::Card => "Card",
            CameraLayout::Split => "Split",
            CameraLayout::Full => "Camera",
            CameraLayout::Hidden => "Screen",
        }
    }

    /// Name used in scripts and commands.
    pub fn name(self) -> &'static str {
        match self {
            CameraLayout::Bubble => "bubble",
            CameraLayout::Card => "card",
            CameraLayout::Split => "split",
            CameraLayout::Full => "camera",
            CameraLayout::Hidden => "screen",
        }
    }

    /// Reads a name from the command line or a `[cue]` in a script.
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "bubble" => CameraLayout::Bubble,
            "card" => CameraLayout::Card,
            "split" => CameraLayout::Split,
            "camera" | "face" | "full" => CameraLayout::Full,
            "screen" | "hidden" => CameraLayout::Hidden,
            _ => return None,
        })
    }
}

/// Whether AI agents on this computer may help with recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AgentAccess {
    Off,
    /// Each time the recorder runs, the first one has to be allowed.
    #[default]
    Ask,
    Always,
}

/// Shape of an exported video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Aspect {
    /// The recording's own shape.
    #[default]
    Original,
    Wide,
    Vertical,
    Square,
}

impl Aspect {
    /// Width to height, or `None` for the recording's own shape.
    pub fn ratio(self) -> Option<(usize, usize)> {
        match self {
            Aspect::Original => None,
            Aspect::Wide => Some((16, 9)),
            Aspect::Vertical => Some((9, 16)),
            Aspect::Square => Some((1, 1)),
        }
    }

    /// Output size for a `src`-sized recording: vertical and square videos
    /// keep the recording's short side, wide ones its long side. Sizes are
    /// even and within what hardware encoders accept.
    pub fn output_size(self, src: (usize, usize)) -> (usize, usize) {
        let Some((a, b)) = self.ratio() else { return src };
        let (short, long) = (src.0.min(src.1), src.0.max(src.1));
        let (w, h) = if a > b { (long, long * b / a) } else { (short, short * b / a) };
        let fit = (4096.0 / w.max(h) as f64).min(1.0);
        let even = |v: usize| (((v as f64 * fit) / 2.0).round() as usize * 2).max(16);
        (even(w), even(h))
    }
}

/// Container and codec of an exported video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ExportFormat {
    #[default]
    Mp4,
    /// VP9 and Opus, for the web.
    WebM,
    /// Silent, 15 frames per second, at most 960 pixels wide.
    Gif,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Mp4 => "mp4",
            ExportFormat::WebM => "webm",
            ExportFormat::Gif => "gif",
        }
    }
}

/// Normalized rectangle (0..1) of the captured monitor.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Region {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Region {
    /// Clamps the rectangle into the unit square; `None` when it is too small
    /// to record.
    pub fn normalized(self) -> Option<Region> {
        let x = self.x.clamp(0.0, 1.0);
        let y = self.y.clamp(0.0, 1.0);
        let w = self.w.min(1.0 - x);
        let h = self.h.min(1.0 - y);
        (w >= 0.02 && h >= 0.02).then_some(Region { x, y, w, h })
    }

    pub fn is_full(&self) -> bool {
        self.x <= 0.001 && self.y <= 0.001 && self.w >= 0.999 && self.h >= 0.999
    }

    /// FFmpeg crop filter for this region, rounded to even pixel sizes so
    /// 4:2:0 encoders accept it.
    pub fn crop_filter(&self) -> String {
        format!(
            "crop=w=trunc(iw*{w:.5}/2)*2:h=trunc(ih*{h:.5}/2)*2:x=trunc(iw*{x:.5}):y=trunc(ih*{y:.5})",
            w = self.w,
            h = self.h,
            x = self.x,
            y = self.y
        )
    }

    /// Maps a point normalized to the whole monitor into this region, where
    /// 0 to 1 is inside.
    pub fn map_point(&self, x: f32, y: f32) -> (f32, f32) {
        ((x - self.x) / self.w.max(1e-4), (y - self.y) / self.h.max(1e-4))
    }

    /// The other way round.
    pub fn unmap_point(&self, x: f32, y: f32) -> (f32, f32) {
        (self.x + x * self.w, self.y + y * self.h)
    }

    /// Its top left corner on a screen of `w`x`h` pixels, rounded the way
    /// [`Self::crop_filter`] does it.
    pub fn corner(&self, (w, h): (f32, f32)) -> (f32, f32) {
        ((w * self.x).trunc(), (h * self.y).trunc())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BackgroundKind {
    None,
    /// Index into `backgrounds::PRESETS`.
    Preset(usize),
    Image(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackgroundSettings {
    pub kind: BackgroundKind,
    /// Space around the recording, as a fraction of each side (0.0..0.2).
    pub padding: f32,
    /// Corner radius as a fraction of the recording's shorter side.
    pub radius: f32,
    pub shadow: bool,
}

impl Default for BackgroundSettings {
    fn default() -> Self {
        Self {
            kind: BackgroundKind::None,
            padding: 0.06,
            radius: 0.018,
            shadow: true,
        }
    }
}

impl BackgroundSettings {
    pub fn is_enabled(&self) -> bool {
        !matches!(self.kind, BackgroundKind::None)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecorderSettings {
    pub source: CaptureSource,
    pub region: Option<Region>,
    pub audio: AudioMode,
    pub fps: u32,
    pub quality: Quality,
    pub show_cursor: bool,
    /// Size of the studio-drawn cursor (1.0 is the desktop's own size).
    pub cursor_scale: f32,
    /// Show a ripple where you clicked.
    pub click_ripples: bool,
    /// Whether the video zooms at all.
    pub auto_zoom: bool,
    /// When it zooms in.
    pub zoom_mode: AutoZoomMode,
    /// How close it zooms in.
    pub zoom_depth: f32,
    /// How fast it gets there: the stiffness of the spring that moves the picture.
    pub zoom_speed: f32,
    /// What zooms in by hand, and for how long.
    pub zoom_combo: ZoomComboBinding,
    pub zoom_combo_action: ComboActionMode,
    pub background: BackgroundSettings,
    /// Where recordings are saved; `None` means `~/Videos`.
    pub save_dir: Option<PathBuf>,
    /// Seconds counted down once the screen share is running, left out of
    /// the video; 0 starts at once.
    pub countdown_sec: u32,
    /// The microphone, as the sound server calls it. The one the desktop is
    /// set to if this is `None` or it is not plugged in.
    pub mic: Option<String>,
    /// Filter background noise out of the microphone.
    pub clean_mic: bool,
    /// Record the webcam, and the side it sits on.
    pub webcam: Webcam,
    /// Which one, by its name, if there are several. The first one if this
    /// is `None` or it is not connected.
    pub webcam_name: Option<String>,
    /// Layout recordings start with.
    pub camera_layout: CameraLayout,
    /// Show the camera mirrored, the way you see yourself.
    pub webcam_mirror: bool,
    /// Blur the room behind the speaker.
    pub room_blur: RoomBlur,
    /// Keep the speaker's face in the right place of the camera's picture.
    pub follow_face: bool,
    /// Bring recordings with a microphone to an even, standard loudness.
    pub level_voice: bool,
    /// Shorten pauses when saving a recording with a microphone.
    pub cut_pauses: Pace,
    pub agent_access: AgentAccess,
    /// The teleprompter scrolls while you speak, not by the clock.
    pub prompter_follows: bool,
    /// Reading speed of the teleprompter, in words per minute.
    pub prompter_wpm: u32,
    /// Bubble diameter as a fraction of the video's shorter side.
    pub webcam_size: f32,
    /// Hide the island while recording, so it is not in the video.
    pub hide_while_recording: bool,
    /// Seconds an instant-replay clip keeps; 0 turns instant replay off.
    pub replay_sec: u32,
    /// The island in its light colors.
    pub light_theme: bool,
}

impl Default for RecorderSettings {
    fn default() -> Self {
        Self {
            source: CaptureSource::Screen,
            region: None,
            audio: AudioMode::System,
            fps: 60,
            quality: Quality::High,
            show_cursor: true,
            cursor_scale: 1.0,
            click_ripples: true,
            auto_zoom: true,
            zoom_mode: AutoZoomMode::SmartCursorFollow,
            zoom_depth: 2.0,
            zoom_speed: 60.0,
            zoom_combo: ZoomComboBinding::default(),
            zoom_combo_action: ComboActionMode::ToggleLock,
            background: BackgroundSettings::default(),
            save_dir: None,
            countdown_sec: 3,
            mic: None,
            clean_mic: true,
            webcam: Webcam::Off,
            webcam_name: None,
            camera_layout: CameraLayout::Bubble,
            webcam_mirror: true,
            room_blur: RoomBlur::Off,
            follow_face: true,
            level_voice: true,
            cut_pauses: Pace::Off,
            agent_access: AgentAccess::Ask,
            prompter_follows: true,
            prompter_wpm: 140,
            webcam_size: 0.24,
            hide_while_recording: false,
            replay_sec: 0,
            light_theme: false,
        }
    }
}

impl RecorderSettings {
    fn file() -> PathBuf {
        crate::bundled::config_dir().join("settings.json")
    }

    pub fn load() -> Self {
        let file = Self::file();
        let Ok(text) = std::fs::read(&file) else { return Self::default() };
        // A folder's name need not be valid text.
        Self::parse(&String::from_utf8_lossy(&text)).map(Self::sanitized).unwrap_or_else(|| {
            // The next change overwrites it.
            let _ = std::fs::copy(&file, file.with_extension("json.broken"));
            Self::default()
        })
    }

    /// Another version may have saved values that this one does not know.
    /// Only those go back to their defaults.
    fn parse(text: &str) -> Option<Self> {
        if let Ok(settings) = serde_json::from_str(text) {
            return Some(settings);
        }
        let saved: serde_json::Map<String, serde_json::Value> = serde_json::from_str(text).ok()?;
        let mut known = serde_json::Map::new();
        for (key, value) in saved {
            known.insert(key.clone(), value);
            if serde_json::from_value::<Self>(known.clone().into()).is_err() {
                known.remove(&key);
            }
        }
        serde_json::from_value(known.into()).ok()
    }

    pub fn save(&self) {
        let path = Self::file();
        let Ok(text) = serde_json::to_string_pretty(self) else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    fn sanitized(mut self) -> Self {
        self.fps = if self.fps <= 30 { 30 } else { 60 };
        self.countdown_sec = self.countdown_sec.min(10);
        self.replay_sec = self.replay_sec.min(600);
        self.webcam_size = if self.webcam_size.is_finite() { self.webcam_size.clamp(0.1, 0.4) } else { 0.24 };
        self.prompter_wpm = self.prompter_wpm.clamp(60, 260);
        self.cursor_scale = if self.cursor_scale.is_finite() { self.cursor_scale.clamp(1.0, 2.0) } else { 1.0 };
        self.zoom_depth = if self.zoom_depth.is_finite() { self.zoom_depth.clamp(1.1, 4.0) } else { 2.0 };
        self.zoom_speed = if self.zoom_speed.is_finite() { self.zoom_speed.clamp(20.0, 300.0) } else { 60.0 };
        // Keyframes are made in the web page and do not outlive it.
        if self.zoom_mode == AutoZoomMode::TimelineKeyframes {
            self.zoom_mode = AutoZoomMode::SmartCursorFollow;
        }
        self.region = self.region.and_then(Region::normalized);
        self.save_dir = self.save_dir.filter(|d| d.is_absolute());
        self.background.padding = self.background.padding.clamp(0.0, 0.2);
        self.background.radius = self.background.radius.clamp(0.0, 0.08);
        if let BackgroundKind::Preset(i) = self.background.kind {
            if i >= crate::backgrounds::PRESETS.len() {
                self.background.kind = BackgroundKind::Preset(0);
            }
        }
        self
    }

    /// Folder new recordings go to: ~/Videos while the chosen one is not
    /// there (a drive that is not mounted).
    pub fn recordings_dir(&self) -> PathBuf {
        self.save_dir
            .clone()
            .filter(|d| d.is_dir())
            .unwrap_or_else(|| crate::bundled::home_dir().join("Videos"))
    }

    /// How the zoom behaves, live and in the saved video.
    pub fn zoom_config(&self) -> ZoomConfig {
        ZoomConfig {
            enabled: self.auto_zoom,
            mode: self.zoom_mode,
            target_zoom: self.zoom_depth,
            spring_stiffness: self.zoom_speed,
            combo_binding: self.zoom_combo.clone(),
            combo_action: self.zoom_combo_action,
            ..Default::default()
        }
    }

    /// The region to crop, when the source is a region that is not the
    /// whole screen.
    pub fn active_region(&self) -> Option<Region> {
        match self.source {
            CaptureSource::Region => self.region.filter(|r| !r.is_full()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_unknown_value_does_not_reset_the_others() {
        let text = r#"{"fps": 30, "quality": "Imax", "countdown_sec": 7, "from_the_future": [1], "webcam": "Right",
            "save_dir": "/nowhere/videos"}"#;
        let settings = RecorderSettings::parse(text).unwrap().sanitized();
        assert_eq!((settings.fps, settings.countdown_sec, settings.webcam), (30, 7, Webcam::Right));
        assert_eq!(settings.quality, RecorderSettings::default().quality);
        // A drive that is not mounted now is still the choice for later.
        assert_eq!(settings.save_dir, Some(PathBuf::from("/nowhere/videos")));
        assert_eq!(settings.recordings_dir(), crate::bundled::home_dir().join("Videos"));
        assert!(RecorderSettings::parse("{\"fps\": 30, ").is_none());
    }

    #[test]
    fn region_is_clamped_and_rejects_slivers() {
        let r = Region { x: 0.9, y: -0.1, w: 0.5, h: 0.5 }.normalized().unwrap();
        assert_eq!(r.x, 0.9);
        assert_eq!(r.y, 0.0);
        assert!((r.w - 0.1).abs() < 1e-6);
        assert!(Region { x: 0.0, y: 0.0, w: 0.01, h: 0.5 }.normalized().is_none());
    }

    #[test]
    fn region_maps_monitor_points_inside() {
        let r = Region { x: 0.25, y: 0.5, w: 0.5, h: 0.25 };
        assert_eq!(r.map_point(0.5, 0.625), (0.5, 0.5));
        // Outside stays outside.
        assert_eq!(r.map_point(0.0, 1.0), (-0.5, 2.0));
    }

    #[test]
    fn export_shapes_keep_the_recordings_resolution() {
        assert_eq!(Aspect::Original.output_size((1366, 768)), (1366, 768));
        assert_eq!(Aspect::Vertical.output_size((1920, 1080)), (1080, 1920));
        assert_eq!(Aspect::Square.output_size((1920, 1080)), (1080, 1080));
        assert_eq!(Aspect::Wide.output_size((1920, 1080)), (1920, 1080));
        assert_eq!(Aspect::Wide.output_size((800, 1200)), (1200, 676));
        // 4K-wide screens stay within the H.264 hardware limit.
        let (w, h) = Aspect::Vertical.output_size((5120, 2880));
        assert!(w <= 4096 && h <= 4096 && w % 2 == 0 && h % 2 == 0, "{w}x{h}");
    }

    #[test]
    fn old_or_partial_settings_files_load_with_defaults() {
        let s: RecorderSettings = serde_json::from_str(r#"{"fps": 45}"#).unwrap();
        let s = s.sanitized();
        assert_eq!(s.fps, 60);
        assert_eq!(s.audio, AudioMode::System);
        assert!(!s.background.is_enabled());
        assert_eq!(s.zoom_config(), ZoomConfig::default());
        assert!(!s.light_theme);
    }

    #[test]
    fn zoom_choices_survive_a_restart() {
        let combo = ZoomComboBinding::Custom {
            ctrl: true,
            alt: false,
            shift: false,
            super_key: false,
            mouse_button: 3,
            keycode: 0,
            shake: false,
            label: "Ctrl + right click".to_string(),
        };
        let chosen = RecorderSettings {
            zoom_mode: AutoZoomMode::Manual,
            zoom_depth: 2.4,
            zoom_speed: 115.0,
            zoom_combo: combo,
            zoom_combo_action: ComboActionMode::HoldToZoom,
            light_theme: true,
            ..Default::default()
        };
        let text = serde_json::to_string_pretty(&chosen).unwrap();
        let again = serde_json::from_str::<RecorderSettings>(&text).unwrap().sanitized();
        assert_eq!(again, chosen);
        assert_eq!(again.zoom_config(), chosen.zoom_config());

        let odd: RecorderSettings = serde_json::from_str(r#"{"zoom_depth": 1e99, "zoom_speed": -3}"#).unwrap();
        let odd = odd.sanitized();
        assert_eq!((odd.zoom_depth, odd.zoom_speed), (2.0, 20.0));
    }
}
