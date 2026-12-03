//! The window (Slint, Fluent style), the tray icon and the app state.
//! Each phone app gets only the controls it supports: LensLink phones get
//! the LensLink OBS source's full set (mirrored from STATE), CameraPhone phones get
//! CameraPhone's control API. Selecting a phone shows it; "Put on air" makes it the
//! webcam.

use crate::discovery::Found;
use crate::source::{Config, Kind, Source};
use crate::tray;
use crate::vcam;
use crate::video::Hub;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
use windows::Win32::Media::MediaFoundation::IMFVirtualCamera;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::w;

slint::include_modules!();

/// Sent by a second launch of the app: bring this instance's window up.
pub const WM_SHOW: u32 = WM_APP + 3;

pub enum SrcEv {
    Status(String),
    /// A problem while connected (shown with the status).
    Error(String),
    /// Stopped retrying (true) / trying again after Connect (false).
    Paused(bool),
    Connected(bool),
    Hello { name: String, standby: bool, armed: bool, screen: bool },
    Config(Value),
    /// LensLink STATE, or CameraPhone capabilities.
    State(Value),
    /// Phone Camera app: its live settings.
    Live(Value),
    /// Frames per second decoded, Mbit/s received.
    Fps(u32, f32),
}

pub enum UiMsg {
    Src(u64, SrcEv),
    /// Background discovery results.
    Found(Vec<Found>),
    Installed(Result<(), String>),
    /// Update check / download progress.
    Update(String),
}

static AUTOSTART: AtomicBool = AtomicBool::new(true);
/// The window is on screen (not hidden in the tray, not minimized).
static VISIBLE: AtomicBool = AtomicBool::new(false);

/// Whether anyone can see the window: background work that only feeds the
/// window (settings mirroring, frequent discovery) idles otherwise.
pub fn window_visible() -> bool {
    VISIBLE.load(Ordering::Relaxed)
}

pub fn autostart() -> bool {
    AUTOSTART.load(Ordering::Relaxed)
}

/// Hands a message to the UI thread (from any thread).
pub fn post(msg: UiMsg) {
    let _ = slint::invoke_from_event_loop(move || {
        with_app(|a| on_ui(a, msg));
    });
}

const SHUTTER_DENOMS: &[u32] = &[
    2, 3, 4, 5, 6, 8, 10, 13, 15, 20, 24, 25, 30, 40, 48, 50, 60, 80, 96, 100, 120, 125, 160, 200, 250, 320, 400, 500,
    640, 800, 1000, 1250, 1600, 2000, 2500, 3200, 4000, 5000, 6400, 8000,
];

/// Values a CameraPhone source was last set to (its app reports no state).
#[derive(Clone)]
struct CpVals {
    zoom: f64,
    ev: f64,
    iso: f64,
    shutter: String,
    focus: f64,
    torch: bool,
    exposure_auto: bool,
    focus_auto: bool,
}

impl Default for CpVals {
    fn default() -> Self {
        CpVals { zoom: 1.0, ev: 0.0, iso: 400.0, shutter: "100".into(), focus: 2.0, torch: false, exposure_auto: true, focus_auto: true }
    }
}

struct Src {
    src: Source,
    cp: CpVals,
    /// Phone Camera app: its last reported settings.
    live: Value,
    kind: Kind,
    usb: bool,
    addr: String,
    /// What the phone calls itself (HELLO / discovery).
    reported: String,
    connected: bool,
    standby: bool,
    armed: bool,
    screen: bool,
    config: Value,
    state: Value,
    fps: u32,
    mbps: f32,
    status: String,
    error: Option<(String, Instant)>,
    paused: bool,
    /// Last time discovery woke this phone after it stopped trying.
    resumed: Option<Instant>,
    /// Disconnected by the user: stays so until Connect.
    disconnected: bool,
}

impl Src {
    fn new(src: Source, cfg: &Config, reported: &str) -> Src {
        Src {
            src,
            cp: CpVals::default(),
            live: Value::Null,
            kind: cfg.kind,
            usb: cfg.usb,
            addr: cfg.addr.clone(),
            reported: if reported.is_empty() { cfg.model.clone() } else { reported.to_string() },
            connected: false,
            standby: false,
            armed: true,
            screen: false,
            config: Value::Null,
            state: Value::Null,
            fps: 0,
            mbps: 0.0,
            status: "Connecting…".into(),
            error: None,
            paused: false,
            resumed: None,
            disconnected: false,
        }
    }

    fn name(&self) -> String {
        let user = self.src.config().name;
        if !user.is_empty() {
            user
        } else if !self.reported.is_empty() {
            self.reported.clone()
        } else if !self.usb && !self.addr.is_empty() {
            self.addr.clone()
        } else if self.kind == Kind::LensLink {
            "iPhone".into()
        } else {
            "Android phone".into()
        }
    }

    fn detail(&self) -> String {
        let via = if self.usb { "USB".to_string() } else { format!("{} · Wi-Fi", self.addr) };
        format!("{via} · {}", self.kind.app_name())
    }

    /// (short status, tone) for the list.
    fn short_status(&self, live: bool) -> (&'static str, i32) {
        if self.paused {
            ("Not connected", 3)
        } else if !self.connected {
            ("Offline", 3)
        } else if self.standby {
            ("Camera idle", 2)
        } else if live {
            ("On air", 1)
        } else {
            ("Ready", 2)
        }
    }
}

struct App {
    ui: AppWindow,
    hub: Arc<Hub>,
    sources: Vec<Src>,
    next_id: u64,
    selected: Option<usize>,
    settings_page: bool,
    camera: Option<IMFVirtualCamera>,
    vcam_note: String,
    driver_busy: bool,
    found: Vec<Found>,
    msg_hwnd: HWND,
    main_hwnd: HWND,
    preview_hwnd: HWND,
    icon: HICON,
    visible: bool,
    /// Our view of the driver's shared memory (settings-dialog requests).
    shm: Option<vcam::Writer>,
    show_seen: Option<u32>,
    ticks: u32,
    /// Control models kept across updates so a slider being dragged isn't rebuilt.
    /// Control columns (1–3 used, by window width).
    cols: [Rc<VecModel<Group>>; 3],
    ncols: i32,
    row_models: Vec<Rc<VecModel<Row>>>,
    layout_sig: Vec<String>,
    choice_vals: HashMap<String, Vec<String>>,
    touched: HashMap<String, Instant>,
    sent: HashMap<String, String>,
    /// What the open confirmation dialog will delete.
    confirm: Option<Confirm>,
}

