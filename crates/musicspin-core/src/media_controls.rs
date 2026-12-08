use std::ffi::c_void;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};

use crate::db::TrackRecord;
use crate::playback::engine::{PlaybackEngine, PlaybackStatus};
use crate::playback::PlaybackState;

/// Normalized OS media key / transport control event delivered from Windows SMTC,
/// macOS Now Playing, or Linux MPRIS.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaCommand {
    Play,
    Pause,
    Toggle,
    Stop,
    Next,
    Previous,
    SeekBy(f64),
    SetPosition(f64),
    SetVolume(f64),
    Raise,
    Quit,
}

/// Snapshot of track metadata prepared for OS media controls.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaMetadataSnapshot {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_seconds: f64,
    pub cover_url: Option<String>,
}

/// Converts a local filesystem path to a `file://` URL suitable for SMTC / MPRIS artwork.
pub fn path_to_file_url(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    let encoded = percent_encode_uri_path(&normalized);
    if encoded.starts_with('/') {
        Some(format!("file://{encoded}"))
    } else {
        Some(format!("file:///{encoded}"))
    }
}

fn percent_encode_uri_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 16);
    for b in path.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'/'
            | b':' => out.push(b as char),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "%{b:02X}");
            }
        }
    }
    out
}

/// Builds OS media metadata from a `TrackRecord` and optional cached cover path.
pub fn build_media_metadata(
    track: &TrackRecord,
    cover_path: Option<&Path>,
) -> MediaMetadataSnapshot {
    let title = if !track.title.trim().is_empty() {
        track.title.trim().to_string()
    } else {
        Path::new(&track.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown")
            .to_string()
    };
    let artist = if !track.artist.trim().is_empty() {
        track.artist.trim().to_string()
    } else {
        track.album_artist.trim().to_string()
    };
    let album = track.album.trim().to_string();
    let cover_url = cover_path.and_then(path_to_file_url);
    MediaMetadataSnapshot {
        title,
        artist,
        album,
        duration_seconds: track.duration_seconds.max(0.0),
        cover_url,
    }
}

/// Converts a raw `souvlaki::MediaControlEvent` into a `MediaCommand`.
pub fn map_souvlaki_event(event: MediaControlEvent) -> Option<MediaCommand> {
    match event {
        MediaControlEvent::Play => Some(MediaCommand::Play),
        MediaControlEvent::Pause => Some(MediaCommand::Pause),
        MediaControlEvent::Toggle => Some(MediaCommand::Toggle),
        MediaControlEvent::Stop => Some(MediaCommand::Stop),
        MediaControlEvent::Next => Some(MediaCommand::Next),
        MediaControlEvent::Previous => Some(MediaCommand::Previous),
        MediaControlEvent::Seek(SeekDirection::Forward) => Some(MediaCommand::SeekBy(10.0)),
        MediaControlEvent::Seek(SeekDirection::Backward) => Some(MediaCommand::SeekBy(-10.0)),
        MediaControlEvent::SeekBy(SeekDirection::Forward, dur) => {
            Some(MediaCommand::SeekBy(dur.as_secs_f64()))
        }
        MediaControlEvent::SeekBy(SeekDirection::Backward, dur) => {
            Some(MediaCommand::SeekBy(-dur.as_secs_f64()))
        }
        MediaControlEvent::SetPosition(MediaPosition(dur)) => {
            Some(MediaCommand::SetPosition(dur.as_secs_f64()))
        }
        MediaControlEvent::SetVolume(v) if v.is_finite() => {
            Some(MediaCommand::SetVolume(v.clamp(0.0, 1.0)))
        }
        MediaControlEvent::Raise => Some(MediaCommand::Raise),
        MediaControlEvent::Quit => Some(MediaCommand::Quit),
        _ => None,
    }
}

/// Outcome flags returned by `apply_media_command` so hosts can sync UI or quit cleanly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaCommandOutcome {
    pub playback_changed: bool,
    pub volume_changed: bool,
    pub raise_window: bool,
    pub quit: bool,
}

