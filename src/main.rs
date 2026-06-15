// Release builds are GUI-subsystem apps so launching the window never flashes a
// console. --cli reattaches to the launching terminal (see run_cli).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Buzzur — lockout buzzer system for PlayStation Buzz! USB controllers
//! and DragonRise arcade-button USB encoders.
//!
//! Three modes (cycle with M):
//!  - LOCKOUT (classic quizbowl): first buzzer wins, lamp lights, chime
//!    plays, everyone else is locked out until the moderator resets.
//!  - QUEUE: every buzz is queued in arrival order. The player at the front
//!    is "up" (solid lamp); waiting players' lamps pulse N blinks for queue
//!    position N. Reset advances to the next player. A player can withdraw
//!    by pressing any colored button on their own handset.
//!  - CHECK: no lockout. Each press plays the unit's chime and speaks the
//!    button's player number aloud, so you can confirm the mapping on
//!    controllers (like arcade buttons) whose lights can't be driven.
//!
//! Each Buzz unit gets its own two-note chime so multi-unit rooms can hear
//! which bank of players rang in. Units hot-plug: plug in (or replug) at any
//! time and they are picked up within a couple of seconds.

use std::collections::HashSet;
use std::f32::consts::PI;
use std::ffi::CString;
use std::io::{self, Write as _};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use eframe::egui::{self, Color32, RichText};
use hidapi::{HidApi, HidDevice};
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
}

/// How many distinct player numbers a unit reserves. A Buzz set is always 4
/// handsets; the DragonRise encoder reports up to 12 buttons, each of which
/// becomes its own player.
fn capacity(kind: UnitKind) -> usize {
    match kind {
        UnitKind::Buzz => 4,
        UnitKind::Arcade => 12,
    }
}

const SAMPLE_RATE: u32 = 44_100;
const PADS_PER_DEVICE: usize = 4;
const HOTPLUG_POLL: Duration = Duration::from_millis(1500);
const LED_TICK: Duration = Duration::from_millis(40);

enum AppEvent {
    Buzz { slot: usize, pad: usize },
    ColorPress { slot: usize, pad: usize },
    DeviceFound { dev: HidDevice, path: CString, kind: UnitKind },
    DeviceLost { slot: usize, path: CString },
    Reset,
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
}

struct Game {
    units: Vec<BuzzUnit>,
    last_leds: Vec<[bool; PADS_PER_DEVICE]>,
    chimes: Vec<Vec<f32>>, // per slot, so each unit has its own voice
    blip: Vec<f32>,
    audio: Option<(OutputStream, OutputStreamHandle)>,
    mode: Mode,
    announce: bool, // speak the buzzed-in player number aloud
    locked: Option<(usize, usize)>,
    queue: Vec<(usize, usize)>,
    last_check: Option<(usize, usize)>, // last button pressed in check mode
    epoch: Instant,
    event_tx: Sender<AppEvent>,
    open_paths: Arc<Mutex<HashSet<CString>>>,
}

fn main() -> eframe::Result<()> {
    let selftest = std::env::args().any(|a| a == "--selftest");
    let cli = std::env::args().any(|a| a == "--cli");
    let start_in_queue = std::env::args().any(|a| a == "--queue");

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

    if selftest {
        run_selftest(&event_rx, &mut game);
        return Ok(());
    }
    if cli {
        run_cli(event_rx, event_tx, game);
        return Ok(());
    }

    // Small always-on-top window so it can share the screen with the packet.
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([300.0, 380.0])
            .with_min_inner_size([240.0, 280.0])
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
            }))
        }),
    )
}

