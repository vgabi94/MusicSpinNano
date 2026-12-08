use std::path::{Path, PathBuf};

use directories::ProjectDirs;

/// Directory name checked alongside the executable for portable mode.
pub const PORTABLE_DATA_DIR_NAME: &str = ".usrdata";
/// Optional empty marker file checked alongside the executable to force portable `.usrdata`.
pub const PORTABLE_MARKER_FILE_NAME: &str = "portable";

#[derive(Debug, Clone)]
pub struct DataDirectory {
    root: PathBuf,
}

impl DataDirectory {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Resolves the active data directory using the standard priority order:
    /// 1. Explicit `--data-dir` override
    /// 2. `MUSICSPIN_NANO_DATA_DIR` environment variable (if non-empty)
    /// 3. Portable `<exe_dir>/.usrdata` when `<exe_dir>/.usrdata` exists as a directory
    ///    or a `<exe_dir>/portable` marker file is present
    /// 4. Platform-standard local app data directory (`ProjectDirs`)
    /// 5. Fallback `.musicspin-nano` in the current working directory
    pub fn resolve(override_path: Option<PathBuf>) -> Self {
        let env_dir = std::env::var("MUSICSPIN_NANO_DATA_DIR").ok();
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));
        Self::resolve_with_inputs(override_path, env_dir.as_deref(), exe_dir.as_deref())
    }

    /// Deterministic resolver exposed for testing and callers supplying custom env/exe context.
    pub fn resolve_with_inputs(
        override_path: Option<PathBuf>,
        env_dir: Option<&str>,
        exe_dir: Option<&Path>,
    ) -> Self {
        if let Some(path) = override_path {
            return Self::new(path);
        }
        if let Some(raw_env) = env_dir {
            let trimmed = raw_env.trim();
            if !trimmed.is_empty() {
                return Self::new(PathBuf::from(trimmed));
            }
        }
        if let Some(portable_root) = exe_dir.and_then(Self::detect_portable_root) {
            return Self::new(portable_root);
        }
        if let Some(dirs) = ProjectDirs::from("com", "MusicSpin", "MusicSpinNano") {
            return Self::new(dirs.data_local_dir().to_path_buf());
        }
        Self::new(PathBuf::from(".musicspin-nano"))
    }

    /// Returns `<exe_dir>/.usrdata` when portable mode is enabled next to the executable.
    pub fn detect_portable_root(exe_dir: &Path) -> Option<PathBuf> {
        let usrdata = exe_dir.join(PORTABLE_DATA_DIR_NAME);
        if usrdata.is_dir() || exe_dir.join(PORTABLE_MARKER_FILE_NAME).is_file() {
            Some(usrdata)
        } else {
            None
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_honors_override_env_portable_and_default_priorities() {
        let tmp = tempfile::tempdir().unwrap();
        let exe_dir = tmp.path().join("bin");
        let portable_dir = exe_dir.join(PORTABLE_DATA_DIR_NAME);
        std::fs::create_dir_all(&portable_dir).unwrap();

        let explicit = tmp.path().join("explicit-override");
        let env_custom = tmp.path().join("from-env");

        // 1. Explicit override wins over env and portable
        let d1 = DataDirectory::resolve_with_inputs(
            Some(explicit.clone()),
            Some(env_custom.to_str().unwrap()),
            Some(&exe_dir),
        );
        assert_eq!(d1.root(), explicit.as_path());

        // 2. Non-empty env var wins over portable
        let d2 = DataDirectory::resolve_with_inputs(
            None,
            Some(&format!("  {}  ", env_custom.display())),
            Some(&exe_dir),
        );
        assert_eq!(d2.root(), env_custom.as_path());

        // 3. Whitespace-only env falls through to portable .usrdata directory
        let d3 = DataDirectory::resolve_with_inputs(None, Some("   "), Some(&exe_dir));
        assert_eq!(d3.root(), portable_dir.as_path());

        // 4. `portable` marker file activates `.usrdata` even before the folder is created
        let marker_exe_dir = tmp.path().join("marker-bin");
        std::fs::create_dir_all(&marker_exe_dir).unwrap();
        std::fs::write(marker_exe_dir.join(PORTABLE_MARKER_FILE_NAME), b"").unwrap();
        let d4 = DataDirectory::resolve_with_inputs(None, None, Some(&marker_exe_dir));
        assert_eq!(
            d4.root(),
            marker_exe_dir.join(PORTABLE_DATA_DIR_NAME).as_path()
        );

        // 5. Plain exe dir (no .usrdata dir, no portable marker) falls back to OS ProjectDirs
        let plain_exe_dir = tmp.path().join("plain-bin");
        std::fs::create_dir_all(&plain_exe_dir).unwrap();
        // A regular file named `.usrdata` (not a directory) must NOT activate portable mode
        std::fs::write(plain_exe_dir.join(PORTABLE_DATA_DIR_NAME), b"not-a-dir").unwrap();
        assert!(DataDirectory::detect_portable_root(&plain_exe_dir).is_none());
        let d5 = DataDirectory::resolve_with_inputs(None, None, Some(&plain_exe_dir));
        assert_ne!(
            d5.root(),
            plain_exe_dir.join(PORTABLE_DATA_DIR_NAME).as_path()
        );
        assert!(d5.root().to_string_lossy().contains("MusicSpinNano")
            || d5.root() == Path::new(".musicspin-nano"));
    }
}
