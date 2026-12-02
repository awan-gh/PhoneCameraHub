//! Virtual camera plumbing on the app side: installing the media source DLL
//! (elevated, once), creating the camera with MFCreateVirtualCamera, and
//! writing frames into the shared memory the DLL reads.

use crate::shm;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Memory::{FILE_MAP_ALL_ACCESS, MapViewOfFile, OpenFileMappingW};
use windows::Win32::System::Registry::{HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegOpenKeyExW};
use windows::Win32::System::Threading::{
    EVENT_MODIFY_STATE, GetExitCodeProcess, INFINITE, OpenEventW, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows_core::{GUID, HSTRING, PCWSTR};

/// Must match vcam/src/lib.rs.
const CLSID: GUID = GUID::from_u128(0x57d0fea5_b1f1_4f44_8e4a_f87752863e4f);
pub const CAMERA_NAME: &str = "Phone Camera";
const DLL: &str = "lenslink_vcam.dll";
/// The driver travels inside this exe (built by build.rs); Install writes it out.
static DLL_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lenslink_vcam.dll"));

/// Installed, but a different build than the one inside this exe.
pub fn is_outdated() -> bool {
    is_installed() && std::fs::read(install_dir().join(DLL)).map_or(true, |b| b != DLL_BYTES)
}

fn clsid_str() -> String {
    format!("{{{CLSID:?}}}")
}

pub fn install_dir() -> PathBuf {
    let pf = std::env::var_os("ProgramW6432")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .unwrap_or_else(|| "C:\\Program Files".into());
    PathBuf::from(pf).join("LensLink Webcam")
}

pub fn is_installed() -> bool {
    let key = shm::wide(&format!("Software\\Classes\\CLSID\\{}\\InprocServer32", clsid_str()));
    let mut h = HKEY::default();
    let ok = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(key.as_ptr()), None, KEY_READ, &mut h) }.is_ok();
    if ok {
        unsafe {
            let _ = RegCloseKey(h);
        }
    }
    ok && install_dir().join(DLL).exists()
}

fn run_quiet(cmd: &str, args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(cmd)
        .args(args)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .status()
        .is_ok_and(|s| s.success())
}

/// Runs elevated (`--install`): writes the embedded DLL to Program Files (the Frame
/// Server services can't read user folders) and registers it in HKLM.
pub fn install() -> Result<(), String> {
    let dir = install_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dst = dir.join(DLL);
    // A running Frame Server keeps the old DLL loaded: stop it so the copy
    // and the next activation use the new one.
    run_quiet("sc.exe", &["stop", "FrameServer"]);
    run_quiet("sc.exe", &["stop", "FrameServerMonitor"]);
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().ends_with(".old") {
            let _ = std::fs::remove_file(e.path());
        }
    }
    if dst.exists() && std::fs::remove_file(&dst).is_err() {
        // Still loaded somewhere: a loaded DLL can be renamed, not deleted.
        let old = dir.join(format!("{DLL}.{}.old", std::process::id()));
        std::fs::rename(&dst, &old).map_err(|e| e.to_string())?;
    }
    std::fs::write(&dst, DLL_BYTES).map_err(|e| format!("writing the driver failed: {e}"))?;
    let dst_s = dst.to_string_lossy().into_owned();
    if !run_quiet("regsvr32.exe", &["/s", &dst_s]) {
        return Err("regsvr32 failed".into());
    }
    Ok(())
}

/// Runs elevated (`--uninstall`).
pub fn uninstall() -> Result<(), String> {
    let dst = install_dir().join(DLL);
    let dst_s = dst.to_string_lossy().into_owned();
    run_quiet("regsvr32.exe", &["/u", "/s", &dst_s]);
    run_quiet("sc.exe", &["stop", "FrameServer"]);
    run_quiet("sc.exe", &["stop", "FrameServerMonitor"]);
    let _ = std::fs::remove_dir_all(install_dir());
    Ok(())
}

