//! The DLNA (UPnP) half: device description, service descriptions, and the
//! SOAP control endpoint. `SetAVTransportURI` is where the phone hands us
//! the real media URL.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::http::{Request, Response};
use crate::util::{html_unescape, now_secs, uuid4};

const LAST_CHANGE_STOPPED: &str = "&lt;Event xmlns=&quot;urn:schemas-upnp-org:metadata-1-0/AVT/&quot;&gt;\
    &lt;InstanceID val=&quot;0&quot;&gt;\
    &lt;TransportState val=&quot;STOPPED&quot;/&gt;\
    &lt;/InstanceID&gt;\
    &lt;/Event&gt;";

const NOTIFY_BODY: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
    <e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\">\n  \
    <e:property>\n    <LastChange>{last_change}</LastChange>\n  \
    </e:property>\n</e:propertyset>";

/// How long a DLNA event subscription lives without renewal.
const SUBSCRIPTION_TTL: u64 = 1800;

pub struct Dlna {
    pub uuid: String,
    pub name: String,
    pub serial: String,
    pub url_base: String,
    pub on_url: Arc<dyn Fn(String) + Send + Sync>,
    /// Called when the controller sends a Stop action.
    pub on_stop: Arc<dyn Fn() + Send + Sync>,
    /// (SID, callback URL, expiry time in unix seconds).
    subscribers: Mutex<Vec<(String, String, u64)>>,
    captured: AtomicBool,
}

impl Dlna {
    pub fn new(
        uuid: String,
        name: String,
        serial: String,
        url_base: String,
        on_url: Arc<dyn Fn(String) + Send + Sync>,
        on_stop: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Dlna {
            uuid,
            name,
            serial,
            url_base,
            on_url,
            on_stop,
            subscribers: Mutex::new(Vec::new()),
            captured: AtomicBool::new(false),
        }
    }

    fn device_xml(&self) -> String {
        format!(
            r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0" xmlns:dlna="urn:schemas-upnp-org:device-1-0">
<specVersion>
<major>1</major>
<minor>0</minor>
</specVersion>
<device>
<deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
<presentationURL>/</presentationURL>
<friendlyName>{name}</friendlyName>
<manufacturer>Xiaomi</manufacturer>
<manufacturerURL>http://www.xiaomi.com/</manufacturerURL>
<modelDescription>alita</modelDescription>
<modelName>hyperDLNA</modelName>
<modelNumber>33315</modelNumber>
<modelURL>https://hyperos.mi.com/continuity</modelURL>
<UDN>{uuid}</UDN>
<serialNumber>{serial}</serialNumber>
<UPC>2.40.643.0604.cn</UPC>
<castService>mgtvVideo</castService>
<dlna:X_DLNADOC xmlns:dlna="urn:schemas-upnp-org:device-1-0">DMR-1.50</dlna:X_DLNADOC>
<serviceList>
<service>
<serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
<serviceId>urn:upnp-org:serviceId:AVTransport</serviceId>
<SCPDURL>/AVTransport/scpd.xml</SCPDURL>
<controlURL>/AVTransport/control</controlURL>
<eventSubURL>/AVTransport/event</eventSubURL>
</service>
<service>
<serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
<serviceId>urn:upnp-org:serviceId:RenderingControl</serviceId>
<SCPDURL>/RenderingControl/scpd.xml</SCPDURL>
<controlURL>/RenderingControl/control</controlURL>
<eventSubURL>/RenderingControl/event</eventSubURL>
</service>
<service>
<serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType>
<serviceId>urn:upnp-org:serviceId:ConnectionManager</serviceId>
<SCPDURL>/ConnectionManager/scpd.xml</SCPDURL>
<controlURL>/ConnectionManager/control</controlURL>
<eventSubURL>/ConnectionManager/event</eventSubURL>
</service>
</serviceList>
</device>
<URLBase>{url_base}</URLBase>
</root>
"#,
            name = self.name,
            uuid = self.uuid,
            serial = self.serial,
            url_base = self.url_base,
        )
    }
}

pub fn handle(dlna: &Arc<Dlna>, request: &Request) -> Response {
    match request.method.as_str() {
        "GET" => match request.path.as_str() {
            "/device.xml" | "/description.xml" => Response::xml(dlna.device_xml()),
            "/AVTransport/scpd.xml" => Response::xml(AVTRANSPORT_SCPD),
            "/RenderingControl/scpd.xml" => Response::xml(RENDERING_SCPD),
            "/ConnectionManager/scpd.xml" => Response::xml(CONNMGR_SCPD),
            _ => Response::new(404, "text/plain", b"Not Found".to_vec()),
        },
        "POST" => soap(dlna, request),
        "SUBSCRIBE" => subscribe(dlna, request),
        "UNSUBSCRIBE" => unsubscribe(dlna, request),
        _ => Response::new(405, "text/plain", b"Method Not Allowed".to_vec()),
    }
}

