//! Editing a finished recording, for the editor window and for an AI agent.
//!
//! Times are *take* seconds: what the timer showed while recording, without
//! the countdown and the pauses. Those are cut for good; everything else
//! that was cut (retaken lines, long gaps) can be put back, because a recent
//! recording is always rendered again from its kept capture.

use crate::ffmpeg::VideoInfo;
use crate::project::Project;
use crate::scene::{self, Scenes};
use crate::settings::{Aspect, BackgroundKind, BackgroundSettings, CameraLayout, ExportFormat, Quality, RoomBlur};
use crate::speech::{self, Pace, Span};
use crate::studio_render::{kept_ranges, RenderJob};
use crate::transcribe::{self, Phrase};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Longer than any recording, and still a number in JSON.
const FOREVER: f64 = 1e9;

/// How take time runs through the capture: the parts that were not paused.
#[derive(Debug, Clone, PartialEq)]
pub struct Timeline {
    kept: Vec<Span>,
}

impl Timeline {
    /// `removed` is what the take does not contain, in capture time.
    pub fn new(removed: &[Span]) -> Self {
        Self { kept: kept_ranges(removed, FOREVER) }
    }

    /// Capture time of take second `t`.
    pub fn capture(&self, t: f64) -> f64 {
        let mut at = 0.0;
        for &(a, b) in &self.kept {
            if t <= at + (b - a) {
                return a + (t - at).max(0.0);
            }
            at += b - a;
        }
        self.kept.last().map_or(t, |r| r.1)
    }

    /// The same for what is seen at `t`: where a removal closes, that is the
    /// moment after it.
    pub fn seen(&self, t: f64) -> f64 {
        let mut at = 0.0;
        for &(a, b) in &self.kept {
            if t < at + (b - a) - 1e-6 {
                return a + (t - at).max(0.0);
            }
            at += b - a;
        }
        self.kept.last().map_or(t, |r| r.1)
    }

    /// Take second of capture time `t`; a removed moment shows where the
    /// removal closes.
    pub fn take(&self, t: f64) -> f64 {
        self.kept.iter().map(|&(a, b)| (t.min(b) - a).max(0.0)).sum()
    }

    /// The parts of `spans` (capture time) that are in the take, in its time.
    fn within(&self, spans: &[Span]) -> Vec<Span> {
        let mut out: Vec<Span> = Vec::new();
        for &(a, b) in spans {
            for &(from, to) in &self.kept {
                let (a, b) = (a.max(from), b.min(to));
                if b > a {
                    out.push((self.take(a), self.take(b)));
                }
            }
        }
        out
    }

    /// Take-time cuts as capture-time cuts.
    pub fn cuts(&self, cuts: &[Span]) -> Vec<Span> {
        cuts.iter().map(|&(a, b)| (self.capture(a), self.capture(b))).collect()
    }
}

/// Overlapping and touching spans joined, in order.
pub fn merged(spans: Vec<Span>) -> Vec<Span> {
    joined(spans, 1e-6)
}

/// Spans less than `gap` seconds apart joined, in order.
fn joined(mut spans: Vec<Span>, gap: f64) -> Vec<Span> {
    spans.retain(|(a, b)| b > a);
    spans.sort_by(|x, y| x.0.total_cmp(&y.0));
    let mut out: Vec<Span> = Vec::new();
    for (a, b) in spans {
        match out.last_mut() {
            Some(last) if a <= last.1 + gap => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// `spans` without the parts that `keep` covers.
pub fn without(spans: &[Span], keep: &[Span]) -> Vec<Span> {
    let keep = merged(keep.to_vec());
    let mut out = Vec::new();
    for &(mut a, b) in spans {
        for &(from, to) in &keep {
            if to <= a || from >= b {
                continue;
            }
            if from > a {
                out.push((a, from));
            }
            a = a.max(to);
        }
        if b > a {
            out.push((a, b));
        }
    }
    out
}

/// Seconds that two spans have in common.
fn shared(a: Span, b: Span) -> f64 {
    (a.1.min(b.1) - a.0.max(b.0)).max(0.0)
}

/// What to leave out of a take given its speech: the `dropped` lines, and
/// pauses longer than `pace` allows.
pub fn automatic(speech: &[Span], duration: f64, dropped: &[Span], pace: Pace) -> Vec<Span> {
    // Pauses are measured between the lines that stay.
    let staying = without(speech, dropped);
    let mut cuts = speech::pause_cuts(&staying, duration, pace);
    cuts.extend(dropped);
    let cuts = merged(cuts);
    // Never everything, whatever the sound was taken for.
    let left = duration - cuts.iter().map(|(a, b)| b.min(duration) - a).sum::<f64>();
    if left < 0.3 { Vec::new() } else { cuts }
}

/// `HyperGSR_x.mp4` exports to `HyperGSR_x-vertical.webm` and so on, next
/// to it, never over an existing file. The name is promised to the render
/// that follows.
pub fn export_path(file: &Path, aspect: Aspect, format: ExportFormat) -> PathBuf {
    let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let tag = match aspect {
        Aspect::Original => "edit",
        Aspect::Wide => "wide",
        Aspect::Vertical => "vertical",
        Aspect::Square => "square",
    };
    (1..)
        .map(|n| {
            let suffix = if n == 1 { String::new() } else { format!("-{n}") };
            file.with_file_name(format!("{stem}-{tag}{suffix}.{}", format.extension()))
        })
        .find(|p| crate::studio_render::promise(p))
        .expect("an unused file name")
}

/// Why a part is left out, the weakest reason first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Why {
    /// A long pause, shortened.
    Pause,
    /// A line that was said again.
    Retake,
    /// Taken out by hand.
    Hand,
}

/// A part that is left out.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Cut {
    pub span: Span,
    pub why: Why,
}

/// What is changed about a take before it is rendered again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edits {
    /// What pauses are shortened to.
    pub pace: Pace,
    /// Automatic cuts that were put back.
    pub put_back: Vec<Span>,
    /// Cuts made by hand, and automatic ones that were moved, in order and
    /// apart from each other.
    pub cuts: Vec<Cut>,
    /// Where the video begins and ends, if set by hand. Otherwise the
    /// silence around the words is a pause like any other.
    pub start: Option<f64>,
    pub end: Option<f64>,
    /// The camera's layouts from which moment on, if not as recorded.
    pub layouts: Option<Scenes>,
    pub aspect: Aspect,
    pub format: ExportFormat,
    pub background: BackgroundKind,
    pub auto_zoom: bool,
    pub clicks: bool,
    /// How much the room behind the speaker is blurred.
    #[serde(default)]
    pub blur: RoomBlur,
    /// Keeps the speaker's face in the right place of the camera's picture.
    #[serde(default)]
    pub follow_face: bool,
}

