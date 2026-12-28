//! Plans the camera of the saved video: when it moves in, what it frames,
//! and when it pulls back.
//!
//! The whole recording is known by then, so the camera leaves early enough
//! to be there when a click lands, stays while something goes on in view,
//! and holds still otherwise. It plans in the time of the finished video, so
//! a cut is neither a movement nor a reason to jump.

use std::ops::Range;

/// Camera at one moment: center (0 to 1 across the picture) and zoom factor.
pub type Camera = (f32, f32, f32);

/// The path has one entry per 60th of a second of the capture.
pub const PATH_FPS: f64 = 60.0;

/// `sec` seconds in frames of the path.
const fn frames(sec: f64) -> usize {
    (sec * PATH_FPS) as usize
}

/// How long the camera stays after the last thing that happened.
const HOLD: usize = frames(1.7);
/// Zooms closer together than this become one: pulling back only to come
/// straight in again makes people seasick. Less for a place out of view,
/// where the wide view shows where the camera is going.
const GAP_SAME_VIEW: usize = frames(2.6);
const GAP_ELSEWHERE: usize = frames(1.4);
/// The first moments show the whole picture.
const WIDE_START: usize = frames(0.25);
/// Clicks later than this go to the Stop button or are cut off right away.
const NO_FOCUS_BEFORE_END: usize = frames(1.0);
/// A pointer that rests this long is worth a look, sooner when no clicks
/// were recorded (Wayland tells them to nobody without the `input` group).
const REST: usize = frames(1.0);
const REST_WITHOUT_CLICKS: usize = frames(0.45);
/// The shortest stop of the pointer, and how far it may stray (in picture
/// widths) while it rests.
const SHORT_REST: usize = frames(0.3);
const REST_SIZE: f32 = 0.045;
/// Typing hides the pointer in many apps and keeps the camera in, but not
/// forever: the text may have moved on.
const LONGEST_TYPING: usize = frames(30.0);
/// Slower than this (picture widths per second) the pointer does something,
/// for example drag; faster, it only goes somewhere.
const TRAVEL_SPEED: f32 = 0.7;
/// Parts of the view next to its edges that are no place for a click.
const MARGIN: f32 = 0.2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pointer {
    Shown,
    /// Not drawn, but still there: apps hide the pointer while one types.
    Hidden,
    /// On the recorder's own window, for example to pause. Nothing to look at.
    OnRecorder,
    /// Not on the recorded picture.
    Away,
}

/// The pointer at one moment of the recording.
#[derive(Debug, Clone, Copy)]
pub struct Moment {
    /// Seconds of the capture.
    pub t: f64,
    /// 0 to 1 across the recorded picture.
    pub x: f32,
    pub y: f32,
    pub pointer: Pointer,
    pub clicked: bool,
    /// The zoom the user holds by hand, or 0.
    pub lock: f32,
}

/// How the camera behaves, as chosen in the zoom drawer.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Style {
    /// Magnification of the automatic zooms.
    pub zoom: f32,
    /// Stiffness of the camera's springs; higher is quicker.
    pub stiffness: f32,
    pub on_click: bool,
    pub on_rest: bool,
}

impl Default for Style {
    fn default() -> Self {
        Style { zoom: 2.0, stiffness: 60.0, on_click: true, on_rest: true }
    }
}

/// What the camera shows: left, top, and size, in parts of the picture.
#[derive(Debug, Clone, Copy, PartialEq)]
struct View {
    x: f32,
    y: f32,
    w: f32,
}

const WIDE: View = View { x: 0.0, y: 0.0, w: 1.0 };

impl From<View> for (f32, f32, f32) {
    fn from(v: View) -> Self {
        (v.x, v.y, v.w)
    }
}

impl View {
    fn mix(self, to: View, k: f32) -> View {
        let m = |a: f32, b: f32| a + (b - a) * k;
        View { x: m(self.x, to.x), y: m(self.y, to.y), w: m(self.w, to.w) }
    }

    fn shows(&self, (x, y): (f32, f32), margin: f32) -> bool {
        let m = margin * self.w;
        let inside = |p: f32, lo: f32| p >= lo + m && p <= lo + self.w - m;
        inside(x, self.x) && inside(y, self.y)
    }
}

/// The rectangle some points cover.
#[derive(Debug, Clone, Copy)]
struct Area {
    x: (f32, f32),
    y: (f32, f32),
}

impl Area {
    fn point((x, y): (f32, f32)) -> Self {
        Area { x: (x, x), y: (y, y) }
    }

    fn with(self, (x, y): (f32, f32)) -> Self {
        Area { x: (self.x.0.min(x), self.x.1.max(x)), y: (self.y.0.min(y), self.y.1.max(y)) }
    }

    /// The view of size `w` with this area comfortably inside, if it fits.
    fn framed(&self, w: f32) -> Option<View> {
        Some(View { x: slot(self.x, w)?, y: slot(self.y, w)?, w })
    }
}

