//! cast-rec -- a fake TV that captures whatever the phone casts and saves
//! it with ffmpeg.
//!
//! One process hosts three servers:
//!
//! * DLNA  (SSDP + UPnP) on 9090 -- this is the path WeChat uses
//! * AirPlay on 9091 -- so the device also shows up in AirPlay pickers
//! * the web UI on an uncommon port -- current downloads, live streams and
//!   the files that were saved, with a download button for each
//!
//! Google Cast is intentionally not implemented.

mod airplay;
mod dlna;
mod ffmpeg;
mod http;
mod manager;
mod sources;
mod ssdp;
mod util;
mod web;

use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Options {
    name: String,
    out: PathBuf,
    ffmpeg: Option<String>,
    web_port: u16,
    dlna_port: u16,
    airplay_port: u16,
    ip: Option<std::net::Ipv4Addr>,
    referer: Option<String>,
    user_agent: Option<String>,
    no_airplay: bool,
}

fn usage() -> ! {
    println!(
        "cast-rec - a fake TV that captures cast URLs and downloads them

Usage: cast-rec [options]
  --name <name>          device name shown in the cast list (default NekoTV)
  --out <dir>            where the videos are saved (default ./downloads)
  --ffmpeg <path>        path to the ffmpeg executable (found automatically if unset)
  --web-port <port>      port of the web page (default 45871)
  --dlna-port <port>     port of the DLNA receiver (default 9090)
  --airplay-port <port>  port of the AirPlay receiver (default 9091)
  --ip <addr>            LAN address of this machine (detected if unset)
  --referer <header>     Referer header for the ffmpeg request
  --user-agent <ua>      User-Agent header for the ffmpeg request
  --no-airplay           start with AirPlay disabled (can be enabled from the page)
  -h, --help             show this help"
    );
    std::process::exit(0);
}

fn parse_args() -> Options {
    let mut options = Options {
        name: "NekoTV".to_string(),
        out: PathBuf::from("downloads"),
        ffmpeg: None,
        web_port: 45871,
        dlna_port: 9090,
        airplay_port: 9091,
        ip: None,
        referer: None,
        user_agent: None,
        no_airplay: false,
    };

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].clone();
        i += 1;
        let mut next = || {
            let value = args.get(i).cloned().unwrap_or_default();
            i += 1;
            value
        };
        match arg.as_str() {
            "-h" | "--help" => usage(),
            "--name" => options.name = next(),
            "--out" => options.out = PathBuf::from(next()),
            "--ffmpeg" => options.ffmpeg = Some(next()),
            "--web-port" => options.web_port = next().parse().unwrap_or(options.web_port),
            "--dlna-port" => options.dlna_port = next().parse().unwrap_or(options.dlna_port),
            "--airplay-port" => options.airplay_port = next().parse().unwrap_or(options.airplay_port),
            "--ip" => options.ip = next().parse().ok(),
            "--referer" => options.referer = Some(next()),
            "--user-agent" => options.user_agent = Some(next()),
            "--no-airplay" => options.no_airplay = true,
            other => {
                println!("unknown option: {other}");
                usage();
            }
        }
    }
    options
}

/// Where the device identity lives. It has to survive restarts, otherwise
/// the phone treats every start as a new device.
fn state_dir() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let local = exe_dir
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".state");
    if writable(&local) {
        return local;
    }
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let fallback = PathBuf::from(home).join(".cast-rec");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

fn writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".writable");
    if std::fs::write(&probe, b"x").is_ok() {
        let _ = std::fs::remove_file(&probe);
        return true;
    }
    false
}

fn stable_uuid(dir: &Path) -> String {
    let path = dir.join("device_uuid");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let value = text.trim().to_string();
        if !value.is_empty() {
            return value;
        }
    }
    let value = format!("uuid:{}", util::uuid4());
    let _ = std::fs::write(&path, &value);
    value
}

