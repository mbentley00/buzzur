//! Network side of the Android lamp watcher: a phone pointed at an Anderson
//! Officiator reports which of its ten player lamps is lit.
//!
//! The phone finds this computer with a UDP broadcast, then holds one TCP
//! connection open. Both are gated on a short pairing code, chiefly so that
//! phones in a building full of quizbowl rooms can't join the wrong one.
//!
//! Messages are single lines of text:
//!
//! ```text
//! UDP  phone: BUZZUR1 FIND <code>             computer: BUZZUR1 HERE <tcp port>
//! TCP  phone: BUZZUR1 HELLO <code> <phone id> computer: OK | BADCODE
//!      phone: LIT <lamp 1-10, 0 = none> <id>  computer: ACK <id>
//!      phone: PING                            computer: PONG
//! ```
//!
//! `LIT` states what the phone sees now, and `<id>` is new for every change, so
//! the phone can safely repeat the latest one whenever it reconnects.

use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::lamps::{self, LAMPS};
use crate::AppEvent;

pub const PORT: u16 = 47820;

/// The phone pings every second; this much silence means it has gone.
const SILENCE_LIMIT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 8;
const MAX_LINE: u64 = 200;

/// What the moderator needs in order to pair a phone.
#[derive(Clone)]
pub struct PhoneLink {
    pub code: String,
    pub address: Option<Ipv4Addr>,
}

/// Starts listening for phones. The threads run until the program exits.
pub fn start(tx: Sender<AppEvent>) -> Result<PhoneLink, String> {
    let code = load_or_create_code();
    let failed = |e: io::Error| format!("Can't listen for phones on port {PORT}: {e}");
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT)).map_err(failed)?;
    let finder = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT)).map_err(failed)?;
    thread::spawn({
        let code = code.clone();
        move || discovery_thread(finder, &code, PORT)
    });
    thread::spawn({
        let code = code.clone();
        move || accept_thread(listener, code, tx)
    });
    Ok(PhoneLink {
        code,
        address: local_address(),
    })
}

/// This computer's address on the network it would route through. Connecting a
/// UDP socket only picks a route; nothing is transmitted.
fn local_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) => Some(ip),
        std::net::IpAddr::V6(_) => None,
    }
}

fn code_path() -> Option<PathBuf> {
    Some(crate::config_dir()?.join("phone-code.txt"))
}

/// The code is kept between runs so a phone only has to be paired once.
fn load_or_create_code() -> String {
    let path = code_path();
    if let Some(saved) = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
        let saved = saved.trim();
        if saved.len() == 4 && saved.bytes().all(|b| b.is_ascii_digit()) {
            return saved.to_owned();
        }
    }
    // The standard hasher is randomly seeded, which is plenty for a code whose
    // job is telling rooms apart.
    let seed = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let code = format!("{:04}", seed % 10_000);
    if let Some(path) = path {
        // If it can't be saved, the phone just needs re-pairing next time.
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, &code);
    }
    code
}

fn discovery_thread(socket: UdpSocket, code: &str, tcp_port: u16) {
    let mut buf = [0u8; 64];
    let want = format!("BUZZUR1 FIND {code}");
    loop {
        // Windows reports an unreachable earlier recipient as a receive error,
        // so errors here don't mean the socket is finished.
        let Ok((n, from)) = socket.recv_from(&mut buf) else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        // Phones paired with another room get no answer at all.
        if buf[..n].trim_ascii() == want.as_bytes() {
            let _ = socket.send_to(format!("BUZZUR1 HERE {tcp_port}").as_bytes(), from);
        }
    }
}

