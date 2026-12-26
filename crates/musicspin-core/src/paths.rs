use std::path::{Path, PathBuf};

/// Portable data directory stored alongside the executable (`<exe_dir>/.usrdata`).
pub const PORTABLE_DATA_DIR_NAME: &str = ".usrdata";
/// Skins subfolder name, used for bundled stock skins (`<exe_dir>/skins`) and
/// user custom skins (`<data_dir>/skins`, i.e. `<exe_dir>/.usrdata/skins` by default).
pub const SKINS_DIR_NAME: &str = "skins";

#[derive(Debug, Clone)]
pub struct DataDirectory {
    root: PathBuf,
    exe_dir: Option<PathBuf>,
}

impl DataDirectory {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            exe_dir: None,
        }
    }

    /// Resolves the active data directory (strictly portable — never writes to OS AppData):
    /// 1. Explicit `--data-dir` override
    /// 2. `MUSICSPIN_NANO_DATA_DIR` environment variable (if non-empty)
    /// 3. Portable `<exe_dir>/.usrdata` alongside the executable
    /// 4. Fallback `.usrdata` in the current working directory if `current_exe()` is unavailable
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
        let root = if let Some(path) = override_path {
            path
        } else if let Some(raw_env) = env_dir.map(str::trim).filter(|s| !s.is_empty()) {
            PathBuf::from(raw_env)
        } else if let Some(dir) = exe_dir {
            dir.join(PORTABLE_DATA_DIR_NAME)
        } else {
            PathBuf::from(PORTABLE_DATA_DIR_NAME)
        };
        Self {
            root,
            exe_dir: exe_dir.map(Path::to_path_buf),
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

    pub fn updates_dir(&self) -> PathBuf {
        self.root.join("updates")
    }

    /// User-owned custom skins folder inside the active data directory
    /// (`<exe_dir>/.usrdata/skins` in default portable mode, or `<data_dir>/skins`
    /// when `--data-dir` / `MUSICSPIN_NANO_DATA_DIR` is used).
    pub fn user_skins_dir(&self) -> PathBuf {
        self.root.join(SKINS_DIR_NAME)
    }

    /// App-owned bundled stock skins folder next to the executable (`<exe_dir>/skins`).
    /// Falls back cleanly to `<parent_of_.usrdata>/skins` or relative `skins` when no
    /// executable directory was provided.
    pub fn bundled_skins_dir(&self) -> PathBuf {
        if let Some(exe_dir) = &self.exe_dir {
            return exe_dir.join(SKINS_DIR_NAME);
        }
        if self.root.file_name().and_then(|n| n.to_str()) == Some(PORTABLE_DATA_DIR_NAME)
            && let Some(parent) = self.root.parent()
            && !parent.as_os_str().is_empty()
        {
            return parent.join(SKINS_DIR_NAME);
        }
        PathBuf::from(SKINS_DIR_NAME)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_is_strictly_portable_and_honors_override_env_and_exe_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let exe_dir = tmp.path().join("app");
        let explicit = tmp.path().join("explicit-override");
        let env_custom = tmp.path().join("from-env");

        // 1. Explicit override wins over env and exe_dir; bundled skins still resolve next to exe
        let d1 = DataDirectory::resolve_with_inputs(
            Some(explicit.clone()),
            Some(env_custom.to_str().unwrap()),
            Some(&exe_dir),
        );
        assert_eq!(d1.root(), explicit.as_path());
        assert_eq!(d1.user_skins_dir(), explicit.join(SKINS_DIR_NAME));
        assert_eq!(d1.bundled_skins_dir(), exe_dir.join(SKINS_DIR_NAME));

        // 2. Non-empty env var wins over exe_dir; bundled skins still resolve next to exe
        let d2 = DataDirectory::resolve_with_inputs(
            None,
            Some(&format!("  {}  ", env_custom.display())),
            Some(&exe_dir),
        );
        assert_eq!(d2.root(), env_custom.as_path());
        assert_eq!(d2.user_skins_dir(), env_custom.join(SKINS_DIR_NAME));
        assert_eq!(d2.bundled_skins_dir(), exe_dir.join(SKINS_DIR_NAME));

        // 3. Whitespace-only env falls through directly to <exe_dir>/.usrdata (never OS AppData!)
        let d3 = DataDirectory::resolve_with_inputs(None, Some("   "), Some(&exe_dir));
        assert_eq!(d3.root(), exe_dir.join(PORTABLE_DATA_DIR_NAME).as_path());
        assert_eq!(
            d3.user_skins_dir(),
            exe_dir.join(PORTABLE_DATA_DIR_NAME).join(SKINS_DIR_NAME)
        );
        assert_eq!(d3.bundled_skins_dir(), exe_dir.join(SKINS_DIR_NAME));

        // 4. Plain default with no env/override uses <exe_dir>/.usrdata even before folder exists
        let d4 = DataDirectory::resolve_with_inputs(None, None, Some(&exe_dir));
        assert_eq!(d4.root(), exe_dir.join(PORTABLE_DATA_DIR_NAME).as_path());
        assert_eq!(
            d4.user_skins_dir(),
            exe_dir.join(PORTABLE_DATA_DIR_NAME).join(SKINS_DIR_NAME)
        );
        assert_eq!(d4.bundled_skins_dir(), exe_dir.join(SKINS_DIR_NAME));

        // 5. Fallback when exe_dir is unavailable is relative .usrdata and relative skins
        let d5 = DataDirectory::resolve_with_inputs(None, None, None);
        assert_eq!(d5.root(), Path::new(PORTABLE_DATA_DIR_NAME));
        assert_eq!(
            d5.user_skins_dir(),
            PathBuf::from(PORTABLE_DATA_DIR_NAME).join(SKINS_DIR_NAME)
        );
        assert_eq!(d5.bundled_skins_dir(), PathBuf::from(SKINS_DIR_NAME));

        // 6. Direct construction from <exe_dir>/.usrdata derives bundled_skins_dir from parent
        let d6 = DataDirectory::new(exe_dir.join(PORTABLE_DATA_DIR_NAME));
        assert_eq!(
            d6.user_skins_dir(),
            exe_dir.join(PORTABLE_DATA_DIR_NAME).join(SKINS_DIR_NAME)
        );
        assert_eq!(d6.bundled_skins_dir(), exe_dir.join(SKINS_DIR_NAME));
    }
}
