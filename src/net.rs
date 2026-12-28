//! Runs the two small neural networks that look at the camera picture: one
//! tells the person from the room behind them, the other finds faces (see
//! `assets/models`).
//!
//! The ONNX files are read as they were published. Only what these networks
//! need is understood: anything else is an error, never a wrong picture.
//! Numbers are kept pixel by pixel, all channels of one next to each other,
//! and the inner loops have fixed sizes, so the compiler can keep their sums
//! in vector registers.

use anyhow::{bail, ensure, Context, Result};
use std::collections::HashMap;

/// Numbers for every pixel: height, width, channels.
#[derive(Default)]
pub struct Map {
    pub h: usize,
    pub w: usize,
    pub c: usize,
    pub v: Vec<f32>,
}

impl Map {
    /// Changes the size. What the numbers are after that is not defined.
    fn sized(&mut self, h: usize, w: usize, c: usize) {
        (self.h, self.w, self.c) = (h, w, c);
        self.v.resize(h * w * c, 0.0);
    }
}

/// What follows a layer, done while its numbers are still at hand.
#[derive(Clone, Copy, PartialEq)]
enum Then {
    Nothing,
    Relu,
    HardSwish,
    Sigmoid,
}

/// Weights and offsets of a layer. The outputs are cut into groups (see
/// [`groups`]); a group's weights lie together.
struct Layer {
    outputs: usize,
    kernel: usize,
    stride: usize,
    pad: usize,
    weights: Vec<f32>,
    bias: Vec<f32>,
    then: Then,
}

enum Op {
    /// Every output from every channel of the pixels under the kernel.
    Dense(Layer),
    /// Every channel by itself.
    Depthwise(Layer),
    /// Every pixel becomes 2 x 2 pixels of one channel.
    Unfold(Layer),
    Mean,
    /// Half as large; the largest of 2 x 2 pixels.
    Largest,
    /// Twice as large, with straight lines between pixels or without.
    Double { smooth: bool },
    Add,
    Mul,
    Only(Then),
}

struct Step {
    op: Op,
    a: usize,
    b: usize,
    out: usize,
}

pub struct Net {
    steps: Vec<Step>,
    maps: usize,
    outputs: HashMap<String, usize>,
}

/// Memory for the runs of one network, used again by the next one.
#[derive(Default)]
pub struct Desk(Vec<Map>);

impl Desk {
    /// The picture to look at, of a new size: all numbers have to be set.
    pub fn input(&mut self, h: usize, w: usize) -> &mut [f32] {
        if self.0.is_empty() {
            self.0.push(Map::default());
        }
        self.0[0].sized(h, w, 3);
        &mut self.0[0].v
    }
}

