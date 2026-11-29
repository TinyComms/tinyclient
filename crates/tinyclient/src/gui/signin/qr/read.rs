//! Reading a QR code back, for a phone that scans another device's transfer sheet with no
//! decoder from the platform (Android without Play Services): from a camera's luma plane to the
//! grid of modules, and from the grid to the bytes. It reads what `encode` makes, byte mode at
//! level M, versions 1 to 15, and corrects as many wrong codewords as each block's
//! Reed-Solomon correction allows.
//!
//! The picture side follows the usual way a reader finds a symbol: a local threshold, the three
//! finders found by their 1:1:3:1:1 runs across and down, the bottom-right alignment pattern
//! where the version has one, and a perspective transform through the four. A mirrored picture
//! (a front camera) reads as the transposed grid, which is tried too.

use super::{block_lens, count_bits, format_bits, multiply, Grid, CORRECTION, LEVEL_M, MAX_VERSION, TOTAL};
use std::sync::OnceLock;

// GF(256), by tables.

struct Field {
    exp: [u8; 512],
    log: [u8; 256],
}

fn field() -> &'static Field {
    static FIELD: OnceLock<Field> = OnceLock::new();
    FIELD.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x = 1u8;
        for (power, slot) in exp.iter_mut().enumerate().take(255) {
            *slot = x;
            log[x as usize] = power as u8;
            x = multiply(x, 2);
        }
        for power in 255..512 {
            exp[power] = exp[power - 255];
        }
        Field { exp, log }
    })
}

fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let field = field();
    field.exp[field.log[a as usize] as usize + field.log[b as usize] as usize]
}

/// The inverse of a non-zero element.
fn inv(a: u8) -> u8 {
    let field = field();
    field.exp[255 - field.log[a as usize] as usize]
}

/// 2 to the power `e`.
fn alpha(e: usize) -> u8 {
    field().exp[e % 255]
}

fn power(x: u8, e: usize) -> u8 {
    (0..e).fold(1, |product, _| mul(product, x))
}

/// The block's value at 2^j for each j below `count`, highest power first. All zero when the
/// block is a codeword.
fn syndromes(block: &[u8], count: usize) -> Vec<u8> {
    (0..count).map(|j| block.iter().fold(0u8, |sum, codeword| mul(sum, alpha(j)) ^ codeword)).collect()
}

/// Corrects a block (data then correction, highest power first) in place: Berlekamp-Massey for
/// where the errors are, a small linear solve for what they are. `false` when there are more
/// than the block can correct.
fn correct(block: &mut [u8], count: usize) -> bool {
    let s = syndromes(block, count);
    if s.iter().all(|syndrome| *syndrome == 0) {
        return true;
    }
    // The error locator, lowest power first.
    let (mut c, mut b) = (vec![1u8], vec![1u8]);
    let (mut l, mut m, mut last) = (0usize, 1usize, 1u8);
    for n in 0..count {
        let mut d = s[n];
        for i in 1..=l.min(c.len() - 1) {
            d ^= mul(c[i], s[n - i]);
        }
        if d == 0 {
            m += 1;
            continue;
        }
        let factor = mul(d, inv(last));
        let before = c.clone();
        if c.len() < b.len() + m {
            c.resize(b.len() + m, 0);
        }
        for (i, term) in b.iter().enumerate() {
            c[i + m] ^= mul(factor, *term);
        }
        if 2 * l <= n {
            l = n + 1 - l;
            b = before;
            last = d;
            m = 1;
        } else {
            m += 1;
        }
    }
    if l == 0 || 2 * l > count {
        return false;
    }
    // Where: the positions whose locator X = 2^(n-1-pos) has X^-1 as a root.
    let len = block.len();
    let mut places = Vec::new();
    for at in 0..len {
        let e = len - 1 - at;
        let x_inv = alpha(255 - e % 255);
        let mut value = 0u8;
        let mut term = 1u8;
        for coefficient in &c {
            value ^= mul(*coefficient, term);
            term = mul(term, x_inv);
        }
        if value == 0 {
            places.push(at);
        }
    }
    if places.len() != l {
        return false;
    }
    // What: sum over the errors of e_k X_k^j is S_j, for j below l.
    let xs: Vec<u8> = places.iter().map(|at| alpha(len - 1 - at)).collect();
    let mut rows: Vec<Vec<u8>> = (0..l)
        .map(|j| {
            let mut row: Vec<u8> = xs.iter().map(|x| power(*x, j)).collect();
            row.push(s[j]);
            row
        })
        .collect();
    for column in 0..l {
        let Some(pivot) = (column..l).find(|row| rows[*row][column] != 0) else {
            return false;
        };
        rows.swap(column, pivot);
        let scale = inv(rows[column][column]);
        for value in rows[column].iter_mut() {
            *value = mul(*value, scale);
        }
        for row in 0..l {
            let factor = rows[row][column];
            if row != column && factor != 0 {
                for at in 0..=l {
                    let term = mul(factor, rows[column][at]);
                    rows[row][at] ^= term;
                }
            }
        }
    }
    for (k, at) in places.iter().enumerate() {
        block[*at] ^= rows[k][l];
    }
    syndromes(block, count).iter().all(|syndrome| *syndrome == 0)
}

