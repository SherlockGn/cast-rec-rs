//! The download manager: everything the web page shows lives here, on the
//! server. The page only renders what it fetches, so a browser refresh
//! always lands on the same state instead of on an empty page.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::ffmpeg;
use crate::util::now_secs;

#[derive(Clone, Copy, PartialEq)]
pub enum Status {
    Running,
    Done,
    Failed,
    Stopped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Stopped => "stopped",
        }
    }
}

pub struct Item {
    pub id: u64,
    pub title: String,
    pub url: String,
    pub file: PathBuf,
    pub status: Status,
    pub bytes: u64,
    pub duration: Option<f64>,
    pub elapsed: f64,
    pub speed: f64,
    pub is_live: bool,
    pub error: Option<String>,
    pub started_at: u64,
    pub finished_at: Option<u64>,
}

pub struct Manager {
    pub items: Mutex<Vec<Item>>,
    /// Cancel flags of the running jobs.
    pub cancels: Mutex<HashMap<u64, Arc<AtomicBool>>>,
    pub ffmpeg: PathBuf,
    pub out_dir: PathBuf,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    next_id: Mutex<u64>,
}

impl Manager {
    pub fn new(
        ffmpeg: PathBuf,
        out_dir: PathBuf,
        referer: Option<String>,
        user_agent: Option<String>,
    ) -> Self {
        Manager {
            items: Mutex::new(Vec::new()),
            cancels: Mutex::new(HashMap::new()),
            ffmpeg,
            out_dir,
            referer,
            user_agent,
            next_id: Mutex::new(1),
        }
    }

    /// Take a captured URL and start saving it.
    pub fn start(self: &Arc<Self>, url: String) {
        let file = ffmpeg::output_name(&url, &self.out_dir);
        let title = file
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "capture".to_string());

        let id = {
            let mut next = self.next_id.lock().unwrap();
            let id = *next;
            *next += 1;
            id
        };

        self.items.lock().unwrap().push(Item {
            id,
            title,
            url: url.clone(),
            file: file.clone(),
            status: Status::Running,
            bytes: 0,
            duration: None,
            elapsed: 0.0,
            speed: 0.0,
            is_live: false,
            error: None,
            started_at: now_secs(),
            finished_at: None,
        });

