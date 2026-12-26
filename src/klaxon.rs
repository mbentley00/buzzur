//! Plays in-person buzzers in a room of Klaxon, the online buzzer
//! (klaxonbuzz.com).
//!
//! Every buzzer joins the room as a player of its own, over the same Socket.IO
//! connection a browser would use, so Klaxon's rosters, lockouts and ordering by
//! press time all apply to it unchanged. One more connection watches the room as
//! a spectator, to follow its roster and to know when the buzzer is cleared.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::roster::Team;

const DEFAULT_SERVER: &str = "https://klaxonbuzz.com";
const NETWORK_TIMEOUT: Duration = Duration::from_secs(8);
/// The server pings every ten seconds; this much silence means it's gone.
const SILENCE_LIMIT: Duration = Duration::from_secs(25);
/// How long incoming messages may wait. Buzzes go out at once regardless.
const POLL: Duration = Duration::from_millis(10);
/// A press that couldn't be sent within this belongs to a moment that's over.
const STALE_PRESS: Duration = Duration::from_millis(1500);
const CLOCK_EVERY: Duration = Duration::from_secs(20);
const CLOCK_SAMPLES: usize = 6;

/// Which room, on which server.
#[derive(Clone, Debug, PartialEq)]
pub struct Room {
    pub server: String,
    pub code: String,
}

impl Room {
    /// Reads a room code, or any link to the room. Anything after the code in a
    /// link, such as a moderator's key, is dropped.
    pub fn parse(text: &str) -> Result<Room, String> {
        let text = text.trim();
        let text = text.split(['?', '#']).next().unwrap_or("").trim_end_matches('/');
        let (scheme, rest) = match text.split_once("://") {
            Some((scheme, rest)) => (scheme.to_lowercase(), rest),
            None => ("https".to_owned(), text),
        };
        let (server, path) = match rest.split_once('/') {
            Some((host, path)) => (format!("{scheme}://{}", host.to_lowercase()), path),
            None => (DEFAULT_SERVER.to_owned(), rest),
        };
        let code = path
            .strip_prefix("r/")
            .unwrap_or(path)
            .split('/')
            .next()
            .unwrap_or("")
            .to_uppercase();
        let looks_right = (4..=5).contains(&code.len()) && code.chars().all(|c| c.is_ascii_alphanumeric());
        if !looks_right || !matches!(scheme.as_str(), "http" | "https") {
            return Err("Enter the room's 4-letter code, or paste its link.".to_owned());
        }
        Ok(Room { server, code })
    }

    /// The room as someone would type it.
    pub fn link(&self) -> String {
        if self.server == DEFAULT_SERVER {
            self.code.clone()
        } else {
            format!("{}/r/{}", self.server, self.code)
        }
    }
}

/// What's kept between runs.
pub struct Saved {
    /// Makes this computer's buzzers the same players when they come back. It's
    /// what proves who they are to the server, so it's never shown.
    secret: String,
    pub room: String,
    /// Seat the teams of the game being scored in the room's MODAQ.
    pub seat_game: bool,
}

impl Saved {
    fn path() -> Option<PathBuf> {
        Some(crate::config_dir()?.join("klaxon.json"))
    }

    pub fn load() -> Saved {
        let saved: Option<Value> = Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|text| serde_json::from_str(&text).ok());
        let field = |key: &str| {
            let text = saved.as_ref()?.get(key)?.as_str()?;
            (!text.is_empty()).then(|| text.to_owned())
        };
        Saved {
            secret: field("secret").unwrap_or_else(random_secret),
            room: field("room").unwrap_or_default(),
            seat_game: saved.as_ref().and_then(|s| s["seat_game"].as_bool()).unwrap_or(true),
        }
    }

    /// If this fails, the buzzers just join as new players next time.
    pub fn save(&self) {
        if let Some(path) = Self::path() {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, json!({"secret": self.secret, "room": self.room, "seat_game": self.seat_game}).to_string());
        }
    }
}

/// 128 bits out of the randomly keyed hasher the standard library seeds.
fn random_secret() -> String {
    let part = || {
        let mut hasher = std::hash::RandomState::new().build_hasher();
        hasher.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        hasher.finish()
    };
    format!("{:016x}{:016x}", part(), part())
}

