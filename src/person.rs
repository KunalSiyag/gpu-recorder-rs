//! Finds the person in the camera's picture and blurs the room behind them,
//! as a lens does that is focused on them.
//!
//! A small network outlines the person ([`look`]). It misses hands now and
//! then and never knows what they hold, so a [`Watcher`] helps it: the camera
//! stands still, and once the room behind has been seen, what looks different
//! from it and touches the person belongs to them. [`blur_room`] then lets
//! the outline follow the edges in the full picture.

use crate::net::{Desk, Net};
use std::ops::Range;

/// Side of the square of spots the network looks at, whatever the camera's
/// shape.
const SIDE: usize = 256;
const SPOTS: usize = SIDE * SIDE;

/// An NV12 picture as the camera gives it: BT.601 in limited range.
#[derive(Clone, Copy)]
pub struct Nv12<'a> {
    pub w: usize,
    pub h: usize,
    pub luma: &'a [u8],
    /// Blue in the low byte, red in the high one.
    pub chroma: &'a [u16],
}

/// Brightness, blue, and red of each spot of a small copy, 0 to 255.
pub type Small = [Vec<f32>; 3];

/// Where each of `n` spots starts among `of` samples, and where the last ends.
fn even_edges(n: usize, of: usize) -> Vec<usize> {
    (0..=n).map(|i| i * of / n).collect()
}

/// The same for spots of `size` samples, of which the last may be cut off.
fn block_edges(size: usize, of: usize) -> Vec<usize> {
    (0..=of.div_ceil(size)).map(|i| (i * size).min(of)).collect()
}

impl Nv12<'_> {
    /// A small copy whose spots, `xs` by `ys` as they lie in the picture, are
    /// the average of what they cover.
    pub fn small(&self, xs: &[usize], ys: &[usize]) -> Small {
        let halves = |edges: &[usize]| edges.iter().map(|e| e / 2).collect::<Vec<_>>();
        let (cw, ch) = (self.w / 2, self.h / 2);
        let luma = shrink(self.luma, self.w, self.h, xs, ys, |v| v as u32);
        let (cxs, cys) = (halves(xs), halves(ys));
        [
            luma,
            shrink(self.chroma, cw, ch, &cxs, &cys, |v| (v & 255) as u32),
            shrink(self.chroma, cw, ch, &cxs, &cys, |v| (v >> 8) as u32),
        ]
    }
}

fn shrink<T: Copy>(v: &[T], w: usize, h: usize, xs: &[usize], ys: &[usize], f: impl Fn(T) -> u32) -> Vec<f32> {
    let mut out = Vec::with_capacity((xs.len() - 1) * (ys.len() - 1));
    let mut sums = vec![0u32; w];
    // A spot smaller than a sample still gets that one.
    let covered = |a: usize, b: usize, n: usize| (a.min(n - 1), b.clamp(a.min(n - 1) + 1, n));
    for y in ys.windows(2) {
        let (y0, y1) = covered(y[0], y[1], h);
        sums.fill(0);
        for row in v[y0 * w..y1 * w].chunks_exact(w) {
            sums.iter_mut().zip(row).for_each(|(s, v)| *s += f(*v));
        }
        out.extend(xs.windows(2).map(|x| {
            let (x0, x1) = covered(x[0], x[1], w);
            sums[x0..x1].iter().sum::<u32>() as f32 / ((x1 - x0) * (y1 - y0)) as f32
        }));
    }
    out
}

/// Red, green, and blue, 0 to 1.
fn rgb(y: f32, u: f32, v: f32) -> [f32; 3] {
    let (y, u, v) = ((y - 16.0) / 219.0, (u - 128.0) / 224.0, (v - 128.0) / 224.0);
    [y + 1.402 * v, y - 0.344_136 * u - 0.714_136 * v, y + 1.772 * u].map(|c| c.clamp(0.0, 1.0))
}

fn yuv([r, g, b]: [f32; 3]) -> [f32; 3] {
    let y = 0.299 * r + 0.587 * g + 0.114 * b;
    [16.0 + 219.0 * y, 128.0 + 224.0 * (b - y) / 1.772, 128.0 + 224.0 * (r - y) / 1.402]
}

/// How much of each spot is the person, 0 to 1.
pub type Mask = Vec<f32>;

/// One camera picture, small, and what the network makes of it.
pub struct Look {
    small: Small,
    mask: Mask,
}

/// Looks for the person in one picture. Pictures can be done in any order.
pub fn look(net: &Net, picture: Nv12, desk: &mut Desk) -> Look {
    let small = picture.small(&even_edges(SIDE, picture.w), &even_edges(SIDE, picture.h));
    let input = desk.input(SIDE, SIDE).as_chunks_mut::<3>().0;
    for (i, o) in input.iter_mut().enumerate() {
        *o = rgb(small[0][i], small[1][i], small[2][i]);
    }
    net.run(desk);
    Look { small, mask: net.output(desk, "alphas").v.clone() }
}

