//! The editor's time line: the whole take with its pictures and its sound,
//! what is left out of it and why, marks, and the camera's layouts.
//!
//! It only shows what it is given and tells the editor what the pointer did.
//! All times are take seconds (see `edit`).

use crate::edit::{Cut, Shown, Why};
use crate::gui::draw_rounded_rect;
use crate::scene::Scenes;
use crate::speech::Span;
use gtk4::cairo::{Context, FontSlant, FontWeight, Format, ImageSurface};
use gtk4::prelude::*;
use gtk4::{DrawingArea, EventControllerMotion, EventControllerScroll, EventControllerScrollFlags, GestureDrag};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Room at both ends for the trim handles.
const SIDE: f64 = 12.0;
const RULER: f64 = 22.0;
const PICTURES: f64 = 40.0;
const SOUND: f64 = 46.0;
const LANE_GAP: f64 = 5.0;
const LANE: f64 = 18.0;
/// The body: pictures and sound.
const BODY: f64 = PICTURES + SOUND;

/// Seconds of capture that share a thumbnail: captures have a picture that
/// can be decoded by itself this often.
pub const THUMB_SEC: f64 = 2.0;
/// Pixels of a thumbnail, twice what is shown on a standard display.
pub const THUMB_H: usize = 80;
/// Kept at once: about 20 MB.
const MOST_THUMBS: usize = 500;

/// Pixels that a cut needs so that a press can be meant for one of its edges,
/// and so that a click can be meant for it. In a long take most have fewer.
const AIMED: f64 = 16.0;
const SEEN: f64 = 6.0;
/// Pixels to move before a click becomes a drag.
const SLACK: f64 = 3.0;

const AMBER: (f64, f64, f64) = (0.98, 0.75, 0.14);
const LAVENDER: (f64, f64, f64) = (0.65, 0.71, 0.99);

fn tint(why: Why) -> (f64, f64, f64) {
    match why {
        Why::Pause => (0.62, 0.68, 0.77),
        Why::Retake => (0.77, 0.62, 0.99),
        Why::Hand => (0.98, 0.44, 0.52),
    }
}

/// What can be dragged.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Grip {
    Start,
    End,
    CutStart(Cut),
    CutEnd(Cut),
    /// The change to this layout.
    Layout(usize),
}

/// What the pointer did.
#[derive(Debug, Clone, Copy)]
pub enum Act {
    /// Show this moment.
    Seek(f64),
    Select(Option<Span>),
    /// Select the line being said here.
    SelectLine(f64),
    PutBack(Cut, f64),
    /// A grip was dragged here; `true` when it was let go.
    Drag(Grip, f64, bool),
    /// Another part is in view, so other pictures may be missing.
    Look,
}

/// What is being dragged.
#[derive(Clone, Copy, PartialEq)]
enum Held {
    Playhead,
    Grip(Grip),
    /// Pressed on a cut: let go, it is put back; dragged, it selects.
    Cut(Cut, f64),
    /// Selects from this moment on.
    From(f64),
}

/// A picture for the time line: where it belongs, and its BGRx rows.
pub struct Thumb {
    pub key: ThumbKey,
    pub size: (usize, usize),
    pub rows: Vec<u8>,
}

/// Which picture: the part of the take it stands for, and whether it is the
/// camera's.
pub type ThumbKey = (u32, bool);

#[derive(Default)]
struct State {
    duration: f64,
    /// The part of the take that fills the width.
    from: f64,
    to: f64,
    shown: Option<Shown>,
    layouts: Scenes,
    marks: Vec<(f64, String)>,
    /// Loudness of every 10 ms, and of the voice.
    levels: Vec<f32>,
    loud: f32,
    thumbs: HashMap<ThumbKey, ImageSurface>,
    thumb_shape: f64,
    playhead: f64,
    selected: Option<Span>,
    /// Everything but the playhead and the selection, as last drawn.
    still: Option<ImageSurface>,
}

impl State {
    fn x(&self, width: f64, t: f64) -> f64 {
        SIDE + (t - self.from) / (self.to - self.from).max(1e-6) * (width - 2.0 * SIDE)
    }

    fn t(&self, width: f64, x: f64) -> f64 {
        let t = self.from + (x - SIDE) / (width - 2.0 * SIDE).max(1.0) * (self.to - self.from);
        t.clamp(0.0, self.duration)
    }

    /// Seconds per pixel.
    fn scale(&self, width: f64) -> f64 {
        (self.to - self.from) / (width - 2.0 * SIDE).max(1.0)
    }

    fn has_lane(&self) -> bool {
        !self.layouts.is_empty()
    }

