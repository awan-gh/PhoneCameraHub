//! The DLL side of the shared-memory channel: creates the section and the
//! frame-ready event, publishes what the consumer wants, and copies the
//! app's latest frame out.

use crate::log;
use crate::shm;
use std::sync::atomic::{Ordering, fence};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile,
    PAGE_READWRITE,
};
use windows::Win32::System::Threading::CreateEventW;
use windows_core::PCWSTR;

pub struct Channel {
    _map: HANDLE,
    view: *mut u8,
    pub event: HANDLE,
}

unsafe impl Send for Channel {}
unsafe impl Sync for Channel {}

impl Channel {
    pub fn open() -> Option<Channel> {
        unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            let sddl = shm::wide(shm::SDDL);
            if let Err(e) = ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            ) {
                log(&format!("security descriptor: {e}"));
                return None;
            }
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            let name = shm::wide(shm::MAPPING_NAME);
            let total = shm::TOTAL_BYTES as u64;
            let map = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&sa),
                PAGE_READWRITE,
                (total >> 32) as u32,
                total as u32,
                PCWSTR(name.as_ptr()),
            );
            let ev_name = shm::wide(shm::EVENT_NAME);
            let event = CreateEventW(Some(&sa), false, false, PCWSTR(ev_name.as_ptr()));
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            let (map, event) = match (map, event) {
                (Ok(m), Ok(e)) => (m, e),
                (m, e) => {
                    log(&format!("create channel failed: map {:?} event {:?}", m.err(), e.err()));
                    return None;
                }
            };
            let view = MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, 0).Value as *mut u8;
            if view.is_null() {
                log("MapViewOfFile failed");
                let _ = CloseHandle(map);
                let _ = CloseHandle(event);
                return None;
            }
            let h = shm::header(view);
            h.magic.store(shm::MAGIC, Ordering::Relaxed);
            h.version.store(shm::VERSION, Ordering::Release);
            Some(Channel { _map: map, view, event })
        }
    }

    fn header(&self) -> &shm::Header {
        unsafe { shm::header(self.view) }
    }

    pub fn set_wanted(&self, active: bool, w: u32, h: u32, fps: u32) {
        let hd = self.header();
        hd.want_w.store(w, Ordering::Relaxed);
        hd.want_h.store(h, Ordering::Relaxed);
        hd.want_fps.store(fps, Ordering::Relaxed);
        hd.active.store(active as u32, Ordering::Release);
        self.beat();
    }

    /// A settings dialog asked for the camera's controls: ask the app to show itself.
    pub fn request_show(&self) {
        self.header().show_req.fetch_add(1, Ordering::AcqRel);
    }

    pub fn log_query(&self, words: [u32; 7]) {
        let h = self.header();
        let i = h.ks_log_pos.fetch_add(1, Ordering::AcqRel) as usize % 64;
        for (slot, w) in h.ks_log[i].iter().zip(words) {
            slot.store(w, Ordering::Relaxed);
        }
    }

    pub fn note_other_query(&self) {
        self.header().ks_other.fetch_add(1, Ordering::AcqRel);
    }

    pub fn beat(&self) {
        self.header().dll_beat.store(shm::now_ms(), Ordering::Release);
    }

    /// Copies the latest app frame into `dst` (NV12, `pitch` bytes per row)
    /// when it matches `w`x`h`. Returns false when there is nothing usable
    /// (app gone, size mismatch, or torn read), leaving `dst` untouched.
    pub fn read_latest(&self, w: u32, h: u32, dst: *mut u8, pitch: usize) -> bool {
        let hd = self.header();
        if shm::now_ms().saturating_sub(hd.app_beat.load(Ordering::Acquire)) > shm::STALE_MS {
            return false;
        }
        let idx = (hd.latest.load(Ordering::Acquire) & 1) as usize;
        let slot = &hd.slots[idx];
        let seq = slot.seq.load(Ordering::Acquire);
        if seq & 1 == 1
            || slot.width.load(Ordering::Relaxed) != w
            || slot.height.load(Ordering::Relaxed) != h
        {
            return false;
        }
        unsafe { copy_nv12(shm::slot_data(self.view, idx), w as usize, dst, pitch, w, h) };
        fence(Ordering::Acquire);
        slot.seq.load(Ordering::Relaxed) == seq
    }
}

/// The one channel of this process. Never closed: the DLL stays loaded
/// (DllCanUnloadNow says no) and every media source instance shares it.
pub fn channel() -> Option<&'static Channel> {
    static CH: std::sync::OnceLock<Option<Channel>> = std::sync::OnceLock::new();
    CH.get_or_init(Channel::open).as_ref()
}

/// Row-wise NV12 copy between buffers with different pitches.
pub unsafe fn copy_nv12(src: *const u8, src_pitch: usize, dst: *mut u8, dst_pitch: usize, w: u32, h: u32) {
    let (w, h) = (w as usize, h as usize);
    unsafe {
        if src_pitch == w && dst_pitch == w {
            std::ptr::copy_nonoverlapping(src, dst, w * h * 3 / 2);
            return;
        }
        for row in 0..(h + h / 2) {
            std::ptr::copy_nonoverlapping(src.add(row * src_pitch), dst.add(row * dst_pitch), w);
        }
    }
}

/// Black NV12 (BT.709 studio range).
pub unsafe fn fill_black(dst: *mut u8, pitch: usize, w: u32, h: u32) {
    let (w, h) = (w as usize, h as usize);
    unsafe {
        for row in 0..h {
            std::ptr::write_bytes(dst.add(row * pitch), 16, w);
        }
        for row in h..(h + h / 2) {
            std::ptr::write_bytes(dst.add(row * pitch), 128, w);
        }
    }
}