// From modules to bytes.

/// The bytes of a grid of `size` modules a side (row-major, `true` dark), or `None` when it is
/// no symbol this reads. Tries the transposed grid as well, for a mirrored picture.
pub fn modules(dark: &[bool], size: usize) -> Option<Vec<u8>> {
    if dark.len() != size * size {
        return None;
    }
    decode_grid(dark, size).or_else(|| {
        let transposed: Vec<bool> = (0..size * size).map(|at| dark[(at % size) * size + at / size]).collect();
        decode_grid(&transposed, size)
    })
}

fn decode_grid(dark: &[bool], size: usize) -> Option<Vec<u8>> {
    if size < 21 || !(size - 17).is_multiple_of(4) {
        return None;
    }
    let version = (size - 17) / 4;
    if version > MAX_VERSION {
        return None;
    }
    let at = |x: usize, y: usize| dark[y * size + x];
    let first: Vec<(usize, usize)> =
        (0..6).map(|i| (8, i)).chain([(8, 7), (8, 8), (7, 8)]).chain((9..15).map(|i| (14 - i, 8))).collect();
    let second: Vec<(usize, usize)> = (0..8).map(|i| (size - 1 - i, 8)).chain((8..15).map(|i| (8, size - 15 + i))).collect();
    let read = |places: &[(usize, usize)]| places.iter().enumerate().fold(0u32, |bits, (i, (x, y))| bits | u32::from(at(*x, *y)) << i);
    let (one, two) = (read(&first), read(&second));
    // The nearest of the 32 format words to either copy; three bits off is still that word.
    let (distance, level, mask) = (0..4u32)
        .flat_map(|level| (0..8u32).map(move |mask| (level, mask)))
        .map(|(level, mask)| {
            let word = format_bits(level, mask);
            ((word ^ one).count_ones().min((word ^ two).count_ones()), level, mask)
        })
        .min()?;
    if distance > 3 || level != LEVEL_M {
        return None;
    }

    let mut grid = Grid::new(version);
    grid.dark.copy_from_slice(dark);
    grid.mask(mask);
    let path = grid.path();
    let total = TOTAL[version - 1];
    if path.len() < total * 8 {
        return None;
    }
    let mut codewords = vec![0u8; total];
    for (i, (x, y)) in path.iter().enumerate().take(total * 8) {
        if grid.at(*x, *y) {
            codewords[i / 8] |= 0x80 >> (i % 8);
        }
    }

    // Dealt back into blocks, each corrected.
    let lens = block_lens(version);
    let correction = CORRECTION[version - 1];
    let mut blocks: Vec<Vec<u8>> = lens.iter().map(|len| Vec::with_capacity(len + correction)).collect();
    let mut dealt = codewords.into_iter();
    for i in 0..lens.iter().copied().max().unwrap_or(0) {
        for (block, len) in blocks.iter_mut().zip(&lens) {
            if i < *len {
                block.push(dealt.next()?);
            }
        }
    }
    for _ in 0..correction {
        for block in &mut blocks {
            block.push(dealt.next()?);
        }
    }
    let mut data = Vec::new();
    for (block, len) in blocks.iter_mut().zip(&lens) {
        if !correct(block, correction) {
            return None;
        }
        data.extend_from_slice(&block[..*len]);
    }

    // Mode, count, bytes.
    let bit = |i: usize| u32::from(data[i / 8] >> (7 - i % 8) & 1);
    let number = |from: usize, count: usize| (from..from + count).fold(0u32, |value, i| value << 1 | bit(i));
    if number(0, 4) != 0b0100 {
        return None;
    }
    let count = number(4, count_bits(version)) as usize;
    let start = 4 + count_bits(version);
    if start + count * 8 > data.len() * 8 {
        return None;
    }
    Some((0..count).map(|i| number(start + i * 8, 8) as u8).collect())
}

