//! FFmpeg programs at work for the render: one, or several that read parts of
//! the same recording one after the other.

use anyhow::{bail, Context, Result};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::ops::Range;
use std::process::{Child, ChildStdout, Command, Stdio};

/// An FFmpeg. It is stopped when dropped, and knows why it failed.
pub struct Helper {
    name: &'static str,
    pub child: Child,
    /// Collects the first things it complains about, and whether it could
    /// not read on.
    log: Option<std::thread::JoinHandle<(String, bool)>>,
}

/// FFmpeg could not read a file to its end. To try once more does not help.
#[derive(Debug)]
pub struct Unreadable(pub String);

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreadable {}

/// Whether FFmpeg says in this `line` that it cannot read on. It takes that
/// for the end of the file, and ends as if all was well.
pub fn cannot_read_on(line: &str) -> bool {
    line.contains("Error during demuxing") || line.ends_with("Input/output error")
}

impl Helper {
    pub fn start(name: &'static str, cmd: &mut Command) -> Result<Self> {
        let mut child = cmd.stderr(Stdio::piped()).spawn().with_context(|| format!("cannot start the ffmpeg {name}"))?;
        let log = child.stderr.take().map(|err| {
            std::thread::spawn(move || {
                let (mut said, mut broke_off) = (Vec::new(), false);
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    eprintln!("{line}");
                    broke_off |= cannot_read_on(&line);
                    // Without the "[h264_nvenc @ 0x5581f3a0]" before it.
                    let text = line.rsplit_once("] ").map_or(&line[..], |(_, text)| text).trim().to_string();
                    if said.len() < 3 && !text.is_empty() && !said.contains(&text) {
                        said.push(text);
                    }
                }
                (said.join("; "), broke_off)
            })
        });
        Ok(Self { name, child, log })
    }

    /// Waits for it to end, and says what went wrong if something did; that
    /// is [`Unreadable`] if it did all it could.
    pub fn finish(mut self) -> Result<()> {
        let status = self.child.wait()?;
        let (said, broke_off) = self.log.take().and_then(|log| log.join().ok()).unwrap_or_default();
        if status.success() {
            return if broke_off { Err(Unreadable(said).into()) } else { Ok(()) };
        }
        let name = self.name;
        if said.is_empty() {
            bail!("the ffmpeg {name} exited with {status}");
        }
        bail!("the ffmpeg {name} failed: {said}")
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// From how many seconds on a part that nobody needs is skipped by another
/// FFmpeg. Starting one takes a moment, and it begins at the key picture
/// before its part, up to two seconds early.
const WORTH_SKIPPING: f64 = 3.0;

/// What of `wanted`, parts of a recording in order, is read in one go: short
/// gaps are read too. There are `rate` of whatever is counted in a second.
pub fn stretches(wanted: impl IntoIterator<Item = Range<u64>>, rate: f64) -> Vec<Range<u64>> {
    let mut out: Vec<Range<u64>> = Vec::new();
    for part in wanted {
        match out.last_mut() {
            Some(last) if (part.start.saturating_sub(last.end) as f64) < WORTH_SKIPPING * rate => {
                last.end = last.end.max(part.end);
            }
            _ => out.push(part),
        }
    }
    out
}

/// What several FFmpegs write, as one stream. Each starts when the one before
/// it begins to be read, so that nobody waits for it.
pub struct Relay {
    name: &'static str,
    now: (Helper, ChildStdout),
    /// Bytes that are still to come from it, unless it is the last one.
    left: u64,
    next: Option<(Helper, ChildStdout, u64)>,
    waiting: VecDeque<(Command, u64)>,
}

impl Relay {
    /// Runs these commands, each with how many bytes it writes. The last one
    /// may write any number.
    pub fn start(name: &'static str, commands: impl IntoIterator<Item = (Command, u64)>) -> Result<Self> {
        let mut waiting: VecDeque<_> = commands.into_iter().collect();
        let (helper, out, left) = Self::spawn(name, &mut waiting)?.context("nothing to read")?;
        let next = Self::spawn(name, &mut waiting)?;
        Ok(Self { name, now: (helper, out), left, next, waiting })
    }

    fn spawn(name: &'static str, waiting: &mut VecDeque<(Command, u64)>) -> Result<Option<(Helper, ChildStdout, u64)>> {
        let Some((mut cmd, bytes)) = waiting.pop_front() else { return Ok(None) };
        let mut helper = Helper::start(name, cmd.stdin(Stdio::null()).stdout(Stdio::piped()))?;
        let out = helper.child.stdout.take().context("ffmpeg has no output")?;
        crate::ffmpeg::widen_pipe(&out);
        Ok(Some((helper, out, bytes)))
    }

    /// Goes on to the next one, whatever this one has left, and gives this
    /// one back.
    pub fn advance(&mut self) -> std::io::Result<Option<Helper>> {
        let Some((helper, out, bytes)) = self.next.take() else { return Ok(None) };
        let (before, _) = std::mem::replace(&mut self.now, (helper, out));
        self.left = bytes;
        self.next = Self::spawn(self.name, &mut self.waiting).map_err(std::io::Error::other)?;
        Ok(Some(before))
    }

    /// Waits for the last one to end, and says what went wrong if something
    /// did.
    pub fn finish(self) -> Result<()> {
        let Self { now: (helper, out), left, next, .. } = self;
        // One that still has something to say about what it could not write
        // would never end.
        drop(out);
        if next.is_none() {
            return helper.finish();
        }
        let early = format!("the ffmpeg {} stopped {left} bytes early", helper.name);
        helper.finish().and_then(|()| bail!(early))
    }
}

impl Read for Relay {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            self.advance()?;
        }
        if self.next.is_none() {
            return self.now.1.read(buf);
        }
        let most = usize::try_from(self.left).unwrap_or(usize::MAX).min(buf.len());
        let read = self.now.1.read(&mut buf[..most])?;
        if read == 0 {
            // What follows would be taken for what is missing.
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= read as u64;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn says(text: &str, bytes: u64) -> (Command, u64) {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", text]);
        (cmd, bytes)
    }

    #[test]
    fn long_gaps_are_skipped_and_short_ones_are_not() {
        let parts = [10..50, 60..100, 290..300, 480..481];
        assert_eq!(stretches(parts.clone(), 60.0), [10..100, 290..300, 480..481]);
        assert_eq!(stretches(parts.clone(), 62.0), [10..100, 290..481]);
        assert_eq!(stretches(parts, 63.4).len(), 1);
        assert!(stretches([], 60.0).is_empty());
    }

    #[test]
    fn several_programs_are_read_as_one() {
        // The second writes more than was asked for; the last one decides
        // itself when it is done.
        let mut relay = Relay::start("test", [says("printf abc", 3), says("printf defghi", 3), says("printf 1234", 0)]).unwrap();
        let mut all = String::new();
        relay.read_to_string(&mut all).unwrap();
        assert_eq!(all, "abcdef1234");
        relay.finish().unwrap();
    }

    #[test]
    fn a_program_that_stops_early_is_noticed() {
        let mut relay = Relay::start("test", [says("printf ab; echo broken >&2; exit 3", 3), says("printf 1234", 0)]).unwrap();
        let mut all = Vec::new();
        assert!(relay.read_to_end(&mut all).is_err());
        assert_eq!(all, b"ab");
        assert_eq!(relay.finish().unwrap_err().to_string(), "the ffmpeg test failed: broken");
        // A file that cannot be read on is the end for FFmpeg, and no failure.
        let mut relay = Relay::start("test", [says("printf ab; echo '[in#0] Error during demuxing: Input/output error' >&2", 0)]).unwrap();
        relay.read_to_end(&mut all).unwrap();
        assert!(relay.finish().unwrap_err().is::<Unreadable>());
        // Also if it says nothing about it.
        let mut relay = Relay::start("test", [says("printf ab", 3), says("printf 1234", 0)]).unwrap();
        assert!(relay.read_to_end(&mut all).is_err());
        assert_eq!(relay.finish().unwrap_err().to_string(), "the ffmpeg test stopped 1 bytes early");
    }
}
