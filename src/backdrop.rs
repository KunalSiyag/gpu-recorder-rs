//! What is known about a whole camera recording: the room behind the
//! speaker, to blur it, and where their face is, to keep the picture on it.
//! All of it is worked out on this computer when the video is made. The
//! recorded camera itself stays as it was.

use crate::framing;
use crate::net::{Desk, Net};
use crate::person::{self, Room, Watcher};
use crate::settings::RoomBlur;
use crate::webcam::{self, Picture, WebcamClip};
use crossbeam_channel::{bounded, Receiver, Sender};
use parking_lot::Mutex;
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, OnceLock};

struct Networks {
    person: Net,
    faces: Net,
}

fn networks() -> Option<&'static Networks> {
    static READ: OnceLock<Option<Networks>> = OnceLock::new();
    let read = || {
        anyhow::Ok(Networks {
            person: Net::read(include_bytes!("../assets/models/selfie_segmentation.onnx"))?,
            faces: Net::read(include_bytes!("../assets/models/face_detection_yunet_2023mar.onnx"))?,
        })
    };
    READ.get_or_init(|| read().map_err(|err| eprintln!("[HyperGSR] {err:#}")).ok()).as_ref()
}

/// Faces in one picture, largest first, with how sure each is.
pub fn faces(picture: &Picture, desk: &mut Desk) -> Vec<(framing::Face, f32)> {
    networks().map_or_else(Vec::new, |nets| framing::faces(&nets.faces, picture.nv12(), desk))
}

/// What was learned from a camera recording.
#[derive(Clone, Default)]
struct Known {
    faces: Option<Arc<framing::Path>>,
    room: Option<Arc<Option<Room>>>,
}

/// A recording, wherever its file is moved to: its place on the disk, size, and
/// time. And whether it is looked at mirrored.
type Mirrored = ([u64; 3], [i64; 2], bool);

fn identity(clip: &WebcamClip) -> Option<Mirrored> {
    let file = std::fs::metadata(&clip.path).ok()?;
    Some(([file.dev(), file.ino(), file.len()], [file.mtime(), file.mtime_nsec()], clip.mirror))
}

/// Looks through a recording for the speaker's face, the room, or both: in the
/// same pictures, because decoding them takes the longest. Saving, the editor,
/// and each export ask for the same, so the last few answers are kept.
fn study(clip: &WebcamClip, faces: bool, room: bool) -> Known {
    static KNOWN: Mutex<Vec<(Mirrored, Known)>> = Mutex::new(Vec::new());
    let Some(key) = identity(clip) else { return Known::default() };
    // Whoever asks while another one is at it waits for that one.
    let mut all = KNOWN.lock();
    let mut known = all.iter().find(|(k, _)| *k == key).map(|(_, known)| known.clone()).unwrap_or_default();
    let (faces, room) = (faces && known.faces.is_none(), room && known.room.is_none());
    if faces || room {
        let learned = learn(clip, faces, room).inspect_err(|err| eprintln!("[HyperGSR] cannot look through the webcam: {err:#}"));
        let (path, seen, all_of_it) = learned.unwrap_or_default();
        known.faces = known.faces.or(faces.then(|| Arc::new(path)));
        known.room = known.room.or(room.then(|| Arc::new(seen)));
        if !all_of_it {
            // Good enough for now, but the next time may see more.
            return known;
        }
    }
    all.retain(|(k, _)| *k != key);
    all.insert(0, (key, known.clone()));
    all.truncate(2);
    known
}

/// Where the faces are, what the room looks like, and whether all of the clip
/// was seen.
fn learn(clip: &WebcamClip, faces: bool, room: bool) -> anyhow::Result<(framing::Path, Option<Room>, bool)> {
    /// Pictures the room is learned from.
    const ENOUGH: f64 = 60.0;
    let Some(nets) = networks() else { return Ok((Default::default(), None, true)) };
    let info = crate::ffmpeg::probe_video(&clip.path)?;
    let apart = info.duration_sec / ENOUGH;
    // Faces are looked for every second, which would be too often for the room.
    let (apart, nth) = if faces { (0.0, apart.ceil().max(1.0) as usize) } else { (apart, 1) };
    let (seen, all_of_it) = webcam::glance(clip, &info, apart, |n, picture, desk| {
        let found = if faces { framing::faces(&nets.faces, picture.nv12(), desk) } else { Vec::new() };
        let look = (room && n % nth == 0).then(|| person::look(&nets.person, picture.nv12(), desk));
        (found, look)
    })?;
    let (found, looks): (Vec<_>, Vec<_>) = seen.into_iter().map(|(t, (found, look))| ((t, found), look)).unzip();
    if !all_of_it {
        eprintln!("[HyperGSR] only a part of the webcam could be looked through");
    }
    Ok((framing::Path::new(&found), Room::from_looks(&looks.into_iter().flatten().collect::<Vec<_>>()), all_of_it))
}

/// Where the speaker's face is, over the whole recording.
pub fn face_path(clip: &WebcamClip) -> Arc<framing::Path> {
    study(clip, true, clip.blur != RoomBlur::Off).faces.unwrap_or_default()
}

/// The room of a recording, as far as it can be seen in it.
pub fn room(clip: &WebcamClip) -> Arc<Option<Room>> {
    study(clip, clip.follow, true).room.unwrap_or_default()
}

/// Learns beforehand what drawing `clip` takes, on another thread.
pub fn get_to_know(clip: &WebcamClip) {
    let (clip, blurred) = (clip.clone(), clip.blur != RoomBlur::Off);
    if clip.follow || blurred {
        std::thread::spawn(move || study(&clip, clip.follow, blurred));
    }
}

