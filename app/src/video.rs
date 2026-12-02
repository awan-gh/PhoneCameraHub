//! Hardware decode and output. H.264/HEVC access units go into the Media
//! Foundation decoder bound to a D3D11 device (DXVA), decoded surfaces stay
//! on the GPU, and the D3D11 video processor scales/converts them straight
//! into (a) an NV12 texture read back into the virtual camera's shared
//! memory, only while an app has the camera open, and (b) the preview
//! swap chain, only while the preview is shown.

use crate::vcam::Writer;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows_core::{Interface, Result};

/// Preview state shared with the UI thread.
#[derive(Default)]
pub struct PreviewCtl {
    pub enabled: AtomicBool,
    /// The window is on screen (not minimized or hidden in the tray).
    pub visible: AtomicBool,
    pub hwnd: AtomicIsize,
    pub w: AtomicU32,
    pub h: AtomicU32,
}

struct Gpu {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    vctx1: Option<ID3D11VideoContext1>,
    manager: IMFDXGIDeviceManager,
}

impl Gpu {
    fn new() -> Result<Gpu> {
        unsafe {
            let (mut device, mut ctx) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )?;
            let device = device.ok_or_else(windows_core::Error::empty)?;
            let ctx = ctx.ok_or_else(windows_core::Error::empty)?;
            // The decoder MFT uses the device from its own threads.
            let _ = ctx.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let (mut token, mut manager) = (0u32, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(windows_core::Error::empty)?;
            manager.ResetDevice(&device, token)?;
            // Lowest GPU scheduling priority: on a shared iGPU, OBS's encoder
            // and compositor should win over our scaling and copies.
            if let Ok(dxgi) = device.cast::<IDXGIDevice>() {
                let _ = dxgi.SetGPUThreadPriority(-7);
            }
            Ok(Gpu {
                vdev: device.cast()?,
                vctx: ctx.cast()?,
                vctx1: ctx.cast().ok(),
                device,
                ctx,
                manager,
            })
        }
    }

    fn texture(&self, w: u32, h: u32, fmt: DXGI_FORMAT, usage: D3D11_USAGE, bind: D3D11_BIND_FLAG, cpu: D3D11_CPU_ACCESS_FLAG) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: fmt,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: usage,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: cpu.0 as u32,
            MiscFlags: 0,
        };
        let mut t = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut t))? };
        t.ok_or_else(windows_core::Error::empty)
    }
}

/// Compressed formats the phones send.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Codec {
    H264,
    Hevc,
}

/// Decoded pixel layout.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Pix {
    Nv12,
    /// 10-bit (HLG / Apple Log HEVC).
    P010,
}

/// One decoded picture, still on the GPU.
#[derive(Clone, Copy)]
struct Frame<'a> {
    tex: &'a ID3D11Texture2D,
    slice: u32,
    w: u32,
    h: u32,
    crop: RECT,
    pix: Pix,
    /// Orientation fix for this phone, see `Xform`.
    xform: u8,
}

/// Per-phone orientation fix, applied by the video processor (free on the
/// GPU): bits 0-1 quarter turns clockwise, bit 2 mirror, bit 3 flip.
pub struct Xform;

impl Xform {
    pub const MIRROR: u8 = 4;
    pub const FLIP: u8 = 8;

    pub fn quarter_turns(x: u8) -> u8 {
        x & 3
    }
}

struct Scaler {
    key: (u32, u32, u32, u32),
    en: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
}

fn scaler<'a>(gpu: &Gpu, slot: &'a mut Option<Scaler>, key: (u32, u32, u32, u32)) -> Result<&'a Scaler> {
    if slot.as_ref().is_none_or(|s| s.key != key) {
        *slot = None;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 30, Denominator: 1 },
            InputWidth: key.0,
            InputHeight: key.1,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 30, Denominator: 1 },
            OutputWidth: key.2,
            OutputHeight: key.3,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let en = gpu.vdev.CreateVideoProcessorEnumerator(&desc)?;
            let vp = gpu.vdev.CreateVideoProcessor(&en, 0)?;
            *slot = Some(Scaler { key, en, vp });
        }
    }
    slot.as_ref().ok_or_else(windows_core::Error::empty)
}

