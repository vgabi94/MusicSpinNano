use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand};
use musicspin_core::audio::output::{AudioOutputProvider, NullAudioProvider, SystemAudioProvider};
use musicspin_core::audio::supported_formats;
use musicspin_core::covers;
use musicspin_core::db::{album_key, path_key, LibraryDb, TrackRecord};
use musicspin_core::paths::DataDirectory;
use musicspin_core::playback::engine::PlaybackEngine;
use musicspin_core::playback::PlaybackState;
use musicspin_core::radio::{RadioFilter, StationsFile, YearRange};
use musicspin_core::settings::AppSettings;
use serde::Serialize;

#[derive(Parser)]
#[command(
    name = "music-spin-nano",
    about = "Minimalist offline music player CLI (agent-friendly)"
)]
struct Cli {
    /// Emit machine-readable JSON
    #[arg(long, global = true)]
    json: bool,

    /// Override data directory (defaults to OS data dir or MUSICSPIN_NANO_DATA_DIR)
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show data paths, library summary, and active settings
    Status,
    /// List supported audio decoding formats
    Formats,
    /// List available audio output devices
    Devices,
    /// Play an audio file or library track ID in the foreground
    Play {
        /// Audio file path or library track ID
        target: String,
        /// Optional maximum playback duration in seconds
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
    /// Offline library radio filters and saved stations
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
enum LibraryAction {
    Folders,
    Add { path: PathBuf },
    Remove { target: String },
    Scan,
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
    Create { name: String },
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
    fn to_filter(&self) -> musicspin_core::Result<RadioFilter> {
        let years = if self.years.is_empty() {
            None
        } else {
            Some(
                self.years
                    .iter()
                    .map(|y| YearRange::parse(y))
                    .collect::<musicspin_core::Result<Vec<_>>>()?,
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
        output_device: Option<String>,
    },
}

#[derive(Serialize)]
struct StatusOutput {
    data_dir: String,
    library_db: String,
    settings_file: String,
    stations_file: String,
    stats: musicspin_core::db::LibraryStats,
    settings: AppSettings,
}

#[derive(Serialize)]
struct RadioPoolOutput {
    description: String,
    track_count: usize,
    tracks: Vec<musicspin_core::db::TrackRecord>,
}

fn main() {
    let cli = Cli::parse();
    if let Err(err) = run(&cli) {
        if cli.json {
            let payload = serde_json::json!({ "error": err.to_string() });
            eprintln!("{}", serde_json::to_string_pretty(&payload).unwrap());
        } else {
            eprintln!("error: {err}");
        }
        std::process::exit(1);
    }
}

fn run(cli: &Cli) -> musicspin_core::Result<()> {
    let dir = DataDirectory::resolve(cli.data_dir.clone());
    dir.ensure_exists()?;
    let db = LibraryDb::open(&dir.library_db())?;

    match &cli.command {
        Command::Status => {
            let settings = AppSettings::load(&dir.settings_file())?;
            let stats = db.stats()?;
            let out = StatusOutput {
                data_dir: dir.root().display().to_string(),
                library_db: dir.library_db().display().to_string(),
                settings_file: dir.settings_file().display().to_string(),
                stations_file: dir.stations_file().display().to_string(),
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
        Command::Play {
            target,
            duration,
            exclusive,
            device,
            null,
        } => {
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

            let provider: Arc<dyn AudioOutputProvider> = if *null {
                Arc::new(NullAudioProvider)
            } else {
                Arc::new(SystemAudioProvider)
            };
            let mut engine = PlaybackEngine::new(provider);
            engine.set_exclusive(*exclusive)?;
            if let Some(dev) = device {
                engine.set_device_name(Some(dev.clone()))?;
            }
            engine.load_queue(vec![track], 0, true)?;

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
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        Command::Library { action } => match action {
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
                    print_json(&serde_json::json!({ "removed": removed }))?;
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
                let (album_key, track_path) = if let Some(track) = db.find_track(target)? {
                    (track.album_id, PathBuf::from(track.path))
                } else {
                    let p = PathBuf::from(target);
                    (target.to_lowercase(), p)
                };
                let cover = covers::load_or_cache_cover(&dir.covers_dir(), &album_key, &track_path)?;
                if cli.json {
                    if let Some(c) = cover {
                        print_json(&serde_json::json!({
                            "found": true,
                            "cache_path": c.cache_path,
                            "width": c.width,
                            "height": c.height,
                            "accent_dark": c.accent.dark.to_hex(),
                            "accent_light": c.accent.light.to_hex(),
                            "accent_base": c.accent.base.to_hex(),
                        }))?;
                    } else {
                        print_json(&serde_json::json!({ "found": false }))?;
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
        },
        Command::Playlists { action } => match action {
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
            PlaylistAction::Create { name } => {
                let created = db.create_playlist(name)?;
                if cli.json {
                    print_json(&created)?;
                } else {
                    println!("Created playlist '{}' [{}]", created.name, created.id);
                }
            }
        },
        Command::Favorites { action } => match action {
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
                    print_json(&serde_json::json!({ "track_id": track_id, "favorite": is_fav }))?;
                } else {
                    println!("favorite={is_fav}");
                }
            }
        },
        Command::Radio { action } => match action {
            RadioAction::Pool { filter } => {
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
                    print_json(&serde_json::json!({
                        "name": name,
                        "description": f.describe(),
                    }))?;
                } else {
                    println!("Saved station '{name}': {}", f.describe());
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
                    settings.spin_scale = sc.clamp(10.0, 100.0);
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

fn print_json<T: Serialize>(value: &T) -> musicspin_core::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