/// Where a view of size `w` may start along one axis so that `lo..hi` is
/// inside its margins. At the edge of the picture there is no margin.
fn slot_range((lo, hi): (f32, f32), w: f32) -> std::ops::RangeInclusive<f32> {
    let end = 1.0 - w;
    (hi + MARGIN * w - w).clamp(0.0, end)..=(lo - MARGIN * w).clamp(0.0, end)
}

/// The best place in `slot_range`: centered, but next to the edge of the
/// picture all the way, which leaves no half-cut words there.
fn slot(part: (f32, f32), w: f32) -> Option<f32> {
    let range = slot_range(part, w);
    let (first, last) = (*range.start(), *range.end());
    if first > last {
        return None;
    }
    let end = 1.0 - w;
    let at = ((part.0 + part.1 - w) / 2.0).clamp(first, last);
    let near = 0.2 * w;
    if first <= 0.0 && at < near {
        return Some(0.0);
    }
    if last >= end && at > end - near {
        return Some(end);
    }
    Some(at)
}

/// The pointer at each frame of the finished video.
struct Take {
    /// The frame of the capture shown.
    shown: Vec<usize>,
    at: Vec<(f32, f32)>,
    pointer: Vec<Pointer>,
    lock: Vec<f32>,
    /// Picture widths per second.
    speed: Vec<f32>,
    /// Frames with a click, in order.
    clicks: Vec<usize>,
    /// Height of the picture in its widths.
    height: f32,
}

impl Take {
    fn new(moments: &[Moment], kept: &[(f64, f64)], capture_frames: usize, aspect: f32) -> Self {
        let shown: Vec<usize> = kept
            .iter()
            .flat_map(|&(a, b)| {
                let frame = |t: f64| ((t * PATH_FPS).round() as usize).min(capture_frames);
                frame(a)..frame(b)
            })
            .collect();
        let n = shown.len();
        let mut take = Take {
            at: Vec::with_capacity(n),
            pointer: Vec::with_capacity(n),
            lock: Vec::with_capacity(n),
            speed: vec![0.0; n],
            clicks: Vec::new(),
            height: 1.0 / aspect,
            shown,
        };
        let mut next = 0;
        for &frame in &take.shown {
            let t = frame as f64 / PATH_FPS;
            while next < moments.len() && moments[next].t <= t {
                next += 1;
            }
            let now = moments[next.saturating_sub(1)];
            let mut at = (now.x, now.y);
            if let Some(then) = moments.get(next).filter(|m| next > 0 && m.pointer == now.pointer) {
                let k = ((t - now.t) / (then.t - now.t).max(1e-6)) as f32;
                at = (now.x + (then.x - now.x) * k, now.y + (then.y - now.y) * k);
            }
            take.at.push(at);
            take.pointer.push(now.pointer);
            take.lock.push(now.lock);
        }
        for m in moments.iter().filter(|m| m.clicked && matches!(m.pointer, Pointer::Shown | Pointer::Hidden)) {
            let frame = (m.t * PATH_FPS).round() as usize;
            let i = take.shown.partition_point(|&s| s < frame);
            if take.shown.get(i) == Some(&frame) {
                take.clicks.push(i);
            }
        }
        for part in take.parts() {
            for i in part.clone() {
                let (a, b) = (i.saturating_sub(3).max(part.start), (i + 3).min(part.end - 1));
                if b > a {
                    take.speed[i] = take.distance(take.at[a], take.at[b]) * PATH_FPS as f32 / (b - a) as f32;
                }
            }
        }
        take
    }

    fn len(&self) -> usize {
        self.shown.len()
    }

    /// The stretches between the cuts.
    fn parts(&self) -> Vec<Range<usize>> {
        let mut parts = Vec::new();
        let mut from = 0;
        for i in 1..=self.len() {
            if i == self.len() || self.shown[i] != self.shown[i - 1] + 1 {
                parts.push(from..i);
                from = i;
            }
        }
        parts
    }

    /// In picture widths.
    fn distance(&self, a: (f32, f32), b: (f32, f32)) -> f32 {
        (a.0 - b.0).hypot((a.1 - b.1) * self.height)
    }

    /// Stretches in which the pointer stays in one small place, also over
    /// cuts: removed silence often falls into them.
    fn rests(&self) -> Vec<Range<usize>> {
        let mut rests = Vec::new();
        let mut from = 0;
        while from < self.len() {
            let mut area = Area::point(self.at[from]);
            let mut to = from;
            while to < self.len() && !matches!(self.pointer[to], Pointer::Away | Pointer::OnRecorder) {
                let grown = area.with(self.at[to]);
                if grown.x.1 - grown.x.0 > REST_SIZE || (grown.y.1 - grown.y.0) * self.height > REST_SIZE {
                    break;
                }
                area = grown;
                to += 1;
            }
            if to - from >= SHORT_REST {
                rests.push(from..to);
                from = to;
            } else {
                from += 1;
            }
        }
        rests
    }

