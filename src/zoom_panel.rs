//! The drawer's zoom page, below its live preview: when, how close, and how
//! fast the video zooms in, and what does it by hand.

use crate::cursor::CursorSample;
use crate::gui::{icon_button, set_active_segment, set_btn_text, set_name};
use crate::state::SharedStudioState;
use crate::studio_panel::{caption, segments, update, CLICKS_NEED_INPUT};
use crate::zoom_engine::{AutoZoomMode, ComboActionMode, ZoomComboBinding};
use gtk4::prelude::*;
use gtk4::{ApplicationWindow, Box as GtkBox, EventControllerKey, Label, Orientation, PropagationPhase};
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

const DEPTHS: [f32; 4] = [1.5, 2.0, 2.4, 2.8];
/// Stiffness of the spring that moves the picture.
const SPEEDS: [f32; 3] = [38.0, 60.0, 115.0];
const ACTIONS: [ComboActionMode; 3] =
    [ComboActionMode::ToggleLock, ComboActionMode::HoldToZoom, ComboActionMode::StepCycle];
/// How long it waits for the button or key that is to zoom by hand.
const PATIENCE: Duration = Duration::from_secs(10);

// Keys by their X11 codes, which GTK uses on Wayland too.
/// Escape, Tab, Enter, Space, keypad Enter, and the arrows are how the panel
/// is used.
const PANEL_KEYS: [u32; 9] = [9, 23, 36, 65, 104, 111, 113, 114, 116];
/// Ctrl, Shift, Alt, and Super only go with something else.
const MODIFIERS: [u32; 8] = [37, 50, 62, 64, 105, 108, 133, 134];

