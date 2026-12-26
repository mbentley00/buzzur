//! Watches an Anderson Officiator through a webcam on this computer. A thread
//! owns the camera, runs the lamp detector on every frame, and reports changes
//! to the game; the camera window shares its state through a mutex.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use nokhwa::pixel_format::RgbFormat;
use nokhwa::utils::{
    ApiBackend, CameraFormat, FrameFormat, RequestedFormat, RequestedFormatType, Resolution,
};
use nokhwa::Camera;
use serde_json::json;

use crate::find::Finder;
use crate::lamps::{self, Detector, Frame, Markers, Phase};
use crate::sound::{Heard, Tone};
use crate::AppEvent;

const FORMATS: [FrameFormat; 3] = [FrameFormat::MJPEG, FrameFormat::NV12, FrameFormat::YUYV];
const RETRY: Duration = Duration::from_secs(2);
/// Consecutive unreadable frames before the camera is considered gone.
const MAX_BAD_FRAMES: u32 = 10;

/// Remembered between runs, so a camera on a fixed stand is set up only once.
#[derive(Clone)]
pub struct Settings {
    pub camera: Option<String>,
    pub microphone: Option<String>,
    pub tones: Vec<Tone>,
    /// As fractions of the camera's own picture, whichever way up it's shown.
    pub markers: Markers,
    pub threshold: f32,
    /// Find the lamps in the picture, rather than have the markers placed.
    pub auto: bool,
    /// Clockwise quarter turns to show the picture with. Phones in particular
    /// send it sideways when they're held upright.
    pub turn: u8,
    /// Choose the turn so that the box looks the right way up.
    pub upright: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            camera: None,
            microphone: None,
            tones: Vec::new(),
            markers: [[0.4, 0.3], [0.4, 0.7], [0.6, 0.3], [0.6, 0.7]],
            threshold: lamps::DEFAULT_THRESHOLD,
            auto: true,
            turn: 0,
            upright: true,
        }
    }
}

impl Settings {
    fn path() -> Option<PathBuf> {
        crate::config_dir().map(|dir| dir.join("camera.json"))
    }

    pub fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    fn parse(text: &str) -> Option<Self> {
        let v: serde_json::Value = serde_json::from_str(text).ok()?;
        let mut markers = Markers::default();
        for (i, marker) in markers.iter_mut().enumerate() {
            for (k, value) in marker.iter_mut().enumerate() {
                *value = (v["markers"][i][k].as_f64()? as f32).clamp(0.0, 1.0);
            }
        }
        Some(Settings {
            camera: v["camera"].as_str().map(str::to_owned),
            microphone: v["microphone"].as_str().map(str::to_owned),
            tones: v["tones"]
                .as_array()
                .map(|t| t.iter().filter_map(Tone::parse).collect())
                .unwrap_or_default(),
            markers,
            threshold: (v["threshold"].as_f64()? as f32).clamp(15.0, 120.0),
            auto: v["auto"].as_bool().unwrap_or(true),
            turn: (v["turn"].as_u64().unwrap_or(0) % 4) as u8,
            upright: v["upright"].as_bool().unwrap_or(true),
        })
    }

    fn to_json(&self) -> String {
        json!({
            "camera": self.camera,
            "microphone": self.microphone,
            "tones": self.tones.iter().map(|t| &t.0).collect::<Vec<_>>(),
            "markers": self.markers,
            "threshold": self.threshold,
            "auto": self.auto,
            "turn": self.turn,
            "upright": self.upright,
        })
        .to_string()
    }

    /// Turns the picture a quarter clockwise. Markers already on their lamps
    /// stay on them; ones nobody has placed yet stay where they are on screen.
    pub fn turn_picture(&mut self) {
        let start = |turn: u8| Settings::default().markers.map(|m| lamps::turn_point(m, 4 - turn));
        let next = (self.turn + 1) % 4;
        let unplaced = start(self.turn);
        if self.markers.iter().flatten().zip(unplaced.iter().flatten()).all(|(a, b)| (a - b).abs() < 1e-3) {
            self.markers = start(next);
        }
        self.turn = next;
    }

