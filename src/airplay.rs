//! The AirPlay half: mDNS advertisement plus the HTTP endpoints an iOS
//! client talks to.
//!
//! Pairing (HAP: SRP + X25519 + ChaCha20-Poly1305) is not implemented, so
//! this is an AirPlay 1 style receiver: the client may still hand us a
//! media URL over `/play` or `/action`. The DLNA path is the one WeChat
//! actually uses; this receiver exists so the device also shows up in
//! AirPlay pickers.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use mdns_sd::{ServiceDaemon, ServiceInfo};
use plist::{Dictionary, Value};

use crate::http::{Request, Response};

/// Captured from a real AirPlay 2 receiver: iOS filters receivers by these
/// capability bits, and a mismatch hides the device.
const REAL_FEATURES: &str = "0x527FFFF7,0x1E";
const REAL_FEATURES_INT: i64 = 0x1E5A7FFFF7;
const REAL_MODEL: &str = "AppleTV3,2";
const REAL_SRCVERS: &str = "220.68";
const REAL_STATUS_FLAGS: i64 = 68;
const PI: &str = "2e388006-13ba-4041-9a67-25dd4a43d536";

pub struct AirPlay {
    pub name: String,
    pub device_id: String,
    pub on_url: Arc<dyn Fn(String) + Send + Sync>,
    /// Called when the client stops the playback.
    pub on_stop: Arc<dyn Fn() + Send + Sync>,
}

/// Advertise `_airplay._tcp` and `_raop._tcp`, like every real receiver.
/// The returned daemon keeps the records alive; call `shutdown()` on it to
/// withdraw them (sends the mDNS goodbye packets).
pub fn advertise(airplay: &AirPlay, ip: Ipv4Addr, port: u16) -> std::io::Result<ServiceDaemon> {
    let daemon = ServiceDaemon::new().map_err(io_error)?;

    let mut props: HashMap<String, String> = HashMap::new();
    props.insert("deviceid".into(), airplay.device_id.clone());
    props.insert("features".into(), REAL_FEATURES.into());
    props.insert("flags".into(), "0x4".into());
    props.insert("model".into(), REAL_MODEL.into());
    props.insert("srcvers".into(), REAL_SRCVERS.into());
    props.insert("pi".into(), PI.into());
    props.insert("protovers".into(), "1.1".into());
    props.insert("vv".into(), "2".into());
    props.insert("acl".into(), "0".into());

    let host = format!("{}-castrec.local.", airplay.name.replace(' ', "-"));
    let info = ServiceInfo::new(
        "_airplay._tcp.local.",
        &airplay.name,
        &host,
        IpAddr::V4(ip),
        port,
        props.clone(),
    )
    .map_err(io_error)?;
    daemon.register(info).map_err(io_error)?;

    let mac = airplay.device_id.replace(':', "").to_lowercase();
    let mut raop: HashMap<String, String> = HashMap::new();
    raop.insert("txtvers".into(), "1".into());
    raop.insert("et".into(), "0,0,1".into());
    raop.insert("md".into(), "0,1,2".into());
    raop.insert("sf".into(), "0x4".into());
    raop.insert("am".into(), airplay.name.clone());
    raop.insert("cn".into(), "0,1".into());
    raop.insert("sr".into(), "44100".into());
    raop.insert("ss".into(), "16".into());
    raop.insert("tp".into(), "UDP".into());
    raop.insert("vn".into(), "65537".into());
    raop.insert("vs".into(), "170.0".into());
    raop.insert("md2".into(), "0,1,2,257".into());
    raop.insert("da".into(), "true".into());

    let info = ServiceInfo::new(
        "_raop._tcp.local.",
        &format!("{mac}@{}", airplay.name),
        &host,
        IpAddr::V4(ip),
        port,
        raop,
    )
    .map_err(io_error)?;
    daemon.register(info).map_err(io_error)?;

    Ok(daemon)
}

fn io_error(error: mdns_sd::Error) -> std::io::Error {
    std::io::Error::other(error.to_string())
}

pub fn handle(airplay: &Arc<AirPlay>, request: &Request) -> Response {
    let path = request.path.as_str();
    println!("[airplay] {} {path}", request.method);

    match (request.method.as_str(), path) {
        ("GET", "/info") | ("GET", "/server-info") => device_info(airplay),
        ("GET", "/playback-info") | ("POST", "/playback-info") => playback_info(),
        ("POST", "/play") => {
            if let Some(url) = location_from_body(&request.body) {
                (airplay.on_url)(url);
            }
            Response::new(200, "text/plain", Vec::new())
        }
        ("POST", "/action") => {
            if let Some(url) = location_from_body(&request.body) {
                (airplay.on_url)(url);
            }
            Response::new(200, "text/plain", Vec::new())
        }
        // The client ended the playback.
        ("POST", "/stop") => {
            (airplay.on_stop)();
            Response::new(200, "text/plain", Vec::new())
        }
        ("POST", "/rate") => {
            // A rate of 0 is a pause, which ends the recording.
            if rate_is_zero(&request.body) {
                (airplay.on_stop)();
            }
            Response::new(200, "text/plain", Vec::new())
        }
        ("POST", "/fp-setup") | ("POST", "/fp-setup2") => Response::new(200, "text/plain", Vec::new()),
        ("POST", "/pair-setup") | ("POST", "/pair-verify") => pair_error(),
        _ => Response::new(200, "text/plain", Vec::new()),
    }
}

