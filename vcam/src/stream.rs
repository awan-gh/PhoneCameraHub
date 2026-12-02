//! The camera's single video stream. A worker thread paces delivery: it
//! wakes on the app's frame-ready event (or after one frame interval, so a
//! missing app still yields frames) and answers queued RequestSample calls
//! with the latest frame.

use crate::frames::{self, channel};
use crate::log;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{CloseHandle, E_POINTER, ERROR_SET_NOT_FOUND, HANDLE, S_OK, WAIT_OBJECT_0};
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER, PINNAME_VIDEO_CAPTURE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};
use windows_core::{GUID, HRESULT, IUnknown, Interface, Ref, Result, implement};

/// (width, height, fps). The first entry is the default type.
pub const MODES: &[(u32, u32, u32)] = &[
    (1920, 1080, 30),
    (1920, 1080, 60),
    (1280, 720, 30),
    (1280, 720, 60),
    (3840, 2160, 30),
    (960, 540, 30),
    (640, 360, 30),
    (640, 480, 30),
];

const NV12_FOURCC: u32 = u32::from_le_bytes(*b"NV12");

/// Streams running in this process; the channel is inactive at zero.
static RUNNING: AtomicU32 = AtomicU32::new(0);

struct State {
    queue: Option<IMFMediaEventQueue>,
    allocator: Option<IMFVideoSampleAllocatorEx>,
    state: MF_STREAM_STATE,
    pending: VecDeque<Option<IUnknown>>,
    size: (u32, u32, u32),
}

struct Shared {
    st: Mutex<State>,
    stop: HANDLE,
}
// MF objects used here are free-threaded; the mutex serialises access.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Drop for Shared {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.stop);
        }
    }
}

#[implement(IMFMediaStream2, IMFAttributes, IKsControl)]
pub struct Stream {
    attrs: IMFAttributes,
    descriptor: IMFStreamDescriptor,
    source: Mutex<Option<IMFMediaSource>>,
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

forward_attributes!(Stream_Impl);

fn media_type(w: u32, h: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        t.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        t.SetUINT32(&MF_MT_DEFAULT_STRIDE, w)?;
        t.SetUINT32(&MF_MT_SAMPLE_SIZE, (w * h * 3 / 2) as u32)?;
        t.SetUINT32(&MF_MT_AVG_BITRATE, w * h * 12 * fps)?;
        Ok(t)
    }
}

