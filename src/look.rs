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

/// The newest complete part of a fragmented MP4 that is still being written,
/// with the beginning of the file, which makes it playable.
fn last_fragment(file: &mut File) -> Result<Vec<u8>> {
    let len = file.metadata()?.len();
    let (mut at, mut out) = (0u64, Vec::new());
    let (mut open, mut last) = (None, None);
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
            b"ftyp" | b"moov" => copy(file, at, size, &mut out)?,
            b"moof" => open = Some(at),
            b"mdat" => last = open.take().map(|start| (start, at + size - start)).or(last),
            _ => {}
        }
        at += size;
    }
    let (start, size) = last.context("nothing has been recorded yet; try again in a few seconds")?;
    copy(file, start, size, &mut out)?;
    Ok(out)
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
/// seconds old, and older while the encoder cannot keep up.
pub fn at_capture(capture: &Path, picture: &Path) -> Result<()> {
    let part = picture.with_extension("part.mp4");
    std::fs::write(&part, last_fragment(&mut File::open(capture)?)?)?;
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
            at_capture(file, &jpg).unwrap();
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
        assert!(at_capture(&cut, &jpg).unwrap_err().to_string().contains("nothing has been recorded"));

        at_video(&whole, 0.0, &jpg).unwrap();
        assert!(image::open(&jpg).unwrap().to_luma8().get_pixel(5, 5).0[0] < 40);
        assert!(at_video(&whole, 99.0, &jpg).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
