//! Resizes the planes of NV12 pictures. Every output sample is a weighted sum
//! of the source samples around it (Catmull-Rom), and the weights spread out
//! as the picture gets smaller. Text stays crisp while the zoom moves, and
//! fine lines neither vanish nor flicker in a recording shown small.
//!
//! Rows are resized across first and kept while the next ones need them, so
//! the work per sample is a handful of multiplications.

use std::ops::Range;

/// What the weights of one output sample add up to.
const ONE: i32 = 1 << 14;

/// A sample type that can be resized: a luma byte, or an NV12 chroma pair
/// (U in the low byte, V in the high byte).
pub(crate) trait Sample: Copy + Default + Send + Sync {
    /// Bytes in a sample.
    const PARTS: usize;
    /// Blends toward `b` by `w` (0..=256).
    fn lerp(a: Self, b: Self, w: u32) -> Self;
    /// Resizes one row across, to 64 times its value.
    fn across(src: &[Self], axis: &Axis, out: &mut [i16]);
    /// The row's bytes.
    fn parts(row: &mut [Self]) -> &mut [u8];
}

/// The bytes of a frame held as `u16`, which keeps its chroma pairs aligned.
pub(crate) fn bytes(px: &[u16]) -> &[u8] {
    // SAFETY: u8 has no alignment requirement, and the length is the same.
    unsafe { std::slice::from_raw_parts(px.as_ptr().cast::<u8>(), px.len() * 2) }
}

pub(crate) fn bytes_mut(px: &mut [u16]) -> &mut [u8] {
    // SAFETY: as above, and any two bytes make a u16.
    unsafe { std::slice::from_raw_parts_mut(px.as_mut_ptr().cast::<u8>(), px.len() * 2) }
}

impl Sample for u8 {
    const PARTS: usize = 1;

    #[inline(always)]
    fn lerp(a: u8, b: u8, w: u32) -> u8 {
        ((a as u32 * (256 - w) + b as u32 * w + 128) >> 8) as u8
    }

    fn across(src: &[u8], axis: &Axis, out: &mut [i16]) {
        axis.check(src.len(), out.len());
        // SAFETY: just checked.
        #[cfg(target_arch = "x86_64")]
        let done = unsafe { sse2::across(src, axis, out) };
        #[cfg(not(target_arch = "x86_64"))]
        let done = 0;
        for (i, out) in out.iter_mut().enumerate().skip(done) {
            let (at, w) = axis.taps_of(i);
            let sum: i32 = src[at..at + w.len()].iter().zip(w).map(|(&s, &w)| i32::from(s) * i32::from(w)).sum();
            *out = ((sum + 128) >> 8) as i16;
        }
    }

    fn parts(row: &mut [u8]) -> &mut [u8] {
        row
    }
}

impl Sample for u16 {
    const PARTS: usize = 2;

    #[inline(always)]
    fn lerp(a: u16, b: u16, w: u32) -> u16 {
        // Spread both bytes into 16-bit lanes and blend them in one multiply.
        let spread = |x: u16| (x as u32 & 0xFF) | ((x as u32 & 0xFF00) << 8);
        let r = ((spread(a) * (256 - w) + spread(b) * w + 0x0080_0080) >> 8) & 0x00FF_00FF;
        (r | (r >> 8)) as u16
    }

    fn across(src: &[u16], axis: &Axis, out: &mut [i16]) {
        axis.check(src.len(), out.len() / 2);
        // SAFETY: just checked.
        #[cfg(target_arch = "x86_64")]
        let done = unsafe { sse2::across_pairs(src, axis, out) };
        #[cfg(not(target_arch = "x86_64"))]
        let done = 0;
        for i in done..out.len() / 2 {
            let (at, w) = axis.taps_of(i);
            let (mut u, mut v) = (128, 128);
            for (&s, &w) in src[at..at + w.len()].iter().zip(w) {
                u += i32::from(s & 0xFF) * i32::from(w);
                v += i32::from(s >> 8) * i32::from(w);
            }
            out[2 * i] = (u >> 8) as i16;
            out[2 * i + 1] = (v >> 8) as i16;
        }
    }

    fn parts(row: &mut [u16]) -> &mut [u8] {
        bytes_mut(row)
    }
}

