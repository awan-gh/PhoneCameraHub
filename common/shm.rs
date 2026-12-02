//! Shared-memory frame channel between the LensLink Webcam app (writer) and
//! the virtual-camera media source DLL running inside the Windows Frame
//! Server service (reader). Included by both crates via `#[path]`.
//!
//! The DLL creates the section (only a service account holds the
//! SeCreateGlobalPrivilege that a `Global\` name needs); the app opens it.
//! The DLL publishes what the consumer asked for (size, fps) and whether a
//! stream is running; the app writes NV12 frames of exactly that size into
//! one of two slots, guarded by a per-slot sequence counter (odd = writing).

#![allow(dead_code)]

use std::sync::atomic::{AtomicU32, AtomicU64};

pub const MAPPING_NAME: &str = "Global\\LensLinkWebcamFrames";
pub const EVENT_NAME: &str = "Global\\LensLinkWebcamFrameReady";
/// Interactive users, LocalService, SYSTEM and admins may use the objects.
pub const SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)(A;;GA;;;IU)";

pub const MAGIC: u32 = 0x4C4C_5643; // "LLVC"
pub const VERSION: u32 = 1;
pub const MAX_W: u32 = 3840;
pub const MAX_H: u32 = 2160;
pub const SLOT_BYTES: usize = (MAX_W * MAX_H * 3 / 2) as usize;
pub const DATA_OFFSET: usize = 4096;
pub const TOTAL_BYTES: usize = DATA_OFFSET + 2 * SLOT_BYTES;
/// A side that has not beaten for this long is treated as gone.
pub const STALE_MS: u64 = 1500;

#[repr(C)]
pub struct Slot {
    pub seq: AtomicU32,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub _pad: u32,
}

#[repr(C)]
pub struct Header {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    // Written by the DLL.
    pub active: AtomicU32,
    pub want_w: AtomicU32,
    pub want_h: AtomicU32,
    pub want_fps: AtomicU32,
    pub dll_beat: AtomicU64,
    // Written by the app.
    pub app_beat: AtomicU64,
    pub latest: AtomicU32,
    pub _pad: u32,
    pub slots: [Slot; 2],
    // Written by the DLL, appended in v1 (older DLLs leave it 0):
    /// Bumped when a camera-settings dialog queries the camera's controls
    /// (OBS "Configure Video"); the app opens its window in response.
    pub show_req: AtomicU32,
    /// Bumped on every other property-set query, for diagnostics.
    pub ks_other: AtomicU32,
    /// Ring of the last 64 property queries: GUID (4 words), id, flags, length.
    pub ks_log_pos: AtomicU32,
    pub ks_log: [[AtomicU32; 7]; 64],
}

pub const fn nv12_bytes(w: u32, h: u32) -> usize {
    (w as usize) * (h as usize) * 3 / 2
}

/// `ptr` is the base of a mapped view of TOTAL_BYTES.
pub unsafe fn header<'a>(ptr: *mut u8) -> &'a Header {
    unsafe { &*(ptr as *const Header) }
}

pub unsafe fn slot_data(ptr: *mut u8, slot: usize) -> *mut u8 {
    unsafe { ptr.add(DATA_OFFSET + slot * SLOT_BYTES) }
}

pub fn now_ms() -> u64 {
    unsafe extern "system" {
        fn GetTickCount64() -> u64;
    }
    unsafe { GetTickCount64() }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

const _: () = assert!(std::mem::size_of::<Header>() <= DATA_OFFSET);
