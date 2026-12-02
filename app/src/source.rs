//! A camera source: one phone, reached with its own app's protocol
//! (LensLink on iPhone/iPad, CameraPhone on Android) over USB or Wi-Fi.
//! Each source runs one thread that dials, retries (up to MAX_TRIES, then
//! waits for Connect) and feeds its own decoder pipeline; the hub decides
//! which one is on air.

use crate::camphone::{self, StreamParams};
use crate::proto;
use crate::transport;
use crate::ui::{SrcEv, UiMsg, post};
use crate::video::{Codec, Hub, Pipeline, VideoError};
use serde_json::{Value, json};
use std::io::Write;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    /// LensLink on iPhone / iPad.
    LensLink,
    /// CameraPhone on Android.
    CameraPhone,
}

impl Kind {
    pub fn app_name(self) -> &'static str {
        match self {
            Kind::LensLink => "LensLink",
            Kind::CameraPhone => "CameraPhone",
        }
    }
}

/// CameraPhone stream request: lens, size, rate and codec are fixed per
/// stream, so changing one re-requests it.
#[derive(Clone, PartialEq, Debug)]
pub struct CpFormat {
    pub lens: String,
    pub w: u32,
    pub h: u32,
    pub fps: u32,
    pub hevc: bool,
    /// kbit/s; 0 = automatic.
    pub bitrate: u32,
}

impl Default for CpFormat {
    fn default() -> Self {
        CpFormat { lens: String::new(), w: 1920, h: 1080, fps: 30, hevc: false, bitrate: 0 }
    }
}

#[derive(Clone)]
pub struct Config {
    pub kind: Kind,
    pub usb: bool,
    /// Wi-Fi: IP, optionally ip:port. USB: device serial, empty = first.
    pub addr: String,
    /// The user's name for this phone; empty = the name the phone reports.
    pub name: String,
    /// CameraPhone Wi-Fi PIN; empty = none (the app's default).
    pub pin: String,
    /// The name the phone last reported: finds it again when its Wi-Fi
    /// address changes.
    pub model: String,
    /// Orientation fix (video::Xform bits), done on this PC.
    pub xform: u8,
    /// Camera profiles: [{"name", "controls": [{k, v|c|on}], "xform"}].
    pub profiles: Value,
    pub cp: CpFormat,
}

impl Config {
    pub fn new(kind: Kind, usb: bool, addr: &str) -> Config {
        Config { kind, usb, addr: addr.into(), name: String::new(), pin: String::new(), model: String::new(), xform: 0, profiles: Value::Array(Vec::new()), cp: CpFormat::default() }
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "kind": if self.kind == Kind::LensLink { "lenslink" } else { "cameraphone" },
            "usb": self.usb, "addr": self.addr, "name": self.name, "model": self.model, "xform": self.xform,
            "profiles": self.profiles,
        });
        if self.kind == Kind::CameraPhone {
            v["pin"] = json!(self.pin);
            v["cp"] = json!({"lens": self.cp.lens, "w": self.cp.w, "h": self.cp.h, "fps": self.cp.fps, "hevc": self.cp.hevc, "bitrate": self.cp.bitrate});
        }
        v
    }

    pub fn from_json(v: &Value) -> Option<Config> {
        let d = CpFormat::default();
        let cp = &v["cp"];
        Some(Config {
            kind: match v["kind"].as_str()? {
                "lenslink" => Kind::LensLink,
                "cameraphone" => Kind::CameraPhone,
                _ => return None, // e.g. "awa" from earlier builds
            },
            usb: v["usb"].as_bool()?,
            addr: v["addr"].as_str().unwrap_or("").into(),
            name: v["name"].as_str().unwrap_or("").into(),
            pin: v["pin"].as_str().unwrap_or("").into(),
            model: v["model"].as_str().unwrap_or("").into(),
            xform: v["xform"].as_u64().unwrap_or(0) as u8 & 15,
            profiles: if v["profiles"].is_array() { v["profiles"].clone() } else { Value::Array(Vec::new()) },
            cp: CpFormat {
                lens: cp["lens"].as_str().unwrap_or("").into(),
                w: cp["w"].as_u64().map_or(d.w, |x| x as u32),
                h: cp["h"].as_u64().map_or(d.h, |x| x as u32),
                fps: cp["fps"].as_u64().map_or(d.fps, |x| x as u32),
                hevc: cp["hevc"].as_bool().unwrap_or(false),
                bitrate: cp["bitrate"].as_u64().unwrap_or(0) as u32,
            },
        })
    }

    fn token(&self) -> String {
        if self.usb || self.pin.trim().is_empty() { camphone::USB_TOKEN.into() } else { self.pin.trim().into() }
    }
}

