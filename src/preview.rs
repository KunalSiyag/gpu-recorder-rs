//! The editor's preview: the pictures and the sound the export will have,
//! made from the same files by the same code, only smaller.
//!
//! Decoded pictures around the playhead are kept on a shelf, one for the
//! capture and one for the camera. Two FFmpeg processes fill each: while one
//! goes on where it is, the other starts where pictures will be needed next,
//! after a cut or where the playhead was dragged. One thread gets those of the
//! camera ready, another one paints.

use crate::activity::Changes;
use crate::backdrop::{self, LiveBackdrop};
use crate::edit::Take;
use crate::ffmpeg::{VideoEncoder, VideoInfo};
use crate::framing;
use crate::person::Room;
use crate::playback::{self, Playing};
use crate::resample::{bytes, bytes_mut};
use crate::settings::{Aspect, BackgroundKind, CameraLayout, ExportFormat, RoomBlur};
use crate::sound::{Sound, WITHOUT_GAPS};
use crate::studio_render::{
    audio_select, camera_moment, frames_from, kept_ranges, on_frames, Motion, Painter, RenderJob, Telemetry,
};
use crate::voice::{Format, Leveler};
use crate::webcam::{self, Picture, Reel};
use parking_lot::{Condvar, Mutex};
use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Pictures are not painted larger than this; the window scales them.
const MOST_PIXELS: f64 = 1280.0 * 720.0;
/// Memory for decoded pictures: a second or two of them, however long the
/// recording is.
const CAPTURE_BYTES: usize = 144 << 20;
/// The same for the camera's, and again for those that are ready to draw.
const CAMERA_BYTES: usize = 28 << 20;
/// Pictures painted ahead while playing.
const AHEAD: usize = 6;
/// A process that nobody needed for this long gives its memory back.
const IDLE: Duration = Duration::from_secs(20);

/// A finished picture.
pub struct Shot {
    pub size: (usize, usize),
    /// BGRx rows.
    pub rows: Vec<u8>,
    /// The frame of the capture it shows.
    pub frame: u64,
}

/// What the editor should know about.
pub enum News {
    /// A picture is ready, see [`Preview::shot`].
    Picture,
    /// It played to the end.
    Ended,
    /// It started playing without sound, as there is no way to play it.
    Silent,
    Problem(String),
}

/// Tells the painting thread that something changed.
#[derive(Default)]
struct Bell {
    rung: Mutex<u64>,
    change: Condvar,
}

impl Bell {
    fn ring(&self) {
        *self.rung.lock() += 1;
        self.change.notify_all();
    }

    fn count(&self) -> u64 {
        *self.rung.lock()
    }

    /// Waits until it rang since `count`, but not longer than `at_most`.
    fn wait(&self, count: u64, at_most: Duration) {
        let mut rung = self.rung.lock();
        if *rung == count {
            self.change.wait_for(&mut rung, at_most);
        }
    }
}

// ------------------------------------------------------------- decoding

/// Makes the FFmpeg that writes a file's pictures as raw 4:2:0 from picture
/// `n` on, and says which one it starts with, if that is a little earlier.
type Source = Box<dyn Fn(u64) -> (Command, u64) + Send + Sync>;

/// Pictures to have, from `from` up to `to`.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Wanted {
    from: u64,
    to: u64,
    /// More will follow after `to` as the playhead moves on.
    grows: bool,
}

struct Shelf {
    pictures: BTreeMap<u64, Arc<Vec<u16>>>,
    /// Most urgent first.
    wanted: Vec<Wanted>,
    /// What each process gives next, while it runs.
    at: [Option<u64>; 2],
    /// The file has no pictures from this one on.
    end: u64,
    closed: bool,
}

impl Shelf {
    fn wants(&self, n: u64) -> bool {
        self.wanted.iter().any(|w| (w.from..w.to).contains(&n))
    }

    /// The picture that process `me` should get next. Reading on over
    /// `forward` pictures is quicker than starting again.
    fn next_for(&self, me: usize, forward: u64) -> Option<u64> {
        let steps = |i: usize, n: u64| self.at[i].filter(|&at| at <= n && n - at <= forward).map(|at| n - at);
        // The other one is needed for a range that goes on in a moment.
        let mut bound = false;
        for w in &self.wanted {
            let Some(n) = (w.from..w.to.min(self.end)).find(|n| !self.pictures.contains_key(n)) else {
                if w.grows && self.at[me] == Some(w.to) {
                    return None;
                }
                bound |= w.grows && self.at[1 - me] == Some(w.to);
                continue;
            };
            let mine = match (steps(me, n), steps(1 - me, n).filter(|_| !bound)) {
                (Some(mine), Some(theirs)) => mine < theirs || (mine == theirs && me == 0),
                (None, Some(_)) => false,
                (_, None) => true,
            };
            if mine {
                return Some(n);
            }
            bound |= w.grows;
        }
        None
    }

    fn put(&mut self, n: u64, picture: Vec<u16>, most: usize) {
        self.pictures.insert(n, Arc::new(picture));
        let focus = self.wanted.first().map_or(n, |w| w.from);
        while self.pictures.len() > most {
            let spare = self.pictures.keys().copied().filter(|&n| !self.wants(n));
            let Some(farthest) = spare.max_by_key(|n| n.abs_diff(focus)) else { break };
            self.pictures.remove(&farthest);
        }
    }
}

struct Decoder {
    child: Child,
    out: ChildStdout,
    next: u64,
}

impl Decoder {
    fn start(source: &Source, n: u64) -> Option<Self> {
        let (mut command, next) = source(n);
        let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        let out = child.stdout.take()?;
        Some(Self { child, out, next })
    }

