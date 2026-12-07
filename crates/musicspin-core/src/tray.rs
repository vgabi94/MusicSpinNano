use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::playback::engine::PlaybackStatus;
use crate::playback::PlaybackState;

pub const APP_TRAY_NAME: &str = "MusicSpinNano";
pub const TRAY_ARG: &str = "--tray";
pub const APP_ENV_VAR: &str = "MUSICSPIN_NANO_APP";
pub const NO_TRAY_ENV_VAR: &str = "MUSICSPIN_NO_TRAY";

/// Formats the MusicSpin-parity tray tooltip:
/// `"MusicSpinNano"`, `"MusicSpinNano: Title – Artist"`, or `"MusicSpinNano: Title – Artist (paused)"`.
pub fn format_tray_tooltip(status: &PlaybackStatus) -> String {
    if status.state == PlaybackState::Stopped {
        return APP_TRAY_NAME.to_string();
    }
    let Some(track) = status.current_track.as_ref() else {
        return APP_TRAY_NAME.to_string();
    };
    let title = if !track.title.trim().is_empty() {
        track.title.trim().to_string()
    } else {
        Path::new(&track.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown")
            .to_string()
    };
    let artist = track.artist.trim();
    let base = if artist.is_empty() {
        format!("{APP_TRAY_NAME}: {title}")
    } else {
        format!("{APP_TRAY_NAME}: {title} – {artist}")
    };
    if status.state == PlaybackState::Paused {
        format!("{base} (paused)")
    } else {
        base
    }
}

pub fn tray_play_pause_label(state: PlaybackState) -> &'static str {
    if state == PlaybackState::Playing {
        "Pause"
    } else {
        "Play"
    }
}