/// A buzzer that could play, as the game sees it now.
#[derive(Clone, PartialEq)]
pub struct Buzzer {
    pub number: usize,
    /// The player on it, or what the buzzer itself is called.
    pub name: String,
    /// Set when a player from the roster is on it.
    pub team: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Press {
    Buzz(Instant),
    Withdraw,
    /// Pressed to check it, which only shows that somebody has it.
    Check,
}

/// Where one connection has got to.
#[derive(Clone, Debug, PartialEq)]
enum Status {
    Connecting,
    /// In the room, as the member with this id.
    In { member: String },
    /// Waiting for the moderator to let them in.
    Asked { member: String },
    /// Given up, with why.
    Refused(String),
}

/// How the room treats one of its members.
#[derive(Clone, Copy, PartialEq)]
enum Standing {
    Playing,
    NextGame,
    NotInLineup,
}

#[derive(Default)]
struct RoomState {
    name: String,
    /// Known once the server has described the room.
    known: bool,
    roster_required: bool,
    team_required: bool,
    teams: Vec<(String, Vec<String>)>,
    /// The teams in the moderator's MODAQ game, once it has started.
    game: Vec<(String, Vec<String>)>,
    /// Whether the room keeps score in MODAQ.
    modaq: bool,
    cycle: Option<u64>,
    /// Who has the floor, by member id and name.
    first: Option<(String, String)>,
    members: HashMap<String, Standing>,
    ended: bool,
}

/// How a buzzer is doing, for the window.
pub struct Line {
    pub number: usize,
    pub name: String,
    pub text: String,
    pub ready: bool,
    /// Something the moderator has to sort out.
    pub problem: bool,
}

/// A room being played in. Dropping it leaves.
pub struct Link {
    pub room: Room,
    secret: String,
    state: Arc<Mutex<RoomState>>,
    watcher: Connection,
    seats: HashMap<usize, (Buzzer, Connection)>,
    buzzers: Vec<Buzzer>,
    /// Buzzers without a player that somebody has pressed.
    pressed: HashSet<usize>,
    cycle: Option<u64>,
}

impl Link {
    pub fn open(room: Room, saved: &mut Saved) -> Link {
        saved.room = room.link();
        saved.save();
        let state = Arc::new(Mutex::new(RoomState::default()));
        let who = Who {
            secret: format!("buzzur-{}-watcher", saved.secret),
            name: "Buzzur".to_owned(),
            team: None,
            role: "spectator",
        };
        let watcher = Connection::open(room.clone(), who, Arc::clone(&state));
        Link {
            room,
            secret: saved.secret.clone(),
            state,
            watcher,
            seats: HashMap::new(),
            buzzers: Vec::new(),
            pressed: HashSet::new(),
            cycle: None,
        }
    }

    /// Brings the connections in line with the buzzers there are and who's on
    /// them. Returns true when the room's buzzer has been cleared since.
    pub fn sync(&mut self, buzzers: Vec<Buzzer>) -> bool {
        let state = self.state.lock().unwrap();
        let (known, roster_required, cycle) = (state.known, state.roster_required, state.cycle);
        drop(state);
        let wanted = |b: &Buzzer, pressed: &HashSet<usize>| {
            b.team.is_some() || (!roster_required && pressed.contains(&b.number))
        };
        self.seats
            .retain(|_, (seat, _)| buzzers.contains(seat) && wanted(seat, &self.pressed));
        if known {
            for buzzer in &buzzers {
                if self.seats.contains_key(&buzzer.number) || !wanted(buzzer, &self.pressed) {
                    continue;
                }
                let team = buzzer.team.as_deref().unwrap_or("");
                let who = Who {
                    secret: format!("buzzur-{}-{team}-{}", self.secret, buzzer.name),
                    name: buzzer.name.clone(),
                    team: buzzer.team.clone(),
                    role: "player",
                };
                let connection = Connection::open(self.room.clone(), who, Arc::clone(&self.state));
                self.seats.insert(buzzer.number, (buzzer.clone(), connection));
            }
        }
        self.buzzers = buzzers;
        let before = std::mem::replace(&mut self.cycle, cycle);
        before.is_some() && before != cycle
    }