/// Applies an incoming OS `MediaCommand` directly to a `PlaybackEngine` and volume/mute state.
pub fn apply_media_command(
    cmd: MediaCommand,
    engine: &mut PlaybackEngine,
    volume_pct: &mut f64,
    muted: &mut bool,
) -> MediaCommandOutcome {
    let mut out = MediaCommandOutcome::default();
    match cmd {
        MediaCommand::Play => {
            if engine.play().is_ok() {
                out.playback_changed = true;
            }
        }
        MediaCommand::Pause => {
            if engine.pause().is_ok() {
                out.playback_changed = true;
            }
        }
        MediaCommand::Toggle => {
            if engine.toggle_play().is_ok() {
                out.playback_changed = true;
            }
        }
        MediaCommand::Stop => {
            engine.stop();
            out.playback_changed = true;
        }
        MediaCommand::Next => {
            if engine.next().is_ok() {
                out.playback_changed = true;
            }
        }
        MediaCommand::Previous => {
            if engine.prev().is_ok() {
                out.playback_changed = true;
            }
        }
        MediaCommand::SeekBy(delta) => {
            let st = engine.status();
            let target = (st.position_seconds + delta).clamp(0.0, st.duration_seconds.max(0.0));
            if engine.seek(target).is_ok() {
                out.playback_changed = true;
            }
        }
        MediaCommand::SetPosition(pos) => {
            let st = engine.status();
            let target = pos.clamp(0.0, st.duration_seconds.max(0.0));
            if engine.seek(target).is_ok() {
                out.playback_changed = true;
            }
        }
        MediaCommand::SetVolume(v) => {
            let clamped = v.clamp(0.0, 1.0);
            *volume_pct = clamped * 100.0;
            if *volume_pct > 0.0 {
                *muted = false;
            }
            engine.set_volume(if *muted { 0.0 } else { clamped as f32 });
            out.volume_changed = true;
        }
        MediaCommand::Raise => {
            out.raise_window = true;
        }
        MediaCommand::Quit => {
            engine.stop();
            out.playback_changed = true;
            out.quit = true;
        }
    }
    out
}

#[cfg(windows)]
struct OwnedHiddenHwnd(*mut c_void);

#[cfg(windows)]
impl OwnedHiddenHwnd {
    fn create() -> Option<Self> {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn CreateWindowExW(
                dw_ex_style: u32,
                lp_class_name: *const u16,
                lp_window_name: *const u16,
                dw_style: u32,
                x: i32,
                y: i32,
                n_width: i32,
                n_height: i32,
                h_wnd_parent: *mut c_void,
                h_menu: *mut c_void,
                h_instance: *mut c_void,
                lp_param: *mut c_void,
            ) -> *mut c_void;
        }

        // Built-in "STATIC" class needs no RegisterClassW and works cleanly for SMTC binding.
        let class_w: Vec<u16> = std::ffi::OsStr::new("STATIC")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let title_w: Vec<u16> = std::ffi::OsStr::new("MusicSpinNanoMedia")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_w.as_ptr(),
                title_w.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null_mut(),
            )
        };
        if hwnd.is_null() {
            None
        } else {
            Some(Self(hwnd))
        }
    }

    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

#[cfg(windows)]
impl Drop for OwnedHiddenHwnd {
    fn drop(&mut self) {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn DestroyWindow(h_wnd: *mut c_void) -> i32;
        }
        if !self.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

/// Live bridge to OS media controls (Windows SMTC, macOS Now Playing, Linux MPRIS).
/// Gracefully becomes a no-op if OS media controls cannot be initialized (e.g. headless CI).
pub struct OsMediaControls {
    controls: MediaControls,
    #[cfg(windows)]
    _hidden_hwnd: Option<OwnedHiddenHwnd>,
    last_meta_key: Option<(String, Option<String>)>,
    last_state: Option<PlaybackState>,
}

impl OsMediaControls {
    /// Attaches to OS media controls. On Windows, uses `hwnd` if provided or creates a lightweight
    /// hidden window automatically so both GUI and headless CLI sessions support media keys.
    pub fn attach(hwnd: Option<*mut c_void>) -> Option<(Self, mpsc::Receiver<MediaCommand>)> {
        #[cfg(windows)]
        let (effective_hwnd, hidden_hwnd) = match hwnd {
            Some(h) if !h.is_null() => (Some(h), None),
            _ => {
                let owned = OwnedHiddenHwnd::create()?;
                let ptr = owned.as_ptr();
                (Some(ptr), Some(owned))
            }
        };
        #[cfg(not(windows))]
        let effective_hwnd = hwnd;

        let config = PlatformConfig {
            dbus_name: "musicspin_nano",
            display_name: "MusicSpinNano",
            hwnd: effective_hwnd,
        };
        let mut controls = MediaControls::new(config).ok()?;
        let (tx, rx) = mpsc::channel::<MediaCommand>();
        controls
            .attach(move |event: MediaControlEvent| {
                if let Some(cmd) = map_souvlaki_event(event) {
                    let _ = tx.send(cmd);
                }
            })
            .ok()?;

        Some((
            Self {
                controls,
                #[cfg(windows)]
                _hidden_hwnd: hidden_hwnd,
                last_meta_key: None,
                last_state: None,
            },
            rx,
        ))
    }

