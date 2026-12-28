//! What is happening in a take while it happens: which line of the script is
//! being read, what was said, and whether anything is wrong with the sound.
//!
//! The teleprompter follows it, an AI agent that helps with the recording
//! (see `agent`) hears and sees through it, and when a recording is saved it
//! tells which lines were said again and which attempt to keep.

use crate::follow::{self, Again, Aside, Reading, Token};
use crate::listen::{Listener, Said};
use crate::settings::CameraLayout;
use crate::speech::Span;
use crate::state::{Phase, SharedStudioState};
use crate::webcam::monotonic_now;
use parking_lot::{Condvar, Mutex};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Something that happened.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub seq: u64,
    /// Take time (see `edit`), while recording.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub t: Option<f64>,
    pub kind: &'static str,
    #[serde(flatten)]
    pub data: Value,
    /// Worth interrupting an agent for. The rest is delivered along with
    /// the next event that is.
    #[serde(skip)]
    pub urgent: bool,
}

/// Events kept for an agent that is busy thinking.
const KEPT: usize = 500;
/// A line read at least this well needs no attention.
const WELL_READ: f32 = 0.8;

#[derive(Default)]
struct Script {
    text: String,
    tokens: Vec<Token>,
    /// The layouts the script asks for, by line.
    cues: Vec<(usize, CameraLayout)>,
    /// The one asked for last.
    cued: Option<CameraLayout>,
    /// Index of the token to be read next.
    next: usize,
    /// Counts the times `next` was set, so the teleprompter notices, and
    /// those when somebody wanted to go there.
    moves: u32,
    asked: u32,
    /// Speech since the words that led to `next`, in seconds.
    since: f64,
    /// Words read per minute, measured.
    pace: Option<f64>,
    /// Lines of the running take as they were read, by CLOCK_MONOTONIC time.
    readings: Vec<Reading>,
    /// What an earlier version of the script already ruled out.
    repeats: Vec<Span>,
    /// Lines since the last reading that are not in the script, and all of
    /// them in the running take.
    beside: Vec<Aside>,
    asides: Vec<Aside>,
    /// Lines wanted once more, and when that was. What began before `retaken`
    /// moves the teleprompter no more.
    again: Vec<Again>,
    retaken: f64,
}

impl Script {
    /// The layout asked for above the line of `token`.
    fn cue_at(&self, token: usize) -> Option<CameraLayout> {
        let line = self.tokens.get(token)?.line;
        self.cues.iter().rev().find(|c| c.0 < line).map(|c| c.1)
    }

    /// The layout to change to for `token`, unless it was asked for before.
    fn cue_to(&mut self, token: usize) -> Option<CameraLayout> {
        let cue = self.cue_at(token).filter(|c| self.cued != Some(*c))?;
        self.cued = Some(cue);
        Some(cue)
    }

    /// Keeps what was said, as it was found in the script.
    fn take_in(&mut self, read: Option<(follow::Place, Vec<Reading>, Vec<Aside>)>, said: &Said) {
        let whole = Aside { from: said.from, to: said.to, text: said.text.clone() };
        let Some((_, readings, rest)) = read else {
            // Perhaps the line just read, given up after a few words.
            let last = self.readings.iter().rev().find(|r| r.sure);
            let again = last.map(|r| follow::attempts(&self.tokens, std::slice::from_ref(&whole), r, 2));
            let again = again.unwrap_or_default();
            if again.is_empty() {
                self.asides.push(whole.clone());
            }
            self.readings.extend(again);
            self.beside.push(whole);
            return;
        };
        let Some(first) = readings.iter().find(|r| r.sure) else {
            self.readings.extend(readings);
            self.asides.extend(rest);
            self.beside.push(whole);
            return;
        };
        let tries = follow::attempts(&self.tokens, &self.beside, first, 1);
        self.asides.retain(|a| !tries.iter().any(|r| r.from == a.from));
        self.readings.extend(tries);
        // What follows in the same breath may be the next line, broken off.
        let end = readings.last().map_or(said.to, |r| r.to);
        let next = |a: &&Aside| a.from >= end - 0.01 && !follow::is_only_excuse(&a.text);
        self.beside = rest.iter().filter(next).cloned().collect();
        self.readings.extend(readings);
        self.asides.extend(rest);
    }
}

/// The teleprompter, as far as following the voice is concerned.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Prompter {
    pub open: bool,
    /// It runs without a recording, and wants to hear the voice.
    pub rehearsing: bool,
    /// It scrolls by the clock and fires the script's cues itself.
    pub by_clock: bool,
}

/// Where in the script the speaker is, for the teleprompter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Position {
    /// Changes whenever the rest is news.
    pub moves: u32,
    /// Changes when it is not from listening, but somebody wants to go there.
    pub asked: u32,
    /// Script line, characters into it, and the index of the word there.
    pub line: usize,
    pub offset: usize,
    pub word: usize,
    pub since: f64,
}

#[derive(Default)]
struct Watch {
    phase: Option<Phase>,
    layout: Option<CameraLayout>,
    /// When the current recording went live.
    live_since: Option<Instant>,
    /// The voice problem last reported, and one heard once so far.
    problem: Option<&'static str>,
    suspect: Option<&'static str>,
    silence_told: bool,
    late_told: bool,
    lost_told: bool,
    /// A warning the island has yet to show.
    warning: Option<String>,
}

