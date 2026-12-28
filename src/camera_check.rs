//! The camera check: a live look at the camera and the microphone before
//! recording, with plain advice on light, frame rate, place, and level. The
//! picture looks as it will be saved, with the room blurred if that is
//! chosen, and shows the part of it that the chosen layout will keep.

use crate::backdrop::{self, LiveBackdrop};
use crate::framing::{self, Face};
use crate::gui::{draw_rounded_rect, set_active_segment};
use crate::net::Desk;
use crate::preview::to_bgrx;
use crate::scene::Stage;
use crate::settings::{CameraLayout, RecorderSettings, RoomBlur, Webcam};
use crate::state::SharedStudioState;
use crate::studio_panel::{segments, show_switch, update, ROOMS};
use crate::webcam::{self, Picture};
use gtk4::prelude::*;
use gtk4::{Align, Application, Box as GtkBox, Button, DrawingArea, Label, Orientation};
use parking_lot::Mutex;
use std::cell::Cell;
use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const W: usize = 640;
const H: usize = 360;
const MIC_RATE: usize = 16_000;
/// Samples per level reading (50 ms).
const MIC_BLOCK: usize = MIC_RATE / 20;

/// The preview's camera process: only one program can hold a camera.
static CAMERA: Mutex<Option<Child>> = Mutex::new(None);
/// What the open check window sees.
static SEEN: Mutex<std::sync::Weak<Shared>> = Mutex::new(std::sync::Weak::new());

