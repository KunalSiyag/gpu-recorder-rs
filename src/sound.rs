//! The recording's sound on its way into the video. It is decoded here, cut
//! where the picture is cut, and levelled (see `voice`), and goes to the
//! encoder while that already takes the pictures.

use crate::helper::Helper;
use crate::voice::{Format, Leveler, Meter};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// The sound of a recording as the video needs it.
pub struct Sound {
    pub file: PathBuf,
    /// The parts to keep, in order and in file time. The last may be endless.
    pub parts: Vec<(f64, f64)>,
    /// Bring a voice to a standard loudness.
    pub level: bool,
}

impl Sound {
    /// Writes the finished sound to `out`, as a WAV file without a stated
    /// length. The header comes at once. A sound to be levelled is measured
    /// as a whole before the samples follow; `measured` is called in between.
    /// Stops when it is no longer `wanted`. After an error, what could be
    /// decoded is written all the same.
    pub fn write(&self, out: &mut impl Write, measured: impl FnOnce(), wanted: impl Fn() -> bool) -> Result<()> {
        let mut described = false;
        let mut describe = |out: &mut dyn Write, format: Format| -> Result<()> {
            if !described {
                out.write_all(&wav_header(format))?;
                out.flush()?;
            }
            described = true;
            Ok(())
        };
        let (mut leveler, first_time) = match self.level {
            true => self.leveler(|format| describe(out, format), &wanted),
            false => (None, Ok(())),
        };
        measured();

        let (mut cutter, mut kept, mut finished) = (None, Vec::new(), Vec::new());
        let read = decode(&self.file, |format, samples| {
            describe(out, format)?;
            let cutter = cutter.get_or_insert_with(|| Cutter::new(&self.parts, format));
            kept.clear();
            let more = cutter.push(samples, &mut kept);
            match &mut leveler {
                Some(leveler) => {
                    finished.clear();
                    leveler.push(&kept, &mut finished);
                    write_samples(out, &finished)?;
                }
                None => write_samples(out, &kept)?,
            }
            Ok(more && wanted())
        });
        finished.clear();
        if let Some(leveler) = leveler {
            leveler.finish(&mut finished);
        }
        write_samples(out, &finished)?;
        first_time.and(read)
    }

    /// Measures all of what is kept and gives what levels it, if there is
    /// something to level, and what went wrong on the way. `described` is told
    /// what the sound is.
    pub fn leveler(
        &self,
        mut described: impl FnMut(Format) -> Result<()>,
        wanted: impl Fn() -> bool,
    ) -> (Option<Leveler>, Result<()>) {
        let (mut cutter, mut meter, mut kept) = (None, None, Vec::new());
        let read = decode(&self.file, |format, samples| {
            described(format)?;
            let cutter = cutter.get_or_insert_with(|| Cutter::new(&self.parts, format));
            kept.clear();
            let more = cutter.push(samples, &mut kept);
            meter.get_or_insert_with(|| Meter::new(format)).push(&kept);
            Ok(more && wanted())
        });
        (meter.and_then(|m| m.leveler()), read)
    }
}

fn write_samples(out: &mut dyn Write, samples: &[f32]) -> Result<()> {
    let mut bytes = [0u8; 4096];
    for samples in samples.chunks(bytes.len() / 4) {
        for (b, s) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(samples) {
            *b = s.to_le_bytes();
        }
        out.write_all(&bytes[..samples.len() * 4]).context("the encoder stopped accepting sound")?;
    }
    Ok(())
}

/// The start of a WAV file of 32-bit float samples and unknown length.
fn wav_header(Format { rate, channels }: Format) -> Vec<u8> {
    let (rate, channels) = (rate as u32, channels as u16);
    let mut h = Vec::with_capacity(44);
    h.extend(b"RIFF\xff\xff\xff\xffWAVEfmt \x10\0\0\0\x03\0");
    h.extend(channels.to_le_bytes());
    h.extend(rate.to_le_bytes());
    h.extend((rate * u32::from(channels) * 4).to_le_bytes());
    h.extend((channels * 4).to_le_bytes());
    h.extend(b"\x20\0data\xff\xff\xff\xff");
    h
}