/// Largest rect of the source's aspect centred in `w`x`h`.
fn fit(src_w: i32, src_h: i32, w: u32, h: u32) -> RECT {
    let (w, h) = (w as i64, h as i64);
    let (sw, sh) = (src_w.max(1) as i64, src_h.max(1) as i64);
    let (mut tw, mut th) = (w, w * sh / sw);
    if th > h {
        th = h;
        tw = h * sw / sh;
    }
    let (tw, th) = (tw & !1, th & !1);
    let (x, y) = (((w - tw) / 2) & !1, ((h - th) / 2) & !1);
    RECT { left: x as i32, top: y as i32, right: (x + tw) as i32, bottom: (y + th) as i32 }
}

fn blit(gpu: &Gpu, slot: &mut Option<Scaler>, f: &Frame, dst: &ID3D11Texture2D, w: u32, h: u32, rgb_out: bool) -> Result<()> {
    let sc = scaler(gpu, slot, (f.w, f.h, w, h))?;
    unsafe {
        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: f.slice },
            },
        };
        let mut iv = None;
        gpu.vdev.CreateVideoProcessorInputView(f.tex, &sc.en, &iv_desc, Some(&mut iv))?;
        let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut ov = None;
        gpu.vdev.CreateVideoProcessorOutputView(dst, &sc.en, &ov_desc, Some(&mut ov))?;
        let ov = ov.ok_or_else(windows_core::Error::empty)?;

        let vc = &gpu.vctx;
        vc.VideoProcessorSetStreamFrameFormat(&sc.vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        vc.VideoProcessorSetStreamAutoProcessingMode(&sc.vp, 0, false);
        vc.VideoProcessorSetStreamSourceRect(&sc.vp, 0, true, Some(&f.crop));
        // A quarter turn swaps the picture's sides, so letterbox the turned shape.
        let turns = Xform::quarter_turns(f.xform);
        let (cw, ch) = (f.crop.right - f.crop.left, f.crop.bottom - f.crop.top);
        let target = if turns % 2 == 1 { fit(ch, cw, w, h) } else { fit(cw, ch, w, h) };
        // The whole surface is the target (so the bars get the background
        // colour); the picture goes into its letterboxed place.
        let full = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
        vc.VideoProcessorSetOutputTargetRect(&sc.vp, true, Some(&full));
        vc.VideoProcessorSetStreamDestRect(&sc.vp, 0, true, Some(&target));
        let rotation = [D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY, D3D11_VIDEO_PROCESSOR_ROTATION_90, D3D11_VIDEO_PROCESSOR_ROTATION_180, D3D11_VIDEO_PROCESSOR_ROTATION_270][turns as usize];
        vc.VideoProcessorSetStreamRotation(&sc.vp, 0, turns != 0, rotation);
        let black = if rgb_out {
            D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } } }
        } else {
            D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { YCbCr: D3D11_VIDEO_COLOR_YCbCrA { Y: 0.0625, Cb: 0.5, Cr: 0.5, A: 1.0 } } }
        };
        vc.VideoProcessorSetOutputBackgroundColor(&sc.vp, !rgb_out, &black);
        if let Some(vc1) = &gpu.vctx1 {
            let input = if f.pix == Pix::P010 {
                DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020
            } else {
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
            };
            let output = if rgb_out { DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 } else { DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709 };
            vc1.VideoProcessorSetStreamColorSpace1(&sc.vp, 0, input);
            let (mirror, flip) = (f.xform & Xform::MIRROR != 0, f.xform & Xform::FLIP != 0);
            vc1.VideoProcessorSetStreamMirror(&sc.vp, 0, mirror || flip, mirror, flip);
            vc1.VideoProcessorSetOutputColorSpace1(&sc.vp, output);
        }
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(iv),
            ..Default::default()
        };
        let r = vc.VideoProcessorBlt(&sc.vp, &ov, 0, std::slice::from_ref(&stream));
        ManuallyDrop::drop(&mut stream.pInputSurface);
        r
    }
}

// ---- decoder ------------------------------------------------------------------

struct Decoder {
    mft: IMFTransform,
    provides: bool,
    out_size: u32,
    w: u32,
    h: u32,
    crop: RECT,
    pix: Pix,
    upload: Option<ID3D11Texture2D>,
}