impl Net {
    pub fn read(onnx: &[u8]) -> Result<Self> {
        let model = Message(onnx);
        let graph = Message(model.bytes(7)?.context("no graph")?);
        let mut tensors = HashMap::new();
        for t in graph.all(5) {
            let t = Message(t?);
            if t.number(2)? == Some(1) {
                let data = t.bytes(9)?.unwrap_or_default();
                let v = data.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect::<Vec<f32>>();
                let dims = t.numbers(1)?.into_iter().map(|d| d as usize).collect::<Vec<_>>();
                ensure!(dims.iter().product::<usize>() == v.len(), "a tensor of the wrong size");
                tensors.insert(t.text(8)?, (dims, v));
            }
        }
        // Which map holds a name's numbers, in the order they are made.
        let mut maps = HashMap::from([(Message(graph.bytes(11)?.context("no input")?).text(1)?, 0)]);
        let mut steps: Vec<Step> = Vec::new();
        for node in graph.all(1) {
            let node = Message(node?);
            let kind = node.text(4)?;
            let names = node.all(1).map(|n| Ok(std::str::from_utf8(n?)?)).collect::<Result<Vec<_>>>()?;
            // The shapes worked out on the way only say "twice as large".
            if ["Shape", "Slice", "Concat"].contains(&kind) {
                continue;
            }
            let attribute = |name: &str| -> Result<Message> {
                for a in node.all(5) {
                    let a = Message(a?);
                    if a.text(1)? == name {
                        return Ok(a);
                    }
                }
                Ok(Message(&[]))
            };
            let map = |i: usize| names.get(i).and_then(|n| maps.get(n)).copied().context("a map from nowhere");
            let a = map(0)?;
            let out = node.text(2)?;
            let layer = || -> Result<(Vec<usize>, Layer, &Vec<f32>)> {
                let tensor = |i: usize| names.get(i).and_then(|n| tensors.get(n)).context("a layer without weights");
                let ((shape, weights), (_, bias)) = (tensor(1)?, tensor(2)?);
                let (stride, pads) = (attribute("strides")?.numbers(8)?, attribute("pads")?.numbers(8)?);
                ensure!(
                    shape.len() == 4 && shape[2] == shape[3] && stride[0] == stride[1] && pads[0] == pads[1],
                    "a lopsided layer"
                );
                let layer = Layer {
                    outputs: bias.len(),
                    kernel: shape[2],
                    stride: stride[0] as usize,
                    pad: pads[0] as usize,
                    weights: Vec::with_capacity(weights.len()),
                    bias: bias.clone(),
                    then: Then::Nothing,
                };
                Ok((shape.clone(), layer, weights))
            };
            let op = match kind {
                "Conv" => {
                    let (shape, mut layer, w) = layer()?;
                    let (inputs, taps) = (shape[1], shape[2] * shape[3]);
                    ensure!(shape[0] == layer.outputs, "weights of the wrong size");
                    // From output, input, pixel to group, pixel, input, output.
                    for (from, n) in groups(layer.outputs) {
                        for (tap, i) in (0..taps).flat_map(|tap| (0..inputs).map(move |i| (tap, i))) {
                            layer.weights.extend((from..from + n).map(|o| w[(o * inputs + i) * taps + tap]));
                        }
                    }
                    if attribute("group")?.number(3)? == Some(layer.outputs as u64) && layer.outputs > 1 {
                        Op::Depthwise(layer)
                    } else {
                        Op::Dense(layer)
                    }
                }
                "ConvTranspose" => {
                    let (shape, mut layer, w) = layer()?;
                    ensure!(shape[1..] == [1, 2, 2] && layer.stride == 2 && layer.outputs == 1, "an odd last layer");
                    // The four pixels are four outputs of a plain layer.
                    layer.outputs = 4;
                    layer.bias = vec![layer.bias[0]; 4];
                    layer.weights = w.clone();
                    Op::Unfold(layer)
                }
                "Relu" => Op::Only(Then::Relu),
                "HardSwish" => Op::Only(Then::HardSwish),
                "Sigmoid" => Op::Only(Then::Sigmoid),
                "ReduceMean" => Op::Mean,
                "MaxPool" => {
                    ensure!(attribute("kernel_shape")?.numbers(8)? == [2, 2], "an odd pool");
                    Op::Largest
                }
                "Resize" => Op::Double { smooth: attribute("mode")?.text(4)? == "linear" },
                "Add" => Op::Add,
                "Mul" => Op::Mul,
                // Only another view of numbers that already lie this way.
                "Transpose" if attribute("perm")?.numbers(8)? == [0, 2, 3, 1] => {
                    maps.insert(out, a);
                    continue;
                }
                "Reshape" => {
                    maps.insert(out, a);
                    continue;
                }
                other => bail!("the network uses {other}"),
            };
            // A layer does what follows it itself. In both networks nothing
            // else reads the numbers in between.
            if let (Op::Only(then), Some(Step { op: Op::Dense(l) | Op::Depthwise(l) | Op::Unfold(l), out: made, .. })) =
                (&op, steps.last_mut())
            {
                if *made == a && l.then == Then::Nothing {
                    l.then = *then;
                    maps.insert(out, a);
                    continue;
                }
            }
            let b = if matches!(op, Op::Add | Op::Mul) { map(1)? } else { a };
            let next = steps.len() + 1;
            maps.insert(out, next);
            steps.push(Step { op, a, b, out: next });
        }
        let mut outputs = HashMap::new();
        for o in graph.all(12) {
            let name = Message(o?).text(1)?;
            outputs.insert(name.to_string(), *maps.get(name).context("an output from nowhere")?);
        }
        let mut net = Self { maps: steps.len() + 1, steps, outputs };
        net.share_maps();
        Ok(net)
    }

