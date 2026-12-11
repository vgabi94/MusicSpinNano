use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

pub const DEFAULT_WATCH_DEBOUNCE: Duration = Duration::from_millis(500);

const RELEVANT_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "m4a", "aac", "ogg", "opus", "wav", "aiff", "aif", "wv", "alac", "dsf", "dff",
    "jpg", "jpeg", "png", "webp",
];

/// Debounced recursive filesystem watcher for MusicSpinNano library folders.
pub struct LibraryWatcher {
    debounce: Duration,
    dirty_since: Arc<Mutex<Option<Instant>>>,
    watcher: Option<RecommendedWatcher>,
    watched_folders: Vec<PathBuf>,
}

impl LibraryWatcher {
    pub fn new(debounce: Duration) -> Self {
        Self {
            debounce,
            dirty_since: Arc::new(Mutex::new(None)),
            watcher: None,
            watched_folders: Vec::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.watcher.is_some()
    }

    pub fn stop(&mut self) {
        self.watcher = None;
        self.watched_folders.clear();
        if let Ok(mut g) = self.dirty_since.lock() {
            *g = None;
        }
    }

    /// Enables or disables watching across `folders` (rebuilding only when folders or enabled state changed).
    pub fn sync_folders(&mut self, enabled: bool, folders: &[PathBuf]) {
        if !enabled || folders.is_empty() {
            self.stop();
            return;
        }
        if self.watcher.is_some() && self.watched_folders == folders {
            return;
        }

        self.stop();
        let canonical_roots: Vec<PathBuf> = folders
            .iter()
            .filter(|f| f.exists())
            .map(|f| std::fs::canonicalize(f).unwrap_or_else(|_| f.clone()))
            .collect();
        let roots_for_cb = Arc::new(canonical_roots);
        let dirty = Arc::clone(&self.dirty_since);
        let Ok(mut w) = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                if let Ok(ev) = res {
                    if is_relevant_event_for_roots(&ev, &roots_for_cb) {
                        if let Ok(mut g) = dirty.lock() {
                            *g = Some(Instant::now());
                        }
                    }
                }
            },
            Config::default(),
        ) else {
            return;
        };

        let mut registered = Vec::new();
        for folder in folders {
            if folder.exists() && w.watch(folder, RecursiveMode::Recursive).is_ok() {
                registered.push(folder.clone());
            }
        }
        if !registered.is_empty() {
            self.watcher = Some(w);
            self.watched_folders = registered;
        }
    }

    /// Returns `true` once after relevant filesystem changes have settled for at least `debounce`.
    pub fn take_ready_rescan(&self) -> bool {
        let Ok(mut g) = self.dirty_since.lock() else {
            return false;
        };
        if let Some(since) = *g {
            if since.elapsed() >= self.debounce {
                *g = None;
                return true;
            }
        }
        false
    }
}

pub(crate) fn is_relevant_event_for_roots(event: &Event, canonical_roots: &[PathBuf]) -> bool {
    match event.kind {
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {}
        _ => return false,
    }
    if event.paths.is_empty() {
        return false;
    }
    let is_remove = matches!(event.kind, EventKind::Remove(_));
    event.paths.iter().any(|p| {
        if !is_remove && !canonical_roots.is_empty() {
            let p_cmp = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            if canonical_roots.iter().any(|r| r == &p_cmp) {
                return false;
            }
        }
        is_relevant_path(p)
    })
}

pub(crate) fn is_relevant_path(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => RELEVANT_EXTENSIONS
            .iter()
            .any(|candidate| ext.eq_ignore_ascii_case(candidate)),
        // Directories (no extension) may be created, renamed, or deleted containing albums
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn path_filter_accepts_audio_covers_and_dirs_and_ignores_unrelated_files() {
        assert!(is_relevant_path(Path::new("/music/track.FLAC")));
        assert!(is_relevant_path(Path::new("/music/song.mp3")));
        assert!(is_relevant_path(Path::new("/music/cover.jpg")));
        assert!(is_relevant_path(Path::new("/music/NewAlbumDir")));
        assert!(!is_relevant_path(Path::new("/music/notes.txt")));
        assert!(!is_relevant_path(Path::new("/music/Thumbs.db")));
    }

    #[test]
    fn watcher_detects_new_audio_file_with_debounce_and_ignores_non_audio() {
        let tmp = tempfile::tempdir().unwrap();
        let mut watcher = LibraryWatcher::new(Duration::from_millis(60));
        watcher.sync_folders(true, &[tmp.path().to_path_buf()]);
        assert!(watcher.is_active());
        // Let OS watchers (notably macOS FSEvents) settle before asserting quiet behavior
        thread::sleep(Duration::from_millis(120));
        let _ = watcher.take_ready_rescan();

        // Non-audio file must NOT trigger a rescan
        std::fs::write(tmp.path().join("readme.txt"), b"ignore me").unwrap();
        thread::sleep(Duration::from_millis(120));
        assert!(!watcher.take_ready_rescan());

        // Audio file MUST trigger a debounced rescan once
        std::fs::write(tmp.path().join("song.flac"), b"fake audio bytes").unwrap();
        let mut triggered = false;
        for _ in 0..30 {
            if watcher.take_ready_rescan() {
                triggered = true;
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        assert!(triggered, "expected watcher to fire after audio file creation");
        // Second call immediately after consumes cleanly
        assert!(!watcher.take_ready_rescan());

        watcher.sync_folders(false, &[tmp.path().to_path_buf()]);
        assert!(!watcher.is_active());
    }

    #[test]
    fn watcher_coalesces_nested_bursts_detects_deletes_and_handles_missing_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("Artist").join("Album");
        std::fs::create_dir_all(&sub).unwrap();

        let mut watcher = LibraryWatcher::new(Duration::from_millis(80));
        // Non-existent folder safely leaves watcher inactive without panicking
        watcher.sync_folders(true, &[tmp.path().join("does-not-exist")]);
        assert!(!watcher.is_active());

        // Watching valid folder + idempotent repeat call keeps watcher active
        watcher.sync_folders(true, &[tmp.path().to_path_buf()]);
        assert!(watcher.is_active());
        watcher.sync_folders(true, &[tmp.path().to_path_buf()]);
        assert!(watcher.is_active());

        // Burst of 5 nested audio files coalesces into ONE debounced rescan
        for i in 1..=5 {
            std::fs::write(sub.join(format!("0{i}.flac")), b"audio").unwrap();
        }
        let mut fired = 0usize;
        for _ in 0..30 {
            if watcher.take_ready_rescan() {
                fired += 1;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(fired, 1);
        thread::sleep(Duration::from_millis(120));
        assert!(!watcher.take_ready_rescan());

        // Deleting an audio file triggers another debounced rescan
        std::fs::remove_file(sub.join("01.flac")).unwrap();
        let mut delete_fired = false;
        for _ in 0..30 {
            if watcher.take_ready_rescan() {
                delete_fired = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(delete_fired, "expected watcher to fire on audio file deletion");

        // Empty folder list cleanly stops watcher
        watcher.sync_folders(true, &[]);
        assert!(!watcher.is_active());
    }
}