/// How different two colors look, in steps of brightness.
#[inline(always)]
fn differs(y: f32, u: f32, v: f32) -> f32 {
    // Darker in the same color is most likely a shadow.
    let y = y.max(0.0) * 0.7 - y.min(0.0) * 0.35;
    (y * y + 4.0 * (u * u + v * v)).sqrt()
}

/// How different two small pictures look at each spot.
fn differences(a: &Small, b: &Small) -> Vec<f32> {
    let colors = a[1].iter().zip(&b[1]).zip(a[2].iter().zip(&b[2]));
    a[0].iter()
        .zip(&b[0])
        .zip(colors)
        .map(|((ay, by), ((au, bu), (av, bv)))| differs(ay - by, au - bu, av - bv))
        .collect()
}

/// The room without the person.
#[derive(Clone)]
pub struct Room {
    looks: Small,
    /// How far spots usually are from `looks`: noise, a screen that plays.
    varies: Vec<f32>,
    /// How well each spot is known, 0 to 1. Nothing is concluded before 1.
    known: Vec<f32>,
}

impl Room {
    fn unseen(small: &Small) -> Self {
        Self { looks: small.clone(), varies: vec![0.0; SPOTS], known: vec![0.0; SPOTS] }
    }

    /// Learns the room from pictures of a whole clip, of which each shows
    /// other parts of it.
    pub fn from_looks(looks: &[Look]) -> Option<Self> {
        let mut room = Self::unseen(&looks.first()?.small);
        let empty: Vec<Vec<bool>> = looks.iter().map(|l| widen(&at_least(&l.mask, 0.1), 5)).collect();
        // The middle value of all: someone who walked by does not count.
        let middle = |values: &mut Vec<f32>| {
            let half = values.len() / 2;
            *values.select_nth_unstable_by(half, f32::total_cmp).1
        };
        let mut values = Vec::new();
        for i in 0..SPOTS {
            let free = |n: &usize| !empty[*n][i];
            let count = (0..looks.len()).filter(free).count();
            if count < 3 {
                continue;
            }
            for c in 0..3 {
                values.clear();
                values.extend((0..looks.len()).filter(free).map(|n| looks[n].small[c][i]));
                room.looks[c][i] = middle(&mut values);
            }
            values.clear();
            values.extend((0..looks.len()).filter(free).map(|n| {
                let s = &looks[n].small;
                differs(s[0][i] - room.looks[0][i], s[1][i] - room.looks[1][i], s[2][i] - room.looks[2][i])
            }));
            room.varies[i] = middle(&mut values);
            room.known[i] = 1.0;
        }
        Some(room)
    }

    /// Learns from the spots of `small` that are not `near` anybody.
    fn learn(&mut self, small: &Small, distance: &[f32], near: &[bool]) {
        // Quickly at first, then slowly, for daylight that changes.
        let rates = self.known.iter().zip(near).map(|(known, near)| match (near, *known < 1.0) {
            (true, _) => 0.0,
            (_, true) => 0.2,
            _ => 0.02,
        });
        let rates: Vec<f32> = rates.collect();
        for (looks, now) in self.looks.iter_mut().zip(small) {
            for ((l, n), rate) in looks.iter_mut().zip(now).zip(&rates) {
                *l += (n - *l) * rate;
            }
        }
        for ((v, d), rate) in self.varies.iter_mut().zip(distance).zip(&rates) {
            *v += (d - *v) * rate;
        }
        for (k, near) in self.known.iter_mut().zip(near) {
            *k = if *near { *k } else { (*k + 0.1).min(1.0) };
        }
    }
}

/// Follows the person through a clip, one picture after the other.
#[derive(Default)]
pub struct Watcher {
    room: Option<Room>,
    /// The outline in the picture before.
    before: Mask,
    /// The last second or so on average, to see what moves.
    lately: Option<Small>,
}

impl Watcher {
    pub fn new(room: Option<Room>) -> Self {
        Self { room, ..Self::default() }
    }

    /// The next picture is from another moment: only the room is the same.
    pub fn cut(&mut self) {
        self.before.clear();
        self.lately = None;
    }

