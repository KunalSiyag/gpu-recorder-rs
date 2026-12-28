//! Studio drawer cards for what to record (source, audio, frame rate,
//! quality) and how to present it (background, padding, shadow).

use crate::backgrounds::{swatch_colors, PRESETS};
use crate::ffmpeg::{mic_in_use, Mic};
use crate::gui::{draw_rounded_rect, icon_button, set_active_segment, set_btn_text, set_name, set_pressed};
use crate::settings::{
    AgentAccess, AudioMode, BackgroundKind, CameraLayout, CaptureSource, Quality, RecorderSettings, RoomBlur, Webcam,
};
use crate::speech::Pace;
use crate::state::SharedStudioState;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{Align, Box as GtkBox, Button, CssProvider, DrawingArea, EventControllerMotion, Label, Orientation};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Once;
use std::time::{Duration, Instant};

const PANEL_CSS: &str = r#"
button.swatch {
    padding: 2px;
    min-width: 0;
    min-height: 0;
    border-radius: 8px;
    border: 2px solid transparent;
    background-color: transparent;
}
button.swatch:hover { border-color: rgba(255, 255, 255, 0.25); }
button.swatch-active { border-color: #f4f4f5; }
.theme-light button.swatch-active { border-color: #0f172a; }
.panel-hint {
    font-size: 9.5px;
    color: #94a3b8;
}
"#;

/// Size of the "Large" cursor relative to the desktop's.
const CURSOR_LARGE: f32 = 1.6;

pub(crate) const CLICKS_NEED_INPUT: &str = "On Wayland, clicks are only seen when you may read /dev/input: add \
     yourself to the input group (sudo usermod -aG input $USER) and log in again";

fn load_css() {
    // The panel is built anew when an agent changes something.
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let provider = CssProvider::new();
        provider.load_from_data(PANEL_CSS);
        if let Some(display) = gdk4::Display::default() {
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_USER + 1,
            );
        }
    });
}

pub(crate) fn caption(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("section-cap");
    label.set_halign(Align::Start);
    label
}

/// A segmented control; `on_pick` runs with the chosen index. A label of
/// the form `"icon:Text"` gets that icon.
pub(crate) fn segments(labels: &[&str], active: usize, on_pick: impl Fn(usize) + 'static) -> (GtkBox, Vec<Button>) {
    let track = GtkBox::builder().spacing(3).accessible_role(gtk4::AccessibleRole::Group).build();
    track.add_css_class("seg-track");
    let buttons: Vec<Button> = labels
        .iter()
        .map(|l| {
            let b = match l.split_once(':') {
                Some((icon, text)) => icon_button(icon, text),
                None => Button::with_label(l),
            };
            b.set_hexpand(true);
            track.append(&b);
            b
        })
        .collect();
    set_active_segment(&buttons, active);
    let on_pick = Rc::new(on_pick);
    for (idx, b) in buttons.iter().enumerate() {
        let all = buttons.clone();
        let on_pick = on_pick.clone();
        b.connect_clicked(move |_| {
            set_active_segment(&all, idx);
            on_pick(idx);
        });
    }
    (track, buttons)
}

pub(crate) fn update(state: &SharedStudioState, change: impl FnOnce(&mut RecorderSettings)) {
    let mut g = state.lock();
    let zoom = g.settings.zoom_config();
    change(&mut g.settings);
    if g.settings.zoom_config() != zoom {
        g.zoom_cfg = g.settings.zoom_config();
    }
    g.auto_apply_zoom_on_stop = g.settings.auto_zoom;
    g.record_audio = g.settings.audio != AudioMode::Off;
    g.target_fps = g.settings.fps;
    crate::ffmpeg::choose_mic(g.settings.mic.as_deref());
    g.settings.save();
}

/// A row that tells which of several devices is used, and a button for the next.
fn which_one(other: &str) -> (GtkBox, Label, Button) {
    let row = GtkBox::new(Orientation::Horizontal, 6);
    row.append(&crate::gui::icon("choose", 14));
    let lbl = Label::new(None);
    lbl.add_css_class("panel-hint");
    lbl.set_hexpand(true);
    lbl.set_halign(Align::Start);
    lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    row.append(&lbl);
    let button = Button::with_label(other);
    button.add_css_class("action-chip");
    row.append(&button);
    (row, lbl, button)
}

/// What can become of the room behind the speaker.
pub(crate) const ROOMS: [RoomBlur; 3] = [RoomBlur::Off, RoomBlur::Soft, RoomBlur::Strong];

/// Asks the chosen camera what it can do, so that Record does not have to.
fn warm_up_camera(state: &SharedStudioState) {
    let chosen = state.lock().settings.webcam_name.clone();
    std::thread::spawn(move || crate::webcam::warm_up(chosen.as_deref()));
}

/// A switch for one setting. `said` confirms it in the footer, off and on.
fn switch(
    state: &SharedStudioState,
    footer: &Label,
    name: &'static str,
    setting: fn(&mut RecorderSettings) -> &mut bool,
    said: [String; 2],
) -> Button {
    let button = Button::new();
    show_switch(&button, name, *setting(&mut state.lock().settings));
    let (st, footer) = (state.clone(), footer.clone());
    button.connect_clicked(move |button| {
        let mut on = false;
        update(&st, |s| {
            let value = setting(s);
            *value = !*value;
            on = *value;
        });
        show_switch(button, name, on);
        footer.set_text(&said[usize::from(on)]);
    });
    button
}

pub(crate) fn show_switch(button: &Button, name: &str, on: bool) {
    let (dot, old, new) =
        if on { ("●", "toggle-chip", "toggle-chip-on") } else { ("○", "toggle-chip-on", "toggle-chip") };
    button.set_label(&format!("{dot} {name}"));
    button.remove_css_class(old);
    button.add_css_class(new);
    set_name(button, name);
    set_pressed(button, on);
}