    /// If this fails, the markers just need placing again next time.
    pub fn save(&self) {
        if let Some(path) = Self::path() {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, self.to_json());
        }
    }
}

/// State shared between the camera thread and the window.
pub struct Shared {
    /// The latest frame, numbered so the window can tell when it's new.
    pub frame: Option<(u64, Arc<Frame>)>,
    pub markers: Markers,
    pub threshold: f32,
    /// Whether to find the lamps by themselves, and whether that's working.
    pub auto: bool,
    pub found: bool,
    /// Whether the markers can be relied on: placed by hand, or found at least
    /// once since the camera opened.
    pub placed: bool,
    pub phase: Phase,
    pub error: Option<String>,
    /// The buzz tone, when a microphone is listening for it.
    pub sound: Option<Arc<Mutex<Heard>>>,
    /// A buzz was heard a moment ago but no lamp was seen.
    pub unseen_buzz: bool,
    command: Option<Command>,
}

#[derive(Clone, Copy)]
enum Command {
    Start,
    Stop,
}

/// A running camera. Dropping it stops the thread.
pub struct Watcher {
    pub name: String,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
}

impl Watcher {
    /// Opens a camera. With `watch`, starts looking for lamps straight away
    /// instead of waiting for the markers to be placed.
    pub fn open(source: Source, settings: &Settings, watch: bool, tx: Sender<AppEvent>) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            frame: None,
            markers: settings.markers,
            threshold: settings.threshold,
            auto: settings.auto,
            found: false,
            placed: !settings.auto,
            phase: Phase::Off,
            error: None,
            sound: None,
            unseen_buzz: false,
            command: watch.then_some(Command::Start),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let name = source.name();
        thread::spawn({
            let (shared, stop) = (Arc::clone(&shared), Arc::clone(&stop));
            move || camera_thread(source, &shared, &stop, &tx)
        });
        Watcher { name, shared, stop }
    }

    pub fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Shared {
    pub fn start_watching(&mut self) {
        self.command = Some(Command::Start);
        self.phase = Phase::Learning { lit: None };
    }

    pub fn stop_watching(&mut self) {
        self.command = Some(Command::Stop);
        self.phase = Phase::Off;
    }
}

/// Names of the cameras on this computer. Runs on a thread of its own because
/// the Windows camera API needs a different COM setup from the window's.
pub fn list() -> Result<Vec<String>, String> {
    thread::spawn(|| {
        request_permission();
        nokhwa::query(ApiBackend::Auto)
            .map(|found| found.iter().map(|c| c.human_name()).collect())
            .map_err(|e| format!("Can't list cameras: {e}"))
    })
    .join()
    .unwrap_or_else(|_| Err("Can't list cameras.".to_owned()))
}

/// macOS asks the user before a program may use the camera.
fn request_permission() {
    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = std::sync::mpsc::channel();
        nokhwa::nokhwa_initialize(move |granted| {
            let _ = tx.send(granted);
        });
        let _ = rx.recv_timeout(Duration::from_secs(60));
    }
}

/// Where frames come from.
pub enum Source {
    Webcam(String),
    /// JPEG files shown in turn, for trying things out without an Officiator.
    #[cfg(debug_assertions)]
    Images(Vec<PathBuf>),
}

type Grab = Box<dyn FnMut() -> Result<Frame, String>>;

impl Source {
    fn name(&self) -> String {
        match self {
            Source::Webcam(name) => name.clone(),
            #[cfg(debug_assertions)]
            Source::Images(_) => "Test images".to_owned(),
        }
    }

    fn open(&self) -> Result<Grab, String> {
        match self {
            Source::Webcam(name) => open_webcam(name),
            #[cfg(debug_assertions)]
            Source::Images(paths) => {
                let paths = paths.clone();
                let started = Instant::now();
                Ok(Box::new(move || {
                    thread::sleep(Duration::from_millis(33));
                    let turn = started.elapsed().as_secs() as usize / 3 % paths.len();
                    let data = std::fs::read(&paths[turn]).map_err(|e| e.to_string())?;
                    decode_jpeg(&data)
                }))
            }
        }
    }
}

