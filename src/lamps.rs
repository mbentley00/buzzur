//! Works out which lamp is lit on an Anderson Officiator from camera frames.
//!
//! The moderator box has two columns of five lamps, red 1-5 and green 1-5.
//! Marking the four end lamps is enough to place all ten. Each lamp is compared
//! with how bright it looked when dark, after discounting whatever changed for
//! all of them at once (room lights, the camera adjusting its exposure).
//!
//! A hand reaching for the reset button can look as bright as a lamp, so the
//! cover on either side of each lamp is watched as well: a lit lamp hardly
//! changes it, while a hand or its shadow does.
//!
//! If the buzz tone is being listened for too, hearing it confirms a lamp at
//! once. A lamp nobody heard still counts, but only after staying lit a while,
//! so a noisy room can't lose a real buzz.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Player lamps on an Officiator, in two teams of `TEAM_SIZE`.
pub const LAMPS: usize = 10;
pub const TEAM_SIZE: usize = 5;

/// How much brighter (of 255) a lamp must get to count as lit.
pub const DEFAULT_THRESHOLD: f32 = 40.0;

const LEARN_FRAMES: usize = 10;
/// A lamp must stay dark this long before it counts as reset.
const DARK_TIME: Duration = Duration::from_millis(150);
/// How recently the tone must have been heard to confirm a lamp, and how long an
/// unheard lamp must stay lit instead.
const HEARD_TIME: Duration = Duration::from_millis(700);
const UNHEARD_TIME: Duration = Duration::from_millis(600);
/// How long the view may be disturbed before it's worth mentioning.
const BLOCKED_TIME: Duration = Duration::from_secs(2);

/// Identifies one run of a lamp source, whether webcam or phone.
pub fn next_conn() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A lamp's name as printed on the box, e.g. "Green 5".
pub fn lamp_name(lamp: usize) -> String {
    let side = if lamp < TEAM_SIZE { "Red" } else { "Green" };
    format!("{side} {}", lamp % TEAM_SIZE + 1)
}

/// An RGB image, three bytes per pixel.
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u8>,
}

/// Positions of lamps red 1, red 5, green 1 and green 5, as fractions of the
/// frame's width and height.
pub type Markers = [[f32; 2]; 4];

/// Where a point of a picture goes when the picture is turned clockwise by
/// some quarter turns. Four minus as many turns take it back.
pub fn turn_point([x, y]: [f32; 2], quarters: u8) -> [f32; 2] {
    match quarters % 4 {
        0 => [x, y],
        1 => [1.0 - y, x],
        2 => [1.0 - x, 1.0 - y],
        _ => [y, 1.0 - x],
    }
}

/// The quarter turns that show the box the right way up, with lamp 5 below
/// lamp 1. Keeps to the present turn while that's near enough, so a box lying
/// at an angle doesn't make the picture flick back and forth.
pub fn upright(markers: &Markers, frame: &Frame, now: u8) -> u8 {
    let [red1, red5, green1, green5] = *markers;
    let along = [
        (red5[0] - red1[0] + green5[0] - green1[0]) * frame.width as f32,
        (red5[1] - red1[1] + green5[1] - green1[1]) * frame.height as f32,
    ];
    // How far down the screen lamps 1 to 5 run after each turn.
    let down = [along[1], along[0], -along[1], -along[0]];
    if down[now as usize % 4] > 0.5 * along[0].hypot(along[1]) {
        return now % 4;
    }
    (0..4).max_by(|&a, &b| down[a as usize].total_cmp(&down[b as usize])).unwrap_or(now)
}

/// How the box lies in the picture as it's shown: whether green is on the left,
/// and whether lamp 5 is at the top. A box lying on its side counts as upright.
pub fn box_order(markers: &Markers, turn: u8) -> (bool, bool) {
    let [red1, red5, green1, green5] = markers.map(|m| turn_point(m, turn));
    let across = |a: [f32; 2], b: [f32; 2], k: usize| b[k] - a[k];
    let run: [f32; 2] = std::array::from_fn(|k| across(red1, red5, k) + across(green1, green5, k));
    if run[0].abs() > run[1].abs() {
        return (false, false);
    }
    (red1[0] + red5[0] > green1[0] + green5[0], run[1] < 0.0)
}