    /// The next picture and its number.
    fn read(&mut self, words: usize) -> Option<(u64, Vec<u16>)> {
        let mut picture = vec![0u16; words];
        self.out.read_exact(bytes_mut(&mut picture)).ok()?;
        self.next += 1;
        Some((self.next - 1, picture))
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Decoded pictures of one file, fetched before they are needed.
struct Shelves {
    shelf: Mutex<Shelf>,
    change: Condvar,
    size: (usize, usize),
    /// How many pictures there is room for.
    most: usize,
    /// How many are read quicker than skipped.
    forward: u64,
    /// Told about every picture that arrives.
    desk: Arc<Desk>,
}

impl Shelves {
    /// For `end` pictures, as far as is known, of `size`.
    fn new(source: Source, size: (usize, usize), end: u64, forward: u64, room: usize, desk: Arc<Desk>) -> Arc<Self> {
        let shelf =
            Shelf { pictures: BTreeMap::new(), wanted: Vec::new(), at: [None; 2], end: end.max(1), closed: false };
        let most = (room / (size.0 * size.1 * 3 / 2)).max(8);
        let this = Arc::new(Self { shelf: Mutex::new(shelf), change: Condvar::new(), size, most, forward, desk });
        let source = Arc::new(source);
        for me in 0..2 {
            let (this, source) = (this.clone(), source.clone());
            std::thread::spawn(move || this.fill(me, &source));
        }
        this
    }

    /// The work of one process.
    fn fill(&self, me: usize, source: &Source) {
        let words = self.size.0 * self.size.1 * 3 / 4;
        let mut decoder: Option<Decoder> = None;
        loop {
            let mut shelf = self.shelf.lock();
            let n = loop {
                if shelf.closed {
                    return;
                }
                if let Some(n) = shelf.next_for(me, self.forward) {
                    break n;
                }
                if self.change.wait_for(&mut shelf, IDLE).timed_out() && decoder.is_some() {
                    shelf.at[me] = None;
                    decoder = None;
                }
            };
            if !decoder.as_ref().is_some_and(|d| d.next <= n && n - d.next <= self.forward) {
                // Claimed, so that the other one goes elsewhere.
                shelf.at[me] = Some(n);
                decoder = None;
            }
            drop(shelf);

            let fresh = decoder.is_none();
            if fresh {
                decoder = Decoder::start(source, n);
            }
            if let Some((k, picture)) = decoder.as_mut().and_then(|d| d.read(words)) {
                let mut shelf = self.shelf.lock();
                shelf.at[me] = Some(k + 1);
                shelf.put(k, picture, self.most);
            } else {
                // The file ends here, or somewhere before.
                let end = decoder.take().map_or(0, |d| d.next);
                let end = if fresh { self.find_end(source, n) } else { end };
                let mut shelf = self.shelf.lock();
                shelf.at[me] = None;
                shelf.end = shelf.end.min(end);
            }
            self.change.notify_all();
            self.desk.bell.ring();
        }
    }

    /// Where the file ends, given that it has no picture `n`: lengths are
    /// stated a few pictures too long, and after a crash up to two seconds.
    fn find_end(&self, source: &Source, n: u64) -> u64 {
        let words = self.size.0 * self.size.1 * 3 / 4;
        for back in [20, 150, 1500] {
            let Some(mut decoder) = Decoder::start(source, n.saturating_sub(back)) else { return 0 };
            let mut found = false;
            while let Some((k, picture)) = decoder.read(words) {
                found = true;
                self.shelf.lock().put(k, picture, self.most);
            }
            if found || n <= back {
                return if found { decoder.next } else { 0 };
            }
        }
        n.saturating_sub(1500)
    }

    fn want(&self, mut wanted: Vec<Wanted>) {
        // Not more than there is room for, or pictures would be thrown out
        // and fetched again without end.
        let mut left = self.most as u64 - 2;
        for w in &mut wanted {
            w.to = w.to.min(w.from + left);
            left -= w.to.saturating_sub(w.from);
        }
        wanted.retain(|w| w.to > w.from);
        let mut shelf = self.shelf.lock();
        if shelf.wanted != wanted {
            shelf.wanted = wanted;
            self.change.notify_all();
        }
    }

    fn get(&self, n: u64) -> Option<Arc<Vec<u16>>> {
        self.shelf.lock().pictures.get(&n).cloned()
    }

    fn end(&self) -> u64 {
        self.shelf.lock().end
    }

    /// What to have while standing on picture `n`: enough to step in both
    /// directions without waiting.
    fn want_around(&self, n: u64) {
        let shelf = self.shelf.lock();
        let has = |k: u64| shelf.pictures.contains_key(&k);
        let back = if has(n) && !(n.saturating_sub(4)..n).all(has) { 30 } else { 8 };
        drop(shelf);
        self.want(vec![Wanted { from: n.saturating_sub(back), to: n + 6, grows: false }]);
    }

    fn close(&self) {
        self.shelf.lock().closed = true;
        self.change.notify_all();
    }
}

/// Gets the camera's pictures ready to draw before they are needed: where the
/// room is blurred, that takes longer than painting.
struct Darkroom {
    raw: Arc<Shelves>,
    /// Locked after the shelf, if both are.
    tray: Mutex<Tray>,
}

#[derive(Default)]
struct Tray {
    ready: BTreeMap<u64, Arc<Picture>>,
    /// The one that is needed first; the nearer to it, the sooner.
    focus: u64,
    closed: bool,
}

impl Darkroom {
    fn new(raw: Arc<Shelves>, mirror: bool, backdrop: Option<LiveBackdrop>) -> Arc<Self> {
        let this = Arc::new(Self { raw, tray: Mutex::default() });
        let at_work = this.clone();
        std::thread::spawn(move || at_work.work(mirror, backdrop));
        this
    }

    fn work(&self, mirror: bool, mut backdrop: Option<LiveBackdrop>) {
        while let Some((n, raw)) = self.next() {
            let mut picture = webcam::prepare(bytes(&raw), self.raw.size, mirror);
            if let Some(backdrop) = &mut backdrop {
                backdrop.blur_number(n as usize, &mut picture);
            }
            self.put(n, picture);
            self.raw.desk.bell.ring();
        }
    }

    /// The next picture to get ready, once it is decoded. `None` at the end.
    fn next(&self) -> Option<(u64, Arc<Vec<u16>>)> {
        let mut shelf = self.raw.shelf.lock();
        loop {
            let tray = self.tray.lock();
            if shelf.closed || tray.closed {
                return None;
            }
            let open = |n: u64| shelf.wants(n) && !tray.ready.contains_key(&n);
            let n = if open(tray.focus) && tray.focus < shelf.end {
                // Nothing else is as urgent, even if it is there already.
                Some(tray.focus)
            } else {
                shelf.pictures.keys().copied().filter(|&n| open(n)).min_by_key(|n| n.abs_diff(tray.focus))
            };
            drop(tray);
            if let Some((n, raw)) = n.and_then(|n| Some((n, shelf.pictures.get(&n)?.clone()))) {
                return Some((n, raw));
            }
            self.raw.change.wait(&mut shelf);
        }
    }

    fn put(&self, n: u64, picture: Picture) {
        let (shelf, mut tray) = (self.raw.shelf.lock(), self.tray.lock());
        tray.ready.insert(n, Arc::new(picture));
        while tray.ready.len() > self.raw.most {
            let spare = tray.ready.keys().copied().filter(|&n| !shelf.wants(n));
            let Some(farthest) = spare.max_by_key(|n| n.abs_diff(tray.focus)) else { break };
            tray.ready.remove(&farthest);
        }
    }

    fn get(&self, n: u64) -> Option<Arc<Picture>> {
        self.tray.lock().ready.get(&n).cloned()
    }

    fn focus(&self, n: u64) {
        self.tray.lock().focus = n;
    }

    fn close(&self) {
        let shelf = self.raw.shelf.lock();
        self.tray.lock().closed = true;
        drop(shelf);
        self.raw.change.notify_all();
    }
}

// -------------------------------------------------------------- the plan

/// What is rendered, and which frames of the capture that takes.
struct Plan {
    job: RenderJob,
    /// From `.0` up to `.1`, in order.
    kept: Vec<(u64, u64)>,
}

impl Plan {
    /// The frames that `studio_render::render` keeps.
    fn new(job: RenderJob, info: &VideoInfo) -> Self {
        let fps = job.fps as f64;
        let video_sec = (info.duration_sec - info.video_start_sec).max(0.0);
        let last = ((video_sec * fps).round() as u64).max(1);
        let kept = if job.cuts.is_empty() {
            vec![(0, last)]
        } else {
            on_frames(kept_ranges(&job.cuts, video_sec + 1.0), fps)
                .into_iter()
                .map(|(a, b)| ((a * fps).round() as u64, ((b * fps).round() as u64).min(last)))
                .filter(|(a, b)| b > a)
                .collect()
        };
        Self { job, kept }
    }

    /// How many frames the video has.
    fn len(&self) -> u64 {
        self.kept.iter().map(|(a, b)| b - a).sum()
    }

    /// The frame of the capture that is frame `i` of the video, and up to
    /// where the video goes on without a cut.
    fn frame(&self, mut i: u64) -> Option<(u64, u64)> {
        for &(a, b) in &self.kept {
            if i < b - a {
                return Some((a + i, b));
            }
            i -= b - a;
        }
        None
    }

    /// Where in the video frame `n` of the capture is; a cut one counts as
    /// the next that is not.
    fn index(&self, n: u64) -> u64 {
        self.kept.iter().map(|&(a, b)| n.clamp(a, b) - a).sum()
    }
}

/// The size a `w` x `h` picture has in `room`, even and not larger than it is.
fn fitted((w, h): (usize, usize), room: (usize, usize)) -> (usize, usize) {
    let scale = (room.0 as f64 / w as f64).min(room.1 as f64 / h as f64).min(1.0);
    let scale = scale.min((MOST_PIXELS / (w * h) as f64).sqrt());
    let even = |v: usize| (((v as f64 * scale) / 2.0).floor() as usize * 2).max(16);
    (even(w), even(h))
}

// -------------------------------------------------------------- the desk

/// What the editor wants to see.
#[derive(Clone)]
struct Wish {
    plan: Arc<Plan>,
    /// Pixels there are for it.
    room: (usize, usize),
    /// Frame of the capture to stand on, or to play from.
    frame: u64,
    /// Plays, this many times as fast as it was recorded.
    speed: Option<f64>,
    /// Counts how often the playhead was put somewhere.
    turn: u64,
    closed: bool,
}

/// Which moment of what is playing is due.
enum Clock {
    Sound(Playing),
    Wall(Instant),
}

impl Clock {
    fn position(&self) -> f64 {
        match self {
            Clock::Sound(sound) => sound.position(),
            Clock::Wall(started) => started.elapsed().as_secs_f64(),
        }
    }
}

const AT_ONCE: f64 = f64::NEG_INFINITY;
/// A picture that is fetched now is drawn at the next refresh of the screen
/// and seen after the one that follows; the sound is counted as it is heard.
const TO_THE_SCREEN: f64 = 0.035;

struct Painted {
    turn: u64,
    /// When it is due by the clock, or `AT_ONCE` when nothing plays.
    due: f64,
    shot: Shot,
}

/// Where the editor and the painting thread leave things for each other.
struct Desk {
    wish: Mutex<Wish>,
    bell: Bell,
    /// Soonest first.
    painted: Mutex<VecDeque<Painted>>,
    /// Runs while something plays.
    clock: Mutex<Option<Clock>>,
    news: Box<dyn Fn(News) + Send + Sync>,
}

/// The preview of an open take.
pub struct Preview {
    desk: Arc<Desk>,
    take: Arc<Take>,
}

impl Preview {
    pub fn open(take: Arc<Take>, first: RenderJob, news: impl Fn(News) + Send + Sync + 'static) -> Self {
        let plan = Arc::new(Plan::new(first, &take.info));
        let wish = Wish { plan, room: (960, 540), frame: 0, speed: None, turn: 0, closed: false };
        let desk = Arc::new(Desk {
            wish: Mutex::new(wish),
            bell: Bell::default(),
            painted: Mutex::default(),
            clock: Mutex::new(None),
            news: Box::new(news),
        });
        let (mine, material) = (desk.clone(), take.clone());
        let studio = std::thread::Builder::new().name("hypergsr-preview".into());
        if let Err(err) = studio.spawn(move || Studio::new(mine, material).run()) {
            (desk.news)(News::Problem(format!("the preview cannot run: {err}")));
        }
        Self { desk, take }
    }

    fn change(&self, change: impl FnOnce(&mut Wish)) {
        change(&mut self.desk.wish.lock());
        self.desk.bell.ring();
    }

    /// Shows what `job` renders from now on. What is playing goes on.
    pub fn set(&self, job: RenderJob) {
        let plan = Arc::new(Plan::new(job, &self.take.info));
        self.change(|wish| wish.plan = plan);
    }

    /// Paints for a place of `w` x `h` pixels.
    pub fn resize(&self, w: usize, h: usize) {
        self.change(|wish| wish.room = (w.max(64), h.max(64)));
    }

    /// The frame of the capture that take second `t` shows.
    pub fn frame_at(&self, t: f64) -> u64 {
        let fps = self.frame_rate();
        // A hair of tolerance: `t` is often a multiple of a frame itself.
        let exact = self.take.timeline.seen(t) * fps + 1e-4;
        // Pauses end on the frame that the render rounds them to.
        let removed = self.take.project.as_ref().map_or(&[][..], |p| p.removed());
        let removed: Vec<(u64, u64)> =
            removed.iter().map(|r| ((r.0 * fps).round() as u64, (r.1 * fps).round() as u64)).collect();
        let past = |n: u64| removed.iter().find(|r| (r.0..r.1).contains(&n)).map_or(n, |r| r.1);
        let (n, next) = (past(exact.floor() as u64), past(exact.floor() as u64 + 1));
        // Cuts seldom end between two pictures. The render rounds them, so at
        // the end of a cut the picture may be one that is still cut out.
        if exact.fract() >= 0.5 && !self.keeps(n) && self.keeps(next) {
            return next;
        }
        n
    }

    pub fn time_of(&self, frame: u64) -> f64 {
        self.take.timeline.take(frame as f64 / self.frame_rate())
    }

    pub fn frame_rate(&self) -> f64 {
        self.take.fps() as f64
    }

    /// Whether the finished video has this frame.
    pub fn keeps(&self, frame: u64) -> bool {
        self.desk.wish.lock().plan.kept.iter().any(|r| (r.0..r.1).contains(&frame))
    }

    /// The first picture of the finished video after a cut that ends at take
    /// second `edge`, or at its beginning.
    pub fn after(&self, edge: f64) -> f64 {
        let from = (self.take.timeline.capture(edge) * self.frame_rate()).round() as u64;
        let plan = self.desk.wish.lock().plan.clone();
        let first = plan.kept.iter().find(|r| r.1 > from).map(|r| r.0.max(from));
        first.map_or(edge, |n| self.time_of(n))
    }

    /// The last picture of the finished video before a cut that begins at
    /// take second `edge`, or before the end of the video.
    pub fn before(&self, edge: f64) -> f64 {
        let end = (self.take.timeline.capture(edge) * self.frame_rate()).round() as u64;
        let plan = self.desk.wish.lock().plan.clone();
        let last = plan.kept.iter().take_while(|r| r.0 < end).last().map(|r| r.1.min(end) - 1);
        last.map_or(edge, |n| self.time_of(n))
    }

    /// The moment `by` frames of the finished video away from `t`. In a part
    /// that is cut out it goes through that part.
    pub fn stepped(&self, t: f64, by: i64) -> f64 {
        let n = self.frame_at(t);
        if !self.keeps(n) {
            return (t + by as f64 / self.frame_rate()).max(0.0);
        }
        let plan = self.desk.wish.lock().plan.clone();
        let i = plan.index(n).saturating_add_signed(by).min(plan.len() - 1);
        plan.frame(i).map_or(t, |f| self.time_of(f.0))
    }

    /// Stops and stands on the moment `t`.
    pub fn show(&self, t: f64) {
        self.go(t, None);
    }

    /// Plays from the moment `t` on.
    pub fn play(&self, t: f64, speed: f64) {
        self.go(t, Some(speed));
    }

    fn go(&self, t: f64, speed: Option<f64>) {
        let frame = self.frame_at(t);
        self.change(|wish| {
            (wish.frame, wish.speed) = (frame, speed);
            wish.turn += 1;
        });
    }

    /// The picture to show now, if it is a new one.
    pub fn shot(&self) -> Option<Shot> {
        let (turn, playing) = {
            let wish = self.desk.wish.lock();
            (wish.turn, wish.speed.is_some())
        };
        let now = match (playing, &*self.desk.clock.lock()) {
            (false, _) => f64::INFINITY,
            // Nearer to the moment a picture is due than to the next one.
            (true, Some(clock)) => clock.position() + TO_THE_SCREEN,
            (true, None) => return None,
        };
        let mut painted = self.desk.painted.lock();
        // Pictures from before the playhead was put elsewhere are only of use
        // while it is being dragged.
        painted.retain(|p| p.turn == turn || (!playing && p.due == AT_ONCE));
        let due = painted.iter().take_while(|p| p.due <= now).count();
        let shot = painted.drain(..due).next_back().map(|p| p.shot);
        drop(painted);
        if shot.is_some() {
            self.desk.bell.ring();
        }
        shot
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.change(|wish| wish.closed = true);
    }
}

// ---------------------------------------------------------- the painting

/// What a [`Painter`] is made for.
#[derive(PartialEq, Clone)]
struct Setup {
    aspect: Aspect,
    background: BackgroundKind,
    split: bool,
    /// Size of the decoded pictures, and of the painted ones.
    src: (usize, usize),
    out: (usize, usize),
}

/// What is playing.
struct Run {
    plan: Arc<Plan>,
    turn: u64,
    speed: f64,
    /// Frame of the video it started with, and the next to paint.
    first: u64,
    next: u64,
    /// Until the clock has it.
    sound: Option<Playing>,
    ended: bool,
}

impl Run {
    fn length(&self) -> f64 {
        self.due(self.plan.len().max(self.first))
    }

    /// When frame `i` of the video is due.
    fn due(&self, i: u64) -> f64 {
        (i - self.first) as f64 / self.plan.job.fps as f64 / self.speed
    }

    /// The frame that is due at `now`.
    fn at(&self, now: f64) -> u64 {
        self.first + (now.max(0.0) * self.speed * self.plan.job.fps as f64) as u64
    }
}

/// Something about the recording that takes a while to find out. The preview
/// goes on without it and has it when it is there.
struct Later<T>(Option<Arc<OnceLock<T>>>);

impl<T: Send + Sync + 'static> Later<T> {
    /// What it is, if that is known by now. The first to ask has it found
    /// out.
    fn get(&mut self, desk: &Arc<Desk>, find: impl FnOnce() -> T + Send + 'static) -> Option<&T> {
        let slot = self.0.get_or_insert_with(|| {
            let slot = Arc::new(OnceLock::new());
            let (found, desk) = (slot.clone(), desk.clone());
            std::thread::spawn(move || {
                let _ = found.set(find());
                desk.bell.ring();
            });
            slot
        });
        slot.get()
    }

    fn known(&self) -> Option<&T> {
        self.0.as_ref()?.get()
    }
}

/// The camera's file: the size of its pictures, and when they were taken.
type Camera = ((usize, usize), Arc<Reel>);

/// What pictures are painted with, apart from the plan. When it changes,
/// those painted before are out of date.
#[derive(Default, PartialEq, Clone)]
struct Known {
    /// What the zoom is planned without, once it is planned.
    cuts: Option<Vec<(f64, f64)>>,
    changes: bool,
    faces: bool,
    /// The blur, and whether the room was looked at.
    blur: (RoomBlur, bool),
}

/// The painting thread.
struct Studio {
    desk: Arc<Desk>,
    take: Arc<Take>,
    motion: Motion,
    /// What the zoom follows; it is planned for the cuts in `known`.
    telemetry: Option<Telemetry>,
    changes: Later<Changes>,
    /// `None` for a camera that cannot be read.
    camera: Later<Option<Camera>>,
    faces: Later<Arc<framing::Path>>,
    room: Later<Arc<Option<Room>>>,
    known: Known,
    plan: Option<Arc<Plan>>,
    painter: Option<(Setup, Painter)>,
    capture_shelf: Option<Arc<Shelves>>,
    camera_shelf: Option<Arc<Shelves>>,
    darkroom: Option<Arc<Darkroom>>,
    /// The frame painted last, if what it shows still holds.
    shown: Option<u64>,
    run: Option<Run>,
    pool: Option<rayon::ThreadPool>,
    output: Vec<u16>,
    scratch: Vec<u16>,
    /// What levels the voice, if it is to be.
    leveler: Later<Option<Leveler>>,
    told_silent: bool,
}

impl Studio {
    fn new(desk: Arc<Desk>, take: Arc<Take>) -> Self {
        let (plan, info) = (desk.wish.lock().plan.clone(), &take.info);
        // All of its telemetry, whether it is used now or not.
        let recorded = take.project.as_ref().map_or(&plan.job, |p| &p.job);
        let recorded = RenderJob { auto_zoom: true, click_ripples: true, ..recorded.clone() };
        let motion = Motion::new(&recorded, info, None);
        let telemetry = Telemetry::new(&recorded, seconds(info), (info.width, info.height));
        let mut leveler = Later(None);
        if plan.job.level_voice && info.has_audio {
            // Measured over all of the take: the loudness of a voice does not
            // depend on which of its pauses were cut.
            let start = info.video_start_sec;
            let kept = kept_ranges(take.project.as_ref().map_or(&[], |p| p.removed()), f64::INFINITY);
            let parts = kept.into_iter().map(|(a, b)| (a + start, b + start)).collect();
            let sound = Sound { file: take.source().to_path_buf(), parts, level: true };
            leveler.get(&desk, move || sound.leveler(|_| Ok(()), || true).0);
        }
        // A few threads keep up easily and leave the others asleep.
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).thread_name(|i| format!("hypergsr-preview-{i}"));
        Self {
            desk,
            take,
            motion,
            telemetry,
            changes: Later(None),
            camera: Later(None),
            faces: Later(None),
            room: Later(None),
            known: Known::default(),
            plan: None,
            painter: None,
            capture_shelf: None,
            camera_shelf: None,
            darkroom: None,
            shown: None,
            run: None,
            pool: pool.build().ok(),
            output: Vec::new(),
            scratch: Vec::new(),
            leveler,
            told_silent: false,
        }
    }

