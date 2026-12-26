//! Finds an Officiator's ten lamps in a camera picture, at any distance, angle
//! or orientation, so nobody has to line anything up.
//!
//! The lamps show up as red and green dots on a pale cover. Five evenly spaced
//! red ones beside five green ones make the pattern, and since a camera never
//! mirrors what it sees, the side the green ones are on tells which end is 1.

use crate::lamps::{lamp_positions, Frame, Markers, LAMPS, TEAM_SIZE};

/// Pictures are searched at about this width, which keeps it quick.
const SEARCH_WIDTH: usize = 640;
/// Dots of each colour worth considering.
const MAX_DOTS: usize = 40;
/// A score that only a clear view of all ten lamps can reach.
const CERTAIN: f32 = 9.5;
/// Lamps that must be seen. The rest may be lit up white or partly hidden.
const MIN_SEEN: usize = 7;

type Point = [f32; 2];

/// A small, clear copy of the picture.
struct Small {
    width: usize,
    height: usize,
    px: Vec<[f32; 3]>,
}

impl Small {
    fn new(frame: &Frame) -> Self {
        let step = (frame.width / SEARCH_WIDTH).max(1);
        let (width, height) = (frame.width / step, frame.height / step);
        let mut px = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                let mut sum = [0u32; 3];
                for dy in 0..step {
                    let at = ((y * step + dy) * frame.width + x * step) * 3;
                    for rgb in frame.rgb[at..at + step * 3].chunks_exact(3) {
                        (0..3).for_each(|c| sum[c] += rgb[c] as u32);
                    }
                }
                px.push(sum.map(|s| s as f32 / (step * step) as f32));
            }
        }
        Small { width, height, px }
    }

    fn at(&self, [x, y]: Point) -> Option<[f32; 3]> {
        let inside = x >= 0.0 && y >= 0.0 && x < self.width as f32 && y < self.height as f32;
        inside.then(|| self.px[y as usize * self.width + x as usize])
    }

    /// Mean colour of a disc, if it's all in the picture.
    fn disc(&self, centre: Point, radius: f32) -> Option<[f32; 3]> {
        let mut sum = [0.0; 3];
        let mut count = 0.0;
        for gy in -2i32..=2 {
            for gx in -2i32..=2 {
                if gx * gx + gy * gy <= 5 {
                    let offset = [gx, gy].map(|g| g as f32 * radius / 2.0);
                    let px = self.at(add(centre, offset))?;
                    (0..3).for_each(|c| sum[c] += px[c]);
                    count += 1.0;
                }
            }
        }
        Some(sum.map(|s| s / count))
    }
}

fn add(a: Point, b: Point) -> Point {
    [a[0] + b[0], a[1] + b[1]]
}
fn sub(a: Point, b: Point) -> Point {
    [a[0] - b[0], a[1] - b[1]]
}
fn scale(a: Point, k: f32) -> Point {
    [a[0] * k, a[1] * k]
}
fn dot(a: Point, b: Point) -> f32 {
    a[0] * b[0] + a[1] * b[1]
}
fn length(a: Point) -> f32 {
    a[0].hypot(a[1])
}

/// How far a colour leans towards red (channel 0) or green (1), from 0 to 1.
fn lean(px: [f32; 3], channel: usize) -> f32 {
    let others = px[1 - channel].max(px[2]);
    (px[channel] - others) / px[channel].max(1.0)
}

/// Whether this could be the box's pale cover, in bright light or in shadow.
fn is_cover(px: [f32; 3]) -> bool {
    let high = px[0].max(px[1]).max(px[2]);
    let low = px[0].min(px[1]).min(px[2]);
    high > 45.0 && (high - low) / high < 0.3
}

#[derive(Clone, Copy)]
struct Dot {
    at: Point,
    size: f32,
}

