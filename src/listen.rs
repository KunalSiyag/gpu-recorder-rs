//! Listens along while recording: whether you are speaking, how well you
//! can be heard, and what you just said. The teleprompter follows it, and an
//! AI agent helping with the take hears through it.

use crate::speech::{self, Tracker, HOP, RATE};
use crate::transcribe::{self, Whisper, Word};
use crate::webcam::monotonic_now;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// The voice at this moment.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Voice {
    pub speaking: bool,
    /// Seconds since the last word.
    pub quiet_sec: f64,
    /// Room noise, normal voice, and loudest recent peak, in dBFS.
    pub floor: f32,
    pub voice: f32,
    pub peak: f32,
    /// How loud it is right now, for the eye: 0 in a quiet room, 1 for a raised voice.
    pub loud: f32,
}

impl Voice {
    /// What is wrong with how a line came in, and what helps. Both levels
    /// have to be those of the line itself.
    pub fn problem(&self) -> Option<(&'static str, &'static str)> {
        if self.peak > -0.5 {
            Some(("too loud", "Your voice distorts. Lower the input volume, or move back a little"))
        } else if self.voice < -42.0 {
            Some(("too quiet", "You are hard to hear. Raise the input volume, or move closer to the microphone"))
        } else if self.voice - self.floor < 10.0 {
            Some(("noisy", "The room is nearly as loud as you. Turn off fans, or move closer to the microphone"))
        } else {
            None
        }
    }

    /// No signal at all, not even the noise every open microphone has.
    pub fn is_silent(&self) -> bool {
        self.peak < -84.0
    }
}

/// A line that has just been said, by CLOCK_MONOTONIC time.
#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    pub from: f64,
    pub to: f64,
    /// Empty without a transcriber.
    pub text: String,
    pub words: Vec<Word>,
    pub voice: Voice,
}

/// Work for the transcriber: a line and its sound, or nothing, to have it
/// ready before the first line comes.
type Job = Option<(Said, Vec<i16>)>;

/// Listening, until dropped.
pub struct Listener {
    child: Mutex<Child>,
    /// Nothing that is heard matters any more.
    dropped: Arc<AtomicBool>,
    voice: Arc<Mutex<Voice>>,
    transcribe: Arc<AtomicBool>,
    jobs: crossbeam_channel::Sender<Job>,
    /// When the lines began that are being worked on, and the one being said.
    pending: Arc<Mutex<(VecDeque<f64>, Option<f64>)>>,
    /// A line was handed over without its text, or not at all.
    missed: Arc<AtomicBool>,
    /// Nobody waits for more sound.
    closing: Arc<AtomicBool>,
    /// No more sound comes, and no more words.
    lost: Arc<(AtomicBool, AtomicBool)>,
    /// Says when every line has been handed over.
    done: crossbeam_channel::Receiver<()>,
}

/// A phrase this long is handed over without waiting for its end.
const LONGEST: f64 = 14.0;
/// Readings the noise and voice levels are taken from.
const MEMORY: usize = 12 * RATE / HOP;

