// Release builds are GUI-subsystem apps so launching the window never flashes a
// console. --cli reattaches to the launching terminal (see run_cli).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Buzzur — lockout buzzer system for PlayStation Buzz! USB controllers
//! and DragonRise arcade-button USB encoders.
//!
//! Three modes (cycle with M):
//!  - LOCKOUT (classic quizbowl): first buzzer wins, lamp lights, chime
//!    plays, everyone else is locked out until the moderator resets. Any
//!    button on a handset rings in, not just the big red one.
//!  - QUEUE: every buzz is queued in arrival order. The player at the front
//!    is "up" and is the only lit lamp; reset advances to the next player and
//!    C empties the queue outright. A player can withdraw by pressing any
//!    colored button on their own handset.
//!  - CHECK: no lockout. Each press plays the unit's chime and speaks the
//!    button's player number aloud, so you can confirm the mapping on
//!    controllers (like arcade buttons) whose lights can't be driven.
//!
//! An Anderson Officiator can take part too: a webcam watches its lamps (see
//! `camera` and `lamps`), or a phone does and reports over the network (`phone`).
//!
//! Each Buzz unit gets its own two-note chime so multi-unit rooms can hear
//! which bank of players rang in. Units hot-plug: plug in (or replug) at any
//! time and they are picked up within a couple of seconds.
//!
//! A QBJ roster (the format MODAQ and the other quizbowl tools use) can be
//! loaded from the Roster window, and each buzzer assigned a team and a player.
//! Seated buzzers are then announced by name instead of by number.

mod camera;
mod find;
mod klaxon;
mod lamps;
mod phone;
mod roster;
mod sound;

use std::collections::HashSet;
use std::f32::consts::PI;
use std::ffi::CString;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use camera::Watcher;
use lamps::Phase;
use phone::PhoneLink;
use roster::{Roster, Team};
use sound::{Learning, Listener};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use eframe::egui::{self, Color32, RichText};
use hidapi::{HidApi, HidDevice};
use klaxon::Press;
use rodio::buffer::SamplesBuffer;
use rodio::{OutputStream, OutputStreamHandle, Source};

const SONY_VID: u16 = 0x054c;
// 0x0002 = wired Buzz! set, 0x1000 = wireless receiver (Buzz! Jr. dongles)
const BUZZ_PIDS: [u16; 2] = [0x0002, 0x1000];
// DragonRise "Zero Delay" arcade button USB encoder
const ARCADE_VID: u16 = 0x0079;
const ARCADE_PID: u16 = 0x0006;

#[derive(Clone, Copy, PartialEq)]
enum UnitKind {
    Buzz,
    Arcade,
    /// An Anderson Officiator whose lamps are watched by a camera.
    Officiator,
}

/// How many distinct player numbers a unit reserves. A Buzz set is always 4
/// handsets; the DragonRise encoder reports up to 12 buttons, each of which
/// becomes its own player.
fn capacity(kind: UnitKind) -> usize {
    match kind {
        UnitKind::Buzz => 4,
        UnitKind::Arcade => 12,
        UnitKind::Officiator => lamps::LAMPS,
    }
}

/// How many of a unit's buzzers are seated together as one team. An Officiator
/// serves both teams, so its ten split in half.
fn team_size(kind: UnitKind) -> usize {
    match kind {
        UnitKind::Officiator => lamps::TEAM_SIZE,
        _ => capacity(kind),
    }
}

const SAMPLE_RATE: u32 = 44_100;
const PADS_PER_DEVICE: usize = 4;
const HOTPLUG_POLL: Duration = Duration::from_millis(1500);
const LED_TICK: Duration = Duration::from_millis(40);

enum AppEvent {
    /// `at` is when the button went down.
    Buzz { slot: usize, pad: usize, at: Instant },
    ColorPress { slot: usize, pad: usize, at: Instant },
    DeviceFound { dev: HidDevice, path: CString, kind: UnitKind },
    DeviceLost { slot: usize, path: CString },
    /// A camera started watching an Officiator. `conn` identifies this run of
    /// it, `name` the camera itself.
    LampsUp { conn: u64, name: String },
    /// The lamp now lit, if any. `id` is new for every change of lamp.
    LampLit { conn: u64, lamp: Option<usize>, id: u64 },
    LampsDown { conn: u64 },
    Reset,
    ClearAll,
    ToggleMode,
    ToggleAnnounce,
    Quit,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Lockout,
    Queue,
    Check,
}

/// One controller (Buzz set or arcade encoder). The reader thread owns the
/// HID handle; LED changes are sent to it over a channel and applied between
/// reads. A unit keeps its slot (and player numbers) if it is replugged.
struct BuzzUnit {
    led_tx: Sender<[bool; PADS_PER_DEVICE]>,
    alive: bool,
    kind: UnitKind,
    base: usize, // first player number on this unit, 0-indexed
    pads: usize, // how many player numbers it reserves
    lamps: Option<LampState>, // only for UnitKind::Officiator
}

/// Survives reconnects, so losing the camera neither renumbers players nor
/// repeats a buzz that already counted.
struct LampState {
    name: String,
    conn: u64,
    lamp: Option<usize>,
    last_id: Option<u64>,
}

/// One player number's roster assignment. `spoken` is the name to announce and
/// show — a first name where that's unambiguous, a full name where it isn't —
/// recomputed across all seats by `refresh_seats` whenever assignments change.
#[derive(Clone, Default)]
struct Seat {
    team: Option<usize>,
    player: Option<usize>,
    spoken: Option<String>,
}

struct Game {
    units: Vec<BuzzUnit>,
    last_leds: Vec<[bool; PADS_PER_DEVICE]>,
    chimes: Vec<Vec<f32>>, // per slot, so each unit has its own voice
    blip: Vec<f32>,
    audio: Option<(OutputStream, OutputStreamHandle)>,
    mode: Mode,
    announce: bool, // speak the buzzed-in player aloud
    locked: Option<(usize, usize)>,
    queue: Vec<(usize, usize)>,
    last_check: Option<(usize, usize)>, // last button pressed in check mode
    roster: Option<Roster>,
    seats: Vec<Seat>, // indexed by player number - 1
    /// Team names from --teams, applied to units in the order they connect.
    pending_teams: Vec<String>,
    /// Presses not yet passed on to Klaxon, by player number.
    presses: Vec<(usize, Press)>,
    /// The teams last heard to be in the Klaxon room's MODAQ game.
    modaq_game: Option<Vec<Team>>,
    /// That game's teams still have to be seated.
    seat_game: bool,
    event_tx: Sender<AppEvent>,
    open_paths: Arc<Mutex<HashSet<CString>>>,
}

fn main() -> eframe::Result<()> {
    let selftest = std::env::args().any(|a| a == "--selftest");
    let cli = std::env::args().any(|a| a == "--cli");
    let start_in_queue = std::env::args().any(|a| a == "--queue");
    let roster_path = arg_value("--roster");
    let pending_teams: Vec<String> = arg_value("--teams")
        .map(|s| s.split(',').map(|t| t.trim().to_owned()).collect())
        .unwrap_or_default();

    let api = match HidApi::new() {
        Ok(api) => api,
        Err(e) => {
            eprintln!("Failed to initialize HID: {e}");
            std::process::exit(1);
        }
    };

    let (event_tx, event_rx) = mpsc::channel::<AppEvent>();
    let open_paths: Arc<Mutex<HashSet<CString>>> = Arc::new(Mutex::new(HashSet::new()));

    thread::spawn({
        let tx = event_tx.clone();
        let paths = Arc::clone(&open_paths);
        move || hotplug_thread(api, tx, paths)
    });

    let mut game = Game::new(event_tx.clone(), Arc::clone(&open_paths));
    if start_in_queue {
        game.mode = Mode::Queue;
    }
    game.pending_teams = pending_teams;
    let mut roster_error = None;
    if let Some(path) = &roster_path {
        // Reported rather than fatal: the buzzer still works by number.
        if let Err(e) = game.load_roster(Path::new(path)) {
            eprintln!("{e}");
            roster_error = Some(e);
        }
    }

    if selftest {
        run_selftest(&event_rx, &mut game);
        return Ok(());
    }

    let camera_settings = camera::Settings::load();
    let watcher = startup_source(&camera_settings)
        .map(|source| Watcher::open(source, &camera_settings, true, event_tx.clone()));
    let listener = match (&watcher, &camera_settings.microphone) {
        (Some(watcher), Some(name)) => {
            let listener = Listener::open(name.clone(), camera_settings.tones.clone());
            watcher.lock().sound = Some(Arc::clone(&listener.heard));
            Some(listener)
        }
        _ => None,
    };

    // Off unless asked for: listening makes Windows show a firewall prompt.
    let phone_link = std::env::args()
        .any(|a| a == "--phone")
        .then(|| phone::start(event_tx.clone()));

    let mut klaxon_saved = klaxon::Saved::load();
    let mut klaxon_error = None;
    let klaxon_link = arg_value("--klaxon").and_then(|room| match klaxon::Room::parse(&room) {
        Ok(room) => Some(klaxon::Link::open(room, &mut klaxon_saved)),
        Err(e) => {
            eprintln!("--klaxon: {e}");
            klaxon_error = Some(e);
            None
        }
    });

    // Reset/next and clear-queue also work when Buzzur doesn't have focus.
    let global_keys = register_global_keys(event_tx.clone());

    if cli {
        run_cli(event_rx, event_tx, game, global_keys, phone_link, watcher, listener, klaxon_link, klaxon_saved.seat_game);
        return Ok(());
    }

    // Small always-on-top window so it can share the screen with the packet.
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([300.0, 440.0])
            .with_min_inner_size([240.0, 320.0])
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/buzzur.png"))
                    .expect("the built-in icon is a valid PNG"),
            )
            .with_always_on_top(),
        ..Default::default()
    };
    eframe::run_native(
        "Buzzur",
        options,
        Box::new(|_cc| {
            Ok(Box::new(GuiApp {
                game,
                event_rx,
                stay_on_top: true,
                show_about: false,
                show_roster: false,
                wants_roster_file: false,
                roster_error,
                global_keys,
                show_phone: phone_link.is_some(),
                phone_link,
                show_camera: cfg!(debug_assertions) && arg_value("--camera-images").is_some(),
                cameras: None,
                watcher,
                microphones: Vec::new(),
                listener,
                camera_settings,
                camera_view: None,
                dragging: None,
                show_klaxon: klaxon_link.is_some() || klaxon_error.is_some(),
                klaxon_text: klaxon_saved.room.clone(),
                klaxon_saved,
                klaxon_error,
                klaxon_link,
            }))
        }),
    )
}

/// The camera to open at startup: with --camera, the one last used.
fn startup_source(settings: &camera::Settings) -> Option<camera::Source> {
    #[cfg(debug_assertions)]
    if let Some(files) = arg_value("--camera-images") {
        return Some(camera::Source::Images(files.split(',').map(PathBuf::from).collect()));
    }
    if !std::env::args().any(|a| a == "--camera") {
        return None;
    }
    if settings.camera.is_none() {
        eprintln!("--camera: no camera has been set up yet; use Camera in the window first.");
    }
    settings.camera.clone().map(camera::Source::Webcam)
}

/// What's being dragged over the camera picture.
#[derive(Clone, Copy)]
enum Drag {
    /// One of the four end markers.
    Marker(usize),
    /// All ten lamps together, from where they and the mouse started.
    All(lamps::Markers, egui::Pos2),
}

/// The reverse: the point of the camera's picture at a place on screen.
fn from_screen(picture: egui::Rect, turn: u8, at: egui::Pos2) -> [f32; 2] {
    let at = (at - picture.min) / picture.size();
    lamps::turn_point([at.x, at.y], 4 - turn)
}

/// Where a point of the camera's picture appears, given where the picture is
/// and its clockwise quarter turns.
fn to_screen(picture: egui::Rect, turn: u8, at: [f32; 2]) -> egui::Pos2 {
    let [x, y] = lamps::turn_point(at, turn);
    picture.min + egui::vec2(x, y) * picture.size()
}

/// Moves the markers with the mouse: an end marker when the drag starts on
/// one, or all of them when it starts elsewhere among the lamps. Returns
/// whether anything moved.
fn drag_targets(
    response: &egui::Response,
    turn: u8,
    markers: &mut lamps::Markers,
    dragging: &mut Option<Drag>,
) -> bool {
    let picture = response.rect;
    if response.drag_started() {
        let origin = response.ctx.input(|i| i.pointer.press_origin());
        let from = origin.unwrap_or(picture.min);
        let lamps = lamps::lamp_positions(markers).map(|at| to_screen(picture, turn, at));
        let reach = (lamps[0].distance(lamps[1]) * 0.7).clamp(20.0, 40.0);
        *dragging = (0..4)
            .map(|i| (i, to_screen(picture, turn, markers[i]).distance(from)))
            .filter(|&(_, distance)| distance < reach)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| Drag::Marker(i))
            .or_else(|| {
                let all = egui::Rect::from_points(&lamps).expand(reach);
                all.contains(from).then_some(Drag::All(*markers, from))
            });
    }
    let moved = match (*dragging, response.interact_pointer_pos()) {
        (Some(Drag::Marker(i)), Some(at)) => {
            markers[i] = from_screen(picture, turn, at).map(|v| v.clamp(0.0, 1.0));
            true
        }
        (Some(Drag::All(start, from)), Some(at)) => {
            let [x0, y0] = from_screen(picture, turn, from);
            let [x1, y1] = from_screen(picture, turn, at);
            *markers = lamps::shifted(&start, [x1 - x0, y1 - y0]);
            true
        }
        _ => false,
    };
    if response.drag_stopped() {
        *dragging = None;
    }
    moved
}