/// Used by the island's thread, the listener's, and one for each agent. So
/// that none waits for another for ever, the lock of the whole state is never
/// taken while one of these is held, and these are only taken together in this
/// order: `watch`, `script`, `prompter`, `ears`, and then one of the others.
#[derive(Default)]
pub struct Live {
    events: Mutex<(u64, VecDeque<Event>)>,
    changed: Condvar,
    script: Mutex<Script>,
    ears: Mutex<Option<Listener>>,
    watch: Mutex<Watch>,
    /// What was said in this take, by CLOCK_MONOTONIC time.
    said: Mutex<Vec<Said>>,
    prompter: Mutex<Prompter>,
    transcriber: Mutex<Option<(Instant, bool)>>,
    pub access: Mutex<crate::agent::Access>,
}

/// Whether a recording has the microphone open.
fn runs(phase: Phase) -> bool {
    matches!(phase, Phase::Starting | Phase::Countdown | Phase::Recording | Phase::Paused)
}

/// Lines `from..=to` as people count them.
fn line_numbers(tokens: &[Token]) -> Vec<usize> {
    let mut lines: Vec<usize> = tokens.iter().map(|t| t.line + 1).collect();
    lines.dedup();
    lines
}

fn seconds(t: f64) -> f64 {
    (t * 100.0).round() / 100.0
}

impl Live {
    // ------------------------------------------------------------- events

    pub fn emit(&self, urgent: bool, t: Option<f64>, kind: &'static str, data: Value) {
        let mut events = self.events.lock();
        events.0 += 1;
        let seq = events.0;
        events.1.push_back(Event { seq, t: t.map(seconds), kind, data, urgent });
        if events.1.len() > KEPT {
            events.1.pop_front();
        }
        self.changed.notify_all();
    }

    /// Number of the newest event.
    pub fn seq(&self) -> u64 {
        self.events.lock().0
    }

    /// Everything after event `after`, as soon as something in it is urgent
    /// (or anything at all with `every`), or when `patience` runs out.
    pub fn wait(&self, after: u64, patience: Duration, every: bool) -> Vec<Event> {
        let deadline = Instant::now() + patience;
        let mut events = self.events.lock();
        // A number from before the recorder was restarted.
        let after = if after > events.0 { 0 } else { after };
        loop {
            let news = events.1.iter().filter(|e| e.seq > after);
            if news.clone().any(|e| e.urgent || every) || self.changed.wait_until(&mut events, deadline).timed_out() {
                return events.1.iter().filter(|e| e.seq > after).cloned().collect();
            }
        }
    }

    /// The user wants no agent here any more. Those that wait for news hear it at once.
    pub fn send_agents_away(&self) {
        self.access.lock().send_away();
        self.emit(true, None, "sent_away", json!({}));
    }

    // ------------------------------------------------------------- script

    pub fn set_script(&self, text: &str) {
        let mut s = self.script.lock();
        if s.text == text {
            return;
        }
        // Word numbers mean something else from here on.
        let ruled_out = follow::superseded(&s.tokens, &s.readings, &s.asides, &s.again);
        s.repeats.extend(ruled_out);
        s.readings.clear();
        s.again.clear();
        // Editing the text keeps the place.
        let line = s.tokens.get(s.next).map(|t| t.line);
        s.tokens = follow::tokens(text);
        s.cues = text.lines().enumerate().filter_map(|(n, l)| Some((n, follow::cue(l)?))).collect();
        s.text = text.to_string();
        s.next = line.map_or(0, |l| s.tokens.iter().position(|t| t.line >= l).unwrap_or(0));
        s.moves += 1;
    }

    pub fn script(&self) -> String {
        self.script.lock().text.clone()
    }

    /// Goes to script line `line` (from 0), or the first one after it that
    /// is read out.
    pub fn go_to_line(&self, line: usize) {
        let mut s = self.script.lock();
        s.next = s.tokens.iter().position(|t| t.line >= line).unwrap_or(s.tokens.len());
        s.moves += 1;
        s.asked += 1;
        s.since = 0.0;
    }

    /// An agent wants script line `line` once more.
    pub fn ask_for_line(&self, line: usize) {
        self.go_to_line(line);
        let mut s = self.script.lock();
        let Some(line) = s.tokens.get(s.next).map(|t| t.line) else { return };
        s.retaken = monotonic_now();
        let again = Again { at: s.retaken, line, from: None };
        s.again.push(again);
    }

    /// Follows someone who scrolled there by hand.
    pub fn scrolled_to_line(&self, line: usize) {
        let mut s = self.script.lock();
        s.next = s.tokens.iter().position(|t| t.line >= line).unwrap_or(s.tokens.len());
    }

    pub fn position(&self) -> Option<Position> {
        let s = self.script.lock();
        let last = s.tokens.last()?;
        // Past the last word when everything was read.
        let (line, offset) =
            s.tokens.get(s.next).map_or((last.line, last.offset + 1), |t| (t.line, t.offset));
        Some(Position { moves: s.moves, asked: s.asked, line, offset, word: s.next, since: s.since })
    }

