use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand};
use musicspin_core::audio::equalizer::{EqualizerSettings, BUILTIN_PRESETS};
use musicspin_core::audio::loudness::measure_file_loudness;
use musicspin_core::audio::normalization::NormalizationSettings;
use musicspin_core::audio::output::{AudioOutputProvider, NullAudioProvider, SystemAudioProvider};
use musicspin_core::audio::supported_formats;
use musicspin_core::covers;
use musicspin_core::db::{album_key, path_key, LibraryDb, TrackRecord};
use musicspin_core::ipc::{
    dispatch_ipc_command, parse_volume_arg, resolve_targets, EqIpcAction, IpcClient, IpcCommand,
    IpcResponse, IpcServer, LiveControlContext,
};
use musicspin_core::media_controls::{apply_media_command, OsMediaControls};
use musicspin_core::paths::DataDirectory;
use musicspin_core::playback::engine::PlaybackEngine;
use musicspin_core::playback::{PlaybackState, RepeatMode};
use musicspin_core::playlist_io::{export_playlist_file, import_playlist_file, PlaylistFormat};
use musicspin_core::queue::PersistedQueue;
use musicspin_core::radio::{RadioFilter, StationsFile, YearRange};
use musicspin_core::settings::AppSettings;
use musicspin_core::tray::{launch_tray_for_current_process, spawn_detached};
use musicspin_core::{Error, Result};
use serde::Serialize;
use serde_json::{json, Value};

mod mcp;

#[derive(Parser)]
#[command(
    name = "music-spin-nano",
    version,
    about = "Minimalist offline music player CLI (agent-friendly)"
)]
struct Cli {
    /// Emit machine-readable JSON
    #[arg(long, global = true)]
    json: bool,

    /// Override data directory (defaults to <exe_dir>/.usrdata or MUSICSPIN_NANO_DATA_DIR)
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show data paths, library summary, active settings, and live player state
    Status,
    /// List supported audio decoding formats
    Formats,
    /// List available audio output devices
    Devices,
    /// Inspect or stop the live player instance for this data directory
    Player {
        #[command(subcommand)]
        action: PlayerAction,
    },
    /// Shut down the running live player instance
    Quit,
    /// Play audio files or library track IDs (starts detached background player + tray if needed)
    Play {
        /// Audio file path(s) or library track ID(s)
        targets: Vec<String>,
        /// Shuffle the new queue
        #[arg(long)]
        shuffle: bool,
        /// 0-based start index within targets
        #[arg(long, default_value_t = 0)]
        start_index: usize,
        /// Set playback volume before starting (e.g. 0.5, 20%, -6db)
        #[arg(long, allow_hyphen_values = true)]
        volume: Option<String>,
        /// Force foreground playback inside this CLI process
        #[arg(long)]
        foreground: bool,
        /// Optional maximum foreground playback duration in seconds (implies --foreground)
        #[arg(long)]
        duration: Option<f64>,
        /// Request bit-perfect exclusive audio output
        #[arg(long)]
        exclusive: bool,
        /// Preferred output device name
        #[arg(long)]
        device: Option<String>,
        /// Use silent real-time Null output (no sound card required)
        #[arg(long)]
        null: bool,
        /// Do not launch a system tray icon if starting a background player
        #[arg(long)]
        no_tray: bool,
    },
    /// Pause playback on the running player
    Pause,
    /// Resume playback on the running player (or restore saved queue.json if idle)
    Resume {
        /// Use silent real-time Null output if starting a background player
        #[arg(long)]
        null: bool,
        /// Do not launch a system tray icon if starting a background player
        #[arg(long)]
        no_tray: bool,
    },
    /// Toggle play/pause on the running player
    Toggle,
    /// Stop playback on the running player
    Stop,
    /// Skip to the next track on the running player
    Next,
    /// Go to the previous track (or restart current track after 3s) on the running player
    Prev,
    /// Seek to an absolute or relative position (e.g. 90, 1:30, +10, -10) on the running player
    Seek {
        #[arg(allow_hyphen_values = true)]
        position: String,
    },
    /// Get or set volume (0.5, 50%, -6db, +10%, -0.1) on the running player
    Volume {
        #[arg(allow_hyphen_values = true)]
        value: Option<String>,
    },
    /// Set or toggle mute on the running player
    Mute {
        /// on, off, or toggle (default: toggle)
        mode: Option<String>,
    },
    /// Get or set repeat mode (off, one, all) on the running player
    Repeat {
        mode: Option<String>,
    },
    /// Get, set, or toggle shuffle mode (on, off, toggle) on the running player
    Shuffle {
        mode: Option<String>,
    },
    /// Get or configure ReplayGain volume levelling on the running player
    Normalize {
        /// off, track, album, or auto
        mode: Option<String>,
        /// Target loudness in LUFS (-30 to -8)
        #[arg(long, allow_hyphen_values = true)]
        target: Option<f64>,
        /// Pre-amp gain in dB (-12 to +12)
        #[arg(long, allow_hyphen_values = true)]
        preamp: Option<f64>,
    },
    /// Inspect or control the 10-band graphic equalizer on the running player
    Eq {
        #[command(subcommand)]
        action: Option<EqAction>,
    },
    /// Inspect or modify the live playback queue on the running player
    Queue {
        #[command(subcommand)]
        action: Option<QueueAction>,
    },
    /// Run a headless JSON-Lines playback server (stdin/stdout, and optionally local IPC)
    Serve {
        /// Use silent real-time Null output (no sound card required)
        #[arg(long)]
        null: bool,
        /// Request bit-perfect exclusive audio output
        #[arg(long)]
        exclusive: bool,
        /// Preferred output device name
        #[arg(long)]
        device: Option<String>,
        /// Expose local loopback IPC endpoint (<data_dir>/ipc.json) until quit
        #[arg(long)]
        ipc: bool,
        /// Do not launch a system tray icon alongside IPC serve mode
        #[arg(long)]
        no_tray: bool,
        /// Auto-exit after being stopped & idle for this many seconds (0 = disabled)
        #[arg(long, default_value_t = 1800)]
        idle_timeout: u64,
    },
    /// Run a Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio
    Mcp {
        /// Use silent real-time Null output when starting a background player
        #[arg(long)]
        null: bool,
        /// Request bit-perfect exclusive audio output when starting a background player
        #[arg(long)]
        exclusive: bool,
        /// Preferred output device name when starting a background player
        #[arg(long)]
        device: Option<String>,
        /// Do not launch a system tray icon when starting a background player
        #[arg(long)]
        no_tray: bool,
    },
    /// Manage music folders, scans, tracks, and albums
    Library {
        #[command(subcommand)]
        action: LibraryAction,
    },
    /// Manage playlists
    Playlists {
        #[command(subcommand)]
        action: PlaylistAction,
    },
    /// Manage favorite tracks
    Favorites {
        #[command(subcommand)]
        action: FavoriteAction,
    },
    /// Offline library radio filters, saved stations, and live radio control
    Radio {
        #[command(subcommand)]
        action: RadioAction,
    },
    /// Read or update MusicSpin-compatible settings.json
    Settings {
        #[command(subcommand)]
        action: SettingsAction,
    },
}