/// A MAC-shaped identifier for the AirPlay record.
fn stable_device_id(dir: &Path) -> String {
    let path = dir.join("airplay.device");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let value = text.trim().to_string();
        if value.len() == 12 {
            return value;
        }
    }
    let mut bytes = [0u8; 6];
    if !util::getrandom_bytes(&mut bytes) {
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = (i as u8 + 1) * 17;
        }
    }
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let _ = std::fs::write(&path, &hex);
    hex
}

/// The MAC address of the interface that carries `ip`.
///
/// AirPlay receivers are identified by their MAC; using the real one keeps
/// the phone from showing a second device with the same name.
fn real_mac(ip: std::net::Ipv4Addr) -> Option<String> {
    let interfaces = if_addrs::get_if_addrs().ok()?;
    for interface in interfaces {
        if let if_addrs::IfAddr::V4(v4) = &interface.addr {
            if v4.ip == ip {
                if let Some(mac) = interface.mac_addr() {
                    return Some(mac.to_string());
                }
            }
        }
    }
    None
}

fn main() {
    let options = parse_args();

    let ip = options.ip.unwrap_or_else(util::lan_ip);
    let state = state_dir();
    let uuid = stable_uuid(&state);
    // 12 hex digits, no separators.
    let device_id = real_mac(ip)
        .map(|mac| mac.replace(':', "").replace('-', "").to_lowercase())
        .unwrap_or_else(|| stable_device_id(&state));

    let ffmpeg_path = match ffmpeg::find_ffmpeg(options.ffmpeg.as_deref()) {
        Some(path) => path,
        None => {
            println!("WARNING: ffmpeg not found, videos cannot be saved. Use --ffmpeg <path>.");
            PathBuf::from("ffmpeg")
        }
    };

    let manager = Arc::new(manager::Manager::new(
        ffmpeg_path.clone(),
        options.out.clone(),
        options.referer.clone(),
        options.user_agent.clone(),
    ));

    let on_url: Arc<dyn Fn(String) + Send + Sync> = {
        let manager = Arc::clone(&manager);
        Arc::new(move |url: String| {
            println!("[cast] captured: {url}");
            manager.start(url);
        })
    };

    let on_stop: Arc<dyn Fn() + Send + Sync> = {
        let manager = Arc::clone(&manager);
        Arc::new(move || {
            if manager.stop_latest() {
                println!("[cast] stop requested, recording stopped");
            }
        })
    };

    // ---- Cast sources ----------------------------------------------------
    let sources = Arc::new(sources::Sources::new(
        options.name.clone(),
        uuid.clone(),
        ip,
        options.dlna_port,
        options.airplay_port,
        device_id.clone(),
        Arc::clone(&on_url),
        Arc::clone(&on_stop),
    ));

    println!();
    println!("  device  {}", options.name);
    println!("  lan ip  {ip}");
    println!("  ffmpeg  {}", ffmpeg_path.display());
    println!("  output  {}", options.out.display());
    println!();

    if let Err(error) = sources.enable_dlna() {
        println!("  DLNA failed to start: {error}");
    }
    if !options.no_airplay {
        if let Err(error) = sources.enable_airplay() {
            println!("  AirPlay failed to start: {error}");
        }
    }

    // ---- Web UI ----------------------------------------------------------
    let web = Arc::new(web::Web {
        manager: Arc::clone(&manager),
        device: options.name.clone(),
        ip: ip.to_string(),
        port: options.web_port,
        sources: Arc::clone(&sources),
    });
    {
        let web = Arc::clone(&web);
        let addr = format!("0.0.0.0:{}", options.web_port);
        std::thread::spawn(move || {
            let _ = http::serve(&addr, move |req| web::handle(&web, req));
        });
    }

    println!();
    println!("  web  http://{ip}:{}", options.web_port);
    println!();
    println!("  On the phone: open an app, share, cast, pick {}", options.name);
    println!();

    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}