/// Lets go of the camera so a recording can have it.
pub fn release() {
    if let Some(mut child) = CAMERA.lock().take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn holds_camera() -> bool {
    CAMERA.lock().is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Good,
    Fix,
}

/// How bright the picture is.
#[derive(Debug, Clone, Copy, Default)]
struct Light {
    /// Mean brightness (0..=255) of all of it, of the part where the face
    /// is, and of what is to both sides of that.
    mean: f32,
    face: f32,
    beside: f32,
    /// Share of blown-out pixels.
    blown: f32,
}

impl Light {
    /// Measures the luma of a [`W`] x [`H`] picture.
    fn of(luma: &[u8]) -> Self {
        // Sum and count: elsewhere, face, beside it.
        let mut parts = [(0.0f32, 0.0f32); 3];
        let mut blown = 0.0;
        for (y, row) in luma.chunks(W).enumerate().step_by(5) {
            for (x, &px) in row.iter().enumerate().skip(y % 7).step_by(7) {
                // From video range.
                let luma = (px as f32 - 16.0) * 1.164;
                // Someone sits in the middle, the eyes on the upper third.
                let part = match (x * 100 / W, y * 100 / H) {
                    (40..60, 20..60) => 1,
                    (0..25 | 75.., 0..60) => 2,
                    _ => 0,
                };
                parts[part].0 += luma;
                parts[part].1 += 1.0;
                blown += f32::from(u8::from(luma > 250.0));
            }
        }
        let (sum, n) = parts.iter().fold((0.0, 0.0), |a, p| (a.0 + p.0, a.1 + p.1));
        Self { mean: sum / n, face: parts[1].0 / parts[1].1, beside: parts[2].0 / parts[2].1, blown: blown / n }
    }
}

/// Advice on the picture from its light and the frame rate it really
/// arrives at.
fn picture_verdict(light: Light, fps: f32) -> (Verdict, String) {
    if light.mean < 55.0 {
        (Verdict::Fix, "Too dark. Put a lamp or a window in front of you".into())
    } else if light.face < 60.0 && light.beside > 2.0 * light.face {
        // The camera sets itself for the bright background.
        (Verdict::Fix, "Your face is dark. Put the light in front of you, not behind you".into())
    } else if light.blown > 0.12 {
        (Verdict::Fix, "Too bright in places. Turn away from the window, or dim the light".into())
    } else if fps < 24.0 {
        // Cameras lengthen the exposure in low light and drop frames for it.
        (Verdict::Fix, format!("Only {fps:.0} frames a second. More light on your face makes it smooth"))
    } else {
        (Verdict::Good, format!("Picture looks good, {fps:.0} frames a second"))
    }
}

/// Advice on the microphone from its recent levels in dBFS (one per 50 ms)
/// and its highest recent peak.
fn mic_verdict(levels: &[f32], peak: f32) -> (Verdict, String) {
    if levels.len() < 20 {
        return (Verdict::Good, "Listening… say your first line".into());
    }
    let mut sorted = levels.to_vec();
    sorted.sort_by(f32::total_cmp);
    let floor = sorted[sorted.len() / 10];
    let voice = sorted[sorted.len() * 9 / 10];
    if voice < -70.0 {
        (Verdict::Fix, "No sound at all. Is the microphone muted?".into())
    } else if peak > -1.0 {
        (Verdict::Fix, "Too loud, it distorts. Lower the input volume in your sound settings".into())
    } else if voice - floor < 8.0 && voice < -35.0 {
        (Verdict::Good, "Quiet room. Say your first line to check the level".into())
    } else if voice < -40.0 {
        (Verdict::Fix, "Your voice is very quiet. Raise the input volume or move closer".into())
    } else if voice - floor < 15.0 {
        (Verdict::Fix, "Noisy room. Turn off fans, or move closer to the microphone".into())
    } else {
        (Verdict::Good, "Voice level is good".into())
    }
}

/// Faces in one picture, and how sure each is.
type Faces = Vec<(Face, f32)>;

#[derive(Default)]
struct Shared {
    /// The newest picture as it will be saved, in BGRx.
    frame: Mutex<Option<Vec<u8>>>,
    light: Mutex<Light>,
    /// Pictures the camera has sent.
    frames: AtomicU64,
    /// How the picture is to look: mirrored, and the room blurred.
    look: Mutex<(bool, RoomBlur)>,
    /// The faces of the last seconds, each time with when it was.
    faces: Mutex<VecDeque<(f64, Faces)>>,
    levels: Mutex<VecDeque<(f32, f32)>>,
    closed: AtomicBool,
}

impl Shared {
    fn new(settings: &RecorderSettings) -> Self {
        Self { look: Mutex::new((settings.webcam_mirror, settings.room_blur)), ..Default::default() }
    }

    /// Paints a picture as it came from the camera.
    fn paint(&self, raw: &[u8], studio: &mut Studio) {
        *self.light.lock() = Light::of(&raw[..W * H]);
        let (mirror, blur) = *self.look.lock();
        let mut picture = webcam::prepare(raw, (W, H), mirror);
        let now = studio.opened.elapsed().as_secs_f64();
        let mut faces = self.faces.lock();
        if faces.back().is_none_or(|last| now - last.0 > LOOK_SEC) {
            faces.push_back((now, backdrop::faces(&picture, &mut studio.desk)));
            faces.retain(|f| now - f.0 < 10.0);
        }
        drop(faces);
        if studio.room.0 != blur {
            studio.room = (blur, LiveBackdrop::new(blur));
        }
        if let Some(room) = &mut studio.room.1 {
            room.blur(&mut picture);
        }
        *self.frame.lock() = Some(to_bgrx(&picture.px, W, H));
    }

    /// Where the speaker's face is held.
    fn face(&self) -> Option<Face> {
        let mut faces = self.faces.lock();
        framing::Path::new(faces.make_contiguous()).at(faces.back()?.0)
    }

    /// What the speaker could do better, if it was the same for a second.
    fn place(&self, follows: bool) -> Option<&'static str> {
        let faces = self.faces.lock();
        let mut last = faces.iter().rev().take(3).map(|f| framing::advice(&f.1, follows));
        let now = last.next()??;
        last.all(|a| a == Some(now)).then_some(now)
    }
}

/// How often the face is looked for, in seconds.
const LOOK_SEC: f64 = 0.3;

