//! Listens for the Officiator's buzz tone, as a second opinion on the lamps.
//!
//! The tone is learned from the user's own box: its spectrum is remembered, and
//! later sounds are compared with it. Nothing is recorded or stored except that
//! spectrum.

use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;

/// Spectrum resolution; one block of sound is 1/BIN_HZ seconds, about 21 ms.
const BIN_HZ: f32 = 46.875;
/// Bins 6 to 128 cover roughly 300 Hz to 6 kHz.
const FIRST_BIN: usize = 6;
const BINS: usize = 123;

/// How alike two spectra must be, where 1 is identical.
const ALIKE: f32 = 0.8;
/// A buzz may be this much quieter than when learned.
const QUIETEST: f32 = 0.15;
/// Consecutive matching blocks that make a buzz.
const MATCHES: u32 = 2;

const QUIET_BLOCKS: usize = 47; // about 1 s
const LEARN_BLOCKS: usize = 375; // about 8 s
/// Shorter sounds than this (about 100 ms) aren't taken for the tone.
const MIN_TONE_BLOCKS: usize = 5;
/// The two teams' tones may differ, so keep up to two.
const MAX_TONES: usize = 2;

type Spectrum = Vec<f32>;

/// The learned tone: its loudness in each bin.
#[derive(Clone, Debug, PartialEq)]
pub struct Tone(pub Spectrum);

impl Tone {
    pub fn parse(v: &serde_json::Value) -> Option<Self> {
        let bins: Option<Spectrum> = v
            .as_array()?
            .iter()
            .map(|x| x.as_f64().map(|x| x as f32))
            .collect();
        bins.filter(|b| b.len() == BINS).map(Tone)
    }