/// What the camera is up to, in words.
fn camera_status(shared: &camera::Shared) -> String {
    if let Some(error) = &shared.error {
        return error.clone();
    }
    if shared.frame.is_none() {
        return "Starting the camera…".to_owned();
    }
    match shared.phase {
        Phase::Off if shared.auto && shared.found => {
            "Found the lamps. Reset the Officiator, then start watching.".to_owned()
        }
        Phase::Off if shared.auto => {
            "Looking for the lamps… Get all ten in view, or drag the circles onto them.".to_owned()
        }
        Phase::Off => "Drag the labelled circles onto their lamps, then start watching.".to_owned(),
        Phase::Learning { .. } if !shared.placed => {
            "Looking for the lamps… Get all ten in view.".to_owned()
        }
        Phase::Learning { lit: Some(lamp) } => {
            format!("{} looks lit. Reset the Officiator to begin.", lamps::lamp_name(lamp))
        }
        Phase::Learning { lit: None } => "Learning how the dark lamps look…".to_owned(),
        Phase::Watching { .. } if shared.unseen_buzz => {
            "Heard a buzz but saw no lamp. Check the picture.".to_owned()
        }
        Phase::Watching { blocked: true, .. } => {
            "Something is in the way, or the camera moved.".to_owned()
        }
        Phase::Watching { lit: Some(lamp), .. } => format!("{} is lit.", lamps::lamp_name(lamp)),
        Phase::Watching { lit: None, .. } => "Watching: all lamps dark.".to_owned(),
    }
}

/// What the microphone is up to, in words.
fn sound_status(heard: &sound::Heard) -> String {
    if let Some(error) = &heard.error {
        return error.clone();
    }
    if !heard.receiving {
        return "Starting the microphone…".to_owned();
    }
    match &heard.learning {
        Learning::Quiet => return "Keep quiet for a second…".to_owned(),
        Learning::Buzz => return "Now buzz once for each team…".to_owned(),
        Learning::Done(Err(e)) => return e.clone(),
        _ => {}
    }
    if heard.tones.is_empty() {
        return "Not used until it learns the buzz.".to_owned();
    }
    if heard.last.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
        return "Buzz!".to_owned();
    }
    let pitches: Vec<String> = heard.tones.iter().map(|t| format!("{:.0} Hz", t.pitch())).collect();
    format!("Knows the buzz ({}).", pitches.join(", "))
}

/// Where settings are kept between runs.
fn config_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        Some(PathBuf::from(std::env::var_os("APPDATA")?).join("Buzzur"))
    } else {
        Some(PathBuf::from(std::env::var_os("HOME")?).join(".config/buzzur"))
    }
}

/// Value of a `--flag value` (or `--flag=value`) command line option.
fn arg_value(flag: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == flag {
            return args.next();
        }
        if let Some(value) = arg.strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
            return Some(value.to_owned());
        }
    }
    None
}