fn open_webcam(name: &str) -> Result<Grab, String> {
    let failed = |e: nokhwa::NokhwaError| format!("Can't open {name}: {e}");
    let found = nokhwa::query(ApiBackend::Auto).map_err(failed)?;
    let info = found
        .iter()
        .find(|c| c.human_name() == name)
        .ok_or_else(|| format!("{name} isn't connected."))?;
    let any = RequestedFormat::with_formats(RequestedFormatType::None, &FORMATS);
    let mut camera = Camera::new(info.index().clone(), any).map_err(failed)?;
    let offered = camera.compatible_camera_formats().map_err(failed)?;
    if let Some(best) = best_format(&offered) {
        let exact = RequestedFormat::with_formats(RequestedFormatType::Exact(best), &FORMATS);
        camera.set_camera_requset(exact).map_err(failed)?;
    }
    camera.open_stream().map_err(failed)?;
    Ok(Box::new(move || {
        let buffer = camera.frame().map_err(|e| e.to_string())?;
        if buffer.source_frame_format() == FrameFormat::MJPEG {
            return decode_jpeg(buffer.buffer());
        }
        let size = buffer.resolution();
        let image = buffer.decode_image::<RgbFormat>().map_err(|e| e.to_string())?;
        Ok(Frame {
            width: size.width() as usize,
            height: size.height() as usize,
            rgb: image.into_raw(),
        })
    }))
}

/// Something close to 720p at 30 frames a second: sharp enough to separate the
/// lamps, and light enough to decode promptly.
fn best_format(offered: &[CameraFormat]) -> Option<CameraFormat> {
    let want = Resolution::new(1280, 720);
    offered
        .iter()
        .filter(|f| FORMATS.contains(&f.format()))
        .min_by_key(|f| {
            let fps = f.frame_rate();
            let size = f.resolution();
            (
                fps < 24, // too slow comes last, however good the picture
                size.width().abs_diff(want.width()) + size.height().abs_diff(want.height()),
                fps.abs_diff(30),
                FORMATS.iter().position(|&x| x == f.format()),
            )
        })
        .copied()
}

fn decode_jpeg(data: &[u8]) -> Result<Frame, String> {
    use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), options);
    let rgb = decoder.decode().map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions().ok_or("Unreadable picture")?;
    if rgb.len() != width * height * 3 {
        return Err("Unreadable picture".to_owned());
    }
    Ok(Frame { width, height, rgb })
}

