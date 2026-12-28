use serde::{Deserialize, Serialize};
use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::ptr;
use x11_dl::xlib::Xlib;

/// Fixed-capacity O(1) ring buffer to prevent unbounded allocations or long iterations.
pub const CURSOR_HISTORY_CAP: usize = 256;
pub const CLICK_RIPPLE_CAP: usize = 16;
pub const KEYSTROKE_HUD_CAP: usize = 8;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub struct CursorSample {
    pub timestamp_ms: u64,
    /// Normalized X in [0.0, 1.0]
    pub raw_x: f32,
    /// Normalized Y in [0.0, 1.0]
    pub raw_y: f32,
    /// Spring-smoothed X in [0.0, 1.0]
    pub smooth_x: f32,
    /// Spring-smoothed Y in [0.0, 1.0]
    pub smooth_y: f32,
    /// Normalized velocity magnitude (screen widths per second)
    pub speed: f32,
    pub left_down: bool,
    pub right_down: bool,
    #[serde(default)]
    pub middle_down: bool,
    #[serde(default)]
    pub side_down: bool,
    #[serde(default)]
    pub ctrl_down: bool,
    #[serde(default)]
    pub alt_down: bool,
    #[serde(default)]
    pub shift_down: bool,
    #[serde(default)]
    pub super_down: bool,
    /// The key asked for with [`Keys`], while it is down. Never leaves the app.
    #[serde(skip)]
    pub active_keycode: u32,
    #[serde(default)]
    pub double_clicked: bool,
    #[serde(default)]
    pub shake_gesture: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemInputState {
    pub left_down: bool,
    pub middle_down: bool,
    pub right_down: bool,
    pub side_down: bool,
    pub ctrl_down: bool,
    pub alt_down: bool,
    pub shift_down: bool,
    pub super_down: bool,
    pub active_keycode: u32,
}

/// Which keys may be looked at. What people type is nobody's business.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keys {
    None,
    /// The one key that zooms.
    Only(u32),
    /// The next one pressed becomes the key that zooms.
    Any,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ClickRipple {
    pub x: f32,
    pub y: f32,
    pub start_ms: u64,
    pub is_right_click: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeystrokeOverlay {
    pub label: String,
    pub start_ms: u64,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorConfig {
    pub smoothing_enabled: bool,
    /// Spring stiffness for cursor smoothing (higher = snappier, lower = smoother glide)
    pub smoothing_stiffness: f32,
    pub cursor_scale: f32,
    pub click_ripples: bool,
    pub spotlight_enabled: bool,
    pub spotlight_dim_opacity: f32,
    pub motion_trail: bool,
    pub trail_length: usize,
    pub show_keystrokes: bool,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            smoothing_enabled: true,
            smoothing_stiffness: 165.0,
            cursor_scale: 1.35,
            click_ripples: true,
            spotlight_enabled: false,
            spotlight_dim_opacity: 0.45,
            motion_trail: true,
            trail_length: 14,
            show_keystrokes: true,
        }
    }
}

/// Hardware DRM/KMS Cursor Plane reader (`libdrm.so.2`).
/// Reads `CRTC_X`, `CRTC_Y`, and `FB_ID` directly from the GPU's hardware cursor plane
/// so global cursor tracking works natively on Wayland (COSMIC / Smithay / Sway / Hyprland)
/// across all Wayland and X11 windows with < 3 microseconds overhead.
#[repr(C)]
struct DrmModePlaneRes {
    count_planes: u32,
    planes: *mut u32,
}

#[repr(C)]
struct DrmModeObjectProperties {
    count_props: u32,
    props: *mut u32,
    prop_values: *mut u64,
}

#[repr(C)]
struct DrmModePropertyRes {
    prop_id: u32,
    flags: u32,
    name: [c_char; 32],
    count_values: c_int,
    values: *mut u64,
    count_enums: c_int,
    enums: *mut c_void,
    count_blobs: c_int,
    blob_ids: *mut u32,
}

/// Leading fields of libdrm's `drmModeCrtc`; only these are read, through the pointer libdrm owns.
#[repr(C)]
struct DrmModeCrtc {
    crtc_id: u32,
    buffer_id: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    mode_valid: c_int,
}

const FALLBACK_CRTC_SIZE: (f32, f32) = (1920.0, 1080.0);
const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;

/// Maps the cursor plane's top-left corner (`CRTC_X`/`CRTC_Y`) plus the hotspot to the
/// pointer tip, normalized to the CRTC the plane is scanned out on.
fn cursor_tip_normalized(
    crtc_x: i32,
    crtc_y: i32,
    hotspot: (i32, i32),
    crtc_size: (f32, f32),
) -> (f32, f32) {
    let w = crtc_size.0.max(1.0);
    let h = crtc_size.1.max(1.0);
    (
        ((crtc_x + hotspot.0) as f32 / w).clamp(0.0, 1.0),
        ((crtc_y + hotspot.1) as f32 / h).clamp(0.0, 1.0),
    )
}

/// Last pointer position seen on a cursor plane. Compositors detach the plane (`FB_ID = 0`)
/// when the cursor is hidden or drawn in software, and the pointer has not moved away then.
#[derive(Debug, Default)]
struct HeldPosition(Option<(f32, f32)>);

impl HeldPosition {
    fn observe(&mut self, visible: Option<(f32, f32)>) -> Option<(f32, f32)> {
        if visible.is_some() {
            self.0 = visible;
        }
        self.0
    }
}

/// A hardware cursor plane of the graphics card opened as `fd`.
struct CursorPlane {
    fd: c_int,
    id: u32,
    /// The ids its [`PLANE_PROPS`] have on this card.
    props: [u32; PLANE_PROPS.len()],
}

/// The properties read of a cursor plane. Real cards have no hot spot.
const PLANE_PROPS: [&str; 6] = ["FB_ID", "CRTC_ID", "CRTC_X", "CRTC_Y", "HOTSPOT_X", "HOTSPOT_Y"];

/// How large a display was when its card was last asked.
struct CrtcSize {
    card: c_int,
    crtc_id: u32,
    size: (f32, f32),
    asked: std::time::Instant,
}

struct DrmCursorReader {
    /// The cards with cursor planes. A laptop with two may show the desktop
    /// on either, and a second display can hang on the other one.
    cards: Vec<c_int>,
    planes: Vec<CursorPlane>,
    /// Index of the plane that showed the cursor last.
    last: std::sync::atomic::AtomicUsize,
    held: parking_lot::Mutex<HeldPosition>,
    crtc_size_cache: parking_lot::Mutex<Option<CrtcSize>>,
    /// Pixel size of the display the cursor was last seen on.
    cursor_output: parking_lot::Mutex<Option<(f32, f32)>>,
    get_obj_props: unsafe extern "C" fn(c_int, u32, u32) -> *mut DrmModeObjectProperties,
    free_obj_props: unsafe extern "C" fn(*mut DrmModeObjectProperties),
    get_crtc: Option<unsafe extern "C" fn(c_int, u32) -> *mut DrmModeCrtc>,
    free_crtc: Option<unsafe extern "C" fn(*mut DrmModeCrtc)>,
}

unsafe impl Send for DrmCursorReader {}
unsafe impl Sync for DrmCursorReader {}

impl DrmCursorReader {
    fn try_open() -> Option<Self> {
        unsafe {
            let lib_name = CString::new("libdrm.so.2").ok()?;
            let handle = libc::dlopen(lib_name.as_ptr(), libc::RTLD_LAZY);
            if handle.is_null() {
                return None;
            }

            let sym = |name: &str| -> *mut c_void {
                let cs = CString::new(name).unwrap();
                libc::dlsym(handle, cs.as_ptr())
            };

            let set_cap_ptr = sym("drmSetClientCap");
            let get_planes_ptr = sym("drmModeGetPlaneResources");
            let free_planes_ptr = sym("drmModeFreePlaneResources");
            let get_obj_props_ptr = sym("drmModeObjectGetProperties");
            let free_obj_props_ptr = sym("drmModeFreeObjectProperties");
            let get_prop_ptr = sym("drmModeGetProperty");
            let free_prop_ptr = sym("drmModeFreeProperty");
            let get_crtc_ptr = sym("drmModeGetCrtc");
            let free_crtc_ptr = sym("drmModeFreeCrtc");
            let drop_master_ptr = sym("drmDropMaster");

            if set_cap_ptr.is_null()
                || get_planes_ptr.is_null()
                || get_obj_props_ptr.is_null()
                || free_obj_props_ptr.is_null()
                || get_prop_ptr.is_null()
                || free_prop_ptr.is_null()
            {
                return None;
            }

            type SetCapFn = unsafe extern "C" fn(c_int, u64, u64) -> c_int;
            type GetPlanesFn = unsafe extern "C" fn(c_int) -> *mut DrmModePlaneRes;
            type FreePlanesFn = unsafe extern "C" fn(*mut DrmModePlaneRes);

            let set_cap: SetCapFn = std::mem::transmute(set_cap_ptr);
            let get_planes: GetPlanesFn = std::mem::transmute(get_planes_ptr);
            let free_planes: FreePlanesFn = std::mem::transmute(free_planes_ptr);
            let get_obj_props: unsafe extern "C" fn(c_int, u32, u32) -> *mut DrmModeObjectProperties =
                std::mem::transmute(get_obj_props_ptr);
            let free_obj_props: unsafe extern "C" fn(*mut DrmModeObjectProperties) =
                std::mem::transmute(free_obj_props_ptr);
            let get_prop: unsafe extern "C" fn(c_int, u32) -> *mut DrmModePropertyRes =
                std::mem::transmute(get_prop_ptr);
            let free_prop: unsafe extern "C" fn(*mut DrmModePropertyRes) =
                std::mem::transmute(free_prop_ptr);
            let (get_crtc, free_crtc) = if get_crtc_ptr.is_null() || free_crtc_ptr.is_null() {
                (None, None)
            } else {
                (
                    Some(std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(c_int, u32) -> *mut DrmModeCrtc,
                    >(get_crtc_ptr)),
                    Some(std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut DrmModeCrtc),
                    >(free_crtc_ptr)),
                )
            };

            let mut paths: Vec<_> = std::fs::read_dir("/dev/dri").ok()?.flatten().map(|e| e.path()).collect();
            paths.retain(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("card")));
            paths.sort();
            let (mut cards, mut cursor_planes) = (Vec::new(), Vec::new());
            for card_path in paths {
                let Ok(cpath) = CString::new(card_path.into_os_string().into_encoded_bytes()) else { continue };
                let fd = libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
                if fd < 0 {
                    continue;
                }
                // Whoever opens an unused card first owns its displays, and a
                // desktop that wants to use it later could not.
                if !drop_master_ptr.is_null() {
                    let drop_master: unsafe extern "C" fn(c_int) -> c_int = std::mem::transmute(drop_master_ptr);
                    drop_master(fd);
                }
                // DRM_CLIENT_CAP_UNIVERSAL_PLANES = 2, DRM_CLIENT_CAP_ATOMIC = 3
                let _ = set_cap(fd, 2, 1);
                let _ = set_cap(fd, 3, 1);

                let before = cursor_planes.len();
                let pres = get_planes(fd);
                let count = if pres.is_null() { 0 } else { (*pres).count_planes as usize };
                for i in 0..count {
                    let id = *(*pres).planes.add(i);
                    let props = get_obj_props(fd, id, DRM_MODE_OBJECT_PLANE);
                    if props.is_null() {
                        continue;
                    }
                    let mut plane = CursorPlane { fd, id, props: [0; PLANE_PROPS.len()] };
                    let mut is_cursor = false;
                    for j in 0..(*props).count_props as usize {
                        let prop_id = *(*props).props.add(j);
                        let pr = get_prop(fd, prop_id);
                        if pr.is_null() {
                            continue;
                        }
                        let name = std::ffi::CStr::from_ptr((*pr).name.as_ptr()).to_bytes();
                        // DRM_PLANE_TYPE_CURSOR = 2
                        is_cursor |= name == b"type" && *(*props).prop_values.add(j) == 2;
                        if let Some(k) = PLANE_PROPS.iter().position(|p| p.as_bytes() == name) {
                            plane.props[k] = prop_id;
                        }
                        free_prop(pr);
                    }
                    free_obj_props(props);
                    if is_cursor {
                        cursor_planes.push(plane);
                    }
                }
                if !pres.is_null() && !free_planes_ptr.is_null() {
                    free_planes(pres);
                }
                if cursor_planes.len() > before {
                    cards.push(fd);
                } else {
                    libc::close(fd);
                }
            }
            (!cards.is_empty()).then(|| Self {
                cards,
                planes: cursor_planes,
                last: Default::default(),
                held: Default::default(),
                crtc_size_cache: Default::default(),
                cursor_output: Default::default(),
                get_obj_props,
                free_obj_props,
                get_crtc,
                free_crtc,
            })
        }
    }

    fn crtc_size(&self, card: c_int, crtc_id: u32) -> (f32, f32) {
        let mut cache = self.crtc_size_cache.lock();
        // Asked again every second: the resolution can change.
        let known = cache.as_ref().filter(|c| (c.card, c.crtc_id) == (card, crtc_id));
        if let Some(known) = known.filter(|c| c.asked.elapsed().as_secs() < 1) {
            return known.size;
        }
        let (Some(get_crtc), Some(free_crtc)) = (self.get_crtc, self.free_crtc) else {
            return FALLBACK_CRTC_SIZE;
        };
        let size = unsafe {
            let crtc = get_crtc(card, crtc_id);
            if crtc.is_null() {
                return FALLBACK_CRTC_SIZE;
            }
            let size = ((*crtc).width as f32, (*crtc).height as f32);
            free_crtc(crtc);
            size
        };
        if size.0 < 1.0 || size.1 < 1.0 {
            return FALLBACK_CRTC_SIZE;
        }
        *cache = Some(CrtcSize { card, crtc_id, size, asked: std::time::Instant::now() });
        size
    }

    /// Returns the pointer position, holding the last known one while no cursor plane has a
    /// framebuffer attached. Returns `None` only before any position has been seen.
    fn query_cursor(&self) -> Option<(f32, f32)> {
        use std::sync::atomic::Ordering::Relaxed;
        // The plane that had it last is asked first, and the others only
        // when it has none: each answer holds up the desktop for a moment.
        let last = self.last.load(Relaxed);
        let others = (0..self.planes.len()).filter(|&i| i != last);
        let visible = std::iter::once(last).chain(others).find_map(|i| {
            let at = self.cursor_on(self.planes.get(i)?)?;
            self.last.store(i, Relaxed);
            Some(at)
        });
        self.held.lock().observe(visible)
    }

    /// Where `plane` shows the cursor, if it does.
    fn cursor_on(&self, plane: &CursorPlane) -> Option<(f32, f32)> {
        let mut values = [0u64; PLANE_PROPS.len()];
        unsafe {
            let props = (self.get_obj_props)(plane.fd, plane.id, DRM_MODE_OBJECT_PLANE);
            if props.is_null() {
                return None;
            }
            for j in 0..(*props).count_props as usize {
                let id = *(*props).props.add(j);
                if let Some(k) = plane.props.iter().position(|&p| p == id) {
                    values[k] = *(*props).prop_values.add(j);
                }
            }
            (self.free_obj_props)(props);
        }
        let [fb, crtc, position @ ..] = values;
        if fb == 0 {
            return None;
        }
        // Signed values are stored sign-extended to 64 bits.
        let [x, y, hot_x, hot_y] = position.map(|v| v as i32);
        let size = if crtc != 0 { self.crtc_size(plane.fd, crtc as u32) } else { FALLBACK_CRTC_SIZE };
        *self.cursor_output.lock() = (crtc != 0).then_some(size);
        Some(cursor_tip_normalized(x, y, (hot_x, hot_y), size))
    }
}
impl Drop for DrmCursorReader {
    fn drop(&mut self) {
        for &fd in &self.cards {
            unsafe { libc::close(fd) };
        }
    }
}