/// Which source samples make each output sample along one axis, and how much
/// each of them counts.
pub(crate) struct Axis {
    /// Source samples per output sample.
    taps: usize,
    first: Vec<u32>,
    /// `taps` weights for each output sample.
    weights: Vec<i16>,
    /// Source samples the axis reads, at most.
    end: usize,
    /// First source sample when the output is a plain copy.
    copy: Option<usize>,
}

impl Axis {
    /// `count` output samples covering `[start, start + span)` of `len`
    /// source samples, in source samples. Past either end the last one is
    /// repeated.
    pub fn new(start: f32, span: f32, count: usize, len: usize) -> Self {
        assert!(len > 0 && span.is_finite() && start.is_finite());
        let step = f64::from(span) / count.max(1) as f64;
        // Making a picture smaller, each output sample averages all it covers.
        let widen = step.max(1.0);
        let taps = if widen > 1.0 { ((4.0 * widen).ceil() as usize).next_multiple_of(8) } else { 4 }.min(len);
        let mut axis = Axis { taps, first: Vec::with_capacity(count), weights: vec![0; count * taps], end: 0, copy: None };
        let last = len as i64 - 1;
        let mut parts = vec![0.0f64; taps];
        for i in 0..count {
            let center = f64::from(start) + (i as f64 + 0.5) * step - 0.5;
            let from = (center - 2.0 * widen).floor() as i64 + 1;
            let to = (center + 2.0 * widen).ceil() as i64;
            let first = from.clamp(0, (len - taps) as i64);
            parts.fill(0.0);
            for j in from..to {
                parts[(j.clamp(0, last) - first).clamp(0, taps as i64 - 1) as usize] += catmull_rom((j as f64 - center) / widen);
            }
            let total: f64 = parts.iter().sum();
            let weights = &mut axis.weights[i * taps..(i + 1) * taps];
            let (mut left, mut largest) = (ONE, 0);
            for (k, (w, &p)) in weights.iter_mut().zip(&parts).enumerate() {
                *w = (p / total * f64::from(ONE)).round() as i16;
                left -= i32::from(*w);
                if p > parts[largest] {
                    largest = k;
                }
            }
            // Rounding must not make a flat area lighter or darker.
            weights[largest] += left as i16;
            axis.first.push(first as u32);
        }
        axis.end = axis.first.iter().max().map_or(0, |&f| f as usize + taps);
        axis.copy = axis.find_copy();
        axis
    }

    /// The axes across an NV12 picture, for luma and chroma: `count` output
    /// pixels covering `[start, start + span)` of `len`. Chroma sits on the
    /// left one of the two pixels it is for (as H.264 has it), so it needs
    /// its own start to stay on the luma at any size.
    pub fn columns(start: f32, span: f32, count: usize, len: usize) -> [Axis; 2] {
        let step = span / count.max(1) as f32;
        let chroma = start / 2.0 + (1.0 - step) / 4.0;
        [Axis::new(start, span, count, len), Axis::new(chroma, span / 2.0, count / 2, len / 2)]
    }

    /// The same from top to bottom, where chroma sits between two pixels.
    pub fn rows(start: f32, span: f32, count: usize, len: usize) -> [Axis; 2] {
        [Axis::new(start, span, count, len), Axis::new(start / 2.0, span / 2.0, count / 2, len / 2)]
    }

    /// The first source sample, if every output sample is just the next one.
    fn find_copy(&self) -> Option<usize> {
        if self.first.is_empty() {
            return None;
        }
        let source = |i: usize| {
            let (at, w) = self.taps_of(i);
            w.iter().position(|&w| i32::from(w) == ONE).map(|k| at + k)
        };
        let from = source(0)?;
        (1..self.first.len()).all(|i| source(i) == Some(from + i)).then_some(from)
    }

    /// First source sample and weights of output sample `i`.
    #[inline(always)]
    fn taps_of(&self, i: usize) -> (usize, &[i16]) {
        (self.first[i] as usize, &self.weights[i * self.taps..(i + 1) * self.taps])
    }

    fn check(&self, src: usize, out: usize) {
        assert!(self.end <= src && out <= self.first.len() && self.weights.len() == self.first.len() * self.taps);
    }
}