fn camera_thread(source: Source, shared: &Mutex<Shared>, stop: &AtomicBool, tx: &Sender<AppEvent>) {
    request_permission();
    while !stop.load(Ordering::Relaxed) {
        let result = source.open().and_then(|grab| {
            let conn = lamps::next_conn();
            let result = run(grab, conn, source.name(), shared, stop, tx);
            let _ = tx.send(AppEvent::LampsDown { conn });
            result
        });
        let Err(error) = result else {
            return;
        };
        {
            let mut shared = shared.lock().unwrap();
            shared.error = Some(error);
            shared.frame = None;
            // Pick up where we left off once the camera is back.
            if shared.phase != Phase::Off {
                shared.start_watching();
            }
        }
        let retry = Instant::now() + RETRY;
        while Instant::now() < retry && !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Whether this is a frame to look for the lamps in. That's often while setting
/// up, and now and then while watching, in case the box or camera is moved. A
/// lit lamp is never interrupted.
fn search_now(phase: Phase, number: u64) -> bool {
    let every = match phase {
        Phase::Off | Phase::Learning { .. } => 4,
        Phase::Watching { lit: None, blocked: true } => 10,
        Phase::Watching { lit: None, .. } => 30,
        Phase::Watching { .. } => return false,
    };
    number % every == 0
}

/// Watches until told to stop (Ok) or the camera fails (Err).
fn run(
    mut grab: Grab,
    conn: u64,
    name: String,
    shared: &Mutex<Shared>,
    stop: &AtomicBool,
    tx: &Sender<AppEvent>,
) -> Result<(), String> {
    /// Never reused, so the game can tell a new change from a repeated one.
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let mut detector = Detector::new(lamps::DEFAULT_THRESHOLD);
    let mut reported = None;
    let mut bad = 0;
    let mut number = 0;
    let mut last_lit: Option<Instant> = None;
    let mut finder = Finder::default();
    while !stop.load(Ordering::Relaxed) {
        let frame = match grab() {
            Ok(frame) => Arc::new(frame),
            Err(_) if bad < MAX_BAD_FRAMES => {
                bad += 1;
                continue;
            }
            Err(e) => return Err(format!("Lost {name}: {e}")),
        };
        bad = 0;
        number += 1;
        if number == 1 {
            // Announced once a picture arrives, so a camera that opens but
            // can't deliver doesn't look connected.
            let name = name.clone();
            let _ = tx.send(AppEvent::LampsUp { conn, name });
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let _ = tx.send(AppEvent::LampLit { conn, lamp: None, id });
        }

        let now = Instant::now();
        let (auto, markers) = {
            let shared = shared.lock().unwrap();
            (shared.auto, shared.markers)
        };
        let search = (auto && search_now(detector.phase(), number))
            .then(|| finder.search(&frame, &markers));
        let (markers, sound, placed) = {
            let mut shared = shared.lock().unwrap();
            match shared.command.take() {
                Some(Command::Start) => detector.start(),
                Some(Command::Stop) => detector.stop(),
                None => {}
            }
            // Unless someone took over placing them during the search.
            if let Some((found, moved)) = search.filter(|_| shared.auto) {
                shared.found = found;
                shared.placed |= found;
                if let Some(moved) = moved {
                    shared.markers = moved;
                    if detector.phase() != Phase::Off {
                        detector.start(); // the dark lamps are somewhere new
                    }
                }
            }
            detector.threshold = shared.threshold;
            shared.placed |= !shared.auto;
            (shared.markers, shared.sound.clone(), shared.placed)
        };
        (detector.listening, detector.heard) = sound.map_or((false, None), |s| {
            let heard = s.lock().unwrap();
            (heard.working(), heard.last)
        });
        // Until the lamps are found, there's nothing sensible to look at.
        if placed {
            detector.update(&lamps::sample(&frame, &markers), now);
        }
        if detector.lit() != reported {
            reported = detector.lit();
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let _ = tx.send(AppEvent::LampLit { conn, lamp: reported, id });
        }

        if detector.lit().is_some() {
            last_lit = Some(now);
        }
        let unseen_buzz = detector.listening
            && detector.lit().is_none()
            && detector.heard.is_some_and(|heard| {
                let ago = now.saturating_duration_since(heard);
                let seen = last_lit.is_some_and(|lit| lit + Duration::from_millis(500) >= heard);
                !seen && (Duration::from_secs(1)..Duration::from_secs(8)).contains(&ago)
            });

        let mut shared = shared.lock().unwrap();
        shared.unseen_buzz = unseen_buzz;
        // A command given meanwhile has already set the phase it leads to.
        if shared.command.is_none() {
            shared.phase = detector.phase();
        }
        shared.error = None;
        shared.frame = Some((number, frame));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_saving() {
        let mut settings = Settings::default();
        settings.camera = Some("Logitech BRIO".to_owned());
        settings.microphone = Some("Microphone (Logitech BRIO)".to_owned());
        settings.tones = vec![Tone((0..123).map(|i| i as f32 / 8.0).collect())];
        settings.markers[2] = [0.75, 0.125];
        settings.threshold = 55.0;
        settings.turn = 3;
        settings.upright = false;
        settings.auto = false;
        let back = Settings::parse(&settings.to_json()).unwrap();
        assert_eq!(back.camera, settings.camera);
        assert_eq!(back.microphone, settings.microphone);
        assert_eq!(back.tones, settings.tones);
        assert_eq!(back.markers, settings.markers);
        assert_eq!(back.threshold, 55.0);
        assert!(back.turn == 3 && !back.upright && !back.auto);
        // Files from before these settings existed.
        let older = settings.to_json().replace("turn", "x").replace("upright", "y").replace("auto", "z");
        let back = Settings::parse(&older).unwrap();
        assert!(back.turn == 0 && back.upright && back.auto);
        assert!(Settings::parse("{\"camera\":\"x\"}").is_none());
    }

    #[test]
    fn turning_the_picture_leaves_placed_markers_on_their_lamps() {
        let mut settings = Settings::default();
        let start = settings.markers;
        for turn in [1, 2, 3, 0] {
            settings.turn_picture();
            assert_eq!(settings.turn, turn);
            for (marker, start) in settings.markers.iter().zip(start) {
                let shown = lamps::turn_point(*marker, turn);
                assert!((shown[0] - start[0]).abs() < 1e-3 && (shown[1] - start[1]).abs() < 1e-3);
            }
        }
        settings.markers[0] = [0.7, 0.9];
        let placed = settings.markers;
        settings.turn_picture();
        assert_eq!(settings.markers, placed);
    }

    #[test]
    fn nothing_is_judged_until_the_lamps_are_found() {
        // A picture without a box, whose brightness differs from side to side.
        let (width, height) = (320, 180);
        let rgb = (0..width * height * 3).map(|i| if i / 3 % width < 130 { 250 } else { 20 }).collect();
        let frame = Arc::new(Frame { width, height, rgb });
        let run_for = |auto| {
            let settings = Settings { auto, ..Settings::default() };
            let shared = Mutex::new(Shared {
                frame: None,
                markers: [[0.4, 0.1], [0.6, 0.9], [0.4, 0.2], [0.3, 0.9]],
                threshold: settings.threshold,
                auto,
                found: false,
                placed: !auto,
                phase: Phase::Off,
                error: None,
                sound: None,
                unseen_buzz: false,
                command: Some(Command::Start),
            });
            let mut left = 30;
            let frame = Arc::clone(&frame);
            let grab: Grab = Box::new(move || {
                left -= 1;
                if left < 0 {
                    return Err("over".to_owned());
                }
                Ok(Frame { width, height, rgb: frame.rgb.clone() })
            });
            let (tx, _rx) = std::sync::mpsc::channel();
            let _ = run(grab, 1, "Test".to_owned(), &shared, &AtomicBool::new(false), &tx);
            let phase = shared.lock().unwrap().phase;
            phase
        };
        assert_eq!(run_for(true), Phase::Learning { lit: None });
        assert_ne!(run_for(false), Phase::Learning { lit: None });
    }

    #[test]
    fn a_lit_lamp_is_never_interrupted_by_a_search() {
        let searches = |phase| (1..=60).filter(|&n| search_now(phase, n)).count();
        assert_eq!(searches(Phase::Off), 15);
        assert_eq!(searches(Phase::Watching { lit: None, blocked: false }), 2);
        assert_eq!(searches(Phase::Watching { lit: Some(3), blocked: true }), 0);
    }

    #[test]
    fn picks_a_prompt_720p_format() {
        let f = |w, h, format, fps| CameraFormat::new(Resolution::new(w, h), format, fps);
        let offered = [
            f(3840, 2160, FrameFormat::MJPEG, 30),
            f(1280, 720, FrameFormat::YUYV, 10),
            f(1280, 720, FrameFormat::MJPEG, 60),
            f(1280, 720, FrameFormat::MJPEG, 30),
            f(640, 480, FrameFormat::YUYV, 30),
        ];
        assert_eq!(best_format(&offered), Some(offered[3]));
        assert_eq!(best_format(&offered[..2]), Some(offered[0]));
        assert_eq!(best_format(&[f(1280, 720, FrameFormat::GRAY, 30)]), None);
    }
}
