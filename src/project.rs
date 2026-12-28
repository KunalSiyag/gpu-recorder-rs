//! Recent recordings, kept re-renderable: the raw capture next to the
//! render job that made the saved video (telemetry, cursor track, cuts,
//! effects). The editor re-renders from it with a trim, another shape, or
//! another format. The oldest projects are deleted to stay within a few
//! recordings and a disk budget.

use crate::speech::{Pace, Span};
use crate::studio_render::RenderJob;
use crate::transcribe::Phrase;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

/// How many recordings stay editable, and how much disk they may use.
const KEEP: usize = 5;
const MAX_BYTES: u64 = 6 << 30;

/// A kept recording.
#[derive(Clone, Serialize, Deserialize)]
pub struct Project {
    /// The render that made the saved video, reading the kept capture.
    pub job: RenderJob,
    /// Whether the telemetry can steer a zoom (a window recorded without
    /// its own cursor track cannot).
    pub zoomable: bool,
    /// The cuts of `job` that stay cut: the countdown and pauses. All of
    /// them, in projects from before other cuts were made.
    #[serde(default)]
    pub removed: Option<Vec<Span>>,
    /// Those that can be undone: retaken lines and long gaps.
    #[serde(default)]
    pub edits: Vec<Span>,
    /// The retaken lines among them, in take time (see `edit`), and what
    /// pauses were shortened to.
    #[serde(default)]
    pub dropped: Vec<Span>,
    #[serde(default)]
    pub pace: Pace,
    /// Moments marked while recording, in take time.
    #[serde(default)]
    pub marks: Vec<(f64, String)>,
    /// What is said, in take time, if all of it was transcribed live.
    #[serde(default)]
    pub transcript: Option<Vec<Phrase>>,
}

impl Project {
    pub fn removed(&self) -> &[Span] {
        self.removed.as_deref().unwrap_or(&self.job.cuts)
    }
}

const CAPTURE: &str = "capture.mp4";
const WEBCAM: &str = "webcam.mkv";
const JOB: &str = "project.json";

/// Where the project of `output` may be: with the other caches, or in a
/// hidden folder beside the video. Moving a capture takes no time, but only
/// works within one disk, and in a Flatpak the video folder counts as another.
fn roots(output: &Path) -> Vec<PathBuf> {
    let mut roots = vec![crate::bundled::cache_dir().join("projects")];
    roots.extend(output.parent().map(|folder| folder.join(".hypergsr/projects")));
    roots
}

/// Whether recordings are kept for the editor (`HYPERGSR_KEEP_PROJECTS=0`
/// turns it off).
pub fn enabled() -> bool {
    std::env::var("HYPERGSR_KEEP_PROJECTS").as_deref() != Ok("0")
}

/// Keeps the project's capture and camera for editing its output, moving
/// the files. Returns whether it could.
pub fn keep(project: &Project) -> bool {
    enabled()
        && roots(&project.job.output).iter().any(|root| {
            let kept = keep_in(root, project);
            prune(root, KEEP, MAX_BYTES);
            kept.is_ok()
        })
}

fn keep_in(root: &Path, project: &Project) -> Result<()> {
    let stem = project.job.output.file_stem().context("no file name")?;
    let dir = root.join(stem);
    std::fs::create_dir_all(&dir)?;
    let kept = write_to(&dir, project);
    if kept.is_err() {
        // Only what is empty goes.
        let _ = std::fs::remove_file(dir.join(JOB));
        let _ = std::fs::remove_dir(&dir);
        let _ = std::fs::remove_dir(root).and_then(|_| std::fs::remove_dir(root.parent().unwrap_or(root)));
    }
    kept
}

fn write_to(dir: &Path, project: &Project) -> Result<()> {
    let job = &project.job;
    let mut saved = job.clone();
    saved.capture = PathBuf::from(CAPTURE);
    if let Some(cam) = &mut saved.webcam {
        cam.path = PathBuf::from(WEBCAM);
    }
    // JSON has no infinity; a cut to the end becomes one far past it.
    let mut kept = project.clone();
    for cut in saved.cuts.iter_mut().chain(&mut kept.edits).chain(kept.removed.iter_mut().flatten()) {
        cut.1 = cut.1.min(1e9);
    }
    for span in saved.webcam.iter_mut().flat_map(|c| c.clock.iter_mut()) {
        span.last = span.last.min(1e9);
    }
    // The footage moves last: until then it is where a retry looks for it.
    std::fs::write(dir.join(JOB), serde_json::to_vec(&Project { job: saved, ..kept })?)?;
    if let Some(cam) = &job.webcam {
        std::fs::rename(&cam.path, dir.join(WEBCAM))?;
    }
    if let Err(err) = std::fs::rename(&job.capture, dir.join(CAPTURE)) {
        if let Some(cam) = &job.webcam {
            let _ = std::fs::rename(dir.join(WEBCAM), &cam.path);
        }
        return Err(err.into());
    }
    Ok(())
}

/// How `output` was made, pointing at its kept capture.
pub fn find(output: &Path) -> Option<Project> {
    let stem = output.file_stem()?;
    roots(output).iter().find_map(|root| find_in(&root.join(stem), output))
}