/// What [`Edits`] come to.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub start: f64,
    pub end: f64,
    /// The cuts between the two, in order.
    pub cuts: Vec<Cut>,
    /// Everything that is left out, the ends included.
    pub out: Vec<Span>,
}

impl Shown {
    pub fn cut_at(&self, t: f64) -> Option<Cut> {
        self.cuts.iter().copied().find(|c| t >= c.span.0 && t < c.span.1)
    }

    /// Seconds the finished video lasts.
    pub fn length(&self) -> f64 {
        finished_time(&self.out, self.end).max(0.0)
    }
}

/// Seconds into the finished video at which take second `t` shows when `out`
/// is left out; a moment that is cut shows where the cut closes.
pub fn finished_time(out: &[Span], t: f64) -> f64 {
    t - out.iter().map(|&(a, b)| (b.min(t) - a).max(0.0)).sum::<f64>()
}

/// Shorter cuts are not worth a jump in the picture.
const SHORTEST_CUT: f64 = 0.08;
/// Less than this between two cuts would only flash up.
const FLASH: f64 = 0.10;
/// How far the end of a cut moves to find a quiet moment, in seconds.
pub const REACH: f64 = 0.12;

/// A recording opened for editing.
pub struct Take {
    pub file: PathBuf,
    /// How it was made, while its capture is kept. Without it the saved
    /// video itself is the material.
    pub project: Option<Project>,
    pub timeline: Timeline,
    /// Length of the material, in take seconds.
    pub duration: f64,
    /// About the file edits are rendered from.
    pub info: VideoInfo,
    /// The render that made the saved video, without its telemetry, which
    /// can be megabytes. For a video without a project, one that changes
    /// nothing.
    outline: RenderJob,
    /// Level of every 10 ms of the file's sound, and where someone speaks in
    /// the take. Reading an hour of it takes seconds.
    sound: OnceLock<(Vec<f32>, Vec<Span>)>,
}

impl Take {
    pub fn open(file: &Path) -> Result<Self> {
        Self::made_by(crate::project::find(file), file)
    }

    /// The same for a `file` that `project` made.
    pub(crate) fn made_by(project: Option<Project>, file: &Path) -> Result<Self> {
        let source = project.as_ref().map_or(file, |p| p.job.capture.as_path());
        let info = crate::ffmpeg::probe_video(source)?;
        let timeline = Timeline::new(project.as_ref().map_or(&[], Project::removed));
        let length = (info.duration_sec - info.video_start_sec).max(0.1);
        Ok(Self {
            file: file.to_path_buf(),
            duration: timeline.take(length),
            outline: outline(file, project.as_ref(), &info),
            info,
            sound: OnceLock::new(),
            timeline,
            project,
        })
    }

    /// Frames per second of the material and of what is rendered from it.
    pub fn fps(&self) -> u32 {
        self.outline.fps
    }

    /// The file edits are rendered from.
    pub fn source(&self) -> &Path {
        self.project.as_ref().map_or(&self.file, |p| &p.job.capture)
    }

    /// What the saved video leaves out of the take.
    pub fn saved_cuts(&self) -> Vec<Span> {
        self.project.as_ref().map_or_else(Vec::new, |p| merged(self.timeline.within(&p.edits)))
    }

    /// What the pauses of the saved video were shortened to.
    pub fn pace(&self) -> Pace {
        self.project.as_ref().map_or(Pace::Off, |p| p.pace)
    }

