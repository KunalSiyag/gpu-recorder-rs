//! The editor window: cuts a recording, changes its layouts and its looks,
//! and saves the result as a new video. The recording itself is never
//! changed.
//!
//! What is cut and why is decided in `edit`, which an AI agent uses, too;
//! the picture and the sound come from `preview`, the time line is
//! `timeline`. Files are only read on other threads: this window opens at
//! once and fills up as they answer.

use crate::backgrounds::{render_canvas, ContentRect, PRESETS};
use crate::edit::{finished_time, Cut, Edits, Shown, Take, REACH};
use crate::gui::{draw_rounded_rect, icon_button, set_active_segment};
use crate::preview::{News, Preview, Shot};
use crate::scene;
use crate::settings::{Aspect, BackgroundKind, BackgroundSettings, CameraLayout, ExportFormat};
use crate::speech::{Pace, Span};
use crate::studio_panel::{segments, set_active_swatch, swatch, ROOMS};
use crate::studio_render::{Rendered, CANCELLED};
use crate::timeline::{clock, Act, Grip, Strip, Thumb, ThumbKey, THUMB_H, THUMB_SEC};
use gtk4::cairo::{Context, FontSlant, FontWeight, Format, ImageSurface};
use gtk4::prelude::*;
use gtk4::{Align, Application, Box as GtkBox, Button, DrawingArea, Label, Orientation};
use parking_lot::{Condvar, Mutex};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