impl Decoder {
    fn new(codec: Codec, size: (u32, u32), gpu: &Gpu) -> Result<Decoder> {
        unsafe {
            let input = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: match codec {
                    Codec::H264 => MFVideoFormat_H264,
                    Codec::Hevc => MFVideoFormat_HEVC,
                },
            };
            let (mut arr, mut n) = (std::ptr::null_mut(), 0u32);
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                None,
                &mut arr,
                &mut n,
            )?;
            let acts: Vec<Option<IMFActivate>> = (0..n as usize).map(|i| (*arr.add(i)).take()).collect();
            CoTaskMemFree(Some(arr as _));
            let act = acts.into_iter().flatten().next().ok_or(windows_core::Error::from(MF_E_TOPO_CODEC_NOT_FOUND))?;
            let mft: IMFTransform = act.ActivateObject()?;
            let attrs = mft.GetAttributes()?;
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0 {
                let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize);
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            // Surfaces beyond the reference frames: we consume each frame at
            // once, so keep the decoder's pool (and its memory) minimal.
            if let Ok(out) = mft.GetOutputStreamAttributes(0) {
                let _ = out.SetUINT32(&MF_SA_MINIMUM_OUTPUT_SAMPLE_COUNT, 1);
                let _ = out.SetUINT32(&MF_SA_MINIMUM_OUTPUT_SAMPLE_COUNT_PROGRESSIVE, 1);
            }
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &input.guidSubtype)?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            // The HEVC decoder refuses an input type without a size; the real
            // size from the bitstream arrives as a stream change if it differs.
            t.SetUINT64(&MF_MT_FRAME_SIZE, ((size.0.max(16) as u64) << 32) | size.1.max(16) as u64)?;
            mft.SetInputType(0, &t, 0)?;
            let mut d = Decoder { mft, provides: false, out_size: 0, w: 0, h: 0, crop: RECT::default(), pix: Pix::Nv12, upload: None };
            d.pick_output()?;
            let _ = d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            Ok(d)
        }
    }

    fn pick_output(&mut self) -> Result<()> {
        unsafe {
            // NV12 first; P010 for 10-bit HEVC.
            let rank = |p: Pix| match p {
                Pix::Nv12 => 0,
                Pix::P010 => 1,
            };
            let mut chosen: Option<(IMFMediaType, Pix)> = None;
            for i in 0.. {
                let Ok(t) = self.mft.GetOutputAvailableType(0, i) else { break };
                let sub = t.GetGUID(&MF_MT_SUBTYPE)?;
                let pix = if sub == MFVideoFormat_NV12 {
                    Pix::Nv12
                } else if sub == MFVideoFormat_P010 {
                    Pix::P010
                } else {
                    continue;
                };
                if chosen.as_ref().is_none_or(|c| rank(pix) < rank(c.1)) {
                    chosen = Some((t, pix));
                }
            }
            let (t, pix) = chosen.ok_or(windows_core::Error::from(MF_E_INVALIDMEDIATYPE))?;
            self.mft.SetOutputType(0, &t, 0)?;
            let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            self.w = (size >> 32) as u32;
            self.h = size as u32;
            self.pix = pix;
            crate::log(&format!("decoder output {pix:?}"));
            self.crop = RECT { left: 0, top: 0, right: self.w as i32, bottom: self.h as i32 };
            let mut area = [0u8; 16];
            if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None).is_ok() {
                let x = i16::from_le_bytes([area[2], area[3]]) as i32;
                let y = i16::from_le_bytes([area[6], area[7]]) as i32;
                let cx = i32::from_le_bytes(area[8..12].try_into().unwrap());
                let cy = i32::from_le_bytes(area[12..16].try_into().unwrap());
                if cx > 0 && cy > 0 {
                    self.crop = RECT { left: x, top: y, right: x + cx, bottom: y + cy };
                }
            }
            let info = self.mft.GetOutputStreamInfo(0)?;
            let flags = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            self.provides = info.dwFlags & flags != 0;
            self.out_size = info.cbSize;
            self.upload = None;
        }
        Ok(())
    }

    fn feed(&mut self, gpu: &Gpu, au: &[u8], pts_ns: u64, on_frame: &mut dyn FnMut(&Frame)) -> Result<()> {
        unsafe {
            let sample = MFCreateSample()?;
            let buf = MFCreateMemoryBuffer(au.len() as u32)?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(au.as_ptr(), p, au.len());
            buf.Unlock()?;
            buf.SetCurrentLength(au.len() as u32)?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime((pts_ns / 100) as i64)?;
            for _ in 0..4 {
                match self.mft.ProcessInput(0, &sample, 0) {
                    Ok(()) => break,
                    Err(e) if e.code() == MF_E_NOTACCEPTING => self.drain(gpu, on_frame)?,
                    Err(e) => return Err(e),
                }
            }
        }
        self.drain(gpu, on_frame)
    }

    fn drain(&mut self, gpu: &Gpu, on_frame: &mut dyn FnMut(&Frame)) -> Result<()> {
        loop {
            let own = if self.provides {
                None
            } else {
                let s = unsafe { MFCreateSample()? };
                unsafe { s.AddBuffer(&MFCreateMemoryBuffer(self.out_size.max(1))?)? };
                Some(s)
            };
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(own),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = unsafe { self.mft.ProcessOutput(0, &mut out, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut out[0].pSample) };
            unsafe { ManuallyDrop::drop(&mut out[0].pEvents) };
            match r {
                Ok(()) => {
                    if let Some(s) = sample {
                        self.emit(gpu, &s, on_frame)?;
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.pick_output()?,
                Err(e) => return Err(e),
            }
        }
    }

    fn emit(&mut self, gpu: &Gpu, s: &IMFSample, on_frame: &mut dyn FnMut(&Frame)) -> Result<()> {
        unsafe {
            let buf = s.GetBufferByIndex(0)?;
            if let Ok(dx) = buf.cast::<IMFDXGIBuffer>() {
                let mut raw = std::ptr::null_mut();
                dx.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
                let tex = ID3D11Texture2D::from_raw(raw);
                let slice = dx.GetSubresourceIndex()?;
                on_frame(&Frame { tex: &tex, slice, w: self.w, h: self.h, crop: self.crop, pix: self.pix, xform: 0 });
                return Ok(());
            }
            // Software decoder output (no hardware decoder): upload to a
            // texture. 2D buffers give their pitch; plain ones are packed.
            if self.upload.is_none() {
                let fmt = match self.pix {
                    Pix::Nv12 => DXGI_FORMAT_NV12,
                    Pix::P010 => DXGI_FORMAT_P010,
                };
                self.upload = Some(gpu.texture(self.w, self.h, fmt, D3D11_USAGE_DEFAULT, D3D11_BIND_DECODER, D3D11_CPU_ACCESS_FLAG(0))
                    .or_else(|_| gpu.texture(self.w, self.h, fmt, D3D11_USAGE_DEFAULT, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_FLAG(0)))?);
            }
            let Some(up) = self.upload.clone() else { return Ok(()) };
            if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                let (mut scan, mut pitch) = (std::ptr::null_mut(), 0i32);
                b2.Lock2D(&mut scan, &mut pitch)?;
                gpu.ctx.UpdateSubresource(&up, 0, None, scan as _, pitch as u32, 0);
                b2.Unlock2D()?;
            } else {
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len))?;
                let pitch = match self.pix {
                    Pix::Nv12 => self.w,
                    Pix::P010 => self.w * 2,
                };
                gpu.ctx.UpdateSubresource(&up, 0, None, p as _, pitch, 0);
                buf.Unlock()?;
            }
            on_frame(&Frame { tex: &up, slice: 0, w: self.w, h: self.h, crop: self.crop, pix: self.pix, xform: 0 });
        }
        Ok(())
    }
}