    pub fn outline(&mut self, Look { small, mut mask }: Look) -> Mask {
        let room = self.room.get_or_insert_with(|| Room::unseen(&small));
        let distance = differences(&small, &room.looks);
        // How surely each spot is not the room, and not on its own: thin
        // lines are edges of things that were moved a little.
        let far = distance.iter().zip(&room.varies).zip(&room.known);
        let far = far.map(|((d, varies), known)| if *known < 1.0 { 0.0 } else { (d - 9.0 - 3.0 * varies) / 12.0 });
        let mut other = averaged(&far.map(|f| [f.clamp(0.0, 1.0)]).collect::<Vec<_>>(), SIDE, SIDE, 1);
        let other = other.as_flattened_mut();

        // Another light, or a bumped camera: learn the room again.
        let free = room.known.iter().zip(&mask).map(|(known, m)| *known >= 1.0 && *m < 0.05);
        let (mut seen, mut changed) = (0, 0);
        for (free, o) in free.zip(&*other) {
            seen += free as usize;
            changed += (free && *o > 0.5) as usize;
        }
        if changed * 6 > seen {
            room.known.fill(0.0);
            other.fill(0.0);
        }

        let people = at_least(&mask, 0.5);
        for ((m, o), (d, known)) in mask.iter_mut().zip(&*other).zip(distance.iter().zip(&room.known)) {
            // Where the network is unsure and all looks like the empty room,
            // it is the room.
            let same = if *known < 1.0 { 0.0 } else { (1.0 - d / 6.0).max(0.0) };
            let unsure = 1.0 - (*m * 2.0 - 1.0).powi(4);
            *m = (*m * (1.0 - unsure * same)).max(*o);
        }
        let lately = self.lately.get_or_insert_with(|| small.clone());
        keep_people(&mut mask, &people, &differences(&small, lately));
        for (lately, now) in lately.iter_mut().zip(&small) {
            lately.iter_mut().zip(now).for_each(|(l, n)| *l += (n - *l) * 0.06);
        }

        // Where it is still unsure, the outline stays what it was: that is 1
        // in the middle between person and room and 0 at both ends.
        if !self.before.is_empty() {
            for (now, before) in mask.iter_mut().zip(&self.before) {
                let unsure = 1.0 - (*now * 2.0 - 1.0).powi(2);
                *now += (before - *now) * unsure * 0.8;
            }
        }
        room.learn(&small, &distance, &widen(&at_least(&mask, 0.1), 4));
        self.before.clone_from(&mask);
        mask
    }
}

fn at_least(mask: &[f32], least: f32) -> Vec<bool> {
    mask.iter().map(|m| *m >= least).collect()
}

/// Drops what is neither joined to a person nor moving: a face on a poster, a
/// coat on its hook. Hands move, and a second person is large. A door that
/// opens is large and moves, but the network sees no `people` in it.
fn keep_people(mask: &mut [f32], people: &[bool], moves: &[f32]) {
    // Parts are stretches of rows that touch. Each stretch gets a number,
    // and `same` leads from it to a smaller number of its part.
    let mut stretches: Vec<(usize, usize)> = Vec::new();
    let mut same: Vec<usize> = Vec::new();
    fn first(same: &mut [usize], mut i: usize) -> usize {
        while same[i] != i {
            same[i] = same[same[i]];
            i = same[i];
        }
        i
    }
    let mut above = 0..0;
    for y in 0..SIDE {
        let row = &mask[y * SIDE..][..SIDE];
        let started = stretches.len();
        let mut x = 0;
        while let Some(skip) = row[x..].iter().position(|m| *m >= 0.5) {
            let from = x + skip;
            let len = row[from..].iter().position(|m| *m < 0.5).unwrap_or(SIDE - from);
            let me = stretches.len();
            stretches.push((y * SIDE + from, y * SIDE + from + len));
            same.push(me);
            for other in above.clone() {
                let (a, b): (usize, usize) = stretches[other];
                if a < y * SIDE - SIDE + from + len && b > y * SIDE - SIDE + from {
                    let (a, b) = (first(&mut same, me), first(&mut same, other));
                    same[a.max(b)] = a.min(b);
                }
            }
            x = from + len;
            if x >= SIDE {
                break;
            }
        }
        above = started..stretches.len();
    }
    // How many spots each part has, on how many of them is somebody, and how
    // much they move.
    let mut parts = vec![(0usize, 0usize, 0.0f32); stretches.len()];
    for (i, (a, b)) in stretches.iter().enumerate() {
        let part = &mut parts[first(&mut same, i)];
        part.0 += b - a;
        part.1 += people[*a..*b].iter().filter(|p| **p).count();
        part.2 += moves[*a..*b].iter().sum::<f32>();
    }
    let somebody = |(size, people, _): &(usize, usize, f32)| people * 10 > *size;
    let largest = parts.iter().filter(|p| somebody(p)).map(|p| p.0).max().unwrap_or(usize::MAX);
    let mut keep = vec![false; mask.len()];
    for (i, (a, b)) in stretches.iter().enumerate() {
        let part = parts[first(&mut same, i)];
        let (size, _, moves) = part;
        let stays = if size * 4 >= largest { somebody(&part) } else { size > 40 && moves / size as f32 > 8.0 };
        if stays {
            keep[*a..*b].fill(true);
        }
    }
    // Soft edges belong to the closest part.
    for (m, near) in mask.iter_mut().zip(widen(&keep, 6)) {
        *m = if near { *m } else { 0.0 };
    }
}