    fn run(mut self) {
        loop {
            let count = self.desk.bell.count();
            let wish = self.desk.wish.lock().clone();
            if wish.closed {
                break;
            }
            let wait = match self.prepare(&wish) {
                Err(err) => {
                    (self.desk.news)(News::Problem(format!("{err:#}")));
                    Duration::from_secs(60)
                }
                Ok(()) => match wish.speed {
                    Some(speed) => self.play(&wish, speed),
                    None => self.stand(&wish),
                },
            };
            self.desk.bell.wait(count, wait);
        }
        *self.desk.clock.lock() = None;
        for shelf in self.capture_shelf.iter().chain(&self.camera_shelf) {
            shelf.close();
        }
    }

    /// Learns what `job` needs to know about the recording, and gets ready
    /// for what is new. Returns whether there was something.
    fn learn(&mut self, job: &RenderJob) -> bool {
        let desk = &self.desk;
        let mut known = Known::default();
        if let Some(telemetry) = self.telemetry.as_ref().filter(|_| job.auto_zoom) {
            let take = self.take.clone();
            let changes = self.changes.get(desk, move || Changes::read(take.source()));
            (known.cuts, known.changes) = (Some(job.cuts.clone()), changes.is_some());
            if (&known.cuts, known.changes) != (&self.known.cuts, self.known.changes) {
                self.motion.follow(telemetry, &job.cuts, changes);
            }
        }
        if let Some(clip) = &job.webcam {
            let path = clip.path.clone();
            self.camera.get(desk, move || {
                let info = crate::ffmpeg::probe_video(&path).ok()?;
                Some(((info.width, info.height), Arc::new(Reel::open(&path, info))))
            });
            if clip.follow {
                let clip = clip.clone();
                if let Some(path) = self.faces.get(desk, move || backdrop::face_path(&clip)) {
                    self.motion.know_faces(path.clone());
                    known.faces = true;
                }
            }
            if clip.blur != RoomBlur::Off {
                let looked_at = clip.clone();
                let room = self.room.get(desk, move || backdrop::room(&looked_at));
                known.blur = (clip.blur, room.is_some());
            }
        }
        if known.blur != self.known.blur {
            self.close_darkroom();
        }
        known != std::mem::replace(&mut self.known, known.clone())
    }