    /// Lets maps that are never needed at the same time use the same memory,
    /// preferably what was in use last: it is still close to the processor.
    fn share_maps(&mut self) {
        let mut last_use = vec![0; self.maps];
        for (i, s) in self.steps.iter().enumerate() {
            (last_use[s.a], last_use[s.b]) = (i, i);
        }
        for out in self.outputs.values() {
            last_use[*out] = usize::MAX;
        }
        let mut place = vec![0; self.maps];
        let (mut free, mut places) = (Vec::new(), 1);
        for (i, s) in self.steps.iter_mut().enumerate() {
            let (a, b) = (s.a, s.b);
            place[s.out] = free.pop().unwrap_or_else(|| {
                places += 1;
                places - 1
            });
            (s.a, s.b, s.out) = (place[a], place[b], place[s.out]);
            for m in [a, b] {
                // The input stays: it is where the caller puts pictures.
                if last_use[m] == i && m != 0 && !free.contains(&place[m]) {
                    free.push(place[m]);
                }
            }
        }
        for out in self.outputs.values_mut() {
            *out = place[*out];
        }
        self.maps = places;
    }

    /// Looks at the picture last put into [`Desk::input`].
    pub fn run(&self, desk: &mut Desk) {
        desk.0.resize_with(self.maps, Map::default);
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            // SAFETY: the processor has what this was compiled for.
            return unsafe { self.run_avx2(&mut desk.0) };
        }
        // Every 64-bit ARM processor multiplies and adds in one step.
        self.run_with::<{ cfg!(target_arch = "aarch64") }>(&mut desk.0);
    }

    pub fn output<'d>(&self, desk: &'d Desk, name: &str) -> &'d Map {
        &desk.0[self.outputs[name]]
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma")]
    fn run_avx2(&self, maps: &mut [Map]) {
        self.run_with::<true>(maps);
    }

    #[inline(always)]
    fn run_with<const FMA: bool>(&self, maps: &mut [Map]) {
        for step in &self.steps {
            let mut out = std::mem::take(&mut maps[step.out]);
            step.op.run::<FMA>(&maps[step.a], &maps[step.b], &mut out);
            maps[step.out] = out;
        }
    }
}

/// Splits `n` outputs into groups of 16, 8, 4, and 1: `(first, how many)`.
fn groups(n: usize) -> impl Iterator<Item = (usize, usize)> {
    let mut from = 0;
    std::iter::from_fn(move || {
        let len = [16, 8, 4, 1].into_iter().find(|len| from + len <= n)?;
        from += len;
        Some((from - len, len))
    })
}

/// `sum + a * b`
#[inline(always)]
fn add<const FMA: bool>(sum: f32, a: f32, b: f32) -> f32 {
    if FMA {
        a.mul_add(b, sum)
    } else {
        sum + a * b
    }
}

impl Then {
    #[inline(always)]
    fn apply<const FMA: bool>(self, v: &mut [f32]) {
        match self {
            Then::Nothing => {}
            Then::Relu => v.iter_mut().for_each(|x| *x = x.max(0.0)),
            Then::HardSwish => v.iter_mut().for_each(|x| *x *= ((*x + 3.0) * (1.0 / 6.0)).clamp(0.0, 1.0)),
            Then::Sigmoid => v.iter_mut().for_each(|x| *x = 1.0 / (1.0 + exp::<FMA>(-*x))),
        }
    }
}

/// e to the `x`, right to six digits, in steps the compiler can turn into
/// vector code.
#[inline(always)]
fn exp<const FMA: bool>(x: f32) -> f32 {
    let x = x.clamp(-87.0, 87.0);
    // x = n ln 2 + r. Adding 1.5 * 2^23 leaves n in the lowest bits.
    let n = add::<FMA>(12_582_912.0, x, std::f32::consts::LOG2_E);
    let bits = n.to_bits();
    let n = n - 12_582_912.0;
    let r = add::<FMA>(add::<FMA>(x, n, -0.693_359_4), n, 2.121_944_4e-4);
    let mut p = 1.0 / 720.0;
    for c in [1.0 / 120.0, 1.0 / 24.0, 1.0 / 6.0, 0.5, 1.0, 1.0] {
        p = add::<FMA>(c, p, r);
    }
    p * f32::from_bits((bits << 23).wrapping_add(127 << 23))
}

/// Pixels worked on at the same time: with 16 outputs each they fill the
/// vector registers of an AVX2 processor.
const ABREAST: usize = 6;