    /// Whether a click lands in `span`.
    fn clicked_in(&self, span: &Range<usize>) -> bool {
        self.clicks.get(self.clicks.partition_point(|&c| c < span.start)).is_some_and(|&c| c < span.end)
    }
}

/// A moment worth zooming in for.
#[derive(Debug, Clone, Copy)]
struct Focus {
    frame: usize,
    at: (f32, f32),
}

/// One stay of the camera inside the picture.
#[derive(Debug, Clone, Copy)]
struct Shot {
    /// When the camera sets off, and when it sets off back.
    from: usize,
    to: usize,
    first: Focus,
    last: Focus,
}

/// Tells whether something still goes on at a time of the capture (seconds)
/// inside a view (left, top, size) and hardly anywhere else.
pub type Busy<'a> = &'a dyn Fn(f64, (f32, f32, f32)) -> bool;

/// The camera path over `capture_frames` frames of the capture, of which the
/// video shows `kept` (seconds). `aspect` is the picture's width by height.
pub fn camera_path(
    moments: &[Moment],
    kept: &[(f64, f64)],
    capture_frames: usize,
    aspect: f32,
    style: &Style,
    busy: Busy,
) -> Vec<Camera> {
    let mut path = vec![(0.5, 0.5, 1.0); capture_frames];
    let moments: Vec<Moment> =
        moments.iter().copied().filter(|m| m.t.is_finite() && m.x.is_finite() && m.y.is_finite()).collect();
    if moments.is_empty() {
        return path;
    }
    let take = Take::new(&moments, kept, capture_frames, aspect);
    if take.len() == 0 {
        return path;
    }
    let w = 1.0 / style.zoom.clamp(1.1, 3.5);
    let springs = Springs::new(style.stiffness);
    let rests = take.rests();
    let shots = shots(&take, &focuses(&take, &rests, style), w, &springs, busy);
    let mut targets = vec![WIDE; take.len()];
    for shot in &shots {
        frame_shot(&take, &rests, shot, w, &springs, &mut targets);
    }
    follow_by_hand(&take, springs.delay, &mut targets);
    let mut springs = springs;
    let mut from = 0;
    for (target, &frame) in targets.iter().zip(&take.shown) {
        // Frames that are cut out get the camera of the next one shown.
        path[from..=frame].fill(springs.step(*target));
        from = frame + 1;
    }
    let last = path[from.saturating_sub(1)];
    path[from..].fill(last);
    path
}

/// The moments the camera should be in for, in order.
fn focuses(take: &Take, rests: &[Range<usize>], style: &Style) -> Vec<Focus> {
    let end = take.len().saturating_sub(NO_FOCUS_BEFORE_END);
    let mut found: Vec<Focus> = Vec::new();
    if style.on_click {
        found.extend(take.clicks.iter().map(|&frame| Focus { frame, at: take.at[frame] }));
    }
    if style.on_rest {
        let (long, step) = if take.clicks.is_empty() { (REST_WITHOUT_CLICKS, 0.04) } else { (REST, 0.1) };
        // A pointer nobody has touched yet points at nothing, and one at the
        // very edge was put out of the way.
        let mut from = take.at[0];
        let aside = |p: f32| !(0.015..=0.985).contains(&p);
        for rest in rests {
            let at = take.at[rest.start + rest.len() / 2];
            if take.distance(from, at) > step && rest.len() >= long && !aside(at.0) && !aside(at.1) {
                found.push(Focus { frame: rest.start + 6, at });
                from = at;
            } else if take.clicked_in(rest) {
                from = at;
            }
        }
        found.sort_by_key(|f| f.frame);
    }
    found.retain(|f| f.frame < end && take.lock[f.frame] <= 1.0);
    found
}

/// Joins `focuses` into zooms.
fn shots(take: &Take, focuses: &[Focus], w: f32, springs: &Springs, busy: Busy) -> Vec<Shot> {
    let mut shots: Vec<Shot> = Vec::new();
    for &focus in focuses {
        let from = set_off(take, focus, w, springs).max(WIDE_START);
        let to = stay_until(take, focus, w, busy);
        match shots.last_mut() {
            Some(shot) if from < shot.to + gap(take, shot.last, focus, w) => {
                shot.to = shot.to.max(to);
                shot.last = focus;
            }
            _ => shots.push(Shot { from, to, first: focus, last: focus }),
        }
    }
    let end = take.len().saturating_sub(springs.settle * 3 / 2 + frames(0.35));
    shots.retain_mut(|shot| {
        shot.to = shot.to.min(end);
        shot.to >= shot.from + springs.settle + frames(0.6)
    });
    shots
}

/// When to leave for `focus`: early enough to be there, but not so early
/// that a pointer still on its way there is left out of the picture.
fn set_off(take: &Take, focus: Focus, w: f32, springs: &Springs) -> usize {
    let goal = Area::point(focus.at).framed(w).unwrap_or(WIDE);
    let early = focus.frame.saturating_sub(springs.settle);
    let late = focus.frame.saturating_sub(springs.settle * 6 / 10);
    let unseen = |from: usize| {
        (from..focus.frame)
            .filter(|&i| take.pointer[i] == Pointer::Shown)
            .filter(|&i| !WIDE.mix(goal, springs.done(i - from)).shows(take.at[i], 0.0))
            .count()
    };
    (early..late).find(|&from| unseen(from) < frames(0.1)).unwrap_or(late)
}