fn run_cli(
    event_rx: Receiver<AppEvent>,
    event_tx: Sender<AppEvent>,
    mut game: Game,
    global_keys: GlobalKeys,
    phone_link: Option<Result<PhoneLink, String>>,
    watcher: Option<Watcher>,
    listener: Option<Listener>,
    mut klaxon_link: Option<klaxon::Link>,
    seat_game: bool,
) {
    // The release build is a Windows GUI-subsystem app, so --cli has no console
    // of its own; reattach to the terminal that launched it.
    #[cfg(windows)]
    unsafe {
        extern "system" {
            fn AttachConsole(pid: u32) -> i32;
        }
        AttachConsole(0xFFFF_FFFF); // ATTACH_PARENT_PROCESS
    }
    // Raw mode so the moderator's keys register instantly, without Enter.
    let _raw = RawGuard::new();
    thread::spawn({
        let tx = event_tx.clone();
        move || key_thread(tx)
    });

    say("");
    say("=== BUZZUR — quizbowl buzzer ===");
    say("Buzzer to ring in. Moderator: SPACE/ENTER = reset/next, C = clear all, M = mode,");
    say("A = announce, Q = quit.");
    say("M cycles modes: Lockout -> Queue -> Check. A toggles the spoken announcement.");
    say("Queue mode: buzzes line up, SPACE advances, C empties the queue; a colored");
    say("button withdraws you. Elsewhere every button on a handset rings in.");
    say("Check mode: each press speaks its player number aloud (no lockout).");
    say("Controllers (Buzz sets and arcade encoders) are detected automatically.");
    if game.roster.is_some() {
        say("Roster loaded — buzzers with a player seated are announced by name.");
    } else {
        say("--roster <file.qbj> --teams \"Team A,Team B\" announces players by name.");
    }
    if let Some(hk) = global_keys.reset {
        say(&format!(
            "{hk} resets/advances from any window, even when Buzzur isn't focused."
        ));
    }
    if let Some(hk) = global_keys.clear {
        say(&format!("{hk} clears the whole queue from any window."));
    }
    match &phone_link {
        Some(Ok(link)) => {
            say(&format!("Phone pairing code: {}", link.code));
            if let Some(ip) = link.address {
                say(&format!("(If the phone can't find this computer, enter {ip}.)"));
            }
        }
        Some(Err(e)) => say(e),
        None => {}
    }
    match &watcher {
        Some(w) => say(&format!("Watching an Officiator with {}.", w.name)),
        None => say("--camera watches an Officiator with the camera set up in the window."),
    }
    say("");
    say(&format!("Mode: {}", game.mode_name()));
    say("READY — waiting for a buzz...");

    let mut last_status = String::new();
    let mut last_sound = String::new();
    let mut last_klaxon = String::new();
    loop {
        if let Some(watcher) = &watcher {
            let shared = watcher.lock();
            let status = camera_status(&shared);
            if status != last_status {
                say(&format!("Camera: {status}"));
                last_status = status;
            }
        }
        if let Some(listener) = &listener {
            let status = sound_status(&listener.lock());
            if status != last_sound {
                say(&format!("Sound: {status}"));
                last_sound = status;
            }
        }
        match event_rx.recv_timeout(LED_TICK) {
            Ok(AppEvent::Quit) => break,
            Ok(ev) => game.handle(ev),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        game.sync_klaxon(klaxon_link.as_mut(), seat_game);
        if let Some(link) = &klaxon_link {
            let ready = link.lines().iter().filter(|l| l.ready).count();
            let mut status = format!("{} Buzzers ready: {ready}.", link.status().0);
            for line in link.lines().iter().filter(|l| l.problem) {
                status += &format!("\r\n    {}: {}", line.name, line.text);
            }
            if let Some(name) = link.first() {
                status += &format!(" {name} is first.");
            }
            if status != last_klaxon {
                say(&format!("Klaxon: {status}"));
                last_klaxon = status;
            }
        }
        game.tick_leds();
    }
    game.shutdown();
}

impl Game {
    fn new(event_tx: Sender<AppEvent>, open_paths: Arc<Mutex<HashSet<CString>>>) -> Self {
        let audio = match OutputStream::try_default() {
            Ok(pair) => Some(pair),
            Err(e) => {
                eprintln!("Audio unavailable ({e}); continuing silently.");
                None
            }
        };
        Game {
            units: Vec::new(),
            last_leds: Vec::new(),
            chimes: Vec::new(),
            blip: make_blip(),
            audio,
            mode: Mode::Lockout,
            announce: false,
            locked: None,
            queue: Vec::new(),
            last_check: None,
            roster: None,
            seats: Vec::new(),
            pending_teams: Vec::new(),
            presses: Vec::new(),
            modaq_game: None,
            seat_game: false,
            event_tx,
            open_paths,
        }
    }

    fn mode_name(&self) -> &'static str {
        match self.mode {
            Mode::Lockout => "LOCKOUT (first buzz wins)",
            Mode::Queue => "QUEUE (buzzes line up; reset advances)",
            Mode::Check => "CHECK (press buttons to hear their number)",
        }
    }

    /// 1-indexed player number for a (unit slot, button index) pair.
    fn player_num(&self, slot: usize, pad: usize) -> usize {
        let base = self.units.get(slot).map_or(slot * PADS_PER_DEVICE, |u| u.base);
        base + pad + 1
    }

    // -- roster ------------------------------------------------------------

    /// Replaces the roster and drops every assignment: seat indices point into
    /// the old roster's teams and players, so they can't survive it.
    fn load_roster(&mut self, path: &Path) -> Result<(), String> {
        self.set_roster(Roster::load(path)?);
        Ok(())
    }

    fn set_roster(&mut self, roster: Roster) {
        self.roster = Some(roster);
        for seat in &mut self.seats {
            *seat = Seat::default();
        }
        let roster = self.roster.as_ref().expect("just set");
        say(&format!(
            "Roster loaded: {} ({} teams).",
            roster.name.as_deref().unwrap_or("unnamed tournament"),
            roster.teams.len()
        ));
        // Units already connected can take their --teams assignment now.
        for slot in 0..self.units.len() {
            self.apply_pending_team(slot);
        }
    }

    fn ensure_seats(&mut self, count: usize) {
        if self.seats.len() < count {
            self.seats.resize(count, Seat::default());
        }
    }

    /// Seats a team on one unit's buzzers, filling them with that team's
    /// players in roster order and emptying any buzzers left over.
    fn seat_team(&mut self, base: usize, pads: usize, team: Option<usize>) {
        let roster_size = match (team, &self.roster) {
            (Some(t), Some(r)) => r.teams.get(t).map_or(0, |t| t.players.len()),
            _ => 0,
        };
        self.ensure_seats(base + pads);
        for pad in 0..pads {
            self.seats[base + pad] = Seat {
                team,
                player: (pad < roster_size).then_some(pad),
                spoken: None,
            };
        }
        self.refresh_seats();
    }

    /// Puts a player on one buzzer. If they were on another, whoever was here
    /// takes that one.
    fn seat_player(&mut self, i: usize, player: Option<usize>) {
        let Seat { team, player: before, .. } = self.seats[i];
        if player.is_some() {
            if let Some(other) = self.seats.iter().position(|s| s.team == team && s.player == player) {
                self.seats[other].player = before;
            }
        }
        self.seats[i].player = player;
        self.refresh_seats();
    }

    /// The runs of buzzers that take a team each: first buzzer, and how many.
    fn sides(&self) -> Vec<(usize, usize)> {
        let units = self.units.iter().filter(|u| u.alive);
        units
            .flat_map(|u| {
                let size = team_size(u.kind);
                (u.base..u.base + u.pads).step_by(size).map(move |first| (first, size))
            })
            .collect()
    }

    /// Exchanges the first two teams, for when they sat down the other way.
    fn swap_teams(&mut self) {
        if let [(a, size), (b, other), ..] = self.sides()[..] {
            self.ensure_seats(a.max(b) + size.max(other));
            for k in 0..size.min(other) {
                self.seats.swap(a + k, b + k);
            }
            self.refresh_seats();
        }
    }

    /// Keeps the players here the ones in the MODAQ game, so that MODAQ knows
    /// whose buzz it's given. New teams are seated in the game's order, unless
    /// both are already seated; after that only the moderator moves anyone.
    fn follow_game(&mut self, game: Option<Vec<Team>>, seat: bool) {
        if let Some(game) = game.filter(|game| self.modaq_game.as_ref() != Some(game)) {
            let names = |teams: &[Team]| {
                let mut names: Vec<String> = teams.iter().map(|t| t.name.clone()).collect();
                names.sort();
                names
            };
            if self.modaq_game.as_deref().map(names) != Some(names(&game)) {
                self.seat_game = true;
            }
            self.merge_teams(&game);
            self.modaq_game = Some(game);
        }
        let Some([one, two]) = self.modaq_game.as_deref().filter(|_| self.seat_game && seat) else {
            return;
        };
        let find = |name: &str| self.roster.as_ref()?.teams.iter().position(|t| t.name == name);
        // Players of theirs who aren't in this game come after the ones who are.
        let (playing_one, playing_two) = (one.players.len(), two.players.len());
        let (one, two) = (find(&one.name), find(&two.name));
        let sides = self.sides();
        // With one side, only the moderator knows which of them is here.
        let [(a, size_a), (b, size_b), ..] = sides[..] else {
            return;
        };
        let seated = |team| sides.iter().any(|&(first, _)| self.seats.get(first).is_some_and(|s| s.team == team));
        if !(seated(one) && seated(two)) {
            for &(first, size) in &sides {
                self.seat_team(first, size, None);
            }
            for (first, size, team, playing) in [(a, size_a, one, playing_one), (b, size_b, two, playing_two)] {
                self.seat_team(first, size, team);
                for seat in &mut self.seats[first..first + size] {
                    seat.player = seat.player.filter(|&p| p < playing);
                }
            }
            self.refresh_seats();
        }
        self.seat_game = false;
    }

    /// Takes teams into the roster under the names given, with their players
    /// first, leaving everybody on their buzzers.
    fn merge_teams(&mut self, teams: &[Team]) {
        let roster = self.roster.get_or_insert_with(|| Roster { name: None, teams: Vec::new() });
        for team in teams {
            let Some(t) = roster.teams.iter().position(|have| have.name == team.name) else {
                roster.teams.push(team.clone());
                continue;
            };
            let mut players = team.players.clone();
            let before = std::mem::take(&mut roster.teams[t].players);
            players.extend(before.iter().filter(|p| !team.players.contains(p)).cloned());
            for seat in self.seats.iter_mut().filter(|s| s.team == Some(t)) {
                seat.player = seat
                    .player
                    .and_then(|p| before.get(p))
                    .and_then(|name| players.iter().position(|p| p == name));
            }
            roster.teams[t].players = players;
        }
        self.refresh_seats();
    }

    /// Recomputes every seat's spoken name together, since whether a first
    /// name is enough depends on who else is seated.
    fn refresh_seats(&mut self) {
        let full: Vec<Option<String>> = self
            .seats
            .iter()
            .map(|s| match (s.team, s.player, &self.roster) {
                (Some(t), Some(p), Some(r)) => r.player(t, p).map(str::to_owned),
                _ => None,
            })
            .collect();
        for (seat, spoken) in self.seats.iter_mut().zip(roster::speech_names(&full)) {
            seat.spoken = spoken;
        }
    }

    /// The name to speak and show for a player number, if that buzzer has been
    /// assigned a player.
    fn player_name(&self, n: usize) -> Option<&str> {
        self.seats.get(n - 1)?.spoken.as_deref()
    }

    fn color(&self, n: usize) -> Color32 {
        match self.lamp(n) {
            Some(lamp) if lamp >= lamps::TEAM_SIZE => Color32::from_rgb(0x66, 0xd1, 0x4f),
            Some(_) => player_color(1),
            None => player_color(n),
        }
    }

    fn team_name(&self, n: usize) -> Option<&str> {
        let team = self.seats.get(n - 1)?.team?;
        Some(&self.roster.as_ref()?.teams.get(team)?.name)
    }

    /// Which Officiator lamp a player number belongs to, if it's on one.
    fn lamp(&self, n: usize) -> Option<usize> {
        self.units
            .iter()
            .find(|u| u.kind == UnitKind::Officiator && (u.base + 1..=u.base + u.pads).contains(&n))
            .map(|u| n - 1 - u.base)
    }

    /// Whether an Officiator still has a lamp lit, and so is locked.
    fn officiator_lit(&self) -> bool {
        self.units
            .iter()
            .any(|u| u.alive && u.lamps.as_ref().is_some_and(|l| l.lamp.is_some()))
    }

    /// What to call a buzzer nobody is assigned to: "Player 5", or the name
    /// printed on an Officiator, like "Green 5".
    fn buzzer_name(&self, n: usize) -> String {
        self.lamp(n)
            .map_or_else(|| format!("Player {n}"), lamps::lamp_name)
    }

    /// Who buzzed, for the emphatic lines and banners: their name, or
    /// "PLAYER 5" when that buzzer has nobody assigned.
    fn who_caps(&self, n: usize) -> String {
        self.player_name(n)
            .map_or_else(|| self.buzzer_name(n).to_uppercase(), str::to_owned)
    }

    /// Same, for running text.
    fn who(&self, n: usize) -> String {
        self.player_name(n)
            .map_or_else(|| self.buzzer_name(n), str::to_owned)
    }

    /// Seats the teams named for this unit's position in --teams, if any. An
    /// Officiator takes two names, one per side; other units take one.
    fn apply_pending_team(&mut self, slot: usize) {
        let Some(unit) = self.units.get(slot) else {
            return;
        };
        let (base, pads, size) = (unit.base, unit.pads, team_size(unit.kind));
        let first: usize = self.units[..slot]
            .iter()
            .map(|u| u.pads / team_size(u.kind))
            .sum();
        for side in 0..pads / size {
            let Some(name) = self.pending_teams.get(first + side).cloned() else {
                return;
            };
            match self.roster.as_ref().and_then(|r| r.find_team(&name)) {
                Some(team) => self.seat_team(base + side * size, size, Some(team)),
                None if !name.is_empty() => {
                    say(&format!("No team named \"{name}\" in the roster."))
                }
                None => {}
            }
        }
    }

    fn handle(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::DeviceFound { dev, path, kind } => self.on_found(dev, path, kind),
            AppEvent::DeviceLost { slot, path } => self.on_lost(slot, path),
            AppEvent::LampsUp { conn, name } => self.on_lamps_up(conn, name),
            AppEvent::LampLit { conn, lamp, id } => self.on_lamp_lit(conn, lamp, id),
            AppEvent::LampsDown { conn } => self.on_lamps_down(conn),
            AppEvent::Buzz { slot, pad, at } => {
                self.note_press(slot, pad, at);
                self.on_buzz(slot, pad);
            }
            AppEvent::ColorPress { slot, pad, at } => {
                if self.mode == Mode::Queue {
                    self.presses.push((self.player_num(slot, pad), Press::Withdraw));
                } else {
                    self.note_press(slot, pad, at);
                }
                self.on_color(slot, pad);
            }
            AppEvent::Reset => self.on_reset(),
            AppEvent::ClearAll => self.on_clear_all(),
            AppEvent::ToggleMode => self.on_toggle(),
            AppEvent::ToggleAnnounce => {
                self.announce = !self.announce;
                say(&format!(
                    "Announce player number: {}",
                    if self.announce { "ON" } else { "OFF" }
                ));
            }
            AppEvent::Quit => {}
        }
    }

    /// Speaks whoever buzzed in: their roster name, or the buzzer's number
    /// read number-first ("5 Player") so the digit is heard immediately. No-op
    /// when announcing is turned off.
    fn announce_num(&self, n: usize) {
        if !self.announce {
            return;
        }
        match self.player_name(n) {
            Some(name) => speak(name),
            None if self.lamp(n).is_some() => speak(&self.buzzer_name(n)),
            None => speak(&format!("{n} Player")),
        }
    }

    fn on_found(&mut self, dev: HidDevice, path: CString, kind: UnitKind) {
        let reuse = self.units.iter().position(|u| !u.alive && u.kind == kind);
        let slot = reuse.unwrap_or(self.units.len());
        let (led_tx, led_rx) = mpsc::channel();
        thread::spawn({
            let tx = self.event_tx.clone();
            move || device_thread(dev, slot, path, kind, tx, led_rx)
        });
        self.install_unit(reuse, kind, led_tx, None);
    }

    /// Adds a unit. `reuse` is the slot of a disconnected unit of the same kind
    /// to take over along with its player numbers, so a replug doesn't renumber
    /// anyone; otherwise it gets a fresh, non-overlapping number range.
    fn install_unit(
        &mut self,
        reuse: Option<usize>,
        kind: UnitKind,
        led_tx: Sender<[bool; PADS_PER_DEVICE]>,
        lamps: Option<LampState>,
    ) {
        let pads = capacity(kind);
        let slot = reuse.unwrap_or(self.units.len());
        let base = match reuse {
            Some(s) => self.units[s].base,
            None => self.units.iter().map(|u| u.base + u.pads).max().unwrap_or(0),
        };
        let unit = BuzzUnit {
            led_tx,
            alive: true,
            kind,
            base,
            pads,
            lamps,
        };
        if slot == self.units.len() {
            self.units.push(unit);
            self.last_leds.push([false; PADS_PER_DEVICE]);
            self.chimes.push(make_chime(slot));
        } else {
            self.units[slot] = unit;
            self.last_leds[slot] = [false; PADS_PER_DEVICE];
        }
        // A replugged unit keeps its slot, and so keeps its roster seats.
        self.ensure_seats(base + pads);
        if reuse.is_none() {
            self.apply_pending_team(slot);
        }
        let name = match kind {
            UnitKind::Buzz => "Buzz unit",
            UnitKind::Arcade => "Arcade encoder",
            UnitKind::Officiator => "Officiator",
        };
        say(&format!(
            "[+] {name} connected — players {}-{} ready.",
            base + 1,
            base + pads
        ));
    }

    // -- Officiator watched by a camera --------------------------------------

    fn lamps_slot(&self, conn: u64) -> Option<usize> {
        self.units
            .iter()
            .position(|u| u.lamps.as_ref().is_some_and(|p| p.conn == conn))
    }

    fn on_lamps_up(&mut self, conn: u64, name: String) {
        // A phone that dropped off Wi-Fi can be back before its old connection
        // has timed out, so match it by name first, whether or not it's alive.
        let same = self
            .units
            .iter()
            .position(|u| u.lamps.as_ref().is_some_and(|p| p.name == name));
        let mut state = LampState {
            name,
            conn,
            lamp: None,
            last_id: None,
        };
        if let Some(old) = same.and_then(|slot| self.units[slot].lamps.as_ref()) {
            state.lamp = old.lamp;
            state.last_id = old.last_id;
        }
        let reuse = same.or_else(|| {
            self.units
                .iter()
                .position(|u| !u.alive && u.kind == UnitKind::Officiator)
        });
        // Nothing can drive an Officiator's lamps, so nobody listens to these.
        let (led_tx, _) = mpsc::channel();
        self.install_unit(reuse, UnitKind::Officiator, led_tx, Some(state));
    }

    fn on_lamps_down(&mut self, conn: u64) {
        // No match means the phone already reconnected, or never paired.
        let Some(slot) = self.lamps_slot(conn) else {
            return;
        };
        let unit = &mut self.units[slot];
        unit.alive = false;
        say(&format!(
            "[-] Officiator camera disconnected (players {}-{}).",
            unit.base + 1,
            unit.base + unit.pads
        ));
    }

    fn on_lamp_lit(&mut self, conn: u64, lamp: Option<usize>, id: u64) {
        let Some(slot) = self.lamps_slot(conn) else {
            return;
        };
        let Some(state) = self.units[slot].lamps.as_mut() else {
            return;
        };
        if state.last_id.replace(id) == Some(id) {
            return; // repeated after a reconnect
        }
        let before = std::mem::replace(&mut state.lamp, lamp);
        if let Some(pad) = before {
            self.on_lamp_out(slot, pad);
        }
        if let Some(pad) = lamp {
            self.note_press(slot, pad, Instant::now());
            self.on_buzz(slot, pad);
        }
    }

    /// The moderator reset the Officiator, which finishes that player's turn
    /// here too. Buzzes from other units are left alone.
    fn on_lamp_out(&mut self, slot: usize, pad: usize) {
        match self.mode {
            Mode::Lockout if self.locked == Some((slot, pad)) => self.on_reset(),
            Mode::Queue => {
                let Some(pos) = self.queue.iter().position(|&e| e == (slot, pad)) else {
                    return;
                };
                self.queue.remove(pos);
                if pos == 0 {
                    self.announce_front();
                }
            }
            _ => {}
        }
    }

    fn on_lost(&mut self, slot: usize, path: CString) {
        let (lo, hi) = self
            .units
            .get(slot)
            .map_or((0, 0), |u| (u.base + 1, u.base + u.pads));
        if let Some(u) = self.units.get_mut(slot) {
            u.alive = false;
        }
        self.open_paths.lock().unwrap().remove(&path);
        say(&format!(
            "[-] Controller disconnected (players {lo}-{hi}). Replug to restore them."
        ));
    }

    /// Every press is passed on to Klaxon, locked out here or not: there it's
    /// the room that decides who was first.
    fn note_press(&mut self, slot: usize, pad: usize, at: Instant) {
        let press = if self.mode == Mode::Check { Press::Check } else { Press::Buzz(at) };
        self.presses.push((self.player_num(slot, pad), press));
    }

    /// The buzzers that are connected and who is on them, for Klaxon.
    fn klaxon_buzzers(&self) -> Vec<klaxon::Buzzer> {
        let numbers = self.units.iter().filter(|u| u.alive).flat_map(|u| u.base + 1..=u.base + u.pads);
        numbers
            .map(|number| {
                let seated = self.seats.get(number - 1).and_then(|seat| {
                    let team = self.roster.as_ref()?.teams.get(seat.team?)?;
                    Some((team.players.get(seat.player?)?.clone(), team.name.clone()))
                });
                let (name, team) = match seated {
                    Some((name, team)) => (name, Some(team)),
                    None if self.lamp(number).is_some() => (self.buzzer_name(number), None),
                    None => (format!("Buzzer {number}"), None),
                };
                klaxon::Buzzer { number, name, team }
            })
            .collect()
    }

    /// Passes presses on to the Klaxon room, if there is one, and clears the
    /// board here when it's cleared there.
    fn sync_klaxon(&mut self, link: Option<&mut klaxon::Link>, seat_game: bool) {
        let presses = std::mem::take(&mut self.presses);
        let Some(link) = link else {
            self.modaq_game = None;
            self.seat_game = false;
            return;
        };
        let cleared = link.sync(self.klaxon_buzzers());
        if cleared && self.mode != Mode::Check {
            self.on_clear_all();
        }
        for (number, press) in presses {
            link.press(number, press);
        }
        // With no roster loaded here, the room's own is the one to use.
        if self.roster.is_none() {
            if let Some((name, teams)) = link.roster() {
                self.set_roster(Roster { name: Some(name), teams });
            }
        }
        self.follow_game(link.game(), seat_game);
    }

    fn on_buzz(&mut self, slot: usize, pad: usize) {
        match self.mode {
            Mode::Lockout => {
                if self.locked.is_some() {
                    return; // locked out
                }
                self.locked = Some((slot, pad));
                let n = self.player_num(slot, pad);
                self.play_chime(slot);
                self.announce_num(n);
                say(&format!(
                    ">>> {} buzzed in! <<<   (others locked out — SPACE to reset)",
                    self.who_caps(n)
                ));
            }
            Mode::Queue => {
                if self.queue.contains(&(slot, pad)) {
                    return; // already in line
                }
                self.queue.push((slot, pad));
                let n = self.player_num(slot, pad);
                if self.queue.len() == 1 {
                    self.play_chime(slot);
                    self.announce_num(n);
                    say(&format!(
                        ">>> {} is up! <<<   (SPACE = next)",
                        self.who_caps(n)
                    ));
                } else {
                    self.play_blip();
                    say(&format!(
                        "    {} queued at #{}.",
                        self.who(n),
                        self.queue.len() - 1
                    ));
                }
            }
            Mode::Check => {
                // No lockout: every press announces its number so the
                // moderator can map physical buttons to player numbers.
                let n = self.player_num(slot, pad);
                self.last_check = Some((slot, pad));
                self.play_chime(slot);
                self.announce_num(n);
                say(&format!("    Buzzer check — {}", self.who_caps(n)));
            }
        }
    }

    /// Outside queue mode the colored buttons are extra buzzers, so a player
    /// can ring in with whichever button they have under their hand. In queue
    /// mode they keep their special job: withdrawing that handset's buzz.
    fn on_color(&mut self, slot: usize, pad: usize) {
        if self.mode != Mode::Queue {
            self.on_buzz(slot, pad);
            return;
        }
        let Some(pos) = self.queue.iter().position(|&e| e == (slot, pad)) else {
            return;
        };
        self.queue.remove(pos);
        let n = self.player_num(slot, pad);
        say(&format!("    {} withdrew their buzz.", self.who(n)));
        if pos == 0 {
            self.announce_front();
        }
    }

    fn on_reset(&mut self) {
        match self.mode {
            Mode::Lockout => {
                if self.locked.take().is_none() {
                    return;
                }
                say("READY — waiting for a buzz...");
            }
            Mode::Queue => {
                if self.queue.is_empty() {
                    return;
                }
                self.queue.remove(0);
                self.announce_front();
            }
            Mode::Check => {
                self.last_check = None;
            }
        }
    }

    /// Wipes the board in one go: the whole queue, not just the player who is
    /// up. Outside queue mode there is only ever one buzz to clear, so this
    /// behaves like a reset.
    fn on_clear_all(&mut self) {
        let had_something =
            self.locked.is_some() || !self.queue.is_empty() || self.last_check.is_some();
        let cleared = self.queue.len();
        self.locked = None;
        self.queue.clear();
        self.last_check = None;
        if !had_something {
            return;
        }
        if cleared > 1 {
            say(&format!("Queue cleared ({cleared} buzzes) — READY."));
        } else {
            say("Cleared — READY.");
        }
    }

    fn announce_front(&mut self) {
        match self.queue.first() {
            Some(&(slot, pad)) => {
                let n = self.player_num(slot, pad);
                self.play_chime(slot);
                self.announce_num(n);
                say(&format!(
                    ">>> {} is up! <<<   ({} waiting)",
                    self.who_caps(n),
                    self.queue.len() - 1
                ));
            }
            None => say("READY — waiting for a buzz..."),
        }
    }

    fn on_toggle(&mut self) {
        self.mode = match self.mode {
            Mode::Lockout => Mode::Queue,
            Mode::Queue => Mode::Check,
            Mode::Check => Mode::Lockout,
        };
        self.locked = None;
        self.queue.clear();
        self.last_check = None;
        say(&format!("Mode: {} — READY.", self.mode_name()));
    }

    /// Recomputes every lamp from the current state and pushes only the
    /// frames that changed. A lamp is lit only for the player who is up, in
    /// both lockout and queue mode; players waiting behind them stay dark.
    fn tick_leds(&mut self) {
        for (i, unit) in self.units.iter().enumerate() {
            // Only Buzz sets have software-drivable LEDs; the others also have
            // more than PADS_PER_DEVICE buttons, so skip them entirely.
            if !unit.alive || unit.kind != UnitKind::Buzz {
                continue;
            }
            let mut leds = [false; PADS_PER_DEVICE];
            match self.mode {
                Mode::Lockout => {
                    if let Some((s, p)) = self.locked {
                        if s == i {
                            leds[p] = true;
                        }
                    }
                }
                Mode::Queue => {
                    if let Some(&(s, p)) = self.queue.first() {
                        if s == i {
                            leds[p] = true;
                        }
                    }
                }
                Mode::Check => {} // all lamps off in check mode
            }
            if self.last_leds[i] != leds {
                self.last_leds[i] = leds;
                let _ = unit.led_tx.send(leds);
            }
        }
    }

    fn play_chime(&self, slot: usize) {
        if let Some(chime) = self.chimes.get(slot) {
            self.play(chime.clone());
        }
    }

    fn play_blip(&self) {
        self.play(self.blip.clone());
    }

    fn play(&self, samples: Vec<f32>) {
        if let Some((_, handle)) = &self.audio {
            let src = SamplesBuffer::new(1, SAMPLE_RATE, samples);
            let _ = handle.play_raw(src.convert_samples());
        }
    }

    fn shutdown(&mut self) {
        for u in self.units.iter().filter(|u| u.alive) {
            let _ = u.led_tx.send([false; PADS_PER_DEVICE]);
        }
        // Give the device threads a moment to flush the LED-off report.
        thread::sleep(Duration::from_millis(80));
        say("Goodbye!");
    }
}

