//! Scenes: how the camera and the screen share the picture, and how one
//! arrangement turns into the next.
//!
//! A recording keeps a list of `(video time, layout)` changes. For each
//! output frame [`Stage::pose_at`] gives where the camera sits and how far the
//! screen has moved into its split-view place, eased between layouts.

use crate::backgrounds::ContentRect;
use crate::settings::{CameraLayout, Webcam};

/// How long the move from one layout to the next takes.
pub const TRANSITION_SEC: f64 = 0.5;

/// Layout changes in time order: from `.0` seconds of video time on, `.1`.
pub type Scenes = Vec<(f64, CameraLayout)>;

/// Where and how the camera is drawn on one frame, in output pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub radius: f32,
    /// Width of the light ring around the picture.
    pub ring: f32,
    /// Strength of the drop shadow (0..=1).
    pub shadow: f32,
    /// Opacity of the camera as a whole.
    pub alpha: f32,
    /// 0: the screen sits where it does without a split; 1: beside or above
    /// the camera.
    pub split: f32,
}

impl Pose {
    fn lerp(a: Pose, b: Pose, k: f32) -> Pose {
        let m = |a: f32, b: f32| a + (b - a) * k;
        Pose {
            x: m(a.x, b.x),
            y: m(a.y, b.y),
            w: m(a.w, b.w),
            h: m(a.h, b.h),
            radius: m(a.radius, b.radius),
            ring: m(a.ring, b.ring),
            shadow: m(a.shadow, b.shadow),
            alpha: m(a.alpha, b.alpha),
            split: m(a.split, b.split),
        }
    }

    /// The camera hides everything else on a `w` x `h` frame.
    pub fn covers(&self, w: usize, h: usize) -> bool {
        self.alpha >= 0.999
            && self.radius < 0.5
            && self.x <= 0.01
            && self.y <= 0.01
            && self.x + self.w >= w as f32 - 0.01
            && self.y + self.h >= h as f32 - 0.01
    }
}

/// Slow at both ends, with no jump in speed or acceleration.
fn ease(k: f64) -> f32 {
    let k = k.clamp(0.0, 1.0);
    (k * k * k * (k * (k * 6.0 - 15.0) + 10.0)) as f32
}

fn even(v: f32) -> usize {
    ((v / 2.0).round().max(1.0) as usize) * 2
}

/// The output frame and the user's choices the layouts are measured from.
#[derive(Debug, Clone, Copy)]
pub struct Stage {
    pub w: usize,
    pub h: usize,
    pub corner: Webcam,
    /// Bubble diameter as a fraction of the output's shorter side.
    pub size: f32,
}

impl Stage {
    fn short(&self) -> f32 {
        self.w.min(self.h) as f32
    }

    /// Side by side on wide outputs, stacked on square and vertical ones.
    fn side_by_side(&self) -> bool {
        self.w as f32 > self.h as f32 * 1.1
    }

    fn gap(&self) -> f32 {
        even(self.short() * 0.03) as f32
    }

    /// Camera panel of the split view.
    fn split_camera(&self) -> (f32, f32, f32, f32) {
        let (w, h, gap) = (self.w as f32, self.h as f32, self.gap());
        if self.side_by_side() {
            let cam_w = even(w * 0.29) as f32;
            let x = if self.corner == Webcam::Left { gap } else { w - gap - cam_w };
            (x, gap, cam_w, h - 2.0 * gap)
        } else {
            // The screen keeps its own shape on top; the camera gets the rest,
            // which is always at least a third of the height.
            let cam_h = even((h - 3.0 * gap - (w - 2.0 * gap) * 9.0 / 16.0).max(h * 0.34)) as f32;
            (gap, h - gap - cam_h, w - 2.0 * gap, cam_h)
        }
    }

    /// Where a `src`-sized screen recording goes in the split view.
    pub fn split_screen(&self, src: (usize, usize)) -> ContentRect {
        let (w, h, gap) = (self.w as f32, self.h as f32, self.gap());
        let (cx, cy, cw, _) = self.split_camera();
        let (ax, ay, aw, ah) = if self.side_by_side() {
            let x = if self.corner == Webcam::Left { cx + cw + gap } else { gap };
            (x, gap, w - 3.0 * gap - cw, h - 2.0 * gap)
        } else {
            (gap, gap, w - 2.0 * gap, cy - 2.0 * gap)
        };
        let scale = (aw / src.0.max(1) as f32).min(ah / src.1.max(1) as f32);
        let (rw, rh) = (even(src.0 as f32 * scale).min(even(aw)), even(src.1 as f32 * scale).min(even(ah)));
        ContentRect {
            x: (ax + (aw - rw as f32) / 2.0).round() as usize & !1,
            y: (ay + (ah - rh as f32) / 2.0).round() as usize & !1,
            w: rw,
            h: rh,
            radius: (rw.min(rh) as f32 * 0.025).round() as usize,
        }
    }