impl Listener {
    /// Starts listening to the microphone. `on_said` gets each line, from
    /// another thread, with its text once [`Self::transcribe`] is on; `hint`
    /// gives names that may come up in it.
    pub fn start(
        hint: impl Fn() -> String + Send + 'static,
        on_said: impl Fn(Said) + Send + 'static,
    ) -> anyhow::Result<Self> {
        let mut child = crate::ffmpeg::command()
            .args(["-loglevel", "error"])
            .args(crate::ffmpeg::mic_input())
            .args(["-af", "highpass=f=90", "-ac", "1", "-ar", &RATE.to_string(), "-f", "s16le", "pipe:1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut out = child.stdout.take().ok_or_else(|| anyhow::anyhow!("no sound from ffmpeg"))?;
        let dropped = Arc::new(AtomicBool::new(false));
        let voice = Arc::new(Mutex::new(Voice::default()));
        let transcribe = Arc::new(AtomicBool::new(false));
        let pending: Arc<Mutex<(VecDeque<f64>, Option<f64>)>> = Arc::default();
        let missed = Arc::new(AtomicBool::new(false));
        let closing = Arc::new(AtomicBool::new(false));
        let lost: Arc<(AtomicBool, AtomicBool)> = Arc::default();

        // Transcribing takes longer than a line's pause; it runs beside.
        let (jobs, inbox) = crossbeam_channel::bounded::<Job>(32);
        let (tell_done, done) = crossbeam_channel::bounded::<()>(1);
        std::thread::spawn({
            let (dropped, transcribe, pending) = (dropped.clone(), transcribe.clone(), pending.clone());
            let (missed, lost) = (missed.clone(), lost.clone());
            move || {
                let mut whisper: Option<Option<Whisper>> = None;
                let mut restarts = 0;
                for job in inbox {
                    if dropped.load(Ordering::Relaxed) {
                        break;
                    }
                    if transcribe.load(Ordering::Relaxed) && whisper.is_none() {
                        let started = transcribe::available().then(Whisper::start);
                        lost.1.store(started.as_ref().is_some_and(Result::is_err), Ordering::Relaxed);
                        whisper = Some(started.and_then(|w| {
                            w.map_err(|err| eprintln!("[HyperGSR] no transcript: {err:#}")).ok()
                        }));
                    }
                    let Some((mut said, sound)) = job else { continue };
                    let whisper = whisper.as_mut().and_then(Option::as_mut).filter(|_| transcribe.load(Ordering::Relaxed));
                    let words = whisper.and_then(|w| match w.words(&sound, &hint()) {
                        // It crashed or hangs: the rest of the take needs it.
                        Err(err) if restarts < 3 && !dropped.load(Ordering::Relaxed) => {
                            restarts += 1;
                            eprintln!("[HyperGSR] starting the transcriber again: {err:#}");
                            w.restart().and_then(|()| w.words(&sound, &hint())).ok()
                        }
                        Err(_) => {
                            lost.1.store(true, Ordering::Relaxed);
                            None
                        }
                        words => words.ok(),
                    });
                    if let Some(words) = words {
                        // Sound without words: a cough, a chair.
                        if words.is_empty() {
                            pending.lock().0.pop_front();
                            continue;
                        }
                        said.text = transcribe::text_of(&words);
                        said.words = words;
                        for w in &mut said.words {
                            w.from = (said.from - ROOM + w.from).clamp(said.from, said.to);
                            w.to = (said.from - ROOM + w.to).clamp(said.from, said.to);
                        }
                    } else {
                        missed.store(true, Ordering::Relaxed);
                    }
                    on_said(said);
                    pending.lock().0.pop_front();
                }
                let _ = tell_done.send(());
            }
        });

        std::thread::spawn({
            let (dropped, voice, jobs, pending) = (dropped.clone(), voice.clone(), jobs.clone(), pending.clone());
            let (missed, closing, lost) = (missed.clone(), closing.clone(), lost.clone());
            move || {
                let mut ear = Ear::new();
                let mut bytes = [0u8; HOP * 2];
                let mut hop = [0i16; HOP];
                let hand_over = |line: (Said, Vec<i16>)| {
                    let from = line.0.from;
                    // Behind by a full queue, dropping a line beats piling up.
                    let mut pending = pending.lock();
                    if jobs.try_send(Some(line)).is_ok() {
                        pending.0.push_back(from);
                    } else {
                        missed.store(true, Ordering::Relaxed);
                    }
                };
                while !dropped.load(Ordering::Relaxed) && out.read_exact(&mut bytes).is_ok() {
                    for (s, b) in hop.iter_mut().zip(bytes.as_chunks::<2>().0) {
                        *s = i16::from_le_bytes(*b);
                    }
                    let phrase = ear.hear(&hop, monotonic_now());
                    *voice.lock() = ear.voice;
                    pending.lock().1 = ear.line_since();
                    if let Some(line) = phrase {
                        hand_over(line);
                    }
                }
                // Cut off in the middle of a line, or right after it.
                if let Some(line) = ear.finish().filter(|_| !dropped.load(Ordering::Relaxed)) {
                    hand_over(line);
                }
                pending.lock().1 = None;
                if !closing.load(Ordering::Relaxed) {
                    eprintln!("[HyperGSR] the sound to listen along to has ended");
                    missed.store(true, Ordering::Relaxed);
                    lost.0.store(true, Ordering::Relaxed);
                }
            }
        });
        Ok(Self { child: Mutex::new(child), dropped, voice, transcribe, jobs, pending, missed, closing, lost, done })
    }

    /// Whether lines come with their text from now on.
    pub fn transcribe(&self, on: bool) {
        if self.transcribe.swap(on, Ordering::Relaxed) != on && on {
            let _ = self.jobs.try_send(None);
        }
    }

    pub fn transcribes(&self) -> bool {
        self.transcribe.load(Ordering::Relaxed) && !self.lost.1.load(Ordering::Relaxed) && self.hears()
    }

    /// Whether the microphone still gives sound of any kind.
    pub fn hears(&self) -> bool {
        !self.lost.0.load(Ordering::Relaxed)
    }

    /// Whether words were wanted, and will not come.
    pub fn is_lost(&self) -> bool {
        self.transcribe.load(Ordering::Relaxed) && !self.transcribes()
    }

    pub fn voice(&self) -> Voice {
        *self.voice.lock()
    }

    /// When the first line began that has not been handed over yet.
    pub fn unheard(&self) -> Option<f64> {
        let pending = self.pending.lock();
        pending.0.front().copied().or(pending.1)
    }

    /// Stops listening and hands over the lines that are still being worked
    /// on, for up to `patience`. Returns whether every line since the start
    /// came with its text.
    pub fn finish(self, patience: Duration) -> bool {
        self.hang_up();
        let done = self.done.clone();
        let (closed, _) = crossbeam_channel::bounded(1);
        // The transcriber ends once nobody can send it work.
        let mut this = std::mem::ManuallyDrop::new(self);
        let _ = std::mem::replace(&mut this.jobs, closed);
        let all = done.recv_timeout(patience).is_ok() && !this.missed.load(Ordering::Relaxed);
        drop(std::mem::ManuallyDrop::into_inner(this));
        all
    }

    fn hang_up(&self) {
        self.closing.store(true, Ordering::Relaxed);
        let mut child = self.child.lock();
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Relaxed);
        self.hang_up();
    }
}

/// Sound kept before and after a line, so its first and last sounds are
/// whole.
const ROOM: f64 = 0.15;

/// Turns the stream of samples into phrases.
struct Ear {
    tracker: Tracker,
    /// Recent levels and peaks.
    levels: VecDeque<(f32, f32)>,
    limits: (f32, f32),
    /// Recent sound, and the index of its first sample.
    sound: VecDeque<i16>,
    first: usize,
    /// Speech collected for the phrase being said, in stream seconds.
    phrase: Option<speech::Span>,
    /// Speech up to here has been handed over.
    given: f64,
    /// Stream second zero on the monotonic clock.
    zero: f64,
    voice: Voice,
}

impl Ear {
    fn new() -> Self {
        Self {
            tracker: Tracker::default(),
            levels: VecDeque::with_capacity(MEMORY + 1),
            // Until the room and the voice are known.
            limits: (-42.0, -50.0),
            sound: VecDeque::new(),
            first: 0,
            phrase: None,
            given: 0.0,
            zero: f64::INFINITY,
            voice: Voice::default(),
        }
    }