/// Every spot within `r` spots, sideways and up and down, of a set one.
fn widen(set: &[bool], r: usize) -> Vec<bool> {
    let mut now = set.to_vec();
    let mut next = now.clone();
    for _ in 0..r {
        for (row, out) in now.as_chunks::<SIDE>().0.iter().zip(next.as_chunks_mut::<SIDE>().0) {
            for ((o, l), r) in out[1..SIDE - 1].iter_mut().zip(&row[..SIDE - 2]).zip(&row[2..]) {
                *o |= *l | *r;
            }
            out[0] |= row[1];
            out[SIDE - 1] |= row[SIDE - 2];
        }
        now.copy_from_slice(&next);
        for (o, up) in next[SIDE..].iter_mut().zip(&now) {
            *o |= *up;
        }
        for (o, down) in next.iter_mut().zip(&now[SIDE..]) {
            *o |= *down;
        }
        now.copy_from_slice(&next);
    }
    now
}

/// Averages over (2r + 1) x (2r + 1) spots, fewer at the borders. Several
/// things are averaged as fast as one.
#[inline(always)]
fn averaged<const N: usize>(v: &[[f32; N]], w: usize, h: usize, r: usize) -> Vec<[f32; N]> {
    let add = |sum: &mut [[f32; N]], v: &[[f32; N]]| {
        sum.as_flattened_mut().iter_mut().zip(v.as_flattened()).for_each(|(s, v)| *s += v);
    };
    let take = |sum: &mut [[f32; N]], v: &[[f32; N]]| {
        sum.as_flattened_mut().iter_mut().zip(v.as_flattened()).for_each(|(s, v)| *s -= v);
    };
    let share = |at: usize, n: usize| 1.0 / ((at + r + 1).min(n) - at.saturating_sub(r)) as f32;
    let shares: Vec<f32> = (0..w).map(|x| share(x, w)).collect();
    let mut across = vec![[0.0; N]; w * h];
    for (row, out) in v.chunks_exact(w).zip(across.chunks_exact_mut(w)) {
        let mut sum = [[0.0; N]];
        row[..r.min(w)].iter().for_each(|v| add(&mut sum, &[*v]));
        for x in 0..w {
            if x + r < w {
                add(&mut sum, &[row[x + r]]);
            }
            out[x] = sum[0].map(|s| s * shares[x]);
            if x >= r {
                take(&mut sum, &[row[x - r]]);
            }
        }
    }
    let mut sums = vec![[0.0; N]; w];
    across.chunks_exact(w).take(r).for_each(|row| add(&mut sums, row));
    let mut out = vec![[0.0; N]; w * h];
    for (y, out) in out.chunks_exact_mut(w).enumerate() {
        if y + r < h {
            add(&mut sums, &across[(y + r) * w..][..w]);
        }
        let share = share(y, h);
        out.as_flattened_mut().iter_mut().zip(sums.as_flattened()).for_each(|(o, s)| *o = s * share);
        if y >= r {
            take(&mut sums, &across[(y - r) * w..][..w]);
        }
    }
    out
}

/// Samples of the picture for one spot of the copy that the blur and the
/// outline are worked out on, in both directions.
const BLOCK: usize = 4;

/// The samples between the centers of one spot and the one before it; the
/// first and the last ones of a row have only one spot beside them.
fn samples(cells: &Range<usize>, w: usize) -> Range<usize> {
    let edge = |cell: usize| (cell * BLOCK).saturating_sub(BLOCK / 2).min(w);
    edge(cells.start)..edge(cells.end)
}

