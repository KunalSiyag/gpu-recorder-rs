//! Finds where someone is speaking, which is what cutting pauses, dropping a
//! fumbled line, and following a take live are all based on.
//!
//! Speech starts above one level and ends below a lower one, both set from
//! the recording's own noise and voice, so quiet word endings survive.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::Path;
use std::process::Stdio;

/// Sample rate the voice is analyzed (and transcribed) at.
pub const RATE: usize = 16_000;
/// Samples per level reading: 10 ms.
pub const HOP: usize = RATE / 100;
const HOP_SEC: f64 = HOP as f64 / RATE as f64;

/// A stretch of time, `(from, to)` in seconds.
pub type Span = (f64, f64);

/// Speech closer together than this is one phrase: a line as it was said.
pub const PHRASE_GAP: f64 = 0.45;

/// Room left around speech when something next to it is cut: a word fades
/// out more slowly than it starts.
const LEAD: f64 = 0.12;
const TAIL: f64 = 0.20;

/// How much of the pauses stays in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Pace {
    /// Leave pauses as they are.
    #[default]
    Off,
    /// Shorten long pauses to a breath.
    Natural,
    /// Hardly any gaps, for short videos.
    Tight,
}

impl Pace {
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Some(Self::Off),
            "natural" => Some(Self::Natural),
            "tight" => Some(Self::Tight),
            _ => None,
        }
    }

    /// Pauses longer than the first are cut down to the second, in seconds.
    fn limits(self) -> Option<(f64, f64)> {
        match self {
            Self::Off => None,
            Self::Natural => Some((0.80, 0.50)),
            Self::Tight => Some((0.42, 0.32)),
        }
    }
}

/// RMS level of 16-bit samples in dBFS, -100 for silence.
pub fn rms_db(samples: &[i16]) -> f32 {
    let sum: f64 = samples.iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum();
    (10.0 * (sum / samples.len().max(1) as f64).max(1e-10).log10()) as f32
}

/// The noise and voice levels in `levels`: the quiet tenth and the loud
/// tenth.
pub fn floor_and_voice(levels: &[f32]) -> (f32, f32) {
    if levels.is_empty() {
        return (-100.0, -100.0);
    }
    let mut sorted = levels.to_vec();
    sorted.sort_by(f32::total_cmp);
    (sorted[sorted.len() / 10], sorted[sorted.len() * 9 / 10])
}

/// The levels speech starts above and ends below, or `None` when nothing
/// stands out from the noise.
pub fn thresholds(floor: f32, voice: f32) -> Option<(f32, f32)> {
    let range = voice - floor;
    if voice < -65.0 || range < 6.0 {
        return None;
    }
    // Noise reduction and muted pauses push the floor far down; speech is
    // never that much quieter than itself.
    let on = (floor + 0.35 * range).max(voice - 26.0);
    let off = (floor + 0.20 * range).max(voice - 34.0);
    Some((on, off))
}

/// Follows speech through a stream of 10 ms levels.
#[derive(Default)]
pub struct Tracker {
    index: usize,
    /// Consecutive readings that argue for changing state.
    run: usize,
    /// Start of the speech being heard.
    open: Option<usize>,
    /// Readings of it above the starting level.
    strong: usize,
}

/// Readings above the starting level before speech begins (30 ms), and below
/// the ending level before it is over (150 ms).
const START_RUN: usize = 3;
const END_RUN: usize = 15;
/// Shorter sounds are clicks and taps, not words (90 ms).
const MIN_STRONG: usize = 9;
/// Quiet for this long is enough of a gap to cut in (80 ms).
const MOMENT: usize = 8;

impl Tracker {
    pub fn speaking(&self) -> bool {
        self.open.is_some() && self.strong >= MIN_STRONG
    }

    /// Start of the speech being heard, in seconds since the first reading.
    pub fn since(&self) -> Option<f64> {
        self.open.filter(|_| self.speaking()).map(|i| i as f64 * HOP_SEC)
    }

    /// Seconds read so far.
    pub fn now(&self) -> f64 {
        self.index as f64 * HOP_SEC
    }