fn gap(take: &Take, a: Focus, b: Focus, w: f32) -> usize {
    if take.distance(a.at, b.at) < 0.5 * w { GAP_SAME_VIEW } else { GAP_ELSEWHERE }
}

/// When the camera can leave `focus`: some time after the last thing that
/// happened around it, or when the pointer jumps elsewhere.
fn stay_until(take: &Take, focus: Focus, w: f32, busy: Busy) -> usize {
    let around = |at| Area::point(at).framed(w).unwrap_or(WIDE);
    let mut near = around(focus.at);
    let mut last = focus.frame;
    let (mut typing, mut gone) = (0, 0);
    for i in focus.frame..take.len() {
        if i > last + HOLD {
            // With the pointer at rest, the picture knows whether someone
            // types. It says so in steps of two seconds.
            let now = take.shown[i] as f64 / PATH_FPS;
            if typing > LONGEST_TYPING || !(busy(now, near.into()) || busy(now + 0.5, near.into())) {
                break;
            }
            typing += frames(1.0);
            last = i + frames(1.0) - HOLD;
        }
        if take.lock[i] > 1.0 {
            return i;
        }
        let there = take.pointer[i] != Pointer::Away;
        if there && take.speed[i] < TRAVEL_SPEED && gone == 0 && !near.shows(take.at[i], 0.0) {
            // It wanders off slowly, dragging something: go along.
            near = around(take.at[i]);
        }
        if !there || !near.shows(take.at[i], 0.0) {
            gone += 1;
            if gone > frames(0.15) {
                // Pull back in time to see it go.
                return (i - gone).saturating_sub(frames(0.25)).max(focus.frame + frames(0.5));
            }
            continue;
        }
        gone = 0;
        let hidden = take.pointer[i] == Pointer::Hidden;
        typing += usize::from(hidden);
        if take.speed[i] > 0.03 || (hidden && typing < LONGEST_TYPING) {
            last = i;
        }
    }
    last + HOLD
}

/// One framing the camera holds, and when the pointer needs it.
#[derive(Debug, Clone)]
struct Scene {
    span: Range<usize>,
    area: Area,
    view: View,
}

impl Scene {
    /// The smallest view that has `area` comfortably inside.
    fn new(span: Range<usize>, area: Area, w: f32) -> Self {
        let mut size = w;
        let view = loop {
            match area.framed(size) {
                Some(view) => break view,
                None if size < 0.75 => size *= 1.05,
                // Hardly closer than the whole picture.
                None => break WIDE,
            }
        };
        Scene { span, area, view }
    }

    /// Moves no further from `before` than this scene needs: along an axis on
    /// which everything is in view already, the camera stays.
    fn close_to(&mut self, before: &View) {
        let w = self.view.w;
        if w != before.w {
            return;
        }
        if slot_range(self.area.x, w).contains(&before.x) {
            self.view.x = before.x;
        }
        if slot_range(self.area.y, w).contains(&before.y) {
            self.view.y = before.y;
        }
    }

    fn joined(&self, other: &Scene, w: f32) -> Self {
        let area = self.area.with((other.area.x.0, other.area.y.0)).with((other.area.x.1, other.area.y.1));
        Scene::new(self.span.start..other.span.end, area, w)
    }
}