/// The [`samples`] of `cells` in row `y` of a picture whose spots are `BLOCK`
/// samples wide and high, with straight lines between their centers.
#[inline(always)]
fn stretched(v: &[f32], w: usize, y: usize, cells: &Range<usize>, between: &mut Vec<f32>, out: &mut [f32]) {
    let rows = v.len() / w;
    let at = ((y as f32 + 0.5) / BLOCK as f32 - 0.5).clamp(0.0, (rows - 1) as f32);
    let (y0, k) = (at as usize, at.fract());
    let (a, b) = (&v[y0 * w..][..w], &v[(y0 + 1).min(rows - 1) * w..][..w]);
    let spots = cells.start.saturating_sub(1)..cells.end.min(w);
    between.clear();
    between.extend(a[spots.clone()].iter().zip(&b[spots]).map(|(a, b)| a + (b - a) * k));
    // Behind the last spot it goes on as it was, and before the first one.
    between.push(between[between.len() - 1]);
    let first = if cells.start == 0 { samples(&(0..1), out.len()).len() } else { 0 };
    let (head, rest) = out.split_at_mut(first);
    head.fill(between[0]);
    let steps: [f32; BLOCK] = std::array::from_fn(|i| (i as f32 + 0.5) / BLOCK as f32);
    for (out, ends) in rest.chunks_mut(BLOCK).zip(between.windows(2)) {
        let (a, b) = (ends[0], ends[1]);
        if let Ok(out) = <&mut [f32; BLOCK]>::try_from(&mut *out) {
            *out = steps.map(|k| a + (b - a) * k);
        } else {
            out.iter_mut().zip(steps).for_each(|(o, k)| *o = a + (b - a) * k);
        }
    }
}

/// What is in a part of the picture.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    Person,
    Room,
    Edge,
}

/// Blurs the room behind the person in `mask`. `strength` is the radius of
/// the blur as a share of the picture's height.
pub fn blur_room(luma: &mut [u8], chroma: &mut [u16], (w, h): (usize, usize), mask: &[f32], strength: f32) {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
        #[target_feature(enable = "avx2,fma")]
        fn wide(luma: &mut [u8], chroma: &mut [u16], size: (usize, usize), mask: &[f32], strength: f32) {
            blur(luma, chroma, size, mask, strength);
        }
        // SAFETY: the processor has what this was compiled for.
        return unsafe { wide(luma, chroma, (w, h), mask, strength) };
    }
    blur(luma, chroma, (w, h), mask, strength);
}

