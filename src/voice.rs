//! Voice levelling: brings a recording's sound to the loudness video sites
//! play at, so a quiet microphone does not make a quiet video.
//!
//! The sound is measured first (EBU R128) and then gets one fixed gain, a
//! gentle compressor, and a limiter. Unlike a one-pass normalizer, nothing
//! rides the volume while you pause for breath: a pause gets no more gain
//! than the sound as a whole, so the room does not swell up in it.

use std::collections::VecDeque;
use std::sync::Arc;

/// Integrated loudness of the finished sound.
const TARGET_LUFS: f32 = -14.0;
/// Quieter than this is an empty room or a muted microphone; amplifying it
/// would only bring up hiss.
const SILENCE_LUFS: f32 = -55.0;
const MAX_GAIN_DB: f32 = 40.0;
/// The compressor takes 3 dB out of 5 above this level, bending in and out
/// over `KNEE_DB`. Levels are relative to the loudness of the whole.
const THRESHOLD_DB: f32 = -1.0;
const RATIO: f32 = 2.5;
const KNEE_DB: f32 = 12.0;
/// How fast it lets go after a loud syllable.
const RELEASE_SEC: f32 = 0.16;
/// Nobody is speaking while it is quieter than the first of these, or, in a
/// noisy room, than the second.
const PAUSE_DB: (f32, f32) = (-20.0, -8.0);
/// Highest peak of the finished sound, also between samples: -1.5 dB, which
/// leaves room for what lossy audio codecs add.
const CEILING: f32 = 0.84;

/// The sound is measured, and its gain set, in steps this short.
const STEPS_PER_SEC: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    pub rate: usize,
    pub channels: usize,
}

impl Format {
    fn step(self) -> usize {
        (self.rate / STEPS_PER_SEC).max(1)
    }
}

/// A second-order filter, `b` over `a`.
#[derive(Clone, Copy)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    z: [f64; 2],
}

impl Biquad {
    #[inline(always)]
    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

/// How much louder or quieter the ear hears each frequency (BS.1770), for
/// any sample rate.
fn ear(rate: usize) -> [Biquad; 2] {
    let k = |f0: f64| (std::f64::consts::PI * f0 / rate as f64).tan();
    let (head, q) = (k(1681.974450955533), 0.7071752369554196);
    let high = 10f64.powf(3.999843853973347 / 20.0);
    let band = high.powf(0.4996667741545416);
    let a0 = 1.0 + head / q + head * head;
    let shelf = Biquad {
        b: [
            (high + band * head / q + head * head) / a0,
            2.0 * (head * head - high) / a0,
            (high - band * head / q + head * head) / a0,
        ],
        a: [2.0 * (head * head - 1.0) / a0, (1.0 - head / q + head * head) / a0],
        z: [0.0; 2],
    };
    let (low, q) = (k(38.13547087602444), 0.5003270373238773);
    let a0 = 1.0 + low / q + low * low;
    let rumble = Biquad {
        b: [1.0, -2.0, 1.0],
        a: [2.0 * (low * low - 1.0) / a0, (1.0 - low / q + low * low) / a0],
        z: [0.0; 2],
    };
    [shelf, rumble]
}

/// Measures how loud the sound is, step by step.
pub struct Meter {
    format: Format,
    ears: Vec<[Biquad; 2]>,
    /// Heard energy of each whole step.
    steps: Vec<f32>,
    sum: f64,
    filled: usize,
}

impl Meter {
    pub fn new(format: Format) -> Self {
        Self { format, ears: vec![ear(format.rate); format.channels], steps: Vec::new(), sum: 0.0, filled: 0 }
    }

    /// Takes the next interleaved samples.
    pub fn push(&mut self, samples: &[f32]) {
        let step = self.format.step();
        for frame in samples.chunks_exact(self.format.channels) {
            for (&s, ear) in frame.iter().zip(&mut self.ears) {
                let shelved = ear[0].run(f64::from(s));
                let heard = ear[1].run(shelved);
                self.sum += heard * heard;
            }
            self.filled += 1;
            if self.filled == step {
                self.steps.push((self.sum / step as f64) as f32);
                (self.sum, self.filled) = (0.0, 0);
            }
        }
    }

