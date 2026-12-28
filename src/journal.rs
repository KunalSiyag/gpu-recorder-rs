//! What it takes to finish a recording after a crash. The footage is safe on
//! disk while it is captured, but its countdown, pauses, layouts, and cursor
//! telemetry were only known to the running recorder. They are written to a
//! journal beside the capture, one JSON value per line, so that a line cut
//! short by a crash costs no more than itself.
//!
//! The recorder keeps the journal locked until the video is saved. One that
//! nobody has locked belongs to a recording that was never finished; see
//! `state::recover`.

use crate::encoder::{FinishedCapture, RecordedZoomEvent};
use crate::settings::{CameraLayout, RecorderSettings};
use crate::speech::Span;
use crate::webcam::ClockSpan;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Ends a journal's name where the capture's has `.capture.mp4`.
const SUFFIX: &str = ".capture.journal";

/// Stands for "to the end", which JSON has no number for.
const FOREVER: f64 = 1e9;

/// Everything besides the footage that the finished video depends on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Take {
    pub settings: RecorderSettings,
    pub auto_zoom: bool,
    #[serde(default)]
    pub zoom: crate::zoom_plan::Style,
    pub parts: Vec<Part>,
    /// The camera's file, beside the journal too, and when it was started.
    pub webcam: Option<(PathBuf, f64)>,
    /// These three are by CLOCK_MONOTONIC time, as in `state`.
    pub scenes: Vec<(f64, CameraLayout)>,
    pub retakes: Vec<(f64, Option<f64>)>,
    pub marks: Vec<(f64, String)>,
}

/// One capture file of a recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Part {
    /// Its name; it lies beside the journal.
    pub file: PathBuf,
    /// CLOCK_MONOTONIC time of its first picture, once there is one.
    pub zero: Option<f64>,
    /// Video time at which its screen share broke off, if it did.
    pub keep_sec: Option<f64>,
    /// Video time to leave out. A pause that is still open runs to the end.
    pub cuts: Vec<Span>,
}

impl Part {
    pub fn new(path: &Path, zero: Option<f64>, keep_sec: Option<f64>, cuts: &[Span]) -> Self {
        Self {
            file: path.file_name().map(PathBuf::from).unwrap_or_default(),
            zero,
            keep_sec,
            cuts: cuts.iter().map(|&(a, b)| (a, b.min(FOREVER))).collect(),
        }
    }