#[inline(always)]
fn blur(luma: &mut [u8], chroma: &mut [u16], (w, h): (usize, usize), mask: &[f32], strength: f32) {
    // The room and the rough outline are worked out on fewer spots.
    let small = Nv12 { w, h, luma, chroma }.small(&block_edges(BLOCK, w), &block_edges(BLOCK, h));
    let (sw, sh) = (w.div_ceil(BLOCK), h.div_ceil(BLOCK));
    let rough = enlarged(mask, sw, sh);

    // The outline follows the light and dark of the picture around it (a
    // guided filter): outline = slope * light + base, for every spot.
    let r = (sh / 40).max(2);
    let seen: Vec<[f32; 4]> = (small[0].iter().zip(&rough))
        .map(|(y, &mask)| {
            let light = y / 255.0;
            [light, mask, light * mask, light * light]
        })
        .collect();
    let lines: Vec<[f32; 2]> = (averaged(&seen, sw, sh, r).iter())
        .map(|[light, mask, both, square]| {
            let slope = (both - light * mask) / (square - light * light + 2e-4);
            [slope, mask - slope * light]
        })
        .collect();
    let (slope, base): (Vec<f32>, Vec<f32>) = averaged(&lines, sw, sh, r).into_iter().map(|[k, b]| (k, b)).unzip();
    // But it stays close to what the mask says: a bright cable next to a
    // hand is not part of it.
    let close = averaged(rough.as_chunks::<1>().0, sw, sh, 1);
    let close = close.as_flattened();

    // The room without the person, so that their colors do not glow around
    // them. Light adds up in a lens, so this is done in linear light, where
    // small lamps grow into discs.
    let mut room: Vec<[f32; 4]> = (rough.iter().enumerate())
        .map(|(i, m)| {
            let share = (1.0 - m * 1.6).max(0.0) + 1e-4;
            let [r, g, b] = rgb(small[0][i], small[1][i], small[2][i]);
            [r * r * share, g * g * share, b * b * share, share]
        })
        .collect();
    disc(&mut room, sw, sh, strength * sh as f32);
    let mut back = small;
    for (i, [r, g, b, share]) in room.into_iter().enumerate() {
        let color = yuv([r, g, b].map(|c| (c / share).sqrt()));
        (back[0][i], back[1][i], back[2][i]) = (color[0], color[1], color[2]);
    }

    // Most of the picture is far from the outline, where there is nothing to
    // weigh: what comes out of `sharp` below is known from `close` alone.
    let part = |x: usize, rows: [usize; 2]| {
        let spots = rows.map(|y| [close[y * sw + x.saturating_sub(1)], close[y * sw + x.min(sw - 1)]]);
        let spots = spots.as_flattened();
        if spots.iter().all(|c| *c >= 0.875) {
            Part::Person
        } else if spots.iter().all(|c| *c <= 0.125) {
            Part::Room
        } else {
            Part::Edge
        }
    };
    let sharp = |outline: f32| {
        let k = ((outline - 0.25) * 2.0).clamp(0.0, 1.0);
        k * k * (3.0 - 2.0 * k)
    };
    // The person over the room. Colors get the outline of the four samples
    // they belong to; being half a sample off does not show in a blur.
    let line = || vec![0.0f32; w];
    let (mut k, mut b, mut c, mut far, mut outline, mut between) = (line(), line(), line(), line(), line(), Vec::new());
    let (mut us, mut vs) = (line(), line());
    let mut shares = vec![0.0f32; w / 2];
    let mut parts: Vec<(Part, Range<usize>)> = Vec::new();
    for band in 0..=sh {
        parts.clear();
        for x in 0..=sw {
            let now = part(x, [band.saturating_sub(1), band.min(sh - 1)]);
            match parts.last_mut() {
                Some((last, cells)) if *last == now => cells.end = x + 1,
                _ => parts.push((now, x..x + 1)),
            }
        }
        for (part, cells) in &parts {
            let (at, colors) = (samples(cells, w), samples(cells, w).start / 2..samples(cells, w).end / 2);
            for y in samples(&(band..band + 1), h) {
                if *part == Part::Person || at.is_empty() {
                    break;
                }
                let row = &mut luma[y * w..][at.clone()];
                let far = &mut far[..row.len()];
                stretched(&back[0], sw, y, cells, &mut between, far);
                let shares = &mut shares[..colors.len()];
                if *part == Part::Room {
                    row.iter_mut().zip(&*far).for_each(|(now, far)| *now = (far + 0.5) as u8);
                } else {
                    let (k, b, c) = (&mut k[..row.len()], &mut b[..row.len()], &mut c[..row.len()]);
                    for (from, to) in [(&slope[..], &mut *k), (&base, &mut *b), (close, &mut *c)] {
                        stretched(from, sw, y, cells, &mut between, to);
                    }
                    let outline = &mut outline[..row.len()];
                    for ((((m, k), b), c), now) in outline.iter_mut().zip(k).zip(b).zip(c).zip(&*row) {
                        *m = sharp((*k * (*now as f32 / 255.0) + *b).min(*c * 2.0).max(*c * 2.0 - 1.0));
                    }
                    for ((now, m), far) in row.iter_mut().zip(&*outline).zip(&*far) {
                        *now = (far + (*now as f32 - far) * m + 0.5) as u8;
                    }
                    if y % 2 == 0 {
                        shares.fill(0.0);
                    }
                    for (s, m) in shares.iter_mut().zip(outline.as_chunks::<2>().0) {
                        *s += (m[0] + m[1]) * 0.25;
                    }
                }
                if y % 2 == 0 {
                    continue;
                }
                let (us, vs) = (&mut us[..at.len()], &mut vs[..at.len()]);
                stretched(&back[1], sw, y, cells, &mut between, us);
                stretched(&back[2], sw, y, cells, &mut between, vs);
                let far = us.as_chunks::<2>().0.iter().zip(vs.as_chunks::<2>().0);
                let row = &mut chroma[y / 2 * (w / 2)..][colors.clone()];
                if *part == Part::Room {
                    let whole = |v: f32| (v + 0.5) as u16;
                    row.iter_mut().zip(far).for_each(|(now, (u, v))| *now = whole(u[0]) | (whole(v[0]) << 8));
                    continue;
                }
                for ((now, m), (u, v)) in row.iter_mut().zip(&*shares).zip(far) {
                    let mix = |now: u16, far: f32| (far + (now as f32 - far) * m + 0.5) as u16;
                    *now = mix(*now & 255, u[0]) | (mix(*now >> 8, v[0]) << 8);
                }
            }
        }
    }
}

/// A mask of the network, enlarged to `w` x `h` spots.
fn enlarged(mask: &[f32], w: usize, h: usize) -> Vec<f32> {
    let place = |i: usize, n: usize| {
        let at = ((i as f32 + 0.5) * SIDE as f32 / n as f32 - 0.5).clamp(0.0, (SIDE - 1) as f32);
        (at as usize, (at as usize + 1).min(SIDE - 1), at.fract())
    };
    let columns: Vec<_> = (0..w).map(|x| place(x, w)).collect();
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        let (y0, y1, ky) = place(y, h);
        let (a, b) = (&mask[y0 * SIDE..][..SIDE], &mask[y1 * SIDE..][..SIDE]);
        out.extend(columns.iter().map(|(x0, x1, kx)| {
            let (top, bottom) = (a[*x0] + (a[*x1] - a[*x0]) * kx, b[*x0] + (b[*x1] - b[*x0]) * kx);
            top + (bottom - top) * ky
        }));
    }
    out
}