    /// Words per minute, as measured while reading.
    pub fn pace(&self) -> Option<f64> {
        self.script.lock().pace
    }

    /// The line being read (counted from 1) and how many there are.
    pub fn progress(&self) -> (Option<usize>, usize) {
        let s = self.script.lock();
        (s.tokens.get(s.next).map(|t| t.line + 1), s.text.lines().count())
    }

    // ---------------------------------------------------------- listening

    /// Whether what they say has been waiting to be understood for more than
    /// `patience` seconds: the computer has too much else to do.
    pub fn is_behind(&self, patience: f64) -> bool {
        let unheard = self.ears.lock().as_ref().and_then(Listener::unheard);
        unheard.is_some_and(|from| monotonic_now() - from > patience)
    }

    /// The voice right now, while listening.
    pub fn voice(&self) -> Option<crate::listen::Voice> {
        self.ears.lock().as_ref().filter(|l| l.hears()).map(Listener::voice)
    }

    pub fn set_prompter(&self, now: Prompter) {
        *self.prompter.lock() = now;
    }

    /// Whether the script's cues are fired by what is heard.
    pub fn cues_by_voice(&self) -> bool {
        !self.prompter.lock().by_clock && self.understands()
    }

    /// Whether the words are known soon after they are said.
    pub fn understands(&self) -> bool {
        self.ears.lock().as_ref().is_some_and(Listener::transcribes) && self.has_transcriber()
    }

    /// Whether nothing more will be understood in this take.
    pub fn is_lost(&self) -> bool {
        self.ears.lock().as_ref().is_some_and(|l| l.is_lost() || !l.hears())
    }

    /// Looking for one reads folders, and this is asked for every picture on
    /// the screen: the answer is good for a few seconds.
    fn has_transcriber(&self) -> bool {
        let mut known = self.transcriber.lock();
        match *known {
            Some((at, is)) if at.elapsed() < Duration::from_secs(5) => is,
            _ => known.insert((Instant::now(), crate::transcribe::available())).1,
        }
    }

    /// Notices what changed in the recorder. The island calls this on each
    /// of its ticks.
    pub fn observe(self: &Arc<Self>, state: &SharedStudioState) {
        let Some((phase, layout, since, mic, t)) = state.try_lock().map(|g| {
            let live = matches!(g.phase(), Phase::Recording | Phase::Paused);
            let t = live.then(|| f64::from(g.recording_elapsed_sec()));
            let since = g.scene_since().filter(|_| live).and_then(|at| g.take_time(at));
            (g.phase(), g.has_scenes().then(|| g.scene()), since, g.records_microphone(), t)
        }) else {
            return;
        };
        let mut begin_with = None;
        let mut watch = self.watch.lock();
        if watch.phase != Some(phase) {
            let before = watch.phase.replace(phase);
            if phase == Phase::Starting && before != Some(Phase::Interrupted) {
                *watch = Watch { phase: Some(phase), ..Watch::default() };
                self.said.lock().clear();
                let mut s = self.script.lock();
                *s = Script {
                    text: std::mem::take(&mut s.text),
                    tokens: std::mem::take(&mut s.tokens),
                    cues: std::mem::take(&mut s.cues),
                    moves: s.moves + 1,
                    asked: s.asked,
                    pace: s.pace,
                    ..Script::default()
                };
            }
            if phase == Phase::Recording && watch.live_since.is_none() {
                watch.live_since = Some(Instant::now());
                if self.cues_by_voice() {
                    begin_with = self.script.lock().cue_to(0);
                }
            }
            if before.is_some() {
                // A recording that starts needs nobody's attention until it
                // is live; saving is followed by saved.
                let urgent = !matches!(phase, Phase::Starting | Phase::Countdown | Phase::Saving | Phase::Idle);
                self.emit(urgent, t, "recorder", json!({ "phase": phase }));
            }
        }
        if watch.layout != layout {
            watch.layout = layout;
            if let Some(layout) = layout {
                self.emit(false, since.or(t), "layout", json!({ "to": layout.name() }));
            }
        }

        let prompter = *self.prompter.lock();
        let running = runs(phase);
        let wanted = mic && running || prompter.rehearsing;
        let mut ears = self.ears.lock();
        if wanted && ears.is_none() {
            let (names, live, state) = (self.clone(), self.clone(), state.clone());
            let listener = Listener::start(move || follow::names(&names.script()), move |said| live.heard(&state, said));
            *ears = listener.map_err(|err| eprintln!("[HyperGSR] cannot listen along: {err:#}")).ok();
        } else if !wanted && !running {
            // One that a recording used was taken along by it.
            ears.take();
        }
        if let Some(l) = ears.as_ref() {
            l.transcribe(prompter.open || self.access.lock().is_active());
            let long_enough = watch.live_since.is_some_and(|s| s.elapsed().as_secs() >= 5);
            if phase == Phase::Recording && !watch.lost_told && (l.is_lost() || !l.hears()) {
                watch.lost_told = true;
                let (problem, advice) = if l.hears() {
                    ("not understood", "Your words cannot be understood right now. The teleprompter goes at its own pace.")
                } else {
                    ("not heard", "The teleprompter does not hear you any more. It goes at its own pace.")
                };
                watch.warning = Some(advice.into());
                self.emit(true, t, "voice", json!({ "problem": problem, "advice": advice }));
            }
            let quiet = l.hears() && l.voice().is_silent();
            if phase == Phase::Recording && long_enough && !watch.silence_told && quiet {
                watch.silence_told = true;
                let advice = "Your microphone gives no sound. Is it muted, or is another one selected?";
                watch.warning = Some(advice.into());
                self.emit(true, t, "voice", json!({ "problem": "silent", "advice": advice }));
            }
        }
        drop(ears);
        if phase == Phase::Recording && !watch.late_told && self.is_behind(20.0) {
            watch.late_told = true;
            let advice = "The computer is too busy to understand them in time: their lines come late, and the \
                          teleprompter goes by their pace. Do not ask for a line again that is long past; find it in \
                          the transcript afterwards.";
            self.emit(true, t, "voice", json!({ "problem": "late", "advice": advice }));
        }
        drop(watch);
        if let Some(layout) = begin_with {
            state.lock().begin_with(layout);
        }
    }

