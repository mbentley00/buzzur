//! One-off hardware probe for the arcade USB encoder: lists HID devices,
//! dumps the encoder's report descriptor, samples input reports, and tests
//! whether output/feature reports are accepted (LED control).

use hidapi::HidApi;

fn main() {
    let api = HidApi::new().expect("hid init");
    println!("--- all HID devices ---");
    for info in api.device_list() {
        println!(
            "{:04x}:{:04x} usage_page={:04x} usage={:04x} mfr={:?} product={:?}",
            info.vendor_id(),
            info.product_id(),
            info.usage_page(),
            info.usage(),
            info.manufacturer_string().unwrap_or(""),
            info.product_string().unwrap_or(""),
        );
    }

    for info in api.device_list() {
        // Probe only non-Sony game controllers (the arcade encoder).
        if info.vendor_id() == 0x054c {
            continue;
        }
        if info.usage_page() != 0x01 || !(info.usage() == 0x04 || info.usage() == 0x05) {
            continue;
        }
        println!(
            "\n--- probing {:04x}:{:04x} {:?} ---",
            info.vendor_id(),
            info.product_id(),
            info.product_string().unwrap_or("")
        );
        let dev = match info.open_device(&api) {
            Ok(d) => d,
            Err(e) => {
                println!("open failed: {e}");
                continue;
            }
        };
        let mut desc = [0u8; 4096];
        match dev.get_report_descriptor(&mut desc) {
            Ok(n) => {
                print!("report descriptor ({n} bytes):");
                for (i, b) in desc[..n].iter().enumerate() {
                    if i % 16 == 0 {
                        println!();
                    }
                    print!("{b:02x} ");
                }
                println!();
            }
            Err(e) => println!("get_report_descriptor failed: {e}"),
        }

        println!("sampling idle input reports:");
        let mut buf = [0u8; 64];
        for _ in 0..4 {
            match dev.read_timeout(&mut buf, 400) {
                Ok(0) => println!("  (no report within 400ms)"),
                Ok(n) => println!("  input ({n}): {:02x?}", &buf[..n]),
                Err(e) => println!("  read error: {e}"),
            }
        }

        println!("output write attempts (tests for an output report):");
        for len in [2usize, 4, 6, 8, 9] {
            let mut out = vec![0u8; len];
            out[0] = 0x00; // report id 0
            for b in out.iter_mut().skip(1) {
                *b = 0xff;
            }
            println!("  write len {len}: {:?}", dev.write(&out));
        }
        println!("feature report attempts:");
        for rid in [0u8, 1, 2] {
            let fbuf = [rid, 0xff, 0xff, 0xff];
            println!(
                "  send_feature rid {rid}: {:?}",
                dev.send_feature_report(&fbuf)
            );
        }
    }
    println!("\nprobe done.");
}