fn source_hint(settings: &RecorderSettings) -> String {
    match (settings.source, settings.region) {
        (CaptureSource::Screen, _) => "Records a whole screen".to_string(),
        // Window zoom follows the window's own cursor track.
        (CaptureSource::Window, _) if settings.show_cursor && crate::encoder::portal_cursor_metadata() => {
            "Records one window".to_string()
        }
        (CaptureSource::Window, _) => "Records one window, without zoom".to_string(),
        (CaptureSource::Region, Some(r)) => format!(
            "Area {:.0}% × {:.0}% at ({:.0}%, {:.0}%)",
            r.w * 100.0,
            r.h * 100.0,
            r.x * 100.0,
            r.y * 100.0
        ),
        (CaptureSource::Region, None) => "No area selected yet".to_string(),
    }
}

pub(crate) fn swatch(name: &str, draw: impl Fn(&gtk4::cairo::Context, f64, f64) + 'static) -> Button {
    let area = DrawingArea::new();
    area.set_content_width(32);
    area.set_content_height(22);
    area.set_draw_func(move |_, cr, w, h| {
        draw_rounded_rect(cr, 0.0, 0.0, w as f64, h as f64, 5.0);
        cr.clip();
        draw(cr, w as f64, h as f64);
    });
    let b = Button::new();
    b.set_child(Some(&area));
    b.add_css_class("swatch");
    b.set_tooltip_text(Some(name));
    set_name(&b, name);
    b
}

pub(crate) fn set_active_swatch(buttons: &[Button], active: Option<usize>) {
    for (i, b) in buttons.iter().enumerate() {
        if Some(i) == active {
            b.add_css_class("swatch-active");
        } else {
            b.remove_css_class("swatch-active");
        }
        set_pressed(b, Some(i) == active);
    }
}

/// `~/…` for folders under home, so the row stays short.
pub fn display_dir(dir: &std::path::Path) -> String {
    let home = crate::bundled::home_dir();
    match dir.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => dir.display().to_string(),
    }
}

/// Fails unless a file can be created in `dir`.
fn check_writable(dir: &std::path::Path) -> std::io::Result<()> {
    let probe = dir.join(format!(".hypergsr-write-test-{}", std::process::id()));
    std::fs::write(&probe, b"")?;
    std::fs::remove_file(&probe)
}

/// Copies a user-picked image into the config directory, so the background
/// survives the file being moved or a portal document grant expiring. Each
/// picture has a name of its own: the last recordings may be edited again, and
/// still need theirs.
fn adopt_background_image(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| ["png", "jpg", "jpeg"].contains(&e.as_str()))
        .unwrap_or_else(|| "png".to_string());
    let dir = crate::bundled::config_dir();
    std::fs::create_dir_all(&dir)?;
    let picture = std::fs::read(path)?;
    let mut name = std::hash::DefaultHasher::new();
    std::hash::Hash::hash(&picture, &mut name);
    let dest = dir.join(format!("background-{:016x}.{ext}", std::hash::Hasher::finish(&name)));
    std::fs::write(&dest, picture)?;
    let mut all: Vec<_> = std::fs::read_dir(&dir)?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("background-"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    all.sort();
    for (_, old) in all.iter().rev().skip(10) {
        let _ = std::fs::remove_file(old);
    }
    Ok(dest)
}