    /// The lines that were said again, except those that `put_back` returns.
    fn dropped(&self, put_back: &[Span]) -> Vec<Span> {
        let lines = speech::phrases(self.speech());
        let mut out = Vec::new();
        for &d in self.project.iter().flat_map(|p| &p.dropped) {
            if put_back.iter().all(|&p| shared(p, d) < 0.02) {
                out.push(d);
                continue;
            }
            // Of several tries, some may stay out.
            for i in (0..lines.len()).filter(|&i| shared(lines[i], d) > 0.02) {
                let back: f64 = put_back.iter().map(|&p| shared(p, lines[i])).sum();
                if back < (lines[i].1 - lines[i].0) / 2.0 {
                    let (a, b) = self.with_breath(&lines, i);
                    out.push((a.max(d.0), b.min(d.1)));
                }
            }
        }
        out
    }

    /// Line `i` with room for its first and last sound, but not more than
    /// half of the gap to the next one.
    fn with_breath(&self, lines: &[Span], i: usize) -> Span {
        let (a, b) = lines[i];
        let before = i.checked_sub(1).map_or(0.0, |k| lines[k].1);
        let after = lines.get(i + 1).map_or(self.duration, |l| l.0);
        ((a - 0.12).max((a + before) / 2.0), (b + 0.20).min((b + after) / 2.0))
    }

    /// Reads the sound, handing over the level of every 10 ms as it goes. It
    /// gives up when `each` wants no more.
    pub fn listen(&self, mut each: impl FnMut(&[f32]) -> bool) {
        let (mut all, mut wanted) = (Vec::new(), true);
        let read = speech::levels_as_read(self.source(), |levels| {
            wanted = each(levels);
            all.extend_from_slice(levels);
            wanted
        });
        if !wanted {
            return;
        }
        if read.is_err() {
            // Without sound, or not readable.
            all.clear();
        }
        let speech = spoken(&all, self.info.video_start_sec, &self.timeline);
        let _ = self.sound.set((all, speech));
    }

    /// `levels` of the file's sound, from its `first` 10 ms on, with the take
    /// second each belongs to, without what the take does not contain.
    pub fn placed(&self, first: usize, levels: &[f32]) -> Vec<(f64, f32)> {
        let place = |(i, &level): (usize, &f32)| {
            let at = (first + i) as f64 / 100.0 - self.info.video_start_sec;
            let t = self.timeline.take(at);
            (at >= 0.0 && (self.timeline.capture(t) - at).abs() < 0.006).then_some((t, level))
        };
        levels.iter().enumerate().filter_map(place).collect()
    }

    /// Whether the sound was read, which automatic cuts need.
    pub fn heard(&self) -> bool {
        self.sound.get().is_some()
    }

    /// Where someone speaks, as far as the sound was read. Empty for a
    /// recording without sound.
    pub fn speech(&self) -> &[Span] {
        self.sound.get().map_or(&[], |s| &s.1)
    }

    /// The edits that make the saved video again.
    pub fn as_saved(&self) -> Edits {
        let job = self.project.as_ref().map(|p| &p.job);
        let camera = job.and_then(|j| j.webcam.as_ref());
        Edits {
            pace: self.pace(),
            put_back: Vec::new(),
            cuts: Vec::new(),
            start: None,
            end: None,
            layouts: None,
            aspect: Aspect::Original,
            format: ExportFormat::Mp4,
            background: job.map_or(BackgroundKind::None, |j| j.background.kind.clone()),
            auto_zoom: job.is_some_and(|j| j.auto_zoom),
            clicks: job.is_some_and(|j| j.click_ripples),
            blur: camera.map_or(RoomBlur::Off, |c| c.blur),
            follow_face: camera.is_some_and(|c| c.follow),
        }
    }

    /// What an edited video leaves out: the automatic cuts, for another
    /// `pace` if one is given, without what `keep` puts back, and `more`.
    /// Those begin and end at the quietest moment close by, as times read
    /// from a transcript are a little off.
    pub fn edited_cuts(&self, more: &[Span], keep: &[Span], pace: Option<Pace>) -> Vec<Span> {
        let saved = self.as_saved();
        if more.is_empty() && keep.is_empty() && pace.is_none_or(|p| p == saved.pace) {
            return self.saved_cuts();
        }
        if !self.heard() {
            self.listen(|_| true);
        }
        let mut edits = Edits { put_back: keep.to_vec(), pace: pace.unwrap_or(saved.pace), ..saved };
        for &span in more {
            self.cut(&mut edits, self.settled_span(span, REACH));
        }
        self.shown(&edits).out
    }

    /// The quietest moment within `reach` seconds of `t`.
    pub fn settled(&self, t: f64, reach: f64) -> f64 {
        let levels = self.sound.get().map_or(&[][..], |s| &s.0);
        if t <= 0.0 || t >= self.duration || levels.is_empty() {
            return t.clamp(0.0, self.duration);
        }
        let start = self.info.video_start_sec;
        let found = quietest_near(levels, self.timeline.capture(t) + start, reach);
        self.timeline.take(found - start).clamp(0.0, self.duration)
    }

    /// `span` with both ends settled. A short one stays as it is when they
    /// would run towards each other: that would cut something else, or nothing.
    pub fn settled_span(&self, span: Span, reach: f64) -> Span {
        let settled = (self.settled(span.0, reach), self.settled(span.1, reach));
        if settled.1 - settled.0 > (span.1 - span.0) / 2.0 { settled } else { span }
    }