    /// The still pose of `layout`. A hidden camera has no place of its own,
    /// so it fades where it is: see [`Stage::pose_at`].
    pub fn pose(&self, layout: CameraLayout) -> Pose {
        let (w, h, short) = (self.w as f32, self.h as f32, self.short());
        let margin = (short * 0.04).round();
        let at_corner = |cw: f32| if self.corner == Webcam::Left { margin } else { w - margin - cw };
        match layout {
            CameraLayout::Bubble | CameraLayout::Hidden => {
                let d = even(short * self.size.clamp(0.1, 0.4)).max(16) as f32;
                Pose {
                    x: at_corner(d),
                    y: h - margin - d,
                    w: d,
                    h: d,
                    radius: d / 2.0,
                    ring: (d * 0.022).max(2.0),
                    shadow: 1.0,
                    alpha: if layout == CameraLayout::Hidden { 0.0 } else { 1.0 },
                    split: 0.0,
                }
            }
            CameraLayout::Card => {
                let ch = even(short * self.size.clamp(0.1, 0.4) * 1.3) as f32;
                let cw = even((ch * 4.0 / 3.0).min(w - 2.0 * margin)) as f32;
                Pose {
                    x: at_corner(cw),
                    y: h - margin - ch,
                    w: cw,
                    h: ch,
                    radius: (ch * 0.09).round(),
                    ring: 0.0,
                    shadow: 1.0,
                    alpha: 1.0,
                    split: 0.0,
                }
            }
            CameraLayout::Split => {
                let (x, y, cw, ch) = self.split_camera();
                Pose { x, y, w: cw, h: ch, radius: (short * 0.022).round(), ring: 0.0, shadow: 0.6, alpha: 1.0, split: 1.0 }
            }
            CameraLayout::Full => {
                Pose { x: 0.0, y: 0.0, w, h, radius: 0.0, ring: 0.0, shadow: 0.0, alpha: 1.0, split: 0.0 }
            }
        }
    }

    /// The pose at video time `t`, moving between layouts after each change.
    pub fn pose_at(&self, scenes: &[(f64, CameraLayout)], t: f64) -> Pose {
        let n = scenes.partition_point(|s| s.0 <= t);
        // Before the first change the first layout already holds.
        let Some(&(_, first)) = scenes.first() else { return self.pose(CameraLayout::Bubble) };
        if n <= 1 {
            return self.pose(first);
        }
        self.settling(&scenes[..n], t)
    }

    /// `scenes` is not empty and its last change is at or before `t`. A
    /// change that interrupts a move starts from wherever that move was.
    fn settling(&self, scenes: &[(f64, CameraLayout)], t: f64) -> Pose {
        let (&(at, layout), before) = scenes.split_last().expect("a scene");
        let k = (t - at) / TRANSITION_SEC;
        if before.is_empty() || (k >= 1.0 && layout != CameraLayout::Hidden) {
            return self.pose(layout);
        }
        let from = self.settling(before, at);
        match layout {
            CameraLayout::Hidden => {
                let gone = Pose { alpha: 0.0, split: 0.0, ..from };
                Pose::lerp(from, gone, ease(k))
            }
            // A hidden camera comes back in its new place, not from the old one.
            _ if from.alpha <= 0.001 => {
                let to = self.pose(layout);
                Pose::lerp(Pose { alpha: 0.0, split: from.split, ..to }, to, ease(k))
            }
            _ => Pose::lerp(from, self.pose(layout), ease(k)),
        }
    }
}

/// `scenes` with the layout from `t` on set to `layout`, up to the next
/// change after `t`. Changes that change nothing are dropped.
pub fn set_from(scenes: &[(f64, CameraLayout)], t: f64, layout: CameraLayout) -> Scenes {
    let mut out: Scenes = scenes.iter().copied().filter(|s| (s.0 - t).abs() > 0.05).collect();
    out.push((t, layout));
    normalized(out)
}

/// Sorted by time and without changes to the layout already showing.
pub fn normalized(mut scenes: Scenes) -> Scenes {
    scenes.sort_by(|a, b| a.0.total_cmp(&b.0));
    // Of several changes at one moment, the last one made holds.
    let mut kept = Scenes::with_capacity(scenes.len());
    for scene in scenes {
        match kept.last_mut() {
            Some(last) if last.0 == scene.0 => *last = scene,
            _ => kept.push(scene),
        }
    }
    let mut scenes = kept;
    scenes.dedup_by(|next, prev| next.1 == prev.1);
    scenes
}

