//! Cast sources: DLNA (SSDP + UPnP) and AirPlay (mDNS + HTTP).
//!
//! Each source can be enabled and disabled at runtime from the web page.
//! Disabling stops the responder, withdraws the advertisement, and closes
//! the listener so the phone no longer sees or reaches the device.

use std::net::{Ipv4Addr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use mdns_sd::ServiceDaemon;

use crate::airplay::{self, AirPlay};
use crate::dlna::{self, Dlna};
use crate::http;
use crate::ssdp::{self, Ssdp};

pub struct Sources {
    name: String,
    uuid: String,
    ip: Ipv4Addr,
    dlna_port: u16,
    airplay_port: u16,
    device_id: String,
    on_url: Arc<dyn Fn(String) + Send + Sync>,
    on_stop: Arc<dyn Fn() + Send + Sync>,
    dlna: Mutex<Option<DlnaHandle>>,
    airplay: Mutex<Option<AirPlayHandle>>,
}

struct DlnaHandle {
    ssdp: Ssdp,
    stop: Arc<AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
}

struct AirPlayHandle {
    daemon: ServiceDaemon,
    stop: Arc<AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
}

impl Sources {
    pub fn new(
        name: String,
        uuid: String,
        ip: Ipv4Addr,
        dlna_port: u16,
        airplay_port: u16,
        device_id: String,
        on_url: Arc<dyn Fn(String) + Send + Sync>,
        on_stop: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Sources {
            name,
            uuid,
            ip,
            dlna_port,
            airplay_port,
            device_id,
            on_url,
            on_stop,
            dlna: Mutex::new(None),
            airplay: Mutex::new(None),
        }
    }

    pub fn dlna_enabled(&self) -> bool {
        self.dlna.lock().unwrap().is_some()
    }

    pub fn airplay_enabled(&self) -> bool {
        self.airplay.lock().unwrap().is_some()
    }

    pub fn enable_dlna(&self) -> Result<(), String> {
        let mut slot = self.dlna.lock().unwrap();
        if slot.is_some() {
            return Ok(());
        }
        let addr = format!("0.0.0.0:{}", self.dlna_port);
        let listener = TcpListener::bind(&addr).map_err(|e| format!("bind {addr}: {e}"))?;
        let dlna = Arc::new(Dlna::new(
            self.uuid.clone(),
            self.name.clone(),
            "20261208194807".to_string(),
            format!("http://{}:{}/", self.ip, self.dlna_port),
            Arc::clone(&self.on_url),
            Arc::clone(&self.on_stop),
        ));
        let location = format!("http://{}:{}/description.xml", self.ip, self.dlna_port);
        let ssdp = ssdp::start(self.uuid.clone(), location, self.ip, crate::util::uuid4())
            .map_err(|e| format!("ssdp: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                http::serve_listener(listener, Some(stop), move |req| dlna::handle(&dlna, req));
            })
        };
        *slot = Some(DlnaHandle {
            ssdp,
            stop,
            server: Some(server),
        });
        println!("[dlna] enabled on {}:{}", self.ip, self.dlna_port);
        Ok(())
    }

    pub fn disable_dlna(&self) {
        let mut slot = self.dlna.lock().unwrap();
        let Some(mut handle) = slot.take() else {
            return;
        };
        handle.stop.store(true, Ordering::Relaxed);
        if let Some(server) = handle.server.take() {
            let _ = server.join();
        }
        handle.ssdp.stop();
        println!("[dlna] disabled");
    }

    pub fn enable_airplay(&self) -> Result<(), String> {
        let mut slot = self.airplay.lock().unwrap();
        if slot.is_some() {
            return Ok(());
        }
        let d = &self.device_id;
        let airplay = Arc::new(AirPlay {
            name: self.name.clone(),
            device_id: format!(
                "{}:{}:{}:{}:{}:{}",
                &d[0..2],
                &d[2..4],
                &d[4..6],
                &d[6..8],
                &d[8..10],
                &d[10..12]
            ),
            on_url: Arc::clone(&self.on_url),
            on_stop: Arc::clone(&self.on_stop),
        });
        let addr = format!("0.0.0.0:{}", self.airplay_port);
        let listener = TcpListener::bind(&addr).map_err(|e| format!("bind {addr}: {e}"))?;
        let daemon = airplay::advertise(&airplay, self.ip, self.airplay_port)
            .map_err(|e| format!("mdns: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                http::serve_listener(listener, Some(stop), move |req| airplay::handle(&airplay, req));
            })
        };
        *slot = Some(AirPlayHandle {
            daemon,
            stop,
            server: Some(server),
        });
        println!("[airplay] enabled on {}:{}", self.ip, self.airplay_port);
        Ok(())
    }

    pub fn disable_airplay(&self) {
        let mut slot = self.airplay.lock().unwrap();
        let Some(mut handle) = slot.take() else {
            return;
        };
        handle.stop.store(true, Ordering::Relaxed);
        if let Some(server) = handle.server.take() {
            let _ = server.join();
        }
        let _ = handle.daemon.shutdown();
        println!("[airplay] disabled");
    }
}