/// What the camera frames during `shot`: as few views as show everything the
/// pointer does, each held still.
fn frame_shot(take: &Take, rests: &[Range<usize>], shot: &Shot, w: f32, springs: &Springs, targets: &mut [View]) {
    let mut scenes: Vec<Scene> = Vec::new();
    // Frames in which the pointer is somewhere, not on its way there.
    for run in steady_frames(take, shot.first.frame..shot.to.min(take.len())) {
        for i in run {
            let at = take.at[i];
            match scenes.last_mut() {
                Some(scene) if scene.area.with(at).framed(w).is_some() => {
                    scene.span.end = i + 1;
                    scene.area = scene.area.with(at);
                }
                _ => scenes.push(Scene { span: i..i + 1, area: Area::point(at), view: WIDE }),
            }
        }
    }
    for scene in &mut scenes {
        scene.view = scene.area.framed(w).unwrap_or(WIDE);
    }
    let apart = |a: &View, b: &View| {
        let mid = |v: &View| (v.x + v.w / 2.0, v.y + v.w / 2.0);
        take.distance(mid(a), mid(b)) / a.w.min(b.w)
    };
    // Someone who hurries back and forth is shown from further away.
    while let Some(k) = (1..scenes.len().saturating_sub(1)).find(|&k| {
        held(take, rests, &scenes[k].span).len() < frames(1.3)
            && apart(&scenes[k - 1].view, &scenes[k].view) > 0.4
            && apart(&scenes[k].view, &scenes[k + 1].view) > 0.4
    }) {
        let before = apart(&scenes[k - 1].view, &scenes[k].view) < apart(&scenes[k].view, &scenes[k + 1].view);
        let first = if before { k - 1 } else { k };
        scenes[first] = scenes[first].joined(&scenes[first + 1], w);
        scenes.remove(first + 1);
    }
    for k in 1..scenes.len() {
        let before = scenes[k - 1].view;
        scenes[k].close_to(&before);
    }

    let lead = springs.delay + frames(0.05);
    let mut keys: Vec<(usize, View)> = Vec::new();
    for scene in &scenes {
        let hold = held(take, rests, &scene.span);
        let (mut from, to) = (hold.start.saturating_sub(lead).max(shot.from), hold.end.saturating_sub(lead));
        if let Some(&(left, view)) = keys.last() {
            // The pointer may jump; the camera takes its time, and on long
            // ways pulls back to show where it goes.
            let far = apart(&view, &scene.view);
            let time = frames(0.25 + 0.35 * f64::from(far));
            let missing = time.saturating_sub(from.saturating_sub(left));
            let start = left.saturating_sub(missing / 2).max(keys[keys.len() - 2].0).max(from.saturating_sub(frames(1.0)));
            from = from.max(start + time);
            let last = keys.len() - 1;
            keys[last].0 = start;
            if far > 0.5 {
                let mut mid = view.mix(scene.view, 0.5);
                let size = (mid.w * (1.0 + 1.2 * (far - 0.5))).min(1.0);
                mid.x = (mid.x - (size - mid.w) / 2.0).clamp(0.0, 1.0 - size);
                mid.y = (mid.y - (size - mid.w) / 2.0).clamp(0.0, 1.0 - size);
                mid.w = size;
                keys.push(((start + from) / 2, mid));
            }
        }
        keys.push((from, scene.view));
        keys.push((to.max(from), scene.view));
    }
    let Some(&(_, first)) = keys.first() else { return };
    let mut k = 0;
    for (i, target) in targets.iter_mut().enumerate().take(shot.to).skip(shot.from) {
        while k + 1 < keys.len() && keys[k + 1].0 <= i {
            k += 1;
        }
        *target = match (keys[k], keys.get(k + 1)) {
            ((at, _), _) if i < at => first,
            ((at, view), Some(&(next, then))) => view.mix(then, (i - at) as f32 / (next - at).max(1) as f32),
            ((_, view), None) => view,
        };
    }
    // Back out without a tug.
    let back = frames(0.35);
    let from = targets[shot.to.saturating_sub(1)];
    for (i, target) in targets.iter_mut().enumerate().skip(shot.to).take(back) {
        *target = from.mix(WIDE, (i - shot.to) as f32 / back as f32);
    }
}

/// The part of `span` in which the camera holds still: while the pointer
/// rests or clicks. A view it only passes through is a waypoint.
fn held(take: &Take, rests: &[Range<usize>], span: &Range<usize>) -> Range<usize> {
    let mut hold: Option<Range<usize>> = None;
    let mut keep = |r: Range<usize>| {
        hold = Some(hold.take().map_or(r.clone(), |h| h.start.min(r.start)..h.end.max(r.end)));
    };
    let first = rests.partition_point(|r| r.end <= span.start);
    for rest in rests[first..].iter().take_while(|r| r.start < span.end) {
        keep(rest.start.max(span.start)..rest.end.min(span.end));
    }
    let first = take.clicks.partition_point(|&c| c < span.start);
    take.clicks[first..].iter().take_while(|&&c| c < span.end).for_each(|&c| keep(c..c + 1));
    let mid = (span.start + span.end) / 2;
    hold.unwrap_or(mid..mid + 1)
}

/// Stretches of `span` in which the pointer does something: rests, or moves
/// slowly for a while.
fn steady_frames(take: &Take, span: Range<usize>) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    for i in span {
        if matches!(take.pointer[i], Pointer::Away | Pointer::OnRecorder) || take.speed[i] > TRAVEL_SPEED {
            continue;
        }
        match runs.last_mut() {
            Some(run) if run.end == i => run.end = i + 1,
            _ => runs.push(i..i + 1),
        }
    }
    // Setting off and arriving belong to the way.
    let moving = |i: usize| take.speed[i] > 0.1;
    for run in &mut runs {
        let most = frames(0.35).min(run.len() / 2);
        let arriving = run.clone().take(most).take_while(|&i| moving(i)).count();
        let leaving = run.clone().rev().take(most).take_while(|&i| moving(i)).count();
        *run = run.start + arriving..run.end - leaving;
    }
    runs.retain(|r| r.len() >= frames(0.4) || take.clicked_in(r));
    runs
}