#[derive(Subcommand)]
enum PlayerAction {
    /// Check if a live player is running for this data directory (exits 0 either way)
    Status,
    /// Stop the running player
    Quit,
}

#[derive(Subcommand)]
enum EqAction {
    /// Show equalizer state and band gains
    Show,
    /// Enable the equalizer
    On,
    /// Bypass the equalizer (keeps band gains)
    Off,
    /// Set a single band gain (-12 to +12 dB); band is 1..10 or frequency (e.g. 62.5, 1k, 16k)
    Set {
        band: String,
        #[arg(allow_hyphen_values = true)]
        db: f64,
    },
    /// Set equalizer preamp (-12 to +12 dB)
    Preamp {
        #[arg(allow_hyphen_values = true)]
        db: f64,
    },
    /// Apply a built-in or user-saved equalizer preset by name
    Preset { name: String },
    /// Save the current band gains as a custom user preset
    SavePreset { name: String },
    /// Delete a custom user preset
    DeletePreset { name: String },
    /// List all built-in equalizer presets
    Presets,
    /// Reset all bands and preamp to 0 dB (Flat)
    Flat,
}

#[derive(Subcommand)]
enum QueueAction {
    /// List tracks in the live queue
    List,
    /// Append audio files or library track IDs to the live queue (starts background player if needed)
    Add {
        #[arg(required = true)]
        targets: Vec<String>,
        /// Insert immediately after the currently playing track ("Play Next")
        #[arg(long)]
        next: bool,
        /// Use silent real-time Null output if starting a background player
        #[arg(long)]
        null: bool,
        /// Do not launch a system tray icon if starting a background player
        #[arg(long)]
        no_tray: bool,
    },
    /// Remove a 1-based entry from the live queue
    Remove {
        position: usize,
    },
    /// Move a 1-based queue entry to a new 1-based position
    Move {
        from: usize,
        to: usize,
    },
    /// Stop playback and clear the live queue
    Clear,
    /// Jump to a 1-based position in the live queue
    Select {
        position: usize,
        /// Select without immediately starting playback
        #[arg(long)]
        paused: bool,
    },
}

