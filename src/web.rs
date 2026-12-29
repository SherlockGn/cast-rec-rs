//! The web UI: one page, one JSON endpoint, one download endpoint.
//!
//! The page polls `/api/state` and renders whatever comes back, so the
//! server stays the single source of truth -- reloading the page never
//! loses or duplicates anything.

use std::sync::Arc;

use serde_json::json;

use crate::http::{Request, Response};
use crate::manager::Manager;
use crate::sources::Sources;

const PAGE: &str = include_str!("../web/index.html");
const MANIFEST: &str = include_str!("../web/manifest.webmanifest");
const ICON_192: &[u8] = include_bytes!("../web/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../web/icon-512.png");
const ICON_MASKABLE: &[u8] = include_bytes!("../web/icon-maskable-512.png");
const APPLE_TOUCH_ICON: &[u8] = include_bytes!("../web/apple-touch-icon.png");

pub struct Web {
    pub manager: Arc<Manager>,
    pub device: String,
    pub ip: String,
    pub port: u16,
    pub sources: Arc<Sources>,
}

pub fn handle(web: &Arc<Web>, request: &Request) -> Response {
    let path = request.path.as_str();

    match (request.method.as_str(), path) {
        ("GET", "/") | ("GET", "/index.html") => Response::new(
            200,
            "text/html; charset=utf-8",
            PAGE.as_bytes().to_vec(),
        ),
        ("GET", "/manifest.webmanifest") => Response::new(
            200,
            "application/manifest+json",
            MANIFEST.as_bytes().to_vec(),
        ),
        ("GET", "/icon-192.png") => Response::new(200, "image/png", ICON_192.to_vec()),
        ("GET", "/icon-512.png") => Response::new(200, "image/png", ICON_512.to_vec()),
        ("GET", "/icon-maskable-512.png") => {
            Response::new(200, "image/png", ICON_MASKABLE.to_vec())
        }
        ("GET", "/apple-touch-icon.png") => {
            Response::new(200, "image/png", APPLE_TOUCH_ICON.to_vec())
        }
        ("GET", "/api/state") => Response::new(
            200,
            "application/json; charset=utf-8",
            state_json(web).to_string().into_bytes(),
        ),
        ("POST", p) if p.starts_with("/api/stop/") => {
            let id: u64 = p.trim_start_matches("/api/stop/").parse().unwrap_or(0);
            let stopped = web.manager.stop(id);
            Response::new(
                200,
                "application/json; charset=utf-8",
                json!({ "ok": stopped }).to_string().into_bytes(),
            )
        }
        ("POST", "/api/clear") => {
            let deleted = web.manager.clear_files();
            Response::new(
                200,
                "application/json; charset=utf-8",
                json!({ "ok": true, "deleted": deleted }).to_string().into_bytes(),
            )
        }
        ("POST", "/api/sources/dlna/enable") => source_result(web.sources.enable_dlna()),
        ("POST", "/api/sources/dlna/disable") => {
            web.sources.disable_dlna();
            json_ok()
        }
        ("POST", "/api/sources/airplay/enable") => source_result(web.sources.enable_airplay()),
        ("POST", "/api/sources/airplay/disable") => {
            web.sources.disable_airplay();
            json_ok()
        }
        ("GET", p) if p.starts_with("/thumb/") => {
            let name = crate::util::percent_decode(p.trim_start_matches("/thumb/"));
            thumbnail(web, &name)
        }
        ("GET", p) if p.starts_with("/video/") => {
            let name = crate::util::percent_decode(p.trim_start_matches("/video/"));
            video_file(web, &name, request)
        }
        ("GET", p) if p.starts_with("/download/") => {
            let rest = p.trim_start_matches("/download/");
            if let Ok(id) = rest.parse::<u64>() {
                download(web, id)
            } else {
                let name = crate::util::percent_decode(rest);
                download_file(web, &name)
            }
        }
        _ => Response::new(404, "text/plain", b"Not Found".to_vec()),
    }
}

fn json_ok() -> Response {
    Response::new(
        200,
        "application/json; charset=utf-8",
        json!({ "ok": true }).to_string().into_bytes(),
    )
}

fn source_result(result: Result<(), String>) -> Response {
    match result {
        Ok(()) => json_ok(),
        Err(error) => Response::new(
            500,
            "application/json; charset=utf-8",
            json!({ "ok": false, "error": error }).to_string().into_bytes(),
        ),
    }
}

fn state_json(web: &Arc<Web>) -> serde_json::Value {
    let items: Vec<serde_json::Value> = web
        .manager
        .snapshot()
        .into_iter()
        .map(|item| {
            json!({
                "id": item.id,
                "title": item.title,
                "url": item.url,
                "file_name": item.file_name,
                "status": item.status.as_str(),
                "bytes": item.bytes,
                "duration": item.duration,
                "elapsed": item.elapsed,
                "speed": item.speed,
                "is_live": item.is_live,
                "error": item.error,
                "started_at": item.started_at,
                "finished_at": item.finished_at,
                "download_url": format!("/download/{}", item.id),
            })
        })
        .collect();

    // The output directory is the list of finished videos: everything in it
    // shows up, including files from earlier runs.
    let files: Vec<serde_json::Value> = web
        .manager
        .list_files()
        .into_iter()
        .map(|file| {
            json!({
                "name": file.name,
                "size": file.size,
                "modified": file.modified,
                "download_url": format!(
                    "/download/{}",
                    percent_encode_path(&file.name)
                ),
                "thumb_url": format!("/thumb/{}", percent_encode_path(&file.name)),
                "video_url": format!("/video/{}", percent_encode_path(&file.name)),
            })
        })
        .collect();

    json!({
        "device": web.device,
        "ip": web.ip,
        "port": web.port,
        "items": items,
        "files": files,
        "sources": {
            "dlna": web.sources.dlna_enabled(),
            "airplay": web.sources.airplay_enabled(),
        },
    })
}