/// What painting the pictures needs.
struct Studio {
    opened: Instant,
    desk: Desk,
    room: (RoomBlur, Option<LiveBackdrop>),
}

fn start_camera(shared: &Arc<Shared>, chosen: Option<&str>) -> Result<(), String> {
    let device = webcam::device(chosen).ok_or("No camera found")?;
    release();
    let mut child = crate::ffmpeg::command()
        .args(["-loglevel", "error", "-fflags", "nobuffer"])
        .args(webcam::input_args(&device.path))
        .args(crate::ffmpeg::capabilities().passthrough_timing())
        .args(["-vf", &format!(
            "scale={W}:{H}:force_original_aspect_ratio=increase:out_range=tv:out_color_matrix=bt601,\
             crop={W}:{H},format=nv12"
        )])
        .args(["-f", "rawvideo", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Cannot open the camera: {e}"))?;
    let mut out = child.stdout.take().ok_or("Cannot read the camera")?;
    *CAMERA.lock() = Some(child);
    // Painted on another thread: on a slow computer some pictures are left
    // out there, and still all of the camera's are counted here.
    let (give, take) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
    let painter = shared.clone();
    std::thread::spawn(move || {
        let mut studio = Studio { opened: Instant::now(), desk: Desk::default(), room: Default::default() };
        for raw in take {
            painter.paint(&raw, &mut studio);
        }
    });
    let shared = shared.clone();
    std::thread::spawn(move || {
        let mut raw = vec![0u8; W * H * 3 / 2];
        while out.read_exact(&mut raw).is_ok() {
            shared.frames.fetch_add(1, Ordering::Relaxed);
            let _ = give.try_send(raw.clone());
        }
    });
    Ok(())
}

/// RMS and peak of 16-bit samples, in dBFS.
fn level(samples: &[u8]) -> (f32, f32) {
    let (mut sum, mut peak, mut n) = (0.0f64, 0.0f64, 0u32);
    for s in samples.as_chunks::<2>().0 {
        let v = i16::from_le_bytes(*s) as f64 / 32768.0;
        sum += v * v;
        peak = peak.max(v.abs());
        n += 1;
    }
    let db = |v: f64| (20.0 * v.max(1e-5).log10()) as f32;
    (db((sum / n.max(1) as f64).sqrt()), db(peak))
}

fn start_mic(shared: &Arc<Shared>) {
    let child = crate::ffmpeg::command()
        .args(["-loglevel", "error"])
        .args(crate::ffmpeg::mic_input())
        // Rumble and hum are taken out of the recording too.
        .args(["-af", "highpass=f=90", "-ac", "1", "-ar", &MIC_RATE.to_string(), "-f", "s16le", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return };
    let shared = shared.clone();
    std::thread::spawn(move || {
        if let Some(mut out) = child.stdout.take() {
            let mut buf = vec![0u8; MIC_BLOCK * 2];
            while !shared.closed.load(Ordering::Relaxed) && out.read_exact(&mut buf).is_ok() {
                let mut levels = shared.levels.lock();
                levels.push_back(level(&buf));
                // Six seconds: a sentence and the pause around it.
                while levels.len() > 120 {
                    levels.pop_front();
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    });
}

/// The camera's picture after `time` as it will be saved, as a JPEG, and
/// advice on it.
pub fn picture(time: Duration, settings: &RecorderSettings) -> Result<(Vec<u8>, String), String> {
    // The check window may be open and hold the camera.
    let open = SEEN.lock().upgrade().filter(|_| holds_camera());
    let ours = open.is_none();
    let shared = match open {
        Some(shared) => shared,
        None => {
            let shared = Arc::new(Shared::new(settings));
            start_camera(&shared, settings.webcam_name.as_deref())?;
            shared
        }
    };
    let opened = Instant::now();
    while shared.frames.load(Ordering::Relaxed) == 0 && opened.elapsed() < Duration::from_secs(6) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let (first, since) = (shared.frames.load(Ordering::Relaxed), Instant::now());
    std::thread::sleep(time);
    let fps = (shared.frames.load(Ordering::Relaxed) - first) as f32 / since.elapsed().as_secs_f32();
    // The check window takes each frame as it comes.
    let asked = Instant::now();
    let mut frame = shared.frame.lock().clone();
    while frame.is_none() && asked.elapsed() < Duration::from_secs(1) {
        std::thread::sleep(Duration::from_millis(2));
        frame = shared.frame.lock().clone();
    }
    if ours {
        release();
    }
    let frame = frame.ok_or("The camera gives no picture. Is another app using it?")?;
    let light = picture_verdict(*shared.light.lock(), fps).1;
    let advice = match shared.place(settings.follow_face) {
        Some(place) => format!("{light}. {place}"),
        None => light,
    };
    Ok((jpeg(&frame, (W, H))?, advice))
}

/// A picture in BGRx as a JPEG.
fn jpeg(frame: &[u8], (w, h): (usize, usize)) -> Result<Vec<u8>, String> {
    let rgb: Vec<u8> = frame.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 84)
        .encode(&rgb, w as u32, h as u32, image::ExtendedColorType::Rgb8)
        .map_err(|err| err.to_string())?;
    Ok(jpeg)
}

/// The picture file `shot` of the camera with the room blurred, as a JPEG:
/// who has chosen not to show the room does not show it to an agent, either.
pub fn without_room(shot: &std::path::Path, blur: RoomBlur) -> Result<Vec<u8>, String> {
    let shot = image::ImageReader::open(shot).map_err(|e| e.to_string())?;
    let shot = shot.decode().map_err(|e| e.to_string())?.into_rgba8();
    let (w, h) = (shot.width() as usize & !1, shot.height() as usize & !1);
    let shot = image::imageops::crop_imm(&shot, 0, 0, w as u32, h as u32).to_image();
    let (luma, chroma) = crate::studio_render::canvas_to_nv12(&shot, w, h);
    let mut picture = Picture { w, h, px: vec![0; w * h * 3 / 4] };
    let (to_luma, to_chroma) = picture.planes_mut();
    to_luma.copy_from_slice(&luma);
    to_chroma.copy_from_slice(&chroma);
    LiveBackdrop::new(blur).ok_or("the room cannot be blurred")?.blur(&mut picture);
    jpeg(&to_bgrx(&picture.px, w, h), (w, h))
}

/// What an agent learns before a take.
pub struct Found {
    /// The picture and advice on it, or why there is none.
    pub picture: Result<(Vec<u8>, String), String>,
    pub microphone: String,
    pub heard: String,
}

/// Looks and listens until a line was said, for `time` at most. `names` are
/// words to spell right.
pub fn check(time: Duration, names: String, settings: RecorderSettings) -> Found {
    let heard: Arc<Mutex<Vec<crate::listen::Said>>> = Arc::default();
    let lines = heard.clone();
    let ears = crate::listen::Listener::start(move || names.clone(), move |said| lines.lock().push(said));
    if let Ok(ears) = &ears {
        ears.transcribe(true);
    }
    let started = Instant::now();
    let looking = std::thread::spawn(move || picture(Duration::from_millis(2500), &settings));
    // Steps of 50 ms in which somebody spoke: a cough is no line.
    let mut spoken = 0;
    while started.elapsed() < time {
        std::thread::sleep(Duration::from_millis(50));
        let voice = ears.as_ref().map(|e| e.voice()).unwrap_or_default();
        spoken += u32::from(voice.speaking);
        if spoken > 16 && voice.quiet_sec > 1.0 && looking.is_finished() {
            break;
        }
    }
    let picture = looking.join().unwrap_or_else(|_| Err("The camera check failed".into()));
    let microphone = match ears {
        Ok(ears) => {
            let voice = ears.voice();
            ears.finish(Duration::from_secs(8));
            let heard = heard.lock();
            match heard.iter().max_by(|a, b| (a.to - a.from).total_cmp(&(b.to - b.from))) {
                _ if voice.is_silent() => "No sound at all. Is the microphone muted, or another one selected?".into(),
                None => "Nobody spoke. Ask them to say their first line while you check again".into(),
                Some(said) => said.voice.problem().map_or("Voice level is good".to_string(), |p| p.1.to_string()),
            }
        }
        Err(err) => format!("The microphone cannot be opened: {err}"),
    };
    let heard = heard.lock().iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ");
    Found { picture, microphone, heard }
}

const CSS: &str = r#"
window.check-window { background-color: #0c0e13; color: #e4e4e7; }
.check-root { padding: 14px 16px 16px 16px; }
.check-good { font-size: 13px; color: #6ee7a0; }
.check-fix { font-size: 13px; font-weight: 650; color: #fbbf24; }
.check-note { font-size: 11.5px; color: #8b93a1; }
"#;

pub(crate) fn add_css(css: &str) {
    let provider = gtk4::CssProvider::new();
    provider.load_from_data(css);
    if let Some(display) = gdk4::Display::default() {
        gtk4::style_context_add_provider_for_display(&display, &provider, gtk4::STYLE_PROVIDER_PRIORITY_USER + 2);
    }
}

/// The part of the picture that `layout` keeps, as `[x, y, w, h, radius]` in
/// its pixels. It is around `face` if the picture stays on that.
fn kept_part(layout: CameraLayout, output: (usize, usize), face: Option<Face>) -> [f64; 5] {
    let stage = Stage { w: output.0, h: output.1, corner: Webcam::Right, size: 0.24 };
    let pose = stage.pose(if layout == CameraLayout::Hidden { CameraLayout::Bubble } else { layout });
    let (x, y, w, h) = framing::view((W as f32, H as f32), &pose, output.1 as f32, face);
    [x, y, w, h, pose.radius * h / pose.h].map(f64::from)
}

/// `line` shows how high the eyes belong.
fn draw_guides(cr: &gtk4::cairo::Context, width: f64, height: f64, [x, y, w, h, r]: [f64; 5], line: bool) {
    let scale = (width / W as f64).min(height / H as f64);
    cr.translate((width - W as f64 * scale) / 2.0, (height - H as f64 * scale) / 2.0);
    cr.scale(scale, scale);
    // What the layout crops away is dimmed.
    cr.set_fill_rule(gtk4::cairo::FillRule::EvenOdd);
    cr.rectangle(0.0, 0.0, W as f64, H as f64);
    draw_rounded_rect(cr, x, y, w, h, r);
    cr.set_source_rgba(0.02, 0.02, 0.04, 0.62);
    cr.fill().ok();
    if !line {
        return;
    }
    // Eyes belong on the upper third.
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.45);
    cr.set_line_width(1.0);
    cr.set_dash(&[5.0, 6.0], 0.0);
    cr.move_to(x + w * 0.12, y + h / 3.0 + 0.5);
    cr.line_to(x + w * 0.88, y + h / 3.0 + 0.5);
    cr.stroke().ok();
}

/// Opens the check window. It closes by itself when a recording starts.
pub fn open(app: &Application, state: &SharedStudioState) {
    thread_local! { static STYLED: Cell<bool> = const { Cell::new(false) }; }
    if !STYLED.with(|s| s.replace(true)) {
        add_css(CSS);
    }
    if holds_camera() || state.lock().is_recording() {
        return;
    }
    let settings = state.lock().settings.clone();
    let shared = Arc::new(Shared::new(&settings));
    *SEEN.lock() = Arc::downgrade(&shared);

    let window = gtk4::Window::builder().application(app).title("Camera check").default_width(680).build();
    window.add_css_class("check-window");
    let root = GtkBox::new(Orientation::Vertical, 10);
    root.add_css_class("check-root");
    let picture = gtk4::Picture::new();
    picture.set_size_request(W as i32, H as i32);
    let guides = DrawingArea::new();
    {
        let (st, shared) = (state.clone(), shared.clone());
        let last = Cell::new(None::<[f64; 5]>);
        guides.set_draw_func(move |_, cr, w, h| {
            let (layout, follows) = {
                let s = &st.lock().settings;
                (s.camera_layout, s.follow_face)
            };
            let face = if follows { shared.face() } else { None };
            let to = kept_part(layout, (1920, 1080), face);
            // It glides to where it belongs.
            let from = last.get().unwrap_or(to);
            let now = std::array::from_fn(|i| from[i] + (to[i] - from[i]) * 0.15);
            last.set(Some(now));
            draw_guides(cr, w as f64, h as f64, now, face.is_none());
        });
    }
    let overlay = gtk4::Overlay::new();
    overlay.set_child(Some(&picture));
    overlay.add_overlay(&guides);
    root.append(&overlay);

    let picture_lbl = Label::new(Some("Opening the camera…"));
    let meter = DrawingArea::new();
    meter.set_content_height(10);
    let mic_lbl = Label::new(Some("Listening… say your first line"));
    for l in [&picture_lbl, &mic_lbl] {
        l.add_css_class("check-good");
        l.set_xalign(0.0);
        l.set_wrap(true);
    }
    root.append(&picture_lbl);
    {
        let shared = shared.clone();
        meter.set_draw_func(move |_, cr, w, h| {
            let (w, h) = (w as f64, h as f64);
            let now = shared.levels.lock().iter().rev().take(3).map(|l| l.0).fold(-100.0f32, f32::max);
            // -60 dBFS at the left end, full scale at the right.
            let fill = ((now as f64 + 60.0) / 60.0).clamp(0.0, 1.0) * w;
            draw_rounded_rect(cr, 0.0, 0.0, w, h, h / 2.0);
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.10);
            cr.fill().ok();
            if fill > h {
                draw_rounded_rect(cr, 0.0, 0.0, fill, h, h / 2.0);
                match now {
                    v if v > -6.0 => cr.set_source_rgb(0.94, 0.27, 0.27),
                    v if v < -40.0 => cr.set_source_rgb(0.55, 0.58, 0.63),
                    _ => cr.set_source_rgb(0.29, 0.87, 0.50),
                }
                cr.fill().ok();
            }
        });
    }
    root.append(&meter);
    root.append(&mic_lbl);

    let bottom = GtkBox::new(Orientation::Horizontal, 10);
    // The drawer has the same settings: each shows what the other one set.
    let set = |change: fn(&mut RecorderSettings)| {
        let st = state.clone();
        move |_: &Button| {
            update(&st, change);
            st.lock().settings_changes += 1;
        }
    };
    let (rooms, room_btns) = segments(&["Room as it is", "Soft blur", "Strong blur"], 0, {
        let st = state.clone();
        move |i| {
            update(&st, |s| s.room_blur = ROOMS[i]);
            st.lock().settings_changes += 1;
        }
    });
    rooms.set_hexpand(true);
    let (follow_btn, mirror_btn) = (Button::new(), Button::new());
    follow_btn.set_tooltip_text(Some("Keeps your face in the right place of the picture, and moves along when you do"));
    follow_btn.connect_clicked(set(|s| s.follow_face = !s.follow_face));
    mirror_btn.set_tooltip_text(Some(
        "Mirrored is how you see yourself. Turn it off if you hold up text or a product",
    ));
    mirror_btn.connect_clicked(set(|s| s.webcam_mirror = !s.webcam_mirror));
    bottom.append(&rooms);
    for button in [&follow_btn, &mirror_btn] {
        button.set_valign(Align::Center);
        bottom.append(button);
    }
    root.append(&bottom);
    let note = Label::new(None);
    note.add_css_class("check-note");
    note.set_xalign(0.0);
    note.set_wrap(true);
    root.append(&note);
    window.set_child(Some(&root));
    let show_settings = move |s: &RecorderSettings| {
        set_active_segment(&room_btns, ROOMS.iter().position(|&r| r == s.room_blur).unwrap_or(0));
        show_switch(&follow_btn, "Follow face", s.follow_face);
        show_switch(&mirror_btn, "Mirrored", s.webcam_mirror);
        note.set_text(if s.follow_face {
            "The bright part is what the video shows. Camera at eye height, light in front of you."
        } else {
            "Eyes on the dashed line, camera at eye height, light in front of you."
        });
    };
    show_settings(&settings);

    let say = |label: &Label, (verdict, text): (Verdict, String)| {
        let (on, off) = if verdict == Verdict::Good { ("check-good", "check-fix") } else { ("check-fix", "check-good") };
        label.remove_css_class(off);
        label.add_css_class(on);
        if label.text() != text {
            label.set_text(&text);
        }
    };
    let opened = match start_camera(&shared, settings.webcam_name.as_deref()) {
        Ok(()) => true,
        Err(err) => {
            say(&picture_lbl, (Verdict::Fix, err));
            false
        }
    };
    start_mic(&shared);

    let weak = window.downgrade();
    let started = Instant::now();
    let mut counted = (Instant::now(), 0u64);
    let (ticking, st) = (shared.clone(), state.clone());
    let mut shown = (settings.webcam_mirror, settings.room_blur, settings.follow_face);
    glib::timeout_add_local(Duration::from_millis(33), move || {
        let shared = &ticking;
        let Some(win) = weak.upgrade() else { return glib::ControlFlow::Break };
        let settings = st.lock().settings.clone();
        let wanted = (settings.webcam_mirror, settings.room_blur, settings.follow_face);
        if shown != wanted {
            shown = wanted;
            *shared.look.lock() = (wanted.0, wanted.1);
            show_settings(&settings);
        }
        // A recording took the camera over.
        if opened && !holds_camera() {
            win.close();
            return glib::ControlFlow::Break;
        }
        if let Some(frame) = shared.frame.lock().take() {
            let bytes = glib::Bytes::from_owned(frame);
            let texture =
                gdk4::MemoryTexture::new(W as i32, H as i32, gdk4::MemoryFormat::B8g8r8a8, &bytes, W * 4);
            picture.set_paintable(Some(&texture));
        }
        meter.queue_draw();
        guides.queue_draw();
        let elapsed = counted.0.elapsed().as_secs_f32();
        if elapsed >= 1.0 {
            let frames = shared.frames.load(Ordering::Relaxed);
            let fps = (frames - counted.1) as f32 / elapsed;
            counted = (Instant::now(), frames);
            // The first seconds are the camera settling its exposure.
            if opened && frames > 0 && started.elapsed().as_secs_f32() > 2.5 {
                let light = picture_verdict(*shared.light.lock(), fps);
                let place = shared.place(settings.follow_face).filter(|_| light.0 == Verdict::Good);
                say(&picture_lbl, place.map_or(light, |place| (Verdict::Fix, place.into())));
            } else if opened && frames == 0 && started.elapsed().as_secs_f32() > 4.0 {
                say(&picture_lbl, (Verdict::Fix, "No picture. Is another app using the camera?".into()));
            }
            let levels: Vec<(f32, f32)> = shared.levels.lock().iter().copied().collect();
            let rms: Vec<f32> = levels.iter().map(|l| l.0).collect();
            say(&mic_lbl, mic_verdict(&rms, levels.iter().map(|l| l.1).fold(-100.0, f32::max)));
        }
        glib::ControlFlow::Continue
    });
    window.connect_close_request(move |_| {
        shared.closed.store(true, Ordering::Relaxed);
        // Not when a recording took over: the camera is no longer ours.
        release();
        crate::return_memory(Duration::from_secs(2));
        glib::Propagation::Proceed
    });
    window.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_advice_names_the_biggest_problem() {
        // A face before a wall, and a share of the wall that is blown out.
        let light = |face: u8, wall: u8, blown: usize| {
            let person = |x: usize, y: usize| (230..410).contains(&x) && y > 50;
            let luma = |i: usize| if person(i % W, i / W) { face } else if i / W < blown { 255 } else { wall };
            let limited = |full: u8| 16 + (full as u32 * 219 / 255) as u8;
            Light::of(&(0..W * H).map(|i| limited(luma(i))).collect::<Vec<u8>>())
        };
        assert_eq!(picture_verdict(light(140, 110, 0), 30.0).0, Verdict::Good);
        assert!(picture_verdict(light(35, 28, 0), 12.0).1.starts_with("Too dark"));
        assert!(picture_verdict(light(150, 140, 80), 30.0).1.contains("bright"));
        assert!(picture_verdict(light(100, 90, 0), 15.0).1.contains("15 frames"));
        assert!(picture_verdict(light(40, 200, 60), 30.0).1.contains("not behind"));
        // Dark skin in good light before a white wall is no fault.
        assert_eq!(picture_verdict(light(75, 215, 0), 30.0).0, Verdict::Good);
    }

    #[test]
    fn mic_advice_tells_quiet_from_silent_from_noisy() {
        // Speech over a floor: a third of the readings are pauses.
        let talk = |floor: f32, voice: f32| -> Vec<f32> {
            (0..120).map(|i| if i % 3 == 0 { floor } else { voice }).collect()
        };
        assert_eq!(mic_verdict(&talk(-60.0, -22.0), -6.0), (Verdict::Good, "Voice level is good".into()));
        assert!(mic_verdict(&talk(-90.0, -90.0), -90.0).1.contains("muted"));
        assert!(mic_verdict(&talk(-70.0, -46.0), -30.0).1.contains("very quiet"));
        assert!(mic_verdict(&talk(-32.0, -22.0), -8.0).1.contains("Noisy"));
        assert!(mic_verdict(&talk(-50.0, -8.0), -0.2).1.contains("distorts"));
        assert_eq!(mic_verdict(&talk(-62.0, -60.0), -50.0).0, Verdict::Good);
        assert!(mic_verdict(&[], -100.0).1.contains("Listening"));
    }

    #[test]
    fn levels_are_in_dbfs() {
        let full: Vec<u8> = [i16::MAX, i16::MIN].iter().cycle().take(200).flat_map(|s| s.to_le_bytes()).collect();
        let (rms, peak) = level(&full);
        assert!(rms.abs() < 0.01 && peak.abs() < 0.01);
        assert_eq!(level(&[0; 200]).0, -100.0);
    }

    #[test]
    fn the_guide_shows_what_the_layout_keeps() {
        let [x, _, w, h, r] = kept_part(CameraLayout::Bubble, (1920, 1080), None);
        assert!((w - 360.0).abs() < 1.0 && (h - 360.0).abs() < 1.0 && (r - 180.0).abs() < 1.0 && (x - 140.0).abs() < 1.0);
        let [_, _, w, h, _] = kept_part(CameraLayout::Full, (1920, 1080), None);
        assert!((w - 640.0).abs() < 1.0 && (h - 360.0).abs() < 1.0);
        let [_, _, w, h, _] = kept_part(CameraLayout::Split, (1920, 1080), None);
        assert!(w < h, "a split keeps an upright part");
        // Around somebody who sits aside.
        let [x, _, w, h, r] = kept_part(CameraLayout::Bubble, (1920, 1080), Some(Face { x: 0.7, y: 0.4, h: 0.3 }));
        assert!((x + w / 2.0 - 0.7 * W as f64).abs() < 1.0 && (w - h).abs() < 0.1 && (r - h / 2.0).abs() < 0.1);
    }
}