fn catmull_rom(x: f64) -> f64 {
    let x = x.abs();
    if x < 1.0 {
        (1.5 * x - 2.5) * x * x + 1.0
    } else if x < 2.0 {
        ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0
    } else {
        0.0
    }
}

/// A resized plane, made row by row from top to bottom.
pub(crate) struct Resized<'a, S> {
    src: &'a [S],
    /// Samples per source row.
    stride: usize,
    xs: &'a Axis,
    ys: &'a Axis,
    /// Source rows resized across: row `r` is in line `r % taps`.
    lines: Vec<i16>,
    /// Source rows that are in `lines`.
    held: Range<usize>,
}

impl<'a, S: Sample> Resized<'a, S> {
    pub fn new(src: &'a [S], stride: usize, xs: &'a Axis, ys: &'a Axis) -> Self {
        assert!(xs.end <= stride && ys.end * stride <= src.len());
        Self { src, stride, xs, ys, lines: vec![0; ys.taps * xs.first.len() * S::PARTS], held: 0..0 }
    }

    /// Writes output row `y`. Going down the rows costs the least.
    pub fn row(&mut self, y: usize, out: &mut [S]) {
        let wide = self.xs.first.len();
        assert_eq!(out.len(), wide);
        if let (Some(x), Some(top)) = (self.xs.copy, self.ys.copy) {
            out.copy_from_slice(&self.src[(top + y) * self.stride + x..][..wide]);
            return;
        }
        let (first, weights) = self.ys.taps_of(y);
        let taps = weights.len();
        let line = wide * S::PARTS;
        let needed = first..first + taps;
        let new = if self.held.contains(&first) { self.held.end..needed.end } else { needed.clone() };
        for r in new {
            let to = &mut self.lines[r % taps * line..][..line];
            S::across(&self.src[r * self.stride..][..self.stride], self.xs, to);
        }
        self.held = needed;
        down(&self.lines, line, first, weights, S::parts(out));
    }
}

/// Adds up the lines of one output row. Line `k` of the row is line
/// `(first + k) % taps` of `lines`, each `line` values long.
fn down(lines: &[i16], line: usize, first: usize, weights: &[i16], out: &mut [u8]) {
    let taps = weights.len();
    assert!(out.len() == line && lines.len() == taps * line);
    #[cfg(target_arch = "x86_64")]
    let done = if taps.is_multiple_of(2) { unsafe { sse2::down(lines, first, weights, out) } } else { 0 };
    #[cfg(not(target_arch = "x86_64"))]
    let done = 0;
    // In short pieces, whose sums stay in the processor's nearest memory.
    const PIECE: usize = 256;
    let mut sums = [0i32; PIECE];
    for from in (done..line).step_by(PIECE) {
        let to = (from + PIECE).min(line);
        let sums = &mut sums[..to - from];
        sums.fill(1 << 19);
        for (k, &w) in weights.iter().enumerate() {
            for (sum, &v) in sums.iter_mut().zip(&lines[(first + k) % taps * line..][from..to]) {
                *sum += i32::from(v) * i32::from(w);
            }
        }
        for (o, sum) in out[from..to].iter_mut().zip(sums) {
            *o = (*sum >> 20).clamp(0, 255) as u8;
        }
    }
}

/// The same sums eight values at a time; every 64-bit PC has SSE2. Each
/// function returns how far it got, and leaves the rest to the plain loops.
#[cfg(target_arch = "x86_64")]
mod sse2 {
    use super::Axis;
    use std::arch::x86_64::*;

    /// 64 times the value, from weights that add up to `ONE`.
    #[inline(always)]
    unsafe fn scaled(sum: __m128i) -> __m128i {
        _mm_srai_epi32::<8>(_mm_add_epi32(sum, _mm_set1_epi32(128)))
    }