    /// What a press at `(x, y)` takes hold of.
    fn held(&self, width: f64, x: f64, y: f64) -> Held {
        let t = self.t(width, x);
        if y < RULER {
            return Held::Playhead;
        }
        if y > RULER + BODY + LANE_GAP / 2.0 && self.has_lane() {
            let near = |i: &usize| (self.x(width, self.layouts[*i].0) - x).abs() <= 6.0;
            return match (1..self.layouts.len()).find(near) {
                Some(i) => Held::Grip(Grip::Layout(i)),
                None => Held::Playhead,
            };
        }
        let Some(shown) = &self.shown else { return Held::Playhead };
        let (xs, xe) = (self.x(width, shown.start), self.x(width, shown.end));
        if x > xs - SIDE - 2.0 && x < xs + 4.0 {
            return Held::Grip(Grip::Start);
        }
        if x > xe - 4.0 && x < xe + SIDE + 2.0 {
            return Held::Grip(Grip::End);
        }
        for &cut in &shown.cuts {
            let (a, b) = (self.x(width, cut.span.0), self.x(width, cut.span.1));
            // A narrow cut keeps a middle to click on.
            let inside = ((b - a) / 4.0).min(5.0);
            if b - a >= AIMED {
                if x > a - 5.0 && x < a + inside {
                    return Held::Grip(Grip::CutStart(cut));
                }
                if x > b - inside && x < b + 5.0 {
                    return Held::Grip(Grip::CutEnd(cut));
                }
            }
            if x >= a && x <= b && b - a >= SEEN {
                return Held::Cut(cut, t);
            }
        }
        Held::From(t)
    }

    /// Where `grip` is now.
    fn edge(&self, grip: Grip) -> Option<f64> {
        match grip {
            Grip::Start => self.shown.as_ref().map(|s| s.start),
            Grip::End => self.shown.as_ref().map(|s| s.end),
            Grip::CutStart(cut) => Some(cut.span.0),
            Grip::CutEnd(cut) => Some(cut.span.1),
            Grip::Layout(i) => self.layouts.get(i).map(|l| l.0),
        }
    }

    /// Shows `from` to `to`, moved into the take.
    fn look_at(&mut self, from: f64, to: f64) {
        // Down to about a pixel per 2 ms.
        let span = (to - from).clamp(self.duration.min(2.0), self.duration.max(0.01));
        let from = from.clamp(0.0, (self.duration - span).max(0.0));
        if (from, from + span) != (self.from, self.to) {
            (self.from, self.to) = (from, from + span);
            self.still = None;
        }
    }

    /// The thumbnails that fill `width`: which one, and from where to where.
    fn tiles(&self, width: f64) -> Vec<(ThumbKey, f64, f64)> {
        let wide = (PICTURES * self.thumb_shape).max(24.0);
        let step = wide * self.scale(width);
        if step <= 0.0 || self.duration <= 0.0 {
            return Vec::new();
        }
        let first = (self.from / step).floor() as i64;
        let last = (self.to / step).ceil() as i64;
        (first..last)
            .map(|k| {
                let mid = ((k as f64 + 0.5) * step).clamp(0.0, self.duration);
                let camera = self.has_lane()
                    && crate::scene::layout_at(&self.layouts, mid) == crate::settings::CameraLayout::Full;
                let x = self.x(width, k as f64 * step);
                (((mid / THUMB_SEC) as u32, camera), x, x + wide)
            })
            .collect()
    }
}

type Listener = Rc<dyn Fn(Act)>;

/// The time line widget.
pub struct Strip {
    pub area: DrawingArea,
    state: RefCell<State>,
    held: Cell<Option<Held>>,
    /// From the pointer to the edge it took hold of, in seconds; and whether
    /// it has moved.
    grab: Cell<(f64, bool)>,
    /// Where an edge was dragged to last.
    dragged: Cell<Option<(Grip, f64)>>,
    act: RefCell<Option<Listener>>,
}

impl Strip {
    pub fn new() -> Rc<Self> {
        let area = DrawingArea::new();
        area.set_hexpand(true);
        area.set_content_height((RULER + BODY + LANE_GAP + LANE) as i32);
        area.set_has_tooltip(true);
        let strip = Rc::new(Self {
            area,
            state: RefCell::default(),
            held: Cell::default(),
            grab: Cell::default(),
            dragged: Cell::default(),
            act: RefCell::default(),
        });
        strip.listen();
        strip
    }

    /// Tells `act` what the pointer does from now on.
    pub fn connect(&self, act: impl Fn(Act) + 'static) {
        *self.act.borrow_mut() = Some(Rc::new(act));
    }

    fn tell(&self, act: Act) {
        // Not borrowed while it runs: the editor calls back into this widget.
        let listener = self.act.borrow().clone();
        if let Some(listener) = listener {
            listener(act);
        }
    }

    fn width(&self) -> f64 {
        self.area.width().max(1) as f64
    }

    /// An edge that was dragged stays where it is now.
    fn let_go(&self) {
        if let Some((grip, t)) = self.dragged.take() {
            self.tell(Act::Drag(grip, t, true));
        }
    }

    /// Shows an opened take: its length, the shape of its pictures, and its
    /// marks.
    pub fn open(&self, duration: f64, shape: f64, marks: Vec<(f64, String)>) {
        let mut s = self.state.borrow_mut();
        s.duration = duration;
        (s.from, s.to) = (0.0, duration);
        s.thumb_shape = shape.clamp(0.4, 2.4);
        s.marks = marks;
        s.levels = vec![-100.0; (duration * 100.0) as usize + 1];
        drop(s);
        self.renew();
    }