/// `rate` == 0 in an AirPlay body means "stopped".
fn rate_is_zero(body: &[u8]) -> bool {
    if let Ok(Value::Dictionary(dict)) = plist::from_bytes::<Value>(body) {
        if let Some(Value::Real(rate)) = dict.get("rate") {
            return *rate == 0.0;
        }
        if let Some(Value::Integer(rate)) = dict.get("rate") {
            return rate.as_signed() == Some(0);
        }
    }
    false
}

fn device_info(airplay: &Arc<AirPlay>) -> Response {
    let mut dict = Dictionary::new();
    dict.insert("deviceID".into(), Value::String(airplay.device_id.clone()));
    dict.insert("features".into(), Value::from(REAL_FEATURES_INT));
    dict.insert("model".into(), Value::String(REAL_MODEL.into()));
    dict.insert("protocolVersion".into(), Value::String("1.1".into()));
    dict.insert("sourceVersion".into(), Value::String(REAL_SRCVERS.into()));
    dict.insert("sdk".into(), Value::String("AirPlay;2.0.2".into()));
    dict.insert("name".into(), Value::String(airplay.name.clone()));
    dict.insert("macAddress".into(), Value::String(airplay.device_id.clone()));
    dict.insert("pi".into(), Value::String(PI.into()));
    dict.insert("statusFlags".into(), Value::from(REAL_STATUS_FLAGS));
    dict.insert("keepAliveLowPower".into(), Value::from(1i64));
    dict.insert("keepAliveSendStatsAsBody".into(), Value::from(1i64));
    dict.insert("vv".into(), Value::from(2i64));

    let mut display = Dictionary::new();
    display.insert("width".into(), Value::from(1920i64));
    display.insert("height".into(), Value::from(1080i64));
    display.insert("rotation".into(), Value::Boolean(false));
    display.insert("widthPhysical".into(), Value::Boolean(false));
    display.insert("heightPhysical".into(), Value::Boolean(false));
    display.insert("widthPixels".into(), Value::from(1920i64));
    display.insert("heightPixels".into(), Value::from(1080i64));
    display.insert("refreshRate".into(), Value::from(60i64));
    display.insert("maxFPS".into(), Value::from(60i64));
    display.insert("features".into(), Value::from(14i64));
    display.insert("overscanned".into(), Value::Boolean(false));
    display.insert(
        "uuid".into(),
        Value::String("e5f7a68d-7b0f-4305-984b-274f677a150f".into()),
    );
    dict.insert("displays".into(), Value::Array(vec![Value::Dictionary(display)]));

    let mut format = Dictionary::new();
    format.insert("audioInputFormats".into(), Value::from(67_108_860i64));
    format.insert("audioOutputFormats".into(), Value::from(67_108_860i64));
    format.insert("type".into(), Value::from(100i64));
    let mut format2 = format.clone();
    format2.insert("type".into(), Value::from(101i64));
    dict.insert(
        "audioFormats".into(),
        Value::Array(vec![Value::Dictionary(format), Value::Dictionary(format2)]),
    );

    let mut latency = Dictionary::new();
    latency.insert("audioType".into(), Value::String("default".into()));
    latency.insert("inputLatencyMicros".into(), Value::from(0i64));
    latency.insert("outputLatencyMicros".into(), Value::from(0i64));
    latency.insert("type".into(), Value::from(100i64));
    let mut latency2 = latency.clone();
    latency2.insert("type".into(), Value::from(101i64));
    dict.insert(
        "audioLatencies".into(),
        Value::Array(vec![
            Value::Dictionary(latency),
            Value::Dictionary(latency2),
        ]),
    );

    let mut out = Vec::new();
    if plist::to_writer_binary(&mut out, &Value::Dictionary(dict)).is_err() {
        return Response::new(500, "text/plain", b"plist error".to_vec());
    }
    Response::new(
        200,
        "application/x-apple-binary-plist",
        out,
    )
}

fn playback_info() -> Response {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>category</key><string>video</string>
  <key>rate</key><real>1</real>
  <key>volume</key><real>1</real>
  <key>uuid</key><string>e5f7a68d-7b0f-4305-984b-274f677a150f</string>
</dict>
</plist>"#;
    Response::new(200, "application/x-apple-plist", body.as_bytes().to_vec())
}

/// Pairing is not implemented; tell the client instead of hanging.
fn pair_error() -> Response {
    let mut dict = Dictionary::new();
    dict.insert("error".into(), Value::String("authenticate".into()));
    let mut out = Vec::new();
    if plist::to_writer_binary(&mut out, &Value::Dictionary(dict)).is_err() {
        return Response::new(500, "text/plain", b"plist error".to_vec());
    }
    Response::new(200, "application/x-apple-binary-plist", out)
}

/// Pull the media URL out of an AirPlay request body.
///
/// The body is a plist (`Content-Location` for `/play`, `url` for
/// `/action`); older clients send `Content-Location: <url>` as plain text.
fn location_from_body(body: &[u8]) -> Option<String> {
    if body.is_empty() {
        return None;
    }

    if let Ok(Value::Dictionary(dict)) = plist::from_bytes::<Value>(body) {
        for key in ["Content-Location", "url", "contentLocation"] {
            if let Some(Value::String(value)) = dict.get(key) {
                if !value.is_empty() {
                    return Some(value.clone());
                }
            }
        }
    }

    let text = String::from_utf8_lossy(body);
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line
            .strip_prefix("Content-Location:")
            .or_else(|| line.strip_prefix("Content-Location"))
        {
            let value = rest.trim();
            if value.starts_with("http://") || value.starts_with("https://") {
                return Some(value.to_string());
            }
        }
    }
    None
}