    /// # Safety
    /// `axis.check` must have passed for `src` and `out`.
    pub unsafe fn across(src: &[u8], axis: &Axis, out: &mut [i16]) -> usize {
        let zero = _mm_setzero_si128();
        let (first, weights) = (axis.first.as_ptr(), axis.weights.as_ptr());
        let taps = axis.taps;
        let n = out.len() & !7;
        if taps == 4 {
            let four = |i: usize| src.as_ptr().add(*first.add(i) as usize).cast::<i32>().read_unaligned();
            let sums = |i: usize| {
                let bytes = _mm_set_epi32(four(i + 3), four(i + 2), four(i + 1), four(i));
                let w = weights.add(4 * i);
                let a = _mm_castsi128_ps(_mm_madd_epi16(_mm_unpacklo_epi8(bytes, zero), _mm_loadu_si128(w.cast())));
                let b = _mm_castsi128_ps(_mm_madd_epi16(_mm_unpackhi_epi8(bytes, zero), _mm_loadu_si128(w.add(8).cast())));
                let even = _mm_castps_si128(_mm_shuffle_ps::<0b10_00_10_00>(a, b));
                let odd = _mm_castps_si128(_mm_shuffle_ps::<0b11_01_11_01>(a, b));
                scaled(_mm_add_epi32(even, odd))
            };
            for i in (0..n).step_by(8) {
                _mm_storeu_si128(out.as_mut_ptr().add(i).cast(), _mm_packs_epi32(sums(i), sums(i + 4)));
            }
            return n;
        }
        if !taps.is_multiple_of(8) {
            return 0;
        }
        let one = |i: usize| {
            let (s, w) = (src.as_ptr().add(*first.add(i) as usize), weights.add(taps * i));
            let mut sum = zero;
            for k in (0..taps).step_by(8) {
                let bytes = _mm_unpacklo_epi8(_mm_loadl_epi64(s.add(k).cast()), zero);
                sum = _mm_add_epi32(sum, _mm_madd_epi16(bytes, _mm_loadu_si128(w.add(k).cast())));
            }
            sum
        };
        let sums = |i: usize| {
            let (a, b, c, d) = (one(i), one(i + 1), one(i + 2), one(i + 3));
            let ab = _mm_add_epi32(_mm_unpacklo_epi32(a, b), _mm_unpackhi_epi32(a, b));
            let cd = _mm_add_epi32(_mm_unpacklo_epi32(c, d), _mm_unpackhi_epi32(c, d));
            scaled(_mm_add_epi32(_mm_unpacklo_epi64(ab, cd), _mm_unpackhi_epi64(ab, cd)))
        };
        for i in (0..n).step_by(8) {
            _mm_storeu_si128(out.as_mut_ptr().add(i).cast(), _mm_packs_epi32(sums(i), sums(i + 4)));
        }
        n
    }

    /// # Safety
    /// As [`across`]; `out` holds two values for each output sample.
    pub unsafe fn across_pairs(src: &[u16], axis: &Axis, out: &mut [i16]) -> usize {
        let taps = axis.taps;
        if !taps.is_multiple_of(4) {
            return 0;
        }
        let zero = _mm_setzero_si128();
        let one = |i: usize| {
            let s = src.as_ptr().add(*axis.first.as_ptr().add(i) as usize);
            let w = axis.weights.as_ptr().add(taps * i);
            let mut sum = zero;
            for k in (0..taps).step_by(4) {
                // u0 v0 u1 v1 | u2 v2 u3 v3, then u0 u1 v0 v1 | u2 u3 v2 v3.
                let pairs = _mm_unpacklo_epi8(_mm_loadl_epi64(s.add(k).cast()), zero);
                let pairs = _mm_shufflehi_epi16::<0b11_01_10_00>(_mm_shufflelo_epi16::<0b11_01_10_00>(pairs));
                let w = _mm_shuffle_epi32::<0b01_01_00_00>(_mm_loadl_epi64(w.add(k).cast()));
                sum = _mm_add_epi32(sum, _mm_madd_epi16(pairs, w));
            }
            _mm_add_epi32(sum, _mm_unpackhi_epi64(sum, sum))
        };
        let n = (out.len() / 2) & !1;
        for i in (0..n).step_by(2) {
            let both = scaled(_mm_unpacklo_epi64(one(i), one(i + 1)));
            _mm_storel_epi64(out.as_mut_ptr().add(2 * i).cast(), _mm_packs_epi32(both, both));
        }
        n
    }