// ---------------------------------------------------------------------------
// GUI
// ---------------------------------------------------------------------------

struct GuiApp {
    game: Game,
    event_rx: Receiver<AppEvent>,
    stay_on_top: bool,
    show_about: bool,
    show_roster: bool,
    /// Load was clicked: the file dialog opens once the windows are drawn.
    wants_roster_file: bool,
    /// Why the last roster file wouldn't load, shown in the roster window.
    roster_error: Option<String>,
    /// System-wide hotkeys that got registered, if any.
    global_keys: GlobalKeys,
    show_phone: bool,
    /// Set once we've tried to listen for phones.
    phone_link: Option<Result<PhoneLink, String>>,
    show_camera: bool,
    /// The cameras found when the camera window was last opened or refreshed.
    cameras: Option<Result<Vec<String>, String>>,
    watcher: Option<Watcher>,
    microphones: Vec<String>,
    /// Listens for the buzz tone while a camera is on.
    listener: Option<Listener>,
    camera_settings: camera::Settings,
    /// The preview and the number of the frame it shows.
    camera_view: Option<(u64, egui::TextureHandle)>,
    /// The marker being dragged.
    dragging: Option<Drag>,
    show_klaxon: bool,
    /// What's typed as the Klaxon room.
    klaxon_text: String,
    klaxon_saved: klaxon::Saved,
    klaxon_error: Option<String>,
    /// The Klaxon room the buzzers are playing in.
    klaxon_link: Option<klaxon::Link>,
}

/// All player colors stay in the red family, matching the buzzer lamps. Since
/// the hues are close together, neighbouring entries are separated by
/// lightness instead, and every one is kept bright enough to read as large
/// text on the dark background.
fn player_color(n: usize) -> Color32 {
    const PALETTE: [Color32; 8] = [
        Color32::from_rgb(0xe5, 0x39, 0x35), // red
        Color32::from_rgb(0xff, 0x8a, 0x65), // salmon
        Color32::from_rgb(0xc6, 0x28, 0x28), // deep red
        Color32::from_rgb(0xff, 0x57, 0x22), // orange-red
        Color32::from_rgb(0xe5, 0x73, 0x73), // dusty rose
        Color32::from_rgb(0xd8, 0x43, 0x15), // burnt orange
        Color32::from_rgb(0xff, 0x17, 0x44), // crimson
        Color32::from_rgb(0xc2, 0x18, 0x5b), // deep rose
    ];
    PALETTE[(n - 1) % PALETTE.len()]
}

/// The headline. Someone buzzing fills it with their colour; with no colour
/// it's plain gray, so that green only ever means the green team.
fn banner(ui: &mut egui::Ui, big: &str, color: Option<Color32>, sub: &str) {
    // Player names run much longer than "PLAYER 5", so step the headline down
    // rather than let it spill out of the (deliberately narrow) window.
    let size = match big.chars().count() {
        0..=10 => 40.0,
        11..=14 => 30.0,
        15..=20 => 24.0,
        _ => 18.0,
    };
    let (fill, text) = match color {
        Some(color) => (color, text_on(color)),
        None => (ui.visuals().widgets.inactive.bg_fill, ui.visuals().text_color()),
    };
    egui::Frame::none()
        .fill(fill)
        .rounding(8.0)
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.label(RichText::new(big).size(size).strong().color(text));
                ui.label(RichText::new(sub).size(12.0).color(text));
            });
        });
}

/// Black or white, whichever reads better on a colour.
fn text_on(color: Color32) -> Color32 {
    let light = egui::Rgba::from(color);
    let light = 0.2126 * light.r() + 0.7152 * light.g() + 0.0722 * light.b();
    // Where the contrast with black and with white is the same.
    if light > 0.179 {
        Color32::BLACK
    } else {
        Color32::WHITE
    }
}

impl GuiApp {
    /// Every window shares the main one's level: a normal window would open
    /// behind a main window that stays on top.
    fn level(&self) -> egui::WindowLevel {
        if self.stay_on_top {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        }
    }

    /// Loads a roster file, keeping any failure to show in the roster window.
    fn load_roster(&mut self, path: &Path) {
        self.roster_error = self.game.load_roster(path).err();
        self.show_roster = true;
    }

    /// The dialog blocks this thread while it's open. Buzzes aren't lost —
    /// they queue up in the channel and are handled as soon as it closes.
    /// The main window owns it, so it can't open behind one that stays on top.
    fn pick_roster(&mut self, frame: &eframe::Frame) {
        let picked = rfd::FileDialog::new()
            .set_parent(frame)
            .set_title("Load QBJ roster")
            .add_filter("Roster (QBJ / JSON)", &["qbj", "json"])
            .pick_file();
        if let Some(path) = picked {
            self.load_roster(&path);
        }
    }