/// Round patches of one colour surrounded by the cover.
fn dots(small: &Small, channel: usize) -> Vec<Dot> {
    // Dark wood is reddish too, so red has to be more definite than green.
    let least = [0.5, 0.18][channel];
    let mut open: Vec<bool> = small
        .px
        .iter()
        .map(|&px| px[channel] > 35.0 && lean(px, channel) > least)
        .collect();
    let (w, h) = (small.width, small.height);
    let mut found: Vec<(usize, Dot)> = Vec::new();
    let mut queue = Vec::new();
    for start in 0..open.len() {
        if !std::mem::take(&mut open[start]) {
            continue;
        }
        queue.push(start);
        let (mut x0, mut x1, mut y0, mut y1, mut area) = (w, 0, h, 0, 0);
        while let Some(i) = queue.pop() {
            let (x, y) = (i % w, i / w);
            (x0, x1) = (x0.min(x), x1.max(x));
            (y0, y1) = (y0.min(y), y1.max(y));
            area += 1;
            for ny in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                for nx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                    if std::mem::take(&mut open[ny * w + nx]) {
                        queue.push(ny * w + nx);
                    }
                }
            }
        }
        let (across, down) = ((x1 - x0 + 1) as f32, (y1 - y0 + 1) as f32);
        let size = (across + down) / 2.0;
        let shape = across / down;
        // The middle of the box around it: a glint can leave a hole inside.
        let at = [(x0 + x1 + 1) as f32 / 2.0, (y0 + y1 + 1) as f32 / 2.0];
        let round = (0.5..2.0).contains(&shape) && area as f32 > 0.3 * across * down;
        if area < 6 || size > w as f32 / 8.0 || !round {
            continue;
        }
        let around = (0..12)
            .filter(|&k| {
                let angle = k as f32 * std::f32::consts::TAU / 12.0;
                let offset = scale([angle.cos(), angle.sin()], 0.95 * size);
                small.at(add(at, offset)).is_some_and(is_cover)
            })
            .count();
        if around >= 6 {
            found.push((area, Dot { at, size }));
        }
    }
    found.sort_by_key(|&(area, _)| std::cmp::Reverse(area));
    found.truncate(MAX_DOTS);
    found.into_iter().map(|(_, dot)| dot).collect()
}

/// Dots that could be one team's lamps, 1 to 5.
#[derive(Clone, Copy)]
struct Column {
    lamps: [Option<Point>; TEAM_SIZE],
    /// Where lamp 3 should be, and the step from each lamp to the next.
    middle: Point,
    step: Point,
}

fn columns(dots: &[Dot]) -> Vec<Column> {
    let mut found = Vec::new();
    for a in dots {
        for b in dots {
            for gaps in (2..TEAM_SIZE).rev() {
                let step = scale(sub(b.at, a.at), 1.0 / gaps as f32);
                let spacing = length(step);
                let fits = |dot: &Dot| (0.3..1.0).contains(&(dot.size / spacing));
                if spacing < 4.0 || !fits(a) || !fits(b) {
                    continue;
                }
                let chain: Vec<Option<Point>> = (0..=gaps)
                    .map(|t| {
                        let want = add(a.at, scale(step, t as f32));
                        nearest(dots, want, 0.3 * spacing)
                    })
                    .collect();
                if chain.iter().flatten().count() < 3 {
                    continue;
                }
                for first in 0..TEAM_SIZE - gaps {
                    let mut lamps = [None; TEAM_SIZE];
                    lamps[first..=first + gaps].copy_from_slice(&chain);
                    let middle = add(a.at, scale(step, 2.0 - first as f32));
                    found.push(Column { lamps, middle, step });
                }
            }
        }
    }
    // The fullest first, as they're likeliest to settle it.
    found.sort_by_key(|c| std::cmp::Reverse(c.lamps.iter().flatten().count()));
    found
}

fn nearest(dots: &[Dot], to: Point, within: f32) -> Option<Point> {
    dots.iter()
        .map(|dot| (dot.at, length(sub(dot.at, to))))
        .filter(|&(_, distance)| distance < within)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(at, _)| at)
}

/// Whether two columns could be the red and green sides of one box.
fn side_by_side(red: &Column, green: &Column) -> bool {
    let across = sub(green.middle, red.middle);
    let (r, g) = (length(red.step), length(green.step));
    let step = scale(add(red.step, green.step), 0.5);
    let spacing = length(step);
    dot(red.step, green.step) > 0.9 * r * g
        && (0.65..1.5).contains(&(r / g))
        && (2.4..6.5).contains(&(length(across) / spacing))
        && slant(red, green) < 2.0
        // Seen from above, going from red to green turns clockwise to 1 to 5.
        && across[0] * step[1] - across[1] * step[0] > 0.7 * length(across) * spacing
}

