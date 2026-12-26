# Buzzur

A small, fast quizbowl lockout buzzer system. The first player to buzz wins:
their lamp lights, a chime plays, their number can be spoken aloud, and everyone
else is locked out until the moderator resets. Works with PlayStation *Buzz!*
controllers, DragonRise USB arcade encoders, and an Anderson *Officiator* watched
by a webcam.

Three modes (cycle with **M**): **Lockout** (first buzz wins), **Queue** (buzzes
line up; reset advances), and **Check** (press buttons to hear their number).
Moderator keys: **Space** reset/next, **C** clear everything (in queue mode, the
whole line at once), **M** mode, **A** announce on/off, **Q** quit.

Outside queue mode every button on a handset rings in, so players can use whichever
one is under their hand. In queue mode the colored buttons keep their own job:
pressing one withdraws that player's buzz.

## Watching an Officiator with a webcam

A 10-player Anderson Officiator has no computer connection, so Buzzur reads its
lamps with a webcam. Fix the camera above the box so that it can't move, with all
ten lamps in view, then:

1. Open **Camera** in the menu bar and choose the webcam.
2. Buzzur finds the lamps by itself, at any distance, angle or way round, and
   follows them if the box or camera is moved later. If it can't, drag the circles
   marked Red 1, Red 5, Green 1 and Green 5 onto their lamps; the other six are
   placed for you. Drag between the circles to move all ten at once, or press
   **Reverse targets** if they run the opposite way to the box. The picture is turned to
   show the box the right way up; **Turn picture** does it by hand.
3. Turn the Officiator on, reset it so that every lamp is dark, and press
   **Start watching**.

A lamp coming on is a buzz, shown as "GREEN 5" to match the box, or by name if
that player is seated from a roster. Resetting the Officiator resets Buzzur too.
Resetting Buzzur doesn't reset the Officiator. The setup is remembered: start with
`--camera` to go straight back to watching.

A microphone can back up the camera, ideally the webcam's own. Choose one under
**Listen with**, press **Learn the buzz**, keep quiet for a second, then buzz once
for each team within eight seconds. After that, a lamp counts at once if the tone
is heard with it. Without the tone it must stay lit for 0.6 seconds, and a tone
with no lamp shows a warning. Pictures and sound are never saved or sent anywhere.

If a lamp is missed, lower the threshold; if something else sets it off, raise it.
If you placed the circles by hand, use **Move markers** after moving the camera or
the box.

## Rosters

Buzzur reads QBJ roster files — the JSON that MODAQ and the other quizbowl tools
import and export. Open **Roster** in the menu bar and load one (or drag the file
onto either window), then seat a team on each unit; its players fill that unit's
buzzers in roster order, and you can change any single buzzer afterwards. An
Officiator's seats are laid out like the box itself, the same way round as the
camera picture shows it.

Buzzers with a player seated are then announced and displayed by name instead of
by number: their **first name**, or their full name when two seated players share
one. Anything left empty keeps working as a plain numbered buzzer.

On Windows these two also work system-wide, so you can run the buzzer while reading
from the packet in another window:

| Shortcut | Action |
| --- | --- |
| **Ctrl+Alt+Space** | reset / next player |
| **Ctrl+Alt+Backspace** | clear the whole queue |

If another program already owns one of those, Buzzur falls back to the same
combination plus **Shift**; the About box shows which ones are live.

## Playing in a Klaxon room

In-person buzzers can play in a game run on [Klaxon](https://klaxonbuzz.com), the
online buzzer, on their own or against people online. Nothing changes for the
moderator.

1. Open **Klaxon** in the menu bar, enter the room's code or paste its link, and
   press **Join**. The ordinary player link is enough.
2. If the room keeps score in MODAQ, just start the game there. Buzzur seats its two
   teams (the first on red, the second on green, or a Buzz unit each), and MODAQ shows
   who buzzed by name, ready to score. If people sat down differently, use **Swap
   teams** in **Roster**, or choose the right player for a buzzer and the two trade
   places. The Klaxon window has a checkbox to turn the seating off.
3. Otherwise, seat the players in **Roster** yourself. Each joins the room under
   their own name. In a room without a roster, buzzers with nobody seated join as
   "Red 1" or "Buzzer 3" when they're first pressed. A tournament room only takes
   players on its roster.

The room decides who was first, by when each button was pressed. When its buzzer is
cleared, Buzzur clears too, but an Officiator still has to be reset by hand.
Resetting Buzzur doesn't clear the room. Start with `--klaxon CODE` to join at once.

An Officiator's buzzes arrive about a tenth of a second late, because its lamps are
read by camera, so it's at a disadvantage against online players.

## Download (Windows)

Prebuilt Windows binary: <https://www.doc-ent.com/homepage/buzzur.html>

## Build from source

Needs [Rust](https://rustup.rs).

### Windows / Linux
```
cargo build --release
```
Linux also needs `libudev` dev headers for HID and `libclang` for the webcam (e.g.
`sudo apt install libudev-dev libclang-dev`).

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
- `--camera` starts watching with the camera last set up in the window.
- Announcements use the OS voice (Windows SAPI / macOS `say` / Linux `spd-say`).
- `--roster <file.qbj>` loads a roster at startup, and `--teams "Team A,Team B"`
  seats those teams on the units in the order they connect — handy for `--cli`,
  which has no roster window.