fn run_cli(event_rx: Receiver<AppEvent>, event_tx: Sender<AppEvent>, mut game: Game) {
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
    say("Buzzer to ring in. Moderator: SPACE/ENTER = reset/next, M = mode, A = announce, Q = quit.");
    say("M cycles modes: Lockout -> Queue -> Check. A toggles spoken player number.");
    say("Queue mode: lamps pulse N blinks = position N; a colored button withdraws you.");
    say("Check mode: each press speaks its player number aloud (no lockout).");
    say("Controllers (Buzz sets and arcade encoders) are detected automatically.");
    say("");
    say(&format!("Mode: {}", game.mode_name()));
    say("READY — waiting for a buzz...");

    loop {
        match event_rx.recv_timeout(LED_TICK) {
            Ok(AppEvent::Quit) => break,
            Ok(ev) => game.handle(ev),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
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
            announce: true,
            locked: None,
            queue: Vec::new(),
            last_check: None,
            epoch: Instant::now(),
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

    fn handle(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::DeviceFound { dev, path, kind } => self.on_found(dev, path, kind),
            AppEvent::DeviceLost { slot, path } => self.on_lost(slot, path),
            AppEvent::Buzz { slot, pad } => self.on_buzz(slot, pad),
            AppEvent::ColorPress { slot, pad } => self.on_color(slot, pad),
            AppEvent::Reset => self.on_reset(),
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

    /// Speaks the buzzed-in player number, number-first ("5 Player") so the
    /// digit is heard immediately. No-op when announcing is turned off.
    fn announce_num(&self, n: usize) {
        if self.announce {
            speak(&format!("{n} Player"));
        }
    }

    /// Reuses the slot (and player numbers) of a previously disconnected
    /// unit of the same kind when possible, so a replug doesn't renumber
    /// anyone; otherwise appends a fresh, non-overlapping number range.
    fn on_found(&mut self, dev: HidDevice, path: CString, kind: UnitKind) {
        let pads = capacity(kind);
        let reuse = self.units.iter().position(|u| !u.alive && u.kind == kind);
        let slot = reuse.unwrap_or(self.units.len());
        let base = match reuse {
            Some(s) => self.units[s].base,
            None => self.units.iter().map(|u| u.base + u.pads).max().unwrap_or(0),
        };
        let (led_tx, led_rx) = mpsc::channel();
        thread::spawn({
            let tx = self.event_tx.clone();
            move || device_thread(dev, slot, path, kind, tx, led_rx)
        });
        let unit = BuzzUnit {
            led_tx,
            alive: true,
            kind,
            base,
            pads,
        };
        if slot == self.units.len() {
            self.units.push(unit);
            self.last_leds.push([false; PADS_PER_DEVICE]);
            self.chimes.push(make_chime(slot));
        } else {
            self.units[slot] = unit;
            self.last_leds[slot] = [false; PADS_PER_DEVICE];
        }
        let name = match kind {
            UnitKind::Buzz => "Buzz unit",
            UnitKind::Arcade => "Arcade encoder",
        };
        say(&format!(
            "[+] {name} connected — players {}-{} ready.",
            base + 1,
            base + pads
        ));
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
                    ">>> PLAYER {n} buzzed in! <<<   (others locked out — SPACE to reset)"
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
                    say(&format!(">>> PLAYER {n} is up! <<<   (SPACE = next)"));
                } else {
                    self.play_blip();
                    say(&format!(
                        "    Player {n} queued at #{}.",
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
                say(&format!("    Buzzer check — PLAYER {n}"));
            }
        }
    }

    /// In queue mode, any colored button withdraws that handset's buzz.
    fn on_color(&mut self, slot: usize, pad: usize) {
        if self.mode != Mode::Queue {
            return;
        }
        let Some(pos) = self.queue.iter().position(|&e| e == (slot, pad)) else {
            return;
        };
        self.queue.remove(pos);
        say(&format!(
            "    Player {} withdrew their buzz.",
            self.player_num(slot, pad)
        ));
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

    fn announce_front(&mut self) {
        match self.queue.first() {
            Some(&(slot, pad)) => {
                let n = self.player_num(slot, pad);
                self.play_chime(slot);
                self.announce_num(n);
                say(&format!(
                    ">>> PLAYER {n} is up! <<<   ({} waiting)",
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
    /// frames that changed. Waiting players in queue mode pulse N blinks
    /// per cycle, where N is how many resets until they're up.
    fn tick_leds(&mut self) {
        let t_ms = self.epoch.elapsed().as_millis() as u64;
        for (i, unit) in self.units.iter().enumerate() {
            // Arcade encoders have no software-drivable LEDs and report more
            // than PADS_PER_DEVICE buttons, so skip them entirely.
            if !unit.alive || unit.kind == UnitKind::Arcade {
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
                    for (pos, &(s, p)) in self.queue.iter().enumerate() {
                        if s == i {
                            leds[p] = pos == 0 || pulse_on(pos, t_ms);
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
}

fn player_color(n: usize) -> Color32 {
    const PALETTE: [Color32; 8] = [
        Color32::from_rgb(0xe5, 0x39, 0x35), // red
        Color32::from_rgb(0x1e, 0x88, 0xe5), // blue
        Color32::from_rgb(0x43, 0xa0, 0x47), // green
        Color32::from_rgb(0xfb, 0x8c, 0x00), // orange
        Color32::from_rgb(0x8e, 0x24, 0xaa), // purple
        Color32::from_rgb(0x00, 0xac, 0xc1), // cyan
        Color32::from_rgb(0xfd, 0xd8, 0x35), // yellow
        Color32::from_rgb(0xd8, 0x1b, 0x60), // pink
    ];
    PALETTE[(n - 1) % PALETTE.len()]
}

fn banner(ui: &mut egui::Ui, big: &str, color: Color32, sub: &str) {
    egui::Frame::none()
        .fill(color.gamma_multiply(0.18))
        .rounding(8.0)
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.label(RichText::new(big).size(40.0).strong().color(color));
                ui.label(RichText::new(sub).size(12.0));
            });
        });
}

impl eframe::App for GuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(ev) = self.event_rx.try_recv() {
            match ev {
                AppEvent::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                ev => self.game.handle(ev),
            }
        }
        self.game.tick_leds();

        // Same shortcuts as the CLI: Space/Enter/R reset, M toggles mode.
        if ctx.input(|i| {
            i.key_pressed(egui::Key::Space)
                || i.key_pressed(egui::Key::Enter)
                || i.key_pressed(egui::Key::R)
        }) {
            self.game.on_reset();
        }
        if ctx.input(|i| i.key_pressed(egui::Key::M)) {
            self.game.on_toggle();
        }

        egui::TopBottomPanel::top("menu").show(ctx, |ui| {
            egui::menu::bar(ui, |ui| {
                if ui.button("About").clicked() {
                    self.show_about = !self.show_about;
                }
            });
        });
        if self.show_about {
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
                    ui.label("Questions: bentley.michael.j@gmail.com");
                    ui.horizontal(|ui| {
                        ui.label("Updates:");
                        ui.hyperlink_to("www.doc-ent.com", "https://www.doc-ent.com");
                    });
                });
        }

        let t_ms = self.game.epoch.elapsed().as_millis() as u64;
        egui::CentralPanel::default().show(ctx, |ui| {
            let green = Color32::from_rgb(0x43, 0xa0, 0x47);
            match self.game.mode {
                Mode::Lockout => match self.game.locked {
                    Some((s, p)) => {
                        let n = self.game.player_num(s, p);
                        banner(ui, &format!("PLAYER {n}"), player_color(n), "others locked out");
                    }
                    None => banner(ui, "READY", green, "waiting for a buzz"),
                },
                Mode::Queue => match self.game.queue.first() {
                    Some(&(s, p)) => {
                        let n = self.game.player_num(s, p);
                        let waiting = self.game.queue.len() - 1;
                        banner(
                            ui,
                            &format!("PLAYER {n}"),
                            player_color(n),
                            &format!("{waiting} waiting"),
                        );
                    }
                    None => banner(ui, "READY", green, "queue empty"),
                },
                Mode::Check => match self.game.last_check {
                    Some((s, p)) => {
                        let n = self.game.player_num(s, p);
                        banner(ui, &format!("PLAYER {n}"), player_color(n), "buzzer check");
                    }
                    None => banner(ui, "CHECK", green, "press each buzzer to hear its number"),
                },
            }
            ui.add_space(6.0);

            // In queue mode, list waiting players; each row brightens in sync
            // with that player's pulsing lamp.
            if self.game.mode == Mode::Queue {
                for (pos, &(s, p)) in self.game.queue.iter().enumerate().skip(1) {
                    let n = self.game.player_num(s, p);
                    let text = RichText::new(format!("{pos}.  Player {n}")).size(16.0);
                    ui.label(if pulse_on(pos, t_ms) {
                        text.strong().color(player_color(n))
                    } else {
                        text.weak()
                    });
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
                if ui
                    .add_sized(
                        [ui.available_width(), 36.0],
                        egui::Button::new(RichText::new(reset_label).size(16.0)),
                    )
                    .clicked()
                {
                    self.game.on_reset();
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
            ui.checkbox(&mut self.game.announce, "Announce player number");
            if ui.checkbox(&mut self.stay_on_top, "Stay on top").changed() {
                let level = if self.stay_on_top {
                    egui::WindowLevel::AlwaysOnTop
                } else {
                    egui::WindowLevel::Normal
                };
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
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
            let footer = if buzz_n + arcade_n == 0 {
                "No controllers detected — plug in a receiver or encoder.".to_owned()
            } else {
                let mut parts = Vec::new();
                if buzz_n > 0 {
                    parts.push(format!("{buzz_n} Buzz"));
                }
                if arcade_n > 0 {
                    parts.push(format!("{arcade_n} arcade"));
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

        // Steady tick: drives lamp pulses and catches buzzes promptly even
        // when the window has no input focus.
        ctx.request_repaint_after(LED_TICK);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.game.shutdown();
    }
}

/// Blink pattern for queue position `pos` (1 = next up): `pos` blinks of
/// 300 ms on / 300 ms off, then an 800 ms gap so the count is readable.
fn pulse_on(pos: usize, t_ms: u64) -> bool {
    let blinks = pos as u64;
    let period = blinks * 600 + 800;
    let phase = t_ms % period;
    phase < blinks * 600 && phase % 600 < 300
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
                    events.push(AppEvent::Buzz { slot, pad });
                } else if group & 0x1e != 0 {
                    events.push(AppEvent::ColorPress { slot, pad });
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
                    events.push(AppEvent::Buzz { slot, pad: bit });
                }
            }
        }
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
            _ => continue,
        };
        if tx.send(event).is_err() {
            return;
        }
    }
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

/// Speaks text aloud via Windows SAPI — used by buzzer-check mode to read out
/// each button's player number. Spawned detached so it never blocks a buzz.
/// The text is sanitized to alphanumerics and spaces (no shell injection).
fn speak(text: &str) {
    let safe: String = text
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ')
        .collect();
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = format!("(New-Object -ComObject SAPI.SPVoice).Speak('{safe}')");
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