/// How many lamps' worth the two sides are out of step.
fn slant(red: &Column, green: &Column) -> f32 {
    let step = scale(add(red.step, green.step), 0.5);
    let across = sub(green.middle, red.middle);
    dot(across, step).abs() / dot(step, step)
}

/// Places the markers so that the lamps come closest to the dots seen.
fn fit(mut markers: Markers, seen: &[Option<Point>; LAMPS]) -> Markers {
    let start = markers;
    for _ in 0..6 {
        let base = lamp_positions(&markers);
        // How each lamp moves with each marker coordinate.
        let moves: [[Point; LAMPS]; 8] = std::array::from_fn(|p| {
            let mut nudged = markers;
            nudged[p / 2][p % 2] += 0.5;
            let after = lamp_positions(&nudged);
            std::array::from_fn(|i| scale(sub(after[i], base[i]), 2.0))
        });
        let mut m = [[0.0f32; 9]; 8];
        for (i, at) in seen.iter().enumerate() {
            let Some(at) = at else { continue };
            let miss = sub(*at, base[i]);
            for p in 0..8 {
                (0..8).for_each(|q| m[p][q] += dot(moves[p][i], moves[q][i]));
                m[p][8] += dot(moves[p][i], miss);
            }
        }
        // A light pull towards the start, for lamps that can't be seen.
        for p in 0..8 {
            m[p][p] += 0.01;
            m[p][8] += 0.01 * (start[p / 2][p % 2] - markers[p / 2][p % 2]);
        }
        let by = solve(m);
        (0..8).for_each(|p| markers[p / 2][p % 2] += by[p]);
    }
    markers
}

/// Gaussian elimination with pivoting.
fn solve(mut m: [[f32; 9]; 8]) -> [f32; 8] {
    for i in 0..8 {
        let pivot = (i..8).max_by(|&a, &b| m[a][i].abs().total_cmp(&m[b][i].abs()));
        m.swap(i, pivot.expect("rows remain"));
        let row = m[i];
        if row[i].abs() < 1e-9 {
            return [0.0; 8];
        }
        for (j, other) in m.iter_mut().enumerate() {
            if j != i {
                let k = other[i] / row[i];
                (i..9).for_each(|c| other[c] -= k * row[c]);
            }
        }
    }
    std::array::from_fn(|i| m[i][8] / m[i][i])
}

/// Lamp spacing with these markers, in the markers' own units.
fn spacing(markers: &Markers) -> f32 {
    let [red1, red5, green1, green5] = *markers;
    (length(sub(red5, red1)) + length(sub(green5, green1))) / 8.0
}

/// Checks a pair of columns against the picture and says how good it is.
fn judge(small: &Small, dots: &[Vec<Dot>; 2], red: &Column, green: &Column) -> Option<(f32, Markers)> {
    let end = |c: &Column, k: f32| add(c.middle, scale(c.step, k));
    let mut markers = [end(red, -2.0), end(red, 2.0), end(green, -2.0), end(green, 2.0)];
    let mut seen: [Option<Point>; LAMPS] =
        std::array::from_fn(|i| [red, green][i / TEAM_SIZE].lamps[i % TEAM_SIZE]);
    for _ in 0..2 {
        markers = fit(markers, &seen);
        let gap = spacing(&markers);
        let at = lamp_positions(&markers);
        seen = std::array::from_fn(|i| nearest(&dots[i / TEAM_SIZE], at[i], 0.25 * gap));
    }
    let count = seen.iter().flatten().count();
    if count < MIN_SEEN {
        return None;
    }
    markers = fit(markers, &seen);
    let gap = spacing(&markers);
    let at = lamp_positions(&markers);
    let miss: f32 = (0..LAMPS)
        .filter_map(|i| seen[i].map(|s| length(sub(s, at[i])).powi(2)))
        .sum();
    let miss = (miss / count as f32).sqrt() / gap;
    if !miss.is_finite() || miss > 0.12 {
        return None;
    }

    // Plain cover lies between the two sides, level with every gap.
    let mut covers = Vec::new();
    for i in 0..TEAM_SIZE - 1 {
        let [a, b, c, d] = [i, i + 1, i + TEAM_SIZE, i + TEAM_SIZE + 1].map(|k| at[k]);
        let middle = scale(add(add(a, b), add(c, d)), 0.25);
        covers.push(small.disc(middle, 0.1 * gap)?);
    }
    if covers.iter().filter(|&&px| is_cover(px)).count() < TEAM_SIZE - 2 {
        return None;
    }
    // Something must be there even where no dot was seen: a lit lamp or a
    // hand, say, but not bare cover, or the whole pattern is one lamp out.
    for i in (0..LAMPS).filter(|&i| seen[i].is_none()) {
        let here = small.disc(at[i], 0.15 * gap)?;
        let row = i % TEAM_SIZE;
        let near = if row == 0 { i + 1 } else { i - 1 };
        let beside = small.disc(scale(add(at[i], at[near]), 0.5), 0.05 * gap)?;
        if (0..3).all(|c| (here[c] - beside[c]).abs() < 25.0) {
            return None;
        }
    }
    Some((count as f32 - 10.0 * miss - slant(red, green), markers))
}

