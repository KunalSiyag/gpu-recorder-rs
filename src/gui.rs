use crate::settings::CameraLayout;
use crate::island_position::{self, IslandPos, DEFAULT_TOP_MARGIN};
use crate::cursor::ClickRipple;
use crate::state::{Finished, Phase, SharedStudioState, StudioState};
use crate::ticker::Ticker;
use crate::zoom_engine::{AutoZoomMode, CameraViewport};
use glib::object::ObjectType;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CssProvider, DrawingArea,
    EventControllerKey, EventControllerMotion, EventControllerScroll, EventControllerScrollFlags,
    GestureClick, GestureDrag, Image, Label, Orientation,
};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void, CString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ISLAND_WINDOW_TITLE: &str = "HyperGSR Dynamic Island";

fn asset_path(name: &str) -> PathBuf {
    let cwd_asset = std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("assets")
        .join(name);
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.to_path_buf()))
    {
        // npm bundle, system package (/usr/share/hypergsr), then a source checkout.
        for base in [
            exe_dir.join("assets"),
            exe_dir.join("../share/hypergsr/assets"),
            exe_dir.join("../../assets"),
        ] {
            let candidate = base.join(name);
            if candidate.exists() {
                return candidate;
            }
        }
    }
    if cwd_asset.exists() {
        return cwd_asset;
    }
    crate::bundled::icon(name).unwrap_or(cwd_asset)
}

/// Makes the bundled Inter font available to this process through
/// fontconfig, before GTK creates its font map.
fn register_ui_font() {
    let Some(path) = crate::bundled::ui_font() else {
        return;
    };
    let Ok(path) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return;
    };
    unsafe {
        let lib = CString::new("libfontconfig.so.1").unwrap();
        let handle = libc::dlopen(lib.as_ptr(), libc::RTLD_LAZY);
        if handle.is_null() {
            return;
        }
        let name = CString::new("FcConfigAppFontAddFile").unwrap();
        let sym = libc::dlsym(handle, name.as_ptr());
        if sym.is_null() {
            return;
        }
        type AddFontFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
        let add: AddFontFn = std::mem::transmute(sym);
        // A null config means the current one, which Pango uses.
        add(std::ptr::null_mut(), path.as_ptr());
    }
}

pub fn launch_gtk_ui(state: SharedStudioState, _web_port: u16) {
    register_ui_font();
    let app = Application::builder()
        .application_id(crate::shortcuts::APP_ID)
        .build();
    // Tests run a second copy next to the user's own instance.
    if std::env::var("HYPERGSR_NON_UNIQUE").as_deref() == Ok("1") {
        app.set_flags(gio::ApplicationFlags::NON_UNIQUE);
    }

    // For the style sheets: GTK's own windows, which open files, keep their look.
    app.connect_window_added(|_, window| window.add_css_class("hypergsr"));

    app.connect_activate(move |app| {
        // Launching HyperGSR again shows the island that is already open.
        if app.windows().iter().any(|w| w.title().as_deref() == Some(ISLAND_WINDOW_TITLE)) {
            app.activate_action("show", None);
            return;
        }
        build_dynamic_island(app, state.clone());
    });

    let empty_args: Vec<String> = vec![];
    app.run_with_args(&empty_args);
}

const LAYER_EDGE_LEFT: c_int = 0;
const LAYER_EDGE_TOP: c_int = 2;

/// Runtime handle to the dlopen'ed gtk4-layer-shell calls that position the island.
#[derive(Clone, Copy)]
struct LayerShell {
    window: *mut c_void,
    set_anchor: unsafe extern "C" fn(*mut c_void, c_int, c_int),
    set_margin: unsafe extern "C" fn(*mut c_void, c_int, c_int),
    set_keyboard_mode: unsafe extern "C" fn(*mut c_void, c_int),
}

/// Set for a recorder that an agent starts.
pub(crate) const FOR_AGENT: &str = "HYPERGSR_FOR_AGENT";

impl LayerShell {
    /// COSMIC gives the keyboard to every window that appears and may have it,
    /// and what somebody types elsewhere would press the bar's buttons.
    fn may_take_keyboard(&self, may: bool) {
        unsafe { (self.set_keyboard_mode)(self.window, if may { 2 } else { 0 }) };
    }

    /// `None` is the default spot: centered under the top edge.
    fn place(&self, pos: Option<IslandPos>) {
        unsafe {
            match pos {
                Some(p) => {
                    (self.set_anchor)(self.window, LAYER_EDGE_LEFT, 1);
                    (self.set_anchor)(self.window, LAYER_EDGE_TOP, 1);
                    (self.set_margin)(self.window, LAYER_EDGE_LEFT, p.x);
                    (self.set_margin)(self.window, LAYER_EDGE_TOP, p.y);
                }
                None => {
                    (self.set_anchor)(self.window, LAYER_EDGE_LEFT, 0);
                    (self.set_margin)(self.window, LAYER_EDGE_LEFT, 0);
                    (self.set_anchor)(self.window, LAYER_EDGE_TOP, 1);
                    (self.set_margin)(self.window, LAYER_EDGE_TOP, DEFAULT_TOP_MARGIN);
                }
            }
        }
    }
}

/// gtk4-layer-shell entry points, resolved once at runtime so the recorder
/// still starts on desktops without the library.
pub(crate) struct LayerApi {
    pub init_for_window: unsafe extern "C" fn(*mut c_void),
    pub set_layer: unsafe extern "C" fn(*mut c_void, c_int),
    pub set_anchor: unsafe extern "C" fn(*mut c_void, c_int, c_int),
    pub set_margin: unsafe extern "C" fn(*mut c_void, c_int, c_int),
    pub set_exclusive_zone: unsafe extern "C" fn(*mut c_void, c_int),
    pub set_keyboard_mode: unsafe extern "C" fn(*mut c_void, c_int),
    pub set_namespace: unsafe extern "C" fn(*mut c_void, *const c_char),
}

// SAFETY: plain C function pointers into a library that stays loaded.
unsafe impl Send for LayerApi {}
unsafe impl Sync for LayerApi {}

/// `None` when gtk4-layer-shell is missing or the compositor lacks
/// `zwlr_layer_shell_v1` (GNOME, X11).
pub(crate) fn layer_api() -> Option<&'static LayerApi> {
    static API: std::sync::OnceLock<Option<LayerApi>> = std::sync::OnceLock::new();
    API.get_or_init(|| unsafe {
        let wayland = gdk4::Display::default()
            .is_some_and(|d| d.type_().name() == "GdkWaylandDisplay");
        if !wayland {
            return None;
        }
        let path = CString::new("/usr/local/lib/x86_64-linux-gnu/libgtk4-layer-shell.so.0").unwrap();
        let mut handle = libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_GLOBAL);
        if handle.is_null() {
            let fallback = CString::new("libgtk4-layer-shell.so.0").unwrap();
            handle = libc::dlopen(fallback.as_ptr(), libc::RTLD_LAZY | libc::RTLD_GLOBAL);
        }
        if handle.is_null() {
            return None;
        }
        let sym = |name: &str| -> *mut c_void {
            let cs = CString::new(name).unwrap();
            libc::dlsym(handle, cs.as_ptr())
        };
        let names = [
            "gtk_layer_is_supported",
            "gtk_layer_init_for_window",
            "gtk_layer_set_layer",
            "gtk_layer_set_anchor",
            "gtk_layer_set_margin",
            "gtk_layer_set_exclusive_zone",
            "gtk_layer_set_keyboard_mode",
            "gtk_layer_set_namespace",
        ];
        if names.iter().any(|name| sym(name).is_null()) {
            return None;
        }
        type IsSupportedFn = unsafe extern "C" fn() -> c_int;
        let is_supported: IsSupportedFn = std::mem::transmute(sym("gtk_layer_is_supported"));
        if is_supported() == 0 {
            return None;
        }
        // Each symbol is cast to the field's function type, as declared above.
        #[allow(clippy::missing_transmute_annotations)]
        Some(LayerApi {
            init_for_window: std::mem::transmute(sym("gtk_layer_init_for_window")),
            set_layer: std::mem::transmute(sym("gtk_layer_set_layer")),
            set_anchor: std::mem::transmute(sym("gtk_layer_set_anchor")),
            set_margin: std::mem::transmute(sym("gtk_layer_set_margin")),
            set_exclusive_zone: std::mem::transmute(sym("gtk_layer_set_exclusive_zone")),
            set_keyboard_mode: std::mem::transmute(sym("gtk_layer_set_keyboard_mode")),
            set_namespace: std::mem::transmute(sym("gtk_layer_set_namespace")),
        })
    })
    .as_ref()
}

fn init_wayland_layer_shell(window: &ApplicationWindow) -> Option<LayerShell> {
    let api = layer_api()?;
    unsafe {
        let win_ptr = window.as_ptr() as *mut c_void;
        (api.init_for_window)(win_ptr);
        let ns = CString::new("hypergsr-dynamic-island").unwrap();
        (api.set_namespace)(win_ptr, ns.as_ptr());

        (api.set_layer)(win_ptr, 3); // OVERLAY: above every window, fullscreen ones included
        (api.set_anchor)(win_ptr, 1, 0);
        (api.set_anchor)(win_ptr, 3, 0);
        (api.set_exclusive_zone)(win_ptr, -1);
        let layer = LayerShell {
            window: win_ptr,
            set_anchor: api.set_anchor,
            set_margin: api.set_margin,
            set_keyboard_mode: api.set_keyboard_mode,
        };
        // An agent starts it while somebody is typing to the agent.
        layer.may_take_keyboard(std::env::var_os(FOR_AGENT).is_none());
        layer.place(None);
        Some(layer)
    }
}

fn monitor_size(window: &ApplicationWindow) -> Option<(i32, i32)> {
    let surface = window.surface()?;
    let monitor = WidgetExt::display(window).monitor_at_surface(&surface)?;
    let geometry = monitor.geometry();
    Some((geometry.width(), geometry.height()))
}

/// Logical height of the island's monitor, or of the first monitor before
/// the surface has been placed on one.
fn screen_height(window: &ApplicationWindow) -> i32 {
    monitor_size(window)
        .map(|(_, h)| h)
        .or_else(|| {
            let monitors = WidgetExt::display(window).monitors();
            let first = monitors.item(0)?.downcast::<gdk4::Monitor>().ok()?;
            Some(first.geometry().height())
        })
        .unwrap_or(1080)
}

fn island_size(window: &ApplicationWindow) -> (i32, i32) {
    (window.width().max(1), window.height().max(1))
}

/// Lets the user drag the island by any empty part of `bar` (`grip` shows a
/// grab cursor). Layer-shell surfaces cannot be moved by the compositor, so
/// the drag rewrites the surface margins instead; without layer-shell
/// (Flatpak on COSMIC, GNOME) `bar` sits in a `WindowHandle` and the
/// compositor moves the window. Returns a callback that pulls the island back
/// on screen after it changes size.
fn install_island_drag(
    window: &ApplicationWindow,
    bar: &GtkBox,
    grip: &GtkBox,
    layer: Option<LayerShell>,
) -> Rc<dyn Fn()> {
    grip.set_cursor_from_name(Some("grab"));
    let Some(layer) = layer else {
        grip.set_tooltip_text(Some("Drag to move"));
        return Rc::new(|| {});
    };
    grip.set_tooltip_text(Some("Drag to move · Double-click to re-center"));
    let drag = GestureDrag::new();
    drag.set_button(gdk4::BUTTON_PRIMARY);
    // Set once the pointer has moved far enough to be a drag, not a click.
    let dragging = Rc::new(Cell::new(false));

    let pos: Rc<Cell<Option<IslandPos>>> = Rc::new(Cell::new(island_position::load()));
    layer.place(pos.get());

    // Drag offsets are relative to where the compositor last put the surface,
    // which lags the margins we request by one frame.
    let applied = Rc::new(Cell::new(IslandPos { x: 0, y: 0 }));
    let requested = Rc::new(Cell::new(IslandPos { x: 0, y: 0 }));
    {
        let applied = applied.clone();
        let requested = requested.clone();
        window.connect_realize(move |win| {
            if let Some(clock) = win.frame_clock() {
                let applied = applied.clone();
                let requested = requested.clone();
                clock.connect_after_paint(move |_| applied.set(requested.get()));
            }
        });
    }

    let keep_on_screen: Rc<dyn Fn()> = {
        let win = window.clone();
        let pos = pos.clone();
        let applied = applied.clone();
        let requested = requested.clone();
        Rc::new(move || {
            let (Some(current), Some(monitor)) = (pos.get(), monitor_size(&win)) else {
                return;
            };
            let clamped = island_position::clamp(current, island_size(&win), monitor);
            if clamped != current {
                pos.set(Some(clamped));
                applied.set(clamped);
                requested.set(clamped);
                layer.place(Some(clamped));
            }
        })
    };
    {
        let keep_on_screen = keep_on_screen.clone();
        window.connect_map(move |_| {
            let keep_on_screen = keep_on_screen.clone();
            glib::idle_add_local_once(move || keep_on_screen());
        });
    }

    {
        let dragging = dragging.clone();
        drag.connect_drag_begin(move |_, _, _| dragging.set(false));
    }
    {
        let win = window.clone();
        let pos = pos.clone();
        let grip = grip.clone();
        let dragging = dragging.clone();
        drag.connect_drag_update(move |gesture, dx, dy| {
            if !dragging.get() {
                // Same threshold as GTK's own window handles; below it a
                // press on a button stays a click.
                if dx.hypot(dy) < 6.0 {
                    return;
                }
                gesture.set_state(gtk4::EventSequenceState::Claimed);
                dragging.set(true);
                let current = pos.get().unwrap_or_else(|| {
                    let (width, _) = island_size(&win);
                    let monitor_width = monitor_size(&win).map_or(width, |m| m.0);
                    island_position::centered(width, monitor_width)
                });
                pos.set(Some(current));
                applied.set(current);
                requested.set(current);
                layer.place(Some(current));
                grip.set_cursor_from_name(Some("grabbing"));
                return;
            }
            let base = applied.get();
            let mut target = IslandPos {
                x: base.x + dx.round() as i32,
                y: base.y + dy.round() as i32,
            };
            if let Some(monitor) = monitor_size(&win) {
                target = island_position::clamp(target, island_size(&win), monitor);
            }
            if target != requested.get() {
                requested.set(target);
                pos.set(Some(target));
                layer.place(Some(target));
            }
        });
    }
    {
        let pos = pos.clone();
        let grip = grip.clone();
        drag.connect_drag_end(move |_, _, _| {
            if !dragging.replace(false) {
                return;
            }
            grip.set_cursor_from_name(Some("grab"));
            if let Some(p) = pos.get() {
                if let Err(err) = island_position::save(p) {
                    eprintln!("[HyperGSR] Could not save island position: {err}");
                }
            }
        });
    }
    bar.add_controller(drag);

    let recenter = GestureClick::new();
    recenter.set_button(gdk4::BUTTON_PRIMARY);
    recenter.connect_pressed(move |_, n_press, _, _| {
        if n_press == 2 {
            pos.set(None);
            layer.place(None);
            island_position::forget();
        }
    });
    grip.add_controller(recenter);

    keep_on_screen
}