// From a picture to modules.

/// The text of the first QR code found in a luma plane (`stride` bytes a row, one byte a pixel,
/// dark low), or `None`.
pub fn luma(pixels: &[u8], width: usize, height: usize, stride: usize) -> Option<Vec<u8>> {
    if width < 21 || height < 21 || stride < width || pixels.len() < stride * (height - 1) + width {
        return None;
    }
    let picture = Picture { dark: binarize(pixels, width, height, stride), width, height };
    let finders = picture.finders();
    for (tl, tr, bl) in triples(&finders) {
        for size in sizes(&tl, &tr, &bl, picture.module(&tl, &tr, &bl)) {
            if let Some(grid) = picture.sample(&tl, &tr, &bl, size) {
                if let Some(text) = modules(&grid, size) {
                    return Some(text);
                }
            }
        }
    }
    None
}

/// Dark where a pixel is darker than its neighbourhood: a local mean over a window about a
/// sixteenth of the picture, through a summed-area table.
fn binarize(pixels: &[u8], width: usize, height: usize, stride: usize) -> Vec<bool> {
    let w1 = width + 1;
    let mut sum = vec![0u32; w1 * (height + 1)];
    for y in 0..height {
        let mut row = 0u32;
        for x in 0..width {
            row += u32::from(pixels[y * stride + x]);
            sum[(y + 1) * w1 + x + 1] = sum[y * w1 + x + 1] + row;
        }
    }
    let r = (width.min(height) / 16).max(6);
    let mut dark = vec![false; width * height];
    for y in 0..height {
        let (y0, y1) = (y.saturating_sub(r), (y + r + 1).min(height));
        for x in 0..width {
            let (x0, x1) = (x.saturating_sub(r), (x + r + 1).min(width));
            let area = ((x1 - x0) * (y1 - y0)) as u64;
            let total = u64::from(sum[y1 * w1 + x1]) + u64::from(sum[y0 * w1 + x0]) - u64::from(sum[y0 * w1 + x1]) - u64::from(sum[y1 * w1 + x0]);
            let pixel = u64::from(pixels[y * stride + x]);
            dark[y * width + x] = pixel * area * 16 < total * 15;
        }
    }
    dark
}

#[derive(Clone, Copy, Debug)]
struct Point {
    x: f64,
    y: f64,
}

impl Point {
    fn distance(&self, other: &Point) -> f64 {
        ((self.x - other.x).powi(2) + (self.y - other.y).powi(2)).sqrt()
    }
}

#[derive(Clone, Copy, Debug)]
struct Finder {
    at: Point,
    module: f64,
    count: u32,
}

struct Picture {
    dark: Vec<bool>,
    width: usize,
    height: usize,
}

/// Five runs, dark-light-dark-light-dark, in the proportions 1:1:3:1:1.
fn finder_ratio(runs: &[usize; 5]) -> bool {
    let total: usize = runs.iter().sum();
    if total < 7 {
        return false;
    }
    let module = total as f64 / 7.;
    let off = module / 2.;
    (runs[0] as f64 - module).abs() < off
        && (runs[1] as f64 - module).abs() < off
        && (runs[2] as f64 - 3. * module).abs() < 3. * off
        && (runs[3] as f64 - module).abs() < off
        && (runs[4] as f64 - module).abs() < off
}