/// Returns true if `MUSICSPIN_NO_TRAY` is set to a truthy value (anything other than empty, `"0"`, or `"false"`).
pub fn is_no_tray_env<F>(get_env: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    match get_env(NO_TRAY_ENV_VAR) {
        Some(v) => {
            let trimmed = v.trim();
            !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
        }
        None => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrayOutcome {
    Started,
    DisabledBySetting,
    DisabledByFlag,
    NoDesktopSession,
    AppNotFound,
    StartFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrayLaunchResult {
    pub outcome: TrayOutcome,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayPlatform {
    Windows,
    MacOs,
    Linux,
}

impl TrayPlatform {
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

/// Evaluates whether a tray icon should be launched for a background CLI player and spawns
/// `musicspin-nano --tray --data-dir <dir>` when appropriate (matching MusicSpin's `TrayLauncher`).
pub struct TrayLauncher<E, F, S> {
    get_env: E,
    platform: TrayPlatform,
    cli_dir: PathBuf,
    file_exists: F,
    spawn: S,
}

impl<E, F, S> TrayLauncher<E, F, S>
where
    E: Fn(&str) -> Option<String>,
    F: Fn(&Path) -> bool,
    S: Fn(&Path, &[String]) -> std::io::Result<u32>,
{
    pub fn new(
        get_env: E,
        platform: TrayPlatform,
        cli_dir: PathBuf,
        file_exists: F,
        spawn: S,
    ) -> Self {
        Self {
            get_env,
            platform,
            cli_dir,
            file_exists,
            spawn,
        }
    }

    pub fn has_desktop_session(&self) -> bool {
        let env_set = |k: &str| {
            (self.get_env)(k)
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false)
        };
        let over_ssh = env_set("SSH_CONNECTION") || env_set("SSH_TTY");
        match self.platform {
            TrayPlatform::Linux => env_set("DISPLAY") || env_set("WAYLAND_DISPLAY"),
            TrayPlatform::MacOs => !over_ssh,
            TrayPlatform::Windows => {
                let is_service = (self.get_env)("SESSIONNAME")
                    .map(|v| v.eq_ignore_ascii_case("Services"))
                    .unwrap_or(false);
                !over_ssh && !is_service
            }
        }
    }

    pub fn find_app(&self) -> Option<PathBuf> {
        if let Some(configured) = (self.get_env)(APP_ENV_VAR) {
            let trimmed = configured.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                return if (self.file_exists)(&p) { Some(p) } else { None };
            }
        }

        let candidates: Vec<PathBuf> = match self.platform {
            TrayPlatform::Windows => vec![self.cli_dir.join("musicspin-nano.exe")],
            TrayPlatform::MacOs => vec![
                self.cli_dir
                    .join("MusicSpinNano.app")
                    .join("Contents")
                    .join("MacOS")
                    .join("musicspin-nano"),
                self.cli_dir.join("musicspin-nano"),
            ],
            TrayPlatform::Linux => vec![self.cli_dir.join("musicspin-nano")],
        };

        candidates.into_iter().find(|p| (self.file_exists)(p))
    }

    pub fn launch(
        &self,
        data_dir: &Path,
        setting_enabled: bool,
        no_tray_flag: bool,
    ) -> TrayLaunchResult {
        if no_tray_flag || is_no_tray_env(|k| (self.get_env)(k)) {
            return TrayLaunchResult {
                outcome: TrayOutcome::DisabledByFlag,
                message: format!("tray icon off (--no-tray or {NO_TRAY_ENV_VAR})"),
                pid: None,
            };
        }
        if !setting_enabled {
            return TrayLaunchResult {
                outcome: TrayOutcome::DisabledBySetting,
                message: "tray icon off (TrayIcon is false in settings.json)".into(),
                pid: None,
            };
        }
        if !self.has_desktop_session() {
            return TrayLaunchResult {
                outcome: TrayOutcome::NoDesktopSession,
                message: "no tray icon: no desktop session (no display, or over SSH)".into(),
                pid: None,
            };
        }
        let Some(app) = self.find_app() else {
            return TrayLaunchResult {
                outcome: TrayOutcome::AppNotFound,
                message: format!(
                    "no tray icon: musicspin-nano not found next to CLI in {} (set {APP_ENV_VAR} to override)",
                    self.cli_dir.display()
                ),
                pid: None,
            };
        };

        let args = vec![
            TRAY_ARG.to_string(),
            "--data-dir".to_string(),
            data_dir.to_string_lossy().to_string(),
        ];
        match (self.spawn)(&app, &args) {
            Ok(pid) => TrayLaunchResult {
                outcome: TrayOutcome::Started,
                message: format!("tray icon started (pid {pid})"),
                pid: Some(pid),
            },
            Err(err) => TrayLaunchResult {
                outcome: TrayOutcome::StartFailed,
                message: format!("no tray icon: {} failed to start ({err})", app.display()),
                pid: None,
            },
        }
    }
}

/// Builds a Windows `CommandLineToArgvW`-compatible command line string.
#[cfg(any(windows, test))]
fn build_windows_command_line(exe: &Path, args: &[String]) -> String {
    fn append_arg(out: &mut String, arg: &str) {
        if !out.is_empty() {
            out.push(' ');
        }
        if !arg.is_empty() && !arg.chars().any(|c| c.is_whitespace() || c == '"') {
            out.push_str(arg);
            return;
        }
        out.push('"');
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            match ch {
                '\\' => backslashes += 1,
                '"' => {
                    for _ in 0..(backslashes * 2 + 1) {
                        out.push('\\');
                    }
                    out.push('"');
                    backslashes = 0;
                }
                _ => {
                    for _ in 0..backslashes {
                        out.push('\\');
                    }
                    backslashes = 0;
                    out.push(ch);
                }
            }
        }
        for _ in 0..(backslashes * 2) {
            out.push('\\');
        }
        out.push('"');
    }

    let mut line = String::new();
    append_arg(&mut line, &exe.to_string_lossy());
    for arg in args {
        append_arg(&mut line, arg);
    }
    line
}

/// Spawns a detached background process without inheriting ANY caller handles (including
/// redirected stdout/stderr pipes from AI agents, terminals, or test harnesses) so callers get
/// immediate EOF and closing the caller does not kill the background player or tray icon.
pub fn spawn_detached(exe: &Path, args: &[String], cwd: Option<&Path>) -> std::io::Result<u32> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const ERROR_ACCESS_DENIED: i32 = 5;

        #[repr(C)]
        struct StartupInfoW {
            cb: u32,
            lp_reserved: *mut u16,
            lp_desktop: *mut u16,
            lp_title: *mut u16,
            dw_x: u32,
            dw_y: u32,
            dw_x_size: u32,
            dw_y_size: u32,
            dw_x_count_chars: u32,
            dw_y_count_chars: u32,
            dw_fill_attribute: u32,
            dw_flags: u32,
            w_show_window: u16,
            cb_reserved2: u16,
            lp_reserved2: *mut u8,
            h_std_input: *mut c_void,
            h_std_output: *mut c_void,
            h_std_error: *mut c_void,
        }

        #[repr(C)]
        struct ProcessInformation {
            h_process: *mut c_void,
            h_thread: *mut c_void,
            dw_process_id: u32,
            dw_thread_id: u32,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateProcessW(
                lp_application_name: *const u16,
                lp_command_line: *mut u16,
                lp_process_attributes: *const c_void,
                lp_thread_attributes: *const c_void,
                b_inherit_handles: i32,
                dw_creation_flags: u32,
                lp_environment: *const c_void,
                lp_current_directory: *const u16,
                lp_startup_info: *const StartupInfoW,
                lp_process_information: *mut ProcessInformation,
            ) -> i32;
            fn CloseHandle(h_object: *mut c_void) -> i32;
        }

        let app_wide: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        let cmd_str = build_windows_command_line(exe, args);
        let cwd_wide: Option<Vec<u16>> =
            cwd.map(|d| d.as_os_str().encode_wide().chain(Some(0)).collect());

        let launch_with_flags = |flags: u32| -> std::io::Result<u32> {
            let mut cmd_wide: Vec<u16> = cmd_str.encode_utf16().chain(Some(0)).collect();
            let mut si: StartupInfoW = unsafe { std::mem::zeroed() };
            si.cb = std::mem::size_of::<StartupInfoW>() as u32;
            let mut pi: ProcessInformation = unsafe { std::mem::zeroed() };

            let ok = unsafe {
                CreateProcessW(
                    app_wide.as_ptr(),
                    cmd_wide.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0, // bInheritHandles = FALSE: never leak caller stdout/stderr pipes!
                    flags,
                    std::ptr::null(),
                    cwd_wide
                        .as_ref()
                        .map_or(std::ptr::null(), |v| v.as_ptr()),
                    &si,
                    &mut pi,
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            unsafe {
                let _ = CloseHandle(pi.h_thread);
                let _ = CloseHandle(pi.h_process);
            }
            Ok(pi.dw_process_id)
        };

        match launch_with_flags(
            CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB,
        ) {
            Ok(pid) => Ok(pid),
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                launch_with_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
            }
            Err(e) => Err(e),
        }
    }

    #[cfg(not(windows))]
    {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.spawn().map(|c| c.id())
    }
}

/// Launches the real `musicspin-nano --tray --data-dir <dir>` process for the current environment.
pub fn launch_tray_for_current_process(
    data_dir: &Path,
    setting_enabled: bool,
    no_tray_flag: bool,
) -> TrayLaunchResult {
    let cli_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));

    let launcher = TrayLauncher::new(
        |k| std::env::var(k).ok(),
        TrayPlatform::current(),
        cli_dir,
        |p| p.is_file(),
        |exe, args| spawn_detached(exe, args, exe.parent()),
    );
    launcher.launch(data_dir, setting_enabled, no_tray_flag)
}

