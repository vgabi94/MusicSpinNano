use std::path::{Path, PathBuf};

use directories::ProjectDirs;

#[derive(Debug, Clone)]
pub struct DataDirectory {
    root: PathBuf,
}

impl DataDirectory {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn resolve(override_path: Option<PathBuf>) -> Self {
        if let Some(path) = override_path {
            return Self::new(path);
        }
        if let Ok(env_path) = std::env::var("MUSICSPIN_NANO_DATA_DIR") {
            let trimmed = env_path.trim();
            if !trimmed.is_empty() {
                return Self::new(PathBuf::from(trimmed));
            }
        }
        if let Some(dirs) = ProjectDirs::from("com", "MusicSpin", "MusicSpinNano") {
            return Self::new(dirs.data_local_dir().to_path_buf());
        }
        Self::new(PathBuf::from(".musicspin-nano"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn ensure_exists(&self) -> crate::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        Ok(())
    }

    pub fn library_db(&self) -> PathBuf {
        self.root.join("library.db")
    }

    pub fn settings_file(&self) -> PathBuf {
        self.root.join("settings.json")
    }

    pub fn stations_file(&self) -> PathBuf {
        self.root.join("stations.json")
    }

    pub fn covers_dir(&self) -> PathBuf {
        self.root.join("covers")
    }

    pub fn ipc_file(&self) -> PathBuf {
        self.root.join("ipc.json")
    }

    pub fn tray_lock_file(&self) -> PathBuf {
        self.root.join("tray.lock")
    }

    pub fn queue_file(&self) -> PathBuf {
        self.root.join("queue.json")
    }
}