/// Mouse buttons read from evdev pointer devices, for click detection on
/// native Wayland, where nothing else reports them. Works only when the
/// user may read `/dev/input` (the `input` group). Devices with letter keys
/// are never opened, and of a mouse nothing but its buttons is asked for.
struct EvdevButtons {
    devices: Vec<(std::path::PathBuf, std::fs::File)>,
    last_scan: Option<std::time::Instant>,
    /// Left, right, middle, side.
    down: [bool; 4],
}

impl EvdevButtons {
    const EV_KEY: u16 = 1;
    const SYN_DROPPED: (u16, u16) = (0, 3);
    const BTN_LEFT: u16 = 0x110;
    /// Bytes of a bitmap with every key and button.
    const KEY_BYTES: usize = 96;
    const KEY_Q: usize = 16;
    const KEY_M: usize = 50;
    /// How often to look for newly connected mice.
    const RESCAN: std::time::Duration = std::time::Duration::from_secs(10);

    fn new() -> Self {
        let mut buttons = Self { devices: Vec::new(), last_scan: None, down: [false; 4] };
        buttons.scan();
        buttons
    }

    /// Whether a device has mouse buttons and no letter keys, by its
    /// `capabilities/key` in sysfs: words of 64 keys each, the last ones first.
    fn is_pointer(capabilities: &str) -> bool {
        let words: Vec<_> = capabilities.split_whitespace().rev().map(|w| u64::from_str_radix(w, 16).unwrap_or(0)).collect();
        let has = |code: usize| words.get(code / 64).is_some_and(|w| w & (1 << (code % 64)) != 0);
        has(Self::BTN_LEFT as usize) && !(Self::KEY_Q..=Self::KEY_M).any(has)
    }

