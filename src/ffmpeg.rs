//! Finding ffmpeg, and running it over a captured URL while reporting
//! progress back into the shared store.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use crate::util::percent_decode;

/// Locate the ffmpeg binary: explicit path, environment, PATH, then the
/// usual install locations.
pub fn find_ffmpeg(explicit: Option<&str>) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(path) = explicit {
        candidates.push(PathBuf::from(path));
    }
    for var in ["CASTREC_FFMPEG", "FFMPEG_PATH"] {
        if let Ok(value) = std::env::var(var) {
            if !value.is_empty() {
                candidates.push(PathBuf::from(value));
            }
        }
    }

    if let Ok(path) = std::env::var("PATH") {
        let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        for dir in path.split(';') {
            if !dir.is_empty() {
                candidates.push(Path::new(dir).join(exe));
            }
        }
    }

    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    if !home.is_empty() {
        let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        // A directory called ffmpeg* next to the user's documents, which is
        // where a manual Windows install usually ends up.
        let documents = Path::new(&home).join("Documents");
        if let Ok(entries) = std::fs::read_dir(&documents) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.to_lowercase().starts_with("ffmpeg") {
                    candidates.push(entry.path().join("bin").join(exe));
                }
            }
        }
        candidates.push(Path::new(&home).join("ffmpeg").join("bin").join(exe));
        candidates.push(
            Path::new(&home)
                .join("scoop")
                .join("apps")
                .join("ffmpeg")
                .join("current")
                .join("bin")
                .join(exe),
        );
        candidates.push(Path::new(&home).join(".local").join("bin").join(exe));
        candidates.push(
            Path::new(&home)
                .join("AppData")
                .join("Local")
                .join("Microsoft")
                .join("WinGet")
                .join("Links")
                .join(exe),
        );
    }

    for dir in [
        "C:/ffmpeg/bin",
        "C:/Program Files/ffmpeg/bin",
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
    ] {
        let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        candidates.push(Path::new(dir).join(exe));
    }

    candidates.into_iter().find(|p| p.is_file())
}

/// ffprobe lives next to ffmpeg.
fn find_ffprobe(ffmpeg: &Path) -> Option<PathBuf> {
    let exe = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };
    if let Some(dir) = ffmpeg.parent() {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Duration via ffprobe, with a hard timeout so a live stream cannot stall
/// the capture path.
pub fn probe_duration_with_timeout(ffmpeg: &Path, url: &str, seconds: u64) -> Option<f64> {
    let ffprobe = find_ffprobe(ffmpeg)?;
    let (tx, rx) = std::sync::mpsc::channel();
    let url = url.to_string();
    std::thread::spawn(move || {
        let output = Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(&url)
            .output();
        let duration = output
            .ok()
            .and_then(|out| String::from_utf8_lossy(&out.stdout).trim().parse::<f64>().ok())
            .filter(|d| *d > 0.0);
        let _ = tx.send(duration);
    });
    rx.recv_timeout(std::time::Duration::from_secs(seconds)).ok().flatten()
}

#[derive(Clone, Copy)]
pub struct Progress {
    pub out_time_us: u64,
    pub total_size: u64,
}

/// Run ffmpeg over `url`, calling `on_progress` for every progress line.
///
/// `cancel` is polled every 200 ms; setting it kills ffmpeg, which is how a
/// live recording is stopped from the web page.
pub fn run(
    ffmpeg: &Path,
    url: &str,
    out: &Path,
    referer: Option<&str>,
    user_agent: Option<&str>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut on_progress: impl FnMut(Progress),
) -> Result<(), String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("warning")
        .arg("-progress")
        .arg("pipe:1")
        .arg("-nostats");
    if let Some(referer) = referer {
        cmd.arg("-headers").arg(format!("Referer: {referer}\r\n"));
    }
    if let Some(user_agent) = user_agent {
        cmd.arg("-user_agent").arg(user_agent);
    }
    cmd.arg("-i")
        .arg(url)
        .arg("-c")
        .arg("copy")
        .arg("-y")
        .arg(out)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("ffmpeg: {e}"))?;
    let mut stdin = child.stdin.take();

    // Keep stderr around so a failure can be explained in the web UI.
    let stderr = child.stderr.take();
    let stderr_log = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = stderr {
        let log = Arc::clone(&stderr_log);
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            let reader = BufReader::new(stderr);
            let mut tail: Vec<String> = Vec::new();
            for line in reader.lines().map_while(Result::ok) {
                tail.push(line);
                if tail.len() > 20 {
                    tail.remove(0);
                }
            }
            *log.lock().unwrap() = tail.join("\n");
        });
    }

    // Read ffmpeg's progress stream on its own thread, so the main thread
    // stays free to react to a stop request.
    let (tx, rx) = std::sync::mpsc::channel::<Progress>();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            let reader = BufReader::new(stdout);
            let mut progress = Progress {
                out_time_us: 0,
                total_size: 0,
            };
            for line in reader.lines().map_while(Result::ok) {
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                match key {
                    "out_time_us" => progress.out_time_us = value.parse().unwrap_or(0),
                    "total_size" => progress.total_size = value.parse().unwrap_or(0),
                    _ => continue,
                }
                if tx.send(progress).is_err() {
                    break;
                }
            }
        });
    }

    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(progress) => on_progress(progress),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if let Some(cancel) = cancel {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                // Ask ffmpeg to quit instead of killing it: it finishes the
                // file (writes the mp4 index) before exiting. Kill only if
                // it does not honour the quit within five seconds.
                if let Some(pipe) = stdin.as_mut() {
                    use std::io::Write;
                    let _ = pipe.write_all(b"q\n");
                    let _ = pipe.flush();
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        _ => {
                            if std::time::Instant::now() >= deadline {
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(100));
                        }
                    }
                }
                return Err("stopped".to_string());
            }
        }
    }

    let status = child.wait().map_err(|e| format!("ffmpeg: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        let log = stderr_log.lock().unwrap().clone();
        Err(if log.is_empty() {
            format!("ffmpeg exited with {status}")
        } else {
            log
        })
    }
}

/// Derive the output file name from the captured URL.
pub fn output_name(url: &str, out_dir: &Path) -> PathBuf {
    let without_query = url.split('?').next().unwrap_or(url);
    let base = without_query.rsplit('/').next().unwrap_or("");
    let base = percent_decode(base);

    let stem = match base.rsplit_once('.') {
        Some((stem, ext)) if !ext.is_empty() && ext.len() <= 5 && ext.is_ascii() => stem.to_string(),
        _ => base.clone(),
    };

    // Everything is saved as mp4, whatever the source container is (the
    // live streams arrive as .flv or .ts, for instance).
    let ext = "mp4";

    let mut stem: String = stem
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .collect();
    if stem.trim_matches(['.', '_']).is_empty() {
        stem = "capture".to_string();
    }
    stem.truncate(80);

    let _ = std::fs::create_dir_all(out_dir);
    let mut target = out_dir.join(format!("{stem}.{ext}"));
    let mut n = 1;
    while target.exists() {
        target = out_dir.join(format!("{stem}.{n}.{ext}"));
        n += 1;
    }
    target
}