/// The combos to choose from, and what to do for each.
fn combos() -> [(ZoomComboBinding, &'static str); 4] {
    [
        (ZoomComboBinding::CursorShake, "Shake the pointer from side to side"),
        (ZoomComboBinding::MiddleClick, "Click the middle mouse button"),
        (ZoomComboBinding::CtrlClick, "Hold Ctrl and click"),
        (ZoomComboBinding::DoubleClick, "Double-click"),
    ]
}

/// Takes the combo that was pressed, or says why there is none.
type Take = Rc<dyn Fn(Result<ZoomComboBinding, &'static str>)>;

pub(crate) struct ZoomPanel {
    pub card: GtkBox,
    /// Shows the choices as they are now.
    pub show: Rc<dyn Fn()>,
    /// Until when it waits for the button or key that is to zoom by hand.
    learning: Rc<Cell<Option<Instant>>>,
    /// The seconds left when that was last shown.
    shown: Cell<u64>,
    take: Take,
}

impl ZoomPanel {
    pub fn is_learning(&self) -> bool {
        self.learning.get().is_some()
    }

    /// The bar's tick says what is pressed, anywhere on the screen.
    pub fn observe(&self, seen: &CursorSample) {
        let Some(until) = self.learning.get() else { return };
        let left = seconds_until(until);
        if left == 0 || !self.card.is_mapped() {
            (self.take)(Err("Nothing was pressed, so nothing has changed"));
        } else if let Some(combo) = combo_made(seen, key_name) {
            (self.take)(Ok(combo));
        } else if self.shown.replace(left) != left {
            (self.show)();
        }
    }
}

fn seconds_until(moment: Instant) -> u64 {
    moment.saturating_duration_since(Instant::now()).as_secs_f32().ceil() as u64
}

/// What somebody just pressed, as a combo.
fn combo_made(c: &CursorSample, key_name: impl Fn(u32) -> String) -> Option<ZoomComboBinding> {
    let held: Vec<&str> =
        [(c.ctrl_down, "Ctrl"), (c.alt_down, "Alt"), (c.shift_down, "Shift"), (c.super_down, "Super")]
            .into_iter()
            .filter_map(|(down, name)| down.then_some(name))
            .collect();
    let alone = held.is_empty();
    let (mouse_button, keycode, name) = match c.active_keycode {
        _ if c.middle_down => (2, 0, "middle click".to_string()),
        _ if c.right_down => (3, 0, "right click".to_string()),
        _ if c.side_down => (4, 0, "side button".to_string()),
        _ if c.left_down && !alone => (1, 0, "click".to_string()),
        0 => return None,
        key if MODIFIERS.contains(&key) || alone && PANEL_KEYS.contains(&key) => return None,
        key => (0, key, key_name(key)),
    };
    Some(match mouse_button {
        1 if held == ["Ctrl"] => ZoomComboBinding::CtrlClick,
        2 if alone => ZoomComboBinding::MiddleClick,
        3 if alone => ZoomComboBinding::RightClick,
        4 if alone => ZoomComboBinding::SideButton,
        _ => ZoomComboBinding::Custom {
            ctrl: c.ctrl_down,
            alt: c.alt_down,
            shift: c.shift_down,
            super_key: c.super_down,
            mouse_button,
            keycode,
            shake: false,
            label: held.into_iter().chain([name.as_str()]).collect::<Vec<_>>().join(" + "),
        },
    })
}

/// What a key is called, as far as the keyboard layout tells.
fn key_name(code: u32) -> String {
    let key = gdk4::Display::default().and_then(|d| d.map_keycode(code)).and_then(|keys| keys.into_iter().next());
    match key.and_then(|(_, key)| key.name()) {
        Some(name) if name.chars().count() == 1 => name.to_uppercase(),
        Some(name) => name.replace('_', " "),
        None => format!("key {code}"),
    }
}

fn nearest(choices: &[f32], value: f32) -> usize {
    let far = |i: &usize| (choices[*i] - value).abs();
    (0..choices.len()).min_by(|a, b| far(a).total_cmp(&far(b))).unwrap_or(0)
}

/// Builds the page. `preview_row` has the buttons that try the zoom, and
/// `wake` has the bar look at once what is pressed.
pub(crate) fn build(
    state: &SharedStudioState,
    footer: &Label,
    window: &ApplicationWindow,
    preview_row: &GtkBox,
    wake: impl Fn() + 'static,
) -> ZoomPanel {
    // What the recorder sees while other apps are in front.
    let (clicks, keys) = {
        let g = state.lock();
        (g.cursor_tracker.sees_clicks(), g.cursor_tracker.reads_keys())
    };
    let card = GtkBox::new(Orientation::Vertical, 6);
    card.add_css_class("bento-card");

    card.append(&caption("WHEN THE VIDEO ZOOMS IN"));
    let (mode_track, mode_btns) = {
        let (st, footer) = (state.clone(), footer.clone());
        segments(&["No zoom", "Automatic", "On clicks", "By hand"], 0, move |i| {
            update(&st, |s| {
                s.auto_zoom = i > 0;
                s.zoom_mode =
                    [s.zoom_mode, AutoZoomMode::SmartCursorFollow, AutoZoomMode::ClickToZoom, AutoZoomMode::Manual][i];
            });
            if i == 0 {
                st.lock().zoom_engine.release_manual_lock();
            }
            footer.set_text(
                [
                    "○ The video keeps the whole picture",
                    "✓ The video zooms in where you click, and where the pointer comes to rest",
                    "✓ The video zooms in only where you click",
                    "✓ The video zooms in only when you do it yourself, as chosen below",
                ][i],
            );
        })
    };
    set_name(&mode_track, "When the video zooms in");
    let auto = "Zooms in where you click and where the pointer comes to rest, and out again after a moment";
    mode_btns[0].set_tooltip_text(Some("The video keeps the whole picture"));
    mode_btns[1].set_tooltip_text(Some(&if clicks { auto.to_string() } else { format!("{auto}. {CLICKS_NEED_INPUT}") }));
    mode_btns[2].set_tooltip_text(Some(if clicks { "Zooms in only where you click" } else { CLICKS_NEED_INPUT }));
    mode_btns[2].set_sensitive(clicks);
    mode_btns[3].set_tooltip_text(Some(
        "Zooms in only when you do it yourself: with the zoom button on the bar, or as chosen below",
    ));
    card.append(&mode_track);

    // Of no use in a video that does not zoom.
    let options = GtkBox::new(Orientation::Vertical, 6);
    options.append(&caption("HOW CLOSE, AND HOW FAST"));
    // Shows a new choice in the preview.
    let preview = {
        let st = state.clone();
        move || {
            let mut g = st.lock();
            let (x, y, depth, now) = (g.last_cursor.smooth_x, g.last_cursor.smooth_y, g.settings.zoom_depth, g.now_ms());
            g.zoom_engine.trigger_manual_zoom(x, y, depth, now, 1650);
        }
    };
    let (depth_track, depth_btns) = {
        let (st, footer, preview) = (state.clone(), footer.clone(), preview.clone());
        segments(&["1.5×", "2×", "2.4×", "2.8×"], 1, move |i| {
            update(&st, |s| s.zoom_depth = DEPTHS[i]);
            preview();
            footer.set_text(&format!("✓ The video zooms in to {}×", DEPTHS[i]));
        })
    };
    set_name(&depth_track, "How close the video zooms in");
    options.append(&depth_track);
    let (speed_track, speed_btns) = {
        let (st, footer) = (state.clone(), footer.clone());
        segments(&["Gentle", "Balanced", "Quick"], 1, move |i| {
            update(&st, |s| s.zoom_speed = SPEEDS[i]);
            preview();
            footer.set_text(
                [
                    "✓ The video zooms in slowly and softly",
                    "✓ The video zooms in at an even pace",
                    "✓ The video zooms in quickly",
                ][i],
            );
        })
    };
    set_name(&speed_track, "How fast the video zooms in");
    options.append(&speed_track);

    options.append(&caption("ZOOM IN YOURSELF"));
    let learning = Rc::new(Cell::new(None::<Instant>));
    let (combo_track, combo_btns) = {
        let (st, footer, learning) = (state.clone(), footer.clone(), learning.clone());
        let labels = ["shake:Shake", "mouse:Middle", "ctrl-click:Ctrl+Click", "double-click:Double"];
        segments(&labels, 0, move |i| {
            let (combo, how) = combos()[i].clone();
            learning.set(None);
            update(&st, |s| s.zoom_combo = combo);
            footer.set_text(&format!("✓ {how} to zoom in yourself"));
        })
    };
    set_name(&combo_track, "What zooms in by hand");
    for ((button, (_, how)), seen) in combo_btns.iter().zip(combos()).zip([true, clicks, keys, clicks]) {
        button.set_sensitive(seen);
        button.set_tooltip_text(Some(match seen {
            true => how,
            false if clicks => "Works on X11 only: Wayland shows keys to nobody but the app you type in",
            false => CLICKS_NEED_INPUT,
        }));
    }
    options.append(&combo_track);

    let learn_btn = icon_button("mouse", " ");
    learn_btn.set_sensitive(clicks);
    learn_btn.set_tooltip_text(Some(match (clicks, keys) {
        (_, true) => "Takes the middle, right, or side button, or a key, alone or with Ctrl, Alt, Shift, or Super",
        (true, _) => "Takes the middle, right, or side button of the mouse",
        _ => CLICKS_NEED_INPUT,
    }));
    options.append(&learn_btn);

    let (action_track, action_btns) = {
        let (st, footer) = (state.clone(), footer.clone());
        segments(&["Until repeated", "While held", "In two steps"], 0, move |i| {
            update(&st, |s| s.zoom_combo_action = ACTIONS[i]);
            footer.set_text(
                [
                    "✓ Stays zoomed in until you do it again",
                    "✓ Stays zoomed in while you hold it down",
                    "✓ Zooms in to 1.8×, then to 2.5×, then out again",
                ][i],
            );
        })
    };
    set_name(&action_track, "How long it stays zoomed in");
    action_btns[0].set_tooltip_text(Some("Stays zoomed in until you do it again"));
    action_btns[1].set_tooltip_text(Some(
        "Stays zoomed in while you hold it down. A shake or a double click counts for two seconds",
    ));
    action_btns[2].set_tooltip_text(Some("Zooms in to 1.8×, then to 2.5×, then out again"));
    options.append(&action_track);
    card.append(&options);

    let show: Rc<dyn Fn()> = {
        let (st, learning, preview_row) = (state.clone(), learning.clone(), preview_row.clone());
        let (mode_btns, combo_btns, learn_btn) = (mode_btns.clone(), combo_btns.clone(), learn_btn.clone());
        Rc::new(move || {
            let s = st.lock().settings.clone();
            let mode = match s.zoom_mode {
                _ if !s.auto_zoom => 0,
                AutoZoomMode::SmartCursorFollow | AutoZoomMode::TimelineKeyframes => 1,
                AutoZoomMode::ClickToZoom => 2,
                AutoZoomMode::Manual => 3,
            };
            set_active_segment(&mode_btns, mode);
            options.set_sensitive(s.auto_zoom);
            preview_row.set_sensitive(s.auto_zoom);
            set_active_segment(&depth_btns, nearest(&DEPTHS, s.zoom_depth));
            set_active_segment(&speed_btns, nearest(&SPEEDS, s.zoom_speed));
            let offered = combos().iter().position(|c| c.0 == s.zoom_combo);
            set_active_segment(&combo_btns, offered.unwrap_or(usize::MAX));
            set_active_segment(&action_btns, ACTIONS.iter().position(|a| *a == s.zoom_combo_action).unwrap_or(0));

            // Offers to take any other button, waits for it, or shows it.
            let what = if keys { "button or key" } else { "mouse button" };
            let wait = learning.get().map(seconds_until);
            set_btn_text(
                &learn_btn,
                &match (wait, offered) {
                    (Some(sec), _) => format!("Press the {what} now ({sec} s) · Esc to cancel"),
                    (None, None) => format!("Now: {} · Change…", s.zoom_combo.short_label()),
                    (None, Some(_)) => format!("Use another {what}…"),
                },
            );
            let (old, new) = if wait.is_some() || offered.is_none() {
                ("action-chip", "toggle-chip-on")
            } else {
                ("toggle-chip-on", "action-chip")
            };
            learn_btn.remove_css_class(old);
            learn_btn.add_css_class(new);
        })
    };
    show();
    for button in mode_btns.iter().chain(&combo_btns) {
        let show = show.clone();
        button.connect_clicked(move |_| show());
    }

    let take: Take = {
        let (st, footer, learning, show) = (state.clone(), footer.clone(), learning.clone(), show.clone());
        Rc::new(move |pressed| {
            learning.set(None);
            match pressed {
                Ok(combo) => {
                    footer.set_text(&format!("✓ Zoom in yourself with: {}", combo.short_label()));
                    update(&st, |s| s.zoom_combo = combo);
                    // This press was not meant to zoom.
                    st.lock().zoom_engine.release_manual_lock();
                }
                Err(why) => footer.set_text(why),
            }
            show();
        })
    };
    {
        let (footer, learning, show, take) = (footer.clone(), learning.clone(), show.clone(), take.clone());
        learn_btn.connect_clicked(move |_| {
            if learning.get().is_some() {
                return take(Err("Nothing was changed"));
            }
            learning.set(Some(Instant::now() + PATIENCE));
            footer.set_text("Waiting for what is to zoom in from now on");
            show();
            wake();
        });
    }

    // Keys pressed on the bar itself come to it first.
    let typed = EventControllerKey::new();
    typed.set_propagation_phase(PropagationPhase::Capture);
    {
        let (footer, learning, take) = (footer.clone(), learning.clone(), take.clone());
        typed.connect_key_pressed(move |_, key, code, mods| {
            if learning.get().is_none() {
                return glib::Propagation::Proceed;
            }
            if key == gdk4::Key::Escape {
                take(Err("Nothing was changed"));
                return glib::Propagation::Stop;
            }
            let made = CursorSample {
                active_keycode: code,
                ctrl_down: mods.contains(gdk4::ModifierType::CONTROL_MASK),
                alt_down: mods.contains(gdk4::ModifierType::ALT_MASK),
                shift_down: mods.contains(gdk4::ModifierType::SHIFT_MASK),
                super_down: mods.contains(gdk4::ModifierType::SUPER_MASK),
                ..CursorSample::default()
            };
            match combo_made(&made, key_name) {
                None => return glib::Propagation::Proceed,
                Some(combo) if keys => take(Ok(combo)),
                Some(_) => footer.set_text("Wayland shows keys to nobody but the app you type in. Press a mouse button"),
            }
            glib::Propagation::Stop
        });
    }
    window.add_controller(typed);
    ZoomPanel { card, show, learning, shown: Cell::new(0), take }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_combo_is_what_was_pressed() {
        let made = |c: CursorSample| combo_made(&c, |code| format!("K{code}")).map(|m| m.short_label());
        let none = CursorSample::default();
        assert_eq!(made(none), None);
        assert_eq!(made(CursorSample { left_down: true, ..none }), None, "a plain click is how the panel is used");
        assert_eq!(made(CursorSample { active_keycode: 23, ..none }), None, "Tab goes to the next button");
        assert_eq!(made(CursorSample { active_keycode: 37, ctrl_down: true, ..none }), None, "Ctrl waits for more");
        assert_eq!(made(CursorSample { side_down: true, ..none }).as_deref(), Some("side button"));
        assert_eq!(made(CursorSample { active_keycode: 75, ..none }).as_deref(), Some("K75"));
        let with_ctrl = CursorSample { ctrl_down: true, right_down: true, ..none };
        assert_eq!(made(with_ctrl).as_deref(), Some("Ctrl + right click"));
        let combo = combo_made(&with_ctrl, |_| String::new()).unwrap();
        assert!(combo.is_active(&with_ctrl));
        assert!(!combo.is_active(&CursorSample { right_down: true, ..none }));
    }

    #[test]
    fn a_value_that_is_not_offered_shows_as_the_nearest() {
        assert_eq!(DEPTHS.map(|d| nearest(&DEPTHS, d)), [0, 1, 2, 3]);
        assert_eq!((nearest(&DEPTHS, 3.7), nearest(&SPEEDS, 70.0)), (3, 1));
    }
}