impl Stream {
    pub fn new() -> Result<Stream> {
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 8)?;
            let attrs = attrs.ok_or(windows_core::Error::from(E_POINTER))?;
            attrs.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
            attrs.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
            attrs.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
            attrs.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MFFrameSourceTypes_Color.0 as u32)?;

            let types = MODES
                .iter()
                .map(|&(w, h, f)| media_type(w, h, f).map(Some))
                .collect::<Result<Vec<_>>>()?;
            let descriptor = MFCreateStreamDescriptor(0, &types)?;
            descriptor.GetMediaTypeHandler()?.SetCurrentMediaType(types[0].as_ref())?;

            let stop = CreateEventW(None, true, false, None)?;
            Ok(Stream {
                attrs,
                descriptor,
                source: Mutex::new(None),
                shared: Arc::new(Shared {
                    st: Mutex::new(State {
                        queue: Some(MFCreateEventQueue()?),
                        allocator: None,
                        state: MF_STREAM_STATE_STOPPED,
                        pending: VecDeque::new(),
                        size: (MODES[0].0, MODES[0].1, MODES[0].2),
                    }),
                    stop,
                }),
                worker: Mutex::new(None),
            })
        }
    }

    pub fn set_source(&self, source: Option<IMFMediaSource>) {
        *self.source.lock().unwrap_or_else(|e| e.into_inner()) = source;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_running(&self) -> bool {
        self.lock().state != MF_STREAM_STATE_STOPPED
    }

    pub fn set_allocator(&self, unk: Option<&IUnknown>) -> Result<()> {
        let alloc = unk.ok_or(windows_core::Error::from(E_POINTER))?.cast::<IMFVideoSampleAllocatorEx>()?;
        self.lock().allocator = Some(alloc);
        Ok(())
    }

    /// Starts with `ty`, or the descriptor's current type when None.
    pub fn start(&self, ty: Option<IMFMediaType>) -> Result<()> {
        let ty = match ty {
            Some(t) => t,
            None => unsafe { self.descriptor.GetMediaTypeHandler()?.GetCurrentMediaType()? },
        };
        let (size, rate) = unsafe { (ty.GetUINT64(&MF_MT_FRAME_SIZE)?, ty.GetUINT64(&MF_MT_FRAME_RATE)?) };
        let (w, h) = ((size >> 32) as u32, size as u32);
        let (num, den) = ((rate >> 32) as u32, (rate as u32).max(1));
        let fps = (num / den).clamp(1, 240);
        if w == 0 || h == 0 || w > crate::shm::MAX_W || h > crate::shm::MAX_H {
            return Err(MF_E_INVALIDMEDIATYPE.into());
        }
        {
            let mut st = self.lock();
            let queue = st.queue.clone().ok_or(windows_core::Error::from(MF_E_SHUTDOWN))?;
            if let Some(a) = &st.allocator {
                unsafe { a.InitializeSampleAllocator(10, &ty)? };
            }
            let was_stopped = st.state == MF_STREAM_STATE_STOPPED;
            st.size = (w, h, fps);
            st.state = MF_STREAM_STATE_RUNNING;
            unsafe { queue.QueueEventParamVar(MEStreamStarted.0 as u32, &GUID::zeroed(), S_OK, std::ptr::null())? };
            if was_stopped {
                RUNNING.fetch_add(1, Ordering::SeqCst);
            }
        }
        if let Some(ch) = channel() {
            ch.set_wanted(true, w, h, fps);
        }
        log(&format!("stream start {w}x{h}@{fps}"));
        self.spawn_worker();
        Ok(())
    }

    pub fn stop(&self) -> Result<()> {
        self.join_worker();
        let mut st = self.lock();
        if st.state == MF_STREAM_STATE_STOPPED {
            return Ok(());
        }
        st.state = MF_STREAM_STATE_STOPPED;
        st.pending.clear();
        if let Some(a) = &st.allocator {
            unsafe {
                let _ = a.UninitializeSampleAllocator();
            }
        }
        if let Some(q) = &st.queue {
            unsafe {
                let _ = q.QueueEventParamVar(MEStreamStopped.0 as u32, &GUID::zeroed(), S_OK, std::ptr::null());
            }
        }
        if RUNNING.fetch_sub(1, Ordering::SeqCst) == 1 {
            if let Some(ch) = channel() {
                ch.set_wanted(false, 0, 0, 0);
            }
        }
        log("stream stop");
        Ok(())
    }

    pub fn shutdown(&self) {
        let _ = self.stop();
        let mut st = self.lock();
        if let Some(q) = st.queue.take() {
            unsafe {
                let _ = q.Shutdown();
            }
        }
        st.allocator = None;
        drop(st);
        self.set_source(None);
    }

    fn spawn_worker(&self) {
        let mut w = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        if w.is_some() {
            return;
        }
        unsafe {
            let _ = windows::Win32::System::Threading::ResetEvent(self.shared.stop);
        }
        let shared = self.shared.clone();
        *w = std::thread::Builder::new()
            .name("lenslink-vcam".into())
            .spawn(move || worker(shared))
            .ok();
    }

    fn join_worker(&self) {
        let handle = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            unsafe {
                let _ = SetEvent(self.shared.stop);
            }
            let _ = h.join();
        }
    }
}

fn worker(shared: Arc<Shared>) {
    let ch = channel();
    loop {
        let fps = shared.st.lock().map(|s| s.size.2).unwrap_or(30).max(1);
        let timeout = 1000 / fps;
        let r = unsafe {
            match ch {
                Some(c) => WaitForMultipleObjects(&[shared.stop, c.event], false, timeout),
                None => WaitForMultipleObjects(&[shared.stop], false, timeout),
            }
        };
        if r == WAIT_OBJECT_0 {
            return;
        }
        if let Some(c) = ch {
            c.beat();
        }
        let mut st = shared.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.state != MF_STREAM_STATE_RUNNING {
            continue;
        }
        while let Some(token) = st.pending.pop_front() {
            if let Err(e) = deliver(&st, token.as_ref()) {
                log(&format!("deliver failed: {e}"));
                break;
            }
        }
    }
}

