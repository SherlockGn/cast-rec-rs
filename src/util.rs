//! Small helpers shared by the receivers: LAN address, HTTP date, URL bits.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the epoch.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The address of the interface that carries the default route.
///
/// There is no portable "list my addresses" in std, so ask the routing
/// table: binding a UDP socket and "connecting" it to a public address
/// picks the source address without sending a single packet.
pub fn lan_ip() -> Ipv4Addr {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                if let IpAddr::V4(v4) = addr.ip() {
                    if !v4.is_loopback() {
                        return v4;
                    }
                }
            }
        }
    }
    Ipv4Addr::new(127, 0, 0, 1)
}

/// `Sun, 06 Nov 1994 08:49:37 GMT` -- the format SSDP and UPnP want.
pub fn http_date(secs: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    // 1970-01-01 was a Thursday.
    let dow = DAYS[(days.rem_euclid(7)) as usize];

    // Civil date from days since epoch (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!(
        "{dow}, {d:02} {} {y:04} {hour:02}:{minute:02}:{second:02} GMT",
        MONTHS[(m - 1) as usize]
    )
}

/// `&amp;` / `&lt;` / `&quot;` ... -- SOAP bodies carry escaped URLs.
pub fn html_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        rest = &rest[idx..];
        let Some(end) = rest.find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let replacement = match entity {
            "amp" => Some("&".to_string()),
            "lt" => Some("<".to_string()),
            "gt" => Some(">".to_string()),
            "quot" => Some("\"".to_string()),
            "apos" | "#39" => Some("'".to_string()),
            e if e.starts_with("#x") || e.starts_with("#X") => {
                u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32).map(String::from)
            }
            e if e.starts_with('#') => {
                e[1..].parse::<u32>().ok().and_then(char::from_u32).map(String::from)
            }
            _ => None,
        };
        match replacement {
            Some(text) => {
                out.push_str(&text);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// `%20` -> ` `, `%E4%B8%AD` -> the matching UTF-8 bytes
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(value) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// A UUID v4, used for the UDN and the UPnP event subscription ids.
pub fn uuid4() -> String {
    let mut bytes = [0u8; 16];
    if getrandom_bytes(&mut bytes) {
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
        format!(
            "{}{}{}{}-{}{}-{}{}-{}{}-{}{}{}{}{}{}",
            hex[0], hex[1], hex[2], hex[3], hex[4], hex[5], hex[6], hex[7],
            hex[8], hex[9], hex[10], hex[11], hex[12], hex[13], hex[14], hex[15]
        )
    } else {
        format!("{:016x}{:016x}", now_secs(), std::process::id())
    }
}

/// Random bytes. Only used for a device identifier, never for anything
/// security related, so a seeded mixer is good enough.
pub fn getrandom_bytes(buf: &mut [u8]) -> bool {
    let mut state = now_secs()
        ^ ((std::process::id() as u64) << 32)
        ^ (buf.as_ptr() as u64)
        ^ (std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(0));
    if state == 0 {
        state = 0x9E3779B97F4A7C15;
    }
    for byte in buf.iter_mut() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = (state & 0xff) as u8;
    }
    true
}