/// Something waiting for "Delete" in the confirmation dialog.
enum Confirm {
    RemovePhone(u64),
    DeleteProfile(u64, usize),
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` on the app state unless it is already borrowed (a callback
/// running inside another); false then.
fn with_app(f: impl FnOnce(&mut App)) -> bool {
    APP.with(|a| match a.try_borrow_mut() {
        Ok(mut a) => match a.as_mut() {
            Some(app) => {
                f(app);
                true
            }
            None => false,
        },
        Err(_) => false,
    })
}

// ---- settings file ---------------------------------------------------------------------

fn settings_path() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("LensLink Webcam").join("settings.json")
}

fn load_settings() -> Value {
    std::fs::read(settings_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| json!({}))
}

fn save_settings(app: &App) {
    let live = app.hub.live.load(Ordering::Relaxed);
    let v = json!({
        "sources": app.sources.iter().map(|s| s.src.config().to_json()).collect::<Vec<_>>(),
        "live": app.sources.iter().position(|s| s.src.id == live),
        "preview": app.ui.get_show_preview(),
        "autostart": autostart(),
        "autoadd": app.ui.get_auto_add(),
    });
    let p = settings_path();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(p, v.to_string());
}

// ---- rows ----------------------------------------------------------------------------------

fn base_row(key: &str, kind: i32, label: &str) -> Row {
    Row {
        key: key.into(),
        kind,
        label: label.into(),
        value: 0.0,
        min: 0.0,
        max: 1.0,
        step: 0.0,
        decimals: 0,
        suffix: SharedString::new(),
        options: ModelRc::default(),
        selected: -1,
        checked: false,
        enabled: true,
    }
}

#[allow(clippy::too_many_arguments)]
fn slider(key: &str, label: &str, v: f64, min: f64, max: f64, step: f64, decimals: i32, suffix: &str) -> Row {
    let max = if max > min { max } else { min + 1.0 };
    Row {
        value: v.clamp(min, max) as f32,
        min: min as f32,
        max: max as f32,
        step: step as f32,
        decimals,
        suffix: suffix.into(),
        ..base_row(key, 0, label)
    }
}

fn switch(key: &str, label: &str, on: bool) -> Row {
    Row { checked: on, ..base_row(key, 2, label) }
}

fn buttons(key: &str, labels: &[&str], enabled: bool) -> Row {
    let opts: Vec<SharedString> = labels.iter().map(|s| (*s).into()).collect();
    Row { options: ModelRc::new(VecModel::from(opts)), enabled, ..base_row(key, 3, "") }
}

fn note(text: &str) -> Row {
    base_row("", 4, text)
}

/// Builds choice rows; remembers each choice's values so an index maps back.
struct Rows<'a> {
    vals: &'a mut HashMap<String, Vec<String>>,
}

impl Rows<'_> {
    fn choice(&mut self, key: &str, label: &str, items: &[(String, String)], current: &str) -> Row {
        let opts: Vec<SharedString> = items.iter().map(|i| i.0.as_str().into()).collect();
        let selected = items.iter().position(|i| i.1 == current).map_or(-1, |i| i as i32);
        self.vals.insert(key.into(), items.iter().map(|i| i.1.clone()).collect());
        Row { options: ModelRc::new(VecModel::from(opts)), selected, ..base_row(key, 1, label) }
    }
}

fn same(v: &[String]) -> Vec<(String, String)> {
    v.iter().map(|s| (s.clone(), s.clone())).collect()
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// "  ·  Battery 80% (charging)  ·  38 °C  ·  phone hot (serious)": from our app's
/// live state, or LensLink's STATE (battery percent and iOS thermal state only).
fn power_text(s: &Src) -> String {
    let v = if s.live["battery"].is_number() { &s.live } else { &s.state };
    let mut out = String::new();
    if let Some(b) = v["battery"].as_f64() {
        // LensLink documents "percent" without a scale: take 0..1 as a fraction.
        // Our app sends whole percents (1 = 1%); only a 0..1 value with a fraction is a fraction.
        let pct = if b < 1.0 && b.fract() != 0.0 { b * 100.0 } else { b };
        let charging = if v["charging"] == true { " (charging)" } else { "" };
        out += &format!("  ·  Battery {pct:.0}%{charging}");
    }
    if let Some(t) = v["tempC"].as_f64().filter(|t| *t > 0.0) {
        out += &format!("  ·  {t:.0} °C");
    }
    if let Some(th) = v["thermal"].as_str().filter(|t| !matches!(*t, "nominal" | "none" | "")) {
        out += &format!("  ·  phone hot ({th})");
    }
    out
}

fn num(v: &Value, k: &str, d: f64) -> f64 {
    v[k].as_f64().unwrap_or(d)
}

fn manual(v: &Value, key: &str) -> bool {
    matches!(v[key].as_str(), Some("manual") | Some("locked"))
}

fn codec_name(c: &str) -> &str {
    match c {
        "hevc" => "HEVC",
        "h264" => "H.264",
        o => o,
    }
}

fn shutter_items(min_s: f64, max_s: f64) -> Vec<(String, String)> {
    SHUTTER_DENOMS
        .iter()
        .filter(|&&d| {
            let s = 1.0 / d as f64;
            max_s <= 0.0 || (s <= max_s * 1.001 && s >= min_s * 0.999)
        })
        .map(|d| (format!("1/{d}"), d.to_string()))
        .collect()
}

type GroupList = Vec<(String, Vec<Row>)>;

/// LensLink: the OBS source's controls, each only when STATE says the phone has it.
fn lenslink_groups(s: &Src, vals: &mut HashMap<String, Vec<String>>) -> (GroupList, GroupList) {
    let st = &s.state;
    let mut r = Rows { vals };
    let (mut left, mut right) = (Vec::new(), Vec::new());

    let mut remote = Vec::new();
    if s.standby {
        remote.push(note(if s.armed {
            "The camera is idle on the phone."
        } else {
            "The camera is idle. To start it from here, tap Arm Remote Start in LensLink."
        }));
        remote.push(buttons("ll.start", &["Start camera"], s.armed));
    } else {
        let paused = st["paused"] == true;
        remote.push(buttons("ll.run", &[if paused { "Resume" } else { "Pause" }, "Stop camera"], true));
    }
    left.push(("Phone camera".to_string(), remote));
    if s.standby || !st.is_object() {
        return (left, right);
    }

    let mut cam = Vec::new();
    let lenses = strs(&st["lenses"]);
    if lenses.len() > 1 {
        cam.push(r.choice("ll.lens", "Lens", &same(&lenses), st["lens"].as_str().unwrap_or("")));
    }
    let max_zoom = num(st, "maxZoom", 1.0).clamp(1.0, 20.0);
    if max_zoom > 1.0 {
        cam.push(slider("ll.zoom", "Zoom", num(st, "zoom", 1.0), 1.0, max_zoom, 0.1, 1, "×"));
    }
    if st["hasFlashlight"] == true {
        cam.push(switch("ll.flash", "Flashlight", st["flashlight"] == true));
    }
    cam.push(buttons("ll.flip", &["Flip to other side"], true));
    left.push(("Camera".into(), cam));

    let mut exp = vec![slider("ll.ev", "Exposure", num(st, "exposureBias", 0.0), -3.0, 3.0, 0.1, 1, " EV")];
    let (min_iso, max_iso) = (num(st, "minISO", 0.0), num(st, "maxISO", 0.0));
    if st["supportsManualExposure"] == true && max_iso > min_iso {
        let split = st["isoMode"].is_string();
        let iso_manual = if split { manual(st, "isoMode") } else { manual(st, "exposureMode") };
        let sh_manual = if split { manual(st, "shutterMode") } else { manual(st, "exposureMode") };
        exp.push(switch("ll.iso_auto", "Auto ISO", !iso_manual));
        if iso_manual {
            exp.push(slider("ll.iso", "ISO", num(st, "iso", min_iso), min_iso, max_iso, 1.0, 0, ""));
        }
        exp.push(switch("ll.sh_auto", "Auto shutter", !sh_manual));
        if sh_manual {
            let sh = num(st, "shutterSeconds", 0.0);
            let cur = if sh > 0.0 { ((1.0 / sh).round() as u32).to_string() } else { String::new() };
            let items = shutter_items(num(st, "minShutterSeconds", 0.0), num(st, "maxShutterSeconds", 0.0));
            exp.push(r.choice("ll.shutter", "Shutter", &items, &cur));
        }
    }
    if st["antiFlicker"].is_string() {
        let opts = pairs(&[("Auto", "auto"), ("50 Hz", "50"), ("60 Hz", "60")]);
        exp.push(r.choice("ll.flicker", "Anti-flicker", &opts, st["antiFlicker"].as_str().unwrap_or("")));
    }
    left.push(("Exposure".into(), exp));

    let mut focus = vec![switch("ll.focus_auto", "Autofocus", !manual(st, "focusMode"))];
    if manual(st, "focusMode") {
        focus.push(slider("ll.focus", "Focus", num(st, "lensPosition", 0.5), 0.0, 1.0, 0.01, 2, ""));
    }
    left.push(("Focus".into(), focus));

    let mut fmt = Vec::new();
    let res = strs(&st["resolutions"]);
    if !res.is_empty() {
        fmt.push(r.choice("ll.res", "Resolution", &same(&res), st["resolution"].as_str().unwrap_or("")));
    }
    let fps: Vec<(String, String)> = st["frameRates"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_f64()).map(|f| (format!("{f} fps"), format!("{f}"))).collect())
        .unwrap_or_default();
    if !fps.is_empty() {
        let cur = st["fps"].as_f64().map(|f| format!("{f}")).unwrap_or_default();
        fmt.push(r.choice("ll.fps", "Frame rate", &fps, &cur));
    }
    let codecs: Vec<(String, String)> = strs(&st["codecs"]).into_iter().map(|c| (codec_name(&c).to_string(), c)).collect();
    if codecs.len() > 1 {
        fmt.push(r.choice("ll.codec", "Codec", &codecs, st["codec"].as_str().unwrap_or("")));
    }
    let colors: Vec<(String, String)> = strs(&st["colors"])
        .into_iter()
        .map(|c| {
            let t = match c.as_str() {
                "sdr" => "Standard (SDR)",
                "hlg" => "HDR (HLG)",
                "log" => "Apple Log",
                o => o,
            };
            (t.to_string(), c)
        })
        .collect();
    if colors.len() > 1 {
        let color = if st["hdr"] == true { "hlg".to_string() } else { st["color"].as_str().unwrap_or("sdr").to_string() };
        fmt.push(r.choice("ll.color", "Color", &colors, &color));
    }
    if st["quality"].is_string() {
        let opts = pairs(&[("Stable", "balanced"), ("Maximum", "maximum")]);
        fmt.push(r.choice("ll.quality", "Bitrate", &opts, st["quality"].as_str().unwrap_or("")));
    }
    if st["stabilization"].is_string() {
        let opts = pairs(&[("Off", "off"), ("Standard", "standard"), ("Cinematic", "cinematic")]);
        fmt.push(r.choice("ll.stab", "Stabilization", &opts, st["stabilization"].as_str().unwrap_or("")));
    }
    right.push(("Video format".into(), fmt));

    if st["supportsWhiteBalanceLock"] == true {
        let locked = manual(st, "whiteBalanceMode");
        let mut wb = vec![switch("ll.wb_auto", "Auto white balance", !locked)];
        if locked {
            wb.push(slider("ll.wb", "Temperature", num(st, "whiteBalanceTemperature", 5000.0), 2500.0, 8000.0, 50.0, 0, " K"));
            wb.push(slider("ll.tint", "Tint", num(st, "whiteBalanceTint", 0.0), -150.0, 150.0, 1.0, 0, ""));
        }
        right.push(("White balance".into(), wb));
    }

    let mut fx = vec![switch("ll.green", "Green screen", st["greenScreen"] == true)];
    if st["supportsReframe"] == true {
        let rf = &st["reframe"];
        fx.push(slider("ll.rfzoom", "Reframe zoom", num(rf, "zoom", 1.0), 1.0, 4.0, 0.1, 1, "×"));
        fx.push(slider("ll.rfx", "Reframe left–right", num(rf, "x", 0.5) * 100.0, 0.0, 100.0, 1.0, 0, "%"));
        fx.push(slider("ll.rfy", "Reframe up–down", num(rf, "y", 0.5) * 100.0, 0.0, 100.0, 1.0, 0, "%"));
        if st["supportsReframeHQ"] == true || st["reframeHQ"] == true {
            fx.push(switch("ll.rfhq", "High-quality reframe", st["reframeHQ"] == true));
        }
    }
    if st["monitor"].is_object() {
        let guides = pairs(&[("Off", "off"), ("Grid", "grid"), ("2.39:1", "2.39"), ("1.85:1", "1.85"), ("4:3", "4:3")]);
        fx.push(r.choice("ll.guide", "Frame guides (on phone)", &guides, st["monitor"]["guide"].as_str().unwrap_or("off")));
    }
    right.push(("Effects".into(), fx));
    (left, right)
}

/// CameraPhone lens entry for the source's current lens (or the first).
fn cp_lens(s: &Src) -> Value {
    let cfg = s.src.config();
    let lenses = s.state["lenses"].as_array().cloned().unwrap_or_default();
    lenses.iter().find(|l| l["id"] == cfg.cp.lens.as_str()).or(lenses.first()).cloned().unwrap_or_default()
}

/// CameraPhone: per-stream format (lens, size, rate, codec) from its
/// capabilities, live controls from what we last set.
fn cp_groups(s: &Src, vals: &mut HashMap<String, Vec<String>>) -> (GroupList, GroupList) {
    let caps = &s.state;
    let cfg = s.src.config();
    let lens = cp_lens(s);
    let v = &s.cp;
    let mut r = Rows { vals };

    let mut cam = Vec::new();
    {
        // The app reaches each physical lens by zoom: list them as lenses.
        let back_min = caps["lenses"].as_array().and_then(|a| a.iter().find(|l| l["facing"] == "back")).map_or(1.0, |l| num(l, "minZoom", 1.0));
        let mut items = Vec::new();
        if back_min < 0.95 {
            items.push((format!("Ultra wide ({}×)", (back_min * 10.0).round() / 10.0), format!("back@{back_min}")));
        }
        items.push(("Main (1×)".to_string(), "back@1".to_string()));
        items.push(("2× (main, cropped)".to_string(), "back@2".to_string()));
        items.push(("Front".to_string(), "front@1".to_string()));
        let facing = s.live["facing"].as_str().unwrap_or(&cfg.cp.lens).to_string();
        let zoom = num(&s.live, "zoom", 1.0);
        // The entry nearest the live zoom on the live side.
        let cur = items
            .iter()
            .filter(|(_, v)| v.starts_with(&format!("{facing}@")))
            .min_by(|a, b| {
                let za: f64 = a.1.split('@').nth(1).and_then(|z| z.parse().ok()).unwrap_or(1.0);
                let zb: f64 = b.1.split('@').nth(1).and_then(|z| z.parse().ok()).unwrap_or(1.0);
                (za.ln() - zoom.ln()).abs().total_cmp(&(zb.ln() - zoom.ln()).abs())
            })
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        cam.push(r.choice("cp.lens", "Lens", &items, &cur));
    }
    // Our app reaches the ultra wide by zooming below 1x.
    let min_zoom = num(&lens, "minZoom", 1.0).clamp(0.1, 1.0);
    let max_zoom = num(&lens, "maxZoom", 1.0).clamp(1.0, 100.0);
    if max_zoom > min_zoom {
        cam.push(slider("cp.zoom", "Zoom", v.zoom, min_zoom, max_zoom, 0.1, 1, "×"));
    }
    if lens["hasFlash"] == true {
        cam.push(switch("cp.torch", "Flashlight", v.torch));
    }
    // What this phone's camera can do (older app versions don't say: assume yes).
    let manual = lens["manualSensor"] != false;
    {
        // Background effects, done on the phone's GPU.
        let mut modes = pairs(&[("Off", "off"), ("Green screen", "green")]);
        if caps["portrait"] == true {
            modes.push(("Portrait blur".into(), "blur".into()));
        }
        let blur = num(&s.live, "blur", 0.0);
        let mode = if s.live["greenScreen"] == true { "green" } else if blur > 0.0 { "blur" } else { "off" };
        cam.push(r.choice("cp.bg", "Background (done on the phone)", &modes, mode));
        if mode == "blur" {
            cam.push(slider("cp.blur", "Blur strength", blur, 1.0, 100.0, 1.0, 0, ""));
        }
        if caps["stabilization"] != false {
            cam.push(switch("cp.stab", "Stabilization", s.live["stabilization"] == true));
        }
    }

    let mut image = Vec::new();
    let (imin, imax) = (num(&lens, "isoMin", 100.0), num(&lens, "isoMax", 3200.0));
    if manual {
        image.push(switch("cp.exp_auto", "Auto exposure", v.exposure_auto));
    }
    // Exposure compensation steers auto exposure: only shown while it's on.
    if v.exposure_auto || !manual {
        image.push(slider("cp.ev", "Brightness (auto exposure aims for)", v.ev, -12.0, 12.0, 1.0, 0, ""));
    }
    if manual && !v.exposure_auto && imax > imin {
        image.push(slider("cp.iso", "ISO", v.iso.clamp(imin, imax), imin, imax, 10.0, 0, ""));
        let items = shutter_items(num(&lens, "expMinNs", 0.0) / 1e9, num(&lens, "expMaxNs", 0.0) / 1e9);
        if !items.is_empty() {
            image.push(r.choice("cp.shutter", "Shutter", &items, &v.shutter));
        }
    }
    if v.exposure_auto || !manual {
        image.push(switch("cp.lock", "Lock exposure & colour (stops brightness pumping)", s.live["lock"] == true));
    }
    {
        let mut opts = pairs(&[("Any light (measures LED panels too)", "any"), ("Mains (auto 50/60 Hz)", "auto"), ("50 Hz", "50"), ("60 Hz", "60"), ("Off", "off")]);
        if !manual {
            // Any light sets the shutter by hand.
            opts.remove(0);
        }
        image.push(r.choice("cp.flicker", "Anti-flicker", &opts, s.live["antibanding"].as_str().unwrap_or("auto")));
        if s.live["antibanding"] == "any" {
            if let Some(f) = s.live["flicker"].as_str().filter(|f| !f.is_empty()) {
                image.push(note(f));
            }
            // Still rolling, or the lights changed: measure the light again, or fine-tune by hand.
            image.push(buttons("cp.flicker_again", &["Measure again"], true));
            let exp_ms = num(&s.live, "flickerExpNs", 0.0) / 1e6;
            if exp_ms > 0.0 {
                let max_ms = (num(&s.live, "flickerMaxNs", 16_666_666.0) / 1e6).max(2.5);
                image.push(slider("cp.flicker_shutter", &format!("Fine-tune shutter (1/{:.0} s)", 1000.0 / exp_ms), exp_ms, 2.0, max_ms, 0.02, 2, " ms"));
                image.push(note("Slide slowly until the rolling lines stop; brightness follows by itself."));
            }
        }
    }
    image.push(note("Anti-flicker works with auto exposure. Manually, use 1/100 s under 50 Hz lights or 1/120 s under 60 Hz."));
    // A fixed-focus lens has nothing to set.
    let focusable = num(&lens, "minFocus", 1.0) > 0.0;
    if focusable {
        image.push(switch("cp.focus_auto", "Autofocus", v.focus_auto));
    }
    if focusable && !v.focus_auto {
        // Diopters: 0 = infinity, 10 = 10 cm.
        image.push(slider("cp.focus", "Focus distance", v.focus, 0.0, 10.0, 0.1, 1, ""));
    }

    let res = lens["resolutions"].as_array().cloned().unwrap_or_default();
    let mut sizes: Vec<(String, String)> = res
        .iter()
        .filter_map(|r| Some(format!("{}x{}", r["width"].as_u64()?, r["height"].as_u64()?)))
        .map(|s| (s.replace('x', " × "), s))
        .collect();
    sizes.dedup();
    let cur_size = format!("{}x{}", cfg.cp.w, cfg.cp.h);
    let mut rates: Vec<u64> = res
        .iter()
        .filter(|r| format!("{}x{}", r["width"], r["height"]) == cur_size)
        .flat_map(|r| r["fps"].as_array().cloned().unwrap_or_default())
        .filter_map(|f| f.as_u64())
        .collect();
    if rates.is_empty() {
        rates = vec![30, 60];
    }
    rates.sort_unstable();
    rates.dedup();
    let fps: Vec<(String, String)> = rates.iter().map(|f| (format!("{f} fps"), f.to_string())).collect();
    let codecs: Vec<(String, String)> = strs(&caps["codecs"])
        .into_iter()
        .filter_map(|c| match c.to_lowercase().as_str() {
            "h264" | "avc" => Some(("H.264".to_string(), "h264".to_string())),
            "hevc" | "h265" => Some(("HEVC (H.265)".to_string(), "hevc".to_string())),
            _ => None,
        })
        .collect();
    let codecs = if codecs.is_empty() { pairs(&[("H.264", "h264")]) } else { codecs };
    let mut video = Vec::new();
    if !sizes.is_empty() {
        video.push(r.choice("cp.res", "Resolution", &sizes, &cur_size));
    }
    video.push(r.choice("cp.fps", "Frame rate", &fps, &cfg.cp.fps.to_string()));
    video.push(r.choice("cp.codec", "Codec", &codecs, if cfg.cp.hevc { "hevc" } else { "h264" }));
    {
        let rates = pairs(&[("Automatic", "0"), ("6 Mbit/s", "6000"), ("10 Mbit/s", "10000"), ("14 Mbit/s", "14000"), ("20 Mbit/s", "20000"), ("30 Mbit/s", "30000")]);
        video.push(r.choice("cp.bitrate", "Bitrate", &rates, &cfg.cp.bitrate.to_string()));
    }
    video.push(note("Changing these restarts the phone's stream (a second or two)."));
    let mut right = vec![("Video".into(), video)];
    if caps["look"] == true {
        let mut wbs = pairs(&[("Auto", "auto"), ("Daylight", "daylight"), ("Cloudy", "cloudy"), ("Shade", "shade"), ("Tungsten", "tungsten"), ("Fluorescent", "fluorescent")]);
        // Only the presets this camera has.
        if let Some(have) = lens["awb"].as_array() {
            wbs.retain(|(_, v)| v == "auto" || have.iter().any(|h| h == v.as_str()));
        }
        let l = &s.live;
        let color = vec![
            r.choice("cp.awb", "White balance", &wbs, l["awb"].as_str().unwrap_or("auto")),
            slider("cp.warmth", "Warmth", num(l, "warmth", 0.0), -100.0, 100.0, 1.0, 0, ""),
            slider("cp.tint", "Tint (green ↔ magenta)", num(l, "tint", 0.0), -100.0, 100.0, 1.0, 0, ""),
            slider("cp.saturation", "Saturation", num(l, "saturation", 0.0), -100.0, 100.0, 1.0, 0, ""),
            slider("cp.contrast", "Contrast", num(l, "contrast", 0.0), -100.0, 100.0, 1.0, 0, ""),
            slider("cp.hue", "Hue", num(l, "hue", 0.0), -180.0, 180.0, 1.0, 0, "°"),
            buttons("cp.look_reset", &["Reset colour"], true),
        ];
        right.push(("Colour".into(), color));
    }
    (vec![("Camera".into(), cam), ("Image".into(), image)], right)
}

/// Rotation and flips, done on this PC for any phone.
fn orientation_group(s: &Src) -> (String, Vec<Row>) {
    let x = s.src.config().xform;
    let deg = crate::video::Xform::quarter_turns(x) as u32 * 90;
    let mut rot = buttons("xf.rot", &["Rotate left", "Rotate right"], true);
    rot.label = format!("Rotation: {deg}°").into();
    let rows = vec![
        rot,
        switch("xf.mirror", "Mirror (flip left-right)", x & crate::video::Xform::MIRROR != 0),
        switch("xf.flip", "Flip upside down", x & crate::video::Xform::FLIP != 0),
    ];
    ("Orientation".into(), rows)
}

/// One list from the two group lists, alternating, so the most-used groups
/// of both sides come first whatever the column count.
fn interleave(left: GroupList, right: GroupList) -> GroupList {
    let (mut l, mut r) = (left.into_iter(), right.into_iter());
    let mut out = Vec::new();
    loop {
        match (l.next(), r.next()) {
            (None, None) => return out,
            (a, b) => out.extend(a.into_iter().chain(b)),
        }
    }
}

/// Rebuilds or updates the control groups for the selected phone. Rows the
/// user is moving are left alone so a state that predates the move doesn't
/// snap them back.
fn apply_controls(app: &mut App) {
    let mut vals = HashMap::new();
    let (mut left, right) = match app.selected.and_then(|i| app.sources.get(i)) {
        Some(s) if s.connected && !s.screen => match s.kind {
            Kind::LensLink => lenslink_groups(s, &mut vals),
            Kind::CameraPhone if s.state["lenses"].is_array() => cp_groups(s, &mut vals),
            _ => (Vec::new(), Vec::new()),
        },
        _ => (Vec::new(), Vec::new()),
    };
    if let Some(s) = app.selected.and_then(|i| app.sources.get(i)).filter(|s| s.connected && !left.is_empty()) {
        left.push(orientation_group(s));
    }
    app.choice_vals = vals;
    let sig: Vec<String> = left
        .iter()
        .chain(right.iter())
        // Which rows, not what they say: changing text (status notes, live
        // labels) updates in place; a rebuild would scroll the panel to the top.
        .flat_map(|(t, rows)| std::iter::once(t.clone()).chain(rows.iter().map(|r| format!("{}:{}", r.key, r.kind))))
        .collect();
    let busy = |k: &str, touched: &HashMap<String, Instant>| touched.get(k).is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
    let sig: Vec<String> = std::iter::once(app.ncols.to_string()).chain(sig).collect();
    if sig == app.layout_sig && app.row_models.len() == left.len() + right.len() {
        for (model, (_, rows)) in app.row_models.iter().zip(interleave(left.clone(), right.clone()).iter()) {
            for (i, row) in rows.iter().enumerate() {
                if !busy(&row.key, &app.touched) && model.row_data(i).as_ref() != Some(row) {
                    model.set_row_data(i, row.clone());
                }
            }
        }
        return;
    }
    app.layout_sig = sig;
    let mut models = Vec::new();
    let mut build = |groups: GroupList| -> Vec<Group> {
        groups
            .into_iter()
            .map(|(title, rows)| {
                let m = Rc::new(VecModel::from(rows));
                models.push(m.clone());
                Group { title: title.into(), rows: ModelRc::from(m) }
            })
            .collect()
    };
    // Fill the columns the window has room for, shortest column first, in
    // the order the groups were written (left list first).
    let n = app.ncols.clamp(1, 3) as usize;
    let mut cols: Vec<Vec<Group>> = vec![Vec::new(); 3];
    let mut heights = [0usize; 3];
    let ordered: GroupList = interleave(left, right);
    for g in build(ordered) {
        let c = (0..n).min_by_key(|&c| heights[c]).unwrap_or(0);
        heights[c] += 2 + g.rows.row_count();
        cols[c].push(g);
    }
    app.row_models = models;
    for (m, v) in app.cols.iter().zip(cols) {
        m.set_vec(v);
    }
}

// ---- views -----------------------------------------------------------------------------

fn refresh_list(app: &App) {
    let live = app.hub.live.load(Ordering::Relaxed);
    let items: Vec<PhoneItem> = app
        .sources
        .iter()
        .map(|s| {
            let is_live = s.src.id == live;
            let (st, tone) = s.short_status(is_live);
            PhoneItem {
                id: s.src.id as i32,
                name: s.name().into(),
                detail: s.detail().into(),
                status: st.into(),
                tone,
                live: is_live && s.connected,
            }
        })
        .collect();
    app.ui.set_phones(ModelRc::new(VecModel::from(items)));
    app.ui.set_selected(app.selected.map_or(-1, |i| i as i32));
    app.ui.set_settings_page(app.settings_page);
    let tip = match app.sources.iter().find(|s| s.src.id == live) {
        Some(s) if s.connected => format!("Phone Camera Hub: {} on air", s.name()),
        _ => "Phone Camera Hub".to_string(),
    };
    tray::set_tip(app.msg_hwnd, app.icon, &tip);
}

fn refresh_detail(app: &App) {
    let Some(s) = app.selected.and_then(|i| app.sources.get(i)) else { return };
    let live = app.hub.live.load(Ordering::Relaxed) == s.src.id;
    let (text, tone) = if s.paused {
        (s.status.clone(), 3)
    } else if !s.connected {
        (s.status.clone(), if s.status.contains("Retrying") { 3 } else { 0 })
    } else if s.screen {
        (format!("Screen mirror from {} ({} fps).", s.name(), s.fps), 1)
    } else if s.standby {
        ("Connected. The camera is idle on the phone.".to_string(), 2)
    } else if !live {
        ("Connected. Put it on air to use it as the webcam.".to_string(), 2)
    } else {
        let c = &s.config;
        let what = match s.kind {
            Kind::LensLink => format!(
                "{}×{} {}",
                c["width"].as_u64().unwrap_or(0),
                c["height"].as_u64().unwrap_or(0),
                codec_name(c["codec"].as_str().unwrap_or("h264"))
            ),
            Kind::CameraPhone => format!(
                "{}×{} {} (asked for {} fps)",
                c["width"].as_u64().unwrap_or(0),
                c["height"].as_u64().unwrap_or(0),
                codec_name(c["codec"].as_str().unwrap_or("h264")),
                c["fps"].as_u64().unwrap_or(0)
            ),
        };
        let switching = if !app.hub.is_shown(s.src.id) { " (switching…)" } else { "" };
        let idle = if s.fps == 0 && app.hub.is_shown(s.src.id) { "  ·  idle until an app opens the webcam" } else { "" };
        let rate = if s.mbps > 0.05 { format!("  ·  {:.1} Mb/s", s.mbps) } else { String::new() };
        (format!("On air{switching}  ·  {what}  ·  {} fps{rate}{idle}{}", s.fps, power_text(s)), 1)
    };
    let text = match &s.error {
        Some((e, t)) if t.elapsed() < Duration::from_secs(10) => format!("{text}\n⚠ {e}"),
        _ => text,
    };
    let ui = &app.ui;
    ui.set_phone_name(s.name().into());
    ui.set_phone_detail(s.detail().into());
    ui.set_status_text(text.into());
    ui.set_status_tone(tone);
    ui.set_is_live(live);
    ui.set_is_paused(s.paused || s.disconnected);
    ui.set_connected(s.connected);
    ui.set_address_editable(!s.usb);
    ui.set_address(if s.usb {
        format!("USB cable{}", if s.addr.is_empty() { " (first phone found)".into() } else { format!(" · {}", s.addr) }).into()
    } else {
        s.addr.as_str().into()
    });
    let note = if !ui.get_show_preview() {
        "Preview off. The webcam keeps running."
    } else if !live {
        "Put this phone on air to see it here."
    } else {
        "Waiting for video…"
    };
    ui.set_preview_note(note.into());
}

fn refresh_driver(app: &App) {
    let installed = vcam::is_installed();
    let outdated = vcam::is_outdated();
    let text = if app.driver_busy {
        "Waiting for administrator approval…".to_string()
    } else if !installed {
        "Not installed. Apps can't see the \"Phone Camera\" webcam until you install it (one admin prompt).".to_string()
    } else if outdated {
        "Installed, but older than this app.".to_string()
    } else if !app.vcam_note.is_empty() {
        app.vcam_note.clone()
    } else {
        format!("Installed. Apps see the webcam as \"{}\".", vcam::CAMERA_NAME)
    };
    app.ui.set_driver_text(text.into());
    app.ui.set_driver_button(if outdated { "Update" } else if installed { "Remove" } else { "Install" }.into());
    app.ui.set_driver_busy(app.driver_busy);
}

/// Phones discovery found that aren't in the list (the same phone on USB
/// and Wi-Fi counts once: both apps let only one connection stream).
/// The host part of a Wi-Fi address ("192.168.1.20:4748" -> "192.168.1.20").
fn host(addr: &str) -> &str {
    addr.rsplit_once(':').map_or(addr, |(h, _)| h).trim()
}

/// The name of another phone in the list already at Wi-Fi address `addr`
/// (one IP is one device, whichever app it runs).
fn ip_taken(app: &App, addr: &str, except: Option<usize>) -> Option<String> {
    let h = host(addr);
    app.sources
        .iter()
        .enumerate()
        .find(|(i, s)| Some(*i) != except && !s.usb && !h.is_empty() && host(&s.addr) == h)
        .map(|(_, s)| s.name())
}

fn new_found(app: &App, list: &[Found]) -> Vec<Found> {
    let mut names = std::collections::HashSet::new();
    list.iter()
        // A PC on two networks can hear the same phone twice.
        .filter(|f| f.name.is_empty() || names.insert((f.kind.app_name(), f.usb, f.name.clone())))
        .filter(|f| f.usb || ip_taken(app, &f.addr, None).is_none())
        .filter(|f| {
            !app.sources.iter().any(|s| {
                s.kind == f.kind
                    && ((s.usb == f.usb && (s.addr == f.addr || (f.usb && s.addr.is_empty())))
                        || (!f.name.is_empty() && (s.reported == f.name || s.src.config().name == f.name)))
            })
        })
        .cloned()
        .collect()
}

fn refresh_found(app: &App) {
    let items: Vec<FoundItem> = app
        .found
        .iter()
        .enumerate()
        .map(|(i, f)| FoundItem {
            index: i as i32,
            name: if f.name.is_empty() { "Phone".into() } else { f.name.as_str().into() },
            detail: format!(
                "{} · {}",
                if f.usb { "USB".to_string() } else { format!("{} · Wi-Fi", f.addr) },
                f.kind.app_name(),
            )
            .into(),
        })
        .collect();
    app.ui.set_found(ModelRc::new(VecModel::from(items)));
}

fn refresh_all(app: &mut App) {
    refresh_profiles(app);
    refresh_list(app);
    refresh_detail(app);
    apply_controls(app);
    sync_preview(app);
}

// ---- native preview window -------------------------------------------------------------

/// Places the GPU preview child window over the preview area and tells the
/// video hub whether it is on screen.
fn sync_preview(app: &App) {
    if app.preview_hwnd.is_invalid() {
        return;
    }
    let ui = &app.ui;
    let sel = app.selected.and_then(|i| app.sources.get(i));
    let live_selected = sel.is_some_and(|s| app.hub.live.load(Ordering::Relaxed) == s.src.id);
    // The native window only once that phone's video is on screen (an empty
    // one would show whatever is behind the app); the preview still counts
    // as watching before that, so decoding starts.
    let has_video = sel.is_some_and(|s| app.hub.is_shown(s.src.id));
    let minimized = unsafe { IsIconic(app.main_hwnd).as_bool() };
    let show = app.visible && !minimized && !app.settings_page && !ui.get_add_open() && !ui.get_confirm_open() && live_selected && ui.get_show_preview();
    let k = ui.window().scale_factor();
    let (x, y) = ((ui.get_pv_x() * k).round() as i32, (ui.get_pv_y() * k).round() as i32);
    let (w, h) = ((ui.get_pv_w() * k).round().max(2.0) as i32, (ui.get_pv_h() * k).round().max(2.0) as i32);
    let ctl = &app.hub.ctl;
    ctl.w.store(w as u32, Ordering::Relaxed);
    ctl.h.store(h as u32, Ordering::Relaxed);
    ctl.enabled.store(ui.get_show_preview(), Ordering::Relaxed);
    ctl.visible.store(show, Ordering::Relaxed);
    let show = show && has_video;
    VISIBLE.store(app.visible && !minimized, Ordering::Relaxed);
    let was_shown = unsafe { IsWindowVisible(app.preview_hwnd).as_bool() };
    unsafe {
        let flags = SWP_NOACTIVATE | if show { SWP_SHOWWINDOW } else { SWP_HIDEWINDOW };
        let _ = SetWindowPos(app.preview_hwnd, Some(HWND_TOP), x, y, w, h, flags);
    }
    if was_shown && !show {
        // The area the video window covered was never drawn by the app:
        // repaint it now or what's behind the window shows through briefly.
        ui.set_preview_repaint(!ui.get_preview_repaint());
        ui.window().request_redraw();
    }
}

extern "system" fn preview_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

// ---- actions ---------------------------------------------------------------------------

fn add_source(app: &mut App, cfg: Config, reported: &str) {
    app.next_id += 1;
    let id = app.next_id;
    let src = Source::start(id, cfg.clone(), app.hub.clone());
    app.sources.push(Src::new(src, &cfg, reported));
    // The first phone goes on air by itself.
    if app.sources.len() == 1 {
        app.hub.live.store(id, Ordering::Release);
        app.selected = Some(0);
    }
}

fn select(app: &mut App, i: usize) {
    app.selected = Some(i);
    app.settings_page = false;
    app.touched.clear();
    app.sent.clear();
    app.layout_sig.clear();
    refresh_all(app);
}

fn go_live(app: &mut App) {
    if let Some(s) = app.selected.and_then(|i| app.sources.get(i)) {
        app.hub.live.store(s.src.id, Ordering::Release);
        save_settings(app);
        refresh_all(app);
    }
}

// ---- camera profiles ----------------------------------------------------------------------

/// The selected phone's controls as shown now, in display order (lens and
/// auto switches come before what depends on them).
fn capture_profile(app: &App) -> Vec<Value> {
    let mut out = Vec::new();
    for m in &app.row_models {
        for r in m.iter() {
            let k = r.key.to_string();
            if k.is_empty() || k.starts_with("xf.") {
                continue;
            }
            match r.kind {
                0 => out.push(json!({"k": k, "v": r.value})),
                1 => {
                    if let Some(c) = app.choice_vals.get(&k).and_then(|v| v.get(r.selected.max(0) as usize)) {
                        out.push(json!({"k": k, "c": c}));
                    }
                }
                2 => out.push(json!({"k": k, "on": r.checked})),
                _ => {}
            }
        }
    }
    out
}

fn profile_save(app: &mut App, name: &str) {
    let name = name.trim();
    let Some(i) = app.selected else { return };
    if name.is_empty() {
        app.ui.set_profile_note("Type a name for the profile first.".into());
        return;
    }
    let controls = capture_profile(app);
    let s = &app.sources[i];
    let mut list = s.src.config().profiles.as_array().cloned().unwrap_or_default();
    let entry = json!({"name": name, "controls": controls, "xform": s.src.config().xform});
    let note = match list.iter().position(|p| p["name"] == name) {
        Some(j) => {
            list[j] = entry;
            format!("Updated “{name}”.")
        }
        None => {
            list.push(entry);
            format!("Saved “{name}”.")
        }
    };
    let idx = list.iter().position(|p| p["name"] == name).unwrap_or(0);
    s.src.set_profiles(Value::Array(list));
    save_settings(app);
    app.ui.set_profile_name(SharedString::new());
    refresh_profiles(app);
    app.ui.set_profile_index(idx as i32);
    app.ui.set_profile_note(note.into());
}

fn profile_apply(app: &mut App, idx: usize) {
    let Some(i) = app.selected else { return };
    let p = app.sources[i].src.config().profiles.get(idx).cloned().unwrap_or_default();
    let Some(controls) = p["controls"].as_array() else { return };
    app.sent.clear();
    for c in controls {
        let Some(k) = c["k"].as_str() else { continue };
        let v = c["v"].as_f64().unwrap_or(0.0) as f32;
        let choice = c["c"].as_str().map(String::from);
        let index = choice.as_ref().and_then(|ch| app.choice_vals.get(k).and_then(|vals| vals.iter().position(|x| x == ch))).map_or(0, |i| i as i32);
        control(app, k, v, index, choice, c["on"] == true);
    }
    if let Some(x) = p["xform"].as_u64() {
        app.sources[i].src.set_xform(x as u8 & 15);
    }
    save_settings(app);
    app.layout_sig.clear();
    apply_controls(app);
    app.ui.set_profile_note(format!("Applied “{}”.", p["name"].as_str().unwrap_or("")).into());
}

fn refresh_profiles(app: &App) {
    let Some(s) = app.selected.and_then(|i| app.sources.get(i)) else { return };
    let names: Vec<SharedString> = s.src.config().profiles.as_array().into_iter().flatten().filter_map(|p| p["name"].as_str().map(SharedString::from)).collect();
    let n = names.len() as i32;
    app.ui.set_profiles(ModelRc::new(VecModel::from(names)));
    if app.ui.get_profile_index() >= n {
        app.ui.set_profile_index((n - 1).max(0));
    }
    app.ui.set_profiles_enabled(s.connected && !s.screen);
}

fn ask(app: &mut App, what: Confirm, title: String, text: String) {
    app.confirm = Some(what);
    app.ui.set_confirm_title(title.into());
    app.ui.set_confirm_text(text.into());
    app.ui.set_confirm_open(true);
    sync_preview(app);
}

fn confirm_accept(app: &mut App) {
    match app.confirm.take() {
        Some(Confirm::RemovePhone(id)) => {
            if let Some(i) = app.sources.iter().position(|s| s.src.id == id) {
                app.selected = Some(i);
                remove_selected(app);
            }
        }
        Some(Confirm::DeleteProfile(id, idx)) => {
            if let Some(s) = app.sources.iter().find(|s| s.src.id == id) {
                let mut list = s.src.config().profiles.as_array().cloned().unwrap_or_default();
                if idx < list.len() {
                    let name = list.remove(idx)["name"].as_str().unwrap_or("").to_string();
                    s.src.set_profiles(Value::Array(list));
                    app.ui.set_profile_note(format!("Deleted “{name}”.").into());
                }
            }
            save_settings(app);
            refresh_profiles(app);
        }
        None => {}
    }
    sync_preview(app);
}

fn remove_selected(app: &mut App) {
    let Some(i) = app.selected else { return };
    let s = app.sources.remove(i);
    s.src.stop();
    if app.hub.live.load(Ordering::Relaxed) == s.src.id {
        app.hub.live.store(app.sources.first().map_or(0, |s| s.src.id), Ordering::Release);
    }
    app.selected = if app.sources.is_empty() { None } else { Some(i.min(app.sources.len() - 1)) };
    app.layout_sig.clear();
    save_settings(app);
    refresh_all(app);
}

/// Replaces the selected phone's source with one using `cfg` (new address).
fn replace_selected(app: &mut App, cfg: Config) {
    if let Some(i) = app.selected {
        replace_source(app, i, cfg);
    }
}

/// Restarts phone `i` with `cfg` (new address), keeping its place and air.
fn replace_source(app: &mut App, i: usize, cfg: Config) {
    let was_live = app.hub.live.load(Ordering::Relaxed) == app.sources[i].src.id;
    let reported = app.sources[i].reported.clone();
    app.sources[i].src.stop();
    app.next_id += 1;
    let id = app.next_id;
    let src = Source::start(id, cfg.clone(), app.hub.clone());
    app.sources[i] = Src::new(src, &cfg, &reported);
    if was_live {
        app.hub.live.store(id, Ordering::Release);
    }
    app.layout_sig.clear();
    save_settings(app);
    refresh_all(app);
}

fn valid_address(t: &str) -> bool {
    let host = match t.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => h,
        _ => t,
    };
    host.parse::<std::net::Ipv4Addr>().is_ok()
}

/// LensLink: a setting change (deduplicated); buttons always send.
fn ll_send(app: &mut App, key: &str, cmd: Value, dedupe: bool) {
    let s = cmd.to_string();
    if dedupe && app.sent.get(key) == Some(&s) {
        return;
    }
    if let Some(src) = app.selected.and_then(|i| app.sources.get(i)) {
        src.src.send(&s);
    }
    app.sent.insert(key.to_string(), s);
}

fn row_value(app: &App, key: &str) -> Option<f32> {
    app.row_models.iter().flat_map(|m| m.iter()).find(|r| r.key == key).map(|r| r.value)
}

fn on_control(app: &mut App, key: &str, v: f32, index: i32, on: bool) {
    let choice = app.choice_vals.get(key).and_then(|vals| vals.get(index as usize)).cloned();
    control(app, key, v, index, choice, on);
}

/// A control change, from the UI or a profile being applied.
fn control(app: &mut App, key: &str, v: f32, index: i32, choice: Option<String>, on: bool) {
    let Some(sel) = app.selected else { return };
    app.touched.insert(key.to_string(), Instant::now());
    let v = v as f64;
    if let Some(k) = key.strip_prefix("xf.") {
        use crate::video::Xform;
        let src = &app.sources[sel].src;
        let x = src.config().xform;
        let x = match k {
            "rot" => {
                let turns = (Xform::quarter_turns(x) + if index == 0 { 3 } else { 1 }) & 3;
                (x & !3) | turns
            }
            "mirror" => if on { x | Xform::MIRROR } else { x & !Xform::MIRROR },
            "flip" => if on { x | Xform::FLIP } else { x & !Xform::FLIP },
            _ => return,
        };
        src.set_xform(x);
        save_settings(app);
        apply_controls(app);
        return;
    }
    if let Some(k) = key.strip_prefix("cp.") {
        return cp_control(app, sel, k, v, choice, on);
    }
    let cmd = match key {
        "ll.start" => return ll_send(app, key, json!({"cmd": "start_stream"}), false),
        "ll.run" => {
            let paused = app.sources[sel].state["paused"] == true;
            let c = match index {
                0 if paused => "resume_stream",
                0 => "pause_stream",
                _ => "stop_stream",
            };
            return ll_send(app, key, json!({ "cmd": c }), false);
        }
        "ll.flip" => return ll_send(app, key, json!({"cmd": "flip"}), false),
        "ll.lens" => json!({"cmd": "selectLens", "label": choice}),
        "ll.zoom" => json!({"cmd": "zoom", "value": (v * 10.0).round() / 10.0}),
        "ll.flash" => json!({"cmd": "flashlight", "on": on}),
        "ll.ev" => json!({"cmd": "exposure_bias", "value": (v * 10.0).round() / 10.0}),
        "ll.iso_auto" => json!({"cmd": "lock", "target": "iso", "on": !on}),
        "ll.iso" => json!({"cmd": "exposure", "isoMode": "manual", "iso": v.round()}),
        "ll.sh_auto" => json!({"cmd": "lock", "target": "shutter", "on": !on}),
        "ll.shutter" => {
            let d: f64 = choice.as_deref().and_then(|c| c.parse().ok()).unwrap_or(60.0);
            json!({"cmd": "exposure", "shutterMode": "manual", "shutterSeconds": 1.0 / d})
        }
        "ll.flicker" => json!({"cmd": "anti_flicker", "mode": choice}),
        "ll.focus_auto" => json!({"cmd": "lock", "target": "focus", "on": !on}),
        "ll.focus" => json!({"cmd": "focus", "mode": "locked", "lensPosition": (v * 100.0).round() / 100.0}),
        "ll.res" => json!({"cmd": "set_format", "resolution": choice}),
        "ll.fps" => json!({"cmd": "set_format", "fps": choice.as_deref().and_then(|c| c.parse::<f64>().ok()).unwrap_or(30.0) as i64}),
        "ll.codec" => json!({"cmd": "set_format", "codec": choice}),
        "ll.color" => json!({"cmd": "set_format", "color": choice}),
        "ll.quality" => json!({"cmd": "set_quality", "quality": choice}),
        "ll.stab" => json!({"cmd": "stabilization", "mode": choice}),
        "ll.wb_auto" => json!({"cmd": "lock", "target": "whiteBalance", "on": !on}),
        "ll.wb" | "ll.tint" => {
            let t = if key == "ll.wb" { v } else { row_value(app, "ll.wb").unwrap_or(5000.0) as f64 };
            let tint = if key == "ll.tint" { v } else { row_value(app, "ll.tint").unwrap_or(0.0) as f64 };
            let c = json!({"cmd": "white_balance", "mode": "locked", "temperature": t.round(), "tint": tint.round()});
            return ll_send(app, "ll.wb", c, true);
        }
        "ll.green" => json!({"cmd": "green_screen", "on": on}),
        "ll.rfzoom" | "ll.rfx" | "ll.rfy" => {
            let get = |k: &str, d: f32| if k == key { v as f32 } else { row_value(app, k).unwrap_or(d) };
            let c = json!({
                "cmd": "reframe",
                "zoom": (get("ll.rfzoom", 1.0) as f64 * 10.0).round() / 10.0,
                "x": get("ll.rfx", 50.0).round() as f64 / 100.0,
                "y": get("ll.rfy", 50.0).round() as f64 / 100.0,
            });
            return ll_send(app, "ll.reframe", c, true);
        }
        "ll.rfhq" => json!({"cmd": "reframe", "hq": on}),
        "ll.guide" => json!({"cmd": "monitor", "guide": choice}),
        _ => return,
    };
    ll_send(app, key, cmd, true);
}

/// CameraPhone: live controls go out as PATCHes; lens / size / rate /
/// codec re-request the stream.
fn cp_control(app: &mut App, sel: usize, k: &str, v: f64, choice: Option<String>, on: bool) {
    let s = &mut app.sources[sel];
    let mut fmt = s.src.config().cp;
    let mut relayout = false;
    match k {
        "bg" => {
            let Some(c) = choice else { return };
            let blur = match c.as_str() {
                "blur" => Some(num(&s.live, "blur", 0.0).round() as i64).filter(|b| *b > 0).unwrap_or(60),
                "green" => num(&s.live, "blur", 0.0).round() as i64,
                _ => 0,
            };
            s.live["greenScreen"] = json!(c == "green");
            s.live["blur"] = json!(blur);
            s.src.patch(json!({"greenScreen": c == "green", "blur": blur}));
            relayout = true;
        }
        "blur" => {
            let n = v.round().clamp(1.0, 100.0) as i64;
            s.live["blur"] = json!(n);
            s.src.patch(json!({"blur": n}));
        }
        "stab" => {
            s.live["stabilization"] = json!(on);
            s.src.patch(json!({"stabilization": on}));
        }
        "lock" => {
            s.live["lock"] = json!(on);
            s.src.patch(json!({"lock": on}));
        }
        "flicker" => {
            let Some(c) = choice else { return };
            s.live["antibanding"] = json!(c);
            // "Any light" runs its own exposure: auto exposure on.
            if c == "any" {
                s.cp.exposure_auto = true;
                s.src.patch(json!({"antibanding": c, "aeAuto": true}));
            } else {
                s.src.patch(json!({"antibanding": c}));
            }
            relayout = true;
        }
        // Our app switches lens inside the running stream ("side@zoom").
        "lens" => {
            let Some(c) = choice else { return };
            let (facing, zoom) = c.split_once('@').unwrap_or((c.as_str(), "1"));
            let zoom: f64 = zoom.parse().unwrap_or(1.0);
            s.src.note_lens(facing);
            s.cp.zoom = zoom;
            s.live["facing"] = json!(facing);
            s.live["zoom"] = json!(zoom);
            s.src.patch(json!({"facing": facing, "zoom": zoom}));
            relayout = true;
            save_settings(app);
        }
        "awb" => {
            let Some(c) = choice else { return };
            s.live["awb"] = json!(c);
            s.src.patch(json!({"awb": c}));
        }
        "warmth" | "tint" | "saturation" | "contrast" | "hue" => {
            let n = v.round() as i64;
            s.live[k] = json!(n);
            s.src.patch(json!({ k: n }));
        }
        "flicker_shutter" => {
            s.live["flickerExpNs"] = json!((v * 1e6) as i64);
            s.src.patch(json!({"flickerShutterNs": (v * 1e6) as i64}));
        }
        "flicker_again" => {
            s.live["flicker"] = json!("");
            s.src.patch(json!({"flickerRemeasure": true}));
            relayout = true;
        }
        "look_reset" => {
            for f in ["warmth", "tint", "saturation", "contrast", "hue"] {
                s.live[f] = json!(0);
            }
            s.src.patch(json!({"warmth": 0, "tint": 0, "saturation": 0, "contrast": 0, "hue": 0}));
            relayout = true;
        }
        "zoom" => {
            s.cp.zoom = (v * 10.0).round() / 10.0;
            s.src.patch(json!({"zoom": s.cp.zoom}));
        }
        "torch" => {
            s.cp.torch = on;
            s.src.patch(json!({"torch": on}));
        }
        "ev" => {
            s.cp.ev = v.round();
            s.src.patch(json!({"ev": s.cp.ev as i64}));
        }
        "exp_auto" => {
            s.cp.exposure_auto = on;
            relayout = true;
            if on {
                s.src.patch(json!({"aeAuto": true}));
            } else {
                let d: f64 = s.cp.shutter.parse().unwrap_or(60.0);
                s.src.patch(json!({"iso": s.cp.iso.round() as i64, "shutterNs": (1e9 / d) as i64}));
            }
        }
        "iso" => {
            s.cp.iso = (v / 10.0).round() * 10.0;
            s.src.patch(json!({"iso": s.cp.iso as i64}));
        }
        "shutter" => {
            let Some(c) = choice else { return };
            let d: f64 = c.parse().unwrap_or(60.0);
            s.cp.shutter = c;
            s.src.patch(json!({"shutterNs": (1e9 / d) as i64}));
        }
        "focus_auto" => {
            s.cp.focus_auto = on;
            relayout = true;
            // The app takes focus 0 as "back to continuous autofocus".
            let d = if on { 0.0 } else { s.cp.focus.max(0.1) };
            s.src.patch(json!({ "focus": d }));
        }
        "focus" => {
            s.cp.focus = (v * 10.0).round() / 10.0;
            s.src.patch(json!({"focus": s.cp.focus.max(0.1)}));
        }
        "res" | "fps" | "codec" | "bitrate" => {
            let Some(c) = choice else { return };
            match k {
                "bitrate" => fmt.bitrate = c.parse().unwrap_or(0),
                "res" => {
                    let mut it = c.split('x').filter_map(|n| n.parse().ok());
                    if let (Some(w), Some(h)) = (it.next(), it.next()) {
                        (fmt.w, fmt.h) = (w, h);
                    }
                }
                "fps" => fmt.fps = c.parse().unwrap_or(30),
                _ => fmt.hevc = c == "hevc",
            }
            if fmt == s.src.config().cp {
                return;
            }
            s.src.set_format(fmt);
            relayout = true;
            save_settings(app);
        }
        _ => return,
    }
    if relayout {
        apply_controls(app);
    }
}

fn register_camera(app: &mut App) {
    if !vcam::is_installed() {
        return;
    }
    match vcam::register_camera() {
        Ok(c) => {
            app.camera = Some(c);
            app.vcam_note.clear();
        }
        Err(e) => app.vcam_note = format!("Couldn't create the webcam: {}", e.message()),
    }
}

fn driver_action(app: &mut App) {
    let remove = vcam::is_installed() && !vcam::is_outdated();
    if remove {
        if let Some(c) = app.camera.take() {
            unsafe {
                let _ = c.Remove();
            }
        }
    }
    app.driver_busy = true;
    refresh_driver(app);
    std::thread::spawn(move || {
        let ok = vcam::run_elevated(if remove { "--uninstall" } else { "--install" });
        post(UiMsg::Installed(if ok { Ok(()) } else { Err("Cancelled or failed.".into()) }));
    });
}

fn show_window(app: &mut App) {
    let _ = app.ui.show();
    app.visible = true;
    refresh_all(app);
    unsafe {
        if IsIconic(app.main_hwnd).as_bool() {
            let _ = ShowWindow(app.main_hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(app.main_hwnd);
    }
    sync_preview(app);
}

fn hide_to_tray(app: &mut App) {
    app.visible = false;
    save_settings(app);
    sync_preview(app);
    crate::video::trim_memory();
}

fn exit(app: &mut App) {
    save_settings(app);
    for s in &app.sources {
        s.src.stop();
    }
    tray::remove(app.msg_hwnd);
    crate::update::install_on_exit();
    let _ = slint::quit_event_loop();
}

fn on_src(app: &mut App, id: u64, e: SrcEv) {
    let Some(i) = app.sources.iter().position(|s| s.src.id == id) else { return };
    let is_sel = app.selected == Some(i);
    let s = &mut app.sources[i];
    // A disconnected phone's thread is winding down: its news is stale.
    if s.disconnected {
        return;
    }
    let mut controls = false;
    let mut save = false;
    match e {
        SrcEv::Status(t) => s.status = t,
        SrcEv::Error(t) => s.error = Some((t, Instant::now())),
        SrcEv::Paused(p) => s.paused = p,
        SrcEv::Connected(c) => {
            s.connected = c;
            controls = true;
            if !c {
                s.state = Value::Null;
                s.standby = false;
                s.fps = 0;
            }
        }
        SrcEv::Hello { name, standby, armed, screen } => {
            if !name.is_empty() {
                if s.src.set_model(&name) {
                    save = true;
                }
                s.reported = name;
            }
            (s.standby, s.armed, s.screen) = (standby, armed, screen);
            controls = true;
        }
        SrcEv::Config(c) => {
            s.config = c;
            s.standby = false;
        }
        SrcEv::State(st) => {
            s.state = st;
            controls = true;
        }
        SrcEv::Fps(f, m) => {
            s.fps = f;
            s.mbps = m;
        }
        SrcEv::Live(v) => {
            // Mirror what the phone reports, except a control being moved here.
            let busy = |k: &str| app.touched.get(k).is_some_and(|t| t.elapsed() < Duration::from_millis(2500));
            let c = &mut s.cp;
            let shape = |l: &Value| (l["greenScreen"].clone(), l["blur"].as_f64().unwrap_or(0.0) > 0.0, l["antibanding"].clone(), l["facing"].clone());
            let old = (c.exposure_auto, c.focus_auto, shape(&s.live));
            if !busy("cp.zoom") { c.zoom = num(&v, "zoom", c.zoom); }
            if !busy("cp.ev") { c.ev = num(&v, "ev", c.ev); }
            if !busy("cp.iso") { c.iso = num(&v, "iso", c.iso); }
            if !busy("cp.focus") { c.focus = num(&v, "focus", c.focus); }
            if !busy("cp.torch") { c.torch = v["torch"] == true; }
            if !busy("cp.exp_auto") { c.exposure_auto = v["aeAuto"] != false; }
            if !busy("cp.focus_auto") { c.focus_auto = v["afAuto"] != false; }
            if !busy("cp.shutter") {
                let ns = num(&v, "shutterNs", 0.0);
                if ns > 0.0 {
                    c.shutter = ((1e9 / ns).round() as u64).to_string();
                }
            }
            if let Some(f) = v["facing"].as_str() {
                if s.src.config().cp.lens != f {
                    s.src.note_lens(f);
                }
            }
            controls = old != (c.exposure_auto, c.focus_auto, shape(&v)) || is_sel;
            s.live = v;
        }
    }
    if save {
        save_settings(app);
    }
    if !app.visible {
        // Nobody sees the window: skip the redraws (the tray tip is kept current).
        let live = app.hub.live.load(Ordering::Relaxed);
        if let Some(s) = app.sources.iter().find(|s| s.src.id == live) {
            let tip = if s.connected { format!("Phone Camera Hub: {} on air", s.name()) } else { "Phone Camera Hub".to_string() };
            tray::set_tip(app.msg_hwnd, app.icon, &tip);
        }
        if controls {
            app.layout_sig.clear();
        }
        return;
    }
    refresh_list(app);
    if is_sel {
        refresh_detail(app);
        if controls {
            // Connecting shows the profiles card (it needs a live phone).
            refresh_profiles(app);
            apply_controls(app);
        }
    }
}

fn on_ui(app: &mut App, msg: UiMsg) {
    match msg {
        UiMsg::Src(id, e) => on_src(app, id, e),
        UiMsg::Found(list) => {
            app.ui.set_searching(false);
            // A phone that stopped trying is back on the network: try again
            // (at most once a minute, so one busy elsewhere isn't hammered).
            for s in app.sources.iter_mut().filter(|s| s.paused) {
                let seen = list.iter().any(|f| f.kind == s.kind && f.usb == s.usb && (f.addr == s.addr || (f.usb && s.addr.is_empty())));
                if seen && s.resumed.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                    s.resumed = Some(Instant::now());
                    s.src.reconnect();
                }
            }
            // A known phone back on a new Wi-Fi address (DHCP, app restart):
            // move its entry there instead of adding it again.
            for f in list.iter().filter(|f| !f.usb && !f.name.is_empty()) {
                if app.sources.iter().any(|s| s.kind == f.kind && !s.usb && s.addr == f.addr) {
                    continue;
                }
                let moved = app.sources.iter().position(|s| {
                    s.kind == f.kind && !s.usb && !s.connected && !s.disconnected && (s.reported == f.name || s.src.config().model == f.name)
                });
                if let Some(i) = moved.filter(|&i| ip_taken(app, &f.addr, Some(i)).is_none()) {
                    crate::log(&format!("{} moved from {} to {}", f.name, app.sources[i].addr, f.addr));
                    let mut cfg = app.sources[i].src.config();
                    cfg.addr = f.addr.clone();
                    replace_source(app, i, cfg);
                }
            }
            let new = new_found(app, &list);
            if app.ui.get_auto_add() {
                for f in &new {
                    let cfg = Config::new(f.kind, f.usb, &f.addr);
                    add_source(app, cfg, &f.name);
                }
                if !new.is_empty() {
                    save_settings(app);
                    refresh_all(app);
                }
                app.found = Vec::new();
            } else {
                app.found = new;
            }
            refresh_found(app);
        }
        UiMsg::Update(s) => app.ui.set_update_status(s.into()),
        UiMsg::Installed(r) => {
            app.driver_busy = false;
            match r {
                Ok(()) => register_camera(app),
                Err(e) => app.vcam_note = e,
            }
            refresh_driver(app);
        }
    }
}

/// Four times a second: keep the preview placed, notice minimize, and open
/// the window when a camera-settings dialog (OBS "Configure Video") asks.
fn tick(app: &mut App) {
    app.ticks = app.ticks.wrapping_add(1);
    // Window resized across a column breakpoint: redistribute the groups.
    let n = app.ui.get_columns();
    if n != app.ncols {
        app.ncols = n;
        app.layout_sig.clear();
        apply_controls(app);
    }
    sync_preview(app);
    if app.ticks % 8 == 0 && app.selected.and_then(|i| app.sources.get(i)).is_some_and(|s| s.error.is_some()) {
        refresh_detail(app);
    }
    if app.shm.is_none() && app.ticks % 8 == 1 {
        app.shm = vcam::Writer::open();
    }
    let n = app.shm.as_ref().map(|s| s.show_requests().0);
    if let Some(n) = n {
        if app.show_seen.is_some_and(|seen| n != seen) {
            show_window(app);
        }
        app.show_seen = Some(n);
    }
}

// ---- tray / message window ---------------------------------------------------------------

fn on_tray(event: u32) {
    match event {
        WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
            with_app(show_window);
        }
        WM_RBUTTONUP | WM_CONTEXTMENU => {
            let mut menu = None;
            with_app(|app| {
                let live = app.hub.live.load(Ordering::Relaxed);
                let cams: Vec<(String, bool)> = app.sources.iter().map(|s| (format!("{}  ·  {}", s.name(), s.detail()), s.src.id == live)).collect();
                menu = Some((app.msg_hwnd, cams));
            });
            let Some((hwnd, cams)) = menu else { return };
            // The menu's modal loop runs with the app state free.
            let cmd = tray::menu(hwnd, &cams, tray::startup_enabled());
            with_app(|app| match cmd {
                tray::CMD_OPEN => show_window(app),
                tray::CMD_STARTUP => {
                    tray::set_startup(!tray::startup_enabled());
                    app.ui.set_start_with_windows(tray::startup_enabled());
                }
                tray::CMD_EXIT => exit(app),
                c if c >= tray::CMD_CAMERA && c - tray::CMD_CAMERA < app.sources.len() => {
                    let id = app.sources[c - tray::CMD_CAMERA].src.id;
                    app.hub.live.store(id, Ordering::Release);
                    save_settings(app);
                    refresh_all(app);
                }
                _ => {}
            });
        }
        _ => {}
    }
}

static TASKBAR_CREATED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

extern "system" fn msg_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        tray::WM_TRAY => {
            on_tray((lp.0 & 0xFFFF) as u32);
            LRESULT(0)
        }
        WM_SHOW => {
            with_app(show_window);
            LRESULT(0)
        }
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            // Explorer restarted: add the tray icon again.
            with_app(|a| tray::add(a.msg_hwnd, a.icon, "Phone Camera Hub"));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn hwnd_of(ui: &AppWindow) -> HWND {
    match ui.window().window_handle().window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => HWND(h.hwnd.get() as _),
        _ => HWND::default(),
    }
}

/// Creates the GPU preview child over the Slint window once it exists.
fn attach_preview(app: &mut App) {
    if !app.preview_hwnd.is_invalid() {
        return;
    }
    let main = hwnd_of(&app.ui);
    if main.is_invalid() {
        return;
    }
    unsafe {
        let style = GetWindowLongPtrW(main, GWL_STYLE);
        SetWindowLongPtrW(main, GWL_STYLE, style | WS_CLIPCHILDREN.0 as isize);
        let inst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        app.preview_hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("LLPreview"), w!(""), WS_CHILD | WS_CLIPSIBLINGS, 0, 0, 2, 2, Some(main), None, Some(inst), None)
            .unwrap_or_default();
    }
    app.main_hwnd = main;
    app.hub.ctl.hwnd.store(app.preview_hwnd.0 as isize, Ordering::Relaxed);
    app.visible = app.ui.window().is_visible();
    sync_preview(app);
}

pub fn run(start_hidden: bool) {
    let ui = AppWindow::new().expect("create window");
    let settings = load_settings();
    AUTOSTART.store(settings["autostart"] != false, Ordering::Relaxed);

    let (msg_hwnd, icon) = unsafe {
        let inst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(msg_proc), hInstance: inst, lpszClassName: w!("LensLinkWebcam"), ..Default::default() });
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(preview_proc),
            hInstance: inst,
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: w!("LLPreview"),
            ..Default::default()
        });
        // A hidden top-level window: owns the tray icon and its menu, and is
        // what a second launch finds.
        let h = CreateWindowExW(WINDOW_EX_STYLE(0), w!("LensLinkWebcam"), w!("Phone Camera Hub"), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst), None)
            .unwrap_or_default();
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);
        let icon = tray::make_icon(16 * windows::Win32::UI::HiDpi::GetDpiForSystem().max(96) as i32 / 96);
        tray::add(h, icon, "Phone Camera Hub");
        (h, icon)
    };

    let cols = [(); 3].map(|_| Rc::new(VecModel::<Group>::default()));
    ui.set_groups_0(ModelRc::from(cols[0].clone()));
    ui.set_groups_1(ModelRc::from(cols[1].clone()));
    ui.set_groups_2(ModelRc::from(cols[2].clone()));
    ui.set_show_preview(settings["preview"] != false);
    ui.set_auto_add(settings["autoadd"] != false);
    ui.set_auto_start(autostart());
    // Keep "Start with Windows" pointing at this exe (it moves with updates and renames).
    if tray::startup_enabled() {
        tray::set_startup(true);
    }
    ui.set_start_with_windows(tray::startup_enabled());

    let app = App {
        ui: ui.clone_strong(),
        hub: Hub::new(),
        sources: Vec::new(),
        next_id: 0,
        selected: None,
        settings_page: false,
        camera: None,
        vcam_note: String::new(),
        driver_busy: false,
        found: Vec::new(),
        msg_hwnd,
        main_hwnd: HWND::default(),
        preview_hwnd: HWND::default(),
        icon,
        visible: false,
        shm: None,
        show_seen: None,
        ticks: 0,
        ncols: ui.get_columns(),
        cols,
        row_models: Vec::new(),
        layout_sig: Vec::new(),
        choice_vals: HashMap::new(),
        touched: HashMap::new(),
        sent: HashMap::new(),
        confirm: None,
    };
    APP.with(|a| *a.borrow_mut() = Some(app));

    // ---- callbacks
    ui.on_select_phone(|i| {
        with_app(|a| select(a, i as usize));
    });
    ui.on_open_settings(|| {
        with_app(|a| {
            a.settings_page = true;
            refresh_driver(a);
            refresh_all(a);
        });
    });
    ui.on_search_now(|| {
        with_app(|a| a.ui.set_searching(true));
        crate::discovery::scan_now();
    });
    ui.on_open_add(|| {
        crate::discovery::scan_now();
        with_app(|a| {
            a.ui.set_add_error(SharedString::new());
            a.ui.set_add_open(true);
            refresh_found(a);
            sync_preview(a);
        });
    });
    ui.on_add_found(|i| {
        with_app(|a| {
            if let Some(f) = a.found.get(i as usize).cloned() {
                add_source(a, Config::new(f.kind, f.usb, &f.addr), &f.name);
                a.found.remove(i as usize);
                a.ui.set_add_open(false);
                let n = a.sources.len() - 1;
                save_settings(a);
                select(a, n);
            }
        });
    });
    ui.on_add_manual(|app_i, via, addr| {
        with_app(|a| {
            let usb = via == 0;
            let addr = addr.trim().to_string();
            if !usb && !valid_address(&addr) {
                a.ui.set_add_error("Type the phone's IP address (shown in the phone app), e.g. 192.168.1.20.".into());
                return;
            }
            if let Some(other) = (!usb).then(|| ip_taken(a, &addr, None)).flatten() {
                a.ui.set_add_error(format!("{other} already uses {addr}.").into());
                return;
            }
            let kind = if app_i == 0 { Kind::LensLink } else { Kind::CameraPhone };
            let cfg = Config::new(kind, usb, if usb { "" } else { &addr });
            add_source(a, cfg, "");
            a.ui.set_add_open(false);
            a.ui.set_add_address(SharedString::new());
            let n = a.sources.len() - 1;
            save_settings(a);
            select(a, n);
        });
    });
    ui.on_rename(|name| {
        with_app(|a| {
            if let Some(s) = a.selected.and_then(|i| a.sources.get(i)) {
                s.src.set_name(&name);
            }
            save_settings(a);
            refresh_list(a);
            refresh_detail(a);
        });
    });
    ui.on_go_live(|| {
        with_app(go_live);
    });
    ui.on_reconnect(|| {
        with_app(|a| {
            let Some(i) = a.selected else { return };
            if a.sources[i].disconnected {
                // A fresh connection, with everything saved for this phone.
                let cfg = a.sources[i].src.config();
                replace_source(a, i, cfg);
            } else {
                a.sources[i].src.reconnect();
            }
        });
    });
    ui.on_disconnect_phone(|| {
        with_app(|a| {
            let Some(i) = a.selected else { return };
            let s = &mut a.sources[i];
            s.src.stop();
            s.disconnected = true;
            s.connected = false;
            s.state = Value::Null;
            s.fps = 0;
            s.status = "Disconnected. The phone's camera is off; press Connect to use it again.".into();
            a.layout_sig.clear();
            refresh_all(a);
        });
    });
    ui.on_remove_phone(|| {
        with_app(|a| {
            let Some(s) = a.selected.and_then(|i| a.sources.get(i)) else { return };
            let (id, name) = (s.src.id, s.name());
            ask(a, Confirm::RemovePhone(id), format!("Remove {name}?"),
                "It leaves the list with its saved address, settings and camera profiles. If it's still running its app, it may be found and added again.".into());
        });
    });
    ui.on_profile_save(|n| {
        with_app(|a| profile_save(a, &n));
    });
    ui.on_profile_overwrite(|i| {
        with_app(|a| {
            let Some(s) = a.selected.and_then(|j| a.sources.get(j)) else { return };
            let name = s.src.config().profiles.get(i as usize).and_then(|p| p["name"].as_str().map(String::from));
            if let Some(name) = name {
                profile_save(a, &name);
            }
        });
    });
    ui.on_profile_apply(|i| {
        with_app(|a| profile_apply(a, i as usize));
    });
    ui.on_profile_delete(|i| {
        with_app(|a| {
            let Some(s) = a.selected.and_then(|j| a.sources.get(j)) else { return };
            let id = s.src.id;
            let name = s.src.config().profiles.get(i as usize).and_then(|p| p["name"].as_str().map(String::from)).unwrap_or_default();
            ask(a, Confirm::DeleteProfile(id, i as usize), format!("Delete profile \"{name}\"?"), "This can't be undone.".into());
        });
    });
    ui.on_check_updates(|| crate::update::check(true));
    ui.set_app_version(crate::update::VERSION.into());
    ui.on_confirm_accept(|| {
        with_app(confirm_accept);
    });
    ui.on_set_address(|t| {
        with_app(|a| {
            let t = t.trim().to_string();
            let Some(i) = a.selected else { return };
            if !valid_address(&t) {
                a.sources[i].error = Some(("That isn't an IP address, e.g. 192.168.1.20.".into(), Instant::now()));
                refresh_detail(a);
                return;
            }
            if let Some(other) = ip_taken(a, &t, Some(i)) {
                a.sources[i].error = Some((format!("{other} already uses {t}."), Instant::now()));
                refresh_detail(a);
                return;
            }
            let mut cfg = a.sources[i].src.config();
            if cfg.addr != t {
                cfg.addr = t;
                replace_selected(a, cfg);
            }
        });
    });
    ui.on_control(|k, v, i, c| {
        with_app(|a| on_control(a, &k, v, i, c));
    });
    ui.on_preview_toggled(|_| {
        with_app(|a| {
            save_settings(a);
            refresh_detail(a);
            sync_preview(a);
        });
    });
    ui.on_driver_action(|| {
        with_app(driver_action);
    });
    ui.on_setting_changed(|k, on| {
        with_app(|a| {
            match k.as_str() {
                "startup" => tray::set_startup(on),
                "autostart" => AUTOSTART.store(on, Ordering::Relaxed),
                _ => {}
            }
            save_settings(a);
        });
    });
    ui.window().on_close_requested(|| {
        with_app(hide_to_tray);
        slint::CloseRequestResponse::HideWindow
    });

    // ---- saved phones
    with_app(|a| {
        register_camera(a);
        refresh_driver(a);
        for cfg in settings["sources"].as_array().into_iter().flatten().filter_map(Config::from_json) {
            add_source(a, cfg, "");
        }
        if let Some(i) = settings["live"].as_u64().map(|i| i as usize).filter(|&i| i < a.sources.len()) {
            a.hub.live.store(a.sources[i].src.id, Ordering::Release);
            a.selected = Some(i);
        }
        refresh_all(a);
    });

    if !start_hidden {
        let _ = ui.show();
    }
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(250), || {
        with_app(|a| {
            attach_preview(a);
            tick(a);
        });
    });
    crate::discovery::start();
    // Updates: at start, then every 6 hours.
    crate::update::install_pending_at_startup();
    crate::update::check(false);
    let update_timer = slint::Timer::default();
    update_timer.start(slint::TimerMode::Repeated, Duration::from_secs(6 * 3600), || crate::update::check(false));
    let _ = slint::run_event_loop_until_quit();
    drop(timer);
    APP.with(|a| a.borrow_mut().take());
}