    fn close_darkroom(&mut self) {
        if let Some(old) = self.darkroom.take() {
            old.close();
        }
    }

    /// Gets ready for the wanted looks, if they changed.
    fn prepare(&mut self, wish: &Wish) -> anyhow::Result<()> {
        let news = self.learn(&wish.plan.job);
        let (job, info) = (&wish.plan.job, &self.take.info);
        let capture = (info.width, info.height);
        let out = fitted(job.aspect.output_size(capture), wish.room);
        // As large as it is painted; larger where the zoom closes in.
        let zoomed = if job.auto_zoom && self.motion.zooms() { 2.0 } else { 1.0 };
        let scale = (out.0 as f64 / capture.0 as f64).min(out.1 as f64 / capture.1 as f64) * zoomed;
        let src = sized(capture, scale.min(1920.0 / capture.0.max(capture.1) as f64));
        let setup = Setup {
            aspect: job.aspect,
            background: job.background.kind.clone(),
            split: job.webcam.as_ref().is_some_and(|clip| clip.uses(CameraLayout::Split)),
            src,
            out,
        };
        let same_setup = self.painter.as_ref().is_some_and(|p| p.0 == setup);
        let same_plan = self.plan.as_ref().is_some_and(|p| Arc::ptr_eq(p, &wish.plan));
        let has_camera = job.webcam.is_none() || self.camera_shelf.is_some() || !matches!(self.camera.known(), Some(Some(_)));
        if same_setup && same_plan && has_camera && !news {
            return Ok(());
        }
        // Whatever was painted is out of date.
        self.shown = None;
        self.desk.painted.lock().clear();
        self.plan = Some(wish.plan.clone());
        if !same_setup {
            self.painter = None;
        }
        if self.capture_shelf.as_ref().is_none_or(|s| s.size != src) {
            if let Some(old) = self.capture_shelf.take() {
                old.close();
            }
            let fps = job.fps as u64;
            let end = (seconds(info) * fps as f64).round() as u64;
            let source = capture_source(job, info, src, self.take.project.is_some());
            let shelf = Shelves::new(source, src, end, fps * 3 / 2, CAPTURE_BYTES, self.desk.clone());
            // It takes the longest, so it starts before the rest is ready.
            shelf.want_around(wish.frame.min(end.max(1) - 1));
            self.capture_shelf = Some(shelf);
        }
        // A camera that cannot be read is left out, as in the render.
        if let (Some(clip), Some(Some((own, reel)))) = (&job.webcam, self.camera.known()) {
            let path = self.faces.known().filter(|_| clip.follow).cloned().unwrap_or_default();
            let size = clip.decoded_size(*own, out, &path, 1.0);
            if self.camera_shelf.as_ref().is_none_or(|s| s.size != size) {
                let source = camera_source(reel.clone(), size);
                let shelf = Shelves::new(source, size, reel.len() as u64, 45, CAMERA_BYTES, self.desk.clone());
                if let Some(old) = self.camera_shelf.replace(shelf) {
                    old.close();
                }
                self.close_darkroom();
            }
        }
        if let (Some(clip), Some(shelf), None) = (&job.webcam, &self.camera_shelf, &self.darkroom) {
            let mut backdrop = LiveBackdrop::new(clip.blur);
            if let (Some(backdrop), Some(room)) = (&mut backdrop, self.room.known()) {
                backdrop.know(room);
            }
            self.darkroom = Some(Darkroom::new(shelf.clone(), clip.mirror, backdrop));
        }
        if !same_setup {
            self.painter = Some((setup, Painter::new(job, capture, src, out)?));
        }
        Ok(())
    }

    /// The camera's picture for frame `n`, chosen as the render does it.
    fn camera_at(&self, job: &RenderJob, n: u64) -> Option<u64> {
        let (clip, shelf) = (job.webcam.as_ref()?, self.camera_shelf.as_ref()?);
        let (reel, (w, h)) = (&self.camera.known()?.as_ref()?.1, self.painter.as_ref()?.0.out);
        let (at, hold) = camera_moment(clip, &clip.stage(w, h), n as f64 / job.fps as f64)?;
        let number = (reel.number(at) as u64).min(shelf.end().checked_sub(1)?);
        reel.is_up(number as usize, at, hold).then_some(number)
    }

    fn is_ready(&self, job: &RenderJob, n: u64) -> bool {
        if job.webcam.is_some() && self.camera.known().is_none() {
            return false;
        }
        let camera = |k: u64| self.darkroom.as_ref().is_some_and(|d| d.get(k).is_some());
        self.capture_shelf.as_ref().is_some_and(|s| s.get(n).is_some()) && self.camera_at(job, n).is_none_or(camera)
    }

    /// Paints frame `n`, whose pictures are there.
    fn paint(&mut self, job: &RenderJob, n: u64) -> Option<Shot> {
        let input = self.capture_shelf.as_ref()?.get(n)?;
        let picture = match self.camera_at(job, n) {
            Some(k) => Some(self.darkroom.as_ref()?.get(k)?),
            None => None,
        };
        let (Setup { out: (w, h), .. }, painter) = self.painter.as_ref()?;
        self.output.resize(w * h * 3 / 4, 0);
        let (motion, output, scratch) = (&self.motion, &mut self.output, &mut self.scratch);
        let mut paint = || {
            painter.paint(job, motion, (&input, n), picture.as_deref(), output, scratch);
            to_bgrx(output, *w, *h)
        };
        let rows = match &self.pool {
            Some(pool) => pool.install(paint),
            None => paint(),
        };
        Some(Shot { size: (*w, *h), rows, frame: n })
    }

