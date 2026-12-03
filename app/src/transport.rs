//! How we reach the phone: LAN TCP, USB through Apple Mobile Device
//! Service's usbmuxd protocol (localhost:27015), and a one-shot mDNS browse
//! for `_lenslink._tcp` — ports of the OBS plugin's usbmux.c and mdns.c.

use crate::proto::PORT;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

/// A connection error in words: what it most likely means for a phone.
pub fn explain(e: &io::Error, app: &str, host: &str) -> String {
    match e.kind() {
        io::ErrorKind::ConnectionRefused => format!("{app} isn't open on the phone at {host}"),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            format!("No phone answers at {host} (it may be off, asleep, on another network, or have a VPN on)")
        }
        io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => format!("{host} isn't reachable from this PC's networks"),
        _ => format!("Can't reach {host}: {e}"),
    }
}

pub fn connect_lan(host: &str) -> io::Result<TcpStream> {
    let ip: Ipv4Addr = host
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "not an IPv4 address"))?;
    let s = TcpStream::connect_timeout(&SocketAddr::V4(SocketAddrV4::new(ip, PORT)), Duration::from_secs(3))?;
    s.set_nodelay(true)?;
    Ok(s)
}

// ---- usbmuxd ---------------------------------------------------------------

const PROLOGUE: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n";

fn mux_open() -> io::Result<TcpStream> {
    let s = TcpStream::connect_timeout(&"127.0.0.1:27015".parse().unwrap(), Duration::from_secs(1))?;
    s.set_read_timeout(Some(Duration::from_secs(1)))?;
    s.set_write_timeout(Some(Duration::from_secs(1)))?;
    Ok(s)
}

fn mux_send(s: &mut TcpStream, tag: u32, body: &str) -> io::Result<()> {
    let xml = format!("{PROLOGUE}<plist version=\"1.0\"><dict>{body}<key>ProgName</key><string>lenslink</string><key>ClientVersionString</key><string>1.0</string></dict></plist>");
    let mut msg = Vec::with_capacity(16 + xml.len());
    for v in [16 + xml.len() as u32, 1, 8, tag] {
        msg.extend_from_slice(&v.to_le_bytes());
    }
    msg.extend_from_slice(xml.as_bytes());
    s.write_all(&msg)
}

fn mux_recv(s: &mut TcpStream) -> io::Result<String> {
    let mut h = [0u8; 16];
    s.read_exact(&mut h)?;
    let total = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize;
    if !(16..=1 << 20).contains(&total) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad usbmux reply"));
    }
    let mut body = vec![0u8; total - 16];
    s.read_exact(&mut body)?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Value of the first `<tag>` after `<key>key</key>` within `xml`.
fn value_after<'a>(xml: &'a str, key: &str, tag: &str) -> Option<&'a str> {
    let k = format!("<key>{key}</key>");
    let rest = &xml[xml.find(&k)? + k.len()..];
    let open = format!("<{tag}>");
    let start = rest.find(&open)? + open.len();
    let end = rest[start..].find('<')? + start;
    Some(&rest[start..end])
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsbDevice {
    pub id: i64,
    pub udid: String,
}

/// Attached USB devices (Wi-Fi sync entries skipped). Empty when Apple
/// Mobile Device Service isn't installed or running.
pub fn usb_devices() -> Vec<UsbDevice> {
    let reply = (|| {
        let mut s = mux_open()?;
        mux_send(&mut s, 1, "<key>MessageType</key><string>ListDevices</string>")?;
        mux_recv(&mut s)
    })();
    reply.map(|r| parse_devices(&r)).unwrap_or_default()
}

fn parse_devices(reply: &str) -> Vec<UsbDevice> {
    // Each device appears as a <dict> under DeviceList holding DeviceID
    // (twice: top level and in Properties). Split on DeviceID occurrences
    // and bound each device's fields by the next *different* id, as the
    // plugin does — robust to Apple's pretty-printing and key order.
    let key = "<key>DeviceID</key>";
    let mut hits: Vec<(usize, i64)> = Vec::new();
    let mut from = 0;
    while let Some(p) = reply[from..].find(key) {
        let pos = from + p;
        from = pos + key.len();
        if let Some(v) = value_after(&reply[pos..], "DeviceID", "integer").and_then(|v| v.trim().parse().ok()) {
            hits.push((pos, v));
        }
    }
    let mut out: Vec<UsbDevice> = Vec::new();
    for (i, &(pos, id)) in hits.iter().enumerate() {
        if id < 0 || hits[..i].iter().any(|h| h.1 == id) {
            continue;
        }
        let end = hits[i + 1..].iter().find(|h| h.1 != id).map_or(reply.len(), |h| h.0);
        let region = &reply[pos..end];
        if value_after(region, "ConnectionType", "string").is_some_and(|c| c.starts_with("Network")) {
            continue;
        }
        let udid = value_after(region, "SerialNumber", "string").unwrap_or("").to_string();
        out.push(UsbDevice { id, udid });
    }
    out
}