    /// Asks the kernel to queue nothing but mouse buttons. A fast mouse fills
    /// the queue with movement between two polls, and clicks get lost.
    fn only_buttons(device: &std::fs::File) {
        use std::os::fd::AsRawFd;
        #[repr(C)]
        struct InputMask {
            kind: u32,
            bytes: u32,
            codes: u64,
        }
        let mut buttons = [0u8; Self::KEY_BYTES];
        for code in (Self::BTN_LEFT as usize..).take(5) {
            buttons[code / 8] |= 1 << (code % 8);
        }
        const EV_REL_ABS_MSC: [u32; 3] = [2, 3, 4];
        let masks = EV_REL_ABS_MSC.map(|kind| (kind, &[0u8; 8][..]));
        for (kind, codes) in masks.into_iter().chain([(Self::EV_KEY as u32, &buttons[..])]) {
            let mask = InputMask { kind, bytes: codes.len() as u32, codes: codes.as_ptr() as u64 };
            // EVIOCSMASK. Without it (before Linux 4.4) all events come.
            let request = (1u64 << 30) | ((size_of::<InputMask>() as u64) << 16) | ((b'E' as u64) << 8) | 0x93;
            unsafe { libc::ioctl(device.as_raw_fd(), request as _, &mask) };
        }
    }