/// Where the user holds the zoom, the camera follows the pointer. It is
/// told `lead` frames early what to do, and so moves along with the hand.
fn follow_by_hand(take: &Take, lead: usize, targets: &mut [View]) {
    let mut center: Option<(f32, f32)> = None;
    for i in 0..take.len() {
        let zoom = take.lock[i];
        if zoom <= 1.0 {
            center = None;
            continue;
        }
        let w = 1.0 / zoom.clamp(1.1, 3.5);
        let (x, y) = take.at[i];
        let reach = w * 0.25;
        let (cx, cy) = center.map_or((x, y), |(cx, cy)| {
            (cx.clamp(x - reach, x + reach), cy.clamp(y - reach, y + reach))
        });
        center = Some((cx, cy));
        let at = |c: f32| (c - w / 2.0).clamp(0.0, 1.0 - w);
        targets[i.saturating_sub(lead)] = View { x: at(cx), y: at(cy), w };
        // Nothing automatic shows between the last lead and the release.
        if take.lock.get(i + 1).is_none_or(|&next| next <= 1.0) {
            targets[i.saturating_sub(lead) + 1..=i].fill(WIDE);
        }
    }
}

/// Moves the camera: two critically damped springs in series, stepped at
/// 240 Hz. One alone would set off with a jerk. Both move left, top, and size
/// of the view together, so it heads straight for its target, cannot
/// overshoot it, and never leaves the picture.
struct Springs {
    omega: f32,
    /// Position and speed of both springs, for each of the three.
    state: [[(f32, f32); 2]; 3],
    /// Frames until nine tenths of a movement are done, and until half are.
    settle: usize,
    delay: usize,
}

impl Springs {
    fn new(stiffness: f32) -> Self {
        let omega = 9.0 * (stiffness.clamp(20.0, 260.0) / 60.0).sqrt();
        let start = |v: f32| [(v, 0.0); 2];
        Springs {
            omega,
            state: [start(WIDE.x), start(WIDE.y), start(WIDE.w)],
            settle: (7.6 / omega * PATH_FPS as f32) as usize,
            delay: (3.7 / omega * PATH_FPS as f32) as usize,
        }
    }

    /// How much of a movement is done after `frames`.
    fn done(&self, frames: usize) -> f32 {
        let a = self.omega * frames as f32 / PATH_FPS as f32;
        1.0 - (-a).exp() * (1.0 + a + a * a / 2.0 + a * a * a / 6.0)
    }