impl Layer {
    /// `P` pixels at once: `inputs` holds what lies under the kernel for each
    /// of them, `out` gets all their outputs.
    #[inline(always)]
    fn dense<const FMA: bool, const P: usize>(&self, inputs: [&[f32]; P], out: &mut [f32]) {
        let mut weights = &self.weights[..];
        for (from, n) in groups(self.outputs) {
            let (w, rest) = weights.split_at(inputs[0].len() * n);
            weights = rest;
            match n {
                16 => self.dense_group::<FMA, P, 16>(inputs, w, from, out),
                8 => self.dense_group::<FMA, P, 8>(inputs, w, from, out),
                4 => self.dense_group::<FMA, P, 4>(inputs, w, from, out),
                _ => self.dense_group::<FMA, P, 1>(inputs, w, from, out),
            }
        }
    }

    #[inline(always)]
    fn dense_group<const FMA: bool, const P: usize, const N: usize>(
        &self,
        inputs: [&[f32]; P],
        weights: &[f32],
        from: usize,
        out: &mut [f32],
    ) {
        let weights = weights.as_chunks::<N>().0;
        let inputs = inputs.map(|i| &i[..weights.len()]);
        let bias: [f32; N] = self.bias[from..from + N].try_into().expect("a whole group");
        let mut sums = [bias; P];
        for (i, w) in weights.iter().enumerate() {
            for p in 0..P {
                let x = inputs[p][i];
                for n in 0..N {
                    sums[p][n] = add::<FMA>(sums[p][n], w[n], x);
                }
            }
        }
        for (sum, out) in sums.iter_mut().zip(out.chunks_exact_mut(self.outputs)) {
            self.then.apply::<FMA>(sum);
            out[from..from + N].copy_from_slice(sum);
        }
    }

    /// Runs [`Layer::dense`] over a map whose pixels are the inputs.
    #[inline(always)]
    fn pixels<const FMA: bool>(&self, a: &Map, out: &mut [f32]) {
        let (sixes, rest) = (a.v.chunks_exact(a.c * ABREAST), a.v.chunks_exact(a.c * ABREAST).remainder());
        let (all, last) = out.split_at_mut(sixes.len() * ABREAST * self.outputs);
        for (i, o) in sixes.zip(all.chunks_exact_mut(ABREAST * self.outputs)) {
            self.dense::<FMA, ABREAST>(std::array::from_fn(|p| &i[p * a.c..][..a.c]), o);
        }
        for (i, o) in rest.chunks_exact(a.c).zip(last.chunks_exact_mut(self.outputs)) {
            self.dense::<FMA, 1>([i], o);
        }
    }

    /// The same for a kernel of several pixels.
    #[inline(always)]
    fn patches<const FMA: bool>(&self, a: &Map, out: &mut Map) {
        let size = self.kernel * self.kernel * a.c;
        let mut under = vec![0.0; size * ABREAST];
        let w = out.w;
        for (first, o) in out.v.chunks_mut(ABREAST * self.outputs).enumerate() {
            let n = o.len() / self.outputs;
            for p in 0..n {
                let (y, x) = ((first * ABREAST + p) / w, (first * ABREAST + p) % w);
                self.gather(a, y, x, &mut under[p * size..][..size]);
            }
            if n == ABREAST {
                self.dense::<FMA, ABREAST>(std::array::from_fn(|p| &under[p * size..][..size]), o);
            } else {
                for (p, o) in o.chunks_exact_mut(self.outputs).enumerate() {
                    self.dense::<FMA, 1>([&under[p * size..][..size]], o);
                }
            }
        }
    }

    /// Copies what lies under the kernel for output pixel (y, x), zeros
    /// outside of the picture.
    #[inline(always)]
    fn gather(&self, a: &Map, y: usize, x: usize, under: &mut [f32]) {
        let k = self.kernel;
        for (row, under) in under.chunks_exact_mut(k * a.c).enumerate() {
            let (y, x) = (y * self.stride + row, x * self.stride);
            if y < self.pad || y - self.pad >= a.h {
                under.fill(0.0);
            } else if x >= self.pad && x - self.pad + k <= a.w {
                let from = ((y - self.pad) * a.w + x - self.pad) * a.c;
                under.copy_from_slice(&a.v[from..from + k * a.c]);
            } else {
                for (col, under) in under.chunks_exact_mut(a.c).enumerate() {
                    if x + col >= self.pad && x + col - self.pad < a.w {
                        let from = ((y - self.pad) * a.w + x + col - self.pad) * a.c;
                        under.copy_from_slice(&a.v[from..from + a.c]);
                    } else {
                        under.fill(0.0);
                    }
                }
            }
        }
    }