/// Moves all the markers together, stopping at the edge of the picture.
pub fn shifted(markers: &Markers, by: [f32; 2]) -> Markers {
    let by: [f32; 2] = std::array::from_fn(|k| {
        let low = markers.iter().map(|m| m[k]).fold(1.0, f32::min);
        let high = markers.iter().map(|m| m[k]).fold(0.0, f32::max);
        by[k].clamp(-low, 1.0 - high)
    });
    markers.map(|[x, y]| [x + by[0], y + by[1]])
}

/// Swaps the two ends of the box, leaving the markers where they are: red 1
/// changes places with green 5, and red 5 with green 1.
pub fn reversed(markers: &Markers) -> Markers {
    let [red1, red5, green1, green5] = *markers;
    [green5, green1, red5, red1]
}

/// Where all ten lamps are, given the four end ones. Uses the perspective of
/// the marked quadrilateral, so the camera needn't look straight down.
pub fn lamp_positions(markers: &Markers) -> [[f32; 2]; LAMPS] {
    // Unit square to quadrilateral, with u running red to green and v from
    // lamp 1 to lamp 5.
    let [p0, p3, p1, p2] = *markers;
    let d1 = [p1[0] - p2[0], p1[1] - p2[1]];
    let d2 = [p3[0] - p2[0], p3[1] - p2[1]];
    let s = [
        p0[0] - p1[0] + p2[0] - p3[0],
        p0[1] - p1[1] + p2[1] - p3[1],
    ];
    let det = d1[0] * d2[1] - d2[0] * d1[1];
    let (g, h) = if det.abs() < 1e-6 {
        (0.0, 0.0)
    } else {
        (
            (s[0] * d2[1] - d2[0] * s[1]) / det,
            (d1[0] * s[1] - s[0] * d1[1]) / det,
        )
    };
    std::array::from_fn(|i| {
        let u = (i / TEAM_SIZE) as f32;
        let v = (i % TEAM_SIZE) as f32 / (TEAM_SIZE - 1) as f32;
        let w = g * u + h * v + 1.0;
        std::array::from_fn(|k| {
            let a = p1[k] - p0[k] + g * p1[k];
            let b = p3[k] - p0[k] + h * p3[k];
            (a * u + b * v + p0[k]) / w
        })
    })
}

/// What one frame shows at one lamp.
#[derive(Clone, Copy, Default)]
pub struct Sample {
    /// Mean of all three channels. A lit lamp looks almost white, while a dark
    /// one can be a vivid red or green that's already close to full strength.
    lamp: f32,
    /// Mean colour of the cover on each side of the lamp.
    plate: [[f32; 3]; 2],
}

pub type Samples = [Sample; LAMPS];

pub fn sample(frame: &Frame, markers: &Markers) -> Samples {
    let (w, h) = (frame.width as f32, frame.height as f32);
    let at = lamp_positions(markers).map(|[x, y]| [x * w, y * h]);
    std::array::from_fn(|i| {
        // The vector to the neighbouring lamp sets the scale and direction.
        let j = if i % TEAM_SIZE == 0 { i } else { i - 1 };
        let step = [at[j + 1][0] - at[j][0], at[j + 1][1] - at[j][1]];
        let spacing = step[0].hypot(step[1]);
        let mut lamp = 0.0;
        let mut count = 0.0;
        for_disc(frame, at[i], 0.22 * spacing, |px| {
            lamp += px.iter().map(|&c| c as f32).sum::<f32>() / 3.0;
            count += 1.0;
        });
        let plate = [-0.5, 0.5].map(|side| {
            let centre = [at[i][0] + side * step[1], at[i][1] - side * step[0]];
            let mut sum = [0.0f32; 3];
            let mut count = 0.0f32;
            for_disc(frame, centre, 0.1 * spacing, |px| {
                (0..3).for_each(|c| sum[c] += px[c] as f32);
                count += 1.0;
            });
            sum.map(|s| s / count.max(1.0))
        });
        Sample {
            lamp: lamp / f32::max(count, 1.0),
            plate,
        }
    })
}