/// Builds the Recording and Background cards. `footer` shows confirmations.
pub fn build(state: &SharedStudioState, footer: &Label) -> GtkBox {
    load_css();
    let settings = state.lock().settings.clone();
    let column = GtkBox::new(Orientation::Vertical, 7);

    // ---------------------------------------------------------------------
    // Recording
    // ---------------------------------------------------------------------
    let rec_card = GtkBox::new(Orientation::Vertical, 6);
    rec_card.add_css_class("bento-card");
    rec_card.append(&caption("RECORD"));

    let hint = Label::new(Some(&source_hint(&settings)));
    hint.add_css_class("panel-hint");
    hint.set_halign(Align::Start);
    hint.set_hexpand(true);
    hint.set_ellipsize(gtk4::pango::EllipsizeMode::End);

    let repick = icon_button("choose", "Choose…");
    repick.add_css_class("action-chip");
    repick.set_tooltip_text(Some("Pick a different screen, window, or area"));

    let source_idx = match settings.source {
        CaptureSource::Screen => 0,
        CaptureSource::Window => 1,
        CaptureSource::Region => 2,
    };
    let (source_track, source_btns) = segments(&["screen:Screen", "window:Window", "area:Area"], source_idx, |_| {});
    set_name(&source_track, "What to record");
    rec_card.append(&source_track);
    let source_row = GtkBox::new(Orientation::Horizontal, 6);
    source_row.append(&hint);
    source_row.append(&repick);
    rec_card.append(&source_row);

    // Asks for an area; on cancel, falls back to the source from before.
    let pick_region: Rc<dyn Fn(CaptureSource)> = {
        let st = state.clone();
        let hint = hint.clone();
        let footer = footer.clone();
        let btns = source_btns.clone();
        let anchor = rec_card.clone();
        Rc::new(move |before| {
            let Some(app) = anchor
                .root()
                .and_then(|r| r.downcast::<gtk4::Window>().ok())
                .and_then(|w| w.application())
            else {
                return;
            };
            let st = st.clone();
            let hint = hint.clone();
            let footer = footer.clone();
            let btns = btns.clone();
            crate::region_select::select_region(&app, move |region| {
                match region {
                    Some(r) => {
                        update(&st, |s| {
                            s.source = CaptureSource::Region;
                            s.region = Some(r);
                        });
                        footer.set_text("✓ Area selected for the next recording");
                    }
                    None => footer.set_text("Area selection cancelled"),
                }
                let s = st.lock().settings.clone();
                if s.source == CaptureSource::Region && s.region.is_none() {
                    update(&st, |s| s.source = before);
                }
                let s = st.lock().settings.clone();
                set_active_segment(
                    &btns,
                    match s.source {
                        CaptureSource::Screen => 0,
                        CaptureSource::Window => 1,
                        CaptureSource::Region => 2,
                    },
                );
                hint.set_text(&source_hint(&s));
            });
        })
    };

    for (idx, btn) in source_btns.iter().enumerate() {
        let st = state.clone();
        let hint = hint.clone();
        let footer = footer.clone();
        let pick_region = pick_region.clone();
        btn.connect_clicked(move |_| {
            let source = [CaptureSource::Screen, CaptureSource::Window, CaptureSource::Region][idx];
            let (before, had_region) = {
                let s = &st.lock().settings;
                (s.source, s.region.is_some())
            };
            update(&st, |s| s.source = source);
            hint.set_text(&source_hint(&st.lock().settings));
            match source {
                CaptureSource::Region if !had_region => pick_region(before),
                CaptureSource::Region => footer.set_text("✓ Recording the selected area"),
                CaptureSource::Window => footer.set_text("✓ The first window recording asks which window"),
                CaptureSource::Screen => footer.set_text("✓ Recording a whole screen"),
            }
        });
    }
    {
        let st = state.clone();
        let footer = footer.clone();
        repick.connect_clicked(move |_| {
            let source = st.lock().settings.source;
            if source == CaptureSource::Region {
                pick_region(source);
                return;
            }
            st.lock().repick_source = true;
            footer.set_text(match source {
                CaptureSource::Window => "✓ The next recording asks which window to share",
                _ => "✓ The next recording asks which screen to share",
            });
        });
    }

    let audio_idx = match settings.audio {
        AudioMode::Off => 0,
        AudioMode::System => 1,
        AudioMode::Microphone => 2,
        AudioMode::Both => 3,
    };
    let audio_row = GtkBox::new(Orientation::Horizontal, 6);
    let (audio_track, audio_btns) = {
        let st = state.clone();
        let footer = footer.clone();
        segments(&["audio-off:Off", "audio-system:System", "audio-mic:Mic", "audio-both:Both"], audio_idx, move |i| {
            let mode = [AudioMode::Off, AudioMode::System, AudioMode::Microphone, AudioMode::Both][i];
            update(&st, |s| s.audio = mode);
            let pulse = crate::ffmpeg::capabilities().pulse;
            footer.set_text(match (mode, pulse) {
                (AudioMode::Off, _) => "○ Recording without audio",
                (_, false) => "FFmpeg lacks PulseAudio input, so audio is off",
                (AudioMode::System, _) => "✓ Recording desktop audio",
                (AudioMode::Microphone, _) => "✓ Recording the microphone",
                (AudioMode::Both, _) => "✓ Recording desktop audio and microphone",
            });
        })
    };
    audio_track.set_hexpand(true);
    set_name(&audio_track, "Sound");
    audio_row.append(&audio_track);
    let clean_btn = switch(state, footer, "Clean", |s| &mut s.clean_mic, [
        "○ The microphone is recorded as is".to_string(),
        "✓ Microphone noise reduction on".to_string(),
    ]);
    audio_row.append(&clean_btn);
    rec_card.append(&audio_row);

    // Only there with several microphones to choose from.
    let (mic_row, mic_lbl, mic_btn) = which_one("Other microphone");
    mic_btn.set_tooltip_text(Some("Until you choose one, the microphone your desktop is set to is recorded"));
    rec_card.append(&mic_row);
    let mics: Rc<RefCell<Vec<Mic>>> = Rc::default();
    let show_mic = {
        let (st, mics) = (state.clone(), mics.clone());
        move || {
            let s = st.lock().settings.clone();
            let mics = mics.borrow();
            let used = mic_in_use(&mics, s.mic.as_deref());
            mic_row.set_visible(mics.len() > 1 && s.audio.records_microphone());
            mic_lbl.set_text(&used.map(|m| format!("Microphone  {}", m.name)).unwrap_or_default());
        }
    };
    show_mic();
    // A microphone can be plugged in at any time, like a camera below.
    let look_for_mics = {
        let (mics, show_mic) = (mics.clone(), show_mic.clone());
        let asked: Cell<Option<Instant>> = Cell::new(None);
        move || {
            show_mic();
            if asked.get().is_some_and(|at| at.elapsed() < Duration::from_secs(2)) {
                return;
            }
            asked.set(Some(Instant::now()));
            let (tell, told) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || tell.send(crate::ffmpeg::mics()));
            let (mics, show_mic) = (mics.clone(), show_mic.clone());
            glib::spawn_future_local(async move {
                if let Ok(found) = told.await {
                    mics.replace(found);
                    show_mic();
                }
            });
        }
    };
    let look_for_mics = Rc::new(look_for_mics);
    for button in &audio_btns {
        let look = look_for_mics.clone();
        button.connect_clicked(move |_| look());
    }
    mic_btn.connect_clicked({
        let (st, footer) = (state.clone(), footer.clone());
        move |_| {
            let chosen = st.lock().settings.mic.clone();
            let next = {
                let mics = mics.borrow();
                let now = mic_in_use(&mics, chosen.as_deref());
                let i = mics.iter().position(|m| Some(m) == now).map_or(0, |i| i + 1);
                let Some(next) = mics.get(i % mics.len().max(1)) else { return };
                next.clone()
            };
            footer.set_text(&format!("✓ Records {}", next.name));
            // Back at the desktop's own, that one is followed again.
            update(&st, |s| s.mic = (!next.default).then_some(next.id));
            let live = st.lock().live.clone();
            let phase = st.lock().phase();
            live.listen_anew(phase);
            show_mic();
        }
    });

    let quality_row = GtkBox::new(Orientation::Horizontal, 6);
    let (fps_track, _) = {
        let st = state.clone();
        let footer = footer.clone();
        segments(&["30 FPS", "60 FPS"], usize::from(settings.fps > 30), move |i| {
            let fps = if i == 0 { 30 } else { 60 };
            update(&st, |s| s.fps = fps);
            footer.set_text(&format!("✓ {fps} frames per second"));
        })
    };
    let (q_track, _) = {
        let st = state.clone();
        let footer = footer.clone();
        segments(&["Compact", "High"], usize::from(settings.quality == Quality::High), move |i| {
            let q = if i == 0 { Quality::Standard } else { Quality::High };
            update(&st, |s| s.quality = q);
            footer.set_text(if i == 0 { "✓ Compact files" } else { "✓ High quality" });
        })
    };
    set_name(&fps_track, "Frame rate");
    set_name(&q_track, "Quality");
    fps_track.set_hexpand(true);
    q_track.set_hexpand(true);
    quality_row.append(&fps_track);
    quality_row.append(&q_track);
    rec_card.append(&quality_row);

    // The cursor is drawn by the studio render when the portal sends it
    // separately, which smooths its path and allows a larger size.
    let cursor_row = GtkBox::new(Orientation::Horizontal, 6);
    cursor_row.append(&crate::gui::icon("cursor", 14));
    let cursor_idx = match (settings.show_cursor, settings.cursor_scale > 1.2) {
        (false, _) => 0,
        (true, false) => 1,
        (true, true) => 2,
    };
    let (cursor_track, _) = {
        let st = state.clone();
        let footer = footer.clone();
        segments(&["Hidden", "Normal", "Large"], cursor_idx, move |i| {
            update(&st, |s| {
                s.show_cursor = i > 0;
                s.cursor_scale = if i == 2 { CURSOR_LARGE } else { 1.0 };
            });
            let studio = crate::encoder::portal_cursor_metadata();
            footer.set_text(match (i, studio) {
                (0, _) => "○ The cursor is left out of recordings",
                (_, false) => "Your desktop draws the cursor into the video, so it stays as is",
                (1, true) => "✓ Smooth cursor at its normal size",
                _ => "✓ Smooth cursor, drawn larger",
            });
        })
    };
    cursor_track.set_hexpand(true);
    set_name(&cursor_track, "Cursor");
    cursor_track.set_tooltip_text(Some(
        "When your desktop supports it, the cursor is recorded separately and drawn \
         back on a smoothed path, so it glides instead of jittering",
    ));
    cursor_row.append(&cursor_track);
    let clicks_seen = state.lock().cursor_tracker.sees_clicks();
    let ripple_btn = switch(state, footer, "Clicks", |s| &mut s.click_ripples, [
        "○ No click ripples".to_string(),
        "✓ Clicks show a ripple".to_string(),
    ]);
    let ripples = "Shows a ripple where you click";
    if clicks_seen {
        ripple_btn.set_tooltip_text(Some(ripples));
    } else {
        show_switch(&ripple_btn, "Clicks", false);
        ripple_btn.set_sensitive(false);
        ripple_btn.set_tooltip_text(Some(&format!("{ripples}. {CLICKS_NEED_INPUT}")));
    }
    cursor_row.append(&ripple_btn);
    rec_card.append(&cursor_row);

    // The webcam, recorded beside the screen and drawn as its layout says.
    let webcam_row = GtkBox::new(Orientation::Horizontal, 6);
    webcam_row.append(&crate::gui::icon("webcam", 14));
    let webcam_idx = match settings.webcam {
        Webcam::Off => 0,
        Webcam::Left => 1,
        Webcam::Right => 2,
    };
    let (webcam_track, _) = {
        let st = state.clone();
        let footer = footer.clone();
        segments(&["No webcam", "Left", "Right"], webcam_idx, move |i| {
            let corner = [Webcam::Off, Webcam::Left, Webcam::Right][i];
            update(&st, |s| s.webcam = corner);
            // A camera takes a moment to say what it can do, and the bar would
            // stand still for it when Record is pressed. Ask now.
            if corner != Webcam::Off {
                warm_up_camera(&st);
            }
            footer.set_text(if corner == Webcam::Off {
                "○ No webcam"
            } else {
                "✓ Your camera is recorded too; choose its layout below"
            });
        })
    };
    webcam_track.set_hexpand(true);
    set_name(&webcam_track, "Webcam");
    webcam_row.append(&webcam_track);
    rec_card.append(&webcam_row);

    // Only there with several cameras to choose from.
    let (which_row, which_lbl, other_btn) = which_one("Other camera");
    rec_card.append(&which_row);

    // The layout a recording starts with; it can change while recording and
    // afterwards in the editor.
    let layout_row = GtkBox::new(Orientation::Horizontal, 6);
    layout_row.append(&crate::gui::icon("wide", 14));
    const LAYOUTS: [CameraLayout; 4] =
        [CameraLayout::Bubble, CameraLayout::Card, CameraLayout::Split, CameraLayout::Full];
    let (layout_track, _) = {
        let st = state.clone();
        let footer = footer.clone();
        let active = LAYOUTS.iter().position(|&l| l == settings.camera_layout).unwrap_or(0);
        segments(&LAYOUTS.map(CameraLayout::label), active, move |i| {
            update(&st, |s| s.camera_layout = LAYOUTS[i]);
            let has_camera = st.lock().settings.webcam != Webcam::Off;
            footer.set_text(match (has_camera, LAYOUTS[i]) {
                (false, _) => "Turn the webcam on above to use this layout",
                (_, CameraLayout::Card) => "✓ Starts with your camera on a card in the corner",
                (_, CameraLayout::Split) => "✓ Starts with screen and camera side by side",
                (_, CameraLayout::Full) => "✓ Starts with only your camera",
                _ => "✓ Starts with your camera in a round bubble",
            });
        })
    };
    layout_track.set_hexpand(true);
    set_name(&layout_track, "Camera layout");
    layout_track.set_tooltip_text(Some(&format!(
        "How the video starts. While recording, switch layouts on the bar, or press {} to fill the \
         video with your camera and back",
        crate::shortcuts::CAMERA_LABEL
    )));
    layout_row.append(&layout_track);
    rec_card.append(&layout_row);

    // What becomes of the camera's picture when a recording is saved.
    let room_row = GtkBox::new(Orientation::Horizontal, 6);
    room_row.append(&crate::gui::icon("person", 14));
    let (room_track, _) = {
        let st = state.clone();
        let footer = footer.clone();
        let active = ROOMS.iter().position(|&r| r == settings.room_blur).unwrap_or(0);
        segments(&["No blur", "Soft blur", "Strong blur"], active, move |i| {
            update(&st, |s| s.room_blur = ROOMS[i]);
            footer.set_text(match ROOMS[i] {
                RoomBlur::Off => "○ The room behind you stays as it is",
                RoomBlur::Soft => "✓ The room behind you is saved a little out of focus",
                RoomBlur::Strong => "✓ The room behind you is saved out of focus",
            });
        })
    };
    room_track.set_hexpand(true);
    set_name(&room_track, "Room behind you");
    room_track.set_tooltip_text(Some(
        "Blurs what is behind you when a recording is saved, on this computer. It is made for one person: others beside \
         you may be blurred too. Check camera shows how it looks, and the editor can change it afterwards",
    ));
    room_row.append(&room_track);
    let follow_btn = switch(state, footer, "Follow face", |s| &mut s.follow_face, [
        "○ The camera's picture stays as it was recorded".to_string(),
        "✓ Keeps your face in the right place, and moves along when you do".to_string(),
    ]);
    follow_btn.set_tooltip_text(Some(
        "Crops the camera's picture around your face, the way a calm camera operator would: still while you talk, and a \
         slow move when you sit elsewhere",
    ));
    room_row.append(&follow_btn);
    rec_card.append(&room_row);

    // Before you record: how you look and sound, and what you will say.
    let ready_row = GtkBox::new(Orientation::Horizontal, 6);
    ready_row.append(&crate::gui::icon("check", 14));
    let action = |label: &str, tip: &str, name: &'static str| {
        let b = Button::with_label(label);
        b.add_css_class("action-chip");
        b.set_hexpand(true);
        b.set_tooltip_text(Some(tip));
        b.connect_clicked(move |b| {
            let app = b.root().and_downcast::<gtk4::Window>().and_then(|w| w.application());
            if let Some(app) = app {
                gtk4::prelude::ActionGroupExt::activate_action(&app, name, None);
            }
        });
        b
    };
    let check_btn = action("Check camera", "See your picture and hear about light, frame rate, and voice level", "camera-check");
    // A camera can be plugged in at any time. Looks again when this page is
    // opened or pointed at, which reads a few names in /sys and no more.
    let look_for_camera = {
        let needing: [gtk4::Widget; 4] = [
            layout_track.clone().upcast(),
            room_track.clone().upcast(),
            follow_btn.clone().upcast(),
            check_btn.clone().upcast(),
        ];
        let (st, webcam, row, lbl) = (state.clone(), webcam_track.clone(), which_row.clone(), which_lbl.clone());
        let shown = RefCell::new(None);
        move || {
            let chosen = st.lock().settings.webcam_name.clone();
            let camera = crate::webcam::device(chosen.as_deref()).map(|c| c.name);
            let now = Some((camera.clone(), crate::webcam::devices().len()));
            if *shown.borrow() == now {
                return;
            }
            for widget in needing.iter().chain([webcam.upcast_ref()]) {
                widget.set_sensitive(camera.is_some());
            }
            webcam.set_tooltip_text(Some(&match &camera {
                Some(name) => format!("Records {name} beside the screen, on the side you choose"),
                None => "No webcam found. Plug one in to choose it here".to_string(),
            }));
            row.set_visible(now.as_ref().is_some_and(|n| n.1 > 1));
            lbl.set_text(&camera.map(|name| format!("Camera  {name}")).unwrap_or_default());
            shown.replace(now);
        }
    };
    look_for_camera();
    let look_for_camera = Rc::new(look_for_camera);
    other_btn.connect_clicked({
        let (st, footer, look) = (state.clone(), footer.clone(), look_for_camera.clone());
        move |_| {
            let chosen = st.lock().settings.webcam_name.clone();
            let now = crate::webcam::device(chosen.as_deref()).map(|c| c.name);
            let names: Vec<String> = crate::webcam::devices().into_iter().map(|c| c.name).collect();
            let i = names.iter().position(|n| Some(n) == now.as_ref()).map_or(0, |i| i + 1);
            let Some(next) = names.get(i % names.len().max(1)).cloned() else { return };
            footer.set_text(&format!("✓ Records {next}"));
            update(&st, |s| s.webcam_name = Some(next));
            warm_up_camera(&st);
            look();
        }
    });
    let look = Rc::new(move || {
        look_for_camera();
        look_for_mics();
    });
    column.connect_map({
        let look = look.clone();
        move |_| look()
    });
    let pointed_at = EventControllerMotion::new();
    pointed_at.connect_enter(move |_, _, _| look());
    column.add_controller(pointed_at);
    ready_row.append(&check_btn);
    ready_row.append(&action(
        "Teleprompter",
        "Your script right under the camera, scrolling as you speak. It is on your screen, so it shows \
         in a whole-screen recording unless the camera fills the video; record a window to keep it out",
        "prompter",
    ));
    let voice_btn = switch(state, footer, "Level voice", |s| &mut s.level_voice, [
        "○ Sound is saved as recorded".to_string(),
        "✓ Your voice is saved at an even, clear loudness".to_string(),
    ]);
    ready_row.append(&voice_btn);
    rec_card.append(&ready_row);

    // Silences, shortened when a recording is saved.
    let pause_row = GtkBox::new(Orientation::Horizontal, 6);
    pause_row.append(&crate::gui::icon("trim", 14));
    let paces = [Pace::Off, Pace::Natural, Pace::Tight];
    let (pause_track, _) = {
        let st = state.clone();
        let footer = footer.clone();
        let active = paces.iter().position(|p| *p == settings.cut_pauses).unwrap_or(0);
        segments(&["Keep pauses", "Shorten", "Tight"], active, move |i| {
            update(&st, |s| s.cut_pauses = paces[i]);
            let has_mic = st.lock().settings.audio.records_microphone();
            footer.set_text(match (i, has_mic) {
                (0, _) => "○ Pauses stay as they were",
                (_, false) => "Record the microphone to have pauses shortened",
                (1, _) => "✓ Long pauses are shortened to half a second when saving",
                _ => "✓ Pauses are shortened to a breath when saving",
            });
        })
    };
    pause_track.set_hexpand(true);
    set_name(&pause_track, "Pauses between words");
    // What works on the voice waits for a microphone.
    let show_voice = {
        let (st, clean, level, pauses) = (state.clone(), clean_btn.clone(), voice_btn.clone(), pause_track.clone());
        move || {
            let s = st.lock().settings.clone();
            let mic = s.audio.records_microphone();
            show_switch(&clean, "Clean", mic && s.clean_mic);
            show_switch(&level, "Level voice", mic && s.level_voice);
            for (widget, tip) in [
                (clean.upcast_ref::<gtk4::Widget>(), "Noise reduction for the microphone: removes fan noise, hum, and hiss, and low rumble"),
                (level.upcast_ref(), "Brings recordings with a microphone to the loudness video sites use, when saving"),
                (
                    pauses.upcast_ref(),
                    "Shortens silences between your words when a recording is saved. The original is kept for a \
                     while, so an edit can bring them back",
                ),
            ] {
                widget.set_sensitive(mic);
                widget.set_tooltip_text(Some(if mic { tip } else { "Only for recordings with a microphone" }));
            }
        }
    };
    show_voice();
    let show_voice = Rc::new(show_voice);
    for button in &audio_btns {
        let show_voice = show_voice.clone();
        button.connect_clicked(move |_| show_voice());
    }
    pause_row.append(&pause_track);
    rec_card.append(&pause_row);

    // An AI agent that helps with recording; see `agent`.
    let agent_row = GtkBox::new(Orientation::Horizontal, 6);
    agent_row.append(&crate::gui::icon("agent", 14));
    let choices = [AgentAccess::Off, AgentAccess::Ask, AgentAccess::Always];
    let (agent_track, _) = {
        let st = state.clone();
        let footer = footer.clone();
        let active = choices.iter().position(|a| *a == settings.agent_access).unwrap_or(1);
        segments(&["No AI agent", "Ask first", "Always"], active, move |i| {
            update(&st, |s| s.agent_access = choices[i]);
            // What was answered before no longer counts.
            let live = st.lock().live.clone();
            live.access.lock().forget();
            footer.set_text(match i {
                0 => "○ AI agents cannot use HyperGSR",
                1 => "✓ An AI agent that wants to help has to ask you first",
                _ => "✓ AI agents on this computer may help you record",
            });
        })
    };
    agent_track.set_hexpand(true);
    set_name(&agent_track, "AI agent");
    agent_track.set_tooltip_text(Some(
        "Lets an AI agent such as Claude Code direct your recording: it runs the teleprompter, watches and listens \
         along, asks for a line again when one went wrong, and makes the edit",
    ));
    agent_row.append(&agent_track);
    let connect_btn = Button::with_label("Copy setup");
    connect_btn.add_css_class("action-chip");
    connect_btn.set_tooltip_text(Some(&format!(
        "Copies the command that connects Claude Code. Other agents: add the MCP server that this runs.\n{}",
        crate::shortcuts::mcp_command()
    )));
    {
        let footer = footer.clone();
        connect_btn.connect_clicked(move |btn| {
            btn.clipboard().set_text(&crate::shortcuts::mcp_command());
            footer.set_text("✓ Copied. Paste it in a terminal once, then ask Claude Code to direct your recording");
        });
    }
    agent_row.append(&connect_btn);
    rec_card.append(&agent_row);

    // Instant replay keeps the last seconds on disk, ready to save.
    let replay_row = GtkBox::new(Orientation::Horizontal, 6);
    replay_row.append(&crate::gui::icon("replay", 14));
    let replay_idx = match settings.replay_sec {
        0 => 0,
        1..=60 => 1,
        _ => 2,
    };
    let (replay_track, _) = {
        let st = state.clone();
        let footer = footer.clone();
        segments(&["No replay", "Last 30 s", "Last 2 min"], replay_idx, move |i| {
            let sec = [0, 30, 120][i];
            update(&st, |s| s.replay_sec = sec);
            footer.set_text(&if sec == 0 {
                "○ Instant replay off".to_string()
            } else {
                format!("✓ The Replay button keeps the last {} on hand to save as a clip", if sec == 30 { "30 seconds" } else { "2 minutes" })
            });
        })
    };
    replay_track.set_hexpand(true);
    set_name(&replay_track, "Instant replay");
    replay_track.set_tooltip_text(Some(
        "Instant replay records continuously into a small buffer; Save clip writes the last \
         seconds to a video, as captured",
    ));
    replay_row.append(&replay_track);
    rec_card.append(&replay_row);

    // A countdown on the running capture, cut from the video afterwards.
    let countdown_row = GtkBox::new(Orientation::Horizontal, 6);
    countdown_row.append(&crate::gui::icon("timer", 14));
    let countdown_idx = match settings.countdown_sec {
        0 => 0,
        1..=3 => 1,
        _ => 2,
    };
    let (countdown_track, _) = {
        let st = state.clone();
        let footer = footer.clone();
        segments(&["No countdown", "3 s", "5 s"], countdown_idx, move |i| {
            let sec = [0, 3, 5][i];
            update(&st, |s| s.countdown_sec = sec);
            footer.set_text(&if sec == 0 {
                "○ Recording starts at once".to_string()
            } else {
                format!("✓ Recording starts after a {sec}-second countdown; press Stop during it to cancel")
            });
        })
    };
    countdown_track.set_hexpand(true);
    set_name(&countdown_track, "Countdown");
    countdown_track.set_tooltip_text(Some("Counts down on the bar once the screen share is running"));
    countdown_row.append(&countdown_track);
    let hide_btn = switch(state, footer, "Hide bar", |s| &mut s.hide_while_recording, [
        "○ The bar stays on screen while recording".to_string(),
        format!(
            "✓ The bar hides while recording; {} stops, {} pauses",
            crate::shortcuts::DEFAULT_LABEL,
            crate::shortcuts::PAUSE_LABEL
        ),
    ]);
    hide_btn.set_tooltip_text(Some(&format!(
        "Hides this bar while recording so it is not in the video. {} stops and {} pauses \
         (the bar comes back while paused), or use the notification's buttons",
        crate::shortcuts::DEFAULT_LABEL,
        crate::shortcuts::PAUSE_LABEL
    )));
    countdown_row.append(&hide_btn);
    rec_card.append(&countdown_row);

    // Start/stop and pause from anywhere with desktop keybindings.
    let shortcut_row = GtkBox::new(Orientation::Horizontal, 6);
    shortcut_row.append(&crate::gui::icon("shortcut", 14));
    let shortcut_lbl = Label::new(Some(&format!(
        "Record {}  ·  Pause {}  ·  Camera {}  ·  Retake {}  ·  AI {}",
        crate::shortcuts::DEFAULT_LABEL,
        crate::shortcuts::PAUSE_LABEL.trim_start_matches("Ctrl+Alt+"),
        crate::shortcuts::CAMERA_LABEL.trim_start_matches("Ctrl+Alt+"),
        crate::shortcuts::RETAKE_LABEL.trim_start_matches("Ctrl+Alt+"),
        crate::shortcuts::ASK_LABEL.trim_start_matches("Ctrl+Alt+")
    )));
    shortcut_lbl.add_css_class("panel-hint");
    shortcut_lbl.set_hexpand(true);
    shortcut_lbl.set_halign(Align::Start);
    shortcut_row.append(&shortcut_lbl);
    let ready = crate::shortcuts::all_installed();
    let shortcut_btn = icon_button(if ready { "check" } else { "keyboard" }, if ready { "Ready" } else { "Set up" });
    shortcut_btn.add_css_class(if ready { "toggle-chip-on" } else { "action-chip" });
    shortcut_btn.set_tooltip_text(Some(&format!(
        "Adds {} (start / stop), {} (pause), {} (camera), {} (say the line again), and {} (ask the AI) to your \
         desktop shortcuts. Start / stop runs: {}",
        crate::shortcuts::DEFAULT_LABEL,
        crate::shortcuts::PAUSE_LABEL,
        crate::shortcuts::CAMERA_LABEL,
        crate::shortcuts::RETAKE_LABEL,
        crate::shortcuts::ASK_LABEL,
        crate::shortcuts::toggle_command()
    )));
    {
        let footer = footer.clone();
        shortcut_btn.connect_clicked(move |btn| match crate::shortcuts::install() {
            Ok(msg) => {
                set_btn_text(btn, "Ready");
                btn.remove_css_class("action-chip");
                btn.add_css_class("toggle-chip-on");
                footer.set_text(&format!("✓ {msg}"));
            }
            Err(err) => footer.set_text(&format!("{err:#}")),
        });
    }
    shortcut_row.append(&shortcut_btn);
    rec_card.append(&shortcut_row);

    // Where recordings are saved.
    let folder_row = GtkBox::new(Orientation::Horizontal, 6);
    folder_row.append(&crate::gui::icon("folder", 15));
    let folder_lbl = Label::new(Some(&format!("Save to  {}", display_dir(&settings.recordings_dir()))));
    folder_lbl.add_css_class("panel-hint");
    folder_lbl.set_hexpand(true);
    folder_lbl.set_halign(Align::Start);
    folder_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    folder_lbl.set_tooltip_text(Some(&settings.recordings_dir().display().to_string()));
    folder_row.append(&folder_lbl);
    let folder_btn = icon_button("folder", "Change…");
    folder_btn.add_css_class("action-chip");
    {
        let st = state.clone();
        let footer = footer.clone();
        let folder_lbl = folder_lbl.clone();
        folder_btn.connect_clicked(move |btn| {
            let dialog = gtk4::FileDialog::builder()
                .title("Save recordings to")
                .modal(true)
                .initial_folder(&gtk4::gio::File::for_path(st.lock().videos_dir.clone()))
                .build();
            let parent = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
            let st = st.clone();
            let footer = footer.clone();
            let folder_lbl = folder_lbl.clone();
            dialog.select_folder(parent.as_ref(), gtk4::gio::Cancellable::NONE, move |res| {
                let Some(dir) = res.ok().and_then(|f| f.path()) else {
                    return;
                };
                if let Err(err) = check_writable(&dir) {
                    footer.set_text(&format!("Can't save there: {err}"));
                    return;
                }
                let default = crate::bundled::home_dir().join("Videos");
                update(&st, |s| s.save_dir = (dir != default).then(|| dir.clone()));
                st.lock().videos_dir = dir.clone();
                folder_lbl.set_text(&format!("Save to  {}", display_dir(&dir)));
                folder_lbl.set_tooltip_text(Some(&dir.display().to_string()));
                footer.set_text(&format!("✓ Recordings will be saved to {}", display_dir(&dir)));
            });
        });
    }
    folder_row.append(&folder_btn);
    rec_card.append(&folder_row);
    column.append(&rec_card);

    // ---------------------------------------------------------------------
    // Background
    // ---------------------------------------------------------------------
    let bg_card = GtkBox::new(Orientation::Vertical, 6);
    bg_card.add_css_class("bento-card");
    bg_card.append(&caption("PRESENTATION BACKGROUND"));

    let swatch_row = GtkBox::new(Orientation::Horizontal, 2);
    let mut swatches = vec![swatch("No background", |cr, w, h| {
        // "None": a crossed-out frame.
        cr.set_source_rgba(0.5, 0.5, 0.55, 0.25);
        cr.paint().ok();
        cr.set_source_rgba(0.9, 0.3, 0.35, 0.9);
        cr.set_line_width(1.6);
        cr.move_to(3.0, h - 3.0);
        cr.line_to(w - 3.0, 3.0);
        cr.stroke().ok();
    })];
    for preset in PRESETS {
        let (a, b) = swatch_colors(preset);
        let glow = preset.glows.first().map(|g| g.3);
        let btn = swatch(preset.name, move |cr, w, h| {
            let grad = gtk4::cairo::LinearGradient::new(0.0, 0.0, w, h);
            grad.add_color_stop_rgb(0.0, a[0], a[1], a[2]);
            grad.add_color_stop_rgb(1.0, b[0], b[1], b[2]);
            cr.set_source(&grad).ok();
            cr.paint().ok();
            if let Some(g) = glow {
                let rad = gtk4::cairo::RadialGradient::new(w * 0.2, h * 0.2, 0.0, w * 0.2, h * 0.2, w * 0.7);
                let c = |v: u8| v as f64 / 255.0;
                rad.add_color_stop_rgba(0.0, c(g[0]), c(g[1]), c(g[2]), 0.6);
                rad.add_color_stop_rgba(1.0, c(g[0]), c(g[1]), c(g[2]), 0.0);
                cr.set_source(&rad).ok();
                cr.paint().ok();
            }
        });
        swatches.push(btn);
    }
    let image_btn = swatch("Your own image…", |cr, w, h| {
        cr.set_source_rgba(0.5, 0.5, 0.55, 0.25);
        cr.paint().ok();
        cr.set_source_rgba(0.52, 0.55, 0.66, 0.95);
        cr.move_to(4.0, h - 4.0);
        cr.line_to(w * 0.42, h * 0.38);
        cr.line_to(w * 0.62, h * 0.62);
        cr.line_to(w * 0.75, h * 0.48);
        cr.line_to(w - 4.0, h - 4.0);
        cr.close_path();
        cr.fill().ok();
    });
    swatches.push(image_btn);
    for b in &swatches {
        swatch_row.append(b);
    }
    let image_idx = swatches.len() - 1;
    let active = match &settings.background.kind {
        BackgroundKind::None => 0,
        BackgroundKind::Preset(i) => i + 1,
        BackgroundKind::Image(_) => image_idx,
    };
    set_active_swatch(&swatches, Some(active));
    bg_card.append(&swatch_row);

    for (idx, btn) in swatches.iter().enumerate() {
        let st = state.clone();
        let footer = footer.clone();
        let all = swatches.clone();
        btn.connect_clicked(move |btn| {
            if idx == image_idx {
                let dialog = gtk4::FileDialog::builder().title("Background image").modal(true).build();
                let filter = gtk4::FileFilter::new();
                filter.set_name(Some("Images"));
                for mime in ["image/png", "image/jpeg"] {
                    filter.add_mime_type(mime);
                }
                let filters = gtk4::gio::ListStore::new::<gtk4::FileFilter>();
                filters.append(&filter);
                dialog.set_filters(Some(&filters));
                let parent = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
                let st = st.clone();
                let footer = footer.clone();
                let all = all.clone();
                dialog.open(parent.as_ref(), gtk4::gio::Cancellable::NONE, move |res| {
                    let Some(path) = res.ok().and_then(|f| f.path()) else {
                        return;
                    };
                    match adopt_background_image(&path) {
                        Ok(dest) => {
                            update(&st, |s| s.background.kind = BackgroundKind::Image(dest));
                            set_active_swatch(&all, Some(image_idx));
                            footer.set_text("✓ Using your image as the background");
                        }
                        Err(err) => footer.set_text(&format!("Could not use that image: {err}")),
                    }
                });
                return;
            }
            let kind = if idx == 0 { BackgroundKind::None } else { BackgroundKind::Preset(idx - 1) };
            update(&st, |s| s.background.kind = kind);
            set_active_swatch(&all, Some(idx));
            footer.set_text(&if idx == 0 {
                "○ No background: the recording fills the frame".to_string()
            } else {
                format!("✓ Background: {}", PRESETS[idx - 1].name)
            });
        });
    }

    let frame_row = GtkBox::new(Orientation::Horizontal, 6);
    let padding_idx = match settings.background.padding {
        p if p < 0.045 => 0,
        p if p < 0.08 => 1,
        _ => 2,
    };
    let (pad_track, _) = {
        let st = state.clone();
        let footer = footer.clone();
        segments(&["Tight", "Balanced", "Roomy"], padding_idx, move |i| {
            let (padding, name) = [(0.035, "Tight"), (0.06, "Balanced"), (0.10, "Roomy")][i];
            update(&st, |s| s.background.padding = padding);
            footer.set_text(&format!("✓ Padding: {name}"));
        })
    };
    pad_track.set_hexpand(true);
    set_name(&pad_track, "Space around the recording");
    let shadow_btn = switch(state, footer, "Shadow", |s| &mut s.background.shadow, [
        "○ No shadow".to_string(),
        "✓ The recording casts a shadow on the background".to_string(),
    ]);
    frame_row.append(&pad_track);
    frame_row.append(&shadow_btn);
    bg_card.append(&frame_row);
    column.append(&bg_card);
    column
}