    /// The loudness of moments of the take, 10 ms each.
    pub fn hear(&self, levels: &[(f64, f32)]) {
        let mut s = self.state.borrow_mut();
        for &(t, level) in levels {
            if let Some(slot) = s.levels.get_mut((t * 100.0).round() as usize) {
                *slot = slot.max(level);
            }
        }
        s.loud = crate::speech::floor_and_voice(&s.levels).1;
        drop(s);
        self.renew();
    }

    pub fn show(&self, shown: Shown, layouts: Scenes) {
        let mut s = self.state.borrow_mut();
        let lane = !layouts.is_empty();
        (s.shown, s.layouts) = (Some(shown), layouts);
        drop(s);
        // Two more pixels for the frame's lower line.
        let height = RULER + BODY + if lane { LANE_GAP + LANE } else { 2.0 };
        self.area.set_content_height(height as i32);
        self.renew();
    }

    /// Thumbnails that would be shown but are missing.
    pub fn missing(&self) -> Vec<ThumbKey> {
        let s = self.state.borrow();
        let mut keys: Vec<ThumbKey> = s.tiles(self.width()).into_iter().map(|t| t.0).collect();
        keys.retain(|k| !s.thumbs.contains_key(k));
        keys.dedup();
        keys
    }

    pub fn add(&self, thumb: Thumb) {
        let (w, h) = thumb.size;
        let Ok(stride) = Format::Rgb24.stride_for_width(w as u32) else { return };
        if stride as usize != w * 4 {
            return;
        }
        if let Ok(surface) = ImageSurface::create_for_data(thumb.rows, Format::Rgb24, w as i32, h as i32, stride) {
            let mut s = self.state.borrow_mut();
            s.thumbs.insert(thumb.key, surface);
            if s.thumbs.len() > MOST_THUMBS {
                let middle = ((s.from + s.to) / 2.0 / THUMB_SEC) as u32;
                let farthest = s.thumbs.keys().copied().max_by_key(|k| k.0.abs_diff(middle));
                farthest.and_then(|k| s.thumbs.remove(&k));
            }
            drop(s);
            self.renew();
        }
    }

    pub fn playhead(&self) -> f64 {
        self.state.borrow().playhead
    }

    /// Moves the playhead; `follow` turns the page when it leaves the view.
    pub fn set_playhead(&self, t: f64, follow: bool) {
        let mut s = self.state.borrow_mut();
        s.playhead = t.clamp(0.0, s.duration);
        let (from, to) = (s.from, s.to);
        if follow && (t < from || t > to) {
            s.look_at(t - (to - from) * 0.05, t + (to - from) * 0.95);
        }
        drop(s);
        self.area.queue_draw();
    }

    pub fn selected(&self) -> Option<Span> {
        self.state.borrow().selected
    }

    pub fn select(&self, span: Option<Span>) {
        self.state.borrow_mut().selected = span;
        self.area.queue_draw();
    }

    /// Seconds that a few pixels stand for: closer than this, the pointer
    /// cannot say what it means.
    pub fn reach(&self) -> f64 {
        12.0 * self.state.borrow().scale(self.width())
    }

    /// Shows less (`factor` below 1) or more of the take, around the
    /// playhead or around `x`.
    pub fn zoom(&self, factor: f64, x: Option<f64>) {
        let width = self.width();
        let mut s = self.state.borrow_mut();
        let at = match x {
            Some(x) => s.t(width, x),
            None if (s.from..=s.to).contains(&s.playhead) => s.playhead,
            None => (s.from + s.to) / 2.0,
        };
        let (from, to) = (at - (at - s.from) * factor, at + (s.to - at) * factor);
        s.look_at(from, to);
        drop(s);
        self.area.queue_draw();
    }

    pub fn is_whole(&self) -> bool {
        let s = self.state.borrow();
        s.to - s.from >= s.duration - 1e-6
    }

    fn renew(&self) {
        self.state.borrow_mut().still = None;
        self.area.queue_draw();
    }

