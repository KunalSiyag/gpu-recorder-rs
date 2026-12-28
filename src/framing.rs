//! Keeps the speaker's face in the right place of the picture, the way a
//! calm camera operator does: still while they stay about where they are,
//! and a slow move when they have really moved.

use crate::net::{Desk, Net};
use crate::person::Nv12;
use crate::scene::Pose;

/// How long the picture takes to follow somebody who moved, in seconds.
const MOVE_SEC: f64 = 1.2;

/// Finds below this are now and then a projector or a pattern.
const SURE: f32 = 0.85;

/// A face in a picture whose width and height count as 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Face {
    /// The middle between the eyes.
    pub x: f32,
    pub y: f32,
    /// From forehead to chin, as a share of the picture's height.
    pub h: f32,
}

impl Face {
    fn lerp(a: Face, b: Face, k: f32) -> Face {
        Face { x: a.x + (b.x - a.x) * k, y: a.y + (b.y - a.y) * k, h: a.h + (b.h - a.h) * k }
    }
}

/// Faces in one picture with how sure the network is of each, largest first.
pub fn faces(net: &Net, picture: Nv12, desk: &mut Desk) -> Vec<(Face, f32)> {
    // The network wants sides that are multiples of 32. Faces of people in
    // front of a webcam are large, so a small picture is enough.
    const W: usize = 320;
    let h = (W * picture.h / picture.w).clamp(32, 320);
    let input_h = h.next_multiple_of(32);
    let edges = |n: usize, of: usize| (0..=n).map(|i| i * of / n).collect::<Vec<_>>();
    let [ys, us, vs] = picture.small(&edges(W, picture.w), &edges(h, picture.h));
    let input = desk.input(input_h, W);
    input.fill(0.0);
    for (o, ((y, u), v)) in input.as_chunks_mut::<3>().0.iter_mut().zip(ys.iter().zip(&us).zip(&vs)) {
        // Blue first, and 0 to 255.
        let (y, u, v) = ((y - 16.0) * 1.164_384, u - 128.0, v - 128.0);
        *o = [y + 2.017_232 * u, y - 0.391_762 * u - 0.812_968 * v, y + 1.596_027 * v].map(|c| c.clamp(0.0, 255.0));
    }
    net.run(desk);

    struct Box {
        score: f32,
        area: [f32; 4],
        face: Face,
    }
    let mut found: Vec<Box> = Vec::new();
    for step in [8usize, 16, 32] {
        let of = |kind: &str| &net.output(desk, &format!("{kind}_{step}")).v;
        let (class, object, place, points) = (of("cls"), of("obj"), of("bbox"), of("kps"));
        let across = W / step;
        for i in 0..class.len() {
            let score = (class[i].clamp(0.0, 1.0) * object[i].clamp(0.0, 1.0)).sqrt();
            if score < 0.6 {
                continue;
            }
            let (col, row, s) = ((i % across) as f32, (i / across) as f32, step as f32);
            let (b, p) = (&place[i * 4..], &points[i * 10..]);
            let (cx, cy) = ((col + b[0]) * s, (row + b[1]) * s);
            let (bw, bh) = (b[2].exp() * s, b[3].exp() * s);
            // The first two points are the eyes.
            let (ex, ey) = ((p[0] + p[2]) / 2.0 + col, (p[1] + p[3]) / 2.0 + row);
            found.push(Box {
                score,
                area: [cx - bw / 2.0, cy - bh / 2.0, cx + bw / 2.0, cy + bh / 2.0],
                face: Face { x: ex * s / W as f32, y: ey * s / h as f32, h: bh / h as f32 },
            });
        }
    }
    // Each face is found several times over; the surest one counts.
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Box> = Vec::new();
    for b in found {
        let same = |k: &Box| {
            let (a, b) = (k.area, b.area);
            let size = |a: [f32; 4]| (a[2] - a[0]).max(0.0) * (a[3] - a[1]).max(0.0);
            let both = size([a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]);
            both > 0.3 * (size(a) + size(b) - both)
        };
        if !kept.iter().any(same) {
            kept.push(b);
        }
    }
    let mut out: Vec<(Face, f32)> = kept.into_iter().map(|b| (b.face, b.score)).collect();
    out.sort_by(|a, b| b.0.h.total_cmp(&a.0.h));
    out
}