/// Reads the five runs through `start` along one line (`get` is the colour `t` steps along, or
/// `None` off the picture), and gives the centre of the middle run and the runs' total.
fn cross(get: impl Fn(isize) -> Option<bool>, start: isize, expect: f64) -> Option<(f64, f64)> {
    if get(start) != Some(true) {
        return None;
    }
    let most = (expect * 1.5) as usize + 2;
    let mut runs = [0usize; 5];
    let mut t = start;
    for (run, colour) in [(2, true), (1, false), (0, true)] {
        while get(t) == Some(colour) && runs[run] <= most {
            runs[run] += 1;
            t -= 1;
        }
    }
    let mut t = start + 1;
    for (run, colour) in [(2, true), (3, false), (4, true)] {
        while get(t) == Some(colour) && runs[run] <= most {
            runs[run] += 1;
            t += 1;
        }
    }
    if !finder_ratio(&runs) {
        return None;
    }
    let total: usize = runs.iter().sum();
    if (total as f64 - expect).abs() >= expect * 0.4 {
        return None;
    }
    let middle_start = t - (runs[4] + runs[3] + runs[2]) as isize;
    Some((middle_start as f64 + runs[2] as f64 / 2., total as f64))
}

impl Picture {
    fn get(&self, x: isize, y: isize) -> Option<bool> {
        (x >= 0 && y >= 0 && (x as usize) < self.width && (y as usize) < self.height).then(|| self.dark[y as usize * self.width + x as usize])
    }

    /// Every place three crossings agree is a finder's centre: across, then down through it, then
    /// across again through the centre found down.
    fn finders(&self) -> Vec<Finder> {
        let mut found: Vec<Finder> = Vec::new();
        let mut runs: Vec<(usize, usize, bool)> = Vec::new();
        for y in 0..self.height {
            runs.clear();
            let row = &self.dark[y * self.width..(y + 1) * self.width];
            let mut from = 0;
            for x in 1..=self.width {
                if x == self.width || row[x] != row[from] {
                    runs.push((from, x - from, row[from]));
                    from = x;
                }
            }
            for window in runs.windows(5) {
                if !window[0].2 {
                    continue;
                }
                let lens = [window[0].1, window[1].1, window[2].1, window[3].1, window[4].1];
                if !finder_ratio(&lens) {
                    continue;
                }
                let total: usize = lens.iter().sum();
                let cx = (window[2].0 + window[2].1 / 2) as isize;
                let Some((cy, down)) = cross(|t| self.get(cx, t), y as isize, total as f64) else {
                    continue;
                };
                let row_y = cy.floor() as isize;
                let Some((cx, across)) = cross(|t| self.get(t, row_y), cx, total as f64) else {
                    continue;
                };
                let module = (down + across) / 14.;
                let at = Point { x: cx, y: cy };
                match found.iter_mut().find(|finder| {
                    (finder.at.x - at.x).abs() <= module.max(finder.module)
                        && (finder.at.y - at.y).abs() <= module.max(finder.module)
                        && ((finder.module - module).abs() <= 1. || (finder.module - module).abs() <= finder.module)
                }) {
                    Some(finder) => {
                        let n = f64::from(finder.count);
                        finder.at = Point { x: (finder.at.x * n + at.x) / (n + 1.), y: (finder.at.y * n + at.y) / (n + 1.) };
                        finder.module = (finder.module * n + module) / (n + 1.);
                        finder.count += 1;
                    }
                    None => found.push(Finder { at, module, count: 1 }),
                }
            }
        }
        found
    }

    /// The module size measured along the symbol's own axes, from each finder's centre to its
    /// outer edge (3.5 modules) toward the next finder. Runs read across a row are longer by a
    /// turned symbol's angle; these are not.
    fn module(&self, tl: &Finder, tr: &Finder, bl: &Finder) -> f64 {
        let found: Vec<f64> = [(tl, tr), (tl, bl), (tr, tl), (bl, tl)].into_iter().filter_map(|(from, toward)| self.edge(from.at, toward.at)).collect();
        if found.is_empty() {
            return (tl.module + tr.module + bl.module) / 3.;
        }
        found.iter().sum::<f64>() / found.len() as f64 / 3.5
    }

    /// How far from a finder's centre, walking toward `toward`, its outer dark ring ends.
    fn edge(&self, from: Point, toward: Point) -> Option<f64> {
        let length = from.distance(&toward);
        if length < 1. {
            return None;
        }
        let (dx, dy) = ((toward.x - from.x) / length, (toward.y - from.y) / length);
        let mut want = true;
        let mut changes = 0;
        let sample = |t: f64| self.get((from.x + dx * t).floor() as isize, (from.y + dy * t).floor() as isize);
        let mut t = 0.;
        while t < length / 2. {
            let at = sample(t)?;
            // A change counts once it holds for a pixel: one speck of noise is not an edge.
            if at != want && sample(t + 1.) == Some(at) {
                changes += 1;
                if changes == 3 {
                    return Some(t);
                }
                want = !want;
            }
            t += 0.5;
        }
        None
    }