    /// Another microphone was chosen: from the next tick on, listens to that
    /// one. A recording keeps the one it began with.
    pub fn listen_anew(&self, phase: Phase) {
        if !runs(phase) {
            self.ears.lock().take();
        }
    }

    /// Something the speaker has to know at once.
    pub fn take_warning(&self) -> Option<String> {
        self.watch.lock().warning.take()
    }

    /// Takes the listener along to where the recording is saved.
    pub fn take_ears(&self) -> Option<Listener> {
        self.ears.lock().take()
    }

    /// Everything said in this take, by CLOCK_MONOTONIC time, also in its
    /// pauses.
    pub fn said(&self) -> Vec<Said> {
        self.said.lock().clone()
    }

    /// What to drop because it was said again, by CLOCK_MONOTONIC time.
    /// Complete once the listener has finished.
    pub fn repeats(&self) -> Vec<Span> {
        let s = self.script.lock();
        let mut out = s.repeats.clone();
        out.extend(follow::superseded(&s.tokens, &s.readings, &s.asides, &s.again));
        out
    }

    /// A line has been said.
    fn heard(&self, state: &SharedStudioState, said: Said) {
        let (from, to, idle) = {
            let g = state.lock();
            (g.take_time(said.from), g.take_time(said.to), g.phase() == Phase::Idle)
        };
        if !said.text.is_empty() {
            self.said.lock().push(said.clone());
        }
        let length = said.to - said.from;
        // While a recording starts, and where a pause cut into the line, it
        // is not in the video. Then it takes the place of none that is.
        let mut recorded = idle;
        if let (Some(a), Some(b)) = (from, to) {
            // During a pause no recorded time passes: this is not for the
            // video, but for whoever helps.
            if b - a < length * 0.3 {
                if b > 0.0 && !said.text.is_empty() && self.access.lock().is_active() {
                    self.emit(true, None, "asked", json!({ "text": said.text }));
                }
                return;
            }
            recorded = b - a > length * 0.9;
        }
        self.judge_voice(&said, to);
        if said.text.is_empty() {
            return;
        }

        let mut s = self.script.lock();
        let before = s.next;
        let read = follow::read(&s.tokens, &said.words, (said.from, said.to), before);
        let last = read.as_ref().and_then(|r| r.1.last());
        let command = follow::retake_command(&said.words)
            .filter(|&k| !follow::is_in_script(&s.tokens, &said.words, k, last, before))
            .map(|k| said.words[k].from);
        if command.is_some() && follow::is_only_excuse(&said.text) {
            drop(s);
            self.take_back(state, said.to, None, said.from, "voice");
            return;
        }
        // Wanted once more while it was still being said or understood. The
        // teleprompter has gone back already, perhaps to the wrong line.
        if said.from < s.retaken - 0.15 {
            if recorded {
                s.take_in(read, &said);
            }
            let s = &mut *s;
            let line = s.readings.last().filter(|r| r.from >= said.from).map(|r| s.tokens[r.first].line);
            let unclear = |a: &&mut Again| a.from.is_some_and(|from| from > said.from - 0.15 && from < said.to);
            if let Some((line, again)) = line.zip(s.again.last_mut().filter(unclear)) {
                (again.line, again.from) = (line, None);
                s.next = s.tokens.iter().position(|t| t.line == line).unwrap_or(before);
                s.moves += 1;
            }
            return;
        }
        let mut event = json!({ "text": said.text });
        if let (Some(a), Some(b)) = (from, to) {
            event["from"] = seconds(a).into();
            event["to"] = seconds(b).into();
        } else if self.prompter.lock().rehearsing {
            event["rehearsal"] = true.into();
        }
        let mut well = s.tokens.is_empty();
        let mut finished = false;
        // Layout changes that belong to this line or follow it.
        let mut cues: Vec<(f64, CameraLayout)> = Vec::new();
        if let Some((place, readings, _)) = &read {
            let lines = line_numbers(&s.tokens[place.from..place.to]);
            event["lines"] = lines.into();
            event["accuracy"] = seconds(place.accuracy.into()).into();
            well = place.accuracy >= WELL_READ;
            // Whole lines between the last one read and this one.
            if place.from > before {
                let rest = |t: &&Token| before > 0 && t.line == s.tokens[before - 1].line;
                let first = before + s.tokens[before..].iter().take_while(rest).count();
                let last = s.tokens[place.from].line;
                let skipped = line_numbers(&s.tokens[first.min(place.from)..place.from]);
                let skipped: Vec<usize> = skipped.into_iter().filter(|l| *l != last + 1).collect();
                if !skipped.is_empty() {
                    event["skipped"] = skipped.into();
                    well = false;
                }
            }
            let words = (place.to - place.from) as f64;
            if words >= 5.0 && length > 1.0 {
                let measured = (words * 60.0 / length).clamp(60.0, 260.0);
                s.pace = Some(s.pace.map_or(measured, |p| p + (measured - p) * 0.35));
            }
            // The video is put together later, so a change can be dated
            // back to the pause it belongs in.
            for read in readings.iter().filter(|r| r.sure) {
                cues.extend(s.cue_to(read.first).map(|to| (read.from - 0.15, to)));
                finished = place.to == s.tokens.len() && before < s.tokens.len();
            }
            if readings.iter().any(|r| r.sure) {
                cues.extend(s.cue_to(place.to).map(|to| (said.to + 0.2, to)));
            }
            s.next = place.to;
            s.since = self.speaking_since(said.to);
        } else {
            // Something else was said: the teleprompter goes back to where
            // the script was left.
            s.since = 0.0;
        }
        if recorded {
            s.take_in(read, &said);
        }
        s.moves += 1;
        drop(s);
        if !cues.is_empty() && self.cues_by_voice() {
            let mut g = state.lock();
            cues.into_iter().for_each(|(at, to)| g.set_scene_at(to, at));
        }
        self.emit(!well && command.is_none(), from, "said", event);
        if let Some(call) = command {
            self.take_back(state, said.to, None, call, "voice");
        } else if finished {
            self.emit(true, to, "script_end", json!({}));
        }
    }