    /// Shows the frame the playhead stands on.
    fn stand(&mut self, wish: &Wish) -> Duration {
        if self.run.take().is_some() {
            *self.desk.clock.lock() = None;
            self.shown = None;
        }
        let idle = Duration::from_secs(60);
        let Some(capture) = self.capture_shelf.clone() else { return idle };
        let job = &wish.plan.job;
        let Some(last) = capture.end().checked_sub(1) else {
            (self.desk.news)(News::Problem("the video cannot be read".into()));
            return idle;
        };
        let n = wish.frame.min(last);
        capture.want_around(n);
        if let (Some(darkroom), Some(k)) = (&self.darkroom, self.camera_at(job, n)) {
            darkroom.focus(k);
            darkroom.raw.want_around(k);
        }
        if self.shown == Some(n) {
            return idle;
        }
        // Until the right one is there, one that is nearer than what is
        // shown: while the playhead is dragged, the picture follows it.
        let mut there: Vec<u64> = capture.shelf.lock().pictures.keys().copied().collect();
        there.sort_by_key(|k| k.abs_diff(n));
        let nearer = |k: &u64| self.shown.is_none_or(|s| k.abs_diff(n) < s.abs_diff(n));
        let best = there.into_iter().take_while(nearer).find(|&k| self.is_ready(job, k));
        if let Some(shot) = best.and_then(|k| self.paint(job, k)) {
            self.shown = Some(shot.frame);
            let mut painted = self.desk.painted.lock();
            painted.clear();
            painted.push_back(Painted { turn: wish.turn, due: AT_ONCE, shot });
            drop(painted);
            (self.desk.news)(News::Picture);
        }
        idle
    }

    /// Paints the next picture of what is playing; returns how long there is
    /// nothing to do.
    fn play(&mut self, wish: &Wish, speed: f64) -> Duration {
        let plan = wish.plan.clone();
        let (job, fps) = (&plan.job, plan.job.fps as f64);
        let running = self.desk.clock.lock().as_ref().map(Clock::position);
        let mut run = match self.run.take() {
            Some(run) if run.turn == wish.turn && run.plan.kept == plan.kept => run,
            // The cuts changed: on from the same moment.
            Some(run) if run.turn == wish.turn => {
                let now = run.plan.frame(run.at(running.unwrap_or(0.0))).map_or(wish.frame, |f| f.0);
                self.start(&plan, wish.turn, now, speed)
            }
            _ => self.start(&plan, wish.turn, wish.frame, speed),
        };
        let running = running.filter(|_| run.sound.is_none());
        if !Arc::ptr_eq(&run.plan, &plan) {
            // Another look: the pictures painted ahead are gone.
            run.plan = plan.clone();
            run.next = run.at(running.unwrap_or(0.0));
        }

        // GIFs have 15 frames a second; more than 60 are never seen.
        let most = if job.format == ExportFormat::Gif { 15.0 } else { 60.0 };
        let stride = ((speed * fps / most).ceil() as u64).max(1);
        let due = running.map_or(run.next, |now| run.at(now));
        let mut next = run.next.max(due);
        let queued = self.desk.painted.lock().len();
        let mut wait = Duration::from_millis(100);
        let end = self.capture_shelf.as_ref().map_or(0, |s| s.end());
        match plan.frame(next).filter(|f| f.0 < end) {
            Some((n, to)) => {
                self.fetch(&plan, next, (n, to), stride);
                let ready = |i: u64| plan.frame(i).is_some_and(|(n, _)| self.is_ready(job, n));
                if !ready(next) {
                    // Too slow for all of them: the newest there is.
                    next = (run.next..next).rev().take(fps as usize * 2).find(|&i| ready(i)).unwrap_or(next);
                }
                let shot = (queued < AHEAD).then(|| plan.frame(next).and_then(|(n, _)| self.paint(job, n))).flatten();
                if let Some(shot) = shot {
                    let painted = Painted { turn: run.turn, due: run.due(next), shot };
                    self.desk.painted.lock().push_back(painted);
                    run.next = next + stride;
                    wait = Duration::ZERO;
                }
            }
            None => {
                // Everything is painted; over once the last one was seen.
                run.next = next;
                match running {
                    Some(now) if now >= run.length() => {
                        if !std::mem::replace(&mut run.ended, true) {
                            (self.desk.news)(News::Ended);
                        }
                    }
                    Some(now) => wait = Duration::from_secs_f64((run.length() - now).clamp(0.004, 0.1)),
                    None => {}
                }
            }
        }
        let enough = queued >= AHEAD / 2 || plan.frame(run.next).is_none_or(|f| f.0 >= end);
        if running.is_none() && enough && run.sound.as_ref().is_none_or(|s| s.is_ready()) {
            let clock = match run.sound.take() {
                Some(sound) => {
                    sound.go();
                    if sound.is_refused() && !std::mem::replace(&mut self.told_silent, true) {
                        (self.desk.news)(News::Silent);
                    }
                    Clock::Sound(sound)
                }
                None => Clock::Wall(Instant::now()),
            };
            *self.desk.clock.lock() = Some(clock);
        }
        self.run = Some(run);
        wait
    }

    /// Starts playing at `frame` of the capture.
    fn start(&mut self, plan: &Arc<Plan>, turn: u64, frame: u64, speed: f64) -> Run {
        // Falls silent first.
        *self.desk.clock.lock() = None;
        self.desk.painted.lock().clear();
        let (job, info) = (&plan.job, &self.take.info);
        let first = plan.index(frame);
        let audible = info.has_audio && job.format != ExportFormat::Gif;
        let sound = plan.frame(first).filter(|_| audible).map(|(n, to)| {
            let after = plan.kept.iter().filter(|r| r.0 >= to);
            let ranges: Vec<(u64, u64)> = std::iter::once((n, to)).chain(after.copied()).collect();
            let leveler = self.leveler.known().and_then(Option::as_ref).filter(|_| job.level_voice);
            let mut voice = leveler.map(|leveler| {
                let moment = |n: u64| self.take.timeline.take(n as f64 / job.fps as f64);
                PlayedVoice::new(leveler, &ranges, job.fps, moment, speed)
            });
            let desk = self.desk.clone();
            let finish = move |piece: &mut [u8]| {
                if let Some(voice) = &mut voice {
                    voice.level(piece);
                }
            };
            Playing::start(sound_of(job, info, &ranges, speed), finish, move || desk.bell.ring())
        });
        Run { plan: plan.clone(), turn, speed, first, next: first, sound, ended: false }
    }

    /// Has pictures decoded from frame `n` on, which is frame `i` of the
    /// video, and where it goes on after the next cuts.
    fn fetch(&self, plan: &Plan, i: u64, (n, to): (u64, u64), stride: u64) {
        let fps = plan.job.fps as u64;
        let range = |from: u64, to: u64, count: u64| {
            let until = to.min(from + count * stride);
            Wanted { from, to: until, grows: until < to }
        };
        let mut wanted = vec![range(n, to, fps / 3)];
        let mut at = i + (to - n);
        // The next ones when they are a few seconds away.
        while wanted.len() < 3 && at - i < fps * 3 * stride {
            let Some((a, b)) = plan.frame(at) else { break };
            wanted.push(range(a, b, fps / 6));
            at += b - a;
        }
        if let Some(shelf) = &self.camera_shelf {
            // The camera may be there only in a part of it.
            let of = |w: &Wanted| {
                let mut numbers = (w.from..w.to).filter_map(|n| self.camera_at(&plan.job, n));
                let first = numbers.next()?;
                Some(Wanted { from: first, to: numbers.last().unwrap_or(first).max(first) + 1, grows: w.grows })
            };
            let wanted: Vec<Wanted> = wanted.iter().filter_map(of).collect();
            if let (Some(darkroom), Some(first)) = (&self.darkroom, wanted.first()) {
                darkroom.focus(first.from);
            }
            shelf.want(wanted);
        }
        if let Some(shelf) = &self.capture_shelf {
            shelf.want(wanted);
        }
    }
}

/// `size` times `scale`, even and not larger than it is.
fn sized((w, h): (usize, usize), scale: f64) -> (usize, usize) {
    let even = |v: usize| (((v as f64 * scale) / 2.0).round() as usize * 2).clamp(2, v.max(2) & !1);
    (even(w), even(h))
}

/// How long the pictures last.
fn seconds(info: &VideoInfo) -> f64 {
    (info.duration_sec - info.video_start_sec).max(0.0)
}