struct Shared {
    stop: AtomicBool,
    /// Gave up after MAX_TRIES failures; waits for `Source::reconnect`.
    paused: AtomicBool,
    /// CameraPhone: re-request the stream (new format).
    restart: AtomicBool,
    /// LensLink: the connection (controls are written to it). CameraPhone:
    /// the stream connection (shut down to re-request it).
    sock: Mutex<Option<TcpStream>>,
    /// CameraPhone: host:port while connected.
    cp_addr: Mutex<Option<String>>,
    cfg: Mutex<Config>,
    xform: Arc<std::sync::atomic::AtomicU8>,
}

pub struct Source {
    pub id: u64,
    sh: Arc<Shared>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Source {
    pub fn start(id: u64, cfg: Config, hub: Arc<Hub>) -> Source {
        let sh = Arc::new(Shared {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            restart: AtomicBool::new(false),
            sock: Mutex::new(None),
            cp_addr: Mutex::new(None),
            cfg: Mutex::new(cfg.clone()),
            xform: Arc::new(cfg.xform.into()),
        });
        let s2 = sh.clone();
        let _ = std::thread::Builder::new().name(format!("source-{id}")).spawn(move || match cfg.kind {
            Kind::LensLink => run_lenslink(id, cfg, hub, s2),
            Kind::CameraPhone => run_cameraphone(id, hub, s2),
        });
        Source { id, sh }
    }

    pub fn config(&self) -> Config {
        lock(&self.sh.cfg).clone()
    }

    /// LensLink CONTROL command.
    pub fn send(&self, json: &str) {
        if let Some(s) = lock(&self.sh.sock).as_mut() {
            let _ = s.write_all(&proto::packet(proto::CONTROL, json.as_bytes()));
        }
    }

    /// Renames the phone (saved with its config).
    pub fn set_name(&self, name: &str) {
        lock(&self.sh.cfg).name = name.trim().to_string();
    }

    /// CameraPhone: live control change; the phone bounds-checks it
    /// against the lens.
    pub fn patch(&self, mut body: Value) {
        let Some(addr) = lock(&self.sh.cp_addr).clone() else { return };
        let cfg = self.config();
        if !cfg.cp.lens.is_empty() {
            body["lens"] = json!(cfg.cp.lens);
        }
        camphone::patch(addr, cfg.token(), body.to_string());
    }

    /// CameraPhone: lens/size/rate/codec need a new stream request.
    pub fn set_format(&self, f: CpFormat) {
        lock(&self.sh.cfg).cp = f;
        self.restart_stream();
    }

    /// CameraPhone: re-request the stream (also how manual exposure and
    /// focus go back to auto: a fresh stream starts on auto).
    pub fn restart_stream(&self) {
        self.sh.restart.store(true, Ordering::SeqCst);
        if let Some(s) = lock(&self.sh.sock).as_ref() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    /// Phone Camera app: the phone switched sides by itself (its stream
    /// keeps going), so remember the new side without re-requesting.
    pub fn note_lens(&self, lens: &str) {
        lock(&self.sh.cfg).cp.lens = lens.to_string();
    }

    /// CameraPhone: the Wi-Fi PIN (takes effect on the next connection).
    pub fn set_pin(&self, pin: &str) {
        lock(&self.sh.cfg).pin = pin.trim().to_string();
        self.sh.paused.store(false, Ordering::SeqCst);
    }

    pub fn set_profiles(&self, p: Value) {
        lock(&self.sh.cfg).profiles = p;
    }

    /// Rotation / mirror / flip, applied to the next frame.
    pub fn set_xform(&self, x: u8) {
        lock(&self.sh.cfg).xform = x;
        self.sh.xform.store(x, Ordering::Relaxed);
    }

    /// Remembers the name the phone reports; true when it changed.
    pub fn set_model(&self, model: &str) -> bool {
        let mut c = lock(&self.sh.cfg);
        let changed = c.model != model;
        c.model = model.to_string();
        changed
    }

    /// Try again after the source gave up (the Connect button).
    pub fn reconnect(&self) {
        self.sh.paused.store(false, Ordering::SeqCst);
    }

    pub fn stop(&self) {
        self.sh.stop.store(true, Ordering::SeqCst);
        if let Some(s) = lock(&self.sh.sock).take() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop();
    }
}

fn ev(id: u64, e: SrcEv) {
    post(UiMsg::Src(id, e));
}

/// Failed attempts in a row before a source stops trying on its own.
const MAX_TRIES: u32 = 3;

/// After a failed attempt: retry after `ms`, or, once MAX_TRIES attempts in a
/// row have failed, stop and wait for the user to press Connect. False when
/// the source was removed meanwhile.
fn retry(id: u64, sh: &Shared, failures: &mut u32, why: &str, ms: u64) -> bool {
    *failures += 1;
    if *failures < MAX_TRIES {
        ev(id, SrcEv::Status(format!("{why}. Retrying ({}/{MAX_TRIES})…", *failures)));
        return nap(sh, ms);
    }
    *failures = 0;
    sh.paused.store(true, Ordering::SeqCst);
    ev(id, SrcEv::Status(format!("{why}. Stopped trying; press Connect to try again.")));
    ev(id, SrcEv::Paused(true));
    while sh.paused.load(Ordering::SeqCst) {
        if !nap(sh, 200) {
            return false;
        }
    }
    ev(id, SrcEv::Paused(false));
    !sh.stop.load(Ordering::SeqCst)
}

/// Sleeps `ms` unless stopped; false when stopped.
fn nap(sh: &Shared, ms: u64) -> bool {
    for _ in 0..ms / 100 {
        if sh.stop.load(Ordering::SeqCst) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !sh.stop.load(Ordering::SeqCst)
}

struct Fps {
    tick: Instant,
    frames0: u64,
    bytes0: u64,
}

impl Fps {
    fn new(frames: u64, bytes: u64) -> Fps {
        Fps { tick: Instant::now(), frames0: frames, bytes0: bytes }
    }
    fn report(&mut self, id: u64, frames: u64, bytes: u64) {
        if self.tick.elapsed() >= Duration::from_secs(1) {
            let secs = self.tick.elapsed().as_secs_f64();
            let f = (frames - self.frames0) as f64 / secs;
            let mbps = (bytes - self.bytes0) as f64 * 8.0 / secs / 1e6;
            ev(id, SrcEv::Fps(f.round() as u32, mbps as f32));
            *self = Fps::new(frames, bytes);
        }
    }
}

fn video_error(id: u64, e: VideoError, last: &mut Instant) {
    let msg = match e {
        VideoError::Other(m) => m,
        VideoError::NoDecoder(c) => format!("No {c:?} decoder found on this PC"),
    };
    if last.elapsed() > Duration::from_secs(2) {
        *last = Instant::now();
        crate::log(&format!("source {id}: {msg}"));
        ev(id, SrcEv::Error(msg));
    }
}

// ---- LensLink (iPhone / iPad) ------------------------------------------------------

fn dial_lenslink(cfg: &Config) -> Result<TcpStream, String> {
    if !cfg.usb {
        return transport::connect_lan(&cfg.addr).map_err(|e| transport::explain(&e, "LensLink", &cfg.addr));
    }
    let devs = transport::usb_devices();
    let dev = if cfg.addr.is_empty() { devs.first() } else { devs.iter().find(|d| d.udid == cfg.addr) };
    let dev = dev.ok_or("No iPhone/iPad on USB (needs Apple Devices or iTunes for the driver)")?;
    transport::connect_usb(dev.id).map_err(|e| e.to_string())
}

/// Every write goes through the shared handle, so packets from this thread
/// and the UI thread never interleave mid-packet.
fn write(sh: &Shared, bytes: &[u8]) {
    if let Some(s) = lock(&sh.sock).as_mut() {
        let _ = s.write_all(bytes);
    }
}

fn send_ctl(sh: &Shared, json: &str) {
    write(sh, &proto::packet(proto::CONTROL, json.as_bytes()));
}

fn run_lenslink(id: u64, cfg: Config, hub: Arc<Hub>, sh: Arc<Shared>) {
    let mut video = Pipeline::new(id, hub);
    video.xform = sh.xform.clone();
    let mut buf = Vec::new();
    // Auto-start fires once per appearance of the phone, like the LensLink
    // OBS plugin: armed at start, after two dial failures in a row (app
    // closed or backgrounded), or when the phone reports remote start
    // unarmed. It survives reconnects, so pressing Stop (which can drop
    // and re-make the connection) doesn't bounce the camera back on.
    let mut auto_ok = true;
    let mut dial_failures = 0;
    let mut failures = 0;
    while !sh.stop.load(Ordering::SeqCst) {
        ev(id, SrcEv::Status("Connecting…".into()));
        let mut s = match dial_lenslink(&cfg) {
            Ok(s) => {
                dial_failures = 0;
                s
            }
            Err(e) => {
                dial_failures += 1;
                if dial_failures >= 2 {
                    auto_ok = true;
                }
                if !retry(id, &sh, &mut failures, &e, 1000) {
                    return;
                }
                continue;
            }
        };
        // The app pings every ~2 s; silence beyond this is a dead link.
        let _ = s.set_read_timeout(Some(Duration::from_secs(6)));
        *lock(&sh.sock) = s.try_clone().ok();
        if sh.stop.load(Ordering::SeqCst) {
            break;
        }
        let host = std::env::var("COMPUTERNAME").unwrap_or_default();
        let transport = if cfg.usb { "usb" } else { "lan" };
        send_ctl(&sh, &json!({"cmd": "identify", "host": host, "obs": "", "transport": transport}).to_string());
        // The lip-sync reference audio is never used here; spare the phone's mic.
        send_ctl(&sh, r#"{"cmd":"reference","on":false}"#);
        ev(id, SrcEv::Connected(true));

        let auto_start = crate::ui::autostart();
        let mut hevc_fallback = false;
        let mut last_err = Instant::now() - Duration::from_secs(10);
        let mut fps = Fps::new(video.frames, video.bytes);
        let mut got_hello = false;
        // Keep-alive, once a second like the OBS plugin, from its own thread
        // so it also flows while the phone is idle and sends nothing: the
        // app answers each one (so our read never times out) and treats a
        // client it hasn't heard from as gone.
        let alive = Arc::new(AtomicBool::new(true));
        {
            let (sh, alive) = (sh.clone(), alive.clone());
            std::thread::spawn(move || {
                while alive.load(Ordering::Relaxed) {
                    write(&sh, &proto::timesync_req());
                    std::thread::sleep(Duration::from_secs(1));
                }
            });
        }
        let end = loop {
            let h = match proto::read_packet(&mut s, &mut buf) {
                Ok(h) => h,
                Err(e) => break e.to_string(),
            };
            match h.ty {
                proto::HELLO => {
                    got_hello = true;
                    failures = 0;
                    let v: Value = serde_json::from_slice(&buf).unwrap_or_default();
                    let standby = v["standby"] == true;
                    let armed = v["armed"] != false;
                    if !armed {
                        auto_ok = true;
                    } else if !standby {
                        auto_ok = false;
                    } else if auto_start && auto_ok {
                        send_ctl(&sh, r#"{"cmd":"start_stream"}"#);
                        auto_ok = false;
                    }
                    ev(id, SrcEv::Hello {
                        name: v["name"].as_str().unwrap_or("").into(),
                        standby,
                        armed,
                        screen: v["kind"] == "screen",
                    });
                }
                proto::VIDEO_CONFIG => {
                    let v: Value = serde_json::from_slice(&buf).unwrap_or_default();
                    let codec = if v["codec"] == "hevc" { Codec::Hevc } else { Codec::H264 };
                    video.set_codec(codec, v["width"].as_u64().unwrap_or(0) as u32, v["height"].as_u64().unwrap_or(0) as u32);
                    auto_ok = false; // streaming now
                    ev(id, SrcEv::Config(v));
                }
                proto::VIDEO => match video.push(&buf, h.flags & proto::FLAG_KEYFRAME != 0, h.pts) {
                    Ok(()) => {}
                    Err(VideoError::NoDecoder(Codec::Hevc)) if !hevc_fallback => {
                        hevc_fallback = true;
                        ev(id, SrcEv::Status("No HEVC decoder on this PC (install \"HEVC Video Extensions\"); switching the phone to H.264…".into()));
                        send_ctl(&sh, r#"{"cmd":"set_format","codec":"h264"}"#);
                    }
                    Err(e) => video_error(id, e, &mut last_err),
                },
                proto::STATE => ev(id, SrcEv::State(serde_json::from_slice(&buf).unwrap_or_default())),
                _ => {}
            }
            fps.report(id, video.frames, video.bytes);
        };
        alive.store(false, Ordering::Relaxed);
        lock(&sh.sock).take();
        video.reset();
        ev(id, SrcEv::Connected(false));
        if sh.stop.load(Ordering::SeqCst) {
            break;
        }
        if !got_hello {
            // LensLink keeps the computer it is already streaming to and
            // closes newer connections at once.
            if !retry(id, &sh, &mut failures, "The phone is streaming to another computer (OBS plugin or another hub)", 3000) {
                return;
            }
        } else {
            ev(id, SrcEv::Status(format!("Disconnected ({end}). Reconnecting…")));
            nap(&sh, 500);
        }
    }
}



// ---- CameraPhone (Android) -----------------------------------------------------------

fn resolve_cp(cfg: &Config) -> Result<String, String> {
    if cfg.usb {
        return camphone::usb_forward((!cfg.addr.is_empty()).then_some(cfg.addr.as_str()));
    }
    let a = cfg.addr.trim();
    if a.is_empty() {
        return Err("No phone address".into());
    }
    Ok(if a.contains(':') { a.to_string() } else { format!("{a}:{}", camphone::PORT) })
}

fn run_cameraphone(id: u64, hub: Arc<Hub>, sh: Arc<Shared>) {
    let mut video = Pipeline::new(id, hub);
    video.xform = sh.xform.clone();
    let mut buf = Vec::new();
    let mut failures = 0;
    while !sh.stop.load(Ordering::SeqCst) {
        let cfg = lock(&sh.cfg).clone();
        ev(id, SrcEv::Status("Connecting…".into()));
        let attempt = (|| {
            let addr = resolve_cp(&cfg)?;
            let caps = camphone::capabilities(&addr, &cfg.token())?;
            Ok::<_, String>((addr, caps))
        })();
        let (addr, caps) = match attempt {
            Ok(x) => x,
            Err(e) => {
                if !retry(id, &sh, &mut failures, &e, 2000) {
                    return;
                }
                continue;
            }
        };
        failures = 0;
        // Default to the first lens the phone lists.
        if lock(&sh.cfg).cp.lens.is_empty() {
            lock(&sh.cfg).cp.lens = caps["lenses"][0]["id"].as_str().unwrap_or("0").into();
        }
        *lock(&sh.cp_addr) = Some(addr.clone());
        let name = caps["deviceModel"].as_str().unwrap_or("").to_string();
        ev(id, SrcEv::Hello { name, standby: false, armed: true, screen: false });
        // Our own Phone Camera app reports its live settings: mirror them.
        if caps["app"] == "PhoneCamera" {
            let (sh, addr, token) = (sh.clone(), addr.clone(), cfg.token());
            std::thread::spawn(move || {
                while !sh.stop.load(Ordering::SeqCst) && lock(&sh.cp_addr).as_deref() == Some(addr.as_str()) {
                    // Only while someone can see the hub: it just feeds the window.
                    if crate::ui::window_visible() {
                        if let Ok(v) = camphone::state(&addr, &token) {
                            ev(id, SrcEv::Live(v));
                        }
                    }
                    std::thread::sleep(Duration::from_millis(1000));
                }
            });
        }
        ev(id, SrcEv::State(caps));
        ev(id, SrcEv::Connected(true));

        let mut last_err = Instant::now() - Duration::from_secs(10);
        let mut fps = Fps::new(video.frames, video.bytes);
        let mut checked = Instant::now();
        let mut stream_failures = 0;
        let mut misses = 0;
        let mut closed_at = Instant::now() - Duration::from_secs(10);
        let end: String = loop {
            if sh.stop.load(Ordering::SeqCst) {
                break String::new();
            }
            // Only the phone on air (or still on screen during a switch)
            // streams; the others keep their camera off and are checked on
            // now and then.
            if !video.on_air() {
                fps.report(id, video.frames, video.bytes);
                if checked.elapsed() > Duration::from_secs(5) {
                    checked = Instant::now();
                    // Two misses in a row: one is just Wi-Fi power save.
                    match camphone::capabilities(&addr, &lock(&sh.cfg).token()) {
                        Ok(_) => misses = 0,
                        Err(e) => {
                            misses += 1;
                            if misses >= 2 {
                                break e;
                            }
                        }
                    }
                }
                nap(&sh, 300);
                continue;
            }
            // Never ask for a stream while the app may still be stopping the
            // last one (see below).
            let since = closed_at.elapsed();
            if since < Duration::from_secs(3) {
                nap(&sh, (Duration::from_secs(3) - since).as_millis() as u64);
            }
            sh.restart.store(false, Ordering::SeqCst);
            let token = lock(&sh.cfg).token();
            let f = lock(&sh.cfg).cp.clone();
            let params = StreamParams { lens: f.lens.clone(), w: f.w, h: f.h, fps: f.fps, hevc: f.hevc, bitrate: f.bitrate };
            let mut r = match camphone::open_stream(&addr, &token, &params) {
                Ok(r) => r,
                Err(e) => {
                    stream_failures += 1;
                    if stream_failures >= 3 {
                        break e;
                    }
                    video_error(id, VideoError::Other(e), &mut last_err);
                    nap(&sh, 3000);
                    continue;
                }
            };
            let _ = r.get_ref().set_read_timeout(Some(Duration::from_secs(6)));
            *lock(&sh.sock) = r.get_ref().try_clone().ok();
            camphone::tally(addr.clone(), token.clone(), true);
            video.set_codec(if f.hevc { Codec::Hevc } else { Codec::H264 }, f.w, f.h);
            ev(id, SrcEv::Config(json!({"codec": if f.hevc { "hevc" } else { "h264" }, "width": f.w, "height": f.h, "fps": f.fps})));
            let mut hevc_missing = false;
            let ended = loop {
                if !video.on_air() || sh.stop.load(Ordering::SeqCst) {
                    break None;
                }
                let h = match camphone::read_packet(&mut r, &mut buf) {
                    Ok(h) => h,
                    Err(e) => break Some(e.to_string()),
                };
                stream_failures = 0;
                // Keyframes carry their own parameter sets; config-only packets add nothing.
                if h.ty == camphone::TYPE_VIDEO && h.flags & camphone::FLAG_CODEC_CONFIG == 0 {
                    match video.push(&buf, h.flags & camphone::FLAG_KEYFRAME != 0, h.pts_us * 1000) {
                        Ok(()) => {}
                        Err(VideoError::NoDecoder(Codec::Hevc)) => {
                            hevc_missing = true;
                            break None;
                        }
                        Err(e) => video_error(id, e, &mut last_err),
                    }
                }
                fps.report(id, video.frames, video.bytes);
            };
            lock(&sh.sock).take();
            drop(r);
            closed_at = Instant::now();
            camphone::tally(addr.clone(), token, false);
            if hevc_missing {
                ev(id, SrcEv::Error("No HEVC decoder on this PC (install \"HEVC Video Extensions\"); switched to H.264.".into()));
                lock(&sh.cfg).cp.hevc = false;
                ev(id, SrcEv::Config(json!({"codec": "h264", "width": f.w, "height": f.h, "fps": f.fps})));
                continue;
            }
            if sh.restart.load(Ordering::SeqCst) {
                video.reset();
                // A request that replaces a running stream can deadlock the
                // app; the wait before the next request lets it stop first.
                continue;
            }
            if let Some(e) = ended {
                // The app closed, or the phone dropped off the network.
                if sh.stop.load(Ordering::SeqCst) {
                    break String::new();
                }
                break e;
            }
        };
        lock(&sh.cp_addr).take();
        video.reset();
        ev(id, SrcEv::Connected(false));
        if sh.stop.load(Ordering::SeqCst) {
            break;
        }
        ev(id, SrcEv::Status(format!("Disconnected ({end}). Reconnecting…")));
        nap(&sh, 1000);
    }
}