    /// Pushes current track metadata and playback state to OS media controls when changed.
    pub fn sync_state(&mut self, status: &PlaybackStatus, cover_path: Option<&Path>) {
        let meta_key = status.current_track.as_ref().map(|t| {
            (
                format!("{}:{}:{}", t.id, t.title, t.artist),
                cover_path.map(|p| p.to_string_lossy().to_string()),
            )
        });

        if meta_key != self.last_meta_key {
            self.last_meta_key = meta_key;
            if let Some(track) = status.current_track.as_ref() {
                let snap = build_media_metadata(track, cover_path);
                let dur = if snap.duration_seconds > 0.0 {
                    Some(Duration::from_secs_f64(snap.duration_seconds))
                } else {
                    None
                };
                let _ = self.controls.set_metadata(MediaMetadata {
                    title: Some(snap.title.as_str()),
                    artist: if snap.artist.is_empty() {
                        None
                    } else {
                        Some(snap.artist.as_str())
                    },
                    album: if snap.album.is_empty() {
                        None
                    } else {
                        Some(snap.album.as_str())
                    },
                    cover_url: snap.cover_url.as_deref(),
                    duration: dur,
                });
            }
        }

        if self.last_state != Some(status.state) {
            self.last_state = Some(status.state);
            let progress = Some(MediaPosition(Duration::from_secs_f64(
                status.position_seconds.max(0.0),
            )));
            let pb = match status.state {
                PlaybackState::Playing => MediaPlayback::Playing { progress },
                PlaybackState::Paused => MediaPlayback::Paused { progress },
                PlaybackState::Stopped => MediaPlayback::Stopped,
            };
            let _ = self.controls.set_playback(pb);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::audio::output::NullAudioProvider;
    use crate::db::{album_key, path_key};

    fn write_wav(path: &Path) {
        let sample_rate: u32 = 44_100;
        let channels: u16 = 2;
        let bits: u16 = 16;
        let frames: u32 = sample_rate;
        let bps = (bits / 8) as u32;
        let data_size = frames * channels as u32 * bps;
        let mut buf = Vec::with_capacity((44 + data_size) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * channels as u32 * bps).to_le_bytes());
        buf.extend_from_slice(&(channels * (bits / 8)).to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        buf.resize((44 + data_size) as usize, 0u8);
        std::fs::write(path, buf).unwrap();
    }

    fn track(id: &str, title: &str, artist: &str, path: &Path) -> TrackRecord {
        let p = path.to_string_lossy().to_string();
        TrackRecord {
            id: id.into(),
            path: p.clone(),
            path_key: path_key(&p),
            folder_id: String::new(),
            title: title.into(),
            artist: artist.into(),
            album_artist: artist.into(),
            album: "Spaces".into(),
            album_id: album_key(artist, "Spaces"),
            track_number: None,
            disc_number: None,
            year: None,
            genre: None,
            duration_seconds: 1.0,
            format: "wav".into(),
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
        }
    }

    #[test]
    fn path_to_file_url_and_metadata_builder_handle_windows_paths_spaces_and_fallbacks() {
        let url = path_to_file_url(Path::new(r"\\?\C:\Users\My User\cover #1.jpg")).unwrap();
        assert_eq!(url, "file:///C:/Users/My%20User/cover%20%231.jpg");

        let unix = path_to_file_url(Path::new("/home/me/cover art.png")).unwrap();
        assert_eq!(unix, "file:///home/me/cover%20art.png");

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("01_Untagged.wav");
        let untagged = track("t1", "   ", "", &p);
        let meta = build_media_metadata(&untagged, None);
        assert_eq!(meta.title, "01_Untagged");
        assert_eq!(meta.artist, "");
        assert_eq!(meta.cover_url, None);

        let tagged = track("t2", "Says", "Nils Frahm", &p);
        let cover = tmp.path().join("cover.jpg");
        let meta2 = build_media_metadata(&tagged, Some(&cover));
        assert_eq!(meta2.title, "Says");
        assert_eq!(meta2.artist, "Nils Frahm");
        assert_eq!(meta2.album, "Spaces");
        assert!(meta2.cover_url.unwrap().starts_with("file:///"));
    }

    #[test]
    fn map_souvlaki_events_and_apply_media_commands_control_engine_cleanly() {
        assert_eq!(map_souvlaki_event(MediaControlEvent::Play), Some(MediaCommand::Play));
        assert_eq!(map_souvlaki_event(MediaControlEvent::Pause), Some(MediaCommand::Pause));
        assert_eq!(map_souvlaki_event(MediaControlEvent::Toggle), Some(MediaCommand::Toggle));
        assert_eq!(map_souvlaki_event(MediaControlEvent::Next), Some(MediaCommand::Next));
        assert_eq!(map_souvlaki_event(MediaControlEvent::Previous), Some(MediaCommand::Previous));
        assert_eq!(
            map_souvlaki_event(MediaControlEvent::SeekBy(
                SeekDirection::Backward,
                Duration::from_secs(5)
            )),
            Some(MediaCommand::SeekBy(-5.0))
        );
        assert_eq!(
            map_souvlaki_event(MediaControlEvent::SetPosition(MediaPosition(
                Duration::from_secs(12)
            ))),
            Some(MediaCommand::SetPosition(12.0))
        );
        assert_eq!(
            map_souvlaki_event(MediaControlEvent::SetVolume(1.5)),
            Some(MediaCommand::SetVolume(1.0))
        );
        assert_eq!(map_souvlaki_event(MediaControlEvent::SetVolume(f64::NAN)), None);

        let tmp = tempfile::tempdir().unwrap();
        let w1 = tmp.path().join("a.wav");
        let w2 = tmp.path().join("b.wav");
        write_wav(&w1);
        write_wav(&w2);

        let mut engine = PlaybackEngine::new(Arc::new(NullAudioProvider));
        engine
            .load_queue(
                vec![
                    track("t1", "A", "Art", &w1),
                    track("t2", "B", "Art", &w2),
                ],
                0,
                true,
            )
            .unwrap();
        let mut vol_pct = 100.0;
        let mut muted = false;

        let o = apply_media_command(MediaCommand::Pause, &mut engine, &mut vol_pct, &mut muted);
        assert!(o.playback_changed);
        assert_eq!(engine.status().state, PlaybackState::Paused);

        let o = apply_media_command(MediaCommand::Toggle, &mut engine, &mut vol_pct, &mut muted);
        assert!(o.playback_changed);
        assert_eq!(engine.status().state, PlaybackState::Playing);

        let o = apply_media_command(MediaCommand::Next, &mut engine, &mut vol_pct, &mut muted);
        assert!(o.playback_changed);
        assert_eq!(engine.status().current_index, Some(1));

        let o = apply_media_command(MediaCommand::Previous, &mut engine, &mut vol_pct, &mut muted);
        assert!(o.playback_changed);
        assert_eq!(engine.status().current_index, Some(0));

        let o = apply_media_command(
            MediaCommand::SetVolume(0.45),
            &mut engine,
            &mut vol_pct,
            &mut muted,
        );
        assert!(o.volume_changed);
        assert!((vol_pct - 45.0).abs() < 1e-6);
        assert!(!muted);

        let o = apply_media_command(MediaCommand::Raise, &mut engine, &mut vol_pct, &mut muted);
        assert!(o.raise_window);

        let o = apply_media_command(MediaCommand::Quit, &mut engine, &mut vol_pct, &mut muted);
        assert!(o.quit);
        assert_eq!(engine.status().state, PlaybackState::Stopped);
    }
}