    /// Its strongest frequency, for display.
    pub fn pitch(&self) -> f32 {
        let peak = (0..self.0.len()).max_by(|&a, &b| self.0[a].total_cmp(&self.0[b]));
        (FIRST_BIN + peak.unwrap_or(0)) as f32 * BIN_HZ
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Learning {
    No,
    /// Measuring the room; everyone should be quiet.
    Quiet,
    /// Waiting for the buzzers to be pressed.
    Buzz,
    /// Finished; Err explains why nothing was learned.
    Done(Result<(), String>),
}

/// Turns blocks of sound into "that was the buzz".
struct Analyser {
    tones: Vec<Tone>,
    /// Background level in each bin, subtracted before comparing.
    noise: Spectrum,
    matches: u32,
    learning: Learning,
    blocks: Vec<Spectrum>,
}

impl Analyser {
    fn new(tones: Vec<Tone>) -> Self {
        Analyser {
            tones,
            noise: vec![0.0; BINS],
            matches: 0,
            learning: Learning::No,
            blocks: Vec::new(),
        }
    }

    fn learn(&mut self) {
        self.learning = Learning::Quiet;
        self.blocks.clear();
        self.matches = 0;
    }

    /// Takes in one block's spectrum; true while the buzz is sounding.
    fn hear(&mut self, spectrum: Spectrum) -> bool {
        match self.learning {
            Learning::Quiet => {
                self.blocks.push(spectrum);
                if self.blocks.len() == QUIET_BLOCKS {
                    // The loudest the room got, bin by bin.
                    self.noise = (0..BINS)
                        .map(|i| self.blocks.iter().map(|b| b[i]).fold(0.0, f32::max))
                        .collect();
                    self.blocks.clear();
                    self.learning = Learning::Buzz;
                }
                false
            }
            Learning::Buzz => {
                self.blocks.push(spectrum);
                if self.blocks.len() == LEARN_BLOCKS {
                    let found = find_tones(&self.blocks, &self.noise);
                    self.blocks.clear();
                    self.learning = Learning::Done(if found.is_empty() {
                        Err("Didn't hear a buzz. Turn the Officiator up and try again.".to_owned())
                    } else {
                        self.tones = found;
                        Ok(())
                    });
                }
                false
            }
            _ => self.compare(&spectrum),
        }
    }

    fn compare(&mut self, spectrum: &Spectrum) -> bool {
        let heard = above(spectrum, &self.noise);
        let hit = self.tones.iter().any(|tone| {
            size(&heard) >= QUIETEST * size(&tone.0) && alike(&heard, &tone.0) >= ALIKE
        });
        if hit {
            self.matches += 1;
        } else {
            self.matches = 0;
            for (noise, now) in self.noise.iter_mut().zip(spectrum) {
                *noise += 0.02 * (now - *noise);
            }
        }
        self.matches >= MATCHES
    }
}

/// Picks out the sustained sounds that stand well clear of the background and
/// groups the ones that sound alike.
fn find_tones(blocks: &[Spectrum], noise: &Spectrum) -> Vec<Tone> {
    let floor = (2.0 * size(noise)).max(1e-3);
    let mut groups: Vec<(Spectrum, usize)> = Vec::new(); // sum and count
    for block in blocks {
        let heard = above(block, noise);
        if size(&heard) < floor {
            continue;
        }
        match groups.iter_mut().find(|(sum, _)| alike(sum, &heard) >= ALIKE) {
            Some((sum, count)) => {
                sum.iter_mut().zip(&heard).for_each(|(s, h)| *s += h);
                *count += 1;
            }
            None => groups.push((heard, 1)),
        }
    }
    groups.retain(|(_, count)| *count >= MIN_TONE_BLOCKS);
    groups.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    groups
        .into_iter()
        .take(MAX_TONES)
        .map(|(sum, count)| Tone(sum.iter().map(|s| s / count as f32).collect()))
        .collect()
}

fn above(spectrum: &Spectrum, noise: &Spectrum) -> Spectrum {
    spectrum.iter().zip(noise).map(|(s, n)| (s - n).max(0.0)).collect()
}

fn size(s: &Spectrum) -> f32 {
    s.iter().map(|x| x * x).sum::<f32>().sqrt()
}

fn alike(a: &Spectrum, b: &Spectrum) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    dot / (size(a) * size(b)).max(1e-12)
}

/// Loudness in each bin of one block, by the Goertzel algorithm. A full-scale
/// sine comes out near 1.
fn spectrum(block: &[f32]) -> Spectrum {
    let n = block.len() as f32;
    let windowed: Vec<f32> = block
        .iter()
        .enumerate()
        .map(|(i, x)| x * (0.5 - 0.5 * (2.0 * PI * i as f32 / n).cos()))
        .collect();
    (FIRST_BIN..FIRST_BIN + BINS)
        .map(|bin| {
            let coeff = 2.0 * (2.0 * PI * bin as f32 / n).cos();
            let (mut s1, mut s2) = (0.0f32, 0.0f32);
            for x in &windowed {
                (s1, s2) = (x + coeff * s1 - s2, s1);
            }
            (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() * 4.0 / n
        })
        .collect()
}

/// State shared between the listening thread, the camera and the window.
pub struct Heard {
    /// When the buzz tone was last sounding.
    pub last: Option<Instant>,
    pub tones: Vec<Tone>,
    pub learning: Learning,
    pub error: Option<String>,
    /// Sound has started arriving.
    pub receiving: bool,
    start_learning: bool,
}

impl Heard {
    pub fn learn(&mut self) {
        self.start_learning = true;
        self.learning = Learning::Quiet;
    }

    /// Whether silence means anything: a tone is known and the mic works.
    pub fn working(&self) -> bool {
        !self.tones.is_empty()
            && self.receiving
            && self.error.is_none()
            && !matches!(self.learning, Learning::Quiet | Learning::Buzz)
    }
}

/// A microphone being listened to. Dropping it stops the thread.
pub struct Listener {
    pub name: String,
    pub heard: Arc<Mutex<Heard>>,
    stop: Arc<AtomicBool>,
}

impl Listener {
    pub fn open(name: String, tones: Vec<Tone>) -> Self {
        let heard = Arc::new(Mutex::new(Heard {
            last: None,
            tones: tones.clone(),
            learning: Learning::No,
            error: None,
            receiving: false,
            start_learning: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        thread::spawn({
            let (name, heard, stop) = (name.clone(), Arc::clone(&heard), Arc::clone(&stop));
            move || {
                let mut analyser = Analyser::new(tones);
                while !stop.load(Ordering::Relaxed) {
                    let Err(error) = listen(&name, &mut analyser, &heard, &stop) else {
                        return;
                    };
                    {
                        let mut heard = heard.lock().unwrap();
                        heard.error = Some(error);
                        heard.learning = Learning::No;
                    }
                    analyser.learning = Learning::No;
                    thread::sleep(Duration::from_secs(2));
                }
            }
        });
        Listener { name, heard, stop }
    }

    pub fn lock(&self) -> MutexGuard<'_, Heard> {
        self.heard.lock().unwrap()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Names of the microphones on this computer. On its own thread, like the
/// camera list, to keep clear of the window's COM setup.
pub fn list() -> Vec<String> {
    thread::spawn(|| {
        cpal::default_host()
            .input_devices()
            .map(|found| found.filter_map(|d| d.name().ok()).collect())
            .unwrap_or_default()
    })
    .join()
    .unwrap_or_default()
}

/// The microphone built into a camera, going by a shared word in their names:
/// "Logitech BRIO" goes with "Microphone (2- Logitech BRIO)".
pub fn matching<'a>(mics: &'a [String], camera: &str) -> Option<&'a String> {
    let camera = camera.to_lowercase();
    mics.iter().find(|mic| mic.to_lowercase().contains(&camera))
}

/// Listens until told to stop (Ok) or the microphone fails (Err).
fn listen(
    name: &str,
    analyser: &mut Analyser,
    heard: &Mutex<Heard>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let failed = |e: &dyn std::fmt::Display| format!("Can't listen with {name}: {e}");
    let device = cpal::default_host()
        .input_devices()
        .map_err(|e| failed(&e))?
        .find(|d| d.name().is_ok_and(|n| n == name))
        .ok_or_else(|| format!("{name} isn't connected."))?;
    let config = device.default_input_config().map_err(|e| failed(&e))?;
    let channels = config.channels() as usize;
    let block = (config.sample_rate().0 as f32 / BIN_HZ).round() as usize;

    let (tx, rx) = mpsc::channel::<Result<Vec<f32>, String>>();
    let broken = tx.clone();
    let on_error = move |e: cpal::StreamError| {
        let _ = broken.send(Err(e.to_string()));
    };
    let format = config.sample_format();
    let config = config.into();
    // Channels are averaged to mono as they arrive.
    macro_rules! stream {
        ($sample:ty) => {
            device.build_input_stream(
                &config,
                move |data: &[$sample], _: &cpal::InputCallbackInfo| {
                    let mono = data
                        .chunks_exact(channels)
                        .map(|c| c.iter().map(|&s| cpal::Sample::to_float_sample(s) as f32).sum::<f32>() / channels as f32)
                        .collect();
                    let _ = tx.send(Ok(mono));
                },
                on_error,
                None,
            )
        };
    }
    let stream = match format {
        SampleFormat::F32 => stream!(f32),
        SampleFormat::I16 => stream!(i16),
        SampleFormat::I32 => stream!(i32),
        other => return Err(failed(&format!("unsupported format {other}"))),
    }
    .map_err(|e| failed(&e))?;
    stream.play().map_err(|e| failed(&e))?;

    let mut pending: Vec<f32> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(samples)) => pending.extend(samples),
            Ok(Err(e)) => return Err(failed(&e)),
            Err(RecvTimeoutError::Timeout) => return Err(failed(&"no sound is arriving")),
            Err(RecvTimeoutError::Disconnected) => return Err(failed(&"it stopped")),
        }
        while pending.len() >= block {
            let spectrum = spectrum(&pending[..block]);
            pending.drain(..block);
            let mut heard = heard.lock().unwrap();
            if std::mem::take(&mut heard.start_learning) {
                analyser.learn();
            }
            if analyser.hear(spectrum) {
                heard.last = Some(Instant::now());
            }
            heard.error = None;
            heard.receiving = true;
            if heard.learning != analyser.learning {
                heard.learning = analyser.learning.clone();
                heard.tones = analyser.tones.clone();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f32 = 48_000.0;
    const BLOCK: usize = 1024;

    /// A block of a tone with harmonics, like a piezo or square-wave buzzer.
    fn buzz(hz: f32, gain: f32, n: usize) -> Vec<f32> {
        (0..BLOCK)
            .map(|i| {
                let t = (n * BLOCK + i) as f32 / RATE;
                let part = |k: f32| (2.0 * PI * hz * k * t).sin() / k;
                gain * (part(1.0) + part(3.0) + part(5.0))
            })
            .collect()
    }

    /// Repeatable noise standing in for a murmuring room.
    fn room(gain: f32, n: usize) -> Vec<f32> {
        let mut x = 12345 + n as u32 * 7919;
        (0..BLOCK)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                gain * ((x >> 16) as f32 / 32768.0 - 1.0)
            })
            .collect()
    }

    fn mix(a: Vec<f32>, b: Vec<f32>) -> Vec<f32> {
        a.iter().zip(b).map(|(x, y)| x + y).collect()
    }

    /// Learns in a quiet room from a buzz at each of the given pitches.
    fn taught(pitches: &[f32]) -> Analyser {
        let mut a = Analyser::new(Vec::new());
        a.learn();
        for n in 0..QUIET_BLOCKS {
            a.hear(spectrum(&room(0.005, n)));
        }
        assert_eq!(a.learning, Learning::Buzz);
        for n in 0..LEARN_BLOCKS {
            let mut sound = room(0.005, n);
            // 30 blocks of tone, then 30 of quiet, for each pitch in turn.
            if n / 30 % 2 == 1 {
                if let Some(&hz) = pitches.get(n / 60) {
                    sound = mix(sound, buzz(hz, 0.2, n));
                }
            }
            a.hear(spectrum(&sound));
        }
        a
    }

    #[test]
    fn a_learned_tone_is_recognised_within_two_blocks() {
        let mut a = taught(&[1000.0]);
        assert_eq!(a.learning, Learning::Done(Ok(())));
        assert_eq!(a.tones.len(), 1);
        assert!((a.tones[0].pitch() - 1000.0).abs() < BIN_HZ);
        for n in 0..50 {
            assert!(!a.hear(spectrum(&room(0.005, n))));
        }
        assert!(!a.hear(spectrum(&buzz(1000.0, 0.2, 0))));
        assert!(a.hear(spectrum(&buzz(1000.0, 0.2, 1))));
        // Quieter, and with people talking over it.
        for n in 0..5 {
            a.hear(spectrum(&room(0.03, n)));
        }
        assert!((0..5).any(|n| a.hear(spectrum(&mix(buzz(1000.0, 0.08, n), room(0.03, n))))));
    }

    #[test]
    fn other_sounds_are_not_the_buzz() {
        let mut a = taught(&[1000.0]);
        for hz in [400.0, 700.0, 1300.0, 1568.0, 2500.0] {
            for n in 0..20 {
                assert!(!a.hear(spectrum(&buzz(hz, 0.2, n))), "{hz} Hz");
            }
        }
        for n in 0..100 {
            assert!(!a.hear(spectrum(&room(0.3, n))), "loud noise");
        }
    }

    #[test]
    fn each_teams_tone_can_be_learned() {
        let mut a = taught(&[1000.0, 1400.0]);
        assert_eq!(a.tones.len(), 2);
        for hz in [1000.0, 1400.0] {
            assert!((0..4).any(|n| a.hear(spectrum(&buzz(hz, 0.2, n)))));
        }
    }

    #[test]
    fn learning_from_silence_fails_and_keeps_the_old_tone() {
        let a = taught(&[]);
        assert!(matches!(a.learning, Learning::Done(Err(_))));
        let mut b = taught(&[1000.0]);
        let known = b.tones.clone();
        b.learn();
        for n in 0..QUIET_BLOCKS + LEARN_BLOCKS {
            b.hear(spectrum(&room(0.005, n)));
        }
        assert!(matches!(b.learning, Learning::Done(Err(_))));
        assert_eq!(b.tones, known);
    }

    #[test]
    fn a_cameras_own_microphone_is_found() {
        let mics = ["Microphone Array (Realtek)", "Microphone (2- Logitech BRIO)"].map(str::to_owned);
        assert_eq!(matching(&mics, "Logitech BRIO"), Some(&mics[1]));
        assert_eq!(matching(&mics, "Surface Camera Front"), None);
    }
}