    #[inline(always)]
    fn depthwise<const FMA: bool>(&self, a: &Map, out: &mut Map) {
        let (w, c) = (out.w, self.outputs);
        // The part of the kernel that lies inside of `len` pixels.
        let inside = |at: usize, len: usize| {
            let from = at * self.stride;
            (self.pad.saturating_sub(from), self.kernel.min(len + self.pad - from))
        };
        for (y, row) in out.v.chunks_exact_mut(w * c).enumerate() {
            let rows = inside(y, a.h);
            for (x, o) in row.chunks_exact_mut(c).enumerate() {
                let cols = inside(x, a.w);
                // Where the kernel's first pixel lies, if it is inside.
                let at = ((y * self.stride + rows.0 - self.pad) * a.w + x * self.stride + cols.0 - self.pad) * c;
                let under = &a.v[at..];
                for (from, n) in groups(c) {
                    match n {
                        16 => self.depthwise_group::<FMA, 16>(under, a.w * c, rows, cols, from, o),
                        8 => self.depthwise_group::<FMA, 8>(under, a.w * c, rows, cols, from, o),
                        4 => self.depthwise_group::<FMA, 4>(under, a.w * c, rows, cols, from, o),
                        _ => self.depthwise_group::<FMA, 1>(under, a.w * c, rows, cols, from, o),
                    }
                }
            }
        }
    }

    #[inline(always)]
    fn depthwise_group<const FMA: bool, const N: usize>(
        &self,
        under: &[f32],
        line: usize,
        rows: (usize, usize),
        cols: (usize, usize),
        from: usize,
        out: &mut [f32],
    ) {
        let (k, c) = (self.kernel, self.outputs);
        let weights = self.weights[from * k * k..][..k * k * N].as_chunks::<N>().0;
        let mut sum: [f32; N] = self.bias[from..from + N].try_into().expect("a whole group");
        for row in rows.0..rows.1 {
            let under = &under[(row - rows.0) * line + from..];
            for (w, i) in weights[row * k + cols.0..row * k + cols.1].iter().zip(under.chunks(c)) {
                let i = &i[..N];
                for n in 0..N {
                    sum[n] = add::<FMA>(sum[n], w[n], i[n]);
                }
            }
        }
        self.then.apply::<FMA>(&mut sum);
        out[from..from + N].copy_from_slice(&sum);
    }
}

impl Op {
    #[inline(always)]
    fn run<const FMA: bool>(&self, a: &Map, b: &Map, out: &mut Map) {
        match self {
            Op::Dense(l) => {
                out.sized(a.h.div_ceil(l.stride), a.w.div_ceil(l.stride), l.outputs);
                if l.kernel == 1 && l.stride == 1 {
                    l.pixels::<FMA>(a, &mut out.v);
                } else {
                    l.patches::<FMA>(a, out);
                }
            }
            Op::Depthwise(l) => {
                out.sized(a.h.div_ceil(l.stride), a.w.div_ceil(l.stride), l.outputs);
                l.depthwise::<FMA>(a, out);
            }
            Op::Unfold(l) => {
                let mut fours = vec![0.0; a.h * a.w * 4];
                l.pixels::<FMA>(a, &mut fours);
                out.sized(a.h * 2, a.w * 2, 1);
                for (rows, fours) in out.v.chunks_exact_mut(a.w * 4).zip(fours.chunks_exact(a.w * 4)) {
                    let (top, bottom) = rows.split_at_mut(a.w * 2);
                    let pairs = top.as_chunks_mut::<2>().0.iter_mut().zip(bottom.as_chunks_mut::<2>().0);
                    for ((t, b), four) in pairs.zip(fours.as_chunks::<4>().0) {
                        (*t, *b) = ([four[0], four[1]], [four[2], four[3]]);
                    }
                }
            }
            Op::Mean => {
                out.sized(1, 1, a.c);
                out.v.fill(0.0);
                for i in a.v.chunks_exact(a.c) {
                    out.v.iter_mut().zip(i).for_each(|(o, i)| *o += i);
                }
                out.v.iter_mut().for_each(|v| *v /= (a.h * a.w) as f32);
            }
            Op::Largest => {
                out.sized(a.h / 2, a.w / 2, a.c);
                let (line, c) = (a.w * a.c, a.c);
                for (rows, o) in a.v.chunks_exact(line * 2).zip(out.v.chunks_exact_mut(a.w / 2 * c)) {
                    let (top, bottom) = rows.split_at(line);
                    for ((o, t), b) in o.chunks_exact_mut(c).zip(top.chunks_exact(c * 2)).zip(bottom.chunks_exact(c * 2)) {
                        let ((t0, t1), (b0, b1)) = (t.split_at(c), b.split_at(c));
                        for ((((o, t0), t1), b0), b1) in o.iter_mut().zip(t0).zip(t1).zip(b0).zip(b1) {
                            *o = t0.max(*t1).max(b0.max(*b1));
                        }
                    }
                }
            }
            Op::Double { smooth } => double(a, out, *smooth),
            Op::Add => both(a, b, out, |a, b| a + b),
            Op::Mul => both(a, b, out, |a, b| a * b),
            Op::Only(then) => {
                out.sized(a.h, a.w, a.c);
                out.v.copy_from_slice(&a.v);
                then.apply::<FMA>(&mut out.v);
            }
        }
    }
}