    pub fn press(&mut self, number: usize, press: Press) {
        // A buzzer nobody is seated on joins when it's first pressed.
        if press != Press::Withdraw && self.pressed.insert(number) && !self.seats.contains_key(&number) {
            self.sync(self.buzzers.clone());
        }
        if let Some((_, connection)) = self.seats.get(&number) {
            let _ = connection.presses.send(press);
        }
    }

    /// The room as a whole, in words, and whether that's a problem.
    pub fn status(&self) -> (String, bool) {
        let state = self.state.lock().unwrap();
        match &*self.watcher.status.lock().unwrap() {
            Status::Refused(why) => (why.clone(), true),
            Status::Connecting if state.cycle.is_some() => ("Connection lost. Trying again…".to_owned(), true),
            Status::Connecting => (format!("Connecting to room {}…", self.room.code), false),
            _ if state.ended => ("This game is over.".to_owned(), true),
            _ => {
                let name = if state.name.is_empty() { &self.room.code } else { &state.name };
                (format!("In room {} ({name}).", self.room.code), false)
            }
        }
    }

    /// Who has the floor in the room.
    pub fn first(&self) -> Option<String> {
        Some(self.state.lock().unwrap().first.as_ref()?.1.clone())
    }

    /// The room's name and teams, once it has some.
    pub fn roster(&self) -> Option<(String, Vec<Team>)> {
        let state = self.state.lock().unwrap();
        let teams = as_teams(&state.teams);
        (!teams.is_empty()).then(|| (state.name.clone(), teams))
    }

    /// The teams in the MODAQ game being scored in the room. MODAQ gives a buzz
    /// to the player who has the same name and team as whoever buzzed.
    pub fn game(&self) -> Option<Vec<Team>> {
        let teams = as_teams(&self.state.lock().unwrap().game);
        (!teams.is_empty()).then_some(teams)
    }

    /// Whether the room keeps score in MODAQ, once that's known.
    pub fn uses_modaq(&self) -> Option<bool> {
        let state = self.state.lock().unwrap();
        state.cycle.map(|_| state.modaq)
    }

    pub fn lines(&self) -> Vec<Line> {
        let state = self.state.lock().unwrap();
        self.buzzers
            .iter()
            .map(|buzzer| {
                let status = self.seats.get(&buzzer.number).map(|(_, c)| c.status.lock().unwrap().clone());
                let (text, ready, problem) = match status {
                    None if state.roster_required && buzzer.team.is_none() => {
                        ("choose their player in Roster".to_owned(), false, false)
                    }
                    None if buzzer.team.is_none() => ("press it once to add it".to_owned(), false, false),
                    None | Some(Status::Connecting) => ("joining…".to_owned(), false, false),
                    Some(Status::Refused(why)) => (why, false, true),
                    Some(Status::Asked { .. }) => ("waiting for the moderator to let them in".to_owned(), false, true),
                    Some(Status::In { member }) => match state.members.get(&member) {
                        Some(Standing::NextGame) => ("in for the next game".to_owned(), false, false),
                        Some(Standing::NotInLineup) => ("not in the moderator's lineup".to_owned(), false, true),
                        _ => ("ready".to_owned(), true, false),
                    },
                };
                Line { number: buzzer.number, name: buzzer.name.clone(), text, ready, problem }
            })
            .collect()
    }

    /// Tries again for the buzzers that were turned away.
    pub fn retry(&mut self) {
        self.seats
            .retain(|_, (_, c)| !matches!(*c.status.lock().unwrap(), Status::Refused(_)));
    }
}

fn as_teams(list: &[(String, Vec<String>)]) -> Vec<Team> {
    list.iter()
        .map(|(name, players)| Team { name: name.clone(), players: players.clone() })
        .collect()
}

/// Who a connection joins as.
struct Who {
    secret: String,
    name: String,
    team: Option<String>,
    role: &'static str,
}

struct Connection {
    /// Dropping this ends the connection.
    presses: Sender<Press>,
    status: Arc<Mutex<Status>>,
}

impl Connection {
    fn open(room: Room, who: Who, state: Arc<Mutex<RoomState>>) -> Connection {
        let (presses, inbox) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::Connecting));
        thread::spawn({
            let status = Arc::clone(&status);
            move || keep_connected(room, who, state, inbox, status)
        });
        Connection { presses, status }
    }
}