/// Every button, before what the rules for single ones say.
const BUTTON_CSS: &str = r#"
.hypergsr button {
    background-image: none;
    box-shadow: none;
    outline: none;
    border-radius: 999px;
    padding: 4px 10px;
    min-height: 24px;
    min-width: 0px;
    font-size: 11px;
    font-weight: 700;
    border: 1px solid rgba(255, 255, 255, 0.08);
    background-color: rgba(255, 255, 255, 0.06);
    color: #e4e4e7;
}
.hypergsr button:hover {
    background-color: rgba(255, 255, 255, 0.12);
    border-color: rgba(255, 255, 255, 0.18);
    color: #ffffff;
}
"#;

fn load_dynamic_island_css() {
    let provider = CssProvider::new();
    provider.load_from_data(
        r#"
        window.hypergsr {
            background-color: transparent;
            background-image: none;
            background: transparent;
            border: none;
            box-shadow: none;
            outline: none;
            color: #f4f4f6;
            font-family: "Inter Variable", "Inter", system-ui, sans-serif;
            font-feature-settings: "cv11", "ss03";
        }

        /* =================================================================
           OBSIDIAN DARK MODE (Default — Screen Studio / Apple Dynamic Island)
           ================================================================= */
        .island-shell {
            background-color: rgba(8, 8, 12, 0.98);
            border: 1px solid rgba(255, 255, 255, 0.14);
            border-radius: 22px;
            padding: 5px 8px;
            margin: 0px;
        }
        .island-shell-rec {
            background-color: rgba(12, 6, 9, 0.98);
            border: 1px solid rgba(244, 63, 94, 0.55);
            border-radius: 22px;
            padding: 5px 8px;
            margin: 0px;
        }

        .island-top-row {
            padding: 0px;
            margin: 0px;
        }

        .brand-pill {
            background-color: rgba(255, 255, 255, 0.055);
            border: 1px solid rgba(255, 255, 255, 0.08);
            border-radius: 999px;
            padding: 4px 10px 4px 8px;
        }

        .island-title {
            font-size: 11.5px;
            font-weight: 800;
            color: #f8fafc;
            letter-spacing: -0.2px;
        }
        .island-timer-rec {
            font-family: "Inter Variable", "Inter", sans-serif;
            font-feature-settings: "tnum", "cv11";
            font-size: 11.5px;
            font-weight: 800;
            color: #fb7185;
        }

        button.lens-pill {
            background-color: rgba(255, 255, 255, 0.05);
            border: 1px solid rgba(255, 255, 255, 0.10);
            color: #d4d4d8;
            font-family: "Inter Variable", "Inter", sans-serif;
            font-feature-settings: "tnum", "cv11";
            font-size: 10.5px;
            font-weight: 700;
            padding: 4px 10px;
        }
        button.lens-pill-zoomed {
            background-color: rgba(16, 185, 129, 0.18);
            border: 1px solid rgba(52, 211, 153, 0.48);
            color: #6ee7b7;
            font-family: "Inter Variable", "Inter", sans-serif;
            font-feature-settings: "tnum", "cv11";
            font-size: 10.5px;
            font-weight: 800;
            padding: 4px 10px;
        }

        button.shutter-rec {
            background-color: #e11d48;
            border: 1px solid rgba(251, 113, 133, 0.55);
            color: #ffffff;
            font-weight: 800;
            padding: 4px 12px;
        }
        button.shutter-rec:hover {
            background-color: #f43f5e;
        }

        button.shutter-stop {
            background-color: rgba(225, 29, 72, 0.24);
            border: 1px solid #fb7185;
            color: #fecdd3;
            font-weight: 800;
            padding: 4px 12px;
        }

        button.theme-pill {
            background-color: rgba(255, 255, 255, 0.06);
            border: 1px solid rgba(255, 255, 255, 0.10);
            padding: 4px 8px;
        }

        button.studio-pill {
            background-color: rgba(255, 255, 255, 0.06);
            border: 1px solid rgba(255, 255, 255, 0.10);
            color: #d4d4d8;
            padding: 4px 10px;
        }
        button.studio-pill-open {
            background-color: rgba(255, 255, 255, 0.13);
            border: 1px solid rgba(255, 255, 255, 0.16);
            color: #ffffff;
            padding: 4px 10px;
        }

        button.close-pill {
            background-color: transparent;
            border: 1px solid transparent;
            color: #71717a;
            padding: 4px 7px;
            font-size: 11px;
        }
        button.close-pill:hover {
            background-color: rgba(244, 63, 94, 0.18);
            color: #fda4af;
        }

        /* Compact Vertical Studio Drawer (matches top bar width — zero dead space) */
        .island-drawer {
            border-top: 1px solid rgba(255, 255, 255, 0.08);
            margin-top: 6px;
            padding: 8px 2px 2px 2px;
        }

        .bento-card {
            background-color: rgba(17, 17, 24, 0.96);
            border: 1px solid rgba(255, 255, 255, 0.08);
            border-radius: 14px;
            padding: 9px 10px;
        }

        .section-cap {
            font-size: 9.5px;
            font-weight: 800;
            letter-spacing: 0.7px;
            color: #94a3b8;
        }

        .coord-badge {
            font-family: "Inter Variable", "Inter", sans-serif;
            font-feature-settings: "tnum", "cv11";
            font-size: 9.5px;
            font-weight: 700;
            color: #34d399;
        }

        .seg-track {
            background-color: rgba(5, 5, 8, 0.90);
            border: 1px solid rgba(255, 255, 255, 0.07);
            border-radius: 10px;
            padding: 2px;
        }
        button.seg-btn {
            background-color: transparent;
            border: 1px solid transparent;
            border-radius: 8px;
            color: #94a3b8;
            font-size: 10.5px;
            font-weight: 700;
            padding: 3px 7px;
            min-height: 20px;
        }
        button.seg-btn:hover {
            color: #f1f5f9;
            background-color: rgba(255, 255, 255, 0.04);
        }
        button.seg-btn-active {
            background-color: rgba(255, 255, 255, 0.13);
            border: 1px solid rgba(255, 255, 255, 0.12);
            border-radius: 8px;
            color: #ffffff;
            font-size: 10.5px;
            font-weight: 800;
            padding: 3px 7px;
            min-height: 20px;
        }

        button.toggle-chip {
            background-color: rgba(255, 255, 255, 0.04);
            border: 1px solid rgba(255, 255, 255, 0.08);
            border-radius: 9px;
            color: #94a3b8;
            font-size: 10.5px;
            font-weight: 700;
            padding: 4px 8px;
        }
        button.toggle-chip-on {
            background-color: rgba(16, 185, 129, 0.14);
            border: 1px solid rgba(52, 211, 153, 0.36);
            border-radius: 9px;
            color: #6ee7b7;
            font-size: 10.5px;
            font-weight: 800;
            padding: 4px 8px;
        }

        button.action-chip {
            background-color: rgba(255, 255, 255, 0.06);
            border: 1px solid rgba(255, 255, 255, 0.10);
            border-radius: 9px;
            color: #e4e4e7;
            font-size: 10.5px;
            font-weight: 700;
            padding: 4px 10px;
        }
        button.action-chip:hover {
            background-color: rgba(255, 255, 255, 0.11);
            color: #ffffff;
        }

        .status-strip {
            border-top: 1px solid rgba(255, 255, 255, 0.07);
            padding-top: 6px;
            margin-top: 2px;
            font-family: "Inter Variable", "Inter", sans-serif;
            font-feature-settings: "tnum", "cv11";
            font-size: 9.5px;
            color: #94a3b8;
        }

        /* =================================================================
           PEARL FROSTED LIGHT MODE (`.theme-light`)
           ================================================================= */
        .theme-light.island-shell {
            background-color: rgba(248, 250, 252, 0.98);
            border: 1px solid rgba(15, 23, 42, 0.14);
            color: #0f172a;
        }
        .theme-light.island-shell-rec {
            background-color: rgba(255, 241, 242, 0.98);
            border: 1px solid rgba(225, 29, 72, 0.45);
            color: #0f172a;
        }
        .theme-light .brand-pill {
            background-color: rgba(15, 23, 42, 0.05);
            border: 1px solid rgba(15, 23, 42, 0.09);
        }
        .theme-light .island-title {
            color: #0f172a;
        }
        .theme-light .island-timer-rec {
            color: #e11d48;
        }
        .theme-light button {
            background-color: rgba(15, 23, 42, 0.05);
            border: 1px solid rgba(15, 23, 42, 0.10);
            color: #1e293b;
        }
        .theme-light button:hover {
            background-color: rgba(15, 23, 42, 0.10);
            color: #0f172a;
        }
        .theme-light button.lens-pill {
            background-color: rgba(15, 23, 42, 0.05);
            border: 1px solid rgba(15, 23, 42, 0.10);
            color: #334155;
        }
        .theme-light button.lens-pill-zoomed {
            background-color: rgba(16, 185, 129, 0.15);
            border: 1px solid rgba(5, 150, 105, 0.40);
            color: #065f46;
        }
        .theme-light button.shutter-rec {
            background-color: #e11d48;
            border: 1px solid #be123c;
            color: #ffffff;
        }
        .theme-light button.shutter-stop {
            background-color: rgba(225, 29, 72, 0.15);
            border: 1px solid #e11d48;
            color: #be123c;
        }
        .theme-light button.studio-pill-open {
            background-color: #ffffff;
            border: 1px solid rgba(15, 23, 42, 0.16);
            color: #0f172a;
        }
        .theme-light .island-drawer {
            border-top: 1px solid rgba(15, 23, 42, 0.08);
        }
        .theme-light .bento-card {
            background-color: #ffffff;
            border: 1px solid rgba(15, 23, 42, 0.09);
        }
        .theme-light .section-cap {
            color: #64748b;
        }
        .theme-light .coord-badge {
            color: #059669;
        }
        .theme-light .seg-track {
            background-color: #e2e8f0;
            border: 1px solid rgba(15, 23, 42, 0.08);
        }
        .theme-light button.seg-btn {
            color: #475569;
        }
        .theme-light button.seg-btn-active {
            background-color: #ffffff;
            color: #0f172a;
        }
        .theme-light button.toggle-chip {
            background-color: #f1f5f9;
            border: 1px solid #cbd5e1;
            color: #64748b;
        }
        .theme-light button.toggle-chip-on {
            background-color: rgba(16, 185, 129, 0.14);
            border: 1px solid rgba(5, 150, 105, 0.38);
            color: #065f46;
        }
        .theme-light button.action-chip {
            background-color: rgba(15, 23, 42, 0.05);
            border: 1px solid rgba(15, 23, 42, 0.12);
            color: #1e293b;
        }
        .theme-light .status-strip {
            border-top: 1px solid rgba(15, 23, 42, 0.08);
            color: #475569;
        }
        "#,
    );
    if let Some(display) = gdk4::Display::default() {
        let buttons = CssProvider::new();
        buttons.load_from_data(BUTTON_CSS);
        gtk4::style_context_add_provider_for_display(
            &display,
            &buttons,
            gtk4::STYLE_PROVIDER_PRIORITY_USER - 1,
        );
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_USER,
        );
        let polish = CssProvider::new();
        polish.load_from_data(ISLAND_POLISH_CSS);
        gtk4::style_context_add_provider_for_display(
            &display,
            &polish,
            gtk4::STYLE_PROVIDER_PRIORITY_USER + 2,
        );
    }
}

