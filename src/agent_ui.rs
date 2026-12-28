//! What an AI agent's help looks like on screen: the question whether it may
//! help at all, and its short notes to the speaker.

use crate::agent::Guest;
use crate::camera_check::add_css;
use crate::gui::layer_api;
use crate::settings::AgentAccess;
use crate::state::{Phase, SharedStudioState};
use gtk4::prelude::*;
use gtk4::{Align, Application, Box as GtkBox, Button, Label, Orientation};
use std::cell::{Cell, RefCell};
use std::ffi::{c_void, CString};
use std::rc::Rc;
use std::time::Duration;

const CSS: &str = r#"
window.agent-window { background-color: rgba(12, 14, 19, 0.97); color: #e4e4e7; border-radius: 16px; }
.agent-ask { padding: 16px 18px; }
.agent-title { font-size: 15px; font-weight: 650; }
.agent-text { font-size: 12.5px; color: #b6bdc9; }
window.agent-note { background-color: rgba(8, 9, 12, 0.94); border-radius: 14px; }
.agent-note-text { font-size: 19px; font-weight: 600; color: #fde68a; padding: 10px 20px; }
"#;

/// A window at the top center, under the island. It appears on its own, so it
/// never takes the keyboard from where the user is typing.
fn window(app: &Application, class: &str) -> gtk4::Window {
    thread_local! { static STYLED: Cell<bool> = const { Cell::new(false) }; }
    if !STYLED.with(|s| s.replace(true)) {
        add_css(CSS);
    }
    let window = gtk4::Window::builder().application(app).title("HyperGSR").resizable(false).build();
    window.add_css_class(class);
    if let Some(api) = layer_api() {
        let ptr = window.as_ptr() as *mut c_void;
        let name = CString::new("hypergsr-agent").expect("no NUL");
        unsafe {
            (api.init_for_window)(ptr);
            (api.set_namespace)(ptr, name.as_ptr());
            (api.set_layer)(ptr, 3); // OVERLAY
            (api.set_anchor)(ptr, 2, 1);
            (api.set_margin)(ptr, 2, 58);
            (api.set_exclusive_zone)(ptr, -1);
            (api.set_keyboard_mode)(ptr, 0); // NONE
        }
    }
    window
}

fn text(content: &str, class: &str) -> Label {
    let label = Label::new(Some(content));
    label.add_css_class(class);
    label.set_wrap(true);
    label.set_max_width_chars(58);
    label.set_xalign(0.0);
    label
}

/// Closes what is on screen of it.
pub fn close(app: &Application) {
    for window in app.windows() {
        if window.has_css_class("agent-window") || window.has_css_class("agent-note") {
            window.close();
        }
    }
}

/// Asks once whether `guest` may help. The answer lands in `Live::access`.
pub fn ask_permission(app: &Application, state: &SharedStudioState, guest: &Guest) {
    let live = state.lock().live.clone();
    if !live.access.lock().ask(guest) {
        return;
    }
    let window = window(app, "agent-window");
    let root = GtkBox::new(Orientation::Vertical, 10);
    root.add_css_class("agent-ask");
    // The name is only what the program says about itself, and reads like that.
    root.append(&text("Let an AI agent help you record?", "agent-title"));
    let program = guest.program.as_ref().map_or(String::new(), |p| format!(", started by {p},"));
    root.append(&text(&format!("A program that calls itself “{}”{program} wants to:", guest.name), "agent-text"));
    let wishes = [
        "record, pause, and stop, and switch layouts",
        "run the teleprompter, and make edited copies",
        "use your camera and microphone, also before you record",
        "see the screen you record, and read what you say",
    ];
    root.append(&text(&wishes.map(|w| format!("•  {w}")).join("\n"), "agent-text"));
    root.append(&text(
        "What it sees and hears goes to the AI service it runs on. It cannot delete recordings. The bar shows AI \
         while it is at work; right-click that to send it away.",
        "agent-text",
    ));
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.set_halign(Align::End);
    let button = |label: &str, class: &str, tip: &str| {
        let b = Button::with_label(label);
        b.add_css_class(class);
        b.set_tooltip_text(Some(tip));
        row.append(&b);
        b
    };
    let deny = button("Not now", "action-chip", "It is not asked again until HyperGSR is closed");
    let always = button(
        "Always, for any agent",
        "action-chip",
        "Every AI agent on this computer may help from now on, without asking. You can change it under Studio",
    );
    let once = button("Allow", "shutter-rec", "Only this one, until HyperGSR is closed");
    root.append(&row);
    window.set_child(Some(&root));

    let answer = Rc::new(Cell::new(None::<bool>));
    for (btn, yes, setting) in [(&deny, false, None), (&once, true, None), (&always, true, Some(AgentAccess::Always))] {
        let (answer, st, win) = (answer.clone(), state.clone(), window.clone());
        btn.connect_clicked(move |_| {
            if let Some(setting) = setting {
                crate::studio_panel::update(&st, |s| s.agent_access = setting);
                st.lock().settings_changes += 1;
            }
            answer.set(Some(yes));
            win.close();
        });
    }
    {
        let (live, guest) = (live.clone(), guest.clone());
        window.connect_close_request(move |_| {
            live.access.lock().asked(&guest, answer.get());
            glib::Propagation::Proceed
        });
    }
    // Nobody answers by accident: not with a click meant for what was here a
    // moment ago, and not with a key, which has no button to press at first.
    row.set_sensitive(false);
    root.set_focusable(true);
    gtk4::prelude::GtkWindowExt::set_focus(&window, Some(&root));
    glib::timeout_add_local_once(Duration::from_millis(1000), move || row.set_sensitive(true));
    {
        let (win, st, guest) = (window.downgrade(), state.clone(), guest.clone());
        glib::timeout_add_local(Duration::from_millis(200), move || {
            let Some(win) = win.upgrade().filter(|w| w.is_visible()) else { return glib::ControlFlow::Break };
            // Settled in the settings, or everyone was sent away. Or the one
            // who asked is gone, or it would be in the video.
            let setting = st.lock().settings.agent_access;
            let filmed = crate::agent::is_filmed(&st);
            let settled = {
                let access = live.access.lock();
                access.allows(setting, &guest).is_some() || !access.is_asking(&guest)
            };
            if settled || filmed {
                win.close();
            }
            glib::ControlFlow::Continue
        });
    }
    if let Ok(path) = std::env::var("HYPERGSR_AGENT_SHOT") {
        let (win, root) = (window.clone(), root.clone());
        glib::timeout_add_local_once(Duration::from_millis(1300), move || crate::gui::save_widget_png(&root, &win, &path));
    }
    window.present();
}

/// Shows the speaker a short note for `seconds`, and says where; nowhere if it
/// would end up in the video.
pub fn show_note(app: &Application, state: &SharedStudioState, note: &str, seconds: f64) -> Option<&'static str> {
    let in_video = {
        let g = state.lock();
        g.phase() == Phase::Recording && g.screen_is_in_video()
    };
    if crate::prompter::show_note(note, seconds) {
        return Some(if in_video {
            "in the teleprompter. If the whole screen is recorded, both can be seen in the video"
        } else {
            "in the teleprompter"
        });
    }
    if in_video {
        return None;
    }
    thread_local! { static SHOWN: RefCell<Option<gtk4::Window>> = const { RefCell::new(None) }; }
    if let Some(old) = SHOWN.with(|s| s.borrow_mut().take()) {
        old.close();
    }
    let window = window(app, "agent-note");
    let label = text(note, "agent-note-text");
    label.set_max_width_chars(44);
    window.set_child(Some(&label));
    window.present();
    SHOWN.with(|s| *s.borrow_mut() = Some(window.clone()));
    let st = state.clone();
    let left = Cell::new((seconds * 10.0) as i32);
    glib::timeout_add_local(Duration::from_millis(100), move || {
        left.set(left.get() - 1);
        // It goes as soon as the screen comes into the video.
        let in_video = st.try_lock().is_some_and(|g| g.phase() == Phase::Recording && g.screen_is_in_video());
        if left.get() > 0 && !in_video && window.is_visible() {
            return glib::ControlFlow::Continue;
        }
        window.close();
        SHOWN.with(|s| {
            let mut s = s.borrow_mut();
            if s.as_ref() == Some(&window) {
                s.take();
            }
        });
        glib::ControlFlow::Break
    });
    Some("on the screen")
}
