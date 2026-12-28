//! Still pictures for an agent that helps with a recording: the screen as it
//! is being recorded, and moments of a saved video.

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

/// Wide enough to read what is on a screen.
const WIDTH: u32 = 1280;

/// The boxes in `data`: what each is, and what is in it.
fn boxes(mut data: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    std::iter::from_fn(move || {
        let size = u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize;
        let found = (data.get(4..8)?, data.get(8..size)?);
        data = &data[size..];
        Some(found)
    })
}

fn inside<'a>(data: &'a [u8], kind: &[u8]) -> Option<&'a [u8]> {
    boxes(data).find(|b| b.0 == kind).map(|b| b.1)
}

/// A big-endian number of `len` bytes at `at`.
fn number(data: &[u8], at: usize, len: usize) -> Option<u64> {
    data.get(at..at + len).map(|b| b.iter().fold(0, |n, &b| n << 8 | u64::from(b)))
}

/// The video track of a `moov`: its number, and its ticks per second.
fn video_track(moov: &[u8]) -> Option<(u64, u64)> {
    boxes(moov).filter(|b| b.0 == b"trak").find_map(|(_, trak)| {
        let media = inside(trak, b"mdia")?;
        if inside(media, b"hdlr")?.get(8..12)? != b"vide" {
            return None;
        }
        // Version 1 has times of 8 bytes before the number that is wanted.
        let at = |b: &[u8]| if b.first() == Some(&1) { 20 } else { 12 };
        let (head, clock) = (inside(trak, b"tkhd")?, inside(media, b"mdhd")?);
        Some((number(head, at(head), 4)?, number(clock, at(clock), 4)?))
    })
}

/// When the pictures of the `moof` of `track` begin, in its ticks.
fn begins(moof: &[u8], track: u64) -> Option<u64> {
    boxes(moof).filter(|b| b.0 == b"traf").find_map(|(_, traf)| {
        if number(inside(traf, b"tfhd")?, 4, 4)? != track {
            return None;
        }
        let time = inside(traf, b"tfdt")?;
        number(time, 4, if time.first() == Some(&1) { 8 } else { 4 })
    })
}

/// The newest complete part of a fragmented MP4 that is still being written,
/// with the beginning of the file, which makes it playable. Also the second of
/// the video at which that part begins, if the file says.
fn last_fragment(file: &mut File) -> Result<(Vec<u8>, Option<f64>)> {
    let len = file.metadata()?.len();
    let (mut at, mut out) = (0u64, Vec::new());
    let (mut open, mut last) = (None, None);
    let (mut track, mut first) = (None, None);
    while at + 8 <= len {
        file.seek(SeekFrom::Start(at))?;
        let mut head = [0u8; 16];
        file.read_exact(&mut head[..8])?;
        let size = match u32::from_be_bytes([head[0], head[1], head[2], head[3]]) {
            0 => len - at,
            1 if at + 16 <= len => {
                file.read_exact(&mut head[8..])?;
                u64::from_be_bytes(head[8..].try_into().expect("8 bytes"))
            }
            n => u64::from(n),
        };
        if size < 8 || size > len - at {
            break;
        }
        match &head[4..8] {
            b"ftyp" => copy(file, at, size, &mut out)?,
            b"moov" => {
                let from = out.len();
                copy(file, at, size, &mut out)?;
                track = inside(&out[from..], b"moov").and_then(video_track);
            }
            b"moof" => {
                open = Some(at);
                if let (None, Some((id, _))) = (first, track) {
                    let mut moof = Vec::new();
                    copy(file, at, size, &mut moof)?;
                    first = inside(&moof, b"moof").and_then(|m| begins(m, id));
                }
            }
            b"mdat" => last = open.take().map(|start| (start, at + size - start)).or(last),
            _ => {}
        }
        at += size;
    }
    let (start, size) = last.context("nothing has been recorded yet; try again in a few seconds")?;
    let from = out.len();
    copy(file, start, size, &mut out)?;
    // Counted from the first picture, which is where the video begins.
    let since = track.zip(first).and_then(|((id, ticks), first)| {
        let newest = inside(&out[from..], b"moof").and_then(|m| begins(m, id))?;
        (ticks > 0).then(|| newest.saturating_sub(first) as f64 / ticks as f64)
    });
    Ok((out, since))
}

fn copy(file: &mut File, at: u64, size: u64, out: &mut Vec<u8>) -> Result<()> {
    if size > 256 << 20 {
        bail!("the recording cannot be read");
    }
    file.seek(SeekFrom::Start(at))?;
    file.take(size).read_to_end(out)?;
    Ok(())
}