    /// What levels the sound measured so far. `None` when there is nothing
    /// to level.
    pub fn leveler(&self) -> Option<Leveler> {
        let gains = gains(&self.steps)?.into();
        let steps_per_sec = self.format.rate as f64 / self.format.step() as f64;
        Some(Leveler::new(gains, steps_per_sec, self.format, 1.0))
    }
}

fn db(energy: f32) -> f32 {
    10.0 * energy.max(1e-12).log10() - 0.691
}

/// Integrated loudness (BS.1770) of `steps` in LUFS: the mean of what is
/// left after dropping silence, and then what is far below the rest.
fn loudness(steps: &[f32]) -> Option<f32> {
    // Blocks of 400 ms, one every 100 ms.
    let block = (STEPS_PER_SEC * 2 / 5).min(steps.len());
    if block == 0 {
        return None;
    }
    let blocks: Vec<f32> = (0..=steps.len() - block)
        .step_by(STEPS_PER_SEC / 10)
        .map(|i| steps[i..i + block].iter().sum::<f32>() / block as f32)
        .collect();
    let mean_above = |gate: f32| {
        let (sum, n) = blocks.iter().filter(|&&e| db(e) > gate).fold((0.0f64, 0), |(s, n), &e| (s + f64::from(e), n + 1));
        (n > 0).then(|| db((sum / n as f64) as f32))
    };
    mean_above(mean_above(-70.0)? - 10.0)
}

/// Mean over `reach` neighbours on both sides.
fn smooth(values: &[f32], reach: usize) -> Vec<f32> {
    let mut sums = vec![0.0f64];
    sums.extend(values.iter().scan(0.0, |sum, &v| {
        *sum += f64::from(v);
        Some(*sum)
    }));
    (0..values.len())
        .map(|i| {
            let (from, to) = (i.saturating_sub(reach), (i + reach + 1).min(values.len()));
            ((sums[to] - sums[from]) / (to - from) as f64) as f32
        })
        .collect()
}

/// The factor that levels each step, or `None` for silence.
fn gains(steps: &[f32]) -> Option<Vec<f32>> {
    let raw = loudness(steps).filter(|&l| l > SILENCE_LUFS)?;
    let levels: Vec<f32> = smooth(steps, 4).iter().map(|&e| db(e) - raw).collect();
    // The compressor sees loud syllables coming and lets go of them slowly.
    let decay = (-1.0 / (RELEASE_SEC * STEPS_PER_SEC as f32)).exp();
    let mut held = 0.0f32;
    let compressed: Vec<f32> = (0..levels.len())
        .map(|i| {
            let coming = levels[i..(i + 3).min(levels.len())].iter().fold(f32::MIN, |a, &b| a.max(b));
            held = (held * decay).max(10f32.powf(coming / 10.0));
            let over = 10.0 * held.max(1e-9).log10() - THRESHOLD_DB;
            let over = match over {
                o if o <= -KNEE_DB / 2.0 => 0.0,
                o if o >= KNEE_DB / 2.0 => o,
                o => (o + KNEE_DB / 2.0).powi(2) / (2.0 * KNEE_DB),
            };
            -over * (1.0 - 1.0 / RATIO)
        })
        .collect();
    let with = |gains: &[f32]| -> Vec<f32> { steps.iter().zip(gains).map(|(&e, &g)| e * 10f32.powf(g / 10.0)).collect() };
    let sum = |energy: &[f32]| energy.iter().map(|&e| f64::from(e)).sum::<f64>();
    // The compressor lets go in a pause, which would lift the noise of the
    // room. It gets what the sound gets as a whole, so it stays as far below
    // the speech as it was.
    let whole = (10.0 * (sum(&with(&compressed)) / sum(steps)).log10()) as f32;
    // The quietest tenth tells how loud the room is.
    let mut sorted = levels.clone();
    sorted.sort_unstable_by(f32::total_cmp);
    let pause = (sorted[sorted.len() / 10] + 6.0).clamp(PAUSE_DB.0, PAUSE_DB.1);
    let wanted: Vec<f32> =
        compressed.iter().zip(&levels).map(|(&g, &l)| if l > pause { g } else { g.min(whole) }).collect();
    let shaped = smooth(&smooth(&wanted, 4), 4);
    // How much the compressor took depends on the voice, so measure again.
    let rest = (TARGET_LUFS - loudness(&with(&shaped))?).clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
    Some(shaped.iter().map(|&g| 10f32.powf((g + rest) / 20.0)).collect())
}

/// Levels a sound that was measured before, piece by piece.
pub struct Leveler {
    channels: usize,
    /// Factor in the middle of each step.
    gains: Arc<[f32]>,
    steps_per_sec: f64,
    /// Where in the measured sound the next sample frame is, and how much
    /// further each one goes, in steps.
    at: f64,
    stride: f64,
    limiter: Limiter,
}

impl Leveler {
    fn new(gains: Arc<[f32]>, steps_per_sec: f64, format: Format, speed: f64) -> Self {
        let stride = steps_per_sec * speed / format.rate as f64;
        Self { channels: format.channels, gains, steps_per_sec, at: 0.0, stride, limiter: Limiter::new(format) }
    }