fn percent_encode_path(name: &str) -> String {
    let mut out = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn content_disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "attachment; filename=\"{}\"; filename*=UTF-8''{}",
        ascii,
        percent_encode_path(name)
    )
}

fn download_file(web: &Arc<Web>, name: &str) -> Response {
    let Some(file) = web.manager.file_by_name(name) else {
        return Response::new(404, "text/plain", b"Not Found".to_vec());
    };
    serve_file(&file)
}

fn download(web: &Arc<Web>, id: u64) -> Response {
    let Some(file) = web.manager.file_path(id) else {
        return Response::new(404, "text/plain", b"Not Found".to_vec());
    };
    serve_file(&file)
}

/// The file served inline for the in-page player, with byte-range support
/// so the browser can seek.
fn video_file(web: &Arc<Web>, name: &str, request: &Request) -> Response {
    let Some(file) = web.manager.file_by_name(name) else {
        return Response::new(404, "text/plain", b"Not Found".to_vec());
    };
    let Ok(bytes) = std::fs::read(&file) else {
        return Response::new(404, "text/plain", b"Not Found".to_vec());
    };
    let total = bytes.len();
    if total == 0 {
        return Response::new(200, "video/mp4", Vec::new())
            .with_header("Accept-Ranges", "bytes")
            .with_header("Content-Disposition", "inline");
    }

    let mut start = 0usize;
    let mut end = total - 1;
    let mut partial = false;
    if let Some(range) = request.header("Range") {
        if let Some(spec) = range.trim().strip_prefix("bytes=") {
            if let Some((a, b)) = spec.split(',').next().unwrap_or("").split_once('-') {
                let parsed = if a.is_empty() {
                    b.parse::<usize>()
                        .ok()
                        .map(|n| (total.saturating_sub(n), total - 1))
                } else {
                    match a.parse::<usize>() {
                        Ok(s) if s < total => {
                            let e = if b.is_empty() {
                                total - 1
                            } else {
                                b.parse::<usize>()
                                    .unwrap_or(total - 1)
                                    .min(total - 1)
                            };
                            Some((s, e))
                        }
                        _ => None,
                    }
                };
                if let Some((s, e)) = parsed {
                    if s <= e {
                        start = s;
                        end = e;
                        partial = true;
                    }
                }
            }
        }
    }

    if partial {
        Response::new(206, "video/mp4", bytes[start..=end].to_vec())
            .with_header("Accept-Ranges", "bytes")
            .with_header("Content-Range", &format!("bytes {start}-{end}/{total}"))
            .with_header("Content-Disposition", "inline")
    } else {
        Response::new(200, "video/mp4", bytes)
            .with_header("Accept-Ranges", "bytes")
            .with_header("Content-Disposition", "inline")
    }
}

fn serve_file(file: &std::path::Path) -> Response {
    let Ok(bytes) = std::fs::read(file) else {
        return Response::new(404, "text/plain", b"Not Found".to_vec());
    };
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "video.mp4".to_string());
    Response::new(200, "video/mp4", bytes).with_header(
        "Content-Disposition",
        &content_disposition(&name),
    )
}

/// A JPEG preview of a video, generated once with ffmpeg and cached in
/// `<out>/.thumbs/`. A file that ffmpeg cannot read (audio only, corrupt)
/// gives a 404 and the page simply hides the image.
fn thumbnail(web: &Arc<Web>, name: &str) -> Response {
    let Some(file) = web.manager.file_by_name(name) else {
        return Response::new(404, "text/plain", b"Not Found".to_vec());
    };

    let thumbs_dir = web.manager.out_dir.join(".thumbs");
    let thumb = thumbs_dir.join(format!("{name}.jpg"));

    let fresh = match (std::fs::metadata(&thumb), std::fs::metadata(&file)) {
        (Ok(t), Ok(source)) => match (t.modified().ok(), source.modified().ok()) {
            (Some(t), Some(s)) => t >= s,
            _ => false,
        },
        _ => false,
    };

    if !fresh {
        let _ = std::fs::create_dir_all(&thumbs_dir);
        let ok = generate_thumbnail(&web.manager.ffmpeg, &file, &thumb);
        if !ok {
            return Response::new(404, "text/plain", b"Not Found".to_vec());
        }
    }

    match std::fs::read(&thumb) {
        Ok(bytes) => Response::new(200, "image/jpeg", bytes),
        Err(_) => Response::new(404, "text/plain", b"Not Found".to_vec()),
    }
}

fn generate_thumbnail(ffmpeg: &std::path::Path, source: &std::path::Path, out: &std::path::Path) -> bool {
    // First try one second in (skips a black intro frame), then the very
    // first frame for very short clips.
    for seek in ["1", "0"] {
        let status = std::process::Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                seek,
                "-i",
            ])
            .arg(source)
            .args([
                "-frames:v",
                "1",
                "-update",
                "1",
                "-vf",
                "scale=320:-2",
                "-q:v",
                "5",
                "-y",
            ])
            .arg(out)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if matches!(status, Ok(s) if s.success()) {
            return true;
        }
    }
    false
}