    /// Takes the next 10 ms, which arrived at `now`; returns a phrase that
    /// is complete.
    fn hear(&mut self, hop: &[i16], now: f64) -> Option<(Said, Vec<i16>)> {
        let level = speech::rms_db(hop);
        let peak = hop.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0) as f32 / 32768.0;
        self.levels.push_back((level, 20.0 * peak.max(1e-5).log10()));
        if self.levels.len() > MEMORY {
            self.levels.pop_front();
        }
        self.sound.extend(hop);
        let t = self.tracker.now() + HOP as f64 / RATE as f64;
        // Sound arrives late, never early: the earliest arrival is nearest
        // to the truth. The slow drift lets it recover from a gap.
        self.zero = (now - t).min(self.zero + 2e-5);

        // Falls within half a second, so that a look now and then sees every word.
        self.voice.loud = ((level + 50.0) / 30.0).clamp(0.0, 1.0).max(self.voice.loud - 0.02);

        // The levels settle over seconds; five times a second is plenty.
        if self.levels.len().is_multiple_of(20) || self.levels.len() == MEMORY && (t * 5.0).fract() < 0.05 {
            self.measure();
        }
        let ended = self.tracker.push(level, self.limits);
        let speaking = self.tracker.speaking();
        self.voice.speaking = speaking;
        if let Some((a, b)) = ended {
            self.phrase = Some((self.phrase.map_or(a.max(self.given), |p| p.0), b));
        }
        if speaking {
            self.voice.quiet_sec = 0.0;
        } else {
            self.voice.quiet_sec = self.phrase.map_or(self.voice.quiet_sec + 0.01, |p| t - p.1);
        }