/// Where the four end lamps are, if an Officiator is in the picture.
pub fn find(frame: &Frame) -> Option<Markers> {
    let small = Small::new(frame);
    let dots = [dots(&small, 0), dots(&small, 1)];
    let [red, green] = [columns(&dots[0]), columns(&dots[1])];
    let mut best: Option<(f32, Markers)> = None;
    'search: for r in &red {
        for g in green.iter().filter(|g| side_by_side(r, g)) {
            if let Some(found) = judge(&small, &dots, r, g) {
                if best.map_or(true, |b| found.0 > b.0) {
                    best = Some(found);
                    if found.0 > CERTAIN {
                        break 'search;
                    }
                }
            }
        }
    }
    let (_, markers) = best?;
    let size = [small.width as f32, small.height as f32];
    Some(markers.map(|m| std::array::from_fn(|k| (m[k] / size[k]).clamp(0.0, 1.0))))
}

/// The furthest any lamp is from its place in the other set, in lamp spacings.
pub fn distance(a: &Markers, b: &Markers, frame: &Frame) -> f32 {
    let px = |m: &Markers| m.map(|[x, y]| [x * frame.width as f32, y * frame.height as f32]);
    let (a, b) = (px(a), px(b));
    let gap = spacing(&a).max(1.0);
    (0..4).map(|i| length(sub(a[i], b[i])) / gap).fold(0.0, f32::max)
}

/// Follows the lamps from one search to the next. A new place counts once two
/// searches agree on it, and tiny differences are left alone.
#[derive(Default)]
pub struct Finder {
    last: Option<Markers>,
}