/// What the speaker could do for a better picture, if anything. `follows`
/// says that the crop is moved to them, which corrects small things itself.
pub fn advice(faces: &[(Face, f32)], follows: bool) -> Option<&'static str> {
    let mut sure = faces.iter().filter(|f| f.1 > SURE).map(|f| f.0);
    let Some(face) = sure.next() else {
        return Some("Your face is not found. Sit in front of the camera, with light on your face.");
    };
    let aside = (face.x - 0.5).abs();
    Some(match face {
        _ if sure.next().is_some() => "There is someone else in the picture.",
        Face { h, .. } if h > 0.6 => "You are very close. Move back a little.",
        Face { h, .. } if h < 0.12 => "Your face is small. Come closer to the camera.",
        Face { y, h, .. } if y - h * 0.5 < 0.02 => "Your head is cut off at the top. Tilt the camera up.",
        Face { y, .. } if y > 0.62 => "There is a lot of room above you. Tilt the camera down.",
        _ if aside > if follows { 0.3 } else { 0.15 } => "Move to the middle of the picture.",
        _ => return None,
    })
}

/// Where the speaker's face is held over a whole clip.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Path {
    /// From `.0` seconds on, the face counts as being at `.1`.
    holds: Vec<(f64, Face)>,
}

impl Path {
    /// `seen` are the faces found at some moments of the clip, in order.
    pub fn new(seen: &[(f64, Vec<(Face, f32)>)]) -> Self {
        // Several people share the picture: nobody is put in the middle.
        let sure = |faces: &[(Face, f32)]| faces.iter().filter(|f| f.1 > SURE).count();
        if seen.iter().filter(|(_, faces)| sure(faces) > 1).count() * 2 > seen.len() {
            return Self::default();
        }
        // The speaker is the one who was there before, else the largest.
        let mut track: Vec<(f64, Face)> = Vec::new();
        for (t, faces) in seen {
            let near = |f: &Face| track.last().is_some_and(|(_, l)| (f.x - l.x).hypot(f.y - l.y) < l.h);
            let speaker = faces.iter().map(|f| f.0).find(near);
            let speaker = speaker.or(faces.iter().find(|f| f.1 > SURE).map(|f| f.0));
            track.extend(speaker.map(|f| (*t, f)));
        }
        // Odd ones out are mistakes: each moment is the middle of three.
        let middle = |a: f32, b: f32, c: f32| a.max(b).min(a.min(b).max(c));
        let calm: Vec<(f64, Face)> = (0..track.len())
            .map(|i| {
                let (a, (t, b), c) = (track[i.saturating_sub(1)].1, track[i], track[(i + 1).min(track.len() - 1)].1);
                (t, Face { x: middle(a.x, b.x, c.x), y: middle(a.y, b.y, c.y), h: middle(a.h, b.h, c.h) })
            })
            .collect();

        // Where they mostly are in the seconds from `i` on.
        let stay = |i: usize| {
            let some: Vec<Face> =
                calm[i..].iter().take_while(|(t, _)| *t < calm[i].0 + 4.0).map(|(_, f)| *f).collect();
            let half = |get: fn(&Face) -> f32| {
                let mut v: Vec<f32> = some.iter().map(get).collect();
                v.sort_by(f32::total_cmp);
                v[v.len() / 2]
            };
            Face { x: half(|f| f.x), y: half(|f| f.y), h: half(|f| f.h) }
        };
        let mut holds: Vec<(f64, Face)> = Vec::new();
        for (i, (t, f)) in calm.iter().enumerate() {
            let Some((since, held)) = holds.last() else {
                holds.push((*t, stay(i)));
                continue;
            };
            let left = |f: &Face| {
                (f.x - held.x).abs() > 0.4 * held.h || (f.y - held.y).abs() > 0.3 * held.h || !(0.7..1.4).contains(&(f.h / held.h))
            };
            // They have to stay there: nobody follows a nod.
            let next = stay(i);
            if t - since > 2.0 && left(f) && left(&next) {
                holds.push((*t, next));
            }
        }
        Self { holds }
    }

    /// The places where the face is held, one after the other.
    pub fn faces(&self) -> impl Iterator<Item = Face> + '_ {
        self.holds.iter().map(|h| h.1)
    }

    /// Where the face counts as being at `t` seconds.
    pub fn at(&self, t: f64) -> Option<Face> {
        let n = self.holds.partition_point(|h| h.0 <= t + MOVE_SEC / 2.0).max(1);
        let (at, face) = *self.holds.get(n - 1)?;
        let Some((_, before)) = n.checked_sub(2).map(|i| self.holds[i]) else { return Some(face) };
        let k = ((t - at) / MOVE_SEC + 0.5).clamp(0.0, 1.0) as f32;
        // Slow at both ends.
        Some(Face::lerp(before, face, k * k * k * (k * (k * 6.0 - 15.0) + 10.0)))
    }
}