/// Adds up what lies within `radius` spots of each spot.
#[inline(always)]
fn disc(v: &mut [[f32; 4]], w: usize, h: usize, radius: f32) {
    // Running sums along each row: any stretch of it is one subtraction.
    let mut sums = vec![[0.0f32; 4]; (w + 1) * h];
    for (row, sums) in v.chunks_exact(w).zip(sums.chunks_exact_mut(w + 1)) {
        let mut sum = [0.0; 4];
        for (i, o) in row.iter().zip(&mut sums[1..]) {
            sum = std::array::from_fn(|c| sum[c] + i[c]);
            *o = sum;
        }
    }
    let r = radius.ceil() as usize;
    for (y, out) in v.chunks_exact_mut(w).enumerate() {
        out.fill([0.0; 4]);
        for at in y.saturating_sub(r)..(y + r + 1).min(h) {
            let dy = at as f32 - y as f32;
            let half = ((radius * radius - dy * dy).max(0.0).sqrt().round() as usize).min(w - 1);
            let row = &sums[at * (w + 1)..][..w + 1];
            let mut add = |x: usize, a: &[f32; 4], b: &[f32; 4]| {
                out[x] = std::array::from_fn(|c| out[x][c] + b[c] - a[c]);
            };
            // Borders by themselves, so that the middle needs no checks.
            let (left, right) = (half, w.saturating_sub(half).max(half));
            for x in (0..left).chain(right..w) {
                add(x, &row[x.saturating_sub(half)], &row[(x + half + 1).min(w)]);
            }
            if left < right {
                let ends = row[..right - left].iter().zip(&row[2 * half + 1..]);
                for (o, (a, b)) in out[left..right].iter_mut().zip(ends) {
                    *o = std::array::from_fn(|c| o[c] + b[c] - a[c]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A look at a grey room with `things` (left, top, right, bottom, brightness)
    /// in it, and what the network says about it.
    fn seen(things: &[(usize, usize, usize, usize, f32)], says: &[(usize, usize, usize, usize, f32)]) -> Look {
        let fill = |start: f32, boxes: &[(usize, usize, usize, usize, f32)]| {
            let mut v = vec![start; SPOTS];
            for (x0, y0, x1, y1, value) in boxes {
                for y in *y0..*y1 {
                    v[y * SIDE + x0..y * SIDE + x1].fill(*value);
                }
            }
            v
        };
        Look { small: [fill(120.0, things), vec![128.0; SPOTS], vec![128.0; SPOTS]], mask: fill(0.0, says) }
    }

    const BODY: (usize, usize, usize, usize) = (80, 60, 170, 256);

    fn body(v: f32) -> (usize, usize, usize, usize, f32) {
        (BODY.0, BODY.1, BODY.2, BODY.3, v)
    }

    #[test]
    fn a_hand_the_network_misses_is_found_against_the_known_room() {
        let mut w = Watcher::default();
        for _ in 0..20 {
            w.outline(seen(&[body(60.0)], &[body(1.0)]));
        }
        // An arm goes up next to the body; the network says nothing.
        let arm = (170, 100, 200, 180);
        let picture = || seen(&[body(60.0), (arm.0, arm.1, arm.2, arm.3, 200.0)], &[body(1.0)]);
        w.outline(picture());
        let mask = w.outline(picture());
        assert!(mask[140 * SIDE + 185] > 0.7, "{}", mask[140 * SIDE + 185]);
        assert!(mask[140 * SIDE + 215] < 0.05, "the room beside it stays the room");
        // It is gone again when the arm goes down.
        for _ in 0..6 {
            w.outline(seen(&[body(60.0)], &[body(1.0)]));
        }
        assert!(w.outline(seen(&[body(60.0)], &[body(1.0)]))[140 * SIDE + 185] < 0.1);
    }

    #[test]
    fn a_face_on_a_poster_is_dropped_but_a_waving_hand_is_not() {
        let mut w = Watcher::default();
        let poster = (10, 20, 40, 60);
        let mut mask = Vec::new();
        for _ in 0..5 {
            mask = w.outline(seen(&[body(60.0), (10, 20, 40, 60, 180.0)], &[body(1.0), (poster.0, poster.1, poster.2, poster.3, 1.0)]));
        }
        assert_eq!(mask[40 * SIDE + 25], 0.0);
        assert!(mask[150 * SIDE + 120] > 0.95);
        // A hand moves through free space.
        for x in [200, 206, 212, 218] {
            mask = w.outline(seen(&[body(60.0), (x, 40, x + 20, 80, 200.0)], &[body(1.0), (x, 40, x + 20, 80, 1.0)]));
        }
        assert!(mask[60 * SIDE + 230] > 0.7, "{}", mask[60 * SIDE + 230]);
    }

    #[test]
    fn a_door_that_opens_is_not_a_person_however_large() {
        let mut w = Watcher::default();
        for _ in 0..20 {
            w.outline(seen(&[body(60.0)], &[body(1.0)]));
        }
        // More than a third of the speaker's size, and nobody in it.
        for _ in 0..60 {
            let mask = w.outline(seen(&[body(60.0), (0, 40, 70, 200, 200.0)], &[body(1.0)]));
            assert!(mask[100 * SIDE + 30] == 0.0 && mask[150 * SIDE + 120] > 0.95);
        }
        // Somebody comes in, and stands still.
        let come = || seen(&[body(60.0), (0, 40, 70, 200, 200.0), (10, 60, 60, 190, 30.0)], &[body(1.0), (10, 60, 60, 190, 1.0)]);
        let mask = (0..60).map(|_| w.outline(come())).last().unwrap();
        assert!(mask[100 * SIDE + 30] > 0.95);
    }

    #[test]
    fn a_new_light_does_not_make_the_room_a_person() {
        let mut w = Watcher::default();
        for _ in 0..20 {
            w.outline(seen(&[body(60.0)], &[body(1.0)]));
        }
        let mut brighter = seen(&[body(60.0)], &[body(1.0)]);
        brighter.small[0].iter_mut().for_each(|v| *v += 50.0);
        let mask = w.outline(brighter);
        assert!(mask[100 * SIDE + 30] < 0.05);
        assert!(mask[150 * SIDE + 120] > 0.95);
    }

    #[test]
    fn the_room_is_learned_from_a_whole_clip() {
        // The person sits left in one half of the pictures, right in the other.
        let looks: Vec<Look> = (0..10)
            .map(|i| {
                let x = if i % 2 == 0 { 20 } else { 150 };
                seen(&[(200, 0, 230, 40, 220.0), (x, 80, x + 80, 256, 40.0)], &[(x, 80, x + 80, 256, 1.0)])
            })
            .collect();
        let room = Room::from_looks(&looks).unwrap();
        assert_eq!(room.known.iter().filter(|k| **k < 1.0).count(), 0);
        assert_eq!(room.looks[0][200 * SIDE + 40], 120.0);
        assert_eq!(room.looks[0][20 * SIDE + 210], 220.0);
        assert!(Room::from_looks(&[]).is_none());
    }

    /// Fine stripes, with a dark person in the middle.
    fn striped(w: usize, h: usize) -> (Vec<u8>, Vec<u16>, Mask) {
        let person = |x: usize, w: usize| (w / 4..w * 3 / 4).contains(&x);
        let luma = (0..w * h).map(|i| if person(i % w, w) { 40 } else { [90, 170][i % w / 2 % 2] }).collect();
        let mask = (0..SPOTS).map(|i| person(i % SIDE, SIDE) as u8 as f32).collect();
        (luma, vec![128 | 128 << 8; w * h / 4], mask)
    }

    #[test]
    fn the_room_blurs_and_the_person_stays() {
        for (w, h) in [(640, 360), (638, 358)] {
            let (mut luma, mut chroma, mask) = striped(w, h);
            let before = luma.clone();
            blur_room(&mut luma, &mut chroma, (w, h), &mask, 0.05);
            let row = &luma[h / 2 * w..][..w];
            // Stripes of 90 and 170 become one brightness; in linear light
            // that is a little above their middle.
            assert!(row[10..w / 4 - 30].iter().all(|v| (130..142).contains(v)), "{:?}", &row[..60]);
            assert_eq!(row[w / 4 + 20..w * 3 / 4 - 20], before[h / 2 * w..][w / 4 + 20..w * 3 / 4 - 20]);
            // The dark person does not darken the room next to them.
            assert!(row[w / 4 - 24] > 120, "{}", row[w / 4 - 24]);
            assert!(chroma.iter().all(|c| (c & 255).abs_diff(128) < 2 && (c >> 8).abs_diff(128) < 2));
        }
    }

    #[test]
    fn a_picture_full_of_person_is_not_touched() {
        let (mut luma, mut chroma, _) = striped(320, 240);
        let before = (luma.clone(), chroma.clone());
        blur_room(&mut luma, &mut chroma, (320, 240), &vec![1.0; SPOTS], 0.05);
        assert_eq!((luma, chroma), before);
    }

    #[test]
    fn small_copies_are_averages_of_what_they_cover() {
        let (w, h) = (1280, 720);
        let luma: Vec<u8> = (0..w * h).map(|i| (i % w / 5) as u8).collect();
        let chroma = vec![100 | 200 << 8; w * h / 4];
        let picture = Nv12 { w, h, luma: &luma, chroma: &chroma };
        let small = picture.small(&even_edges(SIDE, w), &even_edges(SIDE, h));
        assert!((0..SPOTS).all(|i| small[0][i] == (i % SIDE) as f32 && small[1][i] == 100.0 && small[2][i] == 200.0));
    }
}