/// Two maps of one size, or one of them a single pixel that counts for all.
#[inline(always)]
fn both(a: &Map, b: &Map, out: &mut Map, f: impl Fn(f32, f32) -> f32) {
    let (a, b) = if a.v.len() < b.v.len() { (b, a) } else { (a, b) };
    out.sized(a.h, a.w, a.c);
    for (o, a) in out.v.chunks_exact_mut(b.v.len()).zip(a.v.chunks_exact(b.v.len())) {
        for ((o, a), b) in o.iter_mut().zip(a).zip(&b.v) {
            *o = f(*a, *b);
        }
    }
}

/// Twice as large. An output pixel lies a quarter of the way from one input
/// pixel to the next one.
#[inline(always)]
fn double(a: &Map, out: &mut Map, smooth: bool) {
    out.sized(a.h * 2, a.w * 2, a.c);
    let (c, wide) = (a.c, a.w * 2 * a.c);
    let far = if smooth { 0.25 } else { 0.0 };
    // One input row, twice as wide.
    let widen = |y: usize, to: &mut Vec<f32>| {
        to.resize(wide, 0.0);
        let row = &a.v[y * a.w * c..][..a.w * c];
        for (x, o) in to.chunks_exact_mut(c * 2).enumerate() {
            let at = |x: usize| &row[x * c..][..c];
            let (left, here, right) = (at(x.saturating_sub(1)), at(x), at((x + 1).min(a.w - 1)));
            let (o0, o1) = o.split_at_mut(c);
            for ((((o0, o1), l), h), r) in o0.iter_mut().zip(o1).zip(left).zip(here).zip(right) {
                (*o0, *o1) = (h + (l - h) * far, h + (r - h) * far);
            }
        }
    };
    let (mut above, mut here, mut below) = (Vec::new(), Vec::new(), Vec::new());
    widen(0, &mut above);
    widen(0, &mut here);
    for (y, rows) in out.v.chunks_exact_mut(wide * 2).enumerate() {
        widen((y + 1).min(a.h - 1), &mut below);
        let (top, bottom) = rows.split_at_mut(wide);
        for ((((t, b), u), h), d) in top.iter_mut().zip(bottom).zip(&above).zip(&here).zip(&below) {
            (*t, *b) = (h + (u - h) * far, h + (d - h) * far);
        }
        std::mem::swap(&mut above, &mut here);
        std::mem::swap(&mut here, &mut below);
    }
}

/// A protobuf message, which an ONNX file is made of.
#[derive(Clone, Copy)]
struct Message<'a>(&'a [u8]);

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

impl<'a> Message<'a> {
    fn fields(self) -> impl Iterator<Item = Result<(u64, Field<'a>)>> {
        let mut rest = self.0;
        std::iter::from_fn(move || {
            (!rest.is_empty()).then(|| {
                let field = Self::field(&mut rest);
                if field.is_err() {
                    rest = &[];
                }
                field
            })
        })
    }