fn find_in(dir: &Path, output: &Path) -> Option<Project> {
    let mut project: Project = serde_json::from_slice(&std::fs::read(dir.join(JOB)).ok()?).ok()?;
    if project.job.output.file_name() != output.file_name() {
        return None;
    }
    project.job.capture = dir.join(CAPTURE);
    // Shared by all who read it; `delete` asks for it alone.
    let footage = File::open(&project.job.capture).ok()?;
    unsafe { libc::flock(footage.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    project.job.held = Some(Arc::new(footage));
    if let Some(cam) = &mut project.job.webcam {
        cam.path = dir.join(WEBCAM);
    }
    if project.job.webcam.as_ref().is_some_and(|c| !c.path.is_file()) {
        project.job.webcam = None;
    }
    Some(project)
}

/// Projects in `root`, newest first: when they were made, their size, and
/// where they are.
fn list(root: &Path) -> Vec<(SystemTime, u64, PathBuf)> {
    let size = |file: PathBuf| std::fs::metadata(file).map_or(0, |m| m.len());
    let mut projects: Vec<_> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let path = e.path();
            let time = e.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
            (time, size(path.join(CAPTURE)) + size(path.join(WEBCAM)), path)
        })
        .collect();
    projects.sort_by_key(|p| std::cmp::Reverse(p.0));
    projects
}

/// Deletes the project in `dir`, unless an editor or an export still reads it.
fn delete(dir: &Path) {
    let footage = File::open(dir.join(CAPTURE));
    if footage.as_ref().map_or(true, crate::journal::lock) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Deletes the oldest projects beyond `keep` or `max_bytes`.
fn prune(root: &Path, keep: usize, max_bytes: u64) {
    let (mut kept, mut used) = (0, 0u64);
    for (time, size, path) in list(root) {
        if !path.join(CAPTURE).exists() {
            // Being made right now, or never finished.
            if time.elapsed().is_ok_and(|age| age.as_secs() > 3600) {
                let _ = std::fs::remove_dir_all(path);
            }
            continue;
        }
        used += size;
        if kept >= keep || (kept > 0 && used > max_bytes) {
            delete(&path);
        }
        kept += 1;
    }
}

/// Deletes old projects, the oldest first, until `bytes` are free for
/// `output`: a new recording is worth more than editing an old one again.
pub fn make_room(output: &Path, bytes: u64) {
    let Some(folder) = output.parent() else { return };
    let disk = |path: &Path| std::fs::metadata(path).map(|m| m.dev()).ok();
    for root in roots(output).iter().filter(|root| disk(root) == disk(folder)) {
        for (_, _, path) in list(root).into_iter().rev() {
            if crate::journal::free_space(folder).is_none_or(|free| free >= bytes) {
                return;
            }
            delete(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Aspect, BackgroundSettings, ExportFormat, Quality};

    fn job(capture: PathBuf, output: &str) -> RenderJob {
        RenderJob {
            capture,
            output: PathBuf::from(output),
            events: Vec::new(),
            auto_zoom: true,
            zoom: Default::default(),
            region: None,
            background: BackgroundSettings::default(),
            quality: Quality::High,
            fps: 60,
            cursor: None,
            cursor_scale: 1.0,
            click_ripples: true,
            cuts: vec![(0.0, 3.0), (9.0, f64::INFINITY)],
            aspect: Aspect::Original,
            format: ExportFormat::Mp4,
            webcam: None,
            level_voice: false,
            held: None,
        }
    }

    #[test]
    fn kept_projects_round_trip_and_old_ones_are_pruned() {
        let base = std::env::temp_dir().join(format!("hypergsr-projects-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        for n in 0..3 {
            let capture = base.join(format!("c{n}.capture.mp4"));
            std::fs::write(&capture, vec![0u8; 100]).unwrap();
            let project = Project {
                job: job(capture.clone(), &format!("/v/HyperGSR_{n}.mp4")),
                zoomable: true,
                removed: Some(vec![(0.0, 3.0)]),
                edits: vec![(9.0, f64::INFINITY)],
                dropped: vec![(4.0, 5.0)],
                pace: Pace::Tight,
                marks: vec![(2.5, "good take".into())],
                transcript: None,
            };
            keep_in(&base.join("p"), &project).unwrap();
            assert!(!capture.exists(), "moved");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let found = find_in(&base.join("p/HyperGSR_2"), Path::new("/v/HyperGSR_2.mp4")).expect("found");
        assert_eq!(found.removed(), &[(0.0, 3.0)]);
        assert_eq!((found.edits[0].0, found.pace, found.marks[0].0), (9.0, Pace::Tight, 2.5));
        // A project from before edits were kept apart.
        let mut old = serde_json::to_value(&found).unwrap();
        for key in ["removed", "edits", "dropped", "pace", "marks"] {
            old.as_object_mut().unwrap().remove(key);
        }
        let old: Project = serde_json::from_value(old).unwrap();
        assert_eq!(old.removed().len(), old.job.cuts.len());
        let found = found.job;
        assert_eq!(found.capture, base.join("p/HyperGSR_2").join(CAPTURE));
        assert_eq!(found.cuts[1].0, 9.0);
        assert!(found.cuts[1].1 >= 1e9);
        assert!(find_in(&base.join("p/HyperGSR_2"), Path::new("/v/other.mp4")).is_none());

        // The oldest is open in the editor.
        let open = find_in(&base.join("p/HyperGSR_0"), Path::new("/v/HyperGSR_0.mp4")).expect("found");
        let exported = RenderJob { cuts: Vec::new(), ..open.job.clone() };
        drop(open);
        prune(&base.join("p"), 2, u64::MAX);
        assert!(exported.capture.exists(), "an export still reads it");
        drop(exported);
        prune(&base.join("p"), 2, u64::MAX);
        assert!(!base.join("p/HyperGSR_0").exists());
        assert!(base.join("p/HyperGSR_2").exists());
        // Over budget, only the newest stays.
        prune(&base.join("p"), 5, 150);
        assert!(!base.join("p/HyperGSR_1").exists());
        assert!(base.join("p/HyperGSR_2").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