    /// Takes the next reading; returns speech that has just ended.
    pub fn push(&mut self, level: f32, (on, off): (f32, f32)) -> Option<Span> {
        let i = self.index;
        self.index += 1;
        let Some(start) = self.open else {
            self.run = if level >= on { self.run + 1 } else { 0 };
            if self.run >= START_RUN {
                self.open = Some(i + 1 - self.run);
                self.strong = self.run;
                self.run = 0;
            }
            return None;
        };
        self.strong += usize::from(level >= on);
        self.run = if level < off { self.run + 1 } else { 0 };
        (self.run >= END_RUN).then(|| self.close(start, i + 1 - self.run)).flatten()
    }

    fn close(&mut self, start: usize, end: usize) -> Option<Span> {
        let spoken = self.strong >= MIN_STRONG;
        (self.open, self.run, self.strong) = (None, 0, 0);
        spoken.then_some((start as f64 * HOP_SEC, end as f64 * HOP_SEC))
    }

    /// Ends whatever is still being heard.
    pub fn finish(&mut self) -> Option<Span> {
        let start = self.open?;
        self.close(start, self.index - self.run)
    }
}

/// Speech in a whole recording's levels.
pub fn segments(levels: &[f32]) -> Vec<Span> {
    let (floor, voice) = floor_and_voice(levels);
    // In a take that is mostly pauses the loud tenth is no voice yet.
    let peak = floor_and_voice(&levels.iter().copied().filter(|&l| l > floor + 6.0).collect::<Vec<_>>()).1;
    let Some(limits) = thresholds(floor, voice.max(peak)) else {
        return Vec::new();
    };
    let mut tracker = Tracker::default();
    let mut found: Vec<Span> = levels.iter().filter_map(|&l| tracker.push(l, limits)).collect();
    found.extend(tracker.finish());
    found.into_iter().flat_map(|s| pieces(levels, s, limits)).collect()
}

/// Splits speech where it stops for only a moment: too short to be a pause,
/// long enough for a clean cut. Each piece is more than a click.
fn pieces(levels: &[f32], (from, to): Span, (on, off): (f32, f32)) -> Vec<Span> {
    let index = |t: f64| (t / HOP_SEC).round() as usize;
    let end = index(to).min(levels.len());
    let strong = |a: usize, b: usize| levels[a..b].iter().filter(|&&l| l >= on).count() >= MIN_STRONG;
    let mut out = Vec::new();
    let (mut start, mut quiet) = (index(from), 0);
    for (i, &level) in levels.iter().enumerate().take(end).skip(index(from)) {
        if level < off {
            quiet += 1;
            continue;
        }
        if quiet >= MOMENT && strong(start, i - quiet) && strong(i, end) {
            out.push((start as f64 * HOP_SEC, (i - quiet) as f64 * HOP_SEC));
            start = i;
        }
        quiet = 0;
    }
    out.push((start as f64 * HOP_SEC, to));
    out
}

/// Speech joined into phrases.
pub fn phrases(speech: &[Span]) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    for &(a, b) in speech {
        match out.last_mut() {
            Some(last) if a - last.1 < PHRASE_GAP => last.1 = b,
            _ => out.push((a, b)),
        }
    }
    out
}

/// Reads `file`'s sound as mono 16-bit samples at [`RATE`], timed like the
/// file: sound that starts late is preceded by silence. `each` says whether
/// to go on.
fn decode(file: &Path, mut each: impl FnMut(&[i16]) -> bool) -> Result<()> {
    let mut child = crate::ffmpeg::command()
        .args(["-loglevel", "error", "-i"])
        .arg(file)
        .args(["-map", "0:a:0", "-af", "aresample=async=1:first_pts=0,highpass=f=90"])
        .args(["-ac", "1", "-ar", &RATE.to_string(), "-f", "s16le", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot run ffmpeg")?;
    let mut out = child.stdout.take().context("ffmpeg has no output")?;
    let mut bytes = vec![0u8; HOP * 2 * 100];
    let mut samples = Vec::with_capacity(bytes.len() / 2);
    loop {
        // Whole blocks only, so a level never spans two reads.
        let mut n = 0;
        while n < bytes.len() {
            match out.read(&mut bytes[n..]) {
                Ok(0) | Err(_) => break,
                Ok(got) => n += got,
            }
        }
        if n == 0 {
            break;
        }
        samples.clear();
        samples.extend(bytes[..n].as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)));
        if !each(&samples) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(());
        }
    }
    if !child.wait().is_ok_and(|s| s.success()) {
        bail!("cannot read the sound of {}", file.display());
    }
    Ok(())
}