    fn field(rest: &mut &'a [u8]) -> Result<(u64, Field<'a>)> {
        let key = varint(rest)?;
        let field = match key & 7 {
            0 => Field::Number(varint(rest)?),
            1 => Field::Bytes(take(rest, 8)?),
            2 => {
                let n = varint(rest)?;
                Field::Bytes(take(rest, usize::try_from(n)?)?)
            }
            5 => Field::Bytes(take(rest, 4)?),
            _ => bail!("not a protobuf file"),
        };
        Ok((key >> 3, field))
    }

    fn all(self, id: u64) -> impl Iterator<Item = Result<&'a [u8]>> {
        self.fields().filter_map(move |f| match f {
            Ok((i, Field::Bytes(b))) if i == id => Some(Ok(b)),
            Err(err) => Some(Err(err)),
            _ => None,
        })
    }

    fn bytes(self, id: u64) -> Result<Option<&'a [u8]>> {
        self.all(id).next().transpose()
    }

    fn text(self, id: u64) -> Result<&'a str> {
        Ok(std::str::from_utf8(self.bytes(id)?.unwrap_or_default())?)
    }

    fn number(self, id: u64) -> Result<Option<u64>> {
        for f in self.fields() {
            if let (i, Field::Number(n)) = f? {
                if i == id {
                    return Ok(Some(n));
                }
            }
        }
        Ok(None)
    }

    /// A repeated number, packed or not.
    fn numbers(self, id: u64) -> Result<Vec<u64>> {
        let mut out = Vec::new();
        for f in self.fields() {
            match f? {
                (i, Field::Number(n)) if i == id => out.push(n),
                (i, Field::Bytes(mut b)) if i == id => {
                    while !b.is_empty() {
                        out.push(varint(&mut b)?);
                    }
                }
                _ => {}
            }
        }
        Ok(out)
    }
}

fn take<'a>(rest: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (taken, left) = rest.split_at_checked(n).context("the file ends too early")?;
    *rest = left;
    Ok(taken)
}