/// Re-runs this exe elevated with `arg` and waits. True when it exited 0.
pub fn run_elevated(arg: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let exe = HSTRING::from(exe.as_os_str());
    let params = HSTRING::from(arg);
    let verb = HSTRING::from("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        if ShellExecuteExW(&mut info).is_err() || info.hProcess.is_invalid() {
            return false;
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        code == 0
    }
}

/// The camera device. System lifetime: it stays listed in every app even
/// while LensLink Webcam is closed (showing black until the app streams).
pub fn register_camera() -> windows_core::Result<IMFVirtualCamera> {
    unsafe {
        let cam = MFCreateVirtualCamera(
            MFVirtualCameraType_SoftwareCameraSource,
            MFVirtualCameraLifetime_System,
            MFVirtualCameraAccess_CurrentUser,
            &HSTRING::from(CAMERA_NAME),
            &HSTRING::from(clsid_str()),
            None,
        )?;
        cam.Start(None)?;
        Ok(cam)
    }
}

// ---- shared memory writer ---------------------------------------------------

pub struct Writer {
    map: HANDLE,
    view: *mut u8,
    event: HANDLE,
}

unsafe impl Send for Writer {}

impl Writer {
    /// Succeeds once the Frame Server has loaded the DLL (a consumer opened
    /// the camera at least once since boot).
    pub fn open() -> Option<Writer> {
        unsafe {
            let name = shm::wide(shm::MAPPING_NAME);
            let map = OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, PCWSTR(name.as_ptr())).ok()?;
            let view = MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, 0).Value as *mut u8;
            let ev = shm::wide(shm::EVENT_NAME);
            let event = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(ev.as_ptr()));
            if view.is_null() || event.is_err() || shm::header(view).magic.load(Ordering::Acquire) != shm::MAGIC {
                let _ = CloseHandle(map);
                if let Ok(e) = event {
                    let _ = CloseHandle(e);
                }
                return None;
            }
            Some(Writer { map, view, event: event.ok()? })
        }
    }

    /// Settings-dialog requests counted by the DLL (see shm::Header::show_req).
    pub fn show_requests(&self) -> (u32, u32) {
        let h = unsafe { shm::header(self.view) };
        (h.show_req.load(Ordering::Acquire), h.ks_other.load(Ordering::Acquire))
    }

    /// (width, height, fps) a consumer is streaming at, if any.
    pub fn wanted(&self) -> Option<(u32, u32, u32)> {
        let h = unsafe { shm::header(self.view) };
        let fresh = shm::now_ms().saturating_sub(h.dll_beat.load(Ordering::Acquire)) < shm::STALE_MS;
        if !fresh || h.active.load(Ordering::Acquire) == 0 {
            return None;
        }
        let (w, hh, f) = (h.want_w.load(Ordering::Relaxed), h.want_h.load(Ordering::Relaxed), h.want_fps.load(Ordering::Relaxed));
        (w > 0 && hh > 0 && w <= shm::MAX_W && hh <= shm::MAX_H).then_some((w, hh, f.max(1)))
    }

    /// Publishes one NV12 frame; `fill` writes w*h*3/2 bytes (pitch w).
    pub fn write(&self, w: u32, h: u32, fill: impl FnOnce(*mut u8)) {
        let hd = unsafe { shm::header(self.view) };
        let idx = (hd.latest.load(Ordering::Relaxed) as usize + 1) & 1;
        let slot = &hd.slots[idx];
        slot.seq.fetch_add(1, Ordering::AcqRel);
        slot.width.store(w, Ordering::Relaxed);
        slot.height.store(h, Ordering::Relaxed);
        fill(unsafe { shm::slot_data(self.view, idx) });
        slot.seq.fetch_add(1, Ordering::Release);
        hd.latest.store(idx as u32, Ordering::Release);
        hd.app_beat.store(shm::now_ms(), Ordering::Release);
        unsafe {
            let _ = SetEvent(self.event);
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::Memory::UnmapViewOfFile(
                windows::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view as _ },
            );
            let _ = CloseHandle(self.map);
            let _ = CloseHandle(self.event);
        }
    }
}
