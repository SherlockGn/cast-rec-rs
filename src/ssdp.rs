//! SSDP: the discovery half of DLNA.
//!
//! A phone searching for renderers sends `M-SEARCH` to 239.255.255.250:1900.
//! We answer with exactly one `200 OK` per request, echoing the search
//! target that was asked for -- a client that gets a mismatched `ST` drops
//! the device, which is why the packaged implementations got this wrong.

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::util::http_date;

pub const MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
pub const MULTICAST_PORT: u16 = 1900;

/// The search targets / notification types a real renderer announces.
pub const NOTIFY_TYPES: [&str; 5] = [
    "upnp:rootdevice",
    "urn:schemas-upnp-org:device:MediaRenderer:1",
    "urn:schemas-upnp-org:service:AVTransport:1",
    "urn:schemas-upnp-org:service:RenderingControl:1",
    "urn:schemas-upnp-org:service:ConnectionManager:1",
];

const SERVER: &str = "Linux/4.9 UPnP/1.0 DLNADOC/1.50 Xiaomi-DLNA/1.0";

pub struct Ssdp {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Ssdp {
    /// Stop answering and joining the responder thread. Sends `ssdp:byebye`
    /// so clients drop the device right away.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Ssdp {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start the responder. `location` is the URL of the device description.
pub fn start(
    uuid: String,
    location: String,
    local_ip: Ipv4Addr,
    nls: String,
) -> std::io::Result<Ssdp> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.bind(&SockAddr::from(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), MULTICAST_PORT)))?;
    socket.join_multicast_v4(&MULTICAST_ADDR, &local_ip)?;
    socket.set_multicast_loop_v4(true)?;
    socket.set_multicast_if_v4(&local_ip)?;
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;

    let stop = Arc::new(AtomicBool::new(false));

    let thread_stop = Arc::clone(&stop);
    let thread = std::thread::spawn(move || {
        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
        let mut idle = 0u32;
        loop {
            if thread_stop.load(Ordering::Relaxed) {
                byebye(&socket, &uuid);
                break;
            }
            match socket.recv_from(&mut buf) {
                Ok((len, from)) => {
                    idle = 0;
                    let bytes = unsafe {
                        std::slice::from_raw_parts(buf.as_ptr() as *const u8, len)
                    };
                    let msg = String::from_utf8_lossy(bytes).to_string();
                    if !msg.contains("M-SEARCH") {
                        continue;
                    }
                    let Some(st) = extract_st(&msg) else {
                        continue;
                    };
                    respond(&socket, &uuid, &location, &nls, &st, from);
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    idle += 1;
                    if idle >= 10 {
                        idle = 0;
                        notify(&socket, &uuid, &location);
                    }
                }
                Err(_) => break,
            }
        }
    });

    Ok(Ssdp {
        stop,
        thread: Some(thread),
    })
}

/// `ST: urn:...` out of an M-SEARCH request.
fn extract_st(msg: &str) -> Option<String> {
    for line in msg.lines() {
        let trimmed = line.trim_start();
        let Some(head) = trimmed.get(..3) else {
            continue;
        };
        if !head.eq_ignore_ascii_case("ST:") {
            continue;
        }
        let value = trimmed[3..].trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

fn respond(
    socket: &Socket,
    uuid: &str,
    location: &str,
    nls: &str,
    st: &str,
    to: SockAddr,
) {
    let targets: Vec<String> = if st == "ssdp:all" {
        NOTIFY_TYPES.iter().map(|t| t.to_string()).collect()
    } else {
        vec![st.to_string()]
    };

    let date = http_date(crate::util::now_secs());
    for target in targets {
        let usn = if target == uuid {
            uuid.to_string()
        } else {
            format!("{uuid}::{target}")
        };
        let msg = format!(
            "HTTP/1.1 200 OK\r\n\
             CACHE-CONTROL: max-age=120\r\n\
             DATE: {date}\r\n\
             OPT: \"http://schemas.upnp.org/upnp/1/0/\"; ns=01\r\n\
             01-NLS: {nls}\r\n\
             LOCATION: {location}\r\n\
             ST: {target}\r\n\
             USN: {usn}\r\n\
             SERVER: {SERVER}\r\n\
             X-User-Agent: redsonic\r\n\
             EXT:\r\n\
             \r\n"
        );
        let _ = socket.send_to(msg.as_bytes(), &to);
    }
}

/// `NOTIFY ssdp:byebye`, so clients remove the device when it is disabled.
fn byebye(socket: &Socket, uuid: &str) {
    let mut targets = vec![uuid.to_string()];
    targets.extend(NOTIFY_TYPES.iter().map(|t| t.to_string()));
    for nt in targets {
        let usn = if nt == uuid {
            uuid.to_string()
        } else {
            format!("{uuid}::{nt}")
        };
        let msg = format!(
            "NOTIFY * HTTP/1.1\r\n\
             HOST: {MULTICAST_ADDR}:{MULTICAST_PORT}\r\n\
             NT: {nt}\r\n\
             NTS: ssdp:byebye\r\n\
             USN: {usn}\r\n\
             \r\n"
        );
        let _ = socket.send_to(
            msg.as_bytes(),
            &SockAddr::from(SocketAddr::new(MULTICAST_ADDR.into(), MULTICAST_PORT)),
        );
    }
}

/// Periodic `NOTIFY ssdp:alive`, so the device stays in the client's list.
fn notify(socket: &Socket, uuid: &str, location: &str) {
    let mut targets = vec![uuid.to_string()];
    targets.extend(NOTIFY_TYPES.iter().map(|t| t.to_string()));
    for nt in targets {
        let usn = if nt == uuid {
            uuid.to_string()
        } else {
            format!("{uuid}::{nt}")
        };
        let msg = format!(
            "NOTIFY * HTTP/1.1\r\n\
             HOST: {MULTICAST_ADDR}:{MULTICAST_PORT}\r\n\
             CACHE-CONTROL: max-age=120\r\n\
             LOCATION: {location}\r\n\
             NT: {nt}\r\n\
             NTS: ssdp:alive\r\n\
             USN: {usn}\r\n\
             SERVER: {SERVER}\r\n\
             \r\n"
        );
        let _ = socket.send_to(
            msg.as_bytes(),
            &SockAddr::from(SocketAddr::new(MULTICAST_ADDR.into(), MULTICAST_PORT)),
        );
    }
}