impl Finder {
    /// Searches a frame. Returns whether the lamps were found, and where they
    /// are if that's not where the markers are now.
    pub fn search(&mut self, frame: &Frame, markers: &Markers) -> (bool, Option<Markers>) {
        let found = find(frame);
        let last = std::mem::replace(&mut self.last, found);
        let (Some(found), Some(last)) = (found, last) else {
            return (false, None);
        };
        if distance(&found, &last, frame) > 0.15 {
            return (false, None);
        }
        let moved = distance(&found, markers, frame) > 0.12;
        (true, moved.then_some(found))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WOOD: [f32; 3] = [70.0, 36.0, 30.0];
    const COVER: [f32; 3] = [158.0, 154.0, 146.0];
    const RED: [f32; 3] = [130.0, 34.0, 38.0];
    const GREEN: [f32; 3] = [74.0, 134.0, 90.0];

    /// Draws a box, given where its end lamps go as fractions of the picture.
    fn picture(markers: &Markers, lit: Option<usize>, hidden: Option<usize>) -> Frame {
        sized_picture(640, 360, markers, lit, hidden)
    }

    fn sized_picture(
        width: usize,
        height: usize,
        markers: &Markers,
        lit: Option<usize>,
        hidden: Option<usize>,
    ) -> Frame {
        let px = |[x, y]: Point| [x * width as f32, y * height as f32];
        let at = lamp_positions(markers).map(px);
        // The cover reaches past the lamps on every side.
        let [a, b, c, d] = markers.map(px);
        let out = |p: Point, q: Point, r: Point| {
            add(p, add(scale(sub(p, q), 0.35), scale(sub(p, r), 0.3)))
        };
        let corners = [out(a, b, c), out(b, a, d), out(d, c, b), out(c, d, a)];
        let gap = spacing(&markers.map(px));
        let mut rgb = Vec::new();
        for y in 0..height {
            for x in 0..width {
                let p = [x as f32, y as f32];
                let mut turns = (0..4).map(|i| {
                    let (e, v) = (sub(corners[(i + 1) % 4], corners[i]), sub(p, corners[i]));
                    e[0] * v[1] - e[1] * v[0] > 0.0
                });
                let first = turns.next().unwrap();
                let mut colour = if turns.all(|t| t == first) { COVER } else { WOOD };
                for i in (0..LAMPS).filter(|&i| hidden != Some(i)) {
                    let r = length(sub(p, at[i])) / gap;
                    if r < 0.28 {
                        colour = if i < TEAM_SIZE { RED } else { GREEN };
                        if lit == Some(i) && r < 0.22 {
                            colour = [254.0, 246.0, 253.0];
                        } else if length(sub(p, add(at[i], [-0.06 * gap; 2]))) < 0.05 * gap {
                            colour = [225.0; 3]; // a glint
                        }
                    } else if r < 0.32 {
                        colour = [40.0; 3];
                    }
                }
                let noise = ((x * 7 + y * 13) % 11) as f32 - 5.0;
                rgb.extend(colour.map(|c| (c + noise).clamp(0.0, 255.0) as u8));
            }
        }
        Frame { width, height, rgb }
    }

    /// A box at a place, turned by some degrees, with a lamp spacing in pixels.
    fn placed(centre: Point, degrees: f32, gap: f32) -> Markers {
        let (s, c) = degrees.to_radians().sin_cos();
        [[-2.2, -2.0], [-2.2, 2.0], [2.2, -2.0], [2.2, 2.0]].map(|[x, y]| {
            let (x, y) = (x * gap, y * gap);
            [centre[0] + (x * c - y * s) / 1280.0, centre[1] + (x * s + y * c) / 720.0]
        })
    }

    fn assert_found(frame: &Frame, want: &Markers, case: &str) {
        let got = find(frame).unwrap_or_else(|| panic!("nothing found: {case}"));
        let off = distance(want, &got, frame);
        assert!(off < 0.1, "{off} lamps out: {case}");
    }

    #[test]
    fn finds_the_box_near_or_far_and_any_way_round() {
        for gap in [24.0, 36.0, 55.0, 85.0] {
            for degrees in [0.0, 35.0, 90.0, 177.0, 250.0] {
                let markers = placed([0.45, 0.52], degrees, gap);
                let frame = picture(&markers, None, None);
                assert_found(&frame, &markers, &format!("{gap} px, {degrees} degrees"));
            }
        }
    }

    #[test]
    fn finds_the_box_seen_from_an_angle() {
        let markers = [[0.32, 0.2], [0.25, 0.8], [0.6, 0.24], [0.68, 0.78]];
        assert_found(&sized_picture(1280, 720, &markers, None, None), &markers, "tilted");
    }

    #[test]
    fn a_lit_lamp_does_not_hide_the_box() {
        let markers = placed([0.5, 0.5], 183.0, 48.0);
        for lamp in 0..LAMPS {
            let frame = picture(&markers, Some(lamp), None);
            assert_found(&frame, &markers, &format!("lamp {lamp} lit"));
        }
    }

    #[test]
    fn nothing_is_found_without_a_whole_box() {
        let wood: Vec<u8> = (0..640 * 360).flat_map(|_| WOOD.map(|c| c as u8)).collect();
        assert!(find(&Frame { width: 640, height: 360, rgb: wood }).is_none());
        let markers = placed([0.5, 0.5], 0.0, 50.0);
        assert!(find(&picture(&markers, None, Some(0))).is_none());
        // Half out of the picture.
        let markers = placed([0.02, 0.5], 0.0, 50.0);
        assert!(find(&picture(&markers, None, None)).is_none());
    }

    #[test]
    fn a_new_place_needs_two_searches_and_jitter_is_ignored() {
        let here = placed([0.5, 0.5], 0.0, 50.0);
        let frame = picture(&here, None, None);
        let mut finder = Finder::default();
        assert_eq!(finder.search(&frame, &placed([0.4, 0.4], 0.0, 40.0)), (false, None));
        let (found, moved) = finder.search(&frame, &placed([0.4, 0.4], 0.0, 40.0));
        assert!(found && distance(&here, &moved.unwrap(), &frame) < 0.1);
        assert_eq!(finder.search(&frame, &here), (true, None));
    }
}