        let running = self.tracker.since().map(|a| (self.phrase.map_or(a.max(self.given), |p| p.0), t));
        let done = match (self.phrase, running) {
            (Some(p), None) if t - p.1 >= speech::PHRASE_GAP => Some(p),
            // Long without a pause: hand over what is there up to the last
            // gap between words, or the quietest moment.
            (last, Some(run)) if run.1 - run.0 >= LONGEST => Some(last.unwrap_or_else(|| (run.0, self.quietest(t)))),
            _ => None,
        };
        let phrase = done.map(|span| self.hand_over(span));
        // Nothing older than the phrase being said is needed.
        let keep_from = self.phrase.map(|p| p.0).or(running.map(|r| r.0)).unwrap_or(t) - 0.5;
        let drop = ((keep_from.max(0.0) * RATE as f64) as usize).saturating_sub(self.first).min(self.sound.len());
        self.sound.drain(..drop);
        self.first += drop;
        phrase
    }

    /// The quietest 50 ms in the three seconds before `t`: hardly ever in
    /// the middle of a word.
    fn quietest(&self, t: f64) -> f64 {
        let recent: Vec<f32> = self.levels.iter().rev().take(300).map(|l| l.0).collect();
        let quiet = recent.windows(5).enumerate().min_by(|a, b| {
            a.1.iter().sum::<f32>().total_cmp(&b.1.iter().sum::<f32>())
        });
        quiet.map_or(t, |(ago, _)| t - (ago as f64 + 2.5) * HOP as f64 / RATE as f64)
    }

    /// When the line being said began.
    fn line_since(&self) -> Option<f64> {
        let open = self.tracker.since().map(|s| s.max(self.given));
        self.phrase.map(|p| p.0).or(open).map(|t| self.zero + t)
    }

    /// What was being said when the sound ended.
    fn finish(&mut self) -> Option<(Said, Vec<i16>)> {
        let last = self.tracker.finish();
        let from = self.phrase.or(last)?.0.max(self.given);
        let to = last.or(self.phrase)?.1;
        (to > from).then(|| self.hand_over((from, to)))
    }

    fn hand_over(&mut self, (a, b): speech::Span) -> (Said, Vec<i16>) {
        self.phrase = None;
        self.given = b;
        // The line's own level: a short one hardly shows in 12 seconds.
        let ago = |t: f64| ((self.tracker.now() - t) * RATE as f64 / HOP as f64) as usize;
        let (older, newer) = (ago(a).min(self.levels.len()), ago(b).min(self.levels.len()));
        let line = self.levels.range(self.levels.len() - older..self.levels.len() - newer);
        let (levels, peaks): (Vec<f32>, Vec<f32>) = line.copied().unzip();
        let mut voice = self.voice;
        if !levels.is_empty() {
            voice.voice = speech::floor_and_voice(&levels).1;
            voice.peak = peaks.into_iter().fold(-100.0, f32::max);
        }
        let sound = self.sound_between(a - ROOM, b + ROOM);
        let said =
            Said { from: self.zero + a, to: self.zero + b, text: String::new(), words: Vec::new(), voice };
        (said, sound)
    }

    fn sound_between(&self, a: f64, b: f64) -> Vec<i16> {
        let at = |t: f64| ((t.max(0.0) * RATE as f64) as usize).saturating_sub(self.first).min(self.sound.len());
        self.sound.range(at(a)..at(b).max(at(a))).copied().collect()
    }

