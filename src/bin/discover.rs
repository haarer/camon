//! Command-line probe: `cargo run --bin discover`. Prints every ONVIF device
//! that answers the WS-Discovery probe on this machine's network — useful to
//! prove discovery works without opening the GUI, and it prints what to check
//! when nothing answers.
fn main() {
    eprintln!("probing 239.255.255.250:3702 for 4 s ...");
    match camon::onvif::discover(4) {
        Ok(devs) if devs.is_empty() => {
            println!("no ONVIF devices answered.");
            println!("things to check:");
            println!("  - camera is powered on and on the SAME subnet as this PC");
            println!("  - firewall allows inbound UDP from port 3702");
            println!("  - the camera supports ONVIF at all (old RTSP-only cams don't;\n    use + Add camera with a manual RTSP URL instead)");
            std::process::exit(1);
        }
        Ok(devs) => {
            println!("{} device(s):", devs.len());
            for d in &devs {
                println!(
                    "  {:<16}:{:<5} {} — {}",
                    d.ip,
                    d.port,
                    if d.name.is_empty() { "?" } else { &d.name },
                    if d.model.is_empty() {
                        &d.manufacturer
                    } else {
                        &d.model
                    }
                );
            }
        }
        Err(e) => {
            eprintln!("discovery failed: {e}");
            std::process::exit(1);
        }
    }
}