    /// # Safety
    /// `lines` holds as many lines as there are weights, an even number, each
    /// as long as `out`.
    pub unsafe fn down(lines: &[i16], first: usize, weights: &[i16], out: &mut [u8]) -> usize {
        let taps = weights.len();
        let line = |k: usize| lines.as_ptr().add((first + k) % taps * out.len());
        let pairs: Vec<_> = (0..taps / 2)
            .map(|k| {
                let (a, b) = (weights[2 * k], weights[2 * k + 1]);
                (line(2 * k), line(2 * k + 1), _mm_set1_epi32((i32::from(b) << 16) | (i32::from(a) & 0xFFFF)))
            })
            .collect();
        let half = _mm_set1_epi32(1 << 19);
        let eight = |i: usize| {
            let (mut lo, mut hi) = (half, half);
            for &(a, b, w) in &pairs {
                let (a, b) = (_mm_loadu_si128(a.add(i).cast()), _mm_loadu_si128(b.add(i).cast()));
                lo = _mm_add_epi32(lo, _mm_madd_epi16(_mm_unpacklo_epi16(a, b), w));
                hi = _mm_add_epi32(hi, _mm_madd_epi16(_mm_unpackhi_epi16(a, b), w));
            }
            _mm_packs_epi32(_mm_srai_epi32::<20>(lo), _mm_srai_epi32::<20>(hi))
        };
        let n = out.len() & !15;
        for i in (0..n).step_by(16) {
            _mm_storeu_si128(out.as_mut_ptr().add(i).cast(), _mm_packus_epi16(eight(i), eight(i + 8)));
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resizes a plane by the definition, without any of the shortcuts.
    fn exact(src: &[f64], (sw, sh): (usize, usize), view: (f32, f32, f32, f32), (w, h): (usize, usize)) -> Vec<f64> {
        let weights = |start: f32, span: f32, count: usize, len: usize| -> Vec<Vec<f64>> {
            let step = f64::from(span) / count as f64;
            let widen = step.max(1.0);
            (0..count)
                .map(|i| {
                    let center = f64::from(start) + (i as f64 + 0.5) * step - 0.5;
                    let mut row = vec![0.0; len];
                    for j in (center - 2.0 * widen).floor() as i64..=(center + 2.0 * widen).ceil() as i64 {
                        row[j.clamp(0, len as i64 - 1) as usize] += catmull_rom((j as f64 - center) / widen);
                    }
                    let total: f64 = row.iter().sum();
                    row.iter().map(|w| w / total).collect()
                })
                .collect()
        };
        let (xs, ys) = (weights(view.0, view.2, w, sw), weights(view.1, view.3, h, sh));
        let mut out = Vec::new();
        for wy in &ys {
            for wx in &xs {
                let mut sum = 0.0;
                for (row, wy) in src.chunks(sw).zip(wy).filter(|(_, &wy)| wy != 0.0) {
                    sum += wy * row.iter().zip(wx).map(|(s, w)| s * w).sum::<f64>();
                }
                out.push(sum.clamp(0.0, 255.0));
            }
        }
        out
    }

    fn resize<S: Sample>(src: &[S], (sw, sh): (usize, usize), view: (f32, f32, f32, f32), (w, h): (usize, usize)) -> Vec<S> {
        let (xs, ys) = (Axis::new(view.0, view.2, w, sw), Axis::new(view.1, view.3, h, sh));
        let mut rows = Resized::new(src, sw, &xs, &ys);
        let mut out = vec![S::default(); w * h];
        for (y, row) in out.chunks_mut(w).enumerate() {
            rows.row(y, row);
        }
        out
    }

    fn noise(n: usize) -> Vec<u8> {
        (0..n as u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect()
    }

    #[test]
    fn resizing_follows_its_definition_at_every_scale() {
        let (sw, sh) = (61, 47);
        let luma = noise(sw * sh);
        let pairs: Vec<u16> = noise(sw * sh * 2).as_chunks::<2>().0.iter().map(|p| u16::from_le_bytes(*p)).collect();
        let as_f64 = |v: &[u8]| v.iter().map(|&b| f64::from(b)).collect::<Vec<_>>();
        for (view, size) in [
            ((0.0, 0.0, 61.0, 47.0), (61, 47)),   // as it is
            ((3.0, 5.0, 40.0, 30.0), (40, 30)),   // a part of it
            ((7.3, 9.8, 25.6, 19.2), (64, 48)),   // enlarged
            ((0.0, 0.0, 61.0, 47.0), (52, 40)),   // a little smaller
            ((0.0, 0.0, 61.0, 47.0), (17, 13)),   // much smaller
            ((0.0, 0.0, 61.0, 47.0), (3, 2)),     // tiny
            ((-9.0, -7.5, 80.0, 60.0), (100, 75)), // past the edges
        ] {
            let near = |got: &[u8], want: &[f64], what: &str| {
                for (i, (&g, w)) in got.iter().zip(want).enumerate() {
                    assert!((f64::from(g) - w).abs() < 0.75, "{what} {view:?} to {size:?}: sample {i} is {g}, not {w:.2}");
                }
            };
            near(&resize(&luma, (sw, sh), view, size), &exact(&as_f64(&luma), (sw, sh), view, size), "luma");
            let got = resize(&pairs, (sw, sh), view, size);
            for (part, shift) in [("u", 0), ("v", 8)] {
                let one = |v: &[u16]| v.iter().map(|p| (p >> shift) as u8).collect::<Vec<_>>();
                near(&one(&got), &exact(&as_f64(&one(&pairs)), (sw, sh), view, size), part);
            }
        }
    }

    #[test]
    fn flat_areas_keep_their_exact_colour() {
        for value in [0u8, 16, 17, 128, 235, 255] {
            for count in [5, 33, 64, 200] {
                let out = resize(&vec![value; 64 * 8], (64, 8), (1.3, 0.4, 61.1, 6.9), (count, 11));
                assert!(out.iter().all(|&v| v == value), "{value} became {:?}", out.iter().find(|&&v| v != value));
            }
        }
    }

    #[test]
    fn colour_stays_on_its_pixels_when_a_picture_is_resized() {
        // A slope in both planes: chroma sample i belongs to pixel 2i across
        // and to the middle of pixels 2i and 2i + 1 down.
        let (n, value) = (128, |at: f64| 40.0 + at);
        let luma: Vec<u8> = (0..n).map(|i| value(i as f64) as u8).collect();
        let across: Vec<u8> = (0..n / 2).map(|i| value(2.0 * i as f64) as u8).collect();
        let down: Vec<u8> = (0..n / 2).map(|i| value(2.0 * i as f64 + 0.5).round() as u8).collect();
        for (start, span, count) in [(16.0, 64.0, 128), (10.7, 80.0, 200), (4.0, 120.0, 60)] {
            for (axes, chroma, beside) in [
                (Axis::columns(start, span, count, n), &across, 0.0),
                (Axis::rows(start, span, count, n), &down, 0.5),
            ] {
                let [l, c] = &axes;
                let one = |src: &[u8], xs: &Axis| {
                    let mut out = vec![0i16; xs.first.len()];
                    u8::across(src, xs, &mut out);
                    out.iter().map(|&v| f64::from(v) / 64.0).collect::<Vec<_>>()
                };
                let (l, c) = (one(&luma, l), one(chroma, c));
                for i in 4..count / 2 - 4 {
                    let pixel = l[2 * i] + (l[2 * i + 1] - l[2 * i]) * beside;
                    assert!((c[i] - pixel).abs() < 0.6, "{start} {span} {count}: chroma {i} is {}, luma {pixel}", c[i]);
                }
            }
        }
    }

    #[test]
    fn rows_can_be_asked_for_in_any_order() {
        let src = noise(40 * 40);
        let (xs, ys) = (Axis::new(2.5, 30.0, 50, 40), Axis::new(1.5, 33.0, 60, 40));
        let mut rows = Resized::new(&src, 40, &xs, &ys);
        let mut in_order = vec![vec![0u8; 50]; 60];
        for (y, row) in in_order.iter_mut().enumerate() {
            rows.row(y, row);
        }
        for y in [40, 7, 8, 59, 0, 30] {
            let mut row = vec![0u8; 50];
            rows.row(y, &mut row);
            assert_eq!(row, in_order[y], "row {y}");
        }
    }

    #[test]
    fn a_picture_smaller_than_the_filter_can_be_resized() {
        assert_eq!(resize(&[80u8], (1, 1), (0.0, 0.0, 1.0, 1.0), (6, 5)), vec![80; 30]);
        let out = resize(&[0u8, 200], (2, 1), (0.0, 0.0, 2.0, 1.0), (8, 1));
        assert!(out.is_sorted() && out[0] == 0 && out[7] >= 200, "{out:?}");
    }

    /// Peak signal-to-noise ratio of `got` against the exact `want`.
    fn psnr(got: &[u8], want: &[f64]) -> f64 {
        let mse = got.iter().zip(want).map(|(&g, w)| (f64::from(g) - w).powi(2)).sum::<f64>() / got.len() as f64;
        10.0 * (255.0f64.powi(2) / mse).log10()
    }

    /// A picture that is known everywhere, not only at its samples: rings
    /// that get finer outward, up to `finest` cycles per sample.
    fn rings(x: f64, y: f64, size: f64, finest: f64) -> f64 {
        let r2 = (x * x + y * y) / (2.0 * size * size);
        128.0 + 100.0 * (std::f64::consts::PI * finest * r2 * size).cos()
    }

    #[test]
    fn a_zoomed_picture_is_close_to_the_real_thing() {
        // Detail of up to 0.3 cycles per sample: strokes 1.7 samples wide.
        let n = 256;
        let src: Vec<u8> = (0..n * n).map(|i| rings((i % n) as f64, (i / n) as f64, n as f64, 0.3).round() as u8).collect();
        for zoom in [1.3f32, 2.0, 2.7] {
            let view = (40.37, 61.81, 128.0, 96.0);
            let (w, h) = ((view.2 * zoom) as usize, (view.3 * zoom) as usize);
            let want: Vec<f64> = (0..w * h)
                .map(|i| {
                    let at = |i: usize, start: f32, span: f32, count: usize| f64::from(start) + (i as f64 + 0.5) * f64::from(span) / count as f64 - 0.5;
                    rings(at(i % w, view.0, view.2, w), at(i / w, view.1, view.3, h), n as f64, 0.3)
                })
                .collect();
            let quality = psnr(&resize(&src, (n, n), view, (w, h)), &want);
            // Blending the two nearest samples reaches 25 dB.
            assert!(quality > 30.0, "{quality:.1} dB at {zoom}x");
        }
    }

    #[test]
    fn detail_too_fine_for_a_smaller_picture_turns_grey_instead_of_flickering() {
        // Lines one sample apart, shown at 0.6 times the size, at two places
        // half a sample apart.
        let n = 240;
        let src: Vec<u8> = (0..n * n).map(|i| if i % n % 2 == 0 { 228 } else { 28 }).collect();
        for start in [0.0, 0.5] {
            let out = resize(&src, (n, n), (start, 0.0, 200.0, 200.0), (120, 120));
            let (lo, hi) = (out.iter().min().unwrap(), out.iter().max().unwrap());
            assert!(*lo > 100 && *hi < 156, "lines from {lo} to {hi} at {start}");
        }
    }

    #[test]
    #[ignore = "benchmark; run with --ignored --nocapture"]
    fn resize_speed() {
        let (w, h) = (1920, 1080);
        let (luma, chroma) = (noise(w * h), vec![0x7080u16; w * h / 4]);
        let mut out = vec![0u8; w * h];
        let mut out2 = vec![0u16; w * h / 4];
        for (name, scale) in [("copied", 1.0f32), ("zoomed 2x", 0.5), ("0.88x", 1.0 / 0.88), ("0.5x", 2.0)] {
            // The view may reach past the picture; only the time counts here.
            let frames = 60;
            let t = std::time::Instant::now();
            for i in 0..frames {
                let at = if scale == 1.0 { 0.0 } else { i as f32 * 0.31 };
                let (vw, vh) = (w as f32 * scale, h as f32 * scale);
                let (xs, ys) = (Axis::new(at, vw, w, w), Axis::new(at, vh, h, h));
                let mut rows = Resized::new(&luma, w, &xs, &ys);
                out.chunks_mut(w).enumerate().for_each(|(y, row)| rows.row(y, row));
                let (xs, ys) = (Axis::new(at / 2.0, vw / 2.0, w / 2, w / 2), Axis::new(at / 2.0, vh / 2.0, h / 2, h / 2));
                let mut rows = Resized::new(&chroma, w / 2, &xs, &ys);
                out2.chunks_mut(w / 2).enumerate().for_each(|(y, row)| rows.row(y, row));
            }
            println!("{name}: {:.2} ms per 1080p frame on one core", t.elapsed().as_secs_f64() * 1e3 / frames as f64);
        }
    }
}