    /// A file dropped on either window is taken as a roster.
    fn take_dropped_roster(&mut self, ctx: &egui::Context) {
        let dropped: Option<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone()));
        if let Some(path) = dropped {
            self.load_roster(&path);
        }
    }

    /// Pairing details for a phone, when started with --phone.
    fn phone_window(&mut self, ctx: &egui::Context) {
        let Some(link) = &self.phone_link else {
            return;
        };
        egui::Window::new("Phone")
            .collapsible(false)
            .resizable(false)
            .open(&mut self.show_phone)
            .show(ctx, |ui| {
                ui.set_max_width(210.0);
                match link {
                    Ok(link) => {
                        ui.label("Pairing code:");
                        ui.label(RichText::new(&link.code).size(34.0).strong().monospace());
                        if let Some(ip) = link.address {
                            ui.label(RichText::new(format!("Address: {ip}")).size(11.0).weak());
                        }
                    }
                    Err(e) => {
                        ui.label(RichText::new(e).color(Color32::from_rgb(0xff, 0x8a, 0x65)));
                    }
                }
            });
    }

    /// The camera window is separate for the same reason as the roster's: the
    /// picture needs room, and the buzzer window stays small.
    fn camera_window(&mut self, ctx: &egui::Context) {
        if !self.show_camera {
            self.cameras = None; // look again next time it's opened
            return;
        }
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("camera"),
            egui::ViewportBuilder::default()
                .with_title("Buzzur — Officiator camera")
                .with_inner_size([720.0, 560.0])
                .with_min_inner_size([420.0, 340.0])
                .with_window_level(self.level()),
            |ctx, _class| {
                egui::CentralPanel::default().show(ctx, |ui| self.camera_ui(ui));
                if ctx.input(|i| i.viewport().close_requested()) {
                    self.show_camera = false;
                }
            },
        );
    }

    /// Switches microphone; None stops listening and leaves it to the lamps.
    fn listen(&mut self, name: Option<String>) {
        self.camera_settings.microphone = name.clone();
        self.listener = name.map(|name| Listener::open(name, self.camera_settings.tones.clone()));
        if let Some(watcher) = &self.watcher {
            watcher.lock().sound = self.listener.as_ref().map(|l| Arc::clone(&l.heard));
        }
    }

    fn sound_ui(&mut self, ui: &mut egui::Ui) {
        let mut chosen = None;
        ui.horizontal(|ui| {
            ui.label("Listen with:");
            let current = self.listener.as_ref().map(|l| l.name.as_str());
            egui::ComboBox::from_id_salt("microphone")
                .width(240.0)
                .selected_text(current.unwrap_or("Nothing (lamps only)"))
                .show_ui(ui, |ui| {
                    if ui.selectable_label(current.is_none(), "Nothing (lamps only)").clicked() {
                        chosen = Some(None);
                    }
                    for name in &self.microphones {
                        if ui.selectable_label(current == Some(name.as_str()), name).clicked() {
                            chosen = Some(Some(name.clone()));
                        }
                    }
                });
            let Some(listener) = &self.listener else {
                return;
            };
            let mut heard = listener.lock();
            let busy = matches!(heard.learning, Learning::Quiet | Learning::Buzz);
            let learn = ui.add_enabled(!busy, egui::Button::new("Learn the buzz"));
            if learn.clicked() {
                heard.learn();
            }
            ui.label(sound_status(&heard));
            if heard.tones != self.camera_settings.tones {
                self.camera_settings.tones = heard.tones.clone();
                self.camera_settings.save();
            }
        });
        if let Some(name) = chosen {
            self.listen(name);
            self.camera_settings.save();
        }
    }

    fn camera_ui(&mut self, ui: &mut egui::Ui) {
        let problem = Color32::from_rgb(0xff, 0x8a, 0x65);
        if self.cameras.is_none() {
            self.cameras = Some(camera::list());
            self.microphones = sound::list();
        }
        let cameras = self.cameras.as_ref().expect("just filled");
        let mut picked = None;
        let mut turn_off = false;
        let mut refresh = false;
        ui.horizontal(|ui| {
            let current = self.watcher.as_ref().map(|w| w.name.as_str());
            egui::ComboBox::from_id_salt("camera")
                .width(240.0)
                .selected_text(current.unwrap_or("Choose a camera"))
                .show_ui(ui, |ui| {
                    for name in cameras.iter().flatten() {
                        let is_current = current == Some(name.as_str());
                        if ui.selectable_label(is_current, name).clicked() && !is_current {
                            picked = Some(name.clone());
                        }
                    }
                });
            refresh = ui.button("Refresh").clicked();
            turn_off = ui
                .add_enabled(current.is_some(), egui::Button::new("Turn off"))
                .clicked();
        });
        match cameras {
            Err(e) => {
                ui.label(RichText::new(e.as_str()).color(problem));
            }
            Ok(found) if found.is_empty() => {
                ui.label("No cameras found. Plug one in and press Refresh.");
            }
            Ok(_) => {}
        }
        if refresh {
            self.cameras = None;
        }
        if turn_off || picked.is_some() {
            self.watcher = None;
            self.camera_view = None;
            self.listener = None;
        }
        if let Some(name) = picked {
            // A camera's own microphone sits closest to the box, so offer that
            // unless another was chosen before.
            if self.camera_settings.microphone.is_none() {
                self.camera_settings.microphone = sound::matching(&self.microphones, &name).cloned();
            }
            self.camera_settings.camera = Some(name.clone());
            self.watcher = Some(Watcher::open(
                camera::Source::Webcam(name),
                &self.camera_settings,
                false,
                self.game.event_tx.clone(),
            ));
            self.listen(self.camera_settings.microphone.clone());
        }
        let Some(watcher) = &self.watcher else {
            ui.add_space(8.0);
            ui.label("Point a camera at the Officiator so that all ten lamps are in view.");
            return;
        };

        let (status, bad, frame, phase, ready) = {
            let shared = watcher.lock();
            if self.dragging.is_none() && self.camera_settings.markers != shared.markers {
                // The lamps were found somewhere else.
                self.camera_settings.markers = shared.markers;
                if shared.phase != Phase::Off {
                    self.camera_settings.save();
                }
            }
            let ready = shared.frame.is_some() && (shared.found || !shared.auto);
            let bad = shared.error.is_some()
                || shared.unseen_buzz
                || matches!(shared.phase, Phase::Watching { blocked: true, .. } | Phase::Learning { lit: Some(_) });
            (camera_status(&shared), bad, shared.frame.clone(), shared.phase, ready)
        };
        let status = RichText::new(status).size(15.0);
        ui.label(if bad { status.color(problem) } else { status });
        ui.horizontal(|ui| {
            if phase == Phase::Off {
                let start = ui.add_enabled(ready, egui::Button::new("Start watching"));
                if start.clicked() {
                    self.camera_settings.save();
                    watcher.lock().start_watching();
                }
            } else {
                if ui.button("Move markers").clicked() {
                    watcher.lock().stop_watching();
                }
                if ui.button("Relearn").on_hover_text("Use this if the lighting changes a lot").clicked() {
                    watcher.lock().start_watching();
                }
            }
            ui.label("Threshold:").on_hover_text(
                "How much brighter a lamp must get to count as lit. Raise it if there are \
                 false buzzes, lower it if real ones are missed.",
            );
            let slider = egui::Slider::new(&mut self.camera_settings.threshold, 15.0..=120.0).integer();
            let slider = ui.add(slider);
            if slider.changed() {
                watcher.lock().threshold = self.camera_settings.threshold;
            }
            if slider.drag_stopped() || slider.lost_focus() {
                self.camera_settings.save();
            }
        });

        ui.horizontal_wrapped(|ui| {
            let auto = ui
                .checkbox(&mut self.camera_settings.auto, "Find lamps automatically")
                .on_hover_text(
                    "Buzzur looks for the ten lamps itself, and follows them if the box or \
                     camera moves. Dragging a circle turns this off.",
                );
            if auto.changed() {
                let mut shared = watcher.lock();
                shared.auto = self.camera_settings.auto;
                shared.found = false;
                self.camera_settings.save();
            }
            let upright = ui
                .checkbox(&mut self.camera_settings.upright, "Keep box upright")
                .on_hover_text("Turn the picture so that the box reads the right way up once its lamps are found.");
            if upright.changed() {
                self.camera_settings.save();
            }
            let turn = ui.button("Turn picture").on_hover_text(
                "Turn the picture a quarter. A phone held upright sends it sideways. \
                 Circles already on their lamps stay on them.",
            );
            if turn.clicked() {
                self.camera_settings.upright = false;
                self.camera_settings.turn_picture();
                watcher.lock().markers = self.camera_settings.markers;
                self.camera_settings.save();
            }
            if phase == Phase::Off {
                let swap = ui.button("Reverse targets").on_hover_text(
                    "Swap the ends, so that Red 1 changes places with Green 5. \
                     Use this if the circles run the opposite way to the box.",
                );
                if swap.clicked() {
                    self.camera_settings.markers = lamps::reversed(&self.camera_settings.markers);
                    self.camera_settings.auto = false;
                    let mut shared = watcher.lock();
                    shared.markers = self.camera_settings.markers;
                    shared.auto = false;
                    self.camera_settings.save();
                }
            }
        });
        if phase == Phase::Off && !self.camera_settings.auto {
            ui.weak("Drag between the circles to move all ten at once.");
        }

        self.sound_ui(ui);
        let Some(watcher) = &self.watcher else {
            return;
        };

        let Some((number, frame)) = frame else {
            self.camera_view = None;
            return;
        };
        if self.camera_view.as_ref().map(|v| v.0) != Some(number) {
            let image = egui::ColorImage::from_rgb([frame.width, frame.height], &frame.rgb);
            let options = egui::TextureOptions::LINEAR;
            match &mut self.camera_view {
                Some((shown, texture)) => {
                    texture.set(image, options);
                    *shown = number;
                }
                None => {
                    let texture = ui.ctx().load_texture("camera", image, options);
                    self.camera_view = Some((number, texture));
                }
            }
        }
        let Some((_, texture)) = &self.camera_view else {
            return;
        };
        if self.camera_settings.upright && self.camera_settings.auto && ready && self.dragging.is_none() {
            let settings = &mut self.camera_settings;
            let turn = lamps::upright(&settings.markers, &frame, settings.turn);
            if turn != settings.turn {
                settings.turn = turn;
                settings.save();
            }
        }
        let turn = self.camera_settings.turn;
        let mut size = egui::vec2(frame.width as f32, frame.height as f32);
        if turn % 2 == 1 {
            size = size.yx();
        }
        let scale = (ui.available_width() / size.x).min(ui.available_height() / size.y);
        let (rect, response) = ui.allocate_exact_size(size * scale, egui::Sense::drag());
        let painter = ui.painter_at(rect);
        let mut picture = egui::Mesh::with_texture(texture.id());
        for corner in [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]] {
            picture.vertices.push(egui::epaint::Vertex {
                pos: to_screen(rect, turn, corner),
                uv: egui::Pos2::from(corner),
                color: Color32::WHITE,
            });
        }
        picture.add_triangle(0, 1, 2);
        picture.add_triangle(0, 2, 3);
        painter.add(picture);

        if phase == Phase::Off {
            let markers = &mut self.camera_settings.markers;
            if drag_targets(&response, turn, markers, &mut self.dragging) {
                self.camera_settings.auto = false;
                let mut shared = watcher.lock();
                shared.markers = *markers;
                shared.auto = false;
            }
            if response.drag_stopped() {
                self.camera_settings.save();
            }
        } else {
            self.dragging = None;
        }
        let on_screen = |at| to_screen(rect, turn, at);

        let lit = match phase {
            Phase::Watching { lit, .. } => lit,
            _ => None,
        };
        // Faint until they're on the lamps.
        let strength = if phase == Phase::Off && !ready { 0.35 } else { 1.0 };
        let at = lamps::lamp_positions(&self.camera_settings.markers).map(on_screen);
        let radius = (at[0].distance(at[1]) * 0.3).clamp(5.0, 40.0);
        for (lamp, &centre) in at.iter().enumerate() {
            let end = matches!(lamp % lamps::TEAM_SIZE, 0 | 4);
            let (color, name) = if lamp < lamps::TEAM_SIZE {
                (Color32::from_rgb(0xff, 0x6e, 0x6e), "Red")
            } else {
                (Color32::from_rgb(0x7d, 0xf0, 0x6a), "Green")
            };
            let color = color.gamma_multiply(strength);
            let width = if lit == Some(lamp) { 5.0 } else { 1.5 };
            painter.circle_stroke(centre, radius, egui::Stroke::new(width, color));
            if (phase == Phase::Off && end) || lit == Some(lamp) {
                let text = format!("{name} {}", lamp % lamps::TEAM_SIZE + 1);
                // Labels go outside the columns, clear of the other lamps.
                let left = centre.x < (at[0].x + at[5].x) / 2.0;
                let (offset, align) = if left {
                    (-radius - 5.0, egui::Align2::RIGHT_CENTER)
                } else {
                    (radius + 5.0, egui::Align2::LEFT_CENTER)
                };
                let place = centre + egui::vec2(offset, 0.0);
                let font = egui::FontId::proportional(15.0);
                let galley = painter.layout_no_wrap(text, font, color);
                let area = align.anchor_size(place, galley.size());
                painter.rect_filled(area.expand(3.0), 3.0, Color32::from_black_alpha(190));
                painter.galley(area.min, galley, color);
            }
        }
    }

    /// The roster window is its own OS window: seating a full field needs far
    /// more room than the buzzer window, which stays small and on top.
    /// Playing in a room of the online buzzer.
    fn klaxon_window(&mut self, ctx: &egui::Context) {
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("klaxon"),
            egui::ViewportBuilder::default()
                .with_title("Buzzur — Klaxon")
                .with_inner_size([420.0, 460.0])
                .with_min_inner_size([340.0, 240.0])
                .with_window_level(self.level()),
            |ctx, _class| {
                egui::CentralPanel::default().show(ctx, |ui| self.klaxon_ui(ui));
                if ctx.input(|i| i.viewport().close_requested()) {
                    self.show_klaxon = false;
                }
            },
        );
    }

    fn klaxon_ui(&mut self, ui: &mut egui::Ui) {
        let problem = Color32::from_rgb(0xff, 0x8a, 0x65);
        ui.add_space(4.0);
        let mut leave = false;
        let mut retry = false;
        ui.horizontal(|ui| {
            ui.label("Room:");
            let open = self.klaxon_link.is_some();
            let field = egui::TextEdit::singleline(&mut self.klaxon_text)
                .hint_text("code or link")
                .desired_width(180.0);
            let entered = ui.add_enabled(!open, field).lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if open {
                leave = ui.button("Leave").clicked();
            } else if ui.button("Join").clicked() || entered {
                match klaxon::Room::parse(&self.klaxon_text) {
                    Ok(room) => {
                        self.klaxon_error = None;
                        self.klaxon_link = Some(klaxon::Link::open(room, &mut self.klaxon_saved));
                    }
                    Err(e) => self.klaxon_error = Some(e),
                }
            }
        });
        if let Some(error) = &self.klaxon_error {
            ui.label(RichText::new(error).color(problem));
        }
        let Some(link) = &self.klaxon_link else {
            ui.add_space(6.0);
            ui.label("Join a Klaxon room to play in it with these buzzers. Each one joins as its own player.");
            return;
        };
        let (status, bad) = link.status();
        ui.label(if bad { RichText::new(status).color(problem) } else { RichText::new(status) });
        let about_game = match (link.game().as_deref(), link.uses_modaq()) {
            (Some([a, b]), _) => Some(format!("Scoring {} v {} in MODAQ.", a.name, b.name)),
            (None, Some(true)) => Some("Waiting for the moderator to start the game in MODAQ.".to_owned()),
            (None, Some(false)) => Some("This room isn't keeping score in MODAQ.".to_owned()),
            _ => None,
        };
        if let Some(text) = about_game {
            ui.label(text);
        }
        let hint = "When a game starts in MODAQ, put its two teams on the buzzers in order. \
                    Then MODAQ knows who buzzed.";
        if ui
            .checkbox(&mut self.klaxon_saved.seat_game, "Seat the MODAQ game's teams")
            .on_hover_text(hint)
            .changed()
        {
            self.klaxon_saved.save();
        }
        let lines = link.lines();
        ui.horizontal(|ui| {
            if let Some((name, teams)) = link.roster() {
                let hint = "Replace the roster here with the room's, and choose the players again.";
                if ui.button("Use the room's roster").on_hover_text(hint).clicked() {
                    self.game.set_roster(Roster { name: Some(name), teams });
                    self.show_roster = true;
                }
            }
            if ui.button("Choose players…").clicked() {
                self.show_roster = true;
            }
            retry = lines.iter().any(|l| l.problem) && ui.button("Try again").clicked();
        });
        ui.separator();
        if lines.is_empty() {
            ui.label("Plug in a controller, or start watching an Officiator.");
        }
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            egui::Grid::new("klaxon-buzzers").num_columns(3).spacing([12.0, 6.0]).show(ui, |ui| {
                for line in &lines {
                    ui.label(RichText::new(line.number.to_string()).weak());
                    ui.label(&line.name);
                    let text = RichText::new(&line.text);
                    ui.label(match (line.ready, line.problem) {
                        (true, _) => text.strong(),
                        (_, true) => text.color(problem),
                        _ => text.weak(),
                    });
                    ui.end_row();
                }
            });
        });
        if leave {
            self.klaxon_link = None;
        } else if retry {
            self.klaxon_link.as_mut().expect("shown above").retry();
        }
    }

    fn roster_window(&mut self, ctx: &egui::Context) {
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("roster"),
            egui::ViewportBuilder::default()
                .with_title("Buzzur — Roster")
                .with_inner_size([540.0, 620.0])
                .with_min_inner_size([380.0, 240.0])
                .with_window_level(self.level()),
            |ctx, _class| {
                egui::CentralPanel::default().show(ctx, |ui| self.roster_ui(ui));
                self.take_dropped_roster(ctx);
                if ctx.input(|i| i.viewport().close_requested()) {
                    self.show_roster = false;
                }
            },
        );
    }

    fn roster_ui(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui.button("Load roster…").clicked() {
                self.wants_roster_file = true;
            }
            let seated = self.game.seats.iter().any(|s| s.team.is_some());
            if ui.add_enabled(seated, egui::Button::new("Clear all")).clicked() {
                self.game.seats.iter_mut().for_each(|s| *s = Seat::default());
                self.game.refresh_seats();
            }
            let swap = ui.add_enabled(seated && self.game.sides().len() > 1, egui::Button::new("Swap teams"));
            if swap.on_hover_text("If they sat down the other way round.").clicked() {
                self.game.swap_teams();
            }
            match &self.game.roster {
                Some(r) => ui.label(format!(
                    "{} — {} teams",
                    r.name.as_deref().unwrap_or("Roster"),
                    r.teams.len()
                )),
                None => ui.label("Pick a QBJ roster file, or drag one onto this window."),
            };
        });
        if let Some(err) = &self.roster_error {
            ui.add_space(2.0);
            ui.label(RichText::new(err).color(Color32::from_rgb(0xff, 0x8a, 0x65)));
        }
        ui.separator();

        // Cloned once a frame so the seat editing below is free to borrow the
        // game mutably; a roster is a few hundred short strings.
        let Some(teams) = self.game.roster.as_ref().map(|r| {
            r.teams
                .iter()
                .map(|t| (t.name.clone(), t.players.clone()))
                .collect::<Vec<_>>()
        }) else {
            return;
        };
        if self.game.units.is_empty() {
            ui.label("Plug in a controller to assign its buzzers.");
            return;
        }
        ui.label(
            RichText::new(
                "Seat a whole team on a unit, then adjust individual buzzers if you need to.",
            )
            .size(12.0)
            .weak(),
        );

        egui::ScrollArea::vertical().show(ui, |ui| {
            for slot in 0..self.game.units.len() {
                let unit = &self.game.units[slot];
                let (base, pads, kind, alive) = (unit.base, unit.pads, unit.kind, unit.alive);
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let title = match kind {
                        UnitKind::Buzz => "Buzz unit",
                        UnitKind::Arcade => "Arcade encoder",
                        UnitKind::Officiator => "Officiator",
                    };
                    ui.label(
                        RichText::new(format!(
                            "{title} {} — buzzers {}-{}",
                            slot + 1,
                            base + 1,
                            base + pads
                        ))
                        .strong(),
                    );
                    if !alive {
                        ui.label(RichText::new("(disconnected)").weak());
                    }
                });
                if kind == UnitKind::Officiator {
                    self.officiator_seats(ui, base, &teams);
                    continue;
                }
                ui.horizontal(|ui| {
                    ui.label("Seat team:");
                    self.team_seat(ui, base, pads, 180.0, &teams);
                });
                egui::Grid::new(("seats", slot))
                    .num_columns(3)
                    .spacing([8.0, 4.0])
                    .show(ui, |ui| {
                        for pad in 0..pads {
                            let i = base + pad;
                            self.game.ensure_seats(i + 1);
                            ui.label(format!("{}", i + 1));
                            let team = self.game.seats[i].team;
                            let chosen = team_combo(ui, ("team", i), 180.0, &teams, team);
                            if chosen != team {
                                // The old player index means nothing on a new team.
                                self.game.seats[i] = Seat { team: chosen, ..Seat::default() };
                                self.game.refresh_seats();
                            }
                            self.player_seat(ui, i, 200.0, &teams);
                            ui.end_row();
                        }
                    });
            }
            ui.add_space(8.0);
        });
    }

    /// Picks the team for a run of buzzers.
    fn team_seat(&mut self, ui: &mut egui::Ui, first: usize, size: usize, width: f32, teams: &[(String, Vec<String>)]) {
        let current = self.game.seats.get(first).and_then(|s| s.team);
        let chosen = team_combo(ui, ("unit", first), width, teams, current);
        if chosen != current {
            self.game.seat_team(first, size, chosen);
        }
    }

    /// Picks the player on one buzzer, from the team it already has.
    fn player_seat(&mut self, ui: &mut egui::Ui, i: usize, width: f32, teams: &[(String, Vec<String>)]) {
        let Seat { team, player, .. } = self.game.seats[i];
        let names = team.map_or(&[][..], |t| &teams[t].1);
        let picked = player_combo(ui, ("player", i), width, names, player);
        if picked != player {
            self.game.seat_player(i, picked);
        }
    }

    /// Whether green is on the left, and whether lamp 5 is at the top, so the
    /// seats match the camera picture.
    fn box_order(&self) -> (bool, bool) {
        if self.camera_settings.upright {
            return (false, false);
        }
        let markers = match &self.watcher {
            Some(watcher) => watcher.lock().markers,
            None => self.camera_settings.markers,
        };
        lamps::box_order(&markers, self.camera_settings.turn)
    }

    /// Seats laid out like the box: a column a side, with the lamps facing
    /// each other and Reset beyond the fives.
    fn officiator_seats(&mut self, ui: &mut egui::Ui, base: usize, teams: &[(String, Vec<String>)]) {
        const WIDTH: f32 = 175.0;
        const SIZE: usize = lamps::TEAM_SIZE;
        self.game.ensure_seats(base + 2 * SIZE);
        let (green_left, five_top) = self.box_order();
        let red = ("Red", base, Color32::from_rgb(0xd3, 0x2f, 0x2f));
        let green = ("Green", base + SIZE, Color32::from_rgb(0x2e, 0x9e, 0x4f));
        let sides = if green_left { [green, red] } else { [red, green] };
        let dot = |ui: &mut egui::Ui, color: Color32| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
            ui.painter().circle_filled(rect.center(), 7.0, color);
        };
        let reset = |ui: &mut egui::Ui| {
            for _ in 0..3 {
                ui.label("");
            }
            ui.add(egui::Label::new(RichText::new("Reset").size(11.0).weak()).extend());
            ui.end_row();
        };
        egui::Grid::new(("box", base)).num_columns(7).min_col_width(0.0).spacing([8.0, 6.0]).show(ui, |ui| {
            for (k, (name, first, color)) in sides.into_iter().enumerate() {
                if k == 1 {
                    for _ in 0..5 {
                        ui.label("");
                    }
                }
                ui.vertical(|ui| {
                    ui.label(RichText::new(format!("{name} team")).strong().color(color));
                    self.team_seat(ui, first, SIZE, WIDTH, teams);
                    ui.add_space(6.0);
                });
            }
            ui.end_row();
            if five_top {
                reset(ui);
            }
            for row in 0..SIZE {
                let pad = if five_top { SIZE - 1 - row } else { row };
                let number = RichText::new(format!("{}", pad + 1)).strong();
                let [(_, left, left_color), (_, right, right_color)] = sides;
                self.player_seat(ui, left + pad, WIDTH, teams);
                ui.label(number.clone());
                dot(ui, left_color);
                ui.label("");
                dot(ui, right_color);
                ui.label(number);
                self.player_seat(ui, right + pad, WIDTH, teams);
                ui.end_row();
            }
            if !five_top {
                reset(ui);
            }
        });
    }
}

