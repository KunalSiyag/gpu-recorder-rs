//! Whether something small goes on in one place of the picture, such as
//! someone typing. The pointer rests then, and keys are never read, but the
//! recording shows it: its keyframes, one every two seconds, are compared at
//! a small size.

use std::io::Read;
use std::path::Path;
use std::process::Stdio;

/// The picture is compared in this many cells.
const COLS: usize = 160;
const ROWS: usize = 90;
const STEP_SEC: f64 = 2.0;
/// Brightness steps by which a cell must change to count.
const CHANGE: u8 = 8;
/// A blinking text cursor or a clock changes fewer cells than this.
const LEAST: usize = 4;
/// With this many changed cells, the picture changes all over.
const EVERYWHERE: usize = COLS * ROWS / 8;

/// The cells that changed in each two seconds of a recording.
#[derive(Debug, Default)]
pub struct Changes {
    steps: Vec<Vec<u16>>,
}

impl Changes {
    /// Reads `capture`, which takes about a second for ten minutes of it.
    /// Without a readable picture, nothing ever changes.
    pub fn read(capture: &Path) -> Self {
        let filter = format!("fps=1/{STEP_SEC},scale={COLS}:{ROWS}:flags=area,format=gray");
        let child = crate::ffmpeg::command()
            .args(["-loglevel", "error", "-discard", "nokey"])
            .args(crate::ffmpeg::KEEP_FILTERS)
            .arg("-i")
            .arg(capture)
            .args(["-map", "0:v:0", "-vf", &filter, "-f", "rawvideo", "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else { return Self::default() };
        let mut changes = Self::default();
        if let Some(mut pictures) = child.stdout.take() {
            let (mut before, mut now) = (vec![0u8; COLS * ROWS], vec![0u8; COLS * ROWS]);
            if pictures.read_exact(&mut before).is_ok() {
                while pictures.read_exact(&mut now).is_ok() {
                    changes.push(&before, &now);
                    std::mem::swap(&mut before, &mut now);
                }
            }
        }
        let _ = child.wait();
        changes
    }

    fn push(&mut self, before: &[u8], now: &[u8]) {
        let differs = |(i, (a, b)): (usize, (&u8, &u8))| (a.abs_diff(*b) > CHANGE).then_some(i as u16);
        self.steps.push(before.iter().zip(now).enumerate().filter_map(differs).take(EVERYWHERE).collect());
    }

    /// Whether something goes on at `t` seconds of video inside the view
    /// (left, top, and size in parts of the picture) and hardly anywhere
    /// else. A single change, a message that fades, is not enough.
    pub fn go_on_in(&self, t: f64, view: (f32, f32, f32)) -> bool {
        let step = (t.max(0.0) / STEP_SEC) as usize;
        self.only_in(step, view) && (self.only_in(step + 1, view) || step > 0 && self.only_in(step - 1, view))
    }

    fn only_in(&self, step: usize, (x, y, w): (f32, f32, f32)) -> bool {
        let Some(cells) = self.steps.get(step) else { return false };
        let inside = |&&cell: &&u16| {
            let (col, row) = (cell as usize % COLS, cell as usize / COLS);
            let (cx, cy) = ((col as f32 + 0.5) / COLS as f32, (row as f32 + 0.5) / ROWS as f32);
            cx >= x && cx <= x + w && cy >= y && cy <= y + w
        };
        let there = cells.iter().filter(inside).count();
        cells.len() < EVERYWHERE && there >= LEAST && (cells.len() - there) * 4 <= there + 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Changes from one picture to the next, given the cells that differ.
    fn changes(steps: &[Vec<(usize, usize)>]) -> Changes {
        let mut changes = Changes::default();
        for cells in steps {
            let before = vec![200u8; COLS * ROWS];
            let mut now = before.clone();
            cells.iter().for_each(|(col, row)| now[row * COLS + col] = 150);
            changes.push(&before, &now);
        }
        changes
    }

    #[test]
    fn typing_is_told_from_reading_and_from_a_new_page() {
        let line: Vec<_> = (40..52).map(|col| (col, 30)).collect();
        let caret = vec![(40, 30), (40, 31)];
        let page: Vec<_> = (0..COLS * ROWS).step_by(3).map(|i| (i % COLS, i / COLS)).collect();
        let elsewhere = (120..150).map(|col| (col, 80)).collect();
        let and_a_clock = [line.clone(), vec![(150, 1), (151, 1)]].concat();
        let view = (0.1, 0.1, 0.5);
        let on = |steps: &[Vec<_>]| -> Vec<bool> {
            let c = changes(steps);
            (0..=steps.len()).map(|step| c.go_on_in(step as f64 * 2.0 + 0.5, view)).collect()
        };
        assert_eq!(on(&[line.clone(), and_a_clock, caret.clone(), caret]), [true, true, false, false, false]);
        assert_eq!(on(&[page.clone(), page, elsewhere, line, vec![]]), [false; 6]);
    }
}