fn accept_thread(listener: TcpListener, code: String, tx: Sender<AppEvent>) {
    let open = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        if open.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            open.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let (code, tx, open) = (code.clone(), tx.clone(), Arc::clone(&open));
        thread::spawn(move || {
            let conn = lamps::next_conn();
            // An error just means the phone has gone, which Down reports.
            if let Ok(true) = serve(&stream, conn, &code, &tx) {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            let _ = tx.send(AppEvent::LampsDown { conn });
            open.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// Runs one phone connection until it ends. Returns Ok(true) on an orderly end.
fn serve(stream: &TcpStream, conn: u64, code: &str, tx: &Sender<AppEvent>) -> io::Result<bool> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(SILENCE_LIMIT))?;
    stream.set_write_timeout(Some(SILENCE_LIMIT))?;
    let mut reader = BufReader::new(stream);
    let mut out = stream;

    let hello = read_line(&mut reader)?;
    let mut words = hello.split_whitespace();
    if (words.next(), words.next()) != (Some("BUZZUR1"), Some("HELLO")) {
        return Ok(true);
    }
    if words.next() != Some(code) {
        thread::sleep(Duration::from_secs(1)); // slows down guessing
        out.write_all(b"BADCODE\n")?;
        return Ok(true);
    }
    let phone = words.next().unwrap_or("phone").to_owned();
    if tx.send(AppEvent::LampsUp { conn, name: phone }).is_err() {
        return Ok(true);
    }
    out.write_all(b"OK\n")?;

    loop {
        let line = read_line(&mut reader)?;
        if line == "PING" {
            out.write_all(b"PONG\n")?;
        } else if let Some((lamp, id)) = parse_lit(&line) {
            if tx.send(AppEvent::LampLit { conn, lamp, id }).is_err() {
                return Ok(true);
            }
            out.write_all(format!("ACK {id}\n").as_bytes())?;
        }
    }
}

fn read_line(reader: &mut impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    reader.by_ref().take(MAX_LINE).read_line(&mut line)?;
    // Without a newline the phone hung up mid-line or is sending rubbish.
    if !line.ends_with('\n') {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(line.trim().to_owned())
}

/// `LIT <lamp> <id>`; a lamp of None means they are all dark.
fn parse_lit(line: &str) -> Option<(Option<usize>, u64)> {
    let mut words = line.strip_prefix("LIT ")?.split_whitespace();
    let lamp: usize = words.next()?.parse().ok()?;
    let id = words.next()?.parse().ok()?;
    (lamp <= LAMPS).then_some((lamp.checked_sub(1), id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn lamp_reports_are_validated() {
        assert_eq!(parse_lit("LIT 1 77"), Some((Some(0), 77)));
        assert_eq!(parse_lit("LIT 10 78"), Some((Some(9), 78)));
        assert_eq!(parse_lit("LIT 0 79"), Some((None, 79)));
        for bad in ["LIT 11 1", "LIT -1 1", "LIT 3", "LIT", "HELLO 3 1", ""] {
            assert_eq!(parse_lit(bad), None, "{bad:?}");
        }
    }

    fn server() -> (std::net::SocketAddr, mpsc::Receiver<AppEvent>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || accept_thread(listener, "1234".to_owned(), tx));
        (addr, rx)
    }

    #[test]
    fn a_paired_phone_reports_lamps_and_its_departure() {
        let (addr, rx) = server();
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(b"BUZZUR1 HELLO 1234 abc\nLIT 7 5\nPING\n").unwrap();
        let mut replies = BufReader::new(s.try_clone().unwrap());
        for want in ["OK", "ACK 5", "PONG"] {
            assert_eq!(read_line(&mut replies).unwrap(), want);
        }
        let wait = Duration::from_secs(2);
        assert!(matches!(rx.recv_timeout(wait), Ok(AppEvent::LampsUp { name, .. }) if name == "abc"));
        assert!(matches!(
            rx.recv_timeout(wait),
            Ok(AppEvent::LampLit { lamp: Some(6), id: 5, .. })
        ));
        drop((s, replies));
        assert!(matches!(rx.recv_timeout(wait), Ok(AppEvent::LampsDown { .. })));
    }

    #[test]
    fn a_wrong_code_is_turned_away() {
        let (addr, rx) = server();
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(b"BUZZUR1 HELLO 9999 abc\nLIT 7 5\n").unwrap();
        assert_eq!(read_line(&mut BufReader::new(&s)).unwrap(), "BADCODE");
        // Only the harmless Down for a connection that never came Up.
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(AppEvent::LampsDown { .. })
        ));
    }

    #[test]
    fn discovery_answers_only_the_right_code() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        thread::spawn(move || discovery_thread(socket, "1234", 4242));
        let phone = UdpSocket::bind("127.0.0.1:0").unwrap();
        phone.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut buf = [0u8; 64];
        phone.send_to(b"BUZZUR1 FIND 9999", addr).unwrap();
        assert!(phone.recv_from(&mut buf).is_err());
        phone.send_to(b"BUZZUR1 FIND 1234", addr).unwrap();
        let (n, _) = phone.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"BUZZUR1 HERE 4242");
    }
}
