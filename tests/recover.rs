//! `hypergsr --recover` on what a killed recorder leaves behind.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A folder with a six-second capture whose first second is a countdown, and
/// whose fourth was paused, and the journal of its recorder.
fn interrupted(name: &str, tries: usize) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hypergsr-recover-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config/hypergsr")).unwrap();
    std::fs::create_dir_all(dir.join("videos")).unwrap();
    let settings = format!("{{\"save_dir\": \"{}\"}}", dir.join("videos").display());
    std::fs::write(dir.join("config/hypergsr/settings.json"), settings).unwrap();
    let made = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=30:duration=6"])
        .args(["-pix_fmt", "yuv420p", "-movflags", "+frag_keyframe+empty_moov"])
        .arg(dir.join("videos/HyperGSR_a.capture.mp4"))
        .status()
        .unwrap();
    assert!(made.success());
    let mut journal = String::from(
        "\n{\"Take\":{\"settings\":{\"audio\":\"Off\",\"fps\":30},\"auto_zoom\":false,\"parts\":[{\"file\":\
         \"HyperGSR_a.capture.mp4\",\"zero\":100.0,\"keep_sec\":null,\"cuts\":[[0,1],[3,4]]}],\"webcam\":\
         [\"HyperGSR_a.webcam.mkv\",99.5],\"scenes\":[[0.0,\"Bubble\"]],\"retakes\":[],\"marks\":[]}}",
    );
    journal += &"\n\"Trying\"".repeat(tries);
    // The line that the recorder was writing when it was killed.
    std::fs::write(dir.join("videos/HyperGSR_a.capture.journal"), journal + "\n{\"Take\":{\"sett").unwrap();
    dir
}

fn recover(dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gpu-recorder-rs"))
        .arg("--recover")
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        // The driver of a graphics card would leave a folder here afterwards.
        .env("HYPERGSR_ENCODER", "x264")
        .output()
        .unwrap()
}

fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join("videos"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn seconds(video: &Path) -> f64 {
    let out = Command::new("ffmpeg").arg("-i").arg(video).output().unwrap();
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    let time = text.split("Duration: ").nth(1).and_then(|t| t.split(',').next()).expect("a readable video");
    time.split(':').fold(0.0, |sum, part| sum * 60.0 + part.parse::<f64>().unwrap())
}

#[test]
fn an_interrupted_recording_is_saved_without_its_pauses() {
    let dir = interrupted("save", 0);
    let out = recover(&dir);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(files(&dir), ["HyperGSR_a.mp4"], "{out:?}");
    let sec = seconds(&dir.join("videos/HyperGSR_a.mp4"));
    assert!((sec - 4.0).abs() < 0.15, "{sec} s");
    // The editor can still get at all of it.
    assert!((seconds(&dir.join("cache/hypergsr/projects/HyperGSR_a/capture.mp4")) - 6.0).abs() < 0.15);
    assert!(recover(&dir).stdout.is_empty(), "nothing is left to do");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn one_that_fails_again_and_again_is_handed_over() {
    let dir = interrupted("hopeless", 5);
    let out = recover(&dir);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    // Not under the name of a video: the pauses are in it.
    assert_eq!(files(&dir), ["HyperGSR_a.uncut.capture.mp4"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("HyperGSR_a.uncut.capture.mp4"), "{out:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn one_that_was_saved_is_only_cleared_up() {
    let dir = interrupted("saved", 0);
    // Killed while it moved the footage to the project: the camera is gone.
    let video = dir.join("videos/HyperGSR_a.mp4");
    std::fs::copy(dir.join("videos/HyperGSR_a.capture.mp4"), &video).unwrap();
    let before = std::fs::read(&video).unwrap();
    assert!(recover(&dir).status.success());
    assert_eq!(files(&dir), ["HyperGSR_a.mp4"]);
    assert!(std::fs::read(&video).unwrap() == before, "the finished video is left alone");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn damage_costs_only_what_is_damaged() {
    let dir = interrupted("damaged", 0);
    // The power went while the header of the next fragment was written.
    let first = dir.join("videos/HyperGSR_a.capture.mp4");
    let mut bytes = std::fs::read(&first).unwrap();
    bytes.extend([0, 0, 2, 0, b'm', b'o', b'o', b'f', 0, 0, 0, 16, b'm', b'f', b'h', b'd', 0]);
    std::fs::write(&first, bytes).unwrap();
    // And a second part, after the screen share was lost, is only noise.
    std::fs::write(dir.join("videos/HyperGSR_a.2.capture.mp4"), vec![7; 100_000]).unwrap();
    let journal = dir.join("videos/HyperGSR_a.capture.journal");
    let second = r#",{"file":"HyperGSR_a.2.capture.mp4","zero":120.0,"keep_sec":null,"cuts":[]}],"webcam""#;
    let text = std::fs::read_to_string(&journal).unwrap().replacen(r#"],"webcam""#, second, 1);
    std::fs::write(&journal, text).unwrap();
    let out = recover(&dir);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(files(&dir), ["HyperGSR_a.2.damaged.capture.mp4", "HyperGSR_a.mp4"], "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("HyperGSR_a.2.damaged.capture.mp4"), "{out:?}");
    let sec = seconds(&dir.join("videos/HyperGSR_a.mp4"));
    assert!((sec - 4.0).abs() < 0.15, "{sec} s");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The colour of `video` at `sec`, at a point given in parts of the picture.
fn colour(video: &Path, sec: f64, (x, y): (f64, f64)) -> [u8; 3] {
    let out = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-ss", &sec.to_string(), "-i"])
        .arg(video)
        .args(["-frames:v", "1", "-vf", &format!("crop=2:2:iw*{x}:ih*{y},scale=1:1"), "-f", "rawvideo"])
        .args(["-pix_fmt", "rgb24", "-"])
        .output()
        .unwrap();
    out.stdout.try_into().unwrap_or_else(|_| panic!("no picture at {sec} s"))
}

#[test]
fn a_window_of_another_size_after_an_interruption_comes_in_time() {
    let dir = interrupted("resized", 0);
    let made = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-f", "lavfi", "-i", "color=red:size=180x180:rate=30:duration=2"])
        .args(["-f", "lavfi", "-i", "color=lime:size=180x180:rate=30:duration=1"])
        .args(["-filter_complex", "concat", "-pix_fmt", "yuv420p", "-movflags", "+frag_keyframe+empty_moov"])
        .arg(dir.join("videos/HyperGSR_a.2.capture.mp4"))
        .status()
        .unwrap();
    assert!(made.success());
    let journal = dir.join("videos/HyperGSR_a.capture.journal");
    let second = r#",{"file":"HyperGSR_a.2.capture.mp4","zero":120.0,"keep_sec":null,"cuts":[]}],"webcam""#;
    let text = std::fs::read_to_string(&journal).unwrap().replacen(r#"],"webcam""#, second, 1);
    std::fs::write(&journal, text).unwrap();
    let out = recover(&dir);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(files(&dir), ["HyperGSR_a.mp4"], "{out:?}");
    let video = dir.join("videos/HyperGSR_a.mp4");
    let sec = seconds(&video);
    assert!((sec - 7.0).abs() < 0.15, "{sec} s");
    // Two seconds of red from second 4 on, then one of green, and black beside it.
    for (sec, r, g) in [(4.3, true, false), (5.7, true, false), (6.3, false, true)] {
        let [red, green, blue] = colour(&video, sec, (0.5, 0.5));
        assert!((red > 180) == r && (green > 180) == g && blue < 90, "{red} {green} {blue} at {sec} s");
        assert!(colour(&video, sec, (0.05, 0.5)).iter().all(|&v| v < 30), "at {sec} s");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
