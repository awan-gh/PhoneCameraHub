//! Phone Camera (our Android app) protocol, which started as CameraPhone's
//! (github.com/ViniciusCostaGrillo/cameraphone): HTTP on TCP 4748 with
//! `Authorization: Bearer usb-zero-config`. `GET /v1/stream?...` answers 200 and then streams
//! 16-byte-header packets; `PATCH /v1/control` adjusts the camera;
//! `GET /v1/capabilities` describes lenses. USB goes through `adb forward`,
//! Wi-Fi discovery through the app's UDP beacon on port 4749.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

pub const PORT: u16 = 4748;
pub const USB_TOKEN: &str = "usb-zero-config";
pub const TYPE_VIDEO: u8 = 1;
pub const FLAG_KEYFRAME: u8 = 1;
pub const FLAG_CODEC_CONFIG: u8 = 2;
const MAX_PAYLOAD: usize = 8 * 1024 * 1024;

pub struct Header {
    pub ty: u8,
    pub flags: u8,
    pub pts_us: u64,
}

pub fn read_packet(r: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<Header> {
    let mut h = [0u8; 16];
    r.read_exact(&mut h)?;
    // Out of step (leftovers of a replaced stream): slide to the next "CP\x01".
    let mut slid = 0;
    while h[0] != 0x43 || h[1] != 0x50 || h[2] != 1 {
        slid += 1;
        if slid > 16 << 20 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad CameraPhone packet"));
        }
        h.copy_within(1.., 0);
        r.read_exact(&mut h[15..])?;
    }
    let size = u32::from_be_bytes([0, h[13], h[14], h[15]]) as usize;
    if size > MAX_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized packet"));
    }
    buf.resize(size, 0);
    r.read_exact(buf)?;
    Ok(Header { ty: h[3], flags: h[12], pts_us: u64::from_be_bytes(h[4..12].try_into().unwrap()) })
}

fn connect(addr: &str) -> io::Result<TcpStream> {
    let sa: SocketAddr = addr
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad address"))?;
    // Phones in Wi-Fi power save often drop the first SYN; the retry
    // goes out after 3 s, so wait past that.
    let s = TcpStream::connect_timeout(&sa, Duration::from_secs(8))?;
    s.set_nodelay(true)?;
    Ok(s)
}

/// Sends a request and reads the status line + headers. Returns the status
/// code and a reader positioned at the body.
fn request(addr: &str, method: &str, path: &str, token: &str, body: &str) -> io::Result<(u16, BufReader<TcpStream>)> {
    let mut s = connect(addr)?;
    // A stream request that replaces another is answered only after the app
    // has stopped the old camera pipeline, which can take several seconds.
    s.set_read_timeout(Some(Duration::from_secs(if path.starts_with("/v1/stream") { 20 } else { 6 })))?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes())?;
    let mut r = BufReader::new(s);
    // When a stream replaces another, the app can write the old stream's
    // video to the new connection before its status line: skip to it.
    let mut line = Vec::new();
    let mut skipped = 0;
    let code = loop {
        line.clear();
        if r.read_until(b'\n', &mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "no answer"));
        }
        if let Some(i) = line.windows(7).position(|w| w == b"HTTP/1.") {
            let l = String::from_utf8_lossy(&line[i..]);
            break l.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        }
        skipped += line.len();
        if skipped > 16 << 20 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "no HTTP answer"));
        }
    };
    loop {
        line.clear();
        if r.read_until(b'\n', &mut line)? == 0 || line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    Ok((code, r))
}

pub fn status_error(code: u16) -> String {
    match code {
        401 | 429 | 503 => "This phone runs the older CameraPhone app, which the hub no longer supports. Install Phone Camera (PhoneCamera-Android APK from github.com/awan-gh/PhoneCameraHub/releases).".into(),
        c => format!("Phone answered HTTP {c}"),
    }
}