/// Blurs the room behind the speaker.
pub struct Backdrop {
    net: &'static Net,
    room: Arc<Option<Room>>,
    /// Radius of the blur as a share of the picture's height.
    strength: f32,
}

impl Backdrop {
    /// For the pictures of `clip`, unless its room is not to be blurred.
    pub fn new(clip: &WebcamClip) -> Option<Self> {
        let strength = strength(clip.blur)?;
        let net = &networks()?.person;
        Some(Self { net, room: room(clip), strength })
    }

    fn watcher(&self) -> Watcher {
        Watcher::new((*self.room).clone())
    }

    /// Blurs picture `number` in its turn: the outline is steadier when the
    /// picture before is known.
    pub fn blur_next(&self, picture: &mut Picture, number: usize, turn: Turn, desk: &mut Desk) {
        let look = person::look(self.net, picture.nv12(), desk);
        // None comes for the first one, or if the one before failed.
        let (mut watcher, last) = turn.before.recv().unwrap_or_else(|_| (self.watcher(), number));
        if number - last > 3 {
            watcher.cut();
        }
        let mask = watcher.outline(look);
        let _ = turn.after.send((watcher, number));
        blur_around(picture, &mask, self.strength);
    }
}

fn blur_around(picture: &mut Picture, mask: &[f32], strength: f32) {
    let size = (picture.w, picture.h);
    let (luma, chroma) = picture.planes_mut();
    person::blur_room(luma, chroma, size, mask, strength);
}

fn strength(blur: RoomBlur) -> Option<f32> {
    match blur {
        RoomBlur::Off => None,
        RoomBlur::Soft => Some(0.022),
        RoomBlur::Strong => Some(0.045),
    }
}

/// Who watches the outline, and the picture they saw last.
type Watch = (Watcher, usize);

/// Pictures are worked on several at a time, but their outlines one after
/// the other: each gets the watcher from the one before and hands it on.
pub struct Turn {
    before: Receiver<Watch>,
    after: Sender<Watch>,
}

/// Deals out the turns.
pub struct Turns(Receiver<Watch>);

impl Default for Turns {
    fn default() -> Self {
        // Nobody is before the first one.
        Self(bounded(1).1)
    }
}

impl Turns {
    pub fn deal(&mut self) -> Turn {
        let (after, next) = bounded(1);
        Turn { before: std::mem::replace(&mut self.0, next), after }
    }
}

/// Blurs the room in pictures as they come: live, or where the editor is. It
/// gets to know the room on the way, unless it is told.
pub struct LiveBackdrop {
    net: &'static Net,
    strength: f32,
    watcher: Watcher,
    /// The number of the last picture of a recording.
    last: usize,
    desk: Desk,
}

impl LiveBackdrop {
    pub fn new(blur: RoomBlur) -> Option<Self> {
        let (strength, net) = (strength(blur)?, &networks()?.person);
        Some(Self { net, strength, watcher: Watcher::default(), last: 0, desk: Desk::default() })
    }

    /// For a recording whose [`room`] is known.
    pub fn know(&mut self, room: &Option<Room>) {
        self.watcher = Watcher::new(room.clone());
    }

    /// Blurs the next live picture.
    pub fn blur(&mut self, picture: &mut Picture) {
        let mask = self.watcher.outline(person::look(self.net, picture.nv12(), &mut self.desk));
        blur_around(picture, &mask, self.strength);
    }

    /// Blurs picture `number` of a recording, whichever was the last one.
    pub fn blur_number(&mut self, number: usize, picture: &mut Picture) {
        if !(self.last..=self.last + 3).contains(&number) {
            self.watcher.cut();
        }
        self.last = number;
        self.blur(picture);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_watcher_is_handed_on_and_a_lost_picture_stops_nobody() {
        let mut turns = Turns::default();
        let [first, second, third] = std::array::from_fn(|_| turns.deal());
        // Nobody is before the first one, so it brings its own.
        assert!(first.before.recv().is_err());
        first.after.send((Watcher::default(), 7)).unwrap();
        assert_eq!(second.before.recv().unwrap().1, 7);
        // Work on the second one fails.
        drop(second);
        assert!(third.before.recv().is_err());
    }

    #[test]
    fn the_networks_are_complete() {
        assert!(networks().is_some());
    }

    #[test]
    fn a_recording_is_looked_through_once() {
        let dir = std::env::temp_dir().join(format!("hypergsr-study-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let made = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=30:duration=2"])
            .args(["-pix_fmt", "yuv420p", "-g", "30"])
            .arg(dir.join("a.mkv"))
            .status();
        assert!(made.unwrap().success());
        let clip = |name: &str, mirror| WebcamClip {
            path: dir.join(name),
            start: 0.0,
            clock: Vec::new(),
            corner: Default::default(),
            size: 0.2,
            scenes: Vec::new(),
            mirror,
            blur: RoomBlur::Soft,
            follow: true,
        };
        // The room is learned on the way, and nothing is forgotten when the file is moved.
        let (faces, seen) = (face_path(&clip("a.mkv", true)), room(&clip("a.mkv", true)));
        std::fs::rename(dir.join("a.mkv"), dir.join("b.mkv")).unwrap();
        assert!(Arc::ptr_eq(&faces, &face_path(&clip("b.mkv", true))));
        assert!(Arc::ptr_eq(&seen, &room(&clip("b.mkv", true))));
        // Mirrored, everything is elsewhere.
        assert!(!Arc::ptr_eq(&faces, &face_path(&clip("b.mkv", false))));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