/// Decodes the capture as the render does, scaled to `size`.
fn capture_source(job: &RenderJob, info: &VideoInfo, (w, h): (usize, usize), own: bool) -> Source {
    let (file, fps, info) = (job.capture.clone(), job.fps, *info);
    Box::new(move |n| {
        let mut cmd = crate::ffmpeg::command();
        cmd.args(["-loglevel", "error", "-threads", "4"]);
        if own {
            // The recorder's own files state everything up front.
            cmd.args(["-probesize", "32768", "-analyzeduration", "0"]);
        }
        let (input, filter) = frames_from(n, fps, &info, false);
        cmd.args(input).arg("-i").arg(&file).args(["-map", "0:v:0"]);
        cmd.args(crate::ffmpeg::capabilities().passthrough_timing());
        cmd.args(["-vf", &format!("{filter},scale={w}:{h}"), "-f", "rawvideo", "-pix_fmt", "nv12", "pipe:1"]);
        (cmd, n)
    })
}

/// Decodes the camera as `WebcamFeed` does, scaled to `size`: as pictures for
/// [`webcam::prepare`].
fn camera_source(reel: Arc<Reel>, size: (usize, usize)) -> Source {
    Box::new(move |k| {
        // A graphics card takes longer to begin, and only some are wanted.
        let (cmd, from) = reel.decoder(k as usize, None, size, &VideoEncoder::X264);
        (cmd, from as u64)
    })
}

/// The sound of the kept `ranges` of frames, as the render cuts it.
fn sound_of(job: &RenderJob, info: &VideoInfo, ranges: &[(u64, u64)], speed: f64) -> Command {
    let fps = job.fps as f64;
    let kept: Vec<(f64, f64)> = ranges.iter().map(|r| (r.0 as f64 / fps, r.1 as f64 / fps)).collect();
    // From a little earlier; the filter cuts to the sample.
    let seek = (info.video_start_sec + kept.first().map_or(0.0, |r| r.0) - 0.5).max(0.0);
    let mut filters = vec![WITHOUT_GAPS.to_string(), audio_select(&kept, info.video_start_sec - seek)];
    if speed != 1.0 {
        filters.push(format!("atempo={speed}"));
    }
    let mut cmd = crate::ffmpeg::command();
    cmd.args(["-loglevel", "error"]);
    if seek > 0.0 {
        cmd.args(["-ss", &format!("{seek:.6}")]);
    }
    cmd.arg("-i").arg(&job.capture);
    cmd.args(["-map", "0:a:0", "-af", &filters.join(","), "-ac", "2", "-ar", &playback::RATE.to_string()]);
    cmd.args(["-f", "s16le", "pipe:1"]);
    cmd
}

/// Levels the voice while it plays, as the render does.
struct PlayedVoice {
    leveler: Leveler,
    /// The sample frame at which each kept part begins, and which second of
    /// the take that is.
    parts: VecDeque<(usize, f64)>,
    /// Sample frames taken so far.
    at: usize,
    finished: VecDeque<f32>,
}

impl PlayedVoice {
    /// For the kept `ranges` of frames; `moment` has the take second of one.
    fn new(leveler: &Leveler, ranges: &[(u64, u64)], fps: u32, moment: impl Fn(u64) -> f64, speed: f64) -> Self {
        let leveler = leveler.played(Format { rate: playback::RATE, channels: 2 }, speed);
        let samples = |frames: u64| (frames as f64 / fps as f64 / speed * playback::RATE as f64).round() as usize;
        let begun = ranges.iter().scan(0, |frames, r| {
            let begin = *frames;
            *frames += r.1 - r.0;
            Some((samples(begin), moment(r.0)))
        });
        Self { parts: begun.collect(), at: 0, finished: vec![0.0; leveler.delay() * 2].into(), leveler }
    }

    /// Levels the next piece of 16-bit stereo in place.
    fn level(&mut self, piece: &mut [u8]) {
        let sound: Vec<f32> =
            piece.as_chunks::<2>().0.iter().map(|s| f32::from(i16::from_le_bytes(*s)) / 32768.0).collect();
        let (mut rest, mut leveled) = (&sound[..], Vec::with_capacity(sound.len()));
        while !rest.is_empty() {
            while let Some(&(_, sec)) = self.parts.front().filter(|p| p.0 <= self.at) {
                self.leveler.jump(sec);
                self.parts.pop_front();
            }
            let left = self.parts.front().map_or(rest.len(), |p| (p.0 - self.at) * 2);
            let (now, later) = rest.split_at(left.min(rest.len()));
            self.leveler.push(now, &mut leveled);
            self.at += now.len() / 2;
            rest = later;
        }
        self.finished.extend(leveled);
        for (s, v) in piece.as_chunks_mut::<2>().0.iter_mut().zip(self.finished.drain(..sound.len())) {
            *s = ((v * 32768.0) as i16).to_le_bytes();
        }
    }
}