/// The part of a `pw` x `ph` camera picture that is shown at `pose` on an
/// output `out_h` pixels high: left, top, width, height.
pub fn view((pw, ph): (f32, f32), pose: &Pose, out_h: f32, face: Option<Face>) -> (f32, f32, f32, f32) {
    // The largest part of the right shape, which rounding must not make
    // larger than the picture.
    let scale = (pose.w / pw).max(pose.h / ph);
    let (vw, vh) = ((pose.w / scale).min(pw), (pose.h / scale).min(ph));
    let Some(face) = face else { return ((pw - vw) / 2.0, (ph - vh) / 2.0, vw, vh) };
    // A small picture shows little more than the face; a large one leaves
    // room around the person. Full screen stays close to what the camera
    // sees, for nothing is as sharp enlarged.
    let large = (pose.h / out_h).clamp(0.0, 1.0);
    let share = 0.52 - 0.22 * large;
    let sharp = 1.25 + (vw / pose.w).max(1.0) - 1.0;
    let zoom = (share * vh / (face.h * ph)).clamp(1.0, sharp.min(2.5));
    let (vw, vh) = (vw / zoom, vh / zoom);
    // Eyes a little above the middle.
    let x = (face.x * pw - vw / 2.0).clamp(0.0, pw - vw);
    let y = (face.y * ph - vh * 0.42).clamp(0.0, ph - vh);
    (x, y, vw, vh)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The path for a face whose place at each half second is `place`.
    fn path(seconds: usize, place: impl Fn(f64) -> Option<(f32, f32)>) -> Path {
        let seen: Vec<_> = (0..seconds * 2)
            .map(|i| {
                let t = i as f64 / 2.0;
                (t, place(t).map(|(x, y)| (Face { x, y, h: 0.3 }, 0.92)).into_iter().collect())
            })
            .collect();
        Path::new(&seen)
    }

    #[test]
    fn the_picture_is_still_while_somebody_talks_and_nods() {
        let p = path(60, |t| Some((0.5 + 0.03 * (t as f32).sin(), 0.4 + 0.05 * (t as f32 * 2.0).cos())));
        assert_eq!(p.holds.len(), 1, "{p:?}");
        assert_eq!(p.at(0.0), p.at(59.0));
    }

    #[test]
    fn it_follows_once_when_they_sit_down_elsewhere() {
        let p = path(40, |t| Some((if t < 20.0 { 0.35 } else { 0.6 }, 0.4)));
        assert_eq!(p.holds.len(), 2, "{p:?}");
        assert_eq!(p.at(18.0).unwrap().x, 0.35);
        assert_eq!(p.at(22.0).unwrap().x, 0.6);
        // Without a jump: at most a little more than the average speed.
        let steps = (0..400).map(|i| p.at(19.0 + i as f64 / 100.0).unwrap().x);
        let steps: Vec<f32> = steps.collect();
        assert!(steps.windows(2).all(|s| (0.0..0.005).contains(&(s[1] - s[0]))));
    }

    #[test]
    fn a_glance_away_and_a_mistake_change_nothing() {
        let p = path(40, |t| match t {
            10.0 => Some((0.05, 0.9)),
            20.0..23.0 => None,
            30.0..31.0 => Some((0.75, 0.4)),
            _ => Some((0.5, 0.4)),
        });
        assert_eq!(p.holds.len(), 1, "{p:?}");
    }

    #[test]
    fn nobody_and_several_people_leave_the_picture_as_it_is() {
        assert_eq!(path(10, |_| None).at(3.0), None);
        let two = |t| (t, vec![(Face { x: 0.3, y: 0.4, h: 0.2 }, 0.92), (Face { x: 0.7, y: 0.4, h: 0.2 }, 0.91)]);
        assert_eq!(Path::new(&(0..10).map(|t| two(t as f64)).collect::<Vec<_>>()).at(3.0), None);
    }

    #[test]
    fn the_projector_is_not_the_speaker() {
        let seen: Vec<_> = (0..20)
            .map(|t| (t as f64, vec![(Face { x: 0.03, y: 0.75, h: 0.24 }, 0.7), (Face { x: 0.5, y: 0.4, h: 0.2 }, 0.92)]))
            .collect();
        assert_eq!(Path::new(&seen).at(5.0).unwrap().x, 0.5);
    }

    #[test]
    fn advice_is_given_only_when_it_helps() {
        let at = |x, y, h| [(Face { x, y, h }, 0.92)];
        assert_eq!(advice(&at(0.5, 0.42, 0.3), true), None);
        assert_eq!(advice(&at(0.7, 0.42, 0.3), true), None, "the crop follows");
        for (x, y, h, word) in [(0.7, 0.42, 0.3, "middle"), (0.5, 0.1, 0.3, "up"), (0.5, 0.7, 0.3, "down"), (0.5, 0.4, 0.08, "closer")] {
            assert!(advice(&at(x, y, h), false).unwrap().contains(word), "{word}");
        }
        assert!(advice(&[], true).unwrap().contains("not found"));
        assert!(advice(&[at(0.03, 0.7, 0.2)[0], (Face { x: 0.5, y: 0.4, h: 0.2 }, 0.6)], true).is_some());
    }

    #[test]
    fn views_hold_the_face_and_stay_inside_the_picture() {
        let camera = (1280.0, 720.0);
        let pose = |w: f32, h: f32| Pose { w, h, ..POSE };
        for (x, y) in [(0.5, 0.45), (0.05, 0.1), (0.95, 0.9)] {
            let face = Face { x, y, h: 0.28 };
            for (w, h) in [(1920.0, 1080.0), (558.0, 1016.0), (336.0, 252.0), (194.0, 194.0)] {
                let (vx, vy, vw, vh) = view(camera, &pose(w, h), 1080.0, Some(face));
                assert!(vx >= 0.0 && vy >= 0.0 && vx + vw <= 1280.01 && vy + vh <= 720.01, "{vx} {vy} {vw} {vh}");
                assert!((vw / vh - w / h).abs() < 0.01, "shape");
                assert!((vx..vx + vw).contains(&(x * 1280.0)) && (vy..vy + vh).contains(&(y * 720.0)), "face outside");
            }
        }
        // Without a face, the middle of the picture as large as possible.
        assert_eq!(view(camera, &pose(194.0, 194.0), 1080.0, None), (280.0, 0.0, 720.0, 720.0));
        // The full picture is enlarged a quarter at most.
        let far = Face { x: 0.5, y: 0.4, h: 0.08 };
        assert!(view(camera, &pose(1920.0, 1080.0), 1080.0, Some(far)).2 >= 1023.9);
    }

    #[test]
    fn views_stay_inside_the_picture_all_the_way_from_one_layout_to_the_next() {
        use crate::settings::{CameraLayout::*, Webcam};
        for (w, h) in [(1920, 1080), (1280, 720), (2560, 1600), (1366, 768), (1080, 1920), (1080, 1080), (1314, 742)] {
            for (corner, size) in [(Webcam::Left, 0.18), (Webcam::Right, 0.24), (Webcam::Right, 0.32)] {
                let stage = crate::scene::Stage { w, h, corner, size };
                let layouts = [Bubble, Card, Split, Full, Hidden];
                for (from, to) in layouts.iter().flat_map(|a| layouts.iter().map(move |b| (*a, *b))) {
                    let scenes = vec![(0.0, from), (1.0, to)];
                    for pose in (0..90).map(|i| stage.pose_at(&scenes, 0.7 + f64::from(i) / 90.0)) {
                        for camera in [(1280.0, 720.0), (1920.0, 1080.0), (640.0, 480.0), (716.0, 402.0)] {
                            for face in [0.05, 0.28, 0.5, 0.9].map(|h| Face { x: 0.5, y: 0.45, h }) {
                                let (vx, vy, vw, vh) = view(camera, &pose, h as f32, Some(face));
                                assert!(vx >= 0.0 && vy >= 0.0 && vx + vw <= camera.0 + 0.01 && vy + vh <= camera.1 + 0.01);
                            }
                        }
                    }
                }
            }
        }
    }

    const POSE: Pose = Pose { x: 0.0, y: 0.0, w: 0.0, h: 0.0, radius: 0.0, ring: 0.0, shadow: 0.0, alpha: 1.0, split: 0.0 };
}