#[derive(Subcommand)]
enum LibraryAction {
    Folders,
    Add { path: PathBuf },
    Remove { target: String },
    Scan,
    /// Measure EBU R128 loudness & peak for tracks lacking ReplayGain tags
    Analyze {
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    Issues,
    Cover {
        /// Track ID or audio file path
        target: String,
    },
    Tracks {
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    Albums,
}

#[derive(Subcommand)]
enum PlaylistAction {
    List,
    Show {
        name: String,
    },
    Create {
        name: String,
    },
    Rename {
        name: String,
        new_name: String,
    },
    Delete {
        name: String,
    },
    Add {
        name: String,
        #[arg(required = true)]
        targets: Vec<String>,
    },
    Remove {
        name: String,
        /// 1-based entry position
        position: usize,
    },
    Move {
        name: String,
        /// 1-based source position
        from: usize,
        /// 1-based target position
        to: usize,
    },
    Clear {
        name: String,
    },
    Import {
        file: PathBuf,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        replace: bool,
    },
    Export {
        name: String,
        file: PathBuf,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        relative: bool,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum FavoriteAction {
    List,
    Toggle { track_id: String },
}

#[derive(Args, Clone)]
struct RadioFilterArgs {
    #[arg(long)]
    genre: Vec<String>,
    #[arg(long)]
    artist: Vec<String>,
    #[arg(long)]
    album: Vec<String>,
    #[arg(long)]
    format: Vec<String>,
    #[arg(long)]
    years: Vec<String>,
    #[arg(long)]
    search: Vec<String>,
    #[arg(long)]
    hires: bool,
    #[arg(long)]
    favorites: bool,
    #[arg(long = "exclude-genre")]
    exclude_genre: Vec<String>,
    #[arg(long = "exclude-artist")]
    exclude_artist: Vec<String>,
    #[arg(long = "exclude-search")]
    exclude_search: Vec<String>,
}

impl RadioFilterArgs {
    fn to_filter(&self) -> Result<RadioFilter> {
        let years = if self.years.is_empty() {
            None
        } else {
            Some(
                self.years
                    .iter()
                    .map(|y| YearRange::parse(y))
                    .collect::<Result<Vec<_>>>()?,
            )
        };
        Ok(RadioFilter {
            genres: non_empty(&self.genre),
            artists: non_empty(&self.artist),
            albums: non_empty(&self.album),
            formats: non_empty(&self.format),
            years,
            searches: non_empty(&self.search),
            hi_res: self.hires,
            favorites: self.favorites,
            prefer_favorites: false,
            exclude_genres: non_empty(&self.exclude_genre),
            exclude_artists: non_empty(&self.exclude_artist),
            exclude_searches: non_empty(&self.exclude_search),
            ..Default::default()
        })
    }
}

fn non_empty(list: &[String]) -> Option<Vec<String>> {
    if list.is_empty() {
        None
    } else {
        Some(list.to_vec())
    }
}

#[derive(Subcommand)]
enum RadioAction {
    /// Preview matching offline tracks for a filter
    Pool {
        #[command(flatten)]
        filter: RadioFilterArgs,
    },
    /// List saved and recent stations from stations.json
    Stations,
    /// Save a station into stations.json
    Save {
        name: String,
        #[arg(long)]
        replace: bool,
        #[command(flatten)]
        filter: RadioFilterArgs,
    },
    /// Delete a saved station from stations.json
    Delete { name: String },
    /// Start an offline radio station on the running player (starts background player if needed)
    Start {
        #[command(flatten)]
        filter: RadioFilterArgs,
        /// Use silent real-time Null output if starting a background player
        #[arg(long)]
        null: bool,
        /// Do not launch a system tray icon if starting a background player
        #[arg(long)]
        no_tray: bool,
    },
    /// End the active radio station on the running player (keeps current track playing)
    End,
}

#[derive(Subcommand)]
enum SettingsAction {
    Show,
    Set {
        #[arg(long)]
        theme: Option<String>,
        #[arg(long)]
        speed: Option<f64>,
        #[arg(long)]
        spin_scale: Option<f64>,
        #[arg(long)]
        exclusive: Option<bool>,
        #[arg(long)]
        normalization: Option<String>,
        #[arg(long)]
        volume_db: Option<bool>,
        #[arg(long)]
        watch_library: Option<bool>,
        #[arg(long)]
        tray_icon: Option<bool>,
        #[arg(long)]
        output_device: Option<String>,
    },
}

#[derive(Serialize)]
struct StatusOutput {
    data_dir: String,
    library_db: String,
    settings_file: String,
    stations_file: String,
    ipc_file: String,
    player_running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    live: Option<Value>,
    stats: musicspin_core::db::LibraryStats,
    settings: AppSettings,
}

#[derive(Serialize)]
struct RadioPoolOutput {
    description: String,
    track_count: usize,
    tracks: Vec<TrackRecord>,
}

fn main() {
    let cli = Cli::parse();
    if let Err(err) = run(&cli) {
        if cli.json {
            let payload = json!({ "error": err.to_string() });
            eprintln!("{}", serde_json::to_string_pretty(&payload).unwrap());
        } else {
            eprintln!("error: {err}");
        }
        std::process::exit(1);
    }
}

fn ensure_background_player_running(
    dir: &DataDirectory,
    null: bool,
    exclusive: bool,
    device: Option<&str>,
    no_tray: bool,
) -> Result<bool> {
    let ipc_path = dir.ipc_file();
    if IpcClient::probe(&ipc_path).is_some() {
        return Ok(false);
    }

    let exe = std::env::current_exe().map_err(Error::Io)?;
    let mut args = vec![
        "--data-dir".to_string(),
        dir.root().to_string_lossy().to_string(),
        "serve".to_string(),
        "--ipc".to_string(),
    ];
    if null {
        args.push("--null".to_string());
    }
    if exclusive {
        args.push("--exclusive".to_string());
    }
    if let Some(dev) = device {
        args.push("--device".to_string());
        args.push(dev.to_string());
    }
    if no_tray {
        args.push("--no-tray".to_string());
    }

    spawn_detached(&exe, &args, Some(dir.root())).map_err(Error::Io)?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if IpcClient::probe(&ipc_path).is_some() {
            return Ok(true);
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err(Error::Audio(
        "background MusicSpinNano player did not become reachable within 5s".into(),
    ))
}

fn send_ipc_or_err(ipc_path: &Path, command: IpcCommand) -> Result<Value> {
    let resp = IpcClient::send(ipc_path, command)?;
    if resp.ok {
        Ok(resp.data.unwrap_or(Value::Null))
    } else {
        let msg = resp
            .error
            .unwrap_or_else(|| "live player rejected command".to_string());
        match resp.error_code.as_deref() {
            Some("invalid_argument") => Err(Error::InvalidArgument(msg)),
            Some("not_found") => Err(Error::NotFound(msg)),
            _ => Err(Error::Audio(msg)),
        }
    }
}

fn parse_toggle_arg(mode: Option<&str>) -> Result<Option<bool>> {
    match mode.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("toggle") => Ok(None),
        Some("on" | "true" | "yes" | "1") => Ok(Some(true)),
        Some("off" | "false" | "no" | "0") => Ok(Some(false)),
        Some(other) => Err(Error::InvalidArgument(format!(
            "invalid mode '{other}' (expected on, off, or toggle)"
        ))),
    }
}

fn print_live_status_text(data: &Value) {
    let pb = &data["playback"];
    let state = pb["state"].as_str().unwrap_or("unknown");
    let pos = pb["position_seconds"].as_f64().unwrap_or(0.0);
    let dur = pb["duration_seconds"].as_f64().unwrap_or(0.0);
    let vol_pct = data["volume_pct"].as_f64().unwrap_or(100.0);
    let muted = data["muted"].as_bool().unwrap_or(false);
    let repeat = pb["repeat"].as_str().unwrap_or("off");
    let shuffle = pb["shuffle"].as_bool().unwrap_or(false);

    if let Some(track) = pb["current_track"].as_object() {
        let title = track.get("title").and_then(|v| v.as_str()).unwrap_or("Unknown");
        let artist = track.get("artist").and_then(|v| v.as_str()).unwrap_or("");
        if artist.is_empty() {
            println!("[{state}] {title}  ({pos:.1}s / {dur:.1}s)");
        } else {
            println!("[{state}] {artist} — {title}  ({pos:.1}s / {dur:.1}s)");
        }
    } else {
        println!("[{state}] (no track)");
    }
    let vol_str = if muted {
        format!("{vol_pct:.0}% (muted)")
    } else {
        format!("{vol_pct:.0}%")
    };
    println!(
        "Volume: {vol_str} · Repeat: {repeat} · Shuffle: {}",
        if shuffle { "on" } else { "off" }
    );
    if pb["is_radio"].as_bool().unwrap_or(false) {
        let desc = pb["radio_description"].as_str().unwrap_or("Library radio");
        println!("Radio:  {desc}");
    }
}

fn run(cli: &Cli) -> Result<()> {
    let dir = DataDirectory::resolve(cli.data_dir.clone());
    dir.ensure_exists()?;
    let ipc_path = dir.ipc_file();

    match &cli.command {
        Command::Status => {
            let db = LibraryDb::open(&dir.library_db())?;
            let settings = AppSettings::load(&dir.settings_file())?;
            let stats = db.stats()?;
            let live = IpcClient::send(&ipc_path, IpcCommand::Status)
                .ok()
                .filter(|r| r.ok)
                .and_then(|r| r.data);
            let out = StatusOutput {
                data_dir: dir.root().display().to_string(),
                library_db: dir.library_db().display().to_string(),
                settings_file: dir.settings_file().display().to_string(),
                stations_file: dir.stations_file().display().to_string(),
                ipc_file: ipc_path.display().to_string(),
                player_running: live.is_some(),
                live,
                stats,
                settings,
            };
            if cli.json {
                print_json(&out)?;
            } else {
                println!("Data dir:  {}", out.data_dir);
                println!(
                    "Library:   {} folders · {} tracks · {} albums · {} playlists · {} favorites",
                    out.stats.folders,
                    out.stats.tracks,
                    out.stats.albums,
                    out.stats.playlists,
                    out.stats.favorites
                );
                println!(
                    "Settings:  theme={} speed={}rpm spin={} exclusive={}",
                    out.settings.theme,
                    out.settings.record_speed_rpm,
                    out.settings.spin_scale,
                    out.settings.exclusive_mode
                );
                if let Some(live_data) = &out.live {
                    print_live_status_text(live_data);
                } else {
                    println!("Player:    not running");
                }
            }
        }
        Command::Formats => {
            let fmts = supported_formats();
            if cli.json {
                print_json(&fmts)?;
            } else {
                println!("{}", fmts.join(", "));
            }
        }
        Command::Devices => {
            let devices = SystemAudioProvider.list_devices()?;
            if cli.json {
                print_json(&devices)?;
            } else if devices.is_empty() {
                println!("No output devices found.");
            } else {
                for d in devices {
                    let marker = if d.is_default { " (default)" } else { "" };
                    println!("{}{marker}", d.name);
                }
            }
        }
        Command::Player { action } => match action {
            PlayerAction::Status => {
                if let Some(ep) = IpcClient::probe(&ipc_path) {
                    let live = IpcClient::send_to_endpoint(&ep, IpcCommand::Status)
                        .ok()
                        .filter(|r| r.ok)
                        .and_then(|r| r.data);
                    let payload = json!({
                        "running": true,
                        "pid": ep.pid,
                        "port": ep.port,
                        "version": ep.version,
                        "started_at": ep.started_at,
                        "endpoint": ipc_path.display().to_string(),
                        "status": live,
                    });
                    if cli.json {
                        print_json(&payload)?;
                    } else {
                        println!(
                            "Player running (pid={}, port={}, version={})",
                            ep.pid, ep.port, ep.version
                        );
                        if let Some(s) = payload.get("status").filter(|v| !v.is_null()) {
                            print_live_status_text(s);
                        }
                    }
                } else {
                    let payload = json!({
                        "running": false,
                        "endpoint": ipc_path.display().to_string(),
                    });
                    if cli.json {
                        print_json(&payload)?;
                    } else {
                        println!("No running MusicSpinNano player for this data directory.");
                    }
                }
            }
            PlayerAction::Quit => {
                let data = send_ipc_or_err(&ipc_path, IpcCommand::Quit)?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    println!("Player shutting down.");
                }
            }
        },
        Command::Quit => {
            let data = send_ipc_or_err(&ipc_path, IpcCommand::Quit)?;
            if cli.json {
                print_json(&data)?;
            } else {
                println!("Player shutting down.");
            }
        }
        Command::Play {
            targets,
            shuffle,
            start_index,
            volume,
            foreground,
            duration,
            exclusive,
            device,
            null,
            no_tray,
        } => {
            if let Some(vol_expr) = volume {
                // Validate volume syntax before starting any player.
                parse_volume_arg(vol_expr, 100.0)?;
            }

            let force_foreground = *foreground || duration.is_some();
            if !force_foreground {
                let already_running = IpcClient::probe(&ipc_path).is_some();
                if targets.is_empty() && !already_running {
                    return Err(Error::InvalidArgument(
                        "no running player found; pass an audio file or track ID to play".into(),
                    ));
                }
                if !targets.is_empty() {
                    // Validate targets before spawning a background player so missing files fail cleanly.
                    let db = LibraryDb::open(&dir.library_db())?;
                    resolve_targets(&db, targets)?;
                }
                let _started = ensure_background_player_running(
                    &dir,
                    *null,
                    *exclusive,
                    device.as_deref(),
                    *no_tray,
                )?;
                if let Some(vol_expr) = volume {
                    send_ipc_or_err(
                        &ipc_path,
                        IpcCommand::Volume {
                            value: Some(vol_expr.clone()),
                        },
                    )?;
                }
                let data = send_ipc_or_err(
                    &ipc_path,
                    IpcCommand::Play {
                        targets: targets.clone(),
                        shuffle: *shuffle,
                        start_index: *start_index,
                    },
                )?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_live_status_text(&data);
                }
                return Ok(());
            }

            if targets.is_empty() {
                return Err(Error::InvalidArgument(
                    "pass an audio file or track ID to play in the foreground".into(),
                ));
            }
            let db = LibraryDb::open(&dir.library_db())?;
            let mut tracks = Vec::with_capacity(targets.len());
            for target in targets {
                let track = if let Some(found) = db.find_track(target)? {
                    found
                } else {
                    let p = PathBuf::from(target);
                    let path_str = p.to_string_lossy().to_string();
                    let title = p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Unknown")
                        .to_string();
                    TrackRecord {
                        id: "direct".into(),
                        path: path_str.clone(),
                        path_key: path_key(&path_str),
                        folder_id: String::new(),
                        title,
                        artist: String::new(),
                        album_artist: String::new(),
                        album: String::new(),
                        album_id: album_key("", ""),
                        track_number: None,
                        disc_number: None,
                        year: None,
                        genre: None,
                        duration_seconds: 0.0,
                        format: p
                            .extension()
                            .and_then(|e| e.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase(),
                        sample_rate: 44_100,
                        bits_per_sample: None,
                        bitrate_kbps: None,
                        channels: 2,
                        is_lossless: false,
                        is_hi_res: false,
                        has_embedded_cover: false,
                        replaygain_track_gain: None,
                        replaygain_track_peak: None,
                        replaygain_album_gain: None,
                        replaygain_album_peak: None,
                        size_bytes: 0,
                        modified_utc: 0,
                    }
                };
                tracks.push(track);
            }

            let provider: Arc<dyn AudioOutputProvider> = if *null {
                Arc::new(NullAudioProvider)
            } else {
                Arc::new(SystemAudioProvider)
            };
            let mut engine = PlaybackEngine::new(provider);
            if let Some(vol_expr) = volume {
                let pct = parse_volume_arg(vol_expr, 100.0)?;
                engine.set_volume((pct / 100.0) as f32);
            }
            engine.set_exclusive(*exclusive)?;
            engine.set_shuffle(*shuffle);
            if let Some(dev) = device {
                engine.set_device_name(Some(dev.clone()))?;
            }
            let idx = (*start_index).min(tracks.len().saturating_sub(1));
            engine.load_queue(tracks, idx, true)?;

            let started = Instant::now();
            loop {
                let st = engine.status();
                if st.state == PlaybackState::Stopped {
                    if cli.json {
                        print_json(&st)?;
                    } else {
                        println!("Finished.");
                    }
                    break;
                }
                if let Some(limit) = duration {
                    if started.elapsed().as_secs_f64() >= *limit {
                        engine.stop();
                        let final_st = engine.status();
                        if cli.json {
                            print_json(&final_st)?;
                        } else {
                            println!("Stopped after {:.2}s.", limit);
                        }
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
        Command::Pause => {
            let data = send_ipc_or_err(&ipc_path, IpcCommand::Pause)?;
            if cli.json {
                print_json(&data)?;
            } else {
                print_live_status_text(&data);
            }
        }
        Command::Resume { null, no_tray } => {
            if IpcClient::probe(&ipc_path).is_none() {
                let has_saved = PersistedQueue::load(&dir.queue_file())
                    .ok()
                    .flatten()
                    .map(|q| !q.items.is_empty())
                    .unwrap_or(false);
                if has_saved {
                    let _ = ensure_background_player_running(&dir, *null, false, None, *no_tray)?;
                }
            }
            let data = send_ipc_or_err(&ipc_path, IpcCommand::Resume)?;
            if cli.json {
                print_json(&data)?;
            } else {
                print_live_status_text(&data);
            }
        }
        Command::Toggle => {
            let data = send_ipc_or_err(&ipc_path, IpcCommand::Toggle)?;
            if cli.json {
                print_json(&data)?;
            } else {
                print_live_status_text(&data);
            }
        }
        Command::Stop => {
            let data = send_ipc_or_err(&ipc_path, IpcCommand::Stop)?;
            if cli.json {
                print_json(&data)?;
            } else {
                print_live_status_text(&data);
            }
        }
        Command::Next => {
            let data = send_ipc_or_err(&ipc_path, IpcCommand::Next)?;
            if cli.json {
                print_json(&data)?;
            } else {
                print_live_status_text(&data);
            }
        }
        Command::Prev => {
            let data = send_ipc_or_err(&ipc_path, IpcCommand::Prev)?;
            if cli.json {
                print_json(&data)?;
            } else {
                print_live_status_text(&data);
            }
        }
        Command::Seek { position } => {
            let data = send_ipc_or_err(
                &ipc_path,
                IpcCommand::Seek {
                    target: position.clone(),
                },
            )?;
            if cli.json {
                print_json(&data)?;
            } else {
                print_live_status_text(&data);
            }
        }
        Command::Volume { value } => {
            let data = send_ipc_or_err(
                &ipc_path,
                IpcCommand::Volume {
                    value: value.clone(),
                },
            )?;
            if cli.json {
                print_json(&data)?;
            } else {
                print_live_status_text(&data);
            }
        }
        Command::Mute { mode } => {
            let muted = parse_toggle_arg(mode.as_deref())?;
            let data = send_ipc_or_err(&ipc_path, IpcCommand::Mute { muted })?;
            if cli.json {
                print_json(&data)?;
            } else {
                print_live_status_text(&data);
            }
        }
        Command::Repeat { mode } => {
            let data = send_ipc_or_err(&ipc_path, IpcCommand::Repeat { mode: mode.clone() })?;
            if cli.json {
                print_json(&data)?;
            } else {
                print_live_status_text(&data);
            }
        }
        Command::Shuffle { mode } => {
            let enabled = parse_toggle_arg(mode.as_deref())?;
            let data = send_ipc_or_err(&ipc_path, IpcCommand::Shuffle { enabled })?;
            if cli.json {
                print_json(&data)?;
            } else {
                print_live_status_text(&data);
            }
        }
        Command::Normalize {
            mode,
            target,
            preamp,
        } => {
            let data = send_ipc_or_err(
                &ipc_path,
                IpcCommand::Normalize {
                    mode: mode.clone(),
                    target_lufs: *target,
                    preamp_db: *preamp,
                },
            )?;
            if cli.json {
                print_json(&data)?;
            } else {
                let norm = &data["normalization"];
                println!(
                    "Normalization: mode={} target={} LUFS preamp={:+.1} dB",
                    norm["mode"].as_str().unwrap_or("off"),
                    norm["target_lufs"].as_f64().unwrap_or(-18.0),
                    norm["preamp_db"].as_f64().unwrap_or(0.0)
                );
            }
        }
        Command::Eq { action } => match action {
            Some(EqAction::Presets) => {
                let list: Vec<Value> = BUILTIN_PRESETS
                    .iter()
                    .map(|p| json!({ "id": p.id, "label": p.label, "gains": p.gains }))
                    .collect();
                if cli.json {
                    print_json(&list)?;
                } else {
                    for p in BUILTIN_PRESETS {
                        println!("{} ({})", p.id, p.label);
                    }
                }
            }
            _ => {
                let ipc_action = match action {
                    None | Some(EqAction::Show) => EqIpcAction::Show,
                    Some(EqAction::On) => EqIpcAction::On,
                    Some(EqAction::Off) => EqIpcAction::Off,
                    Some(EqAction::Set { band, db }) => EqIpcAction::SetBand {
                        band: band.clone(),
                        db: *db,
                    },
                    Some(EqAction::Preamp { db }) => EqIpcAction::Preamp { db: *db },
                    Some(EqAction::Preset { name }) => EqIpcAction::Preset { name: name.clone() },
                    Some(EqAction::SavePreset { name }) => {
                        EqIpcAction::SavePreset { name: name.clone() }
                    }
                    Some(EqAction::DeletePreset { name }) => {
                        EqIpcAction::DeletePreset { name: name.clone() }
                    }
                    Some(EqAction::Flat) => EqIpcAction::Flat,
                    Some(EqAction::Presets) => unreachable!(),
                };
                let data = send_ipc_or_err(&ipc_path, IpcCommand::Eq { action: ipc_action })?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let enabled = data["enabled"].as_bool().unwrap_or(false);
                    let preset = data["preset_label"].as_str().unwrap_or("Custom");
                    let preamp = data["preamp_db"].as_f64().unwrap_or(0.0);
                    let headroom = data["headroom_db"].as_f64().unwrap_or(0.0);
                    println!(
                        "Equalizer: {} · preset={} · preamp={:+.1} dB · headroom=-{:.1} dB",
                        if enabled { "on" } else { "off" },
                        preset,
                        preamp,
                        headroom
                    );
                }
            }
        },
        Command::Queue { action } => match action {
            None | Some(QueueAction::List) => {
                let data = send_ipc_or_err(&ipc_path, IpcCommand::Queue)?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let items = data["items"].as_array().map(|a| a.as_slice()).unwrap_or(&[]);
                    if items.is_empty() {
                        println!("Queue is empty.");
                    } else {
                        for item in items {
                            let marker = if item["current"].as_bool().unwrap_or(false) {
                                ">"
                            } else {
                                " "
                            };
                            let pos = item["position"].as_u64().unwrap_or(0);
                            let artist = item["artist"].as_str().unwrap_or("");
                            let title = item["title"].as_str().unwrap_or("Unknown");
                            if artist.is_empty() {
                                println!("{marker} {pos}. {title}");
                            } else {
                                println!("{marker} {pos}. {artist} — {title}");
                            }
                        }
                    }
                }
            }
            Some(QueueAction::Add {
                targets,
                next,
                null,
                no_tray,
            }) => {
                let db = LibraryDb::open(&dir.library_db())?;
                resolve_targets(&db, targets)?;
                let _ = ensure_background_player_running(&dir, *null, false, None, *no_tray)?;
                let data = send_ipc_or_err(
                    &ipc_path,
                    IpcCommand::QueueAdd {
                        targets: targets.clone(),
                        play_next: *next,
                    },
                )?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_live_status_text(&data);
                }
            }
            Some(QueueAction::Remove { position }) => {
                if *position == 0 {
                    return Err(Error::InvalidArgument(
                        "queue position is 1-based (must be >= 1)".into(),
                    ));
                }
                let data = send_ipc_or_err(
                    &ipc_path,
                    IpcCommand::QueueRemove {
                        index: position - 1,
                    },
                )?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_live_status_text(&data);
                }
            }
            Some(QueueAction::Move { from, to }) => {
                if *from == 0 || *to == 0 {
                    return Err(Error::InvalidArgument(
                        "queue positions are 1-based (must be >= 1)".into(),
                    ));
                }
                let data = send_ipc_or_err(
                    &ipc_path,
                    IpcCommand::QueueMove {
                        from: from - 1,
                        to: to - 1,
                    },
                )?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_live_status_text(&data);
                }
            }
            Some(QueueAction::Clear) => {
                let data = send_ipc_or_err(&ipc_path, IpcCommand::QueueClear)?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    println!("Queue cleared.");
                }
            }
            Some(QueueAction::Select { position, paused }) => {
                if *position == 0 {
                    return Err(Error::InvalidArgument(
                        "queue position is 1-based (must be >= 1)".into(),
                    ));
                }
                let data = send_ipc_or_err(
                    &ipc_path,
                    IpcCommand::QueueSelect {
                        index: position - 1,
                        auto_play: !paused,
                    },
                )?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_live_status_text(&data);
                }
            }
        },
        Command::Serve {
            null,
            exclusive,
            device,
            ipc,
            no_tray,
            idle_timeout,
        } => {
            run_serve(
                &dir,
                *null,
                *exclusive,
                device.clone(),
                *ipc,
                *no_tray,
                *idle_timeout,
            )?;
        }
        Command::Mcp {
            null,
            exclusive,
            device,
            no_tray,
        } => {
            let opts = mcp::McpOptions {
                data_dir: dir,
                null_audio: *null,
                exclusive: *exclusive,
                device: device.clone(),
                no_tray: *no_tray,
            };
            let stdin = io::stdin();
            let stdout = io::stdout();
            mcp::run_mcp_stdio(&opts, stdin.lock(), stdout.lock())?;
        }
        Command::Library { action } => {
            let db = LibraryDb::open(&dir.library_db())?;
            match action {
                LibraryAction::Folders => {
                    let folders = db.list_folders()?;
                    if cli.json {
                        print_json(&folders)?;
                    } else if folders.is_empty() {
                        println!("No folders configured.");
                    } else {
                        for f in folders {
                            println!("{}  ({} tracks)  [{}]", f.path, f.track_count, f.id);
                        }
                    }
                }
                LibraryAction::Add { path } => {
                    let record = db.add_folder(path)?;
                    if cli.json {
                        print_json(&record)?;
                    } else {
                        println!("Added folder: {} [{}]", record.path, record.id);
                    }
                }
                LibraryAction::Remove { target } => {
                    let removed = db.remove_folder(target)?;
                    if cli.json {
                        print_json(&json!({ "removed": removed }))?;
                    } else {
                        println!("{}", if removed { "Removed." } else { "Not found." });
                    }
                }
                LibraryAction::Scan => {
                    let report = db.scan_all_folders()?;
                    if cli.json {
                        print_json(&report)?;
                    } else {
                        println!(
                            "Scanned {} folders: +{} added, ~{} updated, -{} removed ({} issues)",
                            report.folders_scanned,
                            report.tracks_added,
                            report.tracks_updated,
                            report.tracks_removed,
                            report.issues_recorded
                        );
                    }
                }
                LibraryAction::Analyze { limit } => {
                    let unmeasured = db.list_unmeasured_tracks(*limit)?;
                    let mut analyzed = 0usize;
                    let mut failed = 0usize;
                    for t in &unmeasured {
                        match measure_file_loudness(Path::new(&t.path)) {
                            Ok(res) => {
                                db.update_track_replaygain(&t.id, res.track_gain_db, res.track_peak)?;
                                analyzed += 1;
                            }
                            Err(_) => {
                                failed += 1;
                            }
                        }
                    }
                    let out = json!({
                        "candidates": unmeasured.len(),
                        "analyzed": analyzed,
                        "failed": failed
                    });
                    if cli.json {
                        print_json(&out)?;
                    } else {
                        println!("Analyzed {analyzed}/{} tracks ({failed} skipped/failed).", unmeasured.len());
                    }
                }
                LibraryAction::Issues => {
                    let issues = db.list_scan_issues()?;
                    if cli.json {
                        print_json(&issues)?;
                    } else if issues.is_empty() {
                        println!("No scan issues.");
                    } else {
                        for issue in issues {
                            println!("[{}] {} — {}", issue.kind, issue.path, issue.message);
                        }
                    }
                }
                LibraryAction::Cover { target } => {
                    let (album_key_str, track_path) = if let Some(track) = db.find_track(target)? {
                        (track.album_id, PathBuf::from(track.path))
                    } else {
                        let p = PathBuf::from(target);
                        (target.to_lowercase(), p)
                    };
                    let cover =
                        covers::load_or_cache_cover(&dir.covers_dir(), &album_key_str, &track_path)?;
                    if cli.json {
                        if let Some(c) = cover {
                            print_json(&json!({
                                "found": true,
                                "cache_path": c.cache_path,
                                "width": c.width,
                                "height": c.height,
                                "accent_dark": c.accent.dark.to_hex(),
                                "accent_light": c.accent.light.to_hex(),
                                "accent_base": c.accent.base.to_hex(),
                            }))?;
                        } else {
                            print_json(&json!({ "found": false }))?;
                        }
                    } else if let Some(c) = cover {
                        println!(
                            "{}  (dark={} light={})",
                            c.cache_path.display(),
                            c.accent.dark.to_hex(),
                            c.accent.light.to_hex()
                        );
                    } else {
                        println!("No cover found.");
                    }
                }
                LibraryAction::Tracks { limit } => {
                    let tracks = db.list_tracks(*limit)?;
                    if cli.json {
                        print_json(&tracks)?;
                    } else {
                        for t in tracks {
                            let hires = if t.is_hi_res { " HI-RES" } else { "" };
                            println!(
                                "{} — {} ({}) [{} {}Hz{}]",
                                t.artist, t.title, t.album, t.format, t.sample_rate, hires
                            );
                        }
                    }
                }
                LibraryAction::Albums => {
                    let albums = db.list_albums()?;
                    if cli.json {
                        print_json(&albums)?;
                    } else {
                        for a in albums {
                            println!("{} — {} ({} tracks)", a.album_artist, a.title, a.track_count);
                        }
                    }
                }
            }
        }
        Command::Playlists { action } => {
            let db = LibraryDb::open(&dir.library_db())?;
            match action {
                PlaylistAction::List => {
                    let list = db.list_playlists()?;
                    if cli.json {
                        print_json(&list)?;
                    } else {
                        for p in list {
                            println!("{} ({} tracks) [{}]", p.name, p.track_count, p.id);
                        }
                    }
                }
                PlaylistAction::Show { name } => {
                    let Some(pl) = db.find_playlist(name)? else {
                        return Err(Error::NotFound(format!("playlist '{name}' not found")));
                    };
                    let tracks = db.list_playlist_tracks(&pl.id)?;
                    if cli.json {
                        print_json(&json!({ "playlist": pl, "tracks": tracks }))?;
                    } else {
                        println!("{} ({} tracks):", pl.name, tracks.len());
                        for (i, t) in tracks.iter().enumerate() {
                            println!("  {}. {} — {}", i + 1, t.artist, t.title);
                        }
                    }
                }
                PlaylistAction::Create { name } => {
                    let created = db.create_playlist(name)?;
                    if cli.json {
                        print_json(&created)?;
                    } else {
                        println!("Created playlist '{}' [{}]", created.name, created.id);
                    }
                }
                PlaylistAction::Rename { name, new_name } => {
                    let renamed = db.rename_playlist(name, new_name)?;
                    if cli.json {
                        print_json(&renamed)?;
                    } else {
                        println!("Renamed playlist to '{}'", renamed.name);
                    }
                }
                PlaylistAction::Delete { name } => {
                    let deleted = db.delete_playlist(name)?;
                    if !deleted {
                        return Err(Error::NotFound(format!("playlist '{name}' not found")));
                    }
                    if cli.json {
                        print_json(&json!({ "deleted": true, "name": name }))?;
                    } else {
                        println!("Deleted playlist '{name}'.");
                    }
                }
                PlaylistAction::Add { name, targets } => {
                    let Some(pl) = db.find_playlist(name)? else {
                        return Err(Error::NotFound(format!("playlist '{name}' not found")));
                    };
                    let resolved = resolve_targets(&db, targets)?;
                    for t in &resolved {
                        db.add_track_to_playlist(&pl.id, t)?;
                    }
                    if cli.json {
                        print_json(&json!({ "playlist": pl.name, "added": resolved.len() }))?;
                    } else {
                        println!("Added {} track(s) to '{}'.", resolved.len(), pl.name);
                    }
                }
                PlaylistAction::Remove { name, position } => {
                    if *position == 0 {
                        return Err(Error::InvalidArgument(
                            "playlist position is 1-based (must be >= 1)".into(),
                        ));
                    }
                    db.remove_playlist_entry(name, position - 1)?;
                    if cli.json {
                        print_json(&json!({ "playlist": name, "removed_position": position }))?;
                    } else {
                        println!("Removed entry {position} from '{name}'.");
                    }
                }
                PlaylistAction::Move { name, from, to } => {
                    if *from == 0 || *to == 0 {
                        return Err(Error::InvalidArgument(
                            "playlist positions are 1-based (must be >= 1)".into(),
                        ));
                    }
                    db.move_playlist_entry(name, from - 1, to - 1)?;
                    if cli.json {
                        print_json(&json!({ "playlist": name, "from": from, "to": to }))?;
                    } else {
                        println!("Moved entry {from} -> {to} in '{name}'.");
                    }
                }
                PlaylistAction::Clear { name } => {
                    let removed = db.clear_playlist(name)?;
                    if cli.json {
                        print_json(&json!({ "playlist": name, "removed": removed }))?;
                    } else {
                        println!("Cleared {removed} entry(s) from '{name}'.");
                    }
                }
                PlaylistAction::Import {
                    file,
                    name,
                    replace,
                } => {
                    let report = import_playlist_file(&db, file, name.as_deref(), *replace)?;
                    if cli.json {
                        print_json(&report)?;
                    } else {
                        println!(
                            "Imported '{}' ({} tracks, {} streams skipped, {} unresolved)",
                            report.playlist.name,
                            report.imported_count,
                            report.streams_skipped,
                            report.unresolved.len()
                        );
                    }
                }
                PlaylistAction::Export {
                    name,
                    file,
                    format,
                    relative,
                    force,
                } => {
                    let fmt = format.as_deref().map(PlaylistFormat::parse).transpose()?;
                    let report = export_playlist_file(&db, name, file, fmt, *relative, *force)?;
                    if cli.json {
                        print_json(&report)?;
                    } else {
                        println!(
                            "Exported '{}' ({} entries) to {}",
                            report.name, report.entries, report.file
                        );
                    }
                }
            }
        }
        Command::Favorites { action } => {
            let db = LibraryDb::open(&dir.library_db())?;
            match action {
                FavoriteAction::List => {
                    let mut ids: Vec<String> = db.list_favorite_ids()?.into_iter().collect();
                    ids.sort();
                    if cli.json {
                        print_json(&ids)?;
                    } else {
                        for id in ids {
                            println!("{id}");
                        }
                    }
                }
                FavoriteAction::Toggle { track_id } => {
                    let is_fav = db.toggle_favorite(track_id)?;
                    if cli.json {
                        print_json(&json!({ "track_id": track_id, "favorite": is_fav }))?;
                    } else {
                        println!("favorite={is_fav}");
                    }
                }
            }
        }
        Command::Radio { action } => match action {
            RadioAction::Pool { filter } => {
                let db = LibraryDb::open(&dir.library_db())?;
                let f = filter.to_filter()?;
                let tracks = db.radio_pool(&f)?;
                let out = RadioPoolOutput {
                    description: f.describe(),
                    track_count: tracks.len(),
                    tracks,
                };
                if cli.json {
                    print_json(&out)?;
                } else {
                    println!("{} ({} tracks)", out.description, out.track_count);
                    for t in out.tracks.iter().take(20) {
                        println!("  {} — {}", t.artist, t.title);
                    }
                }
            }
            RadioAction::Stations => {
                let stations = StationsFile::load(&dir.stations_file())?;
                if cli.json {
                    print_json(&stations)?;
                } else {
                    println!("Saved ({}):", stations.saved.len());
                    for s in &stations.saved {
                        println!("  {} — {}", s.name, s.filter.describe());
                    }
                    println!("Recent ({}):", stations.recent.len());
                    for r in &stations.recent {
                        println!("  {}", r.filter.describe());
                    }
                }
            }
            RadioAction::Save {
                name,
                replace,
                filter,
            } => {
                let f = filter.to_filter()?;
                let mut stations = StationsFile::load(&dir.stations_file())?;
                stations.save_station(name.clone(), f.clone(), *replace)?;
                stations.save(&dir.stations_file())?;
                if cli.json {
                    print_json(&json!({
                        "name": name,
                        "description": f.describe(),
                    }))?;
                } else {
                    println!("Saved station '{name}': {}", f.describe());
                }
            }
            RadioAction::Delete { name } => {
                let mut stations = StationsFile::load(&dir.stations_file())?;
                if !stations.delete_station(name) {
                    return Err(Error::NotFound(format!("saved station '{name}' not found")));
                }
                stations.save(&dir.stations_file())?;
                if cli.json {
                    print_json(&json!({ "deleted": true, "name": name }))?;
                } else {
                    println!("Deleted station '{name}'.");
                }
            }
            RadioAction::Start {
                filter,
                null,
                no_tray,
            } => {
                let f = filter.to_filter()?;
                let db = LibraryDb::open(&dir.library_db())?;
                if db.radio_pool(&f)?.is_empty() {
                    return Err(Error::NotFound(format!(
                        "no library tracks match radio filter ({})",
                        f.describe()
                    )));
                }
                let _ = ensure_background_player_running(&dir, *null, false, None, *no_tray)?;
                let data = send_ipc_or_err(&ipc_path, IpcCommand::RadioStart { filter: f })?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_live_status_text(&data);
                }
            }
            RadioAction::End => {
                let data = send_ipc_or_err(&ipc_path, IpcCommand::RadioEnd)?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_live_status_text(&data);
                }
            }
        },
        Command::Settings { action } => match action {
            SettingsAction::Show => {
                let settings = AppSettings::load(&dir.settings_file())?;
                if cli.json {
                    print_json(&settings)?;
                } else {
                    println!("{}", serde_json::to_string_pretty(&settings)?);
                }
            }
            SettingsAction::Set {
                theme,
                speed,
                spin_scale,
                exclusive,
                normalization,
                volume_db,
                watch_library,
                tray_icon,
                output_device,
            } => {
                let mut settings = AppSettings::load(&dir.settings_file())?;
                if let Some(t) = theme {
                    settings.theme = t.clone();
                }
                if let Some(s) = speed {
                    settings.record_speed_rpm = *s;
                }
                if let Some(sc) = spin_scale {
                    settings.spin_scale = sc.clamp(1.0, 100.0);
                }
                if let Some(ex) = exclusive {
                    settings.exclusive_mode = *ex;
                }
                if let Some(norm) = normalization {
                    settings.normalization = norm.clone();
                }
                if let Some(vdb) = volume_db {
                    settings.volume_in_decibels = *vdb;
                }
                if let Some(w) = watch_library {
                    settings.watch_library = *w;
                }
                if let Some(tr) = tray_icon {
                    settings.tray_icon = *tr;
                }
                if let Some(dev) = output_device {
                    settings.output_device = if dev.is_empty() || dev.eq_ignore_ascii_case("default")
                    {
                        None
                    } else {
                        Some(dev.clone())
                    };
                }
                settings.save(&dir.settings_file())?;
                if cli.json {
                    print_json(&settings)?;
                } else {
                    println!("Settings updated.");
                }
            }
        },
    }

    Ok(())
}

