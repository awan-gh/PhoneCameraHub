//! Background discovery: every few seconds, look for phones running either
//! app on USB and Wi-Fi and report them (with names, so the UI can tell
//! the same phone on two transports apart).

use crate::camphone;
use crate::source::Kind;
use crate::transport;
use crate::ui::{UiMsg, post};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set by "Search now": the next round starts at once and includes the port sweep.
static SCAN_NOW: AtomicBool = AtomicBool::new(false);

pub fn scan_now() {
    SCAN_NOW.store(true, Ordering::Relaxed);
}
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Found {
    pub kind: Kind,
    pub usb: bool,
    /// Wi-Fi: IP. USB: udid / adb serial.
    pub addr: String,
    pub name: String,
}

pub fn start() {
    let _ = std::thread::Builder::new().name("discovery".into()).spawn(|| {
        let adb = camphone::adb_available();
        let mut names = HashMap::new();
        for round in 0u32.. {
            let forced = SCAN_NOW.swap(false, Ordering::Relaxed);
            let mut found = scan(adb, &mut names);
            // Every ~30 s, and on the first round: the port sweep for
            // CameraPhones that the beacon and mDNS missed.
            // The port sweep: every ~30 s while the window is open, every few minutes otherwise.
            if forced || (round % 8 == 0 && (crate::ui::window_visible() || round % 40 == 0)) {
                for (name, ip, old_pin) in camphone::sweep(Duration::from_millis(300)) {
                    if !found.iter().any(|f| f.kind == Kind::CameraPhone && !f.usb && f.addr.split(':').next() == Some(ip.as_str())) {
                        if !old_pin {
                            found.push(Found { kind: Kind::CameraPhone, usb: false, addr: ip, name });
                        }
                    }
                }
            }
            post(UiMsg::Found(found));
            // Hidden in the tray: look less often (phones still come back on their own).
            let pause = if crate::ui::window_visible() { 16 } else { 80 };
            for _ in 0..pause {
                if SCAN_NOW.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    });
}

/// `names` caches USB device names by serial (they cost a round trip / two adb runs).
fn scan(adb: bool, names: &mut HashMap<String, String>) -> Vec<Found> {
    let mut out = Vec::new();
    // USB first: preferred over Wi-Fi for the same phone (lower latency, charges).
    for d in transport::usb_devices() {
        let name = match names.get(&d.udid) {
            Some(n) => n.clone(),
            None => {
                // Report an iPhone only once LensLink answers on it, so a
                // phone plugged in just to charge isn't added.
                if transport::connect_usb(d.id).is_err() {
                    continue;
                }
                let n = transport::usb_device_name(d.id).unwrap_or_default();
                names.insert(d.udid.clone(), n.clone());
                n
            }
        };
        out.push(Found { kind: Kind::LensLink, usb: true, addr: d.udid, name });
    }
    if adb {
        for serial in camphone::adb_devices() {
            let name = match names.get(&serial) {
                Some(n) => n.clone(),
                None => {
                    // None: CameraPhone not installed (yet); ask again next round.
                    let Some(n) = camphone::adb_model(&serial) else { continue };
                    names.insert(serial.clone(), n.clone());
                    n
                }
            };
            out.push(Found { kind: Kind::CameraPhone, usb: true, addr: serial, name });
        }
    }
    // The Wi-Fi searches run at once: LensLink by mDNS, CameraPhone by its
    // UDP beacon and by mDNS (either may be blocked on a given network).
    let t = Duration::from_millis(1500);
    let beacon = std::thread::spawn(move || camphone::discover(t));
    let android = std::thread::spawn(move || transport::mdns_browse("_cameraphone._tcp.local", t));
    for (name, ip) in transport::mdns_browse(transport::LENSLINK_SERVICE, t) {
        out.push(Found { kind: Kind::LensLink, usb: false, addr: ip, name });
    }
    // A PIN flag means the old CameraPhone app: not supported.
    for (name, host, _) in beacon.join().unwrap_or_default().into_iter().filter(|b| !b.2) {
        out.push(Found { kind: Kind::CameraPhone, usb: false, addr: host, name });
    }
    for (name, ip) in android.join().unwrap_or_default() {
        if !out.iter().any(|f| f.kind == Kind::CameraPhone && !f.usb && f.addr.split(':').next() == Some(ip.as_str())) {
            let name = name.strip_prefix("CameraPhone-").unwrap_or(&name).to_string();
            out.push(Found { kind: Kind::CameraPhone, usb: false, addr: ip, name });
        }
    }
    out
}