fn soap(dlna: &Arc<Dlna>, request: &Request) -> Response {
    let action = request.header("SOAPAction").unwrap_or("").to_string();
    let body = request.body_str();
    let short = action.rsplit('#').next().unwrap_or("").trim_matches('"');
    if !short.is_empty() {
        println!("[dlna] {short}");
    }

    if action.contains("SetAVTransportURI") {
        if let Some(url) = extract_current_uri(&body) {
            dlna.captured.store(true, Ordering::Relaxed);
            (dlna.on_url)(url);
            // Tell the controller the playback stopped, but late enough that
            // it still considers the call successful.
            let dlna = Arc::clone(dlna);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                dlna.notify_stopped();
            });
        }
        return Response::xml(soap_response("SetAVTransportURI", "AVTransport", ""));
    }

    if action.contains("GetTransportInfo") {
        let state = if dlna.captured.load(Ordering::Relaxed) {
            "STOPPED"
        } else {
            "PLAYING"
        };
        return Response::xml(soap_response(
            "GetTransportInfo",
            "AVTransport",
            &format!(
                "<CurrentTransportState>{state}</CurrentTransportState>\
                 <CurrentTransportStatus>OK</CurrentTransportStatus>\
                 <CurrentSpeed>1</CurrentSpeed>"
            ),
        ));
    }

    if action.contains("GetPositionInfo") {
        return Response::xml(soap_response(
            "GetPositionInfo",
            "AVTransport",
            "<Track>1</Track><TrackDuration>00:00:00</TrackDuration>\
             <TrackMetaData/><TrackURI/>\
             <RelTime>00:00:00</RelTime><AbsTime>00:00:00</AbsTime>\
             <RelCount>0</RelCount><AbsCount>0</AbsCount>",
        ));
    }

    if action.contains("GetVolume") {
        return Response::xml(soap_response(
            "GetVolume",
            "RenderingControl",
            "<CurrentVolume>50</CurrentVolume>",
        ));
    }

    if action.contains("GetProtocolInfo") {
        return Response::xml(soap_response(
            "GetProtocolInfo",
            "ConnectionManager",
            "<Source/><Sink>http-get:*:video/mp4:*,\
             http-get:*:video/x-matroska:*,\
             http-get:*:video/x-msvideo:*,\
             http-get:*:video/x-flv:*,\
             http-get:*:video/x-ms-wmv:*,\
             http-get:*:video/mpeg:*,\
             http-get:*:video/webm:*,\
             http-get:*:video/3gpp:*,\
             http-get:*:video/quicktime:*,\
             http-get:*:video/m3u8:*,\
             http-get:*:application/vnd.apple.mpegurl:*,\
             http-get:*:application/x-mpegURL:*,\
             http-get:*:audio/mpeg:*,\
             http-get:*:audio/mp4:*,\
             http-get:*:audio/x-ms-wma:*,\
             http-get:*:audio/flac:*,\
             http-get:*:audio/ogg:*,\
             http-get:*:audio/wav:*</Sink>",
        ));
    }

    // The controller stopped the playback: end the recording instead of
    // letting ffmpeg read the stream forever.
    if action.contains("Stop") {
        (dlna.on_stop)();
        return Response::xml(soap_response("Stop", "AVTransport", ""));
    }

    let name = ["Play", "Pause"]
        .iter()
        .find(|n| action.contains(**n))
        .copied()
        .unwrap_or("Unknown");
    let service = if request.path.contains("AVTransport") {
        "AVTransport"
    } else if request.path.contains("Rendering") {
        "RenderingControl"
    } else {
        "ConnectionManager"
    };
    Response::xml(soap_response(name, service, ""))
}