/// Opens a raw pipe to the app's port on a USB device.
pub fn connect_usb(device_id: i64) -> io::Result<TcpStream> {
    let mut s = mux_open()?;
    let port_be = PORT.swap_bytes();
    mux_send(
        &mut s,
        2,
        &format!("<key>MessageType</key><string>Connect</string><key>DeviceID</key><integer>{device_id}</integer><key>PortNumber</key><integer>{port_be}</integer>"),
    )?;
    let reply = mux_recv(&mut s)?;
    let result: i64 = value_after(&reply, "Number", "integer").and_then(|v| v.trim().parse().ok()).unwrap_or(-1);
    if result != 0 {
        return Err(io::Error::new(io::ErrorKind::ConnectionRefused, "LensLink isn't listening on the phone"));
    }
    s.set_read_timeout(None)?;
    s.set_write_timeout(None)?;
    s.set_nodelay(true)?;
    Ok(s)
}

/// The device's name ("Emma's iPhone") from lockdownd on the device (port
/// 62078 through usbmux). DeviceName is readable without a pairing session.
pub fn usb_device_name(device_id: i64) -> Option<String> {
    let mut s = mux_open().ok()?;
    let port_be = 62078u16.swap_bytes();
    mux_send(
        &mut s,
        3,
        &format!("<key>MessageType</key><string>Connect</string><key>DeviceID</key><integer>{device_id}</integer><key>PortNumber</key><integer>{port_be}</integer>"),
    )
    .ok()?;
    let reply = mux_recv(&mut s).ok()?;
    if value_after(&reply, "Number", "integer")?.trim() != "0" {
        return None;
    }
    // lockdownd frames plists with a 4-byte big-endian length.
    let req = format!("{PROLOGUE}<plist version=\"1.0\"><dict><key>Label</key><string>lenslink</string><key>Key</key><string>DeviceName</string><key>Request</key><string>GetValue</string></dict></plist>");
    let mut msg = (req.len() as u32).to_be_bytes().to_vec();
    msg.extend_from_slice(req.as_bytes());
    s.write_all(&msg).ok()?;
    let mut len = [0u8; 4];
    s.read_exact(&mut len).ok()?;
    let n = u32::from_be_bytes(len) as usize;
    if n > 1 << 16 {
        return None;
    }
    let mut body = vec![0u8; n];
    s.read_exact(&mut body).ok()?;
    let body = String::from_utf8_lossy(&body);
    value_after(&body, "Value", "string").map(xml_unescape)
}

fn xml_unescape(s: &str) -> String {
    s.replace("&apos;", "'").replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

// ---- mDNS -----------------------------------------------------------------

pub const LENSLINK_SERVICE: &str = "_lenslink._tcp.local";

/// One-shot browse (RFC 6762 §5.1, unicast-response bit from an ephemeral
/// port). Returns (phone name, IPv4).
/// Bonjour instances of `service` (e.g. "_lenslink._tcp.local"): (name, IPv4).
pub fn mdns_browse(service: &str, timeout: Duration) -> Vec<(String, String)> {
    let mut q = vec![0u8; 12];
    q[5] = 1; // qdcount
    for label in service.split('.') {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 12, 0x80, 1]); // root, PTR, QU|IN
    let mut out: Vec<(String, String)> = Vec::new();
    probe_all_interfaces(&q, "224.0.0.251:5353", timeout, |msg, from| {
        let host = from.to_string();
        if !out.iter().any(|(_, h)| *h == host) {
            if let Some(name) = parse_ptr(msg, service) {
                out.push((name, host));
            }
        }
    });
    out
}

/// This PC's IPv4 addresses (every adapter), loopback excluded.
pub fn local_ipv4s() -> Vec<Ipv4Addr> {
    use std::net::ToSocketAddrs;
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".into());
    let mut ips: Vec<Ipv4Addr> = (host.as_str(), 0)
        .to_socket_addrs()
        .map(|a| a.filter_map(|a| match a { SocketAddr::V4(v) => Some(*v.ip()), _ => None }).collect())
        .unwrap_or_default();
    ips.retain(|ip| !ip.is_loopback());
    ips.dedup();
    ips
}