/// Team picker. Returns the selection, `None` meaning no team on that buzzer.
fn team_combo(
    ui: &mut egui::Ui,
    id: impl std::hash::Hash,
    width: f32,
    teams: &[(String, Vec<String>)],
    current: Option<usize>,
) -> Option<usize> {
    let mut chosen = current;
    egui::ComboBox::from_id_salt(id)
        .width(width)
        .truncate()
        .height(440.0)
        .selected_text(current.map_or("— none —", |t| teams[t].0.as_str()))
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut chosen, None, "— none —");
            for (i, (name, _)) in teams.iter().enumerate() {
                ui.selectable_value(&mut chosen, Some(i), name);
            }
        });
    chosen
}

fn player_combo(
    ui: &mut egui::Ui,
    id: impl std::hash::Hash,
    width: f32,
    players: &[String],
    current: Option<usize>,
) -> Option<usize> {
    let mut chosen = current.filter(|&p| p < players.len());
    egui::ComboBox::from_id_salt(id)
        .width(width)
        .truncate()
        .selected_text(chosen.map_or("— empty —", |p| players[p].as_str()))
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut chosen, None, "— empty —");
            for (i, name) in players.iter().enumerate() {
                ui.selectable_value(&mut chosen, Some(i), name);
            }
        });
    chosen
}

impl eframe::App for GuiApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        while let Ok(ev) = self.event_rx.try_recv() {
            match ev {
                AppEvent::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                ev => self.game.handle(ev),
            }
        }
        self.game.sync_klaxon(self.klaxon_link.as_mut(), self.klaxon_saved.seat_game);
        self.game.tick_leds();

        // Same shortcuts as the CLI: Space/Enter/R reset, C clears everything,
        // M toggles mode.
        if ctx.input(|i| {
            i.key_pressed(egui::Key::Space)
                || i.key_pressed(egui::Key::Enter)
                || i.key_pressed(egui::Key::R)
        }) {
            self.game.on_reset();
        }
        if ctx.input(|i| {
            i.key_pressed(egui::Key::C) || i.key_pressed(egui::Key::Backspace)
        }) {
            self.game.on_clear_all();
        }
        if ctx.input(|i| i.key_pressed(egui::Key::M)) {
            self.game.on_toggle();
        }

        egui::TopBottomPanel::top("menu").show(ctx, |ui| {
            egui::menu::bar(ui, |ui| {
                if ui.button("About").clicked() {
                    self.show_about = !self.show_about;
                }
                if ui.button("Roster").clicked() {
                    self.show_roster = !self.show_roster;
                }
                if ui.button("Camera").clicked() {
                    self.show_camera = !self.show_camera;
                }
                if ui.button("Klaxon").clicked() {
                    self.show_klaxon = !self.show_klaxon;
                }
                if self.phone_link.is_some() && ui.button("Phone").clicked() {
                    self.show_phone = !self.show_phone;
                }
            });
        });
        self.take_dropped_roster(ctx);
        if self.show_roster {
            self.roster_window(ctx);
        }
        self.phone_window(ctx);
        self.camera_window(ctx);
        if self.show_klaxon {
            self.klaxon_window(ctx);
        }
        if std::mem::take(&mut self.wants_roster_file) {
            self.pick_roster(frame);
        }
        if self.show_about {
            // Copied out because .open() borrows self.show_about mutably.
            let global_keys = self.global_keys;
            egui::Window::new("About Buzzur")
                .collapsible(false)
                .resizable(false)
                .open(&mut self.show_about)
                .show(ctx, |ui| {
                    ui.label(RichText::new("Buzzur").size(20.0).strong());
                    ui.label(concat!(
                        "Version ",
                        env!("CARGO_PKG_VERSION_MAJOR"),
                        ".",
                        env!("CARGO_PKG_VERSION_MINOR")
                    ));
                    ui.label("Created by Michael Bentley");
                    ui.add_space(4.0);
                    ui.label(match global_keys.reset {
                        Some(hk) => format!("Reset/next from any window: {hk}"),
                        None => "Global reset hotkey unavailable (already in use).".to_owned(),
                    });
                    ui.label(match global_keys.clear {
                        Some(hk) => format!("Clear queue from any window: {hk}"),
                        None => "Global clear hotkey unavailable (already in use).".to_owned(),
                    });
                    ui.add_space(4.0);
                    ui.label("Questions: bentley.michael.j@gmail.com");
                    ui.horizontal(|ui| {
                        ui.label("Updates:");
                        ui.hyperlink_to("www.doc-ent.com", "https://www.doc-ent.com");
                    });
                });
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            // Subtitles name the team when the buzzer has one, since the
            // headline is then a first name and the team says whose side it is.
            let sub = |game: &Game, n: usize, what: &str| match game.team_name(n) {
                Some(team) => format!("{team} — {what}"),
                None => what.to_owned(),
            };
            match self.game.mode {
                Mode::Lockout => match self.game.locked {
                    Some((s, p)) => {
                        let n = self.game.player_num(s, p);
                        let sub = sub(&self.game, n, "others locked out");
                        banner(ui, &self.game.who_caps(n), Some(self.game.color(n)), &sub);
                    }
                    // Cleared here or in Klaxon, but the box itself still holds its buzz.
                    None if self.game.officiator_lit() => banner(ui, "READY", None, "now reset the Officiator"),
                    None => banner(ui, "READY", None, "waiting for a buzz"),
                },
                Mode::Queue => match self.game.queue.first() {
                    Some(&(s, p)) => {
                        let n = self.game.player_num(s, p);
                        let waiting = self.game.queue.len() - 1;
                        let sub = sub(&self.game, n, &format!("{waiting} waiting"));
                        banner(ui, &self.game.who_caps(n), Some(self.game.color(n)), &sub);
                    }
                    None => banner(ui, "READY", None, "queue empty"),
                },
                Mode::Check => match self.game.last_check {
                    Some((s, p)) => {
                        let n = self.game.player_num(s, p);
                        let sub = sub(&self.game, n, "buzzer check");
                        banner(ui, &self.game.who_caps(n), Some(self.game.color(n)), &sub);
                    }
                    None => banner(ui, "CHECK", None, "press each buzzer to hear its number"),
                },
            }
            if let Some(link) = &self.klaxon_link {
                let (status, bad) = link.status();
                let text = match link.first() {
                    _ if bad => format!("Klaxon: {status}"),
                    Some(name) => format!("Klaxon: {name} is first"),
                    None => {
                        let lines = link.lines();
                        let ready = lines.iter().filter(|l| l.ready).count();
                        let waiting = lines.iter().filter(|l| l.problem).count();
                        let more = if waiting > 0 { format!(", {waiting} need attention") } else { String::new() };
                        format!("Klaxon {}: {ready} ready{more}", link.room.code)
                    }
                };
                ui.add_space(4.0);
                ui.vertical_centered(|ui| ui.label(RichText::new(text).strong()));
            }
            ui.add_space(6.0);

            // In queue mode, list the players waiting behind whoever is up.
            if self.game.mode == Mode::Queue {
                for (pos, &(s, p)) in self.game.queue.iter().enumerate().skip(1) {
                    let n = self.game.player_num(s, p);
                    ui.label(
                        RichText::new(format!("{pos}.  {}", self.game.who(n)))
                            .size(16.0)
                            .color(self.game.color(n)),
                    );
                }
                if self.game.queue.len() > 1 {
                    ui.add_space(6.0);
                }
            }

            ui.vertical_centered_justified(|ui| {
                let reset_label = match self.game.mode {
                    Mode::Lockout => "Reset  (Space)",
                    Mode::Queue => "Next  (Space)",
                    Mode::Check => "Clear  (Space)",
                };
                let reset_btn = ui.add_sized(
                    [ui.available_width(), 36.0],
                    egui::Button::new(RichText::new(reset_label).size(16.0)),
                );
                let reset_btn = match self.global_keys.reset {
                    Some(hk) => reset_btn.on_hover_text(format!("{hk} works from any window")),
                    None => reset_btn,
                };
                if reset_btn.clicked() {
                    self.game.on_reset();
                }

                // Queue mode is the only one where reset and clear differ:
                // reset advances one player, this empties the whole line.
                if self.game.mode == Mode::Queue {
                    let clear_btn = ui.add_enabled(
                        !self.game.queue.is_empty(),
                        egui::Button::new(RichText::new("Clear Queue  (C)").size(14.0)),
                    );
                    let clear_btn = match self.global_keys.clear {
                        Some(hk) => clear_btn.on_hover_text(format!("{hk} works from any window")),
                        None => clear_btn,
                    };
                    if clear_btn.clicked() {
                        self.game.on_clear_all();
                    }
                }

                let mode_label = match self.game.mode {
                    Mode::Lockout => "Mode: Lockout  (M)",
                    Mode::Queue => "Mode: Queue  (M)",
                    Mode::Check => "Mode: Check  (M)",
                };
                if ui.button(mode_label).clicked() {
                    self.game.on_toggle();
                }
            });

            ui.add_space(4.0);
            ui.checkbox(&mut self.game.announce, "Announce player aloud");
            if ui.checkbox(&mut self.stay_on_top, "Stay on top").changed() {
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(self.level()));
            }

            // Spell out the system-wide keys: their whole point is being used
            // while another window has focus, so they have to be discoverable
            // without hovering a button in this one.
            // The clear hotkey is only worth listing in queue mode, where it
            // does something reset doesn't.
            let clear_key = match self.game.mode {
                Mode::Queue => self.global_keys.clear,
                _ => None,
            };
            if self.global_keys.reset.is_some() || clear_key.is_some() {
                ui.add_space(6.0);
                ui.label(RichText::new("Works from any window:").size(12.0).strong());
                let mut shortcut = |hk: &str, what: &str| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(hk).size(13.0).strong().monospace());
                        ui.label(RichText::new(what).size(12.0));
                    });
                };
                if let Some(hk) = self.global_keys.reset {
                    shortcut(
                        hk,
                        match self.game.mode {
                            Mode::Queue => "next player",
                            _ => "reset",
                        },
                    );
                }
                if let Some(hk) = clear_key {
                    shortcut(hk, "clear queue");
                }
            }

            ui.separator();
            let alive = |k: UnitKind| {
                self.game
                    .units
                    .iter()
                    .filter(|u| u.alive && u.kind == k)
                    .count()
            };
            let (buzz_n, arcade_n) = (alive(UnitKind::Buzz), alive(UnitKind::Arcade));
            let officiator_n = alive(UnitKind::Officiator);
            let footer = if buzz_n + arcade_n + officiator_n == 0 {
                "No controllers detected — plug in a receiver or encoder.".to_owned()
            } else {
                let mut parts = Vec::new();
                if buzz_n > 0 {
                    parts.push(format!("{buzz_n} Buzz"));
                }
                if arcade_n > 0 {
                    parts.push(format!("{arcade_n} arcade"));
                }
                if officiator_n > 0 {
                    parts.push(format!("{officiator_n} Officiator"));
                }
                let total = self
                    .game
                    .units
                    .iter()
                    .map(|u| u.base + u.pads)
                    .max()
                    .unwrap_or(0);
                format!("{} connected — players 1-{}", parts.join(" + "), total)
            };
            ui.label(RichText::new(footer).size(11.0).weak());
        });

        // Steady tick: catches buzzes promptly even when the window has no
        // input focus.
        ctx.request_repaint_after(LED_TICK);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.game.shutdown();
    }
}