/// Why a session ended.
enum End {
    /// Nobody wants it any more.
    Left,
    /// The room won't have this player, so there's no use in trying again.
    Refused(String),
    Lost,
}

fn keep_connected(room: Room, who: Who, state: Arc<Mutex<RoomState>>, inbox: Receiver<Press>, status: Arc<Mutex<Status>>) {
    let mut held = None;
    let mut failures = 0;
    loop {
        let started = Instant::now();
        let end = session(&room, &who, &state, &inbox, &status, &mut held);
        match end {
            End::Left => return,
            End::Refused(why) => {
                *status.lock().unwrap() = Status::Refused(why);
                // Until it's dropped, or tried again as a new connection.
                while inbox.recv().is_ok() {}
                return;
            }
            End::Lost => *status.lock().unwrap() = Status::Connecting,
        }
        failures = if started.elapsed() > Duration::from_secs(30) { 0 } else { failures + 1 };
        let wait = Instant::now() + Duration::from_millis(500) * (1 << failures.min(4));
        while let Some(left) = wait.checked_duration_since(Instant::now()) {
            match inbox.recv_timeout(left) {
                Ok(Press::Buzz(at)) => held = Some(at),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

fn connect(server: &str) -> Result<(Socket, TcpStream), String> {
    let (secure, host) = match server.split_once("://") {
        Some(("http", host)) => (false, host),
        Some((_, host)) => (true, host),
        None => (true, server),
    };
    let address = if host.contains(':') {
        host.to_owned()
    } else {
        format!("{host}:{}", if secure { 443 } else { 80 })
    };
    let mut failure = "no address found".to_owned();
    for address in address.to_socket_addrs().map_err(|e| e.to_string())? {
        let tcp = match TcpStream::connect_timeout(&address, NETWORK_TIMEOUT) {
            Ok(tcp) => tcp,
            Err(e) => {
                failure = e.to_string();
                continue;
            }
        };
        let setup = || -> io::Result<TcpStream> {
            tcp.set_nodelay(true)?;
            tcp.set_read_timeout(Some(NETWORK_TIMEOUT))?;
            tcp.set_write_timeout(Some(NETWORK_TIMEOUT))?;
            tcp.try_clone()
        };
        let handle = setup().map_err(|e| e.to_string())?;
        let url = format!("{}://{host}/socket.io/?EIO=4&transport=websocket", if secure { "wss" } else { "ws" });
        let (socket, _) = tungstenite::client_tls(url, tcp).map_err(|e| e.to_string())?;
        // From here on nothing waits on the network.
        handle.set_nonblocking(true).map_err(|e| e.to_string())?;
        return Ok((socket, handle));
    }
    Err(failure)
}

/// The server's clock against ours, from round trips.
#[derive(Default)]
struct Clock {
    /// Round trip, and the server's milliseconds at `epoch`.
    samples: Vec<(Duration, f64)>,
}

impl Clock {
    fn add(&mut self, epoch: Instant, sent: Instant, received: Instant, server_ms: f64) {
        let trip = received - sent;
        let middle = sent + trip / 2;
        if self.samples.len() == CLOCK_SAMPLES {
            self.samples.remove(0);
        }
        self.samples.push((trip, server_ms - (middle - epoch).as_secs_f64() * 1000.0));
    }

    /// The server's time at a moment here, by the least delayed round trip.
    fn at(&self, epoch: Instant, moment: Instant) -> Option<f64> {
        let (_, base) = self.samples.iter().min_by_key(|(trip, _)| *trip)?;
        Some(base + moment.saturating_duration_since(epoch).as_secs_f64() * 1000.0)
    }
}

/// A Socket.IO packet the server sent, inside its Engine.IO message.
#[derive(Debug, PartialEq)]
enum Packet<'a> {
    /// The transport is open.
    Open,
    Ping,
    Connected,
    Closed,
    Event { id: Option<u64>, name: &'a str, body: &'a str },
    Ack { id: u64, body: &'a str },
    Other,
}

fn read_packet(text: &str) -> Packet<'_> {
    let numbered = |rest: &'_ str| {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        (rest[..digits].parse::<u64>().ok(), digits)
    };
    match text.as_bytes() {
        [b'0', ..] => Packet::Open,
        [b'1', ..] | [b'4', b'1' | b'4', ..] => Packet::Closed,
        [b'2', ..] => Packet::Ping,
        [b'4', b'0', ..] => Packet::Connected,
        [b'4', b'2', ..] => {
            let (id, digits) = numbered(&text[2..]);
            let body = &text[2 + digits..];
            let name = body.strip_prefix("[\"").and_then(|b| b.split('"').next()).unwrap_or("");
            Packet::Event { id, name, body }
        }
        [b'4', b'3', ..] => match numbered(&text[2..]) {
            (Some(id), digits) => Packet::Ack { id, body: &text[2 + digits..] },
            _ => Packet::Other,
        },
        _ => Packet::Other,
    }
}

fn session(
    room: &Room,
    who: &Who,
    state: &Mutex<RoomState>,
    inbox: &Receiver<Press>,
    status: &Mutex<Status>,
    held: &mut Option<Instant>,
) -> End {
    let watching = who.role == "spectator";
    if watching {
        match describe(room) {
            Ok(Some(info)) => take_description(&info, &mut state.lock().unwrap()),
            Ok(None) => return End::Refused(format!("There's no room {}. Check the code.", room.code)),
            Err(_) => return End::Lost,
        }
    }
    let Ok((mut socket, _handle)) = connect(&room.server) else {
        return End::Lost;
    };

    let epoch = Instant::now();
    let mut clock = Clock::default();
    let mut waiting: HashMap<u64, (bool, Instant)> = HashMap::new(); // ack id -> (is a join, sent)
    let mut next_id = 0;
    let mut heard = Instant::now();
    let mut next_clock = None;
    let mut joined = false;
    // Set to join again, as whoever the moderator said this is.
    let mut join: Option<(String, Option<String>)> = None;

    loop {
        // Waiting here means a press goes out the moment it's made.
        let press = match inbox.recv_timeout(POLL) {
            Ok(press) => Some(press),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                // A buzzer that had nobody on it, like "Red 2", is of no more
                // use in the room's list, unless its buzz is being judged. A
                // player stays listed: they may be coming back on another one.
                let first = state.lock().unwrap().first.as_ref().map(|(id, _)| id.clone());
                let buzzing = matches!(&*status.lock().unwrap(), Status::In { member } if first.as_ref() == Some(member));
                if joined && !watching && who.team.is_none() && !buzzing {
                    let _ = socket.send(Message::text("42[\"leave_game\",{}]"));
                }
                let _ = socket.send(Message::text("41"));
                let _ = socket.close(None);
                let _ = socket.flush();
                return End::Left;
            }
        };
        let mut outgoing: Vec<String> = Vec::new();
        match press {
            Some(Press::Buzz(at)) => *held = Some(at),
            Some(Press::Withdraw) if joined => outgoing.push("42[\"withdraw\",{}]".to_owned()),
            _ => {}
        }

        loop {
            let message = match socket.read() {
                Ok(Message::Text(text)) => text,
                Ok(Message::Close(_)) => return End::Lost,
                Ok(_) => continue,
                Err(tungstenite::Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return End::Lost,
            };
            heard = Instant::now();
            match read_packet(&message) {
                Packet::Open => outgoing.push("40".to_owned()),
                Packet::Ping => outgoing.push("3".to_owned()),
                Packet::Connected => join = Some((who.name.clone(), who.team.clone())),
                Packet::Closed => return End::Lost,
                Packet::Event { id: Some(id), name: "srv_ping" | "rtt_echo", .. } => outgoing.push(format!("43{id}[]")),
                Packet::Event { name: "state", body, .. } if watching => {
                    if let Ok(body) = serde_json::from_str::<Value>(body) {
                        let changed = take_state(&body[1], &mut state.lock().unwrap());
                        if changed {
                            // The teams on offer come with the description.
                            if let Ok(Some(info)) = describe(room) {
                                take_description(&info, &mut state.lock().unwrap());
                            }
                        }
                    }
                }
                Packet::Event { name: "join_approved", body, .. } => {
                    if let Ok(body) = serde_json::from_str::<Value>(body) {
                        let text = |key: &str| body[1][key].as_str().map(str::to_owned);
                        join = Some((text("player").unwrap_or_else(|| who.name.clone()), text("team").or_else(|| who.team.clone())));
                    }
                }
                Packet::Event { name: "kicked", .. } => {
                    return End::Refused("removed from the room".to_owned());
                }
                Packet::Ack { id, body } => {
                    let Some((is_join, sent)) = waiting.remove(&id) else { continue };
                    let reply: Value = serde_json::from_str(body).unwrap_or_default();
                    let reply = &reply[0];
                    if let Some(server_ms) = reply["serverTime"].as_f64() {
                        clock.add(epoch, sent, heard, server_ms);
                    }
                    if !is_join {
                        continue;
                    }
                    if let Some(error) = reply["error"].as_str() {
                        return match error {
                            "server_error" => End::Lost,
                            _ => End::Refused(refusal(error, &who.name)),
                        };
                    }
                    let member = reply["playerId"].as_str().unwrap_or("").to_owned();
                    if watching {
                        take_state(&reply["state"], &mut state.lock().unwrap());
                    }
                    joined = reply["role"] != "pending";
                    *status.lock().unwrap() = if joined { Status::In { member } } else { Status::Asked { member } };
                    next_clock = Some(heard);
                }
                _ => {}
            }
        }

        let mut ask = |event: &str, body: Value, is_join: bool| {
            next_id += 1;
            waiting.insert(next_id, (is_join, Instant::now()));
            format!("42{next_id}{}", json!([event, body]))
        };
        if let Some((name, team)) = join.take() {
            let state = state.lock().unwrap();
            let on_roster = team.as_ref().is_some_and(|team| {
                state.teams.iter().any(|(t, players)| t == team && players.contains(&name))
            });
            let mut body = json!({
                "roomCode": room.code, "playerId": who.secret, "name": name, "role": who.role,
            });
            if let Some(team) = team {
                body["team"] = json!(team);
                if on_roster {
                    body["rosterTeam"] = json!(team);
                    body["rosterPlayer"] = json!(name);
                }
            } else if state.team_required {
                body["team"] = json!("In person");
            }
            outgoing.push(ask("join", body, true));
        }
        if next_clock.is_some_and(|due| Instant::now() >= due) {
            outgoing.push(ask("clock_sync", Value::Null, false));
            let quick = clock.samples.len() < CLOCK_SAMPLES;
            next_clock = Some(Instant::now() + if quick { Duration::from_millis(100) } else { CLOCK_EVERY });
        }
        if joined {
            if let Some(at) = held.take().filter(|at| at.elapsed() < STALE_PRESS) {
                let body = match clock.at(epoch, at) {
                    Some(ms) => json!({ "pressServerTime": ms }),
                    None => json!({}),
                };
                // Ahead of anything else.
                outgoing.insert(0, format!("42{}", json!(["buzz", body])));
            }
        }
        for text in outgoing {
            if !sent(socket.send(Message::text(text))) {
                return End::Lost;
            }
        }
        if !sent(socket.flush()) || heard.elapsed() > SILENCE_LIMIT {
            return End::Lost;
        }
    }
}

/// Whether a write went through, or will once the network takes it.
fn sent(result: tungstenite::Result<()>) -> bool {
    match result {
        Err(tungstenite::Error::Io(e)) => e.kind() == io::ErrorKind::WouldBlock,
        other => other.is_ok(),
    }
}

fn refusal(error: &str, name: &str) -> String {
    match error {
        "no_room" => "there's no such room".to_owned(),
        "game_ended" => "this game is over".to_owned(),
        "room_full" => "the room is full".to_owned(),
        "name_taken" => format!("{name} is already in the room: remove them there, then try again"),
        "full_name_required" => "this room needs a first and last name".to_owned(),
        "team_not_in_tournament" => "their team isn't in this tournament".to_owned(),
        other => format!("couldn't join ({})", other.replace('_', " ")),
    }
}

/// Asks the server about the room. None when there's no such room.
fn describe(room: &Room) -> Result<Option<Value>, String> {
    let tls = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
    let agent = ureq::AgentBuilder::new().tls_connector(Arc::new(tls)).timeout(NETWORK_TIMEOUT).build();
    match agent.get(&format!("{}/api/rooms/{}", room.server, room.code)).call() {
        Ok(reply) => {
            let text = reply.into_string().map_err(|e| e.to_string())?;
            serde_json::from_str(&text).map(Some).map_err(|e| e.to_string())
        }
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn take_description(info: &Value, state: &mut RoomState) {
    state.known = true;
    state.name = info["name"].as_str().unwrap_or("").to_owned();
    state.roster_required = info["rosterRequired"] == true;
    state.team_required = info["requireTeam"] == true;
    let teams = read_teams(&info["roster"]["teams"]);
    if !teams.is_empty() {
        state.teams = teams;
    }
}

/// Takes in the room's broadcast state. Returns whether its teams changed.
fn take_state(sent: &Value, state: &mut RoomState) -> bool {
    let mut changed = false;
    // Only the teams playing are listed, so these don't replace a longer list.
    let teams = read_teams(&sent["roster"]["teams"]);
    state.modaq = sent["settings"]["modaqMode"] == true;
    // What the server calls a roster that came from MODAQ's own game.
    state.game = if sent["roster"]["name"] == "MODAQ game" { teams.clone() } else { Vec::new() };
    if !teams.iter().all(|team| state.teams.contains(team)) {
        state.teams.retain(|(name, _)| !teams.iter().any(|(new, _)| new == name));
        state.teams.splice(0..0, teams);
        changed = true;
    }
    state.cycle = sent["cycleNo"].as_u64().or(state.cycle);
    state.ended = !sent["ended"].is_null();
    state.first = sent["queue"].get(0).and_then(|q| {
        Some((q["playerId"].as_str()?.to_owned(), q["name"].as_str()?.to_owned()))
    });
    state.members = sent["members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let standing = match m["seat"].as_str() {
                _ if m["waiting"] == true => Standing::NextGame,
                None | Some("playing") => Standing::Playing,
                Some(_) => Standing::NotInLineup,
            };
            Some((m["id"].as_str()?.to_owned(), standing))
        })
        .collect();
    changed
}

/// Teams as the server lists them: players are names, or objects with one.
fn read_teams(list: &Value) -> Vec<(String, Vec<String>)> {
    let name = |v: &Value| v.as_str().or_else(|| v["name"].as_str()).map(str::to_owned);
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|team| {
            let players: Vec<String> = team["players"].as_array()?.iter().filter_map(name).collect();
            Some((name(team)?, players)).filter(|(_, players)| !players.is_empty())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(server: &str, code: &str) -> Room {
        Room { server: server.to_owned(), code: code.to_owned() }
    }

    #[test]
    fn reads_room_codes_and_links() {
        let live = room(DEFAULT_SERVER, "AB2C");
        for text in [
            "ab2c",
            " AB2C ",
            "klaxonbuzz.com/ab2c",
            "https://klaxonbuzz.com/r/AB2C?role=reader&token=secret",
            "https://klaxonbuzz.com/r/AB2C/",
            "HTTPS://KlaxonBuzz.com/r/AB2C#x",
        ] {
            assert_eq!(Room::parse(text).as_ref(), Ok(&live), "{text}");
        }
        let local = Room::parse("http://localhost:3000/r/AB2C").unwrap();
        assert_eq!(local, room("http://localhost:3000", "AB2C"));
        assert_eq!(Room::parse(&local.link()).unwrap(), local);
        assert_eq!(Room::parse(&live.link()).unwrap(), live);
        for text in ["", "abc", "klaxonbuzz.com", "https://klaxonbuzz.com/", "ftp://x/AB2C", "AB 2C"] {
            assert!(Room::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn reads_the_servers_packets() {
        assert_eq!(read_packet("0{\"sid\":\"x\"}"), Packet::Open);
        assert_eq!(read_packet("2"), Packet::Ping);
        assert_eq!(read_packet("40{\"sid\":\"x\"}"), Packet::Connected);
        assert_eq!(read_packet("41"), Packet::Closed);
        assert_eq!(
            read_packet("4212[\"srv_ping\",{\"sent\":1}]"),
            Packet::Event { id: Some(12), name: "srv_ping", body: "[\"srv_ping\",{\"sent\":1}]" }
        );
        assert_eq!(read_packet("42[\"x\"]"), Packet::Event { id: None, name: "x", body: "[\"x\"]" });
        assert_eq!(read_packet("437[{\"ok\":true}]"), Packet::Ack { id: 7, body: "[{\"ok\":true}]" });
        for odd in ["", "4", "43", "42", "é", "42é"] {
            read_packet(odd);
        }
    }

    #[test]
    fn the_servers_time_comes_from_the_quickest_round_trip() {
        let epoch = Instant::now();
        let at = |ms: u64| epoch + Duration::from_millis(ms);
        let mut clock = Clock::default();
        assert_eq!(clock.at(epoch, at(5)), None);
        // The server is 1,000,000 ms ahead. The slow reply was held up one way.
        clock.add(epoch, at(0), at(400), 1_000_390.0);
        clock.add(epoch, at(500), at(520), 1_000_510.0);
        let time = clock.at(epoch, at(700)).unwrap();
        assert!((time - 1_000_700.0).abs() < 0.01, "{time}");
    }

    #[test]
    fn follows_the_rooms_state() {
        let mut state = RoomState::default();
        take_description(
            &json!({"name": "Room 1", "rosterRequired": true, "requireTeam": false, "roster": {"teams": [
                {"name": "Lions", "players": [{"name": "Ann Lee", "taken": false}]},
                {"name": "Bears", "players": [{"name": "Bo Ray", "taken": true}], "later": true}]}}),
            &mut state,
        );
        assert!(state.known && state.roster_required && !state.team_required);
        let sent = json!({"cycleNo": 4, "ended": null, "queue": [{"playerId": "a", "name": "Ann Lee"}],
            "roster": {"teams": [{"name": "Lions", "players": ["Ann Lee", "Cy Moe"]}]},
            "members": [{"id": "a", "seat": "playing"}, {"id": "b", "seat": "out"}, {"id": "c", "seat": null, "waiting": true}]});
        assert!(take_state(&sent, &mut state), "a player was added");
        assert!(!take_state(&sent, &mut state));
        assert_eq!(state.teams.len(), 2);
        assert_eq!(state.teams[0].1, ["Ann Lee", "Cy Moe"]);
        assert_eq!((state.cycle, state.first.as_ref().unwrap().1.as_str()), (Some(4), "Ann Lee"));
        assert!(state.members["a"] == Standing::Playing && state.members["b"] == Standing::NotInLineup);
        assert!(state.members["c"] == Standing::NextGame && !state.ended);
        // Those were the tournament's teams, not yet a game.
        assert!(state.game.is_empty() && !state.modaq);
        let sent = json!({"cycleNo": 5, "settings": {"modaqMode": true}, "roster": {"name": "MODAQ game",
            "teams": [{"name": "Bears", "players": ["Bo Ray"]}, {"name": "Lions", "players": ["Cy Moe"]}]}});
        take_state(&sent, &mut state);
        assert!(state.modaq && state.game[0].0 == "Bears" && state.game[1].1 == ["Cy Moe"]);
        take_state(&json!({"cycleNo": 6, "roster": null}), &mut state);
        assert!(state.game.is_empty());
    }

    #[test]
    fn secrets_differ() {
        let (a, b) = (random_secret(), random_secret());
        assert!(a.len() == 32 && a != b && a[..16] != a[16..]);
    }
}