/// Sends `msg` to `dest` (multicast or broadcast) from every network
/// interface and hands each reply to `on_reply` until `timeout`. Sending
/// once from the default route misses phones when a PC has several networks
/// (VPN adapters, a second NIC): the query leaves through the wrong one.
pub fn probe_all_interfaces(msg: &[u8], dest: &str, timeout: Duration, mut on_reply: impl FnMut(&[u8], Ipv4Addr)) {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{IP_MULTICAST_IF, IPPROTO_IP, SOCKET, setsockopt};
    let mut socks = Vec::new();
    for ip in local_ipv4s() {
        let Ok(s) = UdpSocket::bind((ip, 0)) else { continue };
        let _ = s.set_broadcast(true);
        let _ = s.set_nonblocking(true);
        // Multicast leaves through this socket's own interface.
        unsafe {
            setsockopt(SOCKET(s.as_raw_socket() as usize), IPPROTO_IP.0, IP_MULTICAST_IF, Some(&ip.octets()));
        }
        let _ = s.send_to(msg, dest);
        socks.push(s);
    }
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 1500];
    while Instant::now() < deadline {
        let mut got = false;
        for s in &socks {
            while let Ok((n, SocketAddr::V4(from))) = s.recv_from(&mut buf) {
                got = true;
                on_reply(&buf[..n], *from.ip());
            }
        }
        if !got {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

/// Reads a possibly compressed name at `off`; returns (labels, offset past it).
fn read_name(msg: &[u8], mut off: usize) -> Option<(Vec<Vec<u8>>, usize)> {
    let mut labels = Vec::new();
    let mut next = None;
    let mut jumps = 0;
    loop {
        let c = *msg.get(off)?;
        if c == 0 {
            return Some((labels, next.unwrap_or(off + 1)));
        }
        if c & 0xC0 == 0xC0 {
            jumps += 1;
            if jumps > 16 {
                return None;
            }
            let lo = *msg.get(off + 1)? as usize;
            next.get_or_insert(off + 2);
            off = ((c as usize & 0x3F) << 8) | lo;
            continue;
        }
        let end = off + 1 + c as usize;
        labels.push(msg.get(off + 1..end)?.to_vec());
        off = end;
    }
}

fn parse_ptr(msg: &[u8], service: &str) -> Option<String> {
    if msg.len() < 12 {
        return None;
    }
    let qd = u16::from_be_bytes([msg[4], msg[5]]);
    let an = u16::from_be_bytes([msg[6], msg[7]]);
    let mut off = 12;
    for _ in 0..qd {
        off = read_name(msg, off)?.1 + 4;
    }
    for _ in 0..an {
        let (name, o) = read_name(msg, off)?;
        let ty = u16::from_be_bytes([*msg.get(o)?, *msg.get(o + 1)?]);
        let rdlen = u16::from_be_bytes([*msg.get(o + 8)?, *msg.get(o + 9)?]) as usize;
        let rdata = o + 10;
        off = rdata + rdlen;
        let joined = name.iter().map(|l| String::from_utf8_lossy(l)).collect::<Vec<_>>().join(".");
        if ty == 12 && joined.eq_ignore_ascii_case(service) {
            let (inst, _) = read_name(msg, rdata)?;
            return inst.first().map(|l| String::from_utf8_lossy(l).into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_skip_network_and_dedupe() {
        let xml = "<dict><key>DeviceList</key><array>\
            <dict><key>DeviceID</key><integer>3</integer><key>Properties</key><dict>\
            <key>ConnectionType</key><string>USB</string><key>DeviceID</key><integer>3</integer>\
            <key>SerialNumber</key><string>abc</string></dict></dict>\
            <dict><key>DeviceID</key><integer>4</integer><key>Properties</key><dict>\
            <key>ConnectionType</key><string>Network</string><key>DeviceID</key><integer>4</integer>\
            </dict></dict></array></dict>";
        assert_eq!(parse_devices(xml), vec![UsbDevice { id: 3, udid: "abc".into() }]);
    }

    #[test]
    fn ptr_answer() {
        // Response: 0 questions, 1 answer: _lenslink._tcp.local PTR "Emma's iPhone"._lenslink._tcp.local
        let mut m = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        for l in LENSLINK_SERVICE.split('.') {
            m.push(l.len() as u8);
            m.extend_from_slice(l.as_bytes());
        }
        m.push(0);
        m.extend_from_slice(&[0, 12, 0, 1, 0, 0, 0, 120]);
        let inst = b"Emma's iPhone";
        let rd_len = 1 + inst.len() + 2;
        m.extend_from_slice(&(rd_len as u16).to_be_bytes());
        m.push(inst.len() as u8);
        m.extend_from_slice(inst);
        m.extend_from_slice(&[0xC0, 12]);
        assert_eq!(parse_ptr(&m, LENSLINK_SERVICE).as_deref(), Some("Emma's iPhone"));
    }
}