    /// Samples the grid of `size` modules whose finders are at `tl`, `tr`, `bl`.
    fn sample(&self, tl: &Finder, tr: &Finder, bl: &Finder, size: usize) -> Option<Vec<bool>> {
        let span = (size - 7) as f64;
        let ex = Point { x: (tr.at.x - tl.at.x) / span, y: (tr.at.y - tl.at.y) / span };
        let ey = Point { x: (bl.at.x - tl.at.x) / span, y: (bl.at.y - tl.at.y) / span };
        let affine = |u: f64, v: f64| Point { x: tl.at.x + (u - 3.5) * ex.x + (v - 3.5) * ey.x, y: tl.at.y + (u - 3.5) * ex.y + (v - 3.5) * ey.y };
        let s = size as f64;
        let mut fourth = ((s - 3.5, s - 3.5), affine(s - 3.5, s - 3.5));
        if size > 21 {
            let module = (s - 6.5, s - 6.5);
            if let Some(found) = self.alignment(affine(module.0, module.1), ex, ey) {
                fourth = (module, found);
            }
        }
        let from = [(3.5, 3.5), (s - 3.5, 3.5), (3.5, s - 3.5), fourth.0];
        let to = [tl.at, tr.at, bl.at, fourth.1];
        let map = Homography::through(&from, &to)?;
        let mut grid = Vec::with_capacity(size * size);
        for y in 0..size {
            for x in 0..size {
                let p = map.apply(x as f64 + 0.5, y as f64 + 0.5);
                grid.push(self.get(p.x.floor() as isize, p.y.floor() as isize)?);
            }
        }
        Some(grid)
    }

    /// The bottom-right alignment pattern near `guess`: where the 5 x 5 template (dark ring,
    /// light ring, dark centre) matches best, within four modules.
    fn alignment(&self, guess: Point, ex: Point, ey: Point) -> Option<Point> {
        let step = (ex.x.powi(2) + ex.y.powi(2)).sqrt().max((ey.x.powi(2) + ey.y.powi(2)).sqrt());
        let reach = (step * 4.).ceil() as isize;
        let (mut best, mut at) = (0usize, Vec::new());
        for dy in -reach..=reach {
            for dx in -reach..=reach {
                let centre = Point { x: guess.x + dx as f64, y: guess.y + dy as f64 };
                let mut score = 0;
                for v in -2i32..=2 {
                    for u in -2i32..=2 {
                        let ring = u.abs().max(v.abs());
                        let x = centre.x + f64::from(u) * ex.x + f64::from(v) * ey.x;
                        let y = centre.y + f64::from(u) * ex.y + f64::from(v) * ey.y;
                        if self.get(x.floor() as isize, y.floor() as isize) == Some(ring != 1) {
                            score += 1;
                        }
                    }
                }
                if score > best {
                    best = score;
                    at.clear();
                }
                if score == best {
                    at.push(centre);
                }
            }
        }
        if best < 24 || at.is_empty() {
            return None;
        }
        let n = at.len() as f64;
        Some(Point { x: at.iter().map(|p| p.x).sum::<f64>() / n, y: at.iter().map(|p| p.y).sum::<f64>() / n })
    }
}