fn subscribe(dlna: &Arc<Dlna>, request: &Request) -> Response {
    let sid = format!("uuid:{}", uuid4());
    let callback = request.header("CALLBACK").unwrap_or("").to_string();

    // "CALLBACK: <http://ip:port/path>"
    if let Some(start) = callback.find('<') {
        if let Some(end) = callback[start + 1..].find('>') {
            let url = callback[start + 1..start + 1 + end].to_string();
            if request.path.contains("AVTransport") {
                let now = now_secs();
                let mut subs = dlna.subscribers.lock().unwrap();
                // Drop subscriptions the client never renewed or unsubscribed.
                subs.retain(|(_, _, expires)| *expires > now);
                subs.push((sid.clone(), url.clone(), now + SUBSCRIPTION_TTL));
                let sid = sid.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(200));
                    send_notify(&url, &sid);
                });
            }
        }
    }

    Response::new(200, "text/plain", Vec::new())
        .with_header("SID", &sid)
        .with_header("TIMEOUT", "Second-1800")
}

fn unsubscribe(dlna: &Arc<Dlna>, request: &Request) -> Response {
    let sid = request.header("SID").unwrap_or("").to_string();
    let mut subs = dlna.subscribers.lock().unwrap();
    subs.retain(|(s, _, _)| *s != sid);
    Response::new(200, "text/plain", Vec::new())
}

impl Dlna {
    fn notify_stopped(&self) {
        let now = now_secs();
        let targets: Vec<(String, String)> = {
            let mut subs = self.subscribers.lock().unwrap();
            subs.retain(|(_, _, expires)| *expires > now);
            subs.iter()
                .map(|(sid, url, _)| (sid.clone(), url.clone()))
                .collect()
        };
        for (sid, url) in targets {
            let sid = sid.clone();
            std::thread::spawn(move || send_notify(&url, &sid));
        }
    }
}