    /// `span` and the silence around it, up to the words on both sides.
    fn up_to_speech(&self, span: Span) -> Span {
        let before = self.speech().iter().rfind(|s| s.1 <= span.0 + 0.01).map_or(0.0, |s| s.1);
        let after = self.speech().iter().find(|s| s.0 >= span.1 - 0.01).map_or(self.duration, |s| s.0);
        if self.heard() { (before, after) } else { span }
    }

    /// The line being said at `t`.
    pub fn line_at(&self, t: f64) -> Option<Span> {
        let lines = speech::phrases(self.speech());
        let i = lines.iter().position(|l| t > l.0 - REACH && t < l.1 + REACH)?;
        Some(self.with_breath(&lines, i))
    }

    /// What `edits` leave out. Until the sound was read, pauses stay as they
    /// were saved.
    pub fn shown(&self, edits: &Edits) -> Shown {
        let dropped = self.dropped(&edits.put_back);
        let own: Vec<Span> = edits.cuts.iter().map(|c| c.span).collect();
        let ends: Vec<Span> =
            edits.start.map(|s| (0.0, s)).into_iter().chain(edits.end.map(|e| (e, self.duration))).collect();
        let by_hand = [&own[..], &ends].concat();
        let as_saved = by_hand.is_empty() && edits.put_back.is_empty() && edits.pace == self.pace();
        let automatic = match self.sound.get() {
            // What is cut by hand leaves a gap that closes up like any pause.
            Some((_, speech)) if !as_saved => {
                automatic(speech, self.duration, &merged([&dropped[..], &by_hand].concat()), edits.pace)
            }
            _ => self.saved_cuts(),
        };
        let mut parts = without(&automatic, &[&edits.put_back[..], &by_hand].concat());
        parts.retain(|&(a, b)| {
            // An end set by hand stays where it was put.
            b - a > SHORTEST_CUT && edits.start.is_none_or(|s| a > s + 0.01) && edits.end.is_none_or(|e| b < e - 0.01)
        });
        parts.extend(own);

        let why = |span: Span| {
            let said_again = dropped.iter().any(|&d| shared(d, span) > 0.02).then_some(Why::Retake);
            let own = edits.cuts.iter().filter(|c| shared(c.span, span) > 0.02).map(|c| c.why).max();
            own.max(said_again).unwrap_or(Why::Pause)
        };
        let mut cuts: Vec<Cut> =
            joined(parts, FLASH).into_iter().map(|span| Cut { span, why: why(span) }).collect();
        // Silence at the ends trims the video rather than cutting it.
        let (mut start, mut end) = (edits.start.unwrap_or(0.0), edits.end.unwrap_or(self.duration));
        if edits.start.is_none() && cuts.first().is_some_and(|c| c.why == Why::Pause && c.span.0 < 0.01) {
            start = cuts.remove(0).span.1;
        }
        if edits.end.is_none() && cuts.last().is_some_and(|c| c.why == Why::Pause && c.span.1 > self.duration - 0.01) {
            end = cuts.pop().map_or(end, |c| c.span.0);
        }
        for cut in &mut cuts {
            cut.span = (cut.span.0.max(start), cut.span.1.min(end));
        }
        cuts.retain(|c| c.span.1 - c.span.0 > 0.01);
        let mut out: Vec<Span> = cuts.iter().map(|c| c.span).collect();
        out.extend([(0.0, start), (end, self.duration)]);
        Shown { start, end, cuts, out: joined(out, FLASH) }
    }

    /// Cuts out `span`.
    pub fn cut(&self, edits: &mut Edits, span: Span) {
        let mut span = (span.0.max(0.0), span.1.min(self.duration));
        if span.1 <= span.0 {
            return;
        }
        edits.cuts.retain(|c| {
            let apart = c.span.1 < span.0 || c.span.0 > span.1;
            if !apart {
                span = (span.0.min(c.span.0), span.1.max(c.span.1));
            }
            apart
        });
        edits.cuts.push(Cut { span, why: Why::Hand });
        edits.cuts.sort_by(|a, b| a.span.0.total_cmp(&b.span.0));
    }

    /// Puts back what was cut at `t` of the shown `cut`. When that is a line
    /// that was said again, only the line returns: the pauses around it are
    /// shortened like any other.
    pub fn put_back(&self, edits: &mut Edits, cut: Cut, t: f64) {
        let far = |s: Span| (s.0 - t).max(t - s.1).max(0.0);
        let nearest = |spans: Vec<Span>| {
            spans.into_iter().filter(|&s| shared(s, cut.span) > 0.0).min_by(|&a, &b| far(a).total_cmp(&far(b)))
        };
        if let Some(own) = nearest(edits.cuts.iter().map(|c| c.span).collect()) {
            edits.cuts.retain(|c| c.span != own);
            return;
        }
        let back = nearest(self.dropped(&edits.put_back)).unwrap_or(cut.span);
        let said: Vec<Span> = self.speech().iter().copied().filter(|&s| shared(s, back) > 0.02).collect();
        edits.put_back.push(match (said.first(), said.last()) {
            (Some(first), Some(last)) => (first.0, last.1),
            _ => self.up_to_speech(back),
        });
        edits.put_back = merged(std::mem::take(&mut edits.put_back));
    }