    fn step(&mut self, target: View) -> Camera {
        const DT: f32 = 1.0 / 240.0;
        let (k, c) = (self.omega * self.omega, 2.0 * self.omega);
        for (springs, goal) in self.state.iter_mut().zip([target.x, target.y, target.w]) {
            for _ in 0..4 {
                let mut goal = goal;
                for (at, speed) in springs.iter_mut() {
                    *speed += ((goal - *at) * k - *speed * c) * DT;
                    *at += *speed * DT;
                    goal = *at;
                }
            }
        }
        let [x, y, w] = [self.state[0][1].0, self.state[1][1].0, self.state[2][1].0.clamp(0.25, 1.0)];
        (x + w / 2.0, y + w / 2.0, 1.0 / w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASPECT: f32 = 16.0 / 9.0;

    /// A hand that is at each stop (seconds, x, y) in time and clicks there
    /// if told to, recorded for `sec` seconds.
    fn hand(stops: &[(f64, f32, f32, bool)], sec: f64) -> Vec<Moment> {
        (0..(sec * 62.5) as usize)
            .map(|i| {
                let t = i as f64 * 0.016;
                let next = stops.partition_point(|s| s.0 <= t);
                let from = next.checked_sub(1).map_or((0.5, 0.5), |k| (stops[k].1, stops[k].2));
                let (x, y) = stops.get(next).map_or(from, |s| {
                    let k = (1.0 - ((s.0 - t) as f32 - 0.1) / 0.4).clamp(0.0, 1.0);
                    let k = k * k * (3.0 - 2.0 * k);
                    (from.0 + (s.1 - from.0) * k, from.1 + (s.2 - from.1) * k)
                });
                let clicked = stops.iter().any(|s| s.3 && (0.0..0.016).contains(&(t - s.0)));
                Moment { t, x, y, pointer: Pointer::Shown, clicked, lock: 0.0 }
            })
            .collect()
    }

    fn plan(moments: &[Moment], sec: f64) -> Vec<Camera> {
        plan_kept(moments, &[(0.0, sec)], sec)
    }

    fn plan_kept(moments: &[Moment], kept: &[(f64, f64)], sec: f64) -> Vec<Camera> {
        camera_path(moments, kept, (sec * PATH_FPS) as usize, ASPECT, &Style::default(), &|_, _| false)
    }

    /// Where (x, y) is in the camera's view at `t`: 0 to 1 is inside.
    fn seen(path: &[Camera], t: f64, x: f32, y: f32) -> (f32, f32) {
        let (cx, cy, z) = path[(t * PATH_FPS) as usize];
        ((x - cx) * z + 0.5, (y - cy) * z + 0.5)
    }

    fn zoom_at(path: &[Camera], t: f64) -> f32 {
        path[(t * PATH_FPS) as usize].2
    }

    /// How often the camera moves in.
    fn zooms(path: &[Camera]) -> usize {
        path.windows(2).filter(|w| w[0].2 <= 1.5 && w[1].2 > 1.5).count()
    }

    /// The fastest pan (views per second) and its strongest acceleration.
    fn hurry(path: &[Camera]) -> (f32, f32) {
        let fps = PATH_FPS as f32;
        let speed: Vec<(f32, f32)> = path
            .windows(2)
            .map(|w| ((w[1].0 - w[0].0) * w[1].2 * fps, (w[1].1 - w[0].1) * w[1].2 * fps / ASPECT))
            .collect();
        let fastest = speed.iter().map(|v| v.0.hypot(v.1)).fold(0.0, f32::max);
        let jerked = speed.windows(2).map(|v| (v[1].0 - v[0].0).hypot(v[1].1 - v[0].1) * fps).fold(0.0, f32::max);
        (fastest, jerked)
    }

    #[test]
    fn the_camera_is_there_when_the_click_lands() {
        let path = plan(&hand(&[(4.0, 0.3, 0.35, true), (10.0, 0.9, 0.9, true)], 16.0), 16.0);
        assert!(zoom_at(&path, 2.8) < 1.01, "too early");
        for (t, x, y) in [(4.0, 0.3, 0.35), (10.0, 0.9, 0.9)] {
            assert!(zoom_at(&path, t) > 1.85, "{} at the click", zoom_at(&path, t));
            let (u, v) = seen(&path, t, x, y);
            assert!((0.15..0.85).contains(&u) && (0.15..0.85).contains(&v), "click at {u} {v} of the view");
        }
        // Long enough to see what the click did, then out again.
        assert!(zoom_at(&path, 5.5) > 1.95 && zoom_at(&path, 7.5) < 1.1);
        assert_eq!(zooms(&path), 2);
        assert!(zoom_at(&path, 0.0) < 1.001 && path.last().unwrap().2 < 1.01, "wide at the start and end");
    }

    #[test]
    fn it_holds_still_while_someone_types() {
        let mut moments = hand(&[(3.0, 0.4, 0.4, true)], 16.0);
        let still = |path: &[Camera]| {
            let typed = &path[(4.0 * PATH_FPS) as usize..(12.0 * PATH_FPS) as usize];
            typed.iter().all(|c| (c.0 - typed[0].0).abs() + (c.1 - typed[0].1).abs() + (c.2 - typed[0].2).abs() < 0.01)
                && typed[0].2 > 1.9
        };
        assert!(!still(&plan(&moments, 16.0)), "nothing goes on");
        // The picture changes near the pointer.
        let busy = |t: f64, (x, _, w): (f32, f32, f32)| (4.0..12.0).contains(&t) && x < 0.4 && x + w > 0.4;
        assert!(still(&camera_path(&moments, &[(0.0, 16.0)], 960, ASPECT, &Style::default(), &busy)));
        // The app hides the pointer.
        moments.iter_mut().filter(|m| (3.5..12.0).contains(&m.t)).for_each(|m| m.pointer = Pointer::Hidden);
        assert!(still(&plan(&moments, 16.0)));
    }

    #[test]
    fn clicks_that_belong_together_are_one_calm_zoom() {
        let form = [(3.0, 0.42, 0.3, true), (5.4, 0.42, 0.38, true), (7.8, 0.45, 0.46, true), (10.0, 0.5, 0.55, true)];
        let path = plan(&hand(&form, 16.0), 16.0);
        assert_eq!(zooms(&path), 1);
        let held = &path[(3.6 * PATH_FPS) as usize..(11.0 * PATH_FPS) as usize];
        assert!(held.iter().all(|c| c.2 > 1.7), "stays in between the fields");
        assert!(hurry(held).0 < 0.4);
    }

    #[test]
    fn it_never_hurries() {
        // Back and forth across the screen, slowly and in haste.
        for pause in [4.0, 2.5, 1.2] {
            let corners = [(0.1, 0.15), (0.9, 0.85), (0.12, 0.8), (0.88, 0.2), (0.5, 0.5)];
            let stops: Vec<_> =
                corners.iter().enumerate().map(|(i, c)| (3.0 + pause * i as f64, c.0, c.1, true)).collect();
            let path = plan(&hand(&stops, 24.0), 24.0);
            let (fastest, jerked) = hurry(&path);
            assert!(fastest < 1.3 && jerked < 7.5, "pause {pause}: {fastest} views/s, {jerked} views/s²");
        }
    }

    #[test]
    fn a_cut_is_no_reason_to_jump() {
        // The pointer is elsewhere after the cut, and clicks right away.
        let moments = hand(&[(3.0, 0.2, 0.2, true), (8.0, 0.8, 0.8, false), (12.5, 0.8, 0.8, true)], 18.0);
        let kept = [(0.0, 4.5), (12.0, 18.0)];
        let path = plan_kept(&moments, &kept, 18.0);
        let video: Vec<Camera> = kept
            .iter()
            .flat_map(|&(a, b)| path[(a * PATH_FPS) as usize..(b * PATH_FPS) as usize].to_vec())
            .collect();
        let (fastest, jerked) = hurry(&video);
        assert!(fastest < 1.3 && jerked < 7.5, "{fastest} views/s, {jerked} views/s²");
        assert!(zoom_at(&path, 12.5) > 1.6, "it left for the click before the cut");
        // A click that was cut out is worth no zoom.
        let moments = hand(&[(6.0, 0.8, 0.8, true)], 14.0);
        let clicks_only = Style { on_rest: false, ..Default::default() };
        let path = camera_path(&moments, &[(0.0, 5.0), (9.0, 14.0)], 840, ASPECT, &clicks_only, &|_, _| false);
        assert_eq!(zooms(&path), 0);
    }

    #[test]
    fn it_does_not_wander_while_nothing_happens() {
        let mut moments = hand(&[(3.0, 0.3, 0.3, true)], 60.0);
        for (i, m) in moments.iter_mut().enumerate() {
            m.x += 0.0008 * (i as f32 * 0.7).sin();
        }
        let path = plan(&moments, 60.0);
        assert_eq!(zooms(&path), 1);
        assert!(path[(8.0 * PATH_FPS) as usize..].iter().all(|c| (c.2 - 1.0).abs() < 1e-3));
    }

    #[test]
    fn a_pointer_that_is_gone_or_on_the_recorder_attracts_nothing() {
        for pointer in [Pointer::Away, Pointer::OnRecorder] {
            let mut moments = hand(&[(3.0, 0.5, 0.03, true), (6.0, 0.7, 0.6, true)], 12.0);
            moments.iter_mut().filter(|m| m.t < 5.0).for_each(|m| m.pointer = pointer);
            let path = plan(&moments, 12.0);
            assert_eq!(zooms(&path), 1, "{pointer:?}");
            assert!(zoom_at(&path, 3.5) < 1.01 && zoom_at(&path, 6.4) > 1.8, "{pointer:?}");
        }
    }

    #[test]
    fn resting_counts_where_clicks_are_unknown() {
        // Two stops worth a look, and one on the way.
        let stops = [(3.0, 0.25, 0.3, false), (7.0, 0.6, 0.1, false), (7.3, 0.8, 0.75, false)];
        let path = plan(&hand(&stops, 14.0), 14.0);
        assert_eq!(zooms(&path), 2);
        let (u, v) = seen(&path, 8.3, 0.8, 0.75);
        assert!((0.0..1.0).contains(&u) && (0.0..1.0).contains(&v) && zoom_at(&path, 8.3) > 1.9);
        let clicks_only = Style { on_rest: false, ..Default::default() };
        let path = camera_path(&hand(&stops, 14.0), &[(0.0, 14.0)], 840, ASPECT, &clicks_only, &|_, _| false);
        assert_eq!(zooms(&path), 0);
    }

    #[test]
    fn a_zoom_by_hand_follows_the_pointer_and_ends_when_told() {
        let mut moments = hand(&[(4.0, 0.3, 0.3, false), (6.0, 0.7, 0.6, false)], 14.0);
        moments.iter_mut().filter(|m| (3.0..8.0).contains(&m.t)).for_each(|m| m.lock = 2.5);
        let nothing = Style { on_click: false, on_rest: false, ..Default::default() };
        let path = camera_path(&moments, &[(0.0, 14.0)], 840, ASPECT, &nothing, &|_, _| false);
        assert!(zoom_at(&path, 4.5) > 2.4 && zoom_at(&path, 7.4) > 2.4 && zoom_at(&path, 9.5) < 1.05);
        let (u, v) = seen(&path, 7.0, 0.7, 0.6);
        assert!((0.1..0.9).contains(&u) && (0.1..0.9).contains(&v), "pointer at {u} {v} of the view");
    }

    #[test]
    fn odd_input_gives_a_usable_path() {
        let good = hand(&[(2.0, 0.3, 0.3, true)], 6.0);
        let mut broken = good.clone();
        broken[40].x = f32::NAN;
        broken[41].t = f64::NAN;
        broken[42].y = f32::INFINITY;
        let one = [good[0]];
        let late: Vec<Moment> = good.iter().map(|m| Moment { t: m.t + 100.0, ..*m }).collect();
        for moments in [&[][..], &one, &good[..], &broken, &late] {
            for kept in [&[][..], &[(0.0, 6.0)], &[(0.0, 0.0)], &[(0.0, 2.1), (2.1, 2.12), (5.0, 60.0)]] {
                let path = plan_kept(moments, kept, 6.0);
                assert_eq!(path.len(), 360);
                assert!(path.iter().all(|c| {
                    let half = 0.5 / c.2;
                    (1.0..4.01).contains(&c.2) && c.0 >= half - 1e-3 && c.0 <= 1.001 - half && c.1 >= half - 1e-3 && c.1 <= 1.001 - half
                }));
            }
        }
        assert!(plan_kept(&good, &[(0.0, 6.0)], 0.0).is_empty());
    }
}