    /// Does the same to what is played of the sound: in another `format`, and
    /// at `speed` times its own.
    pub fn played(&self, format: Format, speed: f64) -> Self {
        Self::new(self.gains.clone(), self.steps_per_sec, format, speed)
    }

    /// What comes next is from second `sec` of the measured sound on.
    pub fn jump(&mut self, sec: f64) {
        self.at = sec * self.steps_per_sec;
    }

    /// How many sample frames later than it takes them it gives them back.
    pub fn delay(&self) -> usize {
        self.limiter.ahead + REACH
    }

    /// Levels the next interleaved samples. They are appended to `out` a few
    /// milliseconds late, because the limiter looks ahead.
    pub fn push(&mut self, samples: &[f32], out: &mut Vec<f32>) {
        let last = self.gains.len() - 1;
        for frame in samples.chunks_exact(self.channels) {
            let from_middle = (self.at - 0.5).max(0.0);
            let (i, part) = (from_middle as usize, from_middle.fract() as f32);
            let (a, b) = (self.gains[i.min(last)], self.gains[(i + 1).min(last)]);
            self.limiter.push(frame, a + (b - a) * part, out);
            self.at += self.stride;
        }
    }

    /// Appends the samples that are still on their way.
    pub fn finish(mut self, out: &mut Vec<f32>) {
        let silence = vec![0.0; self.channels];
        for _ in 0..self.delay() {
            self.limiter.push(&silence, 0.0, out);
        }
    }
}

/// Samples on each side that tell where the curve goes between two.
const REACH: usize = 6;

/// Keeps peaks below [`CEILING`]. It turns the sound down smoothly before
/// each one and back up after it.
struct Limiter {
    channels: usize,
    /// How far it looks ahead, in frames.
    ahead: usize,
    release: f32,
    /// Weights for the points a quarter, a half, and three quarters of the
    /// way between two samples.
    between: [[f32; 2 * REACH]; 3],
    /// Frames not written yet, oldest first.
    samples: VecDeque<f32>,
    /// Frames since the last one that comes near the ceiling.
    quiet: usize,
    /// Frames taken.
    taken: usize,
    /// Smallest factors needed within reach: (frame, factor), increasing.
    needed: VecDeque<(usize, f32)>,
    factor: f32,
    /// The factors of the last `ahead` frames written, and their sum.
    recent: VecDeque<f32>,
    sum: f64,
}

impl Limiter {
    fn new(Format { rate, channels }: Format) -> Self {
        let between = std::array::from_fn(|k| {
            let at = (REACH - 1) as f32 + (k + 1) as f32 / 4.0;
            let weights: [f32; 2 * REACH] = std::array::from_fn(|j| {
                let x = (j as f32 - at) * std::f32::consts::PI;
                x.sin() / x * (x / (2.0 * REACH as f32)).cos().powi(2)
            });
            let total: f32 = weights.iter().sum();
            weights.map(|w| w / total)
        });
        Self {
            channels,
            ahead: rate / 250,
            release: 1.0 - (-1.0 / (0.06 * rate as f32)).exp(),
            between,
            samples: VecDeque::new(),
            quiet: 0,
            taken: 0,
            needed: VecDeque::new(),
            factor: 1.0,
            recent: VecDeque::new(),
            sum: 0.0,
        }
    }

    /// Highest peak from frame `i` of `samples` up to the next one.
    fn peak(&self, i: usize) -> f32 {
        let mut peak = 0.0f32;
        for c in 0..self.channels {
            let near: [f32; 2 * REACH] =
                std::array::from_fn(|j| (i + j + 1).checked_sub(REACH).map_or(0.0, |k| self.samples[k * self.channels + c]));
            peak = peak.max(near[REACH - 1].abs());
            for weights in &self.between {
                peak = peak.max(near.iter().zip(weights).map(|(s, w)| s * w).sum::<f32>().abs());
            }
        }
        peak
    }