/// Ensures at most one tray icon runs per data directory using an OS exclusive file lock on `tray.lock`.
pub struct TrayLock {
    _file: File,
    path: PathBuf,
}

impl TrayLock {
    pub fn try_acquire(lock_path: &Path) -> Option<Self> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .ok()?;
        file.try_lock().ok()?;
        Some(Self {
            _file: file,
            path: lock_path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TrayLock {
    fn drop(&mut self) {
        let _ = self._file.unlock();
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::db::{album_key, path_key, TrackRecord};
    use crate::playback::RepeatMode;

    fn sample_status(state: PlaybackState, title: &str, artist: &str, path: &str) -> PlaybackStatus {
        PlaybackStatus {
            state,
            current_index: Some(0),
            current_track: Some(TrackRecord {
                id: "t1".into(),
                path: path.into(),
                path_key: path_key(path),
                folder_id: String::new(),
                title: title.into(),
                artist: artist.into(),
                album_artist: artist.into(),
                album: "Album".into(),
                album_id: album_key(artist, "Album"),
                track_number: None,
                disc_number: None,
                year: None,
                genre: None,
                duration_seconds: 120.0,
                format: "flac".into(),
                sample_rate: 44_100,
                bits_per_sample: Some(16),
                bitrate_kbps: None,
                channels: 2,
                is_lossless: true,
                is_hi_res: false,
                has_embedded_cover: false,
                replaygain_track_gain: None,
                replaygain_track_peak: None,
                replaygain_album_gain: None,
                replaygain_album_peak: None,
                size_bytes: 0,
                modified_utc: 0,
            }),
            position_seconds: 0.0,
            duration_seconds: 120.0,
            volume: 1.0,
            repeat: RepeatMode::Off,
            shuffle: false,
            exclusive_requested: false,
            exclusive_active: false,
            gapless: true,
            stream_format: None,
            output_device_name: None,
            queue_count: 1,
            queue_duration_seconds: 120.0,
            notice: None,
            underruns: 0,
            skipped: Vec::new(),
            is_radio: false,
            radio_description: None,
            radio_pool_count: 0,
        }
    }

    #[test]
    fn tray_tooltip_and_play_pause_label_match_musicspin() {
        let playing = sample_status(PlaybackState::Playing, "Says", "Nils Frahm", "02 Says.flac");
        assert_eq!(format_tray_tooltip(&playing), "MusicSpinNano: Says – Nils Frahm");
        assert_eq!(tray_play_pause_label(PlaybackState::Playing), "Pause");

        let paused = sample_status(PlaybackState::Paused, "Says", "Nils Frahm", "02 Says.flac");
        assert_eq!(
            format_tray_tooltip(&paused),
            "MusicSpinNano: Says – Nils Frahm (paused)"
        );
        assert_eq!(tray_play_pause_label(PlaybackState::Paused), "Play");

        let stopped = sample_status(PlaybackState::Stopped, "Says", "Nils Frahm", "02 Says.flac");
        assert_eq!(format_tray_tooltip(&stopped), "MusicSpinNano");
        assert_eq!(tray_play_pause_label(PlaybackState::Stopped), "Play");

        // Falls back to file stem when title is blank and omits separator when artist is blank
        let untagged = sample_status(PlaybackState::Playing, "   ", "", "/music/01_Track.wav");
        assert_eq!(format_tray_tooltip(&untagged), "MusicSpinNano: 01_Track");
    }

    #[test]
    fn tray_launcher_handles_flags_settings_sessions_and_binary_discovery() {
        let data_dir = PathBuf::from("/tmp/data");
        let cli_dir = PathBuf::from("/app");
        let exe_path = cli_dir.join("musicspin-nano.exe");

        // 1. Disabled by --no-tray flag
        let env: HashMap<&str, &str> = HashMap::new();
        let launcher = TrayLauncher::new(
            |k| env.get(k).map(|v| (*v).to_string()),
            TrayPlatform::Windows,
            cli_dir.clone(),
            |p| p == exe_path,
            |_, _| Ok(4242),
        );
        let res = launcher.launch(&data_dir, true, true);
        assert_eq!(res.outcome, TrayOutcome::DisabledByFlag);

        // 2. Disabled by settings.json TrayIcon=false
        let res = launcher.launch(&data_dir, false, false);
        assert_eq!(res.outcome, TrayOutcome::DisabledBySetting);

        // 3. Disabled by MUSICSPIN_NO_TRAY=1, but NOT by "0" or "false"
        let env_no: HashMap<&str, &str> = [(NO_TRAY_ENV_VAR, "1")].into_iter().collect();
        let launcher_no = TrayLauncher::new(
            |k| env_no.get(k).map(|v| (*v).to_string()),
            TrayPlatform::Windows,
            cli_dir.clone(),
            |p| p == exe_path,
            |_, _| Ok(4242),
        );
        assert_eq!(
            launcher_no.launch(&data_dir, true, false).outcome,
            TrayOutcome::DisabledByFlag
        );
        assert!(!is_no_tray_env(|_| Some("0".into())));
        assert!(!is_no_tray_env(|_| Some("false".into())));
        assert!(is_no_tray_env(|_| Some("true".into())));

        // 4. No desktop session over SSH or Linux without DISPLAY/WAYLAND_DISPLAY
        let env_ssh: HashMap<&str, &str> = [("SSH_CONNECTION", "1 2 3 4")].into_iter().collect();
        let launcher_ssh = TrayLauncher::new(
            |k| env_ssh.get(k).map(|v| (*v).to_string()),
            TrayPlatform::Windows,
            cli_dir.clone(),
            |p| p == exe_path,
            |_, _| Ok(4242),
        );
        assert_eq!(
            launcher_ssh.launch(&data_dir, true, false).outcome,
            TrayOutcome::NoDesktopSession
        );

        let launcher_linux_headless = TrayLauncher::new(
            |_| None,
            TrayPlatform::Linux,
            cli_dir.clone(),
            |_| true,
            |_, _| Ok(4242),
        );
        assert_eq!(
            launcher_linux_headless.launch(&data_dir, true, false).outcome,
            TrayOutcome::NoDesktopSession
        );

        // 5. App not found
        let launcher_missing = TrayLauncher::new(
            |_| None,
            TrayPlatform::Windows,
            cli_dir.clone(),
            |_| false,
            |_, _| Ok(4242),
        );
        assert_eq!(
            launcher_missing.launch(&data_dir, true, false).outcome,
            TrayOutcome::AppNotFound
        );

        // 6. Happy path spawns with --tray --data-dir <dir>
        let captured = std::cell::RefCell::new(Vec::<String>::new());
        let launcher_ok = TrayLauncher::new(
            |_| None,
            TrayPlatform::Windows,
            cli_dir.clone(),
            |p| p == exe_path,
            |_, args| {
                *captured.borrow_mut() = args.to_vec();
                Ok(7777)
            },
        );
        let res = launcher_ok.launch(&data_dir, true, false);
        assert_eq!(res.outcome, TrayOutcome::Started);
        assert_eq!(res.pid, Some(7777));
        assert_eq!(
            *captured.borrow(),
            vec!["--tray".to_string(), "--data-dir".to_string(), "/tmp/data".to_string()]
        );
    }

    #[test]
    fn tray_lock_allows_only_one_holder_and_releases_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join("tray.lock");

        let lock1 = TrayLock::try_acquire(&lock_path).expect("first lock should succeed");
        assert!(lock_path.exists());
        assert!(
            TrayLock::try_acquire(&lock_path).is_none(),
            "second concurrent lock must fail"
        );
        drop(lock1);

        let lock2 = TrayLock::try_acquire(&lock_path).expect("lock should succeed after drop");
        drop(lock2);
    }

    #[test]
    fn windows_command_line_quoting_handles_spaces_quotes_and_trailing_backslashes() {
        let cmd = build_windows_command_line(
            Path::new(r"C:\Program Files\MusicSpinNano\music-spin-nano.exe"),
            &[
                "--data-dir".into(),
                r"C:\Users\My User\Data\".into(),
                r#"say "hi""#.into(),
                "plain".into(),
            ],
        );
        assert_eq!(
            cmd,
            r#""C:\Program Files\MusicSpinNano\music-spin-nano.exe" --data-dir "C:\Users\My User\Data\\" "say \"hi\"" plain"#
        );
    }
}