/// Rescans USB periodically and hands newly appeared Buzz units to the main
/// loop. Replugged devices show up here again because the main loop removes
/// their path from `open_paths` when they disconnect.
fn hotplug_thread(
    mut api: HidApi,
    tx: Sender<AppEvent>,
    open_paths: Arc<Mutex<HashSet<CString>>>,
) {
    loop {
        let _ = api.refresh_devices();
        for info in api.device_list() {
            let kind = if info.vendor_id() == SONY_VID && BUZZ_PIDS.contains(&info.product_id())
            {
                UnitKind::Buzz
            } else if info.vendor_id() == ARCADE_VID && info.product_id() == ARCADE_PID {
                UnitKind::Arcade
            } else {
                continue;
            };
            let path = info.path().to_owned();
            if open_paths.lock().unwrap().contains(&path) {
                continue;
            }
            // Open can fail transiently right after plug-in; retry next poll.
            if let Ok(dev) = info.open_device(&api) {
                open_paths.lock().unwrap().insert(path.clone());
                if tx.send(AppEvent::DeviceFound { dev, path, kind }).is_err() {
                    return;
                }
            }
        }
        thread::sleep(HOTPLUG_POLL);
    }
}

/// Owns one Buzz HID device: polls input reports for buzzer presses and
/// applies LED commands between reads (so reads and writes never race).
fn device_thread(
    dev: HidDevice,
    slot: usize,
    path: CString,
    kind: UnitKind,
    tx: Sender<AppEvent>,
    led_rx: Receiver<[bool; PADS_PER_DEVICE]>,
) {
    // Hello-flash so players see their unit go live.
    write_leds(&dev, kind, [true; PADS_PER_DEVICE]);
    thread::sleep(Duration::from_millis(250));
    write_leds(&dev, kind, [false; PADS_PER_DEVICE]);

    let mut prev: u32 = 0;
    let mut buf = [0u8; 16];
    loop {
        while let Ok(leds) = led_rx.try_recv() {
            write_leds(&dev, kind, leds);
        }
        match dev.read_timeout(&mut buf, 4) {
            Ok(n) if n > 0 => {
                for ev in parse_report(kind, slot, &buf[..n], &mut prev) {
                    if tx.send(ev).is_err() {
                        return;
                    }
                }
            }
            Ok(_) => {}
            Err(_) => {
                // Device unplugged; report it so the slot can be reclaimed.
                let _ = tx.send(AppEvent::DeviceLost { slot, path });
                return;
            }
        }
    }
}

/// Edge-detects button presses in one input report; `prev` carries the
/// previous button bitmask across calls.
fn parse_report(kind: UnitKind, slot: usize, buf: &[u8], prev: &mut u32) -> Vec<AppEvent> {
    let mut events = Vec::new();
    match kind {
        UnitKind::Buzz => {
            if buf.len() < 5 {
                return events;
            }
            // 20 button bits live in bytes 2-4; each handset is 5 bits
            // starting at bit 5*pad. Bit 0 of the group is the big red
            // buzzer; bits 1-4 are the colored buttons.
            let bits = (buf[2] as u32) | ((buf[3] as u32) << 8) | ((buf[4] as u32) << 16);
            let pressed = bits & !*prev;
            *prev = bits;
            for pad in 0..PADS_PER_DEVICE {
                let group = pressed >> (pad * 5);
                if group & 0x01 != 0 {
                    events.push(AppEvent::Buzz { slot, pad, at: Instant::now() });
                } else if group & 0x1e != 0 {
                    events.push(AppEvent::ColorPress { slot, pad, at: Instant::now() });
                }
            }
        }
        UnitKind::Arcade => {
            if buf.len() < 7 {
                return events;
            }
            // DragonRise zero-delay encoder: 8-byte report. Byte 5 high
            // nibble = buttons 1-4, byte 6 = buttons 5-12. Every button is
            // its own buzzer (one distinct player number per button).
            let bits = ((buf[5] >> 4) as u32) | ((buf[6] as u32) << 4);
            let pressed = bits & !*prev;
            *prev = bits;
            for bit in 0..12 {
                if pressed & (1 << bit) != 0 {
                    events.push(AppEvent::Buzz { slot, pad: bit, at: Instant::now() });
                }
            }
        }
        UnitKind::Officiator => {} // not a HID device
    }
    events
}

fn write_leds(dev: &HidDevice, kind: UnitKind, leds: [bool; PADS_PER_DEVICE]) {
    match kind {
        UnitKind::Buzz => {
            // Output report: [report id, 0x00, lamp1..lamp4, 0x00, 0x00]
            let mut out = [0u8; 8];
            for (i, on) in leds.iter().enumerate() {
                out[2 + i] = if *on { 0xff } else { 0x00 };
            }
            let _ = dev.write(&out);
        }
        UnitKind::Arcade => {
            // The encoder exposes a 7-byte vendor output report. The LED
            // protocol is undocumented; mirror the lamp states into the
            // first bytes. Harmless if the firmware ignores it.
            let mut out = [0u8; 8];
            for (i, on) in leds.iter().enumerate() {
                out[1 + i] = if *on { 0xff } else { 0x00 };
            }
            let _ = dev.write(&out);
        }
        UnitKind::Officiator => {} // not a HID device
    }
}

fn key_thread(tx: Sender<AppEvent>) {
    loop {
        let Ok(ev) = crossterm::event::read() else {
            return;
        };
        let Event::Key(key) = ev else { continue };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let event = match key.code {
            KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Char('r') => AppEvent::Reset,
            KeyCode::Char('m') => AppEvent::ToggleMode,
            KeyCode::Char('a') => AppEvent::ToggleAnnounce,
            KeyCode::Char('q') | KeyCode::Esc => AppEvent::Quit,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                AppEvent::Quit
            }
            // Must stay below the Ctrl+C arm so it doesn't swallow the quit.
            KeyCode::Char('c') | KeyCode::Backspace | KeyCode::Delete => AppEvent::ClearAll,
            _ => continue,
        };
        if tx.send(event).is_err() {
            return;
        }
    }
}

/// Which system-wide hotkeys we managed to claim, for display in the UI.
#[derive(Clone, Copy, Default)]
struct GlobalKeys {
    reset: Option<&'static str>,
    clear: Option<&'static str>,
}

/// System-wide reset and clear-queue hotkeys, so the moderator can work the
/// buzzer without clicking back to Buzzur — handy when the question packet or
/// a scoresheet has focus. Ctrl+Alt+Space (reset/next) and Ctrl+Alt+Backspace
/// (clear the queue) are the first choices: their keys match the in-app ones,
/// and neither combination is claimed by Windows itself. If another program
/// already owns one, we add Shift and try that combination once more.
///
/// Anything we can't claim simply comes back as None; the rest of the app
/// works regardless, and so does the other hotkey.
#[cfg(windows)]
fn register_global_keys(tx: Sender<AppEvent>) -> GlobalKeys {
    const MOD_ALT: u32 = 0x0001;
    const MOD_CONTROL: u32 = 0x0002;
    const MOD_SHIFT: u32 = 0x0004;
    const MOD_NOREPEAT: u32 = 0x4000; // holding the keys down fires once
    const CTRL_ALT: u32 = MOD_CONTROL | MOD_ALT | MOD_NOREPEAT;
    const CTRL_ALT_SHIFT: u32 = CTRL_ALT | MOD_SHIFT;
    const VK_SPACE: u32 = 0x20;
    const VK_BACK: u32 = 0x08;
    const WM_HOTKEY: u32 = 0x0312;
    // (hotkey id, modifiers, virtual key, label). Ids 1-2 reset, 3-4 clear.
    const RESET: [(i32, u32, u32, &str); 2] = [
        (1, CTRL_ALT, VK_SPACE, "Ctrl+Alt+Space"),
        (2, CTRL_ALT_SHIFT, VK_SPACE, "Ctrl+Alt+Shift+Space"),
    ];
    const CLEAR: [(i32, u32, u32, &str); 2] = [
        (3, CTRL_ALT, VK_BACK, "Ctrl+Alt+Backspace"),
        (4, CTRL_ALT_SHIFT, VK_BACK, "Ctrl+Alt+Shift+Backspace"),
    ];

    #[repr(C)]
    #[derive(Default)]
    struct Msg {
        hwnd: usize,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt_x: i32,
        pt_y: i32,
    }
    extern "system" {
        fn RegisterHotKey(hwnd: usize, id: i32, modifiers: u32, vk: u32) -> i32;
        fn GetMessageW(msg: *mut Msg, hwnd: usize, min: u32, max: u32) -> i32;
    }

    // RegisterHotKey delivers WM_HOTKEY to the *calling thread's* message
    // queue, so the registration and the pump have to live on one thread.
    let (name_tx, name_rx) = mpsc::channel();
    thread::spawn(move || unsafe {
        // Takes the first combination in `choices` that nothing else owns.
        let claim = |choices: &[(i32, u32, u32, &'static str)]| {
            choices
                .iter()
                .find(|&&(id, modifiers, vk, _)| RegisterHotKey(0, id, modifiers, vk) != 0)
                .map(|&(_, _, _, name)| name)
        };
        let keys = GlobalKeys {
            reset: claim(&RESET),
            clear: claim(&CLEAR),
        };
        let _ = name_tx.send(keys);
        if keys.reset.is_none() && keys.clear.is_none() {
            return;
        }
        let mut msg = Msg::default();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            if msg.message != WM_HOTKEY {
                continue;
            }
            let event = match msg.wparam {
                1 | 2 => AppEvent::Reset,
                3 | 4 => AppEvent::ClearAll,
                _ => continue,
            };
            if tx.send(event).is_err() {
                return; // main loop is gone
            }
        }
    });
    name_rx
        .recv_timeout(Duration::from_secs(1))
        .unwrap_or_default()
}

#[cfg(not(windows))]
fn register_global_keys(_tx: Sender<AppEvent>) -> GlobalKeys {
    GlobalKeys::default()
}

/// Waits a few seconds for units to be discovered, sweeps their lamps,
/// plays each unit's chime, and exits.
fn run_selftest(event_rx: &Receiver<AppEvent>, game: &mut Game) {
    println!("Self-test: scanning for Buzz units (3s)...");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match event_rx.recv_timeout(left) {
            Ok(AppEvent::DeviceFound { dev, path, kind }) => game.on_found(dev, path, kind),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    if game.units.is_empty() {
        println!("No Buzz! controllers found. Plug in the USB receiver and try again.");
        std::process::exit(1);
    }
    println!(
        "Found {} Buzz! unit(s) — players 1..{}.",
        game.units.len(),
        game.units.len() * PADS_PER_DEVICE
    );
    for pad in 0..PADS_PER_DEVICE {
        let mut leds = [false; PADS_PER_DEVICE];
        leds[pad] = true;
        for u in &game.units {
            let _ = u.led_tx.send(leds);
        }
        thread::sleep(Duration::from_millis(120));
    }
    for u in &game.units {
        let _ = u.led_tx.send([false; PADS_PER_DEVICE]);
    }
    for slot in 0..game.units.len() {
        game.play_chime(slot);
        thread::sleep(Duration::from_millis(900));
    }
    thread::sleep(Duration::from_millis(400));
    println!("Self-test complete: LEDs swept, chime(s) played.");
}

/// Two-note bell, a different motif per unit so each Buzz set has its own
/// voice. Each note is a fundamental plus two soft overtones with a fast
/// attack and exponential decay.
fn make_chime(variant: usize) -> Vec<f32> {
    // (frequency, start time, decay constant, gain) per note
    let motifs: [[(f32, f32, f32, f32); 2]; 4] = [
        [(1046.5, 0.00, 0.10, 0.55), (1568.0, 0.10, 0.35, 0.80)], // C6 -> G6
        [(1318.5, 0.00, 0.10, 0.55), (1046.5, 0.10, 0.35, 0.80)], // E6 -> C6
        [(880.0, 0.00, 0.10, 0.55), (1318.5, 0.10, 0.35, 0.80)],  // A5 -> E6
        [(932.3, 0.00, 0.10, 0.55), (1864.7, 0.10, 0.35, 0.80)],  // Bb5 -> Bb6
    ];
    render_notes(&motifs[variant % motifs.len()], 1.1)
}

/// Short soft "blip" confirming a buzz joined the queue.
fn make_blip() -> Vec<f32> {
    render_notes(&[(987.8, 0.0, 0.05, 0.30)], 0.25)
}

fn render_notes(notes: &[(f32, f32, f32, f32)], seconds: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let mut buf = vec![0.0f32; (sr * seconds) as usize];
    for &(freq, start, tau, gain) in notes {
        let start_i = (start * sr) as usize;
        for i in start_i..buf.len() {
            let t = (i - start_i) as f32 / sr;
            let env = (t / 0.004).min(1.0) * (-t / tau).exp();
            let mut s = 0.0f32;
            for (k, amp) in [(1.0f32, 1.0f32), (2.0, 0.35), (3.0, 0.12)] {
                s += amp * (2.0 * PI * freq * k * t).sin();
            }
            buf[i] += gain * env * s / 1.47;
        }
    }
    let peak = buf.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if peak > 0.95 {
        let scale = 0.95 / peak;
        for s in &mut buf {
            *s *= scale;
        }
    }
    buf
}

/// Speaks text aloud via Windows SAPI — a player's name, or their button
/// number. Spawned detached so it never blocks a buzz. The text is sanitized
/// to alphanumerics, spaces and the punctuation names actually contain, so
/// nothing can escape into the command that speaks it.
fn speak(text: &str) {
    let safe: String = text
        .chars()
        .filter(|c| c.is_alphanumeric() || " -'.".contains(*c))
        .collect();
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // A single-quoted PowerShell string escapes a quote by doubling it.
        let quoted = safe.replace('\'', "''");
        let script = format!("(New-Object -ComObject SAPI.SPVoice).Speak('{quoted}')");
        let _ = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        // macOS ships a built-in `say` command.
        let _ = std::process::Command::new("say").arg(&safe).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Linux: speech-dispatcher if present; harmless no-op otherwise.
        let _ = std::process::Command::new("spd-say").arg("--").arg(&safe).spawn();
    }
}