/// Level of every 10 ms of `file`'s sound.
pub fn levels(file: &Path) -> Result<Vec<f32>> {
    let mut all = Vec::new();
    levels_as_read(file, |levels| {
        all.extend_from_slice(levels);
        true
    })?;
    Ok(all)
}

/// The same, handed over a second at a time while the file is read, for as
/// long as `each` wants more.
pub fn levels_as_read(file: &Path, mut each: impl FnMut(&[f32]) -> bool) -> Result<()> {
    decode(file, |samples| each(&samples.chunks(HOP).map(rms_db).collect::<Vec<_>>()))
}

/// `file`'s whole sound, for transcribing it.
pub fn samples(file: &Path) -> Result<Vec<i16>> {
    let mut all = Vec::new();
    decode(file, |samples| {
        all.extend_from_slice(samples);
        true
    })?;
    Ok(all)
}

/// The cuts that bring the pauses of a `duration`-second take down to
/// `pace`, the wait before the first word and after the last one included.
pub fn pause_cuts(speech: &[Span], duration: f64, pace: Pace) -> Vec<Span> {
    let (Some((longest, keep)), Some(first), Some(last)) = (pace.limits(), speech.first(), speech.last()) else {
        return Vec::new();
    };
    // What stays of a pause is split so that words fade out undisturbed.
    let (tail, lead) = (keep * TAIL / (TAIL + LEAD), keep * LEAD / (TAIL + LEAD));
    let mut cuts = vec![(0.0, first.0 - lead.max(0.25))];
    cuts.extend(
        speech
            .windows(2)
            .map(|w| (w[0].1, w[1].0))
            .filter(|(a, b)| b - a > longest)
            .map(|(a, b)| (a + tail, b - lead)),
    );
    cuts.push((last.1 + tail.max(0.5), duration));
    cuts.retain(|(a, b)| b - a > 0.08);
    cuts
}

/// A line to drop because it was said again.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Retake {
    /// When the retake was called.
    pub at: f64,
    /// When the bad line began, if known better than from the pauses.
    pub from: Option<f64>,
}

/// The nearest beginning of speech to `at`. A time from a transcript is off
/// by a few tenths; farther away there is no saying where to cut.
fn start_near(speech: &[Span], at: f64) -> Option<f64> {
    let starts = speech.iter().map(|s| s.0);
    starts.min_by(|a, b| (a - at).abs().total_cmp(&(b - at).abs())).filter(|s| (s - at).abs() < 0.6)
}

/// The cut that drops the speech from the one starting at `bad` up to the
/// one starting at `good`, or up to second `end` without one.
fn drop_speech(speech: &[Span], bad: f64, good: Option<f64>, end: f64) -> Option<Span> {
    let before = speech.iter().rfind(|s| s.1 <= bad);
    // A short gap has no room for all of it: what is dropped stays silent.
    let from = before.map_or(0.0, |s| s.1 + TAIL.min((bad - s.1) * 0.6));
    let to = match good {
        Some(good) => {
            let gap = speech.iter().rfind(|s| s.1 <= good).map_or(good, |s| good - s.1);
            // The breath before the good take stays.
            good - (LEAD + if before.is_some() { 0.10 } else { 0.0 }).min(gap * 0.6)
        }
        None => end,
    };
    (to - from > 0.05).then_some((from, to))
}

/// The cuts for stretches whose words are said better elsewhere, each from
/// about where it begins to about where it ends, or where the next words
/// begin. They are made in the gaps nearest to that.
pub fn repeat_cuts(speech: &[Span], repeats: &[Span]) -> Vec<Span> {
    let Some(last) = speech.last() else { return Vec::new() };
    // The speech that begins after the gap at `at`: `None` when there is no
    // gap near, `Some(None)` after the last word.
    let after = |at: f64| {
        let starts = speech.iter().map(|s| Some(s.0)).chain([None]);
        let ends = [f64::NEG_INFINITY].into_iter().chain(speech.iter().map(|s| s.1));
        let away = |(end, start): &(f64, Option<f64>)| (end - at).max(at - start.unwrap_or(f64::INFINITY)).max(0.0);
        let gap = ends.zip(starts).min_by(|a, b| away(a).total_cmp(&away(b)))?;
        (away(&gap) < 0.6).then_some(gap.1)
    };
    let cut = |&(from, to): &Span| {
        let bad = after(from)??;
        let good = after(to)?;
        if good.is_some_and(|good| good <= bad) {
            return None;
        }
        drop_speech(speech, bad, good, last.1)
    };
    repeats.iter().filter_map(cut).collect()
}