/// Saves the newest picture of a running capture as a JPEG. It is up to four
/// seconds old, and older while the encoder cannot keep up. Nothing from
/// before second `not_before` of the video is shown.
pub fn at_capture(capture: &Path, picture: &Path, not_before: f64) -> Result<()> {
    let (data, begins) = last_fragment(&mut File::open(capture)?)?;
    if not_before > 0.0 && !begins.is_some_and(|b| b >= not_before) {
        bail!("nothing has been written since the recording went on; try again in a few seconds");
    }
    let part = picture.with_extension("part.mp4");
    std::fs::write(&part, data)?;
    // Twice a second and overwritten each time: the last one stays.
    let result = to_jpeg(&["-i"], &part, &["-vf", &format!("fps=2,{}", scale()), "-update", "1"], picture);
    let _ = std::fs::remove_file(&part);
    result
}

/// Saves the picture at second `at` of a video as a JPEG.
pub fn at_video(video: &Path, at: f64, picture: &Path) -> Result<()> {
    let at = format!("{:.3}", at.max(0.0));
    to_jpeg(&["-ss", &at, "-i"], video, &["-frames:v", "1", "-vf", &scale()], picture)
        .context("there is no picture at that time")
}

fn scale() -> String {
    format!("scale='min({WIDTH},iw)':-2")
}

fn to_jpeg(before: &[&str], input: &Path, after: &[&str], picture: &Path) -> Result<()> {
    let _ = std::fs::remove_file(picture);
    let mut taking = crate::ffmpeg::command()
        .args(["-loglevel", "error", "-y"])
        .args(before)
        .arg(input)
        .args(["-map", "0:v:0"])
        .args(after)
        .args(["-q:v", "4", "-f", "image2"])
        .arg(picture)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot run ffmpeg")?;
    let patience = Instant::now() + Duration::from_secs(20);
    let done = loop {
        match taking.try_wait()? {
            Some(status) => break status,
            None if Instant::now() > patience => {
                let _ = taking.kill();
                let _ = taking.wait();
                bail!("taking a picture of {} takes too long; the computer is busy", input.display());
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    if !done.success() || !picture.is_file() {
        bail!("cannot take a picture of {}", input.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn a_capture_can_be_seen_while_it_is_written() {
        let dir = std::env::temp_dir().join(format!("hypergsr-look-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (whole, cut, jpg) = (dir.join("a.mp4"), dir.join("b.mp4"), dir.join("a.jpg"));
        // Six seconds that get brighter, in parts of one second.
        let made = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .arg("color=c=black:s=320x180:r=10:d=6,geq=lum='20+N*3':cb=128:cr=128")
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "10", "-keyint_min", "10", "-sc_threshold", "0"])
            .args(["-movflags", "+frag_keyframe+empty_moov+default_base_moof+delay_moov"])
            .arg(&whole)
            .status()
            .unwrap();
        assert!(made.success());
        let light = |file: &Path| {
            at_capture(file, &jpg, 0.0).unwrap();
            let img = image::open(&jpg).unwrap().to_luma8();
            img.pixels().map(|p| p.0[0] as f32).sum::<f32>() / img.pixels().len() as f32
        };
        let end = light(&whole);
        // Cut off in the middle of a part, as a file being written is.
        let bytes = std::fs::read(&whole).unwrap();
        std::fs::write(&cut, &bytes[..bytes.len() * 3 / 4]).unwrap();
        let earlier = light(&cut);
        assert!(end > 170.0 && earlier > 60.0 && earlier < end - 20.0, "{earlier} then {end}");
        std::fs::write(&cut, &bytes[..40]).unwrap();
        assert!(at_capture(&cut, &jpg, 0.0).unwrap_err().to_string().contains("nothing has been recorded"));

        // After a pause that ended at second 5, only the part from there on.
        at_capture(&whole, &jpg, 5.0).unwrap();
        assert!(at_capture(&whole, &jpg, 5.1).unwrap_err().to_string().contains("since the recording went on"));
        // The same with sound that began two seconds before the first picture,
        // as in a capture: seconds count from the picture.
        let both = dir.join("c.mp4");
        let made = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "sine=duration=8"])
            .args(["-itsoffset", "2", "-f", "lavfi", "-i", "testsrc=s=320x180:r=10:d=6"])
            .args(["-map", "1:v", "-map", "0:a", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"])
            .args(["-g", "10", "-keyint_min", "10", "-sc_threshold", "0", "-c:a", "aac"])
            .args(["-copyts", "-avoid_negative_ts", "make_zero"])
            .args(["-movflags", "+frag_keyframe+empty_moov+default_base_moof+delay_moov"])
            .arg(&both)
            .status()
            .unwrap();
        assert!(made.success());
        let begins = last_fragment(&mut File::open(&both).unwrap()).unwrap().1.unwrap();
        assert!((4.9..5.1).contains(&begins), "{begins}");

        at_video(&whole, 0.0, &jpg).unwrap();
        assert!(image::open(&jpg).unwrap().to_luma8().get_pixel(5, 5).0[0] < 40);
        assert!(at_video(&whole, 99.0, &jpg).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
