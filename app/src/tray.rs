//! Notification-area icon, the app icon (drawn at runtime: no resource
//! compiler needed), and the "Start with Windows" Run-key entry.

use crate::shm::wide;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::PCWSTR;

pub const WM_TRAY: u32 = WM_APP + 2;
pub const CMD_OPEN: usize = 900;
pub const CMD_STARTUP: usize = 901;
pub const CMD_EXIT: usize = 902;
/// Camera list entries: CMD_CAMERA + index.
pub const CMD_CAMERA: usize = 1000;

/// A camera glyph: blue rounded body, white lens ring. `size` px square.
pub fn make_icon(size: i32) -> HICON {
    let n = size as usize;
    let mut px = vec![0u32; n * n];
    let s = size as f32;
    let (cx, cy) = (s * 0.5, s * 0.54);
    for y in 0..n {
        for x in 0..n {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // Body: rounded rectangle 6%..94% x 22%..88%, plus a viewfinder bump.
            let (l, r, t, b, rad) = (s * 0.06, s * 0.94, s * 0.24, s * 0.88, s * 0.14);
            let dx = (l + rad - fx).max(fx - (r - rad)).max(0.0);
            let dy = (t + rad - fy).max(fy - (b - rad)).max(0.0);
            let body = dx * dx + dy * dy <= rad * rad && fx >= l && fx <= r && fy >= t && fy <= b;
            let bump = fx >= s * 0.30 && fx <= s * 0.58 && fy >= s * 0.12 && fy <= s * 0.26;
            let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
            px[y * n + x] = if d <= s * 0.13 {
                0xFF1B3F8F // lens glass
            } else if d <= s * 0.24 && (body || bump) {
                0xFFFFFFFF // lens ring
            } else if body || bump {
                0xFF3D7BFF
            } else {
                0
            };
        }
    }
    unsafe {
        let color = CreateBitmap(size, size, 1, 32, Some(px.as_ptr() as _));
        let mask_bits = vec![0u8; n * n.div_ceil(16) * 2];
        let mask = CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr() as _));
        let info = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

fn data(hwnd: HWND, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
    let mut d = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    for (dst, src) in d.szTip.iter_mut().zip(tip.encode_utf16().take(127)) {
        *dst = src;
    }
    d
}

pub fn add(hwnd: HWND, icon: HICON, tip: &str) {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &data(hwnd, icon, tip));
    }
}

pub fn set_tip(hwnd: HWND, icon: HICON, tip: &str) {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data(hwnd, icon, tip));
    }
}

pub fn remove(hwnd: HWND) {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data(hwnd, HICON::default(), ""));
    }
}

/// Shows the tray menu; returns the chosen command (0 = none).
pub fn menu(hwnd: HWND, cameras: &[(String, bool)], startup: bool) -> usize {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return 0 };
        let add = |flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
            let w = wide(text);
            let _ = AppendMenuW(m, flags, id, PCWSTR(w.as_ptr()));
        };
        add(MF_STRING | MF_DEFAULT, CMD_OPEN, "Open Phone Camera Hub");
        add(MF_SEPARATOR, 0, "");
        if cameras.is_empty() {
            add(MF_STRING | MF_GRAYED, 0, "No phones added");
        }
        for (i, (name, live)) in cameras.iter().enumerate() {
            add(MF_STRING | if *live { MF_CHECKED } else { MF_UNCHECKED }, CMD_CAMERA + i, name);
        }
        add(MF_SEPARATOR, 0, "");
        add(MF_STRING | if startup { MF_CHECKED } else { MF_UNCHECKED }, CMD_STARTUP, "Start with Windows");
        add(MF_STRING, CMD_EXIT, "Exit");
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Without this the menu won't close when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, pt.x, pt.y, None, hwnd, None);
        let _ = DestroyMenu(m);
        cmd.0 as usize
    }
}

// ---- Start with Windows -------------------------------------------------------

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "PhoneCameraHub";

fn run_command() -> String {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    format!("\"{exe}\" --tray")
}

pub fn startup_enabled() -> bool {
    let (k, v) = (wide(RUN_KEY), wide(RUN_VALUE));
    let mut buf = [0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    let ok = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), PCWSTR(v.as_ptr()), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as _), Some(&mut len))
    }
    .is_ok();
    // Points at this exe (a moved build counts as off, and gets rewritten when ticked).
    ok && String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]) == run_command()
}

pub fn set_startup(on: bool) {
    let (k, v) = (wide(RUN_KEY), wide(RUN_VALUE));
    unsafe {
        if on {
            let cmd = wide(&run_command());
            let r = RegSetKeyValueW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), PCWSTR(v.as_ptr()), REG_SZ.0, Some(cmd.as_ptr() as _), (cmd.len() * 2) as u32);
            if r.is_err() {
                crate::log(&format!("Start with Windows: {r:?}"));
            }
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), PCWSTR(v.as_ptr()));
        }
    }
}