        let manager = Arc::clone(self);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancels.lock().unwrap().insert(id, Arc::clone(&cancel));
        std::thread::spawn(move || manager.run(id, url, file, cancel));
    }

    fn run(self: &Arc<Self>, id: u64, url: String, file: PathBuf, cancel: Arc<AtomicBool>) {
        // A stream without a duration is a live stream.
        let duration = ffmpeg::probe_duration_with_timeout(&self.ffmpeg, &url, 8);
        {
            let mut items = self.items.lock().unwrap();
            if let Some(item) = items.iter_mut().find(|i| i.id == id) {
                item.duration = duration;
                item.is_live = duration.is_none();
            }
        }

        let mut last_bytes = 0u64;
        let mut last_time = std::time::Instant::now();
        let result = ffmpeg::run(
            &self.ffmpeg,
            &url,
            &file,
            self.referer.as_deref(),
            self.user_agent.as_deref(),
            Some(&cancel),
            |progress| {
                let now = std::time::Instant::now();
                let seconds = now.duration_since(last_time).as_secs_f64();
                let mut items = self.items.lock().unwrap();
                if let Some(item) = items.iter_mut().find(|i| i.id == id) {
                    item.bytes = progress.total_size;
                    item.elapsed = progress.out_time_us as f64 / 1_000_000.0;
                    if seconds > 0.3 {
                        let delta = progress.total_size.saturating_sub(last_bytes) as f64;
                        item.speed = delta / seconds;
                        last_bytes = progress.total_size;
                        last_time = now;
                    }
                }
            },
        );

        // The job is over: drop its in-memory record so nothing is left
        // behind. The saved file stays on disk and shows up in the file list.
        let _ = result;
        {
            let mut items = self.items.lock().unwrap();
            items.retain(|i| i.id != id);
        }
        self.cancels.lock().unwrap().remove(&id);
    }

    /// Stop a running job (a live recording, usually).
    pub fn stop(&self, id: u64) -> bool {
        let cancels = self.cancels.lock().unwrap();
        let Some(cancel) = cancels.get(&id) else {
            return false;
        };
        cancel.store(true, Ordering::Relaxed);
        let mut items = self.items.lock().unwrap();
        if let Some(item) = items.iter_mut().find(|i| i.id == id) {
            item.status = Status::Stopped;
            item.finished_at = Some(now_secs());
        }
        true
    }

    /// Stop the job that started most recently.
    ///
    /// A DLNA "Stop" action and an AirPlay "/stop" do not say which job
    /// they mean, so the newest running one is the one that gets stopped.
    pub fn stop_latest(&self) -> bool {
        let id = {
            let items = self.items.lock().unwrap();
            items
                .iter()
                .rev()
                .find(|item| item.status == Status::Running)
                .map(|item| item.id)
        };
        match id {
            Some(id) => self.stop(id),
            None => false,
        }
    }

    /// The file a job wrote, for the download endpoint.
    pub fn file_path(&self, id: u64) -> Option<PathBuf> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.file.clone())
    }

    /// Resolve a file name inside the output directory, refusing traversal.
    pub fn file_by_name(&self, name: &str) -> Option<PathBuf> {
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
            || name.starts_with('.')
        {
            return None;
        }
        let path = self.out_dir.join(name);
        if path.is_file() {
            Some(path)
        } else {
            None
        }
    }

    /// Delete every finished file in the output directory (and the cached
    /// thumbnails). Files that a running job is still writing are skipped.
    pub fn clear_files(&self) -> usize {
        let running: Vec<PathBuf> = self
            .items
            .lock()
            .unwrap()
            .iter()
            .filter(|item| item.status == Status::Running)
            .map(|item| item.file.clone())
            .collect();

        let mut deleted = 0;
        if let Ok(entries) = std::fs::read_dir(&self.out_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() || name_is_running(&path, &running) {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                if std::fs::remove_file(&path).is_ok() {
                    deleted += 1;
                }
            }
        }
        let _ = std::fs::remove_dir_all(self.out_dir.join(".thumbs"));
        deleted
    }

    /// Every finished file in the output directory, newest first. Files that
    /// a job is still writing are left out until the job ends.
    pub fn list_files(&self) -> Vec<FileEntry> {
        let running: Vec<PathBuf> = self
            .items
            .lock()
            .unwrap()
            .iter()
            .filter(|item| item.status == Status::Running)
            .map(|item| item.file.clone())
            .collect();

        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.out_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if name_is_running(&path, &running) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push(FileEntry {
                name,
                size: meta.len(),
                modified,
            });
        }
        out.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.name.cmp(&b.name)));
        out
    }

    pub fn snapshot(&self) -> Vec<ItemSnapshot> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .map(|item| ItemSnapshot {
                id: item.id,
                title: item.title.clone(),
                url: item.url.clone(),
                file_name: item
                    .file
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                status: item.status,
                bytes: item.bytes,
                duration: item.duration,
                elapsed: item.elapsed,
                speed: item.speed,
                is_live: item.is_live,
                error: item.error.clone(),
                started_at: item.started_at,
                finished_at: item.finished_at,
            })
            .collect()
    }
}

/// A file in the output directory, as shown under "Downloaded".
pub struct FileEntry {
    pub name: String,
    pub size: u64,
    pub modified: u64,
}

fn name_is_running(path: &std::path::Path, running: &[PathBuf]) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    running
        .iter()
        .any(|file| file.file_name() == Some(name))
}

/// A copy of an item, safe to hand to the web layer.
pub struct ItemSnapshot {
    pub id: u64,
    pub title: String,
    pub url: String,
    pub file_name: String,
    pub status: Status,
    pub bytes: u64,
    pub duration: Option<f64>,
    pub elapsed: f64,
    pub speed: f64,
    pub is_live: bool,
    pub error: Option<String>,
    pub started_at: u64,
    pub finished_at: Option<u64>,
}
