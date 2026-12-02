//! IMFAttributes forwarding. The Frame Server queries the activator, the
//! media source and the stream for IMFAttributes, so each of them carries an
//! inner store (MFCreateAttributes) and forwards every call to it.

macro_rules! forward_attributes {
    ($impl_ty:ty) => {
        impl windows::Win32::Media::MediaFoundation::IMFAttributes_Impl for $impl_ty {
            fn GetItem(&self, k: *const windows_core::GUID, v: *mut windows::Win32::System::Com::StructuredStorage::PROPVARIANT) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetItem)(windows_core::Interface::as_raw(&self.attrs), k, v).ok() }
            }
            fn GetItemType(&self, k: *const windows_core::GUID) -> windows_core::Result<windows::Win32::Media::MediaFoundation::MF_ATTRIBUTE_TYPE> {
                let mut out = Default::default();
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetItemType)(windows_core::Interface::as_raw(&self.attrs), k, &mut out).map(|| out) }
            }
            fn CompareItem(&self, k: *const windows_core::GUID, v: *const windows::Win32::System::Com::StructuredStorage::PROPVARIANT) -> windows_core::Result<windows_core::BOOL> {
                let mut out = Default::default();
                unsafe { (windows_core::Interface::vtable(&self.attrs).CompareItem)(windows_core::Interface::as_raw(&self.attrs), k, v, &mut out).map(|| out) }
            }
            fn Compare(&self, theirs: windows_core::Ref<windows::Win32::Media::MediaFoundation::IMFAttributes>, m: windows::Win32::Media::MediaFoundation::MF_ATTRIBUTES_MATCH_TYPE) -> windows_core::Result<windows_core::BOOL> {
                let mut out = Default::default();
                unsafe { (windows_core::Interface::vtable(&self.attrs).Compare)(windows_core::Interface::as_raw(&self.attrs), core::mem::transmute_copy(&theirs), m, &mut out).map(|| out) }
            }
            fn GetUINT32(&self, k: *const windows_core::GUID) -> windows_core::Result<u32> {
                let mut out = 0;
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetUINT32)(windows_core::Interface::as_raw(&self.attrs), k, &mut out).map(|| out) }
            }
            fn GetUINT64(&self, k: *const windows_core::GUID) -> windows_core::Result<u64> {
                let mut out = 0;
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetUINT64)(windows_core::Interface::as_raw(&self.attrs), k, &mut out).map(|| out) }
            }
            fn GetDouble(&self, k: *const windows_core::GUID) -> windows_core::Result<f64> {
                let mut out = 0.0;
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetDouble)(windows_core::Interface::as_raw(&self.attrs), k, &mut out).map(|| out) }
            }
            fn GetGUID(&self, k: *const windows_core::GUID) -> windows_core::Result<windows_core::GUID> {
                let mut out = windows_core::GUID::zeroed();
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetGUID)(windows_core::Interface::as_raw(&self.attrs), k, &mut out).map(|| out) }
            }
            fn GetStringLength(&self, k: *const windows_core::GUID) -> windows_core::Result<u32> {
                let mut out = 0;
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetStringLength)(windows_core::Interface::as_raw(&self.attrs), k, &mut out).map(|| out) }
            }
            fn GetString(&self, k: *const windows_core::GUID, buf: windows_core::PWSTR, size: u32, len: *mut u32) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetString)(windows_core::Interface::as_raw(&self.attrs), k, buf, size, len).ok() }
            }
            fn GetAllocatedString(&self, k: *const windows_core::GUID, out: *mut windows_core::PWSTR, len: *mut u32) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetAllocatedString)(windows_core::Interface::as_raw(&self.attrs), k, out, len).ok() }
            }
            fn GetBlobSize(&self, k: *const windows_core::GUID) -> windows_core::Result<u32> {
                let mut out = 0;
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetBlobSize)(windows_core::Interface::as_raw(&self.attrs), k, &mut out).map(|| out) }
            }
            fn GetBlob(&self, k: *const windows_core::GUID, buf: *mut u8, size: u32, len: *mut u32) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetBlob)(windows_core::Interface::as_raw(&self.attrs), k, buf, size, len).ok() }
            }
            fn GetAllocatedBlob(&self, k: *const windows_core::GUID, buf: *mut *mut u8, len: *mut u32) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetAllocatedBlob)(windows_core::Interface::as_raw(&self.attrs), k, buf, len).ok() }
            }
            fn GetUnknown(&self, k: *const windows_core::GUID, riid: *const windows_core::GUID, ppv: *mut *mut core::ffi::c_void) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetUnknown)(windows_core::Interface::as_raw(&self.attrs), k, riid, ppv).ok() }
            }
            fn SetItem(&self, k: *const windows_core::GUID, v: *const windows::Win32::System::Com::StructuredStorage::PROPVARIANT) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).SetItem)(windows_core::Interface::as_raw(&self.attrs), k, v).ok() }
            }
            fn DeleteItem(&self, k: *const windows_core::GUID) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).DeleteItem)(windows_core::Interface::as_raw(&self.attrs), k).ok() }
            }
            fn DeleteAllItems(&self) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).DeleteAllItems)(windows_core::Interface::as_raw(&self.attrs)).ok() }
            }
            fn SetUINT32(&self, k: *const windows_core::GUID, v: u32) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).SetUINT32)(windows_core::Interface::as_raw(&self.attrs), k, v).ok() }
            }
            fn SetUINT64(&self, k: *const windows_core::GUID, v: u64) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).SetUINT64)(windows_core::Interface::as_raw(&self.attrs), k, v).ok() }
            }
            fn SetDouble(&self, k: *const windows_core::GUID, v: f64) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).SetDouble)(windows_core::Interface::as_raw(&self.attrs), k, v).ok() }
            }
            fn SetGUID(&self, k: *const windows_core::GUID, v: *const windows_core::GUID) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).SetGUID)(windows_core::Interface::as_raw(&self.attrs), k, v).ok() }
            }
            fn SetString(&self, k: *const windows_core::GUID, v: &windows_core::PCWSTR) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).SetString)(windows_core::Interface::as_raw(&self.attrs), k, *v).ok() }
            }
            fn SetBlob(&self, k: *const windows_core::GUID, buf: *const u8, size: u32) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).SetBlob)(windows_core::Interface::as_raw(&self.attrs), k, buf, size).ok() }
            }
            fn SetUnknown(&self, k: *const windows_core::GUID, v: windows_core::Ref<windows_core::IUnknown>) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).SetUnknown)(windows_core::Interface::as_raw(&self.attrs), k, core::mem::transmute_copy(&v)).ok() }
            }
            fn LockStore(&self) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).LockStore)(windows_core::Interface::as_raw(&self.attrs)).ok() }
            }
            fn UnlockStore(&self) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).UnlockStore)(windows_core::Interface::as_raw(&self.attrs)).ok() }
            }
            fn GetCount(&self) -> windows_core::Result<u32> {
                let mut out = 0;
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetCount)(windows_core::Interface::as_raw(&self.attrs), &mut out).map(|| out) }
            }
            fn GetItemByIndex(&self, i: u32, k: *mut windows_core::GUID, v: *mut windows::Win32::System::Com::StructuredStorage::PROPVARIANT) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).GetItemByIndex)(windows_core::Interface::as_raw(&self.attrs), i, k, v).ok() }
            }
            fn CopyAllItems(&self, dest: windows_core::Ref<windows::Win32::Media::MediaFoundation::IMFAttributes>) -> windows_core::Result<()> {
                unsafe { (windows_core::Interface::vtable(&self.attrs).CopyAllItems)(windows_core::Interface::as_raw(&self.attrs), core::mem::transmute_copy(&dest)).ok() }
            }
        }
    };
}