    /// The part as the capture would have handed it over.
    fn finished(self, dir: &Path, events: Vec<RecordedZoomEvent>) -> FinishedCapture {
        let path = dir.join(&self.file);
        FinishedCapture {
            cursor: crate::cursor_track::CursorTrack::load(&crate::cursor_track::track_path(&path)).ok(),
            error: None,
            clock: self
                .zero
                .map(|zero| ClockSpan { shift: 0.0, zero, last: self.keep_sec.unwrap_or(f64::INFINITY) })
                .into_iter()
                .collect(),
            keep_sec: self.keep_sec,
            recorded_sec: self.keep_sec.or(events.last().map(|e| f64::from(e.timestamp_sec))),
            zoom_events: events,
            cuts: self.cuts,
            path,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Line {
    /// The take as it is now, in place of what was known before.
    Take(Box<Take>),
    /// More telemetry of one part.
    Cursor(usize, Vec<RecordedZoomEvent>),
    /// Somebody starts to finish the recording.
    Trying,
    /// There was no room for it after all, which says nothing about the
    /// recording.
    NoRoom,
}

/// The journal of a running recording. Dropped, it stays for the next start
/// of the recorder.
pub struct Journal {
    path: PathBuf,
    /// Lines are written by a thread: a busy disk must not hold up the island.
    lines: Option<Sender<Line>>,
    writer: Option<JoinHandle<()>>,
    /// The part whose telemetry is written, and how much of it is.
    written: (usize, usize),
}

impl Journal {
    /// Starts the journal of the recording that goes to `capture`.
    pub fn create(capture: &Path) -> Result<Self> {
        let path = path_for(capture);
        let file = OpenOptions::new().append(true).create_new(true).open(&path).context("cannot write the journal")?;
        lock(&file);
        Ok(Self::writing(path, file))
    }

    fn writing(path: PathBuf, mut file: File) -> Self {
        let (lines, queue) = channel::<Line>();
        let writer = std::thread::spawn(move || {
            for line in queue {
                let _ = append(&mut file, &line);
            }
        });
        Self { path, lines: Some(lines), writer: Some(writer), written: (0, 0) }
    }

    /// Writes down the take as it is now.
    pub fn note(&self, take: Take) {
        self.send(Line::Take(Box::new(take)));
    }

    /// Writes down what is new in the telemetry of part `part`, a second's
    /// worth at a time, or all of it at the end.
    pub fn telemetry(&mut self, part: usize, events: &[RecordedZoomEvent], all: bool) {
        if self.written.0 != part {
            self.written = (part, 0);
        }
        let new = events.get(self.written.1..).unwrap_or_default();
        if !new.is_empty() && (all || new.len() >= 60) {
            self.written.1 = events.len();
            self.send(Line::Cursor(part, new.to_vec()));
        }
    }

    fn send(&self, line: Line) {
        if let Some(lines) = &self.lines {
            let _ = lines.send(line);
        }
    }

    /// Writes down that somebody starts to finish the recording.
    pub fn trying(&self) {
        self.send(Line::Trying);
    }

    /// The last try only failed for want of room, and does not count.
    pub fn no_room(&self) {
        self.send(Line::NoRoom);
    }

    /// The recording is saved, or was not wanted.
    pub fn done(journal: Option<Self>) {
        if let Some(journal) = journal {
            let _ = std::fs::remove_file(&journal.path);
        }
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        drop(self.lines.take());
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// Adds a line. The break comes first, so that whatever a full disk or a
/// crash left of the line before ends there.
fn append(file: &mut File, line: &Line) -> Result<()> {
    let mut json = vec![b'\n'];
    serde_json::to_writer(&mut json, line)?;
    file.write_all(&json)?;
    if !matches!(line, Line::Cursor(..)) {
        // Survives a power cut, like the footage before it.
        file.sync_data()?;
    }
    Ok(())
}

/// Locks `file` for this process; false when another one has it. A disk
/// that knows no locks counts as free.
pub fn lock(file: &File) -> bool {
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    locked || std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock
}

fn path_for(capture: &Path) -> PathBuf {
    capture.with_extension("journal")
}

/// Journals in `dir`, oldest first.
pub fn all_in(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    found.retain(|p| {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // Up to 1.3.0 they were not hidden.
        name.trim_start_matches('.').starts_with("HyperGSR_") && name.ends_with(SUFFIX)
    });
    found.sort();
    found
}

/// A recording that was never finished.
pub struct Unfinished {
    pub journal: Journal,
    /// Where the whole recording's capture was to go.
    pub capture: PathBuf,
    pub settings: RecorderSettings,
    pub auto_zoom: bool,
    pub zoom: crate::zoom_plan::Style,
    pub parts: Vec<FinishedCapture>,
    pub webcam: Option<(PathBuf, f64)>,
    pub scenes: Vec<(f64, CameraLayout)>,
    pub retakes: Vec<(f64, Option<f64>)>,
    pub marks: Vec<(f64, String)>,
    /// Finishing it failed or crashed again and again, or what to cut from
    /// it is not known.
    pub hopeless: bool,
}

/// Takes over the recording of `journal`, unless a recorder still has it or
/// its files are still being written: a capture outlives a crashed recorder
/// for a moment. Waits up to `patience` for that.
pub fn claim(journal: &Path, patience: Duration) -> Option<Unfinished> {
    let mut file = OpenOptions::new().read(true).append(true).open(journal).ok()?;
    // A process that was just started may hold on to it for an instant.
    if !until(patience.min(Duration::from_secs(1)), || lock(&file)) {
        return None;
    }
    let mut text = Vec::new();
    file.read_to_end(&mut text).ok()?;
    let capture = journal.with_extension("mp4");
    let Known { take, events, tries } = read(&text);
    // Some of the tries may only have been cut short by a logout.
    let hopeless = take.is_none() || tries >= 5;
    let take = take.unwrap_or_else(|| Take {
        settings: RecorderSettings::default(),
        auto_zoom: false,
        zoom: Default::default(),
        parts: vec![Part::new(&capture, None, None, &[])],
        webcam: None,
        scenes: Vec::new(),
        retakes: Vec::new(),
        marks: Vec::new(),
    });
    let dir = journal.parent().unwrap_or(Path::new("."));
    let webcam = take.webcam.map(|(file, started)| (dir.join(file), started));
    let files: Vec<PathBuf> =
        take.parts.iter().map(|p| dir.join(&p.file)).chain(webcam.iter().map(|w| w.0.clone())).collect();
    if !until(patience, || !files.iter().any(|f| being_written(f))) {
        return None;
    }
    let mut events = events.into_iter();
    let parts = take.parts.into_iter().map(|p| p.finished(dir, events.next().unwrap_or_default())).collect();
    Some(Unfinished {
        journal: Journal::writing(journal.to_path_buf(), file),
        capture,
        settings: take.settings,
        auto_zoom: take.auto_zoom,
        zoom: take.zoom,
        parts,
        webcam,
        scenes: take.scenes,
        retakes: take.retakes,
        marks: take.marks,
        hopeless,
    })
}

/// Waits for `done`, up to `patience`.
fn until(patience: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + patience;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Bytes left on the disk that `folder` is on.
pub fn free_space(folder: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(folder.as_os_str().as_bytes()).ok()?;
    let mut disk: libc::statvfs = unsafe { std::mem::zeroed() };
    let known = unsafe { libc::statvfs(path.as_ptr(), &mut disk) } == 0;
    known.then(|| disk.f_bavail * disk.f_frsize)
}

/// Whether a program still writes to `file`.
fn being_written(file: &Path) -> bool {
    let Ok(open) = File::open(file) else { return false };
    // The kernel leases a file for reading only while nobody has it open for
    // writing.
    let lease = |kind| unsafe { libc::fcntl(open.as_raw_fd(), libc::F_SETLEASE, kind as libc::c_int) } == 0;
    if lease(libc::F_RDLCK) {
        lease(libc::F_UNLCK);
        return false;
    }
    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    // This disk has no leases. A capture is written to every few seconds.
    open.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e.as_secs() < 15))
}

/// What a journal says.
#[derive(Default)]
struct Known {
    take: Option<Take>,
    /// The telemetry of each part.
    events: Vec<Vec<RecordedZoomEvent>>,
    /// How often somebody tried to finish the recording.
    tries: usize,
}

fn read(journal: &[u8]) -> Known {
    let mut found = Known::default();
    for line in journal.split(|&b| b == b'\n') {
        match serde_json::from_slice(line) {
            Ok(Line::Take(take)) => found.take = Some(*take),
            Ok(Line::Cursor(part, more)) => {
                if found.events.len() <= part {
                    found.events.resize(part + 1, Vec::new());
                }
                found.events[part].extend(more);
            }
            Ok(Line::Trying) => found.tries += 1,
            Ok(Line::NoRoom) => found.tries = found.tries.saturating_sub(1),
            Err(_) => {}
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(t: f32) -> RecordedZoomEvent {
        serde_json::from_value(serde_json::json!({
            "timestamp_sec": t, "center_x": 0.5, "center_y": 0.5, "zoom": 1.0
        }))
        .unwrap()
    }

    fn take(cuts: &[Span]) -> Take {
        let part = Part::new(Path::new("/v/HyperGSR_1.capture.mp4"), Some(100.0), None, cuts);
        Take {
            settings: RecorderSettings { countdown_sec: 7, ..Default::default() },
            auto_zoom: true,
            zoom: Default::default(),
            parts: vec![part],
            webcam: Some(("HyperGSR_1.webcam.mkv".into(), 99.5)),
            scenes: vec![(0.0, CameraLayout::Full)],
            retakes: vec![(107.0, None)],
            marks: vec![(108.0, "good".into())],
        }
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hypergsr-journal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_crashed_recording_is_known_as_it_was() {
        let dir = folder("crash");
        let capture = dir.join("HyperGSR_1.capture.mp4");
        std::fs::write(&capture, "footage").unwrap();
        let mut journal = Journal::create(&capture).unwrap();
        journal.note(take(&[(0.0, 3.0)]));
        // Paused: whatever comes now is private, however it ends.
        journal.note(take(&[(0.0, 3.0), (9.0, f64::INFINITY)]));
        let events: Vec<_> = (0..130).map(|i| event(i as f32)).collect();
        journal.telemetry(0, &events[..10], false);
        journal.telemetry(0, &events[..70], false);
        journal.telemetry(0, &events, true);
        let [path] = &all_in(&dir)[..] else { panic!("one journal") };
        assert!(claim(path, Duration::ZERO).is_none(), "its recorder is still there");
        drop(journal);

        // The last line was cut short.
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"\n{\"Take\":{\"settings\":{\"fps\":60").unwrap();
        // The capture outlives the recorder for a moment.
        let writing = OpenOptions::new().append(true).open(&capture).unwrap();
        assert!(claim(path, Duration::ZERO).is_none(), "the capture is still being written");
        drop(writing);
        let left = claim(path, Duration::from_secs(5)).expect("nobody has it");
        assert_eq!(left.capture, capture);
        assert_eq!((left.settings.countdown_sec, left.auto_zoom), (7, true));
        assert_eq!(left.webcam, Some((dir.join("HyperGSR_1.webcam.mkv"), 99.5)));
        assert_eq!((left.scenes.len(), left.retakes[0].0, left.marks[0].1.as_str()), (1, 107.0, "good"));
        let part = &left.parts[0];
        assert_eq!((part.path.clone(), part.cuts.clone()), (capture, vec![(0.0, 3.0), (9.0, FOREVER)]));
        assert_eq!((part.clock[0].zero, part.clock[0].last), (100.0, f64::INFINITY));
        assert_eq!(part.zoom_events.iter().map(|e| e.timestamp_sec as usize).collect::<Vec<_>>(), (0..130).collect::<Vec<_>>());
        assert!(!left.hopeless);
        // Two recorders do not work on the same one.
        assert!(claim(path, Duration::ZERO).is_none());
        Journal::done(Some(left.journal));
        assert!(all_in(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_recording_that_cannot_be_finished_is_not_tried_forever() {
        let dir = folder("tries");
        let capture = dir.join("HyperGSR_1.capture.mp4");
        Journal::create(&capture).unwrap().note(take(&[]));
        let path = path_for(&capture);
        let claimed = || claim(&path, Duration::from_secs(5)).unwrap();
        for _ in 0..6 {
            let left = claimed();
            left.journal.trying();
            left.journal.no_room();
        }
        for _ in 0..5 {
            let left = claimed();
            assert!(!left.hopeless);
            left.journal.trying();
        }
        assert!(claimed().hopeless);
        std::fs::remove_file(&path).unwrap();
        // Without a single line, nobody knows what was paused.
        drop(Journal::create(&capture).unwrap());
        assert!(claimed().hopeless);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