/// Prints a line that renders correctly in raw mode (explicit \r\n).
fn say(msg: &str) {
    let mut out = io::stdout();
    let _ = write!(out, "{msg}\r\n");
    let _ = out.flush();
}

struct RawGuard;

impl RawGuard {
    fn new() -> Self {
        let _ = terminal::enable_raw_mode();
        RawGuard
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROSTER: &str = r#"[{"teams":[
        {"name":"Belmont A","players":[
            {"name":"Andrew Gao"},{"name":"Peter Mahowald"},{"name":"Jeffrey Wu"}]},
        {"name":"Winston Churchill","players":[
            {"name":"Allen Chang"},{"name":"Ulden Gao"},{"name":"Andrew Li"},
            {"name":"Aaron Zhou"}]}]}]"#;

    /// A game with two four-buzzer units and that roster, but no hardware,
    /// audio or threads behind it. Nothing here sends on the channels, so the
    /// dropped receivers don't matter.
    fn game() -> Game {
        let (event_tx, _) = mpsc::channel();
        let mut game = Game {
            units: Vec::new(),
            last_leds: Vec::new(),
            chimes: Vec::new(),
            blip: Vec::new(),
            audio: None,
            mode: Mode::Lockout,
            announce: false,
            locked: None,
            queue: Vec::new(),
            last_check: None,
            roster: Some(Roster::parse(ROSTER).unwrap()),
            seats: Vec::new(),
            pending_teams: Vec::new(),
            presses: Vec::new(),
            modaq_game: None,
            seat_game: false,
            event_tx,
            open_paths: Arc::new(Mutex::new(HashSet::new())),
        };
        for slot in 0..2 {
            let (led_tx, _) = mpsc::channel();
            game.units.push(BuzzUnit {
                led_tx,
                alive: true,
                kind: UnitKind::Buzz,
                base: slot * PADS_PER_DEVICE,
                pads: PADS_PER_DEVICE,
                lamps: None,
            });
            game.last_leds.push([false; PADS_PER_DEVICE]);
            game.chimes.push(Vec::new());
            game.ensure_seats((slot + 1) * PADS_PER_DEVICE);
        }
        game
    }

    /// Drags across a 1000 x 500 picture the way the camera window does.
    fn drag(markers: &mut lamps::Markers, turn: u8, from: [f32; 2], to: [f32; 2]) {
        let ctx = egui::Context::default();
        let mut dragging = None;
        let button = |at, pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let (from, to) = (egui::Pos2::from(from), egui::Pos2::from(to));
        let steps = [
            vec![],
            vec![egui::Event::PointerMoved(from)],
            vec![button(from, true)],
            vec![egui::Event::PointerMoved(from + (to - from) / 2.0)],
            vec![egui::Event::PointerMoved(to)],
            vec![button(to, false)],
            vec![],
        ];
        for events in steps {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 500.0));
            let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                    let (_, response) =
                        ui.allocate_exact_size(egui::vec2(1000.0, 500.0), egui::Sense::drag());
                    drag_targets(&response, turn, markers, &mut dragging);
                });
            });
        }
        assert!(dragging.is_none());
    }

    fn assert_markers(got: &lamps::Markers, want: lamps::Markers) {
        for (g, w) in got.iter().flatten().zip(want.iter().flatten()) {
            assert!((g - w).abs() < 1e-3, "{got:?} should be {want:?}");
        }
    }

    #[test]
    fn dragging_moves_one_target_or_all_of_them_either_way_up() {
        let start = [[0.4, 0.3], [0.4, 0.7], [0.6, 0.3], [0.6, 0.7]];

        let mut one = start;
        drag(&mut one, 0, [405.0, 152.0], [300.0, 100.0]);
        assert_markers(&one, [[0.3, 0.2], start[1], start[2], start[3]]);

        // Upside down, red 1 is shown at the bottom right.
        let mut one = start;
        drag(&mut one, 2, [600.0, 350.0], [700.0, 400.0]);
        assert_markers(&one, [[0.3, 0.2], start[1], start[2], start[3]]);

        let mut all = start;
        drag(&mut all, 0, [500.0, 250.0], [600.0, 300.0]);
        assert_markers(&all, [[0.5, 0.4], [0.5, 0.8], [0.7, 0.4], [0.7, 0.8]]);

        let mut all = start;
        drag(&mut all, 2, [500.0, 250.0], [400.0, 200.0]);
        assert_markers(&all, [[0.5, 0.4], [0.5, 0.8], [0.7, 0.4], [0.7, 0.8]]);

        // On its side, red 1 is shown at the top right.
        let mut one = start;
        drag(&mut one, 1, [700.0, 200.0], [800.0, 150.0]);
        assert_markers(&one, [[0.3, 0.2], start[1], start[2], start[3]]);

        let mut all = start;
        drag(&mut all, 1, [500.0, 250.0], [400.0, 300.0]);
        assert_markers(&all, [[0.5, 0.4], [0.5, 0.8], [0.7, 0.4], [0.7, 0.8]]);

        let mut none = start;
        drag(&mut none, 0, [50.0, 50.0], [200.0, 200.0]);
        assert_markers(&none, start);
    }

    #[test]
    fn seating_a_team_fills_its_buzzers_in_roster_order() {
        let mut game = game();
        game.seat_team(0, 4, Some(0));
        assert_eq!(game.player_name(1), Some("Andrew"));
        assert_eq!(game.player_name(2), Some("Peter"));
        assert_eq!(game.player_name(3), Some("Jeffrey"));
        assert_eq!(game.team_name(2), Some("Belmont A"));
        // Belmont A is three players, so the fourth buzzer stays a number.
        assert_eq!(game.player_name(4), None);
        assert_eq!(game.who_caps(4), "PLAYER 4");
    }

    #[test]
    fn choosing_a_player_seated_elsewhere_swaps_the_two() {
        let mut game = game();
        game.seat_team(0, 4, Some(0));
        game.seat_player(0, Some(2));
        assert_eq!((game.player_name(1), game.player_name(3)), (Some("Jeffrey"), Some("Andrew")));
        game.seat_player(3, Some(1));
        assert_eq!((game.player_name(2), game.player_name(4)), (None, Some("Peter")));
    }

    #[test]
    fn the_modaq_games_teams_are_seated() {
        let team = |name: &str, players: &[&str]| Team {
            name: name.to_owned(),
            players: players.iter().map(|p| p.to_string()).collect(),
        };
        let mut game = game();
        game.units.clear();
        game.seats.clear();
        let round = vec![team("Lions", &["Ann Lee", "Cy Moe"]), team("Belmont A", &["Peter Gao", "Zed Orr"])];
        // Nothing to seat them on yet.
        game.follow_game(Some(round.clone()), true);
        assert!(game.seats.iter().all(|s| s.team.is_none()));
        game.on_lamps_up(1, "Officiator".to_owned());
        game.follow_game(Some(round.clone()), false);
        assert_eq!(game.player_name(1), None, "turned off");
        game.follow_game(Some(round.clone()), true);
        assert_eq!((game.team_name(1), game.player_name(1), game.player_name(2)), (Some("Lions"), Some("Ann"), Some("Cy")));
        assert_eq!((game.team_name(6), game.player_name(6), game.player_name(7)), (Some("Belmont A"), Some("Peter"), Some("Zed")));

        // The moderator's own changes last, also when MODAQ gains a player.
        game.swap_teams();
        game.seat_player(0, Some(1));
        let more = vec![team("Lions", &["Ann Lee", "Bo Ray", "Cy Moe"]), round[1].clone()];
        game.follow_game(Some(more), true);
        assert_eq!((game.player_name(1), game.player_name(2)), (Some("Zed"), Some("Peter")));
        assert_eq!((game.player_name(6), game.player_name(7)), (Some("Ann"), Some("Cy")));
        // Between rounds the room has no game; then the next one comes.
        game.follow_game(None, true);
        assert_eq!(game.player_name(1), Some("Zed"));
        game.follow_game(Some(vec![team("Bears", &["Di Fox"]), team("Lions", &["Bo Ray"])]), true);
        assert_eq!((game.player_name(1), game.player_name(2)), (Some("Di"), None));
        assert_eq!((game.player_name(6), game.player_name(7)), (Some("Bo"), None), "Ann isn't playing");
    }

    #[test]
    fn a_shared_first_name_is_announced_in_full() {
        let mut game = game();
        game.seat_team(0, 4, Some(0));
        game.seat_team(4, 4, Some(1));
        // Andrew Gao on 1 and Andrew Li on 7 can't both be "Andrew".
        assert_eq!(game.player_name(1), Some("Andrew Gao"));
        assert_eq!(game.player_name(7), Some("Andrew Li"));
        // Everyone else is still on a first-name basis, including the other
        // Gao — surnames only break ties between first names.
        assert_eq!(game.player_name(2), Some("Peter"));
        assert_eq!(game.player_name(6), Some("Ulden"));
    }

    #[test]
    fn clearing_a_unit_puts_its_buzzers_back_on_numbers() {
        let mut game = game();
        game.seat_team(0, 4, Some(0));
        game.seat_team(4, 4, Some(1));
        game.seat_team(0, 4, None);
        assert_eq!(game.player_name(1), None);
        assert_eq!(game.who(1), "Player 1");
        // The other unit keeps its players — and now that Andrew Gao is gone,
        // Andrew Li goes back to just "Andrew".
        assert_eq!(game.player_name(7), Some("Andrew"));
    }

    #[test]
    fn teams_named_on_the_command_line_are_seated_as_units_connect() {
        let mut game = game();
        game.pending_teams = vec!["winston churchill".to_owned(), "Belmont A".to_owned()];
        game.apply_pending_team(0);
        game.apply_pending_team(1);
        assert_eq!(game.player_name(1), Some("Allen"));
        assert_eq!(game.player_name(5), Some("Andrew Gao"));
        assert_eq!(game.player_name(3), Some("Andrew Li"));
    }

    /// Adds an Officiator as slot 2, players 9-18, after the two Buzz units.
    fn with_officiator() -> Game {
        let mut game = game();
        game.on_lamps_up(1, "webcam".to_owned());
        assert_eq!(game.player_num(2, 0), 9);
        game
    }

    #[test]
    fn a_lit_lamp_buzzes_and_going_dark_resets() {
        let mut game = with_officiator();
        game.on_lamp_lit(1, Some(3), 100);
        assert_eq!(game.locked, Some((2, 3)));
        game.on_lamp_lit(1, None, 101);
        assert_eq!(game.locked, None);
    }

    #[test]
    fn officiator_players_go_by_the_names_on_the_box() {
        let mut game = with_officiator();
        assert_eq!(game.who_caps(9), "RED 1");
        assert_eq!(game.who(18), "Green 5");
        assert_eq!(game.who(8), "Player 8");
        game.seat_team(13, 5, Some(1));
        assert_eq!(game.who(14), "Allen");
    }

    #[test]
    fn a_lamp_going_dark_leaves_other_units_buzzes_alone() {
        let mut game = with_officiator();
        game.on_buzz(0, 1);
        game.on_lamp_lit(1, Some(3), 100);
        game.on_lamp_lit(1, None, 101);
        assert_eq!(game.locked, Some((0, 1)));

        game.on_clear_all();
        game.mode = Mode::Queue;
        game.on_buzz(0, 1);
        game.on_lamp_lit(1, Some(3), 102);
        game.on_buzz(1, 0);
        assert_eq!(game.queue, [(0, 1), (2, 3), (1, 0)]);
        game.on_lamp_lit(1, None, 103);
        assert_eq!(game.queue, [(0, 1), (1, 0)]);
    }

    #[test]
    fn a_reconnecting_camera_keeps_its_numbers_and_does_not_buzz_twice() {
        let mut game = with_officiator();
        game.on_lamp_lit(1, Some(3), 100);
        game.on_reset(); // moderator reset here, not on the Officiator
        game.on_lamps_up(2, "webcam".to_owned());
        game.on_lamps_down(1); // the old connection times out late
        assert_eq!(game.units.len(), 3);
        assert!(game.units[2].alive);
        game.on_lamp_lit(2, Some(3), 100);
        assert_eq!(game.locked, None);
        // The same player ringing in again is a new change, so it does count,
        // even if the lamp going dark in between was never reported.
        game.on_lamp_lit(2, Some(3), 102);
        assert_eq!(game.locked, Some((2, 3)));
    }

    #[test]
    fn an_officiator_seats_a_team_on_each_side() {
        let mut game = game();
        game.pending_teams = ["", "", "Belmont A", "Winston Churchill"]
            .map(str::to_owned)
            .to_vec();
        game.on_lamps_up(1, "webcam".to_owned());
        assert_eq!(game.player_name(10), Some("Peter"));
        assert_eq!(game.team_name(9), Some("Belmont A"));
        assert_eq!(game.player_name(14), Some("Allen"));
        assert_eq!(game.team_name(18), Some("Winston Churchill"));
    }
}
