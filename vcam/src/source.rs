//! The media source the Frame Server activates for the virtual camera.

use crate::log;
use crate::stream::Stream;
use std::sync::Mutex;
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_POINTER, ERROR_SET_NOT_FOUND, S_OK};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, IKsControl_Impl, KSCAMERAPROFILE_HighFrameRate, KSCAMERAPROFILE_Legacy, KSIDENTIFIER,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0};
use windows::Win32::System::Variant::VT_I8;
use windows_core::{BOOL, ComObject, GUID, HRESULT, IUnknown, Interface, PCWSTR, Ref, Result, implement, w};

struct State {
    queue: Option<IMFMediaEventQueue>,
    descriptor: Option<IMFPresentationDescriptor>,
}

#[implement(IMFMediaSourceEx, IMFAttributes, IMFGetService, IKsControl, IMFSampleAllocatorControl)]
pub struct Source {
    attrs: IMFAttributes,
    stream: ComObject<Stream>,
    st: Mutex<State>,
}

forward_attributes!(Source_Impl);

fn now_variant() -> PROPVARIANT {
    let mut inner = PROPVARIANT_0_0 { vt: VT_I8, ..Default::default() };
    inner.Anonymous.hVal = unsafe { MFGetSystemTime() };
    PROPVARIANT { Anonymous: PROPVARIANT_0 { Anonymous: std::mem::ManuallyDrop::new(inner) } }
}

fn shutdown_err() -> windows_core::Error {
    MF_E_SHUTDOWN.into()
}

impl Source {
    /// `from` carries the activator's attributes, copied into the source.
    pub fn create(from: &IMFAttributes) -> Result<IMFMediaSourceEx> {
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 8)?;
            let attrs = attrs.ok_or(windows_core::Error::from(E_POINTER))?;
            from.CopyAllItems(&attrs)?;

            let profiles = MFCreateSensorProfileCollection()?;
            let p = MFCreateSensorProfile(&KSCAMERAPROFILE_Legacy, 0, PCWSTR::null())?;
            p.AddProfileFilter(0, w!("((RES==;FRT<=30,1;SUT==))"))?;
            profiles.AddProfile(&p)?;
            let p = MFCreateSensorProfile(&KSCAMERAPROFILE_HighFrameRate, 0, PCWSTR::null())?;
            p.AddProfileFilter(0, w!("((RES==;FRT>=60,1;SUT==))"))?;
            profiles.AddProfile(&p)?;
            attrs.SetUnknown(&MF_DEVICEMFT_SENSORPROFILE_COLLECTION, &profiles)?;

            let stream = ComObject::new(Stream::new()?);
            let desc = stream.to_interface::<IMFMediaStream2>().GetStreamDescriptor()?;
            let descriptor = MFCreatePresentationDescriptor(Some(&[Some(desc)]))?;
            let source = ComObject::new(Source {
                attrs,
                stream: stream.clone(),
                st: Mutex::new(State { queue: Some(MFCreateEventQueue()?), descriptor: Some(descriptor) }),
            });
            let iface = source.to_interface::<IMFMediaSourceEx>();
            stream.set_source(Some(iface.cast()?));
            log("media source created");
            Ok(iface)
        }
    }
}

impl Source_Impl {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn queue(&self) -> Result<IMFMediaEventQueue> {
        self.lock().queue.clone().ok_or_else(shutdown_err)
    }
}

impl IMFMediaEventGenerator_Impl for Source_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        unsafe { self.queue()?.GetEvent(flags.0 as u32) }
    }
    fn BeginGetEvent(&self, cb: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        unsafe { self.queue()?.BeginGetEvent(cb.as_ref(), state.as_ref()) }
    }
    fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        unsafe { self.queue()?.EndGetEvent(result.as_ref()) }
    }
    fn QueueEvent(&self, met: u32, ext: *const GUID, hr: HRESULT, v: *const PROPVARIANT) -> Result<()> {
        unsafe { self.queue()?.QueueEventParamVar(met, ext, hr, v) }
    }
}