    fn measure(&mut self) {
        let levels: Vec<f32> = self.levels.iter().map(|l| l.0).collect();
        let (floor, voice) = speech::floor_and_voice(&levels);
        self.voice.floor = floor;
        self.voice.voice = voice;
        self.voice.peak = self.levels.iter().map(|l| l.1).fold(-100.0, f32::max);
        // Mostly silence keeps the limits speech was last found with.
        if voice - floor > 12.0 {
            if let Some(limits) = speech::thresholds(floor, voice) {
                self.limits = limits;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 10 ms of a tone or of near silence.
    fn hop(i: usize, loud: bool) -> [i16; HOP] {
        std::array::from_fn(|k| {
            let v = ((i * HOP + k) as f32 * 0.35).sin();
            (v * if loud { 4000.0 } else { 12.0 }) as i16
        })
    }

    fn hear(spoken: &[speech::Span], duration: f64) -> Vec<(Said, usize)> {
        let mut ear = Ear::new();
        (0..(duration * 100.0) as usize)
            .filter_map(|i| {
                let t = i as f64 / 100.0;
                let loud = spoken.iter().any(|(a, b)| t >= *a && t < *b);
                // The clock reads 500 at the stream's start; delivery jitters.
                let now = 500.0 + t + 0.01 + (i % 7) as f64 * 0.004;
                ear.hear(&hop(i, loud), now).map(|(said, sound)| (said, sound.len()))
            })
            .collect()
    }

    #[test]
    fn lines_are_handed_over_soon_after_they_end_with_their_sound() {
        let said = hear(&[(1.0, 3.0), (3.2, 4.0), (6.0, 7.5)], 9.0);
        assert_eq!(said.len(), 2, "{said:?}");
        // A short gap stays inside the line.
        assert!((said[0].0.from - 501.0).abs() < 0.05 && (said[0].0.to - 504.0).abs() < 0.05, "{said:?}");
        assert!((said[1].0.from - 506.0).abs() < 0.05 && (said[1].0.to - 507.5).abs() < 0.05, "{said:?}");
        // The sound of the line, with a little room around it.
        assert!((said[1].1 as f64 / RATE as f64 - 1.8).abs() < 0.05, "{}", said[1].1);
    }

    #[test]
    fn a_line_cut_off_by_stop_is_still_handed_over() {
        let mut ear = Ear::new();
        for i in 0..260 {
            assert!(ear.hear(&hop(i, (50..240).contains(&i)), 500.0 + i as f64 / 100.0).is_none());
        }
        let (said, sound) = ear.finish().expect("the line");
        assert!((said.to - said.from - 1.9).abs() < 0.05, "{said:?}");
        assert!(sound.len() > RATE * 19 / 10);
        assert!(ear.finish().is_none(), "only once");
        assert!(Ear::new().finish().is_none());
    }

    #[test]
    fn a_line_is_judged_by_its_own_level() {
        // Half a second of voice in ten seconds of quiet.
        let mut ear = Ear::new();
        let said = (0..1000).find_map(|i| ear.hear(&hop(i, (900..950).contains(&i)), 500.0 + i as f64 / 100.0));
        let said = said.or_else(|| ear.finish()).expect("the line").0;
        assert!((said.voice.voice + 21.3).abs() < 1.0, "{said:?}");
        assert_eq!(said.voice.problem(), None, "{said:?}");
        let v = |voice, floor, peak| Voice { voice, floor, peak, ..Voice::default() }.problem().map(|p| p.0);
        assert_eq!(v(-20.0, -60.0, 0.0), Some("too loud"));
        assert_eq!(v(-50.0, -70.0, -30.0), Some("too quiet"));
        assert_eq!(v(-30.0, -36.0, -20.0), Some("noisy"));
        assert!(Voice { peak: -90.0, ..Voice::default() }.is_silent());
    }

    #[test]
    fn someone_who_never_pauses_is_still_heard() {
        let said = hear(&[(0.5, 40.0)], 42.0);
        assert!(said.len() >= 3, "{said:?}");
        assert!(said.iter().all(|s| s.0.to - s.0.from <= LONGEST + 0.1), "{said:?}");
        // Every moment once.
        assert!(said.windows(2).all(|w| (w[1].0.from - w[0].0.to).abs() < 0.02) && said.len() <= 4, "{said:?}");
        // Taken apart between two words, not in the middle of one.
        let said = hear(&[(0.5, 12.9), (12.96, 25.0)], 27.0);
        assert!((said[0].0.to - 512.93).abs() < 0.03 && said.len() == 2, "{said:?}");
    }
}
