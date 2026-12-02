//! LensLink Webcam virtual camera: a Media Foundation media source that the
//! Windows 11 Frame Server loads for the camera created with
//! MFCreateVirtualCamera. Frames come from the LensLink Webcam app through
//! shared memory (see common/shm.rs).

#![allow(linker_messages)] // LNK4104: Dll* exports "should be PRIVATE"; harmless

#[macro_use]
mod attrs;
mod frames;
mod source;
mod stream;
#[path = "../../common/shm.rs"]
mod shm;

use std::ffi::c_void;
use std::sync::Mutex;
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_POINTER, ERROR_SUCCESS, HMODULE, S_FALSE, S_OK,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
    RegDeleteTreeW, RegSetValueExW,
};
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows_core::{BOOL, ComObject, GUID, HRESULT, IUnknown, Interface, PCWSTR, Ref, Result, implement};

/// Must match the app's CLSID (app/src/vcam.rs).
pub const CLSID_LENSLINK_VCAM: GUID = GUID::from_u128(0x57d0fea5_b1f1_4f44_8e4a_f87752863e4f);

static mut MODULE: HMODULE = HMODULE(std::ptr::null_mut());

pub(crate) fn log(msg: &str) {
    let line = format!("[lenslink-vcam] {msg}\n");
    unsafe { OutputDebugStringW(PCWSTR(shm::wide(&line).as_ptr())) };
    // The service's temp dir (C:\Windows\ServiceProfiles\LocalService\...);
    // lifecycle events only, so it stays tiny.
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join("lenslink-vcam.log"))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

#[implement(IMFActivate, IMFAttributes)]
struct Activator {
    attrs: IMFAttributes,
    source: Mutex<Option<IMFMediaSourceEx>>,
}

forward_attributes!(Activator_Impl);

impl Activator {
    fn new() -> Result<Activator> {
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 4)?;
            let attrs = attrs.ok_or(windows_core::Error::from(E_POINTER))?;
            attrs.SetUINT32(&MF_VIRTUALCAMERA_PROVIDE_ASSOCIATED_CAMERA_SOURCES, 1)?;
            attrs.SetGUID(&MFT_TRANSFORM_CLSID_Attribute, &CLSID_LENSLINK_VCAM)?;
            Ok(Activator { attrs, source: Mutex::new(None) })
        }
    }
}

impl IMFActivate_Impl for Activator_Impl {
    fn ActivateObject(&self, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        if ppv.is_null() {
            return Err(E_POINTER.into());
        }
        let mut src = self.source.lock().unwrap_or_else(|e| e.into_inner());
        if src.is_none() {
            *src = Some(source::Source::create(&self.attrs).inspect_err(|e| log(&format!("create source: {e}")))?);
        }
        let s = src.as_ref().ok_or(windows_core::Error::from(E_POINTER))?;
        unsafe { s.query(riid, ppv).ok() }
    }
    fn ShutdownObject(&self) -> Result<()> {
        Ok(())
    }
    fn DetachObject(&self) -> Result<()> {
        *self.source.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }
}

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Ref<IUnknown>, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        if ppv.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *ppv = std::ptr::null_mut() };
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let act: IUnknown = ComObject::new(Activator::new()?).to_interface();
        unsafe { act.query(riid, ppv).ok() }
    }
    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

#[unsafe(no_mangle)]
extern "system" fn DllMain(module: HMODULE, reason: u32, _: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        unsafe { MODULE = module };
    }
    true.into()
}

#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetClassObject(clsid: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    if clsid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    unsafe {
        *ppv = std::ptr::null_mut();
        if *clsid != CLSID_LENSLINK_VCAM {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let f: IClassFactory = ComObject::new(Factory).to_interface();
        f.query(riid, ppv)
    }
}

/// The shared channel and its threads live for the process; stay loaded.
#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

fn clsid_key() -> String {
    format!("Software\\Classes\\CLSID\\{{{:?}}}", CLSID_LENSLINK_VCAM)
}

fn set_sz(key: HKEY, name: Option<&str>, value: &str) -> HRESULT {
    let v = shm::wide(value);
    let n = name.map(shm::wide);
    let bytes = unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2) };
    unsafe {
        RegSetValueExW(key, n.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())), None, REG_SZ, Some(bytes))
            .to_hresult()
    }
}

/// regsvr32 entry point (elevated): registers the CLSID in HKLM, which is
/// the only hive the Frame Server reads.
#[unsafe(no_mangle)]
extern "system" fn DllRegisterServer() -> HRESULT {
    let mut path = [0u16; 1024];
    let n = unsafe { GetModuleFileNameW(Some(MODULE), &mut path) } as usize;
    let path = String::from_utf16_lossy(&path[..n]);
    let sub = shm::wide(&format!("{}\\InprocServer32", clsid_key()));
    let mut key = HKEY::default();
    unsafe {
        let r = RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        );
        if r != ERROR_SUCCESS {
            return r.to_hresult();
        }
        let mut hr = set_sz(key, None, &path);
        if hr.is_ok() {
            hr = set_sz(key, Some("ThreadingModel"), "Both");
        }
        let _ = RegCloseKey(key);
        if hr.is_ok() { S_OK } else { hr }
    }
}

#[unsafe(no_mangle)]
extern "system" fn DllUnregisterServer() -> HRESULT {
    let sub = shm::wide(&clsid_key());
    let r = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(sub.as_ptr())) };
    if r == ERROR_SUCCESS { S_OK } else { r.to_hresult() }
}

/// PROPSETID_VIDCAP_VIDEOPROCAMP / _CAMERACONTROL: what a camera settings
/// dialog (OBS "Configure Video") asks for. We have no such controls; the
/// hub's window is the settings UI, so the query asks the hub to open it.
pub(crate) fn on_ks_property(property: *const windows::Win32::Media::KernelStreaming::KSIDENTIFIER, len: u32) {
    const VIDEOPROCAMP: windows_core::GUID = windows_core::GUID::from_u128(0xc6e13360_30ac_11d0_a18c_00a0c9118956);
    const CAMERACONTROL: windows_core::GUID = windows_core::GUID::from_u128(0xc6e13370_30ac_11d0_a18c_00a0c9118956);
    if property.is_null() {
        return;
    }
    let (set, id, flags) = unsafe {
        let k = &(*property).Anonymous.Anonymous;
        (k.Set, k.Id, k.Flags)
    };
    if let Some(ch) = crate::frames::channel() {
        let g = set.to_u128();
        ch.log_query([(g >> 96) as u32, (g >> 64) as u32, (g >> 32) as u32, g as u32, id, flags, len]);
        if set == VIDEOPROCAMP || set == CAMERACONTROL {
            ch.request_show();
        } else {
            ch.note_other_query();
        }
    }
}