impl IMFMediaSource_Impl for Source_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }
    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        let d = self.lock().descriptor.clone().ok_or_else(shutdown_err)?;
        unsafe { d.Clone() }
    }
    fn Start(&self, pd: Ref<IMFPresentationDescriptor>, time_format: *const GUID, start: *const PROPVARIANT) -> Result<()> {
        let pd = pd.ok()?;
        if start.is_null() {
            return Err(E_POINTER.into());
        }
        if !time_format.is_null() && unsafe { *time_format } != GUID::zeroed() {
            return Err(E_INVALIDARG.into());
        }
        let (queue, ours) = {
            let st = self.lock();
            (st.queue.clone().ok_or_else(shutdown_err)?, st.descriptor.clone().ok_or_else(shutdown_err)?)
        };
        unsafe {
            if pd.GetStreamDescriptorCount()? != 1 {
                return Err(E_INVALIDARG.into());
            }
            let (mut selected, mut desc) = (BOOL(0), None);
            pd.GetStreamDescriptorByIndex(0, &mut selected, &mut desc)?;
            let desc = desc.ok_or(windows_core::Error::from(E_FAIL))?;
            let running = self.stream.is_running();
            if selected.as_bool() {
                ours.SelectStream(0)?;
                let unk: IUnknown = self.stream.to_interface();
                let met = if running { MEUpdatedStream } else { MENewStream };
                queue.QueueEventParamUnk(met.0 as u32, &GUID::zeroed(), S_OK, &unk)?;
                let ty = desc.GetMediaTypeHandler()?.GetCurrentMediaType()?;
                self.stream.start(Some(ty))?;
            } else if running {
                ours.DeselectStream(0)?;
                self.stream.stop()?;
            }
            let t = now_variant();
            queue.QueueEventParamVar(MESourceStarted.0 as u32, &GUID::zeroed(), S_OK, &t)?;
        }
        Ok(())
    }
    fn Stop(&self) -> Result<()> {
        let (queue, ours) = {
            let st = self.lock();
            (st.queue.clone().ok_or_else(shutdown_err)?, st.descriptor.clone().ok_or_else(shutdown_err)?)
        };
        self.stream.stop()?;
        unsafe {
            ours.DeselectStream(0)?;
            let t = now_variant();
            queue.QueueEventParamVar(MESourceStopped.0 as u32, &GUID::zeroed(), S_OK, &t)?;
        }
        Ok(())
    }
    fn Pause(&self) -> Result<()> {
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }
    fn Shutdown(&self) -> Result<()> {
        let mut st = self.lock();
        let q = st.queue.take().ok_or_else(shutdown_err)?;
        st.descriptor = None;
        drop(st);
        unsafe {
            let _ = q.Shutdown();
        }
        self.stream.shutdown();
        log("media source shutdown");
        Ok(())
    }
}

impl IMFMediaSourceEx_Impl for Source_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        Ok(self.attrs.clone())
    }
    fn GetStreamAttributes(&self, id: u32) -> Result<IMFAttributes> {
        if id != 0 {
            return Err(E_INVALIDARG.into());
        }
        Ok(self.stream.to_interface())
    }
    fn SetD3DManager(&self, _: Ref<IUnknown>) -> Result<()> {
        // Frames come from shared memory into system-memory samples; the
        // Frame Server uploads them if a consumer needs GPU surfaces.
        Ok(())
    }
}

impl IMFGetService_Impl for Source_Impl {
    fn GetService(&self, _: *const GUID, _: *const GUID, ppv: *mut *mut core::ffi::c_void) -> Result<()> {
        if !ppv.is_null() {
            unsafe { *ppv = std::ptr::null_mut() };
        }
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

impl IMFSampleAllocatorControl_Impl for Source_Impl {
    fn SetDefaultAllocator(&self, id: u32, alloc: Ref<IUnknown>) -> Result<()> {
        if id != 0 {
            return Err(E_INVALIDARG.into());
        }
        self.stream.set_allocator(alloc.as_ref())
    }
    fn GetAllocatorUsage(&self, id: u32, input: *mut u32, usage: *mut MFSampleAllocatorUsage) -> Result<()> {
        if input.is_null() || usage.is_null() {
            return Err(E_POINTER.into());
        }
        if id != 0 {
            return Err(E_INVALIDARG.into());
        }
        unsafe {
            *input = id;
            *usage = MFSampleAllocatorUsage_UsesProvidedAllocator;
        }
        Ok(())
    }
}

impl IKsControl_Impl for Source_Impl {
    fn KsProperty(&self, p: *const KSIDENTIFIER, len: u32, _: *mut core::ffi::c_void, _: u32, _: *mut u32) -> Result<()> {
        crate::on_ks_property(p, len);
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }
    fn KsMethod(&self, _: *const KSIDENTIFIER, _: u32, _: *mut core::ffi::c_void, _: u32, _: *mut u32) -> Result<()> {
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }
    fn KsEvent(&self, _: *const KSIDENTIFIER, _: u32, _: *mut core::ffi::c_void, _: u32, _: *mut u32) -> Result<()> {
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }
}