    /// Seconds of speech since the moment `at`, as far as is known.
    fn speaking_since(&self, at: f64) -> f64 {
        let speaking = self.voice().is_some_and(|v| v.speaking);
        // There was a gap of at least this long, or it was no line's end.
        if speaking { (monotonic_now() - at - crate::speech::PHRASE_GAP).max(0.0) } else { 0.0 }
    }

    fn judge_voice(&self, said: &Said, t: Option<f64>) {
        let mut watch = self.watch.lock();
        let problem = said.voice.problem();
        let name = problem.map(|p| p.0);
        // Twice in a row, so one cough changes nothing.
        let sure = watch.suspect == name;
        watch.suspect = name;
        if !sure || watch.problem == name {
            return;
        }
        watch.problem = name;
        match problem {
            Some((problem, advice)) => {
                self.emit(true, t, "voice", json!({ "problem": problem, "advice": advice }));
                watch.warning = (problem == "too loud").then(|| advice.to_string());
            }
            None => self.emit(false, t, "voice", json!({ "problem": null, "advice": "The voice is fine again" })),
        }
    }

    // ------------------------------------------------------------ retakes

    /// The speaker wants to say the line again that is being said right now,
    /// or that was just said: it will be cut, and the teleprompter goes back
    /// to its beginning.
    pub fn retake(&self, state: &SharedStudioState, by: &str) -> bool {
        let at = monotonic_now();
        let unheard = self.ears.lock().as_ref().and_then(Listener::unheard).filter(|from| *from < at - 0.15);
        self.take_back(state, at, unheard, at, by)
    }

