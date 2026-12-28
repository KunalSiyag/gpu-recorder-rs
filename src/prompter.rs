//! The teleprompter: your script in large type right under the camera. It
//! scrolls while you speak and waits while you do not; with a transcriber it
//! also finds your place when you skip or repeat a line (see `live`).
//!
//! A line such as `[split]` or `[camera]` is a cue. It is not read out; when
//! you get to it, the recording switches to that layout.

use crate::camera_check::add_css;
use crate::follow::cue;
use crate::gui::{draw_rounded_rect, icon_button, layer_api, set_btn_text};
use crate::live::{Live, Prompter};
use crate::settings::CameraLayout;
use crate::state::SharedStudioState;
use anyhow::{bail, Context, Result};
use gtk4::prelude::*;
use gtk4::{Align, Application, Box as GtkBox, Button, DrawingArea, Label, Orientation, TextView};
use std::cell::{Cell, RefCell};
use std::ffi::{c_void, CString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const WIDTH: i32 = 640;
const HEIGHT: i32 = 250;
/// Where the line being read sits, as a fraction of the text's height.
const READING_LINE: f64 = 0.34;

/// Shown while there is no script.
const HINT: &str = "No script yet. Press Edit and paste it here. Short lines read best.\n\nA line with only [camera], \
                    [split], [card], [bubble], or [screen] switches the layout when you reach it.";

const CSS: &str = r#"
window.prompter-window { background-color: rgba(8, 9, 12, 0.94); color: #ffffff; border-radius: 16px; }
.prompter-root { padding: 8px 14px 10px 14px; }
.prompter-bar { transition: opacity 200ms; }
.prompter-live .prompter-bar { opacity: 0.3; }
.prompter-live:hover .prompter-bar { opacity: 1; }
.prompter-hint { font-size: 16px; color: #a1a8b4; margin: 0 40px; }
textview.prompter-text, textview.prompter-text text { background-color: transparent; color: #ffffff; }
textview.prompter-small { font-size: 22px; }
textview.prompter-medium { font-size: 28px; }
textview.prompter-large { font-size: 36px; }
.prompter-info { font-size: 11.5px; font-feature-settings: "tnum"; color: #a1a8b4; }
.prompter-note {
    font-size: 17px; font-weight: 650; color: #1c1405; background-color: #fbbf24;
    padding: 5px 16px; border-radius: 10px; margin: 2px 26px;
}
"#;

const SIZES: [&str; 3] = ["prompter-small", "prompter-medium", "prompter-large"];

/// Earlier versions of the script that are kept.
const VERSIONS: usize = 50;

/// Cues as `(line number, layout)`, and how many words are read out.
fn parse_script(text: &str) -> (Vec<(i32, CameraLayout)>, usize) {
    let mut cues = Vec::new();
    let mut words = 0;
    for (n, line) in text.lines().enumerate() {
        match cue(line) {
            Some(layout) => cues.push((n as i32, layout)),
            None => words += line.split_whitespace().count(),
        }
    }
    (cues, words)
}

fn reading_time(words: usize, wpm: f64) -> f64 {
    words as f64 * 60.0 / wpm.max(1.0)
}

fn info_text(words: usize, wpm: u32) -> String {
    let sec = reading_time(words, wpm.into()).round() as u64;
    format!("{words} words  ·  {}:{:02} at {wpm} wpm", sec / 60, sec % 60)
}

/// The last cue at or above the reading line, given each cue's height
/// relative to it.
fn passed_cue(offsets: &[f64]) -> Option<usize> {
    offsets.iter().rposition(|&y| y <= 0.0)
}

fn text_of(view: &TextView) -> String {
    let b = view.buffer();
    b.text(&b.start_iter(), &b.end_iter(), true).to_string()
}

/// Changes the text in a way that Ctrl+Z takes back.
fn replace_text(view: &TextView, text: &str) {
    let buffer = view.buffer();
    buffer.begin_user_action();
    buffer.delete(&mut buffer.start_iter(), &mut buffer.end_iter());
    buffer.insert(&mut buffer.start_iter(), text);
    buffer.end_user_action();
}

/// Shows cue lines small and dim, so they are not read out by accident.
fn style_cues(view: &TextView) {
    let buffer = view.buffer();
    let (start, end) = (buffer.start_iter(), buffer.end_iter());
    let table = buffer.tag_table();
    let tag = table.lookup("cue").unwrap_or_else(|| {
        let tag = gtk4::TextTag::builder().name("cue").scale(0.5).foreground("#fbbf24").build();
        table.add(&tag);
        tag
    });
    buffer.remove_tag(&tag, &start, &end);
    for (n, _) in parse_script(&text_of(view)).0 {
        if let Some(from) = buffer.iter_at_line(n) {
            let mut to = from;
            to.forward_to_line_end();
            buffer.apply_tag(&tag, &from, &to);
        }
    }
}

/// A script as it is used everywhere: with one kind of line end, because GTK
/// and Rust do not count the same ones and the lines have numbers, and without
/// characters that GTK refuses or shows as boxes.
pub fn tidy(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace(['\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'], "\n");
    text.replace(|c: char| c.is_control() && c != '\n' && c != '\t' || c == '\u{feff}', "")
}

/// Shows another script; fails while this one is being edited.
type SetText = Rc<dyn Fn(&str) -> Result<()>>;
/// Shows a note for some seconds.
type ShowNote = Rc<dyn Fn(&str, f64)>;

/// The open teleprompter, for those who operate it from outside.
#[derive(Clone)]
struct Open {
    window: glib::WeakRef<gtk4::Window>,
    set_text: SetText,
    note: ShowNote,
}

thread_local! { static OPEN: RefCell<Option<Open>> = const { RefCell::new(None) }; }
static IS_OPEN: AtomicBool = AtomicBool::new(false);

/// Whether the teleprompter is open, from any thread.
pub fn is_open() -> bool {
    IS_OPEN.load(Ordering::Relaxed)
}

/// Loads the saved script, so it is followed without the teleprompter too.
pub fn load_script(live: &Live) {
    if let Ok(text) = std::fs::read_to_string(crate::bundled::config_dir().join("script.txt")) {
        live.set_script(&tidy(&text));
    }
}

/// Saves the script in `dir`. The old one stays until the new one is written.
fn save_script(dir: &Path, text: &str) -> std::io::Result<()> {
    let file = dir.join("script.txt");
    if std::fs::read_to_string(&file).is_ok_and(|old| old == text) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let new = dir.join("script.new");
    std::fs::write(&new, text)?;
    std::fs::rename(new, file)
}

/// Puts a copy of the saved script aside, in `scripts`, before something else
/// takes its place: nothing here is easy to write twice.
fn keep_version(dir: &Path) {
    let Ok(text) = std::fs::read_to_string(dir.join("script.txt")) else { return };
    let dir = dir.join("scripts");
    let mut kept: Vec<PathBuf> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    kept.sort();
    let known = |file: &PathBuf| std::fs::read_to_string(file).is_ok_and(|old| old == text);
    if text.trim().is_empty() || kept.last().is_some_and(known) {
        return;
    }
    let at = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S-%3f");
    let (mut file, mut n) = (dir.join(format!("{at}.txt")), 0);
    while file.exists() {
        // Two in the same moment: neither takes the other's place.
        n += 1;
        file = dir.join(format!("{at}_{n}.txt"));
    }
    let _ = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(file, &text));
    for old in kept.iter().take((kept.len() + 1).saturating_sub(VERSIONS)) {
        let _ = std::fs::remove_file(old);
    }
}

/// Replaces the script, on the island's thread.
pub fn set_script(state: &SharedStudioState, text: &str) -> Result<()> {
    if let Some(open) = OPEN.with(|o| o.borrow().clone()) {
        (open.set_text)(text)?;
    }
    let (live, recording) = {
        let g = state.lock();
        (g.live.clone(), g.is_recording())
    };
    live.set_script(text);
    if !recording {
        live.go_to_line(0);
    }
    let dir = crate::bundled::config_dir();
    keep_version(&dir);
    save_script(&dir, text).context("the script is in use, but it could not be saved")
}

/// Shows a note over the script; `false` when the teleprompter is closed.
pub fn show_note(text: &str, seconds: f64) -> bool {
    let open = OPEN.with(|o| o.borrow().clone());
    if let Some(open) = &open {
        (open.note)(text, seconds);
    }
    open.is_some()
}

/// Closes the teleprompter, and returns whether it was open.
pub fn close() -> bool {
    let window = OPEN.with(|o| o.borrow_mut().take()).and_then(|o| o.window.upgrade());
    if let Some(window) = &window {
        window.close();
    }
    window.is_some()
}

/// Opens the teleprompter, or closes it when it is open.
pub fn toggle(app: &Application, state: &SharedStudioState) {
    if !close() {
        open(app, state);
    }
}

pub fn open(app: &Application, state: &SharedStudioState) {
    if is_open() {
        return;
    }
    thread_local! { static STYLED: Cell<bool> = const { Cell::new(false) }; }
    if !STYLED.with(|s| s.replace(true)) {
        add_css(CSS);
    }
    let window = gtk4::Window::builder()
        .application(app)
        .title("Teleprompter")
        .default_width(WIDTH)
        .default_height(HEIGHT)
        .build();
    window.add_css_class("prompter-window");
    // Under the island at the top center, next to a laptop's camera, so
    // reading looks like looking into the lens.
    if let Some(api) = layer_api() {
        let ptr = window.as_ptr() as *mut c_void;
        let name = CString::new("hypergsr-prompter").expect("no NUL");
        unsafe {
            (api.init_for_window)(ptr);
            (api.set_namespace)(ptr, name.as_ptr());
            (api.set_layer)(ptr, 2); // TOP: under the island
            (api.set_anchor)(ptr, 2, 1);
            (api.set_margin)(ptr, 2, 58);
            (api.set_exclusive_zone)(ptr, -1);
        }
    }
    // It takes the keyboard only from someone whose pointer is here. COSMIC
    // hands it to every new window that would take it, and an agent may open
    // this one: what is being typed elsewhere would go on in the script.
    let take_keyboard: Rc<dyn Fn(bool)> = {
        let window = window.downgrade();
        Rc::new(move |on| {
            if let (Some(api), Some(window)) = (layer_api(), window.upgrade()) {
                unsafe { (api.set_keyboard_mode)(window.as_ptr() as *mut c_void, if on { 2 } else { 0 }) };
            }
        })
    };
    let pointer = gtk4::EventControllerMotion::new();
    window.add_controller(pointer.clone());

    let root = GtkBox::new(Orientation::Vertical, 6);
    root.add_css_class("prompter-root");
    let view = TextView::new();
    view.add_css_class("prompter-text");
    view.set_wrap_mode(gtk4::WrapMode::WordChar);
    view.set_justification(gtk4::Justification::Center);
    view.set_pixels_below_lines(4);
    // Clear of the mark.
    view.set_left_margin(26);
    view.set_right_margin(26);
    let live = state.lock().live.clone();
    if !state.lock().is_recording() {
        // It may have been changed with another program.
        load_script(&live);
    }
    view.buffer().set_text(&live.script());
    let size = Rc::new(Cell::new(1usize));
    view.add_css_class(SIZES[1]);
    let scroll = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vscrollbar_policy(gtk4::PolicyType::External)
        .vexpand(true)
        .child(&view)
        .build();
    // Marks the line to read.
    let marker = DrawingArea::new();
    marker.set_can_target(false);
    marker.set_draw_func(|_, cr, _, h| {
        cr.set_source_rgb(0.98, 0.75, 0.14);
        draw_rounded_rect(cr, 0.0, h as f64 * READING_LINE - 3.0, 4.0, 34.0, 2.0);
        cr.fill().ok();
    });
    let overlay = gtk4::Overlay::new();
    overlay.set_child(Some(&scroll));
    overlay.add_overlay(&marker);
    let note = Label::new(None);
    note.add_css_class("prompter-note");
    // Next to the camera, over what was read already.
    note.set_valign(Align::Start);
    note.set_halign(Align::Center);
    note.set_wrap(true);
    note.set_max_width_chars(52);
    note.set_visible(false);
    note.set_can_target(false);
    let hint = Label::new(Some(HINT));
    hint.add_css_class("prompter-hint");
    hint.set_wrap(true);
    hint.set_max_width_chars(58);
    hint.set_justify(gtk4::Justification::Center);
    hint.set_halign(Align::Center);
    hint.set_valign(Align::Start);
    hint.set_margin_top(52);
    hint.set_can_target(false);
    overlay.add_overlay(&hint);
    overlay.add_overlay(&note);
    let show_note: ShowNote = {
        let latest = Rc::new(Cell::new(0u32));
        Rc::new(move |text, seconds| {
            note.set_text(text);
            note.set_visible(true);
            latest.set(latest.get() + 1);
            let (this, latest, note) = (latest.get(), latest.clone(), note.clone());
            glib::timeout_add_local_once(Duration::from_secs_f64(seconds), move || {
                if latest.get() == this {
                    note.set_visible(false);
                }
            });
        })
    };

    let bar = GtkBox::new(Orientation::Horizontal, 6);
    bar.add_css_class("prompter-bar");
    let button = |label: &str, tip: &str| {
        let b = Button::with_label(label);
        b.add_css_class("action-chip");
        b.set_valign(Align::Center);
        b.set_focus_on_click(false);
        b.set_tooltip_text(Some(tip));
        b
    };
    let edit_btn = button("Edit", "Change the script");
    let play_btn = button("Scroll", "Rehearse without recording. While recording, it scrolls by itself");
    let top_btn = button("To top", "Back to the first line");
    let voice_label = |on: bool| if on { "● Voice" } else { "○ Voice" };
    let follows = state.lock().settings.prompter_follows;
    let voice_btn = Button::with_label(voice_label(follows));
    voice_btn.add_css_class(if follows { "toggle-chip-on" } else { "toggle-chip" });
    voice_btn.set_valign(Align::Center);
    let finds_words = crate::transcribe::available();
    voice_btn.set_tooltip_text(Some(if finds_words {
        "Follows your voice: scrolls while you speak, waits while you do not, and finds your place when you skip \
         or repeat a line. Listens to the microphone while recording and while you rehearse"
    } else {
        "Follows your voice: scrolls while you speak and waits while you do not. Listens to the microphone while \
         recording and while you rehearse. Install whisper.cpp to have it find your place, too"
    }));
    {
        let st = state.clone();
        voice_btn.connect_clicked(move |btn| {
            let on = {
                let mut g = st.lock();
                g.settings.prompter_follows = !g.settings.prompter_follows;
                g.settings.save();
                g.settings.prompter_follows
            };
            set_btn_text(btn, voice_label(on));
            btn.remove_css_class(if on { "toggle-chip" } else { "toggle-chip-on" });
            btn.add_css_class(if on { "toggle-chip-on" } else { "toggle-chip" });
        });
    }
    let slower = button("−", "Slower");
    let faster = button("+", "Faster");
    let type_btn = button("Aa", "Text size");
    let close = icon_button("close", "");
    close.add_css_class("close-pill");
    let info = Label::new(None);
    info.add_css_class("prompter-info");
    info.set_hexpand(true);
    for w in [&edit_btn, &play_btn, &top_btn] {
        bar.append(w);
    }
    bar.append(&info);
    for w in [&voice_btn, &slower, &faster, &type_btn, &close] {
        bar.append(w);
    }
    // The text comes first: the closer to the camera, the better it looks.
    root.append(&overlay);
    root.append(&bar);
    window.set_child(Some(&root));

    let refresh_info: Rc<dyn Fn()> = {
        let (view, info, st) = (view.clone(), info.clone(), state.clone());
        Rc::new(move || {
            let wpm = st.lock().settings.prompter_wpm;
            info.set_text(&info_text(parse_script(&text_of(&view)).1, wpm));
        })
    };
    let running = Rc::new(Cell::new(false));
    let to_top = Rc::new(Cell::new(true));
    let set_running: Rc<dyn Fn(bool)> = {
        let (running, btn) = (running.clone(), play_btn.clone());
        Rc::new(move |on| {
            running.set(on);
            set_btn_text(&btn, if on { "Hold" } else { "Scroll" });
        })
    };
    let set_editing: Rc<dyn Fn(bool)> = {
        let (view, btn, refresh) = (view.clone(), edit_btn.clone(), refresh_info.clone());
        let set_running = set_running.clone();
        let (live, show_note, hint) = (live.clone(), show_note.clone(), hint.clone());
        let (pointer, take_keyboard) = (pointer.clone(), take_keyboard.clone());
        Rc::new(move |on| {
            view.set_editable(on);
            view.set_cursor_visible(on);
            set_btn_text(&btn, if on { "Done" } else { "Edit" });
            let dir = crate::bundled::config_dir();
            if on {
                set_running(false);
                keep_version(&dir);
                view.grab_focus();
            } else {
                let (typed, text) = (text_of(&view), tidy(&text_of(&view)));
                if typed != text {
                    replace_text(&view, &text);
                }
                if let Err(err) = save_script(&dir, &text) {
                    show_note(&format!("The script could not be saved: {err}"), 12.0);
                }
                live.set_script(&text);
                if !pointer.contains_pointer() {
                    take_keyboard(false);
                }
            }
            hint.set_visible(!on && view.buffer().char_count() == 0);
            style_cues(&view);
            refresh();
        })
    };
    hint.set_visible(view.buffer().char_count() == 0);
    {
        let take_keyboard = take_keyboard.clone();
        pointer.connect_enter(move |_, _, _| take_keyboard(true));
    }
    {
        let view = view.clone();
        pointer.connect_leave(move |_| {
            if !view.is_editable() {
                take_keyboard(false);
            }
        });
    }
    view.set_editable(false);
    view.set_cursor_visible(false);
    style_cues(&view);
    refresh_info();
    let set_text: SetText = {
        let (view, refresh, to_top) = (view.clone(), refresh_info.clone(), to_top.clone());
        let (st, hint) = (state.clone(), hint.clone());
        Rc::new(move |text| {
            if view.is_editable() {
                bail!("the user is editing the script in the teleprompter right now");
            }
            replace_text(&view, text);
            hint.set_visible(text.is_empty());
            style_cues(&view);
            refresh();
            to_top.set(!st.lock().is_recording());
            Ok(())
        })
    };

    {
        let (view, set_editing) = (view.clone(), set_editing.clone());
        edit_btn.connect_clicked(move |_| set_editing(!view.is_editable()));
    }
    {
        let (running, set_running, set_editing, view) =
            (running.clone(), set_running.clone(), set_editing.clone(), view.clone());
        play_btn.connect_clicked(move |_| {
            if view.is_editable() {
                set_editing(false);
            }
            set_running(!running.get());
        });
    }
    {
        let to_top = to_top.clone();
        top_btn.connect_clicked(move |_| to_top.set(true));
    }
    for (btn, step) in [(&slower, -10i32), (&faster, 10)] {
        let (st, refresh) = (state.clone(), refresh_info.clone());
        btn.connect_clicked(move |_| {
            {
                let mut g = st.lock();
                g.settings.prompter_wpm = g.settings.prompter_wpm.saturating_add_signed(step).clamp(60, 260);
                g.settings.save();
            }
            refresh();
        });
    }
    // When the text last began to be laid out anew, which takes GTK a moment.
    let laid_out = Rc::new(Cell::new(Instant::now()));
    {
        let (view, laid_out) = (view.clone(), laid_out.clone());
        type_btn.connect_clicked(move |_| {
            laid_out.set(Instant::now());
            view.remove_css_class(SIZES[size.get()]);
            size.set((size.get() + 1) % SIZES.len());
            view.add_css_class(SIZES[size.get()]);
        });
    }
    {
        let win = window.clone();
        close.connect_clicked(move |_| win.close());
    }
    {
        let (view, set_editing, live) = (view.clone(), set_editing.clone(), live.clone());
        window.connect_close_request(move |_| {
            if view.is_editable() {
                set_editing(false);
            }
            OPEN.with(|o| o.borrow_mut().take());
            IS_OPEN.store(false, Ordering::Relaxed);
            live.set_prompter(Prompter::default());
            glib::Propagation::Proceed
        });
    }

    // When the text was last touched: wheel, finger, or key.
    let touched = Rc::new(Cell::new(None::<Instant>));
    {
        let hand = gtk4::EventControllerLegacy::new();
        hand.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let touched = touched.clone();
        hand.connect_event(move |_, event| {
            use gdk4::EventType::{ButtonPress, KeyPress, Scroll, TouchBegin, TouchUpdate};
            if matches!(event.event_type(), ButtonPress | KeyPress | Scroll | TouchBegin | TouchUpdate) {
                touched.set(Some(Instant::now()));
            }
            glib::Propagation::Proceed
        });
        scroll.add_controller(hand);
    }
    // When it was last changed, until that is saved, and whether that is news.
    let changed = Rc::new(Cell::new((None::<Instant>, true)));
    {
        let (changed, laid_out) = (changed.clone(), laid_out.clone());
        view.buffer().connect_changed(move |_| {
            changed.set((Some(Instant::now()), true));
            laid_out.set(Instant::now());
        });
    }

    // Scrolls on the frame clock and fires cues.
    {
        let st = state.clone();
        let take = live.clone();
        let adj = scroll.vadjustment();
        let last_frame = Cell::new(0i64);
        let pos = Cell::new(0.0f64);
        // Where it is going: a line and a character in it, and how far below
        // that. The text may be laid out anew at any time.
        let place = Cell::new((0i32, 0i32));
        let below = Cell::new(0.0f64);
        // Whether a recording is live and not paused, as of the last frame.
        let was_live = Cell::new((false, false));
        let fired = Cell::new(None::<usize>);
        // The last news of where the speaker is, and how far the text went
        // on by itself since then.
        let heard = Cell::new(0u32);
        let ahead = Cell::new(0.0f64);
        let script = RefCell::new((Vec::new(), 0usize));
        let root = root.clone();
        view.add_tick_callback(move |view, clock| {
            let now = clock.frame_time();
            let dt = ((now - last_frame.replace(now)) as f64 / 1e6).clamp(0.0, 0.1);
            let height = scroll.height() as f64;
            // Room above and below, so the first and last lines can reach
            // the reading line.
            let room = ((height * READING_LINE) as i32, (height * (1.0 - READING_LINE)) as i32);
            if view.top_margin() != room.0 {
                view.set_top_margin(room.0);
                view.set_bottom_margin(room.1);
            }
            let Some((recording, live, rolling, moving, wpm, follows)) = st.try_lock().map(|mut g| {
                // A share that broke off goes on where it was, not from the top.
                let live = g.has_begun();
                let rolling = g.recording_start.is_some() && g.countdown_left().is_none();
                let moving = rolling && !g.is_paused_by_user();
                let (wpm, follows) = (f64::from(g.settings.prompter_wpm), g.settings.prompter_follows);
                (g.is_recording(), live, rolling, moving, wpm, follows)
            }) else {
                return glib::ControlFlow::Continue;
            };
            take.set_prompter(Prompter {
                open: true,
                rehearsing: follows && running.get() && !recording,
                by_clock: !follows,
            });
            let before = was_live.replace((live, moving));
            if live && !before.0 {
                root.add_css_class("prompter-live");
                if view.is_editable() {
                    set_editing(false);
                }
                to_top.set(true);
                fired.set(None);
            } else if before.0 && !live {
                root.remove_css_class("prompter-live");
            }
            if moving != before.1 {
                set_running(moving);
            }

            let (since, new_text) = changed.get();
            if new_text {
                *script.borrow_mut() = parse_script(&text_of(view));
                changed.set((since, false));
            } else if since.is_some_and(|at| view.is_editable() && at.elapsed() > Duration::from_secs(1)) {
                // Not only when it is done: the computer may go down first.
                let _ = save_script(&crate::bundled::config_dir(), &tidy(&text_of(view)));
                changed.set((None, false));
            }
            // What to scroll to for having this at the reading line.
            let top_of = |(line, offset): (i32, i32)| {
                let buffer = view.buffer();
                let at = buffer.iter_at_line_offset(line, offset).unwrap_or_else(|| buffer.end_iter());
                (f64::from(view.iter_location(&at).y()) - 2.0).max(0.0)
            };
            let go_from_line_at = |y: f64| {
                let line = view.line_at_y(y as i32 + 6).0.line();
                place.set((line, 0));
                below.set(y - top_of((line, 0)));
                take.scrolled_to_line(line as usize);
            };
            let by_hand = view.is_editable() || touched.get().is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
            if by_hand && (adj.value() - pos.get()).abs() > 1.5 {
                // Scrolling by hand moves the reading position.
                pos.set(adj.value());
                ahead.set(0.0);
                go_from_line_at(pos.get());
            }
            if to_top.replace(false) {
                take.go_to_line(0);
                pos.set(0.0);
            }
            let script = script.borrow();
            let travel = (adj.upper() - adj.page_size()).max(0.0);
            let voice = if follows { take.voice() } else { None };
            let by_words = voice.is_some() && take.cues_by_voice();
            let wpm = if voice.is_some() { take.pace().unwrap_or(wpm) } else { wpm };
            let speed = travel / reading_time(script.1, wpm).max(0.1);
            // News of where the speaker is, or where somebody wants to go.
            let news = take.position().map(|p| (p, if follows { p.moves } else { p.asked }));
            if let Some((p, count)) = news.filter(|n| n.1 != heard.get()) {
                place.set((p.line as i32, p.offset as i32));
                // On the way there already, by what was said since.
                below.set(p.since * speed);
                ahead.set(p.since * speed);
                heard.set(count);
            }
            // Between the news it goes on while they speak, but not far: they
            // may be saying something else. When the news is late, it is not
            // because of them, and they need to read on.
            let far = by_words && ahead.get() > speed * 60.0 / wpm * 25.0 && !take.is_behind(12.0);
            if running.get() && script.1 > 0 && !far && voice.is_none_or(|v| v.speaking) {
                ahead.set(ahead.get() + speed * dt);
                below.set(below.get() + speed * dt);
                let settled = laid_out.get().elapsed() > Duration::from_millis(500);
                if !by_words && settled && !by_hand {
                    // Nobody else knows which line is being read.
                    go_from_line_at((top_of(place.get()) + below.get()).min(travel));
                }
            }
            let gap = (top_of(place.get()) + below.get()).min(travel) - pos.get();
            pos.set(pos.get() + if gap.abs() < 0.1 { gap } else { gap * (1.0 - (-dt / 0.28).exp()) });
            adj.set_value(pos.get());

            // Heard cues are dated to the pause they belong in; see `live`.
            if rolling && !script.0.is_empty() && !by_words {
                let offsets: Vec<f64> = script.0.iter().map(|&(n, _)| top_of((n, 0)) - pos.get()).collect();
                let passed = passed_cue(&offsets);
                if passed != fired.replace(passed) {
                    if let (Some(i), Some(mut g)) = (passed, st.try_lock()) {
                        g.set_scene(script.0[i].1);
                    } else if passed.is_some() {
                        // The state was busy; try again on the next frame.
                        fired.set(None);
                    }
                }
            }
            glib::ControlFlow::Continue
        });
    }

    if let Ok(path) = std::env::var("HYPERGSR_PROMPTER_SHOT") {
        let (win, root) = (window.clone(), root.clone());
        glib::timeout_add_local_once(Duration::from_millis(1200), move || {
            crate::gui::save_widget_png(&root, &win, &path);
        });
    }
    OPEN.with(|o| *o.borrow_mut() = Some(Open { window: window.downgrade(), set_text, note: show_note }));
    IS_OPEN.store(true, Ordering::Relaxed);
    window.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cues_are_found_and_not_counted_as_words() {
        let (cues, words) = parse_script("[camera]\nHi, I'm testing this.\n\n [Split] \nLook at [this] part.\n[note to self]\n");
        assert_eq!(cues, vec![(0, CameraLayout::Full), (3, CameraLayout::Split)]);
        // Brackets that name no layout stay part of the text.
        assert_eq!(words, 4 + 4 + 3);
    }

    #[test]
    fn lines_are_the_same_ones_everywhere() {
        // What GTK takes for the end of a line, and what it refuses.
        let odd = "\u{feff}[camera]\r\nHi\u{0} there.\rSecond\u{2029}Third\u{2028}Fourth\tone\n";
        assert_eq!(tidy(odd), "[camera]\nHi there.\nSecond\nThird\nFourth\tone\n");
        assert_eq!(parse_script(&tidy(odd)).0, vec![(0, CameraLayout::Full)]);
        assert_eq!(tidy("Très bien 👩‍💻\n"), "Très bien 👩‍💻\n");
    }

    #[test]
    fn a_script_is_not_lost() {
        let dir = std::env::temp_dir().join(format!("hypergsr-script-{}", std::process::id()));
        let kept = || std::fs::read_dir(dir.join("scripts")).map_or(0, |d| d.count());
        keep_version(&dir);
        assert_eq!(kept(), 0, "there was none");
        for text in ["my own words", "my own words", "an agent's", "", "another agent's"] {
            keep_version(&dir);
            save_script(&dir, text).unwrap();
            assert_eq!(std::fs::read_to_string(dir.join("script.txt")).unwrap(), text);
        }
        assert_eq!(kept(), 2, "each once, and nothing for an empty one");
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir.join("scripts")).unwrap().map(|e| e.unwrap().path()).collect();
        files.sort();
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), "my own words");
        assert!(!dir.join("script.new").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_estimate_follows_the_pace() {
        assert_eq!(info_text(140, 140), "140 words  ·  1:00 at 140 wpm");
        assert_eq!(info_text(210, 140), "210 words  ·  1:30 at 140 wpm");
        assert_eq!(info_text(0, 140), "0 words  ·  0:00 at 140 wpm");
    }

    #[test]
    fn scrolling_back_for_a_retake_restores_the_earlier_scene() {
        assert_eq!(passed_cue(&[5.0, 300.0]), None);
        assert_eq!(passed_cue(&[-1.0, 200.0]), Some(0));
        assert_eq!(passed_cue(&[-400.0, 0.0]), Some(1));
        assert_eq!(passed_cue(&[-100.0, 150.0]), Some(0));
    }
}