/// Push a `LastChange` event to the controller.
fn send_notify(callback: &str, sid: &str) {
    let rest = match callback.strip_prefix("http://") {
        Some(rest) => rest,
        None => return,
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let mut stream = match TcpStream::connect(authority) {
        Ok(s) => s,
        Err(_) => return,
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let body = NOTIFY_BODY.replace("{last_change}", LAST_CHANGE_STOPPED);
    let request = format!(
        "NOTIFY {path} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         Content-Type: text/xml; charset=\"utf-8\"\r\n\
         NT: upnp:event\r\n\
         NTS: upnp:propchange\r\n\
         SID: {sid}\r\n\
         SEQ: 0\r\n\
         Content-Length: {}\r\n\
         \r\n{body}",
        body.len()
    );
    if stream.write_all(request.as_bytes()).is_ok() {
        let mut sink = [0u8; 256];
        let _ = stream.read(&mut sink);
    }
}

/// `<CurrentURI>http://...</CurrentURI>` out of the SOAP body.
fn extract_current_uri(body: &str) -> Option<String> {
    let start = body.find("<CurrentURI")?;
    let open = body[start..].find('>')? + start + 1;
    let close = body[open..].find("</CurrentURI>")? + open;
    let url = html_unescape(body[open..close].trim());
    if url.is_empty() {
        None
    } else {
        Some(url)
    }
}

fn soap_response(action: &str, service: &str, body: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"
  s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:{action}Response xmlns:u="urn:schemas-upnp-org:service:{service}:1">{body}</u:{action}Response>
  </s:Body>
</s:Envelope>"#
    )
}

const AVTRANSPORT_SCPD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-control-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <actionList>
    <action><name>SetAVTransportURI</name><argumentList>
      <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
      <argument><name>CurrentURI</name><direction>in</direction><relatedStateVariable>AVTransportURI</relatedStateVariable></argument>
      <argument><name>CurrentURIMetaData</name><direction>in</direction><relatedStateVariable>AVTransportURIMetaData</relatedStateVariable></argument>
    </argumentList></action>
    <action><name>Play</name><argumentList>
      <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
      <argument><name>Speed</name><direction>in</direction><relatedStateVariable>TransportPlaySpeed</relatedStateVariable></argument>
    </argumentList></action>
    <action><name>Stop</name><argumentList>
      <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
    </argumentList></action>
    <action><name>Pause</name><argumentList>
      <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
    </argumentList></action>
    <action><name>GetTransportInfo</name><argumentList>
      <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
      <argument><name>CurrentTransportState</name><direction>out</direction><relatedStateVariable>TransportState</relatedStateVariable></argument>
      <argument><name>CurrentTransportStatus</name><direction>out</direction><relatedStateVariable>TransportStatus</relatedStateVariable></argument>
      <argument><name>CurrentSpeed</name><direction>out</direction><relatedStateVariable>TransportPlaySpeed</relatedStateVariable></argument>
    </argumentList></action>
    <action><name>GetPositionInfo</name><argumentList>
      <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
      <argument><name>Track</name><direction>out</direction><relatedStateVariable>CurrentTrack</relatedStateVariable></argument>
      <argument><name>TrackDuration</name><direction>out</direction><relatedStateVariable>CurrentTrackDuration</relatedStateVariable></argument>
      <argument><name>TrackMetaData</name><direction>out</direction><relatedStateVariable>CurrentTrackMetaData</relatedStateVariable></argument>
      <argument><name>TrackURI</name><direction>out</direction><relatedStateVariable>CurrentTrackURI</relatedStateVariable></argument>
      <argument><name>RelTime</name><direction>out</direction><relatedStateVariable>RelativeTimePosition</relatedStateVariable></argument>
      <argument><name>AbsTime</name><direction>out</direction><relatedStateVariable>AbsoluteTimePosition</relatedStateVariable></argument>
      <argument><name>RelCount</name><direction>out</direction><relatedStateVariable>RelativeCounterPosition</relatedStateVariable></argument>
      <argument><name>AbsCount</name><direction>out</direction><relatedStateVariable>AbsoluteCounterPosition</relatedStateVariable></argument>
    </argumentList></action>
  </actionList>
  <serviceStateTable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_InstanceID</name><dataType>ui4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>AVTransportURI</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>AVTransportURIMetaData</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="yes"><name>TransportState</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>TransportStatus</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>TransportPlaySpeed</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>CurrentTrack</name><dataType>ui4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>CurrentTrackDuration</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>CurrentTrackMetaData</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>CurrentTrackURI</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>RelativeTimePosition</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>AbsoluteTimePosition</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>RelativeCounterPosition</name><dataType>i4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>AbsoluteCounterPosition</name><dataType>i4</dataType></stateVariable>
  </serviceStateTable>
</scpd>"#;

const RENDERING_SCPD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-control-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <actionList>
    <action><name>GetVolume</name><argumentList>
      <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
      <argument><name>Channel</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Channel</relatedStateVariable></argument>
      <argument><name>CurrentVolume</name><direction>out</direction><relatedStateVariable>Volume</relatedStateVariable></argument>
    </argumentList></action>
  </actionList>
  <serviceStateTable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_InstanceID</name><dataType>ui4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_Channel</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>Volume</name><dataType>ui2</dataType></stateVariable>
  </serviceStateTable>
</scpd>"#;

const CONNMGR_SCPD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-control-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <actionList>
    <action><name>GetProtocolInfo</name><argumentList>
      <argument><name>Source</name><direction>out</direction><relatedStateVariable>SourceProtocolInfo</relatedStateVariable></argument>
      <argument><name>Sink</name><direction>out</direction><relatedStateVariable>SinkProtocolInfo</relatedStateVariable></argument>
    </argumentList></action>
    <action><name>GetCurrentConnectionIDs</name><argumentList>
      <argument><name>ConnectionIDs</name><direction>out</direction><relatedStateVariable>CurrentConnectionIDs</relatedStateVariable></argument>
    </argumentList></action>
    <action><name>GetCurrentConnectionInfo</name><argumentList>
      <argument><name>ConnectionID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_ConnectionID</relatedStateVariable></argument>
      <argument><name>RcsID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_RcsID</relatedStateVariable></argument>
      <argument><name>AVTransportID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_AVTransportID</relatedStateVariable></argument>
      <argument><name>ProtocolInfo</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ProtocolInfo</relatedStateVariable></argument>
      <argument><name>PeerConnectionManager</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionManager</relatedStateVariable></argument>
      <argument><name>PeerConnectionID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionID</relatedStateVariable></argument>
      <argument><name>Direction</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Direction</relatedStateVariable></argument>
      <argument><name>Status</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionStatus</relatedStateVariable></argument>
    </argumentList></action>
  </actionList>
  <serviceStateTable>
    <stateVariable sendEvents="no"><name>SourceProtocolInfo</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="yes"><name>SinkProtocolInfo</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="yes"><name>CurrentConnectionIDs</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionID</name><dataType>i4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_RcsID</name><dataType>i4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_AVTransportID</name><dataType>i4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_ProtocolInfo</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionManager</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionStatus</name><dataType>string</dataType>
      <allowedValueList>
        <allowedValue>OK</allowedValue>
        <allowedValue>Unknown</allowedValue>
      </allowedValueList>
    </stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_Direction</name><dataType>string</dataType>
      <allowedValueList>
        <allowedValue>Input</allowedValue>
        <allowedValue>Output</allowedValue>
      </allowedValueList>
    </stateVariable>
  </serviceStateTable>
</scpd>"#;