    /// Makes the shown `cut` run from `to.0` to `to.1`.
    pub fn reshape(&self, edits: &mut Edits, cut: Cut, to: Span) {
        let old = cut.span;
        edits.cuts.retain(|c| c.span.1 <= old.0 || c.span.0 >= old.1);
        // An automatic cut is one made by hand from here on, so that putting
        // it back brings back all of it.
        if cut.why == Why::Hand {
            edits.put_back.extend(without(&[old], &[to]));
        } else {
            edits.put_back.push(self.up_to_speech(old));
        }
        edits.put_back = merged(std::mem::take(&mut edits.put_back));
        self.cut(edits, to);
        for c in edits.cuts.iter_mut().filter(|c| c.span == to) {
            c.why = cut.why;
        }
    }

    /// The camera's layouts from which take second on.
    pub fn layouts(&self, edits: &Edits) -> Scenes {
        let recorded = || {
            let cam = self.project.as_ref().and_then(|p| p.job.webcam.as_ref())?;
            let mut scenes: Scenes = cam.scenes.iter().map(|&(t, l)| (self.timeline.take(t), l)).collect();
            if scenes.is_empty() {
                scenes.push((0.0, CameraLayout::Bubble));
            }
            Some(scene::normalized(scenes))
        };
        edits.layouts.clone().or_else(recorded).unwrap_or_default()
    }

    /// The render of this take with `edits`, to a new file beside it.
    pub fn edited_job(&self, edits: &Edits) -> RenderJob {
        RenderJob { output: export_path(&self.file, edits.aspect, edits.format), ..self.with_telemetry(self.edited(edits)) }
    }

    /// The same without its output and without the telemetry, which edits
    /// do not change.
    pub fn edited(&self, edits: &Edits) -> RenderJob {
        let mut job = self.leaving_out(&self.shown(edits).out);
        (job.aspect, job.format) = (edits.aspect, edits.format);
        job.background.kind = edits.background.clone();
        if let Some(project) = &self.project {
            job.auto_zoom = edits.auto_zoom && project.zoomable;
            job.click_ripples = edits.clicks;
        }
        if let Some(cam) = &mut job.webcam {
            (cam.blur, cam.follow) = (edits.blur, edits.follow_face);
        }
        if let (Some(cam), Some(layouts)) = (&mut job.webcam, &edits.layouts) {
            // The first layout holds from the capture's very start.
            let at = |i: usize, t: f64| if i == 0 { 0.0 } else { self.timeline.capture(t) };
            cam.scenes = layouts.iter().enumerate().map(|(i, &(t, l))| (at(i, t), l)).collect();
        }
        job
    }

    /// Where unfinished edits are kept: beside the capture, as long as that
    /// is kept.
    fn edits_file(&self) -> Option<PathBuf> {
        self.project.as_ref().map(|p| p.job.capture.with_file_name("edits.json"))
    }

    /// The edits of the last time this recording was open.
    pub fn kept_edits(&self) -> Option<Edits> {
        serde_json::from_slice(&std::fs::read(self.edits_file()?).ok()?).ok()
    }

    pub fn keep_edits(&self, edits: &Edits) {
        let Some(file) = self.edits_file() else { return };
        if *edits == self.as_saved() {
            let _ = std::fs::remove_file(file);
        } else if let Ok(json) = serde_json::to_vec(edits) {
            // Written aside first, so that a crash leaves the old one whole.
            let new = file.with_extension("json.new");
            let _ = std::fs::write(&new, json).and_then(|()| std::fs::rename(&new, &file));
        }
    }

    /// What is said, with times. `hint` is text likely to be said.
    pub fn transcript(&self, hint: &str) -> Result<Vec<Phrase>> {
        if let Some(heard) = self.project.as_ref().and_then(|p| p.transcript.clone()) {
            return Ok(heard);
        }
        let cache = self.project.as_ref().map(|p| p.job.capture.with_file_name("transcript.json"));
        let cached = cache.as_ref().and_then(|c| serde_json::from_slice::<Vec<Phrase>>(&std::fs::read(c).ok()?).ok());
        let phrases = match cached {
            Some(phrases) => phrases,
            None => {
                let phrases = transcribe::phrases(self.source(), hint)?;
                if let (Some(cache), true) = (&cache, transcribe::available()) {
                    let _ = std::fs::write(cache, serde_json::to_vec(&phrases)?);
                }
                phrases
            }
        };
        Ok(crate::state::said_in_take(phrases, |t| self.timeline.take(t - self.info.video_start_sec)))
    }

    /// The render of this take with only `cuts` left out.
    pub fn job(&self, cuts: &[Span]) -> RenderJob {
        self.with_telemetry(self.leaving_out(cuts))
    }

    fn leaving_out(&self, cuts: &[Span]) -> RenderJob {
        let mut job = self.outline.clone();
        for (a, b) in merged(cuts.to_vec()) {
            // The file may run a little past its stated length.
            let end = if b >= self.duration - 0.02 { f64::INFINITY } else { self.timeline.capture(b) };
            job.cuts.push((self.timeline.capture(a), end));
        }
        job
    }