    /// Takes one frame, made louder by `gain`, and writes the one `ahead +
    /// REACH` frames before it.
    fn push(&mut self, frame: &[f32], gain: f32, out: &mut Vec<f32>) {
        let mut loud = false;
        for &s in frame {
            let s = s * gain;
            loud |= s.abs() > CEILING / 2.0;
            self.samples.push_back(s);
        }
        self.quiet = if loud { 0 } else { self.quiet + 1 };
        self.taken += 1;
        let Some(seen) = self.taken.checked_sub(REACH + 1) else { return };
        let peak = if self.quiet < 2 * REACH { self.peak(self.samples.len() / self.channels - 1 - REACH) } else { 0.0 };
        let need = (CEILING / peak.max(1e-9)).min(1.0);
        while self.needed.back().is_some_and(|n| n.1 >= need) {
            self.needed.pop_back();
        }
        self.needed.push_back((seen, need));
        let Some(due) = seen.checked_sub(self.ahead) else { return };
        while self.needed.front().is_some_and(|n| n.0 < due) {
            self.needed.pop_front();
        }
        let least = self.needed.front().map_or(1.0, |n| n.1);
        self.factor = least.min(self.factor + (1.0 - self.factor) * self.release);
        // The mean of factors that all allow for a peak allows for it too.
        self.recent.push_back(self.factor);
        self.sum += f64::from(self.factor);
        if self.recent.len() > self.ahead {
            self.sum -= f64::from(self.recent.pop_front().unwrap_or(0.0));
        }
        let factor = (self.sum / self.recent.len() as f64) as f32;
        out.extend(self.samples.drain(..self.channels).map(|s| s * factor));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    const STEREO: Format = Format { rate: 48000, channels: 2 };

    /// Loudness and highest peak of `sound` as FFmpeg measures them.
    fn measured(format: Format, sound: &[f32]) -> (f32, f32) {
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-nostats", "-f", "f32le", "-ar", &format.rate.to_string()])
            .args(["-ac", &format.channels.to_string(), "-i", "pipe:0"])
            .args(["-af", "ebur128=framelog=quiet:peak=true", "-f", "null", "-"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let bytes: Vec<u8> = sound.iter().flat_map(|s| s.to_le_bytes()).collect();
        let writer = std::thread::spawn(move || std::io::Write::write_all(&mut stdin, &bytes));
        let log = String::from_utf8(child.wait_with_output().unwrap().stderr).unwrap();
        writer.join().unwrap().unwrap();
        let summary = &log[log.rfind("Integrated loudness:").unwrap()..];
        let value = |name: &str| {
            let line = summary.lines().find_map(|l| l.trim().strip_prefix(name)).unwrap();
            line.split_whitespace().next().unwrap().parse::<f32>().unwrap()
        };
        (value("I:"), value("Peak:"))
    }

    /// Speech-like sound: tone bursts with pauses, over a little noise.
    fn speech(format: Format, volume_db: f32, sec: usize) -> Vec<f32> {
        let volume = 10f32.powf(volume_db / 20.0);
        let mut noise = 1u32;
        (0..format.rate * sec)
            .flat_map(|i| {
                let t = i as f32 / format.rate as f32;
                let turn = |f: f32| (t * f).fract() * std::f32::consts::TAU;
                let voice = 0.6 * turn(180.0).sin() + 0.3 * turn(900.0).sin();
                let open = ((turn(1.7).sin() + 0.2) * 8.0).clamp(0.0, 1.0) * (0.6 + 0.4 * turn(0.3).sin());
                noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
                let hiss = (noise >> 16) as f32 / 65536.0 - 0.5;
                std::iter::repeat_n((voice * open + hiss * 0.004) * volume, format.channels)
            })
            .collect()
    }

    fn meter(format: Format, sound: &[f32]) -> Meter {
        let mut meter = Meter::new(format);
        // In odd pieces, as they come from a pipe.
        sound.chunks(format.channels * 777).for_each(|piece| meter.push(piece));
        meter
    }

    fn leveled(format: Format, sound: &[f32]) -> Option<Vec<f32>> {
        let mut leveler = meter(format, sound).leveler()?;
        let mut out = Vec::new();
        sound.chunks(format.channels * 1031).for_each(|piece| leveler.push(piece, &mut out));
        leveler.finish(&mut out);
        Some(out)
    }

    #[test]
    fn loudness_is_what_other_programs_measure() {
        for format in [STEREO, Format { rate: 44100, channels: 1 }, Format { rate: 16000, channels: 1 }] {
            for volume in [-40.0, -12.0] {
                let sound = speech(format, volume, 6);
                let own = loudness(&meter(format, &sound).steps).unwrap();
                let (ffmpeg, _) = measured(format, &sound);
                assert!((own - ffmpeg).abs() < 0.15, "{format:?} at {volume} dB: {own}, FFmpeg says {ffmpeg}");
            }
        }
    }

    #[test]
    fn quiet_and_loud_voices_end_up_equally_loud_and_silence_is_left_alone() {
        for volume in [-34.0, -10.0, 6.0] {
            let sound = speech(STEREO, volume, 8);
            let out = leveled(STEREO, &sound).expect("a voice to level");
            assert_eq!(out.len(), sound.len());
            let (level, peak) = measured(STEREO, &out);
            assert!((level - TARGET_LUFS).abs() < 0.7, "{volume} dB: {level} LUFS");
            assert!(peak < -1.2, "{volume} dB: peak of {peak} dB");
        }
        assert!(leveled(STEREO, &speech(STEREO, -75.0, 4)).is_none());
        assert!(leveled(STEREO, &vec![0.0; 96000]).is_none());
        assert!(leveled(STEREO, &[]).is_none());
    }

    #[test]
    fn a_pause_is_not_made_louder_than_the_speech_around_it() {
        let voice = speech(STEREO, -25.0, 12);
        // In a quiet room, and with a loud fan.
        for fan in [0.0, 0.012] {
            let mut noise = 7u32;
            let hiss = |_| {
                noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
                ((noise >> 16) as f32 / 65536.0 - 0.5) * fan
            };
            let sound: Vec<f32> = voice.iter().zip((0..).map(hiss)).map(|(v, n)| v + n).collect();
            let out = leveled(STEREO, &sound).unwrap();
            // How much louder each 20 ms got, by how loud the voice was.
            let (mut speaking, mut pausing) = (Vec::new(), Vec::new());
            let [voice, sound, out] = [&voice, &sound, &out].map(|v| v.as_chunks::<1920>().0);
            for ((v, a), b) in voice.iter().zip(sound).zip(out) {
                let level = |v: &[f32]| 10.0 * (v.iter().map(|s| s * s).sum::<f32>() / v.len() as f32).log10();
                let gain = level(b) - level(a);
                match level(v) {
                    l if l > -35.0 => speaking.push(gain),
                    l if l < -70.0 => pausing.push(gain),
                    _ => {}
                }
            }
            let middle = |v: &mut Vec<f32>| {
                v.sort_by(f32::total_cmp);
                v[v.len() / 2]
            };
            let (speaking, pausing) = (middle(&mut speaking), middle(&mut pausing));
            assert!(pausing < speaking + 1.0, "fan at {fan}: speech {speaking:+.1} dB, pauses {pausing:+.1} dB");
        }
    }

    #[test]
    fn the_limiter_keeps_every_peak_down_and_every_sample_in_place() {
        // Clicks, and a tone whose peaks lie between its samples.
        let rate = STEREO.rate;
        let mut sound: Vec<f32> = (0..rate).map(|i| 0.99 * ((i as f32 + 0.5) * std::f32::consts::FRAC_PI_2).sin()).collect();
        sound.iter_mut().step_by(7001).for_each(|s| *s = 3.0);
        for len in [1, 5, 100, 250, rate] {
            let mut limiter = Limiter::new(Format { rate, channels: 1 });
            let mut out = Vec::new();
            sound[..len].iter().for_each(|&s| limiter.push(&[s], 1.0, &mut out));
            (0..limiter.ahead + REACH).for_each(|_| limiter.push(&[0.0], 0.0, &mut out));
            assert_eq!(out.len(), len);
            for (i, (a, b)) in sound.iter().zip(&out).enumerate() {
                assert!(b.abs() <= CEILING + 1e-4 && a * b >= 0.0, "sample {i}: {a} became {b}");
            }
        }
        let quiet: Vec<f32> = sound.iter().map(|s| s * 0.1).collect();
        let mut limiter = Limiter::new(Format { rate, channels: 1 });
        let mut out = Vec::new();
        quiet.iter().for_each(|&s| limiter.push(&[s], 1.0, &mut out));
        assert!(out.iter().zip(&quiet).all(|(a, b)| (a - b).abs() < 1e-6), "quiet sound is left as it is");
    }
}