    /// Takes back the line said before the moment `at`. `unheard` is when
    /// the speech began that is not transcribed yet; `call` is when the call
    /// itself began.
    fn take_back(&self, state: &SharedStudioState, at: f64, unheard: Option<f64>, call: f64, by: &str) -> bool {
        let mut s = self.script.lock();
        let line_of = |s: &Script, token: usize| s.tokens.get(token).or(s.tokens.last()).map(|t| t.line);
        // What was said since the script was last followed: the last of it,
        // with the excuses that led up to it without a real pause.
        let mut from: Option<f64> = None;
        for b in s.beside.iter().rev().filter(|b| b.from < call) {
            if from.is_some_and(|from| from - b.to > 1.2 || !follow::is_only_excuse(&b.text)) {
                break;
            }
            from = Some(b.from);
        }
        let from = from.or(unheard);
        // The line that belongs to, or else the line last read.
        let line = match from {
            Some(_) => line_of(&s, s.next),
            None => s.readings.iter().rev().find(|r| r.sure).and_then(|r| line_of(&s, r.first)),
        };
        // Where it can be told whether the line is said again, it goes only
        // then. Without words or a script the speaker has to be believed.
        let compared = line.filter(|_| by == "voice" || self.understands());
        if let Some(line) = compared {
            s.again.push(Again { at, line, from });
            s.next = s.tokens.iter().position(|t| t.line >= line).unwrap_or(s.next);
        }
        // The call itself is no part of the video.
        if call < at {
            s.repeats.push((call, at));
        }
        s.beside.clear();
        s.retaken = at;
        s.since = 0.0;
        s.moves += 1;
        s.asked += 1;
        let next = s.next;
        let cue = s.cue_to(next);
        drop(s);
        if let Some(cue) = cue.filter(|_| self.cues_by_voice()) {
            state.lock().set_scene_at(cue, at);
        }

        let t = {
            let mut g = state.lock();
            let running = matches!(g.phase(), Phase::Recording | Phase::Paused);
            if !running || compared.is_none() && !g.retake(at, from.or((call < at).then_some(call))) {
                return false;
            }
            g.take_time(at)
        };
        self.emit(true, t, "retake", json!({ "line": line.map(|l| l + 1), "by": by }));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listen::Voice;
    use crate::state::StudioState;
    use crate::transcribe::Word;

    fn said(text: &str, from: f64) -> Said {
        let count = text.split(' ').count() as f64;
        let words = text.split(' ').enumerate().map(|(i, w)| {
            let from = from + i as f64 * 0.4;
            Word { from, to: from + 0.35, text: w.into() }
        });
        Said {
            from,
            to: from + count * 0.4,
            text: text.into(),
            words: words.collect(),
            voice: Voice { voice: -22.0, floor: -60.0, peak: -8.0, ..Voice::default() },
        }
    }

    const SCRIPT: &str = "[camera]\nEvery app builder starts writing code at once.\nThat is why my side projects fall apart.\n\
        [split]\nThis one makes me plan first.\nIt asks me who the app is for.\n";

    fn rehearse(lines: &[(&str, f64)]) -> Live {
        let live = Live::default();
        live.set_script(SCRIPT);
        let state = Arc::new(Mutex::new(StudioState::new(64, 64)));
        for (text, at) in lines {
            live.heard(&state, said(text, *at));
        }
        live
    }

    fn data(events: &[Event], kind: &str) -> Vec<Value> {
        events.iter().filter(|e| e.kind == kind).map(|e| e.data.clone()).collect()
    }

    #[test]
    fn the_script_is_followed_and_only_trouble_is_urgent() {
        let live = rehearse(&[("Every app builder starts writing code at once.", 1.0)]);
        // The next word is the first of the line after.
        let p = live.position().unwrap();
        assert_eq!((p.line, p.offset, p.word), (2, 0, 8));
        assert!((live.pace().unwrap() - 150.0).abs() < 1.0);
        // Nothing to say about a line that went well.
        assert!(live.wait(0, Duration::ZERO, false).iter().all(|e| !e.urgent));
        assert_eq!(live.wait(0, Duration::ZERO, true).len(), 1);
    }

    #[test]
    fn cues_belong_to_the_pause_before_their_line() {
        let live = Live::default();
        live.set_script(SCRIPT);
        let mut s = live.script.lock();
        // "[camera]" stands above the first line, "[split]" above the third.
        assert_eq!(s.cue_to(0), Some(CameraLayout::Full));
        assert_eq!(s.cue_to(8), None, "asked for already");
        assert_eq!(s.cue_to(16), Some(CameraLayout::Split));
        // Going back for a line restores what it was read with.
        assert_eq!(s.cue_to(8), Some(CameraLayout::Full));
        assert_eq!(s.cue_to(99), None);
    }

    #[test]
    fn a_skipped_line_is_noticed() {
        let live = rehearse(&[
            ("Every app builder starts writing code at once.", 1.0),
            ("This one makes me plan first.", 6.0),
            ("It asks me who the app is for.", 9.0),
        ]);
        let events = live.wait(0, Duration::ZERO, false);
        let said = data(&events, "said");
        assert_eq!(said[1]["skipped"], json!([3]));
        assert_eq!(said[1]["lines"], json!([5]));
        assert!(said[2].get("skipped").is_none(), "{said:?}");
        assert_eq!(data(&events, "script_end").len(), 1);
    }

    #[test]
    fn talk_beside_the_script_keeps_the_place() {
        let live = rehearse(&[
            ("Every app builder starts writing code at once.", 1.0),
            ("Sorry, let me get some water.", 6.0),
        ]);
        let p = live.position().unwrap();
        assert_eq!((p.line, p.word), (2, 8));
        let events = live.wait(0, Duration::ZERO, false);
        assert!(events.iter().any(|e| e.kind == "said" && e.urgent && e.data.get("lines").is_none()), "{events:?}");
    }

    #[test]
    fn waiting_ends_with_news_or_with_patience() {
        let live = Arc::new(Live::default());
        let started = Instant::now();
        assert!(live.wait(0, Duration::from_millis(60), false).is_empty());
        assert!(started.elapsed() >= Duration::from_millis(60));
        let other = live.clone();
        let waiting = std::thread::spawn(move || other.wait(0, Duration::from_secs(5), false));
        std::thread::sleep(Duration::from_millis(30));
        live.emit(false, None, "layout", json!({ "to": "split" }));
        std::thread::sleep(Duration::from_millis(30));
        assert!(!waiting.is_finished(), "a quiet event does not wake anyone");
        live.emit(true, Some(1.234), "ask", json!({}));
        let got = waiting.join().unwrap();
        assert_eq!(got.iter().map(|e| e.kind).collect::<Vec<_>>(), ["layout", "ask"]);
        assert_eq!(serde_json::to_value(&got[1]).unwrap(), json!({ "seq": 2, "t": 1.23, "kind": "ask" }));
        // From before a restart: everything is new.
        assert_eq!(live.wait(99, Duration::ZERO, true).len(), 2);
    }

    #[test]
    fn a_voice_problem_is_told_once_it_is_certain() {
        let live = Live::default();
        let quiet = |at| Said { voice: Voice { voice: -50.0, floor: -70.0, peak: -30.0, ..Voice::default() }, ..said("a b c", at) };
        live.judge_voice(&quiet(0.0), None);
        assert_eq!(live.seq(), 0);
        for at in 1..4 {
            live.judge_voice(&quiet(at as f64), None);
        }
        let events = live.wait(0, Duration::ZERO, true);
        assert_eq!(data(&events, "voice").len(), 1);
        assert_eq!(events[0].data["problem"], "too quiet");
        live.judge_voice(&said("a b c", 9.0), None);
        live.judge_voice(&said("a b c", 11.0), None);
        assert_eq!(live.wait(events[0].seq, Duration::ZERO, true).len(), 1, "and once when it is over");
    }

    /// Where a retake at 20 s goes back to, and what is cut when `then` is
    /// said afterwards.
    fn taken_back(lines: &[(&str, f64)], unheard: Option<f64>, then: &str) -> (usize, Vec<Span>) {
        let live = rehearse(lines);
        let state = Arc::new(Mutex::new(StudioState::new(64, 64)));
        live.take_back(&state, 20.0, unheard, 20.0, "voice");
        let line = live.position().unwrap().line + 1;
        live.heard(&state, said(then, 21.0));
        let cuts = crate::edit::merged(live.repeats());
        (line, cuts.iter().map(|c| ((c.0 * 10.0).round() / 10.0, (c.1 * 10.0).round() / 10.0)).collect())
    }

    #[test]
    fn a_retake_takes_back_the_right_line() {
        let (one, two) = ("Every app builder starts writing code at once.", "That is why my side projects fall apart.");
        let next = "This one makes me plan first.";
        // The line that was just read, but only once it is said again.
        assert_eq!(taken_back(&[(one, 1.0), (two, 6.0)], None, two), (3, vec![(6.0, 21.0)]));
        assert_eq!(taken_back(&[(one, 1.0), (two, 6.0)], None, next), (3, vec![]));
        // Broken off in the middle, in two pieces.
        let pieces = [(one, 1.0), ("That is why my", 6.0), ("side projects uh", 8.5)];
        assert_eq!(taken_back(&pieces, None, two), (3, vec![(6.0, 21.0)]));
        // The next line went wrong at its first word, or is not transcribed
        // yet: the good line before it stays.
        assert_eq!(taken_back(&[(one, 1.0), ("Um sorry", 6.0)], None, two), (3, vec![(6.0, 21.0)]));
        assert_eq!(taken_back(&[(one, 1.0)], Some(18.0), two), (3, vec![(18.0, 21.0)]));
        assert_eq!(taken_back(&[(one, 1.0)], Some(18.0), next), (3, vec![]));
        // The second attempt went wrong too.
        assert_eq!(taken_back(&[(one, 1.0), (two, 6.0), (two, 12.0)], None, two), (3, vec![(6.0, 21.0)]));
        // What is said again counts, however well it was said before.
        let other = "That is why my own projects fall over.";
        assert_eq!(taken_back(&[(one, 1.0), (two, 6.0)], None, other), (3, vec![(6.0, 21.0)]));
        // A remark before the attempt stays.
        let remark = [(one, 1.0), ("And honestly, I did not expect that.", 6.0), ("Thaddeus my", 9.5)];
        assert_eq!(taken_back(&remark, None, two), (3, vec![(9.5, 21.0)]));
    }

    #[test]
    fn a_retake_during_the_line_takes_back_that_line() {
        let live = rehearse(&[("Every app builder starts writing code at once.", 1.0)]);
        let state = Arc::new(Mutex::new(StudioState::new(64, 64)));
        // The call comes before the words are known: a whole line, and the beginning of the next.
        live.take_back(&state, 20.0, Some(14.0), 20.0, "voice");
        live.heard(&state, said("That is why my side projects fall apart. This one makes", 14.0));
        assert_eq!(live.position().unwrap().line, 4, "back to the line that went wrong");
        live.heard(&state, said("This one makes me plan first.", 22.0));
        let cuts = live.repeats();
        assert!(cuts.len() == 1 && (cuts[0].0 - 17.2).abs() < 0.01 && cuts[0].1 == 22.0, "{cuts:?}");
    }

    /// A script about a small app, what people say beside it, and how they quote it.
    const APP: [&str; 15] = [
        "Every app builder starts writing code the second you hit enter.",
        "That is exactly why my side projects fall apart in week two.",
        "So today I am trying one that makes me plan first.", "This is Modalio.", "I will give it one real idea.",
        "Shops near me still write down who owes them money in a notebook.",
        "It asks me who the app is for and what it should do first.",
        "Then it writes a plan that I can read in five minutes.",
        "I can change every line of it before any code is written.",
        "Now it builds the app, and I can watch it work.", "You can see the list of customers on the left.",
        "I add a customer, and I type in what she owes me.", "It sends her a reminder on WhatsApp.",
        "The whole thing took me one evening.", "If you want to try it, the link is below.",
    ];
    const REMARKS: [&str; 40] = [
        "So let me show you what I mean.", "I can not believe how fast this is.",
        "And this is the part that I like most.", "This one took me a while to understand.",
        "It is a small thing, but it matters to me.", "You can see that it even remembers her name.",
        "I will be honest, I did not expect that.", "Now it gets interesting, so stay with me.",
        "I can tell you that my uncle still does this on paper.", "So one of my friends asked me who this is for.",
        "Then it asked me something I had never thought of.", "That is the reason I wanted to make this video.",
        "It should do the first step on its own, and it does.", "I am not paid to say any of this, by the way.",
        "The whole reason is that people forget who owes them money.", "If you want, you can skip that part.",
        "I add one more here, just to show you.", "It works the same way on the phone.",
        "Let me type that in again, a bit slower.", "This is what I would send to my mother.",
        "Do you know how many apps I have started like this?",
        "Have you ever tried to read your own notes from last year?",
        "What would you build if it only took one evening?", "Can you close the door, please? I am recording.",
        "One moment, the dog wants to go out.", "No, not now, I will be there in five minutes.",
        "My uncle's notebook has more customers than my last three apps.",
        "It even survived my cat walking over the keyboard.", "Thank you so much for all the comments last week.",
        "Thanks to everybody who sent me an idea for this one.",
        "And when I say one evening, I mean one evening, with dinner in between.",
        "The link is below, as always, so you do not have to type anything.",
        "Remember, every other app builder would be writing code by now.",
        "A plan first, and code second, that is really all there is to it.", "It is fast, fast, really fast.",
        "And then it waits, and waits, and waits for me.", "Okay, this next part is a bit technical.",
        "Now comes the part that I was afraid of.", "Wait until you see what it does with the phone number.",
        "I know, I know, it sounds too good to be true.",
    ];
    const QUOTES: [&str; 7] = [
        "So, as I said: every app builder starts writing code the second you hit enter.",
        "Every app builder starts writing code the second you hit enter.",
        "Remember what I said, my side projects fall apart in week two.", "This is Modalio.",
        "It sends her a reminder on WhatsApp.", "One evening. The whole thing took me one evening.",
        "I can change every line of it before any code is written.",
    ];

    /// Which of these phrases, said one after another beside that script, are
    /// cut, and how many seconds of them.
    fn cut_of(phrases: &[&str]) -> Vec<(String, f64)> {
        let live = Live::default();
        live.set_script(&APP.join("\n"));
        let state = Arc::new(Mutex::new(StudioState::new(64, 64)));
        let mut at = 1.0;
        let mut spans: Vec<Said> = Vec::new();
        for text in phrases {
            spans.push(said(text, at));
            at = spans[spans.len() - 1].to + 1.0;
            live.heard(&state, spans[spans.len() - 1].clone());
        }
        let cuts = crate::edit::merged(live.repeats());
        let lost = |s: &Said| cuts.iter().map(|c| (c.1.min(s.to) - c.0.max(s.from)).max(0.0)).sum::<f64>();
        spans.into_iter().map(|s| (lost(&s), s.text)).filter(|l| l.0 > 0.05).map(|(l, text)| (text, l)).collect()
    }

    #[test]
    fn what_is_said_beside_the_script_is_never_cut() {
        // All of them in one take between the lines, each time elsewhere.
        for shift in [0, 7] {
            let mut phrases: Vec<&str> = Vec::new();
            for (k, line) in APP.iter().enumerate() {
                phrases.push(line);
                phrases.extend(REMARKS.iter().skip((k + shift) % APP.len()).step_by(APP.len()));
            }
            assert_eq!(cut_of(&phrases), []);
        }
        // Between a fumble and its repeat, and between two whole tries.
        for (i, remark) in REMARKS.iter().enumerate() {
            let line = APP[i % APP.len()];
            let fumble = &line[..line.match_indices(' ').nth(2).map_or(line.len(), |m| m.0)];
            for first in [fumble, line] {
                let lost = cut_of(&[first, remark, line]);
                assert!(lost.iter().all(|l| l.0 != *remark), "{lost:?}");
            }
        }
        // A line quoted later, in between or at the very end, is no new try.
        for quote in QUOTES {
            for place in [5, APP.len()] {
                let mut phrases = APP.to_vec();
                phrases.insert(place, quote);
                assert_eq!(cut_of(&phrases), []);
            }
        }
        let opening = [&APP[..], &APP[..2]].concat();
        assert_eq!(cut_of(&opening), []);
        // But to start over is one.
        let twice = [APP, APP].concat();
        assert_eq!(cut_of(&twice).len(), APP.len());
    }

    #[test]
    fn editing_the_script_keeps_the_place() {
        let live = rehearse(&[("Every app builder starts writing code at once.", 1.0)]);
        live.set_script(&SCRIPT.replace("my side", "all my"));
        assert_eq!(live.position().unwrap().line, 2);
        live.go_to_line(3);
        assert_eq!(live.position().unwrap().line, 4, "a cue is not read out");
        assert_eq!(live.progress(), (Some(5), 6));
    }
}