// ---- outputs --------------------------------------------------------------------

struct VcamOut {
    writer: Option<Writer>,
    next_open: Instant,
    /// Render target + two staging copies: each frame is read back one frame
    /// later, so the CPU never waits for (or stalls) the GPU.
    target: Option<(u32, u32, ID3D11Texture2D, [ID3D11Texture2D; 2])>,
    /// Staging slot holding a copied frame not yet read back.
    pending: Option<usize>,
    next: usize,
    scaler: Option<Scaler>,
    last: Instant,
}

impl VcamOut {
    fn new() -> VcamOut {
        VcamOut { writer: None, next_open: Instant::now(), target: None, pending: None, next: 0, scaler: None, last: Instant::now() }
    }

    fn wanted(&mut self) -> Option<(u32, u32, u32)> {
        if self.writer.is_none() && Instant::now() >= self.next_open {
            self.writer = Writer::open();
            self.next_open = Instant::now() + Duration::from_secs(1);
        }
        let want = self.writer.as_ref()?.wanted();
        if want.is_none() {
            self.release();
        }
        want
    }

    /// Frees the GPU memory while unused.
    fn release(&mut self) {
        self.target = None;
        self.pending = None;
        self.scaler = None;
    }

    fn push(&mut self, gpu: &Gpu, f: &Frame, (w, h, fps): (u32, u32, u32)) -> Result<()> {
        // Skip frames beyond twice what the consumer takes. Matching its rate
        // exactly made the two clocks beat: a repeated frame, then a skipped
        // one (about 1 in 5 at 30 fps from a 60 fps phone).
        let now = Instant::now();
        if now.duration_since(self.last) < Duration::from_micros(450_000 / fps as u64) {
            return Ok(());
        }
        self.last = now;
        if self.target.as_ref().is_none_or(|t| (t.0, t.1) != (w, h)) {
            let rt = gpu.texture(w, h, DXGI_FORMAT_NV12, D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_FLAG(0))?;
            let st = || gpu.texture(w, h, DXGI_FORMAT_NV12, D3D11_USAGE_STAGING, D3D11_BIND_FLAG(0), D3D11_CPU_ACCESS_READ);
            self.target = Some((w, h, rt, [st()?, st()?]));
            self.pending = None;
        }
        let Some((_, _, rt, st)) = &self.target else { return Ok(()) };
        let slot = self.next;
        self.next ^= 1;
        // Same size and format as the consumer wants (1080p phone, 1080p
        // OBS): copy the decoded picture straight to staging and skip the
        // video processor, saving a full-frame GPU pass per frame.
        let c = f.crop;
        let direct = f.pix == Pix::Nv12 && f.xform == 0 && (c.right - c.left, c.bottom - c.top) == (w as i32, h as i32) && c.left % 2 == 0 && c.top % 2 == 0;
        unsafe {
            if direct {
                let bx = D3D11_BOX { left: c.left as u32, top: c.top as u32, front: 0, right: c.right as u32, bottom: c.bottom as u32, back: 1 };
                gpu.ctx.CopySubresourceRegion(&st[slot], 0, 0, 0, 0, f.tex, f.slice, Some(&bx));
            } else {
                blit(gpu, &mut self.scaler, f, rt, w, h, false)?;
                gpu.ctx.CopyResource(&st[slot], rt);
            }
            // Read back the previous frame's copy, which the GPU has finished by now.
            if let (Some(prev), Some(writer)) = (self.pending.replace(slot), &self.writer) {
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                gpu.ctx.Map(&st[prev], 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                let pitch = m.RowPitch as usize;
                let src = m.pData as *const u8;
                writer.write(w, h, |dst| {
                    let wu = w as usize;
                    for row in 0..(h as usize * 3 / 2) {
                        std::ptr::copy_nonoverlapping(src.add(row * pitch), dst.add(row * wu), wu);
                    }
                });
                gpu.ctx.Unmap(&st[prev], 0);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct PreviewOut {
    swap: Option<(isize, u32, u32, IDXGISwapChain1)>,
    scaler: Option<Scaler>,
}

impl PreviewOut {
    fn push(&mut self, gpu: &Gpu, ctl: &PreviewCtl, f: &Frame) -> Result<()> {
        let hwnd = ctl.hwnd.load(Ordering::Relaxed);
        let (w, h) = (ctl.w.load(Ordering::Relaxed).max(2), ctl.h.load(Ordering::Relaxed).max(2));
        match &self.swap {
            Some((hw, sw, sh, sc)) if *hw == hwnd => {
                if (*sw, *sh) != (w, h) {
                    unsafe { sc.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))? };
                    let sc = sc.clone();
                    self.swap = Some((hwnd, w, h, sc));
                }
            }
            _ => unsafe {
                self.swap = None;
                let dxgi: IDXGIDevice = gpu.device.cast()?;
                let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: w,
                    Height: h,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    Flags: 0,
                    ..Default::default()
                };
                let sc = factory.CreateSwapChainForHwnd(&gpu.device, HWND(hwnd as _), &desc, None, None)?;
                self.swap = Some((hwnd, w, h, sc));
            },
        }
        let Some((_, w, h, sc)) = &self.swap else { return Ok(()) };
        unsafe {
            let back: ID3D11Texture2D = sc.GetBuffer(0)?;
            blit(gpu, &mut self.scaler, f, &back, *w, *h, true)?;
            let _ = sc.Present(0, DXGI_PRESENT(0));
        }
        Ok(())
    }
}

// ---- hub + per-source pipelines ---------------------------------------------------

struct Outputs {
    vcam: VcamOut,
    preview: PreviewOut,
}

/// Shared by every source: the GPU, the virtual camera + preview outputs,
/// and which source is live. Switching is seamless: the previous source
/// keeps feeding the outputs (`shown`) until the new live source decodes
/// its first frame; after that only the live source decodes at all.
pub struct Hub {
    /// Weak: the device (and the GPU driver's memory) goes away when no
    /// pipeline is decoding.
    gpu: Mutex<std::sync::Weak<Gpu>>,
    out: Mutex<Outputs>,
    pub live: AtomicU64,
    pub shown: AtomicU64,
    pub ctl: PreviewCtl,
}

// D3D11 device: free-threaded; immediate context is multithread-protected
// and every output blit runs under the `out` mutex.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

impl Hub {
    pub fn new() -> Arc<Hub> {
        Arc::new(Hub {
            gpu: Mutex::new(std::sync::Weak::new()),
            out: Mutex::new(Outputs {
                vcam: VcamOut::new(),
                preview: PreviewOut::default(),
            }),
            live: AtomicU64::new(0),
            shown: AtomicU64::new(0),
            ctl: PreviewCtl::default(),
        })
    }

    fn gpu(&self) -> std::result::Result<Arc<Gpu>, VideoError> {
        let mut g = self.gpu.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(gpu) = g.upgrade() {
            return Ok(gpu);
        }
        let gpu = Arc::new(Gpu::new().map_err(|e| VideoError::Other(format!("Direct3D 11: {e}")))?);
        *g = Arc::downgrade(&gpu);
        Ok(gpu)
    }

    fn show_preview(&self) -> bool {
        self.ctl.enabled.load(Ordering::Relaxed)
            && self.ctl.visible.load(Ordering::Relaxed)
            && self.ctl.hwnd.load(Ordering::Relaxed) != 0
    }

    /// Someone looks at the picture: an app has the webcam open, or the
    /// preview is on screen.
    fn watched(&self) -> bool {
        self.show_preview() || self.out.lock().unwrap_or_else(|e| e.into_inner()).vcam.wanted().is_some()
    }

    /// Drops every GPU object the outputs hold, then hands the freed pages
    /// back to Windows.
    fn release_outputs(&self) {
        {
            let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
            out.vcam.release();
            out.preview = PreviewOut::default();
        }
        // Nothing on screen now (the UI hides the empty preview window).
        self.shown.store(0, Ordering::Release);
        if self.gpu.lock().unwrap_or_else(|e| e.into_inner()).upgrade().is_none() {
            trim_memory();
        }
    }

    /// Whether the outputs are fed by source `id` right now.
    pub fn is_shown(&self, id: u64) -> bool {
        self.shown.load(Ordering::Acquire) == id
    }
}

pub struct Pipeline {
    id: u64,
    hub: Arc<Hub>,
    gpu: Option<Arc<Gpu>>,
    dec: Option<Decoder>,
    codec: Codec,
    size: (u32, u32),
    need_key: bool,
    idle_since: Option<Instant>,
    pub frames: u64,
    /// Compressed bytes received (for the bitrate readout).
    pub bytes: u64,
    /// This phone's orientation fix (`Xform` bits), set from the UI.
    pub xform: Arc<std::sync::atomic::AtomicU8>,
}

/// Lets Windows page out what the process no longer touches (the GPU
/// driver's leftovers after the device is gone).
pub fn trim_memory() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// Nobody watching for this long: stop decoding and free the GPU.
const IDLE_RELEASE: Duration = Duration::from_secs(3);

pub enum VideoError {
    /// No decoder for this codec (HEVC Video Extensions missing).
    NoDecoder(Codec),
    Other(String),
}

impl Pipeline {
    pub fn new(id: u64, hub: Arc<Hub>) -> Pipeline {
        Pipeline { id, hub, gpu: None, dec: None, codec: Codec::H264, size: (1920, 1080), need_key: true, idle_since: None, frames: 0, bytes: 0, xform: Default::default() }
    }

    /// From VIDEO_CONFIG / the stream request; size 0 keeps the last hint.
    pub fn set_codec(&mut self, codec: Codec, w: u32, h: u32) {
        if w > 0 && h > 0 {
            self.size = (w, h);
        }
        if codec != self.codec {
            self.codec = codec;
            self.dec = None;
            self.need_key = true;
        }
    }

    /// On air, or still on screen while a switch to another phone completes.
    pub fn on_air(&self) -> bool {
        self.hub.live.load(Ordering::Acquire) == self.id || self.hub.is_shown(self.id)
    }

    /// Connection ended: drop the decoder; release the preview if ours.
    pub fn reset(&mut self) {
        self.dec = None;
        self.gpu = None;
        self.need_key = true;
        if self.hub.is_shown(self.id) {
            self.hub.release_outputs();
        }
    }

    pub fn push(&mut self, au: &[u8], keyframe: bool, pts_ns: u64) -> std::result::Result<(), VideoError> {
        self.bytes += au.len() as u64;
        let hub = self.hub.clone();
        let id = self.id;
        if hub.live.load(Ordering::Acquire) != id && !hub.is_shown(id) {
            // Not on air: spend nothing until selected.
            self.dec = None;
            self.gpu = None;
            self.need_key = true;
            return Ok(());
        }
        if hub.watched() {
            self.idle_since = None;
        } else if self.idle_since.get_or_insert_with(Instant::now).elapsed() > IDLE_RELEASE {
            // On air but unwatched: decode nothing until an app opens the
            // webcam (or the preview shows); it restarts at the next keyframe.
            if self.gpu.is_some() {
                self.dec = None;
                self.gpu = None;
                self.need_key = true;
                hub.release_outputs();
            }
            return Ok(());
        }
        if self.need_key && !keyframe {
            return Ok(());
        }
        if self.gpu.is_none() {
            self.gpu = Some(hub.gpu()?);
        }
        let Some(gpu) = self.gpu.clone() else { return Ok(()) };
        if self.dec.is_none() {
            match Decoder::new(self.codec, self.size, &gpu) {
                Ok(d) => self.dec = Some(d),
                Err(e) if e.code() == MF_E_TOPO_CODEC_NOT_FOUND => return Err(VideoError::NoDecoder(self.codec)),
                Err(e) => return Err(VideoError::Other(format!("decoder: {e}"))),
            }
        }
        self.need_key = false;
        let mut errs = None;
        let mut frames = 0;
        let xform = self.xform.load(Ordering::Relaxed);
        let mut on_frame = |f: &Frame| {
            frames += 1;
            let f = &Frame { xform, ..*f };
            if hub.live.load(Ordering::Acquire) == id {
                hub.shown.store(id, Ordering::Release);
            }
            if !hub.is_shown(id) {
                return;
            }
            let mut out = hub.out.lock().unwrap_or_else(|e| e.into_inner());
            let out = &mut *out;
            if let Some(want) = out.vcam.wanted() {
                if let Err(e) = out.vcam.push(&gpu, f, want) {
                    errs = Some(format!("camera output: {e}"));
                }
            }
            if !hub.show_preview() {
                out.preview = PreviewOut::default();
            } else if let Err(e) = out.preview.push(&gpu, &hub.ctl, f) {
                errs = Some(format!("preview: {e}"));
                out.preview = PreviewOut::default();
            }
        };
        let r = self.dec.as_mut().map(|d| d.feed(&gpu, au, pts_ns, &mut on_frame));
        self.frames += frames;
        if let Some(Err(e)) = r {
            self.dec = None;
            self.need_key = true;
            return Err(VideoError::Other(format!("decode: {e}")));
        }
        errs.map_or(Ok(()), |e| Err(VideoError::Other(e)))
    }
}

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn fit_letterboxes() {
        let r = fit(1920, 1080, 640, 480);
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 60, 640, 420));
        let r = fit(1920, 1080, 1280, 720);
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 1280, 720));
    }
}