/// The cuts that drop each retaken line: from the end of the speech before
/// it to just before the next words, so the good take follows on directly.
/// Without any such words the line is all there is, and stays.
pub fn retake_cuts(speech: &[Span], retakes: &[Retake]) -> Vec<Span> {
    let phrases = phrases(speech);
    let mut cuts: Vec<Span> = Vec::new();
    for r in retakes {
        // The next line begins at or after the call. Speech still running
        // when it is called (saying "retake", say) belongs to the bad line.
        let Some(next) = phrases.iter().find(|p| p.0 >= r.at - 0.15) else { continue };
        let bad = |p: &&Span| p.0 < r.at - 0.15;
        let last_bad = phrases.iter().rfind(bad);
        let known = r.from.and_then(|from| start_near(speech, from)).filter(|s| *s < r.at - 0.15);
        let Some(first_bad) = known.or(last_bad.map(|p| p.0)) else { continue };
        let end = last_bad.map_or(r.at, |p| p.1.max(r.at));
        cuts.extend(drop_speech(speech, first_bad, Some(next.0), end));
    }
    cuts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Levels of a take: noise at -62 dB, and speech with soft endings.
    fn take(speech: &[Span], duration: f64) -> Vec<f32> {
        (0..(duration / HOP_SEC) as usize)
            .map(|i| {
                let t = i as f64 * HOP_SEC;
                let wobble = ((i * 7919) % 13) as f32 / 4.0;
                match speech.iter().find(|(a, b)| t >= *a && t < *b) {
                    // The last 80 ms fade like an "s" or a "t".
                    Some((_, b)) if b - t < 0.08 => -46.0 - wobble,
                    Some(_) => -27.0 - wobble,
                    None => -62.0 - wobble,
                }
            })
            .collect()
    }

    fn close(found: &[Span], expected: &[Span]) {
        assert_eq!(found.len(), expected.len(), "{found:?} vs {expected:?}");
        for (f, e) in found.iter().zip(expected) {
            assert!((f.0 - e.0).abs() < 0.03 && (f.1 - e.1).abs() < 0.03, "{f:?} vs {e:?}");
        }
    }

    #[test]
    fn speech_is_found_with_its_soft_endings() {
        let truth = [(1.5, 4.5), (6.1, 9.9), (12.3, 14.4)];
        close(&segments(&take(&truth, 16.0)), &truth);
        // Noise alone, and digital silence, are not speech.
        assert!(segments(&take(&[], 5.0)).is_empty());
        assert!(segments(&vec![-100.0; 500]).is_empty());
        assert!(segments(&[]).is_empty());
    }

    #[test]
    fn a_click_is_not_a_word() {
        let mut levels = take(&[(1.0, 3.0), (6.0, 8.0)], 9.0);
        for l in &mut levels[450..455] {
            *l = -18.0;
        }
        close(&segments(&levels), &[(1.0, 3.0), (6.0, 8.0)]);
    }

    #[test]
    fn a_take_that_is_mostly_waiting_still_has_its_words() {
        close(&segments(&take(&[(30.0, 32.0)], 60.0)), &[(30.0, 32.0)]);
    }

    #[test]
    fn pauses_shrink_to_a_breath_and_short_ones_stay() {
        let speech = [(2.0, 4.0), (4.3, 6.0), (9.0, 11.0)];
        let cuts = pause_cuts(&speech, 15.0, Pace::Natural);
        // The start, the 3 s pause, and the end; not the 0.3 s one.
        assert_eq!(cuts.len(), 3);
        assert!((cuts[0].0, cuts[0].1) == (0.0, 1.75), "{cuts:?}");
        let left = 3.0 - (cuts[1].1 - cuts[1].0);
        assert!((left - 0.5).abs() < 1e-9, "{left}");
        // No cut touches a word.
        for (a, b) in &cuts {
            assert!(speech.iter().all(|s| *b <= s.0 || *a >= s.1), "{a}..{b}");
        }
        assert!(pause_cuts(&speech, 15.0, Pace::Off).is_empty());
        assert!(pause_cuts(&[], 15.0, Pace::Tight).is_empty());
    }

    #[test]
    fn a_retake_drops_the_line_before_it() {
        // Line, fumbled line (retake called 0.4 s later), good line.
        let speech = [(1.0, 3.0), (4.0, 5.5), (7.0, 9.0), (9.3, 11.0)];
        let cuts = retake_cuts(&speech, &[Retake { at: 5.9, from: None }]);
        assert_eq!(cuts.len(), 1);
        let (a, b) = cuts[0];
        assert!((3.0..4.0).contains(&a) && (5.5..7.0).contains(&b), "{cuts:?}");
        // Called while still talking: the running phrase goes too.
        let (_, b) = retake_cuts(&speech, &[Retake { at: 5.2, from: None }])[0];
        assert!((5.5..7.0).contains(&b));
        // The very first line, and a line begun two phrases ago.
        assert_eq!(retake_cuts(&speech, &[Retake { at: 3.4, from: None }])[0].0, 0.0);
        let (a, b) = retake_cuts(&speech, &[Retake { at: 5.9, from: Some(1.1) }])[0];
        assert!(a == 0.0 && (5.5..7.0).contains(&b));
        // Nothing said yet, nothing to drop.
        assert!(retake_cuts(&speech, &[Retake { at: 0.5, from: None }]).is_empty());
    }

    #[test]
    fn a_repeat_is_cut_at_the_gaps_nearest_to_it() {
        // Two lines in one breath with a short gap at 3.0, then the second
        // one again at 6.0. The transcript is a little off.
        let speech = [(1.0, 2.8), (3.0, 4.6), (6.0, 7.6)];
        let cuts = repeat_cuts(&speech, &[(3.25, 5.8)]);
        assert_eq!(cuts.len(), 1);
        assert!(cuts[0].0 > 2.8 && cuts[0].0 <= 3.0 && cuts[0].1 > 5.6 && cuts[0].1 < 5.9, "{cuts:?}");
        // Without a gap near it there is no clean cut: both stay.
        assert!(repeat_cuts(&[(1.0, 4.6), (6.0, 7.6)], &[(3.2, 6.0)]).is_empty());
        // A last attempt that is not wanted goes to its end.
        assert_eq!(repeat_cuts(&speech, &[(6.0, f64::INFINITY)])[0].1, 7.6);
        assert_eq!(repeat_cuts(&speech, &[(6.0, 7.6)])[0].1, 7.6);
        // One in the middle ends where it ends, wherever the next begins.
        let speech = [(1.0, 2.0), (4.0, 5.0), (9.0, 10.0)];
        let cut = repeat_cuts(&speech, &[(4.0, 5.0)])[0];
        assert!(cut.0 > 2.0 && cut.0 < 4.0 && cut.1 > 5.0 && cut.1 < 9.0, "{cut:?}");
        assert!(repeat_cuts(&speech, &[(4.0, 4.1)]).is_empty(), "too little to be sure");
    }

    #[test]
    fn a_cut_in_a_short_gap_leaves_nothing_of_the_fumble() {
        // "Last week I... Last week I shipped search", 0.16 s apart, right
        // after another line.
        let speech = [(1.0, 2.84), (3.0, 3.6), (3.76, 5.4)];
        let cut = repeat_cuts(&speech, &[(3.0, 3.76)])[0];
        assert!(cut.0 > 2.84 && cut.0 <= 3.0 && cut.1 >= 3.6 && cut.1 < 3.76, "{cut:?}");
    }

    #[test]
    fn a_retake_that_nothing_follows_drops_nothing() {
        let speech = [(1.0, 3.0), (4.0, 5.5)];
        assert!(retake_cuts(&speech, &[Retake { at: 6.0, from: None }]).is_empty());
    }

    /// `HYPERGSR_SPEECH_TEST=<wav>` with a `truth.json` of spoken spans next
    /// to it.
    #[test]
    #[ignore = "needs a recording of speech; set HYPERGSR_SPEECH_TEST"]
    fn finds_real_speech() {
        let file = std::path::PathBuf::from(std::env::var("HYPERGSR_SPEECH_TEST").unwrap());
        let truth: Vec<Span> =
            serde_json::from_str(&std::fs::read_to_string(file.with_file_name("truth.json")).unwrap()).unwrap();
        let found = segments(&levels(&file).unwrap());
        println!("speech  {found:.2?}\nphrases {:.2?}\ntruth   {truth:.2?}", phrases(&found));
        for (a, b) in truth {
            let covered = found.iter().any(|f| f.0 <= a + 0.06) && found.iter().any(|f| (f.1 - b).abs() < 0.12);
            assert!(covered, "{a}..{b}");
        }
    }
}