pub fn capabilities(addr: &str, token: &str) -> Result<serde_json::Value, String> {
    let (code, r) = request(addr, "GET", "/v1/capabilities", token, "").map_err(|e| crate::transport::explain(&e, "CameraPhone", addr))?;
    if code != 200 {
        return Err(status_error(code));
    }
    let mut body = Vec::new();
    let _ = r.take(1 << 20).read_to_end(&mut body);
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

/// Phone Camera app: the camera's live settings (changed on the phone too).
pub fn state(addr: &str, token: &str) -> Result<serde_json::Value, String> {
    let (code, r) = request(addr, "GET", "/v1/state", token, "").map_err(|e| e.to_string())?;
    if code != 200 {
        return Err(status_error(code));
    }
    let mut body = Vec::new();
    let _ = r.take(1 << 16).read_to_end(&mut body);
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

pub struct StreamParams {
    pub lens: String,
    pub w: u32,
    pub h: u32,
    pub fps: u32,
    pub hevc: bool,
    /// kbit/s; 0 = the phone picks (Phone Camera app; CameraPhone ignores it).
    pub bitrate: u32,
}

/// Opens the media stream; the reader is positioned at the first packet.
pub fn open_stream(addr: &str, token: &str, p: &StreamParams) -> Result<BufReader<TcpStream>, String> {
    let path = format!(
        "/v1/stream?lens={}&res={}x{}&fps={}&codec={}&hdr=0&bitrate={}",
        p.lens.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>(),
        p.w,
        p.h,
        p.fps,
        if p.hevc { "hevc" } else { "h264" },
        p.bitrate
    );
    let (code, r) = request(addr, "GET", &path, token, "").map_err(|e| crate::transport::explain(&e, "CameraPhone", addr))?;
    if code != 200 {
        return Err(status_error(code));
    }
    Ok(r)
}

/// Fire-and-forget control patch (short-lived connection).
pub fn patch(addr: String, token: String, body: String) {
    std::thread::spawn(move || {
        let _ = request(&addr, "PATCH", "/v1/control", &token, &body);
    });
}

/// Tells the phone whether it is on air (its tally light), fire-and-forget.
pub fn tally(addr: String, token: String, live: bool) {
    std::thread::spawn(move || {
        let body = format!(r#"{{"state":"{}"}}"#, if live { "live" } else { "idle" });
        let _ = request(&addr, "PUT", "/v1/tally", &token, &body);
    });
}

// ---- discovery ----------------------------------------------------------------

/// (model, host, needs PIN) from the app's UDP beacon: asked for on every
/// network adapter (a single broadcast leaves through one of them only), and
/// also heard passively (the app broadcasts it every 1.5 s).
pub fn discover(timeout: Duration) -> Vec<(String, String, bool)> {
    let passive = std::thread::spawn(move || {
        let mut out = Vec::new();
        let Ok(sock) = UdpSocket::bind("0.0.0.0:4749") else { return out };
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 512];
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            if left.is_zero() || sock.set_read_timeout(Some(left.min(Duration::from_millis(200)))).is_err() {
                break;
            }
            if let Ok((n, SocketAddr::V4(from))) = sock.recv_from(&mut buf) {
                out.extend(parse_beacon(&String::from_utf8_lossy(&buf[..n]), &from.ip().to_string()));
            }
        }
        out
    });
    let mut out = Vec::new();
    crate::transport::probe_all_interfaces(b"CAMPHONE_DISCOVER_V1", "255.255.255.255:4749", timeout, |msg, ip| {
        out.extend(parse_beacon(&String::from_utf8_lossy(msg), &ip.to_string()));
    });
    out.extend(passive.join().unwrap_or_default());
    let mut seen = std::collections::HashSet::new();
    out.retain(|f: &(String, String, bool)| seen.insert(f.1.clone()));
    out
}

/// Fallback for phones whose beacon and mDNS don't get through (seen on a
/// Pixel 8): try port 4748 on every address of this PC's private /24
/// networks, then ask what answered. (model, host, needs PIN).
pub fn sweep(timeout: Duration) -> Vec<(String, String, bool)> {
    use std::sync::{Arc, Mutex};
    let mut targets = Vec::new();
    for ip in crate::transport::local_ipv4s() {
        let o = ip.octets();
        let private = o[0] == 10 || (o[0] == 172 && (16..32).contains(&o[1])) || (o[0] == 192 && o[1] == 168);
        if private {
            targets.extend((1..=254u8).filter(|&h| h != o[3]).map(|h| std::net::Ipv4Addr::new(o[0], o[1], o[2], h)));
        }
    }
    let open = Arc::new(Mutex::new(Vec::new()));
    let chunks: Vec<Vec<std::net::Ipv4Addr>> = targets.chunks(8).map(|c| c.to_vec()).collect();
    let threads: Vec<_> = chunks
        .into_iter()
        .map(|chunk| {
            let open = open.clone();
            std::thread::spawn(move || {
                for ip in chunk {
                    if TcpStream::connect_timeout(&SocketAddr::from((ip, PORT)), timeout).is_ok() {
                        open.lock().unwrap_or_else(|e| e.into_inner()).push(ip);
                    }
                }
            })
        })
        .collect();
    for t in threads {
        let _ = t.join();
    }
    let open = std::mem::take(&mut *open.lock().unwrap_or_else(|e| e.into_inner()));
    open.into_iter()
        .filter_map(|ip| {
            let host = format!("{ip}:{PORT}");
            match request(&host, "GET", "/v1/capabilities", USB_TOKEN, "") {
                Ok((200, r)) => {
                    let mut body = Vec::new();
                    let _ = r.take(1 << 20).read_to_end(&mut body);
                    let v: serde_json::Value = serde_json::from_slice(&body).ok()?;
                    v["lenses"].is_array().then(|| (v["deviceModel"].as_str().unwrap_or("Android phone").to_string(), ip.to_string(), false))
                }
                Ok((401, _)) => Some(("Android phone".to_string(), ip.to_string(), true)),
                _ => None,
            }
        })
        .collect()
}

fn parse_beacon(msg: &str, ip: &str) -> Option<(String, String, bool)> {
    let mut f = msg.trim().splitn(4, '|');
    if f.next()? != "CAMPHONE_HERE_V1" {
        return None;
    }
    let port: u16 = f.next()?.parse().ok()?;
    let pin = f.next()? == "PIN_REQUIRED";
    let model = f.next().unwrap_or("Android").to_string();
    let host = if port == PORT { ip.to_string() } else { format!("{ip}:{port}") };
    Some((model, host, pin))
}

// ---- adb (USB) ------------------------------------------------------------------

/// Whether an adb binary was found (we never start one from PATH guesswork
/// just to poll; a missing adb means no Android USB discovery).
pub fn adb_available() -> bool {
    adb_path().is_absolute() || adb(&["version"]).is_some()
}

/// "Manufacturer Model", matching what the app's Wi-Fi beacon announces;
/// None when CameraPhone isn't installed on that device.
pub fn adb_model(serial: &str) -> Option<String> {
    // Our Phone Camera app, or the older CameraPhone (same protocol).
    let has = |pkg: &str| adb(&["-s", serial, "shell", "pm", "path", pkg]).is_some_and(|o| o.starts_with("package:"));
    if !has("app.phonecamera") {
        return None;
    }
    let m = adb(&["-s", serial, "shell", "getprop", "ro.product.manufacturer"])?;
    let d = adb(&["-s", serial, "shell", "getprop", "ro.product.model"])?;
    Some(format!("{} {}", m.trim(), d.trim()).trim().to_string()).filter(|s| !s.is_empty())
}

fn adb_path() -> std::path::PathBuf {
    let mut cands = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        cands.push(exe.with_file_name("adb").join("adb.exe"));
        cands.push(exe.with_file_name("adb.exe"));
    }
    // An Android SDK named by the usual variables, or Android Studio's default.
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(d) = std::env::var_os(var) {
            cands.push(std::path::PathBuf::from(d).join("platform-tools").join("adb.exe"));
        }
    }
    if let Some(l) = std::env::var_os("LOCALAPPDATA") {
        cands.push(std::path::PathBuf::from(l).join("Android\\Sdk\\platform-tools\\adb.exe"));
    }
    cands.into_iter().find(|p| p.exists()).unwrap_or_else(|| "adb.exe".into())
}