/// NV12 in limited-range BT.601 as BGRx, the way players show it.
pub(crate) fn to_bgrx(nv12: &[u16], w: usize, h: usize) -> Vec<u8> {
    use rayon::prelude::*;
    let (luma, chroma) = nv12.split_at(w * h / 2);
    let mut rows = vec![0u8; w * h * 4];
    rows.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
        let luma = &luma[y * w / 2..(y + 1) * w / 2];
        let chroma = &chroma[y / 2 * (w / 2)..(y / 2 + 1) * (w / 2)];
        for ((px, &ys), &uv) in row.as_chunks_mut::<8>().0.iter_mut().zip(luma).zip(chroma) {
            let ([y0, y1], [u, v]) = (ys.to_le_bytes(), uv.to_le_bytes());
            let (u, v) = (u as i32 - 128, v as i32 - 128);
            let (b, g, r) = (516 * u + 128, -100 * u - 208 * v + 128, 409 * v + 128);
            for (px, y) in px.as_chunks_mut::<4>().0.iter_mut().zip([y0, y1]) {
                let y = 298 * (y as i32 - 16);
                let c = |k: i32| ((y + k) >> 8).clamp(0, 255) as u8;
                *px = [c(b), c(g), c(r), 255];
            }
        }
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor_track::{CursorTrack, Sample, Shape};
    use crate::encoder::RecordedZoomEvent;
    use crate::project::Project;
    use crate::settings::{BackgroundSettings, Quality, Webcam};
    use crate::speech::Pace;
    use crate::studio_render::CANCELLED;
    use crate::webcam::WebcamClip;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn a_process_stays_where_it_is_needed_next() {
        let shelf = |at, wanted: &[(u64, u64, bool)], have: &[(u64, u64)]| Shelf {
            pictures: have.iter().flat_map(|r| r.0..r.1).map(|n| (n, Arc::default())).collect(),
            wanted: wanted.iter().map(|&(from, to, grows)| Wanted { from, to, grows }).collect(),
            at,
            end: 5000,
            closed: false,
        };
        // Standing: one reads, the other has nothing to do.
        let s = shelf([Some(100), None], &[(92, 106, false)], &[(92, 100)]);
        assert_eq!((s.next_for(0, 90), s.next_for(1, 90)), (Some(100), None));
        // Playing toward a cut: the first one waits to go on, the second one
        // starts behind the cut.
        let s = shelf([Some(120), None], &[(100, 120, true), (180, 190, true)], &[(100, 120)]);
        assert_eq!((s.next_for(0, 90), s.next_for(1, 90)), (None, Some(180)));
        // Nothing more before the cut: the nearest one reads on across it.
        let s = shelf([Some(120), Some(700)], &[(110, 120, false), (180, 190, true)], &[(110, 120)]);
        assert_eq!((s.next_for(0, 90), s.next_for(1, 90)), (Some(180), None));
        // Far away one of them starts again, and only one.
        let mut s = shelf([Some(120), Some(700)], &[(3000, 3010, false)], &[]);
        assert_eq!(s.next_for(0, 90), Some(3000));
        s.at[0] = Some(3000);
        assert_eq!(s.next_for(1, 90), None);
        // There is nothing past the end.
        let s = shelf([None, None], &[(4998, 5010, false)], &[(4998, 5000)]);
        assert_eq!(s.next_for(0, 90), None);
    }

    #[test]
    fn a_plan_has_the_frames_the_render_keeps() {
        let info = VideoInfo { width: 640, height: 360, decoded: (640, 360), duration_sec: 10.0, has_audio: false, video_start_sec: 0.0, fps: Some(60.0), mp4_audio: false, joined: false, colors: crate::ffmpeg::Colors::Ours };
        let mut job = RenderJob { cuts: vec![(0.0, 1.0), (2.004, 3.0), (9.5, f64::INFINITY)], ..job(Path::new("/v/x.mp4")) };
        let plan = Plan::new(job.clone(), &info);
        assert_eq!(plan.kept, vec![(60, 120), (180, 570)]);
        assert_eq!((plan.len(), plan.frame(59), plan.frame(60), plan.frame(450)), (450, Some((119, 120)), Some((180, 570)), None));
        // A frame that is cut stands for the next that is not.
        assert_eq!([0, 60, 119, 150, 180, 569, 600].map(|n| plan.index(n)), [0, 0, 59, 60, 60, 449, 450]);
        job.cuts.clear();
        assert_eq!(Plan::new(job, &info).kept, vec![(0, 600)]);
    }

    fn job(capture: &Path) -> RenderJob {
        RenderJob {
            capture: capture.into(),
            output: PathBuf::new(),
            events: Vec::new(),
            auto_zoom: false,
            zoom: Default::default(),
            region: None,
            background: BackgroundSettings::default(),
            quality: Quality::High,
            fps: 60,
            cursor: None,
            cursor_scale: 1.0,
            click_ripples: false,
            cuts: Vec::new(),
            aspect: Aspect::Original,
            format: ExportFormat::Mp4,
            webcam: None,
            level_voice: false,
            held: None,
        }
    }

    const W: usize = 640;
    const H: usize = 360;

    /// A video whose frames show their number as 12 cells, across the width
    /// and again in the middle, over a picture with some detail.
    fn numbered(file: &Path, frames: usize, fps: u32, args: &[&str]) {
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "nv12"])
            .args(["-video_size", &format!("{W}x{H}"), "-framerate", &fps.to_string(), "-i", "pipe:0"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-crf", "12", "-g", &(2 * fps).to_string()])
            .args(crate::ffmpeg::COLOR_TAGS)
            .args(["-pix_fmt", "yuv420p"])
            .args(args)
            .arg(file)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = child.stdin.take().unwrap();
        let mut picture = vec![0u8; W * H * 3 / 2];
        for (i, v) in picture.iter_mut().enumerate() {
            let (x, y) = (i % W, i / W);
            *v = if y < H { 60 + (x / 5 + y / 3) as u8 % 90 } else { 90 + (x / 16 % 2 * 50) as u8 };
        }
        for n in 0..frames {
            for (y0, from, wide) in [(40, 0, W), (50, W * 38 / 100, W * 24 / 100)] {
                for (x, y) in (0..wide).flat_map(|x| (H * y0 / 100..H * (y0 + 10) / 100).map(move |y| (x, y))) {
                    let bit = 11 - (x * 12 / wide).min(11);
                    picture[y * W + from + x] = if n >> bit & 1 == 1 { 220 } else { 30 };
                }
            }
            out.write_all(&picture).unwrap();
        }
        drop(out);
        assert!(child.wait().unwrap().success());
    }

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hypergsr-preview-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The preview of `job`, painted as large as the export is.
    fn open(job: &RenderJob) -> (Preview, std::sync::mpsc::Receiver<News>) {
        let project = Project {
            job: job.clone(),
            zoomable: true,
            removed: Some(Vec::new()),
            edits: Vec::new(),
            dropped: Vec::new(),
            pace: Pace::Off,
            marks: Vec::new(),
            transcript: None,
        };
        let mut take = Take::made_by(Some(project), &job.capture.with_file_name("HyperGSR_1.mp4")).unwrap();
        // A test is not to be heard on the speakers of whoever runs it.
        take.info.has_audio &= std::env::var_os("HYPERGSR_PREVIEW_SOUND").is_some();
        let (tell, news) = std::sync::mpsc::channel();
        let preview = Preview::open(Arc::new(take), job.clone(), move |n| tell.send(n).unwrap_or(()));
        preview.resize(1280, 1280);
        (preview, news)
    }

    /// The picture of frame `n`, once it is there.
    fn picture(preview: &Preview, n: u64) -> Shot {
        preview.show(preview.time_of(n));
        let begun = Instant::now();
        loop {
            match preview.shot() {
                Some(shot) if shot.frame == n => return shot,
                _ if begun.elapsed() > Duration::from_secs(30) => panic!("frame {n} never came"),
                _ => std::thread::sleep(Duration::from_millis(2)),
            }
        }
    }

    #[test]
    fn shows_the_pictures_that_the_export_has() {
        let dir = dir("same");
        let (capture, camera) = (dir.join("capture.mp4"), dir.join("webcam.mkv"));
        numbered(&capture, 480, 60, &["-movflags", "+frag_keyframe+empty_moov+default_base_moof+delay_moov"]);
        numbered(&camera, 200, 30, &[]);
        let plain = RenderJob { cuts: vec![(0.0, 0.5), (2.0, 3.25), (7.0, f64::INFINITY)], ..job(&capture) };
        // As phones and old cameras save them.
        let opened = |name: &str, before: &[&str], after: &[&str]| {
            let file = dir.join(format!("{name}-opened.mp4"));
            let mut copy = Command::new("ffmpeg");
            copy.args(["-hide_banner", "-loglevel", "error", "-y"]).args(before).arg("-i").arg(&capture);
            assert!(copy.args(["-c", "copy"]).args(after).arg(&file).status().unwrap().success());
            RenderJob { capture: file, ..plain.clone() }
        };
        let turned = opened("turned", &["-display_rotation", "90"], &[]);
        let wide = opened("wide", &[], &["-bsf:v", "h264_metadata=sample_aspect_ratio=16/11"]);
        let track = CursorTrack {
            stream_size: Some((W as u32, H as u32)),
            shapes: vec![Shape { w: 16, h: 16, hot_x: 0.0, hot_y: 0.0, rgba: [250, 60, 60, 255].repeat(256) }],
            samples: (0..80).map(|i| Sample { t: i as f64 / 10.0, x: 40.0 + i as f32 * 7.0, y: 90.0, shape: 1 }).collect(),
        };
        let event = |i: u32| RecordedZoomEvent {
            timestamp_sec: i as f32 / 10.0,
            center_x: 0.3,
            center_y: 0.3,
            zoom: if (12..45).contains(&i) { 2.0 } else { 1.0 },
            cursor_x: 0.3,
            cursor_y: 0.3,
            clicked: i == 15,
            manual_lock: false,
            off_capture: false,
            on_recorder: false,
        };
        let framed = BackgroundSettings { kind: BackgroundKind::Preset(1), ..Default::default() };
        let cam = |scenes: &[(f64, CameraLayout)]| {
            Some(WebcamClip {
                path: camera.clone(),
                start: 0.0,
                // It started late, and was lost before the end.
                clock: vec![crate::webcam::ClockSpan { shift: 0.0, zero: -0.99, last: 6.5 }],
                corner: Webcam::Right,
                size: 0.3,
                scenes: scenes.to_vec(),
                mirror: true,
                blur: RoomBlur::Off,
                follow: false,
            })
        };
        use CameraLayout::{Bubble, Card, Full, Split};
        let jobs = [
            ("cuts", plain.clone()),
            ("turned", turned),
            ("wide", wide),
            (
                "zoom",
                RenderJob {
                    cursor: Some(track),
                    events: (0..80).map(event).collect(),
                    auto_zoom: true,
                    click_ripples: true,
                    background: framed.clone(),
                    ..plain.clone()
                },
            ),
            ("layouts", RenderJob { webcam: cam(&[(0.0, Bubble), (1.5, Full), (4.0, Split), (6.0, Card)]), ..plain.clone() }),
            (
                "vertical",
                RenderJob { webcam: cam(&[(0.0, Split), (4.0, Full)]), background: framed, aspect: Aspect::Vertical, ..plain },
            ),
        ];
        for (name, job) in jobs {
            let job = RenderJob { output: dir.join(format!("{name}.mp4")), ..job };
            crate::studio_render::render(&job, &AtomicU32::new(0)).unwrap();
            let (preview, _news) = open(&job);
            let info = &preview.take.info;
            let plan = Plan::new(job.clone(), info);
            let shown = match name {
                "turned" => (H, W),
                "wide" => (930, H),
                _ => (W, H),
            };
            assert_eq!((info.width, info.height), shown, "{name}");
            let (w, h) = job.aspect.output_size(shown);
            let rgb = Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(&job.output)
                .args(["-vf", "scale=in_color_matrix=bt601:in_range=tv:sws_flags=neighbor,format=bgr0"])
                .args(["-f", "rawvideo", "pipe:1"])
                .output()
                .unwrap()
                .stdout;
            let exported: Vec<&[u8]> = rgb.chunks_exact(w * h * 4).collect();
            assert_eq!(exported.len() as u64, plan.len(), "{name}");
            // Both sides of each cut, changes of the layout, and the ends.
            for i in [0, 1, 40, 62, 70, 89, 90, 91, 130, 140, 200, 260, plan.len() - 1] {
                let shot = picture(&preview, plan.frame(i).unwrap().0);
                assert_eq!(shot.size, (w, h), "{name}");
                let levels = |a: &[u8], b: &[u8]| {
                    let sum: u64 = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b) as u64).sum();
                    sum as f64 / (w * h * 3) as f64
                };
                let i = i as usize;
                let off = levels(&shot.rows, exported[i]);
                assert!(off < 3.5, "{name}, frame {i}: {off:.2} levels off");
                // Not early or late: there the number is another one, unless
                // the camera was lost.
                for k in [i.wrapping_sub(2), i + 2].into_iter().filter(|&k| k < exported.len()) {
                    let near = levels(&shot.rows, exported[k]);
                    let same = levels(exported[i], exported[k]) < 0.2;
                    assert!(same || near > off + 0.2, "{name}, frame {i}: {off:.2} levels off, frame {k} {near:.2}");
                }
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_cancelled_export_leaves_nothing_behind() {
        let dir = dir("cancel");
        let capture = dir.join("capture.mp4");
        numbered(&capture, 1200, 60, &[]);
        // A zoom and a background, so that it cannot just be copied.
        let background = BackgroundSettings { kind: BackgroundKind::Preset(0), ..Default::default() };
        let job = RenderJob { background, output: dir.join("out.mp4"), ..job(&capture) };
        let progress = AtomicU32::new(0);
        let made = std::thread::scope(|s| {
            let render = s.spawn(|| crate::studio_render::render(&job, &progress));
            while !matches!(progress.load(Ordering::Relaxed), 1..) && !render.is_finished() {
                std::thread::sleep(Duration::from_millis(1));
            }
            progress.store(CANCELLED, Ordering::Relaxed);
            render.join().unwrap()
        });
        let why = made.unwrap_err().to_string();
        assert!(why.ends_with("cancelled"), "{why}");
        assert_eq!(progress.load(Ordering::Relaxed), CANCELLED);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|f| f.unwrap().file_name()).collect();
        assert_eq!(left, ["capture.mp4"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn steps_over_cuts_and_pauses_frame_by_frame() {
        let dir = dir("steps");
        let capture = dir.join("capture.mp4");
        numbered(&capture, 300, 60, &["-movflags", "+frag_keyframe+empty_moov+default_base_moof+delay_moov"]);
        // Paused from 1 to 2 s, a little off the frames; cut from 3 to 3.5 s,
        // and twice between two frames.
        let edits = vec![(0.0, 0.176), (0.8, 0.993), (3.0, 3.5), (4.176, 4.343)];
        let job = RenderJob { cuts: [&edits[..], &[(1.0, 2.007)]].concat(), ..job(&capture) };
        let project = Project {
            job: job.clone(),
            zoomable: false,
            removed: Some(vec![(1.0, 2.007)]),
            edits,
            dropped: Vec::new(),
            pace: Pace::Off,
            marks: Vec::new(),
            transcript: None,
        };
        let take = Arc::new(Take::made_by(Some(project), &dir.join("HyperGSR_1.mp4")).unwrap());
        let preview = Preview::open(take, job, |_| {});
        let pause = 1.007;
        // Where a cut ends is the first picture after it, as the render rounds
        // it: 0.176 s is 10.56 frames, 4.343 s is 260.58.
        assert_eq!([0.176, 3.5 - pause, 4.343 - pause].map(|t| preview.frame_at(t)), [11, 210, 261]);
        // What is left between a cut and the pause is less than a picture.
        assert_eq!([0.993, 1.0].map(|t| preview.frame_at(t)), [120, 120]);
        let first = [0.0, 0.176, 0.993, 3.5 - pause, 4.343 - pause].map(|t| preview.frame_at(preview.after(t)));
        assert_eq!(first, [11, 11, 120, 210, 261]);
        // Where one begins, the last one before: 4.176 s is 250.56 frames.
        let last = [3.0 - pause, 4.176 - pause, 5.0 - pause].map(|t| preview.frame_at(preview.before(t)));
        assert_eq!(last, [179, 250, 299]);
        let from = |n: u64, by: i64| preview.frame_at(preview.stepped(preview.time_of(n), by));
        assert_eq!([from(46, 1), from(47, 1), from(120, 1), from(120, -1)], [47, 120, 121, 47]);
        assert_eq!([from(179, 1), from(210, -1), from(150, 60), from(299, 1), from(11, -1)], [210, 179, 240, 299, 11]);
        // Inside the cut it goes through what is cut.
        assert_eq!([from(190, 1), from(190, -1)], [191, 189]);
        drop(preview);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plays_across_cuts_to_the_end() {
        let dir = dir("plays");
        let capture = dir.join("capture.mp4");
        numbered(&capture, 300, 60, &["-movflags", "+frag_keyframe+empty_moov+default_base_moof+delay_moov"]);
        let job = RenderJob { cuts: vec![(0.0, 1.0), (1.5, 3.5), (4.5, f64::INFINITY)], ..job(&capture) };
        let (preview, news) = open(&job);
        preview.play(0.0, 1.0);
        let mut frames = Vec::new();
        let begun = Instant::now();
        while !news.try_iter().any(|n| matches!(n, News::Ended)) {
            assert!(begun.elapsed() < Duration::from_secs(60), "it never ended: {frames:?}");
            frames.extend(preview.shot().map(|s| s.frame));
            std::thread::sleep(Duration::from_millis(4));
        }
        assert!(frames.is_sorted_by(|a, b| a < b), "{frames:?}");
        assert!(frames.iter().all(|n| (60..90).contains(n) || (210..270).contains(n)), "{frames:?}");
        // A busy computer can miss the very last ones. The editor goes to the
        // end then.
        assert!(frames.last() >= Some(&250), "{frames:?}");
        preview.show(preview.before(f64::INFINITY));
        let begun = Instant::now();
        while preview.shot().is_none_or(|s| s.frame != 269) {
            assert!(begun.elapsed() < Duration::from_secs(60), "the end is not shown");
            std::thread::sleep(Duration::from_millis(4));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// How long pictures take: `HYPERGSR_PREVIEW=<capture>[,<camera>] cargo
    /// test --release preview_speed -- --ignored --nocapture`. With
    /// `HYPERGSR_PREVIEW_SOUND=1` it is heard, and pictures follow the sound;
    /// with `HYPERGSR_PREVIEW_BLUR=1` the camera's room is blurred.
    #[test]
    #[ignore = "benchmark; needs a recording"]
    fn preview_speed() {
        let files = std::env::var("HYPERGSR_PREVIEW").unwrap();
        let mut files = files.split(',').map(PathBuf::from);
        let capture = files.next().unwrap();
        let webcam = files.next().map(|path| WebcamClip {
            path,
            start: 0.0,
            clock: vec![crate::webcam::ClockSpan { shift: 0.0, zero: 0.0, last: f64::INFINITY }],
            corner: Webcam::Right,
            size: 0.24,
            scenes: vec![(0.0, CameraLayout::Split), (20.0, CameraLayout::Bubble)],
            mirror: true,
            blur: if std::env::var_os("HYPERGSR_PREVIEW_BLUR").is_some() { RoomBlur::Soft } else { RoomBlur::Off },
            follow: std::env::var_os("HYPERGSR_PREVIEW_BLUR").is_some(),
        });
        let length = crate::ffmpeg::probe_video(&capture).unwrap().duration_sec;
        let cuts = (1..(length / 6.0) as u32).map(|i| (i as f64 * 6.0, i as f64 * 6.0 + 0.4 + i as f64 % 5.0 * 0.6));
        let job = RenderJob { webcam, cuts: cuts.collect(), ..job(&capture) };
        let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
        let median = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            (v[v.len() / 2], v[v.len() - 1])
        };
        // Known since the start in the running program.
        crate::ffmpeg::capabilities();
        let begun = Instant::now();
        let (preview, news) = open(&job);
        preview.resize(960, 540);
        println!("open (looking at the files): {:.0} ms", ms(begun));
        let begun = Instant::now();
        picture(&preview, 30);
        println!("first picture: {:.0} ms", ms(begun));
        std::thread::sleep(Duration::from_millis(1000));
        let time = |n: u64| {
            let begun = Instant::now();
            picture(&preview, n);
            ms(begun)
        };
        let middle = (length * 0.5) as u64 * 60;
        time(middle);
        std::thread::sleep(Duration::from_millis(700));
        let step = |range: &mut dyn Iterator<Item = u64>| {
            median(range.map(|n| { std::thread::sleep(Duration::from_millis(40)); time(n) }).collect())
        };
        println!("a frame forward: {:.1} ms, worst {:.1} ms", step(&mut (1..60).map(|i| middle + i)).0, step(&mut (61..120).map(|i| middle + i)).1);
        println!("a frame back:    {:.1} ms, worst {:.1} ms", step(&mut (1..60).map(|i| middle + 119 - i)).0, step(&mut (60..119).map(|i| middle + 119 - i)).1);
        let jumps = (0..12u64).map(|i| (i * 7919) % (length as u64 * 60 - 100)).map(time).collect();
        println!("a jump: {:.0} ms, worst {:.0} ms", median(jumps).0, median((0..12u64).map(|i| (i * 6007) % (length as u64 * 60 - 100)).map(time).collect()).1);
        for speed in [1.0, 2.0] {
            preview.play(length * 0.3, speed);
            let begun = Instant::now();
            while preview.shot().is_none() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let started = ms(begun);
            let (begun, mut seen, mut gaps) = (Instant::now(), 0, Vec::new());
            let mut last = Instant::now();
            while begun.elapsed() < Duration::from_secs(10) && !news.try_iter().any(|n| matches!(n, News::Ended)) {
                if preview.shot().is_some() {
                    seen += 1;
                    gaps.push(ms(last));
                    last = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let (gap, worst) = median(gaps);
            println!(
                "playing {speed}x: starts after {started:.0} ms, {:.1} pictures/s, every {gap:.1} ms, worst {worst:.0} ms",
                seen as f64 / begun.elapsed().as_secs_f64()
            );
        }
    }
}