/// The likeliest corner arrangements, best first: the corner opposite the longest side is the
/// top left, and the top right is the one clockwise from it.
fn triples(finders: &[Finder]) -> Vec<(Finder, Finder, Finder)> {
    let mut candidates: Vec<Finder> = finders.iter().filter(|finder| finder.count >= 2).copied().collect();
    if candidates.len() < 3 {
        candidates = finders.to_vec();
    }
    candidates.sort_by(|a, b| b.count.cmp(&a.count));
    candidates.truncate(8);
    let mut scored = Vec::new();
    for i in 0..candidates.len() {
        for j in i + 1..candidates.len() {
            for k in j + 1..candidates.len() {
                let (a, b, c) = (candidates[i], candidates[j], candidates[k]);
                let (ab, ac, bc) = (a.at.distance(&b.at), a.at.distance(&c.at), b.at.distance(&c.at));
                let (corner, one, two, hyp) = if bc >= ab && bc >= ac {
                    (a, b, c, bc)
                } else if ac >= ab {
                    (b, a, c, ac)
                } else {
                    (c, a, b, ab)
                };
                let (l1, l2) = (corner.at.distance(&one.at), corner.at.distance(&two.at));
                if l1 <= 0. || l2 <= 0. {
                    continue;
                }
                let modules = [a.module, b.module, c.module];
                let (small, large) = modules.iter().fold((f64::MAX, 0f64), |(s, l), m| (s.min(*m), l.max(*m)));
                let legs = l1.max(l2) / l1.min(l2);
                let square = (hyp * hyp - l1 * l1 - l2 * l2).abs() / (hyp * hyp);
                let spread = large / small.max(0.1);
                let span = (l1 + l2) / 2. / ((a.module + b.module + c.module) / 3.);
                if legs > 1.6 || square > 0.35 || spread > 1.6 || !(9. ..=75.).contains(&span) {
                    continue;
                }
                let turn = (one.at.x - corner.at.x) * (two.at.y - corner.at.y) - (one.at.y - corner.at.y) * (two.at.x - corner.at.x);
                let (tr, bl) = if turn > 0. { (one, two) } else { (two, one) };
                scored.push((legs - 1. + square + spread - 1., (corner, tr, bl)));
            }
        }
    }
    scored.sort_by(|a, b| a.0.total_cmp(&b.0));
    scored.into_iter().take(4).map(|(_, triple)| triple).collect()
}

/// The symbol sizes the finders' spacing allows at `module` pixels a module, nearest first.
fn sizes(tl: &Finder, tr: &Finder, bl: &Finder, module: f64) -> Vec<usize> {
    let raw = (tl.at.distance(&tr.at) + tl.at.distance(&bl.at)) / 2. / module + 7.;
    let mut sizes: Vec<usize> = (1..=MAX_VERSION).map(|version| version * 4 + 17).filter(|size| (*size as f64 - raw).abs() <= 6.).collect();
    sizes.sort_by(|a, b| (*a as f64 - raw).abs().total_cmp(&(*b as f64 - raw).abs()));
    sizes.truncate(3);
    sizes
}

/// A plane-to-plane perspective map, from four points and where they land.
struct Homography([f64; 8]);

impl Homography {
    fn through(from: &[(f64, f64); 4], to: &[Point; 4]) -> Option<Homography> {
        let mut rows = [[0f64; 9]; 8];
        for (i, ((x, y), p)) in from.iter().zip(to).enumerate() {
            rows[2 * i] = [*x, *y, 1., 0., 0., 0., -x * p.x, -y * p.x, p.x];
            rows[2 * i + 1] = [0., 0., 0., *x, *y, 1., -x * p.y, -y * p.y, p.y];
        }
        for column in 0..8 {
            let pivot = (column..8).max_by(|a, b| rows[*a][column].abs().total_cmp(&rows[*b][column].abs()))?;
            if rows[pivot][column].abs() < 1e-12 {
                return None;
            }
            rows.swap(column, pivot);
            let scale = rows[column][column];
            for value in rows[column].iter_mut() {
                *value /= scale;
            }
            for row in 0..8 {
                if row != column {
                    let factor = rows[row][column];
                    if factor != 0. {
                        for at in 0..9 {
                            rows[row][at] -= factor * rows[column][at];
                        }
                    }
                }
            }
        }
        let mut h = [0f64; 8];
        for (i, value) in h.iter_mut().enumerate() {
            *value = rows[i][8];
        }
        Some(Homography(h))
    }