    fn with_telemetry(&self, job: RenderJob) -> RenderJob {
        match &self.project {
            Some(p) => RenderJob { events: p.job.events.clone(), cursor: p.job.cursor.clone(), ..job },
            None => job,
        }
    }
}

fn outline(file: &Path, project: Option<&Project>, info: &VideoInfo) -> RenderJob {
    match project {
        Some(p) => RenderJob { events: Vec::new(), cursor: None, cuts: p.removed().to_vec(), ..p.job.clone() },
        None => RenderJob {
            capture: file.to_path_buf(),
            output: PathBuf::new(),
            events: Vec::new(),
            auto_zoom: false,
            zoom: Default::default(),
            region: None,
            background: BackgroundSettings::default(),
            quality: Quality::High,
            fps: info.fps.map_or(60, |f| f.round() as u32).clamp(1, 240),
            cursor: None,
            cursor_scale: 1.0,
            click_ripples: false,
            cuts: Vec::new(),
            aspect: Aspect::Original,
            format: ExportFormat::Mp4,
            webcam: None,
            // Already leveled when it was saved.
            level_voice: false,
            held: None,
        },
    }
}

/// The quietest moment within `reach` seconds of `t`, given a level for every
/// 10 ms; the nearest one where several are about as quiet.
fn quietest_near(levels: &[f32], t: f64, reach: f64) -> f64 {
    let at = (t * 100.0).round() as i64;
    let reach = (reach * 100.0).round() as i64;
    let level = |i: i64| {
        let near = (i - 1..=i + 1).filter_map(|k| levels.get(usize::try_from(k).ok()?)).copied();
        near.reduce(f32::max)
    };
    if reach < 1 {
        return t;
    }
    (at - reach..=at + reach)
        .filter(|i| *i >= 0)
        .filter_map(|i| Some((i, level(i)? + (i - at).abs() as f32 * 0.3)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map_or(t, |(i, _)| i as f64 / 100.0)
}

/// Where someone speaks in `file`, in the time of `timeline`.
pub fn speech_in(file: &Path, video_start: f64, timeline: &Timeline) -> Vec<Span> {
    spoken(&speech::levels(file).unwrap_or_default(), video_start, timeline)
}

/// The same, given the level of every 10 ms of the file.
fn spoken(levels: &[f32], video_start: f64, timeline: &Timeline) -> Vec<Span> {
    let spans: Vec<Span> =
        speech::segments(levels).into_iter().map(|(a, b)| (a - video_start, b - video_start)).collect();
    timeline.within(&spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_time_skips_the_countdown_and_pauses() {
        // A 3 s countdown and a pause from 5 to 6.5 s.
        let t = Timeline::new(&[(0.0, 3.0), (5.0, 6.5)]);
        assert_eq!((t.capture(0.0), t.capture(2.5)), (3.0, 7.0));
        assert_eq!((t.take(3.0), t.take(7.0)), (0.0, 2.5));
        // Moments that are not in the take close onto its nearest point.
        assert_eq!((t.take(1.0), t.take(6.0)), (0.0, 2.0));
        // What is seen there is the first moment after them.
        assert_eq!((t.capture(2.0), t.seen(2.0), t.seen(1.5)), (5.0, 6.5, 4.5));
        // Speech across the pause is two pieces that touch.
        assert_eq!(t.within(&[(4.0, 7.0)]), vec![(1.0, 2.0), (2.0, 2.5)]);
        // A cut across the pause covers it.
        assert_eq!(t.cuts(&[(1.0, 2.5)]), vec![(4.0, 7.0)]);
    }

    #[test]
    fn spans_merge_and_subtract() {
        assert_eq!(merged(vec![(4.0, 5.0), (1.0, 2.0), (1.5, 3.0), (7.0, 7.0)]), vec![(1.0, 3.0), (4.0, 5.0)]);
        assert_eq!(without(&[(1.0, 5.0), (6.0, 7.0)], &[(2.0, 3.0), (4.5, 6.5)]), vec![(1.0, 2.0), (3.0, 4.5), (6.5, 7.0)]);
        assert_eq!(without(&[(1.0, 2.0)], &[(0.0, 9.0)]), vec![]);
    }

    #[test]
    fn cuts_move_to_the_gap_between_two_words() {
        // Speech with a gap from 1.05 to 1.10 s.
        let mut levels = vec![-25.0f32; 300];
        levels[105..110].fill(-55.0);
        let at = quietest_near(&levels, 1.0, REACH);
        assert!((1.05..1.10).contains(&at), "{at}");
        // None close by: it stays where it was asked for.
        assert_eq!(quietest_near(&levels, 2.0, REACH), 2.0);
        assert_eq!(quietest_near(&[], 2.0, REACH), 2.0);
        assert_eq!(quietest_near(&levels, 99.0, REACH), 99.0);
    }

    #[test]
    fn a_retaken_line_closes_up_like_any_pause() {
        let speech = [(1.0, 3.0), (4.0, 5.5), (7.0, 9.0)];
        let dropped = speech::retake_cuts(&speech, &[speech::Retake { at: 5.9, from: None }]);
        let cuts = automatic(&speech, 10.0, &dropped, Pace::Off);
        assert_eq!(cuts.len(), 1);
        assert!(cuts[0].0 > 3.0 && cuts[0].0 < 4.0 && cuts[0].1 > 5.5 && cuts[0].1 < 7.0, "{cuts:?}");
        // With pauses cut too, the two good lines sit one breath apart.
        let cuts = automatic(&speech, 10.0, &dropped, Pace::Tight);
        let gap: f64 = 4.0 - cuts.iter().map(|(a, b)| (b.min(7.0) - a.max(3.0)).max(0.0)).sum::<f64>();
        assert!((0.25..0.45).contains(&gap), "{gap} {cuts:?}");
    }

    /// A 12 s take of four lines, the second one said again, that was saved
    /// with its pauses shortened. The capture has a 3 s countdown.
    fn take() -> Take {
        let speech = vec![(1.0, 3.0), (4.5, 5.5), (7.0, 8.5), (10.0, 11.0)];
        let dropped = speech::retake_cuts(&speech, &[speech::Retake { at: 5.9, from: None }]);
        let timeline = Timeline::new(&[(0.0, 3.0)]);
        let edits = timeline.cuts(&automatic(&speech, 12.0, &dropped, Pace::Natural));
        let levels = (0..1500).map(|i| {
            let t = i as f64 / 100.0 - 3.0;
            if speech.iter().any(|s| t >= s.0 && t < s.1) { -25.0 } else { -70.0 }
        });
        let cam = crate::webcam::WebcamClip {
            path: "/v/webcam.mkv".into(),
            start: 0.0,
            clock: Vec::new(),
            corner: crate::settings::Webcam::Right,
            size: 0.24,
            scenes: vec![(0.0, CameraLayout::Split), (1.0, CameraLayout::Full), (8.0, CameraLayout::Bubble)],
            mirror: true,
            blur: Default::default(),
            follow: false,
        };
        let file = Path::new("/v/HyperGSR_1.mp4");
        let info = VideoInfo {
            width: 1920,
            height: 1080,
            decoded: (1920, 1080),
            duration_sec: 15.0,
            has_audio: true,
            video_start_sec: 0.0,
            fps: Some(60.0),
            mp4_audio: true,
            joined: false,
            colors: crate::ffmpeg::Colors::Ours,
        };
        let project = Project {
            job: RenderJob { webcam: Some(cam), ..outline(file, None, &info) },
            zoomable: false,
            removed: Some(vec![(0.0, 3.0)]),
            edits,
            dropped,
            pace: Pace::Natural,
            marks: Vec::new(),
            transcript: None,
        };
        Take {
            file: file.into(),
            outline: outline(file, Some(&project), &info),
            project: Some(project),
            timeline,
            duration: 12.0,
            info,
            sound: OnceLock::from((levels.collect::<Vec<_>>(), speech)),
        }
    }

    fn reasons(shown: &Shown) -> Vec<Why> {
        shown.cuts.iter().map(|c| c.why).collect()
    }

    #[test]
    fn automatic_cuts_show_what_they_are_and_go_back_one_by_one() {
        let take = take();
        let mut edits = take.as_saved();
        let saved = take.shown(&edits);
        // The silence at both ends trims; the retaken line and one long
        // pause are cuts of their own.
        assert_eq!(reasons(&saved), [Why::Retake, Why::Pause]);
        assert!((saved.start - 0.75).abs() < 0.01 && (saved.end - 11.5).abs() < 0.01, "{saved:?}");
        assert_eq!(saved.out, take.saved_cuts());
        // Made anew from the sound, they are the ones the video was saved with.
        let anew = automatic(take.speech(), 12.0, &take.dropped(&[]), Pace::Natural);
        assert!(anew.iter().zip(take.saved_cuts()).all(|(a, b)| (a.0 - b.0).abs() + (a.1 - b.1).abs() < 1e-6));

        // The line comes back, and the pauses beside it are shortened.
        take.put_back(&mut edits, saved.cuts[0], 5.0);
        let shown = take.shown(&edits);
        assert_eq!(reasons(&shown), [Why::Pause; 3]);
        assert!(shown.cut_at(5.0).is_none() && shown.cut_at(3.9).is_some() && shown.cut_at(6.3).is_some(), "{shown:?}");
        // A pause comes back whole, and stays when the others change.
        take.put_back(&mut edits, shown.cuts[2], 9.2);
        edits.pace = Pace::Tight;
        let shown = take.shown(&edits);
        assert_eq!(reasons(&shown), [Why::Pause; 2]);
        assert!(shown.cut_at(9.2).is_none(), "{shown:?}");
        edits.pace = Pace::Off;
        let shown = take.shown(&edits);
        assert_eq!((shown.cuts.len(), shown.start, shown.end), (0, 0.0, 12.0));
    }

    #[test]
    fn a_sentence_cut_by_hand_leaves_one_breath() {
        let take = take();
        let mut edits = take.as_saved();
        let line = take.line_at(8.0).unwrap();
        assert!(line.0 < 7.0 && line.1 > 8.5, "{line:?}");
        take.cut(&mut edits, line);
        let shown = take.shown(&edits);
        // Lines two and three are gone as one part, up to just before the
        // next line.
        assert_eq!(reasons(&shown), [Why::Hand]);
        let (a, b) = shown.cuts[0].span;
        assert!((0.3..0.55).contains(&((a - 3.0) + (10.0 - b))), "{shown:?}");
        // It comes back by itself; the retaken line stays out.
        take.put_back(&mut edits, shown.cuts[0], 8.0);
        assert_eq!(take.shown(&edits), take.shown(&take.as_saved()));
        // With pauses kept, only the part itself goes.
        edits.pace = Pace::Off;
        take.cut(&mut edits, (7.0, 8.0));
        take.cut(&mut edits, (7.9, 8.4));
        let shown = take.shown(&edits);
        assert_eq!(shown.cuts.last(), Some(&Cut { span: (7.0, 8.4), why: Why::Hand }));
        // The agent's edit means the same.
        let cuts = take.edited_cuts(&[(7.0, 8.4)], &[], Some(Pace::Off));
        assert!(cuts.iter().any(|c| (c.0 - 7.0).abs() < 0.1 && (c.1 - 8.4).abs() < 0.13), "{cuts:?}");
    }

    #[test]
    fn a_short_selection_is_cut_as_it_was_drawn() {
        let take = take();
        let mut edits = Edits { pace: Pace::Off, ..take.as_saved() };
        // Both ends would run to the quiet before the line.
        let drawn = (7.02, 7.1);
        assert_eq!(take.settled(drawn.0, REACH), take.settled(drawn.1, REACH));
        take.cut(&mut edits, take.settled_span(drawn, REACH));
        assert_eq!(take.shown(&edits).cuts.last(), Some(&Cut { span: drawn, why: Why::Hand }));
    }

    #[test]
    fn a_moved_edge_stays_where_it_was_put() {
        let take = take();
        let mut edits = take.as_saved();
        let pause = take.shown(&edits).cuts[1];
        // Longer and shorter than the automatic cut.
        for to in [(pause.span.0 - 0.2, pause.span.1), (pause.span.0 + 0.3, pause.span.1)] {
            let mut edits = edits.clone();
            take.reshape(&mut edits, pause, to);
            let shown = take.shown(&edits);
            assert_eq!(shown.cuts[1], Cut { span: to, why: Why::Pause });
            // Put back, nothing of it is left.
            take.put_back(&mut edits, shown.cuts[1], to.0);
            assert_eq!(reasons(&take.shown(&edits)), [Why::Retake]);
        }
        // Ends set by hand are not trimmed further.
        (edits.start, edits.end) = (Some(3.5), Some(9.5));
        let shown = take.shown(&edits);
        assert_eq!((shown.start, shown.end), (3.5, 9.5));
        assert_eq!(shown.out.first().map(|s| s.0), Some(0.0));
        assert!((finished_time(&shown.out, 12.0) - (6.0 - shown.cuts.iter().map(|c| c.span.1 - c.span.0).sum::<f64>())).abs() < 1e-9);
    }

    #[test]
    fn an_edited_job_keeps_the_countdown_out_and_takes_layouts_in_take_time() {
        let take = take();
        let mut edits = take.as_saved();
        // The layout changed during the countdown.
        assert_eq!(take.layouts(&edits), vec![(0.0, CameraLayout::Full), (5.0, CameraLayout::Bubble)]);
        let job = take.edited_job(&edits);
        assert_eq!(job.webcam.unwrap().scenes.len(), 3, "untouched layouts stay as recorded");
        edits.layouts = Some(scene::set_from(&take.layouts(&edits), 2.0, CameraLayout::Card));
        (edits.start, edits.aspect) = (Some(2.0), Aspect::Vertical);
        let job = take.edited_job(&edits);
        assert_eq!(job.webcam.unwrap().scenes, vec![(0.0, CameraLayout::Full), (5.0, CameraLayout::Card), (8.0, CameraLayout::Bubble)]);
        assert_eq!(job.output, PathBuf::from("/v/HyperGSR_1-vertical.mp4"));
        let kept = kept_ranges(&job.cuts, 15.0);
        assert_eq!(kept[0].0, 5.0);
        assert!(kept.last().unwrap().1 < 14.6);
        // Edits survive being written down.
        let json = serde_json::to_vec(&edits).unwrap();
        assert_eq!(serde_json::from_slice::<Edits>(&json).unwrap(), edits);
    }

    #[test]
    fn exports_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("hypergsr-edit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("HyperGSR_1.mp4");
        let first = export_path(&src, Aspect::Vertical, ExportFormat::WebM);
        assert_eq!(first, dir.join("HyperGSR_1-vertical.webm"));
        std::fs::write(&first, b"").unwrap();
        assert_eq!(export_path(&src, Aspect::Vertical, ExportFormat::WebM), dir.join("HyperGSR_1-vertical-2.webm"));
        // Another export can begin before the file of this one is there.
        assert_eq!(export_path(&src, Aspect::Vertical, ExportFormat::WebM), dir.join("HyperGSR_1-vertical-3.webm"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