    fn listen(self: &Rc<Self>) {
        let area = &self.area;
        let weak = Rc::downgrade(self);
        area.set_draw_func(move |area, cr, w, h| {
            let Some(strip) = weak.upgrade() else { return };
            let anew = strip.state.borrow_mut().draw(cr, w as f64, h as f64, area.scale_factor());
            if anew {
                // Not from within the drawing: the answer changes widgets.
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(strip) = weak.upgrade() {
                        strip.tell(Act::Look);
                    }
                });
            }
        });

        let drag = GestureDrag::new();
        // When and where the last click was, to know a double click.
        let last = Cell::new((Instant::now() - Duration::from_secs(9), 0.0));
        let weak = Rc::downgrade(self);
        drag.connect_drag_begin(move |_, x, y| {
            let Some(strip) = weak.upgrade() else { return };
            let held = strip.state.borrow().held(strip.width(), x, y);
            strip.held.set(Some(held));
            let t = strip.state.borrow().t(strip.width(), x);
            let edge = if let Held::Grip(grip) = held { strip.state.borrow().edge(grip) } else { None };
            strip.grab.set((edge.map_or(0.0, |edge| edge - t), false));
            match held {
                Held::Playhead => strip.tell(Act::Seek(strip.mark_near(x, y).unwrap_or(t))),
                Held::From(_) => {
                    let twice = last.get().0.elapsed() < Duration::from_millis(400) && (last.get().1 - x).abs() < 5.0;
                    last.set((Instant::now(), x));
                    if twice {
                        strip.held.set(None);
                        strip.tell(Act::SelectLine(t));
                    } else {
                        strip.tell(Act::Select(None));
                        strip.tell(Act::Seek(t));
                    }
                }
                Held::Grip(_) | Held::Cut(..) => {}
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |g, dx, _| {
            let (Some(strip), Some((x0, _))) = (weak.upgrade(), g.start_point()) else { return };
            let (off, moved) = strip.grab.get();
            if !moved && dx.abs() <= SLACK {
                return;
            }
            strip.grab.set((off, true));
            let (width, x) = (strip.width(), x0 + dx);
            // Dragging past an end of the view brings more of the take in.
            let over = (x - width).max(0.0) + x.min(0.0);
            if over != 0.0 {
                let mut s = strip.state.borrow_mut();
                let by = over * 0.25 * s.scale(width);
                let (from, to) = (s.from + by, s.to + by);
                s.look_at(from, to);
            }
            let t = strip.state.borrow().t(width, x);
            match strip.held.get() {
                Some(Held::Playhead) => strip.tell(Act::Seek(t)),
                Some(Held::Grip(grip)) => {
                    strip.dragged.set(Some((grip, t + off)));
                    strip.tell(Act::Drag(grip, t + off, false));
                }
                Some(Held::Cut(_, from) | Held::From(from)) => {
                    strip.held.set(Some(Held::From(from)));
                    strip.tell(Act::Select(Some((from.min(t), from.max(t)))));
                    strip.tell(Act::Seek(t));
                }
                None => {}
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_end(move |g, _, _| {
            let (Some(strip), Some((x0, _))) = (weak.upgrade(), g.start_point()) else { return };
            strip.let_go();
            let t = strip.state.borrow().t(strip.width(), x0);
            match strip.held.take().filter(|_| !strip.grab.get().1) {
                Some(Held::Cut(cut, at)) => strip.tell(Act::PutBack(cut, at)),
                // Only clicked: that is for the cut, not for its edge.
                Some(Held::Grip(Grip::CutStart(cut) | Grip::CutEnd(cut))) if t >= cut.span.0 && t < cut.span.1 => {
                    strip.tell(Act::PutBack(cut, t))
                }
                Some(Held::Grip(_)) => strip.tell(Act::Seek(t)),
                _ => {}
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_cancel(move |_, _| {
            if let Some(strip) = weak.upgrade() {
                strip.held.set(None);
                strip.let_go();
            }
        });
        area.add_controller(drag);

        let motion = EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            let Some(strip) = weak.upgrade() else { return };
            if strip.held.get().is_none() {
                let name = match strip.state.borrow().held(strip.width(), x, y) {
                    Held::Grip(_) => "ew-resize",
                    Held::Cut(..) => "pointer",
                    _ => "default",
                };
                strip.area.set_cursor_from_name(Some(name));
            }
        });
        area.add_controller(motion);

        let scroll = EventControllerScroll::new(EventControllerScrollFlags::BOTH_AXES);
        let weak = Rc::downgrade(self);
        let pointer = Rc::new(Cell::new(0.0));
        {
            let motion = EventControllerMotion::new();
            let pointer = pointer.clone();
            motion.connect_motion(move |_, x, _| pointer.set(x));
            area.add_controller(motion);
        }
        scroll.connect_scroll(move |c, dx, dy| {
            let Some(strip) = weak.upgrade() else { return glib::Propagation::Proceed };
            if c.current_event_state().contains(gdk4::ModifierType::CONTROL_MASK) {
                strip.zoom(1.25f64.powf(dy), Some(pointer.get()));
            } else {
                let mut s = strip.state.borrow_mut();
                let by = (dx + dy) * (s.to - s.from) * 0.08;
                let (from, to) = (s.from + by, s.to + by);
                s.look_at(from, to);
                drop(s);
                strip.area.queue_draw();
            }
            glib::Propagation::Stop
        });
        area.add_controller(scroll);

        let weak = Rc::downgrade(self);
        area.connect_query_tooltip(move |_, x, y, _, tip| {
            let text = weak.upgrade().and_then(|strip| strip.hint(x as f64, y as f64));
            tip.set_text(text.as_deref());
            text.is_some()
        });
    }

    /// The mark under the pointer, if it is on one.
    fn mark_near(&self, x: f64, y: f64) -> Option<f64> {
        let (s, width) = (self.state.borrow(), self.width());
        let near = |m: &&(f64, String)| (s.x(width, m.0) - x).abs() <= 7.0;
        s.marks.iter().find(near).filter(|_| y < RULER).map(|m| m.0)
    }

    fn hint(&self, x: f64, y: f64) -> Option<String> {
        if let Some(t) = self.mark_near(x, y) {
            let s = self.state.borrow();
            return s.marks.iter().find(|m| m.0 == t).map(|m| format!("Mark: {}", m.1));
        }
        let held = self.state.borrow().held(self.width(), x, y);
        let how = |c: Cut| format!("{:.1} s", c.span.1 - c.span.0);
        Some(match held {
            Held::Grip(Grip::Start) => "Drag to choose where the video begins (I)".into(),
            Held::Grip(Grip::End) => "Drag to choose where the video ends (O)".into(),
            Held::Grip(Grip::Layout(_)) => "Drag to change when the layout changes".into(),
            Held::Grip(Grip::CutStart(_) | Grip::CutEnd(_)) => "Drag to cut out more or less".into(),
            Held::Cut(cut, _) => match cut.why {
                Why::Pause => format!("Pause, {} shorter. Click to put it back", how(cut)),
                Why::Retake => format!("Said again later, {}. Click to put it back", how(cut)),
                Why::Hand => format!("Cut out, {}. Click to put it back", how(cut)),
            },
            _ => return None,
        })
    }
}

/// Seconds between labels, for `scale` seconds per pixel.
fn ruler_step(scale: f64) -> f64 {
    const STEPS: [f64; 17] =
        [0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1800.0, 3600.0, 7200.0];
    STEPS.into_iter().find(|s| s / scale >= 64.0).unwrap_or(7200.0)
}

/// `t` as minutes and seconds, with `digits` after the point.
pub fn clock(t: f64, digits: usize) -> String {
    let unit = 10f64.powi(digits as i32);
    let t = (t.max(0.0) * unit).round() / unit;
    let (min, sec) = ((t / 60.0).floor(), t % 60.0);
    let width = if digits > 0 { 3 + digits } else { 2 };
    if min >= 60.0 {
        format!("{}:{:02}:{sec:0width$.digits$}", (min / 60.0) as u64, min as u64 % 60)
    } else {
        format!("{}:{sec:0width$.digits$}", min as u64)
    }
}

fn text(cr: &Context, x: f64, y: f64, text: &str) {
    cr.move_to(x, y);
    cr.show_text(text).ok();
}

fn text_width(cr: &Context, text: &str) -> f64 {
    cr.text_extents(text).map_or(40.0, |e| e.x_advance())
}

fn rgba(cr: &Context, (r, g, b): (f64, f64, f64), a: f64) {
    cr.set_source_rgba(r, g, b, a);
}

impl State {
    /// Draws it all; returns whether more than the playhead had changed.
    fn draw(&mut self, cr: &Context, width: f64, height: f64, scale: i32) -> bool {
        let size = ((width as i32) * scale, (height as i32) * scale);
        let anew = self.still.as_ref().is_none_or(|s| (s.width(), s.height()) != size);
        if anew {
            self.still = ImageSurface::create(Format::ARgb32, size.0, size.1).ok();
            if let Some(surface) = &self.still {
                surface.set_device_scale(scale as f64, scale as f64);
                if let Ok(cr) = Context::new(surface) {
                    self.draw_still(&cr, width);
                }
            }
        }
        if let Some(surface) = &self.still {
            cr.set_source_surface(surface, 0.0, 0.0).ok();
            cr.paint().ok();
        }
        cr.select_font_face("Inter", FontSlant::Normal, FontWeight::Bold);

        if let Some((a, b)) = self.selected {
            let (xa, xb) = (self.x(width, a), self.x(width, b));
            rgba(cr, (0.51, 0.55, 0.97), 0.30);
            cr.rectangle(xa, RULER, xb - xa, BODY);
            cr.fill().ok();
            rgba(cr, LAVENDER, 1.0);
            for x in [xa, xb] {
                cr.rectangle(x - 0.75, RULER, 1.5, BODY);
            }
            cr.fill().ok();
            cr.set_font_size(10.5);
            let label = format!("{:.1} s", b - a);
            let wide = text_width(cr, &label);
            if xb - xa > wide + 14.0 {
                let x = ((xa.max(0.0) + xb.min(width)) - wide) / 2.0;
                cr.set_source_rgba(0.05, 0.06, 0.09, 0.85);
                draw_rounded_rect(cr, x - 6.0, RULER + 5.0, wide + 12.0, 17.0, 5.0);
                cr.fill().ok();
                cr.set_source_rgb(1.0, 1.0, 1.0);
                text(cr, x, RULER + 17.5, &label);
            }
        }

        let px = self.x(width, self.playhead).round();
        if self.duration > 0.0 && px >= 0.0 && px <= width {
            cr.set_source_rgb(1.0, 1.0, 1.0);
            cr.rectangle(px - 1.0, RULER - 6.0, 2.0, height - RULER + 6.0);
            cr.fill().ok();
            cr.move_to(px - 6.0, RULER - 13.0);
            cr.line_to(px + 6.0, RULER - 13.0);
            cr.line_to(px + 6.0, RULER - 8.0);
            cr.line_to(px, RULER - 2.0);
            cr.line_to(px - 6.0, RULER - 8.0);
            cr.close_path();
            cr.fill().ok();
        }
        anew
    }

    fn draw_still(&self, cr: &Context, width: f64) {
        cr.select_font_face("Inter", FontSlant::Normal, FontWeight::Bold);
        let (top, bottom) = (RULER, RULER + BODY);
        cr.set_source_rgb(0.075, 0.085, 0.11);
        draw_rounded_rect(cr, SIDE - 2.0, top, width - 2.0 * SIDE + 4.0, BODY, 6.0);
        cr.fill().ok();
        if self.duration <= 0.0 {
            return;
        }
        self.draw_ruler(cr, width);
        cr.save().ok();
        draw_rounded_rect(cr, SIDE - 2.0, top, width - 2.0 * SIDE + 4.0, BODY, 6.0);
        cr.clip();
        self.draw_pictures(cr, width);
        self.draw_sound(cr, width);
        if let Some(shown) = &self.shown {
            for cut in &shown.cuts {
                self.draw_cut(cr, width, cut);
            }
            let (xs, xe) = (self.x(width, shown.start), self.x(width, shown.end));
            cr.set_source_rgba(0.03, 0.035, 0.05, 0.80);
            cr.rectangle(0.0, top, xs.max(0.0), BODY);
            cr.rectangle(xe, top, (width - xe).max(0.0), BODY);
            cr.fill().ok();
        }
        cr.restore().ok();

        for (t, _) in &self.marks {
            let x = self.x(width, *t).round();
            rgba(cr, LAVENDER, 0.55);
            cr.rectangle(x - 0.5, top, 1.0, BODY);
            cr.fill().ok();
        }
        if let Some(shown) = &self.shown {
            self.draw_ends(cr, width, (self.x(width, shown.start), self.x(width, shown.end)), (top, bottom));
        }
        if self.has_lane() {
            self.draw_layouts(cr, width);
        }
        // Where the view is in a take that does not fit.
        if self.to - self.from < self.duration - 1e-6 {
            let of = |t: f64| SIDE + t / self.duration * (width - 2.0 * SIDE);
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.10);
            cr.rectangle(SIDE, 0.0, width - 2.0 * SIDE, 2.0);
            cr.fill().ok();
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.45);
            cr.rectangle(of(self.from), 0.0, (of(self.to) - of(self.from)).max(6.0), 2.0);
            cr.fill().ok();
        }
    }

    fn draw_ruler(&self, cr: &Context, width: f64) {
        let step = ruler_step(self.scale(width));
        let digits = usize::from(step < 1.0);
        cr.set_font_size(10.0);
        // A few words of each mark, where there is room.
        let names: Vec<(f64, String, f64)> = (self.marks.iter().enumerate())
            .map(|(i, (t, label))| {
                let x = self.x(width, *t).round();
                let next = self.marks.get(i + 1).map_or(width, |m| self.x(width, m.0));
                let mut words: String = label.chars().take(24).collect();
                while text_width(cr, &words) > (next - x - 18.0).min(110.0) && words.pop().is_some() {}
                if words.chars().count() < 3 && words.len() < label.len() {
                    words.clear();
                } else if words.len() < label.len() {
                    words = format!("{}…", words.trim_end());
                }
                let wide = text_width(cr, &words);
                (x, words, wide)
            })
            .collect();
        let mut k = (self.from / step).ceil() as i64;
        while k as f64 * step <= self.to + 1e-9 {
            let t = k as f64 * step;
            let x = self.x(width, t).round();
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.16);
            cr.rectangle(x, RULER - 5.0, 1.0, 5.0);
            cr.fill().ok();
            let label = clock(t, digits);
            let wide = text_width(cr, &label);
            // The last label stays inside.
            let left = (x + 4.0).min(width - wide - 2.0);
            // Names of marks matter more than one of many numbers.
            if !names.iter().any(|(x, _, name)| left < x + 14.0 + name && left + wide > x - 4.0) {
                cr.set_source_rgb(0.545, 0.576, 0.631);
                text(cr, left, RULER - 8.0, &label);
            }
            k += 1;
        }
        rgba(cr, LAVENDER, 1.0);
        for (x, words, _) in names {
            cr.move_to(x - 0.5, RULER);
            cr.line_to(x - 0.5, RULER - 14.0);
            cr.line_to(x + 8.0, RULER - 10.5);
            cr.line_to(x + 0.5, RULER - 7.0);
            cr.line_to(x + 0.5, RULER);
            cr.close_path();
            cr.fill().ok();
            text(cr, x + 11.0, RULER - 8.0, &words);
        }
    }

    fn draw_pictures(&self, cr: &Context, width: f64) {
        for (key, x0, x1) in self.tiles(width) {
            // The nearest one that is there, until the right one is.
            let near = || {
                let same = self.thumbs.keys().filter(|k| k.1 == key.1 && k.0.abs_diff(key.0) <= 8);
                same.min_by_key(|k| k.0.abs_diff(key.0)).and_then(|k| self.thumbs.get(k))
            };
            let Some(picture) = self.thumbs.get(&key).or_else(near) else { continue };
            cr.save().ok();
            cr.rectangle(x0, RULER, x1 - x0 + 0.5, PICTURES);
            cr.clip();
            let (pw, ph) = (picture.width() as f64, picture.height() as f64);
            let k = ((x1 - x0) / pw).max(PICTURES / ph);
            cr.translate((x0 + x1 - pw * k) / 2.0, RULER + (PICTURES - ph * k) / 2.0);
            cr.scale(k, k);
            cr.set_source_surface(picture, 0.0, 0.0).ok();
            cr.paint_with_alpha(0.92).ok();
            cr.restore().ok();
        }
    }

    fn draw_sound(&self, cr: &Context, width: f64) {
        let mid = RULER + PICTURES + SOUND / 2.0;
        // From just above the noise of a quiet room to the voice.
        let (low, high) = (self.loud - 34.0, self.loud + 3.0);
        cr.set_source_rgba(0.72, 0.78, 0.88, 0.9);
        let mut x = SIDE;
        while x < width - SIDE {
            let (a, b) = (self.t(width, x), self.t(width, x + 1.0));
            let range = (a * 100.0) as usize..((b * 100.0).ceil() as usize).max((a * 100.0) as usize + 1);
            let level = self.levels.get(range).map_or(-100.0, |l| l.iter().copied().fold(-100.0, f32::max));
            let k = if self.loud > -65.0 { ((level - low) / (high - low)).clamp(0.0, 1.0) as f64 } else { 0.0 };
            let h = (k.powf(1.4) * (SOUND - 8.0)).max(1.0);
            cr.rectangle(x, mid - h / 2.0, 1.0, h);
            x += 1.0;
        }
        cr.fill().ok();
    }

    fn draw_cut(&self, cr: &Context, width: f64, cut: &Cut) {
        let (a, b) = (self.x(width, cut.span.0), self.x(width, cut.span.1).max(self.x(width, cut.span.0) + 1.5));
        if b < 0.0 || a > width {
            return;
        }
        let color = tint(cut.why);
        cr.save().ok();
        cr.rectangle(a, RULER, b - a, BODY);
        cr.clip();
        cr.set_source_rgba(0.045, 0.05, 0.07, 0.84);
        cr.paint().ok();
        rgba(cr, color, 0.20);
        cr.set_line_width(1.0);
        let mut x = (a / 7.0).floor() * 7.0 - BODY;
        while x < b.min(width) {
            cr.move_to(x, RULER + BODY);
            cr.line_to(x + BODY, RULER);
            x += 7.0;
        }
        cr.stroke().ok();
        rgba(cr, color, 0.95);
        cr.rectangle(a, RULER, b - a, 2.0);
        cr.rectangle(a, RULER + BODY - 2.0, b - a, 2.0);
        cr.fill().ok();
        cr.restore().ok();
        let (a, b) = (a.max(SIDE), b.min(width - SIDE));
        let long = format!("{:.1} s", cut.span.1 - cut.span.0);
        let name = match cut.why {
            Why::Pause => "Pause",
            Why::Retake => "Retake",
            Why::Hand => "Cut",
        };
        cr.set_font_size(10.0);
        let y = RULER + BODY / 2.0;
        for (label, y) in [(name, y - 3.0), (&long, y + 10.0)] {
            let wide = text_width(cr, label);
            if b - a > wide + 8.0 {
                rgba(cr, color, 1.0);
                text(cr, (a + b - wide) / 2.0, y, label);
            }
        }
    }

    /// The amber frame around what the video keeps, with a handle at each
    /// end that lies outside of it.
    fn draw_ends(&self, cr: &Context, width: f64, (xs, xe): (f64, f64), (top, bottom): (f64, f64)) {
        rgba(cr, AMBER, 1.0);
        let (a, b) = (xs.max(-4.0), xe.min(width + 4.0));
        cr.rectangle(a, top - 1.0, (b - a).max(0.0), 2.0);
        cr.rectangle(a, bottom - 1.0, (b - a).max(0.0), 2.0);
        cr.fill().ok();
        for (x, side) in [(xs - 10.0, xs), (xe, xe)] {
            if side < -1.0 || side > width + 1.0 {
                continue;
            }
            rgba(cr, AMBER, 1.0);
            draw_rounded_rect(cr, x, top - 1.0, 10.0, bottom - top + 2.0, 3.5);
            cr.fill().ok();
            cr.set_source_rgba(0.25, 0.16, 0.0, 0.85);
            for dy in [-5.0, 0.0, 5.0] {
                cr.rectangle(x + 3.0, (top + bottom) / 2.0 + dy - 0.75, 4.0, 1.5);
            }
            cr.fill().ok();
        }
    }

    fn draw_layouts(&self, cr: &Context, width: f64) {
        let y = RULER + BODY + LANE_GAP;
        cr.set_font_size(10.5);
        for (i, &(t, layout)) in self.layouts.iter().enumerate() {
            let end = self.layouts.get(i + 1).map_or(self.duration, |l| l.0);
            let from = if i == 0 { 0.0 } else { t };
            let (a, b) = (self.x(width, from).max(0.0), self.x(width, end).min(width));
            if b - a < 1.0 {
                continue;
            }
            cr.set_source_rgba(0.51, 0.55, 0.97, 0.20);
            draw_rounded_rect(cr, a + 0.75, y, (b - a - 1.5).max(1.0), LANE, 4.0);
            cr.fill().ok();
            let label = layout.label();
            if b - a > text_width(cr, label) + 12.0 {
                rgba(cr, (0.80, 0.84, 1.0), 1.0);
                text(cr, a.max(SIDE) + 7.0, y + 12.8, label);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::CameraLayout;

    fn state() -> State {
        let cut = Cut { span: (4.0, 6.0), why: Why::Pause };
        State {
            duration: 20.0,
            to: 20.0,
            shown: Some(Shown { start: 1.0, end: 19.0, cuts: vec![cut], out: Vec::new() }),
            layouts: vec![(0.0, CameraLayout::Split), (10.0, CameraLayout::Full)],
            thumb_shape: 16.0 / 9.0,
            ..Default::default()
        }
    }

    #[test]
    fn a_press_takes_hold_of_what_is_under_it() {
        let s = state();
        // 50 pixels to the second.
        let width = 1000.0 + 2.0 * SIDE;
        let x = |t: f64| SIDE + t * 50.0;
        let body = RULER + 20.0;
        assert!(s.held(width, x(5.0), 5.0) == Held::Playhead);
        assert!(s.held(width, x(1.0) - 5.0, body) == Held::Grip(Grip::Start));
        assert!(s.held(width, x(19.0) + 5.0, body) == Held::Grip(Grip::End));
        let cut = s.shown.as_ref().unwrap().cuts[0];
        assert!(s.held(width, x(4.0) + 1.0, body) == Held::Grip(Grip::CutStart(cut)));
        assert!(s.held(width, x(6.0) - 1.0, body) == Held::Grip(Grip::CutEnd(cut)));
        assert!(matches!(s.held(width, x(5.0), body), Held::Cut(c, _) if c == cut));
        assert!(matches!(s.held(width, x(8.0), body), Held::From(t) if (t - 8.0).abs() < 1e-9));
        let lane = RULER + BODY + LANE_GAP + 5.0;
        assert!(s.held(width, x(10.0) + 2.0, lane) == Held::Grip(Grip::Layout(1)));
        assert!(s.held(width, x(8.0), lane) == Held::Playhead);
        assert_eq!([Grip::Start, Grip::CutStart(cut), Grip::CutEnd(cut)].map(|g| s.edge(g)), [1.0, 4.0, 6.0].map(Some));
        // The cut 10 pixels wide has no edges to drag, and 4 pixels wide it is
        // not there for the pointer: a click only moves the playhead.
        assert!(matches!(s.held(100.0 + 2.0 * SIDE, SIDE + 20.5, body), Held::Cut(c, _) if c == cut));
        assert!(matches!(s.held(40.0 + 2.0 * SIDE, SIDE + 10.0, body), Held::From(_)));
    }

    #[test]
    fn the_view_stays_inside_the_take() {
        let mut s = state();
        s.look_at(-3.0, 5.0);
        assert_eq!((s.from, s.to), (0.0, 8.0));
        s.look_at(17.0, 25.0);
        assert_eq!((s.from, s.to), (12.0, 20.0));
        s.look_at(5.0, 5.001);
        assert!((s.to - s.from - 2.0).abs() < 1e-9);
        s.look_at(-50.0, 90.0);
        assert_eq!((s.from, s.to), (0.0, 20.0));
        // The camera's own pictures where it fills the video.
        let tiles = s.tiles(1024.0);
        assert!(tiles.first().is_some_and(|t| !t.0 .1) && tiles.last().is_some_and(|t| t.0 .1));
    }

    #[test]
    fn times_read_as_minutes_and_seconds() {
        assert_eq!(clock(0.0, 0), "0:00");
        assert_eq!(clock(65.25, 1), "1:05.3");
        assert_eq!(clock(59.96, 1), "1:00.0");
        assert_eq!(clock(3725.0, 0), "1:02:05");
        assert_eq!(clock(7.5, 2), "0:07.50");
        assert_eq!(ruler_step(20.0 / 1000.0), 2.0);
        assert_eq!(ruler_step(3600.0 / 1000.0), 300.0);
    }
}