/// Reads up to the samples of a WAV file and tells what they are.
fn read_wav_header(src: &mut impl Read) -> Result<Format> {
    let mut head = [0u8; 12];
    src.read_exact(&mut head).context("there is no sound")?;
    let mut format = None;
    loop {
        let mut chunk = [0u8; 8];
        src.read_exact(&mut chunk).context("the sound has no samples")?;
        let size = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        match &chunk[..4] {
            b"data" => return format.context("the sound does not say what it is"),
            b"fmt " => {
                let mut f = vec![0u8; size.min(256) as usize];
                src.read_exact(&mut f)?;
                if f.len() >= 16 {
                    let channels = usize::from(u16::from_le_bytes([f[2], f[3]]));
                    let rate = u32::from_le_bytes([f[4], f[5], f[6], f[7]]) as usize;
                    format = Some(Format { rate, channels }).filter(|f| f.rate > 0 && f.channels > 0);
                }
            }
            _ => {
                std::io::copy(&mut src.take(u64::from(size)), &mut std::io::sink())?;
            }
        }
    }
}

/// FFmpeg filters for sound that begins at 0 and has no gaps. The first one
/// follows the clock and the second one fills a late start. One for both
/// forgets how far it is when it begins to correct the speed, and puts in as
/// much silence as has played until then.
pub(crate) const WITHOUT_GAPS: &str = "aresample=async=1000,aresample=async=1:first_pts=0";

