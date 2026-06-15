# Buzzur

A small, fast quizbowl lockout buzzer system. The first player to buzz wins:
their lamp lights, a chime plays, their number can be spoken aloud, and everyone
else is locked out until the moderator resets. Works with PlayStation *Buzz!*
controllers and DragonRise USB arcade encoders.

Three modes (cycle with **M**): **Lockout** (first buzz wins), **Queue** (buzzes
line up; reset advances), and **Check** (press buttons to hear their number).
Moderator keys: **Space** reset/next, **M** mode, **A** announce on/off, **Q** quit.

## Download (Windows)

Prebuilt Windows binary: <https://www.doc-ent.com/homepage/buzzur.html>

## Build from source

Needs [Rust](https://rustup.rs).

### Windows / Linux
```
cargo build --release
```
Linux also needs `libudev` dev headers (e.g. `sudo apt install libudev-dev`) for HID.

### macOS
Must be built on a Mac (Apple SDK/frameworks are required and cannot be
cross-compiled from Windows). With Xcode command line tools + Rust installed:
```
./build-mac.sh            # universal Intel + Apple Silicon binary
./build-mac.sh --bundle   # also produce Buzzur.app
```

### macOS via GitHub Actions (no Mac needed)
Push this repo to GitHub; the included `.github/workflows/build-mac.yml` builds a
universal `Buzzur.app` on a hosted Mac runner. Download it from the workflow
run's **Artifacts**, or trigger it manually from the **Actions** tab.

## Notes

- The Windows release is a GUI-subsystem app (no console window); run
  `buzzur.exe --cli` for the text interface, or `--selftest` to check hardware.
- Spoken player numbers use the OS voice (Windows SAPI / macOS `say` /
  Linux `spd-say`).