fn deliver(st: &State, token: Option<&IUnknown>) -> Result<()> {
    let (w, h, fps) = st.size;
    let queue = st.queue.as_ref().ok_or(windows_core::Error::from(MF_E_SHUTDOWN))?;
    unsafe {
        let sample = match &st.allocator {
            Some(a) => a.AllocateSample()?,
            None => {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreate2DMediaBuffer(w, h, NV12_FOURCC, false)?)?;
                s
            }
        };
        let buffer = sample.GetBufferByIndex(0)?;
        if let Ok(b2) = buffer.cast::<IMF2DBuffer2>() {
            let (mut scan, mut pitch, mut start, mut len) = (std::ptr::null_mut(), 0i32, std::ptr::null_mut(), 0u32);
            b2.Lock2DSize(MF2DBuffer_LockFlags_Write, &mut scan, &mut pitch, &mut start, &mut len)?;
            fill(scan, pitch.unsigned_abs() as usize, w, h);
            b2.Unlock2D()?;
        } else {
            let (mut ptr, mut max) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut ptr, Some(&mut max), None)?;
            if (max as usize) >= crate::shm::nv12_bytes(w, h) {
                fill(ptr, w as usize, w, h);
            }
            buffer.Unlock()?;
            buffer.SetCurrentLength(crate::shm::nv12_bytes(w, h) as u32)?;
        }
        sample.SetSampleTime(MFGetSystemTime())?;
        sample.SetSampleDuration(10_000_000 / fps as i64)?;
        if let Some(t) = token {
            sample.SetUnknown(&MFSampleExtension_Token, t)?;
        }
        queue.QueueEventParamUnk(MEMediaSample.0 as u32, &GUID::zeroed(), S_OK, &sample)?;
    }
    Ok(())
}

unsafe fn fill(dst: *mut u8, pitch: usize, w: u32, h: u32) {
    if let Some(c) = channel() {
        // One retry covers the app flipping slots mid-copy.
        if c.read_latest(w, h, dst, pitch) || c.read_latest(w, h, dst, pitch) {
            return;
        }
    }
    unsafe { frames::fill_black(dst, pitch, w, h) };
}

impl IMFMediaEventGenerator_Impl for Stream_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        let q = self.lock().queue.clone().ok_or(windows_core::Error::from(MF_E_SHUTDOWN))?;
        unsafe { q.GetEvent(flags.0 as u32) }
    }
    fn BeginGetEvent(&self, cb: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        let q = self.lock().queue.clone().ok_or(windows_core::Error::from(MF_E_SHUTDOWN))?;
        unsafe { q.BeginGetEvent(cb.as_ref(), state.as_ref()) }
    }
    fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        let q = self.lock().queue.clone().ok_or(windows_core::Error::from(MF_E_SHUTDOWN))?;
        unsafe { q.EndGetEvent(result.as_ref()) }
    }
    fn QueueEvent(&self, met: u32, ext: *const GUID, hr: HRESULT, v: *const windows::Win32::System::Com::StructuredStorage::PROPVARIANT) -> Result<()> {
        let q = self.lock().queue.clone().ok_or(windows_core::Error::from(MF_E_SHUTDOWN))?;
        unsafe { q.QueueEventParamVar(met, ext, hr, v) }
    }
}

impl IMFMediaStream_Impl for Stream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        self.source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or(MF_E_SHUTDOWN.into())
    }
    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        Ok(self.descriptor.clone())
    }
    fn RequestSample(&self, token: Ref<IUnknown>) -> Result<()> {
        let mut st = self.lock();
        if st.queue.is_none() {
            return Err(MF_E_SHUTDOWN.into());
        }
        if st.state != MF_STREAM_STATE_RUNNING {
            return Err(MF_E_MEDIA_SOURCE_WRONGSTATE.into());
        }
        st.pending.push_back(token.cloned());
        Ok(())
    }
}

impl IMFMediaStream2_Impl for Stream_Impl {
    fn SetStreamState(&self, value: MF_STREAM_STATE) -> Result<()> {
        let cur = self.lock().state;
        if cur == value {
            return Ok(());
        }
        match value {
            MF_STREAM_STATE_RUNNING => self.start(None),
            MF_STREAM_STATE_STOPPED => self.stop(),
            MF_STREAM_STATE_PAUSED if cur == MF_STREAM_STATE_RUNNING => {
                self.lock().state = value;
                Ok(())
            }
            _ => Err(MF_E_INVALID_STATE_TRANSITION.into()),
        }
    }
    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        Ok(self.lock().state)
    }
}

impl IKsControl_Impl for Stream_Impl {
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