/// Visits a 9x9 grid of pixels over a disc, skipping any outside the frame.
fn for_disc(frame: &Frame, centre: [f32; 2], radius: f32, mut visit: impl FnMut(&[u8])) {
    let radius = radius.max(1.0);
    for gy in -4i32..=4 {
        for gx in -4i32..=4 {
            if gx * gx + gy * gy > 16 {
                continue;
            }
            let x = (centre[0] + gx as f32 * radius / 4.0).floor();
            let y = (centre[1] + gy as f32 * radius / 4.0).floor();
            if x >= 0.0 && y >= 0.0 && (x as usize) < frame.width && (y as usize) < frame.height {
                let at = (y as usize * frame.width + x as usize) * 3;
                visit(&frame.rgb[at..at + 3]);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    /// Not watching: the markers are still being placed.
    Off,
    /// Learning what the dark lamps look like. `lit` is a lamp that seems to be
    /// on already, which has to be reset first.
    Learning { lit: Option<usize> },
    Watching {
        lit: Option<usize>,
        /// Something has been in the way for a while, or the camera moved.
        blocked: bool,
    },
}

pub struct Detector {
    pub threshold: f32,
    /// Whether the buzz tone is being listened for, and when it last sounded.
    pub listening: bool,
    pub heard: Option<Instant>,
    phase: Phase,
    recent: VecDeque<Samples>,
    dark: Samples,
    /// Seen lit in the previous frame, since when, but not yet reported.
    candidate: Option<(usize, Instant)>,
    dark_since: Option<Instant>,
    blocked_since: Option<Instant>,
}

impl Detector {
    pub fn new(threshold: f32) -> Self {
        Detector {
            threshold,
            listening: false,
            heard: None,
            phase: Phase::Off,
            recent: VecDeque::new(),
            dark: Default::default(),
            candidate: None,
            dark_since: None,
            blocked_since: None,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn lit(&self) -> Option<usize> {
        match self.phase {
            Phase::Watching { lit, .. } => lit,
            _ => None,
        }
    }

    pub fn start(&mut self) {
        *self = Detector::new(self.threshold);
        self.phase = Phase::Learning { lit: None };
    }

    pub fn stop(&mut self) {
        self.phase = Phase::Off;
    }

    /// Takes in one frame. Read `lit` afterwards for the result.
    pub fn update(&mut self, s: &Samples, now: Instant) {
        match self.phase {
            Phase::Off => {}
            Phase::Learning { .. } => self.learn(s),
            Phase::Watching { lit, .. } => {
                let lit = self.watch(s, lit, now);
                let blocked = self
                    .blocked_since
                    .is_some_and(|t| now.duration_since(t) >= BLOCKED_TIME);
                self.phase = Phase::Watching { lit, blocked };
            }
        }
    }

    fn learn(&mut self, s: &Samples) {
        self.recent.push_back(*s);
        if self.recent.len() <= LEARN_FRAMES {
            return;
        }
        self.recent.pop_front();
        let n = LEARN_FRAMES as f32;
        let mean: Samples = std::array::from_fn(|i| {
            let mut m = Sample::default();
            for r in &self.recent {
                m.lamp += r[i].lamp / n;
                for side in 0..2 {
                    (0..3).for_each(|c| m.plate[side][c] += r[i].plate[side][c] / n);
                }
            }
            m
        });
        // Lamps in a column are the same colour, so a lit one stands out.
        let limit = self.threshold.max(60.0);
        let lit = (0..LAMPS).find(|&i| {
            let side = i / TEAM_SIZE * TEAM_SIZE;
            let column = median(mean[side..side + TEAM_SIZE].iter().map(|m| m.lamp));
            mean[i].lamp - column > limit
        });
        let steady = (0..LAMPS).all(|i| {
            self.recent
                .iter()
                .all(|r| (r[i].lamp - mean[i].lamp).abs() < self.threshold / 4.0)
        });
        if lit.is_none() && steady {
            self.dark = mean;
            self.phase = Phase::Watching {
                lit: None,
                blocked: false,
            };
        } else {
            self.phase = Phase::Learning { lit };
        }
    }

    fn watch(&mut self, s: &Samples, lit: Option<usize>, now: Instant) -> Option<usize> {
        let common = median((0..LAMPS).map(|i| s[i].lamp - self.dark[i].lamp));
        let rise: [f32; LAMPS] = std::array::from_fn(|i| s[i].lamp - self.dark[i].lamp - common);

        let plate_diff = |i: usize, side: usize, c: usize| {
            s[i].plate[side][c] - self.dark[i].plate[side][c]
        };
        let plate_common: [f32; 3] = std::array::from_fn(|c| {
            median((0..LAMPS * 2).map(|k| plate_diff(k / 2, k % 2, c)))
        });
        let covered: [bool; LAMPS] = std::array::from_fn(|i| {
            let change = (0..6)
                .map(|k| (plate_diff(i, k / 3, k % 3) - plate_common[k % 3]).abs())
                .fold(0.0, f32::max);
            // A bright lamp throws a little glow on the cover; allow for it.
            change > f32::max(30.0, 0.18 * rise[i])
        });
        if !covered.contains(&true) {
            self.blocked_since = None;
        } else if self.blocked_since.is_none() {
            self.blocked_since = Some(now);
        }

        // Exactly one lamp must stand out: at power-up the box tests them all,
        // and a lit lamp also shines on its neighbours.
        let mut order: Vec<usize> = (0..LAMPS).filter(|&i| !covered[i]).collect();
        order.sort_by(|&a, &b| rise[b].total_cmp(&rise[a]));
        let seen = order.first().copied().filter(|&top| {
            let second = order.get(1).map_or(0.0, |&i| rise[i]);
            rise[top] >= self.threshold && second < 0.6 * rise[top]
        });

        let previous = self.candidate.take();
        if let Some(top) = seen {
            self.dark_since = None;
            if lit == Some(top) {
                return lit;
            }
            // A second frame must agree, and preferably the sound as well.
            if let Some((_, since)) = previous.filter(|&(lamp, _)| lamp == top) {
                let heard = self
                    .heard
                    .is_some_and(|t| now.saturating_duration_since(t) <= HEARD_TIME);
                if !self.listening || heard || now.duration_since(since) >= UNHEARD_TIME {
                    return Some(top);
                }
                self.candidate = Some((top, since));
            } else {
                self.candidate = Some((top, now));
            }
            return lit;
        }
        let Some(was) = lit else {
            if !covered.contains(&true) && rise.iter().all(|r| r.abs() < self.threshold / 2.0) {
                self.follow_light(s);
            }
            return None;
        };
        // While a hand is over the lamp there's no telling, so nothing changes.
        if covered[was] || rise[was] >= self.threshold / 2.0 {
            self.dark_since = None;
            return lit;
        }
        let since = *self.dark_since.get_or_insert(now);
        if now.duration_since(since) < DARK_TIME {
            return lit;
        }
        self.dark_since = None;
        None
    }

    /// Lets the idea of "dark" drift with the daylight.
    fn follow_light(&mut self, s: &Samples) {
        const RATE: f32 = 0.02;
        for (dark, now) in self.dark.iter_mut().zip(s) {
            dark.lamp += RATE * (now.lamp - dark.lamp);
            for side in 0..2 {
                for c in 0..3 {
                    dark.plate[side][c] += RATE * (now.plate[side][c] - dark.plate[side][c]);
                }
            }
        }
    }
}

fn median(values: impl Iterator<Item = f32>) -> f32 {
    let mut v: Vec<f32> = values.collect();
    v.sort_by(f32::total_cmp);
    let mid = v.len() / 2;
    if v.len() % 2 == 0 {
        (v[mid - 1] + v[mid]) / 2.0
    } else {
        v[mid]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLATE: [f32; 3] = [180.0, 173.0, 155.0];
    const SKIN: [f32; 3] = [200.0, 150.0, 120.0];

    /// Dark lamps, with levels measured from a photo of a real Officiator.
    fn dark() -> Samples {
        let levels = [61.0, 59.0, 58.0, 55.0, 53.0, 33.0, 40.0, 48.0, 48.0, 45.0];
        levels.map(|lamp| Sample {
            lamp,
            plate: [PLATE; 2],
        })
    }

    /// The same with one lamp on, including the glow measured on the lamp next
    /// to it and on the cover.
    fn lit(lamp: usize) -> Samples {
        let mut s = dark();
        s[lamp].lamp = 237.0;
        s[lamp].plate[0][1] += 28.0;
        let neighbour = if lamp % TEAM_SIZE == 0 { lamp + 1 } else { lamp - 1 };
        s[neighbour].lamp += 50.0;
        s
    }

    fn cover(s: &mut Samples, lamp: usize) {
        s[lamp] = Sample {
            lamp: 200.0,
            plate: [SKIN; 2],
        };
    }

    struct Rig {
        detector: Detector,
        now: Instant,
    }

    impl Rig {
        fn new() -> Self {
            let mut rig = Rig {
                detector: Detector::new(DEFAULT_THRESHOLD),
                now: Instant::now(),
            };
            rig.detector.start();
            rig
        }

        fn watching() -> Self {
            let mut rig = Rig::new();
            rig.show(&dark(), 15);
            assert_eq!(rig.detector.phase(), Phase::Watching { lit: None, blocked: false });
            rig
        }

        /// Shows the same thing for some frames at 30 fps.
        fn show(&mut self, s: &Samples, frames: usize) -> Option<usize> {
            for _ in 0..frames {
                self.now += Duration::from_millis(33);
                self.detector.update(s, self.now);
            }
            self.detector.lit()
        }
    }

    #[test]
    fn the_box_is_laid_out_as_the_picture_shows_it() {
        let upright = [[0.4, 0.3], [0.4, 0.7], [0.6, 0.3], [0.6, 0.7]];
        assert_eq!(box_order(&upright, 0), (false, false));
        assert_eq!(box_order(&upright, 2), (true, true));
        // Sent sideways by a phone, then turned to be upside down.
        let sideways = upright.map(|m| turn_point(m, 1));
        assert_eq!(box_order(&sideways, 1), (true, true));
        assert_eq!(box_order(&sideways, 3), (false, false));
        assert_eq!(box_order(&sideways, 0), (false, false));
    }

    #[test]
    fn every_lamp_is_recognised_and_its_reset_noticed() {
        let mut rig = Rig::watching();
        for lamp in 0..LAMPS {
            assert_eq!(rig.show(&lit(lamp), 1), None, "one frame isn't enough");
            assert_eq!(rig.show(&lit(lamp), 1), Some(lamp));
            assert_eq!(rig.show(&lit(lamp), 300), Some(lamp));
            assert_eq!(rig.show(&dark(), 2), Some(lamp), "could be a flicker");
            assert_eq!(rig.show(&dark(), 5), None);
        }
    }

    #[test]
    fn a_new_lamp_replaces_the_old_one_directly() {
        let mut rig = Rig::watching();
        rig.show(&lit(2), 5);
        assert_eq!(rig.show(&lit(8), 2), Some(8));
    }

    #[test]
    fn the_whole_box_lighting_up_is_not_a_buzz() {
        let mut rig = Rig::watching();
        assert_eq!(rig.show(&dark().map(|s| Sample { lamp: 237.0, ..s }), 30), None);
        let mut two = lit(1);
        two[7].lamp = 230.0;
        assert_eq!(rig.show(&two, 30), None);
    }

    #[test]
    fn changing_room_light_is_ignored_but_buzzes_still_register() {
        let mut rig = Rig::watching();
        let brighter = |s: Samples| {
            s.map(|s| Sample {
                lamp: (s.lamp + 35.0).min(255.0),
                plate: s.plate.map(|p| p.map(|c| c + 50.0)),
            })
        };
        assert_eq!(rig.show(&brighter(dark()), 30), None);
        assert_eq!(rig.show(&brighter(lit(4)), 2), Some(4));
    }

    #[test]
    fn a_hand_near_the_lamps_is_not_a_buzz() {
        let mut rig = Rig::watching();
        let mut s = dark();
        cover(&mut s, 4);
        assert_eq!(rig.show(&s, 30), None);
        cover(&mut s, 3);
        cover(&mut s, 9);
        assert_eq!(rig.show(&s, 60), None);
        assert_eq!(rig.detector.phase(), Phase::Watching { lit: None, blocked: true });
        rig.show(&dark(), 1);
        assert_eq!(rig.detector.phase(), Phase::Watching { lit: None, blocked: false });
    }

    #[test]
    fn a_hand_pressing_reset_does_not_repeat_or_cancel_the_buzz() {
        let mut rig = Rig::watching();
        rig.show(&lit(4), 5);
        let mut s = dark();
        cover(&mut s, 4);
        assert_eq!(rig.show(&s, 30), Some(4), "can't tell while it's covered");
        assert_eq!(rig.show(&dark(), 6), None);
    }

    #[test]
    fn hearing_the_buzz_confirms_a_lamp_and_silence_only_delays_it() {
        let mut rig = Rig::watching();
        rig.detector.listening = true;
        rig.detector.heard = Some(rig.now);
        assert_eq!(rig.show(&lit(3), 2), Some(3));
        rig.show(&dark(), 60);
        // Nothing heard this time: a brief flash is dropped, a steady lamp counts.
        assert_eq!(rig.show(&lit(6), 10), None);
        assert_eq!(rig.show(&dark(), 5), None);
        assert_eq!(rig.show(&lit(6), 10), None);
        assert_eq!(rig.show(&lit(6), 12), Some(6));
        // The sound can also arrive a little after the light.
        rig.show(&dark(), 10);
        assert_eq!(rig.show(&lit(1), 3), None);
        rig.detector.heard = Some(rig.now);
        assert_eq!(rig.show(&lit(1), 1), Some(1));
    }

    #[test]
    fn learning_waits_for_a_lit_lamp_to_be_reset() {
        let mut rig = Rig::new();
        rig.show(&lit(9), 20);
        assert_eq!(rig.detector.phase(), Phase::Learning { lit: Some(9) });
        rig.show(&dark(), 15);
        assert_eq!(rig.detector.phase(), Phase::Watching { lit: None, blocked: false });
    }

    /// A frame with the lamps in these colours on the cover.
    fn painted(markers: &Markers, colours: &[[u8; 3]; LAMPS]) -> Frame {
        let (width, height) = (400, 400);
        let mut frame = Frame { width, height, rgb: vec![190; width * height * 3] };
        for (i, [x, y]) in lamp_positions(markers).into_iter().enumerate() {
            let (cx, cy) = ((x * 400.0) as usize, (y * 400.0) as usize);
            for py in cy - 15..=cy + 15 {
                for px in cx - 15..=cx + 15 {
                    let at = (py * width + px) * 3;
                    frame.rgb[at..at + 3].copy_from_slice(&colours[i]);
                }
            }
        }
        frame
    }

    #[test]
    fn lit_lamps_stand_out_in_the_colours_real_cameras_show() {
        // Dark lamps, then a lit red and a lit green one. The Pixel's lit red
        // and the Brio's lit green weren't seen, so the other camera's are used.
        let pixel = [
            [207, 31, 26], [193, 26, 22], [184, 24, 20], [181, 22, 18], [182, 20, 20],
            [77, 184, 133], [80, 184, 131], [72, 171, 118], [64, 158, 106], [69, 169, 114],
        ];
        let brio = [
            [100, 29, 30], [110, 29, 30], [109, 36, 37], [90, 29, 30], [91, 28, 30],
            [72, 129, 90], [70, 123, 85], [66, 120, 75], [72, 126, 83], [68, 115, 77],
        ];
        let (red, green) = ([242, 188, 227], [224, 239, 219]);
        let markers = [[0.25, 0.2], [0.25, 0.8], [0.75, 0.2], [0.75, 0.8]];
        for dark in [pixel, brio] {
            for lamp in 0..LAMPS {
                let mut lit = dark;
                lit[lamp] = if lamp < TEAM_SIZE { red } else { green };
                let [dark, lit] = [dark, lit].map(|c| sample(&painted(&markers, &c), &markers));

                let mut rig = Rig::new();
                rig.show(&lit, 20);
                assert_eq!(rig.detector.phase(), Phase::Learning { lit: Some(lamp) });
                assert_eq!(rig.show(&dark, 15), None);
                assert_eq!(rig.show(&lit, 2), Some(lamp));
                assert_eq!(rig.show(&dark, 8), None);
            }
        }
    }

    #[test]
    fn marking_the_end_lamps_places_the_rest() {
        // Read off a photo of the real box, taken at an angle.
        let px = |x: f32, y: f32| [x / 1502.0, y / 2000.0];
        let at = lamp_positions(&[
            px(473.0, 923.0),
            px(508.0, 1277.0),
            px(842.0, 877.0),
            px(886.0, 1234.0),
        ]);
        for (lamp, x, y) in [(1, 481.0, 1009.0), (3, 498.0, 1187.0), (6, 853.0, 963.0), (7, 864.0, 1052.0)] {
            let (dx, dy) = (at[lamp][0] * 1502.0 - x, at[lamp][1] * 2000.0 - y);
            assert!(dx.hypot(dy) < 8.0, "{} is off by {dx}, {dy}", lamp_name(lamp));
        }
    }

    #[test]
    fn the_box_is_shown_upright_however_the_camera_is_held() {
        let frame = Frame { width: 1280, height: 720, rgb: Vec::new() };
        let box_at = |degrees: f32| {
            let (s, c) = degrees.to_radians().sin_cos();
            [[-0.5, -1.0], [-0.5, 1.0], [0.5, -1.0], [0.5, 1.0]].map(|[x, y]: [f32; 2]| {
                [0.5 + (x * c - y * s) * 0.1, 0.5 + (x * s + y * c) * 0.1 * 1280.0 / 720.0]
            })
        };
        for degrees in [0.0, 30.0, 90.0, 120.0, 180.0, 200.0, 270.0, 285.0] {
            let markers = box_at(degrees);
            for now in 0..4 {
                let quarters = upright(&markers, &frame, now);
                let [red1, red5, green1, _] = markers.map(|m| turn_point(m, quarters));
                assert!(red5[1] > red1[1], "{degrees}: 5 should be below 1");
                assert!(green1[0] > red1[0], "{degrees}: green should be on the right");
            }
        }
        // Just past halfway either way, the picture stays as it is.
        assert_eq!(upright(&box_at(40.0), &frame, 0), 0);
        assert_eq!(upright(&box_at(50.0), &frame, 0), 0);
        assert_eq!(upright(&box_at(75.0), &frame, 0), 3);
        assert_eq!(upright(&box_at(50.0), &frame, 3), 3);
        let point = [0.2, 0.7];
        for quarters in 0..4 {
            let back = turn_point(turn_point(point, quarters), 4 - quarters);
            assert!((back[0] - 0.2).abs() < 1e-6 && (back[1] - 0.7).abs() < 1e-6);
        }
    }

    #[test]
    fn reversing_the_markers_keeps_their_places_and_swaps_their_names() {
        let markers = [[0.2, 0.1], [0.25, 0.8], [0.7, 0.2], [0.8, 0.9]];
        let before = lamp_positions(&markers);
        let after = lamp_positions(&reversed(&markers));
        for lamp in 0..LAMPS {
            for k in 0..2 {
                assert!((before[lamp][k] - after[LAMPS - 1 - lamp][k]).abs() < 1e-4);
            }
        }
        assert_eq!(reversed(&reversed(&markers)), markers);
    }

    #[test]
    fn moving_the_markers_together_keeps_their_shape_inside_the_picture() {
        let markers = [[0.25, 0.25], [0.25, 0.75], [0.5, 0.25], [0.5, 0.75]];
        let moved = shifted(&markers, [0.125, -0.125]);
        assert_eq!(moved, [[0.375, 0.125], [0.375, 0.625], [0.625, 0.125], [0.625, 0.625]]);
        let stopped = shifted(&markers, [9.0, -9.0]);
        assert_eq!(stopped, [[0.75, 0.0], [0.75, 0.5], [1.0, 0.0], [1.0, 0.5]]);
    }

    #[test]
    fn sampling_reads_the_marked_lamps() {
        let (width, height) = (400, 400);
        let markers = [[0.25, 0.2], [0.25, 0.8], [0.75, 0.2], [0.75, 0.8]];
        let mut frame = Frame { width, height, rgb: vec![180; width * height * 3] };
        for (i, [x, y]) in lamp_positions(&markers).into_iter().enumerate() {
            let (cx, cy) = ((x * 400.0) as i32, (y * 400.0) as i32);
            for py in cy - 15..=cy + 15 {
                for px in cx - 15..=cx + 15 {
                    let at = (py as usize * width + px as usize) * 3;
                    let v = if i == 6 { [90, 250, 90] } else { [20, 40, 20] };
                    frame.rgb[at..at + 3].copy_from_slice(&v);
                }
            }
        }
        let s = sample(&frame, &markers);
        for (i, s) in s.iter().enumerate() {
            assert_eq!(s.lamp.round(), if i == 6 { 143.0 } else { 27.0 });
            assert_eq!(s.plate, [[180.0; 3]; 2]);
        }
    }

    #[test]
    fn lamps_are_named_as_printed_on_the_box() {
        assert_eq!(lamp_name(0), "Red 1");
        assert_eq!(lamp_name(4), "Red 5");
        assert_eq!(lamp_name(5), "Green 1");
        assert_eq!(lamp_name(9), "Green 5");
    }
}