/// Decodes the sound of `file` and hands it over in pieces of interleaved
/// samples (the first one empty), until `each` wants no more. Gaps in the
/// recording become silence, and a sound card that runs a little fast or slow
/// is followed: sample `n` is the one at file time `n / rate`.
fn decode(file: &Path, mut each: impl FnMut(Format, &[f32]) -> Result<bool>) -> Result<()> {
    let filter = format!("{WITHOUT_GAPS},aformat=sample_fmts=flt:channel_layouts=mono|stereo");
    let mut cmd = crate::ffmpeg::command();
    cmd.args(["-loglevel", "error", "-i"])
        .arg(file)
        .args(["-map", "0:a:0", "-af", &filter, "-c:a", "pcm_f32le", "-f", "wav", "pipe:1"])
        .stdout(Stdio::piped());
    let mut decoder = Helper::start("sound decoder", &mut cmd)?;
    let mut src = decoder.child.stdout.take().context("the sound decoder has no output")?;
    let mut read = || -> Result<bool> {
        let format = read_wav_header(&mut src)?;
        each(format, &[])?;
        let frame = format.channels * 4;
        let mut bytes = vec![0u8; frame * 16384];
        let mut samples = Vec::new();
        loop {
            let mut have = 0;
            while have < bytes.len() {
                match src.read(&mut bytes[have..])? {
                    0 => break,
                    n => have += n,
                }
            }
            samples.clear();
            samples.extend(bytes[..have - have % frame].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
            if !each(format, &samples)? {
                return Ok(false);
            }
            if have < bytes.len() {
                return Ok(true);
            }
        }
    };
    let to_the_end = read();
    drop(src);
    match to_the_end {
        Ok(true) => decoder.finish(),
        // Nobody wants the rest.
        Ok(false) => Ok(()),
        // A decoder that gave up knows better why.
        Err(err) => Err(decoder.finish().err().unwrap_or(err)),
    }
}

/// Half the length of a crossfade.
const FADE_SEC: f64 = 0.006;

/// Takes a stream of samples and keeps parts of it. The two sides of a cut
/// run into each other over a few milliseconds, half of them borrowed from
/// what was cut, so a cut neither clicks nor leaves a hole in the sound of
/// the room, and each part stays exactly as long as its pictures.
struct Cutter {
    channels: usize,
    pieces: VecDeque<Piece>,
    /// Sample frames taken so far.
    at: usize,
    /// The faded end of a part, until the next one is reached.
    tail: Vec<f32>,
}

/// A run of sample frames and what happens to it.
struct Piece {
    from: usize,
    to: usize,
    role: Role,
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Keep,
    /// The first part rises out of silence and the last one falls into it.
    Rise,
    Fall,
    /// The end of a part, fading while the next one comes in.
    Leave,
    Enter,
}

impl Cutter {
    fn new(parts: &[(f64, f64)], format: Format) -> Self {
        let sample = |t: f64| if t.is_finite() { (t.max(0.0) * format.rate as f64).round() as usize } else { usize::MAX };
        let parts: Vec<(usize, usize)> = parts.iter().map(|&(a, b)| (sample(a), sample(b))).filter(|(a, b)| b > a).collect();
        let fade = (FADE_SEC * format.rate as f64) as usize;
        let half = |part: &(usize, usize)| ((part.1 - part.0) / 2).min(fade);
        let mut pieces = VecDeque::new();
        let mut add = |from: usize, to: usize, role: Role| {
            if to > from {
                pieces.push_back(Piece { from, to, role });
            }
        };
        // Where the part begins that nothing fades into.
        let mut begin = 0;
        for (i, part) in parts.iter().enumerate() {
            if i == 0 {
                let rise = if part.0 > 0 { half(part) } else { 0 };
                add(part.0, part.0 + rise, Role::Rise);
                begin = part.0 + rise;
            }
            match parts.get(i + 1) {
                Some(next) => {
                    let n = half(part).min(half(next)).min((next.0 - part.1) / 2);
                    add(begin, part.1 - n, Role::Keep);
                    add(part.1 - n, part.1 + n, Role::Leave);
                    add(next.0 - n, next.0 + n, Role::Enter);
                    begin = next.0 + n;
                }
                None => {
                    let fall = if part.1 < usize::MAX { half(part) } else { 0 };
                    add(begin, part.1 - fall, Role::Keep);
                    add(part.1 - fall, part.1, Role::Fall);
                }
            }
        }
        Self { channels: format.channels, pieces, at: 0, tail: Vec::new() }
    }

    /// Appends what is kept of the next interleaved samples to `out`. False
    /// once nothing more will be.
    fn push(&mut self, samples: &[f32], out: &mut Vec<f32>) -> bool {
        let (start, end) = (self.at, self.at + samples.len() / self.channels);
        self.at = end;
        while let Some(&Piece { from, to, role }) = self.pieces.front() {
            let (a, b) = (from.max(start), to.min(end));
            if a < b {
                let part = &samples[(a - start) * self.channels..(b - start) * self.channels];
                // From 0 to a quarter turn over the piece: rising as a sine
                // and falling as a cosine keeps the power of the sum even.
                let turn = std::f32::consts::FRAC_PI_2 / (to - from) as f32;
                let first = a - from;
                let channels = self.channels;
                let at = |i: usize| ((first + i / channels) as f32 + 0.5) * turn;
                let faded = part.iter().enumerate();
                match role {
                    Role::Keep => out.extend_from_slice(part),
                    Role::Rise => out.extend(faded.map(|(i, s)| s * at(i).sin())),
                    Role::Fall => out.extend(faded.map(|(i, s)| s * at(i).cos())),
                    Role::Leave => self.tail.extend(faded.map(|(i, s)| s * at(i).cos())),
                    Role::Enter => {
                        let tail = &self.tail[first * channels..];
                        out.extend(faded.zip(tail).map(|((i, s), t)| s * at(i).sin() + t));
                    }
                }
            }
            if to > end {
                break;
            }
            if role == Role::Enter {
                self.tail.clear();
            }
            self.pieces.pop_front();
        }
        !self.pieces.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hypergsr-sound-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make(source: &str, args: &[&str], file: &Path) {
        let ok = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", source])
            .args(args)
            .arg(file)
            .status()
            .unwrap();
        assert!(ok.success());
    }

    fn written(sound: &Sound) -> (Format, Vec<f32>) {
        let mut out = Vec::new();
        sound.write(&mut out, || {}, || true).unwrap();
        let mut src = &out[..];
        let format = read_wav_header(&mut src).unwrap();
        (format, src.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect())
    }

    #[test]
    fn sound_stays_as_long_as_the_picture_over_many_cuts() {
        let dir = dir("cuts");
        let file = dir.join("tone.m4a");
        // A tone that rises by 10 Hz a second tells where a piece is from.
        make("aevalsrc=0.5*sin(2*PI*(400*t+5*t*t)):s=48000:d=60", &["-c:a", "aac"], &file);
        // Eighty parts of whole frames, with cuts of odd lengths between.
        let parts: Vec<(f64, f64)> = (0..80)
            .map(|i| (((i * 43) as f64 + 19.0) / 60.0, ((i * 43 + 43 - i % 7) as f64 + 10.0) / 60.0))
            .collect();
        let frames: f64 = parts.iter().map(|(a, b)| ((b - a) * 60.0).round()).sum();
        let (format, samples) = written(&Sound { file, parts: parts.clone(), level: false });
        assert_eq!(format, Format { rate: 48000, channels: 1 });
        assert_eq!(samples.len(), frames as usize * 800, "sample for sample as long as {frames} pictures");
        // No clicks: a cut never jumps more than the tone itself does.
        let jump = samples.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
        assert!(jump < 0.14, "a jump of {jump}");
        // In the middle of every part, the pitch of that moment.
        let mut at = 0.0;
        for (a, b) in parts {
            let middle = ((at + (b - a) / 2.0) * 48000.0) as usize;
            let turns = samples[middle - 2400..middle + 2400].windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
            let pitch = 400.0 + 10.0 * (a + b) / 2.0;
            assert!((turns as f64 * 10.0 - pitch).abs() < 12.0, "at {at:.2} s: {turns} turns, not {pitch:.0} Hz");
            at += b - a;
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_cut_leaves_no_hole_in_the_noise_of_a_room() {
        let mut noise = 1u32;
        let room: Vec<f32> = (0..48000 * 4)
            .map(|_| {
                noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
                (noise >> 16) as f32 / 65536.0 - 0.5
            })
            .collect();
        let parts: Vec<(f64, f64)> = (0..20).map(|i| (i as f64 * 0.2, i as f64 * 0.2 + 0.1)).collect();
        let mut cutter = Cutter::new(&parts, Format { rate: 48000, channels: 1 });
        let mut out = Vec::new();
        room.chunks(999).for_each(|piece| {
            cutter.push(piece, &mut out);
        });
        assert_eq!(out.len(), 48000 * 2);
        // The loudness of every 4 ms, away from the faded end.
        let power = |v: &[f32]| v.iter().map(|s| s * s).sum::<f32>() / v.len() as f32;
        let usual = power(&room);
        for (i, piece) in out[..out.len() - 480].as_chunks::<192>().0.iter().enumerate() {
            let db = 10.0 * (power(piece) / usual).log10();
            assert!(db.abs() < 2.0, "{db:.1} dB at {} ms", i * 4);
        }
    }

    #[test]
    fn a_late_start_and_gaps_keep_the_sound_in_its_place() {
        // A beep each second; the sound begins 0.4 s into the file, and 0.7 s
        // of it went missing.
        let dir = dir("gaps");
        let file = dir.join("gaps.mkv");
        let beeps = "aevalsrc='0.5*sin(2*PI*1000*t)*lt(mod(t,1),0.05)':s=48000:d=8";
        // Not part of the input, which FFmpeg would move to start at 0.
        let missing = "aselect='gte(t,0.4)*not(between(t,3.2,3.9))'";
        let made = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "color=s=64x64:r=30:d=8"])
            .args(["-f", "lavfi", "-i", beeps, "-af", missing, "-c:v", "libx264", "-c:a", "pcm_s16le"])
            .arg(&file)
            .status()
            .unwrap();
        assert!(made.success());
        let (_, samples) = written(&Sound { file, parts: vec![(0.5, 2.5), (4.5, f64::INFINITY)], level: false });
        // Beeps at 1, 2, 5, 6, 7 s are now at 0.5, 1.5, 2.5, 3.5, 4.5 s.
        let mut quiet = 48000;
        let mut found = Vec::new();
        for (i, s) in samples.iter().enumerate() {
            if s.abs() > 0.1 {
                if quiet > 4800 {
                    found.push(i as f64 / 48000.0);
                }
                quiet = 0;
            }
            quiet += 1;
        }
        let wanted = [0.5, 1.5, 2.5, 3.5, 4.5];
        assert_eq!(found.len(), wanted.len(), "{found:?}");
        assert!(found.iter().zip(wanted).all(|(f, w)| (f - w).abs() < 0.003), "{found:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_sound_card_with_a_slow_clock_is_followed() {
        // 100 s of sound that the file says took 100.2 s, as with a card
        // that is 0.2 % slow: the beeps must stay with the clock.
        let dir = dir("drift");
        let file = dir.join("drift.mkv");
        let source = "aevalsrc='0.5*sin(2*PI*1000*t)*lt(mod(t,10),0.05)':s=48000:d=100,asetpts=PTS*1.002";
        make(source, &["-c:a", "pcm_s16le"], &file);
        let (_, samples) = written(&Sound { file, parts: vec![(0.0, f64::INFINITY)], level: false });
        for at in [10.02, 50.1, 90.18] {
            let from = ((at - 0.5) * 48000.0) as usize;
            let beep = samples[from..].iter().position(|s| s.abs() > 0.1).map_or(f64::NAN, |i| (from + i) as f64 / 48000.0);
            assert!((beep - at).abs() < 0.012, "the beep of {at} s is at {beep:.3} s");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_voice_is_levelled_after_the_cuts() {
        // Loud at first, but that part is cut.
        let dir = dir("level");
        let file = dir.join("voice.wav");
        make("aevalsrc='sin(2*PI*300*t)*if(lt(t,4),0.9,0.02)*gt(sin(2*PI*t),-0.5)':s=48000:d=12", &[], &file);
        let (format, samples) = written(&Sound { file, parts: vec![(5.0, 10.0)], level: true });
        assert_eq!(samples.len(), 5 * 48000);
        let mut meter = Meter::new(format);
        meter.push(&samples);
        let peak = samples.iter().fold(0.0f32, |a, s| a.max(s.abs()));
        assert!(peak > 0.3 && peak < 0.86, "peak {peak}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