struct ServeHost {
    engine: PlaybackEngine,
    db: LibraryDb,
    settings: AppSettings,
    settings_path: PathBuf,
    volume_pct: f64,
    muted: bool,
}

impl ServeHost {
    fn execute(&mut self, cmd: IpcCommand) -> (IpcResponse, bool) {
        let mut ctx = LiveControlContext {
            engine: &mut self.engine,
            db: &self.db,
            settings: &mut self.settings,
            settings_path: &self.settings_path,
            volume_pct: &mut self.volume_pct,
            muted: &mut self.muted,
        };
        let (resp, mutation) = dispatch_ipc_command(cmd, &mut ctx);
        (resp, mutation.quit)
    }
}

fn run_serve(
    dir: &DataDirectory,
    null: bool,
    exclusive: bool,
    device: Option<String>,
    expose_ipc: bool,
    no_tray: bool,
    idle_timeout_secs: u64,
) -> Result<()> {
    let settings_path = dir.settings_file();
    let settings = AppSettings::load(&settings_path)?;
    let tray_setting_enabled = settings.tray_icon;
    let db = LibraryDb::open(&dir.library_db())?;

    let provider: Arc<dyn AudioOutputProvider> = if null {
        Arc::new(NullAudioProvider)
    } else {
        Arc::new(SystemAudioProvider)
    };
    let mut engine = PlaybackEngine::new(provider);
    let volume_pct = (settings.volume * 100.0).clamp(0.0, 100.0);
    let muted = settings.muted;
    engine.set_gapless(settings.gapless);
    engine.set_volume(if muted {
        0.0
    } else {
        (volume_pct / 100.0) as f32
    });
    engine.set_repeat(RepeatMode::parse(&settings.repeat));
    engine.set_shuffle(settings.shuffle);
    engine.set_equalizer(EqualizerSettings::from_app_settings(&settings));
    engine.set_normalization(NormalizationSettings::from_app_settings(&settings));
    engine.set_exclusive(exclusive || settings.exclusive_mode)?;
    if let Some(dev) = device.or_else(|| settings.output_device.clone()) {
        engine.set_device_name(Some(dev))?;
    }
    if let Ok(Some(saved_queue)) = PersistedQueue::load(&dir.queue_file()) {
        let _ = saved_queue.restore_into_engine(&db, &mut engine, false);
    }

    let host = Arc::new(Mutex::new(ServeHost {
        engine,
        db,
        settings,
        settings_path,
        volume_pct,
        muted,
    }));
    let quit_flag = Arc::new(AtomicBool::new(false));
    let last_activity = Arc::new(Mutex::new(Instant::now()));

    let _ipc_server = if expose_ipc {
        let host_ipc = Arc::clone(&host);
        let quit_ipc = Arc::clone(&quit_flag);
        let act_ipc = Arc::clone(&last_activity);
        let server = IpcServer::start_with_handler(dir.ipc_file(), move |cmd| {
            if let Ok(mut ts) = act_ipc.lock() {
                *ts = Instant::now();
            }
            let mut h = host_ipc.lock().unwrap();
            let (resp, quit) = h.execute(cmd);
            if quit {
                quit_ipc.store(true, Ordering::Release);
            }
            resp
        })?;
        let _ = launch_tray_for_current_process(dir.root(), tray_setting_enabled, no_tray);
        Some(server)
    } else {
        None
    };

    // Background playback poll ticker + OS media keys (SMTC/MPRIS/NowPlaying when not in --null CI mode).
    let host_poll = Arc::clone(&host);
    let quit_poll = Arc::clone(&quit_flag);
    let enable_os_media = expose_ipc && !null;
    let covers_dir = dir.covers_dir();
    let poll_thread = thread::Builder::new()
        .name("musicspin-serve-poll".into())
        .spawn(move || {
            let mut os_media = if enable_os_media {
                OsMediaControls::attach(None)
            } else {
                None
            };
            let mut last_cover_track: Option<String> = None;
            let mut last_cover_path: Option<PathBuf> = None;
            while !quit_poll.load(Ordering::Acquire) {
                if let Ok(mut h) = host_poll.lock() {
                    let _ = h.engine.poll();
                    if let Some((mc, rx)) = &mut os_media {
                        while let Ok(cmd) = rx.try_recv() {
                            let ServeHost {
                                engine,
                                volume_pct,
                                muted,
                                settings,
                                settings_path,
                                ..
                            } = &mut *h;
                            let outcome = apply_media_command(cmd, engine, volume_pct, muted);
                            if outcome.volume_changed {
                                settings.volume = (*volume_pct / 100.0).clamp(0.0, 1.0);
                                settings.muted = *muted;
                                let _ = settings.save(settings_path);
                            }
                            if outcome.quit {
                                quit_poll.store(true, Ordering::Release);
                                break;
                            }
                        }
                        let st = h.engine.status();
                        if let Some(track) = st.current_track.as_ref() {
                            if last_cover_track.as_deref() != Some(track.id.as_str()) {
                                last_cover_track = Some(track.id.clone());
                                last_cover_path = covers::load_or_cache_cover(
                                    &covers_dir,
                                    &track.album_id,
                                    Path::new(&track.path),
                                )
                                .ok()
                                .flatten()
                                .map(|c| c.cache_path);
                            }
                        } else {
                            last_cover_track = None;
                            last_cover_path = None;
                        }
                        mc.sync_state(&st, last_cover_path.as_deref());
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
        })
        .map_err(Error::Io)?;

    // Read JSON-Lines commands from stdin on a dedicated thread so IPC-only quit can exit cleanly.
    let stdin_done = Arc::new(AtomicBool::new(false));
    {
        let host_in = Arc::clone(&host);
        let quit_in = Arc::clone(&quit_flag);
        let done_in = Arc::clone(&stdin_done);
        let _ = thread::Builder::new()
            .name("musicspin-serve-stdin".into())
            .spawn(move || {
                let stdin = io::stdin();
                let mut stdout = io::stdout();
                for line_res in stdin.lock().lines() {
                    if quit_in.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(line) = line_res else {
                        break;
                    };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let (resp, should_quit) = match serde_json::from_str::<IpcCommand>(trimmed) {
                        Ok(cmd) => {
                            let mut h = host_in.lock().unwrap();
                            h.execute(cmd)
                        }
                        Err(e) => (
                            IpcResponse::err("invalid_json", format!("malformed command: {e}")),
                            false,
                        ),
                    };
                    if let Ok(encoded) = serde_json::to_string(&resp) {
                        let _ = writeln!(stdout, "{encoded}");
                        let _ = stdout.flush();
                    }
                    if should_quit {
                        quit_in.store(true, Ordering::Release);
                        break;
                    }
                }
                done_in.store(true, Ordering::Release);
                if !expose_ipc {
                    quit_in.store(true, Ordering::Release);
                }
            });
    }

    let idle_limit = if expose_ipc && idle_timeout_secs > 0 {
        Some(Duration::from_secs(idle_timeout_secs))
    } else {
        None
    };
    while !quit_flag.load(Ordering::Acquire) {
        if let Some(limit) = idle_limit {
            let is_playing = host
                .lock()
                .map(|mut h| h.engine.status().state == PlaybackState::Playing)
                .unwrap_or(false);
            if is_playing {
                if let Ok(mut ts) = last_activity.lock() {
                    *ts = Instant::now();
                }
            } else if last_activity
                .lock()
                .map(|ts| ts.elapsed() >= limit)
                .unwrap_or(false)
            {
                if let Ok(mut h) = host.lock() {
                    let _ = PersistedQueue::from_engine(&mut h.engine).save(&dir.queue_file());
                }
                quit_flag.store(true, Ordering::Release);
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    // Give any in-flight TCP response a brief moment to flush before dropping IpcServer.
    thread::sleep(Duration::from_millis(25));
    if let Ok(mut h) = host.lock() {
        h.engine.stop();
    }
    let _ = poll_thread.join();
    drop(_ipc_server);
    Ok(())
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