/// Finish layer over the base theme: lighter Inter weights, motion, soft
/// top-lit surfaces. No outer shadows: they would widen the island's input
/// area and block clicks on whatever is behind it.
const ISLAND_POLISH_CSS: &str = r#"
.hypergsr button {
    font-size: 12px;
    font-weight: 560;
    letter-spacing: -0.1px;
    min-height: 26px;
    transition: background-color 120ms ease-out, border-color 120ms ease-out, color 120ms ease-out;
}
/* Where the keyboard is, for those who use it. */
.hypergsr button:focus-visible { outline: 2px solid #7dd3fc; outline-offset: 0px; }
.theme-light button:focus-visible { outline-color: #0369a1; }
.hypergsr button image { opacity: 0.92; }
.hypergsr button:disabled { opacity: 0.45; }
button.seg-btn image, button.toggle-chip image { opacity: 0.85; }
button.seg-btn:hover image { opacity: 1; }

.island-shell, .island-shell-rec {
    background-image: linear-gradient(180deg, rgba(255, 255, 255, 0.05), rgba(255, 255, 255, 0) 46px);
    border-color: rgba(255, 255, 255, 0.11);
}
.island-shell-rec { border-color: rgba(244, 63, 94, 0.6); }
.island-title { font-weight: 650; letter-spacing: -0.15px; }
.island-timer-rec { font-weight: 650; letter-spacing: 0.2px; }
.island-countdown { color: #fbbf24; }
.theme-light .island-countdown { color: #b45309; }
button.pause-pill { padding: 4px 8px; }
/* As wide as the logo it replaces, with a larger area to click. */
button.ai-pill {
    min-width: 16px;
    min-height: 16px;
    padding: 3px;
    margin: -4px 0 -4px -8px;
    font-size: 10.5px;
    font-weight: 700;
    background-color: rgba(129, 140, 248, 0.18);
    border: 1px solid rgba(129, 140, 248, 0.55);
    color: #c7d2fe;
}
.theme-light button.ai-pill { background-color: rgba(79, 70, 229, 0.10); color: #3730a3; }
button.pause-pill-on {
    padding: 4px 8px;
    background-color: rgba(251, 191, 36, 0.18);
    border-color: rgba(251, 191, 36, 0.6);
    color: #fde68a;
}
.theme-light button.pause-pill-on {
    background-color: rgba(245, 158, 11, 0.14);
    border-color: rgba(217, 119, 6, 0.55);
    color: #92400e;
}
.section-cap { font-size: 9px; font-weight: 650; letter-spacing: 0.9px; }
.panel-hint { font-weight: 500; }

.bento-card {
    background-image: linear-gradient(180deg, rgba(255, 255, 255, 0.028), rgba(255, 255, 255, 0) 60px);
    border-color: rgba(255, 255, 255, 0.07);
    border-radius: 13px;
}
.seg-track { border-radius: 10px; }
button.seg-btn { font-weight: 560; border-radius: 8px; }
button.seg-btn-active {
    font-weight: 620;
    background-image: linear-gradient(180deg, rgba(255, 255, 255, 0.07), rgba(255, 255, 255, 0));
    border-color: rgba(255, 255, 255, 0.14);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.10);
}
button.shutter-rec {
    font-weight: 620;
    background-image: linear-gradient(180deg, #f43f5e, #e11d48);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.22);
}
button.shutter-rec:hover { background-image: linear-gradient(180deg, #fb5a76, #e8264f); }
button.shutter-stop { font-weight: 620; padding: 4px 10px; }
button.action-chip, button.toggle-chip, button.toggle-chip-on { font-weight: 580; }
button.lens-pill, button.lens-pill-zoomed { font-weight: 600; }
button.close-pill { padding: 4px 6px; }
button.close-pill image { opacity: 0.6; }
button.close-pill:hover image { opacity: 1; }
.status-strip { font-weight: 500; }

/* Legibility: larger type and brighter secondary text on the dark theme. */
button.seg-btn, button.seg-btn-active { font-size: 12px; min-height: 26px; padding: 3px 8px; }
button.seg-btn { color: #c3c9d4; }
button.seg-btn:hover { color: #ffffff; }
button.action-chip, button.toggle-chip, button.toggle-chip-on { font-size: 12px; padding: 5px 10px; }
button.toggle-chip { color: #c3c9d4; }
button.action-chip { color: #e4e4e7; }
button.lens-pill, button.lens-pill-zoomed { font-size: 11.5px; }
.island-title, .island-timer-rec { font-size: 12.5px; }
.section-cap { font-size: 10.5px; color: #aab3c0; }
.panel-hint { font-size: 11.5px; color: #b8bfca; }
.coord-badge { font-size: 11px; }
.status-strip { font-size: 11.5px; color: #b8bfca; }
.bento-card { padding: 11px 12px; }

.theme-light button.seg-btn { color: #3f4b5c; }
.theme-light button.toggle-chip { color: #475569; }
.theme-light button.action-chip { color: #1e293b; }
.theme-light .section-cap { color: #5b6677; }
.theme-light .panel-hint, .theme-light .status-strip { color: #4b5563; }

.theme-light.island-shell, .theme-light.island-shell-rec {
    background-image: linear-gradient(180deg, rgba(255, 255, 255, 0.9), rgba(255, 255, 255, 0) 46px);
    border-color: rgba(15, 23, 42, 0.12);
}
.theme-light.island-shell-rec { border-color: rgba(225, 29, 72, 0.5); }
.theme-light .bento-card {
    background-image: none;
    border-color: rgba(15, 23, 42, 0.08);
}
.theme-light button.seg-btn {
    background-color: transparent;
    border-color: transparent;
}
.theme-light button.seg-btn:hover { background-color: rgba(15, 23, 42, 0.06); }
.theme-light button.seg-btn-active {
    background-image: none;
    border-color: rgba(15, 23, 42, 0.10);
    box-shadow: 0 1px 2px rgba(15, 23, 42, 0.12);
}
"#;

/// An icon from the bundled set (`assets/icons`) in the widget's text
/// color; see `symbolic_icon`.
pub(crate) fn icon(name: &str, size: i32) -> Image {
    crate::symbolic_icon::image(name, size)
}

/// A button showing an icon followed by `label` (or just the icon).
pub(crate) fn icon_button(name: &str, label: &str) -> Button {
    let row = GtkBox::new(Orientation::Horizontal, 6);
    row.set_halign(Align::Center);
    row.append(&icon(name, 15));
    if !label.is_empty() {
        row.append(&Label::new(Some(label)));
    }
    let button = Button::new();
    button.set_child(Some(&row));
    button
}

/// Sets a button's text, keeping the icon of an `icon_button`.
pub(crate) fn set_btn_text(button: &Button, text: &str) {
    let label = button.child().and_then(|row| {
        let mut child = row.first_child();
        while let Some(widget) = child {
            if let Ok(label) = widget.clone().downcast::<Label>() {
                return Some(label);
            }
            child = widget.next_sibling();
        }
        None
    });
    match label {
        Some(label) => label.set_text(text),
        None => button.set_label(text),
    }
}

/// What a screen reader calls `widget`, which shows no words, or too few.
pub(crate) fn set_name(widget: &impl IsA<gtk4::Accessible>, name: &str) {
    // The words on a button would go before it.
    widget.reset_relation(gtk4::AccessibleRelation::LabelledBy);
    widget.update_property(&[gtk4::accessible::Property::Label(name)]);
}

/// Tells a screen reader whether a button that stays pressed is.
pub(crate) fn set_pressed(button: &Button, on: bool) {
    let pressed = if on { gtk4::AccessibleTristate::True } else { gtk4::AccessibleTristate::False };
    button.update_state(&[gtk4::accessible::State::Pressed(pressed)]);
}

/// Names a button that shows only an icon, and says more when pointed at.
fn explain(button: &Button, name: &str, tip: &str) {
    set_name(button, name);
    button.set_tooltip_text(Some(tip));
}

/// The newest saved recording in `dir`.
pub(crate) fn latest_recording(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            name.starts_with("HyperGSR_") && name.ends_with(".mp4") && !name.ends_with(".capture.mp4")
        })
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}

/// Renders `widget` (inside `window`) to a PNG, for screenshots in tests
/// and documentation.
pub(crate) fn save_widget_png(widget: &impl IsA<gtk4::Widget>, window: &impl IsA<gtk4::Native>, path: &str) {
    let paintable = gtk4::WidgetPaintable::new(Some(widget));
    let w = widget.width().max(1);
    let h = widget.height().max(1);
    // As sharp as on the screen it is on.
    let scale = widget.scale_factor() as f32;
    let snap = gtk4::Snapshot::new();
    snap.scale(scale, scale);
    gdk4::prelude::PaintableExt::snapshot(&paintable, &snap, w as f64, h as f64);
    if let Some(node) = snap.to_node() {
        if let Some(renderer) = gtk4::prelude::NativeExt::renderer(window) {
            let rect = gtk4::graphene::Rect::new(0.0, 0.0, w as f32 * scale, h as f32 * scale);
            let tex = gtk4::prelude::GskRendererExt::render_texture(&renderer, &node, Some(&rect));
            let _ = gdk4::prelude::TextureExt::save_to_png(&tex, path);
        }
    }
}

/// Shows Pause, or Continue while paused.
fn sync_pause_button(button: &Button, image: &Image, paused: bool) {
    let shortcut = crate::shortcuts::PAUSE_LABEL;
    if paused {
        crate::symbolic_icon::set(image, "play");
        explain(button, "Continue recording", &format!("Continue recording ({shortcut})"));
        button.remove_css_class("pause-pill");
        button.add_css_class("pause-pill-on");
    } else {
        crate::symbolic_icon::set(image, "pause");
        explain(button, "Pause", &format!("Pause ({shortcut}); the pause is cut from the video"));
        button.remove_css_class("pause-pill-on");
        button.add_css_class("pause-pill");
    }
}

pub(crate) fn set_active_segment(buttons: &[Button], active_idx: usize) {
    for (idx, btn) in buttons.iter().enumerate() {
        let on = idx == active_idx;
        let (old, new) = if on { ("seg-btn", "seg-btn-active") } else { ("seg-btn-active", "seg-btn") };
        btn.remove_css_class(old);
        btn.add_css_class(new);
        set_pressed(btn, on);
    }
}

pub(crate) fn draw_rounded_rect(cr: &gtk4::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w * 0.5).min(h * 0.5);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, std::f64::consts::FRAC_PI_2);
    cr.arc(x + r, y + h - r, r, std::f64::consts::FRAC_PI_2, std::f64::consts::PI);
    cr.arc(
        x + r,
        y + r,
        r,
        std::f64::consts::PI,
        3.0 * std::f64::consts::FRAC_PI_2,
    );
    cr.close_path();
}

/// Width of the small wave next to the logo, and the gap after it.
const WAVE_WIDTH: i32 = 22;
const BRAND_GAP: i32 = 5;
/// Height of a second line in the drawer's footer.
const FOOTER_LINE: i32 = 16;

/// The small wave next to the logo: the microphone, while one is recorded.
#[derive(Clone, Copy, Default, PartialEq)]
struct Wave {
    tone: WaveTone,
    /// How loud it was at the last looks, from 0 to `LOUDEST`, the latest last.
    loud: [u8; 4],
}

#[derive(Clone, Copy, Default, PartialEq)]
enum WaveTone {
    #[default]
    Idle,
    Live,
    Zoomed,
}

impl Wave {
    const LOUDEST: f32 = 12.0;

    fn draw(self, cr: &gtk4::cairo::Context, h: f64) {
        let (r, g, b) = match self.tone {
            WaveTone::Idle => (0.62, 0.65, 0.72),
            WaveTone::Live => (0.95, 0.24, 0.38),
            WaveTone::Zoomed => (0.08, 0.75, 0.52),
        };
        cr.set_source_rgb(r, g, b);
        for (i, loud) in self.loud.into_iter().enumerate() {
            let bar = (h * (0.30 + 0.70 * f64::from(loud) / f64::from(Self::LOUDEST))).clamp(3.0, h - 2.0);
            draw_rounded_rect(cr, 1.5 + i as f64 * 5.0, (h - bar) * 0.5, 2.8, bar, 1.4);
            cr.fill().ok();
        }
    }
}

/// What the camera page draws of the zoom.
#[derive(Clone, Default)]
struct Viewfinder {
    viewport: CameraViewport,
    cursor: (f32, f32),
    ripples: Vec<ClickRipple>,
    now_ms: u64,
    /// The latest zoom levels, oldest first.
    zooms: VecDeque<f32>,
}

impl Viewfinder {
    const ZOOMS: usize = 72;

    /// Takes over the state's view. False when it looks as before, to a
    /// quarter of a pixel.
    fn update(&mut self, g: &StudioState) -> bool {
        let looks = |v: &CameraViewport, (x, y): (f32, f32)| {
            [v.uv_min_x, v.uv_min_y, v.uv_w, v.uv_h, x, y].map(|n| (n * 1600.0).round() as i32)
        };
        let before = looks(&self.viewport, self.cursor);
        self.viewport = g.last_viewport;
        self.cursor = (g.last_cursor.smooth_x, g.last_cursor.smooth_y);
        self.now_ms = g.now_ms();
        let rippled = !self.ripples.is_empty();
        self.ripples = g.cursor_tracker.active_ripples().to_vec();
        if self.zooms.len() >= Self::ZOOMS {
            self.zooms.pop_front();
        }
        self.zooms.push_back(self.viewport.zoom);
        // A curve that is not flat moves on.
        let flat = self.zooms.iter().all(|z| (z - self.viewport.zoom).abs() < 0.005);
        !flat || rippled || !self.ripples.is_empty() || looks(&self.viewport, self.cursor) != before
    }
}

/// Changes the zoom by hand, towards a spot on the screen, and says what it did.
type ZoomChange = fn(&mut StudioState, f32, f32) -> String;

fn toggle_zoom_lock(g: &mut StudioState, x: f32, y: f32) -> String {
    let depth = g.zoom_cfg.target_zoom;
    if g.zoom_engine.toggle_manual_lock(x, y, depth) {
        format!("The zoom stays at {depth:.1}× until you unlock it")
    } else {
        "The zoom is free again".to_string()
    }
}

fn release_zoom(g: &mut StudioState, _x: f32, _y: f32) -> String {
    g.zoom_engine.release_manual_lock();
    "Back to the whole screen".to_string()
}

fn wheel_zoom(g: &mut StudioState, x: f32, y: f32, step: f32) -> String {
    format!("The zoom stays at {:.1}×", g.zoom_engine.adjust_manual_zoom_wheel(x, y, step))
}

/// How often the bar looks around: at 60 Hz while the cursor steers a zoom
/// that is recorded or shown,
const FOLLOW: Duration = Duration::from_millis(16);
/// while something else is under way (saving, instant replay, the
/// teleprompter),
const PROGRESS: Duration = Duration::from_millis(100);
/// and otherwise only to see whether an AI agent came or changed something.
const REST: Duration = Duration::from_millis(500);

/// Counts the threads that quitting has to wait for.
#[derive(Clone, Default)]
struct AtWork(Arc<AtomicUsize>);

struct Working(Arc<AtomicUsize>);

impl AtWork {
    /// Until the result is dropped, by a panic too.
    fn begin(&self) -> Working {
        self.0.fetch_add(1, Ordering::Relaxed);
        Working(self.0.clone())
    }

    fn any(&self) -> bool {
        self.0.load(Ordering::Relaxed) > 0
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The bar's status text, and the drawer's footer with room for more.
#[derive(Clone)]
struct Status {
    bar: Label,
    footer: Label,
}

impl Status {
    /// Tells what happened where people look: the start of it in the bar, all
    /// of it when they point there, and in the drawer.
    fn tell(&self, text: &str) {
        self.bar.set_text(&shortened(text, 44));
        self.bar.set_tooltip_text(Some(text));
        self.footer.set_text(text);
    }

    /// A word in the bar, and the rest in the drawer.
    fn set(&self, short: &str, long: &str) {
        self.bar.set_text(short);
        self.bar.set_tooltip_text(None);
        self.footer.set_text(long);
    }
}

/// At most `max` characters of `text`. (A label that ellipsizes by itself
/// shrinks to "…" in a window as small as its contents.)
fn shortened(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let start: String = text.chars().take(max - 1).collect();
    format!("{}…", start.trim_end())
}

fn set_text(label: &Label, text: &str) {
    if label.text() != text {
        label.set_text(text);
    }
}

/// The width `label` takes for `text`. Lets go of the width it was given.
fn width_of(label: &Label, text: &str) -> i32 {
    let shown = label.text();
    label.set_width_request(-1);
    label.set_text(text);
    let width = label.measure(Orientation::Horizontal, -1).1;
    label.set_text(&shown);
    width
}

/// How many whole steps a wheel has turned now, with what `rest` had left. The
/// other way it starts from nothing.
fn whole_steps(rest: &Cell<f64>, turned: f64) -> u32 {
    let sum = if rest.get() * turned < 0.0 { turned } else { rest.get() + turned };
    rest.set(sum.fract());
    sum.abs() as u32
}

/// Shows on the Studio button whether the drawer is open.
fn mark_open(button: &Button, open: bool) {
    button.set_label(if open { "Studio ▴" } else { "Studio ▾" });
    set_name(button, "Studio");
    button.update_state(&[gtk4::accessible::State::Expanded(Some(open))]);
    let (old, new) = if open { ("studio-pill", "studio-pill-open") } else { ("studio-pill-open", "studio-pill") };
    button.remove_css_class(old);
    button.add_css_class(new);
}

/// Shows on its button which look the island has.
fn show_look(button: &Button, image: &Image, light: bool) {
    image.set_from_file(Some(asset_path(if light { "icon-sun.svg" } else { "icon-theme.svg" })));
    let tip = if light { "Switch to the dark look" } else { "Switch to the light look" };
    explain(button, tip, tip);
}

/// The video made last: since the start, or else the newest in the folder.
fn latest_video(state: &SharedStudioState) -> Option<PathBuf> {
    let (last, dir) = {
        let g = state.lock();
        (g.last_saved_file.as_ref().map(PathBuf::from), g.videos_dir.clone())
    };
    last.filter(|p| p.is_file()).or_else(|| latest_recording(&dir))
}

/// The one that was written last.
fn newest(videos: [Option<PathBuf>; 2]) -> Option<PathBuf> {
    videos.into_iter().flatten().max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}

/// Opens a file or folder in the app the desktop has for it. `label` tells
/// when there is none.
pub(crate) fn open_outside(path: PathBuf, label: &Label) {
    let (tell, failed) = tokio::sync::oneshot::channel();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    std::thread::spawn(move || {
        let start = Instant::now();
        let opened = crate::as_the_user("xdg-open").arg(path).status().is_ok_and(|s| s.success());
        // On some desktops it runs for as long as that app.
        let _ = tell.send(!opened && start.elapsed() < Duration::from_secs(5));
    });
    let label = label.clone();
    glib::spawn_future_local(async move {
        if failed.await == Ok(true) {
            label.set_text(&format!("No app on this computer could open {name}"));
        }
    });
}

fn build_dynamic_island(app: &Application, state: SharedStudioState) {
    // The bar can come back while an editor keeps the app running. What the
    // app was started for was done by the first one.
    thread_local! { static BUILT: Cell<bool> = const { Cell::new(false) }; }
    let first = !BUILT.replace(true);
    load_dynamic_island_css();
    if let (Some(display), Some(dir)) = (gdk4::Display::default(), crate::bundled::symbolic_icon_dir()) {
        gtk4::IconTheme::for_display(&display).add_search_path(dir);
    }

    // For one run, these go before the look that was chosen.
    let light = std::env::var("HYPERGSR_THEME").as_deref() == Ok("light")
        || std::env::var("HYPERGSR_LIGHT_THEME").as_deref() == Ok("1")
        || state.lock().settings.light_theme;
    let is_light_mode = Arc::new(AtomicBool::new(light));
    let start_expanded = std::env::var("HYPERGSR_EXPANDED").as_deref() == Ok("1");

    let ticker = Rc::new(Ticker::default());

    let window = ApplicationWindow::builder()
        .application(app)
        .title(ISLAND_WINDOW_TITLE)
        .default_width(1)
        .default_height(1)
        .decorated(false)
        .resizable(false)
        .build();

    let layer_shell = init_wayland_layer_shell(&window);
    if layer_shell.is_none() {
        crate::x11_above::keep_above(&window);
    }

    let shell_box = GtkBox::new(Orientation::Vertical, 0);
    shell_box.add_css_class("island-shell");
    shell_box.set_halign(Align::Center);
    if is_light_mode.load(Ordering::Relaxed) {
        shell_box.add_css_class("theme-light");
    }

    // =========================================================================
    // COMPACT DYNAMIC ISLAND BAR (Tight ~360px Pill — Zero Empty Dead Space)
    // =========================================================================
    let top_row = GtkBox::new(Orientation::Horizontal, 5);
    top_row.add_css_class("island-top-row");
    top_row.set_valign(Align::Center);

    // 1. Left Brand & Waveform Pill
    let brand_box = GtkBox::new(Orientation::Horizontal, BRAND_GAP);
    brand_box.add_css_class("brand-pill");
    brand_box.set_valign(Align::Center);

    let logo_img = Image::from_file(asset_path("hypergsr-logo.svg"));
    logo_img.set_pixel_size(16);

    let wave_indicator = DrawingArea::new();
    wave_indicator.set_content_width(WAVE_WIDTH);
    wave_indicator.set_content_height(13);
    let wave = Rc::new(Cell::new(Wave::default()));
    {
        let wave = wave.clone();
        wave_indicator.set_draw_func(move |_, cr, _, h| wave.get().draw(cr, f64::from(h)));
    }

    let status_lbl = Label::new(Some("HyperGSR"));
    status_lbl.add_css_class("island-title");
    status_lbl.set_xalign(0.0);

    // Shown while an AI agent is at work. Agents come and go by themselves, so
    // it takes the logo's place: no other button may move under the pointer.
    let ai_btn = Button::with_label("AI");
    ai_btn.add_css_class("ai-pill");
    ai_btn.set_cursor_from_name(Some("default"));
    ai_btn.set_visible(false);

    brand_box.append(&logo_img);
    brand_box.append(&ai_btn);
    brand_box.append(&wave_indicator);
    brand_box.append(&status_lbl);

    // 2. Zoom pill (click: hold the zoom, scroll: closer or wider, right click: the whole screen)
    let zoom_pill_btn = Button::new();
    zoom_pill_btn.add_css_class("lens-pill");
    let zoom_pill_box = GtkBox::new(Orientation::Horizontal, 4);
    let zoom_icon = Image::from_file(asset_path("icon-autozoom.svg"));
    zoom_icon.set_pixel_size(12);
    let zoom_pill_lbl = Label::new(None);
    zoom_pill_box.append(&zoom_icon);
    zoom_pill_box.append(&zoom_pill_lbl);
    zoom_pill_btn.set_child(Some(&zoom_pill_box));

    // Flexible spacer so when expanded, left and right controls stay flush with the edges
    let top_spacer = GtkBox::new(Orientation::Horizontal, 0);
    top_spacer.set_hexpand(true);

    // 3. Shutter Record / Stop Button
    let rec_btn = Button::new();
    rec_btn.add_css_class("shutter-rec");
    let rec_btn_box = GtkBox::new(Orientation::Horizontal, 5);
    let rec_icon = Image::from_file(asset_path("icon-record.svg"));
    rec_icon.set_pixel_size(12);
    let rec_btn_lbl = Label::new(Some("Record"));
    rec_btn_box.append(&rec_icon);
    rec_btn_box.append(&rec_btn_lbl);
    rec_btn.set_child(Some(&rec_btn_box));

    // Shown while a recording is paused because its screen share broke.
    let resume_btn = Button::with_label("Resume");
    resume_btn.add_css_class("shutter-rec");
    resume_btn.set_visible(false);

    // Pauses the running recording; the paused time is cut from the video.
    let pause_btn = Button::new();
    let pause_icon = icon("pause", 14);
    pause_btn.set_child(Some(&pause_icon));
    sync_pause_button(&pause_btn, &pause_icon, false);
    pause_btn.set_visible(false);

    // Says the line again: the last try is cut from the video.
    let retake_btn = icon_button("retake", "");
    retake_btn.add_css_class("pause-pill");
    explain(
        &retake_btn,
        "Say the line again",
        &format!(
            "Say the line again ({}): the last try is cut from the video. Or just say \"retake\" while the \
             teleprompter or an AI agent follows along",
            crate::shortcuts::RETAKE_LABEL
        ),
    );
    retake_btn.set_visible(false);

    // Camera layouts, while a recording has a camera.
    let (scene_track, scene_btns) = {
        let st = state.clone();
        crate::studio_panel::segments(&CameraLayout::ALL.map(CameraLayout::label), 0, move |i| {
            st.lock().set_scene(CameraLayout::ALL[i]);
        })
    };
    set_name(&scene_track, "Camera layout");
    scene_track.set_visible(false);
    scene_track.set_tooltip_text(Some(&format!(
        "What the video shows from now on; {} fills it with your camera and back",
        crate::shortcuts::CAMERA_LABEL
    )));

    // Instant replay: starts the buffer, then saves clips of the last seconds.
    let replay_btn = icon_button("replay", "");
    replay_btn.add_css_class("theme-pill");
    explain(
        &replay_btn,
        "Start instant replay",
        "Start instant replay: keeps the last seconds so you can save them as a clip",
    );
    replay_btn.set_visible(state.lock().settings.replay_sec > 0);
    let clip_btn = icon_button("replay", "Save clip");
    clip_btn.add_css_class("shutter-rec");
    clip_btn.set_visible(false);
    let replay_stop_btn = Button::new();
    let replay_stop_icon = Image::from_file(asset_path("icon-stop.svg"));
    replay_stop_icon.set_pixel_size(12);
    replay_stop_btn.set_child(Some(&replay_stop_icon));
    replay_stop_btn.add_css_class("shutter-stop");
    explain(&replay_stop_btn, "Stop instant replay", "Stop instant replay");
    replay_stop_btn.set_visible(false);

    // Opens the editor on the latest recording.
    let edit_btn = icon_button("trim", "");
    edit_btn.add_css_class("theme-pill");
    explain(
        &edit_btn,
        "Edit the latest recording",
        "Trim the latest recording, or export it vertical, square, WebM, or GIF",
    );
    let can_edit = Rc::new(Cell::new(latest_recording(&state.lock().videos_dir).is_some()));
    edit_btn.set_visible(can_edit.get());

    // 4. The dark or the light look
    let theme_btn = Button::new();
    theme_btn.add_css_class("theme-pill");
    let theme_icon = Image::new();
    theme_icon.set_pixel_size(13);
    theme_btn.set_child(Some(&theme_icon));
    show_look(&theme_btn, &theme_icon, light);

    // 5. Compact Studio Drawer Toggle Pill
    let expand_btn = Button::new();
    mark_open(&expand_btn, start_expanded);
    expand_btn.set_tooltip_text(Some("Choose what to record, and how the video looks"));

    // 6. Quit Button
    let close_btn = icon_button("close", "");
    close_btn.add_css_class("close-pill");
    explain(&close_btn, "Quit", "Quit HyperGSR");

    top_row.append(&brand_box);
    top_row.append(&zoom_pill_btn);
    top_row.append(&top_spacer);
    top_row.append(&scene_track);
    top_row.append(&retake_btn);
    top_row.append(&resume_btn);
    top_row.append(&pause_btn);
    top_row.append(&rec_btn);
    top_row.append(&replay_btn);
    top_row.append(&clip_btn);
    top_row.append(&replay_stop_btn);
    top_row.append(&edit_btn);
    top_row.append(&theme_btn);
    top_row.append(&expand_btn);
    top_row.append(&close_btn);

    if layer_shell.is_some() {
        shell_box.append(&top_row);
    } else {
        let handle = gtk4::WindowHandle::new();
        handle.set_child(Some(&top_row));
        shell_box.append(&handle);
    }

    // =========================================================================
    // COMPACT VERTICAL STUDIO POPOVER (Exact same ~372px width as Top Bar!)
    // Uses `set_visible(false)` when collapsed so GTK4 shrinks width to the pill!
    // =========================================================================
    let drawer_box = GtkBox::new(Orientation::Vertical, 7);
    drawer_box.add_css_class("island-drawer");
    drawer_box.set_size_request(404, -1);
    drawer_box.set_visible(start_expanded);

    // -------------------------------------------------------------------------
    // CARD 1: Live 16:9 Cursor Camera Viewfinder & Spring Curve
    // -------------------------------------------------------------------------
    let vis_card = GtkBox::new(Orientation::Vertical, 6);
    vis_card.add_css_class("bento-card");

    let vis_hdr = GtkBox::new(Orientation::Horizontal, 6);
    let gpu_icon = Image::from_file(asset_path("icon-gpu.svg"));
    gpu_icon.set_pixel_size(12);
    let vis_title = Label::new(Some("LIVE ZOOM PREVIEW"));
    vis_title.add_css_class("section-cap");
    vis_title.set_hexpand(true);
    vis_title.set_halign(Align::Start);

    let zoom_lbl = Label::new(Some("1.00×"));
    zoom_lbl.add_css_class("coord-badge");

    vis_hdr.append(&gpu_icon);
    vis_hdr.append(&vis_title);
    vis_hdr.append(&zoom_lbl);
    vis_card.append(&vis_hdr);

    let radar_area = DrawingArea::new();
    radar_area.set_content_width(382);
    radar_area.set_content_height(126);

    let view = Rc::new(RefCell::new(Viewfinder {
        zooms: VecDeque::from(vec![1.0; Viewfinder::ZOOMS]),
        ..Viewfinder::default()
    }));

    let motion_ctrl = EventControllerMotion::new();
    {
        let st = state.clone();
        let area_ref = radar_area.clone();
        motion_ctrl.connect_motion(move |_, x, y| {
            let w = area_ref.width().max(1) as f32;
            let h = area_ref.height().max(1) as f32;
            if let Some(mut g) = st.try_lock() {
                g.set_interactive_cursor(x as f32 / w, y as f32 / h, false, false);
            }
        });
    }
    radar_area.add_controller(motion_ctrl);

    let click_ctrl = GestureClick::new();
    click_ctrl.set_button(0);
    {
        let st = state.clone();
        let area_ref = radar_area.clone();
        click_ctrl.connect_pressed(move |gesture, _n, x, y| {
            let w = area_ref.width().max(1) as f32;
            let h = area_ref.height().max(1) as f32;
            let btn = gesture.current_button();
            if let Some(mut g) = st.try_lock() {
                g.set_interactive_cursor(x as f32 / w, y as f32 / h, btn == 1, btn == 3);
            }
        });
    }
    radar_area.add_controller(click_ctrl);

    {
        let view = view.clone();
        let light_flag = is_light_mode.clone();
        radar_area.set_draw_func(move |_area, cr, width, height| {
            let view = view.borrow();
            let w = width as f64;
            let h = height as f64;
            let screen_h = h - 28.0;
            let light = light_flag.load(Ordering::Relaxed);
            let vp = view.viewport;

            // 1. Rounded 16:9 Screen Canvas
            draw_rounded_rect(cr, 0.0, 0.0, w, screen_h, 9.0);
            if light {
                cr.set_source_rgb(0.94, 0.96, 0.985);
            } else {
                cr.set_source_rgb(0.035, 0.038, 0.055);
            }
            cr.fill().ok();

            // Window silhouettes
            if light {
                cr.set_source_rgba(0.06, 0.09, 0.16, 0.06);
            } else {
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.035);
            }
            draw_rounded_rect(cr, w * 0.07, screen_h * 0.14, w * 0.46, screen_h * 0.68, 4.0);
            cr.fill().ok();
            draw_rounded_rect(cr, w * 0.57, screen_h * 0.18, w * 0.36, screen_h * 0.60, 4.0);
            cr.fill().ok();

            // Rule-of-thirds grid
            if light {
                cr.set_source_rgba(0.06, 0.09, 0.16, 0.06);
            } else {
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.04);
            }
            cr.set_line_width(1.0);
            for i in 1..=2 {
                let gx = w * (i as f64 / 3.0);
                let gy = screen_h * (i as f64 / 3.0);
                cr.move_to(gx, 3.0);
                cr.line_to(gx, screen_h - 3.0);
                cr.move_to(3.0, gy);
                cr.line_to(w - 3.0, gy);
            }
            cr.stroke().ok();

            // 2. Virtual Auto-Zoom Camera Crop Box
            let vx = (vp.uv_min_x as f64 * w).clamp(1.0, w - 6.0);
            let vy = (vp.uv_min_y as f64 * screen_h).clamp(1.0, screen_h - 6.0);
            let vw = (vp.uv_w as f64 * w).clamp(8.0, w - vx - 1.0);
            let vh = (vp.uv_h as f64 * screen_h).clamp(8.0, screen_h - vy - 1.0);

            if vp.zoom > 1.06 {
                cr.set_source_rgba(0.06, 0.72, 0.50, if light { 0.16 } else { 0.14 });
                draw_rounded_rect(cr, vx, vy, vw, vh, 5.0);
                cr.fill().ok();

                cr.set_source_rgba(0.06, 0.76, 0.54, 0.95);
                cr.set_line_width(1.6);
                draw_rounded_rect(cr, vx, vy, vw, vh, 5.0);
                cr.stroke().ok();
            } else {
                cr.set_source_rgba(0.58, 0.62, 0.70, 0.5);
                cr.set_line_width(1.1);
                draw_rounded_rect(cr, vx + 1.0, vy + 1.0, vw - 2.0, vh - 2.0, 7.0);
                cr.stroke().ok();
            }

            // 3. Click Ripples
            for ripple in &view.ripples {
                let p = ((view.now_ms.saturating_sub(ripple.start_ms)) as f64 / 650.0).clamp(0.0, 1.0);
                let rx = ripple.x as f64 * w;
                let ry = ripple.y as f64 * screen_h;
                cr.set_source_rgba(0.06, 0.76, 0.54, (1.0 - p) * 0.9);
                cr.set_line_width(1.8);
                cr.arc(rx, ry, 3.0 + p * 16.0, 0.0, std::f64::consts::TAU);
                cr.stroke().ok();
            }

            // 4. Live Hardware Cursor Dot & Focus Halo
            let cx = (view.cursor.0 as f64 * w).clamp(4.0, w - 4.0);
            let cy = (view.cursor.1 as f64 * screen_h).clamp(4.0, screen_h - 4.0);

            cr.set_source_rgba(0.06, 0.76, 0.54, 0.30);
            cr.arc(cx, cy, 8.0, 0.0, std::f64::consts::TAU);
            cr.fill().ok();

            if light {
                cr.set_source_rgba(0.06, 0.09, 0.16, 0.95);
            } else {
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.98);
            }
            cr.arc(cx, cy, 3.4, 0.0, std::f64::consts::TAU);
            cr.fill().ok();

            // 5. Bottom Spring Zoom Curve Strip
            let strip_y = screen_h + 4.0;
            let strip_h = h - strip_y;
            draw_rounded_rect(cr, 0.0, strip_y, w, strip_h, 6.0);
            if light {
                cr.set_source_rgb(0.91, 0.94, 0.97);
            } else {
                cr.set_source_rgb(0.045, 0.048, 0.07);
            }
            cr.fill().ok();

            let hist = &view.zooms;
            if hist.len() >= 2 {
                cr.set_source_rgba(0.98, 0.75, 0.14, 0.95);
                cr.set_line_width(1.6);
                for (idx, &z_val) in hist.iter().enumerate() {
                    let px = (idx as f64 / (hist.len() - 1).max(1) as f64) * (w - 8.0) + 4.0;
                    let norm_z = ((z_val as f64 - 1.0) / 1.65).clamp(0.0, 1.0);
                    let py = strip_y + strip_h - 3.5 - norm_z * (strip_h - 7.0);
                    if idx == 0 {
                        cr.move_to(px, py);
                    } else {
                        cr.line_to(px, py);
                    }
                }
                cr.stroke().ok();
            }
        });
    }
    vis_card.append(&radar_area);

    let footer_lbl = Label::new(Some(&format!(
        "Ready · recordings go to {}",
        crate::studio_panel::display_dir(&state.lock().settings.recordings_dir())
    )));
    footer_lbl.set_hexpand(true);
    // Long folder names and messages wrap instead of widening the island.
    footer_lbl.set_wrap(true);
    footer_lbl.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    footer_lbl.set_lines(2);
    footer_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    footer_lbl.set_max_width_chars(34);
    footer_lbl.set_xalign(0.0);

    let vis_btn_row = GtkBox::new(Orientation::Horizontal, 6);
    let test_zoom_btn = icon_button("lock", "Lock zoom");
    test_zoom_btn.add_css_class("action-chip");
    test_zoom_btn.set_hexpand(true);
    test_zoom_btn.set_tooltip_text(Some("Zooms in at the pointer and stays there until you unlock it"));
    let pulse_zoom_btn = icon_button("play", "Try it");
    pulse_zoom_btn.set_tooltip_text(Some("Shows how a click zooms in"));
    let reset_zoom_btn = icon_button("wide", "Zoom out");
    reset_zoom_btn.set_tooltip_text(Some("Shows the whole screen again"));
    let zoom_by_hand: Rc<dyn Fn(ZoomChange)> = {
        let (st, footer, ticker) = (state.clone(), footer_lbl.clone(), ticker.clone());
        Rc::new(move |change| {
            let mut g = st.lock();
            let (x, y) = (g.last_cursor.smooth_x.clamp(0.18, 0.82), g.last_cursor.smooth_y.clamp(0.18, 0.82));
            let said = change(&mut g, x, y);
            drop(g);
            footer.set_text(&said);
            ticker.wake();
        })
    };
    let pulse: ZoomChange = |g, x, y| {
        let (now, depth, cfg) = (g.now_ms(), g.zoom_cfg.target_zoom, g.cursor_cfg.clone());
        g.cursor_tracker.update(now, x, y, true, false, &cfg);
        g.zoom_engine.trigger_manual_zoom(x, y, depth, now, 1650);
        format!("This is how a click zooms to {depth:.1}×")
    };
    for (button, change) in [
        (&zoom_pill_btn, toggle_zoom_lock as ZoomChange),
        (&test_zoom_btn, toggle_zoom_lock),
        (&pulse_zoom_btn, pulse),
        (&reset_zoom_btn, release_zoom),
    ] {
        let zoom_by_hand = zoom_by_hand.clone();
        button.connect_clicked(move |_| zoom_by_hand(change));
    }
    {
        let right_click = GestureClick::new();
        right_click.set_button(3);
        let by_hand = zoom_by_hand.clone();
        right_click.connect_pressed(move |_, _, _, _| by_hand(release_zoom));
        zoom_pill_btn.add_controller(right_click);
        let wheel = EventControllerScroll::new(EventControllerScrollFlags::VERTICAL);
        let (by_hand, turned) = (zoom_by_hand.clone(), Cell::new(0.0));
        wheel.connect_scroll(move |wheel, _, dy| {
            // Two fingers move it pixel by pixel.
            let step = if wheel.unit() == gdk4::ScrollUnit::Surface { 30.0 } else { 1.0 };
            for _ in 0..whole_steps(&turned, dy / step) {
                by_hand(if dy < 0.0 {
                    |g, x, y| wheel_zoom(g, x, y, 0.2)
                } else {
                    |g, x, y| wheel_zoom(g, x, y, -0.2)
                });
            }
            glib::Propagation::Stop
        });
        zoom_pill_btn.add_controller(wheel);
    }
    vis_btn_row.append(&test_zoom_btn);
    vis_btn_row.append(&pulse_zoom_btn);
    vis_btn_row.append(&reset_zoom_btn);
    vis_card.append(&vis_btn_row);

    // The drawer is split into tabs so each page fits on screen; the page
    // area still scrolls on screens too short for the tallest one.
    let drawer_stack = gtk4::Stack::builder()
        .vhomogeneous(false)
        .transition_type(gtk4::StackTransitionType::Crossfade)
        .transition_duration(120)
        .build();
    let drawer_scroll = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vscrollbar_policy(gtk4::PolicyType::Automatic)
        .child(&drawer_stack)
        .build();
    // Sizes the page area to the visible page, capped to the screen. GTK's
    // natural-height propagation does not work inside a layer surface, so
    // the height is set explicitly.
    let fit_drawer: Rc<dyn Fn()> = {
        let stack = drawer_stack.clone();
        let scroll = drawer_scroll.clone();
        let (win, shell) = (window.clone(), shell_box.clone());
        Rc::new(move || {
            // Measure the page being shown, not the stack: mid-transition the
            // stack still reports the previous page's size.
            let Some(page) = stack.visible_child() else { return };
            let width = if stack.width() > 0 { stack.width() } else { -1 };
            let (_, natural, _, _) = page.measure(Orientation::Vertical, width);
            // The bar, the tabs, and the footer, which may grow by a line, with
            // the same gap below the island as above it.
            let around = shell.measure(Orientation::Vertical, -1).1 - scroll.measure(Orientation::Vertical, -1).1;
            let available = screen_height(&win) - around - FOOTER_LINE - 2 * DEFAULT_TOP_MARGIN;
            let height = natural.min(available).max(120);
            // GTK refuses a minimum above the current maximum (and the
            // reverse), so widen the range before narrowing it to `height`.
            scroll.set_min_content_height(-1);
            scroll.set_max_content_height(height);
            scroll.set_min_content_height(height);
            // Let the surface shrink when a shorter page is shown.
            win.set_default_size(1, 1);
        })
    };
    let tab_track = GtkBox::new(Orientation::Horizontal, 3);
    tab_track.add_css_class("seg-track");
    let tabs: Vec<(Button, &str)> = [("record", "Record", "record"), ("zoom", "Zoom", "camera")]
        .into_iter()
        .map(|(icon_name, label, name)| {
            let b = icon_button(icon_name, label);
            b.set_hexpand(true);
            tab_track.append(&b);
            (b, name)
        })
        .collect();
    let tab_btns: Vec<Button> = tabs.iter().map(|(b, _)| b.clone()).collect();
    set_active_segment(&tab_btns, 0);
    for (idx, (btn, name)) in tabs.iter().enumerate() {
        let stack = drawer_stack.clone();
        let all = tab_btns.clone();
        let fit = fit_drawer.clone();
        let name = name.to_string();
        btn.connect_clicked(move |_| {
            stack.set_visible_child_name(&name);
            set_active_segment(&all, idx);
            fit();
        });
    }
    drawer_box.append(&tab_track);
    drawer_box.append(&drawer_scroll);

    drawer_stack.add_named(&crate::studio_panel::build(&state, &footer_lbl), Some("record"));
    let camera_page = GtkBox::new(Orientation::Vertical, 7);
    camera_page.append(&vis_card);
    drawer_stack.add_named(&camera_page, Some("camera"));

    let zoom_panel = {
        let ticker = ticker.clone();
        Rc::new(crate::zoom_panel::build(&state, &footer_lbl, &window, &vis_btn_row, move || ticker.wake()))
    };
    camera_page.append(&zoom_panel.card);

    {
        let (st, shell, area) = (state.clone(), shell_box.clone(), radar_area.clone());
        let (image, light_flag) = (theme_icon.clone(), is_light_mode.clone());
        theme_btn.connect_clicked(move |btn| {
            let light = !light_flag.load(Ordering::Relaxed);
            light_flag.store(light, Ordering::Relaxed);
            crate::studio_panel::update(&st, |s| s.light_theme = light);
            if light {
                shell.add_css_class("theme-light");
            } else {
                shell.remove_css_class("theme-light");
            }
            show_look(btn, &image, light);
            area.queue_draw();
        });
    }

    // Bottom Status & Quick Open Bar
    let footer_row = GtkBox::new(Orientation::Horizontal, 6);
    footer_row.add_css_class("status-strip");

    let play_last_btn = icon_button("play", "Play latest");
    play_last_btn.add_css_class("action-chip");
    play_last_btn.set_tooltip_text(Some("Plays the video that was made last"));
    let open_videos_btn = icon_button("folder", "Videos");
    open_videos_btn.set_tooltip_text(Some("Opens the folder with your recordings"));

    footer_row.append(&footer_lbl);
    footer_row.append(&play_last_btn);
    footer_row.append(&open_videos_btn);
    drawer_box.append(&footer_row);

    shell_box.append(&drawer_box);
    {
        let fit = fit_drawer.clone();
        window.connect_map(move |_| {
            let fit = fit.clone();
            glib::idle_add_local_once(move || fit());
        });
    }
    window.set_child(Some(&shell_box));
    let keep_on_screen = install_island_drag(&window, &top_row, &brand_box, layer_shell);
    // Lets the window shrink to what the bar shows now, and pulls it back on
    // screen once that has happened.
    let refit: Rc<dyn Fn()> = {
        let win = window.clone();
        Rc::new(move || {
            win.set_default_size(1, 1);
            let keep_on_screen = keep_on_screen.clone();
            glib::timeout_add_local_once(Duration::from_millis(80), move || keep_on_screen());
        })
    };

    // =========================================================================
    // MORPHING & NON-BLOCKING RECORDING HANDLERS
    // =========================================================================
    {
        let drw = drawer_box.clone();
        let (fit, refit) = (fit_drawer.clone(), refit.clone());
        expand_btn.connect_clicked(move |btn| {
            let expand = !drw.is_visible();
            drw.set_visible(expand);
            mark_open(btn, expand);
            if expand {
                fit();
            }
            refit();
        });
    }
    if let Some(layer) = layer_shell {
        let pointer = EventControllerMotion::new();
        pointer.connect_enter(move |_, _, _| layer.may_take_keyboard(true));
        window.add_controller(pointer);
    }
    // Escape closes the drawer, unless something in it needs the key first.
    {
        let (drw, expand) = (drawer_box.clone(), expand_btn.clone());
        let typed = EventControllerKey::new();
        typed.connect_key_pressed(move |_, key, _, _| {
            if key != gdk4::Key::Escape || !drw.is_visible() {
                return glib::Propagation::Proceed;
            }
            expand.emit_clicked();
            expand.grab_focus();
            glib::Propagation::Stop
        });
        window.add_controller(typed);
    }
    // A button that was clicked does not keep the keyboard: the next Space
    // would press it again.
    for button in [
        &zoom_pill_btn, &ai_btn, &retake_btn, &resume_btn, &pause_btn, &rec_btn, &replay_btn, &clip_btn,
        &replay_stop_btn, &edit_btn, &theme_btn, &expand_btn, &close_btn,
    ]
    .into_iter()
    .chain(&scene_btns)
    {
        button.set_focus_on_click(false);
    }

    let status = Status { bar: status_lbl.clone(), footer: footer_lbl.clone() };
    let at_work = AtWork::default();
    // The recorder ends as soon as nothing is at work any more.
    let quitting = Rc::new(Cell::new(false));
    // The bar has lost its monitor and is about to come back on another one.
    let displaced = Rc::new(Cell::new(false));
    // Somebody asked for the bar while "Hide bar" kept it away. It stays until
    // the recording ends.
    let called_back = Rc::new(Cell::new(false));

    let (bg_zoom_busy, render_progress, save_result) = {
        let g = state.lock();
        (g.saving.clone(), g.save_progress.clone(), g.finished.clone())
    };

    // Switches the island between its idle and recording looks.
    // While recording the island shrinks to a small pill (status, zoom, Stop)
    // so it covers as little of the screen as possible; drag it by the left end.
    let show_recording: Rc<dyn Fn(bool)> = {
        let r_icon = rec_icon.clone();
        let r_lbl = rec_btn_lbl.clone();
        let r_btn = rec_btn.clone();
        let shell = shell_box.clone();
        let s_lbl = status_lbl.clone();
        let extras = [theme_btn.clone(), expand_btn.clone(), close_btn.clone()];
        let (edit, can_edit) = (edit_btn.clone(), can_edit.clone());
        let drw = drawer_box.clone();
        let (refit, win) = (refit.clone(), window.clone());
        Rc::new(move |recording: bool| {
            if recording {
                // Space and Enter are for the app that is recorded. They must
                // not press Stop, nor what GTK would focus once the buttons go.
                GtkWindowExt::set_focus(&win, None::<&gtk4::Widget>);
            }
            for b in &extras {
                b.set_visible(!recording);
            }
            edit.set_visible(!recording && can_edit.get());
            if recording && drw.is_visible() {
                drw.set_visible(false);
                mark_open(&extras[1], false);
            }
            r_lbl.set_visible(!recording);
            refit();
            if recording {
                r_icon.set_from_file(Some(asset_path("icon-stop.svg")));
                r_lbl.set_text("Stop");
                r_btn.remove_css_class("shutter-rec");
                r_btn.add_css_class("shutter-stop");
                s_lbl.remove_css_class("island-title");
                s_lbl.add_css_class("island-timer-rec");
                shell.remove_css_class("island-shell");
                shell.add_css_class("island-shell-rec");
            } else {
                r_icon.set_from_file(Some(asset_path("icon-record.svg")));
                r_lbl.set_text("Record");
                r_btn.remove_css_class("shutter-stop");
                r_btn.add_css_class("shutter-rec");
                shell.remove_css_class("island-shell-rec");
                shell.add_css_class("island-shell");
                s_lbl.remove_css_class("island-timer-rec");
                s_lbl.add_css_class("island-title");
            }
        })
    };

    // Set while a cancelled recording lets go of the screen and the camera.
    let letting_go = Arc::new(AtomicBool::new(false));
    // Record was pressed meanwhile.
    let start_next = Rc::new(Cell::new(false));
    // Ends the recording on a worker thread. The tick reports the video; one
    // that has not begun yet is dropped. `failure` is set when the capture
    // ended on its own.
    let end_recording: Rc<dyn Fn(Option<String>)> = {
        let (st, app) = (state.clone(), app.clone());
        let status = status.clone();
        let busy_flag = bg_zoom_busy.clone();
        let progress = render_progress.clone();
        let slot = save_result.clone();
        let show_recording = show_recording.clone();
        let (at_work, letting_go) = (at_work.clone(), letting_go.clone());
        Rc::new(move |failure: Option<String>| {
            // Everybody else sees either the recording or that it is being
            // saved, never a recorder that has nothing to do.
            let (job, begun, live) = {
                let mut g = st.lock();
                let begun = g.has_begun();
                let Some(job) = g.take_recording() else { return };
                // A lock belongs to the video it was made in.
                g.zoom_engine.release_manual_lock();
                if begun {
                    busy_flag.store(true, Ordering::Relaxed);
                }
                (job, begun, g.live.clone())
            };
            show_recording(false);
            app.withdraw_notification("camera-failed");
            let working = at_work.begin();
            if !begun {
                match failure {
                    Some(reason) => {
                        status.tell(&format!("Not started: {reason}"));
                        live.emit(true, None, "save_failed", serde_json::json!({ "reason": reason }));
                        st.lock().last_error = Some(reason);
                    }
                    None => status.set("HyperGSR", "Recording cancelled"),
                }
                letting_go.store(true, Ordering::Relaxed);
                let letting_go = letting_go.clone();
                std::thread::spawn(move || {
                    job.discard();
                    letting_go.store(false, Ordering::Relaxed);
                    drop(working);
                });
                return;
            }
            status.set("Saving…", "Finishing the video…");
            if let Some(reason) = failure {
                let note = gio::Notification::new("The recording has ended");
                note.set_body(Some(&format!("{reason}. What was recorded until then is being saved.")));
                note.set_priority(gio::NotificationPriority::Urgent);
                app.send_notification(Some("recording-ended"), &note);
            }
            progress.store(0, Ordering::Relaxed);
            let (busy_bg, progress, slot) = (busy_flag.clone(), progress.clone(), slot.clone());
            std::thread::spawn(move || {
                // Whatever happens in the render, the island must leave "Saving…".
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    job.complete(&progress)
                }))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("the recorder hit an internal error while saving")))
                .map_err(|e| format!("{e:#}"));
                *slot.lock() = Some(result);
                busy_bg.store(false, Ordering::Relaxed);
                drop(working);
            });
        })
    };

    // Starts a recording, or ends the one that runs.
    let press_record: Rc<dyn Fn()> = {
        let st = state.clone();
        let status = status.clone();
        let busy_flag = bg_zoom_busy.clone();
        let show_recording = show_recording.clone();
        let end_recording = end_recording.clone();
        let (letting_go, start_next, ticker) = (letting_go.clone(), start_next.clone(), ticker.clone());
        Rc::new(move || {
            ticker.wake();
            if st.lock().is_recording() {
                end_recording(None);
                return;
            }
            if busy_flag.load(Ordering::Relaxed) {
                return;
            }
            if letting_go.load(Ordering::Relaxed) {
                status.set("One moment…", "Still letting go of the screen and the camera");
                start_next.set(true);
                return;
            }
            // Or the press that waited for this would stop it again.
            start_next.set(false);
            let started = st.lock().start_recording();
            match started {
                Ok(_) => {
                    // The bar stays where it is, above every window, while recording.
                    show_recording(true);
                    status.set("Starting…", "Waiting for the screen share to start…");
                }
                Err(err) => {
                    status.tell(&format!("Not started: {err:#}"));
                    st.lock().last_error = Some(format!("{err:#}"));
                }
            }
        })
    };
    {
        let (press_record, last) = (press_record.clone(), Cell::new(None::<Instant>));
        rec_btn.connect_clicked(move |_| {
            // The second half of a double click would end what the first began.
            let double_click = gtk4::Settings::default().map_or(400, |s| s.gtk_double_click_time());
            if last.get().is_some_and(|at| at.elapsed().as_millis() < double_click as u128) {
                return;
            }
            last.set(Some(Instant::now()));
            press_record();
        });
    }

    {
        let st = state.clone();
        retake_btn.connect_clicked(move |_| {
            let live = st.lock().live.clone();
            live.retake(&st, "speaker");
        });
        // Click: pause and ask. Right click: send it away.
        let st = state.clone();
        ai_btn.connect_clicked(move |_| {
            let (live, t, paused) = {
                let mut g = st.lock();
                let paused = g.phase() == Phase::Recording && g.toggle_pause();
                (g.live.clone(), g.is_recording().then(|| f64::from(g.recording_elapsed_sec())), paused)
            };
            live.emit(true, t, "ask", serde_json::json!({ "paused_for_it": paused }));
        });
        let away = gtk4::GestureClick::new();
        away.set_button(3);
        let (st, footer) = (state.clone(), footer_lbl.clone());
        away.connect_pressed(move |click, _, _, _| {
            // Or the window's own menu opens over it.
            click.set_state(gtk4::EventSequenceState::Claimed);
            let live = st.lock().live.clone();
            live.send_agents_away();
            footer.set_text("○ The AI agent was sent away. Choose Ask first or Always to let it back in");
        });
        ai_btn.add_controller(away);
    }

    {
        let st = state.clone();
        let s_lbl = status_lbl.clone();
        resume_btn.connect_clicked(move |btn| {
            let resumed = st.lock().resume_recording();
            match resumed {
                Ok(()) => {
                    btn.set_visible(false);
                    s_lbl.set_text("Starting…");
                }
                Err(err) => btn.set_tooltip_text(Some(&format!("Could not resume: {err:#}"))),
            }
        });
    }

    {
        let st = state.clone();
        let pause_icon = pause_icon.clone();
        pause_btn.connect_clicked(move |btn| {
            let paused = st.lock().toggle_pause();
            sync_pause_button(btn, &pause_icon, paused);
        });
    }

    {
        let st = state.clone();
        let app = app.clone();
        edit_btn.connect_clicked(move |_| {
            if let Some(file) = latest_video(&st) {
                crate::editor::open(&app, &file);
            }
        });
    }
    // Instant replay. The buffer's look reuses the recording one.
    let clip_slot: Arc<parking_lot::Mutex<Option<Result<PathBuf, String>>>> = Arc::default();
    let show_replay: Rc<dyn Fn(bool)> = {
        let show_recording = show_recording.clone();
        let (rec, replay, clip, stop) =
            (rec_btn.clone(), replay_btn.clone(), clip_btn.clone(), replay_stop_btn.clone());
        let s_lbl = status_lbl.clone();
        Rc::new(move |on: bool| {
            show_recording(on);
            rec.set_visible(!on);
            replay.set_visible(!on);
            clip.set_visible(on);
            stop.set_visible(on);
            s_lbl.set_text(if on { "Starting…" } else { "HyperGSR" });
        })
    };
    {
        let st = state.clone();
        let footer = footer_lbl.clone();
        let status = status.clone();
        let show_replay = show_replay.clone();
        replay_btn.connect_clicked(move |_| {
            let started = st.lock().start_replay();
            match started {
                Ok(()) => {
                    show_replay(true);
                    let keep = st.lock().settings.replay_sec;
                    footer.set_text(&format!(
                        "● Instant replay is on: Save clip (or {}) keeps the last {} s",
                        crate::shortcuts::DEFAULT_LABEL,
                        keep
                    ));
                }
                Err(err) => status.tell(&format!("Replay not started: {err:#}")),
            }
        });
    }
    {
        let st = state.clone();
        let footer = footer_lbl.clone();
        let s_lbl = status_lbl.clone();
        let slot = clip_slot.clone();
        let at_work = at_work.clone();
        clip_btn.connect_clicked(move |btn| {
            // The shortcut presses it also while a clip is being saved.
            if !btn.is_sensitive() {
                return;
            }
            let clip = st.lock().replay_clip();
            match clip {
                Ok(clip) => {
                    btn.set_sensitive(false);
                    s_lbl.set_text("Saving clip…");
                    let (slot, working) = (slot.clone(), at_work.begin());
                    std::thread::spawn(move || {
                        *slot.lock() = Some(clip.save().map_err(|e| format!("{e:#}")));
                        drop(working);
                    });
                }
                Err(err) => footer.set_text(&format!("{err:#}")),
            }
        });
    }
    let end_replay: Rc<dyn Fn()> = {
        let st = state.clone();
        let show_replay = show_replay.clone();
        let at_work = at_work.clone();
        Rc::new(move || {
            let Some(replay) = st.lock().take_replay() else { return };
            let working = at_work.begin();
            std::thread::spawn(move || {
                replay.stop();
                drop(working);
            });
            show_replay(false);
        })
    };
    {
        let end_replay = end_replay.clone();
        replay_stop_btn.connect_clicked(move |_| end_replay());
    }

    // `hypergsr --edit <video>` with an island already running.
    {
        let action = gio::SimpleAction::new("edit", Some(glib::VariantTy::STRING));
        let app2 = app.clone();
        action.connect_activate(move |_, param| {
            if let Some(path) = param.and_then(|p| p.get::<String>()) {
                crate::editor::open(&app2, Path::new(&path));
            }
        });
        app.add_action(&action);
    }
    if let Some(path) = std::env::var_os("HYPERGSR_EDIT").filter(|_| first) {
        let app = app.clone();
        glib::idle_add_local_once(move || crate::editor::open(&app, Path::new(&path)));
    }

    // `hypergsr --toggle-recording` and `--pause-recording` (the desktop
    // shortcuts) land here.
    {
        let action = gio::SimpleAction::new("toggle-record", None);
        let press_record = press_record.clone();
        let clip = clip_btn.clone();
        let st = state.clone();
        // While instant replay runs, the start/stop shortcut saves a clip.
        action.connect_activate(move |_, _| {
            if st.lock().replay_active() {
                clip.emit_clicked();
            } else {
                press_record();
            }
        });
        app.add_action(&action);
        // For notifications, which may be pressed long after the recording.
        let action = gio::SimpleAction::new("stop-record", None);
        let end_recording = end_recording.clone();
        action.connect_activate(move |_, _| end_recording(None));
        app.add_action(&action);
        // `--toggle-camera` and `--scene <name>`.
        let action = gio::SimpleAction::new("toggle-camera", None);
        let st = state.clone();
        action.connect_activate(move |_, _| st.lock().toggle_camera());
        app.add_action(&action);
        let action = gio::SimpleAction::new("scene", Some(glib::VariantTy::STRING));
        let st = state.clone();
        action.connect_activate(move |_, param| {
            let layout = param.and_then(|p| p.get::<String>()).and_then(|n| CameraLayout::parse(&n));
            if let Some(layout) = layout {
                st.lock().set_scene(layout);
            }
        });
        app.add_action(&action);
        let action = gio::SimpleAction::new("camera-check", None);
        let (st, app2) = (state.clone(), app.clone());
        action.connect_activate(move |_, _| crate::camera_check::open(&app2, &st));
        app.add_action(&action);
        let action = gio::SimpleAction::new("prompter", None);
        let (st, app2) = (state.clone(), app.clone());
        action.connect_activate(move |_, _| crate::prompter::toggle(&app2, &st));
        app.add_action(&action);
        // Each presses its button when the bar offers it, and pausing the one
        // that goes on after a break. `is_visible` would not do: it is false
        // for every button while "Hide bar" hides the window.
        for (name, buttons) in [
            ("retake", vec![retake_btn.clone()]),
            ("ask-ai", vec![ai_btn.clone()]),
            ("pause-record", vec![pause_btn.clone(), resume_btn.clone()]),
        ] {
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(move |_, _| {
                if let Some(button) = buttons.iter().find(|b| b.get_visible()) {
                    button.emit_clicked();
                }
            });
            app.add_action(&action);
        }
        if std::env::var_os("HYPERGSR_PROMPTER_SHOT").is_some() {
            let app = app.clone();
            glib::idle_add_local_once(move || app.activate_action("prompter", None));
        }
    }
    if first && std::env::var("HYPERGSR_START_REPLAY").as_deref() == Ok("1") {
        let replay = replay_btn.clone();
        glib::timeout_add_local_once(Duration::from_millis(700), move || replay.emit_clicked());
    }
    if first && std::env::var("HYPERGSR_START_RECORDING").as_deref() == Ok("1") {
        let press_record = press_record.clone();
        glib::timeout_add_local_once(Duration::from_millis(700), move || press_record());
    }

    {
        let (st, footer) = (state.clone(), footer_lbl.clone());
        play_last_btn.connect_clicked(move |_| match newest([crate::editor::last_export(), latest_video(&st)]) {
            Some(file) => {
                let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                footer.set_text(&format!("Opening {name}"));
                open_outside(file, &footer);
            }
            None => footer.set_text("There is no recording yet"),
        });
    }

    {
        let (st, footer) = (state.clone(), footer_lbl.clone());
        open_videos_btn.connect_clicked(move |_| open_outside(st.lock().videos_dir.clone(), &footer));
    }

    // Ends the recorder once whatever it records or writes is saved. The bar
    // is gone at once; launching HyperGSR again brings it back.
    let quit: Rc<dyn Fn()> = {
        let app = app.clone();
        let (quitting, busy_flag, ticker) = (quitting.clone(), bg_zoom_busy.clone(), ticker.clone());
        let end_recording = end_recording.clone();
        Rc::new(move || {
            quitting.set(true);
            end_recording(None);
            end_replay();
            if busy_flag.load(Ordering::Relaxed) {
                let note = gio::Notification::new("Saving your video");
                note.set_body(Some("HyperGSR closes when it is done."));
                app.send_notification(Some("quitting"), &note);
            }
            ticker.wake();
        })
    };
    {
        let quit = quit.clone();
        close_btn.connect_clicked(move |_| quit());
    }
    crate::catch_end_signals();
    {
        let action = gio::SimpleAction::new("show", None);
        let (quitting, called_back, st) = (quitting.clone(), called_back.clone(), state.clone());
        let (win, ticker) = (window.clone(), ticker.clone());
        action.connect_activate(move |_, _| {
            quitting.set(false);
            called_back.set(st.lock().is_recording());
            win.present();
            ticker.wake();
        });
        app.add_action(&action);
    }

    {
        let st = state.clone();
        let (quitting, busy_flag, at_work) = (quitting.clone(), bg_zoom_busy.clone(), at_work.clone());
        let (ticker, quit, displaced, app) = (ticker.clone(), quit.clone(), displaced.clone(), app.clone());
        // The desktop drops a layer together with its monitor. GTK does not
        // notice, or takes it for a wish to close: the bar has to come back
        // on another monitor by itself, or a recording runs on without it.
        let move_over: Rc<dyn Fn()> = {
            let ticker = ticker.clone();
            Rc::new(move || {
                displaced.set(true);
                ticker.wake();
                let (displaced, ticker) = (displaced.clone(), ticker.clone());
                glib::timeout_add_local_once(Duration::from_secs(1), move || {
                    displaced.set(false);
                    ticker.wake();
                });
            })
        };
        let layered = layer_shell.is_some();
        if layered {
            let (win, move_over) = (window.clone(), move_over.clone());
            WidgetExt::display(&window).monitors().connect_items_changed(move |_, _, removed, _| {
                if removed > 0 && win.is_mapped() && monitor_size(&win).is_none() {
                    move_over();
                }
            });
        }
        window.connect_close_request(move |_| {
            if quitting.get() {
                let busy = busy_flag.load(Ordering::Relaxed) || at_work.any() || st.lock().is_recording();
                if busy {
                    return glib::Propagation::Stop;
                }
                // Its helper windows would keep the app running without it.
                crate::prompter::close();
                crate::camera_check::release();
                crate::region_select::cancel();
                crate::agent::close();
                crate::agent_ui::close(&app);
                // An open editor keeps the app running without the bar. It has
                // to be there again before anything is recorded.
                ticker.stop();
                let start = gio::SimpleAction::new("toggle-record", None);
                let app2 = app.clone();
                start.connect_activate(move |_, _| {
                    app2.activate();
                    app2.activate_action("toggle-record", None);
                });
                app.add_action(&start);
                return glib::Propagation::Proceed;
            }
            if layered {
                move_over();
            } else {
                quit();
            }
            glib::Propagation::Stop
        });
    }

    // Whatever is pressed shows at once.
    for button in [
        &resume_btn, &pause_btn, &retake_btn, &ai_btn, &replay_btn, &clip_btn, &replay_stop_btn, &expand_btn,
    ]
    .into_iter()
    .chain(&tab_btns)
    {
        let ticker = ticker.clone();
        button.connect_clicked(move |_| ticker.wake());
    }

    {
        let st = state.clone();
        let z_lbl = zoom_pill_lbl.clone();
        let z_btn = zoom_pill_btn.clone();
        let lock_b = test_zoom_btn.clone();
        let zoom_lbl = zoom_lbl.clone();
        let s_lbl = status_lbl.clone();
        let f_lbl = footer_lbl.clone();
        let camera_page = camera_page.clone();
        let r_area = radar_area.clone();
        let (wave, wave_area) = (wave.clone(), wave_indicator.clone());
        let busy_flag = bg_zoom_busy.clone();
        let progress = render_progress.clone();
        let slot = save_result.clone();
        let rec_b = rec_btn.clone();
        let zoom_panel = zoom_panel.clone();
        let resume_b = resume_btn.clone();
        let edit_b = edit_btn.clone();
        let replay_b = replay_btn.clone();
        let clip_b = clip_btn.clone();
        let clip_slot = clip_slot.clone();
        let show_replay = show_replay.clone();
        let pause_b = pause_btn.clone();
        let pause_icon = pause_icon.clone();
        let mut last_pause_state = (false, false);
        let scenes = scene_track.clone();
        let scene_btns = scene_btns.clone();
        let mut last_scene: Option<CameraLayout> = None;
        // Why the running recording goes on without its camera.
        let mut camera_lost: Option<String> = None;
        let live = state.lock().live.clone();
        let (retake_b, ai_b) = (retake_btn.clone(), ai_btn.clone());
        let drawer_stack = drawer_stack.clone();
        let mut last_changes = 0;
        let mut last_helper: Option<String> = None;
        let mut hidden = false;
        let mut notified = false;
        let win = window.clone();
        let refit = refit.clone();
        let app_n = app.clone();
        let mut last_paused: Option<String> = None;
        let mut last_beat = None;
        let mut last_room = None;
        let mut last_deed = None;
        let mut last_zooms = None;
        let mut was_zoomed = false;
        let mut was_locked = false;
        let (mut odd, mut told_to_end) = (false, false);
        // The buttons next to it must not move with what it says.
        let widest = ["0.0× Locked", "0.0× By hand", "0.0× On click"].map(|text| width_of(&z_lbl, text));
        z_lbl.set_width_request(widest.into_iter().max().unwrap_or(-1));

        ticker.start(move || {
            if crate::asked_to_end() && !told_to_end {
                told_to_end = true;
                quit();
            }
            // An agent has it for a moment.
            let Some(mut g) = st.try_lock() else { return FOLLOW };
            let page_open = camera_page.is_mapped();
            let follow = page_open
                || matches!(g.phase(), Phase::Starting | Phase::Countdown | Phase::Recording | Phase::Paused);
            if follow {
                g.learning_combo = zoom_panel.is_learning();
                // The camera of the video stays away from the recorder's own windows.
                g.pointer_on_recorder =
                    app_n.windows().iter().any(|w| w.is_visible() && w.state_flags().contains(gtk4::StateFlags::PRELIGHT));
                g.tick();
            }
            let failure = g.poll_capture_failure();
            let phase = g.phase();
            let vp = g.last_viewport;
            let cur = g.last_cursor;
            let target_z = g.zoom_cfg.target_zoom;
            let locked = g.zoom_engine.manual_locked.then_some(g.zoom_engine.manual_zoom_level);
            let zoom_mode = g.zoom_cfg.mode;
            let (zooms, zoom_wanted) = (g.zooms(), g.settings.auto_zoom);
            let is_rec = g.is_recording();
            let begun = g.has_begun();
            let paused = g.capture_paused.clone();
            let elapsed = g.recording_elapsed_sec();
            let now_ms = g.now_ms();
            let countdown = g.countdown_left();
            let hide_setting = g.settings.hide_while_recording && !called_back.get();
            let scene = g.has_scenes().then(|| g.scene());
            let camera_failure = g.poll_webcam_failure();
            let replay_wanted = g.settings.replay_sec > 0 && !is_rec;
            let replay_failure = g.poll_replay_failure();
            let replay_buffered = g.replay_active().then(|| g.replay_buffered_sec());
            let lacks_area = g.lacks_area();
            let settings_changes = g.settings_changes;
            let can_pause = matches!(phase, Phase::Recording | Phase::Paused);
            let can_retake = can_pause && g.records_microphone();
            odd = !odd;
            // Half as often as the cursor is read, and only what looks different.
            let view_moved = page_open && odd && view.borrow_mut().update(&g);
            let mut resized = false;

            drop(g);
            zoom_panel.observe(&cur);

            live.observe(&st);
            if let Some(warning) = live.take_warning() {
                let note = gio::Notification::new("Your voice");
                note.set_body(Some(&warning));
                note.set_priority(gio::NotificationPriority::Urgent);
                app_n.send_notification(Some("microphone"), &note);
                f_lbl.set_text(&warning);
            }
            if settings_changes != last_changes {
                last_changes = settings_changes;
                // An agent changed the settings: show them as they are now.
                (zoom_panel.show)();
                if let Some(old) = drawer_stack.child_by_name("record") {
                    let shown = drawer_stack.visible_child_name().is_some_and(|n| n == "record");
                    drawer_stack.remove(&old);
                    drawer_stack.add_named(&crate::studio_panel::build(&st, &f_lbl), Some("record"));
                    if shown {
                        drawer_stack.set_visible_child_name("record");
                    }
                }
            }
            let helper = live.access.lock().name().map(str::to_string);
            if helper != last_helper || can_retake != retake_b.get_visible() {
                retake_b.set_visible(can_retake);
                ai_b.set_visible(helper.is_some());
                logo_img.set_visible(helper.is_none());
                if let Some(name) = &helper {
                    ai_b.set_tooltip_text(Some(&format!(
                        "{name} is helping with your recording. Click ({}) to pause and ask it something; what you \
                         say in a pause is not in the video. Right-click to send it away",
                        crate::shortcuts::ASK_LABEL
                    )));
                }
                last_helper = helper;
                resized = true;
            }

            if let Some(reason) = failure {
                end_recording(Some(reason));
                return PROGRESS;
            }
            if let Some(reason) = replay_failure {
                // It is meant to be always on, and this ends any capture with sound.
                let again = reason.contains(crate::encoder::SLEPT) && st.lock().start_replay().is_ok();
                if again {
                    f_lbl.set_text("● Instant replay began again after the computer slept");
                } else {
                    show_replay(false);
                    status.tell(&format!("Instant replay stopped: {reason}"));
                }
            }
            // A missing camera must not come as a surprise after the take.
            if let Some(reason) = camera_failure {
                let note = gio::Notification::new("Your camera is not being recorded");
                note.set_body(Some(&format!("{reason}. Stop, fix the camera, and record again.")));
                note.set_priority(gio::NotificationPriority::Urgent);
                note.add_button("Stop", "app.stop-record");
                app_n.send_notification(Some("camera-failed"), &note);
                live.emit(true, None, "camera_failed", serde_json::json!({ "reason": reason }));
                let text = format!("No camera: {reason}");
                f_lbl.set_text(&text);
                s_lbl.set_tooltip_text(Some(&text));
                camera_lost = Some(reason);
            }
            let scene = scene.filter(|_| camera_lost.is_none());
            if scene != last_scene {
                scenes.set_visible(scene.is_some());
                if let Some(i) = scene.and_then(|s| CameraLayout::ALL.iter().position(|&l| l == s)) {
                    set_active_segment(&scene_btns, i);
                }
                resized |= scene.is_some() != last_scene.is_some();
                last_scene = scene;
            }
            // The Replay button follows the setting, but not into a recording.
            if replay_buffered.is_none() && replay_b.get_visible() != replay_wanted {
                replay_b.set_visible(replay_wanted);
                resized = true;
            }
            if let Some(saved) = clip_slot.lock().take() {
                clip_b.set_sensitive(true);
                // Clips are mostly saved by the shortcut, with a game or a
                // film over the whole screen.
                let (title, text) = match saved {
                    Ok(path) => {
                        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        st.lock().last_saved_file = Some(path.display().to_string());
                        can_edit.set(true);
                        ("Clip saved", name)
                    }
                    Err(err) => ("Clip not saved", err),
                };
                let note = gio::Notification::new(title);
                note.set_body(Some(&text));
                app_n.send_notification(Some("clip"), &note);
                f_lbl.set_text(&format!("{title}: {text}"));
            }
            // Not for longer than it is so.
            if !lacks_area && s_lbl.text().ends_with(crate::state::NO_AREA) {
                s_lbl.set_text("HyperGSR");
                s_lbl.set_tooltip_text(None);
                resized = true;
            }
            let is_busy = busy_flag.load(Ordering::Relaxed);
            if let Some(buffered) = replay_buffered.filter(|_| !is_busy) {
                let text = match buffered {
                    _ if !clip_b.is_sensitive() => "Saving clip…".to_string(),
                    Some(sec) => format!("● Replay {:02}:{:02}", (sec as u64) / 60, (sec as u64) % 60),
                    None => "Starting…".to_string(),
                };
                set_text(&s_lbl, &text);
            }
            // Clips are saved as captured.
            if z_btn.get_visible() == replay_buffered.is_some() {
                z_btn.set_visible(replay_buffered.is_none());
                resized = true;
            }

            if paused != last_paused {
                resume_b.set_visible(paused.is_some());
                resume_b.set_tooltip_text(Some(&format!(
                    "Continue recording into the same video ({})",
                    crate::shortcuts::PAUSE_LABEL
                )));
                match &paused {
                    Some(reason) => {
                        let hint = format!(
                            "The recording was interrupted: {reason}. Press Resume to continue the \
                             same video, or Stop to save it."
                        );
                        s_lbl.set_tooltip_text(Some(&hint));
                        let note = gio::Notification::new("Recording paused");
                        note.set_body(Some(&hint));
                        app_n.send_notification(Some("capture-paused"), &note);
                    }
                    None => {
                        s_lbl.set_tooltip_text(None);
                        app_n.withdraw_notification("capture-paused");
                    }
                }
                resized = true;
                last_paused = paused.clone();
            }

            // Out of the video: hidden while really recording, back for the
            // countdown, pauses (which are cut), and saving.
            let hide = hide_setting && phase == Phase::Recording || quitting.get() || displaced.get();
            // The way back to a hidden bar: a quiet notification with Stop and
            // Pause, posted when the capture goes live so a banner shows
            // during the countdown, which is cut.
            let notify = hide_setting && (can_pause || phase == Phase::Countdown);
            if notify != notified {
                notified = notify;
                if notify {
                    let note = gio::Notification::new("Recording");
                    note.set_body(Some(&format!(
                        "{} stops, {} pauses.",
                        crate::shortcuts::DEFAULT_LABEL,
                        crate::shortcuts::PAUSE_LABEL
                    )));
                    note.set_priority(gio::NotificationPriority::Low);
                    note.add_button("Stop", "app.stop-record");
                    note.add_button("Pause", "app.pause-record");
                    app_n.send_notification(Some("recording-hidden"), &note);
                } else {
                    app_n.withdraw_notification("recording-hidden");
                }
            }
            if hide != hidden {
                hidden = hide;
                if let Some(layer) = layer_shell.filter(|_| hide) {
                    // It comes back in the middle of what somebody is doing.
                    layer.may_take_keyboard(false);
                }
                win.set_visible(!hide);
                resized = true;
            }
            let user_paused = phase == Phase::Paused;
            if (can_pause, user_paused) != last_pause_state {
                pause_b.set_visible(can_pause);
                sync_pause_button(&pause_b, &pause_icon, user_paused);
                last_pause_state = (can_pause, user_paused);
                resized = true;
            }

            if last_deed != Some((is_rec, begun, is_busy)) {
                last_deed = Some((is_rec, begun, is_busy));
                rec_b.set_sensitive(!is_busy);
                let deed = match () {
                    _ if is_busy => "You can record again once the last video is saved".to_string(),
                    _ if begun => format!("Stop and save ({})", crate::shortcuts::DEFAULT_LABEL),
                    _ if is_rec => format!("Cancel ({})", crate::shortcuts::DEFAULT_LABEL),
                    _ => format!("Start recording ({})", crate::shortcuts::DEFAULT_LABEL),
                };
                explain(&rec_b, if begun { "Stop" } else if is_rec { "Cancel" } else { "Record" }, &deed);
            }
            if is_busy {
                let text = match progress.load(Ordering::Relaxed) {
                    0 => "Saving…".to_string(),
                    permille => format!("Rendering {}%", permille / 10),
                };
                set_text(&s_lbl, &text);
            }
            // Polled every tick: a save that fails instantly (a cancelled
            // screen share) finishes before busy is ever seen as set.
            let finished = if is_busy { None } else { slot.lock().take() };
            if let Some(finished) = finished {
                match finished {
                    Ok(Finished { path, recording, lacks }) => {
                        let file = path.display().to_string();
                        let kind = if recording { "recording" } else { "edit" };
                        let mut told = serde_json::json!({ "file": file, "what": kind });
                        if let Some(lacks) = &lacks {
                            told["lacks"] = lacks.as_str().into();
                        }
                        live.emit(true, None, "saved", told);
                        if recording {
                            st.lock().last_recording = Some(path.clone());
                        }
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        st.lock().last_saved_file = Some(path.display().to_string());
                        can_edit.set(true);
                        edit_b.set_visible(!is_rec && replay_buffered.is_none());
                        resized = true;
                        // "Do not disturb" keeps the notification away.
                        match camera_lost.take_if(|_| recording) {
                            Some(reason) => status
                                .set("Saved, camera failed", &format!("Saved {name}, but the camera failed: {reason}")),
                            None => match lacks {
                                Some(lacks) => status.set("Saved, incomplete", &format!("Saved {name}. {lacks}")),
                                None => status.set("Saved ✓", &format!("Saved {name}")),
                            },
                        }
                        if quitting.get() {
                            let note = gio::Notification::new("Your video is saved");
                            note.set_body(Some(&name));
                            app_n.send_notification(Some("quitting"), &note);
                        }
                    }
                    Err(err) => {
                        live.emit(true, None, "save_failed", serde_json::json!({ "reason": err }));
                        status.tell(&format!("Not saved: {err}"));
                        // Nobody may be looking: the bar can be hidden, or on its way out.
                        app_n.withdraw_notification("quitting");
                        let note = gio::Notification::new("Your video was not saved");
                        note.set_body(Some(&err));
                        note.set_priority(gio::NotificationPriority::Urgent);
                        app_n.send_notification(Some("not-saved"), &note);
                        st.lock().last_error = Some(err);
                    }
                }
            }

            if !is_rec {
                called_back.set(false);
            }
            if !is_rec && !is_busy {
                camera_lost = None;
            }

            // The clock and the wave move together, four times a second: for
            // every change, however small, GTK paints the whole bar anew.
            let beat = if phase == Phase::Recording { (elapsed * 4.0) as u64 } else { now_ms / 250 };
            if !hidden && last_beat != Some((phase, beat)) {
                last_beat = Some((phase, beat));
                let secs = elapsed as u64;
                let lost = if camera_lost.is_some() { " · no camera" } else { "" };
                let clock = format!("{:02}:{:02}{lost}", secs / 60, secs % 60);
                // A pause swaps the wave and the dot for a word. The bar keeps
                // its width: the pointer is on Pause, and a second click must
                // not land on the button next to it.
                let still = matches!(phase, Phase::Paused | Phase::Interrupted);
                wave_area.set_visible(!still);
                let room = can_pause.then_some((still, clock.chars().count()));
                if room != last_room {
                    last_room = room;
                    let wave_room = WAVE_WIDTH + BRAND_GAP;
                    let going = wave_room + width_of(&s_lbl, &format!("● {clock}"));
                    let width = going.max(width_of(&s_lbl, &format!("Paused {clock}")));
                    s_lbl.set_width_request(match room {
                        Some(_) if still => width,
                        Some(_) => width - wave_room,
                        None => -1,
                    });
                }
                let text = match phase {
                    Phase::Starting => Some("Starting…".to_string()),
                    Phase::Countdown => countdown.map(|left| format!("Recording in {}", left.ceil() as u32)),
                    Phase::Recording => Some(format!("● {clock}")),
                    Phase::Paused | Phase::Interrupted => Some(format!("Paused {clock}")),
                    Phase::Idle | Phase::Saving => None,
                };
                if let Some(text) = text {
                    set_text(&s_lbl, &text);
                }
                if phase == Phase::Countdown {
                    s_lbl.add_css_class("island-countdown");
                } else {
                    s_lbl.remove_css_class("island-countdown");
                }

                let zoomed = zooms && (locked.is_some() || follow && vp.zoom > 1.06);
                let text = match (locked, zoom_mode) {
                    _ if !zooms => "Zoom off".to_string(),
                    (Some(level), _) => format!("{level:.1}× Locked"),
                    _ if zoomed => format!("{:.1}× Zoom", vp.zoom),
                    (_, AutoZoomMode::Manual) => format!("{target_z:.1}× By hand"),
                    (_, AutoZoomMode::ClickToZoom) => format!("{target_z:.1}× On click"),
                    _ => format!("{target_z:.1}× Auto"),
                };
                set_text(&z_lbl, &text);
                if last_zooms != Some((zooms, zoom_wanted)) {
                    last_zooms = Some((zooms, zoom_wanted));
                    z_btn.set_sensitive(zooms);
                    z_btn.set_tooltip_text(Some(match (zooms, zoom_wanted) {
                        (true, _) => {
                            "Zooms in and stays there until you click again. Scroll to go closer or wider; \
                             right-click to see the whole screen"
                        }
                        (_, false) => "The video keeps the whole picture. To have it zoom in, open Studio, then Zoom",
                        _ => "This window is recorded without zoom: where the cursor is in it is not known",
                    }));
                }
                if zoomed != was_zoomed {
                    was_zoomed = zoomed;
                    let (old, new) = if zoomed { ("lens-pill", "lens-pill-zoomed") } else { ("lens-pill-zoomed", "lens-pill") };
                    z_btn.remove_css_class(old);
                    z_btn.add_css_class(new);
                }
                if locked.is_some() != was_locked {
                    was_locked = locked.is_some();
                    set_btn_text(&lock_b, if was_locked { "Unlock zoom" } else { "Lock zoom" });
                }

                let heard = matches!(phase, Phase::Starting | Phase::Countdown | Phase::Recording)
                    .then(|| live.voice())
                    .flatten();
                let [_, a, b, c] = wave.get().loud;
                let now = Wave {
                    tone: match () {
                        _ if is_rec || replay_buffered.is_some() => WaveTone::Live,
                        _ if zoomed => WaveTone::Zoomed,
                        _ => WaveTone::Idle,
                    },
                    loud: [a, b, c, heard.map_or(0, |v| (v.loud * Wave::LOUDEST).round() as u8)],
                };
                if wave.replace(now) != now {
                    wave_area.queue_draw();
                }
            }
            if view_moved {
                set_text(&zoom_lbl, &format!("{:.2}×", vp.zoom));
                r_area.queue_draw();
            }
            if resized {
                refit();
            }
            if quitting.get() && !is_rec && !is_busy && !at_work.any() {
                win.close();
            } else if start_next.get() && !letting_go.load(Ordering::Relaxed) {
                start_next.set(false);
                press_record();
            }

            if follow || zoom_panel.is_learning() {
                FOLLOW
            } else if is_busy
                || is_rec
                || quitting.get()
                || start_next.get()
                || replay_buffered.is_some()
                || crate::prompter::is_open()
            {
                PROGRESS
            } else {
                REST
            }
        });
    }

    if let Ok(tab) = std::env::var("HYPERGSR_STUDIO_TAB") {
        if let Some((btn, _)) = tabs.iter().find(|(_, name)| *name == tab) {
            btn.emit_clicked();
        }
    }
    if std::env::var("HYPERGSR_OPEN_STUDIO").as_deref() == Ok("1") {
        drawer_box.set_visible(true);
        mark_open(&expand_btn, true);
    }

    if let Ok(shot_path) = std::env::var("HYPERGSR_SCREENSHOT_PATH") {
        let win_shot = window.clone();
        let shell_shot = shell_box.clone();
        let delay = std::env::var("HYPERGSR_SCREENSHOT_DELAY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(650);
        glib::timeout_add_local_once(Duration::from_millis(delay), move || {
            save_widget_png(&shell_shot, &win_shot, &shot_path);
            close_btn.emit_clicked();
        });
    }

    window.present();
    // The first key press is for Record, not for whatever comes first; and no
    // ring around it before somebody uses the keyboard.
    GtkWindowExt::set_focus(&window, Some(&rec_btn));
    window.set_focus_visible(false);
    crate::prompter::load_script(&state.lock().live);
    crate::agent::serve(&state);
    crate::state::recover(&state);

    if std::env::var("HYPERGSR_SELECT_AREA").as_deref() == Ok("1") {
        let app = app.clone();
        glib::timeout_add_local_once(Duration::from_millis(400), move || {
            crate::region_select::select_region(&app, |region| println!("[HyperGSR] area: {region:?}"));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_messages_fit_the_bar() {
        assert_eq!(shortened("Not saved: disk full", 44), "Not saved: disk full");
        let long = shortened("Not started: cannot save to /média/Aufnahmen (no such directory)", 30);
        assert_eq!(long, "Not started: cannot save to /…");
        assert_eq!(long.chars().count(), 30);
        assert_eq!(shortened("Größe und Länge", 6), "Größe…");
    }

    #[test]
    fn a_touchpad_turns_in_whole_steps() {
        let rest = Cell::new(0.0);
        let steps: Vec<u32> = [0.25, 0.25, 0.25, 0.25, 1.0, 2.5, -0.5, -0.5].map(|dy| whole_steps(&rest, dy)).to_vec();
        assert_eq!(steps, [0, 0, 0, 1, 1, 2, 0, 1]);
    }

    #[test]
    fn quitting_waits_for_every_thread() {
        let at_work = AtWork::default();
        assert!(!at_work.any());
        let (save, clip) = (at_work.begin(), at_work.begin());
        drop(save);
        assert!(at_work.any());
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _clip = clip;
            std::panic::resume_unwind(Box::new(()));
        }));
        assert!(!at_work.any(), "a thread that fails counts as done");
    }
}