fn adb(args: &[&str]) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new(adb_path())
        .args(args)
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Serials of USB-attached, authorized Android devices.
pub fn adb_devices() -> Vec<String> {
    adb(&["devices"])
        .map(|o| parse_adb_devices(&o))
        .unwrap_or_default()
}

fn parse_adb_devices(o: &str) -> Vec<String> {
    o.lines()
        .skip(1)
        .filter_map(|l| {
            let mut p = l.split_whitespace();
            let serial = p.next()?;
            // Wireless debugging ("192.168.1.9:37237", "adb-XYZ._adb-tls-connect._tcp") isn't
            // a cable: that phone is reached over Wi-Fi directly.
            let wireless = serial.contains(':') || serial.contains("._adb");
            (p.next()? == "device" && !wireless && serial.chars().all(|c| c.is_ascii_alphanumeric() || ".:-_".contains(c)))
                .then(|| serial.to_string())
        })
        .collect()
}

/// `adb forward tcp:0 tcp:4748` for this device; returns "127.0.0.1:port".
pub fn usb_forward(serial: Option<&str>) -> Result<String, String> {
    let serial = match serial {
        Some(s) => s.to_string(),
        None => adb_devices()
            .into_iter()
            .next()
            .ok_or("No Android device on USB (enable USB debugging and allow this PC)")?,
    };
    // Reuse this device's existing forward: a new one per retry would pile up.
    let remote = format!("tcp:{PORT}");
    if let Some(list) = adb(&["forward", "--list"]) {
        for l in list.lines() {
            let f: Vec<&str> = l.split_whitespace().collect();
            if let [s, local, r] = f[..] {
                if s == serial && r == remote {
                    if let Some(port) = local.strip_prefix("tcp:") {
                        return Ok(format!("127.0.0.1:{port}"));
                    }
                }
            }
        }
    }
    let out = adb(&["-s", &serial, "forward", "tcp:0", &remote]).ok_or("adb forward failed (is adb installed?)")?;
    let port: u16 = out.trim().parse().map_err(|_| format!("adb forward: {out}"))?;
    Ok(format!("127.0.0.1:{port}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_header() {
        // Kotlin encodeHeader(video, keyframe|config, pts=5, size=3)
        let mut p = vec![0x43, 0x50, 1, 1, 0, 0, 0, 0, 0, 0, 0, 5, 3, 0, 0, 3];
        p.extend_from_slice(&[9, 9, 9]);
        let mut buf = Vec::new();
        let h = read_packet(&mut &p[..], &mut buf).unwrap();
        assert_eq!((h.ty, h.flags, h.pts_us), (1, 3, 5));
        assert_eq!(buf, vec![9, 9, 9]);
    }

    #[test]
    fn beacon_and_adb() {
        assert_eq!(
            parse_beacon("CAMPHONE_HERE_V1|4748|usb-zero-config|Google Pixel 8", "192.168.1.9"),
            Some(("Google Pixel 8".into(), "192.168.1.9".into(), false))
        );
        assert_eq!(parse_beacon("nope", "1.2.3.4"), None);
        let o = "List of devices attached\nABC123\tdevice\nXYZ\tunauthorized\n\n";
        assert_eq!(parse_adb_devices(o), vec!["ABC123".to_string()]);
        let w = "List of devices attached\n192.168.1.9:37237\tdevice\nadb-X-Y._adb-tls-connect._tcp\tdevice\nUSB1\tdevice\n";
        assert_eq!(parse_adb_devices(w), vec!["USB1".to_string()]);
    }
}