    fn apply(&self, x: f64, y: f64) -> Point {
        let h = &self.0;
        let w = h[6] * x + h[7] * y + 1.;
        Point { x: (h[0] * x + h[1] * y + h[2]) / w, y: (h[3] * x + h[4] * y + h[5]) / w }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{encode, Qr};
    use super::*;

    fn code(len: usize) -> Vec<u8> {
        let letters = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut text = b"tiny-transfer-1.".to_vec();
        text.extend((0..len).map(|at| letters[(at * 29 + 7) % letters.len()]));
        text
    }

    fn grid(qr: &Qr) -> Vec<bool> {
        let size = qr.size();
        (0..size * size).map(|at| qr.dark(at % size, at / size)).collect()
    }

    /// Draws a symbol the way a camera might see a screen: `scale` pixels a module, a quiet zone,
    /// turned by `angle`, light falling off across the picture, and a little grain.
    fn photograph(qr: &Qr, scale: f64, angle: f64, mirror: bool) -> (Vec<u8>, usize, usize) {
        let size = qr.size() as f64;
        let side = ((size + 12.) * scale * 1.5) as usize;
        let (sin, cos) = angle.to_radians().sin_cos();
        let centre = side as f64 / 2.;
        let mut pixels = vec![0u8; side * side];
        for y in 0..side {
            for x in 0..side {
                let (dx, dy) = (x as f64 + 0.5 - centre, y as f64 + 0.5 - centre);
                let (mut u, v) = (cos * dx + sin * dy, -sin * dx + cos * dy);
                if mirror {
                    u = -u;
                }
                let (mx, my) = (u / scale + size / 2., v / scale + size / 2.);
                let ink = mx >= 0. && my >= 0. && mx < size && my < size && qr.dark(mx as usize, my as usize);
                let light = 150. + 90. * (x as f64 / side as f64);
                let grain = ((x * 7919 + y * 104729) % 23) as f64 - 11.;
                let value = if ink { 25. + grain } else { light + grain };
                pixels[y * side + x] = value.clamp(0., 255.) as u8;
            }
        }
        (pixels, side, side)
    }

    #[test]
    fn a_grid_reads_back_whatever_its_version() {
        for len in [10, 60, 120, 200, 380] {
            let text = code(len);
            let qr = encode(&text).expect("fits");
            assert_eq!(modules(&grid(&qr), qr.size()).as_deref(), Some(text.as_slice()), "{len}");
        }
    }

    #[test]
    fn wrong_modules_are_corrected_up_to_what_the_blocks_allow() {
        let text = code(150);
        let qr = encode(&text).expect("fits");
        let size = qr.size();
        let version = (size - 17) / 4;
        let mut dark = grid(&qr);
        // Flip whole codewords: the first few on the data path, one per block at most twice.
        let path = Grid::new(version).path();
        for codeword in [0usize, 9, 40, 77] {
            for bit in 0..8 {
                let (x, y) = path[codeword * 8 + bit];
                dark[y * size + x] = !dark[y * size + x];
            }
        }
        assert_eq!(modules(&dark, size).as_deref(), Some(text.as_slice()));
        // A transposed grid, as a mirrored picture gives, still reads.
        let transposed: Vec<bool> = (0..size * size).map(|at| dark[(at % size) * size + at / size]).collect();
        assert_eq!(modules(&transposed, size).as_deref(), Some(text.as_slice()));
        // Noise everywhere is nothing.
        let noise: Vec<bool> = (0..size * size).map(|at| (at * 2654435761usize) >> 7 & 1 == 1).collect();
        assert_eq!(modules(&noise, size), None);
    }

    #[test]
    fn a_block_with_errors_is_corrected_exactly() {
        let data: Vec<u8> = (0..40u8).map(|at| at.wrapping_mul(37)).collect();
        let check = super::super::remainder(&data, 18);
        let whole: Vec<u8> = data.iter().chain(&check).copied().collect();
        for errors in 0..=9usize {
            let mut damaged = whole.clone();
            for k in 0..errors {
                damaged[(k * 13 + 3) % whole.len()] ^= (k as u8).wrapping_mul(29) | 1;
            }
            assert!(correct(&mut damaged, 18), "{errors} errors");
            assert_eq!(damaged, whole, "{errors} errors");
        }
        let mut damaged = whole.clone();
        for k in 0..12 {
            damaged[k * 4] ^= 0x5a;
        }
        assert!(!correct(&mut damaged, 18) || damaged != whole);
    }

    #[test]
    fn a_photographed_code_is_found_and_read() {
        for (len, scale, angle, mirror) in [(140usize, 4.0, 0.0, false), (140, 5.0, 12.0, false), (200, 4.5, -25.0, true), (60, 6.0, 40.0, false)] {
            let text = code(len);
            let qr = encode(&text).expect("fits");
            let (pixels, width, height) = photograph(&qr, scale, angle, mirror);
            assert_eq!(luma(&pixels, width, height, width).as_deref(), Some(text.as_slice()), "{len} at {angle}°");
        }
        // A picture with no code in it reads nothing.
        let blank = vec![180u8; 300 * 300];
        assert_eq!(luma(&blank, 300, 300, 300), None);
    }
}

