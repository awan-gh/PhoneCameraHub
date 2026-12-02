#![windows_subsystem = "windows"]

mod camphone;
mod discovery;
mod proto;
mod source;
mod transport;
mod tray;
mod update;
mod ui;
mod vcam;
mod video;
#[path = "../../common/shm.rs"]
mod shm;

use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

/// Appends a line to %TEMP%\phone-camera-hub.log (errors only, so it stays small).
pub fn log(msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::env::temp_dir().join("phone-camera-hub.log")) {
        let _ = writeln!(f, "{:?} {msg}", std::time::SystemTime::now());
    }
}

fn main() {
    // Velopack's install/update hooks; must run first.
    velopack::VelopackApp::build().run();
    let arg = std::env::args().nth(1).unwrap_or_default();
    match arg.as_str() {
        "--install" => std::process::exit(match vcam::install() {
            Ok(()) => 0,
            Err(_) => 1,
        }),
        "--uninstall" => std::process::exit(vcam::uninstall().map_or(1, |_| 0)),
        _ => {}
    }
    if arg == "--test-pattern" {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        }
        test_pattern();
    }
    // The UI thread belongs to the window toolkit (single-threaded COM, for
    // drag and drop). One parked thread keeps a multithreaded apartment
    // alive, so the decoder threads (which don't initialize COM themselves)
    // run in it.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = tx.send(());
        loop {
            std::thread::park();
        }
    });
    let _ = rx.recv();
    unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    }
    // One instance: a second launch (Start menu, login) shows the first.
    unsafe {
        use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, SetLastError, WIN32_ERROR};
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};
        // CreateMutex only sets the error when the mutex already exists, so
        // clear whatever an earlier call left behind.
        SetLastError(WIN32_ERROR(0));
        let _mutex = windows::Win32::System::Threading::CreateMutexW(None, false, windows_core::w!("Local\\PhoneCameraHub"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(h) = FindWindowW(windows_core::w!("LensLinkWebcam"), None) {
                if arg != "--tray" {
                    let _ = PostMessageW(Some(h), ui::WM_SHOW, Default::default(), Default::default());
                }
            }
            return;
        }
        ui::run(arg == "--tray");
    }
}

/// Debug aid: registers the camera and feeds a moving gradient.
fn test_pattern() {
    let cam = vcam::register_camera();
    eprintln!("register: {:?}", cam.as_ref().err());
    let mut writer = None;
    let mut t = 0u32;
    loop {
        if writer.is_none() {
            writer = vcam::Writer::open();
        }
        if let Some(w) = &writer {
            if let Some((ww, hh, fps)) = w.wanted() {
                w.write(ww, hh, |p| unsafe {
                    let (wu, hu) = (ww as usize, hh as usize);
                    for y in 0..hu {
                        let row = std::slice::from_raw_parts_mut(p.add(y * wu), wu);
                        for (x, v) in row.iter_mut().enumerate() {
                            *v = ((x + y + t as usize * 4) % 220 + 16) as u8;
                        }
                    }
                    std::ptr::write_bytes(p.add(wu * hu), 128, wu * hu / 2);
                });
                t += 1;
                std::thread::sleep(std::time::Duration::from_millis(1000 / fps as u64));
                continue;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}