fn varint(rest: &mut &[u8]) -> Result<u64> {
    let mut n = 0u64;
    for shift in (0..64).step_by(7) {
        let b = take(rest, 1)?[0];
        n |= u64::from(b & 127) << shift;
        if b < 128 {
            return Ok(n);
        }
    }
    bail!("a number that never ends")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERSON: &[u8] = include_bytes!("../assets/models/selfie_segmentation.onnx");
    const FACES: &[u8] = include_bytes!("../assets/models/face_detection_yunet_2023mar.onnx");

    /// A drawn head and shoulders in front of a wall.
    fn figure(h: usize, w: usize, range: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(h * w * 3);
        for i in 0..h * w {
            let (x, y) = ((i % w) as f32 / w as f32, (i / w) as f32 / h as f32);
            let round = |cx: f32, cy: f32, rx: f32, ry: f32| ((x - cx) / rx).powi(2) + ((y - cy) / ry).powi(2) < 1.0;
            let color = if round(0.45, 0.38, 0.015, 0.012) || round(0.55, 0.38, 0.015, 0.012) || round(0.5, 0.52, 0.04, 0.012) {
                [0.2, 0.1, 0.1]
            } else if round(0.5, 0.42, 0.11, 0.17) {
                [0.85, 0.65, 0.55]
            } else if round(0.5, 0.36, 0.13, 0.19) {
                [0.15, 0.1, 0.08]
            } else if round(0.5, 1.0, 0.32, 0.36) {
                [0.25, 0.3, 0.5]
            } else {
                [0.75 - 0.3 * x, 0.75 - 0.2 * y, 0.7]
            };
            out.extend(color.map(|c: f32| c * range));
        }
        out
    }

    #[test]
    fn the_networks_give_what_a_reference_runtime_gives() {
        // Taken from tract 0.23 with the same input.
        let net = Net::read(PERSON).unwrap();
        let mut desk = Desk::default();
        desk.input(256, 256).copy_from_slice(&figure(256, 256, 1.0));
        net.run(&mut desk);
        let alphas = &net.output(&desk, "alphas").v;
        assert_eq!(alphas.len(), 256 * 256);
        for (at, want) in [
            (34410, 0.820522),
            (39035, 0.336932),
            (65490, 0.159398),
            (100, 0.000000),
            (32896, 1.000000),
            (56448, 1.000000),
            (51220, 0.000000),
        ] {
            assert!((alphas[at] - want).abs() < 1e-3, "spot {at}: {} instead of {want}", alphas[at]);
        }

        let net = Net::read(FACES).unwrap();
        let mut desk = Desk::default();
        desk.input(192, 320).copy_from_slice(&figure(192, 320, 255.0));
        net.run(&mut desk);
        for (name, at, want) in [
            ("cls_8", 192, 0.712836),
            ("cls_8", 483, 0.555984),
            ("cls_16", 48, 0.476102),
            ("cls_16", 123, 0.484195),
            ("cls_32", 12, 0.525050),
            ("cls_32", 33, 0.562036),
            ("obj_8", 192, 0.000000),
            ("obj_8", 420, 0.422220),
            ("obj_16", 48, 0.000001),
            ("obj_16", 0, 0.000048),
            ("obj_32", 12, 0.000004),
            ("obj_32", 24, 0.000409),
            ("bbox_8", 768, 0.643772),
            ("bbox_8", 1923, 1.594469),
            ("bbox_16", 192, 0.367299),
            ("bbox_16", 483, 0.338348),
            ("bbox_32", 48, 1.080327),
            ("bbox_32", 123, 1.17478),
            ("kps_8", 1920, 0.317850),
            ("kps_8", 4803, -0.962351),
            ("kps_16", 480, 0.289535),
            ("kps_16", 1203, 0.267363),
            ("kps_32", 120, 0.526963),
            ("kps_32", 303, -0.156478),
        ] {
            let got = net.output(&desk, name).v[at];
            assert!((got - want).abs() < 1e-3 * want.abs().max(1.0), "{name} {at}: {got} instead of {want}");
        }
    }

    #[test]
    fn older_processors_get_the_same_numbers() {
        for (file, h, w) in [(PERSON, 256, 256), (FACES, 128, 160)] {
            let net = Net::read(file).unwrap();
            let (mut fast, mut plain) = (Desk::default(), Desk::default());
            for desk in [&mut fast, &mut plain] {
                desk.input(h, w).copy_from_slice(&figure(h, w, 1.0));
            }
            net.run(&mut fast);
            plain.0.resize_with(net.maps, Map::default);
            net.run_with::<false>(&mut plain.0);
            for name in net.outputs.keys() {
                let (a, b) = (net.output(&fast, name), net.output(&plain, name));
                assert_eq!((a.h, a.w, a.c), (b.h, b.w, b.c));
                assert!(a.v.iter().zip(&b.v).all(|(a, b)| (a - b).abs() < 1e-3 * a.abs().max(1.0)), "{name}");
            }
        }
    }

    #[test]
    fn memory_is_used_again_and_a_second_picture_is_not_mixed_with_the_first() {
        let net = Net::read(PERSON).unwrap();
        assert!(net.maps < 12, "{} maps for {} steps", net.maps, net.steps.len());
        let mut desk = Desk::default();
        let run = |desk: &mut Desk, picture: &[f32]| {
            desk.input(256, 256).copy_from_slice(picture);
            net.run(desk);
            net.output(desk, "alphas").v.clone()
        };
        let (one, two) = (figure(256, 256, 1.0), vec![0.5; 256 * 256 * 3]);
        let first = run(&mut desk, &one);
        run(&mut desk, &two);
        assert_eq!(run(&mut desk, &one), first);
    }

    #[test]
    fn a_damaged_file_is_an_error() {
        assert!(Net::read(b"").is_err());
        assert!(Net::read(b"not a network at all").is_err());
        assert!(Net::read(&PERSON[..PERSON.len() / 2]).is_err());
        let mut wrong = PERSON.to_vec();
        for at in 0..wrong.len() - 9 {
            if &wrong[at..at + 9] == b"HardSwish" {
                wrong[at..at + 9].copy_from_slice(b"HardSwoop");
            }
        }
        assert!(Net::read(&wrong).err().unwrap().to_string().contains("HardSwoop"));
    }

    #[test]
    fn exp_is_right() {
        for i in -400..=400 {
            let x = i as f32 / 10.0;
            assert!((exp::<false>(x) / x.exp() - 1.0).abs() < 2e-6, "{x}: {} {}", exp::<false>(x), x.exp());
        }
    }
}