/// The layout showing at `t`.
pub fn layout_at(scenes: &[(f64, CameraLayout)], t: f64) -> CameraLayout {
    let n = scenes.partition_point(|s| s.0 <= t).max(1);
    scenes.get(n - 1).map_or(CameraLayout::Bubble, |s| s.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use CameraLayout::*;

    fn stage(w: usize, h: usize) -> Stage {
        Stage { w, h, corner: Webcam::Right, size: 0.24 }
    }

    #[test]
    fn every_layout_stays_inside_every_output_shape() {
        for (w, h) in [(1920, 1080), (1080, 1920), (1080, 1080), (1366, 768), (640, 360)] {
            for corner in [Webcam::Left, Webcam::Right] {
                for size in [0.1, 0.24, 0.4] {
                    let s = Stage { w, h, corner, size };
                    for layout in [Bubble, Card, Split, Full, Hidden] {
                        let p = s.pose(layout);
                        assert!(p.x >= 0.0 && p.y >= 0.0 && p.w > 0.0 && p.h > 0.0, "{w}x{h} {layout:?} {p:?}");
                        assert!(p.x + p.w <= w as f32 && p.y + p.h <= h as f32, "{w}x{h} {layout:?} {p:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_split_never_covers_the_screen() {
        for (w, h) in [(1920, 1080), (1080, 1920), (1080, 1080), (1366, 768)] {
            for corner in [Webcam::Left, Webcam::Right] {
                for src in [(1920, 1080), (1080, 1920), (3440, 1440), (800, 600)] {
                    let s = Stage { w, h, corner, size: 0.24 };
                    let (p, r) = (s.pose(Split), s.split_screen(src));
                    assert!(r.x + r.w <= w && r.y + r.h <= h, "{r:?}");
                    assert!([r.x, r.y, r.w, r.h].iter().all(|v| v % 2 == 0), "{r:?}");
                    let apart = (r.x + r.w) as f32 <= p.x
                        || p.x + p.w <= r.x as f32
                        || (r.y + r.h) as f32 <= p.y
                        || p.y + p.h <= r.y as f32;
                    assert!(apart, "{w}x{h} {src:?}: camera {p:?} over screen {r:?}");
                }
            }
        }
    }

    #[test]
    fn layouts_ease_into_each_other_without_a_jump() {
        let s = stage(1920, 1080);
        // The last change interrupts the one before it.
        let scenes = vec![(0.0, Full), (2.0, Split), (4.0, Bubble), (4.2, Full), (6.0, Hidden), (8.0, Card)];
        assert_eq!(s.pose_at(&scenes, 1.0), s.pose(Full));
        assert_eq!(s.pose_at(&scenes, 3.0), s.pose(Split));
        assert_eq!(s.pose_at(&scenes, 5.5), s.pose(Full));
        assert!(s.pose_at(&scenes, 1.0).covers(1920, 1080));
        assert_eq!(s.pose_at(&scenes, 7.0).alpha, 0.0);
        assert_eq!(s.pose_at(&scenes, 9.0), s.pose(Card));
        let mut prev = s.pose_at(&scenes, 0.0);
        for i in 1..600 {
            let p = s.pose_at(&scenes, i as f64 / 60.0);
            // An invisible camera may be anywhere.
            if p.alpha > 0.01 && prev.alpha > 0.01 {
                assert!((p.w - prev.w).abs() < 160.0 && (p.x - prev.x).abs() < 160.0, "frame {i}: {prev:?} -> {p:?}");
            }
            assert!((p.alpha - prev.alpha).abs() < 0.1 && (p.split - prev.split).abs() < 0.1, "frame {i}");
            prev = p;
        }
    }

    #[test]
    fn editing_a_scene_changes_only_what_follows_until_the_next_change() {
        let base = vec![(0.0, Full), (10.0, Split)];
        assert_eq!(set_from(&base, 5.0, Bubble), vec![(0.0, Full), (5.0, Bubble), (10.0, Split)]);
        assert_eq!(set_from(&base, 0.0, Card), vec![(0.0, Card), (10.0, Split)]);
        // Setting what is already showing leaves no extra change.
        assert_eq!(set_from(&base, 5.0, Full), base);
        assert_eq!(set_from(&base, 5.0, Split), vec![(0.0, Full), (5.0, Split)]);
        assert_eq!(layout_at(&base, 9.9), Full);
        assert_eq!(layout_at(&base, 10.0), Split);
        assert_eq!(layout_at(&[], 1.0), Bubble);
    }
}