const EDITOR_CSS: &str = r#"
window.editor-window { background-color: #0c0e13; color: #e4e4e7; }
headerbar.editor-header {
    background-color: #0c0e13;
    background-image: none;
    color: #e4e4e7;
    box-shadow: none;
    border-bottom: 1px solid rgba(255, 255, 255, 0.06);
    min-height: 42px;
}
headerbar.editor-header .title { font-weight: 650; color: #f1f5f9; }
.editor-root { padding: 14px 16px 10px 16px; }
.editor-time { font-feature-settings: "tnum"; font-size: 15px; font-weight: 650; color: #f1f5f9; }
.editor-total { font-feature-settings: "tnum"; font-size: 12.5px; color: #aab3c0; }
.editor-note { font-size: 11.5px; color: #8b93a1; }
.editor-status { font-size: 12px; color: #aab3c0; }
.editor-side { padding: 12px 14px; }
button.editor-tool { padding: 4px 11px; border-radius: 9px; }
button.editor-tool:disabled { opacity: 0.45; }
button.editor-cut { background-color: rgba(251, 113, 133, 0.16); border-color: rgba(251, 113, 133, 0.45); color: #fecdd3; }
button.editor-cut:hover { background-color: rgba(251, 113, 133, 0.28); color: #ffffff; }
button.editor-cut:disabled {
    background-color: rgba(255, 255, 255, 0.06);
    border-color: rgba(255, 255, 255, 0.08);
    color: #e4e4e7;
}
.editor-side box:disabled, .editor-side button:disabled { opacity: 0.5; }
.editor-side box:disabled button:disabled { opacity: 1; }
button.export-btn {
    background-image: none;
    background-color: #f4f4f5;
    border-color: transparent;
    color: #0c0e13;
    font-weight: 650;
    padding: 5px 18px;
}
button.export-btn:hover { background-color: #ffffff; color: #0c0e13; }
button.export-btn:disabled { opacity: 0.5; }
popover.editor-keys contents {
    font-family: "Inter Variable", "Inter", sans-serif;
    background-color: #161922;
    border: 1px solid rgba(255, 255, 255, 0.12);
    border-radius: 12px;
    padding: 14px 18px;
    color: #cbd2dc;
}
popover.editor-keys > arrow { background-color: #161922; border: 1px solid rgba(255, 255, 255, 0.12); }
popover.editor-keys .key { font-weight: 650; color: #f1f5f9; }
popover.editor-keys label { font-size: 12px; }
menubutton.editor-tool > button { padding: 4px 11px; border-radius: 9px; }
progressbar.editor-progress trough {
    border: none;
    min-height: 6px;
    border-radius: 3px;
    background-color: rgba(255, 255, 255, 0.08);
}
progressbar.editor-progress progress {
    border: none;
    margin: 0;
    min-height: 6px;
    border-radius: 3px;
    background-color: #fbbf24;
}
"#;

const HOW_TO: &str = "Drag across the time line to select a part, then press X to cut it. Click a cut to put it back.";
const KEYS: [(&str, &str); 17] = [
    ("Space", "Play and pause"),
    ("← →", "One picture back or on"),
    ("Shift ← →", "One second back or on"),
    ("↑ ↓", "To the cut, mark, or new layout before or after"),
    ("Home End", "To the first or last picture"),
    ("J K L", "Back 2 seconds, stop, play (again: faster)"),
    ("S", "Start to select here, then move on"),
    ("D", "Select the line said here (again: the next one, too)"),
    ("X", "Cut out what is selected"),
    ("R", "Put back the cut that is here"),
    ("I O", "The video begins or ends here"),
    ("Esc", "Select nothing"),
    ("+ −", "Larger or smaller time line"),
    ("Ctrl Z", "Undo"),
    ("Ctrl Shift Z", "Redo"),
    ("Ctrl E", "Export"),
    ("Ctrl O", "Open another video"),
];
const PACES_TIP: &str = "What becomes of long pauses: they stay, they shrink to a breath, or to almost nothing";
const EXPORT_TIP: &str = "Saves a new video beside the recording, which stays as it is (Ctrl+E)";
const PACES: [Pace; 3] = [Pace::Off, Pace::Natural, Pace::Tight];
const ASPECTS: [Aspect; 4] = [Aspect::Original, Aspect::Wide, Aspect::Vertical, Aspect::Square];
const FORMATS: [ExportFormat; 3] = [ExportFormat::Mp4, ExportFormat::WebM, ExportFormat::Gif];
const SPEEDS: [f64; 3] = [1.0, 1.5, 2.0];
/// A shorter video than this is a slip of the hand.
const SHORTEST_VIDEO: f64 = 0.2;
/// Changes that can be undone.
const MOST_UNDO: usize = 500;

fn load_css() {
    thread_local! { static LOADED: Cell<bool> = const { Cell::new(false) }; }
    if LOADED.with(|l| l.replace(true)) {
        return;
    }
    let provider = gtk4::CssProvider::new();
    provider.load_from_data(EDITOR_CSS);
    if let Some(display) = gdk4::Display::default() {
        gtk4::style_context_add_provider_for_display(&display, &provider, gtk4::STYLE_PROVIDER_PRIORITY_USER + 2);
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

// ------------------------------------------------- what other threads do

/// What the other threads have for the window.
enum Event {
    Opened(Box<Opened>),
    Failed(String),
    /// Loudness of moments of the take.
    Levels(Vec<(f64, f32)>),
    /// The sound was read to the end.
    Heard,
    NoWebM,
    Thumb(Thumb),
    Preview(News),
}

struct Opened {
    take: Take,
    /// It was made from the recording that is opened instead.
    export: Option<PathBuf>,
    edits: Option<Edits>,
    /// The recording's own background, if it is a picture.
    image: Option<Vec<u8>>,
}

/// The recording that `file` was exported from, going by its name.
fn exported_from(file: &Path) -> Option<PathBuf> {
    let stem = file.file_stem()?.to_str()?;
    // A second export is called `-edit-2`.
    let unnumbered = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    let unnumbered = unnumbered.strip_suffix('-').filter(|s| s.len() + 1 < stem.len()).unwrap_or(stem);
    let name = ["-edit", "-wide", "-vertical", "-square"].iter().find_map(|tag| unnumbered.strip_suffix(tag))?;
    Some(file.with_file_name(format!("{name}.mp4")))
}

/// Reads `file` for the window.
fn load(file: PathBuf, tell: UnboundedSender<Event>) {
    // An export is flat; its recording can still be edited in full.
    let from = exported_from(&file).filter(|f| f.is_file() && crate::project::find(f).is_some());
    let export = from.is_some().then(|| file.clone());
    let file = from.unwrap_or(file);
    let take = match Take::open(&file) {
        Ok(take) => take,
        Err(err) => {
            // The path is in the title already.
            let _ = tell.send(Event::Failed(format!("{} cannot be opened: {}", file_name(&file), err.root_cause())));
            return;
        }
    };
    let image = match take.as_saved().background {
        kind @ BackgroundKind::Image(_) => small_background(&kind),
        _ => None,
    };
    let edits = take.kept_edits();
    let _ = tell.send(Event::Opened(Box::new(Opened { take, export, edits, image })));
    if !crate::ffmpeg::writes_webm() {
        let _ = tell.send(Event::NoWebM);
    }
}

/// Reads the take's sound, handing over what there is as it goes.
fn listen(take: &Take, tell: &UnboundedSender<Event>) {
    let (mut at, mut ready, mut sent) = (0, Vec::new(), Instant::now());
    take.listen(|levels| {
        ready.extend(take.placed(at, levels));
        at += levels.len();
        // The whole time line is drawn anew for each of these.
        if sent.elapsed() > Duration::from_millis(250) {
            let _ = tell.send(Event::Levels(std::mem::take(&mut ready)));
            sent = Instant::now();
        }
        // The window may be closed long before an hour of sound is read.
        !tell.is_closed()
    });
    let _ = tell.send(Event::Levels(ready));
    let _ = tell.send(Event::Heard);
}

/// Fetches pictures for the time line, a few at a time.
struct Thumbs(Arc<(Mutex<Queue>, Condvar)>);

#[derive(Default)]
struct Queue {
    wanted: Vec<ThumbKey>,
    /// Being fetched, or not to be had.
    taken: Vec<ThumbKey>,
    closed: bool,
}

impl Thumbs {
    fn new(take: &Arc<Take>, tell: &UnboundedSender<Event>) -> Self {
        let queue: Arc<(Mutex<Queue>, Condvar)> = Arc::default();
        for _ in 0..3 {
            let (queue, take, tell) = (queue.clone(), take.clone(), tell.clone());
            std::thread::spawn(move || loop {
                let mut q = queue.0.lock();
                let key = loop {
                    if q.closed {
                        return;
                    }
                    if let Some(i) = q.wanted.iter().position(|k| !q.taken.contains(k)) {
                        break q.wanted.remove(i);
                    }
                    queue.1.wait(&mut q);
                };
                q.taken.push(key);
                drop(q);
                if let Some(thumb) = thumbnail(&take, key) {
                    let _ = tell.send(Event::Thumb(thumb));
                    queue.0.lock().taken.retain(|k| *k != key);
                }
            });
        }
        Self(queue)
    }

    /// Fetches these from now on, and no others.
    fn want(&self, keys: Vec<ThumbKey>) {
        self.0 .0.lock().wanted = keys;
        self.0 .1.notify_all();
    }
}

impl Drop for Thumbs {
    fn drop(&mut self) {
        self.0 .0.lock().closed = true;
        self.0 .1.notify_all();
    }
}

/// A picture from the part of the take that `key` stands for: the nearest
/// one that can be decoded by itself.
fn thumbnail(take: &Take, key: ThumbKey) -> Option<Thumb> {
    let middle = (key.0 as f64 + 0.5) * THUMB_SEC;
    let t = take.timeline.capture(middle.min(take.duration - 0.1).max(0.0));
    let camera = take.project.as_ref().and_then(|p| p.job.webcam.as_ref()).filter(|_| key.1);
    let (file, at, mirror) = match camera {
        Some(clip) => (clip.path.as_path(), clip.moment(t)?.max(0.0), clip.mirror),
        None => (take.source(), take.info.video_start_sec + t, false),
    };
    let shown = format!("max(2,round(dar*{THUMB_H}/2)*2)");
    let filter = format!("scale='{shown}':{THUMB_H}:flags=area{}", if mirror { ",hflip" } else { "" });
    let mut cmd = crate::ffmpeg::command();
    cmd.args(["-loglevel", "error", "-threads", "1"]);
    if take.project.is_some() {
        // The recorder's own files state everything up front.
        cmd.args(["-probesize", "32768", "-analyzeduration", "0"]);
    }
    let out = cmd
        .args(["-noaccurate_seek", "-ss", &format!("{at:.3}"), "-i"])
        .arg(file)
        .args(["-map", "0:v:0", "-frames:v", "1", "-vf", &filter, "-f", "rawvideo", "-pix_fmt", "bgr0", "pipe:1"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let w = out.stdout.len() / THUMB_H / 4;
    (w > 1 && out.stdout.len() == w * THUMB_H * 4).then_some(Thumb { key, size: (w, THUMB_H), rows: out.stdout })
}

/// Size of a background drawn on its button, twice what is shown.
const SWATCH: (usize, usize) = (64, 44);

/// A small picture of a background, in BGRx.
fn small_background(kind: &BackgroundKind) -> Option<Vec<u8>> {
    let settings = BackgroundSettings { kind: kind.clone(), shadow: false, ..Default::default() };
    let mut rows = render_canvas(&settings, SWATCH.0, SWATCH.1, &ContentRect::full(SWATCH.0, SWATCH.1)).ok()?;
    rows.as_chunks_mut::<4>().0.iter_mut().for_each(|px| px.swap(0, 2));
    Some(rows)
}

fn surface(rows: Vec<u8>, (w, h): (usize, usize)) -> Option<ImageSurface> {
    let stride = Format::Rgb24.stride_for_width(w as u32).ok()?;
    ImageSurface::create_for_data(rows, Format::Rgb24, w as i32, h as i32, stride).ok()
}

// ------------------------------------------------------------ the window

/// A captioned row of the side panel.
fn section(caption: &str, content: &impl IsA<gtk4::Widget>) -> GtkBox {
    let column = GtkBox::new(Orientation::Vertical, 5);
    let label = Label::new(Some(caption));
    label.add_css_class("section-cap");
    label.set_xalign(0.0);
    column.append(&label);
    column.append(content);
    column
}

fn tool(icon: &str, label: &str, tip: &str) -> Button {
    let button = icon_button(icon, label);
    button.add_css_class("editor-tool");
    button.set_tooltip_text(Some(tip));
    button
}

fn text_tool(label: &str, tip: &str) -> Button {
    let button = Button::with_label(label);
    button.add_css_class("editor-tool");
    button.set_tooltip_text(Some(tip));
    button
}

fn set_chip(button: &Button, label: &str, on: bool) {
    button.set_label(&format!("{} {label}", if on { "●" } else { "○" }));
    for class in ["toggle-chip", "toggle-chip-on"] {
        button.remove_css_class(class);
    }
    button.add_css_class(if on { "toggle-chip-on" } else { "toggle-chip" });
}

/// The parts of the window that change.
struct Controls {
    title: Label,
    open: Button,
    undo: Button,
    redo: Button,
    export: Button,
    play: Button,
    play_icon: gtk4::Image,
    speed: Button,
    time: Label,
    total: Label,
    cut: Button,
    start: Button,
    end: Button,
    closer: Button,
    wider: Button,
    side: GtkBox,
    paces: (GtkBox, Vec<Button>),
    camera: GtkBox,
    layouts: Vec<Button>,
    room: GtkBox,
    rooms: Vec<Button>,
    follow: Button,
    aspects: Vec<Button>,
    formats: Vec<Button>,
    backgrounds: GtkBox,
    zoom: Button,
    clicks: Button,
    reset: Button,
    note: Label,
    status: Label,
    progress: gtk4::ProgressBar,
    cancel: Button,
    show: Button,
    keys: gtk4::MenuButton,
}

struct Editor {
    app: Application,
    window: gtk4::Window,
    root: GtkBox,
    file: RefCell<PathBuf>,
    tell: UnboundedSender<Event>,
    take: RefCell<Option<Arc<Take>>>,
    preview: RefCell<Option<Preview>>,
    thumbs: RefCell<Option<Thumbs>>,
    edits: RefCell<Option<Edits>>,
    shown: RefCell<Option<Shown>>,
    undo: RefCell<Vec<Edits>>,
    redo: RefCell<Vec<Edits>>,
    /// The edits before what is being dragged now.
    before_drag: RefCell<Option<Edits>>,
    /// Which background each button stands for.
    kinds: RefCell<Vec<(BackgroundKind, Button)>>,
    strip: Rc<Strip>,
    screen: DrawingArea,
    /// The picture on the screen, or why there is none.
    picture: RefCell<Option<ImageSurface>>,
    trouble: RefCell<Option<String>>,
    /// Set while it plays.
    ticking: RefCell<Option<gtk4::TickCallbackId>>,
    speed: Cell<f64>,
    /// The layout that is marked in the side panel.
    layout: Cell<Option<CameraLayout>>,
    /// Where a selection by keyboard began. It goes to the playhead.
    anchor: Cell<Option<f64>>,
    /// The change of layout that was made last, and where it was looked at.
    tried: Cell<Option<(f64, f64)>>,
    /// Counts size changes, to paint for the last one only.
    resized: Cell<u32>,
    exporting: RefCell<Option<Arc<AtomicU32>>>,
    exported: RefCell<Option<PathBuf>>,
    ui: Controls,
}

thread_local! {
    /// The open windows. They live here, so that nothing in a window has to
    /// keep itself alive.
    static OPEN: RefCell<Vec<Rc<Editor>>> = const { RefCell::new(Vec::new()) };
    static LAST_EXPORT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// The video that was exported last.
pub fn last_export() -> Option<PathBuf> {
    LAST_EXPORT.with(|l| l.borrow().clone())
}

/// Opens an editor window for `file`.
pub fn open(app: &Application, file: &Path) {
    load_css();
    let same = OPEN.with(|o| o.borrow().iter().find(|e| *e.file.borrow() == file).cloned());
    if let Some(editor) = same {
        editor.window.present();
        return;
    }
    let (tell, mut events) = unbounded_channel();
    let editor = Editor::new(app, file, tell.clone());
    let weak = Rc::downgrade(&editor);
    glib::spawn_future_local(async move {
        while let Some(event) = events.recv().await {
            let Some(editor) = weak.upgrade() else { break };
            editor.hear(event);
        }
    });
    let file = file.to_path_buf();
    std::thread::spawn(move || load(file, tell));
    screenshot(&editor);
    editor.window.present();
    OPEN.with(|o| o.borrow_mut().push(editor));
}

/// For tests and documentation: `HYPERGSR_EDITOR_SHOT=<png>` saves a picture
/// of the window after `HYPERGSR_SCREENSHOT_DELAY_MS`, then quits.
fn screenshot(editor: &Editor) {
    let Ok(path) = std::env::var("HYPERGSR_EDITOR_SHOT") else { return };
    let delay = std::env::var("HYPERGSR_SCREENSHOT_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(2500);
    let (root, window, app) = (editor.root.clone(), editor.window.clone(), editor.app.clone());
    glib::timeout_add_local_once(Duration::from_millis(delay), move || {
        crate::gui::save_widget_png(&root, &window, &path);
        app.quit();
    });
}

impl Editor {
    fn new(app: &Application, file: &Path, tell: UnboundedSender<Event>) -> Rc<Self> {
        let window = gtk4::Window::builder()
            .application(app)
            .title("Edit recording")
            .default_width(1180)
            .default_height(820)
            .build();
        window.add_css_class("editor-window");

        let header = gtk4::HeaderBar::new();
        header.add_css_class("editor-header");
        let title = Label::new(Some(&file_name(file)));
        title.add_css_class("title");
        title.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        header.set_title_widget(Some(&title));
        let open = tool("folder", "Open…", "Edit another video (Ctrl+O)");
        let undo = tool("undo", "", "Undo (Ctrl+Z)");
        let redo = tool("redo", "", "Redo (Ctrl+Shift+Z)");
        let export = icon_button("export", "Export");
        export.add_css_class("export-btn");
        header.pack_start(&open);
        header.pack_start(&undo);
        header.pack_start(&redo);
        header.pack_end(&export);
        window.set_titlebar(Some(&header));

        let root = GtkBox::new(Orientation::Vertical, 10);
        root.add_css_class("editor-root");
        let screen = DrawingArea::new();
        screen.set_hexpand(true);
        screen.set_vexpand(true);
        screen.set_size_request(320, 180);

        // The side panel.
        let side = GtkBox::new(Orientation::Vertical, 11);
        for class in ["bento-card", "editor-side"] {
            side.add_css_class(class);
        }
        side.set_valign(Align::Start);
        let owner = window.downgrade();
        let with = move |act: fn(&Rc<Editor>, usize)| {
            let owner = owner.clone();
            move |i: usize| {
                let window = owner.upgrade();
                let editor = window.and_then(|w| OPEN.with(|o| o.borrow().iter().find(|e| e.window == w).cloned()));
                if let Some(editor) = editor {
                    act(&editor, i);
                }
            }
        };
        let pick_pace = with(|e, i| {
            e.change(|_, edits| edits.pace = PACES[i]);
        });
        let paces = segments(&["Keep", "Shorten", "Tight"], 0, pick_pace);
        let pick_layout = with(|e, i| e.set_layout(CameraLayout::ALL[i]));
        let layouts = segments(&CameraLayout::ALL.map(CameraLayout::label), 0, pick_layout);
        layouts.0.set_tooltip_text(Some("From the playhead to the next change. Drag a change on the time line to move it"));
        let camera = section("CAMERA FROM HERE ON", &layouts.0);
        let pick_room = with(|e, i| {
            e.change(|_, edits| edits.blur = ROOMS[i]);
        });
        let rooms = segments(&["As it is", "Soft", "Strong"], 0, pick_room);
        rooms.0.set_hexpand(true);
        rooms.0.set_tooltip_text(Some("How much the room behind you is blurred"));
        let follow = Button::new();
        set_chip(&follow, "Follow face", false);
        follow.set_tooltip_text(Some("Keeps your face in the right place of the picture, and moves along when you do"));
        let room_row = GtkBox::new(Orientation::Horizontal, 6);
        room_row.append(&rooms.0);
        room_row.append(&follow);
        let room = section("BLUR BEHIND YOU", &room_row);
        let pick_aspect = with(|e, i| {
            e.change(|_, edits| edits.aspect = ASPECTS[i]);
        });
        // U+2236 RATIO: `segments` reads "a:b" as an icon and a label.
        let aspects = segments(&["Original", "16\u{2236}9", "9\u{2236}16", "1\u{2236}1"], 0, pick_aspect);
        let pick_format = with(|e, i| {
            e.change(|_, edits| edits.format = FORMATS[i]);
        });
        let formats = segments(&["MP4", "WebM", "GIF"], 0, pick_format);
        formats.1[0].set_tooltip_text(Some("Plays everywhere"));
        formats.1[1].set_tooltip_text(Some("For the web"));
        formats.1[2].set_tooltip_text(Some("Silent, 15 pictures a second"));
        let backgrounds = GtkBox::new(Orientation::Horizontal, 1);
        let chips = GtkBox::new(Orientation::Horizontal, 6);
        let (zoom, clicks) = (Button::new(), Button::new());
        set_chip(&zoom, "Auto zoom", false);
        set_chip(&clicks, "Click rings", false);
        zoom.set_tooltip_text(Some("Moves in on what you do on the screen"));
        clicks.set_tooltip_text(Some("Shows a ring where you click"));
        let reset = Button::with_label("Start over");
        reset.add_css_class("action-chip");
        reset.set_tooltip_text(Some("Back to the video as it was saved"));
        reset.set_hexpand(true);
        reset.set_halign(Align::End);
        for chip in [&zoom, &clicks, &reset] {
            chips.append(chip);
        }
        let note = Label::new(None);
        note.add_css_class("editor-note");
        note.set_xalign(0.0);
        note.set_wrap(true);
        note.set_max_width_chars(40);
        note.set_visible(false);
        side.append(&section("PAUSES", &paces.0));
        side.append(&camera);
        side.append(&room);
        side.append(&section("SHAPE", &aspects.0));
        side.append(&section("BACKGROUND", &backgrounds));
        side.append(&section("SAVE AS", &formats.0));
        side.append(&chips);
        side.append(&note);
        let scroll = gtk4::ScrolledWindow::new();
        scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        scroll.set_child(Some(&side));
        // The rest is for the picture, whatever the buttons in here ask for.
        scroll.set_hexpand(false);
        scroll.set_size_request(357, -1);
        let top = GtkBox::new(Orientation::Horizontal, 14);
        top.append(&screen);
        top.append(&scroll);
        root.append(&top);

        // The row under the picture.
        let play = Button::new();
        let play_icon = crate::gui::icon("play", 17);
        play.set_child(Some(&play_icon));
        play.add_css_class("editor-tool");
        play.set_tooltip_text(Some("Play (Space)"));
        let speed = text_tool("1×", "How fast it plays (L while it plays)");
        let time = Label::new(Some("0:00.0"));
        time.add_css_class("editor-time");
        time.set_margin_start(6);
        let total = Label::new(None);
        total.add_css_class("editor-total");
        let cut = tool("cut", "Cut", "Cut out the selected part (X)");
        cut.add_css_class("editor-cut");
        let start = tool("trim", "Start here", "The video begins at the playhead (I)");
        let end = tool("trim", "End here", "The video ends at the playhead (O)");
        let wider = text_tool("−", "Show more of the time line (−, or Ctrl and scroll)");
        wider.set_margin_start(10);
        let closer = text_tool("+", "Show less of the time line, but larger (+, or Ctrl and scroll)");
        let tools = GtkBox::new(Orientation::Horizontal, 7);
        for widget in [play.upcast_ref::<gtk4::Widget>(), speed.upcast_ref(), time.upcast_ref(), total.upcast_ref()] {
            tools.append(widget);
        }
        let gap = GtkBox::new(Orientation::Horizontal, 0);
        gap.set_hexpand(true);
        tools.append(&gap);
        for button in [&cut, &start, &end, &wider, &closer] {
            tools.append(button);
        }
        root.append(&tools);
        let strip = Strip::new();
        root.append(&strip.area);

        let bottom = GtkBox::new(Orientation::Horizontal, 10);
        bottom.set_size_request(-1, 34);
        let status = Label::new(Some("Opening…"));
        status.add_css_class("editor-status");
        status.set_hexpand(true);
        status.set_xalign(0.0);
        status.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        let progress = gtk4::ProgressBar::new();
        progress.add_css_class("editor-progress");
        progress.set_visible(false);
        progress.set_valign(Align::Center);
        progress.set_size_request(180, -1);
        let cancel = tool("close", "Cancel", "Stop saving; nothing is kept of it");
        cancel.set_visible(false);
        let show = tool("folder", "Show", "Open the folder it is in");
        show.set_visible(false);
        let table = gtk4::Grid::new();
        table.set_column_spacing(18);
        table.set_row_spacing(5);
        for (row, (key, what)) in KEYS.into_iter().enumerate() {
            for (column, text) in [key, what].into_iter().enumerate() {
                let label = Label::new(Some(text));
                label.set_xalign(0.0);
                if column == 0 {
                    label.add_css_class("key");
                }
                table.attach(&label, column as i32, row as i32, 1, 1);
            }
        }
        let popover = gtk4::Popover::new();
        popover.add_css_class("editor-keys");
        popover.set_child(Some(&table));
        let keys = gtk4::MenuButton::new();
        keys.set_child(Some(&Label::new(Some("Keys"))));
        keys.add_css_class("editor-tool");
        keys.set_direction(gtk4::ArrowType::Up);
        keys.set_popover(Some(&popover));
        keys.set_tooltip_text(Some("Everything the keyboard does here (F1)"));
        let row: [&gtk4::Widget; 5] =
            [status.upcast_ref(), progress.upcast_ref(), cancel.upcast_ref(), show.upcast_ref(), keys.upcast_ref()];
        for widget in row {
            bottom.append(widget);
        }
        root.append(&bottom);
        window.set_child(Some(&root));

        let ui = Controls {
            title, open, undo, redo, export, play, play_icon, speed, time, total, cut, start, end, closer, wider, side,
            paces, camera, layouts: layouts.1, room, rooms: rooms.1, follow, aspects: aspects.1, formats: formats.1, backgrounds, zoom, clicks, reset,
            note, status, progress, cancel, show, keys,
        };
        let editor = Rc::new(Self {
            app: app.clone(),
            window,
            root,
            file: RefCell::new(file.to_path_buf()),
            tell,
            take: RefCell::default(),
            preview: RefCell::default(),
            thumbs: RefCell::default(),
            edits: RefCell::default(),
            shown: RefCell::default(),
            undo: RefCell::default(),
            redo: RefCell::default(),
            before_drag: RefCell::default(),
            kinds: RefCell::default(),
            strip,
            screen,
            picture: RefCell::default(),
            trouble: RefCell::default(),
            ticking: RefCell::default(),
            speed: Cell::new(1.0),
            layout: Cell::default(),
            anchor: Cell::default(),
            tried: Cell::default(),
            resized: Cell::new(0),
            exporting: RefCell::default(),
            exported: RefCell::default(),
            ui,
        });
        editor.connect();
        editor.refresh_tools();
        editor
    }

    fn connect(self: &Rc<Self>) {
        let on = |button: &Button, act: fn(&Rc<Editor>)| {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(editor) = weak.upgrade() {
                    act(&editor);
                }
            });
        };
        let ui = &self.ui;
        on(&ui.open, Self::choose_file);
        on(&ui.undo, Self::undo);
        on(&ui.redo, Self::redo);
        on(&ui.export, Self::export);
        on(&ui.play, Self::toggle_play);
        on(&ui.speed, Self::next_speed);
        on(&ui.cut, Self::cut);
        on(&ui.start, |e| e.set_end_here(true));
        on(&ui.end, |e| e.set_end_here(false));
        on(&ui.closer, |e| e.strip.zoom(0.6, None));
        on(&ui.wider, |e| e.strip.zoom(1.0 / 0.6, None));
        on(&ui.zoom, |e| {
            e.change(|_, edits| edits.auto_zoom = !edits.auto_zoom);
        });
        on(&ui.clicks, |e| {
            e.change(|_, edits| edits.clicks = !edits.clicks);
        });
        on(&ui.follow, |e| {
            e.change(|_, edits| edits.follow_face = !edits.follow_face);
        });
        on(&ui.reset, |e| {
            e.change(|take, edits| *edits = take.as_saved());
            e.say("As it was saved. Ctrl+Z brings your edits back.");
        });
        on(&ui.cancel, |e| {
            if let Some(progress) = &*e.exporting.borrow() {
                progress.store(CANCELLED, Ordering::Relaxed);
                e.say("Stopping…");
            }
        });
        on(&ui.show, |e| {
            if let Some(dir) = e.exported.borrow().as_ref().and_then(|p| p.parent()) {
                crate::gui::open_outside(dir.to_path_buf(), &e.ui.status);
            }
        });

        let weak = Rc::downgrade(self);
        self.strip.connect(move |act| {
            if let Some(editor) = weak.upgrade() {
                editor.act(act);
            }
        });
        let weak = Rc::downgrade(self);
        self.screen.set_draw_func(move |area, cr, w, h| {
            if let Some(editor) = weak.upgrade() {
                editor.draw_screen(cr, (w as f64, h as f64), area.scale_factor() as f64);
            }
        });
        let weak = Rc::downgrade(self);
        self.screen.connect_resize(move |_, _, _| {
            let Some(editor) = weak.upgrade() else { return };
            // Not for every size on the way: each one takes new decoders.
            let count = editor.resized.get().wrapping_add(1);
            editor.resized.set(count);
            let weak = weak.clone();
            glib::timeout_add_local_once(Duration::from_millis(150), move || {
                if let Some(editor) = weak.upgrade().filter(|e| e.resized.get() == count) {
                    editor.fit_preview();
                }
            });
        });
        let click = gtk4::GestureClick::new();
        let weak = Rc::downgrade(self);
        click.connect_released(move |_, _, _, _| {
            if let Some(editor) = weak.upgrade() {
                editor.toggle_play();
            }
        });
        self.screen.add_controller(click);

        // Before the buttons get them: Space always plays.
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| match weak.upgrade() {
            Some(editor) if editor.key(key, state) => glib::Propagation::Stop,
            _ => glib::Propagation::Proceed,
        });
        self.window.add_controller(keys);
        self.window.connect_close_request(|window| {
            // An export goes on; its end is announced (see `export`).
            let gone = OPEN.with(|o| {
                let mut open = o.borrow_mut();
                open.iter().position(|e| e.window == *window).map(|i| open.remove(i))
            });
            drop(gone);
            // Its threads need a moment to stop.
            crate::return_memory(Duration::from_secs(2));
            glib::Propagation::Proceed
        });
    }

    fn say(&self, text: &str) {
        self.ui.status.set_text(text);
        self.ui.status.set_tooltip_text(Some(text));
    }

    /// Takes back what was said about the last thing done.
    fn say_nothing(&self) {
        if self.exporting.borrow().is_none() {
            self.say(HOW_TO);
            self.ui.show.set_visible(false);
        }
    }

    // --------------------------------------------------- news from threads

    fn hear(self: &Rc<Self>, event: Event) {
        match event {
            Event::Opened(opened) => self.opened(*opened),
            Event::Failed(why) => {
                self.say("With Open… you can choose another video.");
                *self.trouble.borrow_mut() = Some(why);
                self.screen.queue_draw();
            }
            Event::Levels(levels) => self.strip.hear(&levels),
            Event::Heard => self.refresh(),
            Event::NoWebM => {
                self.ui.formats[1].set_sensitive(false);
                self.ui.formats[1].set_tooltip_text(Some("The FFmpeg on this computer cannot write WebM"));
            }
            Event::Thumb(thumb) => self.strip.add(thumb),
            Event::Preview(News::Picture) => self.take_picture(),
            Event::Preview(News::Ended) => self.ended(),
            Event::Preview(News::Silent) => self.say("No sound: the desktop's sound server cannot be reached."),
            Event::Preview(News::Problem(why)) => {
                *self.trouble.borrow_mut() = Some(format!("No preview: {why}"));
                self.screen.queue_draw();
            }
        }
    }

    fn opened(self: &Rc<Self>, opened: Opened) {
        let Opened { take, export, edits, image } = opened;
        // It may be open already, as itself or through another export. Two
        // windows would overwrite each other's unfinished edits.
        let is_twin = |e: &&Rc<Editor>| !Rc::ptr_eq(e, self) && *e.file.borrow() == take.file;
        if let Some(twin) = OPEN.with(|o| o.borrow().iter().find(is_twin).cloned()) {
            twin.window.present();
            self.window.close();
            return;
        }
        *self.file.borrow_mut() = take.file.clone();
        self.ui.title.set_text(&file_name(&take.file));
        let take = Arc::new(take);
        let resumed = edits.is_some();
        let edits = edits.unwrap_or_else(|| take.as_saved());

        let marks = take.project.as_ref().map(|p| p.marks.clone()).unwrap_or_default();
        self.strip.open(take.duration, take.info.width as f64 / take.info.height.max(1) as f64, marks);
        self.offer_backgrounds(&take, image);
        let tell = self.tell.clone();
        let preview = Preview::open(take.clone(), take.edited(&edits), move |news| {
            let _ = tell.send(Event::Preview(news));
        });
        *self.preview.borrow_mut() = Some(preview);
        *self.thumbs.borrow_mut() = Some(Thumbs::new(&take, &self.tell));
        let (listener, tell) = (take.clone(), self.tell.clone());
        std::thread::spawn(move || listen(&listener, &tell));

        let (has_camera, has_project) = (!take.layouts(&edits).is_empty(), take.project.is_some());
        let zoomable = take.project.as_ref().is_some_and(|p| p.zoomable);
        self.ui.zoom.set_sensitive(zoomable);
        if has_project && !zoomable {
            self.ui.zoom.set_tooltip_text(Some("Not for this recording: where the pointer was is not known"));
        }
        self.ui.clicks.set_sensitive(has_project);
        self.ui.camera.set_visible(has_camera || !has_project);
        self.ui.camera.set_sensitive(has_camera);
        self.ui.room.set_visible(has_camera);
        if !has_project {
            self.ui.note.set_text(
                "The raw recording behind this video is no longer kept. You can still cut, reshape, and convert it, \
                 but its camera, zoom, and click rings are part of the picture now.",
            );
            self.ui.note.set_visible(true);
        }
        *self.take.borrow_mut() = Some(take);
        *self.edits.borrow_mut() = Some(edits);
        self.fit_preview();
        self.refresh();
        let start = self.shown.borrow().as_ref().map_or(0.0, |s| s.start);
        self.seek(self.after(start));
        self.say(&match export {
            Some(export) => format!("This is the recording that {} was made from.", file_name(&export)),
            None if resumed => "Your last edits are still here. Start over drops them.".into(),
            None => HOW_TO.into(),
        });
    }

    /// Fills the row of backgrounds: none, the presets, and the recording's
    /// own picture.
    fn offer_backgrounds(self: &Rc<Self>, take: &Take, image: Option<Vec<u8>>) {
        let mut kinds = vec![(BackgroundKind::None, "No background", None)];
        for (i, preset) in PRESETS.iter().enumerate() {
            let kind = BackgroundKind::Preset(i);
            let drawn = small_background(&kind);
            kinds.push((kind, preset.name, drawn));
        }
        if let kind @ BackgroundKind::Image(_) = take.as_saved().background {
            kinds.push((kind, "Your picture", image));
        }
        for (kind, name, drawn) in kinds {
            let picture = drawn.and_then(|rows| surface(rows, SWATCH));
            let button = swatch(name, move |cr, w, h| match &picture {
                Some(picture) => {
                    cr.scale(w / SWATCH.0 as f64, h / SWATCH.1 as f64);
                    cr.set_source_surface(picture, 0.0, 0.0).ok();
                    cr.paint().ok();
                }
                None => {
                    // A crossed-out frame.
                    cr.set_source_rgba(0.5, 0.5, 0.55, 0.25);
                    cr.paint().ok();
                    cr.set_source_rgba(0.9, 0.3, 0.35, 0.9);
                    cr.set_line_width(1.6);
                    cr.move_to(3.0, h - 3.0);
                    cr.line_to(w - 3.0, 3.0);
                    cr.stroke().ok();
                }
            });
            let (weak, chosen) = (Rc::downgrade(self), kind.clone());
            button.connect_clicked(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.change(|_, edits| edits.background = chosen.clone());
                }
            });
            self.ui.backgrounds.append(&button);
            self.kinds.borrow_mut().push((kind, button));
        }
    }

    // ---------------------------------------------------- picture and time

    fn fit_preview(&self) {
        let scale = self.screen.scale_factor().max(1);
        let (w, h) = (self.screen.width() * scale, self.screen.height() * scale);
        if let (Some(preview), true) = (&*self.preview.borrow(), w > 0 && h > 0) {
            preview.resize(w as usize, h as usize);
        }
    }

    /// Shows the preview's newest picture, if there is one.
    fn take_picture(&self) {
        let shot = self.preview.borrow().as_ref().and_then(|p| p.shot().map(|s| (p.time_of(s.frame), s)));
        let Some((t, Shot { size, rows, .. })) = shot else { return };
        *self.picture.borrow_mut() = surface(rows, size);
        self.trouble.borrow_mut().take();
        if self.is_playing() {
            self.strip.set_playhead(t, true);
            self.refresh_time();
            self.refresh_layout();
        }
        self.screen.queue_draw();
    }

    fn draw_screen(&self, cr: &Context, (w, h): (f64, f64), scale: f64) {
        cr.set_source_rgb(0.024, 0.027, 0.038);
        draw_rounded_rect(cr, 0.0, 0.0, w, h, 8.0);
        cr.fill().ok();
        cr.select_font_face("Inter", FontSlant::Normal, FontWeight::Bold);
        let wide = |text: &str| cr.text_extents(text).map_or(0.0, |e| e.x_advance());
        let line = |text: &str, y: f64, (r, g, b): (f64, f64, f64)| {
            cr.set_source_rgb(r, g, b);
            cr.move_to(((w - wide(text)) / 2.0).max(10.0), y);
            cr.show_text(text).ok();
        };
        if let Some(why) = &*self.trouble.borrow() {
            cr.set_font_size(13.0);
            let mut lines = vec![String::new()];
            for word in why.split_whitespace() {
                let longer = format!("{}{word} ", lines.last().map_or("", |l| l));
                if wide(&longer) > w - 60.0 {
                    lines.push(format!("{word} "));
                } else {
                    *lines.last_mut().expect("a line") = longer;
                }
            }
            lines.truncate(6);
            for (i, text) in lines.iter().enumerate() {
                line(text, h / 2.0 + (i as f64 - lines.len() as f64 / 2.0) * 20.0, (0.99, 0.72, 0.72));
            }
            return;
        }
        let picture = self.picture.borrow();
        let Some(picture) = &*picture else { return };
        let (pw, ph) = (picture.width() as f64, picture.height() as f64);
        // Pixel for pixel when it was painted for this size.
        let k = (w * scale / pw).min(h * scale / ph);
        let k = if (1.0..1.03).contains(&k) { 1.0 } else { k };
        let (x, y) = (((w * scale - pw * k) / 2.0).round() / scale, ((h * scale - ph * k) / 2.0).round() / scale);
        cr.save().ok();
        cr.translate(x, y);
        cr.scale(k / scale, k / scale);
        cr.set_source_surface(picture, 0.0, 0.0).ok();
        cr.paint().ok();
        cr.restore().ok();
        if !self.is_playing() && self.is_out(self.strip.playhead()) {
            cr.set_font_size(12.0);
            let text = "Cut out: this is not in the video";
            let wide = wide(text);
            cr.set_source_rgba(0.05, 0.06, 0.09, 0.88);
            draw_rounded_rect(cr, (w - wide) / 2.0 - 13.0, y + 12.0, wide + 26.0, 27.0, 13.5);
            cr.fill().ok();
            line(text, y + 30.0, (0.99, 0.64, 0.69));
        }
    }

    /// Whether the video leaves out what is seen at take second `t`.
    fn is_out(&self, t: f64) -> bool {
        self.preview.borrow().as_ref().is_some_and(|p| !p.keeps(p.frame_at(t)))
    }

    /// The first picture after a cut that ends at `edge`.
    fn after(&self, edge: f64) -> f64 {
        self.preview.borrow().as_ref().map_or(edge, |p| p.after(edge))
    }

    /// The last picture before a cut that begins at `edge`.
    fn before(&self, edge: f64) -> f64 {
        self.preview.borrow().as_ref().map_or(edge, |p| p.before(edge))
    }

    fn refresh_time(&self) {
        let (take, shown) = (self.take.borrow(), self.shown.borrow());
        let (Some(take), Some(shown)) = (&*take, &*shown) else { return };
        let (at, total) = (finished_time(&shown.out, self.strip.playhead()), shown.length());
        self.ui.time.set_text(&clock(at.min(total), 1));
        let cut = take.duration - total;
        let all = clock(total, 1);
        self.ui.total.set_text(&if cut < 0.05 { format!("of {all}") } else { format!("of {all}  ({} cut)", clock(cut, 1)) });
    }

    fn is_playing(&self) -> bool {
        self.ticking.borrow().is_some()
    }

    fn toggle_play(self: &Rc<Self>) {
        if self.is_playing() {
            self.stop();
        } else {
            self.play();
        }
    }

    fn play(self: &Rc<Self>) {
        let mut t = self.strip.playhead();
        if let (Some(preview), Some(shown)) = (&*self.preview.borrow(), &*self.shown.borrow()) {
            // From the last picture, where the End key and playing stop, it
            // starts over. The sound may go on for a while after that.
            if t >= self.picture_at(preview.before(f64::INFINITY)) {
                t = shown.start;
            }
            preview.play(t, self.speed.get());
        } else {
            return;
        }
        if !self.is_playing() {
            let weak = Rc::downgrade(self);
            let id = self.screen.add_tick_callback(move |_, _| match weak.upgrade() {
                Some(editor) => {
                    editor.take_picture();
                    glib::ControlFlow::Continue
                }
                None => glib::ControlFlow::Break,
            });
            *self.ticking.borrow_mut() = Some(id);
            crate::symbolic_icon::set(&self.ui.play_icon, "pause");
            self.ui.play.set_tooltip_text(Some("Pause (Space)"));
        }
    }

    /// It played to the end and stands there now, even if the computer was too
    /// busy to show the last pictures.
    fn ended(&self) {
        let last = self.preview.borrow().as_ref().map(|p| p.before(f64::INFINITY));
        if let Some(last) = last.filter(|_| self.is_playing()) {
            self.stand(last, true);
        }
    }

    /// Stops where it is.
    fn stop(&self) {
        let Some(id) = self.ticking.borrow_mut().take() else { return };
        id.remove();
        crate::symbolic_icon::set(&self.ui.play_icon, "play");
        self.ui.play.set_tooltip_text(Some("Play (Space)"));
        if let Some(preview) = &*self.preview.borrow() {
            preview.show(self.strip.playhead());
        }
        self.stretch();
        self.screen.queue_draw();
    }

    fn next_speed(self: &Rc<Self>) {
        let i = SPEEDS.iter().position(|&s| s == self.speed.get()).unwrap_or(0);
        self.speed.set(SPEEDS[(i + 1) % SPEEDS.len()]);
        self.ui.speed.set_label(&format!("{}×", self.speed.get()));
        if self.is_playing() {
            self.play();
        }
    }

    /// Stands on take second `t`.
    fn seek(&self, t: f64) {
        self.stand(t, true);
    }

    /// Where the picture that take second `t` shows begins.
    fn picture_at(&self, t: f64) -> f64 {
        let (preview, take) = (self.preview.borrow(), self.take.borrow());
        let (Some(preview), Some(take)) = (&*preview, &*take) else { return t };
        let last = (take.duration - 1.0 / preview.frame_rate()).max(0.0);
        preview.time_of(preview.frame_at(t.clamp(0.0, last)))
    }

    /// The same; `follow` scrolls the time line there.
    fn stand(&self, t: f64, follow: bool) {
        self.stop();
        let t = self.picture_at(t);
        if let Some(preview) = &*self.preview.borrow() {
            self.strip.set_playhead(t, follow);
            preview.show(t);
        }
        self.stretch();
        self.refresh_time();
        self.refresh_layout();
        self.screen.queue_draw();
    }

    /// Takes a selection that was begun by keyboard to the playhead.
    fn stretch(&self) {
        let Some(from) = self.anchor.get() else { return };
        let to = self.strip.playhead();
        self.strip.select(Some((from.min(to), from.max(to))).filter(|s| s.1 - s.0 > 0.01));
        self.refresh_tools();
    }

    fn select(&self, span: Option<Span>) {
        self.anchor.set(None);
        self.strip.select(span);
        self.refresh_tools();
    }

    /// Seconds that one picture is shown.
    fn frame(&self) -> f64 {
        self.preview.borrow().as_ref().map_or(1.0 / 60.0, |p| 1.0 / p.frame_rate())
    }

    /// Moves by `frames` of the finished video.
    fn step(&self, frames: i64) {
        self.stop();
        let here = self.strip.playhead();
        let Some(mut to) = self.preview.borrow().as_ref().map(|p| p.stepped(here, frames)) else { return };
        if (to - here).abs() < self.frame() * 0.5 {
            // At an end of the video it goes on into what is cut off there.
            to = here + frames.signum() as f64 * self.frame();
        }
        self.seek(to);
    }

    /// To the next edge of a cut, change of the layout, or mark, or to the
    /// one before.
    fn jump(&self, forward: bool) {
        let mut stops: Vec<f64> = Vec::new();
        if let (Some(take), Some(edits), Some(shown)) = (&*self.take.borrow(), &*self.edits.borrow(), &*self.shown.borrow()) {
            // The picture after a cut, where the two sides meet.
            stops.extend(shown.cuts.iter().map(|c| self.after(c.span.1)));
            stops.extend([self.after(shown.start), self.before(shown.end)]);
            stops.extend(take.layouts(edits).iter().skip(1).map(|l| l.0));
            stops.extend(take.project.iter().flat_map(|p| p.marks.iter().map(|m| m.0)));
        }
        // Not to what is hidden in a cut.
        stops.retain(|&t| !self.is_out(t));
        let (now, near) = (self.strip.playhead(), self.frame() * 0.6);
        let next = if forward {
            stops.into_iter().filter(|&t| t > now + near).min_by(f64::total_cmp)
        } else {
            stops.into_iter().filter(|&t| t < now - near).max_by(f64::total_cmp)
        };
        if let Some(t) = next {
            self.seek(t);
        }
    }

    // --------------------------------------------------------------- edits

    /// Applies a change that can be undone.
    fn change(self: &Rc<Self>, change: impl FnOnce(&Take, &mut Edits)) {
        let Some(take) = self.take.borrow().clone() else { return };
        let Some(before) = self.edits.borrow().clone() else { return };
        let mut after = before.clone();
        change(&take, &mut after);
        self.settle(before, after);
    }

    /// Goes from the edits `before` to `after` as one step.
    fn settle(self: &Rc<Self>, before: Edits, after: Edits) {
        if before != after {
            let mut undo = self.undo.borrow_mut();
            undo.push(before);
            if undo.len() > MOST_UNDO {
                undo.remove(0);
            }
            self.redo.borrow_mut().clear();
        }
        self.set_edits(after);
    }

    fn set_edits(self: &Rc<Self>, edits: Edits) {
        if let Some(take) = &*self.take.borrow() {
            take.keep_edits(&edits);
        }
        *self.edits.borrow_mut() = Some(edits);
        self.say_nothing();
        self.refresh();
    }

    fn undo(self: &Rc<Self>) {
        self.go_back(&self.undo, &self.redo);
    }

    fn redo(self: &Rc<Self>) {
        self.go_back(&self.redo, &self.undo);
    }

    fn go_back(self: &Rc<Self>, from: &RefCell<Vec<Edits>>, to: &RefCell<Vec<Edits>>) {
        let Some(edits) = from.borrow_mut().pop() else { return };
        if let Some(now) = self.edits.borrow().clone() {
            to.borrow_mut().push(now);
        }
        self.select(None);
        self.set_edits(edits);
    }

    /// Shows what the edits come to, everywhere.
    fn refresh(&self) {
        let (take, edits) = (self.take.borrow(), self.edits.borrow());
        let (Some(take), Some(edits)) = (&*take, &*edits) else { return };
        let shown = take.shown(edits);
        if let Some(preview) = &*self.preview.borrow() {
            preview.set(take.edited(edits));
        }
        self.strip.show(shown.clone(), take.layouts(edits));
        *self.shown.borrow_mut() = Some(shown);

        let place = |found: Option<usize>| found.unwrap_or(usize::MAX);
        set_active_segment(&self.ui.paces.1, place(PACES.iter().position(|&p| p == edits.pace)));
        set_active_segment(&self.ui.aspects, place(ASPECTS.iter().position(|&a| a == edits.aspect)));
        set_active_segment(&self.ui.formats, place(FORMATS.iter().position(|&f| f == edits.format)));
        set_chip(&self.ui.zoom, "Auto zoom", edits.auto_zoom && self.ui.zoom.is_sensitive());
        set_chip(&self.ui.clicks, "Click rings", edits.clicks);
        set_active_segment(&self.ui.rooms, place(ROOMS.iter().position(|&r| r == edits.blur)));
        set_chip(&self.ui.follow, "Follow face", edits.follow_face);
        let kinds = self.kinds.borrow();
        let buttons: Vec<Button> = kinds.iter().map(|k| k.1.clone()).collect();
        set_active_swatch(&buttons, kinds.iter().position(|k| k.0 == edits.background));
        let speaks = !take.speech().is_empty();
        self.ui.paces.0.set_sensitive(speaks);
        self.ui.paces.0.set_tooltip_text(Some(match (take.heard(), speaks) {
            (false, _) => "Still listening for the pauses",
            (true, false) => "Nobody speaks in this recording",
            (true, true) => PACES_TIP,
        }));
        self.layout.set(None);
        self.refresh_tools();
        self.refresh_time();
        self.refresh_layout();
        self.screen.queue_draw();
    }

    /// Which buttons can be used now.
    fn refresh_tools(&self) {
        let (take, edits) = (self.take.borrow(), self.edits.borrow());
        let ui = &self.ui;
        let left = self.shown.borrow().as_ref().map_or(0.0, |s| s.length());
        for button in [&ui.play, &ui.speed, &ui.start, &ui.end, &ui.closer] {
            button.set_sensitive(take.is_some());
        }
        ui.wider.set_sensitive(!self.strip.is_whole());
        ui.side.set_sensitive(take.is_some());
        ui.cut.set_sensitive(self.strip.selected().is_some());
        ui.undo.set_sensitive(!self.undo.borrow().is_empty());
        ui.redo.set_sensitive(!self.redo.borrow().is_empty());
        let (mut edited, mut known) = (false, false);
        if let (Some(take), Some(edits)) = (&*take, &*edits) {
            edited = *edits != take.as_saved();
            // Until the sound was read, pauses are only guessed.
            known = !edited || take.heard();
        }
        ui.reset.set_visible(edited);
        let not_yet = match () {
            _ if take.is_none() => Some("There is no video to export yet"),
            _ if self.exporting.borrow().is_some() => Some("You can export again once this video is saved"),
            _ if !known => Some("Still listening for the pauses; you can export in a moment"),
            _ if left < SHORTEST_VIDEO => Some("Everything is cut. Put something back first"),
            _ => None,
        };
        ui.export.set_sensitive(not_yet.is_none());
        ui.export.set_tooltip_text(not_yet.or(Some(EXPORT_TIP)));
    }

    /// Marks the camera's layout at the playhead.
    fn refresh_layout(&self) {
        let (take, edits) = (self.take.borrow(), self.edits.borrow());
        let (Some(take), Some(edits)) = (&*take, &*edits) else { return };
        let layouts = take.layouts(edits);
        let now = (!layouts.is_empty()).then(|| scene::layout_at(&layouts, self.strip.playhead()));
        if now.is_some() && self.layout.replace(now) != now {
            let i = CameraLayout::ALL.iter().position(|&l| Some(l) == now);
            set_active_segment(&self.ui.layouts, i.unwrap_or(usize::MAX));
        }
    }

    fn set_layout(self: &Rc<Self>, layout: CameraLayout) {
        self.stop();
        let Some(shown) = self.shown.borrow().clone() else { return };
        let (here, frame) = (self.strip.playhead(), self.frame());
        // Trying one after the other means the same moment.
        let tried = self.tried.get().filter(|tried| tried.1 == here).map(|tried| tried.0);
        let t = tried.unwrap_or_else(|| layout_start(&shown, here, frame));
        self.change(|take, edits| edits.layouts = Some(scene::set_from(&take.layouts(edits), t, layout)));
        if t > 0.0 {
            // To where the camera has arrived, or nothing seems to happen;
            // but not past what shows this layout.
            let later = self.take.borrow().as_ref().zip(self.edits.borrow().as_ref()).and_then(|(take, edits)| {
                take.layouts(edits).iter().map(|l| l.0).find(|&l| l > t + 0.05)
            });
            let cuts = shown.out.iter().map(|c| c.0);
            let until = cuts.chain(later).filter(|&s| s > t).fold(shown.end, f64::min);
            self.seek((t + scene::TRANSITION_SEC + frame).min(self.before(until)).max(t));
            self.say("It changes here. Drag the change on the time line to move it.");
        }
        self.tried.set(Some((t, self.strip.playhead())));
    }

    fn cut(self: &Rc<Self>) {
        let Some(span) = self.strip.selected() else {
            self.say("Nothing is selected. Drag across the time line, or press S and move on.");
            return;
        };
        let (Some(take), Some(before)) = (self.take.borrow().clone(), self.edits.borrow().clone()) else { return };
        let mut after = before.clone();
        take.cut(&mut after, take.settled_span(span, self.strip.reach().min(REACH)));
        let gone = take.shown(&before).length() - take.shown(&after).length();
        self.stop();
        if gone < 0.01 {
            self.say("There is nothing left to cut there.");
            return;
        }
        self.settle(before, after);
        self.select(None);
        let digits = if gone < 0.1 { 2 } else { 1 };
        self.say(&format!("Cut {gone:.digits$} s. Click it to put it back, or press Ctrl+Z."));
        // On the last picture before the cut, to play across it.
        let shown = self.shown.borrow().clone();
        if let Some(shown) = shown {
            let from = shown.out.iter().find(|c| c.1 > span.0 && c.0 < span.1).map_or(span.0, |c| c.0);
            self.stand(self.before(from).max(shown.start), true);
        }
    }

    /// Puts back the cut that the playhead is in or beside.
    fn put_back_here(self: &Rc<Self>) {
        // The last picture before a cut may begin one and a half before it.
        let (t, near) = (self.strip.playhead(), self.frame() * 1.6);
        let away = |c: &Cut| (c.span.0 - t).max(t - c.span.1).max(0.0);
        let cuts = self.shown.borrow().as_ref().map(|s| s.cuts.clone()).unwrap_or_default();
        match cuts.into_iter().filter(|c| away(c) < near).min_by(|a, b| away(a).total_cmp(&away(b))) {
            Some(cut) => self.put_back(cut, t.min(cut.span.1 - 1e-3).max(cut.span.0)),
            None => self.say("There is no cut here. The arrows up and down go from one to the next."),
        }
    }

    fn put_back(self: &Rc<Self>, cut: Cut, t: f64) {
        self.select(None);
        self.change(|take, edits| take.put_back(edits, cut, t));
        self.stand(t, false);
        self.say("Put back. Ctrl+Z cuts it out again.");
    }

    fn select_line(&self, t: f64) {
        let line = self.take.borrow().as_ref().and_then(|take| take.line_at(t));
        self.select(line);
        match line {
            Some(line) => self.stand(line.0, false),
            None => self.say("Nobody speaks here. Drag across the time line to select a part."),
        }
    }

    /// The video starts, or ends, with the picture at the playhead.
    fn set_end_here(self: &Rc<Self>, start: bool) {
        self.stop();
        let t = self.strip.playhead();
        let (grip, t) = if start { (Grip::Start, t) } else { (Grip::End, t + self.frame()) };
        self.change(|take, edits| drag_grip(take, edits, grip, t));
    }

    /// Selects the line at the playhead, or else the next one; standing at
    /// the start of a selection, takes the line after it in, too.
    fn select_next_line(&self) {
        let here = self.strip.playhead();
        let so_far = self.strip.selected().filter(|s| (s.0 - here).abs() < self.frame());
        let from = so_far.map_or(here, |s| s.1 + 0.02);
        let line = self.take.borrow().as_ref().and_then(|take| {
            let next = take.speech().iter().map(|s| s.0).find(|&start| start >= from);
            take.line_at(from).or_else(|| take.line_at(next? + 0.01))
        });
        match line {
            Some(line) => {
                let start = so_far.map_or(line.0, |s| s.0);
                self.select(Some((start, line.1)));
                self.stand(start, true);
            }
            None => self.say("Nobody speaks from here on. Press S to select a part by yourself."),
        }
    }

    // --------------------------------------------------------- the pointer

    fn act(self: &Rc<Self>, act: Act) {
        match act {
            Act::Seek(t) => self.stand(t, false),
            Act::Select(span) => self.select(span),
            Act::SelectLine(t) => self.select_line(t),
            Act::PutBack(cut, t) => self.put_back(cut, t),
            Act::Drag(grip, t, done) => self.drag(grip, t, done),
            Act::Look => {
                if let Some(thumbs) = &*self.thumbs.borrow() {
                    thumbs.want(self.strip.missing());
                }
                self.ui.wider.set_sensitive(!self.strip.is_whole());
            }
        }
    }

    fn drag(self: &Rc<Self>, grip: Grip, t: f64, done: bool) {
        let Some(take) = self.take.borrow().clone() else { return };
        self.stop();
        let before = self.before_drag.borrow_mut().take().or_else(|| self.edits.borrow().clone());
        let Some(before) = before else { return };
        // Let go, it settles on a quiet moment close by.
        let sound = !matches!(grip, Grip::Layout(_));
        let t = if done && sound { take.settled(t, self.strip.reach().min(REACH)) } else { t };
        let mut edits = before.clone();
        drag_grip(&take, &mut edits, grip, t);
        if done {
            self.settle(before, edits);
        } else {
            *self.before_drag.borrow_mut() = Some(before);
            *self.edits.borrow_mut() = Some(edits);
            self.refresh();
        }
        // The picture beside the edge that stays in the video.
        let last = matches!(grip, Grip::End | Grip::CutStart(_));
        self.stand(if last { self.before(t) } else { t }, false);
    }

    // -------------------------------------------------------- the keyboard

    /// Returns whether the key was for the editor.
    fn key(self: &Rc<Self>, key: gdk4::Key, state: gdk4::ModifierType) -> bool {
        use gdk4::{Key, ModifierType};
        if state.contains(ModifierType::ALT_MASK) {
            return false;
        }
        if let Some(help) = self.ui.keys.popover().filter(|p| p.is_visible()) {
            help.popdown();
            if matches!(key, Key::Escape | Key::F1) {
                return true;
            }
        }
        let shift = state.contains(ModifierType::SHIFT_MASK);
        if state.contains(ModifierType::CONTROL_MASK) {
            match key.to_lower() {
                Key::z if shift => self.redo(),
                Key::z => self.undo(),
                Key::y => self.redo(),
                Key::e => self.export(),
                Key::o => self.choose_file(),
                _ => return false,
            }
            return true;
        }
        if key == Key::F1 {
            self.ui.keys.popup();
            return true;
        }
        if self.take.borrow().is_none() {
            return false;
        }
        let second = (1.0 / self.frame()).round() as i64;
        let ends = self.shown.borrow().as_ref().map_or((0.0, 0.0), |s| (s.start, s.end));
        match key.to_lower() {
            Key::space => self.toggle_play(),
            Key::k => self.stop(),
            Key::l if self.is_playing() => self.next_speed(),
            Key::l => self.play(),
            Key::j => {
                let playing = self.is_playing();
                self.step(-2 * second);
                if playing {
                    self.play();
                }
            }
            Key::Left if shift => self.step(-second),
            Key::Right if shift => self.step(second),
            Key::Left => self.step(-1),
            Key::Right => self.step(1),
            Key::Up => self.jump(false),
            Key::Down => self.jump(true),
            Key::Home => self.seek(self.after(ends.0)),
            Key::End => self.seek(self.before(ends.1)),
            Key::i => self.set_end_here(true),
            Key::o => self.set_end_here(false),
            Key::s => {
                self.stop();
                self.select(None);
                self.anchor.set(Some(self.strip.playhead()));
                self.say("Selecting from here. Move on or play, then press X to cut, or Esc.");
            }
            Key::d => self.select_next_line(),
            Key::x | Key::Delete | Key::BackSpace => self.cut(),
            Key::r => self.put_back_here(),
            Key::Escape => {
                self.select(None);
                self.say_nothing();
            }
            Key::plus | Key::equal | Key::KP_Add => self.strip.zoom(0.6, None),
            Key::minus | Key::KP_Subtract => self.strip.zoom(1.0 / 0.6, None),
            _ => return false,
        }
        true
    }

    // --------------------------------------------------------------- files

    fn choose_file(self: &Rc<Self>) {
        self.stop();
        let filter = gtk4::FileFilter::new();
        filter.set_name(Some("Videos"));
        for mime in ["video/mp4", "video/webm", "video/x-matroska"] {
            filter.add_mime_type(mime);
        }
        let filters = gio::ListStore::new::<gtk4::FileFilter>();
        filters.append(&filter);
        let dialog = gtk4::FileDialog::builder().title("Edit a recording").modal(true).filters(&filters).build();
        if let Some(dir) = self.file.borrow().parent() {
            dialog.set_initial_folder(Some(&gio::File::for_path(dir)));
        }
        let (app, window) = (self.app.clone(), self.window.clone());
        dialog.open(Some(&self.window), gio::Cancellable::NONE, move |chosen| {
            if let Some(path) = chosen.ok().and_then(|f| f.path()) {
                open(&app, &path);
                // Unless it was this one again.
                if OPEN.with(|o| o.borrow().iter().any(|e| e.window != window && *e.file.borrow() == path)) {
                    window.close();
                }
            }
        });
    }

    fn export(self: &Rc<Self>) {
        if !self.ui.export.is_sensitive() {
            return;
        }
        self.stop();
        let job = match (&*self.take.borrow(), &*self.edits.borrow()) {
            (Some(take), Some(edits)) => take.edited_job(edits),
            _ => return,
        };
        let progress = Arc::new(AtomicU32::new(0));
        *self.exporting.borrow_mut() = Some(progress.clone());
        self.say(&format!("Saving {}…", file_name(&job.output)));
        self.ui.show.set_visible(false);
        self.ui.cancel.set_visible(true);
        self.ui.progress.set_fraction(0.0);
        self.ui.progress.set_pulse_step(0.06);
        self.ui.progress.set_visible(true);
        self.refresh_tools();
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(editor) = weak.upgrade() else { return glib::ControlFlow::Break };
            let permille = editor.exporting.borrow().as_ref().map(|p| p.load(Ordering::Relaxed));
            match permille {
                // The voice is measured before the first picture.
                Some(0) => editor.ui.progress.pulse(),
                Some(p) if p <= 1000 => editor.ui.progress.set_fraction(p as f64 / 1000.0),
                Some(_) => {}
                None => return glib::ControlFlow::Break,
            }
            glib::ControlFlow::Continue
        });

        let (tell, done) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let render = std::panic::AssertUnwindSafe(|| crate::studio_render::render(&job, &progress));
            let made = std::panic::catch_unwind(render).unwrap_or_else(|_| Err(anyhow::anyhow!("an internal error")));
            let stopped = progress.load(Ordering::Relaxed) == CANCELLED;
            let _ = tell.send(made.map_err(|err| (!stopped).then(|| format!("{err:#}"))));
        });
        let (weak, app) = (Rc::downgrade(self), self.app.clone());
        // The program stays until the video is saved, even without a window.
        let hold = self.app.hold();
        glib::spawn_future_local(async move {
            let made = done.await.unwrap_or_else(|_| Err(Some("it stopped by itself".into())));
            if let Ok(saved) = &made {
                LAST_EXPORT.set(Some(saved.video.clone()));
            }
            let editor = weak.upgrade();
            if !editor.as_ref().is_some_and(|e| e.window.is_active()) {
                let note = match &made {
                    Ok(saved) => Some(("Your video is ready", saved_as(saved))),
                    Err(why) => why.as_ref().map(|why| ("Your video could not be saved", why.clone())),
                };
                if let Some((title, body)) = note {
                    let note = gio::Notification::new(title);
                    note.set_body(Some(&body));
                    app.send_notification(Some("editor-export"), &note);
                }
            }
            if let Some(editor) = editor {
                editor.export_ended(made);
            }
            drop(hold);
        });
    }

    fn export_ended(&self, made: Result<Rendered, Option<String>>) {
        self.exporting.borrow_mut().take();
        self.ui.progress.set_visible(false);
        self.ui.cancel.set_visible(false);
        match made {
            Ok(saved) => {
                self.say(&format!("Saved {}", saved_as(&saved)));
                *self.exported.borrow_mut() = Some(saved.video);
                self.ui.show.set_visible(true);
            }
            Err(Some(why)) => self.say(&format!("Could not save it: {why}")),
            Err(None) => self.say("Stopped. Nothing was saved."),
        }
        self.refresh_tools();
    }
}

/// The name of a finished video, and what it lacks.
fn saved_as(saved: &Rendered) -> String {
    let lacks = saved.lacks.iter().map(|l| format!(". {l}"));
    std::iter::once(file_name(&saved.video)).chain(lacks).collect()
}

/// From when on a layout holds that is chosen at `t`.
fn layout_start(shown: &Shown, t: f64, frame: f64) -> f64 {
    if t < shown.start + 0.1 {
        // The first one holds from the very beginning.
        return 0.0;
    }
    // On the last picture before a cut it is meant for what comes after it: a
    // new layout is how a cut is hidden.
    let cut = shown.out.iter().find(|c| t + frame * 1.6 > c.0 && t < c.1 - 1e-3 && c.1 < shown.end);
    cut.map_or(t, |c| c.1)
}

/// Puts `grip` at `t`.
fn drag_grip(take: &Take, edits: &mut Edits, grip: Grip, t: f64) {
    let shown = take.shown(edits);
    let cut_to = |edits: &mut Edits, cut: Cut, to: Span| {
        if to.1 - to.0 > 0.01 {
            take.reshape(edits, cut, to);
        } else {
            // Nothing is left of it.
            take.put_back(edits, cut, cut.span.0);
        }
    };
    match grip {
        Grip::Start => edits.start = Some(t.clamp(0.0, (shown.end - SHORTEST_VIDEO).max(0.0))),
        Grip::End => edits.end = Some(t.clamp((shown.start + SHORTEST_VIDEO).min(take.duration), take.duration)),
        Grip::CutStart(cut) => cut_to(edits, cut, (t.clamp(shown.start.min(cut.span.0), cut.span.1), cut.span.1)),
        Grip::CutEnd(cut) => cut_to(edits, cut, (cut.span.0, t.clamp(cut.span.0, shown.end.max(cut.span.1)))),
        Grip::Layout(i) => {
            let mut layouts = take.layouts(edits);
            if i == 0 || i >= layouts.len() {
                return;
            }
            let (from, to) = (layouts[i - 1].0 + 0.05, layouts.get(i + 1).map_or(take.duration, |l| l.0) - 0.05);
            layouts[i].0 = t.clamp(from, to.max(from));
            edits.layouts = Some(layouts);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_leads_back_to_its_recording() {
        let from = |name: &str| exported_from(Path::new(name)).map(|p| p.display().to_string());
        let recording = Some("/v/HyperGSR_2026-12-28_00-21-18.mp4".to_string());
        assert_eq!(from("/v/HyperGSR_2026-12-28_00-21-18-edit.mp4"), recording);
        assert_eq!(from("/v/HyperGSR_2026-12-28_00-21-18-vertical-12.webm"), recording);
        assert_eq!(from("/v/HyperGSR_2026-12-28_00-21-18.mp4"), None);
        assert_eq!(from("/v/holiday-2.mp4"), None);
    }

    #[test]
    fn a_layout_chosen_at_a_cut_starts_after_it() {
        let out = vec![(0.0, 1.0), (4.0, 6.0), (9.0, 10.0)];
        let shown = Shown { start: 1.0, end: 9.0, cuts: Vec::new(), out };
        let from = |t: f64| layout_start(&shown, t, 1.0 / 60.0);
        assert_eq!((from(1.0), from(3.0), from(6.0)), (0.0, 3.0, 6.0));
        // Where a cut leaves the playhead, and inside a cut.
        assert_eq!((from(4.0 - 1.0 / 60.0), from(5.0)), (6.0, 6.0));
        // There is nothing after the end.
        assert_eq!(from(9.0 - 1.0 / 60.0), 9.0 - 1.0 / 60.0);
    }

    /// `HYPERGSR_EDIT_TEST=<saved video with a kept project>` exports it
    /// trimmed, vertical, as WebM.
    #[test]
    #[ignore = "needs a recording; set HYPERGSR_EDIT_TEST"]
    fn exports_a_kept_project() {
        let take = Take::open(Path::new(&std::env::var("HYPERGSR_EDIT_TEST").unwrap())).unwrap();
        assert!(take.project.is_some(), "a kept project");
        take.listen(|_| true);
        let edits = Edits {
            start: Some(1.0),
            end: Some(take.duration - 1.0),
            aspect: Aspect::Vertical,
            format: ExportFormat::WebM,
            background: BackgroundKind::Preset(0),
            ..take.as_saved()
        };
        let expected = take.shown(&edits).length();
        let out = crate::studio_render::render(&take.edited_job(&edits), &AtomicU32::new(0)).unwrap().video;
        let info = crate::ffmpeg::probe_video(&out).unwrap();
        println!("{} {}x{} {:.2}s", out.display(), info.width, info.height, info.duration_sec);
        assert_eq!((info.width, info.height), Aspect::Vertical.output_size((take.info.width, take.info.height)));
        assert!((info.duration_sec - expected).abs() < 0.2, "{} for {expected}", info.duration_sec);
    }
}