    /// Slot in `down` of a button.
    fn slot(code: u16) -> Option<usize> {
        match code.wrapping_sub(Self::BTN_LEFT) {
            n @ 0..=2 => Some(n as usize),
            3 | 4 => Some(3),
            _ => None,
        }
    }

    /// The buttons a device has down right now.
    fn held(device: &std::fs::File) -> [bool; 4] {
        use std::os::fd::AsRawFd;
        // EVIOCGKEY
        let request = (2u64 << 30) | ((Self::KEY_BYTES as u64) << 16) | ((b'E' as u64) << 8) | 0x18;
        let mut bits = [0u8; Self::KEY_BYTES];
        let mut down = [false; 4];
        if unsafe { libc::ioctl(device.as_raw_fd(), request as _, bits.as_mut_ptr()) } > 0 {
            for code in (Self::BTN_LEFT..).take(5) {
                if let Some(slot) = Self::slot(code) {
                    down[slot] |= bits[code as usize / 8] & (1 << (code % 8)) != 0;
                }
            }
        }
        down
    }

    fn scan(&mut self) {
        use std::os::unix::fs::OpenOptionsExt;
        self.last_scan = Some(std::time::Instant::now());
        let Ok(dir) = std::fs::read_dir("/dev/input") else { return };
        for entry in dir.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()).filter(|n| n.starts_with("event")) else { continue };
            if self.devices.iter().any(|(p, _)| *p == path) {
                continue;
            }
            let keys = std::fs::read_to_string(format!("/sys/class/input/{name}/device/capabilities/key"));
            if !keys.is_ok_and(|k| Self::is_pointer(&k)) {
                continue;
            }
            let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&path)
            else {
                continue;
            };
            Self::only_buttons(&file);
            self.devices.push((path, file));
        }
    }

    /// Applies pending events and returns which buttons are down, counting
    /// a press released before this poll as down once so no click is lost.
    fn poll(&mut self) -> [bool; 4] {
        use std::io::Read;
        if self.last_scan.is_none_or(|t| t.elapsed() > Self::RESCAN) {
            self.scan();
        }
        // struct input_event on 64-bit Linux: timeval, type, code, value.
        const EVENT: usize = 24;
        let mut buf = [0u8; EVENT * 64];
        let down = &mut self.down;
        let mut pressed = [false; 4];
        let mut unplugged = false;
        self.devices.retain_mut(|(_, file)| loop {
            match file.read(&mut buf) {
                Ok(0) => {
                    unplugged = true;
                    return false;
                }
                Ok(n) => {
                    for ev in buf[..n].as_chunks::<EVENT>().0 {
                        let kind = u16::from_ne_bytes([ev[16], ev[17]]);
                        let code = u16::from_ne_bytes([ev[18], ev[19]]);
                        let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
                        if (kind, code) == Self::SYN_DROPPED {
                            // The queue was full, and a release may be lost.
                            *down = Self::held(file);
                        }
                        let Some(slot) = Self::slot(code).filter(|_| kind == Self::EV_KEY) else { continue };
                        if value != 2 {
                            down[slot] = value != 0;
                            pressed[slot] |= value != 0;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => {
                    unplugged = true;
                    return false;
                }
            }
        });
        // What was held on it will never be let go.
        if unplugged {
            self.down = [false; 4];
        }
        std::array::from_fn(|i| self.down[i] || pressed[i])
    }
}

pub struct CursorTracker {
    samples: [CursorSample; CURSOR_HISTORY_CAP],
    head: usize,
    len: usize,
    vel_x: f32,
    vel_y: f32,
    prev_left_down: bool,
    prev_right_down: bool,
    last_left_click_ms: u64,
    last_shake_ms: u64,
    /// When the pointer turned round lately, the way it goes (0 before it is
    /// known), how far it got that way, and where it turned last.
    shake_reversals: Vec<u64>,
    prev_dx_sign: i8,
    extreme_x: f32,
    last_turn_x: f32,
    ripples: Vec<ClickRipple>,
    keystrokes: Vec<KeystrokeOverlay>,
    /// Dwell tracking for smart auto-zoom when user focuses in a small region
    dwell_anchor: (f32, f32),
    dwell_start_ms: u64,
    last_motion_ms: u64,
    drm_cursor: Option<DrmCursorReader>,
    x11_conn: Option<X11CursorConn>,
    buttons: parking_lot::Mutex<EvdevButtons>,
}

struct X11CursorConn {
    xlib: Xlib,
    display: *mut x11_dl::xlib::Display,
    root: x11_dl::xlib::Window,
    screen_w: f32,
    screen_h: f32,
}

unsafe impl Send for X11CursorConn {}

impl X11CursorConn {
    fn try_open() -> Option<Self> {
        unsafe {
            let xlib = Xlib::open().ok()?;
            let display = (xlib.XOpenDisplay)(ptr::null());
            if display.is_null() {
                return None;
            }
            let screen = (xlib.XDefaultScreen)(display);
            let root = (xlib.XRootWindow)(display, screen);
            let w = (xlib.XDisplayWidth)(display, screen).max(1) as f32;
            let h = (xlib.XDisplayHeight)(display, screen).max(1) as f32;
            Some(Self {
                xlib,
                display,
                root,
                screen_w: w,
                screen_h: h,
            })
        }
    }

    fn query_pointer(&self, keys: Keys) -> Option<(f32, f32, SystemInputState)> {
        unsafe {
            let mut root_ret = 0;
            let mut child_ret = 0;
            let mut root_x = 0;
            let mut root_y = 0;
            let mut win_x = 0;
            let mut win_y = 0;
            let mut mask: c_uint = 0;
            let ok = (self.xlib.XQueryPointer)(
                self.display,
                self.root,
                &mut root_ret,
                &mut child_ret,
                &mut root_x,
                &mut root_y,
                &mut win_x,
                &mut win_y,
                &mut mask,
            );
            if ok == 0 {
                return None;
            }
            let nx = (root_x as f32 / self.screen_w).clamp(0.0, 1.0);
            let ny = (root_y as f32 / self.screen_h).clamp(0.0, 1.0);

            // The modifiers come with the pointer; other keys are only looked
            // at on request.
            let mut keymap: [c_char; 32] = [0; 32];
            if keys != Keys::None {
                (self.xlib.XQueryKeymap)(self.display, keymap.as_mut_ptr());
            }
            let is_down = |key: u32| {
                let byte = keymap.get(key as usize / 8).map_or(0, |b| *b as u8);
                byte & (1 << (key % 8)) != 0
            };
            const SHIFT_CTRL_ALT_SUPER: [u32; 8] = [50, 62, 37, 105, 64, 108, 133, 134];
            let active_keycode = match keys {
                Keys::None => None,
                Keys::Only(key) => Some(key).filter(|&k| is_down(k)),
                Keys::Any => (9..255).find(|k| !SHIFT_CTRL_ALT_SUPER.contains(k) && is_down(*k)),
            };

            let state = SystemInputState {
                left_down: (mask & (1 << 8)) != 0,
                middle_down: (mask & (1 << 9)) != 0,
                right_down: (mask & (1 << 10)) != 0,
                side_down: (mask & ((1 << 11) | (1 << 12))) != 0,
                shift_down: (mask & (1 << 0)) != 0,
                ctrl_down: (mask & (1 << 2)) != 0,
                alt_down: (mask & (1 << 3)) != 0,
                super_down: (mask & (1 << 6)) != 0,
                active_keycode: active_keycode.unwrap_or(0),
            };

            Some((nx, ny, state))
        }
    }
}

impl Drop for X11CursorConn {
    fn drop(&mut self) {
        unsafe {
            if !self.display.is_null() {
                (self.xlib.XCloseDisplay)(self.display);
            }
        }
    }
}

impl Default for CursorTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorTracker {
    pub fn new() -> Self {
        let drm_cursor = DrmCursorReader::try_open();
        // Never open or poll XWayland (`XQueryPointer`) when DRM hardware cursor plane is
        // available on Wayland, because rootless XWayland blocks synchronous X11 requests
        // when native Wayland windows have focus.
        let x11_conn = if drm_cursor.is_some() {
            None
        } else {
            X11CursorConn::try_open()
        };
        Self {
            drm_cursor,
            x11_conn,
            buttons: parking_lot::Mutex::new(EvdevButtons::new()),
            ..Self::without_input()
        }
    }

    /// A tracker that only knows what it is told.
    fn without_input() -> Self {
        Self {
            samples: [CursorSample::default(); CURSOR_HISTORY_CAP],
            head: 0,
            len: 0,
            vel_x: 0.0,
            vel_y: 0.0,
            prev_left_down: false,
            prev_right_down: false,
            last_left_click_ms: 0,
            last_shake_ms: 0,
            shake_reversals: Vec::with_capacity(8),
            prev_dx_sign: 0,
            extreme_x: 0.5,
            last_turn_x: 0.5,
            ripples: Vec::with_capacity(CLICK_RIPPLE_CAP),
            keystrokes: Vec::with_capacity(KEYSTROKE_HUD_CAP),
            dwell_anchor: (0.5, 0.5),
            dwell_start_ms: 0,
            last_motion_ms: 0,
            drm_cursor: None,
            x11_conn: None,
            buttons: parking_lot::Mutex::new(EvdevButtons { devices: Vec::new(), last_scan: None, down: [false; 4] }),
        }
    }

    /// Where the pointer is, from the hardware cursor plane (works over all
    /// Wayland and XWayland windows) or, without one, from X11, and which
    /// buttons are down. The position is `None` while nothing knows it.
    pub fn poll_system_input(&self, keys: Keys) -> (Option<(f32, f32)>, SystemInputState) {
        let plane = self.drm_cursor.as_ref().and_then(|drm| drm.query_cursor());
        let (at, mut state) = match (plane, &self.x11_conn) {
            (Some(at), _) => (Some(at), SystemInputState::default()),
            (None, Some(x11)) => {
                x11.query_pointer(keys).map_or((None, Default::default()), |(x, y, state)| (Some((x, y)), state))
            }
            (None, None) => (None, SystemInputState::default()),
        };
        let [left, right, middle, side] = self.buttons.lock().poll();
        state.left_down |= left;
        state.right_down |= right;
        state.middle_down |= middle;
        state.side_down |= side;
        (at, state)
    }

    /// Starts anew after a rest: what was clicked or moved while nobody was
    /// looking is not happening now.
    pub fn restart(&mut self) {
        let held = {
            let mut buttons = self.buttons.lock();
            buttons.poll();
            buttons.down
        };
        (self.prev_left_down, self.prev_right_down) = (held[0], held[1]);
        (self.vel_x, self.vel_y) = (0.0, 0.0);
        self.len = 0;
        self.prev_dx_sign = 0;
        self.shake_reversals.clear();
    }

    /// Whether mouse clicks are detected on native Wayland windows too.
    pub fn reads_mouse_buttons(&self) -> bool {
        !self.buttons.lock().devices.is_empty()
    }

    /// Whether keys are seen while another app has the keyboard. Wayland
    /// shows them to that app only.
    pub fn reads_keys(&self) -> bool {
        self.x11_conn.is_some() && std::env::var_os("WAYLAND_DISPLAY").is_none()
    }

    /// Whether clicks in other apps are seen, in whichever way.
    pub fn sees_clicks(&self) -> bool {
        self.reads_mouse_buttons() || self.reads_keys()
    }

    /// Pixel size of the display the hardware cursor is on, when the DRM
    /// cursor plane is readable.
    pub fn cursor_output_size(&self) -> Option<(f32, f32)> {
        *self.drm_cursor.as_ref()?.cursor_output.lock()
    }

    /// Whether a real pointer source (DRM cursor plane or X11) was opened.
    pub fn has_live_source(&self) -> bool {
        self.drm_cursor.is_some() || self.x11_conn.is_some()
    }

    /// Notices a deliberate shake of the pointer from side to side: three
    /// turns within 380 ms, each after a swing of a few percent of the screen.
    /// Circling something to point at it is slower, and with a button down it
    /// is drawing or selecting.
    fn detect_cursor_shake(&mut self, now_ms: u64, x: f32, button_down: bool) -> bool {
        const SWING: std::ops::RangeInclusive<f32> = 0.03..=0.4;
        /// Less than this back from the furthest point is not a turn.
        const NOISE: f32 = 0.004;
        if self.prev_dx_sign == 0 || button_down {
            self.shake_reversals.clear();
            (self.prev_dx_sign, self.extreme_x, self.last_turn_x) = (1, x, x);
            return false;
        }
        let ahead = (x - self.extreme_x) * f32::from(self.prev_dx_sign);
        if ahead > 0.0 {
            self.extreme_x = x;
        }
        if ahead > -NOISE {
            return false;
        }
        let swing = (self.extreme_x - self.last_turn_x).abs();
        (self.last_turn_x, self.extreme_x) = (self.extreme_x, x);
        self.prev_dx_sign = -self.prev_dx_sign;
        if !SWING.contains(&swing) {
            self.shake_reversals.clear();
            return false;
        }
        self.shake_reversals.push(now_ms);
        self.shake_reversals.retain(|t| now_ms.saturating_sub(*t) <= 380);
        let shaken = self.shake_reversals.len() >= 3 && now_ms.saturating_sub(self.last_shake_ms) > 850;
        if shaken {
            self.shake_reversals.clear();
            self.last_shake_ms = now_ms;
        }
        shaken
    }

    /// Push a new cursor observation and step the critically-damped 2D spring filter in O(1) time.
    pub fn update(
        &mut self,
        timestamp_ms: u64,
        raw_x: f32,
        raw_y: f32,
        left_down: bool,
        right_down: bool,
        cfg: &CursorConfig,
    ) -> (CursorSample, bool) {
        let inp = SystemInputState {
            left_down,
            right_down,
            ..Default::default()
        };
        self.update_with_input(timestamp_ms, raw_x, raw_y, inp, cfg)
    }

    pub fn update_with_input(
        &mut self,
        timestamp_ms: u64,
        raw_x: f32,
        raw_y: f32,
        inp: SystemInputState,
        cfg: &CursorConfig,
    ) -> (CursorSample, bool) {
        let prev = self.latest().unwrap_or(CursorSample {
            timestamp_ms,
            raw_x,
            raw_y,
            smooth_x: raw_x,
            smooth_y: raw_y,
            ..Default::default()
        });

        let dt =
            ((timestamp_ms.saturating_sub(prev.timestamp_ms)) as f32 / 1000.0).clamp(0.001, 0.05);

        let raw_delta = ((raw_x - prev.raw_x).powi(2) + (raw_y - prev.raw_y).powi(2)).sqrt();
        if raw_delta > 0.0015 {
            self.last_motion_ms = timestamp_ms;
        }

        let button_down = inp.left_down || inp.right_down || inp.middle_down;
        let shake_gesture = self.detect_cursor_shake(timestamp_ms, raw_x, button_down);

        let (smooth_x, smooth_y) = if cfg.smoothing_enabled {
            let k = cfg.smoothing_stiffness.clamp(20.0, 600.0);
            let c = 2.0 * k.sqrt();
            let ax = -k * (prev.smooth_x - raw_x) - c * self.vel_x;
            let ay = -k * (prev.smooth_y - raw_y) - c * self.vel_y;
            self.vel_x += ax * dt;
            self.vel_y += ay * dt;
            (
                (prev.smooth_x + self.vel_x * dt).clamp(0.0, 1.0),
                (prev.smooth_y + self.vel_y * dt).clamp(0.0, 1.0),
            )
        } else {
            self.vel_x = (raw_x - prev.raw_x) / dt;
            self.vel_y = (raw_y - prev.raw_y) / dt;
            (raw_x.clamp(0.0, 1.0), raw_y.clamp(0.0, 1.0))
        };

        let speed = (self.vel_x * self.vel_x + self.vel_y * self.vel_y).sqrt();

        let left_rising = inp.left_down && !self.prev_left_down;
        let right_rising = inp.right_down && !self.prev_right_down;
        let clicked_now = left_rising || right_rising;

        let mut double_clicked = false;
        if left_rising {
            if self.last_left_click_ms > 0
                && timestamp_ms.saturating_sub(self.last_left_click_ms) <= 320
            {
                double_clicked = true;
            }
            self.last_left_click_ms = timestamp_ms;
        }

        if clicked_now {
            self.last_motion_ms = timestamp_ms;
            if self.ripples.len() >= CLICK_RIPPLE_CAP {
                self.ripples.remove(0);
            }
            self.ripples.push(ClickRipple {
                x: raw_x,
                y: raw_y,
                start_ms: timestamp_ms,
                is_right_click: inp.right_down && !inp.left_down,
            });
        }
        self.prev_left_down = inp.left_down;
        self.prev_right_down = inp.right_down;

        self.ripples
            .retain(|r| timestamp_ms.saturating_sub(r.start_ms) < 650);
        self.keystrokes
            .retain(|k| timestamp_ms.saturating_sub(k.start_ms) < k.duration_ms);

        // Where it lies when somebody starts looking, it did not just arrive.
        if self.len == 0 {
            self.dwell_anchor = (smooth_x, smooth_y);
        }
        let dist_from_anchor = ((smooth_x - self.dwell_anchor.0).powi(2)
            + (smooth_y - self.dwell_anchor.1).powi(2))
        .sqrt();
        if dist_from_anchor > 0.055 {
            self.dwell_anchor = (smooth_x, smooth_y);
            self.dwell_start_ms = timestamp_ms;
        }

        let sample = CursorSample {
            timestamp_ms,
            raw_x,
            raw_y,
            smooth_x,
            smooth_y,
            speed,
            left_down: inp.left_down,
            right_down: inp.right_down,
            middle_down: inp.middle_down,
            side_down: inp.side_down,
            ctrl_down: inp.ctrl_down,
            alt_down: inp.alt_down,
            shift_down: inp.shift_down,
            super_down: inp.super_down,
            active_keycode: inp.active_keycode,
            double_clicked,
            shake_gesture,
        };

        self.samples[self.head] = sample;
        self.head = (self.head + 1) % CURSOR_HISTORY_CAP;
        if self.len < CURSOR_HISTORY_CAP {
            self.len += 1;
        }

        (sample, clicked_now)
    }

    pub fn push_keystroke(&mut self, label: impl Into<String>, timestamp_ms: u64) {
        if self.keystrokes.len() >= KEYSTROKE_HUD_CAP {
            self.keystrokes.remove(0);
        }
        self.keystrokes.push(KeystrokeOverlay {
            label: label.into(),
            start_ms: timestamp_ms,
            duration_ms: 1600,
        });
    }

    pub fn latest(&self) -> Option<CursorSample> {
        if self.len == 0 {
            return None;
        }
        let idx = (self.head + CURSOR_HISTORY_CAP - 1) % CURSOR_HISTORY_CAP;
        Some(self.samples[idx])
    }

    pub fn recent_trail(&self, count: usize) -> Vec<CursorSample> {
        let n = count.min(self.len).min(32);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let idx = (self.head + CURSOR_HISTORY_CAP - 1 - i) % CURSOR_HISTORY_CAP;
            out.push(self.samples[idx]);
        }
        out
    }

    pub fn active_ripples(&self) -> &[ClickRipple] {
        &self.ripples
    }

    pub fn active_keystrokes(&self) -> &[KeystrokeOverlay] {
        &self.keystrokes
    }

    pub fn dwell_duration_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.dwell_start_ms)
    }

    /// When the pointer last moved or clicked, if it ever did.
    pub fn last_motion_ms(&self) -> Option<u64> {
        (self.last_motion_ms != 0).then_some(self.last_motion_ms)
    }

    pub fn idle_since_motion_ms(&self, now_ms: u64) -> u64 {
        if self.last_motion_ms == 0 {
            0
        } else {
            now_ms.saturating_sub(self.last_motion_ms)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_tip_uses_crtc_size_instead_of_1080p() {
        let (x, y) = cursor_tip_normalized(1280, 720, (0, 0), (2560.0, 1440.0));
        assert!((x - 0.5).abs() < 1e-6);
        assert!((y - 0.5).abs() < 1e-6);
    }

    #[test]
    fn cursor_tip_adds_hotspot_to_plane_origin() {
        let (x, y) = cursor_tip_normalized(100, 200, (12, 12), (1000.0, 1000.0));
        assert!((x - 0.112).abs() < 1e-6);
        assert!((y - 0.212).abs() < 1e-6);
    }

    #[test]
    fn cursor_tip_clamps_planes_partly_off_screen() {
        assert_eq!(
            cursor_tip_normalized(-8, -8, (0, 0), (1920.0, 1080.0)),
            (0.0, 0.0)
        );
        assert_eq!(
            cursor_tip_normalized(1950, 1100, (0, 0), (1920.0, 1080.0)),
            (1.0, 1.0)
        );
        // A hotspot can bring a plane that starts off-screen back onto it.
        let (x, _) = cursor_tip_normalized(-4, 0, (14, 0), (1000.0, 1000.0));
        assert!((x - 0.01).abs() < 1e-6);
    }

    #[test]
    fn a_click_during_a_rest_is_not_news() {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) }, 0);
        let [mouse, mut hand] = fds.map(|fd| unsafe { std::fs::File::from_raw_fd(fd) });
        let mut press = |button: u16, value: i32| {
            let mut event = [0u8; 24];
            event[16..18].copy_from_slice(&EvdevButtons::EV_KEY.to_ne_bytes());
            event[18..20].copy_from_slice(&(EvdevButtons::BTN_LEFT + button).to_ne_bytes());
            event[20..].copy_from_slice(&value.to_ne_bytes());
            hand.write_all(&event).unwrap();
        };
        let mut tracker = CursorTracker::without_input();
        *tracker.buttons.lock() = EvdevButtons {
            devices: vec![("a mouse".into(), mouse)],
            last_scan: Some(std::time::Instant::now()),
            down: [false; 4],
        };
        let middle = 2;
        press(middle, 1);
        press(middle, 0);
        assert!(tracker.buttons.lock().poll()[2], "a quick click counts while somebody looks");
        press(middle, 1);
        press(middle, 0);
        press(0, 1);
        tracker.restart();
        assert_eq!(tracker.buttons.lock().poll(), [true, false, false, false], "only what is still held");
        // The position starts where the cursor is, not where it was.
        let cfg = CursorConfig::default();
        tracker.update(1000, 0.1, 0.1, false, false, &cfg);
        tracker.restart();
        let sample = tracker.update(9000, 0.8, 0.8, false, false, &cfg).0;
        assert!((sample.smooth_x - 0.8).abs() < 1e-3, "{}", sample.smooth_x);
        // And it has been there for long: arriving somewhere is what zooms.
        assert!(tracker.dwell_duration_ms(9300) > 1000, "{}", tracker.dwell_duration_ms(9300));
    }

    #[test]
    fn hidden_cursor_holds_last_visible_position() {
        let mut held = HeldPosition::default();
        assert_eq!(held.observe(None), None);
        assert_eq!(held.observe(Some((0.25, 0.75))), Some((0.25, 0.75)));
        assert_eq!(held.observe(None), Some((0.25, 0.75)));
        assert_eq!(held.observe(None), Some((0.25, 0.75)));
        assert_eq!(held.observe(Some((0.5, 0.5))), Some((0.5, 0.5)));
    }

    #[test]
    fn only_devices_without_letters_are_opened() {
        // As in /sys/class/input/event*/device/capabilities/key.
        assert!(EvdevButtons::is_pointer("1f0000 0 0 0 0\n"), "a mouse");
        assert!(EvdevButtons::is_pointer("e520 30000 0 0 0 0\n"), "a touchpad");
        assert!(!EvdevButtons::is_pointer("402000007 ff803078f800d001 feffffdfffcfffff fffffffffffffffe\n"), "a keyboard");
        assert!(!EvdevButtons::is_pointer("1f0000 0 0 0 fffffffffffffffe\n"), "a keyboard with a mouse in it");
        assert!(!EvdevButtons::is_pointer("7fdb000000000000 0 0 0 0\n"), "a gamepad");
        assert!(!EvdevButtons::is_pointer("0\n") && !EvdevButtons::is_pointer(""));
    }

    #[test]
    fn a_button_does_not_stay_down_when_its_release_was_lost() {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) }, 0);
        let [mouse, mut hand] = fds.map(|fd| unsafe { std::fs::File::from_raw_fd(fd) });
        let mut send = |(kind, code): (u16, u16), value: i32| {
            let mut event = [0u8; 24];
            event[16..18].copy_from_slice(&kind.to_ne_bytes());
            event[18..20].copy_from_slice(&code.to_ne_bytes());
            event[20..].copy_from_slice(&value.to_ne_bytes());
            hand.write_all(&event).unwrap();
        };
        let left = (EvdevButtons::EV_KEY, EvdevButtons::BTN_LEFT);
        let now = std::time::Instant::now();
        let mut buttons = EvdevButtons { devices: vec![("a mouse".into(), mouse)], last_scan: Some(now), down: [false; 4] };
        send(left, 1);
        assert!(buttons.poll()[0] && buttons.poll()[0], "held");
        send(EvdevButtons::SYN_DROPPED, 0);
        buttons.poll();
        assert!(!buttons.poll()[0], "let go while the queue was full");
        send(left, 1);
        assert!(buttons.poll()[0], "the next click counts");
        drop(hand);
        buttons.poll();
        assert!(!buttons.poll()[0], "unplugged");
    }

    #[test]
    fn the_cursor_is_found_on_any_graphics_card() {
        use std::os::fd::IntoRawFd;
        use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
        /// The plane with the cursor, the size of its display, and how often
        /// a plane was asked.
        static SHOWN: AtomicU32 = AtomicU32::new(92);
        static SCALE: AtomicU32 = AtomicU32::new(4);
        static ASKED: AtomicU32 = AtomicU32::new(0);
        unsafe extern "C" fn ask(_card: c_int, plane: u32, _kind: u32) -> *mut DrmModeObjectProperties {
            ASKED.fetch_add(1, Relaxed);
            let values: [u64; 5] = if plane == SHOWN.load(Relaxed) { [2, 7, 60, 960, 270] } else { [2, 0, 0, 0, 0] };
            Box::into_raw(Box::new(DrmModeObjectProperties {
                count_props: 5,
                props: Box::into_raw(Box::new([10u32, 11, 12, 13, 14])).cast(),
                prop_values: Box::into_raw(Box::new(values)).cast(),
            }))
        }
        unsafe extern "C" fn forget(list: *mut DrmModeObjectProperties) {
            let list = unsafe { Box::from_raw(list) };
            drop(unsafe { Box::from_raw(list.props.cast::<[u32; 5]>()) });
            drop(unsafe { Box::from_raw(list.prop_values.cast::<[u64; 5]>()) });
        }
        unsafe extern "C" fn crtc(_card: c_int, crtc_id: u32) -> *mut DrmModeCrtc {
            let (width, height) = (480 * SCALE.load(Relaxed), 270 * SCALE.load(Relaxed));
            Box::into_raw(Box::new(DrmModeCrtc { crtc_id, buffer_id: 0, x: 0, y: 0, width, height, mode_valid: 1 }))
        }
        unsafe extern "C" fn forget_crtc(crtc: *mut DrmModeCrtc) {
            drop(unsafe { Box::from_raw(crtc) });
        }
        let cards = [(); 2].map(|_| std::fs::File::open("/dev/null").unwrap().into_raw_fd());
        let plane = |fd, id| CursorPlane { fd, id, props: [11, 12, 13, 14, 0, 0] };
        let reader = DrmCursorReader {
            planes: vec![plane(cards[0], 90), plane(cards[0], 91), plane(cards[1], 92)],
            cards: cards.to_vec(),
            last: Default::default(),
            held: Default::default(),
            crtc_size_cache: Default::default(),
            cursor_output: Default::default(),
            get_obj_props: ask,
            free_obj_props: forget,
            get_crtc: Some(crtc),
            free_crtc: Some(forget_crtc),
        };
        assert_eq!(reader.query_cursor(), Some((0.5, 0.25)));
        // From then on only the plane that shows it is asked.
        ASKED.store(0, Relaxed);
        assert_eq!(reader.query_cursor(), Some((0.5, 0.25)));
        assert_eq!(ASKED.load(Relaxed), 1);
        // It moves to a display of the other card.
        SHOWN.store(91, Relaxed);
        assert_eq!(reader.query_cursor(), Some((0.5, 0.25)));
        // Hidden, it is where it was.
        SHOWN.store(0, Relaxed);
        assert_eq!(reader.query_cursor(), Some((0.5, 0.25)));
        // A new resolution is noticed within a second.
        SHOWN.store(91, Relaxed);
        SCALE.store(8, Relaxed);
        reader.crtc_size_cache.lock().as_mut().unwrap().asked -= std::time::Duration::from_secs(1);
        assert_eq!(reader.query_cursor(), Some((0.25, 0.125)));
        assert_eq!(*reader.cursor_output.lock(), Some((3840.0, 2160.0)));
    }

    #[test]
    fn a_shake_is_noticed_and_other_movement_is_not() {
        use std::f32::consts::TAU;
        // Shakes counted in a second of movement, looked at 60 times.
        let shakes = |held: bool, x: &dyn Fn(f32) -> f32| {
            let mut tracker = CursorTracker::without_input();
            let state = SystemInputState { left_down: held, ..Default::default() };
            let looks = (0..90u64).map(|i| (1000 + i * 1000 / 60, x((i as f32 / 60.0 - 0.5).clamp(0.0, 1.0))));
            let mut sample = |(t, x)| tracker.update_with_input(t, x, 0.5, state, &CursorConfig::default()).0;
            looks.filter(|&at| sample(at).shake_gesture).count()
        };
        for (per_sec, width) in [(3.0, 0.1), (4.0, 0.05), (5.0, 0.2), (6.0, 0.3)] {
            let swing = move |t: f32| 0.5 + width / 2.0 * (TAU * per_sec * t).sin();
            assert_eq!(shakes(false, &swing), 1, "{per_sec} a second, {width} wide");
            assert_eq!(shakes(true, &swing), 0, "drawing or selecting");
        }
        assert_eq!(shakes(false, &|t| 0.5 + 0.05 * (TAU * 2.0 * t).sin()), 0, "circling something");
        assert_eq!(shakes(false, &|t| 0.1 + 0.7 * (TAU * t).sin().abs()), 0, "across the screen and back");
        assert_eq!(shakes(false, &|t| 0.5 + 0.004 * (TAU * 6.0 * t).sin()), 0, "a trembling hand");
    }
}
