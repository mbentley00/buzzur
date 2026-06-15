//! LED discovery test for the DragonRise zero-delay encoder.
//! Sweeps the 7-byte vendor output report one byte at a time so a human
//! watching the buttons can spot which byte (if any) drives the LEDs.
//! Runs two full cycles (~50s) and exits on its own.

use std::thread;
use std::time::Duration;

use hidapi::HidApi;

const ARCADE_VID: u16 = 0x0079;
const ARCADE_PID: u16 = 0x0006;

fn main() {
    let api = HidApi::new().expect("hid init");
    let dev = api
        .open(ARCADE_VID, ARCADE_PID)
        .expect("arcade encoder not found - is it plugged in?");

    println!("WATCH THE ARCADE BUTTON LEDS.");
    println!("If they light up (without being pressed), note the step name.\n");
    thread::sleep(Duration::from_secs(2));

    for cycle in 1..=2 {
        println!("--- cycle {cycle} of 2 ---");
        for byte in 0..7usize {
            let mut out = [0u8; 8]; // report id 0 + 7 data bytes
            out[1 + byte] = 0xff;
            let r = dev.write(&out);
            println!("STEP {byte}: data byte {byte} = FF   (write: {r:?})");
            thread::sleep(Duration::from_millis(2500));
        }
        let mut out = [0u8; 8];
        for b in out.iter_mut().skip(1) {
            *b = 0xff;
        }
        let r = dev.write(&out);
        println!("STEP ALL: every byte = FF   (write: {r:?})");
        thread::sleep(Duration::from_millis(2500));

        let r = dev.write(&[0u8; 8]);
        println!("STEP OFF: every byte = 00   (write: {r:?})\n");
        thread::sleep(Duration::from_millis(1500));
    }
    println!("Test done. LEDs should be back off (or were never on).");
}
